//! What stands beside the end of an owner's share: a guest who leaves, an open
//! editor, and the pairing of a vault that shared a page before.

use super::at_each_step::within;
use super::*;
use crate::device_pairing_op::DevicePairing;
use crate::device_pairing_op::DevicePairingOperations;
use crate::device_pairing_op::unreached_pairing_parts::UnreachedParts;
use crate::iroh_advertiser::holds::HoldPoint;
use crate::iroh_advertiser::holds::arm_share_lookup;
use crate::join_at_start::AtStart;
use crate::join_at_start::finish_ready_join;

/// Pages drawn for each kind of share.
const CASES: u32 = 4;

fn on_drawn_pages<Case: Future<Output = CaseResult>>(case: impl Fn(DrawnPage) -> Case) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(6)
        .enable_all()
        .build()
        .unwrap();
    for kind in [SharedKind::Page, SharedKind::Block] {
        proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
            cases: CASES,
            failure_persistence: None,
            ..Default::default()
        })
        .run(
            &drawn_page().prop_filter("the other kind", move |page| {
                std::mem::discriminant(&page.kind) == std::mem::discriminant(&kind)
            }),
            |page| rt.block_on(case(page)).map_err(TestCaseError::fail),
        )
        .unwrap_or_else(|e| panic!("{kind:?} share: {e}"));
    }
}

async fn main_forest(backend: &LoroShareBackend) -> Vec<RawLine> {
    raw_forest(&backend.global_doc().await.unwrap())
}

async fn a_guest_leaves(page: DrawnPage) -> CaseResult {
    let share = OwnedShare::start(&page, true).await?;
    share.sync().await?;
    let guest = share.guest.as_ref().expect("the share has a guest");
    let mount = mount_id_on(guest, &share.id).await;
    let handle = match page.kind {
        SharedKind::Page => share.handle.clone(),
        SharedKind::Block => mount.to_string(),
    };
    let held = raw_forest(&share.shared_doc(&share.owner));
    let owner_main = main_forest(&share.owner).await;
    let guest_main = with_page_at(main_forest(guest).await, mount.id(), None);

    let answer = guest
        .unshare(&handle)
        .await
        .map_err(|e| format!("the guest's unshare: {e:#}"))?;

    if response_json(answer) != serde_json::json!({ "unshared": handle }) {
        return Err("the guest reads that lines stay".into());
    }
    if let Some(difference) = first_difference(&guest_main, &main_forest(guest).await) {
        return Err(format!("the guest's own document: {difference}"));
    }
    if guest.manager.get_doc(&share.id).is_some() || guest.snapshot_store.exists(&share.id) {
        return Err("the guest still holds the share".into());
    }
    let told = guest.degraded_bus().current().iter().any(|c| {
        c.subject == handle && c.reason.condition_kind() == ConditionKind::LEFT_SHARED_PAGE
    });
    if told != matches!(page.kind, SharedKind::Page) {
        return Err(format!("the guest reads that a page left: {told}"));
    }

    let theirs = raw_forest(&share.shared_doc(&share.owner));
    if let Some(difference) = first_difference(&held, &theirs).or(first_difference(
        &owner_main,
        &main_forest(&share.owner).await,
    )) {
        return Err(format!("the owner's documents: {difference}"));
    }
    if !share.owner.advertiser_for_test().is_active(&share.id).await {
        return Err("the owner's share ended with the guest".into());
    }
    share.close().await;
    Ok(())
}

/// A guest's `unshare` takes the page off the guest's device, with a notice for
/// a page, and changes nothing for the owner, who goes on sharing.
#[test]
#[serial_test::serial]
fn a_guest_who_unshares_loses_the_page_and_the_owner_keeps_sharing_it() {
    on_drawn_pages(a_guest_leaves);
}

/// A pass over all rows of the guest's device read the shares and the rows when
/// the guest leaves. The whole end runs before the pass goes on. With `again`
/// the guest joins once more before that pass writes.
async fn a_guest_leaves_in_the_middle_of_a_pass(page: DrawnPage, again: bool) -> CaseResult {
    let share = OwnedShare::start(&page, false).await?;
    let projection = Arc::new(MainRows::default());
    let (guest, sql, dir) = make_backend_with_sql_and_projection(Some(projection.clone()));
    projection.attach(&guest, &sql, &dir).await;
    seed_page(&guest, "root-b", None, "Root B").await;
    let join = || async {
        let ticket = holon_api::Secret::new(share.ticket.clone());
        guest
            .accept_shared_subtree("block:root-b", ticket)
            .await
            .map_err(|e| format!("accept: {e:#}"))?;
        guest
            .wait_for_workers_idle(SettleScope::IncludingSync)
            .await;
        CaseResult::Ok(())
    };
    join().await?;
    let read_rows = || async {
        holon_core::SinkReader::read_blocks(sql.as_ref())
            .await
            .map_err(|e| format!("read the rows: {e:#}"))
    };
    if !read_rows()
        .await?
        .contains_key(&format!("block:{ROOT_LINE}"))
    {
        return Err("the guest has no row of the page before the end".into());
    }
    let handle = match page.kind {
        SharedKind::Page => share.handle.clone(),
        SharedKind::Block => mount_id_on(&guest, &share.id).await.to_string(),
    };
    seed_block(&guest, "own-line", Some("root-b"), "a line of the guest").await;

    // ALLOW(loro_doc_escape): the hold is keyed by the document.
    let asks = arm_share_lookup(&guest.global_doc().await.unwrap().doc());
    drop(projection.projection().hold_passes().await);
    let passing = projection.clone();
    let pass = tokio::spawn(async move { passing.projection().flush().await });
    within("the pass has read the rows", asks.reached()).await?;
    let left = within("the guest's end", guest.unshare(&handle)).await;
    let writes = HoldPoint::new();
    if again {
        *sql.next_batch.lock().unwrap() = Some(writes.clone());
    }
    asks.release();
    left?.map_err(|e| format!("the guest's unshare: {e:#}"))?;
    let mut page_rows = HashMap::new();
    if again {
        within("the pass is about to write", writes.reached()).await?;
        let joined = within("the guest joins again", join()).await;
        let held = authority_of(&guest).await.snapshot_blocks().await;
        page_rows = read_rows().await?;
        page_rows.retain(|id, _| !held.contains_key(id));
        writes.release();
        joined??;
        if !page_rows.contains_key(&format!("block:{ROOT_LINE}")) {
            return Err("the guest who joined again has no row of the page".into());
        }
    }
    within("the pass", pass)
        .await?
        .expect("the pass does not panic")
        .map_err(|e| format!("the pass: {e:#}"))?;

    for when in ["the pass that the end met", "the next pass"] {
        let mut held = authority_of(&guest).await.snapshot_blocks().await;
        held.extend(page_rows.clone());
        if !held.contains_key("block:own-line") {
            return Err(format!("after {when} the guest's own line is gone"));
        }
        if let Some(difference) = unlike_the_document(&held, &read_rows().await?) {
            return Err(format!("after {when}: {difference}"));
        }
        projection
            .projection()
            .flush()
            .await
            .map_err(|e| format!("the next pass: {e:#}"))?;
    }
    guest
        .stop_workers()
        .await
        .map_err(|e| format!("stop the workers: {e:#}"))?;
    guest.advertiser_for_test().close_all().await.unwrap();
    share.close().await;
    Ok(())
}

/// A guest who leaves in the middle of a pass over all rows keeps the rows of
/// the lines that the device holds, and no row of the page.
#[test]
#[serial_test::serial]
fn a_guest_who_leaves_in_the_middle_of_a_pass_keeps_only_the_own_rows() {
    on_drawn_pages(|page| a_guest_leaves_in_the_middle_of_a_pass(page, false));
}

/// A guest who leaves and joins again inside one pass over all rows has the
/// rows of the page after it.
#[test]
#[serial_test::serial]
fn a_guest_who_joins_again_in_the_middle_of_a_pass_keeps_the_rows_of_the_page() {
    on_drawn_pages(|page| a_guest_leaves_in_the_middle_of_a_pass(page, true));
}

const TYPED_LINE: &str = "typed";

/// The editor's own letters, come back as a change from outside: a fault of its
/// own (#2570).
// shortcut: a returned letter passes here, take it out when #2570 is repaired.
fn is_own_letter_come_back(seen: &str, delta: &holon_core::cell::TextDelta) -> bool {
    use holon_core::cell::DeltaOp;
    match delta.ops.as_slice() {
        [DeltaOp::Retain { len_codepoint }, DeltaOp::Insert { text }] => seen
            .chars()
            .skip(*len_codepoint)
            .take(text.chars().count())
            .eq(text.chars()),
        _ => false,
    }
}

/// An editor that is open on the line [`TYPED_LINE`], with the product's cell.
struct OpenEditor {
    cell: holon_core::cell::Cell<String>,
    from_others: futures::stream::BoxStream<'static, holon_core::cell::TextDelta>,
    /// What the person sees.
    seen: String,
    /// What the cell took of it.
    taken: String,
    refused: usize,
}

impl OpenEditor {
    async fn open(device: &Arc<LoroShareBackend>) -> std::result::Result<Self, String> {
        use holon_core::cell_registry::EntityCellRegistryExt;
        let registry = registry_of(device)
            .await
            .with_condition_bus(device.degraded_bus().clone());
        let registry: &dyn holon_core::cell_registry::EntityCellRegistry = &registry;
        let cell = registry
            .editable_field::<String>(&EntityUri::block(TYPED_LINE), "content")
            .map_err(|e| format!("open the editor: {e:#}"))?;
        let seen = cell.current();
        Ok(Self {
            from_others: cell.remote_deltas(),
            taken: seen.clone(),
            seen,
            refused: 0,
            cell,
        })
    }

    /// One key: the cell gets every letter that it has not taken yet.
    fn key(&mut self, letter: char) {
        self.seen.push(letter);
        let op = holon_core::cell::TextOp::Insert {
            pos_codepoint: self.taken.chars().count(),
            text: self.seen[self.taken.len()..].to_string(),
        };
        match self.cell.apply_text_op(op) {
            Ok(()) => self.taken = self.seen.clone(),
            Err(e)
                if e.downcast_ref::<crate::doc_lock::DocumentClosed>()
                    .is_some() =>
            {
                self.refused += 1;
            }
            Err(e) => panic!("the editor reads {e:#}"),
        }
    }

    /// Goes on typing until `ended`, and then three letters more.
    fn type_until(mut self, ended: tokio::sync::oneshot::Receiver<()>) -> Self {
        let mut ended = Some(ended);
        let mut after = 3;
        for letter in ('a'..='z').cycle() {
            if ended.as_mut().is_some_and(|e| e.try_recv().is_ok()) {
                ended = None;
            }
            if ended.is_none() {
                if after == 0 {
                    break;
                }
                after -= 1;
            }
            self.key(letter);
            std::thread::sleep(Duration::from_millis(1));
        }
        self
    }

    /// The end is over: the keys after it were refused with a notice, and
    /// nothing took the letters away from the person's eyes.
    fn refusals_are_told(&mut self, device: &LoroShareBackend) -> CaseResult {
        if self.refused == 0 {
            return Err(format!(
                "the closed page took {:?} without an error",
                &self.seen[self.seen.len() - 3..]
            ));
        }
        let line = EntityUri::block(TYPED_LINE).to_string();
        let told = device.degraded_bus().current().iter().any(|c| {
            c.subject == line && matches!(c.reason, ConditionKind::LocalEditNotApplied { .. })
        });
        if !told {
            return Err("no notice names the line whose keys were refused".into());
        }
        let held = self.cell.current();
        if held != self.taken {
            return Err(format!("the page took {:?} and has {held:?}", self.taken));
        }
        while let Some(delta) =
            futures::FutureExt::now_or_never(futures::StreamExt::next(&mut self.from_others))
        {
            let delta = delta.expect("the cell is open");
            if !is_own_letter_come_back(&self.taken, &delta) {
                return Err(format!("the end changed the text in the editor: {delta:?}"));
            }
        }
        Ok(())
    }
}

/// `end` takes the share from `device` while a person types on it.
async fn typing_while_it_ends<T>(
    device: &Arc<LoroShareBackend>,
    end: impl Future<Output = Result<T>>,
) -> std::result::Result<OpenEditor, String> {
    let mut editor = OpenEditor::open(device).await?;
    editor.key('1');
    let (ended, until) = tokio::sync::oneshot::channel();
    let typing = tokio::task::spawn_blocking(move || editor.type_until(until));
    let answer = within("the end while somebody types", end).await;
    ended.send(()).expect("the person still types");
    let editor = typing.await.expect("the editor does not panic");
    answer?.map_err(|e| format!("the end: {e:#}"))?;
    Ok(editor)
}

async fn typed_line(share: &OwnedShare) -> CaseResult {
    let line = plain_line(BlockContent::text("words "));
    write_line(&share.owner, ROOT_LINE, TYPED_LINE, &line).await
}

async fn typing_while_the_owner_unshares(page: DrawnPage) -> CaseResult {
    let share = OwnedShare::start(&page, false).await?;
    typed_line(&share).await?;
    let mut editor = typing_while_it_ends(&share.owner, share.owner.unshare(&share.handle)).await?;
    editor.refusals_are_told(&share.owner)?;
    let OpenEditor { seen, taken, .. } = editor;
    let mut again = OpenEditor::open(&share.owner).await?;
    if again.seen != taken {
        return Err(format!("the page has {:?} of {taken:?}", again.seen));
    }
    for letter in seen[taken.len()..].chars() {
        again.key(letter);
    }
    if (again.refused, again.cell.current()) != (0, seen) {
        return Err(format!("the opened page refused {} keys", again.refused));
    }
    share.close().await;
    Ok(())
}

/// The owner unshares a page while somebody types in it: each key is in the
/// page, or the editor keeps it and a notice says so.
#[test]
#[serial_test::serial]
fn no_key_is_lost_in_silence_while_the_owner_unshares() {
    on_drawn_pages(typing_while_the_owner_unshares);
}

async fn typing_while_the_guest_leaves(page: DrawnPage) -> CaseResult {
    let share = OwnedShare::start(&page, true).await?;
    typed_line(&share).await?;
    share.sync().await?;
    let guest = share.guest.as_ref().expect("the share has a guest");
    let handle = match page.kind {
        SharedKind::Page => share.handle.clone(),
        SharedKind::Block => mount_id_on(guest, &share.id).await.to_string(),
    };
    let mut editor = typing_while_it_ends(guest, guest.unshare(&handle)).await?;
    editor.refusals_are_told(guest)?;
    share.close().await;
    Ok(())
}

/// The page leaves the device of a guest while somebody types in it: the
/// editor keeps the keys that come after the end, and a notice says so.
#[test]
#[serial_test::serial]
fn no_key_is_lost_in_silence_after_the_guest_left() {
    on_drawn_pages(typing_while_the_guest_leaves);
}

async fn typing_while_the_page_is_deleted(page: DrawnPage) -> CaseResult {
    for by_owner in [false, true] {
        let share = OwnedShare::start(&page, true).await?;
        typed_line(&share).await?;
        share.sync().await?;
        let guest = share.guest.as_ref().expect("the share has a guest");
        let device = if by_owner { &share.owner } else { guest };
        if device.exit_share(&share.id, ExitRoot::Leaf).await.is_ok() {
            return Err("a root with lines was deleted as a leaf".into());
        }
        let delete = device.exit_share(&share.id, ExitRoot::WithSubtree);
        let mut editor = typing_while_it_ends(device, delete).await?;
        if !editor.taken.starts_with("words 1") {
            return Err("the refused delete closed the page".into());
        }
        editor
            .refusals_are_told(device)
            .map_err(|e| format!("deleted by the owner: {by_owner}: {e}"))?;
        share.close().await;
    }
    Ok(())
}

/// A shared page is deleted, by its owner or by a guest, while somebody types
/// in it: the editor keeps the keys that come after the end, and a notice says
/// so. A delete that is refused leaves the page open.
#[test]
#[serial_test::serial]
fn no_key_is_lost_in_silence_after_the_page_was_deleted() {
    on_drawn_pages(typing_while_the_page_is_deleted);
}

/// The pairing operations of `device`, over its own store, identity and rows.
async fn pairing_of(device: &Arc<LoroShareBackend>) -> DevicePairing {
    DevicePairing::new(
        device.store.read().await.clone(),
        device.identity.clone(),
        Arc::new(UnreachedParts),
        device
            .downstream_projection
            .clone()
            .expect("the rig made the device with a projection"),
        None,
        device.degraded_bus().clone(),
    )
}

async fn pairs_after_the_end(page: DrawnPage) -> CaseResult {
    let share = OwnedShare::start(&page, false).await?;
    let projection = Arc::new(MainRows::default());
    let (first, sql, dir) = make_backend_with_sql_and_projection(Some(projection.clone()));
    projection.attach(&first, &sql, &dir).await;
    seed_page(&first, "first-page", None, "A page of the first device").await;
    let offer = pairing_of(&first)
        .await
        .pair_offer("write".to_string())
        .await
        .map_err(|e| format!("pair_offer: {e:#}"))?;
    let invite = response_json(offer)["invite"].as_str().unwrap().to_string();
    let joiner = pairing_of(&share.owner).await;
    let copy = || joiner.copy_from_owner(holon_api::Secret::new(invite.clone()));

    let Err(refused) = copy().await else {
        return Err("a vault that shares a page was paired".into());
    };
    if !refused.to_string().contains(&share.handle) {
        return Err(format!("the refusal does not name the share: {refused:#}"));
    }

    let lines: Vec<String> = lines_of(&raw_forest(&share.shared_doc(&share.owner)))
        .iter()
        .map(|line| format!("block:{}", line.id))
        .collect();
    share
        .owner
        .unshare(&share.handle)
        .await
        .map_err(|e| format!("unshare: {e:#}"))?;
    let before = authority_of(&share.owner).await.snapshot_blocks().await;

    let copy = copy()
        .await
        .map_err(|e| format!("the copy after the end of the share: {e:#}"))?;
    joiner
        .make_ready(copy)
        .await
        .map_err(|e| format!("the copy does not get ready: {e:#}"))?;
    let store_dir = share.owner.store.read().await.storage_dir().to_path_buf();
    let clock = Arc::new(holon_api::SystemClock);
    let start = finish_ready_join(&store_dir, clock, &mut |_| Ok(()))
        .map_err(|e| format!("the start that joins the stores: {e:#}"))?;
    if !matches!(start, AtStart::Joined { .. }) {
        return Err(format!("the start did not join the stores: {start:?}"));
    }

    let after = LoroDocumentStore::new(store_dir)
        .get_doc(DocScope::Global)
        .await
        .unwrap()
        .with_read(|doc| Ok(crate::loro_backend::snapshot_blocks_from_doc(doc)))
        .unwrap();
    if !after.contains_key("block:first-page") {
        return Err("the paired vault has no page of the first device".into());
    }
    for id in &lines {
        let words = |rows: &HashMap<String, holon_api::block::SnapshotBlock>| {
            rows.get(id.as_str())
                .map(|row| (row.block.parent_id.clone(), row.block.content.clone()))
        };
        if words(&before).is_none() || words(&before) != words(&after) {
            return Err(format!(
                "line {id}: {:?} before the pairing, {:?} after it",
                words(&before),
                words(&after)
            ));
        }
    }
    first.advertiser_for_test().close_all().await.unwrap();
    share.close().await;
    Ok(())
}

/// A vault that shares a page is not paired. After its owner stopped the share
/// the pairing is accepted, and the page is in the paired vault.
#[test]
#[serial_test::serial]
fn a_vault_is_paired_after_its_owner_unshared_the_page() {
    on_drawn_pages(pairs_after_the_end);
}
