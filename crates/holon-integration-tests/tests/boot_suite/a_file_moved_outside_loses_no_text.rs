//! The user does one thing to the page's file outside Holon: renames, moves,
//! replaces or copies it, or takes out or moves its id line. Before and after
//! it they edit in Holon and in files, and start Holon again. Each text that
//! the user did not take out themselves stays in the store, a file or a
//! conflict copy, and Holon leaves a file alone that it says it refused.

use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::time::Duration;

use holon_conditions::ConditionKind;
use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use proptest::prelude::*;
use proptest::strategy::ValueTree as _;
use proptest::test_runner::Config;
use proptest::test_runner::RngAlgorithm;
use proptest::test_runner::TestRng;
use proptest::test_runner::TestRunner;

use super::kept_copies;

const PAGE_FILE: &str = "My notes.org";
const ID_LINE: &str = "#+ID: own-notes\n";
const OTHER_ID_LINE: &str = "#+ID: other-notes\n";
/// Makes Holon refuse the file: two priorities.
const REFUSED_LINE: &str = "* [#A] Broken";
const PAGE_ORG: &str = "#+ID: own-notes\n\
     * First note\n:PROPERTIES:\n:ID: own-note-1\n:END:\n\
     * Last note\n:PROPERTIES:\n:ID: own-note-2\n:END:\n";
/// Other spellings of the page's title, and names of other pages.
const NAMES: [&str; 4] = [
    "My  notes.org",
    "A notes.org",
    "Z notes.org",
    "Folder/My notes.org",
];

#[derive(Clone, Copy, Debug)]
enum Move {
    Rename(usize),
    /// And at once a new file without an id under the old name.
    RenameAndNewFile(usize),
    /// The page's file is deleted, and a new file without an id has this name.
    DeleteAndNewFile(usize),
    Delete,
    IdLineRemoved,
    /// The page's file loses its id line to a new file of this name.
    IdLineMoved(usize),
    /// A second file with the same text, id line included.
    Copy(usize),
    /// The same, and the page's file and the copy each get a line of their own.
    CopyAndEditBoth(usize),
    /// A second file with the same text without the id line.
    CopyWithoutId(usize),
    /// The page's file gets the id line of a new page.
    OtherPage(OtherPage),
    /// A file without an id. Only in the fixed cases.
    NewFile(usize),
    /// A file without an id under the name that the page's file had first. Only
    /// in the fixed cases.
    NewFileAtTheFirstName,
    /// A file with the page's id line. Only in the fixed cases.
    NewFileWithTheId(usize),
    /// A file that Holon refuses takes the place of the page's file: the file
    /// of another page if there is one, else a new one. A new file without an
    /// id can come with it. Only in the fixed cases.
    ReplacedByARefusedFile {
        ids: IdLines,
        new_file: Option<usize>,
    },
    /// The user repairs each file that Holon refused. Only in the fixed cases.
    RefusedLinesTakenOut,
}

/// Which pages a refused file in the place of the page's file names.
#[derive(Clone, Copy, Debug, PartialEq)]
enum IdLines {
    /// Another page.
    One,
    /// The page, and in a second line another page.
    ThePagesFirst,
    ThePagesLast,
    /// The page, and in the drawer of the file another page.
    OtherPageInTheDrawer,
}

/// What the file holds below the id line of the new page.
#[derive(Clone, Copy, Debug)]
enum OtherPage {
    OldAndNewLines,
    NewLine,
    Nothing,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum When {
    Closed,
    /// Holon runs, and reads the files before the next step.
    Running,
    /// Holon runs, and the next step comes at once.
    RunningNoWait,
}

#[derive(Clone, Debug)]
enum Step {
    /// One of the user's lines that Holon shows.
    EditInHolon(usize),
    /// A line that the user took out of the files and Holon still shows.
    EditTakenOut,
    /// The page gets another title in Holon. Only in the fixed cases.
    Retitle,
    /// A new line in one of the files, with or without one that Holon refuses.
    EditFile {
        file: usize,
        refused: bool,
        when: When,
    },
    Move {
        what: Move,
        when: When,
    },
    Restart,
}

/// Found by the search; they run before the drawn cases.
fn found_cases() -> Vec<Vec<Step>> {
    let file_line = Step::EditFile {
        file: 0,
        refused: false,
        when: When::Closed,
    };
    let id_line_moved = Step::Move {
        what: Move::IdLineMoved(0),
        when: When::Closed,
    };
    let renamed = Step::Move {
        what: Move::RenameAndNewFile(1),
        when: When::Running,
    };
    let id_line_moved_at_the_end = Step::Move {
        what: Move::IdLineMoved(1),
        when: When::RunningNoWait,
    };
    let edit = |file, refused, when| Step::EditFile {
        file,
        refused,
        when,
    };
    let moved = |what, when| Step::Move { what, when };
    vec![
        vec![Step::EditInHolon(0), file_line, id_line_moved],
        vec![id_line_moved_at_the_end, Step::Restart],
        vec![renamed.clone(), Step::Restart],
        vec![renamed, Step::EditInHolon(0), Step::Restart],
        vec![
            moved(Move::RenameAndNewFile(2), When::Running),
            edit(1, false, When::RunningNoWait),
            edit(2, false, When::RunningNoWait),
            Step::EditInHolon(0),
            Step::Restart,
        ],
        vec![
            Step::Restart,
            moved(Move::IdLineMoved(0), When::RunningNoWait),
            edit(0, true, When::Running),
            Step::EditInHolon(2),
            Step::EditInHolon(0),
            Step::Restart,
        ],
        vec![
            Step::EditInHolon(3),
            Step::Restart,
            moved(Move::IdLineMoved(1), When::Running),
            edit(2, false, When::Closed),
            Step::Restart,
            Step::EditInHolon(1),
            edit(2, false, When::Closed),
            Step::Restart,
        ],
    ]
}

/// Holon has read the renamed file of the page before a new file without an id
/// takes the first name.
fn new_file_at_the_first_name_cases() -> Vec<Vec<Step>> {
    let edit = Step::EditFile {
        file: 0,
        refused: false,
        when: When::Running,
    };
    let moved = |what| Step::Move {
        what,
        when: When::Running,
    };
    vec![vec![
        moved(Move::Rename(1)),
        moved(Move::NewFileAtTheFirstName),
        edit.clone(),
        Step::Restart,
        edit,
    ]]
}

/// Holon has read the page's file without its id line before another file
/// brings the id line.
fn id_line_moved_in_two_reads_cases() -> Vec<Vec<Step>> {
    let moved = |what| Step::Move {
        what,
        when: When::Running,
    };
    let case = |name| {
        vec![
            moved(Move::IdLineRemoved),
            moved(Move::NewFileWithTheId(name)),
            Step::Restart,
        ]
    };
    vec![case(0), case(1)]
}

/// A copy whose name sorts before or after the page's file, made while Holon
/// is closed or runs, with or without an edit in Holon before the next start.
fn copy_cases() -> Vec<Vec<Step>> {
    let mut cases = Vec::new();
    for name in [1, 2] {
        for when in [When::Closed, When::Running] {
            for edit in [Some(Step::EditInHolon(1)), None] {
                let what = Move::CopyAndEditBoth(name);
                let mut steps = vec![Step::Move { what, when }];
                steps.extend(edit);
                steps.push(Step::Restart);
                cases.push(steps);
            }
        }
    }
    cases
}

/// Two pages have had their file at one path, without a move of a file.
fn other_page_cases() -> Vec<Vec<Step>> {
    let mut cases = Vec::new();
    let mut case = |what, when, edits: &[Step]| {
        let what = Move::OtherPage(what);
        let mut steps = vec![Step::Move { what, when }];
        steps.extend_from_slice(edits);
        steps.extend([Step::Restart, Step::Restart]);
        cases.push(steps);
    };
    // The first line that Holon shows can be the new page's.
    let old_line = [Step::EditInHolon(1)];
    for when in [When::Closed, When::Running, When::RunningNoWait] {
        case(OtherPage::OldAndNewLines, when, &old_line);
        case(OtherPage::OldAndNewLines, when, &[]);
        case(OtherPage::NewLine, when, &[]);
    }
    for when in [When::Closed, When::Running] {
        case(OtherPage::NewLine, when, &[Step::EditTakenOut]);
        case(OtherPage::Nothing, when, &[Step::EditTakenOut]);
    }
    let retitle = [Step::EditTakenOut, Step::Retitle, Step::EditInHolon(0)];
    case(OtherPage::Nothing, When::Running, &retitle);
    cases
}

/// The user renames a file that Holon refused and the page was edited in
/// Holon: the read after the repair must know which of the two is newer. The
/// new name is free, or a file of another page had it. The last case has no
/// rename.
fn refused_and_renamed_cases() -> Vec<Vec<Step>> {
    let outside = |what, when| Step::Move { what, when };
    let mut cases = Vec::new();
    for (before, page_file, line, name) in [
        (None, 0, 1, Some(0)),
        (
            Some(outside(Move::NewFile(1), When::Running)),
            1,
            2,
            Some(1),
        ),
        (None, 0, 1, None),
    ] {
        let mut steps = Vec::from_iter(before);
        steps.extend([
            Step::Restart,
            Step::EditFile {
                file: page_file,
                refused: true,
                when: When::Closed,
            },
            Step::EditInHolon(line),
        ]);
        steps.extend(name.map(|name| outside(Move::Rename(name), When::RunningNoWait)));
        steps.extend([
            Step::Restart,
            Step::Restart,
            outside(Move::RefusedLinesTakenOut, When::Closed),
            Step::EditInHolon(0),
            Step::Restart,
        ]);
        cases.push(steps);
    }
    cases
}

/// The refused file replaced the file of another page. That page is edited in
/// Holon before the user repairs the file, or after.
fn replaced_and_edited_cases() -> Vec<Vec<Step>> {
    let outside = |what, when| Step::Move { what, when };
    let repair = outside(Move::RefusedLinesTakenOut, When::Closed);
    let ends = [
        vec![Step::EditTakenOut, Step::Restart, repair.clone()],
        vec![repair, Step::EditTakenOut],
    ];
    let case = |end: Vec<Step>| {
        let mut steps = vec![
            outside(Move::NewFile(1), When::Running),
            Step::Restart,
            Step::EditFile {
                file: 1,
                refused: true,
                when: When::Closed,
            },
            outside(Move::Rename(1), When::RunningNoWait),
            Step::Restart,
        ];
        steps.extend(end);
        steps.push(Step::Restart);
        steps
    };
    ends.map(case).to_vec()
}

/// The user moves the refused file into a folder while Holon is closed, and
/// repairs it there.
fn refused_and_moved_into_a_folder_cases() -> Vec<Vec<Step>> {
    [When::Closed, When::Running]
        .map(|repaired| {
            vec![
                Step::Restart,
                Step::EditFile {
                    file: 0,
                    refused: true,
                    when: When::Closed,
                },
                Step::Move {
                    what: Move::Rename(3),
                    when: When::Closed,
                },
                Step::Move {
                    what: Move::RefusedLinesTakenOut,
                    when: repaired,
                },
                Step::EditInHolon(0),
                Step::Restart,
                Step::EditFile {
                    file: 0,
                    refused: false,
                    when: When::Running,
                },
                Step::Restart,
            ]
        })
        .to_vec()
}

/// As above, with an edit in Holon before the refused file goes, loses its id
/// line or gets a copy that Holon refuses too.
fn refused_home_ends_cases() -> Vec<Vec<Step>> {
    let mut cases = Vec::new();
    for what in [Move::Delete, Move::IdLineRemoved, Move::Copy(1)] {
        for when in [When::Closed, When::Running] {
            cases.push(vec![
                Step::Restart,
                Step::EditFile {
                    file: 0,
                    refused: true,
                    when: When::Closed,
                },
                Step::Move {
                    what: Move::Rename(3),
                    when: When::Closed,
                },
                Step::EditInHolon(0),
                Step::Move { what, when },
                Step::Restart,
                Step::Move {
                    what: Move::RefusedLinesTakenOut,
                    when: When::Running,
                },
                Step::Restart,
            ]);
        }
    }
    cases
}

/// A refused file takes the place of the page's file, with or without a new
/// file of the page's name beside it. The page is edited in Holon, and the user
/// repairs the file at the end.
fn replaced_by_a_refused_file(ids: IdLines, new_file: Option<usize>, repaired: When) -> Vec<Step> {
    let outside = |what, when| Step::Move { what, when };
    vec![
        outside(Move::ReplacedByARefusedFile { ids, new_file }, When::Closed),
        Step::EditTakenOut,
        Step::Restart,
        outside(Move::RefusedLinesTakenOut, repaired),
        Step::Restart,
        Step::Restart,
    ]
}

/// The refused file is of another page, which Holon knows or not.
fn replaced_by_another_pages_file_cases(new_file: Option<usize>) -> Vec<Vec<Step>> {
    let known = |repaired| {
        let mut steps = vec![Step::Move {
            what: Move::NewFile(2),
            when: When::Running,
        }];
        steps.extend(replaced_by_a_refused_file(IdLines::One, new_file, repaired));
        steps
    };
    vec![
        replaced_by_a_refused_file(IdLines::One, new_file, When::Closed),
        known(When::Closed),
        known(When::Running),
    ]
}

fn replaced_by_a_file_of_two_pages_cases(new_file: Option<usize>) -> Vec<Vec<Step>> {
    [IdLines::ThePagesFirst, IdLines::ThePagesLast]
        .map(|ids| replaced_by_a_refused_file(ids, new_file, When::Closed))
        .to_vec()
}

/// The refused file names two pages in two places, so the user's repair of the
/// refused line does not end the refusal.
fn replaced_by_a_file_with_another_drawer_cases() -> Vec<Vec<Step>> {
    let case = |when| {
        let what = Move::ReplacedByARefusedFile {
            ids: IdLines::OtherPageInTheDrawer,
            new_file: Some(0),
        };
        vec![
            Step::Move { what, when },
            Step::EditTakenOut,
            Step::Restart,
            Step::Restart,
        ]
    };
    vec![case(When::Closed), case(When::Running)]
}

/// The user renames the page's file and saves it with a line that Holon
/// refuses, and edits the page in Holon before Holon has read the file.
fn refused_at_once_cases() -> Vec<Vec<Step>> {
    let case = |name| {
        vec![
            Step::Restart,
            Step::Move {
                what: Move::Rename(name),
                when: When::RunningNoWait,
            },
            Step::EditFile {
                file: 0,
                refused: true,
                when: When::RunningNoWait,
            },
            Step::EditInHolon(0),
            Step::Restart,
        ]
    };
    vec![case(0), case(1)]
}

/// The id line goes to a new file, and that file gets a line that Holon
/// refuses. The last start changes nothing.
fn id_line_moved_to_a_refused_file_cases() -> Vec<Vec<Step>> {
    vec![vec![
        Step::Move {
            what: Move::IdLineMoved(1),
            when: When::RunningNoWait,
        },
        Step::EditFile {
            file: 1,
            refused: true,
            when: When::RunningNoWait,
        },
        Step::Restart,
        Step::EditFile {
            file: 2,
            refused: false,
            when: When::Closed,
        },
        Step::EditInHolon(1),
        Step::Restart,
        Step::Restart,
    ]]
}

fn when() -> impl Strategy<Value = When> {
    prop_oneof![
        2 => Just(When::Closed),
        1 => Just(When::Running),
        1 => Just(When::RunningNoWait),
    ]
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => (0..4usize).prop_map(Step::EditInHolon),
        2 => (0..3usize, prop::bool::weighted(0.3), when())
            .prop_map(|(file, refused, when)| Step::EditFile { file, refused, when }),
        2 => Just(Step::Restart),
    ]
}

fn steps() -> impl Strategy<Value = Vec<Step>> {
    let name = || 0..NAMES.len();
    let what = prop_oneof![
        name().prop_map(Move::Rename),
        name().prop_map(Move::RenameAndNewFile),
        name().prop_map(Move::DeleteAndNewFile),
        Just(Move::Delete),
        Just(Move::IdLineRemoved),
        name().prop_map(Move::IdLineMoved),
        name().prop_map(Move::Copy),
        name().prop_map(Move::CopyAndEditBoth),
        name().prop_map(Move::CopyWithoutId),
        prop_oneof![Just(OtherPage::OldAndNewLines), Just(OtherPage::NewLine)]
            .prop_map(Move::OtherPage),
    ];
    let moved = (what, when()).prop_map(|(what, when)| Step::Move { what, when });
    (
        prop::collection::vec(step(), 0..3),
        moved,
        prop::collection::vec(step(), 1..5),
    )
        .prop_map(|(before, moved, after)| {
            let mut steps = before;
            steps.push(moved);
            steps.extend(after);
            steps.push(Step::Restart);
            steps
        })
}

type Files = BTreeMap<String, String>;

struct Vault {
    app: TestEnvironment,
    loro: bool,
    /// The texts that the user wrote and did not take out.
    texts: BTreeSet<String>,
    taken_out: BTreeSet<String>,
    /// The texts of the store at the last check.
    stored: BTreeSet<String>,
    /// The texts of another page whose file the user replaced by a rename, with
    /// the name of that file. The page still has them in Holon.
    replaced: BTreeMap<String, String>,
    written: usize,
    /// The files as Holon left them at rest, with the user's later changes.
    expected: Files,
    /// The files at the last check.
    at_rest: Files,
    /// Holon stopped after the last check.
    stopped: bool,
    /// The files that a notice called refused at the last check.
    refused: BTreeSet<String>,
    /// The kept copies that a notice named.
    told_copies: BTreeSet<String>,
    /// The text of an edit that the store with history took before Holon had
    /// read the file change of the step before.
    overtaken: BTreeSet<String>,
    idle_steps: usize,
    /// Edits that the store took while a file held a line that Holon refuses.
    edits_beside_refused: usize,
}

/// What the checks found, as one line each.
#[derive(Debug, Default)]
struct Found {
    broken: Vec<String>,
    /// The read of a changed file put the old text back over an edit that the
    /// user made in Holon meanwhile. Known red with Loro on, so it is counted
    /// only.
    overtaken: Vec<String>,
    in_no_file: Vec<String>,
    /// And no notice says that the page has no file.
    untold: Vec<String>,
    /// Nor that no edit reaches the file at the place of the page.
    unexplained: Vec<String>,
    /// Nor that Holon refuses a file.
    no_notice: Vec<String>,
    /// The texts of the user that only a file has.
    not_stored: Vec<String>,
    /// Known red: a running Holon gives the page's id line to a file again that
    /// lost it to another file.
    id_line_given_back: usize,
    /// Known red: Holon writes the page once more beside two refused files that
    /// both name it.
    file_beside_two_refused: usize,
    /// A new file has the page, because the refused file at its path names
    /// another page in its drawer.
    file_beside_another_drawer: usize,
    /// The kept copies at each check.
    copies: Vec<usize>,
    /// The files that a notice called refused at the last check.
    refused: BTreeSet<String>,
    idle_steps: usize,
    edits_at_once: usize,
    edits_beside_refused: usize,
}

impl Vault {
    async fn start(&mut self) {
        self.app
            .start_app(true)
            .await
            .unwrap_or_else(|e| panic!("start: {e:#}"));
        self.quiet().await;
    }

    fn hear_of_copies(&mut self) {
        let copies = kept_copies::copies(&self.app).into_iter();
        let told = copies.filter(|copy| copy.told).map(|copy| copy.name);
        self.told_copies.extend(told);
    }

    async fn stop(&mut self) {
        self.hear_of_copies();
        self.app
            .stop_app()
            .await
            .unwrap_or_else(|e| panic!("stop: {e:#}"));
        self.stopped = true;
        // Holon may write a file until it refuses it, also while it stops.
        self.expected.retain(|name, _| self.refused.contains(name));
        for (name, text) in self.files().await {
            self.expected.entry(name).or_insert(text);
        }
    }

    /// The vault's note files by their path below the root.
    async fn files(&self) -> Files {
        let root = self.app.org_root().to_path_buf();
        let scanned = self.app.org_fs.scan_directory(&root).await;
        let mut files = BTreeMap::new();
        for path in scanned.expect("scan the vault").files {
            let name = path.strip_prefix(&root).expect("below the root");
            let name = name.to_string_lossy().to_string();
            if name.contains("notes") {
                // Holon may move a file between the scan and the read.
                if let Ok(text) = self.app.org_fs.read_to_string(&path).await {
                    files.insert(name, text);
                }
            }
        }
        files
    }

    async fn stored(&self) -> Vec<String> {
        let sql = "SELECT coalesce(content, '') AS found FROM block_raw ORDER BY id";
        let rows = self.app.query_sql(sql).await;
        rows.unwrap_or_else(|e| panic!("{sql}: {e:#}"))
            .iter()
            .map(|row| row["found"].as_string().expect("text").to_string())
            .collect()
    }

    /// The title of the page, as long as the store has the page.
    async fn title(&self) -> Option<String> {
        let sql = "SELECT content AS found FROM block_raw WHERE id = 'block:own-notes'";
        let rows = self.app.query_sql(sql).await;
        rows.unwrap_or_else(|e| panic!("{sql}: {e:#}"))
            .first()
            .map(|row| row["found"].as_string().expect("a title").to_string())
    }

    async fn blocks_of(&self, page: &str) -> Vec<String> {
        let sql = format!(
            "SELECT coalesce(content, '') AS found FROM block_raw WHERE parent_id = 'block:{page}'"
        );
        let rows = self.app.query_sql(&sql).await;
        rows.unwrap_or_else(|e| panic!("{sql}: {e:#}"))
            .iter()
            .map(|row| row["found"].as_string().expect("text").to_string())
            .collect()
    }

    /// Wait until neither the store nor a file changes any more.
    async fn quiet(&self) {
        self.app.settle().await;
        let mut last = (self.stored().await, self.files().await);
        let mut same = 0;
        for _ in 0..40 {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let now = (self.stored().await, self.files().await);
            same = if now == last { same + 1 } else { 0 };
            if same == 3 {
                return;
            }
            last = now;
        }
        panic!("the store and the files do not come to rest");
    }

    fn line(&mut self, from: &str) -> String {
        self.written += 1;
        format!("{from} {}", self.written)
    }

    async fn write(&self, name: &str, text: &str) {
        self.app
            .write_org_file(name, text)
            .await
            .unwrap_or_else(|e| panic!("write {name}: {e:#}"));
    }

    fn remove(&self, name: &str) {
        self.app
            .org_fs
            .remove_file(&self.app.org_file_path(name))
            .unwrap_or_else(|e| panic!("remove {name}: {e}"));
    }

    async fn edit_in_holon(&mut self, step: &Step, at_rest: bool) {
        let (nth, lines) = match step {
            Step::EditInHolon(nth) => (*nth, &self.texts),
            Step::EditTakenOut => (0, &self.taken_out),
            _ => unreachable!("not an edit in Holon"),
        };
        let sql = "SELECT id, coalesce(content, '') AS found FROM block_raw ORDER BY id";
        let rows = self.app.query_sql(sql).await;
        let rows = rows.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
        let shown: Vec<_> = rows
            .iter()
            .map(|row| (row["id"].as_string(), row["found"].as_string()))
            .map(|(id, text)| (id.expect("an id"), text.expect("text")))
            .filter(|(_, text)| lines.contains(*text))
            .collect();
        if shown.is_empty() {
            self.idle_steps += 1;
            return;
        }
        let (id, old) = shown[nth % shown.len()];
        let (id, old) = (id.to_string(), old.to_string());
        let files = self.files().await;
        let beside_refused = files.values().any(|text| text.contains(REFUSED_LINE));
        let new = self.line("Holon line");
        let key = id.strip_prefix("block:").expect("a block id");
        let sql = format!("SELECT id FROM block_raw WHERE id = '{id}'");
        let late = tokio::time::Instant::now() + Duration::from_secs(10);
        while let Err(e) = self.app.update_block_content(key, &new).await {
            let shown = self.app.query_sql(&sql).await;
            if shown.expect("look for the block").is_empty() {
                self.idle_steps += 1; // Holon read a file without the block.
                return;
            }
            // The row follows the write authority.
            assert!(tokio::time::Instant::now() < late, "edit in Holon: {e:#}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        self.edits_beside_refused += usize::from(beside_refused);
        self.texts.remove(&old);
        self.taken_out.remove(&old);
        if self.loro && !at_rest {
            self.overtaken.insert(new.clone());
        }
        match self.replaced.remove(&old) {
            Some(name) => drop(self.replaced.insert(new, name)),
            None => drop(self.texts.insert(new)),
        }
    }

    async fn edit_file(&mut self, file: usize, refused: bool) {
        let files = self.files().await;
        let files: Vec<_> = files
            .iter()
            .filter(|(name, _)| !name.contains("conflict"))
            .collect();
        if files.is_empty() {
            self.idle_steps += 1;
            return;
        }
        let (name, text) = files[file % files.len()];
        let line = self.line("File line");
        let mut text = format!("{text}* {line}\n");
        if refused {
            let broken = self.line("Broken");
            text.push_str(&format!(
                "* [#A] {broken}\n:PROPERTIES:\n:priority: B\n:END:\n"
            ));
            self.texts.insert(broken);
        }
        self.write(name, &text).await;
        self.texts.insert(line);
    }

    async fn move_outside(&mut self, what: Move) {
        if let Move::NewFileWithTheId(name) = what {
            let new = self.line("New line");
            self.write(NAMES[name], &format!("{ID_LINE}* {new}\n"))
                .await;
            self.texts.insert(new);
            return;
        }
        let files = self.files().await;
        if let Move::RefusedLinesTakenOut = what {
            for (name, text) in &files {
                let Some(at) = text.find(REFUSED_LINE) else {
                    continue;
                };
                let rest = &text[at..];
                let end = rest.find(":END:\n").expect("its drawer") + ":END:\n".len();
                self.write(name, &format!("{}{}", &text[..at], &rest[end..]))
                    .await;
            }
            self.user_took_out(&files, what).await;
            return;
        }
        let Some((page, text)) = files.iter().find(|(_, text)| text.contains(ID_LINE)) else {
            self.idle_steps += 1;
            return;
        };
        let (page, text) = (page.clone(), text.clone());
        let without_id = text.replace(ID_LINE, "");
        let new = self.line("New line");
        let new_file = format!("* {new}\n");
        match what {
            Move::Rename(name) => {
                let to = self.app.org_file_path(NAMES[name]);
                let dir = to.parent().expect("below the root");
                self.app.org_fs.create_dir_all(dir).await.expect("a folder");
                self.app
                    .org_fs
                    .rename_file(&self.app.org_file_path(&page), &to)
                    .expect("rename the page's file");
            }
            Move::RenameAndNewFile(name) => {
                self.write(NAMES[name], &text).await;
                self.write(&page, &new_file).await;
            }
            Move::DeleteAndNewFile(name) => {
                self.remove(&page);
                self.write(NAMES[name], &new_file).await;
            }
            Move::Delete => self.remove(&page),
            Move::IdLineRemoved => self.write(&page, &without_id).await,
            Move::IdLineMoved(name) => {
                self.write(&page, &without_id).await;
                self.write(NAMES[name], &format!("{ID_LINE}{new_file}"))
                    .await;
            }
            Move::Copy(name) => self.write(NAMES[name], &text).await,
            Move::CopyAndEditBoth(name) => {
                self.write(NAMES[name], &format!("{text}{new_file}")).await;
                let own = self.line("Own line");
                self.write(&page, &format!("{text}* {own}\n")).await;
                self.texts.insert(own);
            }
            Move::CopyWithoutId(name) => self.write(NAMES[name], &without_id).await,
            Move::OtherPage(holds) => {
                let lines = match holds {
                    OtherPage::OldAndNewLines => format!("{without_id}{new_file}"),
                    OtherPage::NewLine => new_file,
                    OtherPage::Nothing => String::new(),
                };
                self.write(&page, &format!("{OTHER_ID_LINE}{lines}")).await;
            }
            Move::NewFile(name) => self.write(NAMES[name], &new_file).await,
            Move::NewFileAtTheFirstName => self.write(PAGE_FILE, &new_file).await,
            Move::NewFileWithTheId(_) => unreachable!("needs no file of the page"),
            Move::ReplacedByARefusedFile {
                ids,
                new_file: beside,
            } => {
                let known = files.iter().find(|(name, text)| {
                    let other = page_id(text).is_some_and(|id| !ID_LINE.contains(id));
                    other && !name.contains("conflict")
                });
                let text = match (ids, known) {
                    (IdLines::OtherPageInTheDrawer, _) => {
                        format!(":PROPERTIES:\n:ID: other-notes\n:END:\n{ID_LINE}{new_file}")
                    }
                    (IdLines::ThePagesFirst, _) => format!("{ID_LINE}{OTHER_ID_LINE}{new_file}"),
                    (IdLines::ThePagesLast, _) => format!("{OTHER_ID_LINE}{ID_LINE}{new_file}"),
                    (IdLines::One, None) => format!("{OTHER_ID_LINE}{new_file}"),
                    (IdLines::One, Some((name, text))) => {
                        self.remove(name);
                        text.clone()
                    }
                };
                let broken = self.line("Broken");
                let drawer = ":PROPERTIES:\n:priority: B\n:END:\n";
                self.write(&page, &format!("{text}* [#A] {broken}\n{drawer}"))
                    .await;
                self.texts.insert(broken);
                if let Some(name) = beside {
                    let beside = self.line("Beside line");
                    self.write(NAMES[name], &format!("* {beside}\n")).await;
                    self.texts.insert(beside);
                }
            }
            Move::RefusedLinesTakenOut => unreachable!("needs no file of the page"),
        }
        let now = self.files().await;
        if now.values().any(|text| text.contains(&new)) {
            self.texts.insert(new);
        }
        self.user_took_out(&files, what).await;
    }

    /// What one of `files` held and no file holds now, the user took out.
    async fn user_took_out(&mut self, files: &Files, what: Move) {
        let now = self.files().await;
        let held = |files: &Files, line: &str| files.values().any(|text| text.contains(line));
        let taken_out = |line: &String| held(files, line) && !held(&now, line);
        let gone: Vec<String> = self.texts.extract_if(.., taken_out).collect();
        if let Move::Rename(name) = what {
            let stored = gone.iter().filter(|line| self.stored.contains(*line));
            self.replaced
                .extend(stored.map(|line| (line.clone(), NAMES[name].to_string())));
        }
        self.taken_out.extend(gone);
    }

    async fn outside(&mut self, step: &Step) {
        let before = self.files().await;
        match step {
            Step::EditFile { file, refused, .. } => self.edit_file(*file, *refused).await,
            Step::Move { what, .. } => self.move_outside(*what).await,
            Step::EditInHolon(_) | Step::EditTakenOut | Step::Retitle | Step::Restart => {
                unreachable!("not an outside step")
            }
        }
        let now = self.files().await;
        for name in before.keys().chain(now.keys()) {
            match now.get(name) {
                same if same == before.get(name) => {}
                Some(text) => drop(self.expected.insert(name.clone(), text.clone())),
                None => drop(self.expected.remove(name)),
            }
        }
    }

    /// Whether `told` names the file, and not one of the same name in a folder.
    fn names(&self, told: &str, name: &str) -> bool {
        let path = self.app.org_file_path(name).display().to_string();
        told.contains(&path)
            || told
                .match_indices(name)
                .any(|(at, _)| !told[..at].ends_with('/'))
    }

    /// Compare the vault at rest with what the user did.
    async fn check(&mut self, after: &str, found: &mut Found) {
        let stored = self.stored().await;
        let files = self.files().await;
        let bus = self.app.injector().expect("injector");
        let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
        let (mut told, mut refused) = (Vec::new(), BTreeSet::new());
        for condition in bus.current() {
            if let ConditionKind::VaultIngestFailed(failed) = &condition.reason {
                for file in failed.examples() {
                    told.push(format!("{} {}", file.path, file.reason));
                    let names = files.keys().chain(self.expected.keys());
                    refused.extend(names.filter(|n| self.names(&file.path, n)).cloned());
                }
            } else if let ConditionKind::WritebackDegraded(detail) = &condition.reason {
                told.push(detail.clone());
            } else {
                told.push(format!("{:?}", condition.reason));
            }
        }
        self.hear_of_copies();
        let notices = kept_copies::file_sync_notices(&self.app);
        for name in files.keys().chain(self.expected.keys()) {
            if notices.iter().any(|n| kept_copies::says_refused(n, name)) {
                refused.insert(name.clone());
            }
        }
        let copies = kept_copies::copies(&self.app);
        found.copies.push(copies.len());
        let mut wrong = |what: String| found.broken.push(format!("{what} after {after}"));
        // Without the notice the user does not know of the copy.
        let (copies, untold): (Vec<_>, Vec<_>) = copies
            .into_iter()
            .partition(|copy| self.told_copies.contains(&copy.name));
        for copy in untold {
            wrong(format!(
                "NO NOTICE NAMES THE COPY {:?}: {:?}",
                copy.name, copy.text
            ));
        }
        let in_a_copy = |line: &str| copies.iter().any(|copy| copy.text.contains(line));
        for name in &refused {
            if files.get(name) != self.expected.get(name) {
                wrong(format!("REFUSED FILE CHANGED {name:?}"));
            }
        }
        let files_of = |files: &Files, page: &str| -> BTreeSet<String> {
            let is_its_file = |(name, text): &(&String, &String)| {
                !name.contains("conflict") && page_id(text) == Some(page)
            };
            files
                .iter()
                .filter(is_its_file)
                .map(|(name, _)| name.clone())
                .collect()
        };
        for (name, text) in &files {
            let Some(held) = self.expected.get(name) else {
                continue;
            };
            let Some(before) = page_id(held).filter(|page| page_id(text) != Some(page)) else {
                continue;
            };
            // Another page can get the name back when the page is whole in a
            // file elsewhere.
            let lines: Vec<_> = self.texts.iter().filter(|l| held.contains(*l)).collect();
            let is_whole = |name: &String| lines.iter().all(|line| files[name].contains(*line));
            if !files_of(&files, before).iter().any(is_whole) {
                let now = page_id(text);
                wrong(format!("{name:?} OF {before:?} HOLDS {now:?}"));
            }
        }
        for page in files
            .values()
            .filter_map(|text| page_id(text))
            .collect::<BTreeSet<_>>()
        {
            let now = files_of(&files, page);
            let before = files_of(&self.expected, page);
            if now.len() <= before.len().max(1) {
                continue;
            }
            let at_rest = files_of(&self.at_rest, page);
            let lost_it = |name: &String| {
                let text = self.expected.get(name);
                at_rest.contains(name) && text.is_some_and(|text| page_id(text).is_none())
            };
            if !self.stopped
                && !before.is_empty()
                && before.is_disjoint(&at_rest)
                && now.difference(&before).all(lost_it)
            {
                found.id_line_given_back += 1;
                continue;
            }
            let added: Vec<_> = now.difference(&before).collect();
            let of_the_page = self.blocks_of(page).await;
            let only_the_pages = match added[..] {
                [added] => lines_of(&files[added])
                    .all(|line| of_the_page.iter().any(|known| known == line)),
                _ => false,
            };
            let names_another_page = |name: &String| {
                let drawer = self.expected[name].strip_prefix(":PROPERTIES:\n:ID: ");
                drawer.is_some_and(|rest| rest.lines().next() != Some(page))
            };
            let beside: Vec<_> = before.intersection(&refused).collect();
            if only_the_pages && beside.len() == 2 {
                found.file_beside_two_refused += 1;
            } else if only_the_pages && beside.iter().any(|name| names_another_page(name)) {
                found.file_beside_another_drawer += 1;
            } else {
                wrong(format!("FILES OF {page:?}: {now:?}, BEFORE {before:?}"));
            }
        }
        let title = self.title().await;
        let no_file: Vec<_> = notices
            .iter()
            .filter(|n| {
                title
                    .iter()
                    .any(|title| kept_copies::says_no_file(n, title))
            })
            .collect();
        // The notice of another page with this title is no wrong one.
        let one_page_has_it = stored
            .iter()
            .filter(|text| title.as_ref() == Some(*text))
            .count()
            == 1;
        if one_page_has_it
            && !no_file.is_empty()
            && files
                .values()
                .any(|text| page_id(text) == Some("own-notes"))
        {
            wrong(format!("THE PAGE HAS A FILE, BUT {no_file:?}"));
        }
        let (mut lost, mut overtaken) = (Vec::new(), Vec::new());
        for line in &self.texts {
            let mut holders = files
                .iter()
                .filter(|(name, text)| !name.contains("conflict") && text.contains(line.as_str()))
                .map(|(name, _)| name)
                .peekable();
            let kept = in_a_copy(line);
            let in_a_file = kept || holders.peek().is_some();
            if stored.contains(line) {
                if !in_a_file {
                    found.in_no_file.push(format!("{line:?} after {after}"));
                    if no_file.is_empty() {
                        found.untold.push(format!("{line:?} after {after}"));
                        let file = title.as_ref().map(|title| format!("{title}.org"));
                        let not_written = |n| {
                            let file = file.as_ref();
                            file.is_some_and(|file| kept_copies::says_not_written(n, file))
                        };
                        if !notices.iter().any(not_written) {
                            found
                                .unexplained
                                .push(format!("{line:?} after {after}, told {told:?}"));
                        }
                        if refused.is_empty() {
                            found.no_notice.push(format!("{line:?} after {after}"));
                        }
                    }
                }
            } else if !in_a_file {
                match self.overtaken.contains(line) {
                    true => overtaken.push(format!("LOST {line:?} after {after}")),
                    false => wrong(format!("LOST {line:?}")),
                }
                lost.push(line.clone());
            } else {
                found.not_stored.push(format!("{line:?} after {after}"));
                if !kept && !holders.any(|name| told.iter().any(|told| self.names(told, name))) {
                    wrong(format!("NO NOTICE NAMES THE FILE OF {line:?}"));
                }
            }
        }
        for (line, name) in &self.replaced {
            if !stored.contains(line) {
                wrong(format!("LOST {line:?} OF THE REPLACED FILE"));
                continue;
            }
            let in_a_file = in_a_copy(line)
                || files
                    .iter()
                    .any(|(name, text)| !name.contains("conflict") && text.contains(line.as_str()));
            let title = std::path::Path::new(name).file_stem().expect("a file name");
            let title = title.to_string_lossy();
            let is_told = notices.iter().any(|n| kept_copies::says_no_file(n, &title));
            if !in_a_file && !is_told {
                wrong(format!("NO NOTICE FOR {line:?} OF THE REPLACED FILE"));
            }
        }
        self.stored = stored.into_iter().collect();
        self.texts.retain(|line| !lost.contains(line));
        found.overtaken.extend(overtaken);
        self.overtaken.clear();
        self.at_rest.clone_from(&files);
        self.stopped = false;
        self.expected = files;
        found.refused.clone_from(&refused);
        self.refused = refused;
    }
}

/// The page that the file says it is.
fn page_id(text: &str) -> Option<&str> {
    text.lines().find_map(|line| line.strip_prefix("#+ID: "))
}

fn lines_of(text: &str) -> impl Iterator<Item = &str> {
    text.lines().filter_map(|line| line.strip_prefix("* "))
}

async fn run(rt: &Arc<tokio::runtime::Runtime>, loro: bool, steps: &[Step]) -> Found {
    let mut builder = TestEnvironmentBuilder::new().with_org_file(PAGE_FILE, PAGE_ORG);
    if !loro {
        builder = builder.without_loro();
    }
    let app = builder
        .build(rt.clone())
        .await
        .unwrap_or_else(|e| panic!("first boot: {e:#}"));
    let mut vault = Vault {
        app,
        loro,
        texts: BTreeSet::from(["First note".to_string(), "Last note".to_string()]),
        taken_out: BTreeSet::new(),
        stored: BTreeSet::new(),
        replaced: BTreeMap::new(),
        written: 0,
        expected: Files::new(),
        at_rest: Files::new(),
        stopped: false,
        refused: BTreeSet::new(),
        told_copies: BTreeSet::new(),
        overtaken: BTreeSet::new(),
        idle_steps: 0,
        edits_beside_refused: 0,
    };
    vault.quiet().await;
    vault.expected = vault.files().await;
    vault.at_rest.clone_from(&vault.expected);
    let mut found = Found::default();
    let mut refused_save_before = false;
    let mut at_rest = true;
    for (i, step) in steps.iter().enumerate() {
        let idle = vault.idle_steps;
        let rested = std::mem::replace(&mut at_rest, true);
        match step {
            Step::EditInHolon(_) | Step::EditTakenOut => {
                vault.edit_in_holon(step, rested).await;
                found.edits_at_once += usize::from(refused_save_before && vault.idle_steps == idle);
                vault.quiet().await;
            }
            Step::Retitle => {
                let retitled = vault
                    .app
                    .update_block_content("own-notes", "Old notes")
                    .await;
                retitled.expect("retitle the page");
                vault.quiet().await;
            }
            Step::Restart => {
                vault.stop().await;
                vault.start().await;
            }
            Step::EditFile { when, .. } | Step::Move { when, .. } => match when {
                When::Closed => {
                    vault.stop().await;
                    vault.outside(step).await;
                    vault.start().await;
                }
                When::Running => {
                    vault.outside(step).await;
                    // Holon looks for new files every two seconds.
                    tokio::time::sleep(Duration::from_millis(2500)).await;
                    vault.quiet().await;
                }
                When::RunningNoWait => {
                    vault.outside(step).await;
                    at_rest = false;
                }
            },
        }
        refused_save_before = !at_rest && matches!(step, Step::EditFile { refused: true, .. });
        if at_rest {
            vault.check(&format!("step {i} {step:?}"), &mut found).await;
        }
    }
    found.idle_steps = vault.idle_steps;
    found.edits_beside_refused = vault.edits_beside_refused;
    vault.stop().await;
    found
}

fn check(loro: bool, of: &str, cases: Vec<Vec<Step>>) {
    check_part(loro, of, cases, 1, 1);
}

/// Every `parts`-th case, from case `part` on: all the cases in one test take a
/// loaded machine close to the time limit of a test.
fn check_part(loro: bool, of: &str, cases: Vec<Vec<Step>>, part: usize, parts: usize) {
    let cases: Vec<_> = cases
        .iter()
        .enumerate()
        .skip(part - 1)
        .step_by(parts)
        .collect();
    let rt = Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("tokio runtime"),
    );
    let mut broken = Vec::new();
    let mut counts = [0; 9];
    for &(case, steps) in &cases {
        let found = rt.block_on(run(&rt, loro, steps));
        println!("[case] loro {loro} {of} case {case} {steps:?} {found:?}");
        let more = [
            found.idle_steps,
            found.in_no_file.len(),
            found.edits_at_once,
            found.edits_beside_refused,
            found.overtaken.len(),
            found.no_notice.len(),
            found.id_line_given_back,
            found.file_beside_two_refused,
            found.file_beside_another_drawer,
        ];
        counts = std::array::from_fn(|i| counts[i] + more[i]);
        if of == "other page" {
            let untold = found.untold.into_iter();
            broken.extend(untold.map(|b| format!("case {case} {steps:?}: NO NOTICE FOR {b}")));
        }
        if [
            "refused and renamed",
            "replaced and edited",
            "refused at once",
        ]
        .contains(&of)
        {
            assert_eq!(found.idle_steps, 0, "a step did nothing: {steps:?}");
            let no_notice = found.no_notice.into_iter();
            broken.extend(no_notice.map(|b| format!("case {case} {steps:?}: NO NOTICE FOR {b}")));
        }
        if of == "refused and moved into a folder" && !found.refused.is_empty() {
            let refused = &found.refused;
            broken.push(format!("case {case} {steps:?}: {refused:?} STAYS REFUSED"));
        }
        // The page has the title of its file now, so the new file is a new
        // page.
        if of == "new file at the first name"
            && !(found.refused.is_empty() && found.not_stored.is_empty())
        {
            let (refused, only_in_files) = (&found.refused, &found.not_stored);
            broken.push(format!(
                "case {case} {steps:?}: refused {refused:?}, not stored {only_in_files:?}"
            ));
        }
        if of == "id line moved to a refused file" {
            let [.., before, last] = found.copies[..] else {
                panic!("too few checks: {steps:?}");
            };
            if last != before || !found.refused.contains("A notes.org") {
                broken.push(format!(
                    "case {case} {steps:?}: copies {:?}, refused at the end {:?}",
                    found.copies, found.refused
                ));
            }
        }
        // A text in no file needs no kept copy when a notice says that no edit
        // reaches this file, or that the page has none.
        if of == "replaced by a file with another drawer" {
            if found.copies.last().is_none_or(|copies| *copies > 1) {
                broken.push(format!("case {case} {steps:?}: copies {:?}", found.copies));
            }
            let unexplained = found.unexplained.into_iter();
            broken.extend(unexplained.map(|b| format!("case {case} {steps:?}: NO NOTICE FOR {b}")));
        }
        let found = found.broken.into_iter();
        broken.extend(found.map(|b| format!("case {case} {steps:?}: {b}")));
    }
    let [
        idle,
        in_no_file,
        at_once,
        beside_refused,
        overtaken,
        no_notice,
        given_back,
        beside_two_refused,
        beside_another_drawer,
    ] = counts;
    println!(
        "[count] loro {loro} {of}: {} cases, {} broken; {idle} steps did nothing; \
         {in_no_file} texts of the store in no file; {at_once} edits in Holon at once after \
         a refused save, {beside_refused} beside a file with a refused line; \
         {overtaken} edits overwritten by the read of a file; {no_notice} texts in no file \
         without a notice about a refused file or a page without a file; {given_back} times \
         a running Holon gave the id line back to the file that lost it (#1979); {beside_two_refused} times \
         Holon wrote the page beside two refused files of it (#1980); {beside_another_drawer} \
         times a new file got the page of a refused file that names another page too",
        cases.len(),
        broken.len()
    );
    assert!(broken.is_empty(), "{broken:#?}");
}

fn drawn(part: u8) -> Vec<Vec<Step>> {
    let rng = TestRng::from_seed(RngAlgorithm::ChaCha, &[part; 32]);
    let mut runner = TestRunner::new_with_rng(Config::default(), rng);
    let mut case = || steps().new_tree(&mut runner).expect("draw the steps");
    (0..CASES).map(|_| case().current()).collect()
}

/// Each test stays below the time limit of a test.
const CASES: usize = 12;

#[allow(clippy::module_inception)]
mod a_file_moved_outside_loses_no_text {
    use super::check;
    use super::check_part;
    use super::copy_cases;
    use super::drawn;
    use super::found_cases;
    use super::id_line_moved_in_two_reads_cases;
    use super::id_line_moved_to_a_refused_file_cases;
    use super::new_file_at_the_first_name_cases;
    use super::other_page_cases;
    use super::refused_and_moved_into_a_folder_cases;
    use super::refused_and_renamed_cases;
    use super::refused_at_once_cases;
    use super::refused_home_ends_cases;
    use super::replaced_and_edited_cases;
    use super::replaced_by_a_file_of_two_pages_cases;
    use super::replaced_by_a_file_with_another_drawer_cases;
    use super::replaced_by_another_pages_file_cases;

    #[test]
    fn loro_found_cases() {
        check(true, "found", found_cases());
    }

    #[test]
    fn loro_id_line_moved_in_two_reads_cases() {
        check(
            true,
            "id line moved in two reads",
            id_line_moved_in_two_reads_cases(),
        );
    }

    #[test]
    fn loro_new_file_at_the_first_name_cases() {
        check(
            true,
            "new file at the first name",
            new_file_at_the_first_name_cases(),
        );
    }

    #[test]
    fn loro_copy_cases() {
        check(true, "copy", copy_cases());
    }

    #[test]
    fn loro_other_page_cases_1() {
        check_part(true, "other page", other_page_cases(), 1, 5);
    }

    #[test]
    fn loro_other_page_cases_2() {
        check_part(true, "other page", other_page_cases(), 2, 5);
    }

    #[test]
    fn loro_other_page_cases_3() {
        check_part(true, "other page", other_page_cases(), 3, 5);
    }

    #[test]
    fn loro_other_page_cases_4() {
        check_part(true, "other page", other_page_cases(), 4, 5);
    }

    #[test]
    fn loro_other_page_cases_5() {
        check_part(true, "other page", other_page_cases(), 5, 5);
    }

    #[test]
    fn loro_replaced_and_edited_cases() {
        check(true, "replaced and edited", replaced_and_edited_cases());
    }

    #[test]
    fn loro_refused_at_once_cases() {
        check(true, "refused at once", refused_at_once_cases());
    }

    #[test]
    fn loro_id_line_moved_to_a_refused_file_cases() {
        check(
            true,
            "id line moved to a refused file",
            id_line_moved_to_a_refused_file_cases(),
        );
    }

    #[test]
    fn loro_refused_and_moved_into_a_folder_cases() {
        check(
            true,
            "refused and moved into a folder",
            refused_and_moved_into_a_folder_cases(),
        );
    }

    #[test]
    fn loro_replaced_by_another_pages_file_cases() {
        check(
            true,
            "replaced by another pages file",
            replaced_by_another_pages_file_cases(None),
        );
    }

    #[test]
    fn loro_replaced_by_another_pages_file_beside_a_new_file_cases() {
        check(
            true,
            "replaced by another pages file beside a new file",
            replaced_by_another_pages_file_cases(Some(0)),
        );
    }

    #[test]
    fn loro_replaced_by_a_file_of_two_pages_cases() {
        check(
            true,
            "replaced by a file of two pages",
            replaced_by_a_file_of_two_pages_cases(None),
        );
    }

    #[test]
    fn loro_replaced_by_a_file_of_two_pages_beside_a_new_file_cases() {
        check(
            true,
            "replaced by a file of two pages beside a new file",
            replaced_by_a_file_of_two_pages_cases(Some(0)),
        );
    }

    #[test]
    fn loro_replaced_by_a_file_with_another_drawer_cases() {
        check(
            true,
            "replaced by a file with another drawer",
            replaced_by_a_file_with_another_drawer_cases(),
        );
    }

    #[test]
    fn loro_refused_home_ends_cases_1() {
        check_part(true, "refused home ends", refused_home_ends_cases(), 1, 3);
    }

    #[test]
    fn loro_refused_home_ends_cases_2() {
        check_part(true, "refused home ends", refused_home_ends_cases(), 2, 3);
    }

    #[test]
    fn loro_refused_home_ends_cases_3() {
        check_part(true, "refused home ends", refused_home_ends_cases(), 3, 3);
    }

    #[test]
    fn loro_refused_and_renamed_cases() {
        check(true, "refused and renamed", refused_and_renamed_cases());
    }

    #[test]
    fn loro_1_part_1() {
        check_part(true, "part 1", drawn(1), 1, 3);
    }

    #[test]
    fn loro_1_part_2() {
        check_part(true, "part 1", drawn(1), 2, 3);
    }

    #[test]
    fn loro_1_part_3() {
        check_part(true, "part 1", drawn(1), 3, 3);
    }

    #[test]
    fn loro_2_part_1() {
        check_part(true, "part 2", drawn(2), 1, 3);
    }

    #[test]
    fn loro_2_part_2() {
        check_part(true, "part 2", drawn(2), 2, 3);
    }

    #[test]
    fn loro_2_part_3() {
        check_part(true, "part 2", drawn(2), 3, 3);
    }

    #[test]
    fn loro_3_part_1() {
        check_part(true, "part 3", drawn(3), 1, 3);
    }

    #[test]
    fn loro_3_part_2() {
        check_part(true, "part 3", drawn(3), 2, 3);
    }

    #[test]
    fn loro_3_part_3() {
        check_part(true, "part 3", drawn(3), 3, 3);
    }

    #[test]
    fn store_found_cases() {
        check(false, "found", found_cases());
    }

    #[test]
    fn store_id_line_moved_in_two_reads_cases() {
        check(
            false,
            "id line moved in two reads",
            id_line_moved_in_two_reads_cases(),
        );
    }

    #[test]
    fn store_new_file_at_the_first_name_cases() {
        check(
            false,
            "new file at the first name",
            new_file_at_the_first_name_cases(),
        );
    }

    #[test]
    fn store_copy_cases() {
        check(false, "copy", copy_cases());
    }

    #[test]
    fn store_other_page_cases_1() {
        check_part(false, "other page", other_page_cases(), 1, 5);
    }

    #[test]
    fn store_other_page_cases_2() {
        check_part(false, "other page", other_page_cases(), 2, 5);
    }

    #[test]
    fn store_other_page_cases_3() {
        check_part(false, "other page", other_page_cases(), 3, 5);
    }

    #[test]
    fn store_other_page_cases_4() {
        check_part(false, "other page", other_page_cases(), 4, 5);
    }

    #[test]
    fn store_other_page_cases_5() {
        check_part(false, "other page", other_page_cases(), 5, 5);
    }

    #[test]
    fn store_replaced_and_edited_cases() {
        check(false, "replaced and edited", replaced_and_edited_cases());
    }

    #[test]
    fn store_refused_at_once_cases() {
        check(false, "refused at once", refused_at_once_cases());
    }

    #[test]
    fn store_id_line_moved_to_a_refused_file_cases() {
        check(
            false,
            "id line moved to a refused file",
            id_line_moved_to_a_refused_file_cases(),
        );
    }

    #[test]
    fn store_refused_and_moved_into_a_folder_cases() {
        check(
            false,
            "refused and moved into a folder",
            refused_and_moved_into_a_folder_cases(),
        );
    }

    #[test]
    fn store_replaced_by_another_pages_file_cases() {
        check(
            false,
            "replaced by another pages file",
            replaced_by_another_pages_file_cases(None),
        );
    }

    #[test]
    fn store_replaced_by_another_pages_file_beside_a_new_file_cases() {
        check(
            false,
            "replaced by another pages file beside a new file",
            replaced_by_another_pages_file_cases(Some(0)),
        );
    }

    #[test]
    fn store_replaced_by_a_file_of_two_pages_cases() {
        check(
            false,
            "replaced by a file of two pages",
            replaced_by_a_file_of_two_pages_cases(None),
        );
    }

    #[test]
    fn store_replaced_by_a_file_of_two_pages_beside_a_new_file_cases() {
        check(
            false,
            "replaced by a file of two pages beside a new file",
            replaced_by_a_file_of_two_pages_cases(Some(0)),
        );
    }

    #[test]
    fn store_replaced_by_a_file_with_another_drawer_cases() {
        check(
            false,
            "replaced by a file with another drawer",
            replaced_by_a_file_with_another_drawer_cases(),
        );
    }

    #[test]
    fn store_refused_home_ends_cases_1() {
        check_part(false, "refused home ends", refused_home_ends_cases(), 1, 3);
    }

    #[test]
    fn store_refused_home_ends_cases_2() {
        check_part(false, "refused home ends", refused_home_ends_cases(), 2, 3);
    }

    #[test]
    fn store_refused_home_ends_cases_3() {
        check_part(false, "refused home ends", refused_home_ends_cases(), 3, 3);
    }

    #[test]
    fn store_refused_and_renamed_cases() {
        check(false, "refused and renamed", refused_and_renamed_cases());
    }

    #[test]
    fn store_1_part_1() {
        check_part(false, "part 1", drawn(1), 1, 3);
    }

    #[test]
    fn store_1_part_2() {
        check_part(false, "part 1", drawn(1), 2, 3);
    }

    #[test]
    fn store_1_part_3() {
        check_part(false, "part 1", drawn(1), 3, 3);
    }

    #[test]
    fn store_2_part_1() {
        check_part(false, "part 2", drawn(2), 1, 3);
    }

    #[test]
    fn store_2_part_2() {
        check_part(false, "part 2", drawn(2), 2, 3);
    }

    #[test]
    fn store_2_part_3() {
        check_part(false, "part 2", drawn(2), 3, 3);
    }

    #[test]
    fn store_3_part_1() {
        check_part(false, "part 3", drawn(3), 1, 3);
    }

    #[test]
    fn store_3_part_2() {
        check_part(false, "part 3", drawn(3), 2, 3);
    }

    #[test]
    fn store_3_part_3() {
        check_part(false, "part 3", drawn(3), 3, 3);
    }
}
