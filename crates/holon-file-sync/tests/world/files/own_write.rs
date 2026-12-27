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
            let older = seen
                .known
                .get(A)
                .is_some_and(|text| !words_in(text).contains(word));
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
                    files
                        .disk
                        .set_time(inode, saved.expect("the old text had a time"));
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
        let ended = ended.and_then(|()| {
            if back == Some(Back::Older) {
                Ok(())
            } else {
                last
            }
        });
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
        assert!(
            0 < taken_first.runs && taken_first.runs < met,
            "{} of {met}",
            taken_first.runs
        );
    }
}

/// Assures that the text of Holon's own write ends no text that a read had.
#[test]
#[ignore = "known red: Do not say 'no page showed this text' when a page shows it"]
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
/// kept copy. After a take-in that began before, the older file can take it
/// out.
#[test]
fn files_a_word_that_was_read_stays_when_the_person_puts_an_older_file_there() {
    check(Some(Back::Older));
}

/// Holon took an older file off the path before the word came, and
/// an old window saves into it after the file with the word went. The page does
/// not go before the text in the slot is read, so both words stand.
#[test]
fn files_a_word_that_was_read_stays_when_an_old_window_saves_into_a_slot() {
    let (mut met, mut ends) = (0, BTreeMap::<_, usize>::new());
    let mut red = Vec::new();
    for (org, order, go) in [false, true].into_iter().flat_map(|org| {
        let orders: [&[usize]; 3] = [&[0], &[LAST], &[0, LAST]];
        orders
            .into_iter()
            .flat_map(move |order| (0..=14).map(move |go| (org, order, go)))
    }) {
        let mut files = Files::new(org, order);
        files.start();
        files.rest().expect("the start is at rest");
        let (inode, old, mut window) = super::slots::text_in_slot(&mut files);
        let before = words_in(files.disk.text(B).unwrap());
        files.step(Edit(B, Op::Append, 0));
        let after = words_in(files.disk.text(B).unwrap());
        let word = after
            .difference(&before)
            .next()
            .expect("a new word")
            .clone();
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
        let typed = Line {
            id: None,
            depth: 0,
            text: late.clone(),
        };
        files.ledger.second_made(&[typed]);
        window.lines[0].text = format!("{} {late}", window.lines[0].text);
        assert!(files.disk.write_inode(inode, &text_with(&old, &window)));
        let ended = files.rest().map(|_| ());
        let there = anywhere(&files, &word);
        let stored = files
            .ever_stored
            .get("p2")
            .is_some_and(|words| words.contains(&word));
        let page = files
            .store_view()
            .get("p2")
            .map(|lines| lines.iter().any(|l| words_in(&l.text).contains(&word)));
        *ends
            .entry(format!(
                "stored {stored}, p2 has it {page:?}, copies {}",
                files.seen().kept.len()
            ))
            .or_default() += 1;
        let late_there = anywhere(&files, &late);
        if !there || !late_there || ended.is_err() {
            let trace = files.trace.join("\n    ");
            red.push(format!("org {org}, {order:?}, go {go}: {word} there {there}, stored {stored}, {late} there {late_there}, {ended:?}\n    {trace}"));
        }
    }
    let first = red.first().map_or("", String::as_str);
    println!("done: SLOT of {met} words: {ends:?}");
    assert!(
        met > 0 && red.is_empty(),
        "{} of {met} runs are red, the first: {first}",
        red.len()
    );
}

/// A refused copy gets the page when the file with the word goes, and then a
/// person puts an older file back at the old path.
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
        let word = after
            .difference(&before)
            .next()
            .expect("a new word")
            .clone();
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
        // The judge knows no such file; a panic of the core still ends the
        // test.
        match rest_after_older(&mut files, &word) {
            Older::Stands => stands += 1,
            Older::TakenInFirst { older_was_read } => taken_first.add(older_was_read, &files),
            Older::Lost => {
                let trace = files.trace.join("\n    ");
                red.push(format!(
                    "org {org}, {order:?}, go {go}, {then}: {word} is lost\n    {trace}"
                ));
            }
        }
    }
    let heads = Vec::from_iter(red.iter().map(|r| r.lines().next().unwrap()));
    let first = red.first().map_or("", String::as_str);
    taken_first.print();
    println!("{stands} stand, {} lost", red.len());
    assert!(
        red.is_empty(),
        "{} red:\n{}\nthe first: {first}",
        red.len(),
        heads.join("\n")
    );
    assert!(
        stands > 0 && taken_first.runs > 0,
        "{stands} stand, {} went",
        taken_first.runs
    );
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
/// before Holon read it again after the notice. After that the deletion is
/// meant and makes no copy. A text that the store takes at the second try
/// stands too. The cases are all moments of three orders, so nothing is drawn.
#[test]
fn files_a_word_that_was_read_stays_when_its_text_is_refused_and_its_file_goes() {
    let mut met = BTreeMap::new();
    let mut taken_later = BTreeMap::<String, usize>::new();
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
            kinds
                .into_iter()
                .flat_map(move |kind| moments().map(move |go| (org, order, kind, go)))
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
        let word = after
            .difference(&before)
            .next()
            .expect("a new word")
            .clone();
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
        // The deletion is meant when Holon read the file again after the
        // notice.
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
        let refused = files
            .trace
            .iter()
            .any(|l| l.contains("Emptied") || l.contains("Never"));
        *met.entry((kind, answered, told, refused)).or_insert(0) += 1;
        let there = anywhere(&files, &word);
        let stored = files
            .ever_stored
            .get("p1")
            .is_some_and(|words| words.contains(&word));
        let seen = files.seen();
        let kept = &seen.kept;
        if kind == Refused::ByStoreOnce && stored {
            let has = |text: &str| words_in(text).contains(&word);
            let of_page = (seen.store.get("p1")).map(|lines| lines.iter().any(|l| has(&l.text)));
            let copy = |n: &Notice| matches!(&n.what, What::KeptCopy { at, .. } if kept.get(at.as_str()).is_some_and(|t| has(t)));
            let end = format!(
                "told {told}: page has it {of_page:?}, file {}, told copy {}",
                seen.files.values().any(|f| has(&f.text)),
                seen.notices.iter().any(copy)
            );
            *taken_later.entry(end).or_default() += 1;
        }
        let copies = kept
            .values()
            .filter(|text| words_in(text).contains(&word))
            .count();
        if go.is_none() && !told || there == told || copies > 1 || ended != (None, 0) {
            let trace = files.trace.join("\n    ");
            red.push(format!(
                "org {org}, {order:?}, {kind:?}, answered {answered}, told {told}, go {go:?}: {word} there {there}, copies {copies}, {ended:?}\n    {trace}"
            ));
        }
    }
    println!("done: met: {met:?}, the store took it later: {taken_later:?}");
    let heads = Vec::from_iter(red.iter().map(|r| r.lines().next().unwrap()));
    // The trace of the first red case of each kind.
    let mut kinds = BTreeSet::new();
    let kind = |r: &str| {
        r.split_once("], ")
            .unwrap()
            .1
            .split(", told ")
            .next()
            .unwrap()
            .to_string()
    };
    let first = Vec::from_iter(
        red.iter()
            .filter(|r| kinds.insert(kind(r)))
            .map(String::as_str),
    )
    .join("\n");
    let count = BTreeSet::from_iter(
        met.keys()
            .map(|(kind, answered, told, _)| (kind, answered, told)),
    )
    .len();
    assert!(
        count == 13 && !taken_later.is_empty() && red.is_empty(),
        "{} red, taken later {taken_later:?}, met {met:?}:\n{}\nthe first of each kind: {first}",
        red.len(),
        heads.join("\n")
    );
}

/// How the copy of the file differs from the file with the word.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum CopyIs {
    Older,
    /// A person typed into the copy after the word came into the file.
    EditedLater,
}

/// No file shows the page, and Holon has the words in the page that it deleted.
fn went_with_page(files: &Files, page: &str, words: &[String]) -> bool {
    let id = EntityUri::block(page);
    let gone = files.store.mem.deletions.get(&id).into_iter().flatten();
    let gone = BTreeSet::from_iter(gone.flat_map(|b| words_in(&b.block.content)));
    !files.has_a_file(page) && words.iter().all(|w| gone.contains(w))
}

/// Goes to the rest and writes each change of page p1 in the store into the
/// trace.
fn rest_with_blocks(files: &mut Files) -> Result<(), Broken> {
    let limit = files.now.awake + REST;
    let mut last = None;
    for step in 0.. {
        assert!(step < STEP_GUARD, "no rest");
        let now = files.store_view().remove("p1");
        if last.as_ref() != Some(&now) {
            let texts = now.iter().flatten().map(|l| l.text.clone());
            let texts = Vec::from_iter(texts);
            files.trace.push(format!("  p1 HAS {texts:?}"));
            last = Some(now);
        }
        if !files.go(false) && !files.go_on(limit) {
            break;
        }
    }
    files.rest().map(|_| ())
}

/// READISKEPT1987 and OLDERSTAMP1987: a read ended with a word of the file, the
/// person deletes the file, and a copy from before that word is left, also when
/// the file of another page goes over that copy. Holon read the copy beside the
/// file, so it is no new name of the file, and a line that it lacks is not
/// deleted. The cases are all moments of each order, so nothing is drawn. When
/// no file of the page is left, the word can go with the page, which Holon
/// keeps as deleted.
#[test]
fn files_a_word_that_was_read_stays_when_a_copy_beside_its_file_is_left_0() {
    a_copy_beside_its_file_is_left(&[0], 16);
}

/// See [`files_a_word_that_was_read_stays_when_a_copy_beside_its_file_is_left_0`].
/// This order reads no copy that was edited later before it takes the word in.
#[test]
fn files_a_word_that_was_read_stays_when_a_copy_beside_its_file_is_left_99() {
    a_copy_beside_its_file_is_left(&[LAST], 12);
}

/// See [`files_a_word_that_was_read_stays_when_a_copy_beside_its_file_is_left_0`].
#[test]
fn files_a_word_that_was_read_stays_when_a_copy_beside_its_file_is_left_0_99() {
    a_copy_beside_its_file_is_left(&[0, LAST], 16);
}

/// See [`files_a_word_that_was_read_stays_when_a_copy_beside_its_file_is_left_0`].
#[test]
fn files_a_word_that_was_read_stays_when_a_copy_beside_its_file_is_left_99_6() {
    a_copy_beside_its_file_is_left(&[LAST, 6, 6, 3, 5], 16);
}

/// READISKEPT1987: the file of another page goes over a copy while its home
/// still stands, and then the person deletes the home. The cases are all
/// moments, so nothing is drawn.
#[test]
fn files_a_word_that_was_read_stays_when_a_page_goes_over_the_copy_before_its_file_goes() {
    the_copy_goes_before_its_file(Rename(B, "f/d.outline"), false);
}

/// The same when the person deletes the copy: the text that Holon read of it
/// can still wait, and it is the one of a copy (SECONDFILEGOES1987).
#[test]
fn files_a_word_that_was_read_stays_when_the_copy_goes_before_its_file() {
    the_copy_goes_before_its_file(DeleteFile("f/d.outline"), false);
}

/// The same while the listing of the folder waits: Holon saves no row of a copy
/// that no listing named.
#[test]
fn files_a_word_that_was_read_stays_when_the_copy_goes_before_a_listing_named_it() {
    the_copy_goes_before_its_file(DeleteFile("f/d.outline"), true);
}

/// `list_waits`: until the person deletes the file of the page.
fn the_copy_goes_before_its_file(goes: Step, list_waits: bool) {
    const COPY: &str = "f/d.outline";
    let mut met = BTreeMap::new();
    let mut red = Vec::new();
    for order in [&[0][..], &[LAST], &[0, LAST]] {
        for edited in [false, true] {
            for go in 0..=20 {
                for between in [0, 1, 2, 3, 4, 6, 8, 11, 15, LAST] {
                    // No rest comes before the listing ends.
                    if list_waits && between == LAST {
                        continue;
                    }
                    let mut files = Files::new(false, order);
                    files.start();
                    files.rest().expect("the start is at rest");
                    files.list_waits = list_waits;
                    files.step(CopyFile(A, COPY));
                    let before = words_in(files.disk.text(A).unwrap());
                    files.step(Edit(A, Op::Append, 0));
                    let after = words_in(files.disk.text(A).unwrap());
                    let new = Vec::from_iter(after.difference(&before).cloned());
                    if edited {
                        files.step(Edit(COPY, Op::Append, 1));
                    }
                    files.step(Go(go));
                    let copy_read = files.seen().known.contains_key(COPY);
                    files.step(goes);
                    match between {
                        LAST => _ = rest_with_blocks(&mut files),
                        between => files.step(Go(between)),
                    }
                    let known = files.seen().known;
                    let has = |text: &String| new.iter().all(|w| words_in(text).contains(w));
                    if !known.get(A).is_some_and(has) {
                        continue;
                    }
                    files.step(DeleteFile(A));
                    files.list_waits = false;
                    let ended = rest_with_blocks(&mut files);
                    *met.entry((edited, copy_read)).or_insert(0) += 1;
                    let there = went_with_page(&files, "p1", &new)
                        || new.iter().all(|word| anywhere(&files, word));
                    if !there || ended.is_err() {
                        red.push((
                            format!("{order:?}, edited {edited}, go {go}, between {between}, copy read {copy_read}: {new:?} there {there}, {ended:?}"),
                            files.trace.join("\n    "),
                        ));
                    }
                }
            }
        }
    }
    println!("met {met:?}");
    for (head, _) in &red {
        println!("OVERRED {head}");
    }
    let first = red
        .iter()
        .find(|(head, _)| head.contains("there false"))
        .or(red.first());
    let met_all = met.len() == 4 || list_waits && met.contains_key(&(true, true));
    assert!(
        red.is_empty() && met_all,
        "{} red, {met:?}, the first: {first:#?}",
        red.len()
    );
}

/// READISKEPT1987 over a stop: the store on the disk has the word, Holon had
/// read the copy beside the file, and the person deletes the file before the
/// stop or before Holon looks again. The cases are all moments, so nothing is
/// drawn.
#[test]
fn files_a_word_that_was_read_stays_when_a_stop_comes_beside_a_copy() {
    const COPY: &str = "f/d.outline";
    let mut met = BTreeMap::new();
    let mut red = Vec::new();
    for order in [&[0][..], &[LAST], &[0, LAST], &[LAST, 6, 6, 3, 5]] {
        for edited in [false, true] {
            for go in 0..=30 {
                for stop_first in [false, true] {
                    let mut files = Files::new(false, order);
                    files.start();
                    files.rest().expect("the start is at rest");
                    files.step(CopyFile(A, COPY));
                    let before = words_in(files.disk.text(A).unwrap());
                    files.step(Edit(A, Op::Append, 0));
                    let after = words_in(files.disk.text(A).unwrap());
                    let new = Vec::from_iter(after.difference(&before).cloned());
                    if edited {
                        files.step(Edit(COPY, Op::Append, 1));
                    }
                    files.step(Go(go));
                    let copy_read = files.seen().known.contains_key(COPY);
                    let mut rows = files.records.disk.files.iter();
                    let copy_saved = rows.any(|row| row.file.as_str() == COPY);
                    match stop_first {
                        true => [Crash(0), DeleteFile(A)],
                        false => [DeleteFile(A), Crash(0)],
                    }
                    .into_iter()
                    .for_each(|step| files.step(step));
                    let is_new = |l: &Line| new.iter().any(|w| words_in(&l.text).contains(w));
                    if !copy_read || !files.store_view()["p1"].iter().any(is_new) {
                        continue;
                    }
                    let ended = rest_with_blocks(&mut files);
                    *met.entry((edited, copy_saved)).or_insert(0) += 1;
                    let there = went_with_page(&files, "p1", &new)
                        || new.iter().all(|word| anywhere(&files, word));
                    if !there || ended.is_err() {
                        red.push((
                            format!("{order:?}, edited {edited}, go {go}, stop first {stop_first}, copy saved {copy_saved}: {new:?} there {there}, {ended:?}"),
                            files.trace.join("\n    "),
                        ));
                    }
                }
            }
        }
    }
    println!("met {met:?}");
    for (head, _) in &red {
        println!("STOPRED {head}");
    }
    let first = red
        .iter()
        .find(|(head, _)| head.contains("there false"))
        .or(red.first());
    assert!(
        red.is_empty() && !met.is_empty(),
        "{} red, {met:?}, the first: {first:#?}",
        red.len()
    );
}

/// COPYROWFIRST1987, the other side: no second file stands beside the page, so
/// its file under a new name is no copy, also over a stop. The line that the
/// person deleted in it goes, and no row of a copy is saved. The cases are all
/// moments.
#[test]
fn files_a_file_with_a_new_name_is_no_copy_after_a_stop() {
    const NEW: &str = "f/d.outline";
    let mut red = Vec::new();
    let mut needless = 0;
    let orders = [&[0][..], &[LAST], &[0, LAST], &[LAST, 6, 6, 3, 5]];
    for (order, op) in orders
        .iter()
        .flat_map(|o| [(*o, Op::Delete), (*o, Op::Append)])
    {
        for go in 0..=30 {
            let mut files = Files::new(false, order);
            files.start();
            files.rest().expect("the start is at rest");
            files.step(Edit(A, op, 2));
            files.step(Rename(A, NEW));
            files.step(Go(go));
            let is_copy = |r: &FileRecord| {
                let cause = r.refusal.as_ref().map(|refusal| &refusal.cause);
                matches!(cause, Some(Cause::SecondFile { .. }))
            };
            let copy_saved = files.records.disk.files.iter().any(is_copy);
            files.step(Crash(0));
            let ended = rest_with_blocks(&mut files);
            let lines = files
                .store_view()
                .remove("p1")
                .map_or(0, |lines| lines.len());
            let goes = op == Op::Delete;
            let in_new = files
                .disk
                .text(NEW)
                .is_some_and(|t| words_in(t).contains("w3") != goes);
            let kept = files.seen().kept.len();
            needless += kept;
            let right = lines == if goes { 2 } else { 3 } && in_new && (goes || kept == 0);
            if copy_saved || !right || ended.is_err() {
                red.push((
                    format!("{order:?}, {op:?}, go {go}: copy saved {copy_saved}, {lines} lines, kept {kept}, in the new file {in_new}, {ended:?}"),
                    files.trace.join("\n    "),
                ));
            }
        }
    }
    println!("met {needless} kept copies of a renamed file with a deletion");
    for (head, _) in &red {
        println!("NEWNAMERED {head}");
    }
    assert!(
        red.is_empty(),
        "{} red, the first: {:#?}",
        red.len(),
        red.first()
    );
}

/// UNSEENNEWNAME1987: the deleted line of a renamed file stands nowhere else
/// after a stop, so one copy keeps it, also when Holon tells of it before the
/// take-in.
// Not drawn: one order of the calls is the input.
#[test]
fn files_the_deleted_line_of_a_renamed_file_has_one_told_copy_before_the_take_in() {
    let mut files = Files::new(false, &[LAST, 6, 6, 3, 5]);
    files.start();
    files.rest().expect("the start is at rest");
    files.step(Edit(A, Op::Delete, 2));
    files.step(Rename(A, "f/d.outline"));
    files.step(Crash(0));
    let ended = rest_with_blocks(&mut files);
    let trace = files.trace.join("\n    ");
    assert!(ended.is_ok(), "{ended:?}\n    {trace}");
    let told = files
        .trace
        .iter()
        .position(|line| line.contains("CAME Notice { about: File("));
    let told = told.expect("a copy is told");
    let taken_in = files.trace.iter().rposition(|line| line.contains("Apply "));
    assert!(
        Some(told) < taken_in,
        "the order does not meet the case\n    {trace}"
    );
    let seen = files.seen();
    let copies = Vec::from_iter(seen.kept.values().map(|text| words_in(text).contains("w3")));
    assert_eq!(copies, [true], "{trace}");
    let told = seen
        .notices
        .iter()
        .filter(|n| matches!(n.what, What::KeptCopy { .. }));
    assert_eq!(told.count(), 1, "{trace}");
}

/// `kinds_met`: how many kinds the order meets, before and after the take-in.
fn a_copy_beside_its_file_is_left(order: &[usize], kinds_met: usize) {
    const COPY: &str = "f/d.outline";
    let mut met = BTreeMap::new();
    let mut red = Vec::new();
    let mut with_page = [0; 2];
    let mut unread_copy = 0;
    for org in [false, true] {
        for copy in [CopyIs::Older, CopyIs::EditedLater] {
            for whole in [false, true] {
                for over in [None, Some(0), Some(6), Some(LAST)] {
                    for go in (0..=20).chain([LAST]) {
                        let case = format!(
                            "org {org}, {order:?}, {copy:?}, whole {whole}, over {over:?}, go {go}"
                        );
                        let mut files = Files::new(org, order);
                        files.start();
                        files.rest().expect("the start is at rest");
                        files.step(CopyFile(A, COPY));
                        let before = words_in(files.disk.text(A).unwrap());
                        match whole {
                            true => files.step(PutBlock(A, 1, BlockKind::Source)),
                            false => files.step(Edit(A, Op::Append, 0)),
                        }
                        let after = words_in(files.disk.text(A).unwrap());
                        let new = Vec::from_iter(after.difference(&before).cloned());
                        assert!(!new.is_empty(), "{case}");
                        if copy == CopyIs::EditedLater {
                            files.step(Edit(COPY, Op::Append, 1));
                        }
                        match go {
                            LAST => _ = files.rest(),
                            go => files.step(Go(go)),
                        }
                        let seen = files.seen();
                        let has = |text: &String| new.iter().all(|w| words_in(text).contains(w));
                        if !seen.known.get(A).is_some_and(has) {
                            continue;
                        }
                        // Without a look at the copy, a newer one is a new name
                        // of the file with an edit.
                        if !seen.known.contains_key(COPY) && copy == CopyIs::EditedLater {
                            unread_copy += 1;
                            continue;
                        }
                        let is_new = |l: &Line| new.iter().any(|w| words_in(&l.text).contains(w));
                        let stored = seen.store["p1"].iter().any(is_new);
                        files.step(DeleteFile(A));
                        if let Some(then) = over {
                            match then {
                                LAST => _ = rest_with_blocks(&mut files),
                                then => files.step(Go(then)),
                            }
                            files.step(Rename(B, COPY));
                        }
                        let ended = rest_with_blocks(&mut files);
                        *met.entry((copy, whole, over.is_some(), stored))
                            .or_insert(0) += 1;
                        let went = went_with_page(&files, "p1", &new);
                        with_page[usize::from(stored)] += usize::from(went);
                        let there = went || new.iter().all(|word| anywhere(&files, word));
                        if !there || ended.is_err() {
                            let trace = files.trace.join("\n    ");
                            red.push((
                                format!(
                                    "{case}, stored {stored}: {new:?} there {there}, {ended:?}"
                                ),
                                trace,
                            ));
                        }
                    }
                }
            }
        }
    }
    println!("met {met:?}, copy not read {unread_copy}, with the page {with_page:?}");
    for (head, _) in &red {
        println!("RED {head}");
    }
    let mut kinds: BTreeMap<_, &(String, String)> = BTreeMap::new();
    for case in &red {
        let kind = (case.0.split(", go").next(), case.0.contains("there false"));
        let shortest = kinds.entry(kind).or_insert(case);
        if case.1.len() < shortest.1.len() {
            *shortest = case;
        }
    }
    for (head, trace) in kinds.values().take(12) {
        println!("TRACE {head}\n    {trace}");
    }
    let lost = red
        .iter()
        .filter(|(head, _)| head.contains("there false"))
        .count();
    // The shortest trace of a lost word, else of another red.
    let first = red
        .iter()
        .min_by_key(|(head, trace)| (!head.contains("there false"), trace.len()));
    assert!(
        red.is_empty(),
        "{lost} lost, {} red, the shortest: {}",
        red.len(),
        first.map_or(String::new(), |(head, trace)| format!(
            "{head}\n    {trace}"
        ))
    );
    assert_eq!(met.len(), kinds_met, "{met:?}");
    assert!(with_page.iter().all(|n| *n > 0), "{with_page:?}");
}

/// The opposite cases: a line goes when the person deletes it in the only file
/// of the page, and a word goes when an older file comes to the path of the
/// page after the take-in (TAKENINTHENOLDER1987).
// Not drawn: all moments of one order are inputs.
#[test]
fn files_a_line_goes_when_its_page_has_a_new_name_or_an_older_file_at_its_path() {
    const COPY: &str = "f/d.outline";
    // Holon heard of the path of the new name before, or not.
    for heard in [false, true] {
        for go in (0..=20).chain([LAST]) {
            let mut files = Files::new(false, &[0]);
            files.start();
            files.rest().expect("the start is at rest");
            if heard {
                files.step(CopyFile(A, COPY));
                files.step(DeleteFile(COPY));
            }
            files.step(Edit(A, Op::Append, 0));
            match go {
                LAST => _ = files.rest(),
                go => files.step(Go(go)),
            }
            files.step(Rename(A, COPY));
            files.step(Edit(COPY, Op::Delete, 2));
            files.rest().expect("the end is right");
            let page = &files.store_view()["p1"];
            let l3 = page.iter().any(|l| l.id.as_deref() == Some("l3"));
            assert!(
                !l3 && page.iter().any(|l| l.text.contains("w7")),
                "{heard} {go}: {page:?}"
            );
        }
    }
    let mut files = Files::new(false, &[0]);
    files.start();
    files.rest().expect("the start is at rest");
    files.step(CopyFile(A, COPY));
    files.step(Edit(A, Op::Append, 0));
    files.rest().expect("a copy beside the file");
    assert!(anywhere(&files, "w7"));
    files.step(DeleteFile(A));
    files.step(Rename(COPY, A));
    files.rest().expect("an older file is a new event");
    assert!(!anywhere(&files, "w7"), "{:?}", files.store_view());
    // Another page went over the copy, and a person deletes the line with the
    // word.
    for go in (0..=20).chain([LAST]) {
        let mut files = Files::new(false, &[0]);
        files.start();
        files.rest().expect("the start is at rest");
        files.step(CopyFile(A, COPY));
        files.step(Edit(A, Op::Append, 2));
        files.rest().expect("a copy beside the file");
        assert!(anywhere(&files, "w7"), "{go}");
        files.step(Rename(B, COPY));
        match go {
            LAST => _ = files.rest(),
            go => files.step(Go(go)),
        }
        files.step(Edit(A, Op::Delete, 2));
        files.rest().expect("the end is right");
        assert!(!anywhere(&files, "w7"), "{go}: {:?}", files.store_view());
        assert!(files.store_view().contains_key("p1"), "{go}");
    }
}
