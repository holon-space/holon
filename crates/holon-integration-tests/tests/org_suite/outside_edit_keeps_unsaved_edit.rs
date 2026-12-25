//! A change made in Holon that is not on disk yet, and an outside save of the
//! same page file. Each change of either side reaches the store, or a
//! condition names the field and a conflict copy holds the whole save.
//!
//! Runs on the full app, because only there the Loro mode has its live text
//! authority. Each case is a page of its own, so one boot stages many cases.
//!
//! @pbt kind harness
//! @pbt covers outside-edit-keeps-unsaved-edit — a Holon change that is not on
//! disk yet and an outside save of the same block lose nothing without a
//! condition, with the Loro store and without it

use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use holon_api::EntityUri;
use holon_api::InlineMark;
use holon_api::Value;
use holon_filesystem::DocumentManager;
use holon_filesystem::FileSystem;
use holon_filesystem::RENDERER_VERSION;
use holon_filesystem::base_sidecar::BaseSidecars;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::polling;
use holon_integration_tests::test_tracing::SpanCollector;
use holon_integration_tests::test_tracing::attach_scope_to_runtime;
use holon_integration_tests::test_tracing::begin_test_scope;
use holon_org_format::org_props;
use holon_org_format::parser::parse_org_file;
use holon_turso::turso::ConnectOpts;
use holon_turso::turso::TursoBackend;
use proptest::prelude::*;
use proptest::test_runner::Config;
use proptest::test_runner::TestCaseError;
use proptest::test_runner::TestRunner;

/// The text of the probe block: what is typed at the end of each of its words.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
struct Text {
    headline: &'static str,
    /// Behind the first word of the body, without a space before it: a space
    /// there could be the one before `body` or the one behind it.
    first: &'static str,
    /// Behind the second word of the body.
    body: &'static str,
    bold: bool,
}

impl Text {
    fn typed(&self) -> [&'static str; 3] {
        [self.headline, self.first, self.body]
    }

    fn body(&self) -> String {
        format!("body{} line{}", self.first, self.body)
    }
}

/// The blocks of a page; `added` and `beside` are Holon's.
const BLOCKS: [&str; 7] = [
    "parent", "near", "probe", "other", "last", "added", "beside",
];

/// Where the probe and its sibling `Other` stand. `Near` is always the first
/// child of `Parent` in the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Place {
    /// `Parent` holds `Near`, `Probe`, then `Other`.
    #[default]
    Base,
    ProbeUnderOther,
    ProbeAtTop,
    ProbeAfterOther,
    OtherUnderProbe,
}

/// The fields of the probe, as one side leaves them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Fields {
    text: Text,
    task: Option<&'static str>,
    owner: Option<&'static str>,
    tags: BTreeSet<&'static str>,
    place: Place,
}

impl Default for Fields {
    fn default() -> Self {
        Self {
            text: Text::default(),
            task: Some("TODO"),
            owner: Some("base"),
            tags: BTreeSet::from(["red"]),
            place: Place::Base,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Deleted {
    Probe,
    Parent,
}

/// What Holon does beside the probe. None of it moves the probe or `Other`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
enum Beside {
    #[default]
    Nothing,
    /// Deletes `Near`, the line before the probe.
    DeletesNear,
    /// Adds a line as the first child of `Parent`.
    AddsFirst,
    /// Adds a line after `Near`.
    AddsBetween,
}

impl Beside {
    fn adds(self) -> bool {
        matches!(self, Beside::AddsFirst | Beside::AddsBetween)
    }
}

/// What the outside editor saves.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Outside {
    Fields(Fields),
    Deletes(Deleted),
}

/// Who makes the change of the text that is not on disk.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Author {
    Here,
    /// Another device, whose ops arrive in this store. Loro mode only.
    Peer,
}

#[derive(Debug, Clone)]
struct Case {
    holon: Fields,
    /// Holon adds a child block under the probe.
    adds_child: bool,
    /// Holon deletes `Other`. Only where neither side gives `Other` another
    /// place.
    deletes_other: bool,
    beside: Beside,
    author: Author,
    outside: Outside,
}

impl Case {
    fn new(holon: Fields, outside: Outside) -> Self {
        Self {
            holon,
            adds_child: false,
            deletes_other: false,
            beside: Beside::Nothing,
            author: Author::Here,
            outside,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Boot {
    /// The app runs all the time.
    Runs,
    /// The app runs, and the block table does not have Holon's change yet when
    /// the editor saves.
    RunsAhead,
    /// The app stops with the change not on disk, and the save happens before
    /// the next start.
    Restarts,
    /// As `Restarts`, but a kill ends the app before it can record anything
    /// about the change, and the app started on rows without a base.
    KilledWithoutBase,
    /// The app runs during the save, and stops and starts after it.
    StartsAgain,
}

/// Whether `line` is what the notice is about. A notice about a file has the
/// blocks that it is about in its reason; a text in a notice names none.
fn is_about(notice: &holon_conditions::Condition, line: &str) -> bool {
    use holon_conditions::ConditionKind::*;
    match &notice.reason {
        CrashWriteAmbiguous { blocks } => blocks.iter().any(|b| b == line),
        ContainerTitleRefused { block } => block == line,
        CompanionPageIdOverruled {
            existing_id,
            companion_id,
        } => [existing_id, companion_id].iter().any(|b| *b == line),
        _ => notice.subject == line,
    }
}

/// The line and the fields of each notice of an overruled edit of the probe or
/// of `Other`.
fn overruled_notices(
    notices: &[holon_conditions::Condition],
    at: usize,
) -> Vec<(&'static str, Vec<String>)> {
    use holon_conditions::ConditionKind::FileEditOverruled;
    use holon_conditions::HolonChange;
    let page_file = format!("/{}.org", page(at));
    let mut told = Vec::new();
    for line in ["probe", "other"] {
        for notice in notices.iter().filter(|c| is_about(c, &id(at, line))) {
            let FileEditOverruled { file, change, .. } = &notice.reason else {
                continue;
            };
            if file.ends_with(&page_file) {
                let fields = match change {
                    HolonChange::Edited { fields } => fields.clone(),
                    HolonChange::Deleted | HolonChange::Moved => Vec::new(),
                };
                told.push((line, fields));
            }
        }
    }
    told
}

/// Whether the notices tell of the conflict of `field`. Only a place can be in
/// conflict for `Other` too.
fn names_field(told: &[(&'static str, Vec<String>)], field: &str) -> bool {
    told.iter()
        .filter(|(line, _)| *line == "probe" || field == "place")
        .any(|(_, fields)| fields.iter().any(|f| f.starts_with(field)))
}

const PLACES: [Place; 5] = [
    Place::Base,
    Place::ProbeUnderOther,
    Place::ProbeAtTop,
    Place::ProbeAfterOther,
    Place::OtherUnderProbe,
];

/// The line whose place is in conflict: a row for each place of Holon, a
/// column for each place of the file, both in the order of `PLACES`.
#[rustfmt::skip]
const LINE_IN_CONFLICT: [[Option<&str>; 5]; 5] = {
    const NONE: Option<&str> = None;
    const PROBE: Option<&str> = Some("probe");
    const OTHER: Option<&str> = Some("other");
    [
        [NONE, NONE,  NONE,  NONE,  NONE],
        [NONE, NONE,  PROBE, PROBE, OTHER],
        [NONE, PROBE, NONE,  PROBE, NONE],
        [NONE, PROBE, PROBE, NONE,  OTHER],
        [NONE, PROBE, NONE,  OTHER, NONE],
    ]
};

/// Whether a notice can name `field` of `line`. Without a conflict of two
/// places only the probe can have one: the file puts it below the `Other` that
/// Holon deleted.
fn can_name(line: &str, field: &str, holon: Place, file: Place) -> bool {
    let of_place = LINE_IN_CONFLICT[holon as usize][file as usize];
    let in_conflict = of_place.filter(|_| field.starts_with("place"));
    line == in_conflict.unwrap_or("probe")
}

impl Boot {
    fn saves_while_closed(self) -> bool {
        matches!(self, Boot::Restarts | Boot::KilledWithoutBase)
    }
}

fn page(case: usize) -> String {
    format!("unsaved{case}")
}

fn id(case: usize, block: &str) -> String {
    format!("block:{}-{block}", page(case))
}

fn content(case: usize, text: &Text) -> String {
    format!("Probe{case}{}\n{}", text.headline, text.body())
}

/// The page file with the probe as `fields` has it.
fn render(case: usize, fields: &Fields) -> String {
    let heading = |level: usize, headline: String, block: &str, drawer: &str, body: &str| {
        let page = page(case);
        format!(
            "{} {headline}\n:PROPERTIES:\n:ID: {page}-{block}\n{drawer}:END:\n{body}",
            "*".repeat(level),
        )
    };
    let probe = |level: usize| {
        let text = &fields.text;
        let word = if text.bold {
            format!("*Probe{case}*")
        } else {
            format!("Probe{case}")
        };
        let task = fields.task.map(|t| format!("{t} ")).unwrap_or_default();
        let tags = if fields.tags.is_empty() {
            String::new()
        } else {
            let tags: Vec<&str> = fields.tags.iter().copied().collect();
            format!(" :{}:", tags.join(":"))
        };
        let drawer = fields.owner.map(|o| format!(":owner: {o}\n"));
        heading(
            level,
            format!("{task}{word}{}{tags}", text.headline),
            "probe",
            &drawer.unwrap_or_default(),
            &format!("{}\n", text.body()),
        )
    };
    let other = |level: usize| heading(level, "Other".into(), "other", "", "");
    let parent = heading(1, "Parent".into(), "parent", "", "");
    let parent = parent + heading(2, "Near".into(), "near", "", "").as_str();
    let last = heading(1, "Last".into(), "last", "", "");
    let blocks = match fields.place {
        Place::Base => [parent, probe(2), other(2), last],
        Place::ProbeUnderOther => [parent, other(2), probe(3), last],
        Place::ProbeAtTop => [parent, other(2), last, probe(1)],
        Place::ProbeAfterOther => [parent, other(2), probe(2), last],
        Place::OtherUnderProbe => [parent, probe(2), other(3), last],
    };
    format!(
        "#+TITLE: {page}\n#+ID: {page}\n{}",
        blocks.concat(),
        page = page(case)
    )
}

fn render_outside(case: usize, outside: &Outside) -> String {
    let all = match outside {
        Outside::Fields(fields) => return render(case, fields),
        Outside::Deletes(_) => render(case, &Fields::default()),
    };
    let cut = |from: &str, to: &str| {
        let start = all.find(from).expect("the block to delete");
        let end = all.find(to).expect("the block after it");
        format!("{}{}", &all[..start], &all[end..])
    };
    match outside {
        Outside::Deletes(Deleted::Probe) => cut("** TODO Probe", "** Other"),
        Outside::Deletes(Deleted::Parent) => cut("* Parent", "* Last"),
        Outside::Fields(_) => unreachable!(),
    }
}

/// The parents of the probe and of `Other`.
fn parents(case: usize, place: Place) -> (String, String) {
    let at = |block: &str| id(case, block);
    let page = format!("block:{}", page(case));
    match place {
        Place::Base | Place::ProbeAfterOther => (at("parent"), at("parent")),
        Place::ProbeUnderOther => (at("other"), at("parent")),
        Place::ProbeAtTop => (page, at("parent")),
        Place::OtherUnderProbe => (at("parent"), at("probe")),
    }
}

/// The merge of one value of three: the side that changed it, else Holon's.
/// `true` when both changed it apart.
fn pick<T: PartialEq + Clone>(base: &T, holon: &T, file: &T) -> (T, bool) {
    if holon == base {
        (file.clone(), false)
    } else {
        (holon.clone(), file != base && file != holon)
    }
}

/// What the store must hold after the save, and the fields a condition must
/// name.
struct Expected {
    content: String,
    bold: bool,
    task: Option<&'static str>,
    owner: Option<&'static str>,
    tags: BTreeSet<&'static str>,
    parents: (String, String),
    /// Whether the probe stands before `Other`, where one parent holds both.
    probe_first: Option<bool>,
    conflicts: BTreeSet<&'static str>,
}

/// Whether both sides type into one word.
fn into_one_word(holon: &Text, file: &Text) -> bool {
    std::iter::zip(holon.typed(), file.typed()).any(|(a, b)| !a.is_empty() && !b.is_empty())
}

fn expected(case: usize, change: &Case, file: &Fields) -> Expected {
    let holon = &change.holon;
    let base = Fields::default();
    let mut conflicts = BTreeSet::new();

    let (text, both) = pick(&base.text, &holon.text, &file.text);
    let text = if !both {
        text
    } else if holon.text.bold || file.text.bold || into_one_word(&holon.text, &file.text) {
        conflicts.insert("text");
        text
    } else {
        Text {
            headline: pick(&"", &holon.text.headline, &file.text.headline).0,
            first: pick(&"", &holon.text.first, &file.text.first).0,
            body: pick(&"", &holon.text.body, &file.text.body).0,
            bold: false,
        }
    };

    let (task, both) = pick(&base.task, &holon.task, &file.task);
    if both {
        conflicts.insert("task_state");
    }
    let (owner, both) = pick(&base.owner, &holon.owner, &file.owner);
    if both {
        conflicts.insert("owner");
    }
    let tags = ["red", "blue", "green"]
        .into_iter()
        .filter(|tag| {
            let has = |fields: &Fields| fields.tags.contains(tag);
            pick(&has(&base), &has(holon), &has(file)).0
        })
        .collect();

    // Moves of different blocks both stand, with two exceptions: moves that
    // would put each block below the other, and `ProbeAfterOther`, which gives
    // both blocks another place in their order.
    let (place, both) = pick(&base.place, &holon.place, &file.place);
    let mut parents_of = parents(case, place);
    if both {
        let moves_other = |p: Place| p == Place::OtherUnderProbe;
        let crossed = [holon.place, file.place]
            .iter()
            .any(|p| matches!(p, Place::ProbeUnderOther | Place::ProbeAfterOther));
        if moves_other(holon.place) == moves_other(file.place) || crossed {
            conflicts.insert("place");
        } else {
            let (probe_side, other_side) = if moves_other(holon.place) {
                (file.place, holon.place)
            } else {
                (holon.place, file.place)
            };
            parents_of = (parents(case, probe_side).0, parents(case, other_side).1);
        }
    }
    if change.deletes_other && file.place == Place::ProbeUnderOther {
        conflicts.insert("place");
        parents_of = parents(case, holon.place);
    }
    Expected {
        content: content(case, &text),
        bold: text.bold,
        task,
        owner,
        tags,
        parents: parents_of,
        probe_first: match place {
            _ if conflicts.contains("place") || both => None,
            Place::Base => Some(true),
            Place::ProbeAfterOther => Some(false),
            _ => None,
        },
        conflicts,
    }
}

/// The live blocks after the delete, and the deleted blocks that need a notice
/// because Holon changed them. A changed block stays, with the ones above it
/// up to the first block still in the file.
fn kept_after_delete(
    case: &Case,
    deleted: Deleted,
) -> (BTreeSet<&'static str>, BTreeSet<&'static str>) {
    let holon = &case.holon;
    let base = Fields::default();
    let above: HashMap<&str, &str> = match holon.place {
        Place::Base | Place::ProbeAfterOther => {
            HashMap::from([("probe", "parent"), ("other", "parent"), ("added", "probe")])
        }
        Place::ProbeUnderOther => {
            HashMap::from([("probe", "other"), ("other", "parent"), ("added", "probe")])
        }
        Place::ProbeAtTop => HashMap::from([("other", "parent"), ("added", "probe")]),
        Place::OtherUnderProbe => {
            HashMap::from([("probe", "parent"), ("other", "probe"), ("added", "probe")])
        }
    };
    let gone: BTreeSet<&'static str> = match deleted {
        Deleted::Probe => BTreeSet::from(["probe", "added"]),
        Deleted::Parent => BTreeSet::from(["parent", "near", "probe", "other", "added", "beside"]),
    };
    let moved_probe = matches!(
        holon.place,
        Place::ProbeUnderOther | Place::ProbeAtTop | Place::ProbeAfterOther
    );
    let edited = Fields {
        place: base.place,
        ..holon.clone()
    } != base;
    let mut changed = BTreeSet::new();
    if edited || moved_probe {
        changed.insert("probe");
    }
    if matches!(holon.place, Place::OtherUnderProbe | Place::ProbeAfterOther) {
        changed.insert("other");
    }
    if case.adds_child {
        changed.insert("added");
    }
    if case.beside.adds() {
        changed.insert("beside");
    }
    let mut stays = BTreeSet::new();
    for block in &changed {
        let mut at = Some(*block);
        while let Some(block) = at.filter(|b| gone.contains(b) || *b == "other") {
            let block = BLOCKS
                .into_iter()
                .find(|b| *b == block)
                .expect("a block of the page");
            stays.insert(block);
            at = match block {
                "beside" => Some("parent"),
                _ => above.get(block).copied(),
            };
        }
    }
    let all = BLOCKS.into_iter().filter(|b| match *b {
        "near" => case.beside != Beside::DeletesNear,
        "added" => case.adds_child,
        "beside" => case.beside.adds(),
        _ => true,
    });
    let live = all
        .filter(|b| !gone.contains(b) || stays.contains(b))
        .collect();
    // The user deleted no line that only Holon had: its parent is named for it.
    let named = changed.into_iter().filter(|b| gone.contains(b));
    let named = named.map(|b| match b {
        "added" => "probe",
        "beside" => "parent",
        _ => b,
    });
    (live, named.collect())
}

#[derive(Debug)]
struct Row {
    content: String,
    parent: String,
    bold: bool,
    task: Option<String>,
    owner: Option<String>,
}

struct Vault {
    env: TestEnvironment,
    loro: bool,
    next_case: Cell<usize>,
}

impl Vault {
    async fn boot(rt: Arc<tokio::runtime::Runtime>, loro: bool) -> Self {
        SpanCollector::global();
        let env = TestEnvironment::new(rt).expect("TestEnvironment::new");
        env.set_enable_loro(loro);
        env.start_app(true).await.expect("start_app");
        Self {
            env,
            loro,
            next_case: Cell::new(0),
        }
    }

    fn path(&self, case: usize) -> PathBuf {
        self.env.org_root().join(format!("{}.org", page(case)))
    }

    async fn op(&self, name: &str, params: &[(&str, Value)]) {
        let params = params
            .iter()
            .map(|(k, v)| (k.to_string(), v.clone()))
            .collect();
        self.env
            .execute_operation("block", name, params)
            .await
            .unwrap_or_else(|e| panic!("{name}: {e:#}"));
    }

    async fn set_field(&self, case: usize, field: &str, value: Value) {
        self.op(
            "set_field",
            &[
                ("id", Value::String(id(case, "probe"))),
                ("field", Value::String(field.into())),
                ("value", value),
            ],
        )
        .await;
    }

    /// The change of Holon, through the operations the app uses.
    async fn change_in_holon(&self, case: usize, change: &Case) {
        let (base, want) = (Fields::default(), &change.holon);
        let probe = Value::String(id(case, "probe"));
        let optional = |v: Option<&str>| v.map_or(Value::Null, |v| Value::String(v.into()));
        if want.text.typed() != base.text.typed() {
            match change.author {
                Author::Here => {
                    let text = content(case, &want.text);
                    self.set_field(case, "content", Value::String(text)).await
                }
                Author::Peer => self.edit_on_peer(case, &want.text).await,
            }
        }
        if want.text.bold {
            let end = format!("Probe{case}").len() as i64;
            let mark = serde_json::to_string(&InlineMark::Bold).expect("a mark serializes");
            self.op(
                "apply_mark",
                &[
                    ("id", probe.clone()),
                    ("range_start", Value::Integer(0)),
                    ("range_end", Value::Integer(end)),
                    ("mark_json", Value::String(mark)),
                ],
            )
            .await;
        }
        if want.task != base.task {
            let task = want
                .task
                .map_or(Value::REMOVED, |task| Value::String(task.into()));
            self.set_field(case, "task_state", task).await;
        }
        if want.owner != base.owner {
            self.set_field(case, "owner", optional(want.owner)).await;
        }
        for tag in want.tags.symmetric_difference(&base.tags) {
            let op = if want.tags.contains(tag) {
                "add_tag"
            } else {
                "remove_tag"
            };
            let tag = Value::String(tag.to_string());
            self.op(op, &[("id", probe.clone()), ("tag", tag)]).await;
        }
        let moved = match want.place {
            Place::Base => None,
            Place::ProbeUnderOther => Some(("probe", id(case, "other"), None)),
            Place::ProbeAtTop => Some((
                "probe",
                format!("block:{}", page(case)),
                Some(id(case, "last")),
            )),
            Place::ProbeAfterOther => Some(("probe", id(case, "parent"), Some(id(case, "other")))),
            Place::OtherUnderProbe => Some(("other", id(case, "probe"), None)),
        };
        if let Some((block, parent, after)) = moved {
            let mut params = vec![
                ("id", Value::String(id(case, block))),
                ("parent_id", Value::String(parent)),
            ];
            params.extend(after.map(|after| ("after_block_id", Value::String(after))));
            self.op("move_block", &params).await;
        }
        if change.deletes_other {
            let other = Value::String(id(case, "other"));
            self.op("delete", &[("id", other)]).await;
        }
        if change.beside == Beside::DeletesNear {
            let near = Value::String(id(case, "near"));
            self.op("delete", &[("id", near)]).await;
        }
        if change.beside.adds() {
            let beside = Value::String(id(case, "beside"));
            let parent = Value::String(id(case, "parent"));
            self.op(
                "create",
                &[
                    ("id", beside.clone()),
                    ("parent_id", parent.clone()),
                    ("content", Value::String("Beside".into())),
                    ("content_type", Value::String("text".into())),
                ],
            )
            .await;
            let mut params = vec![("id", beside), ("parent_id", parent)];
            if change.beside == Beside::AddsBetween {
                params.push(("after_block_id", Value::String(id(case, "near"))));
            }
            self.op("move_block", &params).await;
        }
        if change.adds_child {
            self.op(
                "create",
                &[
                    ("id", Value::String(id(case, "added"))),
                    ("parent_id", probe),
                    ("content", Value::String("Added".into())),
                    ("content_type", Value::String("text".into())),
                ],
            )
            .await;
        }
    }

    /// Another device types the suffixes; its ops are imported here.
    async fn edit_on_peer(&self, case: usize, text: &Text) {
        let store = self.env.loro_doc_store().expect("the Loro store").clone();
        let doc = store
            .read()
            .await
            .get_doc(holon_loro::DocScope::Global)
            .await
            .expect("the global doc");
        let peer = loro::LoroDoc::new();
        let snapshot = doc.export_snapshot();
        peer.import(&snapshot.expect("export the store"))
            .expect("import on the peer");
        let before = peer.oplog_vv();
        let tree = peer.get_tree(holon_loro::TREE_NAME);
        let probe = format!("{}-probe", page(case));
        let node = tree
            .nodes()
            .into_iter()
            .find(|node| {
                let meta = tree.get_meta(*node).expect("meta of a node");
                meta.get(holon_loro::STABLE_ID)
                    .and_then(|v| v.into_value().ok())
                    .and_then(|v| v.into_string().ok())
                    .is_some_and(|stable| stable.as_str() == probe)
            })
            .expect("the probe in the peer's tree");
        let live = tree
            .get_meta(node)
            .expect("meta of the probe")
            .ensure_mergeable_text(holon_loro::CONTENT_RAW)
            .expect("the probe's text");
        live.insert(live.len_unicode(), text.body)
            .expect("type behind the second word of the body");
        live.insert(format!("Probe{case}\nbody").len(), text.first)
            .expect("type behind the first word of the body");
        live.insert(format!("Probe{case}").len(), text.headline)
            .expect("type in the headline");
        peer.commit();
        doc.apply_update_with_origin(
            holon_loro::WriteOrigin::Probe("unsaved_peer_edit"),
            &peer
                .export(loro::ExportMode::updates(&before))
                .expect("export the peer's edit"),
        )
        .expect("import the peer's edit");
    }

    async fn row(&self, case: usize, block: &str) -> Option<Row> {
        let rows = self
            .env
            .query_sql(&format!(
                "SELECT content, parent_id, marks, properties FROM block_raw WHERE id = '{}'",
                id(case, block)
            ))
            .await
            .expect("query block_raw");
        rows.first().map(|r| {
            let text = |name: &str| r.get(name).and_then(|v| v.as_string()).map(str::to_string);
            let bag = match r.get("properties") {
                Some(Value::Object(bag)) => bag.clone(),
                None | Some(Value::Null) => HashMap::new(),
                other => panic!("`properties` is not an object: {other:?}"),
            };
            let property = |key: &str| {
                bag.get(key)
                    .and_then(|v| v.as_string())
                    .map(str::to_string)
                    .filter(|v| !v.is_empty())
            };
            Row {
                content: text("content").expect("content column"),
                parent: text("parent_id").expect("parent_id column"),
                bold: format!("{:?}", r.get("marks")).contains("Bold"),
                task: property("task_state"),
                owner: property("owner"),
            }
        })
    }

    async fn tags(&self, case: usize) -> BTreeSet<String> {
        self.env
            .query_sql(&format!(
                "SELECT tag FROM block_tags WHERE block_id = '{}'",
                id(case, "probe")
            ))
            .await
            .expect("query block_tags")
            .iter()
            .map(|r| {
                let tag = r.get("tag").and_then(|v| v.as_string());
                tag.expect("tag column").to_string()
            })
            .collect()
    }

    fn notices(&self) -> Vec<holon_conditions::Condition> {
        self.env
            .injector()
            .expect("injector")
            .resolve::<Arc<holon_conditions::ConditionBus>>()
            .current()
    }

    /// The `Debug` text of each condition that names the page or a block of it.
    fn conditions(&self, case: usize) -> Vec<String> {
        let page = page(case);
        self.notices()
            .into_iter()
            .map(|c| format!("{c:?}"))
            .filter(|c| c.contains(&format!("{page}-")) || c.contains(&format!("{page}.")))
            .collect()
    }

    async fn conflict_copies(&self, case: usize) -> Vec<String> {
        let files = self
            .env
            .org_fs
            .scan_directory(self.env.org_root())
            .await
            .expect("scan the vault")
            .files;
        let mut copies = Vec::new();
        for path in files {
            let name = path.file_name().and_then(|n| n.to_str()).expect("a name");
            if name.starts_with(&format!("{}.", page(case)))
                && holon_core::conflict_copy::is_conflict_copy(&path)
            {
                copies.push(self.disk(&path).await);
            }
        }
        copies
    }

    async fn disk(&self, path: &std::path::Path) -> String {
        self.env
            .org_fs
            .read_to_string(path)
            .await
            .unwrap_or_else(|e| panic!("read {}: {e}", path.display()))
    }

    async fn save(&self, case: usize, text: &str) {
        self.env
            .write_org_file(&format!("{}.org", page(case)), text)
            .await
            .expect("the editor saves");
    }

    async fn saved(&self) {
        let seq = self.env.org_fs.last_change_seq();
        if self.env.is_running() {
            self.env
                .wait_for_org_change_processed(seq, Duration::from_secs(60))
                .await;
            self.env.settle().await;
        }
    }

    /// Start on the rows of a vault whose bases Holon never stored.
    async fn start_without_bases(&mut self) {
        self.env.stop_app().await.expect("stop_app");
        let db = TursoBackend::open_database(self.env.temp_path().join("test.db"));
        let store = db.expect("open the store").connect(ConnectOpts::new());
        let emptied = store
            .expect("connect")
            .execute("UPDATE file SET base_hash = ''");
        emptied.expect("empty the bases");
        self.env.start_app(true).await.expect("start");
        self.env.settle().await;
    }

    /// Stage `cases` on pages of their own and check each one.
    async fn run(&mut self, cases: &[Case], boot: Boot) -> Result<(), String> {
        let first = self.next_case.get();
        self.next_case.set(first + cases.len());
        let numbered: Vec<(usize, &Case)> = (first..).zip(cases).collect();

        for (at, _) in &numbered {
            self.save(*at, &render(*at, &Fields::default())).await;
        }
        self.saved().await;
        let held = match boot {
            Boot::RunsAhead => {
                let projector = self.env.loro_sync_handle().expect("the projector");
                Some(projector.hold_outbound().await)
            }
            _ => None,
        };
        if boot == Boot::KilledWithoutBase {
            self.start_without_bases().await;
            // Not even the base that a write starts from gets stored.
            self.env.org_fs.fail_write_commits(0..usize::MAX);
        }
        for (at, case) in &numbered {
            // The disk refuses Holon's write until the editor has saved, so the
            // change stays off disk for as long as the case needs it.
            self.env.org_fs.arm_write_failure(&self.path(*at));
            self.change_in_holon(*at, case).await;
        }
        if boot == Boot::RunsAhead {
            for (at, case) in &numbered {
                let row = self.row(*at, "probe").await.expect("the probe's row");
                assert!(
                    row.task.as_deref() == Fields::default().task
                        || case.holon.task == Fields::default().task,
                    "RIG: case {at}: the table has Holon's change before the save: {row:?}"
                );
            }
        } else {
            self.wait_for_holon(&numbered).await;
        }
        if boot == Boot::Restarts
            && let Err(e) = self.env.stop_app().await
        {
            let e = format!("{e:#}");
            assert!(e.contains("refused the org write-back"), "stop_app: {e}");
        }
        if boot == Boot::KilledWithoutBase {
            self.env.kill_app().await.expect("kill_app");
            self.env.org_fs.clear_failing_write_commits();
        }
        for (at, case) in &numbered {
            assert_eq!(
                self.disk(&self.path(*at)).await,
                render(*at, &Fields::default()),
                "case {at} is not staged: Holon's change is on disk"
            );
            self.save(*at, &render_outside(*at, &case.outside)).await;
            self.env.org_fs.clear_write_faults(&self.path(*at));
        }
        if boot.saves_while_closed() {
            self.env.start_app(true).await.expect("restart");
        }
        if held.is_some() {
            let saves = self.env.org_fs.last_change_seq();
            self.env
                .wait_for_org_change_processed(saves, Duration::from_secs(60))
                .await;
        }
        drop(held);
        self.saved().await;
        let mut wrong = Vec::new();
        for (at, case) in &numbered {
            if let Err(e) = self.check(*at, case, boot).await {
                wrong.push(format!(
                    "loro={} {boot:?} case {at} {case:?}:\n{e}",
                    self.loro
                ));
            }
        }
        if !wrong.is_empty() {
            return Err(wrong.join("\n"));
        }

        if boot == Boot::StartsAgain {
            let before = self.at_rest(&numbered).await;
            self.env.stop_app().await.expect("stop_app");
            self.env.start_app(true).await.expect("start again");
            self.env.settle().await;
            let after = self.at_rest(&numbered).await;
            if after != before {
                return Err(format!(
                    "loro={}: a restart at rest changed {before:#?} into {after:#?}",
                    self.loro
                ));
            }
        }

        let copies = self.all_conflict_copies(&numbered).await;
        let mut next = Vec::new();
        for (at, case) in &numbered {
            next.push(self.next_save(*at, case).await);
        }
        self.saved().await;
        for ((at, case), next) in numbered.iter().zip(next) {
            self.check_next(*at, next).await.map_err(|e| {
                format!(
                    "loro={} {boot:?} case {at} {case:?}, next save:\n{e}",
                    self.loro
                )
            })?;
        }
        let after = self.all_conflict_copies(&numbered).await;
        if after != copies {
            return Err(format!(
                "loro={}: a save that nothing contradicts left a conflict copy: {after:?}, \
                 before it {copies:?}",
                self.loro
            ));
        }
        // A failed ingest is tried again, so the store alone does not show it.
        let failed: Vec<String> = SpanCollector::global()
            .captured_problems()
            .into_iter()
            .map(|problem| problem.message)
            .filter(|message| {
                message.contains("ingest FAILED")
                    && numbered
                        .iter()
                        .any(|(at, _)| message.contains(&format!("{}.org", page(*at))))
            })
            .collect();
        if !failed.is_empty() {
            return Err(format!(
                "loro={} {boot:?}: ingests failed: {failed:#?}",
                self.loro
            ));
        }
        Ok(())
    }

    /// The probe's row, the file and the conflict copies of each page.
    async fn at_rest(&self, cases: &[(usize, &Case)]) -> Vec<(String, String, Vec<String>)> {
        let mut pages = Vec::new();
        for (at, _) in cases {
            pages.push((
                format!("{:?}", self.row(*at, "probe").await),
                self.disk(&self.path(*at)).await,
                self.conflict_copies(*at).await,
            ));
        }
        pages
    }

    async fn all_conflict_copies(&self, cases: &[(usize, &Case)]) -> Vec<Vec<String>> {
        let mut copies = Vec::new();
        for (at, _) in cases {
            copies.push(self.conflict_copies(*at).await);
        }
        copies
    }

    /// Wait until each change of Holon is in the table the write-back reads.
    async fn wait_for_holon(&self, cases: &[(usize, &Case)]) {
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        for (at, case) in cases {
            loop {
                let row = self.row(*at, "probe").await.expect("the probe's row");
                let added = self.row(*at, "added").await.is_some();
                let other = self.row(*at, "other").await.is_some();
                let near = self.row(*at, "near").await.is_some();
                let beside = self.row(*at, "beside").await.is_some();
                if row.content == content(*at, &case.holon.text)
                    && row.bold == case.holon.text.bold
                    && row.task.as_deref() == case.holon.task
                    && row.owner.as_deref() == case.holon.owner
                    && row.parent == parents(*at, case.holon.place).0
                    && added == case.adds_child
                    && other != case.deletes_other
                    && near != (case.beside == Beside::DeletesNear)
                    && beside == case.beside.adds()
                {
                    break;
                }
                assert!(
                    std::time::Instant::now() < deadline,
                    "case {at} {case:?}: the change never reached the table: {row:?}"
                );
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
    }

    async fn check(&self, at: usize, case: &Case, boot: Boot) -> Result<(), String> {
        let named = self.conditions(at);
        let copies = self.conflict_copies(at).await;
        let file = match &case.outside {
            Outside::Deletes(deleted) => {
                let (live, undone) = kept_after_delete(case, *deleted);
                for block in BLOCKS {
                    let holds = self.row(at, block).await.is_some();
                    if holds != live.contains(block) {
                        return Err(format!("{block}: in the store {holds}, want {live:?} live"));
                    }
                }
                let kind = holon_conditions::ConditionKind::DELETED_BLOCK_CHANGED_IN_HOLON;
                let notices = self.notices();
                let tells = |line: &str| {
                    let mut of_the_delete =
                        notices.iter().filter(|c| c.reason.condition_kind() == kind);
                    of_the_delete.any(|c| is_about(c, line))
                };
                let told: BTreeSet<&str> =
                    BLOCKS.into_iter().filter(|b| tells(&id(at, b))).collect();
                if told != undone || !copies.is_empty() {
                    return Err(format!(
                        "undone deletes {undone:?}, notices about {told:?}, conflict copies {copies:?}, conditions {named:#?}"
                    ));
                }
                if !live.contains("probe") {
                    return self.check_disk(at, &live).await;
                }
                self.check_disk(at, &live).await?;
                &Fields::default()
            }
            Outside::Fields(file) => file,
        };

        let want = expected(at, case, file);
        let row = self.row(at, "probe").await.ok_or("the probe is lost")?;
        let other = self.row(at, "other").await;
        if case.deletes_other && other.is_some() {
            return Err("the file brought the block back that Holon deleted".into());
        }
        let near = self.row(at, "near").await.is_some();
        let beside = self.row(at, "beside").await.is_some();
        if matches!(case.outside, Outside::Fields(_))
            && (near, beside) != (case.beside != Beside::DeletesNear, case.beside.adds())
        {
            return Err(format!("in the store: Near {near}, Beside {beside}"));
        }
        let wrong =
            |what: &str, want: String| Err(format!("{what}: want {want}, the store holds {row:?}"));
        if want.content != row.content || want.bold != row.bold {
            return wrong("text", format!("{:?} bold={}", want.content, want.bold));
        }
        if row.task.as_deref() != want.task {
            return wrong("task state", format!("{:?}", want.task));
        }
        if row.owner.as_deref() != want.owner {
            return wrong("owner", format!("{:?}", want.owner));
        }
        let tags = self.tags(at).await;
        if !tags
            .iter()
            .map(String::as_str)
            .eq(want.tags.iter().copied())
        {
            return Err(format!("tags: want {:?}, found {tags:?}", want.tags));
        }
        let other_parent = other.map(|row| row.parent);
        if row.parent != want.parents.0
            || other_parent.as_ref().is_some_and(|p| *p != want.parents.1)
        {
            return Err(format!(
                "parents of Probe and Other: want {:?}, found {:?}",
                want.parents,
                (&row.parent, other_parent)
            ));
        }
        if matches!(case.outside, Outside::Deletes(_)) {
            return Ok(());
        }

        let told = overruled_notices(&self.notices(), at);
        let silent = want
            .conflicts
            .iter()
            .filter(|field| !names_field(&told, field))
            .collect::<Vec<_>>();
        if !silent.is_empty() || told.is_empty() != want.conflicts.is_empty() {
            return Err(format!(
                "the conditions must name exactly {:?}, they do not name {silent:?}: {named:#?}",
                want.conflicts
            ));
        }
        for (line, fields) in &told {
            let wrong = |f: &&String| !can_name(line, f, case.holon.place, file.place);
            if let Some(field) = fields.iter().find(wrong) {
                return Err(format!(
                    "a notice about the wrong line, {line}, names {field}: {named:#?}"
                ));
            }
        }
        for field in ["text", "task_state", "owner", "tags", "place"] {
            if !want.conflicts.contains(field) && names_field(&told, field) {
                return Err(format!(
                    "{field} is no conflict, yet a condition: {told:#?}"
                ));
            }
        }
        let want_copies: Vec<String> = if want.conflicts.is_empty() {
            Vec::new()
        } else {
            vec![render_outside(at, &case.outside)]
        };
        if copies != want_copies {
            return Err(format!(
                "conflict copies: want {want_copies:?}, found {copies:?}"
            ));
        }
        let saved_nothing = boot.saves_while_closed() && *file == Fields::default();
        if saved_nothing {
            return Ok(());
        }
        let disk = self.disk(&self.path(at)).await;
        let on_disk = |block: &str| disk.find(&format!(":ID: {}-{block}\n", page(at)));
        if let (Some(first), Some(other)) = (want.probe_first, on_disk("other"))
            && on_disk("probe").is_none_or(|probe| (probe < other) != first)
        {
            return Err(format!("Probe before Other: want {first}:\n{disk}"));
        }
        let headline = row.content.lines().next().expect("a headline");
        let headline = if row.bold {
            headline.replacen(&format!("Probe{at}"), &format!("*Probe{at}*"), 1)
        } else {
            headline.to_string()
        };
        if !disk.contains(&headline) {
            return Err(format!("the write-back left out {headline:?}:\n{disk}"));
        }
        let (_, body) = row.content.split_once('\n').expect("a body");
        if !disk.contains(&format!("\n{body}\n")) {
            return Err(format!("the write-back left out {body:?}:\n{disk}"));
        }
        Ok(())
    }

    /// The file holds the live blocks of the page and no other.
    async fn check_disk(&self, at: usize, live: &BTreeSet<&str>) -> Result<(), String> {
        let disk = self.disk(&self.path(at)).await;
        for block in BLOCKS {
            let holds = disk.contains(&format!(":ID: {}-{block}\n", page(at)));
            if holds != live.contains(block) {
                return Err(format!("{block}: on disk {holds}, want {live:?}:\n{disk}"));
            }
        }
        Ok(())
    }

    /// One more save, made of the file as it is now and contradicted by
    /// nothing in Holon: a delete again, or a new task state and headline.
    async fn next_save(&self, at: usize, case: &Case) -> Next {
        let disk = self.disk(&self.path(at)).await;
        if let Outside::Deletes(_) = case.outside {
            let end = disk.find("* Parent").or_else(|| disk.find("* Last"));
            let end = end.expect("a block of the page");
            self.save(at, &disk[..end]).await;
            return Next::Empty;
        }
        let line = disk
            .lines()
            .find(|l| l.starts_with('*') && l.contains(&format!("Probe{at}")))
            .unwrap_or_else(|| panic!("no probe in\n{disk}"));
        let stars = line.split(' ').next().expect("stars");
        self.save(
            at,
            &disk.replacen(line, &format!("{stars} DOING Probe{at} later"), 1),
        )
        .await;
        Next::Headline(format!("Probe{at} later"))
    }

    async fn check_next(&self, at: usize, next: Next) -> Result<(), String> {
        match next {
            Next::Empty => {
                for block in BLOCKS {
                    if let Some(row) = self.row(at, block).await {
                        return Err(format!(
                            "the second delete of {block} did not stand: {row:?}"
                        ));
                    }
                }
            }
            Next::Headline(headline) => {
                let row = self.row(at, "probe").await.ok_or("the probe is lost")?;
                if row.content.lines().next() != Some(headline.as_str())
                    || row.task.as_deref() != Some("DOING")
                    || row.bold
                {
                    return Err(format!("want DOING {headline:?}, the store holds {row:?}"));
                }
            }
        }
        Ok(())
    }
}

enum Next {
    Empty,
    Headline(String),
}

/// `bold`: draw an edit of the formatting.
fn fields(bold: bool) -> impl Strategy<Value = Fields> {
    let suffix = || prop_oneof![3 => Just(""), 1 => Just(" one"), 1 => Just(" two")];
    let value = |base: &'static str, other: [&'static str; 2]| {
        prop_oneof![
            3 => Just(Some(base)),
            1 => Just(Some(other[0])),
            1 => Just(Some(other[1])),
            1 => Just(None),
        ]
    };
    let tags = proptest::sample::subsequence(vec!["blue", "green", "red"], 0..=3);
    let place = prop_oneof![
        3 => Just(Place::Base),
        1 => Just(Place::ProbeUnderOther),
        1 => Just(Place::ProbeAtTop),
        1 => Just(Place::ProbeAfterOther),
        1 => Just(Place::OtherUnderProbe),
    ];
    (
        (
            suffix(),
            prop_oneof![3 => Just(""), 1 => Just("-one"), 1 => Just("-two")],
            suffix(),
            proptest::bool::weighted(if bold { 0.2 } else { 0.0 }),
        ),
        value("TODO", ["DOING", "DONE"]),
        value("base", ["ann", "bob"]),
        tags,
        place,
    )
        .prop_map(
            |((headline, first, body, bold), task, owner, tags, place)| Fields {
                text: Text {
                    headline,
                    first,
                    body,
                    bold,
                },
                task,
                owner,
                tags: tags.into_iter().collect(),
                place,
            },
        )
}

/// Without the Loro store the app has no operation that formats text, so there
/// only the file draws that edit.
fn case(loro: bool) -> impl Strategy<Value = Case> {
    let author = if loro {
        prop_oneof![Just(Author::Here), Just(Author::Peer)].boxed()
    } else {
        Just(Author::Here).boxed()
    };
    let outside = prop_oneof![
        4 => fields(true).prop_map(Outside::Fields),
        1 => Just(Outside::Deletes(Deleted::Probe)),
        1 => Just(Outside::Deletes(Deleted::Parent)),
    ];
    let holon = prop_oneof![1 => Just(Fields::default()), 4 => fields(loro)];
    let beside = prop_oneof![
        3 => Just(Beside::Nothing),
        1 => Just(Beside::DeletesNear),
        1 => Just(Beside::AddsFirst),
        1 => Just(Beside::AddsBetween),
    ];
    let drawn = (
        holon,
        any::<bool>(),
        proptest::bool::weighted(0.3),
        beside,
        author,
        outside,
    );
    drawn.prop_map(
        |(holon, adds_child, deletes_other, beside, author, outside)| {
            let stays_put = |place| {
                matches!(
                    place,
                    Place::Base | Place::ProbeUnderOther | Place::ProbeAtTop
                )
            };
            let deletes_other = deletes_other
                && holon.place == Place::Base
                && matches!(&outside, Outside::Fields(file) if stays_put(file.place));
            Case {
                holon,
                adds_child,
                deletes_other,
                beside,
                author,
                outside,
            }
        },
    )
}

fn static_examples(loro: bool) -> Vec<Case> {
    let base = Fields::default;
    let headline = |headline| Fields {
        text: Text {
            headline,
            ..Text::default()
        },
        ..base()
    };
    let body = |body| Fields {
        text: Text {
            body,
            ..Text::default()
        },
        ..base()
    };
    let first = |first| Fields {
        text: Text {
            first,
            ..Text::default()
        },
        ..base()
    };
    let bold = || Fields {
        text: Text {
            bold: true,
            ..Text::default()
        },
        ..base()
    };
    let task = |task| Fields { task, ..base() };
    let owner = |owner| Fields { owner, ..base() };
    let tags = |tags: &[&'static str]| Fields {
        tags: tags.iter().copied().collect(),
        ..base()
    };
    let place = |place| Fields { place, ..base() };
    let edits = |holon, file| Case::new(holon, Outside::Fields(file));
    let deletes = |holon, deleted| Case::new(holon, Outside::Deletes(deleted));
    let adds = |deleted| Case {
        adds_child: true,
        ..deletes(base(), deleted)
    };

    let beside = |beside, deleted| Case {
        beside,
        ..deletes(base(), deleted)
    };

    let edits_beside = |beside| Case {
        beside,
        ..edits(base(), headline(" outside"))
    };

    let mut cases = vec![
        // Text: another line, the same word, the same edit, formatting.
        edits(body(" inapp"), headline(" outside")),
        edits(headline(" inapp"), headline(" outside")),
        edits(headline(" same"), headline(" same")),
        edits(headline(" inapp"), bold()),
        // A field of one side, another field of the other side.
        edits(task(Some("DONE")), headline(" outside")),
        edits(owner(Some("ann")), headline(" outside")),
        edits(owner(None), headline(" outside")),
        edits(headline(" inapp"), task(None)),
        edits(headline(" inapp"), owner(None)),
        edits(base(), owner(None)),
        // The same field, different values.
        edits(task(Some("DONE")), task(Some("DOING"))),
        edits(owner(Some("ann")), owner(Some("bob"))),
        edits(owner(Some("ann")), owner(None)),
        edits(tags(&["red", "blue"]), tags(&["green"])),
        // Places.
        edits(place(Place::ProbeAtTop), headline(" outside")),
        edits(place(Place::ProbeAtTop), place(Place::ProbeUnderOther)),
        edits(place(Place::OtherUnderProbe), place(Place::ProbeUnderOther)),
        edits(place(Place::ProbeUnderOther), place(Place::OtherUnderProbe)),
        edits(place(Place::ProbeUnderOther), place(Place::ProbeAfterOther)),
        edits(place(Place::ProbeAtTop), place(Place::ProbeAfterOther)),
        edits(place(Place::OtherUnderProbe), place(Place::ProbeAfterOther)),
        Case {
            deletes_other: true,
            ..edits(base(), place(Place::ProbeUnderOther))
        },
        // Deletes.
        deletes(base(), Deleted::Probe),
        deletes(headline(" inapp"), Deleted::Probe),
        deletes(task(Some("DONE")), Deleted::Parent),
        deletes(place(Place::ProbeUnderOther), Deleted::Parent),
        adds(Deleted::Probe),
        adds(Deleted::Parent),
        deletes(place(Place::ProbeAfterOther), Deleted::Probe),
        beside(Beside::DeletesNear, Deleted::Probe),
        beside(Beside::AddsFirst, Deleted::Probe),
        beside(Beside::AddsBetween, Deleted::Probe),
        beside(Beside::AddsBetween, Deleted::Parent),
        // The places of the file, and Holon's change beside an edit of the
        // file.
        edits(headline(" inapp"), place(Place::ProbeAtTop)),
        edits(headline(" inapp"), place(Place::ProbeAfterOther)),
        edits_beside(Beside::DeletesNear),
        edits_beside(Beside::AddsFirst),
        edits_beside(Beside::AddsBetween),
        // Text: another word of one line.
        edits(first("-inapp"), body(" outside")),
    ];
    if loro {
        let of_peer = |case: Case| Case {
            author: Author::Peer,
            ..case
        };
        cases.extend([
            edits(bold(), headline(" outside")),
            edits(bold(), bold()),
            of_peer(edits(body(" peer"), headline(" outside"))),
            of_peer(edits(headline(" peer"), headline(" outside"))),
            of_peer(deletes(headline(" peer"), Deleted::Parent)),
        ]);
    }
    // The file has Holon's edit and one more.
    cases.push(edits(
        headline(" same"),
        Fields {
            text: Text {
                headline: " same",
                body: " outside",
                ..Text::default()
            },
            ..base()
        },
    ));
    cases
}

/// Each side puts one of the two blocks below the other.
fn moves_cross(case: &Case) -> bool {
    let Outside::Fields(file) = &case.outside else {
        return false;
    };
    matches!(
        (case.holon.place, file.place),
        (Place::OtherUnderProbe, Place::ProbeUnderOther)
            | (Place::ProbeUnderOther, Place::OtherUnderProbe)
    )
}

/// The parts of the restart examples, one test each: a stop with refused files
/// waits its whole settle budget, and one test has no time for all of them.
const RESTART_PARTS: usize = 4;

/// Runs part `part` of `parts` of the static examples; the last part also
/// draws.
fn keeps_both(loro: bool, boot: Boot, part: usize, parts: usize) {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("build runtime"));
    let mut vault = rt.block_on(Vault::boot(rt.clone(), loro));
    // SqlOnly keeps no record of a delete: after a restart the file brings a
    // block back that the store does not hold.
    let delete_is_known = loro || !boot.saves_while_closed();
    let known = |mut cases: Vec<Case>| {
        for case in &mut cases {
            case.deletes_other &= delete_is_known;
            if case.beside == Beside::DeletesNear && !delete_is_known {
                case.beside = Beside::Nothing;
            }
        }
        cases
    };
    // A cycle in the tree stops the whole session, so the moves that could make
    // one come last: by then the other examples have their result.
    let (crossed, others): (Vec<Case>, Vec<Case>) = known(static_examples(loro))
        .into_iter()
        .partition(moves_cross);
    // The write-back tries each refused file again after a fixed time. With
    // many such files one round of tries takes longer than that, and the
    // session cannot stop.
    let pages = if boot == Boot::Restarts { 6 } else { 64 };
    let all = others.chunks(pages).chain(crossed.chunks(pages));
    for examples in all.skip(part).step_by(parts) {
        rt.block_on(vault.run(examples, boot))
            .unwrap_or_else(|e| panic!("static example: {e}"));
    }

    let vault = std::cell::RefCell::new(vault);
    let batches = match boot {
        _ if part + 1 < parts => 0,
        Boot::Runs => 3,
        Boot::RunsAhead | Boot::Restarts | Boot::KilledWithoutBase | Boot::StartsAgain => 1,
    };
    let mut runner = TestRunner::new(Config {
        cases: std::env::var("PROPTEST_CASES")
            .map_or(batches, |n| n.parse().expect("PROPTEST_CASES")),
        failure_persistence: None,
        max_shrink_iters: 40,
        ..Config::default()
    });
    runner
        .run(
            &proptest::collection::vec(case(loro), 1..12.min(pages + 1)).prop_map(known),
            |cases| {
                rt.block_on(vault.borrow_mut().run(&cases, boot))
                    .map_err(TestCaseError::fail)
            },
        )
        .unwrap_or_else(|e| panic!("{e}"));
    rt.block_on(vault.into_inner().env.stop_app())
        .expect("stop_app");
}

/// What Holon does on two pages, `home` with the lines `a b c d` and `away`
/// with `e f`, before the editor deletes one line of `home`. Neither file can
/// take Holon's change until the editor has saved.
#[derive(Debug, Clone, Copy)]
enum TwoPages {
    /// `a` stands below `d` on disk. `d` goes to `away`, then `a` goes below
    /// `c` and gets a child. The editor deletes `a`.
    LeavesAMovedParent,
    /// `f` becomes a page and `b` gets a child, beside more new lines than one
    /// turn of the write-back's queue takes. The editor deletes `b`.
    ChildAmongManyLines,
}

impl TwoPages {
    fn deleted(self) -> &'static str {
        match self {
            TwoPages::LeavesAMovedParent => "a",
            TwoPages::ChildAmongManyLines => "b",
        }
    }
}

impl Vault {
    async fn add_line(&self, line: &str, parent: &str) {
        let name = line.trim_start_matches("block:").to_string();
        let params = [
            ("id", Value::String(line.into())),
            ("parent_id", Value::String(parent.into())),
            ("content", Value::String(name)),
            ("content_type", Value::String("text".into())),
        ];
        self.op("create", &params).await;
    }

    async fn move_line(&self, line: &str, parent: &str) {
        let parent = Value::String(parent.into());
        let params = [("id", Value::String(line.into())), ("parent_id", parent)];
        self.op("move_block", &params).await;
    }

    /// The changed line and its child are in the store and in the file.
    async fn check_kept(&self, home: usize, kept: &str) -> Result<(), String> {
        let disk = self.disk(&self.path(home)).await;
        for block in [kept, "child"] {
            let stored = self.row(home, block).await.is_some();
            let on_disk = disk.contains(&format!(":ID: {}-{block}\n", page(home)));
            if !stored || !on_disk {
                return Err(format!(
                    "{block}: in the store {stored}, on disk {on_disk}, conditions {:?}:\n{disk}",
                    self.conditions(home)
                ));
            }
        }
        Ok(())
    }
}

fn a_deleted_line_comes_back_for_good(loro: bool, case: TwoPages) {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("build runtime"));
    let mut vault = rt.block_on(Vault::boot(rt.clone(), loro));
    let wrong = rt.block_on(async {
        let mut wrong = Vec::new();
        let (home, away) = (0, 1);
        let lines = |at: usize, names: &[&str]| {
            let line = |n: &&str| {
                let name = format!("{}-{n}", page(at));
                format!("* {name}\n:PROPERTIES:\n:ID: {name}\n:END:\n")
            };
            let lines: String = names.iter().map(line).collect();
            format!("#+TITLE: {page}\n#+ID: {page}\n{lines}", page = page(at))
        };
        vault.save(home, &lines(home, &["a", "b", "c", "d"])).await;
        vault.save(away, &lines(away, &["e", "f"])).await;
        vault.saved().await;
        let away_page = format!("block:{}", page(away));
        if let TwoPages::LeavesAMovedParent = case {
            vault.move_line(&id(home, "a"), &id(home, "d")).await;
            vault.env.settle().await;
        }
        let before = vault.disk(&vault.path(home)).await;
        for at in [home, away] {
            vault.env.org_fs.arm_write_failure(&vault.path(at));
        }
        match case {
            TwoPages::LeavesAMovedParent => {
                vault.move_line(&id(home, "d"), &away_page).await;
                vault.move_line(&id(home, "a"), &id(home, "c")).await;
                vault.add_line(&id(home, "child"), &id(home, "a")).await;
            }
            TwoPages::ChildAmongManyLines => {
                let tag = [
                    ("id", Value::String(id(away, "f"))),
                    ("tag", Value::String("Page".into())),
                ];
                vault.op("add_tag", &tag).await;
                vault.add_line(&id(home, "child"), &id(home, "b")).await;
                for n in 0..128 {
                    vault
                        .add_line(&id(away, &format!("new{n}")), &away_page)
                        .await;
                }
            }
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while vault.row(home, "child").await.is_none() {
            assert!(std::time::Instant::now() < deadline, "{case:?}: no child");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        assert_eq!(
            vault.disk(&vault.path(home)).await,
            before,
            "{case:?} is not staged: Holon's change is on disk"
        );
        let drawer = format!(":ID: {}-{}\n", page(home), case.deleted());
        let at = before.find(&drawer).expect("the line on disk");
        let start = before[..at].rfind("\n*").expect("its heading") + 1;
        let end = before[at..]
            .find("\n*")
            .map_or(before.len(), |i| at + i + 1);
        vault
            .save(home, &format!("{}{}", &before[..start], &before[end..]))
            .await;
        for at in [home, away] {
            vault.env.org_fs.clear_write_faults(&vault.path(at));
        }
        vault.saved().await;
        if let Err(e) = vault.check_kept(home, case.deleted()).await {
            wrong.push(format!("{case:?}: {e}"));
        }
        if !vault.tells_of(home, case.deleted()) {
            let told = vault.conditions(home).join(", ");
            wrong.push(format!(
                "{case:?}: no condition names the undone delete: {told}"
            ));
        }
        vault.env.stop_app().await.expect("stop_app");
        vault.env.start_app(true).await.expect("restart");
        vault.env.settle().await;
        if let Err(e) = vault.check_kept(home, case.deleted()).await {
            wrong.push(format!("{case:?} after a restart: {e}"));
        }
        vault.env.stop_app().await.expect("stop_app");
        wrong
    });
    assert!(wrong.is_empty(), "loro={loro}: {}", wrong.join("; "));
}

#[test]
fn a_deleted_line_that_holon_changed_comes_back_for_good_loro() {
    a_deleted_line_comes_back_for_good(true, TwoPages::ChildAmongManyLines);
}

#[test]
fn a_deleted_line_that_holon_changed_comes_back_for_good_sqlonly() {
    a_deleted_line_comes_back_for_good(false, TwoPages::ChildAmongManyLines);
}

#[test]
fn a_deleted_line_that_leaves_a_moved_parent_comes_back_with_a_notice_loro() {
    a_deleted_line_comes_back_for_good(true, TwoPages::LeavesAMovedParent);
}

#[test]
fn a_deleted_line_that_leaves_a_moved_parent_comes_back_with_a_notice_sqlonly() {
    a_deleted_line_comes_back_for_good(false, TwoPages::LeavesAMovedParent);
}

/// Two pages per case: `home` with the lines `a b c d y z`, `away` with `e`.
/// `a` stands below `d` on disk when Holon moves `d` to `away` and `a` below
/// `c`, and the user saves `home` before that is written. `home` then keeps
/// its `d` as a copy, and the `a` in that copy meets the `a` below `c`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum MovedOutOfACopy {
    /// The save adds a line at the end.
    LineAdded,
    /// The save deletes `b`, which got a child in Holon.
    LineDeleted,
    /// Many lines of Holon wait for the file.
    ManyLinesWait,
    /// The save adds a line below `a`.
    LineBelowTheChild,
    /// `b` stands below `y` and leaves it in the same way.
    TwoCopies,
    /// Holon deletes `a` after the move.
    ChildDeleted,
    /// The save changes `a` in the copy. The user then removes the copy, or
    /// only `a` from it, or moves `a` back below `d` in Holon.
    ChildEditedOutside(WayOut),
    /// Holon changes `a` after the move.
    ChildEditedInHolon(WayOut),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum WayOut {
    CopyRemoved,
    ChildRemoved,
    MovedBack,
}

impl MovedOutOfACopy {
    const ALL: [Self; 12] = [
        Self::LineAdded,
        Self::LineDeleted,
        Self::ManyLinesWait,
        Self::LineBelowTheChild,
        Self::TwoCopies,
        Self::ChildDeleted,
        Self::ChildEditedOutside(WayOut::CopyRemoved),
        Self::ChildEditedOutside(WayOut::ChildRemoved),
        Self::ChildEditedOutside(WayOut::MovedBack),
        Self::ChildEditedInHolon(WayOut::CopyRemoved),
        Self::ChildEditedInHolon(WayOut::ChildRemoved),
        Self::ChildEditedInHolon(WayOut::MovedBack),
    ];

    /// What lets the file take Holon's text, where it cannot: `a` has another
    /// text in the copy.
    fn way_out(self) -> Option<WayOut> {
        match self {
            Self::ChildEditedOutside(way) | Self::ChildEditedInHolon(way) => Some(way),
            _ => None,
        }
    }

    /// The lines that Holon adds before the save.
    fn added(self) -> Vec<String> {
        let mut added = match self {
            Self::LineDeleted => vec!["child".to_string()],
            Self::ManyLinesWait => (0..40).map(|n| format!("new{n}")).collect(),
            _ => Vec::new(),
        };
        added.push("held".into());
        added
    }

    /// What the user typed into the file.
    fn typed(self, home: usize) -> Option<String> {
        match self {
            Self::LineAdded => Some(format!("{}-typed\n", page(home))),
            Self::LineBelowTheChild => Some(format!("{}-g\n", page(home))),
            Self::ChildEditedOutside(_) => Some(format!("{}-a outside\n", page(home))),
            _ => None,
        }
    }
}

/// The text of the line `name`: its headline up to the next one.
fn section(text: &str, name: &str) -> std::ops::Range<usize> {
    let drawer = format!(":ID: {name}\n");
    let at = text
        .find(&drawer)
        .unwrap_or_else(|| panic!("no {name} in\n{text}"));
    let start = text[..at].rfind("\n*").expect("its headline") + 1;
    start..text[at..].find("\n*").map_or(text.len(), |i| at + i + 1)
}

fn line_text(stars: &str, name: &str) -> String {
    format!("{stars} {name}\n:PROPERTIES:\n:ID: {name}\n:END:\n")
}

impl Vault {
    /// Waits for one second without a read or a write. What came in the last
    /// second when there is none for 8 s. A failed write waits for its next
    /// try, and `settle` does not wait for that.
    async fn rest(&self) -> Vec<String> {
        let done = || -> (Vec<String>, Vec<String>) {
            let reads = SpanCollector::global()
                .spans_named("org.ingest_file")
                .iter()
                .flat_map(|span| span.attributes.clone())
                .filter(|a| a.key.as_str() == "path")
                .map(|a| format!("read of {}", a.value))
                .collect();
            let writes = self.env.org_fs.write_targets();
            let writes = writes.iter().map(|t| format!("write of {}", t.display()));
            (reads, writes.collect())
        };
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        loop {
            let settled = tokio::time::timeout_at(deadline.into(), self.env.settle()).await;
            let (old_reads, old_writes) = done();
            tokio::time::sleep(Duration::from_secs(1)).await;
            let (mut reads, mut writes) = done();
            let mut late = reads.split_off(old_reads.len());
            late.extend(writes.split_off(old_writes.len()));
            if late.is_empty() && settled.is_ok() {
                return late;
            }
            if std::time::Instant::now() >= deadline {
                late.push("no rest in 8 s".into());
                return late;
            }
        }
    }

    async fn stage_moved_out(&self, case: MovedOutOfACopy, home: usize, away: usize) {
        for at in [home, away] {
            self.env.org_fs.arm_write_failure(&self.path(at));
        }
        let away_page = format!("block:{}", page(away));
        self.move_line(&id(home, "d"), &away_page).await;
        self.move_line(&id(home, "a"), &id(home, "c")).await;
        if case == MovedOutOfACopy::TwoCopies {
            self.move_line(&id(home, "y"), &away_page).await;
            self.move_line(&id(home, "b"), &id(home, "c")).await;
        }
        match case {
            MovedOutOfACopy::ChildDeleted => {
                let id = Value::String(id(home, "a"));
                self.op("delete", &[("id", id)]).await;
            }
            MovedOutOfACopy::ChildEditedInHolon(_) => {
                let params = [
                    ("id", Value::String(id(home, "a"))),
                    ("field", Value::String("content".into())),
                    ("value", Value::String(format!("{}-a in holon", page(home)))),
                ];
                self.op("set_field", &params).await;
            }
            _ => {}
        }
        for line in case.added() {
            let parent = if line == "child" { "b" } else { "c" };
            self.add_line(&id(home, &line), &id(home, parent)).await;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(30);
        while self.row(home, "held").await.is_none() {
            assert!(std::time::Instant::now() < deadline, "{case:?}: no row");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let mut text = self.disk(&self.path(home)).await;
        let name = |line: &str| format!("{}-{line}", page(home));
        assert!(
            text.contains(&line_text("**", &name("a"))) && !text.contains(&name("held")),
            "{case:?} is not staged:\n{text}"
        );
        match case {
            MovedOutOfACopy::LineDeleted => {
                text.replace_range(section(&text, &name("b")), "");
            }
            MovedOutOfACopy::LineBelowTheChild => {
                let end = section(&text, &name("a")).end;
                text.insert_str(end, &line_text("***", &name("g")));
            }
            MovedOutOfACopy::ChildEditedOutside(_) => {
                let start = section(&text, &name("a")).start;
                let line = start + format!("** {}", name("a")).len();
                text.insert_str(line, " outside");
            }
            _ => text.push_str(&line_text("*", &name("typed"))),
        }
        self.save(home, &text).await;
        for at in [home, away] {
            self.env.org_fs.clear_write_faults(&self.path(at));
        }
    }

    /// Each line is once in the file. A line of Holon is in the store, and in
    /// the file unless a notice names the file and the line that is there
    /// twice. What the user typed is in the file.
    async fn check_moved_out(
        &self,
        case: MovedOutOfACopy,
        home: usize,
        waits: bool,
        later: &[&str],
        outside: Option<&str>,
    ) -> Vec<String> {
        let mut wrong = Vec::new();
        let disk = self.disk(&self.path(home)).await;
        let mut ids: Vec<&str> = disk.lines().filter(|l| l.starts_with(":ID: ")).collect();
        ids.sort();
        if ids.windows(2).any(|pair| pair[0] == pair[1]) {
            wrong.push("a line is there twice".to_string());
        }
        let conditions = self.conditions(home);
        let named = conditions.iter().any(|c| {
            c.contains(&format!("{}.org is not written", page(home)))
                && c.contains(&format!("Remove {} from that copy", id(home, "a")))
        });
        if named != waits {
            wrong.push(format!("the notice is there: {named}, expected {waits}"));
        }
        let unwritten = conditions.iter().filter(|c| c.contains("Writeback"));
        let unwritten = unwritten.count();
        if unwritten != usize::from(waits) {
            wrong.push(format!("{unwritten} notices that the file is not written"));
        }
        let mut lines = case.added();
        lines.extend(later.iter().map(|line| line.to_string()));
        lines.extend(["b", "c", "z"].map(str::to_string));
        for line in &lines {
            let stored = self.row(home, line).await.is_some();
            let on_disk = disk.contains(&format!(":ID: {}-{line}\n", page(home)));
            if !stored || !(on_disk || waits) {
                wrong.push(format!("{line}: in the store {stored}, on disk {on_disk}"));
            }
        }
        let a = self.row(home, "a").await;
        if a.is_some() == (case == MovedOutOfACopy::ChildDeleted) {
            wrong.push(format!("`a` in the store: {a:?}"));
        }
        if let (Some(a), Some(way)) = (a, case.way_out()) {
            let text = match case {
                MovedOutOfACopy::ChildEditedInHolon(_) => "a in holon",
                _ => "a",
            };
            let text = format!("{}-{text}", page(home));
            let known = way == WayOut::ChildRemoved || text.ends_with("in holon");
            if known && a.content != text {
                wrong.push(format!("Holon's text of `a` is now {:?}", a.content));
            }
            if way == WayOut::ChildRemoved && !waits {
                let name = |line: &str| format!("{}-{line}", page(home));
                let after_c = &disk[section(&disk, &name("c")).end..];
                let below_c = &after_c[..after_c.find("\n* ").unwrap_or(after_c.len())];
                if !below_c.contains(&format!("** {text}\n"))
                    || !disk.contains(&line_text("*", &name("d")))
                {
                    wrong.push("`a` is not below `c`, or the copy of `d` is gone".to_string());
                }
            }
        }
        if let Some(text) = outside {
            let z = self.row(home, "z").await.expect("the line z").content;
            if z != format!("{}-z {text}", page(home)) {
                wrong.push(format!("the store has {z:?} for `z`, not the saved text"));
            }
        }
        if let Some(typed) = case.typed(home).filter(|_| later.len() < 2)
            && !disk.contains(&typed)
        {
            wrong.push(format!("{typed:?} is not in the file"));
        }
        if !wrong.is_empty() {
            wrong.push(format!("conditions {conditions:?}\n{disk}"));
        }
        wrong
    }
}

fn a_line_that_left_a_kept_copy_is_in_the_file_once(loro: bool) {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("build runtime"));
    let mut vault = rt.block_on(Vault::boot(rt.clone(), loro));
    let cases: Vec<_> = MovedOutOfACopy::ALL
        .into_iter()
        .enumerate()
        .map(|(nth, case)| (case, 2 * nth, 2 * nth + 1))
        .collect();
    let mut wrong: Vec<String> = Vec::new();
    let mut note = |fault: String| {
        println!("{fault}");
        wrong.push(fault);
    };
    rt.block_on(async {
        for &(_, home, away) in &cases {
            for (at, lines) in [(home, "abcdyz"), (away, "e")] {
                let name = page(at);
                let lines: String = lines
                    .chars()
                    .map(|l| line_text("*", &format!("{name}-{l}")))
                    .collect();
                let text = format!("#+TITLE: {name}\n#+ID: {name}\n{lines}");
                vault.save(at, &text).await;
            }
        }
        vault.saved().await;
        for &(case, home, _) in &cases {
            vault.move_line(&id(home, "a"), &id(home, "d")).await;
            if case == MovedOutOfACopy::TwoCopies {
                vault.move_line(&id(home, "b"), &id(home, "y")).await;
            }
        }
        vault.env.settle().await;
        for &(case, home, away) in &cases {
            vault.stage_moved_out(case, home, away).await;
        }

        let mut later: Vec<&str> = Vec::new();
        let mut outside = None;
        for step in [
            "the save",
            "a new line in Holon",
            "an outside edit of another line",
            "a restart",
            "the way out",
            "a second restart",
        ] {
            match step {
                "a new line in Holon" => {
                    later.push("later");
                    for &(_, home, _) in &cases {
                        vault.add_line(&id(home, "later"), &id(home, "c")).await;
                    }
                }
                "an outside edit of another line" => {
                    outside = Some("outside");
                    for &(_, home, _) in &cases {
                        let text = vault.disk(&vault.path(home)).await;
                        let z = format!("* {}-z\n", page(home));
                        let edited = format!("* {}-z outside\n", page(home));
                        vault.save(home, &text.replacen(&z, &edited, 1)).await;
                    }
                }
                "a restart" | "a second restart" => {
                    if let Err(e) = vault.env.stop_app().await {
                        note(format!("{step}: no clean stop: {e:#}"));
                        return;
                    }
                    vault.env.start_app(true).await.expect("restart");
                }
                "the way out" => {
                    later.push("last");
                    for &(case, home, _) in &cases {
                        vault.add_line(&id(home, "last"), &id(home, "c")).await;
                        match case.way_out() {
                            Some(WayOut::MovedBack) => {
                                vault.move_line(&id(home, "a"), &id(home, "d")).await;
                            }
                            Some(way) => {
                                let mut text = vault.disk(&vault.path(home)).await;
                                let name = |line: &str| format!("{}-{line}", page(home));
                                text.replace_range(section(&text, &name("a")), "");
                                if way == WayOut::CopyRemoved {
                                    text.replace_range(section(&text, &name("d")), "");
                                }
                                vault.save(home, &text).await;
                            }
                            None => {}
                        }
                    }
                }
                _ => {}
            }
            let late = vault.rest().await;
            if !late.is_empty() {
                note(format!("after {step}, at rest: {late:?}"));
            }
            for &(case, home, _) in &cases {
                let waits = case.way_out().is_some() && later.len() < 2;
                for e in vault
                    .check_moved_out(case, home, waits, &later, outside)
                    .await
                {
                    note(format!("after {step}, {case:?}, page {}: {e}", page(home)));
                }
            }
        }
        vault.env.stop_app().await.expect("stop_app");
    });
    assert!(wrong.is_empty(), "loro={loro}:\n{}", wrong.join("\n"));
}

#[test]
fn a_line_that_left_a_kept_copy_is_in_the_file_once_loro() {
    a_line_that_left_a_kept_copy_is_in_the_file_once(true);
}

#[test]
fn a_line_that_left_a_kept_copy_is_in_the_file_once_sqlonly() {
    a_line_that_left_a_kept_copy_is_in_the_file_once(false);
}

/// A line with many lines below it becomes a page: one change moves them all
/// to another file, and no file shows a part of that change.
fn a_change_of_many_lines_writes_each_file_once(loro: bool) {
    // Tokio makes a task yield after 128 messages.
    const BELOW: usize = 140;
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("build runtime"));
    let mut vault = rt.block_on(Vault::boot(rt.clone(), loro));
    rt.block_on(async {
        let home = page(0);
        let line = |stars: &str, name: &str| {
            format!("{stars} {home}-{name}\n:PROPERTIES:\n:ID: {home}-{name}\n:END:\n")
        };
        let below: Vec<String> = (0..BELOW).map(|n| format!("below{n}")).collect();
        let lines: String = below.iter().map(|n| line("**", n)).collect();
        let text = format!(
            "#+TITLE: {home}\n#+ID: {home}\n{}{}{lines}{}",
            line("*", "a"),
            line("*", "big"),
            line("*", "z")
        );
        vault.save(0, &text).await;
        vault.saved().await;

        let passes = || SpanCollector::global().spans_named("org.on_block_feed");
        let (old_passes, old_writes) = (passes().len(), vault.env.org_fs.write_targets().len());
        let tag = [
            ("id", Value::String(id(0, "big"))),
            ("tag", Value::String("Page".into())),
        ];
        vault.op("add_tag", &tag).await;
        vault.env.settle().await;

        let diffs: Vec<usize> = passes()[old_passes..]
            .iter()
            .map(|pass| {
                let messages = pass
                    .attributes
                    .iter()
                    .find(|a| a.key.as_str() == "messages");
                let text = messages
                    .expect("the pass counts its diffs")
                    .value
                    .to_string();
                text.parse::<usize>().expect("a count")
            })
            .collect();
        println!("loro={loro}: diffs per pass {diffs:?}");
        assert!(
            diffs.iter().sum::<usize>() > 128,
            "loro={loro}: the change is too small to be cut: {diffs:?} diffs"
        );
        let targets = vault.env.org_fs.write_targets().split_off(old_writes);
        let written_once = |file: String| {
            let writes: Vec<_> = targets.iter().filter(|t| t.ends_with(&file)).collect();
            assert_eq!(writes.len(), 1, "loro={loro}: writes of {file}");
            writes[0].clone()
        };
        let old_page = written_once(format!("{home}.org"));
        let new_page = written_once(format!("{home}-big.org"));
        let holds = |text: &str, name: &str| text.contains(&format!(":ID: {home}-{name}\n"));
        let left = vault.disk(&old_page).await;
        let moved = vault.disk(&new_page).await;
        assert!(holds(&left, "a") && holds(&left, "z"), "{left}");
        for name in &below {
            assert!(!holds(&left, name) && holds(&moved, name), "{name}");
        }
        assert!(
            diffs.len() == 1,
            "loro={loro}: the write-back got the change in parts: {diffs:?} diffs"
        );
        vault.env.stop_app().await.expect("stop_app");
    });
}

#[test]
fn a_change_of_many_lines_writes_each_file_once_loro() {
    a_change_of_many_lines_writes_each_file_once(true);
}

#[test]
fn a_change_of_many_lines_writes_each_file_once_sqlonly() {
    a_change_of_many_lines_writes_each_file_once(false);
}

/// Pages stand between the lines of a file, and the file does not show their
/// places: Holon wrote it without them.
#[derive(Debug)]
struct SavedAroundPages {
    seed: &'static [&'static str],
    pages: &'static [&'static str],
    /// The lines the user saves; `changed` is the one with another text.
    save: &'static [&'static str],
    changed: Option<&'static str>,
    want: &'static str,
}

const SAVED_AROUND_PAGES: [SavedAroundPages; 6] = [
    SavedAroundPages {
        seed: &["a", "b", "c", "d"],
        pages: &["b"],
        save: &["c", "a", "d"],
        changed: None,
        want: "c a b d",
    },
    SavedAroundPages {
        seed: &["a", "b", "c", "d"],
        pages: &["b"],
        save: &["a", "d", "c"],
        changed: None,
        want: "a b d c",
    },
    SavedAroundPages {
        seed: &["a", "b", "c", "d"],
        pages: &["a"],
        save: &["c", "b", "d"],
        changed: None,
        want: "a c b d",
    },
    SavedAroundPages {
        seed: &["a", "b", "c", "d", "g"],
        pages: &["b", "d"],
        save: &["c", "a", "g"],
        changed: None,
        want: "c d a b g",
    },
    SavedAroundPages {
        seed: &["a", "b", "c", "d"],
        pages: &["b"],
        save: &["a", "c", "d"],
        changed: Some("a"),
        want: "a b c d",
    },
    SavedAroundPages {
        seed: &["a", "b", "c", "d"],
        pages: &["b"],
        save: &["a", "c", "d"],
        changed: Some("d"),
        want: "a b c d",
    },
];

/// Holon cannot write the file since the lines `pages` became pages. The user
/// saves the lines `save`, Holon reads that, and the user deletes `line`.
#[derive(Debug)]
struct DeletedBesidePages {
    seed: &'static [&'static str],
    pages: &'static [&'static str],
    save: &'static [&'static str],
    changed: Option<&'static str>,
    line: &'static str,
}

const DELETED_BESIDE_PAGES: [DeletedBesidePages; 6] = [
    DeletedBesidePages {
        seed: &["a", "b", "c", "d"],
        pages: &["b"],
        save: &["a", "b", "d"],
        changed: None,
        line: "d",
    },
    DeletedBesidePages {
        seed: &["a", "b", "c", "d", "g"],
        pages: &["b", "c"],
        save: &["a", "b", "c", "d"],
        changed: None,
        line: "d",
    },
    DeletedBesidePages {
        seed: &["a", "b", "c"],
        pages: &["a"],
        save: &["a", "b"],
        changed: None,
        line: "b",
    },
    DeletedBesidePages {
        seed: &["a", "b", "c", "d"],
        pages: &["b"],
        save: &["a", "b", "x", "d"],
        changed: None,
        line: "x",
    },
    DeletedBesidePages {
        seed: &["a", "b", "c"],
        pages: &["b"],
        save: &["a", "b", "x"],
        changed: None,
        line: "x",
    },
    DeletedBesidePages {
        seed: &["a", "b", "c", "d"],
        pages: &["b"],
        save: &["a", "b", "d"],
        changed: Some("d"),
        line: "d",
    },
];

/// The file of `case` with the top lines `names`; `changed` has another text.
fn file_of(case: usize, names: &[&str], changed: Option<&str>) -> String {
    let page = page(case);
    let line = |name: &&str| {
        let text = line_text("*", &format!("{page}-{name}"));
        match changed == Some(*name) {
            true => text.replacen('\n', " by the user\n", 1),
            false => text,
        }
    };
    let lines: String = names.iter().map(line).collect();
    format!("#+TITLE: {page}\n#+ID: {page}\n{lines}")
}

impl Vault {
    /// The lines and pages below the page of `case`, in Holon's order.
    async fn order(&self, case: usize) -> String {
        let of = page(case);
        let query = format!(
            "SELECT id FROM block_raw WHERE parent_id = 'block:{of}' ORDER BY sort_key, id"
        );
        let rows = self.env.query_sql(&query).await.expect("query block_raw");
        let name = |row: &HashMap<String, Value>| {
            let id = row.get("id").and_then(|v| v.as_string()).expect("an id");
            let name = id.strip_prefix(&format!("block:{of}-")).expect("a line");
            name.to_string()
        };
        rows.iter().map(name).collect::<Vec<_>>().join(" ")
    }

    async fn become_pages(&self, case: usize, lines: &[&str]) {
        for line in lines {
            let tag = [
                ("id", Value::String(id(case, line))),
                ("tag", Value::String("Page".into())),
            ];
            self.op("add_tag", &tag).await;
        }
    }

    /// Until the list of pages that Holon asks when it reads a file has
    /// `lines`.
    async fn listed_as_pages(&self, case: usize, lines: &[&str]) {
        let injector = self.env.injector().expect("injector");
        let pages = injector.resolve_async::<dyn DocumentManager>().await;
        for line in lines {
            let page = EntityUri::from_raw(&id(case, line));
            polling::wait_until(
                "the new page is listed",
                Duration::from_secs(60),
                || async {
                    match pages.get_by_id(&page).await.expect("read the page list") {
                        Some(_) => polling::Probe::Reached(()),
                        None => polling::Probe::NotYet(format!("no {page}")),
                    }
                },
            )
            .await
            .unwrap_or_else(|hung| panic!("{hung}"));
        }
    }

    async fn read_by_holon(&self) {
        let seq = self.env.org_fs.last_change_seq();
        self.env
            .wait_for_org_change_processed(seq, Duration::from_secs(60))
            .await;
    }

    async fn check_order(&self, at: usize, case: &SavedAroundPages) -> Vec<String> {
        self.save(at, &file_of(at, case.seed, None)).await;
        self.saved().await;
        self.become_pages(at, case.pages).await;
        self.env.settle().await;
        assert_eq!(self.order(at).await, case.seed.join(" "));
        let mut left = case.seed.to_vec();
        left.retain(|line| !case.pages.contains(line));
        let written = file_of(at, &left, None);
        let disk = self.disk(&self.path(at)).await;
        assert_eq!(disk, written, "{case:?} is not staged");
        let text = file_of(at, case.save, case.changed);
        let mut wrong = Vec::new();
        for save in [text.clone(), text.replacen("#+ID", "\n#+ID", 1)] {
            self.save(at, &save).await;
            self.saved().await;
            let order = self.order(at).await;
            if order != case.want {
                wrong.push(format!("{case:?}: Holon has {order}"));
            }
        }
        wrong
    }

    async fn check_deletion(&self, at: usize, case: &DeletedBesidePages) -> Vec<String> {
        self.save(at, &file_of(at, case.seed, None)).await;
        self.saved().await;
        self.env.org_fs.arm_write_failure(&self.path(at));
        self.become_pages(at, case.pages).await;
        // Not covered: a save that Holon reads before its list of pages has the
        // new page. Holon then takes the page's line for a copy of a line of
        // another file, and the page can lose its place.
        self.listed_as_pages(at, case.pages).await;
        let first = file_of(at, case.save, case.changed);
        self.save(at, &first).await;
        self.read_by_holon().await;
        assert_eq!(self.order(at).await, case.save.join(" "), "{case:?}");
        assert_eq!(self.disk(&self.path(at)).await, first, "{case:?}");
        let mut left = case.save.to_vec();
        left.retain(|line| *line != case.line);
        self.save(at, &file_of(at, &left, None)).await;
        self.read_by_holon().await;
        self.env.org_fs.clear_write_faults(&self.path(at));
        self.saved().await;
        let stored = self.row(at, case.line).await.is_some();
        let name = format!("{}-{}", page(at), case.line);
        let disk = self.disk(&self.path(at)).await;
        let on_disk = disk.contains(&format!(":ID: {name}\n"));
        let mut told = self.conditions(at);
        told.retain(|c| c.contains(&name));
        if !stored && !on_disk && told.is_empty() {
            return vec![];
        }
        vec![format!(
            "{case:?}: in the store {stored}, on disk {on_disk}, conditions {told:?}"
        )]
    }
}

/// Fixed cases: each one needs its own order of Holon's change and the saves.
fn pages_between_the_lines(loro: bool) {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("build runtime"));
    let mut vault = rt.block_on(Vault::boot(rt.clone(), loro));
    let wrong = rt.block_on(async {
        let mut wrong = Vec::new();
        for (at, case) in SAVED_AROUND_PAGES.iter().enumerate() {
            wrong.extend(vault.check_order(at, case).await);
        }
        for (nth, case) in DELETED_BESIDE_PAGES.iter().enumerate() {
            let at = SAVED_AROUND_PAGES.len() + nth;
            wrong.extend(vault.check_deletion(at, case).await);
        }
        vault.env.stop_app().await.expect("stop_app");
        wrong
    });
    assert!(wrong.is_empty(), "loro={loro}:\n{}", wrong.join("\n"));
}

#[test]
fn a_save_keeps_the_places_of_the_pages_between_the_lines_loro() {
    pages_between_the_lines(true);
}

#[test]
fn a_save_keeps_the_places_of_the_pages_between_the_lines_sqlonly() {
    pages_between_the_lines(false);
}

/// From where the line x of a [`PlacedBesidePages`] comes.
#[derive(Debug, Clone, Copy, PartialEq)]
enum X {
    New,
    /// Out of another page. Holon reads the save without x first.
    SourceFirst,
    TargetFirst,
}

/// Holon wrote the file without the lines `pages`, and the user saves `save`.
#[derive(Debug)]
struct PlacedBesidePages {
    seed: &'static [&'static str],
    pages: &'static [&'static str],
    /// Holon moves this page last before the save.
    moved_last: Option<&'static str>,
    save: &'static [&'static str],
    x: X,
    want: &'static str,
}

const LAST: PlacedBesidePages = PlacedBesidePages {
    seed: &["a", "b"],
    pages: &["b"],
    moved_last: None,
    save: &["a", "x"],
    x: X::New,
    want: "a x b",
};

const PLACED_BESIDE_PAGES: [PlacedBesidePages; 16] = [
    // A line comes to the end of the file, and no line is behind the page.
    LAST,
    PlacedBesidePages {
        x: X::SourceFirst,
        ..LAST
    },
    PlacedBesidePages {
        x: X::TargetFirst,
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "b", "c"],
        pages: &["b", "c"],
        want: "a x b c",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "b", "c"],
        moved_last: Some("b"),
        save: &["a", "c", "x"],
        want: "a c x b",
        ..LAST
    },
    // A line is behind the page, so the page stays with the line before it.
    PlacedBesidePages {
        seed: &["a", "b", "d"],
        save: &["a", "x", "d"],
        want: "a b x d",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "b", "d"],
        save: &["a", "x", "d"],
        x: X::SourceFirst,
        want: "a b x d",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "b", "d"],
        save: &["a", "x", "d"],
        x: X::TargetFirst,
        want: "a b x d",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "b", "c"],
        want: "a b x",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["b", "a"],
        save: &["x", "a"],
        want: "b x a",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["b", "a", "c"],
        pages: &["b", "c"],
        want: "b a x c",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "b", "d"],
        save: &["x", "a", "d"],
        want: "x a b d",
        ..LAST
    },
    // The user moves a line of the file.
    PlacedBesidePages {
        seed: &["a", "b", "c", "d"],
        save: &["a", "d", "c"],
        want: "a b d c",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "b", "c", "d"],
        pages: &["a"],
        save: &["c", "b", "d"],
        want: "a c b d",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "c", "b"],
        save: &["c", "a"],
        want: "c b a",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "c", "d", "b"],
        save: &["c", "d", "a"],
        want: "c d b a",
        ..LAST
    },
];

impl Vault {
    /// The order in Holon, with the order on disk when that is another one.
    async fn seen(&self, at: usize, pages: &[&str]) -> String {
        let order = self.order(at).await;
        let disk = self.disk(&self.path(at)).await;
        let of = format!(":ID: {}-", page(at));
        let on_disk: Vec<_> = disk.lines().filter_map(|l| l.strip_prefix(&of)).collect();
        let mut lines: Vec<_> = order.split_whitespace().collect();
        lines.retain(|line| !pages.contains(line));
        if on_disk == lines {
            return order;
        }
        format!("{order} (on disk {})", on_disk.join(" "))
    }

    async fn save_a_blank_line_more(&self, at: usize) {
        let disk = self.disk(&self.path(at)).await;
        self.save(at, &disk.replacen("#+TITLE", "\n#+TITLE", 1))
            .await;
        self.saved().await;
    }

    /// `at` and the page after it. Returns the order after the save and after
    /// one that changes no line.
    async fn place_beside_pages(&self, at: usize, case: &PlacedBesidePages) -> Vec<String> {
        let away = file_of(at + 1, &["k"], None);
        let with_x = format!("{away}{}", line_text("*", &format!("{}-x", page(at))));
        self.save(at, &file_of(at, case.seed, None)).await;
        let other = if case.x == X::New { &away } else { &with_x };
        self.save(at + 1, other).await;
        self.saved().await;
        self.become_pages(at, case.pages).await;
        self.env.settle().await;
        let staged = match case.moved_last {
            None => case.seed.join(" "),
            Some(moved) => {
                let last = case.seed.iter().rfind(|line| **line != moved).unwrap();
                let params = [
                    ("id", Value::String(id(at, moved))),
                    ("parent_id", Value::String(format!("block:{}", page(at)))),
                    ("after_block_id", Value::String(id(at, last))),
                ];
                self.op("move_block", &params).await;
                self.env.settle().await;
                let left = case.seed.iter().filter(|line| **line != moved);
                left.chain([&moved]).copied().collect::<Vec<_>>().join(" ")
            }
        };
        assert_eq!(self.seen(at, case.pages).await, staged, "{case:?}");
        let text = file_of(at, case.save, None);
        if case.x == X::SourceFirst {
            self.save(at + 1, &away).await;
            self.read_by_holon().await;
        }
        self.save(at, &text).await;
        if case.x == X::TargetFirst {
            self.read_by_holon().await;
            self.save(at + 1, &away).await;
        }
        self.saved().await;
        let first = self.seen(at, case.pages).await;
        self.save_a_blank_line_more(at).await;
        vec![first, self.seen(at, case.pages).await]
    }
}

/// A line that the user puts into the file stands where the file has it, and
/// the next save and a restart move nothing. Fixed cases: each one needs its
/// own order of saves.
fn a_placed_line_stays_beside_the_pages(loro: bool) {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("build runtime"));
    let mut vault = rt.block_on(Vault::boot(rt.clone(), loro));
    let wrong = rt.block_on(async {
        let cases = || PLACED_BESIDE_PAGES.iter().enumerate();
        let mut seen = Vec::new();
        for (nth, case) in cases() {
            seen.push(vault.place_beside_pages(2 * nth, case).await);
        }
        vault.env.stop_app().await.expect("stop_app");
        vault.env.start_app(true).await.expect("restart");
        vault.env.settle().await;
        for (nth, case) in cases() {
            seen[nth].push(vault.seen(2 * nth, case.pages).await);
            vault.save_a_blank_line_more(2 * nth).await;
            seen[nth].push(vault.seen(2 * nth, case.pages).await);
        }
        vault.env.stop_app().await.expect("stop_app");
        cases()
            .filter(|(nth, case)| seen[*nth].iter().any(|order| order != case.want))
            .map(|(nth, case)| format!("{nth} {case:?}: {:?}", seen[nth]))
            .collect::<Vec<_>>()
    });
    assert!(wrong.is_empty(), "loro={loro}:\n{}", wrong.join("\n"));
}

#[test]
fn a_placed_line_stays_beside_the_pages_loro() {
    a_placed_line_stays_beside_the_pages(true);
}

#[test]
fn a_placed_line_stays_beside_the_pages_sqlonly() {
    a_placed_line_stays_beside_the_pages(false);
}

/// Lines with one sort key stand in the order of their ids. A save that changes
/// no line leaves that order, in the store and in the file. Only without Loro:
/// its tree gives each line a sort key of its own.
#[test]
fn lines_with_one_sort_key_keep_their_order_sqlonly() {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("build runtime"));
    let mut vault = rt.block_on(Vault::boot(rt.clone(), false));
    let cases: [(&[&str], &[&str], [&str; 4]); 4] = [
        (&["a", "b", "c", "d"], &["b", "c"], ["a", "b", "c", "d"]),
        (&["a", "m", "b", "d"], &["m", "b"], ["a", "b", "m", "d"]),
        (
            &["a", "b", "c", "d"],
            &["a", "b", "c", "d"],
            ["a", "b", "c", "d"],
        ),
        (
            &["d", "c", "b", "a"],
            &["d", "c", "b", "a"],
            ["a", "b", "c", "d"],
        ),
    ];
    rt.block_on(async {
        let db = vault.env.engine().db_handle().clone();
        for (at, (seed, tied, want)) in cases.into_iter().enumerate() {
            vault.save(at, &file_of(at, seed, None)).await;
            vault.saved().await;
            for line in &tied[1..] {
                let update = format!(
                    "UPDATE block_raw SET sort_key = (SELECT sort_key FROM block_raw WHERE id = '{}') WHERE id = '{}'",
                    id(at, tied[0]),
                    id(at, line)
                );
                db.execute(&update, vec![]).await.expect("one sort key");
            }
            vault.env.settle().await;
            assert_eq!(vault.order(at).await, want.join(" "), "not staged");
            let file = vault.disk(&vault.path(at)).await;
            for blank in ["\n", "\n\n", "\n\n\n"] {
                let text = file.replacen("#+ID", &format!("{blank}#+ID"), 1);
                vault.save(at, &text).await;
                vault.saved().await;
                assert_eq!(vault.order(at).await, want.join(" "), "{seed:?}");
            }
            let disk = vault.disk(&vault.path(at)).await;
            let in_file: Vec<_> = disk
                .lines()
                .filter_map(|l| l.strip_prefix(&format!(":ID: {}-", page(at))))
                .collect();
            assert_eq!(in_file, want, "{seed:?}");
        }
        vault.env.stop_app().await.expect("stop_app");
    });
}

/// In ms. The losses are races, so the likely waits stand more than once.
const WAITS_TO_A_PAGE: [u64; 5] = [0, 2, 2, 2, 5];
const WAITS_TO_A_RENAME: [u64; 4] = [0, 2, 10, 10];

impl Vault {
    /// The user saves the page of `case` with a new word in `line`. Returns the
    /// word.
    async fn type_a_word(&self, case: usize, names: &[&str], line: &str) -> String {
        self.save(case, &file_of(case, names, None)).await;
        self.saved().await;
        assert_eq!(self.rest().await, [""; 0], "RIG: {case}: before the save");
        let word = format!("typed{case}w");
        let heading = format!("* {}-{line}\n", page(case));
        let old = self.disk(&self.path(case)).await;
        assert!(old.contains(&heading), "RIG: {case}: no {line}: {old}");
        let typed = heading.replace('\n', &format!(" {word}\n"));
        self.save(case, &old.replacen(&heading, &typed, 1)).await;
        word
    }

    /// Whether a current notice is about `line`.
    fn tells_of(&self, case: usize, line: &str) -> bool {
        let line = id(case, line);
        self.notices().iter().any(|c| is_about(c, &line))
    }

    /// Whether the store, a file or a current notice has `word`, which the user
    /// typed in `line`.
    async fn has_word(&self, case: usize, line: &str, word: &str) -> bool {
        let row = self.row(case, line).await.expect("the line's row");
        let mut texts = self.conditions(case);
        texts.push(row.content);
        let root = self.env.org_root();
        let scan = self.env.org_fs.scan_directory(root).await;
        for file in scan.expect("scan the vault").files {
            texts.push(self.disk(&file).await);
        }
        texts.iter().any(|text| text.contains(word))
    }
}

fn with_vault<T>(test: impl AsyncFnOnce(&Vault) -> T) -> T {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(4).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("build runtime"));
    let mut vault = rt.block_on(Vault::boot(rt.clone(), true));
    rt.block_on(async {
        let result = test(&vault).await;
        vault.env.stop_app().await.expect("stop_app");
        result
    })
}

/// Fixed cases: the waits between the save and Holon's change are the input.
#[test]
fn a_typed_word_stays_when_its_line_becomes_a_page_loro() {
    let lost = with_vault(async |vault| {
        let mut lost = Vec::new();
        for (at, wait) in WAITS_TO_A_PAGE.into_iter().enumerate() {
            let word = vault.type_a_word(at, &["e", "f"], "f").await;
            tokio::time::sleep(Duration::from_millis(wait)).await;
            vault.become_pages(at, &["f"]).await;
            vault.saved().await;
            assert_eq!(vault.rest().await, [""; 0], "wait {wait} ms: no rest");
            if !vault.has_word(at, "f", &word).await {
                lost.push(wait);
            }
        }
        lost
    });
    assert!(
        lost.is_empty(),
        "a word typed in f is lost when f becomes a page, and no notice names it: waits {lost:?} ms"
    );
}

proptest! {
    /// A notice about a file is about each block in its reason, and no other.
    #[test]
    fn a_notice_about_a_file_tells_of_the_blocks_that_it_names(
        blocks in prop::sample::subsequence(vec!["a", "b", "c", "d"], 1..=4).prop_shuffle()
    ) {
        use holon_conditions::ConditionKind::*;
        let ids: Vec<String> = blocks.iter().map(|line| id(0, line)).collect();
        let (first, last) = (ids[0].clone(), ids[ids.len() - 1].clone());
        let reasons = [
            (CrashWriteAmbiguous { blocks: ids.clone() }, ids.clone()),
            (ContainerTitleRefused { block: first.clone() }, vec![first.clone()]),
            (
                CompanionPageIdOverruled { existing_id: first.clone(), companion_id: last.clone() },
                vec![first, last],
            ),
        ];
        for (reason, about) in reasons {
            let notice = holon_conditions::Condition { subject: "Notes.org".into(), reason };
            for line in ["a", "b", "c", "d"].map(|line| id(0, line)) {
                prop_assert_eq!(is_about(&notice, &line), about.contains(&line), "{:?}", notice);
            }
        }
    }
}

/// A line of the page and a field that only the probe has in conflict.
fn line_and_field() -> impl Strategy<Value = (&'static str, &'static str)> {
    let fields = vec!["text", "task_state", "owner"];
    (
        prop::sample::select(BLOCKS.to_vec()),
        prop::sample::select(fields),
    )
}

/// A notice about another line does not tell of a field that the probe lost.
#[test]
fn a_conflict_of_a_field_is_told_only_by_a_notice_about_its_line() {
    let tells = |(line, field): (&'static str, &'static str)| {
        let notice = holon_conditions::Condition {
            subject: id(0, line),
            reason: holon_conditions::ConditionKind::FileEditOverruled {
                file: format!("/vault/{}.org", page(0)),
                file_text: String::new(),
                change: holon_conditions::HolonChange::Edited {
                    fields: vec![field.to_string()],
                },
                conflict_copy: format!("/vault/{}.conflict.org", page(0)),
            },
        };
        let told = names_field(&overruled_notices(&[notice], 0), field);
        prop_assert_eq!(
            told,
            line == "probe",
            "{} of the probe, notice about {}",
            field,
            line
        );
        Ok(())
    };
    tells(("probe", "text")).unwrap();
    tells(("other", "text")).unwrap();
    TestRunner::default().run(&line_and_field(), tells).unwrap();
}

/// The place that Holon and the file give, where the two are in conflict.
fn places_in_conflict() -> impl Strategy<Value = (Place, Place)> {
    let places = || {
        prop::sample::select(vec![
            Place::ProbeUnderOther,
            Place::ProbeAtTop,
            Place::ProbeAfterOther,
            Place::OtherUnderProbe,
        ])
    };
    (places(), places()).prop_filter("no conflict of places", |(holon, file)| {
        let at = |place| Fields {
            place,
            ..Fields::default()
        };
        let case = Case::new(at(*holon), Outside::Fields(at(*file)));
        expected(0, &case, &at(*file)).conflicts.contains("place")
    })
}

/// The lines that a side gives another place.
fn moved_by(place: Place) -> &'static [&'static str] {
    match place {
        Place::Base => &[],
        Place::ProbeUnderOther | Place::ProbeAtTop => &["probe"],
        Place::ProbeAfterOther => &["probe", "other"],
        Place::OtherUnderProbe => &["other"],
    }
}

/// The line in conflict is the one that both sides gave another place. Where
/// each side moved its own line, it is the line of the file.
#[test]
fn a_conflict_of_a_place_is_told_only_by_a_notice_about_its_line() {
    let tells = |(holon, file): (Place, Place)| {
        let both: Vec<_> = moved_by(file)
            .iter()
            .filter(|line| moved_by(holon).contains(line))
            .collect();
        for line in ["probe", "other"] {
            let in_conflict = match both[..] {
                [] => moved_by(file).contains(&line),
                _ => both.contains(&&line),
            };
            prop_assert_eq!(
                can_name(line, "place", holon, file),
                in_conflict,
                "notice about {}, Holon {:?}, file {:?}",
                line,
                holon,
                file
            );
        }
        Ok(())
    };
    tells((Place::ProbeAtTop, Place::ProbeUnderOther)).unwrap();
    tells((Place::ProbeUnderOther, Place::OtherUnderProbe)).unwrap();
    tells((Place::ProbeAtTop, Place::ProbeAfterOther)).unwrap();
    TestRunner::default()
        .run(&places_in_conflict(), tells)
        .unwrap();
}

/// All pairs, not drawn ones: there are only 25.
#[test]
fn each_pair_of_places_has_the_line_in_conflict_of_the_table() {
    for (row, holon) in PLACES.into_iter().enumerate() {
        for (column, file) in PLACES.into_iter().enumerate() {
            let at = |place| Fields {
                place,
                ..Fields::default()
            };
            let case = Case::new(at(holon), Outside::Fields(at(file)));
            let conflict = expected(0, &case, &at(file)).conflicts.contains("place");
            let of_file = moved_by(file);
            let both = of_file.iter().any(|line| moved_by(holon).contains(line));
            for line in ["probe", "other"] {
                let moved = of_file.contains(&line) && (!both || moved_by(holon).contains(&line));
                assert_eq!(
                    LINE_IN_CONFLICT[row][column] == Some(line),
                    conflict && moved,
                    "{line}, Holon {holon:?}, file {file:?}"
                );
                if conflict {
                    assert_eq!(can_name(line, "place", holon, file), moved);
                }
            }
        }
    }
}

/// The block that a notice is about. Its text holds each line of the page.
fn subject_of_a_page_text() -> impl Strategy<Value = &'static str> {
    prop::sample::select(vec!["page", "a", "b", "c", "d"])
}

/// A notice that shows the text of a page tells of its subject, not of each
/// line in that text.
#[test]
fn a_notice_with_the_text_of_a_page_tells_only_of_its_subject() {
    with_vault(async |vault| {
        let bus = vault
            .env
            .injector()
            .expect("injector")
            .resolve::<Arc<holon_conditions::ConditionBus>>();
        let tells = |subject: &'static str| {
            let about = match subject {
                "page" => format!("block:{}", page(0)),
                line => id(0, line),
            };
            let notice = holon_conditions::Condition {
                subject: about,
                reason: holon_conditions::ConditionKind::HolonEditOverruled {
                    file: format!("{}.org", page(0)),
                    holon_text: file_of(0, &["a", "b", "c", "d"], None),
                    conflicts: vec![],
                    conflict_copy: format!("{}.conflict.org", page(0)),
                },
            };
            let key = notice.condition_key();
            bus.emit(notice);
            let told = vault.tells_of(0, "c");
            bus.clear(&key);
            prop_assert_eq!(told, subject == "c", "the notice is about {}", subject);
            Ok(())
        };
        tells("page").unwrap();
        TestRunner::default()
            .run(&subject_of_a_page_text(), tells)
            .unwrap();
    });
}

/// Fixed cases: the waits between Holon's move and the rename are the input.
#[test]
fn a_move_of_a_typed_line_stays_when_its_file_is_renamed_loro() {
    let (words, moves) = with_vault(async |vault| {
        let (mut words, mut moves) = (Vec::new(), Vec::new());
        for (at, wait) in WAITS_TO_A_RENAME.into_iter().enumerate() {
            let word = vault.type_a_word(at, &["a", "b", "c", "d"], "c").await;
            vault.move_line(&id(at, "c"), &id(at, "a")).await;
            tokio::time::sleep(Duration::from_millis(wait)).await;
            let to = vault.env.org_root().join(format!("Renamed{at}.org"));
            let renamed = vault.env.org_fs.rename(&vault.path(at), &to).await;
            renamed.expect("the user renames the file");
            vault.saved().await;
            assert_eq!(vault.rest().await, [""; 0], "wait {wait} ms: no rest");
            if !vault.has_word(at, "c", &word).await {
                words.push(wait);
            }
            let row = vault.row(at, "c").await.expect("the row of c");
            let told = vault.tells_of(at, "c");
            if row.parent != id(at, "a") && !told {
                moves.push(wait);
            }
        }
        (words, moves)
    });
    assert!(
        words.is_empty(),
        "a typed word is lost at a rename: waits {words:?} ms"
    );
    assert!(
        moves.is_empty(),
        "Holon's move of c is lost when the user renames the file, and no notice names it: waits {moves:?} ms"
    );
}

#[test]
fn an_outside_save_keeps_an_edit_the_table_lacks_loro() {
    keeps_both(true, Boot::RunsAhead, 0, 1);
}

#[test]
fn an_outside_save_keeps_an_unsaved_edit_loro() {
    keeps_both(true, Boot::Runs, 0, 1);
}

#[test]
fn an_outside_save_keeps_an_unsaved_edit_sqlonly() {
    keeps_both(false, Boot::Runs, 0, 1);
}

#[test]
fn an_outside_save_and_a_later_restart_keep_an_unsaved_edit_loro() {
    keeps_both(true, Boot::StartsAgain, 0, 1);
}

#[test]
fn an_outside_save_and_a_later_restart_keep_an_unsaved_edit_sqlonly() {
    keeps_both(false, Boot::StartsAgain, 0, 1);
}

#[test]
fn an_outside_save_after_a_kill_keeps_an_unsaved_edit_loro() {
    keeps_both(true, Boot::KilledWithoutBase, 0, 1);
}

#[test]
fn an_outside_save_after_a_kill_keeps_an_unsaved_edit_sqlonly() {
    keeps_both(false, Boot::KilledWithoutBase, 0, 1);
}

mod an_outside_save_before_a_restart_keeps_an_unsaved_edit {
    use super::*;

    macro_rules! parts {
        ($($name:ident: $loro:literal, $part:literal;)*) => {
            $(#[test]
            fn $name() {
                keeps_both($loro, Boot::Restarts, $part, RESTART_PARTS);
            })*
        };
    }

    parts! {
        loro_1: true, 0;
        loro_2: true, 1;
        loro_3: true, 2;
        loro_4: true, 3;
        sqlonly_1: false, 0;
        sqlonly_2: false, 1;
        sqlonly_3: false, 2;
        sqlonly_4: false, 3;
    }
}

/// What else a page's file holds above its first headline; no side edits it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
struct PageRest {
    task_keywords: bool,
    author: bool,
    id_line: bool,
    blank_line: bool,
    keyword_in_text: bool,
    /// A line of an example without the comma that Holon writes before it.
    as_written: bool,
    /// A space at the end of the text, which a read of Holon cuts.
    space_at_end: bool,
    crlf: bool,
}

/// The parts of a page that one file and one row share, as one side leaves
/// them.
#[derive(Debug, Clone, PartialEq, Eq)]
struct PageFields {
    title: &'static str,
    kind: &'static str,
    /// What is typed behind the first and behind the last line of the text.
    typed: [&'static str; 2],
    rest: PageRest,
}

impl Default for PageFields {
    fn default() -> Self {
        Self {
            title: "Base title",
            kind: "base",
            typed: ["", ""],
            rest: PageRest::default(),
        }
    }
}

impl PageFields {
    fn text(&self) -> String {
        let [first, last] = self.typed;
        let example = if self.rest.as_written {
            "\n#+begin_example\n*as written*\n#+end_example"
        } else {
            ""
        };
        // The parser gives a blank line above a keyword line to that line.
        let blank = if self.rest.keyword_in_text { "" } else { "\n" };
        format!("Alpha{first}\n{blank}Omega{last}{example}")
    }
}

#[derive(Debug, Clone)]
struct PageCase {
    holon: PageFields,
    file: PageFields,
}

fn render_page(case: usize, fields: &PageFields, later: &str) -> String {
    let PageFields {
        title, kind, rest, ..
    } = fields;
    let (page, mut text) = (page(case), fields.text());
    if rest.keyword_in_text {
        text = text.replacen('\n', "\n#+STARTUP: base\n", 1);
    }
    if rest.space_at_end {
        text.push(' ');
    }
    let id_line = format!("#+ID: {page}\n");
    let head: String = [
        (rest.task_keywords, "#+TODO: TODO DOING | DONE\n"),
        (rest.author, "#+AUTHOR: base\n"),
        (rest.id_line, id_line.as_str()),
        (rest.blank_line, "\n"),
    ]
    .into_iter()
    .filter_map(|(there, line)| there.then_some(line))
    .collect();
    let file = format!(
        ":PROPERTIES:\n:ID: {page}\n:kind: {kind}\n:END:\n#+TITLE: {title}\n{head}{text}\n\
         * Line\n:PROPERTIES:\n:ID: {page}-line\n:END:\n{later}"
    );
    if rest.crlf {
        file.replace('\n', "\r\n")
    } else {
        file
    }
}

/// The file of a page as Holon writes it: no space at the end of the text.
fn without_space_at_end(file: &str) -> String {
    let file = file.replacen(" \n* Line", "\n* Line", 1);
    file.replacen(" \r\n* Line", "\r\n* Line", 1)
}

/// What the store and the file must hold, and the fields a condition must name.
fn merged_page(case: &PageCase) -> (PageFields, BTreeSet<&'static str>) {
    let PageCase { holon, file } = case;
    let base = PageFields::default();
    let title = pick(&base.title, &holon.title, &file.title);
    let kind = pick(&base.kind, &holon.kind, &file.kind);
    let [first, last] = [0, 1].map(|line| pick(&"", &holon.typed[line], &file.typed[line]));
    let one_line = first.1 || last.1;
    let merged = PageFields {
        title: title.0,
        kind: kind.0,
        typed: if one_line {
            holon.typed
        } else {
            [first.0, last.0]
        },
        rest: file.rest,
    };
    let conflicts = [
        ("title", title.1),
        ("page property kind", kind.1),
        ("text", one_line),
    ];
    let conflicts = conflicts.into_iter().filter(|(_, both)| *both);
    (merged, conflicts.map(|(field, _)| field).collect())
}

/// `by`: the values of this side, so the two sides never agree on a change.
fn page_fields(by: &'static str) -> impl Strategy<Value = PageFields> {
    any::<[bool; 4]>().prop_map(move |[title, kind, first, last]| {
        let base = PageFields::default();
        PageFields {
            title: if title { by } else { base.title },
            kind: if kind { by } else { base.kind },
            typed: [first, last].map(|typed| if typed { by } else { "" }),
            rest: PageRest::default(),
        }
    })
}

fn page_rest() -> impl Strategy<Value = PageRest> {
    any::<[bool; 8]>().prop_map(
        |[
            task_keywords,
            author,
            id_line,
            blank_line,
            keyword_in_text,
            as_written,
            space_at_end,
            crlf,
        ]| PageRest {
            task_keywords,
            author,
            id_line,
            blank_line,
            keyword_in_text,
            as_written,
            // The first read writes such a file again, with the comma.
            space_at_end: space_at_end && !as_written,
            crlf,
        },
    )
}

fn page_case(mut holon: PageFields, mut file: PageFields, rest: PageRest) -> PageCase {
    holon.rest = rest;
    file.rest = rest;
    PageCase { holon, file }
}

/// Both sides change one field, both change all, or each one another line; the
/// last also in a file with everything that a page can hold.
fn page_examples() -> Vec<PageCase> {
    let side = |by: &'static str, field: &str| {
        let mut fields = PageFields::default();
        if ["title", "all"].contains(&field) {
            fields.title = by;
        }
        if ["kind", "all"].contains(&field) {
            fields.kind = by;
        }
        if ["first", "all"].contains(&field) {
            fields.typed[0] = by;
        }
        if ["last", "all"].contains(&field) {
            fields.typed[1] = by;
        }
        fields
    };
    let nothing = PageRest::default();
    let everything = PageRest {
        task_keywords: true,
        author: true,
        id_line: true,
        blank_line: true,
        keyword_in_text: true,
        as_written: true,
        space_at_end: false,
        crlf: true,
    };
    let space = PageRest {
        space_at_end: true,
        ..nothing
    };
    [
        ("title", "title", nothing),
        ("kind", "kind", nothing),
        ("first", "first", nothing),
        ("first", "last", nothing),
        ("all", "all", nothing),
        ("first", "last", everything),
        ("title", "kind", everything),
        ("title", "last", space),
        ("nothing", "first", space),
        ("first", "last", space),
    ]
    .into_iter()
    .map(|(holon, file, rest)| page_case(side("Holon", holon), side("Disk", file), rest))
    .collect()
}

impl Vault {
    /// The text and the properties of the page's own row.
    async fn page_row(&self, case: usize) -> (String, BTreeMap<String, Value>) {
        let rows = self
            .env
            .query_sql(&format!(
                "SELECT content, properties FROM block_raw WHERE id = 'block:{}'",
                page(case)
            ))
            .await
            .expect("query block_raw");
        let row = rows.first().expect("the page's row");
        let content = row.get("content").and_then(|v| v.as_string());
        let Some(Value::Object(properties)) = row.get("properties") else {
            panic!("the page has no properties: {row:?}");
        };
        (
            content.expect("content column").to_string(),
            properties.clone().into_iter().collect(),
        )
    }

    /// Whether the page's row holds each field that the parser reads from
    /// `file`, else the fields that it does not.
    async fn holds_each_field(&self, case: usize, file: &str) -> Result<(), String> {
        let path = self.path(case);
        let root = path.parent().expect("the vault");
        let parsed = parse_org_file(&path, file, &EntityUri::no_parent(), root).expect("parse");
        let (_, held) = self.page_row(case).await;
        let lost: Vec<_> = parsed
            .document
            .properties
            .iter()
            .filter(|(key, value)| held.get(key.as_str()) != Some(value))
            .collect();
        if lost.is_empty() {
            return Ok(());
        }
        Err(format!(
            "loro={} page {case}: the first read of {file:?} lost {lost:?}, the row holds {held:?}",
            self.loro
        ))
    }

    async fn drawer(&self, case: usize) -> serde_json::Map<String, serde_json::Value> {
        let (_, properties) = self.page_row(case).await;
        let drawer = properties.get("_file_properties");
        let drawer = drawer.unwrap_or_else(|| panic!("page {case} has no drawer: {properties:?}"));
        serde_json::from_str(drawer.as_string().expect("a text")).expect("a drawer")
    }

    /// Whether the page's row says what `want` says, else what it says.
    async fn page_holds(&self, case: usize, want: &PageFields) -> Result<(), String> {
        let (content, properties) = self.page_row(case).await;
        let title = properties.get("title").and_then(|v| v.as_string());
        let kind = self.drawer(case).await.get("kind").cloned();
        if content == format!("{}\n{}", page(case), want.text())
            && title == Some(want.title)
            && kind == Some(want.kind.into())
        {
            return Ok(());
        }
        Err(format!(
            "want {want:?}, the store holds {content:?} {properties:?}"
        ))
    }

    async fn change_page(&self, case: usize, to: &PageFields) {
        let base = PageFields::default();
        let mut fields = Vec::new();
        if to.title != base.title {
            fields.push(("title", to.title.to_string()));
        }
        if to.kind != base.kind {
            let mut drawer = self.drawer(case).await;
            drawer.insert("kind".into(), to.kind.into());
            let drawer = serde_json::to_string(&drawer).expect("a drawer");
            fields.push(("_file_properties", drawer));
        }
        if to.typed != base.typed {
            fields.push(("content", format!("{}\n{}", page(case), to.text())));
        }
        for (field, value) in fields {
            self.op(
                "set_field",
                &[
                    ("id", Value::String(format!("block:{}", page(case)))),
                    ("field", Value::String(field.into())),
                    ("value", Value::String(value)),
                ],
            )
            .await;
        }
    }

    async fn check_page(&self, at: usize, case: &PageCase, later: &str) -> Result<(), String> {
        let (want, conflicts) = merged_page(case);
        self.page_holds(at, &want).await?;
        let disk = self.disk(&self.path(at)).await;
        let mut want_disk = render_page(at, &want, later);
        if want.typed != case.file.typed {
            want_disk = want_disk.replace("*as written*", ",*as written*");
        }
        if without_space_at_end(&disk) != without_space_at_end(&want_disk) {
            return Err(format!("on disk: want\n{want_disk}\nfound\n{disk}"));
        }
        let copies = self.conflict_copies(at).await;
        let want_copies: Vec<String> = conflicts
            .first()
            .map(|_| render_page(at, &case.file, ""))
            .into_iter()
            .collect();
        if copies != want_copies {
            return Err(format!(
                "conflict copies: want {want_copies:?}, found {copies:?}"
            ));
        }
        let told = self.conditions(at);
        for field in ["title", "page property kind", "text"] {
            let named = told
                .iter()
                .any(|c| c.contains("FileEditOverruled") && c.contains(&format!("\"{field}")));
            if named != conflicts.contains(field) {
                return Err(format!(
                    "the conditions must name exactly {conflicts:?}: {told:#?}"
                ));
            }
        }
        if told.is_empty() != conflicts.is_empty() {
            return Err(format!("want {conflicts:?}, conditions {told:#?}"));
        }
        Ok(())
    }

    async fn run_pages(&self, cases: &[PageCase]) -> Result<(), String> {
        let first = self.next_case.get();
        self.next_case.set(first + cases.len());
        let numbered: Vec<(usize, &PageCase)> = (first..).zip(cases).collect();
        let base_of = |case: &PageCase| PageFields {
            rest: case.file.rest,
            ..PageFields::default()
        };
        for (at, case) in &numbered {
            self.save(*at, &render_page(*at, &base_of(case), "")).await;
        }
        self.saved().await;
        for (at, case) in &numbered {
            let base = base_of(case);
            self.holds_each_field(*at, &render_page(*at, &base, ""))
                .await?;
            self.page_holds(*at, &base).await?;
            self.env.org_fs.arm_write_failure(&self.path(*at));
            self.change_page(*at, &case.holon).await;
        }
        for (at, case) in &numbered {
            polling::wait_until(
                "Holon's change is in the table",
                Duration::from_secs(30),
                || async {
                    match self.page_holds(*at, &case.holon).await {
                        Ok(()) => polling::Probe::Reached(()),
                        Err(e) => polling::Probe::NotYet(e),
                    }
                },
            )
            .await
            .unwrap_or_else(|hung| panic!("{hung}"));
        }
        for (at, case) in &numbered {
            assert_eq!(
                without_space_at_end(&self.disk(&self.path(*at)).await),
                without_space_at_end(&render_page(*at, &base_of(case), "")),
                "case {at} is not staged: Holon's change is on disk"
            );
            self.save(*at, &render_page(*at, &case.file, "")).await;
            self.env.org_fs.clear_write_faults(&self.path(*at));
        }
        self.saved().await;
        self.check_pages(&numbered, |_| String::new()).await?;

        // A read that finds a new line, so it is no echo of Holon's own write.
        let later = |at: usize| {
            let page = page(at);
            format!("* Later\n:PROPERTIES:\n:ID: {page}-later\n:END:\n")
        };
        let mut rows = Vec::new();
        for (at, case) in &numbered {
            rows.push(self.page_row(*at).await);
            let disk = self.disk(&self.path(*at)).await;
            let mut added = later(*at);
            if case.file.rest.crlf {
                added = added.replace('\n', "\r\n");
            }
            self.save(*at, &format!("{disk}{added}")).await;
        }
        self.saved().await;
        self.check_pages(&numbered, later).await?;
        for ((at, case), before) in numbered.iter().zip(rows) {
            assert!(self.row(*at, "later").await.is_some(), "case {at}: no read");
            let after = self.page_row(*at).await;
            if without_raw_forms(&after) != without_raw_forms(&before) {
                return Err(format!(
                    "case {at} {case:?}: the second read made {after:?} of {before:?}"
                ));
            }
        }
        Ok(())
    }

    /// A page's drawer above its title stays in the file: when the file is new,
    /// or known without it, and through Holon's next write. Fixed cases: only
    /// whether the file is known and the number of keys matter.
    async fn keeps_a_new_drawer(&self) -> Result<(), String> {
        let mut wrong = Vec::new();
        for known in [false, true] {
            for more in [
                "",
                ":kind: base\n",
                ":kind: base\n:rest: stays\n:CATEGORY: work\n",
            ] {
                let at = self.next_case.get();
                self.next_case.set(at + 1);
                let page = page(at);
                let file = |id: &str, line: &str| {
                    format!(
                        "{id}#+TITLE: Base title\n#+AUTHOR: me\nAlpha\n* {line}\n\
                         :PROPERTIES:\n:ID: {page}-line\n:END:\n"
                    )
                };
                let drawer = format!(":PROPERTIES:\n:ID: {page}\n{more}:END:\n");
                if known {
                    self.save(at, &file(&format!("#+ID: {page}\n"), "Line"))
                        .await;
                    self.saved().await;
                }
                self.save(at, &file(&drawer, "Line")).await;
                self.saved().await;
                let read = self.disk(&self.path(at)).await;
                self.op(
                    "set_field",
                    &[
                        ("id", Value::String(id(at, "line"))),
                        ("field", Value::String("content".into())),
                        ("value", Value::String("Line changed".into())),
                    ],
                )
                .await;
                let want = file(&drawer, "Line changed");
                let written = polling::wait_until(
                    "Holon's change of the line is in the file",
                    Duration::from_secs(30),
                    || async {
                        let disk = self.disk(&self.path(at)).await;
                        if disk.contains("* Line changed") {
                            polling::Probe::Reached(disk)
                        } else {
                            polling::Probe::NotYet(disk)
                        }
                    },
                )
                .await
                .unwrap_or_else(|hung| panic!("{hung}"));
                let copies = self.conflict_copies(at).await;
                if read != file(&drawer, "Line") || written != want || !copies.is_empty() {
                    wrong.push(format!(
                        "loro={} known={known} more={more:?}: after the read\n{read}\n\
                         after Holon's write\n{written}\ncopies {copies:?}",
                        self.loro
                    ));
                }
            }
        }
        if wrong.is_empty() {
            return Ok(());
        }
        Err(format!(
            "{} of 6 drawers wrong\n{}",
            wrong.len(),
            wrong.join("\n")
        ))
    }

    async fn check_pages(
        &self,
        cases: &[(usize, &PageCase)],
        later: impl Fn(usize) -> String,
    ) -> Result<(), String> {
        let mut wrong = Vec::new();
        for (at, case) in cases {
            if let Err(e) = self.check_page(*at, case, &later(*at)).await {
                wrong.push(format!("loro={} case {at} {case:?}:\n{e}", self.loro));
            }
        }
        if wrong.is_empty() {
            return Ok(());
        }
        Err(format!(
            "{} of {} pages wrong\n{}",
            wrong.len(),
            cases.len(),
            wrong.join("\n")
        ))
    }
}

/// The page's row without the raw `#+TITLE:` line and the text as written:
/// after a merge both are those of the outside save until the next read, and
/// the renderer takes neither where the title or the text differs.
fn without_raw_forms(row: &(String, BTreeMap<String, Value>)) -> (String, BTreeMap<String, Value>) {
    let mut row = row.clone();
    row.1.remove("_authored_text");
    if let Some(Value::String(raw)) = row.1.get_mut("_header_lines") {
        let mut lines: Vec<String> = serde_json::from_str(raw).expect("header lines");
        lines.retain(|line| !line.starts_with("#+TITLE:"));
        *raw = serde_json::to_string(&lines).expect("header lines");
    }
    row
}

/// The two stores write a page's row in different ways, so each one runs the
/// merge of its title, its drawer and its text.
fn a_page_keeps_the_change_of_each_side(loro: bool) {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("build runtime"));
    let mut vault = rt.block_on(Vault::boot(rt.clone(), loro));
    rt.block_on(vault.keeps_a_new_drawer())
        .unwrap_or_else(|e| panic!("static example: {e}"));
    rt.block_on(vault.run_pages(&page_examples()))
        .unwrap_or_else(|e| panic!("static example: {e}"));
    let mut runner = TestRunner::new(Config {
        cases: std::env::var("PROPTEST_CASES").map_or(3, |n| n.parse().expect("PROPTEST_CASES")),
        failure_persistence: None,
        max_shrink_iters: 40,
        ..Config::default()
    });
    let case = (page_fields("Holon"), page_fields("Disk"), page_rest())
        .prop_map(|(holon, file, rest)| page_case(holon, file, rest));
    runner
        .run(&proptest::collection::vec(case, 8..24), |cases| {
            rt.block_on(vault.run_pages(&cases))
                .map_err(TestCaseError::fail)
        })
        .unwrap_or_else(|e| panic!("{e}"));
    println!("pages checked: {}", vault.next_case.get());
    rt.block_on(vault.env.stop_app()).expect("stop_app");
}

#[test]
fn a_page_keeps_the_change_of_each_side_loro() {
    a_page_keeps_the_change_of_each_side(true);
}

#[test]
fn a_page_keeps_the_change_of_each_side_sqlonly() {
    a_page_keeps_the_change_of_each_side(false);
}

/// Where the file of a page has a space at the end of a line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Space {
    No,
    Headline,
    LastLineOfABlock,
    PageText,
    SourceLine,
}

/// A page that an older version of Holon left in the vault.
#[derive(Debug, Clone, Copy)]
struct OldPage {
    /// Whether the page's row holds the drawer of the file.
    drawer: bool,
    /// Whether it holds the lines between the drawer and the text.
    header_lines: bool,
    base: bool,
    space: Space,
}

/// Who changed the page's line since the older version wrote the file.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ChangedBy {
    Nobody,
    Holon,
    File,
    /// Holon the line, the file the page's text.
    Both,
}

impl ChangedBy {
    const ALL: [ChangedBy; 4] = [
        ChangedBy::Nobody,
        ChangedBy::Holon,
        ChangedBy::File,
        ChangedBy::Both,
    ];

    fn holon(self) -> bool {
        matches!(self, ChangedBy::Holon | ChangedBy::Both)
    }
}

impl OldPage {
    fn all() -> impl Iterator<Item = OldPage> {
        let spaces = [
            Space::No,
            Space::Headline,
            Space::LastLineOfABlock,
            Space::PageText,
            Space::SourceLine,
        ];
        let bits = || [true, false].into_iter();
        spaces.into_iter().flat_map(move |space| {
            bits().flat_map(move |drawer| {
                bits().flat_map(move |header_lines| {
                    bits().map(move |base| OldPage {
                        drawer,
                        header_lines,
                        base,
                        space,
                    })
                })
            })
        })
    }

    fn file(self, case: usize) -> String {
        let page = page(case);
        let end = |at: Space| if self.space == at { " " } else { "" };
        let source = match self.space {
            Space::SourceLine => {
                format!("#+BEGIN_SRC python :id {page}-line::src::0\nx = 1 \n#+END_SRC\n")
            }
            _ => String::new(),
        };
        format!(
            ":PROPERTIES:\n:ID: {page}\n:kind: base\n:END:\n#+TITLE: Base title\n#+AUTHOR: me\n\
             Alpha{}\n* Line{}\n:PROPERTIES:\n:ID: {page}-line\n:END:\nBelow{}\n{source}",
            end(Space::PageText),
            end(Space::Headline),
            end(Space::LastLineOfABlock),
        )
    }

    /// `text` as a read of Holon leaves it: without the space at the end of
    /// the last text line of a block or of the page. That a source block loses
    /// it too is a known fault of main.
    fn read(self, text: &str) -> String {
        let cut = match self.space {
            Space::LastLineOfABlock => "Below",
            Space::PageText => "Alpha",
            Space::SourceLine => "x = 1",
            Space::No | Space::Headline => return text.to_string(),
        };
        let lines = text.lines().map(|line| match line.starts_with(cut) {
            true => format!("{}\n", line.trim_end()),
            false => format!("{line}\n"),
        });
        lines.collect()
    }
}

impl Vault {
    /// The hash that the renderer `version` recorded for `file`.
    fn recorded_hash(&self, version: u32, file: &str) -> String {
        let consolidator = if self.loro { "Upstream" } else { "Store" };
        BaseSidecars::hash(&format!("{version}\0{consolidator}\0{file}"))
    }

    /// Clears `field` of the page's row. Only the read of a file may write the
    /// fields of its layout.
    async fn clear_as_a_read_does(&self, case: usize, field: &str) {
        let params = [
            ("id", Value::String(format!("block:{}", page(case)))),
            ("field", Value::String(field.into())),
            ("value", Value::REMOVED),
        ];
        let params = params.map(|(key, value)| (Arc::from(key), value));
        let origin = holon_api::OpOrigin::Ingest;
        self.env
            .engine()
            .execute_operation(
                &"block".to_string().into(),
                "set_field",
                params.into(),
                origin,
            )
            .await
            .unwrap_or_else(|e| panic!("clear {field}: {e:#}"));
    }

    async fn content_hash(&self, case: usize) -> String {
        let rows = self
            .env
            .query_sql(&format!(
                "SELECT content_hash FROM file WHERE name = '{}.org'",
                page(case)
            ))
            .await
            .expect("query file");
        let hash = rows.first().expect("the file's row").get("content_hash");
        hash.and_then(|v| v.as_string())
            .expect("a hash")
            .to_string()
    }

    async fn every_file(&self) -> BTreeMap<PathBuf, String> {
        let scan = self.env.org_fs.scan_directory(self.env.org_root()).await;
        let mut files = BTreeMap::new();
        for path in scan.expect("scan the vault").files {
            let text = self.disk(&path).await;
            files.insert(path, text);
        }
        files
    }

    /// Leaves `pages` as the version before this one left them, starts this
    /// version for the first time, and tells what is wrong then.
    async fn first_start(&mut self, pages: &[(OldPage, ChangedBy)]) -> Vec<String> {
        let current: u32 = RENDERER_VERSION.parse().expect("a number");
        let first = self.next_case.get();
        self.next_case.set(first + pages.len());
        let numbered: Vec<_> = (first..).zip(pages.iter().copied()).collect();
        for (at, (old, _)) in &numbered {
            self.save(*at, &old.file(*at)).await;
        }
        self.saved().await;
        for (at, (old, by)) in &numbered {
            let file = old.file(*at);
            let read = self.disk(&self.path(*at)).await;
            if read != file {
                println!("STAGE loro={} {old:?}: {file:?} became {read:?}", self.loro);
            }
            let mut lacks = Vec::new();
            if !old.drawer {
                lacks.push(org_props::FILE_PROPERTIES);
            }
            if !old.header_lines {
                lacks.extend([org_props::HEADER_LINES, org_props::HEADER_PLACES]);
            }
            for field in lacks {
                self.clear_as_a_read_does(*at, field).await;
            }
            if by.holon() {
                let line = self.row(*at, "line").await.expect("the line").content;
                let line = line.replacen("Line", "Line of Holon", 1);
                self.op(
                    "set_field",
                    &[
                        ("id", Value::String(id(*at, "line"))),
                        ("field", Value::String("content".into())),
                        ("value", Value::String(line)),
                    ],
                )
                .await;
            }
        }
        self.env.settle().await;
        for (at, (old, by)) in &numbered {
            let (_, row) = self.page_row(*at).await;
            let holds = |field: &str| row.get(field).is_some_and(|v| *v != Value::Null);
            let line = self.row(*at, "line").await.expect("the line").content;
            assert!(
                (old.drawer || !holds(org_props::FILE_PROPERTIES))
                    && (old.header_lines || !holds(org_props::HEADER_LINES))
                    && line.contains("Line of Holon") == by.holon(),
                "case {at} {old:?} {by:?} is not staged: {line:?} {row:?}"
            );
        }
        self.env.stop_app().await.expect("stop_app");

        // Holon wrote the changed rows into the files: put each file back.
        let bases = BaseSidecars::new(self.env.org_root(), self.env.org_fs.clone());
        let mut want = self.every_file().await;
        let mut before = BTreeMap::new();
        for (at, (old, by)) in &numbered {
            let (path, file) = (self.path(*at), old.file(*at));
            self.save(*at, &file).await;
            let name = format!("{}.org", page(*at));
            let row = EntityUri::file(&name);
            let mut base = bases.put(&row, &file).await.expect("store the base");
            if !old.base {
                base.clear();
            }
            // A stop with an open change records no hash.
            let hash = match by.holon() {
                true => String::new(),
                false => self.recorded_hash(current - 1, &file),
            };
            let db = TursoBackend::open_database(self.env.temp_path().join("test.db"));
            let store = db.expect("open the store").connect(ConnectOpts::new());
            let changed = store.expect("connect").execute(format!(
                "UPDATE file SET content_hash = '{hash}', base_hash = '{base}' WHERE id = '{row}'"
            ));
            changed.expect("record the older version");
            let of_holon = |text: &str| text.replacen("* Line", "* Line of Holon", 1);
            let (saved, wanted) = match by {
                ChangedBy::Nobody => (file.clone(), file),
                ChangedBy::Holon => (file.clone(), of_holon(&file)),
                ChangedBy::File => {
                    let saved = file.replacen("* Line", "* Line of the file", 1);
                    (saved.clone(), saved)
                }
                ChangedBy::Both => {
                    let saved = file.replacen("Alpha", "Alpha of the file", 1);
                    let merged = match old.base {
                        true => of_holon(&saved),
                        false => saved.clone(),
                    };
                    (saved, merged)
                }
            };
            self.save(*at, &saved).await;
            before.insert(*at, saved);
            want.insert(path, old.read(&wanted));
        }

        self.env.start_app(true).await.expect("the first start");
        self.saved().await;
        let mut found = self.every_file().await;
        let mut wrong = Vec::new();
        for (at, (old, by)) in &numbered {
            let mut faults = Vec::new();
            let path = self.path(*at);
            let mut want = want.remove(&path).expect("the page's file");
            let disk = found.remove(&path).expect("the page is on disk");
            // Known fault of main: with Loro the text of a block with such a
            // space stays Holon's, and the outside change is in one copy.
            let overruled = self.loro
                && !old.base
                && (old.space, *by) == (Space::LastLineOfABlock, ChangedBy::File)
                && disk == old.read(&old.file(*at));
            if overruled {
                want = disk.clone();
            }
            // The file keeps its space until Holon writes it for another
            // change.
            if old.read(&disk) != want {
                faults.push(format!("FILE want {want:?}, found {disk:?}"));
            }
            let hash = self.content_hash(*at).await;
            // The hash of a page that this start wrote or changed comes at the
            // stop, that of a page still to be written without its space too.
            let changed = *by != ChangedBy::Nobody || disk != before[at];
            let owed = (changed || old.read(&disk) != disk) && hash.is_empty();
            if !owed && hash != self.recorded_hash(current, &disk) {
                faults.push(format!("NOT READ, the row records {hash:?}"));
            }
            if let Err(e) = self.holds_each_field(*at, &disk).await {
                faults.push(format!("FIELD {e}"));
            }
            let line = self.row(*at, "line").await.expect("the line").content;
            let headline = want.lines().find_map(|l| l.strip_prefix("* "));
            if line.lines().next().map(str::trim_end) != headline.map(str::trim_end) {
                faults.push(format!("LINE {line:?}"));
            }
            // Only `Both` has a text of Holon that the file never had.
            let kept = match (*by == ChangedBy::Both && !old.base, overruled) {
                (true, _) => Some(("* Line of Holon", "HolonEditOverruled")),
                (_, true) => Some(("* Line of the file", "FileEditOverruled")),
                _ => None,
            };
            let copies = self.conflict_copies(*at).await;
            if copies.len() != usize::from(kept.is_some())
                || !kept.is_none_or(|(text, _)| copies[0].contains(text))
            {
                faults.push(format!("COPIES {copies:?}"));
            }
            let page = format!("{}.", page(*at));
            found.retain(|path, _| {
                let name = path.file_name().and_then(|n| n.to_str());
                !name.expect("a name").starts_with(&page)
            });
            let told = self.conditions(*at);
            if told.len() != usize::from(kept.is_some())
                || !kept.is_none_or(|(_, notice)| told[0].contains(notice))
            {
                faults.push(format!("NOTICES {told:?}"));
            }
            if !faults.is_empty() {
                wrong.push(format!(
                    "WRONG loro={} case {at} {old:?} {by:?}: {}",
                    self.loro,
                    faults.join("; ")
                ));
            }
        }
        // This start may write a page of the last call without its space.
        for file in found.values_mut().chain(want.values_mut()) {
            *file = without_space_at_end(file);
        }
        if found != want {
            wrong.push(format!(
                "WRONG loro={} other files: want {want:?}, found {found:?}",
                self.loro
            ));
        }
        println!(
            "old vault loro={}: {} pages, {} wrong\n{}",
            self.loro,
            pages.len(),
            wrong.len(),
            wrong.join("\n")
        );
        wrong
    }
}

/// The first start of a new renderer version reads each file again. It changes
/// no file, copy or notice of a vault at rest, but for the space at the end of
/// a last text line. A change that Holon or the file got before it is in both,
/// once; a text of Holon that cannot be merged is in one copy.
///
/// No draw: the list of page states is short, and all of them run.
fn a_first_start_of_a_version_leaves_an_old_vault_as_it_is(loro: bool) {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("build runtime"));
    let mut vault = rt.block_on(Vault::boot(rt.clone(), loro));
    let at_rest: Vec<_> = OldPage::all().map(|old| (old, ChangedBy::Nobody)).collect();
    // Without a base Holon takes the file's text: `Both` shows it.
    let changed: Vec<_> = ChangedBy::ALL
        .into_iter()
        .flat_map(|by| OldPage::all().map(move |old| (old, by)))
        .filter(|(old, by)| *by != ChangedBy::Holon || old.base)
        .collect();
    let mut wrong = rt.block_on(vault.first_start(&at_rest));
    wrong.extend(rt.block_on(vault.first_start(&changed)));
    assert!(wrong.is_empty(), "{} pages wrong", wrong.len());
    rt.block_on(vault.env.stop_app()).expect("stop_app");
}

#[test]
fn a_first_start_of_a_version_leaves_an_old_vault_as_it_is_loro() {
    a_first_start_of_a_version_leaves_an_old_vault_as_it_is(true);
}

#[test]
fn a_first_start_of_a_version_leaves_an_old_vault_as_it_is_sqlonly() {
    a_first_start_of_a_version_leaves_an_old_vault_as_it_is(false);
}
