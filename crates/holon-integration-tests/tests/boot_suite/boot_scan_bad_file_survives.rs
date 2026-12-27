//! Regression for the dogfood 2026-07-10 boot-scan ship-blocker.
//!
//! Symptom: booting against a real vault, OrgMode's initial scan failed to
//! ingest ONE file and then a detached tokio worker PANICKED
//! (`crates/holon-app/src/wiring.rs`, "OrgMode startup failed: ..."). The
//! window kept running and looked healthy, but file sync was DEAD for EVERY
//! file — subsequent vault edits were silently ignored, with no user-visible
//! signal.
//!
//! Root cause (systemic): `holon-orgmode` `run_file_sync_controller` collected
//! per-file scan failures and then `return`ed BEFORE arming the notify watch
//! loop, so a single bad file left runtime sync dead for the whole vault; and
//! the wiring layer turned the aggregated error into a `panic!` on a detached
//! worker (invisible, non-fatal to the window).
//!
//! A file that reliably fails its initial-scan feed barrier: a block whose id
//! is OWNED by another document (a duplicate `:ID:`, or a `seed_default_layout`
//! id) presented as a child of a fresh `:ID:` parent — it is re-parented via
//! `update_in_tree` during the scan and trips the per-file feed catch-up. This
//! is the deterministic stand-in for the real vault's bad file.
//!
//! After the fix: boot must NOT panic, the OTHER files must still ingest, and
//! runtime sync (the armed watch loop) must survive so a post-boot edit lands.
//!
//! @pbt kind harness
//! @pbt covers boot-scan-bad-file — boot survives a malformed vault file
//! (dogfood 2026-07-10) @pbt overlaps general_e2e_composed_pbt — kept: no
//! boot-scan-of-bad-vault path in keystone

use std::sync::Arc;
use std::time::Duration;

use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironmentBuilder;

use super::kept_copies;

fn init_tracing() {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("error"));
    let _ = tracing_subscriber::fmt()
        .with_env_filter(filter)
        .with_writer(std::io::stderr)
        .with_test_writer()
        .try_init();
}

/// The list that the MCP tool `refused_files` shows.
fn listed(app: &holon_integration_tests::TestEnvironment) -> Vec<holon_conditions::RefusedFile> {
    let bus = app
        .injector()
        .expect("injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>();
    bus.refused_files("org")
}

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("Failed to create runtime"),
    )
}

const SYNC_TIMEOUT: Duration = Duration::from_secs(10);

// A clean file that ingests without trouble.
const GOOD_FILE: &str = "\
* Good Root
:PROPERTIES:
:ID: good-root
:END:
** Good Child
:PROPERTIES:
:ID: good-child
:END:
";

// `aaa_owner.org` OWNS block:shared-child under its own root, so when
// `zzz_bad.org` (scanned later) presents the SAME id as a child of a fresh
// `:ID: <uuid>` parent, that child is re-parented across documents during the
// initial scan and reliably trips the per-file feed catch-up — a deterministic
// stand-in for the real vault's bad file.
const OWNER_FILE: &str = "\
* Other Root
:PROPERTIES:
:ID: other-root
:END:
** Shared
:PROPERTIES:
:ID: shared-child
:END:
";

const BAD_FILE: &str = "\
* Bad Top
:PROPERTIES:
:ID: bad-top
:END:
** Parent
:PROPERTIES:
:ID: 66666666-6666-6666-6666-666666666666
:END:
*** Shared
:PROPERTIES:
:ID: shared-child
:END:
";

/// One headline with two priorities, so Holon cannot read it as a page.
const REFUSED_FILE: &str = "\
#+ID: refused-doc
#+TITLE: Refused Doc
* [#A] Plain Heading
:PROPERTIES:
:ID: refused-plain
:priority: B
:END:
";

/// A page as a line below a plain heading.
const NESTED_PAGE_FILE: &str = "\
#+ID: nesting-doc
#+TITLE: Nesting Doc
* Plain Heading
:PROPERTIES:
:ID: nesting-plain
:END:
** Nested :Page:
:PROPERTIES:
:ID: nesting-nested-page
:END:
";

/// One file the scan refuses must not cost the session its default layout:
/// the seed is skipped only when the scan as a whole could not run.
#[test]
fn a_refused_file_does_not_skip_the_default_layout_seed() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_org_file("mmm_good.org", GOOD_FILE)
            .with_org_file("zzz_refused.org", REFUSED_FILE)
            .build(rt.clone())
            .await
            .expect("boot must not fail when one vault file is refused");

        env.settle().await;
        let refused = listed(&env);
        assert!(
            refused.len() == 1 && refused[0].path.ends_with("zzz_refused.org"),
            "premise: this one file is refused: {refused:?}"
        );

        env.wait_for_block("block:good-root", SYNC_TIMEOUT).await
            .unwrap_or_else(|hung| panic!("the clean file did not ingest: {hung}"));
        for id in [
            "block:root-layout",
            "block:journals::src::0",
            "block:journals::auto-create",
        ] {
            env.wait_for_block(id, SYNC_TIMEOUT).await
            .unwrap_or_else(|hung| panic!("seeded block {id} is missing: one refused file skipped the whole default-layout \
                 seed: {hung}"));
        }
    });
}

/// A page below a plain heading: each line of the file stays in a file of the
/// vault and on a page, after the start and after the next one.
#[test]
fn a_page_below_a_plain_heading_keeps_its_text() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let mut app = TestEnvironmentBuilder::new()
            .with_org_file("nesting.org", NESTED_PAGE_FILE)
            .build(rt.clone())
            .await
            .expect("boot");
        for moment in ["the start", "the next start"] {
            app.settle().await;
            let scanned = app.org_fs.scan_directory(app.org_root()).await;
            let mut files = Vec::new();
            for path in scanned.expect("scan the vault").files {
                let text = app.org_fs.read_to_string(&path).await.expect("read");
                if text.contains("nesting-") {
                    files.push((path.display().to_string(), text));
                }
            }
            let sql = "SELECT id || ' < ' || coalesce(parent_id, '') || ' ' || content AS found \
                       FROM block_raw WHERE id LIKE 'block:nesting-%' ORDER BY id";
            let rows = app.query_sql(sql).await.expect("the rows");
            let rows: Vec<&str> = rows
                .iter()
                .map(|row| row["found"].as_string().expect("text"))
                .collect();
            let told = listed(&app)
                .iter()
                .any(|file| file.path.ends_with("nesting.org"));
            println!(
                "[nested] {moment}: files {files:#?} rows {rows:#?} notices {:#?}",
                kept_copies::file_sync_notices(&app)
            );
            for id in ["nesting-plain", "nesting-nested-page"] {
                assert!(
                    files.iter().any(|(_, text)| text.contains(id)),
                    "{moment}: {id} is in no file: {files:#?}"
                );
                assert!(
                    rows.iter()
                        .any(|row| row.starts_with(&format!("block:{id} ")))
                        || told,
                    "{moment}: {id} is on no page, and no notice says so"
                );
            }
            app.stop_app().await.expect("stop");
            app.start_app(true).await.expect("start");
        }
        app.stop_app().await.expect("stop");
    });
}

/// A line with two priorities beside a plain line, there at the first start:
/// the file keeps both values and is in the list of refused files, over an edit
/// in Holon and a restart. The file that the user puts right leaves the list.
#[test]
fn a_file_with_two_priorities_keeps_both() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        let text = format!("{REFUSED_FILE}* Other line\n:PROPERTIES:\n:ID: refused-other\n:END:\n");
        let mut app = TestEnvironmentBuilder::new()
            .with_org_file("mmm_good.org", GOOD_FILE)
            .with_org_file("zzz_refused.org", text.as_str())
            .build(rt.clone())
            .await
            .expect("boot");
        app.settle().await;
        let shown = app
            .query_sql("SELECT id FROM block_raw WHERE id = 'block:refused-other'")
            .await
            .expect("the rows");
        println!("[two priorities] the other line in Holon: {shown:?}");
        let edited = if shown.is_empty() {
            "good-root"
        } else {
            "refused-other"
        };
        app.update_block_content(edited, "Edited in Holon")
            .await
            .expect("the edit in Holon");
        for moment in ["after the edit", "after the next start"] {
            app.settle().await;
            let path = app.org_file_path("zzz_refused.org");
            let file = app.org_fs.read_to_string(&path).await.expect("read");
            let refused = listed(&app);
            println!("[two priorities] {moment}: {file:?} refused {refused:?}");
            assert!(
                file.contains("* [#A] Plain Heading") && file.contains(":priority: B"),
                "{moment}: a priority is gone: {file}"
            );
            assert!(
                refused.len() == 1 && refused[0].path.ends_with("zzz_refused.org"),
                "{moment}: the list of refused files: {refused:?}"
            );
            app.stop_app().await.expect("stop");
            app.start_app(true).await.expect("start");
        }
        app.settle().await;
        let right = text.replace("[#A] ", "");
        app.write_org_file("zzz_refused.org", &right)
            .await
            .expect("put the file right");
        let seq = app.org_fs.last_change_seq();
        app.wait_for_org_change_processed(seq, SYNC_TIMEOUT).await;
        for moment in ["put right", "put right, after the next start"] {
            app.settle().await;
            assert!(listed(&app).is_empty(), "{moment}: {:?}", listed(&app));
            let rows = app
                .query_sql("SELECT id FROM block_raw WHERE id = 'block:refused-plain'")
                .await
                .expect("the rows");
            assert_eq!(rows.len(), 1, "{moment}: the page is not in Holon");
            app.stop_app().await.expect("stop");
            app.start_app(true).await.expect("start");
        }
        app.stop_app().await.expect("stop");
    });
}

/// Core regression: a vault containing one file that fails its initial scan
/// must still (a) boot WITHOUT panicking, (b) ingest the OTHER files, and
/// (c) leave the runtime watch loop armed so a post-boot edit still syncs.
#[test]
fn one_bad_file_does_not_kill_sync_for_others() {
    init_tracing();
    let rt = runtime();
    rt.clone().block_on(async {
        // build() waits for the file watcher; before the fix this PANICKED
        // (the detached post_ready worker `panic!`) — build would unwind.
        let env = TestEnvironmentBuilder::new()
            .with_org_file("aaa_owner.org", OWNER_FILE)
            .with_org_file("mmm_good.org", GOOD_FILE)
            .with_org_file("zzz_bad.org", BAD_FILE)
            .build(rt.clone())
            .await
            .expect("boot must NOT panic when one vault file fails its initial scan");

        // (b) The clean file's blocks ingested despite the bad file.
        for id in ["good-root", "good-child", "other-root"] {
            env.wait_for_block(&format!("block:{id}"), SYNC_TIMEOUT)
                    .await
            .unwrap_or_else(|hung| panic!("clean-file block {id} did not sync — a bad file killed sync for others: {hung}"));
        }

        // (c) Runtime sync survived: the watch loop is armed, so a NEW file
        // created after boot still ingests. Before the fix, di.rs returned
        // before arming the loop, so this write was silently ignored.
        env.write_org_file(
            "post_boot.org",
            "* Post Boot\n:PROPERTIES:\n:ID: post-boot-block\n:END:\n",
        )
        .await
        .expect("write post-boot file");
        env.wait_for_block("block:post-boot-block", SYNC_TIMEOUT)
                .await
            .unwrap_or_else(|hung| panic!("post-boot edit did not sync — the file-watch loop was not armed (sync is dead after \
             a bad file): {hung}"));
    });
}
