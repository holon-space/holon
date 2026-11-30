//! The one mapping from a `keyring_core` result to the [`crate::KeychainStore`]
//! contract, shared by every `keyring_core` backend (desktop `keyring`, the
//! Android Keystore store).

use anyhow::Result;
use keyring_core::Error;

/// `Ok(None)` iff the store has no entry. Every other failure is an `Err`, so a
/// store that cannot decrypt an entry never reads as "no key yet". A read of
/// `NoEntry` is checked with `present` (`Ok` = the entry exists, `NoEntry` =
/// absent), because a store may report `NoEntry` for a value it cannot decode.
pub(crate) fn keyring_load(
    service: &str,
    account: &str,
    got: keyring_core::Result<Vec<u8>>,
    present: impl FnOnce() -> keyring_core::Result<()>,
) -> Result<Option<Vec<u8>>> {
    match got {
        Ok(secret) => Ok(Some(secret)),
        Err(Error::NoEntry) => match present() {
            Err(Error::NoEntry) => Ok(None),
            Ok(()) => Err(anyhow::anyhow!(
                "load secret for {service:?}/{account:?}: present but unreadable: \
                 the entry exists, but the store cannot decode its value"
            )),
            Err(e) => Err(keyring_failure("check the entry of", service, account, &e)),
        },
        Err(e) => Err(keyring_failure("load", service, account, &e)),
    }
}

/// Absence is not an error; every other failure is.
pub(crate) fn keyring_delete(
    service: &str,
    account: &str,
    got: keyring_core::Result<()>,
) -> Result<()> {
    match got {
        Ok(()) | Err(Error::NoEntry) => Ok(()),
        Err(e) => Err(keyring_failure("delete", service, account, &e)),
    }
}

/// `keyring_core`'s `Display` prints `BadDataFormat`'s inner error and
/// `Ambiguous`'s credentials with `Debug`, and a credential's `Debug` may hold
/// its secret; those two are worded here instead.
pub(crate) fn keyring_failure(
    step: &str,
    service: &str,
    account: &str,
    e: &Error,
) -> anyhow::Error {
    let what = match e {
        Error::BadDataFormat(_, inner) => format!("secret data is malformed: {inner}"),
        Error::Ambiguous(items) => format!("{} credentials match the entry", items.len()),
        other => other.to_string(),
    };
    anyhow::anyhow!("{step} secret for {service:?}/{account:?}: {what}")
}

#[cfg(test)]
pub(crate) mod tests {
    use proptest::prelude::*;

    use super::*;

    /// Every `keyring_core::Error` variant (keyring-core-1.0.0/src/error.rs),
    /// as plain data so one draw can build the error once per call under test.
    #[derive(Clone, Debug)]
    pub(crate) enum KeyringErrorSpec {
        PlatformFailure(InnerError),
        NoStorageAccess(InnerError),
        NoEntry,
        /// Holds the secret itself, as the library does.
        BadEncoding,
        /// Holds the ciphertext, as the library does.
        BadDataFormat(InnerError),
        BadStoreFormat(String),
        TooLong(String, u32),
        Invalid(String, String),
        /// Credentials whose `Debug` prints the secret (keyring-core's mock).
        Ambiguous(usize),
        NoDefaultStore,
        NotSupportedByStore(String),
    }

    /// Inner platform errors: the shapes android-native-keyring-store's
    /// `CorruptedData` has, which carry no data bytes, and one whose `Debug`
    /// shows the data it rejected.
    #[derive(Clone, Copy, Debug)]
    pub(crate) enum InnerError {
        MissingIvLen,
        InvalidIvLen { actual: usize, expected: usize },
        DataTooSmall(usize),
        DecryptionFailure,
        Io(std::io::ErrorKind),
        DebugShowsData,
    }

    #[derive(Debug)]
    struct Corrupted(InnerError);

    impl std::fmt::Display for Corrupted {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            match self.0 {
                InnerError::MissingIvLen => write!(f, "IV length not specified on entry"),
                InnerError::InvalidIvLen { actual, expected } => {
                    write!(f, "IV length in data is {actual}, but should be {expected}")
                }
                InnerError::DataTooSmall(n) => write!(
                    f,
                    "Data is too small to contain IV and ciphertext, length = {n}"
                ),
                InnerError::DecryptionFailure => {
                    write!(f, "Verification of data signature/MAC failed")
                }
                InnerError::Io(kind) => write!(f, "{}", std::io::Error::from(kind)),
                InnerError::DebugShowsData => write!(f, "data rejected"),
            }
        }
    }

    impl std::error::Error for Corrupted {}

    struct Rejected(Vec<u8>);

    impl std::fmt::Debug for Rejected {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "Rejected({:?})", self.0)
        }
    }

    impl std::fmt::Display for Rejected {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            write!(f, "data rejected")
        }
    }

    impl std::error::Error for Rejected {}

    impl InnerError {
        fn build(self, data: &[u8]) -> keyring_core::error::PlatformError {
            match self {
                Self::DebugShowsData => Box::new(Rejected(data.to_vec())),
                other => Box::new(Corrupted(other)),
            }
        }
    }

    impl KeyringErrorSpec {
        pub(crate) fn build(&self, secret: &[u8], ciphertext: &[u8]) -> Error {
            match self {
                Self::PlatformFailure(i) => Error::PlatformFailure(i.build(ciphertext)),
                Self::NoStorageAccess(i) => Error::NoStorageAccess(i.build(ciphertext)),
                Self::NoEntry => Error::NoEntry,
                Self::BadEncoding => Error::BadEncoding(secret.to_vec()),
                Self::BadDataFormat(i) => {
                    Error::BadDataFormat(ciphertext.to_vec(), i.build(ciphertext))
                }
                Self::BadStoreFormat(s) => Error::BadStoreFormat(s.clone()),
                Self::TooLong(name, n) => Error::TooLong(name.clone(), *n),
                Self::Invalid(a, b) => Error::Invalid(a.clone(), b.clone()),
                Self::Ambiguous(n) => Error::Ambiguous(entries_holding(secret, *n)),
                Self::NoDefaultStore => Error::NoDefaultStore,
                Self::NotSupportedByStore(s) => Error::NotSupportedByStore(s.clone()),
            }
        }
    }

    fn entries_holding(secret: &[u8], n: usize) -> Vec<keyring_core::Entry> {
        use keyring_core::api::CredentialStoreApi;
        let store = keyring_core::mock::Store::new().expect("mock store");
        (0..n)
            .map(|i| {
                let entry = store
                    .build("svc", &format!("user{i}"), None)
                    .expect("mock entry");
                entry.set_secret(secret).expect("mock set_secret");
                entry
            })
            .collect()
    }

    fn inner_error() -> impl Strategy<Value = InnerError> {
        prop_oneof![
            Just(InnerError::MissingIvLen),
            (any::<usize>(), any::<usize>())
                .prop_map(|(actual, expected)| InnerError::InvalidIvLen { actual, expected }),
            any::<usize>().prop_map(InnerError::DataTooSmall),
            Just(InnerError::DecryptionFailure),
            prop_oneof![
                Just(std::io::ErrorKind::NotFound),
                Just(std::io::ErrorKind::PermissionDenied),
                Just(std::io::ErrorKind::Other),
            ]
            .prop_map(InnerError::Io),
            Just(InnerError::DebugShowsData),
        ]
    }

    pub(crate) fn keyring_error() -> impl Strategy<Value = KeyringErrorSpec> {
        let text = "[ -~]{0,40}";
        prop_oneof![
            inner_error().prop_map(KeyringErrorSpec::PlatformFailure),
            inner_error().prop_map(KeyringErrorSpec::NoStorageAccess),
            Just(KeyringErrorSpec::NoEntry),
            Just(KeyringErrorSpec::BadEncoding),
            inner_error().prop_map(KeyringErrorSpec::BadDataFormat),
            text.prop_map(KeyringErrorSpec::BadStoreFormat),
            (text, any::<u32>()).prop_map(|(a, n)| KeyringErrorSpec::TooLong(a, n)),
            (text, text).prop_map(|(a, b)| KeyringErrorSpec::Invalid(a, b)),
            (2usize..4).prop_map(KeyringErrorSpec::Ambiguous),
            Just(KeyringErrorSpec::NoDefaultStore),
            text.prop_map(KeyringErrorSpec::NotSupportedByStore),
        ]
    }

    /// The loaded outcome a keyring result is drawn as.
    #[derive(Clone, Debug)]
    enum Got {
        Secret,
        Fails(KeyringErrorSpec),
    }

    fn got() -> impl Strategy<Value = Got> {
        prop_oneof![Just(Got::Secret), keyring_error().prop_map(Got::Fails)]
    }

    fn assert_no_key_material(msg: &str, secret: &[u8], ciphertext: &[u8]) {
        for (what, bytes) in [("secret", secret), ("ciphertext", ciphertext)] {
            // A shorter run occurs by chance: secret [2] is the "2" of "2
            // credentials".
            if bytes.len() < 8 {
                continue;
            }
            let hex: String = bytes.iter().map(|b| format!("{b:02x}")).collect();
            assert!(!msg.contains(&hex), "{what} as hex in: {msg}");
            assert!(
                !msg.contains(&*String::from_utf8_lossy(bytes)),
                "{what} as text in: {msg}"
            );
            let decimal = format!("{bytes:?}");
            assert!(
                !msg.contains(&decimal[1..decimal.len() - 1]),
                "{what} as Debug in: {msg}"
            );
        }
    }

    /// The store's answer to "does the entry exist?" after a `NoEntry` read.
    #[derive(Clone, Debug)]
    enum Presence {
        Present,
        Fails(KeyringErrorSpec),
    }

    fn presence() -> impl Strategy<Value = Presence> {
        prop_oneof![
            Just(Presence::Present),
            Just(Presence::Fails(KeyringErrorSpec::NoEntry)),
            keyring_error().prop_map(Presence::Fails)
        ]
    }

    fn check(
        service: &str,
        account: &str,
        (got, presence): &(Got, Presence),
        secret: &[u8],
        ciphertext: &[u8],
    ) {
        let asked = std::cell::Cell::new(false);
        let loaded = keyring_load(
            service,
            account,
            match got {
                Got::Secret => Ok(secret.to_vec()),
                Got::Fails(spec) => Err(spec.build(secret, ciphertext)),
            },
            || {
                asked.set(true);
                match presence {
                    Presence::Present => Ok(()),
                    Presence::Fails(spec) => Err(spec.build(secret, ciphertext)),
                }
            },
        );
        let deleted = keyring_delete(
            service,
            account,
            match got {
                Got::Secret => Ok(()),
                Got::Fails(spec) => Err(spec.build(secret, ciphertext)),
            },
        );
        match (got, presence) {
            (Got::Secret, _) => {
                assert_eq!(loaded.unwrap().as_deref(), Some(secret));
                deleted.unwrap();
            }
            (Got::Fails(KeyringErrorSpec::NoEntry), Presence::Fails(KeyringErrorSpec::NoEntry)) => {
                assert_eq!(loaded.unwrap(), None);
                deleted.unwrap();
            }
            (Got::Fails(KeyringErrorSpec::NoEntry), _) => {
                let msg = format!(
                    "{:#}",
                    loaded.expect_err("an unreadable entry must be an Err")
                );
                assert!(
                    msg.contains(&format!("{service:?}")) && msg.contains(&format!("{account:?}")),
                    "{msg}"
                );
                if matches!(presence, Presence::Present) {
                    assert!(msg.contains("present but unreadable"), "{msg}");
                }
                assert_no_key_material(&msg, secret, ciphertext);
                deleted.unwrap();
            }
            (Got::Fails(_), _) => {
                for msg in [
                    format!("{:#}", loaded.expect_err("a failed load must be an Err")),
                    format!("{:#}", deleted.expect_err("a failed delete must be an Err")),
                ] {
                    assert!(
                        msg.contains(&format!("{service:?}"))
                            && msg.contains(&format!("{account:?}")),
                        "{msg}"
                    );
                    assert_no_key_material(&msg, secret, ciphertext);
                }
            }
        }
        assert_eq!(
            asked.get(),
            matches!(got, Got::Fails(KeyringErrorSpec::NoEntry)),
            "the entry check runs iff the read says NoEntry"
        );
    }

    /// One fixed value of every `KeyringErrorSpec` variant.
    fn every_variant() -> Vec<KeyringErrorSpec> {
        vec![
            KeyringErrorSpec::PlatformFailure(InnerError::DebugShowsData),
            KeyringErrorSpec::NoStorageAccess(InnerError::Io(std::io::ErrorKind::PermissionDenied)),
            KeyringErrorSpec::NoEntry,
            KeyringErrorSpec::BadEncoding,
            KeyringErrorSpec::BadDataFormat(InnerError::DebugShowsData),
            KeyringErrorSpec::BadStoreFormat("store data malformed".into()),
            KeyringErrorSpec::TooLong("service".into(), 64),
            KeyringErrorSpec::Invalid("account".into(), "empty".into()),
            KeyringErrorSpec::Ambiguous(2),
            KeyringErrorSpec::NoDefaultStore,
            KeyringErrorSpec::NotSupportedByStore("search".into()),
        ]
    }

    /// Every arm of the mapping, checked in every run before the random case:
    /// a read of the secret, every failed read with the entry absent, and a
    /// `NoEntry` read with every answer of the entry check.
    fn every_arm() -> Vec<(Got, Presence)> {
        let absent = Presence::Fails(KeyringErrorSpec::NoEntry);
        let failed_reads = every_variant()
            .into_iter()
            .filter(|spec| !matches!(spec, KeyringErrorSpec::NoEntry))
            .map(|spec| (Got::Fails(spec), absent.clone()));
        let entry_checks = std::iter::once(Presence::Present)
            .chain(every_variant().into_iter().map(Presence::Fails))
            .map(|presence| (Got::Fails(KeyringErrorSpec::NoEntry), presence));
        std::iter::once((Got::Secret, absent.clone()))
            .chain(failed_reads)
            .chain(entry_checks)
            .collect()
    }

    /// The Keystore states the Android store reports (contract §3), checked
    /// before the random cases.
    fn static_examples() -> Vec<(Got, Presence)> {
        let absent = Presence::Fails(KeyringErrorSpec::NoEntry);
        vec![
            // Keystore reset: the alias was re-created, so GCM refuses the tag.
            (
                Got::Fails(KeyringErrorSpec::BadDataFormat(
                    InnerError::DecryptionFailure,
                )),
                absent.clone(),
            ),
            (
                Got::Fails(KeyringErrorSpec::BadStoreFormat(
                    "Encryption key already exists".into(),
                )),
                absent.clone(),
            ),
            (Got::Fails(KeyringErrorSpec::Ambiguous(2)), absent.clone()),
            // A stored value that is not base64: the Android store reads it as
            // NoEntry, but the entry exists.
            (Got::Fails(KeyringErrorSpec::NoEntry), Presence::Present),
            // A truly absent entry: the read and the entry check both say
            // NoEntry.
            (Got::Fails(KeyringErrorSpec::NoEntry), absent),
        ]
    }

    proptest! {
        #[test]
        fn a_keyring_result_maps_to_absent_only_for_no_entry_and_never_shows_key_material(
            service in "\\PC{1,40}",
            account in "\\PC{1,40}",
            got in got(),
            presence in presence(),
            secret in prop::collection::vec(any::<u8>(), 0..=256),
            ciphertext in prop::collection::vec(any::<u8>(), 29..=300),
        ) {
            for example in every_arm().into_iter().chain(static_examples()) {
                check(&service, &account, &example, &secret, &ciphertext);
            }
            check(&service, &account, &(got, presence), &secret, &ciphertext);
        }
    }
}
