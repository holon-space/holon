//! What the persons did, over all page files. A token is a typed word or the
//! id of a line or a page; it tells where the persons want it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_file_sync::format::Merge;
use holon_file_sync::format::MergeEnd;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;
use holon_file_sync::record::Overruled;
use holon_file_sync::record::WhyNoFile;
use holon_file_sync::types::TextHash;

use super::super::format::NoMerge;
use super::super::format::OutlineLine;
use super::super::format::WordMerge;
use super::super::format::is_block_text;
use super::super::format::is_org;
use super::super::format::read_outline;
use super::super::oracle::word_list;
use super::super::oracle::words_in;
use super::folders;
use super::judge;
use super::judge::Seen;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Side {
    Outside,
    Holon,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Line {
    /// `None`: a new line of a file.
    pub id: Option<String>,
    pub depth: usize,
    pub text: String,
}

pub const BACK_UNSEEN: &str =
    "UNDOLINE1987: a line that Holon deleted is back in its file before a look saw it gone";

pub const BLOCK_OF_THE_LOST_STORE: &str = "only the lost store had a block";
pub const ACT_IN_AN_OLDER_TEXT: &str =
    "a person changes a file that came back with an older text of its page";
pub const TAKEN_OUT_BEFORE: &str =
    "a person took it out of the file before the file went, and the file is back without it";

/// The person brought the file back and copied a line of it: no line was cut.
pub const BACK_IN_ITS_FILE: &str =
    "two texts of a line stand that a person put back into its file and copied";

pub const CARRIED_OLD_WORD: &str = "a person carried a line with a word that Holon had replaced";
pub const REPLACED: &str =
    "one side carries a line with the word that the other side replaced in it";

/// What a step brings back and nobody wants, each with its reason.
type Unwanted = BTreeMap<String, &'static str>;

/// The id and the words.
fn names_of_line(line: &Line) -> Vec<String> {
    (line.id.iter().cloned())
        .chain(word_list(&line.text))
        .collect()
}

/// The lines of each page, by its id, of each second file of a page, by
/// [`copy_key`], and of each file without a page, by [`new_key`].
pub type View = BTreeMap<String, Vec<Line>>;

const COPY: &str = "copy:";

pub fn copy_key(path: &str) -> String {
    format!("{COPY}{path}")
}

const NEW: &str = "new:";

/// The key of a file that a person made and Holon has no page of yet.
pub fn new_key(path: &str) -> String {
    format!("{NEW}{path}")
}

pub fn is_page(key: &str) -> bool {
    !key.starts_with(COPY) && !key.starts_with(NEW)
}

/// A source block or an image: the text of the headline above it, and its own.
pub type PlacedBlock = (String, String);

/// In the order of their texts.
pub fn blocks_of(lines: &[Line]) -> Vec<PlacedBlock> {
    let blocks = lines.iter().enumerate();
    let blocks = blocks.filter(|(_, l)| is_block_text(&l.text));
    let mut blocks: Vec<PlacedBlock> = blocks
        .map(|(n, block)| {
            let above = lines[..n].iter().rfind(|l| l.depth < block.depth);
            let above = above.map_or(String::new(), |l| l.text.clone());
            (above, block.text.clone())
        })
        .collect();
    blocks.sort();
    blocks
}

/// `is` has each word of the headline `was`, and one more.
pub fn headline_grew(was: &str, is: &str) -> bool {
    let is = word_list(is);
    let was = word_list(was);
    !was.is_empty() && was.len() < is.len() && was.iter().all(|w| is.contains(w))
}

/// The id of a line and the place where it stands.
type Places = BTreeMap<String, Place>;

struct Place {
    page: String,
    text: String,
    /// From the page down to the parent.
    above: Vec<String>,
    /// The lines before it with the same parent, the nearest first.
    before: Vec<String>,
    /// Its number on the page.
    at: usize,
}

/// The line with these lines below it.
fn section(line: &str, text: &str, below: Vec<Line>) -> Vec<Line> {
    let top = Line {
        id: Some(line.into()),
        depth: 0,
        text: text.into(),
    };
    let below = below.into_iter().map(|l| Line {
        depth: l.depth + 1,
        ..l
    });
    std::iter::once(top).chain(below).collect()
}

/// The ids of the lines below `top`.
fn below(lines: &[Line], top: &str) -> BTreeSet<String> {
    let mut rest = lines.iter().skip_while(|l| l.id.as_deref() != Some(top));
    let depth = rest.next().map_or(0, |l| l.depth);
    rest.take_while(|l| l.depth > depth)
        .filter_map(|l| l.id.clone())
        .collect()
}

/// Lines without an id have no entry, but they count as parents.
fn places(view: &View) -> Places {
    let mut out = Places::new();
    for (page, lines) in view.iter().filter(|(key, _)| is_page(key)) {
        let mut above = vec![page.clone()];
        let mut children: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for (n, line) in lines.iter().enumerate() {
            above.truncate(line.depth + 1);
            let name = line.id.clone().unwrap_or(format!("{page} line {n}"));
            let siblings = children.entry(above[line.depth].clone()).or_default();
            if let Some(id) = &line.id {
                let place = Place {
                    page: page.clone(),
                    text: line.text.clone(),
                    above: above.clone(),
                    before: siblings.iter().rev().cloned().collect(),
                    at: n,
                };
                out.insert(id.clone(), place);
            }
            siblings.push(name.clone());
            above.push(name);
        }
    }
    out
}

/// The lines that got another text, with both texts. A line that Holon moves
/// stands in two files for a while, and the person can type into each of them.
fn typed_lines(old: &View, new: &View) -> BTreeMap<String, [String; 2]> {
    let [was, is] = [old, new].map(|view| {
        let texts = |of_a_page: bool| {
            let mut texts: BTreeMap<String, BTreeMap<&String, &String>> = BTreeMap::new();
            for (page, lines) in view.iter().filter(|(key, _)| is_page(key) == of_a_page) {
                for line in lines {
                    let id = line.id.iter().cloned();
                    id.for_each(|id| _ = texts.entry(id).or_default().insert(page, &line.text));
                }
            }
            texts
        };
        [texts(true), texts(false)]
    });
    // A line that was pasted into a new file stands in no file of a page.
    let only_in_new_files = |id: &String| !was[0].contains_key(id) && !is[0].contains_key(id);
    let [was, is] = [&was, &is].map(|[of_a_page, new]| {
        let mut texts = of_a_page.clone();
        if planted_faults::fault!(
            "holon-file-sync::judge-a-text-typed-in-a-new-file-is-not-seen",
            true,
            false
        ) {
            let new = new.iter().filter(|(id, _)| only_in_new_files(id));
            texts.extend(new.map(|(id, texts)| (id.clone(), texts.clone())));
        }
        texts
    });
    let mut out = BTreeMap::new();
    for (id, was) in was {
        let Some(is) = is.get(&id) else { continue };
        let mut on_its_page = (was.iter())
            .filter_map(|(page, a)| Some([*a, *is.get(page)?]))
            .peekable();
        let typed = match on_its_page.peek() {
            Some(_) => on_its_page.find(|[a, b]| a != b),
            None => {
                let last = [&was, is].map(|texts| *texts.last_key_value().unwrap().1);
                Some(last).filter(|[a, b]| a != b)
            }
        };
        if let Some(texts) = typed {
            out.insert(id, texts.map(String::clone));
        }
    }
    out
}

fn same_place(id: &str, old: &Places, new: &Places) -> bool {
    let (a, b) = (&old[id], &new[id]);
    // Only neighbours that kept their parent tell about the order.
    let nearest = |of: &Place| {
        let stayed = |s: &&String| {
            let [x, y] = [old, new].map(|p| p.get(*s).map(|p| p.above.last()));
            x.is_some() && x == y
        };
        of.before.iter().find(stayed).cloned()
    };
    a.page == b.page && a.above.last() == b.above.last() && nearest(a) == nearest(b)
}

/// The line has another parent, or another line of its parent stands on its
/// other side now. One that only came out from below a line that was cut did
/// not move.
fn has_moved(id: &str, was: &Places, is: &Places) -> bool {
    let stands = |up: &&String| is.contains_key(*up) || !was.contains_key(*up);
    let same_parent = |id: &str| {
        let (a, b) = (was.get(id)?, is.get(id)?);
        b.above
            .last()
            .filter(|up| a.above.iter().rev().find(stands) == Some(*up))
    };
    let Some(parent) = same_parent(id) else {
        return true;
    };
    let is_before = |of: &Places, other: &str| of[other].at < of[id].at;
    is.keys().any(|other| {
        same_parent(other) == Some(parent) && is_before(was, other) != is_before(is, other)
    })
}

/// The line that Holon deleted has moved, or one above it that Holon deleted
/// too.
fn moved_or_went_along(
    id: &str,
    was: &Places,
    is: &Places,
    deleted: &dyn Fn(&str) -> bool,
) -> bool {
    let mut line = id;
    while deleted(line) && is.contains_key(line) {
        if has_moved(line, was, is) {
            return true;
        }
        let above = is[line].above.last().expect("the page is above each line");
        // Of a line that a person copied, `is` has the copy.
        let is_copy = |up: &Place| up.page != is[line].page || up.at > is[line].at;
        if is.get(above).is_some_and(is_copy) {
            return false;
        }
        line = above;
    }
    false
}

fn other_order(id: &str, old: &Places, new: &Places) -> bool {
    let (a, b) = (&old[id], &new[id]);
    let before = |of: &Place, there: &Place| {
        let both = |s: &&String| {
            let parent = |p: &Places| p.get(*s).map(|p| p.above.last().cloned());
            parent(old).is_some() && parent(old) == parent(new)
        };
        assert_eq!(of.above.last(), there.above.last());
        BTreeSet::from_iter(of.before.iter().filter(both).cloned())
    };
    a.above.last() == b.above.last() && before(a, b) != before(b, a)
}

/// The words of each line that is not the same in both views, and of the lines
/// directly before and behind it.
fn words_near_a_change(old: &View, new: &View) -> BTreeSet<String> {
    let mut words = BTreeSet::new();
    for (one, other) in [(old, new), (new, old)] {
        for (page, lines) in one {
            let same = |n: &usize| {
                let there = other.get(page).map_or(&[][..], Vec::as_slice);
                let before = |lines: &[Line], n: usize| n.checked_sub(1).map(|n| lines[n].clone());
                let at = there.iter().position(|l| *l == lines[*n]);
                at.is_some_and(|at| before(there, at) == before(lines, *n))
            };
            for n in (0..lines.len()).filter(|n| !same(n)) {
                let near = &lines[n.saturating_sub(1)..lines.len().min(n + 2)];
                words.extend(near.iter().flat_map(|l| word_list(&l.text)));
            }
        }
    }
    words
}

type Mark<'a> = dyn FnMut(&str, &dyn Fn(&mut Touch)) + 'a;

/// What one side did to a line or a page since the last rest.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Touch {
    text: bool,
    place: bool,
    /// It and another line of its parent stand the other way round.
    order: bool,
    gone: bool,
    /// Something below it.
    below: bool,
    /// A line above it has another place or order, and it went along.
    along: bool,
}

impl Touch {
    fn meets(self, other: Touch) -> bool {
        (self.gone && other != Touch::default())
            || (other.gone && self != Touch::default())
            || (self.text && other.text)
            || ((self.place || self.order) && (other.place || other.order))
    }
}

#[derive(Debug, Clone, Default)]
pub struct Token {
    /// The keys of a [`View`] where a person wants it. Empty: a person took it
    /// away.
    pub at: BTreeSet<String>,
    /// A person made a second one.
    pub copied: bool,
    /// How many more a person pasted into a file that shows the word.
    more: usize,
    /// One of the two was removed.
    pub one_went: bool,
    pub gone_by: Option<Side>,
    /// Only a store that a crash lost had the deletion.
    pub may_return: bool,
    /// A stop took it out of the store, and no file had it: nobody deleted it.
    pub lost: bool,
    /// It stood in a file that a person emptied, and Holon asked at the last
    /// rest.
    asked: bool,
    /// After this question the person removed the file or gave it a text
    /// without the word.
    pub may_go: bool,
}

impl Token {
    pub fn gone_in_a_file(&self) -> bool {
        self.gone_by == Some(Side::Outside)
    }

    pub fn pages(&self) -> usize {
        self.at.iter().filter(|key| is_page(key)).count()
    }

    /// How often it can stand in the store.
    pub fn times(&self) -> usize {
        self.pages().max(1) + self.more
    }
}

/// The new text of a line on each side, and the text that both had seen.
#[derive(Debug, Clone, Default)]
pub struct Texts {
    pub base: String,
    pub sides: [Option<String>; 2],
}

/// UNDONEAFTERSTOP1987: a line of `page` with the text that a take-in brought,
/// as Holon changed it before the record of the file was saved.
#[derive(Debug, Clone)]
pub struct Landed {
    pub page: String,
    pub text: String,
    /// The text of the file that was taken in.
    pub mark: TextHash,
    /// A stop came before that save.
    pub stopped: bool,
}

/// How a person deleted a line that Holon had moved.
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum MovedThenDeleted {
    /// In the old file, while no other file showed it.
    Alone,
    BesideTheNewFile,
    /// The line is a page now, and this page had its own file by then.
    BesideItsOwnFile,
    /// The whole old file, while no other file showed the line.
    WithItsFile,
}

/// NEWSORCOPY1987: what a page of the store had as it went, and the last text
/// of its file not.
#[derive(Debug, Clone, Default)]
pub struct Unshown {
    /// The page or line, the key and the value.
    pub values: BTreeSet<(String, String, String)>,
    pub title: Option<String>,
    /// It went since the last rest.
    pub is_new: bool,
}

impl Unshown {
    pub fn is_empty(&self) -> bool {
        self.values.is_empty() && self.title.is_none()
    }
}

#[derive(Debug, Clone, Default)]
pub struct Ledger {
    /// The pages that Holon let go, and those that are lines again.
    pub went_unshown: BTreeMap<String, Unshown>,
    /// The pages whose file came back after Holon made their kept copy and
    /// before it let them go.
    pub back_after_the_copy: BTreeMap<String, Unshown>,
    /// The pages that Holon had to let go at a stop, and that were in the
    /// store.
    pub still_went: BTreeMap<String, Unshown>,
    pub tokens: BTreeMap<String, Token>,
    /// The source blocks and the images that a person wants on each page. An
    /// edit of one block on both sides is not known here.
    pub blocks: BTreeMap<String, Vec<PlacedBlock>>,
    /// The value that no file shows, of each line and page that has one.
    pub hidden: BTreeMap<String, String>,
    /// Each page with a file that is a line of another page now: that page, and
    /// the text of the line.
    pub as_lines: BTreeMap<String, (String, String)>,
    /// The ids that a person pasted into the old file of a line since the last
    /// rest, by this line, each with the page of the line.
    pub in_old_files: BTreeMap<String, BTreeMap<String, String>>,
    /// The pages whose old file a person took away while they were lines.
    pub old_files_off: BTreeSet<String>,
    /// The lines that the store did not have after a stop as Holon left them.
    pub changed_by_a_stop: BTreeSet<String>,
    /// Two lines of one parent in the order that Holon left, when only the
    /// store that a stop lost had it.
    pub order_lost_by_a_stop: BTreeSet<(String, String)>,
    /// What stood in `in_old_files` at the last rest: the line and its old
    /// file.
    pub was_in_an_old_file: BTreeMap<String, String>,
    /// The vault files that a person made as a copy of a page file.
    pub copies: BTreeSet<String>,
    /// The copies that nobody can tell from the file of the page: both had one
    /// text and other names before Holon read them. Either may be the file.
    pub twins: BTreeSet<String>,
    /// The lines that a person pasted into the file of a page that stands below
    /// them.
    pub pasted_below_itself: BTreeSet<String>,
    /// The files that a person made and that have no page in Holon yet.
    pub new_files: BTreeSet<String>,
    /// The pages without a file whose name gives the path of a new file that
    /// names no page, since the last rest: the two can become one.
    pub same_path: BTreeMap<String, BTreeSet<String>>,
    /// The page of each file that Holon took in without an id of a page.
    pub adopted: BTreeMap<String, String>,
    /// The pages whose file a person deleted or wrote over.
    pub taken: BTreeSet<String>,
    /// What the file of such a page showed when the person deleted it.
    pub taken_lines: BTreeMap<String, Vec<Line>>,
    /// The lines that Holon changed and that went with the deleted file of
    /// their page: the refused copies that lacked each of them, with the page.
    pub not_in_a_refused_copy: BTreeMap<String, BTreeMap<String, String>>,
    /// The paths of the files that a person deleted or wrote over since the
    /// last rest.
    pub gone_paths: BTreeSet<String>,
    /// The pages that stood only for a folder when a person gave them a name in
    /// Holon, since the last rest.
    pub named_folders: BTreeSet<String>,
    /// The files that a person put into the folder of their own page since the
    /// last rest.
    pub into_own_folder: BTreeSet<String>,
    /// The lines that an undo put back on this page while only the file of this
    /// page showed them, since the last rest: Holon never moved them.
    pub moves_put_back: BTreeMap<String, String>,
    /// The paths of the copies that a person renamed since the last rest.
    pub old_names_of_copies: BTreeSet<String>,
    /// The old paths of the copies that a person renamed over the file of their
    /// page since the last rest.
    pub put_over_home: BTreeSet<String>,
    /// The files that got their name while they showed no page id.
    pub renamed_without_id: BTreeSet<String>,
    /// The pages that Holon typed into, and then their file got another name
    /// before it showed the page id (RENAMEDBEFOREIDS1987).
    pub renamed_before_ids: BTreeSet<String>,
    /// The last text that Holon read of a file before it read that it is gone.
    pub read_before_gone: BTreeMap<String, String>,
    /// The last text that Holon read of a file before it read another page
    /// there.
    pub read_before_other: BTreeMap<String, String>,
    /// The process ended once and started again.
    pub started_again: bool,
    /// It did since the last rest.
    pub started_since_rest: bool,
    /// The last commits of the records were lost since the last rest.
    pub older_records: bool,
    /// The pages whose file a person deleted before a start that came after
    /// the last rest.
    pub off_at_start: View,
    /// The kept copies that a notice GoneAtStart named.
    pub gone_copies: BTreeSet<String>,
    /// The folder of the vault is not there now.
    pub vault_gone: bool,
    /// The files that nobody can read now.
    pub unreadable: BTreeSet<String>,
    /// The paths at which the disk refuses each change now.
    pub read_only: BTreeSet<String>,
    /// Those at which it takes them again since the last rest.
    pub were_read_only: BTreeSet<String>,
    /// The files whose page had a text since the last rest that the format
    /// cannot write.
    pub were_bad: BTreeSet<String>,
    /// The files about which the user gave an answer since the last rest.
    pub answered: BTreeSet<String>,
    /// The same sets with those that were in them since the last rest.
    pub were_copies: BTreeSet<String>,
    pub were_unreadable: BTreeSet<String>,
    /// The files that a person repaired since the last rest, see
    /// [`super::Step::Unparsable`].
    pub were_damaged: BTreeSet<String>,
    /// The copies that decided about a deleted page since the last rest, each
    /// with the words that it gave the page.
    pub decided: BTreeMap<String, BTreeSet<String>>,
    /// The pages whose only file was a refused copy since the last rest.
    pub only_a_copy: BTreeSet<String>,
    /// The pages from whose file a person took all lines.
    pub emptied: BTreeSet<String>,
    /// Each word that a person took out of a file, with the key of the file.
    pub cut: BTreeSet<(String, String)>,
    /// What a person took out since the last rest: a line, or the whole file of
    /// a page, with the page. With the notice that told it, while that stands.
    news: BTreeMap<News, Option<About>>,
    /// The words that Holon had put into a line when a person took it out of a
    /// file, and that the text that the same person pasted lacks: with the id
    /// of the line and the key of the page that got it. No person removed them.
    pasted_older: BTreeMap<(String, String), BTreeSet<String>>,
    /// The words that Holon had replaced and that a person pasted with a line
    /// which still stands in the file of another page: with the id of the line
    /// and the key of the page that got it.
    pasted_replaced: BTreeMap<(String, String), BTreeSet<String>>,
    /// The words that Holon had replaced and that stand again in a pasted line,
    /// each with the page and the id of the line that stays beside it.
    pub replaced_beside: BTreeMap<String, (String, String)>,
    /// The words that a stop took out of the store, until the store has them
    /// again.
    pub lost_at_a_stop: BTreeSet<String>,
    /// Each word that a person typed in Holon.
    pub typed_in_holon: BTreeSet<String>,
    /// The ids that a person cut after the pasted copy had got its own one.
    pub cut_beside_copy: BTreeSet<String>,
    /// The words that were wanted at the last accepted rest: the records with
    /// them are saved.
    stood_at_rest: BTreeSet<String>,
    /// The words that an old text showed in a line, when a person took the line
    /// out of this text.
    shown_in_old_text: BTreeMap<String, BTreeSet<String>>,
    /// The calls of this process that never end, with the file of those that
    /// have one.
    pub hung: Vec<Option<String>>,
    /// The calls that ended with a failure since the last rest: the file of a
    /// save of records, and the reason that Holon got.
    pub failed: Vec<(Option<String>, String)>,
    /// The files of which a read never ends: the job that waits for it holds
    /// the file, also when another job can read it.
    /// Each with the text of its page that Holon knew when the read began.
    pub hung_reads: BTreeMap<String, String>,
    /// Those of them that a look waits for: no listing reads such a file.
    pub hung_looks: BTreeSet<String>,
    /// The files whose job waits for a call that never ends. The call can be
    /// about another file.
    pub hung_jobs: BTreeSet<String>,
    /// A person copied the word out of the file of this page.
    copied_from: BTreeMap<String, String>,
    /// The pages whose slot nobody can look at: that call hangs.
    pub hung_slots: BTreeSet<String>,
    pub hung_listing: bool,
    /// The pages whose file a person put back, with its path, until a take-in
    /// that began after that has ended.
    pub back: BTreeMap<String, String>,
    /// The pages whose file a person put back since the last accepted rest.
    pub files_that_came: BTreeSet<String>,
    /// The words of the lines that can have one more copy in one of two orders
    /// (ORDERFREE1987): Holon changed the line or one beside it, or a person
    /// copied it.
    pub may_double: BTreeSet<String>,
    /// A page file went while another file could not be read, or the page file
    /// itself can not be read.
    pub gone_beside_unreadable: BTreeSet<String>,
    /// For each page the texts that Holon read last at a path before it read
    /// that no file is there, when no other file had the page.
    pub read_then_went: BTreeMap<String, Vec<String>>,
    /// The words and lines that the store lost with a text whose file was there
    /// at the last look and gone at the store change.
    pub went_beside_apply: BTreeSet<String>,
    /// The files that Holon made while nobody could read the file of the same
    /// page, each with that file.
    pub made_beside_unread: BTreeMap<String, String>,
    /// The files that nobody can read, with a text that Holon had written
    /// before a stop: the record does not know that this write ended.
    pub unread_after_a_stop: BTreeSet<String>,
    /// Since the last rest: what a file had and Holon not, or what a file lost
    /// and Holon still had, when all files went. Holon can have read it or not.
    pub went_unread: BTreeSet<String>,
    /// The words that a look read in the old file of a line and that the store
    /// lacked as a person took this file away.
    pub read_in_old_files: BTreeSet<String>,
    /// Since the last rest: the words of Holon that stood in the file of a line
    /// as a person carried it with an older text, each with the line.
    pub landed_words: BTreeMap<String, String>,
    /// Each line and word that a person took out of it: the line stayed, and no
    /// file showed the word any more.
    pub taken_out: BTreeSet<(String, String)>,
    /// The line that Holon made each new page of.
    pub made_into: BTreeMap<String, String>,
    /// Since the last rest: the words and lines that a person deleted under a
    /// new name of the file at most 5 s after the write that brought them.
    pub late_write_back: BTreeSet<String>,
    /// The lines that Holon emptied as the last sync had them, each with that
    /// text, see [`Ledger::emptied_as_synced`].
    pub went_empty: BTreeMap<String, String>,
    /// Since the last rest: the words of a person that Holon had only read when
    /// an old window took them off their page, each with this page, and if a
    /// look read the older text before the store had the word.
    only_read: BTreeMap<String, (String, bool)>,
    /// Words of Holon that an old window saved over within 10 minutes of the
    /// write that brought them: the page or a told copy has them (#2082).
    pub over_holon: BTreeSet<String>,
    /// Those that the store had when a look read the older text, with the same
    /// mark.
    pub taken_in_then_older: BTreeMap<String, bool>,
    /// Since the last rest: the old files of lines that Holon read in one git
    /// branch and that the next change of the branch took away, by the line.
    pub read_in_a_branch: BTreeMap<String, Vec<Line>>,
    /// The store merges no two texts, see [`super::NoMerge`].
    pub no_merge: bool,
    /// The files that nobody could read at the last rest, and since.
    pub unreadable_at_rest: BTreeSet<String>,
    /// The pages whose file a person deleted beside such files, how often, and
    /// these files.
    pub went_beside: BTreeMap<String, (usize, BTreeSet<String>)>,
    /// Each slot with a text that nobody can read, and the page whose path it
    /// came off.
    pub unread_slots: BTreeMap<String, String>,
    /// The lines that a person cut from the file of a page while Holon wrote
    /// it, each with this page: only the slot has the file without them.
    cut_in_a_slot: Vec<(String, Line)>,
    /// The ids of all lines that `cut_in_a_slot` ever had.
    pub deletion_came_off: BTreeSet<String>,
    /// The words of the lines that a person cut from a new file while Holon
    /// wrote the ids into it, each with this page, until the page changes.
    pub cut_before_its_id: BTreeMap<String, String>,
    /// Each line that a person cut and pasted into the page between two moves
    /// of Holon that no file had yet, with this page and the last one.
    pub cut_into_between: BTreeMap<String, [String; 2]>,
    /// CUTBEFOREOLDFILE1987: each line that a person cut from its new file
    /// while the file of the page it left still waited for its write, with this
    /// page and the one of the paste. Also a line that a person cut from its
    /// old file while the new one waited, with its new page and the one of the
    /// paste.
    pub cut_before_its_old_file: BTreeSet<[String; 3]>,
    /// DELETEDBEFORETHEOLDFILE1987: the same for a line that a person deleted
    /// there, with the page it left.
    pub deleted_before_its_old_file: BTreeSet<[String; 2]>,
    /// Each line that a person cut from the file of a page while Holon wrote
    /// it, and changed there after the write had put it back, with this page.
    pub typed_where_it_was_put_back: BTreeSet<[String; 2]>,
    /// The lines that were cut while Holon wrote the file, and pasted into the
    /// old file of a line of the same page, since the last rest.
    stays_beside_its_paste: BTreeSet<String>,
    /// Each page that Holon made of a line since the last rest, with the page
    /// of this line.
    made_of_a_line: BTreeMap<String, String>,
    /// Each line that left the file of a page since the last rest, with this
    /// page and as it stood there.
    left_file: Vec<(String, Line)>,
    /// The pages and ids of those that a person put back there.
    back_in_its_file: BTreeSet<(String, String)>,
    /// How many words that Holon had replaced came back with a pasted line.
    pub carried_old_words: u64,
    /// Words that a person took out of a line before Holon moved it.
    pub moved_without_a_word: u64,
    /// Of these, the ids that a read of Holon found gone.
    seen_gone: BTreeSet<String>,
    /// The lines that a person pasted with another text than the last one of
    /// their file.
    pub old_texts: BTreeSet<String>,
    /// The lines of each page whose file went, as they stood there, when the
    /// same change shows the line in another file with another text.
    pub went_with_another_text: Vec<(String, Line)>,
    /// The pages whose file came since the last rest.
    file_came: BTreeSet<String>,
    /// LINEBELOWSTAYS1987, a named limit: the file of a page came and went
    /// between two rests. Each line that it alone had, with the page whose file
    /// has the line above it: that one took it along, and it stays there.
    pub taken_along: BTreeSet<(String, String)>,
    /// The same, of all rests before: the line still stands there at the end.
    along_before: BTreeSet<(String, String)>,
    /// The lines whose notice about an older text stands: it stays over a rest
    /// and over a start, until the user closes it.
    told_old_texts: BTreeSet<String>,
    /// The same for a line that lives.
    told_lives: BTreeSet<String>,
    /// The lines whose older text only an old window brought into a file, each
    /// with this text and the page where Holon last saw a newer one.
    window_texts: BTreeMap<String, (String, String)>,
    /// The kept copies with such a text of a carried line, each with its words.
    pub window_copies: BTreeMap<String, BTreeSet<String>>,
    /// The lines that stay beside a pasted one with an older text.
    pub stay_beside: BTreeSet<String>,
    touched: BTreeMap<String, [Touch; 2]>,
    /// The lines that went in Holon, by their words: a file can show such a
    /// line without its id.
    gone_in_holon: BTreeMap<String, String>,
    /// The kept copies that a notice named at a rest after lost records, or for
    /// a title that went.
    pub copies_of_older_records: BTreeSet<String>,
    /// The files before the first change of a person since the last rest, and
    /// after the last one.
    files_since_rest: Option<[View; 2]>,
    /// The ids that a file showed before or after a change of a person.
    shown_ids: BTreeSet<String>,
    /// The words that a copy of the file of a page still has and the file had
    /// not when the page became a line, by the page.
    pub old_in_a_copy: BTreeMap<String, BTreeSet<String>>,
    /// The texts of the lines that a side changed since the last rest.
    pub texts: BTreeMap<String, Texts>,
    /// Since the last rest: the lines of which Holon only took words after
    /// their take-in landed.
    landed: BTreeMap<String, Landed>,
    /// The lines of which Holon only took words, and a stop left the mark of a
    /// take-in that never landed: each with its page and its last synced text.
    taken_before: BTreeMap<String, [String; 2]>,
    /// The lines that a stopped take-in was to change, each with its page and
    /// its last synced text: the core cannot know who made the text of the
    /// store.
    stopped_lines: BTreeMap<String, [String; 2]>,
    /// Since the last rest: the lines that Holon emptied, each with the text
    /// that the store had.
    emptied_lines: BTreeMap<String, String>,
    /// The pages that each side changed since the last rest, as it left them.
    left: [View; 2],
    /// The lines of each page as Holon last read or wrote its file.
    shown_to_holon: View,
    /// The words that a step brought back and nobody wants, by the reason.
    pub excused: BTreeMap<&'static str, u64>,
    /// Pages whose file came back with an older text since the last rest. What
    /// a person does in it does not say how the lines stand that Holon changed.
    show_an_old_text: BTreeSet<String>,
    /// The files that named a line when the user made it a page.
    pub stood_before_the_page: BTreeSet<String>,
    contested: BTreeSet<String>,
    /// See [`Ledger::switch_undoes_moves`].
    pub undone_moves: BTreeSet<String>,
    /// Since the last rest: the lines that a git switch gave to another file.
    pub moved_by_switch: BTreeSet<String>,
    /// The notices about a git switch at the last rest, each with its reason
    /// and the pages of its lines.
    #[expect(clippy::type_complexity, reason = "the columns of one table")]
    pub told_of_a_switch: Vec<(Notice, &'static str, Vec<(String, Vec<String>)>)>,
    /// Since the last rest: the pages whose file lost the line.
    left_a_file: BTreeMap<String, BTreeSet<String>>,
    /// The lines that a person carried to another file, each with the page of
    /// the old file.
    pub carried_from: BTreeMap<String, String>,
    /// See [`Ledger::carried_line_moves`]: each line with its new page.
    pub carried_from_unread: BTreeMap<String, String>,
    /// The text of such a line in its old file, when that file still showed it.
    pub copied_from_unread: BTreeMap<String, String>,
    /// See [`Ledger::copy_is_put_back`]: each line with its old page.
    pub copies_put_back: BTreeMap<String, String>,
    /// See [`Ledger::switch_shows_older`]: the text of the file, and the one of
    /// the store then.
    pub older_by_switch: BTreeMap<String, [String; 2]>,
    /// Each page that was a line when a git switch showed its file, with the
    /// text of the line.
    pub lines_of_shown_pages: BTreeSet<(String, String)>,
    /// OLDORNEW1987 for the file that Holon moved the line off: the texts as in
    /// `older_by_switch`, while the notice of the line stands.
    pub older_in_its_old_file: BTreeMap<String, [String; 2]>,
    /// Of these, the lines that a later git switch shows with that word again.
    pub newer_again: BTreeSet<String>,
    /// A notice about a kept copy stands: it stays until the user closes it.
    copy_is_told: bool,
    /// The page whose file a person deleted beside an older copy since the last
    /// rest: what Holon knew of this file and the copy lacks.
    went_beside_copy: BTreeMap<String, BTreeSet<String>>,
    /// The same, when the person then gave the copy another name or deleted it.
    replaced_by_copy: BTreeMap<String, BTreeSet<String>>,
    /// DELETEDINTHECOPY1987: the page whose file a person deleted since the
    /// last rest: what they had deleted in its copy, which no sync had.
    deleted_in_copy: BTreeMap<String, BTreeSet<String>>,
    /// The page whose file a person deleted since the last rest: what the file
    /// showed.
    shown_as_deleted: BTreeMap<String, BTreeSet<String>>,
    /// The page whose last file went since the last rest or start: the words
    /// that this file showed and that a look had read, each with its line.
    pub read_and_deleted: BTreeMap<String, Vec<(Option<String>, String)>>,
    /// For each page the texts beside whose words the last sync can be the only
    /// place of a word, each with the reason. Each lets one kept copy come.
    pub texts_beside: BTreeMap<String, Vec<(&'static str, String)>>,
    /// The kept copies that came so: the reason, and the ids that the copy
    /// shows.
    pub last_word_copies: BTreeMap<String, (&'static str, BTreeSet<String>)>,
    /// Of these, what an undo brought back on a page without a file.
    undone_without_file: BTreeMap<String, BTreeSet<String>>,
    /// What an undo brought back after a job saw the deletion.
    pub undone_after_look: BTreeSet<String>,
    /// ROW21WINDOW2: the lines that Holon deleted, wrote out and brought back,
    /// and that then went to the page of their copy, each with its words.
    pub went_to_their_copy: BTreeSet<String>,
    /// What a person took out of a file and nobody put back, and Holon did not
    /// see in the file since.
    out_by_person: BTreeSet<String>,
    /// UNDOBESIDEDELETE1987: each line that an undo brought back beside such a
    /// deletion that no saved record had, with its page, until the next rest.
    beside_a_deletion: Vec<(String, Vec<String>)>,
    /// Those that went.
    pub went_beside_an_undo: BTreeSet<String>,
    /// What stays out after an undo that no job saw.
    pub undone_unseen: BTreeSet<String>,
    /// The lines with the texts that a crash brought back into the store while
    /// a file had another text, or no such line. Each one is a reason for one
    /// kept copy: with its path when it was made.
    pub older_lines: BTreeMap<(String, String), Option<String>>,
    /// Their pages, until a file and the page agree.
    older_pages: BTreeSet<String>,
    /// The lines that a person deleted in a file since the last rest while
    /// another file showed them.
    deleted_in_one_file: BTreeSet<String>,
    /// Holon had them, and the store that a crash left does not.
    pub lost_pages: BTreeSet<String>,
    /// One side moved it and the other one deleted it before a file showed it
    /// at its new place.
    pub moved_and_deleted: BTreeSet<String>,
    /// The lines that Holon moved, without those that went along below one, and
    /// that a person deleted in the old file
    /// after that, since the last rest (MOVEDTHENDELETED1987).
    pub moved_then_deleted: BTreeMap<String, MovedThenDeleted>,
    /// The titles of each line whose page had only a copy left, with another
    /// name.
    pub named_by_a_copy: BTreeMap<String, BTreeSet<String>>,
    /// Each page that Holon and a person moved since the last rest, or whose
    /// file went into its own folder, with the place that it had in Holon.
    pub moved_by_both: BTreeSet<(String, String)>,
    /// Where the store that a stop took back since the last rest had each page
    /// below another one, when that store was an older one.
    pub older_places: BTreeMap<String, judge::OlderPlace>,
    /// The words that such a line, and those below it, had when no other file
    /// showed them, with its old page: they live on with the line.
    stay_with_the_move: BTreeMap<String, String>,
    /// Those that another file showed, at all rests: a notice can stay.
    pub deleted_beside_the_new_file: BTreeSet<String>,
    /// The titles that a person typed into the files of pages since the last
    /// rest, while the page still has a file.
    pub typed_titles: BTreeMap<String, String>,
    /// Each page that Holon made a line since the last rest: its title, and the
    /// name that a person gave its file and that no title of Holon replaced.
    lines_with_a_title: BTreeMap<String, (String, Option<String>)>,
    pub words: usize,
    names: BTreeMap<String, Names>,
    /// The notices of titles that the judge accepted. They stay until the user
    /// read them.
    pub titles_gone: BTreeSet<(String, String)>,
    /// The name that a person gave the file of this page, at a path from which
    /// Holon took it off. `true`: when its next file has another name, one
    /// notice tells this one; `false`: the file changed its name since.
    pub put_at: BTreeMap<String, (String, bool)>,
    /// The deleted pages whose file came back, and nobody could read it before
    /// Holon did.
    pub back_unread: BTreeSet<String>,
    /// The lines and pages that the user deleted in Holon, and that a person
    /// put back with a file that shows them, since the last rest.
    pub came_back: BTreeSet<String>,
    /// The lines that a person cut and pasted at another place, when only the
    /// lost records knew the cut: the store lacks them as after a deletion in
    /// Holon (MOVEDORDER1987).
    pub only_lost_records_knew_the_cut: BTreeSet<String>,
    /// How many lines that Holon deleted a person moved in one save.
    pub wanted_by_order: u64,
    /// The pages, with their lines, that the user deleted in Holon while the
    /// store lacked a change that the record of the page names.
    pub deleted_in_an_older_store: BTreeSet<String>,
    pub came_back_before: BTreeSet<String>,
    /// The lines that the store has at another place or with another text since
    /// it came back older, since the last rest.
    pub went_back: BTreeSet<String>,
    /// The title of each page in a store that came back older, since the last
    /// rest.
    pub older_titles: BTreeMap<String, String>,
    /// The page on which the store had such a line again without its hidden
    /// value, since the last rest.
    pub again_on: BTreeMap<String, String>,
    /// The lines of `came_back` that the store had since then.
    pub store_had_again: BTreeSet<String>,
    /// The pages that Holon wrote over the file of another page, since the last
    /// rest.
    pub stands_again: BTreeSet<String>,
    /// The pages whose file a person deleted after the exchange of an open
    /// write, while a stop kept Holon from the end of it, until a rest at which
    /// the page has a file.
    pub gone_after_exchange: BTreeSet<String>,
    /// The same before the exchange: the write was saved, and its old text went
    /// with the file.
    pub gone_in_an_open_write: BTreeSet<String>,
    /// The pages whose file went, until a rest finds a file of them.
    pub went_from: BTreeMap<String, WentFrom>,
    /// The paths of a page where a person put the file of another one.
    pub over_another: BTreeSet<String>,
    /// The pages with a file that Holon took off with a text that it had not
    /// read, since the last rest.
    pub came_off: BTreeSet<String>,
    /// The lines that a person pasted into the file of this page, and that
    /// Holon took off with that text, until a person changes the file while it
    /// shows them.
    pub pasted_and_off: BTreeSet<(String, String)>,
    /// The lines that a person deleted in the file from which Holon had moved
    /// them, while another file showed them.
    pub deleted_where_it_left: BTreeSet<String>,
    /// The lines that Holon moved in a change that only the lost store had,
    /// each with the page that has it again.
    pub lost_moves: BTreeMap<String, String>,
    /// The same for a line of a file that only the lost store had taken in: the
    /// file of this page still shows it.
    pub lost_new_moves: BTreeMap<String, BTreeSet<String>>,
    /// Since the last rest a stop came inside a take-in or took the store back,
    /// so Holon cannot know if a line that a file lacks was ever in its store.
    pub stopped_in_doubt: bool,
    /// CUTBACKUNKNOWNEND1987: since the last rest a person cut these lines back
    /// to their page while the end of the store call that moved them was open.
    pub back_in_open_call: BTreeSet<String>,
    /// STOPPEDTAKEIN1987: since the last rest a store call moved or deleted
    /// these lines and did not answer, so no record names what it did.
    pub changed_without_an_answer: BTreeSet<String>,
    /// The lines that Holon put back, with a notice, while nobody could read
    /// the file where the person had put them.
    pub put_back_beside_unread: BTreeSet<String>,
    /// TAKENOFFBEFOREASTOP1987: since the last rest a take-in deleted these
    /// lines in the store, and a stop came before its record.
    pub taken_off_before_a_stop: BTreeSet<String>,
    /// Each line with a page that has it only in the store that a stop took
    /// back, since the last rest.
    pub on_older_page: BTreeSet<(String, String)>,
    /// Those of them that the files had on another page at the stop.
    pub moved_off_older_page: BTreeSet<(String, String)>,
    /// The whole text of each file that a person put at the path of another
    /// page just before Holon changed that one. The slot does not say which
    /// words of it are new. With the path and the page of the text.
    pub off_with_another_page: BTreeMap<String, (String, String)>,
    /// RENAMEBESIDELATEWRITE1987: a person gave the file of the page a new name
    /// while a write of Holon was open, and the write landed at the old path.
    /// The page and the renamed file.
    pub renamed_beside_a_write: BTreeSet<(String, String)>,
    /// Since the last rest: the page of each such path, and the text that came
    /// off.
    pub written_over: BTreeMap<String, String>,
    /// Since the last rest: the pages that Holon wrote over the old file of one
    /// of their lines (LINETAKESOWNPATH1987).
    pub over_its_line: BTreeSet<String>,
    /// Since the last rest: the pages whose line a person or git cut while the
    /// old file of the page stood (LEFTOVERSTANDS1987).
    pub cut_beside_old_file: BTreeSet<String>,
    /// The pages whose file a write of Holon took off, until the saved record
    /// says that this write ended: Holon can put the file back.
    pub off_in_a_removal: BTreeSet<String>,
    /// Pastes that Holon changed or deleted while their file still showed the
    /// id of the original.
    changed_pastes: BTreeSet<Paste>,
    /// Those of them that a person took out of the file, until Holon reads the
    /// file.
    pastes_out: BTreeSet<Paste>,
    /// Each word of an original that a person then put there, with the page.
    /// The file looks as if nobody touched the paste.
    pub in_place_of_its_paste: BTreeMap<String, String>,
    /// Those of them that stood nowhere at a rest.
    pub went_with_a_paste: BTreeSet<String>,
}

/// The page, and the id and the text of the original.
type Paste = (String, String, String);

/// The names of a page and of its file.
#[derive(Debug, Clone, Default)]
struct Names {
    /// Those at the last rest: of the file, and the title.
    was: Option<[String; 2]>,
    /// The last one that each side gave since then.
    given: [Option<String>; 2],
    /// The earlier ones that a person gave the file since then.
    passed: BTreeSet<String>,
    /// Those that a crash, or a file that a person took away, made possible.
    also: BTreeSet<String>,
    /// The earlier titles that Holon gave since then.
    titled: BTreeSet<String>,
    /// The title of a page that is newer than the last rest, before the first
    /// other one.
    first_title: Option<String>,
    /// The title that the last name of the file gives, when the file stays in
    /// the folder of a title with a slash.
    in_folder: Option<String>,
    /// The last name of the file is of an exchange of two names.
    exchanged: bool,
    /// Holon ran after the first of them.
    heard: bool,
    /// Holon ran between two of them, so it can know one before the other.
    apart: bool,
    /// The text of an outline had the last title before the file got its name,
    /// so Holon asks for no other name.
    unasked: bool,
}

pub const EMPTIED_BEFORE_IDS: &str =
    "a person took all lines out of a new file before Holon wrote the ids into it";
pub const NAME_NOT_SEEN: &str =
    "a new file is no page, because Holon never saw the page of its path there";
pub const TITLE_OF_A_SWITCHED_TEXT: &str =
    "a branch change brings a text with an older title over one that Holon had saved";
pub const NAMED_AFTER_THE_TITLE: &str =
    "a person renames a file that shows the last title of Holon already";
pub const NAME_WAITS_FOR_AN_ANSWER: &str =
    "the new name of an emptied file waits for the answer to its question";

/// Such a title asks for no new name of the file.
fn only_spelled(title: &str, base: &str) -> bool {
    planted_faults::fault!(
        "holon-file-sync::judge-a-title-in-another-spelling-asks-for-a-file-name",
        super::names::other_spelling(title, base),
        false
    )
}

pub const NAMED_BESIDE_AN_UNREADABLE_FILE: &str =
    "a page has its new name at a rest beside the unreadable file of another page";

/// The file of a page that went.
#[derive(Debug, Clone)]
pub struct WentFrom {
    pub at: String,
    /// What Holon had read of it. A person who changes one of these takes it
    /// out.
    pub names: BTreeSet<String>,
    /// Since then the file of another page was at its path, or a notice told
    /// so: this is no deletion of the page.
    pub replaced: bool,
    /// A notice said that the page has no file.
    pub told: bool,
}

impl WentFrom {
    /// Over a rest. `not_accepted`: [`Ledger::accept`] keeps what went beside a
    /// file that nobody can read, so the reason of a page that has its file
    /// again stays as long.
    pub fn stays(&self, has_a_file: bool, not_accepted: bool) -> bool {
        let told = planted_faults::fault!(
            "holon-file-sync::judge-a-page-has-its-file-again-over-a-rest-without-a-notice",
            self.told,
            true
        );
        !has_a_file || not_accepted && told
    }
}

/// What two new names of one page end in (TWONAMES1987).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TwoNames {
    pub title: String,
    /// The name of its file.
    pub file: String,
    /// The name that a person gave the file, when it stands in a kept copy
    /// alone.
    pub given_way: Option<String>,
    /// Holon met both at once, so no other end is right.
    pub at_once: bool,
}

/// The page and the title of each notice about an old title.
pub fn old_titles(seen: &Seen) -> impl Iterator<Item = (String, String)> {
    seen.notices
        .iter()
        .filter_map(|n| match (&n.about, &n.what) {
            (About::Line(page), What::OldTitle(title)) => Some((page.id().into(), title.clone())),
            _ => None,
        })
}

impl Names {
    /// The title that a file with the name `file` showed before its new name.
    fn shown(&self, file: &str) -> String {
        let new = self.in_folder.as_ref().and_then(|new| new.rsplit_once('/'));
        new.map_or(file.into(), |(folder, _)| format!("{folder}/{file}"))
    }
}

/// The first word of the last part of a title names the file.
pub fn file_name(title: &str) -> &str {
    let stem = judge::stem(title);
    stem.split_once(' ').map_or(stem, |(first, _)| first)
}

/// The id of a line, or of the page itself when its file went, and the page.
pub type News = (String, String);

pub fn is_word(token: &str) -> bool {
    word_list(token) == [token]
}

pub fn tokens(view: &View) -> BTreeMap<String, BTreeSet<String>> {
    let mut out: BTreeMap<String, BTreeSet<String>> = BTreeMap::new();
    for (key, lines) in view {
        let ids = lines.iter().filter_map(|l| l.id.clone());
        let words = lines.iter().flat_map(|l| word_list(&l.text));
        let page = is_page(key).then(|| key.clone());
        for token in ids.chain(words).chain(page) {
            out.entry(token).or_default().insert(key.clone());
        }
    }
    out
}

pub const NO_ID_IN_THE_OTHER_VIEW: &str =
    "a line of a page of both sides: the other side saw lines without an id";
pub const PASTED_INTO_AN_OLD_FILE: &str =
    "a line of a page of both sides stands below the line whose old file a person pasted it into";
pub const ORDER_LOST_BY_A_STOP: &str =
    "two lines of a page of both sides: only the store that a stop lost had their order";
pub const ON_ANOTHER_PAGE_OF_THE_VIEW: &str =
    "a line of a page of both sides: its side left it on another page too";

impl Ledger {
    pub fn new_word(&mut self) -> String {
        self.words += 1;
        format!("w{}", self.words)
    }

    /// The one that [`Ledger::new_word`] gives next.
    pub fn next_word(&self) -> String {
        format!("w{}", self.words + 1)
    }

    pub fn words(&self) -> usize {
        self.words
    }

    /// Holon changes the store to `new`, and `unsaved` has the lines that it
    /// has from take-ins without a saved record.
    pub fn holon_changed_landed_lines(&mut self, unsaved: Vec<(String, Landed)>, new: &View) {
        for (id, line) in unsaved {
            self.landed.insert(id, line);
        }
        self.taken_before.retain(|id, [page, was]| {
            let mut lines = new.get(page).into_iter().flatten();
            lines.any(|l| l.id.as_ref() == Some(id) && has_words_of(was, &l.text))
        });
        self.landed.retain(|id, landed| {
            let lines = new.get(&landed.page).into_iter().flatten();
            (lines.filter(|l| l.id.as_ref() == Some(id)))
                .any(|line| has_words_of(&landed.text, &line.text))
        });
    }

    /// The marks that the saved records of the pages have at a stop.
    pub fn take_ins_stopped(&mut self, marks: &BTreeMap<String, TextHash>) {
        self.landed
            .retain(|_, line| line.stopped || marks.get(&line.page) == Some(&line.mark));
        for line in self.landed.values_mut() {
            line.stopped = true;
        }
    }

    /// The stop took the edit of Holon out of this line: the store had it just
    /// `before`, and the text of the line `after` the stop lacks it.
    fn taken_by_the_stop(&self, id: &str, before: &View, after: &str) -> bool {
        let Some(Texts {
            base,
            sides: [_, Some(holon)],
        }) = self.texts.get(id)
        else {
            return false;
        };
        let has = |text: &str| text == holon || has_edit(text, base, holon);
        let line = (before.values().flatten()).find(|l| l.id.as_deref() == Some(id));
        let had = planted_faults::fault!(
            "holon-file-sync::judge-an-edit-that-had-gone-before-the-stop-went-with-the-store",
            match line {
                Some(line) => has(&line.text),
                // Holon itself made a page of the line or deleted it.
                None => before.contains_key(id) || self.went_in_holon(id),
            },
            true
        );
        had && !has(after)
    }

    /// A stop left `page` with the mark of a take-in: `base` has its lines in
    /// the last sync, `text` those that were to come in. Gives the number of
    /// the edits of Holon that went with a store from before the take-in.
    pub fn stopped_before_a_take_in(
        &mut self,
        page: &str,
        [base, text]: [&BTreeMap<String, String>; 2],
        [before, saved]: [&View; 2],
    ) -> u64 {
        let mut lost = 0;
        let stands = |id: &String| saved.values().flatten().any(|l| l.id.as_ref() == Some(id));
        let taken_off = base
            .keys()
            .filter(|id| !text.contains_key(*id) && !stands(id));
        // A paste of a line that the take-in of its old file took off.
        let pasted = text.keys().filter(|id| {
            let stood = |view: &View| view.values().flatten().any(|l| l.id.as_ref() == Some(*id));
            planted_faults::fault!(
                "holon-file-sync::judge-a-paste-after-the-cut-and-a-stop-has-no-reason",
                !base.contains_key(*id) && !stands(id) && self.left.iter().any(stood),
                false
            ) && planted_faults::fault!(
                "holon-file-sync::judge-a-paste-of-a-deleted-line-was-taken-off-before-a-stop",
                !self.went_in_holon(id),
                true
            )
        });
        let taken_off: Vec<_> = taken_off.chain(pasted).cloned().collect();
        self.taken_off_before_a_stop.extend(taken_off);
        for line in saved.get(page).into_iter().flatten() {
            let Some(id) = &line.id else { continue };
            let Some(was) = base
                .get(id)
                .filter(|was| text.get(id).is_some_and(|t| t != *was))
            else {
                continue;
            };
            self.stopped_lines
                .insert(id.clone(), [page.into(), was.clone()]);
            let taken = self.taken_by_the_stop(id, before, &line.text);
            if let Some(texts) = self.texts.get_mut(id)
                && let Some(holon) = &texts.sides[Side::Holon as usize]
                && taken
                && planted_faults::fault!(
                    "holon-file-sync::judge-an-edit-stands-after-a-stop-that-took-its-take-in-too",
                    line.text == *was && holon != was && text.get(id) != Some(holon),
                    false
                )
            {
                texts.sides[Side::Holon as usize] = None;
                lost += 1;
            }
            let holon = (self.texts.get(id)).and_then(|t| t.sides[Side::Holon as usize].as_ref());
            let only_took = planted_faults::fault!(
                "holon-file-sync::judge-a-word-that-holon-added-before-a-take-in-goes",
                has_words_of(was, &line.text),
                true
            );
            if holon == Some(&line.text) && line.text != *was && only_took {
                self.taken_before
                    .insert(id.clone(), [page.into(), was.clone()]);
            }
        }
        lost
    }

    /// A person carried `lines`, and the files show `now`.
    pub fn carried_in_open_call(
        &mut self,
        lines: &[crate::world::format::OutlineLine],
        now: &View,
    ) {
        let Some([was, _]) = &self.files_since_rest else {
            return;
        };
        let (was, now) = (places(was), places(now));
        for id in lines.iter().filter_map(|l| l.id.as_ref()) {
            let page = |of: &BTreeMap<_, Place>| of.get(id).map(|line| line.page.clone());
            if page(&was).is_some() && page(&was) == page(&now) {
                self.back_in_open_call.insert(id.clone());
            }
        }
    }

    /// The paste of this line with the text of the last sync may bring back the
    /// words that Holon took.
    pub fn undone_before_a_take_in(&self, id: &str, on: &str, file: &str, holon: &str) -> bool {
        (self.taken_before.get(id))
            .is_some_and(|[page, was]| page != on && was == file && holon != file)
    }

    fn holon_emptied(&mut self, old: &View, new: &View) {
        for line in new.values().flatten() {
            let Some(id) = &line.id else { continue };
            if !line.text.is_empty() {
                self.emptied_lines.remove(id);
                continue;
            }
            let was = (old.values().flatten()).find(|l| l.id.as_ref() == Some(id));
            if let Some(was) = was.filter(|was| !was.text.is_empty()) {
                self.emptied_lines.insert(id.clone(), was.text.clone());
            }
        }
    }

    /// Holon emptied the line when the store had the very text of the last
    /// sync, and the person has that text again: nobody typed a word that Holon
    /// did not see as it took it.
    pub fn emptied_as_synced(&self, id: &str) -> Option<&str> {
        let Texts {
            base,
            sides: [Some(file), Some(holon)],
        } = self.texts.get(id)?
        else {
            return None;
        };
        let seen = planted_faults::fault!(
            "holon-file-sync::judge-a-word-that-holon-never-saw-goes-with-an-emptied-line",
            self.emptied_lines.get(id) == Some(file),
            true
        );
        (holon.is_empty() && file == base && seen).then_some(file)
    }

    /// [`Ledger::went_empty`] with the lines of now.
    pub fn all_went_empty(&self, store: &View) -> BTreeMap<String, String> {
        let mut all = self.went_empty.clone();
        for line in store.values().flatten().filter(|l| l.text.is_empty()) {
            let Some(id) = &line.id else { continue };
            if let Some(text) = self.emptied_as_synced(id) {
                all.insert(id.clone(), text.into());
            }
        }
        all
    }

    /// A take-in of this line on another page than `on` stopped: around a
    /// change of Holon, or the line has the `text` of the last sync again.
    pub fn stopped_elsewhere(&self, id: &str, on: &str, text: &str) -> bool {
        let is_back = planted_faults::fault!(
            "holon-file-sync::judge-a-stopped-take-in-is-no-reason-without-a-change-of-holon",
            (self.stopped_lines.get(id)).is_some_and(|[page, was]| page != on && was == text),
            false
        );
        is_back
            || (self.landed.get(id)).is_some_and(|line| line.stopped && line.page != on)
            || self
                .taken_before
                .get(id)
                .is_some_and(|[page, _]| page != on)
    }

    /// The paste of this line may bring back the words that Holon took.
    pub fn undone_after_stop(&self, id: &str, on: &str, file: &str, holon: &str) -> bool {
        (self.landed.get(id)).is_some_and(|line| {
            planted_faults::fault!(
                "holon-file-sync::judge-words-that-holon-took-come-back-without-a-stop",
                line.stopped,
                true
            ) && line.page != on
                && has_words_of(file, holon)
        })
    }

    /// A person changed what one side shows from `old` to `new`. What a person
    /// changes in the old file of a line goes to the page of the line, and that
    /// file takes no line with it when it goes.
    pub fn did(&mut self, side: Side, old: &View, new: &View) {
        let shown = [old, new].map(tokens);
        let goes = |name: &String| shown[0].contains_key(name) && !shown[1].contains_key(name);
        self.landed_words.retain(|word, _| !goes(word));
        self.late_write_back.retain(|name| !goes(name));
        let comes = |name: &String| !shown[0].contains_key(name) && shown[1].contains_key(name);
        self.only_read.retain(|word, _| !comes(word));
        self.taken_in_then_older.retain(|word, _| !comes(word));
        if side == Side::Outside {
            self.lines_are_cut_beside_old_files(old, new);
            for (page, lines) in old {
                let is =
                    |id| (new.get(page).into_iter().flatten()).any(|l| l.id.as_ref() == Some(id));
                for id in lines
                    .iter()
                    .filter_map(|l| l.id.as_ref())
                    .filter(|id| !is(*id))
                {
                    self.left_a_file
                        .entry(id.clone())
                        .or_default()
                        .insert(page.clone());
                }
            }
            for line in old.values().flatten() {
                let Some(id) = line.id.as_ref().filter(|id| shown[1].contains_key(*id)) else {
                    continue;
                };
                let words = word_list(&line.text).into_iter().filter(|word| goes(word));
                self.taken_out.extend(words.map(|word| (id.clone(), word)));
            }
            self.pasted_and_off.retain(|(id, page)| {
                // A listing comes here too, and nobody acted in it.
                let nobody_acted = planted_faults::fault!(
                    "holon-file-sync::judge-a-listing-shows-a-pasted-line-to-a-person",
                    old.get(page) == new.get(page),
                    false
                );
                let mut shown = old.get(page).into_iter().flatten();
                nobody_acted || !shown.any(|l| l.id.as_ref() == Some(id))
            });
        }
        if side == Side::Holon {
            self.holon_emptied(old, new);
        }
        let [was, is] = [old, new].map(tokens);
        for went in self.went_from.values_mut() {
            went.names.retain(|name| {
                planted_faults::fault!(
                    "holon-file-sync::judge-a-page-is-not-whole-after-its-word-was-changed-in-holon",
                    was.get(name) == is.get(name),
                    true
                )
            });
        }
        let (mut old, mut new) = (old.clone(), new.clone());
        if side == Side::Outside {
            self.typed_titles.retain(|page, _| new.contains_key(page));
        }
        let as_lines = match side {
            Side::Outside => self.as_lines.clone(),
            Side::Holon => BTreeMap::new(),
        };
        for (line, (page, text)) in as_lines {
            let [was, is] = [&mut old, &mut new].map(|view| view.remove(&line));
            let (Some(was), Some(is)) = (was, is) else {
                continue;
            };
            let still = is.clone();
            if was != is {
                let [mut was, mut is] = [was, is]
                    .map(|below| View::from([(page.clone(), section(&line, &text, below))]));
                // A line of the old file can be a page with its own file by
                // now.
                let pages = was[&page]
                    .iter()
                    .filter_map(|l| new.get_key_value(l.id.as_ref()?));
                let pages: View = planted_faults::fault!(
                    "holon-file-sync::judge-an-old-file-of-a-line-hides-the-files-of-its-pages",
                    pages
                        .map(|(id, lines)| (id.clone(), lines.clone()))
                        .collect(),
                    View::new()
                );
                was.extend(pages.clone());
                is.extend(pages);
                self.did_to_pages(side, &was, &is);
                self.both_left(&page);
                // The line can be a page again when this text is taken in.
                if let Some(left) = self.left[side as usize].get_mut(&line) {
                    planted_faults::fault!(
                        "holon-file-sync::judge-the-old-file-of-a-line-is-left-as-it-came-back",
                        left.clone_from(&still),
                        ()
                    );
                } else {
                    planted_faults::fault!(
                        "holon-file-sync::judge-an-edit-in-the-old-file-of-a-line-is-not-of-its-page",
                        self.both_left(&line),
                        ()
                    );
                }
                let ids = |view: &View| -> BTreeSet<String> {
                    view[&page].iter().filter_map(|l| l.id.clone()).collect()
                };
                let (had, has) = (ids(&was), ids(&is));
                let pasted = self.in_old_files.entry(line.clone()).or_default();
                pasted.retain(|id, _| has.contains(id));
                pasted.extend(has.difference(&had).map(|id| (id.clone(), page.clone())));
            }
            self.keep_what_was_pasted(&line, &page, &still, [&mut old, &mut new]);
        }
        self.did_to_pages(side, &old, &new);
    }

    /// A line that a person pasted into the old file of `line` stands on the
    /// page also when it goes at its first place, until the new file shows it
    /// below `line`: from then on the old file does not count.
    fn keep_what_was_pasted(&self, line: &str, page: &str, there: &[Line], views: [&mut View; 2]) {
        let Some(pasted) = self.in_old_files.get(line) else {
            return;
        };
        let below = views[0]
            .get(page)
            .map_or_else(BTreeSet::new, |lines| below(lines, line));
        let stands = |l: &&Line| {
            (l.id.as_ref()).is_some_and(|id| pasted.contains_key(id) && !below.contains(id))
        };
        let kept: Vec<Line> = (there.iter().filter(stands))
            .map(|l| Line {
                depth: 0,
                ..l.clone()
            })
            .collect();
        for view in views {
            if let Some(lines) = view.get_mut(page) {
                lines.extend(kept.iter().cloned());
            }
        }
    }

    /// Nobody knows from one side alone how the lines of the page stand.
    pub fn both_left(&mut self, page: &str) {
        for left in &mut self.left {
            left.insert(page.into(), Vec::new());
        }
    }

    /// What a person took off the page in its file, and Holon still shows
    /// there.
    pub fn off_in_the_file(&self, page: &str, store: &View) -> BTreeSet<String> {
        if self.taken.contains(page) {
            return BTreeSet::new();
        }
        let shown = store
            .get(page)
            .map(|lines| View::from([(page.into(), lines.clone())]));
        let mut off = BTreeSet::from_iter(tokens(&shown.unwrap_or_default()).into_keys());
        off.retain(|t| (self.tokens.get(t)).is_some_and(|t| t.at.is_empty() && t.gone_in_a_file()));
        off
    }

    /// Holon made a line of a page or a page of a line, so what the files
    /// changed on `from` since the last rest stands on `to` now. That only
    /// carries the lines: `off`, see [`Self::off_in_the_file`], stays off.
    pub fn goes_with(&mut self, from: &str, to: &str, off: &BTreeSet<String>) {
        let named =
            (self.names.get(from)).is_some_and(|n| n.given[Side::Outside as usize].is_some());
        if named || self.changed_in_a_file(from) {
            self.both_left(to);
        }
        for token in off {
            let token = self.tokens.get_mut(token).unwrap();
            token.at.clear();
            token.gone_by = Some(Side::Outside);
        }
    }

    /// The old file of the line `page` came back with these lines and went
    /// again, and Holon read nothing of it. Returns how many names it alone
    /// brought.
    pub fn came_and_went_unread(&mut self, page: &str, lines: &[Line]) -> u64 {
        let mut alone = 0;
        for name in tokens(&View::from([(page.into(), lines.to_vec())])).into_keys() {
            let token = self.tokens.get_mut(&name).expect("a file had it");
            if planted_faults::fault!(
                "holon-file-sync::judge-an-old-file-that-came-and-went-unread-is-wanted",
                token.at.iter().eq([page]),
                false
            ) {
                token.at.clear();
                token.gone_by = Some(Side::Outside);
                alone += 1;
            }
        }
        alone
    }

    /// A person took these lines away with the file of their page, and Holon
    /// carried some of them off and back: each page that shows just these lines
    /// again keeps none of them. Returns how many such pages had a wanted one.
    pub fn back_where_the_file_went(&mut self, store: &View) -> u64 {
        let mut pages = 0;
        for (page, lines) in self.taken_lines.clone() {
            if !self.taken.contains(&page) || store.get(&page) != Some(&lines) {
                continue;
            }
            let mut wanted = false;
            for (token, keys) in tokens(&View::from([(page, lines)])) {
                let token = self.tokens.get_mut(&token).unwrap();
                let had = token.at.len();
                token.at.retain(|key| !keys.contains(key));
                if token.at.len() < had {
                    wanted = true;
                    if token.at.is_empty() {
                        token.gone_by = Some(Side::Outside);
                    }
                }
            }
            pages += u64::from(wanted);
        }
        pages
    }

    /// A person deletes the file of `page` with these lines beside `refused`
    /// copies of it.
    pub fn went_beside_refused_copies(
        &mut self,
        page: &str,
        lines: &[Line],
        refused: &BTreeMap<String, Vec<Line>>,
    ) {
        for id in lines.iter().filter_map(|line| line.id.as_ref()) {
            let by_holon = (self.touched.get(id))
                .is_some_and(|by| by[Side::Holon as usize] != Touch::default());
            let lacks = |has: &Vec<Line>| has.iter().all(|l| l.id.as_ref() != Some(id));
            for (copy, _) in refused.iter().filter(|(_, has)| by_holon && lacks(has)) {
                (self.not_in_a_refused_copy.entry(id.clone()).or_default())
                    .insert(copy.clone(), page.into());
            }
        }
    }

    /// A person took this word out of its file, and wants it nowhere.
    pub fn person_took_out(&self, word: &str) -> bool {
        (self.tokens.get(word)).is_some_and(|t| t.at.is_empty() && t.gone_by == Some(Side::Outside))
    }

    /// Holon made this line a page, and the person put it into another file.
    pub fn made_a_page_and_moved(&self, line: &str) -> bool {
        self.made_of_a_line.contains_key(line) && self.moved_in_a_file(line)
    }

    /// The person moved this line since the last rest.
    pub fn moved_in_a_file(&self, line: &str) -> bool {
        (self.touched.get(line)).is_some_and(|sides| sides[Side::Outside as usize].place)
    }

    /// [`Self::made_a_page_and_moved`], and no file lost the pasted line again.
    pub fn made_a_page_and_pasted(&self, line: &str) -> bool {
        let gone = |sides: &[Touch; 2]| sides[Side::Outside as usize].gone;
        self.made_a_page_and_moved(line) && !self.touched.get(line).is_some_and(gone)
    }

    /// This title went: a person took away the file of its page, or gave the
    /// page another title in Holon. A word that they typed at the line that
    /// this page was goes with it, unless `shown` has it at its place.
    pub fn title_went(&mut self, title: &str, side: Side, shown: &[&View]) {
        if planted_faults::fault!(
            "holon-file-sync::judge-a-title-that-the-user-replaces-keeps-its-words",
            false,
            side == Side::Holon
        ) {
            return;
        }
        let shown: Vec<_> = shown.iter().map(|view| tokens(view)).collect();
        for word in word_list(title) {
            let stands = |key: &String| {
                (shown.iter()).any(|t| t.get(&word).is_some_and(|keys| keys.contains(key)))
            };
            if let Some(token) = self
                .tokens
                .get_mut(&word)
                .filter(|t| !t.copied && !t.at.is_empty())
            {
                token.at.retain(stands);
                if token.at.is_empty() {
                    token.gone_by = Some(side);
                }
            }
        }
    }

    /// A page made of a line leaves its word there as a link. The page becomes
    /// a line beside it: both stand. `before`: the store until then. Returns
    /// how many words.
    pub fn title_beside_its_word(&mut self, title: &str, to: &str, before: &View) -> u64 {
        let there = |word: &String| {
            (before.get(to).into_iter().flatten()).any(|l| word_list(&l.text).contains(word))
        };
        let mut count = 0;
        for word in word_list(title)
            .iter()
            .filter(|word| is_word(word) && there(word))
        {
            let token = self.tokens.get_mut(word).expect("a word of the store");
            if token.at.contains(to) {
                token.more += planted_faults::fault!(
                    "holon-file-sync::judge-a-title-beside-its-word-is-a-double",
                    1,
                    0
                );
                count += 1;
            }
        }
        count
    }

    /// The page becomes a line, and these copies of its file stand beside it.
    pub fn copies_of_a_line(&mut self, page: &str, copies: &[String], files: &View) {
        let words = |key: &str| {
            let lines = files.get(key).into_iter().flatten();
            BTreeSet::from_iter(lines.flat_map(|line| word_list(&line.text)))
        };
        let home = words(page);
        let old = copies.iter().flat_map(|copy| words(&copy_key(copy)));
        let old = BTreeSet::from_iter(old.filter(|word| !home.contains(word)));
        self.old_in_a_copy.insert(page.into(), old);
    }

    /// Holon makes this page with this title a line.
    pub fn becomes_a_line(&mut self, page: &str, title: &str) {
        let given = self.names.get(page).map(|names| names.given.clone());
        let name = match given {
            Some([name, None]) => name.filter(|name| name != title),
            _ => None,
        };
        (self.lines_with_a_title).insert(page.into(), (title.into(), name));
    }

    /// OLDTITLEGOES1987: the name that the person gave the file is newer than
    /// the old title. The number of the titles that went.
    pub fn old_titles_go(&mut self, store: &View) -> u64 {
        let mut went = 0;
        for (page, (title, name)) in std::mem::take(&mut self.lines_with_a_title) {
            let Some(name) = name else { continue };
            let has_the_name =
                (store.values().flatten()).any(|l| l.id.as_ref() == Some(&page) && l.text == name);
            let typed =
                (self.touched.get(&page)).is_some_and(|sides| sides[Side::Holon as usize].text);
            if planted_faults::fault!(
                "holon-file-sync::judge-the-old-title-of-a-renamed-page-stays-in-its-line",
                has_the_name && !typed,
                false
            ) {
                self.title_went(&title, Side::Outside, &[store]);
                went += 1;
            }
        }
        went
    }

    /// See [`Self::old_files_off`]. A lost store alone had the line: this start
    /// finds a page without its file, which goes only with a kept copy and a
    /// notice. Returns how many.
    pub fn lines_are_pages_again(&mut self, saved: &View, files: &View) -> u64 {
        let off = std::mem::take(&mut self.old_files_off);
        let (pages, lines): (BTreeSet<_>, BTreeSet<_>) =
            off.into_iter().partition(|page| saved.contains_key(page));
        self.old_files_off = lines;
        for page in &pages {
            let was = View::from([(page.clone(), saved[page].clone())]);
            self.did_to_pages(Side::Outside, &was, &View::new());
            self.file_went(page);
            if !files.contains_key(page) {
                self.off_at_start.extend(was);
            }
        }
        // Only the lost store had moved these lines away from their page.
        if planted_faults::fault!(
            "holon-file-sync::judge-a-move-that-only-the-lost-store-had-counts-after-a-stop",
            true,
            false
        ) {
            let stands = |id: &String| {
                (pages.iter()).any(|page| saved[page].iter().any(|l| l.id.as_ref() == Some(id)))
            };
            self.moved_then_deleted.retain(|id, _| !stands(id));
        }
        pages.len() as u64
    }

    pub fn made_a_page(&mut self, line: &str, of: &str) {
        self.made_of_a_line.insert(line.into(), of.into());
    }

    /// The new pages whose folder has either name of a page that a person gave
    /// another name.
    pub fn either_folder(&self) -> BTreeSet<String> {
        let renamed = |of: &String| {
            (self.names.get(of)).is_some_and(|n| n.given[Side::Outside as usize].is_some())
        };
        (self.made_of_a_line.iter())
            .filter(|(_, of)| renamed(of))
            .map(|(page, _)| page.clone())
            .collect()
    }

    /// See [`Self::stays_beside_its_paste`].
    pub fn is_beside_its_paste(&self, id: &str) -> bool {
        let of = |page: &String| (self.in_old_files.values()).any(|ids| ids.get(id) == Some(page));
        let since_the_rest = (self.cut_in_a_slot.iter())
            .any(|(page, line)| line.id.as_deref() == Some(id) && of(page));
        self.stays_beside_its_paste.contains(id)
            || planted_faults::fault!(
                "holon-file-sync::judge-a-cut-line-is-beside-its-paste-only-at-rest",
                since_the_rest,
                false
            )
    }

    /// Since the last rest, a person changed the file of the page.
    pub fn changed_in_a_file(&self, page: &str) -> bool {
        self.left[Side::Outside as usize].contains_key(page)
    }

    /// See [`Self::cut_beside_old_file`]. The views have the old files of
    /// lines.
    fn lines_are_cut_beside_old_files(&mut self, old: &View, new: &View) {
        let is_line = |view: &View, page: &String| {
            view.values()
                .flatten()
                .any(|line| line.id.as_ref() == Some(page))
        };
        let mut stand = planted_faults::fault!(
            "holon-file-sync::judge-an-old-file-in-an-open-removal-does-not-stand",
            self.off_in_a_removal.clone(),
            BTreeSet::new()
        );
        stand.extend(planted_faults::fault!(
            "holon-file-sync::judge-an-old-file-that-nobody-took-off-does-not-stand",
            new.keys().cloned().collect(),
            BTreeSet::new()
        ));
        self.cut_beside_old_file.retain(|page| stand.contains(page));
        let cut = stand
            .into_iter()
            .filter(|page| is_line(old, page) && !is_line(new, page));
        self.cut_beside_old_file.extend(cut);
    }

    fn did_to_pages(&mut self, side: Side, old: &View, new: &View) {
        self.touch(side, old, new);
        let replaced = self.replaced_by_the_other(side, new).into_iter();
        let mut unwanted: Unwanted = replaced.map(|name| (name, REPLACED)).collect();
        if side == Side::Outside {
            let back = self.back_unseen(new).into_iter();
            unwanted.extend(back.map(|name| (name, BACK_UNSEEN)));
        }
        // It is an act of the person when it stands in one more line.
        let ids_and_words = |l: &Line| word_list(&l.text).into_iter().chain(l.id.clone());
        let all = Vec::from_iter(new.values().flatten().flat_map(ids_and_words));
        unwanted.retain(|name, _| all.iter().filter(|n| *n == name).count() == 1);
        self.changed(side, old, new, &unwanted);
    }

    /// A person typed a word of the text into the file of the page, and Holon
    /// did not have it when its user deleted the page.
    pub fn has_an_own_word(&self, page: &str, text: &str) -> bool {
        let wanted = |w: &String| self.tokens.get(w).is_some_and(|t| t.at.contains(page));
        word_list(text).iter().any(wanted)
    }

    /// Before a program saves the lines `had` of its old window as `saves`: a
    /// line that it did not change has a text that no person typed now.
    pub fn old_window_saves(&mut self, had: &[Line], saves: &[Line]) {
        for line in had.iter().filter(|l| saves.contains(l)) {
            let Some(id) = &line.id else { continue };
            let newer = |l: &Line| l.id == line.id && l.text != line.text;
            let shown = (self.shown_to_holon.iter()).find(|(_, lines)| lines.iter().any(newer));
            if let Some((page, _)) = shown {
                let text = (line.text.clone(), page.clone());
                self.window_texts.insert(id.clone(), text);
            }
        }
    }

    /// The text of a line that only an old window brought into a file, and that
    /// the person then carried to another page.
    pub fn carried_from_a_window(&self, id: &str) -> Option<&str> {
        let (text, _) = self.window_texts.get(id)?;
        self.old_texts.contains(id).then_some(text)
    }

    /// The words of such texts in a kept copy.
    pub fn window_words_in(&self, copy: &str) -> BTreeSet<String> {
        let lines = read_outline(copy).map_or_else(|_| Vec::new(), |outline| outline.lines);
        let of_a_window = |line: &OutlineLine| {
            let text = line
                .id
                .as_ref()
                .and_then(|id| self.carried_from_a_window(id));
            text == Some(line.text.as_str())
        };
        let lines = lines.iter().filter(|line| of_a_window(line));
        lines.flat_map(|line| word_list(&line.text)).collect()
    }

    pub fn texts_from_a_window(&self) -> BTreeMap<String, String> {
        let text = |id: &String| Some((id.clone(), self.carried_from_a_window(id)?.to_string()));
        self.window_texts.keys().filter_map(text).collect()
    }

    pub fn holon_typed(&self, word: &str) -> bool {
        self.typed_in_holon.contains(word)
    }

    /// The last text of this page that a call of Holon ended with has the word.
    pub fn holon_read(&self, page: &str, word: &str) -> bool {
        let lines = self.shown_to_holon.get(page).into_iter().flatten();
        (lines.into_iter()).any(|line| word_list(&line.text).iter().any(|w| w == word))
    }

    /// Makes `file` the text that the window knows, where the window takes a
    /// word away that must live: Holon read or typed it, and this line of the
    /// store does not have it (READISKEPT1987). A word that the file shows and
    /// that the last sync or this line of the store has goes. A word of Holon:
    /// #2082, from the time when its text stands at the path. A word of a
    /// person that Holon took in: OLDWINDOWOVERPERSON1987. Tells which of the
    /// four it met. The first two only for a word of Holon that a text of
    /// `took_off` (those that writes of Holon took off the path in the last 10
    /// minutes) lacks in its line: it lives (#2082). The fifth: a word of Holon
    /// after these 10 minutes; the sixth: a word of another program.
    pub fn before_the_window(
        &mut self,
        page: &str,
        file: &mut Vec<Line>,
        window: &[Line],
        synced: &[Line],
        stored: &[Line],
        took_off: &[Vec<Line>],
    ) -> [bool; 6] {
        let has = |lines: &[Line], word: &String| {
            (lines.iter()).any(|l| word_list(&l.text).contains(word))
        };
        let mut met = [false; 6];
        let mut over_holon = Vec::new();
        let mut only_read = Vec::new();
        file.retain_mut(|line| {
            let of_line = stored.iter().find(|l| l.id == line.id);
            let mut lives = false;
            for word in word_list(&line.text) {
                if has(window, &word) {
                    continue;
                }
                let landed = planted_faults::fault!(
                    "holon-file-sync::judge-an-old-window-takes-a-word-that-only-another-line-has",
                    of_line.is_some_and(|l| word_list(&l.text).contains(&word)),
                    has(stored, &word)
                );
                let of_person = planted_faults::fault!(
                    "holon-file-sync::judge-an-old-window-over-a-person-counts-as-the-limit-of-holon",
                    !self.holon_typed(&word),
                    false
                );
                let brought = |off: &Vec<Line>| {
                    let of_line = off.iter().find(|l| l.id == line.id);
                    of_line.is_none_or(|l| !word_list(&l.text).contains(&word))
                };
                let over = (has(synced, &word) || landed) && !(landed && of_person);
                if over && self.holon_typed(&word) && took_off.iter().any(brought) {
                    met[usize::from(!has(synced, &word))] = true;
                    lives = true;
                    over_holon.push(word.clone());
                } else if over && self.holon_typed(&word) {
                    met[4] = true;
                } else if over {
                    met[5] = true;
                } else if landed && of_person {
                    met[3] = true;
                } else if planted_faults::fault!(
                    "holon-file-sync::judge-an-old-window-takes-a-word-that-was-only-read",
                    self.holon_read(page, &word) || self.holon_typed(&word) && has(stored, &word),
                    false
                ) {
                    met[2] = true;
                    lives = true;
                    if of_person {
                        only_read.push((word, (page.to_string(), false)));
                    }
                }
            }
            if !lives {
                return true;
            }
            let old = window.iter().find(|l| l.id == line.id);
            old.inspect(|old| line.text.clone_from(&old.text)).is_some()
        });
        self.only_read.extend(only_read);
        self.over_holon.extend(over_holon);
        met
    }

    /// TAKENINTHENOLDER1987: a look read this text of the file of `page`. It is
    /// the newer act of the person for each word that `store` has by now.
    pub fn file_text_was_read(&mut self, page: &str, lines: &[Line], store: &View) {
        let has = |lines: &[Line], word: &String| {
            (lines.iter()).any(|l| word_list(&l.text).contains(word))
        };
        let stored = store.get(page).map_or(&[][..], Vec::as_slice);
        self.only_read.retain(|word, (of, looked)| {
            if of != page {
                return true;
            }
            if has(lines, word) {
                return false;
            }
            if has(stored, word) {
                self.taken_in_then_older.insert(word.clone(), *looked);
                return false;
            }
            *looked = true;
            true
        });
    }

    pub fn holon_looked(&mut self, page: &str, lines: Option<Vec<Line>>) {
        for name in (lines.iter().flatten()).flat_map(names_of_line) {
            self.out_by_person.remove(&name);
        }
        // From now on Holon takes it for the text of the person.
        let seen = |id: &String, text: &String| {
            let mut lines = lines.iter().flatten();
            lines.any(|l| l.id.as_ref() == Some(id) && l.text == *text)
        };
        (self.window_texts).retain(|id, (text, home)| *home != page || !seen(id, text));
        if let Some(shown) = &lines {
            let gone = |l: &Line| l.id.is_some() && shown.iter().all(|s| s.id != l.id);
            let left = (self.left_file.iter()).filter(|(of, line)| of == page && gone(line));
            (self.seen_gone).extend(left.filter_map(|(_, line)| line.id.clone()));
        }
        match lines {
            Some(lines) => _ = self.shown_to_holon.insert(page.into(), lines),
            None => _ = self.shown_to_holon.remove(page),
        }
    }

    /// UNDOLINE1987: what Holon took away from the lines that stand in their
    /// file as Holon last saw them there. Their return is no act of the person.
    fn back_unseen(&self, new: &View) -> BTreeSet<String> {
        let (seen, is) = (places(&self.shown_to_holon), places(new));
        let as_seen = |page: &String, line: &Line| {
            let Some(id) = &line.id else { return false };
            let shown = self.shown_to_holon.get(page).into_iter().flatten();
            let mut shown = shown.filter(|l| l.id == line.id);
            shown.next().is_some_and(|l| l.text == line.text)
                && seen.contains_key(id)
                && is.contains_key(id)
                && same_place(id, &seen, &is)
        };
        (new.iter())
            .flat_map(|(page, lines)| lines.iter().map(move |line| (page, line)))
            .filter(|(page, line)| as_seen(page, line))
            .flat_map(|(_, line)| word_list(&line.text).into_iter().chain(line.id.clone()))
            .filter(|name| self.holon_deleted(name) && !self.tokens[name].copied)
            .collect()
    }

    /// The words that nobody wants any more and that this side carries with a
    /// line that it did not edit: the other side gave the line a new text.
    fn replaced_by_the_other(&self, side: Side, new: &View) -> BTreeSet<String> {
        let ids = || new.values().flatten().filter_map(|l| l.id.as_ref());
        let other = [Side::Holon, Side::Outside][side as usize];
        // The line lives on with the text that this side has.
        let deleted = |id: &String| {
            (self.tokens.get(id)).is_some_and(|t| t.at.is_empty() && t.gone_by == Some(other))
        };
        let mut out = BTreeSet::new();
        for line in new.values().flatten() {
            let Some(id) = line.id.as_ref().filter(|id| !deleted(id)) else {
                continue;
            };
            let Some(Texts { base, sides }) = self.texts.get(id) else {
                continue;
            };
            let [own, Some(other)] = [&sides[side as usize], &sides[1 - side as usize]] else {
                continue;
            };
            // The person cut it with the new text and pasted the old one.
            let left = |(_, l): &(String, Line)| l.id.as_ref() == Some(id) && l.text != line.text;
            if self.left_file.iter().any(left) {
                continue;
            }
            if own.is_some() || line.text != *base || ids().filter(|i| *i == id).count() > 1 {
                continue;
            }
            let other = word_list(other);
            // Limit #2082 takes only words whose records were saved.
            let saved = |word: &String| {
                planted_faults::fault!(
                    "holon-file-sync::judge-a-word-that-no-rest-had-goes-with-a-move",
                    side == Side::Outside || self.stood_at_rest.contains(word),
                    true
                )
            };
            let unwanted = |word: &String| {
                !other.contains(word)
                    && saved(word)
                    && (self.tokens.get(word)).is_some_and(|t| t.at.is_empty() && !t.copied)
            };
            out.extend(word_list(base).into_iter().filter(unwanted));
        }
        out
    }

    fn changed(&mut self, side: Side, old: &View, new: &View, unwanted: &Unwanted) {
        let mut stay = BTreeSet::new();
        if side == Side::Outside {
            for (page, line) in &self.cut_in_a_slot {
                let id = line.id.as_ref().expect("a line that Holon knows");
                let text = |view: &View| {
                    let line = view.get(page)?.iter().find(|l| l.id.as_ref() == Some(id))?;
                    Some(line.text.clone())
                };
                if let (Some(was), Some(is)) = (text(old), text(new))
                    && was != is
                {
                    let typed = [id.clone(), page.clone()];
                    self.typed_where_it_was_put_back.insert(typed);
                }
            }
            stay = self.deleted_in_the_old_file(old, new);
            let shown = old.values().chain(new.values()).flatten();
            self.shown_ids
                .extend(shown.filter_map(|line| line.id.clone()));
            self.lines_left(old, new);
            // A listing tells of files that went, also when none did.
            if planted_faults::fault!(
                "holon-file-sync::judge-a-listing-is-the-last-save-of-the-person",
                old != new,
                true
            ) {
                let first = || [old.clone(), new.clone()];
                self.files_since_rest.get_or_insert_with(first)[1] = new.clone();
            }
            self.originals_for_pastes(old, new);
            self.want_deleted_lines_that_moved(old, new);
        }
        if side == Side::Holon {
            self.may_double.extend(words_near_a_change(old, new));
            let stands = |id: &String| {
                new.contains_key(id) || new.values().flatten().any(|l| l.id.as_ref() == Some(id))
            };
            self.moved_then_deleted.retain(|id, _| stands(id));
        }
        for page in old.keys().chain(new.keys()).filter(|key| is_page(key)) {
            let changed = old.get(page) != new.get(page);
            if changed && side == Side::Outside && self.show_an_old_text.contains(page) {
                *self.excused.entry(ACT_IN_AN_OLDER_TEXT).or_default() += 1;
            }
            match new.get(page) {
                now if now == old.get(page) => {}
                Some(lines) => _ = self.left[side as usize].insert(page.clone(), lines.clone()),
                None => _ = self.left[side as usize].remove(page),
            }
        }
        if side == Side::Holon {
            self.off_at_start.retain(|page, _| new.contains_key(page));
        }
        for page in old.keys().chain(new.keys()).filter(|key| is_page(key)) {
            let [old, new] = [old, new].map(|v| v.get(page).map_or(vec![], |l| blocks_of(l)));
            if old == new {
                continue;
            }
            let wanted = self.blocks.entry(page.clone()).or_default();
            for (above, text) in old {
                // Holon typed a word into the headline since the file showed
                // it, or since the person put the block there.
                let grew = |b: &PlacedBlock| {
                    let since_the_file = planted_faults::fault!(
                        "holon-file-sync::judge-a-block-stays-where-its-headline-was-cut",
                        headline_grew(&above, &b.0),
                        false
                    );
                    let since_the_paste = planted_faults::fault!(
                        "holon-file-sync::judge-a-block-stays-below-the-headline-of-its-paste",
                        headline_grew(&b.0, &above),
                        false
                    );
                    b.1 == text && (since_the_file || since_the_paste)
                };
                let exact = wanted.iter().position(|b| b.0 == above && b.1 == text);
                if let Some(at) = exact.or_else(|| wanted.iter().position(grew)) {
                    wanted.remove(at);
                }
            }
            wanted.extend(
                new.into_iter()
                    .filter(|b| !wanted.contains(b))
                    .collect::<Vec<_>>(),
            );
            wanted.sort();
        }
        let mut answered: BTreeSet<String> = BTreeSet::new();
        if side == Side::Outside {
            answered.extend(old.keys().filter(|page| !new.contains_key(*page)).cloned());
            for (page, lines) in new
                .iter()
                .filter(|(page, lines)| old.get(*page) != Some(*lines))
            {
                match lines.is_empty() {
                    true => _ = self.emptied.insert(page.clone()),
                    false => {
                        self.emptied.remove(page);
                        answered.insert(page.clone());
                    }
                }
            }
        }
        self.cut_before_its_id
            .retain(|_, page| old.get(page) == new.get(page));
        let (old_view, new_view) = (old, new);
        // Of each word of which a person made a second one.
        let stand = |tokens: &BTreeMap<String, Token>, view: &View| {
            let mut stand: BTreeMap<String, usize> = BTreeMap::new();
            for word in view.values().flatten().flat_map(|l| word_list(&l.text)) {
                if tokens.get(&word).is_some_and(|token| token.copied) {
                    *stand.entry(word).or_default() += 1;
                }
            }
            stand
        };
        let stood = stand(&self.tokens, old);
        let stands = stand(&self.tokens, new);
        let pages: BTreeMap<String, usize> = (stood.keys())
            .map(|word| (word.clone(), self.tokens[word].pages()))
            .collect();
        let (old, new) = (tokens(old), tokens(new));
        let off = match side {
            Side::Holon => self.moved_after_it_was_taken_off(old_view, &old, &new),
            Side::Outside => BTreeSet::new(),
        };
        self.moved_without_a_word += off.len() as u64;
        // Holon cannot see which came first, its move or the text in the file.
        let is_off = |line: &&Line| word_list(&line.text).iter().any(|word| off.contains(word));
        for (page, line) in
            (old_view.iter()).flat_map(|(p, lines)| lines.iter().map(move |l| (p, l)))
        {
            let Some(id) = line.id.as_ref().filter(|_| is_off(&line)) else {
                continue;
            };
            let stays = (new_view.get(page)).is_some_and(|now| now.iter().any(|l| l.id == line.id));
            if planted_faults::fault!(
                "holon-file-sync::judge-a-move-after-the-older-text-gives-no-reason-for-a-copy",
                !stays,
                false
            ) {
                let mut left = word_list(&line.text);
                left.retain(|word| !off.contains(word));
                let texts = [left.join(" "), line.text.clone()];
                self.older_in_its_old_file.insert(id.clone(), texts);
            }
        }
        for (token, keys) in old.iter().filter(|(token, _)| !off.contains(*token)) {
            let entry = || Token {
                at: keys.clone(),
                ..Token::default()
            };
            self.tokens.entry(token.clone()).or_insert_with(entry);
            let left = new.get(token).cloned().unwrap_or_default();
            for key in keys.difference(&left) {
                if side == Side::Outside {
                    self.cut.insert((token.clone(), key.clone()));
                    self.out_by_person.insert(token.clone());
                    if !is_word(token) && token != key {
                        self.news.entry((token.clone(), key.clone())).or_default();
                    }
                }
                let here = self.tokens[token].at.contains(key);
                if stay.contains(token) && is_page(key) && !here && !self.tokens[token].copied {
                    (self.stay_with_the_move).insert(token.clone(), key.clone());
                    continue;
                }
                self.remove(token, key, side, &left);
            }
        }
        if side == Side::Outside {
            // The pasted line goes again, before a file showed the words.
            let gone = |(id, key): &(String, String)| {
                old.get(id).is_some_and(|keys| keys.contains(key))
                    && !new.get(id).is_some_and(|keys| keys.contains(key))
            };
            let lines: Vec<_> = self
                .pasted_older
                .keys()
                .filter(|l| gone(l))
                .cloned()
                .collect();
            for line in lines {
                for word in &self.pasted_older.remove(&line).unwrap() {
                    if self.tokens[word].at.contains(&line.1) {
                        let left = new.get(word).cloned().unwrap_or_default();
                        self.remove(word, &line.1, side, &left);
                    }
                }
            }
        }
        if side == Side::Outside {
            self.cut_after_the_paste(new_view);
        }
        for (token, keys) in new.iter().filter(|(token, _)| !off.contains(*token)) {
            let had = old.get(token).cloned().unwrap_or_default();
            if side == Side::Outside && self.only_carried(token, keys, new_view) {
                self.carried_old_words += 1;
                continue;
            }
            if side == Side::Outside && is_word(token) {
                self.pasted_before_the_cut(token, keys.difference(&had), new_view);
            }
            if side == Side::Holon && is_word(token) && !self.tokens.contains_key(token) {
                self.typed_in_holon.insert(token.clone());
            }
            if side == Side::Outside && !keys.is_subset(&had) {
                self.out_by_person.remove(token);
            }
            // The person cut the line to put it here: one of the two moves
            // holds.
            if side == Side::Outside
                && keys.difference(&had).any(|key| is_page(key))
                && planted_faults::fault!(
                    "holon-file-sync::judge-a-line-pasted-elsewhere-stays-where-holon-moved-it-too",
                    true,
                    false
                )
                && let Some(old_page) = self.stay_with_the_move.remove(token)
            {
                self.remove(token, &old_page, side, &BTreeSet::new());
            }
            let entry = self.tokens.entry(token.clone()).or_default();
            let gone = entry.at.is_empty() && entry.gone_by == Some(Side::Holon);
            if gone && side == Side::Outside && !is_word(token) {
                self.came_back.insert(token.clone());
            }
            match unwanted.get(token) {
                None if keys.is_subset(&had) => {}
                None => {
                    entry.at.extend(keys.difference(&had).cloned());
                    // The question was not about the word at this place.
                    entry.may_go = false;
                }
                Some(why) if is_word(token) && !keys.is_subset(&had) => {
                    *self.excused.entry(why).or_default() += 1;
                }
                Some(_) => {}
            }
        }
        for (name, token) in self.tokens.iter_mut().filter(|(_, token)| token.asked) {
            for page in token.at.intersection(&answered) {
                token.may_go = planted_faults::fault!(
                    "holon-file-sync::judge-a-word-pasted-elsewhere-goes-with-the-answer",
                    !new.contains_key(name),
                    !new.get(name).is_some_and(|keys| keys.contains(page))
                );
            }
        }
        if side == Side::Holon {
            // One of two went to the page of the other one: both still stand.
            for (word, had) in &pages {
                let token = self.tokens.get_mut(word).expect("a word of the store");
                if stands.get(word) == stood.get(word) {
                    token.more += had.saturating_sub(token.pages());
                }
            }
        }
    }

    /// CARRIEDOLDWORD1987: Holon replaced the word, and the person only carried
    /// its line, with the text that both sides had seen.
    fn only_carried(&self, word: &str, keys: &BTreeSet<String>, new: &View) -> bool {
        let replaced = |t: &Token| t.at.is_empty() && t.gone_by == Some(Side::Holon) && !t.copied;
        let has = |text: &str| word_list(text).iter().any(|w| w == word);
        let carried = |line: &Line| {
            let Some(id) = &line.id else { return false };
            let cut = |(_, was): &(String, Line)| was.id == line.id && was.text == line.text;
            let stands = |t: &[Touch; 2]| !t[Side::Holon as usize].gone;
            self.left_file.iter().any(cut)
                && self.touched.get(id).is_some_and(stands)
                && self.texts.get(id).is_some_and(|texts| {
                    let holon = texts.sides[Side::Holon as usize].as_ref();
                    texts.base == line.text && holon.is_some_and(|text| !has(text))
                })
        };
        is_word(word)
            && self.tokens.get(word).is_some_and(replaced)
            && (keys.iter().flat_map(|key| &new[key]))
                .filter(|line| has(&line.text))
                .all(carried)
    }

    /// The line of a word that Holon replaced comes into the file of `keys` and
    /// still stands in another one: the person can cut it there later.
    fn pasted_before_the_cut<'a>(
        &mut self,
        word: &str,
        keys: impl Iterator<Item = &'a String>,
        new: &View,
    ) {
        let replaced = |t: &Token| t.at.is_empty() && t.gone_by == Some(Side::Holon) && !t.copied;
        if !self.tokens.get(word).is_some_and(replaced) {
            return;
        }
        for key in keys.filter(|key| is_page(key)) {
            for line in &new[key] {
                let Some(id) = &line.id else { continue };
                let elsewhere = (new.iter().filter(|(k, _)| is_page(k) && *k != key))
                    .any(|(_, lines)| lines.iter().any(|l| l.id.as_ref() == Some(id)));
                let as_both_saw = self.texts.get(id).is_some_and(|t| t.base == line.text);
                if elsewhere && as_both_saw && word_list(&line.text).iter().any(|w| w == word) {
                    let line = (id.clone(), key.clone());
                    (self.pasted_replaced.entry(line).or_default()).insert(word.into());
                }
            }
        }
    }

    /// CARRIEDOLDWORD1987 with the paste first: the line has left the other
    /// file now, so the person only carried the words that Holon had replaced.
    fn cut_after_the_paste(&mut self, new: &View) {
        let stands = |id: &String, page: &dyn Fn(&String) -> bool| {
            (new.iter().filter(|(key, _)| is_page(key) && page(key)))
                .any(|(_, lines)| lines.iter().any(|l| l.id.as_ref() == Some(id)))
        };
        let lines = std::mem::take(&mut self.pasted_replaced);
        for ((id, key), words) in lines {
            if stands(&id, &|page| *page != key) {
                self.pasted_replaced.insert((id, key), words);
            } else if stands(&id, &|page| *page == key) {
                for word in &words {
                    let token = self.tokens.get_mut(word).expect("a word of a file");
                    self.carried_old_words += u64::from(token.at.remove(&key));
                    if token.at.is_empty() {
                        token.gone_by = Some(Side::Holon);
                    }
                }
            }
        }
    }

    /// Holon changed `old` to `new` while the files showed `files`.
    pub fn pastes_changed(&mut self, files: &View, old: &View, new: &View) {
        let has = |lines: &[Line], id: &Option<String>| lines.iter().any(|l| l.id == *id);
        for (page, lines) in old {
            let Some(shown) = files.get(page) else {
                continue;
            };
            let stay = new.get(page).map_or(&[][..], Vec::as_slice);
            let same = |l: &Line| stay.iter().any(|s| s.id == l.id && s.text == l.text);
            for line in lines.iter().filter(|l| !same(l) && !has(shown, &l.id)) {
                let originals = (shown.iter())
                    .filter(|l| l.text == line.text && l.id.is_some() && !has(lines, &l.id));
                self.changed_pastes.extend(
                    originals.map(|l| (page.clone(), l.id.clone().unwrap(), l.text.clone())),
                );
            }
        }
    }

    fn originals_for_pastes(&mut self, old: &View, new: &View) {
        let shows = |view: &View, (page, id, _): &Paste| {
            (view.get(page)).is_some_and(|ls| ls.iter().any(|l| l.id.as_ref() == Some(id)))
        };
        for paste in self.changed_pastes.clone() {
            match (shows(old, &paste), shows(new, &paste)) {
                (true, false) => _ = self.pastes_out.insert(paste),
                (false, true) => {
                    self.changed_pastes.remove(&paste);
                    let (page, id, text) = &paste;
                    let same = |l: &Line| l.id.as_ref() == Some(id) && l.text == *text;
                    if self.pastes_out.remove(&paste) && new[page].iter().any(same) {
                        let words = word_list(text).into_iter();
                        (self.in_place_of_its_paste).extend(words.map(|w| (w, page.clone())));
                    }
                }
                _ => {}
            }
        }
    }

    /// Holon looked at the file of this page.
    pub fn file_was_read(&mut self, page: &str) {
        self.pastes_out.retain(|(of, ..)| of != page);
    }

    /// A program brings `lines` as the whole text of `page`. Holon had put some
    /// of them back into the file, so [`Self::did`] sees no change of them.
    /// Returns whether a program had taken one of them out before.
    pub fn brings_again(&mut self, page: &str, lines: &[Line]) -> bool {
        let mut again = false;
        for name in tokens(&View::from([(page.into(), lines.to_vec())])).keys() {
            let token = self.tokens.get_mut(name).expect("a word of a file");
            if token.at.is_empty() && token.gone_by == Some(Side::Outside) {
                token.at.insert(page.into());
                again = true;
            }
        }
        again
    }

    /// The words of `off` that a person typed over in these lines go along with
    /// no line: Holon moved the old text, and the person's one stands. Returns
    /// how many.
    pub fn typed_over_go(&mut self, lines: &View, off: &BTreeSet<String>) -> u64 {
        let mut went = 0;
        for line in lines.values().flatten() {
            let texts = line.id.as_ref().and_then(|id| self.texts.get(id));
            let Some(typed) = texts.and_then(|t| t.sides[Side::Outside as usize].as_ref()) else {
                continue;
            };
            let typed = word_list(typed);
            for word in word_list(&line.text) {
                let taken_out = planted_faults::fault!(
                    "holon-file-sync::judge-each-word-of-a-moved-line-was-typed-over",
                    off.contains(&word),
                    true
                );
                if taken_out && !typed.contains(&word) {
                    self.tokens.get_mut(&word).unwrap().at.clear();
                    went += 1;
                }
            }
        }
        went
    }

    /// A person edited the line `was` in one file, which has the text `now`.
    /// Holon moved this line since the last rest, and its new file showed the
    /// old words too: they went from both. Returns how many.
    pub fn edited_beside_its_new_place(&mut self, was: &Line, now: &str) -> u64 {
        let Some(id) = &was.id else { return 0 };
        let moved = (self.touched.get(id)).is_some_and(|sides| sides[Side::Holon as usize].place);
        let two = self.tokens.get(id).is_some_and(|line| line.copied);
        if planted_faults::fault!(
            "holon-file-sync::judge-a-word-typed-over-at-the-old-place-of-its-line-is-wanted",
            !moved || two,
            true
        ) {
            return 0;
        }
        let now = word_list(now);
        let mut went = 0;
        for word in word_list(&was.text).iter().filter(|w| !now.contains(w)) {
            let token = self.tokens.get_mut(word).expect("a word of a file");
            if !token.copied && !token.at.is_empty() {
                token.at.clear();
                token.gone_by = Some(Side::Outside);
                went += 1;
            }
        }
        went
    }

    /// An undo put the line back on `page`, with `text` in it and in the lines
    /// below it. `files`: what the files show.
    pub fn move_was_undone(&mut self, id: &str, page: &str, text: &[Line], files: &View) {
        let shows = |lines: &[Line]| lines.iter().any(|l| l.id.as_deref() == Some(id));
        let how = self.moved_then_deleted.get(id).copied();
        match how {
            Some(MovedThenDeleted::Alone) => {
                for name in text.iter().flat_map(names_of_line) {
                    let Some(token) = self.tokens.get_mut(&name) else {
                        continue;
                    };
                    if !token.copied && token.at.remove(page) && token.at.is_empty() {
                        token.gone_by = Some(Side::Outside);
                    }
                }
                self.moved_then_deleted.remove(id);
            }
            Some(MovedThenDeleted::WithItsFile) => _ = self.moved_then_deleted.remove(id),
            Some(MovedThenDeleted::BesideTheNewFile | MovedThenDeleted::BesideItsOwnFile) => {}
            None => {
                let on = files
                    .iter()
                    .filter(|(key, lines)| is_page(key) && shows(lines));
                if on.map(|(key, _)| key.as_str()).eq([page]) {
                    self.moves_put_back.insert(id.into(), page.into());
                }
            }
        }
    }

    /// See [`Self::moved_then_deleted`]. Returns the words of the lines that no
    /// other file showed.
    fn deleted_in_the_old_file(&mut self, old: &View, new: &View) -> BTreeSet<String> {
        let mut words = BTreeSet::new();
        self.moved_then_deleted.retain(|id, how| {
            *how != MovedThenDeleted::BesideItsOwnFile
                || !old.contains_key(id)
                || new.contains_key(id)
        });
        let shows = |lines: &[Line], id: &str| lines.iter().any(|l| l.id.as_deref() == Some(id));
        for (page, was) in old.iter().filter(|(key, _)| is_page(key)) {
            let is = new.get(page).map_or(&[][..], Vec::as_slice);
            let mut gone_above = None;
            let mut unshown = false;
            for line in was {
                if gone_above.is_some_and(|depth| line.depth > depth) {
                    if unshown && line.id.as_ref().is_some_and(|id| !shows(is, id)) {
                        words.extend(word_list(&line.text));
                    }
                    continue;
                }
                gone_above = None;
                let Some(id) = line.id.as_ref().filter(|id| !shows(is, id)) else {
                    continue;
                };
                let moved = (self.touched.get(id)).is_some_and(|t| t[Side::Holon as usize].place);
                // The stop took the move, so the line stood only here.
                let moved = moved
                    && planted_faults::fault!(
                        "holon-file-sync::judge-a-move-that-a-stop-took-back-still-counts",
                        self.lost_moves.get(id) != Some(page),
                        true
                    )
                    && self.moves_put_back.get(id) != Some(page);
                let lives_elsewhere = self.tokens.get(id).is_some_and(|token| {
                    !token.copied && !token.at.is_empty() && !token.at.contains(page)
                });
                if moved && lives_elsewhere {
                    gone_above = Some(line.depth);
                    let mut others = new.iter().filter(|(key, _)| is_page(key) && *key != page);
                    let how = if others.any(|(_, lines)| shows(lines, id)) {
                        MovedThenDeleted::BesideTheNewFile
                    } else if planted_faults::fault!(
                        "holon-file-sync::judge-a-page-with-its-own-file-owes-a-notice-for-its-old-line",
                        new.contains_key(id),
                        false
                    ) {
                        MovedThenDeleted::BesideItsOwnFile
                    } else if planted_faults::fault!(
                        "holon-file-sync::judge-a-deleted-file-owes-a-notice-for-each-moved-line",
                        !new.contains_key(page),
                        false
                    ) {
                        MovedThenDeleted::WithItsFile
                    } else {
                        MovedThenDeleted::Alone
                    };
                    unshown = planted_faults::fault!(
                        "holon-file-sync::judge-the-words-of-a-moved-line-go-with-its-old-file",
                        !matches!(
                            how,
                            MovedThenDeleted::BesideTheNewFile | MovedThenDeleted::BesideItsOwnFile
                        ),
                        false
                    );
                    if unshown {
                        words.extend(word_list(&line.text));
                    }
                    self.moved_then_deleted.insert(id.clone(), how);
                } else {
                    self.moved_then_deleted.remove(id);
                }
            }
            for line in is
                .iter()
                .filter_map(|l| l.id.as_ref())
                .filter(|id| !shows(was, id))
            {
                self.moved_then_deleted.remove(line);
            }
        }
        words
    }

    /// The title that a person typed into the file of a page that is a line
    /// now, when nobody gave this line another text or name after it.
    pub fn title_of_line(&self, id: &str) -> Option<&String> {
        let title = self.typed_titles.get(id)?;
        let [outside, holon] = &self.names.get(id)?.given;
        let typed = self
            .touched
            .get(id)
            .is_some_and(|sides| sides.iter().any(|t| t.text));
        (outside.as_ref() == Some(title) && holon.is_none() && !typed).then_some(title)
    }

    /// `shown`: where this side still has it.
    fn remove(&mut self, token: &str, key: &str, side: Side, shown: &BTreeSet<String>) {
        let token = self.tokens.get_mut(token).unwrap();
        let was_wanted = !token.at.is_empty();
        let had_page = token.pages() > 0;
        // The other side moved it, and this one did not see that yet.
        let unseen = planted_faults::fault!(
            "holon-file-sync::judge-a-moved-line-goes-with-its-old-file",
            token.at.is_disjoint(shown),
            true
        );
        if !token.at.remove(key) && is_page(key) && !token.copied && token.pages() == 1 && unseen {
            token.at.retain(|key| !is_page(key));
        }
        token.one_went |= token.copied;
        if token.at.is_empty() && (was_wanted || token.lost || side == Side::Holon) {
            token.gone_by = Some(side);
            token.may_return = false;
        } else if planted_faults::fault!(
            "holon-file-sync::judge-nobody-deleted-a-line-that-a-copy-still-shows",
            is_page(key) && token.pages() == 0,
            false
        ) && planted_faults::fault!(
            "holon-file-sync::judge-a-line-that-holon-deleted-goes-again-with-its-old-file",
            had_page,
            true
        ) {
            token.gone_by = Some(side);
        }
    }

    fn touch(&mut self, side: Side, old: &View, new: &View) {
        // While Holon moves a line, two files show it: the change is in one.
        let changed = |page: &String| old.get(page) != new.get(page);
        let in_changed: BTreeSet<_> = (old.iter())
            .filter(|(page, _)| is_page(page) && changed(page))
            .flat_map(|(_, lines)| lines.iter().filter_map(|l| l.id.as_ref()))
            .collect();
        let shown = |view: &View| {
            let (changed, same): (View, View) =
                (view.clone().into_iter()).partition(|(page, _)| changed(page));
            let mut shown = places(&same);
            shown.retain(|id, _| !in_changed.contains(id));
            shown.extend(places(&changed));
            shown
        };
        let (was, is) = (shown(old), shown(new));
        let typed = typed_lines(old, new);
        for (id, [old, now]) in &typed {
            let texts = self.texts.entry(id.clone()).or_default();
            // This side has seen the text of the other one.
            let seen = texts.sides[1 - side as usize].take_if(|text| *text == *old);
            if seen.is_some() || texts.sides == [None, None] {
                texts.base = old.clone();
            }
            texts.sides[side as usize] = Some(now.clone());
        }
        if side == Side::Holon {
            for (id, place) in was.iter().filter(|(id, _)| !is.contains_key(*id)) {
                let words = word_list(&place.text).into_iter();
                (self.gone_in_holon).extend(words.map(|word| (word, id.clone())));
            }
        }
        let there = places(new);
        if side == Side::Holon {
            let page = |view: &Places, id: &String| view.get(id).map(|p| p.page.clone());
            let comes = |id: &String| is.contains_key(id) && page(&is, id) != page(&was, id);
            self.lost_moves.retain(|id, _| !comes(id));
        }
        let off = was.keys().filter(|id| !is.contains_key(*id));
        let off = off.filter(|id| there.contains_key(*id) || new.contains_key(*id));
        self.deleted_in_one_file.extend(off.cloned());
        let mut mark = |id: &str, set: &dyn Fn(&mut Touch)| {
            set(&mut self.touched.entry(id.into()).or_default()[side as usize])
        };
        let below = |mark: &mut Mark<'_>, of: &Place| {
            of.above.iter().for_each(|id| mark(id, &|t| t.below = true));
        };
        for id in was.keys().filter(|id| is.contains_key(*id)) {
            if other_order(id, &was, &is) {
                mark(id, &|t| t.order = true);
            }
        }
        for (id, place) in &was {
            match is.get(id) {
                None if new.contains_key(id) && !old.contains_key(id) => {
                    mark(id, &|t| t.place = true)
                }
                None => mark(id, &|t| t.gone = true),
                Some(_) if typed.contains_key(id) => mark(id, &|t| t.text = true),
                Some(_) if same_place(id, &was, &is) => continue,
                Some(_) => {}
            }
            if is.contains_key(id) && !same_place(id, &was, &is) {
                mark(id, &|t| t.place = true);
                below(&mut mark, &is[id]);
            }
            below(&mut mark, place);
        }
        for (id, place) in is.iter().filter(|(id, _)| was.contains_key(*id)) {
            let changed = |up: &String| {
                was.contains_key(up)
                    && is.contains_key(up)
                    && (!same_place(up, &was, &is) || other_order(up, &was, &is))
            };
            if place.above.iter().any(changed) {
                mark(id, &|t| t.along = true);
            }
        }
        for (id, place) in is.iter().filter(|(id, _)| !was.contains_key(*id)) {
            // The second half of a cut and paste.
            mark(id, &|t| (t.place, t.gone) = (true, false));
            below(&mut mark, place);
        }
        for (page, lines) in old.iter().filter(|(key, _)| is_page(key)) {
            match new.get(page) {
                None if is.contains_key(page) => {}
                None => mark(page, &|t| t.gone = true),
                Some(now) if now != lines => {
                    mark(page, &|t| t.below = true);
                    // The parents of new lines without an id.
                    for (n, _) in now.iter().enumerate().filter(|(_, l)| l.id.is_none()) {
                        let mut depth = now[n].depth;
                        for line in now[..n].iter().rev().filter(|l| l.id.is_some()) {
                            if line.depth < depth {
                                depth = line.depth;
                                mark(line.id.as_ref().unwrap(), &|t| t.below = true);
                            }
                        }
                    }
                }
                Some(_) => {}
            }
        }
    }

    /// A person pastes these lines into a file that shows `there`.
    pub fn also_pasted(&mut self, there: &[Line], lines: &[Line]) {
        let there = BTreeSet::from_iter(there.iter().flat_map(|l| word_list(&l.text)));
        for word in lines.iter().flat_map(|l| word_list(&l.text)) {
            if there.contains(&word) {
                self.tokens.get_mut(&word).expect("a word of a file").more += 1;
            }
        }
    }

    /// A person moved the lines of `cut` to another file, with the texts that
    /// `now` has. Returns how many words of `cut` the pasted texts lack: those
    /// that the store must keep, those that the store lost at a stop, and those
    /// of Holon that the old window took (#2082): they stood in `at_paste`, the
    /// file of the line at the paste, and `synced`, its last sync, lacks them.
    pub fn moved_with_old_texts(
        &mut self,
        cut: &[Line],
        now: &View,
        at_paste: &[Line],
        synced: &[Line],
    ) -> [u64; 3] {
        let has = |lines: &[Line], id: &Option<String>, word: &String| {
            (lines.iter()).any(|l| l.id == *id && word_list(&l.text).contains(word))
        };
        let mut lacks = [0; 3];
        for line in cut.iter().filter(|l| l.id.is_some()) {
            for (key, lines) in now.iter().filter(|(key, _)| is_page(key)) {
                let Some(pasted) = lines.iter().find(|l| l.id == line.id) else {
                    continue;
                };
                let mut words = BTreeSet::from_iter(word_list(&line.text));
                words.retain(|w| !word_list(&pasted.text).contains(w));
                lacks[1] += words.intersection(&self.lost_at_a_stop).count() as u64;
                words.retain(|w| !self.lost_at_a_stop.contains(w));
                // CARRIEDOLDTEXT1987: Holon replaced it, and nobody typed it
                // again.
                words.retain(|w| {
                    let token = &self.tokens[w];
                    let by_holon = planted_faults::fault!(
                        "holon-file-sync::judge-a-word-of-a-person-goes-with-a-paste-of-its-line",
                        token.gone_by == Some(Side::Holon),
                        true
                    );
                    planted_faults::fault!(
                        "holon-file-sync::judge-a-word-that-holon-replaced-is-wanted-after-a-paste-of-its-line",
                        !(token.at.is_empty() && by_holon),
                        true
                    )
                });
                let before = words.clone();
                words.retain(|w| {
                    planted_faults::fault!(
                        "holon-file-sync::judge-a-word-that-landed-is-wanted-after-a-paste-of-an-old-window",
                        !(self.holon_typed(w)
                            && planted_faults::fault!(
                                "holon-file-sync::judge-an-old-window-takes-a-word-that-lands-after-its-paste",
                                has(at_paste, &line.id, w),
                                true
                            )
                            && !has(synced, &line.id, w)),
                        true
                    )
                });
                lacks[2] += (before.len() - words.len()) as u64;
                let id = line.id.as_ref().unwrap();
                let landed = before.difference(&words).map(|w| (w.clone(), id.clone()));
                self.landed_words.extend(landed);
                lacks[0] += words.len() as u64;
                for word in &words {
                    let token = self.tokens.get_mut(word).expect("a word of a file");
                    token.at.insert(key.clone());
                }
                if !words.is_empty() {
                    let id = line.id.clone().unwrap();
                    self.pasted_older.insert((id, key.clone()), words);
                }
            }
        }
        lacks
    }

    /// Holon worked: a word that the store has again is lost no more.
    pub fn store_has(&mut self, store: impl FnOnce() -> View) {
        if !self.lost_at_a_stop.is_empty() {
            let has = tokens(&store());
            self.lost_at_a_stop.retain(|word| !has.contains_key(word));
        }
    }

    /// CUTOFASEENWORD1987: the pasted line is one of its own, so the cut
    /// deletes this one. `shown` and `now`: its text at the last sync of the
    /// file of `page` and in the store.
    pub fn cut_beside_its_copy(&mut self, id: &str, page: &str, shown: &str, now: &str) {
        // Holon can have given the line its id since the last rest.
        let token = self.tokens.get(id);
        let pasted = token.is_some_and(|t| t.at.iter().any(|key| is_page(key) && key != page));
        let shown = word_list(shown);
        if pasted && word_list(now).iter().all(|word| shown.contains(word)) {
            self.cut_beside_copy.insert(id.into());
        }
    }

    /// After each step of Holon.
    pub fn store_has_again(&mut self, store: impl FnOnce() -> (View, BTreeMap<String, String>)) {
        if self.came_back.is_empty() {
            return;
        }
        let (store, hidden) = store();
        let has = tokens(&store);
        let back = self.came_back.iter().filter(|id| has.contains_key(*id));
        self.store_had_again.extend(back.cloned());
        for (page, lines) in store
            .iter()
            .filter(|(page, _)| self.came_back.contains(*page))
        {
            for id in lines.iter().filter_map(|l| l.id.as_ref()) {
                if self.came_back.contains(id) && !hidden.contains_key(id) {
                    self.again_on.insert(id.clone(), page.clone());
                }
            }
        }
    }

    /// The person pasted these lines and did not cut them.
    pub fn second_made(&mut self, lines: &[Line]) {
        let view = View::from([(String::new(), lines.to_vec())]);
        for name in tokens(&view).keys().filter(|name| !name.is_empty()) {
            self.tokens.entry(name.clone()).or_default().copied = true;
            self.may_double.insert(name.clone());
        }
    }

    pub fn copied_out_of(&mut self, page: &str, lines: &[Line]) {
        let words = lines.iter().flat_map(|line| word_list(&line.text));
        (self.copied_from).extend(words.map(|word| (word, page.to_string())));
    }

    /// Holon deleted the page and a person changed its file, so the page comes
    /// back with the word that the person also copied out of it.
    fn original_comes_back(&self, word: &str) -> bool {
        planted_faults::fault!(
            "holon-file-sync::judge-a-copied-line-does-not-come-back-with-its-page",
            (self.copied_from.get(word)).is_some_and(|page| {
                self.contested_now(page) && !self.tokens[word].at.contains(page)
            }),
            false
        )
    }

    /// How often the word can stand in the store.
    pub fn times(&self, word: &str) -> usize {
        self.tokens[word].times() + usize::from(self.original_comes_back(word))
    }

    /// Holon wrote the file of `page` from the text `expected`, and took `off`.
    pub fn cut_while_written(&mut self, page: &str, expected: &[Line], off: &[Line]) {
        let is_cut = |l: &&Line| l.id.is_some() && off.iter().all(|o| o.id != l.id);
        for line in expected.iter().filter(is_cut) {
            self.cut_in_a_slot.push((page.into(), line.clone()));
            self.deletion_came_off.extend(line.id.clone());
        }
    }

    /// See [`Ledger::pasted_and_off`].
    pub fn paste_came_off(&mut self, page: &str, expected: &[Line], off: &[Line]) {
        let is_new = |l: &&Line| expected.iter().all(|e| e.id != l.id);
        let pasted = off.iter().filter(is_new).filter_map(|l| l.id.clone());
        self.pasted_and_off
            .extend(pasted.map(|id| (id, page.into())));
    }

    /// CUTINSLOT1987: such a line stays in its page, and the one that the
    /// person pasted into another file is a line of its own. Returns how many.
    pub fn stays_double(&mut self, store: &View) -> u64 {
        let mut count = 0;
        let in_old_files = std::mem::take(&mut self.in_old_files);
        for (line, ids) in &in_old_files {
            let of_line = ids.keys().map(|id| (id.clone(), line.clone()));
            self.was_in_an_old_file.extend(of_line);
        }
        for (page, line) in std::mem::take(&mut self.cut_in_a_slot) {
            let id = line.id.as_ref().expect("a line that Holon knows");
            let words = word_list(&line.text);
            let stays = (store.get(&page).into_iter().flatten())
                .any(|l| l.id.as_ref() == Some(id) && l.text == line.text);
            let pasted = !words.is_empty()
                && words.iter().chain([id]).all(|name| {
                    let mut at = self.tokens[name].at.iter();
                    at.any(|key| is_page(key) && *key != page)
                });
            let other = (store.iter().filter(|(key, _)| **key != page))
                .any(|(_, lines)| lines.iter().any(|l| l.text == line.text));
            // Both places are on this page: the old file is one of its line.
            let pasted_here = (in_old_files.values()).any(|ids| ids.get(id) == Some(&page));
            // Holon tells it at once; after its wait the paste can still be the
            // one place of the line.
            if stays
                && planted_faults::fault!(
                    "holon-file-sync::judge-a-cut-line-beside-its-paste-is-told-only-when-it-is-double",
                    pasted_here,
                    false
                )
            {
                self.stays_beside_its_paste.insert(id.clone());
            }
            let in_old_file = pasted_here
                && (store.get(&page).into_iter().flatten())
                    .any(|l| l.id.as_ref() != Some(id) && l.text == line.text);
            if !(stays && (pasted && other || in_old_file)) {
                continue;
            }
            count += 1;
            if in_old_file {
                self.stays_beside_its_paste.insert(id.clone());
            }
            for name in words.iter().chain([id]) {
                let token = self.tokens.get_mut(name).unwrap();
                token.at.insert(page.clone());
                token.copied = true;
                token.more += usize::from(in_old_file);
            }
            self.may_double.extend(words);
            for left in &mut self.left {
                left.remove(&page);
            }
        }
        count
    }

    /// Holon took the twin `copy` as the file of the page, and `home` is the
    /// copy now.
    pub fn twin_is_home(&mut self, page: &str, copy: [&str; 2], lines: [&[Line]; 2]) {
        let [new, old] = copy;
        assert!(self.copies.remove(new), "{new} is no copy");
        self.can_be_called(page, [judge::stem(new).to_string()]);
        self.copies.insert(old.into());
        self.were_copies.insert(old.into());
        self.twins.insert(old.into());
        let [in_new, in_old] =
            lines.map(|lines| tokens(&View::from([(copy_key(""), lines.to_vec())])));
        for (name, token) in &mut self.tokens {
            // Holon took it away, and the old file does not show that yet.
            let went = in_old.contains_key(name) && !token.at.contains(page);
            token.at.remove(&copy_key(new));
            if in_old.contains_key(name) {
                token.at.insert(copy_key(old));
                token.at.remove(page);
            }
            if in_new.contains_key(name) && !went {
                token.at.insert(page.into());
            }
        }
        for left in &mut self.left {
            left.insert(page.into(), Vec::new());
        }
    }

    /// The files have new names: each pair is an old and a new path.
    pub fn renamed(&mut self, paths: &[(String, String)]) {
        let new = |path: &str| paths.iter().find(|(old, _)| old == path).map(|(_, n)| n);
        for files in [
            &mut self.were_copies,
            &mut self.were_unreadable,
            &mut self.were_damaged,
        ] {
            let more: Vec<_> = files.iter().filter_map(|f| new(f).cloned()).collect();
            files.extend(more);
        }
        for files in [
            &mut self.copies,
            &mut self.twins,
            &mut self.unreadable,
            &mut self.new_files,
            &mut self.renamed_without_id,
        ] {
            let old = std::mem::take(files);
            *files = old.iter().map(|f| new(f).unwrap_or(f).clone()).collect();
        }
        self.emptied = std::mem::take(&mut self.emptied)
            .into_iter()
            .map(|key| {
                let path = key.strip_prefix(NEW).and_then(new);
                path.map(|path| new_key(path)).unwrap_or(key)
            })
            .collect();
        self.adopted = std::mem::take(&mut self.adopted)
            .into_iter()
            .map(|(path, page)| (new(&path).cloned().unwrap_or(path), page))
            .collect();
        self.same_path = std::mem::take(&mut self.same_path)
            .into_iter()
            .map(|(path, pages)| (new(&path).cloned().unwrap_or(path), pages))
            .collect();
        self.other_keys(|key| {
            let as_copy = key.strip_prefix(COPY).and_then(new);
            let as_new = key.strip_prefix(NEW).and_then(new);
            as_copy
                .map(|path| copy_key(path))
                .or(as_new.map(|path| new_key(path)))
        });
    }

    fn other_keys(&mut self, other: impl Fn(&str) -> Option<String>) {
        for token in self.tokens.values_mut() {
            token.at = std::mem::take(&mut token.at)
                .into_iter()
                .map(|key| other(&key).unwrap_or(key))
                .collect();
        }
    }

    /// In org a file with a new name gives its page a new title.
    pub fn named(&mut self, page: &str, side: Side, name: &str) {
        if side == Side::Outside
            && let Some((_, must)) = self.put_at.get_mut(page)
        {
            *must = false;
        }
        if side == Side::Outside
            && let Some((_, given)) = self.lines_with_a_title.get_mut(page)
        {
            // The rename is the later act.
            *given = planted_faults::fault!(
                "holon-file-sync::judge-a-rename-after-the-page-was-a-line-keeps-its-title",
                Some(name.into()),
                given.take()
            );
        }
        let names = self.names.entry(page.into()).or_default();
        let old = names.given[side as usize].replace(name.into());
        if side == Side::Outside {
            names.passed.extend(old);
            names.exchanged = false;
            names.in_folder = None;
        } else {
            names.titled.extend(old);
            names.unasked = false;
        }
        names.apart |= names.heard;
        if side == Side::Holon || is_org() {
            self.touched.entry(page.into()).or_default()[side as usize].text = true;
        }
    }

    /// After [`Ledger::named`]: x/n becomes x/m when the file stays in the
    /// folder that this title gives below `above`. `first`: the title of a page
    /// that is newer than the last rest.
    pub fn named_in_its_folder(
        &mut self,
        page: &str,
        above: &str,
        first: &str,
        [old, new]: [&str; 2],
    ) {
        if !is_org() {
            return;
        }
        let title = self.last_title(page).map_or(first, String::as_str);
        let given = folders::joined(above, &folders::path_of(title));
        let stays = [old, new]
            .iter()
            .all(|path| folders::folder(path) == folders::folder(&given));
        let title = (title.rsplit_once('/').filter(|_| stays))
            .map(|(folder, _)| format!("{folder}/{}", judge::stem(new)));
        self.names
            .get_mut(page)
            .expect("a page with a new name")
            .in_folder = title;
    }

    /// The person put another text with this title into the file of the page,
    /// and Holon had saved the title of the text before it.
    pub fn title_came_with_a_text(&mut self, page: &str, title: &str) {
        if planted_faults::fault!(
            "holon-file-sync::judge-a-switched-text-brings-no-title",
            false,
            true
        ) {
            return;
        }
        let names = self.names.entry(page.into()).or_default();
        let old = names.given[Side::Holon as usize].replace(title.into());
        names.titled.extend(old);
        names.apart = true;
        names.unasked = true;
        *self.excused.entry(TITLE_OF_A_SWITCHED_TEXT).or_default() += 1;
    }

    /// Before a person renames the file of the page, which shows this title.
    pub fn file_showed(&mut self, page: &str, shown: &str) {
        let Some(names) = self.names.get_mut(page) else {
            return;
        };
        let same = |t: &String| {
            if is_org() {
                file_name(t) == shown
            } else {
                t == shown
            }
        };
        let given = names.given[Side::Holon as usize].as_ref();
        let last = given.or(names.was.as_ref().map(|[_, title]| title));
        names.unasked |= !is_org() && last.is_some_and(same);
        let landed = given.is_some_and(same);
        if landed
            && planted_faults::fault!(
                "holon-file-sync::judge-a-title-in-the-file-comes-at-once-with-the-next-name",
                true,
                false
            )
        {
            names.heard = true;
            *self.excused.entry(NAMED_AFTER_THE_TITLE).or_default() += 1;
        }
    }

    /// The last title that Holon gave the page.
    pub fn last_title(&self, page: &str) -> Option<&String> {
        let names = self.names.get(page)?;
        let was = names.was.as_ref().map(|[_, title]| title);
        names.given[Side::Holon as usize].as_ref().or(was)
    }

    /// Holon asks for no other name of this file: a person gave it the title or
    /// the name after the last title of Holon.
    pub fn asks_for_no_name(&self, page: &str) -> bool {
        planted_faults::fault!(
            "holon-file-sync::judge-each-title-that-gives-no-name-has-a-notice",
            self.names.get(page).is_some_and(|names| names.unasked),
            false
        )
    }

    /// The person exchanged the name of this file with another one.
    pub fn name_was_exchanged(&mut self, page: &str) {
        self.names.entry(page.into()).or_default().exchanged = true;
    }

    /// EXCHANGEDNAMES1987: the name `file` of an exchange stands, and the page
    /// lost this title of Holon.
    pub fn exchange_takes_title(&self, page: &str, file: Option<&str>, title: &str) -> bool {
        is_org()
            && self.names.get(page).is_some_and(|names| {
                let [outside, holon] = &names.given;
                let of_file = file.is_none_or(|file| outside.as_deref() == Some(file));
                names.exchanged && of_file && holon.as_deref() == Some(title)
            })
    }

    /// Holon gave the page this title for a time since the last rest, so its
    /// file can have the name.
    pub fn passed_the_title(&self, page: &str, file: &str) -> bool {
        planted_faults::fault!(
            "holon-file-sync::judge-a-title-that-stood-for-a-time-gives-no-file-name",
            (self.names.get(page)).is_some_and(|n| n.titled.iter().any(|t| file_name(t) == file)),
            false
        )
    }

    /// OLDTITLEWITHOUTROW1987.
    pub fn title_over_a_switch(&self, page: &str, title: &str) -> bool {
        planted_faults::fault!(
            "holon-file-sync::judge-a-git-switch-shows-no-file-of-a-line",
            is_org() && (self.lines_of_shown_pages).contains(&(page.into(), title.into())),
            false
        )
    }

    /// NAMESPELLING1987: since the last rest only Holon named the page, and the
    /// new title is the old one in another spelling. `file`: the name of its
    /// file.
    pub fn only_the_spelling_is_new(&self, page: &str, title: &str, file: &str) -> bool {
        planted_faults::fault!(
            "holon-file-sync::judge-a-new-spelling-of-a-title-names-its-file",
            self.names.get(page).is_some_and(|names| {
                matches!((&names.given, &names.was), ([None, Some(new)], Some([was, old]))
                    if new == title && was == file && only_spelled(title, old))
            }),
            false
        )
    }

    /// Since the last rest only a person named the file, and the page had
    /// `title` before.
    pub fn only_its_file_got_a_name(&self, page: &str, title: &str, file: &str) -> bool {
        self.names.get(page).is_some_and(|names| {
            matches!((&names.given, &names.was), ([Some(new), None], Some([_, old]))
                if new == file && old == title)
        })
    }

    /// Before Holon gives the page another title than `title`.
    pub fn had_the_title(&mut self, page: &str, title: &str) {
        let names = self.names.entry(page.into()).or_default();
        let first = names.was.is_none() && names.given[Side::Holon as usize].is_none();
        if first
            && planted_faults::fault!(
                "holon-file-sync::judge-the-first-title-of-a-page-gives-no-file-name",
                true,
                false
            )
        {
            names.first_title = Some(title.into());
        }
    }

    /// The page began with this title since the last rest.
    pub fn began_with_the_name(&self, page: &str, file: &str) -> bool {
        let first = self.names.get(page).and_then(|n| n.first_title.as_deref());
        first.is_some_and(|title| file_name(title) == file)
    }

    /// Holon saved the file of the page under this name: `true` when a person
    /// gave it, so a later title of Holon is the newer one.
    pub fn name_was_taken_in(&mut self, page: &str, stem: &str) -> bool {
        let names = self.names.get_mut(page);
        names.is_some_and(|names| {
            let taken = names.given[Side::Outside as usize].as_deref() == Some(stem);
            names.heard |= taken;
            taken
        })
    }

    pub fn holon_listened(&mut self) {
        for names in self.names.values_mut() {
            names.heard |= names.given.iter().any(Option::is_some);
        }
    }

    pub fn merge_of_store(&self) -> &'static dyn Merge {
        if self.no_merge { &NoMerge } else { &WordMerge }
    }

    /// `None`: not both sides gave the page a new name, or a crash or a second
    /// file makes other names possible.
    pub fn two_names(&self, page: &str) -> Option<TwoNames> {
        let names = self.names.get(page).filter(|n| n.also.is_empty())?;
        let ([Some(outside), Some(holon)], Some([file, title])) = (&names.given, &names.was) else {
            return None;
        };
        if outside == file {
            return None;
        }
        // In org the title of a file that waits for its name is its old name.
        let base = if is_org() && file_name(title) != file {
            file
        } else {
            title
        };
        let merged = || match self.merge_of_store().merge(base, outside, holon) {
            MergeEnd::Merged(text) => {
                let typed = |w: &str| {
                    [outside, holon]
                        .iter()
                        .any(|t| t.split(' ').any(|x| x == w))
                };
                text.split(' ').all(typed).then_some(text)
            }
            MergeEnd::TooLarge => None,
        };
        let end = |title: &str, file: &str, gone: bool| TwoNames {
            title: title.into(),
            file: file.into(),
            given_way: gone.then(|| outside.clone()),
            at_once: !names.apart,
        };
        let of_holon = file_name(holon);
        Some(if of_holon == outside || holon == base {
            end(holon, outside, false)
        } else if is_org()
            && (of_holon == file_name(base)
                || planted_faults::fault!(
                    "holon-file-sync::judge-a-new-spelling-stands-over-a-new-name-of-the-file",
                    only_spelled(of_holon, file_name(base)),
                    false
                ))
        {
            end(outside, outside, false)
        } else if is_org() {
            match merged() {
                Some(title) => end(&title, file_name(&title), false),
                None => end(holon, of_holon, true),
            }
        } else if of_holon == file_name(base) || only_spelled(of_holon, file_name(base)) {
            end(holon, outside, false)
        } else {
            end(holon, of_holon, true)
        })
    }

    /// The title that went because no file name shows it (LONGTITLE1987), and
    /// whether the user gave it since the last rest. `None` also when a crash
    /// or a second file makes other titles possible.
    pub fn title_lost(&self, page: &str, now: &str) -> Option<(String, bool)> {
        let names = self
            .names
            .get(page)
            .filter(|n| n.also.is_empty() && is_org())?;
        let [outside, holon] = &names.given;
        let [file, title] = names.was.as_ref()?;
        let last = holon.as_ref().unwrap_or(title);
        let lost = outside.as_ref().is_some_and(|name| name != file)
            && (file_name(last) == file || only_spelled(last, file))
            && *last != names.shown(file)
            && last != now;
        lost.then(|| (last.clone(), holon.is_some()))
    }

    /// Whether a new name of its file can have taken this title from the page.
    pub fn title_can_go(&self, page: &str, title: &String) -> bool {
        let now = self.names.get(page).is_some_and(|names| {
            let [outside, holon] = &names.given;
            let was = names.was.as_ref().map(|[_, title]| title);
            let had = [holon.as_ref(), was].contains(&Some(title));
            let of_file = (names.was.as_ref())
                .is_some_and(|[file, _]| file_name(title) == file && *title != names.shown(file));
            let spelled = names
                .was
                .as_ref()
                .is_some_and(|[file, _]| only_spelled(title, file));
            is_org()
                && (file_name(title) != title || spelled)
                && (had && (of_file || spelled) && outside.is_some()
                    || !names.also.is_empty() && (had || names.also.contains(title)))
        });
        let put_at = self.put_at.get(page).is_some_and(|(name, _)| name == title);
        now || put_at
            || self.exchange_takes_title(page, None, title)
            || self.title_of_older_records(page, title)
            || self.title_over_a_switch(page, title)
            || self.titles_gone.contains(&(page.into(), title.clone()))
    }

    /// The records of the page are lost: they cannot tell which side gave its
    /// name last, so the name of the file wins and the title gets a note.
    pub fn title_of_older_records(&self, page: &str, title: &String) -> bool {
        let had = |names: &Names| {
            let was = names.was.as_ref().map(|[_, title]| title);
            [names.given[1].as_ref(), was].contains(&Some(title))
        };
        is_org() && self.older_records && self.names.get(page).is_some_and(had)
    }

    /// The new title goes with its page. The file can have it already.
    pub fn deleted_in_holon(&mut self, page: &str) {
        if let Some(names) = self.names.get_mut(page) {
            names.also.extend(names.given[Side::Holon as usize].take());
        }
    }

    pub fn can_be_called(&mut self, page: &str, names: impl IntoIterator<Item = String>) {
        self.names
            .entry(page.into())
            .or_default()
            .also
            .extend(names);
    }

    /// Whether the file of the page can have this name, and the page this
    /// title.
    pub fn can_have(&self, page: &str, file: &str, title: &str) -> [bool; 2] {
        let names = self.names.get(page).cloned().unwrap_or_default();
        let was = names.was.as_ref();
        let of = |given: &[&Option<String>], was: Option<&String>, is: &str| {
            let given: Vec<&String> = given.iter().filter_map(|name| name.as_ref()).collect();
            let same = |name: &str| [name, judge::stem(name), file_name(name)].contains(&is);
            names.also.iter().any(|name| same(name))
                || given.iter().any(|name| same(name))
                || (given.is_empty() || !names.also.is_empty()) && was.is_none_or(|was| same(was))
        };
        let [outside, holon] = &names.given;
        let titles: &[_] = if is_org() {
            &[outside, holon]
        } else {
            &[holon]
        };
        [
            of(&[outside, holon], was.map(|[file, _]| file), file),
            match &names.in_folder {
                Some(new) if holon.is_none() => {
                    title == new
                        || !names.also.is_empty() && of(&[], was.map(|[_, title]| title), title)
                }
                _ => of(titles, was.map(|[_, title]| title), title),
            },
        ]
    }

    /// The page whose file had this name at the last rest.
    pub fn page_called(&self, stem: &str) -> Option<String> {
        let had = |n: &Names| n.was.as_ref().is_some_and(|[file, _]| file == stem);
        let page = self.names.iter().find(|(_, names)| had(names));
        page.map(|(page, _)| page.clone())
    }

    /// The file of the page had this name at the last rest.
    pub fn was_called(&self, page: &str, file: &str) -> bool {
        let was = self.names.get(page).and_then(|n| n.was.as_ref());
        was.is_some_and(|[old, _]| old == file)
    }

    /// The page had this title at the last rest.
    pub fn was_titled(&self, page: &str, title: &str) -> bool {
        let was = self.names.get(page).and_then(|n| n.was.as_ref());
        was.is_some_and(|[_, old]| old == title)
    }

    /// The file had this name for a time since the last rest, so Holon can have
    /// read it there.
    pub fn passed_the_name(&self, page: &str, title: &str) -> bool {
        planted_faults::fault!(
            "holon-file-sync::judge-a-name-that-a-file-had-for-a-time-gives-no-title",
            is_org()
                && self
                    .names
                    .get(page)
                    .is_some_and(|n| n.passed.contains(title)),
            false
        )
    }

    /// Both sides gave the page a name since the last rest.
    pub fn both_named(&self) -> BTreeSet<String> {
        let both = self
            .names
            .iter()
            .filter(|(_, n)| n.given.iter().all(Option::is_some));
        both.map(|(page, _)| page.clone()).collect()
    }

    /// The pages that such a file shows, or showed when Holon read it last.
    fn pages_in_unreadable_files(&self, seen: &Seen) -> BTreeSet<String> {
        let shows = |path: &String| seen.files.get(path)?.page.as_ref()?.0.clone();
        let showed = |path: &String| read_outline(seen.known.get(path)?).unwrap().page;
        (self.unreadable.iter())
            .flat_map(|path| [shows(path), showed(path)])
            .flatten()
            .collect()
    }

    /// After [`Self::accept`]. A file that still waits for the title of its
    /// page can get it at each later time.
    pub fn names_now(&mut self, seen: &Seen) {
        let unread = self.pages_in_unreadable_files(seen);
        let settled = |page: &String| {
            self.unreadable.is_empty()
                || planted_faults::fault!(
                    "holon-file-sync::judge-a-name-waits-for-each-file-that-nobody-can-read",
                    !unread.contains(page) && judge::home(page, seen).is_some(),
                    false
                )
        };
        let settled: BTreeSet<String> = (self.names.keys().chain(self.put_at.keys()))
            .chain(seen.titles.keys())
            .chain(self.titles_gone.iter().map(|(page, _)| page))
            .filter(|page| settled(page))
            .cloned()
            .collect();
        if !self.unreadable.is_empty() {
            let given = |page: &&String| {
                (self.names.get(*page)).is_some_and(|n| n.given.iter().any(Option::is_some))
            };
            let count = settled.iter().filter(given).count() as u64;
            *self
                .excused
                .entry(NAMED_BESIDE_AN_UNREADABLE_FILE)
                .or_default() += count;
        }
        self.titles_gone.retain(|(page, _)| !settled.contains(page));
        (self.titles_gone).extend(old_titles(seen).filter(|(page, _)| settled.contains(page)));
        self.put_at.retain(|page, _| {
            !settled.contains(page)
                || seen.store.contains_key(page) && judge::home(page, seen).is_none()
        });
        self.names
            .retain(|page, _| !settled.contains(page) || seen.store.contains_key(page));
        for (page, [title, _]) in seen
            .titles
            .iter()
            .filter(|(page, _)| settled.contains(*page))
        {
            let names = self.names.entry(page.clone()).or_default();
            let Some(home) = judge::home(page, seen) else {
                names.also.extend(names.was.take().into_iter().flatten());
                names.also.insert(title.clone());
                continue;
            };
            let outside = names.given[Side::Outside as usize].take();
            let waits = outside.filter(|name| {
                is_org()
                    && names.given[Side::Holon as usize].is_none()
                    && name == judge::stem(&home)
                    && file_name(title) != name
                    && judge::asks_about_an_emptied_file(&home, seen)
                    && planted_faults::fault!(
                        "holon-file-sync::judge-the-name-of-an-emptied-file-ends-with-a-rest",
                        true,
                        false
                    )
            });
            *self.excused.entry(NAME_WAITS_FOR_AN_ANSWER).or_default() +=
                u64::from(waits.is_some());
            *names = Names {
                was: Some([judge::stem(&home).into(), title.clone()]),
                given: [waits, None],
                unasked: names.unasked,
                ..Names::default()
            };
            let refused = is_org()
                && super::names::takes_no_disk(title)
                && planted_faults::fault!(
                    "holon-file-sync::judge-a-long-title-waits-for-no-name-after-a-rest",
                    judge::tells_no_name(page, &home, seen),
                    false
                );
            if refused || judge::waits_for_its_name(&home, seen) {
                names.given[Side::Holon as usize] = Some(title.clone());
            }
        }
    }

    /// The page that Holon made of this new file: one that no person knew. The
    /// one that this file alone names, else one with a word that stands in this
    /// file alone. `names`: the page that each new file names.
    pub fn page_of_new(
        &self,
        path: &str,
        names: &BTreeMap<String, Option<String>>,
        store: &View,
    ) -> Option<String> {
        let named = |page: &String| names.values().flatten().filter(|p| *p == page).count();
        let free = |page: &String| !self.tokens.contains_key(page) || self.has_path(path, page);
        let own_name = names[path].as_ref();
        if let Some(page) = own_name.filter(|page| named(page) == 1) {
            return (store.contains_key(page) && free(page)).then(|| page.clone());
        }
        let key = new_key(path);
        let own = |word: &String| {
            (self.tokens.get(word)).is_some_and(|t| t.at.len() == 1 && t.at.contains(&key))
        };
        let of = |lines: &Vec<Line>| {
            lines
                .iter()
                .flat_map(|l| word_list(&l.text))
                .any(|w| own(&w))
        };
        (store.iter())
            .filter(|(page, _)| match own_name {
                Some(own) => own == *page,
                None => named(page) == 0,
            })
            .find(|(page, lines)| free(page) && of(lines))
            .map(|(page, _)| page.clone())
            .or_else(|| {
                let emptied = own_name.is_none() && self.emptied.contains(&key);
                emptied.then(|| self.page_of_emptied(&key, |page| named(page) == 0, store))?
            })
    }

    /// EMPTIEDBEFOREIDS1987: a person took all lines out of a new file after
    /// Holon read it, so the page that Holon made has words of no file but
    /// this.
    fn page_of_emptied(
        &self,
        key: &str,
        in_no_file: impl Fn(&String) -> bool,
        store: &View,
    ) -> Option<String> {
        if planted_faults::fault!(
            "holon-file-sync::judge-an-emptied-new-file-never-had-a-page",
            false,
            true
        ) {
            return None;
        }
        let of_another = |word: &String| {
            let token = self.tokens.get(word);
            token.is_some_and(|t| t.at.iter().any(|at| at.starts_with(NEW) && at != key))
        };
        let of = |lines: &Vec<Line>| {
            let words = Vec::from_iter(lines.iter().flat_map(|l| word_list(&l.text)));
            words
                .iter()
                .any(|w| self.cut.contains(&(w.clone(), key.into())))
                && !words.iter().any(of_another)
        };
        (store.iter())
            .find(|(page, lines)| !self.tokens.contains_key(*page) && in_no_file(page) && of(lines))
            .map(|(page, _)| page.clone())
    }

    /// See [`Ledger::same_path`].
    pub fn has_path(&self, path: &str, page: &str) -> bool {
        (self.same_path.get(path)).is_some_and(|pages| pages.contains(page))
    }

    /// The new file and this page of Holon are one now: both sides made its
    /// lines.
    pub fn both_made(&mut self, page: &str) {
        let sides = self.touched.entry(page.into()).or_default();
        sides[Side::Outside as usize].below = true;
    }

    /// RENAMEDBEFOREIDS1987: Holon made one more page of the file at its new
    /// name. The words that this page shows are wanted there, the others stay
    /// at the page of the old name.
    pub fn has_a_page_of_its_new_name(&mut self, path: &str, page: &str, store: &View) {
        let old = self
            .adopted
            .insert(path.into(), page.into())
            .expect("a page of the old name");
        let shown: BTreeSet<_> = store[page]
            .iter()
            .flat_map(|l| word_list(&l.text))
            .collect();
        for (_, token) in self
            .tokens
            .iter_mut()
            .filter(|(word, _)| shown.contains(*word))
        {
            if token.at.remove(&old) {
                token.at.insert(page.into());
            }
        }
        self.tokens
            .entry(page.into())
            .or_default()
            .at
            .insert(page.into());
        self.taken.insert(old);
    }

    /// Holon made this page of the new file. The other new files that name the
    /// page are copies.
    pub fn has_a_page(&mut self, path: &str, page: &str, others: &[String]) {
        self.new_files.remove(path);
        // Of the page that Holon made of it before, this one has all lines.
        let before = (self.adopted.insert(path.into(), page.into())).filter(|old| old != page);
        if self.emptied.remove(&new_key(path)) {
            self.emptied.insert(page.into());
        }
        for other in others {
            self.new_files.remove(other);
            self.copies.insert(other.clone());
            self.were_copies.insert(other.clone());
        }
        let key = new_key(path);
        self.other_keys(|old| {
            let other = others.iter().find(|other| new_key(other) == old);
            match other {
                Some(other) => Some(copy_key(other)),
                None => (old == key || before.as_deref() == Some(old)).then(|| page.to_string()),
            }
        });
        if let Some(before) = before {
            (self.tokens.get_mut(&before))
                .expect("an adopted page")
                .at
                .clear();
        }
        let token = self.tokens.entry(page.into()).or_default();
        token.at.insert(page.into());
    }

    /// Holon wrote `page` over the file `name` of another page. Returns whether
    /// this file was only a copy. `renamed`: the file of `page` has another
    /// name now, so nobody replaced it, and the page can keep both names.
    pub fn stands_again(&mut self, page: &str, name: &str, renamed: bool) -> bool {
        if renamed {
            self.can_be_called(page, [judge::stem(name).to_string()]);
        } else {
            self.stands_again.insert(page.into());
        }
        self.taken.remove(page);
        self.copies.remove(name)
    }

    /// Holon moved the file of a page to the path of a copy that it had taken
    /// off. Returns whether a copy had been there.
    pub fn holon_moved(&mut self, from: &str, to: &str) -> bool {
        !self.copies.contains(from)
            && planted_faults::fault!(
                "holon-file-sync::judge-a-path-stays-a-copy-after-holon-moved-a-page-there",
                self.copies.remove(to),
                false
            )
    }

    /// The words that nobody wants but at this copy.
    pub fn words_only_in(&self, copy: &str, is: impl Fn(&str) -> bool) -> Vec<String> {
        let key = BTreeSet::from([copy_key(copy)]);
        let only = |(name, token): &(&String, &Token)| token.at == key && is_word(name) && is(name);
        self.tokens
            .iter()
            .filter(only)
            .map(|(name, _)| name.clone())
            .collect()
    }

    /// Holon took these words away, and the last copy only showed them still.
    pub fn stay_replaced(&mut self, words: &[String]) {
        for word in words {
            let token = self.tokens.get_mut(word).expect("a word of the copy");
            token.at.clear();
            token.gone_by = Some(Side::Holon);
        }
    }

    /// The person took the file of the page away, and only this copy is left:
    /// it gets the page, and no line goes because the copy lacks it
    /// (OLDCOPY1987, rule c). `renamed`: what the store has, when the copy has
    /// the text of the last sync. Then a line that Holon deleted since goes;
    /// from an older copy it comes back.
    pub fn only_the_copy_is_left(&mut self, page: &str, copy: &str, renamed: Option<&View>) {
        let in_store = renamed.map(tokens);
        assert!(self.copies.remove(copy), "{copy} is no copy");
        self.can_be_called(page, [judge::stem(copy).to_string()]);
        self.contested.insert(page.into());
        self.only_a_copy.insert(page.into());
        for left in &mut self.left {
            left.insert(page.into(), Vec::new());
        }
        for (name, token) in &mut self.tokens {
            if token.at.remove(&copy_key(copy)) {
                self.contested.insert(name.clone());
                if in_store.as_ref().is_some_and(|has| !has.contains_key(name)) {
                    token.gone_by = Some(Side::Holon);
                    continue;
                }
                let deleted = (self.touched.get(name))
                    .is_some_and(|by| by[Side::Holon as usize].gone)
                    || planted_faults::fault!(
                        "holon-file-sync::judge-a-rest-forgets-a-deletion-before-the-last-copy",
                        token.gone_by == Some(Side::Holon),
                        false
                    );
                let back = planted_faults::fault!(
                    "holon-file-sync::judge-a-deleted-line-comes-back-from-the-last-copy",
                    token.at.is_empty() && deleted && !is_word(name),
                    false
                );
                if back {
                    self.came_back.insert(name.clone());
                }
                token.at.insert(page.into());
            }
        }
    }

    /// Holon took the file of a page off that is a line of `on` now, and only
    /// this edited copy is left: what it shows goes to the line.
    pub fn the_copy_of_a_line_is_left(&mut self, on: &str, copy: &str) {
        assert!(self.copies.remove(copy), "{copy} is no copy");
        self.both_left(on);
        for (name, token) in &mut self.tokens {
            if token.at.remove(&copy_key(copy)) {
                self.contested.insert(name.clone());
                token.at.insert(on.into());
            }
        }
    }

    /// `file`: what Holon knew of the deleted file of the page.
    pub fn went_beside_copy(&mut self, page: &str, file: &[Line], copy: &[Line]) {
        let [file, copy] =
            [file, copy].map(|lines| tokens(&View::from([(page.to_string(), lines.to_vec())])));
        let lacks = file.into_keys().filter(|name| !copy.contains_key(name));
        self.went_beside_copy.insert(page.into(), lacks.collect());
    }

    /// The only file of the page has another name, or it went too: what it
    /// lacks the person deleted with the newer one.
    pub fn copy_stands_for_the_file(&mut self, page: &str) {
        if let Some(lacks) = self.went_beside_copy.remove(page) {
            self.replaced_by_copy.insert(page.into(), lacks);
        }
    }

    /// REPLACEDBYCOPY1987.
    pub fn went_for_a_copy(&self, name: &str) -> bool {
        let at = &self.tokens[name].at;
        (self.replaced_by_copy.iter()).any(|(page, lacks)| {
            planted_faults::fault!(
                "holon-file-sync::judge-each-word-goes-for-an-older-copy",
                lacks.contains(name),
                true
            ) && at.iter().eq([page])
        })
    }

    /// `copied`: the copy when it was made; `copy`: what it shows now.
    pub fn deleted_in_the_copy(&mut self, page: &str, copied: &[Line], copy: &[Line]) {
        let [copied, copy] =
            [copied, copy].map(|lines| tokens(&View::from([(page.to_string(), lines.to_vec())])));
        let went = copied.into_keys().filter(|name| !copy.contains_key(name));
        self.deleted_in_copy.insert(page.into(), went.collect());
    }

    pub fn went_in_the_copy(&self, name: &str) -> bool {
        let at = &self.tokens[name].at;
        planted_faults::fault!(
            "holon-file-sync::judge-a-line-deleted-in-the-copy-of-a-deleted-file-is-lost",
            (self.deleted_in_copy.iter())
                .any(|(page, went)| went.contains(name) && at.iter().eq([page])),
            false
        )
    }

    pub fn file_was_deleted(&mut self, page: &str, shown: &[Line]) {
        let shown = tokens(&View::from([(page.to_string(), shown.to_vec())]));
        (self.shown_as_deleted).insert(page.into(), shown.into_keys().collect());
    }

    /// A look had read `lines` and finds the file gone, and no other file has
    /// the page.
    pub fn deleted_text_was_read(&mut self, page: &str, lines: &[Line]) {
        let Some(shown) = self.shown_as_deleted.get(page) else {
            return;
        };
        let words = lines.iter().flat_map(|line| {
            let words = word_list(&line.text)
                .into_iter()
                .filter(|word| shown.contains(word));
            words.map(|word| (line.id.clone(), word))
        });
        self.read_and_deleted.insert(page.into(), words.collect());
    }

    /// UNDOLINE1987: these lines are back on `page` after a job saw them gone.
    pub fn undone_after_a_look(&mut self, page: &str, back: &[Line], has_file: bool) {
        let mut back = tokens(&View::from([(page.to_string(), back.to_vec())]));
        back.remove(page);
        self.undone_after_look.extend(back.keys().cloned());
        if let Some(shown) = self.shown_as_deleted.get(page).filter(|_| !has_file) {
            let with_it = back.into_keys().filter(|name| shown.contains(name));
            (self.undone_without_file.entry(page.into()).or_default()).extend(with_it);
        }
    }

    /// A take-in changed the store from `old` to `new` beside these `files`.
    pub fn go_to_their_copies(&mut self, old: &View, new: &View, files: &View) {
        let has = |view: &View, page: &str, id: &str| {
            (view.get(page).into_iter().flatten()).any(|l| l.id.as_deref() == Some(id))
        };
        for (page, line) in old
            .iter()
            .flat_map(|(p, lines)| lines.iter().map(move |l| (p, l)))
        {
            let Some(id) = line
                .id
                .as_deref()
                .filter(|id| self.undone_after_look.contains(*id))
            else {
                continue;
            };
            let was_written_out = planted_faults::fault!(
                "holon-file-sync::judge-a-line-that-its-file-shows-goes-to-its-copy",
                files.contains_key(page) && !has(files, page, id),
                true
            );
            let went = !has(new, page, id) && new.keys().any(|other| has(new, other, id));
            if was_written_out && went {
                self.went_to_their_copy.extend(names_of_line(line));
            }
        }
    }

    /// UNDOBESIDEDELETE1987: these lines are back on `page`. `synced`: the page
    /// in the saved record; `file`: what its file shows.
    pub fn undone_beside(&mut self, page: &str, back: &[Line], synced: &[Line], file: &[Line]) {
        let of = |lines: &[Line]| BTreeSet::from_iter(lines.iter().flat_map(names_of_line));
        let (synced, file) = (of(synced), of(file));
        for line in back {
            let mut names = names_of_line(line);
            names.retain(|name| {
                self.out_by_person.contains(name) && synced.contains(name) && !file.contains(name)
            });
            if !names.is_empty() {
                self.beside_a_deletion.push((page.into(), names));
            }
        }
    }

    /// At a rest: such a line went as a whole, or it lives and nothing excuses
    /// its end any more. Returns how many went and how many live.
    pub fn end_beside_an_undo(&mut self, store: &View) -> [u64; 2] {
        let store = tokens(store);
        let mut count = [0, 0];
        for (page, names) in std::mem::take(&mut self.beside_a_deletion) {
            let lives = names.iter().any(|name| store.contains_key(name));
            count[usize::from(lives)] += 1;
            for name in names.into_iter().filter(|_| !lives) {
                let token = self.tokens.get_mut(&name).expect("a token of the store");
                if token.at.remove(&page) {
                    token.gone_by = Some(Side::Outside);
                    self.went_beside_an_undo.insert(name);
                }
            }
        }
        count
    }

    /// The person deleted the file of the page, and it never showed the id that
    /// Holon had given a line of it.
    pub fn went_before_its_id_was_written(&self, id: &str, seen: &Seen) -> bool {
        let [page] = &Vec::from_iter(&self.tokens[id].at)[..] else {
            return false;
        };
        let shown = self.shown_ids.contains(id);
        let deleted =
            (self.tokens.get(*page)).is_some_and(|t| t.at.is_empty() && t.gone_in_a_file());
        planted_faults::fault!(
            "holon-file-sync::judge-an-id-that-its-deleted-file-never-showed-is-wanted",
            deleted && !shown && !seen.store.contains_key(*page),
            false
        )
    }

    /// The file got another name before Holon wrote an id into it, and it has a
    /// page of its new path now.
    pub fn went_with_a_name(&self, id: &str, seen: &Seen) -> bool {
        let at = &self.tokens[id].at;
        let shown = planted_faults::fault!(
            "holon-file-sync::judge-each-id-goes-with-a-renamed-new-file",
            (self.files_since_rest.iter().flatten())
                .flat_map(|view| view.values().flatten())
                .any(|line| line.id.as_deref() == Some(id)),
            false
        );
        let is_new_page = |path: &String| {
            let old = self.adopted.get(path)?;
            let (now, _) = seen.files.get(path)?.page.as_ref()?;
            let now = now.as_ref()?;
            let went = at.iter().eq([old]) && !seen.store.contains_key(old);
            Some(went && now != old && seen.store.contains_key(now))
        };
        !shown && (self.renamed_without_id.iter()).any(|path| is_new_page(path) == Some(true))
    }

    /// The person deleted the file that still showed it, and the page went.
    pub fn went_with_its_file(&self, name: &str, seen: &Seen) -> bool {
        let at = &self.tokens[name].at;
        (self.undone_without_file.iter()).any(|(page, names)| {
            planted_faults::fault!(
                "holon-file-sync::judge-each-word-goes-with-a-page-of-an-undo",
                names.contains(name),
                true
            ) && at.iter().eq([page])
                && !seen.store.contains_key(page)
        })
    }

    /// UNDOLINE1987: these lines are back on `page`, and no job saw them gone.
    /// What the last sync had and a person took out of the file stays out.
    /// What the person carried to another file is wanted there. Returns how
    /// many words and ids stay out.
    pub fn undone_unseen(
        &mut self,
        page: &str,
        back: &[Line],
        synced: &[Line],
        files: &View,
    ) -> u64 {
        let of = |lines: &[Line]| tokens(&View::from([(page.to_string(), lines.to_vec())]));
        let file = of(files.get(page).map_or(&[], Vec::as_slice));
        let synced = of(synced);
        let mut others = files.clone();
        others.retain(|key, _| key != page && !key.starts_with(COPY));
        let others = tokens(&others);
        let mut stays_out = 0;
        for name in of(back).keys().filter(|name| *name != page) {
            if synced.contains_key(name) && !file.contains_key(name) {
                let token = self.tokens.get_mut(name).expect("a token of the store");
                // The word that a person typed over is wanted nowhere already.
                if !token.at.remove(page) && !token.at.is_empty() {
                    continue;
                }
                if let Some(there) = others.get(name) {
                    token.at.extend(there.iter().cloned());
                } else {
                    token.gone_by = Some(Side::Outside);
                    self.undone_unseen.insert(name.clone());
                    stays_out += 1;
                }
            }
        }
        stays_out
    }

    /// The file of the page is back before Holon saw that it went. `lines`: of
    /// the copy; `others`: of the page without it.
    pub fn is_still_a_copy(&mut self, page: &str, copy: &str, lines: Vec<Line>, others: Vec<Line>) {
        self.only_a_copy.remove(page);
        let others = tokens(&View::from([(page.to_string(), others)]));
        for (name, at) in tokens(&View::from([(copy_key(copy), lines)])) {
            let token = self.tokens.get_mut(&name).expect("a word of the copy");
            if !others.contains_key(&name) {
                token.at.remove(page);
            }
            token.at.extend(at);
        }
        self.copies.insert(copy.into());
    }

    /// The page was deleted in Holon, and this copy is the last file that names
    /// it. A copy that does not go is an edit of the page: its words are
    /// wanted.
    pub fn the_copy_decides(&mut self, page: &str, copy: &str, goes: bool) {
        assert!(self.copies.remove(copy), "{copy} is no copy");
        self.were_copies.insert(copy.into());
        let mut given = BTreeSet::new();
        if !goes {
            self.touched.entry(page.into()).or_default()[Side::Outside as usize].below = true;
        }
        for (name, token) in &mut self.tokens {
            if token.at.remove(&copy_key(copy)) {
                if !goes && is_word(name) {
                    if token.at.insert(page.into()) {
                        given.insert(name.clone());
                    }
                } else if token.at.is_empty() {
                    token.gone_by = Some(Side::Holon);
                }
            }
        }
        self.decided.insert(copy.into(), given);
    }

    /// The copy decided about the deleted page, and a person edited it before
    /// or after the deletion.
    pub fn is_edited_copy(&self, copy: &str, page: &str) -> bool {
        (self.decided.get(copy)).is_some_and(|words| {
            !words.is_empty() || self.left[Side::Outside as usize].contains_key(page)
        })
    }

    /// A crash took the deletion of the page back, and its file still stands.
    pub fn is_a_copy_again(&mut self, page: &str, copy: &str) {
        for name in self.decided.remove(copy).expect("it decided") {
            let at = &mut self.tokens.get_mut(&name).expect("a word of the copy").at;
            at.remove(page);
            at.insert(copy_key(copy));
        }
        self.copies.insert(copy.into());
    }

    /// `lost` is what the last save of the store had, `back` what the next
    /// start finds.
    pub fn store_went_back(&mut self, lost: &View, back: &View) {
        let lines = |view: &View| -> BTreeMap<String, (String, String)> {
            (view.iter())
                .flat_map(|(page, lines)| lines.iter().map(move |l| (page, l)))
                .filter_map(|(page, l)| Some((l.id.clone()?, (page.clone(), l.text.clone()))))
                .collect()
        };
        let (lost, back) = (lines(lost), lines(back));
        let ids = lost.keys().chain(back.keys());
        self.went_back
            .extend(ids.filter(|id| lost.get(*id) != back.get(*id)).cloned());
    }

    /// The process ends. `mem` is what the store had, `saved` what the next
    /// start finds, and `files` what the vault has. Returns how many tokens
    /// each excuse takes: words that only the lost store had, and deletions of
    /// Holon and of a file that only the lost store had. `older`: the next
    /// start finds a store from before the last save.
    pub fn crash(&mut self, mem: &View, saved: &View, files: &View, older: bool) -> [u64; 3] {
        self.shown_to_holon.clear();
        // The texts that wait for a take-in are only in the memory.
        self.read_and_deleted.clear();
        self.texts_beside.clear();
        for (page, line) in saved
            .iter()
            .flat_map(|(p, ls)| ls.iter().map(move |l| (p, l)))
        {
            let same = |view: &View| {
                let mut lines = view.values().flatten();
                lines.any(|l| l.id == line.id && l.text == line.text)
            };
            if let Some(id) = line.id.as_ref().filter(|_| !same(mem) && !same(files)) {
                self.older_lines
                    .insert((id.clone(), line.text.clone()), None);
                self.older_pages.insert(page.clone());
            }
        }
        let shape = |view: &View, id: &String| {
            let mut pages = view.iter();
            pages.find_map(|(page, lines)| {
                let at = lines.iter().position(|l| l.id.as_ref() == Some(id))?;
                let up = parent_of(lines, at).map(|up| lines[up].id.clone());
                Some((page.clone(), lines[at].clone(), up))
            })
        };
        let ids = mem
            .values()
            .chain(saved.values())
            .flatten()
            .filter_map(|l| l.id.as_ref());
        let differ = ids.filter(|id| {
            shape(mem, id) != shape(saved, id) || (older && shape(mem, id) != shape(files, id))
        });
        self.changed_by_a_stop.extend(differ.cloned());
        let stand_so = |view: &View, first: &String, second: &String| {
            view.values().any(|lines| {
                let at = |id| lines.iter().position(|l| l.id.as_ref() == Some(id));
                at(first)
                    .zip(at(second))
                    .is_some_and(|(first, second)| first < second)
            })
        };
        for lines in mem.values() {
            for (n, second) in lines.iter().enumerate() {
                for (m, first) in lines[..n].iter().enumerate() {
                    if let (Some(first), Some(second)) = (&first.id, &second.id)
                        && parent_of(lines, m) == parent_of(lines, n)
                        // An older store lacks the last changes also when it has this order.
                        && (stand_so(saved, second, first)
                            || planted_faults::fault!(
                                "holon-file-sync::judge-an-older-store-with-the-same-order-lost-none",
                                older,
                                false
                            ))
                        && !stand_so(files, first, second)
                    {
                        let pair = (first.clone(), second.clone());
                        self.order_lost_by_a_stop.insert(pair);
                    }
                }
            }
        }
        // The files can be newer than a store that looks as Holon left it.
        let lost = |page: &&String| {
            mem.get(*page) != saved.get(*page) || (older && mem.get(*page) != files.get(*page))
        };
        for page in mem.keys().filter(lost) {
            if self.left[Side::Holon as usize].contains_key(page) {
                let lines = mem[page].clone();
                self.left[Side::Outside as usize]
                    .entry(page.clone())
                    .or_insert(lines);
            }
        }
        self.stopped_in_doubt |= mem != saved;
        for (page, lines) in saved {
            let ids = lines.iter().filter_map(|l| l.id.as_ref());
            let had = |id: &String| {
                let mut lines = mem.get(page).into_iter().flatten();
                lines.any(|l| l.id.as_ref() == Some(id))
            };
            for id in ids.filter(|id| !had(id)) {
                let line = (id.clone(), page.clone());
                let mut shown = (files.iter())
                    .filter(|(_, lines)| lines.iter().any(|l| l.id.as_ref() == Some(id)))
                    .peekable();
                if shown.peek().is_some() && shown.all(|(on, _)| on != page) {
                    self.moved_off_older_page.insert(line.clone());
                }
                self.on_older_page.insert(line);
            }
        }
        self.moved_then_deleted.clear();
        self.typed_titles.clear();
        for (page, wanted) in &mut self.blocks {
            let shows =
                |view: &View, text: &String| view.values().flatten().any(|line| line.text == *text);
            let stood = blocks_of(mem.get(page).map_or(&[][..], Vec::as_slice));
            let before = wanted.len();
            wanted.retain(|block| {
                let [in_saved, in_files] = [saved, files].map(|view| shows(view, &block.1));
                !planted_faults::fault!(
                    "holon-file-sync::judge-a-block-that-went-with-the-store-is-wanted",
                    crash_loses_unsaved(stood.contains(block), in_saved, in_files),
                    false
                )
            });
            let went = (before - wanted.len()) as u64;
            *self.excused.entry(BLOCK_OF_THE_LOST_STORE).or_default() += went;
        }
        let (pages, pages_before) = (saved, mem);
        let files_have: BTreeSet<_> = files.keys().cloned().collect();
        let [mem, saved, files] = [mem, saved, files].map(tokens);
        for (id, page) in mem.keys().filter(|t| !is_word(t)).filter_map(|id| {
            let [mem, saved, files] = [&mem, &saved, &files].map(|t| t.get(id));
            (saved.is_some() && files == saved && mem != saved)
                .then(|| (id, saved.unwrap().first().unwrap()))
        }) {
            self.lost_moves.insert(id.clone(), page.clone());
        }
        for (id, there) in mem
            .iter()
            .filter(|(t, _)| !is_word(t) && !saved.contains_key(*t))
        {
            // An id that Holon gave since the last rest: no person moved it.
            let Some(Token { at: wanted, .. }) = self.tokens.get(id) else {
                continue;
            };
            let shown = files.get(id).into_iter().flatten();
            let old = |page: &&String| {
                is_page(page) && ![there, wanted].iter().any(|at| at.contains(*page))
            };
            for page in shown.filter(old) {
                let pages = self.lost_new_moves.entry(id.clone()).or_default();
                pages.insert(page.clone());
                if let Some(lines) = self.left[Side::Holon as usize].get(page).cloned() {
                    self.left[Side::Outside as usize]
                        .entry(page.clone())
                        .or_insert(lines);
                }
            }
        }
        let gone = |name: &&String| is_page(name) && !pages.contains_key(*name);
        self.lost_pages
            .extend(pages_before.keys().filter(gone).cloned());
        // The stop took the move, so the deletion was of the line where it
        // stands.
        for (word, old_page) in std::mem::take(&mut self.stay_with_the_move) {
            let token = self.tokens.get_mut(&word).expect("a word of a file");
            let stood = |view: &BTreeMap<String, BTreeSet<String>>| {
                view.get(&word).is_some_and(|at| at.contains(&old_page))
            };
            let moved = planted_faults::fault!(
                "holon-file-sync::judge-a-move-that-had-gone-before-the-stop-went-with-the-store",
                !stood(&mem),
                true
            );
            if moved && stood(&saved) && token.pages() > 0 {
                token.at.retain(|key| !is_page(key));
                token.gone_by = Some(Side::Outside);
            }
        }
        let mut excused = [0; 3];
        for (name, token) in &mut self.tokens {
            let [in_mem, in_saved, in_files] = [&mem, &saved, &files].map(|t| t.contains_key(name));
            if in_mem && !in_saved {
                self.lost_at_a_stop.insert(name.clone());
            }
            if crash_loses_unsaved(in_mem, in_saved, in_files) && token.pages() > 0 {
                token.at.retain(|key| !is_page(key));
                token.lost = true;
                excused[0] += 1;
            }
            // The lost store alone had it that one of two went.
            if token.copied && in_saved {
                let mut pages: BTreeSet<_> = token.at.iter().filter(|key| is_page(key)).collect();
                pages.extend(saved[name].iter().filter(|key| is_page(key)));
                token.more = (token.more).max(pages.len() - token.pages().max(1));
            }
            if token.at.is_empty()
                && (crash_brings_back(token.gone_by, in_mem, in_saved)
                    || (older && token.gone_by == Some(Side::Holon) && !in_mem && in_files))
                && !token.may_return
            {
                token.may_return = true;
                excused[1 + usize::from(token.gone_by == Some(Side::Outside))] += 1;
            }
        }
        // No side left a page so that has such a deletion back.
        for (page, lines) in pages {
            let view = View::from([(page.clone(), lines.clone())]);
            if (tokens(&view).keys())
                .any(|name| self.tokens.get(name).is_some_and(|t| t.may_return))
            {
                for left in &mut self.left {
                    left.entry(page.clone()).or_insert(lines.clone());
                }
            }
        }
        self.started_again = true;
        self.started_since_rest = true;
        self.off_at_start = (pages.iter())
            .filter(|(page, _)| self.taken.contains(*page) && !files_have.contains(*page))
            .map(|(page, lines)| (page.clone(), lines.clone()))
            .collect();
        excused
    }

    /// The store on the disk has a line as both sides had seen it, and the
    /// store just `before` the stop had the edit of Holon: the stop took it
    /// away, unless a file shows it. Returns how many
    /// edits went. A word that a disk had is still wanted, see `crash`.
    pub fn edits_lost(&mut self, [before, saved]: [&View; 2], files: &View) -> u64 {
        let shows = |id: &Option<String>, text: &Option<String>| {
            let mut lines = files.values().flatten();
            lines.any(|line| line.id == *id && Some(&line.text) == text.as_ref())
        };
        let mut lost = 0;
        for line in saved.values().flatten() {
            let Some(id) = &line.id else { continue };
            let taken = self.taken_by_the_stop(id, before, &line.text);
            let Some(texts) = self.texts.get_mut(id) else {
                continue;
            };
            let [file, holon] =
                [Side::Outside, Side::Holon].map(|side| &texts.sides[side as usize]);
            let alone = planted_faults::fault!(
                "holon-file-sync::judge-an-edit-goes-with-the-store-only-beside-one-of-the-file",
                true,
                file.is_some()
            );
            if taken && alone && texts.base == line.text && !shows(&line.id, holon) {
                texts.sides[Side::Holon as usize] = None;
                lost += 1;
            }
        }
        lost
    }

    /// A value that `had` lacks went with the lost store. One that an older
    /// state or a record had is still wanted: Holon took its line away and
    /// keeps the value. Returns how many lines a file still shows without it.
    pub fn hidden_lost(&mut self, had: &BTreeMap<String, String>, files: &View) -> u64 {
        let files = tokens(files);
        let lost: Vec<String> = (self.hidden.iter())
            .filter(|(id, value)| had.get(*id) != Some(value))
            .map(|(id, _)| id.clone())
            .collect();
        for id in &lost {
            self.hidden.remove(id);
        }
        lost.iter().filter(|id| files.contains_key(*id)).count() as u64
    }

    /// Before the judge looks: what both sides changed since the last rest.
    fn lines_left(&mut self, old: &View, new: &View) {
        let all = |view: &View| -> Vec<(String, Line)> {
            let pages = view.iter().filter(|(key, _)| is_page(key));
            let with = |(page, lines): (&String, &Vec<Line>)| {
                let of = |l: &Line| (page.clone(), l.clone());
                lines.iter().map(of).collect::<Vec<_>>()
            };
            pages.flat_map(with).collect()
        };
        self.pages_went(old, new);
        let (old, new) = (all(old), all(new));
        let is_in = |all: &[(String, Line)], (page, line): &(String, Line)| {
            all.iter().any(|(p, l)| p == page && l.id == line.id)
        };
        let left = old.iter().filter(|l| l.1.id.is_some() && !is_in(&new, l));
        self.left_file.extend(left.cloned());
        for (page, line) in &self.left_file {
            let key = (
                page.clone(),
                line.id.clone().expect("only lines with an id"),
            );
            let of_page = (page.clone(), line.clone());
            // A line that stood there before this save came with a write of
            // Holon.
            let by_the_person = planted_faults::fault!(
                "holon-file-sync::judge-a-line-that-holon-wrote-back-was-not-cut",
                !is_in(&old, &of_page),
                true
            );
            if !is_in(&new, &of_page) {
                self.back_in_its_file.remove(&key);
            } else if by_the_person {
                self.back_in_its_file.insert(key);
            }
        }
        for (_, line) in new.iter().filter(|l| l.1.id.is_some() && !is_in(&old, l)) {
            let mut before = old.iter().chain(&self.left_file);
            let of_a_window = (line.id.as_ref()).and_then(|id| self.window_texts.get(id));
            if before.any(|(_, was)| was.id == line.id && was.text != line.text)
                || of_a_window.is_some_and(|(text, _)| *text == line.text)
            {
                self.old_texts.insert(line.id.clone().unwrap());
            }
        }
    }

    /// One change of a person, also one that [`Ledger::did`] gets in parts,
    /// such as a git switch: which lines of a page without a file went where.
    pub fn pages_went(&mut self, old: &View, new: &View) {
        let pages = |view: &View| -> BTreeSet<String> {
            view.keys().filter(|key| is_page(key)).cloned().collect()
        };
        let (had, has) = (pages(old), pages(new));
        let page_of = |id: &Option<String>| {
            has.iter()
                .find(|page| id.is_some() && new[*page].iter().any(|l| l.id == *id))
        };
        for page in &had - &has {
            let changed = |was: &&Line| {
                let mut now = new.values().flatten();
                was.id.is_some() && now.any(|l| l.id == was.id && l.text != was.text)
            };
            let went = old[&page].iter().filter(changed);
            (self.went_with_another_text).extend(went.map(|l| (page.clone(), l.clone())));
        }
        for lines in (&had - &has)
            .intersection(&self.file_came)
            .map(|page| &old[page])
        {
            for (at, top) in lines.iter().enumerate() {
                let Some(page) = page_of(&top.id) else {
                    continue;
                };
                let below = lines[at + 1..].iter().take_while(|l| l.depth > top.depth);
                let along = below.filter(|l| page_of(&l.id).is_none());
                self.taken_along.extend(planted_faults::fault!(
                    "holon-file-sync::judge-a-line-that-another-one-took-along-goes",
                    along
                        .filter_map(|l| Some((l.id.clone()?, page.clone())))
                        .collect(),
                    Vec::new()
                ));
            }
        }
        self.file_came.extend(&has - &had);
    }

    /// [`Ledger::taken_along`] since the start.
    pub fn ever_taken_along(&self) -> BTreeSet<(String, String)> {
        &self.taken_along | &self.along_before
    }

    /// Since the last rest, a person cut the line from a file, and Holon gave
    /// it a text.
    pub fn cut_and_typed(&self, id: &str) -> bool {
        let typed = |[_, holon]: &[Touch; 2]| holon.text;
        self.left_file
            .iter()
            .any(|(_, line)| line.id.as_deref() == Some(id))
            && self.touched.get(id).is_some_and(typed)
    }

    /// Since the last rest.
    pub fn left_the_file_of(&self, id: &str, page: &str) -> bool {
        (self.left_file.iter()).any(|(of, line)| of == page && line.id.as_deref() == Some(id))
    }

    /// Since the last rest, a person cut the line from a file that never showed
    /// a word that Holon had typed into it: `text` is the line in the store.
    pub fn cut_without_a_word_of_holon(&self, id: &str, text: &str) -> bool {
        (self.left_file.iter())
            .filter(|(_, line)| line.id.as_deref() == Some(id))
            .any(|(_, line)| {
                let shown = word_list(&line.text);
                (word_list(text).iter())
                    .any(|w| self.typed_in_holon.contains(w) && !shown.contains(w))
            })
    }

    /// The same, or Holon changed something below the line: it stays on its
    /// page until Holon reads the paste.
    pub fn cut_and_changed(&self, id: &str) -> bool {
        let changed = |[_, holon]: &[Touch; 2]| holon.text || holon.below;
        self.left_file
            .iter()
            .any(|(_, line)| line.id.as_deref() == Some(id))
            && self.touched.get(id).is_some_and(changed)
    }

    /// A person cut the line together with one below it that is
    /// [`Ledger::cut_and_typed`], and both stand in their page: Holon put this
    /// one back only as the parent.
    fn is_back_as_parent(&self, id: &str, store: &View) -> bool {
        let was_cut = |id: &str| (self.left_file.iter()).any(|(_, l)| l.id.as_deref() == Some(id));
        let has_typed_child = |lines: &Vec<Line>| {
            let mut from = (lines.iter()).skip_while(|l| l.id.as_deref() != Some(id));
            from.next().is_some_and(|top| {
                from.take_while(|l| l.depth > top.depth)
                    .filter_map(|l| l.id.as_deref())
                    .any(|below| self.cut_and_typed(below))
            })
        };
        !store.contains_key(id)
            && was_cut(id)
            && !self.cut_and_typed(id)
            && store.values().any(has_typed_child)
    }

    /// A person carried the line to another place while Holon typed into it,
    /// and [`Ledger::two_texts_stay`] found no second text of it.
    pub fn one_text_stands(&self, id: &str) -> bool {
        let pasted = |[file, _]: &[Touch; 2]| file.place && !file.gone;
        self.cut_and_typed(id)
            && self.touched.get(id).is_some_and(pasted)
            && !self.stay_beside.contains(id)
    }

    /// Holon deleted the line, and the files before and after the changes of
    /// the person have it with one text. Whether it moved there, or went along
    /// with a line above it that Holon deleted too (MOVEDORDER1987).
    fn deleted_and_moved(&self, id: &str) -> Option<bool> {
        let by_holon =
            |id: &str| (self.touched.get(id)).is_some_and(|sides| sides[Side::Holon as usize].gone);
        let [was, is] = self.files_since_rest.as_ref().filter(|_| by_holon(id))?;
        let (was, is) = (places(was), places(is));
        let (a, b) = (was.get(id)?, is.get(id)?);
        let one = a.text == b.text && a.page == b.page;
        one.then(|| moved_or_went_along(id, &was, &is, &by_holon))
    }

    pub fn records_went_back(&mut self, store: &View, files: &View) {
        self.older_records = true;
        let Some([was, _]) = self.files_since_rest.as_ref() else {
            return;
        };
        let (was, is, store) = (places(was), places(files), places(store));
        let by_holon =
            |id: &str| (self.touched.get(id)).is_some_and(|sides| sides[Side::Holon as usize].gone);
        let was_cut = |id: &str| was.contains_key(id) && !store.contains_key(id) && !by_holon(id);
        let pasted = |id: &&String| was_cut(id) && moved_or_went_along(id, &was, &is, &was_cut);
        let pasted = Vec::from_iter(is.keys().filter(pasted).cloned());
        self.only_lost_records_knew_the_cut.extend(pasted);
    }

    /// So its deletion holds.
    pub fn deleted_and_did_not_move(&self, id: &str) -> bool {
        // An edit of the file keeps a page that Holon deleted, with this line.
        let page_went = (self.files_since_rest.iter()).any(|[_, is]| {
            (places(is).get(id)).is_some_and(|line| {
                (self.touched.get(&line.page)).is_some_and(|sides| sides[Side::Holon as usize].gone)
            })
        });
        self.deleted_and_moved(id) == Some(false)
            && !page_went
            && !planted_faults::fault!(
                "holon-file-sync::judge-a-line-that-holon-saw-gone-has-only-moved-neighbours",
                self.seen_gone.contains(id) && !self.seen_gone_with_its_parent(id),
                false
            )
    }

    /// The person cut the line above it, which lives, and it came back below
    /// that one.
    pub fn seen_gone_with_its_parent(&self, id: &str) -> bool {
        planted_faults::fault!(
            "holon-file-sync::judge-a-line-that-went-and-came-with-its-parent-was-pasted-itself",
            (self.files_since_rest.iter()).any(|[_, is]| {
                let above = places(is)
                    .get(id)
                    .and_then(|line| line.above.last().cloned());
                above.is_some_and(|up| {
                    let lives = planted_faults::fault!(
                        "holon-file-sync::judge-a-line-goes-with-a-parent-that-holon-deleted",
                        !self.went_in_holon(&up),
                        true
                    );
                    self.seen_gone.contains(&up) && lives
                })
            }),
            false
        )
    }

    /// MOVEDORDER1987: Holon deleted a line, and then the person gave it
    /// another place in one save. They want it, and what went along with it.
    fn want_deleted_lines_that_moved(&mut self, old: &View, new: &View) {
        let (was, is) = (places(old), places(new));
        let deleted = |id: &str| {
            (self.tokens.get(id)).is_some_and(|t| t.at.is_empty() && t.gone_by == Some(Side::Holon))
        };
        let moved =
            |id: &&String| was.contains_key(*id) && moved_or_went_along(id, &was, &is, &deleted);
        let wanted = Vec::from_iter(is.keys().filter(moved).cloned());
        for id in wanted {
            let place = &is[&id];
            for name in word_list(&place.text).iter().chain([&id]) {
                if let Some(token) = self.tokens.get_mut(name)
                    && token.at.is_empty()
                    && token.gone_by == Some(Side::Holon)
                {
                    token.at.insert(place.page.clone());
                }
            }
            self.came_back.insert(id);
            self.wanted_by_order += 1;
        }
    }

    /// A line with this word that [`Ledger::deleted_and_did_not_move`] names.
    pub fn word_that_did_not_move(&self, word: &str) -> bool {
        let before = self
            .files_since_rest
            .iter()
            .flat_map(|[was, _]| was.values());
        before.flatten().any(|l| {
            word_list(&l.text).iter().any(|w| w == word)
                && l.id
                    .as_ref()
                    .is_some_and(|id| self.deleted_and_did_not_move(id))
        })
    }

    /// EARLYTEXTMOVE1987: a line that a person cut and Holon typed into stays
    /// on its page with the text of Holon, and the pasted one with the text of
    /// the person is a line of its own. Its page can be the one to which Holon
    /// moved it. Returns the pages and ids of those that stay.
    pub fn two_texts_stay(&mut self, store: &View) -> Vec<(String, String)> {
        let mut stay = Vec::new();
        for (page, cut) in self.left_file.clone() {
            let id = cut.id.expect("only lines with an id are in this list");
            let moved = planted_faults::fault!(
                "holon-file-sync::judge-a-typed-line-stays-only-on-the-page-of-its-cut",
                (self.touched.get(&id)).is_some_and(|sides| sides[Side::Holon as usize].place),
                false
            );
            let has = |lines: &Vec<Line>| lines.iter().any(|l| l.id.as_ref() == Some(&id));
            let now = store
                .iter()
                .find(|(_, lines)| has(lines))
                .map(|(on, _)| on.clone());
            let page = now.filter(|_| moved).unwrap_or(page);
            let at_home =
                (store.get(&page).into_iter().flatten()).find(|l| l.id.as_ref() == Some(&id));
            let Some(line) = at_home.filter(|_| self.cut_and_typed(&id)) else {
                continue;
            };
            if planted_faults::fault!(
                "holon-file-sync::judge-a-line-that-is-back-in-its-file-was-cut",
                self.back_in_its_file.contains(&(page.clone(), id.clone())),
                false
            ) {
                *self.excused.entry(BACK_IN_ITS_FILE).or_default() += 1;
                continue;
            }
            let words = word_list(&line.text);
            // Holon can have taken each word of the text that the person
            // carried.
            let as_cut = |l: &Line| l.text == cut.text && !cut.text.is_empty();
            let is_pasted = |key: &String, l: &Line| {
                let pasted = word_list(&l.text);
                let of_the_person =
                    |w: &String| (self.tokens.get(w)).is_some_and(|t| t.at.contains(key));
                l.text != line.text
                    && (as_cut(l)
                        || pasted.iter().any(|w| words.contains(w))
                            && pasted.iter().all(of_the_person))
            };
            let mut others = store.iter().filter(|(key, _)| **key != page);
            let Some((at, pasted)) = others
                .find_map(|(key, lines)| Some((key, lines.iter().find(|l| is_pasted(key, l))?)))
            else {
                continue;
            };
            if as_cut(pasted) {
                for word in word_list(&cut.text) {
                    let token = self.tokens.get_mut(&word).expect("a word of a person");
                    if token.at.is_empty() && token.gone_by == Some(Side::Holon) {
                        let stays = (page.clone(), id.clone());
                        self.replaced_beside.insert(word.clone(), stays);
                    }
                    token.at.insert(at.clone());
                }
            };
            self.both_stand(&page, &id, words);
            self.stay_beside.insert(id.clone());
            stay.push((page, id));
        }
        stay
    }

    /// SWITCHBACK1987: a git switch shows a line without a word that the store
    /// has, and with no word that the store lacks. What a person typed into the
    /// old file of a line can be on its way into the store: `whole`, the files
    /// before the switch.
    pub fn switch_shows_older(&mut self, whole: &View, store: &View, after: &View) {
        for (page, lines) in after {
            let its_line = store
                .values()
                .flatten()
                .find(|l| l.id.as_ref() == Some(page));
            self.lines_of_shown_pages
                .extend(its_line.map(|line| (page.clone(), line.text.clone())));
            for line in lines {
                let Some(id) = &line.id else { continue };
                let same = |l: &&Line| l.id == line.id;
                let of_page = || store.get(page).into_iter().flatten().find(same);
                let held = planted_faults::fault!(
                    "holon-file-sync::judge-a-line-that-a-git-switch-moves-has-no-older-text",
                    store.values().flatten().find(same),
                    of_page()
                );
                let old_files = (self.as_lines.iter())
                    .filter(|(old, (on, _))| on == page && !after.contains_key(*old))
                    .filter_map(|(old, _)| whole.get(old));
                let typed = old_files.flatten().find(same).filter(|typed| {
                    held.is_some_and(|held| {
                        word_list(&typed.text).len() > word_list(&held.text).len()
                    })
                });
                let held = planted_faults::fault!(
                    "holon-file-sync::judge-a-word-of-an-old-file-that-a-git-switch-takes-is-not-told",
                    typed,
                    None
                )
                .or(held);
                // A text that Holon read before the switch lands after it.
                let held = planted_faults::fault!(
                    "holon-file-sync::judge-a-word-that-lands-after-a-git-switch-has-no-older-text",
                    held.filter(|held| held.text != line.text)
                        .or_else(|| whole.values().flatten().find(same)),
                    held
                );
                let [old, new] = [Some(line), held].map(|l| l.map(|l| word_list(&l.text)));
                let (Some(mut old), Some(mut new)) = (old, new) else {
                    continue;
                };
                old.sort();
                new.sort();
                let mut rest = new.iter();
                if old.len() < new.len() && old.iter().all(|word| rest.any(|w| w == word)) {
                    let texts = [line.text.clone(), held.unwrap().text.clone()];
                    let moved = (self.touched.get(id))
                        .is_some_and(|sides| sides[Side::Holon as usize].place);
                    let home = (store.iter())
                        .find_map(|(home, lines)| lines.iter().any(|l| same(&l)).then_some(home));
                    if moved && home.is_some_and(|home| home != page) {
                        self.older_in_its_old_file.insert(id.clone(), texts.clone());
                    }
                    self.older_by_switch.insert(id.clone(), texts);
                } else {
                    if (self.older_in_its_old_file.get(id))
                        .is_some_and(|[_, held]| *held == line.text)
                    {
                        self.newer_again.insert(id.clone());
                    }
                    self.older_by_switch.remove(id);
                }
            }
        }
    }

    /// A git switch gives lines to another file.
    pub fn switch_moves(&mut self, before: &View, after: &View) {
        let on = |view: &View| -> BTreeMap<String, String> {
            let ids = |(page, lines): (&String, &Vec<Line>)| {
                let ids = lines.iter().filter_map(|l| l.id.clone());
                Vec::from_iter(ids.map(|id| (id, page.clone())))
            };
            view.iter().flat_map(ids).collect()
        };
        let was = on(before);
        let moved = on(after)
            .into_iter()
            .filter(|(id, page)| was.get(id).is_some_and(|w| w != page));
        self.moved_by_switch.extend(moved.map(|(id, _)| id));
    }

    /// SWITCHBACK1987, 22:26: since the last rest the file of this page lost
    /// the line, and a git switch gave it from one file to another.
    pub fn left_and_switched(&self, id: &str, page: &str) -> bool {
        self.moved_by_switch.contains(id)
            && self
                .left_a_file
                .get(id)
                .is_some_and(|pages| pages.contains(page))
    }

    /// Since a git switch a file shows this line with the text `old`, and the
    /// store had `held` then.
    pub fn shows_older(&self, id: &str, old: &str, held: &str) -> bool {
        (self.older_by_switch.get(id)).is_some_and(|[was, of]| was == old && of == held)
    }

    /// Since a git switch a file shows this line without a word that the store
    /// has, and the person deleted it there.
    pub fn deleted_without_a_word(&self, id: &str, text: &str) -> bool {
        (self.older_by_switch.get(id)).is_some_and(|[old, held]| {
            held == text
                && (self.left_file.iter())
                    .any(|(_, line)| line.id.as_deref() == Some(id) && line.text == *old)
        })
    }

    pub fn was_deleted(&self, id: &str) -> bool {
        (self.left_file.iter()).any(|(_, line)| line.id.as_deref() == Some(id))
    }

    /// CUTFROMAPLACEHOLDER1987: Holon moves a line between these pages.
    /// `unread`: the file of the old page is a placeholder or in a closed
    /// folder now.
    pub fn carried_line_moves(&mut self, id: &str, [from, to]: [&str; 2], unread: bool) {
        self.carried_from_unread.remove(id);
        if self.carried_from.get(id).is_none_or(|page| page != from) {
            self.carried_from.remove(id);
        } else if unread {
            self.carried_from_unread.insert(id.into(), to.into());
        }
    }

    /// COPYFROMAPLACEHOLDER1987: Holon moves a line between these pages. It
    /// goes back when `to` is the page of the old file, which showed the line
    /// and could not be read when the copy came. `only_there`: no other file
    /// that can be read shows the line now, so the person deleted the copy.
    /// Asked before [`Ledger::carried_line_moves`] forgets the way of the line.
    pub fn copy_is_put_back(&mut self, id: &str, [from, to]: [&str; 2], only_there: bool) {
        let is =
            |pages: &BTreeMap<String, String>, page: &str| pages.get(id).is_some_and(|p| p == page);
        if only_there
            && is(&self.carried_from, to)
            && is(&self.carried_from_unread, from)
            && self.copied_from_unread.contains_key(id)
        {
            self.copies_put_back.insert(id.into(), to.into());
        }
    }

    /// MOVEUNDONEBYSWITCH1987: Holon moved a line since the last rest, and the
    /// files that a git switch brings show it on its old page only.
    pub fn switch_undoes_moves(&mut self, store: &View, before: &View, after: &View) {
        let has = |view: &View, page: &str, id: &str| {
            (view.get(page).into_iter().flatten()).any(|l| l.id.as_deref() == Some(id))
        };
        let undone = |id: &str| {
            let here = |view: &View| view.keys().find(|page| has(view, page, id)).cloned();
            here(store).is_some_and(|home| {
                has(before, &home, id)
                    && !has(after, &home, id)
                    && here(after).is_some_and(|old| is_page(&old))
            })
        };
        let moved = (self.touched.iter())
            .filter(|(_, sides)| sides[Side::Holon as usize].place)
            .map(|(id, _)| id.clone());
        let undone = Vec::from_iter(moved.filter(|id| undone(id)));
        self.undone_moves.extend(undone);
    }

    /// A person moved a line that has no id in the file. Holon can have given
    /// it one and deleted it.
    pub fn moved_without_id(&mut self, words: &[String]) {
        for id in words.iter().filter_map(|word| self.gone_in_holon.get(word)) {
            let touched = self.touched.entry(id.clone()).or_default();
            touched[Side::Outside as usize].place = true;
        }
    }

    fn both_stand(&mut self, page: &str, id: &str, words: Vec<String>) {
        for name in words.iter().map(String::as_str).chain([id]) {
            let token = (self.tokens.get_mut(name)).expect("a name of a line of a person");
            token.at.insert(page.into());
            token.copied = true;
        }
        self.may_double.extend(words);
        self.contested.insert(id.into());
        for left in &mut self.left {
            left.remove(page);
        }
    }

    /// TYPEDMOVE1987 for the line above the typed one: it stands in its page
    /// and one more time, with the same text, where the person pasted it.
    /// `told`: its one notice is there. Returns how many.
    pub fn parents_stay(&mut self, store: &View, told: impl Fn(&str, &str) -> bool) -> u64 {
        let cut = (self.left_file.iter())
            .map(|(page, l)| (page.clone(), l.id.clone().expect("a line with an id")));
        let mut count = 0;
        for (page, id) in cut.collect::<BTreeSet<_>>() {
            let mut at_home = store.get(&page).into_iter().flatten();
            let Some(line) = at_home.find(|l| l.id.as_ref() == Some(&id)) else {
                continue;
            };
            let words = word_list(&line.text);
            let stand = |(key, lines): (&String, &Vec<Line>)| {
                let times = lines.iter().filter(|l| l.text == line.text).count();
                (key.clone(), times)
            };
            let others: Vec<_> = (store.iter().map(stand))
                .filter(|(key, times)| *times > usize::from(*key == page))
                .collect();
            let pasted = |key: &String| {
                (words.iter()).all(|w| self.tokens.get(w).is_some_and(|t| t.at.contains(key)))
            };
            let one_paste = matches!(&others[..], [(key, 1)] if *key != page && pasted(key));
            if !words.is_empty()
                && one_paste
                && self.is_back_as_parent(&id, store)
                && planted_faults::fault!(
                    "holon-file-sync::judge-the-parent-of-a-typed-line-stands-two-times-without-its-notice",
                    told(&id, &page),
                    true
                )
            {
                self.both_stand(&page, &id, words);
                count += 1;
            }
        }
        count
    }

    /// A stop lost the last move of the line, and `page`, over which it went,
    /// is the last one that the store or a file still has it on.
    pub fn move_was_lost(&mut self, line: &Line, page: &str) {
        for name in line.id.iter().cloned().chain(word_list(&line.text)) {
            let Some(token) = self.tokens.get_mut(&name) else {
                continue;
            };
            if !token.copied && token.pages() > 0 {
                token.at.retain(|key| !is_page(key));
                token.at.insert(page.into());
            }
        }
        for left in &mut self.left {
            left.remove(page);
        }
    }

    pub fn at_rest(&mut self) {
        let shown = (self.moved_then_deleted.iter()).filter(|(_, how)| {
            matches!(
                how,
                MovedThenDeleted::BesideTheNewFile | MovedThenDeleted::BesideItsOwnFile
            )
        });
        self.deleted_beside_the_new_file
            .extend(shown.map(|(id, _)| id.clone()));
        self.unreadable_at_rest.clone_from(&self.unreadable);
        let gave_way = Vec::from_iter(self.names.keys().filter(|p| self.name_gave_way(p)).cloned());
        self.contested.extend(gave_way);
        let moved = |id: &&String| self.deleted_and_moved(id) == Some(true);
        let moved = Vec::from_iter(self.touched.keys().filter(moved).cloned());
        self.contested.extend(moved);
        for (id, [a, b]) in self.touched.clone() {
            if self.contested_now(&id) {
                let on_both = self.deleted_in_one_file.contains(&id);
                if !on_both && ((a.gone && b.place) || (a.place && b.gone)) {
                    self.moved_and_deleted.insert(id.clone());
                }
                self.contested.insert(id);
            }
        }
    }

    /// No side changed the page since the last rest.
    pub fn is_left_alone(&self, page: &str) -> bool {
        self.left.iter().all(|left| !left.contains_key(page))
    }

    /// The lines of a page that only one side changed since the last rest, when
    /// the other side did nothing to one of them. The set: those that it
    /// deleted in one file while another one showed them.
    pub fn left_by_one_side(&self, page: &str) -> Option<(&Vec<Line>, BTreeSet<String>)> {
        let [outside, holon] = self.left.each_ref().map(|left| left.get(page));
        let (lines, other) = match (outside, holon) {
            (Some(_), None)
                if planted_faults::fault!(
                    "holon-file-sync::judge-an-act-in-an-older-text-says-how-the-page-stands",
                    self.show_an_old_text.contains(page),
                    false
                ) =>
            {
                return None;
            }
            (Some(lines), None) => (lines, Side::Holon),
            (None, Some(lines)) => (lines, Side::Outside),
            _ => return None,
        };
        let touched = |id: &&str| {
            (self.touched.get(*id)).is_some_and(|sides| sides[other as usize] != Touch::default())
        };
        let ids = lines.iter().filter_map(|l| l.id.as_deref());
        if touched(&page) {
            return None;
        }
        let touched: BTreeSet<String> = ids.filter(touched).map(Into::into).collect();
        let beside = planted_faults::fault!(
            "holon-file-sync::judge-a-page-is-not-checked-beside-a-line-deleted-in-its-old-file",
            touched.is_subset(&self.deleted_in_one_file),
            touched.is_empty()
        );
        beside.then_some((lines, touched))
    }

    /// A page on which both sides acted, and a line of it that only one side
    /// touched since the last rest, or no side: `is` has it with another text,
    /// below another parent, or on the other side of a line beside it.
    pub fn not_as_one_side_left_it(
        &self,
        page: &str,
        is: &[Line],
        text_of: impl Fn(&Line) -> String,
        mut has_a_reason: impl FnMut(&Line, Option<&str>, Option<&'static str>) -> bool,
    ) -> Option<(bool, String)> {
        if planted_faults::fault!(
            "holon-file-sync::judge-no-page-is-compared-beside-an-unreadable-file",
            false,
            !self.unreadable.is_empty()
        ) {
            return None;
        }
        let stale = self.show_an_old_text.contains(page);
        let views = [Side::Outside, Side::Holon]
            .into_iter()
            .filter(|side| !(stale && *side == Side::Outside))
            .filter_map(|side| Some((side, self.left[side as usize].get(page)?)));
        let id_at = |lines: &[Line], at: Option<usize>| at.map(|at| lines[at].id.clone());
        let mut order = None;
        for (side, left) in views {
            let by_other = |id: &String| {
                (self.touched.get(id)).map_or(Touch::default(), |by| by[1 - side as usize])
            };
            let stays = |id: &String| {
                let by = by_other(id);
                !(by.gone || by.place || by.order || by.along)
                    && self
                        .tokens
                        .get(id)
                        .is_some_and(|t| !t.copied && t.pages() == 1)
            };
            // The other side saw lines without an id: what it does to one of
            // them is not known by its id. And this side can have put the line
            // elsewhere.
            let other = self.left[1 - side as usize].get(page);
            let not_known = |id: &String| {
                let has = |lines: &Vec<Line>| lines.iter().any(|l| l.id.as_ref() == Some(id));
                let mut views = self.left[side as usize].iter();
                if planted_faults::fault!(
                    "holon-file-sync::judge-each-line-has-its-id-in-both-views",
                    other.is_some_and(|lines| lines.iter().any(|l| l.id.is_none()) && !has(lines)),
                    false
                ) {
                    Some(NO_ID_IN_THE_OTHER_VIEW)
                } else if planted_faults::fault!(
                    "holon-file-sync::judge-a-line-is-on-one-page-of-a-view",
                    views.any(|(of, lines)| of != page && has(lines)),
                    false
                ) {
                    Some(ON_ANOTHER_PAGE_OF_THE_VIEW)
                } else {
                    None
                }
            };
            // Of each parent, the last line before this one that only this side
            // moved.
            let mut beside: BTreeMap<Option<usize>, usize> = BTreeMap::new();
            let mut of_this_file = BTreeSet::new();
            for (n, line) in left.iter().enumerate() {
                let Some(id) = line.id.as_ref() else { continue };
                // The view has the lines of two files of a page one after the
                // other.
                if planted_faults::fault!(
                    "holon-file-sync::judge-two-files-of-a-page-are-one-list-of-lines",
                    !of_this_file.insert(id),
                    false
                ) {
                    beside.clear();
                    of_this_file = BTreeSet::from([id]);
                }
                let Some(at) = is.iter().position(|l| l.id.as_ref() == Some(id)) else {
                    continue;
                };
                let by = by_other(id);
                let not_known = not_known(id);
                let wanted = text_of(line);
                if !(by.text || by.gone || by.place)
                    && is[at].text != wanted
                    && !has_a_reason(&is[at], Some(&wanted), not_known)
                {
                    let has = &is[at].text;
                    return Some((false, format!("{id} has {has:?}, {side:?} left {wanted:?}")));
                }
                let [was_below, below] = [parent_of(left, n), parent_of(is, at)];
                let [was, now] = [id_at(left, was_below), id_at(is, below)];
                // A new parent has no id in the view of the person.
                let known = was.as_ref().is_none_or(|up| up.as_ref().is_some_and(stays));
                if !stays(id) || !known {
                    continue;
                }
                let turned = beside
                    .get(&was_below)
                    .copied()
                    .filter(|before| *before > at);
                let in_old_file = || {
                    let of = self.was_in_an_old_file.get(id)?;
                    let there =
                        side == Side::Outside && was.is_none() && self::below(is, of).contains(id);
                    planted_faults::fault!(
                        "holon-file-sync::judge-a-line-pasted-into-an-old-file-stands-where-the-view-has-it",
                        there,
                        false
                    )
                    .then_some(PASTED_INTO_AN_OLD_FILE)
                };
                let order_lost = |before: usize| {
                    let pair = (is[before].id.clone()?, id.clone());
                    planted_faults::fault!(
                        "holon-file-sync::judge-a-stop-loses-no-order",
                        self.order_lost_by_a_stop.contains(&pair),
                        false
                    )
                    .then_some(ORDER_LOST_BY_A_STOP)
                };
                let not_known = not_known.or_else(|| match was != now {
                    true => in_old_file(),
                    false => turned.and_then(order_lost),
                });
                if (was != now || turned.is_some()) && has_a_reason(&is[at], None, not_known) {
                    continue;
                }
                if not_known.is_some() {
                    continue;
                }
                if was != now {
                    return Some((
                        false,
                        format!("{id} is below {now:?}, {side:?} left it below {was:?}"),
                    ));
                }
                if let Some(before) = beside.insert(was_below, at)
                    && before > at
                {
                    let other = &is[before].id;
                    order.get_or_insert((
                        true,
                        format!("{id} is before {other:?}, {side:?} left it behind"),
                    ));
                }
            }
        }
        order
    }

    /// Another page than `page` is to have both lines.
    pub fn on_another_page_too(&self, a: &str, b: &str, page: &str) -> bool {
        let [a, b] = [a, b].map(|id| &self.tokens[id].at);
        a.intersection(b).any(|key| is_page(key) && key != page)
    }

    /// The user added the line or moved it in Holon since the last rest.
    pub fn placed_in_holon(&self, id: &str) -> bool {
        (self.touched.get(id)).is_some_and(|by| by[Side::Holon as usize].place)
    }

    /// The words that a person took out of a line in its file, before Holon
    /// moves this line to another page: the move is no wish to have them again.
    /// Only words that stood at a rest: the records with them are saved. When
    /// the whole line went, the move wants the line again, and its words with
    /// it.
    fn moved_after_it_was_taken_off(
        &self,
        lines: &View,
        old: &BTreeMap<String, BTreeSet<String>>,
        new: &BTreeMap<String, BTreeSet<String>>,
    ) -> BTreeSet<String> {
        let moves = |(word, keys): &(&String, &BTreeSet<String>)| {
            let now = new.get(*word);
            now.is_some_and(|now| keys.is_disjoint(now) && now.len() == keys.len())
        };
        let is_off = |id: &String| {
            (self.tokens.get(id)).is_some_and(|t| t.at.is_empty() && t.gone_in_a_file())
        };
        let went_with_its_line = |word: &String| {
            planted_faults::fault!(
                "holon-file-sync::judge-a-word-that-went-with-its-line-is-not-wanted-after-a-move",
                (lines.values().flatten())
                    .any(|l| l.id.as_ref().is_some_and(is_off) && word_list(&l.text).contains(word)),
                false
            )
        };
        // The person took out one word and left the second one.
        let second = |t: &Token| {
            planted_faults::fault!(
                "holon-file-sync::judge-a-copied-word-goes-with-a-moved-line",
                t.copied && !t.one_went,
                false
            )
        };
        let taken_off = |word: &String| {
            let token = self.tokens.get(word);
            is_word(word)
                && !went_with_its_line(word)
                && self.stood_at_rest.contains(word)
                && token.is_some_and(|t| t.at.is_empty() && t.gone_in_a_file() && !second(t))
        };
        planted_faults::fault!(
            "holon-file-sync::judge-a-move-in-holon-wants-a-word-that-a-person-took-off",
            old.iter()
                .filter(moves)
                .map(|(word, _)| word.clone())
                .filter(taken_off)
                .collect(),
            BTreeSet::new()
        )
    }

    /// Limit #2082 at a free path: a file with an older text than `last`, the
    /// last sync of its page, comes back. What only this sync had goes with it,
    /// and what Holon has that no sync had is still wanted. Returns how many
    /// names and blocks go.
    pub fn older_text_comes_back(&mut self, page: &str, last: &[Line], now_lines: &[Line]) -> u64 {
        let of = |lines: &[Line]| tokens(&View::from([(page.to_string(), lines.to_vec())]));
        let now = of(now_lines);
        let mut went = 0;
        for name in of(last).into_keys().filter(|name| !now.contains_key(name)) {
            let Some(token) = self.tokens.get_mut(&name) else {
                continue;
            };
            if token.at.remove(page) {
                went += 1;
                if token.at.is_empty() {
                    token.gone_by = Some(Side::Outside);
                }
            }
        }
        let shown = blocks_of(now_lines);
        let mut gone = blocks_of(last);
        gone.retain(|(_, text)| shown.iter().all(|(_, is)| is != text));
        if let Some(wanted) = self.blocks.get_mut(page) {
            let stood = wanted.len();
            planted_faults::fault!(
                "holon-file-sync::judge-an-older-text-at-a-free-path-keeps-the-blocks",
                wanted.retain(|block| !gone.contains(block)),
                ()
            );
            went += (stood - wanted.len()) as u64;
        }
        went
    }

    /// The text that came back lacks what Holon changed since: the page is not
    /// as this text shows it, though only a person did something.
    pub fn shows_an_old_text(&mut self, page: &str) {
        self.left[Side::Outside as usize].remove(page);
        self.show_an_old_text.insert(page.into());
    }

    /// Holon deleted the line since the last rest, also when a file shows it
    /// again.
    pub fn line_went_in_holon(&self, id: &str) -> bool {
        (self.touched.get(id)).is_some_and(|sides| sides[Side::Holon as usize].gone)
    }

    /// A person deleted the line or the page in Holon.
    pub fn holon_deleted(&self, name: &str) -> bool {
        (self.tokens.get(name)).is_some_and(|t| t.at.is_empty() && t.gone_by == Some(Side::Holon))
    }

    pub fn words_that_went_in_holon(&self) -> BTreeSet<String> {
        let went = |name: &&String| is_word(name) && self.holon_deleted(name);
        self.tokens.keys().filter(went).cloned().collect()
    }

    /// A notice told that the page lives, so a person took it away after that.
    pub fn went_after_its_notice(&mut self, page: &str) {
        self.tokens.get_mut(page).unwrap().gone_by = Some(Side::Outside);
    }

    /// Nobody wants this page any more, nor what its file `off` shows. What
    /// Holon put on the page since stays wanted.
    pub fn goes_with_its_page(&mut self, page: &str, off: &[Line]) {
        let shown = tokens(&View::from([(page.to_string(), off.to_vec())]));
        for (name, token) in &mut self.tokens {
            if planted_faults::fault!(
                "holon-file-sync::judge-a-word-typed-over-a-file-that-is-back-goes-with-it",
                !shown.contains_key(name),
                false
            ) {
                continue;
            }
            token.at.remove(page);
            if name == page {
                token.at.clear();
            }
        }
    }

    /// The words that an undo alone put into these lines of a file.
    pub fn undone_in(&self, lines: &[Line]) -> Vec<String> {
        let words = lines.iter().flat_map(|line| word_list(&line.text));
        let is_undone = |word: &String| {
            planted_faults::fault!(
                "holon-file-sync::judge-each-word-of-a-file-that-is-back-was-undone",
                self.undone_unseen.contains(word) && self.tokens[word].at.is_empty(),
                true
            )
        };
        words.filter(is_undone).collect()
    }

    /// A person put the file of the page back. What Holon took away from a line
    /// stays away when the file shows this line as in `known`, the text of the
    /// last sync; of an edited line that Holon has, each word of `known`.
    /// Returns how many names stay away.
    pub fn put_back(&mut self, page: &str, before: &View, after: &View, known: &[Line]) -> u64 {
        let is_old = |line: &&Line| (known.iter()).any(|k| k.id == line.id && k.text == line.text);
        let mut old = Vec::from_iter(after[page].iter().filter(is_old).cloned());
        for line in after[page].iter().filter(|line| line.id.is_some()) {
            let id = line.id.as_ref().unwrap();
            // The file took the line with it when it went.
            let lives = !self.holon_deleted(id);
            let was = known.iter().find(|k| k.id == line.id).filter(|_| lives);
            old.extend(was.map(|was| {
                let was = word_list(&was.text);
                let mut both = word_list(&line.text);
                both.retain(|word| was.contains(word));
                Line {
                    text: both.join(" "),
                    ..line.clone()
                }
            }));
        }
        let names = tokens(&View::from([(page.to_string(), old)]));
        let gone: Vec<String> = (names.into_keys())
            .filter(|name| !known.is_empty() || name != page)
            .filter(|name| self.holon_deleted(name))
            .collect();
        let undone = self.undone_in(&after[page]);
        self.touch(Side::Outside, before, after);
        self.changed(Side::Outside, before, after, &Unwanted::new());
        for word in undone {
            self.tokens.get_mut(&word).unwrap().at.clear();
        }
        let mut stay_away = 0;
        for name in gone {
            let at = &mut self.tokens.get_mut(&name).unwrap().at;
            stay_away += u64::from(!at.is_empty());
            at.clear();
        }
        stay_away
    }

    /// The page stayed when its file went, and the file is back as `file`. What
    /// the person had taken out of it before it went, and no look saw, goes
    /// now. A line that went as a whole stays when Holon has it (`stored`) in
    /// another form than the last sync (`known`). Returns how many names went.
    pub fn taken_out_before(
        &mut self,
        page: &str,
        file: &[Line],
        known: &[Line],
        stored: &[Line],
    ) -> u64 {
        let shows = tokens(&View::from([(page.to_string(), file.to_vec())]));
        let mut out = 0;
        for line in known.iter().filter(|line| line.id.is_some()) {
            if !file.iter().any(|l| l.id == line.id) && !stored.contains(line) {
                continue;
            }
            for name in names_of_line(line) {
                if shows.contains_key(&name)
                    || planted_faults::fault!(
                        "holon-file-sync::judge-a-file-that-is-back-takes-out-each-word-that-it-lacks",
                        !self.out_by_person.contains(&name),
                        false
                    )
                {
                    continue;
                }
                let token = self.tokens.get_mut(&name).expect("the last sync had it");
                if token.at.remove(page) {
                    out += 1;
                    if token.at.is_empty() {
                        token.gone_by = Some(Side::Outside);
                    }
                }
            }
        }
        out
    }

    /// The lines of the text that comes back, with their words, that the last
    /// sync of `page` had and that live on another page now, and where.
    pub fn moved_off(
        &self,
        page: &str,
        after: &View,
        last: &[Line],
    ) -> Vec<(String, BTreeSet<String>)> {
        let lives = |id: &String| {
            let token = self.tokens.get(id)?;
            let away = !token.copied && token.pages() == 1 && !token.at.contains(page);
            away.then(|| token.at.clone())
        };
        let mut out = Vec::new();
        for line in &after[page] {
            let known = last.iter().any(|l| l.id.is_some() && l.id == line.id);
            let Some(at) = line.id.as_ref().filter(|_| known).and_then(lives) else {
                continue;
            };
            let names = line.id.iter().cloned().chain(word_list(&line.text));
            out.extend(names.map(|name| {
                let stays_away = self.holon_deleted(&name);
                (
                    name,
                    if stays_away {
                        BTreeSet::new()
                    } else {
                        at.clone()
                    },
                )
            }));
        }
        out
    }

    /// BACKBESIDEMOVED1987: each of these lives once, where Holon put it. A
    /// word that Holon took away in the meantime stays away.
    pub fn stay_moved(&mut self, page: &str, away: Vec<(String, BTreeSet<String>)>) {
        if !away.is_empty() {
            self.shows_an_old_text(page);
        }
        for (name, at) in away {
            let token = self.tokens.get_mut(&name).expect("the text shows it");
            token.at = at;
        }
    }

    /// Holon took the text `off` from the page and expected `before`. A line
    /// that `off` lacks is no deletion (contract, W3), so Holon keeps it when
    /// the store has it. A line that has its id in another file is moved.
    /// Returns how many lines stay so.
    pub fn text_came_off(
        &mut self,
        page: &str,
        before: &[Line],
        off: &[Line],
        store: &[Line],
    ) -> u64 {
        let words = |lines: &[Line]| -> BTreeSet<String> {
            lines.iter().flat_map(|l| word_list(&l.text)).collect()
        };
        let (had, has) = (words(before), words(off));
        // A new text of a line without an id looks like a line that went.
        let typed_over = (off.iter().filter(|l| l.id.is_none()))
            .any(|l| word_list(&l.text).iter().all(|w| !had.contains(w)));
        let lacks = |line: &&Line| match &line.id {
            Some(id) => {
                off.iter().all(|l| l.id.as_ref() != Some(id))
                    && self.tokens.get(id).is_none_or(|t| t.at.is_empty())
            }
            None => !typed_over && word_list(&line.text).iter().all(|w| !has.contains(w)),
        };
        let stored = words(store);
        let ids: BTreeSet<_> = store.iter().filter_map(|l| l.id.as_ref()).collect();
        let kept: Vec<Line> = (before.iter().filter(lacks))
            .filter(|l| word_list(&l.text).iter().all(|w| stored.contains(w)))
            .cloned()
            .collect();
        for line in &kept {
            let id = line.id.iter().filter(|id| ids.contains(id)).cloned();
            for name in id.chain(word_list(&line.text)) {
                let token = self.tokens.entry(name.clone()).or_default();
                token.at.insert(page.into());
                if is_word(&name) {
                    if line.id.is_none() {
                        self.cut_before_its_id.insert(name.clone(), page.into());
                    }
                    self.may_double.insert(name);
                }
            }
        }
        if !kept.is_empty() {
            for left in &mut self.left {
                left.entry(page.into()).or_insert(store.to_vec());
            }
        }
        kept.len() as u64
    }

    pub fn contested(&self, id: &str) -> bool {
        self.contested.contains(id)
            || self.contested_now(id)
            || self.name_gave_way(id)
            || self.deleted_and_moved(id) == Some(true)
    }

    fn name_gave_way(&self, page: &str) -> bool {
        self.two_names(page)
            .is_some_and(|names| names.given_way.is_some())
    }

    pub fn line_was_cut_from_old_text(&mut self, id: String, page: &str, text: &str) {
        let shown = word_list(text).into_iter().collect();
        self.shown_in_old_text.insert(id.clone(), shown);
        self.line_was_cut(id, page);
    }

    pub fn pages_that_an_old_window_cut_it_from(&self, id: &str) -> impl Iterator<Item = &String> {
        let is_old = self.shown_in_old_text.contains_key(id);
        (self.cut.iter())
            .filter(move |(cut, _)| is_old && cut == id)
            .map(|(_, page)| page)
    }

    pub fn line_was_cut(&mut self, id: String, page: &str) {
        self.cut.insert((id.clone(), page.into()));
        self.news.entry((id, page.into())).or_default();
    }

    /// The text of a kept copy has an older value of a line that a crash
    /// brought back into the store.
    pub fn has_an_older_line(&self, at: &str, text: &str) -> bool {
        (self.older_lines.iter())
            .any(|(old, copy)| copy.as_deref().is_none_or(|c| c == at) && shows_old(text, old))
    }

    /// The text has a line that stands at another place in the older store. For
    /// a line with an older text [`Ledger::has_an_older_line`] decides alone.
    pub fn has_a_line_that_went_back(&self, text: &str) -> bool {
        let older_text = |id: &String| self.older_lines.keys().any(|(of, _)| of == id);
        (self.went_back.iter()).any(|id| !older_text(id) && text.contains(id.as_str()))
    }

    /// The copy at `at` was made: no later copy has its older lines as a
    /// reason.
    pub fn copy_was_made(&mut self, at: &str, text: &str) {
        for (old, copy) in &mut self.older_lines {
            if copy.is_none() && shows_old(text, old) {
                *copy = Some(at.into());
            }
        }
    }

    /// A crash brought a line back into the page that no file has any more.
    pub fn has_older_lines(&self, page: &str) -> bool {
        self.older_pages.contains(page)
    }

    /// A person took this text out of a file of the page.
    pub fn was_cut(&self, text: &str, page: &str) -> bool {
        let new = (self.adopted.iter()).filter(|(_, of)| *of == page);
        let keys: Vec<String> = (new.map(|(path, _)| new_key(path)))
            .chain([page.to_string()])
            .collect();
        let words = word_list(text);
        !words.is_empty()
            && (words.iter())
                .all(|w| (keys.iter()).any(|key| self.cut.contains(&(w.clone(), key.clone()))))
    }

    /// A person took this line out of the file of the page, which did not show
    /// yet what a person typed into the line in Holon (LINESSTAYTYPED).
    pub fn was_cut_without_new_words(&self, id: &str, text: &str, about: &About) -> bool {
        let About::Line(page) = about else {
            return false;
        };
        let all_typed = || {
            let words = word_list(text);
            !words.is_empty() && words.iter().all(|w| self.typed_in_holon.contains(w))
        };
        let replaced = self.cut.contains(&(id.into(), page.id().into())) && all_typed();
        self.is_news(id, page.id(), about)
            && (replaced
                || self.cut_beside_typed_words(text, page.id())
                || self.cut_beside(text, page.id(), |w| {
                    (self.shown_in_old_text.get(id)).is_some_and(|shown| !shown.contains(w))
                }))
    }

    /// Some words of the line went from the file, and the others were typed in
    /// Holon.
    pub fn cut_beside_typed_words(&self, text: &str, page: &str) -> bool {
        self.cut_beside(text, page, |w| self.typed_in_holon.contains(w))
    }

    fn cut_beside(&self, text: &str, page: &str, is_new: impl Fn(&String) -> bool) -> bool {
        let cut = |word: &String| self.cut.contains(&(word.clone(), page.to_string()));
        let (gone, stay): (Vec<_>, Vec<_>) = word_list(text).into_iter().partition(cut);
        !gone.is_empty() && !stay.is_empty() && stay.iter().all(is_new)
    }

    pub fn replaced_is_told(&mut self, notices: &[Notice]) {
        let told = |page: &String| {
            notices.iter().any(|n| {
                matches!((&n.about, &n.what), (About::Page(p), What::NoFile(WhyNoFile::Replaced { .. }))
                    if p.id() == page)
            })
        };
        for (_, went) in self.went_from.iter_mut().filter(|(page, _)| told(page)) {
            went.replaced = true;
            went.told = true;
        }
    }

    /// `read`: what Holon had read of the file.
    pub fn page_went_from(&mut self, page: &str, at: &str, read: &[Line]) {
        let names = tokens(&View::from([(page.into(), read.to_vec())]))
            .into_keys()
            .collect();
        let went = WentFrom {
            at: at.into(),
            names,
            replaced: false,
            told: false,
        };
        self.went_from.insert(page.into(), went);
    }

    pub fn file_went(&mut self, page: &str) {
        self.taken.insert(page.into());
        self.news.entry((page.into(), page.into())).or_default();
    }

    /// No other notice told it yet.
    pub fn is_news(&self, what: &str, page: &str, about: &About) -> bool {
        let told = self.news.get(&(what.to_string(), page.to_string()));
        told.is_some_and(|by| by.as_ref().is_none_or(|by| by == about))
    }

    pub fn told(&mut self, news: &[News], about: &About) {
        for one in news {
            if let Some(by) = self.news.get_mut(one) {
                by.get_or_insert_with(|| about.clone());
            }
        }
    }

    /// What a notice told is no news any more when the notice goes.
    pub fn notices_are(&mut self, now: &[Notice]) {
        let old_text = |n: &Notice| match (&n.about, &n.what) {
            (About::Line(line), What::Overruled(Overruled::OldText)) => Some(line.id().into()),
            _ => None,
        };
        self.told_old_texts = now.iter().filter_map(old_text).collect();
        self.copy_is_told = now.iter().any(|n| matches!(n.what, What::KeptCopy { .. }));
        let life = |n: &Notice| match (&n.about, &n.what) {
            (About::Line(line), What::Overruled(Overruled::Life)) => Some(line.id().into()),
            _ => None,
        };
        self.told_lives = now.iter().filter_map(life).collect();
        self.news.retain(|(id, _), by| {
            let tells = |n: &Notice| match &n.what {
                What::LinesStay(lines) => lines.iter().any(|line| line.id() == id),
                _ => true,
            };
            by.as_ref()
                .is_none_or(|by| now.iter().any(|n| n.about == *by && tells(n)))
        });
    }

    /// A start tells again each notice that stood at the crash.
    pub fn no_notice_stands(&mut self) {
        self.news.values_mut().for_each(|by| *by = None);
    }

    /// Since the last rest.
    pub fn both_changed(&self, page: &str) -> bool {
        let both = |sides: &[Touch; 2]| sides.iter().all(|side| *side != Touch::default());
        self.touched.get(page).is_some_and(both)
    }

    /// Since the last rest.
    pub fn holon_changed(&self, page: &str) -> bool {
        let sides = self.touched.get(page);
        sides.is_some_and(|sides| sides[Side::Holon as usize] != Touch::default())
    }

    /// Since the last rest.
    pub fn contested_now(&self, id: &str) -> bool {
        self.touched.get(id).is_some_and(|[outside, holon]| {
            let mut outside = *outside;
            // The line lives in the other file that showed it.
            let how = self.moved_then_deleted.get(id);
            outside.gone &= !matches!(
                how,
                Some(MovedThenDeleted::BesideTheNewFile | MovedThenDeleted::BesideItsOwnFile)
            );
            holon.meets(outside)
        })
    }

    /// The user deleted this line or page in Holon.
    pub fn went_in_holon(&self, id: &str) -> bool {
        (self.touched.get(id)).is_some_and(|by| by[Side::Holon as usize].gone)
    }

    /// The user deleted a line in Holon that a person had copied.
    pub fn original_went_in_holon(&self, id: &str) -> bool {
        let token = self.tokens.get(id);
        token.is_some_and(|t| t.copied && t.one_went) && self.went_in_holon(id)
    }

    /// Nobody did anything to the line itself since the last rest.
    pub fn is_untouched(&self, id: &str) -> bool {
        (self.touched.get(id)).is_none_or(|sides| *sides == [Touch::default(); 2])
    }

    /// For a notice that comes now: what it tells about can be over.
    pub fn since_the_last_rest(&self) -> Ledger {
        Ledger {
            copies: &self.copies | &self.were_copies,
            unreadable: &self.unreadable | &self.were_unreadable,
            ..self.clone()
        }
    }

    /// A person changed the file of the page of this copy, and the records are
    /// from before Holon's write of it: they cannot tell the word of Holon that
    /// the person saw from one that nobody saw.
    pub fn copy_of_older_records(&self, text: &str) -> bool {
        self.older_records
            && (self.left[Side::Outside as usize].keys()).any(|page| text.contains(page.as_str()))
    }

    /// Holon took a line or a word away, and a person saved a file that shows
    /// it. After a start nobody can tell whether the record is older than that.
    pub fn copy_at_a_start(&self, text: &str) -> bool {
        let gone = |(id, sides): (&String, &[Touch; 2])| {
            sides[Side::Holon as usize].gone && text.contains(id.as_str())
        };
        let words = word_list(text);
        let replaced = |word: &String| {
            (self.tokens.get(word))
                .is_some_and(|t| t.at.is_empty() && t.gone_by == Some(Side::Holon))
        };
        let saved = (self.files_since_rest.iter()).any(|[was, is]| was != is);
        self.started_since_rest
            && saved
            && (self.touched.iter().any(gone) || words.iter().any(replaced))
    }

    /// A value that went with an excuse is not wanted any more.
    pub fn hidden_now(&mut self, seen: &Seen) {
        let ids = seen.store.values().flatten().filter_map(|l| l.id.as_ref());
        for id in ids.chain(seen.store.keys()) {
            match seen.hidden.get(id) {
                Some(value) => _ = self.hidden.insert(id.clone(), value.clone()),
                None => _ = self.hidden.remove(id),
            }
        }
    }

    /// The disk refuses each change at this path now.
    pub fn refuses(&self, path: &str) -> bool {
        self.read_only.contains("") || self.read_only.contains(path)
    }

    /// Such a file asks no more. A copy with lines ends no question about
    /// another file of its page.
    pub fn files_with_lines(&mut self, seen: &Seen) {
        let pages = || seen.files.values().filter_map(|f| f.page.as_ref());
        let asks = |page: &String| {
            planted_faults::fault!(
                "holon-file-sync::judge-a-copy-with-lines-ends-the-question-about-an-emptied-file",
                pages().any(|(of, lines)| of.as_ref() == Some(page) && lines.is_empty()),
                false
            )
        };
        for (page, lines) in pages() {
            if let Some(page) = page
                && !lines.is_empty()
                && !asks(page)
            {
                self.emptied.remove(page);
            }
        }
    }

    pub fn all_files_go(&mut self, files: &View, store: &View) {
        let [files, store] = [files, store].map(tokens);
        let taken_out = |name: &&String| {
            let token = self.tokens.get(*name);
            token.is_some_and(|t| t.at.is_empty() && t.gone_in_a_file())
        };
        let unread = files.keys().filter(|name| !store.contains_key(*name));
        let unread = unread.chain(store.keys().filter(taken_out));
        self.went_unread.extend(unread.cloned());
    }

    pub fn is_there_again(&mut self, text: &str) {
        self.went_unread
            .retain(|name| !text.contains(name.as_str()));
    }

    /// After a rest that the judge accepts: the next steps begin where the
    /// store has things now. While nobody can read a file, Holon does not know
    /// all of the old steps yet.
    pub fn accept(&mut self, store: &View) {
        if !self.unreadable.is_empty() {
            return;
        }
        self.stood_at_rest = (self.tokens.iter())
            .filter(|(_, token)| !token.at.is_empty())
            .map(|(name, _)| name.clone())
            .collect();
        self.copied_from.clear();
        self.older_by_switch.clear();
        self.lines_of_shown_pages.clear();
        self.moved_by_switch.clear();
        self.left_a_file.clear();
        self.files_since_rest = None;
        // While Holon asks about an emptied file, the two sides did not meet.
        let asks: BTreeSet<&String> = (self.emptied.iter())
            .filter(|page| store.get(*page).is_some_and(|lines| !lines.is_empty()))
            .collect();
        let ids = asks.iter().flat_map(|page| &store[*page]);
        let open: BTreeSet<&String> = (ids.filter_map(|l| l.id.as_ref()))
            .chain(asks.iter().copied())
            .collect();
        // Their words went with the empty line, which stands.
        self.went_empty = self.all_went_empty(store);
        self.landed_words.clear();
        self.late_write_back.clear();
        self.only_read.clear();
        self.read_in_a_branch.clear();
        let emptied: Vec<(String, String)> = (store.iter())
            .flat_map(|(page, lines)| lines.iter().map(move |line| (page, line)))
            .filter(|(_, line)| line.text.is_empty())
            .filter_map(|(page, line)| Some((page, self.emptied_as_synced(line.id.as_ref()?)?)))
            .flat_map(|(page, text)| word_list(text).into_iter().map(|w| (page.clone(), w)))
            .collect();
        self.touched.retain(|id, _| open.contains(id));
        self.texts.retain(|id, _| open.contains(id));
        for left in &mut self.left {
            left.retain(|page, _| asks.contains(page));
        }
        self.deleted_in_one_file.clear();
        self.stay_with_the_move.clear();
        self.moved_then_deleted.clear();
        self.typed_titles.clear();
        self.news.retain(|_, by| by.is_some());
        self.were_read_only.clear();
        self.were_bad.clear();
        self.answered.clear();
        self.landed.clear();
        self.taken_before.clear();
        self.emptied_lines.clear();
        // The notice of such a line stands longer than one rest.
        self.stopped_lines.retain(|id, [page, was]| {
            let mut others = store.iter().filter(|(on, _)| *on != page);
            planted_faults::fault!(
                "holon-file-sync::judge-a-stopped-take-in-is-forgotten-at-the-next-rest",
                others.any(|(_, lines)| {
                    (lines.iter()).any(|l| l.id.as_ref() == Some(id) && l.text == *was)
                }),
                false
            )
        });
        self.left_file.clear();
        self.changed_by_a_stop.clear();
        self.order_lost_by_a_stop.clear();
        self.was_in_an_old_file.clear();
        self.back_in_its_file.clear();
        self.file_came.clear();
        self.along_before.append(&mut self.taken_along);
        self.pasted_replaced.clear();
        self.older_pages.retain(|page| self.taken.contains(page));
        let told = &self.told_old_texts;
        self.old_texts.retain(|line| told.contains(line));
        self.newer_again
            .retain(|line| told.contains(line) || self.copy_is_told);
        let again = &self.newer_again;
        self.older_in_its_old_file
            .retain(|line, _| told.contains(line) || again.contains(line));
        self.cut_beside_copy.clear();
        self.stays_beside_its_paste.clear();
        self.cut_before_its_id.clear();
        self.show_an_old_text.clear();
        self.made_of_a_line.clear();
        self.seen_gone.clear();
        self.window_texts.clear();
        self.were_copies.clear();
        self.decided.clear();
        self.only_a_copy.clear();
        self.went_beside_copy.clear();
        self.replaced_by_copy.clear();
        self.shown_as_deleted.clear();
        self.read_and_deleted.clear();
        self.texts_beside.clear();
        self.undone_without_file.clear();
        self.twins.clear();
        self.were_unreadable.clear();
        self.were_damaged.clear();
        self.gone_paths.clear();
        self.named_folders.clear();
        self.into_own_folder.clear();
        self.moves_put_back.clear();
        self.moved_by_both.clear();
        self.older_places.clear();
        self.old_names_of_copies.clear();
        self.put_over_home.clear();
        self.renamed_without_id.clear();
        // The question about such a page stands longer than one rest.
        self.renamed_before_ids
            .retain(|page| self.taken.contains(page));
        self.read_before_gone.clear();
        self.read_before_other.clear();
        self.same_path.clear();
        // The others still wait for a call that hangs.
        let has = tokens(store);
        let (back, waiting) = std::mem::take(&mut self.came_back)
            .into_iter()
            .partition(|id| has.contains_key(id));
        let mut back: BTreeSet<String> = back;
        self.came_back_before.append(&mut back);
        self.came_back = planted_faults::fault!(
            "holon-file-sync::judge-a-line-that-waits-over-a-rest-did-not-come-back",
            waiting,
            BTreeSet::new()
        );
        self.again_on.clear();
        self.store_had_again.clear();
        self.older_records = false;
        self.started_since_rest = false;
        self.off_at_start.clear();
        self.back.clear();
        self.files_that_came.clear();
        self.came_off.clear();
        let left = &self.left;
        self.pasted_and_off
            .retain(|(_, page)| left.iter().any(|left| left.contains_key(page)));
        self.lost_moves.clear();
        self.went_back.clear();
        self.older_titles.clear();
        self.lost_new_moves.clear();
        self.stopped_in_doubt = false;
        self.back_in_open_call.clear();
        self.changed_without_an_answer.clear();
        planted_faults::fault!(
            "holon-file-sync::judge-a-stopped-deletion-is-forgotten-at-a-rest",
            self.taken_off_before_a_stop
                .retain(|line| self.told_lives.contains(line)),
            self.taken_off_before_a_stop.clear()
        );
        self.on_older_page.clear();
        self.moved_off_older_page.clear();
        self.written_over.clear();
        self.over_its_line.clear();
        self.cut_beside_old_file.clear();
        // The notice of such a page comes when its slot can be read.
        let unread = &self.unread_slots;
        (self.stands_again).retain(|page| unread.values().any(|of| of == page));
        let mut stands: BTreeMap<String, usize> = BTreeMap::new();
        for word in store.values().flatten().flat_map(|l| word_list(&l.text)) {
            *stands.entry(word).or_default() += 1;
        }
        let store = tokens(store);
        let beside_apply = std::mem::take(&mut self.went_beside_apply);
        for name in std::mem::take(&mut self.went_unread)
            .into_iter()
            .chain(beside_apply)
        {
            if !store.contains_key(&name) {
                self.tokens.get_mut(&name).unwrap().at.clear();
            }
        }
        for word in std::mem::take(&mut self.taken_in_then_older).into_keys() {
            if !store.contains_key(&word) {
                self.tokens.get_mut(&word).unwrap().at.clear();
            }
        }
        let went = std::mem::take(&mut self.deleted_in_copy);
        let went = went
            .into_iter()
            .flat_map(|(page, names)| names.into_iter().map(move |n| (page.clone(), n)));
        for (page, name) in went {
            if !store.contains_key(&name)
                && self.tokens[&name].at.iter().eq([&page])
                && planted_faults::fault!(
                    "holon-file-sync::judge-a-line-deleted-in-the-copy-is-wanted-after-the-rest",
                    true,
                    false
                )
            {
                self.tokens.get_mut(&name).unwrap().at.clear();
            }
        }
        for (page, word) in emptied {
            if !store.contains_key(&word)
                && planted_faults::fault!(
                    "holon-file-sync::judge-a-word-of-an-emptied-line-is-wanted-after-the-rest",
                    true,
                    false
                )
            {
                self.tokens.get_mut(&word).unwrap().at.remove(&page);
            }
        }
        for (name, keys) in &store {
            self.tokens
                .entry(name.clone())
                .or_default()
                .at
                .retain(|key| !is_page(key));
            self.tokens
                .get_mut(name)
                .unwrap()
                .at
                .extend(keys.iter().cloned());
        }
        for (name, token) in &mut self.tokens {
            // The judge excused a word that went after the question.
            if (!is_word(name) || token.may_go) && !store.contains_key(name) {
                token.at.retain(|key| !is_page(key));
            }
        }
        for (name, token) in &mut self.tokens {
            let stands = stands.get(name).copied().unwrap_or_default();
            token.more = stands.saturating_sub(token.pages().max(1));
            // A word that only told copies have stands on no page.
            token.copied = token.pages() > 1 && (!is_word(name) || store.contains_key(name));
            // The next text of an emptied file took it away.
            if token.may_go && !store.contains_key(name) {
                token.at.clear();
                token.gone_by = Some(Side::Outside);
            }
            token.asked = token.pages() == 1 && token.at.is_subset(&self.emptied);
            token.may_go = false;
            token.one_went = false;
        }
        self.taken.retain(|page| store.contains_key(page));
        self.changed_pastes.clear();
        self.pastes_out.clear();
        for word in std::mem::take(&mut self.in_place_of_its_paste).into_keys() {
            if !store.contains_key(&word) {
                self.tokens.get_mut(&word).unwrap().at.clear();
                self.went_with_a_paste.insert(word);
            }
        }
    }
}

fn parent_of(lines: &[Line], at: usize) -> Option<usize> {
    lines[..at].iter().rposition(|l| l.depth < lines[at].depth)
}

/// `text` has each word of `other`, as often.
fn has_words_of(text: &str, other: &str) -> bool {
    let words = word_list(text);
    let count = |words: &[String], word: &String| words.iter().filter(|w| *w == word).count();
    let others = word_list(other);
    others
        .iter()
        .all(|word| count(&words, word) >= count(&others, word))
}

/// `text` has each change of the words from `base` to `edit`.
fn has_edit(text: &str, base: &str, edit: &str) -> bool {
    let [text, base, edit] = [text, base, edit].map(word_list);
    let count = |words: &[String], word: &String| words.iter().filter(|w| *w == word).count();
    let mut changed = (base.iter().chain(&edit))
        .map(|word| [&text, &base, &edit].map(|words| count(words, word)))
        .filter(|[_, was, is]| was != is)
        .peekable();
    changed.peek().is_some()
        && changed.all(|[now, was, is]| if is > was { now >= is } else { now <= is })
}

/// A crash can take away what a person typed in Holon when neither the saved
/// store nor a file had it (the text on the screen is not on the disk yet).
pub fn crash_loses_unsaved(in_mem: bool, in_saved: bool, in_files: bool) -> bool {
    in_mem && !in_saved && !in_files
}

/// A deletion that only the lost store had comes back with the store that is
/// older than the deletion. The last sync cannot tell a line that the file
/// deleted from one that Holon made and no file has yet, so Holon keeps both.
pub fn crash_brings_back(gone_by: Option<Side>, in_mem: bool, in_saved: bool) -> bool {
    gone_by.is_some() && !in_mem && in_saved
}

/// The five facts are the whole input. An edit of the file before the stop
/// changes nothing: it can come after it as well.
#[test]
fn an_edit_of_holon_goes_with_the_store_only_when_no_disk_has_it() {
    for form in 0..32 {
        let [edited, by_file, saved, shown, had] = [1, 2, 4, 8, 16].map(|bit| form & bit != 0);
        let view = |text: &str| {
            let line = Line {
                id: Some("l1".into()),
                depth: 0,
                text: text.into(),
            };
            View::from([("p1".into(), vec![line])])
        };
        let holon = edited.then(|| "w1 w8".to_string());
        let texts = Texts {
            base: "w1".into(),
            sides: [by_file.then(|| "w1 w7".into()), holon.clone()],
        };
        let mut ledger = Ledger {
            texts: BTreeMap::from([("l1".into(), texts)]),
            ..Ledger::default()
        };
        let of = |has: bool| view(if has { "w1 w8" } else { "w1" });
        let gone = edited && had && !saved && !shown;
        assert_eq!(
            ledger.edits_lost([&of(had), &of(saved)], &of(shown)),
            u64::from(gone),
            "{form}"
        );
        let left = &ledger.texts["l1"].sides[Side::Holon as usize];
        assert_eq!(*left, holon.filter(|_| !gone), "{form}");
    }
}

/// Holon moved a word away, and then a person took it out of the old file. The
/// stop makes a deletion of that only when it took the move out of the store.
#[test]
fn a_deletion_in_the_old_file_holds_only_when_the_stop_took_the_move() {
    for form in 0..4 {
        let [moved, back] = [1, 2].map(|bit| form & bit != 0);
        let view = |page: &str| {
            let line = Line {
                id: Some("l1".into()),
                depth: 0,
                text: "w1".into(),
            };
            View::from([(page.into(), vec![line])])
        };
        let token = Token {
            at: BTreeSet::from(["p2".into()]),
            ..Token::default()
        };
        let mut ledger = Ledger {
            tokens: BTreeMap::from([("w1".into(), token)]),
            stay_with_the_move: BTreeMap::from([("w1".into(), "p1".into())]),
            ..Ledger::default()
        };
        let of = |on_new: bool| view(if on_new { "p2" } else { "p1" });
        ledger.crash(&of(moved), &of(!back), &View::new(), false);
        let deleted = ledger.tokens["w1"].at.is_empty();
        assert_eq!(deleted, moved && back, "{form}");
    }
}

/// The two functions have no other input than these.
#[test]
fn a_crash_excuses_only_what_the_lost_store_alone_had() {
    for form in 0..8 {
        let [mem, saved, files] = [1, 2, 4].map(|bit| form & bit != 0);
        assert_eq!(crash_loses_unsaved(mem, saved, files), form == 1);
        for by in [None, Some(Side::Outside), Some(Side::Holon)] {
            let back = by.is_some() && !mem && saved;
            assert_eq!(crash_brings_back(by, mem, saved), back);
        }
    }
}

/// The three lines are the whole input: each has its value in an older state or
/// not, and a file shows two of them.
#[test]
fn a_hidden_value_goes_with_the_lost_store_only_when_no_older_state_had_it() {
    let value = |id: &str| (id.to_string(), format!("secret of {id}"));
    let line = |id: &str| Line {
        id: Some(id.into()),
        depth: 0,
        text: String::new(),
    };
    let files = View::from([("p1".into(), vec![line("l1"), line("l2")])]);
    let all = ["l1", "l2", "l3"];
    for form in 0..8 {
        let had: BTreeMap<_, _> = (all.iter().enumerate())
            .filter(|(n, _)| form & (1 << n) != 0)
            .map(|(_, id)| value(id))
            .collect();
        let mut ledger = Ledger {
            hidden: all.map(value).into(),
            ..Ledger::default()
        };
        let shown = 2 - u64::from(form & 1 != 0) - u64::from(form & 2 != 0);
        assert_eq!(ledger.hidden_lost(&had, &files), shown);
        assert_eq!(ledger.hidden, had);
    }
}

fn shows_old(text: &str, (id, old): &(String, String)) -> bool {
    let words = words_in(text);
    text.contains(id.as_str()) && word_list(old).iter().all(|w| words.contains(w))
}
