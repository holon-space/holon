//! Runs of whole cases: which classes of red there are, how much was compared,
//! and what the steps did.

use std::cell::Cell;
use std::cell::RefCell;
use std::panic::AssertUnwindSafe;
use std::panic::catch_unwind;
use std::sync::Once;

use super::judge::Same;
use super::*;

thread_local! {
    static IN_A_CASE: Cell<bool> = const { Cell::new(false) };
    pub static PANIC_AT: RefCell<String> = const { RefCell::new(String::new()) };
}

/// The panics of a case are its result: no text on the screen. Those of other
/// tests go to the hook that was there.
fn quiet_panics() {
    static ONCE: Once = Once::new();
    ONCE.call_once(|| {
        let others = std::panic::take_hook();
        std::panic::set_hook(Box::new(move |info| {
            if IN_A_CASE.get() {
                PANIC_AT.set(info.location().unwrap().to_string());
            } else {
                others(info);
            }
        }));
    });
}

pub const WAITS: &str = "WAITS FOR THE JOIN";
const KNOWN_ORDER: &str = "KNOWN: ORDER";

/// A panic of the case is its result.
pub fn silent<T>(case: impl FnOnce() -> T) -> std::thread::Result<T> {
    quiet_panics();
    IN_A_CASE.set(true);
    let end = catch_unwind(AssertUnwindSafe(case));
    IN_A_CASE.set(false);
    end
}

#[derive(Debug, Clone)]
pub struct Case {
    pub org: bool,
    /// The store merges the texts of a line.
    pub merges: bool,
    pub orders: Vec<Vec<usize>>,
    pub steps: Vec<Step>,
}

#[derive(Debug, Clone)]
pub struct Red {
    /// Reds of one class have one reason, as far as a program can tell.
    pub class: String,
    pub why: String,
    pub trace: Vec<String>,
}

/// The card of the core that a red waits for. Such reds are counted, and the
/// case goes on.
pub fn waits_for(_: &(u8, String)) -> Option<&'static str> {
    None
}

fn class_of(broken: &Broken) -> String {
    if broken.iter().all(|(_, why)| why.starts_with(judge::ORDER)) {
        return KNOWN_ORDER.into();
    }
    let rules: BTreeSet<u8> = broken.iter().map(|(rule, _)| *rule).collect();
    format!("RULES {rules:?}")
}

/// Not compared; the end of each order is judged.
pub const TYPED_IN_ONE: &str = "a person could type a word in one of the two orders only";

/// How the ends of two orders of one case were compared.
#[derive(Debug, Clone, Default)]
pub struct Compared {
    pub full: u64,
    words: u64,
    not: u64,
    /// The differences that ORDERFREE1987 permits.
    pub but: BTreeMap<String, u64>,
}

impl Compared {
    /// Whether each of these reasons came in at most a quarter of the
    /// comparisons.
    pub fn seldom_excused(&self) -> bool {
        let all = self.full + self.words + self.times(judge::OTHER_ACTS);
        [judge::OTHER_ACTS, judge::OTHER_FOLDER, judge::OTHER_MOMENT]
            .iter()
            .all(|what| 4 * self.times(what) <= all)
    }

    pub fn times(&self, what: &str) -> u64 {
        self.but.get(what).copied().unwrap_or(0)
    }
}

#[derive(Debug, Default)]
pub struct Stats {
    pub runs: u64,
    pub green: u64,
    pub compared: Compared,
    /// The cases in which no call and no time passes between two steps, and
    /// those of them that were compared in full.
    pub at_once: (u64, u64),
    /// What the steps did, and what stands at the ends.
    pub done: BTreeMap<String, u64>,
    pub excused: BTreeMap<String, u64>,
    /// The end of the trace of the last run.
    pub last_trace: Vec<String>,
    /// What stood when the last run broke a rule.
    pub last_broken: Option<Seen>,
    /// Of each class the count and the case with the fewest steps.
    pub reds: BTreeMap<String, (u64, Case, Red)>,
}

fn add(to: &mut BTreeMap<String, u64>, more: impl IntoIterator<Item = (String, u64)>) {
    for (what, count) in more {
        *to.entry(what).or_default() += count;
    }
}

/// The words that a person sees at the end of a case.
fn ends(seen: &Seen) -> impl Iterator<Item = String> {
    let notices = seen.notices.iter().map(|n| {
        let what = format!("{:?}", n.what);
        let end = what.find([' ', '{']).unwrap_or(what.len());
        format!("END notice {}", &what[..end])
    });
    let for_safety = (seen.notices.iter())
        .filter(|n| {
            matches!(
                &n.what,
                What::KeptCopy {
                    page: Some(PageOfCopy::HasBoth(_)),
                    ..
                }
            )
        })
        .map(|_| "END copy for safety".to_string());
    let notices = notices.chain(for_safety);
    let there = |page: &str| seen.store.contains_key(page);
    let of = |line: &Line| {
        line.id
            .as_ref()
            .and_then(|id| id.strip_prefix('l')?.parse().ok())
    };
    let moved = |page: &str, own: std::ops::RangeInclusive<u8>| {
        let lines = seen.store.get(page).into_iter().flatten();
        lines
            .filter_map(of)
            .any(|n: u8| n <= 6 && !own.contains(&n))
    };
    let of_a_person = |page: &str| page.starts_with('p') && page[1..].parse::<u8>().is_ok();
    let made = |page: &str| page != "p1" && page != "p2";
    let names = ["a.outline", "b.outline"];
    let at_home = names.iter().filter(|n| seen.files.contains_key(**n));
    let ends = [
        ("END one kept copy", seen.kept.len() == 1),
        ("END more kept copies", seen.kept.len() > 1),
        ("END a page went", !there("p1") || !there("p2")),
        (
            "END a line is on another page",
            moved("p1", 1..=3) || moved("p2", 4..=6),
        ),
        (
            "END a file has another name",
            at_home.count() < ["p1", "p2"].iter().filter(|p| there(p)).count(),
        ),
        (
            "END a page is new in Holon",
            seen.store
                .keys()
                .any(|page| made(page) && of_a_person(page)),
        ),
        (
            "END a new file has a page",
            seen.store.keys().any(|page| !of_a_person(page)),
        ),
    ];
    let ends = ends.into_iter().filter(|(_, is)| *is);
    notices.chain(ends.map(|(what, _)| what.to_string()))
}

impl Stats {
    pub fn run(&mut self, case: &Case, order: &[usize]) -> Result<Seen, Red> {
        let mut files = Files::new(case.org, order);
        files.merges(case.merges);
        let end = silent(|| files.run(&case.steps));
        self.runs += 1;
        add(&mut self.done, std::mem::take(&mut files.done));
        let excused = std::mem::take(&mut files.excused);
        add(
            &mut self.excused,
            excused.into_iter().map(|(what, n)| (what.to_string(), n)),
        );
        for (what, why) in std::mem::take(&mut files.waits) {
            let red = Red {
                class: format!("{WAITS}: {what}"),
                why,
                trace: Vec::new(),
            };
            self.red(1, case.clone(), red);
        }
        let last = files.trace.len().saturating_sub(700);
        self.last_trace = files.trace[last..].to_vec();
        let red = |class: String, why: String| {
            let mut trace = self.last_trace.clone();
            for name in files.disk.names.keys() {
                trace.push(format!("AT THE END {name}: {:?}", files.disk.text(name)));
            }
            trace.push(format!("AT THE END the store: {:?}", files.store_view()));
            Red { class, why, trace }
        };
        match end {
            Ok(Ok(seen)) => {
                self.green += 1;
                add(&mut self.done, ends(&seen).map(|end| (end, 1)));
                Ok(seen)
            }
            Ok(Err(broken)) => {
                self.last_broken = Some(files.seen());
                let why = broken
                    .iter()
                    .map(|(rule, why)| format!("\n  {rule}: {why}"));
                Err(red(class_of(&broken), why.collect()))
            }
            Err(panic) => {
                let text = (panic.downcast_ref::<String>().cloned())
                    .or(panic.downcast_ref::<&str>().map(|s| s.to_string()))
                    .expect("a panic has a text");
                let class = match text.strip_prefix("not yet implemented: ") {
                    Some(what) => format!("{WAITS}: {what}"),
                    None if text.ends_with("ends while a save holds its record") => {
                        format!("{WAITS}: netsave")
                    }
                    None => format!("PANIC at {}", PANIC_AT.take()),
                };
                Err(red(class, text))
            }
        }
    }

    /// The case in each of its orders; the first red ends it.
    pub fn try_case(&mut self, case: &Case) -> Result<(), Red> {
        let no_two_alike = |step: &Step| {
            matches!(
                step,
                Step::Lose
                    | Step::Hang
                    | Step::HangLanding
                    | Step::HangEnds(_)
                    | Step::Crash(_)
                    | Step::CrashOldRecords(_)
            )
        };
        let full = self.compared.full;
        // One order alone has nothing to be compared with.
        let at_once = case.orders.len() > 1
            && !(case.steps.iter()).any(|s| {
                matches!(
                    s,
                    Step::Go(_) | Step::Wait(_) | Step::Types(_) | Step::SaveAgain { .. }
                )
            });
        self.at_once.0 += u64::from(at_once);
        let compares = !case.steps.iter().any(no_two_alike);
        let mut first: Option<(Seen, u64)> = None;
        for order in &case.orders {
            let before = self.typed_nothing();
            let seen = self.run(case, order)?;
            let typed_nothing = self.typed_nothing() - before;
            let Some((first, of_first)) = &first else {
                first = Some((seen, typed_nothing));
                continue;
            };
            if !compares {
                self.compared.not += 1;
                continue;
            }
            // The line was not in the store at that moment of one order, so the
            // person did not do the same in both.
            if planted_faults::fault!(
                "holon-file-sync::judge-orders-with-another-typed-word-are-compared",
                typed_nothing != *of_first,
                false
            ) {
                *(self.compared.but).entry(TYPED_IN_ONE.into()).or_default() += 1;
                continue;
            }
            match judge::same_end(first, &seen) {
                Ok(Same::Words) => self.compared.words += 1,
                Ok(Same::All) => self.compared.full += 1,
                Ok(Same::But(what)) => {
                    if what == judge::OTHER_MOMENT {
                        println!("OTHER_MOMENT came in {case:?}");
                    }
                    self.compared.full += u64::from(what != judge::OTHER_ACTS);
                    *self.compared.but.entry(what.into()).or_default() += 1;
                }
                Err(why) => {
                    return Err(Red {
                        class: "RULES {8}".into(),
                        why,
                        trace: [&case.orders[0], order]
                            .into_iter()
                            .flat_map(|order| {
                                let mut files = Files::new(case.org, order);
                                files.merges(case.merges);
                                let end = files.run(&case.steps);
                                assert!(end.is_ok(), "it was green before");
                                files.trace.insert(0, format!("ORDER {order:?}"));
                                files.trace
                            })
                            .collect(),
                    });
                }
            }
        }
        self.at_once.1 += u64::from(at_once && self.compared.full > full);
        Ok(())
    }

    pub fn case(&mut self, case: &Case) {
        if let Err(red) = self.try_case(case) {
            self.red_case(case, red);
        }
    }

    pub fn red_case(&mut self, case: &Case, red: Red) {
        println!("REDCASE {}: {case:?} WHY {:?}", red.class, red.why);
        if ["RULES {1}", "RULES {1,"]
            .iter()
            .any(|one| red.class.starts_with(one))
        {
            println!("A WORD IS LOST: {case:?}{}", red.why);
        }
        self.red(1, case.clone(), red);
    }

    pub fn red(&mut self, count: u64, case: Case, red: Red) {
        let class = red.class.clone();
        let entry = self
            .reds
            .entry(class)
            .or_insert((0, case.clone(), red.clone()));
        entry.0 += count;
        if case.steps.len() < entry.1.steps.len() {
            (entry.1, entry.2) = (case, red);
        }
    }

    pub fn merge(&mut self, other: Stats) {
        self.runs += other.runs;
        self.green += other.green;
        self.compared.full += other.compared.full;
        self.compared.words += other.compared.words;
        self.compared.not += other.compared.not;
        add(&mut self.compared.but, other.compared.but);
        self.at_once.0 += other.at_once.0;
        self.at_once.1 += other.at_once.1;
        add(&mut self.done, other.done);
        add(&mut self.excused, other.excused);
        for (_, (count, case, red)) in other.reds {
            self.red(count, case, red);
        }
    }

    fn typed_nothing(&self) -> u64 {
        self.done.get("Typed did nothing").copied().unwrap_or(0)
    }

    /// Prints the counts. Red when a case is.
    pub fn times_excused(&self, what: &str) -> u64 {
        self.excused.get(what).copied().unwrap_or(0)
    }

    pub fn report(&self) {
        println!(
            "{} runs, {} green, compared: {:?}, at once: {:?}",
            self.runs, self.green, self.compared, self.at_once
        );
        println!("done: {:?}\nexcused: {:?}", self.done, self.excused);
        for (class, (count, case, red)) in &self.reds {
            println!(
                "CLASS {class}: {count} cases, the smallest: {case:?}\n  {}",
                red.why
            );
            if !class.starts_with(WAITS) {
                println!("    {}", red.trace.join("\n    "));
            }
        }
        assert!(
            self.reds.is_empty(),
            "{:?}",
            Vec::from_iter(self.reds.keys())
        );
    }
}
