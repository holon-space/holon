# Subtree Sharing (Loro + Iroh)

Two operations let peers collaborate on a subtree of the global Loro tree:

- `share_subtree(id, retention)` on entity `shared_tree` — extract the subtree
  rooted at `id` into its own `LoroDoc`, replace it locally with a mount node,
  advertise the shared doc over Iroh. Returns a base64 ticket.
- `accept_shared_subtree(parent_id, ticket)` on entity `shared_tree` — pull
  the shared doc from the sharing peer and create a mount node.

A mount never sits under a non-page: it bubbles to the nearest page ancestor
([Model.md](../Architecture/Model.md), Amendment A). Accept puts the mount
under the nearest page of `parent_id` (itself when it is a page), else under
the "Shared with me" root; share puts it under the nearest page of `id`'s
parent, else at the top level. Both responses name that parent in
`placed_under` (`share_subtree`: `null` at the top level).

Both are implemented by `LoroShareBackend` and registered as an
`OperationProvider` by `LoroModule` behind the `iroh-sync` feature flag
(default-on for `holon-loro` and `holon`; off on WASM, where Iroh is
unavailable and docs are local-only).

> ⚠ **This feature is not safe to ship as-is.** A 2026-07 senior review (four
> reviewers, two findings reproduced empirically against loro `1.11.1`) found
> **five blockers**, two of them privacy/data-loss with live prod callers. See
> [Blockers](#blockers-must-fix-before-any-real-share) before enabling sharing
> for real vaults. The design below is otherwise sound; the blockers are
> fixable without redesign.

> ✅ **Status:** B1, B2, B4 and B5 are **fixed**. B3 is **half fixed, and the
> half that works is what makes it dangerous**: text and property writes are
> mount-aware and replicate to the peer, while `create` and `delete` write to
> the global doc and never leave the device, silently. A share therefore looks
> healthy under editing and diverges permanently the moment anyone adds or
> removes a block. See
> [B3](#b3--structural-writes-go-to-the-global-doc-and-never-reach-the-peer)
> and
> `docs/Testing/bugfunnel/entries/2026-09-02-structural-edits-in-a-shared-subtree-never-reach-the-peer.md`.
>
> Sharing is **not** ready for real vaults, and the reason is correctness, not
> authorization: alongside B3, a shared page loses its `Page` tag and becomes
> unreachable in the UI on both peers
> (`docs/Testing/bugfunnel/entries/2026-09-02-sharing-a-page-drops-its-page-tag-and-it-vanishes-from-both-sidebars.md`).
> The blocker sections below are preserved as the review record; each notes its
> resolution inline.

## Ticket format

JSON, wrapped in URL-safe base64 (no padding). Schema v2:

```json
{
  "v": 2,
  "shared_tree_id": "<uuid>",
  "addr": { /* iroh EndpointAddr */ },
  "alpn": "loro-sync/<shared_tree_id>",
  "capability": "<base64 PSK the acceptor proves in the handshake>",
  "expires_at": <unix seconds>
}
```

`capability` carries the pre-shared secret the sync handshake verifies, and
`expires_at` bounds the ticket's life, so a ticket is a **time-limited** bearer
capability rather than an unbounded one.

`v` lets the schema evolve. Decoders reject other versions loudly
(`ticket.rs`).

## Blockers (must fix before any real share)

Severity-ordered. B1 and B2 are **verified empirically** (✅EXP) against loro
`1.11.1`, not inferred from reading. B1 and B3 have **live production
callers today**.

### B1 — `retention="full"` ships the sharer's ENTIRE vault history, and the UI hardcodes it ✅EXP

`frontends/gpui/src/share_ui.rs` hardcodes
`params.insert("retention", "full")`. `share_subtree` → `extract_subtree`
(`shared_tree.rs`) then exports with `ExportMode::Snapshot`.

Fork-and-prune *deletes* the non-shared sibling nodes, but a **full snapshot
retains the complete oplog** — including every op on those deleted nodes. So
the snapshot the accepter fetches contains the plaintext content and edit
history of **every other page/block in the sharer's vault** that existed at
fork time. ✅EXP: a non-shared block's string appears verbatim in the exported
bytes, and `shared.checkout(pre-prune-frontier)` on the accepter's copy
reconstructs the entire pruned personal tree with content.

**Concrete failure:** user shares one grocery-list block; the recipient greps
the snapshot file (or calls `doc.checkout()`) and reads the user's entire
journal.

**Fix:** default the UI to `"none"`; make `"full"` mean "full history *of the
subtree*" by exporting from a clean doc that replays only the kept subtree's
ops (no sibling oplog). Do not ship any `"full"` path that snapshots the forked
global doc.

### B2 — stable peer-id + debounced/unsynced snapshot saves ⇒ counter reuse ⇒ silent permanent divergence ✅EXP

Each load of a share on a device (share, accept, rehydrate) draws a random
CRDT peer-id, so a stale snapshot loaded after a crash authors under a new id.
Saves are **debounced** and `flush_all` runs only on *graceful* shutdown.

**Sequence (when a load reuses a peer-id):** edit shared doc → sync worker pushes ops `(P, 0..N)` to the peer
→ crash before the debounced save → restart loads a stale snapshot whose VV for
`P` is `< N` → new edits mint `(P, k)` for an already-used counter `k` with
*different* content. ✅EXP: two docs with the same peer-id and divergent ops at
the same counters sync via this exact VV protocol and **both imports return
`Ok` while the docs stay permanently different** — each side's VV claims it
already has the other's ops, so they never converge and nothing errors. Loro
does not detect the collision. The same fires if two processes open one vault
concurrently (the code even anticipates "two rehydration paths got wired up")
or a user re-accepts after wiping local state.

**Fix:** the random peer-id per load closes the counter reuse. Open: fsync the
snapshot before ack'ing any outbound sync, so a peer never holds ops this device
lost.

### B3 — structural writes go to the global doc and never reach the peer

⚠ **Half fixed, and the working half hides the broken half.**

Reads follow mount nodes into the shared doc (`loro_backend.rs` mount
traversal). Writes split two ways:

| Write | Doc it lands in | Reaches the peer |
|---|---|---|
| `insert_text` / `delete_text` / `set_field` / `set_state` | shared | yes, seconds |
| `create` / `delete` | global | **no, ever** |

Text and property writes resolve the owning shared doc through the mount
registry (`shared_trees`, `loro_block_operations.rs`) and replicate
correctly in both directions.

`create` never consults that registry. `loro_block_operations.rs`
pins the global doc outright:

```rust
// All blocks live in the single global tree
let doc_id = String::new();
```

That comment does not hold once a subtree is shared. `parent_id` is in hand at
that point and is exactly the key that identifies the owning shared doc.
`find_doc_for_block` (`loro_block_operations.rs`) discards its id
argument and always returns the global backend, so deletes take the same wrong
route.

The consequence is silent permanent divergence: a block added on one device
stays on that device, a block deleted on one device stays alive on the other,
and neither app logs anything. Measured on two live peers, macOS desktop and
Android, in `docs/Testing/bugfunnel/entries/2026-09-02-structural-edits-in-a-shared-subtree-never-reach-the-peer.md`
— including the on-disk proof that a created node sits in `holon_tree.loro`
and is absent from `shares/<id>.loro`.

**Fix:** route `create` by its `parent_id` and the structural ops by their
target id through the same mount registry the text writes already use, so one
resolution step serves every operation. Add a cross-peer convergence invariant
first: a single-instance test cannot see this, because the instance reads back
exactly what it wrote.

✅ **Resolved.** Content writes were routed first; **structural** writes
(create, delete, move) followed on 2026-09-02, after a two-instance dogfood
found them still landing in the global doc. The remaining hole was the MOUNT as
a parent: after a share the page the UI navigates to *is* the mount, so every
create a user drove on a shared page carried the mount's id. `ParentRoute` /
`route_through_mount` in `loro_backend.rs` now resolve a mount parent to its
share's doc with the shared root as the effective parent, and `list_children`
answers for the mount the same way; a mount whose share doc is not loaded is a
loud `Err` naming block and share, never a global write. Covered by
`create_under_mount_node_lands_in_shared_doc`,
`list_children_of_the_mount_lists_the_shared_roots_children`, and the P-STRUCT
oracle in the subtree-share PBT.

**A structural edit merged against a concurrent one converges** — decision D70,
fixed upstream by loro `ddc47ecc` and taken through the fork rebase and the pin
bump. Pinned by
`structure_merged_against_a_concurrent_op_converges_on_a_shallow_share`, and the
share PBT drives concurrent structural authors on both peers again.

### B4 — remote-triggered panic + oversized-frame deadlock in the wire framing

`iroh_sync_adapter.rs`: `assert!(len <= MAX_MSG_SIZE, ...)`. Any peer can
send a 4-byte length `> 10 MiB` and **panic the accept task** — a remote crash
primitive in an `assert!`, not a `Result`. And `write_framed` never checks
`MAX_MSG_SIZE` while the fallback path deliberately sends **full snapshots**;
with B1's whole-vault snapshot easily exceeding 10 MiB, the sender writes a
frame the receiver is guaranteed to reject → that share can never sync again
(panic on one side, hang in `drain_until_eof` on the other). `(data.len() as
u32)` also truncates silently ≥ 4 GiB.

**Fix:** return a loud `Err` on oversize (both read and write sides); raise or
negotiate the cap; and add the acceptor timeout below (B5-adjacent).

**Resolution:** fixed. An update travels in parts, and a length over the limit
is a typed error on both sides (see
[Sync](../Architecture/Sync.md), "One exchange, its parts and its limits").

### B5 — no authorization on the accept path; no acceptor timeouts

The incremental acceptor (`sync_doc_handle_connection`) checks **no** peer
allowlist, **no** pre-shared secret, and — unlike the legacy `accept_sync` —
does not even re-verify the ALPN inside the handler. QUIC + iroh node-key TLS
authenticate the *channel* (bytes encrypted, node-id bound) but there is zero
*authorization*: any peer that knows the `shared_tree_id` (it is in the ticket
→ the ALPN) and can reach a live `EndpointAddr` is a full read/write sync peer.
And there are **no timeouts** on the acceptor — the initiator is wrapped in
`CONNECT_TIMEOUT` at its call sites, but every `read_framed` /
`drain_until_eof` / `conn.closed().await` in the accept-loop is an unbounded
wait (trivial slowloris: send a 4-byte length, then stall).

**Resolution:** fixed. The ticket carries a `capability` pre-shared secret that
the handshake verifies, and an `expires_at` that bounds its life (see
[Ticket format](#ticket-format)); the acceptor re-checks the ALPN inside the
handler and every acceptor await is timeout-bounded.

## Threat model

**A ticket is a bearer capability.** Anyone who obtains it can read and write
the shared subtree until the share is dropped (see B5 — there is no authz layer
inside the sync handler). Because relay and discovery are **disabled**
(`RelayMode::Disabled`), an attacker also needs a routable socket address for
the sharing device — the ticket's `addr`, or one leaked via `remember_peer`
into the `.peers.json` sidecar. This raises the bar in practice but is not a
security boundary: LAN addresses are observable and are persisted to disk.

The own-device pairing invite is not a bearer admission: a device that
presents it reaches PENDING only, and a human confirms it on the founding
device ([ADR 0033 §9](../adr/0033-own-device-pairing-whole-store-replication.md)).

Phase 1 assumes the ticket travels over a trusted channel (iMessage, Signal,
in-person QR scan). UIs that generate a ticket **must** surface a warning that
the ticket should not be posted publicly — **and**, until B1 is fixed, that the
recipient can read the sharer's entire vault history.

### Integrity: SQL projection id collision ✅FIXED

An accepted shared doc is projected into the recipient's SQL `block` table
(`project_descendants_to_sql` + `spawn_projection_worker`), keyed by the
**block ids chosen by the remote sharer**. Shared and locally-authored content
share one id space in one table, distinguished only by a `shared-tree-id`
property. Initial projection uses `create` (an UPSERT), guarded by the collision
check below — and the **ongoing** worker emits `update`/`delete`
via `diff_snapshots_to_ops`. A sharer who knows/guesses a recipient id (e.g. a
well-known seed like `block:journals`) could later mutate a node with that id in
the shared doc and the diff would `update`/`delete` the recipient's own row.
Ids are random UUIDs, so accidental collision is negligible; the risk was a
*deliberate* one.

**Fix (this PR):** rather than the recommended id-namespacing (which would
ripple into the B3 write-routing/rendering that keys off the raw stable id),
both projection paths now enforce an **ownership guard** via
`first_local_collision`. The recipient's global Loro tree is the authority for
local block identity (SQL is projected from it), and a shared subtree's
descendants are pruned from the global tree on share — so under honest
operation no projected id is alive in the global tree. Any projected op whose
id **is** alive in the global tree is therefore a shadow attempt: the initial
projection **rejects the whole accept** loudly, and the ongoing worker
**refuses the op**, emits `Condition::ForeignIdCollision` (red banner), and
freezes the projection watermark so no clobbering write reaches SQL. Covered by
`projection_worker_refuses_local_id_collision`. Residual (deferred): collisions
between two *different* shared docs' ids are not yet guarded (both are foreign);
only shared-vs-local shadowing is closed here.

## Peer-id source

A random `u64` per load of a share on a device (`fresh_peer_id`,
`loro_share_backend.rs`). It is not a device identity: the iroh endpoint key is.
Two loads that draw one id hit B2, at a chance of 2^-64 per pair.

## Device endpoint

A device serves and syncs its shares from one iroh endpoint, bound with the
device key (`iroh_advertiser.rs`); the pairing dial has its own. Each served
share adds its ALPN `loro-sync/<shared_tree_id>` to the endpoint, and the accept
loop gives a connection to the share that its ALPN names. A peer that offers the
ALPN of a share that is not served fails at the TLS handshake. Sync dials go out
from the same endpoint, so a peer always sees the device key.

- The endpoint binds at the first served share or the first dial. It closes
  when no share is served and no dial for an unserved share runs.
- A drop of one share ends only the connections of that share, and returns
  after the tasks of that share have ended.
  The drop of the last share closes the endpoint, so it also waits for work of
  other shares that still ends. An error of that work is not an error of the
  drop: the log names it with its share.
- After `close_all` a dial fails with "endpoint stopped"; only a new start
  binds again.
- The device port is in the file `.device.port` of the shares directory. The
  next bind uses it again. If
  that port is taken, the endpoint binds another port, logs a warning and
  stores the new port.

## Device key custody

The device secret lives in the OS keychain, service `space.holon.device-key`,
account `device/<first 16 hex of blake3(canonical storage dir)>`
(`device_key_custody.rs`). Nothing under the vault holds it. A `device.key` or
`device.key.tmp` left under the storage dir is removed unread at boot and the
removal is disclosed: the device has a new identity and must be paired again.
The session picks the keychain by the same rule as the integration secrets
(`holon_secrets::SecretsBackend::from_env`, parsed once at boot); a test boot
injects an in-memory store and makes no machine-keychain attempt.

The key loads off the boot path, in the device-key net
(`holon-loro-wiring/src/device_key_net.rs`). Shares load and stay editable
while it runs; the network legs (advertise, sync, pairing) start once the
identity exists, and until then return "sharing is off: the device key is not
available (<why>)". An absent entry is created without asking. An entry that
holds no 32-byte key raises `DeviceKeyCorrupt`: only the user's confirmation in
the desktop app creates a new key, after the old bytes are stored and read back
under `<account>.unreadable-<stamp>`. A keychain that cannot be read raises
`DeviceKeyUnavailable` and offers a retry of the load; nothing is written.
A new key is a new device identity: paired peers and share rosters must pair or
enroll it again.

Known limit: the account follows the storage dir, so a moved vault looks up a
new account, mints a new identity and orphans its old keychain entry.

The share secrets (the capability per share, service
`space.holon.share-capability`, and the owner key, service
`space.holon.owner-identity`) go to the store the session's secrets setting
chose. Every load, store and forget of them runs in the share-credential net
(`holon-loro-wiring/src/share_credential_net.rs`); the share backend reaches
them only through the `ShareCredentialPort` it implements:

```text
CredentialRequest --CredentialCall (auto, effectful, blocking thread)--> CredentialDone | CredentialFailed
CredentialDone | CredentialFailed --(taken by the awaiting caller)
```

Each call is its own subject. A call in flight for longer than
`KEYCHAIN_SLOW` (2 s) shows `share-waiting-on-keychain` for its subject until
its outcome lands; the call is never cut short, so a keychain access prompt
can take as long as the user needs. An Err reaches the op with the service and
account named.

## Mount nodes

A mount node is an ordinary tree node carrying three metadata keys:
`mount_kind="shared_tree"`, `shared_tree_id`, and `shared_root`. `is_mount_node`
trusts the `mount_kind` string alone; `read_mount_info` parses `shared_root`
with no existence or ownership check. A synced-in remote can therefore stamp
these keys onto any node and it becomes a "mount" pointing at an arbitrary
`shared_tree_id`. It cannot re-parent the global root (a mount is a leaf
reference), but any code that *follows* mounts will chase a forged id. Treat
mount metadata as untrusted on the read side. Malformed `shared_root` currently
**vanishes silently** (`.ok()?` / `_ => None`, `shared_tree.rs`)
instead of surfacing corruption — against the repo's "fail loud" rule.

**A mount is a placement record, not a block** (D198.a, Overlay proposal
increment 1 — [docs/Proposals/Overlay-2026-09-23.md](../Proposals/Overlay-2026-09-23.md)).
Its parent and sibling position are this device's data: where the shared
subtree hangs here.

- **Page share.** The shared page `P` keeps its identity on every peer: one SQL
  row with `id = P`, `parent_id`/`sort_key` from the mount, every other field
  (title, tags, properties, `#+TODO` keywords) from `P` in the shared doc. `P`'s
  children keep parent `P`. No row carries the mount's id. The Loro authority
  answers the same: `get_block(P).parent_id` is the mount's parent, and
  `list_children(mount parent)` lists `P`.
- **Block share.** The mount projects as a synthetic container page
  (`Shared tree (<id>)`, tagged `Page`, `share-role: mount`) and the shared
  block hangs under it.
- **Moving a shared page** (`move_block` / `update_block_position` /
  `update_parent_id` on `P`) moves the mount in the global doc and never writes
  the shared doc, so a recipient's placement never reaches the owner. The
  share's projection worker is woken by global-doc commits too, so the move
  reaches `P`'s row.
- **The share kind is fixed when the share is made.** `share_subtree` reads
  the root's `Page` tag once and records the kind in the shared doc (map
  `share`: `kind`, and `root` for a page share). Each device copies it onto its
  mount (`kind`, `root`), with its side of the share (`mount_role`:
  `owner` / `recipient`). The projection and the authority read the mount's
  record, never the root's current tag: an owner who later removes `Page` from
  `P` changes a field of `P`, not how any device places it. A mount made before
  the record existed gets its kind at rehydration (the shared record, else the
  tag, read that once); its role cannot be recovered.
- **A share is known by its handle**: the page `P` for a page share, the
  container row for a block share. `unshare` takes the handle (the mount id of a
  page share is internal and refused); `accept_shared_subtree` returns it as
  `handle`; the pairing refusal (D73.a) names each share by it.
- **A recipient's delete of `P` leaves the share** (bare `delete`,
  `delete_subtree` or any other route that reaches the authority): the mount,
  the loaded shared doc, the workers, the projected rows and the local snapshot
  go, and a `left-shared-page` notice says so. The shared doc is never written,
  so the owner's page is unchanged. An owner's delete of `P` revokes the share
  (below). A mount without a recorded role refuses the delete and names
  `unshare`, which keeps the lines (next point); then the page can be deleted.
- **An owner's `unshare` keeps the page.** The lines go back into the main
  document at the place of the mount, with their ids, content, marks,
  properties and order, and only the connection ends. The guests keep their
  copy and get no more edits. An edit of a guest that did not reach the owner
  before the end is not in the owner's page. A block share whose root was
  deleted has no line to keep; one with several roots keeps the lines of each.
  - A recipient's `unshare` leaves the share, as its delete of `P` does.
  - A mount without a recorded role ends like the owner's: the lines stay, and
    a `kept-page-of-unknown-sharer` notice says that Holon does not know who
    shared the page first.
  - An owner's `unshare` is refused while the file of the page is held, because
    the exits of a hold work only on a shared page. The error names the page,
    the hold and its exits, and nothing changes. After an exit it works. The
    question comes before the first step and again before the last pass of the
    share's projection; a hold that begins after that is not seen. A recipient's
    `unshare` and a delete do not ask.
  - It is refused in the same way while Holon cannot read the page's file, for
    example because of a syntax error: the error gives the reason, and `unshare`
    works after the file is corrected.
- **Every delete that removes a mount goes through the share's exit**: a delete
  of the mount by its own id, of any block above it, or of the page it places,
  for either share kind and on either side. A recipient leaves the share, as
  above. An owner's delete ends the share and destroys the page on this device
  (only `unshare` keeps it), and a `deleted-shared-page` notice says its
  recipients lose it. The delete is irreversible (no undo, no
  redo). `LoroBackend::delete_exiting_shares` checks what can refuse before the
  first exit; an error after an exit names the shares already exited.
  `LoroBackend::delete_block` refuses every other removal of a mount.
- **A share never holds another share.** `share_subtree` refuses a block that
  is or holds a mount; a mount lives in the global tree only.
- **One placement per share per device.** A second `accept_shared_subtree` of
  a share this device already mounts is refused, naming the share's handle:
  before any network work, and again inside the write transaction that creates
  the mount, so two concurrent accepts of one ticket place it once.
- **The global Loro→SQL projection skips mount nodes**, and its full reseed
  leaves alone exactly the rows of the shares loaded right now: every live node
  of each registered shared doc, plus each block share's container row. A
  `shared-tree-id` property protects nothing — it is drawer data a file can
  carry — so a stale stamp, a pre-D198.a mount row, and the rows of a share
  that did not load (or whose doc lost the node) are reconciled away.
- **The editor's cell route follows mounts too** (`BlockCellRegistry::with_shared_trees`):
  structural ops that reach the authority through it (`move_block`,
  `delete_subtree`) land in the share, not in a SQL-only write.
- The org file of a page share is `P`'s own; the ingest guard
  (`is_registered_mount`) recognizes it by `P`'s id, recorded on the mount.

Covered by `share_page_keeps_the_pages_identity`,
`accept_page_keeps_the_pages_identity_and_places_it_locally`, the page-share
tests beside them (R1–R7 of the increment-1 review), `loro_projection_share_rows`
and the two-instance keystone transitions `SharePage` / `MovePlacedRoot` /
`DeletePlacedRoot` (`inv-share-mount-carries-page-identity`,
`inv-overlay-placement-local`).

**Sibling position is not preserved.** `commit_share_prune` deletes the subtree
and `create_mount_node` appends a fresh node at the end of the parent's child
list, so the mounted content jumps to the bottom of its siblings. Preserve the
original fractional index. An owner's `unshare` puts the lines where the mount
stands then, so it does not bring back the position from before the share.

## End-to-end flow

```text
A                                   B
|-- share_subtree(block_X) ---\    |
|     fork + extract subtree  |    |
|     save shared snapshot    |    |   ⚠ not fsync'd before ack (B2)
|     prune source + mount    |    |   ⚠ no lock vs concurrent edits (see below)
|     save_all global doc     |    |
|     register + workers      |    |   ⚠ sharer never projects subtree→SQL (MAJOR)
|     serve on device endpoint|    |
\---> returns ticket          |    |   ⚠ later failures don't roll back the prune (MAJOR)
                              v    |
                             (out-of-band channel — DM, QR, chat)
                              |    |
                              |    v
                              |    accept_shared_subtree(parent_Y, ticket)
                              |      decode ticket
                              |      serve the share on the device endpoint
                              |      sync_doc_initiate — pull state (timeout-bounded)
                              |      save shared snapshot
                              |      create mount node under the nearest
                              |        page of parent_Y, else "Shared with me"
                              |      project the shared subtree into SQL
                              |      register + attach save/sync/projection workers
                              |    <-- returns mount_block_id, placed_under
```

`share_subtree` sequences fork → snapshot-save → prune and claims to do so
"under the same global-doc write lock" — but `collab.doc()` returns a bare
`Arc<LoroDoc>` clone, so nothing serializes the normal write path against the
extract→prune window (**TOCTOU**: an edit landing between fork and prune is
pruned away and never made it into the shared doc). After the exchange, both
sides advertise on `loro-sync/<shared_tree_id>` and either can dial; the
per-share `sync_worker` fires `sync_with_peers` on local commits (debounced).

**Payloads are plaintext.** No encryption is implemented on the shared doc or
the sync channel beyond whatever iroh's transport provides; do not treat a
share as confidential.

**`HistoryRetention::None` shares cannot merge back.** A shallow snapshot
(`HistoryRetention::None`) breaks CRDT lineage — collaborative edits on that
share do not merge back into the personal tree on unmount. This is not a
silent drop: reintegration now fails loudly (see
`none_retention_reintegration_fails_loudly` in
`crates/holon-loro/src/shared_tree.rs`) rather than quietly discarding the
divergent edits. `unshare` does not reintegrate: it copies the current lines of
the share (`subtree_copy.rs`), so it needs no history, and the main document
gets none of the share's.

## Lifecycle & robustness gaps (MAJOR)

- **Teardown exists.** `unshare` and `gc_orphans` are both registered
  operations on entity `tree`, alongside `share_subtree` and
  `accept_shared_subtree`; `list_operations` on that entity returns all four.
  `unshare` takes the share's handle (see "Mount nodes"). A recipient's
  `unshare` and every delete tear down in a
  resurrection-safe order — the shared-doc registration first, under the
  doc's guard, so no write reaches the doc after that point; then the
  per-share workers, so no worker can re-write the snapshot after it is
  deleted; then the share leaves the device endpoint, then the mount node.
  An owner's `unshare` has an order of its own (`unshare_as_owner`), so that the
  page has one home at every moment, also after a crash:
  1. End the network, then the projection worker of the share. One last pass
     brings the share's rows up to date.
  2. Hold the passes of the main projection (`hold_passes`), and take the lines
     home in one write batch, under the write guards of the main document and
     then the share: copy the lines, delete the mount, close and unregister the
     share's document. A writer that still holds that document gets an error.
  3. Save the main document, then project it. The first pass after the hold
     compares every row in SQL. An edit can reach the share after its last
     pass; a pass that looks only at the changes then makes a row that is there
     with other words, and SQL refuses it.
  4. End the saves of the share, then delete its file and its secret.

  A failure of an owner's `unshare` before the end of step 2 leaves the page
  shared, with its network and its projection running again. `ShareEndKeeps.tla`
  checks this order. An owner's bare
  delete of its shared page asks that teardown to refuse, before anything is
  torn down, when the page has a child. `gc_orphans` deletes
  `shares/<id>.loro` and its `.peers.json` sidecar for shares with no
  surviving mount node, and returns the deleted ids; it runs only when invoked,
  and any confirmation gate belongs to the UI.
- **Destructive-then-`Err` paths.** After the prune commits, failures in
  `save_all` / `start_advertising_stable` / `Ticket::encode` all return `Err`
  with the subtree already destructively replaced by a mount — the caller is
  told the share failed. Accept mirrors this: it returns `Err` after the mount
  is durable if SQL projection fails, leaving a mount with no registered doc
  and no workers until restart rehydration.
- **Sharer side never projects the subtree into SQL.** `accept` and `rehydrate`
  call `project_*_to_sql`; `share_subtree` calls neither, and the projection
  worker's watermark starts at spawn-time frontiers, so pre-existing content is
  never diffed. Meanwhile the mount commit's outbound diff emits deletes for
  every pruned descendant → on the sharing peer the UI loses the shared subtree
  until the next restart repairs it.
- **Projection failure is invisible.** When `execute_batch_with_origin` fails,
  the worker only `tracing::error!`s — no `ConditionBus` emit (unlike the
  save worker). If the user stops editing, Loro and SQL diverge silently with
  no banner — the exact failure class "fail loud, never fake" targets.
- **`sync_with_peers` swallows every per-peer failure** (`warn!` then
  `Ok(synced)`); "all peers unreachable forever" is a debug non-event.
- ~~**Torn-snapshot race.**~~ FIXED: every publish stages a private
  `<name>.<pid>-<seq>.tmp` (`SharedSnapshotStore::stage_tmp`), so concurrent
  writers of one file no longer share a truncating fd. Pinned by
  `concurrent_snapshot_saves_publish_a_loadable_file`.
- **Blocking fsync on the tokio runtime.** Snapshot/peer/port writes call
  `write_all` + `sync_all` directly (no `spawn_blocking`), including inside
  `share_subtree`'s critical section — an fsync stall freezes an executor
  thread.
- **`spawn_projection_worker` `expect`s the mount URI** parsed from arbitrary
  Loro `STABLE_ID` metadata — one malformed id panics the backend during
  startup rehydration instead of degraded-skipping that one share.

## Concurrency

- **Simultaneous-dial race.** Both peers advertise and both auto-resync on
  commit (`SYNC_DEBOUNCE = 500ms`); nothing assigns initiator vs acceptor role
  per share. If A and B dial each other in the same window you get two
  concurrent handshakes mutating the same `Arc<LoroDoc>` from two tasks; the
  protocol's EOF/close reasoning assumes exactly one initiator. Add a
  tiebreaker (e.g. lower peer-id initiates).
- **No per-doc serialization in the acceptor.** The `RwLock` guards the doc
  *map*, not each doc; two concurrent inbound syncs on one doc are not
  serialized. Loro merge is commutative so state converges, but a delta can be
  computed against a stale `peer_vv` mid-flight. Add a per-doc mutex around
  read-VV → export → import.
- The lock story is otherwise clean: guards are consistently dropped before
  awaits/IO, so there is no deadlock — the problems above are atomicity and
  visibility, not lock ordering.

## Files

- `crates/holon-loro/src/ticket.rs` — ticket encode/decode.
- `crates/holon-loro/src/iroh_advertiser.rs` — the device endpoint; serves every share by ALPN.
- `crates/holon-loro/src/iroh_sync_adapter.rs` — VV-based wire protocol,
  framing, endpoints.
- `crates/holon-loro/src/share_identity.rs` — the device identity slot every network leg needs.
- `crates/holon-loro/src/device_key_custody.rs` — device secret in the OS keychain.
- `crates/holon-loro/src/shared_tree.rs` — fork-and-prune + mount nodes.
- `crates/holon-loro/src/loro_share_backend.rs` — `SubtreeShareOperations`
  trait + impl + `OperationProvider` wiring + SQL projection workers.
- `crates/holon-loro/src/multi_peer.rs` — **proptest reference model only**
  (`DirectSync`/`PeerState`/`GroupState`); no network layer. Currently
  `pub mod` with no `#[cfg(test)]`/feature gate, so it drags `proptest` into
  prod builds of `holon-loro` (see the crate-slicing audit). `SyncBackend` is
  also duplicated verbatim between this file and `iroh_sync_adapter.rs`.
- `frontends/gpui/src/share_ui.rs` — share UI (hardcodes `retention="full"`,
  see B1).
- `crates/holon-loro-wiring/src/loro_module.rs` — DI wiring gated on `iroh-sync`.

## Known gaps (lower severity, previously tracked)

1. **Nested shares only shallowly rejected.** `share_subtree` rejects sharing a
   node that *is* a mount but not a subtree that *contains* one deeper down;
   the inner mount's metadata is copied into the shared doc but its
   `shared_tree_id` isn't in the accepter's store, so that content silently
   vanishes on the accepter. Accepting *into* an already-shared subtree is also
   unguarded. Forbid mounts anywhere in the extracted set, or handle them.
2. **No cross-doc cycle guard.** Mounts reference shared docs by id through an
   external store; nothing prevents A mounting B while B mounts A → unbounded
   traversal.
3. **`unmount` reintegration is a latent vault-wiper** (test-only callers
   today). Reintegration `import`s the shared full snapshot, which per B1
   carries the fork's prune ops (delete root + every sibling) authored by the
   fork's fresh peer with later lamports. ✅EXP: after
   `unmount(_, Some(shared))` both the root and a never-shared sibling are dead
   in the source doc. The existing test only checks the shared block survived.
   Fix before wiring `unmount` to any UI.
4. **`HistoryRetention::Since(Frontiers)`** — not selectable from the string
   param yet; ticket schema extension needed.
5. **Concurrent share of the same block from two devices** — last-writer-wins
   on mount replacement; no property test.
6. **`OperationDispatcher` silently picks the first provider** on an
   `(entity, op_name)` collision. The fresh `shared_tree` entity sidesteps it
   here, but the dispatcher behaviour should become an error.
7. **Shares survive restart via `rehydrate_shared_trees`** (mount nodes are
   authoritative; snapshots + peer sidecars reload). The remaining gap: a
   changed device port partitions peers until this device dials out first.
   `sweep_stale_tmps` removes any `*.tmp` in the shares directory at startup.

## Validation status

Verified against jj workspace `default` @ change `zxpozxzn` / commit
`647c54ff`. All code claims were read directly in that checkout. B1 (history
leak / time-travel) and B2 (duplicate-peer-id silent non-convergence), plus the
`unmount` data loss (gap 3), were **reproduced out-of-tree against loro
`1.11.1`** (the pinned version) — marked ✅EXP. No other workspace matched a
different state; findings are current, not plan drift.

Property tests worth adding (each proves a blocker's fix):
- a `"full"`-retention shared doc, replayed, contains **no** content from
  sibling subtrees (B1);
- a crash between outbound sync and snapshot save does not mint a reused peer
  counter (B2);
- two peers holding one share converge after **every** operation kind, `create`
  and `delete` included, comparing the subtree by `(child id, content,
  properties)` — a shared root's `parent_id` is each peer's own placement
  (its mount's parent), so comparing it reports a false divergence (B3);
- a peer sending a 4-byte length then stalling does not hang the acceptor past
  a timeout, and an oversize length returns `Err` (not panic) (B4/B5);
- `unmount` with reintegration leaves all kept (non-shared) nodes alive
  (gap 3).
