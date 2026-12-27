//! The ONE answer to "does the vault contain this path?".
//!
//! Native-only: the rule is defined as whatever `ignore`'s walk does, and
//! `ignore` does not build for wasm32. The wasm surface of this crate is the
//! port traits, so nothing there walks a vault to begin with.

use std::cmp::Reverse;
use std::fmt;
use std::path::Component;
use std::path::Path;
use std::path::PathBuf;

use ignore::Match;
use ignore::gitignore::Gitignore;
use ignore::gitignore::GitignoreBuilder;

use crate::vault_path::hidden_vault_segment;

/// Why a path is not part of the vault.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VaultRefusal {
    /// A dot-prefixed segment below the root (`ignore`'s `hidden(true)`).
    Hidden(String),
    /// A directory on the way down is a symlink. The walk does not follow
    /// links, so nothing beneath one is ever part of the vault.
    BeyondSymlink(PathBuf),
    /// A rule for `git` or `ignore` claims the path or a folder on the way down
    /// from the root. The root itself is never claimed.
    Gitignored(PathBuf),
}

impl fmt::Display for VaultRefusal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Hidden(segment) => write!(f, "hidden segment '{segment}'"),
            Self::BeyondSymlink(link) => write!(f, "beyond the symlink '{}'", link.display()),
            Self::Gitignored(rules) => write!(f, "gitignored by '{}'", rules.display()),
        }
    }
}

/// The ONE answer to "does the vault contain this path?", shared by every leg
/// that asks.
///
/// Three legs decide vault membership — the boot walk
/// ([`crate::fs_port::walk_directory`]), the live file watcher, and the
/// harness's in-memory scan — and a path only some of them accept is a path
/// whose document exists in some boots and not others. The walk delegates to
/// `ignore::WalkBuilder`; the other two have no walk to delegate to, so they
/// ask this filter, which restates the walk's rules once against the SAME
/// `ignore` machinery rather than re-deriving them per call site.
///
/// Built once per root: the rules are read from disk at construction, exactly
/// as the walk reads them at the start of each walk.
pub struct VaultFilter {
    root: PathBuf,
    /// `root` without links: the rules above the vault count for this path.
    real_root: PathBuf,
    /// The first one that says anything about a path decides.
    rules: Vec<Rules>,
    /// The folders at or above the root, or in the vault, that are a
    /// repository.
    repositories: Vec<PathBuf>,
}

/// In the order in which they decide.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum RulesOf {
    /// `.ignore`, which counts without a repository too.
    Ignore,
    /// `.gitignore`
    Git,
    /// `.git/info/exclude`
    Repository,
    /// The global excludes of the user.
    User,
}

/// The rules of one file.
struct Rules {
    of: RulesOf,
    /// They count for what is below this folder.
    folder: PathBuf,
    source: PathBuf,
    matcher: Gitignore,
}

impl VaultFilter {
    pub fn for_root(root: &Path) -> Self {
        let mut filter = Self {
            root: root.to_path_buf(),
            real_root: root.to_path_buf(),
            rules: Vec::new(),
            repositories: Vec::new(),
        };
        // The folder of a vault in memory is not on the disk: no rules.
        if let Ok(real_root) = root.canonicalize() {
            filter.real_root = real_root;
            filter.read_rules();
        }
        filter
    }

    pub fn admits(&self, path: &Path) -> bool {
        self.refusal(path).is_none()
    }

    /// The reason `path` is out of the vault's reach, or `None` when it is
    /// ingestable.
    pub fn refusal(&self, path: &Path) -> Option<VaultRefusal> {
        if let Some(segment) = hidden_vault_segment(&self.root, path) {
            return Some(VaultRefusal::Hidden(segment));
        }
        if let Some(link) = self.unfollowed_symlink(path) {
            return Some(VaultRefusal::BeyondSymlink(link));
        }
        // ALLOW(ok): a path outside the root is refused as un-contained by
        // whoever holds the containment proof.
        let below = path.strip_prefix(&self.root).ok()?;
        let mut entry = self.real_root.clone();
        let mut segments = below.components().peekable();
        while let Some(segment) = segments.next() {
            entry.push(segment);
            let is_dir = segments.peek().is_some() || path.is_dir();
            if let Some(rules) = self.ignored_by(&entry, is_dir) {
                return Some(VaultRefusal::Gitignored(rules.source.clone()));
            }
        }
        None
    }

    /// The rules that ignore `entry` itself, whatever they say of its folder.
    fn ignored_by(&self, entry: &Path, is_dir: bool) -> Option<&Rules> {
        let folder = entry.parent().expect("an entry is below the root");
        let holds = |outer: &Path| folder.starts_with(outer);
        // The rules above the nearest repository do not count in it.
        let repository = (self.repositories.iter())
            .filter(|repository| holds(repository))
            .max_by_key(|repository| repository.components().count());
        let counts = |rules: &Rules| match rules.of {
            RulesOf::Ignore => true,
            RulesOf::Git | RulesOf::Repository => {
                repository.is_some_and(|repository| rules.folder.starts_with(repository))
            }
            RulesOf::User => repository.is_some(),
        };
        for rules in &self.rules {
            if !holds(&rules.folder) || !counts(rules) {
                continue;
            }
            match rules.matcher.matched(entry, is_dir) {
                Match::None => {}
                Match::Ignore(_) => return Some(rules),
                Match::Whitelist(_) => {
                    planted_faults::fault!(
                        "holon-filesystem::a-rule-that-takes-back-does-not-count",
                        return None,
                        ()
                    );
                }
            }
        }
        None
    }

    fn read_rules(&mut self) {
        let below = ignore::WalkBuilder::new(&self.real_root)
            .build()
            .flatten()
            .filter(|entry| entry.file_type().is_some_and(|kind| kind.is_dir()))
            .map(ignore::DirEntry::into_path);
        let above = self.real_root.ancestors().skip(1).map(Path::to_path_buf);
        for folder in above.chain(below).collect::<Vec<_>>() {
            for (of, name) in [
                (RulesOf::Ignore, ".ignore"),
                (RulesOf::Git, ".gitignore"),
                // shortcut: not found where `.git` is a file (a worktree), so
                // the vault has more files than the walk; follow its `gitdir:`
                // when someone keeps a vault there and uses this file.
                (RulesOf::Repository, ".git/info/exclude"),
            ] {
                let source = folder.join(name);
                let mut rules = GitignoreBuilder::new(&folder);
                // As in the walk, a line that is no rule leaves the others.
                rules.add(&source);
                if let Ok(matcher) = rules.build() {
                    self.add(of, folder.clone(), source, matcher);
                }
            }
            if folder.join(".git").exists() || folder.join(".jj").exists() {
                self.repositories.push(folder);
            }
        }
        let (user, _) = Gitignore::global();
        self.add(RulesOf::User, "".into(), "<global excludes>".into(), user);
        // The deepest folder first.
        self.rules
            .sort_by_key(|rules| (rules.of, Reverse(rules.folder.components().count())));
    }

    fn add(&mut self, of: RulesOf, folder: PathBuf, source: PathBuf, matcher: Gitignore) {
        if !matcher.is_empty() {
            self.rules.push(Rules {
                of,
                folder,
                source,
                matcher,
            });
        }
    }

    /// The first symlinked DIRECTORY between the root and `path`.
    ///
    /// `path` itself is exempt: the walk yields a symlink to a plain file as a
    /// file, and only refuses to DESCEND through one.
    fn unfollowed_symlink(&self, path: &Path) -> Option<PathBuf> {
        // A path outside the root crosses none of the root's own links; it is
        // already refused as un-contained by whoever holds the containment
        // proof.
        let Ok(below) = path.strip_prefix(&self.root) else {
            return None;
        };
        let mut segments: Vec<Component<'_>> = below.components().collect();
        segments.pop();
        let mut walked = self.root.clone();
        for segment in segments {
            walked.push(segment);
            if std::fs::symlink_metadata(&walked).is_ok_and(|m| m.file_type().is_symlink()) {
                return Some(walked);
            }
        }
        None
    }
}

#[cfg(all(test, unix))]
mod tests {
    use std::collections::BTreeSet;

    use tempfile::TempDir;

    use super::*;
    use crate::FileSystem;

    /// What each leg answers for `corpus`, in the order walk / watcher /
    /// harness scan. Disk setup is the caller's — the harness leg populates its
    /// own in-memory vault from the same corpus.
    async fn every_legs_verdict(root: &Path, corpus: &[&str]) -> [BTreeSet<PathBuf>; 3] {
        let filter = VaultFilter::for_root(root);
        let pages = |files: Vec<PathBuf>| -> BTreeSet<PathBuf> {
            files
                .into_iter()
                .filter(|p| p.extension().is_some_and(|ending| ending == "org"))
                .collect()
        };

        let walked = pages(crate::fs_port::walk_directory(root).files);

        let watched = corpus
            .iter()
            .map(|rel| root.join(rel))
            .filter(|p| filter.admits(p))
            .collect();

        let memory = crate::InMemoryFileSystem::new();
        memory.mkdir_all(root);
        for rel in corpus {
            let path = root.join(rel);
            memory.mkdir_all(path.parent().unwrap());
            FileSystem::write(&memory, &path, b"* H").await.unwrap();
        }
        let scanned = pages(
            FileSystem::scan_directory(&memory, root)
                .await
                .unwrap()
                .files,
        );

        [walked, watched, scanned]
    }

    fn assert_legs_agree(legs: [BTreeSet<PathBuf>; 3]) {
        let [walked, watched, scanned] = legs;
        assert_eq!(
            watched,
            walked,
            "the watcher forwards paths the boot walk skips — those files are \
             ingested only once they change, so the store holds documents no \
             boot would ever have loaded; watcher-only: {:?}",
            watched.difference(&walked).collect::<Vec<_>>()
        );
        assert_eq!(
            scanned,
            walked,
            "the harness's vault holds files production's walk never sees, so no \
             test can reproduce what production ingests; harness-only: {:?}",
            scanned.difference(&walked).collect::<Vec<_>>()
        );
    }

    fn seed(root: &Path, relative_paths: &[&str], contents: &str) {
        for rel in relative_paths {
            let path = root.join(rel);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(&path, contents).unwrap();
        }
    }

    /// A vault root that is a git repository — gitignore rules only bind inside
    /// one (`ignore`'s `require_git` default), so a fixture without `.git`
    /// measures the wrong walk.
    fn vault_repo() -> (TempDir, PathBuf) {
        let temp = TempDir::new().unwrap();
        let root = std::fs::canonicalize(temp.path()).unwrap();
        std::fs::create_dir_all(root.join(".git")).unwrap();
        (temp, root)
    }

    #[tokio::test]
    async fn every_leg_agrees_on_every_dot_directory() {
        let (_temp, root) = vault_repo();
        let corpus = [
            "A.org",
            "Projects/Holon/Now.org",
            ".claude/worktrees/agent-x/Projects/Holon/Now.org",
            ".obsidian/A.org",
            ".logseq/A.org",
            ".git/A.org",
            ".jj/A.org",
        ];
        seed(&root, &corpus, "* H");

        assert_legs_agree(every_legs_verdict(&root, &corpus).await);
    }

    /// The same drift one axis over: the walk reads every `.gitignore` on the
    /// way down, the watcher read only the root's, so a file a NESTED
    /// `.gitignore` excludes was invisible at boot and ingested on every touch.
    #[tokio::test]
    async fn every_leg_agrees_on_a_nested_gitignore() {
        let (_temp, root) = vault_repo();
        seed(&root, &[".gitignore"], "vendor/\n");
        seed(&root, &["sub/.gitignore"], "scratch.org\n");
        let corpus = [
            "A.org",
            "sub/Keep.org",
            "sub/scratch.org",
            "vendor/dep.org",
            "sub/deeper/scratch.org",
        ];
        seed(&root, &corpus, "* H");

        let legs = every_legs_verdict(&root, &corpus).await;
        assert!(
            !legs[0].contains(&root.join("sub/scratch.org")),
            "fixture is wrong: the boot walk must skip the nested-gitignored file"
        );
        assert_legs_agree(legs);
    }

    /// The walk does not follow links. Everything BENEATH a symlinked directory
    /// is therefore outside the vault — including a link that points into a
    /// hidden directory, the shape an agent workspace mirror takes. A link to a
    /// plain sibling file is a different case: the walk yields it as a file, so
    /// the vault contains it.
    #[tokio::test]
    async fn every_leg_agrees_across_symlinks() {
        let (_temp, root) = vault_repo();
        seed(
            &root,
            &["A.org", ".claude/worktrees/agent-x/Mirrored.org"],
            "* H",
        );
        std::os::unix::fs::symlink(root.join(".claude/worktrees/agent-x"), root.join("mirror"))
            .unwrap();
        std::os::unix::fs::symlink(root.join("A.org"), root.join("Alias.org")).unwrap();

        let corpus = ["A.org", "Alias.org", "mirror/Mirrored.org"];
        let legs = every_legs_verdict(&root, &corpus).await;
        assert!(
            legs[0].contains(&root.join("Alias.org")),
            "fixture is wrong: the boot walk yields a symlink to a plain file"
        );
        assert!(
            !legs[0].contains(&root.join("mirror/Mirrored.org")),
            "fixture is wrong: the boot walk must not descend through a symlink"
        );
        assert_legs_agree(legs);
    }
}
