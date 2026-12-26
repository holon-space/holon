//! The end of an owner's share, stopped before each of its steps while
//! somebody uses the page, the device stops, or the step fails.

use holon_api::repository::CoreOperations;
use holon_api::repository::Traversal;
use holon_core::block_ordering::BlockCreateRequest;
use holon_core::cell_registry::EntityCellRegistry;

use super::*;
use crate::doc_lock::DocLock;
use crate::doc_lock::DocumentClosed;
use crate::iroh_advertiser::holds::Hold;
use crate::iroh_advertiser::holds::arm_import;
use crate::iroh_advertiser::holds::arm_share_lookup;
use crate::shared_tree::SharedTreeStore;

/// The line that the actors write; the page ends with it.
const WRITTEN: &str = "written";
const WORDS: &str = "words";
/// The line that an actor adds under it.
const CHILD: &str = "child";
const LATE: &str = "late words";
/// Pages drawn for each order; with five actors each step is reached 20 times.
const CASES: u32 = 4;

/// The longest end that a person who goes on typing may meet.
const END_WHILE_TYPING: Duration = Duration::from_secs(2);

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Actor {
    /// An editor that found the document of the share before the end began.
    OpenEditor,
    /// A write that looks the line up when it comes.
    NewWrite,
    GuestRound,
    Lookup,
    /// The files of this moment are what the next two starts find.
    Crash,
}

const ACTORS: [Actor; 5] = [
    Actor::OpenEditor,
    Actor::NewWrite,
    Actor::GuestRound,
    Actor::Lookup,
    Actor::Crash,
];

/// An order in which the end meets something that began before it.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Before {
    /// The owner has a guest's words, but has not imported them.
    GuestRoundInFlight,
    /// The lookup did not find the line in the main document and has not
    /// asked the shares.
    WriteLooksUp,
    NewChildLooksUp,
    /// The same for a file that names the line and is read again.
    IngestLooksUp,
    /// A walk over all blocks read the main document, but not the shares.
    WalkOverAll,
}

pub(super) async fn within<T>(
    what: &str,
    wait: impl Future<Output = T>,
) -> std::result::Result<T, String> {
    tokio::time::timeout(STOP_HANG, wait)
        .await
        .map_err(|_| format!("{what}: hung"))
}

fn text_of(doc: &LoroDocument, line: &str) -> String {
    doc.with_read(|doc| {
        let node = find_tree_id_by_stable_id(doc, &EntityUri::block(line)).expect("the line");
        let meta = doc
            .get_tree(crate::loro_backend::TREE_NAME)
            .get_meta(node)
            .unwrap();
        match meta.get("content_raw") {
            Some(loro::ValueOrContainer::Container(Container::Text(text))) => Ok(text.to_string()),
            other => panic!("the words of {line} are {other:?}"),
        }
    })
    .unwrap()
}

/// Writes `words` before the text of the line [`WRITTEN`], as an editor does.
fn type_into(doc: &LoroDocument, words: &str) -> anyhow::Result<()> {
    doc.with_write(WriteOrigin::BlockOps, |txn| {
        let node = find_tree_id_by_stable_id(txn.doc(), &EntityUri::block(WRITTEN))
            .expect("the editor's line");
        let tree = txn.doc().get_tree(crate::loro_backend::TREE_NAME);
        match tree.get_meta(node)?.get("content_raw") {
            Some(loro::ValueOrContainer::Container(Container::Text(text))) => {
                Ok(text.insert(0, words)?)
            }
            other => panic!("the words are {other:?}"),
        }
    })
}

fn copy_folder(from: &std::path::Path, to: &std::path::Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        let to = to.join(entry.file_name());
        if entry.file_type().unwrap().is_dir() {
            copy_folder(&entry.path(), &to);
        } else {
            std::fs::copy(entry.path(), to).unwrap();
        }
    }
}

/// A page whose share is about to end, with the views of it before the end.
struct BeforeTheEnd {
    share: OwnedShare,
    kind: SharedKind,
    main: LoroDocument,
    main_before: Vec<RawLine>,
    /// The document of the share, as an open editor holds it.
    old: LoroDocument,
    old_doc: Arc<LoroDoc>,
    notices: String,
}

type Ending = tokio::task::JoinHandle<Result<OperationResult>>;

impl BeforeTheEnd {
    async fn start(page: &DrawnPage, with_guest: bool) -> std::result::Result<Self, String> {
        let share = OwnedShare::start(page, with_guest).await?;
        let words = plain_line(BlockContent::Text { raw: WORDS.into() });
        write_line(&share.owner, ROOT_LINE, WRITTEN, &words).await?;
        share.sync().await?;
        let owner = share.owner.clone();
        owner
            .wait_for_workers_idle(SettleScope::IncludingSync)
            .await;
        owner
            .store
            .read()
            .await
            .save_all()
            .await
            .map_err(|e| format!("save the main document: {e:#}"))?;
        let global = owner.global_doc().await.map_err(|e| e.to_string())?;
        // ALLOW(loro_doc_escape): the rig wraps the document again at once.
        let main = LoroDocument::from_existing(global.doc(), "main".to_string());
        // A second share keeps the endpoint of the owner open, so a dial for
        // the ended share gets its refusal and no timeout.
        owner
            .advertiser_for_test()
            .start_share_ungated(
                "another-share".into(),
                Arc::new(LoroDoc::new()),
                Capabilities::read_write(),
            )
            .await
            .map_err(|e| format!("serve a second share: {e:#}"))?;
        Ok(Self {
            kind: page.kind,
            main_before: raw_forest(&main),
            main,
            old: share.shared_doc(&owner),
            old_doc: owner.manager.get_doc(&share.id).expect("shared"),
            notices: format!("{:?}", owner.degraded_bus().current()),
            share,
        })
    }

    fn end(&self) -> Ending {
        let (owner, handle) = (self.share.owner.clone(), self.share.handle.clone());
        tokio::spawn(async move { owner.unshare(&handle).await })
    }

    fn hold(&self, hold: Hold) -> Arc<crate::iroh_advertiser::holds::HoldPoint> {
        self.share.owner.advertiser_for_test().holds().arm(hold)
    }

    /// Waits until `acting` ended, or a writer of `doc` waits for its lock.
    async fn ended_or_blocked<T>(
        what: &str,
        acting: &tokio::task::JoinHandle<T>,
        doc: &Arc<LoroDoc>,
    ) -> CaseResult {
        let lock = DocLock::for_doc(doc);
        within(what, async {
            while !acting.is_finished() && lock.writers_waiting() == 0 {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
    }

    /// The end is over: the main document has every line of the page and every
    /// word that the document of the share took, and `accepted` words.
    async fn page_is_home(&self, accepted: bool) -> CaseResult {
        let owner = &self.share.owner;
        let projection = owner.downstream_projection.as_ref().expect("the rig's");
        projection
            .flush()
            .await
            .map_err(|e| format!("project the late words: {e}"))?;
        let (held, mut got) = (raw_forest(&self.old), raw_forest(&self.main));
        let (page, mut want) = forest_after_the_end(&self.share, held, self.main_before.clone());
        if !lines_of(&got).iter().any(|line| line.id == WRITTEN) {
            return Err(format!("line {WRITTEN} is in no document"));
        }
        let (old_text, text) = (text_of(&self.old, WRITTEN), text_of(&self.main, WRITTEN));
        if old_text.contains(LATE) && !text.contains(LATE) {
            return Err("the share took the late words, the page lost them".into());
        }
        if accepted != text.contains(LATE) {
            return Err(format!(
                "accepted: {accepted}, but the line says {text:?} after the end"
            ));
        }
        // The parent can be home before the write looks for it: then only the
        // main document takes the new child.
        let line = |forest: &[RawLine], id: &str| {
            let lines = lines_of(forest);
            lines.into_iter().find(|line| line.id == id).cloned()
        };
        if let (None, Some(child)) = (line(&want, CHILD), line(&got, CHILD)) {
            let text = text_of(&self.main, CHILD);
            if text != LATE {
                return Err(format!("the new child says {text:?}"));
            }
            let mut parent = line(&want, WRITTEN).expect("the page ends with it");
            parent.children.push(child);
            want = with_page_at(want, WRITTEN, Some(&parent));
        }
        blank(&mut want);
        blank(&mut got);
        page_is_home(
            &self.share,
            &self.kind,
            page.as_ref(),
            &want,
            &got,
            &self.notices,
        )
        .await
    }

    /// The lines moved a moment ago and one of them is edited again: the first
    /// pass over the main document makes every row say what the document says.
    async fn first_pass_after_the_move(&self) -> CaseResult {
        type_into(&self.main, "after the move ").map_err(|e| format!("type: {e:#}"))?;
        let owner = &self.share.owner;
        let projection = owner.downstream_projection.as_ref().expect("the rig's");
        projection
            .flush()
            .await
            .map_err(|e| format!("the first pass after the move: {e}"))?;
        let rows = holon_core::SinkReader::read_blocks(self.share.sql.as_ref())
            .await
            .map_err(|e| format!("read the rows: {e:#}"))?;
        let held = authority_of(owner).await.snapshot_blocks().await;
        match unlike_the_document(&held, &rows) {
            Some(difference) => Err(format!("after the first pass: {difference}")),
            None => Ok(()),
        }
    }

    async fn close(self) -> CaseResult {
        for backend in [Some(&self.share.owner), self.share.guest.as_ref()]
            .into_iter()
            .flatten()
        {
            backend
                .stop_workers()
                .await
                .map_err(|e| format!("stop the workers: {e:#}"))?;
        }
        self.share.close().await;
        Ok(())
    }
}

/// Empties the line that the actors write, which is compared by its words.
fn blank(forest: &mut [RawLine]) {
    for line in forest {
        if line.id == WRITTEN {
            line.meta.clear();
        }
        blank(&mut line.children);
    }
}

/// The owner's device starts again on `folder`.
async fn started_again(
    folder: &std::path::Path,
    credentials: &Arc<dyn ShareCredentialPort>,
) -> Arc<LoroShareBackend> {
    let owner = make_backend_at(folder, credentials.clone());
    rehydrate_over(&owner).await;
    owner
}

/// Each line of `page` is in one document of `owner`, as it was.
async fn page_has_one_home(owner: &Arc<LoroShareBackend>, page: &RawLine) -> CaseResult {
    let global = owner.global_doc().await.map_err(|e| e.to_string())?;
    let mut lines = raw_forest(&global);
    for id in owner.manager.shared_tree_ids() {
        let doc = owner.manager.get_doc(&sid(&id)).expect("just listed");
        lines.extend(raw_forest(&LoroDocument::from_existing(doc, id)));
    }
    let homes = |id: &str| lines_of(&lines).iter().filter(|l| l.id == id).count();
    for line in lines_of(std::slice::from_ref(page)) {
        if homes(&line.id) != 1 {
            return Err(format!("line {} has {} homes", line.id, homes(&line.id)));
        }
        authority_of(owner)
            .await
            .resolve_node(&format!("block:{}", line.id))
            .map_err(|e| format!("look up {}: {e}", line.id))?;
    }
    let found = lines_of(&lines)
        .into_iter()
        .find(|line| line.id == page.id)
        .expect("counted above")
        .clone()
        .without_share_mark();
    match first_difference(std::slice::from_ref(page), &[found]) {
        Some(difference) => Err(difference),
        None => Ok(()),
    }
}

async fn stopped(owner: Arc<LoroShareBackend>) -> CaseResult {
    owner
        .stop_workers()
        .await
        .map_err(|e| format!("stop the device: {e:#}"))?;
    owner
        .advertiser_for_test()
        .close_all()
        .await
        .map_err(|e| format!("close the device: {e:#}"))
}

/// The device starts twice on `folder`. A share that the first start still
/// finds is ended then.
async fn later_starts_find_the_page(
    folder: &std::path::Path,
    credentials: &Arc<dyn ShareCredentialPort>,
    share: &SharedTreeId,
    handle: &str,
    page: &RawLine,
) -> std::result::Result<&'static str, String> {
    let owner = started_again(folder, credentials).await;
    page_has_one_home(&owner, page)
        .await
        .map_err(|e| format!("after the restart: {e}"))?;
    let found = if is_mounted(&owner, share).await {
        owner
            .unshare(handle)
            .await
            .map_err(|e| format!("unshare after the restart: {e:#}"))?;
        page_has_one_home(&owner, page)
            .await
            .map_err(|e| format!("after the second end: {e}"))?;
        "restart finds the share"
    } else {
        "restart finds the page"
    };
    stopped(owner).await?;
    let owner = started_again(folder, credentials).await;
    if is_mounted(&owner, share).await {
        return Err("the second restart still mounts the share".into());
    }
    page_has_one_home(&owner, page)
        .await
        .map_err(|e| format!("after the second restart: {e}"))?;
    stopped(owner).await?;
    Ok(found)
}

/// `actor` uses the page while the end is held before `step`.
async fn acts_at(page: DrawnPage, step: UnshareStep, actor: Actor, tally: &Tally) -> CaseResult {
    let case = BeforeTheEnd::start(&page, actor == Actor::GuestRound).await?;
    let hold = case.hold(Hold::OwnerUnshare(step));
    let ending = case.end();
    within("the end reaches the step", hold.reached()).await?;
    tally.hit(&format!("{step:?}"));
    tally.hit(&format!("{step:?} {actor:?}"));
    let open = matches!(
        step,
        UnshareStep::EndNetwork | UnshareStep::EndProjection | UnshareStep::TakeLines
    );
    let moved = open.then(|| case.hold(Hold::OwnerUnshare(UnshareStep::SaveMain)));
    let files = TempDir::new().unwrap();
    let accepted = match actor {
        Actor::OpenEditor => {
            let old = LoroDocument::from_existing(case.old_doc.clone(), case.share.id.to_string());
            let typing = tokio::task::spawn_blocking(move || type_into(&old, LATE));
            BeforeTheEnd::ended_or_blocked("the editor", &typing, &case.old_doc).await?;
            hold.release();
            let typed = typing.await.expect("the editor does not panic");
            if let Err(e) = &typed
                && e.downcast_ref::<DocumentClosed>().is_none()
            {
                return Err(format!("the editor reads {e:#}"));
            }
            if typed.is_ok() != open {
                return Err(format!("the editor before {step:?} got {typed:?}"));
            }
            typed.is_ok()
        }
        Actor::NewWrite => {
            let authority = authority_of(&case.share.owner).await;
            let id = EntityUri::block(WRITTEN).to_string();
            let write =
                tokio::spawn(async move { authority.update_block_marked(&id, LATE, &[]).await });
            if step != UnshareStep::CommitLines {
                BeforeTheEnd::ended_or_blocked("the write", &write, &case.old_doc).await?;
            }
            hold.release();
            within("the write", write)
                .await?
                .expect("the write does not panic")
                .map_err(|e| format!("a write before {step:?}: {e}"))?;
            true
        }
        Actor::GuestRound => {
            let guest = case.share.guest.clone().expect("started with a guest");
            authority_of(&guest)
                .await
                .update_block_marked(EntityUri::block(WRITTEN).as_str(), LATE, &[])
                .await
                .map_err(|e| format!("the guest writes: {e}"))?;
            let id = case.share.id.clone();
            let round = tokio::spawn(async move { guest.sync_with_peers(&id).await });
            BeforeTheEnd::ended_or_blocked("the guest's round", &round, &case.old_doc).await?;
            if step == UnshareStep::EndNetwork {
                within("the guest's words arrive", async {
                    while !text_of(&case.old, WRITTEN).contains(LATE) {
                        tokio::time::sleep(Duration::from_millis(2)).await;
                    }
                })
                .await?;
            }
            hold.release();
            let round = within("the guest's round", round)
                .await?
                .expect("the round does not panic");
            let reached = round.as_ref().is_ok_and(|peers| *peers > 0);
            if reached != (step == UnshareStep::EndNetwork) {
                return Err(format!("a guest's round before {step:?} got {round:?}"));
            }
            reached
        }
        Actor::Lookup => {
            let authority = authority_of(&case.share.owner).await;
            let id = EntityUri::block(WRITTEN).to_string();
            let lookup = tokio::task::spawn_blocking(move || authority.resolve_node(&id).map(drop));
            if step != UnshareStep::CommitLines {
                BeforeTheEnd::ended_or_blocked("the lookup", &lookup, &case.old_doc).await?;
            }
            hold.release();
            within("the lookup", lookup)
                .await?
                .expect("the lookup does not panic")
                .map_err(|e| format!("a lookup before {step:?}: {e}"))?;
            false
        }
        Actor::Crash => {
            copy_folder(case.share.dirs[0].path(), files.path());
            hold.release();
            false
        }
    };
    if let Some(moved) = moved {
        within("the lines moved", moved.reached()).await?;
        case.first_pass_after_the_move().await?;
        moved.release();
    }
    within("the end", ending)
        .await?
        .expect("the end does not panic")
        .map_err(|e| format!("unshare: {e:#}"))?;
    case.page_is_home(accepted).await?;
    if actor == Actor::Crash {
        let found = case.starts_again_on(Some(files.path())).await?;
        tally.hit(found);
        return Ok(());
    }
    case.close().await
}

/// A guest's words or a lookup are half way when the end begins.
async fn began_before(page: DrawnPage, before: Before, tally: &Tally) -> CaseResult {
    let in_flight = before == Before::GuestRoundInFlight;
    let case = BeforeTheEnd::start(&page, in_flight).await?;
    let accepted = if in_flight {
        let guest = case.share.guest.clone().expect("started with a guest");
        let import = arm_import(&case.old_doc);
        let waits = case.hold(Hold::DropWaiting);
        authority_of(&guest)
            .await
            .update_block_marked(EntityUri::block(WRITTEN).as_str(), LATE, &[])
            .await
            .map_err(|e| format!("the guest writes: {e}"))?;
        let id = case.share.id.clone();
        let round = tokio::spawn(async move { guest.sync_with_peers(&id).await });
        within("the guest's words reach the owner", import.reached()).await?;
        let ending = case.end();
        within("the end waits for the round", waits.reached()).await?;
        waits.release();
        import.release();
        within("the end", ending)
            .await?
            .expect("the end does not panic")
            .map_err(|e| format!("unshare: {e:#}"))?;
        let _the_guest_reads_either = within("the guest's round", round).await?;
        text_of(&case.old, WRITTEN).contains(LATE)
    } else {
        // ALLOW(loro_doc_escape): the hold is keyed by the document.
        let main = case.main.doc();
        let lookup = arm_share_lookup(&main);
        let authority = authority_of(&case.share.owner).await;
        let registry = registry_of(&case.share.owner).await;
        let write = tokio::spawn(async move {
            let line = EntityUri::block(WRITTEN);
            match before {
                Before::WalkOverAll => {
                    let all = authority.get_all_blocks(Traversal::ALL).await.unwrap();
                    match all.iter().filter(|block| block.id == line).count() {
                        1 => Ok(()),
                        n => Err(format!("a walk over all blocks has the line {n} times")),
                    }
                }
                Before::IngestLooksUp => registry
                    .create_entities(&[BlockCreateRequest {
                        parent_id: EntityUri::block(ROOT_LINE),
                        id: line,
                        content: BlockContent::text(WORDS),
                        properties: HashMap::new(),
                        edges: BlockEdges::default(),
                    }])
                    .await
                    .map(drop)
                    .map_err(|e| format!("{e:#}")),
                Before::NewChildLooksUp => authority
                    .create_block_with_properties(
                        line,
                        BlockContent::text(LATE),
                        Some(EntityUri::block(CHILD)),
                        &HashMap::new(),
                        &BlockEdges::default(),
                    )
                    .await
                    .map(drop)
                    .map_err(|e| e.to_string()),
                _ => authority
                    .update_block_marked(line.as_str(), LATE, &[])
                    .await
                    .map_err(|e| e.to_string()),
            }
        });
        within("the lookup asks the shares", lookup.reached()).await?;
        let ending = case.end();
        BeforeTheEnd::ended_or_blocked("the end", &ending, &main).await?;
        lookup.release();
        within("the end", ending)
            .await?
            .expect("the end does not panic")
            .map_err(|e| format!("unshare: {e:#}"))?;
        let written = within("the write", write)
            .await?
            .expect("the write does not panic");
        // The write found the share's document; the end can close it before
        // the write comes.
        if let Err(e) = &written
            && !e.contains(&DocumentClosed.to_string())
        {
            return Err(format!("the writer reads {e}"));
        }
        let children = lines_of(&raw_forest(&case.main))
            .iter()
            .filter(|line| line.id == CHILD)
            .count();
        let new_child = before == Before::NewChildLooksUp;
        if children != usize::from(new_child && written.is_ok()) {
            return Err(format!("{children} new children after {written:?}"));
        }
        written.is_ok() && before == Before::WriteLooksUp
    };
    tally.hit(&format!("{before:?}"));
    tally.hit(&format!("{before:?} accepted: {accepted}"));
    case.page_is_home(accepted).await?;
    case.close().await
}

/// A pass over all rows read the main document without the lines when the end
/// begins. The lines wait for the end of that pass, and it keeps their rows.
async fn a_pass_is_half_way(page: DrawnPage, tally: &Tally) -> CaseResult {
    let case = BeforeTheEnd::start(&page, false).await?;
    let projection = case.share.owner.downstream_projection.clone();
    let projection = projection.expect("the rig projects the main document");
    // ALLOW(loro_doc_escape): the hold is keyed by the document.
    let asks = arm_share_lookup(&case.main.doc());
    drop(projection.hold_passes().await);
    let pass = tokio::spawn(async move { projection.flush().await });
    within("the pass asks for the shares", asks.reached()).await?;
    let take = case.hold(Hold::OwnerUnshare(UnshareStep::TakeLines));
    let hold = case.hold(Hold::OwnerUnshare(UnshareStep::ProjectMain));
    let ending = case.end();
    within("the end is about to take the lines", take.reached()).await?;
    take.release();
    let moved = tokio::time::timeout(Duration::from_millis(100), hold.reached()).await;
    asks.release();
    if moved.is_ok() {
        return Err("the lines moved in the middle of a pass".into());
    }
    within("the pass", pass)
        .await?
        .expect("the pass does not panic")
        .map_err(|e| format!("the pass: {e:#}"))?;
    within("the lines moved", hold.reached()).await?;
    case.first_pass_after_the_move().await?;
    hold.release();
    within("the end", ending)
        .await?
        .expect("the end does not panic")
        .map_err(|e| format!("unshare: {e:#}"))?;
    tally.hit("a pass is half way");
    case.page_is_home(false).await?;
    case.close().await
}

/// Somebody types without a pause until the end answers: the end does not wait
/// for a pause, and each letter is in the page.
async fn typed_without_a_pause(page: DrawnPage, tally: &Tally) -> CaseResult {
    let case = BeforeTheEnd::start(&page, false).await?;
    let old = LoroDocument::from_existing(case.old_doc.clone(), case.share.id.to_string());
    let main = LoroDocument::from_existing(case.main.doc(), "main".to_string());
    let before = text_of(&case.old, WRITTEN).chars().count();
    let ended = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop = ended.clone();
    let typing = tokio::task::spawn_blocking(move || {
        let (mut in_share, mut in_main) = (0, 0);
        while !stop.load(std::sync::atomic::Ordering::SeqCst) {
            match type_into(&old, "x") {
                Ok(()) => in_share += 1,
                Err(e) if e.downcast_ref::<DocumentClosed>().is_some() => {
                    type_into(&main, "x").expect("the page is home");
                    in_main += 1;
                }
                Err(e) => panic!("the editor reads {e:#}"),
            }
            std::thread::sleep(Duration::from_millis(1));
        }
        (in_share, in_main)
    });
    let begun = std::time::Instant::now();
    let answer = within("the end while somebody types", case.end()).await;
    let took = begun.elapsed();
    ended.store(true, std::sync::atomic::Ordering::SeqCst);
    let (in_share, in_main) = typing.await.expect("the editor does not panic");
    answer?
        .expect("the end does not panic")
        .map_err(|e| format!("unshare: {e:#}"))?;
    if took > END_WHILE_TYPING {
        return Err(format!("the end took {took:?} while somebody typed"));
    }
    let typed = text_of(&case.main, WRITTEN).chars().count() - before;
    if typed != in_share + in_main {
        return Err(format!("{typed} letters of {in_share} and {in_main}"));
    }
    tally.hit("typed without a pause");
    if in_main > 0 {
        tally.hit("typed after the move");
    }
    case.page_is_home(false).await?;
    case.close().await
}

/// `path` cannot be written or deleted as a file until the answer is dropped.
struct Blocked(std::path::PathBuf);

impl Blocked {
    fn aside(&self) -> std::path::PathBuf {
        self.0.with_extension("aside")
    }

    fn new(path: std::path::PathBuf) -> Self {
        let blocked = Self(path);
        if blocked.0.exists() {
            std::fs::rename(&blocked.0, blocked.aside()).unwrap();
        }
        std::fs::create_dir_all(blocked.0.join("in the way")).unwrap();
        blocked
    }
}

impl Drop for Blocked {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).unwrap();
        if self.aside().exists() {
            std::fs::rename(self.aside(), &self.0).unwrap();
        }
    }
}

/// What makes an end fail before the lines moved.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Fault {
    /// A worker of the projection panicked.
    Worker,
    /// The store refuses the rows of the last pass.
    LastPass,
    /// The main document refuses the lines.
    Lines,
}

async fn panicked_worker()
-> std::result::Result<debounced_commit_worker::DebouncedCommitWorkerHandle, String> {
    let doc = Arc::new(LoroDoc::new());
    let worker = debounced_commit_worker::spawn(
        doc.clone(),
        debounced_commit_worker::any_commit(),
        Duration::ZERO,
        "planted",
        || async { panic!("{PLANTED_PANIC}") },
    );
    doc.get_map("m").insert("k", 1).unwrap();
    doc.commit();
    within("the planted worker ends", worker.finished()).await?;
    Ok(worker)
}

const PLANTED_PANIC: &str = "planted panic of a worker";

/// The end fails before the lines moved: the share goes on, for the guest too,
/// and a second end works.
async fn fails_before_the_move(page: DrawnPage, fault: Fault, tally: &Tally) -> CaseResult {
    let step = match fault {
        Fault::Worker | Fault::LastPass => UnshareStep::EndProjection,
        Fault::Lines => UnshareStep::TakeLines,
    };
    let mut case = BeforeTheEnd::start(&page, true).await?;
    let hold = case.hold(Hold::OwnerUnshare(step));
    let ending = case.end();
    within("the end reaches the step", hold.reached()).await?;
    let owner = case.share.owner.clone();
    let mut in_the_way = None;
    let batches_fail = &case.share.sql.batches_fail;
    match fault {
        Fault::LastPass => {
            batches_fail.store(true, std::sync::atomic::Ordering::SeqCst);
            type_into(&case.old, "not in its row ").map_err(|e| format!("type: {e:#}"))?;
        }
        Fault::Worker => {
            let worker = panicked_worker().await?;
            let mut workers = owner.projection_workers.write().await;
            let projection = workers.get_mut(case.share.id.as_str()).expect("projected");
            let replaced = std::mem::replace(&mut projection.content, worker);
            drop(workers);
            replaced.cancel().await.unwrap();
        }
        // A line of the main document has the id of a line of the page.
        Fault::Lines => {
            let node = case
                .main
                .with_write(WriteOrigin::BlockOps, |txn| {
                    let tree = txn.doc().get_tree(crate::loro_backend::TREE_NAME);
                    let node = tree.create(None::<TreeID>)?;
                    crate::stable_id_index::write_stable_id(txn.doc(), node, WRITTEN)?;
                    Ok(node)
                })
                .unwrap();
            in_the_way = Some(node);
        }
    }
    hold.release();
    let ended = within("the end", ending)
        .await?
        .expect("the end does not panic");
    batches_fail.store(false, std::sync::atomic::Ordering::SeqCst);
    if !ended.as_ref().is_err_and(|e| {
        matches!(
            e.downcast_ref::<UnshareRefusal>(),
            Some(UnshareRefusal::StillShared { .. })
        )
    }) {
        return Err(format!("expected StillShared, got {ended:?}"));
    }
    if let Some(node) = in_the_way {
        case.main
            .with_write(WriteOrigin::BlockOps, |txn| {
                let tree = txn.doc().get_tree(crate::loro_backend::TREE_NAME);
                Ok(tree.delete(node)?)
            })
            .unwrap();
    }
    if raw_forest(&case.main) != case.main_before {
        return Err("the failed end changed the main document".into());
    }
    let notices = || format!("{:?}", owner.degraded_bus().current());
    if (notices() != case.notices) != (fault == Fault::LastPass) {
        return Err(format!("{fault:?} left the notices {}", notices()));
    }
    for who in [Who::Guest, Who::Owner] {
        let line = plain_line(BlockContent::text("after the failed end"));
        let add = Edit::Add {
            parent: Pick(0),
            line,
        };
        case.share
            .edit(who, &add)
            .await
            .map_err(|e| format!("after the failed end: {e}"))?;
    }
    owner
        .wait_for_workers_idle(SettleScope::IncludingSync)
        .await;
    rows_follow_the_share(&case.share)
        .await
        .map_err(|e| format!("after the failed end: {e}"))?;
    if notices() != case.notices {
        return Err(format!("the next pass left the notices {}", notices()));
    }
    tally.hit(&format!("{fault:?} fails"));
    end_keeps_the_page(case.share, &case.kind).await
}

/// `step` fails after the lines moved: the owner reads the error, the page is
/// home, and the next save and later starts keep it. With `two`, the projection
/// after the save, or the end of the saves before the share is forgotten, fails
/// too, and the answer names both errors.
async fn fails_after_the_move(
    page: DrawnPage,
    step: UnshareStep,
    two: bool,
    tally: &Tally,
) -> CaseResult {
    let case = BeforeTheEnd::start(&page, false).await?;
    let owner = case.share.owner.clone();
    let before = match step {
        UnshareStep::SaveMain => UnshareStep::TakeLines,
        UnshareStep::ForgetShare => UnshareStep::EndSaves,
        other => panic!("{other:?} does not come after the move"),
    };
    let hold_before = case.hold(Hold::OwnerUnshare(before));
    let hold = case.hold(Hold::OwnerUnshare(step));
    let ending = case.end();
    within("the end reaches the step before", hold_before.reached()).await?;
    let batches_fail = &case.share.sql.batches_fail;
    if two && step == UnshareStep::SaveMain {
        // Before the lines move, so no pass of the projection's own worker
        // brings their rows into the store first.
        batches_fail.store(true, std::sync::atomic::Ordering::SeqCst);
    } else if two {
        let worker = panicked_worker().await?;
        let mut workers = owner.save_workers.write().await;
        let saves = workers.get_mut(case.share.id.as_str()).expect("saved");
        let replaced = std::mem::replace(&mut saves.handle, worker);
        drop(workers);
        replaced.cancel().await.unwrap();
    }
    hold_before.release();
    within("the end reaches the step", hold.reached()).await?;
    let folder = case.share.dirs[0].path();
    let share_file = owner.snapshot_store.snapshot_path(&case.share.id);
    let (files, own_error) = match step {
        // A save writes one of the two.
        UnshareStep::SaveMain => {
            let snapshot = folder.join(crate::loro_document_store::GLOBAL_SNAPSHOT_NAME);
            let files = vec![crate::update_log::log_path(&snapshot), snapshot];
            (files, "global doc save_all after unshare")
        }
        _ => (vec![share_file.clone()], "delete_snapshot("),
    };
    let mut blocked: Vec<Blocked> = files.into_iter().map(Blocked::new).collect();
    if two && step == UnshareStep::SaveMain {
        // The projection saves the document itself before it writes rows, so
        // the files are free again when it starts.
        let projects = case.hold(Hold::OwnerUnshare(UnshareStep::ProjectMain));
        hold.release();
        within("the end reaches the projection", projects.reached()).await?;
        blocked.clear();
        projects.release();
    }
    hold.release();
    let ended = within("the end", ending)
        .await?
        .expect("the end does not panic");
    batches_fail.store(false, std::sync::atomic::Ordering::SeqCst);
    let answer = match ended {
        Ok(_) => return Err(format!("the end hides that {step:?} failed")),
        Err(e) => format!("{e:#}"),
    };
    let other_error = match step {
        UnshareStep::SaveMain => "planted: the store takes no batch",
        _ => PLANTED_PANIC,
    };
    if !answer.contains(own_error) || answer.contains(other_error) != two {
        return Err(format!(
            "{step:?} failed, another step too: {two}; the answer is {answer}"
        ));
    }
    let save_failed = owner
        .degraded_bus()
        .current()
        .iter()
        .any(|notice| matches!(notice.reason, ConditionKind::SnapshotSaveFailed(_)));
    if save_failed != (step == UnshareStep::SaveMain) {
        return Err(format!("a notice of a failed save: {save_failed}"));
    }
    drop(blocked);
    if !share_file.exists() {
        return Err("the file of the share is gone".into());
    }
    owner
        .store
        .read()
        .await
        .save_all()
        .await
        .map_err(|e| format!("the next save: {e:#}"))?;
    drop(owner);
    tally.hit(&format!("{step:?} fails, another step too: {two}"));
    match case.starts_again_on(None).await? {
        "restart finds the page" => Ok(()),
        other => Err(format!("after the next save: {other}")),
    }
}

impl BeforeTheEnd {
    /// The device stops and starts on its files, or on `files`.
    async fn starts_again_on(
        mut self,
        files: Option<&std::path::Path>,
    ) -> std::result::Result<&'static str, String> {
        let held = raw_forest(&self.old);
        let (page, _) = forest_after_the_end(&self.share, held, self.main_before.clone());
        let page = page.expect("no actor deletes the root");
        let credentials = self.share.owner.credentials.clone();
        let (id, handle) = (self.share.id.clone(), self.share.handle.clone());
        let dirs = std::mem::take(&mut self.share.dirs);
        let folder = dirs[0].path();
        self.close().await?;
        if let Some(files) = files {
            std::fs::remove_dir_all(folder).unwrap();
            copy_folder(files, folder);
        }
        later_starts_find_the_page(folder, &credentials, &id, &handle, &page).await
    }
}

/// Runs `case` on pages drawn anew for this order alone.
fn on_drawn_pages<Case: Future<Output = CaseResult>>(what: &str, case: impl Fn(DrawnPage) -> Case) {
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(6)
        .enable_all()
        .build()
        .unwrap();
    proptest::test_runner::TestRunner::new(proptest::test_runner::Config {
        cases: CASES,
        failure_persistence: None,
        ..Default::default()
    })
    .run(&drawn_page(), |page| {
        rt.block_on(case(page)).map_err(TestCaseError::fail)
    })
    .unwrap_or_else(|e| panic!("{what}: {e}"));
}

/// While the end is held before `step`, the page takes a write, a guest's
/// round, a lookup or a crash: each accepted word is in the page, a refused
/// one gives an error, each lookup finds the line, and after a restart the
/// page has one home.
fn the_page_has_one_home_before(step: UnshareStep) {
    let tally = Tally::default();
    for actor in ACTORS {
        on_drawn_pages(&format!("{actor:?} before {step:?}"), |page| {
            acts_at(page, step, actor, &tally)
        });
    }
    let reached = tally.0.lock().unwrap();
    println!("reached: {reached:?}");
    assert!(reached[&format!("{step:?}")] >= 20, "{reached:?}");
    let found = |what: &str| reached.contains_key(what);
    let (share, page) = (
        found("restart finds the share"),
        found("restart finds the page"),
    );
    match step {
        UnshareStep::EndNetwork
        | UnshareStep::EndProjection
        | UnshareStep::TakeLines
        | UnshareStep::CommitLines => assert!(share && !page, "{reached:?}"),
        // The main document's own save can come before the step.
        UnshareStep::SaveMain => assert!(share || page, "{reached:?}"),
        UnshareStep::ProjectMain | UnshareStep::EndSaves | UnshareStep::ForgetShare => {
            assert!(page && !share, "{reached:?}")
        }
    }
}

/// One test for each step; a step without a test does not compile.
macro_rules! a_test_for_each_step {
    ($($name:ident: $step:ident,)*) => {
        $(
            #[test]
            #[serial_test::serial]
            fn $name() {
                the_page_has_one_home_before(UnshareStep::$step);
            }
        )*

        const _: fn(UnshareStep) = |step| match step {
            $(UnshareStep::$step => (),)*
        };
    };
}

a_test_for_each_step! {
    the_page_has_one_home_before_the_network_ends: EndNetwork,
    the_page_has_one_home_before_the_projection_ends: EndProjection,
    the_page_has_one_home_before_the_lines_are_taken: TakeLines,
    the_page_has_one_home_before_the_lines_are_committed: CommitLines,
    the_page_has_one_home_before_the_main_document_is_saved: SaveMain,
    the_page_has_one_home_before_the_main_document_is_projected: ProjectMain,
    the_page_has_one_home_before_the_saves_end: EndSaves,
    the_page_has_one_home_before_the_share_is_forgotten: ForgetShare,
}

#[test]
#[serial_test::serial]
fn the_page_has_one_home_when_the_end_meets_a_round_or_a_lookup() {
    let tally = Tally::default();
    for before in [
        Before::GuestRoundInFlight,
        Before::WriteLooksUp,
        Before::NewChildLooksUp,
        Before::IngestLooksUp,
        Before::WalkOverAll,
    ] {
        on_drawn_pages(&format!("{before:?}"), |page| {
            began_before(page, before, &tally)
        });
    }
    on_drawn_pages("a pass is half way", |page| {
        a_pass_is_half_way(page, &tally)
    });
    on_drawn_pages("typed without a pause", |page| {
        typed_without_a_pause(page, &tally)
    });
    println!("reached: {:?}", tally.0.lock().unwrap());
}

#[test]
#[serial_test::serial]
fn the_page_has_one_home_when_a_step_fails() {
    let tally = Tally::default();
    for fault in [Fault::Worker, Fault::LastPass, Fault::Lines] {
        on_drawn_pages(&format!("{fault:?} fails"), |page| {
            fails_before_the_move(page, fault, &tally)
        });
    }
    for step in [UnshareStep::SaveMain, UnshareStep::ForgetShare] {
        for two in [false, true] {
            on_drawn_pages(
                &format!("{step:?} fails, another step too: {two}"),
                |page| fails_after_the_move(page, step, two, &tally),
            );
        }
    }
    println!("reached: {:?}", tally.0.lock().unwrap());
}
