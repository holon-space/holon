//! Row 1 with recipes: the program before took in recipe files, a folder with
//! the path of a recipe, and a file that names the id of the other recipe.

use super::*;

pub(super) const LORO: (&[u8], &str) = (
    include_bytes!("../../fixtures/old_recipes_loro.tar.gz"),
    include_str!("../../fixtures/old_recipes_loro.rows"),
);
pub(super) const STORE: (&[u8], &str) = (
    include_bytes!("../../fixtures/old_recipes_store.tar.gz"),
    include_str!("../../fixtures/old_recipes_store.rows"),
);

/// What the old program printed before it closed the vault.
const ROWS: [&str; 5] = [
    "SELECT id, parent_id, content FROM block WHERE content IN \
     ('Pasta','Carbonara','Noodles','Sauce','Recipe links')",
    "SELECT id, content FROM block WHERE content LIKE 'Cook %' OR id LIKE '%.cook%'",
    "SELECT source_block_id, target, kind, resolved_id FROM block_links",
    "SELECT id, title, source_path FROM recipe",
    "SELECT id, raw_name FROM ingredient_use",
];

async fn rows(vault: &Vault) -> Result<Vec<String>> {
    let mut all = Vec::new();
    for (nth, sql) in ROWS.iter().enumerate() {
        for row in vault.app.query_sql(sql).await? {
            let row: BTreeMap<_, _> = row.into_iter().collect();
            all.push(format!("{nth} {row:?}"));
        }
    }
    all.sort();
    Ok(all)
}

/// The recipe files; `Vault::files` has the org files.
fn recipe_files(vault: &Vault) -> Result<Files> {
    let mut files = Files::new();
    for name in ["Pasta.cook", "Carbonara.cook"] {
        let path = vault.app.org_root().join(name);
        let written = std::fs::metadata(&path)?.modified()?;
        let text = std::fs::read_to_string(&path)?;
        files.insert(name.to_string(), File { text, written });
    }
    Ok(files)
}

/// The ids, the links and the recipe rows are the old ones, and no file is
/// written. `rest` judges the notices.
async fn nothing_changes(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
    (packed, old_rows): (&[u8], &str),
) -> Result<Vec<String>> {
    let mut vault = Vault::unpack(rt, loro, packed)?;
    let recipes = recipe_files(&vault)?;
    let mut files = vault.files()?;
    let written = files.clone();
    for after in ["the first start", "the second start"] {
        vault.app.start_app(true).await?;
        let now = vault.rest(after).await?;
        // The start of a day makes the journal page of that day.
        let mut old = now.clone();
        old.retain(|name, _| written.contains_key(name) || !name.starts_with("Journals"));
        files.retain(|name, _| written.contains_key(name) || !name.starts_with("Journals"));
        vault.same_files(&files, &old, after);
        let recipes_now = recipe_files(&vault)?;
        vault.same_files(&recipes, &recipes_now, after);
        let now_rows = rows(&vault).await?;
        let (was, is) = (
            BTreeSet::from_iter(old_rows.lines()),
            BTreeSet::from_iter(now_rows.iter().map(String::as_str)),
        );
        let gone = was.difference(&is).map(|row| format!("ROW GONE: {row}"));
        let new = is.difference(&was).map(|row| format!("NEW ROW: {row}"));
        let changed = gone
            .chain(new)
            .map(|fault| format!("{fault} after {after}"));
        vault.broken.extend(changed);
        if now_rows.len() != old_rows.lines().count() {
            let count = format!("{} ROWS after {after}", now_rows.len());
            vault.broken.push(count);
        }
        files = now;
        vault.stop().await?;
    }
    Ok(vault.broken)
}

fn check_old(loro: bool, old: (&[u8], &str)) {
    let rt = runtime();
    let start = std::time::Instant::now();
    let broken = rt.block_on(async {
        tokio::time::timeout(CASE_HANGS, nothing_changes(&rt, loro, old))
            .await
            .expect("the case ends")
            .unwrap_or_else(|e| panic!("loro {loro}: {e:#}"))
    });
    report(&format!("loro {loro}, old recipes"), start, &broken);
    assert!(broken.is_empty(), "{broken:#?}");
}

/// Fixed cases: the only input is the stored state of an older program.
#[test]
fn row_1_open_old_recipes_loro() {
    check_old(true, LORO);
}

#[test]
fn row_1_open_old_recipes_store() {
    check_old(false, STORE);
}

/// The page of a recipe takes the text that its file got beside the closed app,
/// first over the state of the old program and then over a step that went.
/// `rest` judges the notices and the kept copies.
async fn a_closed_edit_lands(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
    packed: &[u8],
) -> Result<Vec<String>> {
    let mut vault = Vault::unpack(rt, loro, packed)?;
    let edits: [(&str, &[&str]); 2] = [
        ("Fry the @spaghetti{200%g}.\n", &["Fry the spaghetti."]),
        (
            "Boil the @spaghetti{200%g}.\n\nServe it.\n\nEat it.\n",
            &["Boil the spaghetti.", "Serve it.", "Eat it."],
        ),
    ];
    for (text, steps) in edits {
        std::fs::write(vault.app.org_root().join("Pasta.cook"), text)?;
        let recipes = recipe_files(&vault)?;
        let after = format!("the edit {text:?}");
        vault.app.start_app(true).await?;
        vault.rest(&after).await?;
        let sql = "SELECT content FROM block WHERE id LIKE 'block:Pasta.cook::b::%' ORDER BY id";
        let rows = vault.app.query_sql(sql).await?;
        let page: Vec<_> = (rows.iter())
            .map(|row| row["content"].as_string().expect("a text").to_string())
            .collect();
        if page != steps {
            vault.broken.push(format!(
                "THE PAGE HAS {page:?}, not {steps:?} after {after}"
            ));
        }
        let bus = vault.app.injector().expect("Holon runs");
        let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
        let told = bus.current().into_iter().filter(|c| {
            matches!(c.reason, holon_conditions::ConditionKind::FileSync(_))
                && c.subject.contains("Pasta")
        });
        let told: Vec<_> = told
            .map(|c| format!("NOTICE {c:?} after {after}"))
            .collect();
        vault.broken.extend(told);
        let kept = vault.app.org_root().join(".holon/kept");
        if kept.exists() {
            for copy in std::fs::read_dir(&kept)? {
                let copy = copy?.file_name();
                if copy.to_string_lossy().contains("Pasta") {
                    vault.broken.push(format!("COPY {copy:?} after {after}"));
                }
            }
        }
        let recipes_now = recipe_files(&vault)?;
        vault.same_files(&recipes, &recipes_now, &after);
        vault.stop().await?;
    }
    Ok(vault.broken)
}

fn check_closed_edit(loro: bool, packed: &[u8]) {
    let rt = runtime();
    let start = std::time::Instant::now();
    let broken = rt.block_on(async {
        tokio::time::timeout(CASE_HANGS, a_closed_edit_lands(&rt, loro, packed))
            .await
            .expect("the case ends")
            .unwrap_or_else(|e| panic!("loro {loro}: {e:#}"))
    });
    report(
        &format!("loro {loro}, an old recipe edited"),
        start,
        &broken,
    );
    assert!(broken.is_empty(), "{broken:#?}");
}

/// Fixed cases: the stored state is of an older program; the texts are drawn in
/// the tests of `holon-file-sync`.
#[test]
fn row_1_an_old_recipe_edited_beside_the_closed_app_loro() {
    check_closed_edit(true, LORO.0);
}

#[test]
fn row_1_an_old_recipe_edited_beside_the_closed_app_store() {
    check_closed_edit(false, STORE.0);
}

/// A recipe that nobody can take in at the first start of the new program.
struct Waiting {
    name: &'static str,
    title: &'static str,
    /// The old program had a page for it.
    had_page: bool,
    /// The disk refuses the read; else the recipe reader refuses the text.
    /// `Before::Nothing` turns it round.
    locked: bool,
    good: &'static str,
    steps: &'static [&'static str],
}

const REFUSED: &str = "Stir @flour{200%g into the bowl.\n";
const WAITING: [Waiting; 4] = [
    Waiting {
        name: "Pasta.cook",
        title: "Pasta",
        had_page: true,
        locked: false,
        good: "Boil the @spaghetti{200%g}.\n\nEat it.\n",
        steps: &["Boil the spaghetti.", "Eat it."],
    },
    Waiting {
        name: "Carbonara.cook",
        title: "Carbonara",
        had_page: true,
        locked: true,
        good: "Fry the @bacon{100%g}.\n",
        steps: &["Fry the bacon."],
    },
    Waiting {
        name: "Broken.cook",
        title: "Broken",
        had_page: false,
        locked: false,
        good: "Stir the @flour{200%g}.\n",
        steps: &["Stir the flour."],
    },
    Waiting {
        name: "Shut.cook",
        title: "Shut",
        had_page: false,
        locked: true,
        good: "Cut the @leek{1}.\n",
        steps: &["Cut the leek."],
    },
];
const SOUP: (&str, &str, &[&str]) = ("Soup.cook", "Heat the @broth{1%l}.\n", &["Heat the broth."]);

/// What the old program had seen of the refused files before it was closed.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Before {
    /// It refused them.
    Refusal,
    /// It refused them, and had saved no text of their last sync.
    RefusalWithoutBase,
    /// Nothing: the files went bad later. The locked ones hold a refused text,
    /// too, and the repair comes while Holon is closed.
    Nothing,
}

/// The `file` row as the old program leaves it when its reader refuses a file.
fn old_refusal(vault: &Vault, name: &str, before: Before) -> Result<()> {
    use holon_turso::turso::ConnectOpts;
    use holon_turso::turso::TursoBackend;

    let cell = r#"{"format":"cooklang","reason":"no quantity","modified_ns":1,"len":7}"#;
    let row = EntityUri::file(name);
    let db = TursoBackend::open_database(vault.app.temp_path().join("test.db"))?;
    let store = db.connect(ConnectOpts::new())?;
    store.execute(format!(
        "INSERT INTO file (id, name, parent_id, ingest_refusal) \
         VALUES ('{row}', '{name}', '.', '{cell}') \
         ON CONFLICT(id) DO UPDATE SET ingest_refusal = excluded.ingest_refusal"
    ))?;
    if before == Before::RefusalWithoutBase {
        store.execute(format!("UPDATE file SET base_hash = '' WHERE id = '{row}'"))?;
    }
    Ok(())
}

async fn pages_of(vault: &Vault, title: &str) -> Result<Vec<String>> {
    let sql = format!("SELECT id FROM block WHERE content = '{title}'");
    let rows = vault.app.query_sql(&sql).await?;
    let ids = rows.iter().map(|row| row["id"].as_string().expect("an id"));
    Ok(ids.map(str::to_string).collect())
}

async fn steps_of(vault: &Vault, name: &str) -> Result<Vec<String>> {
    let sql = format!("SELECT content FROM block WHERE id LIKE 'block:{name}::b::%' ORDER BY id");
    let rows = vault.app.query_sql(&sql).await?;
    let steps = rows
        .iter()
        .map(|row| row["content"].as_string().expect("a text"));
    Ok(steps.map(str::to_string).collect())
}

/// `old_page`: the page of each recipe that the old program took in.
async fn faults_of_waiting(
    vault: &Vault,
    old_page: &BTreeMap<&str, String>,
    repaired: bool,
) -> Result<Vec<String>> {
    let mut faults = Vec::new();
    let bus = vault.app.injector().expect("Holon runs");
    let bus = bus.resolve::<Arc<holon_conditions::ConditionBus>>();
    let told: Vec<_> = bus.current().iter().map(|c| format!("{c:?}")).collect();
    for recipe in &WAITING {
        let name = recipe.name;
        let notices: Vec<_> = told.iter().filter(|c| c.contains(name)).collect();
        if repaired != notices.is_empty() {
            faults.push(format!("{name:?} HAS THE NOTICES {notices:?}"));
        }
        let pages = pages_of(vault, recipe.title).await?;
        let want = usize::from(repaired || recipe.had_page);
        let other = old_page.get(name).is_some_and(|old| !pages.contains(old));
        if pages.len() != want || other {
            faults.push(format!("{name:?} HAS THE PAGES {pages:?}"));
        }
        if repaired {
            let steps = steps_of(vault, name).await?;
            if steps != recipe.steps {
                faults.push(format!("THE PAGE OF {name:?} HAS {steps:?}"));
            }
        }
    }
    let steps = steps_of(vault, SOUP.0).await?;
    if steps != SOUP.2 {
        faults.push(format!("THE PAGE OF {:?} HAS {steps:?}", SOUP.0));
    }
    Ok(faults)
}

async fn waiting_recipes_make_no_twin(
    rt: &Arc<tokio::runtime::Runtime>,
    loro: bool,
    (packed, old_rows): (&[u8], &str),
    before: Before,
) -> Result<Vec<String>> {
    let closed = before == Before::Nothing;
    let locked = |recipe: &Waiting| recipe.locked != closed;
    let waits_with = |recipe: &Waiting| match before {
        Before::Refusal | Before::RefusalWithoutBase if recipe.locked => recipe.good,
        _ => REFUSED,
    };
    let mut vault = Vault::unpack(rt, loro, packed)?;
    let root = vault.app.org_root().to_path_buf();
    let mut old_page = BTreeMap::new();
    for recipe in &WAITING {
        if recipe.had_page {
            let row = old_rows
                .lines()
                .find(|row| row.starts_with('0') && row.contains(&format!("\"{}\"", recipe.title)))
                .expect("the page of the old program");
            let (_, id) = row.split_once("\"id\": String(\"").expect("an id");
            let (id, _) = id.split_once('"').expect("the end of the id");
            old_page.insert(recipe.name, id.to_string());
        }
        if locked(recipe) {
            lock(&root, recipe.name, waits_with(recipe))?;
        } else {
            std::fs::write(root.join(recipe.name), waits_with(recipe))?;
            if before != Before::Nothing {
                old_refusal(&vault, recipe.name, before)?;
            }
        }
    }
    std::fs::write(root.join(SOUP.0), SOUP.1)?;
    let mut files = vault.files()?;
    for (after, repaired) in [
        ("the first start", false),
        ("the second start", false),
        ("the repair", true),
        ("the start after the repair", true),
    ] {
        let repair = after == "the repair";
        let starts = closed || !repair;
        if starts && after != "the first start" {
            vault.stop().await?;
        }
        if repair {
            for recipe in &WAITING {
                if locked(recipe) {
                    unlock(&root, recipe.name, waits_with(recipe))?;
                }
                if waits_with(recipe) != recipe.good {
                    std::fs::write(root.join(recipe.name), recipe.good)?;
                }
            }
        }
        if starts {
            vault.app.start_app(true).await?;
        }
        let start = tokio::time::Instant::now();
        while !faults_of_waiting(&vault, &old_page, repaired)
            .await?
            .is_empty()
            && start.elapsed() < LATE
        {
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        vault.stops_to_change(after).await?;
        let faults = faults_of_waiting(&vault, &old_page, repaired).await?;
        let faults = faults
            .into_iter()
            .map(|fault| format!("{fault} after {after}"));
        vault.broken.extend(faults);
        let mut now = vault.files()?;
        // The start of a day makes the journal page of that day.
        now.retain(|name, _| files.contains_key(name) || !name.starts_with("Journals"));
        vault.same_files(&files, &now, after);
        files = now;
        for recipe in WAITING.iter().filter(|recipe| repaired || !locked(recipe)) {
            let text = std::fs::read_to_string(root.join(recipe.name))?;
            let own = if repaired { recipe.good } else { REFUSED };
            if text != own {
                vault
                    .broken
                    .push(format!("{:?} HAS {text:?} after {after}", recipe.name));
            }
        }
    }
    vault.stop().await?;
    Ok(vault.broken)
}

fn check_waiting(loro: bool, old: (&[u8], &str), before: Before) {
    let rt = runtime();
    let start = std::time::Instant::now();
    let broken = rt.block_on(async {
        tokio::time::timeout(
            CASE_HANGS,
            waiting_recipes_make_no_twin(&rt, loro, old, before),
        )
        .await
        .expect("the case ends")
        .unwrap_or_else(|e| panic!("loro {loro}: {e:#}"))
    });
    report(
        &format!("loro {loro}, before {before:?}, old recipes that wait"),
        start,
        &broken,
    );
    assert!(broken.is_empty(), "{broken:#?}");
}

/// Assures that no file is made for a recipe that the first start of this
/// program cannot take in, and that its repair is taken in. Fixed cases: the
/// stored state is of an older program.
#[test]
fn row_1_old_recipes_that_cannot_be_taken_in_loro() {
    check_waiting(true, LORO, Before::Refusal);
}

#[test]
fn row_1_old_recipes_that_cannot_be_taken_in_store() {
    check_waiting(false, STORE, Before::Refusal);
}

#[test]
fn row_1_old_refused_recipes_without_a_base_loro() {
    check_waiting(true, LORO, Before::RefusalWithoutBase);
}

#[test]
fn row_1_old_refused_recipes_without_a_base_store() {
    check_waiting(false, STORE, Before::RefusalWithoutBase);
}

#[test]
fn row_1_old_recipes_that_went_bad_after_the_old_program_loro() {
    check_waiting(true, LORO, Before::Nothing);
}

#[test]
fn row_1_old_recipes_that_went_bad_after_the_old_program_store() {
    check_waiting(false, STORE, Before::Nothing);
}
