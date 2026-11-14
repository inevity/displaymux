# Edge-switch implementation correspondence and correction

Status: Windows recovery correction `cf1b469` is deployed on Linux, macOS and
Windows as source revision `2aaa20f7`. Native tests/builds, the additional Windows
check, all three running revisions, both peers' input readiness and controller
health are verified. The post-rollout native Linux → Windows → Linux check
also completed, including the ordinary two-contact return. Completion state:
**Complete without some verification**: live lock/unlock recovery acceptance
remains unverified. Earlier transfers, Enter acknowledgements, lease renewal
and ordinary two-contact returns below
were observed on `34c3cde8`, with the Mac display awake. Scroll direction,
display-change and held-input failure acceptance also remain unverified; the
unrestricted integrated TLC run remains inconclusive. Automatic display wake
is a separate unimplemented design, not a capability established by this fix.
The controlling outcome remains normal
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

The correction queries the full active-display identity/rectangle set on each
eligible motion, rejects unavailable/non-finite geometry, and requires an
outward delta from inside the current bounds. It subscribes before exposing
the final initial snapshot. Quartz's begin/end callbacks invalidate the shared
context immediately; all four edges use orientation-aware predicates. Changed
geometry discards the current sample and resets the two-contact gate.

The event tap retains the context epoch sampled before interpreting the event.
It must not read a replacement epoch when publishing: the display callback can
invalidate context from another thread even while the tap owns its state mutex.
`CaptureGeometryEpoch-queue-time-identity-mutant` reproduces that race. The
corrected model checks observation, publication and consumption separately.

Native event routing is a second boundary. The audited backend queues
`(Position, CaptureEvent)`; `InputCapture::poll_next` then looks up the current
`position_map`. Thus an old position event can acquire a new incoming handle
after Leave/re-entry. Removing only already-mapped entries from `pending` in
`destroy` does not remove that backend event. This is the source correspondence
for `NoStaleNativeMapping`. Native events now retain their position registration,
context epoch and release-delivery epoch through both queues. The wrapper
rejects obsolete producers before looking up current handles. Mac and Windows
native create/destroy/release operations wait for their native worker's result.
Libei and layer-shell focus events retain their producer context too. Service
notifications, pending preparation, capture permits and commit authorization
carry/check the same context; a geometry change cancels an old preparation.

### Native capture and release

The audited Mac callback holds `InputCaptureState`'s mutex across
`event_tx.blocking_send`. The capture consumer can simultaneously await
`release()`, whose producer requires that mutex. A full queue closes the wait
cycle found by `NativeCaptureQueue` at both small bounds and capacity 32.

Source tracing also found a distinct ordering gap: the callback queues
`ProducerEvent::Grab` separately from publishing Begin. A Release already in
the producer queue can complete before that Grab runs. The correction must
complete the native grab before publishing Begin, propagate a failed grab,
and release the mutex before waiting on the data queue. These changes are
implemented. A release advances the delivery epoch before its completion
receipt, so a previously produced Begin cannot reactivate capture afterward.
Termination closes the data receiver before awaiting release, waking a blocked
sender. Failed cursor-show state survives backend recreation for another
attempt. Native check/tests pass, and the corrective rollout observed normal
Mac entry and return. Queue-saturation and native-failure timing remain
unverified in the live system.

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
   Leave records an ended identity even when it overtakes Enter; an old Leave
   cannot lower that high-water record. This reordering is exercised through
   the real DTLS idle/Leave/re-entry test.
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

The source corrections now extend beyond ownership wiring:

- `input-emulation/src/lib.rs::consume` records possible downs before awaiting,
  but removes ups only after the backend accepts them. Cleanup attempts every
  saved key/button and retains exact failures. `destroy` propagates failure;
  backend recreation retries pending releases before publishing readiness.
  Wlroots propagates failed critical-input flushes instead of reporting a
  discarded key/button event as successful.
- Mac construction/posting errors are reported; missing button location is an
  error rather than a panic. Repeat cancellation is owned by handle/key and
  stops repetition only; the exact requested key-up is submitted independently.
  Mac button/modifier bookkeeping is scoped by handle. Windows also cancels
  only the matching handle/key repeat task.
- Mac `center_pointer` now uses the non-event-posting cursor warp, followed by
  cursor-position and display-identity readback. Failed verification prevents
  Enter acknowledgment. There is no posted centering event remaining after the
  synchronous call. This follows the documented
  [Quartz warp contract](https://developer.apple.com/documentation/coregraphics/cgwarpmousecursorposition(_:)).
- `Event::Renew` rejects an old identity without revoking another current visit.
  A matching visit that loses readiness still follows failure fallback.
- `release_to_server` revokes logical authorization. The new native release
  receipt, described below, separately controls fallback completion.

API acceptance remains distinct from physical OS delivery. The old proposed
`InputReleaseLifecycle` clean-state checks assumed a hypothetical trusted
observer; that observer has not been added to production. The implemented
accounting check is `InputReleaseLifecycleConsume-implemented`, while
`InputReleaseLifecycleConsume-native-delivery-boundary` intentionally retains
the counterexample to treating accepted injection as observed OS release.

## Verification and remaining work

The native-completion correction uses two independent observations: verified TV
state and completed local capture release. Startup, an autonomous TV fallback,
an HTTP cancellation, and a controller restart can all finish TV work before
the capture process reports its native result. Delayed reports must also be
unable to clear a later grant. The selected contract therefore adds a controller
process identity and a monotonically increasing capture generation. Granting
remote capture invalidates local confirmation; controller startup begins
unconfirmed. The controller may restore the display immediately, but remains
in `fallback_input_pending` until the matching capture generation is confirmed
local. Logical owner fields describe revoked authorization and are not a native
completion receipt.

The server-role Lan Mouse process reads that generation, revokes its local
permit, awaits native release, and only then reports completion over the
authenticated controller API. A changed controller process or grant generation
rejects the old report. Startup reconciliation and reconciliation before a new
preparation recover lost reports and process restarts; failed native release
never produces a positive receipt. This contract is wired through server-role
startup/idle reconciliation, preparation, cancellation and shutdown. Controller
API version 3 adds authenticated `GET /internal/capture` and
`POST /internal/capture/released`. Reconciliation uses the existing renew
interval and switch-task serialization. A new transaction advances the fence
before its pre-grant work, so an old duplicate receipt cannot cancel a new
preparation either. The receipt is a separate action in the handoff model;
`NativeCaptureReceipt` separately checks GET → native release → POST, failures,
packet duplication/loss and controller restart.

| Correction | State |
|---|---|
| Ownership through capture/service/wire/emulation; exact packet lengths | Implemented; Linux and native Mac/Windows check/tests pass. |
| Incoming application registry/reader ownership and replacement fencing | Implemented with the ownership change; application cleanup only, dependency limits above remain. |
| Mac grab publication and queue mutex ordering | Implemented; component/native checks pass and normal Mac entry/return was observed. Queue-saturation and failure timing remain unverified live. |
| Fresh geometry, geometry-bound intent and producer-bound event routing | Implemented; observed-generation checks pass under stated native notification/snapshot assumptions. Native check/tests pass; physical acceptance pending. |
| Input-release error accounting and Mac native-effect errors | Implemented; local error-injection regressions and API-accounting model pass. OS delivery is a separate unverified boundary. |
| Controller stale renewal and native-release completion | Implemented; reducer, HTTP, release-port regressions and receipt component checks pass. Selected handoff checks completed; unrestricted exploration is inconclusive. |
| Native builds and coordinated deployment | Recovery update completed through Ansible at `2aaa20f7`, with matching running revisions and both peer capabilities verified; Windows used the existing raw transport as detailed below. |
| Linux Layer Shell retreat delivery | Source correction, 98 affected Rust tests and focused TLC checks pass; native two-contact transfers to both peers and their ordinary returns were observed. |
| Combined Linux verification and usage documentation | Full workspace check/tests and clippy passed; affected tests rerun after the final controller/release-port change. Usage guide added. |

The ownership-only verification used the existing offline dependency cache, without modifying
it. `cargo check` passed with the existing `start_service` warning. The initial
test invocation was blocked at socket bind by sandbox `EPERM`; the same suite
passed with localhost socket access. Workspace all-target/all-feature clippy
also completed; remaining warnings are outside this correction. Canonical logs are
`tempary/edge-formal-20261113/ownership-cargo-check-final.log` and
`ownership-cargo-test-final.log` in that directory.

Before the native correction, SANY accepted the then-unchanged `EdgeHandoff` model. The bundled `tla-check` runner
completed the twelve `corrected-{service,wire,input,leave,ack,lost-leave}-
{mac,windows}-witness` configurations without violations. Their inputs and
machine-readable results are under `ownership-check-inputs/` and
`ownership-check-runs/` in the same evidence directory. Bounds remain two peers,
two visits, two backend sessions, two wire messages, and TTL two, as specified
in the audit. These are selected schedules, not exhaustive all-interleaving
implementation checks. They do not discharge geometry, native centering,
controller fallback ordering or dependency resource reclamation.

### Current local qualification

The full Linux workspace/all-feature run completed with 252 passing tests and
two pre-existing ignored clipboard desktop tests. After adding the two release
receipt-port regressions, the affected Lan Mouse/controller run passed 84
library tests, three binary tests and 75 controller tests. The real DTLS test
was then extended for Leave-before-Enter; all 87 Lan Mouse tests passed again.
The capture/emulation suites contributed nine/four passing tests to the full
workspace run. These runs do not compile the Mac/Windows conditional modules.

`cargo check --offline --locked --workspace --all-features` and workspace
all-target/all-feature clippy completed using the existing offline cache
overrides. Clippy reports warnings, including the extended libei function's
argument count; it is not a warning-free result. The canonical local logs are
`combined-workspace-tests.log`, `combined-final-check.log`,
`combined-final-clippy.log`, `combined-final-affected-tests.log`, and
`leave-before-enter-{check,test}.log` under
`tempary/edge-formal-20261113/`.

The added source-correspondence models use the same installed Java/TLC identity
recorded in the audit. SANY accepted the modified/new modules. No new
configuration uses a state/action constraint or symmetry. Deadlock checking is
enabled; models with an explicit idle self-loop establish only relation
totality by that check. Native OS scheduling/permission recovery is never
silently forced by the safety specs.

| Model/configuration | Checked scope and result | Generated / distinct / depth |
|---|---|---|
| `NativeCaptureOrdering` | Two contacts/releases, queues of two; no delayed grab or stale raw Begin; finite queues eventually settle under worker fairness | 331 / 147 / 11 |
| `NativeCaptureReceipt` | Two controller sessions, two generations per session, two pending packets; idle/confirmation requires local native state and stale receipts cannot revoke a visit | 60,068 / 8,917 / 34 |
| `NativeCaptureReceipt-recovery` | Quiescent recovery with successful native completion and returning/delivered HTTP work | 149 / 45 / 14 |
| `CaptureGeometryEpoch` | Two visits/changes, separate observation and publication; context fencing and queue settlement | 46,893 / 9,791 / 27 |
| `CaptureGeometryEpoch-expanded` | Three visits/changes with the same properties | 265,828 / 51,116 / 29 |
| `InputReleaseLifecycleConsume-implemented` | Held/unheld × down/up × key/button and failure/cleanup accounting | 542 / 294 / 8 |
| `EdgeHandoff-implemented-*` selected schedules | Both peers, stale native/service/wire work, lost Leave, synchronous centering and recovery | 24 passes; four deliberately false reachability invariants violated as intended |

The geometry passes assume a coherent motion/geometry sample and Quartz's
documented [before/after reconfiguration callbacks](https://developer.apple.com/documentation/coregraphics/cgdisplayreconfigurationcallback).
Missing notifications remain an explicit failing configuration, including
equal-value changes that a snapshot alone cannot detect. The queue-time epoch
mutant, removed event-fence mutant, asynchronous-grab mutant and unfenced
receipt mutant all fail their intended invariants. Positive witness runs reach
return after idle, a remote grant, an unconfirmed fallback, failed release
followed by successful confirmation, and an old receipt crossing restart.
The native-delivery boundary configuration also fails as intended: successful
injection API return is not proof of OS processing. Raw logs retain the exact
counterexamples; these are not production passes.

The new integrated handoff configuration includes the receipt as an independent
action, successful reconciliation when failure preceded the native grab,
one-shot grab permits, supersession before preparing a newer incoming visit,
and synchronous native centering. Its implemented wire has no Leave-ack packet;
historical witness driver drain steps become stuttering in that mode.
The safety-only `SafetyView` omits six diagnostic fields, quotients the two
readiness flags by their only observed conjunction, and ignores serial values
only while their associated command/retry is absent. Every transition that
makes such a command live assigns its serial afresh. These fields do not
affect enabledness or the configured safety predicates. The quotient also
hides grant/observation epochs and gesture targets outside their reading
guards, and old centered epochs when neither an entered visit nor an
acknowledging Enter can use them. New preparation/centering assigns those
values before they become relevant again; `ProjectionFacts` checks the
supporting grant/verification phase facts. Witness and temporal
checks do not use this view. This is a manually justified state quotient,
not a mechanized refinement proof.

The 28 selected handoff configuration results are retained as
`EdgeHandoff-implemented-*-qualification.log`. They include successful recovery
when the grant expired before native grab (22 generated / 9 distinct / depth 5).
The unrestricted projected safety check was interrupted by the agent after
the last reported 58,285,637 distinct states, depth 28, with 19,981,518 states
still queued. No invariant failure had been reported, but the graph was not
exhausted. This is **inconclusive**, not a pass, a TLC failure, or proof of the
combined implementation. The interruption limits additional pre-native-build
exploration while native source transfer remains unapproved; it does not
discharge the remaining full-graph check.

The first run used 12 workers and recorded its progress in
`handoff-implementation-quotient.log`. A recovery attempt with 16 workers failed
because `EdgeHandoff-12.chkpt` did not exist. Recovery with the original 12
workers and fingerprint polynomial 106 succeeded from 40,124,475 distinct
states; its log is `handoff-implementation-recovered-same-workers.log`.
Generated-state counters restarted on recovery, so they are not reported as
one cumulative total. The resumable checkpoint is
`tempary/edge-formal-20261113/handoff-implementation-quotient-states/26-11-13-09-37-47.413/`.
Superseded/interrupted exploratory runs are also not passes.
The exact config bounds remain two peers, two visits, two receiver
sessions, four release serials per peer, two wire/service messages and TTL two.

Native verification was initially blocked by automatic approval review of
`ansible -i deploy/inventory.ini mac_desktop -m ansible.builtin.copy`: it rejected
the tracked-source patch to the existing Mac build checkout because destination
and payload authorization were not explicit enough. No workaround or remote
installation was used to bypass that boundary. The user subsequently approved
the source transfer and deployment. The [usage guide](usage-guide.md) records
the normal operational and acceptance steps.

### Native platform qualification

The approved source patch was applied to the existing Mac and Windows build
checkouts, retaining their unchanged offline dependency caches. Native
`cargo check --frozen` and the existing no-GTK package test suites passed on
both hosts: 183 passing tests on macOS and 178 on Windows, with two existing
Windows desktop clipboard tests ignored. Logs are
`native-macos-tests.log` and `native-windows-tests.log` under the evidence
directory. These tests do not exercise a physical cross-host switch.

The Mac compiler exposed a missing direct `tracing` dependency and two
unsupported `CGPoint` equality comparisons, one in production centering
verification and one in its existing test. The correction adds the already
locked tracing version to the Mac target's dependencies and compares the
coordinates explicitly. No dependency package, version, checksum or source
was changed. Linux workspace/all-feature check, the four affected emulation
tests, affected clippy and formatting checks also passed.

The extra native Mac clippy invocation aborted before linting because its
configured stable toolchain lacks `librustc_driver-b13c10ba7376e57c.dylib`.
This is a toolchain failure, not a lint or test result; Linux clippy remains
the completed lint check. The first Windows check wrapper also treated ordinary
Cargo stderr progress as a terminating PowerShell error. Running the same
checks with CMD capturing their output resolved that wrapper failure; both
native checks then returned success.

### Coordinated rollout and live checks

After committing the native corrections as `61ed916`, the existing deployment
command completed with native tests enabled:

```sh
ansible-playbook -i inventory.ini playbook.yml
```

The recap reports zero failed and unreachable hosts: Linux 42 successful
tasks, macOS 35, Windows 53, and localhost 11. The complete log is
`tempary/edge-formal-20261113/ansible-deploy-61ed916.log`. Native builds used the
normal deployment cache archive for the updated lockfile, generated offline
from the unchanged existing dependency sources.

The installed Linux, Mac and Windows Lan Mouse binaries all report source
revision `61ed9160`. Linux's two user services are active; the Mac LaunchAgent
and Windows scheduled supervisor are running. Both peers report `alive`,
`keyboard_ready` and `pointer_ready` as true, and each native peer reports the
same Linux build identity. The platform compilers were Arch Rust 1.99.1,
Mac stable Rust 1.97.0 and Windows stable GNU Rust 1.98.0 respectively.

The controller reports API version 3, `ready=true`, phase `idle`, local logical
owners, `native_capture_local=true`, `fallback_required=false` and no last error.
Its startup log records `FallbackInputPending` followed by
`native_capture_released` → `Idle`; this exercises the production startup receipt
path. It does not establish every failure/restart interleaving or OS event delivery.

Controller `remote_online` remained false with `observed_at_ms=0` on both peers,
while live Lan Mouse readiness was true. Source tracing confirmed that these are
uninitialized controller observations: `SwitchController::prepare` publishes
target readiness before submitting Enter. That ordering already existed in
`425ef85`. No switch request had occurred since restart, and all switch counters
were zero. Therefore controller `remote_online` is not a continuous fleet-health
feed; the live peer check here uses `lan-mouse cli list --json`.

Linux descriptor snapshots were 23–24 during the rollout's Windows reconnect
traffic; the deployed Mac daemon had 16 numeric descriptors. No exhaustion was
observed in these samples. These are bounded live observations, not a leak stress
test or proof of unconditional dependency resource reclamation.

The earlier installation completed, but the subsequent user check disproved
functional completion, as detailed below. The corrective rollout subsequently
observed Linux → macOS/Windows → Linux operation with two-contact return gates.
Scroll direction, display reconfiguration and held-input failure cleanup still
need acceptance evidence. The unrestricted TLC graph and extra Mac clippy check
retain the limits above; neither is reported as passing.

### Linux outgoing gesture regression after `61ed9160`

The user reported no response when crossing either Linux edge. Live logs at
17:01–17:02 local time show native pointer entry and confirmed pointer lock,
`CaptureEvent::Begin`, and `edge intent primed` on both handles. They also show
native pointer Leave and a queued event, but no delivered `EdgeRetreated`, no
confirmed intent, and no controller switch request. Evidence is retained in
`tempary/edge-formal-20261113/linux-no-switch-20261113.log`.

The affected production path is Layer Shell Leave/Unlocked → native queue →
`InputCapture::poll_next` → `CaptureTask` → `EdgeIntentGate` → controller
preparation. Both native callbacks copied `focused_source` before `ungrab`.
`ungrab` advances the delivery epoch. They then queued retreat with the copied
old epoch, so the wrapper correctly rejected it as stale. The first contact
could prime the gate, but every subsequent contact lacked retreat evidence.
The new delivery fencing introduced this regression; peer connectivity and the
controller's initial observation cache were not its cause.

Both callbacks now use `queue_released_retreat` after native release. It binds
the completed retreat to the post-release delivery epoch while preserving the
registration and geometry context captured with the observation. The wrapper's
raw-event fence remains strict, so old Begin/input and obsolete geometry or
registration remain rejectable. Unit regressions cover all four edge positions,
stale Begin, geometry invalidation and absent focus. Workspace/all-feature
`cargo check`, 11 capture tests, 87 Lan Mouse tests, workspace all-target/all-feature
clippy and formatting passed. Clippy retains existing warnings.

`NativeRetreatDelivery` checks the producer → queue → consumer → second-contact
path for all four edges and both Leave/Unlocked callbacks. It includes independent
geometry/registration invalidation and an additional release after publication.
The two contacts are supplied by the scenario; weak fairness applies only to
runnable callback/queue/contact processing. No fairness forces recovery or a new
human gesture. Bounds are two queued events, delivery values 0–2, and geometry
and registration values 0–1. Deadlock checking is enabled with an explicit
completed-state self-loop; no constraints, symmetry or view are used.

SANY passed using the audit's Java/TLC identity. The corrected configuration
completed at 648 generated / 336 distinct states / depth 8. The old-identity
configuration fails `CurrentGestureCompletes` (226 / 136 / 5); the deliberately
rebound-context mutant fails `NoObsoleteObservationAccepted` (257 / 174 / 5).
The confirmed-gesture witness is reached (226 / 138 / 5). These are bounded
source-correspondence results, not physical or full integrated-system proof.
Runner inputs and results are under `retreat-check-inputs/` and
`retreat-check-runs/` in the evidence directory.

### Corrective rollout and native switching results

The correction was committed as `34c3cde` and deployed with the same existing
Ansible command. All three native build/test/install sequences completed:
Linux 39 successful tasks, macOS 34, Windows 52 and localhost 11, with zero
failed or unreachable hosts. The log is `ansible-retreat-correction.log` in the
evidence directory. All three installed Lan Mouse instances report
`34c3cde8`; Linux sees both peers alive with keyboard and pointer ready.

The installed Hyprland native cursor dispatcher supplied two contacts separated
by inward retreat on the actual Layer Shell surfaces. The old running binary
produced two Begin events but no delivered retreat. The same sequence against
the corrected Linux service delivered `EdgeRetreated`, confirmed intent and
reached preparation. This is production native-event-path evidence, rather
than a synthetic call into the gate. It does not establish physical mouse
feel or scroll direction.

At 17:34:34 Linux local time, the Windows transfer reached `RemoteOwned`, with
TV readback and both input owners set to `left`, Enter acknowledged and the
lease renewed. At 17:34:47, its ordinary return emitted `PeerReleaseRequested`
and restored the controller display and native local capture. Windows native
logs show return intent primed, inward retreat and the second contact confirmed;
its clock was approximately 20 seconds behind Linux. The later attempted test
cleanup used an incorrect HTTP path and returned 404; it did not cause this
already-completed return.

An earlier Mac attempt during the rollout reached TV switching but was cancelled
on a heartbeat/readiness loss before grant. Separately, the Mac reported display
power state 0 and the TV reported no right-input video signal. A short native
`caffeinate -u -t 2` diagnostic changed display power state to 4. With the display
awake and the rollout settled, the native gesture at 17:42:31 reached
`RemoteOwned`, TV readback and both owners `right`, Enter acknowledgement and
repeated lease renewal. At 17:42:43, its ordinary return restored Linux.
Mac native logs show the primed → retreat → confirmed sequence for the incoming
return handle; the Mac clock was approximately seven seconds behind Linux.
This demonstrates awake-display operation. It does not prove that display
sleep caused the earlier heartbeat loss.

The repository's [WakeDisplay design](WakeDisplaydesign.md) describes the
online-peer/asleep-display/no-video condition, but its automatic wake protocol
is not implemented. The diagnostic wake is not a production fix for that gap.
No permanent power configuration was changed. Normal operation currently
requires the target display to be awake.

Matching Linux lifecycle evidence is retained in
`retreat-native-transfer-results.log`; the Mac native return evidence is in
`retreat-macos-native-return.log`. Final controller status is `ready=true`,
`idle`, display and both logical owners `controller`,
`native_capture_local=true`, `fallback_required=false`, and no last error.

### Windows recovery after a locked-desktop centering failure

At Windows local time 18:28:34, Security event 4800 records workstation lock.
The 18:34 Enter attempt reached `WindowsEmulation::center_pointer`, but
`SetCursorPos` returned failure. The Win32 error wrapper reported error code
zero; that diagnostic does not mean the cursor operation succeeded. Enter was
not acknowledged, and emulation readiness became false. Security event 4801
records unlock at 18:36:40, yet the connected peer continued advertising both
input capabilities as unavailable. Original evidence is retained in
`windows-switch-native-error.log`, `windows-switch-session-events.log` and
`windows-switch-latest.log` under the evidence directory.

The persistent failure is caused by error classification: the old cursor
failure mapper converted the error to generic `EmulationError::Io`.
`EmulationTask::run` only schedules automatic recovery for errors classified
as transient input unavailability. Consequently the failed center disabled
emulation and waited indefinitely for explicit re-enable, even after unlock.
The session lock is consistent with the Win32 input-desktop precondition;
the zero error code does not independently identify which native precondition
failed. The subsequent readiness latch is established by the source path and
live state, independently of that uncertainty.

Cursor-operation failures now retain a distinct `WindowsCursorPosition` error
and use the existing automatic recreation timer. Backend creation checks
`GetCursorPos` before the existing zero-motion `SendInput` probe, so inaccessible
cursor state cannot pass that probe merely because injection is accepted.
This does not assert that cursor reads prove every later write will succeed:
a later centering failure remains fallible and takes the same recovery path.
Readiness is published only after existing pending input-release recovery.
An unsuccessful Enter is still rejected; recovery does not replay it.
No power, lock, desktop security or display selection setting is changed.

Linux workspace/all-feature `cargo check`, 256 tests (two existing ignored)
and workspace/all-target/all-feature clippy passed, with existing warnings.
Native Windows `cargo check --frozen -p lan-mouse -p input-emulation
--no-default-features` and all ten input-emulation tests passed through
Ansible raw against the transferred first-party source patch. Native checks
used the installed GNU toolchain and existing offline dependency cache; no
dependency source or configuration was changed. Their log is
`windows-recovery-native-checks.log`.

`WindowsCursorRecovery` supplies one failed cursor-centering attempt, four
initial cursor-read/injection combinations and an optional external restoration
of native access. It checks the worker's cleanup, timer, probe and generation
states (epochs 1–3), excluding held input, transport, TV and OS internals.
Weak fairness applies to failure processing, completed cleanup, the retry
timer and available probe results. It does not force unlock or another gesture.
Deadlock checking is enabled with explicit terminal self-loops and no state
constraints or reductions. SANY passed. TLC `2026.09.03.193042` completed the
corrected model: 40 generated / 22 distinct states / depth 7, all three
invariants and `RecoveryAfterUnlock` passed. The old latch fails that liveness
property (26 / 14 / 4); removing the cursor probe fails
`NoFalseProbeRecovery` (32 / 20 / 5); the restored-readiness witness is reached
(35 / 21 / 6). This component check does not replace the earlier unrestricted
integrated check, which remains inconclusive.

Deployment and live verification of the new revision remain blocked by the
Windows Ansible module bootstrap returning exit 1 with empty stdout/stderr,
before the requested `win_command`/`win_shell` module runs. Raw commands and
native checking work. A separate native PowerShell child also exits -1 with
empty stdout/stderr for Microsoft's documented UTF-16LE/base64 encoded form
of the fixed command `Write-Output ENCODED_ALIVE`. The equivalent plain
`-Command` succeeds. Generating the encoding on Windows and capturing the
child's streams directly with explicit pipe handles reproduces the failure,
independently of Ansible's module and output handling. Evidence is in
`windows-encoded-command-native.log` and
`windows-encoded-command-captured.log`; the underlying Windows startup cause
remains unidentified. Current shell configuration matches the Windows SSH
default shell; security-product/event inspection has not established a
security block. No third-party Ansible source or host security policy has
been modified. A targeted explicit backend re-enable restored live readiness
on the old revision, but that is not deployment or acceptance of this fix.
Windows locked again at 18:58:12 local time; a normal interactive unlock is
also required before live switch acceptance can continue.

### Subsequent sign-in, credential change and runtime qualification

Security event 4801 confirms sign-in at Windows local time 19:54:21. The
user-requested account password change completed at 20:06:27 through the
account's own `ChangePassword` operation. The separately approved existing
controller SSH public key was installed first with administrator/SYSTEM-only
file permissions. Independent fresh key-only SSH logins succeeded before and
after the password change. Stale login/become password fields were removed
from the ignored inventory and replaced with the existing private-key path.
The console-only restriction for blank-password network logins remains enabled.
No credential value is included in the evidence logs or tracked documentation.

The disabled emulation backend was subsequently re-enabled through its existing
local IPC endpoint, keeping the connection open until `EmulationStatus=Enabled`.
Linux then observed both input capabilities ready at receiver generation
`2435712470454123169`. This restores readiness on the installed `34c3cde8`;
it does not install or qualify the permanent recovery correction.

Normal Ansible modules still fail in Windows PowerShell 5.1 after sign-in and
fresh key authentication. The already installed PowerShell 7.4.20 successfully
executes the same encoded command. Ansible's existing `ansible_pwsh_interpreter`
setting selects it, but real module execution then fails because 7.4 lacks
`ConvertFrom-Json -DateKind`, used by the installed Ansible 2.21 exec wrapper.
The [Ansible target-runtime matrix](https://docs.ansible.com/projects/ansible/latest/reference_appendices/release_and_maintenance.html)
lists 7.6 LTS for Ansible 2.21. This identifies the unsupported 7.4 interpreter
attempt; the underlying Windows PowerShell 5.1 startup defect remains unresolved.
The user rejected the proposed side-by-side 7.6.6 runtime addition and
repository-owned deployment adapter. That proposal is cancelled. No runtime
has been added or upgraded and no third-party source has been patched.
The deployment failure is separate from the running Lan Mouse incident;
it does not establish PowerShell as a cause of failed input switching.

Evidence includes `windows-password-change.log`,
`windows-approved-key-install.log`, `windows-signedin-backend-recovery.log`,
`windows-module-after-signin.log`, `windows-module-key-auth.log`,
`windows-existing-pwsh-encoded.log` and `windows-module-pwsh7.log` in the
temporary evidence directory. Deployment and live acceptance of the permanent
correction remain incomplete.

### Failure after the password change and temporary backend recovery

The next user attempt again failed on installed revision `34c3cde8`. Linux
request epoch 14 began at 20:40:11.254 and fell back at 20:40:16.302 with
`target_signal_absent`. Request epoch 15 began at 20:40:18.390, reached
`RemoteOwned` at 20:40:18.641 and fell back at 20:40:19.982 with
`active_peer_readiness_lost`. Later confirmed gestures were rejected because
both Windows input capabilities were false at receiver generation
`2435712470454123170`.

Windows' separate clock records a new lock (4800) at 20:39:08, keyboard wake
(507) at 20:39:54, the same cursor-centering error at 20:39:58, and unlock
(4801) at 20:40:19. The native log explicitly reports
`not acknowledging enter ... pointer_centering failed`. These timestamps are
reported in their original host clocks; the Windows clock remains behind Linux.
The password change did not disable locking. The old backend again failed
before unlock and remained disabled afterward. The temporary re-enable and
readiness check did not establish a durable switching correction.

Original evidence is retained in `windows-still-fails-latest-linux.log` and
`windows-still-fails-latest-native.log`. The permanent source correction remains
committed but undeployed. The subsequent user instruction rejects runtime
installation; neither that proposal nor its deployment adapter is authorized.

### Signed-in comparison without runtime changes

Windows locked again at 20:55:22.708 and unlocked at 21:10:10.773 in its
own clock. Before recovery, the same running process (PID 13828, interactive
session 1, installed revision `34c3cde8`) still had a live network connection
but advertised both input capabilities as false. The user reports that two
Enter presses dismiss the lock/sign-in screens with the empty password.
That does not mean Windows ceased locking: the Security log records both
state transitions, and LogonUI was present before the reported sign-in.

After confirming sign-in, the existing IPC re-enable operation returned
`EmulationStatus=Enabled`; Linux then observed both capabilities true at
receiver generation `2435712470454123171`. This is an explicit recovery of the
old backend, not automatic recovery or deployment of the committed correction.

The actual Linux compositor contact → inward retreat → second-contact sequence
then created request epoch 20 at Linux local time 21:12:53.521. The controller
verified the left TV input and entered `RemoteOwned` at 21:12:54.024, with
keyboard and pointer owners `left`; Lan Mouse received the Enter acknowledgement.
At 21:12:58.528, `PeerReleaseRequested` initiated the return. Windows' native
log independently records its incoming return handle's primed → retreat →
confirmed sequence. The controller returned to `Idle` at 21:12:58.830 with
the display and both owners `controller`, native local capture confirmed,
no required fallback and no last error. Windows' clock was about 20 seconds
behind Linux; the original timestamps have not been silently aligned.

This comparison establishes a working signed-in forward/ordinary-return path
on the unchanged installed binary after explicit backend recovery. It supports
the diagnosed persistent-disable mechanism; it does not establish automatic
lock/unlock recovery, physical screen appearance or acceptance of the new fix.
The correction remains **Implementation incomplete** until deployment and its
native recovery acceptance complete. No PowerShell runtime, security policy,
lock setting or third-party source was changed for this comparison.

Evidence is retained in `windows-post-rejection-recovery.log`,
`windows-post-rejection-switch-linux.log` and
`windows-post-rejection-switch-native.log` under
`tempary/edge-formal-20261113/`.

### Recovery correction rollout at `2aaa20f7`

The user explicitly requested deployment. The Windows `win_command` preflight
still failed with exit 1, empty module stdout and no JSON result. Plain SSH and
Ansible's existing raw transport worked. The update therefore used raw Ansible
commands for the existing Windows installation's native check, tests, build,
binary replacement and supervisor verification. No runtime was installed,
dependency source changed, third-party adapter added or host lock policy changed.
The normal Windows module bootstrap remains unresolved; this rollout does not
qualify that route or first-time host provisioning.

The normal playbook prepared the current source bundle with the unchanged
`a1c2a6e4b1ad` dependency archive. SFTP transferred the first-party bundle to
the existing Windows build path. Its SHA-256 was checked before updating the
disposable source checkout to full commit
`2aaa20f7f7d2c6ec12c3b2c264c309641df3118b`. The exact previously tested local
source patch was preserved and checked before replacement; the existing Cargo
configuration, dependency cache and installed GNU toolchain were retained.

Windows frozen metadata resolution, `cargo check --frozen -p lan-mouse -p input-emulation --no-default-features`,
the existing eight-package no-GTK test command and the
`lan-mouse-release` build passed. The tests report 179 passed, none failed and
two existing clipboard tests ignored. The release build completed in 4m 27s.
The initial deployment check incorrectly applied PowerShell's array `-notmatch`
operator to multiline version output; checking the joined string correctly
confirmed `commit_hash:2aaa20f7`. No source correction or repeated test run was
needed for that verification-command defect.

The first replacement attempt stopped at the interactive-desktop guard before
stopping or replacing the running daemon. Windows then became unreachable with
`No route to host`. When connectivity returned, console sign-in at Windows
local time 21:46 and Explorer ownership for Cecilia in session 1 were confirmed.
The preserved release candidate had the same digest. Replacement then completed
with the existing scheduled supervisor: daemon PID 4128 in session 1, parent
supervisor PID 11300 and task state `Running`. Configuration, certificate and
wrapper byte hashes were preserved, and the certificate fingerprint matched
the inventory. The installed candidate SHA-256 is
`25a008e1afaa5ce737ffa022bcc3164157f2cbe69b9b2b69368ce68e9c5ab3b3`.
The old executable is retained in the Windows build checkout's `tempary/`.

The existing playbook then completed for `localhost:linux_desktop:mac_desktop`.
Linux's native package tests/build, controller tests/build and service readiness
checks passed. The Mac native tests/build and persistent signing-identity checks
passed, and its LaunchAgent restarted. The recap reports Linux 39 successful
tasks, Mac 34 and localhost 11, with zero failed or unreachable hosts in that
playbook run. The separate Windows raw installation returned success. Linux
and Mac used their existing toolchains and dependency caches.

Post-installation checks found source revision `2aaa20f7` on all three hosts.
Linux observed both peers alive with keyboard and pointer readiness true; the
controller was ready and idle with display/input owners `controller`, native
local capture confirmed, no required fallback and no last error.

The first native compositor test did not deliver either contact to Lan Mouse
and created no switch request. Follow-up inspection found Linux's `hyprlock`
process active;
the actual Layer Shell barriers were present at both display edges for the new
daemon, and DPMS was on. The user then confirmed both desktops were unlocked,
and the lock process had exited before repeating the same gesture. The idle
status from the locked attempt is not counted as successful two-contact or
lock/unlock recovery acceptance. No lock process or security setting was
changed by the agent to obtain a passing result.

On the unlocked run, first contact primed the native gate and left the controller
idle with local owners and no active request. Retreat and second contact then
confirmed the gate and created request epoch 24. At Linux local time 22:07:33.839,
the controller entered `RemoteOwned`, observed TV input `left`, assigned both
input owners to Windows and received the Enter acknowledgement. Renewal
continued at 22:07:38, 22:07:43 and 22:07:48. At 22:07:48.938, a peer release
started the ordinary return; Windows' separate clock records its incoming
handle's primed → retreat → confirmed sequence at 22:07:25–26. At Linux
22:07:49.287, the controller was idle with the display and both input owners
restored locally, native local capture confirmed, no required fallback and
no last error. No manual controller-cancel request was used for that return.
Windows also reported its connected Linux peer at `2aaa20f7`.

This establishes the new revision's normal native Windows entry/ordinary-return
path after an unlocked start. A locked-Windows centering failure followed by
automatic recovery was not induced during this rollout; its live failure timing
remains unverified despite the native regression and bounded model results.

Rollout evidence is under `tempary/edge-formal-20261113/deploy-now-*.log`,
particularly `windows-candidate`, `windows-install-resumed`, `linux-macos`,
`windows-startup` and `macos-version`. The new native run is retained in
`deploy-now-native-switch-{linux,windows}.log` and
`deploy-now-windows-unlocked-entry.json`; final controller state is in
`deploy-now-final-controller.json`. Deployment and the normal Windows round trip
are verified; locked-Windows recovery acceptance and the earlier unrestricted
formal/native-OS limits remain explicit.
