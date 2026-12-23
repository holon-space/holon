//! A shared page is held by a pasted block of another page while one headline
//! gets an edit in Holon and an outside save.
//!
//! @pbt kind harness
//! @pbt covers file-sync-3way-text-merge — a hold of a shared page does not
//! change the result of an edit in Holon and an outside edit of one block
//!
//! Fixed cases, no draw: each one boots the whole app and shares a page. A
//! share needs the Loro layer, so the held forms run with Loro only.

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
    if off_disk == OffDisk::Refused {
        app.org_fs.arm_write_failure(&path);
    } else {
        share(&app, 0).await.expect("share");
        app.settle().await;
        save(&app, |text| text + PASTED).await;
        app.settle().await;
        assert_eq!(told(&app, held).len(), 1, "{form}: the page is held");
    }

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
    match off_disk {
        OffDisk::Refused => app.org_fs.clear_write_faults(&path),
        OffDisk::HeldUntilTheSave => {}
        OffDisk::HeldAfterTheSave => {
            app.settle().await;
            save(&app, |text| text.replace(PASTED, "")).await;
        }
    }
    let text = tokio::time::timeout(Duration::from_secs(30), async {
        loop {
            app.settle().await;
            let file = app.org_fs.read_to_string(&path).await.expect("read");
            let text = stored(&app).await;
            if file.contains(&format!("* {text}\n")) {
                return text;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
    })
    .await
    .unwrap_or_else(|_| panic!("{form}: the file and the store never agree"));
    print_step(&app, &form, "agreed").await;

    assert!(told(&app, held).is_empty(), "{form}: the hold has ended");
    let overruled = told(&app, |c| {
        matches!(
            c,
            holon_conditions::ConditionKind::FileEditOverruled { .. }
                | holon_conditions::ConditionKind::HolonEditOverruled { .. }
        )
    });
    let bus = app
        .injector()
        .expect("injector")
        .resolve::<Arc<holon_conditions::ConditionBus>>();
    let changes = bus
        .current()
        .into_iter()
        .filter_map(|c| match c.reason {
            holon_conditions::ConditionKind::FileEditOverruled { change, .. } => {
                Some(format!("{} {change:?}", c.subject))
            }
            holon_conditions::ConditionKind::HolonEditOverruled { conflicts, .. } => {
                Some(format!("{} {conflicts:?}", c.subject))
            }
            _ => None,
        })
        .collect();
    let files = app
        .org_fs
        .scan_directory(app.org_root())
        .await
        .expect("scan");
    let mut copies = Vec::new();
    for copy in files.files {
        if holon_core::conflict_copy::is_conflict_copy(&copy) {
            copies.push(app.org_fs.read_to_string(&copy).await.expect("read"));
        }
    }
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

/// `copy` without its share property lines, and how many there were. A held
/// form shares the page, so the outside file carries the share property.
fn without_share_ids(copy: &str) -> (String, usize) {
    let share_id =
        regex::Regex::new(r"^\s*:shared-tree-id: [0-9a-f]{8}(-[0-9a-f]{4}){3}-[0-9a-f]{12}$")
            .unwrap();
    let (ids, rest): (Vec<&str>, Vec<&str>) = copy.lines().partition(|l| share_id.is_match(l));
    (rest.join("\n"), ids.len())
}

#[test]
fn a_held_page_gives_the_conflict_of_a_page_without_a_hold() {
    let rt = runtime();
    let run = |off_disk, loro| {
        let end = rt.block_on(both_edits(rt.clone(), SAME_WORD, off_disk, loro));
        let mut copies = Vec::new();
        for copy in &end.copies {
            let drawers = copy.lines().filter(|l| l.trim() == ":PROPERTIES:").count();
            let (rest, ids) = without_share_ids(copy);
            let shared = off_disk != OffDisk::Refused;
            assert_eq!(
                ids,
                if shared { drawers } else { 0 },
                "{off_disk:?}: {copy}"
            );
            copies.push(rest);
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
            let subject = format!("subject: {:?}", block_id(0));
            assert!(
                end.overruled.iter().any(|n| n.contains(&subject))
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
            let subject = format!("subject: {:?}", block_id(0));
            let named = end.overruled.iter().any(|n| n.contains(&subject));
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
