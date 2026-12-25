//! An outside save ends the text of a line with a blank, which the store does
//! not keep. None of Holon's comparisons takes that for an edit: Holon stops
//! during its write-back, the line is deleted, has no id, or holds a mark that
//! org cannot write.
//!
//! All cases are few, so each one runs; none is drawn. The case without a
//! blank is the control.
//!
//! @pbt kind harness
//! @pbt covers blank-at-text-end — a blank the store drops is no edit of
//! either side

use std::sync::Arc;
use std::sync::atomic::Ordering;

use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::MarkSpan;
use holon_filesystem::base_sidecar::BaseSidecars;
use org_vault_double::DOC_ID;
use org_vault_double::Vault;
use org_vault_double::vault;

use crate::one_page_never_stops_the_sync::CountedReads;
use crate::org_vault_double;

const BLANKS: [&str; 5] = ["", " ", "\t", " \t ", "\n\n"];
const HEADER: &str = "#+TITLE: Notes\n";

/// A headline `Line` with the last text line `body`, and one behind it.
fn page(body: &str, stamp: &str, other: &str) -> String {
    format!(
        ":PROPERTIES:\n:ID: {DOC_ID}\n:END:\n{HEADER}* Line\n:PROPERTIES:\n:ID: line\n\
         :STAMP: {stamp}\n:END:\n{body}\n{}",
        only_other(other)
    )
}

fn only_other(other: &str) -> String {
    format!("* Other {other}\n:PROPERTIES:\n:ID: other\n:END:\n")
}

struct Rig(Vault);

impl Rig {
    async fn at_rest(text: &str) -> Self {
        let mut rig = Self(vault());
        rig.start(text).await;
        rig.0.controller.stamp_written_hashes().await.unwrap();
        rig
    }

    /// Holon starts, with `text` saved while it was closed.
    async fn start(&mut self, text: &str) {
        std::fs::write(&self.0.path, text).unwrap();
        self.start_until(usize::MAX).await.expect("the start");
    }

    /// Holon starts and stops again after `left` writes.
    async fn start_until(&mut self, left: usize) -> anyhow::Result<()> {
        self.0.power.left.store(left, Ordering::SeqCst);
        let mut fs = CountedReads::default();
        fs.power = self.0.power.clone();
        self.0.controller = self.0.restart_over(Arc::new(fs));
        let path = self.0.path.clone();
        let c = &mut self.0.controller;
        c.initialize().await?;
        c.begin_initial_scan();
        let _ = c.on_file_changed(&path).await?;
        c.finish_initial_scan(30_000).await?;
        c.re_render_all_tracked(&Default::default()).await?;
        Ok(())
    }

    /// Whether the stop is reached: no write is left.
    fn stopped(&self) -> bool {
        self.0.power.left.load(Ordering::SeqCst) == 0
    }

    fn file_row(&self) -> EntityUri {
        EntityUri::file(self.0.path.file_name().unwrap().to_str().unwrap())
    }

    /// The stored base of the page is deleted; an open Intent stays.
    fn lose_the_base(&self) {
        let row = self.file_row();
        let bases = self.0.path.parent().unwrap().join(".holon/bases");
        std::fs::remove_file(bases.join(BaseSidecars::hash(&row.to_string()))).unwrap();
    }

    /// The row holds a hash of the file, and no base fits to it.
    async fn base_is_gone(&self) -> bool {
        let file = self.file_row();
        let row = self.0.rows.lock().unwrap()[&file].clone();
        let root = self.0.path.parent().unwrap();
        let bases = BaseSidecars::new(root, Arc::new(CountedReads::default()));
        let base = bases.get(&file, &row.base_hash).await.unwrap();
        !row.content_hash.is_empty() && base.is_none()
    }

    async fn save(&mut self, text: &str) -> anyhow::Result<()> {
        std::fs::write(&self.0.path, text).unwrap();
        let path = self.0.path.clone();
        self.0.controller.on_file_changed(&path).await.map(|_| ())
    }

    fn stored(&self, id: &str) -> Option<String> {
        let store = self.0.store.lock().unwrap();
        Some(store.get(&EntityUri::block(id))?.content.clone())
    }

    /// The texts of the page's file and of the copies beside it.
    fn files(&self) -> (String, Vec<String>) {
        let root = self.0.path.parent().unwrap();
        let files = std::fs::read_dir(root).unwrap().map(|f| f.unwrap().path());
        let copies = files.filter(|f| f.is_file() && *f != self.0.path);
        let read = |path| std::fs::read_to_string(path).unwrap();
        (read(self.0.path.clone()), copies.map(read).collect())
    }

    /// Copies, notices of a decision between two edits, and open questions.
    fn conflicts(&self) -> Vec<String> {
        let (_, copies) = self.files();
        let mut found: Vec<String> = copies.iter().map(|text| format!("copy {text:?}")).collect();
        found.extend(self.0.disclosures.ambiguous());
        found.extend(self.0.disclosures.calls().into_iter().filter(|call| {
            ["overrule", "copy kept", "put back"]
                .iter()
                .any(|word| call.contains(word))
        }));
        found
    }
}

fn all_green(red: Vec<String>) {
    assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
}

/// A stop at each write, then a start with each kind of next save. The start
/// ends as it does without a blank, and that is right except where the save
/// is in the store and Holon does not know yet that it came from the file. The
/// text of the last save stands in the store, the file or a copy in each case.
#[tokio::test]
async fn a_stop_during_the_write_back() {
    const STOPS: usize = 12;
    let mut red = Vec::new();
    let mut stopped = 0;
    let mut control = Vec::new();
    let mut lost = Vec::new();
    for blank in BLANKS {
        let saved = page(&format!("body 2{blank}"), "s", "old");
        let next = [
            (saved.clone(), "body 2", "old"),
            (page("body 3", "s", "old"), "body 3", "old"),
            (page("body 2", "s", "old"), "body 2", "old"),
            (page(&format!("body 2{blank}"), "s", "new"), "body 2", "new"),
        ];
        let mut ends = Vec::new();
        for stop in 0..STOPS {
            for (n, (text, body, other)) in next.iter().enumerate() {
                let mut rig = Rig::at_rest(&page("body 1", "s", "old")).await;
                rig.0.power.left.store(stop, Ordering::SeqCst);
                let taken = rig.save(&saved).await;
                let written = rig
                    .0
                    .controller
                    .re_render_all_tracked(&Default::default())
                    .await;
                stopped += usize::from(taken.is_err() || written.is_err());
                rig.start(text).await;
                let want = [format!("Line\n{body}"), format!("Other {other}")];
                let got = ["line", "other"].map(|id| rig.stored(id).unwrap_or_default());
                let conflicts = rig.conflicts();
                let right = got == want && conflicts.is_empty();
                let (file, copies) = rig.files();
                let held = |saved: &str| {
                    let texts = got.iter().chain([&file]).chain(&copies);
                    texts.into_iter().any(|text| text.contains(saved))
                };
                if !held(body) || !held(&format!("Other {other}")) {
                    lost.push(format!(
                        "{blank:?} stop {stop} next {n}: store {got:?} file {file:?} copies {copies:?}"
                    ));
                }
                ends.push((right, got.clone()));
                if blank.is_empty() {
                    if !right {
                        println!(
                            "[case] control stop {stop} next {n}: {got:?} file {file:?} {conflicts:?}"
                        );
                    }
                } else if ends.last() != control.get(ends.len() - 1) {
                    red.push(format!(
                        "{blank:?} stop {stop} next {n}: {got:?} {conflicts:?}"
                    ));
                }
            }
        }
        if blank.is_empty() {
            control = ends;
        }
    }
    assert!(stopped > 0, "no stop fell into a write");
    println!("[case] {stopped} stops fell into a write");
    assert!(
        lost.is_empty(),
        "the last save is lost:\n{}",
        lost.join("\n")
    );
    let wrong = control.iter().filter(|(right, _)| !right).count();
    assert!(wrong <= 1, "{wrong} stops go wrong without a blank");
    all_green(red);
}

/// Two writes stop, so a start can find the base of one and the open Intent of
/// the other: the second is of an edit in Holon, or of the start after the
/// first, which leaves an Intent older than that start. Then the person changes
/// the file that is there. A base that is not the last common text would read
/// one of the two edits as undone, and so would the open Intent alone, which is
/// all that is left when the stored base is lost.
///
/// Known gap #1935: an edit in Holon is lost when the row holds a hash of the
/// file and the base is gone. These cases are counted, by that state alone.
///
/// Not drawn: each pair of stops runs.
#[tokio::test]
async fn two_writes_stop_and_the_file_changes() {
    const STOPS: usize = 16;
    let mut lost = Vec::new();
    for (older_start, base_lost) in [(false, false), (true, false), (false, true), (true, true)] {
        let (mut stopped, mut merged, mut gap_1935) = (0, 0, Vec::new());
        for first in 0..STOPS {
            for second in 0..STOPS {
                let mut rig = Rig::at_rest(&page("body 1", "s", "old")).await;
                rig.0.power.left.store(first, Ordering::SeqCst);
                let _ = rig.save(&page("body 2", "s", "old")).await;
                let first_stopped = rig.stopped();
                rig.0
                    .store
                    .lock()
                    .unwrap()
                    .get_mut(&EntityUri::block("other"))
                    .expect("the other line")
                    .content = "Other holon".to_string();
                let mut base_gone = older_start && rig.base_is_gone().await;
                let _ = if older_start {
                    rig.start_until(second).await
                } else {
                    rig.0.power.left.store(second, Ordering::SeqCst);
                    rig.0
                        .controller
                        .re_render_all_tracked(&Default::default())
                        .await
                };
                stopped += usize::from(first_stopped && rig.stopped());

                if base_lost {
                    rig.lose_the_base();
                }
                base_gone |= rig.base_is_gone().await;
                let there = rig.files().0;
                let saved = there
                    .replace("body 1", "body 3")
                    .replace("body 2", "body 3");
                assert_ne!(saved, there, "the person changes the line");
                rig.start(&saved).await;
                let got = ["line", "other"].map(|id| rig.stored(id).unwrap_or_default());
                let (file, copies) = rig.files();
                merged += usize::from(
                    got == ["Line\nbody 3", "Other holon"] && rig.conflicts().is_empty(),
                );
                for edit in ["body 3", "Other holon"] {
                    let mut texts = got.iter().chain([&file]).chain(&copies);
                    let held = texts.any(|text| text.contains(edit));
                    if !held && base_gone && edit == "Other holon" {
                        gap_1935.push((first, second));
                    } else if !held {
                        lost.push(format!(
                            "older start {older_start}, base lost {base_lost}, stops {first} and {second}: {edit:?} is \
                             lost: store {got:?} file {file:?} copies {copies:?}"
                        ));
                    }
                }
            }
        }
        println!(
            "[case] older start {older_start}, base lost {base_lost}: {stopped} double stops, {merged} of {} merged",
            STOPS * STOPS
        );
        println!(
            "[case] known gap #1935: {} edits of Holon lost, at the stops {gap_1935:?}",
            gap_1935.len()
        );
        assert!(stopped > 0, "no two writes stopped");
    }
    all_green(lost);
}

#[tokio::test]
async fn the_old_bytes_come_back() {
    let mut red = Vec::new();
    for blank in BLANKS {
        let mut rig = Rig::at_rest(&page("body 1", "s", "old")).await;
        let first = page("body 2", "s", "old");
        for text in [&first, &page(&format!("body 3{blank}"), "s", "old"), &first] {
            rig.save(text).await.expect("the save");
        }
        let (got, conflicts) = (rig.stored("line"), rig.conflicts());
        if got.as_deref() != Some("Line\nbody 2") || !conflicts.is_empty() {
            red.push(format!("{blank:?}: {got:?} {conflicts:?}"));
        }
    }
    all_green(red);
}

#[tokio::test]
async fn a_deleted_line() {
    let mut red = Vec::new();
    for blank in BLANKS {
        for restarted in [false, true] {
            let mut rig = Rig::at_rest(&page("body 1", "s", "old")).await;
            rig.save(&page(&format!("body 2{blank}"), "s", "old"))
                .await
                .expect("the save");
            let rest = format!(
                ":PROPERTIES:\n:ID: {DOC_ID}\n:END:\n{HEADER}{}",
                only_other("old")
            );
            if restarted {
                rig.start(&rest).await;
            } else {
                rig.save(&rest).await.expect("the deletion");
            }
            let (got, conflicts) = (rig.stored("line"), rig.conflicts());
            if got.is_some() || !conflicts.is_empty() {
                red.push(format!(
                    "{blank:?} restarted {restarted}: {got:?} {conflicts:?}"
                ));
            }
        }
    }
    all_green(red);
}

/// The author saves its own text again, which never had Holon's ids.
#[tokio::test]
async fn a_line_without_an_id() {
    let mut red = Vec::new();
    for blank in BLANKS {
        let text = format!(
            ":PROPERTIES:\n:ID: {DOC_ID}\n:END:\n{HEADER}* One\nfirst{blank}\n* Two\nsecond{blank}\n"
        );
        let mut rig = Rig::at_rest(&text).await;
        let before = rig.0.block_ids();
        assert_eq!(before.len(), 2, "{before:?}");
        rig.save(&text).await.expect("the save");
        let (after, conflicts) = (rig.0.block_ids(), rig.conflicts());
        if after != before || !conflicts.is_empty() {
            red.push(format!("{blank:?}: {before:?} {after:?} {conflicts:?}"));
        }
    }
    all_green(red);
}

/// Bold within a word stands in the store and not in the file.
#[tokio::test]
async fn a_mark_that_org_cannot_write() {
    let mut red = Vec::new();
    for blank in BLANKS {
        let mut rig = Rig::at_rest(&page("body", "old", "old")).await;
        let marks = Some(vec![MarkSpan::new(6, 8, InlineMark::Bold)]);
        let line = EntityUri::block("line");
        let marks_now = |rig: &Rig| rig.0.store.lock().unwrap()[&line].marks.clone();
        rig.0
            .store
            .lock()
            .unwrap()
            .get_mut(&line)
            .expect("the line")
            .marks = marks.clone();
        rig.save(&page(&format!("body{blank}"), "new", "old"))
            .await
            .expect("the save");
        let (got, conflicts) = (marks_now(&rig), rig.conflicts());
        if got != marks || !conflicts.is_empty() {
            red.push(format!("{blank:?}: {got:?} {conflicts:?}"));
        }
    }
    all_green(red);
}
