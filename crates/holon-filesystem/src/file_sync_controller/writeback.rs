//! The effects of the per-file write-back net (ADR 0032 §9.5,
//! [`crate::writeback_net`]). The net owns each document's write-back state;
//! this module reads the disk, ingests and writes for it, and keeps the
//! conditions it shows in step with its marking.
//!
//! The authority and the write are not atomic (Q3.a): a block change that
//! reaches the store between the write and the `Base` record settles that
//! firing over changed inputs, and the newer `Authority` makes the file
//! `Behind` again, so the next `CatchUpWrite` writes it.

use std::collections::BTreeSet;
use std::path::Path;
use std::sync::Mutex;

use anyhow::Result;
use holon_api::EntityUri;
use holon_conditions::ConditionKind;
use holon_core::CanonicalPath;
use holon_net::exec::Cause;
use holon_net::exec::Content;
use holon_net::exec::EffectRequest;
use holon_net::exec::EffectResult;
use holon_net::exec::ExecError;
use holon_net::exec::Output;
use holon_net::exec::Subject;
use holon_net::exec::WhyNot;
use tracing::info;
use tracing::warn;

use super::FileSyncController;
use super::IngestOutcome;
use super::PathIntent;
use super::ProjectionWrite;
use super::QuarantineCause;
use super::read_basis;
use crate::base_sidecar::BaseSidecars;
use crate::writeback_net as wn;
use crate::writeback_net::field;
use crate::writeback_net::output;

const BACK_AT_BASE: &str = "the file is back at its Base";

/// The write-back net, with the documents whose tokens changed since the last
/// look at the pages that are set aside: a look at every page after each change
/// costs time for each page of the vault.
pub(super) struct Net {
    shell: holon_net_shell::Shell,
    touched: Mutex<BTreeSet<Subject>>,
}

impl Net {
    pub(super) fn new(shell: holon_net_shell::Shell) -> Self {
        let touched = Mutex::default();
        Self { shell, touched }
    }

    pub(super) fn write(&self, place: &str, doc: &str, content: Content) {
        self.touch(Subject::new(doc));
        self.shell.write(place, doc, content);
    }

    fn complete(&self, request: &EffectRequest, result: EffectResult) -> Result<(), ExecError> {
        self.touch(request.subject.clone());
        self.shell.complete(request, result)
    }

    fn touch(&self, doc: Subject) {
        self.touched.lock().unwrap().insert(doc);
    }

    fn take_touched(&self) -> BTreeSet<Subject> {
        std::mem::take(&mut *self.touched.lock().unwrap())
    }
}

impl std::ops::Deref for Net {
    type Target = holon_net_shell::Shell;
    fn deref(&self) -> &Self::Target {
        &self.shell
    }
}

/// A render of the store the next `CatchUpWrite` writes to `home` instead of
/// rendering again.
#[derive(Debug)]
pub(super) struct Owed {
    pub(super) rendered: String,
    pub(super) images: bool,
    pub(super) home: CanonicalPath,
}

fn hash_of(text: Option<&str>) -> String {
    text.map_or_else(|| wn::ABSENT.to_string(), BaseSidecars::hash)
}

fn is_held(e: &anyhow::Error) -> bool {
    e.downcast_ref::<super::AdapterRefusal>()
        .is_some_and(|r| r.reason.downcast_ref::<super::ShareFileHeld>().is_some())
}

fn doc_of(subject: &Subject) -> EntityUri {
    EntityUri::parse(subject.as_str()).expect("a write-back net subject is a document URI")
}

fn base(doc: &Subject, hash: &str, authority: &str) -> Output {
    output(wn::BASE, doc, [("hash", hash), ("authority", authority)])
}

fn on_disk(doc: &Subject, hash: &str) -> Output {
    output(wn::ON_DISK, doc, [("hash", hash)])
}

/// The end of a notice while a retry is pending.
const TRIES_AGAIN: &str = "; Holon tries again";

fn set_aside_cause(path: &Path, why: wn::SetAside) -> String {
    let file = why
        .file_text_waits
        .then_some("the text of the file is not in Holon");
    let holon = match why.holon_text {
        wn::HolonText::InFile => None,
        wn::HolonText::NotInFile => Some("a change in Holon is not in the file"),
        wn::HolonText::Unconfirmed => Some("changes in Holon may not be in the file"),
    };
    let waits: Vec<&str> = file.into_iter().chain(holon).collect();
    assert!(!waits.is_empty(), "{}: nothing waits", path.display());
    let waits = waits.join(", and ");
    format!(
        "{}{}: {waits}; Holon tries again when you save the file or change the page",
        wn::SET_ASIDE_NOTICE,
        path.display()
    )
}

/// The notice for a write that would delete lines without a known deletion.
fn refused_write_cause(path: &Path, refusal: &anyhow::Error) -> String {
    format!(
        "Holon did not write {}: the file has lines that Holon no longer has, and Holon knows of \
         no deletion. Nothing is lost: the lines are in the file, and your changes are in Holon. \
         Holon tries again when you change the file or the page. Cause: {refusal:#}",
        path.display()
    )
}

/// The notice of `cause` after the last try on the same input.
fn after_the_last_try(cause: &str, path: &Path) -> String {
    format!(
        "{}; Holon does not try again by itself: the text comes at the next save of {} or the \
         next start of Holon",
        cause.trim_end_matches(TRIES_AGAIN),
        path.display()
    )
}

/// The catch-up left the page to a refusal or a hold, which says itself when
/// the same text is due again.
fn stops_the_page(outputs: &[Output]) -> bool {
    outputs.iter().any(|o| {
        [wn::REFUSED, wn::HELD, wn::SLUG_REFUSED].contains(&&*o.place)
            || &*o.place == wn::BASE && field(&o.content, "authority") == wn::REFUSED_READ
    })
}

/// The read left the `Base` of a page the store has not rendered.
fn rests_unrendered(outputs: &[Output]) -> bool {
    outputs
        .iter()
        .any(|o| &*o.place == wn::BASE && field(&o.content, "authority") == wn::SEED)
}

/// The write did not settle its page: it found another text in the file.
fn asks_for_a_read(outputs: &[Output]) -> bool {
    outputs.iter().any(|o| &*o.place == wn::DISK_CHANGED)
}

impl FileSyncController {
    /// The `DiskChanged` content that asks for a read of `doc`'s file. An
    /// unread change from outside stays one.
    pub(super) fn ask_for_read(&mut self, doc: &str, asked_by: &str) -> Content {
        let unread = self.net.read(|exec| {
            let token = exec.tokens().token(wn::DISK_CHANGED, doc)?;
            Some(field(token.record(), wn::ASKED_BY).to_string())
        });
        let outside = unread.as_deref() == Some(wn::OUTSIDE);
        let asked_by = if outside { wn::OUTSIDE } else { asked_by };
        self.disk_generations.changed(doc, asked_by)
    }

    fn disk_changed(&mut self, doc: &Subject, asked_by: &str) -> Output {
        let content = self.ask_for_read(doc.as_str(), asked_by);
        Output::new(wn::DISK_CHANGED, doc, content)
    }

    /// A change from outside reached `doc` without a read by the net.
    pub(super) fn forget_tried(&mut self, doc: &EntityUri) {
        let nothing = wn::nothing_tried(&Subject::new(doc.as_str()));
        self.net.write(wn::TRIED, doc.as_str(), nothing.content);
    }

    fn net_token(&self, place: &str, doc: &EntityUri, name: &str) -> Option<String> {
        self.net.read(|exec| {
            exec.tokens()
                .token(place, doc.as_str())
                .map(|t| field(t.record(), name).to_string())
        })
    }

    /// The file the net reads for `doc`: its recorded home, else the path its
    /// name chain derives.
    async fn net_home(&self, doc: &EntityUri) -> Result<Option<CanonicalPath>> {
        if let Some(home) = self.doc_home.get(doc) {
            return Ok(Some(home.clone()));
        }
        Ok(self
            .doc_id_to_path(doc, PathIntent::WriteOwnFile)
            .await?
            .map(|p| CanonicalPath::new(p.as_path())))
    }

    /// Records the text Holon holds for `canonical` as the `Base` of `doc`.
    /// A document the net has not seen yet also gets a disk read, which is
    /// what makes a boot read every file once. So does a file that Holon holds
    /// no text of: only a read by the net puts a hold where its exits are.
    pub(super) fn record_base(&mut self, doc: &EntityUri, canonical: &CanonicalPath) {
        let hash = hash_of(self.last_projection.get(canonical).map(String::as_str));
        let held = self.net_token(wn::BASE, doc, "authority");
        let subject = doc.as_str();
        // Each write quiesces the net, so `OnDisk` leaves first: a `Base`
        // that moved past the old `OnDisk` would fire an ingest of a stale
        // read.
        if self.net_token(wn::ON_DISK, doc, "hash").is_some() {
            self.net
                .apply(|exec, now| exec.retract(wn::ON_DISK, subject, now).map(|q| q.requests))
                .expect("the OnDisk token was just read");
        }
        let authority = if self.write_owed.remove(doc) {
            wn::INGESTED.to_string()
        } else if let (Some(held), Some(base)) = (&held, self.net_token(wn::BASE, doc, "hash")) {
            let store = self.net_token(wn::AUTHORITY, doc, "hash");
            let store = store.as_deref().unwrap_or(wn::SEED);
            self.mark_of_a_read(doc, canonical, &hash, &base, held, store)
        } else {
            self.mark_once_readable(wn::SEED, doc, canonical)
                .to_string()
        };
        if self.net_token(wn::AUTHORITY, doc, "hash").is_none() {
            self.net
                .write(wn::AUTHORITY, subject, wn::content([("hash", wn::SEED)]));
        }
        self.net.write(
            wn::BASE,
            subject,
            wn::content([("hash", &hash), ("authority", &authority)]),
        );
        self.net
            .write(wn::ON_DISK, subject, wn::content([("hash", &hash)]));
        if held.is_none() || hash == wn::ABSENT {
            let change = self.ask_for_read(subject, wn::HOLON);
            self.net.write(wn::DISK_CHANGED, subject, change);
        }
    }

    /// The mark of the store after a read took the text `hash` for `doc`. The
    /// mark of the render that this text replaced would hide the same edit made
    /// again.
    fn mark_of_a_read(
        &mut self,
        doc: &EntityUri,
        home: &CanonicalPath,
        hash: &str,
        base: &str,
        base_authority: &str,
        authority: &str,
    ) -> String {
        let mark = self.mark_once_readable(base_authority, doc, home);
        let replaced = hash != base && hash != wn::ABSENT;
        if !replaced || mark != authority || authority == wn::SEED {
            return mark.to_string();
        }
        self.net
            .write(wn::AUTHORITY, doc.as_str(), wn::content([("hash", hash)]));
        hash.to_string()
    }

    /// [`wn::REFUSED_READ`] stops every write, so it ends with the refusal of
    /// `home`; the text read since then gets one confirming write. A start that
    /// could not tell the page of a refused file left no such mark.
    fn mark_once_readable<'a>(
        &self,
        mark: &'a str,
        doc: &EntityUri,
        home: &CanonicalPath,
    ) -> &'a str {
        if (mark == wn::REFUSED_READ || self.readable_again.contains(doc))
            && !self.quarantined.contains_key(home)
        {
            wn::INGESTED
        } else {
            mark
        }
    }

    /// [`record_base`](Self::record_base) for the document homed at
    /// `canonical`, after an ingest or a write outside the net. A render that
    /// was owed before it lacks the text of the file.
    pub(super) fn sync_base_at(&mut self, canonical: &CanonicalPath) {
        let Some(doc) = self.last_projection_doc.get(canonical).cloned() else {
            return;
        };
        if self.doc_home.get(&doc) == Some(canonical) {
            self.owed.remove(&doc);
            self.record_base(&doc, canonical);
        }
    }

    /// A refusal is disclosed per path, so after `doc` moved to the
    /// quarantined `home` its refused bytes are ingested again on the next
    /// read.
    pub(super) fn reread_if_refused(&mut self, doc: &EntityUri, home: &CanonicalPath) {
        if !self.quarantined.contains_key(home) {
            return;
        }
        if let Some(authority) = self.net_token(wn::BASE, doc, "authority") {
            self.net.write(
                wn::BASE,
                doc.as_str(),
                wn::content([("hash", wn::ABSENT), ("authority", &authority)]),
            );
        }
    }

    /// Holon holds no text for the file of `doc` any more. The hash is that of
    /// an empty text and not ABSENT: a file that is still gone differs from it
    /// too, so the net repeats a deletion that failed.
    pub(super) fn base_is_empty(&mut self, doc: &EntityUri) {
        if let Some(authority) = self.net_token(wn::BASE, doc, "authority") {
            self.net.write(
                wn::BASE,
                doc.as_str(),
                wn::content([("hash", &hash_of(Some(""))), ("authority", &authority)]),
            );
        }
    }

    /// The open exchange that held the file at `home` ended, so the next read
    /// decides anew whether it is held, also over the text the hold has seen.
    pub(super) fn reread_if_held(&mut self, home: &CanonicalPath) {
        let Some(doc) = self.net_owns(home) else {
            return;
        };
        if self.net_token(wn::HELD, &doc, "seen").is_none() {
            return;
        }
        let change = self.ask_for_read(doc.as_str(), wn::HOLON);
        self.net.write(wn::DISK_CHANGED, doc.as_str(), change);
        self.net
            .apply(|exec, now| {
                exec.retract(wn::HELD, doc.as_str(), now)
                    .map(|q| q.requests)
            })
            .expect("the Held token was just read");
    }

    /// The outputs of a hold exit that did not land: the file is read again.
    /// Beside an open exchange it holds Holon's own text, which may be at its
    /// Base, so the Base leaves with the hold.
    fn exit_not_landed(&mut self, subject: &Subject, doc: &EntityUri, home: &Path) -> EffectResult {
        let mut outputs = vec![self.disk_changed(subject, wn::OUTSIDE)];
        if self.open_exchanges.contains_key(&CanonicalPath::new(home)) {
            let authority = self
                .net_token(wn::BASE, doc, "authority")
                .expect("a held document has a Base");
            outputs.push(base(subject, wn::ABSENT, &authority));
        }
        EffectResult::Done(outputs)
    }

    /// The net owns the file of the document homed at `canonical`.
    pub(super) fn net_owns(&self, canonical: &CanonicalPath) -> Option<EntityUri> {
        let doc = self.last_projection_doc.get(canonical)?;
        (self.doc_home.get(doc) == Some(canonical)
            && self.net_token(wn::BASE, doc, "hash").is_some())
        .then(|| doc.clone())
    }

    /// Whether the holder renders `doc` as the last time although a read of the
    /// file moved `Authority` since. The holder may lag that read, and its
    /// render would then take the user's save out of the file.
    pub(super) fn repeats_a_replaced_render(&mut self, doc: &EntityUri, rendered: &str) -> bool {
        let hash = BaseSidecars::hash(rendered);
        let replaced = self
            .net_token(wn::AUTHORITY, doc, "hash")
            .is_some_and(|authority| authority != hash);
        self.holder_renders.insert(doc.clone(), hash.clone()) == Some(hash) && replaced
    }

    /// The store rendered `doc` as `rendered`: the net's `Authority` moves to
    /// it and the next `CatchUpWrite` writes it.
    pub(super) fn owe_render(
        &mut self,
        doc: &EntityUri,
        canonical: &CanonicalPath,
        rendered: String,
        images: bool,
    ) {
        if self.net_token(wn::BASE, doc, "hash").is_none() {
            self.record_base(doc, canonical);
        }
        let hash = BaseSidecars::hash(&rendered);
        let images = images || self.owed.get(doc).is_some_and(|o| o.images);
        self.owed.insert(
            doc.clone(),
            Owed {
                rendered,
                images,
                home: canonical.clone(),
            },
        );
        let removed = self.pending_removals.get(doc).into_iter().flatten();
        let mut removed: Vec<&str> = removed.map(String::as_str).collect();
        removed.sort_unstable();
        self.net.write(
            wn::GROUNDS,
            doc.as_str(),
            wn::content([("removed", &removed.join(" "))]),
        );
        self.net
            .write(wn::AUTHORITY, doc.as_str(), wn::content([("hash", &hash)]));
        // No write follows for a refused file, and the watcher may have lost
        // its correction.
        if self.net_token(wn::BASE, doc, "authority").as_deref() == Some(wn::REFUSED_READ) {
            let change = self.ask_for_read(doc.as_str(), wn::HOLON);
            self.net.write(wn::DISK_CHANGED, doc.as_str(), change);
        }
    }

    /// Runs the net's effects until it is quiescent, then brings the empty
    /// file conditions in step with the `Refused` place.
    pub async fn drive_writeback_net(&mut self) -> Result<()> {
        self.run_net().await?;
        if !self.in_initial_scan() && !self.title_follows_file && !self.holds_ended.is_empty() {
            self.run_owed_moves().await;
            self.run_net().await?;
        }
        self.persist_undone_deletions().await?;
        self.reconcile_refused();
        self.reconcile_stalls();
        Ok(())
    }

    async fn run_net(&mut self) -> Result<()> {
        let stopped = |e| anyhow::anyhow!("the write-back net stopped: {e}");
        loop {
            let requests = self.net.step().map_err(stopped)?;
            if requests.is_empty() {
                self.lift_refusals_back_at_base().await?;
                if self.readable_again.is_empty()
                    || self.in_initial_scan()
                    || self.title_follows_file
                {
                    return Ok(());
                }
                self.apply_waiting_renames().await;
                continue;
            }
            for request in requests {
                let result = self.run_effect(&request).await;
                self.net.complete(&request, result).map_err(stopped)?;
            }
        }
    }

    /// The refused bytes of a file are gone when it is back at its Base. If the
    /// store holds that text too, neither a read nor a write follows that would
    /// lift the refusal. A refused read's Base is the refused bytes, and a held
    /// file still has its token. The poll comes here all the time, so the same
    /// hashes get one look.
    async fn lift_refusals_back_at_base(&mut self) -> Result<()> {
        let refused: Vec<CanonicalPath> = self
            .quarantined
            .iter()
            .filter(|(_, cause)| **cause == QuarantineCause::Refused)
            .map(|(path, _)| path.clone())
            .collect();
        let mut looked = std::mem::take(&mut self.refused_at_rest);
        for home in refused {
            let Some(doc) = self.net_owns(&home) else {
                continue;
            };
            let back = self.net.read(|exec| {
                let tokens = exec.tokens();
                let text = |place, of| {
                    tokens
                        .token(place, doc.as_str())
                        .map(|t| field(t.record(), of).to_string())
                };
                tokens.token(wn::HELD, doc.as_str()).is_none()
                    && tokens.token(wn::DISK_CHANGED, doc.as_str()).is_none()
                    && text(wn::BASE, "authority").as_deref() != Some(wn::REFUSED_READ)
                    && text(wn::ON_DISK, "hash") == text(wn::BASE, "hash")
            });
            if !back {
                continue;
            }
            let input = [wn::ON_DISK, wn::BASE, wn::AUTHORITY]
                .map(|place| self.net_token(place, &doc, "hash"));
            let same = looked.remove(&home).as_ref() == Some(&input);
            self.refused_at_rest.insert(home.clone(), input);
            if same {
                continue;
            }
            match self.store_holds_the_file(&doc, &home).await {
                Ok(true) => {}
                Ok(false) => continue,
                Err(e) => {
                    tracing::warn!(
                        file = %home.as_path_buf().display(),
                        error = %format!("{e:#}"),
                        "[FileSyncController] a refused file stays refused",
                    );
                    continue;
                }
            }
            self.refused_at_rest.remove(&home);
            self.lift_quarantine(home.as_path_buf(), BACK_AT_BASE)
                .await?;
        }
        Ok(())
    }

    /// Whether the store's text of the page `doc` is the text in its file at
    /// `home`. The `OnDisk` token does not tell: it can be older than the file.
    async fn store_holds_the_file(&self, doc: &EntityUri, home: &CanonicalPath) -> Result<bool> {
        let path = home.as_path_buf();
        let Some(disk) = self.read_if_present(path).await? else {
            return Ok(false);
        };
        let rendered = self.render_file_by_doc_id(doc, path).await?;
        Ok(self.keep_copies(path, home, &rendered, &disk)? == disk)
    }

    /// The failure of `doc`'s catch-up, or of the slug recheck of its refused
    /// file at `path`, on its current input as an error. A pending retry is
    /// a disclosed stall.
    pub(super) fn catch_up_failure(&self, doc: &EntityUri, path: &Path) -> Result<()> {
        let Some(unlanded) = self.net.read(|exec| wn::unlanded(exec, doc.as_str())) else {
            return Ok(());
        };
        let failed = anyhow::anyhow!("{}", unlanded.text(doc.as_str(), path));
        Err(match unlanded {
            wn::Unlanded::RetryPending(_) => failed.context(super::AlreadyDisclosed(format!(
                "write-back of {doc} not landed"
            ))),
            wn::Unlanded::Failed(cause) => match self.stall_disclosed.get(doc) {
                Some((path, shown))
                    if *shown == cause.text || *shown == after_the_last_try(&cause.text, path) =>
                {
                    failed.context(super::AlreadyDisclosed(format!(
                        "write-back of {doc} waits for a change"
                    )))
                }
                _ => failed,
            },
            wn::Unlanded::RecheckStopped(_) => failed,
        })
    }

    async fn run_effect(&mut self, request: &EffectRequest) -> EffectResult {
        let doc = doc_of(&request.subject);
        let transition = &*request.transition;
        let mut result = match transition {
            wn::READ_DISK => self.read_disk(&request.subject, &doc, &request.input).await,
            wn::CATCH_UP_INGEST | wn::RECHECK_SLUG => {
                self.catch_up_ingest(&request.subject, &doc, &request.input)
                    .await
            }
            wn::CATCH_UP_WRITE => {
                self.catch_up_write(&request.subject, &doc, &request.input)
                    .await
            }
            wn::ACCEPT_REMOVAL => {
                self.accept_removal(&request.subject, &doc, &request.input)
                    .await
            }
            wn::REWRITE_FROM_STORE => self.rewrite_from_store(&request.subject, &doc).await,
            wn::DISCARD_FILE_EDIT => self.discard_effect(&request.subject, &doc).await,
            wn::KEEP_FILE_COPY => {
                self.exit_hold_effect(&request.subject, &doc, super::HoldExit::KeepCopy)
                    .await
            }
            wn::PUBLISH_HERE => self.publish_here_effect(&request.subject, &doc).await,
            other => panic!("the write-back net has no effect for {other}"),
        };
        // The page of a line may come back with the same two texts. Both marks
        // at `SEED` owe no write, so no write asks for this read again.
        let rests_as_a_line = self.net_token(wn::AUTHORITY, &doc, "hash").as_deref()
            == Some(wn::SEED)
            && matches!(&result, EffectResult::Done(outputs) if rests_unrendered(outputs));
        if let EffectResult::Done(outputs) = &mut result {
            let subject = &request.subject;
            if transition == wn::CATCH_UP_WRITE {
                self.follow_written_mark(&doc, outputs);
            }
            if wn::USER_ANSWERS.contains(&transition) {
                outputs.push(wn::nothing_tried(subject));
            } else if transition == wn::CATCH_UP_INGEST
                && !stops_the_page(outputs)
                && !rests_as_a_line
                || transition == wn::CATCH_UP_WRITE && asks_for_a_read(outputs)
            {
                let tried = self
                    .net
                    .read(|exec| wn::tried(exec, transition, subject, &request.input));
                outputs.push(tried);
            }
        }
        result
    }

    /// `Authority` follows the render that a write put in the `Base`. A failed
    /// write leaves it, as a moved input would end the wait for the next try.
    fn follow_written_mark(&mut self, doc: &EntityUri, outputs: &[Output]) {
        let Some(written) = outputs.iter().find(|o| &*o.place == wn::BASE) else {
            return;
        };
        let mark = field(&written.content, "authority");
        if self.net_token(wn::AUTHORITY, doc, "hash").as_deref() != Some(mark) {
            self.net
                .write(wn::AUTHORITY, doc.as_str(), wn::content([("hash", mark)]));
        }
    }

    async fn read_disk(
        &mut self,
        subject: &Subject,
        doc: &EntityUri,
        input: &Content,
    ) -> EffectResult {
        let mut outputs = Vec::new();
        if field(input, wn::ASKED_BY) == wn::OUTSIDE {
            outputs.push(wn::nothing_tried(subject));
        }
        let home = match self.net_home(doc).await {
            Ok(home) => home,
            Err(e) => return EffectResult::Failed(Cause::definite(format!("{e:#}"))),
        };
        let Some(home) = home else {
            outputs.push(on_disk(subject, wn::ABSENT));
            return EffectResult::Done(outputs);
        };
        match self.read_if_present(home.as_path_buf()).await {
            Ok(text) => {
                let hash = hash_of(text.as_deref());
                outputs.push(on_disk(subject, &hash));
                // A new text of a refused file may drop the slug it was
                // refused for.
                if self
                    .net_token(wn::SLUG_REFUSED, doc, "seen")
                    .is_some_and(|seen| seen != hash)
                {
                    outputs.push(output(wn::SLUG_INPUT_CHANGED, subject, []));
                }
                EffectResult::Done(outputs)
            }
            Err(e) => self.gave_no_answer(doc, &home, &e),
        }
    }

    fn gave_no_answer(&mut self, doc: &EntityUri, home: &Path, e: &anyhow::Error) -> EffectResult {
        let cause = format!("{e:#}{TRIES_AGAIN}");
        self.disclose_stall(doc, home, &cause);
        EffectResult::Failed(Cause::retryable(cause))
    }

    /// An input of the slug check changed, so every file refused for a block
    /// slug another file declares is decided again.
    pub(super) fn slug_inputs_changed(&mut self) {
        let refused = self
            .net
            .read(|exec| exec.tokens().subjects(wn::SLUG_REFUSED));
        for doc in refused {
            self.net
                .write(wn::SLUG_INPUT_CHANGED, doc.as_str(), wn::content([]));
        }
    }

    async fn catch_up_ingest(
        &mut self,
        subject: &Subject,
        doc: &EntityUri,
        input: &Content,
    ) -> EffectResult {
        self.owed.remove(doc);
        let home = match self.net_home(doc).await {
            Ok(Some(home)) => home,
            Ok(None) => {
                return EffectResult::Done(vec![base(
                    subject,
                    wn::ABSENT,
                    field(input, "base_authority"),
                )]);
            }
            Err(e) => return EffectResult::Failed(Cause::definite(format!("{e:#}"))),
        };
        let path = home.as_path_buf().clone();
        self.end_exchange_at_a_read(&path).await;
        let outcome = self.on_file_changed_unpersisted(&path).await;
        let result = match &outcome {
            Ok(IngestOutcome::Ingested) => {
                let hash = hash_of(self.last_projection.get(&home).map(String::as_str));
                let unbased = if hash == wn::ABSENT {
                    self.read_if_present(&path).await.map(|disk| disk.is_some())
                } else {
                    Ok(false)
                };
                let row = self.block_reader.get_block_authoritative(doc).await;
                match row.and_then(|row| Ok((row, unbased?))) {
                    Err(e) => EffectResult::Failed(Cause::retryable(format!("{e:#}"))),
                    // The old file of a page that is a line now takes no write.
                    // An edit of the page may not be in the file, so the first
                    // render of a page again is a new one.
                    Ok((Some(row), _)) if !row.is_page() => {
                        self.net.write(
                            wn::AUTHORITY,
                            doc.as_str(),
                            wn::content([("hash", wn::SEED)]),
                        );
                        EffectResult::Done(vec![
                            base(subject, &hash, wn::SEED),
                            on_disk(subject, &hash),
                        ])
                    }
                    // An ABSENT Base reads as a deleted file; a file that is
                    // there would never be written again.
                    Ok((_, true)) => {
                        let cause = format!(
                            "the write-back of {doc} cannot start: {} is on disk but Holon \
                             holds no Base for it, so edits under {doc} do not reach the file",
                            path.display()
                        );
                        self.disclose_stall(doc, &path, &cause);
                        EffectResult::Failed(Cause::retryable(cause))
                    }
                    Ok((_, false)) => {
                        // A deleted file cascades its document away: nothing is
                        // owed.
                        let [was, held, store] =
                            ["base", "base_authority", "authority"].map(|f| field(input, f));
                        let authority = if self.write_owed.remove(doc) {
                            wn::INGESTED.to_string()
                        } else if hash == wn::ABSENT {
                            store.to_string()
                        } else {
                            self.mark_of_a_read(doc, &home, &hash, was, held, store)
                        };
                        EffectResult::Done(vec![
                            base(subject, &hash, &authority),
                            on_disk(subject, &hash),
                        ])
                    }
                }
            }
            Ok(IngestOutcome::RefusedEmptyFile) => EffectResult::Done(vec![output(
                wn::REFUSED,
                subject,
                [
                    ("seen", field(input, "disk")),
                    ("authority", field(input, "authority")),
                ],
            )]),
            // The refused bytes are not ingested: `REFUSED_READ` keeps them
            // from passing as the store's text until a recheck admits them.
            Ok(IngestOutcome::RefusedWhileClaimed(super::ClaimedId::BlockSlug(_))) => {
                EffectResult::Done(vec![
                    base(subject, field(input, "disk"), wn::REFUSED_READ),
                    output(wn::SLUG_REFUSED, subject, [("seen", field(input, "disk"))]),
                ])
            }
            Ok(other) => EffectResult::Failed(Cause::definite(format!(
                "{} was not ingested: {other:?}",
                path.display()
            ))),
            // A read that failed partway may land on the next try, but not
            // while its file system takes no write.
            Err(e)
                if self.quarantined.get(&home) == Some(&super::QuarantineCause::Ingest)
                    && !super::is_read_only_failure(e) =>
            {
                EffectResult::Failed(Cause::retryable(format!("{e:#}")))
            }
            Err(e) if is_held(e) => EffectResult::Done(vec![output(
                wn::HELD,
                subject,
                [("seen", field(input, "disk"))],
            )]),
            Err(e) if self.quarantined.contains_key(&home) => {
                info!(
                    "[FileSyncController] {} refused on read ({e:#}); its write-back waits for \
                     new file content",
                    path.display()
                );
                EffectResult::Done(vec![base(subject, field(input, "disk"), wn::REFUSED_READ)])
            }
            Err(e) => EffectResult::Failed(Cause::definite(format!("{e:#}"))),
        };
        self.ingest_results.insert(doc.clone(), outcome);
        result
    }

    async fn catch_up_write(
        &mut self,
        subject: &Subject,
        doc: &EntityUri,
        input: &Content,
    ) -> EffectResult {
        let disk = field(input, "disk");
        let base_hash = field(input, "base");
        let authority = field(input, "authority");
        assert_ne!(
            field(input, "base_authority"),
            wn::REFUSED_READ,
            "a write over the refused text of {doc}"
        );
        let unchanged = || EffectResult::Done(vec![base(subject, base_hash, authority)]);
        if !self.home_is_writable(doc) {
            self.owed.remove(doc);
            return unchanged();
        }
        // An owed render goes to the path it was rendered for; an ingest's
        // normalization goes back to the file it read.
        let normalizes = field(input, "base_authority") == wn::INGESTED;
        let known_home = match self.owed.get(doc) {
            Some(owed) => Some(owed.home.clone()),
            None => self.doc_home.get(doc).filter(|_| normalizes).cloned(),
        };
        let known_home = known_home.map(|h| {
            super::VaultPath::inside(&self.root_dir, h.as_path_buf().clone())
                .expect("a document's home lies inside the vault")
        });
        let derived = match known_home {
            Some(home) => Ok(Some(home)),
            None => self.doc_id_to_path(doc, PathIntent::WriteOwnFile).await,
        };
        let vault_path = match derived {
            Ok(Some(p)) => p,
            Ok(None) => return unchanged(),
            Err(e) => {
                self.disclose_derivation_failure(
                    doc,
                    &e,
                    "write-back: this document's edits are NOT written to disk",
                );
                return EffectResult::Failed(Cause::definite(format!("{e:#}")));
            }
        };
        let path = vault_path.as_path().to_path_buf();
        let canonical = CanonicalPath::new(&path);
        let at_home = self.doc_home.get(doc).is_none_or(|h| *h == canonical);
        let basis = match read_basis(&self.fs, &path).await {
            Ok(b) => b,
            Err(e) => return self.gave_no_answer(doc, &path, &e),
        };
        if at_home && hash_of(basis.content.as_deref()) != disk {
            return EffectResult::Done(vec![self.disk_changed(subject, wn::HOLON)]);
        }
        let disk_text = basis.content.clone().unwrap_or_default();
        let rendered = match self.owed.get(doc) {
            Some(owed) => owed.rendered.clone(),
            None => match self.render_file_by_doc_id(doc, &path).await {
                Ok(r) => r,
                Err(e) => return EffectResult::Failed(Cause::definite(format!("{e:#}"))),
            },
        };
        // A read may have changed the store since its last render.
        let authority = &*BaseSidecars::hash(&rendered);
        let unchanged = || EffectResult::Done(vec![base(subject, base_hash, authority)]);
        let rendered = match self.keep_copies(&path, &canonical, &rendered, &disk_text) {
            Ok(r) => r,
            Err(e) => {
                let cause = e.to_string();
                self.disclose_stall(doc, &path, &cause);
                return EffectResult::Failed(Cause::definite(cause));
            }
        };
        if at_home && BaseSidecars::hash(&rendered) == base_hash {
            self.owed.remove(doc);
            return unchanged();
        }
        if self.gate_virtual_seed_write(doc, &canonical, &rendered, !disk_text.is_empty()) {
            self.owed.remove(doc);
            return unchanged();
        }
        let sanctioned = self.pending_removals.get(doc).cloned().unwrap_or_default();
        match self.quarantined.get(&canonical).copied() {
            // The refused bytes are gone: the file is back at its Base. A
            // change made in Holon since is what this writes.
            Some(QuarantineCause::Refused) if at_home && disk == base_hash => {
                if let Err(e) = self.lift_quarantine(&path, BACK_AT_BASE).await {
                    return EffectResult::Failed(Cause::definite(format!("{e:#}")));
                }
            }
            Some(QuarantineCause::Ingest | QuarantineCause::Refused) => {
                self.note_quarantine_skip(&path);
                return unchanged();
            }
            vetoed @ (Some(QuarantineCause::WritebackVeto) | None) => {
                if let Err(e) = self
                    .veto_ungrounded_removals(&path, &disk_text, &rendered, &sanctioned)
                    .await
                {
                    let cause = refused_write_cause(&path, &e);
                    self.disclose_stall(doc, &path, &cause);
                    return EffectResult::Failed(Cause::definite(cause));
                }
                if vetoed.is_some() {
                    self.clear_writeback_quarantine(&canonical, &path);
                }
            }
        }
        if rendered.trim().is_empty() {
            match self.block_reader.get_block_authoritative(doc).await {
                Ok(None) => {
                    return self
                        .remove_deleted_page_file(subject, doc, &vault_path, base_hash, authority)
                        .await;
                }
                Ok(Some(_)) => {}
                Err(e) => return EffectResult::Failed(Cause::retryable(format!("{e:#}"))),
            }
        }
        let written = self
            .write_back_or_skip_readonly(doc, &vault_path, &basis, &rendered, !normalizes)
            .await;
        match written {
            Err(e) => {
                let cause = format!("{e:#}");
                self.disclose_stall(doc, &path, &cause);
                EffectResult::Failed(Cause::retryable(cause))
            }
            Ok(ProjectionWrite::SkippedReadOnly)
                if self.writeback_readonly.contains(&canonical) =>
            {
                let cause = format!("{} is on a read-only file system", path.display());
                self.disclose_stall(doc, &path, &cause);
                EffectResult::Failed(Cause::retryable(cause))
            }
            Ok(
                ProjectionWrite::SkippedReadOnly
                | ProjectionWrite::SwapRefused
                | ProjectionWrite::Held,
            ) => {
                self.owed.remove(doc);
                unchanged()
            }
            Ok(ProjectionWrite::Changed) => match self.read_if_present(&path).await {
                Ok(now) if now.as_deref() == basis.content.as_deref() => {
                    let cause = format!(
                        "Holon's change is not in {}: another process saved the file with the \
                         text that it had before{TRIES_AGAIN}",
                        path.display()
                    );
                    self.disclose_stall(doc, &path, &cause);
                    EffectResult::Failed(Cause::retryable(cause))
                }
                Ok(_) => EffectResult::Done(vec![self.disk_changed(subject, wn::HOLON)]),
                Err(e) => EffectResult::Failed(Cause::retryable(format!("{e:#}"))),
            },
            Ok(ProjectionWrite::Written) => {
                self.run_post_write_hook(&path);
                let owed = self.owed.remove(doc);
                if owed.is_some_and(|o| o.images) {
                    if let Err(e) = self.materialize_images(doc).await {
                        tracing::error!(
                            "[FileSyncController] {} was written, but its images were not \
                             materialized: {e:#}",
                            path.display()
                        );
                    }
                }
                #[cfg(feature = "crash-injection")]
                if field(input, "base_authority") == wn::INGESTED {
                    crate::crash_injection::reached("after_ingest_write_back");
                }
                self.pending_removals.remove(doc);
                if let Some((old, _)) = self.stall_disclosed.remove(doc) {
                    if let Some(disclosure) = &self.writeback_disclosure {
                        disclosure.writeback_resumed(&old);
                    }
                }
                // An ingest's normalization write records its hash at once,
                // as the ingest itself does, so the next boot skips the file.
                if field(input, "base_authority") == wn::INGESTED {
                    let rel_path = path
                        .strip_prefix(&self.root_dir)
                        .expect("a written vault path lies under the vault root")
                        .to_path_buf();
                    let members = self
                        .persisted_read_only_blocks
                        .get(&canonical)
                        .cloned()
                        .unwrap_or_default();
                    let projection_hash = self.projection_hash(&rendered);
                    if let Err(e) = self
                        .persist_disk_hash_for(
                            &canonical,
                            &rel_path,
                            &projection_hash,
                            &rendered,
                            doc,
                            &members,
                        )
                        .await
                    {
                        return EffectResult::Failed(Cause::retryable(format!("{e:#}")));
                    }
                }
                let hash = BaseSidecars::hash(&rendered);
                self.last_projection.insert(canonical, rendered);
                info!("[FileSyncController] Wrote {}", path.display());
                EffectResult::Done(vec![
                    base(subject, &hash, authority),
                    on_disk(subject, &hash),
                ])
            }
        }
    }

    /// A page the store no longer holds leaves no file: its file is removed
    /// and its path records are forgotten, so an undo writes it anew. Only a
    /// writable file that this page alone owns is removed.
    async fn remove_deleted_page_file(
        &mut self,
        subject: &Subject,
        doc: &EntityUri,
        vault_path: &super::VaultPath,
        base_hash: &str,
        authority: &str,
    ) -> EffectResult {
        let path = vault_path.as_path().to_path_buf();
        let canonical = CanonicalPath::new(&path);
        let unchanged = || EffectResult::Done(vec![base(subject, base_hash, authority)]);
        if self.refuses_projection_change(doc, &path, &canonical) {
            self.owed.remove(doc);
            return unchanged();
        }
        let exists = self.fs.exists(&path);
        let refusal = match self
            .doc_home
            .docs_at(&canonical)
            .into_iter()
            .find(|d| d != doc)
        {
            Some(other) => Some(format!("{other} has its home there")),
            None if !exists => None,
            None => match self.stale_home_ownership(doc, &path, &canonical).await {
                Ok(super::StaleHomeOwner::Refused(reason)) => Some(reason),
                Ok(_) => None,
                Err(e) => return EffectResult::Failed(Cause::definite(format!("{e:#}"))),
            },
        };
        if let Some(reason) = refusal {
            warn!(
                doc = %doc,
                path = %path.display(),
                "[FileSyncController] REFUSED to remove the file of a deleted page: {reason}. \
                 The file stays in the vault.",
            );
            self.owed.remove(doc);
            return unchanged();
        }
        let held = match self.last_projection.get(&canonical) {
            Some(text) if !text.is_empty() => BaseSidecars::hash(text),
            _ => self.recorded_base_hash(&canonical),
        };
        if let Err(e) = self.end_base(&canonical).await {
            let cause = format!("end the record of {}: {e:#}", path.display());
            self.disclose_stall(doc, &path, &cause);
            return EffectResult::Failed(Cause::retryable(cause));
        }
        let removed = match exists {
            true => self.fs.remove(&path).await,
            false => Ok(()),
        };
        // The file stays, so its base does too: else the next start takes the
        // file for a new one, and the deleted page is back.
        if removed.is_err() {
            let hash = self.last_projection_hash.get(&canonical).cloned();
            let rel_path = path
                .strip_prefix(&self.root_dir)
                .expect("a vault path is in the vault")
                .to_path_buf();
            if let Err(e) = self
                .write_file_row(
                    &canonical,
                    &rel_path,
                    &hash.unwrap_or_default(),
                    &held,
                    doc,
                    &[],
                    None,
                )
                .await
            {
                warn!(
                    path = %path.display(),
                    "[FileSyncController] the file of a deleted page is not removed and has no \
                     record, so the next start brings the page back: {e:#}"
                );
            }
        }
        match removed {
            Ok(()) => {}
            Err(e) if super::is_read_only_fs(&e) => {
                self.mark_readonly_writeback(doc, &path, &e, canonical);
                self.owed.remove(doc);
                return unchanged();
            }
            Err(e) => {
                let cause = format!("removing {}: {e}", path.display());
                self.disclose_stall(doc, &path, &cause);
                return EffectResult::Failed(Cause::retryable(cause));
            }
        }
        self.owed.remove(doc);
        self.pending_removals.remove(doc);
        // This effect's outputs set the net's tokens: unhomed first, the
        // forget writes none of its own over the tokens this firing read.
        self.doc_home.remove_at(&canonical);
        self.forget_file_marks(&canonical).await;
        self.run_post_write_hook(&path);
        info!(
            "[FileSyncController] Removed {}: its page is deleted",
            path.display()
        );
        EffectResult::Done(vec![
            base(subject, wn::ABSENT, authority),
            on_disk(subject, wn::ABSENT),
        ])
    }

    pub(super) fn disclose_stall(&mut self, doc: &EntityUri, path: &Path, cause: &str) {
        let shown = (path.to_path_buf(), cause.to_string());
        if self.stall_disclosed.get(doc) == Some(&shown) {
            return;
        }
        warn!(path = %path.display(), "[FileSyncController] write-back not landed: {cause}");
        let Some(disclosure) = &self.writeback_disclosure else {
            return;
        };
        if let Some((old, _)) = self.stall_disclosed.get(doc).filter(|(old, _)| old != path) {
            disclosure.writeback_resumed(old);
        }
        disclosure.writeback_stalled(path, cause);
        self.stall_disclosed.insert(doc.clone(), shown);
    }

    /// The open write that stalled `path` ended. A catch-up that still fails
    /// discloses its own cause at its next try.
    pub(super) fn lift_stall(&mut self, path: &Path) {
        let shown = self.stall_disclosed.len();
        self.stall_disclosed.retain(|doc, (stalled, _)| {
            let keep = stalled != path;
            if !keep {
                self.net.touch(Subject::new(doc.as_str()));
            }
            keep
        });
        if let (true, Some(disclosure)) = (
            self.stall_disclosed.len() < shown,
            &self.writeback_disclosure,
        ) {
            disclosure.writeback_resumed(path);
        }
    }

    fn fails_as_disclosed(&self, doc: &EntityUri) -> bool {
        let Some((_, shown)) = self.stall_disclosed.get(doc) else {
            return false;
        };
        self.net.read(|exec| {
            wn::CATCH_UP.iter().any(|transition| {
                matches!(
                    wn::why_not(exec, transition, doc.as_str()),
                    Some(WhyNot::FailedOnThisInput(cause)) if cause.text == *shown
                )
            })
        })
    }

    /// A stall whose catch-up no longer carries a retryable mark, nor the
    /// disclosed failure on its current input, landed or was superseded, so its
    /// condition is lifted, unless a save of the user still waits at the
    /// exchange temp path.
    fn reconcile_stalls(&mut self) {
        let mut looked_at = self.net.take_touched();
        let shown = self.stall_disclosed.keys();
        looked_at.extend(shown.map(|doc| Subject::new(doc.as_str())));
        let set_aside: Vec<(EntityUri, wn::SetAside)> = self
            .net
            .read(|exec| wn::set_aside_among(exec, looked_at))
            .into_iter()
            .map(|(doc, why)| (doc_of(&Subject::new(&doc)), why))
            .collect();
        let failing: Vec<String> = self.net.read(|exec| {
            exec.marks()
                .filter(|(t, _, mark)| {
                    (wn::CATCH_UP.contains(t) || *t == wn::READ_DISK) && mark.cause.retryable
                })
                .map(|(_, doc, _)| doc.to_string())
                .collect()
        });
        let over: Vec<EntityUri> = self
            .stall_disclosed
            .iter()
            .filter(|(doc, (path, _))| {
                !failing.iter().any(|f| f == doc.as_str())
                    && !set_aside.iter().any(|(d, _)| d == *doc)
                    && !self.slot_in_use(&CanonicalPath::new(path))
                    && !self.fails_as_disclosed(doc)
            })
            .map(|(doc, _)| doc.clone())
            .collect();
        for doc in over {
            let (path, _) = self.stall_disclosed.remove(&doc).expect("listed above");
            if let Some(disclosure) = &self.writeback_disclosure {
                disclosure.writeback_resumed(&path);
            }
        }
        let given_up: Vec<(EntityUri, std::path::PathBuf, String)> = self.net.read(|exec| {
            self.stall_disclosed
                .iter()
                .filter(|(_, (_, shown))| shown.ends_with(TRIES_AGAIN))
                .filter(|(doc, (_, shown))| {
                    wn::CATCH_UP
                        .iter()
                        .chain([&wn::READ_DISK])
                        .any(|transition| {
                            matches!(
                                wn::why_not(exec, transition, doc.as_str()),
                                Some(WhyNot::FailedOnThisInput(cause)) if cause.text == *shown
                            )
                        })
                })
                .map(|(doc, (path, shown))| {
                    (doc.clone(), path.clone(), after_the_last_try(shown, path))
                })
                .collect()
        });
        for (doc, path, cause) in given_up {
            self.disclose_stall(&doc, &path, &cause);
        }
        for (doc, why) in set_aside {
            // A page without a file has only its id.
            let path = match self.doc_home.get(&doc) {
                Some(home) => home.as_path_buf().clone(),
                None => self.root_dir.join(doc.id()),
            };
            self.disclose_stall(&doc, &path, &set_aside_cause(&path, why));
        }
    }

    /// The `vault-file-emptied` condition shows exactly the documents the
    /// `Refused` place holds.
    fn reconcile_refused(&mut self) {
        let refused: Vec<(String, String)> = self.net.read(|exec| {
            wn::refused_docs(exec)
                .into_iter()
                .map(|doc| {
                    let seen = field(
                        exec.tokens()
                            .token(wn::REFUSED, &doc)
                            .expect("listed by refused_docs")
                            .record(),
                        "seen",
                    )
                    .to_string();
                    (doc, seen)
                })
                .collect()
        });
        let lifted: Vec<EntityUri> = self
            .refused_disclosed
            .keys()
            .filter(|doc| !refused.iter().any(|(r, _)| r == doc.as_str()))
            .cloned()
            .collect();
        for doc in lifted {
            let (path, _) = self.refused_disclosed.remove(&doc).expect("listed above");
            if let Some(disclosure) = &self.writeback_disclosure {
                disclosure.file_condition_cleared(&path, ConditionKind::VAULT_FILE_EMPTIED);
            }
        }
        for (raw, seen) in refused {
            let doc = doc_of(&Subject::new(&raw));
            let Some(home) = self.doc_home.get(&doc).map(|h| h.as_path_buf().clone()) else {
                continue;
            };
            let entry = (home.clone(), seen.clone());
            if self.refused_disclosed.get(&doc) == Some(&entry) {
                continue;
            }
            if let Some(disclosure) = &self.writeback_disclosure {
                disclosure.vault_file_emptied(&home, &seen);
            }
            self.refused_disclosed.insert(doc, entry);
        }
    }

    async fn accept_removal(
        &mut self,
        subject: &Subject,
        doc: &EntityUri,
        input: &Content,
    ) -> EffectResult {
        if field(input, "authority") != field(input, "at_refusal") {
            let home = self.doc_home.get(doc).map(|h| h.as_path_buf().clone());
            let result = self.rewrite_from_store(subject, doc).await;
            if let (Some(home), Some(disclosure)) = (home, &self.writeback_disclosure) {
                disclosure.removal_not_accepted(
                    &home,
                    "the document changed in Holon after the file was emptied, so Holon \
                     rewrote the file from the store instead",
                );
            }
            return result;
        }
        let Some(home) = self.doc_home.get(doc).cloned() else {
            return EffectResult::Done(vec![self.disk_changed(subject, wn::OUTSIDE)]);
        };
        let path = home.as_path_buf().clone();
        self.accepting_removal = Some(home.clone());
        let outcome = self.on_file_changed_unpersisted(&path).await;
        self.accepting_removal = None;
        let persisted = self.persist_undone_deletions().await;
        match (outcome, persisted) {
            (Ok(IngestOutcome::Ingested), Ok(())) => {
                if let Some(disclosure) = &self.writeback_disclosure {
                    disclosure.file_condition_cleared(&path, ConditionKind::REMOVAL_NOT_ACCEPTED);
                }
                let hash = hash_of(self.last_projection.get(&home).map(String::as_str));
                EffectResult::Done(vec![
                    base(subject, &hash, wn::INGESTED),
                    on_disk(subject, &hash),
                ])
            }
            (outcome, persisted) => {
                let cause = format!("{outcome:?} / {persisted:?}");
                if let Some(disclosure) = &self.writeback_disclosure {
                    disclosure.removal_not_accepted(&path, &cause);
                }
                EffectResult::Done(vec![self.disk_changed(subject, wn::OUTSIDE)])
            }
        }
    }

    async fn rewrite_from_store(&mut self, subject: &Subject, doc: &EntityUri) -> EffectResult {
        let landed = self.rewrite_doc(doc).await;
        let home = self.doc_home.get(doc).map(|h| h.as_path_buf().clone());
        match landed {
            Ok(hash) => {
                if let (Some(home), Some(disclosure)) = (&home, &self.writeback_disclosure) {
                    disclosure
                        .file_condition_cleared(home, ConditionKind::REWRITE_FROM_STORE_FAILED);
                }
                let authority = self
                    .net_token(wn::AUTHORITY, doc, "hash")
                    .expect("a refused document has an Authority");
                EffectResult::Done(vec![
                    base(subject, &hash, &authority),
                    on_disk(subject, &hash),
                ])
            }
            Err(e) => {
                if let (Some(home), Some(disclosure)) = (&home, &self.writeback_disclosure) {
                    disclosure.rewrite_from_store_failed(home, &format!("{e:#}"));
                }
                EffectResult::Done(vec![self.disk_changed(subject, wn::OUTSIDE)])
            }
        }
    }

    /// "Discard my file edit". The file of a page that the store does not hold
    /// has the only copy of its text, so it stays held.
    /// The read that follows says so in the notice.
    async fn discard_effect(&mut self, subject: &Subject, doc: &EntityUri) -> EffectResult {
        match self.block_reader.get_block_authoritative(doc).await {
            Ok(Some(_)) => {
                self.exit_hold_effect(subject, doc, super::HoldExit::DiscardFileEdit)
                    .await
            }
            Ok(None) => {
                let home = self.doc_home.get(doc).expect("a held document has a file");
                self.exit_not_landed(subject, doc, &home.as_path_buf().clone())
            }
            Err(e) => EffectResult::Failed(Cause::retryable(format!("{e:#}"))),
        }
    }

    async fn exit_hold_effect(
        &mut self,
        subject: &Subject,
        doc: &EntityUri,
        exit: super::HoldExit,
    ) -> EffectResult {
        let home = match self.net_home(doc).await {
            Ok(Some(home)) => home.as_path_buf().clone(),
            Ok(None) => panic!("{exit:?}: the held {doc} names no file"),
            Err(e) => return EffectResult::Failed(Cause::definite(format!("{exit:?}: {e:#}"))),
        };
        match self.exit_hold(&home, exit).await {
            Ok(hash) => {
                let authority = self
                    .net_token(wn::AUTHORITY, doc, "hash")
                    .expect("a held document has an Authority");
                if self.last_projection[&CanonicalPath::new(&home)]
                    .trim()
                    .is_empty()
                {
                    match self.block_reader.get_block_authoritative(doc).await {
                        Ok(Some(_)) => {}
                        Ok(None) => {
                            let path = super::VaultPath::inside(&self.root_dir, home)
                                .expect("a document's home lies inside the vault");
                            return self
                                .remove_deleted_page_file(subject, doc, &path, &hash, &authority)
                                .await;
                        }
                        Err(e) => return EffectResult::Failed(Cause::retryable(format!("{e:#}"))),
                    }
                }
                EffectResult::Done(vec![
                    base(subject, &hash, &authority),
                    on_disk(subject, &hash),
                ])
            }
            Err(e) => {
                if let Some(disclosure) = &self.writeback_disclosure {
                    // The re-read below raises the hold again with its own
                    // cause.
                    disclosure.share_file_held(
                        &home,
                        &format!("{exit:?} failed: {e:#}"),
                        holon_conditions::HeldFor::NoBase,
                    );
                }
                self.exit_not_landed(subject, doc, &home)
            }
        }
    }

    /// "Publish it here": the foreign blocks move into the shared page, then
    /// the file is read again.
    async fn publish_here_effect(&mut self, subject: &Subject, doc: &EntityUri) -> EffectResult {
        let home = match self.net_home(doc).await {
            Ok(Some(home)) => home.as_path_buf().clone(),
            Ok(None) => panic!("PublishHere: the held {doc} names no file"),
            Err(e) => return EffectResult::Failed(Cause::definite(format!("PublishHere: {e:#}"))),
        };
        if let Err(e) = self.publish_here(&home).await {
            if let Some(disclosure) = &self.writeback_disclosure {
                disclosure.share_file_held(
                    &home,
                    &format!("PublishHere failed: {e:#}"),
                    holon_conditions::HeldFor::ForeignId,
                );
            }
        }
        self.exit_not_landed(subject, doc, &home)
    }

    /// Writes the store's render of `doc` over its file; the hash written.
    pub(super) async fn rewrite_doc(&mut self, doc: &EntityUri) -> Result<String> {
        let vault_path = self
            .doc_id_to_path(doc, PathIntent::WriteOwnFile)
            .await?
            .ok_or_else(|| anyhow::anyhow!("{doc} names no file to rewrite"))?;
        let basis = read_basis(&self.fs, vault_path.as_path()).await?;
        self.write_render(doc, &vault_path, &basis).await
    }

    /// Writes the store's render of `doc` over the file at `vault_path` while
    /// it still holds `basis`; the hash written.
    pub(super) async fn write_render(
        &mut self,
        doc: &EntityUri,
        vault_path: &super::VaultPath,
        basis: &super::StampedRead,
    ) -> Result<String> {
        let path = vault_path.as_path();
        let canonical = CanonicalPath::new(path);
        let rendered = self.render_file_by_doc_id(doc, path).await?;
        let rendered = self.keep_copies(
            path,
            &canonical,
            &rendered,
            basis.content.as_deref().unwrap_or(""),
        )?;
        match self
            .write_page_file(doc, vault_path, basis, &rendered, true)
            .await?
        {
            ProjectionWrite::Written => {
                self.run_post_write_hook(path);
                self.owed.remove(doc);
                let hash = BaseSidecars::hash(&rendered);
                self.last_projection.insert(canonical, rendered);
                Ok(hash)
            }
            other => anyhow::bail!("{} was not rewritten: {other:?}", path.display()),
        }
    }
}

#[cfg(test)]
mod disk_generation_tests;
