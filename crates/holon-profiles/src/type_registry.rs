//! TypeRegistry: runtime singleton mapping entity name → TypeDefinition.
//!
//! THE authority for all entity schema metadata in Holon. Populated at startup
//! from built-in types (Block), MCP sidecar configs, entity profile
//! computed fields, and user-defined YAML type definitions.
//!
//! Computed field expressions are compiled at registration time (parse
//! boundary). If an expression doesn't compile, `register()` returns an error
//! immediately — no invalid expressions can exist in the registry.

use std::collections::BTreeMap;
use std::collections::HashMap;
use std::collections::HashSet;
use std::fmt;
use std::sync::Arc;
use std::sync::RwLock;

use anyhow::Context;
use anyhow::Result;
use holon_api::ComputedSpec;
use holon_api::ComputedTier;
use holon_api::FieldLifetime;
use holon_api::TypeDefinition;
use holon_api::computation::Computation;
use holon_api::computation::FieldKind;
/// A compiled computed field: name + pre-compiled Rhai AST.
/// Stored in topological order (dependencies before dependents).
pub use holon_api::entity_profile::CompiledComputedField;
use holon_api::link_parser::LinkScheme;
use holon_api::link_parser::LinkSchemeRegistry;
use holon_api::link_parser::LinkTargetClassifier;
use rhai::Engine as RhaiEngine;

use crate::ComputedFieldDecl;
use crate::EntityProfile;
use crate::ParsedProfile;
use crate::VirtualChildConfig;
use crate::parse_profile_yaml;

/// The vault's own type home, relative to the vault root: the profile files a
/// vault carries for itself.
pub const VAULT_PROFILE_HOME: &str = ".holon/types";

/// Runtime registry of all entity type definitions.
///
/// Thread-safe via interior `RwLock`. Injected as `Arc<TypeRegistry>` via DI.
///
/// Stores `TypeDefinition`s with computed fields already compiled (in
/// `FieldLifetime::Computed`) and topo-sorted for correct evaluation order.
pub struct TypeRegistry {
    admitted: Arc<RwLock<Admitted>>,
    /// Per-entity creation defaults declared in profile YAML (the
    /// `virtual_child:` block). Held alongside `types` because
    /// `TypeDefinition` lives in `holon-api` and shouldn't depend on
    /// profile-side types like `VirtualChildConfig`. `apply_parsed_profile`
    /// inserts here; `profile_from_type_def` callers read here.
    virtual_children: RwLock<HashMap<TableName, VirtualChildConfig>>,
    /// Invariants declared in bundled profile YAML, by entity key.
    invariants: Arc<RwLock<HashMap<TableName, Vec<crate::DeclaredInvariant>>>>,
    /// The vault type home's profile files, by path, as
    /// [`Self::load_vault_profile_home`] read them. They are vault profile
    /// rows like the org-embedded profile blocks, so whoever builds the mirror
    /// seeds it with [`Self::vault_profile_file_rows`] and the one admitter
    /// judges both sources.
    vault_profile_files: Arc<RwLock<BTreeMap<String, String>>>,
}

/// The types and the vault profiles' claims live under ONE lock: admitting a
/// type checks the claims and admitting a profile checks the types, so each
/// check and its record must be one critical section.
#[derive(Default)]
struct Admitted {
    types: HashMap<String, TypeDefinition>,
    /// The `(entity, computed field)` pairs of the vault profiles the resolver
    /// put in effect, by profile id. Only [`VaultProfileClaims::apply`]
    /// writes it.
    vault_profile_claims: HashMap<String, HashSet<(TableName, String)>>,
    /// The same pairs for the profiles the latest admission accepted. Only
    /// [`TypeRegistry::vault_profile_admitter`] writes it, so a resolver
    /// applying an older set cannot drop them.
    admission_claims: HashMap<String, HashSet<(TableName, String)>>,
    /// The invariants of the profiles the latest admission accepted, by
    /// profile id. Only [`TypeRegistry::vault_profile_admitter`] writes it.
    vault_invariants:
        std::collections::BTreeMap<String, (TableName, Vec<crate::DeclaredInvariant>)>,
}

impl Admitted {
    /// Every claim a type registered now is checked against: the profiles in
    /// effect and the ones about to be.
    fn claims(&self) -> impl Iterator<Item = (&String, &HashSet<(TableName, String)>)> {
        self.vault_profile_claims
            .iter()
            .chain(self.admission_claims.iter())
    }
}

/// One block's outcome of [`TypeRegistry::vault_profile_admitter`]: the
/// block's profile is in effect, or it is refused and absent.
#[derive(Debug, Clone)]
pub enum VaultProfileAdmission {
    InEffect(EntityProfile),
    /// `subject` is what the refusal's condition names: the block itself, or
    /// every declaration of a conflict, which share that one condition.
    Refused {
        subject: String,
        error: String,
    },
}

struct LoadedVaultProfile {
    key: TableName,
    invariants: Vec<crate::DeclaredInvariant>,
    claim: HashSet<(TableName, String)>,
    profile: EntityProfile,
}

fn claim_of_parsed(profile: &ParsedProfile) -> impl Iterator<Item = (TableName, String)> + '_ {
    let entity_key = TableName::from_scheme(&profile.entity_name);
    profile
        .computed
        .keys()
        .map(move |field| (entity_key.clone(), field.clone()))
}

fn claim_of_applied(profile: &EntityProfile) -> HashSet<(TableName, String)> {
    let entity_key = TableName::from_scheme(profile.entity_name.as_str());
    profile
        .computed_fields
        .iter()
        .map(|field| (entity_key.clone(), field.name().to_string()))
        .collect()
}

/// The resolver's end of the vault profiles' claims.
///
/// [`Self::apply`] makes a set of vault profiles the one in effect and replaces
/// the claims with theirs in one critical section, so a claim is released
/// exactly when its profile stops computing.
pub struct VaultProfileClaims {
    admitted: Arc<RwLock<Admitted>>,
}

impl VaultProfileClaims {
    /// `profiles` is the whole set of vault profiles, by block id, that
    /// `put_in_effect` puts in effect. The caller holds the source of
    /// `profiles` locked against writes for the whole call, so no profile
    /// accepted after `profiles` was read loses its claim here.
    pub fn apply(
        &self,
        profiles: &std::collections::BTreeMap<String, Arc<EntityProfile>>,
        put_in_effect: impl FnOnce(),
    ) {
        let mut admitted = self.admitted.write().expect("TypeRegistry poisoned");
        put_in_effect();
        admitted.vault_profile_claims = profiles
            .iter()
            .map(|(id, profile)| (id.clone(), claim_of_applied(profile)))
            .collect();
    }
}

impl Default for TypeRegistry {
    fn default() -> Self {
        Self::new()
    }
}

/// The key every [`TypeRegistry`] entry is stored under: the SQL table name,
/// UNDERSCORED.
///
/// A URI scheme is HYPHENATED, so the two spellings differ for every
/// multi-word entity and a raw-string key silently missed them. Only two
/// constructors exist — [`TableName::of`] (from the entity's own
/// `EntityName::table_name()`) and [`TableName::from_scheme`] (which applies
/// the fold) — so a hyphen-keyed registration is now unrepresentable rather
/// than merely discouraged.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct TableName(String);

impl TableName {
    /// The table name an entity registers under.
    pub fn of(entity: &holon_api::EntityName) -> Self {
        Self(entity.table_name())
    }

    /// The table name a URI scheme maps to, folding `-` to `_`.
    ///
    /// Total and idempotent: `EntityName::new` normalizes `_`→`-` before
    /// `table_name()` maps back, so every spelling of an entity — bare,
    /// hyphenated, or prefixed — collapses to the same key this recovers.
    pub fn from_scheme(scheme: &str) -> Self {
        Self(scheme.replace('-', "_"))
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for TableName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// The registry IS the closed set of entity schemes a `[[…]]` target may
/// resolve to. [`TableName::from_scheme`] carries the hyphen→underscore fold,
/// so the join cannot be written wrong here.
impl LinkSchemeRegistry for TypeRegistry {
    fn is_registered_entity_scheme(&self, scheme: &LinkScheme<'_>) -> bool {
        self.admitted
            .read()
            .expect("TypeRegistry poisoned")
            .types
            .contains_key(TableName::from_scheme(scheme.as_str()).as_str())
    }
}

impl TypeRegistry {
    pub fn new() -> Self {
        Self {
            admitted: Arc::default(),
            virtual_children: RwLock::new(HashMap::new()),
            invariants: Arc::default(),
            vault_profile_files: Arc::default(),
        }
    }

    /// Read the vault's own profile files, `<vault_root>/.holon/types/*.yaml`,
    /// so [`Self::vault_profile_file_rows`] can hand them to the vault profile
    /// mirror. Nothing is parsed here: admission, refusal and disclosure stay
    /// with [`Self::vault_profile_admitter`], the one judge of a vault profile.
    ///
    /// The files are user data, so a unit that cannot be read — the home
    /// itself or one file — is disclosed as
    /// [`holon_conditions::ConditionKind::ProfileRefused`] and left out whole,
    /// and the boot continues (directive boot-always). A missing home is no
    /// profiles.
    pub fn load_vault_profile_home(
        &self,
        vault_root: &std::path::Path,
        conditions: &holon_conditions::ConditionBus,
    ) {
        let refuse = |subject: &std::path::Path, error: String| {
            conditions.emit(holon_conditions::Condition {
                subject: subject.display().to_string(),
                reason: holon_conditions::ConditionKind::ProfileRefused { error },
            });
        };
        let home = vault_root.join(VAULT_PROFILE_HOME);
        let entries = match std::fs::read_dir(&home) {
            Ok(entries) => entries,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e) => return refuse(&home, format!("the vault type home cannot be read: {e}")),
        };
        let mut files = self
            .vault_profile_files
            .write()
            .expect("TypeRegistry poisoned");
        for entry in entries {
            let path = match entry {
                Ok(entry) => entry.path(),
                Err(e) => {
                    refuse(&home, format!("a file of the vault type home is lost: {e}"));
                    continue;
                }
            };
            if !matches!(
                path.extension().and_then(std::ffi::OsStr::to_str),
                Some("yaml" | "yml")
            ) {
                continue;
            }
            match std::fs::read_to_string(&path) {
                Ok(content) => {
                    files.insert(path.display().to_string(), content);
                }
                Err(e) => refuse(&path, format!("the profile file cannot be read: {e}")),
            }
        }
    }

    /// The vault type home's files as vault profile rows, to seed the mirror
    /// with beside the org-embedded profile blocks.
    pub fn vault_profile_file_rows(&self) -> Vec<holon_api::StorageEntity> {
        self.vault_profile_files
            .read()
            .expect("TypeRegistry poisoned")
            .iter()
            .map(|(id, content)| crate::vault_profiles::vault_profile_row(id, content))
            .collect()
    }

    /// Look up creation defaults for an entity type. Used by
    /// `BuilderServices::virtual_child_config` to seed the trailing-slot
    /// data row in tree's `creation_slot` path.
    pub fn virtual_child_config(&self, entity_name: &str) -> Option<VirtualChildConfig> {
        self.virtual_children
            .read()
            .expect("TypeRegistry poisoned")
            .get(&TableName::from_scheme(entity_name))
            .cloned()
    }

    /// Register a type definition. Topo-sorts computed fields for correct
    /// evaluation order.
    ///
    /// Expressions are already compiled (at deserialization boundary via
    /// `CompiledExpr` serde). This method validates the topo-sort and
    /// stores the reordered definition.
    ///
    /// Refused when computed fields of `type_def` read each other in a circle,
    /// and with [`crate::TypedComputedFieldOverride`] when a loaded vault
    /// profile already redeclares a typed computed field of it; the registry
    /// stays unchanged.
    ///
    /// The key is minted through [`TableName`], never taken raw, so a
    /// hyphenated entity name cannot create a key no scheme lookup will find.
    pub fn register(&self, mut type_def: TypeDefinition) -> Result<()> {
        let mut admitted = self.admitted.write().expect("TypeRegistry poisoned");
        check_declaration(&admitted, &type_def)?;
        topo_sort_fields(&mut type_def)?;
        let key = TableName::from_scheme(&type_def.name);
        admitted.types.insert(key.as_str().to_string(), type_def);
        Ok(())
    }

    /// Refuses `type_def` exactly as [`Self::register`] would, without
    /// admitting it.
    pub fn check(&self, type_def: &TypeDefinition) -> Result<()> {
        check_declaration(
            &self.admitted.read().expect("TypeRegistry poisoned"),
            type_def,
        )
    }

    /// Add computed fields to an existing type definition.
    /// Compiles expressions and recomputes the topo-sorted order.
    ///
    /// Each expression is parsed against the entity's DECLARED column types, so
    /// `+` over two TEXT columns concatenates where `+` over two numeric ones
    /// adds. A `computed_persisted` declaration that does not lower to SQL is
    /// refused here — the tier promises a planted matview column, and there is
    /// no such column to plant. A refusal leaves the registered type as it was.
    fn add_computed_fields(
        &self,
        entity_name: &str,
        fields: Vec<(String, ComputedFieldDecl)>,
    ) -> Result<()> {
        let engine = RhaiEngine::new();
        let mut admitted = self.admitted.write().expect("TypeRegistry poisoned");
        let key = TableName::from_scheme(entity_name);
        let Some(mut type_def) = admitted.types.get(key.as_str()).cloned() else {
            anyhow::bail!(
                "TypeRegistry: cannot add computed fields to unknown entity '{entity_name}'"
            );
        };

        let declared = type_def.field_types();
        for (name, decl) in fields {
            let spec = ComputedSpec::parse(&name, &decl.expr, decl.tier, &declared, &engine)
                .map_err(|e| {
                    anyhow::anyhow!("computed field '{name}' on entity '{entity_name}': {e}")
                })?;
            if let Some(existing) = type_def.fields.iter_mut().find(|f| f.name == name) {
                existing.lifetime = FieldLifetime::Computed {
                    spec: Box::new(spec),
                };
            } else {
                // The column's SQL type comes from the computation's own result
                // kind, never a fixed TEXT: the capability check asks what kind
                // the field PRODUCES, and a column that always claimed TEXT
                // would answer `string_only` with a "yes" it has not earned.
                let sql_type = sql_type_for(&spec).map_err(|e| {
                    anyhow::anyhow!("computed field '{name}' on entity '{entity_name}': {e}")
                })?;
                type_def.fields.push(holon_api::FieldSchema {
                    name,
                    sql_type,
                    lifetime: FieldLifetime::Computed {
                        spec: Box::new(spec),
                    },
                    ..Default::default()
                });
            }
        }

        let rhai_only: Vec<&str> = type_def
            .computed_specs()
            .into_iter()
            .filter(|(_, spec)| spec.is_rhai_only())
            .map(|(name, _)| name)
            .collect();
        if !rhai_only.is_empty() {
            tracing::warn!(
                entity = entity_name,
                fields = %rhai_only.join(", "),
                "computed fields are outside the SQL-compilable subset and are served by Rhai \
                 alone; they cannot be planted as matview columns"
            );
        }

        // Re-sort fields to maintain topological order
        topo_sort_fields(&mut type_def)?;
        admitted.types.insert(key.as_str().to_string(), type_def);
        Ok(())
    }

    /// Add profile variants to an existing type definition.
    fn add_profile_variants(
        &self,
        entity_name: &str,
        variants: Vec<holon_api::ProfileVariant>,
    ) -> Result<()> {
        let mut admitted = self.admitted.write().expect("TypeRegistry poisoned");
        let Some(type_def) = admitted
            .types
            .get_mut(TableName::from_scheme(entity_name).as_str())
        else {
            anyhow::bail!(
                "TypeRegistry: cannot add profile variants to unknown entity '{entity_name}'"
            );
        };
        type_def.profile_variants.extend(variants);
        type_def
            .profile_variants
            .sort_by_key(|v| std::cmp::Reverse(v.priority));
        Ok(())
    }

    /// Apply a parsed profile (from YAML) to the corresponding TypeDefinition.
    ///
    /// Adds computed fields and profile variants. Uses the same `ParsedProfile`
    /// produced by both bundled and org-embedded YAML parsing.
    pub fn apply_parsed_profile(&self, profile: ParsedProfile) -> Result<()> {
        let type_def = self.get(&profile.entity_name);
        crate::check_profile_scope(&profile, type_def.as_ref())?;
        crate::check_profile_renders_every_row(&profile, type_def.as_ref())?;
        crate::check_profile_write_targets(&profile)?;
        let entity_name = profile.entity_name;
        let computed: Vec<(String, ComputedFieldDecl)> = profile.computed.into_iter().collect();
        if !computed.is_empty() {
            self.add_computed_fields(&entity_name, computed)?;
        }
        if !profile.variants.is_empty() {
            self.add_profile_variants(&entity_name, profile.variants)?;
        }
        if let Some(vc) = profile.virtual_child {
            self.virtual_children
                .write()
                .expect("TypeRegistry poisoned")
                .insert(TableName::from_scheme(&entity_name), vc);
        }
        if !profile.invariants.is_empty() {
            let mut invariants = self.invariants.write().expect("TypeRegistry poisoned");
            let declared = invariants
                .entry(TableName::from_scheme(&entity_name))
                .or_default();
            for invariant in profile.invariants {
                if declared.iter().any(|d| d.name == invariant.name) {
                    anyhow::bail!(
                        "invariant '{}' of '{entity_name}' is declared twice",
                        invariant.name
                    );
                }
                declared.push(invariant);
            }
        }
        Ok(())
    }

    /// The invariants profiles declared for `entity`: the bundled ones in
    /// load order, then the loaded vault profiles' by profile id.
    pub fn declared_invariants(&self, entity: &str) -> Vec<crate::DeclaredInvariant> {
        let key = TableName::from_scheme(entity);
        let mut declared = self
            .invariants
            .read()
            .expect("TypeRegistry poisoned")
            .get(&key)
            .cloned()
            .unwrap_or_default();
        let admitted = self.admitted.read().expect("TypeRegistry poisoned");
        declared.extend(
            admitted
                .vault_invariants
                .values()
                .filter(|(entity_key, _)| *entity_key == key)
                .flat_map(|(_, invariants)| invariants.iter().cloned()),
        );
        declared
    }

    /// The admission of the whole current set of vault profiles (org-embedded
    /// blocks and type-home files), by id, as one pure function of that set:
    /// equal sets admit equally, whatever order their rows arrived in.
    ///
    /// Each block is first loaded on its own: its content is parsed and run
    /// through the load-time checks [`Self::apply_parsed_profile`] runs, plus
    /// the refusal to redeclare a typed computed field
    /// ([`crate::check_profile_computed_overrides`]), against the types
    /// registered now; a block that fails is refused and absent, whatever
    /// version of it loaded before. Then each invariant name of an entity goes
    /// to ONE declarer: a bundled profile over any vault profile; a name a
    /// type-home file and a profile block both declare to none, a conflict
    /// that refuses all its declarers; else the vault profile with the
    /// smallest block id. A vault profile that loses any of its names is
    /// refused whole.
    ///
    /// The admitted profiles' invariants and computed-field claims replace the
    /// previous admission's, in the same critical section as the type checks.
    pub fn vault_profile_admitter(
        &self,
    ) -> impl Fn(&BTreeMap<String, String>) -> BTreeMap<String, VaultProfileAdmission>
    + Send
    + Sync
    + 'static {
        let admitted = Arc::clone(&self.admitted);
        let bundled = Arc::clone(&self.invariants);
        let files = Arc::clone(&self.vault_profile_files);
        move |candidates| {
            let bundled = bundled.read().expect("TypeRegistry poisoned");
            let mut admitted = admitted.write().expect("TypeRegistry poisoned");
            let load = |id: &str, content: &str| -> Result<LoadedVaultProfile> {
                let mut parsed = parse_profile_yaml(content)?;
                check_vault_profile(&admitted, id, &parsed)?;
                let claim: HashSet<_> = claim_of_parsed(&parsed).collect();
                let key = TableName::from_scheme(&parsed.entity_name);
                let invariants = std::mem::take(&mut parsed.invariants);
                Ok(LoadedVaultProfile {
                    key,
                    invariants,
                    claim,
                    profile: parsed.to_entity_profile()?,
                })
            };
            let mut admissions = BTreeMap::new();
            let refuse = |id: &String, error: String| VaultProfileAdmission::Refused {
                subject: id.clone(),
                error,
            };
            let mut loaded_set = BTreeMap::new();
            for (id, content) in candidates {
                match load(id, content) {
                    Ok(loaded) => {
                        loaded_set.insert(id.clone(), loaded);
                    }
                    Err(e) => {
                        admissions.insert(id.clone(), refuse(id, format!("{e:#}")));
                    }
                }
            }
            let files = files.read().expect("TypeRegistry poisoned");
            for (id, conflict) in type_home_conflicts(&loaded_set, &bundled, &files) {
                loaded_set.remove(&id);
                admissions.insert(id, conflict);
            }
            let mut declarers: HashMap<(TableName, String), String> = HashMap::new();
            let mut in_effect = Vec::new();
            for (id, loaded) in loaded_set {
                if let Some(lost) = first_taken_invariant(&loaded, &bundled, &declarers) {
                    admissions.insert(id.clone(), refuse(&id, lost));
                    continue;
                }
                for invariant in &loaded.invariants {
                    declarers.insert((loaded.key.clone(), invariant.name.to_string()), id.clone());
                }
                admissions.insert(
                    id.clone(),
                    VaultProfileAdmission::InEffect(loaded.profile.clone()),
                );
                in_effect.push((id, loaded));
            }
            admitted.vault_invariants.clear();
            admitted.admission_claims.clear();
            for (id, loaded) in in_effect {
                admitted.admission_claims.insert(id.clone(), loaded.claim);
                admitted
                    .vault_invariants
                    .insert(id, (loaded.key, loaded.invariants));
            }
            admissions
        }
    }

    /// Get a type definition by name.
    ///
    /// Accepts either spelling — table name or URI scheme — since both fold to
    /// the one key entries are stored under.
    pub fn get(&self, name: &str) -> Option<TypeDefinition> {
        self.admitted
            .read()
            .expect("TypeRegistry poisoned")
            .types
            .get(TableName::from_scheme(name).as_str())
            .cloned()
    }

    /// A [`LinkTargetClassifier`] backed by this registry — the one every
    /// production parse boundary should hold, so `[[<entity>:<id>]]` resolves
    /// for exactly the entities that exist.
    pub fn link_target_classifier(self: &Arc<Self>) -> LinkTargetClassifier {
        LinkTargetClassifier::with_registry(self.clone() as Arc<dyn LinkSchemeRegistry>)
    }

    /// The handle the profile resolver applies vault profiles through.
    pub fn vault_profile_claims(&self) -> VaultProfileClaims {
        VaultProfileClaims {
            admitted: Arc::clone(&self.admitted),
        }
    }

    /// Whether a vault profile for `entity` holds a claim.
    pub fn has_vault_profile_for(&self, entity: &str) -> bool {
        let key = TableName::from_scheme(entity);
        self.admitted
            .read()
            .expect("TypeRegistry poisoned")
            .claims()
            .flat_map(|(_, claim)| claim)
            .any(|(entity_key, _)| *entity_key == key)
    }

    /// Get all registered type definitions.
    pub fn all(&self) -> Vec<TypeDefinition> {
        self.admitted
            .read()
            .expect("TypeRegistry poisoned")
            .types
            .values()
            .cloned()
            .collect()
    }

    /// Get computed fields for an entity, already compiled and topologically
    /// sorted.
    pub fn compiled_fields_for(&self, entity_name: &str) -> Vec<CompiledComputedField> {
        self.admitted
            .read()
            .expect("TypeRegistry poisoned")
            .types
            .get(TableName::from_scheme(entity_name).as_str())
            .map(|td| {
                td.fields
                    .iter()
                    .filter_map(|f| match &f.lifetime {
                        FieldLifetime::Computed { spec } => {
                            Some(CompiledComputedField::typed(spec))
                        }
                        _ => None,
                    })
                    .collect()
            })
            .unwrap_or_default()
    }

    /// Check if an entity is registered. Accepts either spelling.
    pub fn contains(&self, name: &str) -> bool {
        self.admitted
            .read()
            .expect("TypeRegistry poisoned")
            .types
            .contains_key(TableName::from_scheme(name).as_str())
    }
}

fn check_vault_profile(
    admitted: &Admitted,
    profile_id: &str,
    profile: &ParsedProfile,
) -> Result<()> {
    let type_def = admitted
        .types
        .get(TableName::from_scheme(&profile.entity_name).as_str());
    crate::check_profile_scope(profile, type_def)?;
    crate::check_profile_renders_every_row(profile, type_def)?;
    crate::check_profile_write_targets(profile)?;
    crate::check_profile_computed_overrides(profile_id, profile, type_def)?;
    Ok(())
}

fn bundled_declares(
    bundled: &HashMap<TableName, Vec<crate::DeclaredInvariant>>,
    key: &TableName,
    invariant: &crate::DeclaredInvariant,
) -> bool {
    bundled
        .get(key)
        .is_some_and(|declared| declared.iter().any(|d| d.name == invariant.name))
}

/// The refusals of every vault profile that declares an invariant name a
/// type-home file (an id in `files`) and a profile block both declare: such a
/// conflict refuses all its declarers under ONE condition naming them all, so
/// neither source silently wins. Names a bundled profile declares are left to
/// [`first_taken_invariant`].
fn type_home_conflicts(
    loaded: &BTreeMap<String, LoadedVaultProfile>,
    bundled: &HashMap<TableName, Vec<crate::DeclaredInvariant>>,
    files: &BTreeMap<String, String>,
) -> BTreeMap<String, VaultProfileAdmission> {
    let mut declarers: BTreeMap<(TableName, String), Vec<&String>> = BTreeMap::new();
    for (id, profile) in loaded {
        for invariant in &profile.invariants {
            if !bundled_declares(bundled, &profile.key, invariant) {
                declarers
                    .entry((profile.key.clone(), invariant.name.to_string()))
                    .or_default()
                    .push(id);
            }
        }
    }
    let quoted = |ids: &[&String]| {
        ids.iter()
            .map(|id| format!("'{id}'"))
            .collect::<Vec<_>>()
            .join(", ")
    };
    let mut conflicts = BTreeMap::new();
    for ((key, name), ids) in declarers {
        let (in_files, in_blocks): (Vec<&String>, Vec<&String>) =
            ids.iter().partition(|id| files.contains_key(id.as_str()));
        if in_files.is_empty() || in_blocks.is_empty() {
            continue;
        }
        let subject = ids
            .iter()
            .map(|id| id.as_str())
            .collect::<Vec<_>>()
            .join(" and ");
        let error = format!(
            "invariant '{name}' of '{key}' is declared by the vault type-home file(s) {} and \
             the profile block(s) {}; none of them is applied until only one declares it",
            quoted(&in_files),
            quoted(&in_blocks),
        );
        for id in ids {
            conflicts
                .entry(id.clone())
                .or_insert_with(|| VaultProfileAdmission::Refused {
                    subject: subject.clone(),
                    error: error.clone(),
                });
        }
    }
    conflicts
}

/// The refusal for the first invariant name of `loaded` that a bundled
/// profile or an earlier vault profile in `declarers` already declares.
fn first_taken_invariant(
    loaded: &LoadedVaultProfile,
    bundled: &HashMap<TableName, Vec<crate::DeclaredInvariant>>,
    declarers: &HashMap<(TableName, String), String>,
) -> Option<String> {
    loaded.invariants.iter().find_map(|invariant| {
        let name = invariant.name.to_string();
        if bundled_declares(bundled, &loaded.key, invariant) {
            return Some(format!(
                "invariant '{name}' of '{}' is already declared by a bundled profile",
                loaded.key
            ));
        }
        declarers
            .get(&(loaded.key.clone(), name.clone()))
            .map(|winner| {
                format!(
                    "invariant '{name}' of '{}' is already declared by vault profile '{winner}', \
                     whose block id sorts first",
                    loaded.key
                )
            })
    })
}

fn check_declaration(admitted: &Admitted, type_def: &TypeDefinition) -> Result<()> {
    if let Some(services) = &type_def.services {
        services.check_fields(type_def)?;
    }
    check_computed_types_match_columns(type_def)?;
    check_formats_on_text_columns(type_def)?;
    computed_field_order(type_def)?;
    check_against_vault_profiles(
        admitted.claims(),
        &TableName::from_scheme(&type_def.name),
        type_def,
    )
}

fn check_against_vault_profiles<'a>(
    claims: impl Iterator<Item = (&'a String, &'a HashSet<(TableName, String)>)>,
    key: &TableName,
    type_def: &TypeDefinition,
) -> Result<()> {
    for (profile_id, claim) in claims {
        for (name, spec) in type_def.computed_specs() {
            if claim.contains(&(key.clone(), name.to_string()))
                && !matches!(spec.computation(), Computation::Script(_))
            {
                return Err(crate::TypedComputedFieldOverride {
                    profile: profile_id.to_string(),
                    entity: type_def.name.clone(),
                    field: name.to_string(),
                }
                .into());
            }
        }
    }
    Ok(())
}

/// Refuse a computed field whose declared column types disagree with the type
/// that owns them.
///
/// The types decide the operator, so a spec carrying `numeric` for a TEXT
/// column lowers to `+` where `eval` raises — the two seats would disagree
/// silently. On the profile path the registry derives the types itself; this
/// guards the path where a `TypeDefinition` arrives already carrying specs.
fn check_computed_types_match_columns(type_def: &TypeDefinition) -> Result<()> {
    let declared = type_def.field_types();
    for (name, spec) in type_def.computed_specs() {
        for referenced in spec.computation().referenced_fields() {
            let (Some(owned), Some(carried)) =
                (declared.kind(&referenced), spec.types().kind(&referenced))
            else {
                continue;
            };
            if owned != carried {
                anyhow::bail!(
                    "computed field '{name}' on entity '{}' declares column '{referenced}' as \
                     {carried:?}, but the type declares it as {owned:?}; the two seats would \
                     disagree on the operator",
                    type_def.name
                );
            }
        }
    }
    Ok(())
}

/// A format is text in, text out: the column holding it must be TEXT. The
/// format must read every text, because one unreadable cell fails the query of
/// all rows.
fn check_formats_on_text_columns(type_def: &TypeDefinition) -> Result<()> {
    for field in &type_def.fields {
        let Some(format) = &field.format else {
            continue;
        };
        if !field.sql_type.eq_ignore_ascii_case("TEXT") {
            anyhow::bail!(
                "field '{}' on entity '{}' declares format '{}', but its column is {}; a \
                 format's cells are TEXT",
                field.name,
                type_def.name,
                format.format().name(),
                field.sql_type
            );
        }
        if let Some(text) = format.format().unreadable_text() {
            anyhow::bail!(
                "field '{}' on entity '{}' declares format '{}', which cannot read every text, \
                 for example {text:?}; add `otherwise: {{ copy: \"(?s).*\" }}` to its union",
                field.name,
                type_def.name,
                format.format().name()
            );
        }
    }
    Ok(())
}

/// The SQL type of the column a computed declaration introduces.
///
/// `computed_persisted` is PLANTED as a matview column, so an uninferable
/// result kind is fatal — the alternative is a column whose declared type is a
/// guess that the capability check then reads as fact. `computed_live` plants
/// nothing; its declared type describes no engine artifact, so a Rhai-only
/// expression (which has no inferable kind at all) keeps the neutral TEXT
/// rather than failing a registry load over a value nothing reads.
fn sql_type_for(spec: &ComputedSpec) -> Result<String> {
    let kind = match spec.result_kind() {
        Ok(kind) => kind,
        Err(e) if spec.tier() == ComputedTier::ComputedPersisted => {
            anyhow::bail!(
                "declared computed_persisted, so it is planted as a matview column, but its \
                 result type cannot be inferred: {e}"
            );
        }
        Err(_) => return Ok("TEXT".to_string()),
    };
    Ok(match kind {
        FieldKind::Text => "TEXT",
        FieldKind::Numeric => "NUMERIC",
        FieldKind::Boolean => "BOOLEAN",
    }
    .to_string())
}

/// Reorder computed fields in a TypeDefinition so dependencies come before
/// dependents. Non-computed fields keep their original order; computed fields
/// are topo-sorted and placed after all non-computed fields. Refused when
/// computed fields read each other in a circle.
fn topo_sort_fields(type_def: &mut TypeDefinition) -> Result<()> {
    let order = computed_field_order(type_def)?;
    if order.len() <= 1 {
        return Ok(());
    }
    let (mut fields, computed): (Vec<_>, Vec<_>) = std::mem::take(&mut type_def.fields)
        .into_iter()
        .partition(|f| !matches!(f.lifetime, FieldLifetime::Computed { .. }));
    let mut computed: HashMap<String, _> =
        computed.into_iter().map(|f| (f.name.clone(), f)).collect();
    fields.extend(order.iter().map(|name| {
        computed
            .remove(name)
            .expect("the order holds exactly the computed fields")
    }));
    type_def.fields = fields;
    Ok(())
}

fn computed_field_order(type_def: &TypeDefinition) -> Result<Vec<String>> {
    let sources = type_def
        .computed_specs()
        .into_iter()
        .map(|(name, spec)| (name, spec.expr().source.as_str()))
        .collect();
    crate::computed_dependency_order(&sources)
        .map_err(|e| anyhow::anyhow!("type '{}': {e:#}", type_def.name))
}

/// Bundled entity profile YAMLs — same format as org-embedded profiles.
const BLOCK_PROFILE_YAML: &str = include_str!("../../../assets/default/types/block_profile.yaml");
const BLOCK_SERVICES_YAML: &str = include_str!("../../../assets/default/types/block_services.yaml");
const PERSON_PROFILE_YAML: &str = include_str!("../../../assets/default/types/person_profile.yaml");
const COLLECTION_PROFILE_YAML: &str =
    include_str!("../../../assets/default/types/collection_profile.yaml");
const INTEGRATION_PROFILE_YAML: &str =
    include_str!("../../../assets/default/types/integration_profile.yaml");

/// Bundled YAML type definitions from `assets/default/types/`.
const BUNDLED_TYPES: &[(&str, &str)] = &[
    (
        "person",
        include_str!("../../../assets/default/types/person.yaml"),
    ),
    (
        "organization",
        include_str!("../../../assets/default/types/organization.yaml"),
    ),
];

/// Create a TypeRegistry pre-populated with built-in types and bundled YAML
/// types.
pub fn create_default_registry() -> Result<Arc<TypeRegistry>> {
    use holon_api::block::Block;

    let registry = TypeRegistry::new();
    let mut block = Block::type_definition();
    block.services =
        Some(serde_yaml::from_str(BLOCK_SERVICES_YAML).context("Failed to parse block services")?);
    registry
        .register(block)
        .context("Failed to register Block type")?;

    for (name, yaml) in BUNDLED_TYPES {
        let type_def: TypeDefinition = serde_yaml::from_str(yaml)
            .with_context(|| format!("Failed to parse bundled type '{name}'"))?;
        registry
            .register(type_def)
            .with_context(|| format!("Failed to register bundled type '{name}'"))?;
    }

    // Bundled entity profiles — same format as org-embedded profiles.
    // Each augments an existing TypeDefinition with computed fields + render
    // variants.
    for (yaml, create_type) in [
        (BLOCK_PROFILE_YAML, false),      // Block already registered above
        (PERSON_PROFILE_YAML, false),     // Person already registered above
        (COLLECTION_PROFILE_YAML, true),  // standalone, needs its own TypeDefinition
        (INTEGRATION_PROFILE_YAML, true), // standalone: its rows live in `integration_state`
    ] {
        let profile = parse_profile_yaml(yaml).context("Failed to parse bundled profile YAML")?;
        // Fail LOUD at boot if a bundled computed field calls a lookup the
        // engine never registers — otherwise it errors at eval and silently
        // degrades to () at WARN, inverting every condition it feeds.
        crate::validate_lookups_registered(&profile).with_context(|| {
            format!(
                "bundled profile '{}' references an unregistered lookup function",
                profile.entity_name
            )
        })?;
        if create_type {
            registry
                .register(TypeDefinition::new(&profile.entity_name, vec![]))
                .with_context(|| {
                    format!(
                        "Failed to register type '{}' for profile",
                        profile.entity_name
                    )
                })?;
        }
        registry
            .apply_parsed_profile(profile)
            .context("Failed to apply entity profile")?;
    }

    Ok(Arc::new(registry))
}

/// Build the set of type-defined profiles from a [`TypeRegistry`].
///
/// Bridge function — `profile_from_type_def` can't see the registry's
/// `virtual_children` map, so it's attached here. Single source of truth
/// shared by the Turso DI path and the no-Turso bundled-only resolver.
///
/// A type whose profile is refused is left out and raised on `conditions`
/// as [`holon_conditions::ConditionKind::TypeProfileRefused`].
pub fn type_profiles_from_registry(
    type_registry: &TypeRegistry,
    conditions: &holon_conditions::ConditionBus,
) -> Vec<EntityProfile> {
    let mut profiles = Vec::new();
    for td in type_registry.all() {
        match crate::profile_from_type_def(&td) {
            Ok(Some(mut profile)) => {
                profile.virtual_child = type_registry.virtual_child_config(&td.name);
                profiles.push(profile.with_widened_virtual_child());
            }
            Ok(None) => {}
            Err(refusal) => {
                tracing::error!("type profile refused: {refusal}");
                conditions.emit(holon_conditions::Condition {
                    subject: refusal.entity.clone(),
                    reason: holon_conditions::ConditionKind::TypeProfileRefused(refusal),
                });
            }
        }
    }
    profiles
}

#[cfg(test)]
mod tests {
    use holon_api::FieldSchema;

    use super::*;

    /// `TableName` is the ONE key form, so both spellings of an entity — the
    /// hyphenated URI scheme and the underscored table name — must fold to the
    /// same key. This is the join that silently dropped every multi-word
    /// sidecar entity's links.
    #[test]
    fn table_name_folds_both_spellings_to_one_key() {
        assert_eq!(
            TableName::from_scheme("cc-session").as_str(),
            TableName::from_scheme("cc_session").as_str(),
            "a scheme and its table name must key the same entry"
        );
        assert_eq!(TableName::from_scheme("cc-session").as_str(), "cc_session");
        // Idempotent, and single-word names are unaffected (which is exactly
        // why a `person` fixture could not detect the broken join).
        assert_eq!(TableName::from_scheme("person").as_str(), "person");
        assert_eq!(
            TableName::of(&holon_api::EntityName::new("cc_session")).as_str(),
            TableName::from_scheme("cc-session").as_str(),
            "EntityName::table_name() and the scheme fold must agree"
        );
    }

    /// Registration keys through `TableName`, so an entity registered under a
    /// HYPHENATED name is still found by its scheme lookup — a hyphen-keyed
    /// entry cannot exist.
    #[test]
    fn a_hyphenated_registration_is_still_found_by_scheme() {
        let registry = TypeRegistry::new();
        let mut td = TypeDefinition::new("t-widget", vec![]);
        td.primary_key = holon_api::computation::FieldIdent::parse("id").unwrap();
        registry.register(td).expect("register");

        assert!(
            registry.contains("t-widget"),
            "the hyphenated spelling must resolve"
        );
        assert!(
            registry.contains("t_widget"),
            "the underscored spelling must resolve to the SAME entry"
        );
    }

    #[test]
    fn register_and_retrieve() {
        let registry = TypeRegistry::new();
        let td = TypeDefinition::new(
            "person",
            vec![
                FieldSchema::new("id", "TEXT").primary_key(),
                FieldSchema::new("email", "TEXT"),
            ],
        );
        registry.register(td).unwrap();

        let retrieved = registry.get("person").unwrap();
        assert_eq!(retrieved.name, "person");
        assert_eq!(retrieved.fields.len(), 2);
    }

    fn live(name: &str, expr: &str) -> ComputedSpec {
        ComputedSpec::parse(
            name,
            expr,
            holon_api::ComputedTier::ComputedLive,
            &holon_api::computation::FieldTypes::new(),
            &RhaiEngine::new(),
        )
        .unwrap()
    }

    fn decl(expr: &str) -> ComputedFieldDecl {
        ComputedFieldDecl {
            expr: expr.to_string(),
            tier: holon_api::ComputedTier::ComputedLive,
        }
    }

    #[test]
    fn computed_fields_compiled_and_topo_sorted() {
        let registry = TypeRegistry::new();
        let td = TypeDefinition {
            name: "task".to_string(),
            fields: vec![
                FieldSchema::new("priority", "INTEGER"),
                FieldSchema {
                    name: "weight".to_string(),
                    sql_type: "REAL".to_string(),
                    lifetime: FieldLifetime::Computed {
                        spec: Box::new(live("weight", "priority_score * 2.0")),
                    },
                    ..Default::default()
                },
                FieldSchema {
                    name: "priority_score".to_string(),
                    sql_type: "REAL".to_string(),
                    lifetime: FieldLifetime::Computed {
                        spec: Box::new(live("priority_score", "priority * 10.0")),
                    },
                    ..Default::default()
                },
            ],
            ..TypeDefinition::new("task", vec![])
        };
        registry.register(td).unwrap();

        let compiled = registry.compiled_fields_for("task");
        assert_eq!(compiled.len(), 2);
        // priority_score must come before weight (weight depends on
        // priority_score)
        assert_eq!(compiled[0].name(), "priority_score");
        assert_eq!(compiled[1].name(), "weight");
        // Verify they're actually compiled (source is preserved)
        assert_eq!(compiled[0].expr().source, "priority * 10.0");
        assert_eq!(compiled[1].expr().source, "priority_score * 2.0");
    }

    #[test]
    fn add_computed_fields_rejects_invalid_expression() {
        let registry = TypeRegistry::new();
        registry
            .register(TypeDefinition::new(
                "bad",
                vec![FieldSchema::new("id", "TEXT").primary_key()],
            ))
            .unwrap();

        let result = registry
            .add_computed_fields("bad", vec![("broken".to_string(), decl("if {{{ invalid"))]);
        assert!(result.is_err());
        let err = result.unwrap_err().to_string();
        assert!(err.contains("broken"), "Error should name the field: {err}");
        assert!(err.contains("bad"), "Error should name the entity: {err}");
    }

    #[test]
    fn add_computed_fields_to_existing() {
        let registry = TypeRegistry::new();
        registry
            .register(TypeDefinition::new(
                "block",
                vec![FieldSchema::new("id", "TEXT").primary_key()],
            ))
            .unwrap();

        registry
            .add_computed_fields(
                "block",
                vec![("is_task".to_string(), decl("task_state != ()"))],
            )
            .unwrap();

        let compiled = registry.compiled_fields_for("block");
        assert_eq!(compiled.len(), 1);
        assert_eq!(compiled[0].name(), "is_task");
    }

    #[test]
    fn default_registry_has_builtins_and_bundled_types() {
        let registry = create_default_registry().unwrap();
        assert!(registry.contains("block"));
        assert!(registry.contains("person"));
        assert!(registry.contains("organization"));
    }

    #[test]
    fn default_registry_loads_block_and_collection_profiles() {
        let registry = create_default_registry().unwrap();

        let block = registry.get("block").unwrap();
        assert!(
            !block.profile_variants.is_empty(),
            "block should have profile variants from block_profile.yaml"
        );
        assert!(
            !block.computed_fields().is_empty(),
            "block should have computed fields from block_profile.yaml"
        );

        let collection = registry.get("collection").unwrap();
        assert!(
            !collection.profile_variants.is_empty(),
            "collection should have variants from collection_profile.yaml"
        );
    }

    /// Both embedded-page variants opt their expand_toggle into the trailing
    /// hover-reveal chevron, so it does not sit beside the tree collapse
    /// chevron in the left gutter.
    #[test]
    fn embedded_page_variants_use_hover_reveal_toggle() {
        let registry = create_default_registry().unwrap();
        let block = registry.get("block").unwrap();
        for name in ["embedded_page", "embedded_page_expanded"] {
            let variant = block
                .profile_variants
                .iter()
                .find(|v| v.name == name)
                .unwrap_or_else(|| panic!("block profile missing `{name}` variant"));
            assert!(
                variant.render.contains("hover_reveal_toggle: true"),
                "`{name}` must set hover_reveal_toggle on its expand_toggle; \
                 render was:\n{}",
                variant.render
            );
        }
    }

    fn formatted_type(sql_type: &str, format: &str) -> serde_yaml::Result<TypeDefinition> {
        serde_yaml::from_str(&format!(
            "name: t_formatted\nprimary_key: id\nfields:\n  \
             - name: id\n    sql_type: TEXT\n    primary_key: true\n  \
             - name: count\n    sql_type: {sql_type}\n    nullable: true\n    format: {format}\n"
        ))
    }

    #[test]
    fn an_unknown_field_format_is_a_load_error() {
        let err = formatted_type("TEXT", "no_such_format")
            .expect_err("a type naming an unknown format must not load");
        assert!(
            err.to_string().contains("no_such_format"),
            "the error must name the format: {err}"
        );
    }

    #[test]
    fn a_format_on_a_non_text_column_is_refused_at_registration() {
        let td = formatted_type("INTEGER", "tsl_count").expect("parses");
        let err = TypeRegistry::new()
            .register(td)
            .expect_err("a format reads and writes TEXT; an INTEGER column cannot hold it");
        let msg = format!("{err:#}");
        assert!(
            msg.contains("count") && msg.contains("tsl_count"),
            "the refusal must name the field and the format: {msg}"
        );
    }

    /// Not random: the input is the full list of formats.
    #[test]
    fn a_format_that_cannot_read_every_text_is_refused_at_registration() {
        for name in holon_api::bundled_names() {
            let td = formatted_type("TEXT", name).expect("parses");
            let format = holon_api::FieldFormat::named(name).expect("bundled");
            let registry = TypeRegistry::new();
            let checked = registry.check(&td).map_err(|e| format!("{e:#}"));
            let registered = registry.register(td).map_err(|e| format!("{e:#}"));
            assert_eq!(checked, registered, "{name}");
            match format.format().unreadable_text() {
                None => assert_eq!(registered, Ok(()), "{name}"),
                Some(text) => {
                    let msg = registered.expect_err(name);
                    for part in ["'count'", "'t_formatted'", name, &format!("{text:?}")] {
                        assert!(msg.contains(part), "{part} missing in: {msg}");
                    }
                }
            }
        }
    }

    /// Not random: every ordered pair of formats.
    #[test]
    fn each_formatted_field_is_checked_not_only_the_first() {
        for first in holon_api::bundled_names() {
            for second in holon_api::bundled_names() {
                let mut td = formatted_type("TEXT", first).expect("parses");
                let mut other = formatted_type("TEXT", second).expect("parses").fields[1].clone();
                other.name = "other".into();
                td.fields.push(other);
                let unreadable = [first, second].iter().any(|name| {
                    let format = holon_api::FieldFormat::named(name).expect("bundled");
                    format.format().unreadable_text().is_some()
                });
                let refused = TypeRegistry::new().check(&td).is_err();
                assert_eq!(refused, unreadable, "{first}, {second}");
            }
        }
    }

    #[test]
    fn parse_person_yaml() {
        let yaml = std::fs::read_to_string("../../assets/default/types/person.yaml")
            .expect("person.yaml not found");
        let td: TypeDefinition = serde_yaml::from_str(&yaml).unwrap();
        assert_eq!(td.name, "person");
        // Free-standing: person owns its identity, so it declares no
        // id_references and its raw table carries no FK to block.
        assert_eq!(td.id_references, None);
        assert_eq!(td.graph_label.as_deref(), Some("Person"));
        assert!(td.fields.iter().any(|f| f.name == "email"));
        // Schema-only: no profile_variants (those live in person_profile.yaml)
        assert!(td.profile_variants.is_empty());

        let registry = TypeRegistry::new();
        registry.register(td).unwrap();
    }

    #[test]
    fn the_live_seat_evaluates_computed_fields() {
        let registry = create_default_registry().unwrap();
        let mut row = holon_api::StorageEntity::new();
        row.insert("id".into(), holon_api::Value::String("p1".to_string()));
        row.insert(
            "email".into(),
            holon_api::Value::String("alice@example.com".to_string()),
        );
        row.insert(
            "role".into(),
            holon_api::Value::String("Engineer".to_string()),
        );

        let mut row: HashMap<String, holon_api::Value> =
            row.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        let outcomes = holon_api::computed::resolve_computed_fields(
            &registry.compiled_fields_for("person"),
            &mut row,
        );
        assert_eq!(outcomes["display_name"], Ok(()));
        let display = row
            .get("display_name")
            .expect("display_name should be computed");
        assert_eq!(
            display,
            &holon_api::Value::String("Engineer — alice@example.com".to_string()),
            "display_name should concatenate role and email"
        );
    }

    #[test]
    fn the_live_seat_handles_missing_optional_fields() {
        let registry = create_default_registry().unwrap();
        let mut row = holon_api::StorageEntity::new();
        row.insert("id".into(), holon_api::Value::String("p2".to_string()));
        row.insert(
            "email".into(),
            holon_api::Value::String("bob@example.com".to_string()),
        );
        // role is NOT set — the expression should take the else branch

        let mut row: HashMap<String, holon_api::Value> =
            row.into_iter().map(|(k, v)| (k.to_string(), v)).collect();
        let outcomes = holon_api::computed::resolve_computed_fields(
            &registry.compiled_fields_for("person"),
            &mut row,
        );
        assert_eq!(outcomes["display_name"], Ok(()));
        let display = row
            .get("display_name")
            .expect("display_name should be computed");
        assert_eq!(
            display,
            &holon_api::Value::String("bob@example.com".to_string()),
            "display_name should fall back to email when role is absent"
        );
    }

    /// The FK is a property of `id_references`, not of being a bundled type.
    /// A type that names a referent gets the FK; a FREE-STANDING one owns its
    /// identity and must get none — `person` is free-standing, so a DDL
    /// anchoring it to `block` would recreate the coupling the datatype
    /// generalization removed.
    #[test]
    fn extension_table_ddl_has_a_foreign_key_only_when_the_type_references_one() {
        let yaml = std::fs::read_to_string("../../assets/default/types/person.yaml")
            .expect("person.yaml not found");
        let free_standing: TypeDefinition = serde_yaml::from_str(&yaml).unwrap();
        assert!(
            free_standing.id_references.is_none(),
            "person is the free-standing seed type; this test's premise changed"
        );
        let sql = free_standing.to_create_table_sql();
        assert!(
            !sql.contains("REFERENCES"),
            "a free-standing type's table must anchor to nothing: {sql}"
        );

        let mut referencing = free_standing;
        referencing.id_references = Some("block".to_string());
        let sql = referencing.to_create_table_sql();
        assert!(
            sql.contains("REFERENCES \"block\"(id)"),
            "a type declaring `id_references: block` must FK to it: {sql}"
        );
    }
}
