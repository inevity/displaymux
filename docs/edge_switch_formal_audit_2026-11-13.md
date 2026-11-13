# Edge-switch formal audit, 2026-11-13

Status: the 125 retained new finite configurations have been checked. They
**refute qualification of the current implementation and the combined proposed
handoff contract**. Runtime-fix completion state: **Implementation incomplete**.
No further production deployment occurred during this checking phase.

Implementation resumed after the audit. Current source correspondence and
correction status are maintained in the
[implementation record](edge_switch_code_correspondence_2026-11-13.md).

## Boundary and evidence

The requested behavior is Linux to macOS/Windows switching and the return to
Linux, with first contact, inward retreat, and a second contact required for an
ordinary edge switch. Emergency release and failure recovery remain separate.
The audit also covers the input-inactivity return failure, transport resource
cleanup, and input state at return. It preserves the full producer, queue,
consumer, effect, and cleanup path.

The implementation baseline is commit `425ef85`, deployed on all three hosts.
The subsequent Mac bounds-refresh draft was rejected and withdrawn after
checking. Its patch is retained at
`tempary/edge-formal-20261113/rejected-macos-bounds-refresh.patch`; it was never
deployed. At the end of that formal phase, production source again matched the
deployed baseline; the subsequent implementation phase is recorded separately.

Observed evidence is retained under `tempary/macos-return-20261113/`:

- `mac-final-failure.log`: capture initialized with laptop-only horizontal
  bounds `[0,1280]` at `12:33:09Z`. At `12:33:15Z`, a pointer at `x=-288`,
  `dx=1` on the shared display was classified as a left-edge contact against
  those cached bounds. At `12:33:18Z`, a contact near `x=5` confirmed that
  incorrect boundary. Later entry reused the same stale bounds.
- `linux-final-failure.log`: distinguishes release, Leave, controller
  cancellation, and the separately observed TV fallback. Protocol acceptance
  is not proof of a visible frame or native pointer behavior.
- Earlier logs and the real DTLS tests establish that the old inactivity path
  could remove an incoming return registration while its transport and entered
  state survived. They separately establish an outgoing failed-close resource
  retention path. They do not establish that every historical descriptor was
  retained by that exact path.

## Why the earlier checks missed these failures

`TvDisplaySwitch.tla` represents cursor location as a host, assumes native
retreat evidence, and models return as a single action. Its finite configuration
limits `request_epoch` to one and `switch_epoch` to two. It cannot represent
stale pixel bounds, two different ownership visits, or old native/service/wire
events crossing a Leave/re-entry boundary. Its existing passing result is not
evidence for those omitted behaviors.

`PeerTransportRecovery.tla` checks the bounded suspect/recovery policy, not
native capture, packet provenance, or task/socket lifetime. A successful result
for it does not establish those other contracts.

## State inventory and coverage ledger

The axes below are independent. An online transport does not imply an active
ownership episode; a queued command does not imply its native effect completed;
an empty pressed-key set does not imply the OS released those keys.

| ID | Required distinction or scenario | Formal artifact / named obligation or action | Source boundary |
|---|---|---|---|
| G01 | Actual display geometry versus cached geometry | `EdgeGeometry.NoFalseNativeEvidence` | Mac `update_bounds`, `crossed`, `retreated_from_edge` |
| G02 | Callback absent, delayed, or registered after the first snapshot | `EdgeGeometry.Subscribe`, `Notification`, `Topology` | Mac initialization and display callback |
| G03 | Display activation before, during, or after handoff | `EdgeGeometry.Enter/Topology`; `EdgeHandoff.CenterPosted/NativeCenterCompleted` | native center post, callback, ACK |
| G04 | Geometry changes between first contact, retreat, and second contact, including equal-value/ABA layouts | `EdgeGeometry.NoUnprovenReturn` | native observations and service intent key |
| G05 | Administrative positioning versus genuine motion | `EdgeGeometry.Motion`, `NoFalseNativeEvidence` | native event marker and event tap |
| G06 | Native evidence queued under an old geometry or ownership episode | `EdgeGeometry.NoStaleQueuedEvidence`; `EdgeHandoff.NoStaleNativeMapping` | position queue, mapped handle queue |
| G07 | Missing/unavailable geometry must not authorize stale evidence | `EdgeGeometry.Motion`, `NoFalseNativeEvidence`, `NoMissedNativeEvidence` | query error and no-active-display state |
| E01 | First contact, held edge, retreat, second contact | `EdgeGeometry.Consume`; `EdgeHandoff.HubContact/HubRetreat/ConsumeContact` | native rearm and `EdgeIntentGate` |
| E02 | Deadline before, at, and after expiry; retreat starts a new confirmation interval | `EdgeGeometry.Tick/IntentSettles`; `EdgeHandoff.Tick/Expire` | `candidate`, `retreat`, timer |
| E03 | Different edge/target, peer role, process session, or ownership visit | `EdgeHandoff.Current/ReceiverCurrent/BackendRestart`; live same-peer edge reassignment not modeled yet | gate key, incoming handle, session |
| E04 | Both remote hosts, competing candidates, same-peer re-entry and other-peer entry | `EdgeHandoff.Request/OverlapWitnessSpec/OtherPeerWitnessSpec` | service and bundle lease |
| E05 | Idle input preserves active return authority | `EdgeGeometry.IdlePreservesReturn`; handoff stuttering preserves registration | emulation maintenance tick |
| E06 | Explicit Leave ends return intent and retry authority | `EdgeHandoff.ReceiveLeave/RegisterReturn/RetryReturn` | receiver and service Left handling |
| H01 | Grant preparation, fresh observation, commit, Enter, release, center, ACK, registration | `EdgeHandoff.Grant/NativeGrab/HubCommit/DaemonCommit/SendEnter/ReceiverReleased` | capture/service/emulation/controller awaits |
| H02 | Center posted versus native positioning actually processed | `EdgeHandoff.NoEarlyCenterAck/NoStaleCenterCompletion` | synchronous `center_pointer` and CGEvent callback |
| H03 | Duplicate Enter while pending or already entered | `EdgeHandoff.ReceiveEnter` | `enter_disposition` |
| H04 | Lost Leave followed by a new Enter on the same transport | `EdgeHandoff.LostLeaveWitnessSpec/NoStaleForwarding` | entered set versus new ownership |
| H05 | Old position event mapped to a new incoming handle | `EdgeHandoff.MapNativeContact/NoStaleNativeMapping` | backend queue versus `InputCapture.pending` |
| H06 | Old service return request processed after re-entry | `EdgeHandoff.SendReturn/NoStaleServiceReturn` | `EmulationRequest::Release` |
| H07 | Delayed, duplicated, lost, or reordered wire Enter/ACK/Input/Leave/Release/ReleaseAck | `EdgeHandoff.Drop/Duplicate/ReceiveReleaseAck`, configured `NoStale*` invariants | protocol and receive filters |
| H08 | Old renewal after a new active session | `EdgeHandoff.ReceiveRenew/NoStaleRenewal` | controller renewal validation and fallback |
| H09 | Readiness loss, session replacement, timeout, cancellation, emergency release | `EdgeHandoff.Readiness/Connection/BackendRestart/Failure/Expire`; `PeerTransportRecovery.Next` | owner invalidation and native release |
| H10 | Local input restored before asynchronous Leave and TV recovery | `EdgeHandoff.NativeRelease/ServiceReleased/LocalBeforeFallbackCompletes`; `NativeCaptureQueue.ReleaseEventuallyReports` | native release completion versus network sends |
| H11 | Input without a current receiving ownership episode | `EdgeHandoff.NoStaleInput` | listener Input handling |
| N01 | Callback holds mutex while bounded event queue is full | `NativeCaptureQueue.NoReleaseWaitCycle/ReleaseEventuallyReports` and deadlock check | event tap, consumer, release producer |
| N02 | Release success, release error, receiver closure, callback wakeup | `NativeCaptureQueue.SuccessMeansNativeReleaseCompleted/DropReceiverOnError/CallbackSeesClosedReceiver` | oneshot result and queue teardown |
| N03 | Production queue capacity 32 and capacity boundary | `NativeCaptureQueue.NoReleaseWaitCycle`, capacity-32 configs | bounded channel capacity |
| K01 | Remembered pressed keys/buttons/modifiers versus actual OS state | `InputReleaseLifecycle.NoForgottenOSDown/NoMacAcceptedButUnreleased` | emulation wrapper and native backends |
| K02 | Failed injection, ignored cleanup result, retry and re-entry | `InputReleaseLifecycleConsume.FailedUpNotForgotten`; `InputReleaseLifecycle.NoSecondCallForgetsFirstFailure/NoCleanReentryWithUnresolved` | `release_inputs`, `destroy`, proxy Remove |
| K03 | Repeat-task cancellation and handle/owner isolation | `InputReleaseLifecycleRepeat.OtherHandleRepeatPreserved/MacCleanupJoinsRepeat/ConditionalCleanupCompletion` | backend-global repeat and modifiers |
| T01 | Registry owner, application worker, cleanup Arc, dependency worker, kernel socket | `TransportLifetime.LogicalReleaseRequiresNoApplicationRefs`; `TransportLifetimeListener.NoSocketClosesWithRefs` | connect/listen/DTLS ownership |
| T02 | Close success, error, hang, timeout, owner drop, racing replacement | `TransportLifetime.CleanupEventuallyReturns/RetiredEventuallyReleased`; `TransportLifetimeListener.TerminateReturningClosesSockets` | cleanup and cancellation |
| T03 | Outgoing dedicated UDP socket versus incoming shared listener socket | `TransportLifetimeHandshake.IncomingUsesOneSocket`; `TransportLifetimeListener.OneFdPerListenerNotPerConnection` | `UdpSocket` versus virtual `UdpConn` |
| T04 | Handshake cancellation before registration and overlapping cleanup callers | `TransportLifetimeHandshake.CanceledConstructorReleasesDependencyRefs`; `TransportLifetimeConcurrent.EveryCleanupEventuallyStops` | connection creation and close CAS |
| V01 | TV command intent, observed input/signal, grant and actual native ownership | `TvDisplaySwitch.DisplayMatchesInputOwner/GrantIsFresh`; `EdgeHandoff.LocalBeforeFallbackCompletes` | SSAP actor and Lan Mouse capture |
| V02 | Wake, command/verification/grant timeouts and stale responses | `TvDisplaySwitch.EventuallyWakeSettles/EventuallyGrantSettles`; `EdgeHandoff.Observe` | request/lease/switch identities |
| V03 | TV disconnect/reconnect, manual selection, signal loss, MultiView and fallback | `TvDisplaySwitch.SSAPDisconnect/SignalLossRevert/EnterMultiView/ExitMultiView`; `EdgeHandoff.ManualTV/ObserveManualTV` | controller reducer and physical effects |

Rows describe modeled distinctions, not a claim that every property passed or
that the entire product was exhaustively checked. The results and remaining
coverage boundaries below qualify each group.

## Composition and atomicity

- Geometry evidence and handoff ownership are connected through event provenance:
  role, ownership episode, native geometry revision, event kind and observation
  validity. These are model history fields when production does not carry them.
  A field in a model packet must not be mistaken for an implemented wire field.
- Native callback/queue/release behavior is checked separately at its actual
  mutex and await boundaries. The handoff model may consume a successful native
  completion only under that component's result contract.
- Task cleanup is separate from input ownership. Closing a transport, removing
  a registry entry, canceling a worker and freeing a socket are separate steps.
  Incoming virtual DTLS connections share their listener's UDP socket; a retained
  incoming connection is not automatically one extra kernel descriptor.
- TV observation is separate from both command acceptance and native ownership.
  Native input can be released before the TV fallback succeeds; an unavailable
  TV remains degraded rather than being labeled recovered.

The composition is a source-to-model correspondence audit plus bounded component
and integrated checking. It is not a mechanized refinement proof of Rust, Quartz,
Win32, Wayland, the DTLS implementation, or the TV firmware.

## Checker identity and reproducibility

- Java: Temurin OpenJDK `21.0.13+9-LTS`.
- TLC: `2026.09.03.193042`, revision `1239539`.
- Existing installed JAR: `tla2tools-v1.8.0.jar`.
- SHA-256: `16b8cd970e07147ff91f126baecba7edd98202e5ab33220a42f8f4358ee94b2b`.
- SANY runs precede interpretation of TLC results. New runs use explicit model
  configs and metadata directories under `tempary/edge-formal-20261113/`.
- Current-behavior counterexamples, proposed-contract runs, deliberate mutants,
  and reachability witnesses are separate configurations. Expected witness or
  mutant failures are not successful production checks.
- No new model uses a state constraint, symmetry, or a view to hide failures.
  The historical TV configuration retains its documented finite constraint;
  its results are reported with that limitation.

## Results

All ten new modules passed SANY. All 125 retained configurations have completed
TLC output: 10 geometry, 50 handoff, 9 native queue, 22 input cleanup, and 34
transport configurations. The [complete configuration inventory](edge_switch_formal_results_2026-11-13.md)
records each outcome, generated/distinct states, depth and exact local log.
Counterexample statistics describe an explored prefix. They are not successful
exhaustive runs. Deliberately false witness invariants establish reachability;
they are explicitly distinct from a failed requirement.

### Geometry and two-contact intent: G01–G07, E01–E02, E05

`EdgeGeometry-current.cfg` violates `NoFalseNativeEvidence` in four states.
The handoff-only refresh candidate also fails. Refreshing on every motion
without fencing the intent's geometry revision still violates
`NoUnprovenReturn`: first contact and confirmation can belong to different
layouts, including an equal-value layout reached after intervening changes.

The proposed complete geometry contract passes `TypeOK`,
`NoFalseNativeEvidence`, `NoMissedNativeEvidence`, `NoStaleQueuedEvidence`,
`NoUnprovenReturn` and `IdlePreservesReturn`, plus `QueuedEvidenceSettles` and
`IntentSettles`:

| Configuration | Episodes / geometry changes / TTL | Generated | Distinct | Depth |
|---|---|---:|---:|---:|
| `EdgeGeometry-corrected` | 2 / 2 / 2 | 684,369 | 13,785 | 23 |
| `EdgeGeometry-expanded` | 3 / 3 / 3 | 4,237,722 | 90,438 | 27 |

Both use 11 explicit coordinate values, seven deltas, three geometry states
(laptop, shared display, unavailable), real versus administrative motion, and
one queued native observation. A coherent native event/geometry snapshot is an
explicit assumption. The proposed contract also requires an authoritative
geometry revision when consuming queued evidence. The model's revision records
history; this audit does not establish that Quartz exposes such a revision
when notifications are missed, especially for an intervening equal-value/ABA
layout. A value-equal bounds refresh alone does not implement that contract.
Weak fairness applies only to consuming queued evidence
and advancing the intent timer; display notification and successful geometry
availability are not forced. Deadlock checking is enabled, but an explicit
idle action means this is not an independent progress proof.

Removing queue fencing, positioning filtering, or idle preservation produces
the expected counterexamples. Return and re-entry witnesses are reachable.
This is a contract check, not evidence that the undeployed Mac draft implements
fresh observation, geometry revision fencing, or queue provenance.

### Handoff, ownership visits and asynchronous work: E03–E06, H01–H11, V01–V03

`EdgeHandoff` now gives macOS and Windows independent pending enters, native
centering requests, event queues, return requests and service notifications.
Its overlap witness reaches simultaneous pending work on both peers. Native
grab, service authorization, HTTP commit and Enter transmission are separate
actions; HTTP commit can race Enter transmission. Native release precedes its
network cleanup, and the service receives completion afterward. Manual TV
change and its observation are separate. Backend generation change preserves
receiver state, unlike the abstract full receiver reset; actual process death
and transport re-establishment are outside that abstraction. Release serial numbers are
separate from ownership episodes; exact serial matching drives ReleaseAck.

The source-action schedules reproduce these failures for **both** remote hosts:

- An old native position event is mapped onto a new return handle.
- A queued service return request survives Leave/re-entry on the same address.
- Delayed same-peer Release, ACK, Input, Leave and controller renewal affect a
  subsequent visit; losing Leave lets a new Enter be acknowledged as a duplicate
  of the previous visit.

The corresponding proposed identity checks pass those selected schedules.
Other-peer Release is correctly ignored by the current capture handle filter;
the two current other-peer schedules pass. This corrects an earlier overly
broad suspicion that any peer's release could cancel the active peer.

Mac centering has a separate counterexample: `CGEvent::post` returns before the
native event callback. The current early-ACK schedule fails
`NoEarlyCenterAck` with 18 generated / 16 distinct states, depth 16. Windows'
matching schedule passes because its `SetCursorPos` API effect is synchronous
in this abstraction. A Mac centering event can also outlive cancellation of its
requester. Neither API-return abstraction proves the user saw the cursor move.

**The combined proposed contract does not pass.** Both unrestricted configurations
violate `LocalBeforeFallbackCompletes`:

| Configuration | Generated | Distinct | Depth |
|---|---:|---:|---:|
| `EdgeHandoff-current` | 1,064,979 | 72,660 | 12 |
| `EdgeHandoff-corrected` | 1,080,113 | 73,183 | 12 |

The trace is first contact → retreat → second contact → grant → native grab →
failure → TV fallback command/observation → controller idle while native capture
is still remote and release is pending. An earlier draft incorrectly guarded
TV observation on native release; removing that unimplemented cross-process
knowledge exposed the failure. This is a source-supported ordering possibility,
not a claim that it caused the logged stale-geometry incident. Controller
fallback completion cannot establish local native ownership without an explicit
completion contract or an honestly represented intermediate state.

The separate `EdgeHandoff-recovery-liveness.cfg` passes with 230 generated /
92 distinct states, depth 8. It checks **eventual** local/TV recovery under a
quiescent environment and weak fairness for native recovery/release, returning
cleanup sends, service notification and TV recovery/observation. It deliberately
does not claim the already-refuted ordering invariant. No fairness requires
delivery of Leave or ReleaseAck. Completed-return witnesses reach Linux native
ownership, observed Linux TV input, no retry and removed registration for both
peers.

Handoff bounds are two peers, two ownership episodes, two backend sessions,
four release serials per peer, at most two wire messages and two service
notifications per peer, one native/mapped/return slot per peer, and TTL two.
Safety `Spec` has no fairness; its explicit stutter makes deadlock checking a
relation-totality check only. Witness drivers are selected schedules, **not**
all-interleaving checks. Earlier interrupted exhaustive and simulation runs
are superseded exploration and are not cited as passes.

### Native release queue: N01–N03

The Mac callback takes the state mutex at
`lan-mouse/input-capture/src/macos.rs:562` and calls `blocking_send` while holding
it at lines 657 and 696. The capture consumer awaits release; the release
producer needs that same mutex. A full queue therefore admits a wait cycle.
The separate current configurations report an invariant violation, an actual
TLC deadlock, and a liveness lasso. The capacity-32 check reaches the same cycle:
946 generated / 765 distinct states, depth 69. This is an additional source
defect, not demonstrated causality for the user's observed incident.

The proposed lock-release-before-send contract passes `TypeOK`,
`MutexOwnershipConsistent`, `SuccessMeansNativeReleaseCompleted`,
`NoReleaseWaitCycle`, `ReleaseEventuallyReports`, and `QueueEventuallySettles`:

| Queue capacity / bounded burst | Generated | Distinct | Depth |
|---|---:|---:|---:|
| 2 / 3 | 138 | 90 | 16 |
| 32 / 33 | 2,823 | 1,830 | 106 |

Deadlock checking remains enabled; only settled completion has a terminal
self-loop. Fairness covers runnable callback/consumer/release work, not user
input. Native release error, receiver closure and callback wakeup are explicit.
The early-success mutant fails, and full-queue/error witnesses are reachable.
No production mutex or queue behavior was changed in this checking phase.

### Input state and cleanup: K01–K03

Source correspondence confirms distinct problems:

- `input-emulation/src/lib.rs:165-172,269-288` removes a normal key/button-up
  from bookkeeping before awaiting injection. On failure, subsequent teardown
  no longer knows that up needs retrying.
- `lib.rs:218,235` drains cleanup sets before attempts; `destroy` at lines
  199–205 ignores the release result. A second cleanup can forget failed ups.
- Mac event construction failures can be swallowed, and posting supplies no OS
  delivery receipt. Button cleanup's location `unwrap` at `macos.rs:507` can
  panic after wrapper state has drained.
- Both native backends own a single repeat task and ignore the handle in this
  path. Cleanup for another handle can stop that task; Mac destruction also
  resets shared modifier/button state. Stopping repetition does not establish
  delivery of key-up.

Three modules and 22 configurations produce eight runs without TLC violations and fourteen
counterexample/witness results. The proposed uncertainty-accounting contract
passes with two keys, two buttons, two cleanup calls and six cleanup causes:
Windows 2,629,424 generated / 632,635 distinct, depth 26; Mac 765,788 /
203,341, depth 24. These check exact saved identities, attempted releases,
unresolved state and honest clean/re-entry claims. They do not guarantee
physical release: `Observe*` is explicitly hypothetical trusted confirmation,
not a facility supplied by the existing backends.

The consume model checks all eight held/unheld × down/up × key/button initial
cases. The repeat model checks two handles with disjoint keys/buttons and one
repeat task, including cancellation before its first poll. Current Mac
`notify_one` plus join passes that bounded cancellation case; the lost-notify
mutant fails liveness. No fairness forces permission recovery or injection
success. Conditional progress assumes scheduling and backend awaits returning.
Ambient permission changes keep `Next` enabled, so enabled deadlock checking
does not independently establish cleanup progress.

### Transport ownership and descriptors: T01–T04

The four modules distinguish application registry entries, background workers,
temporary cleanup references, DTLS dependency workers, virtual incoming
connections and kernel sockets. Incoming `UdpConn` objects share a listener
socket; **one retained incoming connection is not one leaked FD**. The inspected
dependency keeps virtual connections in its listener map and its per-connection
`close()` is a no-op. No dependency source was modified.

| Passing configuration | Generated | Distinct | Depth |
|---|---:|---:|---:|
| Current outgoing application cleanup | 6,036 | 1,816 | 15 |
| Proposed incoming application cleanup | 6,643 | 2,092 | 19 |
| Current outgoing three-caller cleanup | 313,459 | 83,750 | 20 |
| Outgoing handshake with send progress | 3,754 | 1,662 | 17 |
| Incoming handshake with send progress | 4,946 | 1,988 | 17 |
| Drained listener / successful returning termination | 558,859 | 129,033 | 30 |

Current incoming cleanup still has deadlock/retention counterexamples. The
listener model also exhibits old shared-socket retention after returning
termination encounters a close error, and after dropping only the API owner.
The latter initially detaches the accept task; closing its request channel
subsequently causes its `expect` failure when scheduled. The model includes
that task exit and still exposes accepted-reader/registry retention.

Bounds are two connection generations and three cleanup callers; the listener
model has three logical connections across two listener generations. Fairness
covers runnable cleanup/drop work. Handshake FD-release liveness additionally
assumes dependency sends eventually complete or error: removing that assumption
exposes retention. No fairness forces successful close, remote closure, port
replacement or shutdown. Base/concurrent deadlock checking is enabled except
the named temporal diagnostics; handshake/listener terminal experiments disable
it and make no deadlock-freedom claim. Identity/task-owner/reader-signal mutants
fail, and the retained error/hang/replacement/overlap/shared-socket witnesses
are reachable. Final Arc/OS-close semantics remain an implementation boundary.

### Existing controller and peer-health models

`PeerTransportRecovery.cfg` was rerun successfully: 247 generated / 76 distinct,
depth 10, six invariants and two liveness properties. Its scope remains raw
heartbeat suspicion versus explicit backend/session loss.

The historical `TvDisplaySwitchFinite.cfg` run completed its state exploration:
308,009,681 generated / 8,717,850 distinct, depth 34, with no reported invariant
failure. Its final four-property temporal analysis then failed with
`Java ran out of memory during liveness checking` under `-Xmx4g`; that run is
not a full pass. The exact failed command was:

```sh
java -XX:+UseParallelGC -Xmx4g -cp /home/cecini/explore/networkhardness/tempary/tla-tools/tla2tools-v1.8.0.jar tlc2.TLC -workers 4 -metadir tempary/edge-formal-20261113/tv-existing-states -config tla/TvDisplaySwitchFinite.cfg tla/TvDisplaySwitch.tla
```

After checking that about 36 GB of host memory was available, recovery was
started from its saved checkpoint with a 12 GB heap, the same fingerprint/seed,
and `-lncheck final`. **Recovery completed successfully**, including all twelve
configured invariants and all four temporal properties. Its counters report
44,488,504 generated during recovery / 8,717,850 distinct states, depth 34;
the initial full exploration generated 308,009,681 states. The final temporal
pass took 17 minutes 6 seconds. Exact recovery command:

```sh
java -XX:+UseParallelGC -Xmx12g -cp /home/cecini/explore/networkhardness/tempary/tla-tools/tla2tools-v1.8.0.jar tlc2.TLC -noGenerateSpecTE -workers 4 -fp 2 -seed 927481217573323681 -lncheck final -recover tempary/edge-formal-20261113/tv-existing-states/26-11-13-04-43-08.716 -config tla/TvDisplaySwitchFinite.cfg tla/TvDisplaySwitch.tla
```

The recovery log is `tempary/edge-formal-20261113/tv-recovered-check.log`.
This retains the existing one-request/two-switch constraint, twelve configured
safety invariants, four liveness properties and the original action-specific
weak/strong fairness. No result from it can discharge geometry, native queues,
input cleanup or ownership re-entry obligations that it does not represent.

### Additional `tla-check` skill validation and non-vacuity

The user-added skill is installed as `tla-check`. Its existing bundled runner
was applied to four unchanged input copies under `tempary/`: native queue
correction (no violation), current native queue liveness (counterexample),
current geometry (counterexample), and proposed handoff (counterexample).
Hashes were checked against the canonical source/config files. Machine-readable
summaries and state traces are under
`tempary/edge-formal-20261113/tla-check-runs/`; these are four additional runs,
not four new configurations in the 125-row inventory.

The input copies keep TLC-generated trace modules under `tempary/` as well as
the runner's logs. One representative invocation was:

```sh
JAVA_TOOL_OPTIONS=-Xmx2g /home/cecini/.codex/skills/tla-check/scripts/tlc_check.sh --spec tempary/edge-formal-20261113/tla-check-inputs/NativeCaptureQueue.tla --cfg tempary/edge-formal-20261113/tla-check-inputs/NativeCaptureQueue-corrected.cfg --jar /home/cecini/explore/networkhardness/tempary/tla-tools/tla2tools-v1.8.0.jar --workers 1 --out-root tempary/edge-formal-20261113/tla-check-runs
```

The runner's JSON has a verified limitation: the native liveness output ends
with TLC message `2218`, `10: Stuttering`, but its JSON contains only nine prefix
states and `lasso_edges: []`. Therefore the raw `tlc.stdout` supplies the lasso
evidence; the JSON alone does not encode the complete infinite counterexample.
The runner also does not expose checkpoint recovery or fingerprint/seed flags.
The already-running historical check continued with its recorded direct command.
The skill's source was not edited.

Non-vacuity conclusions are limited to the relevant claims:

- Every retained run reaches non-initial states; return, re-entry, peer overlap,
  cleanup error and cancellation witnesses check the named scenarios. Mutants
  expose absent queue/identity/task-owner/notification guards.
- Handoff witness drivers exercise their named scenario only. Unrelated
  invariants also listed in those configs are not evidence of global coverage.
  Unrestricted handoff qualification fails, rather than passing vacuously.
- `InputReleaseLifecycle-current` checks nontrivial attempt/snapshot behavior,
  but `NoFalseVerifiedClean` is vacuous there: current mode never sets
  `verifiedClean`. That predicate is rejected as clean-state evidence. Clean
  confirmation is reached only in the separately labeled proposed-contract
  witness, under its hypothetical observation assumption.
- Socket-reference/type predicates check the model's accounting assumptions;
  retirement, timeout, replacement and owner-drop witnesses plus liveness
  negatives provide the substantive lifecycle evidence. They are not empirical
  kernel/OS proofs.

Use of this skill does not resolve the documented observation and composition
gaps. Those remain **inconclusive coverage**, not passing implementation claims.

### Coverage disposition and remaining boundaries

| Ledger IDs | Disposition |
|---|---|
| G01, G02, G03, G04, G05, G06, G07 | Completed bounded geometry checks; current/handoff-only/fresh-only candidates refuted; full proposed observation contract passes stated bounds. |
| E01, E02, E03, E04, E05, E06 | Completed modeled gate/lifecycle checks and witnesses; current stale-visit paths refuted. Target/session/visit changes are represented; same-peer edge reassignment during a live configuration edit is not modeled yet. No global implementation conformance claim. |
| H01, H02, H03, H04, H05, H06, H07, H08, H09, H10, H11 | Completed bounded models and targeted schedules; combined proposed ordering fails. Full end-to-end qualification remains incomplete. |
| N01, N02, N03 | Completed queue-boundary safety, deadlock, liveness and negative checks, including production capacity 32. |
| K01, K02, K03 | Completed bounded input/cleanup/repeat checks; current accounting and isolation properties refuted. OS effect verification remains external. |
| T01, T02, T03, T04 | Completed bounded ownership checks; current incoming and unconditional send-progress claims refuted. |
| V01, V02, V03 | Covered by the historical controller model plus the handoff abstraction; native ownership versus TV completion is refuted. Physical TV behavior remains unverified. |

This is not a proof of "all possible edge cases." The following are still
outside the executable evidence: arbitrary multi-display polygons/scaling and
coordinate transforms; byte-level protocol serialization and all real queue
capacities together; every capture create/destroy await; overlapping ownership
of the same physical key; delayed OS key-up after a new key-down; repeat-error
channel backpressure; abrupt process death and reboot; low-level Wayland,
Quartz, Win32 and kernel behavior; and physical TV signal/frame timing. The
component checks are composed by manual source contracts, not a mechanized
refinement proof. The combined state-product search stops on a real failed
invariant and therefore does not establish the remaining invariants globally.

Every retained configuration has a completed result; no passing build, model
count, selected schedule, or observed protocol ACK is substituted for physical
Linux → macOS/Windows → Linux acceptance.

### Reproduction

From the repository root, use the existing installed JAR (no download needed):

```sh
java -cp /home/cecini/explore/networkhardness/tempary/tla-tools/tla2tools-v1.8.0.jar tla2sany.SANY tla/EdgeHandoff.tla
java -Xmx2g -cp /home/cecini/explore/networkhardness/tempary/tla-tools/tla2tools-v1.8.0.jar tlc2.TLC -noGenerateSpecTE -workers 2 -metadir tempary/edge-formal-20261113/reproduce-handoff -config tla/EdgeHandoff-current.cfg tla/EdgeHandoff.tla
```

Replace the module/config with the named pair in the result inventory. Input
and transport checks used one worker; geometry/handoff checks used two. Each
config states the exact constants, predicates, properties and deadlock policy.
No new config uses `CONSTRAINT`, `ACTION_CONSTRAINT`, `SYMMETRY` or `VIEW`.
Canonical hashes and SANY output are retained under
`tempary/edge-formal-20261113/`; the committed model/config contents are the
durable reproduction source. Multi-worker counterexample counts may vary with
scheduling; the failing property and behavior class are the relevant result.

## Implementation and deployment status

The last verified deployed revision is `425ef85`; services were not restarted
or redeployed during this formal phase. The stale-geometry incident disproves
completion of the requested runtime fix. The bounds-refresh draft was withdrawn,
with its rejected patch retained in the evidence directory. No net Rust
production change remains from this checking phase, and no new native injection
tests were made; earlier Cargo and native test passes do not validate the
proposed formal changes.

The next correction must address fresh geometry and event provenance across
native/service/wire boundaries, retain the two-contact policy in both remote
roles, and reconcile native completion with controller fallback. The queue,
input-accounting and incoming-resource findings are separately identified
defects. Implementation, affected Rust/native checks, and physical acceptance
on both remote hosts remain unfinished. This audit is evidence against another
premature rollout, not a replacement for that work.
