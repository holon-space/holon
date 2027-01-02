//! Architecture rules — thin wrapper around `archlint`.
//!
//! All rule logic lives in `archlint/` at the repo root (Python + ast-grep
//! YAML + ripgrep TOML smells). This test just shells out to it so the rules
//! also run from `cargo test --workspace` (CI integration).
//!
//! See `devlog/2026-05-05-archlint-prototype.md` for the rule catalogue and
//! parity matrix. To suppress a rule on a specific line, add
//! `// ALLOW(<tag>): <reason>` (the accepted tag is documented in each
//! rule's diagnostic message).

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::path::Path;
use std::path::PathBuf;
use std::process::Command;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use proc_macro2::Delimiter;
use proc_macro2::Group;
use proc_macro2::Ident;
use proc_macro2::TokenStream;
use proc_macro2::TokenTree;
use syn::ext::IdentExt;

fn repo_root() -> PathBuf {
    PathBuf::from(
        std::env::var("CARGO_MANIFEST_DIR").expect("cargo sets CARGO_MANIFEST_DIR at run time"),
    )
    .parent()
    .and_then(|p| p.parent())
    .expect("repo root above crates/holon-architecture-tests")
    .to_path_buf()
}

#[test]
fn archlint_all_passes() {
    let root = repo_root();
    let archlint = root.join("archlint").join("archlint");
    assert!(
        archlint.exists(),
        "archlint script not found at {} — repo layout broken",
        archlint.display(),
    );

    let output = Command::new(&archlint)
        .arg("--all")
        .current_dir(&root)
        .output()
        .expect("failed to spawn archlint");

    if !output.status.success() {
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        panic!(
            "archlint --all reported architecture violations.\nExit code: {:?}\n\n=== stderr \
             ===\n{}\n=== stdout ===\n{}\n",
            output.status.code(),
            stderr,
            stdout,
        );
    }
}

const NO_HOLON_CRATE: &[&str] = &["holon", "workspace-hack"];
const NO_LORO_CRATE: &[&str] = &["holon-loro"];

/// The crate names of the dependencies that `package` declares, whatever key
/// renames them: every kind, every target, optional ones too. Read from cargo,
/// so each form that cargo accepts counts.
fn direct_dependencies(manifest: &Path, package: &str) -> Vec<String> {
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--no-deps",
            "--offline",
            "--format-version",
            "1",
            "--manifest-path",
        ])
        .arg(manifest)
        .output()
        .expect("run cargo metadata");
    assert!(
        output.status.success(),
        "cargo metadata of {} failed:\n{}",
        manifest.display(),
        String::from_utf8_lossy(&output.stderr),
    );
    let metadata: serde_json::Value =
        serde_json::from_slice(&output.stdout).expect("cargo metadata prints JSON");
    let packages = metadata["packages"].as_array().expect("a package list");
    packages
        .iter()
        .find(|p| p["name"] == package)
        .unwrap_or_else(|| panic!("{} has no package `{package}`", manifest.display()))["dependencies"]
        .as_array()
        .expect("a dependency list")
        .iter()
        .map(|d| d["name"].as_str().expect("a dependency name").to_owned())
        .collect()
}

/// The direct dependencies of `package` whose name starts with one of
/// `prefixes`.
fn forbidden_dependencies(manifest: &Path, package: &str, prefixes: &[&str]) -> Vec<String> {
    direct_dependencies(manifest, package)
        .into_iter()
        .filter(|name| prefixes.iter().any(|prefix| name.starts_with(prefix)))
        .collect()
}

/// petri-workflow is the L1 layer of docs/Architecture/PetriNetLayers.md: it
/// builds without Holon.
#[test]
fn petri_workflow_depends_on_no_holon_crate() {
    let offenders = forbidden_dependencies(
        &repo_root().join("Cargo.toml"),
        "petri-workflow",
        NO_HOLON_CRATE,
    );

    assert!(
        offenders.is_empty(),
        "crates/petri-workflow/Cargo.toml declares a Holon or workspace-hack dependency: {offenders:?}"
    );
}

/// `holon-frontend` must never depend on `holon-loro` (D172.a, F1a layering).
///
/// The read model's port lives in `holon-api`, which already owns `LiveData`
/// and `group_by`; `holon-loro` implements it and `holon-app` wires
/// it. A frontend that reached for the producer directly would bind the UI to
/// one storage backend and make the SqlOnly producer (F3) unimplementable —
/// and it would do so invisibly, because the code would compile and work in
/// the Loro config that every developer runs.
///
/// Checked at the manifest, not at `use` sites: without the dependency no
/// `use holon_loro` can exist, so this is the edge itself rather than one of
/// its symptoms.
#[test]
fn holon_frontend_does_not_depend_on_holon_loro() {
    let offenders = forbidden_dependencies(
        &repo_root().join("Cargo.toml"),
        "holon-frontend",
        NO_LORO_CRATE,
    );

    assert!(
        offenders.is_empty(),
        "crates/holon-frontend/Cargo.toml declares a dependency on holon-loro: {offenders:?}.\n\
         The frontend reads the block read model through the `BlockDeltaSource` port in \
         holon-api; holon-loro is one producer of it (holon-app wires them). Depending on the \
         producer directly pins the UI to the CRDT backend and blocks F3's SqlOnly producer."
    );
}

/// `petri-net` is a kernel publishable alone: no Holon crate and no
/// `workspace-hack` in any of its dependency tables. Checked at the manifest
/// for the same reason as the rule above.
#[test]
fn petri_net_depends_on_no_holon_crate() {
    let offenders =
        forbidden_dependencies(&repo_root().join("Cargo.toml"), "petri-net", NO_HOLON_CRATE);

    assert!(
        offenders.is_empty(),
        "crates/petri-net/Cargo.toml declares a Holon or workspace-hack dependency: {offenders:?}.\n\
         petri-net is the L0 kernel of docs/Architecture/PetriNetLayers.md and must build alone."
    );
}

/// A path in the temp dir that no other call gets, also not from another thread
/// of this process.
fn own_temp_path(name: &str) -> PathBuf {
    static CALLS: AtomicUsize = AtomicUsize::new(0);
    let call = CALLS.fetch_add(1, Ordering::Relaxed);
    std::env::temp_dir().join(format!("{name}-{}-{call}", std::process::id()))
}

/// A workspace in the temp dir with one stub crate per name of `STUB_CRATES`
/// and `package`, whose manifest goes on with `text` after its `[package]`
/// keys. Returns the root manifest, whose shared dependencies are `shared`.
fn manifest_rig(package: &str, shared: &str, text: &str) -> PathBuf {
    let root = own_temp_path("archtest-manifests");
    if root.exists() {
        std::fs::remove_dir_all(&root).expect("remove the rig of an ended process");
    }
    for name in STUB_CRATES.iter().chain([&package]) {
        let dir = root.join("crates").join(name);
        std::fs::create_dir_all(dir.join("src")).expect("create a rig crate");
        std::fs::write(dir.join("src/lib.rs"), "").expect("write a rig crate's lib");
        let rest = if *name == package { text } else { "" };
        std::fs::write(
            dir.join("Cargo.toml"),
            format!(
                "[package]\nname = \"{name}\"\nversion = \"0.1.0\"\nedition = \"2024\"\n{rest}\n"
            ),
        )
        .expect("write a rig crate's manifest");
    }
    let manifest = root.join("Cargo.toml");
    std::fs::write(
        &manifest,
        format!(
            "[workspace]\nresolver = \"2\"\nmembers = [\"crates/*\"]\n\n\
             [workspace.dependencies]\n{shared}\n"
        ),
    )
    .expect("write the rig's root manifest");
    manifest
}

const STUB_CRATES: &[&str] = &[
    "plain",
    "holon-api",
    "holon-loro",
    "holon-loro-wiring",
    "holon-org-format",
    "workspace-hack",
];

fn remove_manifest_rig(manifest: &Path) {
    std::fs::remove_dir_all(manifest.parent().expect("the rig root")).expect("remove the rig");
}

/// Each way to write a dependency on `name` in the table `table`: a label, the
/// line for the root's shared dependencies, the text for the crate.
fn dependency_forms(table: &str, name: &str) -> Vec<(&'static str, String, String)> {
    let mut forms = vec![
        (
            "inline path",
            String::new(),
            format!("[{table}]\n{name} = {{ path = \"../{name}\" }}"),
        ),
        (
            "workspace key",
            format!("{name} = {{ path = \"crates/{name}\" }}"),
            format!("[{table}]\n{name}.workspace = true"),
        ),
        (
            "table header",
            String::new(),
            format!("[{table}.{name}]\npath = \"../{name}\""),
        ),
        (
            "quoted key",
            String::new(),
            format!("[{table}]\n\"{name}\" = {{ path = \"../{name}\" }}"),
        ),
        (
            "rename",
            String::new(),
            format!("[{table}]\nrenamed = {{ package = \"{name}\", path = \"../{name}\" }}"),
        ),
        (
            "rename without spaces",
            String::new(),
            format!("[{table}]\nrenamed={{package=\"{name}\",path=\"../{name}\"}}"),
        ),
        (
            "rename in the root manifest",
            format!("renamed = {{ package = \"{name}\", path = \"crates/{name}\" }}"),
            format!("[{table}]\nrenamed.workspace = true"),
        ),
    ];
    // Cargo refuses an optional dev-dependency.
    if table != "dev-dependencies" {
        forms.push((
            "optional",
            String::new(),
            format!(
                "[{table}]\n{name} = {{ path = \"../{name}\", optional = true }}\n\n\
                 [features]\nextra = [\"dep:{name}\"]"
            ),
        ));
    }
    forms
}

/// The full product of form, table and name, each beside an allowed
/// dependency, so there is nothing left to draw at random.
#[test]
fn a_forbidden_dependency_is_found_in_every_manifest_form() {
    let tables = [
        "dependencies",
        "dev-dependencies",
        "build-dependencies",
        "target.'cfg(unix)'.dependencies",
        "target.'cfg(windows)'.dependencies",
    ];
    let guards = [
        ("petri-net", NO_HOLON_CRATE, ["holon-api", "workspace-hack"]),
        (
            "holon-frontend",
            NO_LORO_CRATE,
            ["holon-loro", "holon-loro-wiring"],
        ),
    ];
    let mut wrong = Vec::new();
    for (package, prefixes, names) in guards {
        for name in names {
            for table in tables {
                for (form, shared, text) in dependency_forms(table, name) {
                    let case = format!("{package}: `{name}` in [{table}] as {form}");
                    println!("case {case}");
                    let text = format!("[dependencies.plain]\npath = \"../plain\"\n\n{text}");
                    let manifest = manifest_rig(package, &shared, &text);
                    let found = forbidden_dependencies(&manifest, package, prefixes);
                    remove_manifest_rig(&manifest);
                    if found != [name] {
                        println!("RED  {case}: found {found:?}");
                        wrong.push(case);
                    }
                }
            }
        }
    }
    assert!(
        wrong.is_empty(),
        "{} manifest forms got a wrong verdict:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// Two rigs that exist at the same time, each with its own forbidden crate:
/// every ordered pair, so there is nothing left to draw at random.
fn rig_pairs() -> Vec<[&'static str; 2]> {
    let names = ["holon-api", "holon-loro", "workspace-hack"];
    names
        .iter()
        .flat_map(|&a| names.map(|b| [a, b]))
        .filter(|[a, b]| a != b)
        .collect()
}

/// `cargo test` runs the tests of this file as threads of one process.
#[test]
fn two_rigs_of_one_process_do_not_share_a_folder() {
    let mut wrong = Vec::new();
    for pair in rig_pairs() {
        println!("case {pair:?}");
        let manifests = pair.map(|name| {
            let text = format!("[dependencies]\n{name} = {{ path = \"../{name}\" }}");
            manifest_rig("petri-net", "", &text)
        });
        let found =
            [0, 1].map(|i| forbidden_dependencies(&manifests[i], "petri-net", NO_HOLON_CRATE));
        for manifest in manifests.iter().filter(|m| m.exists()) {
            remove_manifest_rig(manifest);
        }
        if found != pair.map(|name| vec![name.to_owned()]) {
            println!("RED  {pair:?}: found {found:?}");
            wrong.push(pair);
        }
    }
    assert!(wrong.is_empty(), "rigs that changed each other: {wrong:?}");
}

fn panic_text<T>(run: impl FnOnce() -> T) -> Option<String> {
    let panic = std::panic::catch_unwind(std::panic::AssertUnwindSafe(run)).err()?;
    Some(
        panic
            .downcast::<String>()
            .map_or_else(|_| "a panic without a formatted text".into(), |text| *text),
    )
}

/// The near misses of the forms above, and the inputs that have no verdict.
#[test]
fn a_dependency_guard_judges_the_crate_and_not_the_text() {
    let mut wrong = Vec::new();
    let mut judge = |case: &str, package: &str, prefixes: &[&str], text: &str, want: &[&str]| {
        println!("case {case}");
        let manifest = manifest_rig(package, "", text);
        let mut found = forbidden_dependencies(&manifest, package, prefixes);
        remove_manifest_rig(&manifest);
        found.sort();
        if found != want {
            println!("RED  {case}: found {found:?}");
            wrong.push(format!("{case}: found {found:?}, want {want:?}"));
        }
    };
    judge(
        "an allowed Holon crate",
        "holon-frontend",
        NO_LORO_CRATE,
        "[dependencies]\nholon-org-format = { path = \"../holon-org-format\" }",
        &[],
    );
    judge(
        "a Holon key that renames a foreign crate",
        "petri-net",
        NO_HOLON_CRATE,
        "[dependencies]\nholon-x = { package = \"serde\", version = \"1\" }",
        &[],
    );
    judge(
        "the name in a comment and in the description",
        "petri-net",
        NO_HOLON_CRATE,
        "description = \"\"\"\nholon-api = 1\n\"\"\"\n# holon-api = { path = \"../holon-api\" }",
        &[],
    );
    judge("no dependencies", "petri-net", NO_HOLON_CRATE, "", &[]);
    judge(
        "two forbidden crates",
        "petri-net",
        NO_HOLON_CRATE,
        "[dependencies]\nholon-api = { path = \"../holon-api\" }\n\
         [dev-dependencies]\nworkspace-hack = { path = \"../workspace-hack\" }",
        &["holon-api", "workspace-hack"],
    );

    let failures = [
        (
            "a package that does not exist",
            "",
            "petri-nut",
            "petri-nut",
        ),
        (
            "a manifest that does not parse",
            "[dependencies",
            "petri-net",
            "crates/petri-net/Cargo.toml",
        ),
    ];
    for (case, text, asked, named) in failures {
        println!("case {case}");
        let manifest = manifest_rig("petri-net", "", text);
        let panic = panic_text(|| forbidden_dependencies(&manifest, asked, NO_HOLON_CRATE));
        remove_manifest_rig(&manifest);
        if !panic.as_ref().is_some_and(|text| text.contains(named)) {
            println!("RED  {case}: panic {panic:?}");
            wrong.push(format!(
                "{case}: panic {panic:?}, want one that names {named}"
            ));
        }
    }
    assert!(wrong.is_empty(), "wrong verdicts:\n{}", wrong.join("\n"));
}

fn rust_sources(dir: &Path, out: &mut Vec<PathBuf>) {
    for entry in std::fs::read_dir(dir).expect("readable source dir") {
        let path = entry.expect("readable dir entry").path();
        if path.is_dir() {
            if path.file_name().is_some_and(|n| n == "target") {
                continue;
            }
            rust_sources(&path, out);
        } else if path.extension().is_some_and(|e| e == "rs") {
            out.push(path);
        }
    }
}

fn tokens(file: &str, src: &str) -> TokenStream {
    src.parse().unwrap_or_else(|e: proc_macro2::LexError| {
        panic!(
            "{file}:{} does not parse as Rust: {e}",
            e.span().start().line
        )
    })
}

/// Calls `visit` with the token sequence of `stream`, then with that of each
/// group in it, at every depth. Comments are gone and a literal is one token,
/// so only code matches. A name behind a renamed import, a constant or a
/// `concat!` passes unseen.
fn walk(stream: TokenStream, visit: &mut dyn FnMut(&[TokenTree])) {
    let sequence: Vec<TokenTree> = stream.into_iter().collect();
    visit(&sequence);
    for token in sequence {
        if let TokenTree::Group(group) = token {
            walk(group.stream(), visit);
        }
    }
}

fn is_ident(token: &TokenTree, name: &str) -> bool {
    matches!(token, TokenTree::Ident(ident) if ident.unraw() == name)
}

fn is_punct(token: &TokenTree, c: char) -> bool {
    matches!(token, TokenTree::Punct(punct) if punct.as_char() == c)
}

fn is_string(token: &TokenTree, value: &str) -> bool {
    matches!(token, TokenTree::Literal(_))
        && syn::parse2::<syn::LitStr>(token.clone().into()).is_ok_and(|s| s.value() == value)
}

/// Each `name ! group` in `sequence`, with the position of the name.
fn macro_calls(sequence: &[TokenTree]) -> impl Iterator<Item = (usize, &Ident, &Group)> {
    sequence
        .windows(3)
        .enumerate()
        .filter_map(|(at, window)| match window {
            [TokenTree::Ident(name), bang, TokenTree::Group(group)] if is_punct(bang, '!') => {
                Some((at, name, group))
            }
            _ => None,
        })
}

/// The lines of the `holon_latency` targets in `src` whose event is below INFO.
fn latency_events_below_info(file: &str, src: &str) -> Vec<usize> {
    let mut found = Vec::new();
    // Not the target's value: an escape in the literal hides it from the text.
    if !src.contains("target") {
        return found;
    }
    walk(tokens(file, src), &mut |sequence| {
        for (_, name, group) in macro_calls(sequence) {
            let arguments: Vec<TokenTree> = group.stream().into_iter().collect();
            let Some(target) = arguments.windows(3).find(|w| {
                is_ident(&w[0], "target")
                    && (is_punct(&w[1], ':') || is_punct(&w[1], '='))
                    && is_string(&w[2], "holon_latency")
            }) else {
                continue;
            };
            let level_below_info = arguments.windows(4).any(|w| {
                is_ident(&w[0], "Level")
                    && is_punct(&w[1], ':')
                    && is_punct(&w[2], ':')
                    && (is_ident(&w[3], "DEBUG") || is_ident(&w[3], "TRACE"))
            });
            if level_below_info || name.unraw() == "debug" || name.unraw() == "trace" {
                found.push(target[0].span().start().line);
            }
        }
    });
    found
}

/// `holon_latency` events must be emitted at INFO or above.
///
/// The turso fork's `workspace-hack` enables `tracing/release_max_level_info`,
/// which feature-unifies across the whole graph: a `debug!`/`trace!` callsite
/// is compiled OUT of every release binary. A `holon_latency` event below INFO
/// therefore cannot reach `LatencySloLayer` — nor the log — in the release
/// build Martin dogfoods, whatever `HOLON_LATENCY_SLO` says. Default log
/// volume is held by the `holon_latency` EnvFilter directive in
/// `holon_frontend::logging`, not by the callsite level.
#[test]
fn latency_events_are_emitted_above_the_release_level_ceiling() {
    let root = repo_root();
    let mut files = Vec::new();
    rust_sources(&root.join("crates"), &mut files);
    rust_sources(&root.join("frontends"), &mut files);

    let mut offenders = Vec::new();
    for file in &files {
        let src = std::fs::read_to_string(file).expect("readable rust source");
        for line in latency_events_below_info(&file.display().to_string(), &src) {
            offenders.push(format!("{}:{line}", file.display()));
        }
    }

    assert!(
        offenders.is_empty(),
        "these `holon_latency` events are emitted below INFO, so \
         `tracing/release_max_level_info` (from the turso workspace-hack) \
         compiles them out of every release build and the latency-SLO oracle \
         goes silent there:\n{}\n",
        offenders.join("\n"),
    );
}

/// Every `EnvFilter` in the workspace must suppress `holon_latency`.
///
/// The stage events are INFO, and `holon=info` prefix-matches `holon_latency`,
/// so a self-built filter silently turns a normal run into hundreds of timing
/// lines. The one definition that gets this right is
/// `holon_frontend::logging::env_filter_with_default`; a site that cannot call
/// it must name the target in its own spec, or carry
/// `ALLOW(latency-filter): <reason>`.
#[test]
fn latency_target_is_suppressed_by_every_filter_builder() {
    let root = repo_root();
    let owner = root.join("crates/holon-frontend/src/logging.rs");
    let mut files = Vec::new();
    rust_sources(&root.join("crates"), &mut files);
    rust_sources(&root.join("frontends"), &mut files);

    let discharges = [
        "env_filter_with_default",
        "logging::env_filter",
        "holon_latency",
        "ALLOW(latency-filter)",
    ];
    let mut offenders = Vec::new();
    for file in files.iter().filter(|f| **f != owner) {
        // Scope: subscribers whose output a user sees (`src/`, `examples/`). A
        // `tests/` binary's filter governs only that test's own output.
        if file.components().any(|c| c.as_os_str() == "tests") {
            continue;
        }
        let src = std::fs::read_to_string(file).expect("readable rust source");
        if !src.contains("EnvFilter::") {
            continue;
        }
        if !discharges.iter().any(|d| src.contains(d)) {
            offenders.push(file.display().to_string());
        }
    }

    assert!(
        offenders.is_empty(),
        "these files build their own `EnvFilter` without suppressing the \
         `holon_latency` target, so the INFO stage events land in their \
         default output — route them through \
         `holon_frontend::logging::env_filter_with_default`:\n{}\n",
        offenders.join("\n"),
    );
}

/// Calls of `WriteTxn::doc()`, which runs under the held write guard. Pinned
/// per file, so a `txn.doc()` anywhere else still counts as an escape.
const WRITE_TXN_DOC_SITES: &[(&str, usize)] = &[
    // The file sync hands the locked document to its reader.
    ("crates/holon-file-sync-ports/src/loro_store/mod.rs", 1),
    // A scratch document that proves a change.
    ("crates/holon-file-sync-ports/src/loro_store/proof.rs", 1),
    (
        "crates/holon-file-sync-ports/tests/loro_store/a_line_moves_between_two_documents.rs",
        12,
    ),
    (
        "crates/holon-file-sync-ports/tests/loro_store/how_long_the_store_takes.rs",
        1,
    ),
    ("crates/holon-file-sync-ports/tests/loro_store/setup.rs", 1),
    (
        "crates/holon-file-sync-ports/tests/loro_store/the_port_tells_only_what_the_store_holds.rs",
        1,
    ),
    (
        "crates/holon-file-sync-ports/tests/loro_store/two_devices_edit_one_store.rs",
        2,
    ),
    ("crates/holon-file-sync-ports/tests/three_stores/mod.rs", 2),
    ("crates/holon-loro/src/loro_share_backend.rs", 5),
    // The batch that brings a share's lines home: the mount's place, and the
    // mount's delete.
    (
        "crates/holon-loro/src/loro_share_backend/owner_unshare.rs",
        2,
    ),
    // The target of the copy, which takes the open batch as its argument.
    ("crates/holon-loro/src/subtree_copy.rs", 1),
    (
        "crates/holon-loro/src/loro_share_backend/tests/owner_keeps_page.rs",
        2,
    ),
    (
        "crates/holon-loro/src/loro_share_backend/tests/owner_keeps_page/at_each_step.rs",
        5,
    ),
    // The drain's tree move and delete of a node under a deleted carrier.
    (
        "crates/holon-integration-tests/src/pbt/composed/two_instance.rs",
        2,
    ),
];

/// Calls of a `doc()` accessor belonging to another type, with that type's
/// name. Pinned per file, so an escape added alongside them still counts.
const UNRELATED_DOC_ACCESSOR_SITES: &[(&str, usize, &str)] = &[
    ("crates/holon-sharing/src/alias_ledger.rs", 6, "AliasLedger"),
    (
        "crates/holon-loro-testing/src/shadow_mesh.rs",
        8,
        "ShadowDoc",
    ),
];

/// The blessed `LoroDocument::doc()` escapes, per file.
const DOC_ESCAPES: &[(&str, usize)] = &[
    // Only the address is compared, to see that the share is still the loaded
    // one.
    ("crates/holon-file-sync-ports/src/loro_store/mod.rs", 1),
    // Restarts: rehydrating the shares is async, so it cannot run inside a
    // guarded read.
    (
        "crates/holon-file-sync-ports/tests/loro_store/a_line_moves_between_two_documents.rs",
        1,
    ),
    ("crates/holon-file-sync-ports/tests/loro_store/setup.rs", 1),
    (
        "crates/holon-file-sync-ports/tests/loro_store/two_devices_edit_one_store.rs",
        1,
    ),
    // The commit-origin subscription the test registers, a blessed use.
    ("crates/holon-app/tests/loro_write_origins.rs", 1),
    (
        "crates/holon-integration-tests/src/pbt/composed/two_instance.rs",
        3,
    ),
    (
        "crates/holon-integration-tests/src/pbt/composed/two_instance_transport.rs",
        1,
    ),
    (
        "crates/holon-integration-tests/src/pbt/loro_sync/stub_sut.rs",
        4,
    ),
    // A root subscription that records what each commit of a step leaves.
    (
        "crates/holon-integration-tests/tests/editing_suite/undo_takes_back_own_step.rs",
        1,
    ),
    // A writer's subscription that records each commit's stamp.
    (
        "crates/holon-integration-tests/tests/loro_suite/loro_engine_versions_equal_the_authority.rs",
        1,
    ),
    // Tests planting a mount in the global doc, the way an accept does.
    (
        "crates/holon-integration-tests/tests/loro_suite/loro_projection_share_rows.rs",
        2,
    ),
    // A text cell's retained container, and the raw unguarded commit that is
    // the guard probe's positive control.
    (
        "crates/holon-integration-tests/tests/loro_suite/loro_root_deliveries_are_guarded.rs",
        2,
    ),
    // A root subscription that records the thread each delivery runs on.
    (
        "crates/holon-integration-tests/tests/span_capture_suite/cell_edit_trace.rs",
        1,
    ),
    // The bench's subscription registration.
    ("crates/holon-loro/examples/projection_extract_bench.rs", 1),
    // The vault's `UndoManager`: a long-lived observer registered on the doc,
    // the same shape as a subscription.
    ("crates/holon-loro/src/text_undo.rs", 2),
    // A batch's `UndoManager`, armed under the write scope: the same
    // long-lived observer shape, held for the batch window.
    ("crates/holon-loro/src/batch_undo.rs", 1),
    // The peer-id guard drives Loro's id directly: reading it through the
    // wrapper's cache is the bug the test exists to catch.
    ("crates/holon-loro/tests/text_undo_contract.rs", 3),
    // An origin-recording subscription, and the unguarded op the projection
    // read must refuse to commit.
    (
        "crates/holon-loro/tests/projected_blocks_commits_nothing.rs",
        2,
    ),
    // Two `UndoManager::new(&doc)` handoffs. The manager is a long-lived
    // observer registered on the document, the same shape as a subscription.
    ("crates/holon-loro/tests/undo_history_trim_probe.rs", 2),
    // The root subscriptions of the first listener and of the one that joins
    // while a write holds the document.
    (
        "crates/holon-loro/tests/a_listener_joins_during_an_event.rs",
        2,
    ),
    // The reader's root subscription, registered as the projection registers
    // its own.
    (
        "crates/holon-loro/tests/incremental_reader_agrees_pbt.rs",
        1,
    ),
    // The raw doc handed to a text cell backing, which retains it as the
    // editor's cell does.
    ("crates/holon-loro/tests/text_write_keeps_deletes_pbt.rs", 1),
    // The raw doc handed to a shared-tree store and to a cell registry, the
    // two holders that take an `Arc<LoroDoc>` in production too.
    (
        "crates/holon-loro/tests/stable_id_duplicates_resolve_alike.rs",
        2,
    ),
    // A subscription that records each commit's origin, so the measurement can
    // show a failed batch's ops carrying the origin of the batch that made
    // them. Registration only — the callback never reads the doc.
    (
        "crates/holon-loro/tests/with_write_is_isolation_not_rollback.rs",
        1,
    ),
    ("crates/holon-loro-testing/src/sut_loro.rs", 1),
    ("crates/holon-loro/src/container_registry.rs", 2),
    ("crates/holon-loro/src/deleted_container_purge.rs", 2),
    // Both are long-lived transport sites: the advertiser retains the document
    // for the life of a pairing invite, and the iroh dial owns it for the
    // length of the sync. The third is a test that names the document whose
    // import waits.
    ("crates/holon-loro/src/device_pairing_op.rs", 3),
    ("crates/holon-loro/src/import_atomicity_probe.rs", 7),
    // cfg(test) probe that measures raw-doc `revert_to` semantics on purpose
    // (D146).
    ("crates/holon-loro/src/revert_to_rollback_probe.rs", 7),
    // cfg(test) probe of tree-event delivery: subscription registration, and
    // raw-doc `checkout` / `revert_to` measured on purpose.
    ("crates/holon-loro/src/tree_event_delivery_probe.rs", 4),
    // +1: `layout_writer`, re-wrapping an existing `Arc<LoroDoc>` via
    // `from_existing` so the wrapper keeps the same boundary lock.
    // +1: `resolve_node`, the cell backings' retained container handles.
    ("crates/holon-loro/src/loro_backend.rs", 10),
    // +1: the origin-watching subscription the scope-origin tests register.
    // +1: the stray-batch pin, which must build the state a broken write path
    // would leave behind and so cannot go through `with_write`.
    // Five long-lived subscription/transport registrations, plus the flush
    // tests' own commit-observing subscriber (`with_write` must be shown
    // reaching subscribers on the panic path).
    ("crates/holon-loro/src/loro_document.rs", 6),
    // +1: the `rehydrate_over` test helper. `rehydrate_shared_trees` is async
    // and so cannot run inside `with_read`'s synchronous closure — the same
    // reason the one production caller below (`loro_module.rs`) carries an
    // escape. The four restart tests share this single helper rather than each
    // taking a raw doc; sealing it needs that function split into guarded reads
    // around its awaits, which is the follow-up `loro_module.rs` already names.
    // +1: the share projection's global-doc commit subscription, which wakes it
    // when this device moves the mount that places the share (D198.a).
    // +2: tests planting a mount in the global doc, the way an accept does.
    // +1: a test planting a page's `#+TODO` vocabulary, as org ingest stores
    // it.
    ("crates/holon-loro/src/loro_share_backend.rs", 17),
    // The tests that arm a hold at the lookup of the shares: the hold keeps a
    // `Weak` of the document, and one test also names the document's lock.
    (
        "crates/holon-loro/src/loro_share_backend/tests/owner_keeps_page/at_each_step.rs",
        2,
    ),
    (
        "crates/holon-loro/src/loro_share_backend/tests/owner_keeps_page/beside_the_owners_end.rs",
        1,
    ),
    // +1: the layout doc's `subscribe_root` registration, same rationale as the
    // global doc's.
    ("crates/holon-loro/src/loro_sync_controller.rs", 2),
    ("crates/holon-sharing/src/sync.rs", 1),
    ("crates/holon-loro-wiring/src/loro_module.rs", 1),
    ("crates/holon/tests/api_pbt/loro_backend_pbt.rs", 4),
    ("crates/holon/tests/sync_suite/sync_pbt.rs", 3),
    // Plants the mount that places the share, the way an accept does.
    ("crates/holon/tests/sync_import_read_only_adoption.rs", 1),
];

/// The `doc()` calls in `src`, whichever type they belong to: `.doc()`, and
/// `LoroDocument::doc` as a call or as a value.
fn doc_calls(file: &str, src: &str) -> usize {
    let mut found = 0;
    if !src.contains("doc") {
        return found;
    }
    walk(tokens(file, src), &mut |sequence| {
        for at in 0..sequence.len() {
            let is_call = match &sequence[at..] {
                [dot, doc, TokenTree::Group(arguments), ..] if is_punct(dot, '.') => {
                    is_ident(doc, "doc")
                        && arguments.delimiter() == Delimiter::Parenthesis
                        && arguments.stream().is_empty()
                }
                [owner, rest @ ..] if is_ident(owner, "LoroDocument") => {
                    let rest = match rest {
                        [close, rest @ ..] if is_punct(close, '>') => rest,
                        _ => rest,
                    };
                    matches!(rest, [a, b, doc, ..]
                        if is_punct(a, ':') && is_punct(b, ':') && is_ident(doc, "doc"))
                }
                _ => false,
            };
            found += usize::from(is_call);
        }
    });
    found
}

/// Every `doc()` call per file, whichever type it belongs to.
fn doc_calls_by_file(root: &Path) -> BTreeMap<String, usize> {
    let mut files = Vec::new();
    rust_sources(&root.join("crates"), &mut files);
    rust_sources(&root.join("frontends"), &mut files);

    let mut found = BTreeMap::new();
    for file in &files {
        let rel = file
            .strip_prefix(root)
            .expect("source under repo root")
            .to_string_lossy()
            .replace('\\', "/");
        let src = std::fs::read_to_string(file).expect("readable rust source");
        let count = doc_calls(&rel, &src);
        if count > 0 {
            found.insert(rel, count);
        }
    }
    found
}

/// `LoroDocument::doc()` hands the raw `Arc<LoroDoc>` out from under the
/// doc-boundary lock, so every call site can observe a write batch's interior.
/// The blessed set is pinned per file by `DOC_ESCAPES`.
///
/// Matching rule: in the tokens of every `.rs` under `crates/` and
/// `frontends/`, each `.doc()` and each `LoroDocument::doc` (the UFCS and
/// method-reference forms) counts as an escape, less the per-file pins in
/// `WRITE_TXN_DOC_SITES` and `UNRELATED_DOC_ACCESSOR_SITES`. Those two pin
/// counts, not files and not receiver names, so an escape added next to a
/// blessed call still lands in the diff.
#[test]
fn loro_doc_escapes_match_the_allow_list() {
    let root = repo_root();

    for (file, _, ty) in UNRELATED_DOC_ACCESSOR_SITES {
        let src = std::fs::read_to_string(root.join(file)).expect("readable rust source");
        assert!(
            src.contains("fn doc(&self) -> &LoroDoc"),
            "{file} no longer declares `{ty}::doc(&self) -> &LoroDoc`, so its \
             UNRELATED_DOC_ACCESSOR_SITES pin is stale — re-classify that file's `doc()` calls \
             and re-seed the tables.",
        );
    }

    let expected: BTreeMap<String, usize> = DOC_ESCAPES
        .iter()
        .map(|(f, n)| ((*f).to_string(), *n))
        .collect();
    let calls = doc_calls_by_file(&root);
    let pinned: BTreeMap<&str, usize> = WRITE_TXN_DOC_SITES
        .iter()
        .map(|(f, n)| (*f, *n))
        .chain(
            UNRELATED_DOC_ACCESSOR_SITES
                .iter()
                .map(|(f, n, _)| (*f, *n)),
        )
        .fold(BTreeMap::new(), |mut acc, (f, n)| {
            *acc.entry(f).or_default() += n;
            acc
        });

    let mut diffs = Vec::new();
    for file in expected
        .keys()
        .chain(calls.keys())
        .map(String::as_str)
        .chain(pinned.keys().copied())
        .collect::<BTreeSet<_>>()
    {
        let want = expected.get(file).copied().unwrap_or(0);
        let total = calls.get(file).copied().unwrap_or(0);
        let non_escape = pinned.get(file).copied().unwrap_or(0);
        let Some(got) = total.checked_sub(non_escape) else {
            diffs.push(format!(
                "  {file}: {non_escape} calls pinned as non-escapes but the file has only {total} \
                 `doc()` calls in total"
            ));
            continue;
        };
        if want != got {
            diffs.push(format!(
                "  {file}: allow-listed {want}, found {got} ({total} `doc()` calls, {non_escape} \
                 pinned as non-escapes)"
            ));
        }
    }

    assert!(
        diffs.is_empty(),
        "the `LoroDocument::doc()` escape allow-list is out of date:\n{}\n\nA new escape hands \
         the raw `Arc<LoroDoc>` out from under the doc-boundary lock. Route the read or mutation \
         through `LoroDocument::with_read` / `with_write` instead; if the site genuinely \
         belongs outside the lock (a long-lived transport/subscription, or a cell backing's \
         retained container handle), extend DOC_ESCAPES in {} with a comment saying which of \
         those it is. An escape inside a write closure is also how a commit loses its \
         `WriteOrigin` label — commit through `WriteTxn::commit`, never through the escaped \
         doc. A count that dropped is just a removed escape — lower the entry. If the \
         call is not `LoroDocument::doc()` at all, it belongs in WRITE_TXN_DOC_SITES (a \
         `WriteTxn` under the held guard) or UNRELATED_DOC_ACCESSOR_SITES (another type's \
         accessor) instead.\n",
        diffs.join("\n"),
        file!(),
    );
}

/// Where the crates of the window wait by themselves: before the window
/// opens and when the app quits.
const DIRECT_WAITS: &[(&str, usize)] = &[
    // The pre-warm of the first layout.
    ("frontends/gpui/src/lib.rs", 1),
    ("frontends/gpui/src/main.rs", 3),
    ("frontends/gpui/src/running_session.rs", 5),
];

const WAITS: [&str; 5] = [
    "block_on",
    "blocking_lock",
    "blocking_read",
    "blocking_recv",
    "blocking_write",
];

/// The names of `WAITS` in `stream`, less those in a `#[cfg(test)] mod`.
fn direct_waits(stream: TokenStream) -> usize {
    let sequence: Vec<TokenTree> = stream.into_iter().collect();
    let mut found = 0;
    let mut at = 0;
    while at < sequence.len() {
        match &sequence[at..] {
            [
                hash,
                TokenTree::Group(attribute),
                module,
                TokenTree::Ident(_),
                TokenTree::Group(_),
                ..,
            ] if is_punct(hash, '#')
                && is_ident(module, "mod")
                && attribute.stream().to_string().replace(' ', "") == "cfg(test)" =>
            {
                at += 5;
                continue;
            }
            [TokenTree::Group(group), ..] => found += direct_waits(group.stream()),
            [token, ..] => found += usize::from(WAITS.iter().any(|name| is_ident(token, name))),
            [] => unreachable!("the loop ends before the end of the sequence"),
        }
        at += 1;
    }
    found
}

/// `forbid_waits_on_this_thread` stops a wait of the window's thread that goes
/// through `block_on_runtime`. A direct wait passes it unseen, so the
/// crates of the window have none beside `DIRECT_WAITS`.
///
/// Not a property test: the input is this source tree.
#[test]
fn the_window_crates_wait_only_through_block_on_runtime() {
    let count = |src: &str| direct_waits(tokens("fixed case", src));
    assert_eq!(count("fn f() { a.map(|x| rt.block_on(x)); }"), 1);
    assert_eq!(
        count("#[cfg(test)] mod tests { fn f() { rt.block_on(x) } }"),
        0
    );
    assert_eq!(count("fn f() { block_on_runtime(\"f\", x) }"), 0);

    let root = repo_root();
    let mut files = Vec::new();
    rust_sources(&root.join("frontends/gpui/src"), &mut files);
    rust_sources(&root.join("crates/holon-frontend/src"), &mut files);
    let found: BTreeMap<String, usize> = files
        .iter()
        .map(|file| {
            let name = file.strip_prefix(&root).expect("source under repo root");
            let src = std::fs::read_to_string(file).expect("readable rust source");
            let name = name.to_string_lossy().into_owned();
            let count = direct_waits(tokens(&name, &src));
            (name, count)
        })
        .filter(|(_, count)| *count > 0)
        .collect();
    let expected: BTreeMap<String, usize> = DIRECT_WAITS
        .iter()
        .map(|(file, count)| ((*file).to_string(), *count))
        .collect();
    assert_eq!(
        found, expected,
        "a direct wait in a crate of the window: use `block_on_runtime`, which refuses to \
         wait on the window's thread. DIRECT_WAITS may only become shorter"
    );
}

/// Format crates whose capability profile must stay an INDEPENDENT statement
/// about them. One entry per crate that ships a `profile.yaml`.
// `holon` is here for the same reason a format crate is: it hosts the
// holon-native profile, and a substrate that reads its own profile at runtime
// would certify only that it agrees with itself.
const PROFILED_FORMAT_CRATES: &[&str] = &["holon-org-format", "holon", "holon-logseq-db"];

/// A capability profile describes a format from OUTSIDE it.
///
/// `holon-capability` may be a `[dev-dependencies]` entry of a format crate —
/// that is where the `CertifiableFormat` impl and the certification test live
/// — but never a `[dependencies]` one. The moment a format crate links it
/// normally, the format can read its own profile at runtime and start
/// BEHAVING according to it, at which point the certification test proves only
/// that the crate agrees with itself. The profile has to be falsifiable
/// against the format's real round trip, which requires the two to be
/// independent.
///
/// The other direction (`holon-capability` depending on a format crate) is
/// covered by the same rule read the other way: the assertion below would fail
/// on the cycle.
/// Writes of a block's `STABLE_ID` meta key outside `write_stable_id`, per
/// file. Production writes only through the chokepoint, which tells the doc's
/// stable-id index about a write its commit announces only later. The others
/// are tests building raw doc states (a peer's write, a merge) on purpose.
/// The match is on tokens (an aliased key passes); the index's
/// `open_batch_scans` cost tests catch a bypass the match misses.
const STABLE_ID_WRITERS: &[(&str, usize)] = &[
    // The chokepoint itself.
    ("crates/holon-loro/src/stable_id_index.rs", 1),
    ("crates/holon-loro/src/block_cell_registry.rs", 1),
    ("crates/holon-loro/src/container_registry.rs", 1),
    ("crates/holon-loro/src/import_atomicity_probe.rs", 1),
    ("crates/holon-loro/src/loro_backend.rs", 3),
    ("crates/holon-loro/src/loro_meta_cell_backing.rs", 1),
    ("crates/holon-loro/src/loro_share_backend.rs", 14),
    // The mount index PBT builds raw trees on purpose.
    ("crates/holon-loro/src/mount_index_pbt.rs", 3),
    ("crates/holon-loro/src/multi_peer.rs", 1),
    ("crates/holon-loro/src/tree_event_delivery_probe.rs", 7),
    (
        "crates/holon-integration-tests/tests/loro_suite/loro_projection_settle.rs",
        1,
    ),
    (
        "crates/holon-integration-tests/tests/loro_suite/loro_projection_share_rows.rs",
        3,
    ),
    (
        "crates/holon-integration-tests/tests/loro_suite/projection_harness.rs",
        1,
    ),
    // Raw doc states built on purpose: the guard probe's writers and peer
    // import, and the extraction bench's generated vault.
    (
        "crates/holon-integration-tests/tests/loro_suite/loro_root_deliveries_are_guarded.rs",
        2,
    ),
    // Spike #351: two devices build raw doc states to measure whether locally
    // resolved slots converge, so there is no stable-id index to tell.
    (
        "crates/holon-integration-tests/tests/slot_convergence_pbt.rs",
        4,
    ),
    ("crates/holon-loro/tests/slot_loro_mechanics.rs", 2),
    ("crates/holon-loro/examples/projection_extract_bench.rs", 1),
    ("crates/holon/tests/sync_import_read_only_adoption.rs", 3),
];

/// The `insert` calls in `src` whose key is a path that ends in `STABLE_ID`:
/// the first argument of a method call, the second of `LoroMap::insert`.
fn stable_id_inserts(file: &str, src: &str) -> usize {
    let mut found = 0;
    if !src.contains("STABLE_ID") {
        return found;
    }
    walk(tokens(file, src), &mut |sequence| {
        for at in 0..sequence.len() {
            let [insert, TokenTree::Group(arguments), ..] = &sequence[at..] else {
                continue;
            };
            if !is_ident(insert, "insert") || arguments.delimiter() != Delimiter::Parenthesis {
                continue;
            }
            let key_position = match &sequence[..at] {
                [.., dot] if is_punct(dot, '.') => 0,
                [.., a, b] if is_punct(a, ':') && is_punct(b, ':') => 1,
                _ => continue,
            };
            let arguments: Vec<TokenTree> = arguments.stream().into_iter().collect();
            let key = arguments
                .split(|token| is_punct(token, ','))
                .nth(key_position);
            found += usize::from(key.is_some_and(|key| {
                key.last().is_some_and(|name| is_ident(name, "STABLE_ID"))
                    && key
                        .iter()
                        .all(|t| matches!(t, TokenTree::Ident(_)) || is_punct(t, ':'))
            }));
        }
    });
    found
}

#[test]
fn stable_ids_are_written_only_through_the_index_chokepoint() {
    let root = repo_root();
    let mut files = Vec::new();
    rust_sources(&root.join("crates"), &mut files);
    rust_sources(&root.join("frontends"), &mut files);

    let mut found = BTreeMap::new();
    for file in &files {
        let rel = file
            .strip_prefix(&root)
            .expect("source under repo root")
            .to_string_lossy()
            .replace('\\', "/");
        let src = std::fs::read_to_string(file).expect("readable rust source");
        let count = stable_id_inserts(&rel, &src);
        if count > 0 {
            found.insert(rel, count);
        }
    }
    let expected: BTreeMap<String, usize> = STABLE_ID_WRITERS
        .iter()
        .map(|(f, n)| ((*f).to_string(), *n))
        .collect();

    let diffs: Vec<String> = expected
        .keys()
        .chain(found.keys())
        .collect::<BTreeSet<_>>()
        .into_iter()
        .filter_map(|file| {
            let want = expected.get(file).copied().unwrap_or(0);
            let got = found.get(file).copied().unwrap_or(0);
            (want != got).then(|| format!("  {file}: allow-listed {want}, found {got}"))
        })
        .collect();
    assert!(
        diffs.is_empty(),
        "the `STABLE_ID` writer allow-list is out of date:\n{}\n\nA production write of a \
         block's stable id goes through `holon_loro::write_stable_id`, which tells the doc's \
         stable-id index; after a raw `.insert(STABLE_ID, ..)` inside an open batch, each \
         lookup that misses in that batch scans the whole tree. A test that builds a raw doc \
         state on purpose extends STABLE_ID_WRITERS in {}. A count that dropped is a removed writer — lower the entry.\n",
        diffs.join("\n"),
        file!(),
    );
}

#[test]
fn a_format_crate_never_links_holon_capability_outside_tests() {
    let root = repo_root();
    for pkg in PROFILED_FORMAT_CRATES {
        let output = Command::new(env!("CARGO"))
            .args(["tree", "-p", pkg, "-e", "normal", "-i", "holon-capability"])
            .current_dir(&root)
            .output()
            .unwrap_or_else(|e| panic!("failed to spawn `cargo tree` for {pkg}: {e}"));

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        // Same presence/absence signals as `no_proptest_in_prod_graph`: an
        // inverted tree rooted at the package, or cargo's ambiguity error.
        let linked = stdout.contains("holon-capability v");
        let ambiguous = stderr.contains("is ambiguous");
        assert!(
            !linked && !ambiguous,
            "`{pkg}` links `holon-capability` in its PRODUCTION (`-e normal`) graph.\nA format \
             crate must not read its own capability profile: the profile is a statement ABOUT \
             the format,\nand a format that consults it can no longer be independently falsified \
             by the certification test.\nMove the dependency to `[dev-dependencies]` and keep \
             the `CertifiableFormat` impl in `tests/`.\n\n=== cargo tree -p {pkg} -e normal -i \
             holon-capability ===\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}\n",
        );
    }
}

/// The paths allowed to hold a `holon_capability::CapabilityProfile` VALUE:
/// the crate that owns the type, and the certification tests, which load one
/// yaml and drive a format against it.
const PROFILE_VALUE_HOLDERS: &[&str] = &[
    "crates/holon-org-format/tests/profile_certification.rs",
    "crates/holon-logseq-db/tests/profile_certification.rs",
    "crates/holon/tests/capability_certification.rs",
];

/// The crate that owns the type; every file under it may name it.
const PROFILE_OWNING_CRATE: &str = "crates/holon-capability/";

/// Everywhere else a home is named by its `CapabilityProfileId`, and the
/// profile is fetched per question through `ProfileRegistry::get`.
///
/// A consumer that keeps the profile value keeps answering for the home it
/// loaded that value from, which survives the block re-homing.
#[test]
fn only_the_registry_hands_out_capability_profile_values() {
    let root = repo_root();
    let mut files = Vec::new();
    rust_sources(&root.join("crates"), &mut files);
    rust_sources(&root.join("frontends"), &mut files);

    let mut offenders = Vec::new();
    for file in &files {
        let rel = file
            .strip_prefix(&root)
            .expect("source under the repo root")
            .to_string_lossy()
            .replace('\\', "/");
        // Exact path match, not a prefix: a sibling whose name merely STARTS
        // with a holder's would inherit the exemption.
        if rel == file!()
            || rel.starts_with(PROFILE_OWNING_CRATE)
            || PROFILE_VALUE_HOLDERS.contains(&rel.as_str())
        {
            continue;
        }
        let src = std::fs::read_to_string(file).expect("readable rust source");
        // `holon-api` ships an unrelated `CapabilityProfile` (storage
        // degradation) that other crates re-export under that bare name, so
        // naming THIS crate is what puts a file in scope. A file reaching the
        // type through a second-hop alias that never mentions
        // `holon_capability` would slip past; no such alias exists today, and
        // widening the scan to any `pub use` of the bare name matches the
        // holon-api type instead.
        if !src.contains("holon_capability") {
            continue;
        }
        for (i, line) in src.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            let holds_a_value = line
                .match_indices("CapabilityProfile")
                .any(|(at, m)| !line[at + m.len()..].starts_with("Id"));
            if holds_a_value {
                offenders.push(format!("{rel}:{}", i + 1));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "these sites name the `CapabilityProfile` VALUE outside the registry:\n{}\n\nCarry a \
         `CapabilityProfileId` and ask `ProfileRegistry::get` at each question instead. A site \
         that genuinely owns a loaded profile — a certification test — belongs in \
         PROFILE_VALUE_HOLDERS in {}. A site that needs a bespoke profile SET rather than a \
         held value — assembling a registry for DI, e.g. in a policy test — should build it \
         via `ProfileRegistry::from_yaml` in the owning crate instead of naming the value type.\n",
        offenders.join("\n"),
        file!(),
    );
}

/// Regression guard for the hakari `traversal-excludes` on `gpui`
/// (see `.config/hakari.toml`).
///
/// `gpui` is a dev-only, `test-support`-flavoured dependency of
/// `frontends/gpui`. Before the exclude, hakari feature-unification promoted it
/// (plus the `proptest` git fork it drags) into `workspace-hack` as a *normal*
/// dependency, pulling the whole GPUI framework and `proptest` into the
/// production build graphs of `holon-tui`, `holon-mcp` and the storage
/// adapters. This asserts `proptest` is absent from those prod (`-e normal`)
/// graphs so a future `cargo hakari generate` can't silently re-introduce it.
#[test]
fn no_proptest_in_prod_graph() {
    let root = repo_root();
    for pkg in ["holon-tui", "holon-mcp"] {
        let output = Command::new(env!("CARGO"))
            .args(["tree", "-p", pkg, "-e", "normal", "-i", "proptest"])
            .current_dir(&root)
            .output()
            .unwrap_or_else(|e| panic!("failed to spawn `cargo tree` for {pkg}: {e}"));

        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);

        // Presence signals:
        //  * an inverted tree rooted at `proptest v…` on stdout, or
        //  * cargo's "specification `proptest` is ambiguous" — emitted only
        //    when >1 `proptest` source is reachable in this graph.
        // Absence signals (both fine): empty stdout with a "nothing to print"
        // warning, or "did not match any packages".
        let linked = stdout.contains("proptest v");
        let ambiguous = stderr.contains("is ambiguous");
        assert!(
            !linked && !ambiguous,
            "`proptest` is back in the {pkg} production (`-e normal`) build graph.\nThis means \
             the hakari gpui `traversal-excludes` regressed (likely a \n`cargo hakari generate` \
             that re-added gpui to workspace-hack).\nRe-apply the exclude in \
             `.config/hakari.toml` and regenerate.\n\n=== cargo tree -p {pkg} -e normal -i \
             proptest ===\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}\n",
        );
    }
}

/// A shipped frontend reaches a held database only through the engine's real
/// file lock: `holon-turso`'s `held-lock-seam` feature, which lets a test
/// declare a file held, is absent from every frontend's normal build graph.
/// The browser and WaterUI frontends do not link `holon-turso`.
#[test]
fn no_held_lock_seam_in_shipped_frontends() {
    let root = repo_root();
    let graphs: [(&str, &[&str]); 4] = [
        ("holon-gpui", &["-p", "holon-gpui"]),
        ("holon-tui", &["-p", "holon-tui"]),
        ("holon-mcp", &["-p", "holon-mcp"]),
        (
            "holon-worker",
            &[
                "--manifest-path",
                "frontends/holon-worker/Cargo.toml",
                "--offline",
                "--locked",
                "--target",
                "all",
            ],
        ),
    ];
    for (frontend, selection) in graphs {
        let output = Command::new(env!("CARGO"))
            .arg("tree")
            .args(selection)
            .args(["-e", "normal,features", "-i", "holon-turso"])
            .current_dir(&root)
            .output()
            .unwrap_or_else(|e| panic!("failed to spawn `cargo tree` for {frontend}: {e}"));
        let stdout = String::from_utf8_lossy(&output.stdout);
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(
            output.status.success() && stdout.contains("holon-turso feature"),
            "`cargo tree {selection:?} -i holon-turso` did not show holon-turso's features, so \
             this check would pass for nothing.\n--- stdout ---\n{stdout}\n--- stderr ---\n{stderr}\n",
        );
        assert!(
            !stdout.contains("feature \"held-lock-seam\""),
            "{frontend} links holon-turso with `held-lock-seam`, so a shipped binary could declare \
             its database held without the file lock. Only test crates may enable it.\n\n=== \
             cargo tree {selection:?} -e normal,features -i holon-turso ===\n{stdout}\n",
        );
    }
}

/// A sidecar YAML has ONE parse boundary (ruling UFT-sidecar-boundary.a).
///
/// `IntegrationFileConfig::from_yaml` parses the file text and hands its
/// sidecar sections to `McpSidecar::from_yaml`. A site that deserializes the
/// type directly gets a config whose sidecar half never saw that parse — the
/// second shape the ruling forbids.
#[test]
fn an_integration_file_is_deserialized_only_through_from_yaml() {
    let root = repo_root();
    let mut files = Vec::new();
    rust_sources(&root.join("crates"), &mut files);
    rust_sources(&root.join("frontends"), &mut files);

    let mut offenders = Vec::new();
    for file in &files {
        let rel = file
            .strip_prefix(&root)
            .expect("source under the repo root")
            .to_string_lossy()
            .replace('\\', "/");
        if rel == file!() || rel == "crates/holon-mcp-client/src/integration_config.rs" {
            continue;
        }
        let src = std::fs::read_to_string(file).expect("readable rust source");
        let lines: Vec<&str> = src.lines().collect();
        for (i, line) in lines.iter().enumerate() {
            if !line.contains("IntegrationFileConfig") {
                continue;
            }
            // A turbofish or an annotated binding puts the type and the call on
            // the same line or splits them over the next two.
            let window = lines[i..(i + 3).min(lines.len())].join(" ");
            if window.contains("serde_yaml::from_str") {
                offenders.push(format!("{rel}:{}", i + 1));
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "these sites deserialize `IntegrationFileConfig` directly:\n{}\n\nCall \
         `IntegrationFileConfig::from_yaml` instead — it is the one place the sidecar sections \
         are parsed.\n",
        offenders.join("\n"),
    );
}

/// Production process-global mutators (bare function names) that the keystone
/// may call from its SUT boot and nowhere else.
const PRODUCTION_GLOBAL_MUTATORS: [&str; 1] = ["reset_missing_declared_warnings"];

/// The one keystone source file allowed to call them: the composed SUT boot.
const KEYSTONE_SUT_BOOT: &str = "crates/holon-integration-tests/src/pbt/composed/builder.rs";

/// The keystone reference model must not mutate production global state.
///
/// A reference that resets a production global is no longer an independent
/// oracle: the same call shapes the SUT's behaviour, so a SUT bug can vanish
/// from both sides at once (#262, ruling PBT-ref-sut.a). Clearing the
/// `warn_missing_declared_column` dedup is a BOOT concern — the composed SUT
/// boot owns it, and `inv-no-declared-column-absent` then asserts on a signal
/// the reference never touched.
///
/// Scope: `holon-integration-tests/src` (the keystone reference, its
/// transitions and its harness). A dedicated test under `tests/` is its own
/// SUT driver, not the reference.
#[test]
fn the_keystone_reference_never_mutates_production_globals() {
    let root = repo_root();
    let mut files = Vec::new();
    rust_sources(&root.join("crates/holon-integration-tests/src"), &mut files);

    let mut offenders = Vec::new();
    for file in &files {
        let rel = file
            .strip_prefix(&root)
            .expect("source under repo root")
            .to_string_lossy()
            .replace('\\', "/");
        if rel == KEYSTONE_SUT_BOOT {
            continue;
        }
        let src = std::fs::read_to_string(file).expect("readable rust source");
        for (i, line) in src.lines().enumerate() {
            if line.trim_start().starts_with("//") {
                continue;
            }
            for mutator in PRODUCTION_GLOBAL_MUTATORS {
                if line.contains(mutator) {
                    offenders.push(format!("  {rel}:{} calls `{mutator}`", i + 1));
                }
            }
        }
    }

    assert!(
        offenders.is_empty(),
        "the keystone reference/harness mutates production global state:\n{}\n\nMove the reset \
         into the composed SUT boot ({KEYSTONE_SUT_BOOT}), which is the only file allowed to \
         call these.\n",
        offenders.join("\n"),
    );
}

fn archlint_check(files: &[&str]) {
    let root = repo_root();
    let output = Command::new(root.join("archlint").join("archlint"))
        .arg("check")
        .args(files)
        .current_dir(&root)
        .output()
        .expect("failed to spawn archlint");
    assert!(
        output.status.success(),
        "archlint check {files:?} reported violations:\n{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr),
    );
}

#[test]
fn the_loro_document_store_reads_time_only_through_the_clock_port() {
    archlint_check(&["crates/holon-loro/src/loro_document_store.rs"]);
}

const MANIFEST_DIR_MACRO: &str = r#"env!("CARGO_MANIFEST_DIR")"#;

/// The first macro call of `sequence` when only its own path stands before it.
fn leading_macro_call(sequence: &[TokenTree]) -> Option<(&Ident, &Group)> {
    let (at, name, group) = macro_calls(sequence).next()?;
    sequence[..at]
        .iter()
        .all(|t| matches!(t, TokenTree::Ident(_)) || is_punct(t, ':'))
        .then_some((name, group))
}

/// Lines of `src` that use the compile-time manifest dir for anything but the
/// start of an `include_str!`/`include_bytes!` path.
fn compile_time_manifest_dir_lines(file: &str, src: &str) -> Vec<usize> {
    let mut found = Vec::new();
    // Not the variable name: an escape in the literal hides it from the text.
    if !src.contains("env") {
        return found;
    }
    let mut included = Vec::new();
    walk(tokens(file, src), &mut |sequence| {
        for (at, name, group) in macro_calls(sequence) {
            let arguments: Vec<TokenTree> = group.stream().into_iter().collect();
            if (name.unraw() == "include_str" || name.unraw() == "include_bytes")
                && let Some((concat, parts)) = leading_macro_call(&arguments)
                && concat.unraw() == "concat"
            {
                let parts: Vec<TokenTree> = parts.stream().into_iter().collect();
                included.extend(leading_macro_call(&parts).map(|(name, _)| name.span().start()));
            }
            let reads_manifest_dir = (name.unraw() == "env" || name.unraw() == "option_env")
                && arguments
                    .first()
                    .is_some_and(|variable| is_string(variable, "CARGO_MANIFEST_DIR"));
            if !reads_manifest_dir || included.contains(&name.span().start()) {
                continue;
            }
            let mut path_start = at;
            while let [.., TokenTree::Ident(_), a, b] = &sequence[..path_start]
                && is_punct(a, ':')
                && is_punct(b, ':')
            {
                path_start -= 3;
            }
            found.push(sequence[path_start].span().start().line);
        }
    });
    found
}

/// `env!("CARGO_MANIFEST_DIR")` is the crate dir of the tree that BUILT the
/// binary, and cargo reuses a binary across workspaces whose sources match, so
/// a path built from it reads another tree's files. Read the variable at run
/// time with `std::env::var`; an include is baked in at build time and may
/// keep the macro.
#[test]
fn files_are_located_through_the_run_time_manifest_dir() {
    let root = repo_root();
    let mut files = Vec::new();
    rust_sources(&root.join("crates"), &mut files);
    rust_sources(&root.join("frontends"), &mut files);

    let mut offenders = Vec::new();
    for file in &files {
        let rel = file
            .strip_prefix(&root)
            .expect("source under repo root")
            .to_string_lossy()
            .replace('\\', "/");
        let src = std::fs::read_to_string(file).expect("readable rust source");
        for line in compile_time_manifest_dir_lines(&rel, &src) {
            offenders.push(format!("  {rel}:{line}"));
        }
    }

    assert!(
        offenders.is_empty(),
        "these lines locate files through the compile-time {MANIFEST_DIR_MACRO}, which names the \
         tree the binary was built in, not the tree it runs in:\n{}\n\nUse \
         `std::env::var(\"CARGO_MANIFEST_DIR\")` instead.\n",
        offenders.join("\n"),
    );
}

/// Every placement of the macro the lint must tell apart: a comment line, an
/// include argument, and a run-time path, each across the layouts rustfmt
/// produces and each spelling of the macro.
#[test]
fn the_manifest_dir_lint_flags_exactly_the_run_time_paths() {
    let separators = ["", " ", "\n    ", "\n\t"];
    let forms = [
        ("PathBuf::from(", ")", false),
        ("concat!(", r#", "/x")"#, false),
        ("include_str!(concat!(", r#", "/x"))"#, true),
        ("include_bytes!(concat!(", r#", "/x"))"#, true),
        ("format!(\"{}/x\",", ")", false),
    ];
    for spelling in manifest_dir_macro_spellings() {
        for comment in [false, true] {
            for (open, close, included) in forms {
                for sep in separators {
                    let stmt = format!("let _ = {open}{sep}{spelling}{close};");
                    let stmt = if comment {
                        stmt.lines()
                            .map(|l| format!("// {l}"))
                            .collect::<Vec<_>>()
                            .join("\n")
                    } else {
                        stmt
                    };
                    let src = format!("fn f() {{}}\n{stmt}\n");
                    let flagged = compile_time_manifest_dir_lines("case.rs", &src);
                    let want = if comment || included {
                        vec![]
                    } else {
                        vec![src[..src.find(&spelling).unwrap()].matches('\n').count() + 1]
                    };
                    assert_eq!(flagged, want, "lint verdict on:\n{src}");
                }
            }
        }
    }
}

/// Each spelling of the macro that compiles.
fn manifest_dir_macro_spellings() -> Vec<String> {
    macro_spellings(&["", "std::", "core::"], "env", |gap| {
        string_literals("CARGO_MANIFEST_DIR")
            .into_iter()
            .flat_map(|name| {
                ["", ",", r#", "set by cargo""#].map(|tail| format!("{name}{gap}{tail}"))
            })
            .collect()
    })
}

#[test]
fn every_spelling_of_the_compile_time_manifest_dir_is_flagged() {
    for spelling in manifest_dir_macro_spellings() {
        let src = format!("fn f() {{}}\nlet _ = PathBuf::from({spelling});\n");
        assert_eq!(
            compile_time_manifest_dir_lines("case.rs", &src),
            vec![2],
            "lint verdict on:\n{src}"
        );
    }
}

/// What may stand between two tokens.
const TOKEN_GAPS: &[&str] = &["", " ", "\n    ", "/* c */"];

/// Each way to write `value` as a string literal: plain, raw, and with the
/// `_` as an escape.
fn string_literals(value: &str) -> [String; 4] {
    [
        format!("\"{value}\""),
        format!("r\"{value}\""),
        format!("r#\"{value}\"#"),
        format!("\"{}\"", value.replacen('_', r"\u{5f}", 1)),
    ]
}

/// Each spelling of a call of the macro `name`: every path prefix, delimiter,
/// token gap and argument text. `arguments` gets the gap.
fn macro_spellings(
    paths: &[&str],
    name: &str,
    arguments: impl Fn(&str) -> Vec<String>,
) -> Vec<String> {
    let mut spellings = Vec::new();
    for gap in TOKEN_GAPS {
        for path in paths {
            let path = path.replace("::", &format!("{gap}::{gap}"));
            for (open, close) in [("(", ")"), ("{", "}"), ("[", "]")] {
                for args in arguments(gap) {
                    spellings.push(format!(
                        "{path}{name}{gap}!{gap}{open}{gap}{args}{gap}{close}"
                    ));
                }
            }
        }
    }
    spellings
}

/// `spelling` in each place where it is text and no code: a line comment, a
/// block comment, a doc comment and two string literals.
fn as_text_only(spelling: &str) -> String {
    let with_prefix = |prefix: &str| -> String {
        spelling
            .lines()
            .map(|line| format!("{prefix} {line}\n"))
            .collect()
    };
    format!(
        "{}/* {spelling} */\n{}fn f() {{\n    let _ = {spelling:?};\n    let _ = \
         r###\"{spelling}\"###;\n}}\n",
        with_prefix("//"),
        with_prefix("///"),
    )
}

/// Runs `lint` on each source and compares its verdict with the wanted one.
fn assert_verdicts<V: PartialEq + std::fmt::Debug>(
    lint: impl Fn(&str, &str) -> V,
    cases: Vec<(String, V)>,
) {
    let mut wrong = 0;
    for (src, want) in &cases {
        println!("case {src:?}");
        let got = lint("case.rs", src);
        if got != *want {
            println!("RED  {src:?}: got {got:?}, want {want:?}");
            wrong += 1;
        }
    }
    assert!(
        wrong == 0,
        "{wrong} of {} sources got a wrong verdict, see the RED lines above",
        cases.len(),
    );
}

/// The full product of the spellings, so there is nothing left to draw at
/// random.
#[test]
fn an_event_below_info_is_found_in_every_macro_spelling() {
    let mut cases = Vec::new();
    for (name, level, below) in [
        ("debug", "", true),
        ("trace", "", true),
        ("event", "Level::DEBUG", true),
        ("event", "tracing::Level::TRACE", true),
        ("info", "", false),
        ("error", "", false),
        ("event", "Level::INFO", false),
    ] {
        let spellings = macro_spellings(&["", "tracing::"], name, |gap| {
            let level = level.replace("::", &format!("{gap}::{gap}"));
            let level = if level.is_empty() {
                level
            } else {
                format!(",{gap}{level}")
            };
            string_literals("holon_latency")
                .into_iter()
                .flat_map(|target| {
                    ["", ",", ", stage = 1, \"x\""]
                        .map(|tail| format!("target{gap}:{gap}{target}{gap}{level}{gap}{tail}"))
                })
                .collect()
        });
        for spelling in spellings {
            let src = format!("fn f() {{\n    {spelling};\n}}\n");
            let line = src[..src.find("target").expect("the case has a target")]
                .matches('\n')
                .count()
                + 1;
            cases.push((src, if below { vec![line] } else { vec![] }));
            cases.push((as_text_only(&spelling), vec![]));
        }
    }
    let fixed: [(&str, &[usize]); 8] = [
        (
            "fn f() {\n    trace! {\n        a = 1,\n        b = 2,\n        c = 3,\n        d = 4,\n        \
             target: \"holon_latency\"\n    }\n}\n",
            &[7],
        ),
        (
            "fn f() {\n    debug!(\"x\");\n    info!(target: \"holon_latency\", a = 1);\n}\n",
            &[],
        ),
        (
            "fn f() {\n    info!(target: \"holon_latency\", a = 1);\n    debug!(\"x\");\n}\n",
            &[],
        ),
        (
            "fn f() { debug!(target: \"holon_latency_other\", a = 1); }",
            &[],
        ),
        (
            "fn f() { debug!(target = \"holon_latency\", a = 1); }",
            &[1],
        ),
        (
            "fn f() { run(|| { debug!(target: \"holon_latency\", a = 1) }); }",
            &[1],
        ),
        ("fn f() { debug!(a = \"holon_latency\"); }", &[]),
        ("", &[]),
    ];
    cases.extend(fixed.map(|(src, want)| (src.to_string(), want.to_vec())));
    assert_verdicts(latency_events_below_info, cases);
}

/// Each call shape in `calls` across the token gaps, as a statement and inside
/// a macro argument, and as text only. `~` in a shape stands for the gap.
fn call_cases(calls: &[String]) -> Vec<(String, usize)> {
    let mut cases = Vec::new();
    for call in calls {
        for gap in TOKEN_GAPS {
            let call = call.replace('~', gap);
            cases.push((format!("fn f() {{ let _ = {call}; }}"), 1));
            cases.push((format!("fn f() {{ assert!({call}.is_empty()); }}"), 1));
            cases.push((format!("fn f() {{ {call}; run(|| {{ {call} }}); }}"), 2));
            cases.push((as_text_only(&call), 0));
        }
    }
    cases
}

/// The full product of the spellings, so there is nothing left to draw at
/// random.
#[test]
fn a_doc_call_is_found_in_every_spelling() {
    let mut calls = Vec::new();
    for name in ["doc", "r#doc"] {
        calls.push(format!("d~.~{name}~(~)"));
        calls.push(format!("self.d()~.~{name}~(~)"));
        for path in ["", "crate~::~", "holon_loro~::~"] {
            calls.push(format!("{path}LoroDocument~::~{name}~(~&d~)"));
            calls.push(format!("<~{path}LoroDocument~>~::~{name}~(~&d~)"));
            calls.push(format!("ds.map(~{path}LoroDocument~::~{name}~)"));
        }
    }
    let mut cases = call_cases(&calls);
    for (src, want) in [
        ("fn f() { assert!(d.doc().is_empty()); }", 1),
        ("fn f() { LoroDocument::doc_id(&d); }", 0),
        ("fn f() { d.docs(); }", 0),
        ("fn f() { d.doc(x); }", 0),
        ("fn f() { d.doc; }", 0),
        ("impl A { fn doc(&self) -> &LoroDoc { &self.0 } }", 0),
        ("", 0),
    ] {
        cases.push((src.to_string(), want));
    }
    assert_verdicts(doc_calls, cases);
}

/// The full product of the spellings, so there is nothing left to draw at
/// random.
#[test]
fn a_stable_id_insert_is_found_in_every_spelling() {
    let mut calls = Vec::new();
    for insert in ["insert", "r#insert"] {
        for key in [
            "STABLE_ID",
            "crate~::~STABLE_ID",
            "holon_loro~::~stable_id_index~::~STABLE_ID",
        ] {
            for tail in ["", "~,"] {
                calls.push(format!("m~.~{insert}~(~{key}~,~v{tail}~)"));
                for map in ["LoroMap", "loro~::~LoroMap", "<~LoroMap~>"] {
                    calls.push(format!("{map}~::~{insert}~(~&m~,~{key}~,~v{tail}~)"));
                }
            }
        }
    }
    let mut cases = call_cases(&calls);
    for (src, want) in [
        ("fn f() { m.insert(\"k\", STABLE_ID); }", 0),
        ("fn f() { m.insert(STABLE_ID_OLD, v); }", 0),
        // Only a path is a key; a value built from the constant is not.
        ("fn f() { m.insert(STABLE_ID.to_string(), v); }", 0),
        ("fn f() { LoroMap::insert(&m, \"k\", STABLE_ID); }", 0),
        ("fn f() { m.insert_container(STABLE_ID, v); }", 0),
        ("fn f() { m.get(STABLE_ID); }", 0),
        ("fn f() { m.insert(f(1, 2), STABLE_ID); }", 0),
        ("fn f() { m.insert(); }", 0),
        ("fn f() { S { a: insert(m, STABLE_ID) }; }", 0),
        ("", 0),
    ] {
        cases.push((src.to_string(), want));
    }
    assert_verdicts(stable_id_inserts, cases);
}

/// Text that names the macro and calls that name another variable. The
/// layouts of a real use are in the two tests above.
#[test]
fn the_manifest_dir_lint_passes_text_and_other_variables() {
    let mut cases: Vec<(String, Vec<usize>)> = manifest_dir_macro_spellings()
        .iter()
        .map(|spelling| (as_text_only(spelling), vec![]))
        .collect();
    for (src, want) in [
        ("fn f() { env!(\"CARGO_MANIFEST_DIR_X\"); }", vec![]),
        ("fn f() { env!(\"CARGO\"); }", vec![]),
        ("fn f() { std::env::var(\"CARGO_MANIFEST_DIR\"); }", vec![]),
        ("fn f() { option_env!(\"CARGO_MANIFEST_DIR\"); }", vec![1]),
        ("", vec![]),
    ] {
        cases.push((src.to_string(), want));
    }
    assert_verdicts(compile_time_manifest_dir_lines, cases);
}

/// A file that does not parse has no verdict, so each lint refuses it by name.
#[test]
fn a_file_that_is_not_rust_stops_each_token_lint() {
    let src = "fn f( { target env doc STABLE_ID";
    let panics = [
        panic_text(|| latency_events_below_info("bad.rs", src)),
        panic_text(|| doc_calls("bad.rs", src)),
        panic_text(|| stable_id_inserts("bad.rs", src)),
        panic_text(|| compile_time_manifest_dir_lines("bad.rs", src)),
    ];
    assert!(
        panics
            .iter()
            .all(|p| p.as_ref().is_some_and(|text| text.contains("bad.rs"))),
        "want four panics that name bad.rs, got {panics:?}"
    );
}

/// This binary, run in a tree it was not built in, scans that tree. An
/// example test by reason: the subject is one environment shape (a binary
/// reused from another workspace), not an input space.
#[test]
fn a_reused_binary_scans_the_tree_it_runs_in() {
    let root = repo_root();
    let tree = own_temp_path("archtest-other-tree");
    let crates = tree.join("crates");
    std::fs::create_dir_all(&crates).expect("create the other tree");
    for entry in std::fs::read_dir(root.join("crates")).expect("readable crates dir") {
        let path = entry.expect("readable dir entry").path();
        std::os::unix::fs::symlink(&path, crates.join(path.file_name().unwrap()))
            .expect("link a crate into the other tree");
    }
    std::os::unix::fs::symlink(root.join("frontends"), tree.join("frontends"))
        .expect("link frontends into the other tree");
    let planted = crates.join("planted-escape/src");
    std::fs::create_dir_all(&planted).expect("create the planted crate");
    std::fs::write(
        planted.join("lib.rs"),
        "fn escape(d: &LoroDocument) { d.doc(); }\n",
    )
    .expect("plant the escape");

    let output = Command::new(std::env::current_exe().expect("this test binary"))
        .args(["--exact", "loro_doc_escapes_match_the_allow_list"])
        .env(
            "CARGO_MANIFEST_DIR",
            crates.join("holon-architecture-tests"),
        )
        .output()
        .expect("run this binary in the other tree");
    std::fs::remove_dir_all(&tree).expect("remove the other tree");

    let report = format!(
        "{}{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(
        !output.status.success() && report.contains("crates/planted-escape/src/lib.rs"),
        "the doc-escape lint, run in a tree with a planted escape, did not report it — it \
         scanned another tree.\nexit: {:?}\n{report}",
        output.status.code(),
    );
}
