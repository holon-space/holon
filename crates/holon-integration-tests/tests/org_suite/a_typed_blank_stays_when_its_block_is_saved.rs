//! A person types a word and a blank in one block, a program saves another part
//! of the same block: the typed word and its blank stay, and typing goes on.
//!
//! @pbt kind harness
//! @pbt covers typed-blank-same-block — an outside save of the same block keeps
//! a typed blank

use std::sync::Arc;

use holon_api::EntityUri;
use holon_core::cell::CursorBias;
use holon_core::cell::TextOp;
use holon_core::cell_registry::EntityCellRegistry;
use holon_core::cell_registry::EntityCellRegistryExt as _;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;

fn page(n: usize, title: &str, body: &str) -> String {
    format!(
        "#+ID: probe-page-{n}\n* {title}\n:PROPERTIES:\n:ID: probe-{n}\n:STAMP: old\n:END:\n{body}\n\
         * Other old\n:PROPERTIES:\n:ID: probe-other-{n}\n:END:\n"
    )
}

fn file(n: usize) -> String {
    format!("probe-{n}.org")
}

async fn read(app: &TestEnvironment, n: usize) -> String {
    let path = app.org_file_path(&file(n));
    app.org_fs.read_to_string(&path).await.expect("read")
}

async fn copies(app: &TestEnvironment, n: usize) -> Vec<String> {
    let mut found = Vec::new();
    for path in app
        .org_fs
        .scan_directory(app.org_root())
        .await
        .expect("scan")
        .files
    {
        if path.to_string_lossy().contains(&format!("probe-{n}."))
            && holon_core::conflict_copy::is_conflict_copy(&path)
        {
            found.push(app.org_fs.read_to_string(&path).await.expect("read"));
        }
    }
    found
}

async fn registry(
    app: &TestEnvironment,
) -> Arc<holon_loro::block_cell_registry::BlockCellRegistry> {
    app.injector()
        .expect("injector")
        .resolve_async::<holon_loro::block_cell_registry::BlockCellRegistry>()
        .await
}

macro_rules! cell {
    ($registry:expr, $n:expr) => {{
        let r: &dyn EntityCellRegistry = $registry.as_ref();
        r.editable_field::<String>(&EntityUri::block(&format!("probe-{}", $n)), "content")
            .expect("live text")
    }};
}

fn finish(name: &str, red: Vec<usize>, all: usize) {
    println!("[probe] {name}: {} red of {all}", red.len());
    assert!(
        red.is_empty(),
        "{name}: {} of {all} red: {red:?}",
        red.len()
    );
}

/// (blank, typed behind the title, written before the save, the save changes
/// the other line)
fn typed_cases() -> Vec<(&'static str, bool, bool, bool)> {
    let mut cases = Vec::new();
    for blank in ["", " ", "\t", "  "] {
        for bits in 0..8 {
            cases.push((blank, bits & 1 != 0, bits & 2 != 0, bits & 4 != 0));
        }
    }
    cases
}

#[test]
fn a_typed_blank_stays_when_the_same_block_is_saved() {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("runtime"));
    let cases = typed_cases();
    let mut builder = TestEnvironmentBuilder::new();
    for n in 0..cases.len() {
        builder = builder.with_org_file(file(n), page(n, "Typed title", "Typed body"));
    }
    let red = rt.clone().block_on(async {
        let mut app = builder.build(rt.clone()).await.expect("boot");
        app.settle().await;
        let reg = registry(&app).await;
        let mut red = Vec::new();
        for (n, &(blank, in_title, written, other_line)) in cases.iter().enumerate() {
            let cell = cell!(reg, n);
            let insert = |at: usize, text: &str| {
                cell.apply_text_op(TextOp::Insert { pos_codepoint: at, text: text.into() })
                    .expect("type")
            };
            let start = if in_title { 11 } else { 22 };
            let typed = format!(" word{blank}");
            insert(start, &typed);
            let caret = cell
                .anchor_cursor(start + typed.len(), CursorBias::Right)
                .expect("caret");
            if written {
                app.settle().await;
            }
            let before = read(&app, n).await;
            let (old, new) = if in_title == other_line {
                ("Typed body", "Saved body")
            } else {
                ("Typed title", "Saved title")
            };
            assert_eq!(before.matches(old).count(), 1, "{before:?}");
            app.write_org_file(&file(n), &before.replace(old, new)).await.expect("save");
            app.settle().await;
            let live = cell.current();
            let at = cell.resolve_cursor(&caret).expect("caret");
            insert(at, "on");
            app.settle().await;
            let saved = read(&app, n).await;
            let copies = copies(&app, n).await;
            let ok = saved.contains(&format!("{typed}on")) && saved.contains(new) && copies.is_empty();
            println!(
                "[probe] same {n} {} blank {blank:?} in_title {in_title} written {written} other_line \
                 {other_line}: live after the save {live:?} caret {at}, end {:?}, copies {}",
                if ok { "green" } else { "RED" },
                cell.current(),
                copies.len()
            );
            if !ok {
                red.push(n);
            }
        }
        app.stop_app().await.expect("stop");
        red
    });
    finish("same", red, cases.len());
}

const TITLE: &str = "First typed title";
const BLANKS: [&str; 4] = ["", " ", "\t", "  "];

/// Where the person types " word" and a blank: behind this text.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    TitleEnd,
    LineEnd,
    TextEnd,
    InLine,
    BeforeMark,
}

impl Place {
    /// The text before the caret, and the word that starts its line.
    fn anchor(self) -> (&'static str, &'static str) {
        match self {
            Self::TitleEnd => (TITLE, "First"),
            Self::LineEnd => ("Alpha typed line", "Alpha"),
            Self::TextEnd => ("Beta typed body", "Beta"),
            Self::InLine => ("Alpha typed", "Alpha"),
            Self::BeforeMark => ("Gamma typed", "Gamma"),
        }
    }
}

/// When the program saves.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Moment {
    BeforeTheWrite,
    /// As soon as the file holds the typed word.
    AtTheWrite,
    AtRest,
}

/// What the program changes in the typed block.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Change {
    TypedLine,
    OtherLine,
    EachLine,
    /// The typed word itself: the save goes in, and the blank may go.
    TypedWord,
}

#[derive(Clone, Copy, Debug)]
struct Typed {
    place: Place,
    blank: &'static str,
    moment: Moment,
    change: Change,
}

fn typed_at(place: Place) -> Vec<Typed> {
    let mut cases = Vec::new();
    for moment in [Moment::AtRest, Moment::BeforeTheWrite, Moment::AtTheWrite] {
        for change in [
            Change::TypedLine,
            Change::OtherLine,
            Change::EachLine,
            Change::TypedWord,
        ] {
            // Two edits of one text with marks, and a word that is not in the
            // file yet, are no cases of this rule.
            if moment == Moment::BeforeTheWrite
                && (place == Place::BeforeMark || change == Change::TypedWord)
            {
                continue;
            }
            cases.extend(BLANKS.map(|blank| Typed {
                place,
                blank,
                moment,
                change,
            }));
        }
    }
    cases
}

fn long_page(n: usize, place: Option<Place>) -> String {
    let heavy = if place == Some(Place::BeforeMark) {
        "*heavy*"
    } else {
        "heavy"
    };
    page(
        n,
        TITLE,
        &format!("Alpha typed line\nGamma typed {heavy} tail\nBeta typed body"),
    )
}

fn saved_words(case: &Typed) -> Vec<(&'static str, &'static str)> {
    let all = [
        ("First", "Sfirst"),
        ("Alpha", "Salpha"),
        ("Gamma", "Sgamma"),
        ("Beta", "Sbeta"),
    ];
    let own = |word: &str| word == case.place.anchor().1;
    match case.change {
        Change::TypedWord => vec![(" word", " wordy")],
        Change::EachLine => all.to_vec(),
        Change::TypedLine => all.into_iter().filter(|(old, _)| own(old)).collect(),
        Change::OtherLine => all
            .into_iter()
            .filter(|(old, _)| !own(old))
            .take(1)
            .collect(),
    }
}

async fn outside_save(app: &TestEnvironment, n: usize, words: &[(&str, &str)]) {
    let mut text = read(app, n).await;
    for (old, new) in words {
        assert_eq!(text.matches(old).count(), 1, "{old:?} in {text:?}");
        text = text.replace(old, new);
    }
    app.write_org_file(&file(n), &text).await.expect("save");
}

/// How often the page's file was written, by the program and by Holon.
fn writes(app: &TestEnvironment, n: usize) -> usize {
    let targets = app.org_fs.write_targets();
    let page = std::path::PathBuf::from(file(n));
    targets.iter().filter(|path| path.ends_with(&page)).count()
}

fn typed_blank_at(place: Place) {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("runtime"));
    let cases = typed_at(place);
    let mut builder = TestEnvironmentBuilder::new();
    for n in 0..cases.len() {
        builder = builder.with_org_file(file(n), long_page(n, Some(place)));
    }
    let red = rt.clone().block_on(async {
        let mut app = builder.build(rt.clone()).await.expect("boot");
        app.settle().await;
        let reg = registry(&app).await;
        let type_word = |n: usize| {
            let cell = cell!(reg, n);
            let anchor = place.anchor().0;
            let at = cell.current().find(anchor).expect("the place") + anchor.len();
            let typed = format!(" word{}", cases[n].blank);
            cell.apply_text_op(TextOp::Insert {
                pos_codepoint: at,
                text: typed.clone(),
            })
            .expect("type");
            cell.anchor_cursor(at + typed.len(), CursorBias::Right)
                .expect("caret")
        };
        let mut carets = Vec::new();
        for (n, case) in cases.iter().enumerate() {
            if case.moment == Moment::AtRest {
                carets.push((n, type_word(n)));
            }
        }
        app.settle().await;
        let mut before = Vec::new();
        for (n, case) in cases.iter().enumerate() {
            if case.moment != Moment::AtRest {
                carets.push((n, type_word(n)));
            }
            if case.moment == Moment::AtTheWrite {
                tokio::time::timeout(std::time::Duration::from_secs(20), async {
                    while !read(&app, n).await.contains(" word") {
                        tokio::time::sleep(std::time::Duration::from_millis(1)).await;
                    }
                })
                .await
                .expect("Holon writes the typed word");
            }
            before.push(writes(&app, n));
            outside_save(&app, n, &saved_words(case)).await;
        }
        app.settle().await;
        // The typed word that waited, then the merge: each is one write.
        let own: Vec<usize> = (0..cases.len())
            .map(|n| writes(&app, n) - before[n] - 1)
            .collect();
        let mut lives = Vec::new();
        for (n, caret) in &carets {
            let cell = cell!(reg, *n);
            lives.push(cell.current());
            cell.apply_text_op(TextOp::Insert {
                pos_codepoint: cell.resolve_cursor(caret).expect("caret"),
                text: "on".into(),
            })
            .expect("type on");
        }
        app.settle().await;
        let mut red = Vec::new();
        for ((n, _), live) in carets.iter().zip(lives) {
            let case = &cases[*n];
            let saved = read(&app, *n).await;
            let copies = copies(&app, *n).await;
            let mut want: Vec<String> = saved_words(case)
                .iter()
                .map(|(_, new)| new.to_string())
                .collect();
            if case.change != Change::TypedWord {
                want.push(format!(" word{}on", case.blank));
            }
            let lacks: Vec<_> = want.iter().filter(|part| !saved.contains(*part)).collect();
            let most = if case.moment == Moment::AtRest { 1 } else { 2 };
            let ok = lacks.is_empty() && copies.is_empty() && own[*n] <= most;
            println!(
                "[case] typed {n} {} {case:?}: lacks {lacks:?}, writes by Holon {}, live after the save {live:?}, file \
                 {saved:?}, copies {}",
                if ok { "green" } else { "RED" },
                own[*n],
                copies.len()
            );
            if !ok {
                red.push(*n);
            }
        }
        app.stop_app().await.expect("stop");
        red
    });
    finish(&format!("typed at {place:?}"), red, cases.len());
}

#[test]
fn a_blank_typed_at_the_end_of_the_title() {
    typed_blank_at(Place::TitleEnd);
}

#[test]
fn a_blank_typed_at_the_end_of_an_inner_line() {
    typed_blank_at(Place::LineEnd);
}

#[test]
fn a_blank_typed_at_the_end_of_the_text() {
    typed_blank_at(Place::TextEnd);
}

#[test]
fn a_blank_typed_inside_a_line() {
    typed_blank_at(Place::InLine);
}

#[test]
fn a_blank_typed_before_a_mark() {
    typed_blank_at(Place::BeforeMark);
}

/// The other side: the program saves only a blank at the end of a line, the
/// person has a real edit in the same block, and the program then types on.
#[test]
fn a_blank_that_the_program_adds_leaves_both_edits() {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("runtime"));
    let mut cases = Vec::new();
    for place in [Place::TitleEnd, Place::LineEnd, Place::TextEnd] {
        for blank in [" ", "\t", "  "] {
            for own_line in [false, true] {
                for written in [false, true] {
                    cases.push((place, blank, own_line, written));
                }
            }
        }
    }
    let mut builder = TestEnvironmentBuilder::new();
    for n in 0..cases.len() {
        builder = builder.with_org_file(file(n), long_page(n, None));
    }
    let red = rt.clone().block_on(async {
        let mut app = builder.build(rt.clone()).await.expect("boot");
        app.settle().await;
        let reg = registry(&app).await;
        for with_write in [true, false] {
            for (n, &(place, blank, own_line, written)) in cases.iter().enumerate() {
                if written != with_write {
                    continue;
                }
                let cell = cell!(reg, n);
                let line = if own_line { place.anchor().1 } else { "Gamma" };
                let at = cell.current().find(line).expect("the line") + line.len();
                cell.apply_text_op(TextOp::Insert {
                    pos_codepoint: at,
                    text: " holon".into(),
                })
                .expect("type");
                if !written {
                    let end = place.anchor().0;
                    outside_save(&app, n, &[(end, &format!("{end}{blank}"))]).await;
                }
            }
            app.settle().await;
            for (n, &(place, blank, own_line, written)) in cases.iter().enumerate() {
                if written && with_write {
                    let end = place.anchor().0;
                    let end = if own_line {
                        end.split_once(' ').expect("words").1
                    } else {
                        end
                    };
                    outside_save(&app, n, &[(end, &format!("{end}{blank}"))]).await;
                }
            }
            app.settle().await;
        }
        let mut red = Vec::new();
        let mut before = Vec::new();
        for (n, &(place, blank, ..)) in cases.iter().enumerate() {
            let text = read(&app, n).await;
            let end = place.anchor().0.split_once(' ').expect("words").1;
            let kept = text.contains(&format!("{end}{blank}\n"));
            let now = if kept {
                format!("{end}{blank}")
            } else {
                end.to_string()
            };
            outside_save(&app, n, &[(&now, &format!("{end}{blank}more"))]).await;
            before.push((kept, text));
        }
        app.settle().await;
        for (n, (case, (kept, before))) in cases.iter().zip(before).enumerate() {
            let live = cell!(reg, n).current();
            let saved = read(&app, n).await;
            let copies = copies(&app, n).await;
            let more = format!("{}more", case.1);
            let ok = [&live, &saved]
                .iter()
                .all(|text| text.contains(" holon") && text.contains(&more))
                && copies.is_empty();
            println!(
                "[case] program {n} {} {case:?}: the file kept the blank {kept} {before:?}, live \
                 {live:?}, file {saved:?}, copies {}",
                if ok { "green" } else { "RED" },
                copies.len()
            );
            if !ok {
                red.push(n);
            }
        }
        app.stop_app().await.expect("stop");
        red
    });
    finish("program", red, cases.len());
}
