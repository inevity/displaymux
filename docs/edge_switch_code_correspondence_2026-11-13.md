# Edge-switch implementation correspondence and correction

Status: implementation in progress. The controlling outcome remains normal
Linux → macOS/Windows → Linux operation, with contact → inward retreat → second
contact in both remote return roles, retained idle return authority, released
input on failure, and bounded transport cleanup. This record accompanies the
[formal audit](edge_switch_formal_audit_2026-11-13.md); it does not replace its
failed global checks with passing component checks.

## Source causes and correction boundaries

### Geometry and native evidence

The capture bounds are a cached observation of desktop geometry. They are not
the current cursor's display, the emulation display selector, or a geometry
revision. In the audited `425ef85` source, `input-capture/src/macos.rs` updates
them in `InputCaptureState::new` and `ProducerEvent::DisplayReconfigured`.
The event tap's ordinary motion path calls `crossed` and `retreated_from_edge`
without refreshing them. A failed refresh leaves the previous bounds usable.

The operative crossing expression was:

```rust
position == Position::Left && (location.x + relative_x) <= self.bounds.xmin
```

The incident's `x = -288`, `dx = 1`, cached `xmin = 0` satisfies this expression
even though the motion is inward on the shared display. TLC's
`NoFalseNativeEvidence` counterexample corresponds to this source path. Refresh
only at Enter is insufficient because topology can change later; the
`NoUnprovenReturn` result also requires separating contacts across geometry
changes. An observed bounds value alone cannot detect an unobserved equal-value
layout change. Platform notification and snapshot assumptions must remain explicit.

Native event routing is a second boundary. The audited backend queues
`(Position, CaptureEvent)`; `InputCapture::poll_next` then looks up the current
`position_map`. Thus an old position event can acquire a new incoming handle
after Leave/re-entry. Removing only already-mapped entries from `pending` in
`destroy` does not remove that backend event. This is the source correspondence
for `NoStaleNativeMapping`.

### Native capture and release

The audited Mac callback holds `InputCaptureState`'s mutex across
`event_tx.blocking_send`. The capture consumer can simultaneously await
`release()`, whose producer requires that mutex. A full queue closes the wait
cycle found by `NativeCaptureQueue` at both small bounds and capacity 32.

Source tracing also found a distinct ordering gap: the callback queues
`ProducerEvent::Grab` separately from publishing Begin. A Release already in
the producer queue can complete before that Grab runs. The correction must
complete the native grab before publishing Begin, propagate a failed grab,
and release the mutex before waiting on the data queue. These draft native
changes are not yet qualified by a Mac build or physical execution.

### Ownership across service, wire, and emulation queues

An ownership visit is now `Ownership { source_epoch, receiver_epoch,
lease_epoch }`. A DTLS connection may carry multiple visits; the return
`release_epoch` identifies a release attempt within one visit. Neither an
address nor a release serial can substitute for that visit identity.

The audited wire had `Enter(Position)`, `Input(Event)`, `Ack(u32)` and
`Leave(u32)`. `enter_disposition` used an entered-address set; its first branch
acknowledged any Enter from an already-entered address. Losing Leave therefore
made the next visit look like a duplicate. The receive path also forwarded
Input without checking an entered visit.

The correction connects these boundaries:

1. `CaptureTask` derives ownership from its process identity and the authorized
   lease's receiver/lease epochs, then attaches it to Enter, input and Leave.
2. `ListenTask` accepts only the current receiver epoch and matching build.
   Its per-connection high-water record rejects ended or older visits. A newer
   visit on the same address retires the previous visit before preparation.
3. `EmulationEvent::Entered`, `Incoming`, `EmulationRequest::Release`, pending
   releases and both release packets retain the exact ownership identity.
4. `EmulationProxy` and `EmulationTask` check that identity again when queued
   native work executes. Cancellation of a pending center is checked before
   its native call. Idle maintenance releases inputs while retaining the visit.
5. `CaptureTask` enables sending only for the current visit's Ack. A return
   request releases only that visit; duplicate requests for the most recently
   released visit can be acknowledged without releasing a later visit.

This implements the identity checks behind `NoStaleServiceReturn`,
`NoStaleWireReturn`, `NoStaleInput`, `NoStaleLeave` and the selected stale-Ack
and lost-Leave forwarding schedules. Native event provenance and completed
Mac positioning remain separate obligations.

The wire revision is 2. Its largest packet is 48 bytes: two magic bytes, one
version byte, one event byte, three eight-byte ownership fields, a four-byte
timestamp and two eight-byte motion deltas. Readers parse the actual datagram
length; truncation, surplus bytes, old revisions and zero ownership fields are
rejected. The existing heartbeat repeats Hello so a lost initial handshake
does not permanently prevent entry. Deployment must use one exact build on
all three hosts.

### Incoming transport lifetime

`LanMouseListener` previously kept connection Arcs in a vector and detached
reader tasks. `disconnect` and `terminate` awaited `close()` without removing
the owner first. The correction gives each registry entry ownership of its
reader, cancellation and connection identity; queued events from a replaced
entry are rejected. Removal cancels and joins the reader before the bounded
close attempt. Explicit shutdown also closes the listener. A stale cleanup
cannot delete a replacement at the same address.

This establishes application ownership cleanup. It does not repair the
dependency's cached virtual-connection map or claim unconditional kernel-FD
release after every dependency failure. Incoming virtual connections share
their listener socket. The audit's dependency findings remain applicable, and
no third-party source or build configuration has been changed.

### Input release and controller completion

Remaining source corrections are distinct from the completed ownership wiring:

- `input-emulation/src/lib.rs::consume` updates pressed bookkeeping before
  awaiting injection; `release_inputs` drains identities before attempts;
  `destroy` discards the release result. A failed release can therefore vanish
  from later cleanup. Mac event creation also has swallowed errors and a
  fallible location read followed by `unwrap`.
- Mac `center_pointer` posts a Quartz event and returns. Its return proves
  posting, not processing; a queued event may outlive the requester.
- `tv-multiview/src/protocol.rs::Event::Renew` sends an invalid old identity
  through active-session failure fallback. Its stale-identity branch must not
  revoke a different current visit.
- The controller's `release_to_server` changes its logical owner fields; it
  does not execute Lan Mouse native release. Autonomous TV fallback can finish
  while native release remains pending. `LocalBeforeFallbackCompletes` remains
  failed until an actual release-completion contract is implemented or an
  explicitly approved different contract is adopted.

## Verification and remaining work

| Correction | State |
|---|---|
| Ownership through capture/service/wire/emulation; exact packet lengths | Implemented; Linux check and 99 affected tests pass. Native build matrix remains pending. |
| Incoming application registry/reader ownership and replacement fencing | Implemented with the ownership change; application cleanup only, dependency limits above remain. |
| Mac grab publication and queue mutex ordering | Draft implementation; native verification and added ordering model still pending. |
| Fresh geometry, geometry-bound intent and producer-bound event routing | Pending implementation and source-faithful TLC checking. |
| Input-release error accounting and Mac native-effect errors | Pending implementation and verification. |
| Controller stale renewal and native-release completion | Pending implementation and verification. |
| Native builds, combined verification, usage documentation and coordinated deployment | Pending predecessor corrections. No new deployment has occurred. |

Linux verification uses the existing offline dependency cache, without modifying
it. `cargo check` passed with the existing `start_service` warning. The initial
test invocation was blocked at socket bind by sandbox `EPERM`; the same suite
passed with localhost socket access. Workspace all-target/all-feature clippy
also completed; remaining warnings are outside this correction. Canonical logs are
`tempary/edge-formal-20261113/ownership-cargo-check-final.log` and
`ownership-cargo-test-final.log` in that directory.

SANY accepted the unchanged `EdgeHandoff` model. The bundled `tla-check` runner
completed the twelve `corrected-{service,wire,input,leave,ack,lost-leave}-
{mac,windows}-witness` configurations without violations. Their inputs and
machine-readable results are under `ownership-check-inputs/` and
`ownership-check-runs/` in the same evidence directory. Bounds remain two peers,
two visits, two backend sessions, two wire messages, and TTL two, as specified
in the audit. These are selected schedules, not exhaustive all-interleaving
implementation checks. They do not discharge geometry, native centering,
controller fallback ordering or dependency resource reclamation.

The full runtime correction remains **Implementation incomplete** and continues
through the remaining rows. A passing component check is not a rollout gate.
