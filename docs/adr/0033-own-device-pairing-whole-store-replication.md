# ADR 0033 — Own-device pairing: whole-store replication with a device-local layout

**Status:** Accepted (D68.b, D71.b, D72.a, D73.a, D75.a ratified by Martin
2026-09-02; D77.b and D78.d ratified 2026-09-03, **implementation in flight**; the device-layer consequence follows
FOLD-scope.a, 2026-10-12)
**Amended 2026-12-03:** §9 (enrollment and removal, holon-work #1671; rulings
REMOVE1671, OWNERKEY1671, CONFIRM1671, RECOVERY1671, SURFACE1671, SEC1670,
RELAYGATE1672, PAIR1618, DEVLIST1691, SELFREC1691)
**Date:** 2026-09-03
**Deciders:** Martin (decision-inbox rulings D68–D78)
**Relates to:**
[ADR 0028](0028-sharing-policy-overlay.md) — container-scoped sharing and the
capability vocabulary this ADR enforces at the acceptor.
[ADR 0030](0030-birth-atomicity-authority-and-mirror-contract.md) — one
authority store per birth; the re-import path mints through that authority.
`docs/Architecture/Model.md` — invariant 11 (one consolidator per file replica)
and its shared-subtree carve-out.
`docs/Architecture/Replication.md` — capability profiles and the two transports.
`docs/Reference/SUBTREE_SHARING.md` — per-subtree mounts, which pairing refuses
to coexist with.

## Problem

A user runs Holon on a Mac and on a phone and wants the same vault on both.
Holon already has per-subtree sharing: a page is published into its own shared
`LoroDoc` and the peer mounts it. Reusing that for "my own two devices" means
one share per top-level page, a mount per share, and a growing list of things
the user must remember to publish.

Four questions had no settled answer:

1. **What unit replicates** — a subtree per share, or the whole store?
2. **What carries the UI layout**, which is legitimately different per device
   (a phone's panel arrangement is not the Mac's) yet lives in the same store as
   content.
3. **What the production path is**, given that the two-instance property test
   drives an in-memory relay and production drives iroh — a test that exercises
   a different wire than production proves less than it appears to.
4. **What happens to a phone that was already used** before it was paired. Both
   devices run the same boot code, and that code seeds blocks with FIXED ids
   (`block:journals`, the bundled layout under `block:__default__`, a day block
   keyed by date). A Loro tree node is identified by the CRDT as (peer, counter),
   not by a stable id, so two devices that seed independently and then merge hold
   TWO live nodes claiming one stable id. Readers keyed by stable id collapse
   them, so the duplicate stays invisible until a child lands under the wrong
   one. Measured after one whole-vault round: 31 doubled ids — 25 bundled
   layout, 5 journals machinery, 1 today's day block.

## Decision

### 1. Pairing replicates the WHOLE store; the layout stays device-local

Own-device pairing is not a share. It replicates every replicable container in
the store as one unit, and the user names no pages. The UI layout is the
explicit exception: it never leaves the device.

### 2. The layout lives in a second, device-local document

`LoroDocumentStore` holds a second `layout_doc`, persisted as its own
`holon_layout.loro`, always compiled, and **never registered in
`ContainerRegistry`** — which is what makes it unreachable by replication rather
than merely skipped by it. The backend probes layout-then-global on reads and
routes creates by the parent's document. `block:__default__` moves into the
layout document once, at boot.

Registry membership, not a filter, is the enforcement point: a container the
registry does not hold cannot be advertised, so no later replication path can
re-include the layout by forgetting a condition.

### 3. Production replicates through `ContainerRegistry::replicate_all` over iroh

The production pairing path is `ContainerRegistry::replicate_all`
(`crates/holon-loro/src/container_registry.rs`) driven over the iroh
advertiser. The in-memory relay stays in the property harness as the *model*
leg, and the two-instance composed property is parameterised over BOTH legs
(`crates/holon-integration-tests/src/pbt/composed/two_instance_transport.rs`) so
the model and production wires are held to one oracle. A property that only ever
ran on the relay would let the wire drift away from what ships.

### 4. Read/write capability is enforced at ONE acceptor boundary

`Capability::Write` (`crates/holon-sharing/src/policy.rs`) is checked at the
acceptor (`crates/holon-sharing/src/acceptor.rs`) and nowhere else. A paired
phone is a FULL WRITER: it holds the same store and writes into it.

Disclosed limits of the current writer story: write-back to org files happens
only while the Mac runs, and the phone has no write-back leg of its own. Org
files plus git are the rollback path.

### 5. Pairing refuses while the receiver holds per-subtree mounts

If the receiving device has any per-subtree mount, pairing refuses loudly and
names each mount. Whole-store replication and a mounted subtree disagree about
which document owns a node, and the refusal keeps that disagreement from
reaching the merge.

### 6. Pairing a used phone: archive, bootstrap, re-import

There is no pair-or-solo question at first open, ever. A user may install Holon
on a phone, use it for a week, and pair later without losing anything.

Pairing a non-empty receiver does NOT merge two CRDT histories. Three steps run
on the receiver before it joins replication:

1. **Archive.** The receiver's `holon.loro` moves aside into a timestamped
   archive directory. Nothing is deleted, so the step is reversible.
2. **Bootstrap.** The receiver's document is CREATED by importing the owner's
   snapshot. Creating it by import is what makes a shallow (compacted) owner
   work: importing a shallow snapshot into a non-empty document drops the base.
   After this step every fixed id names exactly the owner's node.
3. **Re-import.** The archived store is walked and the phone's USER content is
   replayed as ordinary new operations through the typed-rows ingest seam — the
   same path org files and external peers use (`TypedRowSet` in
   `crates/holon-core/src/file_format.rs`, `DispatchingTypedRowSink` in
   `crates/holon/src/core/typed_row_sink.rs`). Fixed-id nodes in the archive
   are not re-created; a fixed-id re-parent table says where their children go.
   A day block whose date already exists on the owner's side has its children
   appended under the owner's day block. User blocks keep their uuids — only
   fixed ids are shared by construction, so uuids cannot collide.

Worked example. A phone used solo for a week holds 6 journal days, 40 blocks and
a page "Ideas"; the owner vault holds 900 pages. Pairing archives the phone
store, brings in the 900 pages, appends the 6 days under the owner's
`block:journals` (2 of them merging into days the owner also wrote), and lands
"Ideas" as a new page with its uuid intact. Links between the phone's own blocks
still resolve, and the shared history never contained a duplicate
`block:journals`.

**The cost, stated:** the phone's pre-pair edit history is flattened to a
snapshot, so undo across the pairing boundary is gone. What is bought: the shared
history never holds a duplicate fixed id, and pairing writes no CRDT DELETE on
the strength of a guess about user intent.

**Boot assertion.** Every fixed id resolves to exactly one live node; a violation
fails loud. That assertion is what keeps the re-parent table honest when a new
fixed id is added and its row is forgotten.

Lazy seeding rides along: `block:journals` and the day block are not seeded until
the user's first write, so a phone installed and paired before any write mints
nothing at all.

### 7. Unkeyed `BlobSig` is deferred; own-device pairing is direct iroh only

`BlobSig` (`crates/holon-sharing/src/acceptor.rs`) carries a blake3 digest
with no sender authentication. Own-device pairing ships over direct iroh/QUIC
only, where the QUIC peer identity is the authentication and the device list of
§9 is the admission: a peer is admitted only when its authenticated key has an
`Enrolled` record and no `Removed` record (proposed record names, §9).
`BlobSig` becomes keyed
— Ed25519 over the canonical bytes, signer = the chain's terminal grantee —
before any relay-backed or third-party share lands. This is tracked as an open
security item, not a closed one.

### 9. Enrolling and removing an own device

A device joins the owner's vault only after a human confirms it on the device
that holds the owner key. That device signs a record for it. The owner can
remove a device, and the removal is final. This section is decided; the code
does not have it yet. Names marked "proposed" do not exist in code.

#### Rulings

REMOVE1671 = a, OWNERKEY1671 = a, CONFIRM1671 = a, RECOVERY1671 = a,
SURFACE1671 = a (Martin, 2026-12-03,
https://github.com/holon-space/holon-work/issues/1691#issuecomment-7361645211);
SEC1670 = a, RELAYGATE1672 = b, PAIR1618 = a (Martin); DEVLIST1691 and
SELFREC1691 (settled 2026-12-03).

#### Identity

An own device is its device key. The device key lives in the OS keychain, and
on Android in the Keystore (`docs/Reference/SUBTREE_SHARING.md`, "Device key
custody"). The device key is the device's iroh node key, so QUIC authenticates
it on every connection. Every pairing dial and every later dial uses the device
key. A throw-away network key never becomes a paired identity.

#### Authority

Only the founding device holds the owner key (OWNERKEY1671). The first founding
device is the device on which the owner offers the first pairing. The owner key
is kept in the founding device's keychain. Only the founding device adds or
removes a device. A device that does not hold the owner key refuses to offer a
pairing (proposed refusal `NotFoundingDevice`), because an offer there would
found a second owner key.

The owner key has a recovery code. The founding device shows the recovery code
once, at the first pairing offer, before it shows the invite (RECOVERY1671). The
user gives consent to reveal the secret, and then confirms that the code is
stored. The invite comes only after that confirmation.

#### The device list

There is ONE device list (DEVLIST1691). It holds two kinds of records:

- proposed record `Enrolled { device key, added_at }`: a device of the owner.
- proposed record `Removed { device key, removed_at }`: a device the owner
  removed.

The owner key signs every record, so only the founding device creates a
record. Every device holds a copy of the list. A device checks every signature
when it loads the list, against the owner public key it pinned at enrollment.
The founding device signs an `Enrolled` record for its own key too
(SELFREC1691). So every device runs the same admission rule:

> A peer is admitted, and dialled, only when its QUIC-authenticated device key
> has an `Enrolled` record and no `Removed` record.

The set of records only grows. A merge of two copies is their union, so no merge
can admit a removed device again.

The paired-device sync worker creates and removes no record: it reads the list
to admit and dial. The last address at which a peer was reachable is the sync
worker's own cache. That cache is not part of the list, and it holds no
secret.

The first version of the list is unsigned (SEC1670). It has the same shape and
holds only `Enrolled` records. A completed pair writes the record on both
devices. The signed version refuses an unsigned list
loudly with "pair this device again". No code converts an unsigned list: each
device pairs once more.

A device list that cannot be read or parsed fails the start loudly and names
the source of the list. It never reads as "no paired device".

#### The ceremony

The invite is a one-time capability: one peer, a short expiry. It also carries
the owner public key. The invite does not admit a device. A device that proves
the invite's capability becomes PENDING. CONFIRM1671 decides the rest:

1. Both devices derive a short code from both device keys (commit, then reveal).
   The phone shows the code.
2. The human types the phone's code on the founding device (proposed operation
   `pair_confirm`). The founding device compares it in constant time.
3. A wrong code refuses loudly and drops the pending device.
4. A matching code: the founding device signs `Enrolled` for the phone's device
   key, persists the list, and only then sends the signed list to the phone.
5. The phone checks the record against the owner public key of the invite.
6. The phone shows that the founding device reports it paired. The human taps OK
   on the phone.
7. Only then does the phone persist the owner public key and the list, and adopt
   the owner's store (§6, unchanged).

```
Founding device (owner key)                 Phone (device key)
device.pair_offer
  recovery code, once (first offer only)
  invite: one-time capability + owner key
          ---- invite (secret) ---------->  device.pair_with_owner(invite)
          <--- dial with the device key,
               capability proof -----------
  phone is PENDING, not admitted
          <=== short code: commit, reveal ===>
                                            shows the code
device.pair_confirm(code)  <-- human types the phone's code
  match: sign Enrolled(phone key),
  persist the list
          ---- signed list -------------->  check the signature
                                            human taps OK
                                            persist owner key + list
                                            archive, bootstrap, re-import (§6)
```

A stolen invite reaches PENDING only. Its holder cannot show the code that the
human reads off the real phone. The pending slot holds one device, so a thief
who dials first takes the slot and the real phone is refused loudly. The owner
then cancels and offers again. This is a denial of service, and the pending list
shows it.

#### Reconnect

After a restart of either device, the devices dial with their device keys. The
receiving device admits the dial by the device list. No capability and no expiry
take part.

#### Removal

The owner removes a device on the founding device (REMOVE1671, proposed
operation `remove`). The consent states that the removed device keeps what it
already holds. The founding device signs a `Removed` record, persists it, and
then closes every live connection from that key. The founding device refuses
that key at once and for good. Every other device refuses that key from the
moment it holds the `Removed` record, and for good. A `Removed` record is never
undone. Removal is forward-only (ADR 0028 K2 and D3): the removed device keeps
its copy. A device that holds the `Removed` record sends it no change and takes
no change from it. That device refuses its dial with a typed refusal (proposed
`DeviceRemoved`), and the removed device shows that refusal as a visible
condition. The same hardware joins again only with a new device key, which is a
new identity, through a new ceremony.

#### Failure

A device list whose signature does not verify, or whose owner key does not match
the pinned key, is refused as a whole. The device then refuses every own-device
dial and raises a visible condition that names the source of the list. It
never loads such a list "anyway". This is fail closed and fail loud.

#### Surface

MCP and the generic operation menus come first; a QR code comes later
(SURFACE1671). The operations are on entity `device`. The Settings "Devices"
section, with "Pair a new device" and "Join another device's store", is the GUI
home of pairing (PAIR1618). Enrollment runs through the same operations there.

| Operation | In code | Result |
| --- | --- | --- |
| `pair_offer` | exists | the invite: a secret; the recovery code on the first offer: a secret |
| `pair_with_owner(invite)` | exists | takes the invite as a secret input |
| `pair_pending` | proposed | the pending device: short key form, offer time, code state |
| `pair_confirm(code)` | proposed | the signed `Enrolled` record |
| `pair_reject` | proposed | drops the pending device |
| `devices` | proposed | the device list, with added and removed times |
| `remove(device)` | proposed | the signed `Removed` record; needs consent |
| `pair_cancel` | exists | ends the offer |
| `pair_retry_reimport` | exists | re-runs the re-import of §6 |

A secret result follows the operation surfaces proposal
(`docs/Proposals/OPERATION_SURFACES.md`): it needs the proposed
`reveals_secret` consent, and it never enters a log, token content or an MCP
read.

#### Consequence for the relay

The relay default switches to iroh's n0 relay when the signed device list ships
(RELAYGATE1672). The n0 relay carries QUIC end to end, so the admission rule
above holds unchanged.

#### Open questions

- **Recovery target.** On which device does the recovery code restore the owner
  key? (a) Only on a new install, which then becomes the founding device. (b) On
  an already enrolled device, which then becomes the founding device.
- **List updates on other devices.** How does a non-founding device learn of a
  `Removed` record for a third device? (a) The founding device sends the whole
  signed list on every connection. (b) The list replicates as a container of the
  store.

## Consequences

- The user pairs devices, not pages. Nothing has to be published for the phone to
  hold the vault.
- The layout document is outside `ContainerRegistry`, so any code that enumerates
  replicable containers gets the right answer without knowing about layouts.
- The device layer of a layered field (FOLD-scope.a,
  [Overlay §5a](../Proposals/Overlay-2026-09-23.md)) has the same scope as the
  layout: it stays outside `ContainerRegistry`, so pairing never carries it,
  and each device's SQL projection differs where it holds device values.
- The two-instance property tests the production wire, so relay-versus-iroh drift
  fails a gate rather than a dogfood session.
- Pairing after solo use is an ingest problem, not a pairing special case: the
  re-import reuses the generic typed-rows seam.
- The pre-pair edit history is not recoverable through undo after pairing; the
  archive directory is the only route back to it.
- The fixed-id re-parent table is a maintenance obligation. Every new fixed id
  needs a row, and the boot assertion is what catches a missing one.

## Superseded

**D74.a ("pairing requires an empty receiver") is superseded by §6.** A non-empty
receiver is archived and re-imported, never refused. The loud refusal survives
only for mounts (§5). No pair-versus-solo gating UI is to be built.

## Alternatives considered

**Merge both CRDT histories, then repair fixed ids deterministically.** Pair as
today, then let both devices compute the same repair from converged state — keep
the node created by the lower peer id, move the other's children under it, delete
the loser. It preserves the phone's full edit history in the shared CRDT.
Rejected: it writes DELETEs into shared history from a rule, the repair must be
idempotent under concurrent edits to both twins, and the duplicate stays in the
history forever as a tombstone.

**Lazy seeding alone.** Shrinks the window to "used before pairing" and does not
close it. Kept as a rider (§6), not as the answer.

**Deterministic op ids for fixed-id seeds** — seed under a reserved peer id with
fixed counters so both devices emit the same Loro op and the CRDT deduplicates
it. Rejected: two documents generating different ops under one peer id is
undefined behaviour in Loro, and any seed drift (a layout change, a version skew)
corrupts the history.

**One share per top-level page.** The per-subtree sharing machinery already
exists, so this is the cheap path. Rejected: it makes the user curate the list of
what their own phone may see, and every page added later is a share they must
remember to create.
