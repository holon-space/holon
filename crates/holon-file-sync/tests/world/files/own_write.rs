//! READISKEPT1987, Holon's own write: a read of Holon had ended with a word of
//! a person when a write that ran already put the old text into the file.

use super::super::format::BROKEN;
use super::super::oracle::words_in;
use super::Step::*;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";
const DELETE: Step = Holon("p1", Op::Delete, 0);
const UNDO: Step = Holon("p1", Op::BringBack, 0);
const EDIT: Step = Edit(A, Op::Replace, 0);

fn anywhere(files: &Files, word: &str) -> bool {
    let seen = files.seen();
    let stored = seen.store.values().flatten().map(|l| &l.text);
    let in_files = seen.files.values().map(|f| &f.text);
    let mut texts = stored.chain(in_files).chain(seen.kept.values());
    texts.any(|text| words_in(text).contains(word))
}

/// The end of a word that a read had when an older file came to its path.
#[derive(Debug, PartialEq)]
enum Older {
    Stands,
    /// The take-in that brought the word into the store began before the older
    /// file came, so that file is a new event of the person
    /// (TAKENINTHENOLDER1987).
    TakenInFirst {
        /// Holon had read the older file when the store got the word.
        older_was_read: bool,
    },
    Lost,
}

/// The runs with [`Older::TakenInFirst`].
#[derive(Default)]
struct TakenFirst {
    runs: usize,
    /// Those where the older file was read before the store had the word.
    older_was_read: usize,
    /// Of the first of them.
    trace: String,
}

impl TakenFirst {
    fn add(&mut self, older_was_read: bool, files: &Files) {
        self.runs += 1;
        if older_was_read {
            self.older_was_read += 1;
            if self.trace.is_empty() {
                self.trace = files.trace.join("\n    ");
            }
        }
    }

    fn print(&self) {
        println!(
            "{} taken in first, in {} of them the older file was read before; the first:\n    {}",
            self.runs, self.older_was_read, self.trace
        );
    }
}

/// Goes to the rest after an older file came to [`A`], and looks at the store
/// after each step. A word that only a kept copy had may not go.
fn rest_after_older(files: &mut Files, word: &str) -> Older {
    let came = files.trace.len();
    let limit = files.now.awake + REST;
    let mut brought_by = None;
    for step in 0.. {
        assert!(step < STEP_GUARD, "no rest after an older file");
        let seen = files.seen();
        let mut stored = seen.store.values().flatten();
        if brought_by.is_none() && stored.any(|l| words_in(&l.text).contains(word)) {
            let take_in = format!("  -> TakeIn(FileKey({A:?}))");
            let start = files.trace.iter().rposition(|line| *line == take_in);
            let start = start.unwrap_or_else(|| panic!("no take-in of {A} brought {word}"));
            // Its last read can have found no file.
            let older = seen.known.get(A).is_some_and(|text| !words_in(text).contains(word));
            brought_by = Some((start, older));
        }
        if !files.go(false) && !files.go_on(limit) {
            break;
        }
    }
    match brought_by {
        Some(_) if anywhere(files, word) => Older::Stands,
        Some((start, older_was_read)) if start < came => Older::TakenInFirst { older_was_read },
        _ => Older::Lost,
    }
}

/// How the person saves the old text again before the other file goes over this
/// one.
#[derive(Clone, Copy, PartialEq)]
enum Back {
    InPlace,
    NewFile,
    /// By a file with the time of the old text, for example a backup.
    Older,
}

/// Runs each order in which a read ended with the word and no take-in did.
/// Returns the count of the runs, and those with a wrong end.
/// For [`Back::Older`] also the runs with [`Older::TakenInFirst`].
fn runs(back: Option<Back>) -> (usize, TakenFirst, Vec<String>) {
    let starts: [&[Step]; 2] = [
        &[DELETE, Go(6), EDIT, UNDO],
        &[Holon("p1", Op::Append, 0), DELETE, Go(3), EDIT, UNDO],
    ];
    let cases = [false, true].into_iter().flat_map(|org| {
        starts.into_iter().flat_map(move |start| {
            [&[LAST][..], &[0, LAST]]
                .into_iter()
                .flat_map(move |order| (0..=14).map(move |go| (org, start, order, go)))
        })
    });
    let mut met = 0;
    let mut taken_first = TakenFirst::default();
    let mut red = Vec::new();
    for (org, start, order, go) in cases {
        let mut files = Files::new(org, order);
        files.start();
        files.rest().expect("the start is at rest");
        let mut base = None;
        let mut word = None;
        let mut saved = None;
        for step in start {
            let old = files.outline(A).unwrap();
            let stamp = files.disk.shown(A).unwrap().stamp;
            files.step(*step);
            if *step == EDIT {
                let [before, after] =
                    [&old, &files.outline(A).unwrap()].map(|o| words_in(&o.lines[0].text));
                word = after.difference(&before).next().cloned();
                base = Some(old);
                saved = Some(stamp.modified_ns);
            }
        }
        let word = word.expect("the edit has a new word");
        files.step(Go(go));
        let seen = files.seen();
        let mut stored = seen.store.values().flatten();
        let read = words_in(&seen.known[A]).contains(&word);
        if !read || stored.any(|l| words_in(&l.text).contains(&word)) {
            continue;
        }
        met += 1;
        let mut ended = Ok(());
        let mut older = None;
        if let Some(back) = back {
            let base = base.unwrap();
            files.save(A, &base);
            if back != Back::InPlace {
                let text = files.disk.text(A).expect("it was saved").to_string();
                let inode = files.disk.create(A, &text);
                if back == Back::Older {
                    files.disk.set_time(inode, saved.expect("the old text had a time"));
                }
            }
            if back == Back::Older {
                older = Some(rest_after_older(&mut files, &word));
            }
            ended = files.rest().map(|_| ());
            if back == Back::Older {
                // For the judge the person took the word away.
                let seen = files.seen();
                let stored = seen.store["p1"].iter().flat_map(|l| words_in(&l.text));
                let stored = BTreeSet::from_iter(stored);
                let shown = words_in(&seen.files[A].text);
                ended = match shown == stored {
                    true => Ok(()),
                    false => Err(vec![(3, format!("file {shown:?}, store {stored:?}"))]),
                };
            }
        }
        files.step(Rename(B, A));
        let last = files.rest().map(|_| ());
        let ended = ended.and_then(|()| if back == Some(Back::Older) { Ok(()) } else { last });
        let there = anywhere(&files, &word);
        let is_red = match &older {
            Some(Older::TakenInFirst { older_was_read }) => {
                taken_first.add(*older_was_read, &files);
                false
            }
            Some(Older::Stands) => !there,
            Some(Older::Lost) => true,
            None => there == back.is_some(),
        };
        if is_red || ended.is_err() {
            let trace = files.trace.join("\n    ");
            red.push(format!(
                "org {org}, {order:?}, {start:?}, go {go}: {word} there {there}, {ended:?}\n    {trace}"
            ));
        }
    }
    (met, taken_first, red)
}

fn check(back: Option<Back>) {
    let (met, taken_first, red) = runs(back);
    let heads = Vec::from_iter(red.iter().map(|r| r.lines().next().unwrap()));
    let first = red.first().map_or("", String::as_str);
    assert!(
        met > 0 && red.is_empty(),
        "{} of {met} runs are red:\n{}\nthe first: {first}",
        red.len(),
        heads.join("\n")
    );
    if back == Some(Back::Older) {
        taken_first.print();
        assert!(0 < taken_first.runs && taken_first.runs < met, "{} of {met}", taken_first.runs);
    }
}

/// Assures that the text of Holon's own write ends no text that a read had.
#[test]
fn files_a_word_that_was_read_stays_when_holon_writes_the_old_text() {
    check(None);
}

/// The opposite case: the person saves the old text again, so the word went.
#[test]
fn files_a_word_that_was_read_goes_when_the_person_saves_the_old_text() {
    check(Some(Back::InPlace));
}

/// The new file has another number, so only the path and the time tell it.
#[test]
fn files_a_word_that_was_read_goes_when_the_person_saves_the_old_text_as_a_new_file() {
    check(Some(Back::NewFile));
}

/// An older text ends no word that was only read: it stands in the page or in a
/// kept copy. After a take-in that began before, the older file can take it out.
#[test]
fn files_a_word_that_was_read_stays_when_the_person_puts_an_older_file_there() {
    check(Some(Back::Older));
}

/// Holon took an older file off the path before the word came, and
/// an old window saves into it after the file with the word went. The word can go
/// only with its page, after the store had it: the person deleted the file.
#[test]
fn files_a_word_that_was_read_stays_when_an_old_window_saves_into_a_slot() {
    let (mut met, mut with_page) = (0, 0);
    let mut red = Vec::new();
    for (org, order, go) in [false, true].into_iter().flat_map(|org| {
        let orders: [&[usize]; 3] = [&[0], &[LAST], &[0, LAST]];
        orders.into_iter().flat_map(move |order| (0..=14).map(move |go| (org, order, go)))
    }) {
        let mut files = Files::new(org, order);
        files.start();
        files.rest().expect("the start is at rest");
        let (inode, old, mut window) = super::slots::text_in_slot(&mut files);
        let before = words_in(files.disk.text(B).unwrap());
        files.step(Edit(B, Op::Append, 0));
        let after = words_in(files.disk.text(B).unwrap());
        let word = after.difference(&before).next().expect("a new word").clone();
        files.step(Go(go));
        let seen = files.seen();
        let mut stored = seen.store.values().flatten();
        let read = words_in(&seen.known[B]).contains(&word);
        if !read || stored.any(|l| words_in(&l.text).contains(&word)) {
            continue;
        }
        met += 1;
        files.step(DeleteFile(B));
        let late = files.ledger.new_word();
        let typed = Line { id: None, depth: 0, text: late.clone() };
        files.ledger.second_made(&[typed]);
        window.lines[0].text = format!("{} {late}", window.lines[0].text);
        assert!(files.disk.write_inode(inode, &text_with(&old, &window)));
        let ended = files.rest().map(|_| ());
        let there = anywhere(&files, &word);
        let stored = files.ever_stored.get("p2").is_some_and(|words| words.contains(&word));
        let went_with_page = !there && stored && !files.store_view().contains_key("p2");
        with_page += usize::from(went_with_page);
        let late_there = anywhere(&files, &late);
        if !(there || went_with_page) || !late_there || ended.is_err() {
            let trace = files.trace.join("\n    ");
            red.push(format!("org {org}, {order:?}, go {go}: {word} there {there}, stored {stored}, {late} there {late_there}, {ended:?}\n    {trace}"));
        }
    }
    let first = red.first().map_or("", String::as_str);
    assert!(met > 0 && red.is_empty(), "{} of {met} runs are red, the first: {first}", red.len());
    println!("{with_page} of {met} words went with their page");
    assert!(0 < with_page && with_page < met, "{with_page} of {met}");
}

/// A refused copy gets the page when the file with the word goes, and then a person
/// puts an older file back at the old path.
#[test]
fn files_a_word_that_was_read_stays_when_a_copy_has_the_page_and_an_older_file_is_back() {
    let (mut stands, mut taken_first) = (0, TakenFirst::default());
    let mut red = Vec::new();
    for (org, order, go, then) in [false, true].into_iter().flat_map(|org| {
        let orders: [&[usize]; 3] = [&[0], &[LAST], &[0, LAST]];
        orders.into_iter().flat_map(move |order| {
            (0..=14).flat_map(move |go| (0..=14).map(move |then| (org, order, go, then)))
        })
    }) {
        let mut files = Files::new(org, order);
        files.start();
        files.rest().expect("the start is at rest");
        files.step(CopyFile(A, "c.outline"));
        files.rest().expect("a refused copy is at rest");
        let old = files.disk.shown(A).unwrap().clone();
        let before = words_in(&old.text);
        files.step(EDIT);
        let after = words_in(files.disk.text(A).unwrap());
        let word = after.difference(&before).next().expect("a new word").clone();
        files.step(Go(go));
        let seen = files.seen();
        let mut stored = seen.store.values().flatten();
        let read = words_in(&seen.known[A]).contains(&word);
        if !read || stored.any(|l| words_in(&l.text).contains(&word)) {
            continue;
        }
        files.step(DeleteFile(A));
        files.step(Go(then));
        let inode = files.disk.create(A, &old.text);
        files.disk.set_time(inode, old.stamp.modified_ns);
        // The judge knows no such file; a panic of the core still ends the test.
        match rest_after_older(&mut files, &word) {
            Older::Stands => stands += 1,
            Older::TakenInFirst { older_was_read } => taken_first.add(older_was_read, &files),
            Older::Lost => {
                let trace = files.trace.join("\n    ");
                red.push(format!("org {org}, {order:?}, go {go}, {then}: {word} is lost\n    {trace}"));
            }
        }
    }
    let heads = Vec::from_iter(red.iter().map(|r| r.lines().next().unwrap()));
    let first = red.first().map_or("", String::as_str);
    taken_first.print();
    println!("{stands} stand, {} lost", red.len());
    assert!(red.is_empty(), "{} red:\n{}\nthe first: {first}", red.len(), heads.join("\n"));
    assert!(stands > 0 && taken_first.runs > 0, "{stands} stand, {} went", taken_first.runs);
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Refused {
    /// The person takes all lines out and types a word into the title.
    Emptied,
    /// The store never takes the text.
    ByStore,
    /// The store refuses the text one time.
    ByStoreOnce,
    /// The text does not parse.
    NoPage,
    /// The save ends in the middle of a letter.
    Cut,
    /// The same beside the take-in of the save before it.
    CutBesideJob,
}

/// Assures that a word goes with no refusal: Holon read it, and its file goes
/// before Holon read it again after the notice. After that the deletion is meant
/// and makes no copy. A text that the store takes at the second try goes with its page. The cases are all moments of three orders, so nothing is drawn.
#[test]
fn files_a_word_that_was_read_stays_when_its_text_is_refused_and_its_file_goes() {
    let mut met = BTreeMap::new();
    let mut went_with_page = 0;
    let mut red = Vec::new();
    let orders: [&[usize]; 3] = [&[0], &[LAST], &[0, LAST]];
    let cases = [false, true].into_iter().flat_map(|org| {
        orders.into_iter().flat_map(move |order| {
            let kinds = [
                (Refused::Emptied, false),
                (Refused::ByStore, false),
                (Refused::ByStoreOnce, false),
                (Refused::ByStoreOnce, true),
                (Refused::NoPage, false),
                (Refused::Cut, false),
                (Refused::CutBesideJob, false),
            ];
            let moments = || (0..=20).map(Some).chain([None]);
            kinds.into_iter().flat_map(move |kind| moments().map(move |go| (org, order, kind, go)))
        })
    });
    for (org, order, (kind, answered), go) in cases {
        let mut files = Files::new(org, order);
        files.start();
        files.rest().expect("the start is at rest");
        if kind == Refused::CutBesideJob {
            files.step(EDIT);
            // The watcher and the look that starts the take-in.
            files.step(Go(2));
        }
        let before = words_in(files.disk.text(A).unwrap());
        match kind {
            Refused::Emptied => {
                files.step(Title(A, "w900"));
                let mut outline = files.outline(A).unwrap();
                outline.lines.clear();
                files.save(A, &outline);
            }
            Refused::ByStore | Refused::ByStoreOnce => files.step(EDIT),
            Refused::NoPage | Refused::Cut | Refused::CutBesideJob => {
                files.step(EDIT);
                let mut outline = files.outline(A).unwrap();
                if kind == Refused::NoPage {
                    outline.lines[0].text.push_str(&format!(" {BROKEN}"));
                }
                files.disk.cut_next = kind != Refused::NoPage;
                files.save(A, &outline);
            }
        }
        let mut after = words_in(files.disk.text(A).unwrap());
        after.remove(BROKEN);
        let word = after.difference(&before).next().expect("a new word").clone();
        if kind == Refused::ByStore {
            files.never_takes = Some(word.clone());
        }
        let never = Fails(Kind::Apply, Fault::Never);
        if answered {
            files.step(never);
        }
        let is_told = |files: &Files| {
            let core = files.core.as_ref().unwrap();
            let refused = |n: &&Notice| {
                let of_file = matches!(&n.about, About::File(file) if file.as_str() == A);
                of_file && matches!(n.what, What::Refused(_))
            };
            core.not_at_rest().is_none() && core.notices().iter().filter(refused).count() == 1
        };
        // The deletion is meant when Holon read the file again after the notice.
        let mut told = false;
        let mut told_at = is_told(&files).then_some(files.trace.len());
        match go {
            Some(go) => (0..go).for_each(|_| {
                files.step(Go(1));
                let reads = |l: &String| l.contains("Read of") && l.contains(A);
                told |= told_at.is_some_and(|at| files.trace[at..].iter().any(reads));
                if told_at.is_none() && is_told(&files) {
                    told_at = Some(files.trace.len());
                }
            }),
            None => {
                _ = files.rest();
                told = is_told(&files);
            }
        }
        let seen = files.seen();
        let mut stored = seen.store.values().flatten();
        let read = match kind {
            Refused::Cut | Refused::CutBesideJob => {
                files.trace.iter().any(|l| l.contains("CutInLetter"))
            }
            _ => words_in(&seen.known[A]).contains(&word),
        };
        if !read || stored.any(|l| words_in(&l.text).contains(&word)) {
            continue;
        }
        files.step(DeleteFile(A));
        if kind == Refused::ByStoreOnce && !answered {
            files.step(never);
        }
        // No rule of the judge knows a store that refuses a text for ever.
        _ = files.rest();
        let core = files.core.as_ref().unwrap();
        let ended = (core.not_at_rest(), core.texts_waiting().count());
        let refused = files.trace.iter().any(|l| l.contains("Emptied") || l.contains("Never"));
        *met.entry((kind, answered, told, refused)).or_insert(0) += 1;
        let there = anywhere(&files, &word);
        let stored = files.ever_stored.get("p1").is_some_and(|words| words.contains(&word));
        let with_page = kind == Refused::ByStoreOnce
            && !there
            && stored
            && !files.store_view().contains_key("p1");
        went_with_page += usize::from(with_page);
        let kept = files.seen().kept;
        let copies = kept.values().filter(|text| words_in(text).contains(&word)).count();
        if go.is_none() && !told || there == told && !with_page || copies > 1 || ended != (None, 0) {
            let trace = files.trace.join("\n    ");
            red.push(format!(
                "org {org}, {order:?}, {kind:?}, answered {answered}, told {told}, go {go:?}: {word} there {there}, copies {copies}, {ended:?}\n    {trace}"
            ));
        }
    }
    println!("met: {met:?}, {went_with_page} went with their page");
    let heads = Vec::from_iter(red.iter().map(|r| r.lines().next().unwrap()));
    // The trace of the first red case of each kind.
    let mut kinds = BTreeSet::new();
    let kind = |r: &str| r.split_once("], ").unwrap().1.split(", told ").next().unwrap().to_string();
    let first = Vec::from_iter(red.iter().filter(|r| kinds.insert(kind(r))).map(String::as_str)).join("\n");
    let count = BTreeSet::from_iter(met.keys().map(|(kind, answered, told, _)| (kind, answered, told))).len();
    assert!(
        // A text that the store took before the rest is in the page.
        count == 13 && went_with_page > 0 && red.is_empty(),
        "{} red, met {met:?}:\n{}\nthe first of each kind: {first}",
        red.len(),
        heads.join("\n")
    );
}
