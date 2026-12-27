//! A path is a chain of titles: `f/n.outline` is the page n below the page f.

use std::sync::Mutex;

use holon_file_sync::record::FileRecord;

use super::super::store::read_field;
use super::Step::*;
use super::cases::ORDERS;
use super::*;

mod page_ids;

/// A person gave a file another folder: a place that Holon gave its page before
/// counts no more.
pub(super) const OTHER_FOLDER: &str = "a file that went to another folder takes its page along";

pub(super) const INTO_A_FOLDER: &str = "the file of a page went into another folder";
pub(super) const NEW_IN_A_FOLDER: &str = "a new file came in a folder";

/// Rare, no text is lost, and nobody is told: the file stays in its old folder.
pub(super) const OLD_FILE_BACK: &str =
    "git brought the old file of a line back, and the line is a page there";

const NOT_ITS_FOLDER: &str = "a file is not in the folder of the page above: ";

pub(super) fn folder(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(folder, _)| folder)
}

pub(super) fn path_of(title: &str) -> String {
    let file = format().page_file(&[title]);
    file.map_or(String::new(), |file| {
        judge::folder_of_pages_below(file.as_str())
    })
}

/// The id that each device gives the page of this folder.
pub(super) fn page_of_folder(path: &str) -> EntityUri {
    let id = holon_api::link_parser::PageId::for_path(path);
    id.expect("a path of titles").as_entity_uri().clone()
}

pub(super) fn joined(folder: &str, name: &str) -> String {
    match folder {
        "" => name.into(),
        folder => format!("{folder}/{name}"),
    }
}

fn is_bare(page: &Block, with_hidden: bool) -> bool {
    page.properties
        .keys()
        .all(|key| key == "title" || with_hidden && key == hidden())
        && read_field(page, &BlockWriteField::Tags) == Some(page_tag())
}

/// The folder that the titles give for the pages below this one.
fn folder_by_titles(store: &StoreState, page: &EntityUri) -> String {
    let block = &store.blocks[page];
    let above = store.page_of(&block.parent_id);
    let folder = above.map_or(String::new(), |above| folder_by_titles(store, &above));
    joined(&folder, &path_of(&block.title()))
}

impl Files {
    pub(super) fn pages_go_along(&mut self, paths: &[(String, String)]) {
        for (old, new) in paths.iter().filter(|(old, new)| folder(old) != folder(new)) {
            if let Some(page) = self.page_at(new) {
                *self.done.entry(INTO_A_FOLDER.into()).or_default() += 1;
                let page = EntityUri::block(&page);
                let own = judge::folder_of_pages_below(old);
                let below_own = (folder(new).strip_prefix(own.as_str()))
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'));
                if below_own && self.store.mem.is_live(&page) {
                    self.ledger.into_own_folder.insert(new.clone());
                    self.told_place(&page);
                }
                let first = self.taken_along.insert(page.clone());
                if first && self.under.contains_key(&page) && self.store.mem.is_live(&page) {
                    self.both_move(&page, folder(old), &self.folder_of_page(&page));
                }
            }
        }
    }

    /// One side moves the page while its file is in `outside` and its page in
    /// `holon`. When they differ, the other side moved it too.
    pub(super) fn both_move(&mut self, page: &EntityUri, outside: &str, holon: &str) {
        if outside != holon {
            self.told_place(page);
        }
    }

    fn told_place(&mut self, page: &EntityUri) {
        let title = self.store.mem.blocks[page].title();
        let place = joined(&self.folder_of_page(page), &title);
        (self.ledger.moved_by_both).insert((page.id().to_string(), place));
    }

    /// The older store that a stop took back has these pages below other ones.
    pub(super) fn an_older_store_places(&mut self) {
        let store = &self.store.saved;
        let pages = store.blocks.values().filter(|block| block.is_page());
        let places = pages.filter_map(|page| {
            let above = store.page_of(&page.parent_id)?;
            let title = page.title();
            let by_titles = joined(&folder_by_titles(store, &above), &title);
            let place = judge::OlderPlace {
                above: above.id().into(),
                title,
                by_titles,
            };
            Some((page.id.id().to_string(), place))
        });
        self.ledger.older_places = places.collect();
    }

    fn above_of(&self, page: &EntityUri) -> Option<EntityUri> {
        let mem = &self.store.mem;
        mem.page_of(&mem.blocks[page].parent_id)
    }

    /// The path of the page without its ending: the one of its file, also when
    /// its new name is refused or a notice asks about the missing file, else
    /// the one that the titles give.
    fn path_of_page(&self, page: &EntityUri) -> String {
        let synced = |row: &&FileRecord| row.page == *page && !matches!(row.base, Base::None);
        let gone = |row: &FileRecord| self.disk.text(row.file.as_str()).is_none();
        let rows = self.records.disk.files.iter().filter(synced);
        match rows.min_by_key(|row| (row.refusal.is_some(), gone(row))) {
            Some(row) => judge::folder_of_pages_below(row.file.as_str()),
            None => joined(
                &self.folder_of_page(page),
                &path_of(&self.store.mem.blocks[page].title()),
            ),
        }
    }

    pub(super) fn folder_of_page(&self, page: &EntityUri) -> String {
        self.above_of(page)
            .map_or(String::new(), |above| self.path_of_page(&above))
    }

    /// At rest the pages above a page are the folder of its file.
    pub(super) fn folders_rest(&mut self, seen: &Seen) -> Broken {
        let mem = &self.store.mem;
        let (mut broken, mut excused) = (Vec::new(), 0);
        for row in &self.records.disk.files {
            let path = row.file.as_str();
            let judged = row.refusal.is_none()
                && self.disk.text(path).is_some()
                && !self.ledger.unreadable.contains(path)
                && !judge::told_that_a_call_hangs(path, seen, &self.ledger)
                && mem.blocks.get(&row.page).is_some_and(Block::is_page)
                && mem.share.as_ref() != Some(&row.page)
                && !self.old_places.contains(&row.page);
            if !judged {
                continue;
            }
            let want = self.folder_of_page(&row.page);
            // The first file of the title x/n is x/n.outline.
            let with_title = joined(&want, &path_of(&mem.blocks[&row.page].title()));
            if ![want.as_str(), folder(&with_title)].contains(&folder(path)) {
                if self.is_old_file_back(&row.page, path) {
                    excused += 1;
                    continue;
                }
                let why = format!(
                    "{}{path} of {:?} belongs in {want:?}",
                    NOT_ITS_FOLDER, row.page
                );
                broken.push((3, why));
            }
        }
        if excused > 0 {
            *self.excused.entry(OLD_FILE_BACK).or_default() += excused;
        }
        broken
    }

    /// The page stands where it was a line, and its file where it was before.
    fn is_old_file_back(&self, page: &EntityUri, path: &str) -> bool {
        self.old_files_back.contains(page)
            && self
                .files_of_lines
                .get(page)
                .is_some_and(|(file, on)| file == path && self.above_of(page).as_ref() == Some(on))
    }

    /// A page that stands only for its folder needs no file: the files below
    /// it give it again, with the same id.
    fn is_only_a_folder(&self, page: &str) -> bool {
        let mem = &self.store.mem;
        let page = EntityUri::block(page);
        let block = &mem.blocks[&page];
        let old = self.old_places.contains(&page);
        let has_page = mem
            .pages()
            .iter()
            .any(|below| self.above_of(below).as_ref() == Some(&page));
        let bare = is_bare(block, old) && mem.subtree(&page).len() == 1;
        has_page && bare && (page_of_folder(&self.path_of_page(&page)) == page || old)
    }

    pub(super) fn only_folders(&self) -> BTreeSet<String> {
        let pages = self.store_view().into_keys();
        pages.filter(|page| self.is_only_a_folder(page)).collect()
    }

    /// See [`Seen::below_itself`].
    pub(super) fn files_below_themselves(&self) -> BTreeSet<String> {
        let pages = self.store.mem.pages();
        let folders_below = |page: &EntityUri| {
            let below = |other: &&EntityUri| {
                self.store
                    .mem
                    .above(other)
                    .iter()
                    .any(|above| above.id == *page)
            };
            let paths = pages
                .iter()
                .filter(below)
                .map(|other| self.path_of_page(other));
            paths.collect::<Vec<_>>()
        };
        let lies_below = |file: &String| {
            let Some(page) = self.page_at(file) else {
                return false;
            };
            let inside = |path: &String| {
                (folder(file).strip_prefix(path.as_str()))
                    .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
            };
            !folder(file).is_empty() && folders_below(&EntityUri::block(&page)).iter().any(inside)
        };
        self.page_files().into_iter().filter(lies_below).collect()
    }

    pub(super) fn only_file_of(&self, page: &str) -> Option<String> {
        let mut files = self.page_files();
        files.retain(|file| self.page_at(file).as_deref() == Some(page));
        <[String; 1]>::try_from(files).ok().map(|[file]| file)
    }

    /// The pages that stood only for their folder when they went: nothing of a
    /// person went with them.
    pub(super) fn gone_folders(&self) -> BTreeSet<String> {
        let mem = &self.store.mem;
        let path = |page: &Block| {
            let mut titles = vec![page.title()];
            let mut at = &page.parent_id;
            let gone = |id| mem.deleted.get(id).map(|gone| &gone.block);
            while let Some(above) = mem.blocks.get(at).or_else(|| gone(at)) {
                titles.insert(0, above.title());
                at = &above.parent_id;
            }
            titles.join("/")
        };
        let stood = |(page, gone): &(&EntityUri, &Vec<StoredBlock>)| {
            let [only] = &gone[..] else { return false };
            is_bare(&only.block, false) && page_of_folder(&path(&only.block)) == **page
        };
        let gone = mem.deletions.iter().filter(|(page, _)| !mem.is_live(page));
        gone.filter(stood)
            .map(|(page, _)| page.id().to_string())
            .collect()
    }

    pub(super) fn gives_hidden(&mut self, page: &str) -> Option<()> {
        if !self.store.mem.is_live(&EntityUri::block(page)) {
            return None;
        }
        let value = format!("secret of {page}");
        self.ledger.hidden.insert(page.into(), value.clone());
        self.sets(page, hidden(), Some(&value))
    }

    /// A second device took `folder/title` in before this one: its page and the
    /// page of the folder come in one change.
    pub(super) fn device_folder(&mut self, folder: &str, title: &str) -> Option<()> {
        let above = page_of_folder(folder);
        let mut writes = Vec::new();
        if !self.store.mem.is_live(&above) {
            let mut block = Block::new_text(above.clone(), root(), folder);
            block.set_page(true);
            let place = self.store.mem.last_place();
            let block = Box::new(StoredBlock { block, place });
            writes.push(BlockWrite::Create {
                block,
                moved_from: None,
            });
        }
        let below = self.store.mem.children.get(&above);
        let after = below.and_then(|pages| pages.last().cloned());
        let (page, _) = self.page_with(
            title,
            &[0],
            Place {
                parent: above,
                after,
            },
        );
        writes.extend(page);
        self.store.device = true;
        self.holon(&writes)
    }

    /// The path that the titles give each page.
    fn tree(&self) -> Vec<String> {
        let mem = &self.store.mem;
        let mut all: Vec<_> = (mem.pages().iter())
            .map(|page| {
                let pages = mem.above(page).into_iter().filter(|b| b.is_page());
                let titles = pages.map(|b| b.title()).chain([mem.blocks[page].title()]);
                titles.collect::<Vec<_>>().join("/")
            })
            .collect();
        all.sort();
        all
    }
}

const A: &str = "a.outline";
const B: &str = "b.outline";
const N: &str = "f/n.outline";

/// See [`end_from`].
#[track_caller]
fn end_with(cases: impl IntoIterator<Item = Vec<Step>>, pages: &[&str], files: &[&str]) {
    end_from(|_| {}, cases, pages, files);
}

/// Each case in both formats and all orders, from this start, ends with these
/// pages, by their titles, and these files.
#[track_caller]
fn end_from(
    start: fn(&mut Files),
    cases: impl IntoIterator<Item = Vec<Step>>,
    pages: &[&str],
    files: &[&str],
) {
    let runs = cases.into_iter().flat_map(|steps| {
        let run = move |(org, order)| (org, order, steps.clone());
        formats_and_orders().map(run)
    });
    runs_end(start, runs.collect(), pages, files);
}

type Run = (bool, &'static [usize], Vec<Step>);

fn formats_and_orders() -> impl Iterator<Item = (bool, &'static [usize])> {
    [false, true]
        .into_iter()
        .flat_map(|org| ORDERS.map(|order| (org, order)))
}

#[track_caller]
fn runs_end(start: fn(&mut Files), runs: Vec<Run>, pages: &[&str], files: &[&str]) {
    let runs = Mutex::new(runs.into_iter());
    // By their end: how many runs, and one of them.
    let red = Mutex::new(BTreeMap::<String, (usize, String)>::new());
    let work = || {
        while let Some((org, order, steps)) = { runs.lock().unwrap().next() } {
            let end = check::silent(|| {
                let mut world = Files::new(org, order);
                start(&mut world);
                world
                    .run(&steps)
                    .map(|_| [world.tree(), world.page_files()])
            });
            match end {
                Ok(Ok([is, on_disk])) if is == pages && on_disk == files => {}
                end => {
                    let end = end.map_err(|panic| {
                        let text = panic.downcast::<String>().map(|text| *text);
                        text.or_else(|panic| panic.downcast::<&str>().map(|text| text.to_string()))
                    });
                    let one = || (0, format!("org {org} {order:?} {steps:?}"));
                    let mut red = red.lock().unwrap();
                    red.entry(format!("{end:?}")).or_insert_with(one).0 += 1;
                }
            }
        }
    };
    std::thread::scope(|scope| {
        for _ in 0..draw::THREADS {
            scope.spawn(work);
        }
    });
    let red = red.into_inner().unwrap();
    println!("wanted {pages:?} in {files:?}");
    red.iter()
        .for_each(|(end, (runs, one))| println!("{runs} red, one is {one}\n  {end}"));
    assert!(red.is_empty(), "{} other ends", red.len());
}

/// Assures that a new file in a folder stands below the page of the folder, and
/// that this page is the one of f.outline when that file is there.
#[test]
fn files_a_new_file_in_a_folder_is_below_the_page_of_the_folder() {
    let new = |id| NewFile(N, id);
    let ids = [None, Some("n1")];
    end_with(
        ids.map(|id| vec![new(id)]),
        &["a", "b", "f", "f/n"],
        &[A, B, N],
    );
    end_with(
        [vec![NewFile("f/g/n.outline", None)]],
        &["a", "b", "f", "f/g", "f/g/n"],
        &[A, B, "f/g/n.outline"],
    );
    end_with(
        [
            vec![new(None), NewFile("f/m.outline", None)],
            vec![new(None), Rest, NewFile("f/m.outline", None)],
        ],
        &["a", "b", "f", "f/m", "f/n"],
        &[A, B, "f/m.outline", N],
    );
    end_with(
        [vec![NewFile("a/n.outline", None)]],
        &["a", "a/n", "b"],
        &[A, "a/n.outline", B],
    );
}

fn gaps() -> impl Iterator<Item = Step> + Clone {
    (0..14).map(Go).chain([Rest])
}

/// Assures that f.outline and the folder f are one page when f.outline comes
/// first.
#[test]
fn files_the_file_of_a_folder_comes_before_a_file_in_it() {
    let new = NewFile(N, None);
    let first = [None, Some("n1")].map(|id| NewFile("f.outline", id));
    let cases = gaps().flat_map(|gap| first.map(|of_folder| vec![of_folder, gap, new]));
    end_with(cases, &["a", "b", "f", "f/n"], &[A, B, "f.outline", N]);
}

/// Assures the same when f.outline comes later. One with an id of its own is a
/// second page.
#[test]
fn files_the_file_of_a_folder_comes_after_a_file_in_it() {
    let cases = gaps().map(|gap| vec![NewFile(N, None), gap, NewFile("f.outline", None)]);
    end_with(cases, &["a", "b", "f", "f/n"], &[A, B, "f.outline", N]);
}

/// Assures that f.outline and the folder f are one page also when a start finds
/// a store that has neither of the two.
#[test]
fn files_the_file_of_a_folder_is_its_page_after_the_store_lost_both() {
    let first = [None, Some("n1")].map(|id| NewFile("f.outline", id));
    let new = NewFile(N, None);
    let cases = first.into_iter().flat_map(|of_folder| {
        let lost = vec![of_folder, Rest, new, Rest, Crash(99)];
        let changed = [lost.clone(), vec![Edit(N, Op::Append, 0)]].concat();
        [lost, changed]
    });
    end_with(cases, &["a", "b", "f", "f/n"], &[A, B, "f.outline", N]);
}

/// Assures that a new file in the folder does not bring back the page of
/// f.outline that Holon deleted.
#[test]
fn files_a_deleted_page_of_a_folder_stays_deleted_beside_a_new_file_in_it() {
    let first = [NewFile("f.outline", Some("n1")), Rest, DeletePage("n1")];
    let cases = gaps().map(|gap| [&first[..], &[gap, NewFile(N, None)]].concat());
    end_with(cases, &["a", "b", "f", "f/n"], &[A, B, N]);
}

/// Assures that the file of a page goes where Holon puts the page, with the
/// files of the pages below it.
#[test]
fn files_a_file_follows_its_page_below_another_page() {
    let under = Under("p1", "p2");
    end_with([vec![under]], &["b", "b/a"], &[B, "b/a.outline"]);
    end_with(
        [
            vec![under, PageLast("p1")],
            vec![under, Rest, PageLast("p1")],
        ],
        &["a", "b"],
        &[A, B],
    );
    let below = NewFile("a/n.outline", None);
    end_with(
        [vec![below, Rest, under]],
        &["b", "b/a", "b/a/n"],
        &[B, "b/a.outline", "b/a/n.outline"],
    );
    end_with(
        [
            vec![under, Name("p2", "c")],
            vec![under, Rest, Name("p2", "c")],
        ],
        &["c", "c/a"],
        &["c.outline", "c/a.outline"],
    );
    end_with(
        [vec![under, Name("p1", "n")], vec![Name("p1", "n"), under]],
        &["b", "b/n"],
        &[B, "b/n.outline"],
    );
    let restarted = [vec![Crash(0), under], vec![under, Rest, Crash(0)]];
    end_with(restarted, &["b", "b/a"], &[B, "b/a.outline"]);
    // This page above has no file.
    let folder: &'static str = page_of_folder("f").id().to_string().leak();
    let into = [NewFile(N, None), Rest, Under("p1", folder)];
    let cases = [into.to_vec(), [&into[..], &[Rest, Crash(0)]].concat()];
    end_with(cases, &["b", "f", "f/a", "f/n"], &[B, "f/a.outline", N]);
}

/// Assures that a page goes where a person puts its file, and that a page that
/// stood only for a folder goes with this folder.
#[test]
fn files_a_page_follows_its_file_into_another_folder() {
    let to = |path| Rename(A, path);
    end_with(
        [vec![to("b/a.outline")]],
        &["b", "b/a"],
        &[B, "b/a.outline"],
    );
    end_with(
        [vec![to("f/a.outline")]],
        &["b", "f", "f/a"],
        &[B, "f/a.outline"],
    );
    end_with(
        [
            vec![to("b/a.outline"), Rest, Rename("b/a.outline", A)],
            vec![to("f/a.outline"), Rest, Rename("f/a.outline", A)],
        ],
        &["a", "b"],
        &[A, B],
    );
    let both = [
        to("f/a.outline"),
        Rename(B, "f/b.outline"),
        Rest,
        RenameFolder("f", "g"),
    ];
    end_with(
        [both.to_vec()],
        &["g", "g/a", "g/b"],
        &["g/a.outline", "g/b.outline"],
    );
}

/// Assures that a page goes below the page of its new folder when its text also
/// takes a line of that page, above all the last one.
#[test]
fn files_a_file_goes_into_a_folder_with_a_line_of_the_page_above() {
    let into = Rename(A, "b/a.outline");
    let cases = (0..3).flat_map(|at| {
        [true, false].into_iter().flat_map(move |paste_first| {
            let cut = |to| {
                let cut = cases::carry(B, at, to, CarryWhat::CutAlone);
                Carry(Carried { paste_first, ..cut })
            };
            [
                vec![cut(A), into],
                vec![into, cut("b/a.outline")],
                vec![cut(A), into, Lose],
            ]
        })
    });
    end_with(cases, &["b", "b/a"], &[B, "b/a.outline"]);
}

/// Assures that a page whose title has a slash stays below its page when Holon
/// gives its file a new folder, and makes no page of the folder in the title.
#[test]
fn files_a_page_with_a_slash_in_its_title_stays_below_its_page() {
    let new = NewPageBelow("p1", "x/n", 0);
    let name = Name("p1", "c");
    end_with(
        [
            vec![new, Rest, name],
            vec![new, name],
            vec![new, Rest, Crash(0), name],
            vec![new, Rest, name, Rest, Crash(0)],
        ],
        &["b", "c", "c/x/n"],
        &[B, "c.outline", "c/x/n.outline"],
    );
    end_with(
        [vec![new, Rest, Under("p1", "p2")]],
        &["b", "b/a", "b/a/x/n"],
        &[B, "b/a.outline", "b/a/x/n.outline"],
    );
    end_with(
        [vec![NewPageBelow("p1", "n", 0), Rest, Name("p3", "x/n")]],
        &["a", "a/x/n", "b"],
        &[A, "a/n.outline", B],
    );
    for (title, file) in [
        ("n", "a/n.outline"),
        ("y/n", "a/y/n.outline"),
        ("x/m", "a/x/m.outline"),
    ] {
        let page: &'static str = format!("a/{title}").leak();
        let to = Name("p3", title);
        end_with(
            [
                vec![new, Rest, to],
                vec![new, Rest, Crash(0), to],
                vec![new, Rest, to, Rest, Crash(0)],
            ],
            &["a", page, "b"],
            &[A, file, B],
        );
    }
    // The folder of b with a folder x is there before the file comes.
    let there = NewPageBelow("p2", "x/k", 0);
    let under = Under("p3", "p2");
    end_with(
        [
            vec![new, there, Rest, under],
            vec![new, there, Rest, Crash(0), under],
            vec![new, there, Rest, under, Rest, Crash(0)],
        ],
        &["a", "b", "b/x/k", "b/x/n"],
        &[A, B, "b/x/k.outline", "b/x/n.outline"],
    );
}

/// Assures that a page still goes where a person puts its file when the folder
/// is one that a title with a slash can give.
#[test]
fn files_a_page_follows_its_file_into_the_folder_of_a_slash_and_out_of_it() {
    let into = [
        NewPageBelow("p1", "n", 0),
        Rest,
        Rename("a/n.outline", "a/x/n.outline"),
    ];
    end_with(
        [into.to_vec()],
        &["a", "a/x", "a/x/n", "b"],
        &[A, "a/x/n.outline", B],
    );
    let out = [Rest, Rename("a/x/n.outline", "a/n.outline")];
    end_with(
        [[&into[..], &out].concat()],
        &["a", "a/n", "b"],
        &[A, "a/n.outline", B],
    );
    let slash = NewPageBelow("p1", "x/n", 0);
    end_with(
        [[&[slash][..], &out].concat()],
        &["a", "a/x/n", "b"],
        &[A, "a/n.outline", B],
    );
    end_with(
        [vec![slash, Rest, Rename("a/x/n.outline", "b/x/n.outline")]],
        &["a", "b", "b/x", "b/x/x/n"],
        &[A, B, "b/x/n.outline"],
    );
}

/// Assures that a line that became a page stands below the page of its folder
/// again after another branch of git, which has it as a line, came and went.
#[test]
fn files_a_line_that_is_a_page_again_is_below_the_page_of_its_folder() {
    for (at, page, file) in [
        (0, "a/w1", "a/w1.outline"),
        (1, "a/w2", "a/w2.outline"),
        (2, "a/w3", "a/w3.outline"),
    ] {
        let round = [ToPage("p1", at), Rest, Switch, Rest, Switch];
        end_with(
            [round.to_vec(), [&round[..], &[Rest, Crash(0)]].concat()],
            &["a", page, "b"],
            &[A, file, B],
        );
    }
}

/// Assures that a new name of a file whose title has a slash leaves the file
/// where the person has it, and is the last part of the title when the title
/// comes from the path.
#[test]
fn files_a_file_of_a_title_with_a_slash_gets_a_new_name() {
    a_title_with_a_slash_after("a/x/m.outline", "a/x/m");
}

/// Assures that the title loses its folder, with a notice, when the file with a
/// new name leaves that folder.
#[test]
fn files_a_file_of_a_title_with_a_slash_leaves_its_folder_with_a_new_name() {
    a_title_with_a_slash_after("a/m.outline", "a/m");
}

#[track_caller]
fn a_title_with_a_slash_after(to: &'static str, title: &str) {
    let new = NewPageBelow("p1", "x/n", 0);
    let name = Rename("a/x/n.outline", to);
    for (org, page) in [(true, title), (false, "a/x/n")] {
        let cases = [
            vec![new, Rest, name],
            vec![new, Rest, Crash(0), name],
            vec![new, Rest, name, Rest, Crash(0)],
        ];
        let runs =
            (cases.into_iter()).flat_map(|steps| ORDERS.map(|order| (org, order, steps.clone())));
        runs_end(|_| {}, runs.collect(), &["a", page, "b"], &[A, to, B]);
    }
}

/// Assures that the file of a page follows the file of the page above it to a
/// new name, which changes no title in a format that declares it.
#[test]
fn files_a_file_follows_the_new_name_of_the_file_above() {
    let begin = [Under("p1", "p2"), Rest];
    let to = Rename(B, "c.outline");
    let runs = gaps().map(|gap| [&begin[..], &[to, gap]].concat());
    let runs = runs.flat_map(|steps| ORDERS.map(|order| (false, order, steps.clone())));
    let files = ["c.outline", "c/a.outline"];
    runs_end(|_| {}, runs.collect(), &["b", "b/a"], &files);
}

/// Assures that a page has a file as soon as it holds more than its folder
/// says, and that a file that is there stays.
#[test]
fn files_only_a_page_that_stands_for_its_folder_has_no_file() {
    let folder: &'static str = page_of_folder("f").id().to_string().leak();
    let new = NewFile(N, None);
    let line = Holon(folder, Op::Add, 0);
    let tree = ["a", "b", "f", "f/n"];
    let files = [A, B, "f.outline", N];
    end_with([vec![new, Rest, line]], &tree, &files);
    end_with(
        [vec![new, Rest, line, Rest, Holon(folder, Op::Delete, 0)]],
        &tree,
        &files,
    );
    end_with([vec![new, Rest, Sets(folder, "k", "v")]], &tree, &files);
    // This id comes from Holon, not from the folder.
    let empty = [EmptyPage("c"), Under("p1", "p3")];
    let cases = [empty.to_vec(), vec![empty[0], Rest, empty[1]]];
    end_with(cases, &["b", "c", "c/a"], &[B, "c.outline", "c/a.outline"]);
}

/// Assures that a page goes with its file below an empty page of the same
/// title, which then gets the path that the file had.
#[test]
fn files_a_page_goes_below_an_empty_page_of_its_own_title() {
    let acts = [EmptyPage("b"), Under("p2", "p3")];
    let cases = [acts.to_vec(), vec![acts[0], Rest, acts[1]]];
    end_with(cases, &["a", "b", "b/b"], &[A, B, "b/b.outline"]);
}

/// Assures that the page of a folder gets its file when Holon takes the last
/// page out of it, also after a listing that found nothing to do for it.
#[test]
fn files_the_page_of_a_folder_gets_a_file_when_holon_takes_the_last_page_out() {
    let begin = [Rename(A, "f/a.outline"), Rest];
    let out = Under("p1", "p2");
    end_with(
        [[&begin[..], &[out]].concat()],
        &["b", "b/a", "f"],
        &[B, "b/a.outline", "f.outline"],
    );
    let new = NewFile("m.outline", None);
    let cases = gaps().map(|gap| [&begin[..], &[new, gap, out]].concat());
    let files = [B, "b/a.outline", "f.outline", "m.outline"];
    end_with(cases, &["b", "b/a", "f", "m"], &files);
}

/// Assures that a page that stood only for its folder goes with the last file
/// of the folder, and gets no file of its own.
#[test]
fn files_a_person_deletes_a_folder_and_no_file_of_it_comes() {
    let more = "f/m.outline";
    let gone = [DeleteFile(N), DeleteFile(more)];
    let two = [NewFile(N, None), NewFile(more, None), Rest];
    let cases = gaps().map(|gap| [&two[..], &[gone[0], gap, gone[1]]].concat());
    end_with(cases, &["a", "b"], &[A, B]);
    let deep = NewFile("f/g/n.outline", None);
    end_with(
        [vec![deep, Rest, DeleteFile("f/g/n.outline")]],
        &["a", "b"],
        &[A, B],
    );
}

/// The page of folder f gets a value that no file shows, and then its last file
/// goes.
fn with_hidden(last: Step) -> impl Iterator<Item = Vec<Step>> {
    let folder: &'static str = page_of_folder("f").id().to_string().leak();
    let begin = [NewFile(N, None), Rest, GivesHidden(folder)];
    gaps().map(move |gap| [&begin[..], &[gap, last, Rest, Hidden(folder)]].concat())
}

/// Assures that a page of a folder that holds a value which no file shows does
/// not go with the last file of the folder: it stays, with a file of its own.
#[test]
fn files_a_page_of_a_folder_with_a_hidden_value_stays() {
    end_with(
        with_hidden(DeleteFile(N)),
        &["a", "b", "f"],
        &[A, B, "f.outline"],
    );
}

/// Assures the same when a person moves the last file away.
#[test]
fn files_a_page_of_a_folder_with_a_hidden_value_stays_after_a_move() {
    let top = "n.outline";
    end_with(
        with_hidden(Rename(N, top)),
        &["a", "b", "f", "n"],
        &[A, B, "f.outline", top],
    );
}

/// Page a stands below the last of these new pages, each below the one before,
/// or below b, as the program before this rule left it: a.outline did not move,
/// and the new pages got no file.
fn old_vault(world: &mut Files, new: &[&str]) {
    let page = EntityUri::block("p1");
    let mut writes = Vec::new();
    let mut parent = EntityUri::block("p2");
    for (n, title) in new.iter().enumerate() {
        let place = match n {
            0 => world.store.mem.last_place(),
            _ => Place {
                parent,
                after: None,
            },
        };
        writes.extend(world.page_with(title, &[], place).0);
        parent = EntityUri::block(&format!("p{}", n + 3));
        world.old_places.insert(parent.clone());
    }
    let place = Place {
        parent,
        after: None,
    };
    writes.push(BlockWrite::Move {
        block: page.clone(),
        place,
    });
    world.old_places.insert(page);
    world.store.change(&[], &writes);
    world.store.told.clear();
    world.store.saved = world.store.mem.clone();
    let store = world.store_view();
    world.ledger.accept(&store);
}

/// Assures that the first start of an old vault moves and makes no file, and
/// that a later change of a page does what it does in each vault.
#[test]
fn files_an_old_vault_keeps_its_files_where_they_are() {
    let below_b: fn(&mut Files) = |world| old_vault(world, &[]);
    let typed = Holon("p1", Op::Append, 0);
    end_from(
        below_b,
        [vec![], vec![typed], vec![Crash(0)]],
        &["b", "b/a"],
        &[A, B],
    );
    end_from(
        below_b,
        [vec![Name("p1", "n")]],
        &["b", "b/n"],
        &[B, "n.outline"],
    );
    let moved = vec![PageLast("p1"), Rest, Under("p1", "p2")];
    end_from(below_b, [moved], &["b", "b/a"], &[B, "b/a.outline"]);
    let below_c: fn(&mut Files) = |world| old_vault(world, &["c"]);
    let tree = ["b", "c", "c/a"];
    end_from(
        below_c,
        [vec![], vec![typed], vec![Crash(0)]],
        &tree,
        &[A, B],
    );
    // The same when page c has no value that a file cannot hold.
    let below_bare_c: fn(&mut Files) = |world| {
        world.no_hidden = true;
        old_vault(world, &["c"]);
    };
    end_from(below_bare_c, [vec![], vec![Crash(0)]], &tree, &[A, B]);
    let below_d: fn(&mut Files) = |world| old_vault(world, &["c", "d"]);
    let below_bare_d: fn(&mut Files) = |world| {
        world.no_hidden = true;
        old_vault(world, &["c", "d"]);
    };
    for start in [below_d, below_bare_d] {
        let cases = [vec![], vec![typed], vec![Crash(0)]];
        end_from(start, cases, &["b", "c", "c/d", "c/d/a"], &[A, B]);
    }
    end_from(
        below_c,
        [vec![Holon("p3", Op::Add, 0)]],
        &tree,
        &[A, B, "c.outline"],
    );
    // The first take-in learned the folder c, so this move is seen.
    let moved = vec![Under("p1", "p2")];
    end_from(
        below_c,
        [moved],
        &["b", "b/a", "c"],
        &[B, "b/a.outline", "c.outline"],
    );
}

/// Assures that the judge expects a notice about the place of Holon only when
/// a person moved the page too and neither side saw the other.
#[test]
fn files_both_sides_move_a_page_only_when_neither_saw_the_other() {
    let [under, rename] = [Under("p1", "p2"), Rename(A, "f/d.outline")];
    for (org, order) in formats_and_orders() {
        for (steps, both) in [
            (vec![under], false),
            (vec![rename], false),
            (
                vec![under, Rest, Rename("b/a.outline", "f/d.outline")],
                false,
            ),
            (vec![rename, Rest, under], false),
            (vec![under, rename], true),
            (vec![rename, under], true),
            // Only the copy in a folder is left.
            (vec![CopyFile(A, "f/d.outline"), Rest, DeleteFile(A)], false),
            (
                vec![
                    CopyFile(A, "f/d.outline"),
                    Rest,
                    DeleteFile("f/d.outline"),
                    under,
                ],
                false,
            ),
            (
                vec![CopyFile(A, "f/d.outline"), Rest, DeleteFile(A), under],
                true,
            ),
            (
                vec![CopyFile(A, "f/d.outline"), Rest, under, DeleteFile(A)],
                true,
            ),
        ] {
            let mut world = Files::new(org, order);
            assert!(world.run(&[]).is_ok(), "org {org} {order:?} start");
            for step in &steps {
                match step {
                    Rest => assert!(world.rest().is_ok(), "org {org} {order:?} {steps:?}"),
                    step => world.step(*step),
                }
            }
            let moved = Vec::from_iter(&world.ledger.moved_by_both);
            let place = ("p1".to_string(), "b/a".to_string());
            let want = if both { vec![&place] } else { vec![] };
            assert_eq!(moved, want, "org {org} {order:?} {steps:?}");
        }
    }
}

/// Assures that nothing moves and no text goes when a person puts the file of a
/// page into the folder of a page below it.
#[test]
fn files_a_file_goes_into_the_folder_of_the_page_below_it() {
    for (org, order) in formats_and_orders() {
        for steps in [
            vec![Under("p2", "p1"), Rest, Rename(A, "a/b/c.outline")],
            vec![Under("p2", "p1"), Rest, Exchange(A, "a/b.outline")],
            vec![
                Under("p2", "p1"),
                Rest,
                Rename("a/b.outline", "a/b/c/d.outline"),
            ],
            vec![
                EmptyPage("c"),
                Under("p2", "p1"),
                Under("p3", "p2"),
                Rest,
                Exchange(A, "a/b/c.outline"),
            ],
        ] {
            let mut world = Files::new(org, order);
            let end = world.run(&steps);
            let (files, store) = (world.page_files(), world.store_view());
            println!(
                "org {org} {order:?} {steps:?}: {files:?} {:?} {:?}",
                world.tree(),
                end.err()
            );
            let folders = world.only_folders().len();
            assert_eq!(
                files.len() + folders,
                store.len(),
                "org {org} {order:?} {steps:?} {files:?}"
            );
            assert_eq!(
                world.files_view()["p1"],
                store["p1"],
                "org {org} {order:?} {steps:?}"
            );
            assert_eq!(
                world.files_view()["p2"],
                store["p2"],
                "org {org} {order:?} {steps:?}"
            );
        }
    }
}

/// Assures that a file which goes into the folder of its own page is taken
/// there: no refusal stands at rest.
#[test]
fn files_a_file_goes_below_its_own_place() {
    for (org, order) in formats_and_orders() {
        let mut world = Files::new(org, order);
        let end = world.run(&[Rename(A, "a/d.outline")]);
        let notices = world.core.as_ref().unwrap().notices();
        assert!(
            end.is_ok(),
            "org {org} {order:?} {notices:?} {:?}",
            end.err()
        );
    }
}

/// The person took lines out of the file and deleted it before Holon had taken
/// them out of the page: Holon asks if the page may go, with nothing at risk.
fn asks_of_a_file_with_fewer_lines(red: &Broken) -> bool {
    let about = "Notice { about: Page(EntityUri(\"block:p2\")), what: NoFile(GoneWithNews)";
    red.iter().all(|(_, why)| why.contains(about))
}

/// Assures that a page whose emptied file a person deletes ends as after a
/// plain deletion, also when Holon told the emptied file before it saw the
/// deletion. The one known red is a needless question.
#[test]
fn files_an_emptied_file_is_deleted_at_each_moment() {
    let (mut came, mut asked) = (0, [0, 0]);
    let delete = Edit(B, Op::Delete, 0);
    let edits = [&[delete][..], &[delete, delete]];
    let runs = formats_and_orders().flat_map(|run| [0, 1].map(|all| (run, all)));
    for ((org, order), all) in runs {
        for go in 0..24 {
            let at = format!("org {org} {order:?} all {all} Go({go})");
            let mut world = Files::new(org, order);
            let end = world.run(&[edits[all], &[Go(go), DeleteFile(B)]].concat());
            let pages: &[&str] = match end {
                Ok(seen) => {
                    let of_the_file = |n: &Notice| n.what == What::Refused(Cause::Emptied);
                    assert!(!seen.notices.iter().any(of_the_file), "{at}");
                    &["a"]
                }
                Err(red) => {
                    assert!(asks_of_a_file_with_fewer_lines(&red), "{at}: {red:?}");
                    asked[all] += 1;
                    &["a", "b"]
                }
            };
            assert_eq!(world.tree(), pages, "{at}");
            assert_eq!(world.page_files(), [A], "{at}");
            came += usize::from(world.done.contains_key("CAME Refused(Emptied)"));
        }
    }
    println!("asked with nothing at risk: {asked:?}, told an emptied file: {came}");
    assert!(came > 0, "the notice never came");
    assert_eq!(
        asked,
        [12, 0],
        "of a file with fewer lines, and of an emptied one"
    );
}

/// Assures that two devices that take the same new folder make one page of it.
#[test]
fn files_two_devices_take_the_same_new_folder() {
    let [new, device] = [NewFile(N, None), DeviceFolder("f", "m")];
    let cases = gaps().flat_map(|gap| [vec![new, gap, device], vec![device, gap, new]]);
    end_with(
        cases,
        &["a", "b", "f", "f/m", "f/n"],
        &[A, B, "f/m.outline", N],
    );
}

fn stops(step: Step, pages: &[&str], files: &[&str]) {
    end_with((0..24).map(|go| vec![step, Go(go), Crash(0)]), pages, files);
}

/// Assures that a stop at each call of the take-in of a new folder changes no
/// end.
#[test]
fn files_a_stop_while_a_new_file_makes_the_page_of_its_folder() {
    stops(NewFile(N, None), &["a", "b", "f", "f/n"], &[A, B, N]);
}

/// Assures that a stop at each call of the move of the file changes no end when
/// the store saved the move of the page, and that before it nothing moved.
#[test]
fn files_a_stop_while_a_file_follows_its_page() {
    let under = Under("p1", "p2");
    let is_saved = |world: &Files| {
        let page = &world.store.saved.blocks[&EntityUri::block("p1")];
        page.parent_id == EntityUri::block("p2")
    };
    let runs = Vec::from_iter(formats_and_orders().flat_map(|(org, order)| {
        let saved = goes_until((org, order), &[], under, is_saved);
        (0..saved + 24).map(move |go| {
            (
                go >= saved,
                (org, order, vec![Rest, under, Go(go), Crash(0)]),
            )
        })
    }));
    let (after, before): (Vec<_>, Vec<_>) = runs.into_iter().partition(|(is_saved, _)| *is_saved);
    let runs = |of: Vec<(bool, Run)>| of.into_iter().map(|(_, run)| run).collect();
    runs_end(|_| {}, runs(before), &["a", "b"], &[A, B]);
    runs_end(|_| {}, runs(after), &["b", "b/a"], &[B, "b/a.outline"]);
}

/// Assures that a stop at each call of the move of the page changes no end.
#[test]
fn files_a_stop_while_a_page_follows_its_file() {
    stops(
        Rename(A, "f/a.outline"),
        &["b", "f", "f/a"],
        &[B, "f/a.outline"],
    );
}

/// After `begin`, at rest, and `change`: the calls and events until `done`.
fn goes_until(
    run: (bool, &[usize]),
    begin: &[Step],
    change: Step,
    done: fn(&Files) -> bool,
) -> usize {
    let mut world = Files::new(run.0, run.1);
    let end = world.run(begin);
    assert!(end.is_ok(), "{run:?} {begin:?}: {:?}", end.err());
    world.step(change);
    let goes = (0..STEP_GUARD).find(|_| {
        let is = done(&world);
        if !is {
            world.step(Go(1));
        }
        is
    });
    goes.unwrap_or_else(|| panic!("{run:?} {begin:?} {change:?}: not done"))
}

/// Assures that a line that a person types into the page of a folder while this
/// page goes with the last file of the folder is not lost.
#[test]
fn files_a_line_typed_while_the_page_of_a_folder_goes_keeps_it() {
    let folder: &'static str = page_of_folder("f").id().to_string().leak();
    let begin = [NewFile(N, None)];
    let gone = |world: &Files| !world.store.mem.is_live(&page_of_folder("f"));
    let runs = formats_and_orders().flat_map(|(org, order)| {
        let goes = goes_until((org, order), &begin, DeleteFile(N), gone);
        // The read of the job and its store change are the last of them.
        (goes.saturating_sub(14)..goes).map(move |go| {
            let then = [Rest, DeleteFile(N), Go(go), Holon(folder, Op::Add, 0)];
            (org, order, [&begin[..], &then].concat())
        })
    });
    runs_end(
        |_| {},
        runs.collect(),
        &["a", "b", "f"],
        &[A, B, "f.outline"],
    );
}

/// Page a stands below b, and `then` comes to b in each gap of the take-in of a
/// change of the file of page a. A restart follows.
#[track_caller]
fn while_a_file_is_taken_in(first: &[Step], then: Step, pages: &[&str], files: &[&str]) {
    let begin = [first, &[Under("p1", "p2")]].concat();
    let change = Edit("b/a.outline", Op::Add, 0);
    let taken_in = |world: &Files| world.store_view()["p1"].len() == 4;
    let runs = formats_and_orders().flat_map(|(org, order)| {
        let goes = goes_until((org, order), &begin, change, taken_in);
        let begin = begin.clone();
        (0..=goes).map(move |go| {
            let then = [Rest, change, Go(go), then, Rest, Crash(0)];
            (org, order, [&begin[..], &then].concat())
        })
    });
    runs_end(|_| {}, runs.collect(), pages, files);
}

/// Assures that a file follows a new title of the page above its page, also
/// when this title comes while the file is taken in.
#[test]
fn files_the_page_above_gets_a_title_while_a_file_is_taken_in() {
    while_a_file_is_taken_in(
        &[],
        Name("p2", "c"),
        &["c", "c/a"],
        &["c.outline", "c/a.outline"],
    );
}

/// Assures the same when the page above goes below another page.
#[test]
fn files_the_page_above_moves_while_a_file_is_taken_in() {
    let files = ["c.outline", "c/b.outline", "c/b/a.outline"];
    let under = Under("p2", "p3");
    while_a_file_is_taken_in(&[EmptyPage("c")], under, &["c", "c/b", "c/b/a"], &files);
}
