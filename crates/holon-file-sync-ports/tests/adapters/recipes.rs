//! A recipe is read by its plugin, and Holon never writes it.

use std::collections::HashMap;
use std::sync::Arc;
use std::sync::LazyLock;
use std::sync::Mutex;

use async_trait::async_trait;
use holon_api::BlockWriteField;
use holon_api::EntityUri;
use holon_api::Value;
use holon_api::schema::is_block_column;
use holon_core::FormatRegistry;
use holon_core::file_format::FileFormatAdapter;
use holon_core::file_format::TypedRowSet;
use holon_core::file_format::TypedRowSink;
use holon_file_sync::format::Format;
use holon_file_sync::format::outside_name;
use holon_file_sync::record::FollowPort;
use holon_file_sync::record::Owed;
use holon_file_sync::store_port::Place;
use holon_file_sync::types::FileKey;
use holon_file_sync_ports::adapters::follow::Follow;
use holon_file_sync_ports::adapters::org::OrgFormat;
use holon_file_sync_ports::adapters::vault_format::VaultFormat;
use holon_filesystem::RealFileSystem;
use holon_plugin_host::PluginFormatAdapter;
use holon_plugin_host::PluginLimits;
use holon_plugin_host::guest_parses;
use proptest::prelude::*;

use super::follow_images::OnePage;

static PLUGINS: LazyLock<Arc<FormatRegistry>> = LazyLock::new(|| {
    let plugins = PluginFormatAdapter::bundled(PluginLimits::default()).unwrap();
    let plugins = plugins
        .into_iter()
        .map(|p| Arc::new(p) as Arc<dyn FileFormatAdapter>);
    Arc::new(FormatRegistry::new(plugins.collect()).unwrap())
});

static FORMAT: LazyLock<VaultFormat> =
    LazyLock::new(|| VaultFormat::new(OrgFormat::default(), PLUGINS.clone()));

/// The names that Holon keeps for itself.
const KEPT: [&str; 22] = [
    "",
    "id",
    "parent_id",
    "sort_key",
    "depth",
    "created_at",
    "updated_at",
    "properties",
    "content",
    "content_type",
    "source_language",
    "source_name",
    "marks",
    "collapsed",
    "widget_only",
    "block_type",
    "tags",
    "task_state",
    "_order_rekeys",
    // ALLOW(routing_payload_key): a name that a person typed in a file
    "_routing_x",
    "_expected_x",
    "_x",
];

/// The values of a header as a file has them, and the text that Holon shows.
const HEADER_VALUES: [(&str, &str); 4] = [
    ("[Suppe, schnell]", "Suppe, schnell"),
    ("viel Zeit", "viel Zeit"),
    ("12", "12"),
    ("2026-12-29", "2026-12-29"),
];

#[derive(Debug, Clone)]
struct Recipe {
    folder: &'static str,
    stem: String,
    title: Option<String>,
    servings: Option<u8>,
    /// A kept name as the name of a header value, and the value.
    kept: Vec<(&'static str, usize)>,
    /// The amount of the one ingredient of each step.
    steps: Vec<u8>,
    picture: bool,
}

impl Recipe {
    fn path(&self) -> String {
        format!("{}{}.cook", self.folder, self.stem)
    }

    fn text(&self) -> String {
        let title = self.title.iter().map(|t| format!("title: {t}\n"));
        let servings = self.servings.iter().map(|n| format!("servings: {n}\n"));
        let kept = self.kept.iter();
        let kept = kept.map(|(name, value)| format!("{name:?}: {}\n", HEADER_VALUES[*value].0));
        let head: String = title.chain(servings).chain(kept).collect();
        let steps = self.steps.iter().enumerate();
        let steps: Vec<String> = steps
            .map(|(n, g)| format!("Take @salt{n}{{{g}%g}} now."))
            .collect();
        let head = if head.is_empty() {
            head
        } else {
            format!("---\n{head}---\n\n")
        };
        format!("{head}{}\n", steps.join("\n\n"))
    }
}

fn recipe() -> impl Strategy<Value = Recipe> {
    (
        prop::sample::select(vec!["", "Rezepte/", "a b/ä/"]),
        "[a-zA-Zäß][a-zA-Z:%.ä ]{0,8}[a-zA-Z]",
        prop::option::of("[A-Z][a-z]{0,8}"),
        prop::option::of(1u8..9),
        (
            prop::sample::subsequence(&KEPT[..], 0..=2),
            0..HEADER_VALUES.len(),
        ),
        prop::collection::vec(1u8..99, 0..=5),
        any::<bool>(),
    )
        .prop_map(
            |(folder, stem, title, servings, (kept, value), steps, picture)| Recipe {
                folder,
                stem,
                title,
                servings,
                kept: kept.into_iter().map(|name| (name, value)).collect(),
                steps,
                picture,
            },
        )
}

#[derive(Default)]
struct Rows(Mutex<Vec<TypedRowSet>>);

#[async_trait]
impl TypedRowSink for Rows {
    async fn replace_typed_rows(&self, sets: &[TypedRowSet]) -> anyhow::Result<()> {
        *self.0.lock().unwrap() = sets.to_vec();
        Ok(())
    }
}

/// The rows that the text of the file gives at its place on the disk.
fn rows_of(recipe: &Recipe) -> Vec<TypedRowSet> {
    let dir = tempfile::tempdir().unwrap();
    let folder = dir.path().join(recipe.folder);
    std::fs::create_dir_all(&folder).unwrap();
    if recipe.picture {
        std::fs::write(folder.join(format!("{}.jpg", recipe.stem)), [1]).unwrap();
    }
    let rows = Arc::new(Rows::default());
    let follow = Follow {
        root: dir.path().to_path_buf(),
        fs: Arc::new(RealFileSystem),
        store: Arc::new(OnePage(Vec::new())),
        format: &*FORMAT,
        formats: PLUGINS.clone(),
        rows: rows.clone(),
        images: None,
    };
    let file = FileKey::parse(&recipe.path()).unwrap();
    tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap()
        .block_on(follow.follow(&file, &recipe.text(), Owed::Rows))
        .unwrap();
    let rows = rows.0.lock().unwrap();
    rows.clone()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(96))]

    #[test]
    fn a_recipe_gives_its_page_its_steps_and_its_rows(recipe in recipe()) {
        a_recipe_is_read_whole(&recipe)?;
    }
}

/// Fixed cases of the property above: each kept name alone, with each value.
#[test]
fn a_header_with_a_kept_name_refuses_no_recipe() {
    let wrong: Vec<String> = KEPT
        .iter()
        .flat_map(|name| (0..HEADER_VALUES.len()).map(move |value| (*name, value)))
        .filter_map(|kept| {
            let recipe = Recipe {
                folder: "Rezepte/",
                stem: "Suppe".into(),
                title: None,
                servings: Some(2),
                kept: vec![kept],
                steps: vec![5],
                picture: false,
            };
            let failed = a_recipe_is_read_whole(&recipe).err()?;
            Some(format!("{kept:?}: {failed}"))
        })
        .collect();
    assert!(
        wrong.is_empty(),
        "{} wrong:\n{}",
        wrong.len(),
        wrong.join("\n")
    );
}

/// The page has the name of the file and the values of the head, each step
/// has the id of its path and place, and the typed rows show the picture. The
/// plugin itself refuses a header value with the name of a store column.
fn a_recipe_is_read_whole(recipe: &Recipe) -> Result<(), TestCaseError> {
    let file = FileKey::parse(&recipe.path()).unwrap();
    prop_assert!(!FORMAT.writes(&file));
    let read = FORMAT.parse(&file, &recipe.text());
    if let Some((column, _)) = recipe.kept.iter().find(|(name, _)| is_block_column(name)) {
        let refused = read.unwrap_err().0;
        prop_assert!(refused.contains(&format!("{column:?}")), "{refused}");
        return Ok(());
    }
    let read = read.map_err(|e| TestCaseError::fail(format!("refused: {}", e.0)))?;
    let (page, steps) = read.blocks.split_first().unwrap();
    prop_assert_eq!(&read.page, &None);
    prop_assert_eq!(read.without_id.iter().collect::<Vec<_>>(), [&page.block.id]);
    prop_assert!(read.seconds.is_empty());
    prop_assert!(page.block.is_page());
    prop_assert_eq!(&page.block.content, &recipe.stem);
    let title = recipe.title.as_ref().unwrap_or(&recipe.stem);
    let shown = page.block.get_property_str("title");
    prop_assert_eq!(shown.as_ref(), Some(title));
    prop_assert_eq!(
        page.block.get_property_str("servings"),
        recipe.servings.map(|n| n.to_string())
    );
    for (name, value) in &recipe.kept {
        let shown = page.block.get_property_str(&outside_name(name));
        prop_assert_eq!(shown.as_deref(), Some(HEADER_VALUES[*value].1));
    }
    // The core refuses a file with a property of another kind.
    for name in page.block.properties.keys() {
        let kind = BlockWriteField::parse(name);
        prop_assert!(
            matches!(kind, Ok(BlockWriteField::Property(_))),
            "{:?}",
            name
        );
    }

    let path = recipe.path();
    let segments: Vec<&str> = path.split('/').collect();
    let id =
        |n: usize| EntityUri::from_segments("block", &segments, &["b".to_string(), n.to_string()]);
    prop_assert_eq!(steps.len(), recipe.steps.len());
    for (n, step) in steps.iter().enumerate() {
        prop_assert_eq!(&step.block.id, &id(n));
        prop_assert_eq!(&step.block.content, &format!("Take salt{n} now."));
        let after = n.checked_sub(1).map(id);
        prop_assert_eq!(
            &step.place,
            &Place {
                parent: page.block.id.clone(),
                after
            }
        );
    }

    prop_assert!(FORMAT.follows(&file, &recipe.text()).rows);
    let sets = rows_of(recipe);
    let set = |name: &str| &sets.iter().find(|s| s.type_name == name).unwrap().rows;
    prop_assert_eq!(set("ingredient_use").len(), recipe.steps.len());
    let picture = match recipe.picture {
        true => Value::String(format!("{}{}.jpg", recipe.folder, recipe.stem)),
        false => Value::Null,
    };
    prop_assert_eq!(set("recipe")[0].get("image"), Some(&picture));
    Ok(())
}

/// Cooklang refuses a timer without a duration.
const REFUSED: &str = "Wait ~{a while}.\n";

#[derive(Debug, Clone)]
enum Ask {
    Parse { file: usize, text: usize },
    Gone(usize),
}

fn asks() -> impl Strategy<Value = Vec<Ask>> {
    let ask = prop_oneof![
        6 => (0..2usize, 0..3usize).prop_map(|(file, text)| Ask::Parse { file, text }),
        1 => (0..2usize).prop_map(Ask::Gone),
    ];
    prop::collection::vec(ask, 1..16)
}

/// The plugin runs only for a text that is not one of the last two that it read
/// of the file, and each answer is the one of a format that remembers nothing.
fn a_plugin_reads_a_text_once(texts: [&str; 3], asks: &[Ask]) -> Result<(), TestCaseError> {
    let files = ["a.cook", "b/a.cook"].map(|file| FileKey::parse(file).unwrap());
    let format = VaultFormat::new(OrgFormat::default(), PLUGINS.clone());
    let mut last: HashMap<usize, Vec<&str>> = HashMap::new();
    for ask in asks {
        match *ask {
            Ask::Gone(file) => {
                format.forget(&files[file]);
                last.remove(&file);
            }
            Ask::Parse { file, text } => {
                let read = last.entry(file).or_default();
                let new = !read.contains(&texts[text]);
                if new {
                    read.insert(0, texts[text]);
                    read.truncate(2);
                }
                let before = guest_parses();
                let answer = format.parse(&files[file], texts[text]);
                prop_assert_eq!(guest_parses() - before, u64::from(new), "plugin runs");
                let fresh = VaultFormat::new(OrgFormat::default(), PLUGINS.clone());
                prop_assert_eq!(answer, fresh.parse(&files[file], texts[text]));
            }
        }
    }
    Ok(())
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn a_plugin_reads_each_text_of_a_file_once(a in recipe(), b in recipe(), asks in asks()) {
        a_plugin_reads_a_text_once([&a.text(), &b.text(), REFUSED], &asks)?;
    }
}

/// Fixed case of the property above: two texts in turns, a third one, a gone
/// file.
#[test]
fn a_plugin_reads_a_refused_and_a_gone_file_once() {
    let parse = |text| Ask::Parse { file: 0, text };
    let turns = [2, 0, 2, 0, 1, 0, 1, 2].map(parse);
    let asks = [&turns[..], &[Ask::Gone(0), parse(2)]].concat();
    a_plugin_reads_a_text_once(["Eat.\n", "Drink.\n", REFUSED], &asks).unwrap();
}

/// Example: the kind of the file is the whole input.
#[test]
fn each_kind_of_file_goes_to_its_format() {
    let text = "* a\n:PROPERTIES:\n:ID: a\n:END:\n";
    let org = FileKey::parse("a.org").unwrap();
    assert!(FORMAT.writes(&org));
    assert_eq!(
        FORMAT.parse(&org, text),
        OrgFormat::default().parse(&org, text)
    );
    let picture = FileKey::parse("a.png").unwrap();
    assert!(!FORMAT.writes(&picture));
    let refused = FORMAT.parse(&picture, "").unwrap_err();
    assert!(refused.0.contains("a.png"), "{refused:?}");
    let recipe = FileKey::parse("a.cook").unwrap();
    assert!(FORMAT.parse(&recipe, REFUSED).is_err());
}
