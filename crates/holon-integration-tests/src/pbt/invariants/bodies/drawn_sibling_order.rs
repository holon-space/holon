//! `inv-drawn-sibling-order`.
//!
//! @pbt oracle correspondence
//! @pbt covers drawn-sibling-order — the rows of every drawn collection vs the
//!   order the store gives their siblings, live queries included
//! @pbt slips-if-removed a query that does not give the sort column of its tree
//!   makes all keys equal, and the tree falls back to the order of the ids
//!
//! Each collection node is judged on its own rows; a collection nested in a row
//! is judged separately. Rows are grouped by their store parent, so a query
//! result that holds only some siblings is still judged on the ones it holds.
//! A placed row (an advice row shows a line of another place) is not judged.
//!
//! A view that the reference says is open and that was not judged is red, see
//! `unjudged`: the main panel and the lines below each pin with all their
//! lines, the left sidebar with all its top pages, and each block that owns a
//! query with a drawn result. These places the reference cannot demand:
//! - The rows of a query result. The query is free text; only the engine says
//!   what it delivered. A result without lines counts as drawn only when its
//!   query gave none, and a result that lost some of its lines is not seen.
//! - The result of a query block that has a second source block, which can be a
//!   render that draws no collection.
//! - The result of an embedded page or of a pin that owns a query. The first
//!   draws its lines, the second only its title.
//! - The lines of a page below a pin, and all lines more than 20 levels below
//!   it: the query of the panel ends there.
//! - All sidebars and query results under a user's `index.org`, which replaces
//!   the layout.
//! - `live_query` widgets of a layout, such as the linked references: no block
//!   owns them.
//!
//! Board and columns are no `is_collection`, because a board groups its rows by
//! lane and not by parent. A page drawn as a board is therefore red here; no
//! test step opens one.
//!
//! Three views declare another order than the store's. Two are held to that
//! order: the left sidebar (by name), the day list of the Journals feed (newest
//! date first), and the pinned roots of the right sidebar (last opened first).
//! The reference does not model the time of a pin, so those roots are not
//! judged.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_api::Region;
use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefFocus;
use holon_pbt_core::capabilities::RefJournalFeed;
use holon_pbt_core::capabilities::RefLayout;
use holon_pbt_core::capabilities::RefNavHistory;
use holon_pbt_core::capabilities::RefToggle;
use holon_pbt_core::capabilities::SutExpandedRender;
use holon_pbt_core::capabilities::SutRenderer;
use holon_pbt_core::capabilities::SutSqlProjection;
use holon_pbt_core::capabilities::WidgetSnapshot;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

use crate::pbt::invariants::fixed_point::fixed_point;

pub struct InvDrawnSiblingOrder;

impl InvDrawnSiblingOrder {
    pub const ID: InvariantId = InvariantId("inv-drawn-sibling-order");
}

const JOURNALS: &str = "block:journals";

/// `CHILD_OF*0..20` in the query of the right sidebar.
const PIN_MAX_DEPTH: usize = 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum View {
    LeftSidebar,
    RightSidebar,
    JournalsFeedDays,
    JournalsFeedLines,
    DayPage,
    Page,
    PageInsidePage,
    ZoomedBlock,
    QueryResult,
    Elsewhere,
}

/// One collection node: the view it belongs to and its rows, top to bottom.
#[derive(Debug, PartialEq)]
struct DrawnCollection {
    view: View,
    /// The page whose lines a query inside the main panel's collection draws.
    page: Option<EntityUri>,
    /// The block whose query gives the rows, and the view that draws the block.
    query: Option<QueryPlace>,
    kind: String,
    rows: Vec<EntityUri>,
    /// The rows that stand at depth 0.
    top: BTreeSet<EntityUri>,
    /// Depth of the `tree_item` that the walk entered last.
    depth: usize,
}

fn is_collection(kind: &str) -> bool {
    matches!(kind, "tree" | "list" | "table" | "outline" | "query_result")
}

/// The view of the main panel's own collection.
fn main_view(ref_: &impl RefBlockTree) -> View {
    let journals = EntityUri::block("journals");
    let roots = ref_.focus_root_ids(CapRegion::Main);
    if roots.contains(&journals) {
        View::JournalsFeedDays
    } else if roots
        .iter()
        .any(|r| ref_.is_page_block(r) && ref_.parent_of(r).as_ref() == Some(&journals))
    {
        View::DayPage
    } else if roots.iter().any(|r| ref_.is_page_block(r)) {
        View::Page
    } else {
        View::ZoomedBlock
    }
}

/// The view that `node` opens, seen from a parent in `outer`.
fn view_of(node: &WidgetSnapshot, outer: View, ref_: &impl RefBlockTree) -> View {
    let is_query_result = |id: &str| {
        let id = EntityUri::parse(id).expect("a drawn id is a URI");
        ref_.owns_query_source(&id) && !ref_.focus_root_ids(CapRegion::Main).contains(&id)
    };
    let entity = node.entity_id.as_deref();
    match (node.kind.as_str(), entity) {
        (_, Some("block:default-left-sidebar")) => View::LeftSidebar,
        (_, Some("block:default-right-sidebar")) => View::RightSidebar,
        (_, Some("block:default-main-panel")) => main_view(ref_),
        ("live_query", _)
            if node.props.get("query").map(String::as_str) == Some("from descendants") =>
        {
            if outer == View::JournalsFeedDays {
                View::JournalsFeedLines
            } else {
                View::PageInsidePage
            }
        }
        ("live_query", _) => View::QueryResult,
        ("live_block", Some(id)) if is_query_result(id) => View::QueryResult,
        _ => outer,
    }
}

/// View, page and store parent of a group of lines.
type Group = (View, Option<EntityUri>, EntityUri);

/// The lines that the order check took.
type Judged = BTreeMap<Group, BTreeSet<EntityUri>>;

/// The view that draws a block with a query, and the block.
type QueryPlace = (View, EntityUri);

fn top_pages() -> EntityUri {
    EntityUri::block("top-pages")
}

/// Says which of the `lines` of an open group were not compared with the store.
fn missing_lines(group: &Group, lines: &[EntityUri], judged: &Judged) -> Option<String> {
    if lines.len() < 2 {
        return None;
    }
    let (view, _, parent) = group;
    let Some(compared) = judged.get(group) else {
        return Some(format!(
            "{view:?} is open and not judged: no drawn collection shows the {} lines of {parent}.",
            lines.len(),
        ));
    };
    let missing: Vec<&EntityUri> = lines.iter().filter(|l| !compared.contains(l)).collect();
    (!missing.is_empty()).then(|| {
        format!(
            "{view:?} misses {} of the {} lines of {parent}: {missing:?}",
            missing.len(),
            lines.len(),
        )
    })
}

/// One text for each group of two or more lines, and for each query result,
/// that the reference says is drawn and that the order check did not take.
fn unjudged(
    ref_: &(impl RefBlockTree + RefFocus + RefJournalFeed + RefLayout + RefNavHistory + RefToggle),
    judged: &Judged,
    results: &BTreeSet<QueryPlace>,
) -> Vec<String> {
    let main = main_view(ref_);
    let own_layout = ref_.has_user_index_org();
    let pins: BTreeSet<EntityUri> = ref_
        .expected_focus_root_rows()
        .into_iter()
        .filter(|(region, _)| !own_layout && region == Region::RightSidebar.as_str())
        .flat_map(|(_, roots)| roots)
        .map(|id| EntityUri::parse(&id).expect("a pinned id is a URI"))
        .collect();
    let levels_below_pin = |id: &EntityUri| {
        std::iter::successors(Some(id.clone()), |id| ref_.parent_of(id))
            .position(|id| pins.contains(&id))
    };
    let below_pin = |id: &EntityUri| levels_below_pin(id).is_some();
    let mut open: Vec<(View, Option<EntityUri>, EntityUri)> = ref_
        .focus_root_ids(CapRegion::Main)
        .into_iter()
        .map(|root| (main, None, root))
        .chain(
            pins.iter()
                // A pin below another pin is a line of that pin.
                .filter(|pin| !ref_.parent_of(pin).is_some_and(|p| below_pin(&p)))
                .filter(|pin| !ref_.is_collapsed(pin))
                .map(|pin| (View::RightSidebar, None, pin.clone())),
        )
        .collect();
    let mut texts = Vec::new();
    if !own_layout {
        let pages: Vec<EntityUri> = ref_
            .predicted_sidebar_navigation_targets()
            .into_iter()
            .filter(|page| ref_.parent_of(page).is_none())
            .collect();
        texts.extend(missing_lines(
            &(View::LeftSidebar, None, top_pages()),
            &pages,
            judged,
        ));
    }
    while let Some((view, page, parent)) = open.pop() {
        // A block that owns a query draws the rows of the query, not its lines.
        if view != View::JournalsFeedDays && ref_.owns_query_source(&parent) {
            let sources = ref_.sorted_children(&parent);
            let sources = sources.iter().filter(|c| ref_.is_source_block(c)).count();
            let draws_lines = page.is_some() && ref_.is_page_block(&parent);
            let draws_title = view == View::RightSidebar && pins.contains(&parent);
            let place = (view, parent);
            if !own_layout
                && sources == 1
                && !draws_lines
                && !draws_title
                && !results.contains(&place)
            {
                texts.push(format!(
                    "QueryResult is open and not judged: {view:?} draws no result for the query \
                     of {}.",
                    place.1,
                ));
            }
            continue;
        }
        if view == View::RightSidebar && levels_below_pin(&parent) >= Some(PIN_MAX_DEPTH) {
            continue;
        }
        let lines: Vec<EntityUri> = if view == View::JournalsFeedDays {
            ref_.feed_day_pages()
        } else {
            ref_.sorted_children(&parent)
                .into_iter()
                // `from descendants` leaves out the source blocks.
                .filter(|line| !ref_.is_source_block(line))
                // The panel's own query has a depth limit.
                .filter(|line| {
                    page.is_some() || view == View::RightSidebar || ref_.main_panel_renders(line)
                })
                .collect()
        };
        let key = (view, page, parent);
        texts.extend(missing_lines(&key, &lines, judged));
        for line in lines {
            if view == View::RightSidebar && ref_.is_page_block(&line) {
                continue;
            }
            if key.1.is_none() && ref_.is_page_block(&line) {
                // A closed toggle draws no lines.
                if ref_.is_expanded(&line) {
                    let inside = if view == View::JournalsFeedDays {
                        View::JournalsFeedLines
                    } else {
                        View::PageInsidePage
                    };
                    open.push((inside, Some(line.clone()), line));
                }
            } else if !ref_.is_collapsed(&line) {
                open.push((view, key.1.clone(), line));
            }
        }
    }
    texts
}

fn collect(
    node: &WidgetSnapshot,
    outer: View,
    page: Option<&EntityUri>,
    query: Option<&QueryPlace>,
    current: Option<usize>,
    ref_: &impl RefBlockTree,
    out: &mut Vec<DrawnCollection>,
) {
    if node.is_display_placed() {
        return;
    }
    let view = view_of(node, outer, ref_);
    let context = node
        .props
        .get("query_context_id")
        .map(|id| EntityUri::parse(id).expect("the context of a drawn query is a block id"));
    let page = context.as_ref().or(page);
    let opened = match (node.kind.as_str(), node.entity_id.as_deref()) {
        ("live_block", Some(id)) => {
            let id = EntityUri::parse(id).expect("a drawn id is a URI");
            ref_.owns_query_source(&id).then_some((outer, id))
        }
        _ => None,
    };
    let query = if matches!(node.kind.as_str(), "live_block" | "live_query") {
        opened.as_ref()
    } else {
        query
    };
    if let (Some(i), Some(depth)) = (current, node.props.get("depth")) {
        out[i].depth = depth.parse().expect("a tree_item depth is a number");
    }
    if let (Some(i), Some(id)) = (current, &node.entity_id) {
        let id = EntityUri::parse(id).expect("a drawn id is a URI");
        if !out[i].rows.contains(&id) {
            if out[i].depth == 0 {
                out[i].top.insert(id.clone());
            }
            out[i].rows.push(id);
        }
    }
    let current = if is_collection(&node.kind) {
        out.push(DrawnCollection {
            view,
            page: page.cloned(),
            query: query.cloned(),
            kind: node.kind.clone(),
            rows: Vec::new(),
            top: BTreeSet::new(),
            depth: 0,
        });
        Some(out.len() - 1)
    } else if matches!(node.kind.as_str(), "live_block" | "live_query") {
        None
    } else {
        current
    };
    for child in &node.children {
        collect(child, view, page, query, current, ref_, out);
    }
}

#[allow(async_fn_in_trait)]
impl<R, S> Invariant<R, S> for InvDrawnSiblingOrder
where
    R: RefBlockTree + RefFocus + RefJournalFeed + RefLayout + RefNavHistory + RefToggle,
    S: SutRenderer + SutExpandedRender + SutSqlProjection,
{
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, ref_: &R, sut: &S) -> InvariantResult {
        if !sut.root_render_ready().await {
            return InvariantResult::Skipped("root render not ready".into());
        }
        let first = sut.expanded_widget_tree().await;
        let root = match fixed_point(Self::ID.0, first, || sut.expanded_widget_tree()).await {
            Ok(settled) => settled,
            Err(still_changing) => return InvariantResult::Fail(still_changing),
        };

        let mut drawn = Vec::new();
        collect(&root, View::Elsewhere, None, None, None, ref_, &mut drawn);

        // Per view and kind of collection, for the log: the rows drawn and the
        // sibling groups judged.
        let mut reach: BTreeMap<(View, &str), (usize, usize)> = BTreeMap::new();
        let mut judged = Judged::new();
        let mut results = BTreeSet::new();
        let mut wrong = Vec::new();
        for collection in &drawn {
            let reached = reach
                .entry((collection.view, &collection.kind))
                .or_default();
            reached.0 += collection.rows.len();
            if let Some(place) = &collection.query {
                let is_line =
                    |id: &EntityUri| ref_.block_content(id).is_some() && !ref_.is_source_block(id);
                // A result without lines counts only when its query gave none.
                if collection.rows.iter().any(is_line)
                    || !sut
                        .collection_row_ids(&place.1)
                        .await
                        .is_some_and(|given| given.iter().any(is_line))
                {
                    results.insert(place.clone());
                }
            }
            let mut by_parent: BTreeMap<EntityUri, Vec<EntityUri>> = BTreeMap::new();
            for id in &collection.rows {
                // A top page has no parent in the reference; the sidebar lists
                // it.
                let parent = ref_.parent_of(id).or_else(|| {
                    (collection.view == View::LeftSidebar && ref_.block_content(id).is_some())
                        .then(top_pages)
                });
                if let Some(parent) = parent {
                    by_parent.entry(parent).or_default().push(id.clone());
                }
            }
            for (parent, rows) in by_parent {
                let view = collection.view;
                if view == View::RightSidebar && rows.iter().all(|r| collection.top.contains(r)) {
                    continue;
                }
                judged
                    .entry((view, collection.page.clone(), parent.clone()))
                    .or_default()
                    .extend(rows.iter().cloned());
                if rows.len() < 2 {
                    continue;
                }
                let members: BTreeSet<&EntityUri> = rows.iter().collect();
                let mut expected: Vec<EntityUri> = sut
                    .sorted_children(&parent)
                    .await
                    .into_iter()
                    .filter(|c| members.contains(c))
                    .collect();
                let name = |id: &EntityUri| ref_.block_content(id).unwrap_or_default().to_string();
                if view == View::LeftSidebar {
                    expected = rows.clone();
                    expected.sort_by_key(|id| (name(id), id.clone()));
                } else if view == View::JournalsFeedDays && parent.as_str() == JOURNALS {
                    expected.sort_by_key(|id| (std::cmp::Reverse(name(id)), id.clone()));
                }
                reached.1 += 1;
                if rows != expected {
                    let show = |ids: &[EntityUri]| -> Vec<String> {
                        ids.iter()
                            .map(|id| format!("{id} {:?}", name(id)))
                            .collect()
                    };
                    wrong.push(format!(
                        "{view:?}: a `{}` draws the children of {parent} in another order than \
                         {}.\n  drawn:    {:#?}\n  expected: {:#?}",
                        collection.kind,
                        match view {
                            View::LeftSidebar => "by name",
                            _ if parent.as_str() == JOURNALS => "newest date first",
                            _ => "the store",
                        },
                        show(&rows),
                        show(&expected),
                    ));
                }
            }
        }
        for ((view, kind), (rows, groups)) in &reach {
            eprintln!("[drawn-sibling-order] {view:?} {kind} rows={rows} judged={groups}");
        }

        wrong.extend(unjudged(ref_, &judged, &results));
        if !wrong.is_empty() {
            return InvariantResult::Fail(format!("[{}] {}", Self::ID.0, wrong.join("\n")));
        }
        if reach.values().all(|(_, groups)| *groups == 0) {
            return InvariantResult::Skipped("no drawn collection holds two siblings".into());
        }
        InvariantResult::Ok
    }
}

/// Fixed cases, not properties: each takes away one view, and the composed
/// keystone draws the states in which all views are there.
#[cfg(test)]
mod tests {
    use holon_api::block::Block;
    use holon_pbt_core::capabilities::RefNavHistoryMut;
    use holon_pbt_core::capabilities::RefPinsMut;

    use super::*;
    use crate::pbt::reference_state::ReferenceState;
    use crate::pbt::state_machine::fresh_reference_state;

    fn id(name: &str) -> EntityUri {
        EntityUri::block(name)
    }

    fn add(state: &mut ReferenceState, block: Block) {
        state
            .domain
            .block_state
            .blocks
            .insert(block.id.clone(), block);
    }

    /// Two top pages. `page` is open in the main panel and holds `parent`, with
    /// the lines c1 and c2, and `query`. `parent` is pinned.
    fn all_views_open() -> ReferenceState {
        let mut state = fresh_reference_state(holon_pbt_core::Wiring::full());
        state.domain.block_state.blocks.clear();
        for name in ["page", "other"] {
            let mut page = Block::new_text(id(name), EntityUri::no_parent(), name);
            page.set_page(true);
            add(&mut state, page);
        }
        for (name, parent) in [
            ("parent", "page"),
            ("query", "page"),
            ("c1", "parent"),
            ("c2", "parent"),
        ] {
            add(&mut state, Block::new_text(id(name), id(parent), name));
        }
        add(
            &mut state,
            Block::new_source(id("source"), id("query"), "holon_sql", "SELECT 1"),
        );
        state.nav_focus(Region::Main, &id("page"));
        state.upsert_open_pin(Region::RightSidebar, &id("parent"));
        state
    }

    fn all_judged() -> (Judged, BTreeSet<QueryPlace>) {
        let group = |view, parent: &str, lines: [&str; 2]| {
            ((view, None, id(parent)), BTreeSet::from(lines.map(id)))
        };
        (
            Judged::from([
                group(View::Page, "page", ["parent", "query"]),
                group(View::Page, "parent", ["c1", "c2"]),
                group(View::RightSidebar, "parent", ["c1", "c2"]),
                group(View::LeftSidebar, "top-pages", ["page", "other"]),
            ]),
            BTreeSet::from([(View::Page, id("query"))]),
        )
    }

    /// The texts when the groups of `view` were not judged.
    fn without(view: View) -> Vec<String> {
        let (mut judged, results) = all_judged();
        judged.retain(|(v, _, _), _| *v != view);
        unjudged(&all_views_open(), &judged, &results)
    }

    /// Assures that the other cases are red for the view that they take away.
    #[test]
    fn all_views_judged_is_quiet() {
        let (judged, results) = all_judged();
        assert_eq!(
            unjudged(&all_views_open(), &judged, &results),
            Vec::<String>::new()
        );
    }

    /// Assures the walk from the focus root, over more than one level.
    #[test]
    fn a_main_panel_that_was_not_judged_is_red() {
        let texts = without(View::Page);
        assert_eq!(texts.len(), 2, "{texts:?}");
        assert!(
            texts
                .iter()
                .all(|t| t.starts_with("Page is open and not judged")),
            "{texts:?}"
        );
    }

    /// Assures that a block with a query is demanded where its page is open.
    #[test]
    fn a_query_result_that_was_not_judged_is_red() {
        let texts = unjudged(&all_views_open(), &all_judged().0, &BTreeSet::new());
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(
            texts[0].starts_with("QueryResult is open and not judged"),
            "{texts:?}"
        );
    }

    /// Assures that a pin opens a view, though the same lines were judged in
    /// the main panel.
    #[test]
    fn a_right_sidebar_that_was_not_judged_is_red() {
        let texts = without(View::RightSidebar);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(
            texts[0].starts_with("RightSidebar is open and not judged"),
            "{texts:?}"
        );
    }

    /// Assures that the pages without a parent are one group.
    #[test]
    fn a_left_sidebar_that_was_not_judged_is_red() {
        let texts = without(View::LeftSidebar);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(
            texts[0].starts_with("LeftSidebar is open and not judged"),
            "{texts:?}"
        );
    }

    /// Assures that a group with one lost line is red, not only a lost group.
    #[test]
    fn a_judged_view_that_misses_a_line_is_red() {
        let (mut judged, results) = all_judged();
        judged
            .get_mut(&(View::RightSidebar, None, id("parent")))
            .expect("the group is there")
            .remove(&id("c2"));
        let texts = unjudged(&all_views_open(), &judged, &results);
        assert_eq!(texts.len(), 1, "{texts:?}");
        assert!(texts[0].contains("misses 1 of the 2 lines"), "{texts:?}");
    }

    /// Assures that views which are rightly not drawn give no red: a folded
    /// pin, and a query block below a folded line.
    #[test]
    fn a_folded_line_opens_no_view() {
        let mut state = all_views_open();
        let blocks = &mut state.domain.block_state.blocks;
        blocks.get_mut(&id("parent")).expect("parent").collapsed = true;
        blocks.get_mut(&id("query")).expect("query").parent_id = id("parent");
        let (mut judged, _) = all_judged();
        judged.retain(|(view, _, _), _| *view == View::LeftSidebar);
        assert_eq!(
            unjudged(&state, &judged, &BTreeSet::new()),
            Vec::<String>::new()
        );
    }

    /// `view` open with two lines or more, the parent of the lines, and a query
    /// block among them. `None` for a view that no reference state opens.
    fn opened(view: View) -> Option<(ReferenceState, EntityUri, Option<EntityUri>)> {
        let mut state = all_views_open();
        let journals = Block::new_text(id("journals"), EntityUri::no_parent(), "journals");
        add(&mut state, journals);
        for (name, parent) in [
            ("day-1", "journals"),
            ("day-2", "journals"),
            ("l1", "day-1"),
            ("l2", "day-1"),
            ("day-query", "day-1"),
            ("parent-query", "parent"),
        ] {
            add(&mut state, Block::new_text(id(name), id(parent), name));
        }
        for owner in ["journals", "day-query", "parent-query"] {
            let source = id(&format!("{owner}-source"));
            add(
                &mut state,
                Block::new_source(source, id(owner), "holon_sql", "SELECT 1"),
            );
        }
        for name in ["journals", "day-1", "day-2"] {
            let blocks = &mut state.domain.block_state.blocks;
            blocks.get_mut(&id(name)).expect("a page").set_page(true);
        }
        let (parent, query) = match view {
            View::Page => (id("page"), Some("query")),
            // The main panel does not hold the pin, so its depth limit is no
            // help.
            View::RightSidebar => {
                state.nav_focus(Region::Main, &id("other"));
                (id("parent"), Some("parent-query"))
            }
            View::LeftSidebar => (top_pages(), None),
            View::ZoomedBlock => {
                state.nav_focus(Region::Main, &id("parent"));
                (id("parent"), Some("parent-query"))
            }
            View::PageInsidePage => {
                let blocks = &mut state.domain.block_state.blocks;
                blocks
                    .get_mut(&id("parent"))
                    .expect("parent")
                    .set_page(true);
                state.ui.tab.expanded_toggles.insert(id("parent"));
                (id("parent"), Some("parent-query"))
            }
            View::DayPage => {
                state.nav_focus(Region::Main, &id("day-1"));
                (id("day-1"), Some("day-query"))
            }
            View::JournalsFeedDays => {
                state.nav_focus(Region::Main, &id("journals"));
                (id("journals"), None)
            }
            View::JournalsFeedLines => {
                state.nav_focus(Region::Main, &id("journals"));
                (id("day-1"), Some("day-query"))
            }
            View::QueryResult | View::Elsewhere => return None,
        };
        Some((state, parent, query.map(id)))
    }

    /// Assures that the lines of each view, and a query block among them, are
    /// demanded.
    #[test]
    fn each_open_view_that_was_not_judged_is_red() {
        let mut quiet = Vec::new();
        for view in [
            View::LeftSidebar,
            View::RightSidebar,
            View::JournalsFeedDays,
            View::JournalsFeedLines,
            View::DayPage,
            View::Page,
            View::PageInsidePage,
            View::ZoomedBlock,
        ] {
            let (state, parent, query) = opened(view).expect("a state opens the view");
            let texts = unjudged(&state, &Judged::new(), &BTreeSet::new());
            let lines = format!("{view:?} is open and not judged: no drawn collection shows");
            if !texts
                .iter()
                .any(|t| t.starts_with(&lines) && t.ends_with(&format!(" lines of {parent}.")))
            {
                quiet.push(format!("the lines of {view:?}: {texts:?}"));
            }
            if let Some(query) = query {
                let result = format!("{view:?} draws no result for the query of {query}.");
                if !texts.iter().any(|t| t.ends_with(&result)) {
                    quiet.push(format!("the query in {view:?}: {texts:?}"));
                }
            }
        }
        assert_eq!(quiet, Vec::<String>::new());
    }

    /// Assures that an embedded page draws the lines of the pages below it,
    /// also with a closed toggle: its query is `from descendants`.
    #[test]
    fn a_page_below_an_embedded_page_is_demanded() {
        let (mut state, _, _) = opened(View::PageInsidePage).expect("a state opens the view");
        for line in ["d1", "d2"] {
            add(&mut state, Block::new_text(id(line), id("c1"), line));
        }
        let blocks = &mut state.domain.block_state.blocks;
        blocks.get_mut(&id("c1")).expect("c1").set_page(true);
        let texts = unjudged(&state, &Judged::new(), &BTreeSet::new());
        let wanted = format!(
            "PageInsidePage is open and not judged: no drawn collection shows the 2 lines of {}.",
            id("c1")
        );
        assert!(texts.contains(&wanted), "{texts:?}");
    }

    /// One state for each place that `unjudged` does not demand, and the text
    /// that must not come.
    fn places_that_are_not_demanded() -> Vec<(&'static str, ReferenceState, String)> {
        let page = |state: &mut ReferenceState, name: &str| {
            state
                .domain
                .block_state
                .blocks
                .get_mut(&id(name))
                .expect("the block is there")
                .set_page(true);
        };
        let source = |state: &mut ReferenceState, name: &str, parent: &str| {
            add(
                state,
                Block::new_source(id(name), id(parent), "holon_sql", "SELECT 1"),
            );
        };
        let result_of = |parent: &str| format!("for the query of {}", id(parent));
        let below_pin = |parent: &str| {
            format!(
                "RightSidebar is open and not judged: no drawn collection shows the 2 lines of {}",
                id(parent)
            )
        };

        let mut second_source = all_views_open();
        add(
            &mut second_source,
            Block::new_source(id("render"), id("query"), "render", "text(\"x\")"),
        );

        let mut inner_page = all_views_open();
        page(&mut inner_page, "parent");
        source(&mut inner_page, "inner-source", "parent");
        inner_page.ui.tab.expanded_toggles.insert(id("parent"));

        let mut pinned_query = all_views_open();
        pinned_query.upsert_open_pin(Region::RightSidebar, &id("query"));

        let mut page_below_pin = all_views_open();
        page(&mut page_below_pin, "c1");
        page_below_pin.nav_focus(Region::Main, &id("other"));
        page_below_pin.ui.tab.expanded_toggles.insert(id("c1"));
        let mut pin_below_pin = all_views_open();
        for state in [&mut page_below_pin, &mut pin_below_pin] {
            for line in ["d1", "d2"] {
                add(state, Block::new_text(id(line), id("c1"), line));
            }
        }
        pin_below_pin.upsert_open_pin(Region::RightSidebar, &id("c1"));
        pin_below_pin
            .domain
            .block_state
            .blocks
            .get_mut(&id("parent"))
            .expect("parent")
            .collapsed = true;

        let mut folded_line = all_views_open();
        for (name, parent) in [("fold", "page"), ("f1", "fold"), ("f2", "fold")] {
            add(
                &mut folded_line,
                Block::new_text(id(name), id(parent), name),
            );
        }
        folded_line
            .domain
            .block_state
            .blocks
            .get_mut(&id("fold"))
            .expect("fold")
            .collapsed = true;

        let mut folded_pin = all_views_open();
        folded_pin
            .domain
            .block_state
            .blocks
            .get_mut(&id("parent"))
            .expect("parent")
            .collapsed = true;

        let mut closed_page = all_views_open();
        page(&mut closed_page, "parent");

        let mut code_line = all_views_open();
        add(
            &mut code_line,
            Block::new_text(id("text"), id("c1"), "text"),
        );
        add(
            &mut code_line,
            Block::new_source(id("code"), id("c1"), "rust", "fn main() {}"),
        );

        let mut deep_line = all_views_open();
        let mut deepest = "page".to_string();
        for level in 1..=crate::pbt::query::MAIN_PANEL_MAX_DEPTH {
            let name = format!("main-{level}");
            add(
                &mut deep_line,
                Block::new_text(id(&name), id(&deepest), &name),
            );
            deepest = name;
        }
        for line in ["m1", "m2"] {
            add(
                &mut deep_line,
                Block::new_text(id(line), id(&deepest), line),
            );
        }

        let mut deep = all_views_open();
        let mut above = "parent".to_string();
        for level in 1..=PIN_MAX_DEPTH {
            let name = format!("level-{level}");
            add(&mut deep, Block::new_text(id(&name), id(&above), &name));
            above = name;
        }
        for line in ["d1", "d2"] {
            add(&mut deep, Block::new_text(id(line), id(&above), line));
        }

        let mut own_layout = all_views_open();
        let mut index = Block::new_text(id("index-page"), EntityUri::no_parent(), "index");
        index.set_page(true);
        add(&mut own_layout, index);
        add(
            &mut own_layout,
            Block::new_text(id("layout"), id("index-page"), "layout"),
        );
        source(&mut own_layout, "layout-source", "layout");
        assert!(own_layout.has_user_index_org());

        vec![
            ("a second source block", second_source, result_of("query")),
            (
                "an embedded page with a query",
                inner_page,
                result_of("parent"),
            ),
            (
                "a pin with a query",
                pinned_query,
                format!("RightSidebar draws no result {}", result_of("query")),
            ),
            (
                "a folded line",
                folded_line,
                format!("lines of {}", id("fold")),
            ),
            ("a folded pin", folded_pin, below_pin("parent")),
            (
                "a page inside a page whose toggle is closed",
                closed_page.clone(),
                "PageInsidePage is open".to_string(),
            ),
            (
                "a page inside a page, as a top page",
                closed_page,
                format!("shows the 3 lines of {}", top_pages()),
            ),
            (
                "one line beside a source block",
                code_line,
                format!("lines of {}", id("c1")),
            ),
            (
                "lines deeper than the query of the main panel",
                deep_line,
                format!("lines of {}", id(&deepest)),
            ),
            (
                "a page below a pin",
                page_below_pin,
                "PageInsidePage is open".to_string(),
            ),
            ("a pin below a folded pin", pin_below_pin, below_pin("c1")),
            ("lines below level 20", deep, below_pin(&above)),
            (
                "a user's layout",
                own_layout.clone(),
                "LeftSidebar is open".to_string(),
            ),
            (
                "a pin in a user's layout",
                own_layout.clone(),
                below_pin("parent"),
            ),
            ("a query in a user's layout", own_layout, result_of("query")),
        ]
    }

    /// Assures that each place the check cannot demand stays quiet.
    #[test]
    fn a_place_that_is_not_demanded_is_quiet() {
        let demanded: Vec<_> = places_that_are_not_demanded()
            .into_iter()
            .filter(|(_, state, text)| {
                unjudged(state, &Judged::new(), &BTreeSet::new())
                    .iter()
                    .any(|t| t.contains(text.as_str()))
            })
            .map(|(name, _, _)| name)
            .collect();
        assert_eq!(demanded, Vec::<&str>::new());
    }
}
