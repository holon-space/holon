//! `inv-org-render-fixed-point`.
//!
//! @pbt oracle roundtrip — render(SQL) == on-disk bytes fixed point (bounded
//!   wait for a STABLE fixed point to reject transient projection lag)
//! @pbt covers org-echo-loop — render != disk that PERSISTS, forcing
//!   re_render_all_tracked to keep rewriting the file and re-firing FSEvents
//! @pbt slips-if-removed a property-drawer / sibling round-trip asymmetry
//!   (e.g. :share-role: mount) diverges render from disk; the app spins in an
//!   FSEvent echo loop the blocks-match-ref family never sees
//!
//! Re-renders every tracked org file from the current SQL state and asserts
//! the output equals the bytes already on disk — guards against the
//! echo-suppression loop spin where `render(SQL) != disk` would force
//! `re_render_all_tracked` to write a different file on the next tick,
//! firing FSEvent, reprocessing via `on_file_changed`, and looping.
//!
//! Catches the May-2026 shared-tree mount loop where a property-drawer key
//! round-trip differed between ingestion and render. The `inv-blocks-match-ref`
//! family does NOT cover this — the parser is forgiving of property
//! ordering / sibling reordering driven by `sort_key` drift, and never
//! sees disagreement at all when the bug only manifests in a file shape
//! the reference model never generates (e.g. `:share-role: mount`).
//!
//! Capability: `SutOrgRender::snapshot_org_render_pairs` returns
//! `(path, disk, rendered)` triples, with the copies the model names left out
//! of the disk text (D229.b: the store renders a copied block into its
//! owner's file only).

use holon_pbt_core::capabilities::CopiesByFile;
use holon_pbt_core::capabilities::RefCopies;
use holon_pbt_core::capabilities::SutOrgRender;
use holon_pbt_core::capabilities::WriteHeld;
use holon_pbt_core::capabilities::copies_by_file;
use holon_pbt_core::invariant::Invariant;
use holon_pbt_core::invariant::InvariantId;
use holon_pbt_core::invariant::InvariantResult;

pub struct InvOrgRenderFixedPoint;

impl InvOrgRenderFixedPoint {
    pub const ID: InvariantId = InvariantId("inv-org-render-fixed-point");
}

#[allow(async_fn_in_trait)]
impl<R, S> Invariant<R, S> for InvOrgRenderFixedPoint
where
    R: RefCopies,
    S: SutOrgRender,
{
    fn id(&self) -> InvariantId {
        Self::ID
    }

    async fn check(&self, reference: &R, sut: &S) -> InvariantResult {
        let copies = copies_by_file(&reference.model_copies());
        let held = reference.write_held();
        // Fast path: already at the fixed point (the settle converged). This is
        // the overwhelming common case, so it must add no latency.
        if Self::first_mismatch(&Self::unheld_pairs(sut, &copies, &held).await).is_none() {
            return InvariantResult::Ok;
        }

        // A divergence here is NOT automatically an echo-loop. Prod's
        // `re_render_all_tracked` is CDC-gated and 50ms-debounced, so a
        // transient Loro->SQL projection LAG (a just-reordered sibling batch
        // whose new `sort_key` has not projected yet) self-heals in ONE render
        // pass without spinning. The echo-loop this invariant guards needs
        // render != disk to PERSIST. So model prod: bounded-wait for the render
        // to reach a STABLE fixed point (equal, and holding for a quiet floor
        // so a momentarily-equal OSCILLATION can't slip through). Fail only if
        // the divergence persists.
        use std::time::Duration;
        use std::time::Instant;
        let budget = Duration::from_secs(5);
        let stable_for = Duration::from_millis(200);
        let deadline = Instant::now() + budget;
        let mut stable_since: Option<Instant> = None;
        let mut last_fail = String::new();
        loop {
            if Instant::now() >= deadline {
                return InvariantResult::Fail(format!(
                    "[inv-org-render-fixed-point] render != disk PERSISTED for {budget:?} — not a \
                     transient projection lag but a real echo-loop / oscillation: the next \
                     re_render_all_tracked would keep rewriting the file.\n{last_fail}"
                ));
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
            let pairs = Self::unheld_pairs(sut, &copies, &held).await;
            match Self::first_mismatch(&pairs) {
                None => match stable_since {
                    Some(t) if t.elapsed() >= stable_for => return InvariantResult::Ok,
                    Some(_) => {}
                    None => stable_since = Some(Instant::now()),
                },
                Some((path, disk, rendered)) => {
                    // Still diverged (or oscillated back) — reset the stability
                    // window.
                    stable_since = None;
                    last_fail = format!(
                        "--- disk ({} bytes) [{path}] ---\n{disk}\n--- rendered from SQL ({} \
                         bytes) ---\n{rendered}",
                        disk.len(),
                        rendered.len(),
                    );
                }
            }
        }
    }
}

impl InvOrgRenderFixedPoint {
    async fn unheld_pairs<S: SutOrgRender>(
        sut: &S,
        copies: &CopiesByFile,
        held: &WriteHeld,
    ) -> Vec<(String, String, String)> {
        let mut pairs = sut.snapshot_org_render_pairs(copies).await;
        pairs.retain(|(path, _, _)| !held.holds(std::path::Path::new(path)));
        pairs
    }

    /// First `(path, disk, rendered)` whose disk bytes differ from the render,
    /// if any.
    fn first_mismatch(pairs: &[(String, String, String)]) -> Option<(&str, &str, &str)> {
        pairs.iter().find_map(|(path, disk, rendered)| {
            let written = without_share_ids(rendered);
            let same = disk == rendered || *disk == written || same_but_source_ends(disk, &written);
            (!same).then_some((path.as_str(), disk.as_str(), rendered.as_str()))
        })
    }
}

/// Blanks and empty lines that somebody leaves at the end of a source block
/// stay in the file, and the store may hold fewer of them. The other way round
/// is a mismatch.
fn same_but_source_ends(disk: &str, rendered: &str) -> bool {
    let end = "\n#+END_SRC";
    let (disk, rendered): (Vec<_>, Vec<_>) =
        (disk.split(end).collect(), rendered.split(end).collect());
    let last = rendered.len() - 1;
    let same = disk.len() == rendered.len()
        && disk[last] == rendered[last]
        && disk.iter().zip(&rendered).all(|(disk, rendered)| {
            (disk.strip_prefix(rendered)).is_some_and(|more| more.trim().is_empty())
        });
    if same {
        eprintln!(
            "[inv-org-render-fixed-point] blanks at the end of a source block only in the file"
        );
    }
    same
}

/// The file sync does not write the id of a share into a file. The render of
/// the store shows it.
fn without_share_ids(rendered: &str) -> String {
    let lines = rendered.split_inclusive('\n');
    lines
        .filter(|line| !line.starts_with(":shared-tree-id: "))
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Fixed inputs: the rule has one text and two directions.
    #[test]
    fn only_the_file_may_have_blanks_at_the_end_of_a_source_block() {
        let two = |a: &str, b: &str| {
            format!(
                "* A\n#+BEGIN_SRC yaml\nk: 2{a}\n#+END_SRC\n#+BEGIN_SRC sh\nls{b}\n#+END_SRC\n* B\n"
            )
        };
        let differs = |disk: &str, rendered: &str| {
            let pair = ("a.org".to_string(), disk.into(), rendered.into());
            InvOrgRenderFixedPoint::first_mismatch(&[pair]).is_some()
        };
        for (file, store) in [("\n", ""), (" ", ""), (" \n\n", ""), (" \n", " ")] {
            for (disk, rendered) in [
                (two(file, ""), two(store, "")),
                (two(file, " "), two(store, " ")),
                (two(" ", file), two(" ", store)),
            ] {
                assert!(!differs(&disk, &rendered));
                assert!(!differs(&disk, &disk));
                assert!(differs(&rendered, &disk));
                assert!(differs(&disk, &rendered.replace("k: 2", "k: 3")));
                assert!(differs(&disk, &rendered.replace("* B", "* B ")));
                assert!(differs(&disk.replace("* A", "* A "), &rendered));
                assert!(differs(&disk.replace("k: 2", "k: 2x"), &rendered));
            }
        }
    }
}
