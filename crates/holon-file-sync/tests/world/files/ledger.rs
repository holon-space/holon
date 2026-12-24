//! What the persons did, over all page files. A token is a typed word or the
//! id of a line or a page; it tells where the persons want it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use holon_file_sync::format::Merge;
use holon_file_sync::format::MergeEnd;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Notice;
use holon_file_sync::notice::What;

use super::super::format::NoMerge;
use super::super::format::WordMerge;
use super::super::format::is_block_text;
use super::super::format::is_org;
use super::super::oracle::word_list;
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

fn is_page(key: &str) -> bool {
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

/// The id of a line and the place where it stands.
type Places = BTreeMap<String, Place>;

struct Place {
    page: String,
    text: String,
    /// From the page down to the parent.
    above: Vec<String>,
    /// The lines before it with the same parent, the nearest first.
    before: Vec<String>,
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
                };
                out.insert(id.clone(), place);
            }
            siblings.push(name.clone());
            above.push(name);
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

/// The line is in each of the longest rows of lines of its parent that stand in
/// the same order in both.
fn did_not_move(id: &str, old: &Places, new: &Places) -> bool {
    let parent = |p: &Places, id: &str| p.get(id).map(|p| p.above.last().cloned());
    let row = |of: &Places, other: &Places| {
        let mut row = Vec::from_iter(of.keys().filter(|line| {
            parent(of, line) == parent(of, id) && parent(other, line) == parent(of, id)
        }));
        row.sort_by_key(|line| of[*line].before.len());
        Vec::from_iter(row.into_iter().cloned())
    };
    fn common(a: &[String], b: &[String]) -> usize {
        let mut best = vec![vec![0; b.len() + 1]; a.len() + 1];
        for (i, x) in a.iter().enumerate() {
            for (j, y) in b.iter().enumerate() {
                best[i + 1][j + 1] = match x == y {
                    true => best[i][j] + 1,
                    false => best[i][j + 1].max(best[i + 1][j]),
                };
            }
        }
        best[a.len()][b.len()]
    }
    let (a, b) = (row(old, new), row(new, old));
    let without = |row: &[String]| Vec::from_iter(row.iter().filter(|line| *line != id).cloned());
    common(&without(&a), &without(&b)) < common(&a, &b)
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
    gone_by: Option<Side>,
    /// Only a store that a crash lost had the deletion.
    pub may_return: bool,
    /// It stood in a file that a person emptied, and Holon asked at the last
    /// rest. The next text of this file can take it away.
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

#[derive(Debug, Clone, Default)]
pub struct Ledger {
    pub tokens: BTreeMap<String, Token>,
    /// The source blocks and the images that a person wants on each page. An
    /// edit of one block on both sides is not known here.
    pub blocks: BTreeMap<String, Vec<PlacedBlock>>,
    /// The value that no file shows, of each line and page that has one.
    pub hidden: BTreeMap<String, String>,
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
    /// The paths of the files that a person deleted or wrote over since the
    /// last rest.
    pub gone_paths: BTreeSet<String>,
    /// The process ended once and started again.
    pub started_again: bool,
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
    /// The same sets with those that were in them since the last rest.
    pub were_copies: BTreeSet<String>,
    pub were_unreadable: BTreeSet<String>,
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
    /// The words that a stop took out of the store, until the store has them
    /// again.
    lost_at_a_stop: BTreeSet<String>,
    /// Each word that a person typed in Holon.
    typed_in_holon: BTreeSet<String>,
    /// The calls of this process that never end, with the file of those that
    /// have one.
    pub hung: Vec<Option<String>>,
    /// The calls that ended with a failure since the last rest: the file of a
    /// save of records, and the reason that Holon got.
    pub failed: Vec<(Option<String>, String)>,
    /// The files of which a read never ends: the job that waits for it holds
    /// the file, also when another job can read it.
    pub hung_reads: BTreeSet<String>,
    /// The pages whose slot nobody can look at: that call hangs.
    pub hung_slots: BTreeSet<String>,
    pub hung_listing: bool,
    /// The pages whose file a person put back, with its path, until a take-in
    /// that began after that has ended.
    pub back: BTreeMap<String, String>,
    /// The words of the lines that can have one more copy in one of two orders
    /// (ORDERFREE1987): Holon changed the line or one beside it, or a person
    /// copied it.
    pub may_double: BTreeSet<String>,
    /// A page file went while another file could not be read, or the page file
    /// itself can not be read.
    pub gone_beside_unreadable: BTreeSet<String>,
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
    /// Each line that left the file of a page since the last rest, with this
    /// page and as it stood there.
    left_file: Vec<(String, Line)>,
    /// The lines that a person pasted with another text than the last one of
    /// their file. No rest ends this: the notice stands on.
    pub old_texts: BTreeSet<String>,
    /// The lines that stay beside a pasted one with an older text.
    pub stay_beside: BTreeSet<String>,
    touched: BTreeMap<String, [Touch; 2]>,
    /// The lines that went in Holon, by their words: a file can show such a
    /// line without its id.
    gone_in_holon: BTreeMap<String, String>,
    /// The kept copies that a notice named at a rest after lost records.
    pub copies_of_older_records: BTreeSet<String>,
    /// The files before the first change of a person since the last rest, and
    /// after the last one.
    files_since_rest: Option<[View; 2]>,
    /// The texts of the lines that a side changed since the last rest.
    pub texts: BTreeMap<String, Texts>,
    /// The pages that each side changed since the last rest, as it left them.
    left: [View; 2],
    contested: BTreeSet<String>,
    /// One side moved it and the other one deleted it.
    pub moved_and_deleted: BTreeSet<String>,
    words: usize,
    names: BTreeMap<String, Names>,
    /// The notices of titles that the judge accepted. They stay until the user
    /// read them.
    pub titles_gone: BTreeSet<(String, String)>,
    /// The name that a person gave the file of this page, at a path from which
    /// Holon took it off. `true`: when its next file has another name, one
    /// notice tells this one; `false`: the file changed its name since.
    pub put_at: BTreeMap<String, (String, bool)>,
    /// The lines and pages that the user deleted in Holon, and that a person
    /// put back with a file that shows them, since the last rest.
    pub came_back: BTreeSet<String>,
    pub came_back_before: BTreeSet<String>,
    /// The pages that Holon wrote over the file of another page, since the last
    /// rest.
    pub stands_again: BTreeSet<String>,
    /// The pages with a file that Holon took off with a text that it had not
    /// read, since the last rest.
    pub came_off: BTreeSet<String>,
    /// The lines that Holon moved in a change that only the lost store had,
    /// each with the page that has it again.
    pub lost_moves: BTreeMap<String, String>,
    /// The same for a line of a file that only the lost store had taken in: the
    /// file of this page still shows it.
    pub lost_new_moves: BTreeMap<String, BTreeSet<String>>,
    /// The whole text of each file that a person put at the path of another
    /// page just before Holon changed that one. The slot does not say which
    /// words of it are new. With the path and the page of the text.
    pub off_with_another_page: BTreeMap<String, (String, String)>,
    /// Since the last rest: the page of each such path, and the text that came
    /// off.
    pub written_over: BTreeMap<String, String>,
}

/// The names of a page and of its file.
#[derive(Debug, Clone, Default)]
struct Names {
    /// Those at the last rest: of the file, and the title.
    was: Option<[String; 2]>,
    /// The last one that each side gave since then.
    given: [Option<String>; 2],
    /// Those that a crash, or a file that a person took away, made possible.
    also: BTreeSet<String>,
    /// Holon ran after the first of them.
    heard: bool,
    /// Holon ran between two of them, so it can know one before the other.
    apart: bool,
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

fn tokens(view: &View) -> BTreeMap<String, BTreeSet<String>> {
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

impl Ledger {
    pub fn new_word(&mut self) -> String {
        self.words += 1;
        format!("w{}", self.words)
    }

    /// A person changed what one side shows from `old` to `new`.
    pub fn did(&mut self, side: Side, old: &View, new: &View) {
        self.touch(side, old, new);
        if side == Side::Outside {
            self.lines_left(old, new);
            let first = || [old.clone(), new.clone()];
            self.files_since_rest.get_or_insert_with(first)[1] = new.clone();
        }
        if side == Side::Holon {
            self.may_double.extend(words_near_a_change(old, new));
        }
        for page in old.keys().chain(new.keys()).filter(|key| is_page(key)) {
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
            for block in old {
                wanted.retain(|b| *b != block);
            }
            wanted.extend(
                new.into_iter()
                    .filter(|b| !wanted.contains(b))
                    .collect::<Vec<_>>(),
            );
            wanted.sort();
        }
        if side == Side::Outside {
            for (page, lines) in new
                .iter()
                .filter(|(page, lines)| old.get(*page) != Some(*lines))
            {
                match lines.is_empty() {
                    true => _ = self.emptied.insert(page.clone()),
                    false => _ = self.emptied.remove(page),
                }
            }
        }
        let (old, new) = (tokens(old), tokens(new));
        for (token, keys) in &old {
            let entry = || Token {
                at: keys.clone(),
                ..Token::default()
            };
            self.tokens.entry(token.clone()).or_insert_with(entry);
            let left = new.get(token).cloned().unwrap_or_default();
            for key in keys.difference(&left) {
                if side == Side::Outside {
                    self.cut.insert((token.clone(), key.clone()));
                    if !is_word(token) && token != key {
                        self.news.entry((token.clone(), key.clone())).or_default();
                    }
                }
                self.remove(token, key, side);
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
                        self.remove(word, &line.1, side);
                    }
                }
            }
        }
        for (token, keys) in &new {
            let had = old.get(token).cloned().unwrap_or_default();
            if side == Side::Holon && is_word(token) && !self.tokens.contains_key(token) {
                self.typed_in_holon.insert(token.clone());
            }
            let entry = self.tokens.entry(token.clone()).or_default();
            let gone = entry.at.is_empty() && entry.gone_by == Some(Side::Holon);
            if gone && side == Side::Outside && !is_word(token) {
                self.came_back.insert(token.clone());
            }
            entry.at.extend(keys.difference(&had).cloned());
        }
    }

    fn remove(&mut self, token: &str, key: &str, side: Side) {
        let token = self.tokens.get_mut(token).unwrap();
        let was_wanted = !token.at.is_empty();
        // The other side moved it, and this one did not see that yet.
        if !token.at.remove(key) && is_page(key) && !token.copied && token.pages() == 1 {
            token.at.retain(|key| !is_page(key));
        }
        token.one_went |= token.copied;
        if token.at.is_empty() && (was_wanted || side == Side::Holon) {
            token.gone_by = Some(side);
            token.may_return = false;
        }
    }

    fn touch(&mut self, side: Side, old: &View, new: &View) {
        let (was, is) = (places(old), places(new));
        for (id, place) in &was {
            let Some(now) = is.get(id).filter(|now| now.text != place.text) else {
                continue;
            };
            let texts = self.texts.entry(id.clone()).or_default();
            // This side has seen the text of the other one.
            let seen = texts.sides[1 - side as usize].take_if(|text| *text == place.text);
            if seen.is_some() || texts.sides == [None, None] {
                texts.base = place.text.clone();
            }
            texts.sides[side as usize] = Some(now.text.clone());
        }
        if side == Side::Holon {
            for (id, place) in was.iter().filter(|(id, _)| !is.contains_key(*id)) {
                let words = word_list(&place.text).into_iter();
                (self.gone_in_holon).extend(words.map(|word| (word, id.clone())));
            }
        }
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
                None => mark(id, &|t| t.gone = true),
                Some(now) if now.text != place.text => mark(id, &|t| t.text = true),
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
    /// that the store must keep, and those that the store lost at a stop.
    pub fn moved_with_old_texts(&mut self, cut: &[Line], now: &View) -> [u64; 2] {
        let mut lacks = [0; 2];
        for line in cut.iter().filter(|l| l.id.is_some()) {
            for (key, lines) in now.iter().filter(|(key, _)| is_page(key)) {
                let Some(pasted) = lines.iter().find(|l| l.id == line.id) else {
                    continue;
                };
                let mut words = BTreeSet::from_iter(word_list(&line.text));
                words.retain(|w| !word_list(&pasted.text).contains(w));
                lacks[1] += words.intersection(&self.lost_at_a_stop).count() as u64;
                words.retain(|w| !self.lost_at_a_stop.contains(w));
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

    /// The person pasted these lines and did not cut them.
    pub fn second_made(&mut self, lines: &[Line]) {
        let view = View::from([(String::new(), lines.to_vec())]);
        for name in tokens(&view).keys().filter(|name| !name.is_empty()) {
            self.tokens.entry(name.clone()).or_default().copied = true;
            self.may_double.insert(name.clone());
        }
    }

    /// Holon wrote the file of `page` from the text `expected`, and took `off`.
    pub fn cut_while_written(&mut self, page: &str, expected: &[Line], off: &[Line]) {
        let is_cut = |l: &&Line| l.id.is_some() && off.iter().all(|o| o.id != l.id);
        for line in expected.iter().filter(is_cut) {
            self.cut_in_a_slot.push((page.into(), line.clone()));
        }
    }

    /// CUTINSLOT1987: such a line stays in its page, and the one that the
    /// person pasted into another file is a line of its own. Returns how many.
    pub fn stays_double(&mut self, store: &View) -> u64 {
        let mut count = 0;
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
            if !(stays && pasted && other) {
                continue;
            }
            count += 1;
            for name in words.iter().chain([id]) {
                let token = self.tokens.get_mut(name).unwrap();
                token.at.insert(page.clone());
                token.copied = true;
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
        for files in [&mut self.were_copies, &mut self.were_unreadable] {
            let more: Vec<_> = files.iter().filter_map(|f| new(f).cloned()).collect();
            files.extend(more);
        }
        for files in [
            &mut self.copies,
            &mut self.twins,
            &mut self.unreadable,
            &mut self.new_files,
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
        let names = self.names.entry(page.into()).or_default();
        names.given[side as usize] = Some(name.into());
        names.apart |= names.heard;
        if side == Side::Holon || is_org() {
            self.touched.entry(page.into()).or_default()[side as usize].text = true;
        }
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
        } else if is_org() && of_holon == file_name(base) {
            end(outside, outside, false)
        } else if is_org() {
            match merged() {
                Some(title) => end(&title, file_name(&title), false),
                None => end(holon, of_holon, true),
            }
        } else if of_holon == file_name(base) {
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
            && file_name(last) == file
            && last != file
            && last != now;
        lost.then(|| (last.clone(), holon.is_some()))
    }

    /// Whether a new name of its file can have taken this title from the page.
    pub fn title_can_go(&self, page: &str, title: &String) -> bool {
        let now = self.names.get(page).is_some_and(|names| {
            let [outside, holon] = &names.given;
            let was = names.was.as_ref().map(|[_, title]| title);
            let had = [holon.as_ref(), was].contains(&Some(title));
            let of_file = (names.was.as_ref()).is_some_and(|[file, _]| file_name(title) == file);
            is_org()
                && file_name(title) != title
                && (had && of_file && outside.is_some()
                    || !names.also.is_empty() && (had || names.also.contains(title)))
        });
        let put_at = self.put_at.get(page).is_some_and(|(name, _)| name == title);
        now || put_at
            || self.title_of_older_records(page, title)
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
            of(titles, was.map(|[_, title]| title), title),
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

    /// Both sides gave the page a name since the last rest.
    pub fn both_named(&self) -> BTreeSet<String> {
        let both = self
            .names
            .iter()
            .filter(|(_, n)| n.given.iter().all(Option::is_some));
        both.map(|(page, _)| page.clone()).collect()
    }

    /// After [`Self::accept`]. A file that still waits for the title of its
    /// page can get it at each later time.
    pub fn names_now(&mut self, seen: &Seen) {
        if !self.unreadable.is_empty() {
            return;
        }
        self.titles_gone = old_titles(seen).collect();
        self.put_at
            .retain(|page, _| seen.store.contains_key(page) && judge::home(page, seen).is_none());
        self.names.retain(|page, _| seen.store.contains_key(page));
        for (page, [title, _]) in &seen.titles {
            let names = self.names.entry(page.clone()).or_default();
            let Some(home) = judge::home(page, seen) else {
                names.also.extend(names.was.take().into_iter().flatten());
                names.also.insert(title.clone());
                continue;
            };
            *names = Names {
                was: Some([judge::stem(&home).into(), title.clone()]),
                ..Names::default()
            };
            if judge::waits_for_its_name(&home, seen) {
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

    /// The person took the file of the page away, and only this copy is left:
    /// it gets the page, and no line goes because the copy lacks it
    /// (OLDCOPY1987, rule c).
    pub fn only_the_copy_is_left(&mut self, page: &str, copy: &str) {
        assert!(self.copies.remove(copy), "{copy} is no copy");
        self.can_be_called(page, [judge::stem(copy).to_string()]);
        self.contested.insert(page.into());
        self.only_a_copy.insert(page.into());
        for left in &mut self.left {
            left.insert(page.into(), Vec::new());
        }
        for (name, token) in &mut self.tokens {
            if token.at.remove(&copy_key(copy)) {
                token.at.insert(page.into());
                self.contested.insert(name.clone());
            }
        }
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

    /// The process ends. `mem` is what the store had, `saved` what the next
    /// start finds, and `files` what the vault has. Returns how many tokens
    /// each excuse takes: words that only the lost store had, and deletions of
    /// Holon and of a file that only the lost store had.
    pub fn crash(&mut self, mem: &View, saved: &View, files: &View) -> [u64; 3] {
        for page in mem.keys().filter(|page| mem.get(*page) != saved.get(*page)) {
            if self.left[Side::Holon as usize].contains_key(page) {
                let lines = mem[page].clone();
                self.left[Side::Outside as usize]
                    .entry(page.clone())
                    .or_insert(lines);
            }
        }
        let pages = saved;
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
        let mut excused = [0; 3];
        for (name, token) in &mut self.tokens {
            let [in_mem, in_saved, in_files] = [&mem, &saved, &files].map(|t| t.contains_key(name));
            if in_mem && !in_saved {
                self.lost_at_a_stop.insert(name.clone());
            }
            if crash_loses_unsaved(in_mem, in_saved, in_files) && token.pages() > 0 {
                token.at.retain(|key| !is_page(key));
                excused[0] += 1;
            }
            if token.at.is_empty()
                && crash_brings_back(token.gone_by, in_mem, in_saved)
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
        self.off_at_start = (pages.iter())
            .filter(|(page, _)| self.taken.contains(*page) && !files_have.contains(*page))
            .map(|(page, lines)| (page.clone(), lines.clone()))
            .collect();
        excused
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
        let (old, new) = (all(old), all(new));
        let is_in = |all: &[(String, Line)], (page, line): &(String, Line)| {
            all.iter().any(|(p, l)| p == page && l.id == line.id)
        };
        let left = old.iter().filter(|l| l.1.id.is_some() && !is_in(&new, l));
        self.left_file.extend(left.cloned());
        for (_, line) in new.iter().filter(|l| l.1.id.is_some() && !is_in(&old, l)) {
            let mut before = old.iter().chain(&self.left_file);
            if before.any(|(_, was)| was.id == line.id && was.text != line.text) {
                self.old_texts.insert(line.id.clone().unwrap());
            }
        }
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

    /// Holon deleted the line, and the files before and after the changes of the
    /// person say that only its neighbours moved. One that went along
    /// with a line above it counts only when Holon deleted that one too.
    pub fn only_neighbours_moved(&self, id: &str) -> bool {
        let Some([was, is]) = self.files_since_rest.as_ref() else {
            return false;
        };
        let (was, is) = (places(was), places(is));
        let by_holon =
            |id: &str| (self.touched.get(id)).is_some_and(|sides| sides[Side::Holon as usize].gone);
        let mut line = id;
        loop {
            let (Some(a), Some(b)) = (was.get(line), is.get(line)) else {
                return false;
            };
            if !by_holon(line)
                || a.text != b.text
                || a.page != b.page
                || a.above.last() != b.above.last()
                || !did_not_move(line, &was, &is)
            {
                return false;
            }
            line = b.above.last().expect("the page is above each line");
            if *line == b.page || !by_holon(line) {
                return true;
            }
        }
    }

    /// A line with this word that [`Ledger::only_neighbours_moved`] names.
    pub fn word_beside_a_move(&self, word: &str) -> bool {
        let before = self
            .files_since_rest
            .iter()
            .flat_map(|[was, _]| was.values());
        before.flatten().any(|l| {
            word_list(&l.text).iter().any(|w| w == word)
                && l.id
                    .as_ref()
                    .is_some_and(|id| self.only_neighbours_moved(id))
        })
    }

    /// EARLYTEXTMOVE1987: a line that a person cut and Holon typed into stays
    /// on its page with the text of Holon, and the pasted one with the text of
    /// the person is a line of its own. Returns the pages and ids of those that
    /// stay.
    pub fn two_texts_stay(&mut self, store: &View) -> Vec<(String, String)> {
        let mut stay = Vec::new();
        for (page, cut) in self.left_file.clone() {
            let id = cut.id.expect("only lines with an id are in this list");
            let at_home =
                (store.get(&page).into_iter().flatten()).find(|l| l.id.as_ref() == Some(&id));
            let Some(line) = at_home.filter(|_| self.cut_and_typed(&id)) else {
                continue;
            };
            let words = word_list(&line.text);
            let is_pasted = |key: &String, l: &Line| {
                let pasted = word_list(&l.text);
                let of_the_person =
                    |w: &String| (self.tokens.get(w)).is_some_and(|t| t.at.contains(key));
                l.text != line.text
                    && pasted.iter().any(|w| words.contains(w))
                    && pasted.iter().all(of_the_person)
            };
            let mut others = store.iter().filter(|(key, _)| **key != page);
            if !others.any(|(key, lines)| lines.iter().any(|l| is_pasted(key, l))) {
                continue;
            }
            self.both_stand(&page, &id, words);
            self.stay_beside.insert(id.clone());
            stay.push((page, id));
        }
        stay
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

    /// TYPEDMOVE1987 for the line above the typed one: it stands in its page and
    /// one more time, with the same text, where the person pasted it. `told`:
    /// its one notice is there. Returns how many.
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

    pub fn at_rest(&mut self) {
        self.unreadable_at_rest.clone_from(&self.unreadable);
        let gave_way = Vec::from_iter(self.names.keys().filter(|p| self.name_gave_way(p)).cloned());
        self.contested.extend(gave_way);
        for (id, [a, b]) in self.touched.clone() {
            if a.meets(b) {
                if (a.gone && b.place) || (a.place && b.gone) {
                    self.moved_and_deleted.insert(id.clone());
                }
                self.contested.insert(id);
            }
        }
    }

    /// The lines of a page that only one side changed since the last rest, when
    /// the other side did nothing to one of them.
    pub fn left_by_one_side(&self, page: &str) -> Option<&Vec<Line>> {
        let [outside, holon] = self.left.each_ref().map(|left| left.get(page));
        let (lines, other) = match (outside, holon) {
            (Some(lines), None) => (lines, Side::Holon),
            (None, Some(lines)) => (lines, Side::Outside),
            _ => return None,
        };
        let still = |id: &str| match self.touched.get(id) {
            Some(sides) => sides[other as usize] == Touch::default(),
            None => true,
        };
        let ids = lines.iter().filter_map(|l| l.id.as_deref());
        ids.chain([page]).all(still).then_some(lines)
    }

    /// The text that came back lacks what Holon changed since: the page is not
    /// as this text shows it, though only a person did something.
    pub fn shows_an_old_text(&mut self, page: &str) {
        self.left[Side::Outside as usize].remove(page);
    }

    /// The line as a person left it in the file of this page since the last rest.
    pub fn left_in_file(&self, page: &str, id: &str) -> Option<&Line> {
        let lines = self.left[Side::Outside as usize].get(page)?;
        lines.iter().find(|line| line.id.as_deref() == Some(id))
    }

    /// A person deleted the line or the page in Holon.
    pub fn holon_deleted(&self, name: &str) -> bool {
        (self.tokens.get(name)).is_some_and(|t| t.at.is_empty() && t.gone_by == Some(Side::Holon))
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
        self.did(Side::Outside, before, after);
        let mut stay_away = 0;
        for name in gone {
            let at = &mut self.tokens.get_mut(&name).unwrap().at;
            stay_away += u64::from(!at.is_empty());
            at.clear();
        }
        stay_away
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
                (name, if stays_away { BTreeSet::new() } else { at.clone() })
            }));
        }
        out
    }

    /// BACKBESIDEMOVED1987: each of these lives once, where Holon put it. A word
    /// that Holon took away in the meantime stays away.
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
        self.contested.contains(id) || self.contested_now(id) || self.name_gave_way(id)
    }

    fn name_gave_way(&self, page: &str) -> bool {
        self.two_names(page)
            .is_some_and(|names| names.given_way.is_some())
    }

    pub fn line_was_cut(&mut self, id: String, page: &str) {
        self.cut.insert((id.clone(), page.into()));
        self.news.entry((id, page.into())).or_default();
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
            && (replaced || self.cut_beside_typed_words(text, page.id()))
    }

    /// Some words of the line went from the file, and the others were typed in
    /// Holon.
    pub fn cut_beside_typed_words(&self, text: &str, page: &str) -> bool {
        let cut = |word: &String| self.cut.contains(&(word.clone(), page.to_string()));
        let (gone, stay): (Vec<_>, Vec<_>) = word_list(text).into_iter().partition(cut);
        !gone.is_empty() && !stay.is_empty() && stay.iter().all(|w| self.typed_in_holon.contains(w))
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
        let meets = |[a, b]: &[Touch; 2]| a.meets(*b);
        self.touched.get(id).is_some_and(meets)
    }

    /// The user deleted a line in Holon that a person had copied.
    pub fn original_went_in_holon(&self, id: &str) -> bool {
        let token = self.tokens.get(id);
        let touched = self.touched.get(id);
        token.is_some_and(|t| t.copied && t.one_went)
            && touched.is_some_and(|by| by[Side::Holon as usize].gone)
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

    /// After a rest that the judge accepts: the next steps begin where the
    /// store has things now. While nobody can read a file, Holon does not know
    /// all of the old steps yet.
    pub fn accept(&mut self, store: &View) {
        if !self.unreadable.is_empty() {
            return;
        }
        self.touched.clear();
        self.files_since_rest = None;
        self.news.retain(|_, by| by.is_some());
        self.texts.clear();
        self.left_file.clear();
        self.were_copies.clear();
        self.decided.clear();
        self.only_a_copy.clear();
        self.twins.clear();
        self.were_unreadable.clear();
        self.gone_paths.clear();
        self.same_path.clear();
        self.came_back_before.append(&mut self.came_back);
        self.older_records = false;
        self.off_at_start.clear();
        self.back.clear();
        self.came_off.clear();
        self.lost_moves.clear();
        self.lost_new_moves.clear();
        self.written_over.clear();
        // The notice of such a page comes when its slot can be read.
        let unread = &self.unread_slots;
        (self.stands_again).retain(|page| unread.values().any(|of| of == page));
        self.left = Default::default();
        let mut stands: BTreeMap<String, usize> = BTreeMap::new();
        for word in store.values().flatten().flat_map(|l| word_list(&l.text)) {
            *stands.entry(word).or_default() += 1;
        }
        let store = tokens(store);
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
            if !is_word(name) && !store.contains_key(name) {
                token.at.retain(|key| !is_page(key));
            }
        }
        for (name, token) in &mut self.tokens {
            let stands = stands.get(name).copied().unwrap_or_default();
            token.more = stands.saturating_sub(token.pages().max(1));
            token.copied = token.pages() > 1;
            token.may_go = token.pages() == 1 && token.at.is_subset(&self.emptied);
            token.one_went = false;
        }
        self.taken.retain(|page| store.contains_key(page));
    }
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
