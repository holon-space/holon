//! A list keeps its place when lines arrive, go or are delivered anew.
//!
//! The real `ReactiveShell` in a test window, fed through the public `items`
//! of a `ReactiveView`. The oracle is a plain model of the visible lines and
//! of the place ("at the start", or "this line at the top with its lower edge
//! at this y"); it is judged only by painted positions from `BoundsRegistry`.
//!
//! The test window draws after each change, so "many changes between two
//! drawings" comes only through the list hold of `bridge_hold`.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::VecDeque;
use std::sync::Arc;

use gpui::Entity;
use gpui::TestAppContext;
use gpui::VisualTestContext;
use gpui::point;
use gpui::px;
use gpui::size;
use holon_api::Value;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive::BuilderServices;
use holon_frontend::reactive_view::ReactiveView;
use holon_frontend::reactive_view_model::CollectionVariant;
use holon_frontend::reactive_view_model::ReactiveViewModel;
use holon_gpui::bridge_hold;
use holon_gpui::geometry::BoundsRegistry;
use holon_integration_tests::pbt::composed::case_budget::cases_or;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::RngSeed;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;
use support::ReactiveFixtureView;
use support::TestServices;
use support::simulate_wheel_at;

use crate::support;

const VIEW_W: f32 = 600.0;
const VIEW_H: f32 = 400.0;
const EPS: f32 = 0.5;
/// The height of the tallest line class.
const TALLEST_LINE: f32 = 78.0;
/// The drawing of a change measures the lines down to this far below the view
/// (`LIST_OVERDRAW_PX` of the list).
const MEASURED_BELOW_VIEW: f32 = 1000.0;

/// A line of the list. Lines with the same id are one block drawn twice, so
/// the id alone decides the content and the height.
type Line = u32;

fn line_uri(line: Line) -> String {
    format!("block:p-{line}")
}

fn height_class(line: Line) -> u32 {
    line % 3
}

fn line_vm(line: Line) -> Arc<ReactiveViewModel> {
    line_vm_with_rows(line, height_class(line))
}

/// Text rows of a line taller than the view.
const TALL_ROWS: u32 = 60;

fn line_vm_with_rows(line: Line, more_rows: u32) -> Arc<ReactiveViewModel> {
    let content = std::iter::once(format!("line {line}"))
        .chain((0..more_rows).map(|k| format!("more {k}")))
        .collect::<Vec<_>>()
        .join("\n");
    let mut data = HashMap::new();
    data.insert("id".into(), Value::String(line_uri(line)));
    data.insert("content".into(), Value::String(content.clone()));
    let mut props = HashMap::new();
    props.insert("content".into(), Value::String(content));
    props.insert("field".into(), Value::String("content".into()));
    let mut vm = ReactiveViewModel::from_widget("text", props);
    vm.data = futures_signals::signal::Mutable::new(Arc::new(data)).read_only();
    Arc::new(vm)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
enum Layout {
    List,
    /// Every line at depth 0, but `FOLD_CHILDREN` under `FOLD_PARENT`.
    Tree,
}

const FOLD_PARENT: Line = 10;
const FOLD_CHILDREN: std::ops::Range<Line> = 11..16;

/// A line as the store delivers it to a tree: a `tree_item` around the line.
fn tree_line_vm(line: Line, folded: bool) -> Arc<ReactiveViewModel> {
    let content = line_vm(line);
    let mut props = HashMap::new();
    props.insert(
        "depth".into(),
        Value::Integer(FOLD_CHILDREN.contains(&line) as i64),
    );
    props.insert("has_children".into(), Value::Boolean(line == FOLD_PARENT));
    Arc::new(ReactiveViewModel {
        data: content.data.clone(),
        children: vec![content],
        expanded: Some(futures_signals::signal::Mutable::new(!folded)),
        ..ReactiveViewModel::from_widget("tree_item", props)
    })
}

fn layout_variant(layout: Layout) -> CollectionVariant {
    match layout {
        Layout::List => CollectionVariant::list(0.0),
        Layout::Tree => CollectionVariant::tree(),
    }
}

fn lines(range: std::ops::Range<u32>) -> Vec<Line> {
    range.collect()
}

/// Identity of a line: its id and its number among the lines with that id.
type Key = (Line, usize);

fn keys(lines: &[Line]) -> Vec<Key> {
    let mut seen: HashMap<Line, usize> = HashMap::new();
    lines
        .iter()
        .map(|&l| {
            let n = seen.entry(l).or_default();
            *n += 1;
            (l, *n - 1)
        })
        .collect()
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Place {
    Start,
    /// The line is the first one in the view and the lower edge of its box is
    /// at `bottom`: above the view when only the empty space below the box is
    /// in it.
    Line {
        key: Key,
        bottom: f32,
    },
    /// The line is the first one in the view, at offset 0.
    LineAtTop {
        key: Key,
    },
}

#[derive(Clone, Debug)]
enum Change {
    Replace(Vec<Line>),
    InsertAt(usize, Line),
    /// Put a line in at the place of the line that the model has at the top.
    InsertAtTopLine(Line),
    /// Put a line in just below the line that the model has at the top.
    InsertBelowTopLine(Line),
    /// The same, delivered as a `Replace` of the whole list.
    ReplaceAddAtTopLine(Line),
    RemoveAt(usize),
    RemoveTopLine,
    /// The line at this index is delivered anew with another id.
    UpdateAt(usize, Line),
    Push(Line),
    Pop,
    Clear,
    Move(usize, usize),
    /// Fold (`true`) or unfold `FOLD_PARENT` through the store: the line is
    /// delivered anew with its fold state. Tree layout only.
    Fold(bool),
    /// The line is delivered anew, taller than the view. List layout only.
    GrowTall(Line),
    Drawn(DrawnChange),
}

/// A change drawn by the property, made concrete against the model when it
/// runs. Positions are fractions of 256. In the tree the fold block stays
/// whole and nothing but the fold changes while it is folded, so the
/// model's fold stays exact.
#[derive(Clone, Debug)]
enum DrawnChange {
    ReplaceMore {
        at: u8,
        n: u8,
        dup: bool,
    },
    ReplaceFewer {
        at: u8,
        n: u8,
    },
    ReplaceSameNumber {
        at: u8,
        dup: bool,
    },
    ReplaceReorder {
        seed: u64,
    },
    /// The first line goes to the end.
    ReplaceFirstToEnd,
    InsertAt {
        at: u8,
        dup: bool,
    },
    RemoveAt {
        at: u8,
    },
    UpdateAt {
        at: u8,
        dup: bool,
    },
    Push {
        dup: bool,
    },
    Pop,
    Clear,
    Move {
        from: u8,
        to: u8,
    },
    FoldToggle,
    RemoveTopLine,
    InsertAtTopLine {
        dup: bool,
    },
    InsertBelowTopLine {
        dup: bool,
    },
}

#[derive(Clone, Debug)]
enum Step {
    Write(Change),
    /// Changes applied in one window update, with no drawing between them.
    Held(Vec<Change>),
    /// The same, and `scroll_to_top` in that update after the last change.
    HeldThenScrollToTop(Vec<Change>),
    Wheel(f32),
    /// A wheel step, the same step back and a step of zero, with no drawing
    /// between them: of opposite steps in one frame GPUI takes only the last,
    /// counted from the last drawing. Zero has a sign there too.
    WheelAwayAndBack(f32),
    ScrollToTop,
    /// Bring this line (index in the model's order) into the view.
    Jump(usize),
    Resize(f32, f32),
    /// The person types in the last line that is painted wholly.
    TypeInLastWholeLine,
    /// The person types in the first painted line.
    TypeInFirstLine,
    /// Held changes, then the view scrolls up by this many pixels after the
    /// drawing that shows them and before the next drawing.
    HeldThenScrollUpAfterItsDrawing(Vec<Change>, f32),
    /// A line put in below the top line while the typed line grows taller
    /// than the view. The last step of its case.
    TypedLineGrowsTall(Line),
    /// Each line in turn goes to the end, with a drawing after each: many
    /// half-finished orders, and the first order again at the end.
    EachLineToTheEnd,
}

struct Model {
    lines: Vec<Line>,
    place: Place,
    /// The line in which the person types: the first line with this id.
    typed: Option<Line>,
    layout: Layout,
    /// The id of the last new line that the drawn changes made.
    fresh: Line,
}

fn pick(at: u8, n: usize) -> usize {
    at as usize * n / 256
}

impl Model {
    fn new(layout: Layout, lines: Vec<Line>) -> Self {
        Model {
            lines,
            place: Place::Start,
            typed: None,
            layout,
            fresh: 99,
        }
    }

    fn in_fold_block(&self, l: Line) -> bool {
        self.layout == Layout::Tree && (FOLD_PARENT..FOLD_CHILDREN.end).contains(&l)
    }

    fn folded(&self) -> bool {
        self.layout == Layout::Tree
            && self.lines.contains(&FOLD_PARENT)
            && !self.lines.contains(&FOLD_CHILDREN.start)
    }

    /// The lines in runs that move together: the fold block, else one line.
    fn units(&self) -> Vec<Vec<Line>> {
        let mut units: Vec<Vec<Line>> = Vec::new();
        for &l in &self.lines {
            match units.last_mut() {
                Some(u)
                    if self.in_fold_block(u[0]) && self.in_fold_block(l) && l != FOLD_PARENT =>
                {
                    u.push(l)
                }
                _ => units.push(vec![l]),
            }
        }
        units
    }

    /// Places in `lines` where a line may go without splitting the fold block.
    fn gaps(&self, lines: &[Line]) -> Vec<usize> {
        let block = lines
            .iter()
            .position(|&l| l == FOLD_PARENT && self.in_fold_block(l))
            .map(|p| {
                let k = lines[p + 1..]
                    .iter()
                    .take_while(|l| FOLD_CHILDREN.contains(l))
                    .count();
                p + 1..p + 1 + k
            });
        (0..=lines.len())
            .filter(|i| block.as_ref().is_none_or(|b| !b.contains(i)))
            .collect()
    }

    fn new_line(&mut self, dup: bool, salt: usize) -> Line {
        let free: Vec<Line> = self
            .lines
            .iter()
            .copied()
            .filter(|&l| !self.in_fold_block(l))
            .collect();
        if dup && !free.is_empty() {
            return free[salt % free.len()];
        }
        self.fresh += 1;
        self.fresh
    }

    fn movable(&self) -> Vec<usize> {
        (0..self.lines.len())
            .filter(|&i| !self.in_fold_block(self.lines[i]))
            .collect()
    }

    fn drawn(&mut self, d: &DrawnChange) -> Option<Change> {
        use DrawnChange as D;
        if self.folded() && !matches!(d, D::FoldToggle) {
            return None;
        }
        let flat = |units: Vec<Vec<Line>>| Change::Replace(units.concat());
        let single = |units: &[Vec<Line>]| -> Vec<usize> {
            (0..units.len())
                .filter(|&i| units[i].len() == 1 && !self.in_fold_block(units[i][0]))
                .collect()
        };
        Some(match *d {
            D::ReplaceMore { at, n, dup } => {
                let mut units = self.units();
                let i = pick(at, units.len() + 1);
                for k in 0..n {
                    let l = self.new_line(dup, at as usize + k as usize);
                    units.insert(i, vec![l]);
                }
                flat(units)
            }
            D::ReplaceFewer { at, n } => {
                let mut units = self.units();
                let mut free = single(&units);
                if free.is_empty() {
                    return None;
                }
                let first = pick(at, free.len());
                free.rotate_left(first);
                free.truncate(n as usize);
                free.sort_unstable();
                for i in free.into_iter().rev() {
                    units.remove(i);
                }
                flat(units)
            }
            D::ReplaceSameNumber { at, dup } => {
                let mut units = self.units();
                let free = single(&units);
                if free.is_empty() {
                    return None;
                }
                let i = free[pick(at, free.len())];
                units[i] = vec![self.new_line(dup, at as usize)];
                flat(units)
            }
            D::ReplaceFirstToEnd => {
                let mut units = self.units();
                if units.len() < 2 {
                    return None;
                }
                units.rotate_left(1);
                flat(units)
            }
            D::ReplaceReorder { seed } => {
                let mut units = self.units();
                if units.len() < 2 {
                    return None;
                }
                let mut x = seed | 1;
                for i in (1..units.len()).rev() {
                    x ^= x << 13;
                    x ^= x >> 7;
                    x ^= x << 17;
                    units.swap(i, (x % (i as u64 + 1)) as usize);
                }
                flat(units)
            }
            D::InsertAt { at, dup } => {
                let gaps = self.gaps(&self.lines);
                let i = gaps[pick(at, gaps.len())];
                Change::InsertAt(i, self.new_line(dup, at as usize))
            }
            D::RemoveAt { at } => {
                let free = self.movable();
                if free.is_empty() {
                    return None;
                }
                Change::RemoveAt(free[pick(at, free.len())])
            }
            D::UpdateAt { at, dup } => {
                let free = self.movable();
                if free.is_empty() {
                    return None;
                }
                Change::UpdateAt(free[pick(at, free.len())], self.new_line(dup, at as usize))
            }
            D::Push { dup } => Change::Push(self.new_line(dup, self.lines.len())),
            D::Pop => match self.lines.last() {
                Some(&l) if !self.in_fold_block(l) => Change::Pop,
                _ => return None,
            },
            D::Clear => {
                if self.lines.is_empty() {
                    return None;
                }
                Change::Clear
            }
            D::Move { from, to } => {
                let free = self.movable();
                if free.is_empty() {
                    return None;
                }
                let a = free[pick(from, free.len())];
                let mut rest = self.lines.clone();
                rest.remove(a);
                let gaps = self.gaps(&rest);
                let b = gaps[pick(to, gaps.len())];
                if b == a {
                    return None;
                }
                Change::Move(a, b)
            }
            D::FoldToggle => {
                if self.layout != Layout::Tree || !self.lines.contains(&FOLD_PARENT) {
                    return None;
                }
                Change::Fold(!self.folded())
            }
            D::RemoveTopLine => {
                if self.lines.is_empty() || self.in_fold_block(self.lines[self.top_index()]) {
                    return None;
                }
                Change::RemoveTopLine
            }
            D::InsertAtTopLine { dup } | D::InsertBelowTopLine { dup } => {
                if self.lines.is_empty() {
                    return None;
                }
                let below = matches!(d, D::InsertBelowTopLine { .. });
                let i = self.top_index() + below as usize;
                if !self.gaps(&self.lines).contains(&i) {
                    return None;
                }
                Change::InsertAt(i, self.new_line(dup, i))
            }
        })
    }

    fn index_of(&self, key: Key) -> Option<usize> {
        keys(&self.lines).iter().position(|&k| k == key)
    }

    fn top_index(&self) -> usize {
        match self.place {
            Place::Start => 0,
            Place::Line { key, .. } | Place::LineAtTop { key } => self
                .index_of(key)
                .unwrap_or_else(|| panic!("the model's top line {key:?} is not in its lines")),
        }
    }

    /// The change made concrete; `None` for a drawn change that cannot be
    /// made in this state.
    fn resolve(&mut self, change: &Change) -> Option<Change> {
        let change = match change {
            Change::Drawn(d) => self.drawn(d)?,
            other => other.clone(),
        };
        Some(match change {
            Change::InsertAtTopLine(l) => Change::InsertAt(self.top_index(), l),
            Change::InsertBelowTopLine(l) => Change::InsertAt(self.top_index() + 1, l),
            Change::RemoveTopLine => Change::RemoveAt(self.top_index()),
            Change::ReplaceAddAtTopLine(l) => {
                let mut v = self.lines.clone();
                v.insert(self.top_index(), l);
                Change::Replace(v)
            }
            other => other,
        })
    }

    /// The place after `change`, which is resolved.
    fn apply(&mut self, change: &Change) {
        let old = self.lines.clone();
        match change {
            Change::Replace(v) => self.lines = v.clone(),
            Change::InsertAt(i, l) => self.lines.insert(*i, *l),
            Change::RemoveAt(i) => {
                self.lines.remove(*i);
            }
            Change::UpdateAt(i, l) => self.lines[*i] = *l,
            Change::Push(l) => self.lines.push(*l),
            Change::Pop => {
                self.lines.pop();
            }
            Change::Clear => self.lines.clear(),
            Change::Move(a, b) => {
                let l = self.lines.remove(*a);
                self.lines.insert(*b, l);
            }
            Change::Fold(true) => self.lines.retain(|l| !FOLD_CHILDREN.contains(l)),
            Change::Fold(false) => {
                let at = self
                    .lines
                    .iter()
                    .position(|&l| l == FOLD_PARENT)
                    .expect("the fold parent is shown");
                self.lines.splice(at + 1..at + 1, FOLD_CHILDREN);
            }
            Change::GrowTall(_) => {}
            Change::InsertAtTopLine(_)
            | Change::InsertBelowTopLine(_)
            | Change::RemoveTopLine
            | Change::ReplaceAddAtTopLine(_)
            | Change::Drawn(_) => unreachable!("resolved before apply"),
        }
        self.place_after(&old);
    }

    /// The place after the lines went from `old` to the current
    /// ones. A held batch is one change from the drawing's side.
    fn place_after(&mut self, old: &[Line]) {
        let key = match self.place {
            Place::Start => return,
            Place::Line { key, .. } | Place::LineAtTop { key } => key,
        };
        let new_keys = keys(&self.lines);
        if new_keys.contains(&key) {
            return;
        }
        let old_keys = keys(old);
        let at = old_keys
            .iter()
            .position(|&k| k == key)
            .expect("top line in the old order");
        let after = old_keys[at + 1..].iter().find(|k| new_keys.contains(k));
        let before = old_keys[..at].iter().rev().find(|k| new_keys.contains(k));
        self.place = match after.or(before) {
            Some(&k) => Place::LineAtTop { key: k },
            None => Place::Start,
        };
    }
}

/// A line as painted: its box, cut at the edge of the view.
#[derive(Debug, Clone, Copy)]
struct Painted {
    line: Line,
    y: f32,
    bottom: f32,
}

struct Picture {
    view_top: f32,
    view_bottom: f32,
    rows: Vec<Painted>,
}

fn picture(bounds: &BoundsRegistry) -> Picture {
    let all = bounds.all_elements();
    let shells: Vec<_> = all
        .iter()
        .filter(|(_, i)| &*i.widget_type == "reactive_shell")
        .collect();
    assert_eq!(
        shells.len(),
        1,
        "one list in the window, found {}",
        shells.len()
    );
    let view = &shells[0].1;
    let (view_top, view_bottom) = (view.y, view.y + view.height);
    let mut rows: Vec<Painted> = all
        .iter()
        .filter_map(|(_, i)| {
            let node = i.vm_node.as_ref()?;
            let line = node
                .entity
                .as_deref()?
                .strip_prefix("block:p-")?
                .parse()
                .ok()?;
            (&*node.tag == "text" && i.height > EPS && i.y < view_bottom - EPS).then_some(Painted {
                line,
                y: i.y,
                bottom: i.y + i.height,
            })
        })
        .collect();
    rows.sort_by(|a, b| a.y.total_cmp(&b.y));
    Picture {
        view_top,
        view_bottom,
        rows,
    }
}

impl Picture {
    /// Every index of the model's order at which the painted lines start.
    fn starts_in(&self, lines: &[Line]) -> Vec<usize> {
        let ids: Vec<Line> = self.rows.iter().map(|r| r.line).collect();
        if ids.is_empty() {
            return Vec::new();
        }
        (0..lines.len())
            .filter(|&s| lines[s..].starts_with(&ids))
            .collect()
    }

    fn describe(&self) -> String {
        let shown: Vec<String> = self
            .rows
            .iter()
            .take(6)
            .map(|r| format!("{}@{:.1}..{:.1}", r.line, r.y, r.bottom))
            .collect();
        format!(
            "view {:.1}..{:.1}, {} lines painted, first: {}",
            self.view_top,
            self.view_bottom,
            self.rows.len(),
            shown.join(" ")
        )
    }
}

/// A line's painted box and the empty space of its list item below the box.
#[derive(Clone, Copy, Debug)]
struct Height {
    painted: f32,
    below: f32,
}

type Heights = HashMap<u32, Height>;

/// The heights of each height class, learnt in a window of its own.
fn learn_heights(cx: &mut TestAppContext, layout: Layout) -> Heights {
    let view = Arc::new(ReactiveView::new_static_with_layout(
        Vec::new(),
        layout_variant(layout),
    ));
    let mut rig = Rig::open(cx, view, layout, &lines(0..9));
    let pic = picture(&rig.bounds);
    let mut heights = HashMap::new();
    for w in pic.rows.windows(2) {
        let (r, next) = (w[0], w[1]);
        if r.y > pic.view_top + EPS && next.bottom < pic.view_bottom - EPS {
            heights.insert(
                height_class(r.line),
                Height {
                    painted: r.bottom - r.y,
                    below: next.y - r.bottom,
                },
            );
        }
    }
    assert_eq!(
        heights.len(),
        3,
        "a height for each class: {}",
        pic.describe()
    );
    rig.close();
    heights
}

struct Rig<'a> {
    vcx: &'a mut VisualTestContext,
    view: Arc<ReactiveView>,
    fixture: Entity<ReactiveFixtureView>,
    bounds: BoundsRegistry,
    layout: Layout,
    services: Arc<TestServices>,
    /// The lines the list was born with.
    first: Vec<Line>,
}

impl<'a> Rig<'a> {
    fn open(
        cx: &'a mut TestAppContext,
        view: Arc<ReactiveView>,
        layout: Layout,
        first: &[Line],
    ) -> Self {
        cx.update(gpui_component::init);
        view.items
            .lock_mut()
            .replace_cloned(first.iter().map(|&l| Self::vm_in(layout, l)).collect());
        let root = Arc::new(ReactiveViewModel {
            collection: Some(view.clone()),
            ..ReactiveViewModel::from_widget("list", HashMap::new())
        });
        let bounds = BoundsRegistry::new();
        let services = TestServices::new();
        let (fixture, vcx) = cx.add_window_view({
            let bounds = bounds.clone();
            let services = services.clone();
            move |_, _| {
                ReactiveFixtureView::with_bounds_and_services(
                    root,
                    size(px(VIEW_W), px(VIEW_H)),
                    bounds,
                    services,
                )
            }
        });
        let mut rig = Rig {
            vcx,
            view,
            fixture,
            bounds,
            layout,
            services,
            first: first.to_vec(),
        };
        rig.settle();
        rig
    }

    fn close(&mut self) {
        self.vcx.update(|window, _| window.remove_window());
        self.vcx.run_until_parked();
    }

    fn settle(&mut self) {
        self.vcx.run_until_parked();
        self.bounds.flush();
    }

    fn shell(&mut self) -> Entity<holon_gpui::views::ReactiveShell> {
        let view = self.view.clone();
        self.fixture
            .read_with(self.vcx, |f, _| f.reactive_shell(&view))
            .expect("the list has its ReactiveShell")
    }

    fn vm_in(layout: Layout, line: Line) -> Arc<ReactiveViewModel> {
        match layout {
            Layout::List => line_vm(line),
            Layout::Tree => tree_line_vm(line, false),
        }
    }

    fn vm(&self, line: Line) -> Arc<ReactiveViewModel> {
        Self::vm_in(self.layout, line)
    }

    fn write(&self, change: &Change) {
        let mut items = self.view.items.lock_mut();
        match change {
            Change::Replace(v) => items.replace_cloned(v.iter().map(|&l| self.vm(l)).collect()),
            Change::InsertAt(i, l) => items.insert_cloned(*i, self.vm(*l)),
            Change::RemoveAt(i) => {
                items.remove(*i);
            }
            Change::UpdateAt(i, l) => items.set_cloned(*i, self.vm(*l)),
            Change::Push(l) => items.push_cloned(self.vm(*l)),
            Change::Pop => {
                items.pop();
            }
            Change::Clear => items.clear(),
            Change::Move(a, b) => items.move_from_to(*a, *b),
            Change::Fold(folded) => {
                assert_eq!(self.layout, Layout::Tree, "a fold needs the tree layout");
                let uri = line_uri(FOLD_PARENT);
                let at = items
                    .iter()
                    .position(|v| v.entity_id().is_some_and(|u| u.to_string() == uri))
                    .expect("the fold parent is in the list");
                items.set_cloned(at, tree_line_vm(FOLD_PARENT, *folded));
            }
            Change::GrowTall(line) => {
                assert_eq!(
                    self.layout,
                    Layout::List,
                    "a tall line needs the list layout"
                );
                let uri = line_uri(*line);
                let at = items
                    .iter()
                    .position(|v| v.entity_id().is_some_and(|u| u.to_string() == uri))
                    .expect("the growing line is in the list");
                items.set_cloned(at, line_vm_with_rows(*line, TALL_ROWS));
            }
            Change::InsertAtTopLine(_)
            | Change::InsertBelowTopLine(_)
            | Change::RemoveTopLine
            | Change::ReplaceAddAtTopLine(_)
            | Change::Drawn(_) => unreachable!("resolved before write"),
        }
    }
}

/// How often the run met each kind of case; a kind met zero times is red.
type Kinds = BTreeMap<&'static str, usize>;

const KINDS: [&str; 7] = [
    "each line to the end",
    "change at the start",
    "change while moved",
    "more than one change between two drawings",
    "top line gone",
    "typed line in view at a change",
    "fold or unfold",
];

/// Applies `changes` under a list hold, so all of them come between two
/// drawings. `setup` may add a hook to the hold. The number of changes made.
fn run_held(
    rig: &mut Rig,
    model: &mut Model,
    kinds: &mut Kinds,
    changes: &[Change],
    setup: impl FnOnce(&bridge_hold::ListHold),
) -> Result<usize, String> {
    let list = rig.view.stable_cache_key();
    let hold = bridge_hold::hold_list(list);
    setup(&hold);
    let (old, place) = (model.lines.clone(), model.place);
    let mut made = 0;
    for c in changes {
        let Some(c) = model.resolve(c) else {
            continue;
        };
        count_change(kinds, model, &c);
        rig.write(&c);
        model.apply(&c);
        made += 1;
    }
    if made == 0 {
        return Ok(0);
    }
    model.place = place;
    model.place_after(&old);
    rig.settle();
    if !hold.engaged() {
        return Err("the hold was not reached".into());
    }
    hold.open();
    rig.settle();
    match bridge_hold::drawings_in_held_batch(list) {
        Some(0) => Ok(made),
        other => Err(format!(
            "drawings between the first and the last held change: {other:?}, not 0"
        )),
    }
}

fn count_change(kinds: &mut Kinds, model: &Model, change: &Change) {
    let mut after = Model::new(model.layout, model.lines.clone());
    after.place = model.place;
    after.apply(change);
    let key = match model.place {
        Place::Start => "change at the start",
        Place::Line { .. } | Place::LineAtTop { .. } => "change while moved",
    };
    *kinds.entry(key).or_default() += 1;
    let gone = match model.place {
        Place::Start => false,
        Place::Line { key, .. } | Place::LineAtTop { key } => !keys(&after.lines).contains(&key),
    };
    if gone {
        *kinds.entry("top line gone").or_default() += 1;
    }
    if matches!(change, Change::Fold(_)) {
        *kinds.entry("fold or unfold").or_default() += 1;
    }
}

const CHANGES: &str = "changes checked";
const FROM_THE_END: &str = "change after which the list fills the view from its end";
const JUMPS: &str = "jumps";
const JUMPS_OUT_OF_VIEW: &str = "jump down after a change to a line that is not painted";
const MISSED_JUMP: &str = "jump down after a change that missed its line";
const ONLY_EMPTY_SPACE: &str = "change with only the empty space of the top line in view";

/// GPUI may miss a line now and then; a jump that does nothing misses most.
fn judge_missed_jumps(name: &str, kinds: &Kinds) {
    let n = |k| kinds.get(k).copied().unwrap_or(0);
    let (missed, of) = (n(MISSED_JUMP), n(JUMPS_OUT_OF_VIEW));
    eprintln!("{name}: {missed} of {of} jumps down after a change missed their line");
    assert!(
        missed <= 2 + of / 10,
        "{name}: {missed} of {of} jumps down after a change missed their line"
    );
}

/// Runs `steps` from `first` (drawn) and checks the place after each step.
fn run_case(
    cx: &mut TestAppContext,
    name: &str,
    layout: Layout,
    first: &[Line],
    steps: &[Step],
    heights: &Heights,
    kinds: &mut Kinds,
) -> Result<(), String> {
    let view = Arc::new(ReactiveView::new_static_with_layout(
        Vec::new(),
        layout_variant(layout),
    ));
    let mut rig = Rig::open(cx, view, layout, first);
    let result = run_steps(&mut rig, name, steps, heights, kinds);
    rig.close();
    result
}

fn run_steps(
    rig: &mut Rig,
    name: &str,
    steps: &[Step],
    heights: &Heights,
    kinds: &mut Kinds,
) -> Result<(), String> {
    let mut model = Model::new(rig.layout, rig.first.clone());
    check(rig, &model, heights).map_err(|e| format!("{name}: before step 1: {e}"))?;
    let mut ever_changed = false;
    let mut todo: VecDeque<(usize, Step)> = steps.iter().cloned().enumerate().collect();
    while let Some((n, step)) = todo.pop_front() {
        let step = &step;
        if matches!(step, Step::EachLineToTheEnd) {
            *kinds.entry("each line to the end").or_default() += 1;
            for _ in 0..model.units().len() {
                let first_to_end = Change::Drawn(DrawnChange::ReplaceFirstToEnd);
                todo.push_front((n, Step::Write(first_to_end)));
            }
            continue;
        }
        let at = |e: String| format!("{name}: step {} {step:?}: {e}", n + 1);
        let before_pic = picture(&rig.bounds);
        let before_lines = model.lines.clone();
        let cut_top_item = before_pic
            .rows
            .first()
            .is_some_and(|r| r.y > before_pic.view_top + EPS);
        let mut changed = false;
        match step {
            Step::Write(c) => {
                if let Some(c) = model.resolve(c) {
                    count_change(kinds, &model, &c);
                    rig.write(&c);
                    model.apply(&c);
                    rig.settle();
                    changed = true;
                }
            }
            Step::Held(changes) => {
                let made = run_held(rig, &mut model, kinds, changes, |_| {}).map_err(at)?;
                if made > 1 {
                    *kinds
                        .entry("more than one change between two drawings")
                        .or_default() += 1;
                }
                changed = made > 0;
            }
            Step::HeldThenScrollToTop(changes) => {
                let made = run_held(rig, &mut model, kinds, changes, |hold| {
                    hold.then_in_same_update(|shell| shell.scroll_to_top())
                })
                .map_err(at)?;
                if made > 0 {
                    ever_changed = true;
                    model.place = Place::Start;
                    // The person's command decides the place; the typed line
                    // may then need the view to move.
                    keep_typed_line(None, &picture(&rig.bounds), &mut model, heights)
                        .map_err(at)?;
                }
            }
            Step::HeldThenScrollUpAfterItsDrawing(changes, up) => {
                let up = *up;
                ever_changed = true;
                run_held(rig, &mut model, kinds, changes, |hold| {
                    hold.then_after_its_drawing(move |shell| shell.scroll_by(px(-up)))
                })
                .map_err(at)?;
                let pic = picture(&rig.bounds);
                let top = model.top_index();
                let shown_bottom = match model.place {
                    Place::Line { bottom, .. } => bottom,
                    Place::Start | Place::LineAtTop { .. } => {
                        pic.view_top + heights[&height_class(model.lines[top])].painted
                    }
                };
                let row = painted_at(&pic, &model.lines, top);
                if row.is_none_or(|r| (r.bottom - (shown_bottom + up)).abs() > EPS) {
                    return Err(at(format!(
                        "the scroll after the drawing of the change does not decide the \
                         place: line {} should end at {:.1}, painted: {}",
                        model.lines[top],
                        shown_bottom + up,
                        pic.describe()
                    )));
                }
                model.place = observed_place(&pic, &model, heights).map_err(at)?;
            }
            Step::TypedLineGrowsTall(put_in) => {
                assert_eq!(n + 1, steps.len(), "a tall line ends its case");
                let typed = model.typed.expect("a typed line before it grows");
                run_held(
                    rig,
                    &mut model,
                    kinds,
                    &[Change::InsertBelowTopLine(*put_in), Change::GrowTall(typed)],
                    |_| {},
                )
                .map_err(at)?;
                return typed_line_at_upper_edge(rig, &model, typed).map_err(at);
            }
            Step::Wheel(dy) => {
                simulate_wheel_at(rig.vcx, point(px(VIEW_W / 2.0), px(VIEW_H / 2.0)), px(*dy));
                rig.settle();
                let after = picture(&rig.bounds);
                model.place = observed_place(&after, &model, heights).map_err(at)?;
                wheel_moved_forward(&before_pic, &picture(&rig.bounds), &model, *dy).map_err(at)?;
            }
            Step::WheelAwayAndBack(dy) => {
                rig.vcx.update(|window, cx| {
                    for dy in [*dy, -*dy, 0.0_f32.copysign(*dy)] {
                        window.dispatch_event(
                            gpui::PlatformInput::ScrollWheel(gpui::ScrollWheelEvent {
                                position: point(px(VIEW_W / 2.0), px(VIEW_H / 2.0)),
                                delta: gpui::ScrollDelta::Pixels(point(px(0.0), px(dy))),
                                ..Default::default()
                            }),
                            cx,
                        );
                    }
                });
                rig.settle();
                let after = picture(&rig.bounds);
                if !same_lines_painted(&before_pic, &after) {
                    return Err(at(format!(
                        "the view did not come back: before {}, after {}",
                        before_pic.describe(),
                        after.describe()
                    )));
                }
                model.place = observed_place(&after, &model, heights).map_err(at)?;
            }
            Step::EachLineToTheEnd => unreachable!("taken apart above"),
            Step::ScrollToTop => {
                let shell = rig.shell();
                shell.update(rig.vcx, |s, cx| {
                    s.scroll_to_top();
                    cx.notify();
                });
                model.place = Place::Start;
                rig.settle();
            }
            Step::Jump(ix) => {
                if model.lines.is_empty() {
                    continue;
                }
                let ix = (*ix).min(model.lines.len() - 1);
                let down = ix > model.top_index();
                *kinds.entry(JUMPS).or_default() += 1;
                let painted_before = before_pic.rows.iter().any(|r| r.line == model.lines[ix]);
                if down && ever_changed && !painted_before {
                    *kinds.entry(JUMPS_OUT_OF_VIEW).or_default() += 1;
                }
                let uri = holon_api::EntityUri::parse(&line_uri(model.lines[ix]))
                    .expect("a line uri parses");
                let shell = rig.shell();
                shell.update(rig.vcx, |s, cx| {
                    let ix = s.visible_index_of(&uri).expect("the line is in the list");
                    s.scroll_to_reveal_line(ix);
                    cx.notify();
                });
                rig.settle();
                let pic = picture(&rig.bounds);
                if !pic.rows.iter().any(|r| r.line == model.lines[ix]) {
                    // GPUI's reveal of a line below the view does not count
                    // the heights of lines that a change left unmeasured.
                    if down && ever_changed {
                        *kinds.entry(MISSED_JUMP).or_default() += 1;
                        model.place = observed_place(&pic, &model, heights).map_err(at)?;
                        continue;
                    }
                    return Err(at(format!(
                        "the jump target is not painted: {}",
                        pic.describe()
                    )));
                }
                model.place = observed_place(&pic, &model, heights).map_err(at)?;
            }
            Step::Resize(w, h) => {
                rig.vcx.simulate_resize(size(px(*w), px(*h)));
                rig.settle();
            }
            Step::TypeInLastWholeLine | Step::TypeInFirstLine => {
                if model.lines.is_empty() {
                    continue;
                }
                let pic = picture(&rig.bounds);
                let row = if matches!(step, Step::TypeInFirstLine) {
                    pic.rows.first()
                } else {
                    pic.rows
                        .iter()
                        .rev()
                        .find(|r| wholly_in_view(&pic, r, heights))
                }
                .ok_or_else(|| at(format!("no line to type in: {}", pic.describe())))?;
                let uri = holon_api::EntityUri::parse(&line_uri(row.line)).expect("a line uri");
                rig.services.set_focus(Some(uri));
                model.typed = Some(row.line);
            }
        }
        ever_changed |= changed;
        if changed {
            *kinds.entry(CHANGES).or_default() += 1;
            if cut_top_item {
                *kinds.entry(ONLY_EMPTY_SPACE).or_default() += 1;
            }
        }
        if changed
            && keep_typed_line(
                Some((&before_pic, &before_lines)),
                &picture(&rig.bounds),
                &mut model,
                heights,
            )
            .map_err(at)?
        {
            *kinds.entry("typed line in view at a change").or_default() += 1;
        }
        let pic = picture(&rig.bounds);
        if shows_the_whole_list(&pic, &model, heights) {
            model.place = Place::Start;
        }
        let shown = check_picture(&pic, &model, heights);
        if shown == Ok(false) && changed {
            *kinds.entry(FROM_THE_END).or_default() += 1;
        }
        // Without room at the end of the list the place stays, until the
        // person moves the view.
        if shown == Ok(false) && (changed || same_lines_painted(&before_pic, &pic)) {
            continue;
        }
        shown.map_err(at)?;
        model.place = observed_place(&pic, &model, heights).map_err(at)?;
    }
    Ok(())
}

/// The typed line, taller than the view, fills it with its upper edge at
/// the top: a small scroll toward the start then shows the line above it.
fn typed_line_at_upper_edge(rig: &mut Rig, model: &Model, typed: Line) -> Result<(), String> {
    const UP: f32 = 30.0;
    let at = model
        .index_of((typed, 0))
        .expect("the typed line is in the list");
    let pic = picture(&rig.bounds);
    let row = painted_at(&pic, &model.lines, at)
        .ok_or_else(|| format!("the tall typed line is not painted: {}", pic.describe()))?;
    if row.y > pic.view_top + EPS || row.bottom < pic.view_bottom - EPS {
        return Err(format!(
            "the tall typed line {typed} does not fill the view: {}",
            pic.describe()
        ));
    }
    simulate_wheel_at(rig.vcx, point(px(VIEW_W / 2.0), px(VIEW_H / 2.0)), px(UP));
    rig.settle();
    let pic = picture(&rig.bounds);
    let above = model.lines[at - 1];
    match painted_at(&pic, &model.lines, at - 1) {
        Some(r) if (r.bottom - (pic.view_top + UP)).abs() <= 1.0 => Ok(()),
        _ => Err(format!(
            "after a scroll of {UP} px toward the start, line {above} above the tall typed \
             line should end {UP} px below the top: {}",
            pic.describe()
        )),
    }
}

/// The place that the picture shows, read in the model's terms.
fn observed_place(pic: &Picture, model: &Model, heights: &Heights) -> Result<Place, String> {
    let starts = pic.starts_in(&model.lines);
    let Some(&s) = starts.first() else {
        if model.lines.is_empty() && pic.rows.is_empty() {
            return Ok(Place::Start);
        }
        return Err(format!(
            "the painted lines are no run of the model's lines {:?}: {}",
            model.lines,
            pic.describe()
        ));
    };
    let first = pic.rows[0];
    if s == 0 && at_offset_zero(pic, first, heights) {
        return Ok(Place::Start);
    }
    if s > 0 && first.y > pic.view_top + EPS {
        return Ok(Place::Line {
            key: keys(&model.lines)[s - 1],
            bottom: first.y - heights[&height_class(model.lines[s - 1])].below,
        });
    }
    Ok(Place::Line {
        key: keys(&model.lines)[s],
        bottom: first.bottom,
    })
}

fn at_offset_zero(pic: &Picture, row: Painted, heights: &Heights) -> bool {
    (row.y - pic.view_top).abs() <= EPS
        && ((row.bottom - row.y) - heights[&height_class(row.line)].painted).abs() <= EPS
}

fn wholly_in_view(pic: &Picture, row: &Painted, heights: &Heights) -> bool {
    row.y >= pic.view_top - EPS
        && row.bottom + heights[&height_class(row.line)].below <= pic.view_bottom + EPS
        && ((row.bottom - row.y) - heights[&height_class(row.line)].painted).abs() <= EPS
}

/// The painted row of the line at `ix` of `lines`.
fn painted_at(pic: &Picture, lines: &[Line], ix: usize) -> Option<Painted> {
    let s = *pic.starts_in(lines).first()?;
    pic.rows.get(ix.checked_sub(s)?).copied()
}

/// The lower edge of the top line's box in a view that keeps the model's place.
fn top_line_ends_at_its_place(pic: &Picture, model: &Model, heights: &Heights) -> f32 {
    match model.place {
        Place::Line { bottom, .. } => bottom,
        Place::Start | Place::LineAtTop { .. } => {
            pic.view_top + heights[&height_class(model.lines[model.top_index()])].painted
        }
    }
}

/// How far past the typed line at `now` the view may move to show it. The list
/// moves by the heights it knows. The drawing at the place measured the lines
/// down to `MEASURED_BELOW_VIEW`; a line further down counts with a mean of
/// measured heights, so with at most `TALLEST_LINE`, and the view goes too far
/// by the difference. Up to a typed line above the place, only the end of the
/// list can hold the view back.
fn past_the_typed_line(pic: &Picture, model: &Model, now: usize, heights: &Heights) -> f32 {
    let height = |i: usize| {
        let h = heights[&height_class(model.lines[i])];
        h.painted + h.below
    };
    let top = model.top_index();
    if now <= top {
        let ends_with_the_list = pic.rows.last().is_some_and(|r| {
            Some(&r.line) == model.lines.last()
                && (r.bottom + heights[&height_class(r.line)].below - pic.view_bottom).abs() <= 1.0
        });
        return if ends_with_the_list { f32::MAX } else { 0.0 };
    }
    let new_top = *pic
        .starts_in(&model.lines)
        .first()
        .expect("the typed line is painted");
    let measured_to = pic.view_bottom + MEASURED_BELOW_VIEW;
    let mut starts = top_line_ends_at_its_place(pic, model, heights)
        + heights[&height_class(model.lines[top])].below;
    let mut permitted = 0.0;
    for i in top + 1..=now {
        if i >= new_top && starts >= measured_to - EPS {
            permitted += TALLEST_LINE - height(i);
        }
        starts += height(i);
    }
    permitted
}

/// Whether the line at `ix` is wholly in a view that keeps the model's place.
fn in_view_at_its_place(pic: &Picture, model: &Model, ix: usize, heights: &Heights) -> bool {
    let top = model.top_index();
    let height = |i: usize| heights[&height_class(model.lines[i])];
    let top_line_ends = top_line_ends_at_its_place(pic, model, heights);
    let top_line_whole = top_line_ends - height(top).painted >= pic.view_top - EPS;
    let ends = top_line_ends
        + height(top).below
        + (top + 1..=ix)
            .map(|i| height(i).painted + height(i).below)
            .sum::<f32>();
    (ix > top || ix == top && top_line_whole) && ends <= pic.view_bottom + EPS
}

/// The typed line, if it was wholly in view before a change, is wholly in view
/// after it. The view keeps its place unless that pushes the typed line out;
/// then it moves until the typed line is at the edge it crossed: the lower
/// edge, or the upper one for a typed line now above the place. Beyond that it
/// moves only as `past_the_typed_line` permits. A typed line out of view before
/// stays out.
/// `before` is `None` when a command came between the change and its
/// drawing: then the typed line either leaves the place alone or is at
/// that edge. Whether the typed line was in view before.
fn keep_typed_line(
    before: Option<(&Picture, &[Line])>,
    after: &Picture,
    model: &mut Model,
    heights: &Heights,
) -> Result<bool, String> {
    let Some(typed) = model.typed else {
        return Ok(false);
    };
    let key = (typed, 0);
    let Some(now) = model.index_of(key) else {
        return Ok(false);
    };
    match before {
        Some((pic, lines)) => {
            let was = keys(lines)
                .iter()
                .position(|&k| k == key)
                .and_then(|i| painted_at(pic, lines, i))
                .is_some_and(|r| wholly_in_view(pic, &r, heights));
            if !was {
                return Ok(false);
            }
        }
        None => {
            if check_picture(after, model, heights).is_ok() {
                return Ok(false);
            }
        }
    }
    let row = painted_at(after, &model.lines, now)
        .filter(|r| wholly_in_view(after, r, heights))
        .ok_or_else(|| {
            format!(
                "the typed line {typed} is not wholly in view: {}",
                after.describe()
            )
        })?;
    if check_picture(after, model, heights).is_ok() {
        return Ok(true);
    }
    if in_view_at_its_place(after, model, now, heights) {
        let e = format!(
            "the view left its place {:?}, where it shows the typed line {typed}: {}",
            model.place,
            after.describe()
        );
        return Err(e);
    }
    let beyond = if now <= model.top_index() {
        row.y - after.view_top
    } else {
        after.view_bottom - (row.bottom + heights[&height_class(typed)].below)
    };
    let permitted = past_the_typed_line(after, model, now, heights);
    if beyond > permitted + EPS {
        let e = format!(
            "the view left its place {:?}, but moved {beyond:.1} beyond the typed line {typed}, \
             permitted {permitted:.1}: {}",
            model.place,
            after.describe()
        );
        return Err(e);
    }
    model.place = observed_place(after, model, heights)?;
    Ok(true)
}

/// A wheel step down never brings the top back above where it was.
fn wheel_moved_forward(
    before: &Picture,
    after: &Picture,
    model: &Model,
    dy: f32,
) -> Result<(), String> {
    if dy >= 0.0 {
        return Ok(());
    }
    let (Some(&b), Some(&a)) = (
        before.starts_in(&model.lines).first(),
        after.starts_in(&model.lines).first(),
    ) else {
        return Ok(());
    };
    if a < b || (a == b && after.rows[0].bottom > before.rows[0].bottom + EPS) {
        return Err(format!(
            "a wheel step down pulled the view back: before {}, after {}",
            before.describe(),
            after.describe()
        ));
    }
    Ok(())
}

/// The model's place against the painted picture.
fn check(rig: &Rig, model: &Model, heights: &Heights) -> Result<(), String> {
    check_picture(&picture(&rig.bounds), model, heights).map(|_| ())
}

fn same_lines_painted(a: &Picture, b: &Picture) -> bool {
    a.rows
        .iter()
        .map(|r| (r.line, r.y, r.bottom))
        .eq(b.rows.iter().map(|r| (r.line, r.y, r.bottom)))
}

/// A list that fits into the view stands at its start.
fn shows_the_whole_list(pic: &Picture, model: &Model, heights: &Heights) -> bool {
    pic.rows.len() == model.lines.len()
        && pic
            .rows
            .first()
            .is_some_and(|r| at_offset_zero(pic, *r, heights))
        && pic
            .rows
            .last()
            .is_some_and(|r| wholly_in_view(pic, r, heights))
}

/// Whether the view shows the model's place; `false` when the list ends too
/// early for it and fills the view from its end.
fn check_picture(pic: &Picture, model: &Model, heights: &Heights) -> Result<bool, String> {
    if model.lines.is_empty() {
        return if pic.rows.is_empty() {
            Ok(true)
        } else {
            Err(format!("an empty list paints lines: {}", pic.describe()))
        };
    }
    let starts = pic.starts_in(&model.lines);
    if starts.is_empty() {
        return Err(format!(
            "the painted lines are no run of the model's lines (place {:?}): {}",
            model.place,
            pic.describe()
        ));
    }
    let first = pic.rows[0];
    let expected = model.top_index();
    let ok = match model.place {
        Place::Start | Place::LineAtTop { .. } => {
            starts.contains(&expected) && at_offset_zero(pic, first, heights)
        }
        // Only the empty space below the top line's box is in view.
        Place::Line { bottom, .. } if bottom <= pic.view_top + EPS => {
            let below = heights[&height_class(model.lines[expected])].below;
            starts.contains(&(expected + 1)) && (first.y - (bottom + below)).abs() <= EPS
        }
        Place::Line { bottom, .. } => {
            starts.contains(&expected) && (first.bottom - bottom).abs() <= EPS
        }
    };
    if ok {
        return Ok(true);
    }
    let last = *model.lines.last().expect("not empty");
    let last_painted = pic.rows.last().expect("rows are painted");
    // A box is cut at the edge of the view, so a last line of less than its
    // full height runs on below the view.
    let last_is_whole = pic.rows.len() == 1
        || ((last_painted.bottom - last_painted.y) - heights[&height_class(last)].painted).abs()
            <= EPS;
    // A line of which only the empty space is in view paints no box.
    let above_first = usize::from(first.y > pic.view_top + EPS);
    // The end of the list can only hold the view above the place.
    let beyond_place = starts.contains(&expected)
        && match model.place {
            Place::Line { bottom, .. } => first.bottom < bottom - EPS,
            Place::Start | Place::LineAtTop { .. } => {
                first.bottom - first.y < heights[&height_class(first.line)].painted - EPS
            }
        };
    let filled_from_end = last_painted.line == last
        && !beyond_place
        && last_is_whole
        && starts
            .iter()
            .any(|&s| s + pic.rows.len() == model.lines.len())
        && (last_painted.bottom + heights[&height_class(last)].below - pic.view_bottom).abs()
            <= 1.0
        && starts.iter().all(|&s| s <= expected + above_first);
    if filled_from_end {
        return Ok(false);
    }
    Err(format!(
        "expected {:?} (line {} of {}) at the top, painted: {}",
        model.place,
        expected,
        model.lines.len(),
        pic.describe()
    ))
}

// ── Fixed cases ────────────────────────────────────────────────────────

/// Moves the view to the middle of 60 lines.
const WHEEL_TO_MIDDLE: f32 = -900.0;

fn fixed_case(n: u32) -> (&'static str, Layout, Vec<Line>, Vec<Step>) {
    use Change::*;
    use Step::*;
    let sixty = lines(0..60);
    if n == 29 {
        return (
            "29 tree at the start, typing, then lines put in, a fold and an unfold and a reorder in one batch",
            Layout::Tree,
            sixty,
            vec![
                TypeInLastWholeLine,
                Held(vec![
                    Drawn(DrawnChange::ReplaceMore {
                        at: 64,
                        n: 3,
                        dup: false,
                    }),
                    Drawn(DrawnChange::FoldToggle),
                    Drawn(DrawnChange::FoldToggle),
                    Drawn(DrawnChange::ReplaceReorder {
                        seed: 546964862765643282,
                    }),
                ]),
            ],
        );
    }
    if n == 42 {
        return (
            "42 moved, so few lines are left that all fit into the view, then the others again",
            Layout::List,
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                Write(Replace((15..22).collect())),
                Write(Replace(sixty)),
            ],
        );
    }
    if n == 46 {
        return (
            "46 tree near its end, the top line removed, the view a few pixels short of its place",
            Layout::Tree,
            sixty,
            vec![
                Wheel(-1411.0),
                Write(Drawn(DrawnChange::InsertAtTopLine { dup: false })),
                Write(Drawn(DrawnChange::InsertAtTopLine { dup: false })),
                Wheel(-727.0),
                Write(Drawn(DrawnChange::RemoveTopLine)),
                Held(vec![
                    Drawn(DrawnChange::ReplaceFewer { at: 105, n: 1 }),
                    Drawn(DrawnChange::ReplaceFewer { at: 112, n: 3 }),
                    Drawn(DrawnChange::ReplaceMore {
                        at: 30,
                        n: 2,
                        dup: false,
                    }),
                ]),
                Write(Drawn(DrawnChange::ReplaceSameNumber { at: 205, dup: true })),
            ],
        );
    }
    if n == 45 {
        return (
            "45 lines put in below and taken out above, then a jump down",
            Layout::List,
            sixty,
            vec![
                Wheel(-503.0),
                HeldThenScrollToTop(vec![
                    Drawn(DrawnChange::ReplaceMore {
                        at: 189,
                        n: 2,
                        dup: false,
                    }),
                    Drawn(DrawnChange::ReplaceFewer { at: 17, n: 2 }),
                ]),
                Jump(55),
            ],
        );
    }
    if n == 43 {
        return (
            "43 tree, a jump to the last line, then one line fewer above",
            Layout::Tree,
            sixty,
            vec![
                Wheel(-485.0),
                HeldThenScrollToTop(vec![
                    Drawn(DrawnChange::Push { dup: false }),
                    Drawn(DrawnChange::InsertAtTopLine { dup: false }),
                ]),
                Jump(60),
                Held(vec![
                    Drawn(DrawnChange::ReplaceFewer { at: 25, n: 1 }),
                    Drawn(DrawnChange::FoldToggle),
                    Drawn(DrawnChange::FoldToggle),
                ]),
            ],
        );
    }
    if n == 44 {
        return (
            "44 typing in the last line, the top line removed, each line goes to the end",
            Layout::List,
            sixty,
            vec![
                Wheel(-437.0),
                Jump(59),
                TypeInLastWholeLine,
                Held(vec![
                    Drawn(DrawnChange::InsertAt {
                        at: 174,
                        dup: false,
                    }),
                    Drawn(DrawnChange::RemoveTopLine),
                ]),
                TypeInFirstLine,
                EachLineToTheEnd,
            ],
        );
    }
    if (39..=41).contains(&n) {
        // The top line goes to the end, where the view has no room to show it
        // at the top; the person scrolls; then room comes.
        let (name, scroll) = if n == 39 {
            (
                "39 the top line at the end, a wheel step up and back in one frame, lines come below",
                WheelAwayAndBack(200.0),
            )
        } else if n == 40 {
            (
                "40 the top line at the end, a jump up, lines come below",
                Jump(5),
            )
        } else {
            (
                "41 the top line at the end, a scroll to the top, lines come below",
                ScrollToTop,
            )
        };
        let turned: Vec<Line> = (18..60).chain(0..18).collect();
        return (
            name,
            Layout::List,
            sixty,
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                Write(Replace(turned.clone())),
                scroll,
                Write(Replace(turned.into_iter().chain(100..140).collect())),
            ],
        );
    }
    if n == 36 {
        return (
            "36 tree, only the empty space of the top line in view, each line goes to the end",
            Layout::Tree,
            sixty,
            vec![
                Wheel(-1489.0),
                Held(vec![
                    Drawn(DrawnChange::FoldToggle),
                    Drawn(DrawnChange::FoldToggle),
                    Drawn(DrawnChange::InsertBelowTopLine { dup: false }),
                ]),
                EachLineToTheEnd,
            ],
        );
    }
    if n == 37 {
        return (
            "37 tree at its end after a reorder, scrolled up and to the end again, each line goes to the end",
            Layout::Tree,
            sixty,
            vec![
                Wheel(-842.0),
                Held(vec![
                    Drawn(DrawnChange::ReplaceReorder {
                        seed: 16158576999138267874,
                    }),
                    Drawn(DrawnChange::RemoveTopLine),
                ]),
                Wheel(54.0),
                Wheel(-533.0),
                EachLineToTheEnd,
            ],
        );
    }
    if n == 38 {
        return (
            "38 typing in the first line, each line goes to the end, then a reorder in one batch",
            Layout::List,
            sixty,
            vec![
                Wheel(-183.0),
                Held(vec![
                    Drawn(DrawnChange::Pop),
                    Drawn(DrawnChange::ReplaceMore {
                        at: 49,
                        n: 3,
                        dup: false,
                    }),
                    Drawn(DrawnChange::ReplaceReorder {
                        seed: 5772710584944692515,
                    }),
                ]),
                TypeInFirstLine,
                EachLineToTheEnd,
                Write(Drawn(DrawnChange::Pop)),
                Held(vec![
                    Drawn(DrawnChange::Push { dup: false }),
                    Drawn(DrawnChange::ReplaceReorder {
                        seed: 11171251414317475232,
                    }),
                    Drawn(DrawnChange::InsertBelowTopLine { dup: false }),
                    Drawn(DrawnChange::ReplaceFewer { at: 251, n: 1 }),
                ]),
            ],
        );
    }
    if n == 35 {
        return (
            "35 the top line goes to the end, the person scrolls up, one line above",
            Layout::List,
            sixty,
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                Write(Replace((18..60).chain(0..18).collect())),
                Wheel(200.0),
                Write(InsertAt(0, 100)),
            ],
        );
    }
    if n == 33 || n == 34 {
        let (name, layout) = if n == 33 {
            (
                "33 each line goes to the end, a drawing after each",
                Layout::List,
            )
        } else {
            (
                "34 tree, each line goes to the end, a drawing after each",
                Layout::Tree,
            )
        };
        return (
            name,
            layout,
            sixty,
            vec![Wheel(WHEEL_TO_MIDDLE), EachLineToTheEnd],
        );
    }
    if n == 31 {
        return (
            "31 tree, an unfold, a reorder and the top line removed in one batch",
            Layout::Tree,
            sixty,
            vec![
                Write(Drawn(DrawnChange::InsertAtTopLine { dup: false })),
                Held(vec![
                    Drawn(DrawnChange::Pop),
                    Drawn(DrawnChange::FoldToggle),
                ]),
                Jump(52),
                Jump(35),
                Held(vec![
                    Drawn(DrawnChange::InsertAtTopLine { dup: false }),
                    Drawn(DrawnChange::FoldToggle),
                    Drawn(DrawnChange::ReplaceReorder {
                        seed: 7592668094474905152,
                    }),
                    Drawn(DrawnChange::RemoveTopLine),
                ]),
            ],
        );
    }
    if n == 32 {
        return (
            "32 tree at the start, typing, then a reorder",
            Layout::Tree,
            sixty,
            vec![
                TypeInLastWholeLine,
                Write(Drawn(DrawnChange::ReplaceReorder {
                    seed: 6025094679777503269,
                })),
            ],
        );
    }
    if n == 30 {
        return (
            "30 tree, typing, a line put in at the top line, then a fold",
            Layout::Tree,
            sixty,
            vec![
                TypeInLastWholeLine,
                Write(Drawn(DrawnChange::InsertAtTopLine { dup: false })),
                Held(vec![
                    Drawn(DrawnChange::FoldToggle),
                    Drawn(DrawnChange::ReplaceMore {
                        at: 0,
                        n: 1,
                        dup: false,
                    }),
                ]),
            ],
        );
    }
    if n == 26 {
        return (
            "26 tree, the top line removed under the empty space of a cut line",
            Layout::Tree,
            sixty,
            vec![Wheel(-26.0), Write(Drawn(DrawnChange::RemoveTopLine))],
        );
    }
    if n == 27 {
        return (
            "27 a reorder puts the typed line above the place",
            Layout::List,
            sixty,
            vec![
                Wheel(-214.0),
                Held(vec![
                    Drawn(DrawnChange::ReplaceFewer { at: 13, n: 2 }),
                    Drawn(DrawnChange::RemoveAt { at: 127 }),
                ]),
                TypeInLastWholeLine,
                Write(Drawn(DrawnChange::InsertAt {
                    at: 183,
                    dup: false,
                })),
                Held(vec![
                    Drawn(DrawnChange::InsertAtTopLine { dup: false }),
                    Drawn(DrawnChange::Push { dup: false }),
                    Drawn(DrawnChange::Push { dup: false }),
                    Drawn(DrawnChange::Push { dup: true }),
                ]),
                Write(Drawn(DrawnChange::ReplaceReorder {
                    seed: 10262217227713934071,
                })),
            ],
        );
    }
    if n == 28 {
        return (
            "28 tree, typing, then a line put in and the lines reordered in one batch",
            Layout::Tree,
            sixty,
            vec![
                Wheel(-692.0),
                TypeInLastWholeLine,
                Held(vec![
                    Drawn(DrawnChange::InsertAt { at: 0, dup: false }),
                    Drawn(DrawnChange::ReplaceReorder {
                        seed: 1069705162607893577,
                    }),
                ]),
            ],
        );
    }
    if n == 23 {
        return (
            "23 typing in the first line, the lines reordered",
            Layout::List,
            sixty,
            vec![
                TypeInFirstLine,
                Write(Drawn(DrawnChange::ReplaceReorder {
                    seed: 6533076125202266213,
                })),
            ],
        );
    }
    if n == 24 {
        return (
            "24 tree reordered, then folds and a removal in one batch",
            Layout::Tree,
            sixty,
            vec![
                Wheel(-777.0),
                Write(Drawn(DrawnChange::ReplaceReorder {
                    seed: 7253421397513641112,
                })),
                Held(vec![
                    Drawn(DrawnChange::InsertBelowTopLine { dup: false }),
                    Drawn(DrawnChange::FoldToggle),
                    Drawn(DrawnChange::ReplaceFewer { at: 88, n: 1 }),
                    Drawn(DrawnChange::FoldToggle),
                    Drawn(DrawnChange::FoldToggle),
                ]),
                Write(Drawn(DrawnChange::FoldToggle)),
            ],
        );
    }
    if n == 21 {
        return (
            "21 tree moved into the fold block, the lines reordered",
            Layout::Tree,
            sixty,
            vec![
                Wheel(-819.0),
                Write(Drawn(DrawnChange::ReplaceReorder {
                    seed: 4706744910052425161,
                })),
            ],
        );
    }
    if n == 22 {
        return (
            "22 tree typing, an unfold above with a scroll to the top",
            Layout::Tree,
            sixty,
            vec![
                Wheel(-215.0),
                HeldThenScrollToTop(vec![Drawn(DrawnChange::FoldToggle)]),
                TypeInLastWholeLine,
                HeldThenScrollToTop(vec![Drawn(DrawnChange::FoldToggle)]),
            ],
        );
    }
    if n == 6 {
        return (
            "6 moved, a fold and an unfold above",
            Layout::Tree,
            sixty,
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                Write(Fold(true)),
                Write(Fold(false)),
            ],
        );
    }
    let (name, first, steps) = match n {
        1 => ("1 empty, Replace 60", vec![], vec![Write(Replace(sixty))]),
        2 => (
            "2 empty, 60 InsertAt at the front",
            vec![],
            vec![Held((0..60).rev().map(|i| InsertAt(0, i)).collect())],
        ),
        3 => (
            "3 empty, 60 Push",
            vec![],
            vec![Held((0..60).map(Push).collect())],
        ),
        4 => (
            "4 scroll_to_top, 5 above",
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                ScrollToTop,
                Held((100..105).map(|l| InsertAt(0, l)).collect()),
            ],
        ),
        5 => (
            "5 moved, Replace one more above",
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                Write(Replace(std::iter::once(100).chain(0..60).collect())),
            ],
        ),
        7 => (
            "7 moved, Replace in another order",
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                Write(Replace((0..60).rev().collect())),
            ],
        ),
        8 => (
            "8 moved, the top line taken out",
            sixty.clone(),
            vec![Wheel(WHEEL_TO_MIDDLE), Write(RemoveTopLine)],
        ),
        9 => (
            "9 at the end, one line below",
            sixty.clone(),
            vec![Wheel(-100_000.0), Write(Push(100))],
        ),
        10 => (
            "10 moved, Clear, 60 new",
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                Write(Clear),
                Write(Replace(lines(200..260))),
            ],
        ),
        11 => (
            "11 jump to 40, 5 above",
            sixty.clone(),
            vec![Jump(40), Held((100..105).map(|l| InsertAt(0, l)).collect())],
        ),
        13 => (
            "13 moved, an agent adds above, below and at the top line",
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                Write(Replace([0, 100].into_iter().chain(1..60).collect())),
                Write(Replace(
                    [0, 100].into_iter().chain(1..60).chain([101]).collect(),
                )),
                Write(ReplaceAddAtTopLine(102)),
            ],
        ),
        14 => (
            "14 moved, the window gets lower",
            sixty.clone(),
            vec![Wheel(WHEEL_TO_MIDDLE), Resize(VIEW_W, VIEW_H - 100.0)],
        ),
        15 => (
            "15 a change between two wheel steps",
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE / 2.0),
                Write(Replace(std::iter::once(100).chain(0..60).collect())),
                Wheel(WHEEL_TO_MIDDLE / 2.0),
            ],
        ),
        16 => (
            "16 typing near the lower edge, lines put in above the typed line",
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                TypeInLastWholeLine,
                Held(vec![
                    InsertBelowTopLine(100),
                    InsertBelowTopLine(101),
                    InsertBelowTopLine(102),
                ]),
            ],
        ),
        17 => (
            "17 the typed line scrolled out above, lines put in above the top",
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                TypeInFirstLine,
                Wheel(-400.0),
                Held(vec![
                    InsertBelowTopLine(100),
                    InsertAtTopLine(101),
                    InsertBelowTopLine(102),
                ]),
            ],
        ),
        12 => (
            "12 moved, 5 above, scroll_to_top before the drawing",
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                HeldThenScrollToTop((100..105).map(|l| InsertAt(0, l)).collect()),
            ],
        ),
        18 => (
            "18 typing, lines put in above the typed line, a scroll before the next drawing",
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                TypeInLastWholeLine,
                HeldThenScrollUpAfterItsDrawing(
                    vec![
                        InsertBelowTopLine(100),
                        InsertBelowTopLine(101),
                        InsertBelowTopLine(102),
                    ],
                    100.0,
                ),
            ],
        ),
        19 => (
            "19 typing, the typed line grows taller than the view",
            sixty.clone(),
            vec![
                Wheel(WHEEL_TO_MIDDLE),
                TypeInLastWholeLine,
                TypedLineGrowsTall(100),
            ],
        ),
        20 => (
            "20 a jump up after a reorder",
            sixty.clone(),
            vec![
                Jump(59),
                Held(vec![
                    Drawn(DrawnChange::ReplaceSameNumber {
                        at: 180,
                        dup: false,
                    }),
                    Drawn(DrawnChange::ReplaceReorder {
                        seed: 9658277174747689316,
                    }),
                ]),
                Jump(0),
            ],
        ),
        25 => (
            "25 a reorder with one line more, then a jump to the last line",
            sixty.clone(),
            vec![
                Held(vec![
                    Drawn(DrawnChange::ReplaceMore {
                        at: 180,
                        n: 1,
                        dup: false,
                    }),
                    Drawn(DrawnChange::ReplaceReorder {
                        seed: 9658277174747689316,
                    }),
                ]),
                Jump(60),
            ],
        ),
        47 => (
            "47 the top line goes, and the next line has the id of a line further down",
            sixty.clone(),
            vec![
                Wheel(-429.0),
                Wheel(13.0),
                Write(Drawn(DrawnChange::InsertBelowTopLine { dup: true })),
                Write(RemoveTopLine),
            ],
        ),
        48 => (
            "48 a line gets another id in place, then a jump to it",
            sixty.clone(),
            vec![Write(UpdateAt(20, 100)), Jump(20)],
        ),
        49 => (
            "49 jumps down, each after a line put in above the view",
            sixty.clone(),
            (0..4)
                .flat_map(|n| {
                    [
                        ScrollToTop,
                        Wheel(WHEEL_TO_MIDDLE),
                        Write(InsertAt(0, 100 + n)),
                        Jump(55),
                    ]
                })
                .collect(),
        ),
        50 => (
            "50 typing, a new order puts the typed line behind many lines that were not measured",
            sixty.clone(),
            vec![
                TypeInLastWholeLine,
                HeldThenScrollToTop(vec![Replace(vec![
                    0, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 11, 12, 13, 14, 15, 16, 17, 18, 19, 20, 21,
                    22, 23, 24, 25, 26, 27, 102, 101, 100, 28, 29, 30, 31, 32, 33, 34, 35, 36, 37,
                    38, 39, 40, 41, 42, 43, 44, 45, 46, 47, 48, 49, 50, 51, 52, 53, 54, 55, 56, 57,
                    58, 59,
                ])]),
                Held(vec![
                    RemoveAt(0),
                    Replace(vec![
                        17, 32, 58, 33, 8, 30, 4, 14, 34, 54, 53, 55, 38, 40, 2, 5, 52, 56, 23,
                        100, 22, 16, 50, 29, 47, 15, 31, 36, 10, 44, 42, 11, 7, 46, 13, 21, 43, 3,
                        12, 57, 18, 27, 37, 41, 24, 20, 6, 1, 59, 19, 102, 48, 101, 26, 28, 39, 35,
                        51, 25, 49, 9, 45,
                    ]),
                    UpdateAt(9, 103),
                ]),
            ],
        ),
        51 => (
            "51 typing, two batches, the second puts the typed line behind lines that were not measured",
            sixty.clone(),
            vec![
                TypeInLastWholeLine,
                Held(vec![InsertAt(0, 100)]),
                Held(vec![
                    Replace(vec![
                        1, 18, 50, 6, 2, 45, 32, 27, 54, 5, 22, 21, 40, 59, 39, 11, 17, 51, 34, 28,
                        48, 53, 56, 52, 38, 44, 58, 23, 4, 100, 8, 20, 47, 26, 25, 10, 31, 49, 24,
                        3, 57, 43, 37, 16, 41, 15, 7, 13, 9, 46, 12, 14, 42, 30, 33, 55, 19, 36,
                        35, 29, 0,
                    ]),
                    RemoveAt(11),
                    Replace(vec![
                        1, 18, 50, 6, 101, 45, 32, 27, 54, 5, 22, 40, 59, 39, 11, 17, 51, 34, 28,
                        48, 53, 56, 52, 38, 44, 58, 23, 4, 100, 8, 20, 47, 26, 25, 10, 31, 49, 24,
                        3, 57, 43, 37, 16, 41, 15, 7, 13, 9, 46, 12, 14, 42, 30, 33, 55, 19, 36,
                        35, 29, 0,
                    ]),
                    InsertAt(0, 102),
                    RemoveAt(0),
                ]),
            ],
        ),
        52 => (
            "52 typing in the first line, a new order puts it behind lines that were not measured",
            sixty.clone(),
            vec![
                Held(vec![
                    Replace(vec![
                        48, 17, 52, 54, 0, 25, 2, 1, 30, 6, 34, 40, 43, 23, 36, 10, 56, 57, 24, 27,
                        46, 41, 16, 9, 21, 49, 50, 5, 18, 13, 58, 38, 12, 20, 45, 37, 47, 39, 31,
                        15, 59, 42, 11, 22, 55, 7, 32, 26, 4, 51, 33, 14, 8, 28, 35, 53, 44, 19,
                        29, 3,
                    ]),
                    Push(100),
                    InsertAt(0, 101),
                    InsertAt(38, 102),
                ]),
                TypeInFirstLine,
                Write(InsertAt(0, 103)),
                Write(Replace(vec![
                    26, 21, 50, 20, 4, 31, 103, 15, 7, 5, 56, 53, 24, 52, 29, 11, 8, 18, 17, 35,
                    37, 19, 45, 38, 40, 46, 28, 9, 55, 41, 1, 30, 49, 16, 3, 2, 0, 22, 6, 27, 10,
                    42, 51, 34, 14, 48, 12, 36, 33, 43, 47, 59, 13, 58, 54, 57, 39, 101, 44, 102,
                    32, 100, 23, 25,
                ])),
            ],
        ),
        _ => panic!("no fixed case {n}"),
    };
    (name, Layout::List, first, steps)
}

const FIXED_CASES: u32 = 52;

// ── Drawn cases ────────────────────────────────────────────────────────

fn dup() -> impl Strategy<Value = bool> {
    prop::bool::weighted(0.15)
}

fn drawn_change(fold_weight: u32) -> impl Strategy<Value = DrawnChange> {
    use DrawnChange as D;
    prop_oneof![
        1 => (any::<u8>(), 1u8..4, dup()).prop_map(|(at, n, dup)| D::ReplaceMore { at, n, dup }),
        1 => (any::<u8>(), 1u8..4).prop_map(|(at, n)| D::ReplaceFewer { at, n }),
        1 => (any::<u8>(), dup()).prop_map(|(at, dup)| D::ReplaceSameNumber { at, dup }),
        1 => any::<u64>().prop_map(|seed| D::ReplaceReorder { seed }),
        1 => (any::<u8>(), dup()).prop_map(|(at, dup)| D::InsertAt { at, dup }),
        1 => any::<u8>().prop_map(|at| D::RemoveAt { at }),
        1 => (any::<u8>(), dup()).prop_map(|(at, dup)| D::UpdateAt { at, dup }),
        1 => dup().prop_map(|dup| D::Push { dup }),
        1 => Just(D::Pop),
        1 => Just(D::Clear),
        1 => (any::<u8>(), any::<u8>()).prop_map(|(from, to)| D::Move { from, to }),
        fold_weight => Just(D::FoldToggle),
        1 => Just(D::RemoveTopLine),
        1 => dup().prop_map(|dup| D::InsertAtTopLine { dup }),
        1 => dup().prop_map(|dup| D::InsertBelowTopLine { dup }),
    ]
}

fn drawn_step(fold_weight: u32) -> impl Strategy<Value = Step> {
    let change = move || drawn_change(fold_weight).prop_map(Change::Drawn);
    prop_oneof![
        4 => change().prop_map(Step::Write),
        3 => prop::collection::vec(change(), 2..6).prop_map(Step::Held),
        1 => prop::collection::vec(change(), 1..4).prop_map(Step::HeldThenScrollToTop),
        3 => (-1500i32..600).prop_map(|dy| Step::Wheel(dy as f32)),
        1 => (-600i32..600).prop_map(|dy| Step::WheelAwayAndBack(dy as f32)),
        1 => Just(Step::ScrollToTop),
        1 => Just(Step::EachLineToTheEnd),
        1 => (0usize..80).prop_map(Step::Jump),
        1 => Just(Step::TypeInLastWholeLine),
        1 => Just(Step::TypeInFirstLine),
    ]
}

/// Lists start empty, with a few lines that do not fill the view, or with
/// many; a tree starts with its fold block, so it can fold.
fn drawn_case() -> impl Strategy<Value = (Layout, Vec<Line>, Vec<Step>)> {
    let list = (
        prop_oneof![Just(0u32), Just(5), Just(60)],
        prop::collection::vec(drawn_step(1), 1..10),
    )
        .prop_map(|(n, steps)| (Layout::List, lines(0..n), steps));
    let tree = prop::collection::vec(drawn_step(5), 1..10)
        .prop_map(|steps| (Layout::Tree, lines(0..60), steps));
    // Half of the cases start moved, so that changes while moved are common.
    (prop_oneof![list, tree], prop::option::of(-1500i32..-100)).prop_map(
        |((layout, first, mut steps), wheel)| {
            if let Some(dy) = wheel {
                steps.insert(0, Step::Wheel(dy as f32));
            }
            (layout, first, steps)
        },
    )
}

/// The fixed cases, then the drawn ones, through the same oracle.
#[gpui::test]
fn lines_keep_their_place(cx: &mut TestAppContext) {
    let heights: HashMap<Layout, Heights> = [Layout::List, Layout::Tree]
        .into_iter()
        .map(|l| (l, learn_heights(cx, l)))
        .collect();
    let mut fixed_kinds = Kinds::new();
    for n in 1..=FIXED_CASES {
        let (name, layout, first, steps) = fixed_case(n);
        if let Err(e) = run_case(
            cx,
            name,
            layout,
            &first,
            &steps,
            &heights[&layout],
            &mut fixed_kinds,
        ) {
            panic!("{e}");
        }
    }
    judge_missed_jumps("fixed cases", &fixed_kinds);
    let kinds = RefCell::new(Kinds::new());
    let cx = RefCell::new(cx);
    let seed = std::env::var("PROPTEST_RNG_SEED").map_or_else(
        |_| {
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .expect("clock after 1970")
                .as_nanos() as u64
        },
        |s| s.parse().expect("PROPTEST_RNG_SEED is a number"),
    );
    eprintln!("drawn cases: seed {seed} (PROPTEST_RNG_SEED={seed} replays them)");
    let mut runner = TestRunner::new(Config {
        cases: cases_or("PROPTEST_CASES", 40),
        max_shrink_iters: 32,
        rng_seed: RngSeed::Fixed(seed),
        ..Config::default()
    });
    let result = runner.run(&drawn_case(), |(layout, first, steps)| {
        run_case(
            &mut cx.borrow_mut(),
            "drawn",
            layout,
            &first,
            &steps,
            &heights[&layout],
            &mut kinds.borrow_mut(),
        )
        .map_err(TestCaseError::fail)
    });
    if let Err(e) = result {
        panic!("a drawn case failed (shrunk): {e}");
    }
    let kinds = kinds.into_inner();
    eprintln!("kinds of the drawn cases: {kinds:?}");
    judge_missed_jumps("drawn cases", &kinds);
    let missing: Vec<&str> = KINDS
        .into_iter()
        .filter(|k| kinds.get(k).copied().unwrap_or(0) == 0)
        .collect();
    assert!(
        missing.is_empty(),
        "kinds that no drawn case met: {missing:?}"
    );
}

/// One example and no property: it is one number of one path.
#[gpui::test]
fn a_long_list_compares_its_lines_only_when_they_change(cx: &mut TestAppContext) {
    let many = lines(0..2000);
    let view = Arc::new(ReactiveView::new_static_with_layout(
        Vec::new(),
        layout_variant(Layout::List),
    ));
    let mut rig = Rig::open(cx, view, Layout::List, &many);
    let list = rig.view.stable_cache_key();
    let middle = point(px(VIEW_W / 2.0), px(VIEW_H / 2.0));
    simulate_wheel_at(rig.vcx, middle, px(WHEEL_TO_MIDDLE));
    rig.settle();
    let before = bridge_hold::line_comparisons(list);
    rig.write(&Change::Replace(many.clone()));
    rig.settle();
    let replace = bridge_hold::line_comparisons(list) - before;
    eprintln!(
        "comparisons: a Replace with the same 2000 lines: {replace} comparisons, {} rows with \
         recorded bounds after it",
        picture(&rig.bounds).rows.len()
    );
    assert_eq!(
        replace,
        many.len(),
        "a Replace with the same lines compares each line once and looks none up"
    );
    let before = bridge_hold::line_comparisons(list);
    simulate_wheel_at(rig.vcx, middle, px(-200.0));
    rig.settle();
    assert_eq!(
        bridge_hold::line_comparisons(list) - before,
        0,
        "a wheel step compares no lines"
    );
    rig.close();
}
