---- MODULE EdgeGeometry ----
EXTENDS Integers, Sequences, FiniteSets

\* Coordinate projection of one configured return edge. Rotating axes and
\* reversing signs maps left/right/top/bottom onto the same outward predicate.
\* Origin epochs below are ghost provenance; deployed position events do not
\* carry them. They let the checker expose missing production fences.
CONSTANTS RefreshOnHandoff, RefreshOnMotion, FenceQueuedEvidence, FenceIntentGeometry,
          FilterPositioning, PreserveIdle, MaxEpisodes, MaxGeometryChanges, IntentTTL

ASSUME /\ MaxEpisodes >= 2 /\ IntentTTL >= 2 /\ MaxGeometryChanges >= 2
       /\ RefreshOnHandoff \in BOOLEAN /\ RefreshOnMotion \in BOOLEAN
       /\ FenceQueuedEvidence \in BOOLEAN /\ FilterPositioning \in BOOLEAN
       /\ FenceIntentGeometry \in BOOLEAN
       /\ PreserveIdle \in BOOLEAN

Geometry == {"lcd", "shared", "unavailable"}
Edge(g) == IF g = "shared" THEN -2209 ELSE 0
Points == {-2210, -2209, -2206, -289, -288, 0, 3, 5, 1279, 1280, 1630}
Deltas == {-11, -3, -1, 0, 1, 3, 11}
Contact(g, x, dx) == g # "unavailable" /\ x + dx <= Edge(g)
Retreat(g, x, dx) == g # "unavailable" /\ dx > 0 /\ x >= Edge(g) + 3
None == [kind |-> "none", episode |-> 0, geometry |-> "lcd", revision |-> 0, valid |-> FALSE]

VARIABLE s
vars == <<s>>

Init == s = [actual |-> "lcd", cached |-> "lcd", subscribed |-> FALSE,
             revision |-> 0, cachedRevision |-> 0, intentRevision |-> 0,
             episode |-> 0, entered |-> FALSE, registration |-> FALSE,
             nativeRearm |-> FALSE, observationRearm |-> FALSE,
             intent |-> "none", intentGeometry |-> "lcd",
             intentEpisode |-> 0, timer |-> 0, queued |-> None,
             released |-> FALSE, badEvidence |-> FALSE, badReturn |-> FALSE,
             badIdle |-> FALSE, badQueued |-> FALSE, badMissingEvidence |-> FALSE,
             witness |-> "none", badX |-> 0, badDx |-> 0]

TypeOK ==
    /\ s.actual \in Geometry /\ s.cached \in Geometry
    /\ s.episode \in 0..MaxEpisodes
    /\ s.revision \in 0..MaxGeometryChanges
    /\ s.cachedRevision \in 0..MaxGeometryChanges
    /\ s.intentRevision \in 0..MaxGeometryChanges
    /\ s.intent \in {"none", "primed", "rearmed"}
    /\ s.intentGeometry \in Geometry /\ s.intentEpisode \in 0..MaxEpisodes
    /\ s.timer \in 0..IntentTTL
    /\ s.queued.kind \in {"none", "contact", "retreat"}
    /\ s.queued.episode \in 0..MaxEpisodes /\ s.queued.geometry \in Geometry
    /\ s.queued.revision \in 0..MaxGeometryChanges
    /\ \A b \in {s.subscribed, s.entered, s.registration, s.nativeRearm, s.observationRearm,
                   s.released, s.badEvidence, s.badReturn, s.badIdle, s.badQueued,
                   s.badMissingEvidence,
                   s.queued.valid} : b \in BOOLEAN

Subscribe == /\ ~s.subscribed /\ s' = [s EXCEPT !.subscribed = TRUE]
Topology(g) == /\ g \in Geometry /\ s.revision < MaxGeometryChanges
               /\ s' = [s EXCEPT !.actual = g, !.revision = @ + 1,
                                  !.observationRearm = FALSE]
\* Notification can be delayed forever or absent; no fairness on this action.
Notification == /\ s.subscribed /\ s.cachedRevision # s.revision
                /\ s' = [s EXCEPT !.cached = s.actual, !.cachedRevision = s.revision,
                                   !.nativeRearm = FALSE]

Enter == /\ ~s.entered /\ s.episode < MaxEpisodes
         /\ s' = [s EXCEPT !.episode = @ + 1, !.entered = TRUE,
                    !.registration = TRUE, !.intent = "none", !.timer = 0,
                    !.nativeRearm = FALSE, !.observationRearm = FALSE, !.released = FALSE,
                    !.cached = IF RefreshOnHandoff THEN s.actual ELSE s.cached,
                    !.cachedRevision = IF RefreshOnHandoff THEN s.revision ELSE @]
Leave == /\ s.entered
         /\ s' = [s EXCEPT !.entered = FALSE, !.registration = FALSE,
                    !.intent = "none", !.timer = 0, !.nativeRearm = FALSE,
                    !.observationRearm = FALSE]
Idle == /\ s.entered /\ s.registration
        /\ s' = [s EXCEPT !.registration = PreserveIdle,
                   !.badIdle = ~PreserveIdle, !.witness = "idle"]

\* Motion sample is interpreted against one OS snapshot. This assumes a
\* coherent native event/snapshot pair; the OS API guarantee is an explicit
\* implementation trust boundary, not something TLC establishes.
Motion(x, dx, positioning) ==
    /\ s.entered /\ s.queued.kind = "none"
    /\ x \in Points /\ dx \in Deltas /\ positioning \in BOOLEAN
    /\ s.actual = "unavailable" \/
         (x >= Edge(s.actual) /\ x <= IF s.actual = "shared" THEN 1631 ELSE 1280)
    /\ LET geometry == IF RefreshOnMotion THEN s.actual ELSE s.cached
           rearm == IF RefreshOnMotion /\ s.cachedRevision # s.revision
                    THEN FALSE ELSE s.nativeRearm
           ignored == positioning /\ FilterPositioning
           kind == IF ignored THEN "none"
                   ELSE IF rearm THEN
                     IF Retreat(geometry, x, dx) THEN "retreat" ELSE "none"
                   ELSE IF Contact(geometry, x, dx) THEN "contact" ELSE "none"
           observed == IF positioning THEN "none"
                       ELSE IF s.observationRearm THEN
                         IF Retreat(s.actual, x, dx) THEN "retreat" ELSE "none"
                       ELSE IF Contact(s.actual, x, dx) THEN "contact" ELSE "none"
           valid == ~positioning /\
                      (IF kind = "contact" THEN Contact(s.actual, x, dx)
                       ELSE IF kind = "retreat" THEN Retreat(s.actual, x, dx)
                       ELSE TRUE)
       IN s' = [s EXCEPT
          !.cached = geometry,
          !.cachedRevision = IF RefreshOnMotion THEN s.revision ELSE @,
          !.nativeRearm = IF kind = "contact" THEN TRUE
                         ELSE IF kind = "retreat" THEN FALSE ELSE rearm,
          !.observationRearm = IF observed = "contact" THEN TRUE
                              ELSE IF observed = "retreat" THEN FALSE ELSE @,
          !.queued = IF kind = "none" THEN None
                     ELSE [kind |-> kind, episode |-> s.episode,
                           geometry |-> s.actual, revision |-> s.revision, valid |-> valid],
          !.badEvidence = s.badEvidence \/ (kind # "none" /\ ~valid),
          !.badMissingEvidence = s.badMissingEvidence \/ (observed # "none" /\ kind # observed),
          !.badX = IF kind # "none" /\ ~valid THEN x ELSE @,
          !.badDx = IF kind # "none" /\ ~valid THEN dx ELSE @,
          !.witness = IF kind # "none" /\ ~valid THEN "false_native_evidence" ELSE @]

Consume ==
    /\ s.queued.kind # "none"
    /\ LET q == s.queued
           current == s.entered /\ s.registration /\ q.episode = s.episode
                      /\ q.geometry = s.actual /\ q.revision = s.revision /\ q.valid
           accept == s.entered /\ s.registration
                     /\ (~FenceQueuedEvidence \/ current)
           staleIntent == FenceIntentGeometry /\
                          (s.intentEpisode # s.episode \/ s.intentGeometry # s.actual
                           \/ s.intentRevision # s.revision)
           intent == IF staleIntent THEN "none" ELSE s.intent
           confirm == accept /\ q.kind = "contact" /\ intent = "rearmed"
                      /\ s.timer > 0
           proof == current /\ s.intentEpisode = s.episode
                    /\ s.intentGeometry = s.actual /\ s.intentRevision = s.revision
           nextIntent == IF ~accept THEN intent
                         ELSE IF q.kind = "contact" THEN
                           IF confirm THEN "none"
                           ELSE IF intent = "none" \/ s.timer = 0 THEN "primed"
                           ELSE intent
                         ELSE IF intent = "primed" /\ s.timer > 0
                              THEN "rearmed" ELSE intent
       IN s' = [s EXCEPT !.queued = None, !.intent = nextIntent,
          !.intentEpisode = IF accept /\ q.kind = "contact" /\ ~confirm
                              /\ (intent = "none" \/ s.timer = 0)
                            THEN q.episode ELSE @,
          !.intentGeometry = IF accept /\ q.kind = "contact" /\ ~confirm
                               /\ (intent = "none" \/ s.timer = 0)
                             THEN q.geometry ELSE @,
          !.intentRevision = IF accept /\ q.kind = "contact" /\ ~confirm
                               /\ (intent = "none" \/ s.timer = 0)
                             THEN q.revision ELSE @,
          !.timer = IF nextIntent = "none" THEN 0
                    ELSE IF accept /\ (nextIntent # s.intent \/ staleIntent) THEN IntentTTL ELSE @,
          !.released = s.released \/ confirm,
          !.badReturn = s.badReturn \/ (confirm /\ ~proof),
          !.badQueued = s.badQueued \/ (accept /\ ~current),
          !.witness = IF confirm THEN "return" ELSE @]

Tick == /\ s.timer > 0
        /\ s' = [s EXCEPT !.timer = @ - 1,
                   !.intent = IF s.timer = 1 THEN "none" ELSE @]
\* Explicit quiescent environment action; progress is checked separately.
Wait == UNCHANGED s
Next == Subscribe \/ Enter \/ Leave \/ Idle \/ Notification \/ Consume \/ Tick
        \/ (\E g \in Geometry : Topology(g))
        \/ (\E x \in Points, dx \in Deltas, p \in BOOLEAN : Motion(x, dx, p))
        \/ Wait
Spec == Init /\ [][Next]_vars /\ WF_vars(Consume) /\ WF_vars(Tick)

NoFalseNativeEvidence == ~s.badEvidence
NoMissedNativeEvidence == ~s.badMissingEvidence
NoUnprovenReturn == ~s.badReturn
NoStaleQueuedEvidence == ~s.badQueued
IdlePreservesReturn == ~s.badIdle
QueuedEvidenceSettles == (s.queued.kind # "none") ~> (s.queued.kind = "none")
IntentSettles == \A ep \in 0..MaxEpisodes, g \in Geometry, rev \in 0..MaxGeometryChanges :
    (s.intent # "none" /\ s.intentEpisode = ep /\ s.intentGeometry = g /\ s.intentRevision = rev) ~>
    (s.intent = "none" \/ s.intentEpisode # ep \/ s.intentGeometry # g \/ s.intentRevision # rev)
NoReturnWitness == ~s.released
NoReentryWitness == s.episode < 2
=============================================================================
