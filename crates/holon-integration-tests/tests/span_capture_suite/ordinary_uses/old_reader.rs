//! Files that the org reader before read differently: drawer keys
//! and header arguments named like a field of Holon, empty scripts, doubled
//! ids.

use holon_org_format::TypedDrawerKey;
use holon_org_format::ValueCarrier;
use holon_org_format::models::HIDDEN_DRAWER_KEYS;

use super::*;

const LORO: &[u8] = include_bytes!("../../fixtures/old_reader_loro.tar.gz");
const STORE: &[u8] = include_bytes!("../../fixtures/old_reader_store.tar.gz");
/// Here the texts came from outside while the older program ran.
const LORO_OUTSIDE: &[u8] = include_bytes!("../../fixtures/old_reader2_loro.tar.gz");
const STORE_OUTSIDE: &[u8] = include_bytes!("../../fixtures/old_reader2_store.tar.gz");

/// Longer than Holon waits before a copied line gets its own id.
const COPIES_SETTLE: Duration = Duration::from_secs(35);
const TWO_STARTS: Duration = Duration::from_secs(115);

/// The pages with an id that stands twice: a line of them may get a new id.
const TWICE: [&str; 5] = [
    "Twice line.org",
    "Twice page.org",
    "Late line.org",
    "Late page.org",
    "Late all.org",
];

/// What the first start writes into a page file: page, text, text after it.
/// Only the old store has the blanks. It may have `depth`, but as a name that
/// is now Holon's own, so the value is not read.
type FirstWrites = &'static [(&'static str, &'static str, &'static str)];

const LORO_WRITES: FirstWrites = &[(
    "Blanks.org",
    "\nbody with blanks\n",
    "\nbody with blanks  \n",
)];
const LORO_OUTSIDE_WRITES: FirstWrites = &[
    ("All.org", "\n:depth: 3 m\n", "\n"),
    (
        "Blanks.org",
        "\nbody with blanks\n",
        "\nbody with blanks  \n",
    ),
    ("Key 5 depth.org", "\n:depth: 3 m\n", "\n"),
];
const STORE_WRITES: FirstWrites = &[
    ("Key 5 depth.org", "\n:depth: 3 m\n", "\n"),
    ("Arg 5 depth.org", " :depth 3\n", "\n"),
    ("All.org", "\n:depth: 3 m\n", "\n"),
    ("All.org", " :depth 3 :TAGS red\n", " :TAGS red\n"),
    ("Late all.org", "\n:depth: 3 m\n", "\n"),
    ("Late all.org", " :depth 3 :TAGS green\n", " :TAGS green\n"),
];

const STORE_OUTSIDE_WRITES: FirstWrites = &[
    ("Key 5 depth.org", "\n:depth: 3 m\n", "\n"),
    ("Arg 5 depth.org", " :depth 3\n", "\n"),
    ("All.org", "\n:depth: 3 m\n", "\n"),
    ("All.org", " :depth 3 :TAGS red\n", " :TAGS red\n"),
];

/// The id of the page, if it is one of the fixture.
fn own_id(text: &str) -> Option<&str> {
    let id = text.lines().next()?.strip_prefix("#+ID: ")?;
    id.starts_with("own-").then_some(id)
}

fn without_ids(text: &str) -> Vec<&str> {
    let lines = text.split('\n');
    lines.filter(|line| !line.starts_with(":ID:")).collect()
}

fn with_tags(headline: &str, words: &str) -> String {
    let (title, old) = match headline.rsplit_once(' ') {
        Some((title, tags)) if tags.len() > 1 && tags.starts_with(':') && tags.ends_with(':') => {
            (title, tags)
        }
        _ => (headline, ""),
    };
    let words = old.split(':').chain(words.split_whitespace());
    let tags: BTreeSet<&str> = words.filter(|word| !word.is_empty()).collect();
    format!("{title} :{}:", Vec::from_iter(tags).join(":"))
}

/// `text` with the words of each drawer line `tags` or `TAGS` as tags of its
/// headline: Holon may write them there, because tags have one home in org.
fn tags_in_headline(text: &str) -> String {
    let mut lines: Vec<String> = Vec::new();
    let mut headline = None;
    for line in text.split('\n') {
        if line.starts_with("* ") {
            headline = Some(lines.len());
        } else if line == ":END:"
            || line != ":PROPERTIES:" && headline.is_some_and(|at| at + 1 == lines.len())
        {
            headline = None;
        }
        let tags = line.strip_prefix(":tags: ");
        let words = tags.or_else(|| line.strip_prefix(":TAGS: "));
        match (headline, words) {
            (Some(at), Some(words)) => lines[at] = with_tags(&lines[at], words),
            _ => lines.push(line.to_string()),
        }
    }
    lines.join("\n")
}

#[test]
fn only_a_drawer_line_of_tags_goes_whole_into_the_headline() {
    let page = |tags: &str, line: &str, body: &str| {
        format!("* a :b:{tags}\n:PROPERTIES:\n:ID: x\n{line}:k: v\n:END:\n{body}")
    };
    let typed = page(
        " :old:",
        ":tags: yes in May\n:TAGS: in June\n",
        ":tags: body\n",
    );
    let moved = page(" :June:May:in:old:yes:", "", ":tags: body\n");
    assert_eq!(tags_in_headline(&typed), moved);
    assert_eq!(tags_in_headline(&moved), moved);
}

fn is_copy(name: &str) -> bool {
    name.starts_with(KEPT) || name.contains(".conflict-")
}

fn notices(vault: &Vault) -> Vec<String> {
    let bus = vault.app.injector().expect("Holon runs");
    let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
    let all = bus.current();
    all.iter()
        .map(|condition| format!("{condition:?}"))
        .collect()
}

/// Each line of `must` stands in the file, or in a kept copy that a notice
/// names; and the file is `must`, but for the new ids of doubled lines and for
/// tags that went from a drawer into the headline.
fn judge(vault: &mut Vault, must: &BTreeMap<String, String>, after: &str) -> Result<()> {
    let now = vault.files()?;
    let told = notices(vault);
    for notice in &told {
        println!("[reader] NOTICE after {after}: {notice}");
    }
    for (name, file) in now.iter().filter(|(name, _)| is_copy(name)) {
        println!("[reader] COPY after {after}: {name:?}: {:?}", file.text);
    }
    for (name, must) in must {
        let Some(is) = now.get(name).map(|file| &file.text) else {
            vault
                .broken
                .push(format!("FILE GONE: {name:?} after {after}"));
            continue;
        };
        let twice = TWICE.contains(&name.as_str());
        if [must, &tags_in_headline(must)]
            .into_iter()
            .any(|must| is == must || twice && without_ids(is) == without_ids(must))
        {
            continue;
        }
        println!("[reader] CHANGED after {after}: {name:?}: {must:?} NOW {is:?}");
        vault
            .broken
            .push(format!("TEXT CHANGED: {name:?} after {after}"));
        let mut left = without_ids(is);
        for line in without_ids(must) {
            if let Some(at) = left.iter().position(|is| *is == line) {
                left.swap_remove(at);
                continue;
            }
            let copy = now.iter().find(|(copy, file)| {
                is_copy(copy)
                    && file.text.lines().any(|kept| kept == line)
                    && told.iter().any(|notice| notice.contains(copy.as_str()))
            });
            let what = match copy {
                Some((copy, _)) => format!("LINE ONLY IN THE COPY {copy:?}"),
                None => "LINE LOST WITHOUT A WORD".to_string(),
            };
            vault
                .broken
                .push(format!("{what}: {line:?} of {name:?} after {after}"));
        }
    }
    Ok(())
}

/// The whole old text of each page that the first start writes stands in a
/// kept copy of that page, and a notice names the copy.
fn judge_kept(vault: &mut Vault, old: &BTreeMap<String, String>, after: &str) -> Result<()> {
    let now = vault.files()?;
    let told = notices(vault);
    for (name, old) in old {
        let copies = format!("{KEPT}{}.conflict-", name.trim_end_matches(".org"));
        let kept = now.iter().any(|(copy, file)| {
            copy.starts_with(&copies)
                && file.text == *old
                && told.iter().any(|notice| notice.contains(copy.as_str()))
        });
        if !kept {
            let what = format!("OLD TEXT IN NO COPY WITH A NOTICE: {name:?} after {after}");
            vault.broken.push(what);
        }
    }
    Ok(())
}

async fn print_store(vault: &Vault, after: &str) -> Result<()> {
    for block in vault.store().await?.iter_blocks() {
        if block.id.as_str().contains("own-") {
            println!("[reader] BLOCK after {after}: {block:?}");
        }
    }
    Ok(())
}

/// One edit in Holon in the last line of each page.
async fn edit_another_line(vault: &mut Vault, must: &mut BTreeMap<String, String>) -> Result<()> {
    for (name, text) in &mut *must {
        let id = own_id(text).expect("a page of the fixture").to_string();
        let plain = format!("plain text of {id}");
        let edited = format!("{plain} edited");
        let line = format!("block:{id}-plain");
        if let Err(e) = vault.set_title(&line, &edited).await {
            vault.broken.push(format!("NOT EDITED: {name:?}: {e:#}"));
            continue;
        }
        *text = text.replace(&format!("* {plain}\n"), &format!("* {edited}\n"));
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    vault.stops_to_change("the edits").await?;
    print_store(vault, "the edits").await?;
    judge(vault, must, "the edits")?;
    Ok(())
}

async fn starts_and_edits(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
    packed: &[u8],
    writes: FirstWrites,
) -> Result<Vec<String>> {
    let mut vault = Vault::unpack(rt, loro, packed)?;
    let mut must: BTreeMap<String, String> = (vault.files()?.into_iter())
        .filter(|(name, file)| !is_copy(name) && own_id(&file.text).is_some())
        .map(|(name, file)| (name, file.text))
        .collect();
    anyhow::ensure!(must.len() > TWICE.len(), "the vault lacks its pages");
    let mut old = BTreeMap::new();
    for (name, from, to) in writes {
        let text = must.get_mut(*name).expect("a page of the fixture");
        assert_eq!(text.matches(from).count(), 1, "{from:?} in {name:?}");
        // A line that only gets blanks at its end loses nothing.
        if !to.contains(from.trim_end()) {
            old.entry(name.to_string()).or_insert_with(|| text.clone());
        }
        *text = text.replace(from, to);
    }
    for (after, wait) in [
        ("the first start", COPIES_SETTLE),
        ("the second start", Duration::from_secs(5)),
    ] {
        vault.app.start_app(true).await?;
        tokio::time::sleep(wait).await;
        vault.stops_to_change(after).await?;
        print_store(&vault, after).await?;
        judge(&mut vault, &must, after)?;
        judge_kept(&mut vault, &old, after)?;
        if after == "the first start" {
            vault.stop().await?;
        }
    }
    edit_another_line(&mut vault, &mut must).await?;
    judge_kept(&mut vault, &old, "the edits")?;
    vault.stop().await?;
    Ok(vault.broken)
}

/// The names of Holon's own fields, from the code.
fn own_names() -> BTreeSet<&'static str> {
    let fields = holon_api::schema::BLOCK.fields.iter();
    let hidden = HIDDEN_DRAWER_KEYS.iter().copied();
    fields.map(|field| field.name).chain(hidden).collect()
}

fn a_line(id: &str, title: &str, drawer: &str, body: &str) -> String {
    format!("* {title}\n:PROPERTIES:\n:ID: {id}\n{drawer}:END:\n{body}")
}

/// `lines` between two plain lines; `edit_another_line` types in the last one.
fn a_page(id: &str, lines: &str) -> String {
    let first = a_line(&format!("{id}-first"), "first text", "", "");
    let plain = a_line(
        &format!("{id}-plain"),
        &format!("plain text of {id}"),
        "",
        "",
    );
    format!("#+ID: {id}\n{first}{lines}{plain}")
}

/// Each own name as a drawer key and as a source argument, scripts that hold
/// nothing, and blanks at the ends of lines: a page for each, and one for all.
fn typed_pages() -> Vec<(String, String, String)> {
    const TITLE: &str = "a_{} b and x^{} y *bold* z";
    const BODY: &str = "body c_{} d and v^{} w *bold* z\n";
    let source = |id: &str, args: &str| {
        format!("#+BEGIN_SRC python :id {id}-1::src::0{args}\nprint(1)\n#+END_SRC\n")
    };
    let (mut drawers, mut all_args) = (String::new(), String::new());
    let mut pages = Vec::new();
    for (nth, name) in own_names().into_iter().enumerate() {
        let value = match name {
            "SCHEDULED" | "DEADLINE" => "<2024-05-01 Wed>",
            _ => "yes in May",
        };
        let own = TypedDrawerKey::parse(name).is_some() && !name.eq_ignore_ascii_case("tags");
        let drawer = match own || ValueCarrier::HeadlineDrawer.key(name).is_err() {
            true => String::new(),
            false => format!(":{name}: {value}\n"),
        };
        let arg = match ["id", "ID", "tags", "requires", "advice_suppressed"].contains(&name) {
            true => String::new(),
            false => format!(" :{name} yes"),
        };
        let id = format!("own-name{nth}");
        let line = a_line(
            &format!("{id}-1"),
            "typed text",
            &drawer,
            &source(&id, &arg),
        );
        pages.push((format!("Name {nth} {name}.org"), id, line));
        drawers += &drawer;
        all_args += &arg;
    }
    let all = format!("{BODY}{}", source("own-all", &all_args));
    let more = [
        ("Script title.org", "own-title", TITLE, "", ""),
        ("Script body.org", "own-body", "text", "", BODY),
        (
            "Blanks.org",
            "own-blank",
            "text with blanks  ",
            "",
            "body with blanks  \n\n\n",
        ),
        ("All.org", "own-all", TITLE, drawers.as_str(), all.as_str()),
    ];
    pages.extend(more.map(|(file, id, title, drawer, body)| {
        let line = a_line(&format!("{id}-1"), title, drawer, body);
        (file.to_string(), id.to_string(), line)
    }));
    pages
}

async fn typed_files(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
    while_it_runs: bool,
) -> Result<Vec<String>> {
    let app = TestEnvironment::new_on_disk(rt.clone())?;
    app.set_enable_loro(loro);
    let mut vault = Vault::of(app);
    let root = vault.app.org_root().to_path_buf();
    let pages = typed_pages();
    if while_it_runs {
        for (file, id, _) in &pages {
            let good = a_line(&format!("{id}-1"), "good text", "", "");
            std::fs::write(root.join(file), a_page(id, &good))?;
        }
        vault.app.start_app(true).await?;
        vault.stops_to_change("the start").await?;
    }
    let mut must = BTreeMap::new();
    for (file, id, lines) in &pages {
        let text = a_page(id, lines);
        std::fs::write(root.join(file), &text)?;
        must.insert(file.clone(), text);
    }
    if !while_it_runs {
        vault.app.start_app(true).await?;
    }
    tokio::time::sleep(Duration::from_secs(5)).await;
    vault.stops_to_change("the typed files").await?;
    judge(&mut vault, &must, "the typed files")?;
    edit_another_line(&mut vault, &mut must).await?;
    vault.stop().await?;
    vault.app.start_app(true).await?;
    vault.stops_to_change("the next start").await?;
    judge(&mut vault, &must, "the next start")?;
    vault.stop().await?;
    Ok(vault.broken)
}

fn check_typed(name: &str, loro: bool, while_it_runs: bool) {
    let rt = runtime();
    let start = std::time::Instant::now();
    let broken = rt.block_on(async {
        tokio::time::timeout(TWO_STARTS, typed_files(&rt, loro, while_it_runs))
            .await
            .expect("the case ends")
            .unwrap_or_else(|e| panic!("{name}: {e:#}"))
    });
    report(&format!("typed files, {name}"), start, &broken);
    assert!(broken.is_empty(), "{broken:#?}");
}

/// Fixed cases: they have every name that the code has, so none is drawn.
#[test]
fn typed_text_at_the_first_start_stays_loro() {
    check_typed("first start, loro", true, false);
}

#[test]
fn typed_text_at_the_first_start_stays_store() {
    check_typed("first start, store", false, false);
}

#[test]
fn typed_text_while_holon_runs_stays_loro() {
    check_typed("while it runs, loro", true, true);
}

#[test]
fn typed_text_while_holon_runs_stays_store() {
    check_typed("while it runs, store", false, true);
}

fn check_old(name: &str, loro: bool, packed: &[u8], writes: FirstWrites) {
    let rt = runtime();
    let start = std::time::Instant::now();
    let broken = rt.block_on(async {
        tokio::time::timeout(TWO_STARTS, starts_and_edits(&rt, loro, packed, writes))
            .await
            .expect("the case ends")
            .unwrap_or_else(|e| panic!("{name}: {e:#}"))
    });
    report(&format!("old reader, {name}"), start, &broken);
    assert!(broken.is_empty(), "{broken:#?}");
}

/// Fixed cases: the only input is the stored state of an older program.
#[test]
fn row_1_old_vault_of_the_reader_before_loro() {
    check_old("loro", true, LORO, LORO_WRITES);
}

#[test]
fn row_1_old_vault_of_the_reader_before_store() {
    check_old("store", false, STORE, STORE_WRITES);
}

#[test]
fn row_1_old_vault_after_edits_from_outside_loro() {
    check_old(
        "edits from outside, loro",
        true,
        LORO_OUTSIDE,
        LORO_OUTSIDE_WRITES,
    );
}

#[test]
fn row_1_old_vault_after_edits_from_outside_store() {
    check_old(
        "edits from outside, store",
        false,
        STORE_OUTSIDE,
        STORE_OUTSIDE_WRITES,
    );
}
