//! The id of an org folder, kept in `<org folder>/.holon/folder-id`.

/// The canonical text of a UUID: 36 bytes, lower-case hex with hyphens, no
/// line end. Only that parses, because the text becomes a part of a path and
/// other devices can write the file.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct FolderId(String);

impl FolderId {
    pub fn parse(text: &str) -> anyhow::Result<Self> {
        let canonical = text.len() == 36
            && text.bytes().enumerate().all(|(i, b)| match i {
                8 | 13 | 18 | 23 => b == b'-',
                _ => matches!(b, b'0'..=b'9' | b'a'..=b'f'),
            });
        anyhow::ensure!(
            canonical,
            "{text:?} is not a folder id: one is the canonical text of a UUID (36 bytes, \
             lower-case hex with hyphens, no line end)"
        );
        Ok(Self(text.to_string()))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl std::fmt::Display for FolderId {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}
