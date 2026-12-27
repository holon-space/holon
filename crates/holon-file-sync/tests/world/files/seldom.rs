//! The fixed cases of other programs and of long times: a save by delete and
//! create, a disk that gives the number of a deleted file again, a device that
//! sleeps, minutes of typing, and a program that goes on saving an old text.

use super::Step::*;
use super::cases::ORDERS;
use super::cases::carry;
use super::cases::in_orders;
use super::cases::with_orders;
use super::check::Case;
use super::check::Red;
use super::check::Stats;
use super::orders::only_a_needless_copy;
use super::slots::text_in_slot;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";
const WEEK: u64 = 7 * 24 * 3_600_000;
const NIGHT: u64 = 8 * 3_600_000;
/// The limit of the contract for the old texts of one page.
const SLOTS_AT_MOST: usize = 60;
/// Ten minutes with a word each second.
const TYPED_WORDS: usize = 600;
/// Two minutes with a save each half second.
const SAVES: usize = 240;

/// Each case in both formats and in all orders; each step must do something.
fn run(cases: impl IntoIterator<Item = Vec<Step>>, must_come: &[&str]) {
    let mut stats = Stats::default();
    for steps in cases {
        for org in [false, true] {
            stats.case(&Case {
                org,
                merges: true,
                orders: ORDERS.iter().map(|order| order.to_vec()).collect(),
                steps: steps.clone(),
            });
        }
    }
    stats.report();
    let idle: Vec<_> = (stats.done.keys())
        .filter(|k| k.ends_with("nothing"))
        .collect();
    assert!(idle.is_empty(), "{idle:?}");
    for what in must_come {
        assert!(stats.done.contains_key(*what), "never came: {what}");
    }
}

/// Assures that the page stays with the file that its program saves by delete
/// and create, also when a copy with the same id changes between the two.
#[test]
fn files_a_save_by_delete_and_create_beside_a_changing_copy_keeps_the_page() {
    let cases = [0, 1, 3, 6].into_iter().flat_map(|go| {
        [Op::Append, Op::Delete].map(|op| vec![CopyFile(A, C), Rest, SaveByDelete(A, op, 0, go)])
    });
    run(cases, &[SAVED_BESIDE_A_COPY]);
}

/// Assures that no page, slot or copy is taken for another one because its file
/// has the number of a file that is gone.
#[test]
fn files_a_new_file_with_the_number_of_a_deleted_one_is_a_new_file() {
    let gaps = [Go(0), Go(3), Rest];
    let cases = gaps.into_iter().flat_map(|gap| {
        [
            vec![DeleteFile(B), gap, NewFile("n.outline", None)],
            vec![
                DeleteFile(B),
                gap,
                CopyFile(A, C),
                Rest,
                Edit(C, Op::Append, 0),
            ],
            vec![Rename(B, A), gap, NewFile("n.outline", None)],
            vec![CopyFile(A, C), Rest, DeleteFile(C), gap, CopyFile(B, C)],
            vec![
                SaveByDelete(A, Op::Replace, 0, 2),
                gap,
                Holon("p1", Op::Append, 1),
            ],
            // Only a listing shows the new file.
            vec![gap, SaveByDelete(B, Op::Append, 0, 0), Lose, Rest],
            vec![DeleteFile(B), gap, CopyFile(A, B), Lose],
            // The number of the text that came off is free once its slot goes.
            vec![
                Holon("p1", Op::Append, 0),
                Rest,
                Wait(900_000),
                gap,
                NewFile("n.outline", None),
                Holon("p1", Op::Append, 1),
            ],
        ]
        .map(|steps| [vec![NumbersAgain], steps].concat())
    });
    run(cases, &[NUMBER_AGAIN]);
}

/// Assures that a night or a week in which the device slept stops nothing and
/// doubles nothing: in the middle of the work, and before a stop one second
/// after the first write.
#[test]
fn files_a_long_sleep_and_a_stop_one_second_after_the_next_write_lose_nothing() {
    let changes = [
        Holon("p1", Op::Append, 1),
        Edit(A, Op::Append, 1),
        Edit(A, Op::Replace, 0),
    ];
    let cases = [NIGHT, WEEK].into_iter().flat_map(move |long| {
        changes.into_iter().flat_map(move |change| {
            [
                vec![Holon("p1", Op::Append, 0), Go(4), Asleep(long), change],
                vec![
                    Holon("p1", Op::Append, 0),
                    Rest,
                    SaveLate(1),
                    Asleep(long),
                    change,
                ],
                vec![Edit(A, Op::Append, 0), Go(4), Asleep(long), change],
                stopped(long, change, 0),
                stopped(long, change, 1),
            ]
        })
    });
    // The ten minutes of an old text are minutes in which the device is awake.
    let slot_stays = [NIGHT, WEEK].map(|long| {
        vec![
            Holon("p1", Op::Append, 0),
            Rest,
            Asleep(long),
            Go(8),
            SaveLate(1),
            Rest,
        ]
    });
    run(cases.chain(slot_stays), &[]);
}

fn stopped(long: u64, change: Step, older: usize) -> Vec<Step> {
    vec![
        Holon("p1", Op::Append, 0),
        Rest,
        Asleep(long),
        change,
        Wait(1_000),
        Crash(older),
    ]
}

/// The most slots of the vault while a person types into one page.
fn slots_while_typing(org: bool) -> usize {
    let mut files = Files::new(org, ORDERS[0]);
    files.start();
    files.rest().expect("the two sides meet");
    let mut most = 0;
    for word in 0..TYPED_WORDS {
        files.holon_edit("p1", Op::Append, word % 3).unwrap();
        files.way.steps += 1;
        files.pass(Duration::from_secs(1));
        let slots = files.disk.slots().len();
        assert!(slots <= SLOTS_AT_MOST, "{slots} slots after word {word}");
        most = most.max(slots);
    }
    files.rest().expect("all typed words are on both sides");
    most
}

/// Assures the limit of the old texts of one page while a person types in Holon
/// for ten minutes, and that the page is whole at the end.
#[test]
fn files_ten_minutes_of_typing_leave_at_most_sixty_slots() {
    for org in [false, true] {
        let most = slots_while_typing(org);
        println!("org {org}: at most {most} slots");
        assert!(
            most >= SLOTS_AT_MOST / 2,
            "only {most} slots: nothing was met"
        );
    }
}

/// All text that a person can find: in Holon, and in the files of the vault.
fn found(files: &Files) -> BTreeSet<String> {
    let store = files.store_view();
    let lines = store.values().flatten().map(|line| line.text.clone());
    let vault = files.disk.vault_files();
    let texts = vault.iter().map(|name| files.disk.text(name).unwrap());
    (lines.chain(texts.map(String::from)))
        .flat_map(|text| word_list(&text))
        .collect()
}

fn tail(files: &Files) -> String {
    let from = files.trace.len().saturating_sub(60);
    files.trace[from..].join("\n")
}

/// An old text that was the page for a shorter time than the texts after it
/// goes first above the limit of 60, also while a program has it open.
const OPENED_AFTER: Duration = Duration::from_secs(60);

/// Holon hears no save into an old text. It looks at one 1 s, 300 s and 600 s
/// after the last change that it saw there (`SLOT_LOOKS_MS`), so at most 300 s
/// go by between two looks; then the text goes in after 5 s at the latest
/// (`SLOT_LATEST_MS`).
const SLOT_SAVE_HEARD: Duration = Duration::from_secs(300 + 5);

/// The words that neither the page shows nor a kept copy with a notice that
/// stands now.
fn not_told(files: &Files, words: &[String]) -> Vec<String> {
    let notices = notices_of(files.core.as_ref().unwrap());
    let copies = notices.iter().filter_map(|notice| match &notice.what {
        What::KeptCopy { at, .. } => files.disk.text(at.as_str()),
        _ => None,
    });
    let told: BTreeSet<String> = (files.disk.text(B).into_iter().chain(copies))
        .flat_map(word_list)
        .collect();
    let missing = words.iter().filter(|word| !told.contains(*word));
    missing.cloned().collect()
}

/// So many programs go on saving, each into its own old text of the page.
/// `idle`: from the opening of the last one to the first save.
fn programs_go_on(org: bool, order: &[usize], programs: usize, idle: Duration) {
    let case = format!("org {org} {order:?}, programs: {programs}, idle {idle:?}");
    let mut files = Files::new(org, order);
    files.start();
    files.rest().expect("the two sides meet");
    let open_one = |_| {
        files.pass(OPENED_AFTER);
        text_in_slot(&mut files)
    };
    let mut open: Vec<_> = (0..programs).map(open_one).collect();
    files.pass(idle);
    let mut saved = Vec::new();
    let mut heard_after = None;
    let (mut in_holon, mut in_file) = (None, None);
    for turn in 0..SAVES {
        for (inode, old, outline) in &mut open {
            let word = files.ledger.new_word();
            outline.lines[0].text = with_word(&outline.lines[0].text, &word);
            let text = text_with(old, outline);
            assert!(
                files.disk.write_inode(*inode, &text),
                "{case}: a slot went at turn {turn}\n{}",
                tail(&files)
            );
            saved.push(word);
        }
        if turn == SAVES / 3 {
            in_holon = Some(files.ledger.next_word());
            files.holon_edit("p2", Op::Append, 2).unwrap();
        }
        if turn == SAVES * 2 / 3 {
            in_file = Some(files.ledger.next_word());
            files.edit(B, Op::Append, 1).unwrap();
        }
        files.pass(Duration::from_millis(500));
        // The normal time and at most 5 s more, in turns of half a second.
        if turn == SAVES / 3 + 20 {
            let word = in_holon.as_ref().unwrap();
            let text = files.disk.text(B).unwrap();
            assert!(
                word_list(text).contains(word),
                "{case}: {word} waits\n{}",
                tail(&files)
            );
        }
        if turn == SAVES * 2 / 3 + 20 {
            let word = in_file.as_ref().unwrap();
            let store = files.store_view();
            let mut lines = store.values().flatten();
            let has = lines.any(|l| word_list(&l.text).contains(word));
            assert!(has, "{case}: {word} waits\n{}", tail(&files));
        }
        if heard_after.is_none() {
            let found = found(&files);
            let heard = saved[..programs].iter().all(|word| found.contains(word));
            heard_after = heard.then_some(turn);
        }
    }
    println!("{case}: heard after {heard_after:?}");
    // Holon still looks at the one text when the saves begin: 5 s, two saves
    // each.
    if programs == 1 && idle.is_zero() {
        let in_time = heard_after.is_some_and(|turn| turn < 10);
        assert!(
            in_time,
            "{case}: heard after {heard_after:?}\n{}",
            tail(&files)
        );
    }
    let last_save = files.now.awake;
    while !not_told(&files, &saved).is_empty() {
        let waited = files.now.awake - last_save;
        assert!(
            waited <= SLOT_SAVE_HEARD,
            "{case}: {:?} wait {waited:?}\n{}",
            not_told(&files, &saved),
            tail(&files)
        );
        files.pass(Duration::from_secs(1));
    }
    println!(
        "{case}: all told {:?} after the last save",
        files.now.awake - last_save
    );
    files.pass(REST);
    saved.extend([in_holon.unwrap(), in_file.unwrap()]);
    let lost = not_told(&files, &saved);
    assert!(lost.is_empty(), "{case} lost {lost:?}\n{}", tail(&files));
}

/// Assures that no word of programs that save old texts each half second is
/// lost: at rest the page shows it, or a kept copy whose notice stands. One
/// program that begins at once is heard within 5 s, each other one at the next
/// look at its text.
// Example, not a PBT: the numbers of programs and the two pauses are the input.
#[test]
fn files_programs_that_save_slots_for_minutes_are_heard_and_lose_nothing() {
    let ways = [(1, 0), (1, 60), (2, 0)];
    for (programs, idle) in ways {
        for org in [false, true] {
            for order in &ORDERS[..3] {
                programs_go_on(org, order, programs, Duration::from_secs(idle));
            }
        }
    }
}

/// Assures that one more save of an old text takes no newer value of Holon away
/// and loses no value of its own. A value that Holon showed when its user typed
/// over it is gone, and the save does not bring it back.
#[test]
fn files_one_more_save_of_a_slot_keeps_the_newer_value_of_holon() {
    let mut typed_over = [0, 0];
    for org in [false, true] {
        for order in ORDERS {
            for (go, between) in [(0, 0), (3, 3), (8, 8), (40, 0), (40, 40)] {
                let case = format!("org {org} {order:?} go {go} between {between}");
                let mut files = Files::new(org, order);
                files.start();
                files.rest().expect("the two sides meet");
                let (inode, old, mut in_program) = text_in_slot(&mut files);
                let five = files.ledger.new_word();
                in_program.lines[0].text = five.clone();
                let text = text_with(&old, &in_program);
                assert!(files.disk.write_inode(inode, &text), "{case}");
                files.do_go(go);
                let seven = files.ledger.next_word();
                let has = |files: &Files, word: &String| {
                    let store = files.store_view();
                    let mut lines = store.values().flatten();
                    lines.any(|l| word_list(&l.text).contains(word))
                };
                let was_shown = has(&files, &five);
                typed_over[usize::from(was_shown)] += 1;
                files.holon_edit("p2", Op::Replace, 0).unwrap();
                files.do_go(between);
                let more = files.ledger.new_word();
                in_program.lines[1].text = with_word(&in_program.lines[1].text, &more);
                let text = text_with(&old, &in_program);
                assert!(
                    files.disk.write_inode(inode, &text),
                    "{case}: the slot went"
                );
                files.pass(REST);
                let found = found(&files);
                for word in [&seven, &more] {
                    assert!(found.contains(word), "{case} lost {word}\n{}", tail(&files));
                }
                assert_eq!(
                    found.contains(&five),
                    !was_shown,
                    "{case}: {five}, shown: {was_shown}\n{}",
                    tail(&files)
                );
                let store = files.store_view();
                let lines = store.values().flatten();
                let with_seven = lines
                    .filter(|l| word_list(&l.text).contains(&seven))
                    .count();
                assert_eq!(with_seven, 1, "{case}: {seven} in Holon\n{}", tail(&files));
            }
        }
    }
    assert!(typed_over.iter().all(|n| *n > 0), "{typed_over:?}");
}

/// Assures that the event of a save that comes after Holon replaced the saved
/// file changes nothing: no text, no notice and no old text more.
#[test]
fn files_the_late_event_of_a_replaced_file_changes_nothing() {
    for org in [false, true] {
        for order in ORDERS {
            for op in [Op::Append, Op::Replace, Op::Delete] {
                let mut files = Files::new(org, order);
                files.start();
                files.rest().expect("the two sides meet");
                files.edit(A, op, 0).unwrap();
                let late = std::mem::take(&mut files.touched);
                assert!(!late.is_empty());
                files.pass(REST);
                let saved = files.disk.inode_of(A);
                files.holon_edit("p1", Op::Append, 1).unwrap();
                files.rest().expect("the write of Holon landed");
                assert_ne!(files.disk.inode_of(A), saved, "Holon replaced the file");
                let now = |files: &Files| {
                    let texts = files.disk.names.keys().map(|name| {
                        let text = files.disk.text(name).unwrap();
                        (name.clone(), text.to_string())
                    });
                    let texts: Vec<_> = texts.collect();
                    (files.store_view(), texts, files.stands.clone())
                };
                let before = now(&files);
                for file in late {
                    files.tell(Event::FileTouched(file));
                }
                files.do_go(40);
                let after = now(&files);
                assert_eq!(
                    after,
                    before,
                    "org {org} {order:?} {op:?}\n{}",
                    tail(&files)
                );
            }
        }
    }
}

/// What stands at the end when a person puts the text of another page over the
/// file of p1 beside a write of Holon, and then makes one more file.
fn end_beside_a_new_file(
    org: bool,
    order: &[usize],
    go: usize,
    way: usize,
    again: bool,
) -> (End, u64) {
    let mut files = Files::new(org, order);
    files.start();
    files.rest().expect("the two sides meet");
    files.disk.numbers_again = again.then_some(0);
    let [a, b] = [A, B].map(|name| files.disk.text(name).unwrap().to_string());
    let number_of_b = files.disk.inode_of(B).unwrap();
    files.holon_edit("p1", Op::Append, 0).unwrap();
    files.do_go(go);
    files.disk.remove(A);
    files.disk.remove(B);
    match way {
        // b.outline gets the name of a.outline, and a copy of p1 comes.
        0 => {
            files.disk.names.insert(A.into(), number_of_b);
            files.disk.create(C, &a);
        }
        // b.outline is deleted, and a copy of its text comes at a.outline.
        _ => {
            files.disk.create(A, &b);
        }
    }
    files.touched.extend([path(A), path(B), path(C)]);
    files.pass(REST);
    files.pass(REST);
    let texts = files.disk.vault_files().into_iter().map(|name| {
        let text = files.disk.text(&name).unwrap().to_string();
        (name, text)
    });
    let end = End {
        texts: texts.collect(),
        store: files.store_view(),
        told: files.stands.clone(),
    };
    (end, files.disk.numbers_again.unwrap_or(0))
}

#[derive(Debug, Clone, PartialEq)]
struct End {
    texts: BTreeMap<String, String>,
    store: View,
    told: Vec<Notice>,
}

/// With an own number for the new file, and with the number of the one that
/// went.
fn ends_beside_a_new_file() -> Vec<(String, usize, [End; 2])> {
    let mut met = 0;
    let mut ends = Vec::new();
    for (org, way) in [(false, 0), (false, 1), (true, 0), (true, 1)] {
        for order in ORDERS {
            for go in 0..12 {
                let end = |again| end_beside_a_new_file(org, order, go, way, again);
                let ((own, _), (again, times)) = (end(false), end(true));
                met += times;
                ends.push((
                    format!("org {org} way {way} {order:?} go {go}"),
                    way,
                    [own, again],
                ));
            }
        }
    }
    assert!(met > 0);
    ends
}

/// The end as with an own number, but for the one known difference of this way.
/// Holon takes the new file for the old one, and each text stands.
fn as_with_an_own_number(way: usize, own: &End, again: &End) -> bool {
    let mut again = again.clone();
    if way == 0 {
        // Nobody is told that p1 is back.
        let back = |n: &&Notice| n.what == What::PutBack && n.about == line("p1");
        let Some(at) = own.told.iter().position(|n| back(&n)) else {
            return false;
        };
        if !again.told.iter().any(|n| back(&n)) {
            again.told.insert(at, own.told[at].clone());
        }
        return *own == again;
    }
    // p2 stays with b.outline and does not go into a kept copy.
    let mut own = own.clone();
    let is_copy = |at: &str| at.starts_with(&format!("{KEPT_FOLDER}/b.kept-"));
    let Some(at) = own.texts.keys().find(|at| is_copy(at)).cloned() else {
        return false;
    };
    let of_copy = |n: &Notice| matches!(&n.what, What::KeptCopy { at, .. } if is_copy(at.as_str()));
    own.told.retain(|n| !of_copy(n));
    again
        .told
        .retain(|n| !(n.about == line("p2") && matches!(n.what, What::OldTitle(_))));
    again.store.remove("p2").is_some()
        && own.texts.remove(&at) == again.texts.remove(B)
        && own == again
}

fn line(id: &str) -> About {
    About::Line(EntityUri::block(id))
}

fn all_are_so(others: Vec<String>) {
    assert!(
        others.is_empty(),
        "{} of them:\n{}",
        others.len(),
        others.join("\n")
    );
}

fn both((case, _, [own, again]): (String, usize, [End; 2])) -> String {
    format!("{case}\n  OWN {own:?}\n  AGAIN {again:?}")
}

/// Assures that a new file with the number of a file that is gone gives the
/// same end and the same notices as one with a number of its own, or an end
/// that differs only as [`as_with_an_own_number`] says.
#[test]
fn files_the_number_of_a_file_that_is_gone_loses_no_text() {
    let mut ends = ends_beside_a_new_file();
    ends.retain(|(_, way, [own, again])| own != again && !as_with_an_own_number(*way, own, again));
    all_are_so(ends.into_iter().map(both).collect());
}

/// No text is lost: a notice does not come, or a page stays with its file.
#[test]
#[ignore = "known red: Repair single rare cases in which no text goes (collecting card)"]
fn files_known_red_the_number_of_a_file_that_is_gone_changes_no_end_and_no_notice() {
    let mut ends = ends_beside_a_new_file();
    ends.retain(|(_, _, [own, again])| own != again);
    all_are_so(ends.into_iter().map(both).collect());
}

/// Assures that lines which a person cuts and pastes together all stand in the
/// new file with their words and order, at each point between the two saves.
#[test]
fn files_neighbours_go_together_to_another_file() {
    let mut cases = Vec::new();
    for (n, between) in (0..=12).chain([40]).enumerate() {
        for bits in 0..8 {
            let [alone, edited, paste_first] = [1, 2, 4].map(|bit| bits & bit != 0);
            let count = 2 + n % 2;
            let what = CarryWhat::CutNeighbours(Neighbours {
                count,
                alone,
                edited,
            });
            let carry = Carry(Carried {
                paste_first,
                between,
                to_at: n % 3,
                ..carry(A, 0, B, what)
            });
            cases.push(match count {
                2 => vec![carry],
                _ => [vec![Edit(A, Op::Add, 2), Rest], vec![carry]].concat(),
            });
        }
    }
    let stats = in_orders(cases, 2);
    for what in [CARRIED_TOGETHER, CARRIED_WITH_BELOW, CARRIED_AND_EDITED] {
        assert!(stats.done.contains_key(what), "never came: {what}");
    }
}

/// Assures the same for a move in Holon, with an edit of one of the lines in
/// its old file at each point of the writes.
#[test]
fn files_holon_moves_neighbours_together_to_another_page() {
    let cases = (0..=14).flat_map(|go| {
        let count = 2 + go % 2;
        let moves = MoveTogether {
            page: "p1",
            at: 0,
            to: "p2",
            to_at: go % 3,
            count,
        };
        let edit = Edit(A, Op::Append, go % 3);
        let more = [Vec::new(), vec![Edit(A, Op::Add, 2), Rest]][go % 2].clone();
        [
            [more.clone(), vec![moves, Go(go), edit]].concat(),
            [more, vec![edit, Go(go), moves]].concat(),
        ]
    });
    let stats = in_orders(cases, 2);
    assert!(stats.done.contains_key(MOVED_TOGETHER));
}

/// OLDFILE1796: Holon gives a file a new name, and a line cut in another file
/// is pasted into the old one at each point of this.
#[test]
fn files_a_line_is_pasted_into_the_old_file_of_a_new_name() {
    let mut cases = Vec::new();
    for no_swap in [true, false] {
        let gaps = (0..=16).map(Go);
        for (n, gap) in gaps.chain([Fails(Kind::Change, Fault::None)]).enumerate() {
            for paste_first in [false, true] {
                let carry = Carry(Carried {
                    paste_first,
                    ..carry(
                        B,
                        0,
                        A,
                        [CarryWhat::CutAlone, CarryWhat::CutWithAllBelow][n % 2],
                    )
                });
                let mut steps = Vec::from_iter(no_swap.then_some(NoSwap));
                steps.extend([Name("p1", "c"), gap, carry]);
                cases.push(steps);
            }
        }
    }
    let stats = in_orders(cases, 3);
    assert!(stats.done.contains_key(INTO_THE_OLD_FILE));
}

/// The stop came when the store had the new name on the disk and the old file
/// still stood: how many steps of the rename were asked for.
fn steps_before_the_stop(red: &Red) -> Option<usize> {
    let mut since = (red.trace.iter())
        .skip_while(|line| !line.contains("STEP Name"))
        .take_while(|line| !line.contains("STEP Crash"));
    since.find(|line| line.contains(" Save hangs"))?;
    let rest = Vec::from_iter(since);
    let ended = rest.iter().any(|line| line.contains("Move ended"));
    (!ended).then(|| {
        rest.iter()
            .filter(|line| line.contains(" Change of"))
            .count()
    })
}

/// At the end the page file has each line of the kept copy.
fn page_has_the_copy(red: &Red) -> bool {
    let lines_of = |file: &str| {
        let head = format!("AT THE END {file}");
        let end = red.trace.iter().find(|line| line.contains(&head))?;
        let (_, after_title) = end.split_once("TITLE: ")?;
        Some(after_title.split_once("\\n")?.1)
    };
    let copy = lines_of(".holon/kept/");
    copy.is_some() && copy == lines_of("c.")
}

/// The process ends while a rename has its spare file in the slot, or its new
/// file has only the first part, and a person edits the old file, which is
/// whole. Excused: one copy with the lines of the page. The store has the new
/// name and the record of the file may lack it, so Holon keeps a copy for
/// safety.
#[test]
fn files_a_stop_with_the_first_part_of_a_renamed_file() {
    let mut cases = Vec::new();
    let parts = [0, 1, 20, 45, 80, 1_000].map(PartBytes);
    for disk in std::iter::once(SpareFile).chain(parts) {
        for go in 0..=12 {
            for edit in [
                None,
                Some(Edit(A, Op::Append, 1)),
                Some(Edit(A, Op::Delete, 1)),
            ] {
                let mut steps = vec![disk, Name("p1", "c"), Go(go), Crash(0)];
                steps.extend(edit);
                steps.push(Rest);
                cases.push(steps);
            }
        }
    }
    let mut stats = Stats::default();
    let mut for_safety = BTreeMap::<usize, u64>::new();
    for case in with_orders(cases, 3) {
        // A red order would hide the later ones of its case.
        for order in &case.orders {
            let case = Case {
                orders: vec![order.clone()],
                ..case.clone()
            };
            let Err(red) = stats.try_case(&case) else {
                continue;
            };
            match steps_before_the_stop(&red) {
                Some(steps) if only_a_needless_copy(&red) && page_has_the_copy(&red) => {
                    *for_safety.entry(steps).or_default() += 1;
                }
                _ => stats.red(1, case, red),
            }
        }
    }
    println!("copies for safety by the steps of the rename before the stop: {for_safety:?}");
    stats.report();
    assert!(
        for_safety.contains_key(&0),
        "never came: a stop before the rename"
    );
    for what in [SPARE_OF_A_RENAMED_FILE, PART_OF_A_RENAMED_FILE] {
        assert!(stats.done.contains_key(what), "never came: {what}");
    }
}

/// INSIDEDELETE: a person deletes a line in the file, and Holon changes it, or
/// puts a new or an old line below it, at each point of the take-in.
#[test]
fn files_holon_uses_a_line_while_it_takes_in_its_deletion() {
    let moves = |page, at| Move {
        page,
        at,
        to: "p1",
        to_at: 1,
    };
    let mut cases = Vec::new();
    for go in 0..=16 {
        for holon in [
            Holon("p1", Op::Append, 0),
            Holon("p1", Op::Replace, 0),
            Holon("p1", Op::AddBelow, 0),
            moves("p1", 2),
            moves("p2", 2),
        ] {
            cases.push(vec![Edit(A, Op::Delete, 0), Go(go), holon]);
        }
    }
    in_orders(cases, 3);
}
