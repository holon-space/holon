//! LogSeq-look journals feed — the batch windowed PBT for the three-part
//! restyle: (REQ1) the date renders as a HEADING, (REQ2) each day-page section
//! has a MIN-HEIGHT floor, (REQ3) each day shows an empty BULLET to write into,
//! including a truly EMPTY day — plus the two dogfood escapes of 2026-08-20:
//! (REQ4) a row shows exactly ONE bullet glyph, and (REQ5) mutating the feed
//! while it is LIVE never destroys an unrelated day's section.
//!
//! Windowed, not headless: the feed's per-day content is a `live_query`
//! deferred to the platform layer that never materialises in the headless
//! keystone snapshot, and the heading/geometry are paint properties the
//! headless snapshot drops. This harness renders the real feed in a
//! `HeadlessAppContext` window and reads the PAINTED tree (`rendered_elements`)
//! — the streaming creation slot is absent from `widget_tree_snapshot` (a sync
//! re-snapshot), so the bullet must be read from geometry.
//!
//! RED-BY-INVERSION (holon-feature red-first, proven by reverting each change):
//!  - REQ1: revert `text(col("content"), #{style:"h2"})` in the
//!    `embedded_page_expanded` header → day headers paint at body height → the
//!    `>= H2_MIN_HEIGHT` assertion fails.
//!  - REQ2: revert `column(#{min_height:220}, expand_toggle(...))` in the same
//!    variant → day sections collapse to ~105px → the `>= FLOOR_MIN` assertion
//!    fails.
//!  - REQ3: revert `creation_slot:true, virtual_parent:true` on the day content
//!    tree → NO `:__virtual:` slot paints → the bullet assertions fail. The
//!    EMPTY-day bullet additionally needs the `resolve_creation_parent`
//!    explicit-empty affordance: without it, only non-empty days get a slot and
//!    the empty-day assertion fails.
//!  - REQ4: drop the `rules: [#{when: always(), override: #{show_bullet:
//!    false}}]` from the journals `tree(...)` variants → `tree_item`'s
//!    `show_bullet` default (TRUE) paints a chrome dot beside the block's own
//!    bullet → the `tree_bullet::<row>` assertion fails.
//!  - REQ5: restore the in-place `entries.sort_by(...)` in
//!    `create_flat_driver`'s `full_rebuild` → the sorted mirror desynchronises
//!    from upstream and the rename's `UpdateAt` clobbers an unrelated day → the
//!    EMPTY day loses its section (`empty_slot` true → false) and both the REQ5
//!    and REQ3 (a) assertions fail. The late day's POSITION is load-bearing:
//!    sorting it below the empty day makes REQ5 unable to go red (measured).
//!
//! DETERMINISM: the feed default-expands the days it draws, but which days the
//! window materialises varies (viewport-lazy / expand-state timing). The
//! assertions are therefore COUNT-scoped to the days that ARE materialised (at
//! least 2), plus the empty-day case checked explicitly — never "every day",
//! which would chase nondeterminism. See the vacuity guards.
//!
//! ⚠ Run with `--test-threads=1`: the gpui test platform holds thread-local
//! state and two windowed tests in one process abort.

use std::sync::Arc;
use std::time::Duration;

use gpui::AssetSource;
use gpui::HeadlessAppContext;
use gpui::PlatformTextSystem;
use holon_api::EntityUri;
use holon_frontend::geometry::GeometryProvider;
use holon_frontend::row_origin::RowOrigin;
use holon_frontend::user_driver::UserDriver;
use holon_gpui::geometry::BoundsRegistry;
use holon_gpui::launch_holon_window_rebindable;
use holon_gpui::navigation_state::NavigationState;
use holon_integration_tests::pbt::window_slice::builders::window_wide;
use holon_integration_tests::pbt::window_slice::seed::JOURNALS_ID;
use holon_integration_tests::pbt::window_slice::seed::graft_empty_journal_day;
use holon_integration_tests::pbt::window_slice::seed::graft_journal_days;
use holon_integration_tests::test_environment::TestEnvironment;
use holon_pbt_core::capabilities::RenderedElement;
use holon_pbt_core::capabilities::SutLayout;
use pbt_harness::sim_windowed_replay::SimUserDriver;

use crate::pbt_harness;
use crate::pbt_harness::settle::settle_window;

/// A day header wider than this is an h2 HEADING, not body text. Height cannot
/// discriminate — text elements carry a `min_h` floor, so both `style:"h2"`
/// (22px font) and body (14px) paint ~26px tall. WIDTH does: the same 10-char
/// date renders ~129px at h2 and ~80px at body. The threshold sits between so a
/// reverted style goes red. Read on the EMPTY day, whose header is unclipped
/// (a non-empty day's header can be width-clipped by its content column, which
/// hides the h2 advance even though the style is applied — same variant, same
/// `style:"h2"`, per the `journal_feed` matview's blanket `expand_default=1`).
const H2_MIN_WIDTH: f32 = 100.0;

/// The authored `min_height` floor, minus a px of slack for sub-pixel layout.
/// A floored day-section column paints >= this; an unfloored one is ~105px.
const FLOOR_MIN: f32 = 218.0;

/// The `min_height` value authored in `block_profile.yaml`.
const AUTHORED_FLOOR: f32 = 220.0;

/// The late day's child row — a real block, so it draws its own bullet.
const LATE_ENTRY_ID: &str = "jday-zz-late-entry";

fn real_text_system() -> Arc<dyn PlatformTextSystem> {
    gpui_platform::current_text_system()
}

fn settle_frame(
    app: &HeadlessAppContext,
    bounds: &BoundsRegistry,
    runtime: &tokio::runtime::Runtime,
    env: &TestEnvironment,
    deadline: Duration,
) {
    let engine = env
        .reactive_engine
        .get()
        .expect("reactive engine after start_app");
    settle_window(
        app,
        bounds,
        engine.ui_watermark(),
        &mut || runtime.block_on(env.settle()),
        deadline,
    )
    .unwrap_or_else(|e| panic!("window settle: {e}"));
}

/// The tallest painted header text for `day` (the main-panel h2 header, not the
/// body-height sidebar row of the same page). `None` if the day drew no header.
fn header_height(elements: &[RenderedElement], day: &EntityUri, content: &str) -> Option<f32> {
    elements
        .iter()
        .filter(|e| {
            e.entity_id.as_ref() == Some(day)
                && e.widget_type == "text"
                && e.displayed_text.as_deref() == Some(content)
        })
        .map(|e| e.height)
        .reduce(f32::max)
}

/// The widest painted header text for `day` — the h2 advance when unclipped.
fn header_width(elements: &[RenderedElement], day: &EntityUri, content: &str) -> Option<f32> {
    elements
        .iter()
        .filter(|e| {
            e.entity_id.as_ref() == Some(day)
                && e.widget_type == "text"
                && e.displayed_text.as_deref() == Some(content)
        })
        .map(|e| e.width)
        .reduce(f32::max)
}

/// Is `day`'s OWN section column floored to `>= FLOOR_MIN`? Tied precisely by
/// walking the paint tree UP from the day's header to its first enclosing
/// column — the `min_height` wrapper. A geometric "contains y" test would be
/// fooled by the tall main-panel column that encloses EVERY day's header, so it
/// would pass even with no floor; the parent chain pins the day's own section.
fn day_section_floored(elements: &[RenderedElement], day: &EntityUri, content: &str) -> bool {
    let by_id: std::collections::HashMap<&str, &RenderedElement> =
        elements.iter().map(|e| (e.el_id.as_str(), e)).collect();
    let header = elements.iter().find(|e| {
        e.entity_id.as_ref() == Some(day)
            && e.widget_type == "text"
            && e.displayed_text.as_deref() == Some(content)
    });
    let Some(header) = header else { return false };
    let mut cur = header;
    for _ in 0..16 {
        let Some(pid) = cur.parent_id.as_ref() else {
            return false;
        };
        let Some(parent) = by_id.get(pid.as_str()).copied() else {
            return false;
        };
        if parent.widget_type == "column" || parent.el_id.starts_with("column") {
            // The FIRST enclosing column is the day's section (the `min_height`
            // wrapper when present); its height is the floor verdict.
            return parent.height >= FLOOR_MIN;
        }
        cur = parent;
    }
    false
}

/// Is `day`'s empty-bullet creation slot (`block:__virtual:<day>`) painted?
fn slot_painted(elements: &[RenderedElement], day: &EntityUri) -> bool {
    let slot = RowOrigin::creation_placeholder_id(day);
    elements
        .iter()
        .any(|e| e.entity_id.as_ref().map(EntityUri::as_str) == Some(slot.as_str()))
}

/// `row`'s tracked leading bullet in `frame`, with the colour the registry
/// records it painted with now.
fn bullet_box(
    frame: &[RenderedElement],
    bounds: &BoundsRegistry,
    row: &str,
) -> Option<(RenderedElement, Option<holon_frontend::theme::Rgba8>)> {
    let id = holon_frontend::block_bullet_id_for(row);
    let el = frame.iter().find(|e| e.el_id == id)?.clone();
    let painted = bounds.element_info(&id).and_then(|info| info.painted_fg);
    Some((el, painted))
}

/// REQ6a-c findings for one creation `slot` in `frame`: no chrome bullet, and
/// a `block_bullet` box at the late entry's x and size, painted in `muted` or
/// in the entry bullet's colour (`muted: None`).
fn judge_slot(
    state: &str,
    frame: &[RenderedElement],
    bounds: &BoundsRegistry,
    slot: &EntityUri,
    muted: Option<holon_frontend::theme::Rgba8>,
) -> Vec<String> {
    let mut found = Vec::new();
    let chrome = holon_frontend::geometry::tree_bullet_id_for(slot.as_str());
    if frame.iter().any(|e| e.el_id == chrome) {
        found.push(format!("REQ6a {state}: {chrome} painted"));
    }
    let entry = bullet_box(frame, bounds, LATE_ENTRY_ID)
        .unwrap_or_else(|| panic!("vacuity {state}: the entry row's bullet is not painted"));
    match bullet_box(frame, bounds, slot.as_str()) {
        None => found.push(format!("REQ6b/c {state}: the slot paints no block bullet")),
        Some(bullet) => {
            let want = muted.or(entry.1);
            assert!(
                want.is_some(),
                "vacuity {state}: the entry bullet records no colour"
            );
            if !same_box(&bullet.0, &entry.0) || bullet.1 != want {
                found.push(format!(
                    "REQ6b/c {state}: slot bullet x {} {}x{} colour {:?}, entry bullet x {} {}x{} \
                     (colour wanted: {want:?})",
                    bullet.0.x,
                    bullet.0.width,
                    bullet.0.height,
                    bullet.1,
                    entry.0.x,
                    entry.0.width,
                    entry.0.height
                ));
            }
        }
    }
    found
}

/// Same x and size, within a layout px.
fn same_box(a: &RenderedElement, b: &RenderedElement) -> bool {
    (a.x - b.x).abs() <= 1.0
        && (a.width - b.width).abs() <= 1.0
        && (a.height - b.height).abs() <= 1.0
}

#[test]
fn journals_logseq_look_heading_floor_and_empty_bullet() {
    let text_system = real_text_system();
    let assets: Arc<dyn AssetSource> = Arc::new(());
    let mut app = HeadlessAppContext::with_platform(text_system, assets, || {
        gpui_platform::current_headless_renderer()
    });
    let runtime = Arc::new(tokio::runtime::Runtime::new().expect("tokio runtime"));
    let env = runtime
        .block_on(async { TestEnvironment::new(runtime.clone()) })
        .expect("test environment");
    runtime.block_on(async { env.start_app(true).await.expect("start_app") });

    let session = env.session_arc();
    let engine = env.reactive_engine.get().cloned().expect("reactive engine");
    let debug_services = env.debug_services().cloned().expect("debug services");
    let bounds = BoundsRegistry::new();
    let nav = NavigationState::new();
    let rebind = app
        .update(|cx| {
            launch_holon_window_rebindable(
                session.clone(),
                engine.clone(),
                runtime.handle().clone(),
                nav,
                bounds.clone(),
                Some(debug_services.clone()),
                None,
                "Holon-Journals-LogSeq",
                cx,
            )
        })
        .expect("window opened");
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(30));

    // Three days with a block each, plus one truly EMPTY day (no blocks) — the
    // fresh-journal case whose bullet needs the explicit-empty affordance.
    let mut feed: Vec<(String, String)> = runtime
        .block_on(graft_journal_days(&env, 3))
        .expect("graft days");
    let empty_day = runtime
        .block_on(graft_empty_journal_day(&env, "jday-empty", "2026-02-02"))
        .expect("graft empty day");
    feed.push(empty_day.clone());
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    // Click the journals page in the sidebar to focus the Main panel on the
    // feed (the click's bound `navigation.focus` is what writes `focus_roots`).
    let journals = EntityUri::block(JOURNALS_ID);
    let interaction_tx = debug_services
        .interaction_tx
        .get()
        .expect("interaction_tx")
        .clone();
    let app_ptr: *const HeadlessAppContext = &app;
    let driver = SimUserDriver::new(
        app_ptr,
        rebind.window(),
        bounds.clone(),
        engine.clone(),
        runtime.handle().clone(),
        interaction_tx,
    );
    runtime
        .block_on(async { driver.click_entity(&journals, "left_sidebar").await })
        .expect("click journals");
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    // ── REQ5 drive: mutate the feed while it is LIVE ─────────────────────────
    // Everything above grafts BEFORE the feed view exists, so the feed's first
    // emission is a single `Replace` and no indexed delta ever follows — which
    // is exactly why this test could not see the duplicate-day bug. These two
    // steps produce the indexed deltas production sees:
    //   (1) midnight rollover: a day whose ID sorts LAST in block-id order (the
    //       upstream `MutableBTreeMap` key order) but whose CONTENT sorts FIRST
    //       under the feed's `sortkey: "-content"` (date DESC). An in-place
    // sort       of the shared `entries` mirror desynchronises it from upstream
    // here.       Its position is LOAD-BEARING: pushing the feed down by one
    // section       is what makes the EMPTY day the row the corrupted mirror
    // destroys,       which is the half REQ5 can observe. Moving it below the
    // empty day       makes REQ5 unable to go red at all (measured).
    //   (2) the org write-back leg: an `UpdateAt { index }` on that same row
    //       while the feed is live. Against a desynchronised mirror this writes
    //       one day's row over an unrelated entry — duplicating a date and
    //       silently dropping another.
    // The late day carries a CHILD block, for two reasons. It sorts to the TOP
    // of the date-DESC feed, so unlike the pre-seeded 2026-01-0x days it is
    // materialised in the main panel where the double-bullet is visible; and a
    // real child row draws its OWN bullet (`block_profile.yaml` `default`:
    // `icon(col("bullet_shape"))`), which is what the tree chrome must not
    // double (REQ4).
    let late_day = runtime
        .block_on(graft_empty_journal_day(&env, "jday-zz-late", "2026-12-31"))
        .expect("graft late day");
    runtime
        .block_on(env.create_block(LATE_ENTRY_ID, &late_day.0, "late day entry"))
        .expect("graft the late day's entry row");
    feed.push(late_day.clone());
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    // Rename to another date that still sorts FIRST — a real content change, so
    // the `set_neq` CDC-echo suppressor cannot swallow it.
    const LATE_DAY_RENAMED: &str = "2026-12-30";
    runtime
        .block_on(env.update_block_content(&late_day.0, LATE_DAY_RENAMED))
        .expect("rename the late day");
    feed.last_mut().expect("late day in feed").1 = LATE_DAY_RENAMED.to_string();
    runtime.block_on(env.settle());
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(60));

    // Converge the frame, don't just settle it. `settle` stops at the first
    // STABLE element count, and the streaming creation slot can arrive after
    // that: `AppendedRowsProvider` appends it once its inner stream resolves,
    // which is a later frame. Re-settle and re-snapshot until the EMPTY day's
    // slot is present, then read EVERY assertion off that one converged frame.
    // Measured without this: 1 run in 8 lost the empty day's section and failed
    // REQ5/REQ3 with the fix correctly in place. A frame that never converges
    // falls through after the cap, so a genuinely missing slot still fails —
    // this waits for convergence, it does not assume it.
    let sut = window_wide(Box::new(bounds.clone()), engine.clone());
    let empty = EntityUri::block(&empty_day.0);
    let mut elements = runtime.block_on(async { sut.rendered_elements().await });
    for _ in 0..10 {
        if slot_painted(&elements, &empty) {
            break;
        }
        settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(30));
        elements = runtime.block_on(async { sut.rendered_elements().await });
    }

    // ── Classify the feed days by what the frame actually painted ────────────
    let materialized: Vec<&(String, String)> = feed
        .iter()
        .filter(|(id, content)| header_height(&elements, &EntityUri::block(id), content).is_some())
        .collect();
    let floored_days: Vec<&(String, String)> = materialized
        .iter()
        .copied()
        .filter(|(id, content)| day_section_floored(&elements, &EntityUri::block(id), content))
        .collect();
    let slotted_nonempty: Vec<&(String, String)> = feed[..3]
        .iter()
        .filter(|(id, _)| slot_painted(&elements, &EntityUri::block(id)))
        .collect();

    // The widest header any feed day painted. Only an UNCLIPPED h2 header
    // reaches h2 width; an empty day (no content column to clip it) reliably
    // provides one, but the assertion takes the max across days so it does not
    // pin to which day the frame left unclipped.
    let max_hdr_w = feed
        .iter()
        .filter_map(|(id, content)| header_width(&elements, &EntityUri::block(id), content))
        .fold(0.0f32, f32::max);

    eprintln!(
        "[journals-logseq] materialized={} floored={} slotted_nonempty={} max_hdr_w={max_hdr_w:.0} \
         empty_slot={} tallest_floor_col={:.0}",
        materialized.len(),
        floored_days.len(),
        slotted_nonempty.len(),
        slot_painted(&elements, &empty),
        elements
            .iter()
            .filter(|e| e.widget_type == "column" || e.el_id.starts_with("column"))
            .map(|e| e.height)
            .fold(0.0f32, f32::max),
    );

    // ── Vacuity guard ────────────────────────────────────────────────────────
    assert!(
        materialized.len() >= 2,
        "the feed must materialise at least 2 day pages for these assertions to mean anything — \
         only {} painted a header",
        materialized.len(),
    );

    // ── REQ1: the date renders as a HEADING ──────────────────────────────────
    assert!(
        max_hdr_w >= H2_MIN_WIDTH,
        "REQ1 heading: at least one feed day's date must paint at h2 width (>= {H2_MIN_WIDTH}px, \
         `style:\"h2\"`); the widest was {max_hdr_w:.0}px — a reverted style paints every date at \
         body width (~80px for a 10-char date)",
    );

    // ── REQ2: each day-page section has a MIN-HEIGHT floor ───────────────────
    // Which specific days floor varies with viewport-lazy materialisation, so
    // this counts floored sections rather than pinning to one day.
    assert!(
        floored_days.len() >= 2,
        "REQ2 min-height: at least 2 materialised day sections must paint a column floored to \
         >= {FLOOR_MIN}px ({AUTHORED_FLOOR}px authored); only {} of {} were — without the \
         `min_height` column a short day collapses to ~105px",
        floored_days.len(),
        materialized.len(),
    );

    // ── REQ5: a live feed mutation must not destroy an unrelated day ────────
    // The feed is driven LIVE above (a day grafted, then renamed) so that the
    // collection receives INDEXED deltas — `Push`/`UpdateAt` — and not just the
    // single `Replace` a pre-seeded feed emits. That is the parity this harness
    // was missing: `create_flat_driver`'s `entries` is the index-addressed
    // mirror of the upstream keyed rows, and sorting it IN PLACE for display
    // permutes it away from upstream, so the next `UpdateAt { index }` writes
    // its row over an UNRELATED entry — one day renders twice and another is
    // destroyed (dogfood 2026-08-20: `2026-08-20` shown as two adjacent day
    // sections).
    //
    // The DUPLICATE half is unobservable from here, measured both ways:
    // `rendered_elements` comes from the bounds registry, which keys by
    // `el_id`, so a block painted twice registers once; and
    // `widget_tree_snapshot` is a sync RE-DERIVATION from the query — under the
    // reverted fix it still reports all five days exactly once. The duplicate
    // is therefore pinned one rung down, at
    // `holon_frontend::reactive_view::tests::flat_driver_sorted_feed_survives_update_after_reorder`.
    //
    // The DESTROYED half is fully observable and is what this rung asserts: the
    // empty day's section must survive a mutation aimed at ANOTHER day. With
    // the in-place sort restored it does not — `empty_slot` goes true → false.
    assert!(
        slot_painted(&elements, &EntityUri::block(&empty_day.0)),
        "REQ5 live-mutation faithfulness: the EMPTY day {} lost its section when ANOTHER day was \
         grafted and renamed in the live feed. A sorted streaming collection must stay a faithful \
         mirror of its upstream row set — `create_flat_driver`'s `full_rebuild` must sort a COPY, \
         never the index-addressed `entries` mirror itself",
        empty_day.0,
    );

    // ── REQ3: LogSeq-faithful empty bullet — EMPTY day only ──────────────────
    // Martin's JRN-2 ruling: the trailing `block:__virtual:<day>` "type here"
    // bullet affords ONLY on an EMPTY day (a fresh journal, nothing written
    // yet); a NON-empty day shows no redundant trailing bullet (you add via its
    // rows). Two hard assertions pin this from both sides, and together they
    // are deterministic despite viewport-lazy materialisation:
    //   (a) the EMPTY day paints its bullet — the streaming provider must
    //       converge it onto the settled frame (its zero-row inner stream still
    //       drives the append; the atomic recompose in `AppendedRowsProvider`
    //       guarantees it). This is also the red-first for the resolve fix.
    //   (b) NO materialised NON-empty day paints a bullet — pins empty-only AND
    //       catches the dogfood-#3 last-item paint issue backwards (a non-empty
    //       day must not emit a trailing slot into the virtualized list at
    // all).
    assert!(
        slot_painted(&elements, &empty),
        "REQ3 (a) empty-day bullet: the EMPTY day {} must paint its `block:__virtual:<day>` \
         bullet so a fresh journal can be written into — it did not. Needs the explicit-\
         `virtual_parent` empty affordance in `resolve_creation_parent` AND the atomic streaming \
         recompose that converges it onto the settled frame",
        empty_day.0,
    );
    let stray: Vec<&str> = feed[..3]
        .iter()
        .filter(|(id, _)| slot_painted(&elements, &EntityUri::block(id)))
        .map(|(id, _)| id.as_str())
        .collect();
    assert!(
        stray.is_empty(),
        "REQ3 (b) empty-only: NON-empty days must paint NO trailing bullet (LogSeq-faithful), but \
         {stray:?} did. `resolve_creation_parent` must resolve an explicit container to `None` \
         when the rowset is non-empty",
    );

    // ── REQ4: exactly ONE bullet glyph per row ───────────────────────────────
    // A real block ALWAYS draws its own bullet — `block_profile.yaml`'s
    // `default` variant renders `icon(col("bullet_shape"), ...)` for every
    // block. So the tree chrome must draw NO second one: `tree_item`'s
    // `show_bullet` defaults to TRUE, and a tree that does not override it
    // paints a grey chrome dot beside the block's blue bullet (dogfood
    // 2026-08-20). Every other outline in the app suppresses it via
    // `rules: [#{when: always(), override: #{show_bullet: false}}]`
    // (`collection_profile.yaml`, `index.org`); the journals tree variants must
    // carry the same rule.
    //
    // Read as an ID, not as geometry: the chrome bullet registers under
    // `tree_bullet_id_for(target)` (`tree_item.rs` `LeadingMarker::Bullet`),
    // which is exactly the row it belongs to.
    let late_entry = EntityUri::block(LATE_ENTRY_ID);
    assert!(
        elements
            .iter()
            .any(|e| e.entity_id.as_ref() == Some(&late_entry)),
        "vacuity: the late day's child row {LATE_ENTRY_ID} must be painted for REQ4 to mean \
         anything — it drew nothing, so no row was checked for a double bullet",
    );
    let chrome_bullet = holon_frontend::geometry::tree_bullet_id_for(late_entry.as_str());
    let doubled: Vec<&str> = elements
        .iter()
        .filter(|e| e.el_id == chrome_bullet)
        .map(|e| e.el_id.as_str())
        .collect();
    assert!(
        doubled.is_empty(),
        "REQ4 one bullet per row: the day-content row {LATE_ENTRY_ID} already draws its own \
         `bullet_shape` bullet, so the tree chrome must draw none — but {doubled:?} painted, \
         giving the row TWO dots. The journals `tree(...)` variants in `block_profile.yaml` \
         (`embedded_page_expanded`, `embedded_page`) need \
         `rules: [#{{when: always(), override: #{{show_bullet: false}}}}]`",
    );

    // ── REQ6: a creation slot leads with the block bullet, never the chrome ─
    // States: the EMPTY day's slot unfocused (S1) and holding the caret (S2);
    // the main panel's derived slot unfocused (S1), then clicked (S3). S2 is
    // seated through `BuilderServices::set_focus`, the door arrow-nav and
    // Enter-on-a-row use; S3 dispatches the slot's own `navigation.focus`,
    // which is what a click on it does.
    //   REQ6a: no `tree_bullet::<slot>` is painted.
    //   REQ6b: in S1 the slot's `block_bullet` box has the x and size of a
    //          real entry's bullet, painted in the theme's primaryMuted.
    //   REQ6c: in S2 the slot's `block_bullet` box matches the entry's, in the
    // entry's colour. S3: the newborn leads with its block bullet and no chrome
    // bullet, and       an S1 slot trails it.
    let entry_row = EntityUri::block(LATE_ENTRY_ID);
    let empty_slot = EntityUri::parse(&RowOrigin::creation_placeholder_id(&empty))
        .expect("the creation placeholder id parses");
    let muted = pbt_harness::windowed_wide::theme_primary_muted(&mut app);
    let mut req6: Vec<String> = Vec::new();
    req6.extend(judge_slot(
        "S1 journal day",
        &elements,
        &bounds,
        &empty_slot,
        Some(muted),
    ));

    holon_frontend::reactive::BuilderServices::set_focus(&*engine, Some(empty_slot.clone()));
    settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(30));
    let mut seated = runtime.block_on(async { sut.rendered_elements().await });
    for _ in 0..10 {
        if slot_painted(&seated, &empty) {
            break;
        }
        settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(30));
        seated = runtime.block_on(async { sut.rendered_elements().await });
    }
    assert_eq!(
        holon_frontend::reactive::BuilderServices::focused_block(&*engine),
        Some(empty_slot.clone()),
        "vacuity: S2 needs the caret on the slot"
    );
    assert!(
        slot_painted(&seated, &empty),
        "vacuity: the slot must still paint in S2 (focus alone creates nothing)"
    );
    req6.extend(judge_slot(
        "S2 journal day",
        &seated,
        &bounds,
        &empty_slot,
        None,
    ));

    // The main panel's own slot sits on the DERIVED path: on a non-empty
    // page `virtual_parent: true` stays unresolved, so the slot trails the
    // page's rows instead of affording only on an empty container.
    let late_page = EntityUri::block(&late_day.0);
    runtime
        .block_on(async {
            driver
                .apply_intent(holon_frontend::operations::OperationIntent::new(
                    holon_api::EntityName::new("navigation"),
                    "focus".to_string(),
                    std::collections::HashMap::from([
                        (
                            "region".to_string(),
                            holon_api::Value::String("main".into()),
                        ),
                        (
                            "block_id".to_string(),
                            holon_api::Value::String(late_page.as_str().to_string()),
                        ),
                    ]),
                ))
                .await
        })
        .expect("navigate the main panel to the late day's page");
    let page_slot = EntityUri::parse(&RowOrigin::creation_placeholder_id(&late_page))
        .expect("the creation placeholder id parses");
    let mut on_page = runtime.block_on(async { sut.rendered_elements().await });
    for _ in 0..10 {
        if slot_painted(&on_page, &late_page)
            && bullet_box(&on_page, &bounds, LATE_ENTRY_ID).is_some()
        {
            break;
        }
        settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(30));
        on_page = runtime.block_on(async { sut.rendered_elements().await });
    }
    assert!(
        slot_painted(&on_page, &late_page),
        "vacuity: the main panel must paint the derived slot {page_slot} on a non-empty page"
    );
    assert_ne!(
        holon_frontend::reactive::BuilderServices::focused_block(&*engine),
        Some(page_slot.clone()),
        "vacuity: the derived slot is read unfocused (S1)"
    );
    req6.extend(judge_slot(
        "S1 main panel",
        &on_page,
        &bounds,
        &page_slot,
        Some(muted),
    ));

    holon_frontend::reactive::BuilderServices::dispatch_intent(
        &*engine,
        holon_frontend::operations::OperationIntent::new(
            holon_api::EntityName::new("navigation"),
            "focus".to_string(),
            std::collections::HashMap::from([(
                "block_id".to_string(),
                holon_api::Value::String(page_slot.as_str().to_string()),
            )]),
        ),
    );
    let born = |engine: &holon_frontend::reactive::ReactiveEngine| {
        holon_frontend::reactive::BuilderServices::focused_block(engine)
            .filter(|b| !RowOrigin::from_id(b.as_str()).is_creation_placeholder())
    };
    let mut clicked = runtime.block_on(async { sut.rendered_elements().await });
    for _ in 0..10 {
        if born(&*engine).is_some_and(|b| bullet_box(&clicked, &bounds, b.as_str()).is_some())
            && slot_painted(&clicked, &late_page)
        {
            break;
        }
        settle_frame(&app, &bounds, &runtime, &env, Duration::from_secs(30));
        clicked = runtime.block_on(async { sut.rendered_elements().await });
    }
    let newborn =
        born(&*engine).expect("S3: a click on the slot births a block and seats the caret");
    assert_ne!(
        newborn, entry_row,
        "vacuity: S3 judges the newborn, not the entry"
    );
    let newborn_chrome = holon_frontend::geometry::tree_bullet_id_for(newborn.as_str());
    if clicked.iter().any(|e| e.el_id == newborn_chrome) {
        req6.push(format!("S3: the newborn paints {newborn_chrome}"));
    }
    match (
        bullet_box(&clicked, &bounds, newborn.as_str()),
        bullet_box(&clicked, &bounds, page_slot.as_str()),
    ) {
        (Some(born_bullet), Some(slot_bullet)) => {
            if slot_bullet.0.y <= born_bullet.0.y {
                req6.push(format!(
                    "S3: the slot bullet (y {}) must trail the newborn's (y {})",
                    slot_bullet.0.y, born_bullet.0.y
                ));
            }
        }
        other => req6.push(format!(
            "S3: newborn bullet painted {}, trailing slot bullet painted {}",
            other.0.is_some(),
            other.1.is_some()
        )),
    }
    req6.extend(judge_slot(
        "S3 trailing slot",
        &clicked,
        &bounds,
        &page_slot,
        Some(muted),
    ));

    assert!(
        req6.is_empty(),
        "REQ6 a creation slot leads with the block bullet (in primaryMuted while unfocused) and never the \
         tree chrome bullet — {req6:#?}",
    );

    // Clean shutdown, then leak the app/env: dropping the gpui HeadlessApp's
    // entity map on the test thread panics in gpui internals (entity_map.rs) —
    // the shared teardown every windowed rung here uses.
    drop(driver);
    drop(rebind);
    app.update(|cx| cx.shutdown());
    app.run_until_parked();
    std::mem::forget(app);
    std::mem::forget(env);
}
