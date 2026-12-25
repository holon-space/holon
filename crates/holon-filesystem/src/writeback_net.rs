//! The per-file write-back net (ADR 0032 §9.5). The subject is the
//! document's URI. The controller runs the effects; this module holds the
//! places, the transitions and the reads of the marking.
//!
//! - `DiskChanged{generation, asked_by}`: the newest observed change of the
//!   file that no read took yet. A register: a newer report replaces an unread
//!   one (see [`DiskGenerations`]).
//! - `OnDisk{hash}`: the file as `ReadDisk` last read it. A register
//!   (322/E3.b): the disk read and the catch-up replace the token. Every
//!   transition that rewrites it also reads it, so each rewrite is a
//!   compare-and-set against the token that firing read (322/E3.c).
//! - `Base{hash, authority}`: the text Holon last wrote or ingested, and the
//!   `Authority` hash that text holds. A register too, read by every leg that
//!   rewrites it.
//! - `Authority{hash}`: the hash of the store's render of the document, an
//!   outside write on every block change.
//! - `Refused{seen, authority}`: the file holds no content while the store
//!   holds the document. A sink, left by new file content or a manual fire.
//! - `Held{seen}`: a share mount file Holon neither ingests nor writes. Left by
//!   new file content or a manual hold exit.
//! - `Behind` (derived): the file or the store moved away from the base.
//!   `CatchUpIngest` ingests a file that moved; `CatchUpWrite` writes the
//!   render of a store that moved over a file at its base. Each keeps its own
//!   retry, so a write the disk does not take never holds back an ingest.
//! - `Tried{..}`: the hashes of the file and of the store that the last
//!   finished ingest worked on, and those of the last write that only asked for
//!   another read. A register. A read that a change from outside asked for
//!   forgets them; a read Holon asked for does not.
//! - `SetAside` (derived): the next catch-up would work on the hashes it has
//!   already tried, so it does not fire. A write that finished is not kept: its
//!   `Base` holds the store's hash, and a new mark there is new work.

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use holon_api::Value;
use holon_net::exec::Body;
use holon_net::exec::Cause;
use holon_net::exec::Class;
use holon_net::exec::Content;
use holon_net::exec::Executor;
use holon_net::exec::NetDef;
use holon_net::exec::Output;
use holon_net::exec::Place;
use holon_net::exec::Reader;
use holon_net::exec::Receiver;
use holon_net::exec::Subject;
use holon_net::exec::TransitionDef;
use holon_net::exec::Trigger;
use holon_net::exec::WhyNot;

pub const DISK_CHANGED: &str = "DiskChanged";
pub const GENERATION: &str = "generation";
/// Who asked for the read of a `DiskChanged`: [`OUTSIDE`] or [`HOLON`].
pub const ASKED_BY: &str = "asked_by";
/// The file changed, or the user answered: what was tried may be tried again.
pub const OUTSIDE: &str = "outside";
/// Holon asks for the read itself.
pub const HOLON: &str = "holon";
pub const ON_DISK: &str = "OnDisk";
pub const BASE: &str = "Base";
pub const AUTHORITY: &str = "Authority";
pub const REFUSED: &str = "Refused";
pub const HELD: &str = "Held";
/// A file refused because another file declares one of its block slugs.
/// Shell state: a restart's boot ingest decides the refusal again.
pub const SLUG_REFUSED: &str = "SlugRefused";
/// An input of the slug check changed: a document's home, a written page
/// file, or a file's declared slugs.
pub const SLUG_INPUT_CHANGED: &str = "SlugInputChanged";
pub const BEHIND: &str = "Behind";
pub const TRIED: &str = "Tried";
pub const SET_ASIDE: &str = "SetAside";
/// The lines that Holon has told as deleted from the page, which a write may
/// take out of its file.
pub const GROUNDS: &str = "Grounds";

pub const READ_DISK: &str = "ReadDisk";
pub const CATCH_UP_INGEST: &str = "CatchUpIngest";
pub const CATCH_UP_WRITE: &str = "CatchUpWrite";
pub const CATCH_UP: [&str; 2] = [CATCH_UP_INGEST, CATCH_UP_WRITE];
pub const RESUME: &str = "Resume";
pub const ACCEPT_REMOVAL: &str = "AcceptRemoval";
pub const REWRITE_FROM_STORE: &str = "RewriteFromStore";
pub const RESUME_HELD: &str = "ResumeHeld";
pub const DISCARD_FILE_EDIT: &str = "DiscardFileEdit";
pub const KEEP_FILE_COPY: &str = "KeepFileCopy";
pub const PUBLISH_HERE: &str = "PublishHere";
/// The transitions the user fires.
pub const USER_ANSWERS: [&str; 5] = [
    ACCEPT_REMOVAL,
    REWRITE_FROM_STORE,
    DISCARD_FILE_EDIT,
    KEEP_FILE_COPY,
    PUBLISH_HERE,
];
pub const RECHECK_SLUG: &str = "RecheckSlug";

/// `OnDisk.hash` of a file that does not exist.
pub const ABSENT: &str = "absent";

/// `Base.authority` after an ingest: no `Authority` hash matches it, so the
/// next `CatchUpWrite` renders the store and writes or confirms the file.
pub const INGESTED: &str = "ingested";

/// `Authority.hash` and `Base.authority` of a document whose store has not
/// rendered since the net first saw it. A `Base` at `SEED` and an `Authority`
/// at `SEED` agree, so only the file can make it `Behind`.
pub const SEED: &str = "seed";

/// `Base.authority` after a read the store refused: the `Base` hash is of text
/// the store does not hold, so no `CatchUpWrite` fires until new file content
/// replaces it.
pub const REFUSED_READ: &str = "refused-read";

/// A write the disk does not take is tried again after this long, so the
/// file is written within one backoff after the disk takes writes again.
pub const CATCH_UP_BACKOFF: Duration = Duration::from_millis(100);
/// The count bound of one catch-up run: ten minutes of retries. After it,
/// only a new input (a block change, a new file content) fires it again.
pub const CATCH_UP_ATTEMPTS: u32 = 6000;

pub fn content<const N: usize>(fields: [(&str, &str); N]) -> Content {
    fields
        .into_iter()
        .map(|(k, v)| (k.to_string(), Value::String(v.to_string())))
        .collect()
}

pub fn output<const N: usize>(place: &str, doc: &Subject, fields: [(&str, &str); N]) -> Output {
    Output::new(place, doc, content(fields))
}

/// The field `field` of a token's content; panics when it is missing, as
/// every place of this net has fixed fields.
pub fn field<'c>(content: &'c Content, field: &str) -> &'c str {
    match content.get(field) {
        Some(Value::String(s)) => s,
        other => panic!("write-back net content has no text field '{field}': {other:?}"),
    }
}

/// The disk generation of each document, raised on every observed change of
/// its file, so a change after a failed or running read is new input. Not a
/// hash: equal bytes after a failure must be read again. Shell state, never
/// persisted: on boot every document starts at its first generation.
#[derive(Debug, Default)]
pub struct DiskGenerations(HashMap<String, u64>);

impl DiskGenerations {
    /// The `DiskChanged` content of a new observed change of `doc`'s file.
    pub fn changed(&mut self, doc: &str, asked_by: &str) -> Content {
        let generation = self.0.entry(doc.to_string()).or_default();
        *generation += 1;
        content([(GENERATION, &generation.to_string()), (ASKED_BY, asked_by)])
    }
}

/// The `Tried` fields that hold the hash of the file and of the store.
fn tried_fields(transition: &str) -> [&'static str; 2] {
    match transition {
        CATCH_UP_INGEST => ["read_disk", "read_authority"],
        CATCH_UP_WRITE => ["write_disk", "write_authority"],
        other => panic!("{other} is no catch-up"),
    }
}

/// `Tried` with nothing in it: no hash is empty.
pub fn nothing_tried(doc: &Subject) -> Output {
    let none = CATCH_UP.into_iter().flat_map(tried_fields);
    let content = none.map(|f| (f.to_string(), Value::String(String::new())));
    Output::new(TRIED, doc, content.collect())
}

/// `Tried` after `transition` worked on `input`.
pub fn tried(exec: &Executor, transition: &str, doc: &Subject, input: &Content) -> Output {
    let mut tried = nothing_tried(doc);
    if let Some(held) = exec.tokens().token(TRIED, doc.as_str()) {
        tried.content = held.record().clone();
    }
    for (kept, of) in tried_fields(transition)
        .into_iter()
        .zip(["disk", "authority"])
    {
        let hash = Value::String(field(input, of).to_string());
        tried.content.insert(kept.to_string(), hash);
    }
    tried
}

fn behind(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let disk = r.text(ON_DISK, s, "hash")?;
    let base = r.text(BASE, s, "hash")?;
    let base_authority = r.text(BASE, s, "authority")?;
    let authority = r.text(AUTHORITY, s, "hash")?;
    (disk != base || authority != base_authority).then(|| {
        content([
            ("disk", disk.as_str()),
            ("base", base.as_str()),
            ("base_authority", base_authority.as_str()),
            ("authority", authority.as_str()),
        ])
    })
}

fn was_tried(r: &mut Reader<'_>, s: &Subject, transition: &str, behind: &Content) -> bool {
    let [disk, authority] = tried_fields(transition).map(|f| r.text(TRIED, s, f));
    disk.as_deref() == Some(field(behind, "disk"))
        && authority.as_deref() == Some(field(behind, "authority"))
}

fn disk_moved(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    ingest_due(r, s).filter(|c| !was_tried(r, s, CATCH_UP_INGEST, c))
}

fn store_moved(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let due = write_due(r, s)?;
    // Read here, so the failure mark of a refused write holds for these only.
    r.text(GROUNDS, s, "removed");
    (!was_tried(r, s, CATCH_UP_WRITE, &due)).then_some(due)
}

fn set_aside(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    if let Some(c) = ingest_due(r, s) {
        return was_tried(r, s, CATCH_UP_INGEST, &c).then_some(c);
    }
    write_due(r, s).filter(|c| was_tried(r, s, CATCH_UP_WRITE, c))
}

fn ingest_due(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    behind(r, s).filter(|c| field(c, "disk") != field(c, "base"))
}

fn write_due(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    behind(r, s).filter(|c| {
        field(c, "disk") == field(c, "base")
            && planted_faults::fault!(
                "holon-filesystem::store-moved-reads-refused",
                field(c, "base_authority") != REFUSED_READ,
                true
            )
    })
}

/// Reads the generation, so a failure mark holds for its generation only.
fn disk_changed(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    if !r.present(DISK_CHANGED, s) {
        return None;
    }
    let generation = r
        .text(DISK_CHANGED, s, GENERATION)
        .expect("a DiskChanged token carries its generation");
    let asked_by = r
        .text(DISK_CHANGED, s, ASKED_BY)
        .expect("a DiskChanged token names who asked");
    Some(content([(GENERATION, &generation), (ASKED_BY, &asked_by)]))
}

fn resume(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let seen = r.text(REFUSED, s, "seen")?;
    let disk = r.text(ON_DISK, s, "hash")?;
    (disk != seen).then(Content::new)
}

fn resumed(_: &Subject, _: &Content) -> Result<Vec<Output>, holon_net::exec::Cause> {
    Ok(Vec::new())
}

fn resume_held(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let seen = r.text(HELD, s, "seen")?;
    let disk = r.text(ON_DISK, s, "hash")?;
    (disk != seen).then(Content::new)
}

fn held(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let seen = r.text(HELD, s, "seen")?;
    Some(content([("seen", seen.as_str())]))
}

fn refused(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    let seen = r.text(REFUSED, s, "seen")?;
    let at_refusal = r.text(REFUSED, s, "authority")?;
    let authority = r.text(AUTHORITY, s, "hash")?;
    Some(content([
        ("seen", seen.as_str()),
        ("at_refusal", at_refusal.as_str()),
        ("authority", authority.as_str()),
    ]))
}

fn slug_input_changed(r: &mut Reader<'_>, s: &Subject) -> Option<Content> {
    if !r.present(SLUG_REFUSED, s) || !r.present(SLUG_INPUT_CHANGED, s) {
        return None;
    }
    let disk = r.text(ON_DISK, s, "hash")?;
    let base = r.text(BASE, s, "hash")?;
    let base_authority = r.text(BASE, s, "authority")?;
    let authority = r.text(AUTHORITY, s, "hash")?;
    Some(content([
        ("disk", disk.as_str()),
        ("base", base.as_str()),
        ("base_authority", base_authority.as_str()),
        ("authority", authority.as_str()),
    ]))
}

pub fn net() -> NetDef {
    net_with_backoff(CATCH_UP_BACKOFF)
}

/// [`net`] with `backoff` between the tries of a catch-up the disk does not
/// take, so a test can hold a retry pending for as long as it runs.
pub fn net_with_backoff(backoff: Duration) -> NetDef {
    net_with_retry(backoff, CATCH_UP_ATTEMPTS)
}

/// [`net_with_backoff`] with `attempts` tries, so a test can see the last one.
pub fn net_with_retry(backoff: Duration, attempts: u32) -> NetDef {
    holon_net::exec::new_net()
        .register(DISK_CHANGED, Class::Process)
        .register(ON_DISK, Class::Process)
        .register(BASE, Class::Process)
        .place(AUTHORITY, Class::Data)
        .place(REFUSED, Class::Process)
        .place(HELD, Class::Process)
        .register(SLUG_REFUSED, Class::Process)
        .register(SLUG_INPUT_CHANGED, Class::Process)
        .register(TRIED, Class::Process)
        .register(GROUNDS, Class::Process)
        .derived(BEHIND, Arc::new(behind))
        .derived(SET_ASIDE, Arc::new(set_aside))
        .transition(
            TransitionDef::new(
                READ_DISK,
                Trigger::Auto,
                Arc::new(disk_changed),
                Body::Effectful(Receiver::Keyed),
            )
            .consumes(DISK_CHANGED)
            .reads(ON_DISK)
            .fact(ON_DISK)
            .fact(SLUG_INPUT_CHANGED)
            .fact(TRIED)
            .retry(backoff, attempts),
        )
        .transition(catch_up(CATCH_UP_INGEST, disk_moved, backoff, attempts))
        .transition(catch_up(CATCH_UP_WRITE, store_moved, backoff, attempts))
        .transition(
            TransitionDef::new(
                RECHECK_SLUG,
                Trigger::Auto,
                Arc::new(slug_input_changed),
                Body::Effectful(Receiver::Keyed),
            )
            .consumes(SLUG_REFUSED)
            .consumes(SLUG_INPUT_CHANGED)
            .reads(ON_DISK)
            .reads(BASE)
            .reads(AUTHORITY)
            .inhibits(HELD)
            .inhibits(DISK_CHANGED)
            .inhibits(Place::running(CATCH_UP_INGEST).as_str())
            .inhibits(Place::running(CATCH_UP_WRITE).as_str())
            .fact(BASE)
            .fact(ON_DISK)
            .fact(REFUSED)
            .fact(HELD)
            .fact(DISK_CHANGED)
            .fact(SLUG_REFUSED)
            .retry(backoff, attempts),
        )
        .transition(
            TransitionDef::new(RESUME, Trigger::Auto, Arc::new(resume), Body::pure(resumed))
                .consumes(REFUSED)
                .reads(ON_DISK),
        )
        .transition(manual(ACCEPT_REMOVAL))
        .transition(manual(REWRITE_FROM_STORE))
        .transition(
            TransitionDef::new(
                RESUME_HELD,
                Trigger::Auto,
                Arc::new(resume_held),
                Body::pure(resumed),
            )
            .consumes(HELD)
            .reads(ON_DISK),
        )
        .transition(hold_exit(DISCARD_FILE_EDIT))
        .transition(hold_exit(KEEP_FILE_COPY))
        .transition(hold_exit(PUBLISH_HERE))
}

fn catch_up(
    name: &str,
    guard: fn(&mut Reader<'_>, &Subject) -> Option<Content>,
    backoff: Duration,
    attempts: u32,
) -> TransitionDef {
    TransitionDef::new(
        name,
        Trigger::Auto,
        Arc::new(guard),
        Body::Effectful(Receiver::Keyed),
    )
    .reads(ON_DISK)
    .reads(BASE)
    .reads(AUTHORITY)
    .inhibits(REFUSED)
    .inhibits(HELD)
    .inhibits(DISK_CHANGED)
    .inhibits(SLUG_REFUSED)
    // A running recheck holds the consumed `SlugRefused` in its marker.
    .inhibits(Place::running(RECHECK_SLUG).as_str())
    .fact(BASE)
    .fact(ON_DISK)
    .fact(REFUSED)
    .fact(HELD)
    .fact(DISK_CHANGED)
    .fact(SLUG_REFUSED)
    .fact(TRIED)
    .retry(backoff, attempts)
}

/// A remedy the user fires on a refusal. It reads `Base` and `OnDisk` as well
/// as consuming `Refused`, so its rewrite of both is a compare-and-set
/// against what it read: a disk change during the remedy wins over it
/// (322/E3.c).
fn manual(name: &str) -> TransitionDef {
    TransitionDef::new(
        name,
        Trigger::Manual,
        Arc::new(refused),
        Body::Effectful(Receiver::None),
    )
    .consumes(REFUSED)
    .reads(ON_DISK)
    .reads(BASE)
    .reads(AUTHORITY)
    .fact(BASE)
    .fact(ON_DISK)
    .fact(DISK_CHANGED)
    .fact(TRIED)
}

/// A hold exit the user fires: Holon writes the render over
/// the held file, so the file has a Base again.
fn hold_exit(name: &str) -> TransitionDef {
    TransitionDef::new(
        name,
        Trigger::Manual,
        Arc::new(held),
        Body::Effectful(Receiver::None),
    )
    .consumes(HELD)
    .fact(BASE)
    .fact(ON_DISK)
    .fact(DISK_CHANGED)
    .fact(TRIED)
}

fn token_field(exec: &Executor, place: &str, doc: &str, field: &str) -> Option<String> {
    match exec.tokens().token(place, doc)?.record().get(field)? {
        Value::String(s) => Some(s.clone()),
        other => panic!("write-back net {place} of {doc}: field '{field}' is {other:?}"),
    }
}

/// Whether the file of `doc` is behind its store or its store behind the
/// file, by the same rule as the derived `Behind` place.
pub fn is_behind(exec: &Executor, doc: &str) -> bool {
    let read = |place, field| token_field(exec, place, doc, field);
    match (
        read(ON_DISK, "hash"),
        read(BASE, "hash"),
        read(BASE, "authority"),
        read(AUTHORITY, "hash"),
    ) {
        (Some(disk), Some(base), Some(base_authority), Some(authority)) => {
            disk != base || authority != base_authority
        }
        _ => false,
    }
}

/// Why the file of a document and its store do not agree yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotConverged {
    /// The net holds no `OnDisk`, `Base` or `Authority` token for it.
    TokensMissing,
    /// A disk read is owed, running or waiting for its retry.
    ReadingDisk,
    /// The disk read failed for good: only a new change of the file reads
    /// it again.
    ReadFailed,
    /// This catch-up is enabled, running or waiting for its retry.
    CatchingUp(&'static str),
    /// The file or the store moved away from the base, and no catch-up can
    /// land without new input.
    Behind,
}

/// Whether the file of `doc`, its base and the store's render agree and the
/// net owes `doc` no work. A pure read of the marking. Owed work is checked
/// first, so no other reason hides it.
pub fn converged(exec: &Executor, doc: &str) -> Result<(), NotConverged> {
    if owed(exec, READ_DISK, doc) {
        return Err(NotConverged::ReadingDisk);
    }
    if let Some(t) = CATCH_UP
        .into_iter()
        .chain([RECHECK_SLUG])
        .find(|t| owed(exec, t, doc))
    {
        return Err(NotConverged::CatchingUp(t));
    }
    let present = |place| exec.tokens().token(place, doc).is_some();
    if ![ON_DISK, BASE, AUTHORITY].into_iter().all(present) {
        return Err(NotConverged::TokensMissing);
    }
    if exec.tokens().token(DISK_CHANGED, doc).is_some() {
        return Err(NotConverged::ReadFailed);
    }
    if is_behind(exec, doc) {
        return Err(NotConverged::Behind);
    }
    Ok(())
}

/// What keeps the write-back of a document from landing on its current input.
#[derive(Debug, PartialEq)]
pub enum Unlanded {
    RetryPending(Cause),
    Failed(Cause),
    /// The slug recheck of a refused file gave up on its current input.
    RecheckStopped(Cause),
}

impl Unlanded {
    pub fn text(&self, doc: &str, path: &std::path::Path) -> String {
        match self {
            Unlanded::RetryPending(cause) => cause.text.clone(),
            Unlanded::Failed(cause) => format!("write-back of {doc} failed: {}", cause.text),
            Unlanded::RecheckStopped(cause) => format!(
                "the slug recheck of {} stopped: {}; it stays refused until the file or a \
                 file that declares its slugs changes",
                path.display(),
                cause.text
            ),
        }
    }
}

pub fn unlanded(exec: &Executor, doc: &str) -> Option<Unlanded> {
    CATCH_UP
        .iter()
        .find_map(|transition| match why_not(exec, transition, doc) {
            Some(WhyNot::RetryPending { .. }) => {
                let mark = exec
                    .mark(transition, doc)
                    .expect("a pending retry keeps its failure mark");
                Some(Unlanded::RetryPending(mark.cause.clone()))
            }
            Some(WhyNot::FailedOnThisInput(cause)) => Some(Unlanded::Failed(cause)),
            _ => None,
        })
        .or_else(|| match why_not(exec, RECHECK_SLUG, doc) {
            Some(WhyNot::FailedOnThisInput(cause)) => Some(Unlanded::RecheckStopped(cause)),
            _ => None,
        })
}

pub fn why_not(exec: &Executor, transition: &str, doc: &str) -> Option<holon_net::exec::WhyNot> {
    exec.why_not(transition, doc)
        .unwrap_or_else(|e| panic!("the write-back net holds its transitions: {e}"))
}

/// The documents whose file is not settled: a pending disk read, a running
/// or retrying catch-up, or `Behind` without a failure mark that stops it.
pub fn unsettled(exec: &Executor) -> Vec<String> {
    let mut docs: Vec<String> = exec
        .tokens()
        .subjects(BASE)
        .into_iter()
        .filter(|doc| {
            matches!(
                converged(exec, doc),
                Err(NotConverged::ReadingDisk | NotConverged::CatchingUp(_))
            )
        })
        .map(|doc| doc.to_string())
        .collect();
    docs.sort();
    docs
}

/// Why a page is set aside: which side holds a text the other does not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SetAside {
    pub file_text_waits: bool,
    pub holon_text: HolonText,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HolonText {
    InFile,
    NotInFile,
    /// [`INGESTED`]: no write has compared the store with the file yet.
    Unconfirmed,
}

/// The begin of the notice of a page that is set aside.
pub const SET_ASIDE_NOTICE: &str = "Holon cannot finish ";

/// Each document that waits for a change of its file, a change in Holon or an
/// answer of the user, because its catch-up would only repeat itself.
pub fn set_aside_docs(exec: &Executor) -> Vec<(String, SetAside)> {
    set_aside_among(exec, exec.tokens().subjects(TRIED))
}

/// [`set_aside_docs`] of `docs` alone.
pub fn set_aside_among(
    exec: &Executor,
    docs: impl IntoIterator<Item = Subject>,
) -> Vec<(String, SetAside)> {
    docs.into_iter()
        .filter_map(|doc| {
            let row = exec
                .derive(SET_ASIDE, &doc)
                .unwrap_or_else(|e| panic!("the write-back net derives {SET_ASIDE}: {e}"))?;
            let read = token_field(exec, TRIED, doc.as_str(), "read_disk");
            let base = field(&row, "base");
            Some((
                doc.to_string(),
                SetAside {
                    file_text_waits: field(&row, "disk") != base
                        || read.is_some_and(|read| !read.is_empty() && read != base),
                    holon_text: match field(&row, "base_authority") {
                        INGESTED => HolonText::Unconfirmed,
                        base if base == field(&row, "authority") => HolonText::InFile,
                        _ => HolonText::NotInFile,
                    },
                },
            ))
        })
        .collect()
}

/// The documents a shutdown waits for: the [`unsettled`] ones, except where
/// the only catch-up that can still land is an ingest whose run already
/// failed. An ingest writes no file, so the file keeps the text the next boot
/// ingests, and [`failed_writebacks`] names the document.
pub fn stop_waits_for(exec: &Executor) -> Vec<String> {
    unsettled(exec)
        .into_iter()
        .filter(|doc| {
            let ingest_failed = exec
                .retrying()
                .any(|(t, d, _)| t == CATCH_UP_INGEST && d.as_str() == doc)
                || matches!(
                    why_not(exec, CATCH_UP_INGEST, doc),
                    Some(
                        holon_net::exec::WhyNot::RetryPending { .. }
                            | holon_net::exec::WhyNot::FailedOnThisInput(_)
                    )
                );
            !ingest_failed || owed(exec, READ_DISK, doc) || write_may_land(exec, doc)
        })
        .collect()
}

/// When the earliest pending retry of a disk read or a catch-up of `doc`
/// comes due.
pub fn retry_due(exec: &Executor, doc: &str) -> Option<Duration> {
    std::iter::once(READ_DISK)
        .chain(CATCH_UP)
        .filter_map(|t| match why_not(exec, t, doc) {
            Some(holon_net::exec::WhyNot::RetryPending { due }) => Some(due),
            _ => None,
        })
        .min()
}

/// The transition is enabled, running or waiting for its retry on `doc`.
fn owed(exec: &Executor, transition: &str, doc: &str) -> bool {
    matches!(
        why_not(exec, transition, doc),
        None | Some(
            holon_net::exec::WhyNot::InFlight | holon_net::exec::WhyNot::RetryPending { .. }
        )
    )
}

/// A pending write retry fires only over a file at its base.
fn write_may_land(exec: &Executor, doc: &str) -> bool {
    use holon_net::exec::WhyNot;
    match why_not(exec, CATCH_UP_WRITE, doc) {
        None | Some(WhyNot::InFlight) => true,
        Some(WhyNot::RetryPending { .. }) => {
            token_field(exec, ON_DISK, doc, "hash") == token_field(exec, BASE, doc, "hash")
        }
        Some(
            WhyNot::Needs { .. }
            | WhyNot::Inhibited(_)
            | WhyNot::Guard
            | WhyNot::FailedOnThisInput(_)
            | WhyNot::ReadsUndeclared(_)
            | WhyNot::DerivedCycle(_)
            | WhyNot::BindsAnswerInput,
        ) => false,
    }
}

/// Each document whose last catch-up failed on a disk that did not take it,
/// as `<doc> (<cause>)`: its file is behind the store.
pub fn failed_writebacks(exec: &Executor) -> Vec<String> {
    let marked = exec
        .marks()
        .filter(|(_, _, mark)| mark.cause.retryable)
        .map(|(t, doc, mark)| (t, doc, &mark.cause));
    let retrying = exec
        .retrying()
        .filter(|(t, doc, _)| exec.mark(t, doc).is_none());
    marked
        .chain(retrying)
        .filter(|(t, _, _)| CATCH_UP.contains(t))
        .map(|(_, doc, cause)| format!("{doc} ({})", cause.text))
        .collect()
}

pub fn refused_docs(exec: &Executor) -> Vec<String> {
    exec.tokens()
        .subjects(REFUSED)
        .into_iter()
        .map(|d| d.to_string())
        .collect()
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use holon_net::exec::EffectRequest;
    use holon_net::exec::EffectResult;
    use holon_net::exec::OccurrenceId;
    use holon_net::exec::Route;
    use holon_net::exec::Settled;

    use super::*;

    const DOC: &str = "doc:a";

    /// The executor with the effects each call quiesced into queued, as
    /// `holon_net_shell::Shell` queues them: [`one`] hands back every effect
    /// the net asked for since the last step.
    struct Net {
        exec: Executor,
        pending: Vec<EffectRequest>,
        now: Duration,
    }

    impl std::ops::Deref for Net {
        type Target = Executor;

        fn deref(&self) -> &Executor {
            &self.exec
        }
    }

    impl Net {
        fn write(&mut self, place: &str, subject: &str, content: Content) {
            let quiesced = self
                .exec
                .write(place, subject, content, self.now)
                .expect("the net terminates");
            self.pending.extend(quiesced.requests);
        }

        fn complete(
            &mut self,
            attempt: holon_net::exec::AttemptId,
            result: EffectResult,
            at: Duration,
        ) -> Result<(), holon_net::exec::ExecError> {
            self.now = at;
            let quiesced = self.exec.complete(attempt, result, at)?;
            self.pending.extend(quiesced.requests);
            Ok(())
        }
    }

    fn seeded() -> Net {
        seeded_with(CATCH_UP_BACKOFF)
    }

    fn seeded_with(backoff: Duration) -> Net {
        let mut net = Net {
            exec: Executor::new(net_with_backoff(backoff)).expect("the write-back net loads"),
            pending: Vec::new(),
            now: Duration::ZERO,
        };
        net.write(ON_DISK, DOC, content([("hash", "h1")]));
        net.write(BASE, DOC, content([("hash", "h1"), ("authority", "a1")]));
        net.write(AUTHORITY, DOC, content([("hash", "a1")]));
        net
    }

    fn one(net: &mut Net, at: u64) -> Vec<EffectRequest> {
        net.now = Duration::from_millis(at);
        let new = net.exec.step(net.now).expect("the net terminates");
        let mut requests = std::mem::take(&mut net.pending);
        requests.extend(new);
        requests
    }

    #[test]
    fn an_in_sync_file_fires_nothing() {
        let mut exec = seeded();
        assert!(one(&mut exec, 0).is_empty());
        assert!(unsettled(&exec).is_empty());
    }

    /// Q3.a: the write lands, then a user edit reaches the store before the
    /// record. The base fact commits; the firing settles over changed inputs
    /// and the newer authority keeps the file Behind, so nothing is lost.
    #[test]
    fn an_edit_between_the_write_and_the_record_is_applied_over_changed_inputs() {
        let mut exec = seeded();
        exec.write(AUTHORITY, DOC, content([("hash", "a2")]));
        let reqs = one(&mut exec, 0);
        assert_eq!(reqs.len(), 1);
        assert_eq!(&*reqs[0].transition, CATCH_UP_WRITE);
        exec.write(AUTHORITY, DOC, content([("hash", "a3")]));
        let doc = Subject::new(DOC);
        exec.complete(
            reqs[0].attempt,
            EffectResult::Done(vec![output(
                BASE,
                &doc,
                [("hash", "h2"), ("authority", "a2")],
            )]),
            Duration::from_millis(1),
        )
        .unwrap();
        assert!(matches!(
            exec.settled(&reqs[0].occurrence).unwrap(),
            Some(Settled::OverChangedInputs { .. })
        ));
        assert_eq!(token_field(&exec, BASE, DOC, "hash").as_deref(), Some("h2"));
        assert!(is_behind(&exec, DOC));
        assert_eq!(one(&mut exec, 2).len(), 1, "the newer edit is written next");
    }

    /// Q3.a: the store's write of the record's own result reaches the net as
    /// an `Authority` write with the hash the base already holds. It is no
    /// change, so it fires nothing.
    #[test]
    fn the_records_own_row_write_is_not_a_foreign_change() {
        let mut exec = seeded();
        exec.write(AUTHORITY, DOC, content([("hash", "a2")]));
        let reqs = one(&mut exec, 0);
        let doc = Subject::new(DOC);
        exec.complete(
            reqs[0].attempt,
            EffectResult::Done(vec![
                output(BASE, &doc, [("hash", "h2"), ("authority", "a2")]),
                output(ON_DISK, &doc, [("hash", "h2")]),
            ]),
            Duration::from_millis(1),
        )
        .unwrap();
        assert!(!is_behind(&exec, DOC));
        let version = exec.tokens().version(AUTHORITY, DOC);
        exec.write(AUTHORITY, DOC, content([("hash", "a2")]));
        assert_eq!(exec.tokens().version(AUTHORITY, DOC), version);
        assert!(one(&mut exec, 2).is_empty());
    }

    #[test]
    fn a_refused_file_waits_for_new_content_and_a_stale_disk_change_only_rereads() {
        let mut exec = seeded();
        let doc = Subject::new(DOC);
        exec.write(REFUSED, DOC, content([("seen", "h1"), ("authority", "a1")]));
        exec.write(AUTHORITY, DOC, content([("hash", "a2")]));
        assert!(
            one(&mut exec, 0).is_empty(),
            "the catch-up is inhibited by Refused"
        );
        exec.write(
            DISK_CHANGED,
            DOC,
            content([(GENERATION, "1"), (ASKED_BY, OUTSIDE)]),
        );
        let reqs = one(&mut exec, 1);
        assert_eq!(&*reqs[0].transition, READ_DISK);
        exec.complete(
            reqs[0].attempt,
            EffectResult::Done(vec![output(ON_DISK, &doc, [("hash", "h1")])]),
            Duration::from_millis(2),
        )
        .unwrap();
        assert!(
            one(&mut exec, 3).is_empty(),
            "the same content fires nothing"
        );
        exec.write(ON_DISK, DOC, content([("hash", "h3")]));
        let reqs = one(&mut exec, 4);
        assert!(refused_docs(&exec).is_empty(), "Resume consumed Refused");
        assert_eq!(&*reqs[0].transition, CATCH_UP_INGEST);
    }

    /// An example, not a PBT: the shared generation writer never repeats a
    /// generation, so no generator draws the same report twice.
    #[test]
    fn a_disk_change_is_new_input_once_per_generation() {
        let mut exec = seeded();
        let mut generations = DiskGenerations::default();
        let first = generations.changed(DOC, OUTSIDE);
        exec.write(DISK_CHANGED, DOC, first.clone());
        let reqs = one(&mut exec, 0);
        assert_eq!(&*reqs[0].transition, READ_DISK);
        exec.complete(
            reqs[0].attempt,
            EffectResult::Failed(holon_net::exec::Cause::definite("unreadable")),
            Duration::from_millis(1),
        )
        .unwrap();
        exec.write(DISK_CHANGED, DOC, first);
        assert!(
            one(&mut exec, 2).is_empty(),
            "the same report is no new input"
        );
        assert_eq!(converged(&exec, DOC), Err(NotConverged::ReadFailed));
        exec.write(DISK_CHANGED, DOC, generations.changed(DOC, OUTSIDE));
        let reqs = one(&mut exec, 3);
        let fired: Vec<_> = reqs.iter().map(|r| &*r.transition).collect();
        assert_eq!(fired, [READ_DISK], "a new generation is read again");
    }

    #[test]
    fn a_write_the_disk_refuses_retries_after_the_backoff() {
        let mut exec = seeded();
        exec.write(AUTHORITY, DOC, content([("hash", "a2")]));
        let reqs = one(&mut exec, 0);
        exec.complete(
            reqs[0].attempt,
            EffectResult::Failed(holon_net::exec::Cause::retryable("disk full")),
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(
            failed_writebacks(&exec),
            vec!["doc:a (disk full)".to_string()]
        );
        assert!(one(&mut exec, 50).is_empty(), "no retry before the backoff");
        assert_eq!(unsettled(&exec), vec![DOC.to_string()]);
        let backoff = CATCH_UP_BACKOFF.as_millis() as u64;
        let retry = one(&mut exec, 1 + backoff);
        assert_eq!(retry.len(), 1);
        assert_eq!(&*retry[0].transition, CATCH_UP_WRITE);
    }

    /// A shutdown that reads the failed list while a retry runs still finds
    /// the document whose write has not landed.
    #[test]
    fn a_write_whose_retry_is_running_is_still_named_failed() {
        let mut exec = seeded();
        exec.write(AUTHORITY, DOC, content([("hash", "a2")]));
        let reqs = one(&mut exec, 0);
        exec.complete(
            reqs[0].attempt,
            EffectResult::Failed(holon_net::exec::Cause::retryable("disk full")),
            Duration::from_millis(1),
        )
        .unwrap();
        let retry = one(&mut exec, 1 + CATCH_UP_BACKOFF.as_millis() as u64);
        assert_eq!(retry.len(), 1, "the retry is running");
        assert_eq!(
            failed_writebacks(&exec),
            vec!["doc:a (disk full)".to_string()]
        );
    }

    /// An ingest that failed on a long backoff, as each test below starts.
    fn failed_ingest() -> Net {
        let mut exec = seeded_with(Duration::from_secs(60));
        exec.write(ON_DISK, DOC, content([("hash", "h2")]));
        let reqs = one(&mut exec, 0);
        assert_eq!(&*reqs[0].transition, CATCH_UP_INGEST);
        exec.complete(
            reqs[0].attempt,
            EffectResult::Failed(holon_net::exec::Cause::retryable("store busy")),
            Duration::from_millis(1),
        )
        .unwrap();
        exec
    }

    /// Q6.a: new file content starts from zero tries, so it does not wait
    /// for the backoff of an ingest that failed on older content.
    #[test]
    fn new_file_content_is_ingested_before_the_backoff_of_a_failed_ingest_ends() {
        let mut exec = failed_ingest();
        exec.write(ON_DISK, DOC, content([("hash", "h3")]));
        let reqs = one(&mut exec, 2);
        assert_eq!(reqs.len(), 1, "the new file content fires at once");
        assert_eq!(&*reqs[0].transition, CATCH_UP_INGEST);
        assert_eq!(field(&reqs[0].input, "disk"), "h3");
    }

    #[test]
    fn the_same_file_content_waits_for_the_backoff_of_its_failed_ingest() {
        let mut exec = failed_ingest();
        exec.write(AUTHORITY, DOC, content([("hash", "a1")]));
        assert!(
            one(&mut exec, 59_000).is_empty(),
            "no retry before the backoff"
        );
        let retry = one(&mut exec, 60_001);
        assert_eq!(retry.len(), 1, "the retry fires when the backoff ends");
        assert_eq!(field(&retry[0].input, "disk"), "h2");
    }

    /// A write the disk does not take keeps its retry pending; a new file
    /// content is ingested at once, not after the write's backoff.
    #[test]
    fn a_pending_write_retry_does_not_hold_back_the_ingest_of_new_file_content() {
        let mut exec = seeded();
        exec.write(AUTHORITY, DOC, content([("hash", "a2")]));
        let reqs = one(&mut exec, 0);
        assert_eq!(&*reqs[0].transition, CATCH_UP_WRITE);
        exec.complete(
            reqs[0].attempt,
            EffectResult::Failed(holon_net::exec::Cause::retryable("disk full")),
            Duration::from_millis(1),
        )
        .unwrap();
        exec.write(ON_DISK, DOC, content([("hash", "h2")]));
        let reqs = one(&mut exec, 2);
        assert_eq!(reqs.len(), 1, "the new file content fires at once");
        assert_eq!(&*reqs[0].transition, CATCH_UP_INGEST);
    }

    /// 322/E3.b: a disk read replaces the `OnDisk` token, which the net
    /// declares a register. Declared `Single` instead, the fact refuses as a
    /// blind put and every disk read of changed content panics.
    #[test]
    fn a_read_disk_whose_hash_differs_rewrites_on_disk() {
        let mut exec = seeded();
        let doc = Subject::new(DOC);
        exec.write(
            DISK_CHANGED,
            DOC,
            content([(GENERATION, "1"), (ASKED_BY, OUTSIDE)]),
        );
        let reqs = one(&mut exec, 0);
        assert_eq!(&*reqs[0].transition, READ_DISK);
        exec.complete(
            reqs[0].attempt,
            EffectResult::Done(vec![output(ON_DISK, &doc, [("hash", "h2")])]),
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(
            token_field(&exec, ON_DISK, DOC, "hash").as_deref(),
            Some("h2"),
            "the new disk content replaces the one ReadDisk read"
        );
        assert!(is_behind(&exec, DOC), "the file moved away from the base");
    }

    /// 322/E3.b: the manual remedy rewrites `Base`, a register. Declared
    /// `Single` instead, the remedy panics on its own base fact and the
    /// user's repair action is dead.
    #[test]
    fn the_rewrite_from_store_remedy_rewrites_an_occupied_base() {
        let mut exec = seeded();
        let doc = Subject::new(DOC);
        exec.write(REFUSED, DOC, content([("seen", "h1"), ("authority", "a1")]));
        let quiesced = exec
            .exec
            .fire(
                REWRITE_FROM_STORE,
                DOC,
                OccurrenceId::caller("rewrite:doc:a:0"),
                Content::new(),
                Duration::from_millis(1),
            )
            .expect("the remedy is enabled for a refused file");
        let reqs = quiesced.requests;
        assert_eq!(&*reqs[0].transition, REWRITE_FROM_STORE);
        exec.complete(
            reqs[0].attempt,
            EffectResult::Done(vec![
                output(BASE, &doc, [("hash", "h2"), ("authority", "a1")]),
                output(ON_DISK, &doc, [("hash", "h2")]),
            ]),
            Duration::from_millis(2),
        )
        .unwrap();
        assert_eq!(
            token_field(&exec, BASE, DOC, "hash").as_deref(),
            Some("h2"),
            "the store's render replaces the base the remedy read"
        );
        assert!(
            refused_docs(&exec).is_empty(),
            "the remedy consumed Refused"
        );
        assert!(!is_behind(&exec, DOC));
    }

    /// 322/E3.c: `ReadDisk` reads `OnDisk`, so its fact is a compare-and-set
    /// against the token it read. While the effect is in flight the file
    /// vanishes and `forget_file_state` writes `OnDisk{hash: absent}`; the
    /// newer token wins, the fact is withheld and the occurrence settles
    /// `OverChangedInputs`, so `CatchUpWrite` does not rewrite a file the user
    /// deleted.
    #[test]
    fn a_read_disk_fact_loses_to_the_absent_token_written_while_it_ran() {
        let mut exec = seeded();
        let doc = Subject::new(DOC);
        exec.write(
            DISK_CHANGED,
            DOC,
            content([(GENERATION, "1"), (ASKED_BY, OUTSIDE)]),
        );
        let reqs = one(&mut exec, 0);
        assert_eq!(&*reqs[0].transition, READ_DISK);
        exec.write(ON_DISK, DOC, content([("hash", ABSENT)]));
        assert_eq!(
            token_field(&exec, ON_DISK, DOC, "hash").as_deref(),
            Some(ABSENT),
            "the vanished file is the incumbent token"
        );
        exec.complete(
            reqs[0].attempt,
            EffectResult::Done(vec![output(ON_DISK, &doc, [("hash", "h2")])]),
            Duration::from_millis(1),
        )
        .unwrap();
        assert_eq!(
            token_field(&exec, ON_DISK, DOC, "hash").as_deref(),
            Some(ABSENT),
            "a fact must not drop the token written while its effect was in \
             flight"
        );
        let settled = exec
            .settled(&reqs[0].occurrence)
            .expect("the occurrence is known");
        let Some(Settled::OverChangedInputs { routes, .. }) = &settled else {
            panic!("the withheld fact is not disclosed: {settled:?}");
        };
        assert_eq!(
            routes
                .iter()
                .map(|r| (r.place.as_str().to_string(), r.route.clone()))
                .collect::<Vec<_>>(),
            vec![(ON_DISK.to_string(), Route::Withheld)],
            "the withheld fact is the disclosed route of the occurrence"
        );
        assert!(
            unsettled(&exec).iter().any(|i| i == DOC),
            "the document is unsettled, so the net reconciles the deletion"
        );
    }

    /// 322/E3.c: a withheld fact is never lost. The agent writes the file
    /// while `CatchUpWrite` runs, so the ingest runs beside it: each leg's
    /// fact loses its compare-and-set to the row the other leg moved, and
    /// the level-triggered `Behind` fires `CatchUp` again until the file and
    /// the store hold the agent's text.
    #[test]
    fn a_withheld_fact_re_fires_catch_up_until_the_agent_text_settles() {
        let mut exec = seeded();
        let doc = Subject::new(DOC);
        let withheld = |exec: &Net, req: &EffectRequest| {
            let settled = exec
                .settled(&req.occurrence)
                .expect("the occurrence is known");
            let Some(Settled::OverChangedInputs { routes, .. }) = &settled else {
                panic!(
                    "{} settled without a withheld fact: {settled:?}",
                    req.transition
                );
            };
            routes
                .iter()
                .filter(|r| r.route == Route::Withheld)
                .map(|r| r.place.as_str().to_string())
                .collect::<Vec<_>>()
        };

        exec.write(AUTHORITY, DOC, content([("hash", "a2")]));
        let write = one(&mut exec, 0);
        assert_eq!(&*write[0].transition, CATCH_UP_WRITE);
        exec.write(
            DISK_CHANGED,
            DOC,
            content([(GENERATION, "1"), (ASKED_BY, OUTSIDE)]),
        );
        let read = one(&mut exec, 1);
        assert_eq!(&*read[0].transition, READ_DISK);
        exec.complete(
            read[0].attempt,
            EffectResult::Done(vec![output(ON_DISK, &doc, [("hash", "agent")])]),
            Duration::from_millis(2),
        )
        .unwrap();
        let ingest = one(&mut exec, 3);
        assert_eq!(&*ingest[0].transition, CATCH_UP_INGEST);

        exec.complete(
            write[0].attempt,
            EffectResult::Done(vec![
                output(BASE, &doc, [("hash", "h2"), ("authority", "a2")]),
                output(ON_DISK, &doc, [("hash", "h2")]),
            ]),
            Duration::from_millis(4),
        )
        .unwrap();
        assert_eq!(withheld(&exec, &write[0]), vec![ON_DISK.to_string()]);
        exec.complete(
            ingest[0].attempt,
            EffectResult::Done(vec![
                output(BASE, &doc, [("hash", "agent"), ("authority", INGESTED)]),
                output(ON_DISK, &doc, [("hash", "agent")]),
            ]),
            Duration::from_millis(5),
        )
        .unwrap();
        assert_eq!(withheld(&exec, &ingest[0]), vec![BASE.to_string()]);
        assert_eq!(
            token_field(&exec, ON_DISK, DOC, "hash").as_deref(),
            Some("agent"),
            "the agent's file content survives the write-back's fact"
        );

        let refire = one(&mut exec, 6);
        assert_eq!(
            refire.iter().map(|r| &*r.transition).collect::<Vec<_>>(),
            vec![CATCH_UP_INGEST],
            "the withheld base fact leaves the file Behind, so CatchUp fires again"
        );
        exec.complete(
            refire[0].attempt,
            EffectResult::Done(vec![
                output(BASE, &doc, [("hash", "agent"), ("authority", INGESTED)]),
                output(ON_DISK, &doc, [("hash", "agent")]),
            ]),
            Duration::from_millis(7),
        )
        .unwrap();
        exec.write(AUTHORITY, DOC, content([("hash", "a3")]));
        let confirm = one(&mut exec, 8);
        assert_eq!(&*confirm[0].transition, CATCH_UP_WRITE);
        exec.complete(
            confirm[0].attempt,
            EffectResult::Done(vec![
                output(BASE, &doc, [("hash", "agent"), ("authority", "a3")]),
                output(ON_DISK, &doc, [("hash", "agent")]),
            ]),
            Duration::from_millis(9),
        )
        .unwrap();

        assert!(one(&mut exec, 10).is_empty());
        assert!(unsettled(&exec).is_empty(), "the document is settled");
        assert!(!is_behind(&exec, DOC));
        assert_eq!(
            token_field(&exec, BASE, DOC, "hash").as_deref(),
            Some("agent"),
            "the base holds the agent's text"
        );
    }

    mod stop {
        use std::collections::BTreeMap;

        use holon_net::exec::Cause;
        use proptest::prelude::*;

        use super::*;

        pub(super) const DOCS: [&str; 2] = ["doc:a", "doc:b"];
        /// The idle check of the slug recheck: no recheck without a new input
        /// of the slug check, and at most one per input change.
        const RECHECK_IDLE: &str = "a slug refusal is rechecked only after an input of the \
                                    slug check changes, once per change";
        /// A recheck ingests the file like a catch-up, so the two never run
        /// side by side on one document.
        const RECHECK_ALONE: &str = "a catch-up and a slug recheck of one document never start \
                                     while the other is in flight";

        #[derive(Debug, Clone, Copy)]
        pub(super) enum Outcome {
            Done,
            /// The ingested text is the store's render, so nothing is owed and
            /// the base keeps its authority; any other effect lands as
            /// [`Outcome::Done`].
            NothingOwed,
            /// The ingest takes no part of the file's new text and keeps the
            /// base text, as for the text of another page; any other effect
            /// lands as [`Outcome::Done`].
            TookNothing,
            /// The adapter refuses the bytes an ingest read; any other effect
            /// lands as [`Outcome::Done`].
            Refused,
            /// Another file declares a block slug of the bytes an ingest or a
            /// recheck read; any other effect lands as [`Outcome::Done`].
            SlugRefused,
            Retryable,
            Definite,
        }

        #[derive(Debug, Clone)]
        pub(super) enum Step {
            StoreMoves(usize),
            DiskMoves(usize),
            /// The file goes back to the text of its base.
            DiskReverts(usize),
            /// Completes the outstanding effect at this index modulo their
            /// count.
            Complete(usize, Outcome),
            Advance(u64),
            /// The store goes back to the authority of its base.
            StoreReverts(usize),
            /// The file changes and the watcher reports it; the net reads it.
            FileChanges(usize),
            /// A document's home moves, a page file is written or a file's
            /// declared slugs change: every slug refusal is decided again.
            SlugInputsChange,
        }

        pub(super) fn step() -> impl Strategy<Value = Step> {
            let outcome = prop_oneof![
                Just(Outcome::Done),
                Just(Outcome::NothingOwed),
                Just(Outcome::TookNothing),
                Just(Outcome::Refused),
                Just(Outcome::SlugRefused),
                Just(Outcome::Retryable),
                Just(Outcome::Definite)
            ];
            prop_oneof![
                1 => (0..DOCS.len()).prop_map(Step::StoreMoves),
                1 => (0..DOCS.len()).prop_map(Step::DiskMoves),
                1 => (0..DOCS.len()).prop_map(Step::DiskReverts),
                3 => (any::<usize>(), outcome).prop_map(|(i, o)| Step::Complete(i, o)),
                2 => (1u64..250).prop_map(Step::Advance),
                1 => (0..DOCS.len()).prop_map(Step::StoreReverts),
                1 => (0..DOCS.len()).prop_map(Step::FileChanges),
                1 => Just(Step::SlugInputsChange),
            ]
        }

        /// What the test itself saw of each document's catch-up, apart from
        /// the net's own reads.
        #[derive(Debug, Default)]
        struct Seen {
            /// An ingest attempt failed and no ingest landed since.
            ingest_failed: bool,
            /// The last write attempt failed retryably and no write ran since.
            write_retry_pending: bool,
            /// The failed tries of the disk read of the last reported change;
            /// at [`CATCH_UP_ATTEMPTS`] its `DiskChanged` stays and inhibits
            /// every catch-up until the file changes again.
            read_failures: u32,
            /// The generation of the last reported change.
            reported: String,
        }

        struct Model {
            net: Net,
            outstanding: Vec<EffectRequest>,
            seen: BTreeMap<&'static str, Seen>,
            generations: DiskGenerations,
            counter: u32,
            /// An input of the slug check changed, or a recheck failed, since
            /// the last recheck the net asked for.
            slug_input_pending: BTreeMap<&'static str, bool>,
            /// The input of the last recheck that failed for good: a recheck
            /// over any other input may run once.
            failed_recheck: BTreeMap<&'static str, Content>,
            /// Every recheck the net asked for.
            rechecks: usize,
            /// The rechecks the net asked for with no such change.
            idle_rechecks: Vec<String>,
            /// The catch-ups the net asked for beside a running recheck.
            beside_rechecks: Vec<String>,
        }

        impl Model {
            fn new() -> Self {
                let mut net = Net {
                    exec: Executor::new(net()).expect("the write-back net loads"),
                    pending: Vec::new(),
                    now: Duration::ZERO,
                };
                for doc in DOCS {
                    net.write(ON_DISK, doc, content([("hash", "h0")]));
                    net.write(BASE, doc, content([("hash", "h0"), ("authority", "a0")]));
                    net.write(AUTHORITY, doc, content([("hash", "a0")]));
                }
                Self {
                    net,
                    outstanding: Vec::new(),
                    seen: DOCS.iter().map(|d| (*d, Seen::default())).collect(),
                    generations: DiskGenerations::default(),
                    counter: 0,
                    slug_input_pending: BTreeMap::new(),
                    failed_recheck: BTreeMap::new(),
                    rechecks: 0,
                    idle_rechecks: Vec::new(),
                    beside_rechecks: Vec::new(),
                }
            }

            fn fresh(&mut self, prefix: &str) -> String {
                self.counter += 1;
                format!("{prefix}{}", self.counter)
            }

            fn collect(&mut self, requests: Vec<EffectRequest>) {
                for req in requests.iter().filter(|r| &*r.transition == RECHECK_SLUG) {
                    self.rechecks += 1;
                    let doc = DOCS[doc_index(req)];
                    let read_changed = self
                        .failed_recheck
                        .remove(doc)
                        .is_some_and(|failed| failed != req.input);
                    let pending = self.slug_input_pending.entry(doc).or_default();
                    if !std::mem::take(pending) && !read_changed {
                        self.idle_rechecks.push(format!(
                            "{} {:?}",
                            req.subject.as_str(),
                            req.input
                        ));
                    }
                }
                self.outstanding.extend(requests.iter().cloned());
                for req in &requests {
                    let doc = req.subject.as_str();
                    let beside = if &*req.transition == RECHECK_SLUG {
                        CATCH_UP.iter().any(|t| self.running(t, doc))
                    } else {
                        CATCH_UP.contains(&&*req.transition) && self.running(RECHECK_SLUG, doc)
                    };
                    if beside {
                        self.beside_rechecks.push(format!(
                            "{} {}",
                            req.transition,
                            req.subject.as_str()
                        ));
                    }
                }
            }

            fn running(&self, transition: &str, doc: &str) -> bool {
                self.outstanding
                    .iter()
                    .any(|r| &*r.transition == transition && r.subject.as_str() == doc)
            }

            fn apply(&mut self, step: &Step) {
                let at = self.net.now.as_millis() as u64;
                match *step {
                    Step::StoreMoves(d) => {
                        let hash = self.fresh("a");
                        self.net
                            .write(AUTHORITY, DOCS[d], content([("hash", &hash)]));
                    }
                    Step::DiskReverts(d) => {
                        let base = token_field(&self.net, BASE, DOCS[d], "hash")
                            .expect("every document has a base");
                        self.net.write(ON_DISK, DOCS[d], content([("hash", &base)]));
                    }
                    Step::DiskMoves(d) => {
                        let hash = self.fresh("h");
                        self.net.write(ON_DISK, DOCS[d], content([("hash", &hash)]));
                    }
                    Step::StoreReverts(d) => {
                        let base = token_field(&self.net, BASE, DOCS[d], "authority")
                            .expect("every document has a base");
                        self.net
                            .write(AUTHORITY, DOCS[d], content([("hash", &base)]));
                    }
                    Step::FileChanges(d) => {
                        let change = self.generations.changed(DOCS[d], OUTSIDE);
                        let seen = self.seen.get_mut(DOCS[d]).unwrap();
                        seen.read_failures = 0;
                        seen.reported = field(&change, GENERATION).to_string();
                        self.net.write(DISK_CHANGED, DOCS[d], change);
                    }
                    Step::SlugInputsChange => {
                        for doc in self.net.tokens().subjects(SLUG_REFUSED) {
                            let doc = DOCS[DOCS.iter().position(|d| *d == doc.as_str()).unwrap()];
                            self.slug_input_pending.insert(doc, true);
                            self.net.write(SLUG_INPUT_CHANGED, doc, content([]));
                        }
                    }
                    Step::Complete(i, outcome) => {
                        if self.outstanding.is_empty() {
                            return;
                        }
                        let req = self.outstanding.remove(i % self.outstanding.len());
                        let doc = DOCS[doc_index(&req)];
                        let subject = Subject::new(doc);
                        let read = self.fresh("h");
                        let seen = self.seen.get_mut(doc).unwrap();
                        // A read of an older generation leaves the newer one
                        // unread.
                        if &*req.transition == READ_DISK
                            && field(&req.input, GENERATION) == seen.reported
                        {
                            seen.read_failures = match outcome {
                                Outcome::Done
                                | Outcome::NothingOwed
                                | Outcome::TookNothing
                                | Outcome::Refused
                                | Outcome::SlugRefused => 0,
                                Outcome::Retryable => seen.read_failures + 1,
                                Outcome::Definite => CATCH_UP_ATTEMPTS,
                            };
                        }
                        let result = match (outcome, &*req.transition) {
                            (
                                Outcome::Done | Outcome::NothingOwed | Outcome::TookNothing,
                                CATCH_UP_INGEST | RECHECK_SLUG,
                            ) => {
                                seen.ingest_failed = false;
                                let disk = field(&req.input, "disk");
                                let authority = match outcome {
                                    Outcome::NothingOwed
                                        if field(&req.input, "base_authority") != REFUSED_READ =>
                                    {
                                        field(&req.input, "base_authority")
                                    }
                                    _ => INGESTED,
                                };
                                EffectResult::Done(vec![
                                    output(
                                        BASE,
                                        &subject,
                                        [("hash", disk), ("authority", authority)],
                                    ),
                                    output(ON_DISK, &subject, [("hash", disk)]),
                                ])
                            }
                            (Outcome::SlugRefused, CATCH_UP_INGEST | RECHECK_SLUG) => {
                                seen.ingest_failed = false;
                                let disk = field(&req.input, "disk");
                                EffectResult::Done(vec![
                                    output(
                                        BASE,
                                        &subject,
                                        [("hash", disk), ("authority", REFUSED_READ)],
                                    ),
                                    output(SLUG_REFUSED, &subject, [("seen", disk)]),
                                ])
                            }
                            (Outcome::Refused, CATCH_UP_INGEST | RECHECK_SLUG) => {
                                seen.ingest_failed = false;
                                let disk = field(&req.input, "disk");
                                EffectResult::Done(vec![output(
                                    BASE,
                                    &subject,
                                    [("hash", disk), ("authority", REFUSED_READ)],
                                )])
                            }
                            (
                                Outcome::Done
                                | Outcome::NothingOwed
                                | Outcome::TookNothing
                                | Outcome::Refused
                                | Outcome::SlugRefused,
                                CATCH_UP_WRITE,
                            ) => {
                                seen.write_retry_pending = false;
                                let hash = format!("w-{}", field(&req.input, "authority"));
                                EffectResult::Done(vec![
                                    output(
                                        BASE,
                                        &subject,
                                        [
                                            ("hash", &hash),
                                            ("authority", field(&req.input, "authority")),
                                        ],
                                    ),
                                    output(ON_DISK, &subject, [("hash", &hash)]),
                                ])
                            }
                            (Outcome::Retryable | Outcome::Definite, t) => {
                                // A retry over the same input follows a
                                // retryable failure only (FailedOnThisInput).
                                if t == RECHECK_SLUG {
                                    match outcome {
                                        Outcome::Retryable => {
                                            self.slug_input_pending.insert(doc, true);
                                        }
                                        _ => {
                                            self.failed_recheck.insert(doc, req.input.clone());
                                        }
                                    }
                                }
                                if t == CATCH_UP_INGEST {
                                    seen.ingest_failed = true;
                                } else if t == CATCH_UP_WRITE {
                                    seen.write_retry_pending =
                                        matches!(outcome, Outcome::Retryable);
                                }
                                EffectResult::Failed(match outcome {
                                    Outcome::Retryable => Cause::retryable("disk busy"),
                                    _ => Cause::definite("no such document"),
                                })
                            }
                            (
                                Outcome::Done
                                | Outcome::NothingOwed
                                | Outcome::TookNothing
                                | Outcome::Refused
                                | Outcome::SlugRefused,
                                READ_DISK,
                            ) => {
                                let mut outputs =
                                    vec![output(ON_DISK, &subject, [("hash", &read)])];
                                // As the shell's disk read: new bytes of a
                                // refused file are an input of its slug check.
                                if token_field(&self.net, SLUG_REFUSED, doc, "seen")
                                    .is_some_and(|seen| seen != read)
                                {
                                    self.slug_input_pending.insert(doc, true);
                                    outputs.push(output(SLUG_INPUT_CHANGED, &subject, []));
                                }
                                EffectResult::Done(outputs)
                            }
                            (_, other) => panic!("the generator fires no {other}"),
                        };
                        self.net
                            .complete(req.attempt, result, Duration::from_millis(at + 1))
                            .expect("the attempt is outstanding");
                    }
                    Step::Advance(ms) => {
                        let requests = one(&mut self.net, at + ms);
                        self.collect(requests);
                        return;
                    }
                }
                let now = self.net.now.as_millis() as u64;
                let requests = one(&mut self.net, now);
                self.collect(requests);
            }

            fn check(&self) -> Result<(), TestCaseError> {
                prop_assert!(
                    self.idle_rechecks.is_empty(),
                    "{RECHECK_IDLE}: {:?}",
                    self.idle_rechecks
                );
                prop_assert!(
                    self.beside_rechecks.is_empty(),
                    "{RECHECK_ALONE}: {:?}",
                    self.beside_rechecks
                );
                running_catch_ups_stay_unsettled(&self.net)?;
                let unsettled = unsettled(&self.net);
                let stop = stop_waits_for(&self.net);
                let failed = failed_writebacks(&self.net);
                for doc in DOCS {
                    let seen = &self.seen[doc];
                    let ingest_failed = seen.ingest_failed;
                    let ingest_running = self.running(CATCH_UP_INGEST, doc);
                    let write_running = self.running(CATCH_UP_WRITE, doc);
                    // A write retry re-checks its guard when it comes due: the
                    // disk at its base, which is no refused read, and the store
                    // away from the base's authority.
                    let read = |place, field| token_field(&self.net, place, doc, field);
                    let write_can_land = write_running
                        || (seen.write_retry_pending
                            && seen.read_failures < CATCH_UP_ATTEMPTS
                            && read(ON_DISK, "hash") == read(BASE, "hash")
                            && read(AUTHORITY, "hash") != read(BASE, "authority")
                            && read(BASE, "authority").as_deref() != Some(REFUSED_READ));
                    let owed = unsettled.iter().any(|d| d == doc);
                    let waited = stop.iter().any(|d| d == doc);
                    prop_assert!(!waited || owed, "{doc}: the stop waits only for owed work");
                    if owed && (write_can_land || !ingest_failed) {
                        prop_assert!(
                            waited,
                            "{doc}: a catch-up that can still land holds the stop ({seen:?}, \
                             net: {})",
                            self.net_state(doc)
                        );
                    }
                    if owed && !waited {
                        prop_assert!(
                            failed.iter().any(|f| f.starts_with(&format!("{doc} ("))),
                            "{doc}: a document the stop leaves behind is named failed: {failed:?}"
                        );
                    }
                    // A running attempt may still land, so the stop may wait
                    // one attempt; a pending write retry may hold it until the
                    // retry comes due.
                    if ingest_failed
                        && !write_running
                        && !seen.write_retry_pending
                        && !ingest_running
                        && !self.running(READ_DISK, doc)
                        && self.net.tokens().token(DISK_CHANGED, doc).is_none()
                    {
                        prop_assert!(
                            !waited,
                            "{doc}: between attempts, a failed ingest holds no stop ({})",
                            self.net_state(doc)
                        );
                    }
                }
                Ok(())
            }
        }

        impl Model {
            fn net_state(&self, doc: &str) -> String {
                let retrying: Vec<_> = self
                    .net
                    .retrying()
                    .filter(|(_, d, _)| d.as_str() == doc)
                    .map(|(t, _, c)| format!("{t}: {}", c.text))
                    .collect();
                format!(
                    "ingest {:?}, write {:?}, retrying {retrying:?}",
                    why_not(&self.net, CATCH_UP_INGEST, doc),
                    why_not(&self.net, CATCH_UP_WRITE, doc)
                )
            }
        }

        fn doc_index(req: &EffectRequest) -> usize {
            DOCS.iter()
                .position(|d| *d == req.subject.as_str())
                .unwrap_or_else(|| panic!("the generator owns no {}", req.subject.as_str()))
        }

        fn run(steps: &[Step]) -> Result<(), TestCaseError> {
            let mut model = Model::new();
            model.check()?;
            for step in steps {
                model.apply(step);
                model.check()?;
            }
            Ok(())
        }

        /// The stop waits for every write that can still land and for every
        /// ingest with no failure on record; between attempts it waits for
        /// no failed ingest, and what it leaves behind is named failed.
        #[test]
        fn the_stop_waits_for_what_can_still_land() {
            use Outcome::*;
            use Step::*;
            let fixed = [
                // A disk read runs while the ingest of the file waits for its
                // retry.
                vec![DiskMoves(1), Complete(0, Retryable), FileChanges(1)],
                // A change reported again while its read waits for a retry.
                vec![
                    FileChanges(0),
                    Complete(0, Retryable),
                    Advance(12),
                    FileChanges(0),
                    Advance(88),
                ],
                // A change reported while its read runs, then that read fails
                // for good.
                vec![FileChanges(0), FileChanges(0), Complete(0, Definite)],
                // A write retry is due over a file back at its base after its
                // ingest failed.
                vec![
                    StoreMoves(0),
                    DiskMoves(0),
                    Complete(1, Retryable),
                    DiskReverts(0),
                    Complete(0, Retryable),
                ],
                // A store edit after a failed ingest starts a fresh attempt.
                vec![DiskMoves(0), Complete(0, Retryable), StoreMoves(0)],
                // A store edit while the retry runs keeps the failed run.
                vec![
                    DiskMoves(0),
                    Complete(0, Retryable),
                    StoreMoves(1),
                    Advance(99),
                    Complete(0, Done),
                    StoreMoves(0),
                    StoreMoves(0),
                ],
                // A write and an ingest that run side by side both fail.
                vec![
                    StoreMoves(0),
                    DiskMoves(0),
                    Complete(0, Retryable),
                    Advance(99),
                    Complete(0, Retryable),
                ],
                // A write retry is due over a file whose ingest failed.
                vec![
                    DiskMoves(0),
                    Complete(0, Done),
                    Complete(0, Retryable),
                    DiskMoves(0),
                    Complete(0, Retryable),
                ],
                // A write retry is due over a file whose ingest failed for
                // good.
                vec![
                    StoreMoves(0),
                    StoreMoves(0),
                    StoreMoves(1),
                    DiskMoves(0),
                    Complete(18388249744759922208, Retryable),
                    Complete(3439441474208776445, Definite),
                ],
                // New file content while a failed ingest's retry runs.
                vec![
                    DiskMoves(1),
                    StoreMoves(0),
                    Complete(1, Done),
                    DiskMoves(0),
                    Complete(1, Retryable),
                    Advance(100),
                    DiskMoves(0),
                ],
                // A write retry is due after the store went back to the base's
                // authority.
                vec![
                    DiskMoves(0),
                    DiskReverts(0),
                    Complete(0, Done),
                    DiskReverts(0),
                    StoreReverts(0),
                    Complete(8462056904535353347, Retryable),
                    Advance(99),
                    Complete(0, Retryable),
                ],
                // A write retry is pending over a file at its base, and the
                // store went back to the base's authority.
                vec![
                    StoreMoves(0),
                    StoreReverts(0),
                    Complete(0, Retryable),
                    DiskMoves(0),
                    DiskReverts(0),
                    Complete(0, Retryable),
                ],
                // A recheck fails over a file back at its base: its retry
                // runs on the same input change.
                vec![
                    FileChanges(0),
                    DiskMoves(0),
                    Advance(1),
                    FileChanges(0),
                    DiskMoves(0),
                    DiskReverts(0),
                    FileChanges(1),
                    Advance(1),
                    Complete(6713142961069863616, SlugRefused),
                    FileChanges(1),
                    Complete(47534418305246585, Done),
                    Complete(0, Done),
                    Complete(3893129897093010980, Done),
                    DiskReverts(0),
                    Complete(257051632315490670, Retryable),
                ],
                // A refusal decided again after an input change, which refuses
                // it again; then the net rests.
                vec![
                    DiskMoves(0),
                    Complete(0, SlugRefused),
                    SlugInputsChange,
                    Complete(0, SlugRefused),
                    Advance(250),
                    Advance(250),
                ],
                // The file changes while its recheck runs.
                vec![
                    DiskMoves(0),
                    Complete(0, SlugRefused),
                    SlugInputsChange,
                    DiskMoves(0),
                    Complete(0, Done),
                ],
                // A recheck fails once, then is retried after the backoff.
                vec![
                    DiskMoves(0),
                    Complete(0, SlugRefused),
                    SlugInputsChange,
                    Complete(0, Retryable),
                    Advance(250),
                    Complete(0, Done),
                ],
                // A recheck fails again and again: one retry per failure.
                vec![
                    DiskMoves(0),
                    Complete(0, SlugRefused),
                    SlugInputsChange,
                    Complete(0, Retryable),
                    Advance(250),
                    Complete(0, Retryable),
                    Advance(250),
                    Complete(0, Retryable),
                    Advance(250),
                    Complete(0, SlugRefused),
                    Advance(250),
                    Advance(250),
                ],
                // A recheck fails for good: no retry until an input changes.
                vec![
                    DiskMoves(0),
                    Complete(0, SlugRefused),
                    SlugInputsChange,
                    Complete(0, Definite),
                    Advance(250),
                    Advance(250),
                    SlugInputsChange,
                    Complete(0, Done),
                ],
                // A recheck fails for good, then the store moves: one run over
                // the new read.
                vec![
                    DiskMoves(0),
                    Complete(0, SlugRefused),
                    SlugInputsChange,
                    Complete(0, Definite),
                    StoreMoves(0),
                ],
                // A slug input changes while a catch-up write of the refused
                // file runs.
                vec![
                    StoreMoves(0),
                    DiskReverts(0),
                    StoreMoves(0),
                    DiskReverts(0),
                    FileChanges(0),
                    Complete(1575641508633736717, Done),
                    DiskMoves(1),
                    Complete(4203432145966609583, NothingOwed),
                    Complete(6437667960237763295, SlugRefused),
                    SlugInputsChange,
                ],
                // New bytes of a refused file are read: the recheck admits
                // them.
                vec![
                    DiskMoves(0),
                    Complete(0, SlugRefused),
                    FileChanges(0),
                    Complete(0, Done),
                    Complete(0, Done),
                    Advance(250),
                ],
                // A disk read fails for good while a write runs.
                vec![
                    StoreMoves(0),
                    StoreMoves(0),
                    FileChanges(0),
                    DiskMoves(1),
                    StoreMoves(0),
                    Complete(11448191397739138975, Definite),
                ],
                // A write retry is pending over a file at its base after its
                // ingest failed, while the disk read failed for good: its
                // `DiskChanged` inhibits the write, which cannot land.
                vec![
                    DiskMoves(1),
                    Complete(0, Done),
                    Complete(0, Retryable),
                    StoreMoves(0),
                    DiskMoves(1),
                    StoreReverts(0),
                    Complete(556302317005511942, Retryable),
                    Advance(97),
                    Complete(0, Retryable),
                    FileChanges(1),
                    Complete(0, Definite),
                    DiskReverts(1),
                ],
            ];
            for steps in &fixed {
                if let Err(e) = run(steps) {
                    panic!("{steps:?}: {e}");
                }
            }
            proptest::test_runner::TestRunner::new(ProptestConfig {
                cases: 512,
                failure_persistence: None,
                ..ProptestConfig::default()
            })
            .run(&prop::collection::vec(step(), 1..40), |steps| run(&steps))
            .unwrap_or_else(|e| panic!("{e}"));
        }

        /// A recheck the disk keeps failing is retried once per failure and
        /// gives up after [`CATCH_UP_ATTEMPTS`] tries.
        #[test]
        fn a_failing_recheck_is_retried_a_bounded_number_of_times() {
            use Outcome::*;
            use Step::*;
            let run = |failures: u32| -> Result<(), TestCaseError> {
                let mut model = Model::new();
                for step in [DiskMoves(0), Complete(0, SlugRefused), SlugInputsChange] {
                    model.apply(&step);
                }
                for _ in 0..failures {
                    model.apply(&Complete(0, Retryable));
                    model.apply(&Advance(250));
                    model.check()?;
                }
                let asked = (failures + 1).min(CATCH_UP_ATTEMPTS) as usize;
                prop_assert_eq!(
                    model.rechecks,
                    asked,
                    "rechecks after {} failures",
                    failures
                );
                prop_assert_eq!(
                    model.running(RECHECK_SLUG, DOCS[0]),
                    failures < CATCH_UP_ATTEMPTS,
                    "a recheck runs after {} failures",
                    failures
                );
                let path = std::path::Path::new("/vault/a.org");
                let stopped = unlanded(&model.net.exec, DOCS[0]).map(|u| u.text(DOCS[0], path));
                if failures == CATCH_UP_ATTEMPTS {
                    prop_assert_eq!(
                        stopped.as_deref(),
                        Some(
                            "the slug recheck of /vault/a.org stopped: disk busy; it stays \
                             refused until the file or a file that declares its slugs changes"
                        ),
                        "a recheck that gave up is not disclosed: {:?}",
                        stopped
                    );
                } else {
                    prop_assert_eq!(stopped, None, "after {} failures", failures);
                }
                Ok(())
            };
            for failures in [1, CATCH_UP_ATTEMPTS - 1, CATCH_UP_ATTEMPTS] {
                if let Err(e) = run(failures) {
                    panic!("{failures} failures: {e}");
                }
            }
            proptest::test_runner::TestRunner::new(ProptestConfig {
                cases: 2,
                failure_persistence: None,
                ..ProptestConfig::default()
            })
            .run(&(1u32..=CATCH_UP_ATTEMPTS), run)
            .unwrap_or_else(|e| panic!("{e}"));
        }
    }

    /// No document leaves [`unsettled`] while a catch-up of it runs.
    fn running_catch_ups_stay_unsettled(
        exec: &Executor,
    ) -> Result<(), proptest::test_runner::TestCaseError> {
        let unsettled = unsettled(exec);
        for doc in exec.tokens().subjects(BASE) {
            for t in CATCH_UP {
                if why_not(exec, t, doc.as_str()) == Some(holon_net::exec::WhyNot::InFlight) {
                    proptest::prop_assert!(
                        unsettled.iter().any(|d| d == doc.as_str()),
                        "{} left unsettled while {t} runs: {:?}",
                        doc.as_str(),
                        converged(exec, doc.as_str())
                    );
                }
            }
        }
        Ok(())
    }

    /// An effect fails while a catch-up of the same document runs or waits
    /// for its retry: the document stays unsettled.
    #[test]
    fn a_failed_effect_beside_an_owed_catch_up_stays_unsettled() {
        use holon_net::exec::Cause;
        for failing in [READ_DISK, ACCEPT_REMOVAL, REWRITE_FROM_STORE] {
            for definite in [true, false] {
                for catch_up in CATCH_UP {
                    for catch_up_fails in [false, true] {
                        let case = format!(
                            "{failing} fails (definite: {definite}) beside {catch_up} \
                             (failed: {catch_up_fails})"
                        );
                        let mut exec = seeded();
                        let remedy = (failing != READ_DISK).then(|| {
                            exec.write(
                                REFUSED,
                                DOC,
                                content([("seen", "h1"), ("authority", "a1")]),
                            );
                            let quiesced = exec
                                .exec
                                .fire(
                                    failing,
                                    DOC,
                                    OccurrenceId::caller("remedy:doc:a:0"),
                                    Content::new(),
                                    Duration::ZERO,
                                )
                                .expect("the remedy is enabled for a refused file");
                            exec.pending.extend(quiesced.requests);
                            one(&mut exec, 0)
                                .into_iter()
                                .find(|r| &*r.transition == failing)
                                .expect("the remedy runs")
                        });
                        if catch_up == CATCH_UP_WRITE {
                            exec.write(AUTHORITY, DOC, content([("hash", "a2")]));
                        } else {
                            exec.write(ON_DISK, DOC, content([("hash", "h2")]));
                        }
                        let running = one(&mut exec, 0);
                        let running = running
                            .iter()
                            .find(|r| &*r.transition == catch_up)
                            .unwrap_or_else(|| panic!("{case}: the catch-up runs"));
                        if catch_up_fails {
                            exec.complete(
                                running.attempt,
                                EffectResult::Failed(Cause::retryable("disk full")),
                                Duration::from_millis(1),
                            )
                            .unwrap();
                        }
                        let effect = remedy.unwrap_or_else(|| {
                            exec.write(
                                DISK_CHANGED,
                                DOC,
                                content([(GENERATION, "1"), (ASKED_BY, OUTSIDE)]),
                            );
                            one(&mut exec, 2)
                                .into_iter()
                                .find(|r| &*r.transition == READ_DISK)
                                .expect("the read runs")
                        });
                        let cause = if definite {
                            Cause::definite("no such document")
                        } else {
                            Cause::retryable("busy")
                        };
                        exec.complete(
                            effect.attempt,
                            EffectResult::Failed(cause),
                            Duration::from_millis(3),
                        )
                        .unwrap();
                        assert!(
                            owed(&exec, catch_up, DOC),
                            "{case}: the catch-up is still owed: {:?}",
                            why_not(&exec, catch_up, DOC)
                        );
                        let read_owed = failing == READ_DISK && !definite;
                        let reason = if read_owed {
                            NotConverged::ReadingDisk
                        } else {
                            NotConverged::CatchingUp(catch_up)
                        };
                        assert_eq!(converged(&exec, DOC), Err(reason), "{case}");
                        assert_eq!(unsettled(&exec), vec![DOC.to_string()], "{case}");
                        running_catch_ups_stay_unsettled(&exec)
                            .unwrap_or_else(|e| panic!("{case}: {e}"));
                    }
                }
            }
        }
    }

    /// [`converged`] against a model that keeps the file, the store's render
    /// and the base as texts of its own. A text is its own hash.
    mod converge {
        use std::collections::BTreeMap;
        use std::collections::BTreeSet;
        use std::sync::atomic::AtomicUsize;
        use std::sync::atomic::Ordering;

        use holon_net::exec::Cause;
        use proptest::prelude::*;

        use super::stop::DOCS;
        use super::stop::Outcome;
        use super::stop::Step;
        use super::stop::step;
        use super::*;

        /// The executor alone on the test's clock, or behind the shell that
        /// production drives.
        trait Drive {
            fn write(&mut self, place: &str, doc: &str, content: Content);
            fn step(&mut self, now: Duration) -> Vec<EffectRequest>;
            fn complete(&mut self, req: &EffectRequest, result: EffectResult, now: Duration);
            fn exec<R>(&self, f: impl FnOnce(&Executor) -> R) -> R;
        }

        impl Drive for Net {
            fn write(&mut self, place: &str, doc: &str, content: Content) {
                Net::write(self, place, doc, content);
            }

            fn step(&mut self, now: Duration) -> Vec<EffectRequest> {
                one(self, now.as_millis() as u64)
            }

            fn complete(&mut self, req: &EffectRequest, result: EffectResult, now: Duration) {
                Net::complete(self, req.attempt, result, now).expect("the attempt is outstanding");
            }

            fn exec<R>(&self, f: impl FnOnce(&Executor) -> R) -> R {
                f(&self.exec)
            }
        }

        impl Drive for holon_net_shell::Shell {
            fn write(&mut self, place: &str, doc: &str, content: Content) {
                holon_net_shell::Shell::write(self, place, doc, content);
            }

            fn step(&mut self, _: Duration) -> Vec<EffectRequest> {
                holon_net_shell::Shell::step(self).expect("the net terminates")
            }

            fn complete(&mut self, req: &EffectRequest, result: EffectResult, _: Duration) {
                holon_net_shell::Shell::complete(self, req, result)
                    .expect("the attempt is outstanding");
            }

            fn exec<R>(&self, f: impl FnOnce(&Executor) -> R) -> R {
                self.read(f)
            }
        }

        /// What the base's text stands for.
        #[derive(Debug, Clone, PartialEq)]
        enum Mark {
            /// This render of the store.
            Render(String),
            /// An ingested text, until a write confirms it.
            Ingested,
            /// A text the adapter refused; the store does not hold it.
            Refused,
        }

        #[derive(Debug)]
        struct Doc {
            file: String,
            store: String,
            /// The text Holon last wrote or ingested.
            base: String,
            mark: Mark,
            /// The text of the last read, when the adapter refused it.
            refused: Option<String>,
            /// Bumped when the base changes: an effect's base lands only over
            /// the base it read.
            base_version: u32,
            /// The file as the net's `OnDisk` holds it.
            disk_seen: String,
            /// Bumped on each write of `OnDisk`: an effect's `OnDisk` lands
            /// only over the `OnDisk` it read.
            disk_version: u32,
            /// The watcher reported a change no disk read has taken yet.
            unread: bool,
            /// The failed tries of the disk read of the last reported change.
            read_failures: u32,
            /// The changes of the file the watcher or a catch-up reported.
            reported: u32,
            /// Why the last write the file is owed did not write it.
            unwritten: Option<Unwritten>,
        }

        #[derive(Debug, Clone, Copy)]
        enum Unwritten {
            /// It failed for good.
            Failed,
            /// It failed retryably, and its retry came due too late.
            Late,
            /// The file had changed since its last read.
            Stopped,
            /// The net did not ask for it, as a disk read was owed.
            Held,
        }

        /// How often [`Model::back_at_the_old_text`] held, by [`Unwritten`].
        static BACK_AT_THE_OLD_TEXT: [AtomicUsize; 4] = [const { AtomicUsize::new(0) }; 4];

        /// An effect the net asked for, with what it read.
        #[derive(Clone)]
        struct Asked {
            req: EffectRequest,
            base: u32,
            disk: u32,
            reported: u32,
        }

        /// A completed effect with the `OnDisk` and the `Base` it records, or
        /// neither for the report of a stopped write.
        type Record = (Asked, Option<String>, Option<(String, Mark)>);

        /// How many records waited, over all checks.
        static WAITING_RECORDS: AtomicUsize = AtomicUsize::new(0);

        struct Model<D> {
            net: D,
            backoff: Duration,
            now: Duration,
            docs: BTreeMap<&'static str, Doc>,
            generations: DiskGenerations,
            outstanding: Vec<Asked>,
            /// The records the executor holds until a disk read ends.
            waiting: Vec<Record>,
            /// When the retry of a failed (transition, document) comes due.
            retries: BTreeMap<(String, &'static str), Duration>,
            /// The documents whose file held a refused text when the net asked
            /// for a write of it.
            writes_over_refused: Vec<&'static str>,
            counter: u32,
        }

        impl<D: Drive> Model<D> {
            fn new(mut net: D, backoff: Duration) -> Self {
                let mut docs = BTreeMap::new();
                for doc in DOCS {
                    net.write(AUTHORITY, doc, content([("hash", "t0")]));
                    net.write(BASE, doc, content([("hash", "t0"), ("authority", "t0")]));
                    net.write(ON_DISK, doc, content([("hash", "t0")]));
                    docs.insert(
                        doc,
                        Doc {
                            file: "t0".into(),
                            store: "t0".into(),
                            base: "t0".into(),
                            mark: Mark::Render("t0".into()),
                            refused: None,
                            base_version: 0,
                            disk_seen: "t0".into(),
                            disk_version: 0,
                            unread: false,
                            read_failures: 0,
                            reported: 0,
                            unwritten: None,
                        },
                    );
                }
                let mut model = Self {
                    net,
                    backoff,
                    now: Duration::ZERO,
                    docs,
                    generations: DiskGenerations::default(),
                    outstanding: Vec::new(),
                    waiting: Vec::new(),
                    retries: BTreeMap::new(),
                    writes_over_refused: Vec::new(),
                    counter: 0,
                };
                model.step_net();
                model
            }

            fn fresh(&mut self) -> String {
                self.counter += 1;
                format!("t{}", self.counter)
            }

            fn render(&mut self, doc: &'static str) {
                let store = self.docs[doc].store.clone();
                self.net.write(AUTHORITY, doc, content([("hash", &store)]));
            }

            /// Whether the executor holds the record of this effect: a disk
            /// read runs that took a token the effect read.
            fn waits(&self, asked: &Asked) -> bool {
                self.net.exec(|exec| {
                    exec.held()
                        .iter()
                        .any(|(occurrence, _)| *occurrence == asked.req.occurrence)
                })
            }

            /// The text Holon last wrote or ingested, also while its record
            /// waits.
            fn last_text(&self, doc: &'static str) -> String {
                self.waiting
                    .iter()
                    .filter(|(a, ..)| doc_of(&a.req) == doc)
                    .filter_map(|(.., base)| base.as_ref())
                    .next_back()
                    .map_or(&self.docs[doc].base, |(text, _)| text)
                    .clone()
            }

            fn land(&mut self, (asked, disk, base): Record) {
                let doc = doc_of(&asked.req);
                if let Some(disk) = disk {
                    self.land_disk(doc, asked.disk, &disk);
                }
                if let Some((base, mark)) = base {
                    self.rebase(doc, asked.base, &base, mark);
                }
            }

            fn completed(&mut self, record: Record) {
                if self.waits(&record.0) {
                    self.waiting.push(record);
                } else {
                    self.land(record);
                }
            }

            /// The executor releases the records in the order of their ids.
            fn land_released(&mut self) {
                let (waiting, mut released): (Vec<_>, Vec<_>) = std::mem::take(&mut self.waiting)
                    .into_iter()
                    .partition(|(asked, ..)| self.waits(asked));
                self.waiting = waiting;
                released.sort_by(|(a, ..), (b, ..)| a.req.occurrence.cmp(&b.req.occurrence));
                for record in released {
                    self.land(record);
                }
            }

            fn step_net(&mut self) {
                let requests = self.net.step(self.now);
                self.land_released();
                for req in requests {
                    let doc = doc_of(&req);
                    if &*req.transition == CATCH_UP_WRITE
                        && self.docs[doc].refused.as_ref() == Some(&self.docs[doc].file)
                    {
                        self.writes_over_refused.push(doc);
                    }
                    self.retries.remove(&(req.transition.to_string(), doc));
                    match &*req.transition {
                        READ_DISK => self.docs.get_mut(doc).unwrap().unread = false,
                        CATCH_UP_WRITE => self.docs.get_mut(doc).unwrap().unwritten = None,
                        _ => {}
                    }
                    let d = &self.docs[doc];
                    self.outstanding.push(Asked {
                        req,
                        base: d.base_version,
                        disk: d.disk_version,
                        reported: d.reported,
                    });
                }
                let now = self.now;
                self.retries.retain(|_, due| *due > now);
            }

            fn rebase(&mut self, doc: &'static str, read: u32, base: &str, mark: Mark) {
                let d = self.docs.get_mut(doc).unwrap();
                if d.base_version != read || (d.base.as_str(), &d.mark) == (base, &mark) {
                    return;
                }
                d.base = base.to_string();
                d.mark = mark;
                d.base_version += 1;
            }

            /// A write of an equal `OnDisk` leaves the version where it is.
            fn put_disk(&mut self, doc: &'static str, text: &str) {
                let d = self.docs.get_mut(doc).unwrap();
                if d.disk_seen != text {
                    d.disk_seen = text.to_string();
                    d.disk_version += 1;
                }
            }

            fn write_disk(&mut self, doc: &'static str, text: &str) {
                self.put_disk(doc, text);
                self.net.write(ON_DISK, doc, content([("hash", text)]));
            }

            /// A new observed change of the file: the `DiskChanged` content.
            fn report(&mut self, doc: &'static str, asked_by: &str) -> Content {
                let d = self.docs.get_mut(doc).unwrap();
                d.unread = true;
                d.read_failures = 0;
                d.reported += 1;
                self.generations.changed(doc, asked_by)
            }

            fn land_disk(&mut self, doc: &'static str, read: u32, text: &str) {
                if self.docs[doc].disk_version == read {
                    self.put_disk(doc, text);
                }
            }

            fn apply(&mut self, step: &Step) {
                match *step {
                    Step::StoreMoves(d) => {
                        let text = self.fresh();
                        self.docs.get_mut(DOCS[d]).unwrap().store = text;
                        self.render(DOCS[d]);
                    }
                    Step::StoreReverts(d) => {
                        let Mark::Render(render) = self.docs[DOCS[d]].mark.clone() else {
                            return;
                        };
                        self.docs.get_mut(DOCS[d]).unwrap().store = render;
                        self.render(DOCS[d]);
                    }
                    Step::DiskMoves(d) => {
                        let text = self.fresh();
                        self.docs.get_mut(DOCS[d]).unwrap().file = text.clone();
                        self.write_disk(DOCS[d], &text);
                    }
                    Step::DiskReverts(d) => {
                        let text = self.last_text(DOCS[d]);
                        self.docs.get_mut(DOCS[d]).unwrap().file = text.clone();
                        self.write_disk(DOCS[d], &text);
                    }
                    Step::FileChanges(d) => {
                        let text = self.fresh();
                        self.docs.get_mut(DOCS[d]).unwrap().file = text;
                        let change = self.report(DOCS[d], OUTSIDE);
                        self.net.write(DISK_CHANGED, DOCS[d], change);
                    }
                    Step::Complete(i, outcome) => {
                        if self.outstanding.is_empty() {
                            return;
                        }
                        let asked = self.outstanding.remove(i % self.outstanding.len());
                        self.complete(asked, outcome);
                    }
                    Step::Advance(ms) => self.now += Duration::from_millis(ms),
                    // This model has no slug claims, so no refusal to decide
                    // again, and a drawn slug refusal lands as `Done`.
                    Step::SlugInputsChange => {}
                }
                self.step_net();
            }

            fn complete(&mut self, asked: Asked, outcome: Outcome) {
                let req = &asked.req;
                let doc = doc_of(req);
                let subject = Subject::new(doc);
                let failed = |cause| {
                    let cause = match cause {
                        Outcome::Retryable => Cause::retryable("disk busy"),
                        _ => Cause::definite("no such document"),
                    };
                    EffectResult::Failed(cause)
                };
                if matches!(outcome, Outcome::Retryable | Outcome::Definite) {
                    self.net.complete(req, failed(outcome), self.now);
                    let read = &*req.transition == READ_DISK;
                    if &*req.transition == CATCH_UP_WRITE {
                        self.docs.get_mut(doc).unwrap().unwritten = Some(match outcome {
                            Outcome::Retryable => Unwritten::Late,
                            _ => Unwritten::Failed,
                        });
                    }
                    // A newer report is new input: the net reads it at once.
                    if read && asked.reported != self.docs[doc].reported {
                        return;
                    }
                    if read {
                        let d = self.docs.get_mut(doc).unwrap();
                        d.read_failures = match outcome {
                            Outcome::Retryable => d.read_failures + 1,
                            _ => CATCH_UP_ATTEMPTS,
                        };
                    }
                    if matches!(outcome, Outcome::Retryable)
                        && !(read && self.docs[doc].read_failures >= CATCH_UP_ATTEMPTS)
                    {
                        self.retries
                            .insert((req.transition.to_string(), doc), self.now + self.backoff);
                    }
                    return;
                }
                let file = self.docs[doc].file.clone();
                match &*req.transition {
                    READ_DISK => {
                        self.docs.get_mut(doc).unwrap().read_failures = 0;
                        let mut outputs = vec![output(ON_DISK, &subject, [("hash", &file)])];
                        if field(&req.input, ASKED_BY) == OUTSIDE {
                            outputs.push(nothing_tried(&subject));
                        }
                        self.net
                            .complete(req, EffectResult::Done(outputs), self.now);
                        self.land_disk(doc, asked.disk, &file);
                    }
                    CATCH_UP_INGEST if matches!(outcome, Outcome::Refused) => {
                        let text = field(&req.input, "disk");
                        let result = EffectResult::Done(vec![output(
                            BASE,
                            &subject,
                            [("hash", text), ("authority", REFUSED_READ)],
                        )]);
                        self.docs.get_mut(doc).unwrap().refused = Some(text.to_string());
                        self.net.complete(req, result, self.now);
                        let base = (text.to_string(), Mark::Refused);
                        self.completed((asked, None, Some(base)));
                    }
                    CATCH_UP_INGEST if matches!(outcome, Outcome::TookNothing) => {
                        self.docs.get_mut(doc).unwrap().refused = None;
                        let kept = field(&req.input, "base").to_string();
                        let result = EffectResult::Done(vec![
                            output(
                                BASE,
                                &subject,
                                [("hash", kept.as_str()), ("authority", INGESTED)],
                            ),
                            output(ON_DISK, &subject, [("hash", &kept)]),
                            self.tried(req),
                        ]);
                        self.net.complete(req, result, self.now);
                        self.completed((asked, Some(kept.clone()), Some((kept, Mark::Ingested))));
                    }
                    CATCH_UP_INGEST => {
                        self.docs.get_mut(doc).unwrap().refused = None;
                        let (authority, mark) = match outcome {
                            Outcome::NothingOwed if self.docs[doc].mark != Mark::Refused => (
                                field(&req.input, "base_authority"),
                                self.docs[doc].mark.clone(),
                            ),
                            _ => (INGESTED, Mark::Ingested),
                        };
                        let result = EffectResult::Done(vec![
                            output(
                                BASE,
                                &subject,
                                [("hash", file.as_str()), ("authority", authority)],
                            ),
                            output(ON_DISK, &subject, [("hash", &file)]),
                            self.tried(req),
                        ]);
                        self.net.complete(req, result, self.now);
                        self.completed((asked, Some(file.clone()), Some((file.clone(), mark))));
                        let d = self.docs.get_mut(doc).unwrap();
                        d.store = file;
                        d.unwritten = Some(Unwritten::Held);
                        self.render(doc);
                    }
                    CATCH_UP_WRITE if file != field(&req.input, "disk") => {
                        self.docs.get_mut(doc).unwrap().unwritten = Some(Unwritten::Stopped);
                        let change = self.report(doc, HOLON);
                        let result = EffectResult::Done(vec![
                            Output::new(DISK_CHANGED, &subject, change),
                            self.tried(req),
                        ]);
                        self.net.complete(req, result, self.now);
                        self.completed((asked, None, None));
                    }
                    // The write lands the render the store held when the net
                    // asked for it; a text is its own hash here.
                    CATCH_UP_WRITE => {
                        let render = field(&req.input, "authority").to_string();
                        self.docs.get_mut(doc).unwrap().file = render.clone();
                        let result = EffectResult::Done(vec![
                            output(BASE, &subject, [("hash", &render), ("authority", &render)]),
                            output(ON_DISK, &subject, [("hash", &render)]),
                        ]);
                        self.net.complete(req, result, self.now);
                        let base = (render.clone(), Mark::Render(render.clone()));
                        self.completed((asked, Some(render), Some(base)));
                    }
                    other => panic!("the generator fires no {other}"),
                }
            }

            fn tried(&self, req: &EffectRequest) -> Output {
                self.net
                    .exec(|exec| tried(exec, &req.transition, &req.subject, &req.input))
            }

            fn set_aside(&self) -> BTreeMap<String, SetAside> {
                self.net.exec(set_aside_docs).into_iter().collect()
            }

            /// A page at rest whose file and store differ says why: it is set
            /// aside, its text is refused, or its last step failed.
            fn no_page_waits_unsaid(&self) -> Result<(), TestCaseError> {
                let set_aside = self.set_aside();
                for (doc, observed) in DOCS.iter().zip(self.observed()) {
                    let behind = observed == Err(NotConverged::Behind);
                    let failed = self
                        .net
                        .exec(|exec| matches!(unlanded(exec, doc), Some(Unlanded::Failed(_))));
                    prop_assert!(
                        !behind
                            || failed
                            || set_aside.contains_key(*doc)
                            || self.docs[doc].mark == Mark::Refused,
                        "{} waits and nothing says so: {:?}",
                        doc,
                        self.docs[doc]
                    );
                    // A failed read of the file hides `Behind`.
                    let d = &self.docs[doc];
                    let read_failed = observed == Err(NotConverged::ReadFailed)
                        && (d.disk_seen != d.base || d.mark != Mark::Render(d.store.clone()));
                    prop_assert!(
                        behind || read_failed || !set_aside.contains_key(*doc),
                        "{} is set aside and {:?}",
                        doc,
                        observed
                    );
                }
                Ok(())
            }

            fn busy(&self, transition: &str, doc: &str) -> bool {
                self.outstanding
                    .iter()
                    .any(|a| &*a.req.transition == transition && a.req.subject.as_str() == doc)
                    || self
                        .retries
                        .contains_key(&(transition.to_string(), doc_named(doc)))
            }

            fn expected(&self, doc: &'static str) -> Result<(), NotConverged> {
                let d = &self.docs[doc];
                if d.unread || self.busy(READ_DISK, doc) {
                    return Err(NotConverged::ReadingDisk);
                }
                if let Some(t) = CATCH_UP.into_iter().find(|t| self.busy(t, doc)) {
                    return Err(NotConverged::CatchingUp(t));
                }
                if d.read_failures >= CATCH_UP_ATTEMPTS {
                    return Err(NotConverged::ReadFailed);
                }
                let agree = d.disk_seen == d.file
                    && d.file == d.store
                    && d.base == d.file
                    && d.mark == Mark::Render(d.store.clone());
                if !agree {
                    return Err(NotConverged::Behind);
                }
                Ok(())
            }

            /// The file holds an ingested text whose confirming write did not
            /// write the file, and the store is back at the render of the old
            /// mark. The net sees two equal marks and calls the document
            /// converged, although the file and the store differ.
            fn back_at_the_old_text(&self, doc: &'static str) -> Option<Unwritten> {
                let d = &self.docs[doc];
                d.unwritten.filter(|_| {
                    self.expected(doc) == Err(NotConverged::Behind)
                        && d.disk_seen == d.file
                        && d.base == d.file
                        && d.mark == Mark::Render(d.store.clone())
                })
            }

            /// The step that brings the net closer to settled: complete an
            /// effect, else let a retry come due.
            fn settling(&self, outcome: Outcome) -> Option<Step> {
                if !self.outstanding.is_empty() {
                    return Some(Step::Complete(0, outcome));
                }
                let due = self.retries.values().min()?;
                Some(Step::Advance(
                    (due.saturating_sub(self.now)).as_millis() as u64 + 1,
                ))
            }

            fn observed(&self) -> Vec<Result<(), NotConverged>> {
                self.net
                    .exec(|exec| DOCS.iter().map(|doc| converged(exec, doc)).collect())
            }

            fn check(&self) -> Result<(), TestCaseError> {
                prop_assert!(
                    self.writes_over_refused.is_empty(),
                    "a write is asked for over the refused text of {:?}: {:?}",
                    self.writes_over_refused,
                    self.docs
                );
                self.net.exec(running_catch_ups_stay_unsettled)?;
                prop_assert_eq!(
                    self.net.exec(|exec| exec.held().len()),
                    self.waiting.len(),
                    "the records that wait for a disk read"
                );
                WAITING_RECORDS.fetch_add(self.waiting.len(), Ordering::Relaxed);
                let observed = self.observed();
                for (doc, observed) in DOCS.iter().zip(observed) {
                    if let Some(why) = self.back_at_the_old_text(doc) {
                        BACK_AT_THE_OLD_TEXT[why as usize].fetch_add(1, Ordering::Relaxed);
                        prop_assert_eq!(observed, Ok(()), "{}", doc);
                        continue;
                    }
                    prop_assert_eq!(
                        observed,
                        self.expected(doc),
                        "{}: {:?}, outstanding {:?}, retries {:?}",
                        doc,
                        self.docs[doc],
                        self.outstanding
                            .iter()
                            .map(|a| format!("{} {}", a.req.transition, a.req.subject.as_str()))
                            .collect::<BTreeSet<_>>(),
                        self.retries
                    );
                }
                prop_assert_eq!(
                    self.net.exec(|exec| converged(exec, "doc:unseen")),
                    Err(NotConverged::TokensMissing)
                );
                Ok(())
            }
        }

        fn doc_named(doc: &str) -> &'static str {
            DOCS.into_iter()
                .find(|d| *d == doc)
                .unwrap_or_else(|| panic!("the generator owns no {doc}"))
        }

        fn doc_of(req: &EffectRequest) -> &'static str {
            doc_named(req.subject.as_str())
        }

        /// The document that is refused and then corrected, and how the ingest
        /// of the corrected file ends.
        type Correction = (usize, Outcome);

        const CORRECTIONS: [Correction; 4] = [
            (0, Outcome::NothingOwed),
            (0, Outcome::Done),
            (1, Outcome::NothingOwed),
            (1, Outcome::Done),
        ];

        /// After the steps, the net settles: every document read its newest
        /// reported change, or that read failed for good. Then documents are
        /// refused and corrected: no write is asked for in between, and the
        /// file follows the store again after it.
        fn run(steps: &[Step], corrections: &[Correction]) -> Result<(), TestCaseError> {
            let mut model = Model::new(seeded_net(), CATCH_UP_BACKOFF);
            model.check()?;
            for step in steps {
                model.apply(step);
                model.check()?;
            }
            settle(&mut model, Outcome::Done)?;
            model.no_page_waits_unsaid()?;
            for &(d, ingest) in corrections {
                model.apply(&Step::FileChanges(d));
                settle(&mut model, Outcome::Done)?;
                model.apply(&Step::FileChanges(d));
                settle(&mut model, Outcome::TookNothing)?;
                model.no_page_waits_unsaid()?;
                prop_assert!(
                    model
                        .set_aside()
                        .get(DOCS[d])
                        .is_some_and(|why| why.file_text_waits),
                    "a text that Holon does not take is asked for again: {:?}",
                    model.docs
                );
                model.apply(&Step::FileChanges(d));
                settle(&mut model, Outcome::Refused)?;
                model.apply(&Step::StoreMoves(d));
                settle(&mut model, Outcome::Done)?;
                prop_assert!(
                    model.docs[DOCS[d]].mark == Mark::Refused,
                    "only new file content ends a refusal"
                );
                model.apply(&Step::FileChanges(d));
                settle(&mut model, ingest)?;
                prop_assert_eq!(
                    model.observed()[d],
                    Ok(()),
                    "a file corrected by an ingest that ends {:?} converges",
                    ingest
                );
                model.apply(&Step::StoreMoves(d));
                settle(&mut model, Outcome::Done)?;
                prop_assert_eq!(model.observed()[d], Ok(()), "a later edit reaches the file");
            }
            for (doc, observed) in DOCS.iter().zip(model.observed()) {
                prop_assert!(
                    !matches!(
                        observed,
                        Err(NotConverged::ReadingDisk | NotConverged::CatchingUp(_))
                    ),
                    "{}: owes work after settling: {:?}",
                    doc,
                    observed
                );
            }
            Ok(())
        }

        fn settle(model: &mut Model<Net>, outcome: Outcome) -> Result<(), TestCaseError> {
            let mut rounds = 0;
            while let Some(step) = model.settling(outcome) {
                rounds += 1;
                prop_assert!(rounds < 1000, "the net does not settle: {:?}", model.docs);
                model.apply(&step);
                model.check()?;
            }
            Ok(())
        }

        fn seeded_net() -> Net {
            Net {
                exec: Executor::new(net()).expect("the write-back net loads"),
                pending: Vec::new(),
                now: Duration::ZERO,
            }
        }

        /// On the shell, every operation that changes what [`converged`]
        /// says of a document wakes a waiter. The backoff outlasts the test,
        /// as the shell's clock is the wall clock.
        fn run_on_shell(steps: &[Step], _: &[Correction]) -> Result<(), TestCaseError> {
            let backoff = Duration::from_secs(3600);
            let shell = holon_net_shell::Shell::new(net_with_backoff(backoff))
                .expect("the write-back net loads");
            let mut wake = shell.subscribe();
            let mut model = Model::new(shell, backoff);
            model.check()?;
            for step in steps {
                let before = model.observed();
                wake.mark_unchanged();
                model.apply(step);
                model.check()?;
                let after = model.observed();
                prop_assert!(
                    before == after
                        || wake
                            .has_changed()
                            .expect("the shell owns the change counter"),
                    "{:?} moved the predicate from {:?} to {:?} without a wake",
                    step,
                    before,
                    after
                );
            }
            Ok(())
        }

        /// A fixed case takes every correction, a random case one of them.
        fn cases(f: fn(&[Step], &[Correction]) -> Result<(), TestCaseError>, fixed: &[Vec<Step>]) {
            for steps in back_at_the_old_text().iter().chain(fixed) {
                if let Err(e) = f(steps, &CORRECTIONS) {
                    panic!("{steps:?}: {e}");
                }
            }
            let waiting = WAITING_RECORDS.load(Ordering::Relaxed);
            println!("the fixed cases have {waiting} checks of a record that waits");
            assert!(waiting > 0, "no fixed case reaches a record that waits");
            let ran = std::thread::scope(|scope| {
                CORRECTIONS
                    .map(|correction| {
                        scope.spawn(move || {
                            let ran = AtomicUsize::new(0);
                            proptest::test_runner::TestRunner::new(ProptestConfig {
                                cases: 512 / CORRECTIONS.len() as u32,
                                failure_persistence: None,
                                ..ProptestConfig::default()
                            })
                            .run(&prop::collection::vec(step(), 1..40), |steps| {
                                f(&steps, &[correction])?;
                                ran.fetch_add(1, Ordering::Relaxed);
                                Ok(())
                            })
                            .unwrap_or_else(|e| panic!("{correction:?}: {e}"));
                            (correction, ran.into_inner())
                        })
                    })
                    .map(|cases| cases.join().expect("the cases of a correction pass"))
            });
            println!("random cases for each correction: {ran:?}");
            println!(
                "permitted: the store back at the old text in {} checks after a write that failed \
                 for good, {} after a late retry, {} after a stopped write, {} after a write held \
                 by a disk read",
                BACK_AT_THE_OLD_TEXT[Unwritten::Failed as usize].load(Ordering::Relaxed),
                BACK_AT_THE_OLD_TEXT[Unwritten::Late as usize].load(Ordering::Relaxed),
                BACK_AT_THE_OLD_TEXT[Unwritten::Stopped as usize].load(Ordering::Relaxed),
                BACK_AT_THE_OLD_TEXT[Unwritten::Held as usize].load(Ordering::Relaxed)
            );
        }

        fn back_at_the_old_text() -> [Vec<Step>; 4] {
            let read = [Step::FileChanges(0), Step::Complete(0, Outcome::Done)];
            let ingested = Step::Complete(0, Outcome::NothingOwed);
            [
                // The confirming write fails for good.
                vec![
                    ingested.clone(),
                    Step::StoreReverts(0),
                    Step::Complete(0, Outcome::Definite),
                ],
                // Its retry comes due after the store is back.
                vec![
                    ingested.clone(),
                    Step::Complete(0, Outcome::Retryable),
                    Step::StoreReverts(0),
                    Step::Advance(101),
                ],
                // It stops, as the file changed, and the file comes back too.
                vec![
                    ingested.clone(),
                    Step::StoreReverts(0),
                    Step::FileChanges(0),
                    Step::Complete(0, Outcome::Done),
                    Step::DiskReverts(0),
                    Step::Complete(0, Outcome::Done),
                    Step::Complete(0, Outcome::Done),
                ],
                // It is never asked for: the file changes while a read runs,
                // and the store is back before that change is read.
                vec![
                    Step::FileChanges(0),
                    Step::FileChanges(0),
                    ingested,
                    Step::StoreReverts(0),
                    Step::Complete(0, Outcome::Done),
                    Step::Complete(0, Outcome::Done),
                ],
            ]
            .map(|end| [read.to_vec(), end].concat())
        }

        /// The predicate holds exactly when the file, the store's render and
        /// the base hold one text and no read or catch-up is owed.
        #[test]
        fn converged_is_the_file_and_the_store_agreeing_with_nothing_owed() {
            cases(
                run,
                &[
                    // The adapter refuses the file, then the store changes
                    // twice with a rest between the changes.
                    vec![
                        Step::FileChanges(0),
                        Step::Complete(0, Outcome::Done),
                        Step::Complete(0, Outcome::Refused),
                        Step::StoreMoves(0),
                        Step::Advance(150),
                        Step::StoreMoves(0),
                    ],
                    // A read that fails three times is tried again.
                    vec![
                        Step::FileChanges(0),
                        Step::Complete(0, Outcome::Retryable),
                        Step::Advance(100),
                        Step::Complete(0, Outcome::Retryable),
                        Step::Advance(100),
                        Step::Complete(0, Outcome::Retryable),
                        Step::Advance(100),
                    ],
                    // The file changes again while its read runs, and that read
                    // fails for good.
                    vec![
                        Step::FileChanges(0),
                        Step::FileChanges(0),
                        Step::Complete(0, Outcome::Definite),
                    ],
                    // A write asked while a disk read runs lands no record
                    // before the read ends, and an older ingest takes its
                    // place.
                    vec![
                        Step::FileChanges(0),
                        Step::DiskMoves(0),
                        Step::DiskReverts(0),
                        Step::StoreMoves(0),
                        Step::Complete(2, Outcome::Done),
                        Step::Complete(1, Outcome::Done),
                        Step::Complete(1, Outcome::Definite),
                    ],
                    // The file comes back to the text of a write whose record
                    // waits for a disk read.
                    vec![
                        Step::FileChanges(1),
                        Step::DiskReverts(1),
                        Step::StoreMoves(1),
                        Step::Complete(1, Outcome::Done),
                        Step::DiskReverts(1),
                        Step::StoreMoves(0),
                    ],
                    // A newer change of the file ends the wait of a write for
                    // the disk read.
                    vec![
                        Step::FileChanges(0),
                        Step::StoreMoves(0),
                        Step::FileChanges(0),
                        Step::Complete(1, Outcome::Done),
                    ],
                    // The store moves and comes back while an ingest runs: its
                    // record does not wait for the disk read.
                    vec![
                        Step::FileChanges(0),
                        Step::DiskMoves(0),
                        Step::StoreMoves(0),
                        Step::StoreReverts(0),
                        Step::Complete(1, Outcome::Done),
                    ],
                    // A read fails for good, then the file changes again.
                    vec![
                        Step::FileChanges(0),
                        Step::Complete(0, Outcome::Definite),
                        Step::FileChanges(0),
                    ],
                    // A write finds a newer text in the file of a page that
                    // took nothing, and the read of that text fails for good.
                    vec![
                        Step::DiskMoves(0),
                        Step::Complete(0, Outcome::TookNothing),
                        Step::Complete(0, Outcome::Done),
                        Step::Complete(0, Outcome::Definite),
                    ],
                    // A read fails retryably, then the file changes again
                    // while the retry waits.
                    vec![
                        Step::FileChanges(0),
                        Step::Complete(0, Outcome::Retryable),
                        Step::FileChanges(0),
                        Step::Complete(0, Outcome::Definite),
                    ],
                    // A disk read that outlasts a quiet window, then its
                    // catch-up.
                    vec![
                        Step::FileChanges(0),
                        Step::Advance(150),
                        Step::Complete(0, Outcome::Done),
                        Step::Advance(150),
                        Step::Complete(0, Outcome::Done),
                    ],
                    vec![
                        Step::StoreMoves(0),
                        Step::DiskMoves(0),
                        Step::DiskMoves(0),
                        Step::Complete(2650211736674996942, Outcome::Done),
                        Step::StoreMoves(0),
                    ],
                    vec![
                        Step::StoreMoves(0),
                        Step::FileChanges(0),
                        Step::StoreMoves(0),
                        Step::Complete(272034239675812356, Outcome::Done),
                        Step::Complete(0, Outcome::Definite),
                        Step::StoreMoves(0),
                    ],
                    vec![
                        Step::FileChanges(1),
                        Step::Complete(0, Outcome::Definite),
                        Step::FileChanges(1),
                    ],
                    vec![
                        Step::FileChanges(1),
                        Step::StoreMoves(1),
                        Step::StoreMoves(0),
                        Step::Complete(1986577108582112715, Outcome::Retryable),
                        Step::Complete(4455978334375579752, Outcome::Done),
                        Step::Advance(100),
                    ],
                    vec![
                        Step::FileChanges(0),
                        Step::FileChanges(0),
                        Step::Complete(0, Outcome::Retryable),
                        Step::Advance(42),
                        Step::Advance(58),
                    ],
                    vec![
                        Step::FileChanges(1),
                        Step::StoreMoves(1),
                        Step::DiskReverts(0),
                        Step::Advance(1),
                        Step::Complete(17687519835443213, Outcome::Done),
                        Step::Complete(0, Outcome::Retryable),
                        Step::Advance(100),
                    ],
                    vec![
                        Step::StoreMoves(0),
                        Step::FileChanges(0),
                        Step::Complete(8538321675475211017, Outcome::Definite),
                    ],
                ],
            );
        }

        #[test]
        fn every_change_of_the_predicate_wakes_its_waiters() {
            cases(
                run_on_shell,
                &[
                    vec![Step::FileChanges(0)],
                    vec![Step::FileChanges(0), Step::Complete(0, Outcome::Definite)],
                    vec![
                        Step::FileChanges(0),
                        Step::StoreMoves(0),
                        Step::Complete(15015742719820283155, Outcome::Done),
                        Step::Complete(0, Outcome::Definite),
                    ],
                    vec![
                        Step::StoreMoves(1),
                        Step::StoreMoves(0),
                        Step::DiskMoves(0),
                        Step::Complete(6118294481779761572, Outcome::Retryable),
                        Step::DiskReverts(0),
                        Step::DiskReverts(0),
                        Step::Complete(5184919082893520185, Outcome::Done),
                        Step::Complete(658760044849253869, Outcome::Definite),
                    ],
                    vec![
                        Step::StoreMoves(0),
                        Step::FileChanges(0),
                        Step::Complete(8538321675475211017, Outcome::Definite),
                    ],
                ],
            );
        }
    }
}
