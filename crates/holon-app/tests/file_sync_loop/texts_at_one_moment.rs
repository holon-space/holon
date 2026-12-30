//! Two texts of one page at one moment, with the real stores: a change in Holon
//! that the file has not yet, and a save outside. Each case names the card of
//! an old fault, checks that its moment came, and judges the store, the file,
//! the kept copies and the notices.

use super::a_shared_page_loses_its_file::Act;
use super::a_shared_page_loses_its_file::Case as Shared;
use super::a_shared_page_loses_its_file::FOLDER;
use super::a_shared_page_loses_its_file::Goes;
use super::a_shared_page_loses_its_file::QUIET;
use super::a_shared_page_loses_its_file::files_come_back;
use super::a_shared_page_loses_its_file::files_go;
use super::a_shared_page_loses_its_file::share;
use super::a_shared_page_loses_its_file::shared_pages;
use super::page_and_file_both_go::until;
use super::*;

const KINDS: [StoreKind; 2] = [StoreKind::Sql, StoreKind::Loro];

/// Each typed text of the store: content and properties of every row.
async fn store_text(w: &World) -> String {
    let sql = "SELECT content, properties FROM block WHERE id LIKE 'block:%'";
    let rows = w.db.query_positional(sql, Vec::new()).await;
    let rows = rows.expect("read the store");
    rows.iter().map(|row| format!("{row:?}\n")).collect()
}

fn times(text: &str, word: &str) -> usize {
    text.matches(word).count()
}

/// The texts of the kept copies whose notice also names `page`.
fn told_copies_of(w: &World, page: &str) -> Vec<String> {
    let told = w.app.told.current();
    let named = |name: &str| {
        told.iter().any(|c| match &c.reason {
            ConditionKind::FileSync(n) if n.kind == FileSyncKind::KeptCopy => {
                let text = format!("{} {:?}", c.subject, n.detail);
                text.contains(name) && text.contains(page)
            }
            _ => false,
        })
    };
    let copies = kept_files(w).into_iter().filter(|copy| {
        let name = copy.file_name().and_then(|n| n.to_str());
        named(name.expect("a name"))
    });
    copies
        .map(|copy| std::fs::read_to_string(copy).expect("read"))
        .collect()
}

fn notices(w: &World) -> String {
    format!("{:?}", w.app.told.current())
}

/// Polls `judge` at each rest until it stays green for `QUIET`: a rest knows
/// only what Holon has heard, so a later write could still change the end.
async fn ends(w: &World, what: &str, judge: impl AsyncFn(&World) -> Result<(), String>) {
    let end = Instant::now() + ARRIVES;
    let mut last = Err("never at rest".to_string());
    let mut green_since = None;
    while Instant::now() < end {
        if w.app.handle.wait_at_rest().now_or_never_ok() {
            last = judge(w).await;
            if last.is_err() && green_since.take().is_some() {
                eprintln!("GREEN WENT {what}: {last:?}");
            }
            if last.is_ok() && green_since.get_or_insert_with(Instant::now).elapsed() >= QUIET {
                eprintln!("GREEN {what}");
                return;
            }
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    let why = last.err();
    let why = why.unwrap_or("right, but not for long enough".into());
    panic!("RED {what}: {why}\nnotices {}", notices(w));
}

/// The page is in the store with these texts, Holon is at rest and tells
/// nothing. `World::arrives` compares only headlines.
async fn taken_in(w: &World, what: &str, texts: &[&str]) {
    let end = Instant::now() + ARRIVES;
    loop {
        let store = store_text(w).await;
        let all = texts.iter().all(|t| store.contains(t));
        if all && w.app.told.current().is_empty() && w.app.handle.wait_at_rest().now_or_never_ok() {
            return;
        }
        assert!(
            Instant::now() < end,
            "{what}: the page never came to the store: {store}\nnotices {}",
            notices(w)
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

async fn set(w: &World, id: &EntityUri, field: &str, value: &str) {
    let params = [
        ("id", id.to_string()),
        ("field", field.into()),
        ("value", value.into()),
    ];
    let params = params.map(|(k, v)| (k.into(), Value::from(v)));
    w.write("set_field", StorageEntity::from(params)).await;
    w.stored.settled().await.expect("the edit is in the store");
}

async fn page_row(w: &World) -> Row {
    let rows = w.rows().await;
    rows.into_iter().find(|r| r.is_page).expect("the page")
}

async fn line_row(w: &World, text: &str) -> Row {
    let rows = w.rows().await;
    let row = rows.into_iter().find(|r| r.text.contains(text));
    row.unwrap_or_else(|| panic!("no line with {text}"))
}

/// A page head with each field that #1924 names.
const HEAD: &str = ":PROPERTIES:\n:p: propold\n:q: secondold\n:END:\n\
#+TITLE: titleold\n\
topold1\ntopold2\n\n* one two three\n";

#[derive(Clone, Copy, Debug)]
enum Field {
    Title,
    Property,
    Top,
    Line,
}

impl Field {
    /// The word that this side writes into the field.
    fn word(self, side: &str) -> String {
        let field = format!("{self:?}").to_lowercase();
        format!("{field}{side}")
    }

    /// The file after a person wrote `word` into this field.
    fn in_file(self, text: &str, word: &str) -> String {
        let (old, new) = match self {
            Field::Title => ("titleold", word.to_string()),
            Field::Property => ("propold", word.to_string()),
            Field::Top => ("topold2", word.to_string()),
            Field::Line => ("one two three", format!("one two three {word}")),
        };
        assert!(text.contains(old), "{old} is not in\n{text}");
        text.replacen(old, &new, 1)
    }

    async fn in_holon(self, w: &World, word: &str) {
        let page = page_row(w).await;
        match self {
            Field::Title => set(w, &page.id, "title", word).await,
            // The page drawer is one field, a JSON map, as in the core world.
            Field::Property => {
                let drawer = format!(r#"{{"p":"{word}","q":"secondold"}}"#);
                set(w, &page.id, "_file_properties", &drawer).await
            }
            Field::Top => {
                // The top text is the content of the page row.
                assert!(
                    page.text.contains("topold1"),
                    "no top text in {:?}",
                    page.text
                );
                set(
                    w,
                    &page.id,
                    "content",
                    &page.text.replacen("topold1", word, 1),
                )
                .await
            }
            Field::Line => {
                let line = line_row(w, "one two three").await;
                w.type_word(&line, word).await;
                w.stored.settled().await.expect("the edit is in the store");
            }
        }
    }
}

/// #1924: Holon changes `holon`, the change is in the store, Holon wants to
/// write it and its write is held; then a person saves `outside`.
async fn head_at_one_moment(kind: StoreKind, holon: Field, outside: Field, copy: bool) {
    let what = format!("1924 {kind:?}: {holon:?} in Holon, {outside:?} outside");
    let mut w = World::new(kind).await;
    let path = w.file("P");
    std::fs::write(&path, HEAD).expect("write");
    taken_in(
        &w,
        &what,
        &["one two three", "titleold", "propold", "topold1"],
    )
    .await;
    let (holons, files) = (holon.word("holon"), outside.word("file"));
    let saves = w.stored.saves.clone();
    let hold = saves.hold.lock().await;
    let asked = saves.asked.load(Ordering::SeqCst);
    holon.in_holon(&w, &holons).await;
    until(&w, "Holon wants to write", || {
        saves.asked.load(Ordering::SeqCst) > asked
    })
    .await;
    let text = std::fs::read_to_string(&path).expect("read");
    let in_store = times(&store_text(&w).await, &holons) > 0;
    assert!(
        in_store && !text.contains(&holons),
        "MOMENT NOT REACHED {what}: in the store {in_store}, file {text}"
    );
    eprintln!("REACHED {what}");
    std::fs::write(&path, outside.in_file(&text, &files)).expect("save");
    drop(hold);
    // The notice names the page by its title, old or new, in quotes.
    let titles = ["P", holons.as_str(), files.as_str()].map(|t| format!("“{t}”"));
    ends(&w, &what, async |w| {
        let (store, file) = (
            store_text(w).await,
            std::fs::read_to_string(&path).expect("read"),
        );
        if times(&store, &holons) == 0 || times(&file, &holons) != 1 {
            return Err(format!("Holon's {holons} does not stand: file {file}"));
        }
        let copies = Vec::from_iter(titles.iter().flat_map(|t| told_copies_of(w, t)));
        let held = copies.iter().any(|c| c.contains(&files));
        match copy {
            true if held => Ok(()),
            true => Err(format!(
                "no copy told for one of {titles:?} holds {files}: {copies:?}"
            )),
            false if !kept_files(w).is_empty() => Err("a copy came".into()),
            false if times(&store, &files) == 0 || times(&file, &files) != 1 => {
                Err(format!("{files} does not stand: file {file}"))
            }
            false => Ok(()),
        }
    })
    .await;
    w.stop().await.expect("a stop");
}

fn heads(kind: StoreKind) {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for (holon, outside, copy) in [
        (Field::Title, Field::Title, true),
        (Field::Title, Field::Line, false),
        (Field::Property, Field::Property, true),
        (Field::Property, Field::Line, false),
        (Field::Property, Field::Title, false),
        // BOTHTOPTEXTS1987: both top texts stand after the merge.
        (Field::Top, Field::Top, false),
        (Field::Top, Field::Line, false),
        (Field::Title, Field::Top, false),
    ] {
        rt.block_on(head_at_one_moment(kind, holon, outside, copy));
    }
}

#[test]
fn texts_at_one_moment_a_field_of_the_page_head_on_both_sides_sql() {
    heads(StoreKind::Sql);
}

#[test]
fn texts_at_one_moment_a_field_of_the_page_head_on_both_sides_loro() {
    heads(StoreKind::Loro);
}

/// #2213: the file is refused (it is emptied), Holon
/// moves its first note to another page, and the person corrects the file and
/// gives the note a new title.
async fn refused_then_moved(kind: StoreKind) {
    let what = format!("2213 {kind:?}");
    let mut w = World::new(kind).await;
    let (p, q) = (w.file("P"), w.file("Q"));
    std::fs::write(&p, "* noteone\n* notetwo\n").expect("write");
    std::fs::write(&q, "* other\n").expect("write");
    w.expected = w.on_disk();
    w.arrives().await.expect("the pages are in the store");
    let with_ids = || {
        let text = std::fs::read_to_string(&p).expect("read");
        text.lines().filter(|l| l.starts_with(":ID:")).count() == 2
    };
    until(&w, "the ids are in the file", with_ids).await;
    let text = std::fs::read_to_string(&p).expect("read");
    std::fs::write(&p, "").expect("empty the file");
    until(&w, "the refusal is told", || w.tells(FileSyncKind::Refused)).await;
    eprintln!("REACHED {what}: told {}", notices(&w));
    let (note, other) = (line_row(&w, "noteone").await, line_row(&w, "other").await);
    w.place(&note, &other.parent, Some(&other)).await;
    w.stored.settled().await.expect("the move is in the store");
    std::fs::write(&p, text.replace("noteone", "notenew")).expect("save");
    ends(&w, &what, async |w| {
        let store = store_text(w).await;
        let files = [&p, &q]
            .map(|f| std::fs::read_to_string(f).expect("read"))
            .concat();
        let in_copy = kept(w).iter().any(|c| c.contains("notenew"));
        let copy_named = !told_copies_of(w, "P").is_empty() || !told_copies_of(w, "Q").is_empty();
        let new = times(&store, "notenew") > 0 && times(&files, "notenew") == 1;
        match (new || (in_copy && copy_named), times(&files, "notetwo")) {
            (true, 1) if !w.tells(FileSyncKind::Refused) => Ok(()),
            (true, 1) => Err("the refusal stays".into()),
            (_, two) => Err(format!(
                "notenew kept {new}, in a told copy {in_copy}; notetwo {two}x"
            )),
        }
    })
    .await;
    eprintln!("CORRECTED {what}: told {}", notices(&w));
    w.stop().await.expect("a stop");
}

#[test]
fn texts_at_one_moment_a_refused_file_is_corrected_after_a_move() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for kind in KINDS {
        rt.block_on(refused_then_moved(kind));
    }
}

/// #2450: a program writes the page whole six times, nobody edits it in Holon.
/// Each save stands, no copy comes; with a blank at the end of a line, the
/// cause that the old lane proved, and with a drawer below a line.
async fn whole_saves(kind: StoreKind, blank: bool, drawer: bool) -> usize {
    let what = format!("2450 {kind:?}, blank {blank}, drawer {drawer}");
    let mut w = World::new(kind).await;
    let path = w.file("P");
    let page = |n: usize| {
        let end = if blank { " " } else { "" };
        let props = if drawer {
            format!(":PROPERTIES:\n:k: v{n}\n:END:\n")
        } else {
            String::new()
        };
        format!("* save{n} line{end}\n{props}text of save{n}\n* second\n")
    };
    std::fs::write(&path, page(0)).expect("write");
    taken_in(&w, &what, &["save0 line", "text of save0"]).await;
    let mut reached = 0;
    for n in 1..=6 {
        std::fs::write(&path, page(n)).expect("save");
        if n % 2 == 0 {
            // A save while Holon takes the last one in.
            let saves = w.stored.saves.clone();
            let asked = saves.asked.load(Ordering::SeqCst);
            let end = Instant::now() + SHORT;
            while saves.asked.load(Ordering::SeqCst) == asked && Instant::now() < end {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
            reached += usize::from(saves.asked.load(Ordering::SeqCst) > asked);
        }
    }
    eprintln!("REACHED {what}: {reached} of 3 saves came while Holon wrote");
    ends(&w, &what, async |w| {
        let (store, file) = (
            store_text(w).await,
            std::fs::read_to_string(&path).expect("read"),
        );
        if !kept_files(w).is_empty() || w.tells(FileSyncKind::KeptCopy) {
            return Err(format!("a copy came: {:?}", kept(w)));
        }
        // Holon adds its ids and drawers: each line of save 6 stands, and no
        // word of an older save.
        let last = page(6);
        let missing = Vec::from_iter(last.lines().filter(|l| !file.lines().any(|f| f == *l)));
        let older = Vec::from_iter((0..6).filter(|n| {
            file.contains(&format!("save{n}")) || file.contains(&format!(":k: v{n}\n"))
        }));
        match (times(&store, "save6"), missing.is_empty() && older.is_empty()) {
            (1.., true) => Ok(()),
            (n, _) => Err(format!(
                "save6 {n}x in the store, lines of save 6 missing {missing:?}, older saves {older:?}: {file:?}"
            )),
        }
    })
    .await;
    w.stop().await.expect("a stop");
    reached
}

#[test]
fn texts_at_one_moment_a_program_writes_the_page_whole_again_and_again() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for kind in KINDS {
        let mut reached = 0;
        for (blank, drawer) in [(false, false), (true, false), (false, true), (true, true)] {
            reached += rt.block_on(whole_saves(kind, blank, drawer));
        }
        assert!(reached > 0, "{kind:?}: no save came while Holon wrote");
    }
}

/// #2450: the store has no blank at the end of a headline. Holon writes the
/// file for a word in another line, and each blank of the file stays.
async fn blank_beside_a_word(kind: StoreKind) {
    let what = format!("2450 {kind:?}, a word of Holon beside an end blank");
    let mut w = World::new(kind).await;
    let path = w.file("P");
    std::fs::write(&path, "* first line \ntext below \n* second\n").expect("write");
    taken_in(&w, &what, &["first line", "text below", "second"]).await;
    let second = line_row(&w, "second").await;
    w.type_word(&second, "holonword").await;
    ends(&w, &what, async |w| {
        let file = std::fs::read_to_string(&path).expect("read");
        if !file.contains("second holonword") {
            return Err(format!("Holon's word is not in the file: {file:?}"));
        }
        let blanks = ["* first line ", "text below "].map(|l| file.lines().any(|f| f == l));
        match blanks == [true, true] && kept_files(w).is_empty() {
            true => Ok(()),
            false => Err(format!("the blanks stand {blanks:?}: {file:?}")),
        }
    })
    .await;
    w.stop().await.expect("a stop");
}

#[test]
fn texts_at_one_moment_an_end_blank_stays_beside_a_word_of_holon_sql() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(blank_beside_a_word(StoreKind::Sql));
}

#[test]
fn texts_at_one_moment_an_end_blank_stays_beside_a_word_of_holon_loro() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    rt.block_on(blank_beside_a_word(StoreKind::Loro));
}

/// #2267: a person saves a word into a line while Holon turns this line into
/// a page; the write of Holon is held, so the save comes between the turn in
/// the store and its files.
async fn word_while_line_becomes_page(kind: StoreKind) {
    let what = format!("2267 {kind:?}");
    let mut w = World::new(kind).await;
    let path = w.file("P");
    std::fs::write(&path, "* turned\n** below\n* stays\n").expect("write");
    w.expected = w.on_disk();
    w.arrives().await.expect("the page is in the store");
    let saves = w.stored.saves.clone();
    let hold = saves.hold.lock().await;
    let asked = saves.asked.load(Ordering::SeqCst);
    let line = line_row(&w, "turned").await;
    // The mark makes the line a page, as the slash menu does.
    let id = ("id".into(), line.id.to_string().into());
    let tag = ("tag".into(), "Page".to_string().into());
    w.write("add_tag", StorageEntity::from([id, tag])).await;
    w.stored.settled().await.expect("the turn is in the store");
    until(&w, "Holon wants to write", || {
        saves.asked.load(Ordering::SeqCst) > asked
    })
    .await;
    let text = std::fs::read_to_string(&path).expect("read");
    assert!(
        text.contains("* turned\n"),
        "MOMENT NOT REACHED {what}: {text}"
    );
    eprintln!("REACHED {what}");
    std::fs::write(&path, text.replacen("* turned", "* turned wordtyped", 1)).expect("save");
    drop(hold);
    ends(&w, &what, async |w| {
        let store = store_text(w).await;
        let pages: Vec<PathBuf> = files_below(&w.root())
            .into_iter()
            .filter(|f| !f.starts_with(w.root().join(".holon")))
            .collect();
        let names = format!("{pages:?}");
        let files: String = pages
            .iter()
            .filter_map(|f| std::fs::read_to_string(f).ok())
            .collect();
        let copies = kept(w);
        let copied =
            copies.iter().any(|c| c.contains("wordtyped")) && w.tells(FileSyncKind::KeptCopy);
        let in_store = times(&store, "wordtyped") > 0;
        // The line became a page: its text is the title, and the title names the file.
        let titled = in_store && times(&names, "wordtyped") > 0;
        match (in_store && times(&files, "wordtyped") == 1, copied, titled) {
            (true, _, _) | (_, true, _) | (_, _, true) => Ok(()),
            _ => Err(format!(
                "wordtyped is lost:\nstore {store}\nfile names {names}\nfiles {files}\nkept copies {copies:?}"
            )),
        }
    })
    .await;
    w.stop().await.expect("a stop");
}

#[test]
fn texts_at_one_moment_a_word_while_its_line_becomes_a_page() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for kind in KINDS {
        rt.block_on(word_while_line_becomes_page(kind));
    }
}

/// #2408: a shared page gets a word in Holon (sent to the other device or not),
/// its file goes, this device leaves the share (with or without a restart), and
/// the file comes back: with the same text, or with another word that is on
/// disk before Holon reads it. Only the end is judged, since Holon may keep a
/// page whose change no file had: each old line and the word of the file stand
/// once in the store and in the file; Holon's word stands or is in a told
/// copy; a sent one stays on the other device.
async fn shared_file_back(sent: bool, restart: bool, other_word: bool) {
    let what = format!("2408 sent {sent}, restart {restart}, other word {other_word}");
    let case = Shared {
        own: true,
        act: Act::Deleted,
        goes: Goes::Top,
        below: 0,
        folder: false,
        ..FOLDER
    };
    let (mut loses, keeps, share_id) = share(&case).await;
    let pages = shared_pages(&case);
    let first = pages[0].1[0].clone();
    let row = line_row(&loses.world, &first).await;
    loses.world.type_word(&row, "holonword").await;
    loses
        .world
        .stored
        .settled()
        .await
        .expect("the edit is in the store");
    if sent {
        loses.send(&share_id).await;
    }
    let mut gone = files_go(&loses, &case, &["Top".to_string()]);
    loses.at_rest(QUIET).await;
    let w = &loses.world;
    let rows = Vec::from_iter(w.rows().await.into_iter().map(|r| r.text));
    eprintln!(
        "REACHED {what}: the file went, at rest: rows {rows:?}\nfiles {:?}\nnotices {}",
        files_text(w),
        notices(w)
    );
    if restart {
        loses.restart().await;
    }
    if other_word {
        let (_, text) = &mut gone[0];
        let old = pages[0].1.last().expect("a line").clone();
        *text = text.replacen(&old, &format!("{old} fileword"), 1);
    }
    files_come_back(&loses, Act::Deleted, &gone);
    let mut wanted = pages[0].1.clone();
    if other_word {
        wanted.push("fileword".into());
    }
    let w = &loses.world;
    ends(w, &what, async |w| {
        let store = store_text(w).await;
        let files = loses.files_of("Top").concat().join("\n");
        let wrong = Vec::from_iter(
            wanted
                .iter()
                .filter(|t| times(&store, t) != 1 || times(&files, t) != 1),
        );
        match wrong.is_empty() {
            true => Ok(()),
            false => Err(format!(
                "not once on both sides: {wrong:?}; store {store}\nfiles {:?}",
                files_text(w)
            )),
        }
    })
    .await;
    // The old lines can stand on both sides before Holon writes its word.
    ends(w, &what, async |w| {
        let (store, files) = (store_text(w).await, files_text(w));
        let [in_store, in_files] = [&store, &files].map(|t| times(t, "holonword"));
        let told = w.tells(FileSyncKind::KeptCopy);
        let copied = told && kept(w).iter().any(|c| c.contains("holonword"));
        match (in_store, in_files) == (1, 1) || copied {
            true => Ok(()),
            false => Err(format!(
                "Holon's word {in_store}x in the store, {in_files}x in the files, no told copy"
            )),
        }
    })
    .await;
    loses.send(&share_id).await;
    keeps.at_rest(QUIET).await;
    let there = store_text(&keeps.world).await;
    let holons = times(&there, "holonword");
    eprintln!("HOLONWORD {what}: {holons} on the other device");
    assert!(
        !sent || holons == 1,
        "{what}: the sent word of Holon is lost"
    );
    loses.close().await;
    keeps.close().await;
}

/// The texts of the page files, without Holon's own folder.
fn files_text(w: &World) -> String {
    let pages = files_below(&w.root()).into_iter();
    let pages = pages.filter(|f| !f.starts_with(w.root().join(".holon")));
    pages
        .map(|f| std::fs::read_to_string(f).expect("read a page file"))
        .collect()
}

#[test]
fn texts_at_one_moment_a_shared_file_goes_and_comes_back() {
    let rt = tokio::runtime::Runtime::new().expect("a runtime");
    for sent in [false, true] {
        for restart in [false, true] {
            for other_word in [false, true] {
                rt.block_on(shared_file_back(sent, restart, other_word));
            }
        }
    }
}
