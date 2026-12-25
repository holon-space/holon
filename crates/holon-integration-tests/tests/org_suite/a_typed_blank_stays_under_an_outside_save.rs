//! A person types a word and a blank in Holon, a program saves the page's file,
//! the person types on: the blank stays in the live text, the caret stays
//! behind it, and the next word follows it.
//!
//! All cases are few, so each one runs; none is drawn.
//!
//! @pbt kind harness
//! @pbt covers typed-blank-outside-save — an outside save moves neither the
//! live text nor the caret of a block it did not change

use std::sync::Arc;

use holon_api::EntityUri;
use holon_core::cell::CursorBias;
use holon_core::cell::TextOp;
use holon_core::cell_registry::EntityCellRegistry;
use holon_core::cell_registry::EntityCellRegistryExt as _;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironmentBuilder;

const TITLE: &str = "Typed title";
const BODY: &str = "Typed body";

#[derive(Clone, Copy, Debug)]
struct Case {
    blank: &'static str,
    /// The word goes behind the title, else behind the last line.
    in_title: bool,
    /// Holon has written the word before the save.
    written: bool,
    /// The save changes the drawer of the typed block, else another block.
    own_drawer: bool,
    /// The save ends the last line of the typed block with a blank.
    blank_in_file: bool,
    /// The program adds the same word, without the blank, before Holon writes.
    same_word: bool,
}

fn cases() -> Vec<Case> {
    let mut cases = Vec::new();
    for blank in [" ", "\t", "  "] {
        for bits in 0..32 {
            let case = Case {
                blank,
                in_title: bits & 1 != 0,
                written: bits & 2 != 0,
                own_drawer: bits & 4 != 0,
                blank_in_file: bits & 8 != 0,
                same_word: bits & 16 != 0,
            };
            if !(case.written && case.same_word) {
                cases.push(case);
            }
        }
    }
    cases
}

fn file(n: usize) -> String {
    format!("typed-{n}.org")
}

fn page(n: usize) -> String {
    format!(
        "#+ID: typed-page-{n}\n* {TITLE}\n:PROPERTIES:\n:ID: typed-{n}\n:STAMP: old\n:END:\n\
         {BODY}\n* Other old\n:PROPERTIES:\n:ID: other-{n}\n:END:\n"
    )
}

#[test]
fn a_typed_blank_stays_under_an_outside_save() {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("runtime"));
    let cases = cases();
    let mut builder = TestEnvironmentBuilder::new();
    for n in 0..cases.len() {
        builder = builder.with_org_file(file(n), page(n));
    }
    let red = rt.clone().block_on(async {
        let mut app = builder.build(rt.clone()).await.expect("boot");
        app.settle().await;
        let registry = app
            .injector()
            .expect("a booted app has an injector")
            .resolve_async::<holon_loro::block_cell_registry::BlockCellRegistry>()
            .await;
        let registry: &dyn EntityCellRegistry = registry.as_ref();
        let mut red = Vec::new();
        for (n, case) in cases.iter().enumerate() {
            let cell = registry
                .editable_field::<String>(&EntityUri::block(&format!("typed-{n}")), "content")
                .expect("the live text of the block");
            let insert = |at: usize, text: &str| {
                cell.apply_text_op(TextOp::Insert {
                    pos_codepoint: at,
                    text: text.to_string(),
                })
                .expect("type")
            };
            let start = if case.in_title {
                TITLE.len()
            } else {
                TITLE.len() + 1 + BODY.len()
            };
            let typed = format!(" word{}", case.blank);
            insert(start, &typed);
            let end = start + typed.len();
            let caret = cell
                .anchor_cursor(end, CursorBias::Right)
                .expect("the caret");
            let live = cell.current();
            if case.written {
                app.settle().await;
            }
            let path = app.org_file_path(&file(n));
            let before = app.org_fs.read_to_string(&path).await.expect("read");
            let (old, new) = if case.own_drawer {
                (":STAMP: old", ":STAMP: new")
            } else {
                ("* Other old", "* Other new")
            };
            assert_eq!(before.matches(old).count(), 1, "{before:?}");
            let mut text = before.replace(old, new);
            if case.blank_in_file {
                assert_eq!(text.matches("\n* Other").count(), 1, "{before:?}");
                text = text.replace("\n* Other", " \n* Other");
            }
            if case.same_word {
                let line = if case.in_title { TITLE } else { BODY };
                assert_eq!(text.matches(line).count(), 1, "{before:?}");
                text = text.replace(line, &format!("{line} word"));
            }
            app.write_org_file(&file(n), &text).await.expect("save");
            app.settle().await;
            let mut wrong = Vec::new();
            if cell.current() != live {
                wrong.push(format!("live text {:?}, typed {live:?}", cell.current()));
            }
            let at = cell.resolve_cursor(&caret).expect("the caret");
            if at != end {
                wrong.push(format!("caret at {at}, typed at {end}"));
            }
            insert(at, "on");
            app.settle().await;
            let saved = app.org_fs.read_to_string(&path).await.expect("read");
            for part in [format!("{typed}on"), new.to_string()] {
                if !saved.contains(&part) {
                    wrong.push(format!("FILE lacks {part:?}: {saved:?}"));
                }
            }
            let colour = if wrong.is_empty() { "green" } else { "RED" };
            println!("[case] {n} {colour} {case:?} {wrong:?}");
            if !wrong.is_empty() {
                red.push(n);
            }
        }
        app.stop_app().await.expect("stop");
        red
    });
    assert!(
        red.is_empty(),
        "{} of {} cases are red: {red:?}",
        red.len(),
        cases.len()
    );
}
