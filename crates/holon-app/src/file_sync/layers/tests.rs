use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashSet;
use std::collections::VecDeque;
use std::path::Path;
use std::sync::Mutex;
use std::time::Duration;

use holon_api::EntityUri;
use holon_api::Rendered;
use holon_api::StorageEntity;
use holon_api::block::Block;
use holon_core::EditRefused;
use holon_core::file_format::FileFormatAdapter;
use holon_core::file_format::FileFormatParseResult;
use holon_core::file_format::WritebackDropVerdict;
use holon_file_sync::types::Shown;
use holon_file_sync_ports::adapters::org::OrgFormat;
use holon_file_sync_ports::disk::DiskFiles;
use holon_file_sync_ports::record_store::RecordStore;
use holon_filesystem::RealFileSystem;
use holon_orgmode::OrgFormatAdapter;
use holon_turso::schema_module::SchemaModule;
use holon_turso::schema_modules::CoreSchemaModule;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;

use super::*;

fn key(path: &str) -> FileKey {
    FileKey::parse(path).unwrap()
}

/// Ends each change as the test says and touches no disk.
struct Scripted(Mutex<VecDeque<FileEnd>>);

#[async_trait]
impl FilePort for Scripted {
    async fn change(&self, _: &FileChange, _: &SlotName) -> FileEnd {
        self.0.lock().unwrap().pop_front().expect("one end each")
    }
    async fn read(&self, _: &FileKey) -> DiskSeen {
        unreachable!()
    }
    async fn list(&self, _: &Scope, _: Option<Known>) -> Result<Listing, ListError> {
        unreachable!()
    }
    async fn free_slot(&self, _: &FileKey) -> Result<SlotName, Failure> {
        unreachable!()
    }
    async fn look_at_slot(&self, _: &SlotName) -> SlotSeen {
        unreachable!()
    }
    async fn read_slot(&self, _: &SlotName) -> DiskSeen {
        unreachable!()
    }
    async fn remove_slot(
        &self,
        _: &SlotName,
        _: &(Stamp, TextHash),
        _: holon_file_sync::file_port::WithoutAnswer,
    ) -> SlotEnd {
        unreachable!()
    }
    async fn keep(&self, _: &KeptCopy, _: WallTime) -> Result<FileKey, Reason> {
        unreachable!()
    }
}

fn change() -> impl Strategy<Value = FileChange> {
    let expect = Shown {
        text: "old".into(),
        stamp: Stamp {
            modified_ns: 1,
            size: 3,
            inode: 1,
        },
        young: false,
    };
    (0..4, "[a-c]/[a-c x]{0,2}y[.]org", "[d-f][.]org").prop_map(move |(kind, path, to)| {
        let (path, expect, text) = (key(&path), expect.clone(), "new".into());
        match kind {
            0 => FileChange::New { path, text },
            1 => FileChange::Exchange { path, expect, text },
            2 => FileChange::Remove { path, expect },
            _ => FileChange::Move {
                path,
                expect,
                to: key(&to),
            },
        }
    })
}

fn end() -> impl Strategy<Value = FileEnd> {
    let why = || Reason("no".into());
    prop_oneof![
        4 => Just(FileEnd::Changed { came_off: None, now: None }),
        1 => Just(FileEnd::NotNew),
        1 => Just(FileEnd::NotStarted(Failure::Now(why()))),
        1 => Just(FileEnd::NotStarted(Failure::Never(why()))),
        1 => Just(FileEnd::NotKnown(why())),
    ]
}

fn vault_format(formats: Arc<FormatRegistry>) -> &'static VaultFormat {
    Box::leak(Box::new(VaultFormat::new(OrgFormat::default(), formats)))
}

/// The files that the command of the user was told, by one run or more.
async fn told_by(changes: &[(FileChange, FileEnd)]) -> BTreeSet<String> {
    let vault = tempfile::tempdir().unwrap();
    let root = vault.path().to_path_buf();
    let ends = changes.iter().map(|(_, end)| end.clone()).collect();
    let command = PostWriteCommand::new(
        r#"printf '%s\n' "$HOLON_FILES" >> told"#.into(),
        root.clone(),
        Arc::new(ConditionBus::new()),
    );
    let files = HookedFiles {
        format: vault_format(Arc::new(FormatRegistry::new(Vec::new()).unwrap())),
        files: Arc::new(Scripted(Mutex::new(ends))),
        command: Some(command.clone()),
        root: root.clone(),
    };
    for (change, end) in changes {
        let slot = SlotName("slot".into());
        assert_eq!(files.change(change, &slot).await, *end);
    }
    command.finish(Duration::from_secs(30)).await;
    let told = root.join("told");
    if !told.exists() {
        return BTreeSet::new();
    }
    let told = std::fs::read_to_string(told).unwrap();
    let inside = |line: &str| Path::new(line).strip_prefix(&root).unwrap().to_owned();
    (told.lines())
        .map(|line| inside(line).to_str().unwrap().to_string())
        .collect()
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    #[test]
    fn the_command_of_the_user_runs_for_each_change_that_ended_well(
        changes in prop::collection::vec((change(), end()), 1..6),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        let mut wanted = BTreeSet::new();
        for (change, end) in &changes {
            if matches!(end, FileEnd::Changed { .. }) {
                wanted.insert(change.path().as_str().to_string());
                if let FileChange::Move { to, .. } = change {
                    wanted.insert(to.as_str().to_string());
                }
            }
        }
        prop_assert_eq!(runtime.block_on(told_by(&changes)), wanted);
    }
}

/// Holon never writes its files. A vault has thousands of them, and a reader is
/// slow: the first file waits for the load, so the load reads none.
struct Recipes;

impl FileFormatAdapter for Recipes {
    fn extensions(&self) -> &'static [&'static str] {
        &["cook"]
    }
    fn write_tier(&self) -> WriteTier {
        WriteTier::ReadOnly
    }
    fn format_name(&self) -> &'static str {
        "recipes"
    }
    fn parse(
        &self,
        path: &Path,
        _: &str,
        _: &EntityUri,
        _: &Path,
    ) -> anyhow::Result<FileFormatParseResult> {
        panic!("the records cannot be loaded or saved before {path:?} is read")
    }
    fn render_document(
        &self,
        _: &Block,
        _: &[Block],
        _: &Path,
        _: &EntityUri,
    ) -> anyhow::Result<Rendered> {
        unreachable!()
    }
    fn render_blocks(&self, _: &[Block], _: &Path, _: &EntityUri) -> anyhow::Result<Rendered> {
        unreachable!()
    }
    fn doc_id_from_content(&self, _: &str) -> anyhow::Result<Option<EntityUri>> {
        unreachable!()
    }
    fn build_block_params(
        &self,
        _: &Block,
        _: &EntityUri,
        _: &EntityUri,
        _: Option<&Block>,
    ) -> StorageEntity {
        unreachable!()
    }
    fn content_differs(&self, _: &Block, _: &Block) -> bool {
        unreachable!()
    }
    fn writeback_drops(
        &self,
        _: &Path,
        _: &str,
        _: &str,
        _: &[(&Path, &str)],
        _: &HashSet<String>,
        _: &Path,
    ) -> anyhow::Result<WritebackDropVerdict> {
        unreachable!()
    }
}

type Saved = Arc<Mutex<BTreeMap<FileKey, FileRecord>>>;

struct Memory(Saved);

#[async_trait]
impl RecordPort for Memory {
    async fn load(&self) -> Result<Loaded, RecordError> {
        let files = self.0.lock().unwrap().values().cloned().collect();
        Ok(Loaded {
            files,
            ..Loaded::default()
        })
    }

    async fn save(&self, changes: &[RecordChange]) -> Result<(), RecordError> {
        let mut saved = self.0.lock().unwrap();
        for change in changes {
            match change {
                RecordChange::Record(record) => {
                    saved.insert(record.file.clone(), (**record).clone());
                }
                RecordChange::End { file, .. } => {
                    saved.remove(file);
                }
                other => unreachable!("{other:?}"),
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy)]
enum Step {
    /// The page has its text from this file now, and its old file ends in the
    /// same save or in the next one.
    Home {
        recipe: bool,
        one_save: bool,
        /// No take-in has seen the new name of the file.
        renamed: bool,
    },
    /// A file beside the one of the page: Holon refuses it.
    Second,
    EndSecond,
    EndHome,
    Restart,
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        4 => any::<(bool, bool, bool)>().prop_map(|(recipe, one_save, renamed)| Step::Home {
            recipe,
            one_save,
            renamed,
        }),
        1 => Just(Step::Second),
        1 => Just(Step::EndSecond),
        1 => Just(Step::EndHome),
        2 => Just(Step::Restart),
    ]
}

const PAGES: usize = 2;

fn page(n: usize) -> EntityUri {
    EntityUri::block(&format!("page-{n}"))
}

fn file(n: usize, recipe: bool) -> FileKey {
    key(&format!("page-{n}.{}", if recipe { "cook" } else { "org" }))
}

fn old_file(n: usize, recipe: bool) -> FileKey {
    key(&format!("Old names/{}", file(n, recipe).as_str()))
}

fn known(n: usize) -> Base {
    let text = format!("* Line\n:PROPERTIES:\n:ID: line-{n}\n:END:\n").into();
    Base::Known { text, stamp: None }
}

fn record(n: usize, file: FileKey, base: Base, base_file: Option<FileKey>) -> RecordChange {
    RecordChange::Record(Arc::new(FileRecord {
        file,
        page: page(n),
        base,
        base_young: false,
        base_file,
        store: None,
        stored: None,
        paired: true,
        format: None,
        saved: None,
        over: BTreeMap::new(),
        being_taken_in: None,
        old_title: None,
        folder: None,
        open_write: None,
        lines: BTreeMap::new(),
        new_ids: Vec::new(),
        refusal: None,
        home_unread: false,
        waits: Vec::new(),
        owes: BTreeSet::new(),
    }))
}

#[derive(Default)]
struct Aliases(Mutex<BTreeMap<EntityUri, PathBuf>>);

#[async_trait]
impl AliasRegistrar for Aliases {
    async fn register_alias(&self, doc_id: &EntityUri, path: &Path) {
        self.0.lock().unwrap().insert(doc_id.clone(), path.into());
    }
    async fn resolve_alias_to_path(&self, doc_id: &EntityUri) -> Option<PathBuf> {
        self.0.lock().unwrap().get(doc_id).cloned()
    }
    async fn forget_aliases_to(&self, path: &Path) {
        self.0.lock().unwrap().retain(|_, to| to != path);
    }
}

struct Session {
    records: SessionRecords<Memory>,
    aliases: Arc<Aliases>,
    read_only: Arc<ReadOnlyDocuments>,
}

fn formats() -> Arc<FormatRegistry> {
    let formats: Vec<Arc<dyn FileFormatAdapter>> =
        vec![Arc::new(OrgFormatAdapter::new()), Arc::new(Recipes)];
    Arc::new(FormatRegistry::new(formats).unwrap())
}

/// A line of the recipe with the name of the page `n`.
fn recipe_line(n: usize, line: usize) -> EntityUri {
    let parts = ["b".to_string(), line.to_string()];
    EntityUri::from_segments("block", &[file(n, true).as_str()], &parts)
}

async fn session(saved: &Saved) -> Session {
    let read_only = Arc::new(ReadOnlyDocuments::new());
    let aliases = Arc::new(Aliases::default());
    let formats = formats();
    let records = SessionRecords {
        format: vault_format(formats.clone()),
        records: Memory(saved.clone()),
        seeded: None,
        bus: Arc::new(ConditionBus::new()),
        read_only: Some(read_only.clone()),
        aliases: Some(aliases.clone()),
        formats,
        root: PathBuf::from("/vault"),
    };
    records.load().await.unwrap();
    Session {
        records,
        aliases,
        read_only,
    }
}

proptest! {
    /// The records load after a start step that failed too, and one notice
    /// names the step and the cause.
    #[test]
    fn a_failed_write_of_the_bundled_pages_is_told(failed in proptest::option::of("[a-z]{1,9}")) {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        let told = runtime.block_on(async {
            let mut session = session(&Saved::default()).await;
            let gate = AssetSeedGate::new();
            gate.answer(failed.clone().map_or(Ok(()), Err));
            session.records.seeded = Some(gate);
            session.records.load().await.unwrap();
            session.records.bus.current()
        });
        let wanted = failed.map(|cause| Condition {
            subject: "/vault".to_string(),
            reason: ConditionKind::VaultStartIncomplete {
                step: "writing the default pages into the vault".to_string(),
                cause,
            },
        });
        prop_assert_eq!(told, Vec::from_iter(wanted));
    }
}

async fn only_edits_of_recipes_are_refused(steps: Vec<(usize, Step)>) -> Result<(), TestCaseError> {
    let saved = Saved::default();
    let mut session = session(&saved).await;
    // Whether the page of each number stands in a recipe.
    let mut home: [Option<bool>; PAGES] = [None; PAGES];
    let mut second = [false; PAGES];
    let mut has_old_name = [false; PAGES];
    for (n, step) in steps {
        let end = |recipe| RecordChange::End {
            file: file(n, recipe),
            page: page(n),
        };
        let mut saves = Vec::new();
        match (step, home[n]) {
            (
                Step::Home {
                    recipe,
                    one_save,
                    renamed,
                },
                was,
            ) => {
                let old = renamed.then(|| old_file(n, recipe));
                saves.push(vec![record(n, file(n, recipe), known(n), old)]);
                has_old_name[n] = renamed;
                if was == Some(!recipe) {
                    if one_save {
                        saves[0].push(end(!recipe));
                    } else {
                        saves.push(vec![end(!recipe)]);
                    }
                    second[n] = false;
                }
                home[n] = Some(recipe);
            }
            (Step::Second, Some(recipe)) => {
                saves.push(vec![record(n, file(n, !recipe), Base::None, None)]);
                second[n] = true;
            }
            (Step::EndSecond, Some(recipe)) if second[n] => {
                saves.push(vec![end(!recipe)]);
                second[n] = false;
            }
            (Step::EndHome, Some(recipe)) if !second[n] => {
                saves.push(vec![end(recipe)]);
                home[n] = None;
            }
            (Step::Restart, _) => session = self::session(&saved).await,
            (Step::Second | Step::EndSecond | Step::EndHome, _) => {}
        }
        for changes in saves {
            session.records.save(&changes).await.unwrap();
        }
        for (other, home) in home.iter().enumerate() {
            let named = session.aliases.resolve_alias_to_path(&page(other)).await;
            let stands = home.map(|recipe| Path::new("/vault").join(file(other, recipe).as_str()));
            prop_assert_eq!(named, stands, "the file of page {} after {:?}", other, step);
            let refused = |block: &EntityUri| session.read_only.refusal_for_block(block).is_some();
            for block in [page(other), recipe_line(other, 0), recipe_line(other, 12)] {
                let wanted = *home == Some(true);
                prop_assert_eq!(refused(&block), wanted, "{} after {:?}", block, step);
            }
            let old = old_file(other, true);
            let segments = Vec::from_iter(old.as_str().split('/'));
            let old_line = EntityUri::from_segments("block", &segments, &["b", "0"]);
            let wanted = *home == Some(true) && has_old_name[other];
            prop_assert_eq!(refused(&old_line), wanted, "{} after {:?}", old_line, step);
            let line = EntityUri::block(&format!("line-{other}"));
            prop_assert!(!refused(&line), "{} after {:?}", line, step);
        }
    }
    Ok(())
}

proptest! {
    #[test]
    fn an_edit_is_refused_while_the_page_stands_in_a_read_only_file(
        steps in prop::collection::vec((0..PAGES, step()), 1..14),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
        runtime.block_on(only_edits_of_recipes_are_refused(steps))?;
    }
}

/// The row of a file in the table `file`.
#[derive(Debug, Clone, Copy)]
struct Row {
    recipe: bool,
    in_folder: bool,
    /// Else the file is a second one of the page.
    synced: bool,
    renamed: bool,
    /// The record beside the row cannot be read.
    damaged: bool,
}

async fn only_recipes_are_refused_before_the_load(rows: Vec<Row>) -> Result<(), TestCaseError> {
    let (_backend, db) = TursoBackend::new_in_memory().await.unwrap();
    CoreSchemaModule.ensure_schema(&db).await.unwrap();
    let vault = tempfile::tempdir().unwrap();
    let root = &vault.path().canonicalize().unwrap();
    let store = RecordStore::open(
        db.clone(),
        root,
        Arc::new(RealFileSystem),
        Arc::new(DiskFiles::open(root, formats().extensions())),
        Arc::new(holon_api::SystemClock),
    );
    let store = store.await.unwrap();
    // The first load makes the folder of the texts.
    store.load().await.unwrap();
    let changes = rows.iter().enumerate().map(|(n, row)| {
        let name = file(n, row.recipe);
        let folder = if row.in_folder { "My food/Soups/" } else { "" };
        let base = if row.synced { known(n) } else { Base::None };
        let old = row.renamed.then(|| old_file(n, row.recipe));
        record(n, key(&format!("{folder}{}", name.as_str())), base, old)
    });
    store.save(&Vec::from_iter(changes)).await.unwrap();
    for (n, _) in rows.iter().enumerate().filter(|(_, row)| row.damaged) {
        let page = File::document_id_text(&page(n)).unwrap();
        let sql = format!(
            "UPDATE file_sync SET record = '{{' \
             WHERE id = (SELECT id FROM file WHERE document_id = '{page}')"
        );
        let changed = db.execute(&sql, Vec::new()).await.unwrap();
        assert_eq!(changed, 1, "the row of {page}");
    }
    let documents = ReadOnlyDocuments::new();
    let told = publish_read_only_files(&db, root, &formats(), &documents).await;
    told.unwrap();
    for (n, row) in rows.iter().enumerate() {
        let name = file(n, true);
        let mut segments = vec![name.as_str()];
        if row.in_folder {
            segments = vec!["My food", "Soups", name.as_str()];
        }
        let line = EntityUri::from_segments("block", &segments, &["b", "3"]);
        let path = segments
            .iter()
            .fold(root.to_path_buf(), |path, s| path.join(s));
        for block in [page(n), line] {
            let refusal = documents.refusal_for_block(&block);
            let at = refusal.map(|refusal| match refusal {
                EditRefused::ReadOnlyFormat { path, .. } => path,
                EditRefused::ReadOnlyMirror { .. } => panic!("not a file: {refusal}"),
            });
            let wanted = (row.recipe && row.synced).then(|| path.clone());
            prop_assert_eq!(at, wanted, "{}", block);
        }
        let old = old_file(n, true);
        let segments = Vec::from_iter(old.as_str().split('/'));
        let line = EntityUri::from_segments("block", &segments, &["b", "3"]);
        let refused = documents.refusal_for_block(&line).is_some();
        let wanted = row.recipe && row.synced && row.renamed && !row.damaged;
        prop_assert_eq!(refused, wanted, "{}", line);
    }
    Ok(())
}

fn row() -> impl Strategy<Value = Row> {
    any::<(bool, bool, bool, bool, bool)>().prop_map(
        |(recipe, in_folder, synced, renamed, damaged)| Row {
            recipe,
            in_folder,
            synced,
            renamed,
            damaged,
        },
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(48))]

    /// A session takes edits before its records are loaded.
    #[test]
    fn an_edit_of_a_recipe_is_refused_before_the_records_are_loaded(
        rows in prop::collection::vec(row(), 1..6),
    ) {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(only_recipes_are_refused_before_the_load(rows))?;
    }
}
