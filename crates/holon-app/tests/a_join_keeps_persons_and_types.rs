//! What this device held before it joined another one is on both devices after
//! it, or stands in the notice: persons, types declared at runtime, their rows.
//!
//! The joins are fixed cases, because each boots four real sessions.
//! `killed_sessions` draws what one device alone does over its sessions.

use std::collections::BTreeMap;
use std::collections::HashSet;
use std::path::Path;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use holon::api::BackendEngine;
use holon_api::EntityName;
use holon_api::EntityUri;
use holon_api::FieldSchema;
use holon_api::StorageEntity;
use holon_api::TypeDefinition;
use holon_api::Value;
use holon_conditions::ConditionKind;
use holon_core::OperationProvider;
use holon_frontend::FrontendSession;
use holon_frontend::config::HolonConfig;
use holon_frontend::config::SessionConfig;
use holon_frontend::config::VaultConfig;
use holon_loro::pairing_swap;
use proptest::prelude::Just;
use proptest::prelude::Strategy;
use proptest::prelude::any;
use proptest::prop_oneof;

mod rows_of_the_table;

struct Device {
    engine: Arc<BackendEngine>,
    injector: fluxdi::Injector,
    session: Arc<FrontendSession>,
    bus: Arc<holon_conditions::ConditionBus>,
}

async fn boot(dir: &Path) -> Device {
    let config = HolonConfig {
        crdt: holon_frontend::config::CrdtPreferences {
            enabled: Some(true),
            ..Default::default()
        },
        db_path: Some(dir.join("holon.db")),
        vault: VaultConfig {
            root: Some(dir.to_path_buf()),
        },
        ..Default::default()
    };
    let bus = Arc::new(holon_conditions::ConditionBus::new());
    let (session, engine, injector) = crate::isolated_boot::new_from_config_with_di(
        config,
        SessionConfig::new(
            holon_api::UiInfo::permissive(),
            Arc::new(holon_api::SystemClock),
        ),
        dir.to_path_buf(),
        HashSet::new(),
        bus.clone(),
        |injector| {
            holon::testing::database_stuck_guard::report_database_stuck_in(injector);
            Ok(())
        },
        |injector| injector.clone(),
    )
    .await
    .expect("the shared wiring must boot a session");
    Device {
        engine,
        injector,
        session,
        bus,
    }
}

fn runtime_type(name: &str, fields: &[&str]) -> TypeDefinition {
    TypeDefinition::new(
        name,
        std::iter::once(FieldSchema::new("id", "TEXT").primary_key())
            .chain(fields.iter().map(|field| {
                let of = FieldSchema::new(*field, "TEXT").nullable();
                if *field == "title" { of.indexed() } else { of }
            }))
            .chain(FieldSchema::overflow_pair())
            .collect(),
    )
}

fn page(name: &str) -> String {
    EntityUri::block(name).to_string()
}

impl Device {
    async fn run(
        &self,
        entity: &str,
        op: &str,
        p: &[(&str, Value)],
    ) -> anyhow::Result<Option<Value>> {
        let params: StorageEntity = p.iter().map(|(k, v)| ((*k).into(), v.clone())).collect();
        self.engine
            .get_dispatcher()
            .execute_operation(&EntityName::new(entity), op, params)
            .await
            .map(|r| r.response)
            .map_err(|e| anyhow::anyhow!("{e}"))
    }

    fn store_dir(&self) -> PathBuf {
        self.injector
            .try_resolve::<holon_loro::LoroDocumentStore>()
            .expect("a LoroDocumentStore")
            .storage_dir()
            .to_path_buf()
    }

    async fn person(&self, id: &str, email: &str) {
        self.run(
            "person",
            "create",
            &[("id", id.into()), ("email", email.into())],
        )
        .await
        .expect("create a person");
    }

    async fn page(&self, name: &str) {
        self.run(
            "block",
            "create",
            &[
                ("id", page(name).into()),
                ("parent_id", EntityUri::no_parent().to_string().into()),
                ("content", name.into()),
                ("content_type", holon_api::ContentType::Text.into()),
                ("tags", Value::Array(vec![holon_api::PAGE_TAG.into()])),
            ],
        )
        .await
        .expect("create a page");
    }

    async fn line(&self, name: &str, on: &str, content: &str) {
        self.run(
            "block",
            "create",
            &[
                ("id", page(name).into()),
                ("parent_id", page(on).into()),
                ("content", content.into()),
                ("content_type", holon_api::ContentType::Text.into()),
            ],
        )
        .await
        .expect("create a line");
    }

    /// The rows that are not in the joined store, by name, in the notice.
    fn notice_names(&self, owner_type: bool) {
        let detail = self
            .bus
            .current()
            .into_iter()
            .find(|c| {
                matches!(
                    c.reason,
                    ConditionKind::PairingReimportedLocalContent { .. }
                )
            })
            .map(|c| format!("{:?}", c.reason.detail(&c.subject)))
            .expect("a notice of the join");
        let mut kept = vec!["person:both"];
        if owner_type {
            kept.extend(["gen_both", "gen-both:joiner"]);
        }
        for name in kept {
            assert!(detail.contains(name), "{name} is not named: {detail}");
        }
        assert!(!detail.contains("person:pj"), "nothing to tell: {detail}");
    }

    async fn global_document(&self) -> Arc<holon_loro::LoroDocument> {
        self.injector
            .try_resolve::<holon_loro::LoroDocumentStore>()
            .expect("a LoroDocumentStore")
            .get_doc(holon_loro::DocScope::Global)
            .await
            .expect("the Global doc")
    }

    async fn line_names_the_person(&self) {
        let doc = self.global_document().await;
        let blocks = doc
            .with_read(|d| Ok(holon_loro::loro_backend::snapshot_blocks_from_doc(d)))
            .expect("the blocks");
        let line = &blocks[&page("own-line")].block.content;
        assert!(line.contains("person:pj"), "the line names nobody: {line}");
    }

    async fn comes_to_hold_at_least(&self, at: &str, wanted: &BTreeMap<&String, &String>) {
        let mut held = BTreeMap::new();
        for _ in 0..300 {
            held = self.held().await;
            if wanted
                .iter()
                .all(|(id, field)| held.get(*id) == Some(*field))
            {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "{at}: the database holds {held:?}, wanted {wanted:?}; notices {:?}",
            self.bus.current()
        );
    }

    async fn shows_page(&self, name: &str) {
        let sql = format!("SELECT id FROM block_raw WHERE id = '{}'", page(name));
        for _ in 0..300 {
            let rows = self
                .engine
                .db_handle()
                .query(&sql, Default::default())
                .await;
            if !rows.expect("reading the blocks").is_empty() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "{name} did not reach the database: {:?}",
            self.bus.current()
        );
    }

    async fn declare(&self, name: &str, fields: &[&str]) {
        self.declare_type(&runtime_type(name, fields)).await;
    }

    async fn declare_type(&self, def: &TypeDefinition) {
        let def = serde_json::to_string(def).expect("serializes");
        self.run(
            holon_app::type_admission::TYPE_ENTITY,
            holon_app::type_admission::DECLARE_TYPE_OP,
            &[("definition", def.as_str().into())],
        )
        .await
        .expect("declare a type");
    }

    async fn row(&self, entity: &str, id: &str, title: &str) {
        self.run(
            entity,
            "create",
            &[("id", id.into()), ("title", title.into())],
        )
        .await
        .expect("create a row of an own type");
    }

    /// Each typed row the database holds, by id, with its one text field.
    async fn held(&self) -> BTreeMap<String, String> {
        let mut held = BTreeMap::new();
        for (table, field) in [
            ("person", "email"),
            ("gen_own", "title"),
            ("gen_owner", "title"),
            ("gen_both", "title"),
        ] {
            let sql = format!("SELECT id, {field} AS field FROM {table}");
            match self
                .engine
                .db_handle()
                .query(&sql, Default::default())
                .await
            {
                Ok(rows) => held.extend(rows.iter().map(|row| {
                    let text = |key: &str| row[key].as_string().expect("text").to_string();
                    (text("id"), text("field"))
                })),
                Err(e) if format!("{e:#}").contains("no such table") => {}
                Err(e) => panic!("reading {table}: {e:#}"),
            }
        }
        held
    }

    async fn comes_to_hold(&self, at: &str, wanted: &BTreeMap<String, String>) {
        let mut held = BTreeMap::new();
        for _ in 0..300 {
            held = self.held().await;
            if held == *wanted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "{at}: the database holds {held:?}, wanted {wanted:?}; notices {:?}; failed steps {:?}",
            self.bus.current(),
            self.session.boot_report().failed()
        );
    }

    /// Every column of one person's row that holds something.
    async fn whole_person(&self, id: &str) -> BTreeMap<String, String> {
        let sql = format!("SELECT * FROM person WHERE id = '{id}'");
        let rows = self
            .engine
            .db_handle()
            .query(&sql, Default::default())
            .await
            .expect("reading a person");
        assert_eq!(rows.len(), 1, "{id}");
        rows[0]
            .iter()
            .map(|(column, value)| (column.to_string(), value))
            .filter(|(_, value)| !value.is_null())
            .map(|(column, value)| (column, format!("{value:?}")))
            .filter(|(_, text)| !text.ends_with("(\"{}\")") && !text.ends_with("({})"))
            .collect()
    }

    async fn stop(self) {
        holon_app::shutdown_session(&self.injector)
            .await
            .expect("shut down");
    }
}

fn rows(of: &[&[(&str, &str)]]) -> BTreeMap<String, String> {
    of.iter()
        .flat_map(|rows| rows.iter())
        .map(|(id, field)| (id.to_string(), field.to_string()))
        .collect()
}

const OWNER_PERSONS: &[(&str, &str)] = &[
    ("person:po", "po@example.org"),
    ("person:both", "owner@example.org"),
];
const OWNER_TYPED: &[(&str, &str)] = &[("gen-owner:r1", "o1"), ("gen-both:owner", "ob")];
const OWN: &[(&str, &str)] = &[("person:pj", "pj@example.org"), ("gen-own:r1", "j1")];

/// Pairs `joiner` with `owner` up to the copy; the next start joins.
async fn copy_from(joiner: &Device, owner: &Device) {
    let offer = owner
        .run("device", "pair_offer", &[("capability", "write".into())])
        .await
        .expect("an offer")
        .expect("the offer's response");
    let offer: serde_json::Value =
        serde_json::from_str(offer.as_string().expect("text")).expect("JSON");
    let invite = offer["invite"].as_str().expect("an invite");
    joiner
        .run("device", "pair_with_owner", &[("invite", invite.into())])
        .await
        .unwrap_or_else(|e| panic!("{}", e.to_string().replace(invite, "<invite>")));
    let dir = joiner.store_dir();
    for n in 0.. {
        if pairing_swap::read_marker(&dir).unwrap().is_some() {
            break;
        }
        assert!(n < 600, "the copy did not end within 60 s");
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
}

async fn join(own: bool, owner_type: bool) {
    let (own_dir, owner_dir) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let owner = boot(owner_dir.path()).await;
    owner.page("owner-page").await;
    for (id, email) in OWNER_PERSONS {
        owner.person(id, email).await;
    }
    let mut wanted = rows(&[OWNER_PERSONS]);
    if owner_type {
        owner.declare("gen_owner", &["title"]).await;
        owner.declare("gen_both", &["title", "colour"]).await;
        owner.row("gen_owner", "gen-owner:r1", "o1").await;
        owner.row("gen_both", "gen-both:owner", "ob").await;
        wanted.extend(rows(&[OWNER_TYPED]));
    }

    let joiner = boot(own_dir.path()).await;
    let mut stored_list = None;
    let mut open_list = None;
    joiner.page("own-page").await;
    if own {
        joiner.person("person:pj", "pj@example.org").await;
        joiner
            .run(
                "person",
                "create",
                &[
                    ("id", "person:both".into()),
                    ("email", "joiner@example.org".into()),
                    ("phone", "+49 30 1".into()),
                    ("role", "Painter".into()),
                    ("nickname", "Bo".into()),
                ],
            )
            .await
            .expect("create a person with more fields");
        joiner.declare("gen_own", &["title"]).await;
        joiner.row("gen_own", "gen-own:r1", "j1").await;
        joiner
            .line("own-line", "own-page", "ask [[person:pj][PJ]] about it")
            .await;
        wanted.extend(rows(&[OWN]));
        if owner_type {
            joiner.declare("gen_both", &["title", "weight"]).await;
            joiner.row("gen_both", "gen-both:joiner", "jb").await;
            let sql = "SELECT id, title FROM gen_both";
            let list = joiner.engine.matview_manager().ensure_view(sql).await;
            stored_list = Some(list.expect("a stored list of the type"));
            let open = joiner
                .engine
                .query_and_watch(sql.to_string(), Default::default(), None)
                .await;
            open_list = Some(open.expect("an open list of the type"));
        }
    }

    copy_from(&joiner, &owner).await;
    joiner.stop().await;
    drop(open_list);

    let joiner = boot(own_dir.path()).await;
    joiner
        .comes_to_hold("the first start after the join", &wanted)
        .await;
    assert!(joiner.session.boot_report().failed().is_empty());
    assert_eq!(
        joiner.whole_person("person:both").await,
        owner.whole_person("person:both").await,
        "a person that both hold is the owner's, whole"
    );
    if let Some(list) = &stored_list {
        let shown = joiner
            .engine
            .matview_manager()
            .query_view(list)
            .await
            .expect("the stored list stands again");
        let ids: Vec<_> = shown.iter().map(|row| row["id"].as_string()).collect();
        assert_eq!(ids, [Some("gen-both:owner")]);
    }
    if own {
        joiner.notice_names(owner_type);
        for (entity, id, field) in [
            ("person", "person:pj", "email"),
            ("gen_own", "gen-own:r1", "title"),
        ] {
            joiner
                .run(
                    entity,
                    "set_field",
                    &[
                        ("id", id.into()),
                        ("field", field.into()),
                        ("value", "edited".into()),
                    ],
                )
                .await
                .expect("an own row takes an edit after the join");
            wanted.insert(id.to_string(), "edited".to_string());
        }
        joiner.comes_to_hold("after an edit", &wanted).await;
    }
    joiner.stop().await;

    let joiner = boot(own_dir.path()).await;
    joiner.comes_to_hold("one more start", &wanted).await;
    if own {
        joiner.line_names_the_person().await;
    }

    // No live link runs in this test, so the update is carried by hand. The
    // owner's session has not declared the joined types; its next start does.
    let update = joiner
        .global_document()
        .await
        .export_snapshot()
        .expect("an update");
    (owner.global_document().await.apply_update(&update)).expect("the owner takes the update");
    let persons = wanted.iter().filter(|(id, _)| id.starts_with("person:"));
    owner
        .comes_to_hold_at_least("the owner while it runs", &persons.collect())
        .await;
    owner.page("written-after-the-join").await;
    owner.shows_page("written-after-the-join").await;
    owner.stop().await;
    let owner = boot(owner_dir.path()).await;
    owner.comes_to_hold("the owner's next start", &wanted).await;
    owner.stop().await;
    joiner.stop().await;
}

fn on_a_runtime(own: bool, owner_type: bool) {
    tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(join(own, owner_type));
}

#[test]
fn a_join_to_an_owner_without_own_types_keeps_own_persons_and_types() {
    on_a_runtime(true, false);
}

/// Both hold a type of one name with other fields, too.
#[test]
fn a_join_to_an_owner_with_own_types_keeps_own_persons_and_types() {
    on_a_runtime(true, true);
}

#[test]
fn a_fresh_device_shows_the_owners_persons_and_types() {
    on_a_runtime(false, true);
}

/// Fixed case: one removal of one property, on a real session.
#[test]
fn a_property_removed_in_the_document_leaves_the_database() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
        .unwrap();
    runtime.block_on(async {
        let dir = tempfile::tempdir().unwrap();
        let device = boot(dir.path()).await;
        device.person("person:pj", "pj@example.org").await;
        let created = rows(&[&[("person:pj", "pj@example.org")]]);
        device.comes_to_hold("after the create", &created).await;
        let bare = device.whole_person("person:pj").await;
        for (value, stays) in [(Value::from("Bo"), true), (Value::REMOVED, false)] {
            let params = [
                ("id", "person:pj".into()),
                ("field", "nickname".into()),
                ("value", value),
            ];
            (device.run("person", "set_field", &params).await).expect("set a property");
            let mut shown = BTreeMap::new();
            for _ in 0..100 {
                shown = device.whole_person("person:pj").await;
                if (shown != bare) == stays {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            assert_eq!(shown != bare, stays, "{shown:?}");
        }
        device.stop().await;
    });
}

/// One device: what a person changed in an entry stays, however each session
/// ends. No session changes a line, so no pass over the lines saves the
/// document.
#[cfg(all(unix, feature = "crash-injection"))]
mod killed_sessions {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;

    use proptest::prelude::*;

    use super::*;

    /// Two columns and a property that the type does not declare.
    const FIELDS: [&str; 3] = ["email", "role", "nickname"];

    /// The folder and the edit of [`a_session_that_dies`].
    const DYING: [&str; 6] = [
        "HOLON_TEST_DYING_DIR",
        "HOLON_TEST_DYING_OP",
        "HOLON_TEST_DYING_ID",
        "HOLON_TEST_DYING_FIELD",
        "HOLON_TEST_DYING_TEXT",
        "HOLON_TEST_DYING_POINT",
    ];
    const ABORTED: i32 = 6;

    type Row = BTreeMap<&'static str, String>;

    /// A new text in one field. The first edit of a person creates the entry.
    #[derive(Debug, Clone, Copy)]
    struct Edit {
        person: usize,
        field: usize,
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    enum End {
        Stop,
        Kill,
    }

    #[derive(Debug, Clone, Copy)]
    enum Death {
        /// The document is saved, and the table does not have the edit.
        BeforeTheTable,
        AfterTheTable,
    }

    impl Death {
        const ALL: [Death; 2] = [Death::BeforeTheTable, Death::AfterTheTable];

        fn point(self) -> &'static str {
            match self {
                Death::BeforeTheTable => "typed_rows_saved",
                Death::AfterTheTable => "typed_rows_written",
            }
        }
    }

    #[derive(Debug, Clone)]
    struct Sitting {
        /// The document cannot be saved while the person makes this edit.
        unsaved: Option<Edit>,
        edits: Vec<Edit>,
        end: End,
        /// One more session makes this edit. Its process dies in the pass that
        /// writes the edit to the table.
        dies_with: Option<(Edit, Death)>,
    }

    fn edit() -> impl Strategy<Value = Edit> {
        (0..2usize, 0..FIELDS.len()).prop_map(|(person, field)| Edit { person, field })
    }

    fn sittings() -> impl Strategy<Value = Vec<Sitting>> {
        let end = prop_oneof![1 => Just(End::Stop), 2 => Just(End::Kill)];
        let edits = proptest::collection::vec(edit(), 1..4);
        let unsaved = proptest::option::weighted(0.25, edit());
        let death = proptest::sample::select(Death::ALL.to_vec());
        let dies_with = proptest::option::of((edit(), death));
        let sitting =
            (unsaved, edits, end, dies_with).prop_map(|(unsaved, edits, end, dies_with)| Sitting {
                unsaved,
                edits,
                end,
                dies_with,
            });
        proptest::collection::vec(sitting, 1..4)
    }

    fn id(person: usize) -> String {
        format!("person:p{person}")
    }

    /// The fields of a row that a person wrote, whether the properties are in
    /// their column or beside the others.
    fn written(row: &StorageEntity) -> Row {
        let mut all: BTreeMap<String, String> = BTreeMap::new();
        for (name, value) in row {
            match value {
                Value::Object(inner) if &**name == FieldSchema::OVERFLOW_PROPERTIES => {
                    for (key, value) in inner {
                        if let Value::String(text) = value {
                            all.insert(key.to_string(), text.clone());
                        }
                    }
                }
                Value::String(json) if &**name == FieldSchema::OVERFLOW_PROPERTIES => {
                    let inner: BTreeMap<String, serde_json::Value> =
                        serde_json::from_str(json).expect("the properties are an object");
                    for (key, value) in inner {
                        if let Some(text) = value.as_str() {
                            all.insert(key, text.to_string());
                        }
                    }
                }
                Value::String(text) => {
                    all.insert(name.to_string(), text.clone());
                }
                _ => {}
            }
        }
        (FIELDS.into_iter())
            .filter_map(|field| all.remove(field).map(|text| (field, text)))
            .collect()
    }

    impl Device {
        async fn written_in(&self, table: &str) -> BTreeMap<String, Row> {
            (self.engine.db_handle())
                .query(&format!("SELECT * FROM {table}"), Default::default())
                .await
                .expect("the persons")
                .iter()
                .filter_map(|row| match row.get("id") {
                    Some(Value::String(id)) if id.starts_with("person:p") => {
                        Some((id.clone(), written(row)))
                    }
                    _ => None,
                })
                .collect()
        }

        async fn written_in_the_document(&self) -> BTreeMap<String, Row> {
            let authority = (self.injector)
                .resolve_async::<dyn holon_core::TypeWriteAuthority>()
                .await;
            let types = (self.injector)
                .resolve_async::<holon_profiles::TypeRegistry>()
                .await;
            let person = types.get("person").expect("the type person");
            let mut all = BTreeMap::new();
            for id in [id(0), id(1)] {
                if let Some(row) = authority.read(&person, &id).await.expect("a read") {
                    all.insert(id, written(&row));
                }
            }
            all
        }

        /// The table, the rows of the screen and the document against `wanted`.
        async fn compare(&self, at: &str, wanted: &BTreeMap<String, Row>, red: &mut Vec<String>) {
            for table in ["person_raw", "person"] {
                let mut held = self.written_in(table).await;
                for _ in 0..100 {
                    if held == *wanted {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(100)).await;
                    held = self.written_in(table).await;
                }
                if held != *wanted {
                    red.push(format!("{at}: {table} holds {held:?}, wanted {wanted:?}"));
                }
            }
            let held = self.written_in_the_document().await;
            if held != *wanted {
                red.push(format!(
                    "{at}: the document holds {held:?}, wanted {wanted:?}"
                ));
            }
        }

        async fn write(
            &self,
            op: &str,
            id: &str,
            field: &str,
            text: &str,
        ) -> anyhow::Result<Option<Value>> {
            let edit = [("field", field.into()), ("value", text.into())];
            let new = [(field, text.into())];
            let named = [("id", id.into())];
            let rest = if op == "create" { &new[..] } else { &edit[..] };
            self.run("person", op, &[&named, rest].concat()).await
        }

        async fn make(
            &self,
            at: &str,
            edit: Edit,
            wanted: &mut BTreeMap<String, Row>,
            red: &mut Vec<String>,
        ) {
            let (id, field) = (id(edit.person), FIELDS[edit.field]);
            let value = format!("{field} of {at}");
            let done = self.write(op(wanted, &id), &id, field, &value).await;
            if let Err(e) = done {
                red.push(format!("{at}: {edit:?} is refused: {e:#}"));
            }
            wanted.entry(id).or_default().insert(field, value);
        }

        fn says_the_projection_failed(&self) -> bool {
            (self.bus.current().iter())
                .any(|c| matches!(c.reason, ConditionKind::SqlProjectionFailed(_)))
        }

        /// An edit while the document cannot be saved: a notice says so, and
        /// the rows do not show what is not on disk.
        async fn make_unsaved(
            &self,
            at: &str,
            edit: Edit,
            wanted: &mut BTreeMap<String, Row>,
            red: &mut Vec<String>,
        ) {
            let before = wanted.clone();
            let dir = self.store_dir();
            let aside = dir.with_extension("aside");
            std::fs::rename(&dir, &aside).expect("move the document folder away");
            std::fs::write(&dir, "a file in the way").expect("block the document folder");
            self.make(at, edit, wanted, red).await;
            for _ in 0..100 {
                if self.says_the_projection_failed() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            if !self.says_the_projection_failed() {
                red.push(format!(
                    "{at}: no notice says that the document is not saved"
                ));
            }
            let held = self.written_in("person_raw").await;
            if held != before {
                red.push(format!("{at}: person_raw shows the unsaved {held:?}"));
            }
            std::fs::remove_file(&dir).expect("free the document folder");
            std::fs::rename(&aside, &dir).expect("move the document folder back");
        }
    }

    fn op(wanted: &BTreeMap<String, Row>, id: &str) -> &'static str {
        if wanted.contains_key(id) {
            "set_field"
        } else {
            "create"
        }
    }

    /// Not a check of its own: the session that dies, in its own process.
    #[test]
    fn a_session_that_dies() {
        let Ok(dir) = std::env::var(DYING[0]) else {
            return;
        };
        let [op, id, field, text, point] =
            [1, 2, 3, 4, 5].map(|n| std::env::var(DYING[n]).unwrap());
        let death = (Death::ALL.into_iter()).find(|death| death.point() == point);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            let device = boot(Path::new(&dir)).await;
            holon_filesystem::crash_injection::arm(death.expect("a point").point());
            device
                .write(&op, &id, &field, &text)
                .await
                .expect("a write");
            tokio::time::sleep(Duration::from_secs(60)).await;
        });
    }

    fn die_with(dir: &Path, edit: [&str; 4], death: Death) {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_join_keeps_persons_and_types::killed_sessions::a_session_that_dies",
                "--nocapture",
            ])
            .env(DYING[0], dir)
            .envs(DYING[1..].iter().zip(edit))
            .env(DYING[5], death.point())
            .output()
            .expect("a process");
        assert_eq!(
            out.status.signal(),
            Some(ABORTED),
            "{}\n{}",
            String::from_utf8_lossy(&out.stdout),
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Every difference between what the person wrote and what is there.
    async fn differences(sittings: &[Sitting]) -> Vec<String> {
        let dir = tempfile::tempdir().unwrap();
        let mut wanted = BTreeMap::new();
        let mut red = Vec::new();
        for (n, sitting) in sittings.iter().enumerate() {
            let device = boot(dir.path()).await;
            device
                .compare(&format!("start {n}"), &wanted, &mut red)
                .await;
            let at = format!("session {n}");
            if let Some(edit) = sitting.unsaved {
                let at = format!("{at}, unsaved edit");
                device.make_unsaved(&at, edit, &mut wanted, &mut red).await;
            }
            for (nth, edit) in sitting.edits.iter().enumerate() {
                let at = format!("{at}, edit {nth}");
                device.make(&at, *edit, &mut wanted, &mut red).await;
            }
            device.compare(&at, &wanted, &mut red).await;
            match sitting.end {
                End::Stop => device.stop().await,
                End::Kill => {
                    let killed = holon_app::kill_session(&device.injector).await;
                    killed.expect("a kill");
                    drop(device);
                }
            }
            if let Some((edit, death)) = sitting.dies_with {
                let (id, field) = (id(edit.person), FIELDS[edit.field]);
                let text = format!("{field} of the dead session {n}");
                die_with(dir.path(), [op(&wanted, &id), &id, field, &text], death);
                wanted.entry(id).or_default().insert(field, text);
            }
        }
        let device = boot(dir.path()).await;
        device.compare("the last start", &wanted, &mut red).await;
        device.stop().await;
        red
    }

    fn sitting(person: usize, field: usize, end: End) -> Sitting {
        Sitting {
            unsaved: None,
            edits: vec![Edit { person, field }],
            end,
            dies_with: None,
        }
    }

    #[test]
    fn a_changed_entry_outlives_a_killed_session() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let fixed = [
            // The document has a change and a new entry, the table has neither.
            vec![
                Sitting {
                    dies_with: Some((
                        Edit {
                            person: 0,
                            field: 1,
                        },
                        Death::BeforeTheTable,
                    )),
                    ..sitting(0, 0, End::Stop)
                },
                Sitting {
                    dies_with: Some((
                        Edit {
                            person: 1,
                            field: 0,
                        },
                        Death::BeforeTheTable,
                    )),
                    ..sitting(0, 2, End::Stop)
                },
            ],
            // One field is changed before the kill and another one after it.
            vec![
                Sitting {
                    dies_with: Some((
                        Edit {
                            person: 0,
                            field: 1,
                        },
                        Death::AfterTheTable,
                    )),
                    ..sitting(0, 0, End::Stop)
                },
                sitting(0, 0, End::Stop),
            ],
            // A new entry and nothing else, and no edit after it.
            vec![Sitting {
                dies_with: Some((
                    Edit {
                        person: 1,
                        field: 0,
                    },
                    Death::AfterTheTable,
                )),
                ..sitting(0, 0, End::Stop)
            }],
            // The same after a session that was killed, too.
            vec![Sitting {
                dies_with: Some((
                    Edit {
                        person: 1,
                        field: 0,
                    },
                    Death::AfterTheTable,
                )),
                ..sitting(0, 0, End::Kill)
            }],
            // The save fails, and the next edit comes when it works again.
            vec![Sitting {
                unsaved: Some(Edit {
                    person: 0,
                    field: 0,
                }),
                ..sitting(1, 1, End::Kill)
            }],
        ];
        let mut red = Vec::new();
        for case in &fixed {
            for difference in runtime.block_on(differences(case)) {
                red.push(format!("{case:?}\n  {difference}"));
            }
        }
        assert!(red.is_empty(), "{}", red.join("\n"));
        let config = proptest::test_runner::Config {
            failure_persistence: None,
            max_shrink_iters: 8,
            ..proptest::test_runner::Config::with_cases(8)
        };
        let result = proptest::test_runner::TestRunner::new(config).run(&sittings(), |sittings| {
            let red = runtime.block_on(differences(&sittings));
            prop_assert!(red.is_empty(), "{}", red.join("\n"));
            Ok(())
        });
        if let Err(red) = result {
            panic!("{red}");
        }
    }
}

/// One column of an own type.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Column {
    Text,
    TextWithDefault,
    WholeWithDefault,
    RealWithDefault,
    Count,
    CountWithDefault,
}

impl Column {
    const ALL: [Column; 6] = [
        Column::Text,
        Column::TextWithDefault,
        Column::WholeWithDefault,
        Column::RealWithDefault,
        Column::Count,
        Column::CountWithDefault,
    ];

    fn schema(self, name: &str) -> FieldSchema {
        let count = || {
            let format = serde_json::from_str("\"tsl_count\"").expect("a known format");
            FieldSchema {
                format: Some(format),
                ..FieldSchema::new(name, "TEXT").nullable()
            }
        };
        match self {
            Column::Text => FieldSchema::new(name, "TEXT").nullable(),
            Column::TextWithDefault => FieldSchema::new(name, "TEXT").default_value("'it''s'"),
            Column::WholeWithDefault => FieldSchema::new(name, "INTEGER").default_value("7"),
            Column::RealWithDefault => FieldSchema::new(name, "REAL").default_value("-1.5"),
            Column::Count => count(),
            Column::CountWithDefault => count().default_value("5"),
        }
    }

    fn written(self) -> Value {
        match self {
            Column::Text | Column::TextWithDefault => "written".into(),
            Column::WholeWithDefault => Value::Integer(3),
            Column::RealWithDefault => Value::Float(2.25),
            Column::Count | Column::CountWithDefault => "3".into(),
        }
    }

    /// The SQL of a value that no row of the document has.
    fn altered(self) -> &'static str {
        match self {
            Column::Text | Column::TextWithDefault => "'altered'",
            Column::WholeWithDefault => "11",
            Column::RealWithDefault => "0.75",
            Column::Count | Column::CountWithDefault => "'11'",
        }
    }

    /// What the database shows of a cell that the person wrote, or did not.
    fn shown(self, is_written: bool) -> String {
        if is_written {
            return shown(&self.written());
        }
        match self {
            Column::Text | Column::Count => shown(&Value::Null),
            Column::TextWithDefault => "it's".to_string(),
            Column::WholeWithDefault => "7".to_string(),
            Column::RealWithDefault => "-1.5".to_string(),
            Column::CountWithDefault => "5".to_string(),
        }
    }
}

fn shown(cell: &Value) -> String {
    match cell {
        Value::Null => "nothing".to_string(),
        Value::String(text) => text.clone(),
        Value::Quantity(cell) => cell.original().to_string(),
        Value::Integer(n) => n.to_string(),
        Value::Float(n) => n.to_string(),
        other => format!("{other:?}"),
    }
}

/// Which columns the person fills, and whether the row has a property too.
type Written = (Vec<bool>, bool);

#[derive(Debug, Clone)]
enum Later {
    Stays,
    Goes,
    IsMadeAgain(Written),
}

#[derive(Debug, Clone)]
struct OwnType {
    columns: Vec<Column>,
    /// The type has the column in which the storage stamps each write.
    is_stamped: bool,
    rows: Vec<(Written, Later)>,
}

/// The database at the last start, compared with the document.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Database {
    Kept,
    Lost,
    /// As it stood after the first session.
    Older,
}

/// What another version of Holon stored that this one cannot show.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Foreign {
    NoRow,
    PersonOfUnknownShape,
    PersonThatTheDatabaseRefuses,
    TypeWithoutName,
}

impl Foreign {
    const ALL: [Foreign; 4] = [
        Foreign::NoRow,
        Foreign::PersonOfUnknownShape,
        Foreign::PersonThatTheDatabaseRefuses,
        Foreign::TypeWithoutName,
    ];

    fn store(self, txn: &holon_loro::WriteTxn) -> anyhow::Result<()> {
        let persons = txn.get_map("entity:person");
        match self {
            Foreign::NoRow => {}
            Foreign::PersonOfUnknownShape => persons.insert("foreign", "a text and no map")?,
            Foreign::PersonThatTheDatabaseRefuses => persons
                .ensure_mergeable_map("foreign")?
                .insert("task_state", "a state without its category")?,
            Foreign::TypeWithoutName => txn
                .get_map("entity:no name")
                .ensure_mergeable_map("foreign")?
                .insert("email", "foreign@example.org")?,
        }
        Ok(())
    }

    fn named_as(self) -> Option<&'static str> {
        match self {
            Foreign::NoRow => None,
            Foreign::PersonOfUnknownShape => Some("person/foreign"),
            Foreign::PersonThatTheDatabaseRefuses => Some("person:foreign"),
            Foreign::TypeWithoutName => Some("entity:no name"),
        }
    }
}

/// What somebody else did to one row of a table that the last start finds.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Alter {
    Cell(usize),
    Property,
    Gone,
    /// A row that the person deleted stands in its table again.
    IsBack,
    /// One more row, which the document has never known, in the table that the
    /// number of the row names: of an own type, of the persons, or of
    /// [`OUTSIDE`]. The document can be without any entry of that type.
    TooMany {
        /// The person makes this entry again after the start.
        made_again: bool,
    },
}

/// Types whose rows never go through the document.
const OUTSIDE: [&str; 2] = ["gen_served", "gen_feed"];

#[derive(Debug, Clone)]
struct Life {
    /// The sessions add persons.
    persons: bool,
    types: Vec<OwnType>,
    /// With [`Database::Kept`]: the row, counted over all of them, and what
    /// happens to it.
    altered: Vec<(usize, Alter)>,
    database: Database,
    foreign: Foreign,
}

fn life() -> impl Strategy<Value = Life> {
    let written = |columns: usize| {
        (
            proptest::collection::vec(any::<bool>(), columns),
            any::<bool>(),
        )
    };
    let own_type = proptest::collection::vec(proptest::sample::select(Column::ALL.to_vec()), 1..5)
        .prop_flat_map(move |columns| {
            let later = prop_oneof![
                1 => Just(Later::Stays),
                1 => Just(Later::Goes),
                2 => written(columns.len()).prop_map(Later::IsMadeAgain),
            ];
            let rows = proptest::collection::vec((written(columns.len()), later), 0..4);
            (Just(columns), any::<bool>(), rows)
        })
        .prop_map(|(columns, is_stamped, rows)| OwnType {
            columns,
            is_stamped,
            rows,
        });
    let database = prop_oneof![
        3 => Just(Database::Kept),
        2 => Just(Database::Lost),
        2 => Just(Database::Older),
    ];
    let alter = prop_oneof![
        4 => (0..4usize).prop_map(Alter::Cell),
        1 => Just(Alter::Property),
        1 => Just(Alter::Gone),
        2 => Just(Alter::IsBack),
        2 => any::<bool>().prop_map(|made_again| Alter::TooMany { made_again }),
    ];
    (
        any::<bool>(),
        proptest::collection::vec(own_type, 0..3),
        proptest::collection::vec((0..8usize, alter), 0..5),
        database,
        proptest::sample::select(Foreign::ALL.to_vec()),
    )
        .prop_map(|(persons, types, altered, database, foreign)| Life {
            persons,
            types,
            altered,
            database,
            foreign,
        })
}

impl Life {
    fn stamped_tables(&self) -> Vec<String> {
        let types = self.types.iter().enumerate();
        types
            .filter(|(_, own)| own.is_stamped)
            .map(|(of, _)| format!("gen_{of}_raw"))
            .collect()
    }

    /// The rows of own types that the person deleted.
    fn deleted(&self) -> Vec<(usize, usize)> {
        let rows = (self.types.iter().enumerate()).flat_map(|(of, own)| {
            own.rows
                .iter()
                .enumerate()
                .map(move |(n, row)| (of, n, row))
        });
        rows.filter(|(_, _, (_, later))| matches!(later, Later::Goes))
            .map(|(of, n, _)| (of, n))
            .collect()
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Holder {
    /// The own type and the number of the row in it.
    Own(usize, usize),
    Person,
    Outside(&'static str),
}

/// A row that only a table has.
struct OnlyHere {
    id: String,
    holder: Holder,
    made_again: bool,
}

const MARK: &str = "marked-by-the-test";

type Shown = BTreeMap<String, Vec<String>>;

fn row_shown(columns: &[Column], (cells, has_property): &Written) -> Vec<String> {
    let property = if *has_property { "Bo" } else { "" };
    (columns.iter().zip(cells))
        .map(|(column, is_written)| column.shown(*is_written))
        .chain([property.to_string()])
        .collect()
}

impl Device {
    async fn typed_row(&self, of: usize, n: usize, columns: &[Column], row: &Written) {
        let id = format!("gen-{of}:{n}");
        let names: Vec<_> = (0..columns.len()).map(|c| format!("c{c}")).collect();
        let mut params = vec![("id", id.as_str().into())];
        for (c, column) in columns.iter().enumerate().filter(|(c, _)| row.0[*c]) {
            params.push((names[c].as_str(), column.written()));
        }
        if row.1 {
            params.push(("nickname", "Bo".into()));
        }
        let params = params.into_iter().map(|(k, v)| (k.into(), v)).collect();
        let entity = EntityName::new(format!("gen_{of}"));
        // As a person's write goes: with the engine's stamp.
        (self.engine)
            .execute_operation(&entity, "create", params, holon_api::OpOrigin::User)
            .await
            .expect("create a typed row");
    }

    async fn all_shown(&self, life: &Life) -> Shown {
        let db = self.engine.db_handle();
        let mut all = Shown::new();
        let persons = db.query("SELECT id, email FROM person", Default::default());
        for row in persons.await.expect("the persons") {
            let twice = all.insert(shown(&row["id"]), vec![shown(&row["email"])]);
            assert_eq!(twice, None, "a person is shown twice");
        }
        for (of, own) in life.types.iter().enumerate() {
            let sql = format!("SELECT * FROM gen_{of}");
            for row in db.query(&sql, Default::default()).await.expect("the rows") {
                let cells = (0..own.columns.len()).map(|c| shown(&row[format!("c{c}").as_str()]));
                let properties = format!("{:?}", row.get("properties"));
                let property = if properties.contains("Bo") { "Bo" } else { "" };
                let cells = cells.chain([property.to_string()]).collect();
                let twice = all.insert(shown(&row["id"]), cells);
                assert_eq!(twice, None, "a row is shown twice");
            }
        }
        all
    }

    async fn sql(&self, sql: &str) {
        let done = self.engine.db_handle().execute(sql, vec![]).await;
        done.unwrap_or_else(|e| panic!("{sql}: {e:#}"));
    }

    /// Alters the tables behind the document's back and marks every row of the
    /// stamped types, so that a later write shows. Returns the rows of these
    /// types that differ now, and all rows that only a table has.
    async fn alter(&self, life: &Life, wanted: &Shown) -> (HashSet<String>, Vec<OnlyHere>) {
        let (mut differ, mut too_many) = (HashSet::new(), Vec::new());
        let (deleted, mut back) = (life.deleted(), HashSet::new());
        let ids: Vec<&String> = wanted.keys().collect();
        for (n, (row, alter)) in life.altered.iter().enumerate() {
            if let Alter::TooMany { made_again } = alter {
                let of = row % (life.types.len() + 1 + OUTSIDE.len());
                let (id, table, holder) = match of.checked_sub(life.types.len()) {
                    None => {
                        let id = format!("gen-{of}:{}", 100 + n);
                        (id, format!("gen_{of}"), Holder::Own(of, 100 + n))
                    }
                    Some(0) => (format!("person:{n}"), "person".into(), Holder::Person),
                    Some(outside) => {
                        let name = OUTSIDE[outside - 1];
                        let id = format!("{}:{n}", EntityName::new(name).as_str());
                        (id, name.to_string(), Holder::Outside(name))
                    }
                };
                self.sql(&format!("INSERT INTO {table}_raw (id) VALUES ('{id}')"))
                    .await;
                too_many.push(OnlyHere {
                    id,
                    holder,
                    made_again: *made_again,
                });
                continue;
            }
            if ids.is_empty() {
                continue;
            }
            let id = ids[row % ids.len()];
            let of: Option<usize> = id
                .strip_prefix("gen-")
                .map(|rest| rest.split_once(':').unwrap().0.parse().unwrap());
            let table = of.map_or("person_raw".into(), |of| format!("gen_{of}_raw"));
            let is_stamped = of.is_some_and(|of| life.types[of].is_stamped);
            let change = match (alter, of) {
                (Alter::Cell(c), Some(of)) => {
                    let columns = &life.types[of].columns;
                    let c = c % columns.len();
                    format!("c{c} = {}", columns[c].altered())
                }
                (Alter::Cell(_) | Alter::Property, None) => "email = 'altered'".into(),
                (Alter::Property, Some(_)) => {
                    r#"properties = '{"nickname":"altered"}'"#.to_string()
                }
                (Alter::Gone, _) => {
                    self.sql(&format!("DELETE FROM {table} WHERE id = '{id}'"))
                        .await;
                    differ.extend(is_stamped.then(|| id.clone()));
                    continue;
                }
                (Alter::IsBack, _) => {
                    let row = deleted.get(row % deleted.len().max(1));
                    if let Some((of, n)) = row.filter(|row| back.insert(**row)) {
                        self.sql(&format!(
                            "INSERT INTO gen_{of}_raw (id) VALUES ('gen-{of}:{n}')"
                        ))
                        .await;
                    }
                    continue;
                }
                (Alter::TooMany { .. }, _) => unreachable!("it alters no row"),
            };
            self.sql(&format!("UPDATE {table} SET {change} WHERE id = '{id}'"))
                .await;
            differ.extend(is_stamped.then(|| id.clone()));
        }
        let mark = holon_api::ChangeOrigin::Local {
            operation_id: Some(MARK.into()),
            trace_id: None,
        };
        for table in life.stamped_tables() {
            self.sql(&format!(
                "UPDATE {table} SET _change_origin = '{}'",
                mark.to_json()
            ))
            .await;
        }
        (differ, too_many)
    }

    /// The rows written since [`Device::alter`].
    async fn written_since(&self, life: &Life) -> HashSet<String> {
        let mut written = HashSet::new();
        for table in life.stamped_tables() {
            let sql = format!("SELECT id FROM {table} WHERE _change_origin NOT LIKE '%{MARK}%'");
            let rows = self.engine.db_handle().query(&sql, Default::default());
            written.extend(
                rows.await
                    .expect("the rows")
                    .iter()
                    .map(|r| shown(&r["id"])),
            );
        }
        written
    }

    async fn comes_to_show(&self, at: &str, life: &Life, wanted: &Shown) {
        let mut all = Shown::new();
        for _ in 0..50 {
            all = self.all_shown(life).await;
            if all == *wanted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "{at}: the database shows {all:?}, wanted {wanted:?}; failed steps {:?}",
            self.session.boot_report().failed()
        );
    }

    /// The entries that each notice about rows of this device alone lists.
    fn noticed(&self) -> Vec<Vec<String>> {
        let conditions = self.bus.current().into_iter();
        conditions
            .filter_map(|c| match c.reason {
                ConditionKind::EntriesOnlyInDatabase { ids } => Some(ids),
                _ => None,
            })
            .collect()
    }

    async fn comes_to_notice(&self, at: &str, only_here: &[&OnlyHere]) {
        let mut ids: Vec<String> = only_here.iter().map(|row| row.id.clone()).collect();
        ids.sort();
        let wanted = Vec::from_iter((!ids.is_empty()).then_some(ids));
        for _ in 0..50 {
            if self.noticed() == wanted {
                return;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        panic!(
            "{at}: the notices list {:?}, wanted {wanted:?}",
            self.noticed()
        );
    }

    /// The start names the entry of another version, once, and nothing else.
    fn failed_only_at(&self, foreign: Foreign) {
        let failed = format!("{:?}", self.session.boot_report().failed());
        match foreign.named_as() {
            Some(name) => assert_eq!(
                failed.matches(name).count(),
                1,
                "the start names the entry that it does not show, once: {failed}"
            ),
            None => assert_eq!(failed, "[]"),
        }
    }
}

fn database_files(dir: &Path) -> Vec<PathBuf> {
    std::fs::read_dir(dir)
        .expect("the device's folder")
        .map(|entry| entry.expect("an entry").path())
        .filter(|path| {
            let name = path.file_name().expect("a name").to_string_lossy();
            path.is_file() && name.starts_with("holon.db")
        })
        .collect()
}

/// The session in which the person declares the types and writes the rows.
async fn first_session(dir: &Path, life: &Life) -> (Device, Shown) {
    let device = boot(dir).await;
    let mut wanted = Shown::new();
    if life.persons {
        device.person("person:first", "first@example.org").await;
        wanted.insert("person:first".into(), vec!["first@example.org".into()]);
    }
    let [served, feed] = OUTSIDE.map(|name| runtime_type(name, &[]));
    device
        .declare_type(&TypeDefinition {
            write_authority: holon_api::WriteAuthority::Integration("gen".into()),
            ..served
        })
        .await;
    device
        .declare_type(&TypeDefinition {
            source: holon_api::TypeSource::McpProvider("gen".into()),
            ..feed
        })
        .await;
    for (of, own) in life.types.iter().enumerate() {
        let mut def = runtime_type(&format!("gen_{of}"), &[]);
        let columns = own.columns.iter().enumerate();
        def.fields
            .extend(columns.map(|(c, column)| column.schema(&format!("c{c}"))));
        let stamp = FieldSchema::new(holon_api::CHANGE_ORIGIN_COLUMN, "TEXT").nullable();
        def.fields.extend(own.is_stamped.then_some(stamp));
        device.declare_type(&def).await;
        for (n, (row, _)) in own.rows.iter().enumerate() {
            device.typed_row(of, n, &own.columns, row).await;
            wanted.insert(format!("gen-{of}:{n}"), row_shown(&own.columns, row));
        }
    }
    device
        .comes_to_show("the first session", life, &wanted)
        .await;
    (device, wanted)
}

async fn check_life(life: Life) {
    let (dir, aside) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
    let (device, mut wanted) = first_session(dir.path(), &life).await;
    device.stop().await;
    for file in database_files(dir.path()) {
        std::fs::copy(&file, aside.path().join(file.file_name().unwrap())).expect("a copy");
    }

    let device = boot(dir.path()).await;
    device
        .global_document()
        .await
        .with_write(holon_loro::WriteOrigin::BlockOps, |txn| {
            life.foreign.store(txn)
        })
        .expect("the entry of another version");
    for (of, own) in life.types.iter().enumerate() {
        for (n, (_, later)) in own.rows.iter().enumerate() {
            let id = format!("gen-{of}:{n}");
            if matches!(later, Later::Stays) {
                continue;
            }
            device
                .run(
                    &format!("gen_{of}"),
                    "delete",
                    &[("id", id.as_str().into())],
                )
                .await
                .expect("delete a typed row");
            wanted.remove(&id);
            if let Later::IsMadeAgain(row) = later {
                device.typed_row(of, n, &own.columns, row).await;
                wanted.insert(id, row_shown(&own.columns, row));
            }
        }
    }
    if life.persons {
        device.person("person:later", "later@example.org").await;
        wanted.insert("person:later".into(), vec!["later@example.org".into()]);
    }
    device
        .comes_to_show("the second session", &life, &wanted)
        .await;
    device.page("after-the-rows").await;
    device.shows_page("after-the-rows").await;
    let altered = match life.database {
        Database::Kept => Some(device.alter(&life, &wanted).await),
        Database::Lost | Database::Older => None,
    };
    device.stop().await;

    if life.database != Database::Kept {
        for file in database_files(dir.path()) {
            std::fs::remove_file(file).expect("the database goes");
        }
    }
    if life.database == Database::Older {
        for file in database_files(aside.path()) {
            std::fs::copy(&file, dir.path().join(file.file_name().unwrap())).expect("the copy");
        }
    }

    let device = boot(dir.path()).await;
    let (differ, only_here) = altered.unzip();
    let (outside, only_here): (Vec<_>, Vec<_>) = only_here
        .unwrap_or_default()
        .into_iter()
        .partition(|row| matches!(row.holder, Holder::Outside(_)));
    for row in &only_here {
        let cells = match row.holder {
            Holder::Own(of, _) => {
                let columns = &life.types[of].columns;
                row_shown(columns, &(vec![false; columns.len()], false))
            }
            Holder::Person => vec![shown(&Value::Null)],
            Holder::Outside(_) => unreachable!("they are apart"),
        };
        wanted.insert(row.id.clone(), cells);
    }
    device.comes_to_show("the last start", &life, &wanted).await;
    if let Some(differ) = differ {
        assert_eq!(
            device.written_since(&life).await,
            differ,
            "the start writes the rows that differ and no other"
        );
    }
    device.failed_only_at(life.foreign);
    let mut left: Vec<&OnlyHere> = only_here.iter().collect();
    device.comes_to_notice("the last start", &left).await;
    for name in OUTSIDE {
        // Only the database defines a type that an integration writes.
        if name == "gen_served" && life.database == Database::Lost {
            continue;
        }
        let (sql, holder) = (format!("SELECT id FROM {name}"), Holder::Outside(name));
        let held = device.engine.db_handle().query(&sql, Default::default());
        let held: HashSet<_> = (held.await.expect("the rows").iter())
            .map(|row| shown(&row["id"]))
            .collect();
        let wanted = outside.iter().filter(|row| row.holder == holder);
        let wanted: HashSet<_> = wanted.map(|row| row.id.clone()).collect();
        assert_eq!(held, wanted, "the start leaves the rows of {name}");
    }
    for row in only_here.iter().filter(|row| row.made_again) {
        let cells = match row.holder {
            Holder::Own(of, n) => {
                let columns = &life.types[of].columns;
                let written = (vec![true; columns.len()], true);
                device.typed_row(of, n, columns, &written).await;
                row_shown(columns, &written)
            }
            Holder::Person => {
                device.person(&row.id, "again@example.org").await;
                vec!["again@example.org".into()]
            }
            Holder::Outside(_) => unreachable!("they are apart"),
        };
        wanted.insert(row.id.clone(), cells);
        left.retain(|other| other.id != row.id);
        device.comes_to_notice("an entry made again", &left).await;
    }
    device
        .comes_to_show("the entries made again", &life, &wanted)
        .await;
    device.shows_page("after-the-rows").await;
    device.stop().await;

    if !only_here.is_empty() {
        let device = boot(dir.path()).await;
        device.comes_to_show("one more start", &life, &wanted).await;
        device.failed_only_at(life.foreign);
        device.comes_to_notice("one more start", &left).await;
        device.stop().await;
    }
}

/// The person made a row again with less, and the database is from before that.
fn a_row_made_again_with_less(foreign: Foreign) -> Life {
    let columns = Column::ALL.to_vec();
    let all = vec![true; columns.len()];
    let none = vec![false; columns.len()];
    Life {
        persons: true,
        types: vec![OwnType {
            columns,
            is_stamped: false,
            rows: vec![((all, true), Later::IsMadeAgain((none, false)))],
        }],
        altered: Vec::new(),
        database: Database::Older,
        foreign,
    }
}

/// In one table: a row for each column that is altered, one for the property,
/// one that is gone, one that nobody touched, a deleted one that is back, and
/// two that the document has never known. One more of these is a person.
fn each_kind_of_alteration() -> Life {
    let columns = Column::ALL.to_vec();
    let kinds: Vec<Alter> = (0..columns.len())
        .map(Alter::Cell)
        .chain([Alter::Property, Alter::Gone])
        .collect();
    let written = (vec![true; columns.len()], true);
    let untouched = kinds.len();
    let mut rows = vec![(written.clone(), Later::Stays); untouched + 1];
    rows.push((written, Later::Goes));
    Life {
        persons: true,
        types: vec![OwnType {
            columns,
            is_stamped: true,
            rows,
        }],
        altered: (kinds.into_iter().enumerate())
            .chain([
                (0, Alter::IsBack),
                (0, Alter::TooMany { made_again: false }),
                (0, Alter::TooMany { made_again: true }),
                (1, Alter::TooMany { made_again: true }),
            ])
            .collect(),
        database: Database::Kept,
        foreign: Foreign::NoRow,
    }
}

/// The document has no typed entry at all: three rows of persons, one row in
/// each other table.
fn rows_from_before_the_document() -> Life {
    let made_again = [false, true, false, false, false, false];
    let tables = [1, 1, 1, 0, 2, 3];
    Life {
        persons: false,
        types: vec![OwnType {
            columns: vec![Column::Text],
            is_stamped: false,
            rows: Vec::new(),
        }],
        altered: (tables.into_iter().zip(made_again))
            .map(|(table, made_again)| (table, Alter::TooMany { made_again }))
            .collect(),
        database: Database::Kept,
        foreign: Foreign::NoRow,
    }
}

fn fixed_lives() -> Vec<Life> {
    let mut lives = Vec::from(Foreign::ALL.map(a_row_made_again_with_less));
    lives.push(each_kind_of_alteration());
    lives.push(rows_from_before_the_document());
    lives.push(Life {
        persons: false,
        types: Vec::new(),
        altered: Vec::new(),
        database: Database::Lost,
        foreign: Foreign::NoRow,
    });
    lives.push(Life {
        altered: Vec::new(),
        ..each_kind_of_alteration()
    });
    lives
}

/// One life starts a device three or four times, so each test has four lives.
mod each_start_shows_the_typed_rows_of_the_document {
    use super::check_life;
    use super::fixed_lives;
    use super::life;

    const LIVES: usize = 4;

    fn fixed(part: usize) {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let lives = fixed_lives();
        assert_eq!(lives.len(), 2 * LIVES, "each fixed life is in a part");
        for life in lives.into_iter().skip(part * LIVES).take(LIVES) {
            runtime.block_on(check_life(life));
        }
    }

    /// Each call has a random seed of its own.
    fn drawn() {
        let config = proptest::test_runner::Config {
            failure_persistence: None,
            max_shrink_iters: 12,
            ..proptest::test_runner::Config::with_cases(LIVES as u32)
        };
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let result = proptest::test_runner::TestRunner::new(config).run(&life(), |life| {
            runtime.block_on(check_life(life));
            Ok(())
        });
        if let Err(red) = result {
            panic!("{red}");
        }
    }

    #[test]
    fn fixed_1() {
        fixed(0);
    }

    #[test]
    fn fixed_2() {
        fixed(1);
    }

    #[test]
    fn drawn_1() {
        drawn();
    }

    #[test]
    fn drawn_2() {
        drawn();
    }

    #[test]
    fn drawn_3() {
        drawn();
    }
}

/// Starts that a kill ends, each in a process of its own.
#[cfg(all(unix, feature = "crash-injection"))]
mod killed_starts {
    use std::os::unix::process::ExitStatusExt;
    use std::process::Command;

    use super::*;

    const DIR: &str = "HOLON_TEST_KILLED_START_DIR";
    const PLACES: &str = "HOLON_TEST_KILLED_START_PLACES";
    const AT_THE_WRITE: &str = "at the write";
    const ABORTED: i32 = 6;

    #[derive(Debug, Clone)]
    struct Kills {
        life: Life,
        /// A session before them is killed as soon as the database has the
        /// person that it adds.
        session: bool,
        /// A join replaced the own types, so the start step makes their tables
        /// again.
        replaced: bool,
        /// How many places of the start step each killed start passes.
        starts: Vec<usize>,
    }

    fn kills() -> impl Strategy<Value = Kills> {
        let starts = proptest::collection::vec(0..8usize, 0..3);
        (life(), any::<bool>(), any::<bool>(), starts).prop_map(
            |(life, session, replaced, starts)| Kills {
                life: Life {
                    foreign: Foreign::NoRow,
                    ..life
                },
                session,
                replaced,
                starts,
            },
        )
    }

    /// Not a check of its own: the session that dies, in a process of its own.
    #[test]
    fn a_session_that_dies() {
        let Ok(dir) = std::env::var(DIR) else {
            return;
        };
        let places = std::env::var(PLACES).unwrap();
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(async {
            if places != AT_THE_WRITE {
                holon_filesystem::crash_injection::die_after(places.parse().unwrap());
            }
            let device = boot(Path::new(&dir)).await;
            if places == AT_THE_WRITE {
                holon_filesystem::crash_injection::die_after(0);
                device.person("person:last", "last@example.org").await;
                tokio::time::sleep(Duration::from_secs(20)).await;
            }
            device.stop().await;
        });
    }

    /// Whether the session died.
    fn session_that_dies(dir: &Path, places: &str) -> bool {
        let out = Command::new(std::env::current_exe().unwrap())
            .args([
                "--exact",
                "a_join_keeps_persons_and_types::killed_starts::a_session_that_dies",
                "--nocapture",
            ])
            .env(DIR, dir)
            .env(PLACES, places)
            .output()
            .expect("a process");
        let text = String::from_utf8_lossy(&out.stdout);
        let ended = out.status.success() && text.contains("1 passed");
        assert!(
            ended || out.status.signal() == Some(ABORTED),
            "{places}: {:?}\n{text}\n{}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
        !ended
    }

    /// Returns how many starts died.
    async fn check(kills: &Kills) -> usize {
        let dir = tempfile::tempdir().unwrap();
        let (device, mut wanted) = first_session(dir.path(), &kills.life).await;
        let owed = device
            .store_dir()
            .join(holon_loro::loro_sync_controller::TYPED_ROWS_OWED);
        device.stop().await;
        if kills.session {
            assert!(session_that_dies(dir.path(), AT_THE_WRITE));
            wanted.insert("person:last".into(), vec!["last@example.org".into()]);
        }
        if kills.life.database != Database::Kept {
            for file in database_files(dir.path()) {
                std::fs::remove_file(file).expect("the database goes");
            }
        }
        if kills.replaced {
            let types: Vec<_> = (0..kills.life.types.len())
                .map(|of| format!("gen_{of}"))
                .collect();
            let joined = holon_loro::loro_entity_operations::TypedReimport {
                replaced_types: types,
                ..Default::default()
            };
            std::fs::write(owed, serde_json::to_vec(&joined).unwrap()).expect("the types");
        }
        let mut died = 0;
        for places in &kills.starts {
            died += usize::from(session_that_dies(dir.path(), &places.to_string()));
        }
        let device = boot(dir.path()).await;
        let at = "the start after the kills";
        device.comes_to_show(at, &kills.life, &wanted).await;
        assert_eq!(format!("{:?}", device.session.boot_report().failed()), "[]");
        device.page("after-the-kills").await;
        device.shows_page("after-the-kills").await;
        device.stop().await;
        died
    }

    fn fixed(database: Database, session: bool, starts: Vec<usize>) -> Kills {
        Kills {
            life: Life {
                database,
                ..a_row_made_again_with_less(Foreign::NoRow)
            },
            session,
            replaced: true,
            starts,
        }
    }

    #[test]
    fn a_start_after_a_kill_shows_every_typed_row_once() {
        let runtime = tokio::runtime::Runtime::new().unwrap();
        runtime.block_on(check(&fixed(Database::Lost, true, vec![])));
        for database in [Database::Kept, Database::Lost] {
            let died = runtime.block_on(check(&fixed(database, false, (0..6).collect())));
            assert_eq!(died, 6, "the start step has six places with one own type");
        }
        let config = proptest::test_runner::Config {
            failure_persistence: None,
            max_shrink_iters: 8,
            ..proptest::test_runner::Config::with_cases(8)
        };
        let result = proptest::test_runner::TestRunner::new(config).run(&kills(), |kills| {
            runtime.block_on(check(&kills));
            Ok(())
        });
        if let Err(red) = result {
            panic!("{red}");
        }
    }
}
