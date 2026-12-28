//! A long page whose lines all arrive after the first, empty drawing of its
//! list opens at its first line, on the way the app takes: a click in the
//! left sidebar opens the page `Archive` in the main region.
//!
//! The list hold keeps every line of the page back, in each list that gets
//! one, until all of them are there, so they reach a list between two
//! drawings. Judged by painted boxes, never by the list state.

use std::cell::RefCell;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;

use holon_api::EntityUri;
use holon_api::Region;
use holon_frontend::geometry::GeometryProvider;
use holon_gpui::bridge_hold;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EMachine;
use holon_integration_tests::pbt::composed::wide_e2e::boot_filler_page;
use holon_integration_tests::pbt::composed::wide_e2e::narrow_to_windowed_alphabet;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_windowed_ref;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_integration_tests::pbt::transitions::NavigateFocus;
use holon_pbt_core::TransitionRef;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

use crate::pbt_harness::panic_message;
use crate::pbt_harness::windowed_wide::LivePanels;
use crate::pbt_harness::windowed_wide::with_windowed_wide_sut_live;

const LINES: usize = 120;
const EPS: f32 = 0.5;

fn line(i: usize) -> EntityUri {
    EntityUri::block(&format!("archive-{i}"))
}

/// The page's rows in order: the page itself, then its lines.
fn row(ix: usize) -> EntityUri {
    match ix {
        0 => boot_filler_page(),
        n => line(n - 1),
    }
}

/// A painted row of the page: the top and bottom of its boxes in the list.
#[derive(Debug, Clone, Copy)]
struct Painted {
    ix: usize,
    top: f32,
    bottom: f32,
}

struct Picture {
    view_top: f32,
    view_bottom: f32,
    /// In page order.
    rows: Vec<Painted>,
}

impl Picture {
    fn describe(&self) -> String {
        let shown: Vec<String> = self
            .in_view()
            .take(6)
            .map(|p| format!("{}@{:.1}..{:.1}", row(p.ix), p.top, p.bottom))
            .collect();
        format!(
            "view {:.1}..{:.1}, {} rows in view, first: {}",
            self.view_top,
            self.view_bottom,
            self.in_view().count(),
            shown.join(" ")
        )
    }

    fn in_view(&self) -> impl Iterator<Item = &Painted> {
        self.rows
            .iter()
            .filter(|p| p.bottom > self.view_top + EPS && p.top < self.view_bottom - EPS)
    }
}

/// The page's painted rows inside the innermost list around its lines. The
/// page's own row is bound in the left sidebar too, so only boxes inside the
/// list count.
fn picture(live: &LivePanels) -> Result<Picture, String> {
    let all = live.bounds().all_elements();
    let boxes_of = |id: &EntityUri| {
        let id = id.to_string();
        all.iter()
            .filter(move |(_, i)| i.entity_id.as_deref() == Some(id.as_str()) && i.height > EPS)
            .map(|(_, i)| i)
    };
    let Some(probe) = (0..LINES).find_map(|n| boxes_of(&line(n)).next()) else {
        return Err("no line of the page is painted".into());
    };
    let view = all
        .iter()
        .map(|(_, i)| i)
        .filter(|i| &*i.widget_type == "reactive_shell")
        .filter(|i| {
            i.x <= probe.x + EPS
                && probe.x + probe.width <= i.x + i.width + EPS
                && i.y <= probe.y + EPS
                && probe.y < i.y + i.height
        })
        .min_by(|a, b| a.height.total_cmp(&b.height))
        .ok_or_else(|| format!("no list box around {:?}", probe.entity_id))?;
    let rows = (0..=LINES)
        .filter_map(|ix| {
            let inside: Vec<_> = boxes_of(&row(ix))
                .filter(|i| i.x >= view.x - EPS && i.x + i.width <= view.x + view.width + EPS)
                .collect();
            (!inside.is_empty()).then(|| Painted {
                ix,
                top: inside.iter().map(|i| i.y).fold(f32::MAX, f32::min),
                bottom: inside
                    .iter()
                    .map(|i| i.y + i.height)
                    .fold(f32::MIN, f32::max),
            })
        })
        .collect();
    Ok(Picture {
        view_top: view.y,
        view_bottom: view.y + view.height,
        rows,
    })
}

/// The page's first row is the first one in view, its top at the upper edge
/// of the list, and its first line follows it.
fn at_first_line(pic: &Picture) -> Result<(), String> {
    let mut shown = pic.in_view();
    let (Some(first), Some(second)) = (shown.next(), shown.next()) else {
        return Err(format!("fewer than two rows in view: {}", pic.describe()));
    };
    if first.ix != 0 || second.ix != 1 {
        return Err(format!(
            "{} is the first row in view, not the page's first row: {}",
            row(first.ix),
            pic.describe()
        ));
    }
    if (first.top - pic.view_top).abs() > EPS {
        return Err(format!(
            "the page's first row is not at the upper edge of the list: {}",
            pic.describe()
        ));
    }
    Ok(())
}

fn open_archive(
    sut: ComposedSut<WideE2E>,
    live: &LivePanels,
) -> (ComposedSut<WideE2E>, Result<(), String>) {
    let initial = wide_e2e_windowed_ref(narrow_to_windowed_alphabet(sut.cap_set()));
    let nav = NavigateFocus {
        region: Region::Main,
        block_id: boot_filler_page(),
    };
    assert!(
        nav.preconditions(&initial).is_good(),
        "{nav:?} is not a legal step on the booted state"
    );
    let transition = E2ETransition::NavigateFocus(nav);
    let ref_state = <WideE2EMachine as ReferenceStateMachine>::apply(initial, &transition);

    let hold = bridge_hold::hold_list_with_rows((0..LINES).map(line).collect());
    let sut = ComposedSut::<WideE2E>::apply(sut, &ref_state, transition);
    // The settle counts a change as taken once the hold gathers it, so it
    // returns with every line of the page in the hold.
    if let Err(p) = catch_unwind(AssertUnwindSafe(|| {
        ComposedSut::<WideE2E>::check_invariants(&sut, &ref_state);
    })) {
        return (
            sut,
            Err(format!(
                "the settle with the lines held failed: {}",
                panic_message(&p)
            )),
        );
    }
    let lists = hold.lists();
    if lists.is_empty() || !hold.engaged() {
        return (sut, Err("no change of the page reached the hold".into()));
    }
    let painted_while_held: Vec<usize> = (0..LINES).filter(|&i| live.painted(&line(i))).collect();
    if !painted_while_held.is_empty() {
        return (
            sut,
            Err(format!(
                "lines painted while all of them were held in {} lists: {painted_while_held:?}",
                lists.len()
            )),
        );
    }
    hold.open();
    let checked = catch_unwind(AssertUnwindSafe(|| {
        ComposedSut::<WideE2E>::check_invariants(&sut, &ref_state);
    }))
    .map_err(|p| format!("the checks after the lines arrived: {}", panic_message(&p)));
    // A list whose shell went away before the batch was applied has none.
    let batches: Vec<(u64, usize)> = lists
        .iter()
        .filter_map(|&l| bridge_hold::drawings_in_held_batch(l).map(|n| (l, n)))
        .collect();
    if batches.is_empty() || batches.iter().any(|&(_, n)| n != 0) {
        return (
            sut,
            Err(format!(
                "drawings between the first and the last line, per applied list: {batches:?} \
                 (of {} held lists), not 0",
                lists.len()
            )),
        );
    }
    let painted = picture(live).and_then(|pic| {
        eprintln!("[archive-opens-at-start] painted: {}", pic.describe());
        at_first_line(&pic)
    });
    let verdict = match (painted, checked) {
        (Ok(()), checked) => checked,
        (Err(e), Ok(())) => Err(e),
        (Err(e), Err(c)) => Err(format!("{e}; {c}")),
    };
    (sut, verdict)
}

#[test]
fn a_long_page_opens_at_its_first_line() {
    let out: RefCell<Option<String>> = RefCell::new(None);
    with_windowed_wide_sut_live(|sut, _default_oracle, _sink, live| {
        let (sut, verdict) = open_archive(sut, live);
        if let Err(e) = verdict {
            *out.borrow_mut() = Some(e);
        }
        Some(sut)
    });
    if let Some(msg) = out.into_inner() {
        panic!("[archive-opens-at-start] {msg}");
    }
}
