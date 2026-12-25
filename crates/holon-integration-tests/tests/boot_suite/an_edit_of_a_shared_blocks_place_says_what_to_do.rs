//! An edit from outside of the line that stands for a shared block is refused,
//! and the notice in the condition list says where to edit instead. Its words
//! are the person's: no term of the code, and no advice to unshare.
//!
//! One fixed case: the text has no input but the file it is about.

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
fn an_edit_of_a_shared_blocks_place_says_what_to_do() {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    rt.clone().block_on(async {
        let (file, content) = PageShape::nested().page_file(0);
        let mut app = TestEnvironmentBuilder::new()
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
        app.settle().await;
        tokio::time::sleep(Duration::from_secs(3)).await;

        let bus = app
            .injector()
            .expect("injector")
            .resolve::<Arc<ConditionBus>>();
        let notices: Vec<String> = bus
            .current()
            .into_iter()
            .filter(|c| matches!(c.reason, ConditionKind::VaultIngestFailed(_)))
            .map(|c| {
                let detail = c.reason.detail(&c.subject);
                format!("{}\n{}", detail.headline, detail.body.join("\n"))
            })
            .collect();
        let [notice] = notices.as_slice() else {
            panic!("one notice about the file: {notices:?}");
        };
        assert!(
            notice.contains(
                "This is the place of a shared block. Edit the block in Holon. A change in its \
                 file is still in the file."
            ),
            "the notice says where to edit: {notice}"
        );
        for word in ["mount", "node", "unshare"] {
            assert!(!notice.contains(word), "the notice says {word:?}: {notice}");
        }
        let text = app.org_fs.read_to_string(file).await.expect("read");
        assert!(text.contains(EDIT), "the change is in the file: {text}");
        app.stop_app().await.expect("stop");
    });
}
