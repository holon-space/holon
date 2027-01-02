//! The notices of the file sync as conditions, and the user's answers to them.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::hash::DefaultHasher;
use std::hash::Hash;
use std::hash::Hasher;
use std::path::Path;
use std::sync::Arc;
use std::sync::Mutex;

use fluxdi::Injector;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::OperationDescriptor;
use holon_api::OperationParam;
use holon_api::RenderLoss;
use holon_api::TypeHint;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
use holon_conditions::FileSyncChoice;
use holon_conditions::FileSyncKind;
use holon_conditions::FileSyncNotice;
use holon_conditions::FileSyncQuestion;
use holon_conditions::condition_detail::ConditionDetail;
use holon_conditions::file_sync_notice::VAULT_SUBJECT;
use holon_core::FormatRegistry;
use holon_core::OperationProvider;
use holon_core::OperationResult;
use holon_core::Result;
use holon_core::storage::types::StorageEntity;
use holon_file_sync::Event;
use holon_file_sync::Notice;
use holon_file_sync::notice::About;
use holon_file_sync::notice::Answer;
use holon_file_sync::notice::By;
use holon_file_sync::notice::Choice;
use holon_file_sync::notice::PageOfCopy;
use holon_file_sync::notice::Question;
use holon_file_sync::notice::Versions;
use holon_file_sync::notice::What;
use holon_file_sync::record::Cause;
use holon_file_sync::record::Overruled;
use holon_file_sync::record::WhyNoFile;
use holon_file_sync::types::FileKey;
use holon_file_sync::types::UnreadPlace;
use tokio::sync::mpsc::UnboundedSender;

/// What the store says of the blocks that a notice names.
#[derive(Default)]
pub struct Titles {
    /// The title of each page, and for a line the title of the page that it is
    /// on.
    pub of: BTreeMap<EntityUri, String>,
    /// The language and the id of each code block with the same code below
    /// one parent, under each of them.
    pub same_code: BTreeMap<EntityUri, Vec<String>>,
    /// Each line that is no page.
    pub placed: BTreeMap<EntityUri, Placed>,
}

/// Where a line stands now.
#[derive(Clone, Copy)]
pub struct Placed {
    pub kind: LineKind,
    /// Below the page itself and no headline.
    pub at_top: bool,
}

#[derive(Clone, Copy, PartialEq)]
pub enum LineKind {
    Headline,
    Image,
    CodeBlock,
}

impl LineKind {
    fn name(self) -> &'static str {
        match self {
            Self::Headline => "headline",
            Self::Image => "image",
            Self::CodeBlock => "code block",
        }
    }
}

impl Placed {
    fn place(self) -> &'static str {
        match (self.kind, self.at_top) {
            (LineKind::Headline, true) => "on the first level of the page",
            (LineKind::Headline, false) => "below another headline of the page",
            (_, true) => "at the top of the page, above its first headline",
            (_, false) => "below a headline of the page",
        }
    }
}

/// How many notices of one kind a condition names, and how many files a notice.
const NAMED: usize = 4;

const KEPT_FOLDER: &str = ".holon/kept/";

/// One condition and the notices that it names.
struct Shown {
    condition: Condition,
    named: Vec<Notice>,
}

/// Keeps the conditions on the bus equal to the standing notices, and gives the
/// user's answers to the loop of the file sync.
pub struct FileSyncNotices {
    bus: Arc<ConditionBus>,
    /// The loop has the other end.
    events: UnboundedSender<Event>,
    shown: Mutex<BTreeMap<(String, FileSyncKind), Shown>>,
}

/// A notice of the loop itself, which the core does not know.
fn about_the_vault(
    kind: FileSyncKind,
    headline: &str,
    why: String,
) -> ((String, FileSyncKind), Shown) {
    let condition = Condition {
        subject: VAULT_SUBJECT.to_string(),
        reason: ConditionKind::FileSync(FileSyncNotice {
            kind,
            detail: ConditionDetail::with_body(headline, vec![why]),
            question: None,
        }),
    };
    let named = Vec::new();
    (
        (VAULT_SUBJECT.to_string(), kind),
        Shown { condition, named },
    )
}

impl FileSyncNotices {
    pub fn new(bus: Arc<ConditionBus>, events: UnboundedSender<Event>) -> Self {
        Self {
            bus,
            events,
            shown: Mutex::default(),
        }
    }

    /// `notices`: all that stand now. A notice with a question is a condition
    /// of its own; all others of one kind are one condition. `unwatched`: why
    /// the folder of the vault is not watched.
    pub fn show(&self, notices: Vec<Notice>, unwatched: Option<&str>, titles: &Titles) {
        let mut groups: BTreeMap<(String, FileSyncKind), Vec<Notice>> = BTreeMap::new();
        for notice in notices {
            let subject = match notice.question {
                Some(_) => subject(&notice.about),
                None => VAULT_SUBJECT.to_string(),
            };
            groups
                .entry((subject, kind(&notice.what)))
                .or_default()
                .push(notice);
        }
        let unwatched = unwatched.map(|why| {
            about_the_vault(
                FileSyncKind::NotWatched,
                "Holon is not told when another program changes a file in your folder. It still \
                 finds each change, but about a minute later. When the cause is corrected, this ends \
                 by itself. The reason:",
                why.to_string(),
            )
        });
        let now: BTreeMap<_, _> = groups
            .into_iter()
            .map(|((subject, kind), notices)| {
                let (told, named) = told(kind, notices, titles);
                let condition = Condition {
                    subject: subject.clone(),
                    reason: ConditionKind::FileSync(told),
                };
                ((subject, kind), Shown { condition, named })
            })
            .chain(unwatched)
            .collect();
        self.replace(now);
    }

    /// Lists each file whose text Holon does not take, under its format.
    pub fn list_refused(
        &self,
        notices: &[Notice],
        titles: &Titles,
        root: &Path,
        formats: &FormatRegistry,
    ) {
        let mut files: BTreeMap<String, BTreeMap<String, String>> = BTreeMap::new();
        for notice in notices {
            let (About::File(file), true) = (&notice.about, not_taken(&notice.what)) else {
                continue;
            };
            let path = root.join(file.as_str());
            // So the core tells a folder that it cannot list, too.
            let folder = matches!(notice.what, What::CannotRead(_)) && !formats.handles(&path);
            if planted_faults::fault!("holon-app::a-closed-folder-needs-a-format", folder, false) {
                continue;
            }
            let adapter = formats
                .require(&path)
                .expect("the file sync knows only files of a format");
            let detail = detail(notice, titles);
            let reason = std::iter::once(detail.headline).chain(detail.body);
            files
                .entry(adapter.format_name().to_string())
                .or_default()
                .insert(
                    path.display().to_string(),
                    reason.collect::<Vec<_>>().join("\n"),
                );
        }
        self.bus.list_refused_files(files);
    }

    /// The loop could not load what it needs and tries again. The next `show`
    /// ends this notice.
    pub fn cannot_start(&self, why: String) {
        self.show_alone(
            FileSyncKind::CannotStart,
            "Holon cannot start to sync your files, and tries again. Until then no change goes \
             into a file or comes from one. The reason:",
            why,
        );
    }

    /// The loop ended by a fault, so nobody takes an answer any more.
    pub fn stopped(&self, why: String) {
        self.show_alone(
            FileSyncKind::Stopped,
            "Holon does not sync your files any more: no change goes into a file or comes from \
             one. Start Holon again. The reason:",
            why,
        );
    }

    fn show_alone(&self, kind: FileSyncKind, headline: &str, why: String) {
        self.replace(BTreeMap::from([about_the_vault(kind, headline, why)]));
    }

    fn replace(&self, now: BTreeMap<(String, FileSyncKind), Shown>) {
        let mut shown = self.shown.lock().unwrap();
        for (key, old) in shown.iter() {
            if !now.contains_key(key) {
                self.bus.clear(&old.condition.condition_key());
            }
        }
        for (key, new) in &now {
            if shown.get(key).map(|old| &old.condition) != Some(&new.condition) {
                self.bus.emit(new.condition.clone());
            }
        }
        *shown = now;
    }

    fn answer(&self, choice: FileSyncChoice, about: &str, saw: &str) -> Result<()> {
        let (question, named) = self.asked_now(about, saw)?;
        if !question.choices.contains(&choice) {
            return Err(format!("{choice:?} is no answer to the notice about {about}").into());
        }
        let choice = match choice {
            FileSyncChoice::AcceptRemoval => Choice::AcceptRemoval,
            FileSyncChoice::RewriteFromStore => Choice::RewriteFromStore,
            FileSyncChoice::Close => {
                return named
                    .into_iter()
                    .try_for_each(|notice| self.send(Event::Close(notice.about, notice.what)));
            }
        };
        let question = named
            .into_iter()
            .find_map(|notice| notice.question)
            .expect("only a notice with a question offers this choice");
        let answer = Answer {
            choice,
            saw: question.saw,
            by: By::User,
        };
        self.send(Event::Answer(question.asked, answer))
    }

    /// The question about `about` whose text is the one that the user saw.
    fn asked_now(&self, about: &str, saw: &str) -> Result<(FileSyncQuestion, Vec<Notice>)> {
        let shown = self.shown.lock().unwrap();
        shown
            .iter()
            .filter(|((subject, _), _)| subject == about)
            .find_map(|(_, shown)| match &shown.condition.reason {
                ConditionKind::FileSync(FileSyncNotice {
                    question: Some(question),
                    ..
                }) if question.saw == saw => Some((question.clone(), shown.named.clone())),
                _ => None,
            })
            .ok_or_else(|| {
                format!("the notice about {about} changed or ended after you read it").into()
            })
    }

    fn send(&self, event: Event) -> Result<()> {
        self.events
            .send(event)
            .map_err(|_| "the file sync has stopped, so nobody takes the answer".into())
    }
}

/// Whether the notice says that Holon does not take the text of a file.
fn not_taken(what: &What) -> bool {
    matches!(
        what,
        What::CannotRead(_)
            | What::SecondFile { .. }
            | What::Refused(
                Cause::SecondFile { .. }
                    | Cause::Emptied
                    | Cause::NoPage(_)
                    | Cause::CutInLetter
                    | Cause::ShareNotHere
                    | Cause::SecondNameOfSlot { .. }
            )
    )
}

fn subject(about: &About) -> String {
    match about {
        About::Vault => VAULT_SUBJECT.to_string(),
        About::File(file) => file.as_str().to_string(),
        About::Page(id) | About::Line(id) => id.to_string(),
    }
}

fn kind(what: &What) -> FileSyncKind {
    match what {
        What::CannotRead(_) => FileSyncKind::CannotRead,
        What::NotOnThisDisk => FileSyncKind::NotOnThisDisk,
        What::Refused(_) => FileSyncKind::Refused,
        What::SecondFile { .. } => FileSyncKind::SecondFile,
        What::KeptCopy { .. } => FileSyncKind::KeptCopy,
        What::GoneAtStart { .. } => FileSyncKind::GoneAtStart,
        What::FolderEmptied { .. } => FileSyncKind::FolderEmptied,
        What::SharedStays { .. } => FileSyncKind::SharedStays,
        What::PutBack => FileSyncKind::PutBack,
        What::Overruled(_) => FileSyncKind::Overruled,
        What::OldTitle(_) => FileSyncKind::OldTitle,
        What::LinesStay(_) => FileSyncKind::LinesStay,
        What::NoFile(_) | What::RefusedFileOver { .. } => FileSyncKind::NoFile,
        What::NotInFormat(_) => FileSyncKind::NotInFormat,
        What::ShareInFileOf(_) => FileSyncKind::ShareInFileOf,
        What::VaultNotThere => FileSyncKind::VaultNotThere,
        What::GoneTogether { .. } => FileSyncKind::GoneTogether,
        What::WriteWaits(_) => FileSyncKind::WriteWaits,
        What::CanBeItsFile(_) => FileSyncKind::CanBeItsFile,
        What::OtherPageInFolderFile(_) => FileSyncKind::OtherPageInFolderFile,
        What::SyncConflictFile => FileSyncKind::SyncConflictFile,
        What::OrderNotKnown => FileSyncKind::OrderNotKnown,
        What::RecordNotSaved(_) => FileSyncKind::RecordNotSaved,
        What::TextWaitsInSlot(_) => FileSyncKind::TextWaitsInSlot,
        What::OldFileInUse(_) => FileSyncKind::OldFileInUse,
        What::NotReachable => FileSyncKind::NotReachable,
    }
}

/// One condition of all `notices` of a kind, and those of them that it names.
fn told(
    kind: FileSyncKind,
    notices: Vec<Notice>,
    titles: &Titles,
) -> (FileSyncNotice, Vec<Notice>) {
    if kind == FileSyncKind::KeptCopy {
        return told_copies(notices, titles);
    }
    let count = notices.len();
    let mut lines: Vec<String> = Vec::new();
    let mut named: Vec<Notice> = Vec::new();
    for notice in notices {
        let line = in_short(&notice, titles);
        if !lines.contains(&line) {
            if lines.len() == NAMED {
                continue;
            }
            lines.push(line);
        }
        named.push(notice);
    }
    let mut detail = detail(&named[0], titles);
    if count > 1 {
        detail
            .body
            .push(format!("{count} notices of this kind stand:"));
        detail.body.extend(lines);
    }
    if count > named.len() {
        detail
            .body
            .push(format!("and {} more", count - named.len()));
    }
    let question = match &named[0].question {
        Some(question) => {
            assert_eq!(count, 1, "two questions in {named:?}");
            Some(asked(question))
        }
        None => kind.user_closes().then(|| to_close(kind, &named)),
    };
    let told = FileSyncNotice {
        kind,
        detail,
        question,
    };
    (told, named)
}

/// All kept copies are one condition that names each of them, the newest first.
fn told_copies(mut copies: Vec<Notice>, titles: &Titles) -> (FileSyncNotice, Vec<Notice>) {
    // The name of a copy ends with its time.
    copies.sort_by_key(|copy| std::cmp::Reverse(copy_name(copy).1.to_string()));
    let (headline, body) = kept_copies(&copies, titles);
    let told = FileSyncNotice {
        kind: FileSyncKind::KeptCopy,
        detail: ConditionDetail::with_body(headline, body),
        question: Some(to_close(FileSyncKind::KeptCopy, &copies)),
    };
    (told, copies)
}

fn to_close(kind: FileSyncKind, named: &[Notice]) -> FileSyncQuestion {
    let mut hasher = DefaultHasher::new();
    format!("{named:?}").hash(&mut hasher);
    FileSyncQuestion {
        choices: vec![FileSyncChoice::Close],
        saw: format!("{}/{:016x}", kind.name(), hasher.finish()),
    }
}

/// The page file of a kept copy, without its ending, and the time.
fn copy_name(copy: &Notice) -> (&str, &str) {
    let About::File(at) = &copy.about else {
        panic!("{copy:?} is about no file")
    };
    let at = at.as_str();
    let at = at.strip_prefix(KEPT_FOLDER).unwrap_or(at);
    at.rsplit_once(".conflict-").unwrap_or((at, ""))
}

fn kept_copies(copies: &[Notice], titles: &Titles) -> (String, Vec<String>) {
    let mut pages: Vec<String> = Vec::new();
    for (page, _) in copies.iter().map(copy_name) {
        // The disk port names a copy so when its page had no file.
        let no_file = page
            .strip_prefix("pages/")
            .is_some_and(|hash| hash.len() == 64 && hash.bytes().all(|b| b.is_ascii_hexdigit()));
        let page = if no_file {
            "a page without a file".to_string()
        } else {
            format!("\u{201c}{page}\u{201d}")
        };
        if !pages.contains(&page) && pages.len() < NAMED {
            pages.push(page);
        }
    }
    let pages = pages.join(", ");
    let is_for_safety = |copy: &Notice| {
        let What::KeptCopy { page, .. } = &copy.what else {
            panic!("{copy:?} is about no copy")
        };
        matches!(page, Some(PageOfCopy::HasBoth(_)))
    };
    let that_went = if copies.iter().any(is_for_safety) {
        ""
    } else {
        " that no page showed when Holon kept them"
    };
    let headline = match copies {
        [copy] if is_for_safety(copy) => format!(
            "Both changes are in the page. Holon kept the file's text of {pages} for safety. \
             Delete the copy when you do not need it. It is in the hidden folder {KEPT_FOLDER} of \
             the vault:"
        ),
        [_] => format!(
            "Holon kept a copy of a text of {pages} that no page showed when Holon kept it. Delete \
             the copy when you do not need it. It is in the hidden folder {KEPT_FOLDER} of the vault:"
        ),
        _ => format!(
            "Holon kept {} copies of texts{that_went}. The newest are of {pages}. Delete \
             a copy when you do not need it. They are in the hidden folder {KEPT_FOLDER} of the \
             vault:",
            copies.len()
        ),
    };
    let lines = copies.iter().map(|copy| in_short(copy, titles)).collect();
    (headline, lines)
}

fn asked(question: &Question) -> FileSyncQuestion {
    FileSyncQuestion {
        choices: question.choices.iter().map(|c| offered(*c)).collect(),
        saw: saw_text(&question.saw),
    }
}

fn offered(choice: Choice) -> FileSyncChoice {
    match choice {
        Choice::AcceptRemoval => FileSyncChoice::AcceptRemoval,
        Choice::RewriteFromStore => FileSyncChoice::RewriteFromStore,
    }
}

fn saw_text(saw: &Versions) -> String {
    let hex = |hash: Option<holon_file_sync::types::TextHash>| match hash {
        Some(hash) => hash.0.iter().map(|byte| format!("{byte:02x}")).collect(),
        None => "none".to_string(),
    };
    format!("{}/{}", hex(saw.file), hex(saw.page))
}

fn page(id: &EntityUri, titles: &Titles) -> String {
    match titles.of.get(id) {
        Some(title) if title.trim().is_empty() => format!("the page without a title ({id})"),
        Some(title) => format!("the page \u{201c}{title}\u{201d}"),
        None => format!("the page (title not known, {id})"),
    }
}

fn name(notice: &Notice, titles: &Titles) -> String {
    match (&notice.about, &notice.what) {
        (About::Vault, _) => "the vault".to_string(),
        (About::File(file), _) => file.as_str().to_string(),
        // The core tells these two about the page itself.
        (About::Page(id), _) | (About::Line(id), What::OldTitle(_) | What::LinesStay(_)) => {
            page(id, titles)
        }
        (About::Line(id), What::Overruled(Overruled::Place)) => {
            let kind = titles
                .placed
                .get(id)
                .map_or("line", |placed| placed.kind.name());
            let article = if kind.starts_with('i') { "an" } else { "a" };
            format!("{article} {kind} of {}", page(id, titles))
        }
        (About::Line(id), _) => format!("a line of {}", page(id, titles)),
    }
}

fn placed(notice: &Notice, titles: &Titles) -> Option<Placed> {
    match &notice.about {
        About::Line(id) => titles.placed.get(id).copied(),
        _ => None,
    }
}

/// The name of the subject and what differs between two notices of one kind.
fn in_short(notice: &Notice, titles: &Titles) -> String {
    let page = |id: &EntityUri| page(id, titles);
    let differs = match &notice.what {
        What::CannotRead(reason) | What::WriteWaits(reason) | What::RecordNotSaved(reason) => {
            reason.to_string()
        }
        What::Refused(cause) => match cause {
            Cause::SecondFile { home } => format!("its page lives in {}", home.as_str()),
            Cause::Emptied => "it was emptied".to_string(),
            Cause::NoPage(reason)
            | Cause::CannotWrite(reason)
            | Cause::NoPath(reason)
            | Cause::DiskRefuses(reason) => reason.to_string(),
            Cause::CutInLetter => "its save was cut off".to_string(),
            Cause::ShareNotHere => "its shared page is not in Holon".to_string(),
            Cause::PathTaken { by } => format!("{} has its file name", page(by)),
            Cause::WouldLose { line } => match titles.same_code.get(line) {
                Some(blocks) => format!(
                    "code blocks with the same code: {}. {}",
                    blocks.join(", "),
                    make_different(blocks)
                ),
                None => format!("the new text would lack {line}"),
            },
            Cause::SecondNameOfSlot { slot } => format!("a second name of {}", slot.0),
        },
        What::SecondFile { home, same_text } => format!(
            "the page lives in {}{}",
            home.as_str(),
            if *same_text { ", same text" } else { "" }
        ),
        What::KeptCopy {
            lost, page: about, ..
        } => {
            let about = about.as_ref().map(|about| match about {
                PageOfCopy::MayBeIn(place) => format!(
                    "the page itself can still be in {}, which Holon cannot read now",
                    unread(place)
                ),
                PageOfCopy::IsBack => "the page is in Holon again".to_string(),
                PageOfCopy::HasHolonsLine { page: id, line } => format!(
                    "both sides changed the same word of {} of {}: the page shows Holon's \
                     line, and the text of the file is in this copy",
                    line.as_ref()
                        .map_or("a line".to_string(), |line| format!("the line {line}")),
                    page(id)
                ),
                PageOfCopy::HasBoth(id) => format!(
                    "both changes are in {}, and Holon kept the text of the file for safety",
                    page(id)
                ),
            });
            let parts = fields("without", lost).into_iter().chain(about);
            parts.collect::<Vec<_>>().join(", ")
        }
        What::NotInFormat(lost) => fields("without", lost).join(", "),
        What::GoneAtStart { copies } => paths(copies.iter()).join(", "),
        What::GoneTogether { files, .. } => paths(files.iter()).join(", "),
        What::FolderEmptied { pages } => format!("{pages} pages"),
        What::SharedStays { pages: 1 } => String::new(),
        What::SharedStays { pages } => format!("with {}", more_pages(*pages)),
        What::Overruled(Overruled::Place) => match placed(notice, titles) {
            Some(placed) => format!("it is {}", placed.place()),
            None => "the place from Holon stands".to_string(),
        },
        What::Overruled(Overruled::Life) => "it lives on".to_string(),
        What::Overruled(Overruled::OldText) => "the text from Holon stands".to_string(),
        What::OldTitle(old) => format!("before \u{201c}{old}\u{201d}"),
        What::LinesStay(lines) => count_of_lines(lines.len()),
        What::NoFile(WhyNoFile::GoneWithNews) => "its file went".to_string(),
        What::NoFile(WhyNoFile::Replaced { by, at }) => {
            format!("{} is at {}", page(by), at.as_str())
        }
        What::RefusedFileOver { at } => format!("the file of another page is at {}", at.as_str()),
        What::NoFile(WhyNoFile::Going { at }) => format!("{} was deleted", at.as_str()),
        What::ShareInFileOf(other) | What::OtherPageInFolderFile(other) => page(other),
        What::CanBeItsFile(other) => other.as_str().to_string(),
        What::TextWaitsInSlot(slot) => slot.0.clone(),
        What::OldFileInUse(programs) => Vec::from_iter(programs.iter().cloned()).join(", "),
        What::NotOnThisDisk
        | What::PutBack
        | What::VaultNotThere
        | What::SyncConflictFile
        | What::OrderNotKnown
        | What::NotReachable => String::new(),
    };
    let name = name(notice, titles);
    if differs.is_empty() {
        name
    } else {
        format!("{name}: {differs}")
    }
}

/// The pages of a share besides the one that its notice names.
fn more_pages(pages: usize) -> String {
    format!(
        "{} more page{}",
        pages - 1,
        if pages == 2 { "" } else { "s" }
    )
}

fn count_of_lines(count: usize) -> String {
    format!("{count} line{}", if count == 1 { "" } else { "s" })
}

/// The first of `files` and how many more there are.
fn paths<'a>(files: impl ExactSizeIterator<Item = &'a FileKey>) -> Vec<String> {
    let more = files.len().saturating_sub(NAMED);
    let mut lines: Vec<String> = files
        .take(NAMED)
        .map(|file| file.as_str().to_string())
        .collect();
    if more > 0 {
        lines.push(format!("and {more} more"));
    }
    lines
}

fn detail(notice: &Notice, titles: &Titles) -> ConditionDetail {
    let page = |id: &EntityUri| page(id, titles);
    let of = name(notice, titles);
    let (headline, body) = match &notice.what {
        What::CannotRead(reason) => (
            format!("Holon cannot read {of}. All other pages go on. The reason:"),
            vec![reason.to_string()],
        ),
        What::NotOnThisDisk => (
            format!(
                "Only a placeholder of {of} is on this device, so Holon does not know its text. \
                 Download the file to use it."
            ),
            vec![],
        ),
        What::Refused(cause) => refused(cause, &of, &page, titles),
        What::SecondFile { home, same_text } => (
            format!(
                "{of} is a second file of a page that lives in {}, and Holon does not read it. {} \
                 Or remove the id from the second one to make it a new page.",
                home.as_str(),
                if *same_text {
                    "Both have the same text. You can delete one of them."
                } else {
                    "Compare the two before you delete one."
                }
            ),
            vec![],
        ),
        What::KeptCopy { .. } => kept_copies(std::slice::from_ref(notice), titles),
        What::GoneAtStart { copies } => (
            "At its start Holon found page files without a page, or pages without their file, \
             and removed what was left. It kept a copy of each:"
                .to_string(),
            paths(copies.iter()),
        ),
        What::FolderEmptied { pages } => (
            format!(
                "No page file is left in {of}, and {pages} pages went with their files. If the \
                 disk of the folder is away, connect it again. Else close this notice."
            ),
            vec![],
        ),
        What::SharedStays { pages: 1 } => (
            format!(
                "The file of {of} went, but the page is shared, so Holon makes the file again. To \
                 delete it for everybody, delete it in Holon."
            ),
            vec![],
        ),
        What::SharedStays { pages } => (
            format!(
                "The files of {of} and {} went, but they are shared, so Holon makes the files \
                 again. To delete them for everybody, delete them in Holon.",
                more_pages(*pages),
            ),
            vec![],
        ),
        What::PutBack => (
            format!(
                "The text of {of}, or a part of it, was deleted, and it is back. Delete it \
                 again if you do not want it."
            ),
            vec![],
        ),
        What::Overruled(Overruled::Place) => {
            let now = placed(notice, titles).map_or(String::new(), |placed| {
                format!(": the {} is {}", placed.kind.name(), placed.place())
            });
            (
                format!(
                    "Holon and a file had different places for {of}. The place from Holon \
                     stands{now}. If you want another place, move it."
                ),
                vec![],
            )
        }
        What::Overruled(Overruled::Life) => (
            format!(
                "{of} was deleted, but a file still has a copy, so it lives on. Values that the \
                 file does not show can be missing."
            ),
            vec![],
        ),
        What::Overruled(Overruled::OldText) => (
            format!("The file brought an older text of {of}. The newer text from Holon stands."),
            vec![],
        ),
        What::OldTitle(old) => (
            format!(
                "{of} has the name of its file as its title now. The title before was \
                 \u{201c}{old}\u{201d}, and no file shows it."
            ),
            vec![],
        ),
        What::LinesStay(lines) => (
            {
                let count = count_of_lines(lines.len());
                let (are, them) = if lines.len() == 1 {
                    ("is", "it")
                } else {
                    ("are", "them")
                };
                format!(
                    "{count} of {of} that a save of its file lacked {are} back. If you deleted \
                     {them}, delete {them} again."
                )
            },
            vec![],
        ),
        What::NoFile(WhyNoFile::GoneWithNews) => (
            format!(
                "The file of {of} went, and Holon has changes that were never in the file. \
                 Accept the removal to delete the page, or write the file again from Holon."
            ),
            vec![],
        ),
        What::NoFile(WhyNoFile::Replaced { by, at }) => (
            format!(
                "{of} has no file: {} is at {} now. Rename one of the two pages, or write the \
                 file again from Holon when this is offered.",
                page(by),
                at.as_str()
            ),
            vec![],
        ),
        What::RefusedFileOver { at } => (
            format!(
                "{of} has no file: the file of another page is at {} now, and Holon cannot read \
                 it. The text of {of} is only in Holon. Correct the file {}.",
                at.as_str(),
                at.as_str()
            ),
            vec![],
        ),
        What::NoFile(WhyNoFile::Going { at }) => (
            format!(
                "The file {} was deleted, but {of} could not leave Holon yet. Holon tries again.",
                at.as_str()
            ),
            vec![],
        ),
        What::NotInFormat(lost) => (
            format!(
                "The file of {of} cannot hold all values of the page. They stay in Holon only."
            ),
            fields("Not in the file:", lost),
        ),
        What::ShareInFileOf(host) => (
            format!(
                "{of} is shared, but its text stands in the file of {}. Move it to a file of its \
                 own.",
                page(host)
            ),
            vec![],
        ),
        What::VaultNotThere => (
            "Holon does not find the folder of the vault. Your changes stay in Holon and go to \
             the files when the folder is back. Connect its disk, or put the folder back."
                .to_string(),
            vec![],
        ),
        What::GoneTogether { files, none_left } => (
            format!(
                "These files went from the vault together. Their pages stay in Holon, and Holon \
                 writes no file for them.{} Put a file back to end this, or delete its page in \
                 Holon.",
                if *none_left {
                    " New pages wait for their files too."
                } else {
                    ""
                }
            ),
            paths(files.iter()),
        ),
        What::WriteWaits(reason) => (
            format!(
                "The sync of {of} has to wait. Your changes stay where you made them: in Holon, \
                 or in the file. Holon tries again. The reason:"
            ),
            vec![reason.to_string()],
        ),
        What::CanBeItsFile(other) => (
            format!(
                "{of} has no file yet. {} can be its file, but Holon cannot read it. Make that \
                 file readable, or remove it.",
                other.as_str()
            ),
            vec![],
        ),
        What::OtherPageInFolderFile(named) => (
            format!(
                "The file of the folder page {of} names {}. Put the id of the folder page back \
                 into the file.",
                page(named)
            ),
            vec![],
        ),
        What::SyncConflictFile => (
            format!(
                "A program that syncs folders made {of} beside the real file. Holon does not \
                 read it. Copy what you need into the real file, then delete this one."
            ),
            vec![],
        ),
        What::OrderNotKnown => (
            format!(
                "Holon does not know the order of the lines in {of}. Check the order and correct \
                 it by hand."
            ),
            vec![],
        ),
        What::RecordNotSaved(reason) => (
            format!(
                "Holon cannot save what it knows about the files of {of}. Do not close Holon \
                 before this ends. The reason:"
            ),
            vec![reason.to_string()],
        ),
        What::TextWaitsInSlot(slot) => (
            format!(
                "A text that somebody saved into a file of {of} is not in Holon yet. It is safe \
                 here:"
            ),
            vec![slot.0.clone()],
        ),
        What::OldFileInUse(programs) => (
            format!(
                "A program still has an old file of {of} open. Holon takes in what it saves \
                 there, but the program does not show newer text. Close the file in this program \
                 and open it again."
            ),
            programs.iter().cloned().collect(),
        ),
        What::NotReachable => (
            format!(
                "{of} is in Holon, but below no page, so Holon does not show it. It stays in the \
                 file. Move it below a page in the file."
            ),
            vec![],
        ),
    };
    ConditionDetail::with_body(sentence(headline, &notice.about), body)
}

/// A path keeps its spelling at the start of a sentence.
fn sentence(headline: String, about: &About) -> String {
    match about {
        About::File(_) => headline,
        About::Vault | About::Page(_) | About::Line(_) => {
            headline[..1].to_uppercase() + &headline[1..]
        }
    }
}

fn refused(
    cause: &Cause,
    of: &str,
    page: &dyn Fn(&EntityUri) -> String,
    titles: &Titles,
) -> (String, Vec<String>) {
    match cause {
        Cause::SecondFile { home } => (
            format!(
                "{of} shows a page that already lives in {}. Holon does not read the second \
                 file. Compare the two, then delete one, or remove the id from the second one to \
                 make it a new page.",
                home.as_str()
            ),
            vec![],
        ),
        Cause::Emptied => (
            format!(
                "{of} was emptied, and Holon still has its page. Accept the removal to delete \
                 the lines, write the file again from Holon, or save a text into the file."
            ),
            vec![],
        ),
        Cause::NoPage(reason) => (
            format!(
                "Holon cannot read the text of {of} as a page, so it takes nothing from it, \
                 and it writes nothing into it until the file is correct. Correct the file. \
                 The reason:"
            ),
            vec![reason.to_string()],
        ),
        Cause::CutInLetter => (
            format!(
                "The text of {of} ends in the middle of a letter, so its save was cut off. \
                 Holon writes nothing into it until you save the file again."
            ),
            vec![],
        ),
        Cause::CannotWrite(reason) => (
            format!(
                "Holon cannot write {of} into its file, because the format cannot hold one of \
                 the lines. Change this line in Holon:"
            ),
            vec![reason.to_string()],
        ),
        Cause::ShareNotHere => (
            format!(
                "{of} is the file of a shared page that is not in Holon. Holon does not change \
                 the file, because it can be the only copy. Accept the share again."
            ),
            vec![],
        ),
        Cause::NoPath(reason) => (
            format!(
                "Holon cannot name a file for {of}. Give this page, and each page above it, a \
                 title that can be the name of a file. The reason:"
            ),
            vec![reason.to_string()],
        ),
        Cause::PathTaken { by } => (
            format!(
                "{of} cannot get its file name, because {} has it. Rename one of the two pages.",
                page(by)
            ),
            vec![],
        ),
        Cause::DiskRefuses(reason) => (
            format!(
                "The disk refuses the change of {of}. Your text stays in Holon. Correct the \
                 cause:"
            ),
            vec![reason.to_string()],
        ),
        Cause::WouldLose { line } if titles.same_code.contains_key(line) => {
            let blocks = &titles.same_code[line];
            (
                format!(
                    "Holon did not write {of}, because {} code blocks of {} have the same code, \
                     and Holon cannot tell them apart. The file stays as it is. {} If the notice \
                     stays, report this as a fault of Holon. The blocks:",
                    blocks.len(),
                    page(line),
                    make_different(blocks)
                ),
                blocks.clone(),
            )
        }
        Cause::WouldLose { line } => (
            format!(
                "Holon did not write {of}, because the new text would lack a line of {}. The \
                 file stays as it is. Please report this as a fault of Holon.",
                page(line)
            ),
            vec![line.to_string()],
        ),
        Cause::SecondNameOfSlot { slot } => (
            format!(
                "A file of {of} that Holon moved aside has a second name (a hard link), so Holon \
                 keeps it. Delete the second name. The file is here:"
            ),
            vec![slot.0.clone()],
        ),
    }
}

fn make_different(blocks: &[String]) -> &'static str {
    match blocks.len() {
        2 => "Make the two different, or delete one of them.",
        _ => "Make them different, or delete all of them except one.",
    }
}

fn unread(place: &UnreadPlace) -> String {
    match place {
        UnreadPlace::File(file) => file.as_str().to_string(),
        UnreadPlace::Folder(folder) if folder.is_empty() => "the folder of the vault".to_string(),
        UnreadPlace::Folder(folder) => format!("the folder {folder}"),
        UnreadPlace::LockFile(lock) => {
            format!("the files that git or jj changes (its lock file is {lock})")
        }
    }
}

/// The options that a notice names. Each other one can be the user's own word.
const OPTIONS: [&str; 24] = [
    "-n",
    "+n",
    "-r",
    "-k",
    "-l",
    "-i",
    ":var",
    ":results",
    ":session",
    ":connection",
    ":tangle",
    ":noweb",
    ":exports",
    ":cache",
    ":dir",
    ":eval",
    ":file",
    ":hlines",
    ":colnames",
    ":rownames",
    ":id",
    ":mkdirp",
    ":comments",
    ":wrap",
];

/// `None`: the word is no option. A value can stand in one word with it.
fn option_name(word: &str) -> Option<&'static str> {
    let name = word.strip_prefix([':', '-', '+'])?;
    if !name.starts_with(char::is_alphabetic) {
        return None;
    }
    let is_it = |option: &&&str| {
        let rest = word.strip_prefix(**option);
        rest.is_some_and(|rest| !rest.starts_with(|c: char| c.is_alphanumeric() || c == '-'))
    };
    Some(OPTIONS.iter().find(is_it).copied().unwrap_or("an option"))
}

/// The word behind `#+begin_src` for a notice. An option at this place can hold
/// a value.
pub fn language_name(word: &str) -> &str {
    let is_name = |c: char| c.is_alphanumeric() || "+#_-".contains(c);
    if word.starts_with(char::is_alphanumeric) && word.chars().all(is_name) {
        word
    } else {
        ""
    }
}

/// What the user calls the lost value. The values are the user's own text and
/// stay out of a notice; the first line of a code block shows only its options.
fn lost_name(loss: &RenderLoss) -> String {
    if loss.field != "source_header_args" {
        return loss.field.clone();
    }
    let mut names = Vec::new();
    let mut others = false;
    for word in loss.value.split_whitespace() {
        match option_name(word) {
            Some(name) if names.contains(&name) => {}
            Some(name) => names.push(name),
            None => others = true,
        }
    }
    let words = match (names.join(", "), others) {
        (names, false) => names,
        (names, true) if names.is_empty() => "words".to_string(),
        (names, true) => format!("{names} and other words"),
    };
    format!("{words} on the first line of a code block")
}

/// The names of the lost fields.
fn fields(says: &str, lost: &[RenderLoss]) -> Vec<String> {
    let names: BTreeSet<String> = lost.iter().map(lost_name).collect();
    if names.is_empty() {
        return vec![];
    }
    vec![format!("{says} {}", Vec::from_iter(names).join(", "))]
}

const fn description(choice: FileSyncChoice) -> &'static str {
    match choice {
        FileSyncChoice::AcceptRemoval => {
            "Delete the page or its lines, as the file says. NOT UNDOABLE."
        }
        FileSyncChoice::RewriteFromStore => "Write the page back to its file.",
        FileSyncChoice::Close => "You read the notice. It changes no page and no file.",
    }
}

/// An answer says that the user gave it, so no other origin may give one.
const GESTURE_ONLY: &[&str] = &[
    FileSyncChoice::AcceptRemoval.op().op(),
    FileSyncChoice::RewriteFromStore.op().op(),
    FileSyncChoice::Close.op().op(),
];

fn descriptor(choice: FileSyncChoice) -> OperationDescriptor {
    let op = choice.op();
    let param = |name: &str, says: &str| {
        OperationParam::from_hint(name.to_string(), TypeHint::String, says.to_string())
    };
    OperationDescriptor {
        entity_name: op.entity().into(),
        entity_short_name: op.entity().to_string(),
        id_column: String::new(),
        name: op.op().to_string(),
        display_name: choice.label().to_string(),
        description: description(choice).to_string(),
        required_params: vec![
            param("subject", "The subject of the condition"),
            param("saw", "As the condition shows it"),
        ],
        optional_params: vec![],
        affected_fields: vec![],
        target_scope: holon_api::TargetScope::Global,
        // Reached from the condition, never from a block menu.
        menu_exposure: holon_api::MenuExposure::NotListed {
            surface: holon_api::NonMenuSurface::External,
        },
        boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
        trigger: None,
        bound_params: Default::default(),
        marking_delta: holon_api::marking::MarkingDelta::Static { kinds: vec![] },
        guard: holon_api::pattern::OpGuard::None,
        arcs: holon_api::arcs::TransitionArcs::Declared {
            reads: vec![],
            emits: vec![],
        },
    }
}

/// Serves the operation of each [`FileSyncChoice`].
pub struct WritebackRemedyProvider {
    /// `None` in a session without file sync.
    notices: Option<Arc<FileSyncNotices>>,
}

impl WritebackRemedyProvider {
    pub fn new(injector: &Injector) -> Self {
        Self {
            notices: holon_core::resolve_if_bound::<FileSyncNotices>(
                injector,
                "[WritebackRemedyProvider] file sync notices",
            ),
        }
    }
}

#[async_trait::async_trait]
impl OperationProvider for WritebackRemedyProvider {
    fn operations(&self) -> Vec<OperationDescriptor> {
        FileSyncChoice::ALL.map(descriptor).to_vec()
    }

    fn user_gesture_only_ops(&self) -> &'static [&'static str] {
        GESTURE_ONLY
    }

    async fn execute_operation(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
    ) -> Result<OperationResult> {
        let choice = FileSyncChoice::ALL
            .into_iter()
            .find(|c| *entity_name == EntityName::new(c.op().entity()) && op_name == c.op().op())
            .ok_or_else(|| {
                format!("WritebackRemedyProvider: does not serve '{entity_name}::{op_name}'")
            })?;
        let param = |name: &str| {
            params
                .get(name)
                .and_then(|v| v.as_string())
                .ok_or_else(|| format!("{op_name}: missing required parameter '{name}'"))
        };
        let notices = self
            .notices
            .as_ref()
            .ok_or_else(|| format!("{op_name}: this session has no file sync"))?;
        notices.answer(choice, param("subject")?, param("saw")?)?;
        Ok(OperationResult::declared_irreversible(
            Vec::new(),
            "the file sync carries the answer out; its outcome is a file write or a removal",
        ))
    }
}

#[cfg(test)]
mod tests;
