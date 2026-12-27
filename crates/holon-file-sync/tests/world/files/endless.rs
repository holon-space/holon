//! A second file of a page that Holon refuses comes to rest beside an edit of
//! the page.

use proptest::prelude::*;

use super::super::endless::fixed_and_drawn;
use super::super::oracle::copied_words;
use super::cases::ORDERS;
use super::*;

const A: &str = "a.outline";
const D: &str = "d.outline";

/// Why nobody takes the copy as a page.
#[derive(Debug, Clone, Copy)]
enum Refused {
    NoPage,
    Unreadable,
    OnlySecond,
}

/// A person copies the file of a page and types into the copy, `go` steps
/// later. Then the page changes in Holon, and the copy is refused.
#[derive(Debug, Clone)]
struct Copied {
    org: bool,
    order: &'static [usize],
    go: usize,
    hang: bool,
    holon: Option<Op>,
    refused: Refused,
}

impl Copied {
    fn run(&self) -> Result<(), String> {
        let mut files = Files::new(self.org, self.order);
        files.start();
        files.rest().map_err(|why| format!("{why:?}"))?;
        for step in [
            Step::CopyFile(A, D),
            Step::Go(self.go),
            Step::Edit(D, Op::Append, 0),
        ] {
            files.step(step);
        }
        let earlier = words_in(files.disk.text(D).expect("the copy is there"));
        let refused = match self.refused {
            Refused::NoPage => Some(Step::Unparsable(D, true)),
            Refused::Unreadable => Some(Step::Readable(D, false)),
            Refused::OnlySecond => None,
        };
        let edit = self.holon.map(|op| Step::Holon("p1", op, 0));
        for step in (self.hang.then_some(Step::Hang).into_iter())
            .chain(edit)
            .chain(refused)
        {
            files.step(step);
        }
        let end = files.rest().map_err(|why| format!("{why:?}"))?;
        let mut stand = copied_words(&files.disk, &end.notices, &BTreeSet::new());
        stand.extend(end.files.values().flat_map(|file| words_in(&file.text)));
        let lines = end.store.values().flatten();
        stand.extend(lines.flat_map(|line| words_in(&line.text)));
        let lost = Vec::from_iter(earlier.difference(&stand));
        match lost.is_empty() {
            true => Ok(()),
            false => Err(format!("{lost:?} of the copy stand nowhere: {end:#?}")),
        }
    }
}

/// Assures that no take-in of a refused copy runs again and again after the
/// page changed, and that the words typed into the copy stand somewhere.
#[test]
fn files_a_refused_copy_rests_when_its_page_changes() {
    let red = [
        (false, 7),
        (false, 8),
        (false, 9),
        (true, 3),
        (true, 8),
        (true, 9),
    ];
    let red = red.map(|(hang, go)| Copied {
        org: false,
        order: ORDERS[0],
        go,
        hang,
        holon: Some(Op::Append),
        refused: Refused::NoPage,
    });
    let drawn = (
        any::<[bool; 2]>(),
        prop::sample::select(&ORDERS[..]),
        0..=10_usize,
        prop::option::weighted(
            0.8,
            prop::sample::select(vec![Op::Append, Op::Replace, Op::Add]),
        ),
        prop::sample::select(vec![
            Refused::NoPage,
            Refused::Unreadable,
            Refused::OnlySecond,
        ]),
    )
        .prop_map(|([org, hang], order, go, holon, refused)| Copied {
            org,
            order,
            go,
            hang,
            holon,
            refused,
        });
    fixed_and_drawn(red, &drawn, Copied::run);
}
