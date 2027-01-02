use std::future::Future;

use holon_api::LossKind;
use holon_file_sync::decide::Asked;
use holon_file_sync::file_port::SlotName;
use holon_file_sync::types::Reason;
use holon_file_sync::types::TextHash;
use holon_file_sync::types::WallTime;
use holon_orgmode::OrgFormatAdapter;
use proptest::collection::vec;
use proptest::prelude::*;
use tokio::sync::mpsc::UnboundedReceiver;
use tokio::sync::mpsc::unbounded_channel;

use super::*;

fn file(n: u8) -> FileKey {
    FileKey::parse(&format!("notes/file{n}.org")).unwrap()
}

const COPY_TIMES: [&str; 3] = [
    "20261224T100000Z-000",
    "20261225T100000Z-000",
    "20261225T100000Z-001",
];

/// A copy of a page file, or of a page that had none.
fn kept_copy() -> impl Strategy<Value = FileKey> {
    let page = prop_oneof![
        (0..6u8).prop_map(|n| format!("notes/file{n}")),
        Just(format!("pages/{}", "0a".repeat(32))),
    ];
    (page, proptest::sample::select(&COPY_TIMES)).prop_map(|(page, time)| {
        FileKey::parse(&format!(".holon/kept/{page}.conflict-{time}.org")).unwrap()
    })
}

fn id(n: u8) -> EntityUri {
    EntityUri::block(&format!("b{n}"))
}

/// The second title is empty. The last id has no title, as a page that the
/// store does not have. The first two are code blocks with the same code, and
/// as a moved line the first is an image at the top. The last is a headline.
fn titles() -> Titles {
    let same = [id(0), id(1)];
    let named: Vec<String> = same
        .iter()
        .map(|id| format!("#+begin_src python ({id})"))
        .collect();
    Titles {
        of: [(id(0), "Title 0".into()), (id(1), String::new())].into(),
        same_code: same.iter().map(|id| (id.clone(), named.clone())).collect(),
        placed: [(LineKind::Image, true), (LineKind::CodeBlock, false)]
            .into_iter()
            .zip(same)
            .chain([((LineKind::Headline, true), id(2))])
            .map(|((kind, at_top), id)| (id, Placed { kind, at_top }))
            .collect(),
    }
}

fn about() -> impl Strategy<Value = About> {
    prop_oneof![
        Just(About::Vault),
        (0..3u8).prop_map(|n| About::File(file(n))),
        (0..3u8).prop_map(|n| About::Page(id(n))),
        (0..3u8).prop_map(|n| About::Line(id(n))),
    ]
}

fn reason() -> impl Strategy<Value = Reason> {
    (0..4u8).prop_map(|n| Reason(format!("reason {n}")))
}

fn slot() -> impl Strategy<Value = SlotName> {
    (0..3u8).prop_map(|n| SlotName(format!(".holon/slots/s{n}")))
}

fn lost() -> impl Strategy<Value = Vec<RenderLoss>> {
    let field = (0..3u8).prop_map(|n| (format!("field{n}"), SECRET.to_string()));
    let first_line = proptest::sample::select(&FIRST_LINES).prop_map(|(head, _)| {
        let value = format!("{head}{SECRET_WORD}");
        ("source_header_args".to_string(), value)
    });
    let loss =
        (0..3u8, prop_oneof![field, first_line]).prop_map(|(n, (field, value))| RenderLoss {
            block: id(n),
            field,
            value,
            kind: LossKind::NotText,
        });
    vec(loss, 0..3)
}

/// What stands before a word of the user on the first line of a code block, and
/// what a notice shows of both.
const FIRST_LINES: [(&str, &str); 10] = [
    ("", "words"),
    ("-n ", "-n and other words"),
    ("-r -n ", "-r, -n and other words"),
    (":var ", ":var and other words"),
    (":var=", ":var"),
    (":var:", ":var"),
    (":password=", "an option"),
    (":password:", "an option"),
    (":password ", "an option and other words"),
    (":", "an option"),
];

/// What a notice shows of the lost value.
fn shown(loss: &RenderLoss) -> String {
    let Some(head) = loss.value.strip_suffix(SECRET_WORD) else {
        return loss.field.clone();
    };
    let (_, shown) = FIRST_LINES
        .iter()
        .find(|(drawn, _)| *drawn == head)
        .unwrap();
    format!("{shown} on the first line of a code block")
}

/// A word of the user, as [`SECRET`].
const SECRET_WORD: &str = "wordoftheuser";

/// The own words of the user, which no condition may show.
const SECRET: &str = "own words of the user";

fn cause() -> impl Strategy<Value = Cause> {
    prop_oneof![
        (0..3u8).prop_map(|n| Cause::SecondFile { home: file(n) }),
        Just(Cause::Emptied),
        reason().prop_map(Cause::NoPage),
        Just(Cause::CutInLetter),
        reason().prop_map(Cause::CannotWrite),
        Just(Cause::ShareNotHere),
        reason().prop_map(Cause::NoPath),
        (0..3u8).prop_map(|n| Cause::PathTaken { by: id(n) }),
        reason().prop_map(Cause::DiskRefuses),
        (0..3u8).prop_map(|n| Cause::WouldLose { line: id(n) }),
        slot().prop_map(|slot| Cause::SecondNameOfSlot { slot }),
    ]
}

fn why_no_file() -> impl Strategy<Value = WhyNoFile> {
    prop_oneof![
        Just(WhyNoFile::GoneWithNews),
        (0..3u8, 0..3u8).prop_map(|(by, at)| WhyNoFile::Replaced {
            by: id(by),
            at: file(at)
        }),
        (0..3u8).prop_map(|n| WhyNoFile::Going { at: file(n) }),
    ]
}

fn page_of_copy() -> impl Strategy<Value = PageOfCopy> {
    prop_oneof![
        Just(PageOfCopy::IsBack),
        (0..3u8, prop::option::of(3..6u8)).prop_map(|(n, line)| PageOfCopy::HasHolonsLine {
            page: id(n),
            line: line.map(id),
        }),
        (0..3u8).prop_map(|n| PageOfCopy::HasBoth(id(n))),
        (0..3u8).prop_map(|n| PageOfCopy::MayBeIn(UnreadPlace::File(file(n)))),
        prop_oneof![Just(""), Just("notes")]
            .prop_map(|f| PageOfCopy::MayBeIn(UnreadPlace::Folder(f.to_string()))),
        Just(PageOfCopy::MayBeIn(UnreadPlace::LockFile(
            ".git/index.lock".to_string()
        ))),
    ]
}

fn what() -> impl Strategy<Value = What> {
    let small = prop_oneof![
        Just(What::NotOnThisDisk),
        Just(What::PutBack),
        Just(What::VaultNotThere),
        Just(What::SyncConflictFile),
        Just(What::OrderNotKnown),
        Just(What::NotReachable),
        (0..9usize).prop_map(|pages| What::FolderEmptied { pages }),
        (1..9usize).prop_map(|pages| What::SharedStays { pages }),
        prop_oneof![
            Just(Overruled::Place),
            Just(Overruled::Life),
            Just(Overruled::OldText)
        ]
        .prop_map(What::Overruled),
        (0..2u8).prop_map(|n| What::OldTitle(format!("Old {n}"))),
        (1..4u8).prop_map(|n| What::LinesStay((0..n).map(id).collect())),
        (0..3u8).prop_map(|n| What::ShareInFileOf(id(n))),
        (0..3u8).prop_map(|n| What::CanBeItsFile(file(n))),
        (0..3u8).prop_map(|n| What::OtherPageInFolderFile(id(n))),
    ];
    let with_parts = prop_oneof![
        reason().prop_map(What::CannotRead),
        reason().prop_map(What::WriteWaits),
        reason().prop_map(What::RecordNotSaved),
        slot().prop_map(What::TextWaitsInSlot),
        proptest::collection::btree_set("[A-Z][a-z]{2,6}", 0..3).prop_map(What::OldFileInUse),
        lost().prop_map(What::NotInFormat),
        why_no_file().prop_map(What::NoFile),
        (0..3u8).prop_map(|at| What::RefusedFileOver { at: file(at) }),
        cause().prop_map(What::Refused),
        (0..3u8, any::<bool>()).prop_map(|(n, same_text)| What::SecondFile {
            home: file(n),
            same_text
        }),
        (kept_copy(), lost(), proptest::option::of(page_of_copy())).prop_map(|(at, lost, page)| {
            What::KeptCopy {
                at,
                lost,
                page,
                saved: Some(WallTime(1)),
            }
        }),
        vec((0..3u8).prop_map(file), 1..3).prop_map(|copies| What::GoneAtStart { copies }),
        (vec((0..3u8).prop_map(file), 1..3), any::<bool>()).prop_map(|(files, none_left)| {
            What::GoneTogether {
                files: files.into_iter().collect(),
                none_left,
            }
        }),
    ];
    prop_oneof![small, with_parts]
}

fn versions() -> impl Strategy<Value = Versions> {
    let hash = || proptest::option::of((0..3u8).prop_map(|n| TextHash([n; 32])));
    (hash(), hash()).prop_map(|(file, page)| Versions { file, page })
}

/// As the core asks: about a refused file or a page without a file.
fn asks() -> impl Strategy<Value = Notice> {
    let choices = prop_oneof![
        Just(vec![Choice::AcceptRemoval, Choice::RewriteFromStore]),
        Just(vec![Choice::AcceptRemoval]),
        Just(vec![Choice::RewriteFromStore]),
    ];
    (0..3u8, any::<bool>(), choices, versions()).prop_map(|(n, of_file, choices, saw)| {
        let (about, what, asked) = if of_file {
            let what = What::Refused(Cause::Emptied);
            (About::File(file(n)), what, Asked::File(file(n)))
        } else {
            let what = What::NoFile(WhyNoFile::GoneWithNews);
            (About::Page(id(n)), what, Asked::Page(id(n)))
        };
        Notice {
            about,
            what,
            question: Some(Question {
                asked,
                choices,
                saw,
            }),
        }
    })
}

/// The core asks at most one question about a file or a page.
fn standing() -> impl Strategy<Value = Vec<Notice>> {
    let plain = (about(), what()).prop_map(|(about, what)| Notice {
        // The core tells these about the vault or the copy only.
        about: match &what {
            What::GoneAtStart { .. } | What::GoneTogether { .. } | What::VaultNotThere => {
                About::Vault
            }
            What::KeptCopy { at, .. } => About::File(at.clone()),
            _ => about,
        },
        what,
        question: None,
    });
    // As many placeholders, or lines that came back, as a cloud folder can
    // give.
    let many = (0..40u16, any::<bool>()).prop_map(|(count, closable)| {
        Vec::from_iter((0..count).map(|n| Notice {
            about: About::File(FileKey::parse(&format!("cloud/file{n}.org")).unwrap()),
            what: if closable {
                What::Overruled(Overruled::OldText)
            } else {
                What::NotOnThisDisk
            },
            question: None,
        }))
    });
    let plain = (vec(plain, 0..8), many).prop_map(|(some, many)| [some, many].concat());
    // The core tells a folder that it cannot list as a file.
    let closed = (
        prop::sample::select(vec!["Old", "lost+found", "notes/Old.org"]),
        reason(),
    )
        .prop_map(|(folder, reason)| Notice {
            about: About::File(FileKey::parse(folder).unwrap()),
            what: What::CannotRead(reason),
            question: None,
        });
    (plain, vec(closed, 0..3), vec(asks(), 0..4)).prop_map(|(mut notices, closed, asks)| {
        notices.extend(closed);
        for ask in asks {
            if !notices
                .iter()
                .any(|n| n.question.is_some() && n.about == ask.about)
            {
                notices.push(ask);
            }
        }
        notices
    })
}

/// What a person must be able to read about the subject.
fn name_of(about: &About) -> String {
    match about {
        About::Vault => String::new(),
        About::File(file) => file.as_str().to_string(),
        About::Page(id) | About::Line(id) => {
            let title = titles()
                .of
                .get(id)
                .cloned()
                .filter(|title| !title.is_empty());
            title.unwrap_or_else(|| id.to_string())
        }
    }
}

/// The words that lead the user to a line whose place from Holon stands.
fn place_of(notice: &Notice) -> Vec<String> {
    if notice.what != What::Overruled(Overruled::Place) {
        return vec![];
    }
    let words: &[&str] = match &notice.about {
        About::Line(line) if *line == id(0) => &["n image of the page", "at the top of the page"],
        About::Line(line) if *line == id(1) => &["a code block of the page", "below a headline"],
        About::Line(_) => &["a headline of the page", "on the first level of the page"],
        _ => &[],
    };
    words.iter().map(|word| word.to_string()).collect()
}

/// The parts of a notice that no label can say.
fn parts_of(what: &What) -> Vec<String> {
    let path = |file: &FileKey| file.as_str().to_string();
    match what {
        What::CannotRead(r) | What::WriteWaits(r) | What::RecordNotSaved(r) => vec![r.0.clone()],
        What::Refused(
            Cause::NoPage(r) | Cause::CannotWrite(r) | Cause::NoPath(r) | Cause::DiskRefuses(r),
        ) => vec![r.0.clone()],
        What::Refused(Cause::SecondFile { home }) | What::SecondFile { home, .. } => {
            vec![path(home)]
        }
        What::Refused(Cause::PathTaken { by }) => vec![name_of(&About::Page(by.clone()))],
        What::Refused(Cause::WouldLose { line }) => match titles().same_code.get(line) {
            Some(blocks) => blocks
                .iter()
                .cloned()
                .chain(["Make the two different, or delete one of them.".to_string()])
                .collect(),
            None => vec![line.to_string(), "the new text would lack".to_string()],
        },
        What::Refused(Cause::SecondNameOfSlot { slot }) | What::TextWaitsInSlot(slot) => {
            vec![slot.0.clone()]
        }
        What::OldFileInUse(programs) => programs.iter().cloned().collect(),
        What::KeptCopy { at, lost, page, .. } => {
            let of_line = match page {
                Some(PageOfCopy::HasHolonsLine { page, line }) => {
                    let line = line.as_ref().map(|line| format!("the line {line} "));
                    vec![
                        name_of(&About::Page(page.clone())),
                        line.unwrap_or("a line ".to_string()),
                    ]
                }
                _ => vec![],
            };
            let fields = lost.iter().map(shown);
            fields.chain([path(at)]).chain(of_line).collect()
        }
        What::NotInFormat(lost) => lost.iter().map(shown).collect(),
        What::GoneAtStart { copies } => copies.iter().map(path).collect(),
        What::GoneTogether { files, .. } => files.iter().map(path).collect(),
        What::FolderEmptied { pages } => vec![pages.to_string()],
        What::SharedStays { pages: 1 } => vec![],
        What::SharedStays { pages } => vec![format!("{} more page", pages - 1)],
        What::OldTitle(old) => vec![old.clone()],
        What::NoFile(WhyNoFile::Replaced { by, at }) => {
            vec![name_of(&About::Page(by.clone())), path(at)]
        }
        What::NoFile(WhyNoFile::Going { at }) | What::RefusedFileOver { at } => vec![path(at)],
        What::CanBeItsFile(other) => vec![path(other)],
        What::LinesStay(lines) if lines.len() == 1 => vec!["1 line".to_string()],
        What::LinesStay(lines) => vec![format!("{} lines", lines.len())],
        What::ShareInFileOf(page) | What::OtherPageInFolderFile(page) => {
            vec![name_of(&About::Page(page.clone()))]
        }
        What::NotOnThisDisk
        | What::Refused(Cause::Emptied | Cause::CutInLetter | Cause::ShareNotHere)
        | What::PutBack
        | What::Overruled(_)
        | What::NoFile(WhyNoFile::GoneWithNews)
        | What::VaultNotThere
        | What::SyncConflictFile
        | What::OrderNotKnown
        | What::NotReachable => vec![],
    }
}

fn text_of(condition: &Condition) -> String {
    let detail = condition.reason.detail(&condition.subject);
    format!("{}\n{}", detail.headline, detail.body.join("\n"))
}

fn notice_of(condition: &Condition) -> &FileSyncNotice {
    match &condition.reason {
        ConditionKind::FileSync(notice) => notice,
        other => panic!("{other:?} is of no file sync"),
    }
}

fn run<T>(future: impl Future<Output = T>) -> T {
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(future)
}

/// Dispatches as a button does.
fn press(
    notices: &Arc<FileSyncNotices>,
    choice: FileSyncChoice,
    subject: &str,
    saw: &str,
) -> Result<()> {
    let op = choice.op();
    let provider = WritebackRemedyProvider {
        notices: Some(notices.clone()),
    };
    let params = StorageEntity::from([
        ("subject".into(), subject.to_string().into()),
        ("saw".into(), saw.to_string().into()),
    ]);
    run(provider.execute_operation(&op.entity().into(), op.op(), params)).map(|_| ())
}

fn heard(events: &mut UnboundedReceiver<Event>) -> Vec<String> {
    // ALLOW(ok): the error is the end of the events that are here
    std::iter::from_fn(|| events.try_recv().ok())
        .map(|event| format!("{event:?}"))
        .collect()
}

/// The condition that tells `notice`.
fn condition_of<'a>(current: &'a [Condition], notice: &Notice) -> Vec<&'a Condition> {
    let of = match notice.question {
        Some(_) => subject(&notice.about),
        None => VAULT_SUBJECT.to_string(),
    };
    current
        .iter()
        .filter(|c| c.subject == of && notice_of(c).kind == kind(&notice.what))
        .collect()
}

/// A language is named, an option at its place is not.
#[test]
fn the_word_behind_begin_src_shows_no_value() {
    for word in ["python", "c++", "emacs-lisp", "holon_rule", "F#"] {
        assert_eq!(language_name(word), word);
    }
    for (head, _) in &FIRST_LINES[1..] {
        let word = format!("{}{SECRET_WORD}", head.trim_end());
        assert_eq!(language_name(&word), "", "{word}");
    }
}

proptest! {
    /// The conditions are the standing notices, over any run of lists: one for
    /// each question and one for each kind. It names the first ones whole and
    /// counts all.
    #[test]
    fn the_conditions_are_the_notices_that_stand(lists in vec(standing(), 1..5)) {
        let bus = Arc::new(ConditionBus::new());
        let (events, _loop) = unbounded_channel();
        let notices = FileSyncNotices::new(bus.clone(), events);
        for list in lists {
            notices.show(list.clone(), None, &titles());
            let current = bus.current();
            for condition in &current {
                let of: Vec<&Notice> = list
                    .iter()
                    .filter(|n| condition_of(&current, n) == [condition])
                    .collect();
                prop_assert!(!of.is_empty(), "{:?} ended", condition);
                let text = text_of(condition);
                let copies = matches!(of[0].what, What::KeptCopy { .. });
                let count = if copies { of.len() } else { NAMED };
                for notice in of.iter().take(count) {
                    let named = parts_of(&notice.what).into_iter().chain([name_of(&notice.about)]).chain(place_of(notice));
                    for part in named {
                        prop_assert!(text.contains(&part), "{:?} lacks {}: {}", notice, part, text);
                    }
                }
                if let What::WriteWaits(_) = &of[0].what {
                    let says = " has to wait. Your changes stay where you made them: in Holon, \
                                or in the file. Holon tries again.";
                    prop_assert!(text.contains(says), "{}", text);
                }
                if let (What::LinesStay(lines), 1) = (&of[0].what, of.len()) {
                    let (one, says) = match lines.len() {
                        1 => ("1 line of ", " is back. If you deleted it, delete it again."),
                        _ => (" lines of ", " are back. If you deleted them, delete them again."),
                    };
                    prop_assert!(text.contains(one) && text.contains(says), "{}", text);
                }
                if copies {
                    let detail = condition.reason.detail(&condition.subject);
                    let times: Vec<_> = detail
                        .body
                        .iter()
                        .map(|line| COPY_TIMES.iter().position(|time| line.contains(time)))
                        .collect();
                    prop_assert!(times.iter().is_sorted_by(|a, b| a >= b), "{}", text);
                    let (newest, _) = detail.body[0].split_once(".conflict-").unwrap();
                    let newest = match newest.strip_prefix(".holon/kept/").unwrap() {
                        page if page.starts_with("pages/") => "a page without a file",
                        page => page,
                    };
                    prop_assert!(detail.headline.contains(newest), "{}", text);
                    prop_assert!(detail.headline.contains(".holon/kept/"), "{}", text);
                }
                let of_all = if copies {
                    format!("{} copies of texts", of.len())
                } else {
                    format!("{} notices of this kind", of.len())
                };
                prop_assert_eq!(
                    text.contains(&of_all),
                    of.len() > 1,
                    "{}",
                    text
                );
                prop_assert!(!text.contains(SECRET), "{}", text);
                prop_assert!(!text.contains(SECRET_WORD), "{}", text);
            }
            for notice in &list {
                prop_assert_eq!(condition_of(&current, notice).len(), 1, "{:?}", notice);
            }
            let mut changes = bus.subscribe().changes;
            notices.show(list, None, &titles());
            prop_assert!(changes.try_recv().is_err(), "the same list is told again");
        }
    }

    /// Each file whose text is not taken is listed with its reason. A path that no
    /// format claims is a folder, and its notice alone tells it.
    #[test]
    fn the_refused_files_are_those_whose_text_is_not_taken(list in standing()) {
        let bus = Arc::new(ConditionBus::new());
        let (events, _loop) = unbounded_channel();
        let notices = FileSyncNotices::new(bus.clone(), events);
        let formats = FormatRegistry::new(vec![Arc::new(OrgFormatAdapter::new())]).unwrap();
        notices.list_refused(&list, &titles(), Path::new("/vault"), &formats);
        let mut refused: BTreeMap<String, Vec<&Notice>> = BTreeMap::new();
        for notice in list.iter().filter(|n| not_taken(&n.what)) {
            if let About::File(file) = &notice.about {
                if file.as_str().ends_with(".org") {
                    refused.entry(format!("/vault/{}", file.as_str())).or_default().push(notice);
                }
            }
        }
        let listed = bus.refused_files("org");
        let paths = Vec::from_iter(listed.iter().map(|file| &file.path));
        prop_assert_eq!(paths, Vec::from_iter(refused.keys()));
        for file in &listed {
            let told = refused[&file.path].iter().any(|n| {
                parts_of(&n.what).iter().all(|part| file.reason.contains(part))
            });
            prop_assert!(told, "{:?}", file);
        }
    }

    /// A sync that does not run is told alone, and the next list ends this.
    #[test]
    fn a_sync_that_does_not_run_is_the_only_notice(
        before in standing(),
        after in standing(),
        ended in any::<bool>(),
        why in "[a-z]{1,9}",
    ) {
        let bus = Arc::new(ConditionBus::new());
        let (events, _loop) = unbounded_channel();
        let notices = FileSyncNotices::new(bus.clone(), events);
        notices.show(before, None, &titles());
        let kind = if ended {
            notices.stopped(why.clone());
            FileSyncKind::Stopped
        } else {
            notices.cannot_start(why.clone());
            FileSyncKind::CannotStart
        };
        let current = bus.current();
        prop_assert_eq!(current.len(), 1, "{:?}", current);
        prop_assert_eq!(notice_of(&current[0]).kind, kind);
        prop_assert!(text_of(&current[0]).ends_with(&why), "{:?}", current);
        notices.show(after, None, &titles());
        prop_assert!(bus.current().iter().all(|c| notice_of(c).kind != kind));
    }

    /// The notice of a folder that is not watched stands beside the others and
    /// changes none of them.
    #[test]
    fn a_folder_that_is_not_watched_has_one_notice_beside_the_others(
        list in standing(),
        why in "[a-z]{1,9}",
    ) {
        let bus = Arc::new(ConditionBus::new());
        let (events, _loop) = unbounded_channel();
        let notices = FileSyncNotices::new(bus.clone(), events);
        notices.show(list.clone(), None, &titles());
        let watched = bus.current();
        notices.show(list.clone(), Some(&why), &titles());
        let (of_folder, others): (Vec<_>, Vec<_>) = (bus.current().into_iter())
            .partition(|c| notice_of(c).kind == FileSyncKind::NotWatched);
        prop_assert_eq!(of_folder.len(), 1, "{:?}", of_folder);
        prop_assert!(text_of(&of_folder[0]).ends_with(&why), "{:?}", of_folder);
        prop_assert_eq!(others.len(), watched.len());
        prop_assert!(others.iter().all(|c| watched.contains(c)), "{:?}", others);
        notices.show(list, None, &titles());
        prop_assert_eq!(bus.current().len(), watched.len());
    }

    /// A press reaches the core as this answer, and only when the condition of
    /// now offers it with the same text. Presses until nothing can be closed end
    /// each notice that the user closes, and no other.
    #[test]
    fn a_press_reaches_the_core_with_what_the_user_saw(
        before in standing(),
        now in standing(),
    ) {
        let bus = Arc::new(ConditionBus::new());
        let (events, mut core) = unbounded_channel();
        let notices = Arc::new(FileSyncNotices::new(bus.clone(), events));
        notices.show(before, None, &titles());
        let old = bus.current();
        notices.show(now.clone(), None, &titles());
        for condition in old.iter().chain(&bus.current()) {
            let Some(shown) = &notice_of(condition).question else {
                continue;
            };
            let asked = now.iter().find_map(|n| {
                let q = n.question.as_ref()?;
                (subject(&n.about) == condition.subject).then_some(q)
            });
            for (choice, button) in [
                (Choice::AcceptRemoval, FileSyncChoice::AcceptRemoval),
                (Choice::RewriteFromStore, FileSyncChoice::RewriteFromStore),
            ] {
                let pressed = press(&notices, button, &condition.subject, &shown.saw);
                let stands = asked.filter(|q| {
                    q.choices.contains(&choice) && saw_text(&q.saw) == shown.saw
                });
                prop_assert_eq!(pressed.is_ok(), stands.is_some(), "{:?}", pressed);
                let want = stands.map(|q| {
                    let answer = Answer { choice, saw: q.saw, by: By::User };
                    format!("{:?}", Event::Answer(q.asked.clone(), answer))
                });
                prop_assert_eq!(heard(&mut core), Vec::from_iter(want));
            }
        }
        let mut left = now;
        loop {
            let closable = bus.current().into_iter().find_map(|c| {
                let question = notice_of(&c).question.clone()?;
                question.choices.contains(&FileSyncChoice::Close).then_some((c, question.saw))
            });
            let Some((condition, saw)) = closable else {
                break;
            };
            let text = text_of(&condition);
            let pressed = press(&notices, FileSyncChoice::Close, &condition.subject, &saw);
            prop_assert!(pressed.is_ok(), "{:?}", pressed);
            let closed = heard(&mut core);
            prop_assert!(!closed.is_empty(), "{:?} closes nothing", condition);
            for event in &closed {
                let at = left
                    .iter()
                    .position(|n| {
                        *event == format!("{:?}", Event::Close(n.about.clone(), n.what.clone()))
                    })
                    .expect("closes a notice that stands");
                let notice = left.remove(at);
                prop_assert!(text.contains(&in_short(&notice, &titles())) || closed.len() == 1);
            }
            notices.show(left.clone(), None, &titles());
            let again = press(&notices, FileSyncChoice::Close, &condition.subject, &saw);
            prop_assert!(again.is_err(), "a second press closes what nobody read");
        }
        for notice in &left {
            prop_assert!(!kind(&notice.what).user_closes(), "{:?} cannot be closed", notice);
        }
    }
}

/// Each operation of a choice is served, and only for the user.
/// Exhaustive over the closed set of choices, so not a PBT.
/// Gate: nextest (holon-app lib).
#[test]
fn every_choice_is_served_only_for_the_user() {
    let provider = WritebackRemedyProvider { notices: None };
    let served: Vec<String> = provider.operations().into_iter().map(|d| d.name).collect();
    for choice in FileSyncChoice::ALL {
        let op = choice.op();
        assert_eq!(op.entity(), "writeback");
        assert!(served.contains(&op.op().to_string()), "{op:?}");
        assert!(
            provider.user_gesture_only_ops().contains(&op.op()),
            "{op:?}"
        );
    }
}
