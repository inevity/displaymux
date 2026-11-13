# Edge-switch TLC configuration results, 2026-11-13

Companion evidence for [the audit](edge_switch_formal_audit_2026-11-13.md).
This inventory is extracted from the completed checker output, one row per
retained configuration. State statistics on counterexamples describe the
explored prefix, not an exhaustive successful search. A deliberately false
reachability invariant or mutant is expected to fail. A `corrected` filename
identifies a proposed contract, not a verified implementation.

The handoff witness specifications drive selected source-action schedules;
their passes cover those schedules only. The unrestricted current and proposed
handoff configurations both have an ordering counterexample. The separate
recovery liveness diagnostic does not check that refuted ordering invariant.
See the audit for finite bounds, fairness, deadlock policy, source mapping,
assumptions, and excluded behavior. Logs are disposable local evidence; the
models, configurations and this result inventory are retained in Git.

| Configuration | Checker outcome | Generated | Distinct | Depth | Local log |
|---|---|---:|---:|---:|---|
| `EdgeGeometry-corrected` | Pass | 684369 | 13785 | 23 | [EdgeGeometry-corrected](../tempary/edge-formal-20261113/EdgeGeometry-corrected-audit.log) |
| `EdgeGeometry-current` | Counterexample: NoFalseNativeEvidence | 377 | 47 | 4 | [EdgeGeometry-current](../tempary/edge-formal-20261113/EdgeGeometry-current-audit.log) |
| `EdgeGeometry-expanded` | Pass | 4237722 | 90438 | 27 | [EdgeGeometry-expanded](../tempary/edge-formal-20261113/EdgeGeometry-expanded-audit.log) |
| `EdgeGeometry-fresh-only` | Counterexample: NoUnprovenReturn | 105837 | 3214 | 10 | [EdgeGeometry-fresh-only](../tempary/edge-formal-20261113/EdgeGeometry-fresh-only-audit.log) |
| `EdgeGeometry-handoff-only` | Counterexample: NoFalseNativeEvidence | 375 | 53 | 5 | [EdgeGeometry-handoff-only](../tempary/edge-formal-20261113/EdgeGeometry-handoff-only-audit.log) |
| `EdgeGeometry-idle-mutant` | Counterexample: IdlePreservesReturn | 17 | 14 | 4 | [EdgeGeometry-idle-mutant](../tempary/edge-formal-20261113/EdgeGeometry-idle-mutant-audit.log) |
| `EdgeGeometry-old-queue-mutant` | Counterexample: NoStaleQueuedEvidence | 4368 | 211 | 6 | [EdgeGeometry-old-queue-mutant](../tempary/edge-formal-20261113/EdgeGeometry-old-queue-mutant-audit.log) |
| `EdgeGeometry-positioning-mutant` | Counterexample: NoFalseNativeEvidence | 95 | 24 | 4 | [EdgeGeometry-positioning-mutant](../tempary/edge-formal-20261113/EdgeGeometry-positioning-mutant-audit.log) |
| `EdgeGeometry-reentry-witness` | Counterexample: NoReentryWitness | 357 | 49 | 5 | [EdgeGeometry-reentry-witness](../tempary/edge-formal-20261113/EdgeGeometry-reentry-witness-audit.log) |
| `EdgeGeometry-return-witness` | Counterexample: NoReturnWitness | 69601 | 2215 | 9 | [EdgeGeometry-return-witness](../tempary/edge-formal-20261113/EdgeGeometry-return-witness-audit.log) |
| `EdgeHandoff-corrected-ack-mac-witness` | Pass | 51 | 48 | 48 | [EdgeHandoff-corrected-ack-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-ack-mac-witness-qualified.log) |
| `EdgeHandoff-corrected-ack-windows-witness` | Pass | 51 | 48 | 48 | [EdgeHandoff-corrected-ack-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-ack-windows-witness-qualified.log) |
| `EdgeHandoff-corrected-input-mac-witness` | Pass | 51 | 48 | 48 | [EdgeHandoff-corrected-input-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-input-mac-witness-qualified.log) |
| `EdgeHandoff-corrected-input-windows-witness` | Pass | 51 | 48 | 48 | [EdgeHandoff-corrected-input-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-input-windows-witness-qualified.log) |
| `EdgeHandoff-corrected-late-center-witness` | Pass | 19 | 17 | 17 | [EdgeHandoff-corrected-late-center-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-late-center-witness-qualified.log) |
| `EdgeHandoff-corrected-leave-mac-witness` | Pass | 52 | 48 | 48 | [EdgeHandoff-corrected-leave-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-leave-mac-witness-qualified.log) |
| `EdgeHandoff-corrected-leave-windows-witness` | Pass | 52 | 48 | 48 | [EdgeHandoff-corrected-leave-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-leave-windows-witness-qualified.log) |
| `EdgeHandoff-corrected-lost-leave-mac-witness` | Pass | 46 | 43 | 43 | [EdgeHandoff-corrected-lost-leave-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-lost-leave-mac-witness-qualified.log) |
| `EdgeHandoff-corrected-lost-leave-windows-witness` | Pass | 46 | 43 | 43 | [EdgeHandoff-corrected-lost-leave-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-lost-leave-windows-witness-qualified.log) |
| `EdgeHandoff-corrected-native-mac-witness` | Pass | 51 | 48 | 48 | [EdgeHandoff-corrected-native-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-native-mac-witness-qualified.log) |
| `EdgeHandoff-corrected-native-windows-witness` | Pass | 51 | 48 | 48 | [EdgeHandoff-corrected-native-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-native-windows-witness-qualified.log) |
| `EdgeHandoff-corrected-other-peer-mac-witness` | Pass | 62 | 57 | 57 | [EdgeHandoff-corrected-other-peer-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-other-peer-mac-witness-qualified.log) |
| `EdgeHandoff-corrected-other-peer-windows-witness` | Pass | 62 | 57 | 57 | [EdgeHandoff-corrected-other-peer-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-other-peer-windows-witness-qualified.log) |
| `EdgeHandoff-corrected-overlap-witness` | Counterexample: NoConcurrentPeerHandoffs | 34 | 33 | 33 | [EdgeHandoff-corrected-overlap-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-overlap-witness-qualified.log) |
| `EdgeHandoff-corrected-recovery` | Counterexample: LocalBeforeFallbackCompletes | 56 | 32 | 4 | [EdgeHandoff-corrected-recovery](../tempary/edge-formal-20261113/EdgeHandoff-corrected-recovery-qualified.log) |
| `EdgeHandoff-corrected-renew-mac-witness` | Pass | 51 | 48 | 48 | [EdgeHandoff-corrected-renew-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-renew-mac-witness-qualified.log) |
| `EdgeHandoff-corrected-renew-windows-witness` | Pass | 51 | 48 | 48 | [EdgeHandoff-corrected-renew-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-renew-windows-witness-qualified.log) |
| `EdgeHandoff-corrected-return-mac-witness` | Counterexample: NoCompletedReturn | 43 | 40 | 40 | [EdgeHandoff-corrected-return-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-return-mac-witness-qualified.log) |
| `EdgeHandoff-corrected-return-windows-witness` | Counterexample: NoCompletedReturn | 43 | 40 | 40 | [EdgeHandoff-corrected-return-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-return-windows-witness-qualified.log) |
| `EdgeHandoff-corrected-service-mac-witness` | Pass | 61 | 56 | 56 | [EdgeHandoff-corrected-service-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-service-mac-witness-qualified.log) |
| `EdgeHandoff-corrected-service-windows-witness` | Pass | 61 | 56 | 56 | [EdgeHandoff-corrected-service-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-service-windows-witness-qualified.log) |
| `EdgeHandoff-corrected-wire-mac-witness` | Pass | 62 | 57 | 57 | [EdgeHandoff-corrected-wire-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-wire-mac-witness-qualified.log) |
| `EdgeHandoff-corrected-wire-windows-witness` | Pass | 62 | 57 | 57 | [EdgeHandoff-corrected-wire-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-corrected-wire-windows-witness-qualified.log) |
| `EdgeHandoff-corrected-witness-completion-negative` | Counterexample: NoCompletedWitness | 50 | 48 | 48 | [EdgeHandoff-corrected-witness-completion-negative](../tempary/edge-formal-20261113/EdgeHandoff-corrected-witness-completion-negative-qualified.log) |
| `EdgeHandoff-corrected` | Counterexample: LocalBeforeFallbackCompletes | 1080113 | 73183 | 12 | [EdgeHandoff-corrected](../tempary/edge-formal-20261113/EdgeHandoff-corrected-qualified.log) |
| `EdgeHandoff-current-ack-mac-witness` | Counterexample: NoStaleForwarding | 52 | 48 | 48 | [EdgeHandoff-current-ack-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-ack-mac-witness-qualified.log) |
| `EdgeHandoff-current-ack-windows-witness` | Counterexample: NoStaleForwarding | 52 | 48 | 48 | [EdgeHandoff-current-ack-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-ack-windows-witness-qualified.log) |
| `EdgeHandoff-current-early-center-mac-witness` | Counterexample: NoEarlyCenterAck | 18 | 16 | 16 | [EdgeHandoff-current-early-center-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-early-center-mac-witness-qualified.log) |
| `EdgeHandoff-current-early-center-windows-witness` | Pass | 19 | 16 | 16 | [EdgeHandoff-current-early-center-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-early-center-windows-witness-qualified.log) |
| `EdgeHandoff-current-input-mac-witness` | Counterexample: NoStaleInput | 52 | 48 | 48 | [EdgeHandoff-current-input-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-input-mac-witness-qualified.log) |
| `EdgeHandoff-current-input-windows-witness` | Counterexample: NoStaleInput | 52 | 48 | 48 | [EdgeHandoff-current-input-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-input-windows-witness-qualified.log) |
| `EdgeHandoff-current-late-center-witness` | Counterexample: NoStaleCenterCompletion | 19 | 17 | 17 | [EdgeHandoff-current-late-center-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-late-center-witness-qualified.log) |
| `EdgeHandoff-current-leave-mac-witness` | Counterexample: NoStaleLeave | 52 | 48 | 48 | [EdgeHandoff-current-leave-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-leave-mac-witness-qualified.log) |
| `EdgeHandoff-current-leave-windows-witness` | Counterexample: NoStaleLeave | 52 | 48 | 48 | [EdgeHandoff-current-leave-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-leave-windows-witness-qualified.log) |
| `EdgeHandoff-current-lost-leave-mac-witness` | Counterexample: NoStaleForwarding | 40 | 38 | 38 | [EdgeHandoff-current-lost-leave-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-lost-leave-mac-witness-qualified.log) |
| `EdgeHandoff-current-lost-leave-windows-witness` | Counterexample: NoStaleForwarding | 40 | 38 | 38 | [EdgeHandoff-current-lost-leave-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-lost-leave-windows-witness-qualified.log) |
| `EdgeHandoff-current-native-mac-witness` | Counterexample: NoStaleNativeMapping | 52 | 48 | 48 | [EdgeHandoff-current-native-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-native-mac-witness-qualified.log) |
| `EdgeHandoff-current-native-windows-witness` | Counterexample: NoStaleNativeMapping | 52 | 48 | 48 | [EdgeHandoff-current-native-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-native-windows-witness-qualified.log) |
| `EdgeHandoff-current-other-peer-mac-witness` | Pass | 64 | 57 | 57 | [EdgeHandoff-current-other-peer-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-other-peer-mac-witness-qualified.log) |
| `EdgeHandoff-current-other-peer-windows-witness` | Pass | 64 | 57 | 57 | [EdgeHandoff-current-other-peer-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-other-peer-windows-witness-qualified.log) |
| `EdgeHandoff-current-overlap-witness` | Counterexample: NoConcurrentPeerHandoffs | 35 | 33 | 33 | [EdgeHandoff-current-overlap-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-overlap-witness-qualified.log) |
| `EdgeHandoff-current-queue-wire` | Counterexample: LocalBeforeFallbackCompletes | 1067885 | 72704 | 12 | [EdgeHandoff-current-queue-wire](../tempary/edge-formal-20261113/EdgeHandoff-current-queue-wire-qualified.log) |
| `EdgeHandoff-current-renew-mac-witness` | Counterexample: NoStaleRenewal | 52 | 48 | 48 | [EdgeHandoff-current-renew-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-renew-mac-witness-qualified.log) |
| `EdgeHandoff-current-renew-windows-witness` | Counterexample: NoStaleRenewal | 52 | 48 | 48 | [EdgeHandoff-current-renew-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-renew-windows-witness-qualified.log) |
| `EdgeHandoff-current-service-mac-witness` | Counterexample: NoStaleServiceReturn | 62 | 56 | 56 | [EdgeHandoff-current-service-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-service-mac-witness-qualified.log) |
| `EdgeHandoff-current-service-windows-witness` | Counterexample: NoStaleServiceReturn | 62 | 56 | 56 | [EdgeHandoff-current-service-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-service-windows-witness-qualified.log) |
| `EdgeHandoff-current-wire-mac-witness` | Counterexample: NoStaleWireReturn | 63 | 57 | 57 | [EdgeHandoff-current-wire-mac-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-wire-mac-witness-qualified.log) |
| `EdgeHandoff-current-wire-windows-witness` | Counterexample: NoStaleWireReturn | 63 | 57 | 57 | [EdgeHandoff-current-wire-windows-witness](../tempary/edge-formal-20261113/EdgeHandoff-current-wire-windows-witness-qualified.log) |
| `EdgeHandoff-current` | Counterexample: LocalBeforeFallbackCompletes | 1064979 | 72660 | 12 | [EdgeHandoff-current](../tempary/edge-formal-20261113/EdgeHandoff-current-qualified.log) |
| `EdgeHandoff-recovery-liveness` | Pass | 230 | 92 | 8 | [EdgeHandoff-recovery-liveness](../tempary/edge-formal-20261113/EdgeHandoff-recovery-liveness-qualified.log) |
| `NativeCaptureQueue-capacity32` | Pass | 2823 | 1830 | 106 | [NativeCaptureQueue-capacity32](../tempary/edge-formal-20261113/native-capacity32.log) |
| `NativeCaptureQueue-corrected` | Pass | 138 | 90 | 16 | [NativeCaptureQueue-corrected](../tempary/edge-formal-20261113/native-corrected.log) |
| `NativeCaptureQueue-current-capacity32` | Counterexample: NoReleaseWaitCycle | 946 | 765 | 69 | [NativeCaptureQueue-current-capacity32](../tempary/edge-formal-20261113/native-current-capacity32.log) |
| `NativeCaptureQueue-current-deadlock` | Deadlock counterexample | 52 | 39 | 9 | [NativeCaptureQueue-current-deadlock](../tempary/edge-formal-20261113/native-current-deadlock.log) |
| `NativeCaptureQueue-current-liveness` | Liveness counterexample | 65 | 48 | 13 | [NativeCaptureQueue-current-liveness](../tempary/edge-formal-20261113/native-current-liveness.log) |
| `NativeCaptureQueue-current` | Counterexample: NoReleaseWaitCycle | 46 | 35 | 9 | [NativeCaptureQueue-current](../tempary/edge-formal-20261113/native-current.log) |
| `NativeCaptureQueue-early-ack-mutant` | Counterexample: SuccessMeansNativeReleaseCompleted | 14 | 11 | 4 | [NativeCaptureQueue-early-ack-mutant](../tempary/edge-formal-20261113/native-early-ack-mutant.log) |
| `NativeCaptureQueue-full-witness` | Counterexample: NoFullQueueWitness | 35 | 27 | 7 | [NativeCaptureQueue-full-witness](../tempary/edge-formal-20261113/native-full-witness.log) |
| `NativeCaptureQueue-release-error-witness` | Counterexample: NoReleaseErrorWitness | 21 | 16 | 5 | [NativeCaptureQueue-release-error-witness](../tempary/edge-formal-20261113/native-release-error-witness.log) |
| `InputReleaseLifecycle-clean-witness` | Counterexample: NoCleanConfirmation | 15281 | 5331 | 11 | [InputReleaseLifecycle-clean-witness](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycle-clean-witness.log) |
| `InputReleaseLifecycle-corrected-mac` | Pass | 765788 | 203341 | 24 | [InputReleaseLifecycle-corrected-mac](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycle-corrected-mac.log) |
| `InputReleaseLifecycle-corrected-windows` | Pass | 2629424 | 632635 | 26 | [InputReleaseLifecycle-corrected-windows](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycle-corrected-windows.log) |
| `InputReleaseLifecycle-current-forgotten` | Counterexample: NoForgottenOSDown | 9 | 9 | 3 | [InputReleaseLifecycle-current-forgotten](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycle-current-forgotten.log) |
| `InputReleaseLifecycle-current-mac-panic` | Counterexample: NoAbortedCleanup | 93 | 74 | 5 | [InputReleaseLifecycle-current-mac-panic](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycle-current-mac-panic.log) |
| `InputReleaseLifecycle-current-mac` | Counterexample: NoMacAcceptedButUnreleased | 347 | 238 | 7 | [InputReleaseLifecycle-current-mac](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycle-current-mac.log) |
| `InputReleaseLifecycle-current-reentry` | Counterexample: NoCleanReentryWithUnresolved | 726 | 479 | 8 | [InputReleaseLifecycle-current-reentry](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycle-current-reentry.log) |
| `InputReleaseLifecycle-current-second` | Counterexample: NoSecondCallForgetsFirstFailure | 3598 | 1236 | 11 | [InputReleaseLifecycle-current-second](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycle-current-second.log) |
| `InputReleaseLifecycle-current` | No violation; clean-state predicate vacuous | 25966 | 8527 | 16 | [InputReleaseLifecycle-current](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycle-current.log) |
| `InputReleaseLifecycle-error-witness` | Counterexample: NoErrorThenAllAttempts | 13121 | 6238 | 9 | [InputReleaseLifecycle-error-witness](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycle-error-witness.log) |
| `InputReleaseLifecycleConsume-current` | Pass | 482 | 250 | 8 | [InputReleaseLifecycleConsume-current](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleConsume-current.log) |
| `InputReleaseLifecycleConsume-failed-up` | Counterexample: FailedUpNotForgotten | 73 | 69 | 4 | [InputReleaseLifecycleConsume-failed-up](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleConsume-failed-up.log) |
| `InputReleaseLifecycleRepeat-corrected-mac` | Pass | 249 | 75 | 9 | [InputReleaseLifecycleRepeat-corrected-mac](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleRepeat-corrected-mac.log) |
| `InputReleaseLifecycleRepeat-corrected-windows` | Pass | 632 | 205 | 10 | [InputReleaseLifecycleRepeat-corrected-windows](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleRepeat-corrected-windows.log) |
| `InputReleaseLifecycleRepeat-current-mac` | Pass | 345 | 155 | 12 | [InputReleaseLifecycleRepeat-current-mac](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleRepeat-current-mac.log) |
| `InputReleaseLifecycleRepeat-current-windows` | Pass | 868 | 369 | 10 | [InputReleaseLifecycleRepeat-current-windows](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleRepeat-current-windows.log) |
| `InputReleaseLifecycleRepeat-isolation-mac` | Counterexample: OtherHandleRepeatPreserved | 5 | 5 | 3 | [InputReleaseLifecycleRepeat-isolation-mac](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleRepeat-isolation-mac.log) |
| `InputReleaseLifecycleRepeat-isolation-windows` | Counterexample: OtherHandleRepeatPreserved | 5 | 5 | 3 | [InputReleaseLifecycleRepeat-isolation-windows](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleRepeat-isolation-windows.log) |
| `InputReleaseLifecycleRepeat-lost-notify-mutant` | Liveness counterexample | 234 | 98 | 12 | [InputReleaseLifecycleRepeat-lost-notify-mutant](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleRepeat-lost-notify-mutant.log) |
| `InputReleaseLifecycleRepeat-mac-state-witness` | Counterexample: OtherHandleMacStatePreserved | 222 | 100 | 10 | [InputReleaseLifecycleRepeat-mac-state-witness](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleRepeat-mac-state-witness.log) |
| `InputReleaseLifecycleRepeat-os-down-witness` | Counterexample: NoStoppedButOSDown | 128 | 72 | 6 | [InputReleaseLifecycleRepeat-os-down-witness](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleRepeat-os-down-witness.log) |
| `InputReleaseLifecycleRepeat-prepoll-witness` | Counterexample: NoPrepollStopCompletion | 222 | 100 | 10 | [InputReleaseLifecycleRepeat-prepoll-witness](../tempary/edge-formal-20261113/input-release/InputReleaseLifecycleRepeat-prepoll-witness.log) |
| `TransportLifetime-close-error-witness` | Counterexample: NoCloseErrorWitness | 106 | 64 | 5 | [TransportLifetime-close-error-witness](../tempary/edge-formal-20261113/transport-TransportLifetime-close-error-witness.log) |
| `TransportLifetime-close-hang-witness` | Counterexample: NoCloseHangWitness | 107 | 65 | 5 | [TransportLifetime-close-hang-witness](../tempary/edge-formal-20261113/transport-TransportLifetime-close-hang-witness.log) |
| `TransportLifetime-incoming-corrected` | Pass | 6643 | 2092 | 19 | [TransportLifetime-incoming-corrected](../tempary/edge-formal-20261113/transport-TransportLifetime-incoming-corrected.log) |
| `TransportLifetime-incoming-error-liveness` | Liveness counterexample | 2336 | 901 | 18 | [TransportLifetime-incoming-error-liveness](../tempary/edge-formal-20261113/transport-TransportLifetime-incoming-error-liveness.log) |
| `TransportLifetime-incoming-liveness` | Liveness counterexample | 2336 | 901 | 18 | [TransportLifetime-incoming-liveness](../tempary/edge-formal-20261113/transport-TransportLifetime-incoming-liveness.log) |
| `TransportLifetime-incoming` | Deadlock counterexample | 669 | 321 | 8 | [TransportLifetime-incoming](../tempary/edge-formal-20261113/transport-TransportLifetime-incoming.log) |
| `TransportLifetime-no-identity-fence-mutant` | Counterexample: NoStaleCleanupDeletesReplacement | 95 | 58 | 5 | [TransportLifetime-no-identity-fence-mutant](../tempary/edge-formal-20261113/transport-TransportLifetime-no-identity-fence-mutant.log) |
| `TransportLifetime-no-task-owner-mutant` | Liveness counterexample | 2970 | 1058 | 15 | [TransportLifetime-no-task-owner-mutant](../tempary/edge-formal-20261113/transport-TransportLifetime-no-task-owner-mutant.log) |
| `TransportLifetime-outgoing` | Pass | 6036 | 1816 | 15 | [TransportLifetime-outgoing](../tempary/edge-formal-20261113/transport-TransportLifetime-outgoing.log) |
| `TransportLifetime-owner-drop-witness` | Counterexample: NoDropWitness | 4 | 4 | 2 | [TransportLifetime-owner-drop-witness](../tempary/edge-formal-20261113/transport-TransportLifetime-owner-drop-witness.log) |
| `TransportLifetime-replacement-witness` | Counterexample: NoRacingReplacementWitness | 29 | 22 | 4 | [TransportLifetime-replacement-witness](../tempary/edge-formal-20261113/transport-TransportLifetime-replacement-witness.log) |
| `TransportLifetimeConcurrent-current` | Pass | 313459 | 83750 | 20 | [TransportLifetimeConcurrent-current](../tempary/edge-formal-20261113/transport-TransportLifetimeConcurrent-current.log) |
| `TransportLifetimeConcurrent-no-identity-mutant` | Counterexample: NoStaleCleanupDeletesReplacement | 72 | 48 | 4 | [TransportLifetimeConcurrent-no-identity-mutant](../tempary/edge-formal-20261113/transport-TransportLifetimeConcurrent-no-identity-mutant.log) |
| `TransportLifetimeConcurrent-no-owner-mutant` | Liveness counterexample | 15238 | 5916 | 14 | [TransportLifetimeConcurrent-no-owner-mutant](../tempary/edge-formal-20261113/transport-TransportLifetimeConcurrent-no-owner-mutant.log) |
| `TransportLifetimeConcurrent-overlap-witness` | Counterexample: NoOverlapWitness | 19 | 16 | 3 | [TransportLifetimeConcurrent-overlap-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeConcurrent-overlap-witness.log) |
| `TransportLifetimeConcurrent-repeat-close-witness` | Counterexample: NoRepeatedCloseSuccessWithoutWakeWitness | 2895 | 1461 | 7 | [TransportLifetimeConcurrent-repeat-close-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeConcurrent-repeat-close-witness.log) |
| `TransportLifetimeConcurrent-root-drop-witness` | Counterexample: NoRootDropDuringCleanupWitness | 23 | 20 | 3 | [TransportLifetimeConcurrent-root-drop-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeConcurrent-root-drop-witness.log) |
| `TransportLifetimeConcurrent-three-callers-witness` | Counterexample: NoThreeCallersOverlapWitness | 76 | 52 | 4 | [TransportLifetimeConcurrent-three-callers-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeConcurrent-three-callers-witness.log) |
| `TransportLifetimeHandshake-blocked-send` | Liveness counterexample | 3754 | 1662 | 17 | [TransportLifetimeHandshake-blocked-send](../tempary/edge-formal-20261113/transport-TransportLifetimeHandshake-blocked-send.log) |
| `TransportLifetimeHandshake-error-witness` | Counterexample: NoHandshakeErrorWitness | 6 | 6 | 3 | [TransportLifetimeHandshake-error-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeHandshake-error-witness.log) |
| `TransportLifetimeHandshake-incoming` | Pass | 4946 | 1988 | 17 | [TransportLifetimeHandshake-incoming](../tempary/edge-formal-20261113/transport-TransportLifetimeHandshake-incoming.log) |
| `TransportLifetimeHandshake-loser-witness` | Counterexample: NoCompletedLoserWitness | 1252 | 639 | 9 | [TransportLifetimeHandshake-loser-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeHandshake-loser-witness.log) |
| `TransportLifetimeHandshake-no-reader-signal-mutant` | Liveness counterexample | 1149 | 533 | 11 | [TransportLifetimeHandshake-no-reader-signal-mutant](../tempary/edge-formal-20261113/transport-TransportLifetimeHandshake-no-reader-signal-mutant.log) |
| `TransportLifetimeHandshake-outgoing` | Pass | 3754 | 1662 | 17 | [TransportLifetimeHandshake-outgoing](../tempary/edge-formal-20261113/transport-TransportLifetimeHandshake-outgoing.log) |
| `TransportLifetimeHandshake-owner-drop-witness` | Counterexample: NoDroppedOwnerInFlightWitness | 20 | 19 | 4 | [TransportLifetimeHandshake-owner-drop-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeHandshake-owner-drop-witness.log) |
| `TransportLifetimeHandshake-shared-socket-witness` | Counterexample: NoSharedRetentionWitness | 6 | 6 | 3 | [TransportLifetimeHandshake-shared-socket-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeHandshake-shared-socket-witness.log) |
| `TransportLifetimeHandshake-timeout-witness` | Counterexample: NoTimeoutWitness | 7 | 7 | 3 | [TransportLifetimeHandshake-timeout-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeHandshake-timeout-witness.log) |
| `TransportLifetimeListener-current` | Pass | 558859 | 129033 | 30 | [TransportLifetimeListener-current](../tempary/edge-formal-20261113/transport-TransportLifetimeListener-current.log) |
| `TransportLifetimeListener-detached-task-witness` | Counterexample: NoPlainDropDetachedTaskWitness | 4 | 4 | 2 | [TransportLifetimeListener-detached-task-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeListener-detached-task-witness.log) |
| `TransportLifetimeListener-drop-liveness` | Liveness counterexample | 235276 | 61075 | 16 | [TransportLifetimeListener-drop-liveness](../tempary/edge-formal-20261113/transport-TransportLifetimeListener-drop-liveness.log) |
| `TransportLifetimeListener-old-socket-witness` | Counterexample: NoOldSocketRetentionWitness | 487 | 285 | 6 | [TransportLifetimeListener-old-socket-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeListener-old-socket-witness.log) |
| `TransportLifetimeListener-shared-fd-witness` | Counterexample: NoThreeConnsTwoSocketsWitness | 528 | 308 | 6 | [TransportLifetimeListener-shared-fd-witness](../tempary/edge-formal-20261113/transport-TransportLifetimeListener-shared-fd-witness.log) |
| `TransportLifetimeListener-successful-terminate` | Pass | 558859 | 129033 | 30 | [TransportLifetimeListener-successful-terminate](../tempary/edge-formal-20261113/transport-listener-successful-terminate.log) |
| `TransportLifetimeListener-terminate-liveness` | Liveness counterexample | 246174 | 63262 | 16 | [TransportLifetimeListener-terminate-liveness](../tempary/edge-formal-20261113/transport-TransportLifetimeListener-terminate-liveness.log) |
