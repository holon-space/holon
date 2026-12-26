# The net host: netd

*Part of [Architecture](../Architecture.md). Status: built
(`crates/holon-netd`, pinned by `crates/holon-netd/tests/netd.rs` and
`crates/holon-netd/tests/netd_differential.rs`).*

`netd` is a long-running local process that hosts one or more standalone nets
([NetFileFormat.md](NetFileFormat.md)). For each net file it runs the sans-IO
executor behind the tokio shell of `crates/holon-net-shell`, starts the shell
effects the executor asks for, and runs the probes on their intervals.

Each net waits for its next due time: the earliest timer of the net or the next
run of a probe. A call or an ended run wakes it earlier, also a call that fails. A
call that ran out of rounds leaves firings, so the net is due at once: the next step
goes on with them, or it runs out too and netd stops the net with the error. At rest
it makes no step.
`docs/Testing/ModelChecking/DueWake.tla` models the wait.

```
netd --listen 127.0.0.1:7411 --state-dir ~/.local/state/netd nets/work.yaml nets/disk.yaml
```

## The endpoint

netd speaks MCP over streamable HTTP at `http://<listen>/mcp` and listens on
the loopback only: a `--listen` address off the loopback is refused. A request
whose `Host` or `Origin` names anything but the loopback on that port gets 403
before a session starts (the shared guard in `holon-loopback-guard`). There is
no second protocol. The command line client is `mcpc`; a script calls the
JSON-RPC endpoint directly.

| Tool | Arguments | Answer |
| --- | --- | --- |
| `put` | `net`, `place`, `subject`, `content` (a JSON object) | the fact is in the place; the auto transitions it enabled have run |
| `fire` | `net`, `transition`, `subject`, `occurrence` | the manual firing is accepted under the caller's occurrence id |
| `marking` | `net` | every token of every declared place, and the conditions of the net and its probes |
| `why_not` | `net`, `transition`, `subject` | `enabled`, or the reason the executor gives |
| `await` | `net`, `occurrence` | the outcome once the occurrence settles: `done`, `failed`, `outcome_unknown` or `over_changed_inputs`, with its cause |

Every answer is plain text in the tool result's content and JSON in its
structured content (`mcpc --json`). A refusal is a tool error whose text
names the refused thing: the net, place, transition, subject or occurrence.

`await` works for every occurrence id that `fire` accepted, also long after the
outcome: the net keeps caller ids for ever, so `fire` refuses a second use of
one. The memory of a net grows with these ids, and with attempts that never
answer. Its automatic firings leave no entry
([what the executor keeps](PetriNetLayers.md#what-the-executor-keeps-of-its-history)).

## Transitions without Rust

A net file holds no guards, so netd gives every transition the same logic:
the arcs alone decide whether it is enabled, and one firing puts one empty
token into each of its `produces` and `facts` places for the subject. An
effect transition runs its shell effect and maps the exit code as the
effect's `exit_codes` say. A run that its `command.timeout` or a signal
ended has no exit code; it may have done part of its work, so its outcome is
unknown and the transition's `receiver` decides.

## No durable marking

The marking lives in memory only. On start, netd runs every probe once and
commits its facts before it listens. So after a crash or a restart the marking
is what follows from full pools and the facts the probes report, with the
firings these enable. Put facts and the tokens of earlier firings are lost on a
restart; a net that must survive one keeps its state where a probe reads it.

The shell effects of each net keep their process groups in
`<state-dir>/<net>.pid`. A start that finds groups of a netd that died still
running logs each of them and leaves them alone.

## Running it as a service

`crates/holon-netd/launchd/` holds a launchd agent template and its install
steps (`crates/holon-netd/README.md`).
