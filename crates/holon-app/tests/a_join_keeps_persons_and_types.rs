//! What this device held before it joined another one is on both devices after
//! it, or stands in the notice: persons, types declared at runtime, their rows.
//!
//! Fixed cases, because each boots four real sessions.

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
            .chain(
                fields
                    .iter()
                    .map(|field| FieldSchema::new(*field, "TEXT").nullable()),
            )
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
        let def = serde_json::to_string(&runtime_type(name, fields)).expect("serializes");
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
