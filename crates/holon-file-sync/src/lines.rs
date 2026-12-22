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

/// The page of a file whose own text names no page.
pub(crate) fn page_of_file(file: &FileKey) -> PageId {
    EntityUri::block(&format!("page-{}", short_hash(file.as_str())))
}

fn short_hash(text: &str) -> String {
    blake3::hash(text.as_bytes()).to_hex()[..32].to_string()
}

/// The blocks of a parsed text with their lasting ids: the page id of the
/// record, the ids that earlier reads gave, and new ones made from the file,
/// the text and the place of the line.
#[derive(Default)]
pub(crate) struct WithIds {
    pub blocks: Vec<StoredBlock>,
    /// The ids that the text does not hold yet.
    pub new_ids: Vec<NewId>,
    /// Each id that was looked up in the store for a new line.
    pub asked: Vec<LineId>,
    /// The ids of equal lines that lines without an id took.
    pub taken: BTreeSet<LineId>,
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
/// line then. `found`: the lines that were found by their text.
fn exchange<'a>(
    blocks: &[StoredBlock],
    known: &Known<'a>,
    found: &BTreeSet<LineId>,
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
        let lines: Vec<(usize, LineId)> = (own.iter())
            .filter(|(_, id)| found.contains(*id))
            .map(|(at, id)| (*at, id.clone()))
            .collect();
        let line_of: BTreeMap<&LineId, usize> = lines.iter().map(|(at, id)| (id, *at)).collect();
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
                if goes && stands(b, unchanged) {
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
            if let Some((other, line)) = free.get_mut(&word).and_then(VecDeque::pop_front) {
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
fn second_id(written: &LineId, n: usize) -> LineId {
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
    let written = &block(first).id;
    let text = |at: usize| TextHash::of(&block(at).content);
    let is_second = |ids: &[NewId], n: usize, at: usize| {
        ids.iter()
            .any(|k| k.place == second_id(written, n) && k.text == text(at))
    };
    let given = |(n, at): (usize, &usize)| is_second(known.given, n, *at);
    if lines.iter().enumerate().any(given)
        && let Some(n) = (0..lines.len()).find(|n| !given((*n, &lines[*n])))
    {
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

/// The blocks with each id one time, and the ids of the second lines: a line
/// with the id of another one, or of its page, gets an id from its place.
/// The parent and the neighbour of a line are lines here, not written ids.
fn apart(
    parsed: &Parsed,
    page: &PageId,
    known: &Known<'_>,
) -> (Vec<StoredBlock>, BTreeSet<LineId>) {
    let mut blocks = parsed.blocks.clone();
    let mut seconds = BTreeSet::new();
    // The lines with one written id so far, the last line below each line, and
    // the line before the next one with the lines above it.
    let mut lines: BTreeMap<&LineId, Vec<usize>> = BTreeMap::new();
    let mut last: BTreeMap<usize, usize> = BTreeMap::new();
    let mut open = vec![0];
    lines.insert(&parsed.blocks[0].block.id, vec![0]);
    lines.entry(page).or_insert_with(|| vec![0]);
    // The parent and the neighbour of each line.
    let mut stands: Vec<Option<(usize, Option<usize>)>> = vec![None; blocks.len()];
    for (at, b) in parsed.blocks.iter().enumerate().skip(1) {
        let written = |at: usize| &parsed.blocks[at].block.id;
        let Place { parent, after } = &b.place;
        if let Some(parents) = lines.get(parent) {
            let mut above = open.iter().rev().filter(|p| parents.contains(p));
            let is_after = |p: &&usize| last.get(*p).map(|n| written(*n)) == after.as_ref();
            // An `after` that no line above has: the nearest one.
            let below = above
                .clone()
                .find(is_after)
                .or_else(|| above.next())
                .or(parents.last());
            let below = planted_faults::fault!(
                "holon-file-sync::a-line-below-a-second-line-stands-below-the-first-one",
                *below.expect("each id here has a line"),
                parents[0]
            );
            open.truncate(open.iter().position(|p| *p == below).map_or(1, |p| p + 1));
            let neighbour = after.as_ref().and_then(|after| {
                let neighbour = last.get(&below).filter(|n| written(**n) == after);
                neighbour.or_else(|| lines.get(after)?.last()).copied()
            });
            stands[at] = Some((below, neighbour));
            last.insert(below, at);
        }
        lines.entry(&b.block.id).or_default().push(at);
        open.push(at);
    }
    let parents: Vec<usize> = stands
        .iter()
        .map(|s| s.map_or(0, |(parent, _)| parent))
        .collect();
    let mut depths = vec![0; blocks.len()];
    for at in 1..blocks.len() {
        depths[at] = depths[parents[at]] + 1;
    }
    let holders = holders(parsed, &lines, &parents, &depths, known);
    for (at, b) in parsed.blocks.iter().enumerate().skip(1) {
        if let Some((parent, neighbour)) = stands[at] {
            let parent = blocks[parent].block.id.clone();
            let after = neighbour.map(|n| blocks[n].block.id.clone());
            blocks[at].block.parent_id = parent.clone();
            blocks[at].place = Place { parent, after };
        }
        let id = &b.block.id;
        let holder = planted_faults::fault!(
            "holon-file-sync::the-first-line-with-an-id-always-holds-it",
            holders[id],
            lines[id][0]
        );
        if at != holder {
            let n = lines[id]
                .iter()
                .position(|same| *same == at)
                .expect("the line is in it");
            let id = second_id(id, n);
            blocks[at].block.id = id.clone();
            seconds.insert(id);
        }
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
    let (blocks, seconds) = apart(parsed, page, known);
    let page_place = blocks[0].block.id.clone();
    let mut ids: BTreeMap<EntityUri, EntityUri> = BTreeMap::new();
    ids.insert(page_place, page.clone());
    let mut new_ids = Vec::new();
    let mut asked = Vec::new();
    let mut taken = BTreeSet::new();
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
    let mut find_seconds =
        |by_number: bool, own: &mut BTreeMap<usize, EntityUri>, used: &mut BTreeSet<EntityUri>| {
            let mut seconds_of: BTreeMap<&LineId, Vec<(usize, &StoredBlock)>> = BTreeMap::new();
            for (at, b) in blocks
                .iter()
                .enumerate()
                .filter(|(at, b)| is_second(b) && !own.contains_key(at))
            {
                seconds_of
                    .entry(&parsed.blocks[at].block.id)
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
            last_text,
            false
        );
        let held = |at: usize, line| {
            own.get(&at)
                .or_else(|| has_id(line).then_some(&line.block.id))
        };
        // The store says nothing about a second line, which stands for itself.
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
        let found = ids.iter().cloned().collect();
        ids.extend(planted_faults::fault!(
            "holon-file-sync::a-line-without-an-id-is-the-first-of-its-equal-lines",
            exchange(&blocks, known, &found, &mut own, &mut used),
            Vec::new()
        ));
        asked.extend(ids.iter().cloned());
        taken.extend(ids);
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
        if has_id(stored) {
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
        new_ids.push(NewId {
            place: place.clone(),
            id: id.clone(),
            text,
        });
        ids.insert(place.clone(), id);
    }
    let map = |id: &EntityUri| ids.get(id).cloned().unwrap_or_else(|| id.clone());
    let blocks = blocks
        .iter()
        .map(|stored| {
            let mut block = stored.block.clone();
            block.id = map(&block.id);
            block.parent_id = map(&block.parent_id);
            StoredBlock {
                block,
                place: Place {
                    parent: map(&stored.place.parent),
                    after: stored.place.after.as_ref().map(map),
                },
            }
        })
        .collect();
    WithIds {
        blocks,
        new_ids,
        asked,
        taken,
    }
}

/// One side of a page: its blocks by id, the page first.
pub(crate) struct Side<'a> {
    pub order: Vec<&'a StoredBlock>,
    pub by_id: BTreeMap<&'a LineId, &'a StoredBlock>,
}

impl<'a> Side<'a> {
    pub fn new(blocks: &'a [StoredBlock]) -> Self {
        Self {
            order: blocks.iter().collect(),
            by_id: blocks.iter().map(|b| (&b.block.id, b)).collect(),
        }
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

    /// Parent and the nearest sibling before it that `common` holds, so that a
    /// new or deleted neighbour does not count as a move.
    fn places(&self, common: &dyn Fn(&LineId) -> bool) -> BTreeMap<LineId, Place> {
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

fn lists_and_flags(block: &holon_api::block::Block) -> [(String, Value); 6] {
    let uris = |list: &[EntityUri]| {
        Value::Array(list.iter().map(|u| Value::String(u.to_string())).collect())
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
    /// The text of the page before an open write.
    pub before_write: Option<&'a Side<'a>>,
    /// An old value in the page can be a new one of the user: the file text
    /// goes to a kept copy.
    pub old_in_doubt: bool,
    /// The base is the old text of a slot. The page is newer: a line of the
    /// base that the store does not hold was deleted since.
    pub slot: bool,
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
    /// The line of the store as the file would show it now. `None`: the page
    /// cannot be rendered, or its text lacks the line.
    pub shown: &'a dyn Fn(&LineId) -> Option<StoredBlock>,
    /// As `shown`, but another line that cannot be rendered does not hide this
    /// one.
    pub shown_alone: &'a dyn Fn(&LineId) -> Option<StoredBlock>,
    /// The line in the text of each other slot of the page that was taken in
    /// already.
    pub in_slots: &'a dyn Fn(&LineId) -> Vec<InSlot>,
    /// See `Format::is_layout`.
    pub is_layout: &'a dyn Fn(&str) -> bool,
    pub merge: &'a dyn Merge,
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
    /// A value of the store was replaced: the store text goes to a kept copy.
    pub store_loses: bool,
    pub notes: Vec<LineNote>,
    /// The lines that the user edited, moved, extended or deleted in the file
    /// since the base. A note about one of them ends.
    pub touched: BTreeSet<LineId>,
}

/// The page as it stands after the earlier writes of one change.
struct Tree<'a> {
    page: &'a LineId,
    parent: BTreeMap<LineId, LineId>,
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

    /// `id` and every line below it.
    fn below<'s>(&'s self, id: &'s LineId) -> BTreeSet<&'s LineId> {
        let mut out = BTreeSet::from([id]);
        loop {
            let more: Vec<&LineId> = self
                .parent
                .iter()
                .filter(|(c, p)| out.contains(p) && !out.contains(c))
                .map(|(c, _)| c)
                .collect();
            if more.is_empty() {
                return out;
            }
            out.extend(more);
        }
    }
}

/// The parent in the file if it lives, else its nearest ancestor that lives;
/// after the nearest earlier line of the file that stands below that parent.
fn place_for(
    f: &StoredBlock,
    file: &Side<'_>,
    tree: &Tree<'_>,
    last: &BTreeMap<LineId, LineId>,
) -> Place {
    let mut parent = &f.place.parent;
    while !tree.lives(parent) {
        parent = file
            .by_id
            .get(parent)
            .map_or(tree.page, |b| &b.place.parent);
    }
    Place {
        parent: parent.clone(),
        after: last.get(parent).cloned(),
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
    let new_page;
    let store = match store {
        Some(store) => store,
        None => {
            let page = file.order[0];
            out.expects.push(Expect::Absent(page.block.id.clone()));
            out.writes.push(create(page, &page.place));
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
    };
    let mut last: BTreeMap<LineId, LineId> = BTreeMap::new();
    let in_both_fb = |id: &LineId| file.has(id) && base.is_some_and(|b| b.has(id));
    let in_both_fo = |id: &LineId| file.has(id) && old.is_some_and(|o| o.has(id));
    let in_both_sb = |id: &LineId| store.has(id) && base.is_some_and(|b| b.has(id));
    let file_places = file.places(&in_both_fb);
    let file_places_o = file.places(&in_both_fo);
    let file_vs_store = file.places(&|id: &LineId| file.has(id) && store.has(id));
    let store_places = store.places(&in_both_sb);
    let store_vs_file = store.places(&|id: &LineId| file.has(id) && store.has(id));
    let base_places_f = base.map(|b| b.places(&in_both_fb));
    let old_places_f = old.map(|o| o.places(&in_both_fo));
    let base_places_s = base.map(|b| b.places(&in_both_sb));

    for f in &file.order {
        let id = &f.block.id;
        let b = base.and_then(|b| b.by_id.get(id).copied());
        let o = old.and_then(|o| o.by_id.get(id).copied());
        match b {
            Some(b) if fields(&b.block) != fields(&f.block) => {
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
            if absent_in_store(f, [b, o], lines, rules, &mut out) {
                let place = place_for(f, file, &tree, &last);
                out.expects.push(Expect::Absent(id.clone()));
                out.writes.push(create(f, &place));
                tree.parent.insert(id.clone(), place.parent.clone());
                last.insert(place.parent, id.clone());
            }
            continue;
        };
        values(f, b, o, s, rules, &mut out);
        if id == page {
            continue;
        }
        let file_moved = match (&base_places_f, b) {
            (Some(bp), Some(_)) => {
                file_places.get(id) != bp.get(id)
                    && old_places_f
                        .as_ref()
                        .is_none_or(|op| o.is_none() || file_places_o.get(id) != op.get(id))
            }
            _ => file_vs_store.get(id) != store_vs_file.get(id),
        };
        let store_moved = match (&base_places_s, b) {
            (Some(bp), Some(_)) => store_places.get(id) != bp.get(id),
            _ => false,
        };
        if file_moved && b.is_some() {
            out.touched.insert(id.clone());
        }
        if planted_faults::fault!(
            "holon-file-sync::a-slot-without-an-old-text-moves-lines-of-holon",
            rules.store_stands,
            false
        ) {
            out.file_loses |= file_moved;
        } else if file_moved && file_vs_store.get(id) != store_vs_file.get(id) {
            let place = place_for(f, file, &tree, &last);
            if store_moved || tree.within(&place.parent, id) {
                out.notes.push(LineNote::Overruled {
                    line: id.clone(),
                    what: Overruled::Place,
                });
            } else if place != s.place {
                out.expects.push(Expect::Place {
                    block: id.clone(),
                    place: s.place.clone(),
                });
                out.writes.push(BlockWrite::Move {
                    block: id.clone(),
                    place: place.clone(),
                });
                tree.parent.insert(id.clone(), place.parent);
            }
        }
        last.insert(tree.parent[id].clone(), id.clone());
    }

    let Some(base) = rules.deleted_from else {
        return out;
    };
    // Without a deletion a missing line puts nothing back either.
    if !rules.deletes {
        return out;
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
    let mut gone: BTreeSet<&LineId> = BTreeSet::new();
    for b in base.lines() {
        let id = &b.block.id;
        if file.has(id) || !store.has(id) {
            continue;
        }
        // What stands below the line after the moves of this change decides.
        let section = tree.below(id);
        let was_not_reached = |l: &&LineId| {
            not_reached.contains(*l)
                && !file.has(l)
                && planted_faults::fault!(
                    "holon-file-sync::a-line-goes-with-the-lines-below-it-that-a-stopped-write-did-not-reach",
                    true,
                    *l == id
                )
        };
        if before_write.is_some_and(|text| !text.has(id)) || section.iter().any(was_not_reached) {
            continue;
        }
        if section.into_iter().all(&unchanged) {
            gone.insert(id);
            out.touched.insert(id.clone());
        } else {
            out.notes.push(LineNote::PutBack {
                line: id.clone(),
                seen: TextHash::of(&store.by_id[id].block.content),
            });
        }
    }
    for id in &gone {
        if gone.contains(&tree.parent[*id]) {
            continue;
        }
        let blocks = subtree(store, id);
        if below
            .iter()
            .any(|p| blocks.iter().any(|b| b.block.id == p.place.parent))
        {
            todo!("r2: a page below a deleted line")
        }
        out.expects.push(Expect::Subtree {
            blocks,
            pages: Vec::new(),
        });
        out.writes.push(BlockWrite::Delete((*id).clone()));
    }
    out
}

/// `true`: the line is made in the store. `bases`: its value in the base and
/// in the text before an open write.
fn absent_in_store(
    f: &StoredBlock,
    bases: [Option<&StoredBlock>; 2],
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
                && bases
                    .into_iter()
                    .flatten()
                    .any(|b| fields(&b.block) == fields(&f.block))
            {
                out.file_loses |= rules.old_in_doubt && bases[0].is_none();
                return false;
            }
            life();
            true
        }
        Some(LineNow::NotReachable(s)) => {
            // The line stays in the file; an edit of it cannot land.
            out.file_loses |= !same_values(&f.block, &s.block)
                && !bases
                    .into_iter()
                    .flatten()
                    .any(|b| fields(&b.block) == fields(&f.block));
            false
        }
        Some(LineNow::Elsewhere { .. }) => {
            todo!("r2: a line of this file lives on another page")
        }
        Some(LineNow::NotLoaded) => todo!("r3: a line of a document that is not loaded"),
        Some(LineNow::Here(_)) => {
            panic!("the store view says {id} is on the page, and the page does not hold it")
        }
    }
}

fn create(b: &StoredBlock, place: &Place) -> BlockWrite {
    let mut block = b.block.clone();
    block.parent_id = place.parent.clone();
    BlockWrite::Create {
        block: Box::new(StoredBlock {
            block,
            place: place.clone(),
        }),
        moved_from: None,
    }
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
        if let Some(next) = out.get_mut(at)
            && next.place.parent == parent
            && next.place.after == after
        {
            next.place.after = Some(k.block.id.clone());
        }
        let mut k = k.clone();
        k.block.parent_id = parent.clone();
        k.place = Place { parent, after };
        out.insert(at, k);
    }
    out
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

fn subtree(side: &Side<'_>, id: &LineId) -> Vec<StoredBlock> {
    let mut below: BTreeSet<&LineId> = BTreeSet::from([id]);
    let mut out = Vec::new();
    for b in &side.order {
        if &b.block.id == id || below.contains(&b.place.parent) {
            below.insert(&b.block.id);
            out.push((*b).clone());
        }
    }
    out
}

fn count(text: &str, word: &str) -> usize {
    text.split_whitespace().filter(|w| *w == word).count()
}

/// The file lacks a word that the new text added over the old one.
fn lacks_added(file: &str, new: &str, old: Option<&Value>) -> bool {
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
/// each word that a side added must be in the merged text, and each word of the
/// merged text in one of the sides. A word is what stands between two blanks; a
/// line without blanks is one word.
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
    )
}

const TEXT: [&str; 5] = [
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
fn group_of<'a, 'k>(key: &'a &'k str, layout: &'a [&'k str]) -> &'a [&'k str] {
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
fn says_nothing(value: Option<&Value>) -> bool {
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

/// The file shows the whole value: only its type can differ.
fn shows_whole(shown: Option<&Value>, raw: Option<&Value>) -> bool {
    match (shown, raw) {
        (Some(Value::String(shown)), Some(raw)) => planted_faults::fault!(
            "holon-file-sync::a-date-that-the-file-shows-whole-counts-as-shown-in-part",
            raw.to_display_string() == *shown,
            matches!(raw, Value::String(raw) if raw == shown)
        ),
        _ => shown == raw,
    }
}

/// The values of one group. An empty list of marks is no marks.
fn group_values<'v>(group: &[&str], of: &'v BTreeMap<String, Value>) -> Vec<Option<&'v Value>> {
    group
        .iter()
        .map(|k| {
            of.get(*k)
                .filter(|v| *k != "marks" || !matches!(v, Value::String(m) if m == "[]"))
        })
        .collect()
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
    match merge.merge(bt, ft, st) {
        MergeEnd::Merged(text) => can_be_used(bt, ft, st, &text).then_some(text),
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
    let id = &f.block.id;
    let f_all = fields(&f.block);
    let raw_all = fields(&s.block);
    let shown_all = OnceCell::new();
    let b_all = b.or(o).map(|b| fields(&b.block));
    let o_all = o.map(|o| fields(&o.block));
    let layout: BTreeSet<&str> = [Some(&f_all), Some(&raw_all), b_all.as_ref()]
        .into_iter()
        .flatten()
        .flat_map(|side| side.keys().map(String::as_str))
        .filter(|key| (rules.is_layout)(key))
        .collect();
    let layout = Vec::from_iter(layout);
    let mut done: BTreeSet<&str> = BTreeSet::new();
    for key in f_all.keys().chain(raw_all.keys()).map(String::as_str) {
        if done.contains(key) {
            continue;
        }
        let group = group_of(&key, &layout);
        done.extend(group.iter().copied());
        let fv = group_values(group, &f_all);
        let raw = group_values(group, &raw_all);
        let ov = o_all.as_ref().map(|o| group_values(group, o));
        // The page can still show the values from before the open write.
        if fv == raw {
            continue;
        }
        let bv = b_all.as_ref().map(|b| group_values(group, b));
        if ov.as_ref() == Some(&fv) {
            out.file_loses |= rules.old_in_doubt && bv.as_ref() != Some(&fv);
            continue;
        }
        let bv = match (ov, bv) {
            (Some(ov), Some(bv)) if edits_old(group, &fv, &bv, &ov) => Some(ov),
            (_, bv) => bv,
        };
        let same_as_base = bv.as_ref() == Some(&fv);
        let brought_back = planted_faults::fault!(
            "holon-file-sync::a-value-brought-back-after-a-stop-goes-without-a-copy",
            rules.brought_back,
            false
        );
        if same_as_base && !brought_back {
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
                .map_or_else(|| raw_all.clone(), |s| fields(&s.block))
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
            continue;
        }
        let mut held = Vec::new();
        if bv.as_ref() != Some(&sv) {
            held = (rules.in_slots)(id);
            held.retain(|h| group_values(group, &fields(&h.line.block)) == sv);
        }
        let saved_later = held.iter().any(|h| h.saved_later);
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
            Some(bv) if sv == *bv || from_slot || gives_way => {
                fv.iter().map(|v| v.cloned()).collect()
            }
            Some(bv) => {
                let Some(text) = merged_text(group, bv, &fv, &sv, rules.merge) else {
                    out.file_loses = true;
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
                    !shows_whole(sv[*i], raw[*i]),
                    sv[*i].is_none()
                )
        });
        let replaces = changed.iter().any(|i| raw[*i].is_some());
        // Only the file changed this line since before the open write.
        let only_file = || {
            let before = rules.before_write.and_then(|o| o.by_id.get(id));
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
        out.store_loses |= hidden_goes
            || (replaces && (bv.is_none() || from_slot || (rules.keep_replaced && !only_file())));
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
}

/// A line of `text` has a value that this line has in none of the texts `kept`.
pub(crate) fn has_other_value(text: &[StoredBlock], kept: &[&[StoredBlock]]) -> bool {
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

fn field_of(key: &str) -> BlockWriteField {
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
pub(crate) mod tests {
    use holon_api::block::Block;

    use super::*;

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
                          merge: &dyn Merge| {
            let mut out = Meaning::default();
            let rules = Rules {
                deletes: true,
                deleted_from: None,
                keep_replaced: false,
                before_write: None,
                old_in_doubt: false,
                slot: false,
                store_stands: false,
                brought_back: false,
                tried_before: false,
                shown: &|_| Some(store.clone()),
                shown_alone: &|_| Some(store.clone()),
                in_slots: &|_| {
                    let slot = slot.map(|(line, saved_later)| InSlot {
                        line: line.clone(),
                        saved_later,
                    });
                    slot.into_iter().collect()
                },
                is_layout: &|_| false,
                merge,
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
            let out = meaning_of(&file, None, &store, Some((&store, true)), &NoMerge);
            let nothing = out.writes.is_empty() && !out.file_loses && !out.store_loses;
            assert!(nothing, "{file:?}, {store:?}: {:?}", out.writes);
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
                    keep_replaced: false,
                    before_write: None,
                    old_in_doubt: false,
                    slot: false,
                    store_stands: false,
                    brought_back: false,
                    tried_before: false,
                    shown: &|_| Some(old.clone()),
                    shown_alone: &|_| Some(old.clone()),
                    in_slots: &|_| Vec::new(),
                    is_layout: &|_| false,
                    merge: &NoMerge,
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
                        keep_replaced: true,
                        before_write: old_side.as_ref(),
                        old_in_doubt: false,
                        slot: false,
                        store_stands: false,
                        brought_back: false,
                        tried_before: false,
                        shown: &|_| Some(line(store)),
                        shown_alone: &|_| Some(line(store)),
                        in_slots: &|_| Vec::new(),
                        is_layout: &|_| false,
                        merge: &NoMerge,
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

    /// A text with these lines, each at its depth, with the places as a format
    /// writes them: by the ids of the text.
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
        // The lines above the next one, each with its last child.
        let mut above: Vec<(LineId, Option<LineId>)> = vec![(page.clone(), None)];
        for (at, (depth, id, text)) in lines.iter().enumerate() {
            let id = EntityUri::block(&id.map_or_else(|| format!("place-{at}"), str::to_string));
            if lines[at].1.is_none() {
                without_id.insert(id.clone());
            }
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
                // The written ids do not say which line is meant when two lines
                // with one id are open and their last lines have one id too.
                let last_below =
                    |p: usize, at: usize| (1..at).rev().find(|b| parents[b - 1] == p).map(written);
                let unclear = (1..=n).any(|at| {
                    let parent = parents[at - 1];
                    let up = |p: &usize| (*p > 0).then(|| parents[p - 1]);
                    std::iter::successors(Some(at - 1), up).any(|open| {
                        open != parent
                            && written(open) == written(parent)
                            && last_below(open, at) == last_below(parent, at)
                    })
                });
                if unclear {
                    continue;
                }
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
        let mut out = Meaning::default();
        let rules = Rules {
            deletes: true,
            deleted_from: None,
            keep_replaced: false,
            before_write: None,
            old_in_doubt: false,
            slot: false,
            store_stands: false,
            brought_back: false,
            tried_before: false,
            shown: &|_| Some(shown.clone()),
            shown_alone: &|_| Some(shown.clone()),
            in_slots: &|_| Vec::new(),
            is_layout: &|key| ["_form", "_places"].contains(&key),
            merge,
        };
        values(file, base, before, store, &rules, &mut out);
        out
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

    struct Gives<'a>(&'a str);
    impl Merge for Gives<'_> {
        fn merge(&self, _: &str, _: &str, _: &str) -> MergeEnd {
            MergeEnd::Merged(self.0.to_string())
        }
    }

    // Fixed cases: only the counts of one word in the three texts matter.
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
            let merged = format!("x {written}");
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

    // Fixed cases: only the counts of one word in the four texts matter.
    #[test]
    fn a_merged_text_stands_only_with_each_word_that_a_side_added() {
        let line = |text: &str| {
            let mut line = one_line(&[]);
            line.block.content = text.to_string();
            line
        };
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
        ] {
            let now = line(store);
            let out = decided(&line(file), Some(&line(base)), &now, &now, &Gives(merged));
            let writes = stands.then(|| BlockWrite::SetField {
                block: now.block.id.clone(),
                field: field_of("content"),
                value: Some(Value::String(merged.to_string())),
            });
            let case = format!("{base:?} {file:?} {store:?} {merged:?}");
            assert_eq!(out.writes, Vec::from_iter(writes), "{case}");
            assert_eq!(
                (out.file_loses, out.store_loses),
                (!stands, false),
                "{case}"
            );
        }
    }
}
