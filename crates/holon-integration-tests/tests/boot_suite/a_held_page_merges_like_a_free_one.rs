//! A shared page is held by a pasted block of another page while one headline
//! gets an edit in Holon and an outside save.
//!
//! @pbt kind harness
//! @pbt covers file-sync-3way-text-merge — a hold of a shared page does not
//! change the result of an edit in Holon and an outside edit of one block
//!
//! Fixed cases, no draw: each one boots the whole app and shares a page. A
//! share needs the Loro layer, so the held forms run with Loro only.
//!
//! Ruling of 2026-12-27 23:23 on #1987: the test looks for a set-aside text in
//! its new place, and still demands word, copy and notice.

use std::sync::Arc;
use std::time::Duration;

use holon_filesystem::FileSystem as _;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::TestEnvironmentBuilder;
use holon_loro::share_identity::IdentitySlot;

use super::share_boot_fixtures::PageShape;
use super::share_boot_fixtures::block_id;
use super::share_boot_fixtures::page_file;
use super::share_boot_fixtures::share;

const FILE: &str = "Dk0.org";
/// A block that the page file of the other page declares.
const PASTED: &str = "* Block 1\n:PROPERTIES:\n:ID: dk-block-1\n:END:\n";
const OUTSIDE: &str = "Saved 0";

/// The headline's text in the file at boot, and Holon's edit of it.
#[derive(Clone, Copy)]
struct Texts {
    base: &'static str,
    in_holon: &'static str,
}

/// Holon and the outside save edit different words.
const TWO_WORDS: Texts = Texts {
    base: "Block 0",
    in_holon: "Block 7",
};
/// Holon and the outside save edit the same word.
const SAME_WORD: Texts = Texts {
    base: "Block 0",
    in_holon: "edit 7",
};
/// Both sides replace the same words.
const SAME_WORDS: Texts = Texts {
    base: "Headline 0",
    in_holon: "edit 0",
};

/// Holon has the outside text and one word more.
const ONE_WORD_MORE: Texts = Texts {
    base: "Block 0",
    in_holon: "Saved 0 more",
};
/// Holon and the outside save type at the two ends of one word.
const ENDS_OF_A_WORD: Texts = Texts {
    base: "Save 0",
    in_holon: "reSave 0",
};
/// Holon types behind letters that the outside save deletes.
const DELETED_LETTERS: Texts = Texts {
    base: "Saved 0 old",
    in_holon: "Saved 0 older",
};

/// The block after both edits, with the conflict copies and the notices of a
/// conflict that the app shows then. `changes` holds the subject and the change
/// of each notice, without the temporary paths.
struct End {
    text: String,
    copies: Vec<String>,
    overruled: Vec<String>,
    changes: Vec<String>,
}

#[derive(Clone, Copy, Debug, PartialEq)]
enum OffDisk {
    /// The disk refuses Holon's write.
    Refused,
    /// The page is held; the save of the headline also removes the pasted
    /// block.
    HeldUntilTheSave,
    /// The page is held; a later save removes the pasted block.
    HeldAfterTheSave,
}

async fn save(app: &TestEnvironment, change: impl FnOnce(String) -> String) {
    let path = app.org_file_path(FILE);
    let text = app.org_fs.read_to_string(&path).await.expect("read");
    app.write_org_file(FILE, &change(text)).await.expect("save");
    let seq = app.org_fs.last_change_seq();
    app.wait_for_org_change_processed(seq, Duration::from_secs(60))
        .await;
}

/// The conditions of the app that `is` accepts.
fn told(
    app: &TestEnvironment,
    is: impl Fn(&holon_conditions::ConditionKind) -> bool,
) -> Vec<String> {
    let bus = app
        .injector()
        .expect("injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>();
    let all = bus.current().into_iter();
    all.filter(|c| is(&c.reason))
        .map(|c| format!("{c:?}"))
        .collect()
}

async fn stored(app: &TestEnvironment) -> String {
    let rows = app
        .query_sql("SELECT content FROM block_raw WHERE id = 'block:dk-block-0'")
        .await
        .expect("query");
    let [row] = rows.as_slice() else {
        panic!("one row of the block, got {rows:?}");
    };
    let text = row.get("content").and_then(|v| v.as_string());
    text.expect("a text").to_string()
}

/// Store text, file text and every condition of the app at one step.
async fn print_step(app: &TestEnvironment, form: &str, step: &str) {
    let file = app.org_fs.read_to_string(&app.org_file_path(FILE)).await;
    println!(
        "STEP {form} | {step} | store {:?} | file {:?} | conditions {:?}",
        stored(app).await,
        file.map(|f| f
            .lines()
            .find(|l| l.starts_with("* "))
            .unwrap_or("")
            .to_string()),
        told(app, |_| true)
    );
}

/// The id of each headline `words` of the file.
async fn ids_of(app: &TestEnvironment, file: &str, words: &str) -> Vec<String> {
    let text = app.org_fs.read_to_string(&app.org_file_path(file)).await;
    let text = text.expect("read");
    let lines: Vec<&str> = text.lines().collect();
    let headline = format!("* {words}");
    let at = (0..lines.len()).filter(|&at| lines[at] == headline);
    at.map(|at| {
        let own = lines[at + 1..].iter().take_while(|l| !l.starts_with('*'));
        let id = own.filter_map(|l| l.strip_prefix(":ID:")).next();
        id.map_or("no id".to_string(), |id| id.trim().to_string())
    })
    .collect()
}

/// Holon waits 30 seconds for the cut of the original before a pasted line
/// becomes a line of its own.
async fn wait_for_an_own_id(app: &TestEnvironment, words: &str) {
    let limit = std::time::Instant::now() + Duration::from_secs(60);
    while std::time::Instant::now() < limit && ids_of(app, FILE, words).await == ["dk-block-1"] {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    app.settle().await;
}

/// What is wrong with the pasted line in Dk0.org and with its origin in
/// Dk1.org.
async fn paste_faults(app: &TestEnvironment, words: &str, form: &str, step: &str) -> Vec<String> {
    let mut faults = Vec::new();
    let pasted = ids_of(app, FILE, words).await;
    match pasted.as_slice() {
        [id] if id != "dk-block-1" && id != "no id" => {
            let sql = format!("SELECT content FROM block_raw WHERE id = 'block:{id}'");
            let rows = app.query_sql(&sql).await.expect("query");
            let shown = rows
                .iter()
                .any(|row| row.get("content").and_then(|v| v.as_string()) == Some(words));
            if !shown {
                faults.push(format!("{form} {step}: {id} is not in Holon: {rows:?}"));
            }
        }
        _ => faults.push(format!("{form} {step}: ids of the pasted line: {pasted:?}")),
    }
    let origin = ids_of(app, "Dk1.org", "Block 1").await;
    if origin != ["dk-block-1"] {
        faults.push(format!(
            "{form} {step}: ids of the line of Dk1.org: {origin:?}"
        ));
    }
    faults
}

/// Where the pasted block of the other page is.
async fn print_paste(app: &TestEnvironment, form: &str) {
    let rows = app
        .query_sql("SELECT id, parent_id, content FROM block_raw WHERE id LIKE 'block:dk-%' OR content = 'Block 1'")
        .await
        .expect("query");
    println!(
        "PASTE {form} | rows {rows:?} | conditions {:?}",
        told(app, |_| true)
    );
    for file in ["Dk0.org", "Dk1.org"] {
        let text = app.org_fs.read_to_string(&app.org_file_path(file)).await;
        println!("PASTE {form} | {file} {text:?}");
    }
}

/// The block's text, when the file and the store both have it.
async fn agreed(app: &TestEnvironment, form: &str) -> String {
    let path = app.org_file_path(FILE);
    tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            app.settle().await;
            let file = app.org_fs.read_to_string(&path).await.expect("read");
            let text = stored(app).await;
            if file.contains(&format!("* {text}\n")) {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{form}: the file and the store never agree"))
}

async fn both_edits(
    rt: Arc<tokio::runtime::Runtime>,
    texts: Texts,
    off_disk: OffDisk,
    loro: bool,
) -> End {
    let form = format!("{off_disk:?} loro={loro}");
    let shape = PageShape {
        before: 0,
        after: 1,
        under_block: false,
        depth: 0,
        fan: 1,
    };
    let (file, text) = shape.page_file(0);
    let text = text.replace("* Block 0\n", &format!("* {}\n", texts.base));
    let (other, other_text) = page_file(1);
    let builder = TestEnvironmentBuilder::new()
        .with_org_file(file, text)
        .with_org_file(other, other_text);
    let builder = if loro {
        builder
    } else {
        builder.without_loro()
    };
    let app = builder.build(rt).await.expect("boot");
    assert_eq!(app.loro_enabled(), loro, "{form}: the mode that boots");
    if loro {
        let identity = app
            .injector()
            .expect("injector")
            .resolve::<Arc<IdentitySlot>>();
        identity.loaded().await.expect("the boot mints a key");
    }
    app.settle().await;
    print_step(&app, &form, "boot").await;

    let path = app.org_file_path(FILE);
    let held = |c: &holon_conditions::ConditionKind| {
        matches!(c, holon_conditions::ConditionKind::ShareFileHeld { .. })
    };
    if off_disk != OffDisk::Refused {
        share(&app, 0).await.expect("share");
        app.settle().await;
        save(&app, |text| text + PASTED).await;
        app.settle().await;
        print_paste(&app, &form).await;
    }
    // The outside save starts from a text without Holon's edit, so no write of
    // Holon may land before it.
    app.org_fs.arm_write_failure(&path);

    app.update_block_content(&block_id(0), texts.in_holon)
        .await
        .expect("the edit in Holon");
    tokio::time::timeout(Duration::from_secs(30), async {
        while stored(&app).await != texts.in_holon {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .expect("the edit reaches the store");
    print_step(&app, &form, "edit in Holon").await;
    let before = app.org_fs.read_to_string(&path).await.expect("read");
    assert!(
        before.contains(&format!("* {}\n", texts.base)),
        "{form}: premise: Holon's edit is not on disk: {before}"
    );

    save(&app, |text| {
        let text = text.replace(&format!("* {}\n", texts.base), &format!("* {OUTSIDE}\n"));
        match off_disk {
            OffDisk::HeldUntilTheSave => text.replace(PASTED, ""),
            _ => text,
        }
    })
    .await;
    print_step(&app, &form, "outside save").await;
    app.org_fs.clear_write_faults(&path);
    if off_disk == OffDisk::HeldAfterTheSave {
        // `settle` does not wait for a write that the disk refused before.
        agreed(&app, &form).await;
        save(&app, |text| text.replace(PASTED, "")).await;
    }
    let text = agreed(&app, &form).await;
    print_step(&app, &form, "agreed").await;

    assert!(told(&app, held).is_empty(), "{form}: the hold has ended");
    let copies = super::kept_copies::copies(&app);
    let overruled = super::kept_copies::file_sync_notices(&app)
        .into_iter()
        .filter(|notice| {
            copies
                .iter()
                .any(|copy| super::kept_copies::says_kept(notice, &copy.name))
        })
        .map(|notice| format!("{:?}", notice.kind))
        .collect::<Vec<_>>();
    println!("END {form} | {copies:?} | {overruled:?}");
    let changes = overruled.clone();
    let copies = copies.into_iter().map(|copy| copy.text).collect();
    End {
        text,
        copies,
        overruled,
        changes,
    }
}

fn runtime() -> Arc<tokio::runtime::Runtime> {
    Arc::new(
        tokio::runtime::Builder::new_multi_thread()
            .enable_all()
            .build()
            .unwrap(),
    )
}

#[test]
fn a_held_page_merges_two_edits_of_a_block_like_a_page_without_a_hold() {
    let rt = runtime();
    let run = |off_disk, loro| {
        let end = rt.block_on(both_edits(rt.clone(), TWO_WORDS, off_disk, loro));
        let form = format!("{off_disk:?} loro={loro}");
        assert!(
            end.overruled.is_empty(),
            "{form}: merged text is no conflict: {:?}",
            end.overruled
        );
        assert!(
            end.copies.is_empty(),
            "{form}: merged text needs no copy: {:?}",
            end.copies
        );
        end.text
    };
    let without_loro = run(OffDisk::Refused, false);
    let without_a_hold = run(OffDisk::Refused, true);
    assert_eq!(without_loro, "Saved 7");
    assert_eq!(without_a_hold, "Saved 7");
    for off_disk in [OffDisk::HeldUntilTheSave, OffDisk::HeldAfterTheSave] {
        assert_eq!(run(off_disk, true), without_a_hold, "{off_disk:?}");
    }
}

/// `copy` without its share property lines: only a held form shares the page.
fn without_share_ids(copy: &str) -> String {
    let share_id =
        regex::Regex::new(r"^\s*:shared-tree-id: [0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$")
            .unwrap();
    let lines = copy.split_inclusive('\n');
    lines.filter(|l| !share_id.is_match(l.trim_end())).collect()
}

#[test]
fn a_held_page_gives_the_conflict_of_a_page_without_a_hold() {
    let rt = runtime();
    let run = |off_disk, loro| {
        let end = rt.block_on(both_edits(rt.clone(), SAME_WORD, off_disk, loro));
        let mut copies = Vec::new();
        for copy in &end.copies {
            let copy = without_share_ids(copy);
            // Only here the pasted block is still in the text that the copy
            // keeps.
            let pasted = off_disk == OffDisk::HeldAfterTheSave;
            assert_eq!(copy.contains(PASTED), pasted, "{off_disk:?}: {copy}");
            copies.push(copy.replace(PASTED, ""));
        }
        (end.text, copies, end.changes)
    };
    let without_a_hold = run(OffDisk::Refused, true);
    assert!(
        !without_a_hold.2.is_empty() && !without_a_hold.1.is_empty(),
        "both sides edit one word, so a notice and a copy: {without_a_hold:?}"
    );
    assert_eq!(without_a_hold.0, SAME_WORD.in_holon);
    assert!(
        without_a_hold.1[0].contains(&format!("* {OUTSIDE}\n")),
        "the copy holds the outside text: {without_a_hold:?}"
    );
    assert_eq!(run(OffDisk::Refused, false), without_a_hold, "without Loro");
    for off_disk in [OffDisk::HeldUntilTheSave, OffDisk::HeldAfterTheSave] {
        assert_eq!(run(off_disk, true), without_a_hold, "{off_disk:?}");
    }
}

/// The block holds the merged text, or Holon's text beside a conflict copy with
/// the outside text and a notice.
#[test]
fn edits_that_touch_each_other_leave_both_texts() {
    let rt = runtime();
    for (texts, merged) in [
        (ONE_WORD_MORE, "Saved 0 more"),
        (ENDS_OF_A_WORD, "reSaved 0"),
        (DELETED_LETTERS, "Saved 0er"),
    ] {
        for (off_disk, loro) in [
            (OffDisk::Refused, false),
            (OffDisk::Refused, true),
            (OffDisk::HeldUntilTheSave, true),
            (OffDisk::HeldAfterTheSave, true),
        ] {
            let end = rt.block_on(both_edits(rt.clone(), texts, off_disk, loro));
            let form = format!(
                "{:?} {off_disk:?} loro={loro}: {:?}, copies {:?}, notices {:?}",
                texts.in_holon, end.text, end.copies, end.overruled
            );
            println!("END {form}");
            if end.copies.is_empty() && end.overruled.is_empty() {
                assert_eq!(end.text, merged, "{form}");
                continue;
            }
            assert_eq!(end.text, texts.in_holon, "{form}");
            assert!(
                !end.overruled.is_empty()
                    && end.copies.len() == 1
                    && end.copies[0].contains(&format!("* {OUTSIDE}\n")),
                "{form}"
            );
        }
    }
}

/// Each side's words stay readable: in the block, or in a conflict copy while
/// a notice names the conflict. Merged, the two replacements would mix.
#[test]
fn a_failed_write_then_a_save_of_the_same_words_keeps_both_words() {
    let rt = runtime();
    for loro in [false, true] {
        let end = rt.block_on(both_edits(rt.clone(), SAME_WORDS, OffDisk::Refused, loro));
        for word in ["edit", "Saved"] {
            let named = !end.overruled.is_empty();
            let in_copy = named && end.copies.iter().any(|c| c.contains(word));
            assert!(
                end.text.contains(word) || in_copy,
                "loro={loro}: {:?} lost {word:?}, copies {:?}, notices {:?}",
                end.text,
                end.copies,
                end.overruled
            );
        }
    }
}

/// A block of another page is pasted with its id, and Holon writes the page
/// while the pasted line can still become a move: the line stays in the file.
/// Then it gets an id of its own and is in Holon, also after a restart, and the
/// other page keeps its line. `early`: the restart comes before the own id.
fn check_paste(shared: bool, words: &str, early: bool) {
    let form = format!("shared={shared} {words:?} early={early}");
    let rt = runtime();
    rt.clone().block_on(async {
        let (file, text) = PageShape::nested().page_file(0);
        let (other, other_text) = page_file(1);
        let mut app = TestEnvironmentBuilder::new()
            .with_org_file(file, text)
            .with_org_file(other, other_text)
            .build(rt.clone())
            .await
            .expect("boot");
        app.settle().await;
        if shared {
            share(&app, 0).await.expect("share");
            app.settle().await;
        }
        let mut wrong = Vec::new();
        let pasted = PASTED.replace("* Block 1\n", &format!("* {words}\n"));
        save(&app, |text| text + pasted.as_str()).await;
        app.settle().await;
        print_paste(&app, &form).await;
        app.update_block_content(&block_id(0), "Holon writes")
            .await
            .expect("the edit in Holon");
        tokio::time::timeout(Duration::from_secs(30), async {
            loop {
                let file = app.org_fs.read_to_string(&app.org_file_path(FILE)).await;
                if file.expect("read").contains("Holon writes") {
                    return;
                }
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        })
        .await
        .expect("Holon writes the page");
        app.settle().await;
        print_paste(&app, &format!("{form} after Holon's write")).await;
        let ids = ids_of(&app, FILE, words).await;
        if ids.len() != 1 {
            wrong.push(format!(
                "after Holon's write: ids of the pasted line: {ids:?}"
            ));
        }
        if !early {
            wait_for_an_own_id(&app, words).await;
            print_paste(&app, &format!("{form} after the wait")).await;
            wrong.extend(paste_faults(&app, words, &form, "after the wait").await);
        }
        app.stop_app().await.expect("stop");
        app.start_app(true).await.expect("start");
        app.settle().await;
        wait_for_an_own_id(&app, words).await;
        print_paste(&app, &format!("{form} after a restart")).await;
        wrong.extend(paste_faults(&app, words, &form, "after a restart").await);
        println!("PASTE {form} copies {:?}", super::kept_copies::copies(&app));
        assert!(wrong.is_empty(), "{form}:\n{}", wrong.join("\n"));
    });
}

#[test]
fn a_pasted_block_of_a_shared_page_with_changed_words_stays_over_an_early_restart() {
    check_paste(true, "Block 1 pasted", true);
}

#[test]
fn a_pasted_block_of_a_shared_page_with_changed_words_stays_and_gets_its_own_id() {
    check_paste(true, "Block 1 pasted", false);
}

#[test]
fn a_pasted_block_of_a_shared_page_with_same_words_stays_over_an_early_restart() {
    check_paste(true, "Block 1", true);
}

#[test]
fn a_pasted_block_of_a_shared_page_with_same_words_stays_and_gets_its_own_id() {
    check_paste(true, "Block 1", false);
}

#[test]
fn a_pasted_block_with_changed_words_stays_over_an_early_restart() {
    check_paste(false, "Block 1 pasted", true);
}

#[test]
fn a_pasted_block_with_changed_words_stays_and_gets_its_own_id() {
    check_paste(false, "Block 1 pasted", false);
}

#[test]
fn a_pasted_block_with_same_words_stays_over_an_early_restart() {
    check_paste(false, "Block 1", true);
}

#[test]
fn a_pasted_block_with_same_words_stays_and_gets_its_own_id() {
    check_paste(false, "Block 1", false);
}
