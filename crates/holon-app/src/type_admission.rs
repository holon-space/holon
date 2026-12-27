//! Admission control for a type declaration: may this type be declared against
//! the home it names? (CV-E / ruling D54.a.)
//!
//! THE SEAT LIVES HERE, not in `holon`, and that placement is the point.
//! Capability profiles DESCRIBE formats; the layer that COMPOSES formats and
//! profiles is the layer that may decide admission. `holon` is certified
//! against `holon-native.yaml` by
//! `crates/holon/tests/capability_certification.rs`, and the architecture test
//! `a_format_crate_never_links_holon_capability_outside_tests` keeps the two
//! apart — so enforcement (here) and certification (format vs profile) stay
//! independent measurements, and admission against the default `holon-native`
//! home is not self-confirming.
//!
//! TWO ways a type becomes real, and BOTH are guarded here. The
//! `declare_type` op goes through [`declare_type_admitted`]. Registry seeding
//! at boot — `create_default_registry`,
//! `holon_kitchen::register_kitchen_types` — does NOT: it builds the same end
//! state (registry entry, SQL artifacts, write authority) by a different
//! route. That route is covered by [`sweep_registry`], which
//! `holon_app::new_from_config_with_di` runs over the whole registry and which
//! refuses startup on any offender: a seeded type is compiled in, so a refusal
//! is a wiring fault. An MCP sidecar is user data and is admitted at load
//! ([`sidecar_refusals`]), before anything of its integration is built.
//!
//! `holon::core::type_declaration::declare_type` is still public, so the op
//! seat is bypassable the way `move_block` bypasses [`crate::move_guard`]; its
//! only remaining direct callers are that function's own unit tests.

use std::sync::Arc;

use fluxdi::Injector;
use holon::api::operation_dispatcher::OperationDispatcher;
use holon::di::DbHandleProvider;
use holon::di::LateRef;
use holon::di::LateService;
use holon_api::EntityName;
use holon_api::OperationDescriptor;
use holon_api::OperationParam;
use holon_api::TypeDefinition;
use holon_api::TypeHint;
use holon_capability::HomeSeat;
use holon_capability::ProfileRegistry;
use holon_capability::check_computed_persisted;
use holon_capability::check_declared_homes_exist;
use holon_conditions::Condition;
use holon_conditions::ConditionBus;
use holon_conditions::ConditionKind;
use holon_core::OperationProvider;
use holon_core::OperationResult;
use holon_core::Result;
use holon_core::TypeWriteAuthority;
use holon_core::storage::types::StorageEntity;
use holon_loro::loro_entity_operations::TypedReimport;
use holon_profiles::TypeRegistry;
use holon_turso::matview_manager::drop_dependent_views;
use holon_turso::table_shape;
use holon_turso::table_shape::TableShape;
use holon_turso::turso_adapter::TursoAdapter;
use holon_turso::turso_adapter::TursoArtifacts;

/// Why a declaration's home cannot carry it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TypeRefusal {
    pub type_name: String,
    /// `None` when the refused site is the type's own home.
    pub field: Option<String>,
    /// The profile id the refusing site names.
    pub home: String,
    /// The full refusal, naming the field and why the home refuses it.
    pub reason: String,
}

impl std::fmt::Display for TypeRefusal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.reason)
    }
}

/// Why a declaration is refused, or `Ok(())` when the homes it names can carry
/// what it declares.
///
/// Split from [`declare_type_admitted`] so the verdict can be read without
/// declaring anything — the PN guard leg asks exactly this.
pub fn admits(
    profiles: &ProfileRegistry,
    type_def: &TypeDefinition,
) -> std::result::Result<(), TypeRefusal> {
    check_declared_homes_exist(profiles, type_def).map_err(|e| TypeRefusal {
        type_name: type_def.name.clone(),
        field: e.field.clone(),
        home: e.home.to_string(),
        reason: e.to_string(),
    })?;
    check_computed_persisted(profiles, type_def, &HomeSeat::Declaration).map_err(|e| TypeRefusal {
        type_name: type_def.name.clone(),
        field: Some(e.field.clone()),
        home: e.home.to_string(),
        reason: e.to_string(),
    })
}

/// Run [`admits`] over every type a registry holds, refusing boot if any fails.
///
/// THE REGISTRY, not a list of known doors. Types become real two ways — the
/// `declare_type` op, and registry seeding at boot
/// (`create_default_registry`, `holon_kitchen::register_kitchen_types`) — and
/// only the first goes through [`declare_type_admitted`]. Sweeping the
/// registry covers every seeder that shares it, including ones added later,
/// because they all end up in the same map. A list of call sites would have to
/// be maintained, and the door it missed is exactly the door that ships an
/// unchecked type.
///
/// Reports EVERY offender, not the first: at boot the reader wants the whole
/// list to fix, not one round trip per bad type.
pub fn sweep_registry(
    profiles: &ProfileRegistry,
    registry: &TypeRegistry,
) -> std::result::Result<(), String> {
    let refusals = refusals_among(profiles, &registry.all());
    if refusals.is_empty() {
        return Ok(());
    }
    Err(format!(
        "{} declared type(s) name a home that cannot carry what they declare:\n  - {}",
        refusals.len(),
        refusals
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>()
            .join("\n  - ")
    ))
}

/// Every refusal among `type_defs`.
pub fn refusals_among(
    profiles: &ProfileRegistry,
    type_defs: &[TypeDefinition],
) -> Vec<TypeRefusal> {
    type_defs
        .iter()
        .filter_map(|type_def| admits(profiles, type_def).err())
        .collect()
}

/// Every refusal among the types `sidecar` registers when `provider` goes live.
pub fn sidecar_refusals(
    profiles: &ProfileRegistry,
    provider: &str,
    sidecar: &holon_mcp_client::McpSidecar,
) -> Vec<TypeRefusal> {
    let type_defs: Vec<TypeDefinition> =
        holon_mcp_client::sidecar_type_definitions(sidecar, provider)
            .into_iter()
            .map(|(_, td)| td)
            .collect();
    refusals_among(profiles, &type_defs)
}

/// Declare `type_def` only if [`admits`] says its homes can carry it, then
/// store the definition with the authority, so every later boot declares it
/// again ([`redeclare_stored_types`]).
pub async fn declare_type_admitted(
    profiles: &ProfileRegistry,
    type_def: &TypeDefinition,
    authority: &dyn holon_core::TypeWriteAuthority,
    db_handle: &holon::storage::turso::DbHandle,
    registry: &TypeRegistry,
    dispatcher: &holon::api::operation_dispatcher::OperationDispatcher,
) -> Result<TursoArtifacts> {
    let artifacts = declare_admitted(
        profiles, type_def, authority, db_handle, registry, dispatcher,
    )
    .await?;
    authority.store_definition(type_def).await.map_err(|e| {
        format!(
            "'{}' is declared for this boot only: storing its definition failed: {e}",
            type_def.name
        )
    })?;
    Ok(artifacts)
}

/// Refusing BEFORE `declare_type` is load-bearing: declaration is one-way (a
/// name, once registered, stays registered), so a refusal that ran afterwards
/// would leave the type half-declared and unrecoverable.
async fn declare_admitted(
    profiles: &ProfileRegistry,
    type_def: &TypeDefinition,
    authority: &dyn holon_core::TypeWriteAuthority,
    db_handle: &holon::storage::turso::DbHandle,
    registry: &TypeRegistry,
    dispatcher: &holon::api::operation_dispatcher::OperationDispatcher,
) -> Result<TursoArtifacts> {
    admits(profiles, type_def)
        .map_err(|e| format!("declaring '{}' is refused: {e}", type_def.name))?;
    holon::core::type_declaration::declare_type(
        type_def, authority, db_handle, registry, dispatcher,
    )
    .await
}

/// Drops the tables of the types that a join gave another definition, with
/// every view over them. The archive of the join has the rows that it names; a
/// table with any other row is renamed instead, and a notice says so. Returns
/// the SQL of each view that stood before, by name and in the order of
/// creation, for [`remake_views`].
pub async fn drop_replaced_type_tables(
    joined: &TypedReimport,
    authority: &dyn holon_core::TypeWriteAuthority,
    db_handle: &holon::storage::turso::DbHandle,
    bus: &ConditionBus,
) -> std::result::Result<Vec<(String, String)>, String> {
    let replaced = &joined.replaced_types;
    if replaced.is_empty() {
        return Ok(Vec::new());
    }
    let standing = stored_views(db_handle).await?;
    let stored = authority
        .stored_definitions()
        .await
        .map_err(|e| format!("reading the stored type definitions failed: {e}"))?;
    for type_def in (stored.readable.iter()).filter(|def| replaced.contains(&def.name)) {
        let artifacts = TursoArtifacts {
            raw_table: TursoAdapter::raw_table_name(type_def),
            matview: TursoAdapter::matview_name(type_def),
            prql_stdlib_entries: Vec::new(),
        };
        let replacing = |e| format!("replacing the table of '{}': {e}", type_def.name);
        let rows = rows_only_in(db_handle, &artifacts.raw_table, &joined.kept_rows)
            .await
            .map_err(|e| replacing(e.to_string()))?;
        if rows > 0 {
            // An index follows its table and keeps its name, so the new table
            // would get none.
            let of_table = format!(
                "SELECT name FROM sqlite_master WHERE type = 'index' AND sql IS NOT NULL \
                 AND tbl_name = '{}'",
                artifacts.raw_table
            );
            let indexes = (db_handle.query(&of_table, Default::default()).await)
                .map_err(|e| replacing(e.to_string()))?;
            for index in &indexes {
                let name = index["name"].as_string().expect("an index has a name");
                (db_handle
                    .execute_ddl(&format!("DROP INDEX \"{name}\""))
                    .await)
                    .map_err(|e| replacing(e.to_string()))?;
            }
            let why = "a join gave the type other fields";
            let table = table_shape::quarantine(db_handle, &artifacts.raw_table, why)
                .await
                .map_err(|e| replacing(e.to_string()))?;
            bus.emit(Condition {
                subject: type_def.name.clone(),
                reason: ConditionKind::TypeRowsSetAside { table, rows },
            });
            continue;
        }
        drop_dependent_views(db_handle, &artifacts.raw_table)
            .await
            .map_err(|e| replacing(e.to_string()))?;
        TursoAdapter::teardown(&artifacts, db_handle)
            .await
            .map_err(|e| replacing(e.to_string()))?;
    }
    Ok(standing)
}

/// How many rows of the stored table `raw` have an id that is not in
/// `archived`.
async fn rows_only_in(
    db_handle: &holon::storage::turso::DbHandle,
    raw: &str,
    archived: &[String],
) -> Result<usize> {
    let columns = TableShape::stored(db_handle, raw).await?.columns;
    if columns.is_empty() {
        return Ok(0);
    }
    let key = (columns.iter().find(|column| column.pk == 1))
        .ok_or_else(|| format!("the table {raw} has no primary key"))?;
    let sql = format!("SELECT \"{}\" AS id FROM \"{raw}\"", key.name);
    let rows = db_handle.query(&sql, Default::default()).await?;
    let is_archived = |row: &StorageEntity| {
        (row.get("id").and_then(|id| id.as_string()))
            .is_some_and(|id| archived.iter().any(|known| known == id))
    };
    Ok(rows.iter().filter(|row| !is_archived(row)).count())
}

async fn stored_views(
    db_handle: &holon::storage::turso::DbHandle,
) -> std::result::Result<Vec<(String, String)>, String> {
    let sql = "SELECT name, sql FROM sqlite_master WHERE type = 'view' ORDER BY rowid";
    let rows = db_handle
        .query(sql, Default::default())
        .await
        .map_err(|e| format!("reading the stored views failed: {e}"))?;
    let text = |row: &StorageEntity, column: &str| {
        (row.get(column)
            .and_then(|v| v.as_string())
            .map(str::to_string))
        .ok_or_else(|| format!("a stored view has no {column}"))
    };
    rows.iter()
        .map(|row| Ok((text(row, "name")?, text(row, "sql")?)))
        .collect()
}

/// Makes each view of `standing` again that is gone. One that does not fit the
/// new definition of its type stays away: its query reports that when it opens.
pub async fn remake_views(
    standing: &[(String, String)],
    db_handle: &holon::storage::turso::DbHandle,
) -> std::result::Result<(), String> {
    if standing.is_empty() {
        return Ok(());
    }
    let held = stored_views(db_handle).await?;
    for (name, sql) in standing {
        if held.iter().any(|(standing, _)| standing == name) {
            continue;
        }
        if let Err(e) = db_handle.execute_ddl(sql).await {
            tracing::warn!("[remake_views] '{name}' does not fit the joined types: {e}");
        }
    }
    Ok(())
}

/// Declare again, through the admission seat, every type an earlier boot
/// declared at runtime. A refused type does not stop the others; the error
/// names each refused type and why, for the boot report.
pub async fn redeclare_stored_types(
    profiles: &ProfileRegistry,
    authority: &dyn holon_core::TypeWriteAuthority,
    db_handle: &holon::storage::turso::DbHandle,
    registry: &TypeRegistry,
    dispatcher: &holon::api::operation_dispatcher::OperationDispatcher,
) -> std::result::Result<(), String> {
    let stored = authority
        .stored_definitions()
        .await
        .map_err(|e| format!("reading the stored type definitions failed: {e}"))?;
    let mut refused: Vec<(String, String)> = stored
        .unreadable
        .into_iter()
        .map(|u| (u.key, u.error))
        .collect();
    for type_def in &stored.readable {
        if let Err(e) = declare_admitted(
            profiles, type_def, authority, db_handle, registry, dispatcher,
        )
        .await
        {
            refused.push((type_def.name.clone(), e.to_string()));
        }
    }
    if refused.is_empty() {
        return Ok(());
    }
    refused.sort();
    let refused: Vec<String> = refused
        .into_iter()
        .map(|(key, why)| format!("'{key}': {why}"))
        .collect();
    Err(format!(
        "{} stored type declaration(s) were not declared again; their rows stay stored, \
         unchanged, but take no writes:\n  - {}",
        refused.len(),
        refused.join("\n  - ")
    ))
}

/// The entity a type declaration acts on. Not a stored row anywhere — the
/// subject IS the type system, so the op is scoped
/// [`holon_api::TargetScope::Global`] and names no `id_column`.
///
/// NOT the wildcard `*`: that arm broadcasts one call to every provider and
/// carries its own ADR 0031 argument, which holds only for ops taking no
/// parameters (`sync`, `full_sync`). This op takes one, and it must run once.
pub const TYPE_ENTITY: &str = "type";
pub const DECLARE_TYPE_OP: &str = "declare_type";

/// The type declaration as a PN action (ADR 0024).
///
/// THIN, deliberately: registering the descriptor makes type onboarding
/// reachable through the generic operation surface — `list_operations` /
/// `execute_operation`, MCP included — so the direction is discoverable by
/// reading the code. Bundled types do NOT come through this op: they are seeded
/// into the registry and admitted by [`sweep_registry`] at boot. Routing them
/// through the PN is deferred (see docs/Plans/BlockGeneralization.md §I3-2
/// follow-ups).
pub fn declare_type_descriptor() -> OperationDescriptor {
    OperationDescriptor {
        entity_name: TYPE_ENTITY.into(),
        entity_short_name: TYPE_ENTITY.to_string(),
        id_column: String::new(),
        name: DECLARE_TYPE_OP.to_string(),
        display_name: "Declare a datatype".to_string(),
        description: "Declare a datatype from a TypeDefinition, refusing it when the home it \
                      names cannot carry what it declares (CV-E). NOT UNDOABLE: declaration is \
                      one-way — a declared name stays declared, and every later boot declares \
                      it again."
            .to_string(),
        required_params: vec![OperationParam::from_hint(
            "definition".to_string(),
            TypeHint::String,
            "The TypeDefinition, as JSON".to_string(),
        )],
        optional_params: vec![],
        affected_fields: vec![],
        target_scope: holon_api::TargetScope::Global,
        // A schema op reached by an agent or a harness, never by a gesture on a
        // block — `External` is the variant that says so.
        menu_exposure: holon_api::MenuExposure::NotListed {
            surface: holon_api::NonMenuSurface::External,
        },
        // Fail-closed, and correct rather than merely defaulted: this op names
        // no container, so ANY boundary interaction should be rejected loudly.
        boundary_behavior: holon_api::BoundaryBehavior::Unclassified,
        trigger: None,
        bound_params: Default::default(),
        // The subject is the type system, not any entity kind, so no kind's
        // marking moves.
        marking_delta: holon_api::marking::MarkingDelta::Static { kinds: vec![] },
        guard: holon_api::pattern::OpGuard::None,
        arcs: holon_api::arcs::TransitionArcs::Declared {
            reads: vec![],
            emits: vec![],
        },
    }
}

/// Serves [`declare_type_descriptor`] through the dispatcher.
pub struct TypeAdmissionProvider {
    db: Arc<dyn DbHandleProvider>,
    types: Arc<TypeRegistry>,
    authority: Arc<dyn TypeWriteAuthority>,
    /// Late: this provider is a part of the dispatcher.
    dispatcher: LateRef<OperationDispatcher>,
    profiles: Arc<ProfileRegistry>,
}

impl TypeAdmissionProvider {
    pub async fn new(injector: &Injector, profiles: Arc<ProfileRegistry>) -> Self {
        Self {
            db: injector.resolve_async::<dyn DbHandleProvider>().await,
            types: injector.resolve_async::<TypeRegistry>().await,
            authority: injector.resolve_async::<dyn TypeWriteAuthority>().await,
            dispatcher: injector
                .resolve::<LateService<OperationDispatcher>>()
                .reference(),
            profiles,
        }
    }
}

#[async_trait::async_trait]
impl OperationProvider for TypeAdmissionProvider {
    fn operations(&self) -> Vec<OperationDescriptor> {
        vec![declare_type_descriptor()]
    }

    async fn execute_operation(
        &self,
        entity_name: &EntityName,
        op_name: &str,
        params: StorageEntity,
    ) -> Result<OperationResult> {
        if entity_name.as_str() != TYPE_ENTITY || op_name != DECLARE_TYPE_OP {
            return Err(format!(
                "TypeAdmissionProvider: advertises only '{TYPE_ENTITY}::{DECLARE_TYPE_OP}', got \
                 '{entity_name}::{op_name}'"
            )
            .into());
        }

        let definition = params
            .get("definition")
            .and_then(|v| v.as_string())
            .ok_or_else(|| format!("{DECLARE_TYPE_OP}: missing required parameter 'definition'"))?;
        let type_def: TypeDefinition = serde_json::from_str(definition)
            .map_err(|e| format!("{DECLARE_TYPE_OP}: 'definition' is not a TypeDefinition: {e}"))?;

        let dispatcher = self.dispatcher.get(DECLARE_TYPE_OP).await?;

        declare_type_admitted(
            &self.profiles,
            &type_def,
            self.authority.as_ref(),
            &self.db.handle(),
            &self.types,
            &dispatcher,
        )
        .await?;

        Ok(OperationResult::declared_irreversible(
            Vec::new(),
            "type declaration is one-way: it mints SQL artifacts and write authorities that have \
             no inverse; see type_admission.rs",
        ))
    }
}
