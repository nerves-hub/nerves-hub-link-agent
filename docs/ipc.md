# Talking to the agent

Newline-delimited JSON over a Unix domain socket, one object per line. Default
path `/run/nerves-hub-link-agent.sock`.

Any language with a JSON library and a socket can speak it in a few lines,
which matters more than compactness — the traffic is a handful of messages an
hour. Rust callers can use the types in `nerves_hub_link_agent::ipc::protocol`
instead of building the JSON by hand.

## It is a peer protocol, not a client/server one

The interesting question is not what an application can ask the agent. It is how
the agent asks the application *whether to install*. So requests travel in both
directions and both sides answer them.

Request ids are per-direction and independent. The agent's `"1"` and the
application's `"1"` are different requests.

Answers need not come in the order the requests were sent. While a
`mark_valid` or `reboot` waits on the agent, the connection's other requests
are answered, and the agent's questions still arrive. A second `mark_valid` or
`reboot` on the same connection before the first is answered is refused with
`agent_busy`.

## Connecting

The first line an application sends is `hello`; nothing else is accepted before
it. A connection that has not sent it within 10 seconds is closed.

```json
{"type":"hello","name":"line-controller","role":"controller","api":1,
 "subscribe":["connection","update_progress"]}
```

```json
{"type":"welcome","agent_version":"0.1.0","api":1,"role":"controller","update_tool":"fwup"}
```

`role` is `observer` (default) or `controller`.

- **observer** — receives subscribed events, may call methods, is never asked to
  decide anything. At most 28 at once; past that, a `hello` that subscribes to
  something is refused with `too_many_observers`. One that subscribes to
  nothing, as a one-off `agent-ctl status` or `mark-valid` does, is still let
  in as a visit, on one of three places kept for visits, for a single `status`,
  `mark_valid` or `reboot`. Any other method is answered with
  `too_many_observers`. The connection is closed after the answer, or after 10
  seconds if no request comes. If the agent has not got to a visit's
  `mark_valid` or `reboot` within 10 seconds, the visit is answered
  `agent_busy`, and the request may still be carried out later.
- **controller** — additionally answers `update_available` and `reboot_request`.
  **At most one.** A second is refused with `controller_taken` rather than
  replacing the first: two processes each believing they decide whether the
  device updates is a bug, and it should surface on a bench at connect time
  rather than as a fleet that updates when it was told not to.

`update_tool` in the welcome lets an application refuse to run on a device whose
format it does not understand.

## Application → agent

| Method | Result |
| --- | --- |
| `status` | connection state, identifier, running firmware, update in flight, whether validation is still owed |
| `mark_valid` | `{}`; NervesHub is told now if the agent has a session, otherwise on the next join. Refused with `mark_valid_failed` while an update is being installed, and after one until the agent next reaches NervesHub |
| `reboot` | `{}`, after which the agent reboots, telling NervesHub first if it has a session. Refused with `reboot_refused` while an update is being installed |
| `subscribe` | `{}` |
| `metrics` | `{}` |

```json
{"type":"request","id":"1","method":"status"}
{"type":"response","id":"1","result":{
  "connection":"connected",
  "identifier":"1000000012345678",
  "update_tool":"fwup",
  "firmware":{"uuid":"7f3c...","version":"1.4.2","product":"gateway","platform":"rpi4","architecture":"arm"},
  "update":null,
  "pending_validation":true}}
```

`mark_valid` is the application's call and not the agent's. The agent knows the
download succeeded and the system booted, which is not the same as knowing the
device works. Until someone calls it, the bootloader is still holding a
rollback — `status.pending_validation` says whether that is outstanding.

`metrics` merges application-supplied readings into the health report, so an
application can publish queue depth or sensor state without opening its own
connection to NervesHub.

Errors carry a stable code:

```json
{"type":"response","id":"1","error":{"code":"reboot_refused","message":"an install is in progress; ask again once it has finished"}}
```

`unknown_method`, `controller_taken`, `too_many_observers`, `unsupported`,
`mark_valid_failed`, `reboot_refused`, `agent_stopping`, `agent_busy`.

## Agent → application

Only the controller receives these.

### `update_available`

```json
{"type":"request","id":"a1","method":"update_available","params":{
  "firmware":{"uuid":"91be...","version":"1.5.0","product":"gateway","platform":"rpi4","architecture":"arm"},
  "size":41127936,
  "deployment_id":42,
  "update_id":"7f3c8e2a-5b1d-4c6e-9a0f-2d4b6c8e0a1f"}}
```

`update_id` is the ID NervesHub gave this attempt at the update, for an
application that keeps its own record of updates. The agent names the update
with it in everything it tells NervesHub about it. It is left out when NervesHub
is too old to send one.

```json
{"type":"response","id":"a1","result":{"action":"reschedule","delay_minutes":10,"reason":"cycle in progress"}}
```

`action` is `apply`, `ignore` (with `reason`), or `reschedule` (with
`delay_minutes` and `reason`). The three map onto statuses NervesHub already
understands, which is the difference between a deliberate deferral and a device
that looks broken: `ignore` puts the device in its deployment's penalty box, and
`reschedule` blocks updates for exactly the delay asked for. `delay_minutes` is
not decoration — the server computes `updates_blocked_until` from it and refuses
the message without it.

`delay_minutes` is whole minutes, the unit NervesHub reads. Anything under 5 is
sent as 5, the same minimum `nerves_hub_link` uses.
Earlier versions of the agent took `delay_ms` here instead. A `reschedule` that
still carries `delay_ms` is not understood: the agent logs a warning and does
what `updates.on_timeout` says, which by default is to apply.

### `reboot_request`

Sent once the update is installed and staged, before rebooting into it.

```json
{"type":"request","id":"a2","method":"reboot_request","params":{
  "firmware":{"uuid":"91be...","version":"1.5.0"},
  "update_id":"7f3c8e2a-5b1d-4c6e-9a0f-2d4b6c8e0a1f"}}
```

```json
{"type":"response","id":"a2","result":{"action":"defer","delay_ms":1800000,"reason":"operator present"}}
```

`action` is `reboot` or `defer`. This is a separate question from
`update_available` on purpose: an application happy to download at any time may
still be in the middle of something it cannot be interrupted during, and
conflating the two forces it to refuse the download in order to protect the
reboot. Deferral is bounded by `reboot.max_defer_secs`.

Until the device reboots into the update, the agent tells NervesHub on every
reconnect that it is still on it, including across a restart of the agent (see
[connecting.md](connecting.md#naming-the-update)). A deferral costs the update
nothing.

### `identify`

An operator pressed Identify in the web UI. Blink something. Answer `{}`.

## Events

Fire-and-forget, sent to subscribers, never answered.

| Event | Payload |
| --- | --- |
| `connection` | `{"state":"connected"}` |
| `update_progress` | `{"stage":"downloading","percent":42}` |
| `update_installed` | `{"firmware":{...}}` |
| `update_failed` | `{"reason":"..."}` |
| `reboot_pending` | `{"deferred_until_ms":1800000}` |

```json
{"type":"event","event":"update_progress","payload":{"stage":"downloading","percent":42}}
```

`stage` is `downloading` or `updating`. With fwup they are genuinely different
phases and the second is the slow one on eMMC; with RAUC streaming they overlap.

## While the application decides

The agent keeps its connection to NervesHub going while it waits for an
answer: heartbeats, logs, the remote shell and support scripts carry on, and
the answer is acted on when it arrives. An application can take all of
`ask_timeout_secs` to answer, to show a prompt to a person for example, without
the device dropping off NervesHub.

If the connection to NervesHub drops in the meantime, the question stays open.
The agent reconnects, tells NervesHub it is still working on that update (see
[connecting.md](connecting.md#naming-the-update)), and reports the answer on
the new connection. NervesHub usually offers the same update again when the
device rejoins, and the agent doesn't ask a second time about firmware it is
already waiting to hear about.

A different update replaces the question: the agent asks about the new one,
and drops the answer to the old one when it comes, since NervesHub no longer
has that update open. An update that arrives while the agent is waiting to
hear about a reboot is ignored, as one that arrives mid-install is: the device
is still on the previous update until it reboots.

A reboot needs nothing from NervesHub, so an answer to `reboot_request` that
comes while the agent is reconnecting is carried out then, without waiting for
the connection to come back.

## When nobody is listening

Every question the agent asks has a deadline and a configured answer for each
way it can go unanswered — see `[updates]` and `[reboot]` in
`examples/agent.toml`. "No controller connected" and "controller did not
answer" are configured separately, because a device between application restarts
is not the same as a device whose application is wedged.

An application disconnecting mid-request resolves that request as a timeout
immediately rather than leaving the agent parked on an id.

## Access control

There is none beyond the filesystem. Anyone who can open the socket can approve
an update, defer a reboot, and read the device's identity — set `ipc.group` and
`ipc.mode` accordingly.

`ipc.group` is a group name or a numeric gid. The agent must be a member of it
(or root) to give the socket to it, and refuses to start if it cannot. The
socket appears at its path with its final mode and group already set.
