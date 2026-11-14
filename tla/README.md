# TvDisplaySwitch TLC Artifacts

The [2026-11-13 edge-switch audit](../docs/edge_switch_formal_audit_2026-11-13.md)
and [125-configuration result inventory](../docs/edge_switch_formal_results_2026-11-13.md)
cover `EdgeGeometry`, `EdgeHandoff`, `NativeCaptureQueue`,
`InputReleaseLifecycle*` and `TransportLifetime*`. These include current-code
counterexamples, proposed contracts, mutants and reachability witnesses.
The combined proposed handoff contract fails its native-release/TV-completion
ordering requirement. A `corrected` configuration name is not a production
qualification, and passing selected witness schedules is not an unrestricted
state-space pass. The audit records exact bounds, fairness and source limits.

`WindowsCursorRecovery.tla` models the later failed Windows cursor-center and
post-unlock readiness latch. Its default configuration passes recovery after
external native-access restoration (22 distinct states); the `latched` and
`no-cursor-probe` configurations fail their intended properties and the
`recovery-witness` configuration reaches restored readiness. The
[implementation record](../docs/edge_switch_code_correspondence_2026-11-13.md#windows-recovery-after-a-locked-desktop-centering-failure)
records the scope, fairness, native checks and deployment limit. This component
result does not establish physical lock/unlock recovery or integrated correctness.

`TvDisplaySwitch.tla` is mechanically extracted from the TLA+ code block in
`../docs/fullscreenmultiviewswitchdesign.md`. Keep the two copies identical.

`TvDisplaySwitch.cfg` assigns the current candidate production timer values.
The specification remains infinite-state because request, switch, and reconnect
epochs are unbounded, so exhaustive TLC does not terminate with this config.

`TvDisplaySwitchFinite.cfg` keeps both remote hosts, reduces timer magnitudes,
and applies `TLCFiniteState`. It covers one request and up to two switch epochs,
including a remote attempt followed by server-host fallback. Passing this model
is bounded validation, not proof of the unbounded specification.

`PeerTransportRecovery.tla` is the focused refinement between raw Lan Mouse
heartbeat events and the confirmed peer-health events consumed by
`TvDisplaySwitch.tla`. It distinguishes recoverable same-session transport
loss from explicit backend loss, session replacement, and confirmation expiry.

Run the finite check from this directory:

```sh
java -XX:+UseParallelGC \
  -cp /home/example/.cache/nvim/tla.nvim/tla2tools.jar \
  tlc2.TLC -cleanup -workers 4 -lncheck final \
  -config TvDisplaySwitchFinite.cfg TvDisplaySwitch.tla
```

Run the focused transport check from this directory:

```sh
java -XX:+UseParallelGC \
  -cp /path/to/tla2tools.jar \
  tlc2.TLC -cleanup -workers 4 -lncheck final \
  -config PeerTransportRecovery.cfg PeerTransportRecovery.tla
```

`tlc-pre-fix/` preserves every `TvDisplaySwitch*` source/configuration moved
from `/tmp` after the first checker run. Those files document the parser,
safety, and liveness failures and are not canonical runnable modules.

## Controller and peer-health checks

TLC `2026.09.03.193042` reran `PeerTransportRecovery.cfg` on 2026-11-13
with no error:

- 247 states generated
- 76 distinct states
- depth 10
- all six invariants checked
- both liveness properties checked

TLC `2026.09.03.193042` reran `TvDisplaySwitchFinite.cfg` on 2026-11-13.
The initial 4 GB run exhausted its heap during final liveness checking;
checkpoint recovery with 12 GB completed with no error:

- 308,009,681 states generated in the initial full exploration
- 44,488,504 states generated during checkpoint recovery
- 8,717,850 distinct states
- depth 34
- all twelve invariants checked
- all four liveness properties checked

The audit records the exact commands, original memory failure, recovery result
and scope limits. This controller-model pass does not qualify native geometry,
queued events, input cleanup or a second ownership visit.

The corrected model also requires first edge contact, backend retreat evidence,
and a second matching contact before reservation, wake, TV control, readiness
rejection, or MultiView ownership can start. It explicitly handles
server-signal loss during wake timeout, cancels wake state on subscription
override and SSAP disconnect, and uses strong fairness for timeout versus
readiness retry under an oscillating environment.
