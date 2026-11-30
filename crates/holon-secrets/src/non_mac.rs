use crate::KeychainStore;

#[cfg(all(any(unix, windows), not(any(target_os = "ios", target_os = "android"))))]
mod keyring_backend {
    use anyhow::Result;

    use crate::KeychainStore;
    use crate::keyring_mapping::keyring_delete;
    use crate::keyring_mapping::keyring_failure;
    use crate::keyring_mapping::keyring_load;

    /// Windows Credential Manager / *nix Secret Service, via `keyring`.
    pub struct KeyringStore {
        service: String,
    }

    impl KeyringStore {
        pub fn new(service: impl Into<String>) -> Self {
            Self {
                service: service.into(),
            }
        }

        fn entry(&self, account: &str) -> Result<keyring::Entry> {
            keyring::Entry::new(&self.service, account)
                .map_err(|e| keyring_failure("open the entry of", &self.service, account, &e))
        }
    }

    impl KeychainStore for KeyringStore {
        fn store(&self, account: &str, secret: &[u8]) -> Result<()> {
            self.entry(account)?
                .set_secret(secret)
                .map_err(|e| keyring_failure("store", &self.service, account, &e))
        }

        fn load(&self, account: &str) -> Result<Option<Vec<u8>>> {
            // Secret Service and Windows give `NoEntry` only when no item
            // matches, so the read alone says the entry is absent.
            keyring_load(
                &self.service,
                account,
                self.entry(account)?.get_secret(),
                || Err(keyring_core::Error::NoEntry),
            )
        }

        fn delete(&self, account: &str) -> Result<()> {
            keyring_delete(
                &self.service,
                account,
                self.entry(account)?.delete_credential(),
            )
        }
    }
}

/// The Android Keystore, through android-native-keyring-store: each secret is
/// AES-GCM ciphertext in app-private `SharedPreferences`, under an AES key that
/// never leaves the `AndroidKeyStore` provider.
#[cfg(target_os = "android")]
mod android_backend {
    use anyhow::Result;
    use keyring_core::api::CredentialStoreApi;

    use crate::KeychainStore;
    use crate::keyring_mapping::keyring_delete;
    use crate::keyring_mapping::keyring_failure;
    use crate::keyring_mapping::keyring_load;

    /// Pre: `ndk_context` is initialized, which android-activity does before
    /// `android_main`; `android_context()` panics otherwise.
    pub struct AndroidKeystoreStore {
        service: String,
    }

    impl AndroidKeystoreStore {
        pub fn new(service: impl Into<String>) -> Self {
            Self {
                service: service.into(),
            }
        }

        /// The default `StoreConfig` (file and Keystore alias
        /// `keyring-default`) is a stored format: another name orphans every
        /// stored secret. A failed `Store::new` is not cached, so a retry opens
        /// the vault again.
        fn entry(&self, account: &str) -> Result<keyring_core::Entry> {
            let fail =
                |e| keyring_failure("open the Keystore vault for", &self.service, account, &e);
            android_native_keyring_store::Store::new()
                .map_err(fail)?
                .build(&self.service, account, None)
                .map_err(fail)
        }
    }

    impl KeychainStore for AndroidKeystoreStore {
        fn store(&self, account: &str, secret: &[u8]) -> Result<()> {
            self.entry(account)?
                .set_secret(secret)
                .map_err(|e| keyring_failure("store", &self.service, account, &e))
        }

        fn load(&self, account: &str) -> Result<Option<Vec<u8>>> {
            // The store reads a stored value that is not base64 as `NoEntry`;
            // `get_credential` asks `SharedPreferences.contains` instead.
            let entry = self.entry(account)?;
            keyring_load(&self.service, account, entry.get_secret(), || {
                entry.get_credential().map(|_| ())
            })
        }

        fn delete(&self, account: &str) -> Result<()> {
            keyring_delete(
                &self.service,
                account,
                self.entry(account)?.delete_credential(),
            )
        }
    }
}

#[cfg(all(any(unix, windows), not(any(target_os = "ios", target_os = "android"))))]
pub(crate) fn platform_store(service: &str) -> Box<dyn KeychainStore> {
    Box::new(keyring_backend::KeyringStore::new(service))
}

#[cfg(target_os = "android")]
pub(crate) fn platform_store(service: &str) -> Box<dyn KeychainStore> {
    Box::new(android_backend::AndroidKeystoreStore::new(service))
}

#[cfg(not(any(target_os = "android", all(any(unix, windows), not(target_os = "ios")))))]
pub(crate) fn platform_store(_: &str) -> Box<dyn KeychainStore> {
    Box::new(crate::UnavailableKeychainStore::new())
}
