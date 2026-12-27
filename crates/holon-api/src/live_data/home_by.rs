//! Which document holds a block, asked from the block store.

use std::path::PathBuf;

use anyhow::Context as _;
use anyhow::Result;
use async_trait::async_trait;

/// Where the authority currently homes one block: the document that owns it,
/// and the sibling it immediately follows.
///
/// `prev` is **document-relative**: it names the nearest preceding sibling that
/// belongs to the *same* document, skipping siblings that own their own
/// document (a child page is de-inlined into its own file, so it does not
/// separate its neighbours in the parent's file). `None` means "first in this
/// document under this parent". A pointer that left the document would be
/// unresolvable by a per-document consumer, which holds only that document's
/// blocks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Home<K> {
    pub doc: K,
    pub prev: Option<String>,
}

/// A durable format that can hold a [`Home`]'s document.
///
/// Holon's own store is the ABSENCE of a variant rather than one of them: a
/// home nothing outside Holon holds answers `None`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DurableFormat {
    Org,
}

impl DurableFormat {
    pub fn from_extension(extension: &str) -> Result<Self> {
        match extension {
            "org" => Ok(Self::Org),
            other => anyhow::bail!(
                "`.{other}` names no durable format Holon knows, so a home backed by it cannot \
                 be resolved"
            ),
        }
    }
}

/// A [`Home`]'s document key, read as the durable artifact holding it.
///
/// The key type varies by authority — a file path in a test
/// harness, a document uri under [`HomeAuthority`] — and only the key itself
/// knows what holds it.
pub trait HomeDoc {
    fn durable_format(&self) -> Result<Option<DurableFormat>>;
}

impl HomeDoc for Option<PathBuf> {
    fn durable_format(&self) -> Result<Option<DurableFormat>> {
        let Some(path) = self else {
            return Ok(None);
        };
        let extension = path.extension().and_then(|e| e.to_str()).with_context(|| {
            format!(
                "home file `{}` carries no readable extension",
                path.display()
            )
        })?;
        DurableFormat::from_extension(extension).map(Some)
    }
}

/// Where the authority says a block sits structurally: its owning document and
/// its parent.
///
/// It carries no previous sibling: `prev` is **document-relative** (see
/// [`Home`]), so it cannot be read one block at a time.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Placement<K> {
    pub doc: K,
    pub parent: Option<String>,
}

/// Answers where a block sits.
#[async_trait]
pub trait HomeAuthority<K: Send + 'static>: Send + Sync {
    /// What the reads of one question have already answered. The caller owns it
    /// and drops it before anything is written, so no answer in it can be old.
    type Memo: Default + Send;

    /// Where `id` currently sits, or `None` if the authority no longer has it.
    async fn locate(&self, id: &str, memo: &mut Self::Memo) -> Result<Option<Placement<K>>>;
}
