//! One snapshot of the wanted pages and lines. Each doubt ends in "not
//! known": `Absent` and `Deleted` let the core remove a text.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_api::EntityUri;
use holon_file_sync::store_port::LineNow;
use holon_file_sync::store_port::PageBelow;
use holon_file_sync::store_port::PageView;
use holon_file_sync::store_port::StoreDoc;
use holon_file_sync::store_port::StoreView;
use holon_file_sync::store_port::StoredBlock;
use holon_file_sync::store_port::WantedLine;
use holon_file_sync::store_port::Wants;
use loro::TreeID;

use super::change_no;
use super::reader::Before;
use super::reader::Mount;
use super::reader::MountOf;
use super::reader::Name;
use super::reader::Reader;
use super::reader::Unreadable;
use super::version;

/// `shares_here`: the shares of which this device has a file.
pub(super) fn view(
    readers: &[Reader],
    wants: &Wants,
    shares_here: impl Fn() -> anyhow::Result<BTreeSet<String>>,
) -> anyhow::Result<StoreView> {
    let mut used = BTreeSet::new();
    let live_shares = global(readers).live_shares()?;
    let held = wants.known.as_ref().map(|known| {
        version::held(known, &live_shares, |key| {
            readers
                .iter()
                .find(|r| version::doc_key(&r.name) == key)
                .map(|r| r.raw())
        })
    });
    let older_than_known = matches!(held, Some(None));
    let empty = BTreeSet::new();
    let held = held.as_ref().and_then(Option::as_ref);
    let mounted_before = held.map_or(&empty, |known| &known.shares);
    let mut pages = Vec::new();
    for (i, page) in wants.pages.iter().enumerate() {
        // `known` is a version of the first page.
        let first = planted_faults::fault!(
            "holon-file-sync-ports::first-page-waits-for-each-share",
            i == 0,
            false
        );
        let before = if first { mounted_before } else { &empty };
        // The core names the page of a synced record or a slot as a line too.
        let is_new = planted_faults::fault!(
            "holon-file-sync-ports::a-record-without-a-version-counts-as-a-new-file",
            wants.known.is_none() && !wants.lines.iter().any(|l| l.in_base && l.line == *page),
            wants.known.is_none()
        );
        let never_here = |share: &str| -> anyhow::Result<bool> {
            let was_here = planted_faults::fault!(
                "holon-file-sync-ports::a-share-that-does-not-load-counts-as-never-here",
                shares_here()?.contains(share),
                false
            );
            Ok(is_new && !was_here)
        };
        let seen = page_view(readers, page, before, never_here, &mut used);
        pages.push(planted_faults::fault!(
            "holon-file-sync-ports::damaged-page-stops-the-look",
            readable(seen, |u| PageView::Damaged {
                block: u.block,
                why: u.why,
            })?,
            seen?
        ));
    }
    let doubtful: Vec<EntityUri> = wants
        .pages
        .iter()
        .zip(&pages)
        .filter(|(_, seen)| **seen == PageView::OrderNotKnown)
        .map(|(page, _)| page.clone())
        .collect();
    let mut lines = BTreeMap::new();
    let mut before = vec![Before::new(); readers.len()];
    for line in &wants.lines {
        let now = line_now(
            readers,
            line,
            wants,
            &doubtful,
            older_than_known,
            mounted_before,
            &mut before,
        );
        let now = planted_faults::fault!(
            "holon-file-sync-ports::damaged-line-stops-the-look",
            readable(now, |_| LineNow::NotLoaded)?,
            now?
        );
        lines.insert(line.line.clone(), now);
    }
    // A version without a document proves nothing at the next start.
    if used.is_empty()
        && planted_faults::fault!(
            "holon-file-sync-ports::view-that-finds-no-page-names-no-document",
            true,
            false
        )
    {
        used.insert(0);
    }
    // The page can have gone in the document that held it.
    if let (Some(PageView::Absent), Some(known)) = (pages.first(), held)
        && planted_faults::fault!(
            "holon-file-sync-ports::view-of-a-deleted-page-names-only-the-global-document",
            true,
            false
        )
    {
        let named = |r: &Reader| known.docs.contains_key(&version::doc_key(&r.name));
        used.extend((0..readers.len()).filter(|&i| named(&readers[i])));
    }
    let holds: Vec<_> = used
        .iter()
        .map(|&i: &usize| (readers[i].name.clone(), change_no(readers[i].raw())))
        .collect();
    Ok(StoreView {
        pages,
        lines,
        has_shares: planted_faults::fault!(
            "holon-file-sync-ports::a-view-of-a-global-page-hides-that-the-store-has-shares",
            !live_shares.is_empty(),
            holds.len() > 1
        ),
        version: version::version(
            used.into_iter()
                .map(|i| (&readers[i].name, readers[i].raw())),
            live_shares,
        ),
        holds,
        older_than_known,
    })
}

/// `damaged` in place of the value that a block with an unreadable part has.
fn readable<T>(
    seen: anyhow::Result<T>,
    damaged: impl FnOnce(Unreadable) -> T,
) -> anyhow::Result<T> {
    seen.or_else(|e| e.downcast::<Unreadable>().map(damaged))
}

pub(super) fn global<'r, 'a>(readers: &'r [Reader<'a>]) -> &'r Reader<'a> {
    assert_eq!(
        readers[0].name,
        StoreDoc::Global,
        "the global document is read first"
    );
    &readers[0]
}

/// The documents that hold `id` as a block, with its node. A share without a
/// live mount holds nothing.
fn holders(readers: &[Reader], id: &EntityUri) -> anyhow::Result<Vec<(usize, TreeID)>> {
    let mut out = Vec::new();
    for (i, r) in readers.iter().enumerate() {
        if let StoreDoc::Share(share) = &r.name
            && global(readers).mount_of(share)? == MountOf::NotLive
            && !planted_faults::fault!(
                "holon-file-sync-ports::share-without-mount-counts",
                false,
                true
            )
        {
            continue;
        }
        if let Some(node) = r.block_node(id)? {
            out.push((i, node));
        }
    }
    Ok(out)
}

/// The mount and the share whose page is `id`, when that is the container of a
/// shared block.
fn container(readers: &[Reader], id: &EntityUri) -> anyhow::Result<Option<(TreeID, String)>> {
    let g = global(readers);
    let Some(mount) = g.mounted(id)? else {
        return Ok(None);
    };
    let Name::BlockMount(_) = g.name_of(mount)? else {
        return Ok(None);
    };
    let info = holon_loro::shared_tree::read_mount_info(g.tree(), mount)?
        .expect("a node with the name of a mount is one");
    Ok(planted_faults::fault!(
        "holon-file-sync-ports::shared-block-has-no-page",
        Some((mount, info.shared_tree_id.to_string())),
        None
    ))
}

/// The page of a shared block: the row of its mount, then the document.
fn container_view(
    readers: &[Reader],
    page: &EntityUri,
    mount: TreeID,
    share: &str,
    used: &mut BTreeSet<usize>,
) -> anyhow::Result<PageView> {
    let g = global(readers);
    let doc = StoreDoc::Share(share.to_string());
    let Some(i) = readers.iter().position(|r| r.name == doc) else {
        return Ok(PageView::NotLoaded);
    };
    let MountOf::Live(_) = g.mount_of(share)? else {
        return Ok(PageView::OrderNotKnown);
    };
    let (Some(place), Some(above), Some((lines, below))) = (
        g.place(mount)?,
        g.above(mount, &EntityUri::no_parent())?,
        readers[i].below_container(page)?,
    ) else {
        return Ok(PageView::OrderNotKnown);
    };
    let mut blocks = vec![g.container_row(mount, page, share, place.clone())?];
    blocks.extend(lines);
    used.extend([0, i]);
    Ok(PageView::Loaded {
        doc,
        mount: Some(place),
        above,
        blocks,
        below,
    })
}

/// The rows of the page of a shared block and the pages below it.
pub(super) fn container_now(
    readers: &[Reader],
    page: &EntityUri,
) -> anyhow::Result<Option<(Vec<StoredBlock>, Vec<PageBelow>)>> {
    let Some((mount, share)) = container(readers, page)? else {
        return Ok(None);
    };
    let seen = container_view(readers, page, mount, &share, &mut BTreeSet::new())?;
    Ok(match seen {
        PageView::Loaded { blocks, below, .. } => Some((blocks, below)),
        _ => None,
    })
}

/// `mounted_before`: the shares that cannot hold the page, except the one that
/// is mounted as this page. `never_here`: nothing of the share was on this
/// device, so it does not hold back a file without a record.
fn page_view(
    readers: &[Reader],
    page: &EntityUri,
    mounted_before: &BTreeSet<String>,
    never_here: impl Fn(&str) -> anyhow::Result<bool>,
    used: &mut BTreeSet<usize>,
) -> anyhow::Result<PageView> {
    if let Some((mount, share)) = container(readers, page)? {
        return container_view(readers, page, mount, &share, used);
    }
    let found = holders(readers, page)?;
    let [(i, node)] = found[..] else {
        let can_hold = |m: &Mount| -> anyhow::Result<bool> {
            let Some(share) = &m.share else {
                return Ok(false);
            };
            let never_here = planted_faults::fault!(
                "holon-file-sync-ports::a-share-that-was-never-here-holds-back-a-new-file",
                never_here(share)?,
                false
            );
            Ok(m.page.as_ref() == Some(page) || !(mounted_before.contains(share) || never_here))
        };
        return Ok(if found.is_empty() {
            match missing(readers, page, &[], can_hold)? {
                Missing::NotLoaded => PageView::NotLoaded,
                Missing::NotKnown => PageView::OrderNotKnown,
                Missing::Gone => PageView::Absent,
            }
        } else {
            PageView::OrderNotKnown
        });
    };
    let r = &readers[i];
    if planted_faults::fault!(
        "holon-file-sync-ports::loro-shows-a-line-as-a-page",
        !r.is_page(node)?
            && planted_faults::fault!(
                "holon-file-sync-ports::loro-takes-each-block-above-for-a-page",
                match r.page_of(node)? {
                    Ok(page) => page.is_some() || r.container().is_some(),
                    Err(()) => false,
                },
                r.parent(r.shown(node)?).is_some()
            ),
        false
    ) {
        used.insert(i);
        return Ok(PageView::Absent);
    }
    let Some((blocks, below)) = r.subtree(node)? else {
        return Ok(PageView::OrderNotKnown);
    };
    let (mount, above) = match &r.name {
        StoreDoc::Share(id) => {
            let g = global(readers);
            let MountOf::Live(m) = g.mount_of(id)? else {
                return Ok(PageView::OrderNotKnown);
            };
            let (Some(place), Some(mut above)) =
                (g.place(m)?, g.above(m, &EntityUri::no_parent())?)
            else {
                return Ok(PageView::OrderNotKnown);
            };
            if let Some(container) = r.container() {
                above.push(g.container_above(m, container, id, &place.parent)?);
            }
            let top = above
                .last()
                .map_or_else(EntityUri::no_parent, |b| b.id.clone());
            let Some(inside) = r.above(node, &top)? else {
                return Ok(PageView::OrderNotKnown);
            };
            above.extend(planted_faults::fault!(
                "holon-file-sync-ports::above-stops-at-the-mount",
                inside,
                vec![]
            ));
            used.insert(0);
            (Some(place), above)
        }
        StoreDoc::Global | StoreDoc::Layout => {
            let Some(above) = r.above(node, &EntityUri::no_parent())? else {
                return Ok(PageView::OrderNotKnown);
            };
            (None, above)
        }
    };
    used.insert(i);
    Ok(PageView::Loaded {
        doc: r.name.clone(),
        mount,
        above,
        blocks,
        below,
    })
}

/// `doubtful`: the wanted pages whose view says nothing about their lines.
/// `mounted_before`: the shares that [`Wants::known`] names as mounted.
/// `before`: one for each reader.
fn line_now(
    readers: &[Reader],
    wanted: &WantedLine,
    wants: &Wants,
    doubtful: &[EntityUri],
    older: bool,
    mounted_before: &BTreeSet<String>,
    before: &mut [Before],
) -> anyhow::Result<LineNow> {
    let line = &wanted.line;
    let on_page = |page: EntityUri, block: Box<StoredBlock>| {
        if wants.pages.contains(&page) {
            LineNow::Here(block)
        } else {
            LineNow::Elsewhere { page, block }
        }
    };
    if let Some((mount, share)) = container(readers, line)? {
        let g = global(readers);
        let Some(place) = g.place_in(mount, &mut before[0])? else {
            return Ok(LineNow::NotHeld);
        };
        let row = g.container_row(mount, line, &share, place)?;
        return Ok(on_page(line.clone(), Box::new(row)));
    }
    let found = holders(readers, line)?;
    let [(i, node)] = found[..] else {
        if !found.is_empty() {
            return Ok(LineNow::NotHeld);
        }
        let known = planted_faults::fault!(
            "holon-file-sync-ports::deleted-without-known",
            wants.known.is_some(),
            true
        );
        let older =
            planted_faults::fault!("holon-file-sync-ports::deleted-when-older", older, false);
        if !known || older {
            return Ok(LineNow::NotHeld);
        }
        let in_base = planted_faults::fault!(
            "holon-file-sync-ports::deleted-not-in-base",
            wanted.in_base,
            true
        );
        // A share that was mounted already in `known` cannot hold a line of
        // it, unless the share holds a wanted page.
        let can_hold = |m: &Mount| {
            let wanted = planted_faults::fault!(
                "holon-file-sync-ports::own-share-does-not-count",
                m.page.as_ref().is_some_and(|p| wants.pages.contains(p)),
                false
            );
            Ok(!planted_faults::fault!(
                "holon-file-sync-ports::each-unloaded-share-counts",
                m.share.as_ref().is_some_and(|s| mounted_before.contains(s)) && !wanted,
                false
            ))
        };
        return Ok(match missing(readers, line, doubtful, can_hold)? {
            Missing::NotLoaded => LineNow::NotLoaded,
            Missing::NotKnown => LineNow::NotHeld,
            Missing::Gone if in_base => LineNow::Deleted,
            Missing::Gone => LineNow::NotHeld,
        });
    };
    let r = &readers[i];
    let Some(place) = r.place_in(node, &mut before[i])? else {
        return Ok(LineNow::NotHeld);
    };
    let Ok(mut page) = r.page_of(node)? else {
        return Ok(LineNow::NotHeld);
    };
    if let (None, StoreDoc::Share(_)) = (&page, &r.name) {
        let Some(container) = r.container() else {
            return Ok(LineNow::NotHeld);
        };
        page = Some(container.clone());
    }
    let block = Box::new(StoredBlock {
        block: r.read_block(node, line, &place.parent)?,
        place,
    });
    Ok(match page {
        None => LineNow::NotReachable(block),
        Some(page) => on_page(page, block),
    })
}

enum Missing {
    /// A mount places a share that is not loaded: it can hold it.
    NotLoaded,
    NotKnown,
    /// In no document, and every document that can hold it is read.
    Gone,
}

/// Why the page or line `id` that no document holds is not there. A live mount
/// that places it, or one of `doubtful` that no document holds, is a proof
/// against `Gone`. A mount of
/// a share that is not loaded counts when `can_hold` says so. Reads every live
/// node of each document, so only for what is not found.
fn missing(
    readers: &[Reader],
    id: &EntityUri,
    doubtful: &[EntityUri],
    can_hold: impl Fn(&Mount) -> anyhow::Result<bool>,
) -> anyhow::Result<Missing> {
    let loaded: BTreeSet<&str> = readers
        .iter()
        .filter_map(|r| match &r.name {
            StoreDoc::Share(id) => Some(id.as_str()),
            _ => None,
        })
        .collect();
    let mut not_loaded = false;
    let mut unsettled = false;
    let mut unnamed = false;
    let mut inside_a_share = false;
    let mut placed = false;
    let mut placed_doubtful = false;
    for r in readers {
        let whole = r.whole()?;
        for page in whole.mounts.iter().filter_map(|m| m.page.as_ref()) {
            placed |= r.name == StoreDoc::Global && page == id;
            if doubtful.contains(page) {
                let mut held = false;
                for inner in readers {
                    held |= inner.block_node(page)?.is_some();
                }
                placed_doubtful |= !held;
            }
        }
        if r.name != StoreDoc::Global {
            for m in &whole.mounts {
                inside_a_share |= m.page.as_ref() == Some(id);
                for inner in readers {
                    if matches!(&inner.name, StoreDoc::Share(s) if Some(s) == m.share.as_ref()) {
                        inside_a_share |= inner.block_node(id)?.is_some();
                    }
                }
            }
        }
        unsettled |= whole.unsettled;
        unnamed |= whole.unnamed_mount;
        for m in &whole.mounts {
            not_loaded |= m.share.as_deref().is_some_and(|s| !loaded.contains(s)) && can_hold(m)?;
        }
    }
    let not_loaded = planted_faults::fault!(
        "holon-file-sync-ports::absent-with-unloaded-share",
        not_loaded,
        false
    );
    let unsettled = planted_faults::fault!(
        "holon-file-sync-ports::absent-when-unsettled",
        unsettled,
        false
    );
    let unnamed = planted_faults::fault!(
        "holon-file-sync-ports::absent-with-unnamed-mount",
        unnamed,
        false
    );
    let inside_a_share = planted_faults::fault!(
        "holon-file-sync-ports::absent-when-mounted-inside-a-share",
        inside_a_share,
        false
    );
    let placed = planted_faults::fault!(
        "holon-file-sync-ports::absent-with-a-live-mount",
        placed,
        false
    );
    let placed_doubtful = planted_faults::fault!(
        "holon-file-sync-ports::deleted-with-a-doubtful-page",
        placed_doubtful,
        false
    );
    Ok(if not_loaded {
        Missing::NotLoaded
    } else if unsettled || unnamed || inside_a_share || placed || placed_doubtful {
        Missing::NotKnown
    } else {
        Missing::Gone
    })
}
