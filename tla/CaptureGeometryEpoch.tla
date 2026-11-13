---- MODULE CaptureGeometryEpoch ----
EXTENDS Naturals

\* Observation/identity companion to EdgeGeometry's coordinate model.
\* actualRevision is ghost history. contextRevision changes ONLY when a
\* callback is received or a different full geometry snapshot is observed.
\* Source numbers are opaque monotonic generations; equality is what matters.
\* NotifyBeforeChange is the documented Quartz pre-change callback assumption.
\* Turning it off includes missed/delayed notifications and exposes silent ABA.
\* Motion and its queried geometry are one coherent sample, an OS trust boundary.
CONSTANTS NotifyBeforeChange, FenceContext, MaxChanges, MaxVisits
ASSUME /\ NotifyBeforeChange \in BOOLEAN /\ FenceContext \in BOOLEAN
       /\ MaxChanges >= 2 /\ MaxVisits >= 2
Geometries == {"lcd", "shared", "unavailable"}
None == [kind |-> "none", visit |-> 0, context |-> 0, actual |-> 0]
BindAtObservation == TRUE
BindAtQueueMutant == FALSE
VARIABLE s
vars == <<s>>
Init == s = [actual |-> "lcd", cached |-> "lcd", actualRevision |-> 0,
             contextRevision |-> 0, notifiedRevision |-> 0,
             visit |-> 0, registered |-> FALSE, rearm |-> FALSE,
             observation |-> None, queued |-> None, intent |-> "none", intentContext |-> 0,
             intentActual |-> 0, badQueued |-> FALSE, badReturn |-> FALSE,
             returned |-> FALSE, sawIdle |-> FALSE]
TypeOK ==
    /\ s.actual \in Geometries /\ s.cached \in Geometries
    /\ s.actualRevision \in 0..MaxChanges /\ s.contextRevision \in 0..MaxChanges
    /\ s.notifiedRevision \in 0..MaxChanges /\ s.visit \in 0..MaxVisits
    /\ s.intentContext \in 0..MaxChanges /\ s.intentActual \in 0..MaxChanges
    /\ s.intent \in {"none", "primed", "rearmed"}
    /\ s.queued \in [kind : {"none", "contact", "retreat"}, visit : 0..MaxVisits,
                       context : 0..MaxChanges, actual : 0..MaxChanges]
    /\ s.observation \in [kind : {"none", "contact", "retreat"}, visit : 0..MaxVisits,
                       context : 0..MaxChanges, actual : 0..MaxChanges]
    /\ \A b \in {s.registered, s.rearm, s.badQueued, s.badReturn,
                  s.returned, s.sawIdle} : b \in BOOLEAN
Enter == /\ ~s.registered /\ s.visit < MaxVisits
         /\ s' = [s EXCEPT !.visit = @ + 1, !.registered = TRUE,
                    !.intent = "none", !.rearm = FALSE]
Leave == /\ s.registered
         /\ s' = [s EXCEPT !.registered = FALSE, !.intent = "none", !.rearm = FALSE]
Topology(g) ==
    /\ g \in Geometries /\ s.actualRevision < MaxChanges
    /\ s' = [s EXCEPT !.actual = g, !.actualRevision = @ + 1,
          !.contextRevision = IF NotifyBeforeChange THEN s.actualRevision + 1 ELSE @,
          !.notifiedRevision = IF NotifyBeforeChange THEN s.actualRevision + 1 ELSE @,
          !.rearm = IF NotifyBeforeChange THEN FALSE ELSE @]
Notification ==
    /\ s.notifiedRevision # s.actualRevision
    /\ s' = [s EXCEPT !.notifiedRevision = s.actualRevision,
                      !.contextRevision = s.actualRevision, !.rearm = FALSE]
\* A changed/error snapshot invalidates old evidence and discards this sample.
RefreshChanged ==
    /\ s.cached # s.actual
    /\ s' = [s EXCEPT !.cached = s.actual, !.contextRevision = s.actualRevision,
                      !.rearm = FALSE]
Motion(kind) ==
    /\ s.registered /\ s.cached = s.actual /\ s.actual # "unavailable"
    /\ s.observation = None /\ kind \in {"contact", "retreat"}
    /\ IF kind = "contact" THEN ~s.rearm ELSE s.rearm
    /\ s' = [s EXCEPT !.rearm = kind = "contact",
          !.observation = [kind |-> kind, visit |-> s.visit,
                       context |-> s.contextRevision, actual |-> s.actualRevision]]
\* Display invalidation can race publication from the event tap thread.
Publish ==
    /\ s.observation # None /\ s.queued = None
    /\ s' = [s EXCEPT !.observation = None,
          !.queued = IF BindAtObservation THEN s.observation
                     ELSE [s.observation EXCEPT !.context = s.contextRevision]]
Consume ==
    /\ s.queued # None
    /\ LET q == s.queued
           current == s.registered /\ q.visit = s.visit
                      /\ q.context = s.contextRevision
           accept == s.registered /\ (~FenceContext \/ current)
           intent == IF s.intentContext # s.contextRevision THEN "none" ELSE s.intent
           confirm == accept /\ q.kind = "contact" /\ intent = "rearmed"
       IN s' = [s EXCEPT !.queued = None,
          !.intent = IF ~accept THEN intent ELSE IF confirm THEN "none"
                      ELSE IF q.kind = "contact" THEN "primed"
                      ELSE IF intent = "primed" THEN "rearmed" ELSE intent,
          !.intentContext = IF accept THEN q.context ELSE @,
          !.intentActual = IF accept /\ q.kind = "contact" /\ ~confirm THEN q.actual ELSE @,
          !.badQueued = s.badQueued \/ (accept /\ (q.actual # s.actualRevision \/ q.visit # s.visit)),
          !.badReturn = s.badReturn \/ (confirm /\ (q.actual # s.actualRevision \/ s.intentActual # s.actualRevision)),
          !.returned = s.returned \/ confirm]
Expire == /\ s.intent # "none" /\ s' = [s EXCEPT !.intent = "none"]
Idle == /\ s.registered /\ s' = [s EXCEPT !.sawIdle = TRUE]
Next == Enter \/ Leave \/ Notification \/ RefreshChanged \/ Publish \/ Consume \/ Expire \/ Idle
        \/ (\E g \in Geometries : Topology(g))
        \/ (\E kind \in {"contact", "retreat"} : Motion(kind)) \/ UNCHANGED s
Spec == Init /\ [][Next]_vars /\ WF_vars(Publish) /\ WF_vars(Consume) /\ WF_vars(Expire)
NoStaleQueuedEvidence == ~s.badQueued
NoCrossGeometryConfirmation == ~s.badReturn
QueuedEvidenceSettles == (s.queued # None) ~> (s.queued = None)
NoReturnAfterIdleWitness == ~(s.returned /\ s.sawIdle)
=============================================================================
