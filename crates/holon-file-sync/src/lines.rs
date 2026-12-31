//! The meaning of each line of one page: the file, the last sync and the store,
//! compared value by value. Pure.

use std::cell::OnceCell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::VecDeque;

use holon_api::BlockWriteField;
use holon_api::BlockWriteFieldError;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::content_canonical::without_end_blanks;
use holon_api::link_parser::PageId as PathId;

use crate::decide::folder::without_ending;
use crate::format::Merge;
use crate::format::MergeEnd;
use crate::format::Parsed;
use crate::record::LineNote;
use crate::record::NewId;
use crate::record::Overruled;
use crate::store_port::BlockWrite;
use crate::store_port::Expect;
use crate::store_port::LineNow;
use crate::store_port::PageBelow;
use crate::store_port::Place;
use crate::store_port::StoredBlock;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::TextHash;
use crate::types::WallTime;

/// The page of a file whose own text names no page: the one that a link to its
/// path finds, on each device. A name such as `doc:x` is no page path.
pub(crate) fn page_of_file(file: &FileKey) -> PageId {
    PathId::for_path(without_ending(file))
        .map_or_else(|_| hashed(file.as_str()), PathId::into_entity_uri)
}

/// The next id for this file, when another page has `taken`.
pub(crate) fn page_after(file: &FileKey, taken: &PageId) -> PageId {
    PathId::for_path_beside(without_ending(file), taken)
        .map_or_else(|_| hashed(taken.as_str()), PathId::into_entity_uri)
}

fn hashed(text: &str) -> PageId {
    EntityUri::block(&format!("page-{}", short_hash(text)))
}

fn short_hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex()[..32].to_string()
}

/// The blocks of a parsed text with their lasting ids: the page id of the
/// record, the ids that earlier reads gave, and new ones made from the file,
/// the text and the place of the line.
#[derive(Debug, Default)]
pub(crate) struct WithIds {
    pub blocks: Vec<StoredBlock>,
    /// The ids that the text does not hold yet.
    pub new_ids: Vec<NewId>,
    /// Each id that was looked up in the store for a new line.
    pub asked: Vec<LineId>,
    /// The ids of equal lines that lines without an id took.
    pub taken: BTreeSet<LineId>,
    /// The lines that `exchange` gave another id: the id of each one, and the
    /// one that it has by its text.
    pub by_text: BTreeMap<LineId, LineId>,
}

/// What says which line a line without an id is.
#[derive(Default)]
pub(crate) struct Known<'a> {
    /// The ids that were given to the lines of exactly this text.
    pub given: &'a [NewId],
    /// Another text of the file.
    pub text: &'a [StoredBlock],
    /// The lines of `text` that had no id in it.
    pub text_without_id: &'a [NewId],
    /// The page of the store, as its file would show it. A line is one of it
    /// only below the same parent: an equal text at another place can be a
    /// stranger.
    pub store: &'a [StoredBlock],
    /// The lines that another file shows now.
    pub elsewhere: BTreeSet<LineId>,
}

#[derive(Clone, Copy)]
struct Row<'a> {
    at: usize,
    depth: usize,
    /// Which line it stands below, see [`above`].
    above: &'a str,
    line: &'a StoredBlock,
    /// The id that a line of the file holds.
    held: Option<&'a LineId>,
    /// The line had no id in its text.
    without_id: bool,
    /// Its written id is the one of an earlier line.
    second: bool,
}

/// The lines of both texts between two pairs.
type Gap<'a> = (Vec<Row<'a>>, Vec<Row<'a>>);

/// The depth of each block; the page first.
fn depths(blocks: &[StoredBlock]) -> Vec<usize> {
    let mut of: BTreeMap<&LineId, usize> = BTreeMap::new();
    let mut out = Vec::with_capacity(blocks.len());
    for b in blocks {
        let depth = of.get(&b.place.parent).map_or(0, |d| d + 1);
        of.insert(&b.block.id, depth);
        out.push(depth);
    }
    out
}

/// The lines below each parent, by their index.
fn below(blocks: &[StoredBlock]) -> BTreeMap<&LineId, Vec<usize>> {
    let mut out: BTreeMap<&LineId, Vec<usize>> = BTreeMap::new();
    for (at, b) in blocks.iter().enumerate().skip(1) {
        out.entry(&b.place.parent).or_default().push(at);
    }
    out
}

/// What says for each block which line it stands below, the same in two texts:
/// the id of the parent, or its text and what it stands below.
fn above<'a>(
    blocks: &'a [StoredBlock],
    id: &dyn Fn(usize, &'a StoredBlock) -> Option<&'a LineId>,
) -> Vec<String> {
    let mut keys: BTreeMap<&LineId, String> = BTreeMap::new();
    let mut out = Vec::with_capacity(blocks.len());
    for (at, b) in blocks.iter().enumerate() {
        let parent = keys.get(&b.place.parent).cloned().unwrap_or_default();
        let own = match id(at, b) {
            _ if at == 0 => String::new(),
            Some(id) => id.to_string(),
            None => short_hash(&format!("{parent}\0{}", b.block.content)),
        };
        keys.insert(&b.block.id, own);
        out.push(planted_faults::fault!(
            "holon-file-sync::equal-lines-below-two-parents-are-one-by-their-order",
            parent,
            String::new()
        ));
    }
    out
}

/// The text of a line with its values.
fn whole(line: &StoredBlock) -> String {
    let values = fields(&line.block);
    let sorted: BTreeMap<_, _> = values.iter().map(|(k, v)| (k, sorted(v))).collect();
    format!("{sorted:?}")
}

/// Equal for equal values: a map prints its keys in an order of its own.
fn sorted(value: &Value) -> String {
    planted_faults::fault!(
        "holon-file-sync::two-lines-with-one-map-are-not-equal",
        match value {
            Value::Object(map) => {
                format!(
                    "{:?}",
                    map.iter()
                        .map(|(k, v)| (k, sorted(v)))
                        .collect::<BTreeMap<_, _>>()
                )
            }
            Value::Array(items) => format!("{:?}", items.iter().map(sorted).collect::<Vec<_>>()),
            value => format!("{value:?}"),
        },
        format!("{value:?}")
    )
}

#[derive(PartialEq, Eq, PartialOrd, Ord, Hash)]
enum Key<'a> {
    Held(&'a LineId),
    Whole(&'a str, String),
    Below(&'a str, &'a str),
    Text(Option<usize>, &'a str),
}

type KeyOf = for<'a> fn(&Row<'a>) -> Key<'a>;

/// Lines below the same parent, the most equal ones first.
const BELOW_ONE_PARENT: [KeyOf; 2] = [
    |r| Key::Whole(r.above, whole(r.line)),
    |r| Key::Below(r.above, &r.line.block.content),
];

/// Lines at one place between two pairs.
const IN_ONE_GAP: [KeyOf; 2] = [
    |r| Key::Text(Some(r.depth), &r.line.block.content),
    |r| Key::Text(None, &r.line.block.content),
];

/// Pairs of lines, in the order of both texts: as many as possible by the first
/// key, and between these by the next one.
fn align<'a>(
    file: &[Row<'a>],
    text: &[Row<'a>],
    keys: &[KeyOf],
    out: &mut Vec<(usize, LineId)>,
    gaps: &mut Vec<Gap<'a>>,
) {
    let (Some((key, less)), false, false) = (keys.split_first(), file.is_empty(), text.is_empty())
    else {
        let free = |rows: &[Row<'a>]| rows.iter().filter(|r| r.held.is_none()).copied().collect();
        gaps.push((free(file), free(text)));
        return;
    };
    let key_of = |r| match r {
        &Row { held: Some(id), .. } => Key::Held(id),
        r => key(r),
    };
    let file_keys: Vec<Key<'_>> = file.iter().map(key_of).collect();
    let text_keys: Vec<Key<'_>> = text.iter().map(key_of).collect();
    let (mut f, mut t) = (0, 0);
    for op in similar::capture_diff_slices(similar::Algorithm::Myers, &file_keys, &text_keys) {
        if let similar::DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            align(&file[f..old_index], &text[t..new_index], less, out, gaps);
            (f, t) = (old_index + len, new_index + len);
            let equal = file[old_index..f].iter().zip(&text[new_index..t]);
            out.extend(
                equal
                    .filter(|(f, _)| f.held.is_none())
                    .map(|(f, t)| (f.at, t.line.block.id.clone())),
            );
        }
    }
    align(&file[f..], &text[t..], less, out, gaps);
}

/// The lines that only moved: whole equal lines, in the order of both texts,
/// first the ones below the same parent. They leave the gaps.
fn moved_lines(gaps: &mut [Gap<'_>]) -> Vec<(usize, LineId)> {
    let mut out = Vec::new();
    for one_parent in [true, false] {
        let key = |r: &Row<'_>| (one_parent.then(|| r.above.to_string()), whole(r.line));
        let mut left: BTreeMap<_, VecDeque<&LineId>> = BTreeMap::new();
        for r in gaps.iter().flat_map(|(_, text)| text) {
            left.entry(key(r)).or_default().push_back(&r.line.block.id);
        }
        let mut found = BTreeSet::new();
        for (file, _) in gaps.iter_mut() {
            file.retain(|r| {
                let id = left.get_mut(&key(r)).and_then(VecDeque::pop_front);
                out.extend(id.map(|id| (r.at, id.clone())));
                found.extend(id);
                id.is_none()
            });
        }
        for (_, text) in gaps.iter_mut() {
            text.retain(|r| !found.contains(&r.line.block.id));
        }
    }
    out
}

/// The known line that each line of the file without an id is.
/// `last_text`: `text` is the last text of the file, not the page of the store.
fn pairs(file: &[Row<'_>], text: &[Row<'_>], last_text: bool) -> Vec<(usize, LineId)> {
    let (mut out, mut gaps, mut rest) = (Vec::new(), Vec::new(), Vec::new());
    align(file, text, &BELOW_ONE_PARENT, &mut out, &mut gaps);
    planted_faults::fault!(
        "holon-file-sync::a-line-without-an-id-that-moved-is-a-new-line",
        out.extend(moved_lines(&mut gaps)),
        ()
    );
    for (file, text) in &gaps {
        align(file, text, &IN_ONE_GAP, &mut out, &mut rest);
    }
    if planted_faults::fault!(
        "holon-file-sync::a-line-of-the-store-is-a-changed-line-of-the-file",
        last_text,
        true
    ) {
        planted_faults::fault!(
            "holon-file-sync::a-changed-line-without-an-id-is-a-new-line",
            out.extend(changed_lines(&rest)),
            ()
        );
    }
    out
}

/// The lines whose text changed: as many in the file as in the text at one
/// place, each at its depth. A line that only moved is none of them. A program
/// can write an earlier id over the one that a line got, so a second line can
/// also be a line that had its own id.
fn changed_lines(gaps: &[Gap<'_>]) -> Vec<(usize, LineId)> {
    fn content<'a>(r: &Row<'a>) -> &'a str {
        &r.line.block.content
    }
    let in_file: BTreeSet<&str> = gaps
        .iter()
        .flat_map(|(file, _)| file)
        .map(content)
        .collect();
    let in_text: BTreeSet<&str> = gaps
        .iter()
        .flat_map(|(_, text)| text)
        .map(content)
        .collect();
    let mut out = Vec::new();
    for (file, text) in gaps {
        let file: Vec<_> = file
            .iter()
            .filter(|r| !in_text.contains(content(r)))
            .collect();
        let second = file.iter().any(|r| r.second);
        let text: Vec<_> = text
            .iter()
            .filter(|r| (r.without_id || second) && !in_file.contains(content(r)))
            .collect();
        let depths = |rows: &[&Row<'_>]| rows.iter().map(|r| r.depth).collect::<Vec<_>>();
        if depths(&file) == depths(&text) {
            let same = file
                .iter()
                .zip(text)
                .filter(|(f, t)| f.second || t.without_id);
            out.extend(same.map(|(f, t)| (f.at, t.line.block.id.clone())));
        }
    }
    out
}

/// Gives lines of the file other known lines, and returns these. When Holon
/// changed or deleted the line that an unchanged line of the file is, and the
/// file takes the word from each equal line, the word would stand nowhere: the
/// line of the file is one of those. A changed line that was this one is a new
/// line then. `line_at`: the known line that a line of the file is, `None` when
/// it stays that one. `can_be`: the text does not say that a line of the file
/// is not this equal line.
#[expect(clippy::type_complexity, reason = "two rules of the one caller")]
fn exchange<'a>(
    blocks: &[StoredBlock],
    known: &Known<'a>,
    line_at: &dyn Fn(usize, &BTreeMap<usize, LineId>) -> Option<LineId>,
    can_be: &dyn Fn(usize, &LineId) -> bool,
    own: &mut BTreeMap<usize, LineId>,
    used: &mut BTreeSet<LineId>,
) -> Vec<LineId> {
    type KeyOfLine = fn(&StoredBlock) -> String;
    let words: KeyOfLine = |b| b.block.content.clone();
    let by_id = |blocks: &'a [StoredBlock]| -> BTreeMap<&'a LineId, &'a StoredBlock> {
        blocks.iter().map(|b| (&b.block.id, b)).collect()
    };
    let (last, store) = (by_id(known.text), by_id(known.store));
    let stands = |b: &StoredBlock, key: KeyOfLine| {
        (store.get(&b.block.id)).is_some_and(|now| key(now) == key(b))
    };
    let page = &blocks[0];
    let empty = StoredBlock {
        block: holon_api::Block::new_text(page.block.id.clone(), page.block.parent_id.clone(), ""),
        place: page.place.clone(),
    };
    let mut out = Vec::new();
    let steps = planted_faults::fault!(
        "holon-file-sync::a-line-without-an-id-stays-with-a-changed-line-of-the-same-words",
        vec![whole as KeyOfLine, words],
        vec![whole as KeyOfLine]
    );
    let with_changed = planted_faults::fault!(
        "holon-file-sync::a-line-without-an-id-does-not-take-a-line-that-the-file-changed",
        vec![false, true],
        vec![false]
    );
    for key in steps {
        let lines: Vec<(usize, LineId)> = (1..blocks.len())
            .filter_map(|at| Some((at, line_at(at, own)?)))
            .filter(|(_, id)| last.contains_key(id))
            .collect();
        // A line with its written id stays that line when the file changed it.
        let line_of: BTreeMap<&LineId, usize> = (lines.iter())
            .filter(|(at, _)| own.contains_key(at))
            .map(|(at, id)| (id, *at))
            .collect();
        // The equal lines that the file takes the word from, each with its
        // changed line: first the ones that are not in the file.
        let mut free: BTreeMap<String, VecDeque<(&LineId, Option<usize>)>> = BTreeMap::new();
        for changed in &with_changed {
            for b in &known.text[1..] {
                let id = &b.block.id;
                let line = line_of.get(id).copied();
                let goes = match line {
                    Some(at) => *changed && words(&blocks[at]) != words(b),
                    None => !changed && !used.contains(id),
                };
                // A line that Holon changed in any way does not go with the
                // file.
                let unchanged = planted_faults::fault!(
                    "holon-file-sync::a-line-without-an-id-is-a-line-whose-value-holon-changed",
                    whole as KeyOfLine,
                    key
                );
                if goes && stands(b, unchanged) && !known.elsewhere.contains(id) {
                    free.entry(key(b)).or_default().push_back((id, line));
                }
            }
        }
        for (at, id) in &lines {
            let before = last[id];
            let word = key(before);
            if key(&blocks[*at]) != word || word == key(&empty) || stands(before, key) {
                continue;
            }
            let taken = free.get_mut(&word).and_then(|equal| {
                let n = (equal.iter())
                    .position(|(other, line)| line.is_some() || can_be(*at, other))?;
                equal.remove(n)
            });
            if let Some((other, line)) = taken {
                if let Some(line) = line {
                    own.remove(&line);
                }
                own.insert(*at, other.clone());
                used.insert(other.clone());
                out.push(other.clone());
            }
        }
    }
    out
}

/// The id of a line that shows this written id after `n` other lines, and does
/// not hold it.
pub(crate) fn second_id(written: &LineId, n: usize) -> LineId {
    EntityUri::block(&format!(
        "second-{}",
        short_hash(&format!("{}\0{n}", written.as_str()))
    ))
}

type Equals<'a> = dyn Fn(&StoredBlock, &NewId) -> bool + 'a;

/// The known second line that each of these is, all with one written id: the
/// equal ones, or the ones with their number.
fn second_lines<'a>(
    written: &LineId,
    mut lines: Vec<(usize, &StoredBlock)>,
    known: &Known<'a>,
    by_number: bool,
    is_free: &dyn Fn(&LineId) -> bool,
) -> Vec<(usize, &'a LineId)> {
    let mut left: Vec<&'a NewId> = (0..=known.text_without_id.len())
        .filter_map(|n| {
            let place = second_id(written, n);
            known.text_without_id.iter().find(|k| k.place == place)
        })
        .filter(|k| is_free(&k.id))
        .collect();
    let line_of = |id: &LineId| known.text.iter().find(|b| b.block.id == *id);
    let equals: [&Equals<'_>; 3] = [
        &|b, k| line_of(&k.id).is_some_and(|l| fields(&l.block) == fields(&b.block)),
        &|b, k| k.text == TextHash::of(&b.block.content),
        &|b, k| k.place == b.block.id,
    ];
    let equals = planted_faults::fault!(
        "holon-file-sync::a-second-line-is-the-one-with-its-number",
        if by_number {
            &equals[2..]
        } else {
            &equals[..2]
        },
        &equals[2..]
    );
    let mut out = Vec::new();
    for equal in equals {
        lines.retain(|(at, b)| match left.iter().position(|k| equal(b, k)) {
            Some(n) => {
                out.push((*at, &left.remove(n).id));
                false
            }
            None => true,
        });
    }
    out
}

/// Which one of several equal lines.
type Which<'a> = dyn Fn(Vec<usize>) -> usize + 'a;

/// The id that the text shows at this line, or the made one of a line without.
fn written(parsed: &Parsed, at: usize) -> &LineId {
    let id = &parsed.blocks[at].block.id;
    planted_faults::fault!(
        "holon-file-sync::a-second-line-has-the-id-that-the-parser-made",
        parsed.seconds.get(id).unwrap_or(id),
        id
    )
}

/// Which of these lines, all with one written id, holds it: the one that held
/// it in this text, else the one that is equal to the known line with this id,
/// else the first one that is no known second line. `line`: the known line, and
/// which one of several equal ones it is.
fn holder(
    parsed: &Parsed,
    lines: &[usize],
    known: &Known<'_>,
    line: Option<(&StoredBlock, &Which<'_>)>,
) -> usize {
    let first = lines[0];
    if first == 0 || lines.len() == 1 {
        return first;
    }
    let block = |at: usize| &parsed.blocks[at].block;
    let written = written(parsed, first);
    let text = |at: usize| TextHash::of(&block(at).content);
    let is_second = |ids: &[NewId], n: usize, at: usize| {
        ids.iter()
            .any(|k| k.place == second_id(written, n) && k.text == text(at))
    };
    let given = |(n, at): (usize, &usize)| is_second(known.given, n, *at);
    let is_recorded = planted_faults::fault!(
        "holon-file-sync::a-record-does-not-say-which-line-holds-an-id",
        lines.iter().enumerate().any(given),
        false
    );
    if is_recorded && let Some(n) = (0..lines.len()).find(|n| !given((*n, &lines[*n]))) {
        return lines[n];
    }
    let find = |is: &dyn Fn(usize) -> bool| lines.iter().copied().find(|at| is(*at));
    line.and_then(|(l, best)| {
        let equal = |is: &dyn Fn(usize) -> bool| {
            let equal: Vec<usize> = lines.iter().copied().filter(|at| is(*at)).collect();
            (!equal.is_empty()).then(|| best(equal))
        };
        equal(&|at| fields(&l.block) == fields(block(at)))
            .or_else(|| equal(&|at| l.block.content == block(at).content))
    })
    .or_else(|| {
        find(&|at| {
            (0..=known.text_without_id.len()).all(|n| !is_second(known.text_without_id, n, at))
        })
    })
    .unwrap_or(first)
}

/// The lines below this one, each with its depth and its values.
fn section(
    blocks: &[StoredBlock],
    depths: &[usize],
    at: usize,
) -> Vec<(usize, BTreeMap<String, Value>)> {
    (at + 1..blocks.len())
        .take_while(|n| depths[*n] > depths[at])
        .map(|n| (depths[n] - depths[at], fields(&blocks[n].block)))
        .collect()
}

/// The line that holds each written id. `lines`: those with each id, `parents`
/// and `file_depths`: of each line of the text.
fn holders<'a>(
    parsed: &Parsed,
    lines: &BTreeMap<&'a LineId, Vec<usize>>,
    parents: &[usize],
    file_depths: &[usize],
    known: &Known<'_>,
) -> BTreeMap<&'a LineId, usize> {
    let mut out: BTreeMap<&LineId, usize> = lines.iter().map(|(id, at)| (*id, at[0])).collect();
    let mut several: BTreeMap<&LineId, &Vec<usize>> = lines
        .iter()
        .filter(|(_, at)| at.len() > 1)
        .map(|(id, at)| (*id, at))
        .collect();
    if several.is_empty() {
        return out;
    }
    let known_depths = depths(known.text);
    // A known parent comes before the lines below it.
    for (n, line) in known.text.iter().enumerate().skip(1) {
        let Some((id, same)) = several.remove_entry(&line.block.id) else {
            continue;
        };
        let best = |mut equal: Vec<usize>| {
            let mut narrow = |is: &dyn Fn(usize) -> bool| {
                if equal.iter().any(|at| is(*at)) {
                    equal.retain(|at| is(*at));
                }
            };
            let of_known = section(known.text, &known_depths, n);
            planted_faults::fault!(
                "holon-file-sync::the-first-of-several-equal-lines-holds-the-id",
                {
                    narrow(&|at| out.get(&line.place.parent) == Some(&parents[at]));
                    narrow(&|at| section(&parsed.blocks, file_depths, at) == of_known);
                },
                ()
            );
            equal[0]
        };
        let at = holder(parsed, same, known, Some((line, &best)));
        out.insert(id, at);
    }
    for (id, same) in several {
        out.insert(id, holder(parsed, same, known, None));
    }
    out
}

/// The blocks with the ids that the text shows, each at the line that holds it,
/// and the ids of the other lines that show one of these or the id of the page:
/// each of them gets an id from the written one and its number.
fn apart(
    parsed: &Parsed,
    page: &PageId,
    known: &Known<'_>,
) -> (Vec<StoredBlock>, BTreeSet<LineId>) {
    let mut index: BTreeMap<&LineId, usize> = BTreeMap::new();
    // The lines with each written id. The page holds its own two: the one that
    // the text names, and the one of the record.
    let mut lines: BTreeMap<&LineId, Vec<usize>> = BTreeMap::new();
    lines.insert(&parsed.blocks[0].block.id, vec![0]);
    planted_faults::fault!(
        "holon-file-sync::a-line-can-hold-the-id-of-the-page-of-the-record",
        {
            lines.entry(page).or_insert_with(|| vec![0]);
        },
        ()
    );
    let mut parents = vec![0; parsed.blocks.len()];
    let mut neighbours = vec![None; parsed.blocks.len()];
    let mut depths = vec![0; parsed.blocks.len()];
    for (at, b) in parsed.blocks.iter().enumerate() {
        if at > 0 {
            // Both are lines of the text before this one.
            parents[at] = index[&b.place.parent];
            neighbours[at] = b.place.after.as_ref().map(|after| index[after]);
            depths[at] = depths[parents[at]] + 1;
            lines.entry(written(parsed, at)).or_default().push(at);
        }
        let earlier = index.insert(&b.block.id, at);
        assert_eq!(earlier, None, "two lines with the id {}", b.block.id);
    }
    let holders = holders(parsed, &lines, &parents, &depths, known);
    let mut blocks = parsed.blocks.clone();
    let mut seconds = BTreeSet::new();
    for (id, same) in &lines {
        let holder = planted_faults::fault!(
            "holon-file-sync::the-first-line-with-an-id-always-holds-it",
            holders[id],
            same[0]
        );
        for (n, &at) in same.iter().enumerate().filter(|(_, at)| **at > 0) {
            blocks[at].block.id = if at == holder {
                (*id).clone()
            } else {
                let id = second_id(id, n);
                seconds.insert(id.clone());
                id
            };
        }
    }
    for at in 1..blocks.len() {
        let parent = planted_faults::fault!(
            "holon-file-sync::a-line-below-a-second-line-stands-below-the-first-one",
            parents[at],
            lines[written(parsed, parents[at])][0]
        );
        let parent = blocks[parent].block.id.clone();
        let after = neighbours[at].map(|n: usize| blocks[n].block.id.clone());
        blocks[at].block.parent_id = parent.clone();
        blocks[at].place = Place { parent, after };
    }
    (blocks, seconds)
}

/// A new line can get the id. `None`: the store was not asked for it yet.
fn free(lines: &BTreeMap<LineId, LineNow>, id: &LineId) -> Option<bool> {
    Some(match lines.get(id)? {
        // A share that cannot be loaded holds this id only if Holon took in
        // exactly this line, lost its record and shared it since the sync.
        LineNow::NotHeld | LineNow::NotLoaded => true,
        // An earlier read of this text made the line, and nothing in the text
        // says so: its record is lost, or the text is from before the id was
        // written into the page.
        LineNow::Here(_) => true,
        _ => false,
    })
}

pub(crate) fn rename(blocks: &mut [StoredBlock], ids: &BTreeMap<LineId, LineId>) {
    for StoredBlock { block, place } in blocks {
        for id in [&mut block.id, &mut block.parent_id, &mut place.parent]
            .into_iter()
            .chain(&mut place.after)
        {
            if let Some(new) = ids.get(id) {
                *id = new.clone();
            }
        }
    }
}

/// The lines whose id in the text is the one of the line that they were copied
/// from, until Holon writes their own id.
fn copies_with_an_own_id(
    blocks: &[StoredBlock],
    without_id: &dyn Fn(&LineId) -> bool,
    known: &Known<'_>,
) -> Vec<NewId> {
    let written: BTreeMap<&LineId, &StoredBlock> = (blocks[1..].iter())
        .filter(|b| !without_id(&b.block.id))
        .map(|b| (&b.block.id, b))
        .collect();
    let mut found: BTreeMap<&LineId, NewId> = BTreeMap::new();
    for n in known.given.iter().chain(known.text_without_id) {
        if let Some(line) = written.get(&n.place)
            && !written.contains_key(&n.id)
        {
            found.entry(&n.place).or_insert_with(|| NewId {
                text: TextHash::of(&line.block.content),
                ..n.clone()
            });
        }
    }
    found.into_values().collect()
}

/// `store`: `None` gives the first id that the file does not hold to each new
/// line, without a look into the store.
pub(crate) fn with_ids(
    file: &FileKey,
    page: &PageId,
    parsed: &Parsed,
    known: &Known<'_>,
    make_new: bool,
    store: Option<&BTreeMap<LineId, LineNow>>,
) -> WithIds {
    let (mut blocks, seconds) = apart(parsed, page, known);
    let own_ids = planted_faults::fault!(
        "holon-file-sync::a-copy-loses-its-own-id-before-the-file-has-it",
        copies_with_an_own_id(
            &blocks,
            &|id| parsed.without_id.contains(id) || seconds.contains(id),
            known
        ),
        Vec::new()
    );
    let names = own_ids.iter().map(|n| (n.place.clone(), n.id.clone()));
    rename(&mut blocks, &names.collect());
    let page_place = blocks[0].block.id.clone();
    let mut ids: BTreeMap<EntityUri, EntityUri> = BTreeMap::new();
    ids.insert(page_place, page.clone());
    let mut asked: Vec<LineId> = own_ids.iter().map(|n| n.id.clone()).collect();
    let mut new_ids = own_ids;
    let mut taken = BTreeSet::new();
    let mut exchanged: Vec<(usize, LineId)> = Vec::new();
    let is_second = |b: &StoredBlock| seconds.contains(&b.block.id);
    let has_id = |b: &StoredBlock| !parsed.without_id.contains(&b.block.id) && !is_second(b);
    let mut used: BTreeSet<EntityUri> = blocks
        .iter()
        .skip(1)
        .filter(|b| has_id(b))
        .map(|b| b.block.id.clone())
        .collect();
    // The known lines that the lines of the file without an id are.
    let mut own: BTreeMap<usize, EntityUri> = BTreeMap::new();
    for (at, b) in blocks.iter().enumerate().skip(1) {
        let text = TextHash::of(&b.block.content);
        if let Some(n) = known.given.iter().find(|n| {
            !has_id(b) && n.place == b.block.id && n.text == text && !used.contains(&n.id)
        }) {
            used.insert(n.id.clone());
            own.insert(at, n.id.clone());
        }
    }
    let given: BTreeSet<usize> = own.keys().copied().collect();
    let mut find_seconds =
        |by_number: bool, own: &mut BTreeMap<usize, EntityUri>, used: &mut BTreeSet<EntityUri>| {
            let mut seconds_of: BTreeMap<&LineId, Vec<(usize, &StoredBlock)>> = BTreeMap::new();
            for (at, b) in blocks
                .iter()
                .enumerate()
                .filter(|(at, b)| is_second(b) && !own.contains_key(at))
            {
                seconds_of
                    .entry(written(parsed, at))
                    .or_default()
                    .push((at, b));
            }
            for (written, lines) in seconds_of {
                let found = planted_faults::fault!(
                    "holon-file-sync::a-second-line-is-a-new-one-in-each-text",
                    second_lines(written, lines, known, by_number, &|id| !used.contains(id)),
                    Vec::new()
                );
                for (at, id) in found {
                    used.insert(id.clone());
                    asked.push(id.clone());
                    taken.insert(id.clone());
                    own.insert(at, id.clone());
                }
            }
        };
    find_seconds(false, &mut own, &mut used);
    let find = |file: &[(usize, usize)],
                text: &[(usize, usize)],
                known_blocks: &[StoredBlock],
                last_text: bool,
                own: &mut BTreeMap<usize, EntityUri>,
                used: &mut BTreeSet<EntityUri>| {
        let with_seconds = planted_faults::fault!(
            "holon-file-sync::a-second-line-is-never-a-line-that-had-its-own-id",
            last_text
                || planted_faults::fault!(
                    "holon-file-sync::a-second-line-that-the-page-has-already-is-a-new-one",
                    true,
                    false
                ),
            false
        );
        let held = |at: usize, line| {
            own.get(&at)
                .or_else(|| has_id(line).then_some(&line.block.id))
        };
        let left_out = |line| !with_seconds && is_second(line);
        let file_above = above(&blocks, &|at, line| {
            held(at, line).or_else(|| left_out(line).then_some(&line.block.id))
        });
        let text_above = above(known_blocks, &|_, line| used.get(&line.block.id));
        let file: Vec<Row<'_>> = file
            .iter()
            .filter(|(at, _)| own.contains_key(at) || !left_out(&blocks[*at]))
            .map(|&(at, depth)| {
                let line = &blocks[at];
                Row {
                    at,
                    depth,
                    above: &file_above[at],
                    line,
                    held: held(at, line),
                    without_id: !has_id(line),
                    second: is_second(line),
                }
            })
            .collect();
        let text: Vec<Row<'_>> = text
            .iter()
            .map(|&(at, depth)| {
                let line = &known_blocks[at];
                let id = &line.block.id;
                let without_id = known.text_without_id.iter().any(|n| n.id == *id);
                Row {
                    at,
                    depth,
                    above: &text_above[at],
                    line,
                    held: used.get(id),
                    without_id,
                    second: false,
                }
            })
            .collect();
        let pairs = planted_faults::fault!(
            "holon-file-sync::a-line-without-an-id-always-gets-a-new-id",
            planted_faults::fault!(
                "holon-file-sync::a-line-without-an-id-is-the-one-with-its-index-and-text",
                pairs(&file, &text, last_text),
                (file.iter().filter(|f| f.held.is_none()))
                    .filter_map(|f| {
                        let t = text.iter().find(|t| t.at == f.at && t.held.is_none())?;
                        (t.line.block.content == f.line.block.content)
                            .then(|| (f.at, t.line.block.id.clone()))
                    })
                    .collect()
            ),
            Vec::new()
        );
        let ids: Vec<EntityUri> = pairs.iter().map(|(_, id)| id.clone()).collect();
        used.extend(ids.iter().cloned());
        own.extend(pairs);
        ids
    };
    if !known.text.is_empty() {
        let all = |blocks: &[StoredBlock]| -> Vec<(usize, usize)> {
            depths(blocks).into_iter().enumerate().skip(1).collect()
        };
        let (file, text) = (all(&blocks), all(known.text));
        let mut ids = find(&file, &text, known.text, true, &mut own, &mut used);
        find_seconds(true, &mut own, &mut used);
        // Only a text that a person can have saved shows an old id: `make_new`.
        let line_at = |at: usize, own: &BTreeMap<usize, LineId>| {
            let line = &blocks[at];
            let can = planted_faults::fault!(
                "holon-file-sync::a-line-with-a-written-id-never-takes-an-equal-line",
                make_new || !has_id(line),
                parsed.without_id.contains(&line.block.id)
            );
            if !can || given.contains(&at) {
                return None;
            }
            let written = || has_id(line).then_some(&line.block.id);
            own.get(&at).or_else(written).cloned()
        };
        // A line that had no own id in the last text, or a text that shows one
        // id on several lines.
        let can_be = |at: usize, other: &LineId| {
            planted_faults::fault!(
                "holon-file-sync::an-equal-line-that-went-with-its-own-id-stands",
                !has_id(&blocks[at])
                    || known.text_without_id.iter().any(|n| n.id == *other)
                    || (parsed.seconds.values()).any(|id| id == written(parsed, at)),
                true
            )
        };
        let before = own.clone();
        ids.extend(planted_faults::fault!(
            "holon-file-sync::a-line-without-an-id-is-the-first-of-its-equal-lines",
            exchange(&blocks, known, &line_at, &can_be, &mut own, &mut used),
            Vec::new()
        ));
        asked.extend(ids.iter().cloned());
        taken.extend(ids);
        // A line without an entry in `before` had the id that it shows.
        exchanged.extend((own.iter()).filter_map(|(&at, id)| {
            let by_text = before.get(&at).unwrap_or(&blocks[at].block.id);
            (by_text != id).then(|| (at, by_text.clone()))
        }));
        exchanged.extend(before.into_iter().filter(|(at, _)| !own.contains_key(at)));
    }
    let in_store = below(known.store);
    let mut in_file = if in_store.is_empty() {
        BTreeMap::new()
    } else {
        below(&blocks)
    };
    for (at, stored) in blocks.iter().enumerate().skip(1) {
        let place = &stored.block.id;
        let parent = ids
            .get(&stored.place.parent)
            .unwrap_or(&stored.place.parent);
        // The first line below its parent.
        if let Some(siblings) = in_file.remove(&stored.place.parent)
            && let Some(text) = in_store.get(parent)
        {
            let flat = |lines: &[usize]| lines.iter().map(|&at| (at, 0)).collect::<Vec<_>>();
            let ids = find(
                &flat(&siblings),
                &flat(text),
                known.store,
                false,
                &mut own,
                &mut used,
            );
            asked.extend(ids.iter().cloned());
            taken.extend(ids);
        }
        if has_id(stored) && !own.contains_key(&at) {
            continue;
        }
        let text = TextHash::of(&stored.block.content);
        let id = match own.remove(&at) {
            Some(id) => id,
            None if make_new || is_second(stored) => {
                let mut salt = 0u32;
                loop {
                    let (id, lasting) = planted_faults::fault!(
                        "holon-file-sync::f35-new-ids-are-made-again-at-each-read",
                        (
                            EntityUri::block(&format!(
                                "line-{}",
                                short_hash(&format!(
                                    "{}\0{}\0{}\0{at}\0{salt}",
                                    file.as_str(),
                                    stored.block.content,
                                    place.as_str()
                                ))
                            )),
                            true
                        ),
                        (
                            holon_api::identity_minting::MintedId::random().into_entity_uri(),
                            false
                        )
                    );
                    if !used.contains(&id) {
                        let free = match store {
                            Some(lines) if lasting => {
                                asked.push(id.clone());
                                free(lines, &id).unwrap_or(true)
                            }
                            _ => true,
                        };
                        if free {
                            used.insert(id.clone());
                            break id;
                        }
                    }
                    salt += 1;
                }
            }
            None => place.clone(),
        };
        // The id that the text shows, also at a line that had its own one.
        let renamed = new_ids
            .iter()
            .position(|n| has_id(stored) && n.id == *place);
        let shown = renamed.map_or_else(|| place.clone(), |n| new_ids.remove(n).place);
        new_ids.push(NewId {
            place: shown,
            id: id.clone(),
            text,
        });
        ids.insert(place.clone(), id);
    }
    rename(&mut blocks, &ids);
    let by_text = (exchanged.into_iter())
        .map(|(at, id)| (blocks[at].block.id.clone(), id))
        .collect();
    WithIds {
        blocks,
        new_ids,
        asked,
        taken,
        by_text,
    }
}

/// The lines of `here` that move, so that it has the order of `there`: all but
/// the longest row of lines that stand in the same order in both. Both texts
/// hold the same ids, each one time.
pub(crate) fn lines_that_move<'a>(here: &[&'a LineId], there: &[&LineId]) -> BTreeSet<&'a LineId> {
    let at: BTreeMap<&LineId, usize> = there.iter().copied().zip(0..).collect();
    let at = Vec::from_iter(here.iter().map(|id| at[id]));
    // For each length: the end of the row of this length that ends first.
    let mut ends: Vec<usize> = Vec::new();
    let mut before = Vec::new();
    for (n, place) in at.iter().enumerate() {
        let length = ends.partition_point(|end| at[*end] < *place);
        before.push(length.checked_sub(1).map(|shorter| ends[shorter]));
        match ends.get_mut(length) {
            Some(end) => *end = n,
            None => ends.push(n),
        }
    }
    let row = std::iter::successors(ends.last().copied(), |n| before[*n]);
    let stay: BTreeSet<usize> = row.collect();
    (here.iter().zip(0..))
        .filter(|(_, n)| !stay.contains(n))
        .map(|(id, _)| *id)
        .collect()
}

/// One side of a page: its blocks by id, the page first.
pub(crate) struct Side<'a> {
    pub order: Vec<&'a StoredBlock>,
    pub by_id: BTreeMap<&'a LineId, &'a StoredBlock>,
    /// The number of each block in `order`.
    at: BTreeMap<&'a LineId, usize>,
}

impl<'a> Side<'a> {
    pub fn new(blocks: &'a [StoredBlock]) -> Self {
        Self {
            order: blocks.iter().collect(),
            by_id: blocks.iter().map(|b| (&b.block.id, b)).collect(),
            at: blocks.iter().map(|b| &b.block.id).zip(0..).collect(),
        }
    }

    /// A page text in another order than [`in_store_order`] has lines that
    /// count as moved by Holon.
    fn assert_store_order(&self) {
        let mut last = BTreeMap::new();
        debug_assert!(
            self.lines().all(|b| {
                let rank = b.block.content_type.parse_order_rank();
                last.insert(&b.place.parent, rank) <= Some(rank)
            }),
            "no store gives this order: {:?}",
            Vec::from_iter((self.order.iter()).map(|b| (
                b.block.content_type,
                &b.block.id,
                &b.place
            )))
        );
    }

    pub fn lines(&self) -> impl Iterator<Item = &'a StoredBlock> + '_ {
        self.order.iter().skip(1).copied()
    }

    /// The page first, then the lines.
    fn ids(&self) -> impl DoubleEndedIterator<Item = &'a LineId> + '_ {
        self.order.iter().map(|b| &b.block.id)
    }

    pub fn has(&self, id: &LineId) -> bool {
        self.by_id.contains_key(id)
    }

    /// The same lines at the same places. The parser gives each block the time
    /// of the clock, so two reads of one text are not equal.
    pub fn reads_as(&self, other: &Side<'_>) -> bool {
        self.order.len() == other.order.len()
            && (self.order.iter().zip(&other.order)).all(|(a, b)| {
                a.block.id == b.block.id
                    && a.place == b.place
                    && have_equal_fields(&a.block, &b.block)
            })
    }

    pub fn parent(&self, id: &LineId) -> Option<&'a LineId> {
        self.by_id.get(id).map(|b| &b.place.parent)
    }

    /// The numbers of the parent of each of these lines and of the line itself.
    fn numbers_with_parent(&self, lines: &[&LineId]) -> Vec<Option<(usize, usize)>> {
        let place = |id: &&LineId| {
            let parent = planted_faults::fault!(
                "holon-file-sync::lines-below-two-parents-have-an-order",
                self.at[self.parent(id)?],
                0
            );
            Some((parent, self.at[*id]))
        };
        lines.iter().map(place).collect()
    }

    /// The number of each of these lines in this text. `None`: it does not
    /// stand below this parent here.
    fn numbers(&self, lines: &[&LineId], parent: &LineId) -> Vec<Option<usize>> {
        let number = |id: &&LineId| (self.parent(id) == Some(parent)).then(|| self.at[*id]);
        lines.iter().map(number).collect()
    }

    /// The lines that have a group, group after group.
    fn row<G: Ord>(&self, group: &dyn Fn(&LineId) -> Option<G>) -> Vec<&'a LineId> {
        let ids = self.lines().map(|b| &b.block.id);
        let mut row = Vec::from_iter(ids.filter_map(|id| Some((group(id)?, id))));
        planted_faults::fault!(
            "holon-file-sync::the-lines-of-all-parents-are-one-row",
            row.sort_by(|a, b| a.0.cmp(&b.0)),
            ()
        );
        row.into_iter().map(|(_, id)| id).collect()
    }

    /// The lines that stand at another place in `other`: below another parent,
    /// or outside the longest row of lines that stand below this parent in the
    /// same order in both texts.
    pub fn moved(&self, other: &Side<'_>) -> BTreeSet<&'a LineId> {
        self.assert_store_order();
        other.assert_store_order();
        let stand_alike = |(a, b): (&StoredBlock, &StoredBlock)| {
            a.block.id == b.block.id && a.place.parent == b.place.parent
        };
        if self.order.len() == other.order.len() && self.lines().zip(other.lines()).all(stand_alike)
        {
            return BTreeSet::new();
        }
        let same_parent =
            |id: &LineId| (self.parent(id)).filter(|parent| other.parent(id) == Some(*parent));
        let out = planted_faults::fault!(
            "holon-file-sync::a-line-beside-a-moved-neighbour-counts-as-moved",
            lines_that_move(&self.row(&same_parent), &other.row(&same_parent)),
            {
                let common = |id: &LineId| self.has(id) && other.has(id);
                let (here, there) = (self.places(&common), other.places(&common));
                let ids = self.lines().map(|b| &b.block.id);
                ids.filter(|id| there.get(*id).is_some_and(|place| *place != here[*id]))
                    .collect()
            }
        );
        self.lines()
            .map(|b| &b.block.id)
            .filter(|id| other.has(id) && (same_parent(id).is_none() || out.contains(id)))
            .collect()
    }

    /// The line stands below another parent than in `other`, or the other way
    /// round with any line that stands below this parent in both texts. When
    /// two lines change places, a person can have moved each of them, and
    /// [`Side::moved`] names only one.
    /// A line that only came out from below one that left the text did not
    /// move.
    fn changed_place(&self, line: &LineId, other: &Side<'_>) -> bool {
        let parent_that_stands = |id: &LineId| {
            let mut above = other.parent(id)?;
            while planted_faults::fault!(
                "holon-file-sync::a-line-whose-parent-was-cut-counts-as-moved",
                !self.has(above),
                false
            ) {
                above = other.parent(above)?;
            }
            Some(above)
        };
        let same_parent = |id: &LineId| {
            (self.parent(id)).filter(|parent| parent_that_stands(id) == Some(*parent))
        };
        let Some(parent) = same_parent(line) else {
            return true;
        };
        let is_before = |text: &Side<'_>, id: &LineId| text.at[id] < text.at[line];
        planted_faults::fault!(
            "holon-file-sync::only-a-line-of-the-smallest-set-of-moves-counts-as-moved",
            (self.lines().map(|b| &b.block.id)).any(|id| {
                same_parent(id) == Some(parent) && is_before(self, id) != is_before(other, id)
            }),
            self.moved(other).contains(line)
        )
    }

    /// Parent and the nearest sibling before it that `common` holds, so that a
    /// new or deleted neighbour does not count as a move.
    pub fn places(&self, common: &dyn Fn(&LineId) -> bool) -> BTreeMap<LineId, Place> {
        self.assert_store_order();
        let mut last: BTreeMap<&EntityUri, &EntityUri> = BTreeMap::new();
        let mut out = BTreeMap::new();
        for b in self.lines() {
            let parent = &b.place.parent;
            out.insert(
                b.block.id.clone(),
                Place {
                    parent: parent.clone(),
                    after: last.get(parent).map(|a| (*a).clone()),
                },
            );
            if common(&b.block.id) {
                last.insert(parent, &b.block.id);
            }
        }
        out
    }
}

/// The values of a block that a write can set, by the name of the field, in the
/// form of [`BlockWrite::SetField`].
pub fn fields(block: &holon_api::block::Block) -> BTreeMap<String, Value> {
    let mut out: BTreeMap<String, Value> = BTreeMap::new();
    for (key, value) in block.to_storage_row() {
        if key.as_ref() == "properties" || writable(&key).is_none() {
            continue;
        }
        out.insert(key.to_string(), value);
    }
    planted_faults::fault!(
        "holon-file-sync::lists-and-flags-go-to-the-store-in-their-storage-form",
        out.extend(lists_and_flags(block)),
        ()
    );
    for (key, value) in &block.properties {
        // A property that no write can name (another device, an empty name)
        // stays as the store holds it.
        if BlockWriteField::parse(key).is_ok() {
            out.insert(key.clone(), value.clone());
        }
    }
    out.retain(|_, v| !matches!(v, Value::Null));
    out
}

/// [`fields`] of both blocks are equal. Most lines of a page did not change,
/// and to compare the blocks is much faster than to build their fields.
pub(crate) fn have_equal_fields(
    one: &holon_api::block::Block,
    other: &holon_api::block::Block,
) -> bool {
    let holon_api::block::Block {
        id: _,
        parent_id: _,
        created_at: _,
        updated_at: _,
        tags,
        requires,
        advice_suppressed,
        contributes_to,
        content,
        content_type,
        source_language,
        source_name,
        properties,
        marks,
        collapsed,
        widget_only,
        block_type,
    } = one;
    let are_equal = *content == other.content
        && planted_faults::fault!(
            "holon-file-sync::an-edit-of-a-property-counts-as-no-edit",
            *properties == other.properties,
            true
        )
        && *tags == other.tags
        && *requires == other.requires
        && *advice_suppressed == other.advice_suppressed
        && *contributes_to == other.contributes_to
        && *content_type == other.content_type
        && *source_language == other.source_language
        && *source_name == other.source_name
        && *marks == other.marks
        && *collapsed == other.collapsed
        && *widget_only == other.widget_only
        && *block_type == other.block_type;
    are_equal || fields(one) == fields(other)
}

/// The drawer at the top of an org file, as `org_props::FILE_PROPERTIES` of
/// `holon-org-format` names it: a JSON object in one string.
const DRAWER: &str = "_file_properties";
const DRAWER_KEY: &str = "_file_properties/";

/// As [`fields`], but each key of the drawer is a value of its own, and
/// [`DRAWER`] is the list of its keys in their order. A drawer that is no JSON
/// object stays as it is.
fn split_fields(block: &holon_api::block::Block) -> BTreeMap<String, Value> {
    split_drawer(fields(block))
}

fn split_drawer(mut out: BTreeMap<String, Value>) -> BTreeMap<String, Value> {
    let Some(Value::String(text)) = out.get(DRAWER) else {
        return out;
    };
    let Ok(json) = Value::Json(text.clone()).try_into_json() else {
        return out;
    };
    let Some(drawer) = json.as_object() else {
        return out;
    };
    let keys = drawer.keys().cloned().map(Value::String).collect();
    out.insert(DRAWER.to_string(), Value::Array(keys));
    for (key, value) in drawer {
        let value = match value.as_str() {
            Some(text) => Value::String(text.to_string()),
            None => Value::Json(value.to_string()),
        };
        out.insert(format!("{DRAWER_KEY}{key}"), value);
    }
    out
}

/// The keys of the drawer in their order. `None`: no drawer that can be read.
fn drawer_keys(split: &BTreeMap<String, Value>) -> Option<Vec<&str>> {
    let Some(Value::Array(keys)) = split.get(DRAWER) else {
        return None;
    };
    let names = keys.iter().map(Value::as_string);
    let names = names.collect::<Option<_>>();
    Some(names.expect("split_fields() lists names"))
}

fn drawer_text(keys: &[&str], values: &BTreeMap<&str, Value>) -> Value {
    let json = |value: Value| value.try_into_json().expect("a value from JSON");
    let mut drawer = json(Value::Object(Default::default()));
    let map = drawer.as_object_mut().expect("an empty object");
    for key in keys {
        map.insert(key.to_string(), json(values[key].clone()));
    }
    Value::String(drawer.to_string())
}

/// The store keeps no order of these lists: the same ids are the same value.
fn sets(block: &mut holon_api::block::Block) -> [&mut Vec<EntityUri>; 3] {
    [
        &mut block.requires,
        &mut block.advice_suppressed,
        &mut block.contributes_to,
    ]
}

/// `blocks`, and each list with the ids that it has in `text` has their order
/// there too.
pub(crate) fn sets_as_in(mut blocks: Vec<StoredBlock>, text: &Side<'_>) -> Vec<StoredBlock> {
    let ids = |list: &[EntityUri]| list.iter().cloned().collect::<BTreeSet<_>>();
    for b in &mut blocks {
        let Some(old) = text.by_id.get(&b.block.id) else {
            continue;
        };
        let mut old = old.block.clone();
        for (now, old) in sets(&mut b.block).into_iter().zip(sets(&mut old)) {
            if ids(now) == ids(old) {
                now.clone_from(old);
            }
        }
    }
    blocks
}

fn lists_and_flags(block: &holon_api::block::Block) -> [(String, Value); 6] {
    let uris = |list: &[EntityUri]| {
        let list = list.iter().map(ToString::to_string);
        planted_faults::fault!(
            "holon-file-sync::the-order-of-a-list-that-the-store-does-not-keep-counts",
            Value::Array(
                (list.collect::<BTreeSet<_>>().into_iter())
                    .map(Value::String)
                    .collect()
            ),
            Value::Array(list.map(Value::String).collect())
        )
    };
    let tags = block.tags.iter().cloned().map(Value::String).collect();
    [
        ("tags", Value::Array(tags)),
        ("requires", uris(&block.requires)),
        ("advice_suppressed", uris(&block.advice_suppressed)),
        ("contributes_to", uris(&block.contributes_to)),
        ("collapsed", Value::Boolean(block.collapsed)),
        ("widget_only", Value::Boolean(block.widget_only)),
    ]
    .map(|(key, value)| (key.to_string(), value))
}

/// `None`: the name is no value of the line but its place, its id or a value
/// that the store keeps itself.
fn writable(key: &str) -> Option<BlockWriteField> {
    match BlockWriteField::parse(key) {
        Ok(field) => Some(field),
        Err(
            BlockWriteFieldError::Private { .. }
            | BlockWriteFieldError::OrderKey(_)
            | BlockWriteFieldError::StorageInternal(_),
        ) => None,
        Err(e @ (BlockWriteFieldError::WholeBag(_) | BlockWriteFieldError::Empty)) => {
            panic!("a block field {key:?} that no write can name: {e}")
        }
    }
}

pub(crate) struct Brought<'a> {
    pub text: Side<'a>,
    /// The lines that no other text has.
    pub new: BTreeSet<&'a LineId>,
    /// `text` has lines of a take-in, not only the title of the last sync.
    pub by_take_in: bool,
}

/// How the meaning of each line is decided.
pub(crate) struct Rules<'a> {
    /// `false` while the store can hold a newer text of this file, and for a
    /// slot: an absent line is no deletion then.
    pub deletes: bool,
    /// A line of this text that the file lacks was deleted in the file. The
    /// base, or the last sync when the store does not have it any more. With
    /// `before_write`: only a line that both texts have.
    pub deleted_from: Option<&'a Side<'a>>,
    /// The store can hold lines of this file that the base does not show: a
    /// value of the store that the file replaces goes to a kept copy, unless
    /// the line is the same in the store, the base and the text before the open
    /// write.
    pub keep_replaced: bool,
    /// The last sync of the page, when the file is a copy that was saved later:
    /// a value of it goes without a kept copy when the copy has all its words.
    pub copied_from: Option<&'a Side<'a>>,
    /// The text of the page before an open write.
    pub before_write: Option<&'a Side<'a>>,
    /// In a doubt: what a take-in of an older text of this file brought. It
    /// goes with the newer text, without a kept copy.
    pub brought: Option<&'a Brought<'a>>,
    /// An old value in the page can be a new one of the user: the file text
    /// goes to a kept copy.
    pub old_in_doubt: bool,
    /// The base is the old text of a slot. The page is newer: a line of the
    /// base that the store does not hold was deleted since.
    pub slot: bool,
    /// The text is of a slot that was taken in before, and a person saved the
    /// page after it. Nobody can tell an undo from a program that never read
    /// the line, so the value of the page goes to a kept copy.
    pub page_saved_later: bool,
    /// See [`crate::record::SlotRow::back`].
    pub back: &'a BTreeSet<LineId>,
    /// The lines whose word of the base a person chose after a slot replaced it
    /// in the store, as the slot shows them. `None`: no row has that text now.
    pub chosen_later: &'a BTreeMap<LineId, Option<StoredBlock>>,
    /// Nothing says which values and places of the file are edits: those of the
    /// store stand.
    pub store_stands: bool,
    /// The store can hold a take-in that was stopped, and the file another text
    /// since: a line or value of the file that equals the base can be one that
    /// the user brought back.
    pub brought_back: bool,
    /// The store can hold a take-in of exactly this text: Holon can have
    /// deleted a line that only the file has.
    pub tried_before: bool,
    /// See [`WithIds::by_text`].
    pub by_text: &'a BTreeMap<LineId, LineId>,
    /// No deletion in the file reaches this line.
    pub stays: &'a dyn Fn(&LineId) -> bool,
    /// The line of the store as the file would show it now. `None`: the page
    /// cannot be rendered, or its text lacks the line.
    pub shown: &'a dyn Fn(&LineId) -> Option<StoredBlock>,
    /// As `shown`, but another line that cannot be rendered does not hide this
    /// one.
    pub shown_alone: &'a dyn Fn(&LineId) -> Option<StoredBlock>,
    /// The line in the text of each other slot of the page that was taken in
    /// already.
    pub in_slots: &'a dyn Fn(&LineId) -> Vec<InSlot>,
    /// The store has it below a line that waits, and the user took it off. The
    /// page is given without the lines that wait.
    pub comes_off: &'a dyn Fn(&LineId) -> bool,
    /// See `Format::is_layout`.
    pub is_layout: &'a dyn Fn(&str) -> bool,
    /// See `Format::without_page_id`.
    pub without_page_id: &'a dyn Fn(&str, &Value) -> Option<Value>,
    pub merge: &'a dyn Merge,
    /// The time of each block that this take-in creates.
    pub now: WallTime,
}

pub(crate) struct InSlot {
    pub line: StoredBlock,
    /// The text of the slot was saved after the text of this job.
    pub saved_later: bool,
}

#[derive(Default)]
pub(crate) struct Meaning {
    pub writes: Vec<BlockWrite>,
    pub expects: Vec<Expect>,
    /// A value of the file did not land: the file text goes to a kept copy.
    pub file_loses: bool,
    /// The first line of which both sides changed the same word. The store
    /// keeps its line.
    pub same_word: Option<LineId>,
    /// A value of the store was replaced: the store text goes to a kept copy.
    pub store_loses: bool,
    pub notes: Vec<LineNote>,
    /// The lines that the user edited, moved, extended or deleted in the file
    /// since the base. A note about one of them ends.
    pub touched: BTreeSet<LineId>,
    /// The lines that the file lacks and that stay, see [`LineNote::Lacking`].
    pub lacking: BTreeSet<LineId>,
    /// See [`crate::decide::Plan::met`].
    pub met: BTreeSet<LineId>,
}

#[cfg(test)]
thread_local! {
    /// How often the search for deleted lines looked at a line.
    static VISITED: std::cell::Cell<usize> = const { std::cell::Cell::new(0) };
}

fn visit() {
    #[cfg(test)]
    VISITED.set(VISITED.get() + 1);
}

/// The parent of each line after the change.
struct Tree<'a> {
    page: &'a LineId,
    parent: BTreeMap<LineId, LineId>,
    /// The lines that go to their place in the file.
    by_file: BTreeSet<&'a LineId>,
}

impl Tree<'_> {
    fn lives(&self, id: &LineId) -> bool {
        id == self.page || self.parent.contains_key(id)
    }

    /// `id` is `top` or stands below it.
    fn within<'s>(&'s self, mut id: &'s LineId, top: &LineId) -> bool {
        loop {
            if id == top {
                return true;
            }
            match self.parent.get(id) {
                Some(p) => id = p,
                None => return false,
            }
        }
    }

    /// `ids` and every line above one of them.
    fn with_above<'s>(&'s self, ids: impl Iterator<Item = &'s LineId>) -> BTreeSet<&'s LineId> {
        let mut out = BTreeSet::new();
        for mut id in ids {
            // What stands above a line of `out` is in it already.
            while planted_faults::fault!(
                "holon-file-sync::each-deleted-line-walks-the-page-again",
                out.insert(id),
                {
                    out.insert(id);
                    true
                }
            ) {
                visit();
                let Some(above) = self.parent.get(id) else {
                    break;
                };
                id = above;
            }
        }
        out
    }
}

/// Where each block below the page stands, the pages among the lines too.
#[derive(Default)]
struct Siblings {
    place: BTreeMap<LineId, Place>,
    /// The block at each place.
    at: BTreeMap<(LineId, Option<LineId>), LineId>,
}

impl Siblings {
    fn set(&mut self, id: &LineId, place: &Place) -> Option<LineId> {
        self.place.insert(id.clone(), place.clone());
        self.at
            .insert((place.parent.clone(), place.after.clone()), id.clone())
    }

    fn put(&mut self, id: &LineId, place: &Place) {
        if let Some(next) = self.set(id, place) {
            self.set(
                &next,
                &Place {
                    parent: place.parent.clone(),
                    after: Some(id.clone()),
                },
            );
        }
    }

    /// What a write does to the places of this page. A line that comes from
    /// another page has none here before.
    fn write(&mut self, write: &BlockWrite) {
        match write {
            BlockWrite::Create { block, .. } => self.put(&block.block.id, &block.place),
            BlockWrite::Move { block, place } => {
                if self.place.contains_key(block) {
                    self.take(block);
                }
                self.put(block, place);
            }
            BlockWrite::Delete(id) => self.take(id),
            BlockWrite::SetField { .. } => {}
        }
    }

    fn take(&mut self, id: &LineId) {
        let place = self.place.remove(id).expect("the block is on the page");
        self.at.remove(&(place.parent.clone(), place.after.clone()));
        if let Some(next) = self.at.remove(&(place.parent.clone(), Some(id.clone()))) {
            self.set(&next, &place);
        }
    }
}

/// Who moved which line.
struct Moves<'a> {
    /// The lines that the user moved in the file.
    of_file: BTreeSet<&'a LineId>,
    /// Of these, the lines that Holon did not move.
    of_file_alone: BTreeSet<&'a LineId>,
    /// The lines that both sides moved, to different ends.
    of_both: BTreeSet<&'a LineId>,
    /// The other lines that stand in the same order in the file and in the
    /// store.
    fixed: BTreeSet<&'a LineId>,
}

impl<'a> Moves<'a> {
    fn new(
        file: &Side<'a>,
        base: Option<&Side<'_>>,
        old: Option<&Side<'_>>,
        store: &Side<'a>,
    ) -> Self {
        let in_base = |id: &LineId| base.is_some_and(|b| b.has(id));
        let from_base = base.map_or_else(BTreeSet::new, |b| file.moved(b));
        let of_store = base.map_or_else(BTreeSet::new, |b| store.moved(b));
        let mut rows: BTreeMap<&LineId, Vec<&'a LineId>> = BTreeMap::new();
        for b in file.lines() {
            rows.entry(&b.place.parent).or_default().push(&b.block.id);
        }
        // Two lines of a row of the file stand in the other order in this text.
        let is_turned = |at: &[Option<usize>], one: usize, other: usize| {
            Some((at[one]? < at[other]?) != (one < other))
        };
        let mut edited = from_base.clone();
        if let (Some(base), Some(old)) = (base, old) {
            for (parent, row) in &rows {
                let [in_base, in_old] = [base, old].map(|text| text.numbers(row, parent));
                let moved = |(_, id): &(usize, &&LineId)| from_base.contains(*id);
                for (n, id) in row.iter().enumerate().filter(moved) {
                    let is_edited = match (in_base[n], in_old[n]) {
                        (_, None) => true,
                        (None, Some(_)) => {
                            (0..row.len()).any(|other| is_turned(&in_old, n, other) == Some(true))
                        }
                        (Some(_), Some(_)) => (0..row.len()).any(|other| {
                            is_turned(&in_base, n, other) == Some(true)
                                && is_turned(&in_old, n, other) != Some(false)
                        }),
                    };
                    if !is_edited {
                        edited.remove(id);
                    }
                }
            }
        }
        let nobody_moved = |id: &LineId| {
            let is_in_all = in_base(id) && file.has(id) && store.has(id);
            is_in_all && !from_base.contains(id) && !of_store.contains(id)
        };
        // Nothing says who moved a line that the base lacks.
        let by_both = |id: &LineId| !in_base(id) || edited.contains(id) && of_store.contains(id);
        let shared = || file.lines().map(|b| &b.block.id).filter(|id| store.has(id));
        let ends = match shared().any(by_both) {
            true => [file, store].map(|side| side.places(&nobody_moved)),
            false => Default::default(),
        };
        let one_end = |id: &LineId| {
            let end = ends[0]
                .get(id)
                .filter(|end| by_both(id) && ends[1].get(id) == Some(*end));
            end.cloned()
        };
        let crossed = lines_that_move(&file.row(&one_end), &store.row(&one_end));
        // Both sides put the line below a new parent, and one side moved a line
        // there past it.
        let mut passed = BTreeSet::new();
        if let Some(base) = base.filter(|_| !ends[0].is_empty()) {
            for (parent, row) in &rows {
                let [in_base, in_store] = [base, store].map(|text| text.numbers(row, parent));
                let by_one = Vec::from_iter(
                    (0..row.len()).filter(|n| in_base[*n].is_some() && !by_both(row[*n])),
                );
                let is_passed = |n: &usize| {
                    in_base[*n].is_none()
                        && (by_one.iter())
                            .any(|other| is_turned(&in_store, *n, *other) == Some(true))
                };
                passed.extend((0..row.len()).filter(is_passed).map(|n| row[n]));
            }
        }
        let differ =
            |id: &LineId| ends[0][id] != ends[1][id] || crossed.contains(id) || passed.contains(id);

        let of_file: BTreeSet<_> = shared()
            .filter(|id| match in_base(id) {
                true => edited.contains(id),
                false => differ(id),
            })
            .collect();
        let (of_both, of_file_alone) =
            (of_file.iter().copied()).partition::<BTreeSet<_>, _>(|id| of_store.contains(id));
        Self {
            of_both: of_both.into_iter().filter(|id| differ(id)).collect(),
            fixed: shared()
                .filter(|id| nobody_moved(id) || by_both(id) && !differ(id))
                .collect(),
            of_file,
            of_file_alone,
        }
    }
}

/// The lines of one parent, which stands above each of them in all these texts,
/// in the order that the sides want. `row` is the order of the store. A pair
/// stands as the side has it that changed its order. Wishes that contradict
/// each other in a ring leave the lines of the ring as the store has them.
fn wished_order<'a>(
    row: &[&'a LineId],
    file: &Side<'_>,
    base: Option<&Side<'_>>,
    old: Option<&Side<'_>>,
) -> Vec<&'a LineId> {
    let Some(parent) = row.first().and_then(|id| file.parent(id)) else {
        return Vec::new();
    };
    let in_file = file.numbers(row, parent);
    let [in_base, in_old] = [base, old].map(|text| text.map(|text| text.numbers(row, parent)));
    if in_file.is_sorted() {
        return row.to_vec();
    }
    // Only the file changed the order.
    let stands = |at: &Vec<Option<usize>>| at.iter().flatten().is_sorted();
    if [&in_base, &in_old].into_iter().flatten().all(stands) {
        let mut order = Vec::from_iter(0..row.len());
        order.sort_unstable_by_key(|n| in_file[*n]);
        return order.into_iter().map(|n| row[n]).collect();
    }
    // The first of the two lines stands before the second one in the store.
    let turned_round = |first: usize, second: usize| {
        let is_before = |at: &Vec<Option<usize>>| Some(at[first]? < at[second]?);
        let file = is_before(&in_file);
        let Some(base) = in_base.as_ref().and_then(is_before) else {
            return file == Some(false);
        };
        let old = in_old.as_ref().and_then(is_before);
        base && file == Some(false) && old != Some(false)
    };
    let order = by_wishes(row.len(), turned_round);
    order.into_iter().map(|n| row[n]).collect()
}

/// The numbers in the order of the wishes, which say for two of them if they
/// change their order. The numbers in a ring of wishes stay as they are.
fn by_wishes(len: usize, turned_round: impl Fn(usize, usize) -> bool) -> Vec<usize> {
    let mut before = vec![0; len];
    for second in 0..len {
        for first in 0..second {
            match turned_round(first, second) {
                true => before[first] += 1,
                false => before[second] += 1,
            }
        }
    }
    // Each pair has a wish. So a set of lines stands before all others exactly
    // when its lines have no more lines before them than each other.
    let mut order = Vec::from_iter(0..len);
    order.sort_by_key(|n| before[*n]);
    let (mut start, mut sum) = (0, 0);
    for end in 1..=order.len() {
        sum += before[order[end - 1]];
        if sum == end * (end - 1) / 2 {
            order[start..end].sort_unstable();
            start = end;
        }
    }
    order
}

/// The lines below each parent after the change, in their order.
fn orders<'t>(
    file: &Side<'t>,
    base: Option<&Side<'_>>,
    old: Option<&Side<'_>>,
    store: &Side<'t>,
    tree: &'t Tree<'_>,
    moves: &Moves<'_>,
    places_stand: bool,
) -> BTreeMap<&'t LineId, Vec<&'t LineId>> {
    let in_all = |id: &LineId| {
        let parent = store.parent(id);
        file.parent(id) == parent && base.is_none_or(|base| base.parent(id) == parent)
    };
    // The line that comes directly behind another one, or first, for each side.
    let [mut of_file, mut of_store] = [(); 2].map(|()| BTreeMap::new());
    let mut last: BTreeMap<&LineId, &LineId> = BTreeMap::new();
    for id in file.lines().map(|b| &b.block.id) {
        let Some(parent) = tree.parent.get(id) else {
            continue;
        };
        if base.is_some_and(|base| !places_stand && is_back(id, [file, base, store], tree)) {
            last.insert(parent, id);
        } else if tree.by_file.contains(id) {
            of_file.insert((parent, last.insert(parent, id)), id);
        } else if moves.fixed.contains(id) || in_all(id) && moves.of_file_alone.contains(id) {
            last.insert(parent, id);
        }
    }
    // A line that is back comes behind all lines that the base has before it.
    let mut of_base = BTreeMap::new();
    let mut last: BTreeMap<&LineId, (usize, &LineId)> = BTreeMap::new();
    if let Some(base) = base.filter(|_| !places_stand) {
        let ids = base.lines().map(|b| &b.block.id);
        for (id, parent) in ids.filter_map(|id| tree.parent.get_key_value(id)) {
            let before = last.get(parent).copied();
            if is_back(id, [file, base, store], tree) {
                of_base.insert((parent, before.map(|(_, id)| id)), id);
                last.insert(parent, (before.map_or(0, |(at, _)| at), id));
            } else if !tree.by_file.contains(id)
                && base.parent(id) == Some(parent)
                && before.is_none_or(|(at, _)| at < store.at[id])
            {
                last.insert(parent, (store.at[id], id));
            }
        }
    }
    let mut last: BTreeMap<&LineId, &LineId> = BTreeMap::new();
    let mut rows: BTreeMap<&LineId, Vec<&LineId>> = tree
        .parent
        .values()
        .map(|parent| (parent, Vec::new()))
        .collect();
    for id in store
        .lines()
        .map(|b| &b.block.id)
        .filter(|id| !tree.by_file.contains(id))
    {
        let parent = &tree.parent[id];
        let before = last.insert(parent, id);
        if in_all(id) {
            rows.get_mut(parent).expect("a parent").push(id);
        } else {
            of_store.insert((parent, before), id);
        }
    }
    for (parent, row) in &mut rows {
        let wished = match places_stand {
            true => std::mem::take(row),
            false => wished_order(row, file, base, old),
        };
        row.clear();
        for line in std::iter::once(None).chain(wished.into_iter().map(Some)) {
            let mut next = vec![line];
            while let Some(line) = next.pop() {
                row.extend(line);
                let behind =
                    [&of_store, &of_base, &of_file].map(|side| side.get(&(*parent, line)).copied());
                next.extend(behind.into_iter().flatten().map(Some));
            }
        }
    }
    rows
}

/// These rows, where also the lines that Holon or both sides brought from
/// another parent and those that the file lacks stand as [`wished_order`] says.
/// Each other line stays behind the one before it. A ring stays as it is.
fn with_brought_lines<'t>(
    mut rows: BTreeMap<&'t LineId, Vec<&'t LineId>>,
    [file, base, store]: [&Side<'_>; 3],
    old: Option<&Side<'_>>,
    tree: &Tree<'_>,
    gone: &BTreeSet<&LineId>,
) -> BTreeMap<&'t LineId, Vec<&'t LineId>> {
    let is_back = |id: &LineId| is_back(id, [file, base, store], tree);
    let known = |id: &LineId| {
        !gone.contains(id)
            && (is_back(id) || base.has(id) && store.has(id) && !tree.by_file.contains(id))
    };
    for row in rows.values_mut() {
        let is_brought = |id: &LineId| {
            let brought_by_holon = planted_faults::fault!(
                "holon-file-sync::a-swap-in-the-file-of-lines-that-both-sides-brought-is-lost",
                base.parent(id) != store.parent(id),
                false
            );
            is_back(id) || known(id) && (file.parent(id) != store.parent(id) || brought_by_holon)
        };
        if !row.iter().any(|id| is_brought(id)) {
            continue;
        }
        let first = row.iter().position(|id| known(id)).unwrap_or(row.len());
        let (head, others) = row.split_at(first);
        let blocks = Vec::from_iter(others.chunk_by(|_, id| !known(id)));
        let firsts = Vec::from_iter(blocks.iter().map(|block| block[0]));
        let [in_file, in_base, in_store] =
            [file, base, store].map(|text| text.numbers_with_parent(&firsts));
        let in_old = old.map(|old| old.numbers_with_parent(&firsts));
        let stays = |one: usize, other: usize| {
            let [now, was, in_store] =
                [&in_file, &in_base, &in_store].map(|at| is_before(at, one, other));
            // The store has no place for a line that is back.
            let in_store = in_store.or(was).unwrap_or(true);
            match (was, now) {
                (None, Some(_)) => true,
                (Some(was), Some(now)) if was == in_store && now != was => {
                    let of_old = in_old.as_ref().and_then(|at| is_before(at, one, other));
                    let by_user = planted_faults::fault!(
                        "holon-file-sync::a-swap-in-the-file-of-lines-that-holon-moved-away-is-lost",
                        of_old != Some(now),
                        false
                    );
                    if by_user { now } else { was }
                }
                _ => planted_faults::fault!(
                    "holon-file-sync::a-line-that-the-file-lacks-stands-behind-the-nearest-line",
                    in_store,
                    true
                ),
            }
        };
        let order = by_wishes(blocks.len(), |one, other| !stays(one, other));
        let lines = order.into_iter().flat_map(|n| blocks[n]);
        *row = head.iter().chain(lines).copied().collect();
    }
    rows
}

/// The first of two lines of [`Side::numbers_with_parent`] stands before the
/// second one. `None`: they do not stand below one parent.
fn is_before(at: &[Option<(usize, usize)>], one: usize, other: usize) -> Option<bool> {
    let (one, other) = (at[one]?, at[other]?);
    (one.0 == other.0).then_some(one.1 < other.1)
}

/// Holon deleted the line, and it lives by the file below its old parent.
fn is_back(id: &LineId, [file, base, store]: [&Side<'_>; 3], tree: &Tree<'_>) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-line-that-is-back-stands-behind-its-neighbour-in-the-file",
        tree.by_file.contains(id)
            && !store.has(id)
            && file.parent(id) == tree.parent.get(id)
            && base.parent(id) == tree.parent.get(id),
        false
    )
}

/// The lines that the user moved in the file past another one, where the page
/// after the change does not have the two in this order.
fn stopped<'a>(
    file: &Side<'a>,
    base: &Side<'_>,
    old: Option<&Side<'_>>,
    moves: &Moves<'a>,
    orders: &BTreeMap<&LineId, Vec<&LineId>>,
) -> BTreeSet<&'a LineId> {
    let on_page: BTreeMap<&LineId, (usize, usize)> = (orders.values().zip(0..))
        .flat_map(|(row, parent)| row.iter().zip(0..).map(move |(id, n)| (*id, (parent, n))))
        .collect();
    let mut rows: BTreeMap<&LineId, Vec<&'a LineId>> = BTreeMap::new();
    for b in file.lines() {
        rows.entry(&b.place.parent).or_default().push(&b.block.id);
    }
    let mut out = BTreeSet::new();
    for row in rows.values() {
        let numbers = |text: &Side<'_>| text.numbers_with_parent(row);
        let (in_base, in_old) = (numbers(base), old.map(numbers));
        let now = Vec::from_iter(row.iter().map(|id| on_page.get(id).copied()));
        let is_stopped = |one: usize, other: usize| {
            let by_user = Some(one < other);
            is_before(&now, one, other).is_some_and(|now| Some(now) != by_user)
                && is_before(&in_base, one, other).is_some_and(|base| Some(base) != by_user)
                && (in_old.as_ref()).is_none_or(|old| is_before(old, one, other) != by_user)
        };
        let movers = (row.iter().enumerate()).filter(|(_, id)| moves.of_file.contains(*id));
        out.extend(
            movers
                .filter(|(n, _)| (0..row.len()).any(|other| other != *n && is_stopped(*n, other)))
                .map(|(_, id)| *id),
        );
    }
    out
}

/// The fewest writes that give the lines of the store these orders. Each line
/// comes after its parent and after the line before it.
fn place_writes(
    file: &Side<'_>,
    store: &Side<'_>,
    orders: &BTreeMap<&LineId, Vec<&LineId>>,
    time: WallTime,
    lines: &BTreeMap<LineId, LineNow>,
    comes_off: &dyn Fn(&LineId) -> bool,
    out: &mut Meaning,
) {
    let mut parents = vec![&store.order[0].block.id];
    while let Some(parent) = parents.pop() {
        let Some(row) = orders.get(parent) else {
            continue;
        };
        let stayed: BTreeSet<&LineId> = (row.iter().copied())
            .filter(|id| store.parent(id) == Some(parent))
            .collect();
        let now = store.row(&|id| stayed.contains(id).then_some(()));
        let wished = Vec::from_iter(row.iter().copied().filter(|id| stayed.contains(id)));
        let moved = lines_that_move(&now, &wished);
        let mut after = None;
        for id in row.iter().copied() {
            let place = Place {
                parent: parent.clone(),
                after: after.replace(id).cloned(),
            };
            match store.by_id.get(id) {
                // `moves::around_moves` expects it at its old place.
                None if matches!(lines.get(id), Some(LineNow::Elsewhere { .. })) => {
                    out.writes.push(BlockWrite::Move {
                        block: id.clone(),
                        place,
                    });
                }
                None => {
                    out.expects.push(Expect::Absent(id.clone()));
                    out.writes.push(create(file.by_id[id], &place, time));
                }
                Some(s)
                    if planted_faults::fault!(
                        "holon-file-sync::a-line-counts-as-placed-by-its-place-before-the-change",
                        !stayed.contains(id) || moved.contains(id) || comes_off(id),
                        (!stayed.contains(id) || moved.contains(id)) && s.place != place
                    ) =>
                {
                    out.expects.push(Expect::Place {
                        block: id.clone(),
                        place: s.place.clone(),
                    });
                    out.writes.push(BlockWrite::Move {
                        block: id.clone(),
                        place,
                    });
                }
                Some(_) => {}
            }
        }
        parents.extend(row.iter().rev());
    }
}

/// The writes that bring the file into the store. `base` is `None` when the
/// last sync is not known; `old` is the text before an open write, whose
/// values count as no edit too; `store` is `None` when the page is not in it.
pub(crate) fn meaning(
    file: &Side<'_>,
    base: Option<&Side<'_>>,
    old: Option<&Side<'_>>,
    store: Option<&Side<'_>>,
    lines: &BTreeMap<LineId, LineNow>,
    below: &[PageBelow],
    rules: &Rules<'_>,
) -> Meaning {
    let mut out = Meaning::default();
    let is_new = store.is_none();
    let new_page;
    let store = match store {
        Some(store) => store,
        None => {
            let page = file.order[0];
            out.expects.push(Expect::Absent(page.block.id.clone()));
            out.writes.push(create(page, &page.place, rules.now));
            new_page = Side::new(std::slice::from_ref(page));
            &new_page
        }
    };
    let page = &store.order[0].block.id;
    let mut tree = Tree {
        page,
        parent: store
            .lines()
            .map(|b| (b.block.id.clone(), b.place.parent.clone()))
            .collect(),
        by_file: BTreeSet::new(),
    };
    let places_stand = planted_faults::fault!(
        "holon-file-sync::a-slot-without-an-old-text-moves-lines-of-holon",
        rules.store_stands,
        false
    );
    let placed_before = planted_faults::fault!(
        "holon-file-sync::a-move-that-only-holon-made-gives-way-to-the-file",
        base,
        base.map(|_| store)
    );
    let moves = Moves::new(file, placed_before, old, store);
    let texts = || [base, old].into_iter().flatten();
    // The id that an equal line gets from Holon tells of no move in the file.
    let mut by_text = Vec::from_iter(file.order.iter().copied().cloned());
    if planted_faults::fault!(
        "holon-file-sync::an-equal-line-that-stands-for-another-one-counts-as-moved",
        true,
        false
    ) {
        rename(&mut by_text, rules.by_text);
    }
    let file_by_text = Side::new(&by_text);
    // A file that has the line where one of the two texts has it tells of no
    // move. A line that Holon deleted with the one above it goes along.
    let is_carried = |id: &LineId| {
        let mut line = id;
        loop {
            let mut known = texts().filter(|text| text.has(line));
            if known.all(|text| file_by_text.changed_place(line, text)) {
                return true;
            }
            line = file_by_text.parent(line).expect("a line of the file");
            if line == page || store.has(line) {
                return false;
            }
        }
    };
    let mut below_itself = BTreeSet::new();
    // The parent in the file if it lives, else its nearest ancestor that lives.
    let parent_for = |f: &StoredBlock, tree: &Tree<'_>| {
        let mut parent = &f.place.parent;
        while !tree.lives(parent) {
            parent = file.parent(parent).unwrap_or(page);
        }
        parent.clone()
    };

    for f in &file.order {
        let id = &f.block.id;
        let b = base.and_then(|b| b.by_id.get(id).copied());
        let o = old.and_then(|o| o.by_id.get(id).copied());
        let is_edited = b.is_none_or(|b| !have_equal_fields(&b.block, &f.block));
        match b {
            Some(_) if is_edited => {
                out.touched.insert(id.clone());
            }
            None if id != page
                && planted_faults::fault!(
                    "holon-file-sync::a-slot-without-an-old-text-ends-notes",
                    !rules.store_stands,
                    true
                ) =>
            {
                out.touched.insert(f.place.parent.clone());
            }
            _ => {}
        }
        let Some(s) = store.by_id.get(id) else {
            if absent_in_store(f, [b, o], &is_carried, lines, rules, &mut out) {
                let parent = parent_for(f, &tree);
                tree.parent.insert(id.clone(), parent);
                tree.by_file.insert(id);
            }
            continue;
        };
        if is_edited && !is_new && have_equal_fields(&f.block, &s.block) {
            out.met.insert(id.clone());
        }
        values(f, b, o, s, rules, &mut out);
        if id == page {
            continue;
        }
        let file_moved = moves.of_file.contains(id);
        if file_moved && b.is_some() {
            out.touched.insert(id.clone());
        }
        out.file_loses |= file_moved && places_stand;
        let by_one_side = moves.of_file_alone.contains(id) || moves.of_both.contains(id);
        if file_moved && b.is_some() && !by_one_side {
            out.met.insert(id.clone());
        }
        let is_in_order = (placed_before.is_none_or(|b| b.parent(id) == Some(&s.place.parent)))
            && f.place.parent == s.place.parent;
        if !places_stand && !is_in_order && moves.of_file_alone.contains(id) {
            let parent = parent_for(f, &tree);
            if tree.within(&parent, id) {
                below_itself.insert(id);
            } else {
                tree.parent.insert(id.clone(), parent);
                tree.by_file.insert(id);
            }
        }
    }
    if let Some(base) = base {
        let went = base.ids().filter(|id| !file.has(id) && !store.has(id));
        out.met.extend(went.cloned());
    }
    let comes_off = |b: &StoredBlock| (rules.comes_off)(&b.block.id);
    let (gone, put_back) = gone_lines(file, store, &tree, rules);
    let none_moves = tree.by_file.is_empty() && moves.of_file.is_empty();
    let orders = match none_moves && !file.lines().any(comes_off) {
        // The lines stand as in the store.
        true => Default::default(),
        false => {
            let rows = orders(file, placed_before, old, store, &tree, &moves, places_stand);
            match placed_before.filter(|_| !places_stand) {
                Some(base) => with_brought_lines(rows, [file, base, store], old, &tree, &gone),
                None => rows,
            }
        }
    };
    let stopped = match base {
        Some(base) if !places_stand && !moves.of_file.is_empty() => planted_faults::fault!(
            "holon-file-sync::a-move-that-does-not-land-has-no-note",
            stopped(file, base, old, &moves, &orders),
            BTreeSet::new()
        ),
        _ => BTreeSet::new(),
    };
    let overruled = |id: &&LineId| {
        below_itself.contains(id) || moves.of_both.contains(id) || stopped.contains(id)
    };
    for id in file.lines().map(|b| &b.block.id).filter(overruled) {
        out.notes.push(LineNote::Overruled {
            line: id.clone(),
            what: Overruled::Place,
        });
    }
    let settled = planted_faults::fault!(
        "holon-file-sync::a-line-that-goes-moves-out-of-the-way-first",
        orders_without(orders, &gone),
        orders
    );
    place_writes(
        file,
        store,
        &settled,
        rules.now,
        lines,
        rules.comes_off,
        &mut out,
    );

    if let Some(base) = rules.deleted_from.filter(|_| !rules.deletes) {
        out.lacking = planted_faults::fault!(
            "holon-file-sync::a-line-that-a-saved-text-lacks-stays-without-a-word",
            base.ids()
                .filter(|id| *id != page && !file.has(id) && store.has(id))
                .filter(|id| rules.before_write.is_none_or(|text| text.has(id)))
                .cloned()
                .collect(),
            BTreeSet::new()
        );
    }
    out.touched.extend(gone.iter().copied().cloned());
    out.notes.extend(put_back);
    if !gone.is_empty() {
        delete(&gone, store, below, &mut out);
    }
    out
}

/// The lines go after each move, so no other line has to stand beside them.
fn orders_without<'t>(
    mut orders: BTreeMap<&'t LineId, Vec<&'t LineId>>,
    gone: &BTreeSet<&LineId>,
) -> BTreeMap<&'t LineId, Vec<&'t LineId>> {
    for row in orders.values_mut() {
        row.retain(|id| !gone.contains(id));
    }
    orders
}

/// The lines that only a take-in of an older text of this file brought, as it
/// brought them. A line stays with one below it that stays.
fn brought_and_gone<'a>(
    file: &Side<'_>,
    store: &Side<'_>,
    tree: &Tree<'_>,
    rules: &Rules<'a>,
) -> BTreeSet<&'a LineId> {
    let Some(brought) = planted_faults::fault!(
        "holon-file-sync::a-line-that-only-a-hanging-take-in-brought-stays-in-holon",
        rules.brought,
        None
    ) else {
        return BTreeSet::new();
    };
    let goes = |id: &LineId| {
        brought.new.contains(id)
            && !file.has(id)
            && !(rules.stays)(id)
            && (brought.text.by_id.get(id).zip(store.by_id.get(id))).is_some_and(|(was, now)| {
                planted_faults::fault!(
                    "holon-file-sync::a-word-of-holon-goes-with-a-line-that-a-hanging-take-in-brought",
                    was.place.parent == now.place.parent && unchanged_values(was, now, rules),
                    true
                )
            })
    };
    let stay = tree.with_above(tree.parent.keys().filter(|id| !goes(id)));
    (brought.new.iter().copied())
        .filter(|id| goes(id) && !stay.contains(id))
        .collect()
}

/// The lines of the store that the user deleted, and a note for each one that
/// stays all the same. `tree`: the page after the moves of the file.
fn gone_lines<'a>(
    file: &Side<'_>,
    store: &Side<'_>,
    tree: &Tree<'_>,
    rules: &Rules<'a>,
) -> (BTreeSet<&'a LineId>, Vec<LineNote>) {
    let Some(base) = rules.deleted_from else {
        return Default::default();
    };
    // Without a deletion a missing line puts nothing back either.
    if !rules.deletes {
        return (brought_and_gone(file, store, tree, rules), Vec::new());
    }
    let before_write = planted_faults::fault!(
        "holon-file-sync::f54-an-absent-line-counts-as-deleted-while-a-write-is-open",
        rules.before_write,
        None
    );
    // A stopped write or save, of either text, did not reach what stands behind
    // the last line of the file.
    let not_reached: BTreeSet<&LineId> = planted_faults::fault!(
        "holon-file-sync::a-line-that-a-stopped-write-did-not-reach-counts-as-deleted",
        before_write.map_or_else(BTreeSet::new, |old| {
            let last = file.ids().rfind(|id| base.has(id) && old.has(id));
            let texts = planted_faults::fault!(
                "holon-file-sync::only-the-new-text-says-what-a-stopped-write-did-not-reach",
                vec![base, old],
                vec![base]
            );
            texts
                .into_iter()
                .flat_map(|text| {
                    text.ids()
                        .skip_while(|id| last.is_some_and(|last| last != *id))
                })
                .collect()
        }),
        BTreeSet::new()
    );
    // The user can have seen each of the two texts.
    let unchanged = |id: &LineId| {
        !file.has(id)
            && store.by_id.get(id).is_some_and(|s| {
                let texts = planted_faults::fault!(
                    "holon-file-sync::a-line-that-holon-took-back-beside-an-open-write-goes-with-the-file",
                    [Some(base), before_write],
                    [before_write.or(Some(base)), None]
                );
                texts
                    .into_iter()
                    .flatten()
                    .all(|text| {
                        text.by_id.get(id).is_some_and(|b| {
                            b.place.parent == s.place.parent && unchanged_values(b, s, rules)
                        })
                    })
            })
    };
    // What stands below a line after the moves of this change decides.
    let with_changed = tree.with_above(tree.parent.keys().filter(|id| {
        visit();
        !unchanged(id) || (rules.stays)(id)
    }));
    let not_reached = || {
        tree.parent.keys().filter(|id| {
            visit();
            not_reached.contains(*id) && !file.has(id)
        })
    };
    let with_not_reached = planted_faults::fault!(
        "holon-file-sync::a-line-goes-with-the-lines-below-it-that-a-stopped-write-did-not-reach",
        tree.with_above(not_reached()),
        not_reached().collect()
    );
    let (mut gone, mut put_back) = (BTreeSet::new(), Vec::new());
    for b in base.lines() {
        visit();
        let id = &b.block.id;
        if file.has(id) || !store.has(id) {
            continue;
        }
        if before_write.is_some_and(|text| !text.has(id)) || with_not_reached.contains(id) {
            continue;
        }
        if planted_faults::fault!(
            "holon-file-sync::a-changed-line-goes-with-the-deleted-line-above-it",
            !with_changed.contains(id),
            unchanged(id)
        ) {
            gone.insert(id);
        } else {
            put_back.push(LineNote::PutBack {
                line: id.clone(),
                seen: TextHash::of(&store.by_id[id].block.content),
            });
        }
    }
    (gone, put_back)
}

/// The moves of pages that come off a deleted line, with the line at the top,
/// whose delete stands behind them. Another page moves because the file shows
/// it as a line.
pub(crate) fn pages_off(
    page: &[StoredBlock],
    below: &[PageBelow],
    writes: &[BlockWrite],
) -> BTreeMap<usize, LineId> {
    let parents: BTreeMap<&LineId, &LineId> = (page.iter())
        .map(|b| (&b.block.id, &b.place.parent))
        .collect();
    let mut off = BTreeMap::new();
    let mut line = None;
    for (at, write) in writes.iter().enumerate().rev() {
        match write {
            BlockWrite::Delete(id) => line = Some(id),
            BlockWrite::Move { block, .. } => {
                let Some(p) = below.iter().find(|p| p.page == *block) else {
                    continue;
                };
                let mut above =
                    std::iter::successors(Some(&p.place.parent), |id| parents.get(id).copied());
                let comes_off = planted_faults::fault!(
                    "holon-file-sync::a-page-that-the-file-shows-as-a-line-counts-as-one-off-a-deleted-line",
                    line.is_some_and(|line| above.any(|id| id == line)),
                    true
                );
                if comes_off {
                    let line = line.expect("a page moves off a line that goes");
                    off.insert(at, line.clone());
                }
            }
            BlockWrite::Create { .. } | BlockWrite::SetField { .. } => {}
        }
    }
    off
}

/// Puts each page that comes off a deleted line ([`pages_off`]) at the place
/// that the line has on the whole page.
pub(crate) fn place_pages(
    page: &[StoredBlock],
    below: &[PageBelow],
    off: &BTreeMap<usize, LineId>,
    writes: &mut [BlockWrite],
) {
    let mut siblings = Siblings::default();
    for b in &page[1..] {
        siblings.set(&b.block.id, &b.place);
    }
    for p in below {
        siblings.set(&p.page, &p.place);
    }
    for (at, write) in writes.iter_mut().enumerate() {
        if let BlockWrite::Move { place, .. } = write
            && let Some(line) = off.get(&at)
        {
            *place = siblings.place[line].clone();
        }
        siblings.write(write);
    }
}

/// Deletes the lines `gone`, with which every line below them goes. A page
/// below them stays, at the place of the line at the top.
fn delete(gone: &BTreeSet<&LineId>, store: &Side<'_>, below: &[PageBelow], out: &mut Meaning) {
    // A line of `gone` did not move, so the store has it below its right
    // parent.
    let mut subtrees: Vec<(Vec<StoredBlock>, Vec<PageBelow>)> = Vec::new();
    let mut subtree_of: BTreeMap<&LineId, usize> = BTreeMap::new();
    let mut tops: Vec<(&LineId, Vec<&PageId>)> = Vec::new();
    let mut top_of: BTreeMap<&LineId, usize> = BTreeMap::new();
    let mut siblings = Siblings::default();
    for b in store.lines() {
        visit();
        let (id, parent) = (&b.block.id, &b.place.parent);
        siblings.set(id, &b.place);
        let subtree = match subtree_of.get(parent) {
            Some(at) => *at,
            None if gone.contains(id) => {
                subtrees.push(Default::default());
                subtrees.len() - 1
            }
            None => continue,
        };
        subtree_of.insert(id, subtree);
        subtrees[subtree].0.push(b.clone());
        if gone.contains(id) {
            let top = top_of.get(parent).copied().unwrap_or_else(|| {
                tops.push((id, Vec::new()));
                tops.len() - 1
            });
            top_of.insert(id, top);
        }
    }
    for p in below {
        visit();
        siblings.set(&p.page, &p.place);
        let Some(subtree) = subtree_of.get(&p.place.parent) else {
            continue;
        };
        let (blocks, pages) = &mut subtrees[*subtree];
        planted_faults::fault!(
            "holon-file-sync::a-page-that-came-below-a-deleted-line-is-not-seen",
            pages.push(p.clone()),
            ()
        );
        let top = planted_faults::fault!(
            "holon-file-sync::a-page-leaves-the-line-above-it-that-stays",
            top_of.get(&p.place.parent),
            top_of.get(&blocks[0].block.id)
        );
        if let Some(top) = top {
            let (line, pages) = &mut tops[*top];
            if planted_faults::fault!(
                "holon-file-sync::a-page-goes-with-the-line-above-it",
                planted_faults::fault!(
                    "holon-file-sync::a-page-two-lines-below-a-deleted-line-goes-with-it",
                    true,
                    **line == p.place.parent
                ),
                false
            ) {
                pages.push(&p.page);
            }
        }
    }
    let writes = planted_faults::fault!(
        "holon-file-sync::a-page-goes-to-a-place-from-before-the-moves-of-the-file",
        &out.writes[..],
        &out.writes[..0]
    );
    for write in writes {
        visit();
        siblings.write(write);
    }
    out.expects.extend(
        subtrees
            .into_iter()
            .map(|(blocks, pages)| Expect::Subtree { blocks, pages }),
    );
    planted_faults::fault!(
        "holon-file-sync::the-pages-of-the-last-deleted-line-move-first",
        (),
        tops.reverse()
    );
    for (line, mut pages) in tops {
        planted_faults::fault!(
            "holon-file-sync::pages-below-a-deleted-line-change-their-order",
            (),
            pages.reverse()
        );
        let Place { parent, after } = siblings.place[line].clone();
        let mut after = planted_faults::fault!(
            "holon-file-sync::a-page-stands-beside-a-line-that-goes",
            planted_faults::fault!(
                "holon-file-sync::a-page-below-a-deleted-line-jumps-to-the-top",
                after,
                None
            ),
            Some(line.clone())
        );
        for page in pages {
            visit();
            let place = Place {
                parent: parent.clone(),
                after: after.replace(page.clone()),
            };
            siblings.take(page);
            siblings.put(page, &place);
            out.writes.push(BlockWrite::Move {
                block: page.clone(),
                place,
            });
        }
        siblings.take(line);
        out.writes.push(BlockWrite::Delete(line.clone()));
    }
}

/// The values of a line of the file that the store has on another page.
pub(crate) fn meaning_elsewhere(
    file: &StoredBlock,
    base: Option<&StoredBlock>,
    old: Option<&StoredBlock>,
    store: &StoredBlock,
    rules: &Rules<'_>,
) -> Meaning {
    let mut out = Meaning::default();
    if base.is_none_or(|base| fields(&base.block) != fields(&file.block)) {
        out.touched.insert(file.block.id.clone());
    }
    values(file, base, old, store, rules, &mut out);
    out
}

/// The file shows this page as a line, so it is a page no more. A page without
/// its file goes from the store, and its lines with it.
pub(crate) fn page_ends(page: &StoredBlock) -> (Expect, BlockWrite) {
    as_page(page, false)
}

/// The line is a page from now on, or the page a line.
pub(crate) fn as_page(page: &StoredBlock, is_page: bool) -> (Expect, BlockWrite) {
    let (block, field) = (page.block.id.clone(), BlockWriteField::Tags);
    let mut line = page.block.clone();
    line.set_page(is_page);
    let tags = |of: &holon_api::block::Block| fields(of).remove(field.as_str());
    let expect = Expect::Field {
        block: block.clone(),
        field: field.clone(),
        value: tags(&page.block),
    };
    let write = BlockWrite::SetField {
        block,
        value: tags(&line),
        field,
    };
    (expect, write)
}

/// `true`: the line comes to the page. `bases`: its value in the base and
/// in the text before an open write. `is_carried`: a person moved it in the
/// file.
fn absent_in_store(
    f: &StoredBlock,
    bases: [Option<&StoredBlock>; 2],
    is_carried: &dyn Fn(&LineId) -> bool,
    lines: &BTreeMap<LineId, LineNow>,
    rules: &Rules<'_>,
    out: &mut Meaning,
) -> bool {
    let id = &f.block.id;
    let mut life = || {
        out.notes.push(LineNote::Overruled {
            line: id.clone(),
            what: Overruled::Life,
        });
    };
    match lines.get(id) {
        None | Some(LineNow::NotHeld) if !rules.slot || bases[0].is_none() => {
            if planted_faults::fault!(
                "holon-file-sync::a-line-that-comes-back-at-a-second-try-has-no-note",
                rules.tried_before && bases.iter().all(Option::is_none),
                false
            ) {
                life();
            }
            true
        }
        None | Some(LineNow::NotHeld | LineNow::Deleted) => {
            let brought_back = planted_faults::fault!(
                "holon-file-sync::a-line-brought-back-after-a-stop-counts-as-deleted-in-holon",
                rules.brought_back,
                false
            );
            if !brought_back
                && planted_faults::fault!(
                    "holon-file-sync::a-line-that-only-a-slot-has-counts-as-deleted-in-holon",
                    false,
                    rules.slot && bases.iter().all(Option::is_none)
                )
            {
                return false;
            }
            if !brought_back
                && bases
                    .into_iter()
                    .flatten()
                    .any(|b| fields(&b.block) == fields(&f.block))
                && planted_faults::fault!(
                    "holon-file-sync::a-line-that-the-file-moved-goes-with-its-deletion-in-holon",
                    !is_carried(id),
                    true
                )
            {
                out.file_loses |= rules.old_in_doubt && bases[0].is_none();
                return false;
            }
            life();
            true
        }
        Some(now @ (LineNow::NotReachable(_) | LineNow::NotLoaded)) => {
            // The line stays in the file; an edit of it cannot land.
            let lands_not = if let LineNow::NotReachable(s) = now {
                !same_values(&f.block, &s.block)
            } else {
                planted_faults::fault!(
                    "holon-file-sync::an-edit-of-a-line-that-is-not-loaded-has-no-copy",
                    true,
                    false
                )
            };
            out.file_loses |= lands_not
                && !bases
                    .into_iter()
                    .flatten()
                    .any(|b| fields(&b.block) == fields(&f.block));
            false
        }
        // The text has only the lines that belong to this page now.
        Some(LineNow::Elsewhere { .. }) => true,
        Some(LineNow::Here(_)) => {
            panic!("the store view says {id} is on the page, and the page does not hold it")
        }
    }
}

pub(crate) fn create(b: &StoredBlock, place: &Place, now: WallTime) -> BlockWrite {
    let mut block = b.block.clone();
    // The parser reads the clock.
    (block.created_at, block.updated_at) = planted_faults::fault!(
        "holon-file-sync::a-new-line-has-the-time-of-the-parser",
        (now.0, now.0),
        (block.created_at, block.updated_at)
    );
    block.parent_id = place.parent.clone();
    BlockWrite::Create {
        block: Box::new(StoredBlock {
            block,
            place: place.clone(),
        }),
        moved_from: None,
    }
}

/// `blocks` (the page first) with the lines of each parent in the order in
/// which a store gives them: [`holon_api::ContentType::parse_order_rank`].
pub(crate) fn in_store_order(blocks: Vec<StoredBlock>) -> Vec<StoredBlock> {
    let ids: BTreeSet<LineId> = blocks.iter().map(|b| b.block.id.clone()).collect();
    let mut blocks = blocks.into_iter();
    let mut out = Vec::from_iter(blocks.next());
    let mut rows: BTreeMap<LineId, Vec<StoredBlock>> = BTreeMap::new();
    for line in blocks {
        (rows.entry(line.place.parent.clone()).or_default()).push(line);
    }
    for row in rows.values_mut() {
        row.sort_by_key(|b| b.block.content_type.parse_order_rank());
        let mut after = None;
        for line in row {
            line.place.after = after.replace(line.block.id.clone());
        }
    }
    // The rows below a line that the text lacks go behind the page.
    let mut tops: Vec<LineId> = (rows.keys().filter(|up| !ids.contains(*up)).cloned()).collect();
    tops.extend(out.iter().map(|page| page.block.id.clone()));
    let mut open = Vec::new();
    for top in tops {
        open.extend(rows.remove(&top).into_iter().flatten().rev());
    }
    while let Some(line) = open.pop() {
        open.extend(rows.remove(&line.block.id).into_iter().flatten().rev());
        out.push(line);
    }
    assert!(rows.is_empty(), "lines that stand below no line: {rows:?}");
    out
}

/// `blocks` (the page first) with each of `kept` at its place: after `after`
/// and the lines below it, else first below its parent, else first below the
/// page.
pub(crate) fn with_kept(blocks: &[StoredBlock], kept: &[StoredBlock]) -> Vec<StoredBlock> {
    let mut out = blocks.to_vec();
    for k in kept {
        let parent = if out.iter().any(|b| b.block.id == k.place.parent) {
            k.place.parent.clone()
        } else {
            out[0].block.id.clone()
        };
        let after = k.place.after.clone().filter(|a| {
            out.iter()
                .any(|b| &b.block.id == a && b.place.parent == parent)
        });
        let at = match &after {
            Some(a) => end_of(&out, a),
            None => {
                out.iter()
                    .position(|b| b.block.id == parent)
                    .expect("the parent is on the page")
                    + 1
            }
        };
        let mut k = k.clone();
        k.block.parent_id = parent.clone();
        k.place = Place { parent, after };
        out.insert(at, k);
    }
    in_store_order(out)
}

/// The store has a line that `base` shows below a copy that `waits` at the
/// place of that copy. In the file it stays below it.
pub(crate) fn below_waiting(
    mut blocks: Vec<StoredBlock>,
    base: &Side<'_>,
    waits: &dyn Fn(&LineId) -> bool,
) -> Vec<StoredBlock> {
    for line in base.lines() {
        let (id, parent) = (&line.block.id, &line.place.parent);
        if waits(id) || !waits(parent) {
            continue;
        }
        let mut up = parent;
        while waits(up) {
            up = &base.by_id[up].place.parent;
        }
        let here = |b: &StoredBlock| b.block.id == *id && b.place.parent == *up;
        let Some(from) = blocks.iter().position(here) else {
            continue;
        };
        let end = end_of(&blocks, id);
        let mut section: Vec<StoredBlock> = blocks.drain(from..end).collect();
        for next in &mut blocks {
            if next.place.after.as_ref() == Some(id) {
                next.place.after = section[0].place.after.clone();
            }
        }
        let after = blocks.iter().rfind(|b| b.place.parent == *parent);
        section[0].place = Place {
            parent: parent.clone(),
            after: after.map(|b| b.block.id.clone()),
        };
        section[0].block.parent_id = parent.clone();
        let at = end_of(&blocks, parent);
        blocks.splice(at..at, section);
    }
    blocks
}

/// The index after `id` and the lines below it.
fn end_of(blocks: &[StoredBlock], id: &LineId) -> usize {
    let start = blocks
        .iter()
        .position(|b| &b.block.id == id)
        .expect("the line is on the page");
    let mut inside: BTreeSet<&LineId> = BTreeSet::from([id]);
    let mut at = start + 1;
    while at < blocks.len() && inside.contains(&blocks[at].place.parent) {
        inside.insert(&blocks[at].block.id);
        at += 1;
    }
    at
}

/// Holon changed no value of the line that the file shows.
fn unchanged_values(b: &StoredBlock, s: &StoredBlock, rules: &Rules<'_>) -> bool {
    let base = fields(&b.block);
    if base == fields(&s.block) {
        return true;
    }
    planted_faults::fault!(
        "holon-file-sync::an-added-value-goes-with-its-line",
        match (rules.shown_alone)(&s.block.id) {
            Some(shown) => base == fields(&shown.block),
            // The file never showed such a line: its values are newer.
            None => planted_faults::fault!(
                "holon-file-sync::a-value-added-to-a-line-that-the-format-cannot-write-goes-with-it",
                false,
                same_values(&b.block, &s.block)
            ),
        },
        same_values(&b.block, &s.block)
    )
}

/// The compare with raw values of the store: a value that only `now` has can be
/// one that the file cannot show, but not in the text or the task: there each
/// difference counts.
fn same_values(base: &holon_api::block::Block, now: &holon_api::block::Block) -> bool {
    let (base, now) = (fields(base), fields(now));
    [&TEXT[..], &TASK[..]]
        .into_iter()
        .all(|group| group_values(group, &base) == group_values(group, &now))
        && base
            .iter()
            .filter(|(k, _)| k.as_str() != "marks")
            .all(|(k, v)| now.get(k) == Some(v))
}

pub(crate) fn count(text: &str, word: &str) -> usize {
    text.split_whitespace().filter(|w| *w == word).count()
}

/// `now` lacks a word or another value of `was`.
pub(crate) fn lacks_one(now: &[Option<&Value>], was: &[Option<&Value>]) -> bool {
    now.iter().zip(was).any(|(now, was)| match (now, was) {
        (_, None) => false,
        (Some(Value::String(now)), Some(Value::String(was))) => lacks_added(now, was, None),
        (now, was) => now != was,
    })
}

/// `now` has all characters of the text `was` in their order. A file cannot
/// always hold the blanks at the end of a line, so they do not count.
fn holds_whole(now: Option<&Value>, was: Option<&Value>) -> bool {
    let (Some(Value::String(now)), Some(Value::String(was))) = (now, was) else {
        return was.is_none();
    };
    let [now, was] =
        [now, was].map(|text| Vec::from_iter(text.lines().map(str::trim_end)).join("\n"));
    let mut rest = now.chars();
    was.trim_end().chars().all(|c| rest.any(|n| n == c))
}

/// `now` has a word of `base` again that `was` lacks: somebody took it out.
fn brings_back(base: &[Option<&Value>], was: &[Option<&Value>], now: &[Option<&Value>]) -> bool {
    base.iter().zip(was).zip(now).any(|((base, was), now)| {
        let (Some(Value::String(base)), Some(Value::String(now))) = (base, now) else {
            return false;
        };
        let was = match was {
            Some(Value::String(was)) => was.as_str(),
            _ => "",
        };
        (base.split_whitespace()).any(|w| count(was, w) < count(base, w).min(count(now, w)))
    })
}

/// The file lacks a word that the new text added over the old one.
pub(crate) fn lacks_added(file: &str, new: &str, old: Option<&Value>) -> bool {
    let old = match old {
        Some(Value::String(t)) => t.as_str(),
        _ => "",
    };
    new.split_whitespace().any(|w| {
        planted_faults::fault!(
            "holon-file-sync::a-word-that-the-open-write-adds-again-counts-as-there",
            count(new, w) > count(old, w) && count(new, w) > count(file, w),
            count(old, w) == 0 && count(file, w) == 0
        )
    })
}

/// A word that `side` added over `base` and that `merged` does not have as
/// often as `side`, less the times that `other` deleted it.
fn drops_added(base: &str, side: &str, other: &str, merged: &str) -> bool {
    side.split_whitespace().any(|w| {
        let (base, side, merged) = (count(base, w), count(side, w), count(merged, w));
        let deleted = base.saturating_sub(count(other, w));
        planted_faults::fault!(
            "holon-file-sync::a-dropped-word-that-the-base-has-elsewhere-is-not-kept",
            side > base && merged + deleted < side,
            base == 0 && merged == 0
        )
    })
}

/// The merge joins letters, so two edits can give a word that nobody typed:
/// each word that a side added or both sides kept must be in the merged text,
/// and each word of the merged text in one of the sides. A word is what stands
/// between two blanks; a line without blanks is one word. Beside a side without
/// words the merge is the whole text of the other side: a part of it can hold
/// only whole words.
fn can_be_used(base: &str, file: &str, store: &str, merged: &str) -> bool {
    planted_faults::fault!(
        "holon-file-sync::a-merged-text-that-lacks-a-word-of-the-file-stands",
        !drops_added(base, file, store, merged),
        true
    ) && planted_faults::fault!(
        "holon-file-sync::a-merged-text-that-lacks-a-word-of-the-store-stands",
        !drops_added(base, store, file, merged),
        true
    ) && planted_faults::fault!(
        "holon-file-sync::a-merged-text-with-a-word-that-no-side-has-stands",
        (merged.split_whitespace()).all(|w| count(file, w) + count(store, w) > 0),
        true
    ) && planted_faults::fault!(
        "holon-file-sync::a-merged-text-that-lacks-a-word-that-both-sides-kept-stands",
        (base.split_whitespace())
            .all(|w| count(merged, w) >= count(base, w).min(count(file, w)).min(count(store, w))),
        true
    ) && planted_faults::fault!(
        "holon-file-sync::a-part-of-a-text-stands-beside-a-deleted-one",
        [(file, store), (store, file)]
            .iter()
            .all(|(deleted, new)| !deleted.trim().is_empty() || merged == *new),
        true
    )
}

pub(crate) const TEXT: [&str; 5] = [
    "content",
    "marks",
    "content_type",
    "source_language",
    "source_name",
];
const TASK: [&str; 2] = ["task_state", "task_state_category"];

/// The values that mean something only together with `key`: marks are ranges
/// over the content, a category belongs to its keyword, and the properties of
/// `layout` describe one text.
pub(crate) fn group_of<'a, 'k>(key: &'a &'k str, layout: &'a [&'k str]) -> &'a [&'k str] {
    let alone = std::slice::from_ref(key);
    if TEXT.contains(key) {
        planted_faults::fault!(
            "holon-file-sync::text-and-marks-come-from-two-sides",
            &TEXT,
            alone
        )
    } else if TASK.contains(key) {
        planted_faults::fault!(
            "holon-file-sync::keyword-and-category-come-from-two-sides",
            &TASK,
            alone
        )
    } else if layout.contains(key) {
        planted_faults::fault!(
            "holon-file-sync::the-layout-of-a-line-comes-from-two-texts",
            layout,
            alone
        )
    } else {
        alone
    }
}

/// The file has no such value: `fields` gives each list and each flag.
pub(crate) fn says_nothing(value: Option<&Value>) -> bool {
    match value {
        None => true,
        Some(Value::Boolean(flag)) => planted_faults::fault!(
            "holon-file-sync::a-false-flag-without-a-base-goes-over-the-store",
            !flag,
            false
        ),
        Some(Value::Array(items)) => items.is_empty(),
        Some(_) => false,
    }
}

/// The file shows the whole value: only its type can differ, and the blanks at
/// the ends of a text, which a file cannot hold.
pub(crate) fn shows_whole(key: &str, shown: Option<&Value>, raw: Option<&Value>) -> bool {
    match (shown, raw) {
        (Some(Value::String(shown)), Some(Value::String(raw))) if key == "content" => {
            raw == shown
                || planted_faults::fault!(
                    "holon-file-sync::a-text-that-lacks-only-its-end-blanks-in-the-file-gets-a-copy",
                    without_end_blanks(raw) == *shown,
                    false
                )
        }
        (Some(Value::String(shown)), Some(raw)) => planted_faults::fault!(
            "holon-file-sync::a-date-that-the-file-shows-whole-counts-as-shown-in-part",
            raw.to_display_string() == *shown,
            matches!(raw, Value::String(raw) if raw == shown)
        ),
        _ => shown == raw,
    }
}

/// The values of one group. An empty list of marks is no marks.
pub(crate) fn group_values<'v>(
    group: &[&str],
    of: &'v BTreeMap<String, Value>,
) -> Vec<Option<&'v Value>> {
    group
        .iter()
        .map(|k| {
            of.get(*k)
                .filter(|v| *k != "marks" || !matches!(v, Value::String(m) if m == "[]"))
        })
        .collect()
}

/// A text as words, each with the blanks before it. `end`: the blanks after
/// the last one.
struct Words<'t> {
    blanks: Vec<&'t str>,
    words: Vec<&'t str>,
    end: &'t str,
}

impl<'t> Words<'t> {
    fn of(text: &'t str) -> Self {
        let (mut blanks, mut words, mut rest) = (Vec::new(), Vec::new(), text);
        for word in text.split_whitespace() {
            let (blank, after) = rest.split_once(word).expect("a word of the text");
            blanks.push(blank);
            words.push(word);
            rest = after;
        }
        Self {
            blanks,
            words,
            end: rest,
        }
    }
}

/// What one side did at one place: the words `old` of the base are `new` of
/// the side now.
struct WordEdit {
    old: std::ops::Range<usize>,
    new: std::ops::Range<usize>,
    /// The other side has the same new words here.
    given: bool,
}

/// The edits of a side, and for each word of the base its place in the side.
fn word_edits(base: &[&str], side: &[&str]) -> (Vec<WordEdit>, Vec<Option<usize>>) {
    let mut at = vec![None; base.len()];
    for op in similar::capture_diff_slices(similar::Algorithm::Myers, base, side) {
        if let similar::DiffOp::Equal {
            old_index,
            new_index,
            len,
        } = op
        {
            for i in 0..len {
                at[old_index + i] = Some(new_index + i);
            }
        }
    }
    let (mut edits, mut old, mut new) = (Vec::new(), 0, 0);
    let ends = at.iter().enumerate().filter_map(|(o, n)| Some((o, (*n)?)));
    for (o, n) in ends.chain([(base.len(), side.len())]) {
        if old < o || new < n {
            edits.push(WordEdit {
                old: old..o,
                new: new..n,
                given: false,
            });
        }
        (old, new) = (o + 1, n + 1);
    }
    (edits, at)
}

/// Where a new word stands before the base word that follows its place. The
/// new words of both sides at one place stand in this order.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum NewWord {
    /// On the line of the word before the place.
    EndsLine,
    /// On a line of its own.
    OwnLine,
    /// On the line of the next word, which began it before.
    StartsLine,
    /// Instead of the next word.
    Replaces,
}

/// For each new word of `edit`, its number in `side`. `at`: the places of the
/// words of the base in `side`.
fn new_words(
    edit: &WordEdit,
    base: &Words<'_>,
    side: &Words<'_>,
    at: &[Option<usize>],
) -> Vec<(NewWord, usize)> {
    let next = edit.old.start;
    let breaks = |n: &usize| side.blanks[*n].contains('\n');
    let first = edit.new.clone().find(breaks);
    let last = edit.new.clone().rfind(breaks);
    let replaces = !edit.old.is_empty();
    let ends_line = |n| match first {
        Some(first) => n < first && (!replaces || base.blanks[next].contains('\n')),
        None => !replaces,
    };
    let next_goes_on = !replaces && next < at.len() && at[next].is_some_and(|n| !breaks(&n));
    let place = |n| match () {
        () if ends_line(n) => NewWord::EndsLine,
        () if replaces => NewWord::Replaces,
        () if next_goes_on && last.is_some_and(|last| n >= last) => NewWord::StartsLine,
        () => NewWord::OwnLine,
    };
    edit.new.clone().map(|n| (place(n), n)).collect()
}

/// Merges by words. New words that both sides have at one place stand once,
/// also when one side has more there: so a take-in can run again after its text
/// is in the store. `None`: both sides changed the same word, or one side
/// deleted the word that the other one changed.
fn merged_words(base: &str, file: &str, store: &str) -> Option<String> {
    let [b, f, s] = [base, file, store].map(Words::of);
    let (mut of_file, in_file) = word_edits(&b.words, &f.words);
    let (mut of_store, in_store) = word_edits(&b.words, &s.words);
    let has = |all: &[&str], some: &[&str]| {
        let mut all = all.iter();
        some.iter().all(|w| all.any(|x| x == w))
    };
    for x in &mut of_file {
        for y in &mut of_store {
            if x.old.start > y.old.end || y.old.start > x.old.end {
                continue;
            }
            let (new_x, new_y) = (&f.words[x.new.clone()], &s.words[y.new.clone()]);
            if !new_x.is_empty() && has(new_y, new_x) {
                x.given = true;
            } else if !new_y.is_empty()
                && planted_faults::fault!(
                    "holon-file-sync::a-word-of-the-store-stands-beside-the-same-one-of-the-file",
                    has(new_x, new_y),
                    false
                )
            {
                y.given = true;
            } else if x.old.start.max(y.old.start) < x.old.end.min(y.old.end)
                && !(new_x.is_empty() && new_y.is_empty())
            {
                return None;
            }
        }
    }
    let mut out = String::new();
    let mut put = |blank: &str, word: &str, is_first: bool| {
        match (out.is_empty(), blank) {
            (true, _) if !is_first => {}
            (false, "") => out.push(' '),
            _ => out.push_str(blank),
        }
        out.push_str(word);
    };
    let changed = |b, f, s| if f == b { s } else { f };
    let by_line = planted_faults::fault!(
        "holon-file-sync::new-words-at-one-place-stand-in-the-order-of-the-sides",
        true,
        false
    );
    let of_store = (&of_store, &s, &in_store);
    let of_file = (&of_file, &f, &in_file);
    for i in 0..=b.words.len() {
        let mut new = Vec::new();
        for ((edits, side, at), (others, other, in_other)) in
            [(of_store, of_file), (of_file, of_store)]
        {
            let other_adds = others.iter().any(|o| o.old == (i..i) && !o.given);
            for edit in edits.iter().filter(|e| e.old.start == i && !e.given) {
                let words = new_words(edit, &b, side, at);
                let replaces = words.iter().position(|(w, _)| *w == NewWord::Replaces);
                for (nth, (place, n)) in words.into_iter().enumerate() {
                    // The other side can have put its words between the blank
                    // and the word that is replaced.
                    let blank = match in_other.get(i) {
                        Some(Some(o))
                            if by_line
                                && other_adds
                                && replaces == Some(nth)
                                && side.blanks[n] == b.blanks[i] =>
                        {
                            other.blanks[*o]
                        }
                        _ => side.blanks[n],
                    };
                    new.push((place, blank, side.words[n], n == 0));
                }
            }
        }
        if by_line {
            new.sort_by_key(|(place, ..)| *place);
        }
        for (_, blank, word, is_first) in new {
            put(blank, word, is_first);
        }
        if i < b.words.len()
            && let (Some(of_f), Some(of_s)) = (in_file[i], in_store[i])
        {
            let blank = changed(b.blanks[i], f.blanks[of_f], s.blanks[of_s]);
            put(blank, b.words[i], i == 0);
        }
    }
    out.push_str(changed(b.end, f.end, s.end));
    Some(out)
}

/// Both sides changed the same word of the text, or one side deleted the word
/// that the other one changed.
fn changed_one_word(
    group: &[&str],
    b: &[Option<&Value>],
    f: &[Option<&Value>],
    s: &[Option<&Value>],
) -> bool {
    group[0] == "content"
        && matches!(
            (b[0], f[0], s[0]),
            (Some(Value::String(b)), Some(Value::String(f)), Some(Value::String(s)))
                if merged_words(b, f, s).is_none()
        )
}

/// The three-way merge of the text, when only plain text differs: marks would
/// stand on other words, and a changed type gives the text another meaning.
/// `None` also for a merge that [`can_be_used`] refuses.
fn merged_text(
    group: &[&str],
    b: &[Option<&Value>],
    f: &[Option<&Value>],
    s: &[Option<&Value>],
    merge: &dyn Merge,
) -> Option<String> {
    let (
        "content",
        Some(Some(Value::String(bt))),
        Some(Some(Value::String(ft))),
        Some(Some(Value::String(st))),
    ) = (group[0], b.first(), f.first(), s.first())
    else {
        return None;
    };
    let plain = group
        .iter()
        .enumerate()
        .skip(1)
        .all(|(i, k)| b[i] == f[i] && b[i] == s[i] && (*k != "marks" || b[i].is_none()));
    if !plain {
        return None;
    }
    let merged = match merge.merge(bt, ft, st) {
        MergeEnd::Merged(text) => MergeEnd::Merged(
            planted_faults::fault!(
                "holon-file-sync::words-that-both-sides-have-stand-two-times",
                merged_words(bt, ft, st),
                None
            )
            .unwrap_or(text),
        ),
        MergeEnd::TooLarge => MergeEnd::TooLarge,
    };
    match merged {
        MergeEnd::Merged(text) => (can_be_used(bt, ft, st, &text)
            && planted_faults::fault!(
                "holon-file-sync::a-word-that-both-sides-typed-counts-as-two-edits",
                true,
                !(ft.split_whitespace()).any(|w| count(bt, w) == 0 && count(st, w) > 0)
            ))
        .then_some(text),
        MergeEnd::TooLarge => None,
    }
}

/// The values of one line, three ways, group by group. `o`: the line in the
/// text before an open write.
fn values(
    f: &StoredBlock,
    b: Option<&StoredBlock>,
    o: Option<&StoredBlock>,
    s: &StoredBlock,
    rules: &Rules<'_>,
    out: &mut Meaning,
) {
    if have_equal_fields(&f.block, &s.block) {
        return;
    }
    let id = &f.block.id;
    let f_all = split_fields(&f.block);
    let raw_all = split_fields(&s.block);
    let shown_all = OnceCell::new();
    let b_all = b.or(o).map(|b| split_fields(&b.block));
    let o_all = o.map(|o| split_fields(&o.block));
    let gone_over = rules.chosen_later.get(id);
    let slot_all = gone_over.and_then(|line| Some(split_fields(&line.as_ref()?.block)));
    let brought_all = (rules.brought.and_then(|brought| brought.text.by_id.get(id)))
        .map(|was| split_fields(&was.block));
    let layout: BTreeSet<&str> = [Some(&f_all), Some(&raw_all), b_all.as_ref()]
        .into_iter()
        .flatten()
        .flat_map(|side| side.keys().map(String::as_str))
        .filter(|key| (rules.is_layout)(key))
        .collect();
    let layout = Vec::from_iter(layout);
    let mut done: BTreeSet<&str> = BTreeSet::from([DRAWER]);
    let mut drawer: BTreeMap<&str, Option<Value>> = BTreeMap::new();
    for key in f_all.keys().chain(raw_all.keys()).map(String::as_str) {
        if done.contains(key) {
            continue;
        }
        let group = group_of(&key, &layout);
        done.extend(group.iter().copied());
        let fv = group_values(group, &f_all);
        let raw = group_values(group, &raw_all);
        let ov = o_all.as_ref().map(|o| group_values(group, o));
        let bv = b_all.as_ref().map(|b| group_values(group, b));
        // The page can still show the values from before the open write.
        if fv == raw {
            if bv.as_ref() != Some(&fv) {
                out.met.insert(id.clone());
            }
            continue;
        }
        if ov.as_ref() == Some(&fv) {
            out.file_loses |= rules.old_in_doubt && bv.as_ref() != Some(&fv);
            continue;
        }
        let bv = match (ov, bv) {
            (Some(ov), Some(bv)) if edits_old(group, &fv, &bv, &ov) => Some(ov),
            (_, bv) => bv,
        };
        // The store has the word of the slot, so that one is what the file and
        // Holon changed since.
        let of_slot = (slot_all.as_ref())
            .filter(|_| bv.as_ref() == Some(&fv))
            .map(|line| group_values(group, line))
            .filter(|sv| {
                planted_faults::fault!(
                    "holon-file-sync::a-word-that-is-back-is-compared-with-the-last-sync",
                    lacks_one(sv, &fv),
                    false
                )
            });
        let back_over_slot = of_slot.is_some();
        // A take-in that wrote other lines and not this one: what the store has
        // here is of Holon.
        let of_holon = planted_faults::fault!(
            "holon-file-sync::a-word-of-holon-beside-a-hanging-take-in-gets-a-kept-copy",
            brought_all.is_none() && (rules.brought).is_some_and(|brought| brought.by_take_in),
            false
        );
        // The store has the word of an older text of the file.
        let of_older = (brought_all.as_ref())
            .map(|was| group_values(group, was))
            .filter(|was| planted_faults::fault!(
                "holon-file-sync::a-word-that-a-hanging-take-in-changed-stands-over-the-newer-text",
                *was == raw && bv.as_ref() == Some(&fv),
                false
            ));
        let bv = of_slot.or(of_older).or(bv);
        let same_as_base = bv.as_ref() == Some(&fv);
        let brought_back = planted_faults::fault!(
            "holon-file-sync::a-value-brought-back-after-a-stop-goes-without-a-copy",
            rules.brought_back && !of_holon,
            false
        );
        if same_as_base && !brought_back && !gone_over.is_some_and(Option::is_none) {
            if planted_faults::fault!(
                "holon-file-sync::a-take-in-drops-a-value-that-the-file-cannot-show",
                false,
                !layout.contains(&key)
                    && (rules.shown)(id).is_some_and(|s| !split_fields(&s.block).contains_key(key))
            ) {
                out.writes.push(BlockWrite::SetField {
                    block: id.clone(),
                    field: field_of(key),
                    value: None,
                });
            }
            continue;
        }
        let sv = if bv.as_ref() == Some(&raw) {
            raw.clone()
        } else {
            let shown = shown_all.get_or_init(|| {
                planted_faults::fault!(
                    "holon-file-sync::a-hidden-value-counts-as-a-change",
                    (rules.shown)(id),
                    None
                )
                .map_or_else(|| raw_all.clone(), |s| split_fields(&s.block))
            });
            group_values(group, shown)
        };
        if same_as_base || rules.store_stands {
            out.file_loses |= sv != fv;
            continue;
        }
        // The store can hold more than it shows, so nothing is written.
        if planted_faults::fault!(
            "holon-file-sync::the-same-edit-on-both-sides-counts-as-a-loss",
            fv == sv,
            false
        ) {
            out.met.insert(id.clone());
            continue;
        }
        if planted_faults::fault!(
            "holon-file-sync::an-edit-in-a-slot-goes-over-its-old-text-that-the-page-brought-back",
            rules.back.contains(id) && bv.as_ref() == Some(&sv),
            false
        ) {
            out.file_loses = true;
            continue;
        }
        let mut held = Vec::new();
        if bv.as_ref() != Some(&sv) {
            held = (rules.in_slots)(id);
            held.retain(|h| group_values(group, &split_fields(&h.line.block)) == sv);
        }
        let saved_later = planted_faults::fault!(
            "holon-file-sync::only-the-first-slot-is-asked-for-a-later-save",
            held.iter().any(|h| h.saved_later),
            held.first().is_some_and(|h| h.saved_later)
        );
        // Not merged: a later slot would not find a joined text as the value of
        // a slot.
        let gives_way = planted_faults::fault!(
            "holon-file-sync::a-slot-text-is-merged-with-the-value-of-a-later-save",
            saved_later,
            false
        );
        // No edit in Holon: the late save of a slot brought it, and this text
        // was not saved before it.
        let from_slot = bv.is_some()
            && planted_faults::fault!(
                "holon-file-sync::a-value-that-a-slot-brought-counts-as-an-edit-in-holon",
                !held.is_empty() && !saved_later,
                false
            );
        let new: Vec<Option<Value>> = match &bv {
            Some(bv)
                if planted_faults::fault!(
                    "holon-file-sync::a-text-is-merged-though-the-store-has-the-base",
                    sv == *bv,
                    false
                ) || from_slot
                    || gives_way =>
            {
                fv.iter().map(|v| v.cloned()).collect()
            }
            Some(bv) => {
                let Some(text) = merged_text(group, bv, &fv, &sv, rules.merge) else {
                    if planted_faults::fault!(
                        "holon-file-sync::each-text-that-is-not-merged-is-told-as-the-same-word",
                        changed_one_word(group, bv, &fv, &sv),
                        true
                    ) {
                        out.same_word.get_or_insert_with(|| id.clone());
                    }
                    out.file_loses = planted_faults::fault!(
                        "holon-file-sync::a-value-that-both-sides-changed-goes-without-a-copy",
                        true,
                        out.file_loses
                    );
                    continue;
                };
                let mut new: Vec<Option<Value>> = sv.iter().map(|v| v.cloned()).collect();
                new[0] = Some(Value::String(text));
                new
            }
            // Without a base a value that the file lacks can be one that it
            // cannot show.
            None if planted_faults::fault!(
                "holon-file-sync::without-a-base-an-empty-list-or-a-false-flag-goes-over-the-store",
                fv.iter().all(|v| says_nothing(*v)),
                fv.iter().all(Option::is_none)
            ) =>
            {
                continue;
            }
            None if fv[0] == sv[0] && !layout.contains(&key) => fv
                .iter()
                .zip(sv.iter().zip(&raw))
                .map(|(f, (s, raw))| f.or(*s).or(*raw).cloned())
                .collect(),
            None => fv.iter().map(|v| v.cloned()).collect(),
        };
        if new.iter().map(Option::as_ref).eq(sv.iter().copied()) {
            continue;
        }
        let changed: Vec<usize> = (0..group.len())
            .filter(|i| new[*i].as_ref() != raw[*i])
            .collect();
        if changed.is_empty() {
            continue;
        }
        if gives_way {
            out.file_loses = true;
            continue;
        }
        // A hidden member goes with its group: a mark would stand on other
        // words. The old form of a text is nothing that the file hides.
        let hidden_goes = changed.iter().any(|i| {
            raw[*i].is_some()
                && !planted_faults::fault!(
                    "holon-file-sync::a-layout-property-counts-as-a-value",
                    layout.contains(&group[*i]),
                    false
                )
                && planted_faults::fault!(
                    "holon-file-sync::a-value-that-the-file-shows-in-part-goes-without-a-copy",
                    !shows_whole(group[*i], sv[*i], raw[*i]),
                    sv[*i].is_none()
                )
        });
        let replaces = changed.iter().any(|i| raw[*i].is_some());
        // Only the file changed this line since before the open write.
        let brought = || {
            planted_faults::fault!(
                "holon-file-sync::a-value-that-a-hanging-take-in-brought-gets-a-kept-copy",
                (rules.brought.and_then(|brought| brought.text.by_id.get(id)))
                    .is_some_and(|was| unchanged_values(was, s, rules)),
                false
            )
        };
        let only_file = || {
            let before = (rules
                .before_write
                .and_then(|text| text.by_id.get(id).copied()))
            .or_else(|| {
                // The write brought the line into the file.
                planted_faults::fault!(
                    "holon-file-sync::an-edit-of-a-line-that-an-open-write-brought-keeps-a-copy",
                    o,
                    None
                )
            });
            let (Some(b), Some(o)) = (b, before) else {
                return false;
            };
            planted_faults::fault!(
                "holon-file-sync::a-value-that-holon-took-back-beside-an-open-write-goes-without-a-copy",
                unchanged_values(b, s, rules)
                    && planted_faults::fault!(
                        "holon-file-sync::a-replaced-line-that-the-open-write-changed-is-not-kept",
                        fields(&o.block) == fields(&b.block),
                        true
                    ),
                unchanged_values(o, s, rules)
            )
        };
        let back_again = || {
            let now = Vec::from_iter(new.iter().map(Option::as_ref));
            let before = (rules.before_write.and_then(|text| text.by_id.get(id)))
                .map(|line| split_fields(&line.block));
            let before = before.as_ref().map(|line| group_values(group, line));
            (before.iter().chain(&bv)).any(|base| brings_back(base, &sv, &now))
        };
        // Beside an older store: the text of the store came from a slot, and
        // this one brings a word back that the slot took out.
        let slot_took_it_out = || {
            let last = (rules.before_write.or(rules.deleted_from))
                .and_then(|text| text.by_id.get(id))
                .map(|line| split_fields(&line.block));
            let now = Vec::from_iter(new.iter().map(Option::as_ref));
            bv.is_none()
                && !held.is_empty()
                && last.is_some_and(|last| brings_back(&group_values(group, &last), &sv, &now))
        };
        // An older store shows it, and the user changed it in the file since.
        let last_sync_had_it = || {
            let last = rules.deleted_from.and_then(|last| last.by_id.get(id));
            planted_faults::fault!(
                "holon-file-sync::a-value-of-the-last-sync-in-an-older-store-gets-a-kept-copy",
                last.is_some_and(|last| unchanged_values(last, s, rules)),
                false
            )
        };
        let copy_has_all = || {
            let last = rules.copied_from.and_then(|last| last.by_id.get(id));
            last.is_some_and(|last| unchanged_values(last, s, rules))
                && planted_faults::fault!(
                    "holon-file-sync::a-copy-of-a-line-takes-a-word-of-the-last-sync-away",
                    !lacks_one(&new.iter().map(Option::as_ref).collect::<Vec<_>>(), &sv),
                    true
                )
        };
        let loses_a_word = || {
            let words = |side: &[Option<&Value>]| -> Vec<Option<Value>> {
                (group.iter().zip(side))
                    .map(|(key, value)| {
                        planted_faults::fault!(
                            "holon-file-sync::the-line-with-the-id-of-the-page-counts-as-a-text",
                            (rules.without_page_id)(key, (*value)?),
                            value.cloned()
                        )
                    })
                    .collect()
            };
            let now = words(&Vec::from_iter(new.iter().map(Option::as_ref)));
            let was = words(&sv);
            lacks_one(
                &Vec::from_iter(now.iter().map(Option::as_ref)),
                &Vec::from_iter(was.iter().map(Option::as_ref)),
            )
        };
        out.store_loses |= hidden_goes
            || (replaces
                && !copy_has_all()
                && (bv.is_none()
                    && !last_sync_had_it()
                    && planted_faults::fault!(
                        "holon-file-sync::a-text-with-each-word-of-the-store-gets-a-kept-copy",
                        loses_a_word()
                            || planted_faults::fault!(
                                "holon-file-sync::without-a-base-blanks-and-order-go-without-a-copy",
                                group[0] == "content" && !holds_whole(new[0].as_ref(), sv[0]),
                                false
                            ),
                        true
                    )
                    || from_slot
                    || planted_faults::fault!(
                        "holon-file-sync::a-word-that-a-slot-took-out-is-back-over-an-older-store-without-a-copy",
                        slot_took_it_out(),
                        false
                    )
                    || back_over_slot
                        && planted_faults::fault!(
                            "holon-file-sync::a-word-of-a-slot-goes-for-the-one-that-is-back-without-a-copy",
                            lacks_one(&new.iter().map(Option::as_ref).collect::<Vec<_>>(), &sv),
                            false
                        )
                    || planted_faults::fault!(
                        "holon-file-sync::a-slot-text-goes-over-a-later-save-of-the-page-without-a-copy",
                        rules.page_saved_later,
                        false
                    )
                    || (rules.keep_replaced
                        && planted_faults::fault!(
                            "holon-file-sync::a-replaced-text-is-kept-though-the-new-one-has-each-word",
                            loses_a_word()
                                || planted_faults::fault!(
                                    "holon-file-sync::a-word-that-was-taken-out-comes-back-without-a-copy",
                                    back_again(),
                                    false
                                ),
                            true
                        )
                        && !only_file()
                        && !brought())));
        if let Some(name) = key.strip_prefix(DRAWER_KEY) {
            drawer.insert(name, new[0].clone());
            continue;
        }
        let expected = planted_faults::fault!(
            "holon-file-sync::a-write-expects-only-its-own-member",
            (0..group.len()).collect(),
            changed.clone()
        );
        for i in expected {
            out.expects.push(Expect::Field {
                block: id.clone(),
                field: field_of(group[i]),
                value: raw_all.get(group[i]).cloned(),
            });
        }
        for i in changed {
            out.writes.push(BlockWrite::SetField {
                block: id.clone(),
                field: field_of(group[i]),
                value: new[i].clone(),
            });
        }
    }

    // An order that the file did not change since the last sync is none of its
    // edits.
    let file_keys = drawer_keys(&f_all);
    let file_ordered = planted_faults::fault!(
        "holon-file-sync::an-unchanged-order-of-the-file-goes-over-the-one-of-holon",
        !rules.store_stands
            && match &b_all {
                None => file_keys.is_some(),
                Some(base) => std::iter::once(base)
                    .chain(&o_all)
                    .all(|known| drawer_keys(known) != file_keys),
            },
        true
    );
    write_drawer(s, &raw_all, file_keys, file_ordered, drawer, out);
}

/// Puts the drawer together again. `changed`: the keys with a value from the
/// file. The keys stand as the file has them if it is `file_ordered`, else as
/// the store has them; the keys of the other side come behind.
fn write_drawer(
    s: &StoredBlock,
    raw: &BTreeMap<String, Value>,
    file_keys: Option<Vec<&str>>,
    file_ordered: bool,
    changed: BTreeMap<&str, Option<Value>>,
    out: &mut Meaning,
) {
    let store_keys = drawer_keys(raw);
    let mut values: BTreeMap<&str, Value> = raw
        .iter()
        .filter_map(|(key, value)| Some((key.strip_prefix(DRAWER_KEY)?, value.clone())))
        .collect();
    let same_values = changed.is_empty();
    for (key, value) in changed {
        match value {
            Some(value) => _ = values.insert(key, value),
            None => _ = values.remove(key),
        }
    }
    let (first, second) = if planted_faults::fault!(
        "holon-file-sync::the-keys-of-a-drawer-stand-as-the-store-has-them",
        file_ordered,
        false
    ) {
        (&file_keys, &store_keys)
    } else {
        (&store_keys, &file_keys)
    };
    let mut keys: Vec<&str> = Vec::new();
    for key in [first, second].into_iter().flatten().flatten() {
        if values.contains_key(key) && !keys.contains(key) {
            keys.push(key);
        }
    }
    let empty = first.as_ref().is_some_and(Vec::is_empty);
    let new = (!keys.is_empty() || empty).then_some(keys);
    if same_values && new == store_keys {
        return;
    }
    // Nobody can read the keys of the old one.
    out.store_loses |= planted_faults::fault!(
        "holon-file-sync::a-drawer-that-cannot-be-read-goes-without-a-copy",
        store_keys.is_none() && raw.contains_key(DRAWER),
        false
    );
    let (block, field) = (s.block.id.clone(), field_of(DRAWER));
    planted_faults::fault!(
        "holon-file-sync::a-drawer-is-written-over-one-that-the-job-did-not-read",
        out.expects.push(Expect::Field {
            block: block.clone(),
            field: field.clone(),
            value: fields(&s.block).remove(DRAWER),
        }),
        ()
    );
    out.writes.push(BlockWrite::SetField {
        block,
        field,
        value: new.map(|keys| drawer_text(&keys, &values)),
    });
}

/// A line of `text` has a value that this line has in none of the texts `kept`.
pub(crate) fn has_other_value(text: &[StoredBlock], kept: &[&[StoredBlock]]) -> bool {
    // The order of the keys is no value.
    let fields = |block: &holon_api::block::Block| {
        planted_faults::fault!(
            "holon-file-sync::known-keys-of-a-drawer-in-a-new-mix-count-as-a-value",
            {
                let mut all = split_fields(block);
                all.retain(|key, value| key != DRAWER || !matches!(value, Value::Array(_)));
                all
            },
            fields(block)
        )
    };
    let mut held: BTreeMap<&LineId, Vec<BTreeMap<String, Value>>> = BTreeMap::new();
    for b in kept.iter().copied().flatten() {
        held.entry(&b.block.id).or_default().push(fields(&b.block));
    }
    text.iter().any(|b| {
        let Some(held) = held.get(&b.block.id) else {
            return true;
        };
        let mut values = fields(&b.block).into_iter();
        values.any(|(key, value)| held.iter().all(|h| h.get(&key) != Some(&value)))
    })
}

/// `file` has a line, a value or a word of a line that is gone after `writes`.
/// `now` gives a line as the store has it.
pub(crate) fn goes_after(
    file: &[StoredBlock],
    now: impl Fn(&LineId) -> Option<StoredBlock>,
    writes: &[BlockWrite],
) -> bool {
    more_goes_after(file, &[], now, writes)
}

/// [`goes_after`] for only what `file` has and `base` has not.
pub(crate) fn more_goes_after(
    file: &[StoredBlock],
    base: &[StoredBlock],
    now: impl Fn(&LineId) -> Option<StoredBlock>,
    writes: &[BlockWrite],
) -> bool {
    let base: BTreeMap<&LineId, &StoredBlock> = base.iter().map(|b| (&b.block.id, b)).collect();
    let mut made = BTreeSet::new();
    let mut set: BTreeMap<&LineId, Vec<(&str, &Option<Value>)>> = BTreeMap::new();
    for write in writes {
        match write {
            BlockWrite::Create { block, .. } => _ = made.insert(&block.block.id),
            BlockWrite::SetField {
                block,
                field,
                value,
            } => set.entry(block).or_default().push((field.as_str(), value)),
            BlockWrite::Move { .. } | BlockWrite::Delete(_) => {}
        }
    }
    file.iter().any(|line| {
        let id = &line.block.id;
        if made.contains(id) {
            return false;
        }
        let base = base.get(id).map(|base| split_fields(&base.block));
        let mut after = match now(id) {
            Some(now) => fields(&now.block),
            None if base.is_none() => return true,
            None => BTreeMap::new(),
        };
        let base = base.unwrap_or_default();
        for (key, value) in set.get(id).into_iter().flatten() {
            after.remove(*key);
            after.extend((*value).clone().map(|value| (key.to_string(), value)));
        }
        let after = split_drawer(after);
        split_fields(&line.block).iter().any(|(key, value)| {
            if base.get(key) == Some(value) {
                return false;
            }
            match (key.as_str(), value, after.get(key)) {
                ("content", Value::String(shown), Some(Value::String(after))) => {
                    let base = match base.get(key) {
                        Some(Value::String(base)) => base.as_str(),
                        _ => "",
                    };
                    (shown.split_whitespace()).any(|word| {
                        let shown = count(shown, word);
                        count(after, word) < shown && count(base, word) < shown
                    })
                }
                // The order of the keys is no value.
                (DRAWER, Value::Array(_), _) => false,
                (_, _, after) => after != Some(value),
            }
        })
    })
}

pub(crate) fn field_of(key: &str) -> BlockWriteField {
    writable(key).expect("fields() keeps only writable names")
}

/// The user edited the text from before the open write: the file still shows an
/// old value that the write changes, or lacks a word that the write adds.
fn edits_old(
    group: &[&str],
    file: &[Option<&Value>],
    new: &[Option<&Value>],
    old: &[Option<&Value>],
) -> bool {
    let shows_old = (0..group.len()).any(|i| old[i] != new[i] && file[i] == old[i]);
    let lacks_word = match (group[0], file[0], new[0]) {
        ("content", Some(Value::String(f)), Some(Value::String(n))) => lacks_added(f, n, old[0]),
        _ => false,
    };
    shows_old || lacks_word
}

#[cfg(test)]
#[path = "../tests/world/char_merge.rs"]
mod char_merge;

#[cfg(test)]
pub(crate) mod tests {
    use holon_api::block::Block;
    use holon_org_format::models::OrgDocumentExt;
    use holon_org_format::org_props;
    use proptest::prelude::*;

    use super::*;
    use crate::record::LineMark;

    pub(crate) struct NoMerge;
    impl Merge for NoMerge {
        fn merge(&self, _: &str, _: &str, _: &str) -> MergeEnd {
            MergeEnd::TooLarge
        }
    }

    /// Joins the letters, so the words of both sides are gone.
    struct Joins;
    impl Merge for Joins {
        fn merge(&self, _: &str, file: &str, store: &str) -> MergeEnd {
            MergeEnd::Merged(format!("{file}{store}"))
        }
    }

    struct KeepsBoth;
    impl Merge for KeepsBoth {
        fn merge(&self, _: &str, file: &str, store: &str) -> MergeEnd {
            MergeEnd::Merged(format!("{file} {store}"))
        }
    }

    // All cases, not drawn ones: one word in the three texts, beside a word
    // that stays.
    #[test]
    fn a_word_is_back_only_when_the_base_had_it_and_the_store_lacks_it() {
        for form in 0..8 {
            let [base, was, now] = [1, 2, 4]
                .map(|bit| Value::String(if form & bit != 0 { "w1 w2" } else { "w2" }.into()));
            let back = super::brings_back(&[Some(&base)], &[Some(&was)], &[Some(&now)]);
            assert_eq!(back, form == 0b101, "{base:?} {was:?} {now:?}");
        }
        let [all, more] = ["w1", "w1 w7"].map(|text| Value::String(text.into()));
        assert!(super::brings_back(&[Some(&all)], &[None], &[Some(&more)]));
    }

    /// The last sync and the file show one text; between them a slot brought
    /// another one, and Holon can have changed that one since.
    // All cases, not drawn ones: only which words each text has counts.
    #[test]
    fn a_word_that_is_back_in_the_page_after_a_slot_stands() {
        let line = |text: &str| {
            let (id, page) = (EntityUri::block("l"), EntityUri::block("p"));
            StoredBlock {
                block: Block::new_text(id, page.clone(), text),
                place: Place {
                    parent: page,
                    after: None,
                },
            }
        };
        let texts = ["1", "2", "1 2", "2 3", "1 2 3"];
        let mut met = BTreeSet::new();
        for (file, slot, store) in (texts.iter())
            .flat_map(|f| texts.map(|t| (*f, t)))
            .flat_map(|(f, t)| texts.map(|s| (f, t, s)))
        {
            for known in [true, false] {
                let held = line(store);
                let later = BTreeMap::from([(EntityUri::block("l"), known.then(|| line(slot)))]);
                let rules = Rules {
                    deletes: true,
                    deleted_from: None,
                    stays: &|_| false,
                    keep_replaced: false,
                    copied_from: None,
                    before_write: None,
                    brought: None,
                    old_in_doubt: false,
                    slot: false,
                    page_saved_later: false,
                    back: &BTreeSet::new(),
                    chosen_later: &later,
                    store_stands: false,
                    brought_back: false,
                    by_text: &BTreeMap::new(),
                    tried_before: false,
                    shown: &|_| Some(held.clone()),
                    shown_alone: &|_| Some(held.clone()),
                    in_slots: &|_| Vec::new(),
                    comes_off: &|_| false,
                    is_layout: &|_| false,
                    without_page_id: &|_, value| Some(value.clone()),
                    merge: &KeepsBoth,
                    now: WallTime(0),
                };
                let mut out = Meaning::default();
                values(
                    &line(file),
                    Some(&line(file)),
                    None,
                    &held,
                    &rules,
                    &mut out,
                );
                let end = match out.writes.as_slice() {
                    [] => store.to_string(),
                    [
                        BlockWrite::SetField {
                            value: Some(Value::String(text)),
                            ..
                        },
                    ] => text.clone(),
                    other => panic!("{other:?}"),
                };
                let lacks =
                    |text: &str, of: &str| of.split_whitespace().any(|w| count(text, w) == 0);
                let case = format!("{file}, slot {slot} ({known}), store {store}: {end}");
                let went = known && lacks(slot, file);
                if went {
                    // A word that the slot has too can go by an edit in Holon.
                    let back = (file.split_whitespace()).filter(|w| count(slot, w) == 0);
                    for word in back {
                        assert!(count(&end, word) > 0, "a word left the file: {case}");
                    }
                    assert!(!out.file_loses, "{case}");
                    assert_eq!(out.store_loses, lacks(&end, store), "{case}");
                    met.insert((slot == store, out.store_loses));
                } else {
                    assert_eq!(end, store, "{case}");
                    assert!(!out.store_loses, "{case}");
                    assert_eq!(out.file_loses, !known && file != store, "{case}");
                }
            }
        }
        assert_eq!(met.len(), 4, "{met:?}");
    }

    // All cases, not drawn ones: only which of the four texts are equal counts,
    // and if the texts can be merged.
    #[test]
    fn a_text_that_a_slot_brought_gives_way_unless_it_was_saved_later() {
        let line = |text: &str| {
            let (id, page) = (EntityUri::block("l"), EntityUri::block("p"));
            StoredBlock {
                block: Block::new_text(id, page.clone(), text),
                place: Place {
                    parent: page,
                    after: None,
                },
            }
        };
        let meaning_of = |file: &StoredBlock,
                          base: Option<&StoredBlock>,
                          store: &StoredBlock,
                          slot: Option<(&StoredBlock, bool)>,
                          last: Option<&StoredBlock>,
                          merge: &dyn Merge| {
            let mut out = Meaning::default();
            let last = last.map(|line| Side::new(std::slice::from_ref(line)));
            let rules = Rules {
                deletes: true,
                deleted_from: last.as_ref(),
                stays: &|_| false,
                keep_replaced: false,
                copied_from: None,
                before_write: None,
                brought: None,
                old_in_doubt: false,
                slot: false,
                page_saved_later: false,
                back: &BTreeSet::new(),
                chosen_later: &BTreeMap::new(),
                store_stands: false,
                brought_back: false,
                tried_before: false,
                by_text: &BTreeMap::new(),
                shown: &|_| Some(store.clone()),
                shown_alone: &|_| Some(store.clone()),
                in_slots: &|_| {
                    let slot = slot.map(|(line, saved_later)| InSlot {
                        line: line.clone(),
                        saved_later,
                    });
                    slot.into_iter().collect()
                },
                comes_off: &|_| false,
                is_layout: &|_| false,
                without_page_id: &|_, value| Some(value.clone()),
                merge,
                now: WallTime(0),
            };
            values(file, base, None, store, &rules, &mut out);
            out
        };
        // Only lacks a value of the later slot, alone or beside an equal one.
        let text = |t: &str| Value::String(t.to_string());
        let state = ("task_state", text("TODO"));
        let category = ("task_state_category", text("active"));
        for (file, store) in [
            (one_line(&[]), one_line(&[("p", text("x"))])),
            (
                one_line(std::slice::from_ref(&state)),
                one_line(&[state, category]),
            ),
        ] {
            let out = meaning_of(&file, None, &store, Some((&store, true)), None, &NoMerge);
            let nothing = out.writes.is_empty() && !out.file_loses && !out.store_loses;
            assert!(nothing, "{file:?}, {store:?}: {:?}", out.writes);
        }
        // Without a base, only a text that is not whole in the file needs a
        // kept copy. Blanks at the end of a line do not count.
        for (file, store, lacks) in [
            ("1 2", "1", false),
            ("2 1", "1 2", true),
            ("1 2", "1  2", true),
            ("1  2", "1 2", false),
            ("1\n2", "1  \n2 ", false),
            ("1  \n2", "  1\n2", true),
            ("1", "1 2", true),
            ("1", "1 1", true),
            ("2", "1", true),
        ] {
            let out = meaning_of(&line(file), None, &line(store), None, None, &NoMerge);
            assert_eq!(out.writes.len(), 1, "{file:?} over {store:?}");
            assert_eq!(out.store_loses, lacks, "{file:?} over {store:?}");
        }
        // Each line of the store keeps its indentation, or a copy has it.
        let source = |text: &str| {
            let mut source = line("");
            let page = source.block.parent_id.clone();
            source.block = Block::new_source(source.block.id.clone(), page, "rust", text);
            source
        };
        let indents = Vec::from_iter((0..3usize).flat_map(|a| (0..3usize).map(move |b| (a, b))));
        let code = |(a, b): (usize, usize)| format!("{}if x\n{}y", " ".repeat(a), " ".repeat(b));
        for (was, now) in (indents.iter()).flat_map(|w| indents.iter().map(move |n| (*w, *n))) {
            let store = code(was);
            for file in [
                code(now),
                format!("\n{}", code(now)),
                format!("new\n{}\nnew", code(now)),
            ] {
                if file == store {
                    continue;
                }
                for block in [&line as &dyn Fn(&str) -> StoredBlock, &source] {
                    let out = meaning_of(&block(&file), None, &block(&store), None, None, &NoMerge);
                    let lost = now.0 < was.0 || now.1 < was.1;
                    assert_eq!(out.writes.len(), 1, "{file:?} over {store:?}");
                    assert_eq!(out.store_loses, lost, "{file:?} over {store:?}");
                }
            }
        }
        // The store is older than the last sync, and the file has each word of
        // it.
        for (last, store, of_slot, lost) in [
            ("1 7", "", true, true),
            ("1 2 7", "2", true, true),
            ("1 7", "", false, false),
            ("1 7", "1 7", true, false),
            ("", "", true, false),
        ] {
            let (file, store) = (line("1 2 7"), line(store));
            let slot = of_slot.then_some((&store, false));
            let out = meaning_of(&file, None, &store, slot, Some(&line(last)), &NoMerge);
            assert_eq!(out.writes.len(), 1, "{last:?}, {store:?}");
            assert_eq!(out.store_loses, lost, "{last:?}, {store:?}");
        }
        let texts = ["1", "2", "3", "4"];
        let merges: [(&str, &dyn Merge); 3] = [
            ("no merge", &NoMerge),
            ("joins", &Joins),
            ("keeps both", &KeepsBoth),
        ];
        for (base, file, store) in (texts.map(Some).into_iter().chain([None]))
            .flat_map(|b| texts.map(|f| (b, f)))
            .flat_map(|(b, f)| texts.map(|s| (b, f, s)))
        {
            let slots = texts
                .into_iter()
                .flat_map(|t| [(t, false), (t, true)])
                .map(Some);
            for (slot, (name, merge)) in slots
                .chain([None])
                .flat_map(|slot| merges.map(|merge| (slot, merge)))
            {
                let in_slot = slot.map(|(text, later)| (line(text), later));
                let out = meaning_of(
                    &line(file),
                    base.map(line).as_ref(),
                    &line(store),
                    in_slot.as_ref().map(|(line, later)| (line, *later)),
                    None,
                    merge,
                );
                let whole = Some(file.to_string());
                let (lands, file_loses, store_loses) = match () {
                    _ if file == store || Some(file) == base => (None, false, false),
                    _ if Some(store) == base => (whole, false, false),
                    _ if slot == Some((store, true)) => (None, true, false),
                    _ if slot == Some((store, false)) || base.is_none() => (whole, false, true),
                    _ if name == "keeps both" => (Some(format!("{file} {store}")), false, false),
                    _ => (None, true, false),
                };
                let case =
                    format!("base {base:?}, file {file}, store {store}, slot {slot:?}, {name}");
                let writes = lands.map(|text| BlockWrite::SetField {
                    block: EntityUri::block("l"),
                    field: field_of("content"),
                    value: Some(Value::String(text)),
                });
                assert_eq!(out.writes, Vec::from_iter(writes), "{case}");
                assert_eq!(
                    (out.file_loses, out.store_loses),
                    (file_loses, store_loses),
                    "{case}"
                );
            }
        }
    }

    // All cases, not drawn ones: the input is a closed list of fields.
    #[test]
    fn lists_and_flags_go_to_the_store_as_arrays_and_booleans() {
        let texts = |items: &[&str]| {
            Value::Array(items.iter().map(|i| Value::String(i.to_string())).collect())
        };
        let page = EntityUri::block("p");
        let line = |edit: &dyn Fn(&mut Block)| {
            let mut block = Block::new_text(EntityUri::block("l"), page.clone(), "text");
            (block.created_at, block.updated_at) = (0, 0);
            edit(&mut block);
            StoredBlock {
                block,
                place: Place {
                    parent: page.clone(),
                    after: None,
                },
            }
        };
        let uris = || vec![EntityUri::block("x"), EntityUri::block("y")];
        let cases: [(&str, StoredBlock, Value, Value); 6] = [
            (
                "tags",
                line(&|b| b.tags = ["x".to_string(), "y".to_string()].into_iter().collect()),
                texts(&[]),
                texts(&["x", "y"]),
            ),
            (
                "requires",
                line(&|b| b.requires = uris()),
                texts(&[]),
                texts(&["block:x", "block:y"]),
            ),
            (
                "advice_suppressed",
                line(&|b| b.advice_suppressed = uris()),
                texts(&[]),
                texts(&["block:x", "block:y"]),
            ),
            (
                "contributes_to",
                line(&|b| b.contributes_to = uris()),
                texts(&[]),
                texts(&["block:x", "block:y"]),
            ),
            (
                "collapsed",
                line(&|b| b.collapsed = true),
                Value::Boolean(false),
                Value::Boolean(true),
            ),
            (
                "widget_only",
                line(&|b| b.widget_only = true),
                Value::Boolean(false),
                Value::Boolean(true),
            ),
        ];
        let top = StoredBlock {
            block: Block::new_text(page.clone(), EntityUri::block("root"), "a"),
            place: Place {
                parent: EntityUri::block("root"),
                after: None,
            },
        };
        for (field, set, none, some) in cases {
            for (old, new, from, to) in [
                (line(&|_| ()), set.clone(), &none, &some),
                (set.clone(), line(&|_| ()), &some, &none),
            ] {
                let side = |l: &StoredBlock| [top.clone(), l.clone()];
                let (file, store) = (side(&new), side(&old));
                let (file, store) = (Side::new(&file), Side::new(&store));
                let rules = Rules {
                    deletes: true,
                    deleted_from: Some(&store),
                    stays: &|_| false,
                    keep_replaced: false,
                    copied_from: None,
                    before_write: None,
                    brought: None,
                    old_in_doubt: false,
                    slot: false,
                    page_saved_later: false,
                    back: &BTreeSet::new(),
                    chosen_later: &BTreeMap::new(),
                    store_stands: false,
                    brought_back: false,
                    tried_before: false,
                    by_text: &BTreeMap::new(),
                    shown: &|_| Some(old.clone()),
                    shown_alone: &|_| Some(old.clone()),
                    in_slots: &|_| Vec::new(),
                    comes_off: &|_| false,
                    is_layout: &|_| false,
                    without_page_id: &|_, value| Some(value.clone()),
                    merge: &NoMerge,
                    now: WallTime(0),
                };
                let meaning = meaning(
                    &file,
                    Some(&store),
                    None,
                    Some(&store),
                    &BTreeMap::new(),
                    &[],
                    &rules,
                );
                assert_eq!(fields(&new.block)[field], *to);
                let (block, field) = (EntityUri::block("l"), field_of(field));
                assert_eq!(
                    meaning.expects,
                    [Expect::Field {
                        block: block.clone(),
                        field: field.clone(),
                        value: Some(from.clone())
                    }]
                );
                assert_eq!(
                    meaning.writes,
                    [BlockWrite::SetField {
                        block,
                        field,
                        value: Some(to.clone())
                    }]
                );
            }
        }
    }

    // All cases, not drawn ones: only which of the texts are equal counts. The
    // second value shows that the whole line decides, not the value that the
    // file replaces.
    #[test]
    fn a_take_in_that_closes_a_write_keeps_each_replaced_line_that_the_write_or_holon_changed() {
        let line = |(text, other): (&str, &str)| {
            let (id, page) = (EntityUri::block("l"), EntityUri::block("p"));
            let mut block = Block::new_text(id, page.clone(), text);
            block
                .properties
                .insert("other".into(), Value::String(other.into()));
            StoredBlock {
                block,
                place: Place {
                    parent: page,
                    after: None,
                },
            }
        };
        let values_of = ["1", "2", "3"];
        let all = values_of
            .into_iter()
            .flat_map(|t| values_of.map(|o| (t, o)));
        let all: Vec<(&str, &str)> = all.collect();
        let mut without_copy = 0;
        for (old, new) in all.iter().flat_map(|o| all.iter().map(move |n| (*o, *n))) {
            for (file, store) in all.iter().flat_map(|f| all.iter().map(move |s| (*f, *s))) {
                // After a write that landed the old values are no excuse.
                for (old, landed) in [(None, false), (Some(old), false), (Some(old), true)] {
                    let old_line = old.map(line);
                    let old_side = old_line
                        .as_ref()
                        .map(|b| Side::new(std::slice::from_ref(b)));
                    let mut out = Meaning::default();
                    let rules = Rules {
                        deletes: false,
                        deleted_from: None,
                        stays: &|_| false,
                        keep_replaced: true,
                        copied_from: None,
                        before_write: old_side.as_ref(),
                        brought: None,
                        old_in_doubt: false,
                        slot: false,
                        page_saved_later: false,
                        back: &BTreeSet::new(),
                        chosen_later: &BTreeMap::new(),
                        store_stands: false,
                        brought_back: false,
                        tried_before: false,
                        by_text: &BTreeMap::new(),
                        shown: &|_| Some(line(store)),
                        shown_alone: &|_| Some(line(store)),
                        in_slots: &|_| Vec::new(),
                        comes_off: &|_| false,
                        is_layout: &|_| false,
                        without_page_id: &|_, value| Some(value.clone()),
                        merge: &NoMerge,
                        now: WallTime(0),
                    };
                    let o = old_line.as_ref().filter(|_| !landed);
                    values(
                        &line(file),
                        Some(&line(new)),
                        o,
                        &line(store),
                        &rules,
                        &mut out,
                    );
                    let only_the_file_changed = old == Some(new) && new == store;
                    let replaces = !out.writes.is_empty();
                    without_copy += usize::from(replaces && only_the_file_changed);
                    assert_eq!(
                        out.store_loses,
                        replaces && !only_the_file_changed,
                        "old {old:?}, new {new:?}, store {store:?}, file {file:?}, landed {landed}"
                    );
                }
            }
        }
        assert_eq!(
            without_copy,
            2 * 9 * 8,
            "each file text but the one of the store"
        );
    }

    // All cases, not drawn ones: up to three known lines, each with a property
    // of its own, and one change of each kind.
    #[test]
    fn a_line_without_an_id_is_its_own_known_line() {
        let page = EntityUri::block("page");
        let page_file = FileKey::parse("a.org").expect("a path");
        let line = |id: &str, parent: &EntityUri, text: &str, p: &str| {
            let id = EntityUri::block(id);
            let mut block = Block::new_text(id, parent.clone(), text);
            block
                .properties
                .insert("p".to_string(), Value::String(p.to_string()));
            StoredBlock {
                block,
                place: Place {
                    parent: parent.clone(),
                    after: None,
                },
            }
        };
        let head = line("page", &EntityUri::block("root"), "a page", "");
        let texts = ["A", "B"];
        let known: Vec<Vec<&str>> = (0..=3u32)
            .flat_map(|n| {
                (0..2usize.pow(n)).map(move |c| (0..n).map(|i| texts[(c >> i) & 1]).collect())
            })
            .collect();
        for known in known {
            let n = known.len();
            let text: Vec<StoredBlock> = std::iter::once(head.clone())
                .chain(
                    known
                        .iter()
                        .enumerate()
                        .map(|(i, t)| line(&format!("known-{i}"), &page, t, &i.to_string())),
                )
                .collect();
            // What the file has: the known line, its text, its property and
            // whether it stands below the line before it.
            type Now<'a> = (Option<usize>, &'a str, String, bool);
            let same: Vec<Now<'_>> = known
                .iter()
                .enumerate()
                .map(|(i, t)| (Some(i), *t, i.to_string(), false))
                .collect();
            let mut files: Vec<(Vec<Now<'_>>, bool)> = Vec::new();
            for gone in 0..1 << n {
                let rest: Vec<Now<'_>> =
                    (same.iter().enumerate().filter(|(i, _)| gone >> i & 1 == 0))
                        .map(|(_, l)| l.clone())
                        .collect();
                files.push((rest.clone(), true));
                for (at, new) in (0..=rest.len()).flat_map(|at| texts.map(|t| (at, t))) {
                    let mut file = rest.clone();
                    file.insert(at, (None, new, "new".to_string(), false));
                    files.push((file, true));
                }
            }
            for i in 0..n {
                let mut file = same.clone();
                file[i].2 = "edited".to_string();
                files.push((file, true));
                // The store does not say that a line at another place is this
                // one.
                let mut file = same.clone();
                file[i].3 = i > 0;
                files.push((file, false));
            }
            for changed in 1..1 << n {
                let mut file = same.clone();
                for i in (0..n).filter(|i| changed >> i & 1 == 1) {
                    file[i].1 = "C";
                }
                files.push((file, false));
            }
            // Which of two equal lines is which does not show here.
            let mut file = same.clone();
            file.reverse();
            file.iter_mut().for_each(|l| l.0 = None);
            files.push((file, true));
            let without_id: Vec<NewId> = (0..n)
                .map(|i| NewId {
                    place: EntityUri::block(&format!("old-place-{i}")),
                    id: EntityUri::block(&format!("known-{i}")),
                    text: TextHash::of(known[i]),
                })
                .collect();
            for (file, in_store) in files {
                let mut blocks = vec![head.clone()];
                for (at, (_, text, p, deeper)) in file.iter().enumerate() {
                    let parent = if *deeper {
                        blocks[at].block.id.clone()
                    } else {
                        page.clone()
                    };
                    blocks.push(line(&format!("place-{at}"), &parent, text, p));
                }
                let parsed = Parsed {
                    page: Some(page.clone()),
                    without_id: blocks[1..].iter().map(|b| b.block.id.clone()).collect(),
                    blocks,
                    seconds: Default::default(),
                };
                let first = Known {
                    text: &text,
                    text_without_id: &without_id,
                    ..Known::default()
                };
                let had_ids = Known {
                    text: &text,
                    ..Known::default()
                };
                let store = in_store.then_some(Known {
                    store: &text,
                    ..Known::default()
                });
                for (known_now, had_id) in [(first, false), (had_ids, true)]
                    .into_iter()
                    .chain(store.map(|s| (s, true)))
                {
                    let ids = with_ids(&page_file, &page, &parsed, &known_now, true, None);
                    let ids: Vec<&EntityUri> =
                        ids.blocks[1..].iter().map(|b| &b.block.id).collect();
                    let case = format!("{:?} {file:?}: {ids:?}", text[1..].len());
                    let once: BTreeSet<&&EntityUri> = ids.iter().collect();
                    assert_eq!(once.len(), ids.len(), "{case}");
                    let text_of = |id: &EntityUri| {
                        (0..n).find(|i| without_id[*i].id == *id).map(|i| known[i])
                    };
                    for ((own, now, ..), id) in file.iter().zip(&ids) {
                        if let Some(own) = own {
                            let is_own = **id == without_id[*own].id;
                            assert_eq!(is_own, known[*own] == *now || !had_id, "{case}");
                        }
                        // The own line of this id is not in the file.
                        if let Some(before) = text_of(id).filter(|before| before != now) {
                            assert!(!had_id, "{case}");
                            for ((_, other, ..), other_id) in file.iter().zip(&ids) {
                                assert!(
                                    before != *other || text_of(other_id) == Some(before),
                                    "{case}"
                                );
                            }
                        }
                    }
                }
            }
        }
    }

    /// A text with these lines, each at its depth, as a format reads it.
    fn parsed(page: &LineId, lines: &[(usize, Option<&str>, &str)]) -> Parsed {
        let new = |id: &LineId, place: Place, text: &str| StoredBlock {
            block: Block::new_text(id.clone(), place.parent.clone(), text),
            place,
        };
        let top = Place {
            parent: EntityUri::block("root"),
            after: None,
        };
        let mut blocks = vec![new(page, top, "a page")];
        let mut without_id = BTreeSet::new();
        let mut seconds = BTreeMap::new();
        let mut written = BTreeSet::from([page.clone()]);
        // The lines above the next one, each with its last child.
        let mut above: Vec<(LineId, Option<LineId>)> = vec![(page.clone(), None)];
        for (at, (depth, id, text)) in lines.iter().enumerate() {
            let place = EntityUri::block(&format!("place-{at}"));
            let id = match id.map(EntityUri::block) {
                Some(id) if written.insert(id.clone()) => id,
                Some(id) => {
                    seconds.insert(place.clone(), id);
                    place
                }
                None => {
                    without_id.insert(place.clone());
                    place
                }
            };
            above.truncate(depth + 1);
            let (parent, last) = above.last_mut().expect("the page is above each line");
            let place = Place {
                parent: parent.clone(),
                after: last.replace(id.clone()),
            };
            blocks.push(new(&id, place, text));
            above.push((id, None));
        }
        Parsed {
            page: Some(page.clone()),
            blocks,
            without_id,
            seconds,
        }
    }

    // All cases, not drawn ones: each line of the last sync is a word, without
    // a value or with one of two, or another word; the file has each part of
    // them, with one line changed or the other word moved; the store has each
    // line as it was, changed or deleted. An empty line can only be equal to
    // another one, so two lines are enough for it. The third line is an equal
    // one or the other word, and a fourth line is new only when the other word
    // stands between two equal ones. A deleted line is to the choice as a
    // changed one, so two lines are enough for it too.
    #[test]
    fn a_word_of_a_line_without_an_id_stands_when_an_equal_line_did_not_change() {
        type Line = (&'static str, Option<&'static str>);
        const IDS: [&str; 4] = ["k0", "k1", "k2", "k3"];
        const OTHER: Line = ("B", None);
        #[derive(Clone, Copy, PartialEq, Debug)]
        enum InStore {
            Same,
            OtherWord,
            OtherValue,
            Deleted,
        }
        fn all<T: Copy>(of: &[Vec<T>]) -> Vec<Vec<T>> {
            of.iter().fold(vec![Vec::new()], |lists, of| {
                let longer = |l: Vec<T>| of.iter().map(move |x| [&l[..], &[*x]].concat());
                lists.into_iter().flat_map(longer).collect()
            })
        }
        let page = EntityUri::block("page");
        let file = FileKey::parse("a.org").expect("a path");
        let text = |lines: &[(Option<&str>, Line)]| {
            let plain: Vec<_> = lines.iter().map(|(id, l)| (0, *id, l.0)).collect();
            let mut parsed = parsed(&page, &plain);
            for (b, (_, (_, p))) in parsed.blocks[1..].iter_mut().zip(lines) {
                let p = p.map(|p| ("p".to_string(), Value::String(p.to_string())));
                b.block.properties.extend(p);
            }
            parsed
        };
        let one_value = |word| vec![(word, None), (word, Some("1"))];
        let two_values = |word| [one_value(word), vec![(word, Some("2"))]].concat();
        let a = one_value("A");
        let a2 = two_values("A");
        let other = vec![OTHER];
        let last_syncs = [
            vec![a2.clone()],
            vec![a2.clone(), a2.clone()],
            vec![two_values(""), two_values("")],
            vec![a.clone(), a.clone(), vec![("A", None)]],
            vec![a2.clone(), other.clone(), a2.clone()],
            vec![a2.clone(), a2, other.clone()],
            vec![a.clone(), other.clone(), a.clone(), a.clone()],
            vec![a.clone(), a.clone(), other, a],
        ];
        for known in last_syncs.iter().flat_map(|of| all(of)) {
            let n = known.len();
            let of_store = |i: usize, now: InStore| match (now, known[i]) {
                (InStore::Same, line) => Some(line),
                (InStore::OtherWord, (_, p)) => Some((["C0", "C1", "C2", "C3"][i], p)),
                (InStore::OtherValue, (word, _)) => Some((word, Some("9"))),
                (InStore::Deleted, _) => None,
            };
            let with_id = |i: usize, line: Line| (Some(IDS[i]), line);
            let lines: Vec<_> = (0..n).map(|i| with_id(i, known[i])).collect();
            let last = text(&lines).blocks;
            let without_id: Vec<NewId> = (last[1..].iter().zip(0..))
                .map(|(b, i)| NewId {
                    place: EntityUri::block(&format!("place-{i}")),
                    id: b.block.id.clone(),
                    text: TextHash::of(&b.block.content),
                })
                .collect();
            let states: Vec<Vec<InStore>> = (known.iter())
                .map(|line| {
                    let mut states = vec![InStore::Same];
                    if *line != OTHER {
                        states.push(InStore::OtherWord);
                        states.extend(line.1.map(|_| InStore::OtherValue));
                        states.extend((n < 3).then_some(InStore::Deleted));
                    }
                    states
                })
                .collect();
            let stores: Vec<_> = (all(&states).into_iter())
                .map(|now| {
                    let lines: Vec<_> = (0..n)
                        .filter_map(|i| Some(with_id(i, of_store(i, now[i])?)))
                        .collect();
                    (now, text(&lines).blocks)
                })
                .collect();
            let mut files: Vec<(Vec<Line>, bool)> = Vec::new();
            for part in 1..1 << n {
                let part: Vec<Line> = (0..n)
                    .filter(|i| part >> i & 1 == 1)
                    .map(|i| known[i])
                    .collect();
                let other = part.iter().position(|l| *l == OTHER);
                if n == 4 && !(part.len() == 2 && other.is_some()) {
                    continue;
                }
                files.push((part.clone(), true));
                for to in 0..part.len() {
                    let mut file = part.clone();
                    match other {
                        None => file[to].0 = "N",
                        Some(other) if other != to && n < 4 => {
                            let line = file.remove(other);
                            file.insert(to, line);
                        }
                        Some(_) => continue,
                    }
                    files.push((file, false));
                }
            }
            for (in_file, same) in files {
                let lines: Vec<_> = in_file.iter().map(|l| (None, *l)).collect();
                let now = text(&lines);
                // Which known line each line of the file is.
                let ids = |store: &[StoredBlock]| -> Vec<Option<usize>> {
                    let known = Known {
                        text: &last,
                        text_without_id: &without_id,
                        store,
                        ..Known::default()
                    };
                    let found = with_ids(&file, &page, &now, &known, true, None).blocks;
                    let at = |b: &StoredBlock| {
                        IDS.iter().position(|id| b.block.id == EntityUri::block(id))
                    };
                    found[1..].iter().map(at).collect()
                };
                let by_order = ids(&[]);
                for (in_store, store) in &stores {
                    let found = ids(store);
                    let case = format!("{known:?} {in_file:?} {in_store:?}: {found:?}");
                    let lines: BTreeSet<&usize> = found.iter().flatten().collect();
                    assert_eq!(lines.len(), found.iter().flatten().count(), "{case}");
                    if same {
                        assert!(by_order.is_sorted(), "{case}, before {by_order:?}");
                    }
                    if in_store.iter().all(|s| *s == InStore::Same) {
                        assert_eq!(found, by_order, "{case}");
                    }
                    // The page after the take-in: what both sides say of each
                    // line of the file, and the lines that only Holon changed.
                    let page_after = |found: &[Option<usize>]| -> Vec<Line> {
                        let not_in_file = (0..n)
                            .filter(|i| in_store[*i] != InStore::Same && !found.contains(&Some(*i)))
                            .filter_map(|i| of_store(i, in_store[i]));
                        let of_file = found.iter().zip(&in_file).filter_map(|(id, line)| {
                            let Some(i) = *id else {
                                return Some(*line);
                            };
                            let (last, store) = (known[i], of_store(i, in_store[i])?);
                            let word = if line.0 == last.0 { store.0 } else { line.0 };
                            let value = if line.1 == last.1 { store.1 } else { line.1 };
                            Some((word, value))
                        });
                        of_file.chain(not_in_file).collect()
                    };
                    let after = page_after(&found);
                    let without_exchange = page_after(&by_order);
                    let unchanged = |same: &dyn Fn(&Line) -> bool| {
                        (0..n).any(|i| in_store[i] == InStore::Same && same(&known[i]))
                    };
                    for (at, line) in in_file.iter().enumerate() {
                        if *line == ("", None) {
                            assert_eq!(found[at], by_order[at], "{case}");
                            continue;
                        }
                        let word = |l: &Line| l.0 == line.0;
                        let whole = |l: &Line| l == line;
                        let no_word = line.0.is_empty();
                        assert!(
                            no_word || !unchanged(&word) || after.iter().any(word),
                            "{case}"
                        );
                        assert!(!unchanged(&whole) || after.iter().any(whole), "{case}");
                        let value = |l: &Line| l.1 == line.1;
                        assert!(
                            !without_exchange.iter().any(value) || after.iter().any(value),
                            "{case}: a value of the file goes"
                        );
                    }
                }
            }
        }
    }

    /// Each list of `n` depths that lines can have.
    fn all_depths(n: usize) -> Vec<Vec<usize>> {
        (1..n).fold(vec![vec![0]], |all, _| {
            let next = |d: Vec<usize>| {
                (0..=d[d.len() - 1] + 1).map(move |new| [d.as_slice(), &[new]].concat())
            };
            all.into_iter().flat_map(next).collect()
        })
    }

    // All cases, not drawn ones: up to four lines with two ids, the one of the
    // page or none, at each depth; for up to three, one line put in or taken
    // out.
    #[test]
    fn a_line_below_a_pasted_line_stands_below_it() {
        let page = EntityUri::block("page");
        let file = FileKey::parse("a.org").expect("a path");
        const IDS: [Option<&str>; 4] = [Some("l"), Some("m"), Some("page"), None];
        const TEXTS: [&str; 4] = ["A", "B", "C", "D"];
        let mut below_second = 0;
        for n in 1..=4 {
            for (depths, ids) in all_depths(n)
                .into_iter()
                .flat_map(|d| (0..IDS.len().pow(n as u32)).map(move |c| (d.clone(), c)))
            {
                let lines: Vec<(usize, Option<&str>, &str)> = (0..n)
                    .map(|i| {
                        (
                            depths[i],
                            IDS[ids / IDS.len().pow(i as u32) % IDS.len()],
                            TEXTS[i],
                        )
                    })
                    .collect();
                // The line above each line; the page is 0.
                let parents: Vec<usize> = (0..n)
                    .map(|i| {
                        (0..i)
                            .rev()
                            .find(|j| depths[*j] < depths[i])
                            .map_or(0, |j| j + 1)
                    })
                    .collect();
                let written = |at: usize| match at.checked_sub(1).map(|i| lines[i].1) {
                    None => "page".to_string(),
                    Some(id) => id.map_or_else(|| format!("place-{}", at - 1), str::to_string),
                };
                let first = with_ids(
                    &file,
                    &page,
                    &parsed(&page, &lines),
                    &Known::default(),
                    true,
                    None,
                );
                let case = format!("{lines:?}: {:?}", first.blocks);
                let id = |at: usize| &first.blocks[at].block.id;
                assert_eq!(
                    first
                        .blocks
                        .iter()
                        .map(|b| &b.block.id)
                        .collect::<BTreeSet<_>>()
                        .len(),
                    n + 1,
                    "{case}"
                );
                for at in 1..=n {
                    let is_first = (0..at).all(|before| written(before) != written(at));
                    let has_written = is_first && lines[at - 1].1.is_some();
                    assert_eq!(
                        *id(at) == EntityUri::block(&written(at)),
                        has_written,
                        "{case}"
                    );
                    let after = (1..at).rev().find(|b| parents[b - 1] == parents[at - 1]);
                    let place = Place {
                        parent: id(parents[at - 1]).clone(),
                        after: after.map(|a| id(a).clone()),
                    };
                    assert_eq!(first.blocks[at].place, place, "{case}");
                    assert_eq!(first.blocks[at].block.parent_id, place.parent, "{case}");
                    below_second += usize::from(first.new_ids.iter().any(|n| n.id == place.parent));
                }
                // A second line is the same one in the next text.
                let edited: Vec<_> = lines.iter().map(|(d, id, _)| (*d, *id, "E")).collect();
                let known = Known {
                    text: &first.blocks,
                    text_without_id: &first.new_ids,
                    ..Known::default()
                };
                let next = with_ids(&file, &page, &parsed(&page, &edited), &known, true, None);
                let next_ids = Vec::from_iter(next.blocks.iter().map(|b| &b.block.id));
                assert_eq!(next_ids, Vec::from_iter((0..=n).map(id)), "{case}");
                if n > 3 {
                    continue;
                }
                let put_in = (0..=n)
                    .flat_map(|at| IDS.map(|id| (at, id)))
                    .map(|(at, id)| {
                        let mut now = lines.clone();
                        now.insert(at, (depths.get(at).copied().unwrap_or(0), id, "N"));
                        now
                    });
                let taken_out = (0..n).map(|at| {
                    let mut now = lines.clone();
                    now.remove(at);
                    now
                });
                let is_text = |l: &Vec<(usize, _, _)>| {
                    l.first().is_none_or(|l| l.0 == 0) && l.windows(2).all(|l| l[1].0 <= l[0].0 + 1)
                };
                for now in put_in.chain(taken_out).filter(is_text) {
                    let next = with_ids(&file, &page, &parsed(&page, &now), &known, true, None);
                    for (i, (_, written, text)) in now.iter().enumerate() {
                        let found = &next.blocks[i + 1].block.id;
                        let case = format!("{now:?}, before {lines:?}: {:?}", next.blocks);
                        let before = lines.iter().position(|l| l.2 == *text).map(|i| id(i + 1));
                        let held = lines.iter().find(|l| l.1 == *written).map(|l| (l.1, l.2));
                        let holds = match now.iter().position(|l| Some((l.1, l.2)) == held) {
                            Some(at) => at == i,
                            None => now[..i].iter().all(|l| l.1 != *written),
                        };
                        match written.map(EntityUri::block) {
                            Some(written) if holds && written != page => {
                                assert_eq!(*found, written, "{case}")
                            }
                            _ => match before {
                                Some(before) => assert_eq!(found, before, "{case}"),
                                None => assert!(
                                    first.blocks.iter().all(|b| b.block.id != *found),
                                    "{case}"
                                ),
                            },
                        }
                    }
                }
            }
        }
        assert!(below_second > 0);
    }

    /// A line of a drawn text: its depth, its written id and its words.
    type Line = (usize, Option<&'static str>, &'static str);

    /// The lines at `from` and below it, with their ids, pasted at `to` with
    /// this depth, the first one with new words.
    #[derive(Debug, Clone, Copy)]
    struct Paste {
        from: usize,
        to: usize,
        depth: usize,
        words: Option<&'static str>,
    }

    /// No line is deeper than one below the line before it.
    fn fit(lines: &mut [Line]) {
        let mut most = 0;
        for line in lines {
            line.0 = line.0.min(most);
            most = line.0 + 1;
        }
    }

    fn paste(lines: &mut Vec<Line>, paste: Paste) {
        if lines.is_empty() {
            return;
        }
        let from = paste.from % lines.len();
        let top = lines[from].0;
        let below = lines[from + 1..].iter().take_while(|l| l.0 > top).count();
        let mut copy = lines[from..=from + below].to_vec();
        for line in &mut copy {
            line.0 = line.0 - top + paste.depth;
        }
        copy[0].2 = paste.words.unwrap_or(copy[0].2);
        let to = paste.to % (lines.len() + 1);
        lines.splice(to..to, copy);
        fit(lines);
    }

    /// `names_page`: the text says the id of its page. `last`: the last text,
    /// with each id one time. Returns the ids of the page and its lines.
    fn each_line_has_one_id(names_page: bool, last: Option<&[Line]>, now: &[Line]) -> Vec<LineId> {
        let page = EntityUri::block("page");
        let file = FileKey::parse("a.org").expect("a path");
        let head = if names_page {
            page.clone()
        } else {
            page_of_file(&file)
        };
        let ids_of = |lines: &[Line], known: &Known<'_>| {
            let parsed = parsed(&head, lines);
            with_ids(&file, &page, &parsed, known, true, None)
        };
        let last = last.map(|last| (last, ids_of(last, &Known::default())));
        let known = last.as_ref().map_or_else(Known::default, |(_, l)| Known {
            text: &l.blocks,
            text_without_id: &l.new_ids,
            ..Known::default()
        });
        let found = ids_of(now, &known);
        let case = format!("{names_page} {last:?}\n{now:?}\n{:?}", found.blocks);
        let id = |at: usize| &found.blocks[at].block.id;
        let ids = |found: &WithIds| Vec::from_iter(found.blocks.iter().map(|b| b.block.id.clone()));

        assert_eq!(*id(0), page, "{case}");
        assert_eq!(found.blocks.len(), now.len() + 1, "{case}");
        let all = BTreeSet::from_iter(ids(&found));
        assert_eq!(all.len(), now.len() + 1, "each id one time: {case}");

        let parent_of = |at: usize| {
            let above = |b: &usize| now[b - 1].0 < now[at - 1].0;
            (1..at).rev().find(above).unwrap_or(0)
        };
        for at in 1..=now.len() {
            let parent = parent_of(at);
            let after = (1..at).rev().find(|b| parent_of(*b) == parent);
            let place = Place {
                parent: id(parent).clone(),
                after: after.map(|a| id(a).clone()),
            };
            let line = &found.blocks[at];
            assert_eq!(line.place, place, "line {at}: {case}");
            assert_eq!(line.block.parent_id, place.parent, "line {at}: {case}");
            assert_eq!(line.block.content, now[at - 1].2, "line {at}: {case}");
        }

        let new: Vec<&LineId> = found.new_ids.iter().map(|n| &n.id).collect();
        for written in ["l", "m", "n", "page"] {
            let shows = Vec::from_iter((1..=now.len()).filter(|at| now[at - 1].1 == Some(written)));
            let holds: Vec<usize> = shows
                .iter()
                .copied()
                .filter(|at| *id(*at) == EntityUri::block(written))
                .collect();
            for at in shows.iter().filter(|at| !holds.contains(at)) {
                assert!(new.contains(&id(*at)), "line {at} is recorded: {case}");
            }
            if written == "page" || shows.is_empty() {
                assert!(holds.is_empty(), "{written}: {case}");
                continue;
            }
            assert_eq!(holds.len(), 1, "one line holds {written}: {case}");
            assert!(!new.contains(&id(holds[0])), "{written}: {case}");
            let line = last.as_ref().and_then(|(lines, l)| {
                let at = lines.iter().position(|line| line.1 == Some(written))?;
                Some((lines[at].2, &l.blocks[at + 1].place.parent))
            });
            let Some((words, parent)) = line else {
                let known = last.as_ref().is_some_and(|(_, l)| !l.new_ids.is_empty());
                assert!(known || holds[0] == shows[0], "{written}: {case}");
                continue;
            };
            let equal = Vec::from_iter(shows.iter().filter(|at| now[**at - 1].2 == words));
            let home = |at: &usize| *id(parent_of(*at)) == *parent;
            // Without an id in the text it is not known which line the parent
            // is.
            let last_ids = last.as_ref().map_or(&[][..], |(_, l)| &l.new_ids);
            let parent_has_id = !last_ids.iter().any(|n| n.id == *parent);
            if parent_has_id && equal.iter().any(|at| home(at)) {
                assert!(home(&holds[0]), "{written} stays below its line: {case}");
            }
            assert!(
                equal.is_empty() || equal.contains(&&holds[0]),
                "the equal line holds {written}: {case}"
            );
        }

        // The same text is read again: after a stop, and after a save.
        let recorded = Known {
            given: &found.new_ids,
            ..Known::default()
        };
        assert_eq!(ids(&ids_of(now, &recorded)), ids(&found), "a stop: {case}");
        let saved = Known {
            text: &found.blocks,
            text_without_id: &found.new_ids,
            ..Known::default()
        };
        assert_eq!(ids(&ids_of(now, &saved)), ids(&found), "a read: {case}");
        // Holon wrote the ids into the file, and an editor saves the old text.
        let written = Known {
            text: &found.blocks,
            ..Known::default()
        };
        assert_eq!(ids(&ids_of(now, &written)), ids(&found), "old text: {case}");
        ids(&found)
    }

    #[test]
    fn each_named_text_with_an_id_two_times_has_one_id_for_each_line() {
        const S: Line = (0, Some("l"), "S");
        const C: Line = (1, Some("m"), "c");
        const X: Line = (0, Some("n"), "see [[l]]");
        const NEW: Line = (0, Some("l"), "N");
        let deeper = |(depth, id, words): Line, by: usize| (depth + by, id, words);
        let last = [S, C, X];
        for now in [
            // The id of the page, alone and with lines below it.
            vec![(0, Some("page"), "P"), S, C, X],
            vec![S, C, (0, Some("page"), "P"), C, X],
            // A section beside, inside and two times inside the one it is from.
            vec![S, C, S, C, X],
            vec![S, deeper(S, 1), deeper(C, 1), C, X],
            vec![S, C, deeper(S, 1), deeper(C, 1), X],
            vec![
                S,
                deeper(S, 1),
                deeper(S, 2),
                deeper(C, 2),
                deeper(C, 1),
                C,
                X,
            ],
            // Above it, with new words and without.
            vec![NEW, C, S, C, X],
            vec![S, C, X, S, C],
            vec![NEW, S, C, X],
            vec![(0, Some("m"), "c"), S, C, X],
        ] {
            for names_page in [true, false] {
                each_line_has_one_id(names_page, None, &now);
                each_line_has_one_id(names_page, Some(&last), &now);
            }
        }
    }

    #[test]
    fn the_first_of_equal_lines_holds_the_id_when_the_known_parent_has_none() {
        const A: Line = (0, None, "A");
        for (id, last, now) in [
            (
                "l",
                [A, (1, Some("l"), "A"), (2, None, "A")],
                vec![
                    (0, Some("l"), "A"),
                    (1, None, "A"),
                    A,
                    (1, Some("l"), "A"),
                    (2, None, "A"),
                ],
            ),
            (
                "m",
                [A, (1, Some("m"), "B"), (2, Some("l"), "B")],
                vec![
                    (0, Some("m"), "B"),
                    (1, Some("l"), "B"),
                    A,
                    (1, Some("m"), "B"),
                    (0, Some("m"), "D"),
                    (1, Some("l"), "B"),
                    (2, Some("l"), "B"),
                    (2, Some("l"), "D"),
                ],
            ),
        ] {
            for names_page in [true, false] {
                let ids = each_line_has_one_id(names_page, Some(&last), &now);
                assert_eq!(ids[1], EntityUri::block(id), "{now:?}");
            }
        }
    }

    fn drawn_lines(ids: &'static [Option<&'static str>]) -> impl Strategy<Value = Vec<Line>> {
        let line = (
            0..4_usize,
            proptest::sample::select(ids),
            proptest::sample::select(&["A", "B", "C"][..]),
        );
        proptest::collection::vec(line, 0..6).prop_map(|mut lines| {
            fit(&mut lines);
            lines
        })
    }

    proptest! {
        /// Assures the id for each path and ending: a recipe has no other page
        /// than before, and a link to the path finds it.
        #[test]
        fn a_file_without_an_id_has_the_page_of_its_path(
            names in proptest::collection::vec("[A-Za-z0-9äß][A-Za-z0-9äß .-]{0,6}[a-zß]", 1..4),
            ending in proptest::sample::select(&["org", "cook", "md"][..]),
            taken in 0..4_usize,
        ) {
            let path = names.join("/");
            let file = FileKey::parse(&format!("{path}.{ending}")).unwrap();
            let mut is = page_of_file(&file);
            let mut want = PathId::for_path(&path).unwrap().into_entity_uri();
            for _ in 0..taken {
                is = page_after(&file, &is);
                want = PathId::for_path_beside(&path, &want).unwrap().into_entity_uri();
            }
            prop_assert_eq!(is, want);
        }

        #[test]
        fn each_line_of_a_text_has_one_id(
            names_page: bool,
            now in drawn_lines(&[Some("l"), Some("m"), Some("n"), Some("page"), None]),
        ) {
            each_line_has_one_id(names_page, None, &now);
        }

        #[test]
        fn each_line_of_a_text_with_pasted_lines_has_one_id(
            names_page: bool,
            mut last in drawn_lines(&[Some("l"), Some("m"), Some("n"), None]),
            pastes in proptest::collection::vec(
                (0..8_usize, 0..12_usize, 0..4_usize, proptest::option::of(Just("D"))),
                1..4,
            ),
        ) {
            let mut ids = BTreeSet::new();
            for line in &mut last {
                line.1 = line.1.filter(|id| ids.insert(*id));
            }
            let mut now = last.clone();
            for (from, to, depth, words) in pastes {
                paste(&mut now, Paste { from, to, depth, words });
            }
            each_line_has_one_id(names_page, Some(&last), &now);
        }
    }

    // All cases, not drawn ones: three sections with one or two lines, in each
    // order, their heads with and without ids; and each line of them moved to
    // each other place, or deleted.
    #[test]
    fn a_line_without_an_id_that_moves_is_the_same_line() {
        let page = EntityUri::block("page");
        let file = FileKey::parse("a.org").expect("a path");
        type Lines = Vec<(usize, Option<&'static str>, &'static str)>;
        let ids_of = |lines: &Lines, known: &Known<'_>| {
            with_ids(&file, &page, &parsed(&page, lines), known, true, None)
        };
        const ORDERS: [[usize; 3]; 6] = [
            [0, 1, 2],
            [0, 2, 1],
            [1, 0, 2],
            [1, 2, 0],
            [2, 0, 1],
            [2, 1, 0],
        ];
        for (two, heads) in (0..8usize).flat_map(|two| [(two, false), (two, true)]) {
            let section = |n: usize| -> Lines {
                let (id, head) = [("x", "X"), ("y", "Y"), ("z", "Z")][n];
                let mut lines = vec![(0, heads.then_some(id), head), (1, None, "A")];
                lines.extend((two >> n & 1 == 1).then_some((1, None, "B")));
                lines
            };
            let last: Lines = (0..3).flat_map(section).collect();
            let known = ids_of(&last, &Known::default());
            let known_as = Known {
                text: &known.blocks,
                text_without_id: &known.new_ids,
                ..Known::default()
            };
            let id = |at: usize| &known.blocks[at + 1].block.id;
            // The index in `last` of each line of each section.
            let starts: Vec<usize> = (0..3)
                .map(|n| (0..n).map(|n| section(n).len()).sum())
                .collect();
            for order in ORDERS {
                let now: Lines = order.into_iter().flat_map(section).collect();
                let own = order
                    .into_iter()
                    .flat_map(|n| (0..section(n).len()).map(move |i| (n, i)));
                let found = ids_of(&now, &known_as).blocks;
                for (b, (n, i)) in found[1..].iter().zip(own) {
                    assert_eq!(b.block.id, *id(starts[n] + i), "{now:?}, before {last:?}");
                }
            }
            for from in (0..last.len()).filter(|at| last[*at].0 == 1) {
                let mut rest = last.clone();
                let line = rest.remove(from);
                let kept: Vec<&LineId> = (0..last.len()).filter(|at| *at != from).map(id).collect();
                let found = ids_of(&rest, &known_as).blocks;
                let found: Vec<&LineId> = found[1..].iter().map(|b| &b.block.id).collect();
                assert_eq!(found, kept, "{rest:?}, before {last:?}");
                for to in 1..=rest.len() {
                    let mut now = rest.clone();
                    now.insert(to, line);
                    let found = ids_of(&now, &known_as).blocks;
                    let found: BTreeSet<&LineId> = found.iter().map(|b| &b.block.id).collect();
                    let all: BTreeSet<&LineId> = known.blocks.iter().map(|b| &b.block.id).collect();
                    assert_eq!(found, all, "{now:?}, before {last:?}");
                }
            }
        }
    }

    // Not drawn: these are all cases of so many copies here and there.
    #[test]
    fn a_pasted_copy_is_a_line_of_the_page_only_as_often_as_the_page_has_it() {
        let page = EntityUri::block("page");
        let file = FileKey::parse("a.org").expect("a path");
        for (copies, there) in (0..4usize).flat_map(|c| (0..3usize).map(move |t| (c, t))) {
            let mut store = vec![(0, Some("x"), "A")];
            store.extend(
                [(0, Some("n"), "N"), (0, Some("m"), "N")]
                    .into_iter()
                    .take(there),
            );
            let store = parsed(&page, &store).blocks;
            let last = parsed(&page, &[(0, Some("x"), "A")]).blocks;
            let mut lines = vec![(0, Some("x"), "A")];
            // The editor copied the id too.
            lines.extend(vec![(0, Some("x"), "N"); copies]);
            let text = parsed(&page, &lines);
            let known = Known {
                text: &last,
                store: &store,
                ..Known::default()
            };
            let found = with_ids(&file, &page, &text, &known, true, None).blocks;
            let ids: BTreeSet<&LineId> = found[1..].iter().map(|b| &b.block.id).collect();
            assert_eq!(
                ids.len(),
                copies + 1,
                "{copies} copies, {there} in the store"
            );
            let same = store[2..]
                .iter()
                .filter(|b| ids.contains(&b.block.id))
                .count();
            assert_eq!(
                same,
                copies.min(there),
                "{copies} copies, {there} in the store"
            );
        }
    }

    // All cases, not drawn ones: one or two lines pasted anywhere, told from
    // the line by their text or by a value; then a program saves the written id
    // on each line again, with one or no line changed.
    #[test]
    fn an_unchanged_line_holds_its_id_wherever_its_copies_stand() {
        let page = EntityUri::block("page");
        let file = FileKey::parse("a.org").expect("a path");
        let text_of = |names: &[&str], by_value: bool| {
            let lines: Vec<(usize, Option<&str>, &str)> = (names.iter())
                .map(|n| {
                    (
                        0,
                        Some(if *n == "B" { "y" } else { "x" }),
                        if by_value { "A" } else { *n },
                    )
                })
                .collect();
            let mut text = parsed(&page, &lines);
            for (b, name) in text.blocks[1..].iter_mut().zip(names) {
                b.block.set_property("p", Value::String(name.to_string()));
            }
            text
        };
        let ids = |found: &WithIds| -> Vec<LineId> {
            found.blocks[1..]
                .iter()
                .map(|b| b.block.id.clone())
                .collect()
        };
        for (by_value, first, second) in [false, true]
            .into_iter()
            .flat_map(|v| (0..3).flat_map(move |a| (0..5).map(move |b| (v, a, b))))
        {
            let last = with_ids(
                &file,
                &page,
                &text_of(&["A", "B"], by_value),
                &Known::default(),
                true,
                None,
            );
            let mut names = vec!["A", "B"];
            names.insert(first, "N");
            if second < 4 {
                names.insert(second, "M");
            }
            let text = text_of(&names, by_value);
            let known = Known {
                text: &last.blocks,
                ..Known::default()
            };
            let pasted = with_ids(&file, &page, &text, &known, true, None);
            let case = format!("{names:?}, by value {by_value}: {:?}", pasted.blocks);
            for (name, id) in names.iter().zip(ids(&pasted)) {
                let written = [("A", "x"), ("B", "y")].into_iter().find(|w| w.0 == *name);
                match written {
                    Some((_, w)) => assert_eq!(id, EntityUri::block(w), "{case}"),
                    None => assert!(last.blocks.iter().all(|b| b.block.id != id), "{case}"),
                }
            }
            let given = Known {
                given: &pasted.new_ids,
                ..Known::default()
            };
            assert_eq!(
                ids(&with_ids(&file, &page, &text, &given, true, None)),
                ids(&pasted),
                "{case}"
            );
            if by_value {
                continue;
            }
            let known = Known {
                text: &pasted.blocks,
                text_without_id: &pasted.new_ids,
                ..Known::default()
            };
            for changed in 0..=names.len() {
                let mut now = names.clone();
                if let Some(name) = now.get_mut(changed) {
                    *name = if *name == "B" { continue } else { "C" };
                }
                let found = with_ids(&file, &page, &text_of(&now, false), &known, true, None);
                assert_eq!(ids(&found), ids(&pasted), "{now:?}, before {case}");
            }
        }
    }

    // All cases, not drawn ones: the last text has the made id of each pasted
    // line, or not yet, and a program saves the written id on each line again.
    // Each line is there, changed or gone, and one more is pasted anywhere.
    #[test]
    fn a_pasted_line_keeps_its_id_when_its_written_id_comes_again() {
        let page = EntityUri::block("page");
        let file = FileKey::parse("a.org").expect("a path");
        for (m, n) in [("m", "n"), ("x", "n"), ("m", "x"), ("x", "x")] {
            let last = [(0, Some("x"), "A"), (0, Some(m), "B"), (0, Some(n), "C")];
            let last = with_ids(
                &file,
                &page,
                &parsed(&page, &last),
                &Known::default(),
                true,
                None,
            );
            let known = Known {
                text: &last.blocks,
                text_without_id: &last.new_ids,
                ..Known::default()
            };
            for (b, c, pasted) in
                (0..3).flat_map(|b| (0..3).flat_map(move |c| (0..4).map(move |p| (b, c, p))))
            {
                let line = |at: usize, how: usize| {
                    let text = [["B", "B2"], ["C", "C2"]][at].get(how)?;
                    Some((
                        (how == 0 || pasted == 0 && b < 2 && c < 2).then_some(at + 1),
                        *text,
                    ))
                };
                // The index in `last`, where it is clear, and the text.
                let mut now = vec![(Some(0), "A")];
                now.extend(line(0, b));
                now.extend(line(1, c));
                if pasted > now.len() {
                    continue;
                }
                if pasted > 0 {
                    now.insert(pasted, (None, "N"));
                }
                let lines: Vec<_> = now.iter().map(|(_, text)| (0, Some("x"), *text)).collect();
                let found =
                    with_ids(&file, &page, &parsed(&page, &lines), &known, true, None).blocks;
                let case = format!("{lines:?}, before {:?}: {found:?}", last.blocks);
                let ids: BTreeSet<&LineId> = found.iter().map(|b| &b.block.id).collect();
                assert_eq!(ids.len(), found.len(), "{case}");
                for (line, (is, text)) in found[1..].iter().zip(&now) {
                    let id = &line.block.id;
                    match is {
                        Some(at) => assert_eq!(*id, last.blocks[at + 1].block.id, "{case}"),
                        // The text does not say that this is no changed line.
                        None if *text == "N"
                            && [(1, 2, 0), (2, 0, 2)].contains(&(pasted, b, c)) =>
                        {
                            assert_eq!(*id, last.blocks[pasted + 1].block.id, "{case}");
                        }
                        None if *text == "N" && b == 0 && c == 0 => {
                            assert!(last.blocks.iter().all(|l| l.block.id != *id), "{case}");
                        }
                        // A pasted or changed line can also be a line that is
                        // gone.
                        None => {}
                    }
                }
            }
        }
    }

    // All cases, not drawn ones: which of two pasted lines changed, and where a
    // new line without an id stands beside them.
    #[test]
    fn a_changed_pasted_line_beside_a_new_line_is_an_edit_of_its_line() {
        let page = EntityUri::block("page");
        let file = FileKey::parse("a.org").expect("a path");
        let last = ["A", "B", "C"].map(|text| (0, Some("x"), text));
        let last = with_ids(
            &file,
            &page,
            &parsed(&page, &last),
            &Known::default(),
            true,
            None,
        );
        let known = Known {
            text: &last.blocks,
            text_without_id: &last.new_ids,
            ..Known::default()
        };
        for (b, c, at) in ["B", "B2"]
            .into_iter()
            .flat_map(|b| ["C", "C2"].map(|c| (b, c)))
            .flat_map(|(b, c)| [1, 2, 3].map(|at| (b, c, at)))
        {
            let mut lines = ["A", b, c].map(|text| (0, Some("x"), text)).to_vec();
            lines.insert(at, (0, None, "N"));
            let mut found =
                with_ids(&file, &page, &parsed(&page, &lines), &known, true, None).blocks;
            let case = format!("{lines:?}, before {:?}: {found:?}", last.blocks);
            let new = found.remove(at + 1).block.id;
            assert!(last.blocks.iter().all(|l| l.block.id != new), "{case}");
            let ids = |blocks: &[StoredBlock]| -> Vec<LineId> {
                blocks.iter().map(|l| l.block.id.clone()).collect()
            };
            assert_eq!(ids(&found), ids(&last.blocks), "{case}");
        }
    }

    // One fixed case: which line is which is drawn above, and only the values
    // differ here.
    #[test]
    fn equal_texts_with_different_maps_are_told_apart() {
        let page = EntityUri::block("page");
        let file = FileKey::parse("a.org").expect("a path");
        let text = |values: &[i64]| {
            let mut parsed = parsed(&page, &vec![(0, None, "A"); values.len()]);
            for (b, value) in parsed.blocks[1..].iter_mut().zip(values) {
                let map = (0..20)
                    .map(|k| (k.to_string(), Value::Integer(*value)))
                    .collect();
                b.block.properties.insert("p".into(), Value::Object(map));
            }
            parsed
        };
        let first = with_ids(&file, &page, &text(&[1, 2]), &Known::default(), true, None);
        let known = Known {
            text: &first.blocks,
            text_without_id: &first.new_ids,
            ..Known::default()
        };
        let next = with_ids(&file, &page, &text(&[3, 1, 2]), &known, true, None);
        let id = |b: &StoredBlock| b.block.id.clone();
        assert_eq!(
            next.blocks[2..].iter().map(id).collect::<Vec<_>>(),
            first.blocks[1..].iter().map(id).collect::<Vec<_>>()
        );
    }

    // Two fixed cases: the last text, the page of the store and the file.
    #[test]
    fn a_new_line_does_not_take_the_id_of_a_line_that_stands_at_another_place() {
        type Lines<'a> = &'a [(usize, Option<&'a str>, &'a str)];
        let page = EntityUri::block("page");
        let file = FileKey::parse("a.org").expect("a path");
        let cases: [(Lines<'_>, Lines<'_>, usize); 2] = [
            (&[(0, None, "A")], &[(0, None, "P"), (1, None, "A2")], 1),
            (
                &[(0, None, "X"), (1, None, "A"), (0, None, "Y")],
                &[
                    (0, None, "X"),
                    (1, None, "C"),
                    (0, None, "Y"),
                    (1, None, "A"),
                ],
                2,
            ),
        ];
        for (last, now, new) in cases {
            let last = with_ids(
                &file,
                &page,
                &parsed(&page, last),
                &Known::default(),
                true,
                None,
            );
            let known = Known {
                text: &last.blocks,
                text_without_id: &last.new_ids,
                store: &last.blocks,
                ..Known::default()
            };
            let now = with_ids(&file, &page, &parsed(&page, now), &known, true, None);
            let id = &now.blocks[new].block.id;
            assert!(
                last.blocks.iter().all(|b| b.block.id != *id),
                "{:?}",
                now.blocks
            );
        }
    }

    /// By words, with the text of each side known by construction. Where one
    /// side inserts beside a deletion of the other one, the order of the words
    /// is open: such a pair only has to keep each new word, the same ones from
    /// both sides.
    #[test]
    fn a_merged_text_does_not_change_when_the_file_comes_in_again() {
        use std::cell::Cell;

        use proptest::prelude::*;

        const N: usize = 3;
        /// New words before each word and at the end, and the words that stay.
        type Side = ([[bool; 3]; N + 1], [bool; N]);
        let side = || any::<Side>().prop_map(|(new, gone)| (new, gone.map(|g| !g)));
        let merged = |b: &str, f: &str, s: &str| {
            let of = |text: &str| Value::String(text.to_string());
            let [b, f, s] = [b, f, s].map(of);
            merged_text(
                &["content"],
                &[Some(&b)],
                &[Some(&f)],
                &[Some(&s)],
                &AnyLength,
            )
        };
        let text = |(new, keeps): &Side| {
            let mut words = Vec::new();
            for g in 0..=N {
                let of_gap = (0..3).filter(|i| new[g][*i]);
                words.extend(of_gap.map(|i| format!("{}{i}", ["n", "m", "p", "q"][g])));
                words.extend((g < N && keeps[g]).then(|| format!("b{g}")));
            }
            words.join(" ")
        };
        let (runs, again) = (Cell::new(0), Cell::new(0));
        let beside = Cell::new(0);
        let check = |mut file: Side, mut store: Side| -> Result<(), TestCaseError> {
            let (b, f, s) = (
                text(&([[false; 3]; N + 1], [true; N])),
                text(&file),
                text(&store),
            );
            if ![&f, &s].iter().any(|side| side.is_empty() || **side == b) {
                let sorted = |merged: Option<String>| {
                    let mut words = Vec::from_iter(merged?.split(' ').map(str::to_string));
                    words.sort();
                    Some(words)
                };
                let words = sorted(merged(&b, &f, &s));
                prop_assert_eq!(
                    &words,
                    &sorted(merged(&b, &s, &f)),
                    "{:?} {:?} {:?}",
                    b,
                    f,
                    s
                );
                if let Some(words) = words {
                    beside.set(beside.get() + 1);
                    for new in f
                        .split(' ')
                        .chain(s.split(' '))
                        .filter(|w| !w.starts_with('b'))
                    {
                        prop_assert!(words.iter().any(|w| w == new), "{new} of {b:?} {f:?} {s:?}");
                    }
                }
            }
            for g in 0..N {
                if !(file.1[g] && store.1[g]) {
                    for (new, _) in [&mut file, &mut store] {
                        (new[g], new[g + 1]) = ([false; 3], [false; 3]);
                    }
                }
            }
            let (b, f, s) = (
                text(&([[false; 3]; N + 1], [true; N])),
                text(&file),
                text(&store),
            );
            if b == f || b == s || f == s || f.is_empty() || s.is_empty() {
                return Ok(());
            }
            runs.set(runs.get() + 1);
            let first = merged(&b, &f, &s);
            prop_assert!(first.is_some(), "{b:?} {f:?} {s:?}");
            let first = first.expect("looked at");
            let mut wanted = BTreeSet::new();
            for (new, _) in [&file, &store] {
                wanted.extend(text(&(*new, [false; N])).split(' ').map(str::to_string));
            }
            wanted.extend(
                (0..N)
                    .filter(|g| file.1[*g] && store.1[*g])
                    .map(|g| format!("b{g}")),
            );
            wanted.remove("");
            let found: BTreeSet<_> = first.split_whitespace().map(str::to_string).collect();
            prop_assert_eq!(found, wanted, "{:?} {:?} {:?}: {:?}", b, f, s, first);
            // Beside a line without words nothing is merged: the store stands.
            if first != f && first != b && !first.is_empty() {
                again.set(again.get() + 1);
                let second = merged(&b, &f, &first);
                prop_assert_eq!(second.as_ref(), Some(&first), "{:?} {:?} {:?}", b, f, s);
            }
            Ok(())
        };
        proptest!(ProptestConfig::with_cases(2_000), |(file in side(), store in side())| {
            check(file, store)?;
        });
        assert!(
            runs.get() > 1_000 && again.get() > 500,
            "{runs:?} {again:?}"
        );
        assert!(beside.get() > 500, "{beside:?}");
        let base = "first\nmiddle\nlast";
        let file = "first\nmiddle\nlast of the file";
        for store in [
            "first of Holon\nmiddle\nlast of the file",
            "first\nmiddle\nlast of the file of Holon",
        ] {
            assert_eq!(merged(base, file, store).as_deref(), Some(store));
        }
    }

    /// The words of both sides, each on the line where its side put it. Beside
    /// the test before: lines, changed words, and the order.
    ///
    /// The place is not judged where both sides changed one spot (the order is
    /// open), where both typed an equal word (at one place it stands once), and
    /// where a side changed a word and also typed right beside it: such a run
    /// of new words does not say which one stands for the old word.
    #[test]
    fn new_words_of_both_sides_stand_on_their_own_lines() {
        use std::cell::Cell;

        const WORDS: [&str; 3] = ["one", "two", "three"];
        /// For each spot, which word is new there. The spots of a line: before
        /// and at each word in turn, at the end, and a new line below.
        type Side = Vec<Option<usize>>;
        let is_word = |lines: &[usize]| -> Vec<bool> {
            let of_line = |n: &usize| [[false, true].repeat(*n), vec![false; 2]].concat();
            lines.iter().flat_map(of_line).collect()
        };
        let text = |lines: &[usize], sides: &[(&Side, &str)]| {
            let (mut spot, mut word, mut out) = (0, 0, Vec::new());
            let mut typed = || {
                let of_side = |(side, name): &(&Side, &str)| {
                    side[spot].map(|w| format!("{name}{}", WORDS[w]))
                };
                let new: Vec<String> = sides.iter().filter_map(of_side).collect();
                spot += 1;
                new
            };
            for words in lines {
                let mut line = Vec::new();
                for _ in 0..*words {
                    line.extend(typed());
                    let changed = typed().iter().map(|w| format!("-{w}")).collect::<String>();
                    line.push(format!("b{word}{changed}"));
                    word += 1;
                }
                line.extend(typed());
                out.push(line.join(" "));
                out.extend(typed());
            }
            out.join("\n")
        };
        let typed_beside_a_change = |is_word: &[bool], side: &Side| {
            let (mut new, mut changed) = (0, false);
            std::iter::zip(is_word, side).any(|(is_word, typed)| {
                match (typed, is_word) {
                    (Some(_), _) => (new, changed) = (new + 1, changed || *is_word),
                    (None, true) => (new, changed) = (0, false),
                    (None, false) => {}
                }
                changed && new > 1
            })
        };
        let count = |text: &str, word: &str| text.split_whitespace().filter(|w| *w == word).count();
        let (placed, equal) = (Cell::new(0), Cell::new(0));
        // `want`: the text, where the place is judged.
        let check = |b: &str, f: &str, s: &str, want: Option<&str>| -> Result<(), TestCaseError> {
            let merged = |f: &str, s: &str| merged_words(b, f, s);
            for side in [f, s] {
                prop_assert_eq!(
                    merged(side, side),
                    Some(side.to_string()),
                    "equal, base {:?}",
                    b
                );
                prop_assert_eq!(
                    merged(side, b),
                    Some(side.to_string()),
                    "file alone, {:?}",
                    b
                );
                prop_assert_eq!(
                    merged(b, side),
                    Some(side.to_string()),
                    "Holon alone, {:?}",
                    b
                );
            }
            let Some(both) = merged(f, s) else {
                prop_assert!(want.is_none(), "not merged: {b:?} {f:?} {s:?}");
                return Ok(());
            };
            let case = format!("base {b:?} file {f:?} Holon {s:?}: {both:?}");
            for word in f.split_whitespace().chain(s.split_whitespace()) {
                let [of_f, of_s, of_b, now] = [f, s, b, &both].map(|t| count(t, word));
                prop_assert!(now <= of_f + of_s, "{word} doubled: {case}");
                if of_b == 0 {
                    let stands = now >= of_f.max(of_s);
                    prop_assert!(
                        stands || !can_be_used(b, f, s, &both),
                        "{word} lost: {case}"
                    );
                }
            }
            if let Some(want) = want {
                prop_assert_eq!(both.as_str(), want, "{}", case);
            }
            prop_assert_eq!(
                merged(f, &both),
                Some(both.clone()),
                "the file again: {}",
                case
            );
            prop_assert_eq!(
                merged(&both, s),
                Some(both.clone()),
                "Holon again: {}",
                case
            );
            Ok(())
        };

        let probe = "Probe\nbody line";
        let one_place = [
            (
                probe,
                "Probe outside\nbody line",
                "Probe\nbody-inapp line",
                "Probe outside\nbody-inapp line",
            ),
            (
                probe,
                "Probe one\nbody line",
                "Probe\nbody-one line",
                "Probe one\nbody-one line",
            ),
            (
                "Probe",
                "Probe outside",
                "Probe\nnote",
                "Probe outside\nnote",
            ),
            (
                "call Anna today",
                "call old Anna today",
                "call Annabel today",
                "call old Annabel today",
            ),
        ];
        let mut wrong = Vec::new();
        for (base, one, other, want) in one_place {
            for (file, holon) in [(one, other), (other, one)] {
                wrong.extend(
                    check(base, file, holon, Some(want))
                        .err()
                        .map(|e| e.to_string()),
                );
            }
        }
        assert!(wrong.is_empty(), "{} fixed cases: {wrong:#?}", wrong.len());

        let side = || proptest::collection::vec(proptest::option::weighted(0.15, 0..3_usize), 24);
        let drawn = (
            proptest::collection::vec(1..=3_usize, 1..=3),
            side(),
            side(),
            proptest::bool::weighted(0.3),
        );
        proptest!(ProptestConfig::with_cases(10_000), |((lines, file, holon, equal_words) in drawn)| {
            let is_word = is_word(&lines);
            let [of_f, of_s] = if equal_words { ["", ""] } else { ["f", "h"] };
            let b = text(&lines, &[]);
            let f = text(&lines, &[(&file, of_f)]);
            let s = text(&lines, &[(&holon, of_s)]);
            let one_spot = (0..is_word.len()).any(|i| file[i].is_some() && holon[i].is_some());
            let judged = !one_spot
                && !equal_words
                && ![&file, &holon].iter().any(|side| typed_beside_a_change(&is_word, side));
            let want = judged.then(|| text(&lines, &[(&holon, of_s), (&file, of_f)]));
            if judged && f != b && s != b {
                placed.set(placed.get() + 1);
            }
            equal.set(equal.get() + usize::from(equal_words && f != b && s != b));
            check(&b, &f, &s, want.as_deref())?;
        });
        println!("placed {placed:?}, equal words {equal:?}");
        assert!(
            placed.get() > 1_000 && equal.get() > 1_000,
            "{placed:?} {equal:?}"
        );
    }

    /// The test before is red when the new words of one side stand before those
    /// of the other.
    #[test]
    fn the_order_of_the_sides_puts_words_on_a_wrong_line() {
        let fault = "new-words-at-one-place-stand-in-the-order-of-the-sides";
        let test = "lines::tests::new_words_of_both_sides_stand_on_their_own_lines";
        let hits = std::env::temp_dir().join(format!("hits-{fault}-{}", std::process::id()));
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "--nocapture", test])
            .env("HOLON_PLANTED_FAULT", format!("holon-file-sync::{fault}"))
            .env("HOLON_PLANTED_FAULT_HITS", &hits)
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&child.stdout);
        let err = String::from_utf8_lossy(&child.stderr);
        println!("{err:.3000}");
        assert!(out.contains("running 1 test"), "{out}");
        assert!(hits.exists(), "the fault was not reached");
        std::fs::remove_file(&hits).unwrap();
        assert!(!child.status.success(), "the test is green with the fault");
        assert!(
            err.contains(" fixed cases: "),
            "red for another reason: {err}"
        );
    }

    /// The limit of the first of the tests before: the place of a word that
    /// stands two times or that a side moved is not unique, so a merge that
    /// runs again can change the text. All texts of at most three words, not
    /// drawn ones: they are few.
    #[test]
    fn a_merged_text_changes_again_only_with_a_word_that_is_there_twice_or_moved() {
        const WORDS: [&str; 3] = ["x", "y", "z"];
        let mut texts = Vec::from(WORDS.map(|w| vec![w]));
        for from in [0, 3] {
            for at in from..texts.len() {
                texts.extend(WORDS.map(|w| [&texts[at][..], &[w]].concat()));
            }
        }
        let merged = |b: &str, f: &str, s: &str| {
            let of = |text: &str| Value::String(text.to_string());
            let [b, f, s] = [b, f, s].map(of);
            merged_text(
                &["content"],
                &[Some(&b)],
                &[Some(&f)],
                &[Some(&s)],
                &AnyLength,
            )
        };
        let twice = |t: &[&str]| {
            WORDS
                .iter()
                .any(|w| t.iter().filter(|x| *x == w).count() > 1)
        };
        let moved = |b: &[&str], t: &[&str]| {
            let common = Vec::from_iter(WORDS.iter().filter(|w| b.contains(*w) && t.contains(*w)));
            let place = |t: &[&str], w: &str| t.iter().position(|x| *x == w);
            common.iter().any(|v| {
                (common.iter()).any(|w| (place(b, v) < place(b, w)) != (place(t, v) < place(t, w)))
            })
        };
        let (mut runs, mut limit) = (0, Vec::new());
        for base in &texts {
            for file in texts.iter().filter(|f| *f != base) {
                for store in texts.iter().filter(|s| *s != base && *s != file) {
                    let [b, f, s] = [base, file, store].map(|t| t.join(" "));
                    let Some(first) = merged(&b, &f, &s).filter(|m| !m.is_empty() && *m != f)
                    else {
                        continue;
                    };
                    runs += 1;
                    match merged(&b, &f, &first) {
                        Some(second) if first != b && second != first => {
                            let case = format!("{b:?} {f:?} {s:?}: {first:?}, then {second:?}");
                            let known = [base, file, store].iter().any(|t| twice(t))
                                || moved(base, file)
                                || moved(base, store);
                            assert!(known, "{case}");
                            limit.push(case);
                        }
                        _ => {}
                    }
                }
            }
        }
        limit.sort_by_key(String::len);
        assert!(!limit.is_empty(), "the limit is gone: take this test out");
        println!(
            "counted ends: {} of {runs} change again, first {:?}",
            limit.len(),
            &limit[..3]
        );
    }

    /// Joins both texts: the words decide.
    struct AnyLength;

    impl Merge for AnyLength {
        fn merge(&self, _: &str, file: &str, store: &str) -> MergeEnd {
            MergeEnd::Merged(format!("{store}{file}"))
        }
    }

    fn one_line(fields: &[(&str, Value)]) -> StoredBlock {
        let (id, page) = (EntityUri::block("l"), EntityUri::block("p"));
        let mut block = Block::new_text(id, page.clone(), "text");
        block
            .properties
            .extend(fields.iter().map(|(k, v)| (k.to_string(), v.clone())));
        StoredBlock {
            block,
            place: Place {
                parent: page,
                after: None,
            },
        }
    }

    fn decided(
        file: &StoredBlock,
        base: Option<&StoredBlock>,
        store: &StoredBlock,
        shown: &StoredBlock,
        merge: &dyn Merge,
    ) -> Meaning {
        decided_after_a_write(file, base, None, store, shown, merge)
    }

    fn decided_after_a_write(
        file: &StoredBlock,
        base: Option<&StoredBlock>,
        before: Option<&StoredBlock>,
        store: &StoredBlock,
        shown: &StoredBlock,
        merge: &dyn Merge,
    ) -> Meaning {
        decided_by(file, base, before, store, shown, merge, |_| ())
    }

    fn decided_by(
        file: &StoredBlock,
        base: Option<&StoredBlock>,
        before: Option<&StoredBlock>,
        store: &StoredBlock,
        shown: &StoredBlock,
        merge: &dyn Merge,
        change: fn(&mut Rules<'_>),
    ) -> Meaning {
        let mut out = Meaning::default();
        let mut rules = Rules {
            deletes: true,
            deleted_from: None,
            stays: &|_| false,
            keep_replaced: false,
            copied_from: None,
            before_write: None,
            brought: None,
            old_in_doubt: false,
            slot: false,
            page_saved_later: false,
            back: &BTreeSet::new(),
            chosen_later: &BTreeMap::new(),
            store_stands: false,
            brought_back: false,
            tried_before: false,
            by_text: &BTreeMap::new(),
            shown: &|_| Some(shown.clone()),
            shown_alone: &|_| Some(shown.clone()),
            in_slots: &|_| Vec::new(),
            comes_off: &|_| false,
            is_layout: &|key| ["_form", "_places"].contains(&key),
            without_page_id: &|_, value| Some(value.clone()),
            merge,
            now: WallTime(0),
        };
        change(&mut rules);
        values(file, base, before, store, &rules, &mut out);
        out
    }

    // All cases: the only input is which of the two values goes.
    #[test]
    fn only_a_text_besides_the_page_id_gets_a_kept_copy() {
        let text = |t: &str| Value::String(t.into());
        for (was, now, kept) in [
            ("id", None, false),
            ("id words", None, true),
            ("id words", Some("words"), false),
            ("id words", Some("id"), true),
        ] {
            let store = one_line(&[("_form", text(was))]);
            let file = one_line(&Vec::from_iter(now.map(|now| ("_form", text(now)))));
            let out = decided_by(
                &file,
                Some(&store),
                None,
                &store,
                &store,
                &NoMerge,
                |rules| {
                    rules.keep_replaced = true;
                    rules.without_page_id = &|_, value| {
                        let rest = value.as_string()?.replace("id", "");
                        (!rest.trim().is_empty()).then(|| Value::String(rest.trim().into()))
                    };
                },
            );
            assert_eq!(out.writes.len(), 1, "{was} -> {now:?}");
            assert_eq!(out.store_loses, kept, "{was} -> {now:?}");
        }
    }

    /// Each sets one member of a block.
    const EDITS: [fn(&mut Block); 19] = [
        |b| b.id = EntityUri::block("m"),
        |b| b.parent_id = EntityUri::block("q"),
        |b| b.created_at = 1,
        |b| b.updated_at = 1,
        |b| b.tags = holon_api::Tags::from_tag_iter(["x".to_string()]),
        |b| b.requires = vec![EntityUri::block("m")],
        |b| b.advice_suppressed = vec![EntityUri::block("m")],
        |b| b.contributes_to = vec![EntityUri::block("m")],
        |b| b.content = "words".to_string(),
        |b| b.content_type = holon_api::ContentType::Source,
        |b| b.source_language = Some("rust".parse().expect("a language")),
        |b| b.source_name = Some("name".to_string()),
        |b| drop(b.properties.insert("one".to_string(), Value::Integer(1))),
        // No field, so blocks with and without it have equal fields.
        |b| drop(b.properties.insert("none".to_string(), Value::Null)),
        |b| b.marks = Some(Vec::new()),
        |b| b.collapsed = true,
        |b| b.widget_only = true,
        |b| b.block_type = Some(holon_api::EntityName::parse_named("person").expect("a name")),
        |b| drop(b.properties.insert("one".to_string(), Value::Integer(2))),
    ];

    #[test]
    fn blocks_are_equal_exactly_when_their_fields_are() {
        let edited = |edits: &[usize]| {
            let mut block = one_line(&[]).block;
            (block.created_at, block.updated_at) = (0, 0);
            edits.iter().for_each(|n| EDITS[*n](&mut block));
            block
        };
        let check = |one: &[usize], other: &[usize]| {
            let (one, other) = (edited(one), edited(other));
            let are_equal = fields(&one) == fields(&other);
            assert_eq!(
                have_equal_fields(&one, &other),
                are_equal,
                "{one:?} {other:?}"
            );
        };
        for n in 0..EDITS.len() {
            check(&[], &[n]);
            check(&[n], &[n]);
        }
        let edits = || proptest::sample::subsequence(Vec::from_iter(0..EDITS.len()), 0..4);
        proptest!(|(one in edits(), other in edits())| check(&one, &other));
    }

    // All cases, not drawn ones: only which of the three sides have an equal
    // value counts.
    #[test]
    fn values_that_belong_together_come_from_one_side_and_are_expected_together() {
        const VALUES: [&str; 3] = ["1", "2", "3"];
        let text = |t: &str| Value::String(t.to_string());
        for (names, group) in [
            (["content", "marks"], &TEXT[..]),
            (["task_state", "task_state_category"], &TASK[..]),
        ] {
            let line = |[first, second]: [&str; 2]| {
                let mut line = one_line(&[(names[1], text(second))]);
                match names[0] {
                    "content" => line.block.content = first.to_string(),
                    name => line.block.set_property(name, text(first)),
                }
                line
            };
            let pairs = VALUES.map(|a| VALUES.map(|b| [a, b])).concat();
            for (base, file, store) in (pairs.iter())
                .flat_map(|b| pairs.iter().map(move |f| (b, f)))
                .flat_map(|(b, f)| pairs.iter().map(move |s| (*b, *f, *s)))
            {
                let in_store = line(store);
                let out = decided(
                    &line(file),
                    Some(&line(base)),
                    &in_store,
                    &in_store,
                    &NoMerge,
                );
                let case = format!("{names:?}: base {base:?}, file {file:?}, store {store:?}");
                let lands = file != base && file != store && store == base;
                let writes: Vec<BlockWrite> = (0..2)
                    .filter(|at| lands && file[*at] != store[*at])
                    .map(|at| BlockWrite::SetField {
                        block: EntityUri::block("l"),
                        field: field_of(names[at]),
                        value: Some(text(file[at])),
                    })
                    .collect();
                let old = fields(&in_store.block);
                let expects: Vec<Expect> = (group.iter().filter(|_| lands))
                    .map(|name| Expect::Field {
                        block: EntityUri::block("l"),
                        field: field_of(name),
                        value: old.get(*name).cloned(),
                    })
                    .collect();
                assert_eq!(out.writes, writes, "{case}");
                assert_eq!(out.expects, expects, "{case}");
                let file_loses = file != base && file != store && store != base;
                assert_eq!(
                    (out.file_loses, out.store_loses),
                    (file_loses, false),
                    "{case}"
                );
            }
        }
    }

    // All cases, not drawn ones: the tags of the last sync, of the file and of
    // Holon.
    #[test]
    fn both_sides_change_the_tags_of_a_page_and_no_tag_goes_without_a_word() {
        const TAGS: [&[&str]; 4] = [&[], &["x"], &["y"], &["x", "y"]];
        let line = |tags: &[&str]| {
            let mut line = one_line(&[]);
            line.block.tags = holon_api::Tags::from_tag_iter(tags.iter().map(|t| t.to_string()));
            line
        };
        for base in TAGS {
            for file in TAGS {
                for store in TAGS {
                    let in_store = line(store);
                    let (file_line, base_line) = (line(file), line(base));
                    let out = decided(&file_line, Some(&base_line), &in_store, &in_store, &NoMerge);
                    let case = format!("base {base:?}, file {file:?}, store {store:?}");
                    let lands = file != base && file != store && store == base;
                    assert_eq!(
                        out.writes.len(),
                        usize::from(lands),
                        "{case}: {:?}",
                        out.writes
                    );
                    let names_old = out.expects.iter().any(
                        |e| matches!(e, Expect::Field { field, .. } if *field == field_of("tags")),
                    );
                    assert_eq!(names_old, lands, "{case}: {:?}", out.expects);
                    let file_loses = file != base && file != store && store != base;
                    assert_eq!(out.file_loses, file_loses, "{case}");
                }
            }
        }
    }

    // All cases, not drawn ones: how much of a value the file shows.
    #[test]
    fn a_replaced_value_that_the_file_does_not_show_whole_is_kept() {
        let text = |t: &str| Value::String(t.to_string());
        for (raw, shown, kept) in [
            (text("bold, italic"), Some(text("bold")), true),
            (text("bold"), None, true),
            (text("bold"), Some(text("bold")), false),
            (Value::Integer(5), Some(text("5")), false),
            (Value::Integer(5), Some(text("6")), true),
            (
                Value::DateTime("2026-12-23T00:00:00Z".into()),
                Some(text("2026-12-23T00:00:00Z")),
                false,
            ),
            (
                Value::DateTime("2026-12-23T00:00:00Z".into()),
                Some(text("2026-12-23")),
                true,
            ),
            (Value::Json("[1]".into()), Some(text("[1]")), false),
            (
                Value::Array(vec![text("a"), text("b")]),
                Some(text("a, b")),
                false,
            ),
            (
                Value::Array(vec![text("a"), text("b")]),
                Some(text("a")),
                true,
            ),
        ] {
            let store = one_line(&[("p", raw.clone())]);
            let shown = one_line(&Vec::from_iter(shown.map(|v| ("p", v))));
            let file = one_line(&[("p", text("new"))]);
            let out = decided(&file, Some(&shown), &store, &shown, &NoMerge);
            assert_eq!(out.writes.len(), 1, "{raw:?}");
            assert_eq!(out.store_loses, kept, "{raw:?}, shown {shown:?}");
        }
    }

    // All cases, not drawn ones: which blanks stand at an end, and which of the
    // texts are equal beside them.
    #[test]
    fn blanks_at_the_ends_of_a_text_are_no_change_of_holon() {
        let line = |text: &str| {
            let mut line = one_line(&[]);
            line.block.content = text.to_string();
            line
        };
        let losses = |base: &str, store: &str, shown: &str| {
            let (file, base) = (line("w1 new"), line(base));
            let out = decided(&file, Some(&base), &line(store), &line(shown), &NoMerge);
            (out.writes, out.store_loses, out.file_loses)
        };
        for lead in ["", " ", "\t"] {
            for trail in ["", " ", "\t", "\n", " \n\t\n"] {
                let with = |text: &str| format!("{lead}{text}{trail}");
                let (writes, store_loses, file_loses) = losses("w1", &with("w1"), "w1");
                assert_eq!(writes.len(), 1, "{:?}", with("w1"));
                assert!(!store_loses && !file_loses, "{:?}", with("w1"));
                let hidden = losses("w1", &with("w1 hidden"), "w1");
                assert!(hidden.1, "{:?}", with("w1 hidden"));
                let changed = losses("w1", &with("w2"), "w2");
                assert!(changed.1 || changed.2, "{:?}", with("w2"));
                assert_eq!(changed, losses("w1", "w2", "w2"), "{:?}", with("w2"));
            }
        }
    }

    // All cases, not drawn ones: only which of the four values are equal
    // counts, and if the property is a layout.
    #[test]
    fn an_old_form_in_the_store_is_no_value_that_the_file_hides() {
        let line = |key: &str, value: &str| one_line(&[(key, Value::String(value.to_string()))]);
        let values = ["1", "2", "3", "4"];
        for (key, base, file) in ["_form", "p"]
            .into_iter()
            .flat_map(|k| values.map(|b| (k, b)))
            .flat_map(|(k, b)| values.map(|f| (k, b, f)))
        {
            for (store, shown) in values.iter().flat_map(|s| values.map(|w| (*s, w))) {
                let out = decided(
                    &line(key, file),
                    Some(&line(key, base)),
                    &line(key, store),
                    &line(key, shown),
                    &NoMerge,
                );
                let same_edit = store != base && file == shown;
                let edited = file != base && file != store && !same_edit;
                let same_in_holon = store == base || shown == base;
                let writes = (edited && same_in_holon).then(|| BlockWrite::SetField {
                    block: EntityUri::block("l"),
                    field: field_of(key),
                    value: Some(Value::String(file.to_string())),
                });
                let case = format!("{key}: base {base}, file {file}, store {store}, shown {shown}");
                assert_eq!(out.writes, Vec::from_iter(writes), "{case}");
                let hides = key == "p" && store != base && shown == base;
                assert_eq!(
                    (out.file_loses, out.store_loses),
                    (edited && !same_in_holon, edited && hides),
                    "{case}"
                );
            }
        }
        // A form can hold words that the user typed.
        assert!(has_other_value(
            &[line("_form", "1")],
            &[&[line("_form", "2")]]
        ));
    }

    // All cases, not drawn ones: only which words and keys each side has, and
    // where the line comes from, counts.
    #[test]
    fn a_value_goes_only_when_no_write_and_no_line_of_the_store_has_it() {
        let texts = ["w1", "w1 w2", "w2 w1", "w3", ""];
        let with = |text: &str, p: &str| {
            let mut line = one_line(&[("p", Value::String(p.into()))]);
            line.block.content = text.into();
            line
        };
        let line = |text: &str| with(text, "1");
        let set = |text: &str| BlockWrite::SetField {
            block: EntityUri::block("l"),
            field: field_of("content"),
            value: Some(Value::String(text.into())),
        };
        let has_all = |shown: &str, now: &str| shown.split(' ').all(|w| now.contains(w));
        for (file, store) in texts.iter().flat_map(|f| texts.map(|s| (*f, s))) {
            let lines = [line(file)];
            let stored = |_: &LineId| Some(line(store));
            assert_eq!(goes_after(&lines, stored, &[]), !has_all(file, store));
            for merged in texts {
                let goes = goes_after(&lines, stored, &[set(merged)]);
                assert_eq!(goes, !has_all(file, merged), "{file}, {store}, {merged}");
            }
            let made = BlockWrite::Create {
                block: Box::new(line(file)),
                moved_from: None,
            };
            for base in texts {
                let more = Vec::from_iter(file.split(' ').filter(|w| !base.contains(w))).join(" ");
                let goes = more_goes_after(&lines, &[line(base)], stored, &[]);
                assert_eq!(
                    goes,
                    !more.is_empty() && !has_all(&more, store),
                    "{base}, {file}, {store}"
                );
            }
            assert!(!more_goes_after(&lines, &lines, |_| None, &[]));
            assert!(goes_after(&lines, |_| None, &[]));
            assert!(!goes_after(&lines, |_| None, &[made]));
            let other = |_: &LineId| Some(with(file, "2"));
            assert!(goes_after(&lines, other, &[set(file)]));
        }
        let drawer = |keys: &[(&'static str, &'static str)]| with_drawer(&Some(keys.to_vec()));
        for (now, goes) in [
            (vec![("b", "2"), ("a", "1")], false),
            (vec![("a", "1"), ("b", "2"), ("c", "3")], false),
            (vec![("a", "1")], true),
            (vec![("a", "1"), ("b", "3")], true),
        ] {
            let file = [drawer(&[("a", "1"), ("b", "2")])];
            assert_eq!(
                goes_after(&file, |_| Some(drawer(&now)), &[]),
                goes,
                "{now:?}"
            );
        }
    }

    // All cases, not drawn ones: only which of the four texts have an equal
    // value, or none, counts.
    #[test]
    fn the_layout_of_a_line_comes_from_one_text() {
        const LAYOUT: [&str; 2] = ["_form", "_places"];
        let text = |t: &str| Value::String(t.to_string());
        let line = |layout: &[Option<&str>; 2], p: &str| {
            let layout = LAYOUT.iter().zip(layout);
            let mut values = Vec::from_iter(layout.filter_map(|(k, v)| Some((*k, text((*v)?)))));
            values.push(("p", text(p)));
            one_line(&values)
        };
        let values = [None, Some("1"), Some("2"), Some("3")];
        let layouts = values.map(|form| values.map(|places| [form, places]));
        let layouts = layouts.concat();
        for (base, file) in std::iter::once(None)
            .chain(layouts.iter().map(Some))
            .flat_map(|b| layouts.iter().map(move |f| (b, f)))
        {
            for (store, shown) in layouts
                .iter()
                .flat_map(|s| layouts.iter().map(move |w| (s, w)))
            {
                let base_line = base.map(|b| line(b, "1"));
                let out = decided(
                    &line(file, "2"),
                    base_line.as_ref(),
                    &line(store, "1"),
                    &line(shown, "1"),
                    &NoMerge,
                );
                let case =
                    format!("base {base:?}, file {file:?}, store {store:?}, shown {shown:?}");
                let mut now = fields(&line(store, "1").block);
                for write in &out.writes {
                    let BlockWrite::SetField { field, value, .. } = write else {
                        panic!("{case}: {write:?}")
                    };
                    let key = (LAYOUT.into_iter().chain(["p"]))
                        .find(|k| field_of(k) == *field)
                        .expect("a value of the line");
                    match value {
                        Some(value) => now.insert(key.to_string(), value.clone()),
                        None => now.remove(key),
                    };
                }
                assert_eq!(now.get("p"), Some(&text("2")), "{case}");
                let layout = LAYOUT.map(|k| now.get(k).cloned());
                let [file_layout, store_layout] = [file, store].map(|l| l.map(|v| v.map(text)));
                assert!(
                    layout == file_layout || layout == store_layout,
                    "{case}: {layout:?}"
                );
                // Holon did not change what the file shows.
                if base.is_some_and(|b| b == shown || b == store) {
                    let edited = base != Some(file);
                    let wish = if edited { file_layout } else { store_layout };
                    assert_eq!(layout, wish, "{case}");
                    assert_eq!((out.file_loses, out.store_loses), (false, false), "{case}");
                }
            }
        }
    }

    // All cases, not drawn ones: only which of the texts and marks are equal
    // counts.
    #[test]
    fn a_text_that_the_file_and_the_store_show_alike_is_left_as_it_is() {
        let lines = ["1", "2", "3"].map(|content| {
            [None, Some("1"), Some("2")].map(|marks| {
                let marks = marks.map(|m| ("marks", Value::String(m.to_string())));
                let mut line = one_line(&Vec::from_iter(marks));
                line.block.content = content.to_string();
                line
            })
        });
        let lines = lines.concat();
        for base in std::iter::once(None).chain(lines.iter().map(Some)) {
            for (store, shown) in lines.iter().flat_map(|s| lines.iter().map(move |w| (s, w))) {
                if base.is_some_and(|b| b.block == store.block) {
                    continue;
                }
                let out = decided(shown, base, store, shown, &NoMerge);
                let case = format!("base {base:?}, store {store:?}, shown {shown:?}");
                assert_eq!((out.writes, out.expects), (vec![], vec![]), "{case}");
                assert_eq!((out.file_loses, out.store_loses), (false, false), "{case}");
            }
        }
    }

    // All cases, not drawn ones: each list and flag, with the same form in all.
    #[test]
    fn without_a_base_an_empty_list_or_a_false_flag_takes_nothing_from_the_store() {
        let mut taken = 0;
        let full = {
            let mut line = one_line(&[]);
            line.block.tags = ["a"].into_iter().map(str::to_string).collect();
            line.block.requires = vec![EntityUri::block("r")];
            line.block.advice_suppressed = vec![EntityUri::block("r")];
            line.block.contributes_to = vec![EntityUri::block("r")];
            (line.block.collapsed, line.block.widget_only) = (true, true);
            line
        };
        let empty = one_line(&[]);
        for (file, store) in [(&empty, &full), (&full, &empty)] {
            let out = decided(file, None, store, store, &NoMerge);
            assert_eq!(
                out.writes.is_empty(),
                std::ptr::eq(file, &empty),
                "{:?}",
                out.writes
            );
            taken += out.writes.len();
        }
        assert_eq!(
            taken, 6,
            "the lists and flags of the file go into the store"
        );
    }

    /// The keys of a drawer with their values, in their order.
    type Drawer = Option<Vec<(&'static str, &'static str)>>;

    const KEYS: [&str; 4] = ["a", "b", "ID", "c \"d\""];

    fn with_drawer(drawer: &Drawer) -> StoredBlock {
        let text = drawer.as_ref().map(|entries| {
            let entries = Vec::from_iter(entries.iter().map(|(k, v)| format!("{k:?}:{v:?}")));
            Value::String(format!("{{{}}}", entries.join(",")))
        });
        one_line(&Vec::from_iter(
            text.map(|text| (org_props::FILE_PROPERTIES, text)),
        ))
    }

    /// As Holon's org format reads it.
    fn drawer_in(line: &StoredBlock) -> Option<Vec<(String, String)>> {
        let drawer = line.block.file_drawer().expect("a drawer that can be read");
        let entry = |(k, v): (String, _)| (k, Value::from_json_value(v).to_display_string());
        drawer.map(|entries| entries.into_iter().map(entry).collect())
    }

    /// The line of the store after the writes, of which each has its
    /// expectation.
    fn after(out: &Meaning, store: &StoredBlock, case: &str) -> StoredBlock {
        let drawer = org_props::FILE_PROPERTIES;
        let mut now = store.clone();
        assert!(out.writes.len() <= 1, "{case}: {:?}", out.writes);
        let expects = Vec::from_iter(out.writes.iter().map(|_| Expect::Field {
            block: store.block.id.clone(),
            field: BlockWriteField::parse(drawer).expect("a name"),
            value: store.block.properties.get(drawer).cloned(),
        }));
        assert_eq!(out.expects, expects, "{case}");
        for write in &out.writes {
            let BlockWrite::SetField {
                block,
                field,
                value,
            } = write
            else {
                panic!("{case}: {write:?}")
            };
            assert_eq!((block, field.as_str()), (&store.block.id, drawer), "{case}");
            now.block.properties.remove(drawer);
            let value = value.clone().map(|value| (drawer.to_string(), value));
            now.block.properties.extend(value);
            assert_ne!(now.block, store.block, "{case}: a write without a change");
        }
        now
    }

    /// Each change of a key, and of the order, that one side alone made stands.
    fn a_drawer_is_merged_by_its_keys(
        [file, store]: [&Drawer; 2],
        base: Option<&Drawer>,
        old: Option<&Drawer>,
    ) {
        let case = format!("base {base:?}, old {old:?}, file {file:?}, store {store:?}");
        let (f, s) = (with_drawer(file), with_drawer(store));
        let [b, o] = [base, old].map(|known| known.map(with_drawer));
        let out = decided_after_a_write(&f, b.as_ref(), o.as_ref(), &s, &s, &NoMerge);
        let now = drawer_in(&after(&out, &s, &case));
        let known = Vec::from_iter([base, old].into_iter().flatten());

        let of = |drawer: &Drawer, key: &str| {
            let mut entries = drawer.iter().flatten();
            entries.find(|(k, _)| *k == key).map(|(_, v)| *v)
        };
        let (mut both, mut replaced) = (false, false);
        for key in KEYS {
            let (f, s) = (of(file, key), of(store, key));
            let unchanged = match base {
                None => f.is_none(),
                Some(_) => known.iter().any(|known| of(known, key) == f),
            };
            let by_holon = base.is_some_and(|base| of(base, key) != s);
            let stands = if unchanged || by_holon { s } else { f };
            both |= !unchanged && by_holon && f != s;
            // An empty value has no word that needs a copy.
            replaced |= base.is_none() && f.is_some() && f != s && s.is_some_and(|s| !s.is_empty());
            let mut entries = now.iter().flatten();
            let is = entries.find(|(k, _)| k == key).map(|(_, v)| v.as_str());
            assert_eq!(is, stands, "{case}: {key} in {now:?}");
        }
        assert_eq!(
            (out.file_loses, out.store_loses),
            (both, replaced),
            "{case}"
        );

        let keys = |drawer: &Drawer| {
            (drawer.as_ref()).map(|entries| Vec::from_iter(entries.iter().map(|(k, _)| *k)))
        };
        let file_ordered = match base {
            None => file.is_some(),
            Some(_) => known.iter().all(|known| keys(known) != keys(file)),
        };
        let (first, second) = if file_ordered {
            (file, store)
        } else {
            (store, file)
        };
        let [first, second] = [first, second].map(|side| keys(side).unwrap_or_default());
        let place = |key: &str| match first.iter().position(|k| *k == key) {
            Some(at) => (0, at),
            None => (1, second.iter().position(|k| *k == key).expect("a key")),
        };
        let places = now.iter().flatten().map(|(k, _)| place(k));
        assert!(places.is_sorted(), "{case}: the order of {now:?}");
        if now == Some(Vec::new()) {
            let side = if file_ordered { file } else { store };
            assert_eq!(*side, Some(Vec::new()), "{case}: an empty drawer");
        }

        // The next look at the same file finds nothing to do.
        let after = after(&out, &s, &case);
        let again = decided_after_a_write(&f, Some(&f), None, &after, &after, &NoMerge);
        assert_eq!((again.writes, again.file_loses), (vec![], false), "{case}");
    }

    #[derive(Debug, Clone)]
    enum KeyEdit {
        Set(usize, &'static str),
        Delete(usize),
        Move(usize, usize),
        NoDrawer,
        Empty,
    }

    fn edited(drawer: &Drawer, edits: &[KeyEdit]) -> Drawer {
        let mut now = drawer.clone();
        for edit in edits {
            let entries = now.get_or_insert_default();
            let at = |key: usize| move |(k, _): &(&str, &str)| *k == KEYS[key];
            match *edit {
                KeyEdit::Set(key, value) => match entries.iter().position(at(key)) {
                    Some(n) => entries[n].1 = value,
                    None => entries.push((KEYS[key], value)),
                },
                KeyEdit::Delete(key) => {
                    entries.retain(|entry| !at(key)(entry));
                    if entries.is_empty() {
                        now = None;
                    }
                }
                KeyEdit::Move(from, to) if !entries.is_empty() => {
                    let entry = entries.remove(from % entries.len());
                    entries.insert(to % (entries.len() + 1), entry);
                }
                KeyEdit::Move(..) => {}
                KeyEdit::NoDrawer => now = None,
                KeyEdit::Empty => entries.clear(),
            }
        }
        now
    }

    fn key_edits() -> impl Strategy<Value = Vec<KeyEdit>> {
        let key = 0..KEYS.len();
        let one = prop_oneof![
            6 => (key.clone(), proptest::sample::select(vec!["", "1", "2", "\"3\", 4"]))
                .prop_map(|(key, value)| KeyEdit::Set(key, value)),
            3 => key.clone().prop_map(KeyEdit::Delete),
            2 => (key.clone(), key).prop_map(|(from, to)| KeyEdit::Move(from, to)),
            1 => Just(KeyEdit::NoDrawer),
            1 => Just(KeyEdit::Empty),
        ];
        proptest::collection::vec(one, 0..=4)
    }

    #[test]
    fn each_side_keeps_its_changes_of_the_drawer() {
        let ab: Drawer = Some(vec![("a", "1"), ("b", "1")]);
        let ba: Drawer = Some(vec![("b", "1"), ("a", "1")]);
        let a2: Drawer = Some(vec![("a", "2"), ("b", "1")]);
        let b2: Drawer = Some(vec![("a", "1"), ("b", "2")]);
        let a3: Drawer = Some(vec![("a", "3"), ("b", "1")]);
        let a: Drawer = Some(vec![("a", "1")]);
        let id_a: Drawer = Some(vec![("ID", "l"), ("a", "1")]);
        let a_empty: Drawer = Some(vec![("a", "")]);
        let (none, empty): (Drawer, Drawer) = (None, Some(vec![]));
        for (base, file, store) in [
            (&ab, &a2, &b2),
            (&ab, &a2, &a3),
            (&ab, &a, &a2),
            (&ab, &a, &b2),
            (&ab, &ba, &a2),
            (&ab, &a2, &ba),
            (&a, &id_a, &ab),
            (&ab, &a, &none),
            (&none, &empty, &none),
            (&empty, &none, &empty),
            (&none, &a, &a_empty),
            (&none, &a_empty, &a),
        ] {
            a_drawer_is_merged_by_its_keys([file, store], Some(base), None);
            a_drawer_is_merged_by_its_keys([file, store], None, None);
        }
        // The page still shows the text from before the write.
        a_drawer_is_merged_by_its_keys([&a2, &b2], Some(&b2), Some(&ab));
        let count = std::cell::Cell::new([0; 2]);
        proptest!(ProptestConfig::with_cases(4096), |(
            [first, by_write, by_file, by_holon] in
                [key_edits(), key_edits(), key_edits(), key_edits()],
            texts in prop_oneof![1 => Just(0_usize), 2 => Just(1), 2 => Just(2)],
            from_old: bool,
        )| {
            let old = edited(&None, &first);
            let base = if texts == 2 { edited(&old, &by_write) } else { old.clone() };
            let read = if from_old { &old } else { &base };
            let (file, store) = (edited(read, &by_file), edited(&base, &by_holon));
            a_drawer_is_merged_by_its_keys(
                [&file, &store],
                (texts > 0).then_some(&base),
                (texts == 2).then_some(&old),
            );
            let [mut merged, all] = count.get();
            merged += u32::from(texts > 0 && file != base && store != base && file != store);
            count.set([merged, all + 1]);
        });
        let [merged, all] = count.get();
        assert!(
            all < ENOUGH_FOR_A_SHARE || merged * 4 >= all,
            "both sides changed only {merged} of {all}"
        );
    }

    // Fixed cases: only the kinds of text that are no drawer count.
    #[test]
    fn a_drawer_that_nobody_can_read_goes_to_a_kept_copy() {
        for text in ["garbage", "[1]", "5"] {
            let store = one_line(&[(org_props::FILE_PROPERTIES, Value::String(text.into()))]);
            let none = with_drawer(&None);
            let file: Drawer = Some(vec![("a", "1")]);
            let out = decided(&with_drawer(&file), Some(&none), &store, &none, &NoMerge);
            let now = drawer_in(&after(&out, &store, text));
            assert_eq!(now, Some(vec![("a".to_string(), "1".to_string())]));
            assert_eq!((out.file_loses, out.store_loses), (false, true), "{text}");
            let out = decided(&none, Some(&none), &store, &none, &NoMerge);
            assert_eq!((out.writes, out.store_loses), (vec![], false), "{text}");
        }
    }

    #[test]
    fn a_drawer_has_another_value_only_with_a_key_that_no_text_has_like_this() {
        let has_other = |text: &Drawer, kept: [&Drawer; 2]| {
            let kept = kept.map(|drawer| [with_drawer(drawer)]);
            has_other_value(&[with_drawer(text)], &[&kept[0], &kept[1]])
        };
        proptest!(|(
            [first, by_one, by_other] in [key_edits(), key_edits(), key_edits()],
            from in proptest::collection::vec(0..3_usize, KEYS.len()),
            new in 0..KEYS.len(),
        )| {
            let last = edited(&None, &first);
            let kept = [edited(&last, &by_one), edited(&last, &by_other)];
            let entry = |(key, from): (&&'static str, &usize)| {
                let mut entries = kept.get(*from)?.iter().flatten();
                entries.find(|(k, _)| k == key).copied()
            };
            let mix: Drawer = Some(KEYS.iter().zip(&from).filter_map(entry).collect());
            let kept = [&kept[0], &kept[1]];
            prop_assert!(!has_other(&mix, kept), "{mix:?} of {kept:?}");
            let more = edited(&mix, &[KeyEdit::Set(new, "new")]);
            prop_assert!(has_other(&more, kept), "{more:?} beside {kept:?}");
        });
    }

    struct Gives<'a>(&'a str);
    impl Merge for Gives<'_> {
        fn merge(&self, _: &str, _: &str, _: &str) -> MergeEnd {
            MergeEnd::Merged(self.0.to_string())
        }
    }

    // Fixed cases: only the counts of one word in the three texts matter.
    // Promise: a save over an open write loses neither its word nor the written
    // one.
    #[test]
    fn an_edit_of_the_text_before_a_write_is_told_by_a_word_that_the_write_adds() {
        let line = |text: &str| {
            let mut line = one_line(&[]);
            line.block.content = text.to_string();
            line
        };
        for (before, written, file, is_edit_of_before) in [
            ("a", "a b", "a x", true),
            ("a", "a a", "a x", true),
            ("a a", "a a a", "a a x", true),
            ("a", "a b", "a b x", false),
            ("a", "a a", "a a x", false),
            ("a a", "a", "a x", false),
        ] {
            let (new, old, now) = (line(written), line(before), line(file));
            let merged = format!("{written} x");
            let out =
                decided_after_a_write(&now, Some(&new), Some(&old), &new, &new, &Gives(&merged));
            let [
                BlockWrite::SetField {
                    value: Some(Value::String(text)),
                    ..
                },
            ] = &out.writes[..]
            else {
                panic!("{before}, {written}, {file}: {:?}", out.writes)
            };
            let expected = if is_edit_of_before { &merged } else { file };
            assert_eq!(text, expected, "{before}, {written}, {file}");
        }
    }

    const REWRITTEN: &str = "Book flights to Lisbon for March";

    // Fixed cases: only the counts of one word in the four texts matter.
    // Promise: a merge by characters never loses, joins or makes up a word.
    #[test]
    fn a_merged_text_stands_only_with_each_word_that_a_side_added() {
        for (base, file, store, merged, stands) in [
            ("w1", "w5", "w6", "w65", false),
            ("w1 w2", "w5 w2", "w1 w6", "w5 w6", true),
            // One side deletes the word that the other one changes.
            ("w1 w2", "w2", "w5 w2", "5 w2", false),
            ("w1 w2", "w5 w2", "w2", "5 w2", false),
            // Both sides make the same change of a word.
            ("w1 w2", "w5 w2 w7", "w5 w2", "w5 w2 w7", true),
            ("w1 w2 w3", "w5 w7 w3", "w5 w2 w8", "w5 w7 w8", true),
            ("car", "cat", "cat b", "catt b", false),
            ("car", "cap", "car,", "cap,", false),
            ("car", "car,", "cap", "cap,", false),
            // A line without blanks.
            (
                "漢字仮名",
                "漢字仮名大",
                "小漢字仮名",
                "小漢字仮名大",
                false,
            ),
            ("a", "a a", "a b", "a b", false),
            ("a", "a b", "a a", "a b", false),
            ("a", "a a", "a b", "a a b", true),
            // The store deleted the first one.
            ("a", "a a", "b", "a b", true),
            // A side that swaps two words adds none by count.
            ("Anna 5 Bob 7", "Anna 7 Bob 5", "Anna 5", "Anna 75", false),
            ("pay 5 or 8", "pay 5 or 9", "9 pay 5", "9 pay 59", false),
            // One side deletes the text that the other one writes new.
            ("Call Anna", "", REWRITTEN, "Bk flighsoLsbo fr Marh", false),
            ("Call Anna", REWRITTEN, "", "Bk flighsoLsbo fr Marh", false),
            ("Book a hotel", "", "Book two flights", "two flights", false),
            ("Book a hotel", "Book two flights", "", "two flights", false),
            ("w1 w2", "", "w2 w1", "w2 ", false),
            ("w1 w2", "w2 w1", "", "w2 ", false),
            ("w1", "x", "", "x", true),
            // Both sides kept the word.
            ("bedd dd", "dd", "dd p", "p", false),
            ("bedd dd", "dd", "xyz dd", "xyz", false),
            ("bedd dd", "xyz dd", "dd", "xyz", false),
            ("bbdda bb", "bb", "p bb", "p", false),
            ("bbdda bb", "p bb", "bb", "p", false),
            // Parts of a word, a time and a date.
            ("ลา", "ตลาด", "ไปลา", "ตไปลลาาด", false),
            ("10:30", "11:30", "10:45", "11:45", false),
            (
                "2026-12-24",
                "2026-12-25",
                "2027-12-24",
                "2027-12-25",
                false,
            ),
        ] {
            let case = format!("{base:?} {file:?} {store:?} {merged:?}");
            assert_eq!(can_be_used(base, file, store, merged), stands, "{case}");
        }
    }

    // All texts of at most three words, not drawn ones: they are few.
    #[test]
    fn a_text_beside_a_deleted_one_is_whole_or_kept() {
        let mut texts = vec![String::new()];
        for from in [0, 1, 4] {
            for at in from..texts.len() {
                for word in ["w1", "w12", "x"] {
                    texts.push(format!("{} {word}", texts[at]).trim().to_string());
                }
            }
        }
        let line = |text: &str| {
            let mut line = one_line(&[]);
            line.block.content = text.to_string();
            line
        };
        let (mut whole, mut kept) = (0, 0);
        for base in &texts[1..] {
            for new in texts[1..].iter().filter(|new| *new != base) {
                for (file, store) in [(new.as_str(), ""), ("", new.as_str())] {
                    let case = format!("{base:?} {file:?} {store:?}");
                    let now = line(store);
                    let merge = super::char_merge::CharMerge;
                    let out = decided(&line(file), Some(&line(base)), &now, &now, &merge);
                    let text = match &out.writes[..] {
                        [] => store,
                        [
                            BlockWrite::SetField {
                                value: Some(Value::String(text)),
                                ..
                            },
                        ] => text,
                        other => panic!("{case}: {other:?}"),
                    };
                    // The words of the base from the first to the last one that
                    // the side changed.
                    let changed = |side: &str| {
                        let [b, s] = [base, side].map(|t| Vec::from_iter(t.split_whitespace()));
                        let most = b.len().min(s.len());
                        let from = (0..most).take_while(|i| b[*i] == s[*i]).count();
                        let same_at_end = |i: &usize| b[b.len() - 1 - i] == s[s.len() - 1 - i];
                        from..b.len() - (0..most - from).take_while(same_at_end).count()
                    };
                    let (f, s) = (changed(file), changed(store));
                    let same_word = f.start.max(s.start) < f.end.min(s.end);
                    assert!(
                        out.same_word.is_none() || same_word && out.file_loses,
                        "{case}: {text:?}"
                    );
                    if out.file_loses {
                        assert_eq!(text, store, "{case}");
                        kept += 1;
                    } else {
                        assert_eq!(text, new, "{case}");
                        whole += 1;
                    }
                }
            }
        }
        assert!(whole > 0 && kept > 0, "{whole} whole, {kept} kept");
    }

    // All short texts of four words, not drawn ones: they are few. "bexd" is
    // "bedd" with one letter changed, "p" is a word typed new.
    #[test]
    fn a_word_that_both_sides_kept_or_one_side_typed_stands_or_is_told() {
        let mut texts = vec![String::new()];
        for from in [0, 1, 4] {
            for at in from..texts.len() {
                for word in ["dd", "bedd", "bexd"] {
                    texts.push(format!("{} {word}", texts[at]).trim().to_string());
                }
            }
        }
        texts.extend(["p", "p dd", "dd p", "p bedd", "bedd p"].map(str::to_string));
        let line = |text: &str| {
            let mut line = one_line(&[]);
            line.block.content = text.to_string();
            line
        };
        let merge = super::char_merge::CharMerge;
        let (mut merged, mut lost) = (0, BTreeSet::new());
        for base in &texts {
            for file in &texts {
                for store in &texts {
                    let now = line(store);
                    let out = decided(&line(file), Some(&line(base)), &now, &now, &merge);
                    let text = match &out.writes[..] {
                        [] => store,
                        [
                            BlockWrite::SetField {
                                value: Some(Value::String(text)),
                                ..
                            },
                        ] => text,
                        other => panic!("{base:?} {file:?} {store:?}: {other:?}"),
                    };
                    merged += usize::from(text != file && text != store);
                    for word in base.split_whitespace() {
                        let kept = [base, file, store].map(|text| count(text, word));
                        if !out.file_loses && count(text, word) < kept.into_iter().min().unwrap() {
                            lost.insert(format!("kept: {base:?} {file:?} {store:?}: {text:?}"));
                        }
                    }
                    for (side, told) in [(file, out.file_loses), (store, false)] {
                        let mut typed = side.split_whitespace().filter(|w| count(base, w) == 0);
                        if !told && typed.any(|w| count(text, w) == 0) {
                            lost.insert(format!("typed: {base:?} {file:?} {store:?}: {text:?}"));
                        }
                    }
                }
            }
        }
        println!(
            "{merged} merged, {} lost: {:?}",
            lost.len(),
            Vec::from_iter(lost.iter().take(9))
        );
        assert!(merged > 0 && lost.is_empty());
    }

    /// Takes the line at `from` out with the lines below it, and puts them in
    /// again at `to` with this depth.
    fn change(lines: &mut Vec<Line>, from: usize, to: Option<(usize, usize)>) {
        if lines.is_empty() {
            return;
        }
        let from = from % lines.len();
        let top = lines[from].0;
        let below = lines[from + 1..].iter().take_while(|l| l.0 > top).count();
        let mut section = Vec::from_iter(lines.drain(from..=from + below));
        if let Some((to, depth)) = to {
            for line in &mut section {
                line.0 = line.0 - top + depth;
            }
            let to = to % (lines.len() + 1);
            lines.splice(to..to, section);
        }
        fit(lines);
    }

    fn parent_in<'a>(text: &'a [StoredBlock], id: &LineId) -> Option<&'a LineId> {
        text.iter()
            .find(|b| b.block.id == *id)
            .map(|b| &b.place.parent)
    }

    /// The lines of `text` that have the parent of `id` in both texts.
    fn beside<'a>(text: &'a [StoredBlock], other: &[StoredBlock], id: &LineId) -> Vec<&'a LineId> {
        let has_parent = |text, line: &LineId| parent_in(text, line) == parent_in(text, id);
        (text.iter().map(|b| &b.block.id))
            .filter(|line| has_parent(text, line) && has_parent(other, line))
            .collect()
    }

    /// Another parent, or another line before it of those beside it in both.
    fn is_moved(text: &[StoredBlock], other: &[StoredBlock], id: &LineId) -> bool {
        let before = |a, b| {
            let lines = beside(a, b, id).into_iter();
            BTreeSet::from_iter(lines.take_while(|line| *line != id).cloned())
        };
        parent_in(text, id) != parent_in(other, id) || before(text, other) != before(other, text)
    }

    /// The length of the longest row of the lines beside it that stand in the
    /// same order in both texts, and of the longest one without it. `None`: it
    /// has another parent.
    fn rows_without(
        text: &[StoredBlock],
        other: &[StoredBlock],
        id: &LineId,
    ) -> Option<(usize, usize)> {
        if parent_in(text, id) != parent_in(other, id) {
            return None;
        }
        let [here, there] = [(text, other), (other, text)].map(|(a, b)| beside(a, b, id));
        let longest = |without: Option<&LineId>| {
            let mut best = vec![vec![0; there.len() + 1]; here.len() + 1];
            for (i, a) in here.iter().enumerate() {
                for (j, b) in there.iter().enumerate() {
                    best[i + 1][j + 1] = match a == b && Some(*a) != without {
                        true => best[i][j] + 1,
                        false => best[i][j + 1].max(best[i + 1][j]),
                    };
                }
            }
            best[here.len()][there.len()]
        };
        Some((longest(None), longest(Some(id))))
    }

    /// The lines beside it that stand on its other side in the other text.
    fn passed(text: &[StoredBlock], other: &[StoredBlock], id: &LineId) -> BTreeSet<LineId> {
        let [here, there] = [(text, other), (other, text)].map(|(a, b)| {
            let lines = beside(a, b, id).into_iter();
            BTreeSet::from_iter(lines.take_while(|line| *line != id).cloned())
        });
        here.symmetric_difference(&there).cloned().collect()
    }

    /// The lines beside it stand as they stood, and it is in no longest row.
    fn is_moved_for_sure(text: &[StoredBlock], other: &[StoredBlock], id: &LineId) -> bool {
        is_moved_alone(text, other, id)
            && (parent_in(text, id) != parent_in(other, id) || passed(text, other, id).len() > 1)
    }

    /// The lines beside it stand as they stood, so it can be the one that
    /// moved.
    fn is_moved_alone(text: &[StoredBlock], other: &[StoredBlock], id: &LineId) -> bool {
        let others = |a, b| {
            let lines = beside(a, b, id).into_iter();
            Vec::from_iter(lines.filter(|line| *line != id).cloned())
        };
        is_moved(text, other, id)
            && (parent_in(text, id) != parent_in(other, id)
                || others(text, other) == others(other, text))
    }

    /// The meaning of the file, where each line that the store lacks was
    /// deleted.
    fn meaning_of_places(
        file: &[StoredBlock],
        last: &[StoredBlock],
        store: &[StoredBlock],
    ) -> Meaning {
        meaning_with(file, last, store, Before::Last)
    }

    /// What the caller of [`meaning`] knows of the texts before.
    #[derive(Debug, Clone, Copy)]
    enum Before<'a> {
        Last,
        /// The last text comes from a write that is open; this is the one
        /// before.
        LastAndOld(&'a [StoredBlock]),
        Nothing,
        /// A slot without an old text.
        NothingOfASlot,
    }

    fn meaning_with(
        file: &[StoredBlock],
        last: &[StoredBlock],
        store: &[StoredBlock],
        known: Before<'_>,
    ) -> Meaning {
        let (file, last, store) = (Side::new(file), Side::new(last), Side::new(store));
        let old = match known {
            Before::LastAndOld(old) => Some(Side::new(old)),
            _ => None,
        };
        let slot = matches!(known, Before::NothingOfASlot);
        let has_last = matches!(known, Before::Last | Before::LastAndOld(_));
        let last = has_last.then_some(last);
        let deleted = (last
            .iter()
            .flat_map(|last| last.lines())
            .map(|b| &b.block.id))
        .filter(|id| !store.has(id))
        .map(|id| (id.clone(), LineNow::Deleted))
        .collect();
        let shown = |id: &LineId| store.by_id.get(id).map(|b| (*b).clone());
        let rules = Rules {
            deletes: has_last,
            deleted_from: last.as_ref(),
            stays: &|_| false,
            keep_replaced: false,
            copied_from: None,
            before_write: old.as_ref(),
            brought: None,
            old_in_doubt: false,
            slot,
            page_saved_later: false,
            back: &BTreeSet::new(),
            chosen_later: &BTreeMap::new(),
            store_stands: slot,
            brought_back: false,
            tried_before: false,
            by_text: &BTreeMap::new(),
            shown: &shown,
            shown_alone: &shown,
            in_slots: &|_| Vec::new(),
            comes_off: &|_| false,
            is_layout: &|_| false,
            without_page_id: &|_, value| Some(value.clone()),
            merge: &NoMerge,
            now: WallTime(0),
        };
        meaning(
            &file,
            last.as_ref(),
            old.as_ref(),
            Some(&store),
            &deleted,
            &[],
            &rules,
        )
    }

    /// Gives the number of lines that each side can have moved alone, and of
    /// those that need no note, because one side only exchanged two neighbours.
    fn place_notes_are_for_lines_that_both_sides_moved(
        last: &[Line],
        file: &[Line],
        store: &[Line],
    ) -> [usize; 2] {
        let mut counts = [0; 2];
        let page = EntityUri::block("page");
        let [last, file, store] = [last, file, store].map(|lines| parsed(&page, lines).blocks);
        let out = meaning_of_places(&file, &last, &store);
        let text = |blocks: &[StoredBlock]| {
            let line = |b: &StoredBlock| format!("{} below {}", b.block.id, b.place.parent);
            Vec::from_iter(blocks[1..].iter().map(line)).join(", ")
        };
        let case = format!(
            "last text: {}\nfile: {}\nstore: {}\nnotes: {:?}",
            text(&last),
            text(&file),
            text(&store),
            out.notes
        );
        let after = tree_after(&store, &out.writes);
        for id in last[1..].iter().map(|b| &b.block.id) {
            if parent_in(&file, id).is_none() || parent_in(&store, id).is_none() {
                continue;
            }
            // The file puts the line below one that stands below it in the
            // store.
            let mut above = BTreeSet::from([id]);
            for _ in 0..file.len() + store.len() {
                let up = |at: &&LineId| match *at == id {
                    true => [parent_in(&file, at), None],
                    false => [parent_in(&file, at), parent_in(&store, at)],
                };
                let more = Vec::from_iter(above.iter().flat_map(up).flatten());
                above.extend(more);
            }
            let in_itself =
                (above.iter()).any(|line| *line != id && parent_in(&store, line) == Some(id));
            let has_note = |line: &LineId| {
                out.notes.contains(&LineNote::Overruled {
                    line: line.clone(),
                    what: Overruled::Place,
                })
            };
            let noted = has_note(id);
            let both = |moved: fn(&[StoredBlock], &[StoredBlock], &LineId) -> bool| {
                moved(&file, &last, id) && moved(&store, &last, id) && moved(&file, &store, id)
            };
            let may_move = |text: &[StoredBlock]| {
                rows_without(text, &last, id).is_none_or(|(all, one)| all == one)
            };
            // The file changed the order of the line and another one, and the
            // page does not have this order.
            let is_stopped = last[1..].iter().map(|b| &b.block.id).any(|other| {
                let [last, file] = [&last, &file].map(|text| is_before(text, id, other));
                file.is_some()
                    && last.is_some_and(|last| file == Some(!last))
                    && (after.values())
                        .find(|beside| beside.contains(id) && beside.contains(other))
                        .is_some_and(|beside| {
                            let first = beside.iter().find(|line| [id, other].contains(line));
                            Some(first == Some(id)) != file
                        })
            });
            let for_sure = is_moved_for_sure(&file, &last, id)
                && is_moved_for_sure(&store, &last, id)
                && is_moved_alone(&file, &store, id);
            if both(is_moved_alone) {
                counts[0] += 1;
                counts[1] += usize::from(!for_sure);
            }
            if is_stopped && may_move(&file) {
                continue;
            }
            assert!(
                !noted || in_itself || may_move(&file) && may_move(&store),
                "a note for {id}, which stays in each longest row of a side\n{case}"
            );
            assert!(
                !noted || both(is_moved) || in_itself && is_moved(&file, &last, id),
                "a note for {id}, which not both sides moved\n{case}"
            );
            // Of two neighbours that only changed places, either one has the
            // note.
            let neighbour_is_noted = !is_moved_for_sure(&file, &store, id)
                && passed(&file, &store, id).iter().all(has_note);
            assert!(
                noted || !for_sure || neighbour_is_noted,
                "no note for {id}, which both sides moved\n{case}"
            );
        }
        counts
    }

    fn three_texts() -> impl Strategy<Value = [Vec<Line>; 3]> {
        let place = || (0..6_usize, 0..4_usize);
        let changes =
            proptest::collection::vec((0..5_usize, proptest::option::weighted(0.8, place())), 0..4);
        let side = (changes, proptest::option::of(place()));
        (
            proptest::collection::vec(0..4_usize, 3..=5),
            side.clone(),
            side,
        )
            .prop_map(|(depths, file, store)| {
                let mut last = Vec::from_iter(
                    (depths.into_iter().zip(["a", "b", "c", "d", "e"]))
                        .map(|(depth, id)| (depth, Some(id), "")),
                );
                fit(&mut last);
                let [file, store] =
                    [(file, "new-f"), (store, "new-s")].map(|((changes, new), id)| {
                        let mut lines = last.clone();
                        for (from, to) in changes {
                            change(&mut lines, from, to);
                        }
                        if let Some((to, depth)) = new {
                            lines.insert(to % (lines.len() + 1), (depth, Some(id), ""));
                            fit(&mut lines);
                        }
                        lines
                    });
                [last, file, store]
            })
    }

    #[test]
    fn a_place_is_overruled_only_for_a_line_that_both_sides_moved() {
        let on_page =
            |ids: &[&'static str]| Vec::from_iter(ids.iter().map(|id| (0, Some(*id), "")));
        let at = |lines: [(usize, &'static str); 3]| lines.map(|(d, id)| (d, Some(id), ""));
        for (last, file, store) in [
            // Only the file moves "c", only the store moves "d".
            (
                at([(0, "x"), (1, "c"), (0, "d")]).to_vec(),
                on_page(&["x", "c", "d"]),
                at([(0, "d"), (0, "x"), (1, "c")]).to_vec(),
            ),
            // The neighbours of "c" go below other lines.
            (
                on_page(&["a", "b", "c"]),
                at([(0, "a"), (1, "b"), (0, "c")]).to_vec(),
                at([(0, "c"), (1, "a"), (1, "b")]).to_vec(),
            ),
            // The neighbours of "d" change their order.
            (
                on_page(&["a", "b", "c", "d"]),
                on_page(&["a", "c", "b", "d"]),
                on_page(&["c", "b", "a", "d"]),
            ),
            // Both sides take "b" out of "a", the file moves "c" past it.
            (
                at([(0, "a"), (1, "b"), (0, "c")]).to_vec(),
                on_page(&["c", "b", "a"]),
                at([(0, "b"), (1, "a"), (0, "c")]).to_vec(),
            ),
            // Both sides give the line the same new place, "a" goes from the
            // file.
            (
                at([(0, "a"), (1, "b"), (1, "c")]).to_vec(),
                vec![(0, Some("c"), ""), (1, Some("b"), "")],
                at([(0, "a"), (1, "b"), (0, "c")]).to_vec(),
            ),
            (
                at([(0, "a"), (1, "b"), (0, "c")]).to_vec(),
                on_page(&["b", "c"]),
                on_page(&["a", "b", "c"]),
            ),
            // Both sides move "c".
            (
                on_page(&["a", "b", "c"]),
                on_page(&["c", "a", "b"]),
                on_page(&["a", "c", "b"]),
            ),
        ] {
            place_notes_are_for_lines_that_both_sides_moved(&last, &file, &store);
        }
        proptest!(|([last, file, store] in three_texts())| {
            place_notes_are_for_lines_that_both_sides_moved(&last, &file, &store);
        });
    }

    /// The lines below each line and the page, in their order.
    fn tree(blocks: &[StoredBlock]) -> BTreeMap<LineId, Vec<LineId>> {
        let mut below: BTreeMap<_, Vec<_>> = BTreeMap::new();
        for line in &blocks[1..] {
            let beside = below.entry(line.place.parent.clone()).or_default();
            beside.push(line.block.id.clone());
        }
        below
    }

    /// The page after these writes, as [`tree`]; the store puts a line directly
    /// after `after`.
    fn tree_after(page: &[StoredBlock], writes: &[BlockWrite]) -> BTreeMap<LineId, Vec<LineId>> {
        let mut below = tree(page);
        for write in writes {
            if let BlockWrite::Delete(id) = write {
                let mut gone = vec![id.clone()];
                while let Some(id) = gone.pop() {
                    gone.extend(below.remove(&id).unwrap_or_default());
                }
                for beside in below.values_mut() {
                    beside.retain(|line| line != id);
                }
                continue;
            }
            let (id, place) = match write {
                BlockWrite::Move { block, place } => (block, place),
                BlockWrite::Create { block, .. } => (&block.block.id, &block.place),
                other => panic!("a side that only moves lines brings {other:?}"),
            };
            for beside in below.values_mut() {
                beside.retain(|line| line != id);
            }
            let beside = below.entry(place.parent.clone()).or_default();
            let at = place.after.as_ref().map_or(0, |after| {
                let before = beside.iter().position(|line| line == after);
                before.expect("the line before stands there") + 1
            });
            beside.insert(at, id.clone());
        }
        below.retain(|_, beside| !beside.is_empty());
        below
    }

    /// Takes the line at `from` and so many lines after it, each with what is
    /// below it, and puts them in again at `to`, with their depth or this one.
    /// Returns how many lines it took, without the ones below them.
    fn move_block(
        lines: &mut Vec<Line>,
        from: usize,
        more: usize,
        to: usize,
        depth: Option<usize>,
    ) -> usize {
        let from = from % lines.len();
        let top = lines[from].0;
        let ends = |at: &usize| lines.get(*at).is_none_or(|line| line.0 <= top);
        let mut end = (from + 1..).find(ends).expect("the end of the text");
        let mut taken = 1;
        for _ in 0..more {
            if lines.get(end).is_some_and(|line| line.0 == top) {
                end = (end + 1..).find(ends).expect("the end of the text");
                taken += 1;
            }
        }
        let mut block = Vec::from_iter(lines.drain(from..end));
        for line in &mut block {
            line.0 = line.0 - top + depth.unwrap_or(top);
        }
        let to = to % (lines.len() + 1);
        lines.splice(to..to, block);
        fit(lines);
        taken
    }

    fn the_side_that_changed_stands(last: &[Line], now: &[Line]) {
        let page = EntityUri::block("page");
        let [before, after] = [last, now].map(|lines| parsed(&page, lines).blocks);
        let case = format!("last text: {last:?}\nnow: {now:?}");
        let is_place = |n: &LineNote| {
            matches!(
                n,
                LineNote::Overruled {
                    what: Overruled::Place,
                    ..
                }
            )
        };

        let of_holon = meaning_of_places(&before, &before, &after);
        assert_eq!(of_holon.writes, [], "only Holon changed\n{case}");
        assert!(
            !of_holon.notes.iter().any(is_place),
            "only Holon changed\n{case}"
        );

        let of_file = meaning_of_places(&after, &before, &before);
        let has_new_parent = |id: &&LineId| rows_without(&after, &before, id).is_none();
        assert!(
            (after[1..]
                .iter()
                .map(|b| &b.block.id)
                .filter(has_new_parent))
            .all(|id| of_file.touched.contains(id)),
            "a line that has a new parent\n{case}"
        );
        let others = (after[1..].iter().map(|b| &b.block.id))
            .filter(|id| rows_without(&after, &before, id).is_some());
        let beside = BTreeSet::from_iter(others.clone().map(|id| parent_in(&after, id)));
        let longest = |parent: &Option<&LineId>| {
            let mut ids = others.clone().filter(|id| parent_in(&after, id) == *parent);
            ids.next().map_or(0, |id| {
                rows_without(&after, &before, id).expect("one parent").0
            })
        };
        assert_eq!(
            others
                .clone()
                .filter(|id| of_file.touched.contains(*id))
                .count(),
            others.clone().count() - beside.iter().map(longest).sum::<usize>(),
            "as few lines as possible move\n{case}"
        );
        assert!(
            !of_file.notes.iter().any(is_place),
            "only the file changed\n{case}"
        );
        assert_eq!(
            tree_after(&before, &of_file.writes),
            tree(&after),
            "only the file changed: the page and the file\n{case}"
        );
    }

    /// A text, the text after some moves, and if the case is a wide one: four
    /// lines under one parent, and a block of two or more that moves.
    fn moves_of_one_side() -> impl Strategy<Value = (Vec<Line>, Vec<Line>, bool)> {
        let depth = prop_oneof![6 => Just(0_usize), 3 => Just(1), 1 => Just(2)];
        let other_depth = proptest::option::weighted(0.25, 0..4_usize);
        let one = (0..7_usize, 0..3_usize, 0..8_usize, other_depth);
        let moves = proptest::collection::vec(one, 1..=4);
        (proptest::collection::vec(depth, 2..=7), moves).prop_map(|(depths, moves)| {
            let mut last = Vec::from_iter(
                (depths.into_iter().zip(["a", "b", "c", "d", "e", "f", "g"]))
                    .map(|(depth, id)| (depth, Some(id), "")),
            );
            fit(&mut last);
            let mut now = last.clone();
            let mut longest = 0;
            for (from, more, to, depth) in moves {
                longest = longest.max(move_block(&mut now, from, more, to, depth));
            }
            let text = parsed(&EntityUri::block("page"), &last).blocks;
            let four = tree(&text).values().any(|beside| beside.len() >= 4);
            (last, now, four && longest >= 2)
        })
    }

    /// With `PROPTEST_CASES=1` a share of the drawn cases says nothing.
    const ENOUGH_FOR_A_SHARE: u32 = 1_000;

    #[test]
    fn lines_that_one_side_moved_stand_as_that_side_has_them() {
        let on_page = |ids: [&'static str; 4]| ids.map(|id| (0, Some(id), ""));
        // A wide case: two of four lines move together.
        the_side_that_changed_stands(
            &on_page(["a", "b", "c", "d"]),
            &on_page(["c", "d", "a", "b"]),
        );
        // "c" and "e" move, "d" goes with "c".
        the_side_that_changed_stands(
            &[
                (0, Some("a"), ""),
                (0, Some("b"), ""),
                (0, Some("c"), ""),
                (1, Some("d"), ""),
                (0, Some("e"), ""),
            ],
            &[
                (0, Some("e"), ""),
                (0, Some("c"), ""),
                (1, Some("d"), ""),
                (0, Some("a"), ""),
                (0, Some("b"), ""),
            ],
        );
        let counts = std::cell::Cell::new([0; 2]);
        proptest!(ProptestConfig::with_cases(4096), |(
            (last, now, is_wide) in moves_of_one_side()
        )| {
            the_side_that_changed_stands(&last, &now);
            let [cases, wide] = counts.get();
            counts.set([cases + 1, wide + u32::from(is_wide)]);
        });
        let [cases, wide] = counts.get();
        assert!(
            cases < ENOUGH_FOR_A_SHARE || wide * 4 >= cases,
            "only {wide} wide cases of {cases}"
        );
    }

    /// `line` stands before `other` in this text; `None`: they are not beside
    /// each other there.
    fn is_before(text: &[StoredBlock], line: &LineId, other: &LineId) -> Option<bool> {
        let parent = parent_in(text, line)?;
        if parent_in(text, other)? != parent {
            return None;
        }
        let first = text
            .iter()
            .map(|b| &b.block.id)
            .find(|id| [line, other].contains(id));
        Some(first == Some(line))
    }

    /// Assures that the numbers of a text order two lines as a walk of the text
    /// does, also lines that stand below two parents or not at all there.
    #[test]
    fn the_numbers_of_a_text_order_two_lines_as_its_rows_do() {
        proptest!(ProptestConfig::with_cases(1024), |(
            (last, now, _) in moves_of_one_side(), cut in 0..7_usize
        )| {
            let page = EntityUri::block("page");
            let [last, now] = [last, now].map(|lines| parsed(&page, &lines).blocks);
            let cut = &last[1 + cut % (last.len() - 1)].block.id;
            let text = crate::moves::without(&Side::new(&last), &BTreeSet::from([cut]));
            let ids = Vec::from_iter(now[1..].iter().map(|b| &b.block.id));
            let numbers = Side::new(&text).numbers_with_parent(&ids);
            for (n, one) in ids.iter().enumerate() {
                for (m, other) in ids.iter().enumerate().filter(|(m, _)| *m != n) {
                    prop_assert_eq!(
                        super::is_before(&numbers, n, m),
                        is_before(&text, one, other),
                        "{} and {}", one, other
                    );
                }
            }
        });
    }

    /// Each pair of lines that Holon has below the parent where they stand, and
    /// that the last text has too, stands as the side has it that changed its
    /// order, unless the two lines are in a ring of such wishes. A line that
    /// Holon deleted and that lives has its old place there. Lines that the
    /// file, but not the last text, has below one parent have no wish. A line
    /// that only the file moved, below one that Holon deleted, has no wish
    /// either: it takes the place of that line. When the old text has it there
    /// too, the file did not move it. Gives the number of pairs, of
    /// those in a ring, and of the lines without a wish.
    fn pairs_stand(
        [last, file, store]: [&[StoredBlock]; 3],
        old: Option<&[StoredBlock]>,
        page: &BTreeMap<LineId, Vec<LineId>>,
        case: &str,
    ) -> [usize; 3] {
        let mut counts = [0; 3];
        for (parent, beside) in page {
            let known = |id: &&LineId| match parent_in(store, id) {
                Some(of_store) => of_store == parent && parent_in(last, id).is_some(),
                None => [last, file].map(|text| parent_in(text, id)) == [Some(parent); 2],
            };
            let takes_a_place = |id: &LineId| {
                planted_faults::fault!(
                    "holon-file-sync::judge-a-line-below-a-deleted-one-takes-its-place",
                    parent_in(file, id)
                        .is_some_and(|above| above != parent && parent_in(store, above).is_none())
                        && planted_faults::fault!(
                            "holon-file-sync::judge-a-line-that-a-write-put-below-a-deleted-one-takes-its-place",
                            old.is_none_or(|old| parent_in(old, id) != parent_in(file, id)),
                            true
                        )
                        && parent_in(last, id) == Some(parent)
                        && parent_in(store, id) == Some(parent)
                        && !is_moved_for_sure(store, last, id),
                    false
                )
            };
            let (placed, row): (Vec<_>, Vec<_>) =
                (beside.iter().filter(known)).partition(|id| takes_a_place(id));
            counts[2] += placed.len();
            let wish = |a: &LineId, b: &LineId| {
                let on_page = beside.iter().find(|id| [a, b].contains(id)) == Some(a);
                let [last, file] = [last, file].map(|text| is_before(text, a, b));
                let store = is_before(store, a, b).or(last).unwrap_or(on_page);
                match [last, file] {
                    [None, Some(_)] => on_page,
                    [Some(last), Some(file)]
                        if store == last
                            && old.and_then(|old| is_before(old, a, b)) != Some(file) =>
                    {
                        file
                    }
                    _ => store,
                }
            };
            let mut reaches = Vec::from_iter(
                row.iter()
                    .map(|a| Vec::from_iter(row.iter().map(|b| a != b && wish(a, b)))),
            );
            for by in 0..row.len() {
                for from in 0..row.len() {
                    for to in 0..row.len() {
                        reaches[from][to] |= reaches[from][by] && reaches[by][to];
                    }
                }
            }
            for (n, a) in row.iter().enumerate() {
                for (m, b) in row.iter().enumerate().skip(n + 1) {
                    let in_ring = reaches[n][m] && reaches[m][n];
                    counts[0] += 1;
                    counts[1] += usize::from(in_ring);
                    assert!(
                        in_ring || wish(a, b),
                        "{a} before {b}\n{case}\npage: {page:?}"
                    );
                }
            }
        }
        counts
    }

    /// The line, which Holon deleted, lives: it has another place in the file,
    /// or a line above it that Holon deleted too has one.
    fn lives_after_a_deletion(
        file: &[StoredBlock],
        last: &[StoredBlock],
        old: Option<&[StoredBlock]>,
        store: &[StoredBlock],
        id: &LineId,
    ) -> bool {
        let texts = [Some(last), old].into_iter().flatten();
        let mut known = texts.filter(|text| parent_in(text, id).is_some());
        let own = known.all(|text| {
            let mut gone = BTreeSet::from_iter(text[1..].iter().map(|b| &b.block.id));
            gone.retain(|line| parent_in(file, line).is_none());
            let text = crate::moves::without(&Side::new(text), &gone);
            is_moved(file, &text, id)
        });
        let above = parent_in(file, id).expect("a line of the file");
        let ends = *above == file[0].block.id || parent_in(store, above).is_some();
        own || !ends && lives_after_a_deletion(file, last, old, store, above)
    }

    #[test]
    fn a_line_that_holon_deleted_lives_only_when_the_file_moved_it() {
        type Text = &'static [(usize, &'static str)];
        let row: Text = &[(0, "a"), (0, "b"), (0, "c"), (0, "d")];
        let deep: Text = &[(0, "a"), (1, "b"), (0, "c"), (0, "d")];
        #[expect(clippy::type_complexity, reason = "the columns of one table")]
        let cases: [(&str, Text, Text, &[&str], &[&str]); 17] = [
            (
                "a is cut from above b, Holon deleted both",
                deep,
                &[(0, "b"), (0, "c"), (0, "d")],
                &["a", "b"],
                &[],
            ),
            (
                "a is cut from above b, and b goes below c",
                deep,
                &[(0, "c"), (0, "b"), (0, "d")],
                &["a", "b"],
                &["b"],
            ),
            (
                "b goes above a",
                row,
                &[(0, "b"), (0, "a"), (0, "c"), (0, "d")],
                &["b"],
                &["b"],
            ),
            (
                "b goes below c",
                row,
                &[(0, "a"), (0, "c"), (0, "b"), (0, "d")],
                &["b"],
                &["b"],
            ),
            (
                "b and c go below d",
                row,
                &[(0, "a"), (0, "d"), (0, "b"), (0, "c")],
                &["b"],
                &["b"],
            ),
            (
                "b goes to the end",
                row,
                &[(0, "a"), (0, "c"), (0, "d"), (0, "b")],
                &["b"],
                &["b"],
            ),
            ("b goes below a", row, deep, &["b"], &["b"]),
            ("b comes out from below a", deep, row, &["b"], &["b"]),
            (
                "d goes above b",
                row,
                &[(0, "d"), (0, "a"), (0, "b"), (0, "c")],
                &["b"],
                &["b"],
            ),
            (
                "a goes below b",
                row,
                &[(0, "b"), (0, "c"), (0, "d"), (0, "a")],
                &["b"],
                &["b"],
            ),
            (
                "the neighbours are deleted",
                row,
                &[(0, "b"), (0, "d")],
                &["b"],
                &[],
            ),
            (
                "new neighbours",
                row,
                &[(0, "a"), (0, "x"), (0, "b"), (0, "y"), (0, "c"), (0, "d")],
                &["b"],
                &[],
            ),
            ("nothing", row, row, &["b"], &[]),
            (
                "b goes along with a, Holon deleted both",
                deep,
                &[(0, "c"), (0, "d"), (0, "a"), (1, "b")],
                &["a", "b"],
                &["a", "b"],
            ),
            (
                "b goes along with a, Holon deleted only b",
                deep,
                &[(0, "c"), (0, "d"), (0, "a"), (1, "b")],
                &["b"],
                &[],
            ),
            (
                "Holon deleted both, c goes to the end",
                deep,
                &[(0, "a"), (1, "b"), (0, "d"), (0, "c")],
                &["a", "b"],
                &[],
            ),
            (
                "a line goes below b",
                row,
                &[(0, "a"), (0, "b"), (1, "d"), (0, "c")],
                &["b"],
                &[],
            ),
        ];
        let page = EntityUri::block("page");
        for (name, last, file, deleted, lives) in cases {
            let lines = |text: Text| Vec::from_iter(text.iter().map(|(d, id)| (*d, Some(*id), "")));
            let [last, file] = [last, file].map(lines);
            let mut store = last.clone();
            store.retain(|(_, id, _)| !deleted.contains(&id.unwrap()));
            both_sides_stand(&last, &file, &store, None);
            let [last, file, store] = [last, file, store].map(|l| parsed(&page, &l).blocks);
            let out = meaning_of_places(&file, &last, &store);
            let told = out.notes.iter().filter_map(|note| match note {
                LineNote::Overruled {
                    line,
                    what: Overruled::Life,
                } => Some(line.id()),
                _ => None,
            });
            assert_eq!(Vec::from_iter(told), lives, "{name}");
        }
    }

    /// The file puts "d" below "b". Only without "b" is it right before "c".
    #[test]
    fn a_line_has_no_wish_only_at_the_place_of_a_deleted_line() {
        let page = EntityUri::block("page");
        let on_page =
            |ids: &[&'static str]| Vec::from_iter(ids.iter().map(|id| (0, Some(*id), "")));
        let below_b = vec![
            (0, Some("a"), ""),
            (0, Some("b"), ""),
            (1, Some("d"), ""),
            (0, Some("c"), ""),
        ];
        for (file, store, at_rest, placed) in [
            (&below_b, vec!["a", "c", "d"], vec!["a", "d", "c"], Some(1)),
            // "b" lives.
            (
                &below_b,
                vec!["a", "b", "c", "d"],
                vec!["a", "b", "d", "c"],
                None,
            ),
            // The file did not move "d".
            (
                &on_page(&["a", "b", "c", "d"]),
                vec!["a", "c", "d"],
                vec!["a", "d", "c"],
                None,
            ),
            // Holon moved "d" too.
            (&below_b, vec!["d", "a", "c"], vec!["a", "d", "c"], None),
        ] {
            let [last, file, store, at_rest] = [
                &on_page(&["a", "b", "c", "d"]),
                file,
                &on_page(&store),
                &on_page(&at_rest),
            ]
            .map(|lines| parsed(&page, lines).blocks);
            let judged = std::panic::catch_unwind(|| {
                pairs_stand([&last, &file, &store], None, &tree(&at_rest), "")[2]
            });
            assert_eq!(judged.ok(), placed, "{store:?}");
        }
    }

    fn both_sides_stand(
        last: &[Line],
        file: &[Line],
        store: &[Line],
        old: Option<&[Line]>,
    ) -> [usize; 3] {
        let page = EntityUri::block("page");
        let case = format!("last text: {last:?}\nfile: {file:?}\nstore: {store:?}\nold: {old:?}");
        let [last, file, store] = [last, file, store].map(|lines| parsed(&page, lines).blocks);
        let old = old.map(|lines| parsed(&page, lines).blocks);
        let known = old.as_deref().map_or(Before::Last, Before::LastAndOld);
        let out = meaning_with(&file, &last, &store, known);
        let again = meaning_with(&file, &last, &store, known);
        assert_eq!(
            (&out.writes, &out.notes),
            (&again.writes, &again.notes),
            "{case}"
        );
        let case = format!("{case}\nwrites: {:?}\nnotes: {:?}", out.writes, out.notes);

        let after = tree_after(&store, &out.writes);
        let mut lines = Vec::from_iter(after.values().flatten());
        let number = lines.len();
        lines.sort();
        lines.dedup();
        assert_eq!(lines.len(), number, "a line two times\n{case}");
        let mut reached = vec![&page];
        let mut next = 0;
        while next < reached.len() {
            reached.extend(after.get(reached[next]).into_iter().flatten());
            next += 1;
        }
        assert_eq!(reached.len(), number + 1, "a line below itself\n{case}");
        for b in &store[1..] {
            let id = &b.block.id;
            let was_known = [Some(&last), old.as_ref()]
                .into_iter()
                .flatten()
                .any(|text| parent_in(text, id).is_some());
            let may_go = was_known && parent_in(&file, id).is_none();
            assert!(may_go || lines.contains(&id), "{id} is lost\n{case}");
        }

        let has_note = |id: &LineId, what| {
            out.notes.contains(&LineNote::Overruled {
                line: id.clone(),
                what,
            })
        };
        let noted = |id: &LineId| has_note(id, Overruled::Place) || has_note(id, Overruled::Life);
        for id in last[1..].iter().map(|b| &b.block.id) {
            if parent_in(&file, id).is_none() || parent_in(&store, id).is_some() {
                continue;
            }
            let lives = lines.contains(&id);
            let wanted = lives_after_a_deletion(&file, &last, old.as_deref(), &store, id);
            assert_eq!(wanted, lives, "{id}, deleted in Holon\n{case}");
            assert_eq!(has_note(id, Overruled::Life), lives, "{id}\n{case}");
        }
        for id in lines {
            let parents = [&last, &file, &store].map(|text| parent_in(text, id));
            let now = after.iter().find(|(_, beside)| beside.contains(id));
            let now = now.map(|(parent, _)| parent);
            if let [Some(was), Some(of_file), Some(of_store)] = parents
                && (old.as_ref()).is_none_or(|old| parent_in(old, id) == Some(was))
                && after
                    .values()
                    .flatten()
                    .chain([&page])
                    .any(|line| line == of_file)
                && !noted(id)
            {
                let wanted = if of_file == was { of_store } else { of_file };
                assert_eq!(now, Some(wanted), "the parent of {id}\n{case}");
            }
        }
        for beside in after.values() {
            for (n, a) in beside.iter().enumerate() {
                for b in &beside[n + 1..] {
                    let [was, of_file] = [&last, &file].map(|text| is_before(text, a, b));
                    let is_old = (old.as_ref()).is_some_and(|old| is_before(old, a, b) == of_file);
                    let is_stopped = was == Some(true) && of_file == Some(false) && !is_old;
                    assert!(
                        !is_stopped || noted(a) || noted(b),
                        "no note, the file puts {b} before {a}\n{case}"
                    );
                }
            }
        }
        pairs_stand([&last, &file, &store], old.as_deref(), &after, &case)
    }

    /// Without a last text the page has the order of the file, and a slot
    /// without an old text moves nothing.
    fn texts_without_a_last_one_stand(last: &[Line], file: &[Line], store: &[Line]) {
        let page = EntityUri::block("page");
        let case = format!("file: {file:?}\nstore: {store:?}");
        let [last, file, store] = [last, file, store].map(|lines| parsed(&page, lines).blocks);
        let of_file = |tree: BTreeMap<LineId, Vec<LineId>>| {
            let rows = tree.into_iter().map(|(parent, mut beside)| {
                beside.retain(|id| parent_in(&file, id).is_some());
                (parent, beside)
            });
            BTreeMap::from_iter(rows.filter(|(_, beside)| !beside.is_empty()))
        };

        let out = meaning_with(&file, &last, &store, Before::Nothing);
        assert_eq!(out.notes, [], "{case}");
        assert_eq!(
            of_file(tree_after(&store, &out.writes)),
            tree(&file),
            "{case}"
        );

        let out = meaning_with(&file, &last, &store, Before::NothingOfASlot);
        let moves = |write: &BlockWrite| matches!(write, BlockWrite::Move { .. });
        assert!(!out.writes.iter().any(moves), "{case}");
        let in_both = |text: &[StoredBlock], other: &[StoredBlock]| {
            let mut tree = tree(text);
            for beside in tree.values_mut() {
                beside.retain(|id| parent_in(other, id).is_some());
            }
            tree.retain(|_, beside| !beside.is_empty());
            tree
        };
        let differ = in_both(&file, &store) != in_both(&store, &file);
        assert_eq!(out.file_loses, differ, "{case}");
    }

    /// The last text, the file, the store, and a text before the last one.
    fn moves_of_both_sides() -> impl Strategy<Value = [Vec<Line>; 4]> {
        let depth = prop_oneof![7 => Just(0_usize), 2 => Just(1), 1 => Just(2)];
        let one = || {
            (
                0..7_usize,
                0..3_usize,
                0..8_usize,
                proptest::option::weighted(0.15, 0..3_usize),
            )
        };
        let moves = |most| proptest::collection::vec(one(), 0..=most);
        let side = || {
            let other = 0..8_usize;
            (
                moves(2),
                proptest::option::weighted(0.15, other.clone()),
                proptest::option::weighted(0.2, other),
            )
        };
        let both = prop_oneof![3 => Just(vec![]), 1 => moves(1)];
        let depths = proptest::collection::vec(depth, 2..=7);
        let sides = (
            side(),
            side(),
            (moves(1), Just(None), Just(None)),
            any::<bool>(),
        );
        (depths, both, sides).prop_map(|(depths, both, (file, store, old, from_old))| {
            let mut last = Vec::from_iter(
                (depths.into_iter().zip(["a", "b", "c", "d", "e", "f", "g"]))
                    .map(|(depth, id)| (depth, Some(id), "")),
            );
            fit(&mut last);
            let changed = |text: &[Line], (moves, gone, new): (Vec<_>, _, _), id| {
                let mut lines = text.to_vec();
                for (from, more, to, depth) in moves {
                    move_block(&mut lines, from, more, to, depth);
                }
                if let Some(at) = gone {
                    change(&mut lines, at, None);
                }
                if let Some(at) = new {
                    lines.insert(at % (lines.len() + 1), (0, Some(id), ""));
                    fit(&mut lines);
                }
                lines
            };
            let old = changed(&last, old, "");
            let both = changed(&last, (both, None, None), "");
            let file = changed(if from_old { &old } else { &both }, file, "new-f");
            let store = changed(&both, store, "new-s");
            [last, file, store, old]
        })
    }

    #[test]
    fn lines_that_both_sides_moved_stand_as_the_side_that_moved_them_has_them() {
        let counts = std::cell::RefCell::new([[0; 3]; 2]);
        let lines = std::cell::Cell::new([0; 2]);
        let all = |[last, file, store, old]: [&[Line]; 4]| {
            let of_both = place_notes_are_for_lines_that_both_sides_moved(last, file, store);
            lines.set([lines.get()[0] + of_both[0], lines.get()[1] + of_both[1]]);
            texts_without_a_last_one_stand(last, file, store);
            for (n, old) in [None, Some(old)].into_iter().enumerate() {
                let pairs = both_sides_stand(last, file, store, old);
                let count = &mut counts.borrow_mut()[n];
                *count = std::array::from_fn(|n| count[n] + pairs[n]);
            }
        };
        let on_page =
            |ids: &[&'static str]| Vec::from_iter(ids.iter().map(|id| (0, Some(*id), "")));
        for (last, file, store) in [
            // The line before the moved one goes to the end in Holon.
            (
                on_page(&["a", "b", "c", "d", "e"]),
                on_page(&["a", "b", "e", "c", "d"]),
                on_page(&["a", "c", "d", "e", "b"]),
            ),
            (
                on_page(&["a", "b", "c"]),
                on_page(&["b", "c", "a"]),
                on_page(&["c", "a", "b"]),
            ),
            // Both sides move "c" to the same place, "a" goes from the file.
            (
                on_page(&["a", "b", "c"]),
                on_page(&["c", "b"]),
                on_page(&["a", "c", "b"]),
            ),
            // Both sides take "a" and "b" below "d", in another order.
            (
                on_page(&["a", "b", "c", "d"]),
                vec![
                    (0, Some("c"), ""),
                    (0, Some("d"), ""),
                    (1, Some("a"), ""),
                    (1, Some("b"), ""),
                ],
                vec![
                    (0, Some("c"), ""),
                    (0, Some("d"), ""),
                    (1, Some("b"), ""),
                    (1, Some("a"), ""),
                ],
            ),
            // Both sides take "b" and "c" below "a", the file also swaps them.
            (
                on_page(&["a", "b", "c"]),
                vec![(0, Some("a"), ""), (1, Some("c"), ""), (1, Some("b"), "")],
                vec![(0, Some("a"), ""), (1, Some("b"), ""), (1, Some("c"), "")],
            ),
            // The file moves "b" behind "d", Holon takes "b" and "c" to the
            // front of the page.
            (
                vec![
                    (0, Some("a"), ""),
                    (1, Some("b"), ""),
                    (1, Some("c"), ""),
                    (1, Some("d"), ""),
                ],
                vec![
                    (0, Some("a"), ""),
                    (1, Some("c"), ""),
                    (1, Some("d"), ""),
                    (1, Some("b"), ""),
                ],
                vec![
                    (0, Some("b"), ""),
                    (0, Some("c"), ""),
                    (0, Some("a"), ""),
                    (1, Some("d"), ""),
                ],
            ),
            // Holon takes "c" to the end of the page, and an old window without
            // "c" and "d" has "b" before "a".
            (
                vec![
                    (0, Some("a"), ""),
                    (0, Some("b"), ""),
                    (1, Some("c"), ""),
                    (0, Some("d"), ""),
                ],
                on_page(&["b", "a"]),
                on_page(&["a", "b", "d", "c"]),
            ),
            // Holon deleted "c" and takes "d" to the front, the file has "c"
            // behind "d".
            (
                on_page(&["a", "b", "c", "d"]),
                on_page(&["a", "b", "d", "c"]),
                on_page(&["d", "a", "b"]),
            ),
            // Holon deleted "d", the file takes it to the front.
            (
                on_page(&["a", "b", "c", "d"]),
                on_page(&["d", "a", "b", "c"]),
                on_page(&["a", "c", "b"]),
            ),
            // A ring.
            (
                on_page(&["a", "b", "c"]),
                on_page(&["b", "a", "c"]),
                on_page(&["a", "c", "b"]),
            ),
        ] {
            all([&last, &file, &store, &last]);
        }
        // The file differs in other lines from the last text than from the old
        // one.
        all([
            &on_page(&["a", "b", "c", "d"]),
            &on_page(&["c", "d", "a", "b"]),
            &on_page(&["a", "b", "c", "d"]),
            &on_page(&["a", "c", "d", "b"]),
        ]);
        let seven = on_page(&["a", "b", "c", "d", "e", "f", "g"]);
        all([
            &seven,
            &on_page(&["a", "b", "c", "f", "g", "e"]),
            &seven,
            &on_page(&["f", "a", "b", "c", "d", "e", "g"]),
        ]);
        // The open write takes "g" from "b", the file has it there at another
        // place, and "f" too; Holon puts both below "b" in another order.
        all([
            &[
                (0, Some("a"), ""),
                (0, Some("b"), ""),
                (1, Some("c"), ""),
                (2, Some("d"), ""),
                (0, Some("e"), ""),
                (1, Some("f"), ""),
                (1, Some("g"), ""),
            ],
            &[
                (0, Some("a"), ""),
                (0, Some("e"), ""),
                (0, Some("b"), ""),
                (1, Some("c"), ""),
                (2, Some("d"), ""),
                (1, Some("g"), ""),
                (1, Some("f"), ""),
            ],
            &[
                (0, Some("a"), ""),
                (0, Some("b"), ""),
                (1, Some("c"), ""),
                (1, Some("f"), ""),
                (1, Some("g"), ""),
                (2, Some("d"), ""),
                (0, Some("e"), ""),
            ],
            &[
                (0, Some("a"), ""),
                (0, Some("b"), ""),
                (1, Some("g"), ""),
                (1, Some("c"), ""),
                (2, Some("d"), ""),
                (0, Some("e"), ""),
                (1, Some("f"), ""),
            ],
        ]);
        // Holon deleted the line that the file put "b" below, behind "d".
        all([
            &on_page(&["a", "b", "c", "d"]),
            &[
                (0, Some("a"), ""),
                (1, Some("d"), ""),
                (1, Some("b"), ""),
                (0, Some("c"), ""),
            ],
            &on_page(&["b", "c", "d"]),
            &[
                (0, Some("a"), ""),
                (1, Some("d"), ""),
                (0, Some("b"), ""),
                (0, Some("c"), ""),
            ],
        ]);
        // The open write put "d" below "a", Holon takes it off and deletes "a",
        // and the file moves "f" to the front: a ring of "f", "a" and "d".
        all([
            &on_page(&["a", "d", "f"]),
            &[(0, Some("f"), ""), (0, Some("a"), ""), (1, Some("d"), "")],
            &on_page(&["d", "f"]),
            &[(0, Some("a"), ""), (1, Some("d"), ""), (0, Some("f"), "")],
        ]);
        all([
            &on_page(&["a", "b", "c", "d", "e", "f"]),
            &[
                (0, Some("f"), ""),
                (0, Some("a"), ""),
                (1, Some("d"), ""),
                (1, Some("e"), ""),
                (0, Some("b"), ""),
                (0, Some("c"), ""),
            ],
            &on_page(&["c", "b", "d", "e", "f"]),
            &[
                (0, Some("a"), ""),
                (1, Some("d"), ""),
                (1, Some("e"), ""),
                (0, Some("b"), ""),
                (0, Some("c"), ""),
                (0, Some("f"), ""),
            ],
        ]);
        // A pair beside a ring is judged: the file moves "d" to the front.
        let beside_a_ring = [
            on_page(&["a", "b", "c", "d"]),
            on_page(&["d", "b", "a", "c"]),
            on_page(&["a", "c", "b", "d"]),
        ];
        let [last, file, store] = &beside_a_ring;
        assert_eq!(both_sides_stand(last, file, store, None), [6, 3, 0]);

        counts.take();
        lines.take();
        let cases = std::cell::Cell::new(0);
        proptest!(ProptestConfig::with_cases(4096), |([last, file, store, old] in moves_of_both_sides())| {
            all([&last, &file, &store, &old]);
            cases.set(cases.get() + 1);
        });
        let [[pairs, in_ring, placed], with_old] = *counts.borrow();
        println!(
            "pairs of the random cases, of them in a ring, and lines at the place of a deleted one: {pairs}, {in_ring}, {placed}; with an old text: {with_old:?}"
        );
        let [of_both, no_demand] = lines.get();
        println!(
            "lines that both sides moved: {of_both}, of them without a demand for a note: {no_demand}"
        );
        assert!(
            cases.get() < ENOUGH_FOR_A_SHARE || (in_ring > 0 && in_ring * 5 < pairs),
            "{in_ring} of {pairs} pairs in a ring"
        );
    }

    #[test]
    #[ignore = "prints how many pairs are in a ring"]
    fn count_of_the_pairs_in_a_ring() {
        lines_that_both_sides_moved_stand_as_the_side_that_moved_them_has_them();
    }

    /// One size of page is enough for the time, so no drawn cases.
    #[test]
    #[ignore = "prints the time for a long page"]
    fn a_long_page_where_each_line_moved_is_decided_fast() {
        let page = EntityUri::block("page");
        let ids = Vec::from_iter((0..2000).map(|n| format!("line-{n}")));
        let text = |depth: &dyn Fn(usize) -> usize, at: &dyn Fn(usize) -> usize| {
            let line = |n| (depth(n), Some(ids[at(n)].as_str()), "");
            parsed(&page, &Vec::from_iter((0..ids.len()).map(line))).blocks
        };
        let flat = |_| 0;
        // Each fourth line has three lines below it.
        let nested = |n: usize| usize::from(n % 4 > 0);
        let groups_turned = |n: usize| (499 - n / 4) * 4 + [0, 3, 2, 1][n % 4];
        let last = text(&flat, &|n| n);
        let mut slow = Vec::new();
        let last_nested = text(&nested, &|n| n);
        let moved = |lines: usize| {
            let mut order = Vec::from_iter(0..2000);
            let block = Vec::from_iter(order.drain(300..300 + lines));
            order.splice(1500..1500, block);
            text(&flat, &|n| order[n])
        };
        let mut edited = last.clone();
        edited[1000].block.content = "another text".to_string();
        let one_below = |n: usize| usize::from(n == 1001);
        let last_below = text(&one_below, &|n| n);
        let two_turned = |n: usize| match n {
            1800 => 1801,
            1801 => 1800,
            n => n,
        };
        for (name, limit, file, last, store) in [
            (
                "Holon took a line out from below another one",
                200,
                text(&one_below, &two_turned),
                &last_below,
                last.clone(),
            ),
            ("one line moved", 20, moved(1), &last, last.clone()),
            ("ten lines moved", 20, moved(10), &last, last.clone()),
            ("one text edited", 20, edited, &last, last.clone()),
            (
                "the file is turned round",
                200,
                text(&flat, &|n| 1999 - n),
                &last,
                last.clone(),
            ),
            (
                "both sides",
                200,
                text(&flat, &|n| n * 7 % 2000),
                &last,
                text(&flat, &|n| 1999 - n),
            ),
            (
                "500 parents",
                200,
                text(&nested, &groups_turned),
                &last_nested,
                last_nested.clone(),
            ),
            (
                "each line below another parent",
                200,
                text(&nested, &|n| n * 7 % 2000),
                &last_nested,
                text(&nested, &|n| 1999 - n),
            ),
        ] {
            let start = std::time::Instant::now();
            let known = Before::LastAndOld(last);
            let out = meaning_with(&file, last, &store, known);
            let time = start.elapsed();
            println!(
                "{name}: {} writes, {} notes, {time:?}",
                out.writes.len(),
                out.notes.len()
            );
            slow.extend((time.as_millis() >= limit).then_some(name));
        }
        assert!(slow.is_empty(), "too slow: {slow:?}");
    }

    /// What happened to an entry of a page in Holon since the last sync.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum InHolon {
        Same,
        Edited,
        New,
        Deleted,
        /// The line cannot be found: its document is not loaded.
        NotLoaded,
        /// No line but a page, or the mount of a shared page.
        Page,
    }

    /// What the user did to a line in the file since the last sync.
    #[derive(Debug, Clone, Copy, PartialEq)]
    enum InFile {
        Same,
        Edited,
        Deleted,
        /// The file lacks it, and the store has it until another file is read.
        /// As `Deleted` where a line above it goes.
        Waits,
    }

    /// A page in the store, with pages below its lines, and its file. Entry
    /// `i` has the id `ENTRIES[i]`.
    #[derive(Debug, Clone)]
    struct WithPages {
        entries: Vec<(usize, InHolon, InFile)>,
        /// Lines of the file with all below them: from, to, depth.
        moves: Vec<(usize, usize, usize)>,
        /// New lines of the file: to, depth.
        new: Vec<(usize, usize)>,
    }

    const ENTRIES: [&str; 10] = ["l0", "l1", "l2", "l3", "l4", "l5", "l6", "l7", "l8", "l9"];
    const NEW: [&str; 2] = ["n0", "n1"];

    fn with_pages() -> impl Strategy<Value = WithPages> {
        let in_holon = prop_oneof![
            6 => Just(InHolon::Same),
            1 => Just(InHolon::Edited),
            1 => Just(InHolon::New),
            1 => Just(InHolon::Deleted),
            1 => Just(InHolon::NotLoaded),
            6 => Just(InHolon::Page),
        ];
        let in_file = prop_oneof![
            3 => Just(InFile::Same),
            1 => Just(InFile::Edited),
            5 => Just(InFile::Deleted),
            1 => Just(InFile::Waits),
        ];
        (
            proptest::collection::vec((0..4_usize, in_holon, in_file), 1..=ENTRIES.len()),
            proptest::collection::vec((0..10_usize, 0..10_usize, 0..4_usize), 0..3),
            proptest::collection::vec((0..10_usize, 0..4_usize), 0..=NEW.len()),
        )
            .prop_map(|(mut entries, moves, new)| {
                let mut most = 0;
                for (depth, in_holon, _) in &mut entries {
                    *depth = (*depth).min(most);
                    most = *depth + usize::from(*in_holon != InHolon::Page);
                }
                WithPages {
                    entries,
                    moves,
                    new,
                }
            })
    }

    /// The children of each block, in order.
    #[derive(Debug, Clone, Default)]
    struct Model(BTreeMap<LineId, Vec<LineId>>);

    impl Model {
        fn of(blocks: &[StoredBlock]) -> Self {
            let mut model = Self::default();
            for b in blocks {
                let siblings = model.0.entry(b.place.parent.clone()).or_default();
                assert_eq!(siblings.last(), b.place.after.as_ref());
                siblings.push(b.block.id.clone());
            }
            model
        }

        fn put(&mut self, id: &LineId, place: &Place) {
            let page = EntityUri::block("page");
            assert!(place.parent == page || self.0.values().flatten().any(|l| *l == place.parent));
            let siblings = self.0.entry(place.parent.clone()).or_default();
            let at = place.after.as_ref().map_or(0, |after| {
                let at = siblings.iter().position(|s| s == after);
                at.expect("the neighbour stands there") + 1
            });
            siblings.insert(at, id.clone());
        }

        fn take(&mut self, id: &LineId) {
            for siblings in self.0.values_mut() {
                siblings.retain(|s| s != id);
            }
        }

        /// `id` and all below it, in document order.
        fn section(&self, id: &LineId) -> Vec<LineId> {
            let below = self.0.get(id).into_iter().flatten();
            let below = below.flat_map(|c| self.section(c));
            std::iter::once(id.clone()).chain(below).collect()
        }

        /// Each block below `id` with its parent, without the lines of `gone`:
        /// what stands below them stands at their place.
        fn without(&self, id: &LineId, gone: &BTreeSet<LineId>) -> Vec<(LineId, LineId)> {
            fn go(
                model: &Model,
                id: &LineId,
                parent: &LineId,
                gone: &BTreeSet<LineId>,
                out: &mut Vec<(LineId, LineId)>,
            ) {
                for child in model.0.get(id).into_iter().flatten() {
                    if gone.contains(child) {
                        go(model, child, parent, gone, out);
                    } else {
                        out.push((parent.clone(), child.clone()));
                        go(model, child, child, gone, out);
                    }
                }
            }
            let mut out = Vec::new();
            go(self, id, id, gone, &mut out);
            out
        }
    }

    /// An example: the file of a drawn [`WithPages`] never shows a page as a
    /// line.
    #[test]
    fn a_page_that_the_file_shows_as_a_line_comes_off_only_the_line_above_it() {
        let [page, up, gone, shown] = ["page", "up", "gone", "shown"].map(EntityUri::block);
        let blocks = parsed(&page, &[(0, Some("up"), "A"), (0, Some("gone"), "A")]).blocks;
        let place = |parent: &LineId| Place {
            parent: parent.clone(),
            after: None,
        };
        let writes = [
            BlockWrite::Move {
                block: shown.clone(),
                place: place(&page),
            },
            BlockWrite::Delete(gone.clone()),
        ];
        for (stands_below, off) in [
            (&up, BTreeMap::new()),
            (&gone, BTreeMap::from([(0, gone.clone())])),
        ] {
            let below = PageBelow {
                page: shown.clone(),
                place: place(stands_below),
            };
            assert_eq!(pages_off(&blocks, &[below], &writes), off);
        }
    }

    /// Returns the pages that moved, in the order of their moves.
    fn pages_below_deleted_lines_stay(case: &WithPages) -> Vec<LineId> {
        let page = EntityUri::block("page");
        let lines_of = |keep: &dyn Fn(InHolon) -> bool, edited: &'static str| -> Vec<Line> {
            let lines = case.entries.iter().zip(ENTRIES);
            let mut most = 0;
            lines
                .filter(|((_, in_holon, _), _)| keep(*in_holon))
                .map(|((depth, in_holon, _), id)| {
                    let depth = (*depth).min(most);
                    // No line stands below a page.
                    most = depth + usize::from(*in_holon != InHolon::Page);
                    let text = if *in_holon == InHolon::Edited {
                        edited
                    } else {
                        "A"
                    };
                    (depth, Some(id), text)
                })
                .collect()
        };
        let in_store = |h| !matches!(h, InHolon::Deleted | InHolon::NotLoaded);
        let in_base = |h| !matches!(h, InHolon::New | InHolon::Page);
        let all = parsed(&page, &lines_of(&in_store, "H")).blocks;
        let base_lines = lines_of(&in_base, "A");
        let entry = |id: &str| {
            let at = ENTRIES.iter().position(|e| *e == id).expect("an entry");
            case.entries[at]
        };
        let mut file: Vec<Line> = Vec::new();
        for (depth, id, text) in &base_lines {
            match entry(id.expect("an id")).2 {
                InFile::Same => file.push((*depth, *id, text)),
                InFile::Edited => file.push((*depth, *id, "F")),
                InFile::Deleted | InFile::Waits => {}
            }
        }
        fit(&mut file);
        for (from, to, depth) in &case.moves {
            if file.is_empty() {
                break;
            }
            let from = from % file.len();
            let top = file[from].0;
            let below = file[from + 1..].iter().take_while(|l| l.0 > top).count();
            let section: Vec<Line> = file.drain(from..=from + below).collect();
            let to = to % (file.len() + 1);
            let section = section.into_iter().map(|l| (l.0 - top + depth, l.1, l.2));
            file.splice(to..to, section);
            fit(&mut file);
        }
        for ((to, depth), id) in case.new.iter().zip(NEW) {
            file.insert(to % (file.len() + 1), (*depth, Some(id), "N"));
            fit(&mut file);
        }
        let is_page = |b: &StoredBlock| {
            let at = ENTRIES
                .iter()
                .position(|e| EntityUri::block(e) == b.block.id);
            at.is_some_and(|at| case.entries[at].1 == InHolon::Page)
        };
        let (pages, store): (Vec<_>, Vec<_>) = all.iter().cloned().partition(is_page);
        let below: Vec<PageBelow> = pages
            .into_iter()
            .map(|b| PageBelow {
                page: b.block.id,
                place: b.place,
            })
            .collect();
        let (base, file) = (
            parsed(&page, &base_lines).blocks,
            parsed(&page, &file).blocks,
        );
        let lines = case.entries.iter().zip(ENTRIES);
        let lines: BTreeMap<LineId, LineNow> = lines
            .filter_map(|((_, in_holon, _), id)| {
                let now = match in_holon {
                    InHolon::Deleted => LineNow::Deleted,
                    InHolon::NotLoaded => LineNow::NotLoaded,
                    InHolon::Same | InHolon::Edited | InHolon::New | InHolon::Page => return None,
                };
                Some((EntityUri::block(id), now))
            })
            .collect();
        let shown = |id: &LineId| store.iter().find(|b| b.block.id == *id).cloned();
        let (file, whole) = (Side::new(&file), Side::new(&store));
        let mut marks = crate::moves::Marks::new();
        for (b, (_, in_holon, in_file)) in base_lines.iter().map(|(_, id, _)| {
            let id = id.expect("an id");
            (EntityUri::block(id), entry(id))
        }) {
            // A deleted line waits for each one below it (`moves::fates`).
            let above = std::iter::successors(whole.parent(&b), |up| whole.parent(up));
            let mut above = above.take_while(|up| **up != page);
            let lives = |up: &LineId| file.has(up) || marks.contains_key(up);
            if in_file == InFile::Waits && in_store(in_holon) && above.all(lives) {
                let was = Some(Box::new(whole.by_id[&b].clone()));
                marks.insert(
                    b,
                    LineMark::Waits {
                        was,
                        left: None,
                        with_file: false,
                        original: None,
                    },
                );
            }
        }
        let seen = crate::moves::without_waiting(&store, &file, &marks);
        let base = crate::moves::without(&Side::new(&base), &marks.keys().collect());
        let (base, side) = (Side::new(&base), Side::new(&seen));
        let comes_off =
            |id: &LineId| file.has(id) && whole.parent(id).is_some_and(|up| !side.has(up));
        let mut meaning = meaning(
            &file,
            Some(&base),
            None,
            Some(&side),
            &lines,
            &below,
            &Rules {
                page_saved_later: false,
                back: &BTreeSet::new(),
                chosen_later: &BTreeMap::new(),
                deletes: true,
                deleted_from: Some(&base),
                keep_replaced: false,
                copied_from: None,
                before_write: None,
                brought: None,
                old_in_doubt: false,
                stays: &|_| false,
                now: WallTime(0),
                slot: false,
                store_stands: false,
                brought_back: false,
                tried_before: false,
                by_text: &BTreeMap::new(),
                shown: &shown,
                shown_alone: &shown,
                in_slots: &|_| Vec::new(),
                is_layout: &|_| false,
                without_page_id: &|_, value| Some(value.clone()),
                comes_off: &comes_off,
                merge: &NoMerge,
            },
        );
        if seen.len() < store.len() {
            let Meaning {
                writes, expects, ..
            } = &mut meaning;
            crate::decide::on_the_whole_page(&store, &below, writes, expects);
        }
        let says = format!("{case:?}\n{:#?}", meaning.writes);

        let before = Model::of(&all[1..]);
        let page_of = |id: &LineId| below.iter().find(|p| p.page == *id);
        let (mut moved, mut now) = (before.clone(), before.clone());
        let (mut deleted, mut moved_pages) = (Vec::new(), Vec::new());
        for write in &meaning.writes {
            match write {
                BlockWrite::SetField { block, .. } => assert!(page_of(block).is_none(), "{says}"),
                BlockWrite::Create { block, .. } => {
                    moved.put(&block.block.id, &block.place);
                    now.put(&block.block.id, &block.place);
                }
                BlockWrite::Move { block, place } => {
                    now.take(block);
                    now.put(block, place);
                    if page_of(block).is_some() {
                        moved_pages.push(block.clone());
                    } else {
                        moved.take(block);
                        moved.put(block, place);
                    }
                }
                BlockWrite::Delete(id) => {
                    let section = now.section(id);
                    assert!(section.iter().all(|l| page_of(l).is_none()), "{says}");
                    now.take(id);
                    section.iter().for_each(|l| drop(now.0.remove(l)));
                    deleted.push(id.clone());
                }
            }
        }
        let unchanged = |id: &LineId| {
            page_of(id).is_some()
                || !file.has(id)
                    && base.by_id.get(id).is_some_and(|b| {
                        let s = side.by_id[id];
                        b.block.content == s.block.content && b.place.parent == s.place.parent
                    })
        };
        let gone: BTreeSet<LineId> = side
            .lines()
            .map(|b| b.block.id.clone())
            .filter(|id| moved.section(id).iter().all(unchanged))
            .collect();
        let none = BTreeSet::new();
        assert_eq!(
            now.without(&page, &none),
            moved.without(&page, &gone),
            "{says}"
        );
        let must_move: BTreeSet<&LineId> = below
            .iter()
            .filter(|p| gone.contains(&p.place.parent))
            .map(|p| &p.page)
            .collect();
        assert_eq!(moved_pages.len(), must_move.len(), "{says}");
        assert!(moved_pages.iter().all(|p| must_move.contains(p)), "{says}");
        for write in &meaning.writes {
            if let BlockWrite::Move { place, .. } = write {
                let beside_gone = place.after.as_ref().is_some_and(|a| gone.contains(a));
                assert!(!beside_gone && !gone.contains(&place.parent), "{says}");
            }
        }
        let mut expected = Vec::new();
        for expect in &meaning.expects {
            let Expect::Subtree { blocks, pages } = expect else {
                continue;
            };
            let section = before.section(&blocks[0].block.id);
            let of_section: Vec<&StoredBlock> = store
                .iter()
                .filter(|b| section.contains(&b.block.id))
                .collect();
            assert_eq!(blocks.iter().collect::<Vec<_>>(), of_section, "{says}");
            let pages_of: Vec<&PageBelow> =
                below.iter().filter(|p| section.contains(&p.page)).collect();
            assert_eq!(pages.iter().collect::<Vec<_>>(), pages_of, "{says}");
            expected.extend(blocks.iter().map(|b| b.block.id.clone()));
        }
        let expected_once: BTreeSet<LineId> = expected.iter().cloned().collect();
        assert_eq!(expected_once.len(), expected.len(), "{says}");
        assert!(gone.is_subset(&expected_once), "{says}");
        moved_pages
    }

    proptest! {
        #![proptest_config(ProptestConfig::with_cases(4096))]
        #[test]
        fn a_page_below_a_deleted_line_stands_at_the_place_of_the_line(case in with_pages()) {
            pages_below_deleted_lines_stay(&case);
        }
    }

    // The fixed inputs of the property above.
    #[test]
    fn the_known_cases_of_a_page_below_a_deleted_line() {
        use InFile::Deleted;
        let line = |depth, in_file| (depth, InHolon::Same, in_file);
        let page = |depth| (depth, InHolon::Page, InFile::Same);
        let cases = [
            // Two pages below the line, and one two lines deep.
            (
                vec![
                    line(0, InFile::Same),
                    line(0, Deleted),
                    page(1),
                    line(1, Deleted),
                    page(2),
                    page(1),
                    line(0, InFile::Same),
                ],
                vec![],
                vec!["l2", "l4", "l5"],
            ),
            // The line that goes stands where the line above it goes to.
            (
                vec![
                    (0, InHolon::Same, InFile::Same),
                    (0, InHolon::Same, InFile::Same),
                    line(0, Deleted),
                    (1, InHolon::Deleted, InFile::Same),
                ],
                vec![(1, 2, 0)],
                vec![],
            ),
            (
                vec![
                    line(0, InFile::Same),
                    line(0, InFile::Same),
                    page(0),
                    line(0, Deleted),
                ],
                vec![(0, 1, 0)],
                vec![],
            ),
            (
                vec![
                    line(0, InFile::Same),
                    line(0, InFile::Same),
                    (1, InHolon::Deleted, InFile::Same),
                    line(0, Deleted),
                    line(1, InFile::Same),
                ],
                vec![(4, 1, 0)],
                vec![],
            ),
            // The deleted line stands behind a page.
            (vec![page(0), line(0, Deleted)], vec![], vec![]),
            // The line is cut and pasted in the file.
            (
                vec![line(0, InFile::Same), page(1), line(0, InFile::Same)],
                vec![(0, 1, 0)],
                vec![],
            ),
            // Two deleted lines beside each other, at the top of the page.
            (
                vec![
                    line(0, Deleted),
                    page(1),
                    line(0, Deleted),
                    page(1),
                    page(1),
                ],
                vec![],
                vec!["l1", "l3", "l4"],
            ),
            // The line before the deleted one moves to the end of the file.
            (
                vec![
                    line(0, InFile::Same),
                    line(0, Deleted),
                    page(1),
                    line(0, InFile::Same),
                ],
                vec![(0, 1, 0)],
                vec!["l2"],
            ),
            // The line that moves stood two lines before the deleted one.
            (
                vec![
                    (0, InHolon::Edited, InFile::Same),
                    line(0, InFile::Same),
                    line(0, Deleted),
                    page(1),
                ],
                vec![(2, 3, 0)],
                vec!["l3"],
            ),
            // Holon changed a line below the deleted one.
            (
                vec![
                    line(0, Deleted),
                    page(1),
                    (1, InHolon::Edited, Deleted),
                    page(2),
                ],
                vec![],
                vec![],
            ),
            // The line before the deleted one waits for another file.
            (
                vec![
                    line(0, InFile::Same),
                    line(0, InFile::Waits),
                    page(1),
                    line(0, Deleted),
                    page(1),
                    line(0, InFile::Same),
                ],
                vec![],
                vec!["l4"],
            ),
            // The deleted line stands behind a page that is behind one that
            // moves, and a line of the page waits.
            (
                vec![
                    line(0, InFile::Same),
                    page(0),
                    line(0, Deleted),
                    page(1),
                    line(0, InFile::Same),
                    line(0, InFile::Waits),
                ],
                vec![(0, 1, 0)],
                vec!["l3"],
            ),
            // A line moves out of a deleted section, with the page below it.
            (
                vec![line(0, Deleted), page(1), line(1, InFile::Same), page(2)],
                vec![(0, 0, 0)],
                vec!["l1"],
            ),
        ];
        for (entries, moves, moved) in cases {
            let case = WithPages {
                entries,
                moves,
                new: Vec::new(),
            };
            let moved: Vec<LineId> = moved.into_iter().map(EntityUri::block).collect();
            assert_eq!(pages_below_deleted_lines_stay(&case), moved, "{case:?}");
        }
        // A line moves past others, and the last line of the page goes.
        let past_others = [
            WithPages {
                entries: vec![
                    (0, InHolon::Edited, InFile::Same),
                    (1, InHolon::Page, InFile::Same),
                    (1, InHolon::Page, InFile::Deleted),
                    (0, InHolon::Same, InFile::Same),
                    (1, InHolon::Page, InFile::Edited),
                    (0, InHolon::Same, InFile::Deleted),
                ],
                moves: vec![(7, 0, 0), (9, 5, 0)],
                new: vec![(5, 3)],
            },
            WithPages {
                entries: vec![
                    (0, InHolon::Page, InFile::Deleted),
                    (0, InHolon::Same, InFile::Deleted),
                    (0, InHolon::Same, InFile::Same),
                    (1, InHolon::Page, InFile::Deleted),
                    (1, InHolon::New, InFile::Deleted),
                    (0, InHolon::Page, InFile::Deleted),
                    (0, InHolon::New, InFile::Same),
                    (1, InHolon::Page, InFile::Same),
                    (0, InHolon::Same, InFile::Same),
                ],
                moves: vec![(9, 7, 0), (7, 4, 0)],
                new: vec![(4, 1), (9, 3)],
            },
            WithPages {
                entries: vec![
                    (0, InHolon::Page, InFile::Edited),
                    (0, InHolon::Edited, InFile::Edited),
                    (1, InHolon::Edited, InFile::Same),
                    (0, InHolon::Edited, InFile::Same),
                    (1, InHolon::Page, InFile::Deleted),
                    (1, InHolon::Same, InFile::Edited),
                    (0, InHolon::Same, InFile::Deleted),
                    (1, InHolon::Same, InFile::Deleted),
                ],
                moves: vec![(4, 8, 0), (9, 9, 3)],
                new: vec![(1, 2)],
            },
            WithPages {
                entries: vec![
                    (0, InHolon::Same, InFile::Same),
                    (1, InHolon::Same, InFile::Same),
                    (0, InHolon::Same, InFile::Same),
                    (0, InHolon::Same, InFile::Same),
                    (0, InHolon::Same, InFile::Deleted),
                ],
                moves: vec![(3, 0, 0)],
                new: vec![],
            },
        ];
        for case in &past_others {
            pages_below_deleted_lines_stay(case);
        }
    }

    // Fixed inputs: the size makes the case, not the drawn values.
    #[test]
    fn all_deleted_lines_together_take_one_walk_of_the_page() {
        const LINES: usize = 2_000;
        let page = EntityUri::block("page");
        for (depth, in_holon) in [(1, "A"), (200, "A"), (200, "H")] {
            let ids: Vec<(String, String)> = (0..LINES)
                .map(|i| (format!("l{i}"), format!("q{i}")))
                .collect();
            let text = |text: &'static str| -> Vec<StoredBlock> {
                let lines = ids.iter().enumerate();
                let lines: Vec<_> = lines
                    .map(|(i, (id, _))| (i % depth, Some(id.as_str()), text))
                    .collect();
                parsed(&page, &lines).blocks
            };
            let (base, mut store) = (text("A"), text(in_holon));
            // The page is the first block below its line.
            let below: Vec<PageBelow> = ids
                .iter()
                .map(|(id, page)| PageBelow {
                    page: EntityUri::block(page),
                    place: Place {
                        parent: EntityUri::block(id),
                        after: None,
                    },
                })
                .collect();
            for (i, (_, page)) in ids.iter().enumerate() {
                if let Some(first) = store.get_mut(i + 2).filter(|_| (i + 1) % depth != 0) {
                    first.place.after = Some(EntityUri::block(page));
                }
            }
            let (file, base, side) = (Side::new(&base[..1]), Side::new(&base), Side::new(&store));
            let shown = |id: &LineId| side.by_id.get(id).map(|b| (*b).clone());
            VISITED.set(0);
            let meaning = meaning(
                &file,
                Some(&base),
                None,
                Some(&side),
                &BTreeMap::new(),
                &below,
                &Rules {
                    page_saved_later: false,
                    back: &BTreeSet::new(),
                    chosen_later: &BTreeMap::new(),
                    deletes: true,
                    deleted_from: Some(&base),
                    keep_replaced: false,
                    copied_from: None,
                    before_write: None,
                    brought: None,
                    old_in_doubt: false,
                    stays: &|_| false,
                    now: WallTime(0),
                    slot: false,
                    store_stands: false,
                    brought_back: false,
                    tried_before: false,
                    by_text: &BTreeMap::new(),
                    shown: &shown,
                    shown_alone: &shown,
                    in_slots: &|_| Vec::new(),
                    is_layout: &|_| false,
                    without_page_id: &|_, value| Some(value.clone()),
                    comes_off: &|_| false,
                    merge: &NoMerge,
                },
            );
            let gone = in_holon == "A";
            let writes = if gone { LINES + LINES / depth } else { 0 };
            assert_eq!(meaning.writes.len(), writes);
            let visited = VISITED.get();
            assert!(
                (LINES..=10 * LINES).contains(&visited),
                "depth {depth}, {in_holon}: {visited} looks at {LINES} lines"
            );
        }
    }

    // All cases, not drawn ones: only which of the three texts are equal
    // counts.
    #[test]
    fn a_line_of_a_document_that_is_not_loaded_stays_in_the_file() {
        let page = EntityUri::block("page");
        let texts = ["1", "2", "3"];
        let or_none = || texts.into_iter().map(Some).chain([None]);
        let olds = or_none().flat_map(|base| or_none().map(move |old| (base, old)));
        for ((base, old), now) in olds.flat_map(|o| texts.map(|now| (o, now))) {
            let blocks = |text: Option<&str>| {
                let line = text.map(|text| (0, Some("l"), text));
                parsed(&page, line.as_slice()).blocks
            };
            let [file, base_text, old_text, store] = [Some(now), base, old, None].map(blocks);
            let [file, base_text, old_text, store] =
                [&file, &base_text, &old_text, &store].map(|b| Side::new(b));
            let meaning = meaning(
                &file,
                Some(&base_text),
                Some(&old_text),
                Some(&store),
                &BTreeMap::from([(EntityUri::block("l"), LineNow::NotLoaded)]),
                &[],
                &Rules {
                    page_saved_later: false,
                    back: &BTreeSet::new(),
                    chosen_later: &BTreeMap::new(),
                    deletes: true,
                    deleted_from: Some(&base_text),
                    keep_replaced: false,
                    copied_from: None,
                    before_write: Some(&old_text),
                    brought: None,
                    old_in_doubt: false,
                    stays: &|_| false,
                    now: WallTime(0),
                    slot: false,
                    store_stands: false,
                    brought_back: false,
                    tried_before: false,
                    by_text: &BTreeMap::new(),
                    shown: &|_| None,
                    shown_alone: &|_| None,
                    in_slots: &|_| Vec::new(),
                    is_layout: &|_| false,
                    without_page_id: &|_, value| Some(value.clone()),
                    comes_off: &|_| false,
                    merge: &NoMerge,
                },
            );
            let case = format!("base {base:?}, old {old:?}, file {now:?}");
            assert_eq!(meaning.writes, [], "{case}");
            assert_eq!(meaning.expects, [], "{case}");
            assert!(meaning.notes.is_empty(), "{case}: {:?}", meaning.notes);
            let edited = ![base, old].contains(&Some(now));
            assert_eq!(meaning.file_loses, edited, "{case}");
        }
    }
}
