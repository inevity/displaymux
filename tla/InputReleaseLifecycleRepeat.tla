---- MODULE InputReleaseLifecycleRepeat ----
EXTENDS Naturals

\* Mac: macos.rs:137-197, 576-607, 638-646. Windows: windows.rs:109-137,
\* 279-301. Both backends ignore EmulationHandle and own ONE repeat task.
\* Two handles use disjoint keys/buttons, so a cross-handle effect is visible
\* without conflating overlapping physical key ownership or reference counts.
\* Key 2 repeats for handle 2; cleanup targets either handle 1 or handle 2.
\* Mac already released key 1 while replacing its previous repeat task;
\* Windows retains both key downs. Shared modifier state belongs to handle 2.
\* Both key-up delivery outcomes are explicit; task stopping never proves it.
\* The current durable notify_one permit is preserved before the first poll.
\* LostNotify is an intentional old-notify_waiters mutant, not current code.
\* Windows abort disables further injection before a later task-drop step;
\* there is no concurrent synchronous key_event on its single local executor.
\* A Windows repeat API error stops the task and queues the first backend
\* error (windows.rs:288-290); wrapper teardown is checked in the other model.
\* The one-error channel is initially empty here; previous-generation channel
\* backpressure and the parent session's poll_error scheduling are excluded.
\* Corrected is a PROPOSED owner-scoped cancellation/reset contract. Enforcing
\* one accepted input owner would be an alternative outside this model.

CONSTANTS Corrected, Backend, Target, LostNotify
ASSUME /\ Corrected \in BOOLEAN /\ Backend \in {"mac", "windows"}
       /\ Target \in {1, 2} /\ LostNotify \in BOOLEAN

Handles == {1, 2}
VARIABLE s
vars == <<s>>

Init == s = [phase |-> "ready", repeatHandle |-> TRUE, repeatLive |-> TRUE,
  repeatOwner |-> 2, polled |-> FALSE, permit |-> FALSE,
  stopRequested |-> FALSE, injectEnabled |-> TRUE,
  repeatFinishing |-> FALSE, osKeys |-> IF Backend = "mac" THEN {2} ELSE Handles,
  remembered |-> [h \in Handles |-> {h}], backendButtons |-> Handles,
  osModifiers |-> TRUE, cleanupComplete |-> FALSE, keyUpAccepted |-> FALSE,
  permission |-> TRUE, repeatErrorQueued |-> FALSE, sawPrepollCancel |-> FALSE, otherRepeatStopped |-> FALSE,
  last |-> "init"]

TypeOK ==
  /\ s.phase \in {"ready", "cancel", "wait", "inject", "modifiers", "destroy", "done"}
  /\ s.repeatOwner \in Handles /\ s.osKeys \subseteq Handles
  /\ s.backendButtons \subseteq Handles
  /\ s.remembered \in [Handles -> SUBSET Handles]
  /\ \A f \in {"repeatHandle", "repeatLive", "polled", "permit", "stopRequested", "injectEnabled", "repeatFinishing", "osModifiers", "cleanupComplete", "keyUpAccepted", "permission", "repeatErrorQueued", "sawPrepollCancel", "otherRepeatStopped"} : s[f] \in BOOLEAN

BeginCleanup ==
  /\ s.phase = "ready"
  /\ s' = [s EXCEPT !.phase = "cancel", !.remembered[Target] = {},
                    !.last = "wrapper_removes_key_before_backend_key_up"]

RequestCancel ==
  /\ s.phase = "cancel"
  /\ LET owns == ~Corrected \/ Target = s.repeatOwner
     IN s' = [s EXCEPT
       !.phase = IF Backend = "mac" /\ owns THEN "wait" ELSE "inject",
       !.repeatHandle = IF owns THEN FALSE ELSE @,
       !.stopRequested = IF owns THEN TRUE ELSE @,
       !.permit = IF Backend = "mac" /\ owns THEN (~LostNotify \/ s.polled) ELSE @,
       !.injectEnabled = IF Backend = "windows" /\ owns THEN FALSE ELSE @,
       !.sawPrepollCancel = @ \/ (owns /\ ~s.polled),
       !.otherRepeatStopped = @ \/ (owns /\ Target # s.repeatOwner),
       !.last = IF ~owns THEN "preserve_other_owner_repeat"
                ELSE IF Backend = "mac" THEN "take_handle_notify_one_then_join"
                ELSE "take_handle_abort_before_key_up"]

PollRepeat ==
  /\ s.repeatLive /\ ~s.polled
  /\ s' = [s EXCEPT !.polled = TRUE, !.last = "repeat_first_poll"]

ConsumeStopPermit ==
  /\ Backend = "mac" /\ s.repeatLive /\ s.polled /\ s.permit
  /\ ~s.repeatFinishing
  /\ s' = [s EXCEPT !.permit = FALSE, !.injectEnabled = FALSE,
       !.repeatFinishing = TRUE, !.last = "repeat_observes_durable_stop"]

RepeatFinalKeyUp(delivered) ==
  /\ Backend = "mac" /\ s.repeatLive /\ s.repeatFinishing
  /\ delivered \in BOOLEAN /\ (delivered => s.permission)
  /\ s' = [s EXCEPT !.osKeys = IF delivered THEN @ \ {s.repeatOwner} ELSE @,
       !.repeatLive = FALSE, !.repeatFinishing = FALSE,
       !.last = IF delivered THEN "repeat_final_key_up_delivered" ELSE "repeat_final_key_up_unverified"]

FinishWindowsAbort ==
  /\ Backend = "windows" /\ s.repeatLive /\ s.stopRequested
  /\ s' = [s EXCEPT !.repeatLive = FALSE, !.last = "aborted_repeat_future_dropped"]

JoinRepeat ==
  /\ s.phase = "wait" /\ ~s.repeatLive
  /\ s' = [s EXCEPT !.phase = "inject", !.last = "repeat_join_completed"]

RepeatTick(delivered) ==
  /\ s.repeatLive /\ s.polled /\ s.injectEnabled /\ ~s.repeatFinishing
  /\ delivered \in BOOLEAN /\ (delivered => s.permission)
  /\ (Backend = "windows" => s.permission)
  /\ s' = [s EXCEPT !.osKeys = IF delivered THEN @ \cup {s.repeatOwner} ELSE @,
       !.last = IF delivered THEN "repeat_down_delivered" ELSE "repeat_down_unverified"]

RepeatAPIError ==
  /\ Backend = "windows" /\ s.repeatLive /\ s.polled /\ s.injectEnabled
  /\ ~s.repeatErrorQueued
  /\ s' = [s EXCEPT !.repeatLive = FALSE, !.injectEnabled = FALSE,
       !.repeatErrorQueued = TRUE, !.last = "repeat_send_input_error_queued_then_exit"]

InjectRequestedKeyUp(accepted, delivered) ==
  /\ s.phase = "inject" /\ accepted \in BOOLEAN /\ delivered \in BOOLEAN
  /\ (delivered => accepted /\ s.permission)
  /\ IF Backend = "mac" THEN accepted /\ ~delivered
     ELSE (~s.permission => ~accepted)
  /\ s' = [s EXCEPT !.phase = "modifiers", !.keyUpAccepted = accepted,
       !.osKeys = IF delivered THEN @ \ {Target} ELSE @,
       !.last = IF Backend = "mac" THEN "mac_key_up_only_cancels_repeat"
                ELSE IF accepted THEN "windows_key_up_api_accepted" ELSE "windows_key_up_error"]

ResetModifiers(delivered) ==
  /\ s.phase = "modifiers" /\ delivered \in BOOLEAN
  /\ (delivered => s.permission /\ Backend = "mac")
  /\ s' = [s EXCEPT !.phase = "destroy",
       !.osModifiers = IF Backend = "mac" /\ delivered /\ (~Corrected \/ Target = 2) THEN FALSE ELSE @,
       !.last = "modifier_zero_attempted_after_key_up"]

DestroyBackend ==
  /\ s.phase = "destroy"
  /\ s' = [s EXCEPT !.phase = "done", !.cleanupComplete = TRUE,
       !.backendButtons = IF Backend = "mac" THEN
         (IF Corrected THEN @ \ {Target} ELSE {}) ELSE @,
       !.last = IF Backend = "mac" THEN "mac_global_session_reset" ELSE "windows_pointer_reset_only"]

PermissionChange == s' = [s EXCEPT !.permission = ~@, !.last = "permission_changed"]
MainStep == BeginCleanup \/ RequestCancel \/ JoinRepeat
  \/ (\E a \in BOOLEAN, d \in BOOLEAN : InjectRequestedKeyUp(a, d))
  \/ (\E d \in BOOLEAN : ResetModifiers(d)) \/ DestroyBackend
RepeatStep == PollRepeat \/ ConsumeStopPermit
  \/ (\E d \in BOOLEAN : RepeatFinalKeyUp(d)) \/ FinishWindowsAbort
Next == MainStep \/ RepeatStep \/ RepeatAPIError \/ (\E d \in BOOLEAN : RepeatTick(d)) \/ PermissionChange
Spec == Init /\ [][Next]_vars

OtherHandleBookkeepingPreserved == s.remembered[3 - Target] = {3 - Target}
NoRepeatInjectionAfterOwnerCleanup == s.cleanupComplete /\ Target = s.repeatOwner => ~s.injectEnabled
MacCleanupJoinsRepeat == Backend = "mac" /\ s.cleanupComplete /\ Target = s.repeatOwner => ~s.repeatLive
OtherHandleRepeatPreserved == Target # s.repeatOwner => ~s.otherRepeatStopped
OtherHandleMacStatePreserved == Target = 1 /\ s.cleanupComplete /\ Backend = "mac" =>
  2 \in s.backendButtons /\ s.osModifiers
\* False expectation retained as a diagnostic: stopped task != released OS key.
StoppedRepeatWouldProveOSKeyUp == s.cleanupComplete /\ Target = 2 => 2 \notin s.osKeys

\* Conditional scheduling/return assumption, NOT part of Spec and not a promise
\* of permission recovery or successful injection. With LostNotify=TRUE this
\* still fails: no stop action is enabled after the early notification is lost.
ConditionalCleanupCompletion ==
  (WF_vars(MainStep) /\ WF_vars(PollRepeat) /\ WF_vars(ConsumeStopPermit)
   /\ WF_vars(\E d \in BOOLEAN : RepeatFinalKeyUp(d))) =>
  (s.phase # "ready" ~> s.cleanupComplete)

NoPrepollStopCompletion == ~(s.sawPrepollCancel /\ s.cleanupComplete)
NoStoppedButOSDown == ~(s.cleanupComplete /\ Target = 2 /\ 2 \in s.osKeys)
====
