//! Two devices change the text of one block at the same time: one writes a
//! whole new value, the other deletes a part or writes a value of its own.
//! After the sync:
//! - each word that a person typed is in the text, complete and in order;
//! - a word that one device deleted and the other did not touch stays deleted;
//! - both devices hold the same text;
//! - a word written new keeps the mark of the word it replaced.
//!
//! The write sees two values, not the typing. A typed word that equals a word
//! of the old text can therefore be taken for it, and then goes away with it.
//! The oracle permits this for equal words only, and counts it.
//!
//! @pbt kind harness
//! @pbt covers loro-block-text-write — a whole-value write beside another
//! device's delete loses no typed word and brings back no deleted one

use std::cell::RefCell;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::ops::Range;
use std::sync::Arc;

use holon_api::BlockContent;
use holon_api::BlockEdges;
use holon_api::EntityRef;
use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::SystemClock;
use holon_core::cell::CellBacking;
use holon_loro::LoroBackend;
use holon_loro::LoroDocument;
use holon_loro::TREE_NAME;
use holon_loro::WriteOrigin;
use holon_loro::loro_backend::CONTENT_RAW;
use holon_loro::loro_text_cell_backing::LoroTextCellBacking;
use holon_loro::read_marks_from_text;
use loro::LoroText;
use proptest::prelude::*;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

const BLOCK: &str = "block:t";

/// Repeated letters, words inside one another, times, links, Chinese and
/// Japanese signs, a combining accent and a char outside the basic plane.
const WORDS: [&str; 20] = [
    "a",
    "the",
    "to",
    "cat",
    "cats",
    "at",
    "tea",
    "10:30",
    "11:30",
    "10:45",
    "https://a.org/x/y",
    "https://a.org/x/z",
    "[[Tom]]",
    "e\u{301}a",
    "𝔞b",
    "丁",
    "丂",
    "七",
    "か",
    "カ",
];
/// Words that no old text holds.
const FRESH: [&str; 8] = [
    "one", "zwei", "tres", "quatre", "fem", "kuusi", "sedam", "osem",
];

fn is_sign(word: &str) -> bool {
    word.chars().all(|c| c > '\u{2E80}' && c < '\u{10000}')
}

/// Signs stand beside their neighbour without a blank.
fn join(words: &[String], blank: &str) -> String {
    let mut out = String::new();
    for (i, word) in words.iter().enumerate() {
        if i > 0 && !is_sign(word) && !is_sign(&words[i - 1]) {
            out.push_str(blank);
        }
        out.push_str(word);
    }
    out
}

fn letters(text: &str) -> String {
    text.chars().filter(|c| !c.is_whitespace()).collect()
}

/// One step of a person who edits a text of words. `at` wraps around.
#[derive(Clone, Debug)]
enum Step {
    Insert { at: usize, word: String },
    Rewrite { at: usize, word: String },
    RewriteAll { words: Vec<String> },
    Remove { at: usize },
    TypeLetter { at: usize, pos: usize, letter: char },
    EraseLetter { at: usize, pos: usize },
}

/// The edited words, and for each the old word that the person left alone.
fn edited(base: &[String], steps: &[Step]) -> (Vec<String>, Vec<Option<usize>>) {
    let mut words: Vec<(String, Option<usize>)> =
        base.iter().cloned().zip((0..).map(Some)).collect();
    for step in steps {
        let len = words.len();
        match step {
            Step::Insert { at, word } => words.insert(at % (len + 1), (word.clone(), None)),
            Step::RewriteAll { words: all } => {
                words = all.iter().map(|word| (word.clone(), None)).collect()
            }
            _ if len == 0 => {}
            Step::Rewrite { at, word } => words[at % len] = (word.clone(), None),
            Step::Remove { at } => {
                words.remove(at % len);
            }
            Step::TypeLetter { at, pos, letter } => {
                let word = &words[at % len].0;
                if !is_sign(word) {
                    let mut chars: Vec<char> = word.chars().collect();
                    chars.insert(pos % (chars.len() + 1), *letter);
                    words[at % len] = (chars.into_iter().collect(), None);
                }
            }
            Step::EraseLetter { at, pos } => {
                let mut chars: Vec<char> = words[at % len].0.chars().collect();
                chars.remove(pos % chars.len());
                let left: String = chars.into_iter().collect();
                // An accent does not stand without its letter.
                let left = left.trim_start_matches('\u{301}').to_string();
                if left.is_empty() {
                    words.remove(at % len);
                } else {
                    words[at % len] = (left, None);
                }
            }
        }
    }
    words.into_iter().unzip()
}

/// What the other device does meanwhile.
#[derive(Clone, Debug)]
enum Other {
    /// Deletes a run of chars; it wraps around the text's length.
    Deletes {
        from: usize,
        len: usize,
    },
    Writes(Vec<String>),
}

#[derive(Clone, Copy, Debug)]
enum Writer {
    BlockText,
    TextCell,
}

const WRITERS: [Writer; 2] = [Writer::BlockText, Writer::TextCell];

#[derive(Clone, Debug)]
struct Case {
    writer: Writer,
    blank: &'static str,
    base: Vec<String>,
    other: Other,
    new: Vec<String>,
    /// For each word of `new`, the old word that the person left alone.
    left_alone: Vec<Option<usize>>,
}

struct Device {
    doc: Arc<LoroDocument>,
    backend: LoroBackend,
}

impl Device {
    fn new(peer: u64) -> Self {
        let doc = Arc::new(LoroDocument::new_with_peer_id("text".into(), Some(peer)).unwrap());
        Self {
            backend: LoroBackend::from_document(doc.clone(), Arc::new(SystemClock)),
            doc,
        }
    }

    fn import(&self, from: &Device) {
        self.doc
            .apply_update_with_origin(
                WriteOrigin::SyncImport,
                &from.doc.export_snapshot().unwrap(),
            )
            .unwrap();
    }

    fn loro_text(&self) -> LoroText {
        self.doc
            .with_read(|doc| {
                let tree = doc.get_tree(TREE_NAME);
                let node = tree.roots()[0];
                Ok(tree.get_meta(node)?.ensure_mergeable_text(CONTENT_RAW)?)
            })
            .unwrap()
    }

    fn text(&self) -> String {
        self.loro_text().to_string()
    }

    async fn write(&self, writer: Writer, new: &str) {
        match writer {
            Writer::BlockText => self.backend.update_block_text(BLOCK, new).await.unwrap(),
            Writer::TextCell => LoroTextCellBacking::new(self.doc.doc(), self.loro_text())
                .unwrap()
                .apply_replace(new.to_string())
                .await
                .unwrap(),
        }
        assert_eq!(self.text(), new, "the written value");
    }
}

/// The writing device and the other one, both holding a block with `base`.
async fn devices(base: &str) -> [Device; 2] {
    let devices = [Device::new(2), Device::new(1)];
    devices[0]
        .backend
        .create_block_with_properties(
            EntityUri::no_parent(),
            BlockContent::text(base),
            Some(EntityUri::block("t")),
            &HashMap::new(),
            &BlockEdges::default(),
        )
        .await
        .unwrap();
    devices[1].import(&devices[0]);
    assert_eq!(devices[1].text(), base);
    devices
}

fn sync(devices: &[Device; 2]) -> Result<String, String> {
    devices[0].import(&devices[1]);
    devices[1].import(&devices[0]);
    let (a, b) = (devices[0].text(), devices[1].text());
    if a == b {
        Ok(a)
    } else {
        Err(format!("the devices differ: {a:?} and {b:?}"))
    }
}

fn block_on<T>(run: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(run)
}

/// Every longest way to match equal words of `old` and `new` in order: for
/// each new word, the old word it is.
fn matchings(old: &[String], new: &[String]) -> BTreeSet<Vec<Option<usize>>> {
    fn extend(
        old: &[String],
        new: &[String],
        from: usize,
        done: &mut Vec<Option<usize>>,
        out: &mut Vec<Vec<Option<usize>>>,
    ) {
        let Some(word) = new.get(done.len()) else {
            out.push(done.clone());
            return;
        };
        for i in from..=old.len() {
            let (found, next) = match old.get(i) {
                Some(w) if w == word => (Some(i), i + 1),
                Some(_) => continue,
                None => (None, from),
            };
            done.push(found);
            extend(old, new, next, done, out);
            done.pop();
        }
    }
    let mut all = Vec::new();
    extend(old, new, 0, &mut Vec::new(), &mut all);
    let kept = |m: &Vec<Option<usize>>| m.iter().flatten().count();
    let most = all.iter().map(kept).max().unwrap();
    all.into_iter().filter(|m| kept(m) == most).collect()
}

#[derive(Debug, Default)]
struct Drawn {
    deleted_word_stays_deleted: usize,
    typed_word_beside_delete: usize,
    /// The write took a word for another, equal one.
    equal_word_taken_for_another: usize,
    both_write: usize,
    both_type_in_one_place: usize,
}

fn run(case: &Case, drawn: &mut Drawn) -> Result<(), String> {
    let base = join(&case.base, case.blank);
    let new = join(&case.new, case.blank);
    let merged = block_on(async {
        let devices = devices(&base).await;
        match &case.other {
            Other::Deletes { .. } => {
                let gone = deleted(case, &base);
                if !gone.is_empty() {
                    devices[1]
                        .backend
                        .delete_text(BLOCK, gone.start, gone.len())
                        .await
                        .unwrap();
                }
            }
            Other::Writes(words) => {
                devices[1]
                    .write(case.writer, &join(words, case.blank))
                    .await
            }
        }
        devices[0].write(case.writer, &new).await;
        sync(&devices)
    })?;
    match &case.other {
        Other::Deletes { .. } => check_delete(case, &base, &merged, drawn),
        Other::Writes(words) => check_two_writes(case, words, &merged, drawn),
    }
}

fn deleted(case: &Case, base: &str) -> Range<usize> {
    let Other::Deletes { from, len } = case.other else {
        panic!("the other device does not delete");
    };
    let chars = base.chars().count();
    let from = from % chars.max(1);
    from..(from + len).min(chars)
}

fn check_delete(case: &Case, base: &str, merged: &str, drawn: &mut Drawn) -> Result<(), String> {
    let gone = deleted(case, base);
    let mut at = 0;
    let left: Vec<String> = case
        .base
        .iter()
        .map(|word| {
            let start = at
                + base
                    .chars()
                    .skip(at)
                    .take_while(|c| c.is_whitespace())
                    .count();
            at = start + word.chars().count();
            (start..at)
                .zip(word.chars())
                .filter(|(i, _)| !gone.contains(i))
                .map(|(_, c)| c)
                .collect()
        })
        .collect();
    let all = matchings(&case.base, &case.new);
    let new = join(&case.new, case.blank);
    if all.iter().all(|m| m.iter().all(Option::is_none)) && merged != new {
        return Err(format!(
            "merged to {merged:?}, all of it was typed: {new:?}"
        ));
    }
    let merged = letters(merged);
    let of = |matching: &Vec<Option<usize>>| -> String {
        let word = |(j, i): (usize, &Option<usize>)| match i {
            Some(i) => left[*i].as_str(),
            None => case.new[j].as_str(),
        };
        matching.iter().enumerate().map(word).collect()
    };
    if !all.iter().any(|m| of(m) == merged) {
        return Err(format!(
            "merged to {merged:?}, permitted: {:?}",
            all.iter().map(of).collect::<BTreeSet<_>>()
        ));
    }
    let hit = |i: usize| left[i] != case.base[i];
    drawn.deleted_word_stays_deleted +=
        usize::from(case.left_alone.iter().flatten().any(|&i| hit(i)));
    drawn.typed_word_beside_delete +=
        usize::from(!gone.is_empty() && case.left_alone.iter().any(Option::is_none));
    drawn.equal_word_taken_for_another += usize::from(of(&case.left_alone) != merged);
    Ok(())
}

fn check_two_writes(
    case: &Case,
    other: &[String],
    merged: &str,
    drawn: &mut Drawn,
) -> Result<(), String> {
    let merged = letters(merged);
    let sorted = |text: String| {
        let mut chars: Vec<char> = text.chars().collect();
        chars.sort();
        chars
    };
    let fits = |mine: &Vec<Option<usize>>, theirs: &Vec<Option<usize>>| {
        let typed = |words: &[String], m: &Vec<Option<usize>>| -> Vec<String> {
            let new = words.iter().zip(m).filter(|(_, i)| i.is_none());
            new.map(|(word, _)| word.clone()).collect()
        };
        let both = [typed(&case.new, mine), typed(other, theirs)];
        let in_order = both.iter().all(|words| {
            let mut rest = merged.as_str();
            words.iter().all(|word| {
                let found = rest.find(word.as_str());
                rest = found.map_or(rest, |at| &rest[at + word.len()..]);
                found.is_some()
            })
        });
        let kept = (0..case.base.len()).filter(|i| mine.contains(&Some(*i)));
        let kept = kept.filter(|i| theirs.contains(&Some(*i)));
        let kept: String = kept.map(|i| case.base[i].as_str()).collect();
        in_order && sorted(kept + &*both.concat().concat()) == sorted(merged.clone())
    };
    let (mine, theirs) = (
        matchings(&case.base, &case.new),
        matchings(&case.base, other),
    );
    if !mine.iter().any(|m| theirs.iter().any(|t| fits(m, t))) {
        return Err(format!(
            "merged to {merged:?}: a word of one device is lost, mixed or back"
        ));
    }
    drawn.both_write += 1;
    let one_place = (0..case.base.len().min(case.new.len()).min(other.len())).any(|i| {
        case.new[i] != case.base[i] && other[i] != case.base[i] && case.new[i] != other[i]
    });
    drawn.both_type_in_one_place += usize::from(one_place);
    Ok(())
}

fn cut(text: &str) -> Vec<String> {
    if text.contains(' ') || text.is_ascii() || text.contains('\u{301}') || text.contains('\u{300}')
    {
        text.split(' ').map(str::to_string).collect()
    } else {
        text.chars().map(String::from).collect()
    }
}

/// Old text, what the other device does, the new value.
fn examples() -> Vec<(&'static str, Other, &'static str)> {
    let deletes = |from, len| Other::Deletes { from, len };
    let writes = |text| Other::Writes(cut(text));
    vec![
        ("ab", deletes(1, 1), "cbd"),
        ("丁丂", deletes(1, 1), "七丂丄"),
        ("e\u{301}a", deletes(2, 1), "e\u{300}ab"),
        ("xyz", deletes(1, 1), "wyz"),
        (
            "Ask Tom about the invoice",
            deletes(0, 25),
            "Book flights to Lisbon for March",
        ),
        ("明日九時に会議", deletes(4, 1), "明日十時に会議"),
        ("明日九時に会議", writes("明日九時に電話"), "今日九時に会議"),
        (
            "see https://a.org/x/y now",
            writes("see https://b.org/x/y now"),
            "see https://a.org/x/z now",
        ),
        (
            "see https://a.org/x/y now",
            deletes(4, 17),
            "see https://a.org/x/z now",
        ),
        ("at 10:30 in", writes("at 11:30 in"), "at 10:45 in"),
        ("the cat the cat", deletes(4, 3), "the cats the cat"),
        ("say hello now", deletes(4, 5), "say yellow now"),
    ]
}

#[test]
fn every_explicit_text_write_keeps_typed_and_deleted_words() {
    let mut wrong = Vec::new();
    for (base, other, new) in examples() {
        for writer in WRITERS {
            let case = Case {
                writer,
                blank: " ",
                left_alone: matchings(&cut(base), &cut(new)).pop_first().unwrap(),
                base: cut(base),
                other: other.clone(),
                new: cut(new),
            };
            if let Err(found) = run(&case, &mut Drawn::default()) {
                wrong.push(format!("{case:?}: {found}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

fn word() -> impl Strategy<Value = String> {
    prop_oneof![
        3 => prop::sample::select(&WORDS[..]),
        1 => prop::sample::select(&FRESH[..]),
    ]
    .prop_map(str::to_string)
}

fn step() -> impl Strategy<Value = Step> {
    let letter = prop::sample::select(vec!['a', 't', 'e', '1', '0', '/']);
    prop_oneof![
        2 => (0..8usize, word()).prop_map(|(at, word)| Step::Insert { at, word }),
        3 => (0..8usize, word()).prop_map(|(at, word)| Step::Rewrite { at, word }),
        1 => prop::collection::vec(word(), 0..6).prop_map(|words| Step::RewriteAll { words }),
        1 => (0..8usize).prop_map(|at| Step::Remove { at }),
        3 => (0..8usize, 0..20usize, letter)
            .prop_map(|(at, pos, letter)| Step::TypeLetter { at, pos, letter }),
        2 => (0..8usize, 0..20usize).prop_map(|(at, pos)| Step::EraseLetter { at, pos }),
    ]
}

fn case() -> impl Strategy<Value = Case> {
    let steps = || prop::collection::vec(step(), 1..4);
    let other = prop_oneof![
        2 => (0..40usize, 0..40usize).prop_map(|(from, len)| (Some((from, len)), vec![])),
        1 => steps().prop_map(|steps| (None, steps)),
    ];
    (
        prop::sample::select(&WRITERS[..]),
        prop::sample::select(vec![" ", "  ", "\n"]),
        prop::collection::vec(prop::sample::select(&WORDS[..]), 0..6),
        other,
        steps(),
    )
        .prop_map(|(writer, blank, base, (delete, theirs), mine)| {
            let base: Vec<String> = base.into_iter().map(str::to_string).collect();
            let (new, left_alone) = edited(&base, &mine);
            Case {
                writer,
                blank,
                other: match delete {
                    Some((from, len)) => Other::Deletes { from, len },
                    None => Other::Writes(edited(&base, &theirs).0),
                },
                new,
                left_alone,
                base,
            }
        })
}

#[test]
fn a_text_write_keeps_typed_and_deleted_words() {
    let total = RefCell::new(Drawn::default());
    let outcome = TestRunner::new(ProptestConfig {
        failure_persistence: None,
        ..ProptestConfig::with_cases(1000)
    })
    .run(&case(), |case| {
        run(&case, &mut total.borrow_mut()).map_err(TestCaseError::fail)
    });
    let drawn = total.into_inner();
    println!("{drawn:?}");
    outcome.unwrap_or_else(|e| panic!("{e}"));
    assert!(
        [
            drawn.deleted_word_stays_deleted,
            drawn.typed_word_beside_delete,
            drawn.equal_word_taken_for_another,
            drawn.both_write,
            drawn.both_type_in_one_place,
        ]
        .iter()
        .all(|&n| n > 0),
        "a shape was never drawn"
    );
}

/// A mark over a run of words, set before the write or by the other device at
/// the same time.
#[derive(Clone, Debug)]
struct Marked {
    link: bool,
    other_sets_it: bool,
    words: Range<usize>,
}

impl Marked {
    fn mark(&self) -> InlineMark {
        if self.link {
            InlineMark::Link {
                target: EntityRef::External {
                    url: "https://a.org".into(),
                },
                label: "a".into(),
            }
        } else {
            InlineMark::Bold
        }
    }
}

/// Some words of a text are rewritten in place, and new words follow the last
/// of them. Two marks of one kind do not touch each other.
#[derive(Clone, Debug)]
struct MarkCase {
    writer: Writer,
    marks: Vec<Marked>,
    base: Vec<String>,
    rewritten: Vec<usize>,
    added: usize,
}

/// The chars that `words` of a text joined by one blank cover.
fn covered(text: &[String], words: &Range<usize>) -> Range<usize> {
    let start = |i: usize| -> usize { text[..i].iter().map(|w| w.chars().count() + 1).sum() };
    start(words.start)..start(words.end) - 1
}

fn run_mark(case: &MarkCase) -> Result<(), String> {
    let mut new = case.base.clone();
    let mut fresh = FRESH.iter().map(|word| word.to_string());
    for &i in &case.rewritten {
        new[i] = fresh.next().unwrap();
    }
    // The added words belong to the last rewritten word, and so to its mark.
    let last = *case.rewritten.last().unwrap();
    new.splice(last + 1..last + 1, fresh.take(case.added));
    let moved = |i: usize| if i > last { i + case.added } else { i };
    let (merged, marks) = block_on(async {
        let devices = devices(&case.base.join(" ")).await;
        for marked in &case.marks {
            devices[usize::from(marked.other_sets_it)]
                .backend
                .apply_inline_mark(BLOCK, covered(&case.base, &marked.words), &marked.mark())
                .await
                .unwrap();
        }
        devices[0].write(case.writer, &new.join(" ")).await;
        let merged = sync(&devices)?;
        Ok::<_, String>((merged, read_marks_from_text(&devices[1].loro_text())))
    })?;
    if merged != new.join(" ") {
        return Err(format!("merged to {merged:?}"));
    }
    for marked in &case.marks {
        let mark = marked.mark();
        let words = moved(marked.words.start)..moved(marked.words.end);
        let expected = covered(&new, &words);
        // The blank before a word is written new too, and Loro can put it
        // inside a mark that the other device starts at that word.
        let from_blank = expected.start.saturating_sub(1)..expected.end;
        let fits = marks.iter().any(|m| {
            let range = m.start..m.end;
            m.mark == mark && (range == expected || marked.other_sets_it && range == from_blank)
        });
        if !fits {
            return Err(format!(
                "marks {marks:?} of {merged:?}, expected {mark:?} at {expected:?}"
            ));
        }
    }
    if marks.len() != case.marks.len() {
        return Err(format!(
            "marks {marks:?} of {merged:?}: one is cut or doubled"
        ));
    }
    Ok(())
}

fn marked(len: usize) -> impl Strategy<Value = Marked> {
    (any::<bool>(), any::<bool>(), 0..len, 0..len).prop_map(|(link, other_sets_it, a, b)| Marked {
        link,
        other_sets_it,
        words: a.min(b)..a.max(b) + 1,
    })
}

fn mark_case() -> impl Strategy<Value = MarkCase> {
    (2..5usize).prop_flat_map(|len| {
        // A mark over a word of one letter is outside the property: that
        // letter is all there is to write beside.
        let long = WORDS.iter().filter(|w| w.chars().count() > 1);
        let long: Vec<&str> = long.copied().collect();
        (
            prop::sample::select(&WRITERS[..]),
            prop::collection::vec(marked(len), 1..3),
            prop::sample::subsequence(long, len).prop_shuffle(),
            prop::sample::subsequence((0..len).collect::<Vec<_>>(), 1..=len),
            0..3usize,
        )
            .prop_map(|(writer, marks, base, rewritten, added)| MarkCase {
                writer,
                marks,
                base: base.into_iter().map(str::to_string).collect(),
                rewritten,
                added,
            })
            .prop_filter("two marks of one kind touch", |case| {
                let [a, b] = &case.marks[..] else { return true };
                a.link != b.link || a.words.end < b.words.start || b.words.end < a.words.start
            })
    })
}

#[test]
fn a_word_written_new_keeps_the_mark_of_the_old_one() {
    let shapes: [(Range<usize>, Vec<usize>, usize); 9] = [
        (1..2, vec![1], 0),
        (2..3, vec![1, 2], 0),
        (1..2, vec![1, 2], 0),
        (1..3, vec![1, 2], 0),
        (0..3, vec![0, 1, 2], 0),
        (0..1, vec![1], 0),
        (1..2, vec![1, 2], 1),
        (2..3, vec![1, 2], 1),
        (1..3, vec![1, 2], 1),
    ];
    let mut wrong = Vec::new();
    for (marked, rewritten, added) in shapes {
        for bits in 0..8 {
            let case = MarkCase {
                writer: WRITERS[bits & 1],
                marks: vec![Marked {
                    link: bits & 2 != 0,
                    other_sets_it: bits & 4 != 0,
                    words: marked.clone(),
                }],
                base: cut("cat tea cats"),
                rewritten: rewritten.clone(),
                added,
            };
            if let Err(found) = run_mark(&case) {
                wrong.push(format!("{case:?}: {found}"));
            }
        }
    }
    // Two marks, each on its own rewritten word.
    for added in [0, 1] {
        for bits in 0..16 {
            let on = |word: usize, link: bool, other_sets_it: bool| Marked {
                link,
                other_sets_it,
                words: word..word + 1,
            };
            let link = bits & 2 != 0;
            let case = MarkCase {
                writer: WRITERS[bits & 1],
                marks: vec![on(1, link, bits & 4 != 0), on(2, !link, bits & 8 != 0)],
                base: cut("cat tea cats"),
                rewritten: vec![1, 2],
                added,
            };
            if let Err(found) = run_mark(&case) {
                wrong.push(format!("{case:?}: {found}"));
            }
        }
    }
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    proptest!(ProptestConfig { failure_persistence: None, ..ProptestConfig::with_cases(400) },
        |(case in mark_case())| run_mark(&case).map_err(TestCaseError::fail)?);
}

/// Two long runs of words are turned around, and the words between them stay.
/// The other device deletes one of these and the first word of the text.
/// Fixed: only the length decides if the write still finds the words between.
#[test]
fn a_text_with_too_many_changes_to_compare_is_written_right_but_coarser() {
    for (run_len, found) in [(100, true), (1500, false)] {
        for writer in WRITERS {
            let run_of = |name: &str| -> Vec<String> {
                (0..run_len).map(|i| format!("{name}{i}")).collect()
            };
            let turned = |mut run: Vec<String>| {
                run.reverse();
                run
            };
            let text = |a: Vec<String>, b: Vec<String>| {
                [
                    "first ",
                    &a.join(" "),
                    " stay gone stay ",
                    &b.join(" "),
                    " last",
                ]
                .concat()
            };
            let base = text(run_of("a"), run_of("b"));
            let new = text(turned(run_of("a")), turned(run_of("b")));
            let merged = block_on(async {
                let devices = devices(&base).await;
                for word in ["gone", "first"] {
                    let at = base.find(word).unwrap();
                    let other = &devices[1].backend;
                    other.delete_text(BLOCK, at, word.len()).await.unwrap();
                }
                devices[0].write(writer, &new).await;
                sync(&devices)
            })
            .unwrap();
            let mut expected = new.replace("first", "");
            if found {
                expected = expected.replace("gone", "");
            }
            assert_eq!(letters(&merged), letters(&expected), "{run_len} {writer:?}");
        }
    }
}
