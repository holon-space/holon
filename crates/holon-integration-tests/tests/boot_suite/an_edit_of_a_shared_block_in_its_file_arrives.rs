//! An edit from outside of a line that is shared arrives in Holon, without a
//! notice, and the line stays shared.
//!
//! One fixed case: the generated edits of a shared page are the row 8 cases of
//! `ordinary_uses`; this one is a block that is shared alone.

use std::sync::Arc;
use std::time::Duration;

use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironmentBuilder;

use super::share_boot_fixtures::PageShape;
use super::share_boot_fixtures::block_id;
use super::share_boot_fixtures::share_id;

const EDIT: &str = "Block 0 with a word from outside";

#[test]
fn an_edit_of_a_shared_block_in_its_file_arrives() {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    rt.clone().block_on(async {
        let (file, content) = PageShape::nested().page_file(0);
        let app = TestEnvironmentBuilder::new()
            .with_org_file(file, content)
            .build(rt)
            .await
            .expect("boot");
        app.settle().await;
        share_id(&app, &block_id(0)).await.expect("share the block");
        app.settle().await;

        let scanned = app.org_fs.scan_directory(app.org_root()).await;
        let mut edited = Vec::new();
        for path in scanned.expect("scan the vault").files {
            let text = app.org_fs.read_to_string(&path).await.expect("read");
            if text.contains("* Block 0\n") {
                let new = text.replace("* Block 0\n", &format!("* {EDIT}\n"));
                let name = path.strip_prefix(app.org_root()).expect("in the vault");
                let name = name.to_str().expect("a name").to_string();
                app.write_org_file(&name, &new).await.expect("edit");
                edited.push(path);
            }
        }
        let [file] = edited.as_slice() else {
            panic!("the shared block is in one file: {edited:?}");
        };
        let id = block_id(0);
        let row = format!("SELECT content, properties FROM block_raw WHERE id = '{id}'");
        let start = std::time::Instant::now();
        let (content, properties) = loop {
            app.settle().await;
            let rows = app.query_sql(&row).await.expect("read the block");
            let [row] = rows.as_slice() else {
                panic!("one row of {id}: {rows:?}");
            };
            let content = row["content"].as_string().expect("a text").to_string();
            if content == EDIT || start.elapsed() > Duration::from_secs(12) {
                break (content, format!("{:?}", row["properties"]));
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        };
        let bus = app
            .injector()
            .expect("injector")
            .resolve::<Arc<ConditionBus>>();
        let notices: Vec<String> = bus
            .current()
            .into_iter()
            .filter(|c| {
                matches!(
                    c.reason,
                    ConditionKind::VaultIngestFailed(_) | ConditionKind::FileSync(_)
                )
            })
            .map(|c| format!("{c:?}"))
            .collect();
        assert_eq!(content, EDIT, "the edit is in Holon, notices: {notices:#?}");
        assert!(notices.is_empty(), "nothing to say: {notices:#?}");
        assert!(
            properties.contains("shared-tree-id"),
            "the block lost its share: {properties}"
        );
        let text = app.org_fs.read_to_string(file).await.expect("read");
        assert!(text.contains(EDIT), "the edit is in the file: {text}");
    });
}
