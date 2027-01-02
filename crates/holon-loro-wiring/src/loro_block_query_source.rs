//! A Turso-free [`BlockQuerySource`] backed directly by the Loro tree.
//!
//! This is the read seam ADR 0004 Phase 9 needs so a wiring *without* Turso can
//! still answer the block queries the PBT invariants depend on. It reads the
//! `LoroBackend` tree directly — **not** the `QueryableCache`, which is a thin
//! wrapper over a Turso `DbHandle` and would re-introduce the Turso dependency
//! we are removing.
//!
//! Per the redesigned seam, the *reads* are synchronous against a captured
//! [`BlockSnapshot`]; the only async concern is producing that snapshot. For
//! Loro there is no CDC to settle, so `snapshot()` reads the block set the
//! Loro→SQL projection writes, under one doc lock, and orders siblings by the
//! sort keys that projection writes (ADR 0005).

use std::sync::Arc;

use async_trait::async_trait;
use fluxdi::Injector;
use fluxdi::Provider;
use fluxdi::Shared;
use holon::api::DispatchingOperationEngine;
use holon::api::OperationEngine;
use holon::api::operation_dispatcher::OperationDispatcher;
use holon_core::OperationProvider;
use holon_core::storage::BlockQuerySource;
use holon_core::storage::BlockSnapshot;
use holon_core::storage::block_query::Result;
use holon_loro::DocScope;
use holon_loro::LoroBackend;
use holon_loro::loro_block_operations::LoroBlockOperations;
use holon_loro::loro_document_store::LoroDocumentStore;
use tokio::sync::RwLock;

/// Captures blocks straight from a [`LoroBackend`] tree, with no Turso
/// connection, into a [`BlockSnapshot`].
pub struct LoroBlockQuerySource {
    backend: Arc<LoroBackend>,
}

impl LoroBlockQuerySource {
    pub fn new(backend: Arc<LoroBackend>) -> Self {
        Self { backend }
    }
}

#[async_trait]
impl BlockQuerySource for LoroBlockQuerySource {
    async fn snapshot(&self) -> Result<BlockSnapshot> {
        let mut blocks = self.backend.projected_blocks()?;
        blocks.sort_by(|a, b| {
            (&a.sort_key, a.block.id.as_str()).cmp(&(&b.sort_key, b.block.id.as_str()))
        });

        // Navigation focus is a Turso matview today with no Loro-native source.
        // Under a Loro-only wiring `inv-focus-roots` drops (it reads that
        // matview), so empty focus-roots is the correct, disclosed behaviour
        // for this slice — see plan task V3. An in-memory nav source is
        // deferred.
        Ok(BlockSnapshot::from_ordered(
            blocks.into_iter().map(|snap| snap.block),
            Vec::new(),
        ))
    }

    fn change_version(&self) -> Result<Option<u64>> {
        Ok(Some(self.backend.change_version()?))
    }
}

/// Register `Arc<dyn BlockQuerySource>` resolving to a [`LoroBlockQuerySource`]
/// over `backend`. This is the **Loro arm** of the no-Turso `BlockQuerySource`
/// resolution rule (the Turso arm is `register_turso_block_query_source`): call
/// it from a `build_no_turso_container` `setup_fn` once a `LoroBackend` is
/// available, so `LoroMemory` assemblies resolve a Loro-native source.
pub fn register_loro_block_query_source(injector: &Injector, backend: Arc<LoroBackend>) {
    injector.provide::<dyn BlockQuerySource>(Provider::root(move |_| {
        Arc::new(LoroBlockQuerySource::new(backend.clone())) as Arc<dyn BlockQuerySource>
    }));
}

/// Register the prod Turso-free Loro read stack over `storage_dir`: opens (or
/// creates) the persistent `LoroDocumentStore`, then registers a
/// `LoroDocumentStore` provider plus a **synchronous** `Arc<dyn
/// BlockQuerySource>` provider over the store's global Loro doc. Returns the
/// shared `Arc<RwLock<LoroDocumentStore>>` so the caller can hand the *same*
/// store to [`register_loro_operation_engine`] (reads + writes then share one
/// doc).
///
/// The async work (loading the doc from disk) happens **up front**, so the
/// registered `BlockQuerySource` is a sync provider — `block_query_frontend`
/// resolves it synchronously (its `FrontendSession`/`ReactiveEngine` assembly
/// is sync), so don't push async into the frontend resolve. This mirrors the
/// test arm [`register_loro_block_query_source`] (which takes a pre-built
/// backend); here we build that backend from the store's freshly-loaded global
/// doc.
pub async fn register_loro_read_stack(
    injector: &Injector,
    storage_dir: std::path::PathBuf,
) -> Arc<RwLock<LoroDocumentStore>> {
    let clock = injector.resolve::<holon_api::InjectedClock>().0.clone();
    let bus = injector.resolve::<Arc<holon_conditions::ConditionBus>>();
    let doc_store = LoroDocumentStore::new(storage_dir)
        .with_clock(clock.clone())
        .with_condition_bus((*bus).clone());
    // Load/create the persistent global doc once, up front.
    let doc = doc_store
        .get_doc(DocScope::Global)
        .await
        .expect("register_loro_read_stack: get_doc(Global) failed");
    let backend = Arc::new(LoroBackend::from_document(doc, clock));

    // A `LoroDocumentStore` clone shares the global-doc `Arc`, so the
    // registered store, the read backend, and the write store below all observe
    // one doc.
    let store_for_provider = doc_store.clone();
    injector.provide::<LoroDocumentStore>(Provider::root(move |_| {
        Shared::new(store_for_provider.clone())
    }));
    injector.provide::<dyn BlockQuerySource>(Provider::root(move |_| {
        Arc::new(LoroBlockQuerySource::new(backend.clone())) as Arc<dyn BlockQuerySource>
    }));

    Arc::new(RwLock::new(doc_store))
}

/// Register the Loro-native operation capability (`Arc<dyn OperationEngine>`)
/// into a no-Turso container — the **write** counterpart of the read stack
/// above (ADR 0004 Phase 9, Stage 4). `doc_store` must be the *same* store
/// (sharing the global Loro doc `Arc`) the reads observe, so a mutation is
/// immediately visible to the next read snapshot.
///
/// The engine wraps a [`DispatchingOperationEngine`] over an
/// [`OperationDispatcher`] holding a cache-free [`LoroBlockOperations`] block
/// provider, giving a no-Turso session full block CRUD + undo/redo. It is built
/// once (the undo stack is per-session state) and handed out by clone.
pub fn register_loro_operation_engine(
    injector: &Injector,
    doc_store: Arc<RwLock<LoroDocumentStore>>,
    collab: Arc<holon_loro::LoroDocument>,
) {
    let clock = injector.resolve::<holon_api::InjectedClock>().0.clone();
    let block_ops = LoroBlockOperations::new(doc_store, clock.clone());
    // Thread the shared-tree registry into the write path if the container
    // registered one. No-Turso sessions do not run `register_subtree_share`, so
    // this is normally `None` (no subtree is ever shared here) — but resolving
    // it opportunistically keeps this site correct if share machinery is ever
    // added to a Loro-only container. `None` simply means shared writes don't
    // route, which is correct when there are no shared subtrees.
    #[cfg(all(
        feature = "iroh-sync",
        not(all(target_arch = "wasm32", target_os = "unknown"))
    ))]
    let block_ops = {
        use holon_loro::iroh_sync_adapter::SharedTreeSyncManager;
        use holon_loro::shared_tree::SharedTreeStore;
        match injector.try_resolve::<Arc<SharedTreeSyncManager>>() {
            Ok(manager) => {
                block_ops.with_shared_trees((*manager).clone() as Arc<dyn SharedTreeStore>)
            }
            Err(_) => block_ops,
        }
    };
    let bus = injector.resolve::<Arc<holon_conditions::ConditionBus>>();
    let engine = loro_operation_engine(block_ops, collab, (*bus).clone(), clock);
    injector.provide::<dyn OperationEngine>(Provider::root(move |_| engine.clone()));
}

/// The operation engine a no-Turso session dispatches through, over
/// `block_ops`, with every free-standing type stored in `collab`.
pub fn loro_operation_engine(
    block_ops: LoroBlockOperations,
    collab: Arc<holon_loro::LoroDocument>,
    bus: Arc<holon_conditions::ConditionBus>,
    clock: Arc<dyn holon_api::Clock>,
) -> Arc<dyn OperationEngine> {
    let block_ops = Arc::new(block_ops);
    // Navigation ops (focus / back / forward / home) have no Turso substrate in
    // a Loro-only session; an in-memory provider keeps per-device focus history
    // so click / arrow / back-forward navigation dispatches succeed.
    let nav_ops = holon::navigation::InMemoryNavigationProvider::new();
    let mut dispatcher = OperationDispatcher::new(vec![
        block_ops.clone() as Arc<dyn OperationProvider>,
        Arc::new(nav_ops) as Arc<dyn OperationProvider>,
    ]);
    // ADR 0028 C3 — the Loro-only session dispatches through THIS dispatcher,
    // so it needs the same boundary seam `OperationModule` installs; a
    // dispatcher without one is an enforcement bypass, not a fast path.
    dispatcher.set_boundary_enforcer(Arc::new(holon_sharing::PolicyOverlayEnforcer::inert()));
    // ADR 0032 §3 — the net gate, likewise. A Loro-only session resolves no
    // capability profiles and no document home, so it hosts no placement
    // policy; the gate is installed inert rather than left absent.
    dispatcher.set_net_guard(Arc::new(holon::api::net_guard::InertNetGuard));
    // Same fail-loud assembly guard the Turso path runs via `OperationModule`:
    // this is the ONE dispatcher construction outside DI, so a future edit that
    // drops block CRUD here must crash at composition time, not silently drop
    // content writes (the EventInfraModule-alone class of bug).
    let typed = holon_loro::loro_entity_operations::LoroTypeWriteAuthority::new(collab, None);
    // Integration mirrors need their connector, which a no-Turso session has
    // none of.
    for type_def in holon_profiles::create_default_registry()
        .expect("[loro_block_query_source] default TypeRegistry")
        .all()
        .iter()
        .filter(|t| t.owning_integration().is_none())
    {
        holon::core::type_declaration::derive_write_authority(type_def, &typed, &dispatcher)
            .unwrap_or_else(|e| panic!("[loro_block_query_source] type '{}': {e}", type_def.name));
    }
    dispatcher
        .assert_content_write_capability()
        .expect("[loro_block_query_source] operation-registry assembly check failed");
    dispatcher
        .assert_boundary_seam_installed()
        .expect("[loro_block_query_source] boundary-seam assembly check failed");
    // The shape gate (Model.md invariant 17) reads the pre-write state from
    // the Loro block store, which is this session's write authority.
    dispatcher.set_shape_gate(
        Arc::new(holon_core::ShapeValidators::registered()),
        block_ops.clone() as Arc<dyn holon_core::WriteAuthorityReads>,
        bus,
    );
    dispatcher
        .assert_net_guard_installed()
        .expect("[loro_block_query_source] net-gate assembly check failed");
    dispatcher
        .assert_shape_gate_installed()
        .expect("[loro_block_query_source] shape-gate assembly check failed");
    dispatcher
        .assert_declared_arcs_match_schema(&holon_api::schema::BuiltinSchemas)
        .expect("[loro_block_query_source] arc-schema assembly check failed");
    // History relation (C2b): no Turso query substrate here, so wire the
    // DISCLOSED degraded store (warns at construction; reads fail loud) rather
    // than silently omitting history.
    Arc::new(
        DispatchingOperationEngine::new(Arc::new(dispatcher), clock)
            .with_history_store(Arc::new(holon::api::DegradedHistoryStore::new()))
            .with_write_authority(block_ops as Arc<dyn holon_core::WriteAuthorityReads>),
    )
}

#[cfg(test)]
mod tests {
    use holon::di::lifecycle::build_no_turso_container;
    use holon_api::BlockContent;
    use holon_api::EntityUri;
    use holon_api::block::Block;
    use holon_api::repository::CoreOperations;
    use holon_api::repository::Lifecycle;
    use holon_core::storage::BlockQuery;

    use super::*;

    async fn seed_backend() -> (Arc<LoroBackend>, EntityUri, Vec<EntityUri>, EntityUri) {
        let backend = LoroBackend::create_new(
            "loro-query-source-test".to_string(),
            std::sync::Arc::new(holon_api::SystemClock),
        )
        .await
        .unwrap();

        // root
        //   first
        //   second
        //     grandchild
        //   third
        let root = backend
            .create_block(EntityUri::no_parent(), BlockContent::text("root"), None)
            .await
            .unwrap();
        let first = backend
            .create_block(root.id.clone(), BlockContent::text("first"), None)
            .await
            .unwrap();
        let second = backend
            .create_block(root.id.clone(), BlockContent::text("second"), None)
            .await
            .unwrap();
        let grandchild = backend
            .create_block(second.id.clone(), BlockContent::text("grandchild"), None)
            .await
            .unwrap();
        let third = backend
            .create_block(root.id.clone(), BlockContent::text("third"), None)
            .await
            .unwrap();

        let ordered_children = vec![first.id.clone(), second.id.clone(), third.id.clone()];
        (Arc::new(backend), root.id, ordered_children, grandchild.id)
    }

    #[tokio::test]
    async fn children_ordered_matches_loro_sibling_order() {
        let (backend, root, expected, _gc) = seed_backend().await;
        let snap = LoroBlockQuerySource::new(backend).snapshot().await.unwrap();

        let children = snap.children_ordered(&root);
        let got: Vec<&str> = children.iter().map(|b| b.content_text()).collect();
        assert_eq!(got, vec!["first", "second", "third"]);

        let got_ids: Vec<EntityUri> = children.iter().map(|b| b.id.clone()).collect();
        assert_eq!(got_ids, expected);
    }

    #[tokio::test]
    async fn children_order_follows_loro_tree_not_insertion_order() {
        // Seed order is first, second, third. Move `third` to sit right after
        // `first` in the Loro tree. `children_ordered` must report the NEW tree
        // order — proving order is read from the LoroTree (the source of
        // truth), not from insertion/creation order or any Turso projection.
        let (backend, root, expected, _gc) = seed_backend().await;
        let (first, third) = (&expected[0], &expected[2]);

        backend
            .update_block_position(third.as_str(), root.as_str(), Some(first.as_str()))
            .await
            .unwrap();

        let snap = LoroBlockQuerySource::new(backend).snapshot().await.unwrap();
        let children = snap.children_ordered(&root);
        let got: Vec<&str> = children.iter().map(|b| b.content_text()).collect();
        assert_eq!(got, vec!["first", "third", "second"]);
    }

    #[tokio::test]
    async fn block_by_id_returns_some_then_none() {
        let (backend, root, expected, _gc) = seed_backend().await;
        let snap = LoroBlockQuerySource::new(backend).snapshot().await.unwrap();

        let found = snap.block_by_id(&expected[0]);
        assert_eq!(found.unwrap().content_text(), "first");

        assert!(snap.block_by_id(&root).is_some());

        // ALLOW(entity_uri_from_raw): test-fixture literal
        let missing = EntityUri::from_raw("block:does-not-exist");
        assert!(snap.block_by_id(&missing).is_none());
    }

    #[tokio::test]
    async fn descendants_ordered_is_preorder() {
        let (backend, root, _children, _gc) = seed_backend().await;
        let snap = LoroBlockQuerySource::new(backend).snapshot().await.unwrap();

        let descendants = snap.descendants_ordered(&root);
        let got: Vec<&str> = descendants.iter().map(|b| b.content_text()).collect();
        // Pre-order: parent immediately before its subtree, siblings in order.
        assert_eq!(got, vec!["first", "second", "grandchild", "third"]);
    }

    #[tokio::test]
    async fn focus_roots_is_empty_without_turso() {
        let (backend, _root, _children, _gc) = seed_backend().await;
        let snap = LoroBlockQuerySource::new(backend).snapshot().await.unwrap();
        assert!(snap.focus_roots().is_empty());
    }

    /// End-to-end Loro arm of Item 2: a `LoroMemory` container assembles with
    /// **zero Turso**, resolves `Arc<dyn BlockQuerySource>` wired to the real
    /// `LoroBlockQuerySource`, and reads a snapshot straight from the Loro
    /// tree.
    #[tokio::test]
    async fn no_turso_container_resolves_loro_block_query_source() {
        let (backend, root, expected, _gc) = seed_backend().await;

        let injector = build_no_turso_container(
            ":memory:".into(),
            std::sync::Arc::new(holon_conditions::ConditionBus::new()),
            Default::default(),
            std::sync::Arc::new(holon_api::SystemClock),
            move |inj| {
                register_loro_block_query_source(inj, backend);
                Ok(())
            },
        )
        .await
        .expect("Turso-free container must assemble");

        let source = injector.resolve::<dyn BlockQuerySource>();
        let snap = source.snapshot().await.expect("snapshot");

        // Reads come from the Loro tree, no Turso involved.
        let children = snap.children_ordered(&root);
        let got: Vec<&str> = children.iter().map(|b| b.content_text()).collect();
        assert_eq!(got, vec!["first", "second", "third"]);
        assert!(snap.block_by_id(&expected[0]).is_some());
    }

    /// The prod arm: `register_loro_read_stack` opens the store up front and
    /// registers a **sync** `BlockQuerySource` provider sharing that one global
    /// doc. Seed the store, then resolve the source synchronously and read it
    /// back — proving the prod-shaped (sync-resolve) assembly works.
    #[tokio::test]
    async fn no_turso_container_builds_loro_read_stack_from_store() {
        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();

        let injector = build_no_turso_container(
            ":memory:".into(),
            std::sync::Arc::new(holon_conditions::ConditionBus::new()),
            Default::default(),
            std::sync::Arc::new(holon_api::SystemClock),
            |_| Ok(()),
        )
        .await
        .expect("Turso-free container must assemble");
        // Async work up front; registers sync providers.
        let store = register_loro_read_stack(&injector, dir).await;

        // Seed the SAME global doc the resolved source will read.
        let doc = store.read().await.get_doc(DocScope::Global).await.unwrap();
        let backend = LoroBackend::from_document(doc, std::sync::Arc::new(holon_api::SystemClock));
        let root = backend
            .create_block(EntityUri::no_parent(), BlockContent::text("root"), None)
            .await
            .unwrap();
        backend
            .create_block(root.id.clone(), BlockContent::text("a"), None)
            .await
            .unwrap();
        backend
            .create_block(root.id.clone(), BlockContent::text("b"), None)
            .await
            .unwrap();

        // Sync resolve — the prod-correctness point of decision #3.
        let source = injector.resolve::<dyn BlockQuerySource>();
        let snap = source.snapshot().await.unwrap();
        let children = snap.children_ordered(&root.id);
        let got: Vec<&str> = children.iter().map(|b| b.content_text()).collect();
        assert_eq!(got, vec!["a", "b"]);
    }

    /// A mutation through `LoroBlockOperations` lands in the store's document,
    /// so the store's save persists it across reopening a fresh store over the
    /// same `storage_dir`.
    #[tokio::test]
    async fn loro_block_op_persists_across_store_save_and_reopen() {
        use holon_api::Value;
        use holon_core::CrudOperations;

        let tmp = tempfile::tempdir().unwrap();
        let dir = tmp.path().to_path_buf();

        let child_id = {
            let doc_store = LoroDocumentStore::new(dir.clone());
            // `backend` and `ops` share this store's global doc (clone shares
            // the Arc).
            let doc = doc_store.get_doc(DocScope::Global).await.unwrap();
            let backend =
                LoroBackend::from_document(doc, std::sync::Arc::new(holon_api::SystemClock));
            let root = backend
                .create_block(EntityUri::no_parent(), BlockContent::text("root"), None)
                .await
                .unwrap();
            let child = backend
                .create_block(root.id.clone(), BlockContent::text("before"), None)
                .await
                .unwrap();

            let ops = LoroBlockOperations::new(
                Arc::new(RwLock::new(doc_store.clone())),
                std::sync::Arc::new(holon_api::SystemClock),
            );
            ops.set_field(
                child.id.as_str(),
                "content",
                Value::String("persisted".into()),
            )
            .await
            .unwrap();
            doc_store.save_all().await.unwrap();
            child.id.to_string()
        }; // drop everything — only the on-disk snapshot remains

        // Reopen a brand-new store over the same dir.
        let store2 = LoroDocumentStore::new(dir);
        let doc2 = store2.get_doc(DocScope::Global).await.unwrap();
        let backend2 =
            LoroBackend::from_document(doc2, std::sync::Arc::new(holon_api::SystemClock));
        let reloaded = backend2.get_block(&child_id).await.unwrap();
        assert_eq!(
            reloaded.content, "persisted",
            "the no-Turso mutation must persist across a store reopen"
        );
    }

    /// After every guarded read of the doc, a writer on another thread sets
    /// the only child of `left` and of `right` to round `n + 1`'s text. Every
    /// doc state therefore shows one round's pair.
    #[test]
    fn snapshot_is_one_doc_state_when_a_write_follows_every_read() {
        let reader_rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let (backend, sides) = reader_rt.block_on(async {
            let backend = Arc::new(
                LoroBackend::create_new(
                    "loro-query-source-interleave".to_string(),
                    std::sync::Arc::new(holon_api::SystemClock),
                )
                .await
                .unwrap(),
            );
            let root = backend
                .create_block(EntityUri::no_parent(), BlockContent::text("root"), None)
                .await
                .unwrap()
                .id;
            let mut sides = Vec::new();
            for side in ["left", "right"] {
                let parent = backend
                    .create_block(root.clone(), BlockContent::text(side), None)
                    .await
                    .unwrap()
                    .id;
                let child = backend
                    .create_block(
                        parent.clone(),
                        BlockContent::text(format!("{side} 0")),
                        None,
                    )
                    .await
                    .unwrap()
                    .id;
                sides.push((side, parent, child));
            }
            (backend, sides)
        });

        let (round_tx, round_rx) = std::sync::mpsc::channel::<std::sync::mpsc::Sender<()>>();
        let writer = std::thread::spawn({
            let backend = backend.clone();
            let sides = sides.clone();
            move || {
                let rt = tokio::runtime::Builder::new_current_thread()
                    .enable_all()
                    .build()
                    .unwrap();
                for (index, done) in round_rx.into_iter().enumerate() {
                    let round = index + 1;
                    rt.block_on(async {
                        for (side, _, child) in &sides {
                            backend
                                .update_block(
                                    child.as_str(),
                                    BlockContent::text(format!("{side} {round}")),
                                )
                                .await
                                .unwrap();
                        }
                    });
                    done.send(()).unwrap();
                }
            }
        });
        let writer_thread = writer.thread().id();
        let doc = backend.collab_for_test();
        doc.set_after_read_hook(Some(Arc::new(move || {
            if std::thread::current().id() == writer_thread {
                return;
            }
            let (done_tx, done_rx) = std::sync::mpsc::channel();
            round_tx.send(done_tx).unwrap();
            done_rx.recv().unwrap();
        })));

        let snapshot = reader_rt.block_on(LoroBlockQuerySource::new(backend.clone()).snapshot());
        doc.set_after_read_hook(None);
        writer.join().unwrap();
        let snapshot = snapshot.expect("a snapshot with a write after each of its reads");

        let texts = |children: Vec<Block>| -> Vec<String> {
            children
                .iter()
                .map(|b| b.content_text().to_string())
                .collect()
        };
        let captured: Vec<Vec<String>> = sides
            .iter()
            .map(|(_, parent, _)| texts(snapshot.children_ordered(parent)))
            .collect();
        let live: Vec<Vec<String>> = reader_rt.block_on(async {
            let mut live = Vec::new();
            for (_, parent, _) in &sides {
                let ids = backend.list_children(parent.as_str()).await.unwrap();
                live.push(texts(backend.get_blocks(ids).await.unwrap()));
            }
            live
        });
        assert_ne!(captured, live, "no write landed after the snapshot's reads");
        let one_round = captured[0].len() == 1
            && captured[1].len() == 1
            && captured[0][0].trim_start_matches("left ")
                == captured[1][0].trim_start_matches("right ");
        assert!(one_round, "the snapshot mixes doc states: {captured:?}");
    }

    /// The engine a no-Turso session writes through, over a fresh doc, with
    /// pages `block:closing` (`TODO | CANCELLED`) and `block:shipping`
    /// (`NEXT | SHIPPED`), each holding one child.
    async fn org_standalone_engine_with_rings() -> (Arc<dyn OperationEngine>, LoroBlockOperations) {
        use holon_api::EntityName;
        use holon_api::OpOrigin;
        use holon_api::Value;

        let tmp = tempfile::tempdir().unwrap();
        let store = Arc::new(RwLock::new(LoroDocumentStore::new(tmp.keep())));
        let collab = store.read().await.get_doc(DocScope::Global).await.unwrap();
        let engine = loro_operation_engine(
            LoroBlockOperations::new(store.clone(), std::sync::Arc::new(holon_api::SystemClock)),
            collab,
            Arc::new(holon_conditions::ConditionBus::new()),
            Arc::new(holon_api::SystemClock),
        );
        let run = |op: &'static str, params: Vec<(&'static str, String)>| {
            let engine = engine.clone();
            async move {
                let params = params
                    .into_iter()
                    .map(|(k, v)| (Arc::from(k), Value::String(v)))
                    .collect();
                engine
                    .execute_operation(&EntityName::new("block"), op, params, OpOrigin::User)
                    .await
                    .unwrap_or_else(|e| panic!("{op}: {e:#}"));
            }
        };
        for (page, ring, child) in [
            ("block:closing", "TODO|CANCELLED", "block:x"),
            ("block:shipping", "NEXT|SHIPPED", "block:s"),
        ] {
            create_page(&engine, page).await;
            run(
                "set_field",
                vec![
                    ("id", page.into()),
                    ("field", "todo_keywords".into()),
                    ("value", ring.into()),
                ],
            )
            .await;
            run(
                "create",
                vec![
                    ("id", child.into()),
                    ("parent_id", page.into()),
                    ("content", "row".into()),
                ],
            )
            .await;
        }
        (
            engine,
            LoroBlockOperations::new(store, std::sync::Arc::new(holon_api::SystemClock)),
        )
    }

    async fn task_pair(ops: &LoroBlockOperations, id: &str) -> (Option<String>, Option<String>) {
        use holon_core::WriteAuthorityReads;

        // ALLOW(entity_uri_from_raw): test-fixture literal
        let stored = ops.block(&EntityUri::from_raw(id)).await.unwrap().unwrap();
        let prop = |key: &str| {
            stored
                .properties
                .get(key)
                .and_then(|v| v.as_string())
                .map(str::to_string)
        };
        (prop("task_state"), prop("task_state_category"))
    }

    async fn create_page(engine: &Arc<dyn OperationEngine>, id: &str) {
        use holon_api::Value;

        let params = [
            ("id", Value::String(id.into())),
            ("parent_id", EntityUri::no_parent().into()),
            ("content", Value::String(id.into())),
            ("tags", Value::Array(vec![Value::String("Page".into())])),
        ];
        engine
            .execute_operation(
                &holon_api::EntityName::new("block"),
                "create",
                params.map(|(k, v)| (Arc::from(k), v)).into(),
                holon_api::OpOrigin::User,
            )
            .await
            .unwrap();
    }

    async fn try_op(
        engine: &Arc<dyn OperationEngine>,
        op: &str,
        params: &[(&str, &str)],
    ) -> anyhow::Result<()> {
        let params = params
            .iter()
            .map(|(k, v)| (Arc::from(*k), holon_api::Value::String(v.to_string())))
            .collect();
        engine
            .execute_operation(
                &holon_api::EntityName::new("block"),
                op,
                params,
                holon_api::OpOrigin::User,
            )
            .await
            .map(|_| ())
    }

    /// The org-standalone engine judges a task keyword by its document's ring,
    /// like every other composition: an undeclared keyword and a move into a
    /// ring that lacks it are refused by name, and a ring edit re-derives the
    /// category.
    #[tokio::test]
    async fn the_org_standalone_engine_judges_keywords_by_the_documents_ring() {
        let (engine, ops) = org_standalone_engine_with_rings().await;

        let refused = try_op(
            &engine,
            "set_field",
            &[
                ("id", "block:s"),
                ("field", "task_state"),
                ("value", "TODO"),
            ],
        )
        .await;
        let msg = format!(
            "{:#}",
            refused.expect_err("TODO is not in `NEXT | SHIPPED`")
        );
        assert!(
            msg.contains("block:shipping") && msg.contains("NEXT | SHIPPED"),
            "{msg}"
        );

        try_op(
            &engine,
            "set_field",
            &[
                ("id", "block:x"),
                ("field", "task_state"),
                ("value", "CANCELLED"),
            ],
        )
        .await
        .expect("CANCELLED is declared by `TODO | CANCELLED`");
        assert_eq!(
            task_pair(&ops, "block:x").await,
            (Some("CANCELLED".into()), Some("done".into()))
        );

        let moved = try_op(
            &engine,
            "move_block",
            &[("id", "block:x"), ("parent_id", "block:shipping")],
        )
        .await;
        let msg = format!(
            "{:#}",
            moved.expect_err("CANCELLED is not in `NEXT | SHIPPED`")
        );
        assert!(
            msg.contains("block:x") && msg.contains("NEXT | SHIPPED"),
            "{msg}"
        );

        try_op(
            &engine,
            "set_field",
            &[
                ("id", "block:closing"),
                ("field", "todo_keywords"),
                ("value", "TODO,CANCELLED|DONE"),
            ],
        )
        .await
        .expect("the new ring still declares CANCELLED");
        assert_eq!(
            task_pair(&ops, "block:x").await,
            (Some("CANCELLED".into()), Some("active".into())),
            "the ring edit re-derives the category"
        );
    }

    fn no_turso_root(clock: Option<Arc<dyn holon_api::Clock>>) -> (Injector, tempfile::TempDir) {
        let injector = Injector::root();
        let bus = Arc::new(holon_conditions::ConditionBus::new());
        injector.provide::<Arc<holon_conditions::ConditionBus>>(Provider::root(move |_| {
            Shared::new(bus.clone())
        }));
        if let Some(clock) = clock {
            let injected = holon_api::InjectedClock(clock);
            injector.provide::<holon_api::InjectedClock>(Provider::root(move |_| {
                Shared::new(injected.clone())
            }));
        }
        (injector, tempfile::tempdir().unwrap())
    }

    async fn register_engine(
        injector: &Injector,
        dir: &std::path::Path,
    ) -> Arc<RwLock<LoroDocumentStore>> {
        let store = Arc::new(RwLock::new(LoroDocumentStore::new(dir.to_path_buf())));
        let collab = store.read().await.get_doc(DocScope::Global).await.unwrap();
        register_loro_operation_engine(injector, store.clone(), collab);
        store
    }

    proptest::proptest! {
        #![proptest_config(proptest::prelude::ProptestConfig::with_cases(16))]

        /// The no-Turso engine stamps a create with the root's injected clock,
        /// whatever instant that clock holds.
        #[test]
        fn no_turso_engine_stamps_with_the_injected_clock(at in 0i64..4_102_444_800_000) {
            let rt = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
            let stamped = rt.block_on(async {
                let clock: Arc<dyn holon_api::Clock> = Arc::new(holon_api::TestClock::new(at));
                let (injector, dir) = no_turso_root(Some(clock));
                let store = register_engine(&injector, dir.path()).await;
                let engine = injector.resolve::<dyn OperationEngine>();
                create_page(&engine, "block:stamped").await;
                let ops = LoroBlockOperations::new(store, Arc::new(holon_api::TestClock::new(at)));
                use holon_core::WriteAuthorityReads;
                // ALLOW(entity_uri_from_raw): test-fixture literal
                let block = ops.block(&EntityUri::from_raw("block:stamped")).await.unwrap().unwrap();
                holon_api::ProvenanceStamp::from_value(&block.properties[holon_api::PROVENANCE_PROPERTY])
                    .unwrap()
                    .at_millis
            });
            proptest::prop_assert_eq!(stamped, at);
        }
    }

    /// The absence of a clock is one state, so one example covers it.
    #[tokio::test]
    #[should_panic(expected = "holon_api::clock::InjectedClock")]
    async fn no_turso_engine_without_a_clock_names_the_missing_key() {
        let (injector, dir) = no_turso_root(None);
        register_engine(&injector, dir.path()).await;
    }
}
