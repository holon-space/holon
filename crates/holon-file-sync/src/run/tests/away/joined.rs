//! A device joined another one: the store is the one of the owner, the files
//! are still the old ones of this device.

use proptest::prelude::*;
use proptest::test_runner::TestError;
use proptest::test_runner::TestRunner;

use super::*;

#[derive(Debug, Clone, Copy, PartialEq)]
enum Records {
    Missing,
    OfTheOldStore,
    Damaged,
}

/// The word of one line at the last sync, in the file and in the joined store.
type Line = [Option<u8>; 3];

struct Joined(Pages);

#[async_trait]
impl StorePort for Joined {
    async fn view(&self, wants: &Wants) -> Result<StoreView, EndNotKnown> {
        let mut view = self.0.view(wants).await?;
        // Nothing proves a deletion in a store that lacks the known version.
        for line in view.lines.values_mut() {
            if self.0.world.older && *line == LineNow::Deleted {
                *line = LineNow::NotHeld;
            }
        }
        Ok(view)
    }

    async fn apply(&self, change: StoreChange) -> Result<Applied, EndNotKnown> {
        self.0.apply(change).await
    }

    async fn apply_decided(
        &self,
        wants: &Wants,
        decide: DecideUnderLock,
    ) -> Result<Option<Applied>, EndNotKnown> {
        self.0.apply_decided(wants, decide).await
    }

    async fn save(&self, doc: &StoreDoc) -> Result<ChangeNo, Reason> {
        StorePort::save(&self.0, doc).await
    }

    async fn old_lines(&self, moved: &[MovedFrom]) -> Result<Vec<OldLine>, EndNotKnown> {
        self.0.old_lines(moved).await
    }
}

fn id(n: usize) -> LineId {
    EntityUri::block(&format!("x{n}"))
}

fn word(n: usize, word: u8) -> String {
    format!("w{n}v{word}")
}

fn page(lines: &[Line], side: usize) -> &'static str {
    let mut text = "page block:p1\n".to_string();
    for (n, line) in lines.iter().enumerate() {
        if let Some(v) = line[side] {
            text += &format!("{} {{x{n}}}\n", word(n, v));
        }
    }
    text.leak()
}

/// The first read of the file after the join: the changes of the store and the
/// kept copies.
fn read(records: Records, lines: &[Line]) -> (Vec<BlockWrite>, Vec<Arc<str>>) {
    let mut pages = Pages::new(text(page(lines, 1)), &[page(lines, 2)]);
    pages.world.older = records != Records::Missing;
    pages.world.joined = true;
    let record = match records {
        Records::Missing => None,
        Records::OfTheOldStore => Some(synced(page(lines, 0), None)),
        Records::Damaged => Some(FileRecord {
            base: Base::NotKnown(Reason("damaged".into())),
            ..synced(page(lines, 0), None)
        }),
    };
    let joined = Joined(pages);
    let mut run = joined.0.world.job(Job::TakeIn(file()), record.as_ref());
    run.ports.store = &joined;
    let end = now(run.finish());
    assert!(end.after.is_some(), "{end:?}");
    let applied = joined.0.world.applied.lock().expect("no panic");
    let writes = applied.iter().flat_map(|c| c.writes.clone()).collect();
    let copies = joined.0.world.copies.lock().expect("no panic").clone();
    (writes, copies)
}

/// Each kind of records is run to its end, so one red does not hide another.
fn each(check: impl Fn(&[Line], &[BlockWrite], &[Arc<str>]) -> Result<(), TestCaseError>) {
    let word = || proptest::option::of(0..3u8);
    let line = (word(), word(), word()).prop_map(|(base, file, store)| [base, file, store]);
    let drawn = proptest::collection::vec(line, 1..=4);
    let mut red = Vec::new();
    for records in [Records::Missing, Records::OfTheOldStore, Records::Damaged] {
        let end = TestRunner::default().run(&drawn, |lines| {
            let (writes, copies) = read(records, &lines);
            check(&lines, &writes, &copies)
        });
        match end {
            Ok(()) => {}
            Err(TestError::Fail(why, lines)) => {
                let (writes, copies) = read(records, &lines);
                red.push(format!(
                    "{records:?} [last sync, file, store] {lines:?}: {why}\n  WRITES {writes:?}\n  COPIES {copies:?}"
                ));
            }
            Err(e) => panic!("{records:?}: {e}"),
        }
    }
    assert!(red.is_empty(), "RED {}\n{}", red.len(), red.join("\n"));
}

#[test]
fn a_line_that_only_the_joined_store_has_stays() {
    each(|lines, writes, _| {
        for (n, line) in lines.iter().enumerate() {
            let only_there = matches!(line, [None, None, Some(_)]);
            prop_assert!(
                !only_there || !writes.contains(&BlockWrite::Delete(id(n))),
                "x{n} is deleted"
            );
        }
        Ok(())
    });
}

#[test]
fn a_line_that_the_last_sync_has_and_the_file_lacks_stays_in_the_joined_store() {
    each(|lines, writes, _| {
        for (n, line) in lines.iter().enumerate() {
            let lacks = matches!(line, [Some(_), None, Some(_)]);
            prop_assert!(
                !lacks || !writes.contains(&BlockWrite::Delete(id(n))),
                "x{n} is deleted"
            );
        }
        Ok(())
    });
}

#[test]
fn the_text_of_the_joined_store_stands_and_the_one_of_the_file_is_kept() {
    each(|lines, writes, copies| {
        for (n, line) in lines.iter().enumerate() {
            let (Some(of_file), Some(of_store)) = (line[1], line[2]) else {
                continue;
            };
            let content = BlockWriteField::Content;
            let is_set = writes.iter().any(
                |w| matches!(w, BlockWrite::SetField { block, field, .. } if *block == id(n) && *field == content),
            );
            prop_assert!(!is_set, "x{n} of the store is replaced");
            let kept = copies.iter().any(|copy| copy.contains(&word(n, of_file)));
            prop_assert!(
                of_file == of_store || kept,
                "x{n} of the file is in no copy"
            );
        }
        Ok(())
    });
}

#[test]
fn a_line_that_only_the_file_has_gets_into_the_joined_store() {
    each(|lines, writes, copies| {
        for (n, line) in lines.iter().enumerate() {
            let (Some(of_file), None) = (line[1], line[2]) else {
                continue;
            };
            let made = writes
                .iter()
                .any(|w| matches!(w, BlockWrite::Create { block, .. } if block.block.id == id(n)));
            let kept = copies.iter().any(|copy| copy.contains(&word(n, of_file)));
            prop_assert!(made || kept, "x{n} is lost");
        }
        Ok(())
    });
}
