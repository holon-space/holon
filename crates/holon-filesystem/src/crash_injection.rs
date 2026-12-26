//! Named points where a test makes the file sync die, as a crash or a power
//! loss would, fail, or wait, to prove what survives and what is disclosed.
//! Feature-gated (`crash-injection`, off by default): a release build has no
//! such point.

use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::Mutex;

use tokio::sync::Notify;

static ARMED: Mutex<Option<&'static str>> = Mutex::new(None);

/// The next time the file sync reaches `point`, it dies or fails there. One
/// shot.
pub fn arm(point: &'static str) {
    *ARMED.lock().expect("crash-injection lock") = Some(point);
}

/// Forget an armed point the test never expected to be reached.
pub fn disarm() {
    *ARMED.lock().expect("crash-injection lock") = None;
}

/// The point armed and not reached yet.
pub fn armed() -> Option<&'static str> {
    *ARMED.lock().expect("crash-injection lock")
}

type Act = Box<dyn FnOnce() + Send>;

static ACT: Mutex<Option<(&'static str, Act)>> = Mutex::new(None);

/// The next time the file sync reaches `point`, it runs `act` there and goes
/// on when `act` returns. One shot.
pub fn act_at(point: &'static str, act: impl FnOnce() + Send + 'static) {
    *ACT.lock().expect("crash-injection lock") = Some((point, Box::new(act)));
}

/// Whether `point` is armed; reaching it disarms it.
pub fn fires(point: &'static str) -> bool {
    let act = ACT
        .lock()
        .expect("crash-injection lock")
        .take_if(|(at, _)| *at == point);
    if let Some((_, act)) = act {
        act();
    }
    let mut armed = ARMED.lock().expect("crash-injection lock");
    if *armed == Some(point) {
        *armed = None;
        return true;
    }
    false
}

pub(crate) fn reached(point: &'static str) {
    if fires(point) {
        panic!("[crash-injection] the file-sync controller dies at {point}");
    }
}

enum RenderHold {
    Off,
    Armed(PathBuf),
    Holding(Arc<Notify>),
}

static RENDER_HOLD: Mutex<RenderHold> = Mutex::new(RenderHold::Off);

/// The next block-change render of the file at `path` waits at its start
/// until [`release_render`]. One shot. Keyed by path because the tests of one
/// binary share this process, so another session's render must pass.
pub fn hold_next_render(path: PathBuf) {
    *RENDER_HOLD.lock().expect("render-hold lock") = RenderHold::Armed(path);
}

/// Whether a render is waiting at the hold now.
pub fn render_held() -> bool {
    matches!(
        *RENDER_HOLD.lock().expect("render-hold lock"),
        RenderHold::Holding(_)
    )
}

/// Lets the held render go on.
pub fn release_render() {
    let hold = std::mem::replace(
        &mut *RENDER_HOLD.lock().expect("render-hold lock"),
        RenderHold::Off,
    );
    match hold {
        RenderHold::Holding(release) => release.notify_one(),
        RenderHold::Armed(path) => panic!(
            "[crash-injection] released a render hold no render of {} reached",
            path.display()
        ),
        RenderHold::Off => panic!("[crash-injection] released a render hold that was never armed"),
    }
}

pub(crate) async fn render_reached(path: &Path) {
    let release = {
        let mut hold = RENDER_HOLD.lock().expect("render-hold lock");
        if !matches!(&*hold, RenderHold::Armed(armed) if armed == path) {
            return;
        }
        let release = Arc::new(Notify::new());
        *hold = RenderHold::Holding(release.clone());
        release
    };
    release.notified().await;
}

static FAILING_INGESTS: Mutex<Vec<PathBuf>> = Mutex::new(Vec::new());

/// Every ingest of the file at `path` fails after its blocks are written,
/// until [`stop_failing_ingests`]. Keyed by path because the tests of one
/// binary share this process.
pub fn fail_ingests_of(path: PathBuf) {
    let mut failing = FAILING_INGESTS.lock().expect("failing-ingests lock");
    if !failing.contains(&path) {
        failing.push(path);
    }
}

pub fn stop_failing_ingests(path: &Path) {
    FAILING_INGESTS
        .lock()
        .expect("failing-ingests lock")
        .retain(|failing| failing != path);
}

pub(crate) fn ingest_fails(path: &Path) -> bool {
    FAILING_INGESTS
        .lock()
        .expect("failing-ingests lock")
        .iter()
        .any(|failing| failing == path)
}

/// What another program does with a path Holon is about to use.
pub type Plant = Arc<dyn Fn(&Path) + Send + Sync>;

static STAGING_PLANTS: Mutex<Vec<(PathBuf, Plant)>> = Mutex::new(Vec::new());

/// Before Holon makes a staging file below `dir`, `plant` gets its name: the
/// moment another device may put an entry there. Keyed by folder because the
/// tests of one binary share this process.
pub fn plant_at_staging_names(dir: PathBuf, plant: Plant) {
    STAGING_PLANTS
        .lock()
        .expect("staging-plants lock")
        .push((dir, plant));
}

pub fn stop_planting_at_staging_names(dir: &Path) {
    STAGING_PLANTS
        .lock()
        .expect("staging-plants lock")
        .retain(|(below, _)| below != dir);
}

pub(crate) fn staging_name(path: &Path) {
    let plants: Vec<Plant> = STAGING_PLANTS
        .lock()
        .expect("staging-plants lock")
        .iter()
        .filter(|(dir, _)| path.starts_with(dir))
        .map(|(_, plant)| plant.clone())
        .collect();
    for plant in plants {
        plant(path);
    }
}

/// Where the exchange of a page with its slot stands.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ExchangeMoment {
    /// The page is open and the new text is at the slot.
    BeforeTheExchange,
    /// The file that was the page is at the slot and not read yet.
    BeforeTheRead,
}

static EXCHANGE_ACTS: Mutex<Vec<(PathBuf, ExchangeMoment, Plant)>> = Mutex::new(Vec::new());

/// Each exchange of `page` runs `act` at `moment`, with the path of the page:
/// another program gets in there. Keyed by path because the tests of one
/// binary share this process.
pub fn act_in_exchanges_of(page: PathBuf, moment: ExchangeMoment, act: Plant) {
    EXCHANGE_ACTS
        .lock()
        .expect("exchange-acts lock")
        .push((page, moment, act));
}

pub fn stop_acting_in_exchanges_of(page: &Path) {
    EXCHANGE_ACTS
        .lock()
        .expect("exchange-acts lock")
        .retain(|(of, _, _)| of != page);
}

pub(crate) fn exchange_reached(moment: ExchangeMoment, page: &Path) {
    let acts: Vec<Plant> = EXCHANGE_ACTS
        .lock()
        .expect("exchange-acts lock")
        .iter()
        .filter(|(of, at, _)| of == page && *at == moment)
        .map(|(_, _, act)| act.clone())
        .collect();
    for act in acts {
        act(page);
    }
}
