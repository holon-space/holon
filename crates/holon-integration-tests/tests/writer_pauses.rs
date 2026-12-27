//! Prints how the commits of two real writers follow each other. It judges
//! nothing; `the_pause_at_which_a_page_stays_empty` in the crate `holon` uses
//! the pauses.

use std::sync::Arc;
use std::sync::Mutex;
use std::time::Duration;
use std::time::Instant;

use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;

const LINES: usize = 1000;
const ARRIVES: Duration = Duration::from_secs(60);

/// When each commit that changed `block_raw` arrived.
#[derive(Default)]
struct Commits(Mutex<Vec<(u64, Instant)>>);

impl Commits {
    async fn listen(app: &TestEnvironment) -> Arc<Self> {
        let injector = app.injector().expect("a booted app has an injector");
        let db = injector
            .resolve::<dyn holon::di::DbHandleProvider>()
            .handle();
        let log = Arc::new(Self::default());
        let on_event = log.clone();
        db.listen_from_snapshot(
            "SELECT id FROM block_raw",
            move |event| {
                if event.relation() == "block_raw" {
                    let commit = event.envelope().commit_id;
                    on_event.0.lock().unwrap().push((commit, Instant::now()));
                }
            },
            |_| {},
        )
        .await
        .expect("listen to block_raw");
        log
    }

    fn print(&self, writer: &str) {
        let mut commits = std::mem::take(&mut *self.0.lock().unwrap());
        commits.dedup_by_key(|(commit, _)| *commit);
        let mut pauses: Vec<f64> = commits
            .windows(2)
            .map(|pair| (pair[1].1 - pair[0].1).as_secs_f64() * 1000.0)
            .collect();
        pauses.sort_by(f64::total_cmp);
        let at = |part: f64| {
            let last = pauses.len().checked_sub(1)?;
            Some((pauses[(last as f64 * part) as usize] * 10.0).round() / 10.0)
        };
        let all = commits
            .first()
            .zip(commits.last())
            .map(|(first, last)| (last.1 - first.1).as_millis());
        println!(
            "[writer]\t{writer}\t{}\t{all:?}\t{:?}\t{:?}\t{:?}\t{:?}",
            commits.len(),
            at(0.0),
            at(0.5),
            at(0.95),
            at(1.0)
        );
    }
}

fn org_file(root: &str, lines: usize) -> String {
    let mut text = format!("* {root}\n:PROPERTIES:\n:ID: {root}\n:END:\n");
    for i in 0..lines {
        text += &format!("** line {i}\n:PROPERTIES:\n:ID: {root}-{i}\n:END:\n");
    }
    text
}

#[test]
#[ignore = "a measurement for a release build"]
fn the_pauses_between_the_commits_of_an_agent_and_of_an_import() {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("a runtime"),
    );
    rt.clone().block_on(async {
        let app = TestEnvironmentBuilder::new()
            .with_org_file("Agent.org", org_file("agent", 1))
            .build(rt.clone())
            .await
            .expect("boot");
        app.wait_for_block("agent-0", ARRIVES).await.expect("boot");
        app.settle().await;
        let commits = Commits::listen(&app).await;
        println!("[writer]\twriter\tcommits\tall ms\tleast ms\tp50 ms\tp95 ms\tmost ms");

        for i in 0..100 {
            app.create_block(&format!("agent-new-{i}"), "agent", "a line of an agent")
                .await
                .expect("the operation that the MCP server calls");
        }
        app.wait_for_block("agent-new-99", ARRIVES)
            .await
            .expect("the last line of the agent");
        app.settle().await;
        commits.print("agent, 100 lines");

        app.write_org_file("Import.org", &org_file("import", LINES))
            .await
            .expect("write the file");
        app.wait_for_block(&format!("import-{}", LINES - 1), ARRIVES)
            .await
            .expect("the last line of the import");
        app.settle().await;
        commits.print("import, 1000 lines");
    });
}
