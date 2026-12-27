//! The version string: the frontier of each document that it names, and the
//! ids of the shares that the global document mounts.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreVersion;
use loro::ID;
use loro::LoroDoc;
use serde::Deserialize;
use serde::Serialize;

pub(super) fn doc_key(doc: &StoreDoc) -> String {
    match doc {
        StoreDoc::Global => "global".to_string(),
        StoreDoc::Layout => "layout".to_string(),
        StoreDoc::Share(id) => format!("share:{id}"),
    }
}

#[derive(Serialize, Deserialize)]
pub(super) struct Version {
    pub(super) docs: BTreeMap<String, Vec<(u64, i32)>>,
    /// The shares with a live mount.
    pub(super) shares: BTreeSet<String>,
}

pub(super) fn version<'a>(
    docs: impl IntoIterator<Item = (&'a StoreDoc, &'a LoroDoc)>,
    shares: BTreeSet<String>,
) -> StoreVersion {
    let docs = docs
        .into_iter()
        .map(|(name, doc)| {
            let ids = doc
                .oplog_frontiers()
                .iter()
                .map(|id| (id.peer, id.counter))
                .collect();
            (doc_key(name), ids)
        })
        .collect();
    StoreVersion(
        serde_json::to_string(&Version { docs, shares }).expect("a map of numbers is JSON"),
    )
}

/// What `known` says. `None`: it proves nothing, because it does not parse,
/// names no document, or one that it names is missing or lacks a change of it.
/// The document of a share without a live mount can be missing: the share has
/// ended. The global document, which `known` then names too, shows that the
/// store is not older.
pub(super) fn held<'a>(
    known: &StoreVersion,
    live_shares: &BTreeSet<String>,
    loaded: impl Fn(&str) -> Option<&'a LoroDoc>,
) -> Option<Version> {
    // ALLOW(ok): a version that does not parse proves nothing about this store
    let version: Version = serde_json::from_str(&known.0).ok()?;
    let ended = |key: &str| {
        loaded(key).is_none()
            && key.strip_prefix("share:").is_some_and(|share| {
                planted_faults::fault!(
                    "holon-file-sync-ports::live-share-counts-as-ended",
                    !live_shares.contains(share),
                    true
                )
            })
    };
    let contained = |(key, ids): (&String, &Vec<(u64, i32)>)| {
        loaded(key).is_some_and(|doc| {
            let vv = doc.oplog_vv();
            ids.iter()
                .all(|&(peer, counter)| vv.includes_id(ID::new(peer, counter)))
        })
    };
    let held = !version.docs.is_empty()
        && (version
            .docs
            .iter()
            .all(|doc| ended(doc.0) || contained(doc))
            || planted_faults::fault!(
                "holon-file-sync-ports::ended-share-proves-an-older-store",
                false,
                version.docs.keys().any(|key| ended(key))
            ));
    held.then_some(version)
}
