//! At rest Holon looks at the vault once per slow listing, and does nothing
//! else: no other call at the file port or the store port, no statement, no
//! write into the database or the Loro files, no wake-up of the loop. The cases
//! are fixed: each names one state in which a vault can come to rest, and the
//! calls that this state permits.

use holon_api::Clock as _;
use holon_integration_tests::file_meter::JumpClock;

use super::*;

/// The shortest timer of the file sync that repeats has 5 s.
const STEP: Duration = Duration::from_secs(5);
/// A slot is looked at for the last time 10 minutes after its last change.
const SLOTS_END: usize = 132;
const LISTING_EACH: Duration = Duration::from_secs(300);
const LISTING: &str = "list Vault, 0 read";
/// The end of the work of an edit whose page Holon wrote: 10 minutes after it
/// the slot of the old file goes, once, and the base text that it held.
const SLOT_ENDS: [&str; 6] = [
    "look_at_slot .holon/slots/",
    "remove_slot .holon/slots/",
    "entry_at .holon",
    "entry_at .holon",
    "entry_at .holon/bases",
    "remove .holon/bases/",
];
const READ: &str = "read Long page.org";
const SETTLES: Duration = Duration::from_millis(50);

/// What a state permits beside the slow listings.
#[derive(Default)]
struct Permitted {
    /// In all of the first 11 minutes.
    first: Vec<&'static str>,
    /// In each period of the slow listing after them.
    each: Vec<&'static str>,
    /// Once more in each of these: a look that is due together with the look of
    /// a listing can be one with it.
    may_be_one: Vec<&'static str>,
}

/// A call without the names that differ from run to run.
fn plain(call: &str) -> String {
    let plain = match call.split_once(" /") {
        Some((name, path)) => {
            let (_, path) = path.split_once("/vault/").expect("a path in the vault");
            format!("{name} {path}")
        }
        None => call.to_string(),
    };
    for folder in [".holon/slots/", ".holon/bases/"] {
        if let Some(at) = plain.find(folder) {
            return plain[..at + folder.len()].to_string();
        }
    }
    plain
}

/// The calls that are not `permitted`, and the permitted ones that are
/// missing: each counts as often as it comes. `more` may come beside them.
fn differs(seen: &[String], permitted: &[&str], more: &[&str]) -> Option<String> {
    let mut seen: Vec<String> = seen.iter().map(|call| plain(call)).collect();
    seen.sort();
    let mut left = seen.clone();
    let mut take = |call: &&str| {
        let at = left.iter().position(|seen| seen == call);
        at.map(|at| left.remove(at)).is_some()
    };
    let missing = permitted.iter().filter(|call| !take(call)).count();
    more.iter().for_each(|call| {
        take(call);
    });
    (missing > 0 || !left.is_empty())
        .then(|| format!("{seen:?}, permitted {permitted:?} and at most {more:?}"))
}

/// Fixed rows: they are all counts of looks around the permitted ones.
#[test]
fn a_refused_file_is_read_once_or_twice_for_each_listing() {
    let permitted = looks_again();
    let each = [&permitted.each[..], &[LISTING]].concat();
    for (reads, good) in [(0, false), (1, true), (2, true), (3, false)] {
        let mut seen = vec![READ.to_string(); reads];
        seen.push(LISTING.to_string());
        let differs = |seen: &[String]| differs(seen, &each, &permitted.may_be_one);
        assert_eq!(differs(&seen).is_none(), good, "{reads} reads");
        seen.push(LISTING.to_string());
        assert!(differs(&seen).is_some(), "{reads} reads, two listings");
    }
}

struct Rest {
    clock: Arc<JumpClock>,
    calls: Arc<holon_integration_tests::file_meter::FileCalls>,
    /// The awake time after the last step.
    at: Duration,
    /// The steps that woke the loop.
    woke: usize,
}

impl Rest {
    fn new(clock: &Arc<JumpClock>, vault: &Vault) -> Self {
        clock.take_asked();
        Self {
            clock: clock.clone(),
            calls: vault.app.file_calls.clone(),
            at: clock.awake.now().since_origin(),
            woke: 0,
        }
    }

    /// The calls of the next [`STEP`]. The steps have the same distance on a
    /// slow machine, so that timers with one period stay in one order.
    async fn step(&mut self) -> Result<Vec<String>> {
        self.at += STEP;
        let now = self.clock.awake.now().since_origin();
        self.clock.awake.jump(self.at.saturating_sub(now));
        let mut asked = 0;
        for _ in 0..100 {
            tokio::time::sleep(SETTLES).await;
            let more = self.clock.take_asked();
            asked += more;
            if more == 0 && self.calls.running() == 0 {
                self.woke += usize::from(asked > 0);
                return Ok(self.calls.take());
            }
        }
        let calls = self.calls.take();
        anyhow::bail!(
            "AWAKE AT REST: the loop asked {asked} times for the time and does not sleep, {} calls: {:?}",
            calls.len(),
            &calls[..calls.len().min(8)]
        )
    }

    /// The calls up to the next slow listing, with it.
    async fn steps_until_listing(&mut self) -> Result<Vec<String>> {
        let mut seen = Vec::new();
        for _ in 0..2 * LISTING_EACH.as_secs() / STEP.as_secs() {
            seen.extend(self.step().await?);
            if seen.iter().any(|call| call.starts_with("list ")) {
                return Ok(seen);
            }
        }
        anyhow::bail!("no slow listing in {:?}, only {seen:?}", 2 * LISTING_EACH)
    }
}

/// The length and the last write of each file of the database and of the Loro
/// store. A transaction has no span, so the count of the statements does not
/// see it.
fn stored(vault: &Vault, loro: bool) -> Result<BTreeMap<String, (u64, SystemTime)>> {
    let root = vault.app.temp_dir.path();
    let mut files = BTreeMap::new();
    let mut folders = vec![root.to_path_buf()];
    while let Some(folder) = folders.pop() {
        for entry in std::fs::read_dir(&folder)? {
            let path = entry?.path();
            let name = path.strip_prefix(root)?.to_string_lossy().into_owned();
            if path.is_dir() {
                folders.push(path);
            } else if name.starts_with("test.db") || name.contains(".loro/") {
                let is = path.metadata()?;
                files.insert(name, (is.len(), is.modified()?));
            }
        }
    }
    for kind in ["test.db", ".loro/"] {
        let needed = kind == "test.db" || loro;
        anyhow::ensure!(
            !needed || files.keys().any(|name| name.contains(kind)),
            "no file {kind}: {files:?}"
        );
    }
    Ok(files)
}

async fn costs_nothing(
    vault: &mut Vault,
    loro: bool,
    clock: &Arc<JumpClock>,
    permitted: &Permitted,
    after: &str,
) -> Result<()> {
    let store = vault.store().await?;
    let files = vault.files()?;
    let mut kinds = BTreeMap::new();
    for call in vault.app.file_calls.take() {
        let kind = call.split(' ').next().expect("a name").to_string();
        *kinds.entry(kind).or_insert(0) += 1;
    }
    let statements = SpanCollector::global().snapshot().sql_total();
    println!("[before] after {after}: {statements} statements, {kinds:?}");
    anyhow::ensure!(
        kinds.contains_key("list") && kinds.contains_key("view") && statements > 0,
        "a meter saw no work before the rest after {after}: {statements} statements, {kinds:?}"
    );
    let mut rest = Rest::new(clock, vault);
    let mut slots = Vec::new();
    for _ in 0..SLOTS_END {
        slots.extend(rest.step().await?);
    }
    println!(
        "[slots end] after {after}: {} steps woke, {slots:?}",
        rest.woke
    );
    let first = [&permitted.first[..], &[LISTING; 2]].concat();
    if let Some(differs) = differs(&slots, &first, &permitted.may_be_one) {
        vault.broken.push(format!(
            "WORK IN THE FIRST 11 MINUTES after {after}: {differs}"
        ));
    }

    // From one listing to the second one after it, each timer with the same
    // period fires exactly twice.
    rest.steps_until_listing().await?;
    let spans = SpanCollector::global();
    spans.reset();
    let written = stored(vault, loro)?;
    let start = rest.at;
    rest.woke = 0;
    let periods = [
        rest.steps_until_listing().await?,
        rest.steps_until_listing().await?,
    ];
    println!(
        "[at rest] after {after}: {} steps woke, {periods:?}",
        rest.woke
    );
    let each = [&permitted.each[..], &[LISTING]].concat();
    for seen in &periods {
        if let Some(differs) = differs(seen, &each, &permitted.may_be_one) {
            vault
                .broken
                .push(format!("WORK AT REST after {after}: {differs}"));
        }
    }
    if rest.woke != 2 {
        vault.broken.push(format!(
            "AWAKE AT REST after {after}: {} steps woke the loop in two periods, permitted 2",
            rest.woke
        ));
    }
    if rest.at - start < 2 * LISTING_EACH - 2 * STEP {
        vault.broken.push(format!(
            "TOO EARLY: two listings in {:?} after {after}",
            rest.at - start
        ));
    }
    let sql = spans.snapshot();
    if sql.sql_total() > 0 {
        vault.broken.push(format!(
            "STATEMENTS AT REST after {after}: {:?}",
            spans.sql_breakdown()
        ));
    }
    let now = stored(vault, loro)?;
    println!("[stored] after {after}: {now:?}");
    if written != now {
        vault.broken.push(format!(
            "DATABASE WRITTEN AT REST after {after}: {written:?}, now {now:?}"
        ));
    }

    tokio::time::sleep(Duration::from_secs(2)).await;
    let (asked, more) = (clock.take_asked(), rest.calls.take());
    if asked > 0 || !more.is_empty() {
        vault.broken.push(format!(
            "AWAKE AT REST after {after}: {asked} questions for the time, {more:?}"
        ));
    }
    if store != vault.store().await? {
        vault
            .broken
            .push(format!("LINES CHANGED at rest after {after}"));
    }
    let now = vault.files()?;
    vault.same_files(&files, &now, &format!("a long rest after {after}"));
    Ok(())
}

/// `packed`: the vault of an older Holon, else a new one. Without an act the
/// rest is judged after the first and after the second start.
fn check_rest(loro: bool, packed: Option<&[u8]>, act: Option<Act>, permitted: Permitted) {
    let rt = runtime();
    let broken = rt.block_on(async {
        let mut vault = match packed {
            Some(packed) => Vault::unpack(&rt, loro, packed)?,
            None => Vault::open(&rt, loro, 12).await?,
        };
        let clock = Arc::new(JumpClock::default());
        vault.app.boot_clock = clock.clone();
        vault.app.start_app(true).await?;
        let files = vault.rest("the first start").await?;
        if let Some(act) = act {
            let side = match act {
                Act::NewLine(_) => Side::Holon,
                _ => Side::Outside,
            };
            let step = Step {
                act,
                side,
                then_restart: false,
            };
            vault.step(step, files).await?;
            costs_nothing(&mut vault, loro, &clock, &permitted, &format!("{act:?}")).await?;
        } else {
            costs_nothing(&mut vault, loro, &clock, &permitted, "the first start").await?;
            let files = vault.files()?;
            vault.restart(&files, "the first start").await?;
            costs_nothing(&mut vault, loro, &clock, &permitted, "the second start").await?;
        }
        vault.stop().await?;
        Ok::<_, anyhow::Error>(vault.broken)
    });
    let broken = broken.unwrap_or_else(|e| panic!("loro {loro}: {e:#}"));
    assert!(broken.is_empty(), "{broken:#?}");
}

fn slot_ends() -> Permitted {
    Permitted {
        first: SLOT_ENDS.to_vec(),
        ..Permitted::default()
    }
}

/// A file that nobody can take in, after an edit of its page. Its own timer
/// looks 5, 15, 35, 75 and 155 s after the start and then each 300 s; each
/// listing looks too, because no known stamp equals the one that it lists.
/// The look of a listing starts the timer again, so both come together, as one
/// look or as two.
fn looks_again() -> Permitted {
    Permitted {
        first: [&SLOT_ENDS[..], &[READ; 5 + 1 + 1]].concat(),
        each: vec![READ],
        may_be_one: vec![READ],
    }
}

macro_rules! rests {
    ($store:ident, $loro:expr, $old:expr, $recipes:expr) => {
        mod $store {
            use super::*;

            #[test]
            fn rest_after_the_starts() {
                check_rest($loro, None, None, Permitted::default());
            }
            #[test]
            fn rest_after_the_starts_on_an_old_vault() {
                check_rest($loro, Some($old), None, Permitted::default());
            }
            #[test]
            fn rest_with_recipes() {
                check_rest($loro, Some($recipes), None, Permitted::default());
            }
            #[test]
            fn rest_after_an_edit_in_holon() {
                check_rest($loro, None, Some(Act::NewLine(1)), slot_ends());
            }
            #[test]
            fn rest_after_an_edit_outside() {
                check_rest($loro, None, Some(Act::Type(1, 1)), Permitted::default());
            }
            #[test]
            fn rest_after_a_switch() {
                check_rest(
                    $loro,
                    None,
                    Some(switch(0, false, Side::Outside)),
                    Permitted::default(),
                );
            }
            #[test]
            fn rest_with_a_refused_file() {
                let refused = Act::Refused(Bad::NotText, 1, Then::GoesOn);
                check_rest($loro, None, Some(refused), looks_again());
            }
            #[test]
            fn rest_with_a_file_that_nobody_can_read() {
                let locked = Act::Refused(Bad::NoRight, 1, Then::GoesOn);
                check_rest($loro, None, Some(locked), looks_again());
            }
        }
    };
}

rests!(loro, true, OLD_LORO, old_recipes::LORO.0);
rests!(store, false, OLD_STORE, old_recipes::STORE.0);
