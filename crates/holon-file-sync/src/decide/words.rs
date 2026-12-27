//! What only the store has of a page that goes.

use holon_api::ENGINE_OWNED_PARAM_KEYS;
use holon_api::LossKind;
use holon_api::RenderLoss;
use holon_api::Rendered;
use holon_api::Value;

use super::Facts;
use super::StorePage;
use super::base_ids;
use super::homes::record_of_going;
use super::moved::loaded;
use super::path_of_page;
use super::shown_page;
use super::store_page;
use crate::file_port::KeptCopy;
use crate::format::Format;
use crate::lines;
use crate::record::FileRecord;
use crate::record::WhyNoFile;
use crate::store_port::BlockWrite;
use crate::store_port::PageView;
use crate::store_port::StoredBlock;
use crate::types::FileKey;
use crate::types::PageId;
use crate::types::Reason;

/// No word of the page goes in silence: its last file had each one, or the copy
/// has them. Only this module makes it, and no page goes without it.
pub(super) struct Safe(Option<KeptCopy>);

impl Safe {
    pub(super) fn copy(self) -> Option<KeptCopy> {
        self.0
    }
}

/// Nothing came into Holon since the last sync of the page.
pub(super) struct NoNews(());

/// `None`: something came, so the page stays and the user is asked.
pub(super) fn all_in_the_file(record: &FileRecord, facts: &Facts<'_>) -> Option<NoNews> {
    let news = has_news(record, facts);
    let news = planted_faults::fault!(
        "holon-file-sync::an-edit-of-holon-after-the-record-ended-goes-with-the-page",
        news,
        news && facts.record.is_some()
    );
    (!news).then_some(NoNews(()))
}

/// The last file of this page behind the own one had each word of it that these
/// writes take away.
pub(super) fn went_with_its_file(page: &PageId, facts: &Facts<'_>, writes: &[BlockWrite]) -> bool {
    let Some(row) = facts.without_file.get(page) else {
        return false;
    };
    let WhyNoFile::Going { at } = &row.why else {
        return false;
    };
    let mut view = facts.view.clone();
    (view.pages).retain(|p| loaded(p).is_some_and(|blocks| blocks[0].block.id == *page));
    let of_page = Facts {
        view: &view,
        ..*facts
    };
    let record = record_of_going(row, at);
    let Ok(whole) = whole_page(facts.format, at, store_blocks(&of_page)) else {
        return false;
    };
    let mut lost = whole.losses;
    // The line keeps each other value.
    lost.retain(|loss| {
        writes.iter().any(|write| {
            matches!(write, BlockWrite::SetField { block, field, .. }
                if *block == loss.block && field.as_str() == loss.field)
        })
    });
    let lost = planted_faults::fault!(
        "holon-file-sync::a-page-that-is-a-line-again-loses-a-value-that-no-file-shows",
        lost,
        Vec::new()
    );
    let hidden = planted_faults::fault!(
        "holon-file-sync::a-page-that-is-a-line-again-loses-the-title-that-no-file-shows",
        only_the_store_has(&record, &of_page, &lost),
        false
    );
    !has_news(&record, &of_page) && !hidden
}

impl NoNews {
    /// `copy` has the last common text. It is also kept without a reason in the
    /// page when `always`.
    pub(super) fn or_in_a_copy(
        self,
        record: &FileRecord,
        facts: &Facts<'_>,
        mut copy: KeptCopy,
        always: bool,
    ) -> Safe {
        let title = hidden_title(record, facts);
        let blocks = store_blocks(facts);
        if title && let Ok(whole) = whole_page(facts.format, &record.file, blocks) {
            copy.text = whole.text.into();
            copy.lost = whole.losses;
        }
        let keep = always
            || planted_faults::fault!(
                "holon-file-sync::a-value-that-no-file-can-hold-goes-without-a-copy",
                only_the_store_has(record, facts, &copy.lost),
                false
            );
        Safe(keep.then_some(copy))
    }
}

/// The user wants the page away. `copy`: the page as the store has it.
pub(super) fn or_in_a_copy(record: &FileRecord, facts: &Facts<'_>, copy: KeptCopy) -> Safe {
    let news = planted_faults::fault!(
        "holon-file-sync::a-text-that-no-file-had-goes-without-a-copy",
        has_news(record, facts) || only_the_store_has(record, facts, &copy.lost),
        false
    );
    Safe(news.then_some(copy))
}

fn store_blocks<'a>(facts: &Facts<'a>) -> &'a [StoredBlock] {
    match facts.view.pages.first() {
        Some(PageView::Loaded { blocks, .. }) => blocks,
        _ => &[],
    }
}

fn synced_blocks(record: &FileRecord, facts: &Facts<'_>) -> Vec<StoredBlock> {
    let (file, page) = (&record.file, &record.page);
    let now = || shown_page(facts, file, page);
    base_ids(file, page, Some(record), now, None, facts.format)
        // A base that is no page shows no line.
        .unwrap_or_default()
        .blocks
}

/// The text of the file does not show the title of the page.
fn hidden_title(record: &FileRecord, facts: &Facts<'_>) -> bool {
    let shown = shown_page(facts, &record.file, &record.page);
    match (store_blocks(facts).first(), shown.first()) {
        (Some(page), Some(shown)) => {
            let [title, shown] = [page, shown].map(|b| b.block.title());
            title != shown
                && planted_faults::fault!(
                    "holon-file-sync::a-name-in-another-spelling-hides-the-title",
                    !is_respelled(facts.format, &title, &shown),
                    true
                )
        }
        _ => false,
    }
}

/// A person who gives the file another spelling of its name leaves the title.
fn is_respelled(format: &dyn Format, title: &str, name: &str) -> bool {
    // ALLOW(ok): a title that is no file name is no spelling of one
    let key = |name: &str| Some(format.collision_key(&FileKey::parse(name).ok()?));
    key(title).is_some_and(|title| key(name) == Some(title))
}

/// Its file showed no news, and still something goes with the page: its title
/// or one of `lost`.
fn only_the_store_has(record: &FileRecord, facts: &Facts<'_>, lost: &[RenderLoss]) -> bool {
    hidden_title(record, facts) || loses_a_value(record, facts, lost)
}

/// One of `lost` is a value that a person or an agent set, and the last common
/// text does not have it.
fn loses_a_value(record: &FileRecord, facts: &Facts<'_>, lost: &[RenderLoss]) -> bool {
    let synced = synced_blocks(record, facts);
    lost.iter().any(|loss| {
        let value = |blocks: &[StoredBlock]| {
            let block = blocks.iter().find(|b| b.block.id == loss.block)?;
            lines::fields(&block.block).remove(&loss.field)
        };
        let set_by_holon = facts.format.is_layout(&loss.field)
            || planted_faults::fault!(
                "holon-file-sync::a-field-that-holon-writes-by-itself-makes-a-copy",
                ENGINE_OWNED_PARAM_KEYS.contains(&loss.field.as_str()),
                false
            );
        // FOLDNOCOPY1987: a fold alone makes no kept copy. The schema has it as
        // a field of the user. A copy for another reason names it in `lost`.
        let is_fold = planted_faults::fault!(
            "holon-file-sync::a-fold-alone-makes-a-copy",
            loss.field == holon_api::BlockWriteField::Collapsed.as_str(),
            false
        );
        let here = value(store_blocks(facts));
        !set_by_holon && !is_fold && here.is_some() && here != value(&synced)
    })
}

/// The text of a page for a kept copy. A format that takes the title from the
/// name of the file does not show a longer one: there it is the declared title.
pub(super) fn whole_page(
    format: &dyn Format,
    file: &FileKey,
    blocks: &[StoredBlock],
) -> Result<Rendered, Reason> {
    let rendered = format.render(file, blocks)?;
    let page = &blocks[0].block;
    let title = page.title();
    let shows_title = shows(format, file, &rendered.text, &title);
    if planted_faults::fault!(
        "holon-file-sync::a-copy-of-a-page-lacks-the-title-that-no-file-shows",
        shows_title,
        true
    ) {
        return Ok(rendered);
    }
    let loss = |value: String| RenderLoss {
        block: page.id.clone(),
        field: TITLE.into(),
        value,
        kind: LossKind::NoPlace,
    };
    let mut titled = blocks.to_vec();
    let declared = (titled[0].block.properties).insert(TITLE.into(), Value::String(title.clone()));
    let mut rendered = format.render(file, &titled)?;
    let holds_title = rendered.text.contains(&title);
    rendered
        .losses
        .retain(|l| l.field != TITLE || l.block != page.id);
    let lost = declared.map(|was| was.to_display_string());
    (rendered.losses).extend(
        lost.into_iter()
            .chain((!holds_title).then_some(title))
            .map(loss),
    );
    Ok(rendered)
}

fn shows(format: &dyn Format, file: &FileKey, text: &str, title: &str) -> bool {
    (format.parse(file, text)).is_ok_and(|parsed| parsed.blocks[0].block.title() == title)
}

/// The file that the page would get now shows its title.
fn a_name_shows_the_title(facts: &Facts<'_>) -> bool {
    let StorePage::Here { above, blocks, .. } = store_page(facts.view) else {
        return false;
    };
    let title = blocks[0].block.title();
    path_of_page(facts.format, facts.folder, above, blocks).is_ok_and(|file| {
        (facts.format.render(&file, blocks))
            .is_ok_and(|rendered| shows(facts.format, &file, &rendered.text, &title))
    })
}

/// The property that holds the title which a text declares.
pub(super) const TITLE: &str = "title";

/// The store has a line that the last sync did not show like this. A line that
/// it lacks is no news.
fn has_news(record: &FileRecord, facts: &Facts<'_>) -> bool {
    let page = &record.page;
    let now = shown_page(facts, &record.file, page);
    let base = synced_blocks(record, facts);
    let values = |b: &StoredBlock| {
        let mut values = lines::fields(&b.block);
        values.retain(|name, _| !facts.format.is_layout(name));
        values
    };
    // Holon renames the file for a title that a name can show.
    let new_title = hidden_title(record, facts) && a_name_shows_the_title(facts);
    if planted_faults::fault!(
        "holon-file-sync::a-title-since-the-last-sync-goes-without-a-question",
        new_title,
        false
    ) {
        return true;
    }
    let base = lines::Side::new(&base);
    // A line whose parent left the page stands below the next one up.
    let parent_now = |old: &StoredBlock| {
        let mut up = old.place.parent.clone();
        while planted_faults::fault!(
            "holon-file-sync::a-line-is-news-when-the-one-above-it-left-the-page",
            now.iter().all(|b| b.block.id != up),
            false
        ) {
            let Some(above) = base.by_id.get(&up) else {
                break;
            };
            up = above.place.parent.clone();
        }
        up
    };
    planted_faults::fault!(
        "holon-file-sync::a-page-with-a-text-that-no-file-had-goes-with-its-file",
        now.iter().any(|b| {
            base.by_id.get(&b.block.id).is_none_or(|old| {
                values(old) != values(b) || b.block.id != *page && parent_now(old) != b.place.parent
            })
        }),
        false
    )
}
