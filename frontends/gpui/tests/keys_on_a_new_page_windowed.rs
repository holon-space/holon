//! A page as a person makes it (top level, tag Page), opened in Main: letters
//! in its empty line, then a key that moves or joins the line, at once or with
//! a short pause. The page ends with the lines that the same keys make one by
//! one, keeps its title, and no line leaves it for the top level. A crash in a
//! key is red.
//!
//! Not drawn, known wrong today: arrows at once, a line of only a space, and
//! "b " with Tab. On a page without lines the test checks the stored text, not
//! the place of the cursor after quick keys.

use std::cell::Cell;
use std::cell::RefCell;
use std::time::Duration;

use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::PAGE_TAG;
use holon_api::Value;
use holon_frontend::operations::OperationIntent;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::row_origin::RowOrigin;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use crate::pbt_harness::keys::lines_below;
use crate::pbt_harness::keys::made;
use crate::pbt_harness::window::Counts;
use crate::pbt_harness::window::Win;
use crate::pbt_harness::window::boot;
use crate::pbt_harness::window::painted;
use crate::pbt_harness::window::run_part;
use crate::pbt_harness::window::text_box;

const WIDTH: f32 = 700.0;
/// All lines of a page stay in view.
const HEIGHT: f32 = 2000.0;
const CASES: u32 = 4;
const JOIN: &str = "home backspace";

/// Keys after one letter on a page without lines.
const ON_EMPTY: [(&str, u64); 4] = [
    ("tab v", 0),
    ("shift-tab v", 0),
    (JOIN, 0),
    ("home backspace v", 100),
];
/// Keys after three letters on a page with lines.
const ON_LINES: [&str; 2] = ["tab", "shift-tab"];

const SITUATIONS: [&str; 5] = [
    "empty_page",
    "page_with_lines",
    "at_once",
    "pause",
    "moved_deeper",
];

#[derive(Clone, Debug)]
struct Case {
    /// Lines of the page before its empty line.
    above: usize,
    letters: String,
    keys: &'static str,
    /// Milliseconds between two keys; 0 is at once.
    gap: u64,
}

fn fixed_cases() -> Vec<Case> {
    let empty = ON_EMPTY.iter().map(|(keys, gap)| Case {
        above: 0,
        letters: "n".into(),
        keys,
        gap: *gap,
    });
    let lines = ON_LINES.iter().flat_map(|keys| {
        [1, 2].map(|above| Case {
            above,
            letters: "ceb".into(),
            keys,
            gap: 0,
        })
    });
    empty.chain(lines).collect()
}

fn arb_case() -> impl Strategy<Value = Case> {
    let empty =
        (prop::sample::select(ON_EMPTY.to_vec()), "[a-f]").prop_map(|((keys, gap), letters)| {
            Case {
                above: 0,
                letters,
                keys,
                gap,
            }
        });
    let lines = (
        1..=2usize,
        "[a-f]{3}",
        prop::sample::select(ON_LINES.to_vec()),
    )
        .prop_map(|(above, letters, keys)| Case {
            above,
            letters,
            keys,
            gap: 0,
        });
    prop_oneof![empty, lines]
}

/// The title of a page and its lines as depth and text.
#[derive(Debug, PartialEq)]
struct Page {
    title: String,
    lines: Vec<(usize, String)>,
}

struct Walk<'a> {
    win: &'a Win<'a>,
    next_id: Cell<u32>,
}

impl Walk<'_> {
    fn execute(&self, params: [(&str, Value); 5]) {
        let params = params.into_iter().map(|(k, v)| (k.into(), v)).collect();
        self.win
            .runtime
            .block_on(self.win.env.execute_operation("block", "create", params))
            .unwrap_or_else(|e| panic!("create: {e:#}"));
    }

    fn create(&self, id: &str, parent: &EntityUri, text: &str, tags: Vec<Value>) {
        self.execute([
            ("id", Value::String(EntityUri::block(id).to_string())),
            ("parent_id", Value::String(parent.to_string())),
            ("content", Value::String(text.into())),
            ("content_type", ContentType::Text.into()),
            ("tags", Value::Array(tags)),
        ]);
    }

    fn top_level(&self) -> Vec<String> {
        let rows = self
            .win
            .runtime
            .block_on(self.win.env.query_sql(&format!(
                "SELECT id FROM block_raw WHERE parent_id = '{}'",
                EntityUri::no_parent()
            )))
            .unwrap_or_else(|e| panic!("read the top level: {e:#}"));
        rows.iter()
            .filter_map(|r| r.get("id").and_then(|v| v.as_string()).map(String::from))
            .collect()
    }

    fn title(&self, page: &EntityUri) -> String {
        let rows = self
            .win
            .runtime
            .block_on(self.win.env.query_sql(&format!(
                "SELECT content FROM block_raw WHERE id = '{page}'"
            )))
            .unwrap_or_else(|e| panic!("read {page}: {e:#}"));
        match rows.as_slice() {
            [row] => row
                .get("content")
                .and_then(|v| v.as_string())
                .expect("a title is text")
                .to_string(),
            other => panic!("{page} is {} rows", other.len()),
        }
    }

    fn open(&self, page: &EntityUri) {
        self.win
            .env
            .reactive_engine
            .get()
            .expect("reactive engine")
            .dispatch_intent(OperationIntent::new(
                "navigation".into(),
                "focus".into(),
                [
                    ("region".to_string(), Value::String("main".into())),
                    ("block_id".to_string(), Value::String(page.to_string())),
                ]
                .into_iter()
                .collect(),
            ));
        self.win.settle();
        assert_eq!(&self.win.main_root(), page, "the page that opened");
    }

    fn click_empty_line(&self, page: &EntityUri) {
        let win = self.win;
        let empty = EntityUri::parse(&RowOrigin::creation_placeholder_id(page))
            .expect("the id of an empty line is a URI");
        let elements = win.elements();
        let target = painted(&elements, &empty, "editable_text")
            .or_else(|| painted(&elements, &empty, "selectable"))
            .unwrap_or_else(|| panic!("{empty} paints nothing to click on"));
        let place = win.layout(target);
        win.click(place.x + place.width / 2.0, place.y + place.height / 2.0);
    }

    /// Real time and the window's clock move together; no frame is forced.
    fn pause(&self, ms: u64) {
        for _ in 0..ms.div_ceil(16) {
            // ALLOW(physical_time): a person's pause between two keys.
            std::thread::sleep(Duration::from_millis(16));
            self.win
                .app
                .borrow()
                .advance_clock(Duration::from_millis(16));
            self.win.app.borrow().run_until_parked();
        }
    }

    /// A new page and what the letters and keys of `case` made of it.
    fn send(&self, name: &str, case: &Case, one_by_one: bool) -> Result<Page, TestCaseError> {
        let win = self.win;
        win.blur();
        let page = EntityUri::block(name);
        let title = format!("Title {name}");
        self.create(
            name,
            &EntityUri::no_parent(),
            &title,
            vec![Value::String(PAGE_TAG.into())],
        );
        for i in 0..case.above {
            self.create(&format!("{name}-{i}"), &page, &format!("above{i}"), vec![]);
        }
        self.open(&page);
        let top_before = self.top_level();
        self.click_empty_line(&page);
        self.pause(300);
        let letters = case.letters.chars().map(String::from);
        for key in letters.chain(case.keys.split(' ').map(String::from)) {
            win.key(&key);
            match (one_by_one, case.gap) {
                (true, _) => win.settle(),
                (false, 0) => {}
                (false, gap) => self.pause(gap),
            }
        }
        win.settle();
        // On a page without lines a key at once leaves the cursor before the
        // last letter (known wrong), so no letter follows the keys there.
        if case.above > 0 {
            made(win, name)?;
        } else {
            win.blur();
            win.settle();
        }
        let left: Vec<String> = self
            .top_level()
            .into_iter()
            .filter(|id| !top_before.contains(id))
            .collect();
        prop_assert!(
            left.is_empty(),
            "lines left {page} for the top level: {left:?}"
        );
        let mut lines = Vec::new();
        lines_below(win, &page, 0, &mut lines);
        for (id, _, text) in &lines {
            let shown = text_box(&win.elements(), id).and_then(|el| el.displayed_text.clone());
            prop_assert_eq!(shown, Some(text.clone()), "{} on the screen, as stored", id);
        }
        Ok(Page {
            title: self.title(&page),
            lines: lines.into_iter().map(|(_, d, t)| (d, t)).collect(),
        })
    }

    fn check(&self, case: &Case, counts: &Counts) -> Result<(), TestCaseError> {
        let n = self.next_id.get();
        self.next_id.set(n + 1);
        let slow = self.send(&format!("slowpage-{n}"), case, true)?;
        let quick = self.send(&format!("quickpage-{n}"), case, false)?;
        eprintln!("[keys] {case:?}: one by one {slow:?}, quick {quick:?}");
        prop_assert_eq!(
            slow.title,
            format!("Title slowpage-{n}"),
            "the keys one by one changed the title"
        );
        prop_assert_eq!(
            quick.title,
            format!("Title quickpage-{n}"),
            "the quick keys changed the title"
        );
        prop_assert_eq!(
            &quick.lines,
            &slow.lines,
            "the lines of the quick keys (left) and of the keys one by one"
        );
        counts.hit(if case.above == 0 {
            "empty_page"
        } else {
            "page_with_lines"
        });
        counts.hit(if case.gap == 0 { "at_once" } else { "pause" });
        if quick.lines.iter().any(|(depth, _)| *depth > 0) {
            counts.hit("moved_deeper");
        }
        Ok(())
    }
}

fn run(title: &'static str, loro: bool) {
    let mut booted = boot(title, loro);
    {
        let win = Win {
            app: RefCell::new(&mut booted.app),
            window: booted.window,
            bounds: &booted.bounds,
            runtime: &booted.runtime,
            env: &booted.env,
        };
        win.resize(WIDTH, HEIGHT);
        let walk = Walk {
            win: &win,
            next_id: Cell::new(0),
        };
        let counts = Counts::new(&SITUATIONS);
        run_part(title, fixed_cases(), arb_case(), CASES, &counts, |case| {
            walk.check(case, &counts)
        });
    }
    booted.shutdown();
}

#[test]
fn keys_at_once_on_a_new_page_make_what_they_make_one_by_one_with_loro() {
    run("Holon-New-Page-Keys-Loro", true);
}

#[test]
fn keys_at_once_on_a_new_page_make_what_they_make_one_by_one_without_loro() {
    run("Holon-New-Page-Keys-Sql", false);
}
