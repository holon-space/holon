//! At a first start the layout comes although one file never gets into the
//! store, and it does not come over a layout of the user. All cases are run, so
//! there is nothing to draw.

use std::sync::Arc;
use std::time::Duration;

use holon_integration_tests::TestEnvironment;

const NOTES: &str = "#+TITLE: Notes\n#+ID: notes\n* Note one\n:PROPERTIES:\n:ID: notes-1\n:END:\n";

/// The layout comes although one file never gets into the store.
fn check_bad(bad: &str, loro: bool) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build test runtime"),
    );
    let layout = rt.block_on(async {
        let mut env = TestEnvironment::new_on_disk(rt.clone()).expect("the environment");
        env.set_enable_loro(loro);
        let root = env.org_root().to_path_buf();
        std::fs::create_dir_all(&root).expect("the vault");
        std::fs::write(root.join("notes.org"), NOTES).expect("a file");
        let file = root.join("bad.org");
        match bad {
            "not text" => std::fs::write(&file, [0xff, 0xfe, 0x00, 0xff]).expect("a file"),
            "one id twice" => std::fs::write(&file, NOTES).expect("a file"),
            "no right" => {
                use std::os::unix::fs::PermissionsExt;
                std::fs::write(&file, "* Locked\n").expect("a file");
                std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o000))
                    .expect("the right");
                println!(
                    "[bad] a read of it gives {:?}",
                    std::fs::read(&file).map(|t| t.len())
                );
            }
            "store refuses" => holon_filesystem::crash_injection::fail_changes_of("block:notes"),
            other => panic!("{other} is no case"),
        }
        let start = std::time::Instant::now();
        let started = tokio::time::timeout(Duration::from_secs(120), env.start_app(true)).await;
        println!(
            "[bad] {bad} loro {loro}: the start ended {} after {:.1?}",
            started.is_ok(),
            start.elapsed()
        );
        started.expect("the start ends").expect("the start");
        let mut layout = Vec::new();
        for _ in 0..600 {
            layout = env
                .query_sql("SELECT id FROM block_raw WHERE id = 'block:root-layout'")
                .await
                .expect("the query runs");
            if !layout.is_empty() {
                break;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        println!(
            "[bad] {bad} loro {loro}: layout {} after {:.1?}",
            layout.len(),
            start.elapsed()
        );
        holon_filesystem::crash_injection::stop_failing_changes("block:notes");
        if bad == "store refuses" {
            // A quit before that names the file as one that waits.
            let end = std::time::Instant::now() + Duration::from_secs(60);
            let sql = "SELECT id FROM block_raw WHERE id = 'block:notes-1'";
            while env.query_sql(sql).await.expect("the query runs").is_empty() {
                assert!(std::time::Instant::now() < end, "NOT IN AFTER THE REFUSAL");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
        env.stop_app().await.expect("the stop");
        layout
    });
    assert_eq!(layout.len(), 1, "{bad}: no layout");
}

macro_rules! bad_cases {
    ($($name:ident: $bad:expr, $loro:expr;)*) => {
        $(#[test] fn $name() { check_bad($bad, $loro); })*
    };
}

bad_cases! {
    not_text_store: "not text", false;
    not_text_loro: "not text", true;
    one_id_twice_store: "one id twice", false;
    one_id_twice_loro: "one id twice", true;
    no_right_store: "no right", false;
    no_right_loro: "no right", true;
    store_refuses_store: "store refuses", false;
    store_refuses_loro: "store refuses", true;
}

const INDEX: &str = include_str!("../../../../assets/default/index.org");

/// The seeding must see the layout of the user, and it knows only `index.org`
/// by name.
fn check_layout_in_another_file(loro: bool) {
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .expect("build test runtime"),
    );
    let sidebar = rt.block_on(async {
        let mut env = TestEnvironment::new_on_disk(rt.clone()).expect("the environment");
        env.set_enable_loro(loro);
        let root = env.org_root().to_path_buf();
        std::fs::create_dir_all(&root).expect("the vault");
        let mine = INDEX.replacen("** Left Sidebar", "** My Sidebar", 1);
        let text = format!("#+TITLE: Layout\n#+ID: layout\n{mine}");
        std::fs::write(root.join("Layout.org"), text).expect("a file");
        env.start_app(true).await.expect("the start");
        env.settle().await;
        let sidebar = env
            .query_sql("SELECT content FROM block_raw WHERE id = 'block:default-left-sidebar'")
            .await
            .expect("the query runs");
        env.stop_app().await.expect("the stop");
        let file = std::fs::read_to_string(root.join("Layout.org")).expect("the file");
        assert!(
            file.contains("** My Sidebar"),
            "THE FILE LOST THE TEXT: {file}"
        );
        sidebar
    });
    assert_eq!(sidebar.len(), 1, "{sidebar:?}");
    let text = sidebar[0]["content"].as_string().expect("a text");
    assert_eq!(
        text, "My Sidebar",
        "THE DEFAULT LAYOUT CAME OVER THE ONE OF THE USER"
    );
}

#[test]
fn a_layout_in_another_file_stays_store() {
    check_layout_in_another_file(false);
}

#[test]
fn a_layout_in_another_file_stays_loro() {
    check_layout_in_another_file(true);
}
