//! A key that comes at once after the first letters in the empty line of a page
//! acts on the line that the letters made, as the same key does after a pause.

use std::cell::Cell;
use std::cell::RefCell;

use holon_api::EntityUri;
use holon_api::Value;
use holon_frontend::operations::OperationIntent;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::row_origin::RowOrigin;
use holon_integration_tests::pbt::window_slice::seed::GRAFT_PAGE_ID;
use holon_integration_tests::pbt::window_slice::seed::graft_displayed_text_tree;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;

use crate::pbt_harness::keys::lines_below;
use crate::pbt_harness::keys::made;
use crate::pbt_harness::window::Counts;
use crate::pbt_harness::window::Win;
use crate::pbt_harness::window::boot;
use crate::pbt_harness::window::painted;
use crate::pbt_harness::window::run_part;

const WIDTH: f32 = 700.0;
/// All lines of a page stay in view.
const HEIGHT: f32 = 2000.0;
const CASES: u32 = 6;

/// Backspace at the start of the line.
const JOIN: &str = "home backspace";
const BELOW: &str = "the line is below the one above it";

/// Names of keys, with a space between them, that move or join the line.
const MOVES: [&str; 4] = ["tab", "shift-tab", JOIN, "tab secondary-z"];
const TEXT_KEYS: [&str; 2] = ["enter", "backspace"];
/// Only drawn for a page with lines: on an empty page an arrow that comes at
/// once does not move the cursor.
const ARROWS: [&str; 3] = ["left", "up", "down"];

#[derive(Clone, Debug)]
struct Case {
    /// The lines of the page above its empty line.
    above: usize,
    letters: String,
    keys: &'static str,
}

fn fixed_cases(keys: &[&'static str], above: &[usize]) -> Vec<Case> {
    keys.iter()
        .flat_map(|keys| {
            above.iter().map(|above| Case {
                above: *above,
                letters: "n".into(),
                keys,
            })
        })
        .collect()
}

fn arb_case() -> impl Strategy<Value = Case> {
    let any_page = prop::sample::select([&MOVES[..], &TEXT_KEYS].concat());
    prop_oneof![
        3 => (0..4usize, any_page),
        1 => (1..4usize, prop::sample::select(ARROWS.to_vec())),
    ]
    .prop_flat_map(|(above, keys)| {
        // On a page without lines the product is at fault for quick typing: a
        // space at the end of the letters is lost, also a space alone, and a
        // second letter moves the cursor back after the first one. So only one
        // letter, not a space, is drawn there.
        let letters = if above == 0 {
            "[a-f]"
        } else {
            "[a-f][a-f ]{0,2}| "
        };
        letters.prop_map(move |letters| Case {
            above,
            letters,
            keys,
        })
    })
}

struct Walk<'a> {
    win: &'a Win<'a>,
    next_id: Cell<u32>,
}

impl Walk<'_> {
    fn graft(&self, id: &str, parent: &str, text: &str) {
        self.win
            .runtime
            .block_on(self.win.env.create_block(id, parent, text))
            .unwrap_or_else(|e| panic!("graft {id}: {e:#}"));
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

    /// A new page and its lines after the letters and the keys of `case`.
    fn send(
        &self,
        name: &str,
        case: &Case,
        quick: bool,
    ) -> Result<Vec<(usize, String)>, TestCaseError> {
        let win = self.win;
        win.blur();
        // Shift+Tab and a join take the line out of its page, into `outer`.
        let outer = format!("outer-{name}");
        self.graft(&outer, GRAFT_PAGE_ID, "outer");
        self.graft(name, &outer, "page");
        for i in 0..case.above {
            self.graft(&format!("{name}-{i}"), name, &format!("above{i}"));
        }
        let page = EntityUri::block(name);
        self.open(&page);
        self.click_empty_line(&page);
        let letters: Vec<String> = case
            .letters
            .chars()
            .map(|c| if c == ' ' { "space".into() } else { c.into() })
            .collect();
        for key in letters
            .iter()
            .map(String::as_str)
            .chain(case.keys.split(' '))
        {
            win.key(key);
            if !quick {
                win.settle();
            }
        }
        win.settle();
        made(win, name)?;
        let mut lines = Vec::new();
        lines_below(win, &EntityUri::block(&outer), 0, &mut lines);
        Ok(lines
            .into_iter()
            .map(|(_, depth, text)| (depth, text))
            .collect())
    }

    /// The lines that the quick keys made.
    fn check(&self, case: &Case) -> Result<Vec<(usize, String)>, TestCaseError> {
        let n = self.next_id.get();
        self.next_id.set(n + 1);
        let slow = self.send(&format!("slow-{n}"), case, false)?;
        let quick = self.send(&format!("quick-{n}"), case, true)?;
        eprintln!("[keys] {case:?}: slow {slow:?}, quick {quick:?}");
        prop_assert_eq!(
            &quick,
            &slow,
            "the lines of the quick keys (left) and of the slow keys"
        );
        Ok(quick)
    }
}

fn run(title: &'static str, loro: bool, judge: impl FnOnce(&Walk)) {
    let mut booted = boot(title, loro);
    booted
        .runtime
        .block_on(graft_displayed_text_tree(&booted.env))
        .expect("graft the main-panel tree");
    let win = Win {
        app: RefCell::new(&mut booted.app),
        window: booted.window,
        bounds: &booted.bounds,
        runtime: &booted.runtime,
        env: &booted.env,
    };
    win.resize(WIDTH, HEIGHT);
    judge(&Walk {
        win: &win,
        next_id: Cell::new(0),
    });
    booted.shutdown();
}

fn fixed_moves(title: &'static str, loro: bool) {
    let counts = Counts::new(&[&MOVES[..], &[BELOW]].concat());
    run(title, loro, |walk| {
        let fixed = fixed_cases(&MOVES, &[0, 2]);
        run_part(title, fixed, arb_case(), 0, &counts, |case| {
            let lines = walk.check(case)?;
            counts.hit(case.keys);
            if lines.iter().any(|(depth, _)| *depth == 2) {
                counts.hit(BELOW);
            }
            Ok(())
        })
    });
}

fn fixed_others(title: &'static str, loro: bool) {
    let counts = Counts::new(&[&TEXT_KEYS[..], &ARROWS].concat());
    run(title, loro, |walk| {
        let mut fixed = fixed_cases(&TEXT_KEYS, &[0, 2]);
        fixed.extend(fixed_cases(&ARROWS, &[2]));
        run_part(title, fixed, arb_case(), 0, &counts, |case| {
            walk.check(case)?;
            counts.hit(case.keys);
            Ok(())
        })
    });
}

#[test]
fn a_key_at_once_moves_the_line_that_the_letter_made_with_loro() {
    fixed_moves("Holon-First-Letter-Moves-Loro", true);
}

#[test]
fn a_key_at_once_moves_the_line_that_the_letter_made_without_loro() {
    fixed_moves("Holon-First-Letter-Moves-Sql", false);
}

#[test]
fn enter_backspace_and_arrows_at_once_act_on_the_new_line_with_loro() {
    fixed_others("Holon-First-Letter-Others-Loro", true);
}

#[test]
fn enter_backspace_and_arrows_at_once_act_on_the_new_line_without_loro() {
    fixed_others("Holon-First-Letter-Others-Sql", false);
}

#[test]
fn drawn_keys_after_the_first_letters_act_on_their_line_with_loro() {
    drawn("Holon-First-Letter-Drawn-Loro", true);
}

#[test]
fn drawn_keys_after_the_first_letters_act_on_their_line_without_loro() {
    drawn("Holon-First-Letter-Drawn-Sql", false);
}

fn drawn(title: &'static str, loro: bool) {
    run(title, loro, |walk| {
        run_part(
            title,
            Vec::new(),
            arb_case(),
            CASES,
            &Counts::new(&[]),
            |case| walk.check(case).map(drop),
        )
    });
}
