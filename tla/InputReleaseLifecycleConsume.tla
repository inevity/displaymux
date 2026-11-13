---- MODULE InputReleaseLifecycleConsume ----
EXTENDS Naturals

\* Complete boolean state/state-event product of wrapper consume's key/button
\* deduplication and the subsequent cleanup path on Windows. Each token is one
\* physical key/button representative; identical-key multi-owner merging and
\* repeat-task effects are checked/excluded explicitly in the companion model.
\* Source: lib.rs:157-177, 264-289; emulation.rs:731-734, 702-705.
\* State changes precede awaiting injection. An injection error exits the
\* session and calls terminate; it cannot receive a duplicate before teardown.
\* Windows modifiers-zero is ignored. Cleanup sees only remembered state.
\* API acceptance and actual delivery are distinct, including permission loss.

VARIABLE s
vars == <<s>>
KeepFailedReleases == FALSE
EnabledFailedReleaseAccounting == TRUE

Init ==
  \E held \in BOOLEAN, down \in BOOLEAN, kind \in {"key", "button"} :
    s = [phase |-> "input", kind |-> kind, initiallyHeld |-> held,
      requestedDown |-> down, remembered |-> held, osDown |-> held,
      skipped |-> FALSE, inputAttempted |-> FALSE, inputResult |-> "none",
      cleanupAttempted |-> FALSE, cleanupResult |-> "none", permission |-> TRUE, last |-> "init"]

TypeOK ==
  /\ s.phase \in {"input", "inject", "consumed", "cleanup", "release", "done"}
  /\ s.kind \in {"key", "button"}
  /\ s.inputResult \in {"none", "ok", "error"}
  /\ s.cleanupResult \in {"none", "ok", "error"}
  /\ \A f \in {"initiallyHeld", "requestedDown", "remembered", "osDown", "skipped", "inputAttempted", "cleanupAttempted", "permission"} : s[f] \in BOOLEAN

Consume ==
  /\ s.phase = "input"
  /\ LET duplicate == s.requestedDown = s.remembered
     IN s' = [s EXCEPT !.remembered = IF KeepFailedReleases
                                       THEN s.remembered \/ s.requestedDown ELSE s.requestedDown,
       !.phase = IF duplicate THEN "consumed" ELSE "inject",
       !.skipped = duplicate, !.inputResult = IF duplicate THEN "ok" ELSE "none",
       !.last = IF duplicate THEN "duplicate_suppressed" ELSE "update_pressed_before_await"]

Inject(accepted, delivered) ==
  /\ s.phase = "inject" /\ accepted \in BOOLEAN /\ delivered \in BOOLEAN
  /\ (delivered => accepted /\ s.permission) /\ (~s.permission => ~accepted)
  /\ s' = [s EXCEPT !.inputAttempted = TRUE,
       !.inputResult = IF accepted THEN "ok" ELSE "error",
       !.remembered = IF KeepFailedReleases /\ accepted /\ ~s.requestedDown THEN FALSE ELSE @,
       !.osDown = IF delivered THEN s.requestedDown ELSE @,
       !.phase = IF accepted THEN "consumed" ELSE "cleanup",
       !.last = IF accepted THEN "input_api_accepted" ELSE "input_error_exits_session"]

RequestCleanup == /\ s.phase = "consumed"
                  /\ s' = [s EXCEPT !.phase = "cleanup", !.last = "idle_leave_disconnect_or_termination"]
BeginCleanup ==
  /\ s.phase = "cleanup"
  /\ s' = [s EXCEPT !.cleanupAttempted = s.remembered,
       !.remembered = IF KeepFailedReleases THEN @ ELSE FALSE,
       !.phase = IF s.remembered THEN "release" ELSE "done",
       !.last = IF s.remembered THEN "remembered_input_scheduled_for_release" ELSE "no_remembered_input_to_release"]
Release(accepted, delivered) ==
  /\ s.phase = "release" /\ accepted \in BOOLEAN /\ delivered \in BOOLEAN
  /\ (delivered => accepted /\ s.permission) /\ (~s.permission => ~accepted)
  /\ s' = [s EXCEPT !.osDown = IF delivered THEN FALSE ELSE @, !.phase = "done",
       !.cleanupResult = IF accepted THEN "ok" ELSE "error",
       !.remembered = IF KeepFailedReleases /\ accepted THEN FALSE ELSE @,
       !.last = IF delivered THEN "cleanup_release_delivered" ELSE "cleanup_release_unverified_or_error"]
PermissionChange == s' = [s EXCEPT !.permission = ~@, !.last = "permission_changed"]
Advance == Consume \/ (\E a \in BOOLEAN, d \in BOOLEAN : Inject(a, d))
  \/ RequestCleanup \/ BeginCleanup \/ (\E a \in BOOLEAN, d \in BOOLEAN : Release(a, d))
Next == Advance \/ PermissionChange
Spec == Init /\ [][Next]_vars

BookkeepingUpdatedBeforeAwait == s.phase = "inject" => s.remembered = s.requestedDown
DuplicatesNeverInject == s.skipped => ~s.inputAttempted
FailedDownStillSchedulesRelease == s.phase = "done" /\ ~s.initiallyHeld /\ s.requestedDown /\ s.inputResult = "error" => s.cleanupAttempted
\* This diagnostic must fail: ordinary failed key-up/button-up already removed
\* the only remembered token, so subsequent terminate never retries that up.
FailedUpNotForgotten == s.phase = "done" /\ s.initiallyHeld /\ ~s.requestedDown /\ s.inputResult = "error" => ~s.osDown \/ s.cleanupAttempted
ConditionalCompletion == WF_vars(Advance) => (s.phase # "input" ~> s.phase = "done")
FailedCleanupRetained == s.cleanupResult = "error" => s.remembered
\* Deliberately stronger OS-delivery obligation: the APIs supply no such
\* receipt. Its expected counterexample records the remaining trust boundary.
AcceptedCleanupWouldProveDelivery == s.cleanupResult = "ok" => ~s.osDown
====
