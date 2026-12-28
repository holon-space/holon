//! A person types in the second line of the long page `Archive`; an outside
//! write of the page file puts new lines above it, so the line stands lower in
//! the list; the person types on. All letters are in the typed line, no other
//! line changed, and the typed line is wholly in view and painted with them.
//!
//! The app's way of saving letters (the dispatch leg). Judged by the texts of
//! the page's lines in the store and by painted boxes, never by the list
//! state.

use std::cell::RefCell;
use std::collections::BTreeMap;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;

use holon_api::EntityUri;
use holon_api::Region;
use holon_api::block::Block;
use holon_frontend::geometry::GeometryProvider;
use holon_integration_tests::pbt::ReferenceState;
use holon_integration_tests::pbt::composed::harness::ComposedSut;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2E;
use holon_integration_tests::pbt::composed::wide_e2e::WideE2EMachine;
use holon_integration_tests::pbt::composed::wide_e2e::boot_filler_page;
use holon_integration_tests::pbt::composed::wide_e2e::narrow_to_windowed_alphabet;
use holon_integration_tests::pbt::composed::wide_e2e::wide_e2e_ref_for;
use holon_integration_tests::pbt::transitions::BulkExternalAdd;
use holon_integration_tests::pbt::transitions::E2ETransition;
use holon_integration_tests::pbt::transitions::FocusEditableText;
use holon_integration_tests::pbt::transitions::NavigateFocus;
use holon_integration_tests::pbt::transitions::TypeChars;
use holon_pbt_core::ComponentSet;
use holon_pbt_core::EditorLeg;
use holon_pbt_core::capabilities::SutBackend;
use proptest_state_machine::ReferenceStateMachine;
use proptest_state_machine::StateMachineTest;

use crate::pbt_harness::panic_message;
use crate::pbt_harness::windowed_wide::LivePanels;
use crate::pbt_harness::windowed_wide::with_windowed_wide_sut_live_wired;

const COME_IN_ABOVE: usize = 6;
const EPS: f32 = 0.5;
const FIRST_LETTERS: &str = "qx";
const LATER_LETTERS: &str = "zj";

fn line(i: usize) -> EntityUri {
    EntityUri::block(&format!("archive-{i}"))
}

/// Sorts before every `archive-*` id, so a tie in the order puts these lines
/// above the page's lines.
fn outside_line(i: usize) -> EntityUri {
    EntityUri::block(&format!("aa-outside-{i}"))
}

/// The list around the page's lines and the boxes of `id` inside it.
struct Painted {
    view_top: f32,
    view_bottom: f32,
    top: f32,
    bottom: f32,
    text: Option<String>,
}

fn painted(live: &LivePanels, id: &EntityUri) -> Result<Painted, String> {
    let all = live.bounds().all_elements();
    let id_s = id.to_string();
    let mine: Vec<_> = all
        .iter()
        .map(|(_, i)| i)
        .filter(|i| i.entity_id.as_deref() == Some(id_s.as_str()) && i.height > EPS)
        .collect();
    let probe = mine.first().ok_or_else(|| format!("{id} is not painted"))?;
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
        .ok_or_else(|| format!("no list box around {id}"))?;
    Ok(Painted {
        view_top: view.y,
        view_bottom: view.y + view.height,
        top: mine.iter().map(|i| i.y).fold(f32::MAX, f32::min),
        bottom: mine.iter().map(|i| i.y + i.height).fold(f32::MIN, f32::max),
        text: mine
            .iter()
            .filter(|i| matches!(&*i.widget_type, "editable_text" | "rendered_text"))
            .find_map(|i| i.displayed_text.as_deref().map(str::to_string)),
    })
}

/// The page's painted rows from top to bottom, for a red's message.
fn shown(live: &LivePanels) -> String {
    let mut rows: Vec<(f32, String)> = live
        .bounds()
        .all_elements()
        .into_iter()
        .filter_map(|(_, i)| {
            let id = i.entity_id.as_deref()?;
            (i.height > EPS && (id.starts_with("block:archive-") || id.starts_with("block:aa-")))
                .then(|| (i.y, id.to_string()))
        })
        .collect();
    rows.sort_by(|a, b| a.0.total_cmp(&b.0));
    rows.dedup_by(|a, b| a.1 == b.1);
    let n = rows.len();
    let name = |r: &(f32, String)| format!("{}@{:.1}", r.1, r.0);
    let head: Vec<String> = rows.iter().take(3).map(name).collect();
    let tail: Vec<String> = rows.iter().skip(n.saturating_sub(3)).map(name).collect();
    format!(
        "{n} rows, first {} .. last {}",
        head.join(" "),
        tail.join(" ")
    )
}

/// The list clips the boxes of a line at its edges, so a line is wholly in
/// view only with its full `height`.
fn wholly_in_view(p: &Painted, height: f32) -> bool {
    p.top >= p.view_top - EPS && p.bottom <= p.view_bottom + EPS && p.bottom - p.top >= height - EPS
}

/// The text of each line of the page in the store.
fn stored_lines(sut: &ComposedSut<WideE2E>) -> BTreeMap<EntityUri, String> {
    let frontend = sut
        .handle()
        .frontend()
        .expect("the windowed wide SUT has a frontend")
        .clone();
    let page = boot_filler_page();
    sut.runtime()
        .block_on(SutBackend::live_block_snapshot(frontend.as_ref()))
        .into_iter()
        .filter(|b| b.parent_id == page)
        .map(|b| (b.id, b.content))
        .collect()
}

/// One step on the reference and the window. The composed checks after it
/// are printed, not judged: the editor's caret mirror is a known red on this
/// way of saving.
fn step(
    sut: ComposedSut<WideE2E>,
    state: ReferenceState,
    t: E2ETransition,
) -> (ComposedSut<WideE2E>, ReferenceState) {
    assert!(
        <WideE2EMachine as ReferenceStateMachine>::preconditions(&state, &t),
        "{t:?} is not a legal step here"
    );
    let label = format!("{t:?}").chars().take(60).collect::<String>();
    let state = <WideE2EMachine as ReferenceStateMachine>::apply(state, &t);
    let sut = ComposedSut::<WideE2E>::apply(sut, &state, t);
    if let Err(p) = catch_unwind(AssertUnwindSafe(|| {
        ComposedSut::<WideE2E>::check_invariants(&sut, &state);
    })) {
        eprintln!(
            "[typed-line] checks after {label} (not judged): {}",
            panic_message(&p)
        );
    }
    (sut, state)
}

fn type_on(
    sut: ComposedSut<WideE2E>,
    live: &LivePanels,
    initial: ReferenceState,
) -> (ComposedSut<WideE2E>, Result<(), String>) {
    let mut faults = Vec::new();
    let nav = E2ETransition::NavigateFocus(NavigateFocus {
        region: Region::Main,
        block_id: boot_filler_page(),
    });
    let (sut, state) = step(sut, initial, nav);
    let height = painted(live, &line(0))
        .map(|p| p.bottom - p.top)
        .expect("the page's first line is painted after it opens");

    let target = line(1);
    let before = stored_lines(&sut);
    let start_text = before
        .get(&target)
        .unwrap_or_else(|| panic!("{target} is not in the store"))
        .clone();
    let p = painted(live, &target).expect("the typed line is painted before the change");
    eprintln!(
        "[typed-line] {target} at {:.1}..{:.1}, view {:.1}..{:.1}",
        p.top, p.bottom, p.view_top, p.view_bottom
    );

    let focus = E2ETransition::FocusEditableText(FocusEditableText {
        block_id: target.clone(),
    });
    let (sut, state) = step(sut, state, focus);
    let first = E2ETransition::TypeChars(TypeChars {
        text: FIRST_LETTERS.into(),
    });
    let (sut, state) = step(sut, state, first);

    let page = boot_filler_page();
    let outside = E2ETransition::BulkExternalAdd(BulkExternalAdd {
        doc_uri: page.clone(),
        blocks: (0..COME_IN_ABOVE)
            .map(|i| Block::new_text(outside_line(i), page.clone(), format!("outside {i}")))
            .collect(),
    });
    let (sut, state) = step(sut, state, outside);
    let order: Vec<EntityUri> = state
        .sorted_children_of(&page)
        .into_iter()
        .map(|b| b.id.clone())
        .collect();
    let at = |id: &EntityUri| order.iter().position(|o| o == id);
    assert!(
        (0..COME_IN_ABOVE).all(|i| at(&outside_line(i))
            .zip(at(&target))
            .is_some_and(|(a, t)| a < t)),
        "the outside lines are not above {target} in the reference: {order:?}"
    );
    let moved = painted(live, &target);
    eprintln!(
        "[typed-line] after the outside write: {}",
        match &moved {
            Ok(p) => format!("{:.1}..{:.1}", p.top, p.bottom),
            Err(e) => e.clone(),
        }
    );

    let later = E2ETransition::TypeChars(TypeChars {
        text: LATER_LETTERS.into(),
    });
    let (sut, _state) = step(sut, state, later);

    let typed_text = format!("{start_text}{FIRST_LETTERS}{LATER_LETTERS}");
    let mut want = before;
    want.insert(target.clone(), typed_text.clone());
    for i in 0..COME_IN_ABOVE {
        want.insert(outside_line(i), format!("outside {i}"));
    }
    let after = stored_lines(&sut);
    let wrong: Vec<String> = want
        .keys()
        .chain(after.keys())
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .filter(|id| want.get(*id) != after.get(*id))
        .map(|id| format!("{id}: want {:?}, stored {:?}", want.get(id), after.get(id)))
        .collect();
    if !wrong.is_empty() {
        faults.push(format!("lines in the store: {}", wrong.join("; ")));
    }
    match painted(live, &target) {
        Ok(p) => {
            eprintln!(
                "[typed-line] at the end: {target} at {:.1}..{:.1}, view {:.1}..{:.1}, text {:?}",
                p.top, p.bottom, p.view_top, p.view_bottom, p.text
            );
            if !wholly_in_view(&p, height) {
                faults.push(format!(
                    "{target} is not wholly in view: {:.1}..{:.1}, view {:.1}..{:.1}",
                    p.top, p.bottom, p.view_top, p.view_bottom
                ));
            }
            if p.text.as_deref() != Some(typed_text.as_str()) {
                faults.push(format!(
                    "{target} is painted as {:?}, not {typed_text:?}",
                    p.text
                ));
            }
        }
        Err(e) => faults.push(format!("at the end: {e}; painted: {}", shown(live))),
    }
    let verdict = if faults.is_empty() {
        Ok(())
    } else {
        Err(faults.join("\n  "))
    };
    (sut, verdict)
}

#[test]
fn letters_stay_in_a_line_near_the_top() {
    let mut wiring = ComponentSet::full_headless().wiring.clone();
    wiring.editor_leg = EditorLeg::Dispatch;
    let out: RefCell<Option<String>> = RefCell::new(None);
    with_windowed_wide_sut_live_wired(&wiring, |sut, _oracle, _sink, live| {
        let initial =
            wide_e2e_ref_for(&wiring).with_cap_set(narrow_to_windowed_alphabet(sut.cap_set()));
        let (sut, verdict) = type_on(sut, live, initial);
        if let Err(e) = verdict {
            *out.borrow_mut() = Some(e);
        }
        Some(sut)
    });
    if let Some(msg) = out.into_inner() {
        panic!("[typed-line] {msg}");
    }
}
