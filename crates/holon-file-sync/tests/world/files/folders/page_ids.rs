//! The page of a file whose text names none: the rule of
//! `holon_api::page_slot`.

use std::pin::pin;
use std::task::Context;
use std::task::Poll;
use std::task::Waker;

use holon_api::PageHolder;
use holon_api::PageSlot;
use holon_api::link_parser::PageId as PathId;
use holon_api::page_slot;
use proptest::prelude::*;

use super::*;

/// The pages that stand in the store before the file comes: so many that went
/// to another path and kept their ids, and then the one at its path.
#[derive(Clone, Debug)]
struct Before {
    renamed: usize,
    here: bool,
    with_line: bool,
}

fn before() -> impl Strategy<Value = Before> {
    (0..3_usize, any::<bool>(), any::<bool>()).prop_map(|(renamed, here, with_line)| Before {
        renamed,
        here,
        with_line,
    })
}

fn id_at(path: &str, step: usize) -> EntityUri {
    (0..step).fold(page_of_folder(path), |taken, _| {
        let next = PathId::for_path_beside(path, &taken);
        next.expect("a path of titles").into_entity_uri()
    })
}

fn has_page(world: &mut Files, id: &EntityUri, title: &str, parent: EntityUri, line: bool) {
    let mut page = Block::new_text(id.clone(), parent, title);
    page.set_page(true);
    let below = Block::new_text(
        EntityUri::block(&format!("line-of-{}", id.id())),
        id.clone(),
        format!("a line of {title}"),
    );
    for block in [Some(page), line.then_some(below)].into_iter().flatten() {
        let place = match block.parent_id == root() {
            true => world.store.mem.last_place(),
            false => Place {
                parent: block.parent_id.clone(),
                after: None,
            },
        };
        let block = Box::new(StoredBlock { block, place });
        let create = BlockWrite::Create {
            block,
            moved_from: None,
        };
        world.store.change(&[], &[create]);
    }
    world.old_places.insert(id.clone());
}

fn stands_before(world: &mut Files, path: &str, before: &Before) {
    for n in 0..before.renamed {
        let title = ["x", "y"][n];
        has_page(world, &id_at(path, n), title, root(), before.with_line);
    }
    if before.here {
        let parent = match folder(path) {
            "" => root(),
            above => {
                has_page(world, &page_of_folder(above), above, root(), false);
                page_of_folder(above)
            }
        };
        let title = path.rsplit('/').next().unwrap();
        let id = id_at(path, before.renamed);
        has_page(world, &id, title, parent, before.with_line);
    }
    world.store.told.clear();
    world.store.saved = world.store.mem.clone();
    let store = world.store_view();
    world.ledger.accept(&store);
}

/// The id that `page_slot` gives in this store.
fn slot_id(world: &Files, path: &str) -> EntityUri {
    let parent = match folder(path) {
        "" => root(),
        above => page_of_folder(above),
    };
    let holder = |id: EntityUri| {
        let held = world.store.mem.blocks.get(&id).map(|page| PageHolder {
            title: page.title(),
            parent: page.parent_id.clone(),
        });
        std::future::ready(Ok(held))
    };
    let title = path.rsplit('/').next().unwrap();
    let found = pin!(page_slot(path, &parent, title, holder));
    match found.poll(&mut Context::from_waker(Waker::noop())) {
        Poll::Ready(Ok(PageSlot::Create(id) | PageSlot::Existing(id))) => id.into_entity_uri(),
        other => panic!("{other:?}"),
    }
}

fn page_of(world: &Files, file: &str) -> Option<EntityUri> {
    let mut rows = world.records.disk.files.iter();
    let row = rows.find(|row| row.file.as_str() == file && row.refusal.is_none());
    row.map(|row| row.page.clone())
}

/// The text of `g.outline` names the page of the path `n`, and `n.outline`
/// names none.
fn one_text_names_the_page_of_the_other_path(
    named_first: bool,
    between: &[Step],
    after: &[Step],
    org: bool,
    order: &'static [usize],
) -> Result<(), TestCaseError> {
    let named: &'static str = Box::leak(id_at("n", 0).id().to_string().into_boxed_str());
    let mut files = [
        NewFile("g.outline", Some(named)),
        NewFile("n.outline", None),
    ];
    if !named_first {
        files.reverse();
    }
    let [first, second] = files;
    let mut steps = vec![first];
    steps.extend(between);
    steps.push(second);
    steps.extend(after);
    let mut world = Files::new(org, order);
    let end = world.run(&steps);
    for (file, step) in [("g.outline", 0), ("n.outline", 1)] {
        let want = Some(id_at("n", step));
        prop_assert_eq!(page_of(&world, file), want, "the page of {}", file);
    }
    prop_assert!(end.is_ok(), "{:?}", end.err());
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(400))]

    /// Assures that a file without an id gets the page that the program before
    /// gave it, also after a stop, and that the run of the world loses no line of
    /// a page that the file takes. Each device has this id: only the path and the
    /// store give it.
    #[test]
    fn files_a_file_without_an_id_gets_the_page_of_its_path(
        path in proptest::sample::select(&["n", "f/n"][..]),
        before in before(),
        org: bool,
        order in proptest::sample::select(&ORDERS[..]),
        stop in proptest::option::of(0..30_usize),
        // The file is there before Holon wrote the files of its pages.
        early: bool,
    ) {
        let file: &'static str = match path { "n" => "n.outline", _ => N };
        let mut world = Files::new(org, order);
        world.no_hidden = true;
        stands_before(&mut world, path, &before);
        let want = slot_id(&world, path);
        let mut steps = vec![NewFile(file, None)];
        steps.extend(stop.map(Crash));
        let end = if early {
            world.start();
            for step in steps {
                world.step(step);
            }
            world.rest()
        } else {
            world.run(&steps)
        };
        prop_assert_eq!(page_of(&world, file), Some(want), "the page of {}", file);
        prop_assert!(end.is_ok(), "{:?}", end.err());
    }

    /// Assures that a file whose text names this id keeps its page when a file
    /// without an id comes later at the path that gave the id, also when Holon
    /// cannot read the first file at that time.
    #[test]
    fn files_the_page_that_a_text_names_is_not_the_one_of_a_new_file(
        broken: bool,
        org: bool,
        order in proptest::sample::select(&ORDERS[..]),
    ) {
        let breaks = |yes| Step::Unparsable("g.outline", yes);
        let (between, after) = match broken {
            true => (vec![breaks(true), Rest], vec![Rest, breaks(false)]),
            false => (vec![Rest], vec![]),
        };
        one_text_names_the_page_of_the_other_path(true, &between, &after, org, order)?;
    }

    /// Known red: Holon reads the file without an id first and gives it the page,
    /// so the file whose text names it is refused as a second one. No text is lost.
    #[test]
    #[ignore = "known red: Wait for a file that Holon has not read yet"]
    fn files_known_red_a_text_names_the_page_that_a_new_file_has(
        named_first: bool,
        between in proptest::option::of(proptest::sample::select(&[Go(1), Go(4)][..])),
        org: bool,
        order in proptest::sample::select(&ORDERS[..]),
    ) {
        one_text_names_the_page_of_the_other_path(named_first, between.as_slice(), &[], org, order)?;
    }
}

mod faults {
    fn red(fault: &str, test: &str) {
        let hits = std::env::temp_dir().join(format!("hits-{fault}"));
        _ = std::fs::remove_file(&hits);
        let child = std::process::Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "--nocapture",
                &format!("world::files::folders::page_ids::{test}"),
            ])
            .env("HOLON_PLANTED_FAULT", format!("holon-file-sync::{fault}"))
            .env("HOLON_PLANTED_FAULT_HITS", &hits)
            // A red on purpose leaves no saved case in the tree.
            .env("PROPTEST_DISABLE_FAILURE_PERSISTENCE", "1")
            .output()
            .unwrap();
        let out = String::from_utf8_lossy(&child.stdout);
        let ran = out.contains("running 1 test");
        let ends = Vec::from_iter(out.lines().filter(|l| l.contains(" red, one is")));
        let err = String::from_utf8_lossy(&child.stderr);
        let own = err.contains("Test failed: ") && err.contains(": the page of ");
        let err = err.lines().skip_while(|l| !l.contains("panicked")).take(3);
        println!("{ends:.400?}\n{:?}", Vec::from_iter(err));
        assert!(ran && hits.exists(), "ran {ran}, hit {}", hits.exists());
        assert!(!child.status.success(), "SURVIVES {fault} in {test}");
        assert!(own, "RED FOR ANOTHER REASON {fault} in {test}");
    }
    macro_rules! faults {
        ($($name:ident $fault:literal $test:literal)*) => {
            $(#[test] fn $name() { red($fault, $test) })*
        };
    }
    faults! {
        planted_elsewhere "a-new-file-gets-the-page-that-went-to-another-path" "files_a_file_without_an_id_gets_the_page_of_its_path"
        planted_named "a-new-file-gets-the-page-that-another-text-names" "files_the_page_that_a_text_names_is_not_the_one_of_a_new_file"
    }
}
