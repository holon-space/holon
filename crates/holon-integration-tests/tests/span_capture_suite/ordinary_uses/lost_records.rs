//! The files of a vault meet other records than the ones that Holon had when it
//! quit: a backup came back, a file broke, or only the vault was copied.

use std::path::Path;
use std::path::PathBuf;

use holon_conditions::condition_detail::ConditionDetail;
use holon_conditions::file_sync_notice::FileSyncNotice;

use super::*;

const DATABASE: &str = "test.db";
const LORO: &str = ".loro";
/// As [`Act`] counts: without the page of the folder, the first of all pages.
const LONG_PAGE: usize = 1;
const COPY: &str = "older-copy";
const SLOTS: &str = ".holon/slots";

#[derive(Clone, Copy, Debug)]
pub(super) enum Loss {
    DatabaseDeleted,
    /// The database of [`Act::KeepCopy`] comes back.
    DatabaseOlder,
    DatabaseBroken,
    LoroDeleted,
    /// The Loro documents of [`Act::KeepCopy`] come back.
    LoroOlder,
    /// The vault with its hidden folders is at a new place without a database.
    VaultCopied,
}

/// With the dates of the files.
fn copy(from: &Path, to: &Path) -> Result<()> {
    let mut cp = std::process::Command::new("cp");
    let done = cp.arg("-pR").arg(from).arg(to).status()?;
    anyhow::ensure!(done.success(), "cannot copy {from:?} to {to:?}");
    Ok(())
}

/// The database and its log.
fn database_files(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        if entry.file_name().to_string_lossy().starts_with(DATABASE) {
            files.push(entry.path());
        }
    }
    anyhow::ensure!(!files.is_empty(), "no database in {dir:?}");
    Ok(files)
}

fn delete_database(dir: &Path) -> Result<()> {
    for file in database_files(dir)? {
        std::fs::remove_file(file)?;
    }
    Ok(())
}

#[test]
fn a_notice_of_a_kept_copy_is_true_or_not() {
    let rows = [
        (r#""a text that no page shows" ["a.org"]"#, false, true),
        (r#""a text that no page shows" ["a.org"]"#, true, false),
        (
            r#""no page showed when Holon kept it" ["a.org"]"#,
            false,
            true,
        ),
        (
            r#""no page showed when Holon kept it" ["a.org"]"#,
            true,
            true,
        ),
        (r#"kind: GoneAtStart ["a.org"]"#, false, true),
        (r#"kind: GoneAtStart ["a.org"]"#, true, false),
        (r#"["a.org: both changes are in A"]"#, true, true),
        (r#"["a.org: both changes are in A"]"#, false, false),
        (r#"["b.org", "a.org: both changes are in A"]"#, false, false),
        (r#"["a.org", "b.org: both changes are in B"]"#, false, true),
    ];
    for (notice, all_on_pages, truth) in rows {
        assert_eq!(
            says_the_truth(notice, "a.org", all_on_pages),
            truth,
            "{notice}, {all_on_pages}"
        );
    }
}

pub(super) fn quoted_title(file: &str) -> String {
    let title = Path::new(file).file_stem().expect("a file name");
    format!("“{}”", title.to_str().expect("a name in UTF-8"))
}

/// Some notices name a page by its file, others by its title in quotes.
fn names_the_page(notice: &str, file: &str) -> bool {
    notice.contains(file) || notice.contains(&quoted_title(file))
}

/// By the kind, the title and the number of lines, not by the sentence. A body
/// tells of other pages.
pub(super) fn tells_the_lines(notice: &FileSyncNotice, file: &str, lines: usize) -> bool {
    let title = quoted_title(file);
    let ConditionDetail { headline, body } = &notice.detail;
    let around = headline.replace(&title, "");
    let numbers = around.split(|c: char| !c.is_ascii_digit());
    let numbers: Vec<_> = numbers.filter(|number| !number.is_empty()).collect();
    notice.kind == FileSyncKind::LinesStay
        && lines > 0
        && headline.contains(&title)
        && numbers == [lines.to_string()]
        && body.is_empty()
}

#[test]
fn a_notice_of_lines_that_came_back_has_their_number() {
    let now = "A save of the file of the page “Page 7” lacked 1 lines that Holon has.";
    let soon = "2 lines of the page “Page 7” that a save of its file lacked are back.";
    let other = "1 lines of the page “My notes” that a save of its file lacked are back.";
    let rows: [(FileSyncKind, &str, &[&str], usize, bool); 9] = [
        (FileSyncKind::LinesStay, now, &[], 1, true),
        (FileSyncKind::LinesStay, soon, &[], 2, true),
        (FileSyncKind::LinesStay, now, &[], 2, false),
        (FileSyncKind::LinesStay, soon, &[], 1, false),
        (FileSyncKind::LinesStay, soon, &[], 7, false),
        (FileSyncKind::LinesStay, now, &[], 0, false),
        (FileSyncKind::LinesStay, other, &[], 1, false),
        (
            FileSyncKind::LinesStay,
            now,
            &["the page “My notes”"],
            1,
            false,
        ),
        (FileSyncKind::Overruled, now, &[], 1, false),
    ];
    for (kind, headline, body, lines, told) in rows {
        let notice = FileSyncNotice {
            kind,
            detail: ConditionDetail {
                headline: headline.to_string(),
                body: body.iter().map(|line| line.to_string()).collect(),
            },
            question: None,
        };
        let found = tells_the_lines(&notice, "Page 7.org", lines);
        assert_eq!(found, told, "{notice:?}, {lines}");
    }
}

/// The word is on the page again. `in_a_line`: its whole line had gone.
/// `without`: the kept copies of the text that does not have it.
fn tells_the_word_is_back(
    notice: &FileSyncNotice,
    file: &str,
    in_a_line: bool,
    without: &[&String],
) -> bool {
    let headline = &notice.detail.headline;
    match notice.kind {
        FileSyncKind::LinesStay => in_a_line && tells_the_lines(notice, file, 1),
        FileSyncKind::PutBack => names_the_page(headline, file),
        FileSyncKind::Overruled => {
            names_the_page(headline, file) && headline.contains("brought an older text")
        }
        FileSyncKind::KeptCopy => {
            let notice = format!("{notice:?}");
            (without.iter()).any(|copy| tells_of_the_copy(&notice, file, copy))
        }
        _ => false,
    }
}

/// The page itself, not a line of it, is there again.
fn tells_the_page_is_back(notice: &FileSyncNotice, file: &str) -> bool {
    let headline = &notice.detail.headline;
    let of_the_page = names_the_page(headline, file) && !headline.contains("ine of the page");
    of_the_page
        && match notice.kind {
            FileSyncKind::PutBack => true,
            FileSyncKind::Overruled => headline.contains("it lives on"),
            FileSyncKind::KeptCopy => headline.contains("is in Holon again"),
            _ => false,
        }
}

/// Untrue and accepted (LOSTSTORE1987) after the loss of the Loro store alone:
/// nobody deleted a line. The page has a file, and the notice tells nothing
/// else: "and 1 more" is a notice that nobody read.
pub(super) fn says_that_lines_live_on<'a>(
    notice: &FileSyncNotice,
    mut files: impl Iterator<Item = &'a String>,
) -> bool {
    let detail = &notice.detail;
    let said = |file: &String| {
        !file.starts_with(KEPT)
            && detail.headline
                == format!(
                    "A line of the page {} was deleted, but a file still has a copy, so it lives \
                     on. Values that the file does not show can be missing.",
                    quoted_title(file)
                )
    };
    matches!(notice.kind, FileSyncKind::Overruled)
        && files.any(said)
        && detail.body.iter().all(|line| {
            line.ends_with(" notices of this kind stand:")
                || line.starts_with("a line of the page “") && line.ends_with("”: it lives on")
        })
}

/// Fixed rows: the sentence is one accepted text, not a space of inputs.
#[test]
fn only_the_accepted_notice_of_a_lost_loro_store_is_counted() {
    use FileSyncKind::Overruled;
    use FileSyncKind::PutBack;
    let long = "A line of the page “Long page” was deleted, but a file still has a copy, so it \
                lives on. Values that the file does not show can be missing.";
    let page = "The page “Long page” was deleted, but a file still has a copy, so it lives on. \
                Values that the file does not show can be missing.";
    let no_file = "A line of the page “Gone” was deleted, but a file still has a copy, so it \
                   lives on. Values that the file does not show can be missing.";
    let two = "2 notices of this kind stand:";
    let lives = "a line of the page “Folder”: it lives on";
    let older = "a line of the page “Folder”: the file brought an older text";
    let files = ["Long page.org", ".holon/kept/Gone.org"].map(String::from);
    let rows: [(FileSyncKind, &str, &[&str], bool); 7] = [
        (Overruled, long, &[], true),
        (Overruled, long, &[two, lives], true),
        (Overruled, long, &[two, lives, "and 1 more"], false),
        (Overruled, long, &[two, lives, older], false),
        (Overruled, page, &[], false),
        (Overruled, no_file, &[], false),
        (PutBack, long, &[], false),
    ];
    for (kind, headline, body, counted) in rows {
        let notice = FileSyncNotice {
            kind,
            detail: ConditionDetail {
                headline: headline.to_string(),
                body: body.iter().map(ToString::to_string).collect(),
            },
            question: None,
        };
        assert_eq!(
            says_that_lines_live_on(&notice, files.iter()),
            counted,
            "{notice:?}"
        );
    }
}

#[test]
fn a_notice_of_a_word_or_a_page_that_came_back_says_that_it_is_back() {
    use FileSyncKind::KeptCopy;
    use FileSyncKind::LinesStay;
    use FileSyncKind::Overruled;
    use FileSyncKind::PutBack;
    let copy = ".holon/kept/L.conflict-1.org".to_string();
    let line = "You deleted a line of the page “Long page”, or words of it, and the text is back.";
    let page = "You deleted the page “Long page”, or words of it, and the text is back.";
    let other = "You deleted the page “My notes”, or words of it, and the text is back.";
    let older = "The file brought an older text of a line of the page “Long page”.";
    let place = "Holon and a file had different places for a headline of the page “Long page”.";
    let lives = "The page “Long page” was deleted, but a file still has a copy, so it lives on.";
    let stays = "1 line of the page “Long page” that a save of its file lacked is back.";
    let kept = "Holon kept a text of “Long page”.";
    // The word: back, its whole line, whether a copy lacks it. Then the page.
    let rows: [(FileSyncKind, &str, &[&str], [bool; 4]); 11] = [
        (PutBack, line, &[], [true, true, true, false]),
        (PutBack, page, &[], [true, true, true, true]),
        (PutBack, other, &[], [false; 4]),
        (Overruled, older, &[], [true, true, true, false]),
        (Overruled, place, &[], [false; 4]),
        (Overruled, lives, &[], [false, false, false, true]),
        (LinesStay, stays, &[], [false, true, false, false]),
        (
            KeptCopy,
            kept,
            &[".holon/kept/L.conflict-1.org"],
            [false, false, true, false],
        ),
        (
            KeptCopy,
            kept,
            &[".holon/kept/L.conflict-2.org"],
            [false; 4],
        ),
        (
            KeptCopy,
            "Holon kept “My notes”.",
            &[".holon/kept/L.conflict-1.org"],
            [false; 4],
        ),
        (
            KeptCopy,
            "Holon kept “Long page”. The page is in Holon again.",
            &[],
            [false, false, false, true],
        ),
    ];
    for (kind, headline, body, told) in rows {
        let notice = FileSyncNotice {
            kind,
            detail: ConditionDetail {
                headline: headline.to_string(),
                body: body.iter().map(|line| line.to_string()).collect(),
            },
            question: None,
        };
        let file = "Long page.org";
        let found = [
            tells_the_word_is_back(&notice, file, false, &[]),
            tells_the_word_is_back(&notice, file, true, &[]),
            tells_the_word_is_back(&notice, file, false, &[&copy]),
            tells_the_page_is_back(&notice, file),
        ];
        assert_eq!(found, told, "{notice:?}");
    }
}

fn tells_of_the_copy(notice: &str, file: &str, copy: &str) -> bool {
    names_the_page(notice, file) && notice.contains(copy)
}

#[test]
fn a_notice_of_a_copy_names_the_page_and_the_whole_path() {
    let copy = ".holon/kept/L.conflict-1.org";
    let rows = [
        ("of “Long page”: .holon/kept/L.conflict-1.org", true),
        ("of Long page.org: .holon/kept/L.conflict-1.org", true),
        ("of “Long page”", false),
        ("of Long page.org", false),
        ("of “Long page”: L.conflict-1.org", false),
        ("of “Long page”: .holon/kept/L.conflict-2.org", false),
        ("of “My notes”: .holon/kept/L.conflict-1.org", false),
        (".holon/kept/L.conflict-1.org", false),
    ];
    for (notice, told) in rows {
        let found = tells_of_the_copy(notice, "Long page.org", copy);
        assert_eq!(found, told, "{notice}");
    }
}

#[test]
fn a_notice_names_a_page_by_its_file_or_its_title() {
    let rows = [
        ("in “Long page” 1 lines stay", "Long page.org", true),
        (
            "Folder/Inner page.org is back",
            "Folder/Inner page.org",
            true,
        ),
        (
            "in “Inner page” 1 lines stay",
            "Folder/Inner page.org",
            true,
        ),
        ("in “My Long page” 1 lines stay", "Long page.org", false),
        ("a Long page was read", "Long page.org", false),
        ("in “My notes” 1 lines stay", "Long page.org", false),
    ];
    for (notice, file, names) in rows {
        assert_eq!(names_the_page(notice, file), names, "{notice}, {file}");
    }
}

#[test]
fn a_notice_is_not_owed_for_the_deleted_page_of_an_older_loro_store() {
    let rows = [
        (Loss::LoroOlder, "My notes.org", true),
        (Loss::LoroOlder, "Long page.org", false),
        (Loss::DatabaseOlder, "My notes.org", false),
        (Loss::LoroDeleted, "My notes.org", false),
    ];
    for (loss, file, untold) in rows {
        assert_eq!(loss.may_come_back_untold(file), untold, "{loss:?}, {file}");
    }
}

impl Loss {
    /// The first write of a page without a record cannot see that the store is
    /// older. "My notes.org" is the page that [`deleted_then`] deletes.
    fn may_come_back_untold(self, file: &str) -> bool {
        matches!(self, Loss::LoroOlder) && file == "My notes.org"
    }

    fn holon_has_the_page(self, loro: bool) -> bool {
        match self {
            Loss::DatabaseOlder | Loss::LoroOlder => true,
            Loss::DatabaseDeleted | Loss::DatabaseBroken | Loss::VaultCopied => loro,
            Loss::LoroDeleted => false,
        }
    }
}

/// The words of a page before the start, and where they may stand after it.
struct Sides<'a> {
    file: &'a [String],
    holon: &'a [String],
    /// `None` when Holon does not know the text of the last sync.
    synced: Option<&'a [String]>,
    pages: &'a [String],
    told_copies: &'a [String],
}

impl Sides<'_> {
    /// Each word of either side stands on a page or in a copy that a notice
    /// names. Only a word that Holon knows as synced may go with an edit of
    /// the file. The file never loses one: records that lack it are no edit.
    fn lost(&self) -> Vec<&String> {
        let taken_out = |word: &String| {
            !self.file.contains(word) && self.synced.is_some_and(|synced| synced.contains(word))
        };
        let stands = |word: &String| self.pages.contains(word) || self.told_copies.contains(word);
        let both: BTreeSet<_> = self.file.iter().chain(self.holon).collect();
        both.into_iter()
            .filter(|word| !stands(word) && !taken_out(word))
            .collect()
    }
}

#[test]
fn a_text_of_either_side_stands_on_a_page_or_in_a_told_copy() {
    type Row = (
        &'static str,
        &'static str,
        Option<&'static str>,
        &'static str,
        &'static str,
        &'static str,
    );
    // The file, Holon, the synced text, the pages after it, the told copies;
    // what is lost.
    let rows: [Row; 10] = [
        ("a new", "a old", Some("a old"), "a new", "", ""),
        ("a new", "a old", None, "a new", "a old", ""),
        ("a new", "a old", None, "a new old", "", ""),
        ("a new", "a old", None, "a old", "a new", ""),
        ("a new", "", None, "a new", "", ""),
        ("a new", "a old", None, "a new", "", "old"),
        ("a new", "a old", Some("a old"), "a old", "", "new"),
        ("a new", "a old typed", Some("a old"), "a new", "", "typed"),
        ("a new", "", Some("a new"), "", "", "a new"),
        ("a new", "a old", None, "", "", "a new old"),
    ];
    for (file, holon, synced, pages, told, lost) in rows {
        let list = |text: &str| -> Vec<String> { words(text).map(str::to_string).collect() };
        let synced = synced.map(list);
        let [file, holon, pages, told_copies] = [file, holon, pages, told].map(list);
        let sides = Sides {
            file: &file,
            holon: &holon,
            synced: synced.as_deref(),
            pages: &pages,
            told_copies: &told_copies,
        };
        let expected = list(lost);
        assert_eq!(
            sides.lost(),
            expected.iter().collect::<Vec<_>>(),
            "file {file:?}, Holon {holon:?}, synced {synced:?}, pages {pages:?}, copies {told_copies:?}"
        );
    }
}

/// A text waits in each slot that the notice names: a word of it stands on no
/// page. Holon has no record of a copied vault, so it cannot know that a person
/// took the word out.
fn each_slot_waits(
    notice: &FileSyncNotice,
    slot_words: impl Fn(&str) -> Option<Vec<String>>,
    on_a_page: impl Fn(&String) -> bool,
) -> bool {
    let waits = |slot: &String| slot_words(slot).is_some_and(|words| !words.iter().all(&on_a_page));
    notice.kind == FileSyncKind::TextWaitsInSlot
        && !notice.detail.body.is_empty()
        && notice.detail.body.iter().all(waits)
}

#[test]
fn a_notice_of_a_waiting_text_is_true_only_with_a_word_on_no_page() {
    use FileSyncKind::KeptCopy;
    use FileSyncKind::TextWaitsInSlot;
    let slots = BTreeMap::from([("old", "long1 long3"), ("same", "long1"), ("empty", "")]);
    let rows: [(FileSyncKind, &[&str], bool); 8] = [
        (TextWaitsInSlot, &["old"], true),
        (TextWaitsInSlot, &["same"], false),
        (TextWaitsInSlot, &["empty"], false),
        (TextWaitsInSlot, &["no such slot"], false),
        (TextWaitsInSlot, &[], false),
        (TextWaitsInSlot, &["old", "old"], true),
        (TextWaitsInSlot, &["old", "same"], false),
        (KeptCopy, &["old"], false),
    ];
    for (kind, body, waits) in rows {
        let notice = FileSyncNotice {
            kind,
            detail: ConditionDetail {
                headline: String::new(),
                body: body.iter().map(|slot| slot.to_string()).collect(),
            },
            question: None,
        };
        let slot_words = |slot: &str| Some(words(slots.get(slot)?).map(str::to_string).collect());
        assert_eq!(
            each_slot_waits(&notice, slot_words, |word| word == "long1"),
            waits,
            "{kind:?} {body:?}"
        );
    }
}

impl Vault {
    /// [`each_slot_waits`], with the slots of this vault.
    pub(super) fn says_a_true_wait(
        &self,
        notice: &FileSyncNotice,
        on_a_page: impl Fn(&String) -> bool,
    ) -> bool {
        each_slot_waits(notice, |slot| self.slot_words(slot), on_a_page)
    }

    /// `None`: the notice names no file that can be read.
    fn slot_words(&self, slot: &str) -> Option<Vec<String>> {
        let text = std::fs::read_to_string(self.app.org_root().join(slot));
        Some(typed(&text.ok()?))
    }

    pub(super) async fn keep_copy(&mut self, before: Files) -> Result<Files> {
        self.stop().await?;
        let kept = self.app.temp_path().join(COPY);
        std::fs::create_dir(&kept)?;
        for file in database_files(self.app.temp_path())? {
            copy(&file, &kept)?;
        }
        if self.app.loro_enabled() {
            copy(&self.app.org_root().join(LORO), &kept)?;
        }
        let page = self.app.org_root().join(&self.pages[1 + LONG_PAGE].file);
        copy(&page, &kept)?;
        self.older = (before.iter())
            .filter(|(name, _)| !name.starts_with(KEPT))
            .map(|(_, file)| typed(&file.text))
            .collect();
        self.app.start_app(true).await?;
        Ok(before)
    }

    fn change_records(&mut self, loss: Loss) -> Result<()> {
        let dir = self.app.temp_path().to_path_buf();
        let loro = self.app.org_root().join(LORO);
        match loss {
            Loss::DatabaseDeleted => delete_database(&dir)?,
            Loss::DatabaseOlder => {
                delete_database(&dir)?;
                for file in database_files(&dir.join(COPY))? {
                    copy(&file, &dir)?;
                }
            }
            Loss::DatabaseBroken => std::fs::write(dir.join(DATABASE), "broken ".repeat(9000))?,
            Loss::LoroDeleted => std::fs::remove_dir_all(loro)?,
            Loss::LoroOlder => {
                std::fs::remove_dir_all(&loro)?;
                copy(&dir.join(COPY).join(LORO), self.app.org_root())?;
            }
            Loss::VaultCopied => {
                let mut app = TestEnvironment::new_on_disk(self.app.runtime.clone())?;
                app.boot_clock = self.clock.clone();
                app.set_enable_loro(self.app.loro_enabled());
                copy(self.app.org_root(), app.temp_path())?;
                self.app = app;
            }
        }
        Ok(())
    }

    /// The words of the last sync that the records name, when its text is
    /// found. An older database has only its hash, so the text must stand in a
    /// slot.
    fn synced_words(&self, loss: Loss, before: &Files) -> Result<Option<Vec<String>>> {
        let page = &self.pages[1 + LONG_PAGE].file;
        Ok(match loss {
            Loss::LoroDeleted | Loss::LoroOlder => Some(typed(&before[page].text)),
            Loss::DatabaseOlder => {
                let older = std::fs::read(self.app.temp_path().join(COPY).join(page))?;
                let mut found = false;
                for slot in std::fs::read_dir(self.app.org_root().join(SLOTS))? {
                    found |= std::fs::read(slot?.path())? == older;
                }
                found.then(|| typed(&String::from_utf8(older).expect("the page is text")))
            }
            Loss::DatabaseDeleted | Loss::DatabaseBroken | Loss::VaultCopied => None,
        })
    }

    /// One line of the long page has another word, one is new and one is gone,
    /// and the word that Holon typed is gone. Returns the words that are no
    /// longer there.
    fn change_outside(&mut self) -> Result<[String; 3]> {
        let file = self.pages[1 + LONG_PAGE].file.clone();
        let path = self.app.org_root().join(&file);
        let [other, new] = [(); 2].map(|()| self.word());
        let text = std::fs::read_to_string(&path)?;
        let (text, taken_out) = cut(&text, 4);
        self.taken_out = typed(&taken_out);
        assert_eq!(self.taken_out, ["long4"]);
        let without = text.replacen(" word1", "", 1);
        assert_ne!(text, without);
        let changed = without.replacen("long3 ", &format!("{other} "), 1);
        assert_ne!(without, changed);
        std::fs::write(&path, format!("{changed}** {new} new\n"))?;
        self.contested = Some(file);
        Ok(["long3", "long4", "word1"].map(str::to_string))
    }

    /// The words of the changed page are judged by [`Sides::lost`]. A line that
    /// came back and each kept copy are told.
    async fn judge_contested(
        &mut self,
        loss: Loss,
        (saved, old, synced): (&Files, &[String; 3], Option<&[String]>),
        now: &Files,
        after: &str,
    ) -> Result<()> {
        let page = self.contested.clone().expect("a changed page");
        let in_file = typed(&now[&page].text);
        let copies: BTreeMap<_, _> = (now.iter())
            .filter(|(name, _)| name.starts_with(KEPT))
            .map(|(name, file)| (name, typed(&file.text)))
            .collect();
        let bus = self.app.injector().expect("Holon runs");
        let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
        let of_the_page: Vec<_> = (bus.current().iter())
            .map(|condition| format!("{condition:?}"))
            .filter(|notice| names_the_page(notice, &page))
            .collect();

        let mut faults = Vec::new();
        let is_told = |copy: &str| {
            let mut notices = of_the_page.iter();
            notices.any(|notice| tells_of_the_copy(notice, &page, copy))
        };
        let told_copies: Vec<_> = (copies.iter())
            .filter(|(name, _)| is_told(name))
            .flat_map(|(_, words)| words.clone())
            .collect();
        let pages: Vec<_> = (now.iter())
            .filter(|(name, _)| !name.starts_with(KEPT))
            .flat_map(|(_, file)| typed(&file.text))
            .collect();
        let in_the_file = typed(&saved[&page].text);
        let has_page = loss.holon_has_the_page(self.app.loro_enabled());
        // Without Loro the page of an older database has no word typed later.
        let store_is_older = matches!(loss, Loss::DatabaseOlder) && !self.app.loro_enabled();
        let holon: Vec<_> = (old.iter())
            .filter(|word| has_page && !(store_is_older && *word == "word1"))
            .cloned()
            .collect();
        let sides = Sides {
            file: &in_the_file,
            holon: &holon,
            synced,
            pages: &pages,
            told_copies: &told_copies,
        };
        faults.extend((sides.lost().iter()).map(|word| format!("TEXT LOST: {word}")));
        for word in old {
            // Holon typed it after the sync that it knows, so it may just stay.
            let typed_later = synced.is_some_and(|synced| !synced.contains(word));
            let without: Vec<_> = (copies.iter())
                .filter(|(_, words)| !words.contains(word))
                .map(|(name, _)| *name)
                .collect();
            let in_a_line = self.taken_out.contains(word);
            let told = bus.current().iter().any(|condition| {
                matches!(&condition.reason, ConditionKind::FileSync(notice)
                    if tells_the_word_is_back(notice, &page, in_a_line, &without))
            });
            if in_file.contains(word) && !told && !typed_later {
                faults.push(format!("CAME BACK, NOT TOLD: {word}"));
            }
        }
        for name in copies.keys() {
            if !is_told(name) {
                faults.push(format!("NO NOTICE names the page and the copy {name:?}"));
            }
        }
        self.broken.extend(
            faults
                .iter()
                .map(|f| format!("{f} of {page:?} after {after}")),
        );
        self.pages[1 + LONG_PAGE].words = in_file;
        Ok(())
    }

    pub(super) async fn lose(
        &mut self,
        loss: Loss,
        changed_outside: bool,
        before: Files,
    ) -> Result<Files> {
        let after = format!("{loss:?}, changed outside: {changed_outside}");
        self.stop().await?;
        self.same_files(&before, &self.files()?, &format!("the stop before {after}"));
        let old = changed_outside.then(|| self.change_outside()).transpose()?;
        let saved = self.files()?;
        self.change_records(loss)?;
        let synced = match &old {
            Some(_) => self.synced_words(loss, &before)?,
            None => None,
        };
        // Older records may bring back a page that the user deleted later.
        let deleted = std::mem::take(&mut self.gone);
        if let Loss::DatabaseOlder | Loss::LoroOlder = loss {
            self.may_be_kept.append(&mut self.older);
        }
        self.database_broke = matches!(loss, Loss::DatabaseBroken);
        self.copied_and_changed = matches!(loss, Loss::VaultCopied) && changed_outside;
        self.loro_lost = matches!(loss, Loss::LoroDeleted | Loss::LoroOlder);
        self.app.start_app(true).await?;
        if let Loss::DatabaseBroken = loss {
            let aside = database_files(self.app.temp_path())?;
            let aside = |word: &str| aside.iter().any(|f| f.to_string_lossy().contains(word));
            anyhow::ensure!(aside(".unusable-"), "the broken database is still in use");
        }
        let files = self.rest(&after).await?;
        let judged =
            |name: &String| before.contains_key(name) && self.contested.as_ref() != Some(name);
        let [mut was, mut known] = [before.clone(), files.clone()];
        was.retain(|name, _| judged(name));
        known.retain(|name, _| judged(name));
        self.same_files(&was, &known, &after);
        if let Some(old) = &old {
            self.judge_contested(loss, (&saved, old, synced.as_deref()), &files, &after)
                .await?;
        }

        let [_, in_store] = self.held().await?;
        let in_files: BTreeSet<_> = (files.iter())
            .filter(|(name, _)| !name.starts_with(KEPT))
            .flat_map(|(_, file)| typed(&file.text))
            .collect();
        let missing: Vec<_> = in_files.difference(&in_store).collect();
        if !missing.is_empty() {
            let fault = format!("IN A FILE, NOT IN HOLON: {missing:?} after {after}");
            self.broken.push(fault);
        }
        let new: Vec<_> = files.keys().filter(|f| !before.contains_key(*f)).collect();
        for name in new.iter().filter(|name| !name.starts_with(KEPT)) {
            let bus = self.app.injector().expect("Holon runs");
            let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
            let told = |condition: &holon_conditions::Condition| {
                matches!(&condition.reason, ConditionKind::FileSync(notice)
                    if tells_the_page_is_back(notice, name))
            };
            if bus.current().iter().any(told) {
                continue;
            }
            if loss.may_come_back_untold(name) {
                println!("[excused] CAME BACK, NOT TOLD: the page {name:?} after {after}");
            } else {
                let fault = format!("CAME BACK, NOT TOLD: the page {name:?} after {after}");
                self.broken.push(fault);
            }
        }
        for word in &deleted {
            let there = [&in_files, &in_store].map(|side| side.contains(word));
            if there == [false, true] {
                let fault = format!("DELETED {word} IS IN HOLON, IN NO FILE after {after}");
                self.broken.push(fault);
            }
        }
        Ok(files)
    }
}

fn case(before: &[(Act, Side)], loss: Loss, changed_outside: bool) -> Vec<Case> {
    let step = |&(act, side): &(Act, Side)| Step {
        act,
        side,
        then_restart: false,
    };
    let mut steps: Vec<_> = before.iter().map(step).collect();
    steps.push(Step {
        act: Act::Lose {
            loss,
            changed_outside,
        },
        side: Side::Closed,
        then_restart: true,
    });
    let vault = match loss {
        Loss::LoroDeleted => Start::FewPages,
        _ => Start::New(12),
    };
    vec![Case { vault, steps }]
}

fn typed_then(loss: Loss) -> Vec<Case> {
    case(&[(Act::Type(1, 1), Side::Outside)], loss, false)
}

/// A page more, that the older copy does not have.
fn made_then(loss: Loss) -> Vec<Case> {
    let edits = [
        (Act::KeepCopy, Side::Closed),
        (Act::Type(1, 1), Side::Holon),
        (Act::MakePage, Side::Holon),
    ];
    case(&edits, loss, false)
}

/// A page less than in the older copy.
fn deleted_then(loss: Loss) -> Vec<Case> {
    let edits = [
        (Act::KeepCopy, Side::Closed),
        (Act::Type(1, 1), Side::Outside),
        (Act::DeletePage(2), Side::Holon),
    ];
    case(&edits, loss, false)
}

/// The page in which the user typed after the copy is changed outside too.
fn changed_then(loss: Loss) -> Vec<Case> {
    let edits = [
        (Act::KeepCopy, Side::Closed),
        (Act::Type(LONG_PAGE, 1), Side::Holon),
    ];
    case(&edits, loss, true)
}

/// Fixed cases: each loss once, after the edits that it can take back.
macro_rules! lost {
    ($($name:ident: $loro:literal, $case:expr;)*) => {
        $(#[test] fn $name() { check($loro, $case); })*
    };
}

lost! {
    row_7_database_deleted_loro: true, typed_then(Loss::DatabaseDeleted);
    row_7_database_deleted_store: false, typed_then(Loss::DatabaseDeleted);
    row_7_database_older_page_made_loro: true, made_then(Loss::DatabaseOlder);
    row_7_database_older_page_made_store: false, made_then(Loss::DatabaseOlder);
    row_7_database_older_page_deleted_loro: true, deleted_then(Loss::DatabaseOlder);
    row_7_database_older_page_deleted_store: false, deleted_then(Loss::DatabaseOlder);
    row_7_loro_deleted: true, typed_then(Loss::LoroDeleted);
    row_7_loro_older_page_made: true, made_then(Loss::LoroOlder);
    row_7_loro_older_page_deleted: true, deleted_then(Loss::LoroOlder);
    row_7_vault_copied_loro: true, typed_then(Loss::VaultCopied);
    row_7_vault_copied_store: false, typed_then(Loss::VaultCopied);
    row_7_changed_database_older_loro: true, changed_then(Loss::DatabaseOlder);
    row_7_changed_database_older_store: false, changed_then(Loss::DatabaseOlder);
    row_7_changed_loro_older: true, changed_then(Loss::LoroOlder);
    row_7_changed_vault_copied_loro: true, changed_then(Loss::VaultCopied);
    row_7_changed_vault_copied_store: false, changed_then(Loss::VaultCopied);
    row_7_database_broken_loro: true, typed_then(Loss::DatabaseBroken);
    row_7_database_broken_store: false, typed_then(Loss::DatabaseBroken);
}

/// Known red: a line that the user deleted in the file stays visible in Holon
/// until the start after the next one.
#[test]
#[ignore = "known red: Take a line out of Holon at the next start when it was deleted in its file and the sync data is lost"]
fn row_7_changed_loro_deleted() {
    check(true, changed_then(Loss::LoroDeleted));
}
