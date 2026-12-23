//! The advice WEAVE — the frontend half of ADR 0022 (runtime-definable advice).
//!
//! ## Session-level sidecar (single source of truth)
//!
//! The weave is a **session-level sidecar** on the [`ReactiveEngine`]: a
//! `HashMap<anchor, Vec<Arc<DataRow>>>` of already-synthesized advice rows,
//! keyed by anchor. It is read **synchronously and purely** by
//! [`crate::reactive::BuilderServices::advice_children`] during interpretation
//! — mirroring how the creation slot reads `virtual_child_config` synchronously
//! — so the woven rows are visible on the pure/snapshot/MCP render path, not
//! only on the streaming (GPUI) driver path.
//!
//! Population is a single [`recompute_sidecar`] pass that runs the canonical
//! advice read ONCE for every anchor the active rule produces and replaces the
//! whole sidecar. It is driven two ways, both writing the SAME sidecar:
//! - deterministically from the composed test/keystone settle
//!   (`ReactiveEngine::refresh_advice_sidecar`, fail-loud convergence), and
//! - reactively in a live session by [`spawn_session_weaver`], which follows
//!   the active rule and recomputes on each change of its view.
//!
//! ## Read = one-shot (Rust top-K); trigger = watch the canonical read matview
//!
//! The canonical read ([`advice_read_all_sql`]) — an anti-join + `ORDER BY`
//! over the synthesized `advice_rule_{slug}` matview, with per-anchor top-K
//! applied in Rust — runs as a **one-shot**
//! [`holon_api::QueryEngine::execute_query`] for the actual data (ordering +
//! top-K are read-time / Rust-side, not maintained by IVM).
//!
//! To know WHEN to recompute, [`spawn_session_weaver`] follows two things: the
//! state of the active rule ([`holon_api::QueryEngine::advice_rule`]) and,
//! while its view is ready, the rule's canonical read as an entity-shaped
//! matview ([`advice_watch_sql`], `lesson_id AS id`). The latter transitively
//! depends on both the rule matview AND `advice_suppressed`; Turso IVM DOES
//! incrementally maintain the suppression anti-join in that non-aggregating
//! outer view (proven by holon-advice
//! `probe_outer_antijoin_is_incrementally_maintained`), so ONE watch fires on
//! scoring changes, new lessons, and dismiss/undismiss alike. The watch is a
//! reactive TRIGGER — its content is not consumed for data (the one-shot read
//! is the source of truth); rows carry `id` only so the enrichment boundary
//! (`row_id`) never sees an id-less junction row — the bug this replaced.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::Mutex;

use holon_api::AdviceRuleState;
use holon_api::EntityUri;
use holon_api::Occurrence;
use holon_api::OccurrenceId;
use holon_api::QueryLanguage;
use holon_api::RowKey;
use holon_api::Value;
use holon_api::render_requirements::RenderRequirements;
use holon_api::widget_spec::DataRow;

/// The session-level advice sidecar: anchor → synthesized advice rows (rank
/// order). Read synchronously by `advice_children`, replaced wholesale by
/// [`recompute_sidecar`].
pub type AdviceSidecar = Arc<Mutex<HashMap<EntityUri, Vec<Arc<DataRow>>>>>;

/// Max-scalar sentinel prefix (same one the creation slot uses): sorts a woven
/// advice row AFTER every real sibling under `sort_value`'s string compare. The
/// 4-digit zero-padded rank suffix then orders advice rows AMONG THEMSELVES by
/// score (rank 0 = best), so MutableTree's `(sort_key, id)` ordering renders
/// SCORE order — not lesson-id order. A single flat sentinel key would collapse
/// that ordering; the keystone invariant (non-increasing score) is designed to
/// go red on exactly that mistake.
const ADVICE_SORT_SENTINEL: char = '\u{10FFFF}';

/// Rank-encoded suffix `sort_key` for the advice row at 0-based `rank`.
pub fn advice_sort_key(rank: usize) -> String {
    format!("{ADVICE_SORT_SENTINEL}{rank:04}")
}

/// The canonical advice read (ADR 0022) over EVERY anchor the rule produces,
/// with the lesson content joined in. Mirrors the pinned per-anchor
/// `read_query` in `crates/holon-advice/tests/matview_build.rs` — read-time
/// suppression anti-join (Turso IVM can't do it inside the matview),
/// score+recency ordering, and the `lesson_id` UI-stability tiebreak — but
/// grouped by anchor (the per-anchor top-K truncation is applied in Rust after
/// this ordered read).
///
/// **One-shot ONLY** — see the module doc. `view` is
/// `rule.name.matview_name()`. Ordered by `anchor_id` first so
/// [`recompute_sidecar`] can group contiguously.
fn advice_read_all_sql(view: &str) -> String {
    format!(
        "SELECT v.anchor_id, v.lesson_id, c.content FROM {view} v LEFT JOIN advice_suppressed s \
         ON s.anchor_id = v.anchor_id AND s.lesson_id = v.lesson_id JOIN block_raw c ON c.id = \
         v.lesson_id WHERE s.lesson_id IS NULL ORDER BY v.anchor_id, v.shared_tag_count DESC, \
         c.updated_at DESC, v.lesson_id"
    )
}

/// The active rule's canonical read as a WATCHABLE, entity-shaped matview: the
/// same join + suppression anti-join as [`advice_read_all_sql`], but projecting
/// `lesson_id AS id` (so every row enriches cleanly — no id-less junction rows
/// at the `row_id` boundary) and WITHOUT `ORDER BY` / top-K (both are read-time
/// / Rust-side; a watched multiset is unordered anyway). It carries the columns
/// the read orders by, because the watch reports a row only when one of its
/// selected columns changes. Watched purely as a reactive trigger: its
/// transitive deps (the rule matview + `advice_suppressed`) mean one watch
/// fires on every advice-relevant change.
/// The suppression anti-join IS incrementally maintained in this
/// non-aggregating outer view — see holon-advice
/// `probe_outer_antijoin_is_incrementally_maintained` (contrast the aggregate
/// form, `probe_ivm_shape_findings` FINDING 2, which IVM cannot maintain).
fn advice_watch_sql(view: &str) -> String {
    format!(
        "SELECT v.lesson_id AS id, v.anchor_id, c.content, v.shared_tag_count, c.updated_at FROM \
         {view} v LEFT JOIN advice_suppressed s ON s.anchor_id = v.anchor_id AND s.lesson_id = \
         v.lesson_id JOIN block_raw c ON c.id = v.lesson_id WHERE s.lesson_id IS NULL"
    )
}

/// PURE CORE (unit-tested): build the woven advice suffix rows for a
/// collection.
///
/// `per_anchor` is `(anchor, ranked_lessons)` where `ranked_lessons` is the
/// canonical read output for that anchor in SCORE order (rank 0 = best),
/// already suppression-filtered and capped at `k`. `content_of` resolves a
/// lesson's LIVE row (its canonical cell) for content — content is taken from
/// the live row, NEVER snapshotted out of the read. When it returns `None`
/// (lesson not yet materialized) the row still renders (empty content),
/// refreshed next recompute.
///
/// Column / key contract of each synthesized row:
/// - `id`        = canonical lesson id → edits/click route to canonical (ADR
///   0015 rule 3)
/// - `parent_id` = anchor id → display-only placement under the anchor (rule 1)
/// - `sort_key`  = [`advice_sort_key`]`(rank)` → score order among advice rows
/// - `content`   = the lesson's live content
/// - `target_id` = canonical lesson id → `op_button` dispatch target
/// - `anchor_id` = anchor id → threaded so `dismiss_advice` binds anchor +
///   lesson
/// - key = `(lesson_uri, Occurrence::Placed(OccurrenceId::for_placement(lesson,
///   anchor)))`
pub fn synthesize_advice_rows(
    per_anchor: &[(EntityUri, Vec<EntityUri>)],
    content_of: impl Fn(&EntityUri) -> Option<Arc<DataRow>>,
) -> Vec<(RowKey, Arc<DataRow>)> {
    let mut out = Vec::new();
    for (anchor, lessons) in per_anchor {
        for (rank, lesson) in lessons.iter().enumerate() {
            // Start from the lesson's LIVE row so content (and any other
            // displayed field) tracks the canonical block; then stamp the
            // display-placement overrides. `id` stays canonical.
            let mut row: DataRow = content_of(lesson).map(|r| (*r).clone()).unwrap_or_default();
            row.insert("id".into(), Value::String(lesson.as_str().to_string()));
            row.insert(
                "parent_id".into(),
                Value::String(anchor.as_str().to_string()),
            );
            row.insert("sort_key".into(), Value::String(advice_sort_key(rank)));
            row.insert(
                "target_id".into(),
                Value::String(lesson.as_str().to_string()),
            );
            row.insert(
                "anchor_id".into(),
                Value::String(anchor.as_str().to_string()),
            );
            row.entry("content".into())
                .or_insert_with(|| Value::String(String::new()));

            let occ = OccurrenceId::for_placement(lesson, anchor);
            out.push(((lesson.clone(), Occurrence::Placed(occ)), Arc::new(row)));
        }
    }
    out
}

/// Recompute the placed-occurrence key of a synthesized advice row from its
/// `id` (canonical lesson) + `anchor_id` columns. Used by the render weave to
/// stamp `ReactiveViewModel::occurrence` — the same `for_placement(lesson,
/// anchor)` coordinate the keystone invariant recomputes to match.
pub fn advice_row_occurrence(row: &DataRow) -> Occurrence {
    let lesson = holon_api::row_id_of(row);
    let anchor = row.get("anchor_id").and_then(|v| v.as_string());
    match (lesson, anchor) {
        // A row missing its identity columns is a synthesis bug, not a display
        // state — fail loud rather than silently render it as canonical.
        (holon_api::RowId::Absent, _) | (_, None) => {
            panic!("advice_row_occurrence: synthesized advice row missing id/anchor_id: {row:?}")
        }
        (lesson, Some(anchor)) => {
            match (lesson.entity(), holon_api::row_id_of_str(anchor).entity()) {
                (Some(lesson), Some(anchor)) => {
                    Occurrence::Placed(OccurrenceId::for_placement(&lesson, &anchor))
                }
                _ => {
                    panic!("advice_row_occurrence: synthesized advice row names no entity: {row:?}")
                }
            }
        }
    }
}

/// ONE recompute pass for the active rule as it stands now.
pub async fn recompute_sidecar(query_engine: &dyn holon_api::QueryEngine, sidecar: &AdviceSidecar) {
    let rule = query_engine.advice_rule().borrow().clone();
    show_advice(query_engine, &rule, sidecar).await;
}

/// Runs the canonical all-anchor read ONCE, groups by anchor, applies the
/// per-anchor top-K, and replaces the whole sidecar. The advice stays while
/// the view is built and when the session ends; without a view it is cleared.
async fn show_advice(
    query_engine: &dyn holon_api::QueryEngine,
    rule: &AdviceRuleState,
    sidecar: &AdviceSidecar,
) {
    let (view, k) = match rule {
        AdviceRuleState::Ready { view, k } => (view, usize::from(*k)),
        AdviceRuleState::Building | AdviceRuleState::Stopped => return,
        AdviceRuleState::NoRule | AdviceRuleState::Failed(_) => {
            sidecar.lock().unwrap().clear();
            return;
        }
    };

    let sql = advice_read_all_sql(view);
    let rows = match query_engine
        .execute_query(&sql, QueryLanguage::HolonSql, HashMap::new(), None)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!("advice sidecar: canonical read failed ({e:#}); clearing");
            sidecar.lock().unwrap().clear();
            return;
        }
    };

    // Group contiguous anchors (the SQL orders by anchor_id first), applying
    // the per-anchor top-K truncation on the score-ordered stream. Content is
    // taken from the joined `content` column of the winning (kept) rows.
    //
    // PERF / TODO(partitioned-top-K): the top-K is applied HERE in Rust because
    // Turso IVM has global `ORDER BY ... LIMIT` but no PARTITION-BY
    // (per-anchor) top-K operator, so the watched `advice_rule_{slug}` matview
    // is per-anchor UNBOUNDED. This is O(all-candidate-advice) per recompute —
    // fine while advice sets are small. If it becomes a latency dominator, push
    // a partitioned top-K operator into the Turso IVM fork (core/incremental/)
    // so K-per-anchor is maintained incrementally and the matview is bounded.
    // Tracked in docs/Testing/BugFunnel.md (deferred-perf).
    let mut per_anchor: Vec<(EntityUri, Vec<EntityUri>)> = Vec::new();
    let mut content_map: HashMap<EntityUri, Arc<DataRow>> = HashMap::new();
    for r in &rows {
        let (Some(anchor), Some(lesson)) = (
            r.get("anchor_id")
                .and_then(|v| v.as_string())
                .and_then(|s| holon_api::row_id_of_str(s).entity()),
            r.get("lesson_id")
                .and_then(|v| v.as_string())
                .and_then(|s| holon_api::row_id_of_str(s).entity()),
        ) else {
            continue;
        };
        let kept = match per_anchor.last_mut() {
            Some((a, lessons)) if *a == anchor => {
                if lessons.len() < k {
                    lessons.push(lesson.clone());
                    true
                } else {
                    false
                }
            }
            _ => {
                per_anchor.push((anchor.clone(), vec![lesson.clone()]));
                true
            }
        };
        if kept {
            let mut crow = DataRow::new();
            crow.insert("id".into(), Value::String(lesson.as_str().to_string()));
            crow.insert(
                "content".into(),
                r.get("content")
                    .cloned()
                    .unwrap_or(Value::String(String::new())),
            );
            content_map.insert(lesson, Arc::new(crow));
        }
    }

    let content_of = |lesson: &EntityUri| content_map.get(lesson).cloned();
    let mut map: HashMap<EntityUri, Vec<Arc<DataRow>>> = HashMap::new();
    for (anchor, lessons) in &per_anchor {
        let synthesized = synthesize_advice_rows(&[(anchor.clone(), lessons.clone())], content_of);
        map.insert(
            anchor.clone(),
            synthesized.into_iter().map(|(_, row)| row).collect(),
        );
    }
    *sidecar.lock().unwrap() = map;
}

/// Spawn the session-level reactive weaver: a [`recompute_sidecar`] at the
/// start, then one on every advice-relevant change. Runs for as long as the
/// session lives; holds only the query engine + the shared sidecar (no engine
/// back-reference), so it is spawned lazily from `advice_children` without a
/// self-referential Arc.
pub fn spawn_session_weaver(
    runtime: &tokio::runtime::Handle,
    query_engine: Arc<dyn holon_api::QueryEngine>,
    sidecar: AdviceSidecar,
) {
    runtime.spawn(async move { run_session_weaver(query_engine.as_ref(), &sidecar).await });
}

/// Follows each version of the rule until the next one; a new version ends all
/// work for the old one, also a watch that is still being opened.
async fn run_session_weaver(query_engine: &dyn holon_api::QueryEngine, sidecar: &AdviceSidecar) {
    let mut rule = query_engine.advice_rule();
    loop {
        let state = rule.borrow_and_update().clone();
        if state == AdviceRuleState::Stopped {
            return;
        }
        tokio::select! {
            biased;
            changed = rule.changed() => if changed.is_err() {
                tracing::error!(
                    "advice weaver: no reconciler gives the advice rule; advice is cleared and \
                     does not update until the next start"
                );
                sidecar.lock().unwrap().clear();
                return;
            },
            () = follow_rule(query_engine, &state, sidecar) => unreachable!("it waits for ever"),
        }
    }
}

/// Shows the advice of one version of the rule and updates it; never returns.
/// The first batch of the watch is the snapshot at its open, and the compute
/// reads after it. An ended stream answers `None` again, so the loop reports
/// it.
async fn follow_rule(
    query_engine: &dyn holon_api::QueryEngine,
    rule: &AdviceRuleState,
    sidecar: &AdviceSidecar,
) {
    use futures::StreamExt;
    let mut data_stream = None;
    if let AdviceRuleState::Ready { view, .. } = rule {
        match query_engine
            .watch_query(
                &advice_watch_sql(view),
                QueryLanguage::HolonSql,
                HashMap::new(),
                None,
                RenderRequirements::none(),
            )
            .await
        {
            Ok(mut stream) => {
                stream.next().await;
                data_stream = Some(stream);
            }
            Err(e) => tracing::warn!(
                "advice weaver: data watch not established ({e:#}); advice will not react to \
                 suppression/scoring until the rule changes"
            ),
        }
    }
    show_advice(query_engine, rule, sidecar).await;
    if let Some(mut stream) = data_stream {
        while stream.next().await.is_some() {
            show_advice(query_engine, rule, sidecar).await;
        }
        tracing::warn!(
            "advice weaver: data watch ended; advice will not react to suppression/scoring until \
             the rule changes"
        );
    }
    std::future::pending().await
}

#[cfg(test)]
mod tests {
    use super::*;

    fn uri(id: &str) -> EntityUri {
        EntityUri::block(id)
    }

    fn content_row(id: &str, content: &str) -> Arc<DataRow> {
        let mut row = DataRow::new();
        row.insert("id".into(), Value::String(format!("block:{id}")));
        row.insert("content".into(), Value::String(content.to_string()));
        // A stale parent/sort from the canonical row — the synthesizer MUST
        // override both with the placement's anchor + rank sentinel.
        row.insert(
            "parent_id".into(),
            Value::String("block:real-parent".into()),
        );
        row.insert("sort_key".into(), Value::String("A0".into()));
        Arc::new(row)
    }

    #[test]
    fn sort_keys_are_rank_ordered_and_sort_after_real_keys() {
        // Rank order: 0 < 1 < 2 (string compare of the padded suffix).
        assert!(advice_sort_key(0) < advice_sort_key(1));
        assert!(advice_sort_key(1) < advice_sort_key(2));
        // Sorts AFTER a real fractional-index hex key (leading '2'..'F' <
        // sentinel).
        assert!(advice_sort_key(0).as_str() > "A0");
        assert!(advice_sort_key(9).as_str() > "ZZZZ");
    }

    #[test]
    fn synthesize_stamps_placement_contract_and_score_order() {
        let anchor = uri("task1");
        let lessons = vec![uri("lessonA"), uri("lessonB")];
        let content = |l: &EntityUri| -> Option<Arc<DataRow>> {
            match l.as_str() {
                "block:lessonA" => Some(content_row("lessonA", "advice A")),
                "block:lessonB" => Some(content_row("lessonB", "advice B")),
                _ => None,
            }
        };

        let rows = synthesize_advice_rows(&[(anchor.clone(), lessons.clone())], content);
        assert_eq!(rows.len(), 2);

        for (rank, ((key_uri, occ), row)) in rows.iter().enumerate() {
            let lesson = &lessons[rank];
            // Key: canonical lesson id + Placed(for_placement(lesson, anchor)).
            assert_eq!(key_uri, lesson, "key carries the CANONICAL lesson id");
            assert_eq!(
                *occ,
                Occurrence::Placed(OccurrenceId::for_placement(lesson, &anchor)),
                "occurrence rides the identity key (never the id string)"
            );
            // id stays canonical; parent overridden to anchor; sort = rank
            // sentinel.
            assert_eq!(
                row.get("id").and_then(|v| v.as_string()),
                Some(lesson.as_str())
            );
            assert_eq!(
                row.get("parent_id").and_then(|v| v.as_string()),
                Some(anchor.as_str()),
                "parent_id overridden to the display-local anchor (not the canonical parent)"
            );
            assert_eq!(
                row.get("sort_key").and_then(|v| v.as_string()),
                Some(advice_sort_key(rank).as_str()),
                "rank-encoded sort_key → score order, not lesson-id order"
            );
            // Dispatch columns for the dismiss op_button.
            assert_eq!(
                row.get("target_id").and_then(|v| v.as_string()),
                Some(lesson.as_str())
            );
            assert_eq!(
                row.get("anchor_id").and_then(|v| v.as_string()),
                Some(anchor.as_str()),
                "anchor threaded through so dismiss_advice can bind anchor + lesson"
            );
            // The render weave recomputes the SAME occurrence from the row.
            assert_eq!(advice_row_occurrence(row), *occ);
        }

        // Content comes from the live cell, not the read.
        assert_eq!(
            rows[0].1.get("content").and_then(|v| v.as_string()),
            Some("advice A")
        );
    }

    #[test]
    fn synthesize_tolerates_missing_content_cell() {
        let anchor = uri("task1");
        let lessons = vec![uri("ghost")];
        let rows = synthesize_advice_rows(&[(anchor, lessons)], |_| None);
        assert_eq!(rows.len(), 1);
        // Still renders: id/parent/sort present, content empty.
        assert_eq!(
            rows[0].1.get("content").and_then(|v| v.as_string()),
            Some(""),
            "missing live cell → empty content, row still renders (refreshed next recompute)"
        );
        assert!(rows[0].1.contains_key("sort_key"));
    }

    #[test]
    fn read_all_sql_names_rule_view_and_orders_by_anchor_first() {
        let sql = advice_read_all_sql("advice_rule_lessons_for_tasks");
        assert!(sql.contains("FROM advice_rule_lessons_for_tasks v"));
        assert!(
            sql.contains("s.lesson_id IS NULL"),
            "read-time suppression anti-join"
        );
        assert!(
            sql.contains(
                "ORDER BY v.anchor_id, v.shared_tag_count DESC, c.updated_at DESC, v.lesson_id"
            ),
            "anchor-grouped, then score + recency ordering with the lesson_id tiebreak"
        );
    }

    /// The session weaver against a small store that changes at a chosen engine
    /// call, or while the weaver waits.
    mod session {
        use std::collections::BTreeMap;
        use std::collections::BTreeSet;
        use std::future::Future;
        use std::task::Context;
        use std::task::Poll;

        use anyhow::Result;
        use holon_api::EnrichedChangeStream;
        use holon_api::streaming::Batch;
        use holon_api::streaming::BatchMetadata;
        use holon_api::streaming::WithMetadata;
        use proptest::prelude::*;
        use proptest::test_runner::Config;
        use proptest::test_runner::TestCaseError;
        use proptest::test_runner::TestRunner;
        use tokio::sync::mpsc;
        use tokio::sync::watch;
        use tracing::Level;
        use tracing_subscriber::prelude::*;

        use super::*;

        #[derive(Clone, Copy, Debug, PartialEq)]
        struct Rule {
            slug: u8,
            k: u8,
        }

        /// A state that the reconciler gives.
        #[derive(Clone, Copy, Debug, Default, PartialEq)]
        enum Given {
            #[default]
            NoRule,
            Building,
            Ready(Rule),
            Failed,
        }

        #[derive(Clone, Debug)]
        enum Change {
            Give(Given),
            /// The session ends in order.
            Stop,
            /// The reconciler is gone without a stop.
            Close,
            /// Adds a candidate to the view of rule `slug`, or changes its
            /// score.
            Score {
                slug: u8,
                anchor: u8,
                lesson: u8,
                score: u8,
            },
            /// Takes a candidate out of the view of rule `slug`.
            Leave {
                slug: u8,
                anchor: u8,
                lesson: u8,
            },
            Dismiss {
                anchor: u8,
                lesson: u8,
            },
            /// Takes a dismissal back.
            Restore {
                anchor: u8,
                lesson: u8,
            },
            Retext {
                lesson: u8,
                text: u8,
            },
            /// Changes `updated_at` only.
            Touch {
                lesson: u8,
                at: u8,
            },
        }

        #[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
        enum Call {
            DataWatch,
            AdviceRead,
        }

        #[derive(Clone, Copy, Debug)]
        enum When {
            /// Just before the engine answers the n-th call (from 1) of a kind.
            Before(Call, usize),
            /// Just after that answer, before the weaver sees it.
            After(Call, usize),
            /// While the weaver waits. A change at a call that never comes also
            /// lands here.
            Waiting,
            /// While the weaver waits, before it sees the change listed before.
            AtOnce,
        }

        #[derive(Clone, Copy, Debug, PartialEq)]
        enum FaultKind {
            Refuse,
            /// A watch ends before its snapshot; a read is refused.
            EndEmpty,
            /// A watch ends after its snapshot; a read is refused.
            EndAfterSnapshot,
        }

        #[derive(Clone, Copy, Debug)]
        struct Fault {
            call: Call,
            nth: usize,
            kind: FaultKind,
        }

        #[derive(Clone, Debug)]
        struct Case {
            start: Vec<Change>,
            changes: Vec<(When, Change)>,
            faults: Vec<Fault>,
        }

        fn view(slug: u8) -> String {
            format!("advice_rule_r{slug}")
        }

        #[derive(Clone, Debug, Default, PartialEq)]
        struct Model {
            given: Given,
            /// (rule slug, anchor, lesson) → score
            candidates: BTreeMap<(u8, u8, u8), u8>,
            dismissed: BTreeSet<(u8, u8)>,
            texts: BTreeMap<u8, u8>,
            updated: BTreeMap<u8, u8>,
        }

        struct Candidate {
            anchor: u8,
            lesson: u8,
            score: u8,
            updated: u8,
            text: String,
        }

        impl Candidate {
            /// Best first.
            fn rank(&self) -> impl Ord {
                use std::cmp::Reverse;
                (Reverse(self.score), Reverse(self.updated), self.lesson)
            }
        }

        /// The names of the columns that a query of the weaver selects.
        fn selected(sql: &str) -> Vec<&str> {
            let (columns, _) = sql
                .split_once(" FROM ")
                .expect("a query selects from a view");
            columns
                .split(", ")
                .map(|column| {
                    column
                        .rsplit(['.', ' '])
                        .next()
                        .expect("a column has a name")
                })
                .collect()
        }

        fn view_of(sql: &str) -> &str {
            sql.split_whitespace()
                .find(|word| word.starts_with("advice_rule_"))
                .expect("a query names the view of a rule")
        }

        type Shown = BTreeMap<String, Vec<(String, String)>>;

        impl Model {
            fn apply(&mut self, change: &Change) {
                match *change {
                    Change::Give(given) => self.given = given,
                    Change::Stop | Change::Close => {}
                    Change::Score {
                        slug,
                        anchor,
                        lesson,
                        score,
                    } => {
                        self.candidates.insert((slug, anchor, lesson), score);
                    }
                    Change::Leave {
                        slug,
                        anchor,
                        lesson,
                    } => {
                        self.candidates.remove(&(slug, anchor, lesson));
                    }
                    Change::Dismiss { anchor, lesson } => {
                        self.dismissed.insert((anchor, lesson));
                    }
                    Change::Restore { anchor, lesson } => {
                        self.dismissed.remove(&(anchor, lesson));
                    }
                    Change::Retext { lesson, text } => {
                        self.texts.insert(lesson, text);
                    }
                    Change::Touch { lesson, at } => {
                        self.updated.insert(lesson, at);
                    }
                }
            }

            /// The candidates not dismissed.
            fn candidates_of(&self, slug: u8) -> Vec<Candidate> {
                self.candidates
                    .iter()
                    .filter(|((s, a, l), _)| *s == slug && !self.dismissed.contains(&(*a, *l)))
                    .map(|((_, anchor, lesson), score)| Candidate {
                        anchor: *anchor,
                        lesson: *lesson,
                        score: *score,
                        updated: self.updated.get(lesson).copied().unwrap_or(0),
                        text: format!(
                            "lesson {lesson} text {}",
                            self.texts.get(lesson).copied().unwrap_or(0)
                        ),
                    })
                    .collect()
            }

            /// The advice a user must see, unless the view is being built.
            fn advice(&self) -> Shown {
                let mut shown = Shown::new();
                let Given::Ready(rule) = self.given else {
                    return shown;
                };
                let mut best = self.candidates_of(rule.slug);
                best.sort_by_key(Candidate::rank);
                for lesson in best {
                    let rows = shown
                        .entry(uri(&format!("a{}", lesson.anchor)).to_string())
                        .or_default();
                    if rows.len() < usize::from(rule.k) {
                        rows.push((uri(&format!("l{}", lesson.lesson)).to_string(), lesson.text));
                    }
                }
                shown
            }

            fn call_of(&self, sql: &str) -> Call {
                let view = view_of(sql);
                if sql == advice_read_all_sql(view) {
                    Call::AdviceRead
                } else if sql == advice_watch_sql(view) {
                    Call::DataWatch
                } else {
                    panic!("the weaver sent an unknown query: {sql}")
                }
            }

            /// The rows of one query of the weaver, with the columns that the
            /// query selects. The view of a rule is there exactly while the
            /// rule is ready.
            fn rows(&self, sql: &str) -> Result<Vec<DataRow>> {
                let row = |cells: Vec<(&str, String)>| -> DataRow {
                    cells
                        .into_iter()
                        .map(|(k, v)| (k.into(), Value::String(v)))
                        .collect()
                };
                let call = self.call_of(sql);
                let Given::Ready(rule) = self.given else {
                    anyhow::bail!("no such table")
                };
                if view_of(sql) != view(rule.slug) {
                    anyhow::bail!("no such table")
                }
                let mut found = self.candidates_of(rule.slug);
                // A watch is a set of rows: their order is no change.
                match call {
                    Call::DataWatch => found.sort_by_key(|c| (c.anchor, c.lesson)),
                    _ => found.sort_by_key(|c| (c.anchor, c.rank())),
                }
                let columns = selected(sql);
                Ok(found
                    .iter()
                    .map(|c| {
                        let cell = |column: &&'_ str| match *column {
                            "anchor_id" => uri(&format!("a{}", c.anchor)).to_string(),
                            "id" | "lesson_id" => uri(&format!("l{}", c.lesson)).to_string(),
                            "content" => c.text.clone(),
                            "shared_tag_count" => c.score.to_string(),
                            "updated_at" => c.updated.to_string(),
                            other => panic!("the weaver selects an unknown column: {other}"),
                        };
                        row(columns
                            .iter()
                            .map(|column| (*column, cell(column)))
                            .collect())
                    })
                    .collect())
            }
        }

        struct Watch {
            sql: String,
            seen: Vec<DataRow>,
            tx: mpsc::Sender<
                holon_api::streaming::BatchWithMetadata<holon_api::streaming::EnrichedChange>,
            >,
        }

        struct Store {
            model: Model,
            /// `None` after the end of the reconciler.
            rule: Option<watch::Sender<AdviceRuleState>>,
            given: watch::Receiver<AdviceRuleState>,
            due: Vec<(When, Change)>,
            faults: Vec<Fault>,
            watches: Vec<Watch>,
            /// Watches on a view that is gone: open, and silent for ever.
            silent: Vec<Watch>,
            calls: Vec<Call>,
            /// The weaver goes on without a further change.
            busy: bool,
            /// The calls that a drawn change came before.
            changed_before: BTreeSet<(Call, usize)>,
            versions: usize,
            data_batches: usize,
            /// What may be on the screen: the answer of the last read, or
            /// nothing since a state without a view.
            kept: Vec<Shown>,
            /// The advice at the last answer to a read of this version; `None`
            /// when a batch came after it.
            read_at: Option<Shown>,
            /// No watch carries a change of this version to the weaver.
            unwatched: bool,
            stopped: bool,
            closed: bool,
            /// The messages of the calls the engine refused.
            refused: Vec<String>,
            ended_watches: usize,
            /// The ended watches whose version is over.
            ended_before: usize,
            runaway: bool,
        }

        impl Given {
            fn state(self) -> AdviceRuleState {
                match self {
                    Given::NoRule => AdviceRuleState::NoRule,
                    Given::Building => AdviceRuleState::Building,
                    Given::Ready(rule) => AdviceRuleState::Ready {
                        view: view(rule.slug),
                        k: rule.k,
                    },
                    Given::Failed => AdviceRuleState::Failed("drawn".into()),
                }
            }
        }

        fn batch() -> holon_api::streaming::BatchWithMetadata<holon_api::streaming::EnrichedChange>
        {
            WithMetadata {
                inner: Batch { items: Vec::new() },
                metadata: BatchMetadata {
                    relation_name: "advice".into(),
                    trace_context: None,
                    linked_contexts: Vec::new(),
                    sync_token: None,
                    seq: 0,
                    degraded: None,
                },
            }
        }

        impl Store {
            fn new(case: &Case) -> Self {
                let (rule, given) = watch::channel(Given::default().state());
                let mut store = Self {
                    rule: Some(rule),
                    given,
                    model: Model::default(),
                    due: case.changes.clone(),
                    faults: case.faults.clone(),
                    watches: Vec::new(),
                    silent: Vec::new(),
                    calls: Vec::new(),
                    busy: false,
                    changed_before: BTreeSet::new(),
                    versions: 0,
                    data_batches: 0,
                    kept: vec![Shown::new()],
                    read_at: None,
                    unwatched: false,
                    stopped: false,
                    closed: false,
                    refused: Vec::new(),
                    ended_watches: 0,
                    ended_before: 0,
                    runaway: false,
                };
                for change in &case.start {
                    store.change(change);
                }
                store.versions = 0;
                store
            }

            fn end_version(&mut self) {
                self.silent.append(&mut self.watches);
                self.ended_before = self.ended_watches;
                self.read_at = None;
                self.unwatched = false;
            }

            fn change(&mut self, change: &Change) {
                match change {
                    Change::Give(_) | Change::Stop | Change::Close if self.rule.is_none() => {}
                    Change::Give(given) => {
                        self.model.apply(change);
                        self.end_version();
                        self.versions += 1;
                        if matches!(given, Given::NoRule | Given::Failed) {
                            self.kept.push(Shown::new());
                        }
                        let rule = self.rule.as_ref().expect("the reconciler lives");
                        rule.send_replace(given.state());
                    }
                    Change::Stop => {
                        let rule = self.rule.take().expect("the reconciler lives");
                        rule.send_replace(AdviceRuleState::Stopped);
                        self.end_version();
                        self.stopped = true;
                    }
                    Change::Close => {
                        self.rule = None;
                        self.end_version();
                        self.closed = true;
                    }
                    _ => self.change_rows(change),
                }
            }

            /// Applies the change and sends one batch to each open watch whose
            /// rows it changed.
            fn change_rows(&mut self, change: &Change) {
                self.model.apply(change);
                self.watches.retain(|w| !w.tx.is_closed());
                for watch in &mut self.watches {
                    let now = self.model.rows(&watch.sql).expect("the view stands");
                    if now == watch.seen {
                        continue;
                    }
                    watch.seen = now;
                    watch.tx.try_send(batch()).expect("the watch has room");
                    self.data_batches += 1;
                    self.read_at = None;
                }
            }

            /// One version of the rule needs two calls, one data batch one.
            fn call_limit(&self) -> usize {
                2 * (1 + self.versions) + self.data_batches
            }

            fn refuse(&mut self, why: &str) -> anyhow::Error {
                let message = format!("refusal {} ({why})", self.refused.len() + 1);
                self.refused.push(message.clone());
                anyhow::anyhow!(message)
            }

            /// Applies the changes due at this place of a call.
            fn apply_due(&mut self, at: impl Fn(&When) -> bool) -> bool {
                let (now, later): (Vec<_>, Vec<_>) = std::mem::take(&mut self.due)
                    .into_iter()
                    .partition(|(when, _)| at(when));
                self.due = later;
                for (_, change) in &now {
                    self.change(change);
                }
                !now.is_empty()
            }

            fn arrive(&mut self, call: Call) -> usize {
                self.calls.push(call);
                self.runaway |= self.calls.len() > self.call_limit();
                let nth = self.calls.iter().filter(|c| **c == call).count();
                if self
                    .apply_due(|when| matches!(when, When::Before(c, n) if (*c, *n) == (call, nth)))
                {
                    self.changed_before.insert((call, nth));
                }
                nth
            }

            fn answered(&mut self, call: Call, nth: usize) {
                self.busy |= self
                    .apply_due(|when| matches!(when, When::After(c, n) if (*c, *n) == (call, nth)));
            }

            fn fault_of(&self, call: Call, nth: usize) -> Option<FaultKind> {
                let mut faults = self.faults.iter();
                Some(faults.find(|f| (f.call, f.nth) == (call, nth))?.kind)
            }
        }

        struct StoreEngine(Mutex<Store>);

        impl StoreEngine {
            /// A call that the engine answers later, so that the weaver can go
            /// away from it. A weaver past its call limit gets no answer.
            async fn arrive(&self, sql: &str) -> (Call, usize) {
                let (call, nth) = {
                    let mut store = self.0.lock().unwrap();
                    store.busy = true;
                    let call = store.model.call_of(sql);
                    (call, store.arrive(call))
                };
                let mut asked = false;
                std::future::poll_fn(|_| {
                    if std::mem::replace(&mut asked, true) && !self.0.lock().unwrap().runaway {
                        return Poll::Ready(());
                    }
                    Poll::Pending
                })
                .await;
                (call, nth)
            }
        }

        #[async_trait::async_trait]
        impl holon_api::QueryEngine for StoreEngine {
            fn advice_rule(&self) -> watch::Receiver<AdviceRuleState> {
                let store = self.0.lock().unwrap();
                store.given.clone()
            }

            async fn execute_query(
                &self,
                sql: &str,
                _: QueryLanguage,
                _: HashMap<String, Value>,
                _: Option<holon_api::QueryContext>,
            ) -> Result<Vec<DataRow>> {
                let (call, nth) = self.arrive(sql).await;
                let mut store = self.0.lock().unwrap();
                let fault = store.fault_of(call, nth);
                let answer = match fault {
                    Some(_) => Err(store.refuse("drawn")),
                    None => store
                        .model
                        .rows(sql)
                        .map_err(|e| store.refuse(&e.to_string())),
                };
                store.kept = vec![match answer {
                    Ok(_) => store.model.advice(),
                    Err(_) => Shown::new(),
                }];
                store.read_at = Some(store.model.advice());
                store.answered(call, nth);
                answer
            }

            async fn watch_query(
                &self,
                sql: &str,
                _: QueryLanguage,
                _: HashMap<String, Value>,
                _: Option<holon_api::QueryContext>,
                _: RenderRequirements,
            ) -> Result<EnrichedChangeStream> {
                let (call, nth) = self.arrive(sql).await;
                let mut store = self.0.lock().unwrap();
                let fault = store.fault_of(call, nth);
                let rows = match fault {
                    Some(FaultKind::Refuse) => Err(store.refuse("drawn")),
                    _ => store
                        .model
                        .rows(sql)
                        .map_err(|e| store.refuse(&e.to_string())),
                };
                let (tx, rx) = mpsc::channel(64);
                if fault != Some(FaultKind::EndEmpty) {
                    tx.try_send(batch()).expect("a new watch has room");
                }
                let answer = rows.map(|_| tokio_stream::wrappers::ReceiverStream::new(rx));
                match (&answer, fault) {
                    (Err(_), _) => store.unwatched = true,
                    (Ok(_), Some(_)) => {
                        store.unwatched = true;
                        store.ended_watches += 1;
                    }
                    (Ok(_), None) => {
                        let seen = store.model.rows(sql).expect("it was there just now");
                        store.watches.push(Watch {
                            sql: sql.to_string(),
                            seen,
                            tx,
                        });
                    }
                }
                store.answered(call, nth);
                answer
            }

            async fn lookup_block_path(&self, _: &EntityUri) -> Result<String> {
                unreachable!("the weaver only queries")
            }

            async fn delivery_owed(&self) -> Result<Vec<holon_api::delivery_ledger::Owed>> {
                unreachable!("the weaver only queries")
            }

            fn routed_through(&self) -> Result<u64> {
                unreachable!("the weaver only queries")
            }

            fn emitted_through(&self) -> Result<u64> {
                unreachable!("the weaver only queries")
            }

            fn operations_in_flight(&self) -> usize {
                unreachable!("the weaver only queries")
            }

            fn progress(&self) -> holon_api::query_engine::EngineProgress {
                unreachable!("the weaver only queries")
            }

            async fn search_link_candidates(
                &self,
                _: &str,
            ) -> Result<Vec<holon_api::LinkCandidate>> {
                unreachable!("the weaver only queries")
            }

            async fn block_content_by_id(&self, _: &EntityUri) -> Result<Option<String>> {
                unreachable!("the weaver only queries")
            }

            async fn block_task_state_by_id(&self, _: &EntityUri) -> Result<Option<String>> {
                unreachable!("the weaver only queries")
            }
        }

        #[derive(Clone, Default)]
        struct Lines(Arc<Mutex<Vec<(Level, String)>>>);

        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Lines {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _: tracing_subscriber::layer::Context<'_, S>,
            ) {
                struct Fields(String);
                impl tracing::field::Visit for Fields {
                    fn record_debug(
                        &mut self,
                        field: &tracing::field::Field,
                        value: &dyn std::fmt::Debug,
                    ) {
                        self.0.push_str(&format!(" {}={value:?}", field.name()));
                    }
                }
                let level = *event.metadata().level();
                if level <= Level::WARN {
                    let mut fields = Fields(String::new());
                    event.record(&mut fields);
                    self.0.lock().unwrap().push((level, fields.0));
                }
            }
        }

        fn shown(sidecar: &AdviceSidecar) -> Shown {
            let text = |row: &DataRow, column: &str| {
                row[column].as_string().expect("a text column").to_string()
            };
            sidecar
                .lock()
                .unwrap()
                .iter()
                .map(|(anchor, rows)| {
                    let rows = rows.iter().map(|r| (text(r, "id"), text(r, "content")));
                    (anchor.to_string(), rows.collect())
                })
                .collect()
        }

        /// What a waiting weaver may show, and why.
        fn judge_advice(store: &Store, shown: &Shown) -> Result<(), String> {
            let advice = store.model.advice();
            let up_to_date = store
                .read_at
                .as_ref()
                .is_some_and(|read| store.unwatched || *read == advice);
            let demanded: Vec<Shown> = if store.closed {
                vec![Shown::new()]
            } else if store.stopped || store.model.given == Given::Building || up_to_date {
                store.kept.clone()
            } else {
                vec![advice]
            };
            if demanded.contains(shown) {
                return Ok(());
            }
            Err(format!(
                "ADVICE: shown {shown:?}, demanded one of {demanded:?}"
            ))
        }

        /// One line for each refused call, each ended watch and a reconciler
        /// that is gone, and no other.
        fn judge_log(store: &Store, lines: &[(Level, String)]) -> Result<(), String> {
            let ended = lines
                .iter()
                .filter(|(_, l)| l.contains("watch ended"))
                .count();
            // A new version or an end of the reconciler can come before the
            // weaver sees the end of the watch.
            let ended_is_right =
                (store.ended_watches - store.ended_before..=store.ended_watches).contains(&ended);
            let each_refusal_once = store
                .refused
                .iter()
                .all(|refusal| lines.iter().filter(|(_, l)| l.contains(refusal)).count() == 1);
            let errors = lines.iter().filter(|(l, _)| *l == Level::ERROR).count();
            if ended_is_right
                && each_refusal_once
                && lines.len() == store.refused.len() + ended + errors
                && errors == usize::from(store.closed)
            {
                return Ok(());
            }
            Err(format!(
                "LOG: refused {:?}, watches ended {}, closed {}, lines {lines:?}",
                store.refused, store.ended_watches, store.closed
            ))
        }

        /// The store after the run of a case that holds every property.
        fn run_case(case: &Case) -> Result<Store, String> {
            let engine = StoreEngine(Mutex::new(Store::new(case)));
            let sidecar = AdviceSidecar::default();
            let lines = Lines::default();
            let mut wrong = Vec::new();
            tracing::subscriber::with_default(
                tracing_subscriber::registry().with(lines.clone()),
                || {
                    let mut weaver = std::pin::pin!(run_session_weaver(&engine, &sidecar));
                    let mut context = Context::from_waker(futures::task::noop_waker_ref());
                    let mut ended = false;
                    loop {
                        ended = ended || weaver.as_mut().poll(&mut context) == Poll::Ready(());
                        let mut store = engine.0.lock().unwrap();
                        if std::mem::take(&mut store.busy) && !store.runaway {
                            continue;
                        }
                        if store.runaway {
                            wrong.push(format!("RUNAWAY: calls {:?}", store.calls));
                            return;
                        }
                        if ended != store.rule.is_none() {
                            wrong.push(format!("END: the weaver ended: {ended}"));
                        }
                        wrong.extend(judge_advice(&store, &shown(&sidecar)).err());
                        if store.due.is_empty() {
                            return;
                        }
                        loop {
                            let (_, change) = store.due.remove(0);
                            store.change(&change);
                            if !matches!(store.due.first(), Some((When::AtOnce, _))) {
                                break;
                            }
                        }
                    }
                },
            );
            let store = engine.0.into_inner().unwrap();
            wrong.extend(judge_log(&store, &lines.0.lock().unwrap()).err());
            if wrong.is_empty() {
                return Ok(store);
            }
            Err(wrong.join("\n  "))
        }

        /// Any value, most often one of the first `often`, so that changes
        /// meet.
        fn mostly(often: u8) -> impl Strategy<Value = u8> + Clone {
            prop_oneof![9 => 0..often, 1 => any::<u8>()]
        }

        /// The parser of a rule refuses another `k`.
        fn k() -> impl Strategy<Value = u8> {
            prop_oneof![3 => 1..=3u8, 1 => 1..=10u8]
        }

        fn change() -> impl Strategy<Value = Change> {
            let (slug, anchor, lesson) = (mostly(2), mostly(2), mostly(4));
            let rule = (slug.clone(), k()).prop_map(|(slug, k)| Rule { slug, k });
            let place = (anchor.clone(), lesson.clone());
            let candidate = (slug, anchor, lesson.clone());
            prop_oneof![
                9 => prop_oneof![
                    4 => rule.prop_map(Given::Ready),
                    2 => Just(Given::Building),
                    1 => Just(Given::NoRule),
                    1 => Just(Given::Failed),
                ]
                .prop_map(Change::Give),
                12 => (candidate.clone(), mostly(4)).prop_map(
                    |((slug, anchor, lesson), score)| Change::Score { slug, anchor, lesson, score }
                ),
                2 => candidate
                    .prop_map(|(slug, anchor, lesson)| Change::Leave { slug, anchor, lesson }),
                5 => place
                    .clone()
                    .prop_map(|(anchor, lesson)| Change::Dismiss { anchor, lesson }),
                2 => place.prop_map(|(anchor, lesson)| Change::Restore { anchor, lesson }),
                3 => (lesson.clone(), mostly(3))
                    .prop_map(|(lesson, text)| Change::Retext { lesson, text }),
                3 => (lesson, mostly(3)).prop_map(|(lesson, at)| Change::Touch { lesson, at }),
                1 => Just(Change::Stop),
                1 => Just(Change::Close),
            ]
        }

        /// The n-th call of a kind. No drawn case makes more than fifty.
        fn place() -> impl Strategy<Value = (Call, usize)> {
            let call = prop_oneof![Just(Call::DataWatch), Just(Call::AdviceRead)];
            (call, prop_oneof![3 => 1..=3usize, 1 => 1..=50usize])
        }

        fn case() -> impl Strategy<Value = Case> {
            use proptest::collection::vec;
            let when = prop_oneof![
                3 => place().prop_map(|(call, nth)| When::Before(call, nth)),
                1 => place().prop_map(|(call, nth)| When::After(call, nth)),
                1 => Just(When::Waiting),
                1 => Just(When::AtOnce),
            ];
            let kind = prop_oneof![
                Just(FaultKind::Refuse),
                Just(FaultKind::EndEmpty),
                Just(FaultKind::EndAfterSnapshot),
            ];
            let fault = (place(), kind).prop_map(|((call, nth), kind)| Fault { call, nth, kind });
            let changes = vec((when, change()), 0..50);
            (
                prop_oneof![3 => vec(change(), 0..12), 1 => vec(change(), 0..100)],
                (changes, prop_oneof![3 => 0..6usize, 1 => 0..50usize]).prop_map(
                    |(mut changes, most)| {
                        changes.truncate(most);
                        changes
                    },
                ),
                vec(fault, 0..4),
            )
                .prop_map(|(start, changes, faults)| Case {
                    start,
                    changes,
                    faults,
                })
        }

        fn fixed_cases() -> Vec<(&'static str, Case)> {
            use Change::*;
            use When::*;
            let rule = |k| Give(Given::Ready(Rule { slug: 0, k }));
            let lesson = |lesson, score| Score {
                slug: 0,
                anchor: 0,
                lesson,
                score,
            };
            let lessons = || vec![lesson(0, 3), lesson(1, 2), lesson(2, 1)];
            let with_rule = || [vec![rule(2)], lessons()].concat();
            let dismiss = Dismiss {
                anchor: 0,
                lesson: 0,
            };
            let restore = Restore {
                anchor: 0,
                lesson: 0,
            };
            let leave = Leave {
                slug: 0,
                anchor: 0,
                lesson: 0,
            };
            let fault = |call, nth, kind| vec![Fault { call, nth, kind }];
            let case = |start, changes, faults| Case {
                start,
                changes,
                faults,
            };
            vec![
                (
                    "a dismissal before the data snapshot",
                    case(
                        with_rule(),
                        vec![(Before(Call::DataWatch, 1), dismiss.clone())],
                        vec![],
                    ),
                ),
                (
                    "the value is taken away while the watch opens",
                    case(
                        with_rule(),
                        vec![
                            (Before(Call::DataWatch, 1), Give(Given::Building)),
                            (Waiting, dismiss.clone()),
                            (Waiting, rule(2)),
                        ],
                        vec![],
                    ),
                ),
                (
                    "two versions of one view, then a lesson",
                    case(
                        with_rule(),
                        vec![
                            (Before(Call::AdviceRead, 1), rule(1)),
                            (Before(Call::DataWatch, 2), rule(2)),
                            (Waiting, dismiss.clone()),
                        ],
                        vec![],
                    ),
                ),
                (
                    "the build fails",
                    case(with_rule(), vec![(Waiting, Give(Given::Failed))], vec![]),
                ),
                (
                    "the reconciler is gone while the view is built",
                    case(
                        with_rule(),
                        vec![(Waiting, Give(Given::Building)), (Waiting, Close)],
                        vec![],
                    ),
                ),
                (
                    "a dismissal is taken back",
                    case(
                        with_rule(),
                        vec![(Waiting, dismiss.clone()), (Waiting, restore)],
                        vec![],
                    ),
                ),
                (
                    "a lesson leaves the view",
                    case(with_rule(), vec![(Waiting, leave)], vec![]),
                ),
                (
                    "the reconciler is gone before the weaver starts",
                    case([with_rule(), vec![Close]].concat(), vec![], vec![]),
                ),
                (
                    "the session stops",
                    case(with_rule(), vec![(Waiting, Stop)], vec![]),
                ),
                (
                    "the first rule comes while the weaver waits",
                    case(lessons(), vec![(Waiting, rule(2))], vec![]),
                ),
                (
                    "the score of a lesson changes while the weaver waits",
                    case(with_rule(), vec![(Waiting, lesson(2, 4))], vec![]),
                ),
                (
                    "only updated_at of a lesson changes while the weaver waits",
                    case(
                        vec![rule(1), lesson(0, 1), lesson(1, 1)],
                        vec![(Waiting, Touch { lesson: 1, at: 1 })],
                        vec![],
                    ),
                ),
                (
                    "the data watch does not start and a rule change repairs it",
                    case(
                        with_rule(),
                        vec![(Waiting, dismiss.clone()), (Waiting, rule(1))],
                        fault(Call::DataWatch, 1, FaultKind::Refuse),
                    ),
                ),
                (
                    "the data watch ends",
                    case(
                        with_rule(),
                        vec![(Waiting, dismiss)],
                        fault(Call::DataWatch, 1, FaultKind::EndAfterSnapshot),
                    ),
                ),
                (
                    "the canonical read fails",
                    case(
                        with_rule(),
                        vec![],
                        fault(Call::AdviceRead, 1, FaultKind::Refuse),
                    ),
                ),
            ]
        }

        #[test]
        fn the_waiting_weaver_shows_the_stored_advice_and_logs_each_failure() {
            let mut red = Vec::new();
            for (name, case) in fixed_cases() {
                eprintln!("CASE {name}: {case:?}");
                if let Err(wrong) = run_case(&case) {
                    eprintln!("RED {name}:\n  {wrong}");
                    red.push(name);
                }
            }
            assert!(red.is_empty(), "red fixed cases: {red:#?}");

            let (_, unchanged) = fixed_cases().swap_remove(0);
            let one_start = run_case(&Case {
                changes: Vec::new(),
                ..unchanged
            })
            .expect("a start without a change holds");
            let mut seen = BTreeMap::new();
            let one_start: BTreeSet<(Call, usize)> = one_start
                .calls
                .iter()
                .map(|call| {
                    let nth = seen.entry(*call).or_insert(0);
                    *nth += 1;
                    (*call, *nth)
                })
                .collect();
            let changed_before = std::cell::RefCell::new(BTreeSet::new());

            let mut runner = TestRunner::new(Config {
                cases: 4096,
                failure_persistence: None,
                ..Config::default()
            });
            runner
                .run(&case(), |case| {
                    eprintln!("CASE {case:?}");
                    let store = run_case(&case).map_err(|wrong| {
                        eprintln!("RED {case:?}:\n  {wrong}");
                        TestCaseError::fail(wrong)
                    })?;
                    changed_before.borrow_mut().extend(store.changed_before);
                    Ok(())
                })
                .unwrap_or_else(|e| panic!("{e}"));

            let changed_before = changed_before.into_inner();
            let missed: Vec<_> = one_start.difference(&changed_before).collect();
            eprintln!(
                "POSITIONS: one start makes {} engine calls, a drawn change came before {} of them",
                one_start.len(),
                one_start.len() - missed.len()
            );
            assert!(missed.is_empty(), "no drawn change before {missed:?}");
        }
    }
}
