---- MODULE WindowsCursorRecovery ----
EXTENDS Naturals

\* Component regression for the observed failed SetCursorPos during Enter.
\* The failing native call is supplied by the scenario, not forced by fairness.
\* Cursor read and SendInput availability are independent during the outage.
\* Restore represents an external unlock/permission recovery and is not fair.
\* The component excludes held input, wire delivery, TV control and OS internals.
CONSTANTS AutoRetryCursor, ProbeCursorAccess
ASSUME /\ AutoRetryCursor \in BOOLEAN /\ ProbeCursorAccess \in BOOLEAN
VARIABLE s
vars == <<s>>

Init == \E read \in BOOLEAN, inject \in BOOLEAN :
    s = [phase |-> "centering", cursorRead |-> read, injection |-> inject,
         cursorWrite |-> FALSE, ready |-> TRUE, epoch |-> 1,
         failed |-> FALSE, restored |-> FALSE, badProbe |-> FALSE]

TypeOK ==
    /\ s.phase \in {"centering", "cleanup", "waiting", "probing",
                    "latched", "ready", "acknowledged"}
    /\ s.epoch \in 1..3
    /\ \A b \in {s.cursorRead, s.injection, s.cursorWrite, s.ready,
                  s.failed, s.restored, s.badProbe} : b \in BOOLEAN

CursorCallFailed ==
    /\ s.phase = "centering" /\ ~s.cursorWrite
    /\ s' = [s EXCEPT !.phase = "cleanup", !.failed = TRUE]

\* This scenario has no held input; native cleanup returns. Publication/transport
\* queues are outside the boundary. This is the worker's disabled generation.
CleanupComplete ==
    /\ s.phase = "cleanup"
    /\ s' = [s EXCEPT !.phase = IF AutoRetryCursor THEN "waiting" ELSE "latched",
                      !.ready = FALSE, !.epoch = 2]

RestoreNativeAccess ==
    /\ s.failed /\ ~s.restored
    /\ s' = [s EXCEPT !.restored = TRUE, !.cursorRead = TRUE,
                      !.injection = TRUE, !.cursorWrite = TRUE]

RetryTimer ==
    /\ s.phase = "waiting"
    /\ s' = [s EXCEPT !.phase = "probing"]

ProbeAllowed == s.injection /\ (~ProbeCursorAccess \/ s.cursorRead)
ProbeDenied ==
    /\ s.phase = "probing" /\ ~ProbeAllowed
    /\ s' = [s EXCEPT !.phase = "waiting"]
ProbeSucceeded ==
    /\ s.phase = "probing" /\ ProbeAllowed
    /\ s' = [s EXCEPT !.phase = "ready", !.ready = TRUE, !.epoch = 3,
                      !.badProbe = @ \/ ~s.cursorRead]

\* A later human gesture is optional. Ack requires a successful native center.
SuccessfulCenter ==
    /\ s.phase = "ready" /\ s.cursorWrite
    /\ s' = [s EXCEPT !.phase = "acknowledged"]
Idle ==
    /\ s.phase \in {"ready", "acknowledged", "latched"}
    /\ UNCHANGED s
Next == CursorCallFailed \/ CleanupComplete \/ RestoreNativeAccess \/ RetryTimer
        \/ ProbeDenied \/ ProbeSucceeded \/ SuccessfulCenter \/ Idle
Spec == Init /\ [][Next]_vars
        /\ WF_vars(CursorCallFailed) /\ WF_vars(CleanupComplete)
        /\ WF_vars(RetryTimer) /\ WF_vars(ProbeDenied) /\ WF_vars(ProbeSucceeded)

NoFalseProbeRecovery == ~s.badProbe
NoAckBeforeRecovery == s.phase = "acknowledged" => s.restored /\ s.ready
RecoveryAfterUnlock == s.restored ~> (s.phase \in {"ready", "acknowledged"})
NoRecoveryWitness == ~(s.restored /\ s.phase = "ready" /\ s.epoch = 3)
=============================================================================
