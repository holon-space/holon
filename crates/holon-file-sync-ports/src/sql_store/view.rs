//! The snapshot that the core decides on, from the reads of [`Wants`].

use std::collections::BTreeMap;
use std::collections::HashSet;

use anyhow::bail;
use holon_api::EntityUri;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::PageBelow;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreVersion;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::WantedLine;
use holon_file_sync::store_port::Wants;
use holon_file_sync::types::ChangeNo;

use super::reads::Asks;
use super::reads::Kind;
use super::reads::Known;
use super::reads::Presence;
use super::reads::Read;
use super::reads::Unreadable;
use super::reads::missing;

/// The next reads for a view: first the pages, then only the lines that the
/// pages did not give.
pub(super) fn missing_for(wants: &Wants, known: &Known) -> Vec<Read> {
    let of = |ids: &mut dyn Iterator<Item = &EntityUri>, kinds: &[Kind]| {
        let asks: Asks = ids
            .flat_map(|id| kinds.iter().map(|kind| (*kind, id.clone())))
            .collect();
        missing(&asks, known)
    };
    let pages = of(&mut wants.pages.iter(), &[Kind::Down, Kind::Up, Kind::Prev]);
    if !pages.is_empty() {
        return pages;
    }
    of(
        &mut wants.lines.iter().map(|l| &l.line),
        &[Kind::Up, Kind::Prev],
    )
}

/// `held`: the number of the last change before the reads, or of a later one.
pub(super) fn view_of(
    k: &Known,
    wants: &Wants,
    version: &str,
    held: ChangeNo,
) -> anyhow::Result<StoreView> {
    let pages = wants
        .pages
        .iter()
        .map(|p| {
            let seen = page_view(k, p);
            planted_faults::fault!(
                "holon-file-sync-ports::sql-damaged-page-stops-the-look",
                readable(seen, |u| PageView::Damaged {
                    block: u.block,
                    why: u.why,
                }),
                seen
            )
        })
        .collect::<anyhow::Result<Vec<_>>>()?;
    let wanted: HashSet<&EntityUri> = wants.pages.iter().collect();
    let lines = wants
        .lines
        .iter()
        .map(|l| {
            let now = line_now(k, l, wants, &wanted, version);
            let now = planted_faults::fault!(
                "holon-file-sync-ports::sql-damaged-line-stops-the-look",
                readable(now, |_| LineNow::NotLoaded),
                now
            )?;
            Ok((l.line.clone(), now))
        })
        .collect::<anyhow::Result<BTreeMap<_, _>>>()?;
    Ok(StoreView {
        pages,
        lines,
        version: StoreVersion(version.to_string()),
        holds: vec![(StoreDoc::Global, held)],
        has_shares: false,
        older_than_known: wants.known.as_ref().is_some_and(|known| known.0 != version),
    })
}

/// `damaged` in place of the value that has a part nobody can read.
fn readable<T>(
    seen: anyhow::Result<T>,
    damaged: impl FnOnce(Unreadable) -> T,
) -> anyhow::Result<T> {
    seen.or_else(|e| e.downcast::<Unreadable>().map(damaged))
}

fn present(k: &Known, id: &EntityUri) -> anyhow::Result<bool> {
    match k.presence(id) {
        Presence::Here => Ok(true),
        Presence::Gone => Ok(false),
        Presence::NotRead => bail!("the view did not read {id}"),
    }
}

fn has_page_above(k: &Known, line: &EntityUri) -> anyhow::Result<bool> {
    for above in k.chain(line)? {
        if k.is_page(above)? {
            return Ok(true);
        }
    }
    Ok(false)
}

fn page_view(k: &Known, page: &EntityUri) -> anyhow::Result<PageView> {
    if !present(k, page)? {
        return Ok(PageView::Absent);
    }
    // First: below a circle of parents the walk down has no end.
    let above = k
        .chain(page)?
        .into_iter()
        .rev()
        .map(|id| k.block_above(id).cloned())
        .collect::<anyhow::Result<Vec<_>>>()?;
    if planted_faults::fault!(
        "holon-file-sync-ports::sql-shows-a-line-as-a-page",
        !k.is_page(page)?
            && planted_faults::fault!(
                "holon-file-sync-ports::sql-takes-each-block-above-for-a-page",
                has_page_above(k, page)?,
                !above.is_empty()
            ),
        false
    ) {
        return Ok(PageView::Absent);
    }
    let mut blocks = vec![k.stored(page)?];
    let mut below = Vec::new();
    let mut stack: Vec<&EntityUri> = k.children(page)?.into_iter().rev().collect();
    while let Some(id) = stack.pop() {
        if k.is_page(id)? {
            below.push(PageBelow {
                page: id.clone(),
                place: k.place(id)?,
            });
            continue;
        }
        blocks.push(k.stored(id)?);
        stack.extend(k.children(id)?.into_iter().rev());
    }
    Ok(PageView::Loaded {
        doc: StoreDoc::Global,
        mount: None,
        above,
        blocks,
        below,
    })
}

fn line_now(
    k: &Known,
    wanted: &WantedLine,
    wants: &Wants,
    pages: &HashSet<&EntityUri>,
    version: &str,
) -> anyhow::Result<LineNow> {
    let line = &wanted.line;
    if !present(k, line)? {
        if !wanted.in_base {
            return Ok(LineNow::NotHeld);
        }
        let contains_known = match &wants.known {
            None => planted_faults::fault!(
                "holon-file-sync-ports::sql-deleted-without-known",
                false,
                true
            ),
            Some(known) => {
                known.0 == version
                    || planted_faults::fault!(
                        "holon-file-sync-ports::sql-deleted-when-older",
                        false,
                        true
                    )
            }
        };
        return Ok(if contains_known {
            LineNow::Deleted
        } else {
            LineNow::NotHeld
        });
    }
    let here = Box::new(k.stored(line)?);
    let itself = planted_faults::fault!(
        "holon-file-sync-ports::sql-a-page-below-a-page-counts-as-a-line-of-it",
        Some(line),
        None
    );
    for above in itself.into_iter().chain(k.chain(line)?) {
        if !k.is_page(above)? {
            continue;
        }
        return Ok(if pages.contains(above) {
            LineNow::Here(here)
        } else {
            LineNow::Elsewhere {
                page: above.clone(),
                block: here,
            }
        });
    }
    Ok(LineNow::NotReachable(here))
}
