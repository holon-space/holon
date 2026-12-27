//! A git or jj operation that runs in the folder of the vault is seen by its
//! real lock file.

use std::path::Path;
use std::path::PathBuf;
use std::process::Command;

use holon_file_sync::file_port::FilePort;
use holon_file_sync::file_port::Scope;
use holon_file_sync_ports::disk::DiskFiles;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Git {
    None,
    Folder,
    /// A linked worktree: `.git` is a file that names the folder.
    File,
    /// The same with a path from the folder of the `.git`.
    FileWithRelativePath,
}

fn git(at: &Path, args: &[&str]) -> String {
    let done = Command::new("git")
        .current_dir(at)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_SYSTEM", "/dev/null")
        .args(["-c", "user.name=test", "-c", "user.email=test@example.org"])
        .args(args)
        .output()
        .expect("start git");
    let said = String::from_utf8_lossy(&done.stderr);
    assert!(done.status.success(), "git {args:?}: {said}");
    String::from_utf8(done.stdout).unwrap().trim().to_string()
}

/// The top folder of a working copy below `place`, and the lock of its git.
fn working_copy(place: &Path, kind: Git) -> (PathBuf, Option<PathBuf>) {
    let main = place.join("main");
    std::fs::create_dir(&main).unwrap();
    if kind == Git::None {
        return (main, None);
    }
    git(&main, &["init", "-q"]);
    let top = if kind == Git::Folder {
        main
    } else {
        git(&main, &["commit", "-q", "--allow-empty", "-m", "first"]);
        git(&main, &["worktree", "add", "-q", "../linked"]);
        let top = place.join("linked");
        if kind == Git::FileWithRelativePath {
            let relative = "gitdir: ../main/.git/worktrees/linked\n";
            std::fs::write(top.join(".git"), relative).unwrap();
        }
        assert!(top.join(".git").is_file());
        top
    };
    // Git itself says where its lock is.
    let lock = git(&top, &["rev-parse", "--git-path", "index.lock"]);
    let lock = top.join(lock);
    (top, Some(lock))
}

/// All cases, so there is nothing to draw: each kind of `.git`, with and
/// without jj beside it, the vault at the top or below, and each lock there or
/// not.
#[test]
fn a_running_switch_is_seen_by_its_lock_file() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut seen = 0;
    for kind in [Git::None, Git::Folder, Git::File, Git::FileWithRelativePath] {
        for has_jj in [false, true] {
            let place = tempfile::tempdir().unwrap();
            let place = place.path().canonicalize().unwrap();
            let (top, git_lock) = working_copy(&place, kind);
            let jj_lock = has_jj.then(|| top.join(".jj/working_copy/working_copy.lock"));
            if let Some(lock) = &jj_lock {
                std::fs::create_dir_all(lock.parent().unwrap()).unwrap();
            }
            let locks: Vec<PathBuf> = git_lock.into_iter().chain(jj_lock).collect();
            for below in ["", "notes", "notes/deep"] {
                let vault = top.join(below);
                std::fs::create_dir_all(vault.join(".holon")).unwrap();
                std::fs::write(vault.join("page.org"), "* a\n").unwrap();
                let port = DiskFiles::open(&vault, ["org"]);
                let told = || {
                    let listing = rt.block_on(port.list(&Scope::Vault, None)).unwrap();
                    listing.switch_runs
                };
                let case = format!("{kind:?}, jj: {has_jj}, the vault is {below:?}");
                assert_eq!(told(), None, "{case}: no lock");
                for lock in &locks {
                    std::fs::write(lock, "").unwrap();
                    let told_lock = told().unwrap_or_else(|| panic!("{case}: {lock:?} not seen"));
                    let told_lock = Path::new(&told_lock).canonicalize().unwrap();
                    assert_eq!(told_lock, lock.canonicalize().unwrap(), "{case}");
                    std::fs::remove_file(lock).unwrap();
                    assert_eq!(told(), None, "{case}: the lock went");
                    seen += 1;
                }
            }
        }
    }
    assert_eq!(seen, 30, "locks that were seen");
}
