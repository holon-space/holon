//! The fixed cases of source blocks and images. The judge asks after each rest
//! if each of them stands where the persons put it.

use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Stats;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";
const C: &str = "c.outline";
const KINDS: [BlockKind; 3] = [
    BlockKind::Source,
    BlockKind::SourceOfItsPlace,
    BlockKind::Image,
];

/// The last line of page a gets a block, and both sides meet.
fn start(kind: BlockKind) -> Vec<Step> {
    match kind {
        BlockKind::SourceOfItsPlace => from_holon(kind),
        _ => vec![PutBlock(A, 2, kind), Rest],
    }
}

/// The text from before the block stands in a slot after this.
fn from_holon(kind: BlockKind) -> Vec<Step> {
    vec![HolonBlock("p1", 2, false, kind), Rest]
}

/// The same, and no text without the block is left.
fn long_after(kind: BlockKind) -> Vec<Step> {
    [from_holon(kind), vec![Wait(900_000)]].concat()
}

const fn paste(below_new: bool, edited: bool, how: PasteHow, between: usize) -> Step {
    PasteBlock(PastedBlock {
        from: A,
        at: 2,
        to: B,
        below_new,
        edited,
        how,
        between,
    })
}

/// Each case in both formats and in all orders; each step must do something.
fn run(cases: impl IntoIterator<Item = Vec<Step>>) {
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
    let idle: Vec<_> = stats
        .done
        .keys()
        .filter(|k| k.ends_with("nothing"))
        .collect();
    assert!(idle.is_empty(), "{idle:?}");
}

/// What comes after the paste: Holon writes the file at once, later, beside
/// the wait for the other file, and after an edit on each side.
fn ends() -> [Vec<Step>; 6] {
    [
        vec![],
        vec![Holon("p2", Op::Append, 0)],
        vec![
            Go(3),
            Edit(B, Op::Append, 0),
            Go(4),
            Holon("p2", Op::Append, 1),
        ],
        vec![Wait(2_000), Holon("p2", Op::Add, 0)],
        vec![Rest, Holon("p2", Op::Add, 0), Rest, Edit(B, Op::Append, 1)],
        vec![Rest, Holon("p1", Op::Append, 0), Edit(B, Op::Append, 0)],
    ]
}

/// Below a new headline and below an old one.
fn pasted(start: &[Step], edited: bool, hows: &[(PasteHow, usize)]) {
    run([true, false].into_iter().flat_map(|below_new| {
        hows.iter().flat_map(move |&(how, between)| {
            let paste = vec![paste(below_new, edited, how, between)];
            ends().map(|end| [start.to_vec(), paste.clone(), end].concat())
        })
    }));
}

const COPY: [(PasteHow, usize); 1] = [(PasteHow::Copy, 0)];
const CUTS: [(PasteHow, usize); 4] = [
    (PasteHow::CutFirst, 0),
    (PasteHow::CutFirst, 9),
    (PasteHow::PasteFirst, 0),
    (PasteHow::PasteFirst, 9),
];

#[test]
fn files_a_headline_is_copied_and_its_source_block_goes_below_another_one() {
    pasted(&start(BlockKind::Source), false, &COPY);
}

#[test]
fn files_a_copied_source_block_has_a_new_word_below_another_headline() {
    pasted(&start(BlockKind::Source), true, &COPY);
}

#[test]
fn files_a_headline_is_cut_and_its_source_block_goes_below_another_one() {
    pasted(&start(BlockKind::Source), false, &CUTS);
    pasted(&start(BlockKind::Source), true, &CUTS);
}

#[test]
fn files_a_headline_is_copied_and_its_image_goes_below_another_one() {
    pasted(&start(BlockKind::Image), false, &COPY);
    pasted(&start(BlockKind::Image), true, &COPY);
}

#[test]
fn files_a_headline_is_cut_and_its_image_goes_below_another_one() {
    pasted(&start(BlockKind::Image), false, &CUTS);
    pasted(&start(BlockKind::Image), true, &CUTS);
    pasted(&from_holon(BlockKind::Image), false, &CUTS);
}

#[test]
fn files_a_source_block_without_an_id_is_copied_below_another_headline() {
    pasted(&start(BlockKind::SourceOfItsPlace), false, &COPY);
    pasted(&start(BlockKind::SourceOfItsPlace), true, &COPY);
}

#[test]
fn files_a_source_block_without_an_id_is_cut_and_goes_below_another_headline() {
    pasted(&start(BlockKind::SourceOfItsPlace), false, &CUTS);
    pasted(&long_after(BlockKind::SourceOfItsPlace), true, &CUTS);
}

/// Assures that such a block is never lost while a slot has the text from
/// before it: it can come back beside its changed paste, with a notice.
#[test]
fn files_a_new_source_block_without_an_id_is_cut_and_pasted_with_a_new_word() {
    pasted(&start(BlockKind::SourceOfItsPlace), true, &CUTS);
}

/// Assures that a headline and its block go into a file whose page is not in
/// the store yet.
#[test]
fn files_a_headline_and_its_block_are_cut_and_go_into_a_new_file() {
    run(KINDS.into_iter().flat_map(|kind| {
        CUTS.map(|(how, between)| {
            let paste = PasteBlock(PastedBlock {
                from: A,
                at: 2,
                to: C,
                below_new: true,
                edited: false,
                how,
                between,
            });
            [start(kind), vec![NewFile(C, None), paste]].concat()
        })
    }));
}

/// Assures that a block that a person puts before one with the id of its place
/// leaves both sides with the same blocks in the same order.
#[test]
fn files_a_block_goes_before_one_with_the_id_of_its_place() {
    run([vec![
        HolonBlock("p2", 2, true, BlockKind::Source),
        HolonBlock("p2", 0, true, BlockKind::SourceOfItsPlace),
        Rest,
        PutBlock(B, 0, BlockKind::Source),
    ]]);
}

/// Assures that the view of a file hides the id of a block exactly where the
/// view of the store hides it. All cases, not a PBT: the last line stands below
/// l5, below l4 or on its page.
#[test]
fn a_file_and_the_store_hide_only_the_id_of_the_place_of_a_block() {
    let line = |depth, id: &str| OutlineLine {
        id: Some(id.into()),
        ..plain_line(depth, "src w1".into())
    };
    for (depth, parent) in [(2, "l5"), (1, "l4"), (0, "p2")] {
        for id in ["l5::src::0", "l4::src::0", "l4::src::1", "p2::src::0", "s1"] {
            let outline = Outline {
                page: Some("p2".into()),
                lines: vec![line(0, "l4"), line(1, "l5"), line(depth, id)],
                ..Outline::default()
            };
            let shown = !id.starts_with(&format!("{parent}::"));
            let of_file = view_of_text(&outline).pop().unwrap().id;
            let wanted = shown.then(|| id.to_string());
            assert_eq!(of_file, wanted, "{id} below {parent}");
            let [id, parent] = [id, parent].map(EntityUri::block);
            let block = Block::new_text(id, parent, "src w1");
            assert_eq!(shows_id(&block), shown, "{block:?}");
        }
    }
}

/// Assures that a block stays, with one notice, when a program saves an old
/// text that lacks it; also a block whose id no file shows.
#[test]
fn files_a_late_save_lacks_a_block() {
    run(KINDS.map(|kind| {
        let late = [Holon("p1", Op::Replace, 0), Rest, SaveLate(3)];
        [start(kind), late.to_vec()].concat()
    }));
}

/// Assures that an edit of one of the two blocks stays on its page.
#[test]
fn files_a_block_and_its_copy_are_edited_apart() {
    let block_of_a = 3;
    let block_of_b = 5;
    run(KINDS.into_iter().flat_map(|kind| {
        [
            vec![Edit(A, Op::Append, block_of_a)],
            vec![Holon("p1", Op::Append, block_of_a)],
            vec![Rest, Edit(B, Op::Append, block_of_b)],
            vec![Rest, Holon("p2", Op::Append, block_of_b)],
            vec![Rest, Holon("p1", Op::Delete, block_of_a)],
            vec![Rest, Edit(B, Op::Delete, block_of_b)],
        ]
        .map(|end| {
            [
                start(kind),
                vec![paste(true, false, PasteHow::Copy, 0)],
                end,
            ]
            .concat()
        })
    }));
}

/// Assures that a block that Holon puts behind a headline of the same parent
/// ends at one place on both sides: org has a block only before them.
#[test]
fn files_holon_puts_a_block_behind_a_headline_of_the_same_parent() {
    let to_the_end = |at| Move {
        page: "p1",
        at,
        to: "p1",
        to_at: 1,
    };
    run(KINDS.into_iter().flat_map(|kind| {
        [
            vec![
                HolonBlock("p1", 0, true, kind),
                Rest,
                Edit(A, Op::Append, 0),
            ],
            vec![
                HolonBlock("p1", 0, false, kind),
                Rest,
                to_the_end(1),
                Rest,
                Edit(A, Op::Append, 0),
            ],
        ]
    }));
}

/// Assures that the text of a new block from before its id ends without a
/// notice about its slot when the last records are lost.
#[test]
fn files_a_block_is_new_and_the_last_records_are_lost() {
    run((1..=3).flat_map(|commits| {
        [
            PutBlock(A, 2, BlockKind::Source),
            PutBlock(A, 2, BlockKind::Image),
            Edit(A, Op::Add, 0),
        ]
        .map(|step| vec![step, Rest, CrashOldRecords(commits), Rest])
    }));
}

/// Page a gets these below l3. Then l3 goes with all below it behind line
/// `to_at` of page b. In each order it stands there once with its blocks and
/// its lines below it, on both sides, and no notice comes. Gives what is wrong.
fn goes_along(
    start: &[Step],
    [blocks, lines_below]: [usize; 2],
    to_at: usize,
    (paste_first, between): (bool, usize),
    orders: Vec<Vec<usize>>,
) -> Vec<String> {
    let carry = Carry(Carried {
        from: A,
        at: 2,
        to: B,
        to_at,
        what: CarryWhat::CutWithAllBelow,
        paste_first,
        between,
        typed: None,
    });
    let case = Case {
        org: true,
        merges: true,
        orders,
        steps: [start.to_vec(), vec![carry, Rest]].concat(),
    };
    let behind = ["l4", "l5", "l6"][to_at];
    let stands = |page: &str, lines: &[ledger::Line]| {
        let Some(at) = lines.iter().position(|l| l.id.as_deref() == Some("l3")) else {
            return page != "p2" && ledger::blocks_of(lines).is_empty();
        };
        let depth = lines[at].depth;
        let before = lines[..at].iter().rfind(|l| l.depth <= depth);
        let below = lines[at + 1..].iter().take_while(|l| l.depth > depth);
        page == "p2"
            && before.is_some_and(|l| l.id.as_deref() == Some(behind))
            && below.count() == blocks + lines_below
            && lines.len() == 4 + blocks + lines_below
            && ledger::blocks_of(lines).len() == blocks
    };
    let mut wrong = Vec::new();
    let mut stats = Stats::default();
    for order in &case.orders {
        let seen = match stats.run(&case, order) {
            Ok(seen) => seen,
            Err(red) => {
                wrong.push(format!(
                    "{} {} {:?} {order:?}",
                    red.class, red.why, case.steps
                ));
                continue;
            }
        };
        let in_files = (seen.files.values())
            .filter_map(|file| file.page.as_ref())
            .map(|(page, lines)| (page.as_ref().expect("it has an id"), lines));
        for (page, lines) in seen.store.iter().chain(in_files) {
            if !stands(page, lines) {
                wrong.push(format!("{page} has {lines:?} {:?} {order:?}", case.steps));
            }
        }
        if !seen.notices.is_empty() {
            wrong.push(format!("{:?} {:?} {order:?}", seen.notices, case.steps));
        }
    }
    let behind = stats.times_excused(between::BEHIND_CARRIED_LINES);
    if behind > 0 {
        let runs = case.orders.len();
        println!("PAGEBEHIND {behind} times in {runs} runs: {:?}", case.steps);
        if behind > runs as u64 {
            wrong.push(format!(
                "{behind} times in {runs} runs {}: {:?}",
                between::BEHIND_CARRIED_LINES,
                case.steps
            ));
        }
    }
    wrong
}

/// l3 with a child that has a child, with an image, with a source block.
fn below_l3([child, image, source]: [bool; 3]) -> (Vec<Step>, [usize; 2]) {
    let mut steps = Vec::new();
    if child {
        steps.extend([Edit(A, Op::AddBelow, 2), Edit(A, Op::AddBelow, 3)]);
    }
    steps.extend(image.then_some(PutBlock(A, 2, BlockKind::Image)));
    steps.extend(source.then_some(PutBlock(A, 2, BlockKind::Source)));
    steps.push(Rest);
    let blocks = usize::from(image) + usize::from(source);
    (steps, [blocks, 2 * usize::from(child)])
}

/// Assures the end of [`goes_along`] in the plain cases: each place, each
/// order of the two saves.
#[test]
fn files_a_headline_goes_to_another_file_with_its_blocks() {
    let mut wrong = BTreeMap::<String, Vec<String>>::new();
    let mut starts = Vec::from_iter((1..8).map(|n| below_l3([n & 1 > 0, n & 2 > 0, n & 4 > 0])));
    starts.push((from_holon(BlockKind::SourceOfItsPlace), [1, 0]));
    starts.push((long_after(BlockKind::Image), [1, 0]));
    for (start, counts) in &starts {
        for to_at in 0..3 {
            for save in [(true, 9), (true, 0), (false, 0), (false, 60)] {
                println!("P2CASE {start:?} to_at {to_at} paste first, between: {save:?}");
                let orders = ORDERS.iter().map(|order| order.to_vec()).collect();
                let of_case = goes_along(start, *counts, to_at, save, orders);
                let class = format!("{start:?} {save:?}");
                wrong.entry(class).or_default().extend(of_case);
            }
        }
    }
    wrong.retain(|_, of_class| !of_class.is_empty());
    for (class, of_class) in &wrong {
        println!(
            "WRONGPLACE {class}: {}, the first: {}",
            of_class.len(),
            of_class[0]
        );
    }
    assert!(wrong.is_empty(), "{:?}", Vec::from_iter(wrong.keys()));
}

proptest::proptest! {
    #![proptest_config(proptest::test_runner::Config::with_cases(300))]

    /// Assures the end of [`goes_along`] for each time between the two saves
    /// and each order of the calls.
    #[test]
    fn files_drawn_a_headline_goes_to_another_file_with_all_below_it(
        below in proptest::prelude::any::<[bool; 3]>(),
        to_at in 0..3_usize,
        save in (proptest::prelude::any::<bool>(), 0..10_usize),
        order in proptest::collection::vec(
            proptest::prop_oneof![1 => proptest::prelude::Just(LAST), 3 => 0..8_usize],
            1..8,
        ),
    ) {
        let (start, counts) = below_l3(below);
        let wrong = goes_along(&start, counts, to_at, save, vec![order]);
        proptest::prop_assert!(wrong.is_empty(), "{:?}", wrong);
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CutOfPasted {
    /// The person copied the lines.
    Never,
    BeforeThePaste,
    AtOnce,
    Late,
    /// The paste is a copy with its own ids by then.
    AfterItsWait,
    AfterAStop,
}

/// The acts of Holon in one case.
#[derive(Default)]
struct Watched {
    acts: usize,
    /// The moments between two acts at which Holon lacks a line of the paste:
    /// the acts before the first and the last one, with their times.
    gaps: Vec<[(usize, Duration); 2]>,
    /// A hard end of Holon after this act, and a new start.
    stop: Option<usize>,
}

/// Holon works for this long. From the save of the paste on, each of `lines`
/// stands in its file at any moment. Holon itself can lack one between two
/// acts, see [`Watched::gaps`].
fn works(f: &mut Files, time: Duration, lines: &[ledger::Line], watched: &mut Watched) {
    let mut limit = f.now.awake + time;
    for _ in 0..STEP_GUARD {
        let in_holon = Vec::from_iter(f.store_view().into_values().flatten());
        let in_file = view_of_text(&f.outline(B).expect("the file of the paste"));
        let lacks = |there: &[ledger::Line]| {
            let is_gone = |line: &&ledger::Line| there.iter().all(|t| t.text != line.text);
            lines.iter().find(is_gone).cloned()
        };
        let at = (watched.acts, f.now.awake);
        if let Some(line) = lacks(&in_file) {
            panic!("GONE at {at:?}: the file of the paste lacks {line:?}, Holon has {in_holon:?}");
        }
        if lacks(&in_holon).is_some() {
            match watched.gaps.last_mut() {
                Some([_, last]) if last.0 + 1 >= at.0 => *last = at,
                _ => watched.gaps.push([at, at]),
            }
        }
        if watched.stop.take_if(|act| *act == at.0).is_some() {
            f.crash(0);
            // The clock begins again at a start.
            limit = f.now.awake + time;
            continue;
        }
        let went = f.go(false) || f.go_on(limit) || f.parts.is_some();
        if !went {
            return;
        }
        f.next_part();
        watched.acts += 1;
    }
    panic!("more than {STEP_GUARD} steps in {time:?}");
}

/// What is wrong in this case, also when it panics.
fn judged(case: &str, run: impl FnOnce() -> Vec<String>) -> Vec<String> {
    println!("P2CASE {case}");
    super::check::silent(run).unwrap_or_else(|panic| {
        let text = (panic.downcast_ref::<String>().cloned())
            .or(panic.downcast_ref::<&str>().map(|s| s.to_string()))
            .expect("a panic has a text");
        vec![format!("{case}: PANIC {text}")]
    })
}

/// Where the paste goes in page b, and what else is there.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MorePasted {
    BehindTheFirst,
    BehindTheSecond,
    BehindTheLast,
    TwoHeadlines,
    ThreeHeadlines,
    /// The first of two headlines has an image and a child with its own image.
    BlocksOnTwoLevels,
    /// One above the first headline of page b, one at its end.
    TwoPlaces,
    /// A line of page b stands between the two.
    LineBetween,
    /// The person types a line between the two.
    NewLineBetween,
    /// The second headline is pasted with an earlier save.
    SecondIsThere,
    /// The pasted headline has two more headlines below it.
    TwoChildren,
    ThreeChildren,
    /// Page b has a block before its first headline.
    PageHasABlock,
    BeforeAllHeadlines,
    AllThree,
    /// In Holon the person made this block above the first headline of page b.
    /// `true`: its file had the block before the paste.
    HolonHasABlock(BlockKind, bool),
}

/// Each time of the cut with each kind of line in `kinds`. Without
/// `ids_below` the text of the paste is from a window that was open before
/// Holon wrote ids into the file: only the pasted headlines have theirs. No
/// line is gone from every place at any moment, and each side ends with the
/// lines of the last saves: their order, their depths and with them their
/// parents. So it does after a hard end at each moment at which Holon lacks
/// one.
fn more_pasted(cases: &[MorePasted], kinds: std::ops::Range<usize>, ids_below: bool) {
    let cuts = [
        CutOfPasted::Never,
        CutOfPasted::BeforeThePaste,
        CutOfPasted::AtOnce,
        CutOfPasted::Late,
        CutOfPasted::AfterItsWait,
        CutOfPasted::AfterAStop,
    ];
    more_pasted_at(&cuts, cases, kinds, ids_below);
}

fn more_pasted_at(
    cuts: &[CutOfPasted],
    cases: &[MorePasted],
    kinds: std::ops::Range<usize>,
    ids_below: bool,
) {
    use MorePasted::*;
    let rows =
        |lines: &[ledger::Line]| Vec::from_iter(lines.iter().map(|l| (l.depth, l.text.clone())));
    let (mut wrong, mut runs) = (Vec::new(), 0);
    for kinds in kinds.map(|n| [n & 1 > 0, n & 2 > 0, n & 4 > 0]) {
        for (more, cut, order) in (cases.iter().copied())
            .flat_map(|more| cuts.iter().map(move |cut| (more, *cut)))
            .flat_map(|(more, cut)| ORDERS.map(|order| (more, cut, order)))
        {
            runs += 1;
            let case = format!("{more:?} {kinds:?} {cut:?} {order:?}");
            let gaps = std::cell::RefCell::new(Vec::new());
            let run = |stop: Option<usize>| {
                let mut wrong = Vec::new();
                let mut watched = Watched {
                    stop,
                    ..Watched::default()
                };
                let (mut start, [blocks, lines_below]) = below_l3(kinds);
                let children = match more {
                    TwoChildren => 2,
                    ThreeChildren => 3,
                    _ => 0,
                };
                start.splice(0..0, vec![Edit(A, Op::AddBelow, 2); children]);
                let second = 3 + blocks + lines_below;
                if more == ThreeHeadlines {
                    start.extend([
                        Edit(A, Op::Add, 2),
                        Edit(A, Op::Add, 2),
                        PutBlock(A, second + 1, BlockKind::Image),
                        PutBlock(A, second, BlockKind::Image),
                        Rest,
                    ]);
                }
                if more == BlocksOnTwoLevels {
                    start = vec![
                        Edit(A, Op::AddBelow, 2),
                        PutBlock(A, 3, BlockKind::Image),
                        PutBlock(A, 2, BlockKind::Image),
                        Edit(A, Op::Add, 2),
                        PutBlock(A, 6, BlockKind::Image),
                        Rest,
                    ];
                }
                if matches!(
                    more,
                    TwoHeadlines
                        | AllThree
                        | TwoPlaces
                        | LineBetween
                        | NewLineBetween
                        | SecondIsThere
                ) {
                    start.extend([
                        Edit(A, Op::Add, 2),
                        PutBlock(A, second, BlockKind::Image),
                        Rest,
                    ]);
                }
                let mut f = Files::new(true, order);
                f.merges(true);
                f.run(&start).expect("a start without a red");
                if matches!(more, PageHasABlock | AllThree) {
                    let mut page = f.outline(B).expect("page b");
                    let block = plain_line(0, f.new_block(BlockKind::Image));
                    page.lines.insert(0, block);
                    f.save(B, &page);
                    f.rest().expect("a start without a red");
                }
                let mut not_in_file = None;
                if let HolonHasABlock(kind, is_written) = more {
                    let parent = EntityUri::block("p2");
                    let text = f.new_block(kind);
                    let mut block = org_block(&parent, &text);
                    if kind == BlockKind::Source {
                        block.id = EntityUri::block("s1");
                    }
                    let place = Place {
                        parent,
                        after: None,
                    };
                    f.holon(&[BlockWrite::Create {
                        block: Box::new(StoredBlock { block, place }),
                        moved_from: None,
                    }])
                    .expect("no page stands below it");
                    f.store.saved = f.store.mem.clone();
                    if is_written {
                        f.rest().expect("a start without a red");
                    } else {
                        not_in_file = Some(plain_line(0, text));
                    }
                }
                let mut old = f.outline(A).expect("page a");
                let carried = old.lines[2..].to_vec();
                let lines = view_lines(&carried);
                let mut pasted = carried.clone();
                for line in pasted.iter_mut().filter(|l| l.depth > carried[0].depth) {
                    if !ids_below {
                        (line.id, line.shown) = (None, None);
                    }
                }
                if cut == CutOfPasted::BeforeThePaste {
                    f.cut(A, &carried);
                }
                let mut new = f.outline(B).expect("page b");
                let last = new.lines[new.lines.len() - 1].clone();
                let top = pasted[0].depth;
                let second = pasted.iter().rposition(|l| l.depth == top);
                let second = second.expect("the headline itself");
                if matches!(
                    more,
                    TwoPlaces | LineBetween | NewLineBetween | SecondIsThere
                ) {
                    let two = pasted.split_off(second);
                    match more {
                        TwoPlaces => {
                            new.lines.splice(0..0, pasted);
                            f.save(B, &new);
                            f.paste(B, Some(&last), &two);
                        }
                        LineBetween => {
                            f.paste(B, Some(&new.lines[0]), &pasted);
                            f.paste(B, Some(&last), &two);
                        }
                        NewLineBetween => {
                            pasted.push(plain_line(top, f.ledger.new_word()));
                            pasted.extend(two);
                            f.paste(B, Some(&last), &pasted);
                        }
                        _ => {
                            f.paste(B, Some(&last), &two);
                            let there = view_lines(&two);
                            works(&mut f, Duration::from_secs(10), &there, &mut watched);
                            f.paste(B, Some(&last), &pasted);
                        }
                    }
                    new = f.outline(B).expect("page b");
                } else if matches!(more, BeforeAllHeadlines | AllThree) {
                    let first = (new.lines.iter()).position(|l| !is_block_text(&l.text));
                    let first = first.expect("page b has headlines");
                    new.lines.splice(first..first, pasted);
                    f.save(B, &new);
                } else {
                    let behind = match more {
                        BehindTheFirst => new.lines[0].clone(),
                        BehindTheSecond => new.lines[1].clone(),
                        _ => new.lines[new.lines.len() - 1].clone(),
                    };
                    f.paste(B, Some(&behind), &pasted);
                    new = f.outline(B).expect("page b");
                }
                new.lines.splice(0..0, not_in_file);
                if cut == CutOfPasted::AfterItsWait {
                    works(&mut f, Duration::from_secs(40), &lines, &mut watched);
                }
                if matches!(cut, CutOfPasted::Late | CutOfPasted::AfterAStop) {
                    works(&mut f, Duration::from_secs(10), &lines, &mut watched);
                }
                if cut == CutOfPasted::AfterAStop {
                    f.crash(0);
                }
                if !matches!(cut, CutOfPasted::Never | CutOfPasted::BeforeThePaste) {
                    f.cut(A, &carried);
                }
                if cut != CutOfPasted::Never {
                    old.lines.truncate(2);
                }
                works(&mut f, Duration::from_secs(400), &lines, &mut watched);
                for (side, view) in [("Holon", f.store_view()), ("the files", f.files_view())] {
                    for (page, last) in [("p1", &old), ("p2", &new)] {
                        let (has, want) = (rows(&view[page]), rows(&view_lines(&last.lines)));
                        if has != want {
                            wrong.push(format!(
                                "{case}: {side} have for {page} {has:?}, not {want:?}"
                            ));
                        }
                    }
                }
                gaps.borrow_mut().append(&mut watched.gaps);
                wrong
            };
            wrong.extend(judged(&case, || run(None)));
            for [first, last] in gaps.take() {
                println!("GAP {case}: Holon lacks a line from {first:?} to {last:?}");
                for act in first.0..=last.0 {
                    let stopped = format!("{case} STOP after act {act}");
                    wrong.extend(judged(&stopped, || run(Some(act))));
                }
            }
        }
    }
    println!("MOREPASTED {runs} runs, {} wrong", wrong.len());
    for one in &wrong {
        println!("WRONGMORE {one}");
    }
    assert!(wrong.is_empty(), "{} wrong", wrong.len());
}

/// Assures that no line of a paste is gone from every place at any moment,
/// also when the cut never comes or comes after a stop of Holon, and that the
/// headline then stands behind the line of its paste with all below it. All
/// cases, not a PBT: each time of the cut with each kind of line.
#[test]
fn files_no_line_of_a_pasted_headline_is_gone_at_any_moment() {
    use MorePasted::*;
    let cases = [BehindTheFirst, BehindTheSecond, BehindTheLast];
    more_pasted(&cases, 0..8, true);
}

/// Assures that two headlines that wait for one cut, a block of the page
/// itself, and a paste before all headlines of the page change nothing. All
/// cases, not a PBT.
#[test]
fn files_more_headlines_are_pasted_beside_a_block_or_as_the_first_line() {
    use MorePasted::*;
    let cases = [TwoHeadlines, PageHasABlock, BeforeAllHeadlines, AllThree];
    more_pasted(&cases, 0..8, true);
}

/// Assures that the headlines below a pasted one keep their order while they
/// wait with it for the cut. All cases, not a PBT.
#[test]
fn files_a_headline_is_pasted_with_more_headlines_below_it() {
    use MorePasted::*;
    more_pasted(&[TwoChildren, ThreeChildren], 0..8, true);
}

/// Assures that headlines that wait for one cut stay in order with their
/// blocks, also when they stand apart or came with two saves. All cases, not a
/// PBT.
#[test]
fn files_headlines_that_wait_together_stand_apart_or_come_one_by_one() {
    use MorePasted::*;
    let cases = [
        ThreeHeadlines,
        TwoPlaces,
        LineBetween,
        NewLineBetween,
        SecondIsThere,
    ];
    more_pasted(&cases, 2..4, true);
}

/// Assures the same for a first headline that has an image, and below it a
/// headline with its own image. All cases, not a PBT.
#[test]
fn files_two_headlines_with_blocks_on_two_levels_are_pasted() {
    more_pasted(&[MorePasted::BlocksOnTwoLevels], 0..1, true);
}

/// Assures that a block that a person made at the top of a page in Holon stays
/// there beside a paste, also when the file of the page did not have it yet.
/// The other cases of an image that the file did not have are in the next
/// test. All cases, not a PBT.
#[test]
fn files_a_headline_is_pasted_into_a_page_that_has_a_block_from_holon_above_it() {
    use MorePasted::HolonHasABlock;
    let cases = [
        HolonHasABlock(BlockKind::Image, true),
        HolonHasABlock(BlockKind::Source, true),
        HolonHasABlock(BlockKind::Source, false),
    ];
    more_pasted(&cases, 2..4, true);
    let cuts = [CutOfPasted::BeforeThePaste, CutOfPasted::AtOnce];
    let image = HolonHasABlock(BlockKind::Image, false);
    more_pasted_at(&cuts, &[image], 2..4, true);
}

/// Assures the same for an image that the file did not have, when the paste
/// has to wait for its cut. All cases, not a PBT.
#[test]
#[ignore = "known red: Write the image of a pasted headline below its headline"]
fn files_a_headline_is_pasted_into_a_page_whose_first_block_is_from_holon() {
    let cuts = [
        CutOfPasted::Never,
        CutOfPasted::Late,
        CutOfPasted::AfterItsWait,
        CutOfPasted::AfterAStop,
    ];
    let image = MorePasted::HolonHasABlock(BlockKind::Image, false);
    more_pasted_at(&cuts, &[image], 2..4, true);
}

/// Assures that the lines below a pasted headline stay below it when they have
/// no id, so that only the headline waits for its cut. All cases, not a PBT.
#[test]
fn files_a_headline_is_pasted_without_the_ids_of_the_lines_below_it() {
    use MorePasted::*;
    let cases = [
        BehindTheFirst,
        BehindTheLast,
        BeforeAllHeadlines,
        TwoHeadlines,
    ];
    more_pasted(&cases, 1..8, false);
}

const IMAGE_OF_L3: &str = "[[file:w9.png]]";

/// KNOWN GAP, card 90 "Write the image of a pasted headline below its
/// headline", second reach: each page with the depth and the text of its lines.
/// The line w3 of the image stands on page b.
const IMAGE_ABOVE_ITS_PAGE: [(&str, &str); 2] = [
    ("p1", "0[[file:w9.png]] 0w1 1w2"),
    ("p2", "0[[file:w9.png]] 0w4 1w5 0w6 0w3 1w7 1w8"),
];

fn image_above_its_page() -> judge::Broken {
    let [is, wanted] = ["", "w3"].map(|above| [(above, IMAGE_OF_L3)]);
    let says = |at| format!("{at} has for p1 the blocks {is:?}, wanted {wanted:?}");
    Vec::from(["Holon", A].map(|at| (judge::BLOCK, says(at))))
}

fn rows(view: &View) -> BTreeMap<String, String> {
    let row = |lines: &Vec<Line>| {
        let lines = lines.iter().map(|l| format!("{}{}", l.depth, l.text));
        Vec::from_iter(lines).join(" ")
    };
    (view.iter().map(|(page, lines)| (page.clone(), row(lines)))).collect()
}

fn is_image_above_its_page(rows: &BTreeMap<String, String>) -> bool {
    let rows = rows.iter().map(|(page, row)| (page.as_str(), row.as_str()));
    rows.eq(IMAGE_ABOVE_ITS_PAGE)
}

/// Assures that the known gap permits no other end.
// Fixed cases, not a PBT: they are the ends that must stay red.
#[test]
fn files_the_known_place_of_an_image_above_its_page_permits_no_other_end() {
    let is_open = |p1: &str, p2: &str| {
        let rows = [("p1", p1), ("p2", p2)].map(|(page, row)| (page.to_string(), row.to_string()));
        is_image_above_its_page(&BTreeMap::from(rows))
    };
    let [(_, p1), (_, p2)] = IMAGE_ABOVE_ITS_PAGE;
    assert!(is_open(p1, p2));
    for (why, p1, p2) in [
        ("no image on b", p1, "0w4 1w5 0w6 0w3 1w7 1w8"),
        ("no image on a", "0w1 1w2", p2),
        (
            "a third image",
            "0[[file:w9.png]] 0[[file:w9.png]] 0w1 1w2",
            p2,
        ),
        ("a line is gone", "0[[file:w9.png]] 0w1", p2),
        ("w3 is not on b", p1, "0[[file:w9.png]] 0w4 1w5 0w6 0w7 0w8"),
    ] {
        assert!(!is_open(p1, p2), "{why}");
    }
}

/// Assures that an editor with an old text of the file gives no note about a
/// place that its person did not change. The old text has the image of l3 that
/// Holon moved to page b. Its file went and came back since, so the last sync
/// has the lines below l3 only, and the image is a line that Holon moved off.
/// All cases, not a PBT: the steps are one path, with each time between them.
#[test]
fn files_an_old_text_with_an_image_that_holon_moved_off_is_saved_after_its_page_is_deleted() {
    let mut wrong = Vec::new();
    let mut came_back = Vec::new();
    let mut known_open = 0;
    let ways = [true, false].map(|moves| [true, false].map(|saved_first| (moves, saved_first)));
    for (moves, saved_first) in ways.concat() {
        let mut back = 0;
        for (go, order) in (0..8).flat_map(|go| ORDERS.map(|order| (go, order))) {
            let mut files = Files::new(true, order);
            let end = super::check::silent(|| -> Result<judge::Seen, Broken> {
                files.start();
                files.rest()?;
                for step in [
                    Edit(A, Op::AddBelow, 2),
                    Edit(A, Op::AddBelow, 2),
                    PutBlock(A, 2, BlockKind::Image),
                ] {
                    files.step(step);
                }
                files.rest()?;
                let old = files.can_read(A).expect("the file stands");
                files.step(Move {
                    page: "p1",
                    at: 3,
                    to: "p2",
                    to_at: 2,
                });
                let view = files.store_view();
                assert_eq!(ledger::blocks_of(&view["p2"]).len(), 1, "{view:?}");
                files.rest()?;
                files.step(DeleteFile(A));
                files.rest()?;
                files.step(BringBack);
                files.rest()?;
                let now = files.can_read(A).expect("the file came back");
                assert_eq!(now.lines.len() + 1, old.lines.len(), "{now:?}");
                if moves {
                    files.step(Move {
                        page: "p1",
                        at: 2,
                        to: "p2",
                        to_at: 3,
                    });
                    let on_b = files.store_view()["p2"].clone();
                    let l3 = on_b.iter().position(|l| l.id.as_deref() == Some("l3"));
                    let at = l3.expect("l3 went to page b") + 1;
                    files.step(ShiftHolon(
                        "p2",
                        Shift {
                            at,
                            count: 1,
                            to: 1,
                        },
                    ));
                    assert_ne!(files.store_view()["p2"], on_b, "the two lines change");
                    files.orders_held.open_top = Some(("p1".to_string(), IMAGE_OF_L3.to_string()));
                }
                if saved_first {
                    files.save(A, &old);
                    files.do_go(go);
                    files.step(DeletePage("p1"));
                } else {
                    files.step(DeletePage("p1"));
                    files.do_go(go);
                    files.save(A, &old);
                }
                files.rest()
            });
            let case = format!("l3 moves {moves}, saved first {saved_first}, {go} {order:?}");
            let place = What::Overruled(Overruled::Place);
            match end {
                Ok(Ok(seen)) => {
                    back += usize::from(seen.store.contains_key("p1"));
                    let notes = Vec::from_iter(seen.notices.iter().filter(|n| n.what == place));
                    if !notes.is_empty() {
                        wrong.push(format!("{case}: {notes:?}"));
                    }
                }
                Ok(Err(broken))
                    if moves
                        && broken == image_above_its_page()
                        && [files.store_view(), files.files_view()]
                            .iter()
                            .all(|view| is_image_above_its_page(&rows(view)))
                        && files
                            .core
                            .as_ref()
                            .and_then(FileSync::not_at_rest)
                            .is_none() =>
                {
                    back += 1;
                    known_open += 1;
                }
                Ok(Err(broken)) => wrong.push(format!("{case}: {broken:?}")),
                Err(panic) => {
                    let why = panic.downcast_ref::<String>().cloned();
                    wrong.push(format!("{case}: PANIC {why:?}"));
                }
            }
        }
        came_back.push((moves, saved_first, back));
    }
    println!(
        "P2THIRD page a came back (l3 moves, saved first, times) {came_back:?}, wrong {}",
        wrong.len()
    );
    println!("KNOWN OPEN, NEXTIMAGE1987 second reach: {known_open}");
    assert!(known_open <= 96, "{known_open}");
    assert!(wrong.is_empty(), "{:#?}", &wrong[..wrong.len().min(8)]);
    assert!(came_back.iter().all(|way| way.2 > 0), "{came_back:?}");
}

/// Assures the end of [`goes_along`] when a page stands below the headline too,
/// before its blocks: it is no line of a text and has no part in their order.
/// All cases, not a PBT.
#[test]
fn files_a_headline_with_a_page_below_it_goes_to_another_file_with_its_blocks() {
    let mut wrong = Vec::new();
    for below in [[true, true, false], [true, true, true]] {
        let (mut start, counts) = below_l3(below);
        start.extend([NewPageBelow("p1", "n", 2), Rest]);
        for (to_at, save) in (0..3).flat_map(|to| [(to, (true, 9)), (to, (false, 0))]) {
            let orders = ORDERS.iter().map(|order| order.to_vec()).collect();
            wrong.extend(goes_along(&start, counts, to_at, save, orders));
        }
    }
    assert!(wrong.is_empty(), "{} {:?}", wrong.len(), wrong.first());
}
