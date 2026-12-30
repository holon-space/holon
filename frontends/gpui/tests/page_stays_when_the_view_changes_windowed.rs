//! When the view around a page changes (a sidebar opens or closes, the window
//! gets another size, the keyboard of a phone takes height, a page inside the
//! page or a line is folded, a letter is typed, a row changes in the store),
//! the lines of the page stay on the screen in EVERY picture the window
//! paints, not only in the quiet one at the end. A REAL root window over a
//! REAL booted session.
//!
//! Each painted picture is seen by a wrapper around the settle's pump: after
//! each task of the window it commits the staged frame and keeps a copy of
//! every new one.
//!
//! Run: `cargo nextest run -p holon-gpui --features pbt --test main
//! page_stays_when_the_view_changes_windowed::`

use std::cell::Cell;
use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use gpui::AppContext as _;
use gpui::HeadlessAppContext;
use gpui::InputEvent as _;
use gpui::Pixels;
use gpui::Point;
use holon_api::Clock;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::Value;
use holon_frontend::block_bullet_id_for;
use holon_frontend::expand_toggle_id_for;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::BuilderServices;
use holon_gpui::geometry::BoundsRegistry;
use holon_integration_tests::pbt::composed::case_budget::cases_or;
use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::SutFocusWrite;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

use crate::pbt_harness::real_window::RealWindow;
use crate::pbt_harness::real_window::boot_real_window;
use crate::pbt_harness::settle::HANG_DEADLINE;
use crate::pbt_harness::settle::HangDeadline;
use crate::pbt_harness::settle::Pump;
use crate::pbt_harness::settle::settle_window_until;
use crate::pbt_harness::settle::wait_until;
use crate::pbt_harness::touch::touch_tap;
use crate::pbt_harness::windowed_wide::resize_window;

const PAGE: &str = "view-page";
const NESTED: &str = "view-nested";
const NESTED_LINES: usize = 3;
/// A page the control leaves to; its ids do not start with [`LINE_PREFIX`].
const AWAY: &str = "away-page";
const LINE_PREFIX: &str = "block:view-";
const ROW_PREFIX: &str = "block:view-row-";
const DAY_PREFIX: &str = "block:view-day-";
const JOURNALS: &str = "journals";
const LEFT_SIDEBAR: &str = "block:default-left-sidebar";
/// Every line at this place in a run of seven has one line below it to fold.
const FOLDABLE: usize = 3;
const ROWS_IN_SIGHT: usize = 8;
/// Pictures after which the page must stand still once the window settled.
const MAX_PAINTS: usize = 8;
const KEYBOARD_PX: f32 = 280.0;
/// The page's `if_space` reads the window width: this limit lies between the
/// windows of 700 and 1200 px.
const IF_SPACE_PX: f32 = 950.0;
/// Only the wide branch of the page's own render spaces its lines this far.
const WIDE_GAP_PX: f32 = 12.0;
/// The gap of a list that names none; `gap:` replaces it.
const LIST_GAP_PX: f32 = 4.0;
const SIZES: [(f32, f32); 4] = [
    (360.0, 760.0),
    (500.0, 760.0),
    (800.0, 800.0),
    (1200.0, 800.0),
];
const LETTERS: [&str; 3] = ["q", "x", "z"];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    Phone,
    Desktop,
}

impl Shape {
    fn size(self) -> (f32, f32) {
        match self {
            Shape::Phone => (360.0, 760.0),
            Shape::Desktop => (1200.0, 800.0),
        }
    }
}

#[derive(Debug, Clone)]
struct Page {
    shape: Shape,
    lines: usize,
    /// The page inside the page stands after this many lines.
    nested_at: Option<usize>,
    /// The page's own render switches its list at a width.
    if_space: bool,
    /// The page's own render is one list in the order of this key.
    sortkey: Option<&'static str>,
    /// The page's own render is two lists of its rows with one key.
    two_lists: bool,
    /// The line with the cursor, counted among the full lines in sight.
    cursor: Option<usize>,
    /// Days of the Journal; when there are any, the window shows the Journal
    /// instead of the page.
    journal_days: usize,
}

impl Page {
    fn foldable_rows(&self) -> Vec<usize> {
        (0..self.lines).filter(|i| i % 7 == FOLDABLE).collect()
    }

    /// The line with the cursor stands in both lists, and each has an editor
    /// for it: until #2753 either one can have the focus.
    fn cursor_line_stands_twice(&self) -> bool {
        self.two_lists && self.cursor.is_some()
    }
}

#[derive(Debug, Clone)]
enum Step {
    SidebarOpens,
    SidebarCloses,
    Resize {
        width: f32,
        height: f32,
    },
    /// The height the phone keyboard takes from the bottom.
    Keyboard(f32),
    NestedPageExpanded(bool),
    /// A day of the Journal in sight; the first such step picks it.
    JournalDayExpanded(bool),
    LineFolded {
        row: usize,
        folded: bool,
    },
    Type(&'static str),
    ChangedOutside {
        row: usize,
    },
    /// The control: the main region shows another page and comes back.
    LeaveAndReturn,
    /// A person turns the mouse wheel over the page, this many pixels down.
    Wheel(f32),
}

impl Step {
    /// A person sees the same part of the page after it.
    fn keeps_the_place(&self) -> bool {
        matches!(
            self,
            Step::SidebarOpens
                | Step::SidebarCloses
                | Step::Resize { .. }
                | Step::Keyboard(_)
                | Step::NestedPageExpanded(_)
                | Step::JournalDayExpanded(_)
        )
    }

    /// The step itself takes this line off the screen.
    fn hides(&self, uri: &str, day: Option<&str>) -> bool {
        match self {
            Step::JournalDayExpanded(false) => {
                day.is_some_and(|day| uri == format!("block:{}", entry_id(day)))
            }
            Step::NestedPageExpanded(false) => uri.starts_with(&format!("block:{NESTED}-line-")),
            Step::LineFolded { row, folded: true } => uri == format!("block:{}", kid_id(*row)),
            _ => false,
        }
    }
}

#[derive(Debug, Clone)]
struct Case {
    page: Page,
    /// Brings the window to the state the case starts from; not judged.
    setup: Vec<Step>,
    steps: Vec<Step>,
    /// The first step takes the page's own `if_space` render to its narrow
    /// branch.
    switches_branch: bool,
}

fn step_strategy(page: &Page) -> BoxedStrategy<Step> {
    let resize = || {
        prop::sample::select(SIZES.to_vec())
            .prop_map(|(width, height)| Step::Resize { width, height })
            .boxed()
    };
    let wheel = || {
        prop::sample::select(vec![-1500.0, 900.0, 3000.0])
            .prop_map(Step::Wheel)
            .boxed()
    };
    // Two of each, so that a wheel followed by a new width is drawn at all.
    let mut steps = vec![
        Just(Step::SidebarOpens).boxed(),
        Just(Step::SidebarCloses).boxed(),
        resize(),
        resize(),
        prop::sample::select(vec![0.0, KEYBOARD_PX])
            .prop_map(Step::Keyboard)
            .boxed(),
    ];
    if page.lines > 3 * ROWS_IN_SIGHT {
        steps.extend([wheel(), wheel()]);
    }
    if page.nested_at.is_some() {
        steps.push(any::<bool>().prop_map(Step::NestedPageExpanded).boxed());
    }
    let foldable = page.foldable_rows();
    if !foldable.is_empty() {
        steps.push(
            (prop::sample::select(foldable), any::<bool>())
                .prop_map(|(row, folded)| Step::LineFolded { row, folded })
                .boxed(),
        );
    }
    if page.cursor.is_some() {
        steps.push(
            prop::sample::select(LETTERS.to_vec())
                .prop_map(Step::Type)
                .boxed(),
        );
    }
    if page.lines > 0 {
        steps.push(
            (0..page.lines)
                .prop_map(|row| Step::ChangedOutside { row })
                .boxed(),
        );
    }
    prop::strategy::Union::new(steps).boxed()
}

fn case_strategy() -> impl Strategy<Value = Case> {
    (
        prop_oneof![Just(Shape::Phone), Just(Shape::Desktop)],
        // A page whose only child is a page has no line of its own.
        prop_oneof![
            9 => (0..=300usize, prop::option::weighted(0.3, 0..=300usize)),
            1 => Just((0, Some(0))),
        ],
        prop_oneof![
            11 => Just((false, false)),
            6 => Just((true, false)),
            3 => Just((false, true)),
        ],
        prop::option::weighted(0.6, 0..ROWS_IN_SIGHT),
    )
        .prop_map(
            |(shape, (lines, nested_at), (if_space, two_lists), cursor)| Page {
                shape,
                lines,
                nested_at: nested_at.map(|at| at.min(lines)),
                if_space,
                sortkey: None,
                two_lists,
                cursor: cursor.filter(|_| lines > 0),
                journal_days: 0,
            },
        )
        .prop_flat_map(|page| {
            let start = page.shape.size().0;
            prop::collection::vec(step_strategy(&page), 1..6)
                .prop_filter(
                    "no step from 800 px or wider to 500 px or narrower",
                    move |steps| !narrows_past_the_columns(start, steps),
                )
                .prop_map(move |steps| Case {
                    page: page.clone(),
                    setup: vec![],
                    steps,
                    switches_branch: false,
                })
        })
}

// For some frames after such a step the old columns leave the main panel 0 px.
fn narrows_past_the_columns(start: f32, steps: &[Step]) -> bool {
    let mut width = start;
    steps.iter().any(|step| match step {
        Step::Resize { width: to, .. } => {
            let jump = width >= 800.0 && *to <= 500.0;
            width = *to;
            jump
        }
        _ => false,
    })
}

/// The name of a step's kind, for the counts of the drawn run.
fn kind(step: &Step) -> String {
    let name = format!("{step:?}");
    name.split(|c: char| !c.is_alphanumeric())
        .next()
        .expect("split yields one part")
        .to_string()
}

fn day_id(day: usize) -> String {
    format!("view-day-{day:02}")
}

fn entry_id(day: &str) -> String {
    format!("{day}-entry")
}

/// An ISO date, which the Journal sorts on; 28 days a month keeps it valid.
fn day_content(day: usize) -> String {
    format!("2025-{:02}-{:02}", 1 + day / 28, 1 + day % 28)
}

fn row_id(row: usize) -> String {
    format!("view-row-{row}")
}

fn kid_id(row: usize) -> String {
    format!("view-kid-{row}")
}

fn headline(stars: &str, text: &str, id: &str) -> String {
    format!("{stars} {text}\n:PROPERTIES:\n:ID: {id}\n:END:\n")
}

fn nested_org() -> String {
    let mut org = headline("*", "A page inside the page :Page:", NESTED);
    for k in 0..NESTED_LINES {
        org += &headline("**", &format!("Inside {k}"), &format!("{NESTED}-line-{k}"));
    }
    org
}

fn sorted_render(sortkey: &str) -> String {
    format!("list(#{{sortkey: \"{sortkey}\", item_template: render_entity()}})")
}

fn page_org(page: &Page) -> String {
    let mut org = format!("#+ID: {PAGE}\n");
    let render = match (page.if_space, page.sortkey, page.two_lists) {
        (false, None, false) => None,
        (true, None, false) => Some(format!(
            "if_space({IF_SPACE_PX}, list(#{{item_template: render_entity()}}), \
             list(#{{gap: {WIDE_GAP_PX}, item_template: render_entity()}}))"
        )),
        (false, Some(key), false) => Some(sorted_render(key)),
        (false, None, true) => Some(
            "column(list(#{item_template: render_entity()}), \
             list(#{item_template: render_entity()}), accordion(#{title: \"End\"}, text(\"end\")))"
                .to_string(),
        ),
        _ => panic!("a page has one render of its own"),
    };
    if let Some(render) = render {
        org += &format!(
            "#+BEGIN_SRC holon_prql :id {PAGE}::src::0\nfrom children\n#+END_SRC\n\
             #+BEGIN_SRC render :id {PAGE}::render::0\n{render}\n#+END_SRC\n"
        );
    }
    for row in 0..=page.lines {
        if page.nested_at == Some(row) {
            org += &nested_org();
        }
        if row == page.lines {
            break;
        }
        org += &headline("*", &format!("Line {row}"), &row_id(row));
        if row % 7 == FOLDABLE {
            org += &headline("**", &format!("Below line {row}"), &kid_id(row));
        }
    }
    org
}

#[derive(Debug, Clone, PartialEq)]
struct Line {
    /// The whole line is inside its area, not only some pixels of it.
    full: bool,
    rect: [f32; 4],
    text: Option<String>,
}

/// The lines of the page one picture shows, by their block.
#[derive(Debug, Clone, Default, PartialEq)]
struct Picture {
    lines: BTreeMap<String, Line>,
}

/// The smallest rect (x, y, width, height) around both.
fn around([ax, ay, aw, ah]: [f32; 4], [bx, by, bw, bh]: [f32; 4]) -> [f32; 4] {
    let (x, y) = (ax.min(bx), ay.min(by));
    [x, y, (ax + aw).max(bx + bw) - x, (ay + ah).max(by + bh) - y]
}

impl Picture {
    fn of(bounds: &BoundsRegistry) -> Picture {
        let mut lines: BTreeMap<String, Line> = BTreeMap::new();
        let nested = EntityUri::block(NESTED).to_string();
        // The row of the page inside the page, by the bullet at its left end
        // and the fold arrow at its right end. Its text has one id with the
        // title in the sidebar, which must not stand in for the page.
        let title_marks = [block_bullet_id_for(&nested), expand_toggle_id_for(&nested)];
        for (id, info) in bounds.all_elements() {
            let is_title = title_marks.contains(&id);
            let uri = match info.entity_id.as_deref() {
                _ if is_title => nested.as_str(),
                Some(uri)
                    if uri.starts_with(LINE_PREFIX)
                        && matches!(
                            info.widget_type.as_ref(),
                            "editable_text" | "rendered_text"
                        ) =>
                {
                    uri
                }
                _ => continue,
            };
            if !info.has_visible_area() {
                continue;
            }
            let line = Line {
                full: info.shows_full_line(),
                rect: [info.x, info.y, info.width, info.height],
                text: info
                    .displayed_text
                    .as_deref()
                    .filter(|_| !is_title)
                    .map(str::to_string),
            };
            lines
                .entry(uri.to_string())
                .and_modify(|seen| {
                    seen.full |= line.full;
                    seen.text = seen.text.clone().max(line.text.clone());
                    if is_title {
                        seen.rect = around(seen.rect, line.rect);
                    }
                })
                .or_insert(line);
        }
        Picture { lines }
    }

    fn full(&self) -> BTreeSet<&str> {
        self.lines
            .iter()
            .filter(|(_, l)| l.full)
            .map(|(u, _)| u.as_str())
            .collect()
    }

    /// The topmost full line that `skip` lets through.
    fn first_full(&self, skip: impl Fn(&str) -> bool) -> Option<&str> {
        self.lines
            .iter()
            .filter(|(u, l)| l.full && !skip(u))
            .min_by(|(_, a), (_, b)| a.rect[1].total_cmp(&b.rect[1]))
            .map(|(u, _)| u.as_str())
    }
}

/// Where a look stands. After one task or one update of the window, a frame
/// drawn and replaced inside it never reached a screen; at any other look a
/// replaced frame stood on the screen unseen.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Phase {
    Task,
    Update,
    Forced,
    PumpStart,
    SettleEnd,
}

impl Phase {
    fn ends_a_unit(self) -> bool {
        matches!(self, Phase::Task | Phase::Update | Phase::Forced)
    }
}

/// Looks that found new frames, the frames they found, the most at one look.
#[derive(Clone, Copy, Debug, Default)]
struct PhaseCount {
    looks: u64,
    commits: u64,
    most: u64,
}

#[derive(Clone, Debug, Default)]
struct Tally {
    by_phase: BTreeMap<Phase, PhaseCount>,
}

impl Tally {
    fn replaced(&self, unit: bool) -> u64 {
        self.by_phase
            .iter()
            .filter(|(p, _)| p.ends_a_unit() == unit)
            .map(|(_, c)| c.commits - c.looks)
            .sum()
    }

    fn stood_unseen(&self) -> u64 {
        self.replaced(false)
    }

    fn drawn(&self) -> u64 {
        self.by_phase.values().map(|c| c.commits).sum()
    }
}

impl std::fmt::Display for Tally {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let seen: u64 = self.by_phase.values().map(|c| c.looks).sum();
        let (phase, most) = self
            .by_phase
            .iter()
            .max_by_key(|(_, c)| c.most)
            .map_or((None, 0), |(p, c)| (Some(*p), c.most));
        write!(
            f,
            "{seen} pictures seen; {} frames drawn and replaced inside one task or update, \
             the most at one look {most} ({phase:?}); {} frames stood at the end of a task \
             unseen; by phase {:?}",
            self.replaced(true),
            self.stood_unseen(),
            self.by_phase
        )
    }
}

/// Every picture the window committed since the last [`Film::take`].
#[derive(Default)]
struct Film {
    pictures: RefCell<Vec<Picture>>,
    generation: Cell<u64>,
    tally: RefCell<Tally>,
}

impl Film {
    fn look(&self, bounds: &BoundsRegistry, phase: Phase) {
        bounds.flush();
        let generation = bounds.committed_generation();
        let commits = generation - self.generation.replace(generation);
        if commits > 0 {
            let mut tally = self.tally.borrow_mut();
            let count = tally.by_phase.entry(phase).or_default();
            count.looks += 1;
            count.commits += commits;
            count.most = count.most.max(commits);
            self.pictures.borrow_mut().push(Picture::of(bounds));
        }
    }

    fn take(&self) -> (Vec<Picture>, Tally) {
        (
            std::mem::take(&mut *self.pictures.borrow_mut()),
            std::mem::take(&mut *self.tally.borrow_mut()),
        )
    }
}

/// The window's pump, with a look at the frame after each of its tasks and
/// updates.
struct Watched<'a> {
    app: &'a HeadlessAppContext,
    bounds: &'a BoundsRegistry,
    film: &'a Film,
}

impl Pump for Watched<'_> {
    fn clock(&self) -> &dyn Clock {
        Pump::clock(self.app)
    }

    fn run_until_parked(&self, go_on: &mut dyn FnMut() -> bool) -> bool {
        self.film.look(self.bounds, Phase::PumpStart);
        Pump::run_until_parked(self.app, &mut || {
            self.film.look(self.bounds, Phase::Task);
            go_on()
        })
    }

    fn pending_views(&self) -> Vec<gpui::EntityId> {
        Pump::pending_views(self.app)
    }

    /// The harness's forced frame, with a look between the forcing update and
    /// the pump.
    fn force_frame(&self, go_on: &mut dyn FnMut() -> bool) -> bool {
        {
            let mut guard = self.app.app.borrow_mut();
            let app: &mut gpui::App = &mut guard;
            for handle in app.windows() {
                app.update_window(handle, |_, window, _| window.refresh())
                    .unwrap_or_else(|e| panic!("window {handle:?} closed during a settle: {e:#}"));
            }
        }
        self.film.look(self.bounds, Phase::Forced);
        Pump::run_until_parked(self, go_on)
    }

    fn park(&self, deadline: HangDeadline) {
        Pump::park(self.app, deadline)
    }
}

struct Run {
    window: RealWindow,
    film: Film,
    has_lines: bool,
    journal_day: Option<String>,
    cursor_line_stands_twice: bool,
}

impl Run {
    fn boot(page: &Page) -> Run {
        let files = vec![
            ("view-page.org".to_string(), page_org(page)),
            ("away-page.org".to_string(), format!("#+ID: {AWAY}\n")),
        ];
        let journal = page.journal_days > 0;
        let has_lines = journal || page.lines > 0 || page.nested_at.is_some();
        let window = boot_real_window(
            page.shape.size(),
            &files,
            if journal { JOURNALS } else { PAGE },
            "Holon-PageStaysWhenTheViewChanges-Windowed",
            &|bounds| journal || !has_lines || !Picture::of(bounds).lines.is_empty(),
        );
        let film = Film::default();
        film.generation.set(window.bounds.committed_generation());
        let run = Run {
            window,
            film,
            has_lines,
            journal_day: None,
            cursor_line_stands_twice: page.cursor_line_stands_twice(),
        };
        for day in 0..page.journal_days {
            run.create(&day_id(day), JOURNALS, &day_content(day), true)
                .and_then(|()| {
                    run.create(
                        &entry_id(&day_id(day)),
                        &day_id(day),
                        &format!("Entry of day {day}"),
                        false,
                    )
                })
                .unwrap_or_else(|e| panic!("the Journal gets its days: {e}"));
        }
        run
    }

    fn create(&self, id: &str, parent: &str, content: &str, page: bool) -> Result<(), String> {
        let mut params = HashMap::from([
            (
                "id".to_string(),
                Value::String(EntityUri::block(id).to_string()),
            ),
            (
                "parent_id".to_string(),
                Value::String(EntityUri::block(parent).to_string()),
            ),
            ("content".to_string(), Value::String(content.to_string())),
            (
                "content_type".to_string(),
                holon_api::ContentType::Text.into(),
            ),
        ]);
        if page {
            params.insert(
                "tags".to_string(),
                Value::Array(vec![Value::String("Page".to_string())]),
            );
        }
        self.window
            .runtime
            .block_on(self.window.session.execute_operation(
                &EntityName::new("block"),
                "create",
                params,
            ))
            .map(|_| ())
            .map_err(|e| format!("create {id} under {parent}: {e:#}"))
    }

    /// The day of the Journal whose entry is in the middle of the screen; the
    /// header of a day is no text row.
    fn day_in_sight(&self) -> Result<String, String> {
        let picture = Picture::of(&self.window.bounds);
        let mut entries: Vec<_> = picture
            .lines
            .iter()
            .filter(|(u, l)| l.full && u.starts_with(DAY_PREFIX) && u.ends_with("-entry"))
            .collect();
        entries.sort_by(|(_, a), (_, b)| a.rect[1].total_cmp(&b.rect[1]));
        entries
            .get(entries.len() / 2)
            .map(|(u, _)| {
                u.trim_start_matches("block:")
                    .trim_end_matches("-entry")
                    .to_string()
            })
            .ok_or_else(|| {
                format!(
                    "no day of the Journal in sight: {:?}",
                    picture.lines.keys().collect::<Vec<_>>()
                )
            })
    }

    /// Settles the window; a page with lines also waits until it shows them,
    /// since its rows reach the window over a hop the watermark does not count.
    fn settle(&self) -> Result<(), String> {
        self.settle_expecting(self.has_lines)
    }

    fn settle_expecting(&self, has_lines: bool) -> Result<(), String> {
        self.settle_until(&|picture| !has_lines || !picture.lines.is_empty())
    }

    /// Settles until the picture passes `shows`: a new render of the page
    /// reaches the window over a hop the watermark does not count.
    fn settle_until(&self, shows: &dyn Fn(&Picture) -> bool) -> Result<(), String> {
        let watched = Watched {
            app: &self.window.app,
            bounds: &self.window.bounds,
            film: &self.film,
        };
        settle_window_until(
            &watched,
            &self.window.bounds,
            self.window.engine.ui_watermark(),
            &|bounds| shows(&Picture::of(bounds)),
            HANG_DEADLINE,
        )
        .map_err(|e| format!("window settle: {e}"))?;
        self.film.look(&self.window.bounds, Phase::SettleEnd);
        Ok(())
    }

    /// Settles, then draws again until two pictures in a row are the same: a
    /// page can still owe a paint when the settle ends.
    fn come_to_rest(&mut self) -> Result<Picture, String> {
        self.settle()?;
        let mut last = Picture::of(&self.window.bounds);
        let mut binds = 0;
        for _ in 0..MAX_PAINTS {
            binds = holon_gpui::views::ReactiveShell::binds();
            let window = self.window.rebind.window();
            self.window.app.update(|cx| {
                window
                    .update(cx, |_, win, _| win.refresh())
                    .unwrap_or_else(|e| panic!("the window is gone: {e}"))
            });
            self.film.look(&self.window.bounds, Phase::Update);
            self.settle()?;
            let now = Picture::of(&self.window.bounds);
            binds = holon_gpui::views::ReactiveShell::binds() - binds;
            if now == last && binds == 0 {
                return Ok(now);
            }
            last = now;
        }
        Err(format!(
            "the page does not come to rest after {MAX_PAINTS} pictures; the last paint bound \
             shells {binds} times: {:?}",
            last.lines.keys().collect::<Vec<_>>()
        ))
    }

    fn services(&self) -> Arc<dyn BuilderServices> {
        self.window.engine.clone()
    }

    fn overlay_open(&self) -> bool {
        self.window
            .bounds
            .element_info(holon_frontend::geometry::OVERLAY_SCRIM_ID)
            .is_some()
    }

    fn cursor(&self) -> Option<String> {
        self.window
            .engine
            .focused_block()
            .map(|b| b.as_str().to_string())
    }

    fn contents(&self) -> Result<BTreeMap<String, String>, String> {
        let snapshot = self
            .window
            .runtime
            .block_on(self.window.session.block_query().snapshot())
            .map_err(|e| format!("block snapshot: {e:#}"))?;
        Ok(snapshot
            .iter_blocks()
            .filter(|b| b.id.as_str().starts_with(LINE_PREFIX))
            .map(|b| (b.id.as_str().to_string(), b.content.to_string()))
            .collect())
    }

    /// The contents after `step`. A typed letter reaches the store only after
    /// the window is at rest; one that never comes is for the caller to judge.
    fn contents_after(
        &self,
        step: &Step,
        cursor: Option<&str>,
        before: &BTreeMap<String, String>,
    ) -> Result<BTreeMap<String, String>, String> {
        let mut now = self.contents()?;
        if let (Step::Type(letter), Some(uri)) = (step, cursor) {
            let count = |lines: &BTreeMap<String, String>| lines[uri].matches(letter).count();
            wait_until(
                &self.window.app,
                self.window.engine.ui_watermark(),
                &mut || self.settle().unwrap(),
                &mut || {
                    now = self.contents().unwrap();
                    count(&now) > count(before)
                },
                HANG_DEADLINE.at_most(Duration::from_secs(10)),
            );
        }
        Ok(now)
    }

    fn set_field(&self, id: &str, field: &str, value: Value) -> Result<(), String> {
        let params = HashMap::from([
            (
                "id".to_string(),
                Value::String(EntityUri::block(id).to_string()),
            ),
            ("field".to_string(), Value::String(field.to_string())),
            ("value".to_string(), value),
        ]);
        self.window
            .runtime
            .block_on(self.window.session.execute_operation(
                &EntityName::new("block"),
                "set_field",
                params,
            ))
            .map(|_| ())
            .map_err(|e| format!("set_field {field} of {id}: {e:#}"))
    }

    fn navigate(&self, page: &str) -> Result<(), String> {
        let frontend = self
            .window
            .bundle
            .frontend
            .clone()
            .expect("booted frontend component");
        self.window.runtime.block_on(async {
            frontend
                .apply_navigate_focus(CapRegion::Main, &EntityUri::block(page))
                .await;
        });
        self.settle_expecting(self.has_lines && page == PAGE)
    }

    fn type_letter(&mut self, letter: &str) {
        let window = self.window.rebind.window();
        let keystroke = gpui::Keystroke {
            modifiers: Default::default(),
            key: letter.to_string(),
            key_char: Some(letter.to_string()),
        };
        self.window.app.update(|cx| {
            window
                .update(cx, |_, win, cx| win.dispatch_keystroke(keystroke, cx))
                .unwrap_or_else(|e| panic!("the window is gone: {e}"))
        });
    }

    /// False only for a wheel at an end of the page: the page does not move.
    fn perform(&mut self, step: &Step) -> Result<bool, String> {
        let mut moved = true;
        match step {
            Step::SidebarOpens => self.services().set_widget_open(LEFT_SIDEBAR, true),
            Step::SidebarCloses => self.services().set_widget_open(LEFT_SIDEBAR, false),
            Step::Resize { width, height } => {
                let window = self.window.rebind.window();
                resize_window(&mut self.window.app, window, *width, *height);
            }
            Step::Keyboard(px) => {
                let rebind = &self.window.rebind;
                self.window.app.update(|cx| {
                    rebind.set_safe_area_bottom(*px, cx);
                    rebind.set_keyboard_height(*px, cx);
                });
            }
            Step::NestedPageExpanded(expanded) => self
                .services()
                .set_block_expanded_view(&EntityUri::block(NESTED).to_string(), *expanded),
            Step::JournalDayExpanded(expanded) => {
                if self.journal_day.is_none() {
                    self.journal_day = Some(self.day_in_sight()?);
                }
                let day = self.journal_day.as_deref().expect("picked above");
                self.services()
                    .set_block_expanded_view(&EntityUri::block(day).to_string(), *expanded)
            }
            Step::LineFolded { row, folded } => {
                self.set_field(&row_id(*row), "collapsed", Value::Boolean(*folded))?
            }
            Step::Type(letter) => self.type_letter(letter),
            Step::ChangedOutside { row } => {
                let uri = format!("block:{}", row_id(*row));
                let text = |picture: &Picture| {
                    let line = picture.lines.get(&uri)?;
                    line.text.clone()
                };
                let shown = text(&Picture::of(&self.window.bounds)).is_some();
                self.set_field(&row_id(*row), "content", Value::String(changed_text(*row)))?;
                // The watermark does not count the way of the change to the
                // list.
                if shown && self.cursor().as_deref() != Some(uri.as_str()) {
                    self.settle_until(&|picture| {
                        text(picture).is_none_or(|now| now.contains(&changed_text(*row)))
                    })?;
                }
            }
            Step::LeaveAndReturn => {
                self.navigate(AWAY)?;
                self.navigate(PAGE)?;
            }
            Step::Wheel(dy) => moved = self.wheel(*dy)?,
        }
        self.film.look(&self.window.bounds, Phase::Update);
        Ok(moved)
    }

    /// Whether the first line on the screen changed.
    fn wheel(&mut self, dy: f32) -> Result<bool, String> {
        let picture = Picture::of(&self.window.bounds);
        let [x, y, width, height] = picture
            .lines
            .iter()
            .find(|(u, l)| l.full && u.starts_with(ROW_PREFIX))
            .map(|(_, l)| l.rect)
            .ok_or("no line of the page to turn the wheel over")?;
        let at: Point<Pixels> = gpui::point(gpui::px(x + width / 2.0), gpui::px(y + height / 2.0));
        let window = self.window.rebind.window();
        let pointer = gpui::MouseMoveEvent {
            position: at,
            pressed_button: None,
            modifiers: Default::default(),
        };
        let wheel = gpui::ScrollWheelEvent {
            position: at,
            delta: gpui::ScrollDelta::Pixels(gpui::point(gpui::px(0.0), gpui::px(-dy))),
            modifiers: Default::default(),
            touch_phase: gpui::TouchPhase::Moved,
        };
        for event in [pointer.to_platform_input(), wheel.to_platform_input()] {
            self.window.app.update(|cx| {
                window
                    .update(cx, |_, win, cx| {
                        win.dispatch_event(event, cx);
                    })
                    .unwrap_or_else(|e| panic!("the window is gone: {e}"))
            });
            self.film.look(&self.window.bounds, Phase::Update);
        }
        let after = self.come_to_rest()?;
        Ok(after.first_full(|_| false) != picture.first_full(|_| false))
    }

    fn put_cursor(&mut self, place: usize) -> Result<String, String> {
        let picture = self.come_to_rest()?;
        let mut lines: Vec<_> = picture
            .lines
            .iter()
            .filter(|(u, l)| {
                l.full
                    && (u.starts_with(ROW_PREFIX)
                        || u.starts_with(DAY_PREFIX) && u.ends_with("-entry"))
            })
            .collect();
        lines.sort_by(|(_, a), (_, b)| a.rect[1].total_cmp(&b.rect[1]));
        let Some((uri, line)) = lines.get(place % lines.len().max(1)) else {
            return Err(format!(
                "no full line in sight to put the cursor in: {:?}",
                picture.lines.keys().collect::<Vec<_>>()
            ));
        };
        let uri = (*uri).clone();
        let [x, y, _, height] = line.rect;
        let at: Point<Pixels> = gpui::point(gpui::px(x + 6.0), gpui::px(y + height / 2.0));
        touch_tap(&mut self.window.app, self.window.rebind.window(), at);
        self.come_to_rest()?;
        match self.cursor() {
            Some(cursor) if cursor == uri => Ok(uri),
            cursor => Err(format!("a tap on line {uri} left the cursor in {cursor:?}")),
        }
    }
}

fn changed_text(row: usize) -> String {
    format!("Line {row} changed elsewhere")
}

fn short(lines: &BTreeSet<&str>) -> String {
    let names: Vec<_> = lines
        .iter()
        .map(|u| u.trim_start_matches(LINE_PREFIX))
        .collect();
    match names.len() {
        0..=12 => names.join(", "),
        n => format!("{} ... ({n} in all)", names[..12].join(", ")),
    }
}

/// What a person sees during and after one step: every fault, one per line.
/// A line that `hidden` names is one the step itself takes off the screen.
fn judge(
    n: usize,
    step: &Step,
    hidden: &dyn Fn(&str) -> bool,
    before: &Picture,
    film: &[Picture],
    after: &Picture,
) -> Result<(), String> {
    let mut faults = Vec::new();
    let kept: BTreeSet<&str> = before.full().intersection(&after.full()).copied().collect();
    let first = before.first_full(hidden).filter(|_| step.keeps_the_place());
    let first_stays = first.filter(|f| after.lines.contains_key(*f));
    let needed: BTreeSet<&str> = kept.iter().copied().chain(first_stays).collect();
    let of = |k: usize| format!("picture {} of {}", k + 1, film.len());
    // A line other than the first may leave sight while other lines of the
    // page cover the place it had: rows that wrap at a new width push it down.
    let covered = |picture: &Picture, uri: &str| {
        let [_, y, _, h] = before.lines[uri].rect;
        picture
            .lines
            .values()
            .any(|l| l.rect[1] < y + h && l.rect[1] + l.rect[3] > y)
    };
    if let Some((k, missing)) = film.iter().enumerate().find_map(|(k, picture)| {
        let missing: BTreeSet<&str> = needed
            .iter()
            .filter(|u| {
                !picture.lines.contains_key(**u)
                    && (first_stays == Some(**u) || !covered(picture, u))
            })
            .copied()
            .collect();
        (!missing.is_empty()).then_some((k, missing))
    }) {
        faults.push(format!(
            "{} lacks {} of the {} lines shown before and after the step: {}; it shows {} \
             lines of the page",
            of(k),
            missing.len(),
            needed.len(),
            short(&missing),
            film[k].lines.len()
        ));
    }
    if !before.lines.is_empty() && !after.lines.is_empty() {
        if let Some(k) = film.iter().position(|p| p.lines.is_empty()) {
            faults.push(format!(
                "{} shows no line of the page; before the step {} lines, after it {}",
                of(k),
                before.lines.len(),
                after.lines.len()
            ));
        }
    }
    if let Some((k, uri, shown)) = film.iter().enumerate().find_map(|(k, picture)| {
        kept.iter().find_map(|uri| {
            let shown = &picture.lines.get(*uri)?.text;
            (shown != &before.lines[*uri].text && shown != &after.lines[*uri].text)
                .then_some((k, *uri, shown))
        })
    }) {
        faults.push(format!(
            "{} shows line {uri} as {shown:?}, before {:?}, after {:?}",
            of(k),
            before.lines[uri].text,
            after.lines[uri].text
        ));
    }
    if let (Some(first), None) = (first, first_stays) {
        faults.push(format!(
            "the place is lost: the first line on the screen, {first}, is off the screen after \
             the step; the picture after shows {} lines, the topmost whole one {:?}",
            after.lines.len(),
            after.first_full(|_| false),
        ));
    }
    if !before.full().is_empty() && after.lines.is_empty() {
        faults.push("the page shows no line after the step".to_string());
    }
    match faults.is_empty() {
        true => Ok(()),
        false => Err(format!("step {n} {step:?}:\n  {}", faults.join("\n  "))),
    }
}

/// What the step does to the store and the cursor.
fn judge_store(
    n: usize,
    step: &Step,
    cursor: Option<&str>,
    (before, after): (&BTreeMap<String, String>, &BTreeMap<String, String>),
    (was, is): (Option<String>, Option<String>),
    picture: &Picture,
) -> Result<(), String> {
    let at = |what: String| format!("step {n} {step:?}: {what}");
    if was != is {
        return Err(at(format!("the cursor moved: {was:?} -> {is:?}")));
    }
    let mut expected = before.clone();
    match step {
        Step::Type(letter) => {
            let uri = cursor.expect("a letter is typed only with a cursor");
            let count = |text: &str| text.matches(letter).count();
            let now = &after[uri];
            if count(now) != count(&before[uri]) + 1 {
                return Err(at(format!(
                    "the typed letter is not in the line with the cursor: {:?} -> {now:?}",
                    before[uri]
                )));
            }
            let shown = picture.lines.get(uri).and_then(|l| l.text.as_deref());
            if let Some(shown) = shown.filter(|shown| count(shown) != count(now)) {
                return Err(at(format!(
                    "the line with the cursor shows {shown:?}, the store holds {now:?}"
                )));
            }
            expected.insert(uri.to_string(), now.clone());
        }
        Step::ChangedOutside { row } => {
            expected.insert(format!("block:{}", row_id(*row)), changed_text(*row));
        }
        _ => {}
    }
    if &expected != after {
        let changed: Vec<_> = after
            .iter()
            .filter(|(id, text)| expected.get(id.as_str()) != Some(*text))
            .collect();
        return Err(at(format!(
            "the store changed beyond the step: {changed:?}"
        )));
    }
    Ok(())
}

/// The smallest space between two full lines of the page's own list that
/// follow each other; a line inside a row is no item of that list.
fn least_gap(picture: &Picture) -> Option<f32> {
    let mut rects: Vec<[f32; 4]> = picture
        .lines
        .iter()
        .filter(|(uri, l)| l.full && uri.starts_with(ROW_PREFIX))
        .map(|(_, l)| l.rect)
        .collect();
    rects.sort_by(|a, b| a[1].total_cmp(&b[1]));
    rects
        .windows(2)
        .map(|w| w[1][1] - (w[0][1] + w[0][3]))
        .min_by(f32::total_cmp)
}

/// The page's own render painted its wide branch before the step and its
/// narrow one after it.
fn judge_branch(n: usize, step: &Step, before: &Picture, after: &Picture) -> Result<(), String> {
    let widths = |p: &Picture| p.lines.values().map(|l| l.rect[2]).fold(0.0, f32::max);
    match (least_gap(before), least_gap(after)) {
        (Some(wide), Some(narrow)) if wide - narrow >= WIDE_GAP_PX - LIST_GAP_PX - 2.0 => Ok(()),
        (wide, narrow) => Err(format!(
            "step {n} {step:?}: the page's own if_space render did not go from its wide \
             to its narrow branch: least gap {wide:?} before, {narrow:?} after; widest line \
             {} before, {} after",
            widths(before),
            widths(after)
        )),
    }
}

fn run_step(
    run: &mut Run,
    n: usize,
    step: &Step,
    cursor: Option<&str>,
    switches_branch: bool,
) -> Result<Option<usize>, String> {
    if matches!(step, Step::Type(_) | Step::Wheel(_)) && run.overlay_open()
        || matches!(step, Step::Type(_)) && cursor.is_none()
    {
        eprintln!("[step] {n} {step:?}: not judged, the overlay is open or there is no cursor");
        return Ok(None);
    }
    if matches!(step, Step::Type(_)) && run.cursor_line_stands_twice {
        eprintln!("[step] {n} {step:?}: not judged until #2753, the line stands in two lists");
        return Ok(None);
    }
    let before = run.come_to_rest()?;
    // Only a painted editor gets a letter.
    if matches!(step, Step::Type(_)) && cursor.is_some_and(|uri| !before.lines.contains_key(uri)) {
        eprintln!(
            "[step] {n} {step:?}: not judged until #2673, the line with the cursor is off the screen"
        );
        return Ok(None);
    }
    let contents = run.contents()?;
    let was = run.cursor();
    run.film.take();
    if !run.perform(step)? {
        eprintln!("[step] {n} {step:?}: the page stood at its end; judged that it stays");
    }
    let after = run.come_to_rest()?;
    let (film, tally) = run.film.take();
    eprintln!("[film] step {n} {step:?}: {tally}");
    if tally.stood_unseen() > 0 {
        return Err(format!(
            "step {n} {step:?}: the check missed pictures that stood on the screen: {tally}"
        ));
    }
    let day = run.journal_day.clone();
    let hidden = |uri: &str| step.hides(uri, day.as_deref());
    if switches_branch {
        judge_branch(n, step, &before, &after)?;
    }
    judge(n, step, &hidden, &before, &film, &after).map_err(|e| format!("{e}\n  [{tally}]"))?;
    judge_store(
        n,
        step,
        cursor,
        (&contents, &run.contents_after(step, cursor, &contents)?),
        (was, run.cursor()),
        &after,
    )?;
    Ok(Some(film.len()))
}

/// The pictures each step painted; `None` for a step that was not judged.
fn run_case(case: &Case) -> Result<Vec<Option<usize>>, String> {
    let mut run = Run::boot(&case.page);
    let verdict = (|| -> Result<Vec<Option<usize>>, String> {
        for step in &case.setup {
            if !run.perform(step)? {
                return Err(format!("the setup step {step:?} did not move the page"));
            }
            run.come_to_rest()?;
        }
        let cursor = case
            .page
            .cursor
            .map(|place| run.put_cursor(place))
            .transpose()?;
        case.steps
            .iter()
            .enumerate()
            .map(|(n, step)| {
                let switches = case.switches_branch && n == 0;
                run_step(&mut run, n, step, cursor.as_deref(), switches)
            })
            .collect()
    })();
    run.window.shutdown();
    verdict
}

fn page(shape: Shape, lines: usize) -> Page {
    Page {
        shape,
        lines,
        nested_at: None,
        if_space: false,
        sortkey: None,
        two_lists: false,
        cursor: None,
        journal_days: 0,
    }
}

fn fixed_cases() -> Vec<(&'static str, Case)> {
    let case = |page: Page, setup: Vec<Step>, steps: Vec<Step>| Case {
        page,
        setup,
        steps,
        switches_branch: false,
    };
    vec![
        (
            "a long page scrolled to its middle, then the window narrower",
            case(
                Page {
                    cursor: Some(4),
                    ..page(Shape::Desktop, 260)
                },
                vec![Step::Wheel(4000.0)],
                vec![Step::Resize {
                    width: 800.0,
                    height: 800.0,
                }],
            ),
        ),
        (
            "a long page and one closing of the sidebar",
            case(
                page(Shape::Phone, 250),
                vec![Step::SidebarOpens],
                vec![Step::SidebarCloses],
            ),
        ),
        (
            "the sidebar opens over a line with the cursor",
            case(
                Page {
                    cursor: Some(2),
                    ..page(Shape::Desktop, 40)
                },
                vec![Step::SidebarCloses],
                vec![Step::SidebarOpens, Step::Type("q")],
            ),
        ),
        (
            "a page with if_space across its limit",
            Case {
                switches_branch: true,
                ..case(
                    Page {
                        if_space: true,
                        ..page(Shape::Desktop, 60)
                    },
                    vec![],
                    vec![
                        Step::Resize {
                            width: 700.0,
                            height: 800.0,
                        },
                        Step::Resize {
                            width: 1200.0,
                            height: 800.0,
                        },
                    ],
                )
            },
        ),
        (
            "a scrolled page with if_space across its limit",
            Case {
                switches_branch: true,
                ..case(
                    Page {
                        if_space: true,
                        ..page(Shape::Desktop, 260)
                    },
                    vec![Step::Wheel(4000.0)],
                    vec![
                        Step::Resize {
                            width: 700.0,
                            height: 800.0,
                        },
                        Step::Resize {
                            width: 1200.0,
                            height: 800.0,
                        },
                    ],
                )
            },
        ),
        (
            "a scrolled page with if_space and the cursor across its limit",
            Case {
                switches_branch: true,
                ..case(
                    Page {
                        if_space: true,
                        cursor: Some(3),
                        ..page(Shape::Desktop, 260)
                    },
                    vec![Step::Wheel(4000.0)],
                    vec![
                        Step::Resize {
                            width: 700.0,
                            height: 800.0,
                        },
                        Step::Type("q"),
                    ],
                )
            },
        ),
        (
            "a page inside the page folded and unfolded below a long page",
            case(
                Page {
                    nested_at: Some(80),
                    ..page(Shape::Desktop, 80)
                },
                vec![],
                vec![
                    Step::NestedPageExpanded(true),
                    Step::NestedPageExpanded(false),
                ],
            ),
        ),
        (
            "two lists of the page with one key",
            case(
                Page {
                    two_lists: true,
                    ..page(Shape::Desktop, 40)
                },
                vec![],
                vec![
                    Step::SidebarOpens,
                    Step::Resize {
                        width: 700.0,
                        height: 800.0,
                    },
                ],
            ),
        ),
        (
            "the sidebar opens over a day of a long Journal with the cursor",
            case(
                Page {
                    journal_days: 40,
                    cursor: Some(1),
                    ..page(Shape::Desktop, 0)
                },
                vec![Step::SidebarCloses],
                vec![Step::SidebarOpens],
            ),
        ),
        (
            "a day of a long Journal folded and unfolded",
            case(
                Page {
                    journal_days: 40,
                    ..page(Shape::Desktop, 0)
                },
                vec![],
                vec![
                    Step::JournalDayExpanded(false),
                    Step::JournalDayExpanded(true),
                ],
            ),
        ),
    ]
}

fn fixed(name: &str) {
    let (_, case) = fixed_cases()
        .into_iter()
        .find(|(n, _)| *n == name)
        .unwrap_or_else(|| panic!("no fixed case {name}"));
    run_case(&case).unwrap_or_else(|e| panic!("{name}: {e}"));
}

#[test]
fn a_scrolled_page_stays_when_the_window_narrows() {
    fixed("a long page scrolled to its middle, then the window narrower");
}

#[test]
fn a_long_page_stays_when_the_sidebar_closes() {
    fixed("a long page and one closing of the sidebar");
}

#[test]
fn the_cursor_stays_when_the_sidebar_opens() {
    fixed("the sidebar opens over a line with the cursor");
}

#[test]
fn a_page_with_if_space_stays_across_its_limit() {
    fixed("a page with if_space across its limit");
}

#[test]
fn a_scrolled_page_with_if_space_keeps_its_place_across_its_limit() {
    fixed("a scrolled page with if_space across its limit");
}

#[test]
fn a_scrolled_page_with_if_space_keeps_the_cursor_across_its_limit() {
    fixed("a scrolled page with if_space and the cursor across its limit");
}

#[test]
fn two_lists_with_one_key_keep_their_shells() {
    fixed("two lists of the page with one key");
}

#[test]
fn a_long_journal_stays_when_a_day_folds() {
    fixed("a day of a long Journal folded and unfolded");
}

#[test]
fn a_journal_day_stays_when_the_sidebar_opens() {
    fixed("the sidebar opens over a day of a long Journal with the cursor");
}

#[test]
fn the_page_above_stays_when_a_page_inside_it_folds() {
    fixed("a page inside the page folded and unfolded below a long page");
}

/// The page's render changes only the order of its list; the rows, the
/// layout and the template stay. The window shows the new order.
#[test]
fn a_new_order_of_the_page_shows_at_once() {
    const LINES: usize = 6;
    let mut run = Run::boot(&Page {
        sortkey: Some("content"),
        ..page(Shape::Desktop, LINES)
    });
    let order = |picture: &Picture| -> Vec<String> {
        let mut rows: Vec<_> = picture
            .lines
            .iter()
            .filter(|(u, l)| l.full && u.starts_with(ROW_PREFIX))
            .collect();
        rows.sort_by(|(_, a), (_, b)| a.rect[1].total_cmp(&b.rect[1]));
        rows.into_iter()
            .map(|(u, _)| u.trim_start_matches(ROW_PREFIX).to_string())
            .collect()
    };
    let names = |rows: Vec<usize>| -> Vec<String> { rows.iter().map(usize::to_string).collect() };
    let verdict = (|| {
        let before = order(&run.come_to_rest()?);
        run.set_field(
            &format!("{PAGE}::render::0"),
            "content",
            Value::String(sorted_render("-content")),
        )?;
        run.settle_until(&|picture| order(picture) != before)?;
        let after = order(&run.come_to_rest()?);
        Ok::<_, String>((before, after))
    })();
    run.window.shutdown();
    let (before, after) = verdict.unwrap_or_else(|e| panic!("{e}"));
    assert_eq!(before, names((0..LINES).collect()), "the first order shows");
    assert_eq!(
        after,
        names((0..LINES).rev().collect()),
        "the new order shows; before it the page showed {before:?}"
    );
}

/// The check is not empty: the film holds more than one picture of a step,
/// and a page that is gone for some of them is caught.
#[test]
fn the_check_sees_a_page_that_is_gone_for_a_moment() {
    let mut run = Run::boot(&page(Shape::Desktop, 20));
    let verdict = (|| {
        let before = run.come_to_rest()?;
        run.film.take();
        run.perform(&Step::LeaveAndReturn)?;
        let after = run.come_to_rest()?;
        let (film, _) = run.film.take();
        Ok::<_, String>((
            film.len(),
            judge(0, &Step::LeaveAndReturn, &|_| false, &before, &film, &after),
        ))
    })();
    run.window.shutdown();
    let (seen, judged) = verdict.unwrap_or_else(|e| panic!("{e}"));
    assert!(seen > 1, "the film saw {seen} picture(s) of the step");
    let error = judged.expect_err("leaving the page and coming back must be caught");
    assert!(
        error.contains("lacks") && error.contains("row-"),
        "the check names the missing lines: {error}"
    );
}

/// One static example, then the drawn cases; each other fixed case is a test
/// of its own. A gate draws few cases. Before a change of what a view reads or
/// keeps, draw 32 (about 7 minutes), in runs that each stay below the hang
/// watchdog's budget: `cargo nextest run -p holon-gpui --features
/// holon-gpui/pbt --test main --stress-count 8
/// the_page_stays_when_the_view_around_it_changes`
#[test]
fn the_page_stays_when_the_view_around_it_changes() {
    let mut runner = TestRunner::new(Config {
        cases: cases_or("PROPTEST_CASES", 4),
        // A case takes seconds, and a red one prints itself.
        max_shrink_iters: 0,
        failure_persistence: None,
        ..Config::default()
    });
    // Per kind: drawn, judged. And wheels followed by a new width.
    let counts = RefCell::new((BTreeMap::<String, (usize, usize)>::new(), 0usize));
    // Letters drawn, judged, and left to #2753. The page's two lists hold the
    // same rows, so every letter for two lists is left to it.
    let letters = Cell::new((0usize, 0usize, 0usize));
    let play = |c: Case| {
        let judged = run_case(&c).map_err(|e| {
            eprintln!("RED CASE: {e}\n{c:?}");
            TestCaseError::fail(e)
        })?;
        let typed = || {
            let steps = c.steps.iter().zip(&judged);
            steps.filter(|(step, _)| matches!(step, Step::Type(_)))
        };
        let seen = typed().filter(|(_, pictures)| pictures.is_some()).count();
        let twice = typed().count() * usize::from(c.page.cursor_line_stands_twice());
        let (all, all_seen, all_twice) = letters.get();
        letters.set((all + typed().count(), all_seen + seen, all_twice + twice));
        let (kinds, pairs) = &mut *counts.borrow_mut();
        let mut width = c.page.shape.size().0;
        for (k, (step, pictures)) in c.steps.iter().zip(&judged).enumerate() {
            let count = kinds.entry(kind(step)).or_default();
            count.0 += 1;
            count.1 += usize::from(pictures.is_some());
            if let Step::Resize { width: to, .. } = step {
                let after_wheel = k > 0 && matches!(c.steps[k - 1], Step::Wheel(_));
                *pairs += usize::from(after_wheel && *to != width && judged[k - 1].is_some());
                width = *to;
            }
        }
        Ok(())
    };
    // Only letters and wheels can go unjudged. The first case is drawn among
    // those with one of each that must be judged, so no count hangs on chance.
    let types_and_wheels = case_strategy().prop_filter("a letter at once, then a wheel", |c| {
        let mut open_page = c
            .steps
            .iter()
            .take_while(|s| !matches!(s, Step::SidebarOpens | Step::Resize { .. }));
        matches!(c.steps[0], Step::Type(_))
            && !c.page.two_lists
            && open_page.any(|s| matches!(s, Step::Wheel(_)))
    });
    let mut one = TestRunner::new(Config {
        cases: 1,
        ..runner.config().clone()
    });
    let only_a_page_inside = Case {
        page: Page {
            nested_at: Some(0),
            ..page(Shape::Desktop, 0)
        },
        setup: vec![],
        steps: vec![
            Step::Resize {
                width: 800.0,
                height: 800.0,
            },
            Step::SidebarOpens,
            Step::NestedPageExpanded(true),
            Step::NestedPageExpanded(false),
        ],
        switches_branch: false,
    };
    let verdict = run_case(&only_a_page_inside)
        .and_then(|_| one.run(&types_and_wheels, play).map_err(|e| e.to_string()))
        .and_then(|()| {
            runner
                .run(&case_strategy(), play)
                .map_err(|e| e.to_string())
        });
    let (typed, seen, twice) = letters.get();
    let (kinds, pairs) = counts.into_inner();
    eprintln!(
        "[kinds] (drawn, judged) {kinds:?}; a wheel then a new width: {pairs}; letters \
         drawn {typed}, judged {seen}, not judged until #2753: {twice}"
    );
    if let Err(e) = verdict {
        panic!("{e}");
    }
    let unjudged: Vec<_> = kinds
        .iter()
        .filter(|(_, (_, judged))| *judged == 0)
        .collect();
    assert!(
        unjudged.is_empty(),
        "kinds drawn but never judged: {unjudged:?}"
    );
    assert!(
        seen > 0,
        "none of the {typed} drawn letters was judged; {twice} were left to #2753"
    );
}

/// A day of the Journal is a row of a list with an open toggle. The window
/// gets narrower before a letter typed into the day's entry has settled: the
/// letter, the cursor and the open day stay.
#[test]
fn a_letter_in_an_open_day_stays_when_the_width_changes() {
    let letter = "q";
    let resize = Step::Resize {
        width: 700.0,
        height: 800.0,
    };
    let mut run = Run::boot(&Page {
        journal_days: 40,
        ..page(Shape::Desktop, 0)
    });
    let verdict = (|| {
        let cursor = run.put_cursor(1)?;
        let before = run.come_to_rest()?;
        let contents = run.contents()?;
        run.film.take();
        run.type_letter(letter);
        run.perform(&resize)?;
        let after = run.come_to_rest()?;
        let (film, tally) = run.film.take();
        if tally.stood_unseen() > 0 {
            return Err(format!(
                "the check missed pictures that stood on the screen: {tally}"
            ));
        }
        judge(0, &resize, &|_| false, &before, &film, &after)
            .map_err(|e| format!("{e}\n  [{tally}]"))?;
        judge_store(
            0,
            &Step::Type(letter),
            Some(&cursor),
            (
                &contents,
                &run.contents_after(&Step::Type(letter), Some(&cursor), &contents)?,
            ),
            (Some(cursor.clone()), run.cursor()),
            &after,
        )?;
        match after.lines.get(&cursor) {
            Some(Line {
                full: true,
                text: Some(text),
                ..
            }) if text.contains(letter) => Ok(()),
            line => Err(format!(
                "the open day does not show its entry {cursor} with the letter: {line:?}"
            )),
        }
    })();
    run.window.shutdown();
    verdict.unwrap_or_else(|e| panic!("{e}"));
}

/// The frames one narrowing of the window draws on a page of `lines` lines.
fn frames_of_a_narrowing(lines: usize) -> Result<Tally, String> {
    let mut run = Run::boot(&page(Shape::Desktop, lines));
    let verdict = (|| {
        run.come_to_rest()?;
        run.film.take();
        run.perform(&Step::Resize {
            width: 800.0,
            height: 800.0,
        })?;
        run.come_to_rest()?;
        Ok(run.film.take().1)
    })();
    run.window.shutdown();
    verdict
}

/// An example, not a drawn case: the property compares two runs that differ
/// only in the count of lines, and a drawn case runs one page.
#[test]
fn a_narrowing_draws_no_more_frames_for_more_lines() {
    let few = frames_of_a_narrowing(20).unwrap_or_else(|e| panic!("20 lines: {e}"));
    let many = frames_of_a_narrowing(120).unwrap_or_else(|e| panic!("120 lines: {e}"));
    eprintln!(
        "[frames] 20 lines: {} frames, {few}\n[frames] 120 lines: {} frames, {many}",
        few.drawn(),
        many.drawn()
    );
    // The bound leaves room for the picture or two more that a longer page can
    // draw while it comes to rest, and is far below one frame per line.
    assert!(
        many.drawn() * 4 <= few.drawn() * 5,
        "a narrowing drew {} frames for 120 lines, {} for 20 lines\n  120: {many}\n  20: {few}",
        many.drawn(),
        few.drawn()
    );
}

/// The heap requests of one drawing of the whole window, at rest after a size
/// change: the layout was read again with all lines of the page in it.
fn requests_of_a_drawing(lines: usize) -> Result<u64, String> {
    let mut run = Run::boot(&page(Shape::Desktop, lines));
    let verdict = (|| {
        run.come_to_rest()?;
        run.perform(&Step::Resize {
            width: 1000.0,
            height: 800.0,
        })?;
        run.come_to_rest()?;
        let window = run.window.rebind.window();
        let before = crate::counting_alloc::requests();
        run.window.app.update(|cx| {
            window
                .update(cx, |_, win, _| win.refresh())
                .unwrap_or_else(|e| panic!("the window is gone: {e}"))
        });
        let requests = crate::counting_alloc::requests() - before;
        run.settle()?;
        Ok(requests)
    })();
    run.window.shutdown();
    verdict
}

/// An example, not a drawn case: it compares two pages that differ only in the
/// count of lines, and the lines past the lower edge of the window are what it
/// is about.
#[test]
fn a_drawing_does_no_more_work_for_a_longer_page() {
    let few = requests_of_a_drawing(60).unwrap_or_else(|e| panic!("60 lines: {e}"));
    let many = requests_of_a_drawing(300).unwrap_or_else(|e| panic!("300 lines: {e}"));
    eprintln!("[requests] one drawing: {few} for 60 lines, {many} for 300 lines");
    assert!(
        many * 10 <= few * 11,
        "one drawing asked for memory {many} times on a page of 300 lines, {few} times on 60 lines"
    );
}
