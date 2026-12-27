//! A list keeps its place when lines arrive, go or are delivered anew.
//!
//! The real `ReactiveShell` in a test window, fed through the public `items`
//! of a `ReactiveView`. The oracle is a plain model of the visible lines and
//! of the place ("at the start", or "this line at the top with its lower edge
//! at this y"); it is judged only by painted positions from `BoundsRegistry`.
//!
//! The test window draws after each change, so "many changes between two
//! drawings" comes only through the list hold of `bridge_hold`.

use std::collections::HashMap;
use std::sync::Arc;

use gpui::Entity;
use gpui::TestAppContext;
use gpui::VisualTestContext;
use gpui::point;
use gpui::px;
use gpui::size;
use holon_api::Value;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::reactive_view::ReactiveView;
use holon_frontend::reactive_view_model::CollectionVariant;
use holon_frontend::reactive_view_model::ReactiveViewModel;
use holon_gpui::bridge_hold;
use holon_gpui::geometry::BoundsRegistry;
use support::ReactiveFixtureView;
use support::simulate_wheel_at;

use crate::support;

const VIEW_W: f32 = 600.0;
const VIEW_H: f32 = 400.0;
const EPS: f32 = 0.5;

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
    let content = std::iter::once(format!("line {line}"))
        .chain((0..height_class(line)).map(|k| format!("more {k}")))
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
    /// The line is the first one in the view and its lower edge is at `bottom`.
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
    /// The same, delivered as a `Replace` of the whole list.
    ReplaceAddAtTopLine(Line),
    RemoveAt(usize),
    RemoveTopLine,
    Push(Line),
    Pop,
    Clear,
    Move(usize, usize),
}

#[derive(Clone, Debug)]
enum Step {
    Write(Change),
    /// Changes applied in one window update, with no drawing between them.
    Held(Vec<Change>),
    Wheel(f32),
    ScrollToTop,
    /// Bring this line (index in the model's order) into the view.
    Jump(usize),
    Resize(f32, f32),
}

struct Model {
    lines: Vec<Line>,
    place: Place,
}

impl Model {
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

    fn resolve(&self, change: &Change) -> Change {
        match change {
            Change::InsertAtTopLine(l) => Change::InsertAt(self.top_index(), *l),
            Change::RemoveTopLine => Change::RemoveAt(self.top_index()),
            Change::ReplaceAddAtTopLine(l) => {
                let mut v = self.lines.clone();
                v.insert(self.top_index(), *l);
                Change::Replace(v)
            }
            other => other.clone(),
        }
    }

    /// C1 to C3: the place after `change`, which is resolved.
    fn apply(&mut self, change: &Change) {
        let old = self.lines.clone();
        match change {
            Change::Replace(v) => self.lines = v.clone(),
            Change::InsertAt(i, l) => self.lines.insert(*i, *l),
            Change::RemoveAt(i) => {
                self.lines.remove(*i);
            }
            Change::Push(l) => self.lines.push(*l),
            Change::Pop => {
                self.lines.pop();
            }
            Change::Clear => self.lines.clear(),
            Change::Move(a, b) => {
                let l = self.lines.remove(*a);
                self.lines.insert(*b, l);
            }
            Change::InsertAtTopLine(_) | Change::RemoveTopLine | Change::ReplaceAddAtTopLine(_) => {
                unreachable!("resolved before apply")
            }
        }
        let key = match self.place {
            Place::Start => return,
            Place::Line { key, .. } | Place::LineAtTop { key } => key,
        };
        let new_keys = keys(&self.lines);
        if new_keys.contains(&key) {
            return;
        }
        let old_keys = keys(&old);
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

/// The painted height of each height class, learnt in a window of its own.
fn learn_heights(cx: &mut TestAppContext) -> HashMap<u32, f32> {
    let view = Arc::new(ReactiveView::new_static_with_layout(
        Vec::new(),
        CollectionVariant::list(0.0),
    ));
    let mut rig = Rig::open(cx, view, &lines(0..9));
    let pic = picture(&rig.bounds);
    let mut heights = HashMap::new();
    for r in &pic.rows {
        if r.y > pic.view_top + EPS && r.bottom < pic.view_bottom - EPS {
            heights.insert(height_class(r.line), r.bottom - r.y);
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
}

impl<'a> Rig<'a> {
    fn open(cx: &'a mut TestAppContext, view: Arc<ReactiveView>, first: &[Line]) -> Self {
        cx.update(|cx| gpui_component::init(cx));
        view.items
            .lock_mut()
            .replace_cloned(first.iter().map(|&l| line_vm(l)).collect());
        let root = Arc::new(ReactiveViewModel {
            collection: Some(view.clone()),
            ..ReactiveViewModel::from_widget("list", HashMap::new())
        });
        let bounds = BoundsRegistry::new();
        let (fixture, vcx) = cx.add_window_view({
            let bounds = bounds.clone();
            move |_, _| ReactiveFixtureView::with_bounds(root, size(px(VIEW_W), px(VIEW_H)), bounds)
        });
        let mut rig = Rig {
            vcx,
            view,
            fixture,
            bounds,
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

    fn write(&self, change: &Change) {
        let mut items = self.view.items.lock_mut();
        match change {
            Change::Replace(v) => items.replace_cloned(v.iter().map(|&l| line_vm(l)).collect()),
            Change::InsertAt(i, l) => items.insert_cloned(*i, line_vm(*l)),
            Change::RemoveAt(i) => {
                items.remove(*i);
            }
            Change::Push(l) => items.push_cloned(line_vm(*l)),
            Change::Pop => {
                items.pop();
            }
            Change::Clear => items.clear(),
            Change::Move(a, b) => items.move_from_to(*a, *b),
            Change::InsertAtTopLine(_) | Change::RemoveTopLine | Change::ReplaceAddAtTopLine(_) => {
                unreachable!("resolved before write")
            }
        }
    }
}

/// Runs `steps` from `first` (drawn) and checks the place after each step.
fn run_case(
    cx: &mut TestAppContext,
    name: &str,
    first: &[Line],
    steps: &[Step],
) -> Result<(), String> {
    let heights = learn_heights(cx);
    let view = Arc::new(ReactiveView::new_static_with_layout(
        Vec::new(),
        CollectionVariant::list(0.0),
    ));
    let mut rig = Rig::open(cx, view, first);
    let mut model = Model {
        lines: first.to_vec(),
        place: Place::Start,
    };
    check(&rig, &model, &heights).map_err(|e| format!("{name}: before step 1: {e}"))?;
    for (n, step) in steps.iter().enumerate() {
        let at = |e: String| format!("{name}: step {} {step:?}: {e}", n + 1);
        let before_pic = picture(&rig.bounds);
        match step {
            Step::Write(c) => {
                let c = model.resolve(c);
                rig.write(&c);
                model.apply(&c);
                rig.settle();
            }
            Step::Held(changes) => {
                let list = rig.view.stable_cache_key();
                let hold = bridge_hold::hold_list(list);
                for c in changes {
                    let c = model.resolve(c);
                    rig.write(&c);
                    model.apply(&c);
                }
                rig.settle();
                if !hold.engaged() {
                    return Err(at("the hold was not reached".into()));
                }
                hold.open();
                rig.settle();
                match bridge_hold::drawings_in_held_batch(list) {
                    Some(0) => {}
                    other => {
                        return Err(at(format!(
                            "drawings between the first and the last held change: {other:?}, \
                             not 0"
                        )));
                    }
                }
            }
            Step::Wheel(dy) => {
                simulate_wheel_at(rig.vcx, point(px(VIEW_W / 2.0), px(VIEW_H / 2.0)), px(*dy));
                rig.settle();
                model.place =
                    observed_place(&picture(&rig.bounds), &model, &heights).map_err(at)?;
                wheel_moved_forward(&before_pic, &picture(&rig.bounds), &model, *dy).map_err(at)?;
            }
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
                let uri = holon_api::EntityUri::parse(&line_uri(model.lines[*ix]))
                    .expect("a line uri parses");
                let shell = rig.shell();
                shell.update(rig.vcx, |s, cx| {
                    let ix = s.visible_index_of(&uri).expect("the line is in the list");
                    s.list_state_handle().scroll_to_reveal_item(ix);
                    cx.notify();
                });
                rig.settle();
                let pic = picture(&rig.bounds);
                if !pic.rows.iter().any(|r| r.line == model.lines[*ix]) {
                    return Err(at(format!(
                        "the jump target is not painted: {}",
                        pic.describe()
                    )));
                }
                model.place = observed_place(&pic, &model, &heights).map_err(at)?;
            }
            Step::Resize(w, h) => {
                rig.vcx.simulate_resize(size(px(*w), px(*h)));
                rig.settle();
            }
        }
        check(&rig, &model, &heights).map_err(at)?;
    }
    rig.close();
    Ok(())
}

/// The place that the picture shows, read in the model's terms.
fn observed_place(
    pic: &Picture,
    model: &Model,
    heights: &HashMap<u32, f32>,
) -> Result<Place, String> {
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
    Ok(Place::Line {
        key: keys(&model.lines)[s],
        bottom: first.bottom,
    })
}

fn at_offset_zero(pic: &Picture, row: Painted, heights: &HashMap<u32, f32>) -> bool {
    (row.y - pic.view_top).abs() <= EPS
        && ((row.bottom - row.y) - heights[&height_class(row.line)]).abs() <= EPS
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

/// C1 to C4 against the painted picture.
fn check(rig: &Rig, model: &Model, heights: &HashMap<u32, f32>) -> Result<(), String> {
    let pic = picture(&rig.bounds);
    if model.lines.is_empty() {
        return if pic.rows.is_empty() {
            Ok(())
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
    let ok = starts.contains(&expected)
        && match model.place {
            Place::Start | Place::LineAtTop { .. } => at_offset_zero(&pic, first, heights),
            Place::Line { bottom, .. } => (first.bottom - bottom).abs() <= EPS,
        };
    if ok {
        return Ok(());
    }
    // Near the end the list may move the top up to fill the view.
    let last = *model.lines.last().expect("not empty");
    let last_painted = pic.rows.last().expect("rows are painted");
    let filled_from_end = last_painted.line == last
        && starts
            .iter()
            .any(|&s| s + pic.rows.len() == model.lines.len())
        && (last_painted.bottom - pic.view_bottom).abs() <= 1.0
        && starts.iter().all(|&s| s <= expected);
    if filled_from_end {
        return Ok(());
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

fn fixed_case(n: u32) -> (&'static str, Vec<Line>, Vec<Step>) {
    use Change::*;
    use Step::*;
    let sixty = lines(0..60);
    match n {
        1 => ("1 empty, Replace 60", vec![], vec![Write(Replace(sixty))]),
        2 => (
            "2 empty, 60 InsertAt",
            vec![],
            vec![Held((0..60).map(|i| InsertAt(i as usize, i)).collect())],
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
        _ => panic!("no fixed case {n}"),
    }
}

fn run_fixed(cx: &mut TestAppContext, n: u32) {
    let (name, first, steps) = fixed_case(n);
    if let Err(e) = run_case(cx, name, &first, &steps) {
        panic!("{e}");
    }
}

#[gpui::test]
fn fixed_cases_keep_the_place(cx: &mut TestAppContext) {
    for n in [1, 2, 3, 4, 5, 7, 8, 9, 10, 11, 13, 14, 15] {
        run_fixed(cx, n);
    }
}
