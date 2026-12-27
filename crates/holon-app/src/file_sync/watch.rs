use std::collections::BTreeSet;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use holon_api::Clock;
use holon_api::ClockExt;
use holon_file_sync::Event;
use holon_file_sync::types::FileKey;
use holon_filesystem::FileChange;
use holon_filesystem::FileChangeKind;
use holon_filesystem::FileChangeSource;
use holon_filesystem::vault_filter::VaultFilter;
use tokio::sync::Notify;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;
use tokio::sync::mpsc;

use super::run::Input;

const ARM_AGAIN: Duration = Duration::from_secs(5);
/// A try walks the folders of the vault.
const ARM_AGAIN_MOST: Duration = Duration::from_secs(60);

/// Runs until the loop ends. Arms the watcher again when the arming failed, and
/// when the vault is not the folder any more that it was armed on: the watcher
/// tells that, or the look at each `listing` finds it.
pub(super) async fn watch(
    root: PathBuf,
    source: Arc<dyn FileChangeSource>,
    mut changes: broadcast::Receiver<FileChange>,
    extensions: BTreeSet<String>,
    inbox: mpsc::UnboundedSender<Input>,
    clock: Arc<dyn Clock>,
    listing: Arc<Notify>,
) -> Input {
    // `None`: the watcher must be armed.
    let mut armed_with = None;
    let mut inputs = Vec::new();
    let mut refused = None;
    let mut wait = ARM_AGAIN;
    loop {
        for input in inputs.drain(..) {
            if inbox.send(input).is_err() {
                return Input::Unwatched("the loop ended".into());
            }
        }
        let Some((filter, armed_on)) = &mut armed_with else {
            if refused.is_some() {
                clock.sleep(wait).await;
                wait = (wait * 2).min(ARM_AGAIN_MOST);
            }
            let folder = folder_at(&root);
            if folder.is_none() {
                // This try costs nothing, and the vault can come back.
                wait = ARM_AGAIN;
            }
            let armed = {
                let (root, source) = (root.clone(), source.clone());
                // It takes seconds for a large folder on macOS.
                tokio::task::spawn_blocking(move || source.arm(&root))
                    .await
                    .expect("arming the watcher does not panic")
            };
            if let Err(e) = armed {
                let why = Some(format!("{}: {e}", root.display()));
                if refused != why {
                    refused = why;
                    inputs.extend(refused.clone().map(Input::Unwatched));
                }
                continue;
            }
            (refused, wait) = (None, ARM_AGAIN);
            armed_with = Some((VaultFilter::for_root(&root), folder));
            // The second one: a file can have changed after the last listing
            // read it and before the watcher heard anything.
            inputs.extend([Input::Watched, Input::Core(Event::WatchLost)]);
            continue;
        };
        let mut lost = false;
        let change = tokio::select! {
            change = changes.recv() => Some(change),
            () = listing.notified() => None,
        };
        match change {
            None => {
                lost = planted_faults::fault!(
                    "holon-app::a-listing-does-not-compare-the-vault-folder",
                    folder_at(&root) != *armed_on,
                    false
                )
            }
            Some(Ok(FileChange { path, kind, seq })) => {
                // FSEvents watches the path, inotify the folder that was there.
                lost = cfg!(not(target_os = "macos"))
                    && path == root
                    && matches!(kind, FileChangeKind::Remove);
                let from = match kind {
                    FileChangeKind::Rename { from } => Some(from),
                    FileChangeKind::Modify | FileChangeKind::Create | FileChangeKind::Remove => {
                        None
                    }
                };
                for path in from.iter().chain([&path]) {
                    if path
                        .file_name()
                        .is_some_and(|name| name == ".gitignore" || name == ".ignore")
                    {
                        *filter = VaultFilter::for_root(&root);
                        inputs.push(Input::Core(Event::WatchLost));
                    } else {
                        let event = event_of(&root, filter, &extensions, path);
                        inputs.extend(event.map(Input::Core));
                    }
                }
                inputs.push(Input::FileChangesHeard(seq));
            }
            Some(Err(RecvError::Lagged(missed))) => {
                tracing::warn!("{missed} changes of files were missed: the vault is listed");
                inputs.push(Input::Core(Event::WatchLost));
            }
            Some(Err(RecvError::Closed)) => return Input::Unwatched("the watcher ended".into()),
        }
        if lost && planted_faults::fault!("holon-app::the-watcher-is-not-armed-again", true, false)
        {
            armed_with = None;
        }
    }
}

/// The device and the number of the folder.
fn folder_at(root: &Path) -> Option<(u64, u64)> {
    // ALLOW(ok): the watcher is armed next, and that tells the error.
    let folder = std::fs::metadata(root).ok()?;
    Some((folder.dev(), folder.ino()))
}

/// What the core hears of a change at `path`. `None`: no page can be there.
fn event_of(
    root: &Path,
    filter: &VaultFilter,
    extensions: &BTreeSet<String>,
    path: &Path,
) -> Option<Event> {
    let Ok(inside) = path.strip_prefix(root) else {
        tracing::warn!("a change outside {}: {}", root.display(), path.display());
        return Some(Event::WatchLost);
    };
    if !filter.admits(path) {
        return None;
    }
    let ending = path.extension().and_then(|ending| ending.to_str());
    let is_page = ending.is_some_and(|ending| extensions.contains(&ending.to_ascii_lowercase()));
    // A folder can have a name like a page file; a look at it ends in a notice
    // that no later look takes away.
    if let (true, false, Some(file)) = (is_page, path.is_dir(), inside.to_str()) {
        let file = FileKey::parse(file).expect("a path below the vault is a key");
        return Some(Event::FileTouched(file));
    }
    // shortcut: a path that is gone counts as a folder, so each deleted file
    // that is no page costs a listing; the kind in `FileChange` would tell it.
    (path.is_dir() || !path.exists()).then_some(Event::WatchLost)
}
