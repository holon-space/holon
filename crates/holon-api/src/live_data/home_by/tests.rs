use std::cell::Cell;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::sync::Arc;
use std::sync::Mutex;
use std::task::Context;
use std::task::Poll;

use futures::stream::StreamExt as _;
use futures_signals::signal_map::MapDiff;
use proptest::prelude::*;

use super::*;

/// Synthetic feed value. Deliberately carries NOTHING structural: parent,
/// page-ness and order live in the authority, which is exactly the
/// combinator's view of a domain `Block` (whose `sort_key` is absent by
/// ADR 0005 and whose feed copy lags).
#[derive(Debug, Clone, PartialEq, Eq)]
struct Item {
    content: u8,
    stated: Stated,
}

/// A value of a top block that is no page.
fn arc(content: u8) -> Arc<Item> {
    Arc::new(Item {
        content,
        stated: Stated {
            parent: None,
            is_page: false,
        },
    })
}

fn stated(item: &Item) -> Stated {
    item.stated.clone()
}

const ROOT: &str = "p0";

// ---- reference authority --------------------------------------------

/// The authoritative tree the combinator reads. `live` is the feed's
/// membership, kept separate because the authority legitimately knows
/// about blocks the feed has not delivered.
#[derive(Debug, Clone)]
struct Tree {
    parent: BTreeMap<String, Option<String>>,
    is_page: BTreeSet<String>,
    order: BTreeMap<Option<String>, Vec<String>>,
    live: BTreeSet<String>,
}

impl Tree {
    fn new() -> Self {
        let mut t = Tree {
            parent: BTreeMap::new(),
            is_page: BTreeSet::new(),
            order: BTreeMap::new(),
            live: BTreeSet::new(),
        };
        t.parent.insert(ROOT.into(), None);
        t.is_page.insert(ROOT.into());
        t.order.insert(None, vec![ROOT.into()]);
        t.live.insert(ROOT.into());
        t
    }

    /// The value that the feed delivers for `id` as it is now.
    fn value(&self, id: &str, content: u8) -> Arc<Item> {
        Arc::new(Item {
            content,
            stated: Stated {
                parent: self.parent[id].clone(),
                is_page: self.is_page.contains(id),
            },
        })
    }

    /// This tree with the rows of `ids` alone: a sibling list still names a
    /// child whose parent has no row.
    fn with_rows(&self, ids: &[String]) -> Self {
        let mut tree = self.clone();
        tree.parent.retain(|id, _| ids.contains(id));
        tree.is_page.retain(|id| ids.contains(id));
        for siblings in tree.order.values_mut() {
            siblings.retain(|id| ids.contains(id));
        }
        tree
    }

    fn exists(&self, id: &str) -> bool {
        self.parent.contains_key(id)
    }

    fn resolve_doc(&self, id: &str) -> String {
        let mut cur = id.to_string();
        for _ in 0..64 {
            if self.is_page.contains(&cur) {
                return cur;
            }
            match self.parent.get(&cur).and_then(|p| p.clone()) {
                Some(p) => cur = p,
                None => break,
            }
        }
        NO_DOCUMENT.into()
    }

    fn prev_of(&self, id: &str) -> Option<String> {
        let parent = self.parent.get(id)?.clone();
        let sibs = self.order.get(&parent)?;
        let pos = sibs.iter().position(|s| s == id)?;
        if pos == 0 {
            None
        } else {
            Some(sibs[pos - 1].clone())
        }
    }

    fn descendants(&self, id: &str) -> Vec<String> {
        let mut out = Vec::new();
        let mut stack: Vec<String> = self
            .order
            .get(&Some(id.to_string()))
            .cloned()
            .unwrap_or_default();
        while let Some(n) = stack.pop() {
            stack.extend(
                self.order
                    .get(&Some(n.clone()))
                    .cloned()
                    .unwrap_or_default(),
            );
            out.push(n);
        }
        out
    }

    /// Whether `first` stands before `second` in their group; `None` when they
    /// are not in one group.
    fn siblings_in_order(&self, first: &str, second: &str) -> Option<bool> {
        self.order.values().find_map(|group| {
            let at = |id| group.iter().position(|member| member == id);
            Some(at(first)? < at(second)?)
        })
    }

    fn is_descendant_of(&self, id: &str, ancestor: &str) -> bool {
        let mut cur = id.to_string();
        for _ in 0..64 {
            match self.parent.get(&cur).and_then(|p| p.clone()) {
                Some(p) if p == ancestor => return true,
                Some(p) => cur = p,
                None => return false,
            }
        }
        false
    }

    fn detach(&mut self, id: &str) {
        let parent = self.parent.get(id).and_then(|p| p.clone());
        if let Some(sibs) = self.order.get_mut(&parent) {
            sibs.retain(|s| s != id);
        }
    }

    /// Insert `id` under `parent` immediately after `after` (or first).
    fn attach(&mut self, id: &str, parent: Option<String>, after: Option<String>) {
        let sibs = self.order.entry(parent.clone()).or_default();
        let at = match after.and_then(|a| sibs.iter().position(|s| *s == a)) {
            Some(p) => p + 1,
            None => 0,
        };
        sibs.insert(at, id.to_string());
        self.parent.insert(id.to_string(), parent);
    }

    /// Global pre-order over the whole tree, which is the order a document
    /// render walks.
    fn preorder(&self) -> Vec<String> {
        fn walk(t: &Tree, parent: Option<String>, out: &mut Vec<String>) {
            for c in t.order.get(&parent).cloned().unwrap_or_default() {
                out.push(c.clone());
                walk(t, Some(c), out);
            }
        }
        let mut out = Vec::new();
        walk(self, None, &mut out);
        out
    }

    /// `(document, live block) -> the live block of the same document before it
    /// in its sibling group`: every group is one chain in the tree's order.
    fn naive_chains(&self) -> BTreeMap<(String, String), Option<String>> {
        let mut out = BTreeMap::new();
        for siblings in self.order.values() {
            let mut last: BTreeMap<String, String> = BTreeMap::new();
            for id in siblings.iter().filter(|id| self.live.contains(*id)) {
                let doc = self.resolve_doc(id);
                let prev = last.insert(doc.clone(), id.clone());
                out.insert((doc, id.clone()), prev);
            }
        }
        out
    }

    /// `document -> live blocks in document order`. The reference the
    /// combinator's emitted stream must fold to.
    fn naive_recompute(&self) -> BTreeMap<String, Vec<String>> {
        let mut out: BTreeMap<String, Vec<String>> = BTreeMap::new();
        for id in self.preorder() {
            if !self.live.contains(&id) {
                continue;
            }
            let doc = self.resolve_doc(&id);
            // Children-only convention: a page is not a member of the list
            // its own document exposes, matching `get_blocks`/`doc_blocks`.
            if doc == id {
                continue;
            }
            out.entry(doc).or_default().push(id);
        }
        if let Some(blocks) = out.get_mut(NO_DOCUMENT) {
            blocks.sort();
        }
        out
    }
}

#[derive(Default)]
struct Calls {
    locate: std::sync::atomic::AtomicU64,
    children: std::sync::atomic::AtomicU64,
    subtree: std::sync::atomic::AtomicU64,
    batch: std::sync::atomic::AtomicU64,
}

impl Calls {
    fn bump(c: &std::sync::atomic::AtomicU64) {
        c.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
    fn get(c: &std::sync::atomic::AtomicU64) -> u64 {
        c.load(std::sync::atomic::Ordering::Relaxed)
    }
}

struct TestAuthority {
    tree: Arc<Mutex<Tree>>,
    calls: Arc<Calls>,
}

impl TestAuthority {
    fn new(tree: Arc<Mutex<Tree>>) -> Self {
        Self {
            tree,
            calls: Arc::new(Calls::default()),
        }
    }
}

#[async_trait]
impl HomeAuthority<String> for TestAuthority {
    type Memo = ();

    async fn locate(&self, id: &str, _: &mut ()) -> Result<Option<Placement<String>>> {
        Calls::bump(&self.calls.locate);
        let t = self.tree.lock().unwrap();
        if !t.exists(id) {
            return Ok(None);
        }
        Ok(Some(Placement {
            doc: t.resolve_doc(id),
            parent: t.parent.get(id).and_then(|p| p.clone()),
        }))
    }

    async fn children_of(&self, parent: &str, _: &mut ()) -> Result<Vec<String>> {
        Calls::bump(&self.calls.children);
        let t = self.tree.lock().unwrap();
        Ok(t.order
            .get(&Some(parent.to_string()))
            .cloned()
            .unwrap_or_default())
    }

    async fn subtree_of(&self, id: &str, _: &mut ()) -> Result<Vec<String>> {
        Calls::bump(&self.calls.subtree);
        let t = self.tree.lock().unwrap();
        Ok(t.descendants(id))
    }

    /// Mirrors the production adapter's amortized shape: one batched pass,
    /// not a point read per id, so the benchmark measures what production
    /// will actually pay.
    async fn locate_batch(
        &self,
        ids: &[String],
        _: &mut (),
    ) -> Result<BTreeMap<String, Placement<String>>> {
        Calls::bump(&self.calls.batch);
        let t = self.tree.lock().unwrap();
        let mut out = BTreeMap::new();
        for id in ids {
            if !t.exists(id) {
                continue;
            }
            out.insert(
                id.clone(),
                Placement {
                    doc: t.resolve_doc(id),
                    parent: t.parent.get(id).and_then(|p| p.clone()),
                },
            );
        }
        Ok(out)
    }
}

/// An authority that a writer changes between two of its reads. Like the
/// production authority, it reads each row and each sibling list once per
/// burst.
struct MovingAuthority {
    tree: Arc<Mutex<Tree>>,
    /// The next burst, written after this many more reads.
    next: Mutex<Option<(u8, Vec<Op>)>>,
    /// That burst once its writes have begun.
    written: Mutex<Option<BegunBurst>>,
    taken_back: Mutex<Option<TakenBack>>,
    subtrees_read: std::sync::atomic::AtomicU64,
}

/// A write that the sibling lists show, and that is taken back before it is in
/// a row.
struct TakenBack {
    /// The sibling lists that are read before the write.
    after: u8,
    /// The sibling lists that show it.
    reads: u8,
    shown: bool,
    ops: Vec<Op>,
}

#[derive(Default)]
struct BurstReads {
    rows: BTreeMap<String, Option<Row>>,
    children: BTreeMap<String, Vec<String>>,
}

#[derive(Clone)]
struct Row {
    parent: Option<String>,
    is_page: bool,
}

impl MovingAuthority {
    fn read(&self) -> std::sync::MutexGuard<'_, Tree> {
        let mut tree = self.tree.lock().unwrap();
        let mut next = self.next.lock().unwrap();
        match next.as_mut() {
            None => {}
            Some((0, ops)) => {
                *self.written.lock().unwrap() = Some(BegunBurst::begin(&mut tree, ops));
                *next = None;
            }
            Some((reads, _)) => *reads -= 1,
        }
        tree
    }

    fn siblings(&self, parent: &str) -> Vec<String> {
        let mut tree = self.read().clone();
        if let Some(write) = self.taken_back.lock().unwrap().as_mut() {
            if write.after > 0 {
                write.after -= 1;
            } else if write.reads > 0 {
                write.reads -= 1;
                write.shown = true;
                for op in &write.ops {
                    to_diff(&mut tree, op);
                }
            }
        }
        let siblings = tree.order.get(&Some(parent.to_string()));
        siblings.cloned().unwrap_or_default()
    }

    fn row(&self, id: &str, memo: &mut BurstReads) -> Option<Row> {
        memo.rows
            .entry(id.into())
            .or_insert_with(|| {
                let tree = self.read();
                Some(Row {
                    parent: tree.parent.get(id)?.clone(),
                    is_page: tree.is_page.contains(id),
                })
            })
            .clone()
    }
}

#[async_trait]
impl HomeAuthority<String> for MovingAuthority {
    type Memo = BurstReads;

    async fn locate(&self, id: &str, memo: &mut BurstReads) -> Result<Option<Placement<String>>> {
        let Some(row) = self.row(id, memo) else {
            return Ok(None);
        };
        // Rows of two moments can name each other as parent.
        let mut page = (id.to_string(), row.clone());
        for _ in 0..BLOCKS.len() {
            if page.1.is_page {
                break;
            }
            let Some(parent) = page.1.parent.clone() else {
                break;
            };
            let row = self.row(&parent, memo).context("a missing ancestor")?;
            page = (parent, row);
        }
        Ok(Some(Placement {
            doc: if page.1.is_page {
                page.0
            } else {
                NO_DOCUMENT.into()
            },
            parent: row.parent,
        }))
    }

    async fn children_of(&self, parent: &str, memo: &mut BurstReads) -> Result<Vec<String>> {
        let read = || self.siblings(parent);
        let children = memo.children.entry(parent.into()).or_insert_with(read);
        Ok(children.clone())
    }

    async fn subtree_of(&self, id: &str, memo: &mut BurstReads) -> Result<Vec<String>> {
        Calls::bump(&self.subtrees_read);
        let mut out = Vec::new();
        let mut seen = BTreeSet::from([id.to_string()]);
        let mut open = vec![id.to_string()];
        while let Some(parent) = open.pop() {
            for child in self.children_of(&parent, memo).await? {
                if seen.insert(child.clone()) {
                    open.push(child.clone());
                    out.push(child);
                }
            }
        }
        Ok(out)
    }
}

/// Drain a stream to quiescence with a no-op waker. The synthetic authority
/// is immediately ready, so a `Pending` means "no more output from the
/// inputs fed so far".
fn drain<X>(s: &mut (impl Stream<Item = X> + Unpin + ?Sized)) -> Vec<X> {
    let waker = futures::task::noop_waker();
    let mut cx = Context::from_waker(&waker);
    let mut out = Vec::new();
    while let Poll::Ready(Some(x)) = s.poll_next_unpin(&mut cx) {
        out.push(x);
    }
    out
}

// ---- folding the emitted stream back into a holder -------------------

type Folded = BTreeMap<String, BTreeMap<String, (Arc<Item>, Option<String>)>>;

fn fold_emitted(folded: &mut Folded, diffs: Vec<Result<HomedDiff<String, Item>>>) {
    for d in diffs {
        match d.expect("no authority error expected in the convergence property") {
            HomedDiff::Upsert {
                doc,
                key,
                prev,
                value,
            } => {
                folded.entry(doc).or_default().insert(key, (value, prev));
            }
            HomedDiff::Remove { doc, key } => {
                if let Some(g) = folded.get_mut(&doc) {
                    g.remove(&key);
                    if g.is_empty() {
                        folded.remove(&doc);
                    }
                }
            }
        }
    }
}

/// Order one sibling group by following its previous-sibling chain.
/// A malformed chain (fork or cycle — what pointer-patching produces)
/// terminates and appends the unreachable members sorted, so the property
/// reports a mismatch instead of hanging.
fn order_group(members: &[String], prev: &BTreeMap<String, Option<String>>) -> Vec<String> {
    let set: BTreeSet<&String> = members.iter().collect();
    let mut succ: BTreeMap<Option<String>, Vec<String>> = BTreeMap::new();
    for m in members {
        let p = prev.get(m).cloned().flatten().filter(|p| set.contains(p));
        succ.entry(p).or_default().push(m.clone());
    }
    let mut out = Vec::new();
    let mut seen: BTreeSet<String> = BTreeSet::new();
    let mut cursor: Option<String> = None;
    while let Some(nexts) = succ.get(&cursor) {
        // A fork means two blocks claim the same predecessor; take the
        // lowest so the result is deterministic, and let the leftovers
        // surface as a mismatch.
        let Some(next) = nexts.iter().min().cloned() else {
            break;
        };
        if !seen.insert(next.clone()) {
            break;
        }
        out.push(next.clone());
        cursor = Some(next);
    }
    let mut leftovers: Vec<String> = members
        .iter()
        .filter(|m| !seen.contains(*m))
        .cloned()
        .collect();
    leftovers.sort();
    out.extend(leftovers);
    out
}

/// Reconstruct `document -> blocks in document order` from the folded
/// holder. Parent comes from the tree, standing in for the domain
/// `Block`'s own parent field that a real consumer holds; only the
/// previous-sibling assignment under test comes from the emitted diffs.
fn reconstruct(folded: &Folded, tree: &Tree) -> BTreeMap<String, Vec<String>> {
    let mut out = BTreeMap::new();
    for (doc, members) in folded {
        let keys: Vec<String> = members.keys().cloned().collect();
        if doc == NO_DOCUMENT {
            out.insert(doc.clone(), keys);
            continue;
        }
        let in_doc: BTreeSet<&String> = keys.iter().collect();
        let prev: BTreeMap<String, Option<String>> = members
            .iter()
            .map(|(k, (_, p))| (k.clone(), p.clone()))
            .collect();

        // Hang each block off its nearest ancestor that is ALSO in this
        // document. Collapsing straight to `None` when the immediate parent
        // is absent (the authority legitimately knows blocks the feed has
        // not delivered) would merge two unrelated sibling groups into one
        // chain, where both heads have `prev == None` and no order exists.
        let mut by_parent: BTreeMap<Option<String>, Vec<String>> = BTreeMap::new();
        for k in &keys {
            let mut p = tree.parent.get(k).and_then(|p| p.clone());
            for _ in 0..64 {
                match p {
                    Some(ref a) if !in_doc.contains(a) => {
                        p = tree.parent.get(a).and_then(|x| x.clone());
                    }
                    _ => break,
                }
            }
            by_parent.entry(p).or_default().push(k.clone());
        }

        fn walk(
            parent: Option<String>,
            by_parent: &BTreeMap<Option<String>, Vec<String>>,
            prev: &BTreeMap<String, Option<String>>,
            out: &mut Vec<String>,
            depth: usize,
        ) {
            if depth > 32 {
                return;
            }
            let Some(members) = by_parent.get(&parent) else {
                return;
            };
            for m in order_group(members, prev) {
                out.push(m.clone());
                walk(Some(m), by_parent, prev, out, depth + 1);
            }
        }
        let mut ordered = Vec::new();
        walk(None, &by_parent, &prev, &mut ordered, 0);
        // Same children-only convention as `naive_recompute`: nest using
        // the root, then drop it from the exposed list.
        ordered.retain(|id| id != doc);
        out.insert(doc.clone(), ordered);
    }
    out
}

// ---- generator -------------------------------------------------------

const BLOCKS: [&str; 5] = ["b1", "b2", "b3", "b4", "b5"];

#[derive(Debug, Clone)]
enum Op {
    /// Create `k` under `parent` after `after` if absent, else a pure
    /// content update (no structural change).
    Set {
        k: u8,
        parent: u8,
        after: u8,
        content: u8,
    },
    /// Move `k` under a different parent.
    Reparent {
        k: u8,
        parent: u8,
        after: u8,
    },
    /// Move `k` among its existing siblings — the case a `parent`/`tags`
    /// comparison cannot see.
    Reorder {
        k: u8,
        after: u8,
    },
    /// Toggle `k`'s page-ness, re-partitioning its whole subtree between
    /// documents while only `k`'s own row changes.
    PageToggle {
        k: u8,
    },
    Remove {
        k: u8,
    },
    Clear,
    Replace {
        keep: Vec<u8>,
    },
}

fn op_strategy() -> impl Strategy<Value = Op> {
    prop_oneof![
        8 => (0u8..5, 0u8..7, 0u8..6, 0u8..4)
            .prop_map(|(k, parent, after, content)| Op::Set { k, parent, after, content }),
        4 => (0u8..5, 0u8..7, 0u8..6).prop_map(|(k, parent, after)| Op::Reparent { k, parent, after }),
        5 => (0u8..5, 0u8..6).prop_map(|(k, after)| Op::Reorder { k, after }),
        4 => (0u8..5).prop_map(|k| Op::PageToggle { k }),
        3 => (0u8..5).prop_map(|k| Op::Remove { k }),
        1 => prop::collection::vec(0u8..5, 0..4).prop_map(|keep| Op::Replace { keep }),
        1 => Just(Op::Clear),
    ]
}

fn bname(k: u8) -> String {
    BLOCKS[(k as usize) % BLOCKS.len()].to_string()
}

/// Candidate anchor: index 0 is the root page, 1..=5 are the blocks.
fn anchor(i: u8) -> String {
    if i == 0 {
        ROOT.to_string()
    } else {
        bname(i - 1)
    }
}

/// Candidate parent: an [`anchor`], or 6 for none.
fn parent_of(i: u8) -> Option<String> {
    (i < 6).then(|| anchor(i))
}

/// Apply an op to the authority and return the feed diff it produces.
///
/// The returned diff names ONLY the directly-changed block. Neighbours
/// whose position shifted and descendants whose document changed emit
/// nothing — that asymmetry is the whole point of the property.
fn to_diff(tree: &mut Tree, op: &Op) -> Option<MapDiff<String, Arc<Item>>> {
    match op {
        Op::Set {
            k,
            parent,
            after,
            content,
        } => {
            let key = bname(*k);
            if tree.exists(&key) {
                // Re-delivering an existing block must not resurrect it
                // above a parent the feed has since dropped — that breaks
                // ancestor-closure just as attaching under a dead parent
                // would. Live parent + the invariant ⇒ the whole chain.
                let parent_live = match tree.parent.get(&key).and_then(|p| p.clone()) {
                    None => true,
                    Some(p) => tree.live.contains(&p),
                };
                if !parent_live {
                    return None;
                }
                tree.live.insert(key.clone());
                let value = tree.value(&key, *content);
                return Some(MapDiff::Update { key, value });
            }
            let p = parent_of(*parent);
            // Ancestor-closure: the feed mirrors every block, so a live
            // block always has live ancestors. Attaching under a parent the
            // feed has not delivered would model a state production cannot
            // reach, and leaves a document whose blocks have no common root
            // to order them against.
            if p.as_ref().is_some_and(|p| !tree.live.contains(p)) {
                return None;
            }
            let a = anchor(*after);
            let a = if tree.exists(&a) && tree.parent.get(&a).and_then(|x| x.clone()) == p {
                Some(a)
            } else {
                None
            };
            tree.attach(&key, p, a);
            tree.live.insert(key.clone());
            let value = tree.value(&key, *content);
            Some(MapDiff::Insert { key, value })
        }
        Op::Reparent { k, parent, after } => {
            let key = bname(*k);
            let p = parent_of(*parent);
            if !tree.exists(&key) || !tree.live.contains(&key) {
                return None;
            }
            // A live parent, no cycles, and no self-parenting.
            if p.as_ref().is_some_and(|p| {
                !tree.live.contains(p) || *p == key || tree.is_descendant_of(p, &key)
            }) {
                return None;
            }
            if tree.parent.get(&key).and_then(|x| x.clone()) == p {
                return None;
            }
            let a = anchor(*after);
            let a = if tree.exists(&a) && tree.parent.get(&a).and_then(|x| x.clone()) == p {
                Some(a)
            } else {
                None
            };
            tree.detach(&key);
            tree.attach(&key, p, a);
            let value = tree.value(&key, 0);
            Some(MapDiff::Update { key, value })
        }
        Op::Reorder { k, after } => {
            let key = bname(*k);
            if !tree.exists(&key) || !tree.live.contains(&key) {
                return None;
            }
            let parent = tree.parent.get(&key).and_then(|x| x.clone());
            let a = anchor(*after);
            if a == key || !tree.exists(&a) {
                return None;
            }
            if tree.parent.get(&a).and_then(|x| x.clone()) != parent {
                return None;
            }
            if tree.prev_of(&key) == Some(a.clone()) {
                return None;
            }
            tree.detach(&key);
            tree.attach(&key, parent, Some(a));
            let value = tree.value(&key, 1);
            Some(MapDiff::Update { key, value })
        }
        Op::PageToggle { k } => {
            let key = bname(*k);
            if !tree.exists(&key) || !tree.live.contains(&key) {
                return None;
            }
            if tree.is_page.contains(&key) {
                tree.is_page.remove(&key);
            } else {
                tree.is_page.insert(key.clone());
            }
            let value = tree.value(&key, 2);
            Some(MapDiff::Update { key, value })
        }
        Op::Remove { k } => {
            let key = bname(*k);
            if !tree.live.contains(&key) || !tree.exists(&key) {
                return None;
            }
            // Only leaves, so the surviving structure stays well-formed.
            if !tree.descendants(&key).is_empty() {
                return None;
            }
            tree.detach(&key);
            tree.parent.remove(&key);
            tree.is_page.remove(&key);
            tree.live.remove(&key);
            Some(MapDiff::Remove { key })
        }
        Op::Clear => {
            tree.live.clear();
            Some(MapDiff::Clear {})
        }
        Op::Replace { keep } => {
            let mut entries: BTreeMap<String, Arc<Item>> = BTreeMap::new();
            tree.live.clear();
            if tree.exists(ROOT) {
                tree.live.insert(ROOT.into());
                entries.insert(ROOT.into(), tree.value(ROOT, 9));
            }
            for k in keep {
                let key = bname(*k);
                if !tree.exists(&key) {
                    continue;
                }
                // Keep the snapshot ancestor-closed, as the real feed is.
                let mut cur = Some(key.clone());
                while let Some(id) = cur {
                    if !tree.live.insert(id.clone()) {
                        break;
                    }
                    entries.insert(id.clone(), tree.value(&id, 3));
                    cur = tree.parent.get(&id).and_then(|p| p.clone());
                }
            }
            Some(MapDiff::Replace {
                entries: entries.into_iter().collect(),
            })
        }
    }
}

/// A burst whose writes have begun: every op before its first removal is in the
/// authority. A row that is deleted while its change is read ends the stream.
struct BegunBurst {
    delivered: BTreeSet<String>,
    diffs: Vec<MapDiff<String, Arc<Item>>>,
    rest: Vec<Op>,
}

impl BegunBurst {
    fn begin(tree: &mut Tree, ops: &[Op]) -> Self {
        let removal = ops.iter().position(|op| matches!(op, Op::Remove { .. }));
        let (first, rest) = ops.split_at(removal.unwrap_or(ops.len()));
        Self {
            delivered: tree.live.clone(),
            diffs: first.iter().filter_map(|op| to_diff(tree, op)).collect(),
            rest: rest.to_vec(),
        }
    }
}

/// The blocks in no document, which are in no file either: no order is promised
/// for them.
const NO_DOCUMENT: &str = "unresolved";

/// Apply every op of one burst to the authority, then return the diffs the feed
/// queues for it. The authority is ahead of the feed: it already shows the last
/// op when the first diff is read. An upsert of a row that the same burst
/// deletes is left out, because the feed restates a row from the authority.
fn burst_diffs(tree: &mut Tree, ops: &[Op]) -> Vec<MapDiff<String, Arc<Item>>> {
    let begun = BegunBurst::begin(tree, ops);
    finish_burst(tree, begun)
}

fn finish_burst(tree: &mut Tree, begun: BegunBurst) -> Vec<MapDiff<String, Arc<Item>>> {
    let BegunBurst {
        mut delivered,
        mut diffs,
        rest,
    } = begun;
    diffs.extend(rest.iter().filter_map(|op| to_diff(tree, op)));
    let mut queued = Vec::new();
    for diff in diffs {
        match diff {
            MapDiff::Insert { key, value } | MapDiff::Update { key, value } => {
                if !tree.exists(&key) {
                    continue;
                }
                queued.push(if delivered.insert(key.clone()) {
                    MapDiff::Insert { key, value }
                } else {
                    MapDiff::Update { key, value }
                });
            }
            MapDiff::Remove { key } => {
                if delivered.remove(&key) {
                    queued.push(MapDiff::Remove { key });
                }
            }
            MapDiff::Replace { mut entries } => {
                entries.retain(|(key, _)| tree.exists(key));
                delivered = entries.iter().map(|(key, _)| key.clone()).collect();
                queued.push(MapDiff::Replace { entries });
            }
            MapDiff::Clear {} => {
                delivered.clear();
                queued.push(MapDiff::Clear {});
            }
        }
    }
    queued
}

// ---- the strawman ----------------------------------------------------

/// The strawman's order derivation: the moved block's own position in its
/// sibling group, tree-relative and read one block at a time. It neither
/// skips siblings owning another document nor touches any neighbour.
async fn naive_prev<A: HomeAuthority<String>>(
    authority: &A,
    id: &str,
    placement: &Placement<String>,
) -> Option<String> {
    let sibs = authority
        .children_of(placement.parent.as_deref()?, &mut A::Memo::default())
        .await
        .unwrap();
    let pos = sibs.iter().position(|s| s == id)?;
    pos.checked_sub(1).map(|i| sibs[i].clone())
}

/// The teeth-proof baseline: today's behaviour lifted to `HomedDiff`.
///
/// It keeps the document accumulator `group_by` already provides — so
/// removals and a block's OWN document change retract correctly — and
/// derives `prev` from the authority on that block's own event. What it
/// does NOT do is the two mechanisms this combinator adds: re-deriving the
/// affected sibling group, and re-homing a subtree when its ancestor's
/// page-ness toggles. Keeping the already-solved retraction behaviour is
/// deliberate: it makes every failure attributable to one of those two new
/// mechanisms rather than to a class `group_by` already closed.
fn home_diffs_strawman<S, T, A>(
    source: S,
    authority: Arc<A>,
) -> impl Stream<Item = Result<HomedDiff<String, T>>>
where
    S: Stream<Item = MapDiff<String, Arc<T>>>,
    T: Send + Sync + 'static,
    A: HomeAuthority<String> + 'static,
{
    struct St<S, T, A> {
        source: S,
        acc: BTreeMap<String, String>,
        pending: VecDeque<Result<HomedDiff<String, T>>>,
        authority: Arc<A>,
    }
    let st = St {
        source: Box::pin(source),
        acc: BTreeMap::new(),
        pending: VecDeque::new(),
        authority,
    };
    futures::stream::unfold(st, |mut st| async move {
        use futures::stream::StreamExt as _;
        loop {
            if let Some(item) = st.pending.pop_front() {
                return Some((item, st));
            }
            let diff = st.source.next().await?;
            match diff {
                MapDiff::Replace { entries } => {
                    for (key, doc) in std::mem::take(&mut st.acc) {
                        st.pending.push_back(Ok(HomedDiff::Remove { doc, key }));
                    }
                    for (key, value) in entries {
                        let p = st
                            .authority
                            .locate(&key, &mut A::Memo::default())
                            .await
                            .unwrap()
                            .unwrap();
                        let prev = naive_prev(st.authority.as_ref(), &key, &p).await;
                        st.acc.insert(key.clone(), p.doc.clone());
                        st.pending.push_back(Ok(HomedDiff::Upsert {
                            doc: p.doc,
                            key,
                            prev,
                            value,
                        }));
                    }
                }
                MapDiff::Insert { key, value } | MapDiff::Update { key, value } => {
                    let p = st
                        .authority
                        .locate(&key, &mut A::Memo::default())
                        .await
                        .unwrap()
                        .unwrap();
                    let prev = naive_prev(st.authority.as_ref(), &key, &p).await;
                    if let Some(old) = st.acc.get(&key) {
                        if *old != p.doc {
                            st.pending.push_back(Ok(HomedDiff::Remove {
                                doc: old.clone(),
                                key: key.clone(),
                            }));
                        }
                    }
                    st.acc.insert(key.clone(), p.doc.clone());
                    st.pending.push_back(Ok(HomedDiff::Upsert {
                        doc: p.doc,
                        key,
                        prev,
                        value,
                    }));
                }
                MapDiff::Remove { key } => {
                    let doc = st.acc.remove(&key).expect("strawman accumulator desync");
                    st.pending.push_back(Ok(HomedDiff::Remove { doc, key }));
                }
                MapDiff::Clear {} => {
                    for (key, doc) in std::mem::take(&mut st.acc) {
                        st.pending.push_back(Ok(HomedDiff::Remove { doc, key }));
                    }
                }
            }
        }
    })
}

// ---- the property ----------------------------------------------------

/// Which engine a property run drives.
#[derive(Clone, Copy, PartialEq)]
enum Engine {
    Real,
    Strawman,
}

/// The ops of one burst.
#[derive(Debug, Clone)]
struct Burst {
    ops: Vec<Op>,
    written: Written,
}

#[derive(Debug, Clone, Copy)]
enum Written {
    /// After the burst before it is handed over.
    InTurn,
    /// After that many authority reads of the burst before it, so that burst
    /// reads a tree that is ahead of its own diffs.
    Early(u8),
    /// As `Early`, and no event of the burst follows.
    Unsent(u8),
    /// See [`TakenBack`]. With `told`, one event for each block of the burst
    /// follows, which states the block as it was; else no event follows.
    TakenBack { after: u8, reads: u8, told: bool },
}

/// What is left of a write that is taken back: an edit of each block that
/// exists.
fn taken_back(tree: &Tree, ops: &[Op]) -> Vec<Op> {
    let blocks: BTreeSet<u8> = ops
        .iter()
        .filter_map(|op| match op {
            Op::Set { k, .. }
            | Op::Reparent { k, .. }
            | Op::Reorder { k, .. }
            | Op::PageToggle { k } => Some(*k),
            Op::Remove { .. } | Op::Replace { .. } | Op::Clear => None,
        })
        .filter(|k| tree.exists(&bname(*k)))
        .collect();
    let edit = |k| Op::Set {
        k,
        parent: 0,
        after: 0,
        content: 0,
    };
    blocks.into_iter().map(edit).collect()
}

/// Every burst is written after the burst before it is handed over.
fn in_turn(bursts: Vec<Vec<Op>>) -> Vec<Burst> {
    bursts
        .into_iter()
        .map(|ops| Burst {
            ops,
            written: Written::InTurn,
        })
        .collect()
}

/// Run the fold-equality property for one sequence of bursts against one
/// engine.
///
/// After EVERY burst that the authority is not ahead of the folded emitted
/// output must equal a naive recomputation from the authority. This single
/// equality subsumes the three derived-data laws: a missing re-home leaves a
/// block in the old document, a stale neighbour pointer reorders the document,
/// and a torn re-seed blanks one — all surface as a mismatch at the step that
/// caused them.
///
/// Each diff is one delivered batch whose sequence is stored after its diff
/// is queued, as the feed does; an op that changes nothing is a batch with no
/// diff. The real engine must close every burst with exactly one `Through` of
/// its last sequence, after all the burst's diffs.
///
/// A write that is taken back without an event can leave its trace at rest
/// until the next change of the group (#1938). `untold` counts the steps that
/// show it; nothing else may differ at rest.
fn run_convergence(
    bursts: &[Burst],
    engine: Engine,
    untold: &Cell<u32>,
) -> std::result::Result<(), TestCaseError> {
    let tree = Arc::new(Mutex::new(Tree::new()));
    let authority = Arc::new(MovingAuthority {
        tree: tree.clone(),
        next: Mutex::default(),
        written: Mutex::default(),
        taken_back: Mutex::default(),
        subtrees_read: Default::default(),
    });
    let consumed = Arc::new(std::sync::atomic::AtomicU64::new(0));
    let advanced = Arc::new(tokio::sync::Notify::new());
    let mut seq = 0u64;

    let (tx, rx) = futures::channel::mpsc::unbounded::<MapDiff<String, Arc<Item>>>();
    let mut real;
    let mut straw;
    let stream: &mut (dyn Stream<Item = Result<Homed<String, Item>>> + Unpin) = match engine {
        Engine::Real => {
            real = Box::pin(home_diffs_with_progress(
                rx,
                authority.clone(),
                stated,
                Arc::new(HomeByProgress::default()),
                Consumed {
                    seq: consumed.clone(),
                    advanced: advanced.clone(),
                },
            ));
            &mut real
        }
        Engine::Strawman => {
            straw = Box::pin(
                home_diffs_strawman(rx, authority.clone())
                    .map(|d| d.map(|d| Homed::Burst(vec![d]))),
            );
            &mut straw
        }
    };
    let mut deliver = |diff: Option<MapDiff<String, Arc<Item>>>| {
        if let Some(diff) = diff {
            tx.unbounded_send(diff).expect("channel open");
        }
        seq += 1;
        consumed.store(seq, std::sync::atomic::Ordering::SeqCst);
        advanced.notify_waiters();
        seq
    };
    let step_diffs =
        |step: Vec<Result<Homed<String, Item>>>,
         seq: u64|
         -> std::result::Result<Vec<Result<HomedDiff<String, Item>>>, TestCaseError> {
            let mut diffs = Vec::new();
            let mut through = Vec::new();
            let mut handed_over = 0;
            for item in step {
                match item {
                    Ok(Homed::Through(n)) => through.push((diffs.len(), n)),
                    Ok(Homed::Burst(burst)) => {
                        handed_over += 1;
                        diffs.extend(burst.into_iter().map(Ok));
                    }
                    Err(e) => diffs.push(Err(e)),
                }
            }
            if matches!(engine, Engine::Real) {
                prop_assert_eq!(
                    through,
                    vec![(diffs.len(), seq)],
                    "the step must end with one Through of its delivered sequence"
                );
                prop_assert!(
                    handed_over <= 1,
                    "one burst was handed over in {} parts",
                    handed_over
                );
            }
            Ok(diffs)
        };

    // Seed the feed with the root page so every step has a document.
    {
        let mut t = tree.lock().unwrap();
        t.live.insert(ROOT.into());
    }
    let seeded = deliver(Some(MapDiff::Insert {
        key: ROOT.into(),
        value: tree.lock().unwrap().value(ROOT, 0),
    }));
    let mut present = BTreeSet::from([ROOT.to_string()]);
    let mut folded: Folded = BTreeMap::new();
    fold_emitted(&mut folded, step_diffs(drain(stream), seeded)?);
    let mut misled = false;
    // Every tree that the authority showed since the fold was last at rest.
    let mut shown = vec![tree.lock().unwrap().clone()];
    let mut left = BTreeSet::new();

    for (i, Burst { ops, written }) in bursts.iter().enumerate() {
        if matches!(written, Written::TakenBack { told: false, .. }) {
            continue;
        }
        let ops = &match written {
            Written::TakenBack { .. } => taken_back(&tree.lock().unwrap(), ops),
            Written::InTurn | Written::Early(_) | Written::Unsent(_) => ops.clone(),
        };
        let begun = authority.written.lock().unwrap().take();
        let diffs = match begun {
            Some(begun) => finish_burst(&mut tree.lock().unwrap(), begun),
            None => burst_diffs(&mut tree.lock().unwrap(), ops),
        };
        let diffs = match written {
            Written::Unsent(_) => Vec::new(),
            _ => diffs,
        };
        shown.push(tree.lock().unwrap().clone());
        let next = bursts.get(i + 1);
        *authority.next.lock().unwrap() = next.and_then(|next| match next.written {
            Written::Early(reads) | Written::Unsent(reads) => Some((reads, next.ops.clone())),
            Written::InTurn | Written::TakenBack { .. } => None,
        });
        *authority.taken_back.lock().unwrap() = next.and_then(|next| match next.written {
            Written::TakenBack { after, reads, .. } => Some(TakenBack {
                after,
                reads,
                shown: false,
                ops: next.ops.clone(),
            }),
            Written::InTurn | Written::Early(_) | Written::Unsent(_) => None,
        });
        if diffs.is_empty() {
            *authority.taken_back.lock().unwrap() = None;
            let delivered = deliver(None);
            let step = step_diffs(drain(stream), delivered)?;
            prop_assert!(
                step.is_empty(),
                "a batch with no diff yields none: {:?}",
                step
            );
            continue;
        }

        // The real feed mirrors every block, so a live block always has
        // live ancestors. A generator hole that breaks this produces a
        // document whose blocks share no root to order against, which
        // surfaces as a confusing order mismatch — fail loudly on the
        // model instead, so the next hole is diagnosed in one step.
        {
            let t = tree.lock().unwrap();
            for id in &t.live {
                if let Some(p) = t.parent.get(id).and_then(|p| p.clone()) {
                    prop_assert!(
                        t.live.contains(&p),
                        "MODEL INVARIANT BROKEN: {} is live but its parent {} is not — the \
                             generator produced a feed state production cannot reach",
                        id,
                        p
                    );
                }
            }
        }

        let mut delivered = 0;
        for diff in diffs {
            match &diff {
                MapDiff::Insert { key, .. } | MapDiff::Update { key, .. } => {
                    present.insert(key.clone());
                }
                MapDiff::Remove { key } => {
                    present.remove(key);
                }
                MapDiff::Replace { entries } => {
                    present = entries.iter().map(|(key, _)| key.clone()).collect();
                }
                MapDiff::Clear {} => present.clear(),
            }
            match &diff {
                MapDiff::Insert { key, .. }
                | MapDiff::Update { key, .. }
                | MapDiff::Remove { key } => {
                    left.remove(key);
                }
                MapDiff::Replace { .. } | MapDiff::Clear {} => left.clear(),
            }
            delivered = deliver(Some(diff));
        }
        // Law 2: a retraction precedes the matching addition, so no observer
        // sees a block in two documents.
        for diff in step_diffs(drain(stream), delivered)? {
            fold_emitted(&mut folded, vec![diff]);
            let mut held = BTreeSet::new();
            for key in folded.values().flat_map(|members| members.keys()) {
                prop_assert!(
                    held.insert(key),
                    "Law 2 violated: {} is in two documents at once",
                    key
                );
            }
        }

        let placed: BTreeSet<String> = folded.values().flat_map(|m| m.keys().cloned()).collect();
        prop_assert_eq!(
            &placed,
            &present,
            "a block that the feed has delivered is in no document after burst {:?}",
            ops
        );

        let told = |next: &Burst| matches!(next.written, Written::TakenBack { told: true, .. });
        *authority.next.lock().unwrap() = None;
        let t = tree.lock().unwrap();
        let mut seen = vec![t.clone()];
        let taken_back = authority.taken_back.lock().unwrap().take();
        if let Some(write) = taken_back.filter(|write| write.shown) {
            let mut for_a_moment = t.clone();
            for op in &write.ops {
                to_diff(&mut for_a_moment, op);
            }
            seen.push(for_a_moment);
            misled |= !next.is_some_and(told);
        }
        shown.extend(seen.iter().cloned());
        // A block that was read out of its group can stand at the end of it
        // until its own event; every other block keeps an order that the
        // authority had.
        for (key, (held, _)) in folded.values().flatten() {
            if seen
                .iter()
                .any(|t| t.parent.get(key) != Some(&held.stated.parent))
            {
                left.insert(key.clone());
            }
        }
        let in_documents = folded.iter().filter(|(doc, _)| *doc != NO_DOCUMENT);
        for (key, (_, prev)) in in_documents.flat_map(|(_, members)| members) {
            let Some(prev) = prev.as_ref().filter(|_| !left.contains(key)) else {
                continue;
            };
            prop_assert!(
                shown
                    .iter()
                    .any(|t| t.siblings_in_order(prev, key) == Some(true)),
                "{} stands behind {} after burst {:?}, and the authority never had that order",
                key,
                prev,
                ops
            );
        }
        let ahead = authority.written.lock().unwrap();
        if next.is_some_and(told) || ahead.as_ref().is_some_and(|begun| !begun.diffs.is_empty()) {
            continue;
        }

        let expected = t.naive_recompute();
        let mut actual = reconstruct(&folded, &t);
        actual.retain(|_, v| !v.is_empty());
        let chains: BTreeMap<(String, String), Option<String>> = folded
            .iter()
            .flat_map(|(doc, members)| {
                members
                    .iter()
                    .map(|(key, (_, prev))| ((doc.clone(), key.clone()), prev.clone()))
            })
            .filter(|((doc, _), _)| doc != NO_DOCUMENT)
            .collect();
        let mut expected_chains = t.naive_chains();
        expected_chains.retain(|(doc, _), _| doc != NO_DOCUMENT);
        if misled && (actual != expected || chains != expected_chains) {
            untold.set(untold.get() + 1);
            continue;
        }
        misled = false;
        shown = vec![t.clone()];
        prop_assert_eq!(
            &actual,
            &expected,
            "MatView(fold of emitted HomedDiffs) != View(naive recompute from the authority) \
                 after burst {:?}. A document retains a stale block (missing re-home), or a \
                 neighbour's previous-sibling was not re-derived (stale order).",
            ops
        );
        prop_assert_eq!(
            chains,
            expected_chains,
            "a sibling group is not one chain in the authority's order after burst {:?}",
            ops
        );
    }

    if misled {
        return Ok(());
    }
    // At rest an edit of the content alone concerns no other block.
    let subtrees_read = Calls::get(&authority.subtrees_read);
    let live = tree.lock().unwrap().live.clone();
    for id in live {
        let value = tree.lock().unwrap().value(&id, u8::MAX);
        let delivered = deliver(Some(MapDiff::Update {
            key: id.clone(),
            value: value.clone(),
        }));
        let mut diffs = step_diffs(drain(stream), delivered)?;
        diffs.retain(|diff| {
            !matches!(diff, Ok(HomedDiff::Upsert { doc, key, .. })
            if doc == NO_DOCUMENT && *key != id)
        });
        prop_assert!(
            matches!(&diffs[..], [Ok(HomedDiff::Upsert { key, value: sent, .. })]
                if *key == id && *sent == value),
            "an edit of the content of {} emitted {:?}",
            id,
            diffs
        );
    }
    prop_assert_eq!(
        Calls::get(&authority.subtrees_read),
        subtrees_read,
        "an edit of the content read a subtree"
    );
    Ok(())
}

/// A toggled page pulls in a block whose own move is still in the same burst.
fn moves_behind_a_page_toggle() -> Vec<Vec<Burst>> {
    let set = |k, parent, after| Op::Set {
        k,
        parent,
        after,
        content: 0,
    };
    [
        // b1 holds b2, b3, b4. b5 becomes a page and b3 moves below it, so the
        // group that b3 left must close over the gap.
        vec![
            vec![
                set(0, 0, 0),
                set(1, 1, 0),
                set(2, 1, 2),
                set(3, 1, 3),
                set(4, 0, 1),
            ],
            vec![
                Op::PageToggle { k: 4 },
                Op::Reparent {
                    k: 2,
                    parent: 5,
                    after: 0,
                },
            ],
        ],
        // Page b1 is below b5 and holds b2, which holds b3. b5 becomes a page
        // and b3 moves before b2: b3 keeps its document and has no predecessor
        // before and after, so only the group it joined shows the move.
        vec![
            vec![
                set(4, 0, 0),
                set(0, 5, 0),
                Op::PageToggle { k: 0 },
                set(1, 1, 0),
                set(2, 2, 0),
            ],
            vec![
                Op::PageToggle { k: 4 },
                Op::Reparent {
                    k: 2,
                    parent: 1,
                    after: 0,
                },
            ],
        ],
    ]
    .map(in_turn)
    .to_vec()
}

/// Changes that the authority shows before their events arrive: the burst at
/// the given place is written after each number of reads of the burst before
/// it, and each later burst before the first read of the one before it.
fn changes_ahead_of_their_events() -> Vec<Vec<Burst>> {
    let set = |k, parent| Op::Set {
        k,
        parent,
        after: 0,
        content: 0,
    };
    let toggle = |k| Op::PageToggle { k };
    let to = |k, parent| Op::Reparent {
        k,
        parent,
        after: 0,
    };
    let below = |parents: [u8; 5]| (0..).zip(parents).map(|(k, p)| set(k, p)).collect();
    let behind = |k, parent, after| Op::Reparent { k, parent, after };
    let set_behind = |k, parent, after| Op::Set {
        k,
        parent,
        after,
        content: 0,
    };
    let cases: Vec<(usize, Vec<Vec<Op>>)> = vec![
        // b2 and b3 name each other as parent when their rows are read on
        // different sides of the write.
        (
            2,
            vec![
                below([0, 1, 2, 0, 0]),
                vec![toggle(0)],
                vec![to(2, 1), to(1, 3)],
            ],
        ),
        // A page mark that is taken back while its burst is read.
        (
            5,
            vec![
                below([0, 0, 0, 1, 0]),
                vec![toggle(3), to(0, 4)],
                vec![toggle(3), to(4, 4)],
                vec![toggle(1), to(0, 2)],
                vec![toggle(1), to(2, 2)],
                vec![toggle(0), to(4, 1)],
            ],
        ),
        (
            4,
            vec![
                below([0, 0, 1, 0, 3]),
                vec![toggle(4), to(3, 5)],
                vec![toggle(4), to(1, 5)],
                vec![toggle(0), behind(3, 1, 3)],
                vec![toggle(1), to(3, 2)],
                vec![set(0, 0)],
            ],
        ),
        (
            3,
            vec![
                below([0, 0, 0, 0, 2]),
                vec![toggle(2), to(0, 3)],
                vec![to(3, 1), toggle(2)],
                vec![toggle(0), to(0, 1)],
            ],
        ),
        // A block that moves into the group that is read, and away again.
        (
            2,
            vec![
                vec![set(0, 0), set(1, 0), set(2, 0)],
                vec![set(3, 1)],
                vec![to(1, 1)],
                vec![to(1, 0)],
            ],
        ),
        // A block leaves a group that holds two pages.
        (
            2,
            vec![
                vec![
                    set(0, 0),
                    set(1, 0),
                    set(2, 2),
                    set_behind(3, 0, 1),
                    set(4, 3),
                ],
                vec![toggle(2), toggle(3)],
                vec![to(3, 2)],
                vec![set(0, 0)],
            ],
        ),
        // A page takes a block in, and is no page when that block's event
        // arrives.
        (
            2,
            vec![
                below([0, 0, 0, 0, 0]),
                vec![to(2, 4)],
                vec![toggle(0), to(3, 1)],
                vec![toggle(0), to(0, 1)],
                vec![set(0, 0)],
            ],
        ),
        // A block reads its document while its parent is a page for a moment.
        (
            2,
            vec![
                below([0, 1, 0, 0, 0]),
                vec![set(1, 1)],
                vec![toggle(0)],
                vec![toggle(0)],
            ],
        ),
        // A block reads its document while its parent is in another page for a
        // moment.
        (
            3,
            vec![
                below([0, 1, 0, 0, 0]),
                vec![toggle(4)],
                vec![set(1, 1)],
                vec![to(0, 5)],
                vec![to(0, 0)],
            ],
        ),
        // A block is read in the group that it joined, and deleted before the
        // event of that move.
        (
            2,
            vec![
                below([0, 0, 0, 3, 3]),
                vec![set(1, 0)],
                vec![behind(1, 3, 5), Op::Remove { k: 1 }],
            ],
        ),
        // A block is edited while the block in front of it is in another group
        // for a moment.
        (
            3,
            vec![
                vec![
                    set(0, 0),
                    set(1, 1),
                    set(2, 0),
                    set_behind(3, 1, 2),
                    set(4, 0),
                ],
                vec![Op::Reorder { k: 0, after: 0 }],
                vec![set(3, 0)],
                vec![to(1, 3)],
                vec![to(1, 1)],
            ],
        ),
    ];
    cases
        .into_iter()
        .flat_map(|(at, bursts)| {
            (0..24).map(move |reads| {
                let mut bursts = in_turn(bursts.clone());
                bursts[at].written = Written::Early(reads);
                for later in &mut bursts[at + 1..] {
                    later.written = Written::Early(0);
                }
                bursts
            })
        })
        .collect()
}

/// A block with a child is in another group for a moment while its page mark
/// changes, and its one event says nothing of a move.
fn moved_for_a_moment_under_a_new_page() -> Vec<Burst> {
    let set = |k, parent, after| Op::Set {
        k,
        parent,
        after,
        content: 0,
    };
    let moves = |k, parent| Op::Reparent {
        k,
        parent,
        after: 0,
    };
    let mut bursts = in_turn(vec![
        (0..5).map(|k| set(k, k, 0)).collect(),
        vec![Op::PageToggle { k: 0 }, moves(3, 1)],
        vec![moves(1, 5)],
        vec![set(0, 0, 0)],
    ]);
    bursts[2].written = Written::TakenBack {
        after: 0,
        reads: 2,
        told: true,
    };
    bursts
}

/// Every block exists, each below the root or an earlier block.
fn every_block() -> impl Strategy<Value = Vec<Op>> {
    (0..5u8)
        .map(|k| {
            (0..=k, 0u8..6).prop_map(move |(parent, after)| Op::Set {
                k,
                parent,
                after,
                content: 0,
            })
        })
        .collect::<Vec<_>>()
}

/// A block toggles its page-ness and other blocks move below it in one burst.
fn moves_below_a_toggled_page() -> impl Strategy<Value = Vec<Op>> {
    (0u8..5, prop::collection::vec((0u8..5, 0u8..6), 1..=2)).prop_map(|(k, moved)| {
        std::iter::once(Op::PageToggle { k })
            .chain(moved.into_iter().map(|(moved, after)| Op::Reparent {
                k: moved,
                parent: k + 1,
                after,
            }))
            .collect()
    })
}

/// A block is read while a block above it is changed for a moment: the change
/// and the next change of the same block are written before their events.
fn changed_for_a_moment() -> impl Strategy<Value = Vec<Burst>> {
    let twice = prop_oneof![
        Just([Op::PageToggle { k: 0 }, Op::PageToggle { k: 0 }]),
        [(0u8..7, 0u8..6), (0u8..7, 0u8..6)].prop_map(|moves| {
            moves.map(|(parent, after)| Op::Reparent {
                k: 0,
                parent,
                after,
            })
        }),
    ];
    (0u8..5, 0u8..5, twice).prop_map(|(read, changed, twice)| {
        let edit = Op::Set {
            k: read,
            parent: 0,
            after: 0,
            content: 0,
        };
        let [there, back] = twice.map(|op| match op {
            Op::Reparent { parent, after, .. } => Op::Reparent {
                k: changed,
                parent,
                after,
            },
            _ => Op::PageToggle { k: changed },
        });
        [
            (edit, Written::InTurn),
            (there, Written::Early(0)),
            (back, Written::Early(0)),
        ]
        .map(|(op, written)| Burst {
            ops: vec![op],
            written,
        })
        .to_vec()
    })
}

/// Every block exists, then bursts change the tree, some of them while the
/// burst before is read.
fn every_block_and_bursts() -> impl Strategy<Value = Vec<Burst>> {
    let ops = prop_oneof![
        prop::collection::vec(op_strategy(), 1..=3),
        moves_below_a_toggled_page(),
    ];
    let written = prop_oneof![
        2 => Just(Written::InTurn),
        2 => (0u8..12).prop_map(Written::Early),
        1 => (0u8..6, 1u8..4, any::<bool>())
            .prop_map(|(after, reads, told)| Written::TakenBack { after, reads, told }),
    ];
    let burst = (ops, written).prop_map(|(mut ops, written)| {
        if matches!(written, Written::TakenBack { .. }) {
            ops.retain(|op| !matches!(op, Op::Remove { .. } | Op::Clear | Op::Replace { .. }));
        }
        Burst { ops, written }
    });
    let bursts = prop_oneof![
        9 => burst.prop_map(|burst| vec![burst]),
        1 => changed_for_a_moment(),
    ];
    (every_block(), prop::collection::vec(bursts, 0..40))
        .prop_map(|(start, bursts)| [in_turn(vec![start]), bursts.concat()].concat())
}

/// Incremental convergence holds after every burst.
#[test]
fn prop_convergence() {
    let fixed = [
        moves_behind_a_page_toggle(),
        changes_ahead_of_their_events(),
        vec![moved_for_a_moment_under_a_new_page()],
    ]
    .concat();
    let untold = Cell::new(0);
    let failed: Vec<String> = fixed
        .iter()
        .filter_map(|bursts| run_convergence(bursts, Engine::Real, &untold).err())
        .map(|e| e.to_string())
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    assert_eq!(
        untold.get(),
        0,
        "no fixed case takes a write back without an event"
    );
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    if let Err(e) = runner.run(&every_block_and_bursts(), |bursts| {
        run_convergence(&bursts, Engine::Real, &untold)
    }) {
        panic!("{e}");
    }
    eprintln!(
        "steps at rest that still show a write taken back without an event (#1938): {}",
        untold.get()
    );
}

/// A block is read while the page above it has no page mark for a moment. Every
/// end is right when the event of the lost mark follows. Without that event the
/// block stays in the document above the page (#1938): the known wrong ends are
/// these and no others.
#[test]
fn a_page_mark_is_off_while_a_block_below_is_read() {
    let set = |k, parent| Op::Set {
        k,
        parent,
        after: 0,
        content: 0,
    };
    let toggle = || Op::PageToggle { k: 0 };
    let moved = || Op::Reparent {
        k: 0,
        parent: 5,
        after: 0,
    };
    let end = |off: Vec<Op>, written, on: Vec<Op>| {
        let mut bursts = in_turn(vec![
            vec![set(0, 0), set(1, 1), set(4, 0)],
            vec![toggle()],
            vec![set(1, 1)],
            off,
            on,
        ]);
        bursts[3].written = written;
        run_convergence(&bursts, Engine::Real, &Cell::new(0)).map_err(|e| e.to_string())
    };
    let forms = [
        (vec![toggle(), moved()], vec![toggle()], r#"["b5", "b2"]"#),
        (vec![toggle()], vec![toggle(), moved()], r#"["b5", "b2"]"#),
        (vec![toggle()], vec![toggle()], r#"["b2", "b5"]"#),
    ];
    let mut known_wrong = 0;
    for (off, on, wrong) in forms {
        for reads in 0..12 {
            let sent = end(off.clone(), Written::Early(reads), on.clone());
            assert_eq!(sent, Ok(()), "{off:?} after {reads} reads, then {on:?}");
            let unsent = end(off.clone(), Written::Unsent(reads), on.clone());
            let case = format!("no event for {off:?} after {reads} reads, then {on:?}");
            if reads < 2 {
                let Err(end) = unsent else {
                    panic!("{case}: the end is right now, take this case out of the known ones");
                };
                let known = format!(r#"left: `{{"p0": {wrong}}}`,"#);
                assert!(
                    end.contains(&known),
                    "{case}: not the known wrong end: {end}"
                );
                known_wrong += 1;
            } else {
                assert_eq!(unsent, Ok(()), "{case}");
            }
        }
    }
    eprintln!("wrong ends after a page mark that was off without an event (#1938): {known_wrong}");
}

// ---- orphan-prefix convergence ---------------------------------------

/// Deliver every live block in an ancestry-ignoring order, so a child can
/// arrive before its parent. The authority holds every row from the start, or
/// with `rows_arrive` each row only from its own event.
///
/// Mid-flight the holder is legitimately ambiguous — a block whose parent
/// has not arrived has no in-document ancestor to nest under, so two
/// blocks can both be "first in their group" with nothing to order them
/// against. The contract is convergence *at quiescence*, not equality at
/// every intermediate step, so the equality is asserted once the feed has
/// caught up with the authority.
///
/// Each of `returns` then takes one block out of the feed and puts it back at
/// another place, with no event for the blocks below it.
fn run_orphan_prefix(
    ops: Vec<Op>,
    seed: u64,
    rows_arrive: bool,
    returns: &[Return],
) -> std::result::Result<(), TestCaseError> {
    let tree = Arc::new(Mutex::new(Tree::new()));
    let authority = Arc::new(TestAuthority::new(tree.clone()));

    // Build the authority tree; the feed has seen nothing yet.
    {
        let mut t = tree.lock().unwrap();
        for op in &ops {
            let _ = to_diff(&mut t, op);
        }
    }

    let mut ids: Vec<String> = tree.lock().unwrap().live.iter().cloned().collect();
    ids.sort_by_key(|id| {
        let mut h = seed;
        for b in id.as_bytes() {
            h = h.wrapping_mul(1099511628211).wrapping_add(u64::from(*b));
        }
        h
    });

    let (tx, rx) = futures::channel::mpsc::unbounded::<MapDiff<String, Arc<Item>>>();
    let mut stream = Box::pin(home_diffs(rx, authority.clone(), stated));
    let mut folded: Folded = BTreeMap::new();
    let mut whole = tree.lock().unwrap().clone();
    for (arrived, id) in (1..).zip(&ids) {
        if rows_arrive {
            *tree.lock().unwrap() = whole.with_rows(&ids[..arrived]);
        }
        tx.unbounded_send(MapDiff::Insert {
            key: id.clone(),
            value: whole.value(id, 0),
        })
        .expect("channel open");
        fold_emitted(&mut folded, drain(&mut stream));
    }
    for Return { k, parent, bursts } in returns {
        let (key, parent) = (bname(*k), parent_of(*parent));
        let possible = whole.live.contains(&key)
            && parent
                .as_ref()
                .is_some_and(|p| *p != key && whole.exists(p) && !whole.is_descendant_of(p, &key));
        if !possible {
            continue;
        }
        tx.unbounded_send(MapDiff::Remove { key: key.clone() })
            .expect("channel open");
        if *bursts == 2 {
            let rest: Vec<String> = ids.iter().filter(|id| **id != key).cloned().collect();
            *tree.lock().unwrap() = whole.with_rows(&rest);
            fold_emitted(&mut folded, drain(&mut stream));
        }
        whole.detach(&key);
        whole.attach(&key, parent, None);
        *tree.lock().unwrap() = whole.clone();
        tx.unbounded_send(MapDiff::Insert {
            key: key.clone(),
            value: whole.value(&key, 0),
        })
        .expect("channel open");
        fold_emitted(&mut folded, drain(&mut stream));
    }

    let expected = whole.naive_recompute();
    let mut actual = reconstruct(&folded, &whole);
    actual.retain(|_, v| !v.is_empty());
    prop_assert_eq!(
        &actual,
        &expected,
        "orphan-prefix delivery did not converge at quiescence: once the feed mirrors the \
             authority the holder must equal a naive recompute, whatever order blocks arrived in"
    );
    Ok(())
}

/// A block leaves the feed and comes back below another parent, in one burst
/// or two.
#[derive(Debug, Clone)]
struct Return {
    k: u8,
    parent: u8,
    bursts: u8,
}

/// `b1` holds `b2`. `b1` comes back below the page `b5`, and `b2` gets no
/// event.
fn a_parent_returns_below_a_page(bursts: u8) -> (Vec<Op>, u64, bool, Vec<Return>) {
    let set = |k, parent| Op::Set {
        k,
        parent,
        after: 0,
        content: 0,
    };
    let ops = vec![set(4, 0), Op::PageToggle { k: 4 }, set(0, 0), set(1, 1)];
    let back = Return {
        k: 0,
        parent: 5,
        bursts,
    };
    (ops, 0, false, vec![back])
}

/// A child delivered before its parent, or left behind when its parent leaves
/// the feed and comes back elsewhere, still converges once the feed catches up.
#[test]
fn prop_orphan_prefix_converges_at_quiescence() {
    let run = |(ops, seed, rows_arrive, returns): (Vec<Op>, u64, bool, Vec<Return>)| {
        run_orphan_prefix(ops, seed, rows_arrive, &returns)
    };
    let failed: Vec<String> = [1, 2]
        .into_iter()
        .filter_map(|bursts| {
            let failure = run(a_parent_returns_below_a_page(bursts)).err()?;
            Some(format!("comes back in {bursts} bursts: {failure}"))
        })
        .collect();
    assert!(failed.is_empty(), "{}", failed.join("\n"));
    let returns =
        (0u8..5, 0u8..6, 1u8..3).prop_map(|(k, parent, bursts)| Return { k, parent, bursts });
    let mut runner = proptest::test_runner::TestRunner::new(ProptestConfig {
        cases: 256,
        failure_persistence: None,
        ..ProptestConfig::default()
    });
    let drawn = (
        prop::collection::vec(op_strategy(), 0..30),
        any::<u64>(),
        any::<bool>(),
        prop::collection::vec(returns, 0..3),
    );
    if let Err(e) = runner.run(&drawn, run) {
        panic!("{e}");
    }
}

// ---- fan-out cost ----------------------------------------------------

/// Authority-read cost of a cross-document reparent, which fans out over
/// the moved block's whole subtree. Reported per descendant count so the
/// growth law is visible; the absolute wall time here is against an
/// in-memory authority and is NOT a backend latency figure — the read
/// COUNT is the backend-independent quantity.
#[test]
fn reparent_fanout_cost() {
    for n in [10usize, 100, 1000] {
        let tree = Arc::new(Mutex::new(Tree::new()));
        let authority = Arc::new(TestAuthority::new(tree.clone()));
        let mut order = vec![ROOT.to_string(), "pageB".to_string(), "host".to_string()];
        {
            let mut t = tree.lock().unwrap();
            t.attach("pageB", Some(ROOT.into()), None);
            t.is_page.insert("pageB".into());
            t.live.insert("pageB".into());
            t.attach("host", Some(ROOT.into()), Some("pageB".into()));
            t.live.insert("host".into());
            let mut prev = None;
            for i in 0..n {
                let id = format!("d{i}");
                t.attach(&id, Some("host".into()), prev.clone());
                t.live.insert(id.clone());
                order.push(id.clone());
                prev = Some(id);
            }
        }

        let (tx, rx) = futures::channel::mpsc::unbounded::<MapDiff<String, Arc<Item>>>();
        let mut stream = Box::pin(home_diffs(rx, authority.clone(), stated));
        let mut folded: Folded = BTreeMap::new();
        for id in &order {
            tx.unbounded_send(MapDiff::Insert {
                key: id.clone(),
                value: tree.lock().unwrap().value(id, 0),
            })
            .unwrap();
            fold_emitted(&mut folded, drain(&mut stream));
        }

        // Steady state reached; measure ONLY the reparent.
        authority
            .calls
            .locate
            .store(0, std::sync::atomic::Ordering::Relaxed);
        authority
            .calls
            .children
            .store(0, std::sync::atomic::Ordering::Relaxed);
        authority
            .calls
            .subtree
            .store(0, std::sync::atomic::Ordering::Relaxed);
        authority
            .calls
            .batch
            .store(0, std::sync::atomic::Ordering::Relaxed);

        {
            let mut t = tree.lock().unwrap();
            t.detach("host");
            t.attach("host", Some("pageB".into()), None);
        }
        let value = tree.lock().unwrap().value("host", 1);
        let started = std::time::Instant::now();
        tx.unbounded_send(MapDiff::Update {
            key: "host".into(),
            value,
        })
        .unwrap();
        fold_emitted(&mut folded, drain(&mut stream));
        let elapsed = started.elapsed();

        let locate = Calls::get(&authority.calls.locate);
        let children = Calls::get(&authority.calls.children);
        let subtree = Calls::get(&authority.calls.subtree);
        let batch = Calls::get(&authority.calls.batch);
        println!(
            "REPARENT_FANOUT n={n} locate={locate} locate_batch={batch} children={children} \
                 subtree={subtree} total_calls={} in_memory_elapsed={:?}",
            locate + children + subtree + batch,
            elapsed
        );

        // The fan-out is correct as well as costly.
        let t = tree.lock().unwrap();
        let expected = t.naive_recompute();
        let actual: BTreeMap<String, Vec<String>> = reconstruct(&folded, &t)
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .collect();
        assert_eq!(
            actual, expected,
            "reparent fan-out must stay correct at n={n}"
        );
    }
}

// ---- teeth: the two defect classes, isolated -------------------------

/// Drive one scenario through one engine and return the final
/// `document -> ordered blocks` reconstruction.
fn scenario(
    engine: Engine,
    ops: Vec<Op>,
) -> (BTreeMap<String, Vec<String>>, BTreeMap<String, Vec<String>>) {
    let tree = Arc::new(Mutex::new(Tree::new()));
    let authority = Arc::new(TestAuthority::new(tree.clone()));
    let (tx, rx) = futures::channel::mpsc::unbounded::<MapDiff<String, Arc<Item>>>();
    let mut real;
    let mut straw;
    let stream: &mut (dyn Stream<Item = Result<HomedDiff<String, Item>>> + Unpin) = match engine {
        Engine::Real => {
            real = Box::pin(home_diffs(rx, authority.clone(), stated));
            &mut real
        }
        Engine::Strawman => {
            straw = Box::pin(home_diffs_strawman(rx, authority.clone()));
            &mut straw
        }
    };
    tx.unbounded_send(MapDiff::Insert {
        key: ROOT.into(),
        value: arc(0),
    })
    .unwrap();
    let mut folded: Folded = BTreeMap::new();
    fold_emitted(&mut folded, drain(stream));
    for op in &ops {
        let diff = {
            let mut t = tree.lock().unwrap();
            to_diff(&mut t, op)
        };
        let Some(diff) = diff else { continue };
        tx.unbounded_send(diff).unwrap();
        fold_emitted(&mut folded, drain(stream));
    }
    let t = tree.lock().unwrap();
    // Same pruning as the property: under the children-only convention a
    // document whose only member was its own root exposes nothing, and an
    // absent entry and an empty one mean the same thing.
    let actual: BTreeMap<String, Vec<String>> = reconstruct(&folded, &t)
        .into_iter()
        .filter(|(_, v)| !v.is_empty())
        .collect();
    (actual, t.naive_recompute())
}

/// Build: root page p0 -> b1 -> b2, then toggle b1 into a page. Only b1's
/// row changes, so only b1 emits — b2's owning document silently moves
/// from p0 to b1.
fn page_toggle_ops() -> Vec<Op> {
    vec![
        Op::Set {
            k: 0,
            parent: 0,
            after: 0,
            content: 0,
        }, // b1 under p0
        Op::Set {
            k: 1,
            parent: 1,
            after: 0,
            content: 0,
        }, // b2 under b1
        Op::PageToggle { k: 0 }, // b1 becomes a page
    ]
}

/// Build siblings b1, b2, b3 under p0, then move b1 after b3. Only b1's
/// row changes, so b2 and b3 keep stale previous-sibling pointers.
fn reorder_ops() -> Vec<Op> {
    vec![
        Op::Set {
            k: 0,
            parent: 0,
            after: 0,
            content: 0,
        },
        Op::Set {
            k: 1,
            parent: 0,
            after: 1,
            content: 0,
        },
        Op::Set {
            k: 2,
            parent: 0,
            after: 2,
            content: 0,
        },
        Op::Reorder { k: 0, after: 3 },
    ]
}

/// RED SIGNATURE 1 against the strawman: an ancestor gaining page-ness
/// leaves its descendants homed to the old document.
#[test]
fn real_rehomes_subtree_when_ancestor_becomes_a_page() {
    let (straw, expected) = scenario(Engine::Strawman, page_toggle_ops());
    assert_ne!(
        straw, expected,
        "strawman must FAIL to re-home the subtree — if it passes, the property has no \
             teeth for the ancestor-page-toggle class"
    );
    assert_eq!(
        straw
            .get("p0")
            .map(|v| v.iter().any(|i: &String| i == "b2")),
        Some(true),
        "strawman should leave b2 homed to the OLD document p0"
    );

    let (real, expected) = scenario(Engine::Real, page_toggle_ops());
    assert_eq!(
        real, expected,
        "real engine must re-home b2 from p0 to the newly-paged b1"
    );
}

/// RED SIGNATURE 2 against the strawman: a same-parent reorder leaves a
/// neighbour's previous-sibling pointer stale, forking the sibling chain.
#[test]
fn real_rederives_sibling_group_after_a_same_parent_reorder() {
    let (straw, expected) = scenario(Engine::Strawman, reorder_ops());
    assert_ne!(
        straw, expected,
        "strawman must FAIL to re-derive the sibling group — if it passes, the property has \
             no teeth for the same-parent-reorder class"
    );

    let (real, expected) = scenario(Engine::Real, reorder_ops());
    assert_eq!(
        real, expected,
        "real engine must re-derive every neighbour's previous sibling from the authority"
    );
}

/// A departing block's successor closes the gap left behind.
#[test]
fn removal_redirects_the_successor_to_the_departed_blocks_predecessor() {
    let ops = vec![
        Op::Set {
            k: 0,
            parent: 0,
            after: 0,
            content: 0,
        },
        Op::Set {
            k: 1,
            parent: 0,
            after: 1,
            content: 0,
        },
        Op::Set {
            k: 2,
            parent: 0,
            after: 2,
            content: 0,
        },
        Op::Remove { k: 1 },
    ];
    let (real, expected) = scenario(Engine::Real, ops);
    assert_eq!(real, expected);
}

/// Build `p0 -> b5(page)` and `p0 -> b3 -> b1`, then reparent `b3` under
/// the page `b5`. Only `b3`'s row changes, but `b1`'s owning document moves
/// with it — and `b3` itself never gained or lost page-ness.
fn reparent_into_page_ops() -> Vec<Op> {
    vec![
        Op::Set {
            k: 2,
            parent: 0,
            after: 0,
            content: 0,
        },
        Op::Set {
            k: 4,
            parent: 0,
            after: 0,
            content: 0,
        },
        Op::PageToggle { k: 4 },
        Op::Set {
            k: 0,
            parent: 3,
            after: 0,
            content: 0,
        },
        Op::Reparent {
            k: 2,
            parent: 5,
            after: 0,
        },
    ]
}

/// The mirror: `b3 -> b1` starts inside the page `b5`'s document and is
/// reparented back out to `p0`. The descendant must leave `b5` too, or it
/// lingers there and corrupts that document's order.
fn reparent_out_of_page_ops() -> Vec<Op> {
    vec![
        Op::Set {
            k: 4,
            parent: 0,
            after: 0,
            content: 0,
        },
        Op::PageToggle { k: 4 },
        Op::Set {
            k: 2,
            parent: 5,
            after: 0,
            content: 0,
        },
        Op::Set {
            k: 0,
            parent: 3,
            after: 0,
            content: 0,
        },
        Op::Reparent {
            k: 2,
            parent: 0,
            after: 0,
        },
    ]
}

/// A cross-document reparent re-homes the moved block's whole subtree.
/// Page-ness flipping is only one way a document changes; a plain reparent
/// of a non-page block does it too, and the descendants emit no event.
#[test]
fn reparent_into_a_page_subtree_rehomes_descendants() {
    let (real, expected) = scenario(Engine::Real, reparent_into_page_ops());
    assert_eq!(
        real, expected,
        "b1 must follow b3 into b5's document — the fan-out cannot be gated on page-ness"
    );
}

#[test]
fn reparent_out_of_a_page_subtree_rehomes_descendants() {
    let (real, expected) = scenario(Engine::Real, reparent_out_of_page_ops());
    assert_eq!(
        real, expected,
        "b1 must leave b5's document with b3, or it lingers and corrupts that document"
    );
}

/// The snapshot re-seed swaps atomically: every retained entry retracts
/// before the snapshot's own additions land.
#[test]
fn replace_retracts_every_retained_entry_before_reseeding() {
    let ops = vec![
        Op::Set {
            k: 0,
            parent: 0,
            after: 0,
            content: 0,
        },
        Op::Set {
            k: 1,
            parent: 0,
            after: 1,
            content: 0,
        },
        Op::Replace { keep: vec![1] },
    ];
    let (real, expected) = scenario(Engine::Real, ops);
    assert_eq!(real, expected);
}

// ---- the burst boundary ----------------------------------------------

/// Tags itself with the burst it belongs to on first use, so a test can
/// see which diffs shared one.
#[derive(Default)]
struct BurstTag(Option<u64>);

/// Records `(burst tag, located id)` for every `locate` the fold issues.
struct BurstAuthority {
    inner: TestAuthority,
    next_tag: std::sync::atomic::AtomicU64,
    seen: Arc<Mutex<Vec<(u64, String)>>>,
}

#[async_trait]
impl HomeAuthority<String> for BurstAuthority {
    type Memo = BurstTag;

    async fn locate(&self, id: &str, m: &mut BurstTag) -> Result<Option<Placement<String>>> {
        let tag = *m.0.get_or_insert_with(|| {
            self.next_tag
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed)
        });
        self.seen.lock().unwrap().push((tag, id.to_string()));
        self.inner.locate(id, &mut ()).await
    }
    async fn children_of(&self, parent: &str, _: &mut BurstTag) -> Result<Vec<String>> {
        self.inner.children_of(parent, &mut ()).await
    }
    async fn subtree_of(&self, id: &str, _: &mut BurstTag) -> Result<Vec<String>> {
        self.inner.subtree_of(id, &mut ()).await
    }
    async fn locate_batch(
        &self,
        ids: &[String],
        _: &mut BurstTag,
    ) -> Result<BTreeMap<String, Placement<String>>> {
        self.inner.locate_batch(ids, &mut ()).await
    }
}

/// The burst is everything the source already holds when the fold wakes:
/// diffs queued together share one memo, and a diff that arrives after the
/// source went Pending gets a fresh one. This is the whole soundness
/// argument for memoizing without invalidation — a memo may only span
/// reads that no write can separate.
#[test]
fn queued_diffs_share_one_memo_and_a_later_diff_gets_a_fresh_one() {
    let tree = Arc::new(Mutex::new(Tree::new()));
    {
        let mut t = tree.lock().unwrap();
        t.live.insert(ROOT.into());
        for k in ["a", "b", "c"] {
            t.live.insert(k.into());
            t.parent.insert(k.into(), Some(ROOT.into()));
            t.order.entry(Some(ROOT.into())).or_default().push(k.into());
        }
    }
    let seen = Arc::new(Mutex::new(Vec::new()));
    let authority = Arc::new(BurstAuthority {
        inner: TestAuthority::new(tree.clone()),
        next_tag: std::sync::atomic::AtomicU64::new(0),
        seen: seen.clone(),
    });

    let (tx, rx) = futures::channel::mpsc::unbounded::<MapDiff<String, Arc<Item>>>();
    let mut stream = Box::pin(home_diffs(rx, authority, stated));

    for k in ["a", "b", "c"] {
        tx.unbounded_send(MapDiff::Insert {
            key: k.into(),
            value: arc(0),
        })
        .expect("channel open");
    }
    drain(&mut stream);
    tx.unbounded_send(MapDiff::Insert {
        key: "a".into(),
        value: arc(1),
    })
    .expect("channel open");
    drain(&mut stream);

    let seen = seen.lock().unwrap();
    let first: Vec<&str> = seen
        .iter()
        .filter(|(t, _)| *t == 0)
        .map(|(_, id)| id.as_str())
        .collect();
    assert_eq!(
        first,
        vec!["a", "b", "c"],
        "three diffs already queued when the fold woke must be ONE burst sharing ONE memo"
    );
    assert_eq!(
        seen.iter().map(|(t, _)| *t).max(),
        Some(1),
        "a diff sent after the source went Pending must open a new burst with a fresh memo — \
             a memo spanning that gap could serve a row a write in between had replaced"
    );
}

/// Example-based: one error path with one input.
#[test]
fn a_block_that_the_authority_does_not_hold_is_an_error_that_names_it() {
    let authority = Arc::new(TestAuthority::new(Arc::new(Mutex::new(Tree::new()))));
    let diff = MapDiff::Insert {
        key: "unknown".to_string(),
        value: arc(0),
    };
    let mut stream = Box::pin(home_diffs(futures::stream::iter([diff]), authority, stated));
    let error = drain(&mut stream)
        .into_iter()
        .find_map(Result::err)
        .expect("a block without a place has no line in a file");
    assert!(format!("{error:#}").contains("unknown"), "{error:#}");
}

// ---- DI-level supervision (Inc 2 prerequisite) -----------------------
//
// The combinator's terminal latch is correct and stays. These tests pin
// BOTH halves of the let-it-die ruling: unsupervised, a dead stream is
// permanently dead (and that is what the latch is *for*); supervised, the
// DI seam rebuilds it and the fold-equality contract holds again after the
// restart, because a fresh subscription re-seeds through the same
// `MapDiff::Replace` boot path.
mod supervision {
    use std::future::Future;
    use std::pin::Pin;
    use std::sync::atomic::AtomicI64;
    use std::sync::atomic::Ordering as AtomicOrdering;

    use tokio::sync::mpsc::UnboundedReceiver;

    use super::*;
    use crate::StorageEntity;
    use crate::Value;
    use crate::live_data::LiveData;
    use crate::live_data::supervision::MAX_RESTARTS_IN_WINDOW;
    use crate::live_data::supervision::Supervised;
    use crate::live_data::supervision::run_supervised;
    use crate::streaming::Change;
    use crate::streaming::ChangeOrigin;

    /// The reference authority behind an injectable fault gate.
    ///
    /// Every authority method passes the same gate, so a failure can be
    /// armed mid-sequence without knowing which read the combinator will
    /// issue next — which is the point: production faults are not
    /// method-selective either.
    struct FlakyAuthority {
        inner: TestAuthority,
        /// Calls still served normally before failing starts.
        healthy_calls: AtomicI64,
        /// Calls that fail once `healthy_calls` is spent.
        failures_left: AtomicI64,
    }

    impl FlakyAuthority {
        fn new(tree: Arc<Mutex<Tree>>) -> Self {
            Self {
                inner: TestAuthority::new(tree),
                healthy_calls: AtomicI64::new(i64::MAX),
                failures_left: AtomicI64::new(0),
            }
        }

        /// Serve `healthy` more calls, then fail the next `failures`.
        fn arm(&self, healthy: i64, failures: i64) {
            self.healthy_calls.store(healthy, AtomicOrdering::Relaxed);
            self.failures_left.store(failures, AtomicOrdering::Relaxed);
        }

        fn gate(&self) -> Result<()> {
            if self.healthy_calls.fetch_sub(1, AtomicOrdering::Relaxed) > 0 {
                return Ok(());
            }
            if self.failures_left.fetch_sub(1, AtomicOrdering::Relaxed) > 0 {
                anyhow::bail!("injected authority fault");
            }
            Ok(())
        }
    }

    #[async_trait]
    impl HomeAuthority<String> for FlakyAuthority {
        type Memo = ();

        async fn locate(&self, id: &str, m: &mut ()) -> Result<Option<Placement<String>>> {
            self.gate()?;
            self.inner.locate(id, m).await
        }
        async fn children_of(&self, parent: &str, m: &mut ()) -> Result<Vec<String>> {
            self.gate()?;
            self.inner.children_of(parent, m).await
        }
        async fn subtree_of(&self, id: &str, m: &mut ()) -> Result<Vec<String>> {
            self.gate()?;
            self.inner.subtree_of(id, m).await
        }
        async fn locate_batch(
            &self,
            ids: &[String],
            m: &mut (),
        ) -> Result<BTreeMap<String, Placement<String>>> {
            self.gate()?;
            self.inner.locate_batch(ids, m).await
        }
    }

    // ---- a real feed, so the restart re-seeds the way production does --

    fn test_feed() -> Arc<LiveData<Item>> {
        LiveData::new(
            vec![],
            |r: &StorageEntity| match r.get("id") {
                Some(Value::String(s)) => Ok(s.clone()),
                other => anyhow::bail!("test row has no string id: {other:?}"),
            },
            |r: &StorageEntity| match r.get("content") {
                Some(Value::Integer(i)) => Ok(Arc::unwrap_or_clone(arc(*i as u8))),
                other => anyhow::bail!("test row has no integer content: {other:?}"),
            },
        )
    }

    fn feed_remove(feed: &LiveData<Item>, key: &str) {
        feed.apply_changes(vec![Change::Deleted {
            id: key.to_string(),
            origin: ChangeOrigin::Local {
                operation_id: None,
                trace_id: None,
            },
        }]);
    }

    /// Mirror one generated `MapDiff` into the real feed.
    ///
    /// `Replace`/`Clear` are expressed as removals plus inserts — the feed
    /// exposes no bulk swap, and the resulting *state* is identical. The
    /// atomicity of a real `Replace` is pinned separately by
    /// `replace_retracts_every_retained_entry_before_reseeding`.
    fn apply_to_feed(feed: &LiveData<Item>, diff: MapDiff<String, Arc<Item>>) {
        let live: Vec<String> = feed.read().keys().cloned().collect();
        match diff {
            MapDiff::Insert { key, value } | MapDiff::Update { key, value } => {
                feed.insert(key, value)
            }
            MapDiff::Remove { key } => feed_remove(feed, &key),
            MapDiff::Clear {} => {
                for k in live {
                    feed_remove(feed, &k);
                }
            }
            MapDiff::Replace { entries } => {
                let keep: BTreeSet<String> = entries.iter().map(|(k, _)| k.clone()).collect();
                for k in live {
                    if !keep.contains(&k) {
                        feed_remove(feed, &k);
                    }
                }
                for (k, v) in entries {
                    feed.insert(k, v);
                }
            }
        }
    }

    /// Drive the supervisor future as far as it can go synchronously.
    ///
    /// The synthetic authority and the unbounded channel are always ready,
    /// so one poll drains everything the feed currently holds and returns
    /// `Pending` exactly when the source is empty. `true` means the
    /// supervisor finished — it gave up, or the source is gone.
    fn pump<F: Future<Output = ()>>(fut: &mut Pin<Box<F>>) -> bool {
        let waker = futures::task::noop_waker();
        let mut cx = Context::from_waker(&waker);
        fut.as_mut().poll(&mut cx).is_ready()
    }

    type Emission = Supervised<HomedDiff<String, Item>>;

    fn take(rx: &mut UnboundedReceiver<Emission>) -> Vec<Emission> {
        let mut out = Vec::new();
        while let Ok(item) = rx.try_recv() {
            out.push(item);
        }
        out
    }

    /// Fold supervised emissions, honouring `Reset` as "drop all derived
    /// state" — the consumer contract the DI seam implements.
    fn fold_supervised(folded: &mut Folded, items: Vec<Emission>) -> usize {
        let mut resets = 0;
        for item in items {
            match item {
                Supervised::Reset => {
                    resets += 1;
                    folded.clear();
                }
                Supervised::Diff(d) => fold_emitted(folded, vec![Ok(d)]),
            }
        }
        resets
    }

    fn reference(tree: &Arc<Mutex<Tree>>) -> BTreeMap<String, Vec<String>> {
        tree.lock().unwrap().naive_recompute()
    }

    fn observed(folded: &Folded, tree: &Arc<Mutex<Tree>>) -> BTreeMap<String, Vec<String>> {
        let t = tree.lock().unwrap();
        reconstruct(folded, &t)
            .into_iter()
            .filter(|(_, v)| !v.is_empty())
            .collect()
    }

    /// Seed the root page into both the model and the feed.
    fn seed_root(tree: &Arc<Mutex<Tree>>, feed: &LiveData<Item>) {
        tree.lock().unwrap().live.insert(ROOT.into());
        feed.insert(ROOT.into(), arc(0));
    }

    fn step(tree: &Arc<Mutex<Tree>>, feed: &LiveData<Item>, op: &Op) {
        let diff = {
            let mut t = tree.lock().unwrap();
            to_diff(&mut t, op)
        };
        if let Some(diff) = diff {
            apply_to_feed(feed, diff);
        }
    }

    // ---- (b) the red premise: unsupervised, death is terminal ---------

    /// Without supervision an authority fault kills the derived stream for
    /// good: the `Err` surfaces, the stream ends, and every subsequent
    /// edit is silently absent from the fold.
    ///
    /// This is the latch working as designed — and exactly why recovery
    /// cannot live inside the combinator.
    #[test]
    fn unsupervised_stream_death_is_terminal() {
        let tree = Arc::new(Mutex::new(Tree::new()));
        let authority = Arc::new(FlakyAuthority::new(tree.clone()));
        let (tx, rx) = futures::channel::mpsc::unbounded::<MapDiff<String, Arc<Item>>>();
        let mut stream = Box::pin(home_diffs(rx, authority.clone(), stated));

        tree.lock().unwrap().live.insert(ROOT.into());
        tx.unbounded_send(MapDiff::Insert {
            key: ROOT.into(),
            value: arc(0),
        })
        .unwrap();
        let mut folded: Folded = BTreeMap::new();
        fold_emitted(&mut folded, drain(&mut stream));

        let before = vec![Op::Set {
            k: 0,
            parent: 0,
            after: 0,
            content: 0,
        }];
        for op in &before {
            let diff = to_diff(&mut tree.lock().unwrap(), op).expect("op applies");
            tx.unbounded_send(diff).unwrap();
            fold_emitted(&mut folded, drain(&mut stream));
        }
        assert_eq!(observed(&folded, &tree), reference(&tree));

        authority.arm(0, 1);
        let killer = Op::Set {
            k: 1,
            parent: 0,
            after: 1,
            content: 0,
        };
        let diff = to_diff(&mut tree.lock().unwrap(), &killer).expect("op applies");
        tx.unbounded_send(diff).unwrap();
        let dying = drain(&mut stream);
        assert!(
            dying.iter().any(|d| d.is_err()),
            "the authority fault must surface as an Err item, not be swallowed: {dying:?}"
        );

        // The stream is now *gone*, not merely idle: `drain` above consumed
        // its terminal `None`, which drops the accumulator and with it the
        // combinator's half of the feed. A post-mortem edit cannot even be
        // delivered — strictly stronger than "emits nothing further".
        let after = Op::Set {
            k: 2,
            parent: 0,
            after: 2,
            content: 0,
        };
        let diff = to_diff(&mut tree.lock().unwrap(), &after).expect("op applies");
        assert!(
            tx.unbounded_send(diff).is_err(),
            "the dead combinator must have dropped the feed subscription"
        );

        assert_ne!(
            observed(&folded, &tree),
            reference(&tree),
            "with no supervisor the holder is permanently behind the authority — this is \
                 the gap the DI supervisor closes"
        );
    }

    // ---- (c)+(d) the supervisor restarts and converges again ----------

    /// A mid-sequence authority fault kills the stream; the supervisor
    /// rebuilds it, the consumer drops its derived state on `Reset`, and
    /// the fold matches the authority again — including the edits that
    /// landed while the old stream was dying.
    #[test]
    fn supervisor_respawns_and_fold_equality_holds_after_restart() {
        let tree = Arc::new(Mutex::new(Tree::new()));
        let authority = Arc::new(FlakyAuthority::new(tree.clone()));
        let feed = test_feed();
        seed_root(&tree, &feed);

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Emission>();
        let stream_feed = feed.clone();
        let stream_authority = authority.clone();
        let mut supervisor = Box::pin(run_supervised(
            "test-home-by",
            move || stream_feed.home_by(stream_authority.clone(), stated),
            tx,
            |_, _, _| panic!("must not give up on a single transient fault"),
            tokio_util::sync::CancellationToken::new(),
        ));

        let mut folded: Folded = BTreeMap::new();
        assert!(!pump(&mut supervisor));
        let boot_resets = fold_supervised(&mut folded, take(&mut rx));
        assert_eq!(
            boot_resets, 1,
            "boot must go through the same Reset the restart does"
        );

        for op in &reorder_ops() {
            step(&tree, &feed, op);
            assert!(!pump(&mut supervisor));
            fold_supervised(&mut folded, take(&mut rx));
        }
        assert_eq!(observed(&folded, &tree), reference(&tree));

        // Kill it mid-sequence, then keep editing: the restart must pick up
        // the state as it stands, not as it stood at the moment of death.
        authority.arm(0, 1);
        step(
            &tree,
            &feed,
            &Op::Set {
                k: 3,
                parent: 0,
                after: 3,
                content: 1,
            },
        );
        step(&tree, &feed, &Op::PageToggle { k: 1 });
        assert!(!pump(&mut supervisor));
        let restarts = fold_supervised(&mut folded, take(&mut rx));

        assert_eq!(
            restarts, 1,
            "the dead stream must be respawned exactly once"
        );
        assert_eq!(
            observed(&folded, &tree),
            reference(&tree),
            "after the restart the fold must equal the authority again — the fresh \
                 subscription re-seeds through the same Replace the boot path uses"
        );

        // And it keeps converging afterwards: the restarted incarnation is
        // a full participant, not a one-shot snapshot.
        step(&tree, &feed, &Op::Reorder { k: 2, after: 0 });
        assert!(!pump(&mut supervisor));
        assert_eq!(fold_supervised(&mut folded, take(&mut rx)), 0);
        assert_eq!(observed(&folded, &tree), reference(&tree));
    }

    // ---- (e) bounded restarts, then the give-up seam ------------------

    /// An authority that never recovers must not be retried forever: after
    /// `MAX_RESTARTS_IN_WINDOW` restarts the supervisor stops and calls the
    /// give-up seam exactly once.
    #[test]
    fn persistent_failure_exhausts_the_restart_budget_and_escalates() {
        let tree = Arc::new(Mutex::new(Tree::new()));
        let authority = Arc::new(FlakyAuthority::new(tree.clone()));
        let feed = test_feed();
        seed_root(&tree, &feed);

        let gave_up = Arc::new(Mutex::new(Vec::<(u32, String)>::new()));
        let recorder = gave_up.clone();

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Emission>();
        let stream_feed = feed.clone();
        let stream_authority = authority.clone();
        let mut supervisor = Box::pin(run_supervised(
            "test-home-by",
            move || stream_feed.home_by(stream_authority.clone(), stated),
            tx,
            move |_, restarts, err| {
                recorder
                    .lock()
                    .unwrap()
                    .push((restarts, format!("{err:#}")));
            },
            tokio_util::sync::CancellationToken::new(),
        ));

        // Every boot fails from here on.
        authority.arm(0, i64::MAX);
        assert!(
            pump(&mut supervisor),
            "a permanently failing authority must exhaust the budget and finish, not spin"
        );

        let calls = gave_up.lock().unwrap();
        assert_eq!(calls.len(), 1, "the give-up seam fires exactly once");
        assert_eq!(calls[0].0, MAX_RESTARTS_IN_WINDOW + 1);
        assert!(
            calls[0].1.contains("injected authority fault"),
            "the give-up seam must carry the underlying cause: {}",
            calls[0].1
        );

        // One Reset per incarnation: the boot plus each restart. After the
        // budget is spent nothing further is emitted.
        let resets = take(&mut rx)
            .into_iter()
            .filter(|e| matches!(e, Supervised::Reset))
            .count();
        assert_eq!(resets as u32, MAX_RESTARTS_IN_WINDOW + 1);
    }

    /// The give-up path must leave `HomeByProgress` DOWN.
    ///
    /// A restart hides a stuck flag — the fresh incarnation lowers the
    /// shared handle before it parks — so the only way to observe it is to
    /// spend the budget and have no next incarnation. A flag left raised
    /// there is permanent for the process: every later settle sees activity
    /// forever and reports "projections did not reach a combined fixed
    /// point" instead of the write-back degradation that actually happened.
    #[test]
    fn the_give_up_path_lowers_the_fold_flag() {
        let tree = Arc::new(Mutex::new(Tree::new()));
        let authority = Arc::new(FlakyAuthority::new(tree.clone()));
        let feed = test_feed();
        seed_root(&tree, &feed);

        let progress = Arc::new(HomeByProgress::default());
        let (tx, _rx) = tokio::sync::mpsc::unbounded_channel::<Supervised<Homed<String, Item>>>();
        let stream_feed = feed.clone();
        let stream_authority = authority.clone();
        let stream_progress = progress.clone();
        let mut supervisor = Box::pin(run_supervised(
            "test-home-by",
            move || {
                stream_feed.home_by_with_progress(
                    stream_authority.clone(),
                    stated,
                    stream_progress.clone(),
                )
            },
            tx,
            |_, _, _| {},
            tokio_util::sync::CancellationToken::new(),
        ));

        authority.arm(0, i64::MAX);
        assert!(
            pump(&mut supervisor),
            "a permanently failing authority must exhaust the budget and finish"
        );

        assert!(
            !progress.is_folding(),
            "the fold reported itself in flight after the supervisor gave up — nothing will \
                 ever lower it again, so every later settle would burn its whole budget and \
                 blame convergence for a write-back that is simply dead"
        );
    }

    // ---- (f) recovery at EVERY fault position -------------------------

    /// Boot, then replay `ops` through a supervised `home_by`, optionally
    /// arming a single transient authority fault at the given
    /// authority-call index. Every authority method shares the gate, so the
    /// index selects a position in the call sequence without naming a
    /// method — the accumulator state at that position is whatever the
    /// combinator happened to be doing.
    ///
    /// Returns the number of authority calls the gate let through, the
    /// number of `Reset` markers the consumer saw, and the folded holder
    /// beside the model it must equal.
    fn drive_supervised(
        ops: &[Op],
        fault_at: Option<usize>,
    ) -> (usize, usize, Folded, Arc<Mutex<Tree>>) {
        let tree = Arc::new(Mutex::new(Tree::new()));
        let authority = Arc::new(FlakyAuthority::new(tree.clone()));
        let feed = test_feed();
        seed_root(&tree, &feed);
        if let Some(at) = fault_at {
            authority.arm(at as i64, 1);
        }

        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<Emission>();
        let stream_feed = feed.clone();
        let stream_authority = authority.clone();
        let mut supervisor = Box::pin(run_supervised(
            "test-home-by",
            move || stream_feed.home_by(stream_authority.clone(), stated),
            tx,
            |_, restarts, err| {
                panic!(
                    "one transient fault must never exhaust the restart budget — gave up \
                         after {restarts} restarts: {err:#}"
                )
            },
            tokio_util::sync::CancellationToken::new(),
        ));

        let mut folded: Folded = BTreeMap::new();
        let mut resets = 0;
        assert!(!pump(&mut supervisor), "the supervisor died during boot");
        resets += fold_supervised(&mut folded, take(&mut rx));

        for op in ops {
            step(&tree, &feed, op);
            assert!(
                !pump(&mut supervisor),
                "the supervisor stopped mid-sequence at {op:?}"
            );
            resets += fold_supervised(&mut folded, take(&mut rx));
        }
        assert!(
            !pump(&mut supervisor),
            "the supervisor stopped at quiescence"
        );
        resets += fold_supervised(&mut folded, take(&mut rx));

        let c = &authority.inner.calls;
        let calls = (Calls::get(&c.locate)
            + Calls::get(&c.children)
            + Calls::get(&c.subtree)
            + Calls::get(&c.batch)) as usize;
        (calls, resets, folded, tree)
    }

    /// Fold-equality after recovery must hold for EVERY fault position, not
    /// just the one a hand-written test happens to pick.
    ///
    /// The position is generated as a fraction of the run's own fault-free
    /// authority-call count — measured by an unarmed dry run of the same op
    /// sequence — so the fault always lands somewhere inside this case's call
    /// sequence instead of falling off the end of a fixed range. That covers
    /// every phase the fault-free run has: the boot `Replace`, each op's
    /// fan-out, the `locate_batch` of a re-seed after a `Replace`/`Clear` op,
    /// and a `subtree_of` inside a page-toggle rehome.
    fn recovers_from_a_fault(
        ops: &[Op],
        fault_pick: usize,
    ) -> std::result::Result<(), TestCaseError> {
        let (calls, _, _, _) = drive_supervised(ops, None);
        prop_assert!(calls > 0, "boot alone must read the authority");
        let fault_at = fault_pick % calls;

        let (_, resets, folded, tree) = drive_supervised(ops, Some(fault_at));

        // The dry run's prefix is identical up to the fault, so a position
        // inside it always fires: boot Reset plus a restart.
        prop_assert_eq!(
            resets,
            2,
            "the fault at authority call {} of {} must kill the stream exactly once and be \
             respawned exactly once",
            fault_at,
            calls
        );
        prop_assert_eq!(
            observed(&folded, &tree),
            reference(&tree),
            "fold diverged from the authority after recovering from a fault at authority call {} \
             of {}; ops = {:?}",
            fault_at,
            calls,
            ops
        );
        Ok(())
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            ..ProptestConfig::default()
        })]

        #[test]
        fn prop_supervised_recovers_from_a_fault_at_any_authority_call(
            ops in prop::collection::vec(op_strategy(), 0..24),
            fault_pick in 0usize..100_000,
        ) {
            recovers_from_a_fault(&ops, fault_pick)?;
        }
    }

    /// Two blocks without a parent are in no document and have no order.
    #[test]
    fn blocks_without_a_parent_recover_from_a_fault_at_the_first_call() {
        let top = |k, after| Op::Set {
            k,
            parent: 6,
            after,
            content: 0,
        };
        recovers_from_a_fault(&[top(2, 0), top(0, 3)], 0).unwrap();
    }

    mod settle_spec;
}
