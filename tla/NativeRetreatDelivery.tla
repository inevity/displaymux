---- MODULE NativeRetreatDelivery ----
EXTENDS Naturals, Sequences

\* Focused Layer Shell regression: a completed native Leave/Unlocked callback
\* releases delivery before queuing retreat. The two user contacts are already
\* supplied by this scenario; fairness schedules their runnable processing,
\* not a future human action. Geometry/registration changes and a later release
\* may invalidate the observation; they are never forced to occur or recover.
CONSTANTS BindReleasedDelivery, PreserveObservation
ASSUME /\ BindReleasedDelivery \in BOOLEAN
       /\ PreserveObservation \in BOOLEAN
Edges == {"left", "right", "top", "bottom"}
Causes == {"leave", "unlock"}
Source(c, r, d) == [context |-> c, registration |-> r, delivery |-> d]
Message(k, src) == [kind |-> k, source |-> src]
VARIABLE s
vars == <<s>>
Init == \E edge \in Edges, cause \in Causes :
    s = [edge |-> edge, cause |-> cause, pc |-> 0,
         context |-> 0, registration |-> 0, delivery |-> 0,
         queue |-> <<>>, gesture |-> "primed", badSource |-> FALSE,
         badBegin |-> FALSE, staleDropped |-> FALSE]
TypeOK ==
    /\ s.edge \in Edges /\ s.cause \in Causes /\ s.pc \in 0..3
    /\ s.context \in 0..1 /\ s.registration \in 0..1
    /\ s.delivery \in 0..2 /\ Len(s.queue) <= 2
    /\ s.queue \in Seq([kind : {"begin", "retreat"},
          source : [context : 0..1, registration : 0..1, delivery : 0..2]])
    /\ s.gesture \in {"primed", "rearmed", "confirmed", "blocked"}
    /\ \A b \in {s.badSource, s.badBegin, s.staleDropped} : b \in BOOLEAN

NativeRetreat ==
    /\ s.pc = 0
    /\ LET released == s.delivery + 1
           context == IF PreserveObservation THEN 0 ELSE s.context
           delivery == IF BindReleasedDelivery THEN released ELSE 0
       IN s' = [s EXCEPT !.pc = 1, !.delivery = released,
            !.queue = <<Message("begin", Source(0, 0, 0)),
                         Message("retreat", Source(context, 0, delivery))>>]
InvalidateGeometry ==
    /\ s.pc < 3 /\ s.context = 0
    /\ s' = [s EXCEPT !.context = 1]
ReplaceRegistration ==
    /\ s.pc < 3 /\ s.registration = 0
    /\ s' = [s EXCEPT !.registration = 1]
SupersedingRelease ==
    /\ s.pc = 1 /\ s.delivery = 1
    /\ s' = [s EXCEPT !.delivery = 2]
Consume ==
    /\ s.pc = 1 /\ s.queue # <<>>
    /\ LET m == Head(s.queue)
           accepted == /\ m.source.context = s.context
                       /\ m.source.registration = s.registration
                       /\ m.source.delivery = s.delivery
       IN s' = [s EXCEPT
            !.queue = Tail(@), !.pc = IF Len(s.queue) = 1 THEN 2 ELSE @,
            !.gesture = IF accepted /\ m.kind = "retreat" THEN "rearmed" ELSE @,
            !.badBegin = @ \/ (accepted /\ m.kind = "begin"),
            !.badSource = @ \/ (accepted /\ (s.context # 0 \/ s.registration # 0)),
            !.staleDropped = @ \/ (~accepted /\ m.kind = "retreat")]
ProcessSecondContact ==
    /\ s.pc = 2
    /\ s' = [s EXCEPT !.pc = 3,
          !.gesture = IF s.gesture = "rearmed" /\ s.context = 0 /\ s.registration = 0
                      THEN "confirmed" ELSE "blocked"]
Next == NativeRetreat \/ InvalidateGeometry \/ ReplaceRegistration
        \/ SupersedingRelease \/ Consume \/ ProcessSecondContact
        \/ (s.pc = 3 /\ UNCHANGED s)
Spec == Init /\ [][Next]_vars
        /\ WF_vars(NativeRetreat) /\ WF_vars(Consume)
        /\ WF_vars(ProcessSecondContact)
NoReleasedBeginAccepted == ~s.badBegin
NoObsoleteObservationAccepted == ~s.badSource
CurrentGestureCompletes ==
    (s.pc = 3 /\ s.context = 0 /\ s.registration = 0 /\ s.delivery = 1)
      => s.gesture = "confirmed"
ProcessingCompletes == <> (s.pc = 3)
NoConfirmedWitness == s.gesture # "confirmed"
=============================================================================
