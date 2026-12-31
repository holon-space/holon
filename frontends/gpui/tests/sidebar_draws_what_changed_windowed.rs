//! The sidebar draws only what changed. A letter and a caret blink build none
//! of its rows, and after each step it shows the rows that a full drawing of
//! the same state shows: the visible pages in their order, without a gap.
//!
//! No step here forces a frame before it is judged. A refresh of the window
//! draws every view, so it would hide a sidebar that missed its change. The
//! witness is `bridge_hold::refresh_witness`: only a refresh draws it.
//!
//! Run: `cargo nextest run -p holon-gpui --test main
//! sidebar_draws_what_changed_windowed:: --features holon-gpui/pbt`

use std::cell::Cell;
use std::cell::RefCell;
use std::time::Duration;

use gpui::InputEvent;
use holon_api::ContentType;
use holon_api::EntityUri;
use holon_api::PAGE_TAG;
use holon_api::Value;
use holon_frontend::expand_toggle_id_for;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::geometry::Rect;
use holon_gpui::bridge_hold::take_panels_built;
use holon_gpui::bridge_hold::take_refreshes;
use holon_gpui::bridge_hold::take_rows_built;
use proptest::prelude::*;

use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::poll_until;
use crate::pbt_harness::window::Booted;
use crate::pbt_harness::window::Counts;
use crate::pbt_harness::window::Win;
use crate::pbt_harness::window::boot;
use crate::pbt_harness::window::run_part;

const WIDTH: f32 = 1200.0;
const HEIGHTS: [f32; 2] = [800.0, 420.0];
const SIDEBAR: &str = "block:default-left-sidebar";
const WRITTEN: &str = "written-page";
const TYPED: &str = "written-typed";
const CASES: u32 = 8;
const SITUATIONS: [&str; 10] = [
    "letter drawn",
    "add",
    "rename",
    "move",
    "delete",
    "fold",
    "fold by click",
    "scroll",
    "open",
    "height",
];

#[derive(Clone, Debug)]
enum Step {
    Letter,
    Blink,
    Add {
        under: Option<usize>,
        title: u8,
    },
    Rename {
        page: usize,
        title: u8,
    },
    /// The store refuses to move a page out of all pages.
    Move {
        page: usize,
        under: usize,
    },
    /// The `page`-th of the pages without children.
    Delete {
        page: usize,
    },
    Fold {
        page: usize,
    },
    FoldByClick {
        page: usize,
    },
    Scroll {
        by: i16,
    },
    Open {
        page: usize,
    },
    Height {
        which: bool,
    },
}

#[derive(Clone, Debug)]
struct Case {
    pages: usize,
    steps: Vec<Step>,
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let page = || 0..256usize;
    let under = || proptest::option::of(0..256usize);
    let step = prop_oneof![
        4 => Just(Step::Letter),
        1 => Just(Step::Blink),
        2 => (under(), any::<u8>()).prop_map(|(under, title)| Step::Add { under, title }),
        2 => (page(), any::<u8>()).prop_map(|(page, title)| Step::Rename { page, title }),
        2 => (page(), page()).prop_map(|(page, under)| Step::Move { page, under }),
        2 => page().prop_map(|page| Step::Delete { page }),
        2 => page().prop_map(|page| Step::Fold { page }),
        1 => page().prop_map(|page| Step::FoldByClick { page }),
        2 => (-2000..2000i16).prop_map(|by| Step::Scroll { by }),
        1 => page().prop_map(|page| Step::Open { page }),
        1 => any::<bool>().prop_map(|which| Step::Height { which }),
    ];
    proptest::collection::vec(step, 1..10)
}

fn cases() -> impl Strategy<Value = Case> {
    (0..60usize, steps()).prop_map(|(pages, steps)| Case { pages, steps })
}

#[derive(Clone, Debug)]
struct Page {
    id: String,
    title: String,
    parent: Option<String>,
    folded: bool,
}

/// A row of the sidebar on the screen.
#[derive(Clone, Debug, PartialEq)]
struct Shown {
    id: String,
    title: String,
    /// The row's box inside the sidebar.
    place: Rect,
}

struct Sidebar<'a> {
    win: Win<'a>,
    counts: &'a Counts,
    pages: RefCell<Vec<Page>>,
    made: Cell<usize>,
}

impl Sidebar<'_> {
    fn execute<const N: usize>(&self, entity: &str, op: &str, params: [(&str, Value); N]) {
        let params: holon_api::StorageEntity =
            params.into_iter().map(|(k, v)| (k.into(), v)).collect();
        let context = format!("{entity}.{op} {params:?}");
        self.win
            .runtime
            .block_on(self.win.env.test_ctx().execute_op(entity, op, params))
            .unwrap_or_else(|e| panic!("{context}: {e:#}"));
    }

    fn uri(id: &str) -> Value {
        Value::String(EntityUri::block(id).to_string())
    }

    fn create_page(&self, id: &str, title: &str, parent: Option<&str>) {
        let parent = match parent {
            Some(parent) => Self::uri(parent),
            None => Value::String(EntityUri::no_parent().to_string()),
        };
        self.execute(
            "block",
            "create",
            [
                ("id", Self::uri(id)),
                ("parent_id", parent),
                ("content", Value::String(title.to_string())),
                ("content_type", ContentType::Text.into()),
                ("tags", Value::Array(vec![Value::String(PAGE_TAG.into())])),
            ],
        );
    }

    fn set(&self, id: &str, field: &str, value: Value) {
        self.execute(
            "block",
            "set_field",
            [
                ("id", Self::uri(id)),
                ("field", Value::String(field.to_string())),
                ("value", value),
            ],
        );
    }

    /// Lets every change reach the window, and forces no frame.
    fn pump(&self) {
        self.win.runtime.block_on(self.win.env.settle());
        self.win.app.borrow().run_until_parked();
    }

    fn dispatch(&self, event: gpui::PlatformInput) {
        let window = self.win.window;
        self.win.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, cx| window.dispatch_event(event, cx))
                .expect("the window is alive for an event")
        });
    }

    fn band(&self) -> Rect {
        self.win.bounds.flush();
        self.win
            .bounds
            .all_elements()
            .into_iter()
            .map(|(_, info)| info)
            .find(|info| {
                info.entity_id.as_deref() == Some(SIDEBAR) && &*info.widget_type == "live_block"
            })
            .expect("the sidebar is painted")
            .clip
            .layout
    }

    /// The page rows of the sidebar, by their `selectable` box. The open page's
    /// title in the main panel has the same element id as its row's text, so
    /// the registry holds one of the two: the title is read from that one.
    fn shown(&self) -> Vec<Shown> {
        self.win.bounds.flush();
        let pages = self.pages.borrow();
        let elements = self.win.bounds.all_elements();
        let titles: std::collections::HashMap<&str, &str> = elements
            .iter()
            .filter(|(id, info)| &*info.widget_type == "text" && id.ends_with("-content"))
            .filter_map(|(_, info)| {
                Some((info.entity_id.as_deref()?, info.displayed_text.as_deref()?))
            })
            .collect();
        let mut rows: Vec<Shown> = elements
            .iter()
            .filter(|(_, info)| {
                &*info.widget_type == "selectable" && info.height > 0.0 && info.x < 300.0
            })
            .filter_map(|(_, info)| {
                let entity = info.entity_id.as_deref()?;
                let page = pages
                    .iter()
                    .find(|p| EntityUri::block(&p.id).as_str() == entity)?;
                Some(Shown {
                    id: page.id.clone(),
                    title: titles.get(entity)?.to_string(),
                    place: Rect {
                        x: info.x,
                        y: info.y,
                        width: info.width,
                        height: info.height,
                    },
                })
            })
            .collect();
        rows.sort_by(|a, b| a.place.y.total_cmp(&b.place.y));
        rows
    }

    /// The pages that the folds leave visible, from top to bottom.
    fn visible(&self) -> Vec<(String, String)> {
        fn below(pages: &[Page], parent: Option<&str>, out: &mut Vec<(String, String)>) {
            let mut children: Vec<&Page> = pages
                .iter()
                .filter(|p| p.parent.as_deref() == parent)
                .collect();
            children.sort_by(|a, b| a.title.cmp(&b.title));
            for page in children {
                out.push((page.id.clone(), page.title.clone()));
                if !page.folded {
                    below(pages, Some(&page.id), out);
                }
            }
        }
        let mut out = Vec::new();
        below(&self.pages.borrow(), None, &mut out);
        out
    }

    /// `None`, or what is wrong with `shown`.
    fn wrong_content(&self, shown: &[Shown]) -> Option<String> {
        let visible = self.visible();
        let rows: Vec<(String, String)> = shown
            .iter()
            .map(|r| (r.id.clone(), r.title.clone()))
            .collect();
        let (Some(first), Some(last)) = (shown.first(), shown.last()) else {
            return (!visible.is_empty())
                .then(|| format!("no page is shown, {} are visible", visible.len()));
        };
        let Some(start) = visible.iter().position(|v| *v == rows[0]) else {
            return Some(format!("{:?} is shown and is not a visible page", rows[0]));
        };
        let end = start + rows.len();
        if visible.get(start..end) != Some(&rows[..]) {
            return Some(format!(
                "shown {rows:?}, wanted {:?}",
                &visible[start..end.min(visible.len())]
            ));
        }
        let band = self.band();
        let row = 40.0;
        if start > 0 && first.place.y > band.y + row {
            return Some(format!("nothing is shown above {first:?}"));
        }
        let bottom = last.place.y + last.place.height;
        if end < visible.len() && bottom < band.y + band.height - row {
            return Some(format!("nothing is shown below {last:?}, sidebar {band:?}"));
        }
        None
    }

    fn check_content(&self, after: &str) -> Result<(), TestCaseError> {
        let mut wrong = None;
        poll_until(HANG_DEADLINE.at_most(Duration::from_secs(15)), || {
            self.pump();
            wrong = self.wrong_content(&self.shown());
            wrong.is_none()
        });
        if let Some(wrong) = wrong {
            return Err(TestCaseError::fail(format!("after {after}: {wrong}")));
        }
        let before = self.shown();
        self.win.settle();
        prop_assert_eq!(
            &before,
            &self.shown(),
            "after {}: a full drawing shows other rows than the sidebar did",
            after
        );
        Ok(())
    }

    fn open(&self, page: &str) {
        self.execute(
            "navigation",
            "focus",
            [
                ("region", Value::from(holon_api::Region::Main)),
                ("block_id", Self::uri(page)),
            ],
        );
    }

    fn start_typing(&self) {
        if self.win.focused() != Some(EntityUri::block(TYPED)) {
            self.open(WRITTEN);
            self.win.settle();
            self.win.rows_painted(&[TYPED], None, WIDTH);
            self.win.edit(TYPED, WIDTH);
        }
        self.win.settle();
        let window = self.win.window;
        self.win.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, _| window.refresh())
                .expect("the window is alive for a refresh")
        });
        self.pump();
        assert!(
            take_refreshes() > 0,
            "the witness does not work: a refresh of the window did not draw it"
        );
        take_rows_built();
        take_panels_built();
    }

    fn key(&self) {
        let key = gpui::Keystroke::parse("x").expect("a key name");
        let window = self.win.window;
        self.win.app.borrow_mut().update(|cx| {
            window
                .update(cx, |_, window, cx| window.dispatch_keystroke(key, cx))
                .expect("the window is alive for a key")
        });
        self.pump();
    }

    /// Judges a step that changes only the typed line.
    fn check_idle_sidebar(&self, step: &str) -> Result<(), TestCaseError> {
        prop_assert!(
            take_refreshes() == 0,
            "a refresh of the window ran in the {step}"
        );
        if step == "letter" && take_panels_built() > 0 {
            self.counts.hit("letter drawn");
        }
        let built: usize = take_rows_built().iter().map(Vec::len).sum();
        prop_assert!(
            built == 0,
            "a {step} built {built} sidebar rows, {} pages are visible",
            self.visible().len()
        );
        Ok(())
    }

    /// Judges the drawings of the sidebar since the last call: each builds
    /// only the rows that fit in sight, and a row cut at each edge.
    fn check_work(&self, after: &str) -> Result<(), TestCaseError> {
        let drawings = take_rows_built();
        let shown = self.shown();
        let Some(row) = shown.iter().map(|r| r.place.height).min_by(f32::total_cmp) else {
            return Ok(());
        };
        let fit = (self.band().height / row).ceil() as usize + 2;
        for rows in drawings
            .iter()
            .filter(|rows| rows.iter().any(|r| r.id().starts_with("side-")))
        {
            prop_assert!(
                rows.len() <= fit,
                "after {}: one drawing of the sidebar built {} rows, {} fit in sight",
                after,
                rows.len(),
                fit
            );
        }
        Ok(())
    }

    fn has_children(&self, id: &str) -> bool {
        self.pages
            .borrow()
            .iter()
            .any(|p| p.parent.as_deref() == Some(id))
    }

    fn pick(&self, n: usize) -> Option<Page> {
        let pages = self.pages.borrow();
        (!pages.is_empty()).then(|| pages[n % pages.len()].clone())
    }

    fn change(&self, id: &str, change: impl FnOnce(&mut Page)) {
        let mut pages = self.pages.borrow_mut();
        change(
            pages
                .iter_mut()
                .find(|p| p.id == id)
                .expect("a stored page"),
        );
    }

    fn is_below(&self, id: &str, top: &str) -> bool {
        let pages = self.pages.borrow();
        let mut at = Some(id.to_string());
        while let Some(id) = at {
            if id == top {
                return true;
            }
            at = pages
                .iter()
                .find(|p| p.id == id)
                .and_then(|p| p.parent.clone());
        }
        false
    }

    fn title(&self, drawn: u8) -> String {
        format!("pg-{drawn:03}-{}", self.made.get())
    }

    fn add(&self, under: Option<usize>, title: u8) {
        self.made.set(self.made.get() + 1);
        let page = Page {
            id: format!("side-{}", self.made.get()),
            title: self.title(title),
            parent: under.and_then(|n| self.pick(n)).map(|p| p.id),
            folded: false,
        };
        self.create_page(&page.id, &page.title, page.parent.as_deref());
        self.pages.borrow_mut().push(page);
    }

    fn delete(&self, page: &Page) {
        self.execute("block", "delete", [("id", Self::uri(&page.id))]);
        self.pages.borrow_mut().retain(|p| p.id != page.id);
    }

    fn step(&self, step: &Step) -> Result<(), TestCaseError> {
        match step {
            Step::Letter => {
                self.start_typing();
                // The first key after a mouse event switches gpui's input to
                // the keyboard, and that switch refreshes the whole window
                // (gpui `Window::dispatch_event`). The keys after it are
                // typing.
                self.key();
                take_refreshes();
                take_rows_built();
                take_panels_built();
                self.key();
                self.check_idle_sidebar("letter")?;
            }
            Step::Blink => {
                self.start_typing();
                self.win
                    .app
                    .borrow()
                    .advance_clock(Duration::from_millis(1100));
                self.pump();
                self.check_idle_sidebar("blink")?;
            }
            Step::Add { under, title } => {
                self.add(*under, *title);
                self.counts.hit("add");
            }
            Step::Rename { page, title } => {
                let Some(page) = self.pick(*page) else {
                    return Ok(());
                };
                self.made.set(self.made.get() + 1);
                let title = self.title(*title);
                self.set(&page.id, "content", Value::String(title.clone()));
                self.change(&page.id, |p| p.title = title);
                self.counts.hit("rename");
            }
            Step::Move { page, under } => {
                let (Some(page), Some(under)) = (self.pick(*page), self.pick(*under)) else {
                    return Ok(());
                };
                if self.is_below(&under.id, &page.id) {
                    return Ok(());
                }
                self.execute(
                    "block",
                    "move_block",
                    [
                        ("id", Self::uri(&page.id)),
                        ("parent_id", Self::uri(&under.id)),
                    ],
                );
                self.change(&page.id, |p| p.parent = Some(under.id));
                self.counts.hit("move");
            }
            Step::Delete { page } => {
                let leaves: Vec<Page> = self
                    .pages
                    .borrow()
                    .iter()
                    .filter(|p| !self.has_children(&p.id))
                    .cloned()
                    .collect();
                if leaves.is_empty() {
                    return Ok(());
                }
                self.delete(&leaves[page % leaves.len()]);
                self.counts.hit("delete");
            }
            Step::Fold { page } | Step::FoldByClick { page } => {
                let Some(page) = self.pick(*page) else {
                    return Ok(());
                };
                if !self.has_children(&page.id) {
                    return Ok(());
                }
                let folded = !page.folded;
                let chevron = expand_toggle_id_for(EntityUri::block(&page.id).as_str());
                let place = self.win.bounds.element_info(&chevron);
                match (step, place.filter(|p| p.height > 4.0)) {
                    (Step::FoldByClick { .. }, Some(place)) => {
                        let (x, y) = place.center();
                        self.win.click(x, y);
                        self.counts.hit("fold by click");
                    }
                    _ => {
                        self.set(&page.id, "collapsed", Value::Boolean(folded));
                        self.counts.hit("fold");
                    }
                }
                self.change(&page.id, |p| p.folded = folded);
            }
            Step::Scroll { by } => {
                let band = self.band();
                self.dispatch(
                    gpui::ScrollWheelEvent {
                        position: gpui::point(
                            gpui::px(band.x + band.width / 2.0),
                            gpui::px(band.y + band.height / 2.0),
                        ),
                        delta: gpui::ScrollDelta::Pixels(gpui::point(
                            gpui::px(0.0),
                            gpui::px(f32::from(*by)),
                        )),
                        ..Default::default()
                    }
                    .to_platform_input(),
                );
                self.counts.hit("scroll");
            }
            Step::Open { page } => {
                let Some(page) = self.pick(*page) else {
                    return Ok(());
                };
                self.open(&page.id);
                self.counts.hit("open");
            }
            Step::Height { which } => {
                self.win.resize(WIDTH, HEIGHTS[usize::from(*which)]);
                self.counts.hit("height");
            }
        }
        self.check_content(&format!("{step:?}"))?;
        self.check_work(&format!("{step:?}"))
    }

    fn check(&self, case: &Case) -> Result<(), TestCaseError> {
        self.open(WRITTEN);
        while self.pages.borrow().len() > case.pages {
            let leaf = self
                .pages
                .borrow()
                .iter()
                .rev()
                .find(|p| !self.has_children(&p.id))
                .expect("a tree has a leaf")
                .clone();
            self.delete(&leaf);
        }
        while self.pages.borrow().len() < case.pages {
            // Every third page lies in another one.
            let n = self.made.get();
            self.add((n % 3 == 2).then_some(n / 2), (n * 37 % 256) as u8);
        }
        self.check_content("the pages were stored")?;
        self.check_work("the pages were stored")?;
        for step in &case.steps {
            self.step(step)?;
        }
        Ok(())
    }
}

fn run(title: &'static str, fixed: Vec<Case>, drawn: u32) {
    let Booted {
        mut app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    } = boot(title, true);
    let counts = Counts::new(&SITUATIONS);
    let sidebar = Sidebar {
        win: Win {
            app: RefCell::new(&mut app),
            window,
            bounds: &bounds,
            runtime: &runtime,
            env: &env,
        },
        counts: &counts,
        pages: RefCell::default(),
        made: Cell::new(0),
    };
    sidebar.create_page(WRITTEN, "written", None);
    runtime
        .block_on(env.create_block(TYPED, WRITTEN, TYPED))
        .unwrap_or_else(|e| panic!("store {TYPED}: {e:#}"));
    sidebar.win.resize(WIDTH, HEIGHTS[0]);
    run_part(title, fixed, cases(), drawn, &counts, |case| {
        sidebar.check(case)
    });
    Booted {
        app,
        runtime,
        env,
        rebind,
        window,
        bounds,
    }
    .shutdown();
}

/// Each kind of step once, over a tree with folds.
fn every_step() -> Vec<Step> {
    vec![
        Step::Letter,
        Step::Letter,
        Step::Blink,
        Step::Fold { page: 0 },
        Step::Fold { page: 1 },
        Step::Letter,
        Step::Add {
            under: Some(1),
            title: 0,
        },
        Step::Rename { page: 0, title: 9 },
        Step::Move { page: 2, under: 0 },
        Step::Scroll { by: -300 },
        Step::Letter,
        Step::Rename {
            page: 3,
            title: 200,
        },
        Step::FoldByClick { page: 1 },
        Step::FoldByClick { page: 0 },
        Step::Open { page: 2 },
        Step::Delete { page: 2 },
        Step::Height { which: true },
        Step::Scroll { by: -2000 },
        Step::Height { which: false },
        Step::Scroll { by: 2000 },
        Step::Letter,
    ]
}

#[test]
fn a_letter_builds_no_row_and_each_change_is_shown() {
    let fixed = [0, 3, 50]
        .map(|pages| Case {
            pages,
            steps: every_step(),
        })
        .into();
    run("Holon-Sidebar-Draws", fixed, CASES);
}

#[test]
fn a_letter_beside_many_pages_builds_no_row() {
    let fixed = vec![Case {
        pages: 300,
        steps: every_step(),
    }];
    run("Holon-Sidebar-Many", fixed, 0);
}
