# Device sync reach: relay, heal, background

Status: ruled design (holon-work #1692, design card of #1672). Built: the
device endpoint, one per device for every share (#2096). Not built: the relay
setting, the repair of peer addresses (heal) and background sync.
Implementation goes to the sub-cards of #1672.

Rulings: RELAY1672, RELAYGATE1672, OFFLINE1672, BG1672, BATTERY1672 (Martin, 2026-12-03); Q1-1692, TLA1692, Q2-1692, RELAYOWNS1692, SPLIT1692 (main, 2026-12-03); ENDPOINT1672 (main).

This page says how two of the owner's own devices reach each other: across
different networks (through a relay), after a push that did not arrive (heal),
and while the Android app is not visible (background). What is synced and who
is admitted is out of scope: whole-store replication is
[ADR 0033](../adr/0033-own-device-pairing-whole-store-replication.md), the
sharing policy is [ADR 0028](../adr/0028-sharing-policy-overlay.md). The blind
store-and-forward relay is a different mechanism and stays parked in
[EncryptedRelaySync.md](EncryptedRelaySync.md).

## Goals

- G1: an edit on the desktop reaches the phone while the phone is on mobile
  data and the desktop is on Wi-Fi (different networks, NAT on both sides).
- G2: an edit made on either device while the phone app is not visible arrives
  on the other device without the user opening the app.
- G3: a push that did not reach the peer is not lost silently. It is repaired
  without a new local edit, and while it is not repaired the app shows it.

## Constraints

- The vault never exists in cleartext outside the owner's devices. An iroh
  relay forwards end-to-end encrypted QUIC packets and cannot read them, so it
  fits. A server that stores or merges does not, unless it is the blind relay
  of EncryptedRelaySync.md.
- Admission stays as it is. An own device is admitted, and dialled, only when
  its QUIC-authenticated device key has an `Enrolled` record and no `Removed`
  record in the device list
  ([ADR 0033 §9](../adr/0033-own-device-pairing-whole-store-replication.md)).
  A capability admits only a third-party share. With the relay on, an endpoint can be reached from the whole internet, so
  admission is the only barrier. This is why the relay defaults to off until
  enrollment (#1671) lands.
- Android stops or freezes a process that has no visible activity and no
  foreground service.
- Fail loud: an unreachable peer is a condition the user sees, not only a log
  line. The relay setting is parsed once; an invalid value is a config error.

## Model

### Participants

- **Own devices.** Each device holds the whole store and merges. Each device
  has one device key; its endpoint id is the public half.
- **The iroh relay.** A forwarder of encrypted QUIC packets between endpoints.
  It holds no state that matters to Holon, cannot read the packets, and is not
  a device. It sees connection metadata: which endpoint ids talk, when, and
  how much. It is either n0's public relay or a relay the owner runs.
- **The parked blind relay** (EncryptedRelaySync.md). Durable, stores
  ciphertext for devices that are never online together. Not built and not
  part of this design.

### Relay setting

- One device setting with three values: **off**, **n0** (n0's public relays),
  **own URL** (a relay the owner runs).
- The default is **off**. The default becomes **n0** when enrollment (#1671)
  lands.
- The setting applies to every endpoint the device builds: the device
  endpoint, which serves every share and makes the dials that push, and the
  pairing endpoint.
- With the setting off, a device reaches only peers whose socket address it
  can route to (in practice the owner's LAN). With n0 or an own URL, a device
  also reaches a peer through the relay, and iroh upgrades the connection to a
  direct path when hole punching succeeds.

### Behind, heal and the condition

- A peer is **behind** for a share when the last push round to that peer for
  that share failed and no later round to it succeeded.
- The **heal loop** (proposed) re-dials every behind peer: on a timer with
  backoff up to a cap, when the network connection changes, and when the app
  comes back to the foreground or its background service starts.
- Only a successful sync round clears behind. A failed retry leaves the peer
  behind and the loop retries later.
- When a peer stays behind longer than a bound, the device raises the
  condition **peer unreachable** (proposed) for that share and peer. The next
  successful round clears it.
- Heal never pushes a change that is not saved on the device first; the save
  comes before the push, as for a push after a local edit.

### Background on Android

- While sync is on, the app runs a **foreground service** (proposed) with an
  ongoing notification. The service keeps the process and its sync runtime
  alive while the app is not visible, so the desktop can push to the phone at
  any time.
- The service start counts as a heal trigger. A network change counts as one
  too.
- The phone's battery cost of the service is measured in the spike; there is
  no budget until the number exists.

## Rules

1. The relay setting has three values: off, n0, own URL. Its default is off.
2. The default becomes n0 when enrollment (#1671) lands, not before.
3. Every endpoint a device builds uses the relay setting; no endpoint keeps a
   fixed relay choice of its own.
4. An invalid relay setting fails at config load with the key and the value in
   the message.
5. Two devices sync only while both are online at the same time. There is no
   store-and-forward server.
6. A failed push marks the peer behind for that share.
7. A behind peer is re-dialed without a new local edit: on the backoff timer, on
   a network change, and on app resume or service start.
8. Only a successful sync round clears behind.
9. A peer that stays behind past the bound raises the condition peer
   unreachable; the next success clears it.
10. Heal pushes only saved changes.
11. On Android, background sync is a foreground service with an ongoing
    notification while sync is on.
12. There is no battery budget for the service until the spike measures one;
    Martin sets it then.
13. A removed device is not re-dialed, and its behind state and condition are
    dropped.

## Scenarios

| Scenario | What happens | Expected observable |
|---|---|---|
| Sync between devices on different networks | Relay setting n0 or own URL on both devices. The phone is on mobile data, the desktop on Wi-Fi. The desktop edits a block. | The phone shows the edit without any action on the phone. With the relay setting off, the phone does not get the edit, and after the bound the desktop shows peer unreachable for the phone. |
| Undo on one device after sync | Both devices hold the same block. The desktop undoes its last edit. | The undo is a local change on the desktop and reaches the phone by the same push, or by heal if the push fails. The phone shows the block as it was before the undone edit. |
| Deletion while the other device is offline | The phone is offline. The desktop deletes a block. The phone comes back online. | The desktop's push fails and the phone is behind. When the phone is reachable again, heal pushes the deletion without a new edit. The phone no longer shows the block. While the phone was unreachable past the bound, the desktop showed peer unreachable. |
| Devices never online at the same time | The desktop sleeps at night; the phone edits at night and is offline in the morning when the desktop wakes. | The edits stay on the phone, saved. Each device shows peer unreachable for the other after the bound. The edits arrive the next time both are online. This is the written limit of OFFLINE1672; the parked blind relay would lift it. |
| A device removed while the relay still knows its endpoint | The owner removes the phone from the device list. The relay still has the phone's endpoint id from earlier connections. | The relay forwards packets only; it admits nobody. The desktop refuses the removed phone's endpoint at admission. The desktop does not re-dial the removed phone and shows no peer unreachable for it. |

## Model checking

The heal hand-over (a failed push, then a later retry with no new local edit)
is modelled in
[PeerHeal.tla](../Testing/ModelChecking/PeerHeal.tla) and checked by
[run.py](../Testing/ModelChecking/run.py). Three designs:

- `today`: a failed push is logged and forgotten. TLC finds that the peer can
  stay behind forever after the network is back, and that the lag is not
  disclosed.
- `heal`: the rules above. Convergence, behind-tracks-lag and
  lag-is-disclosed hold; each has a witness row.
- `clearearly`: a planted bug, a retry that clears behind before a success.
  TLC finds the violation.

## Spike

The spike measures what the design rests on. It needs one Android build and
the real phone; it is its own card, #1704 (SPLIT1692), and has not run yet.

- **S1 relay path and latency** (phone on mobile data, desktop on Wi-Fi, relay
  n0 on both): accept time; desktop to phone and phone to desktop latency, 5
  edits each, median and max; whether the path is relay or direct; whether a
  dial by endpoint id only (no addresses) finds the peer.
- **S2 two endpoints with one id on the relay**: two shares on the desktop,
  relay only, the phone dials both. Records whether one endpoint drops the
  other at the relay.
- **S3 delivery to a backgrounded phone** with a spike foreground service,
  screen off, unplugged: desktop edits at 5, 30, 60 and 120 minutes; arrival
  time on the phone.
- **S4 battery**: as S3 for 8 hours, with and without the service; battery
  share of the app per 8 hours.
- Meters: latency from the timestamps of the phone's MCP polls (poll period
  about 0.27 s, resolution 0.5 s); battery from the Android battery statistics
  of the app, resolution 0.1 %. One failed run of five is tolerated and
  recorded.

Results:

| Step | Result |
|---|---|
| S1 | not run: measured by #1704 |
| S2 | not run: measured by #1704 |
| S3 | not run: measured by #1704 |
| S4 | not run: measured by #1704; BATTERY1672 waits for this number |

## Decisions

| Id | State | Answer | Ruled by |
|---|---|---|---|
| RELAY1672 | ruled | c: a relay setting with three values, off / n0 / own URL | Martin, 2026-12-03, [holon-work#1692](https://github.com/holon-space/holon-work/issues/1692#issuecomment-7361647662) |
| RELAYGATE1672 | ruled | b: the relay lands now behind the setting, default off; the default becomes n0 when #1671 lands. Refines the default of RELAY1672. | Martin, 2026-12-03, [holon-work#1692](https://github.com/holon-space/holon-work/issues/1692#issuecomment-7361647662) |
| OFFLINE1672 | ruled | a: both devices must be online at the same time, shown by the condition peer unreachable; the blind relay stays parked | Martin, 2026-12-03, [holon-work#1692](https://github.com/holon-space/holon-work/issues/1692#issuecomment-7361647662) |
| BG1672 | ruled | a: an Android foreground service with an ongoing notification while sync is on; the spike measures the battery | Martin, 2026-12-03, [holon-work#1692](https://github.com/holon-space/holon-work/issues/1692#issuecomment-7361647662) |
| BATTERY1672 | ruled | c: no battery budget now; Martin decides after the spike number | Martin, 2026-12-03, [holon-work#1692](https://github.com/holon-space/holon-work/issues/1692#issuecomment-7361647662) |
| Q1-1692 | ruled | a: this page; EncryptedRelaySync.md keeps the blind relay and gets one pointer line | main, 2026-12-03, [holon-work#1692](https://github.com/holon-space/holon-work/issues/1692#issuecomment-7361743409) |
| TLA1692 | ruled | yes: a small TLA+ model of the heal hand-over | main, 2026-12-03, [holon-work#1692](https://github.com/holon-space/holon-work/issues/1692#issuecomment-7361743409) |
| Q2-1692 | ruled | the spike APK takes the Android build slot after the current Android build | main, 2026-12-03, [holon-work#1692](https://github.com/holon-space/holon-work/issues/1692#issuecomment-7361743409) |
| RELAYOWNS1692 | ruled | b: the threat-model sentence on relay and discovery in SUBTREE_SHARING.md and the "direct iroh only" line of ADR 0033 change with the relay implementation card, not here | main, 2026-12-03, [holon-work#1692](https://github.com/holon-space/holon-work/issues/1692#issuecomment-7375021720) |
| SPLIT1692 | ruled | a: the spike numbers move to their own card #1704; the relay + heal and the Android background cards wait for it | main, 2026-12-03, [holon-work#1692](https://github.com/holon-space/holon-work/issues/1692#issuecomment-7376356121) |
| ENDPOINT1672 | ruled | a: one endpoint per device that serves every share (one relay connection, one keepalive) | main, [holon-work#1704](https://github.com/holon-space/holon-work/issues/1704#issuecomment-7923140401) |

## Implementation cards

| Card | Size | Red-first test |
|---|---|---|
| Reach peers through a relay and repair missed pushes (relay setting, heal loop, condition peer unreachable) | M | New partition and heal transitions in `share_subtree_pbt` (sync suite, production share backend, real iroh): P-HEAL (the peer converges after the partition heals, with no new edit) and P-DISCLOSE (peer unreachable is raised after the bound and cleared after convergence); the same PBT on a local test relay with relay-only peer addresses. |
| Keep syncing on Android while the app is in the background (foreground service) | M | No PBT: the fit test fails, as no generator over Android process states runs headless. The measured S3 protocol plus a dogfood-explorer run. |
| Serve every share from one endpoint per device (#2096) | M | `device_endpoint_fixed_sequences`, `device_endpoint_dial_no_handshake`, `device_endpoint_random_cases` and `two_shares_of_one_device_are_served_from_one_endpoint` (`holon-loro/src/device_endpoint_pbt.rs`, real iroh); `the_device_binds_its_stored_port_across_restarts`; the late dial in `ShareStopWorkers.tla`. |
