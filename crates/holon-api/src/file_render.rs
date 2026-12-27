//! A vault file render: the text write-back puts on disk, and every stored
//! value that text does not hold.

use std::fmt;

use crate::entity_uri::EntityUri;

#[derive(Debug, Clone, PartialEq, Eq)]
#[must_use = "a render's losses are the only record that a value is missing from the file"]
pub struct Rendered {
    pub text: String,
    pub losses: Vec<RenderLoss>,
}

impl Rendered {
    pub fn faithful(text: String) -> Self {
        Self {
            text,
            losses: Vec::new(),
        }
    }
}

/// One stored value the file leaves out, or holds in a form or a place that
/// reads back as something else.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderLoss {
    pub block: EntityUri,
    /// The name the store has for the value: a property key or a block field.
    pub field: String,
    /// The exact stored text, never shortened.
    pub value: String,
    pub kind: LossKind,
}

/// What the file does with the value of a [`RenderLoss`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LossKind {
    /// The field is no key a headline's property drawer can hold.
    NoHeadlineDrawerKey,
    /// The field is no key the file-level property drawer can hold.
    NoFileDrawerKey,
    /// The field is no key a source block's header arguments can hold.
    NoHeaderArgKey,
    /// The value is no reading of the parser's own field, so the block is
    /// written without it.
    Unreadable,
    /// The value is no priority or planning date.
    NoReading,
    /// The value is a number, a truth value, a list or another value that is
    /// no text; the file has no form for it.
    NotText,
    /// The text of such a block has no place for the field.
    NoPlace,
    /// The field has another value in the file, which holds only that one.
    OtherValueInFile(String),
    /// The block's id stands in a drawer that org does not read.
    IdInUnreadDrawer(DrawerFault),
    /// The block's id stands in a drawer that follows text.
    IdInBody,
    /// The id was read from a drawer that follows text; a new drawer holds it
    /// now, and the old one stays as text.
    IdMovedFromBody,
    /// The drawer has these id lines; readers take the last, which is the
    /// value.
    SeveralIdLines(Vec<String>),
    /// An id line that readers skip is left out.
    IdLineRemoved,
    /// The drawer is one that org does not read: it stays as text below a new
    /// one.
    DrawerStaysAsText(DrawerFault),
    /// The value is no keyword line and is left out.
    NoKeywordLine,
    /// The value, or a part of it, stood after a source block and is written
    /// before it.
    WrittenBeforeSource,
    /// The value, or a part of it, stood before a source block and is written
    /// after it.
    WrittenAfterSource,
    /// The file declares only these task keywords.
    UndeclaredTaskState(Vec<String>),
    /// Every line break is written as LF.
    MixedLineBreaks,
    /// The written text gives this value for the field.
    ReadsBackAs(String),
    /// The file named no id for the source block; the value is written there.
    IdAdded,
    /// The line held a part of the title that is now this one.
    OldTitleLineRemoved(String),
    /// The line held the title the page no longer has.
    TitleLineRemoved,
    /// The line declared no task keyword the page still has.
    TaskKeywordLineRemoved,
    /// The format gave no text for the page, for this reason. The caller of the
    /// render names it, at the content of the page.
    Refused(String),
}

impl LossKind {
    /// Whether an ordinary write of the file raises a notice for this loss. A
    /// kept copy and a deletion name every loss. The kinds that a write leaves
    /// out without a word are a gap: holon-space/holon-work#2226.
    pub fn told_by_a_write(&self) -> bool {
        match self {
            Self::NoReading | Self::NotText | Self::NoPlace | Self::OtherValueInFile(_) => false,
            Self::NoHeadlineDrawerKey
            | Self::NoFileDrawerKey
            | Self::NoHeaderArgKey
            | Self::Unreadable
            | Self::IdInUnreadDrawer(_)
            | Self::IdInBody
            | Self::IdMovedFromBody
            | Self::SeveralIdLines(_)
            | Self::IdLineRemoved
            | Self::DrawerStaysAsText(_)
            | Self::NoKeywordLine
            | Self::WrittenBeforeSource
            | Self::WrittenAfterSource
            | Self::UndeclaredTaskState(_)
            | Self::MixedLineBreaks
            | Self::ReadsBackAs(_)
            | Self::IdAdded
            | Self::OldTitleLineRemoved(_)
            | Self::TitleLineRemoved
            | Self::TaskKeywordLineRemoved
            | Self::Refused(_) => true,
        }
    }
}

/// Why org reads no property drawer in a text that looks like one.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DrawerFault {
    BlankLineBefore,
    BlankLineInside,
    NoPropertyLine(String),
}

impl fmt::Display for DrawerFault {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BlankLineBefore => write!(f, "blank lines stand before it"),
            Self::BlankLineInside => write!(f, "it has a blank line"),
            Self::NoPropertyLine(line) => write!(f, "the line {line:?} is no property line"),
        }
    }
}

impl fmt::Display for RenderLoss {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            block,
            field,
            value,
            kind,
        } = self;
        write!(f, "block {block}: {field} {value:?} ")?;
        match kind {
            LossKind::NoHeadlineDrawerKey => write!(
                f,
                "is left out of the file: a key in a headline :PROPERTIES: drawer is one token \
                 with no whitespace, no ':', no control character, no trailing '+', and is not \
                 PROPERTIES, END or a spelling of ID"
            ),
            LossKind::NoFileDrawerKey => write!(
                f,
                "is left out of the file: a key in the file-level :PROPERTIES: drawer is one \
                 token with no whitespace and no ':', and is not PROPERTIES, END or a spelling \
                 of ID"
            ),
            LossKind::NoHeaderArgKey => write!(
                f,
                "is left out of the file: a key in a source block's header arguments is one \
                 token with no whitespace, and is not `id`"
            ),
            LossKind::Unreadable => {
                write!(f, "is unreadable; the block is written without it")
            }
            LossKind::Refused(reason) => {
                write!(f, "is in no file: the page has no text there: {reason}")
            }
            LossKind::NoReading => write!(
                f,
                "is left out of the file: it is no value that the field can have there"
            ),
            LossKind::NoPlace => write!(
                f,
                "is left out of the file: the text of such a block has no place for it"
            ),
            LossKind::OtherValueInFile(held) => {
                write!(f, "is left out of the file, which holds {held:?} there")
            }
            LossKind::NotText => write!(
                f,
                "is left out of the file: only a text value has a form there"
            ),
            LossKind::IdInUnreadDrawer(fault) => write!(
                f,
                "stands in a property drawer that org does not read ({fault}); the drawer is \
                 written as authored, and org finds no id there"
            ),
            LossKind::IdInBody => write!(
                f,
                "stands in a :PROPERTIES: drawer that follows text; Holon keeps the id, and org \
                 finds none"
            ),
            LossKind::IdMovedFromBody => write!(
                f,
                "is written in a new property drawer; the :PROPERTIES: drawer in the body stays \
                 as text"
            ),
            LossKind::SeveralIdLines(lines) => write!(
                f,
                "is the last of the id lines {lines:?} in the property drawer; Holon and \
                 org-entry-get read the last"
            ),
            LossKind::IdLineRemoved => write!(f, "is removed from the property drawer"),
            LossKind::DrawerStaysAsText(fault) => write!(
                f,
                "is no property drawer for org ({fault}); a new property drawer is written above \
                 it, and it stays as text"
            ),
            LossKind::NoKeywordLine => write!(f, "is no keyword line; it is not written"),
            LossKind::WrittenBeforeSource => write!(
                f,
                "stood, whole or in part, after a source block; it is written before the source \
                 block"
            ),
            LossKind::WrittenAfterSource => write!(
                f,
                "stood, whole or in part, before a source block; it is written after the source \
                 block"
            ),
            LossKind::UndeclaredTaskState(declared) => write!(
                f,
                "is not written: the file's `#+TODO:` keywords are {declared:?}"
            ),
            LossKind::MixedLineBreaks => write!(
                f,
                "mixes CRLF and LF line breaks; every line break is written as LF"
            ),
            LossKind::ReadsBackAs(read) => write!(f, "reads back from the file as {read:?}"),
            LossKind::IdAdded => write!(
                f,
                "had no `:id` in the file; it is written into the `#+BEGIN_SRC` line so the \
                 source block keeps its identity"
            ),
            LossKind::OldTitleLineRemoved(title) => write!(
                f,
                "held part of the old title; the page is now titled {title:?}, and the line is \
                 removed"
            ),
            LossKind::TitleLineRemoved => {
                write!(
                    f,
                    "held the title the page no longer has; the line is removed"
                )
            }
            LossKind::TaskKeywordLineRemoved => write!(
                f,
                "declared no task keyword the page still has; the line is removed"
            ),
        }
    }
}
