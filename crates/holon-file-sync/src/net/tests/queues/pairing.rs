//! The first start of a device whose files are there and whose database is
//! empty: no file has a record.

use super::*;

#[derive(Debug, Clone)]
struct Case {
    pages: usize,
    /// A page whose id stands in a second file too, and whether the path of
    /// that file comes first.
    twin: Option<(usize, bool)>,
    /// Bit `n`: the user edits page `n`.
    edited: u8,
    /// So many jobs end before the edit. `None`: it comes before the listing.
    after: Option<usize>,
    /// The user edits them again in each round.
    again: bool,
}

fn twin_of(n: usize, first: bool) -> FileKey {
    let before_or_after = if first { "a" } else { "z" };
    file_key(&format!("{before_or_after}{n:05}.org"))
}

impl World {
    /// Nothing ended yet, not even the listing.
    pub(super) fn without_records(files: impl Iterator<Item = FileKey>) -> Self {
        let disk = files.map(|file| (file, shown("A", 1))).collect();
        Self::loaded(Vec::new(), disk, Vec::new())
    }
}

fn the_files_of_edited_pages_go_first(case: &Case) {
    let twin = case.twin.map(|(n, first)| twin_of(n, first));
    let files = (0..case.pages).map(file_of).chain(twin.clone());
    let mut world = World::without_records(files);
    let edited: Vec<usize> = (0..case.pages).filter(|n| bit(case.edited, *n)).collect();
    let pages: Vec<PageId> = edited.iter().copied().map(page_of).collect();
    let mut edit_at = None;
    // Beside each file at most four writes go.
    let rounds = 5 * world.disk.len() + 4;
    let edit_round = case.after.map_or(0, |after| after + 1);
    for round in 0..=edit_round + rounds {
        if round == 1 {
            world.settle();
        }
        if round == edit_round || (case.again && round > edit_round) {
            edit_at.get_or_insert(world.jobs.len());
            if !pages.is_empty() {
                world.pages_change(pages.clone());
            }
        }
        if round > 0 {
            world.settle();
            world.end_job();
            world.settle();
        }
    }
    let edit_at = edit_at.expect("a round of the edit");
    let table = || {
        format!(
            "edit at {edit_at}: {:?}\n{}",
            world.jobs,
            world.hand.table()
        )
    };

    let first_take_in = |file: &FileKey| {
        let takes = |j: &Start| j.transition == TAKE_IN && j.subject == file.as_str();
        let at = world.jobs.iter().position(takes);
        at.unwrap_or_else(|| panic!("{file:?} waits for ever: {}", table()))
    };
    let mut first: BTreeMap<&FileKey, usize> = BTreeMap::new();
    for file in world.disk.keys() {
        first.insert(file, first_take_in(file));
    }
    let is_edited = |file: &FileKey| edited.contains(&number_of(file));
    // The second file of a page waits until the record of the first one is
    // saved, so one other file can go right after a job of the page.
    let goes_meanwhile = |other_at: usize, file: &FileKey, at: usize| {
        let n = number_of(file);
        other_at + 1 == at
            && other_at.checked_sub(1).is_some_and(|before| {
                let Start {
                    transition,
                    subject,
                    ..
                } = &world.jobs[before];
                if transition == TAKE_IN {
                    number_of(&file_key(subject)) == n
                } else {
                    subject == page_of(n).as_str()
                }
            })
    };
    for (file, at) in first.iter().filter(|(file, _)| is_edited(file)) {
        let before = (first.iter())
            .filter(|(other, at)| !is_edited(other) && **at >= edit_at)
            .find(|(_, other_at)| *other_at < at && !goes_meanwhile(**other_at, file, *at));
        assert!(
            before.is_none(),
            "{file:?} waited for {before:?}: {}",
            table()
        );
    }
    if let (Some(twin), Some((n, twin_first))) = (&twin, case.twin) {
        assert_eq!(
            first[twin] < first[&file_of(n)],
            twin_first,
            "not in the order of the paths: {}",
            table()
        );
    }
}

#[test]
fn without_records_the_file_of_an_edited_page_leaves_the_backlog() {
    let case = |pages, twin, edited, after, again| Case {
        pages,
        twin,
        edited,
        after,
        again,
    };
    for_each_case(
        64,
        vec![
            // The edited page waits last.
            case(8, None, 0b1000_0000, Some(1), false),
            case(8, None, 0b1000_0000, None, false),
            // Three pages are edited all the time, five wait.
            case(8, None, 0b1110_0000, Some(0), true),
            case(6, Some((5, false)), 0b10_0000, Some(1), false),
            case(6, Some((5, true)), 0b10_0000, Some(1), false),
            // The second file waits for the take-in of the first, or for a
            // write.
            case(2, Some((0, false)), 0b1, None, false),
            case(4, Some((0, false)), 0b1, Some(2), false),
        ],
        (2..=8_usize).prop_flat_map(|pages| {
            (
                Just(pages),
                prop::option::of((0..pages, any::<bool>())),
                any::<u8>(),
                prop::option::of(0..=pages),
                any::<bool>(),
            )
                .prop_map(|(pages, twin, edited, after, again)| Case {
                    pages,
                    twin,
                    edited,
                    after,
                    again,
                })
        }),
        |case| the_files_of_edited_pages_go_first(&case),
    );
}
