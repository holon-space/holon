//! The fixed cases of source blocks and images. The judge asks after each rest
//! if each of them stands where the persons put it.

use super::Step::*;
use super::cases::ORDERS;
use super::check::Case;
use super::check::Stats;
use super::*;

const A: &str = "a.outline";
const B: &str = "b.outline";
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
