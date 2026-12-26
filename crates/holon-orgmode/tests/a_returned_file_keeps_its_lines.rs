//! The file of a page goes and comes back, as `git checkout` does it, with
//! Holon running or not, and Holon may stop between any two of its writes. Each
//! line of the returned file is in the store and in the file.
//!
//! @pbt kind harness
//! @pbt covers returned-file-keeps-lines — the text that Holon held for a path
//! ends with the page, so a later file there is a new one

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::AtomicBool;
use std::sync::atomic::AtomicUsize;
use std::sync::atomic::Ordering;

use async_trait::async_trait;
use holon_api::entity_uri::EntityUri;
use holon_core::ProjectionPass;
use holon_filesystem::BlockDelta;
use org_vault_double::DOC_ID;
use org_vault_double::Vault;
use org_vault_double::vault;
use proptest::prelude::*;
use proptest::test_runner::TestRunner;

use crate::one_page_never_stops_the_sync::CountedReads;
use crate::org_vault_double;

const LINES: usize = 4;

#[derive(Clone, Copy, Debug, PartialEq)]
enum Goes {
    Outside,
    OutsideWhileClosed,
    /// The page is deleted in Holon, and Holon removes the file.
    HolonRemovesIt,
    /// The page is deleted in Holon, which stops before it removes the file.
    /// The user then removes that file while Holon is closed.
    DeletedInHolonThenOutsideWhileClosed,
    /// The page is deleted in Holon, and its file stays as it is.
    OnlyThePage,
    /// As `OnlyThePage`, and Holon tried to remove the file and could not.
    OnlyThePageAfterATry,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Back {
    SameRun,
    AfterARestart,
    WhileClosed,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Text {
    Same,
    OneLineChanged,
    OneLineLess,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Fault {
    None,
    /// Holon stops after so many writes.
    StopAfter(usize),
    RowWrite,
    /// The flush of this number fails once.
    Flush(usize),
}

#[derive(Clone, Copy, Debug)]
struct Case {
    /// An earlier session recorded the file. Else this one read it first.
    recorded: bool,
    goes: Goes,
    back: Back,
    text: Text,
    fault: Fault,
    /// A poll tries a failed deletion again before the file is back.
    retried: bool,
}

/// The flush to come that fails, counted from 1; 0 for none.
#[derive(Default)]
struct Flushes(AtomicUsize);

#[async_trait]
impl holon_core::DownstreamProjection for Flushes {
    async fn flush(&self) -> holon_core::traits::Result<ProjectionPass> {
        let left = self.0.load(Ordering::SeqCst);
        if left > 0 {
            self.0.store(left - 1, Ordering::SeqCst);
        }
        match left {
            1 => Err("[test] the flush fails".into()),
            _ => Ok(ProjectionPass::Converged),
        }
    }
    async fn flush_against_sink(&self) -> holon_core::traits::Result<ProjectionPass> {
        self.flush().await
    }
    fn disclose_degraded(&self, why: String) {
        panic!("a converged projection has nothing to disclose: {why}");
    }
    async fn consolidator_behind_sink(&self) -> holon_core::traits::Result<bool> {
        Ok(false)
    }
}

struct Rig {
    v: Vault,
    fs: Arc<CountedReads>,
    flushes: Arc<Flushes>,
    faulted: AtomicBool,
}

fn line(n: usize) -> EntityUri {
    EntityUri::block(&format!("line-{n}"))
}

fn text_of(lines: &[(usize, String)]) -> String {
    let mut text = format!(":PROPERTIES:\n:ID: {DOC_ID}\n:END:\n#+TITLE: Notes\n");
    for (n, words) in lines {
        let stars = if *n == 1 { "**" } else { "*" };
        text += &format!("{stars} {words}\n:PROPERTIES:\n:ID: line-{n}\n:END:\n");
    }
    text
}

fn lines_with(text: Text) -> Vec<(usize, String)> {
    let mut lines: Vec<_> = (0..LINES).map(|n| (n, format!("words {n}"))).collect();
    match text {
        Text::Same => {}
        Text::OneLineChanged => lines[2].1 += " changed",
        Text::OneLineLess => {
            lines.remove(2);
        }
    }
    lines
}

impl Rig {
    fn new() -> Self {
        let v = vault();
        std::fs::write(&v.path, text_of(&lines_with(Text::Same))).unwrap();
        let mut fs = CountedReads::default();
        fs.power = v.power.clone();
        let fs = Arc::new(fs);
        Self {
            v,
            fs,
            flushes: Arc::default(),
            faulted: AtomicBool::new(false),
        }
    }

    /// The page list follows the store.
    fn list_follows(&self) {
        let store = self.v.store.lock().unwrap();
        let mut listed = self.v.docs.by_id.lock().unwrap();
        listed.retain(|id, _| store.contains_key(id));
    }

    async fn start(&mut self) {
        self.v.power.left.store(usize::MAX, Ordering::SeqCst);
        self.v.power.rows_refused.store(0, Ordering::SeqCst);
        self.flushes.0.store(0, Ordering::SeqCst);
        self.list_follows();
        self.v.controller = self
            .v
            .restart_over(self.fs.clone())
            .with_downstream_projection(self.flushes.clone());
        let path = self.v.path.clone();
        let c = &mut self.v.controller;
        c.initialize().await.expect("initialize");
        c.begin_initial_scan();
        if path.exists() {
            let _ = c.on_file_changed(&path).await.expect("the scan");
        }
        c.finish_initial_scan(30_000).await.expect("end the scan");
        c.materialize_missing_page_files()
            .await
            .expect("write the files that are not there");
        c.re_render_all_tracked(&Default::default())
            .await
            .expect("the bulk pass");
        self.list_follows();
    }

    /// Whether the event passed. It may fail only by the fault of the case.
    async fn event(&mut self) -> bool {
        let path = self.v.path.clone();
        let passed = self.v.controller.on_file_changed(&path).await;
        self.list_follows();
        if let Err(e) = &passed {
            self.faulted.store(true, Ordering::SeqCst);
            assert!(format!("{e:#}").contains("[double]") || format!("{e:#}").contains("[test]"));
        }
        passed.is_ok()
    }

    /// The page leaves the store as a Holon deletion takes it out.
    fn delete_in_holon(&self) {
        for n in 0..LINES {
            self.v.forget(&line(n));
        }
        self.v.forget(&EntityUri::block(DOC_ID));
    }

    async fn holon_removes_the_file(&mut self) {
        let doc = EntityUri::block(DOC_ID);
        let lines = (0..LINES).rev().map(line);
        for id in lines.chain([doc.clone()]) {
            let delta = BlockDelta::Remove(id);
            if self
                .v
                .controller
                .on_block_changed(&doc, &delta)
                .await
                .is_err()
            {
                self.faulted.store(true, Ordering::SeqCst);
            }
        }
        let all = Default::default();
        if self.v.controller.re_render_all_tracked(&all).await.is_err() {
            self.faulted.store(true, Ordering::SeqCst);
        }
    }

    fn held(&self) -> Vec<(usize, String)> {
        let store = self.v.store.lock().unwrap();
        (0..LINES)
            .filter_map(|n| Some((n, store.get(&line(n))?.content.trim().to_string())))
            .collect()
    }

    fn copies(&self) -> Vec<PathBuf> {
        let root = self.v.path.parent().unwrap();
        let files = std::fs::read_dir(root).unwrap().map(|f| f.unwrap().path());
        files.filter(|f| f.is_file() && *f != self.v.path).collect()
    }

    fn notices(&self) -> Vec<String> {
        let mut calls = self.v.disclosures.calls();
        calls.retain(|c| {
            ["overrule", "copy kept", "put back"]
                .iter()
                .any(|w| c.contains(w))
        });
        calls
    }
}

/// How often each draw ran to its end.
static RAN: std::sync::Mutex<std::collections::BTreeMap<String, usize>> =
    std::sync::Mutex::new(std::collections::BTreeMap::new());

fn ran(case: &Case, faulted: bool, cut: bool, never_gone: bool) {
    let fault = match case.fault {
        Fault::None => "no fault",
        Fault::StopAfter(_) => "stop drawn",
        Fault::RowWrite => "row write",
        Fault::Flush(_) => "flush",
    };
    let mut seen = vec![
        format!("recorded {}", case.recorded),
        format!("{:?}", case.goes),
        format!("{:?}", case.back),
        format!("{:?}", case.text),
        fault.to_string(),
    ];
    if faulted {
        seen.push(format!("{fault} hit"));
    }
    if cut {
        seen.push("stop with a part of the page in the store".to_string());
    }
    if never_gone {
        seen.push("the file of a deleted page was never gone".to_string());
    }
    let mut ran = RAN.lock().unwrap();
    for name in seen {
        *ran.entry(name).or_default() += 1;
    }
}

async fn run(case: Case) -> Result<(), TestCaseError> {
    let mut rig = Rig::new();
    rig.start().await;
    rig.v.controller.stamp_written_hashes().await.unwrap();
    prop_assert_eq!(rig.held().len(), LINES, "the first read");
    if case.recorded {
        rig.start().await;
    }
    let path = rig.v.path.clone();

    match case.fault {
        Fault::None => {}
        Fault::StopAfter(n) => rig.v.power.left.store(n, Ordering::SeqCst),
        Fault::RowWrite => rig.v.power.rows_refused.store(1, Ordering::SeqCst),
        Fault::Flush(n) => rig.flushes.0.store(n, Ordering::SeqCst),
    }
    let mut closed = false;
    match case.goes {
        Goes::Outside => {
            std::fs::remove_file(&path).unwrap();
            let passed = rig.event().await;
            if case.fault == Fault::RowWrite && !passed {
                prop_assert_eq!(
                    rig.held().len(),
                    LINES,
                    "a failed row write deletes nothing"
                );
            }
            if !passed && case.retried && !matches!(case.fault, Fault::StopAfter(_)) {
                rig.v.controller.poll_tracked_files().await.expect("retry");
                rig.list_follows();
                prop_assert_eq!(rig.held(), vec![], "the retry ends the deletion");
            }
        }
        Goes::OutsideWhileClosed => {
            std::fs::remove_file(&path).unwrap();
            closed = true;
        }
        Goes::HolonRemovesIt => {
            rig.delete_in_holon();
            rig.holon_removes_the_file().await;
        }
        Goes::DeletedInHolonThenOutsideWhileClosed => {
            rig.delete_in_holon();
            std::fs::remove_file(&path).unwrap();
            closed = true;
        }
        Goes::OnlyThePage | Goes::OnlyThePageAfterATry => {
            rig.v.power.left.store(usize::MAX, Ordering::SeqCst);
            rig.v.power.rows_refused.store(0, Ordering::SeqCst);
            rig.delete_in_holon();
            if case.goes == Goes::OnlyThePageAfterATry {
                rig.fs.keeps_files.store(true, Ordering::SeqCst);
                rig.holon_removes_the_file().await;
                rig.fs.keeps_files.store(false, Ordering::SeqCst);
                prop_assert!(path.exists(), "the file is not removed");
            }
            rig.start().await;
            prop_assert_eq!(rig.held(), vec![], "a page deleted in Holon came back");
            ran(&case, false, false, false);
            return Ok(());
        }
    }
    let stopped = matches!(case.fault, Fault::StopAfter(_));
    let cut = stopped && (1..LINES).contains(&rig.held().len());

    let returned = lines_with(case.text);
    let put_back = || {
        let there = path.exists();
        std::fs::write(&path, text_of(&returned)).unwrap();
        there
    };
    // Holon did not see the file of a page that it deleted go, so the file is
    // the old one to it.
    let never_gone;
    match case.back {
        Back::WhileClosed => {
            never_gone = (put_back() && case.goes == Goes::HolonRemovesIt)
                || case.goes == Goes::DeletedInHolonThenOutsideWhileClosed;
            rig.start().await;
        }
        back => {
            if closed || stopped || back == Back::AfterARestart {
                rig.start().await;
            }
            never_gone = put_back() && case.goes == Goes::HolonRemovesIt;
            rig.event().await;
        }
    }
    rig.v
        .controller
        .poll_external_changes()
        .await
        .expect("the next poll");

    if never_gone && rig.held().is_empty() {
        ran(&case, false, cut, never_gone);
        return Ok(());
    }
    let on_disk = std::fs::read_to_string(&path).unwrap();
    prop_assert_eq!(
        rig.held(),
        returned.clone(),
        "in Holon; the file: {}",
        on_disk
    );
    for (n, words) in &returned {
        let there =
            on_disk.contains(&format!("* {words}\n")) && on_disk.contains(&format!("line-{n}"));
        prop_assert!(there, "line {n} is not in the file: {on_disk}");
    }
    let faulted = rig.faulted.load(Ordering::SeqCst) || stopped;
    if !faulted {
        prop_assert_eq!((rig.copies(), rig.notices()), (vec![], vec![]));
    }
    ran(&case, faulted, cut, never_gone);
    Ok(())
}

fn case_strategy() -> impl Strategy<Value = Case> {
    (
        any::<bool>(),
        prop_oneof![
            6 => Just(Goes::Outside),
            1 => Just(Goes::OutsideWhileClosed),
            3 => Just(Goes::HolonRemovesIt),
            1 => Just(Goes::DeletedInHolonThenOutsideWhileClosed),
            1 => Just(Goes::OnlyThePage),
            1 => Just(Goes::OnlyThePageAfterATry),
        ],
        prop_oneof![
            Just(Back::SameRun),
            Just(Back::AfterARestart),
            Just(Back::WhileClosed)
        ],
        prop_oneof![
            Just(Text::Same),
            Just(Text::OneLineChanged),
            Just(Text::OneLineLess)
        ],
        prop_oneof![
            2 => Just(Fault::None),
            4 => (0..9usize).prop_map(Fault::StopAfter),
            2 => Just(Fault::RowWrite),
            4 => (1..3usize).prop_map(Fault::Flush),
        ],
        any::<bool>(),
    )
        .prop_map(|(recorded, goes, back, text, fault, retried)| Case {
            recorded,
            goes,
            back,
            text,
            fault,
            retried,
        })
}

fn fixed_cases() -> Vec<Case> {
    let case = |goes, back, fault| Case {
        recorded: true,
        goes,
        back,
        text: Text::Same,
        fault,
        retried: false,
    };
    // Holon started after the pages were last read in, and `git checkout`
    // takes the file away and back.
    let mut cases = vec![case(Goes::Outside, Back::SameRun, Fault::None)];
    cases.extend([
        case(Goes::Outside, Back::SameRun, Fault::RowWrite),
        case(Goes::Outside, Back::AfterARestart, Fault::RowWrite),
        case(Goes::HolonRemovesIt, Back::SameRun, Fault::RowWrite),
        case(Goes::OnlyThePage, Back::SameRun, Fault::None),
        case(Goes::OnlyThePageAfterATry, Back::SameRun, Fault::None),
    ]);
    for goes in [
        Goes::Outside,
        Goes::OutsideWhileClosed,
        Goes::HolonRemovesIt,
        Goes::DeletedInHolonThenOutsideWhileClosed,
    ] {
        for back in [Back::SameRun, Back::AfterARestart, Back::WhileClosed] {
            if (goes, back) != (Goes::Outside, Back::SameRun) {
                cases.push(case(goes, back, Fault::None));
            }
        }
    }
    for n in 0..9 {
        cases.push(case(
            Goes::Outside,
            Back::AfterARestart,
            Fault::StopAfter(n),
        ));
        cases.push(case(Goes::Outside, Back::WhileClosed, Fault::StopAfter(n)));
        cases.push(case(
            Goes::HolonRemovesIt,
            Back::AfterARestart,
            Fault::StopAfter(n),
        ));
    }
    for (n, retried) in [(1, false), (2, false), (1, true), (2, true)] {
        cases.push(Case {
            retried,
            ..case(Goes::Outside, Back::SameRun, Fault::Flush(n))
        });
    }
    let texts = [Text::OneLineChanged, Text::OneLineLess];
    let more = texts.map(|text| Case {
        text,
        ..case(Goes::Outside, Back::SameRun, Fault::None)
    });
    cases.extend(more);
    cases
}

/// Each fixed case runs, and the failure names all that are red.
#[test]
fn a_returned_file_keeps_its_lines_fixed_cases() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let cases = fixed_cases();
    let mut red = Vec::new();
    for case in &cases {
        let ended =
            std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| rt.block_on(run(*case))));
        match ended {
            Ok(Ok(())) => {}
            Ok(Err(e)) => red.push(format!("RED {case:?}: {e}")),
            Err(_) => red.push(format!("PANIC {case:?}")),
        }
    }
    let (count, all) = (red.len(), cases.len());
    assert!(red.is_empty(), "{count} of {all} red:\n{}", red.join("\n"));
}

#[test]
fn a_returned_file_keeps_its_lines() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut runner = TestRunner::new(ProptestConfig {
        cases: 1000,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    runner
        .run(&case_strategy(), |case| rt.block_on(run(case)))
        .unwrap_or_else(|e| panic!("{e}"));
    let ran = RAN.lock().unwrap();
    eprintln!("RETURNED draws {ran:#?}");
    for name in [
        "row write hit",
        "flush hit",
        "stop with a part of the page in the store",
    ] {
        assert!(ran.contains_key(name), "{name} never ran");
    }
    let few: Vec<_> = ran.iter().filter(|(_, n)| **n < 20).collect();
    assert!(few.is_empty(), "draws below 20: {few:?}");
}
