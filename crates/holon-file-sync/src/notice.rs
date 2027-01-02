//! What the user is told, and what they can answer. A notice is a function of
//! facts that are there again after a restart, so it ends with its cause.

use std::collections::BTreeSet;

use holon_api::RenderLoss;

use crate::decide::Asked;
use crate::file_port::SlotName;
use crate::record::Cause;
use crate::record::Overruled;
use crate::record::WhyNoFile;
use crate::types::FileKey;
use crate::types::LineId;
use crate::types::PageId;
use crate::types::Reason;
use crate::types::TextHash;
use crate::types::UnreadPlace;
use crate::types::WallTime;

#[derive(Debug, Clone, PartialEq)]
pub struct Notice {
    pub about: About,
    pub what: What,
    pub question: Option<Question>,
}

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum About {
    Vault,
    File(FileKey),
    Page(PageId),
    Line(LineId),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PageOfCopy {
    /// The page can be there.
    MayBeIn(UnreadPlace),
    /// The page is in Holon again. The copy stays.
    IsBack,
    /// Both sides changed the same word of a line of this page. It kept the
    /// line of Holon, and the copy has the text of the file. `line` as in
    /// [`crate::file_port::WhyKept::SameWord`].
    HasHolonsLine { page: PageId, line: Option<LineId> },
    /// This page has the changes of both sides. The copy is only for safety.
    HasBoth(PageId),
}

#[derive(Debug, Clone, PartialEq)]
pub enum What {
    CannotRead(Reason),
    /// Only a placeholder of the file is here. Until Holon knows its
    /// text, a file that goes takes its page away only after 60 s and with a
    /// kept copy: the text can be in this one.
    NotOnThisDisk,
    Refused(Cause),
    /// The file is a second one of a page. `same_text`: it can be deleted
    /// without a loss. Not so: the texts differ, or one of them is not known.
    SecondFile {
        home: FileKey,
        same_text: bool,
    },
    KeptCopy {
        at: FileKey,
        /// The values that the text of the copy does not hold.
        lost: Vec<RenderLoss>,
        page: Option<PageOfCopy>,
        /// When Holon kept the copy last. `None`: no record names the copy.
        saved: Option<WallTime>,
    },
    /// These files went while Holon did not run. One notice for each start; the
    /// copies are what the disk holds, so the list is whole after a stop.
    GoneAtStart {
        copies: Vec<FileKey>,
    },
    /// No file of a page is left in the folder, and so many pages went with
    /// their files while Holon ran. Its disk can be away.
    FolderEmptied {
        pages: usize,
    },
    /// The files of so many pages of one share went, and the pages stay for
    /// everybody. The notice is about the first of them.
    SharedStays {
        pages: usize,
    },
    /// The user deleted the line, or words of it, and they are back or stay.
    PutBack,
    Overruled(Overruled),
    /// The page is called as its file now; no file of it shows this name.
    OldTitle(String),
    /// A saved text of the page lacks these lines, and they stay.
    LinesStay(BTreeSet<LineId>),
    NoFile(WhyNoFile),
    /// The file does not hold these values.
    NotInFormat(Vec<RenderLoss>),
    ShareInFileOf(PageId),
    VaultNotThere,
    /// These files went when no known file was left in the vault. Their pages
    /// stay, and Holon writes none of them until it is back. `none_left`: no
    /// known file is there now, so a new page waits for its file too.
    /// A file leaves the notice when it is back, or when the user deletes its
    /// page in Holon. The text for the user says both; it has no question.
    GoneTogether {
        files: BTreeSet<FileKey>,
        none_left: bool,
    },
    WriteWaits(Reason),
    /// The page has no file. Its write makes one when this file, which nobody
    /// can read, is known to be another one.
    CanBeItsFile(FileKey),
    /// The page has no file: a file of another page is at its path, and its
    /// text is refused.
    RefusedFileOver {
        at: FileKey,
    },
    /// The file of a folder page names another page.
    OtherPageInFolderFile(PageId),
    /// A program that syncs folders made this file beside another one. Holon
    /// does not read it in: its text is only on the disk.
    SyncConflictFile,
    OrderNotKnown,
    RecordNotSaved(Reason),
    /// A text of the user waits in a file that came off.
    TextWaitsInSlot(SlotName),
    /// Since a day, or in too many old files of the page, these programs can
    /// write into a file that came off. What they write is taken in.
    OldFileInUse(BTreeSet<String>),
    /// The line is in Holon, but below no page. It stays in the file.
    NotReachable,
}

/// The answer carries `saw` back. When one of the two texts changed since, the
/// answer does nothing, and the question stands again.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Question {
    pub asked: Asked,
    pub choices: Vec<Choice>,
    pub saw: Versions,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Versions {
    /// `None`: there was no file.
    pub file: Option<TextHash>,
    /// `None`: the page was not in the store.
    pub page: Option<TextHash>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Choice {
    /// What the file says counts: its lines, or the page, go.
    AcceptRemoval,
    /// The file is made again from the store.
    RewriteFromStore,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    pub choice: Choice,
    pub saw: Versions,
    pub by: By,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum By {
    User,
    /// An agent never deletes a page.
    Agent(String),
}
