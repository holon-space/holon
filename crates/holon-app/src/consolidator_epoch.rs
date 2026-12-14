//! Consolidator epoch marker — fail-loud enforcement of Model.md invariant 10
//! ("consolidator handover is an epoch, not a runtime lookup").
//!
//! Bases (the last-projected snapshots each replica diffs against) are only
//! meaningful relative to ONE consolidator's linear history. Toggling the
//! consolidator mode without re-seeding every base from the new consolidator's
//! state produces two corruption classes:
//!
//!   1. phantom 3-way diffs LWW'd on incomparable timestamps (spurious
//!      rewrites, fake conflicts), and
//!   2. mixed fractional-index keyspaces in the `sort_key` column
//!      (`gen_key_between` values coexisting with Loro-fi values).
//!
//! We persist the consolidator identity at first boot. On later boots a
//! configured-vs-persisted mismatch is a HARD error, unless the operator
//! acknowledges the flip with `HOLON_CONSOLIDATOR_MIGRATE=1`.
//!
//! This module is deliberately component-agnostic: the identity is an opaque
//! [`ConsolidatorId`] derived from the session's pinned `SessionCapabilities`
//! (the single place that resolves "who consolidates"), and the durable state
//! to protect/wipe comes from each component's [`DurableReplicaState`]
//! descriptor — Turso's `-wal`/`-shm` sidecars and Loro's CRDT-dir layout stay
//! in their own crates.

use std::path::Path;
use std::path::PathBuf;

use anyhow::Context;
use anyhow::Result;
use anyhow::bail;
use holon_api::capability::ConsolidatorId;
use holon_core::replica_state::DurableReplicaState;
use holon_filesystem::RealFileSystem;
use holon_filesystem::fs_port::FileSystem;
use holon_filesystem::state_dir::EntryKind;
use holon_filesystem::state_dir::StateDir;
use holon_filesystem::state_dir::VAULT_STATE_DIR;
use holon_filesystem::state_dir::not_real;

/// Startup guard for Model.md invariant 10. Reads `HOLON_CONSOLIDATOR_MIGRATE`
/// and delegates to [`guard_with_migrate`].
///
/// `marker_dir` is where the epoch marker lives (it must survive the wipe);
/// `components` describe every component's durable footprint — when none of
/// them persist anything, there is no history to protect and the guard skips.
pub fn guard_consolidator_epoch(
    marker_dir: Option<&Path>,
    configured: &ConsolidatorId,
    components: &[&dyn DurableReplicaState],
) -> Result<()> {
    let migrate = std::env::var("HOLON_CONSOLIDATOR_MIGRATE").as_deref() == Ok("1");
    guard_with_migrate(marker_dir, configured, components, migrate)
}

/// Core guard, with the migrate acknowledgement passed explicitly so tests need
/// not mutate process-global env.
fn guard_with_migrate(
    marker_dir: Option<&Path>,
    configured: &ConsolidatorId,
    components: &[&dyn DurableReplicaState],
    migrate: bool,
) -> Result<()> {
    let durable: Vec<_> = components.iter().flat_map(|c| c.durable_paths()).collect();
    if durable.is_empty() {
        tracing::debug!(
            "[consolidator-epoch] no component persists durable state — nothing to protect; \
             skipping invariant-10 guard"
        );
        return Ok(());
    }

    let Some(marker_dir) = marker_dir else {
        bail!(
            "consolidator-epoch guard: components persist durable state ({} path(s)) but no \
             marker location was provided — cannot enforce Model.md invariant 10",
            durable.len()
        );
    };
    let marker_path = marker_dir.join("consolidator");

    let Some(found) = find_marker(&marker_path)? else {
        write_marker(&marker_path, configured)?;
        tracing::info!(
            marker = %marker_path.display(),
            mode = %configured,
            "[consolidator-epoch] first boot — recorded consolidator identity"
        );
        return Ok(());
    };

    let persisted = read_marker(&found)?;
    if &persisted == configured {
        return Ok(());
    }

    if migrate {
        tracing::warn!(
            persisted = %persisted,
            configured = %configured,
            "[consolidator-epoch] HOLON_CONSOLIDATOR_MIGRATE=1: wiping every component's durable \
             state so everything re-seeds from the new consolidator. This is the INTERIM \
             wipe-and-reseed; the real state-preserving handover migration is spec 0008 Phase 4.1."
        );
        wipe_durable_state(&durable)?;
        write_marker(&marker_path, configured)?;
        return Ok(());
    }

    bail!(
        "Model.md invariant 10 (consolidator handover is an epoch, not a runtime lookup) \
         violated: the persisted consolidator is `{persisted}` but this process is configured for \
         `{configured}`. Bases are only meaningful against one consolidator's linear history; \
         toggling without re-seeding every base produces (1) phantom 3-way diffs LWW'd on \
         incomparable timestamps (spurious rewrites, fake conflicts) and (2) mixed \
         fractional-index keyspaces in the `sort_key` column (`gen_key_between` values vs \
         Loro-fi). To acknowledge the flip and wipe+reseed from the new consolidator (interim; \
         the real migration is spec 0008 Phase 4.1), set HOLON_CONSOLIDATOR_MIGRATE=1. Marker: \
         {marker}",
        marker = marker_path.display(),
    )
}

/// The state folder that holds the marker `path`, and the marker's name.
/// The folder is `.holon`, which may lie inside a vault that other devices
/// write.
fn marker_home(path: &Path) -> (&Path, &std::ffi::OsStr) {
    let dir = path.parent().expect("the marker lies in a folder");
    assert_eq!(
        dir.file_name(),
        Some(std::ffi::OsStr::new(VAULT_STATE_DIR)),
        "the consolidator marker {} lies outside a state folder",
        path.display()
    );
    let root = dir.parent().expect("a state folder lies in a folder");
    (root, path.file_name().expect("the marker has a name"))
}

/// The marker as a regular file in a real state folder; `None` when one of
/// the two is absent.
fn find_marker(path: &Path) -> Result<Option<PathBuf>> {
    let (root, name) = marker_home(path);
    let Some(dir) = StateDir::find(&RealFileSystem, root, Path::new(""))
        .with_context(|| format!("the folder of the consolidator marker {}", path.display()))?
    else {
        return Ok(None);
    };
    let path = dir.path().join(name);
    match RealFileSystem.entry_at(&path)? {
        None => Ok(None),
        Some(EntryKind::File) => Ok(Some(path)),
        Some(found) => Err(not_real(&path, found, EntryKind::File).into()),
    }
}

fn write_marker(path: &Path, id: &ConsolidatorId) -> Result<()> {
    let (root, name) = marker_home(path);
    std::fs::create_dir_all(root)
        .with_context(|| format!("create the folder {} of the state folder", root.display()))?;
    let dir = StateDir::ensure(&RealFileSystem, root, Path::new(""))
        .with_context(|| format!("the folder of the consolidator marker {}", path.display()))?;
    let path = dir.path().join(name);
    let created_at_unix = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .context("system clock is before UNIX_EPOCH — cannot stamp consolidator marker")?
        .as_secs();
    let body = format!(
        "consolidator = {}\ncreated_at_unix = {}\n",
        id, created_at_unix
    );
    holon_filesystem::fs_port::write_atomic_blocking(&path, body.as_bytes())
        .with_context(|| format!("write consolidator marker {}", path.display()))
}

fn read_marker(path: &Path) -> Result<ConsolidatorId> {
    let body = std::fs::read_to_string(path)
        .with_context(|| format!("read consolidator marker {}", path.display()))?;
    let id_line = body
        .lines()
        .find_map(|l| l.strip_prefix("consolidator = "))
        .with_context(|| {
            format!(
                "consolidator marker {} is missing a `consolidator = ` line",
                path.display()
            )
        })?;
    // Opaque by design: an unknown/garbage value is not a parse error, it is a
    // mismatch against the configured id — which produces the invariant-10
    // hard error with both values named.
    Ok(ConsolidatorId::new(id_line.trim()))
}

/// Interim escape hatch: remove every component's durable state so the new
/// consolidator re-seeds from scratch (the Turso db re-seeds from the vault;
/// the CRDT dir holds the Loro doc + the persisted sync-base sidecar). The real
/// state-preserving handover is spec 0008 Phase 4.1.
fn wipe_durable_state(paths: &[std::path::PathBuf]) -> Result<()> {
    for p in paths {
        if !p.exists() {
            continue;
        }
        if p.is_dir() {
            std::fs::remove_dir_all(p)
                .with_context(|| format!("wipe durable state dir {}", p.display()))?;
        } else {
            std::fs::remove_file(p)
                .with_context(|| format!("wipe durable state file {}", p.display()))?;
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use holon_api::capability::SessionCapabilities;
    use holon_loro::durable_state::LoroDurableState;
    use holon_turso::durable_state::TursoDurableState;
    use holon_turso::durable_state::instance_state_root;

    use super::*;

    fn temp() -> tempfile::TempDir {
        tempfile::tempdir().expect("tempdir")
    }

    fn projected() -> ConsolidatorId {
        SessionCapabilities::detect_and_pin(true).consolidator_id()
    }

    fn direct() -> ConsolidatorId {
        SessionCapabilities::detect_and_pin(false).consolidator_id()
    }

    struct Setup {
        _dir: tempfile::TempDir,
        db: std::path::PathBuf,
        crdt: std::path::PathBuf,
        marker_dir: std::path::PathBuf,
    }

    fn setup() -> Setup {
        let dir = temp();
        let db = dir.path().join("holon.db");
        std::fs::write(&db, b"db").unwrap();
        let crdt = dir.path().join(".loro");
        std::fs::create_dir_all(&crdt).unwrap();
        let marker_dir = instance_state_root(&db).expect("durable db has a state root");
        Setup {
            db,
            crdt,
            marker_dir,
            _dir: dir,
        }
    }

    fn guard(s: &Setup, configured: &ConsolidatorId, migrate: bool) -> Result<()> {
        let turso = TursoDurableState::new(&s.db);
        let loro = LoroDurableState::new(&s.crdt, true);
        guard_with_migrate(Some(&s.marker_dir), configured, &[&turso, &loro], migrate)
    }

    #[test]
    fn first_boot_writes_marker() {
        let s = setup();
        guard(&s, &projected(), false).expect("first boot");
        let body = std::fs::read_to_string(s.marker_dir.join("consolidator")).unwrap();
        assert!(body.contains("consolidator = projected"), "{body}");
    }

    #[test]
    fn matching_boot_passes() {
        let s = setup();
        guard(&s, &direct(), false).expect("first boot");
        guard(&s, &direct(), false).expect("matching second boot");
    }

    #[test]
    fn mismatched_boot_errors_naming_invariant() {
        let s = setup();
        guard(&s, &direct(), false).expect("first boot direct");
        let err = guard(&s, &projected(), false)
            .expect_err("flip to projected without migrate must error");
        let msg = format!("{err:#}");
        assert!(msg.contains("invariant 10"), "msg: {msg}");
        assert!(
            msg.contains("`direct`") && msg.contains("`projected`"),
            "msg: {msg}"
        );
        assert!(msg.contains("HOLON_CONSOLIDATOR_MIGRATE=1"), "msg: {msg}");
    }

    #[test]
    fn corrupt_marker_value_is_a_mismatch_not_a_parse_error() {
        let s = setup();
        std::fs::create_dir_all(&s.marker_dir).unwrap();
        std::fs::write(
            s.marker_dir.join("consolidator"),
            "consolidator = garbage\n",
        )
        .unwrap();
        let err = guard(&s, &projected(), false).expect_err("garbage id must mismatch");
        let msg = format!("{err:#}");
        assert!(msg.contains("`garbage`"), "msg: {msg}");
        assert!(msg.contains("invariant 10"), "msg: {msg}");
    }

    #[test]
    fn migrate_wipes_and_rewrites() {
        let s = setup();
        guard(&s, &projected(), false).expect("first boot");
        std::fs::write(s.crdt.join("doc.loro"), b"crdt").unwrap();
        for suffix in ["-wal", "-shm"] {
            std::fs::write(format!("{}{}", s.db.display(), suffix), b"sidecar").unwrap();
        }

        guard(&s, &direct(), true).expect("migrate acknowledges the flip");

        assert!(!s.db.exists(), "db wiped");
        assert!(
            !std::path::Path::new(&format!("{}-wal", s.db.display())).exists(),
            "wal wiped"
        );
        assert!(!s.crdt.exists(), "crdt dir wiped");
        let body = std::fs::read_to_string(s.marker_dir.join("consolidator")).unwrap();
        assert!(body.contains("consolidator = direct"), "{body}");
    }

    #[test]
    fn ephemeral_in_memory_db_skips() {
        let turso = TursoDurableState::new(":memory:");
        guard_with_migrate(None, &projected(), &[&turso], false)
            .expect("ephemeral session skips the guard");
    }

    #[test]
    fn durable_state_without_marker_location_fails_loud() {
        let s = setup();
        let turso = TursoDurableState::new(&s.db);
        let err = guard_with_migrate(None, &projected(), &[&turso], false)
            .expect_err("durable state with nowhere to record the epoch must error");
        assert!(format!("{err:#}").contains("invariant 10"));
    }

    #[test]
    fn public_guard_reads_env_and_passes_first_boot() {
        let s = setup();
        let turso = TursoDurableState::new(&s.db);
        let loro = LoroDurableState::new(&s.crdt, true);
        guard_consolidator_epoch(Some(&s.marker_dir), &projected(), &[&turso, &loro])
            .expect("public guard first boot");
    }

    /// With an in-memory database the marker lies in the state folder of the
    /// vault, which other devices write. Whatever is at `.holon` and at the
    /// marker, the guard changes no file but its own marker in a real
    /// `.holon`, fails exactly when one of the two is not real and names
    /// that path, and passes once those names are gone. The data folder and
    /// the folders above it may be links.
    #[cfg(unix)]
    #[test]
    fn the_guard_changes_only_its_own_marker_in_a_real_state_folder() {
        use std::path::Path;
        use std::path::PathBuf;

        use proptest::prelude::*;
        use support::Entry;
        use support::Ground;
        use support::Kind;

        use crate::vault_lock::state_folder_support as support;

        /// The path through which the guard reaches the data folder.
        #[derive(Debug, Clone, Copy)]
        enum Reached {
            Direct,
            DataFolderIsALink,
            AFolderAboveIsALink,
        }
        const REACHED: [Reached; 3] = [
            Reached::Direct,
            Reached::DataFolderIsALink,
            Reached::AFolderAboveIsALink,
        ];

        const NAMES: [&str; 2] = [".holon", "consolidator"];
        /// The marker exists only in a real `.holon`.
        fn drawn(&(holon, marker, _): &(Kind, Kind, Reached)) -> Vec<(&'static str, Kind)> {
            let all = NAMES.into_iter().zip([holon, marker]);
            all.take(if holon == Kind::Real { 2 } else { 1 }).collect()
        }
        let linked_roots = REACHED[1..]
            .iter()
            .flat_map(|&via| [Kind::Real, Kind::Absent].map(|m| (Kind::Real, m, via)));
        let fixed = [1, 0]
            .into_iter()
            .flat_map(|name| {
                support::KINDS_LINKS_FIRST.map(|k| match name {
                    0 => (k, Kind::Real, Reached::Direct),
                    _ => (Kind::Real, k, Reached::Direct),
                })
            })
            .chain(linked_roots)
            .collect();
        support::check_each(
            &NAMES,
            fixed,
            (
                support::any_kind(),
                support::any_kind(),
                proptest::sample::select(REACHED.to_vec()),
            ),
            64,
            drawn,
            |(holon, marker, via)| {
                let temp = temp();
                let ground = Ground::lay(&temp.path().join("vault"), &temp.path().join("outside"));
                let loro_dir = ground.vault.join(".loro");
                std::fs::create_dir(&loro_dir).unwrap();
                let link = |to: &Path, name: &str| {
                    let at = temp.path().join(name);
                    std::os::unix::fs::symlink(to, &at).unwrap();
                    at
                };
                let data = match via {
                    Reached::Direct => ground.vault.clone(),
                    Reached::DataFolderIsALink => link(&ground.vault, "data"),
                    Reached::AFolderAboveIsALink => link(temp.path(), "up").join("vault"),
                };
                let state = data.join(".holon");
                let marker_path = state.join("consolidator");
                let own_state = ground.state();
                let own_marker = own_state.join("consolidator");
                let configured = projected();
                ground.plant(&state, holon, true, "");
                if holon == Kind::Real {
                    let text = format!("consolidator = {configured}\n");
                    ground.plant(&marker_path, marker, false, &text);
                }
                let paths = [state.clone(), marker_path.clone()];
                let bad: Vec<PathBuf> = drawn(&(holon, marker, via))
                    .into_iter()
                    .zip(&paths)
                    .filter(|((_, kind), _)| !kind.is_real_or_absent())
                    .map(|(_, path)| path.clone())
                    .collect();
                let own = |path: &Path, entry: &Entry| match entry {
                    Entry::Folder => *path == own_state,
                    Entry::File(_) => *path == own_marker,
                    _ => false,
                };
                let before = ground.others(own);
                let turso = TursoDurableState::new(":memory:");
                let loro = LoroDurableState::new(&loro_dir, true);
                let guard =
                    || guard_with_migrate(Some(&state), &configured, &[&turso, &loro], false);
                let result = guard();
                prop_assert_eq!(
                    &ground.others(own),
                    &before,
                    "the guard changed a file it does not own"
                );
                match result {
                    Ok(()) => prop_assert!(bad.is_empty(), "the guard passed {:?}", bad),
                    Err(err) => {
                        let message = format!("{err:#}");
                        prop_assert!(!bad.is_empty(), "a real marker was refused: {}", message);
                        prop_assert!(
                            message.contains("of Holon's own"),
                            "refused for another reason: {}",
                            message
                        );
                        support::names_a_bad_path(&message, &bad)?;
                        let holon_is_a_link = matches!(
                            holon,
                            Kind::LinkToFile
                                | Kind::LinkToFolderWithFiles
                                | Kind::Dangling
                                | Kind::LinkInsideTheVault
                        );
                        prop_assert!(
                            !holon_is_a_link || message.contains("real folder"),
                            "the refusal of a linked .holon does not say to put a real folder \
                             in its place: {}",
                            message
                        );
                        for path in &bad {
                            ground.unplant(path);
                        }
                        guard().map_err(|e| {
                            TestCaseError::fail(format!(
                                "the guard after the bad names were removed: {e:#}"
                            ))
                        })?;
                    }
                }
                Ok(())
            },
        );
    }

    /// The marker is staged in a new file beside it, in a state folder that
    /// other devices write. Whatever another device puts at the staging name
    /// between its naming and its making, the guard changes no file but its
    /// own marker, and the marker lands.
    #[cfg(all(unix, feature = "crash-injection"))]
    #[test]
    fn the_marker_is_staged_only_where_nothing_is() {
        use std::path::Path;

        use proptest::prelude::*;
        use support::Entry;
        use support::Ground;
        use support::Kind;

        use crate::vault_lock::state_folder_support as support;

        support::check_each_of(
            &support::STAGING_KINDS,
            &["marker"],
            support::STAGING_KINDS.to_vec(),
            support::any_staging_kind(),
            16,
            |&kind| vec![("marker", kind)],
            |kind| {
                let temp = temp();
                let ground = Ground::lay(&temp.path().join("vault"), &temp.path().join("outside"));
                let loro_dir = ground.vault.join(".loro");
                std::fs::create_dir(&loro_dir).unwrap();
                let state = ground.state();
                let marker = state.join("consolidator");
                let own = |path: &Path, entry: &Entry| match entry {
                    Entry::Folder => *path == state,
                    _ => *path == marker,
                };
                let before = ground.others(own);
                let staged = ground.plant_at_staging_names(temp.path(), kind);
                let configured = projected();
                let turso = TursoDurableState::new(":memory:");
                let loro = LoroDurableState::new(&loro_dir, true);
                let result = guard_with_migrate(Some(&state), &configured, &[&turso, &loro], false);
                let planted = staged.planted.lock().unwrap().clone();
                drop(staged);
                prop_assert_eq!(
                    planted.is_empty(),
                    kind == Kind::Absent,
                    "the marker was staged at no name"
                );
                let mut expected = before;
                expected.extend(planted);
                prop_assert_eq!(
                    &ground.others(own),
                    &expected,
                    "the guard changed a file it does not own"
                );
                result.map_err(|e| {
                    TestCaseError::fail(format!("the guard failed past {kind:?}: {e:#}"))
                })?;
                let body = std::fs::read_to_string(&marker).unwrap();
                prop_assert_eq!(
                    body.lines().next().unwrap(),
                    format!("consolidator = {configured}")
                );
                Ok(())
            },
        );
    }
}
