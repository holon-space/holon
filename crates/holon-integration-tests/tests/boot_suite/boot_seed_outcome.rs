//! The boot seed of the default layout waits for the first look at each file.
//! Its outcome must reach the boot report, and a file sync that cannot start
//! must not park the seed forever.
//!
//! @pbt kind harness
//! @pbt covers boot-seed-outcome-disclosure — the boot report records the
//! default-layout seed as performed only after it succeeded
//! @pbt covers boot-seed-without-file-sync — a file sync that cannot load its
//! records reports the seed as failed, with the cause
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone asserts
//! behaviour, never the boot-step ledger, and damages no table

use std::sync::Arc;
use std::time::Duration;

use holon_frontend::platform::BootStep;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("Failed to create runtime"),
    )
}

/// The incomplete-start conditions the boot disclosed, as the user would read
/// them.
fn start_incomplete(env: &TestEnvironment) -> Vec<String> {
    env.injector()
        .expect("a booted environment has an injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>()
        .current()
        .into_iter()
        .filter(|c| {
            c.reason.condition_kind() == holon_conditions::ConditionKind::VAULT_START_INCOMPLETE
        })
        .map(|c| format!("{:?}", c.reason))
        .collect()
}

const NOTES_ORG: &str = "\
#+TITLE: Notes
#+ID: notes
* Note one
:PROPERTIES:
:ID: notes-1
:END:
";

/// Production does not wait for the seed: the report closes while it runs and
/// records it as performed once it succeeds.
#[test]
fn a_background_seed_is_reported_as_performed_once_it_succeeds() {
    let rt = runtime();
    rt.clone().block_on(async {
        let env = TestEnvironmentBuilder::new()
            .with_org_file("notes.org", NOTES_ORG)
            .wait_for_file_watcher(false)
            .build(rt.clone())
            .await
            .expect("boot");

        let report = env.session().boot_report();
        let deadline = tokio::time::Instant::now() + Duration::from_secs(30);
        while report
            .in_background()
            .contains(&BootStep::SeedDefaultLayout)
        {
            assert!(
                tokio::time::Instant::now() < deadline,
                "the background seed did not end within 30 s"
            );
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(report.failed(), Vec::new());
        assert!(
            !report
                .skipped()
                .iter()
                .any(|s| s.step == BootStep::SeedDefaultLayout),
            "the seed ran, so it must not be reported as skipped: {:?}",
            report.skipped()
        );
        env.wait_for_block("block:root-layout", Duration::from_secs(10))
            .await
            .unwrap_or_else(|hung| {
                panic!("the report says performed, so the layout must be in the store: {hung}")
            });
        assert_eq!(
            start_incomplete(&env),
            Vec::<String>::new(),
            "nothing died, so no incomplete start may stand"
        );
    });
}

/// The database refuses to read a table of the records, so no file gets its
/// first look. The seed ends at once and the report names why. One state, so
/// nothing to draw.
#[test]
fn a_file_sync_that_cannot_start_reports_the_seed_as_failed() {
    let rt = runtime();
    rt.clone().block_on(async {
        let mut env = TestEnvironmentBuilder::new()
            .with_org_file("notes.org", NOTES_ORG)
            .build(rt.clone())
            .await
            .expect("the first start");
        env.settle().await;
        env.query_sql("ALTER TABLE file_hidden RENAME COLUMN row TO other")
            .await
            .expect("rename a column of a table of the records");
        env.stop_app().await.expect("stop");
        env.start_app(false)
            .await
            .expect("records that cannot be read are told, not a boot failure");

        let report = env.session().boot_report();
        let ends = async {
            while report
                .in_background()
                .contains(&BootStep::SeedDefaultLayout)
            {
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        };
        tokio::time::timeout(Duration::from_secs(30), ends)
            .await
            .expect("the seed waits for a file sync that does not run");
        let failed = report.failed();
        assert!(
            matches!(&failed[..], [(BootStep::SeedDefaultLayout, why)] if why.contains("CannotLoad")),
            "the seed is the one failed step: {failed:?}"
        );
    });
}
