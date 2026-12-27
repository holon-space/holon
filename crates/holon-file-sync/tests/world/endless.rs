//! A text that Holon refuses comes to rest: no take-in of it runs again and
//! again.

use std::fmt::Debug;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;

use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::RngSeed;
use proptest::test_runner::TestRunner;

use super::calls::Kind;
use super::case::Action;
use super::case::SaveHow;
use super::disk::Fault;
use super::editors::HolonOp;
use super::editors::TextOp;
use super::fault_cases::holon;
use super::fault_cases::open;
use super::fault_cases::save;
use super::fault_cases::typed;
use super::places::To;
use super::property::Start;
use super::property::random_seed;
use super::property::run_drawn;

/// Each of `fixed`, then drawn cases.
pub fn fixed_and_drawn<S: Strategy>(
    fixed: impl IntoIterator<Item = S::Value>,
    drawn: &S,
    run: impl Fn(&S::Value) -> Result<(), String>,
) where
    S::Value: Debug,
{
    let red = Vec::from_iter((fixed.into_iter()).filter_map(|case| {
        let end = catch_unwind(AssertUnwindSafe(|| run(&case)));
        let why = end.unwrap_or_else(|_| Err("a panic".into())).err()?;
        Some(format!("{case:?}\n{why}"))
    }));
    assert!(red.is_empty(), "{} red: {}", red.len(), red.join("\n\n"));
    let seed = random_seed();
    println!("the seed of the cases: {seed}");
    let mut runner = TestRunner::new(Config {
        cases: Config::default().cases.div_ceil(4),
        failure_persistence: None,
        rng_seed: RngSeed::Fixed(seed),
        ..Config::default()
    });
    let result = runner.run(drawn, |case| run(&case).map_err(TestCaseError::fail));
    result.unwrap_or_else(|why| panic!("{why}"));
}

/// What the store does while the first saved text is taken in.
#[derive(Debug, Clone, Copy)]
enum Store {
    Hangs,
    /// It is slow, and so much time passes.
    Slow(u64),
    Answers,
}

/// A person saves a page, and its last text can be garbled or end in the middle
/// of a letter.
#[derive(Debug, Clone)]
struct Saves {
    org: bool,
    store: Store,
    second: bool,
    holon: bool,
    cut: bool,
    garbled: bool,
}

impl Saves {
    fn steps(&self) -> Vec<Action> {
        let mut steps = vec![Action::Rest, open(0), typed(0, TextOp::Edit, 0), save(0)];
        match self.store {
            Store::Hangs => steps.push(Action::ReleaseKind {
                kind: Kind::View,
                fault: Fault::Hang,
            }),
            Store::Slow(ms) => {
                steps.extend([Action::RunUntil(Kind::View), Action::Advance { ms }]);
            }
            Store::Answers => {}
        }
        if self.second {
            let comes = Action::Deliver {
                at: 0,
                double: false,
            };
            steps.extend([typed(0, TextOp::Edit, 1), save(0), comes]);
        }
        if self.holon {
            let saves = Action::RunUntil(Kind::Save);
            steps.extend([saves.clone(), holon(HolonOp::Edit, 0), saves]);
        }
        steps.extend(self.cut.then_some(Action::CutSlots));
        let last = match self.garbled {
            true => TextOp::Garble,
            false => TextOp::Edit,
        };
        steps.extend([typed(0, last, 1), save(0), Action::Settle]);
        steps
    }
}

/// Assures that Holon rests beside an earlier text of a page that waits behind
/// a cut one, and that no word of the two is lost.
#[test]
fn a_page_rests_when_its_last_text_is_cut_or_garbled() {
    let red = |garbled| Saves {
        org: false,
        store: Store::Hangs,
        second: true,
        holon: true,
        cut: true,
        garbled,
    };
    let stores = [
        Store::Hangs,
        Store::Slow(1_000),
        Store::Slow(10_000),
        Store::Answers,
    ];
    let drawn = (any::<[bool; 5]>(), prop::sample::select(stores.to_vec())).prop_map(
        |([org, second, holon, cut, garbled], store)| Saves {
            org,
            store,
            second,
            holon,
            cut,
            garbled,
        },
    );
    fixed_and_drawn([red(false), red(true)], &drawn, |saves| {
        run_drawn(saves.org, Start::Both, false, &saves.steps()).map(|_| ())
    });
}

/// The same behind many other steps, as the property drew them.
// Example, not a PBT: the property draws these steps; this pins one case of it.
#[test]
fn a_page_rests_when_a_cut_text_follows_many_steps() {
    let release = |kind, fault| Action::ReleaseKind { kind, fault };
    let behind = |n| TextOp::MoveBlock { n, to: To::Behind };
    let answer = Action::Answer {
        at: 0,
        pick: 0,
        agent: false,
        old: false,
    };
    let steps = [
        holon(HolonOp::SetTask, 0),
        Action::Sleep { ms: 1000 },
        Action::Undo { buffer: 2 },
        release(Kind::ReadSlot, Fault::Hang),
        Action::Save {
            buffer: 2,
            how: SaveHow::InPlace,
        },
        open(0),
        typed(0, TextOp::AddBlock(3), 0),
        save(0),
        Action::Settle,
        open(0),
        typed(0, behind(1), 0),
        holon(
            HolonOp::MoveBlock {
                n: 1,
                to: To::Behind,
            },
            0,
        ),
        save(0),
        answer.clone(),
        open(0),
        Action::FolderGone,
        open(0),
        release(Kind::ReadSlot, Fault::Before),
        Action::Holon {
            op: HolonOp::Move,
            at: 2,
            other: 1,
        },
        open(0),
        typed(0, TextOp::CutBlock(1), 0),
        save(0),
        Action::Settle,
        typed(0, TextOp::InsertCut, 0),
        save(0),
        release(Kind::View, Fault::Hang),
        Action::Deliver {
            at: 0,
            double: false,
        },
        Action::CutSlots,
        Action::RunUntil(Kind::Save),
        answer,
    ];
    let end = run_drawn(false, Start::PageOnly, false, &steps);
    assert!(end.is_ok(), "{}", end.unwrap_err());
}
