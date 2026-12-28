//! A change made in Holon that is not on disk yet, and an outside save of the
//! same page file. Each change of either side reaches the store, or a kept copy
//! that a notice names holds the whole save.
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
use holon_app::file_sync::FileSyncStarted;
use holon_conditions::ConditionKind;
use holon_conditions::FileSyncChoice;
use holon_conditions::FileSyncKind;
use holon_conditions::FileSyncNotice;
use holon_filesystem::DocumentManager;
use holon_filesystem::FileSystem;
use holon_integration_tests::TestEnvironment;
use holon_integration_tests::polling;
use holon_integration_tests::test_tracing::SpanCollector;
use holon_integration_tests::test_tracing::attach_scope_to_runtime;
use holon_integration_tests::test_tracing::begin_test_scope;
use proptest::prelude::*;
use proptest::strategy::ValueTree;
use proptest::test_runner::TestRunner;

use crate::boot_suite::kept_copies;
use crate::boot_suite::kept_copies::Copy;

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

/// ONENOTICE1987: one of the two names the page of a deleted line that is back.
const TELLS_OF_A_LINE_BACK: [FileSyncKind; 2] = [FileSyncKind::PutBack, FileSyncKind::LinesStay];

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

    fn holon_changes(&self) -> bool {
        self.holon != Fields::default()
            || self.adds_child
            || self.deletes_other
            || self.beside != Beside::Nothing
    }

    /// The editor saves the text that Holon wrote last, and Holon's page has
    /// another value in one of its lines, or lacks a line.
    fn goes_back(&self) -> bool {
        let base = Fields::default();
        let of_page = Fields {
            place: base.place,
            ..self.holon.clone()
        };
        matches!(&self.outside, Outside::Fields(file) if *file == base)
            && (of_page != base || self.deletes_other || self.beside == Beside::DeletesNear)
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
    /// The app runs during the save, and stops and starts after it.
    StartsAgain,
}

/// Whether the notice names the page of `case`, or its file.
fn names_page(notice: &FileSyncNotice, case: usize) -> bool {
    let page = page(case);
    let names = [format!("\u{201c}{page}\u{201d}"), format!("{page}.org")];
    let detail = &notice.detail;
    std::iter::once(&detail.headline)
        .chain(&detail.body)
        .any(|text| names.iter().any(|name| text.contains(name)))
}

/// What the user can read about the pages.
struct Told {
    notices: Vec<FileSyncNotice>,
    copies: Vec<Copy>,
}

impl Told {
    /// The kinds of the notices about the page. Not that of the kept copies:
    /// [`Copy::told`] says it for each one.
    fn kinds(&self, case: usize) -> BTreeSet<&'static str> {
        let of_page = self.notices.iter().filter(|n| names_page(n, case));
        of_page
            .map(|n| n.kind)
            .filter(|kind| *kind != FileSyncKind::KeptCopy)
            .map(FileSyncKind::name)
            .collect()
    }

    fn copies(&self, case: usize) -> Vec<&Copy> {
        let of_page = |copy: &&Copy| is_copy_of(copy, case);
        self.copies.iter().filter(of_page).collect()
    }

    fn naming(&self, copy: &Copy) -> Vec<&FileSyncNotice> {
        let names = |notice: &&FileSyncNotice| kept_copies::says_kept(notice, &copy.name);
        self.notices.iter().filter(names).collect()
    }

    /// A start cannot know whether the save came before Holon's change, so it
    /// may keep the text of the save although both changes are in the page.
    fn is_spare(&self, copy: &Copy, boot: Boot, saved: &str) -> bool {
        boot == Boot::Restarts
            && copy.text == saved
            && self.naming(copy).len() == 1
            && says_spare(self.naming(copy)[0], copy)
    }
}

/// Whether the notice says that the page has both changes and the copy is
/// spare.
fn says_spare(notice: &FileSyncNotice, copy: &Copy) -> bool {
    let detail = &notice.detail;
    let of_copy = detail.body.iter().find(|line| line.starts_with(&copy.name));
    notice.kind == FileSyncKind::KeptCopy
        && of_copy.is_some_and(|line| {
            line.ends_with("for safety")
                || detail.headline.starts_with("Both changes are in the page.")
        })
}

fn is_copy_of(copy: &Copy, case: usize) -> bool {
    let name = copy.name.rsplit('/').next().expect("a file name");
    name.starts_with(&format!("{}.", page(case)))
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
    /// Holon's value stands, and a kept copy has that of the file.
    copied: BTreeSet<&'static str>,
    place: PlaceTold,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PlaceTold {
    Never,
    /// Both sides gave one line another place, and Holon's stands.
    Overruled,
    /// The file puts the probe below the `Other` that Holon deleted. No text is
    /// in question, so a notice is not owed.
    MayBe,
}

/// What both sides typed at one spot: both words stand, the one of Holon first.
fn joined(holon: &str, file: &str) -> String {
    match holon == file {
        true => holon.to_string(),
        false => format!("{holon}{file}"),
    }
}

/// Both sides changed the first word of the body, each to another text. A word
/// typed at the end of the headline stands next to it and belongs to the
/// change.
fn change_one_word(holon: &Text, file: &Text) -> bool {
    let apart = |h: &str, f: &str| !h.is_empty() && !f.is_empty() && h != f;
    apart(holon.first, file.first)
        || (!holon.first.is_empty()
            && holon.first == file.first
            && apart(holon.headline, file.headline))
}

fn expected(case: usize, change: &Case, file: &Fields) -> Expected {
    let holon = &change.holon;
    let base = Fields::default();
    let mut copied = BTreeSet::new();

    let (text, both) = pick(&base.text, &holon.text, &file.text);
    let merges = !holon.text.bold && !file.text.bold && !change_one_word(&holon.text, &file.text);
    let words = if both && merges {
        let typed = std::iter::zip(holon.text.typed(), file.text.typed());
        let typed: Vec<String> = typed.map(|(h, f)| joined(h, f)).collect();
        let [headline, first, body] = &typed[..] else {
            unreachable!("three spots")
        };
        format!("Probe{case}{headline}\nbody{first} line{body}")
    } else {
        if both {
            copied.insert("text");
        }
        content(case, &text)
    };

    let (task, both) = pick(&base.task, &holon.task, &file.task);
    if both {
        copied.insert("task_state");
    }
    let (owner, both) = pick(&base.owner, &holon.owner, &file.owner);
    if both {
        copied.insert("owner");
    }
    let (tags, both) = pick(&base.tags, &holon.tags, &file.tags);
    if both {
        copied.insert("tags");
    }

    // `ProbeAfterOther` changes only an order: another parent of the probe goes
    // before it.
    let mut place_told = PlaceTold::Never;
    let (place, both) = pick(&base.place, &holon.place, &file.place);
    let mut parents_of = parents(case, place);
    if both {
        use Place::*;
        match (holon.place, file.place) {
            (ProbeUnderOther | ProbeAtTop, ProbeAfterOther) => {}
            (ProbeAfterOther, ProbeUnderOther | ProbeAtTop) => {
                parents_of = parents(case, file.place);
            }
            (ProbeAtTop, OtherUnderProbe) | (OtherUnderProbe, ProbeAtTop) => {
                parents_of = (
                    parents(case, ProbeAtTop).0,
                    parents(case, OtherUnderProbe).1,
                );
            }
            _ => place_told = PlaceTold::Overruled,
        }
    }
    if change.deletes_other && file.place == Place::ProbeUnderOther {
        place_told = PlaceTold::MayBe;
        parents_of = parents(case, holon.place);
    }
    Expected {
        content: words,
        bold: text.bold,
        task,
        owner,
        tags,
        parents: parents_of,
        probe_first: match place {
            _ if place_told != PlaceTold::Never || both => None,
            Place::Base => Some(true),
            Place::ProbeAfterOther => Some(false),
            _ => None,
        },
        copied,
        place: place_told,
    }
}

/// The live blocks after the delete, and whether a deleted one is back. A block
/// that Holon changed stays, with the ones above it up to the first block still
/// in the file. Another order alone is no change: the deletion stands.
fn kept_after_delete(case: &Case, deleted: Deleted) -> (BTreeSet<&'static str>, bool) {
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
    let moved_probe = matches!(holon.place, Place::ProbeUnderOther | Place::ProbeAtTop);
    let edited = Fields {
        place: base.place,
        ..holon.clone()
    } != base;
    let mut changed = BTreeSet::new();
    if edited || moved_probe {
        changed.insert("probe");
    }
    if holon.place == Place::OtherUnderProbe {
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
    let live: BTreeSet<_> = all
        .filter(|b| !gone.contains(b) || stays.contains(b))
        .collect();
    let is_back = !live.is_disjoint(&gone);
    (live, is_back)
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
    /// The deletes that did not count, each with its notice.
    stayed: Cell<usize>,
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
            stayed: Cell::new(0),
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
            .filter(|c| {
                ["-", ".", "\u{201d}"]
                    .iter()
                    .any(|end| c.contains(&format!("{page}{end}")))
            })
            .collect()
    }

    /// The texts of the kept copies of the page.
    fn conflict_copies(&self, case: usize) -> Vec<String> {
        let copies = kept_copies::copies(&self.env).into_iter();
        copies
            .filter(|copy| is_copy_of(copy, case))
            .map(|copy| copy.text)
            .collect()
    }

    /// Reads each notice as the user does: one names only the first few of its
    /// kind, and the next ones come when it is closed.
    async fn read_all(&self) -> Told {
        let mut notices: Vec<FileSyncNotice> = Vec::new();
        loop {
            let mut open = Vec::new();
            for condition in self.notices() {
                let ConditionKind::FileSync(notice) = condition.reason else {
                    continue;
                };
                if let Some(question) = &notice.question
                    && question.choices.contains(&FileSyncChoice::Close)
                {
                    open.push((condition.subject, question.saw.clone()));
                }
                if !notices.contains(&notice) {
                    notices.push(notice);
                }
            }
            if open.is_empty() {
                break;
            }
            for (subject, saw) in open {
                self.close_notice(subject, saw).await;
            }
        }
        let mut copies = kept_copies::copies(&self.env);
        for copy in &mut copies {
            let says = |notice| kept_copies::says_kept(notice, &copy.name);
            copy.told = notices.iter().any(says);
        }
        Told { notices, copies }
    }

    async fn close_notice(&self, subject: String, saw: String) {
        let params = [("subject", subject), ("saw", saw.clone())];
        let params = params.map(|(k, v)| (k.to_string(), Value::String(v)));
        self.env
            .execute_operation("writeback", "close_notice", HashMap::from(params))
            .await
            .unwrap_or_else(|e| panic!("close {saw}: {e:#}"));
        polling::wait_until("the notice is closed", Duration::from_secs(20), || async {
            let stands = self.notices().iter().any(|c| match &c.reason {
                ConditionKind::FileSync(notice) => {
                    notice.question.as_ref().is_some_and(|q| q.saw == saw)
                }
                _ => false,
            });
            match stands {
                true => polling::Probe::NotYet(saw.clone()),
                false => polling::Probe::Reached(()),
            }
        })
        .await
        .unwrap_or_else(|hung| panic!("{hung}"));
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
        for (at, case) in &numbered {
            // The disk refuses Holon's write until the editor has saved, so the
            // change stays off disk for as long as the case needs it.
            self.env.org_fs.arm_write_failure(&self.path(*at));
            self.change_in_holon(*at, case).await;
        }
        if boot == Boot::RunsAhead {
            self.assert_table_lacks_the_changes(&numbered).await;
        } else {
            self.wait_for_holon(&numbered).await;
        }
        if boot == Boot::Restarts {
            let told = match self.env.stop_app().await {
                Ok(()) => String::new(),
                Err(e) => format!("{e:#}"),
            };
            for (at, case) in numbered.iter().filter(|(_, case)| case.holon_changes()) {
                let refused = format!("{}.org (the disk of the test refuses the write)", page(*at));
                assert!(told.contains(&refused), "{refused} {case:?}: {told}");
            }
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
        if boot == Boot::Restarts {
            self.env.start_app(true).await.expect("restart");
        }
        if held.is_some() {
            self.taken_in_by_the_file_sync().await;
            self.assert_table_lacks_the_changes(&numbered).await;
        }
        drop(held);
        self.saved().await;
        let (mut wrong, mut red) = (Vec::new(), BTreeSet::new());
        let told = self.read_all().await;
        for (at, case) in &numbered {
            if let Err(e) = self.check(*at, case, boot, &told).await {
                red.insert(*at);
                wrong.push(format!(
                    "RED [{}] loro={} {boot:?} case {at} {case:?}:\n{e}",
                    class(case),
                    self.loro
                ));
            }
        }
        if !wrong.is_empty() {
            let notices = told.notices.iter().map(|n| format!("NOTICE {n:?}"));
            wrong.extend(notices);
            wrong.extend(told.copies.iter().map(|c| format!("KEPT {c:?}")));
        }
        // The later steps judge the cases that are right until here.
        let numbered: Vec<_> = (numbered.into_iter())
            .filter(|(at, _)| !red.contains(at))
            .collect();

        if boot == Boot::StartsAgain {
            let before = self.at_rest(&numbered).await;
            self.env.stop_app().await.expect("stop_app");
            self.env.start_app(true).await.expect("start again");
            self.env.settle().await;
            let after = self.at_rest(&numbered).await;
            if after != before {
                wrong.push(format!(
                    "RED [restart at rest] loro={}: it changed {before:#?} into {after:#?}",
                    self.loro
                ));
            }
        }

        let copies = self.all_conflict_copies(&numbered);
        let mut next = Vec::new();
        for (at, case) in &numbered {
            next.push(self.next_save(*at, case).await);
        }
        self.saved().await;
        for ((at, case), next) in numbered.iter().zip(next) {
            if let Err(e) = self.check_next(*at, next).await {
                wrong.push(format!(
                    "RED [next save, {}] loro={} {boot:?} case {at} {case:?}:\n{e}",
                    class(case),
                    self.loro
                ));
            }
        }
        let after = self.all_conflict_copies(&numbered);
        if after != copies {
            wrong.push(format!(
                "RED [needless copy] loro={}: a save that nothing contradicts left a conflict copy: {after:?}, \
                 before it {copies:?}",
                self.loro
            ));
        }
        let blocked: Vec<_> = kept_copies::file_sync_notices(&self.env)
            .into_iter()
            .filter(|notice| {
                use FileSyncKind::*;
                [CannotRead, Refused, WriteWaits].contains(&notice.kind)
            })
            .collect();
        if !blocked.is_empty() {
            wrong.push(format!(
                "RED [file not in step] loro={} {boot:?} at the end: {blocked:#?}",
                self.loro
            ));
        }
        match wrong.is_empty() {
            true => Ok(()),
            false => Err(wrong.join("\n")),
        }
    }

    /// The probe's row, the file and the conflict copies of each page.
    async fn at_rest(&self, cases: &[(usize, &Case)]) -> Vec<(String, String, Vec<String>)> {
        let mut pages = Vec::new();
        for (at, _) in cases {
            pages.push((
                format!("{:?}", self.row(*at, "probe").await),
                self.disk(&self.path(*at)).await,
                self.conflict_copies(*at),
            ));
        }
        pages
    }

    fn all_conflict_copies(&self, cases: &[(usize, &Case)]) -> Vec<Vec<String>> {
        let pages = cases.iter();
        pages.map(|(at, _)| self.conflict_copies(*at)).collect()
    }

    /// Until the file sync has taken in each save. Not [`Self::saved`], and not
    /// at rest: both wait for the projector too, which the caller holds.
    async fn taken_in_by_the_file_sync(&self) {
        let limit = Duration::from_secs(60);
        let saves = self.env.org_fs.last_change_seq();
        let injector = self.env.injector().expect("injector");
        let sync = injector.resolve_async::<FileSyncStarted>().await;
        let mut state = sync.handle.state();
        tokio::time::timeout(limit, state.wait_for(|s| s.file_changes_heard >= saves))
            .await
            .unwrap_or_else(|_| panic!("RIG: the file sync did not hear of save {saves}"))
            .expect("the file sync runs");
        tokio::time::timeout(limit, sync.handle.wait_for(|s| s.no_more_comes()))
            .await
            .expect("RIG: the file sync takes in no save while the projector is held")
            .expect("the file sync runs");
    }

    async fn assert_table_lacks_the_changes(&self, cases: &[(usize, &Case)]) {
        let base = Fields::default();
        for (at, case) in cases {
            let row = self.row(*at, "probe").await.expect("the probe's row");
            assert!(
                row.content == content(*at, &base.text)
                    && !row.bold
                    && row.task.as_deref() == base.task
                    && row.owner.as_deref() == base.owner
                    && row.parent == parents(*at, base.place).0,
                "RIG: case {at} {case:?}: the table has a change before its time: {row:?}"
            );
        }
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

    async fn check(&self, at: usize, case: &Case, boot: Boot, told: &Told) -> Result<(), String> {
        let kinds = told.kinds(at);
        let saved = render_outside(at, &case.outside);
        // A start cannot know whether the user put the old text back, so it
        // owes a copy.
        let owes_copy = boot == Boot::Restarts && case.goes_back();
        let (spare, copies): (Vec<_>, Vec<_>) = (told.copies(at).into_iter())
            .partition(|copy| !owes_copy && told.is_spare(copy, boot, &saved));
        if spare.len() > 1 {
            return Err(format!("more than one spare copy: {spare:?}"));
        }
        let file = match &case.outside {
            Outside::Deletes(deleted) => {
                let (mut live, mut is_back) = kept_after_delete(case, *deleted);
                // A save that crosses a write of Holon deletes nothing: each
                // line that it lacks stays, and the notice says so.
                if kinds == BTreeSet::from([FileSyncKind::LinesStay.name()]) {
                    let mut all = BTreeSet::from(["parent", "near", "probe", "other"]);
                    if case.beside == Beside::DeletesNear {
                        all.remove("near");
                    }
                    let mut in_store = BTreeSet::new();
                    for block in &all {
                        if self.row(at, block).await.is_some() {
                            in_store.insert(*block);
                        }
                    }
                    if in_store == all && !all.is_subset(&live) {
                        self.stayed.set(self.stayed.get() + 1);
                        eprintln!("LINES STAY loro={} {boot:?} case {at} {case:?}", self.loro);
                        live.extend(all);
                        is_back = true;
                    }
                }
                for block in BLOCKS {
                    let holds = self.row(at, block).await.is_some();
                    if holds != live.contains(block) {
                        return Err(format!("{block}: in the store {holds}, want {live:?} live"));
                    }
                }
                let told = TELLS_OF_A_LINE_BACK.map(|kind| BTreeSet::from([kind.name()]));
                let right = match is_back {
                    true => told.contains(&kinds),
                    false => kinds.is_empty(),
                };
                if !right || !copies.is_empty() {
                    return Err(format!(
                        "a deleted line is back: {is_back}, notices {kinds:?}, copies {copies:?}"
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

        let overruled = FileSyncKind::Overruled.name();
        let want_kinds = BTreeSet::from_iter(match want.place {
            PlaceTold::Never => None,
            PlaceTold::Overruled => Some(overruled),
            PlaceTold::MayBe => kinds.get(overruled).copied(),
        });
        if kinds != want_kinds {
            return Err(format!("notices: want {want_kinds:?}, found {kinds:?}"));
        }
        let want_copies = match want.place {
            PlaceTold::MayBe if want.copied.is_empty() => copies.len().min(1),
            _ => usize::from(owes_copy || !want.copied.is_empty()),
        };
        if copies.len() != want_copies || copies.iter().any(|c| !c.told || c.text != saved) {
            return Err(format!(
                "{want_copies} told copies of the save for {:?}, found {copies:?}",
                want.copied
            ));
        }
        let saved_nothing = boot == Boot::Restarts && *file == Fields::default();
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
            // An emptied file is a question to the user, so one line stays.
            let first = disk.find("\n* ").expect("a block of the page") + 1;
            let last = disk.find("* Last\n").expect("no side deletes Last");
            let end = disk[last..]
                .find("\n*")
                .map_or(disk.len(), |i| last + i + 1);
            self.save(at, &format!("{}{}", &disk[..first], &disk[last..end]))
                .await;
            return Next::OnlyLast;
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
            Next::OnlyLast => {
                for block in BLOCKS {
                    let row = self.row(at, block).await;
                    if row.is_some() != (block == "last") {
                        return Err(format!("only Last is in the file, {block}: {row:?}"));
                    }
                }
                self.check_disk(at, &BTreeSet::from(["last"])).await?;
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
    OnlyLast,
    Headline(String),
}

/// What one side types: behind a space, and at the end of the first body word.
struct Typed {
    words: [&'static str; 2],
    ends: [&'static str; 2],
}

const OF_HOLON: Typed = Typed {
    words: [" one", " two"],
    ends: ["-one", "-two"],
};

const OF_FILE: Typed = Typed {
    words: [" three", " four"],
    ends: ["-three", "-four"],
};

/// `bold`: draw an edit of the formatting.
fn fields(bold: bool, typed: Typed) -> impl Strategy<Value = Fields> {
    let spot = |[a, b]: [&'static str; 2]| prop_oneof![3 => Just(""), 1 => Just(a), 1 => Just(b)];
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
            spot(typed.words),
            spot(typed.ends),
            spot(typed.words),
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
        4 => fields(true, OF_FILE).prop_map(Outside::Fields),
        1 => fields(true, OF_HOLON).prop_map(Outside::Fields),
        1 => Just(Outside::Deletes(Deleted::Probe)),
        1 => Just(Outside::Deletes(Deleted::Parent)),
    ];
    let holon = prop_oneof![1 => Just(Fields::default()), 4 => fields(loro, OF_HOLON)];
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
        edits(place(Place::ProbeAfterOther), place(Place::ProbeUnderOther)),
        edits(place(Place::ProbeAfterOther), place(Place::ProbeAtTop)),
        edits(place(Place::ProbeAfterOther), place(Place::OtherUnderProbe)),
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
        edits(first("-inapp"), headline(" outside")),
        edits(headline(" inapp"), first("-outside")),
        edits(first("-one"), headline(" one")),
        edits(first("-inapp"), first("-outside")),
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
    // The editor saves the text that the file already has.
    cases.extend([
        Case {
            adds_child: true,
            beside: Beside::DeletesNear,
            ..edits(
                Fields {
                    tags: BTreeSet::new(),
                    ..body(" one")
                },
                base(),
            )
        },
        edits(body(" one"), base()),
        edits(owner(None), base()),
        edits(place(Place::ProbeAtTop), base()),
        Case {
            beside: Beside::DeletesNear,
            ..edits(base(), base())
        },
        Case {
            adds_child: true,
            ..edits(base(), base())
        },
    ]);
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

/// The file adds a word to the headline, and Holon changed the first word of
/// the body, which is the next word of the text.
fn before_holons_word(case: &Case) -> bool {
    let holon = &case.holon.text;
    matches!(&case.outside, Outside::Fields(Fields { text: file, .. })
        if !holon.first.is_empty()
            && file.first.is_empty()
            && !file.headline.is_empty()
            && file.headline != holon.headline
            && !(holon.bold || file.bold))
}

/// For the count of the drawn cases and of the reds.
fn class(case: &Case) -> &'static str {
    let Outside::Fields(file) = &case.outside else {
        return "deleted outside";
    };
    let [holon, file] = [&case.holon, file].map(|side| side.text.typed());
    let number = |word: &str| word.trim_start_matches([' ', '-']).to_string();
    let words = |side: [&str; 3]| -> BTreeSet<String> {
        (side.into_iter().filter(|w| !w.is_empty()).map(number)).collect()
    };
    let (holon, file) = (words(holon), words(file));
    if before_holons_word(case) {
        "a word of the file before a changed word of Holon"
    } else if matches!(&case.outside, Outside::Fields(f) if change_one_word(&case.holon.text, &f.text))
    {
        "both change one word"
    } else if holon.is_empty() || file.is_empty() {
        "words of one side or none"
    } else if holon.is_disjoint(&file) {
        "different words"
    } else {
        "the same word on both sides"
    }
}

/// The parts of the restart examples, one test each: a stop with refused files
/// waits its whole settle budget, and one test has no time for all of them.
const RESTART_PARTS: usize = 4;

/// Runs part `part` of `parts` of the static examples, then the drawn ones.
fn keeps_both(loro: bool, boot: Boot, part: usize, parts: usize) {
    let mut builder = tokio::runtime::Builder::new_multi_thread();
    builder.worker_threads(2).enable_all();
    attach_scope_to_runtime(&mut builder, begin_test_scope());
    let rt = Arc::new(builder.build().expect("build runtime"));
    let mut vault = rt.block_on(Vault::boot(rt.clone(), loro));
    // SqlOnly keeps no record of a delete: after a restart the file brings a
    // block back that the store does not hold.
    let delete_is_known = loro || boot != Boot::Restarts;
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
    let mut wrong = Vec::new();
    for examples in all.skip(part).step_by(parts) {
        wrong.extend(rt.block_on(vault.run(examples, boot)).err());
    }
    let (batches, size) = match boot {
        Boot::Runs | Boot::RunsAhead => (4, 10),
        Boot::StartsAgain => (2, 10),
        Boot::Restarts => (1, 6),
    };
    let batch = proptest::collection::vec(case(loro), size).prop_map(known);
    let mut runner = TestRunner::default();
    let mut drawn: BTreeMap<&str, usize> = BTreeMap::new();
    // Each batch runs, also after a red one, and nothing shrinks: a red case
    // prints itself whole.
    for _ in 0..batches {
        let cases = batch.new_tree(&mut runner).expect("draw").current();
        for case in &cases {
            *drawn.entry(class(case)).or_default() += 1;
        }
        if let Err(e) = rt.block_on(vault.run(&cases, boot)) {
            eprintln!("DRAWN {e}");
            wrong.push(format!("DRAWN {e}"));
        }
    }
    let count: usize = drawn.values().sum();
    let stayed = vault.stayed.get();
    eprintln!(
        "loro={loro} {boot:?} part {part}: {count} drawn cases {drawn:?}, {stayed} lines stay"
    );
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
    assert!(
        stayed <= (count / 10).max(1),
        "{stayed} deletes did not count, {count} drawn cases"
    );
    rt.block_on(vault.env.stop_app()).expect("stop_app");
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
        let told_by = TELLS_OF_A_LINE_BACK.into_iter();
        if told_by.filter(|kind| vault.tells_of(home, *kind)).count() != 1 {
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
/// `c`, and the user saves `home` before that is written. The saved text has
/// `a` below `d` still, and each of them must end in one place.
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
    /// The save changes `a` at its old place.
    ChildEditedOutside,
    /// Holon changes `a` after the move.
    ChildEditedInHolon,
}

impl MovedOutOfACopy {
    const ALL: [Self; 8] = [
        Self::LineAdded,
        Self::LineDeleted,
        Self::ManyLinesWait,
        Self::LineBelowTheChild,
        Self::TwoCopies,
        Self::ChildDeleted,
        Self::ChildEditedOutside,
        Self::ChildEditedInHolon,
    ];

    /// The text of `a` at the end.
    fn text_of_a(self, home: usize) -> String {
        let typed = match self {
            Self::ChildEditedOutside => " outside",
            Self::ChildEditedInHolon => " in holon",
            _ => "",
        };
        format!("{}-a{typed}", page(home))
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
            Self::ChildEditedOutside => Some(format!("{}-a outside\n", page(home))),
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
    /// Waits for one second without a write. What was written in the last
    /// second when there is none for 8 s. A failed write waits for its next
    /// try, and `settle` does not wait for that: so first until no notice says
    /// that a write waits.
    async fn rest(&self) -> Vec<String> {
        let deadline = std::time::Instant::now() + Duration::from_secs(60);
        loop {
            let waiting: Vec<_> = kept_copies::file_sync_notices(&self.env)
                .into_iter()
                .filter(|notice| notice.kind == FileSyncKind::WriteWaits)
                .collect();
            if waiting.is_empty() {
                break;
            }
            if std::time::Instant::now() >= deadline {
                return vec![format!("a write waits for more than 60 s: {waiting:?}")];
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        let deadline = std::time::Instant::now() + Duration::from_secs(8);
        loop {
            let settled = tokio::time::timeout_at(deadline.into(), self.env.settle()).await;
            let old = self.env.org_fs.write_targets().len();
            tokio::time::sleep(Duration::from_secs(1)).await;
            let writes = self.env.org_fs.write_targets().split_off(old);
            let write = |t: &PathBuf| format!("write of {}", t.display());
            let mut late: Vec<String> = writes.iter().map(write).collect();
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
            MovedOutOfACopy::ChildEditedInHolon => {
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
            MovedOutOfACopy::ChildEditedOutside => {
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

    /// Each line is once in the files: `a` below `c`, `d` on the other page. A
    /// line of Holon is in the store and in the file. What the user typed is in
    /// the file.
    async fn check_moved_out(
        &self,
        case: MovedOutOfACopy,
        home: usize,
        away: usize,
        later: &[&str],
        outside: Option<&str>,
    ) -> Vec<String> {
        let mut wrong = Vec::new();
        let disk = self.disk(&self.path(home)).await;
        let other = self.disk(&self.path(away)).await;
        let mut ids: Vec<&str> = disk.lines().chain(other.lines()).collect();
        ids.retain(|l| l.starts_with(":ID: "));
        ids.sort();
        if ids.windows(2).any(|pair| pair[0] == pair[1]) {
            wrong.push("a line is there twice".to_string());
        }
        let name = |line: &str| format!("{}-{line}", page(home));
        let holds = |text: &str, line: &str| text.contains(&format!(":ID: {}\n", name(line)));
        let mut went = vec!["d"];
        let mut below_c = vec![("a", case.text_of_a(home))];
        if case == MovedOutOfACopy::TwoCopies {
            went.push("y");
            below_c.push(("b", name("b")));
        }
        if case == MovedOutOfACopy::ChildDeleted {
            below_c.clear();
            if self.row(home, "a").await.is_some() || holds(&disk, "a") {
                wrong.push("Holon deleted `a`, and it is there".to_string());
            }
        }
        for line in went {
            if holds(&disk, line) || !holds(&other, line) {
                wrong.push(format!("`{line}` is not on the page where Holon moved it"));
            }
        }
        let after_c = &disk[section(&disk, &name("c")).end..];
        let of_c = &after_c[..after_c.find("\n* ").unwrap_or(after_c.len())];
        for (line, text) in below_c {
            let stored = self.row(home, line).await.map(|row| row.content);
            if stored.as_ref() != Some(&text) || !of_c.contains(&format!("** {text}\n")) {
                wrong.push(format!("`{line}` is not below `c` as {text:?}: {stored:?}"));
            }
        }
        let mut lines = case.added();
        lines.extend(later.iter().map(|line| line.to_string()));
        lines.extend(["b", "c", "z"].map(str::to_string));
        for line in &lines {
            let stored = self.row(home, line).await.is_some();
            let on_disk = holds(&disk, line);
            if !stored || !on_disk {
                wrong.push(format!("{line}: in the store {stored}, on disk {on_disk}"));
            }
        }
        if let Some(text) = outside {
            let z = self.row(home, "z").await.expect("the line z").content;
            if z != format!("{}-z {text}", page(home)) {
                wrong.push(format!("the store has {z:?} for `z`, not the saved text"));
            }
        }
        if let Some(typed) = case.typed(home)
            && !disk.contains(&typed)
        {
            wrong.push(format!("{typed:?} is not in the file"));
        }
        let is_back = case == MovedOutOfACopy::LineDeleted;
        let told_by = TELLS_OF_A_LINE_BACK.into_iter();
        let told_by = told_by.filter(|kind| self.tells_of(home, *kind)).count();
        if told_by != usize::from(is_back) {
            wrong.push(format!(
                "a deleted line is back: {is_back}, the notice differs"
            ));
        }
        if !wrong.is_empty() {
            let notices = kept_copies::file_sync_notices(&self.env);
            wrong.push(format!("notices {notices:?}\n{disk}\n{other}"));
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
                "a restart" => {
                    if let Err(e) = vault.env.stop_app().await {
                        note(format!("{step}: no clean stop: {e:#}"));
                        return;
                    }
                    vault.env.start_app(true).await.expect("restart");
                }
                _ => {}
            }
            let late = vault.rest().await;
            if !late.is_empty() {
                note(format!("after {step}, at rest: {late:?}"));
            }
            for &(case, home, away) in &cases {
                for e in vault
                    .check_moved_out(case, home, away, &later, outside)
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
    // More than the 128 messages after which Tokio makes a task yield.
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

        let old_writes = vault.env.org_fs.write_targets().len();
        let tag = [
            ("id", Value::String(id(0, "big"))),
            ("tag", Value::String("Page".into())),
        ];
        vault.op("add_tag", &tag).await;
        vault.env.settle().await;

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
    /// PLACES1987: a line that moved stands directly below the line that is
    /// above it in the file, and a page stays where it is among the others.
    want: &'static str,
}

const SAVED_AROUND_PAGES: [SavedAroundPages; 6] = [
    SavedAroundPages {
        seed: &["a", "b", "c", "d"],
        pages: &["b"],
        save: &["c", "a", "d"],
        changed: None,
        want: "b c a d",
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
        want: "b c a d g",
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
        // Where a page stands is asked by [`PLACED_BESIDE_PAGES`].
        let is_line = |name: &&str| !case.pages.contains(name);
        let order = self.order(at).await;
        let order: Vec<&str> = order.split(' ').filter(is_line).collect();
        let want: Vec<&str> = case.save.iter().copied().filter(is_line).collect();
        assert_eq!(order, want, "{case:?}");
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
        let told = self.tells_of(at, FileSyncKind::PutBack);
        if !stored && !on_disk && !told {
            return vec![];
        }
        vec![format!(
            "{case:?}: in the store {stored}, on disk {on_disk}, a notice that it is back {told}"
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
    // A line is behind the page, so the page stays before that line.
    PlacedBesidePages {
        seed: &["a", "b", "d"],
        save: &["a", "x", "d"],
        want: "a x b d",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "b", "d"],
        save: &["a", "x", "d"],
        x: X::SourceFirst,
        want: "a x b d",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "b", "d"],
        save: &["a", "x", "d"],
        x: X::TargetFirst,
        want: "a x b d",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "b", "c"],
        want: "a x b",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["b", "a"],
        save: &["x", "a"],
        want: "x b a",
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
        want: "c a b",
        ..LAST
    },
    PlacedBesidePages {
        seed: &["a", "c", "d", "b"],
        save: &["c", "d", "a"],
        want: "c d a b",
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

    /// Whether a current notice of `kind` names the page of `case`.
    fn tells_of(&self, case: usize, kind: FileSyncKind) -> bool {
        let notices = kept_copies::file_sync_notices(&self.env);
        notices
            .iter()
            .any(|n| n.kind == kind && names_page(n, case))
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
            let told = vault.tells_of(at, FileSyncKind::Overruled);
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
