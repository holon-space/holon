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
//! The views that the reference says are open in the main panel must be judged
//! with all their lines: see `unjudged`.
//!
//! Three views declare another order than the store's. Two are held to that
//! order: the left sidebar (by name), the day list of the Journals feed (newest
//! date first), and the pinned roots of the right sidebar (last opened first).
//! The reference does not model the time of a pin, so those roots are not
//! judged.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_pbt_core::capabilities::CapRegion;
use holon_pbt_core::capabilities::RefBlockTree;
use holon_pbt_core::capabilities::RefJournalFeed;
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

/// The lines that the order check took, per view, page and store parent.
type Judged = BTreeMap<(View, Option<EntityUri>, EntityUri), BTreeSet<EntityUri>>;

/// One text for each group of two or more lines that the main panel must draw
/// and that was not compared with the store as a whole.
fn unjudged(
    ref_: &(impl RefBlockTree + RefJournalFeed + RefToggle),
    judged: &Judged,
) -> Vec<String> {
    let main = main_view(ref_);
    let mut open: Vec<(View, Option<EntityUri>, EntityUri)> = ref_
        .focus_root_ids(CapRegion::Main)
        .into_iter()
        .map(|root| (main, None, root))
        .collect();
    let mut texts = Vec::new();
    while let Some((view, page, parent)) = open.pop() {
        // A block that owns a query draws the rows of the query, not its lines.
        if view != View::JournalsFeedDays && ref_.owns_query_source(&parent) {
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
                .filter(|line| page.is_some() || ref_.main_panel_renders(line))
                .collect()
        };
        let key = (view, page, parent);
        if lines.len() > 1 {
            let compared = judged.get(&key);
            let missing: Vec<&EntityUri> = lines
                .iter()
                .filter(|line| !compared.is_some_and(|rows| rows.contains(line)))
                .collect();
            if compared.is_none() {
                texts.push(format!(
                    "{view:?} is open and not judged: no drawn collection shows the {} lines of \
                     {}.",
                    lines.len(),
                    key.2,
                ));
            } else if !missing.is_empty() {
                texts.push(format!(
                    "{view:?} misses {} of the {} lines of {}: {missing:?}",
                    missing.len(),
                    lines.len(),
                    key.2,
                ));
            }
        }
        for line in lines {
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
        collect(child, view, page, current, ref_, out);
    }
}

#[allow(async_fn_in_trait)]
impl<R, S> Invariant<R, S> for InvDrawnSiblingOrder
where
    R: RefBlockTree + RefJournalFeed + RefToggle,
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
        collect(&root, View::Elsewhere, None, None, ref_, &mut drawn);

        // Per view and kind of collection, for the log: the rows drawn and the
        // sibling groups judged.
        let mut reach: BTreeMap<(View, &str), (usize, usize)> = BTreeMap::new();
        let mut judged = Judged::new();
        let mut wrong = Vec::new();
        for collection in &drawn {
            let reached = reach
                .entry((collection.view, &collection.kind))
                .or_default();
            reached.0 += collection.rows.len();
            let mut by_parent: BTreeMap<EntityUri, Vec<EntityUri>> = BTreeMap::new();
            for id in &collection.rows {
                // A top page has no parent in the reference; the sidebar lists
                // it.
                let parent = ref_.parent_of(id).or_else(|| {
                    (collection.view == View::LeftSidebar && ref_.block_content(id).is_some())
                        .then(|| EntityUri::block("top-pages"))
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

        wrong.extend(unjudged(ref_, &judged));
        if !wrong.is_empty() {
            return InvariantResult::Fail(format!("[{}] {}", Self::ID.0, wrong.join("\n")));
        }
        if reach.values().all(|(_, groups)| *groups == 0) {
            return InvariantResult::Skipped("no drawn collection holds two siblings".into());
        }
        InvariantResult::Ok
    }
}
