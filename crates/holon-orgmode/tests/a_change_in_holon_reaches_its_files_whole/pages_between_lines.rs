//! A page below a page is a file of its own, so the file of the upper page does
//! not show its place between the lines. Whatever the user saves there, the
//! lines get the user's order, each page keeps its place among them, and that
//! place counts as no move of Holon.
//!
//! Fixed cases, because each one needs its own order of Holon's change, the
//! user's saves and Holon's write.

use std::collections::BTreeSet;

use super::*;

type Save = fn(&str) -> String;

const FIVE: Seed = [
    ("Notes", &["* a", "* b", "* c", "* d", "* g"]),
    ("Other", &["* e", "* f"]),
];
const THREE: Seed = [
    ("Notes", &["* a", "* b", "* c"]),
    ("Other", &["* e", "* f"]),
];

/// The places below Notes in Holon, from first to last.
fn order(vault: &Vault) -> String {
    joined(&children_of(&vault.store.blocks(), &page("Notes")))
}

fn joined(ids: &[EntityUri]) -> String {
    ids.iter().map(EntityUri::id).collect::<Vec<_>>().join(" ")
}

fn becomes_page(vault: &Vault, line: &str) {
    let id = EntityUri::block(line);
    let blocks = vault.store.blocks();
    let edit = (0..blocks.len())
        .map(|block| Edit::TogglePage { block })
        .find(|edit| picked(&blocks, edit).is_some_and(|b| b.id == id))
        .expect("RIG: a line that can become a page");
    assert_eq!(vault.store.edit(&edit), 1);
    assert!(vault.store.world.block(&id).unwrap().is_page());
}

/// `text` with `line` right before the line `before`, or last.
fn put(text: &str, line: &str, before: Option<&str>) -> String {
    let (_, heading) = line_text(text, &EntityUri::block(line));
    let left = without_line(text, line);
    let to = before.map_or(left.len(), |b| line_text(&left, &EntityUri::block(b)).0);
    format!("{}{heading}{}", &left[..to], &left[to..])
}

/// `text` with the new line x right before the line `before`, or last.
fn with_x(text: &str, before: Option<&str>) -> String {
    put(
        &format!("{text}* x\n:PROPERTIES:\n:ID: x\n:END:\n"),
        "x",
        before,
    )
}

/// `text` with one more blank line above the lines.
fn blank_at_the_top(text: &str) -> String {
    text.replacen("#+TITLE: Notes\n", "#+TITLE: Notes\n\n", 1)
}

/// The user saves `text` as Notes; a line the store does not hold is new.
fn user_saves_notes(vault: &Vault, text: &str) {
    let new = ids_in(text)
        .into_iter()
        .filter(|id| vault.store.world.block(id).is_none());
    vault.store.pasted.lock().unwrap().extend(new);
    user_writes(vault, &vault.at("Notes.org"), text, FileChangeKind::Modify);
}

/// The lines of the saved Notes whose text Holon does not have.
fn texts_not_taken_in(vault: &Vault, saved: &str) -> Vec<EntityUri> {
    let mut lines = ids_in(saved);
    lines.retain(|id| *id != page("Notes") && content_of(vault, id.id()) != heading_of(saved, id));
    lines
}

async fn wait_for(what: &str, vault: &Vault, there: impl Fn() -> bool) {
    let since = Instant::now();
    while !there() {
        assert!(
            since.elapsed() < Duration::from_secs(5),
            "{what} did not come; Holon has {}",
            order(vault)
        );
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
}

/// Runs each case on a rig of its own, all at once, because a case mostly waits
/// for polls. Fails with every red case.
pub(super) fn each_is_green<C: Debug + Sync>(cases: &[C], faults: fn(&C) -> Vec<String>) {
    let red: Vec<String> = std::thread::scope(|scope| {
        let runs: Vec<_> = cases
            .iter()
            .map(|case| (case, scope.spawn(move || faults(case))))
            .collect();
        runs.into_iter()
            .map(|(case, run)| {
                let faults = run.join().unwrap_or_else(|p| vec![message_of(p)]);
                (case, faults)
            })
            .filter(|(_, faults)| !faults.is_empty())
            .map(|(case, faults)| format!("{case:?}: {}", faults.join(", ")))
            .collect()
    });
    assert!(red.is_empty(), "{} red:\n{}", red.len(), red.join("\n"));
}

/// Holon wrote Notes without the line of each page, and the user saves Notes.
#[derive(Debug)]
struct Reorder {
    seed: &'static Seed,
    pages: &'static [&'static str],
    save: Save,
    /// The user pasted this line into Other before the save.
    pasted_into_other: Option<&'static str>,
    want: &'static str,
}

const REORDERS: [Reorder; 11] = [
    // A move over the page, beside it, and behind a page that is first.
    Reorder {
        seed: &SEED,
        pages: &["b"],
        save: |t| put(t, "c", Some("a")),
        pasted_into_other: None,
        want: "c a b d",
    },
    Reorder {
        seed: &SEED,
        pages: &["b"],
        save: |t| put(t, "d", Some("c")),
        pasted_into_other: None,
        want: "a b d c",
    },
    Reorder {
        seed: &SEED,
        pages: &["a"],
        save: |t| put(t, "c", Some("b")),
        pasted_into_other: None,
        want: "a c b d",
    },
    // Pages go with the line before them.
    Reorder {
        seed: &FIVE,
        pages: &["b", "c"],
        save: |t| put(t, "a", None),
        pasted_into_other: None,
        want: "d g a b c",
    },
    Reorder {
        seed: &FIVE,
        pages: &["b", "d"],
        save: |t| put(t, "c", Some("a")),
        pasted_into_other: None,
        want: "c d a b g",
    },
    // The line before the page leaves: deleted, into Other, below another line.
    Reorder {
        seed: &SEED,
        pages: &["c"],
        save: |t| without_line(t, "b"),
        pasted_into_other: None,
        want: "a c d",
    },
    Reorder {
        seed: &SEED,
        pages: &["b"],
        save: |t| without_line(t, "a"),
        pasted_into_other: None,
        want: "b c d",
    },
    Reorder {
        seed: &SEED,
        pages: &["c"],
        save: |t| without_line(t, "b"),
        pasted_into_other: Some("b"),
        want: "a c d",
    },
    Reorder {
        seed: &SEED,
        pages: &["c"],
        save: |t| t.replacen("* b\n", "** b\n", 1),
        pasted_into_other: None,
        want: "a c d",
    },
    // No line gets another place.
    Reorder {
        seed: &SEED,
        pages: &["b"],
        save: blank_at_the_top,
        pasted_into_other: None,
        want: "a b c d",
    },
    Reorder {
        seed: &SEED,
        pages: &["b"],
        save: |t| by_the_user(t, "d"),
        pasted_into_other: None,
        want: "a b c d",
    },
];

/// The user saves `text` as Notes. Returns the order calls until rest.
async fn calls_of_a_save(vault: &Vault, text: &str) -> Vec<(&'static str, EntityUri)> {
    vault.store.order_calls.lock().unwrap().clear();
    let reads = vault.store.reads.lock().unwrap().len();
    user_saves_notes(vault, text);
    vault.store.deliver();
    vault.settle().await;
    vault.rest_after_scans().await;
    let read = vault.store.reads.lock().unwrap().len() > reads;
    assert!(read, "RIG: no ingest of the save ran");
    vault.store.order_calls.lock().unwrap().clone()
}

async fn faults_of_a_reorder(errors: Errors, case: &Reorder) -> Vec<String> {
    let vault = Vault::boot_seeded(&errors, case.seed, None).await;
    let notes = || std::fs::read_to_string(vault.at("Notes.org")).unwrap();
    vault.settle().await;
    for line in case.pages {
        becomes_page(&vault, line);
        vault.store.deliver();
        vault.settle().await;
        vault.rest_after_scans().await;
        let held = ids_in(&notes()).contains(&EntityUri::block(line));
        assert!(!held, "RIG: Notes still holds the page {line}");
    }
    let page_files = || {
        let files = vault.files();
        case.pages
            .iter()
            .map(|line| files[&EntityUri::block(line)].clone())
            .collect::<Vec<_>>()
    };
    let (was, files) = (order(&vault), page_files());
    if let Some(line) = case.pasted_into_other {
        let (from, other) = (notes(), vault.at("Other.org"));
        let (_, heading) = line_text(&from, &EntityUri::block(line));
        let text = std::fs::read_to_string(&other).unwrap() + heading;
        user_writes(&vault, &other, &text, FileChangeKind::Modify);
        vault.settle().await;
    }
    let saved = (case.save)(&notes());
    let calls = calls_of_a_save(&vault, &saved).await;
    let (first, not_taken_in) = (order(&vault), texts_not_taken_in(&vault, &saved));
    let next_calls = calls_of_a_save(&vault, &blank_at_the_top(&notes())).await;
    let next = order(&vault);
    let placed = calls.iter().any(|(kind, _)| *kind == "place");
    let faults = [
        (first != case.want, format!("Holon has {first}")),
        (!not_taken_in.is_empty(), format!("old {not_taken_in:?}")),
        (was == case.want && placed, format!("calls {calls:?}")),
        (next != first, format!("then Holon has {next}")),
        (!next_calls.is_empty(), format!("then calls {next_calls:?}")),
        (page_files() != files, format!("files {:?}", page_files())),
    ];
    let faults = faults.into_iter().filter(|(fault, _)| *fault);
    faults.map(|(_, what)| what).collect()
}

#[test]
fn a_save_gives_the_lines_the_users_order_around_a_page() {
    each_is_green(&REORDERS, |case| {
        on_a_fresh_rig_running(|errors| faults_of_a_reorder(errors, case))
    });
}

/// When Holon moves the line that the user deletes, and to which place.
#[derive(Debug, Clone, Copy)]
enum HolonMoves {
    Never,
    BeforeTheSave(usize),
    AfterTheSave(usize),
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Stop {
    No,
    /// The user deletes the line while Holon does not run.
    Yes,
    /// Also the text that Holon stored of the file is gone.
    WithoutTheStoredText,
}

/// The lines become pages in Holon, the user saves Notes, Holon reads that save
/// and does not write Notes, and the user deletes `line`.
#[derive(Debug)]
struct DeletedLine {
    seed: &'static Seed,
    pages: &'static [&'static str],
    moves: HolonMoves,
    save: Save,
    /// What Holon has after that save.
    read: &'static str,
    stop: Stop,
    line: &'static str,
    /// The line stays, because Holon moved it.
    stays: bool,
}

/// The user deletes c, then d; b is a page.
const C_THEN_D: DeletedLine = DeletedLine {
    seed: &SEED,
    pages: &["b"],
    moves: HolonMoves::Never,
    save: |t| without_line(t, "c"),
    read: "a b d",
    stop: Stop::No,
    line: "d",
    stays: false,
};

const DELETED_LINES: [DeletedLine; 13] = [
    C_THEN_D,
    DeletedLine {
        stop: Stop::Yes,
        ..C_THEN_D
    },
    DeletedLine {
        seed: &FIVE,
        pages: &["b", "c"],
        save: |t| without_line(t, "g"),
        read: "a b c d",
        ..C_THEN_D
    },
    DeletedLine {
        seed: &THREE,
        pages: &["a"],
        read: "a b",
        line: "b",
        ..C_THEN_D
    },
    DeletedLine {
        save: |t| by_the_user(&without_line(t, "c"), "d"),
        ..C_THEN_D
    },
    DeletedLine {
        save: |t| put(&without_line(t, "c"), "d", Some("b")).replacen("* d\n", "** d\n", 1),
        read: "a b",
        ..C_THEN_D
    },
    // A new line behind the page.
    DeletedLine {
        save: |t| with_x(&without_line(t, "c"), Some("d")),
        read: "a b x d",
        line: "x",
        ..C_THEN_D
    },
    DeletedLine {
        seed: &THREE,
        save: |t| with_x(&without_line(t, "c"), None),
        read: "a b x",
        line: "x",
        ..C_THEN_D
    },
    // The user's own move put the page behind another line.
    DeletedLine {
        save: |t| put(t, "c", Some("a")),
        read: "c a b d",
        ..C_THEN_D
    },
    // Holon moved the line, also to the place that the save gives it.
    DeletedLine {
        moves: HolonMoves::BeforeTheSave(0),
        read: "d a b",
        stays: true,
        ..C_THEN_D
    },
    DeletedLine {
        moves: HolonMoves::BeforeTheSave(1),
        read: "a d b",
        stays: true,
        ..C_THEN_D
    },
    DeletedLine {
        moves: HolonMoves::AfterTheSave(0),
        stays: true,
        ..C_THEN_D
    },
    // The user moved c and d past each other, which names both as the user's.
    DeletedLine {
        moves: HolonMoves::AfterTheSave(0),
        save: |t| put(t, "d", Some("c")),
        read: "a b d c",
        stays: true,
        ..C_THEN_D
    },
];

/// Where a deleted line is at rest, and the notices that name it.
#[derive(Debug, PartialEq)]
struct LineEnd {
    stored: bool,
    files: usize,
    notices: BTreeSet<&'static str>,
}

const HELD: LineEnd = LineEnd {
    stored: false,
    files: 0,
    notices: BTreeSet::new(),
};

fn notices_of(vault: &Vault, line: &str) -> BTreeSet<&'static str> {
    let heard = vault.conditions.heard.lock().unwrap();
    let of_line = heard
        .iter()
        .filter(|h| h.blocks.iter().any(|block| block == line));
    of_line.map(|h| h.notice).collect()
}

/// The end of the line, and whether Holon said that it has no stored text.
async fn left_by_a_deletion(errors: Errors, case: &DeletedLine) -> (LineEnd, bool) {
    let mut vault = Vault::boot_seeded(&errors, case.seed, None).await;
    let notes = vault.at("Notes.org");
    let read = || std::fs::read_to_string(&notes).unwrap();
    vault.settle().await;
    for line in case.pages {
        becomes_page(&vault, line);
    }
    if let HolonMoves::BeforeTheSave(at) = case.moves {
        holon_moves(&vault, case.line, &page("Notes"), at);
    }
    *vault.fs.stopped_writes.lock().unwrap() = Some(StoppedWrites {
        file: canonical(&notes),
        fails: case.stop != Stop::No,
        tried: false,
    });
    let saved = (case.save)(&read());
    user_saves_notes(&vault, &saved);
    vault.store.deliver();
    let has_read = || order(&vault) == case.read;
    wait_for(&format!("the order {}", case.read), &vault, has_read).await;
    let tried = || {
        vault
            .fs
            .stopped_writes
            .lock()
            .unwrap()
            .as_ref()
            .unwrap()
            .tried
    };
    wait_for("Holon's write of Notes", &vault, tried).await;
    assert_eq!(read(), saved, "RIG: Holon wrote Notes");
    assert_eq!(texts_not_taken_in(&vault, &saved), []);
    if let HolonMoves::AfterTheSave(at) = case.moves {
        holon_moves(&vault, case.line, &page("Notes"), at);
        vault.store.deliver();
    }
    let without = without_line(&saved, case.line);
    let mut notices = BTreeSet::new();
    if case.stop == Stop::No {
        user_saves_notes(&vault, &without);
        *vault.fs.stopped_writes.lock().unwrap() = None;
    } else {
        stop(&vault).await;
        assert_eq!(read(), saved, "RIG: Holon wrote Notes before the stop");
        notices = notices_of(&vault, case.line);
        if case.stop == Stop::WithoutTheStoredText {
            let bases = vault.root.path().join(".holon/bases");
            assert!(std::fs::read_dir(&bases).unwrap().next().is_some());
            for base in std::fs::read_dir(&bases).unwrap() {
                std::fs::remove_file(base.unwrap().path()).unwrap();
            }
        }
        std::fs::write(&notes, &without).unwrap();
        vault = start_again(&errors, &vault).await;
        vault.rest_after_scans().await;
    }
    vault.settle().await;
    notices.extend(notices_of(&vault, case.line));
    let line = EntityUri::block(case.line);
    let holds = |file: &PathBuf| ids_in(&std::fs::read_to_string(file).unwrap()).contains(&line);
    let end = LineEnd {
        stored: vault.store.world.block(&line).is_some(),
        files: vault.files().values().filter(|file| holds(file)).count(),
        notices,
    };
    let heard = vault.conditions.heard.lock().unwrap();
    let no_stored_text = heard.iter().any(|h| {
        h.notice == "writeback_degraded"
            && h.detail
                .starts_with("Notes.org: the merge base is missing or does not match")
    });
    (end, no_stored_text)
}

#[test]
fn a_deleted_line_beside_a_page_stays_only_when_holon_moved_it() {
    each_is_green(&DELETED_LINES, |case| {
        let (end, no_stored_text) =
            on_a_fresh_rig_running(|errors| left_by_a_deletion(errors, case));
        let kept = LineEnd {
            stored: true,
            files: 1,
            notices: BTreeSet::from([DELETED_CHANGED]),
        };
        let want = if case.stays { kept } else { HELD };
        let right = end == want && !no_stored_text;
        let fault = format!("{end:?}, no stored text: {no_stored_text}");
        if right { vec![] } else { vec![fault] }
    });
}

/// Without the stored text nobody knows who gave d its place, so d must stay
/// with a notice. The deletion holds, and only the lost text is disclosed.
#[test]
fn known_red_a_deletion_after_a_restart_without_the_stored_text_holds() {
    let case = DeletedLine {
        stop: Stop::WithoutTheStoredText,
        ..C_THEN_D
    };
    let end = on_a_fresh_rig_running(|errors| left_by_a_deletion(errors, &case));
    assert_eq!(end, (HELD, true));
}

/// b is a page, and Notes still has its old text when the user saves it.
#[derive(Debug)]
struct NamedPage {
    /// Holon moved the page last before the save.
    holon_moved: bool,
    save: Save,
    /// The user's place of the page, where it is another one than Holon's.
    users_place: Option<&'static str>,
}

const NAMED_PAGES: [NamedPage; 6] = [
    NamedPage {
        holon_moved: false,
        save: |t| by_the_user(t, "c"),
        users_place: None,
    },
    NamedPage {
        holon_moved: true,
        save: |t| by_the_user(t, "a"),
        users_place: None,
    },
    NamedPage {
        holon_moved: true,
        save: |t| by_the_user(t, "c"),
        users_place: None,
    },
    NamedPage {
        holon_moved: true,
        save: |t| by_the_user(t, "d"),
        users_place: None,
    },
    BOTH_MOVED,
    NamedPage {
        holon_moved: true,
        save: |t| put(t, "b", Some("d")),
        users_place: Some("place (in the file: after \"c\")"),
    },
];

const BOTH_MOVED: NamedPage = NamedPage {
    holon_moved: true,
    save: |t| put(t, "b", Some("a")),
    users_place: Some("place (in the file: first)"),
};

/// What a save of the old text left.
#[derive(Debug, Clone)]
struct NamedPageEnd {
    order: String,
    /// The blocks that the ingest placed.
    placed: Vec<EntityUri>,
    not_taken_in: Vec<EntityUri>,
    /// The fields of each notice that Holon overruled the user's page b.
    notices: Vec<Vec<String>>,
    /// The lines of each conflict copy.
    copies: Vec<Vec<String>>,
}

impl NamedPage {
    /// Holon's place holds. A place of the user is named and kept in a copy.
    fn faults(&self, saved: &str, end: &NamedPageEnd) -> Vec<&'static str> {
        let order = if self.holon_moved {
            "a c d b"
        } else {
            "a b c d"
        };
        let told = |place: &str| vec![vec![place.to_string()]];
        let notices = self.users_place.map(told).unwrap_or_default();
        let copies: Vec<_> = self
            .users_place
            .iter()
            .map(|_| stated_lines(saved))
            .collect();
        let faults = [
            (end.order != order, "another order"),
            (!end.placed.is_empty(), "the ingest placed a block"),
            (!end.not_taken_in.is_empty(), "a text is not taken in"),
            (end.notices != notices, "other notices"),
            (end.copies != copies, "other copies"),
        ];
        let faults = faults.into_iter().filter(|(fault, _)| *fault);
        faults.map(|(_, what)| what).collect()
    }
}

/// The saved text and what it left.
async fn left_by_a_named_page(errors: Errors, case: &NamedPage) -> (String, NamedPageEnd) {
    let vault = Vault::boot(&errors).await;
    vault.settle().await;
    becomes_page(&vault, "b");
    if case.holon_moved {
        let (b, d) = (EntityUri::block("b"), EntityUri::block("d"));
        let moved = vault.store.world.place(&b, &page("Notes"), Some(&d)).await;
        moved.unwrap();
    }
    let saved = (case.save)(&std::fs::read_to_string(vault.at("Notes.org")).unwrap());
    let calls = calls_of_a_save(&vault, &saved).await;
    let placed = calls.into_iter().filter(|(kind, _)| *kind == "place");
    let overrules = vault.conditions.overrules.lock().unwrap();
    let fields = |o: &Overrule| match &o.change {
        Some(holon_conditions::HolonChange::Edited { fields }) => fields.clone(),
        other => vec![format!("{other:?}")],
    };
    let of_b = overrules.iter().filter(|o| o.id == EntityUri::block("b"));
    let copies = files_in(vault.root.path()).1;
    let copy = |file: &PathBuf| stated_lines(&std::fs::read_to_string(file).unwrap());
    let end = NamedPageEnd {
        order: order(&vault),
        placed: placed.map(|(_, id)| id).collect(),
        not_taken_in: texts_not_taken_in(&vault, &saved),
        notices: of_b.map(fields).collect(),
        copies: copies.iter().map(copy).collect(),
    };
    (saved, end)
}

#[test]
fn a_page_named_in_the_old_text_keeps_the_place_holon_gave_it() {
    each_is_green(&NAMED_PAGES, |case| {
        let (saved, end) = on_a_fresh_rig_running(|errors| left_by_a_named_page(errors, case));
        let faults = case.faults(&saved, &end);
        let saved = stated_lines(&saved);
        let faults = faults.into_iter();
        faults
            .map(|fault| format!("{fault} after the save {saved:?}: {end:?}"))
            .collect()
    });
}

/// The rig self-test of [`NamedPage::faults`]: a page that both sides moved is
/// red without the notice, with a notice of another place, without the copy
/// and at the user's place.
#[test]
fn a_page_that_both_sides_moved_needs_its_place_its_notice_and_its_copy() {
    let line = |id: &str| format!("* {id}\n:PROPERTIES:\n:ID: {id}\n:END:\n");
    let lines: String = ["b", "a", "c", "d"].map(line).concat();
    let saved = format!("#+TITLE: Notes\n#+ID: notes-page\n{lines}");
    let right = NamedPageEnd {
        order: "a c d b".into(),
        placed: vec![],
        not_taken_in: vec![],
        notices: vec![vec![BOTH_MOVED.users_place.unwrap().to_string()]],
        copies: vec![stated_lines(&saved)],
    };
    let faults = |end: &NamedPageEnd| BOTH_MOVED.faults(&saved, end);
    assert_eq!(faults(&right), [""; 0]);
    let silent = NamedPageEnd {
        notices: vec![],
        ..right.clone()
    };
    assert_eq!(faults(&silent), ["other notices"]);
    let other_place = NamedPageEnd {
        notices: vec![vec!["place (in the file: after \"c\")".into()]],
        ..right.clone()
    };
    assert_eq!(faults(&other_place), ["other notices"]);
    let no_copy = NamedPageEnd {
        copies: vec![],
        ..right.clone()
    };
    assert_eq!(faults(&no_copy), ["other copies"]);
    let users_place = NamedPageEnd {
        order: "b a c d".into(),
        ..right
    };
    assert_eq!(faults(&users_place), ["another order"]);
}
