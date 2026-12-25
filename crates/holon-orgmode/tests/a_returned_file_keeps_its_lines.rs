//! The file of a page goes and comes back, as `git checkout` does it, with
//! Holon running or not, and Holon may stop between any two of its writes. Each
//! line of the returned file is in the store and in the file.
//!
//! The file of a page that is or holds a share takes no line with it, and is
//! not written while it is away. The other person's edits meanwhile are in it
//! once it is back. Here the store is the other person; two devices with the
//! real sync are in holon-app, `shared_page_file_goes_on_one_of_two_devices`.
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
use holon_filesystem::MountKind;
use holon_filesystem::MountRegistry;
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
    /// Each row write fails. Not drawn: the file cannot end right.
    EachRowWrite,
    /// The flush of this number fails once.
    Flush(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum Share {
    None,
    /// The page is shared.
    Page,
    /// The page is Holon's own around a shared block.
    Block,
    /// A page below is shared.
    Below,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    share: Share,
    /// The other person edits a line while the file of the share is away.
    edited: bool,
    /// Holon hears of that edit by the pass over all files, not by the page.
    bulk: bool,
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
    share: Share,
    shared: Arc<AtomicBool>,
}

/// A share is there from its start on, as long as its page is in the store.
struct Shares {
    share: Share,
    shared: Arc<AtomicBool>,
    store: org_vault_double::Store,
}

#[async_trait]
impl MountRegistry for Shares {
    async fn registered_mount(&self, page: &EntityUri) -> anyhow::Result<Option<MountKind>> {
        if !self.holds_mount(page).await? {
            return Ok(None);
        }
        Ok(match self.share {
            Share::Page => Some(MountKind::PageShare),
            Share::Block => Some(MountKind::BlockShare),
            Share::None | Share::Below => None,
        })
    }

    async fn holds_mount(&self, page: &EntityUri) -> anyhow::Result<bool> {
        Ok(self.share != Share::None
            && self.shared.load(Ordering::SeqCst)
            && *page == EntityUri::block(DOC_ID)
            && self.store.lock().unwrap().contains_key(page))
    }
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
    fn new(share: Share) -> Self {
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
            share,
            shared: Arc::default(),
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
        self.v.disclosures.end_with_the_process();
        self.v.controller = self
            .v
            .restart_over(self.fs.clone())
            .with_downstream_projection(self.flushes.clone())
            .with_mount_registry(Arc::new(Shares {
                share: self.share,
                shared: self.shared.clone(),
                store: self.v.store.clone(),
            }));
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

    /// An edit of the other person arrives, and Holon hears of it if it runs.
    async fn edit_arrives(&mut self, n: usize, words: &str, bulk: bool, runs: bool) {
        let mut block = self.v.store.lock().unwrap()[&line(n)].clone();
        block.content = words.to_string();
        let store = &self.v.store;
        store
            .lock()
            .unwrap()
            .insert(block.id.clone(), block.clone());
        if runs {
            let doc = EntityUri::block(DOC_ID);
            let c = &mut self.v.controller;
            let heard = if bulk {
                c.re_render_all_tracked(&Default::default()).await
            } else {
                c.seed_holder_from_authority(&doc).await.expect("seed");
                let delta = BlockDelta::Upsert { block, prev: None };
                let handled = c.on_block_changed(&doc, &delta).await;
                handled.map(|handled| assert!(handled, "the page is rendered"))
            };
            if heard.is_err() {
                self.faulted.store(true, Ordering::SeqCst);
            }
        }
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

    /// Whether a fault passed. The sync keeps a refused row write to itself and
    /// tries it again, so the event that met it does not fail.
    fn hit(&self) -> bool {
        self.faulted.load(Ordering::SeqCst) || self.v.power.rows_failed.load(Ordering::SeqCst) > 0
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
        Fault::EachRowWrite => "each row write",
        Fault::Flush(_) => "flush",
    };
    let mut seen = vec![
        format!("share {:?}", case.share),
        format!("edited {}", case.edited),
        format!("bulk {}", case.bulk),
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
    let mut rig = Rig::new(case.share);
    rig.start().await;
    rig.v.controller.stamp_written_hashes().await.unwrap();
    prop_assert_eq!(rig.held().len(), LINES, "the first read");
    rig.shared.store(true, Ordering::SeqCst);
    if case.recorded {
        rig.start().await;
    }
    let path = rig.v.path.clone();

    match case.fault {
        Fault::None => {}
        Fault::StopAfter(n) => rig.v.power.left.store(n, Ordering::SeqCst),
        Fault::RowWrite => rig.v.power.rows_refused.store(1, Ordering::SeqCst),
        Fault::EachRowWrite => rig.v.power.rows_refused.store(usize::MAX, Ordering::SeqCst),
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
    let kept =
        case.share != Share::None && matches!(case.goes, Goes::Outside | Goes::OutsideWhileClosed);
    if kept {
        prop_assert_eq!(
            rig.held(),
            lines_with(Text::Same),
            "the share keeps each line"
        );
        if case.edited {
            rig.edit_arrives(0, "edited there", case.bulk, !closed && !stopped)
                .await;
        }
        prop_assert!(!path.exists(), "Holon wrote the file again");
    }
    let cut = stopped && (1..LINES).contains(&rig.held().len());

    let returned = lines_with(case.text);
    let mut merged = returned.clone();
    if kept && case.edited {
        merged[0].1 = "edited there".to_string();
    }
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
                prop_assert!(!kept || !path.exists(), "the start wrote the file again");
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
    // The sync tries a failed read or write again after a pause.
    for _ in 0..200 {
        let written = std::fs::read_to_string(&path).is_ok_and(|text| {
            merged
                .iter()
                .all(|(_, words)| text.contains(words.as_str()))
        });
        let ended = never_gone && rig.held().is_empty();
        if !rig.hit() || ended || (rig.held() == merged && written) {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(25)).await;
        rig.v
            .controller
            .poll_external_changes()
            .await
            .expect("a later poll");
    }

    let calls = rig.v.disclosures.calls();
    let tells = |calls: &[String]| calls.iter().any(|c| c.starts_with("no file for the share"));
    let unseen = closed && case.back == Back::WhileClosed;
    if !stopped {
        prop_assert_eq!(tells(&calls), kept && !unseen, "the notice: {:?}", calls);
        // A start that finds the file gone tells it again.
        prop_assert_eq!(
            tells(&rig.v.disclosures.calls_since_the_start()),
            kept && case.back != Back::WhileClosed,
            "the notice of the last process: {:?}",
            calls
        );
    }
    if never_gone && rig.held().is_empty() {
        ran(&case, false, cut, never_gone);
        return Ok(());
    }
    let on_disk = std::fs::read_to_string(&path).unwrap();
    prop_assert_eq!(
        rig.held(),
        merged.clone(),
        "in Holon; the file: {}",
        on_disk
    );
    for (n, words) in &merged {
        let there =
            on_disk.contains(&format!("* {words}\n")) && on_disk.contains(&format!("line-{n}"));
        prop_assert!(there, "line {n} is not in the file: {on_disk}");
    }
    let faulted = rig.faulted.load(Ordering::SeqCst) || stopped;
    if !faulted {
        prop_assert_eq!((rig.copies(), rig.notices()), (vec![], vec![]));
    }
    ran(&case, rig.hit() || stopped, cut, never_gone);
    Ok(())
}

fn case_strategy() -> impl Strategy<Value = Case> {
    (
        (
            prop_oneof![
                6 => Just(Share::None),
                1 => Just(Share::Page),
                1 => Just(Share::Block),
                1 => Just(Share::Below),
            ],
            any::<bool>(),
            any::<bool>(),
        ),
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
            1 => Just(Fault::None),
            7 => (0..9usize).prop_map(Fault::StopAfter),
            2 => Just(Fault::RowWrite),
            7 => (1..3usize).prop_map(Fault::Flush),
        ],
        any::<bool>(),
    )
        .prop_map(
            |((share, edited, bulk), recorded, goes, back, text, fault, retried)| Case {
                share,
                edited,
                bulk,
                recorded,
                goes,
                back,
                text,
                fault,
                retried,
            },
        )
}

/// The fault meets the write that brings the edit into the file that is back.
fn edit_meets(fault: Fault) -> Case {
    Case {
        share: Share::Page,
        edited: true,
        bulk: false,
        recorded: false,
        goes: Goes::Outside,
        back: Back::SameRun,
        text: Text::Same,
        fault,
        retried: false,
    }
}

fn fixed_cases() -> Vec<Case> {
    let case = |goes, back, fault| Case {
        share: Share::None,
        edited: false,
        bulk: false,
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
    cases.push(edit_meets(Fault::RowWrite));
    for share in [Share::Page, Share::Block, Share::Below] {
        for goes in [Goes::Outside, Goes::OutsideWhileClosed] {
            for back in [Back::SameRun, Back::AfterARestart, Back::WhileClosed] {
                for text in [Text::Same, Text::OneLineChanged] {
                    for bulk in [false, true] {
                        cases.push(Case {
                            share,
                            edited: true,
                            bulk,
                            text,
                            ..case(goes, back, Fault::None)
                        });
                    }
                }
            }
        }
    }
    cases
}

/// The wait for the next try does not hide a write that never comes. Not
/// random: it checks the oracle of the random test.
#[test]
fn a_row_write_that_always_fails_is_red() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let ended = rt.block_on(run(edit_meets(Fault::EachRowWrite)));
    let red = ended.expect_err("the file never got the edit").to_string();
    assert!(red.contains("line 0 is not in the file"), "{red}");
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

/// The page leaves Holon while its file is away: the notice and the row of the
/// file end. Not random: these are all the inputs.
#[test]
fn a_page_that_leaves_ends_its_missing_file() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for (share, restarts) in [Share::Page, Share::Block, Share::Below]
        .into_iter()
        .flat_map(|share| [(share, false), (share, true)])
    {
        rt.block_on(async {
            let mut rig = Rig::new(share);
            rig.start().await;
            rig.v.controller.stamp_written_hashes().await.unwrap();
            rig.shared.store(true, Ordering::SeqCst);
            rig.start().await;
            let path = rig.v.path.clone();
            std::fs::remove_file(&path).unwrap();
            assert!(rig.event().await);
            if restarts {
                rig.start().await;
            }
            let last = |rig: &Rig| {
                let calls = rig.v.disclosures.calls_since_the_start();
                let kind = holon_conditions::ConditionKind::SHARED_PAGE_FILE_GONE;
                let of_it =
                    |c: &&String| c.starts_with("no file for the share") || c.ends_with(kind);
                calls.iter().rfind(of_it).cloned().unwrap_or_default()
            };
            assert!(
                last(&rig).starts_with("no file"),
                "{share:?} {restarts}: told"
            );
            assert_eq!(
                rig.v.rows.lock().unwrap().len(),
                1,
                "the row of a share stays"
            );
            rig.delete_in_holon();
            rig.holon_removes_the_file().await;
            assert!(
                last(&rig).starts_with("cleared"),
                "{share:?} restarts {restarts}: the notice stands"
            );
            assert!(
                rig.v.rows.lock().unwrap().is_empty(),
                "{share:?} {restarts}: the row"
            );
            assert!(!path.exists(), "Holon wrote the file again");
        });
    }
}

/// The other person renames the page, and its file goes before Holon moves it:
/// the title names another path than the missing file, which keeps its base all
/// the same. Not random: these are all the inputs.
#[test]
fn a_share_renamed_before_its_file_goes_keeps_its_base() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    for (share, restarts) in [Share::Page, Share::Block]
        .into_iter()
        .flat_map(|share| [(share, false), (share, true)])
    {
        rt.block_on(async {
            let mut rig = Rig::new(share);
            rig.start().await;
            rig.v.controller.stamp_written_hashes().await.unwrap();
            rig.shared.store(true, Ordering::SeqCst);
            rig.start().await;
            let doc = EntityUri::block(DOC_ID);
            let mut page = rig.v.store.lock().unwrap()[&doc].clone();
            page.content = "Renamed there".to_string();
            rig.v
                .store
                .lock()
                .unwrap()
                .insert(doc.clone(), page.clone());
            rig.v.docs.by_id.lock().unwrap().insert(doc, page);
            let path = rig.v.path.clone();
            std::fs::remove_file(&path).unwrap();
            assert!(rig.event().await);
            rig.edit_arrives(0, "edited there", false, false).await;
            if restarts {
                rig.start().await;
            }
            assert_eq!(
                rig.copies(),
                Vec::<PathBuf>::new(),
                "{share:?} {restarts}: Holon wrote a file"
            );

            let returned = lines_with(Text::OneLineChanged);
            std::fs::write(&path, text_of(&returned)).unwrap();
            if let Err(e) = rig.v.controller.on_file_changed(&path).await {
                panic!("{share:?} {restarts}: {e:#}");
            }
            let mut merged = returned;
            merged[0].1 = "edited there".to_string();
            assert_eq!(rig.held(), merged, "{share:?} {restarts}");
        });
    }
}

/// An edit of the other person comes when the file is back and not read yet:
/// it does not go into that file before Holon has read it. Not random: these
/// are all the inputs.
#[test]
fn an_edit_waits_for_the_read_of_the_returned_file() {
    let rt = tokio::runtime::Runtime::new().unwrap();
    let mut red = Vec::new();
    for (share, text) in [Share::Page, Share::Block, Share::Below]
        .into_iter()
        .flat_map(|share| {
            [Text::Same, Text::OneLineChanged, Text::OneLineLess].map(|text| (share, text))
        })
    {
        rt.block_on(async {
            let mut rig = Rig::new(share);
            rig.start().await;
            rig.v.controller.stamp_written_hashes().await.unwrap();
            rig.shared.store(true, Ordering::SeqCst);
            rig.start().await;
            let path = rig.v.path.clone();
            std::fs::remove_file(&path).unwrap();
            assert!(rig.event().await);

            let returned = lines_with(text);
            std::fs::write(&path, text_of(&returned)).unwrap();
            rig.edit_arrives(0, "edited there", false, true).await;
            if std::fs::read_to_string(&path).unwrap() != text_of(&returned) {
                red.push(format!("{share:?} {text:?}: written before the read"));
            }
            assert!(rig.event().await);
            let mut merged = returned;
            merged[0].1 = "edited there".to_string();
            if rig.held() != merged {
                red.push(format!("{share:?} {text:?}: Holon has {:?}", rig.held()));
            }
            if !std::fs::read_to_string(&path)
                .unwrap()
                .contains("edited there")
            {
                red.push(format!("{share:?} {text:?}: the edit is not in the file"));
            }
            let gone = holon_conditions::ConditionKind::SHARED_PAGE_FILE_GONE;
            let calls = rig.v.disclosures.calls_since_the_start();
            if !calls
                .iter()
                .any(|c| c.starts_with("cleared") && c.ends_with(gone))
            {
                red.push(format!("{share:?} {text:?}: the notice stands"));
            }
        });
    }
    assert!(red.is_empty(), "{}", red.join("\n"));
}
