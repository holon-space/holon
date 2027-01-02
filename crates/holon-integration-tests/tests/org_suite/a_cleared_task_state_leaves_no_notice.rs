//! A person sets task states on a line of a page file and then takes the state
//! off. The file holds a line without a state, so no notice may say that the
//! file cannot hold all values of the page.
//!
//! @pbt kind harness
//! @pbt overlaps general_e2e_composed_pbt — kept: the keystone reads the
//! notices of the file sync only while it holds a pasted copy

#![cfg(feature = "pbt")]

use std::sync::Arc;
use std::time::Duration;

use holon_api::Value;
use holon_api::types::DEFAULT_ACTIVE_KEYWORDS;
use holon_api::types::DEFAULT_DONE_KEYWORDS;
use holon_conditions::FileSyncKind;
use holon_integration_tests::TestEnvironment;
use proptest::prelude::*;

use crate::boot_suite::kept_copies;

const LINE: &str = "block:cleared-line";

const PAGE: &str = "\
#+TITLE: Chores
#+ID: page-chores
* Water the plants
:PROPERTIES:
:ID: cleared-line
:END:
";

async fn state_in_file(env: &TestEnvironment, state: &str) {
    let path = env.org_root().join("Chores.org");
    let headline = match state {
        "" => "* Water the plants".to_string(),
        state => format!("* {state} Water the plants"),
    };
    let deadline = std::time::Instant::now() + Duration::from_secs(20);
    loop {
        let disk = holon_filesystem::FileSystem::read_to_string(env.org_fs.as_ref(), &path)
            .await
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()));
        if disk.lines().any(|line| line == headline) {
            return;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "Chores.org never held {headline:?}:\n{disk}"
        );
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn set_state(env: &TestEnvironment, state: &str) {
    let params = [("id", LINE), ("field", "task_state"), ("value", state)]
        .into_iter()
        .map(|(k, v)| (k.into(), Value::String(v.into())))
        .collect();
    env.test_ctx()
        .execute_op("block", "set_field", params)
        .await
        .unwrap_or_else(|e| panic!("set the state {state:?}: {e:#}"));
    state_in_file(env, state).await;
    let seq = env.org_fs.last_change_seq();
    env.wait_for_org_change_processed(seq, Duration::from_secs(20))
        .await;
    tokio::time::sleep(Duration::from_millis(800)).await;
}

fn clear_after(loro: bool, states: &[&'static str]) -> Result<(), TestCaseError> {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("build runtime"),
    );
    rt.clone().block_on(async move {
        let mut env = TestEnvironment::new(rt).expect("TestEnvironment::new");
        env.set_enable_loro(loro);
        env.write_org_file("Chores.org", PAGE)
            .await
            .expect("write Chores.org");
        env.start_app(true).await.expect("start_app");
        state_in_file(&env, "").await;
        for state in states {
            set_state(&env, state).await;
        }
        set_state(&env, "").await;
        let notices: Vec<_> = kept_copies::file_sync_notices(&env)
            .into_iter()
            .filter(|n| n.kind == FileSyncKind::NotInFormat)
            .collect();
        env.stop_app().await.expect("stop_app");
        prop_assert!(
            notices.is_empty(),
            "after the states {states:?} (Loro {loro}) and a clear, a notice says the file lacks a value: {notices:?}"
        );
        Ok(())
    })
}

#[test]
fn a_cleared_task_state_leaves_no_notice() {
    let states = || {
        proptest::sample::select(
            DEFAULT_ACTIVE_KEYWORDS
                .iter()
                .chain(DEFAULT_DONE_KEYWORDS)
                .copied()
                .collect::<Vec<_>>(),
        )
    };
    let config = ProptestConfig {
        cases: 6,
        failure_persistence: None,
        ..ProptestConfig::default()
    };
    proptest!(config, |(loro in any::<bool>(), states in prop::collection::vec(states(), 1..3))| {
        clear_after(loro, &states)?;
    });
}
