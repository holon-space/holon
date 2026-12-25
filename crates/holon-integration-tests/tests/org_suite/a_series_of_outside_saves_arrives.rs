//! A program saves one page again and again while nobody edits it in Holon:
//! at rest the block and the file hold the last save, and no conflict copy
//! exists.
//!
//! @pbt kind harness
//! @pbt covers outside-save-series — each save of a file reaches the block

use std::sync::Arc;
use std::time::Duration;

use holon_api::InlineMark;
use holon_api::inline_mark::marks_from_json;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_integration_tests::test_tracing::SpanCollector;
use holon_integration_tests::test_tracing::begin_test_scope;
use holon_turso::turso::ConnectOpts;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use proptest::strategy::ValueTree as _;
use proptest::test_runner::TestRunner;

const FILE: &str = "Agents/session.org";

/// What the title or the text line is made of, beside its number.
#[derive(Clone, Copy, Debug, PartialEq)]
enum Words {
    Plain,
    /// Two slashes that org reads as italics.
    Path,
    Bold,
    Link,
    Tag,
    /// Cut after a number of characters, which leaves a space at the end.
    Cut,
    Tab,
    /// Several lines with blanks at their ends, where the part can hold them.
    Lines,
    /// Empty lines at the end, where the part can hold them.
    Empty,
}

const WORDS: [Words; 9] = [
    Words::Plain,
    Words::Path,
    Words::Bold,
    Words::Link,
    Words::Tag,
    Words::Cut,
    Words::Tab,
    Words::Lines,
    Words::Empty,
];

impl Words {
    fn text(self, what: &str, n: usize) -> String {
        match self {
            Self::Plain => format!("{what} {n} — plain words"),
            Self::Path => format!("{what} {n} from=\"uds:/run/socks/{n}.sock\" name"),
            Self::Bold => format!("{what} {n} is *heavy* here"),
            Self::Link => format!("{what} {n} see [[https://example.org/{n}][page]]"),
            Self::Tag => format!("{what} {n} <note> <id>x{n}</id> <sum>Event: \"part"),
            Self::Cut => format!("{what} {n} is cut after the "),
            Self::Tab => format!("{what} {n} ends with a tab\t"),
            Self::Lines if what == "Text" => {
                format!("{what} {n} first \nsecond {n}\t\n\nlast {n} \t")
            }
            Self::Empty if what == "Text" => format!("{what} {n} before empty lines\n\n \n"),
            Self::Lines | Self::Empty => format!("{what} {n} ends with blanks \t "),
        }
    }
}

#[derive(Clone, Copy, Debug)]
enum Pause {
    /// Until Holon is at rest.
    Rest,
    Millis(u64),
}

#[derive(Clone, Debug)]
struct Save {
    /// The bytes of the version before come back, as when another program puts
    /// an old state of the vault back.
    back: bool,
    title: Option<Words>,
    drawer: Option<Words>,
    text: Option<Words>,
    /// The first word of the title and of the text line gets or loses its
    /// bold, on words that may stand already.
    bold: [bool; 2],
    /// Steps to another of the `KEYWORDS`.
    keyword: usize,
    by_rename: bool,
    /// Before the next save.
    pause: Pause,
}

#[derive(Clone, Debug)]
struct Series {
    /// Holon starts again on the first version before the saves.
    restarted: bool,
    /// Of the first version, one of the `KEYWORDS`.
    keyword: usize,
    first: Words,
    saves: Vec<Save>,
}

const KEYWORDS: [&str; 3] = ["", "TODO", "DONE"];

#[derive(Clone)]
struct Page {
    keyword: usize,
    bold: [bool; 2],
    title: String,
    stamp: usize,
    prompt: String,
    text: String,
}

impl Page {
    /// The title and the text line as org writes them.
    fn lines(&self) -> [String; 2] {
        [(&self.title, self.bold[0]), (&self.text, self.bold[1])].map(|(line, bold)| {
            if !bold {
                return line.clone();
            }
            let (first, rest) = line.split_once(' ').expect("two words");
            format!("*{first}* {rest}")
        })
    }

    fn org(&self) -> String {
        let Self { stamp, prompt, .. } = self;
        let keyword = KEYWORDS[self.keyword];
        let space = if keyword.is_empty() { "" } else { " " };
        let [title, text] = self.lines();
        format!(
            "#+ID: session-page\n* {keyword}{space}{title}\n:PROPERTIES:\n:ID: session-block\n\
             :STATE: working\n:UPDATED-AT: 2026-01-01T00:00:{stamp:02}Z\n\
             :LAST-PROMPT: {prompt}\n:END:\n{text}\n"
        )
    }
}

/// The words between two stars, in their order.
fn bold_words(org: &str) -> Vec<&str> {
    org.split_whitespace()
        .filter_map(|word| word.strip_prefix('*')?.strip_suffix('*'))
        .filter(|word| !word.is_empty())
        .collect()
}

async fn save(app: &TestEnvironment, text: &str, by_rename: bool) {
    if !by_rename {
        app.write_org_file(FILE, text).await.expect("save");
        return;
    }
    let temporary = app.org_file_path("Agents/session.org.tmp");
    app.org_fs
        .write(&temporary, text.as_bytes())
        .await
        .expect("write the temporary file");
    app.org_fs
        .rename_file(&temporary, &app.org_file_path(FILE))
        .expect("replace the page's file");
}

async fn wrong_at_rest(app: &TestEnvironment, page: &Page) -> Vec<String> {
    let mut wrong = Vec::new();
    let file = app
        .org_fs
        .read_to_string(&app.org_file_path(FILE))
        .await
        .expect("read the page's file");
    // Holon has nothing of its own to write, so each blank stays too, but for
    // the blanks at the end of the whole text (#2493).
    let org = page.org();
    let lines = org.strip_suffix('\n').expect("a last line");
    let without_end = format!("{}\n", lines.trim_end_matches([' ', '\t']));
    if file != org && file != without_end {
        wrong.push(format!("FILE holds {file:?}, not {org:?}"));
    }
    let bus = app
        .injector()
        .expect("injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>();
    wrong.extend(bus.current().iter().map(|c| format!("NOTICE {c:?}")));
    let sql = "SELECT content, marks, properties FROM block_raw WHERE id = 'block:session-block'";
    let rows = app.query_sql(sql).await.expect("read the block");
    let row = format!("{:?}", rows[0]);
    let content = rows[0]["content"].as_string().expect("text");
    let start = |line: &str| {
        line.split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ")
    };
    for line in [&page.title, &page.text] {
        if !content.contains(&start(line)) {
            wrong.push(format!("STORE lacks {:?}: {content:?}", start(line)));
        }
    }
    let marks = rows[0]["marks"].as_string();
    let mut marks = marks.map_or(Vec::new(), |m| marks_from_json(m).expect("marks"));
    marks.retain(|m| m.mark == InlineMark::Bold);
    marks.sort_by_key(|m| m.start);
    let chars: Vec<char> = content.chars().collect();
    let bold: Vec<String> = marks
        .iter()
        .map(|m| chars[m.start..m.end].iter().collect())
        .collect();
    if bold != bold_words(&page.lines().join(" ")) {
        wrong.push(format!("STORE has {bold:?} in bold: {row}"));
    }
    let holon_api::Value::Object(properties) = &rows[0]["properties"] else {
        panic!("`properties` is not an object: {row}");
    };
    let keyword = properties.get("task_state").and_then(|v| v.as_string());
    if keyword.unwrap_or_default() != KEYWORDS[page.keyword] {
        wrong.push(format!("STORE has the keyword {keyword:?}: {row}"));
    }
    if !row.contains(&format!("00:00:{:02}Z", page.stamp)) {
        wrong.push(format!("STORE lacks the stamp {}: {row}", page.stamp));
    }
    let scanned = app.org_fs.scan_directory(app.org_root()).await;
    for path in scanned.expect("scan the vault").files {
        if holon_core::conflict_copy::is_conflict_copy(&path) {
            let copy = app.org_fs.read_to_string(&path).await.expect("read");
            wrong.push(format!("COPY {copy:?}"));
        }
    }
    if wrong.iter().any(|w| w.starts_with("COPY")) {
        let warnings = SpanCollector::global().captured_warnings();
        let made = warnings
            .iter()
            .filter(|w| w.message.contains("conflict_copy"));
        wrong.extend(made.map(|w| format!("COPY MADE BY {w}")));
    }
    wrong
}

async fn run(rt: &Arc<tokio::runtime::Runtime>, loro: bool, series: &Series) -> Vec<String> {
    let mut page = Page {
        keyword: series.keyword,
        bold: [false; 2],
        title: series.first.text("Title", 0),
        stamp: 0,
        prompt: series.first.text("Prompt", 0),
        text: series.first.text("Text", 0),
    };
    let mut builder = TestEnvironmentBuilder::new().with_org_file(FILE, page.org());
    if !loro {
        builder = builder.without_loro();
    }
    let mut app = builder.build(rt.clone()).await.expect("first boot");
    app.settle().await;
    if series.restarted {
        app.stop_app().await.expect("stop");
        app.start_app(true).await.expect("start");
        app.settle().await;
    }
    let mut wrong = Vec::new();
    let mut before = page.clone();
    for (index, step) in series.saves.iter().enumerate() {
        let n = index + 1;
        let last = page.clone();
        if let Some(words) = step.title {
            page.title = words.text("Title", n);
        }
        if let Some(words) = step.drawer {
            page.stamp = n;
            page.prompt = words.text("Prompt", n);
        }
        if let Some(words) = step.text {
            page.text = words.text("Text", n);
        }
        page.keyword = (page.keyword + step.keyword) % KEYWORDS.len();
        for (bold, turn) in page.bold.iter_mut().zip(step.bold) {
            *bold ^= turn;
        }
        if step.back {
            page = before;
        }
        before = last;
        save(&app, &page.org(), step.by_rename).await;
        match step.pause {
            Pause::Rest => {
                app.settle().await;
                let found = wrong_at_rest(&app, &page).await;
                wrong.extend(found.iter().map(|w| format!("after save {n}: {w}")));
                if !wrong.is_empty() {
                    break;
                }
            }
            Pause::Millis(ms) => tokio::time::sleep(Duration::from_millis(ms)).await,
        }
    }
    if wrong.is_empty() {
        app.settle().await;
        let found = wrong_at_rest(&app, &page).await;
        wrong.extend(found.iter().map(|w| format!("at the end: {w}")));
    }
    app.stop_app().await.expect("stop");
    wrong
}

fn whole(words: Words, pause: Pause) -> Save {
    Save {
        back: false,
        title: Some(words),
        drawer: Some(words),
        text: Some(words),
        bold: [false; 2],
        keyword: 0,
        by_rename: true,
        pause,
    }
}

fn fixed() -> Vec<Series> {
    let mut cases = Vec::new();
    for words in WORDS {
        for restarted in [false, true] {
            cases.push(Series {
                restarted,
                keyword: 0,
                first: words,
                saves: vec![whole(words, Pause::Rest); 5],
            });
        }
    }
    // A page that Holon stopped taking in: the live text ends with a blank, the
    // row and the file do not.
    cases.push(Series {
        restarted: true,
        keyword: 0,
        first: Words::Cut,
        saves: vec![whole(Words::Plain, Pause::Rest)],
    });
    // One part of the block is cut, and the last save has nothing cut.
    for part in 0..3 {
        let cut = Save {
            back: false,
            title: Some([Words::Cut, Words::Plain, Words::Plain][part]),
            drawer: Some([Words::Plain, Words::Cut, Words::Plain][part]),
            text: Some([Words::Plain, Words::Plain, Words::Cut][part]),
            bold: [false; 2],
            keyword: 0,
            by_rename: true,
            pause: Pause::Rest,
        };
        cases.push(Series {
            restarted: false,
            keyword: 0,
            first: Words::Plain,
            saves: vec![cut, whole(Words::Plain, Pause::Rest)],
        });
    }
    let save = |title, drawer, text, by_rename, pause| Save {
        back: false,
        title,
        drawer,
        text,
        bold: [false; 2],
        keyword: 0,
        by_rename,
        pause,
    };
    use Words::*;
    cases.push(Series {
        restarted: false,
        keyword: 0,
        first: Plain,
        saves: vec![
            whole(Plain, Pause::Rest),
            whole(Cut, Pause::Rest),
            Save {
                back: true,
                ..save(None, None, None, true, Pause::Rest)
            },
        ],
    });
    cases.push(Series {
        restarted: true,
        keyword: 0,
        first: Plain,
        saves: vec![
            whole(Plain, Pause::Rest),
            whole(Cut, Pause::Rest),
            whole(Plain, Pause::Rest),
        ],
    });
    // Without Loro only a save within Holon's own write meets the blank.
    cases.push(Series {
        restarted: false,
        keyword: 1,
        first: Cut,
        saves: vec![
            Save {
                keyword: 1,
                ..save(Some(Bold), None, None, false, Pause::Millis(5))
            },
            save(None, Some(Bold), Some(Bold), true, Pause::Rest),
        ],
    });
    cases.push(Series {
        restarted: true,
        keyword: 1,
        first: Link,
        saves: vec![
            save(None, Some(Tag), Some(Plain), true, Pause::Rest),
            save(Some(Plain), Some(Tag), Some(Cut), false, Pause::Millis(2)),
            save(None, Some(Link), Some(Path), false, Pause::Millis(3)),
            save(Some(Tag), None, Some(Link), true, Pause::Rest),
        ],
    });
    cases.push(Series {
        restarted: false,
        keyword: 1,
        first: Plain,
        saves: vec![
            save(None, Some(Plain), None, true, Pause::Rest),
            save(Some(Path), Some(Link), Some(Cut), false, Pause::Millis(12)),
            save(None, Some(Plain), None, false, Pause::Millis(12)),
            save(Some(Bold), Some(Cut), Some(Path), false, Pause::Millis(173)),
            Save {
                keyword: 1,
                ..save(Some(Plain), None, None, false, Pause::Millis(207))
            },
        ],
    });
    // Only the marks change, then only the keyword.
    let at_rest = || save(None, None, None, true, Pause::Rest);
    cases.push(Series {
        restarted: false,
        keyword: 1,
        first: Plain,
        saves: vec![
            Save {
                bold: [true; 2],
                ..at_rest()
            },
            Save {
                keyword: 1,
                ..at_rest()
            },
        ],
    });
    for millis in [0, 5, 50] {
        cases.push(Series {
            restarted: false,
            keyword: 1,
            first: Words::Plain,
            saves: [(1, Pause::Millis(millis)), (2, Pause::Rest)]
                .repeat(2)
                .into_iter()
                .map(|(keyword, pause)| Save {
                    keyword,
                    ..whole(Words::Plain, pause)
                })
                .collect(),
        });
    }
    cases
}

fn series() -> impl Strategy<Value = Series> {
    let words = || proptest::sample::select(WORDS.to_vec());
    let pause = prop_oneof![
        Just(Pause::Rest),
        (0u64..400).prop_map(Pause::Millis),
        (0u64..20).prop_map(Pause::Millis),
    ];
    let words_or_not = || proptest::option::of(words());
    let bold = || any::<[bool; 2]>();
    // A third of the saves changes only the marks or only the keyword.
    let change = prop_oneof![
        4 => (words_or_not(), words_or_not(), words_or_not(), bold(), 0..3usize),
        1 => bold().prop_map(|bold| (None, None, None, bold, 0)),
        1 => (1..3usize).prop_map(|keyword| (None, None, None, [false; 2], keyword)),
    ];
    let save = (change, any::<bool>(), pause, proptest::bool::weighted(0.15)).prop_map(
        |((title, mut drawer, text, bold, keyword), by_rename, pause, back)| {
            let words = title.or(drawer).or(text);
            // Each save changes something.
            if words.is_none() && bold == [false; 2] && keyword == 0 {
                drawer = Some(Words::Plain);
            }
            Save {
                back,
                title,
                drawer,
                text,
                bold,
                keyword,
                by_rename,
                pause,
            }
        },
    );
    (
        any::<bool>(),
        0..KEYWORDS.len(),
        words(),
        proptest::collection::vec(save, 2..=6),
    )
        .prop_map(|(restarted, keyword, first, saves)| Series {
            restarted,
            keyword,
            first,
            saves,
        })
}

fn check(loro: bool) {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("runtime"));
    let drawn: usize = std::env::var("PROPTEST_CASES").map_or(8, |n| n.parse().expect("a number"));
    let mut runner = TestRunner::default();
    let mut cases = fixed();
    cases.extend((0..drawn).map(|_| series().new_tree(&mut runner).expect("a case").current()));
    let mut red = Vec::new();
    for (index, case) in cases.iter().enumerate() {
        begin_test_scope();
        let wrong = rt.block_on(run(&rt, loro, case));
        let colour = if wrong.is_empty() { "green" } else { "RED" };
        println!("[case] loro {loro} {index} {colour} {case:?}");
        for w in &wrong {
            println!("[case]     {w}");
        }
        if !wrong.is_empty() {
            red.push(index);
        }
    }
    assert!(
        red.is_empty(),
        "{} of {} cases are red: {red:?}",
        red.len(),
        cases.len()
    );
}

#[test]
fn loro() {
    check(true);
}

#[test]
fn store() {
    check(false);
}

/// Runs `sql` on the store of the stopped app and gives the hash that the
/// page's file row holds then.
fn recorded_hash(app: &TestEnvironment, sql: Option<String>) -> String {
    let db = TursoBackend::open_database(app.temp_path().join("test.db")).expect("the store");
    let store = db.connect(ConnectOpts::new()).expect("connect");
    if let Some(sql) = sql {
        store.execute(sql).expect("change the row");
    }
    let row = holon_api::EntityUri::file(FILE);
    let rows = store
        .prepare(format!("SELECT content_hash FROM file WHERE id = '{row}'"))
        .and_then(|mut rows| rows.run_collect_rows())
        .expect("read the row");
    assert_eq!(rows.len(), 1, "one row for the page's file");
    rows[0][0].to_string()
}

/// A start of a build with another renderer version reads each file again.
/// Nobody edits: it changes no file and makes no copy. Every kind of words
/// runs, so none is drawn.
fn a_new_version_reads_a_page_at_rest(loro: bool) {
    let rt = Arc::new(tokio::runtime::Runtime::new().expect("runtime"));
    let tag = if loro { "Upstream" } else { "Store" };
    let mut red = Vec::new();
    for words in WORDS {
        for saved in [false, true] {
            let mut page = Page {
                keyword: 0,
                bold: [false; 2],
                title: words.text("Title", 0),
                stamp: 0,
                prompt: words.text("Prompt", 0),
                text: words.text("Text", 0),
            };
            let mut builder = TestEnvironmentBuilder::new().with_org_file(FILE, page.org());
            if !loro {
                builder = builder.without_loro();
            }
            let wrong = rt.block_on(async {
                let mut app = builder.build(rt.clone()).await.expect("first boot");
                app.settle().await;
                if saved {
                    page.title = words.text("Title", 1);
                    page.stamp = 1;
                    page.prompt = words.text("Prompt", 1);
                    page.text = words.text("Text", 1);
                    save(&app, &page.org(), true).await;
                    app.settle().await;
                }
                app.stop_app().await.expect("stop");
                let path = app.org_file_path(FILE);
                let before = app.org_fs.read_to_string(&path).await.expect("read");
                let hash = |version: &str| {
                    holon_filesystem::base_sidecar::BaseSidecars::hash(&format!(
                        "{version}\0{tag}\0{before}"
                    ))
                };
                let current = hash(holon_filesystem::RENDERER_VERSION);
                assert_eq!(
                    recorded_hash(&app, None),
                    current,
                    "the page is not at rest"
                );
                let row = holon_api::EntityUri::file(FILE);
                let older = hash("0");
                recorded_hash(
                    &app,
                    Some(format!(
                        "UPDATE file SET content_hash = '{older}' WHERE id = '{row}'"
                    )),
                );
                app.start_app(true).await.expect("start");
                app.settle().await;
                let mut wrong = wrong_at_rest(&app, &page).await;
                let after = app.org_fs.read_to_string(&path).await.expect("read");
                if after != before {
                    wrong.push(format!("FILE changed from {before:?} to {after:?}"));
                }
                app.stop_app().await.expect("stop");
                if recorded_hash(&app, None) == older {
                    wrong.push("the start did not read the file again".to_string());
                }
                let blank = before.lines().any(|line| line.trim_end() != line);
                println!(
                    "[case] version: loro {loro} {words:?} saved {saved} blank in file {blank}"
                );
                wrong
            });
            if !wrong.is_empty() {
                println!("[case] version RED loro {loro} {words:?} saved {saved}: {wrong:?}");
                red.push((words, saved));
            }
        }
    }
    assert!(red.is_empty(), "red: {red:?}");
}

#[test]
fn a_new_version_reads_a_page_at_rest_loro() {
    a_new_version_reads_a_page_at_rest(true);
}
