//! What the persons did, over all page files. A token is a typed word or the
//! id of a line or a page; it tells where the persons want it.

use std::collections::BTreeMap;
use std::collections::BTreeSet;

use super::super::oracle::word_list;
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
}

#[derive(Debug, Clone, Default)]
pub struct Ledger {
    pub tokens: BTreeMap<String, Token>,
    /// The value that no file shows, of each line and page that has one.
    pub hidden: BTreeMap<String, String>,
    /// The vault files that a person made as a copy of a page file.
    pub copies: BTreeSet<String>,
    /// The copies that nobody can tell from the file of the page: both had one
    /// text and other names before Holon read them. Either may be the file.
    pub twins: BTreeSet<String>,
    /// The files that a person made and that have no page in Holon yet.
    pub new_files: BTreeSet<String>,
    /// The page of each file that Holon took in without an id of a page.
    pub adopted: BTreeMap<String, String>,
    /// The pages whose file a person deleted or wrote over.
    pub taken: BTreeSet<String>,
    /// The paths of the files that a person deleted or wrote over since the
    /// last rest.
    pub gone_paths: BTreeSet<String>,
    /// A person deleted a file, and a start came before the next rest.
    pub gone_at_start: bool,
    /// The files that nobody can read now.
    pub unreadable: BTreeSet<String>,
    /// The same sets with those that were in them since the last rest.
    pub were_copies: BTreeSet<String>,
    pub were_unreadable: BTreeSet<String>,
    /// The copies that decided about a deleted page since the last rest, each
    /// with the words that it gave the page.
    pub decided: BTreeMap<String, BTreeSet<String>>,
    /// The pages from whose file a person took all lines.
    pub emptied: BTreeSet<String>,
    /// Each word that a person took out of a file, with the key of the file.
    pub cut: BTreeSet<(String, String)>,
    /// The calls of this process that never end, with the file of those that
    /// have one.
    pub hung: Vec<Option<String>>,
    /// The files of which a read never ends: the job that waits for it holds
    /// the file, also when another job can read it.
    pub hung_reads: BTreeSet<String>,
    /// The pages whose file a person put back, with its path, until a take-in
    /// that began after that has ended.
    pub back: BTreeMap<String, String>,
    /// The words of the lines that can have one more copy in one of two orders
    /// (ORDERFREE1987): Holon changed the line or one beside it, or a person
    /// copied it.
    pub may_double: BTreeSet<String>,
    /// A page file went while another file could not be read.
    pub gone_beside_unreadable: BTreeSet<String>,
    touched: BTreeMap<String, [Touch; 2]>,
    /// The pages that each side changed since the last rest, as it left them.
    left: [View; 2],
    contested: BTreeSet<String>,
    /// One side moved it and the other one deleted it.
    pub moved_and_deleted: BTreeSet<String>,
    words: usize,
    /// The names that the persons gave to a page since the last rest. Empty: a
    /// crash can have lost one of them.
    pub names: BTreeMap<String, BTreeSet<String>>,
    /// The lines and pages that the user deleted in Holon, and that a person
    /// put back with a file that shows them, since the last rest.
    pub came_back: BTreeSet<String>,
    pub came_back_before: BTreeSet<String>,
    /// The pages with a file that Holon took off with a text that it had not
    /// read, since the last rest.
    pub came_off: BTreeSet<String>,
    /// The whole text of each file that a person put at the path of another
    /// page just before Holon changed that one. The slot does not say which
    /// words of it are new.
    pub off_with_another_page: BTreeSet<String>,
    /// Since the last rest: the page of each such path, and the text that came
    /// off.
    pub written_over: BTreeMap<String, String>,
}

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
                }
                self.remove(token, key, side);
            }
        }
        for (token, keys) in &new {
            let had = old.get(token).cloned().unwrap_or_default();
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

    /// The person pasted these lines and did not cut them.
    pub fn second_made(&mut self, lines: &[Line]) {
        let view = View::from([(String::new(), lines.to_vec())]);
        for name in tokens(&view).keys().filter(|name| !name.is_empty()) {
            self.tokens.entry(name.clone()).or_default().copied = true;
            self.may_double.insert(name.clone());
        }
    }

    /// Holon took the twin `copy` as the file of the page, and `home` is the
    /// copy now.
    pub fn twin_is_home(&mut self, page: &str, copy: [&str; 2], lines: [&[Line]; 2]) {
        let [new, old] = copy;
        assert!(self.copies.remove(new), "{new} is no copy");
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
        self.other_keys(|key| {
            let as_copy = key.strip_prefix(COPY).and_then(new);
            let as_new = key.strip_prefix(NEW).and_then(new);
            as_copy
                .map(|path| copy_key(path))
                .or(as_new.map(|path| new_key(path)))
        });
    }

    /// A person gave the page this name, in Holon or with the name of its file.
    pub fn named(&mut self, page: &str, name: &str) {
        self.names
            .entry(page.into())
            .or_default()
            .insert(name.into());
    }

    fn other_keys(&mut self, other: impl Fn(&str) -> Option<String>) {
        for token in self.tokens.values_mut() {
            token.at = std::mem::take(&mut token.at)
                .into_iter()
                .map(|key| other(&key).unwrap_or(key))
                .collect();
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
        let own_name = names[path].as_ref();
        if let Some(page) = own_name.filter(|page| named(page) == 1) {
            return (store.contains_key(page) && !self.tokens.contains_key(page))
                .then(|| page.clone());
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
            .find(|(page, lines)| !self.tokens.contains_key(*page) && of(lines))
            .map(|(page, _)| page.clone())
    }

    /// Holon made this page of the new file. The other new files that name the
    /// page are copies.
    pub fn has_a_page(&mut self, path: &str, page: &str, others: &[String]) {
        self.new_files.remove(path);
        self.adopted.insert(path.into(), page.into());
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
                None => (old == key).then(|| page.to_string()),
            }
        });
        let token = self.tokens.entry(page.into()).or_default();
        token.at.insert(page.into());
    }

    /// The person took the file of the page away, and only this copy is left:
    /// it gets the page, and no line goes because the copy lacks it
    /// (OLDCOPY1987, rule c).
    pub fn only_the_copy_is_left(&mut self, page: &str, copy: &str) {
        assert!(self.copies.remove(copy), "{copy} is no copy");
        self.contested.insert(page.into());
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
        let [mem, saved, files] = [mem, saved, files].map(tokens);
        let mut excused = [0; 3];
        for (name, token) in &mut self.tokens {
            let [in_mem, in_saved, in_files] = [&mem, &saved, &files].map(|t| t.contains_key(name));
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
        self.gone_at_start |= !self.taken.is_empty();
        self.names.values_mut().for_each(BTreeSet::clear);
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
    pub fn at_rest(&mut self) {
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
        self.contested.contains(id) || self.contested_now(id)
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

    /// For a notice that comes now: what it tells about can be over.
    pub fn since_the_last_rest(&self) -> Ledger {
        Ledger {
            copies: &self.copies | &self.were_copies,
            unreadable: &self.unreadable | &self.were_unreadable,
            ..self.clone()
        }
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
        self.were_copies.clear();
        self.decided.clear();
        self.twins.clear();
        self.were_unreadable.clear();
        self.gone_paths.clear();
        self.names.clear();
        self.came_back_before.append(&mut self.came_back);
        self.back.clear();
        self.came_off.clear();
        self.written_over.clear();
        self.left = Default::default();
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
        for token in self.tokens.values_mut() {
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
