//! The merge base of each vault file: the exact bytes Holon last wrote there.
//!
//! The base is device-local, so it lives beside the projection in
//! `<vault>/.holon/bases/` — never in Turso (the base must survive a vault
//! that has no DB) and never in the vault's own tree (a file sync would carry
//! one device's base to another).
//!
//! Each base is keyed by the stable `file` row id, and is used ONLY when its
//! bytes hash to the hash that row recorded. A base whose row has moved on is
//! MISSING, never approximately right.

use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;

use holon_api::EntityUri;

use crate::fs_port::FileSystem;
use crate::state_dir::EntryKind;
use crate::state_dir::StateDir;
use crate::state_dir::VAULT_STATE_DIR;
use crate::state_dir::not_real;

pub struct BaseSidecars {
    vault_root: PathBuf,
    fs: Arc<dyn FileSystem>,
}

/// The folder of the bases, below the state folder.
const BASES: &str = "bases";

/// The name form of a base: the 64 hex digits of [`BaseSidecars::hash`],
/// also with `.intent`. The sweep removes nothing else.
fn is_base_name(name: &str) -> bool {
    let hex = name.strip_suffix(".intent").unwrap_or(name);
    hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

impl BaseSidecars {
    pub fn new(vault_root: &Path, fs: Arc<dyn FileSystem>) -> Self {
        Self {
            vault_root: vault_root.to_path_buf(),
            fs,
        }
    }

    /// The hash a `file` row records for the base it owns. Content only: a
    /// base is still the bytes it was after a renderer change, unlike the
    /// row's content hash, which deliberately invalidates on one.
    pub fn hash(text: &str) -> String {
        use sha2::Digest;
        let mut hasher = sha2::Sha256::new();
        hasher.update(text.as_bytes());
        hex::encode(hasher.finalize())
    }

    fn name_of(row: &EntityUri) -> String {
        Self::hash(&row.to_string())
    }

    fn intent_name_of(row: &EntityUri) -> String {
        format!("{}.intent", Self::name_of(row))
    }

    /// The folder of the bases; checked at each call, because a sync can
    /// change it while Holon runs.
    fn find(&self) -> std::io::Result<Option<StateDir>> {
        StateDir::find(self.fs.as_ref(), &self.vault_root, Path::new(BASES))
    }

    fn ensure(&self) -> std::io::Result<StateDir> {
        StateDir::ensure(self.fs.as_ref(), &self.vault_root, Path::new(BASES))
    }

    /// The text of the regular file `name` in the bases, `None` when absent.
    async fn read(&self, name: &str) -> std::io::Result<Option<String>> {
        let Some(dir) = self.find()? else {
            return Ok(None);
        };
        let path = dir.path().join(name);
        match self.fs.entry_at(&path)? {
            None => Ok(None),
            Some(EntryKind::File) => self.fs.read_to_string(&path).await.map(Some),
            Some(found) => Err(not_real(&path, found, EntryKind::File)),
        }
    }

    /// Write `text` as `name` in the bases. The write replaces a link of the
    /// file itself and never follows it.
    async fn write(&self, name: &str, text: &str) -> std::io::Result<()> {
        let path = self.ensure()?.path().join(name);
        self.fs.write(&path, text.as_bytes()).await
    }

    /// Store `text` as the base of `row`, and return the hash `row` must
    /// record for it. Called BEFORE the row is written, so a crash between the
    /// two leaves a base that fails its hash check instead of one the row
    /// wrongly vouches for.
    pub async fn put(&self, row: &EntityUri, text: &str) -> std::io::Result<String> {
        self.write(&Self::name_of(row), text).await?;
        Ok(Self::hash(text))
    }

    /// The base of `row`, or `None` when there is none to trust: no sidecar,
    /// or bytes that do not hash to `expected_hash`.
    pub async fn get(
        &self,
        row: &EntityUri,
        expected_hash: &str,
    ) -> std::io::Result<Option<String>> {
        let text = self.read(&Self::name_of(row)).await?;
        Ok(text.filter(|text| Self::hash(text) == expected_hash))
    }

    /// Store `text` as the Intent of `row`: the bytes Holon is about to
    /// write. It stays until the write is committed as the base or known not
    /// to have landed, so a boot after a crash in between can tell Holon's own
    /// write from an outside edit.
    pub async fn put_intent(&self, row: &EntityUri, text: &str) -> std::io::Result<()> {
        self.write(&Self::intent_name_of(row), text).await
    }

    pub async fn drop_intent(&self, row: &EntityUri) -> std::io::Result<()> {
        let dir = self.find()?.ok_or_else(|| {
            std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!(
                    "no folder {} holds the Intent of {row}",
                    self.vault_root.join(VAULT_STATE_DIR).join(BASES).display()
                ),
            )
        })?;
        self.fs
            .remove(&dir.path().join(Self::intent_name_of(row)))
            .await
    }

    /// The open Intent of each of `live` that has one.
    pub async fn intents(&self, live: &[EntityUri]) -> std::io::Result<Vec<(EntityUri, String)>> {
        let mut open = Vec::new();
        for row in live {
            if let Some(text) = self.read(&Self::intent_name_of(row)).await? {
                open.push((row.clone(), text));
            }
        }
        Ok(open)
    }

    /// Delete every base and Intent that no live `file` row claims. One pass
    /// at boot is enough: an orphan is never read, because reading goes
    /// through a row. Only files of the bases' own name form, directly in a
    /// real folder, are removed.
    pub async fn sweep(&self, live: &[EntityUri]) -> std::io::Result<usize> {
        let Some(dir) = self.find()? else {
            return Ok(0);
        };
        let claimed: HashSet<String> = live
            .iter()
            .flat_map(|row| [Self::name_of(row), Self::intent_name_of(row)])
            .collect();
        let mut swept = 0;
        for file in self.fs.scan_directory(dir.path()).await?.files {
            let own = file.parent() == Some(dir.path())
                && file
                    .file_name()
                    .and_then(|name| name.to_str())
                    .is_some_and(|name| is_base_name(name) && !claimed.contains(name));
            if own {
                self.fs.remove(&file).await?;
                swept += 1;
            }
        }
        Ok(swept)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs_port::RealFileSystem;

    fn row(id: &str) -> EntityUri {
        EntityUri::file(id)
    }

    #[tokio::test]
    async fn a_base_round_trips_only_under_the_hash_its_row_recorded() {
        let tmp = tempfile::tempdir().unwrap();
        let bases = BaseSidecars::new(tmp.path(), Arc::new(RealFileSystem));
        let a = row("A.org");

        let hash = bases.put(&a, "* base\n").await.unwrap();
        assert_eq!(
            bases.get(&a, &hash).await.unwrap().as_deref(),
            Some("* base\n")
        );
        assert_eq!(
            bases
                .get(&a, "a hash from a row that moved on")
                .await
                .unwrap(),
            None,
            "a base the row does not vouch for must count as missing"
        );
        assert_eq!(
            bases.get(&row("never-written.org"), &hash).await.unwrap(),
            None
        );

        // The sweep must SEE the bases (they live under a dot-directory the
        // vault walker skips) and keep exactly the claimed ones.
        let b = row("B.org");
        bases.put(&b, "* other\n").await.unwrap();
        assert_eq!(bases.sweep(std::slice::from_ref(&a)).await.unwrap(), 1);
        assert_eq!(
            bases.get(&a, &hash).await.unwrap().as_deref(),
            Some("* base\n"),
            "the claimed base must survive its own sweep"
        );
    }
}
