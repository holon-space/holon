//! The lists of a line that the store keeps without their order.

use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use super::*;
use crate::store_port::BlockWrite;

const LISTS: [&str; 3] = ["requires", "advice_suppressed", "contributes_to"];

/// As [`MarkedLines`], and it shows each of [`LISTS`] as `text name=b,a {id}`.
struct ListLines;

impl Format for ListLines {
    fn version(&self) -> FormatVersion {
        MarkedLines.version()
    }

    fn writes(&self, file: &FileKey) -> bool {
        MarkedLines.writes(file)
    }

    fn parse(&self, file: &FileKey, text: &str) -> Result<Parsed, Reason> {
        MarkedLines.parse(file, text)
    }

    fn render(&self, file: &FileKey, blocks: &[StoredBlock]) -> Result<Rendered, Reason> {
        let mut blocks = blocks.to_vec();
        for StoredBlock { block, .. } in &mut blocks {
            let lists = [
                &block.requires,
                &block.advice_suppressed,
                &block.contributes_to,
            ];
            let shown: String = (LISTS.iter().zip(lists))
                .filter(|(_, list)| !list.is_empty())
                .map(|(name, list)| {
                    let ids: Vec<&str> = list.iter().map(|u| u.id()).collect();
                    format!(" {name}={}", ids.join(","))
                })
                .collect();
            block.content += &shown;
        }
        MarkedLines.render(file, &blocks)
    }

    fn ids_in(&self, text: &str) -> BTreeSet<LineId> {
        MarkedLines.ids_in(text)
    }

    fn follows(&self, file: &FileKey, text: &str) -> Follows {
        MarkedLines.follows(file, text)
    }

    fn is_layout(&self, property: &str) -> bool {
        MarkedLines.is_layout(property)
    }

    fn page_file(&self, titles: &[&str]) -> Result<FileKey, Reason> {
        MarkedLines.page_file(titles)
    }

    fn collision_key(&self, file: &FileKey) -> String {
        MarkedLines.collision_key(file)
    }

    fn shipped(&self, page: &PageId) -> Option<Arc<str>> {
        MarkedLines.shipped(page)
    }
}

#[derive(Debug, Clone)]
struct Case {
    name: &'static str,
    /// The list in the last sync, which the store gives sorted.
    list: Vec<&'static str>,
    /// Holon changed the other line.
    edited: bool,
    /// Holon added this id to the list.
    holon_adds: Option<&'static str>,
    /// The person wrote this list in place of the old one.
    person: Vec<&'static str>,
}

fn page_text(name: &str, list: &[&str], other: &str) -> String {
    format!(
        "page block:p1\none {name}={} {{l}}\n{other} {{m}}",
        list.join(",")
    )
}

fn sorted(list: &[&str]) -> Vec<String> {
    let ids: BTreeSet<_> = list.iter().map(|id| id.to_string()).collect();
    ids.into_iter().collect()
}

/// A page whose store has `list` and `other`.
fn world(name: &str, list: &[String], other: &str, disk: &str) -> World {
    let held = format!("one {name}={}\n{other}", list.join(","));
    World {
        format: &ListLines,
        ..World::new(text(disk), &[(p1(), held.leak())])
    }
}

fn check(case: &Case) {
    let Case {
        name, list, person, ..
    } = case;
    let base = page_text(name, list, "two");
    let record = synced(&base, None);
    let other = if case.edited { "new" } else { "two" };
    let now: Vec<_> = list.iter().copied().chain(case.holon_adds).collect();
    let store = sorted(&now);

    let written = world(name, &store, other, &base);
    written.run(Job::WriteOut(p1()), Some(&record));
    let store: Vec<&str> = store.iter().map(String::as_str).collect();
    let wanted = if case.holon_adds.is_some() {
        &store
    } else {
        list
    };
    let disk = shown_text(&written.disk.lock().expect("no panic")).expect("a text");
    assert_eq!(*disk.text, *page_text(name, wanted, other), "{case:?}");

    let taken = world(name, &sorted(list), "two", &page_text(name, person, "two"));
    taken.run(Job::TakeIn(file()), Some(&record));
    let applied = taken.applied.lock().expect("no panic");
    let writes: Vec<_> = applied.iter().flat_map(|c| &c.writes).cloned().collect();
    let ids = |ids: Vec<String>| {
        let ids = ids.iter().map(|id| EntityUri::block(id).to_string());
        holon_api::Value::Array(ids.map(holon_api::Value::String).collect())
    };
    let wanted = (sorted(person) != sorted(list)).then(|| BlockWrite::SetField {
        block: EntityUri::block("l"),
        field: holon_api::BlockWriteField::parse(name).expect("a field"),
        value: Some(ids(sorted(person))),
    });
    assert_eq!(writes, Vec::from_iter(wanted), "{case:?}");
    let copies = taken.copies.lock().expect("no panic");
    assert!(copies.is_empty(), "{case:?}: {copies:?}");
}

fn drawn() -> impl Strategy<Value = Case> {
    let list = || {
        let ids = prop::sample::subsequence(vec!["a", "b", "c", "d"], 1..=4);
        ids.prop_shuffle()
    };
    let adds = prop::option::of(Just("e"));
    let all = (
        prop::sample::select(&LISTS[..]),
        list(),
        any::<bool>(),
        adds,
        list(),
    );
    all.prop_map(|(name, list, edited, holon_adds, person)| Case {
        name,
        list,
        edited,
        holon_adds,
        person,
    })
}

/// Assures that a list in another order than the one of the store is no edit
/// and no reason to write the file, and that another set of ids is both.
#[test]
fn the_order_of_a_list_that_the_store_does_not_keep_is_no_change() {
    for name in LISTS {
        for person in [["a", "b"].as_slice(), &["b", "a"], &["c", "b", "a"], &["b"]] {
            for holon_adds in [None, Some("e")] {
                check(&Case {
                    name,
                    list: vec!["b", "a"],
                    edited: false,
                    holon_adds,
                    person: person.to_vec(),
                });
            }
        }
    }
    TestRunner::default()
        .run(&drawn(), |case| {
            check(&case);
            Ok(())
        })
        .unwrap_or_else(|e| panic!("{e}"));
}
