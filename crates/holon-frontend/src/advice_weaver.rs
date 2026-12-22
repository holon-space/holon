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
//! - reactively in a live session by [`spawn_session_weaver`], which watches
//!   the rule set + suppression table and recomputes on each change.
//!
//! ## Read = one-shot (Rust top-K); trigger = watch the canonical read matview
//!
//! The canonical read ([`advice_read_all_sql`]) — an anti-join + `ORDER BY`
//! over the synthesized `advice_rule_{slug}` matview, with per-anchor top-K
//! applied in Rust — runs as a **one-shot**
//! [`holon_api::QueryEngine::execute_query`] for the actual data (ordering +
//! top-K are read-time / Rust-side, not maintained by IVM).
//!
//! To know WHEN to recompute, [`spawn_session_weaver`] watches (via
//! `watch_query`) two things: the rule set (`GET_ADVICE_RULES_SQL`) and the
//! active rule's canonical read as an entity-shaped matview
//! ([`advice_watch_sql`], `lesson_id AS id`). The latter transitively depends
//! on both the rule matview AND `advice_suppressed`; Turso IVM DOES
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

use anyhow::Context;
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

/// The active rule's read parameters (the only slice of the rule the weaver
/// read needs). Discovered by parsing the rule blocks; v1 narrows to ≤1 active
/// rule (matches the keystone).
struct ActiveRule {
    view: String,
    k: u8,
}

/// ONE recompute pass: discover the active rule, run the canonical all-anchor
/// read ONCE, group by anchor, apply the per-anchor top-K, and replace the
/// whole sidecar. No active rule → clear the sidecar (teardown: rule deleted /
/// inactive / unparseable). Read failure → clear + disclose (the reconciler may
/// not have created `advice_rule_{slug}` yet — a real boot race).
pub async fn recompute_sidecar(query_engine: &dyn holon_api::QueryEngine, sidecar: &AdviceSidecar) {
    let rule = match discover_active_rule(query_engine).await {
        Ok(Some(rule)) => rule,
        Ok(None) => {
            sidecar.lock().unwrap().clear();
            return;
        }
        Err(e) => {
            tracing::warn!("advice sidecar: {e:#}; clearing");
            sidecar.lock().unwrap().clear();
            return;
        }
    };

    let sql = advice_read_all_sql(&rule.view);
    let rows = match query_engine
        .execute_query(&sql, QueryLanguage::HolonSql, HashMap::new(), None)
        .await
    {
        Ok(rows) => rows,
        Err(e) => {
            tracing::warn!(
                "advice sidecar: canonical read failed ({e:#}); clearing (rule matview not ready?)"
            );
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
    let k = rule.k as usize;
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

/// Discover the single active advice rule (v1 narrows to ≤1). Reads the rule
/// blocks via the plain `GET_ADVICE_RULES_SQL` (a one-shot; safe SELECT over
/// the block matview), parses each with the typed boundary parser, and keeps
/// the only `Ok` + `active` rule.
async fn discover_active_rule(
    query_engine: &dyn holon_api::QueryEngine,
) -> anyhow::Result<Option<ActiveRule>> {
    let rows = query_engine
        .execute_query(
            holon_advice::GET_ADVICE_RULES_SQL,
            QueryLanguage::HolonSql,
            HashMap::new(),
            None,
        )
        .await
        .context("rule discovery read failed")?;

    let mut active: Vec<ActiveRule> = rows
        .iter()
        .filter_map(|r| {
            // ALLOW(raw_row_id_column): label — `DiscoveredRule.block_id` is a
            // String field for diagnostics; nothing converts it
            let block_id = r.get("id").and_then(|v| v.as_string())?;
            let content = r.get("content").and_then(|v| v.as_string())?;
            let discovered = holon_advice::parse_discovered_rule(block_id, content);
            match discovered.result {
                Ok(rule) if rule.active => Some(ActiveRule {
                    view: rule.name.matview_name(),
                    k: rule.k.get(),
                }),
                Ok(_) => None,
                Err(e) => {
                    // Rule blocks render their own status (ADR 0022); here we
                    // just skip an unparseable/inactive rule, disclosed.
                    tracing::debug!("advice weaver: skipping unparseable rule {block_id}: {e}");
                    None
                }
            }
        })
        .collect();

    debug_assert!(
        active.len() <= 1,
        "advice v1 expects at most one active rule, found {}",
        active.len()
    );
    Ok(active.pop())
}

/// Spawn the session-level reactive weaver: a [`recompute_sidecar`] at the
/// start, then one on every advice-relevant change. Runs for as long as the
/// session lives; holds only the query engine + the shared sidecar (no engine
/// back-reference), so it is spawned lazily from `advice_children` without a
/// self-referential Arc.
///
/// Two `watch_query` streams, re-established per active-rule generation:
/// - the rule SET (`GET_ADVICE_RULES_SQL`) — a change may swap which matview is
///   active, so it breaks the inner loop to re-establish;
/// - the active rule's canonical read ([`advice_watch_sql`]) — fires on
///   suppression + scoring/lesson changes, so each batch just recomputes.
///
/// Both streams are entity-shaped (rows carry `id`), so enrichment never sees
/// an id-less junction row.
pub fn spawn_session_weaver(
    runtime: &tokio::runtime::Handle,
    query_engine: Arc<dyn holon_api::QueryEngine>,
    sidecar: AdviceSidecar,
) {
    runtime.spawn(async move { run_session_weaver(query_engine.as_ref(), &sidecar).await });
}

/// Each generation skips the first batch of both watches: it is the snapshot
/// at the open of the watch, and the compute reads after it. An ended stream
/// answers `None` again, so the wait below reports it.
async fn run_session_weaver(query_engine: &dyn holon_api::QueryEngine, sidecar: &AdviceSidecar) {
    use futures::StreamExt;
    loop {
        let mut rules_stream = match query_engine
            .watch_query(
                holon_advice::GET_ADVICE_RULES_SQL,
                QueryLanguage::HolonSql,
                HashMap::new(),
                None,
                RenderRequirements::none(),
            )
            .await
        {
            Ok(s) => s,
            Err(e) => {
                tracing::error!(
                    "advice weaver: rule-set watch not established ({e:#}); advice does not \
                     update until the next start"
                );
                recompute_sidecar(query_engine, sidecar).await;
                return;
            }
        };
        rules_stream.next().await;

        let mut data_stream = match discover_active_rule(query_engine).await {
            Ok(Some(rule)) => match query_engine
                .watch_query(
                    &advice_watch_sql(&rule.view),
                    QueryLanguage::HolonSql,
                    HashMap::new(),
                    None,
                    RenderRequirements::none(),
                )
                .await
            {
                Ok(mut s) => {
                    s.next().await;
                    Some(s)
                }
                Err(e) => {
                    tracing::warn!(
                        "advice weaver: data watch not established ({e:#}); advice will not \
                         react to suppression/scoring until the rule set changes"
                    );
                    None
                }
            },
            Ok(None) => None,
            Err(e) => {
                tracing::warn!(
                    "advice weaver: {e:#}; advice will not react to suppression/scoring until \
                     the rule set changes"
                );
                None
            }
        };

        recompute_sidecar(query_engine, sidecar).await;

        loop {
            let data_next = async {
                match data_stream.as_mut() {
                    Some(s) => s.next().await,
                    None => std::future::pending().await,
                }
            };
            tokio::select! {
                batch = rules_stream.next() => match batch {
                    Some(_) => break, // rule set changed → re-establish
                    None => {
                        tracing::warn!(
                            "advice weaver: rule-set watch ended; advice does not update until \
                             the next start"
                        );
                        return;
                    }
                },
                batch = data_next => match batch {
                    Some(_) => recompute_sidecar(query_engine, sidecar).await,
                    None => {
                        tracing::warn!(
                            "advice weaver: data watch ended; advice will not react to \
                             suppression/scoring until the rule set changes"
                        );
                        data_stream = None;
                    }
                },
            }
        }
    }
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
        use tracing::Level;
        use tracing_subscriber::prelude::*;

        use super::*;

        #[derive(Clone, Copy, Debug, PartialEq)]
        struct Rule {
            slug: u8,
            k: u8,
        }

        #[derive(Clone, Debug)]
        enum Change {
            SetRule(Option<Rule>),
            /// Adds a candidate to the view of rule `slug`, or changes its
            /// score.
            Score {
                slug: u8,
                anchor: u8,
                lesson: u8,
                score: u8,
            },
            Dismiss {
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
            RuleWatch,
            DataWatch,
            RuleRead,
            AdviceRead,
        }

        #[derive(Clone, Copy, Debug)]
        enum When {
            /// Just before the engine answers the n-th call (from 1) of a kind.
            Before(Call, usize),
            /// While the weaver waits. A `Before` whose call never comes also
            /// lands here.
            Waiting,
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
            fault: Option<Fault>,
        }

        fn view(slug: u8) -> String {
            format!("advice_rule_r{slug}")
        }

        #[derive(Clone, Debug, Default, PartialEq)]
        struct Model {
            rule: Option<Rule>,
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

        type Shown = BTreeMap<String, Vec<(String, String)>>;

        impl Model {
            fn apply(&mut self, change: &Change) {
                match *change {
                    Change::SetRule(rule) => self.rule = rule,
                    Change::Score {
                        slug,
                        anchor,
                        lesson,
                        score,
                    } => {
                        self.candidates.insert((slug, anchor, lesson), score);
                    }
                    Change::Dismiss { anchor, lesson } => {
                        self.dismissed.insert((anchor, lesson));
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

            /// The advice a user must see.
            fn advice(&self) -> Shown {
                let mut shown = Shown::new();
                let Some(rule) = self.rule else {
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
                let slugs = 0..SLUGS;
                if sql == holon_advice::GET_ADVICE_RULES_SQL {
                    Call::RuleRead
                } else if slugs.clone().any(|s| sql == advice_read_all_sql(&view(s))) {
                    Call::AdviceRead
                } else if slugs.clone().any(|s| sql == advice_watch_sql(&view(s))) {
                    Call::DataWatch
                } else {
                    panic!("the weaver sent an unknown query: {sql}")
                }
            }

            /// The rows of one query of the weaver, with the columns that the
            /// query selects. The view of a rule is there exactly as long as
            /// the rule.
            fn rows(&self, sql: &str) -> Result<Vec<DataRow>> {
                let row = |cells: Vec<(&str, String)>| -> DataRow {
                    cells
                        .into_iter()
                        .map(|(k, v)| (k.into(), Value::String(v)))
                        .collect()
                };
                let call = self.call_of(sql);
                if call == Call::RuleRead {
                    return Ok(self
                        .rule
                        .iter()
                        .map(|r| {
                            row(vec![
                                ("id", uri("rule").to_string()),
                                ("content", rule_yaml(*r)),
                            ])
                        })
                        .collect());
                }
                let Some(rule) = self.rule.filter(|r| sql.contains(&view(r.slug))) else {
                    anyhow::bail!("no such table")
                };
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

        fn rule_yaml(rule: Rule) -> String {
            let yaml = format!(
                "name: r{}\nactive: true\nanchor:\n  has_tag: task\ncandidates:\n  \
                 tag_overlap_recency:\n    source:\n      has_tag: lesson\nk: {}\n",
                rule.slug, rule.k
            );
            holon_advice::parse_discovered_rule("rule", &yaml)
                .result
                .expect("the rule of the store parses");
            yaml
        }

        struct Watch {
            sql: String,
            seen: Vec<DataRow>,
            tx: mpsc::Sender<
                holon_api::streaming::BatchWithMetadata<holon_api::streaming::EnrichedChange>,
            >,
        }

        #[derive(Default)]
        struct Store {
            model: Model,
            due: Vec<(When, Change)>,
            fault: Option<Fault>,
            watches: Vec<Watch>,
            calls: Vec<Call>,
            /// The calls that a drawn change came before.
            changed_before: BTreeSet<(Call, usize)>,
            rule_batches: usize,
            data_batches: usize,
            /// The messages of the calls the engine refused.
            refused: Vec<String>,
            fault_hit: bool,
            changed_since_fault: bool,
            rule_batch_since_fault: bool,
            stream_ended: bool,
            runaway: bool,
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
            /// Applies the change and sends one batch to each open watch whose
            /// rows it changed.
            fn change(&mut self, change: &Change) {
                let before = self.model.clone();
                self.model.apply(change);
                self.changed_since_fault |= self.fault_hit && self.model != before;
                self.watches.retain(|w| !w.tx.is_closed());
                for watch in &mut self.watches {
                    let Ok(now) = self.model.rows(&watch.sql) else {
                        continue;
                    };
                    if now == watch.seen {
                        continue;
                    }
                    watch.seen = now;
                    watch.tx.try_send(batch()).expect("the watch has room");
                    if watch.sql == holon_advice::GET_ADVICE_RULES_SQL {
                        self.rule_batches += 1;
                        self.rule_batch_since_fault |= self.fault_hit;
                    } else {
                        self.data_batches += 1;
                    }
                }
            }

            /// One generation of the weaver needs five calls, one data batch
            /// two.
            fn call_limit(&self) -> usize {
                5 * (1 + self.rule_batches) + 2 * self.data_batches
            }

            fn refuse(&mut self, why: &str) -> anyhow::Error {
                let message = format!("refusal {} ({why})", self.refused.len() + 1);
                self.refused.push(message.clone());
                anyhow::anyhow!(message)
            }

            /// Applies the changes due before this call; answers with the fault
            /// drawn for it.
            fn arrive(&mut self, call: Call) -> Option<FaultKind> {
                self.calls.push(call);
                self.runaway |= self.calls.len() > self.call_limit();
                let nth = self.calls.iter().filter(|c| **c == call).count();
                let (now, later) = std::mem::take(&mut self.due).into_iter().partition(
                    |(when, _)| matches!(when, When::Before(c, n) if (*c, *n) == (call, nth)),
                );
                self.due = later;
                let now: Vec<(When, Change)> = now;
                for (_, change) in &now {
                    self.change(change);
                    self.changed_before.insert((call, nth));
                }
                let fault = self.fault.filter(|f| (f.call, f.nth) == (call, nth))?;
                self.fault_hit = true;
                Some(fault.kind)
            }
        }

        #[derive(Default)]
        struct StoreEngine(Mutex<Store>);

        impl StoreEngine {
            /// A weaver past its call limit would never yield to the test.
            async fn stop_a_runaway(&self) {
                if self.0.lock().unwrap().runaway {
                    std::future::pending::<()>().await
                }
            }
        }

        #[async_trait::async_trait]
        impl holon_api::QueryEngine for StoreEngine {
            async fn execute_query(
                &self,
                sql: &str,
                _: QueryLanguage,
                _: HashMap<String, Value>,
                _: Option<holon_api::QueryContext>,
            ) -> Result<Vec<DataRow>> {
                let answer = {
                    let mut store = self.0.lock().unwrap();
                    let call = store.model.call_of(sql);
                    match store.arrive(call) {
                        Some(_) => Err(store.refuse("drawn")),
                        None => store
                            .model
                            .rows(sql)
                            .map_err(|e| store.refuse(&e.to_string())),
                    }
                };
                self.stop_a_runaway().await;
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
                self.stop_a_runaway().await;
                let mut store = self.0.lock().unwrap();
                let call = match store.model.call_of(sql) {
                    Call::RuleRead => Call::RuleWatch,
                    call => call,
                };
                let fault = store.arrive(call);
                if fault == Some(FaultKind::Refuse) {
                    return Err(store.refuse("drawn"));
                }
                let seen = store
                    .model
                    .rows(sql)
                    .map_err(|e| store.refuse(&e.to_string()))?;
                let (tx, rx) = mpsc::channel(64);
                if fault != Some(FaultKind::EndEmpty) {
                    tx.try_send(batch()).expect("a new watch has room");
                }
                if fault.is_some() {
                    store.stream_ended = true;
                } else {
                    store.watches.push(Watch {
                        sql: sql.to_string(),
                        seen,
                        tx,
                    });
                }
                Ok(tokio_stream::wrappers::ReceiverStream::new(rx))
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
            let fault = store.fault.filter(|_| store.fault_hit);
            let demanded: Vec<Shown> = match fault.map(|f| f.call) {
                None => vec![advice],
                Some(Call::DataWatch | Call::RuleRead | Call::AdviceRead)
                    if store.rule_batch_since_fault =>
                {
                    vec![advice]
                }
                Some(Call::AdviceRead) if store.rule_batches + store.data_batches == 0 => {
                    vec![Shown::new()]
                }
                Some(Call::AdviceRead) => vec![advice, Shown::new()],
                // No watch carries a later change to the weaver.
                Some(_) if store.changed_since_fault => return Ok(()),
                Some(Call::RuleRead) => vec![advice, Shown::new()],
                Some(Call::RuleWatch | Call::DataWatch) => vec![advice],
            };
            if demanded.contains(shown) {
                return Ok(());
            }
            Err(format!(
                "ADVICE: shown {shown:?}, demanded one of {demanded:?}"
            ))
        }

        /// One line for each refused call and each ended watch, and no other.
        fn judge_log(store: &Store, lines: &[(Level, String)]) -> Result<(), String> {
            let ended = lines.iter().filter(|(_, l)| l.contains("ended")).count();
            // A rule change replaces an ended data watch, perhaps before the
            // weaver sees the end.
            let ended_is_right = if store.stream_ended && store.rule_batches == 0 {
                ended == 1
            } else {
                ended <= usize::from(store.stream_ended)
            };
            let each_refusal_once = store
                .refused
                .iter()
                .all(|refusal| lines.iter().filter(|(_, l)| l.contains(refusal)).count() == 1);
            let rule_watch_refused = matches!(
                store.fault,
                Some(Fault {
                    call: Call::RuleWatch,
                    kind: FaultKind::Refuse,
                    ..
                })
            ) && store.fault_hit;
            let errors = lines.iter().filter(|(l, _)| *l == Level::ERROR).count();
            if ended_is_right
                && each_refusal_once
                && lines.len() == store.refused.len() + ended
                && errors == usize::from(rule_watch_refused)
            {
                return Ok(());
            }
            Err(format!(
                "LOG: refused {:?}, watch ended {}, lines {lines:?}",
                store.refused, store.stream_ended
            ))
        }

        /// The store after the run of a case that holds every property.
        fn run_case(case: &Case) -> Result<Store, String> {
            let mut model = Model::default();
            for change in &case.start {
                model.apply(change);
            }
            let engine = StoreEngine(Mutex::new(Store {
                model,
                due: case.changes.clone(),
                fault: case.fault,
                ..Store::default()
            }));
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
                        if store.runaway {
                            wrong.push(format!("RUNAWAY: calls {:?}", store.calls));
                            return;
                        }
                        let rule_watch_failed =
                            store.fault_hit && store.fault.unwrap().call == Call::RuleWatch;
                        if ended != rule_watch_failed {
                            wrong.push(format!("END: the weaver ended: {ended}"));
                        }
                        wrong.extend(judge_advice(&store, &shown(&sidecar)).err());
                        if store.due.is_empty() {
                            return;
                        }
                        let (_, change) = store.due.remove(0);
                        store.change(&change);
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

        const SLUGS: u8 = 2;

        fn change() -> impl Strategy<Value = Change> {
            let rule = (0..SLUGS, 1..=3u8).prop_map(|(slug, k)| Rule { slug, k });
            prop_oneof![
                2 => proptest::option::weighted(0.75, rule).prop_map(Change::SetRule),
                4 => (0..SLUGS, 0..2u8, 0..4u8, 0..4u8).prop_map(|(slug, anchor, lesson, score)| {
                    Change::Score { slug, anchor, lesson, score }
                }),
                2 => (0..2u8, 0..4u8).prop_map(|(anchor, lesson)| Change::Dismiss { anchor, lesson }),
                1 => (0..4u8, 0..3u8).prop_map(|(lesson, text)| Change::Retext { lesson, text }),
                1 => (0..4u8, 0..3u8).prop_map(|(lesson, at)| Change::Touch { lesson, at }),
            ]
        }

        fn call() -> impl Strategy<Value = Call> {
            prop_oneof![
                Just(Call::RuleWatch),
                Just(Call::DataWatch),
                Just(Call::RuleRead),
                Just(Call::AdviceRead),
            ]
        }

        fn case() -> impl Strategy<Value = Case> {
            let when = prop_oneof![
                2 => (call(), 1..=3usize).prop_map(|(call, nth)| When::Before(call, nth)),
                1 => Just(When::Waiting),
            ];
            let kind = prop_oneof![
                Just(FaultKind::Refuse),
                Just(FaultKind::EndEmpty),
                Just(FaultKind::EndAfterSnapshot),
            ];
            let fault =
                (call(), 1..=3usize, kind).prop_map(|(call, nth, kind)| Fault { call, nth, kind });
            (
                proptest::collection::vec(change(), 0..12),
                proptest::collection::vec((when, change()), 0..6),
                proptest::option::of(fault),
            )
                .prop_map(|(start, changes, fault)| Case {
                    start,
                    changes,
                    fault,
                })
        }

        fn fixed_cases() -> Vec<(&'static str, Case)> {
            use Change::*;
            use When::*;
            let rule = |k| SetRule(Some(Rule { slug: 0, k }));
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
            let fault = |call, nth, kind| Some(Fault { call, nth, kind });
            let case = |start, changes, fault| Case {
                start,
                changes,
                fault,
            };
            vec![
                (
                    "a dismissal before the data snapshot",
                    case(
                        with_rule(),
                        vec![(Before(Call::DataWatch, 1), dismiss.clone())],
                        None,
                    ),
                ),
                (
                    "a rule added before the rule snapshot",
                    case(lessons(), vec![(Before(Call::RuleWatch, 1), rule(2))], None),
                ),
                (
                    "a rule added between the rule snapshot and the rule search",
                    case(lessons(), vec![(Before(Call::RuleRead, 1), rule(2))], None),
                ),
                (
                    "the first rule comes while the weaver waits",
                    case(lessons(), vec![(Waiting, rule(2))], None),
                ),
                (
                    "the score of a lesson changes while the weaver waits",
                    case(with_rule(), vec![(Waiting, lesson(2, 4))], None),
                ),
                (
                    "only updated_at of a lesson changes while the weaver waits",
                    case(
                        vec![rule(1), lesson(0, 1), lesson(1, 1)],
                        vec![(Waiting, Touch { lesson: 1, at: 1 })],
                        None,
                    ),
                ),
                (
                    "the rule watch does not start",
                    case(
                        with_rule(),
                        vec![],
                        fault(Call::RuleWatch, 1, FaultKind::Refuse),
                    ),
                ),
                (
                    "the rule watch ends",
                    case(
                        with_rule(),
                        vec![],
                        fault(Call::RuleWatch, 1, FaultKind::EndAfterSnapshot),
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
                    "the rule search fails",
                    case(
                        with_rule(),
                        vec![],
                        fault(Call::RuleRead, 1, FaultKind::Refuse),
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
