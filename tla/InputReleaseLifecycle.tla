---- MODULE InputReleaseLifecycle ----
EXTENDS Naturals, FiniteSets

\* Source-derived wrapper model: input-emulation/src/lib.rs:157-289.
\* One handle's already-successful downs are the initial workload. On Mac,
\* earlier repeat-replacement final key-ups may have failed to deliver, so
\* earlier actual key downs can survive while NK owns the sole repeat task.
\* Mac key-up cancels that task; it does not directly post the requested key's
\* key-up (macos.rs:593-596). Later key-up calls find no task to release.
\* The OS
\* effect and the API result are different: neither CGEvent::post nor a
\* successful SendInput count is a delivery receipt. Permission may change.
\* NK/NB bound distinct supported mapped representatives, not literal evdev
\* integer codes or the number of failures.
\* Actual key 1 also represents a held modifier on Windows. Mac's separate
\* depressed-modifier event has its own outcome; Windows ignores that event.
\*
\* Corrected=FALSE preserves drain-before-await, all-attempts/first-error,
\* Result-discarding destroy, second release, and unguarded fresh-handle input.
\* Corrected=TRUE is a PROPOSED contract: retain an explicit uncertainty ledger
\* before attempts, retry its exact values, and gate clean reentry on resolution.
\* It also converts Mac's missing mouse-location unwrap panic (macos.rs:507)
\* to a reported release error, preserving the remaining cleanup attempts.
\* Observe* is a hypothetical trusted external confirmation, NOT an existing
\* Mac/Windows API receipt. It never infers OS state from emptied bookkeeping.
\* Every consume completion is separate from drain/return/destroy. Ordinary
\* Terminate does not cancel destroy: emulation.rs:731-752 serially awaits it.
\* Abrupt process death, physical local input, overlapping same-key ownership,
\* Linux backend internals and network delivery are outside this focused model.
\* InputReleaseLifecycleRepeat separately checks global repeat/handle effects.

CONSTANTS Corrected, Backend, NK, NB, MaxCalls
ASSUME /\ Corrected \in BOOLEAN /\ Backend \in {"mac", "windows"}
       /\ NK \in Nat \ {0} /\ NB \in Nat \ {0} /\ MaxCalls >= 2

Keys == 1..NK
Buttons == 1..NB
Causes == {"releaseOnly", "edgeReturn", "idle", "Leave", "disconnect", "terminate"}
Phases == {"keys", "buttons", "modifiers"}
VARIABLE s
vars == <<s>>

Init == s = [pc |-> "active", handle |-> TRUE, rememberedKeys |-> Keys,
  rememberedButtons |-> Buttons, osKeys |-> Keys, osButtons |-> Buttons,
  osModifiers |-> TRUE, repeatKey |-> NK, debtKeys |-> {}, debtButtons |-> {}, modifierDebt |-> FALSE,
  pendingKeys |-> {}, pendingButtons |-> {}, snapshotKeys |-> {}, snapshotButtons |-> {},
  attemptedKeys |-> {}, attemptedButtons |-> {}, firstKeys |-> {}, firstButtons |-> {},
  call |-> 0, cause |-> "releaseOnly", error |-> FALSE, result |-> "none",
  permission |-> TRUE, reentered |-> FALSE, verifiedClean |-> FALSE,
  firstSnapshotTaken |-> FALSE, last |-> "init"]

Unresolved == s.debtKeys # {} \/ s.debtButtons # {} \/ s.modifierDebt
OSDown == s.osKeys # {} \/ s.osButtons # {} \/ s.osModifiers
Finished == s.pc \in {"returned", "destroyed", "terminated"}

TypeOK ==
  /\ s.pc \in {"active", "keys", "buttons", "modifiers", "returned", "destroyed", "terminated", "panicked"}
  /\ s.handle \in BOOLEAN /\ s.osModifiers \in BOOLEAN
  /\ s.permission \in BOOLEAN /\ s.error \in BOOLEAN
  /\ s.modifierDebt \in BOOLEAN /\ s.reentered \in BOOLEAN
  /\ s.verifiedClean \in BOOLEAN /\ s.firstSnapshotTaken \in BOOLEAN
  /\ s.call \in 0..MaxCalls /\ s.cause \in Causes
  /\ s.repeatKey \in 0..NK
  /\ s.result \in {"none", "ok", "error"}
  /\ \A f \in {"rememberedKeys", "osKeys", "debtKeys", "pendingKeys", "snapshotKeys", "attemptedKeys", "firstKeys"} : s[f] \subseteq Keys
  /\ \A f \in {"rememberedButtons", "osButtons", "debtButtons", "pendingButtons", "snapshotButtons", "attemptedButtons", "firstButtons"} : s[f] \subseteq Buttons

BeginRelease(cause) ==
  /\ cause \in Causes /\ s.call < MaxCalls
  /\ s.pc \in {"active", "returned", "destroyed"}
  /\ ~s.reentered
  /\ LET ks == s.rememberedKeys \cup (IF Corrected THEN s.debtKeys ELSE {})
         bs == s.rememberedButtons \cup (IF Corrected THEN s.debtButtons ELSE {})
     IN s' = [s EXCEPT !.pc = "keys", !.call = @ + 1, !.cause = cause,
       !.pendingKeys = ks, !.snapshotKeys = ks, !.snapshotButtons = bs,
       !.rememberedKeys = {}, !.attemptedKeys = {}, !.attemptedButtons = {},
       !.firstKeys = IF s.call = 0 THEN ks ELSE @,
       !.firstButtons = IF s.call = 0 THEN bs ELSE @,
       !.firstSnapshotTaken = TRUE,
       !.debtKeys = IF Corrected THEN @ \cup ks ELSE @,
       !.debtButtons = IF Corrected THEN @ \cup bs ELSE @,
       !.modifierDebt = IF Corrected THEN TRUE ELSE @,
       !.result = "none", !.error = FALSE, !.verifiedClean = FALSE,
       !.last = "drain_keys_before_await"]

\* accepted=FALSE is observable Windows injection failure. macOS returns Ok
\* even when creation fails; accepted=TRUE, delivered=FALSE includes that and
\* permission loss/post-without-receipt. These are possible outcomes, not a
\* claim that an observed incident experienced one of them.
OutcomeAllowed(accepted, delivered) ==
  /\ accepted \in BOOLEAN /\ delivered \in BOOLEAN
  /\ (delivered => accepted /\ s.permission)
  /\ (Backend = "mac" => accepted)
  /\ (Backend = "windows" /\ ~s.permission => ~accepted)

ReleaseKey(key, accepted, delivered) ==
  /\ s.pc = "keys" /\ key \in s.pendingKeys
  /\ OutcomeAllowed(accepted, delivered)
  /\ (Backend = "mac" /\ s.repeatKey = 0 => ~delivered)
  /\ s' = [s EXCEPT !.pendingKeys = @ \ {key}, !.attemptedKeys = @ \cup {key},
       !.osKeys = IF delivered THEN @ \ {IF Backend = "mac" THEN s.repeatKey ELSE key} ELSE @,
       !.repeatKey = IF Backend = "mac" THEN 0 ELSE @,
       !.osModifiers = IF Backend = "windows" /\ key = 1 /\ delivered THEN FALSE ELSE @,
       !.error = @ \/ ~accepted,
       !.last = IF delivered THEN "key_up_delivered" ELSE IF accepted THEN "key_up_api_ok_unverified" ELSE "key_up_error"]

DrainButtons ==
  /\ s.pc = "keys" /\ s.pendingKeys = {}
  /\ s' = [s EXCEPT !.pc = "buttons", !.pendingButtons = s.snapshotButtons,
       !.rememberedButtons = {}, !.last = "drain_buttons_after_all_key_attempts"]

ReleaseButton(button, accepted, delivered) ==
  /\ s.pc = "buttons" /\ button \in s.pendingButtons
  /\ OutcomeAllowed(accepted, delivered)
  /\ s' = [s EXCEPT !.pendingButtons = @ \ {button}, !.attemptedButtons = @ \cup {button},
       !.osButtons = IF delivered THEN @ \ {button} ELSE @,
       !.error = @ \/ ~accepted,
       !.last = IF delivered THEN "button_up_delivered" ELSE IF accepted THEN "button_up_api_ok_unverified" ELSE "button_up_error"]

MacButtonLocationMissing(button) ==
  /\ Backend = "mac" /\ s.pc = "buttons" /\ button \in s.pendingButtons
  /\ s' = IF Corrected THEN
       [s EXCEPT !.pendingButtons = @ \ {button}, !.attemptedButtons = @ \cup {button},
         !.error = TRUE, !.last = "missing_button_location_reported_error"]
     ELSE [s EXCEPT !.pc = "panicked", !.pendingKeys = {}, !.pendingButtons = {},
         !.rememberedKeys = {}, !.rememberedButtons = {}, !.handle = FALSE,
         !.last = "button_location_unwrap_panics_emulation_task"]

BeginModifiers ==
  /\ s.pc = "buttons" /\ s.pendingButtons = {}
  /\ s' = [s EXCEPT !.pc = "modifiers", !.last = "all_keys_and_buttons_attempted"]

ReleaseModifiers(accepted, delivered) ==
  /\ s.pc = "modifiers"
  /\ IF Backend = "mac" THEN OutcomeAllowed(accepted, delivered)
     ELSE accepted /\ ~delivered
  /\ s' = [s EXCEPT !.pc = "returned", !.osModifiers = IF delivered THEN FALSE ELSE @,
       !.error = @ \/ ~accepted,
       !.result = IF s.error \/ ~accepted THEN "error" ELSE "ok",
       !.last = IF Backend = "windows" THEN "modifiers_ignored_return_first_error" ELSE "modifiers_post_return_api_ok"]

Destroy(delivered) ==
  /\ s.pc = "returned" /\ s.cause # "releaseOnly"
  /\ delivered \in BOOLEAN
  /\ (delivered => Backend = "mac" /\ s.permission /\ s.handle)
  /\ s' = [s EXCEPT !.pc = IF s.cause = "terminate" THEN "terminated" ELSE "destroyed",
       !.handle = FALSE, !.rememberedKeys = {}, !.rememberedButtons = {},
       !.osModifiers = IF delivered THEN FALSE ELSE @,
       !.last = "destroy_discards_release_result"]

PermissionChange == s' = [s EXCEPT !.permission = ~@, !.last = "permission_changed"]

\* The observer is deliberately stronger than API acceptance. Corrected
\* bookkeeping may retain uncertainty for an event that actually delivered.
ObserveKey(key) == /\ Corrected /\ key \in s.debtKeys \ s.osKeys
                  /\ s' = [s EXCEPT !.debtKeys = @ \ {key}, !.last = "trusted_key_release_observation"]
ObserveButton(button) == /\ Corrected /\ button \in s.debtButtons \ s.osButtons
                        /\ s' = [s EXCEPT !.debtButtons = @ \ {button}, !.last = "trusted_button_release_observation"]
ObserveModifiers == /\ Corrected /\ s.modifierDebt /\ ~s.osModifiers
                    /\ s' = [s EXCEPT !.modifierDebt = FALSE, !.last = "trusted_modifier_release_observation"]
ConfirmClean == /\ Corrected /\ Finished /\ ~Unresolved
                /\ ~s.verifiedClean
                /\ s' = [s EXCEPT !.verifiedClean = TRUE, !.last = "confirmed_clean"]

Reenter ==
  /\ s.pc \in {"returned", "destroyed"} /\ ~s.reentered
  /\ (~Corrected \/ s.verifiedClean)
  /\ s' = [s EXCEPT !.pc = "active", !.handle = TRUE, !.reentered = TRUE,
       !.last = "fresh_handle_input_after_remove"]

AdvanceRelease ==
  (\E k \in Keys, a \in BOOLEAN, d \in BOOLEAN : ReleaseKey(k, a, d))
  \/ DrainButtons
  \/ (\E b \in Buttons, a \in BOOLEAN, d \in BOOLEAN : ReleaseButton(b, a, d))
  \/ (\E b \in Buttons : MacButtonLocationMissing(b))
  \/ BeginModifiers
  \/ (\E a \in BOOLEAN, d \in BOOLEAN : ReleaseModifiers(a, d))

Next == (\E cause \in Causes : BeginRelease(cause)) \/ AdvanceRelease
        \/ (\E d \in BOOLEAN : Destroy(d))
        \/ PermissionChange \/ (\E k \in Keys : ObserveKey(k))
        \/ (\E b \in Buttons : ObserveButton(b)) \/ ObserveModifiers \/ ConfirmClean \/ Reenter
Spec == Init /\ [][Next]_vars

AllAttemptsBeforeReturn == Finished =>
  s.attemptedKeys = s.snapshotKeys /\ s.attemptedButtons = s.snapshotButtons
ExactFirstSnapshot == s.firstSnapshotTaken => s.firstKeys = Keys /\ s.firstButtons = Buttons
NoForgottenOSDown ==
  /\ s.osKeys \subseteq s.rememberedKeys \cup s.pendingKeys \cup s.debtKeys
  /\ s.osButtons \subseteq s.rememberedButtons \cup s.pendingButtons \cup s.debtButtons
NoFalseVerifiedClean == s.verifiedClean => ~OSDown /\ ~Unresolved
NoCleanReentryWithUnresolved == s.reentered => ~OSDown /\ ~Unresolved
\* Deliberate false expectation: an API Ok is NOT an OS delivery receipt.
APIResultWouldProveDelivery == Finished /\ s.result = "ok" => ~OSDown
NoSecondCallForgetsFirstFailure == Finished /\ s.call = 2 => ~OSDown \/ Unresolved
NoAbortedCleanup == s.pc # "panicked"

\* Conditional progress only. No fairness is imposed by Spec; neither input,
\* permission recovery nor delivery is forced. If enabled cleanup continuations
\* are scheduled and their backend awaits return, the finite drain reaches a
\* return or explicit abort even when every injection fails. A panic is never
\* classified as a successful return. This says nothing about OS cleanup.
ConditionalCallCompletion == WF_vars(AdvanceRelease) =>
  ((s.pc \in Phases /\ s.call = 1) ~> (s.pc \notin Phases \/ s.call # 1))
  /\ ((s.pc \in Phases /\ s.call = 2) ~> (s.pc \notin Phases \/ s.call # 2))

\* Reachability checks intentionally fail when the named scenario exists.
NoSecondCall == s.call < 2
NoErrorThenAllAttempts == ~(Finished /\ s.result = "error"
  /\ s.attemptedKeys = Keys /\ s.attemptedButtons = Buttons)
NoMacAcceptedButUnreleased == ~(Backend = "mac" /\ Finished /\ s.result = "ok" /\ OSDown)
NoDegradedReentry == ~(s.reentered /\ OSDown)
NoCleanConfirmation == ~s.verifiedClean
====
