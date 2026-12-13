//! `inv-pair-settle-writes-nothing` — once the slice has settled both sides, a
//! further settle writes no org file and no op on either side. The one write
//! it accepts is the idle stamp of a merge base that matches its org file.
//!
//! @pbt oracle fixed-point — vault writes and oplog version vectors across
//!   one more settle of an already settled pair.
//! @pbt covers two-instance-org-projection — the phone side (writer only) and
//!   the Mac side (writer and ingest) after a sync round.
//! @pbt slips-if-removed an echo between the org projection and ingest (or a
//!   sync round re-exported as new ops) keeps writing on a quiet pair.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::future::Future;
use std::path::Path;
use std::path::PathBuf;
use std::time::Duration;

use holon_api::EntityUri;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_pbt_core::capabilities::RefCopies;
use holon_pbt_core::capabilities::copies_by_file;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

use crate::pbt::composed::two_instance::SutPairSides;
use crate::pbt::invariants::fixed_point::HANG_GUARD;
use crate::polling::Probe;
use crate::polling::wait_until;

pub struct InvPairSettleWritesNothing;

impl InvPairSettleWritesNothing {
    pub const ID: InvariantId = InvariantId("inv-pair-settle-writes-nothing");
}

/// What one vault write of the checked settle is, and whether it is accepted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultWrite {
    OrgFile,
    BaseStamp,
    BaseFolder,
    BaseStampRefused(&'static str),
    BaseFolderRefused,
    Other,
}

impl VaultWrite {
    pub fn accepted(&self) -> bool {
        matches!(self, VaultWrite::BaseStamp | VaultWrite::BaseFolder)
    }

    fn label(&self) -> String {
        match self {
            VaultWrite::OrgFile => "org file".to_string(),
            VaultWrite::BaseStamp => "base stamp".to_string(),
            VaultWrite::BaseFolder => "base folder".to_string(),
            VaultWrite::BaseStampRefused(why) => format!("base stamp refused: {why}"),
            VaultWrite::BaseFolderRefused => {
                "base folder refused: no accepted base stamp for it".to_string()
            }
            VaultWrite::Other => "other".to_string(),
        }
    }
}

pub const NOT_THE_BASE_OF_AN_ORG_FILE: &str = "(1) not the base of an org file on disk";
pub const BYTES_DIFFER: &str = "(2) its bytes differ from its org file's";
pub const WRITTEN_MORE_THAN_ONCE: &str = "(3) written more than once";

pub const WRITE_NOT_FINISHED: &str =
    "the write did not finish: its call list ends on the base folder";

fn is_base_folder(path: &Path) -> bool {
    path.ends_with(Path::new(".holon").join("bases"))
}

/// A side's vault write list, read again while it ends on the base folder: a
/// base write calls the folder first and the file after it.
pub async fn finished_writes<F, Fut>(guard: Duration, mut read: F) -> Result<Vec<PathBuf>, String>
where
    F: FnMut() -> Fut,
    Fut: Future<Output = Vec<PathBuf>>,
{
    wait_until(
        "a write list that does not end on the base folder",
        guard,
        || {
            let list = read();
            async move {
                let list = list.await;
                if list.last().is_some_and(|last| is_base_folder(last)) {
                    Probe::NotYet(format!("{} write(s), the last the base folder", list.len()))
                } else {
                    Probe::Reached(list)
                }
            }
        },
    )
    .await
    .map_err(|hung| format!("{WRITE_NOT_FINISHED} ({hung})"))
}

/// Judges each write of a settle (`targets`, in call order) against the side's
/// disk after it (`disk`: org files and the written bases, with their bytes).
/// A base is the idle stamp of the org file whose `file` row it is keyed by;
/// each base folder write needs one accepted base stamp.
pub fn judge_settle_writes(
    targets: &[PathBuf],
    disk: &BTreeMap<PathBuf, Vec<u8>>,
) -> Vec<(PathBuf, VaultWrite)> {
    let mut times: BTreeMap<&PathBuf, usize> = BTreeMap::new();
    for t in targets {
        *times.entry(t).or_default() += 1;
    }
    let mut judged: Vec<(PathBuf, VaultWrite)> = targets
        .iter()
        .map(|path| {
            let kind = if is_base_folder(path) {
                VaultWrite::BaseFolder
            } else if path.parent().is_some_and(is_base_folder) {
                judge_base(path, disk, times[path])
            } else if path.extension().is_some_and(|e| e == "org") {
                VaultWrite::OrgFile
            } else {
                VaultWrite::Other
            };
            (path.clone(), kind)
        })
        .collect();
    let mut stamps = judged
        .iter()
        .filter(|(_, k)| *k == VaultWrite::BaseStamp)
        .count();
    for (_, kind) in judged.iter_mut() {
        if *kind == VaultWrite::BaseFolder {
            if stamps == 0 {
                *kind = VaultWrite::BaseFolderRefused;
            } else {
                stamps -= 1;
            }
        }
    }
    judged
}

fn judge_base(base: &Path, disk: &BTreeMap<PathBuf, Vec<u8>>, times: usize) -> VaultWrite {
    let root = base
        .parent()
        .and_then(Path::parent)
        .and_then(Path::parent)
        .expect("a base lives in <vault>/.holon/bases");
    let name = base.file_name().expect("a base has a file name");
    let org = disk.iter().find(|(path, _)| {
        path.extension().is_some_and(|e| e == "org")
            && path.strip_prefix(root).is_ok_and(|rel| {
                let row = EntityUri::file(&rel.to_string_lossy());
                *name == *BaseSidecars::hash(&row.to_string())
            })
    });
    let Some((_, org_bytes)) = org else {
        return VaultWrite::BaseStampRefused(NOT_THE_BASE_OF_AN_ORG_FILE);
    };
    if disk.get(base) != Some(org_bytes) {
        return VaultWrite::BaseStampRefused(BYTES_DIFFER);
    }
    if times > 1 {
        return VaultWrite::BaseStampRefused(WRITTEN_MORE_THAN_ONCE);
    }
    VaultWrite::BaseStamp
}

/// One side before the settle: its writes so far, its version vectors, per org
/// file its bytes, and the files whose disk text differed from the render.
struct SideBefore {
    writes: usize,
    vv: String,
    bytes: BTreeMap<PathBuf, Vec<u8>>,
    differed: BTreeSet<PathBuf>,
}

#[allow(async_fn_in_trait)]
impl<R: RefCopies, S: SutPairSides> Invariant<R, S> for InvPairSettleWritesNothing {
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, reference: &R, sut: &S) -> InvariantResult {
        // Counters first: a write that lands while the bytes are read or the
        // render runs still counts.
        let mut before = Vec::new();
        for owner in [true, false] {
            before.push(SideBefore {
                writes: sut.org_write_targets(owner).await.len(),
                vv: sut.oplog_vv(owner).await,
                bytes: BTreeMap::new(),
                differed: BTreeSet::new(),
            });
        }
        for (owner, side) in [true, false].into_iter().zip(before.iter_mut()) {
            side.bytes = sut.org_disk_files(owner).await;
        }
        let copies = copies_by_file(&reference.model_copies());
        for (owner, side) in [true, false].into_iter().zip(before.iter_mut()) {
            side.differed = sut
                .org_render_pairs(owner, &copies)
                .await
                .into_iter()
                .filter(|(_, disk, rendered)| disk != rendered)
                .map(|(path, _, _)| PathBuf::from(path))
                .collect();
        }
        sut.settle_both().await;
        let mut wrote = Vec::new();
        for (owner, side_before) in [true, false].into_iter().zip(before) {
            let side = if owner { "owner" } else { "receiver" };
            let targets = match finished_writes(HANG_GUARD, || sut.org_write_targets(owner)).await {
                Ok(targets) => targets,
                Err(unfinished) => {
                    wrote.push(format!("{side}: {unfinished}"));
                    continue;
                }
            };
            let vv_now = sut.oplog_vv(owner).await;
            let targets = &targets[side_before.writes..];
            let mut disk = sut.org_disk_files(owner).await;
            for path in targets {
                if path.parent().is_some_and(is_base_folder)
                    && let Some(bytes) = sut.org_file_bytes(owner, path).await
                {
                    disk.insert(path.clone(), bytes);
                }
            }
            let judged = judge_settle_writes(targets, &disk);
            if judged.iter().all(|(_, w)| w.accepted()) && vv_now == side_before.vv {
                continue;
            }
            let mut writes = Vec::new();
            for (path, kind) in &judged {
                let mut what = kind.label();
                if *kind == VaultWrite::OrgFile
                    && let Some(was) = side_before.bytes.get(path)
                {
                    what = format!(
                        "{what}, {}, disk differed from the render before: {}",
                        if Some(was) == disk.get(path) {
                            "bytes equal"
                        } else {
                            "bytes changed"
                        },
                        if side_before.differed.contains(path) {
                            "yes"
                        } else {
                            "no"
                        },
                    );
                }
                writes.push(format!("{} ({what})", path.display()));
            }
            wrote.push(format!(
                "{side}: {} vault write(s) [{}]; version vectors {} -> {vv_now}",
                writes.len(),
                writes.join(", "),
                side_before.vv
            ));
        }
        if wrote.is_empty() {
            InvariantResult::Ok
        } else {
            InvariantResult::Fail(format!(
                "[inv-pair-settle-writes-nothing] a settle of a settled pair wrote: {}",
                wrote.join("; ")
            ))
        }
    }
}
