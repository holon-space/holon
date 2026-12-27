//! What a condition INSTANCE says, rendered from its payload.
//!
//! [`ConditionProfile`](crate::condition_profile::ConditionProfile) is the
//! kind-level table — severity, label, icon, placement. This is its
//! instance-level counterpart: the sentence that names the file, the peer, the
//! integration or the count this particular raise carries.
//!
//! It lives here rather than in a frontend so every frontend shows the same
//! sentence, and so the `conditions` row source can carry it without a second,
//! divergent copy of the same prose.
//!
//! **Headline and body are not interchangeable.** The toast render caps the
//! headline, so anything the user must reproduce CHARACTER-EXACT — a path, a
//! command to run, a URL to open, the query that finds the conflict copies —
//! belongs in `body`, where it is never truncated.

use crate::condition_bus::ConditionKind;
use crate::condition_bus::HeldFor;
use crate::condition_bus::HolonChange;
use crate::condition_bus::KeptCopy;
use crate::condition_bus::SyncStop;

const MIB: u64 = 1024 * 1024;

/// One condition instance's message.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ConditionDetail {
    /// The sentence. Subject to the render's length cap.
    pub headline: String,
    /// Payload lines shown in full, one per entry. Never capped.
    pub body: Vec<String>,
}

impl ConditionDetail {
    pub fn prose(headline: impl Into<String>) -> Self {
        Self {
            headline: headline.into(),
            body: Vec::new(),
        }
    }

    pub fn with_body(headline: impl Into<String>, body: Vec<String>) -> Self {
        Self {
            headline: headline.into(),
            body,
        }
    }
}

/// The warning of every message that must speak of ending a share: at a guest,
/// `unshare` removes the shared block with its text and has no undo.
pub const UNSHARING_DELETES_GUEST_COPY: &str = "Unsharing leaves a page or block with its owner, \
                                                but deletes a guest's copy, so make a copy first.";

impl ConditionKind {
    /// What this instance says, given the subject it was raised against.
    ///
    /// Total, like [`condition_kind`](ConditionKind::condition_kind) and
    /// [`profile`](crate::condition_profile::ConditionProfile): a new variant
    /// cannot compile until it says what it tells the user.
    pub fn detail(&self, subject: &str) -> ConditionDetail {
        match self {
            Self::SnapshotSaveFailed(detail)
            | Self::SnapshotLoadFailed(detail)
            | Self::RehydrationFailed(detail)
            | Self::SqlProjectionFailed(detail)
            | Self::ForeignIdCollision(detail)
            | Self::WritebackDegraded(detail)
            | Self::WritebackLossy { detail } => ConditionDetail::prose(detail.clone()),

            // The capped headline names one file or counts them; each example's
            // path and reason, an error chain whose cause comes last, go whole.
            Self::VaultIngestFailed(refusals) => {
                let count = refusals.count().get();
                let examples = refusals.examples();
                let headline = if count == 1 {
                    let path = std::path::Path::new(&examples[0].path);
                    let name = path
                        .file_name()
                        .map_or(path.to_string_lossy(), |name| name.to_string_lossy());
                    format!("{name} was not read into Holon. The file and why:")
                } else {
                    format!(
                        "{count} {} files were not read into Holon. The first {} and why:",
                        refusals.format(),
                        examples.len()
                    )
                };
                let mut body: Vec<String> = examples
                    .iter()
                    .flat_map(|file| [file.path.clone(), file.reason.clone()])
                    .collect();
                if count > examples.len() {
                    body.push(format!(
                        "and {} more {} files",
                        count - examples.len(),
                        refusals.format()
                    ));
                }
                ConditionDetail::with_body(headline, body)
            }

            Self::VaultFileEmptied { seen } => ConditionDetail::prose(format!(
                "{subject} is empty on disk (content sha256 {seen}) — Holon kept the document it \
                 last read from it, so what you see is no longer in the file. Accept the \
                 removal, rewrite the file from Holon, or save new content into it"
            )),

            Self::RemovalNotAccepted { cause } => {
                ConditionDetail::prose(format!("removal of {subject} not accepted: {cause}"))
            }

            Self::RewriteFromStoreFailed { cause } => {
                ConditionDetail::prose(format!("{subject} not rewritten from Holon: {cause}"))
            }

            Self::MountSwapRefused { cause } => ConditionDetail::prose(format!(
                "Holon did not write the shared page file {subject}: {cause}. Your edits are \
                 kept in Holon and reach your peers; the file keeps what it held"
            )),

            Self::PostWriteCommandFailed { command, cause } => ConditionDetail::prose(format!(
                "The command `{command}`, which Holon runs in {subject} after it writes a file: \
                 {cause}"
            )),

            Self::ShareFileHeld {
                reason,
                of: HeldFor::NoBase,
            } => ConditionDetail::prose(format!(
                "Holon holds the shared page file {subject}: {reason}. Nothing of it reaches \
                 your peers and Holon does not write it until you discard the file's edits or \
                 keep a copy of them"
            )),
            Self::ShareFileHeld {
                reason,
                of: HeldFor::ForeignId,
            } => ConditionDetail::prose(format!(
                "Holon holds the shared page file {subject}: {reason}. Nothing of it reaches \
                 your peers and Holon does not write it until you publish those blocks here, \
                 discard the file's edits or keep a copy of them"
            )),

            Self::ShareFileHeld {
                reason,
                of: HeldFor::OpenWrite,
            } => ConditionDetail::prose(format!(
                "Holon holds the shared page file {subject}: {reason}. While it is held, \
                 nothing of it reaches your peers and Holon does not write it. Discard the \
                 file's edits or keep a copy of them to end this"
            )),

            Self::FileCopyKept {
                copies,
                of: KeptCopy::HeldText,
            } => ConditionDetail::prose(format!(
                "Holon replaced the text of {subject} and kept a copy of what it held at {}",
                copies.join(", ")
            )),

            Self::FileCopyKept {
                copies,
                of: KeptCopy::LatestSave,
            } => ConditionDetail::prose(format!(
                "You saved {subject} twice while Holon wrote it. Holon put your earlier save \
                 back in the file and read it in. The copy at {} holds your latest save: \
                 apply it again from there",
                copies.join(", ")
            )),

            Self::FileCopyKept {
                copies,
                of: KeptCopy::OfAnOpenWrite,
            } => ConditionDetail::prose(format!(
                "A write of {subject} by Holon had stayed open. The copy at {} holds a text \
                 that was in the file or beside it: a save of yours, or Holon's own text. \
                 Compare it with the file and take from it what is missing",
                copies.join(", ")
            )),

            Self::CrashWriteAmbiguous { blocks } => ConditionDetail::prose(format!(
                "Holon stopped while it wrote {subject}, and the blocks {} changed since. Holon \
                 cannot tell whether its write landed, so it read your text of them in against \
                 what the file held before the write. Check them",
                blocks.join(", ")
            )),

            Self::ContainerTitleRefused { block } => ConditionDetail::prose(format!(
                "You changed the title line of {subject}. That file holds the shared block \
                 {block} in a page of this device only, so its title never reaches the people \
                 you share with: Holon kept the old title and wrote it back. The rest of your \
                 edit was read in"
            )),

            // The file the shared content was inlined into — what the user
            // opens to see the stale projection.
            Self::SharedSubtreeNotMaterialized { file } => ConditionDetail::prose(file.clone()),

            Self::LocalEditNotApplied { detail } => ConditionDetail::prose(format!(
                "what you typed into {subject} is not in the store — retype it. {detail}"
            )),

            Self::EditRefusedByShape { tag, rule } => ConditionDetail::prose(format!(
                "the edit would leave the {tag} block {subject} breaking rule {rule}, so it was \
                 not made"
            )),

            Self::EditRefusedReadOnlyFormat { format } => ConditionDetail::prose(format!(
                "{subject} is {format}, which Holon reads but cannot write — edit the file on disk"
            )),

            Self::LeftSharedPage { title } => ConditionDetail::prose(format!(
                "You left the shared page {title:?}; the owner's page is unchanged"
            )),

            Self::DeletedSharedPage { title } => ConditionDetail::prose(format!(
                "You deleted {title:?}, which you shared; the share is revoked and its recipients \
                 lose it"
            )),

            Self::KeptPageOfUnknownSharer { title } => ConditionDetail::prose(format!(
                "{title:?} is no longer shared. Holon does not know who shared this page first. \
                 Your copy stays here."
            )),

            // The archive path is a BODY line: the user reproduces it
            // character for character, and the headline is capped.
            Self::PairingReimportedLocalContent {
                blocks,
                conflict_copies,
                types,
                rows,
                replaced_types,
                kept_rows,
                archive,
            } => {
                let mut body = vec![archive.clone()];
                if !types.is_empty() {
                    body.push(format!("Types added: {}", types.join(", ")));
                }
                if !rows.is_empty() {
                    let rows: Vec<String> =
                        rows.iter().map(|(of, n)| format!("{n} {of}")).collect();
                    body.push(format!("Entries added: {}", rows.join(", ")));
                }
                if !replaced_types.is_empty() {
                    body.push(format!(
                        "The owner's type of the same name stays, yours is only in that document: \
                         {}",
                        replaced_types.join(", ")
                    ));
                }
                if !kept_rows.is_empty() {
                    body.push(format!(
                        "Not added, only in that document: {}",
                        kept_rows.join(", ")
                    ));
                }
                ConditionDetail::with_body(
                    format!(
                        "{blocks} block(s) written on this device were added to the paired store, \
                         {conflict_copies} of them kept as a copy under the owner's block of the \
                         same id. The pre-pair document is here:"
                    ),
                    body,
                )
            }

            Self::PairingReimportDeferred { orphans, archive } => ConditionDetail::with_body(
                format!(
                    "{orphans} block(s) could not be re-imported into the paired store. They are \
                     kept here:"
                ),
                vec![archive.clone()],
            ),

            Self::JoinNotFinished { error } => ConditionDetail::with_body(
                "Your text is as it was, and the copy of the other device is kept. Holon tries \
                 again at its next start. To go on without the other device, cancel the join in \
                 Settings, Devices. This stopped the join:"
                    .to_string(),
                vec![error.clone()],
            ),

            // The toast body truncates the headline, so this leads with the
            // integration name.
            Self::IntegrationConnectFailed { integration, error } => {
                ConditionDetail::prose(format!("{integration}: {error}"))
            }

            Self::IntegrationConnectSlow {
                integration,
                elapsed_secs,
            } => ConditionDetail::prose(format!(
                "{integration} has been connecting for {elapsed_secs} s; its pages fill in when it \
                 answers"
            )),

            // The body carries the reason verbatim: it names the bound or the
            // transport failure, which is the only part that says whether to
            // retry, raise a bound, or fix the peer.
            Self::IntegrationDiscoveryIncomplete { integration, error } => {
                ConditionDetail::with_body(
                    format!(
                        "{integration} connected, but Holon could not read everything it \
                         publishes, so some of its pages stay empty. Why:"
                    ),
                    vec![error.clone()],
                )
            }

            // The body carries the reason verbatim: it names which bound
            // collapsed the signals, which is what says whether the peer is
            // chatty by design or the bound is too low.
            Self::IntegrationChangeSignalsCollapsed {
                integration,
                reason,
            } => ConditionDetail::with_body(
                format!(
                    "{integration} reported more changes at once than Holon keeps track of, \
                         so everything it syncs was refreshed instead of the parts it named. \
                         Nothing is missing. Why:"
                ),
                vec![reason.clone()],
            ),

            // The body carries the reason verbatim: it names the bound that
            // ended the leg, which is what says whether the peer sends
            // oversized messages or the bound is too low.
            Self::IntegrationConnectionEnded {
                integration,
                reason,
            } => ConditionDetail::with_body(
                format!(
                    "{integration} stopped answering and its pages stay empty until Holon \
                     restarts. Why:"
                ),
                vec![reason.clone()],
            ),

            Self::IntegrationWaitingOnKeychain { integration } => ConditionDetail::prose(format!(
                "{integration} is waiting to read its credentials from the keychain; answer the \
                 keychain prompt to let it connect"
            )),

            Self::IntegrationNeedsAuth { integration, .. } => ConditionDetail::prose(format!(
                "{integration} needs a sign-in that this build cannot complete yet. Switch the \
                 integration off (Settings > Integrations) to remove this message."
            )),

            Self::IntegrationSidecarSuperseded {
                integration,
                installed_path,
                bundled_source,
                incompatibility,
            } => ConditionDetail::with_body(
                format!(
                    "{integration}: the installed file was ignored ({incompatibility}); the \
                     bundled {bundled_source} is running instead. The ignored file:"
                ),
                vec![installed_path.clone()],
            ),

            // Headline, then the two payloads that must reach the user
            // CHARACTER-EXACT and so never see the cap: the command to run (a
            // remedy cut in half reads as complete and does not work) and the
            // file it writes.
            Self::IntegrationNotEnabled {
                integration,
                state_path,
                remedy,
                ..
            } => ConditionDetail::with_body(
                format!(
                    "{integration} is installed but switched off, so it runs nothing. Switch it \
                     on in Settings › Integrations, or run:"
                ),
                vec![remedy.clone(), state_path.clone()],
            ),

            Self::IntegrationSidecarNotBundled {
                provider,
                installed_path,
            } => ConditionDetail::with_body(
                format!(
                    "{provider}: nothing provides a connection by this name, so this file runs \
                     nothing:"
                ),
                vec![installed_path.clone()],
            ),

            // The file and the REASON are both body lines. The reason ends in
            // the remedy — the clause saying what to change — which the cap
            // would cut.
            Self::IntegrationSidecarUnusable {
                provider,
                installed_path,
                why,
            } => ConditionDetail::with_body(
                format!("{provider}: this connection file cannot be used."),
                vec![installed_path.clone(), why.clone()],
            ),

            // The seed file is a PAYLOAD, not prose: this banner is what stops
            // a screenshot passing a fixture off as a real credential, so it
            // owes the reader the file NAME, and the name sits at the tail of a
            // long temp path the headline cap would eat.
            Self::SecretsHeldInMemory { why, seed_path } => {
                ConditionDetail::with_body(why.clone(), seed_path.iter().cloned().collect())
            }

            // The backup path is a PAYLOAD the user needs whole, and a long
            // path would be cut by the headline cap.
            Self::DatabaseMovedAside { reason, backup } => ConditionDetail::with_body(
                format!(
                    "The database could not be used ({reason}), so Holon moved it aside. The \
                     moved file keeps everything the database held"
                ),
                vec![backup.clone()],
            ),

            Self::DatabaseOwnedStateKept {
                backup,
                kept,
                cleared,
            } => ConditionDetail::with_body(
                format!(
                    "Holon rebuilt the database from a copy of the moved file: the blocks came \
                     back from the vault, and these tables were kept: {}. Cleared: {}",
                    kept.join(", "),
                    match cleared.is_empty() {
                        true => "nothing".to_string(),
                        false => cleared.join("; "),
                    }
                ),
                vec![backup.clone()],
            ),

            Self::DatabaseOwnedStateLost { backup, kinds, why } => ConditionDetail::with_body(
                format!(
                    "Holon could not rebuild the database from a copy of the moved file ({why}), \
                     so it started a fresh one. The blocks came back from the vault. This state \
                     may be lost here and is in the moved file if the database held it: {}",
                    kinds.join("; ")
                ),
                vec![backup.clone()],
            ),

            Self::DatabaseLogMovedAside { reason, backup } => ConditionDetail::with_body(
                format!(
                    "The database's write-ahead log could not be read ({reason}), so Holon moved \
                     it aside and opened the database without it. The database file itself was \
                     kept. Changes that were only in the log are in the moved file"
                ),
                vec![backup.clone()],
            ),

            Self::DatabaseCoordinationFileMovedAside { reason, backup } => {
                ConditionDetail::with_body(
                    format!(
                        "The database's shared-WAL coordination file could not be read \
                         ({reason}), so Holon moved it aside. It holds no rows; the database and \
                         its log were kept"
                    ),
                    vec![backup.clone()],
                )
            }

            // The reason names whole function sets, too long for the headline.
            Self::DatabaseViewsDropped { reason, views } => ConditionDetail::with_body(
                "Holon could not use the database's materialized views, so it dropped them and \
                 built them again from the tables; every table row is kept",
                std::iter::once(reason.clone())
                    .chain(views.iter().cloned())
                    .collect(),
            ),

            Self::DatabaseLockWaited { waited_ms } => ConditionDetail::prose(format!(
                "Holon waited {:.1} s for the database lock held by another process",
                *waited_ms as f64 / 1000.0
            )),

            Self::DatabaseHeld { path, hold } => match hold {
                crate::condition_bus::DatabaseHold::Held => ConditionDetail::with_body(
                    "Another process holds the database, so Holon keeps its view of the vault \
                     in memory. Every edit is saved",
                    vec![path.clone()],
                ),
                crate::condition_bus::DatabaseHold::Released => ConditionDetail::with_body(
                    "The database is free again — restart Holon to use it. Until then Holon \
                     keeps its view of the vault in memory. Every edit is saved",
                    vec![path.clone()],
                ),
            },

            Self::DatabaseWatchStopped { path, error } => ConditionDetail::with_body(
                "Holon stopped watching the database, so it cannot tell when the database is \
                 free — restart Holon to retry. Until then Holon keeps its view of the vault in \
                 memory. Every edit is saved",
                vec![path.clone(), error.clone()],
            ),

            Self::UndoHistoryClearedAtBoot { entries } => ConditionDetail::prose(format!(
                "{entries} step{} from the previous session were discarded",
                if *entries == 1 { "" } else { "s" }
            )),

            Self::BearerTicketEnrollment { peer } => ConditionDetail::prose(format!(
                "peer {peer} joined by presenting the share ticket. Anyone the ticket was \
                 forwarded to could have joined instead. The share works as before. \
                 {UNSHARING_DELETES_GUEST_COPY}"
            )),

            Self::PeerUpdateRefused { peer, error } => ConditionDetail::with_body(
                format!(
                    "this device refused edits from peer {peer}: they build on history this \
                     device no longer holds. The edits stay on the peer"
                ),
                vec![error.clone()],
            ),

            Self::SyncProtocolMismatch { peer } => ConditionDetail::prose(format!(
                "peer {peer} runs another sync protocol, so nothing was synced. Update Holon on \
                 both devices to the same version"
            )),

            Self::SyncStopped { peer, reason } => {
                let why = match reason {
                    SyncStop::UpdateTooLarge { bytes, limit } => format!(
                        "the update is too large to sync: {} MiB, and at most {} MiB can be sent",
                        bytes.div_ceil(MIB),
                        limit / MIB
                    ),
                    SyncStop::NoAnswer { waited } => format!(
                        "the other device did not answer in time ({} s)",
                        waited.as_secs()
                    ),
                };
                ConditionDetail::prose(format!(
                    "{why}. Each device keeps its own content. The other device is peer {peer}"
                ))
            }

            // Says what is and is not at risk, because "no recovery code"
            // reads as "my data is one keychain away from gone" and that is
            // not what happened.
            Self::OwnerRecoveryCodeNotShown => ConditionDetail::prose(
                "this device made its sharing identity key on the first share, and its one-time \
                 recovery code could not be shown. Shared content and peer access are unaffected; \
                 if the keychain entry is lost, this device's shares stop being advertised until \
                 it is shared again",
            ),

            Self::ShareWaitingOnKeychain => ConditionDetail::prose(format!(
                "share {subject} is waiting to read its secrets from the keychain; answer the \
                 keychain prompt to let it continue"
            )),

            // The warning is a BODY line: with real ids the cap would cut it.
            Self::NestedShareLoaded { mount } => ConditionDetail::with_body(
                format!(
                    "shared tree {subject} contains another share (mount {mount}). Holon does not \
                     support a share inside a share, so pages in it may not resolve. Only \
                     separate shares of its parts work."
                ),
                vec![UNSHARING_DELETES_GUEST_COPY.to_string()],
            ),

            // The warning and the block ids are BODY lines: the cap would cut
            // the one, and the user finds the mounts by the other.
            Self::DuplicateMount {
                canonical,
                duplicates,
            } => ConditionDetail::with_body(
                format!(
                    "shared tree {subject} is mounted more than once, because two of your devices \
                     accepted it before they synced. Holon shows it at {canonical}. Keep all of \
                     them: deleting one as a block ends the share for all of them."
                ),
                [
                    format!("{UNSHARING_DELETES_GUEST_COPY} The mounts:"),
                    canonical.clone(),
                ]
                .into_iter()
                .chain(duplicates.iter().cloned())
                .collect(),
            ),

            Self::VaultBacklogIngesting { done, total } => ConditionDetail::with_body(
                format!(
                    "Holon syncs the files in {subject}; {done} of its {total} read-only files \
                     are read so far, and the rest appear as they are read."
                ),
                vec![],
            ),

            Self::WatchViewsRebuilding => ConditionDetail::prose(
                "every watched view is being dropped and recreated; lists may lag until it \
                 finishes",
            ),

            Self::ProfileRefused { error } => ConditionDetail::with_body(
                format!("the entity profile in {subject} is not applied — fix it:"),
                vec![error.clone()],
            ),

            Self::TypeProfileRefused(refusal) => ConditionDetail::with_body(
                format!(
                    "the profile of type {subject} ({}) is not applied — fix the {} of variant \
                     '{}':",
                    refusal.origin, refusal.part, refusal.variant
                ),
                vec![refusal.text.clone(), refusal.reason.clone()],
            ),

            Self::IntegrationTypeRefused { types } => ConditionDetail::with_body(
                format!(
                    "integration {subject} is not running: {} of its datatypes name a home that \
                     cannot carry them. Fix the sidecar and restart:",
                    types.len()
                ),
                types
                    .iter()
                    .map(|t| {
                        format!(
                            "{}{} (home `{}`): {}",
                            t.type_name,
                            t.field
                                .as_ref()
                                .map(|f| format!(" field `{f}`"))
                                .unwrap_or_default(),
                            t.home,
                            t.reason
                        )
                    })
                    .collect(),
            ),

            // The paths are BODY lines: the user opens them to compare and
            // delete one, so they must survive the headline cap.
            Self::BlockInTwoFiles {
                owner_file,
                copy_files,
            } => ConditionDetail::with_body(
                format!(
                    "{subject} is in {} files. The first stays authoritative; compare the two \
                     before you delete one:",
                    1 + copy_files.len()
                ),
                std::iter::once(owner_file.clone())
                    .chain(copy_files.iter().cloned())
                    .collect(),
            ),

            Self::BlockEditedInTwoFiles {
                owner_file,
                copy_files,
            } => ConditionDetail::with_body(
                format!(
                    "{subject} was edited in Holon and in another file. Both are kept; compare \
                     the two before you delete one:",
                ),
                std::iter::once(owner_file.clone())
                    .chain(copy_files.iter().cloned())
                    .collect(),
            ),

            Self::DeletedBlockKeptInFile { file } => ConditionDetail::with_body(
                format!("{subject} was deleted in Holon, but a copy of it is still in:"),
                vec![file.clone()],
            ),

            Self::DeletionUndoneBlockInOtherFile { file, copy_files } => {
                ConditionDetail::with_body(
                    format!(
                        "{subject} was deleted from {file}, and Holon put it back because the \
                         files listed hold a copy of it. Delete it from them too, and the \
                         deletion stands:"
                    ),
                    copy_files.clone(),
                )
            }

            Self::DeletionEndedByEdit { file } => ConditionDetail::with_body(
                format!(
                    "{subject} was deleted from {file}, and Holon put it back because another \
                     file held a copy of it. It was edited since, so the deletion no longer \
                     stands and the block stays. Delete it again where you want it gone."
                ),
                vec![file.clone()],
            ),

            Self::DeletedBlockChangedInHolon { file } => ConditionDetail::with_body(
                format!(
                    "{subject} was deleted from the file below. Holon had changed or moved it, a \
                     block above it or a block below it, and that change was not in the file yet, \
                     so Holon put it back. Delete it again to remove it."
                ),
                vec![file.clone()],
            ),

            // Both ids are BODY lines: the user compares them against the
            // `#+ID` line they wrote, so neither may be cut.
            Self::CompanionPageIdOverruled {
                existing_id,
                companion_id,
            } => ConditionDetail::with_body(
                format!(
                    "{subject} already belongs to a page, so the `#+ID` of its companion file is \
                     not applied and the folder keeps that page. Remove the `#+ID` line, or set it \
                     to the page's id. The page's id and the one in the file:"
                ),
                vec![existing_id.clone(), companion_id.clone()],
            ),

            Self::FileEditOverruled {
                file,
                file_text,
                change,
                conflict_copy,
            } => {
                let overruled = match change {
                    HolonChange::Edited { fields } => format!(
                        "{file} and Holon changed {subject} in different ways. Holon's version \
                         stands for: {}. Every other change of the file was applied.",
                        fields.join(", "),
                    ),
                    HolonChange::Deleted | HolonChange::Moved => format!(
                        "{subject} was {change} in Holon, and {file} was edited before Holon \
                         wrote that back. Holon's change stands; the file's text was not applied \
                         and is replaced on the next write."
                    ),
                };
                ConditionDetail::with_body(
                    format!(
                        "{overruled} The whole file as you saved it is kept in {conflict_copy}. \
                         The block in the file was:"
                    ),
                    vec![file_text.clone()],
                )
            }

            Self::HolonEditOverruled {
                file,
                holon_text,
                conflicts,
                conflict_copy,
            } => ConditionDetail::with_body(
                format!(
                    "{file} and Holon held different versions of {subject}, and you kept \
                     {file}. Holon's version was replaced where the two differed ({}). It is \
                     kept in {conflict_copy}. Holon's version was:",
                    conflicts.join("; "),
                ),
                vec![holon_text.clone()],
            ),

            Self::VaultSyncNotStarted { cause } => ConditionDetail::with_body(
                format!(
                    "Holon is not syncing the files in {subject}: {cause}. Restart Holon after \
                     fixing the cause."
                ),
                vec![],
            ),

            Self::VaultStateUnreadable { kept_as, reason } => ConditionDetail::with_body(
                format!(
                    "{subject} could not be read ({reason}). Holon kept it as it was at \
                     {kept_as} and started without what it could not read. It lists deletions \
                     Holon undid because another file held a copy; those lines are back in \
                     their files. Delete them again where you want them gone."
                ),
                vec![kept_as.clone()],
            ),

            Self::VaultStartIncomplete { step, cause } => ConditionDetail::with_body(
                format!(
                    "Holon syncs the files in {subject}, but {step} failed at start: {cause}. \
                     Restart Holon after fixing the cause."
                ),
                vec![],
            ),

            Self::WrittenFilesUnrecorded { files, cause } => ConditionDetail::with_body(
                format!(
                    "Holon wrote these files in {subject} but could not record what it wrote \
                     ({cause}); the next start reads them again."
                ),
                files.clone(),
            ),

            Self::LoroUpdateLogTailDropped { bytes, reason } => ConditionDetail::prose(format!(
                "Holon dropped the last {bytes} bytes of {subject} at start, a save a crash cut \
                 short ({reason}). Edits made just before the crash may be missing."
            )),

            Self::LoroSnapshotSetAside { moved, cause } => ConditionDetail::with_body(
                format!(
                    "Holon could not read {subject} ({cause}) and rebuilt the store from the org \
                     files. Edits that only reached the store, such as ones received from a \
                     peer, may be missing. The unreadable files are kept at:"
                ),
                moved.clone(),
            ),

            Self::ViewEngineStopped(reason) => ConditionDetail::prose(format!(
                "Holon's view engine stopped: {reason}. Its views keep the state before the \
                 error until Holon restarts."
            )),

            Self::OperationCatalogStopped(reason) => ConditionDetail::prose(format!(
                "Rows stopped following Holon's operation catalog: {reason}. An operation \
                 registered from now on can be run but appears on no row until Holon restarts."
            )),

            Self::DatabaseStuck {
                command,
                running_secs,
                ..
            } => ConditionDetail::prose(format!(
                "Holon's database has run one {command} command for {running_secs} s without \
                 finishing. Every read and write waits behind it. The log has the full report."
            )),

            Self::DatabaseWatchFailed { cause } => {
                ConditionDetail::prose(format!("Holon's watch over its database failed: {cause}."))
            }

            Self::DerivedFieldNotComputed {
                block_id,
                field,
                reason,
            } => ConditionDetail::prose(format!(
                "Holon could not compute {field} of {block_id}: {reason}. It shows no value \
                 until the next computation succeeds."
            )),

            Self::RequiredTargetMissing { targets } => ConditionDetail::prose(format!(
                "{subject} requires {}, which does not exist. Make it, or change the requirement.",
                targets.join(", ")
            )),
            Self::RequiredTargetWithoutState { targets } => ConditionDetail::prose(format!(
                "{subject} requires {}, which has no task state, so nobody can do it. Give it a \
                 task state, or change the requirement.",
                targets.join(", ")
            )),
            Self::RequirementCircle { members } => ConditionDetail::prose(format!(
                "These tasks wait for each other, so none of them can start: {}. Take one of the \
                 requirements out.",
                members.join(", ")
            )),
            Self::BlockFieldUnreadable {
                block_id,
                field,
                stored,
                reason,
            } => ConditionDetail::prose(format!(
                "{block_id} stores {field} as {stored}, which Holon cannot read ({reason}), so it \
                 shows the default {field}. Write a valid {field} with set_field to fix it."
            )),

            Self::StoredBlockTypesUnaudited { error } => ConditionDetail::with_body(
                format!(
                    "Holon could not check the stored block types in {subject}, so a block whose \
                     type it cannot read shows untyped without a warning."
                ),
                vec![error.clone()],
            ),

            // A doorbell: every record is read in full in the crash history,
            // which the profile's remedy opens.
            Self::PreviousRunPanicked {
                message, earlier, ..
            } => {
                let runs = match 1 + earlier.runs() {
                    1 => "1 earlier run".to_string(),
                    runs => format!("{runs} earlier runs"),
                };
                ConditionDetail::prose(format!(
                    "Holon crashed in {runs}; the newest at {subject}: {}",
                    one_line(message)
                ))
            }

            Self::TaskPanicked { message, thread } => ConditionDetail::with_body(
                format!(
                    "An internal error stopped {thread}; what it was doing does not continue \
                     until Holon restarts."
                ),
                vec![subject.to_string(), message.clone()],
            ),

            Self::PanicRecordUnreadable { reason } => ConditionDetail::prose(format!(
                "Holon cannot read {subject} among its records of internal errors: {reason}. \
                 It stays where it is, and the records beside it are still shown."
            )),

            Self::PanicRecordUnwritable { reason } => ConditionDetail::prose(format!(
                "Holon cannot keep a record of internal errors in {subject}: {reason}. If it \
                 stops because of one, the next start does not say why."
            )),

            Self::PanicConditionsUnavailable { reason } => ConditionDetail::prose(format!(
                "Holon cannot show an internal error while it runs: {reason}. The next start \
                 shows the last one."
            )),

            Self::TypeTableRefused {
                table,
                why,
                quarantined,
            } => {
                let mut body = vec![why.clone()];
                body.extend(
                    quarantined.iter().map(|q| {
                        format!("Rows are kept, unread, in {} ({} rows).", q.name, q.rows)
                    }),
                );
                if quarantined.is_empty() {
                    body.push(format!(
                        "Remedy: forget Holon's record and serve {subject} from a new empty \
                         {table}."
                    ));
                } else {
                    let names: Vec<&str> = quarantined.iter().map(|q| q.name.as_str()).collect();
                    let rows: u64 = quarantined.iter().map(|q| q.rows).sum();
                    body.push(format!(
                        "Remedy: drop {}, {rows} rows lost, and serve {subject} from a new empty \
                         {table}. To keep rows, copy them out with SQL first.",
                        names.join(", ")
                    ));
                }
                ConditionDetail::with_body(
                    format!(
                        "{subject} is not available: Holon does not serve its stored table \
                         {table}, and no row was changed."
                    ),
                    body,
                )
            }

            Self::TypeRowsSetAside { table, rows } => ConditionDetail::prose(format!(
                "{subject} has other fields since the join. What the database of this device had \
                 of it before, {rows} rows, is kept in its table {table} and not shown."
            )),

            Self::TableColumnsAdded {
                table,
                added,
                undeclared,
                rows,
            } => ConditionDetail::with_body(
                format!(
                    "{table} of {subject} gained the declared columns {}; its {rows} rows are kept.",
                    added.join(", ")
                ),
                undeclared
                    .iter()
                    .map(|c| format!("kept undeclared column {c}"))
                    .collect(),
            ),

            Self::TableRebuilt { diff, rows } => ConditionDetail::with_body(
                format!(
                    "{subject} did not match its declaration, so it was recreated empty and \
                     refilled from the org files and the Loro store; its {rows} stored rows \
                     were dropped."
                ),
                vec![diff.clone()],
            ),

            Self::TableReshaped { diff, rows } => ConditionDetail::with_body(
                format!(
                    "{subject} did not match its declaration, so its {rows} rows were copied \
                     into the declared shape; values of columns it no longer declares are gone."
                ),
                vec![diff.clone()],
            ),

            Self::SchemaModuleFailed { error } => ConditionDetail::with_body(
                format!("not all {subject} tables could be set up; what failed is below."),
                vec![error.clone()],
            ),

            Self::ClockNotRunning { error } => ConditionDetail::with_body(
                "Holon's clock did not start, so what depends on today's date does not \
                 change with it. It starts with the next Holon start that can set up the \
                 clock table.",
                vec![error.clone()],
            ),

            // The link path is a PAYLOAD the user must find whole; the cause
            // names its target.
            Self::ConfigFileUnusable { path, cause } => ConditionDetail::with_body(
                "The settings file cannot be used, so Holon runs on its defaults and saves no \
                 setting. Repoint the link to an existing file or remove it, then restart Holon.",
                vec![path.clone(), cause.clone()],
            ),

            Self::DeviceKeyFileRemoved { files } => ConditionDetail::with_body(
                format!(
                    "The old device key file in {subject} was removed unread. This device has a \
                     new identity, so paired devices and shares must pair it again. Removed:"
                ),
                files.clone(),
            ),

            Self::DeviceKeyFileNotRemoved { files } => ConditionDetail::with_body(
                format!(
                    "Holon could not remove the old device key file in {subject}. It was not \
                     read and is not used; remove it yourself:"
                ),
                files.clone(),
            ),

            Self::DeviceKeyCorrupt {
                service,
                account,
                len,
            } => ConditionDetail::with_body(
                format!(
                    "Sharing and pairing are off: the device key entry holds {len} bytes, which \
                     is not a key. Shared content stays editable. A new device key gives this \
                     device a new peer identity, so paired devices and share rosters must pair \
                     or enroll it again. The old entry is kept as \
                     {account}.unreadable-<time of the replacement>. Keychain entry:"
                ),
                vec![format!("{service} / {account}")],
            ),

            Self::DeviceKeyUnavailable { cause } => ConditionDetail::with_body(
                "Sharing and pairing are off: the keychain could not be read. Nothing was \
                 changed. Retry when the keychain is available.",
                vec![cause.clone()],
            ),

            Self::DeviceKeyReplaced { service, aside } => ConditionDetail::with_body(
                "This device has a new device key, so paired devices and share rosters must \
                 pair or enroll it again. The unreadable entry is kept as:",
                vec![format!("{service} / {aside}")],
            ),

            Self::HomeNotSet { cause } => ConditionDetail::with_body(
                "Go Home has no page to show. Set the :home: property of the Main Panel block \
                 in index.org to the id of the page Home should show.",
                vec![cause.clone()],
            ),
        }
    }
}

/// How many characters of a panic message one line shows.
const ONE_LINE_CHARS: usize = 120;

/// The first line of `message`, cut to [`ONE_LINE_CHARS`]; `…` marks text
/// left out.
fn one_line(message: &str) -> String {
    let mut lines = message.lines();
    let first = lines.next().unwrap_or("");
    let cut: String = first.chars().take(ONE_LINE_CHARS).collect();
    if cut.len() < first.len() || lines.any(|l| !l.trim().is_empty()) {
        format!("{cut}…")
    } else {
        cut
    }
}

#[cfg(test)]
mod tests;
