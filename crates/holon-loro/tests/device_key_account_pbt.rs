//! The account of the device key is a typed value: each storage
//! folder of today gives the account of the base, and only `device/` with 16
//! lower-case hex digits parses.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use holon_loro::device_key_custody::DeviceKeyAccount;
use holon_loro::device_key_custody::DeviceKeyCustody;
use proptest::prelude::*;

/// The base derivation: blake3 of the canonical storage folder, the first 16
/// hex digits, after `device/`.
fn base_account(canonical: &Path) -> String {
    let digest = blake3::hash(canonical.as_os_str().as_encoded_bytes());
    format!("device/{}", &digest.to_hex()[..16])
}

fn check(segments: Vec<String>, exists: bool, through_link: bool) -> Result<(), TestCaseError> {
    let tmp = tempfile::tempdir().unwrap();
    let links = tempfile::tempdir().unwrap();
    let given_root: PathBuf = if through_link {
        let link = links.path().join("alias");
        std::os::unix::fs::symlink(tmp.path(), &link).unwrap();
        link
    } else {
        tmp.path().to_path_buf()
    };
    let real = segments
        .iter()
        .fold(tmp.path().to_path_buf(), |p, s| p.join(s));
    let given = segments
        .iter()
        .fold(given_root, |p, s| p.join(s))
        .join(".loro");
    if exists {
        std::fs::create_dir_all(real.join(".loro")).unwrap();
    }
    let keychain = Arc::new(holon_secrets::InMemoryKeychainStore::new());
    let custody = DeviceKeyCustody::for_storage_dir(keychain, &given).unwrap();
    let canonical = segments
        .iter()
        .fold(std::fs::canonicalize(tmp.path()).unwrap(), |p, s| p.join(s))
        .join(".loro");
    let expected = base_account(&canonical);
    prop_assert_eq!(custody.account(), expected.as_str());
    let parsed = DeviceKeyAccount::parse(&expected).unwrap();
    prop_assert_eq!(parsed.as_str(), expected.as_str());
    Ok(())
}

/// An independent spelling of the rule.
fn legal(text: &str) -> bool {
    text.len() == 23
        && text.starts_with("device/")
        && text[7..]
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase())
}

fn account_text() -> impl Strategy<Value = String> {
    let good = "[0-9a-f]{16}".prop_map(|d| format!("device/{d}"));
    prop_oneof![
        good.clone(),
        (good.clone(), 7usize..23).prop_map(|(t, i)| {
            let mut s: Vec<char> = t.chars().collect();
            s[i] = s[i].to_ascii_uppercase();
            s.into_iter().collect()
        }),
        good.clone().prop_map(|t| format!("{t}\n")),
        (good.clone(), 0usize..23, any::<char>()).prop_map(|(t, i, c)| {
            let mut s: Vec<char> = t.chars().collect();
            s[i] = c;
            s.into_iter().collect()
        }),
        (good.clone(), 0usize..23).prop_map(|(mut t, i)| {
            t.remove(i);
            t
        }),
        "[0-9a-f]{16}".prop_map(|d| format!("owner/{d}")),
        ".{0,30}",
    ]
}

proptest! {
    /// Each storage folder of today (spelled canonical or through a link,
    /// made or not) gives the account of the base.
    #[test]
    fn the_account_stays_the_account_of_the_base(
        segments in prop::collection::vec("[a-zA-Z0-9 _-]{1,8}", 0..3),
        exists in any::<bool>(),
        through_link in any::<bool>(),
    ) {
        check(segments, exists, through_link)?;
    }

    /// An account parses iff it is `device/` and 16 lower-case hex digits;
    /// a valid one comes back byte-equal, an invalid one fails with its text.
    #[test]
    fn only_device_and_16_hex_digits_is_an_account(text in account_text()) {
        match DeviceKeyAccount::parse(&text) {
            Ok(account) => {
                prop_assert!(legal(&text), "{:?} parsed", text);
                prop_assert_eq!(account.as_str(), text.as_str());
                prop_assert_eq!(account.to_string(), text);
            }
            Err(e) => {
                prop_assert!(!legal(&text), "{:?} was refused: {:#}", text, e);
                let message = format!("{e:#}");
                let quoted = format!("{text:?}");
                prop_assert!(message.contains(&quoted), "{} does not name {}", message, quoted);
            }
        }
    }
}
