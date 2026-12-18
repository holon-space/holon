//! A write-back the controller cannot land is disclosed to the user, naming
//! the file and the reason, and comes back marked disclosed, so the write-back
//! loop has nothing left to only log.
//!
//! The first test is one example, not a PBT: the seam is a block whose id no
//! org `:ID:` line can carry, the render's one refusal a double store can
//! reach; the id collision of a pair's conflict copy is driven end to end by
//! the two-instance PBT.

use holon_api::block::Block;
use holon_api::entity_uri::EntityUri;
use holon_filesystem::BlockDelta;
use holon_filesystem::IngestOutcome;
use org_vault_double::DOC_ID;
use org_vault_double::vault;

use crate::org_vault_double;

#[tokio::test]
async fn a_refused_writeback_is_disclosed_with_its_file_and_marked() {
    let page = EntityUri::block(DOC_ID);
    let block = Block::new_text(EntityUri::block(":bad"), page.clone(), "bad");
    let mut v = vault();
    let path = v.path.clone();
    let _ = v.controller.on_file_changed(&path).await.unwrap();
    v.put(block.clone());

    // The holder renders only once it holds every member the store does, so
    // the batch carries the whole document, each block after its sibling.
    let page_block = v.docs.by_id.lock().unwrap()[&page].clone();
    let mut kids: Vec<Block> = v
        .store
        .lock()
        .unwrap()
        .values()
        .filter(|b| b.parent_id == page && b.id != block.id)
        .cloned()
        .collect();
    kids.sort_by(|a, b| a.id.as_str().cmp(b.id.as_str()));
    kids.push(block);
    let mut batch = vec![(
        page.clone(),
        BlockDelta::Upsert {
            block: page_block,
            prev: None,
        },
    )];
    let mut prev = None;
    for kid in kids {
        let id = kid.id.clone();
        batch.push((page.clone(), BlockDelta::Upsert { block: kid, prev }));
        prev = Some(id);
    }
    let verdicts = v.controller.on_block_changed_coalesced(&batch).await;

    let [(doc, verdict)] = verdicts.as_slice() else {
        panic!("one document changed, got {verdicts:?}");
    };
    assert_eq!(doc, &page);
    let err = verdict
        .as_ref()
        .expect_err("the render must refuse the file");
    assert!(
        holon_filesystem::already_disclosed(err),
        "the refusal must come back marked disclosed: {err:#}"
    );
    let file = path.display().to_string();
    let calls = v.disclosures.calls();
    assert!(
        calls
            .iter()
            .any(|c| c.starts_with(&format!("lossy {file}: ")) && c.contains("not written")),
        "the refusal must be disclosed naming {file} and the reason: {calls:?}"
    );
}

/// A file that claims the page of another file is refused, and the notice
/// stands as long as the refused text is in the file, also when an edit in
/// Holon makes the store equal to the file's last good text, and after a next
/// edit. With the good text the edits are in the file, or the notice stays: the
/// file has a copy of the note that now is the page's own.
///
/// One example, not a PBT: the refusal needs two pages and one move between
/// them, and no value drawn for them reaches another branch.
#[tokio::test]
async fn a_file_that_claims_another_page_keeps_its_notice_until_it_is_good() {
    for has_a_copy in [false, true] {
        a_refused_file_gets_its_good_text_back(has_a_copy).await;
    }
}

/// `has_a_copy`: the good text of the file has a copy of the note that moves
/// to it.
async fn a_refused_file_gets_its_good_text_back(has_a_copy: bool) {
    let mut v = org_vault_double::vault();
    let (pa, pb) = (EntityUri::block(DOC_ID), EntityUri::block("pb"));
    let mut page = Block::new_text(pb.clone(), EntityUri::no_parent(), "B");
    page.set_page(true);
    v.put(page);
    let (a, b) = (v.path.clone(), v.path.with_file_name("B.org"));
    let note = |name: &str| format!("* Note {name}\n:PROPERTIES:\n:ID: {name}\n:END:\n");
    let a_text = format!("#+ID: {DOC_ID}\n{}{}", note("x"), note("o"));
    let own = format!("#+ID: pb\n{}", note("y"));
    let good = match has_a_copy {
        true => format!("{own}{}", note("x")),
        false => own.clone(),
    };
    v.controller.initialize().await.unwrap();
    for (path, text) in [(&a, &a_text), (&b, &own), (&b, &good)] {
        std::fs::write(path, text).unwrap();
        let outcome = v.controller.on_file_changed(path).await.unwrap();
        assert_eq!(outcome, IngestOutcome::Ingested, "{}", path.display());
    }

    let refused = format!("{a_text}* Typed by the user\n");
    std::fs::write(&b, &refused).unwrap();
    let outcome = v.controller.on_file_changed(&b).await.unwrap();
    assert!(
        matches!(outcome, IngestOutcome::RefusedWhileClaimed(_)),
        "premise: {outcome:?}"
    );
    let ends = [
        format!("recovered {}", b.display()),
        format!("cleared {}", b.display()),
    ];
    let (calls, disclosures) = (v.disclosures.calls().len(), v.disclosures.clone());
    let ended = || {
        let calls = disclosures.calls().split_off(calls);
        calls
            .into_iter()
            .filter(|call| ends.iter().any(|end| call.starts_with(end)))
            .collect::<Vec<_>>()
    };

    for (id, content) in [("x", "Note x"), ("y", "Edited in Holon")] {
        let id = EntityUri::block(id);
        let mut block = v.store.lock().unwrap().get(&id).unwrap().clone();
        block.content = content.to_string();
        if block.parent_id == pa {
            block.parent_id = pb.clone();
            v.put(block.clone());
            let left = BlockDelta::Remove(id);
            v.controller.on_block_changed(&pa, &left).await.unwrap();
        } else {
            v.store.lock().unwrap().insert(id, block.clone());
        }
        v.controller.seed_holder_from_authority(&pb).await.unwrap();
        let written = v
            .controller
            .on_block_changed(&pb, &BlockDelta::Upsert { block, prev: None })
            .await;
        v.controller.drive_writeback_net().await.unwrap();
        assert_eq!(
            std::fs::read_to_string(&b).unwrap(),
            refused,
            "Holon wrote over the refused text: {written:?}"
        );
        assert_eq!(
            ended(),
            Vec::<String>::new(),
            "the notice ended after {content:?}: {written:?}"
        );
    }

    std::fs::write(&b, &good).unwrap();
    let outcome = v.controller.on_file_changed(&b).await.unwrap();
    // With a copy of note x both endings are good; the notice and the file
    // judge them.
    if !has_a_copy {
        assert_eq!(outcome, IngestOutcome::Ingested);
    }
    v.controller.drive_writeback_net().await.unwrap();
    let text = std::fs::read_to_string(&b).unwrap();
    if has_a_copy && ended().is_empty() {
        assert_eq!(text, good, "Holon wrote into a file it calls refused");
        return;
    }
    assert!(!ended().is_empty(), "the notice outlives the refused text");
    assert!(
        text.contains("Note x") && text.contains("Edited in Holon"),
        "the edits that waited are not in the file: {text}"
    );
}

/// After a start only the alias tells that a refused file is the file of its
/// page: a new title of the page makes no second file, and the text that only
/// the refused file has stays.
///
/// One example, not a PBT: the refusal needs one scan order of three files
/// that have the same note.
#[tokio::test]
async fn a_new_title_leaves_a_file_that_the_start_refused() {
    let aliases = std::sync::Arc::new(org_vault_double::MapAliasRegistrar::default());
    let mut v = org_vault_double::vault().with_alias_registrar(aliases.clone());
    let [plan, tasks] = ["Plan", "Tasks"].map(|title| {
        let mut page = Block::new_text(EntityUri::block(title), EntityUri::no_parent(), title);
        page.set_page(true);
        v.put(page);
        v.path.with_file_name(format!("{title}.org"))
    });
    let notes = v.path.clone();
    v.controller.initialize().await.unwrap();
    let texts = [
        (&notes, format!("#+ID: {DOC_ID}\n{}", note("x"))),
        (&plan, format!("#+ID: Plan\n{}", note("y"))),
        (&tasks, format!("#+ID: Tasks\n{}", note("z"))),
    ];
    for (path, text) in &texts {
        std::fs::write(path, text).unwrap();
        let outcome = v.controller.on_file_changed(path).await.unwrap();
        assert_eq!(outcome, IngestOutcome::Ingested, "{}", path.display());
    }

    // Holon is closed: the user copies note z into both other files.
    let copied = |text: &str| format!("{text}{}", note("z"));
    std::fs::write(&notes, copied(&texts[0].1)).unwrap();
    let refused = format!("{}* Typed by the user\n", copied(&texts[1].1));
    std::fs::write(&plan, &refused).unwrap();
    let mut c = v.restart().with_alias_registrar(aliases);
    c.initialize().await.unwrap();
    c.begin_initial_scan();
    let outcome = c.on_file_changed(&notes).await.unwrap();
    assert_eq!(
        outcome,
        IngestOutcome::Ingested,
        "the first file with note z"
    );
    let outcome = c.on_file_changed(&plan).await.unwrap();
    assert!(
        matches!(outcome, IngestOutcome::RefusedWhileClaimed(_)),
        "premise: {outcome:?}"
    );
    // The test needs only the refusal of Plan.org; the scan order leaves this
    // one open.
    let _outcome = c.on_file_changed(&tasks).await.unwrap();
    c.finish_initial_scan(30_000).await.unwrap();
    c.materialize_missing_page_files().await.unwrap();

    let id = EntityUri::block("Plan");
    let mut block = v.store.lock().unwrap()[&id].clone();
    block.content = "Renamed".to_string();
    v.put(block.clone());
    let retitled = BlockDelta::Upsert { block, prev: None };
    let seen = c.on_block_changed(&id, &retitled).await;
    c.drive_writeback_net().await.unwrap();
    let left = std::fs::read_to_string(&plan).ok();
    assert_eq!(left.as_ref(), Some(&refused), "the refused text: {seen:?}");
    let second = plan.with_file_name("Renamed.org");
    assert!(!second.exists(), "the page has two files: {seen:?}");
}

/// A change of the page in Holon while its file is refused.
#[derive(Clone, Copy, Debug, PartialEq)]
enum InTheHold {
    Edited,
    Added,
    Deleted,
    Moved,
    Reordered,
    /// Note x moves from page A to page B.
    TakesX,
}

/// Page B with the notes y, z and w. Its file has a copy of note x of page A if
/// `copy` is set. `refuse` makes the file claim page A.
struct RefusedPage {
    v: org_vault_double::Vault,
    pb: EntityUri,
    b: std::path::PathBuf,
    a_text: String,
    good: String,
    notices: usize,
}

fn note(name: &str) -> String {
    format!("* Note {name}\n:PROPERTIES:\n:ID: {name}\n:END:\n")
}

impl RefusedPage {
    async fn new(copy: bool) -> Self {
        let mut v = org_vault_double::vault();
        let pb = EntityUri::block("pb");
        let mut page = Block::new_text(pb.clone(), EntityUri::no_parent(), "B");
        page.set_page(true);
        v.put(page);
        let b = v.path.with_file_name("B.org");
        let a_text = format!("#+ID: {DOC_ID}\n{}{}", note("x"), note("o"));
        let own = format!("#+ID: pb\n{}{}{}", note("y"), note("z"), note("w"));
        let good = match copy {
            true => format!("{own}{}", note("x")),
            false => own.clone(),
        };
        v.controller.initialize().await.unwrap();
        for (path, text) in [(&v.path.clone(), &a_text), (&b, &own), (&b, &good)] {
            std::fs::write(path, text).unwrap();
            let outcome = v.controller.on_file_changed(path).await.unwrap();
            assert_eq!(outcome, IngestOutcome::Ingested, "{}", path.display());
        }
        let mut page = Self {
            v,
            pb,
            b,
            a_text,
            good,
            notices: 0,
        };
        page.seed().await;
        page
    }

    async fn seed(&mut self) {
        for page in [EntityUri::block(DOC_ID), self.pb.clone()] {
            let c = &mut self.v.controller;
            c.seed_holder_from_authority(&page).await.unwrap();
        }
    }

    async fn refuse(&mut self) {
        std::fs::write(&self.b, &self.a_text).unwrap();
        let outcome = self.v.controller.on_file_changed(&self.b).await.unwrap();
        assert!(
            matches!(outcome, IngestOutcome::RefusedWhileClaimed(_)),
            "premise: {outcome:?}"
        );
        self.notices = self.v.disclosures.calls().len();
    }

    /// The feed of block changes ends and starts again, as its supervisor does
    /// after an error. What the full render cannot write it discloses.
    async fn feed_starts_again(&mut self) {
        self.v.controller.reset_holder();
        self.seed().await;
        let c = &mut self.v.controller;
        let _ = c.re_render_all_tracked(&Default::default()).await;
    }

    /// Tells the controller that Holon changed `page`. The write-back loop
    /// discloses an error of it, as the first test of this file says.
    async fn tell(&mut self, page: &EntityUri, delta: BlockDelta) {
        let c = &mut self.v.controller;
        let _ = c.on_block_changed(page, &delta).await;
        c.drive_writeback_net().await.unwrap();
    }

    /// The stored `block` after the sibling that the store has before it.
    fn upsert(&self, block: Block) -> BlockDelta {
        let children = self.v.children.lock().unwrap();
        let siblings = &children[&block.parent_id];
        let at = siblings.iter().position(|id| *id == block.id).unwrap();
        let prev = at.checked_sub(1).map(|at| siblings[at].clone());
        BlockDelta::Upsert { block, prev }
    }

    async fn retitle(&mut self, id: &str, title: &str) {
        let mut block = self.v.store.lock().unwrap()[&EntityUri::block(id)].clone();
        block.content = title.to_string();
        self.v
            .store
            .lock()
            .unwrap()
            .insert(block.id.clone(), block.clone());
        let (pb, delta) = (self.pb.clone(), self.upsert(block));
        self.tell(&pb, delta).await;
    }

    async fn change(&mut self, change: InTheHold) {
        let stored = |id: &str| self.v.store.lock().unwrap()[&EntityUri::block(id)].clone();
        let pb = self.pb.clone();
        let block = match change {
            InTheHold::Edited => return self.retitle("y", "Edited in Holon").await,
            InTheHold::Deleted => {
                let z = EntityUri::block("z");
                self.v.forget(&z);
                return self.tell(&pb, BlockDelta::Remove(z)).await;
            }
            InTheHold::Added => Block::new_text(EntityUri::block("n"), pb.clone(), "Note n"),
            InTheHold::Moved => {
                let mut z = stored("z");
                z.parent_id = EntityUri::block("y");
                z
            }
            InTheHold::Reordered => stored("y"),
            InTheHold::TakesX => {
                let mut x = stored("x");
                x.parent_id = pb.clone();
                x
            }
        };
        self.v.put(block.clone());
        if change == InTheHold::TakesX {
            let left = BlockDelta::Remove(block.id.clone());
            self.tell(&EntityUri::block(DOC_ID), left).await;
        }
        let delta = self.upsert(block);
        self.tell(&pb, delta).await;
    }

    async fn save(&mut self, text: &str) {
        std::fs::write(&self.b, text).unwrap();
        // A read that fails keeps the file refused; the notices tell.
        let _ = self.v.controller.on_file_changed(&self.b).await;
        self.v.controller.drive_writeback_net().await.unwrap();
    }

    async fn polls_render_nothing(&mut self, case: &str) {
        let before = self.v.disclosures.faithful_renders();
        for _ in 0..20 {
            self.v.controller.poll_tracked_files().await.unwrap();
        }
        let renders = self.v.disclosures.faithful_renders() - before;
        assert_eq!(renders, 0, "{case}: renders of 20 polls");
    }

    fn file(&self) -> Vec<String> {
        let text = std::fs::read_to_string(&self.b).unwrap();
        let heading = |l: &&str| l.starts_with('*');
        text.lines().filter(heading).map(str::to_string).collect()
    }

    fn store(&self) -> Vec<String> {
        let (store, children) = (
            self.v.store.lock().unwrap(),
            self.v.children.lock().unwrap(),
        );
        let mut out = Vec::new();
        let mut open = vec![(self.pb.clone(), 0)];
        while let Some((id, depth)) = open.pop() {
            if depth > 0 {
                out.push(format!("{} {}", "*".repeat(depth), store[&id].content));
            }
            let below = children.get(&id).into_iter().flatten().rev();
            open.extend(below.map(|c| (c.clone(), depth + 1)));
        }
        out
    }

    /// The notice of B.org ended since the refused save.
    fn ended(&self) -> bool {
        let file = self.b.display().to_string();
        self.v.disclosures.calls()[self.notices..]
            .iter()
            .any(|c| c.starts_with(&format!("recovered {file}")))
    }

    fn in_step(&self, when: &str) {
        assert_eq!(self.file(), self.store(), "{when}: the file and the store");
        assert!(self.ended(), "{when}: the notice stays");
    }

    async fn restart(&mut self) {
        let mut c = self.v.restart();
        c.initialize().await.unwrap();
        c.begin_initial_scan();
        for path in [&self.v.path, &self.b] {
            let outcome = c.on_file_changed(path).await.unwrap();
            assert_eq!(outcome, IngestOutcome::Ingested, "{}", path.display());
        }
        c.finish_initial_scan(30_000).await.unwrap();
        c.drive_writeback_net().await.unwrap();
        self.v.controller = c;
        self.feed_starts_again().await;
    }
}

/// When a refused file gets its good text back, that text undoes no change
/// that Holon made meanwhile. The changes are in the file, and one more drive
/// and two restarts change nothing; or the notice stays and the file is as the
/// user saved it. The notice stays only if the file has a copy of note x that
/// now is the page's own.
///
/// Fixed cases, not a PBT: they are the product of all changes, places of the
/// move of note x, with and without a copy, with and without a new start of the
/// feed. The next start ends a notice that stays: then the file and the store
/// hold the same, with the text of each change. The place that Holon gave to a
/// note is not a part of this.
#[tokio::test]
async fn the_good_text_of_a_refused_file_undoes_no_change_made_in_holon() {
    use InTheHold::*;
    let (mut cases, mut stayed) = (0, 0);
    for change in [Edited, Added, Deleted, Moved, Reordered] {
        let orders = [
            vec![change],
            vec![TakesX, change],
            vec![change, TakesX],
            vec![Edited, TakesX, change],
        ];
        for changes in orders {
            for (copy, feed_starts_again) in
                [(false, false), (false, true), (true, false), (true, true)]
            {
                let case =
                    format!("copy {copy}, {changes:?}, feed starts again {feed_starts_again}");
                let mut p = RefusedPage::new(copy).await;
                p.refuse().await;
                for change in &changes {
                    p.change(*change).await;
                }
                if feed_starts_again {
                    p.feed_starts_again().await;
                }
                assert!(!p.ended(), "{case}: the notice ended in the hold");
                let (expected, good) = (p.store(), p.good.clone());
                p.save(&good).await;
                assert_eq!(p.store(), expected, "{case}: the old text undid a change");
                cases += 1;
                if copy && changes.contains(&TakesX) && !p.ended() {
                    let text = std::fs::read_to_string(&p.b).unwrap();
                    assert_eq!(text, good, "{case}: Holon wrote into a refused file");
                    stayed += 1;
                    p.restart().await;
                    p.in_step(&format!("{case}: after the next start"));
                    let notes = |mut lines: Vec<String>| {
                        for line in &mut lines {
                            *line = line.trim_start_matches('*').to_string();
                        }
                        lines.sort();
                        lines
                    };
                    assert_eq!(notes(p.store()), notes(expected), "{case}");
                    continue;
                }
                let own_copy = |l: &&String| !copy || changes.contains(&TakesX) || *l != "* Note x";
                let file = |p: &RefusedPage| {
                    p.file()
                        .iter()
                        .filter(own_copy)
                        .cloned()
                        .collect::<Vec<_>>()
                };
                assert!(p.ended(), "{case}: the notice stays");
                assert_eq!(file(&p), expected, "{case}: the file and the store");
                p.v.controller.drive_writeback_net().await.unwrap();
                for start in 0..3 {
                    assert_eq!(file(&p), expected, "{case}: after {start} starts");
                    assert_eq!(p.store(), expected, "{case}: after {start} starts");
                    p.restart().await;
                }
            }
        }
    }
    println!("{cases} cases, the notice stayed in {stayed}");
}

/// While a notice stays because the file has a copy of note x, polls render
/// nothing. The notice ends when the user takes the copy out, and when note x
/// goes back to page A: without another change the file then is as the store
/// has it, and no read or write follows.
///
/// Fixed cases, not a PBT: they are all changes that the page can have then,
/// with each of the two ends.
#[tokio::test]
async fn a_file_that_stays_refused_costs_nothing_until_it_changes() {
    use InTheHold::*;
    for change in [
        None,
        Some(Edited),
        Some(Added),
        Some(Deleted),
        Some(Moved),
        Some(Reordered),
    ] {
        for x_goes_back in [false, true] {
            let case = format!("{change:?}, x goes back {x_goes_back}");
            let mut p = RefusedPage::new(true).await;
            p.refuse().await;
            if let Some(change) = change {
                p.change(change).await;
            }
            p.change(TakesX).await;
            let good = p.good.clone();
            p.save(&good).await;
            p.polls_render_nothing(&case).await;
            assert!(!p.ended(), "premise, {case}: the notice stays");
            if !x_goes_back {
                p.save(&good.replace(&note("x"), "")).await;
                p.in_step(&case);
                continue;
            }
            let (pa, pb) = (EntityUri::block(DOC_ID), p.pb.clone());
            let mut x = p.v.store.lock().unwrap()[&EntityUri::block("x")].clone();
            x.parent_id = pa.clone();
            p.v.put(x.clone());
            p.tell(&pb, BlockDelta::Remove(x.id.clone())).await;
            // The feed also sends each block that has a new previous sibling.
            let left = p.v.children.lock().unwrap()[&pb].clone();
            for id in left {
                let block = p.v.store.lock().unwrap()[&id].clone();
                let delta = p.upsert(block);
                p.tell(&pb, delta).await;
            }
            let delta = p.upsert(x);
            p.tell(&pa, delta).await;
            assert!(p.ended(), "{case}: the notice stays");
            let mut file = p.file();
            file.retain(|line| line != "* Note x");
            assert_eq!(file, p.store(), "{case}: the file and the store");
            p.polls_render_nothing(&case).await;
        }
    }
}

/// Another save comes after Holon read the good text and before it writes its
/// own change: both are in the file and in the store.
///
/// One example, not a PBT: it is one place between a read and a write.
#[tokio::test]
async fn a_save_between_the_good_text_and_the_write_stays() {
    let mut p = RefusedPage::new(false).await;
    p.refuse().await;
    p.change(InTheHold::Edited).await;
    let good = p.good.clone();
    let outside = good.replace("* Note z\n", "* Saved outside\n");
    p.v.disclosures.save_at_recovery(&p.b, &outside);
    p.save(&good).await;
    p.in_step("after the save");
    assert_eq!(
        p.file(),
        ["* Edited in Holon", "* Saved outside", "* Note w"]
    );
}

/// Holon cannot write its change when the good text is back: the file stays as
/// the user saved it and a notice names it. The change is in the file after the
/// next change or the next start that can write.
///
/// Two examples, not a PBT: the next write or the next start.
#[cfg(unix)]
#[tokio::test]
async fn a_write_that_fails_at_the_good_text_is_owed_with_a_notice() {
    use std::os::unix::fs::PermissionsExt;
    for restart in [false, true] {
        let mut p = RefusedPage::new(false).await;
        p.refuse().await;
        p.change(InTheHold::Edited).await;
        let good = p.good.clone();
        let root = p.b.parent().unwrap().to_path_buf();
        let mode =
            |mode| std::fs::set_permissions(&root, std::fs::Permissions::from_mode(mode)).unwrap();
        mode(0o500);
        p.save(&good).await;
        mode(0o755);
        assert_eq!(std::fs::read_to_string(&p.b).unwrap(), good, "{restart}");
        let stalled = format!("stalled {}", p.b.display());
        let calls = p.v.disclosures.calls();
        let last = calls.iter().rfind(|c| c.contains("B.org")).unwrap();
        assert!(last.starts_with(&stalled), "restart {restart}: {calls:?}");
        match restart {
            true => p.restart().await,
            false => p.retitle("w", "Edited later").await,
        }
        assert_eq!(p.file()[0], "* Edited in Holon", "restart {restart}");
        p.in_step(&format!("restart {restart}"));
    }
}
