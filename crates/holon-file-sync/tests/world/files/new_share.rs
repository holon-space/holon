//! A page that somebody shared after the last sync, and that this device
//! cannot load yet, beside a new line in the file of another page.

use proptest::prelude::*;

use super::super::endless::fixed_and_drawn;
use super::cases::ORDERS;
use super::*;

const A: &str = "a.outline";

/// The page arrives, and `typed` calls later a person types a new line into
/// a.outline. The page loads `loads` calls after that, `None`: when all rests.
#[derive(Debug, Clone)]
struct Away {
    org: bool,
    order: &'static [usize],
    typed: usize,
    loads: Option<usize>,
}

fn has(view: &View, page: &str, word: &str) -> bool {
    view.get(page)
        .is_some_and(|page| page.iter().any(|line| line.text.contains(word)))
}

impl Away {
    fn run(&self) -> Result<(), String> {
        let mut files = Files::new(self.org, self.order);
        files.start();
        files.rest().map_err(|why| format!("{why:?}"))?;

        files.step(Step::NewPage("shared"));
        let page = format!("p{}", files.pages);
        let id = EntityUri::block(&page);
        let text = files.store_view()[&page][0].text.clone();
        files.store.shares(&id);
        let ids = files
            .store
            .mem
            .subtree(&id)
            .into_iter()
            .map(|line| line.block.id);
        files.store.mem.not_loaded = ids.chain([id]).collect();
        files.store.new_share_away = true;

        files.step(Step::Go(self.typed));
        let before = words_in(files.disk.text(A).expect("a page has this file"));
        files.step(Step::Edit(A, Op::Add, 0));
        let after = words_in(files.disk.text(A).expect("a page has this file"));
        let typed = after
            .difference(&before)
            .next()
            .expect("a new word")
            .clone();

        match self.loads {
            Some(calls) => files.step(Step::Go(calls)),
            None => {
                files.pass(REST);
                let jobs = files.seen().jobs;
                if !has(&files.store_view(), "p1", &typed) || jobs > judge::MOST_JOBS {
                    let trace = files.trace.join("\n");
                    return Err(format!("{typed} waits for the page, {jobs} jobs\n{trace}"));
                }
            }
        }
        files.store.new_share_away = false;
        files.store.mem.not_loaded.clear();
        let end = files.rest().map_err(|why| format!("{why:?}"))?;

        let views = [files.store_view(), files.files_view()];
        let stands = |view: &View| has(view, "p1", &typed) && has(view, &page, &text);
        match views.iter().all(stands) && end.notices.is_empty() {
            true => Ok(()),
            false => Err(format!("{typed} or {text} is missing: {end:#?}")),
        }
    }
}

/// Assures that a job asks the store a bounded number of times for the id of a
/// new line while a share that can hold each id is not loaded, that the line
/// comes in meanwhile, and that the shared page gets its file after it loads.
#[test]
fn files_a_new_line_comes_in_while_a_new_shared_page_is_not_loaded() {
    let fixed = [false, true].into_iter().flat_map(|org| {
        [None, Some(0), Some(4), Some(12)].map(|loads| Away {
            org,
            order: ORDERS[0],
            typed: 0,
            loads,
        })
    });
    let drawn = (
        any::<bool>(),
        prop::sample::select(&ORDERS[..]),
        0..=20_usize,
        prop::option::weighted(0.7, 0..=40_usize),
    )
        .prop_map(|(org, order, typed, loads)| Away {
            org,
            order,
            typed,
            loads,
        });
    fixed_and_drawn(fixed, &drawn, Away::run);
}
