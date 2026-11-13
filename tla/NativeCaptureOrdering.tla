---- MODULE NativeCaptureOrdering ----
EXTENDS Naturals, Sequences

\* Mac outgoing capture: callback grab vs producer release vs queued Begin.
\* NativeCaptureQueue checks the bounded-data-queue mutex wait separately.
\* SynchronousGrab represents start_capture under the callback state mutex;
\* release takes that mutex and advances delivery_epoch before acknowledging.
\* Remote/emulated return contacts intentionally do not grab; they use the
\* same event provenance fence but are not outgoing-capture ownership here.
CONSTANTS SynchronousGrab, FenceDelivery, MaxContacts, MaxReleases, Capacity
ASSUME /\ SynchronousGrab \in BOOLEAN /\ FenceDelivery \in BOOLEAN
       /\ MaxContacts >= 2 /\ MaxReleases >= 2 /\ Capacity >= 2
None == [kind |-> "none", contact |-> 0, delivery |-> 0]
Message(k, c, d) == [kind |-> k, contact |-> c, delivery |-> d]
VARIABLE s
vars == <<s>>
Init == s = [contacts |-> 0, requests |-> 0, delivery |-> 0,
             native |-> 0, callback |-> None, nativeQueue |-> <<>>,
             dataQueue |-> <<>>, badGrab |-> FALSE, badBegin |-> FALSE,
             success |-> FALSE, failure |-> FALSE, staleDropped |-> FALSE]
TypeOK ==
    /\ s.contacts \in 0..MaxContacts /\ s.requests \in 0..MaxReleases
    /\ s.delivery \in 0..MaxReleases /\ s.native \in 0..MaxContacts
    /\ Len(s.nativeQueue) <= Capacity /\ Len(s.dataQueue) <= Capacity
    /\ s.callback \in [kind : {"none", "begin"}, contact : 0..MaxContacts, delivery : 0..MaxReleases]
    /\ s.nativeQueue \in Seq([kind : {"grab", "release"}, contact : 0..MaxContacts, delivery : 0..MaxReleases])
    /\ s.dataQueue \in Seq([kind : {"begin"}, contact : 1..MaxContacts, delivery : 0..MaxReleases])
    /\ \A b \in {s.badGrab, s.badBegin, s.success, s.failure, s.staleDropped} : b \in BOOLEAN
Contact ==
    /\ s.contacts < MaxContacts /\ s.native = 0 /\ s.callback = None
    /\ SynchronousGrab \/ Len(s.nativeQueue) < Capacity
    /\ LET c == s.contacts + 1
       IN s' = [s EXCEPT !.contacts = c,
           !.native = IF SynchronousGrab THEN c ELSE @,
           !.callback = Message("begin", c, s.delivery),
           !.nativeQueue = IF SynchronousGrab THEN @ ELSE Append(@, Message("grab", c, s.delivery))]
Publish ==
    /\ s.callback # None /\ Len(s.dataQueue) < Capacity
    /\ s' = [s EXCEPT !.dataQueue = Append(@, s.callback), !.callback = None]
RequestRelease ==
    /\ s.requests < MaxReleases /\ Len(s.nativeQueue) < Capacity
    /\ s' = [s EXCEPT !.requests = @ + 1,
           !.nativeQueue = Append(@, Message("release", 0, s.delivery))]
NativeStep ==
    /\ s.nativeQueue # <<>>
    /\ LET m == Head(s.nativeQueue)
       IN IF m.kind = "grab" THEN
            s' = [s EXCEPT !.nativeQueue = Tail(@), !.native = m.contact,
                 !.badGrab = s.badGrab \/ m.delivery # s.delivery]
          ELSE \E ok \in BOOLEAN :
            s' = [s EXCEPT !.nativeQueue = Tail(@), !.delivery = @ + 1,
                 !.native = IF ok THEN 0 ELSE @,
                 !.success = s.success \/ ok, !.failure = s.failure \/ ~ok]
Consume ==
    /\ s.dataQueue # <<>>
    /\ LET m == Head(s.dataQueue)
           current == m.delivery = s.delivery
           accepted == ~FenceDelivery \/ current
       IN s' = [s EXCEPT !.dataQueue = Tail(@),
          !.badBegin = s.badBegin \/ (accepted /\ ~current),
          !.staleDropped = s.staleDropped \/ (~accepted /\ ~current)]
Settled == s.callback = None /\ s.nativeQueue = <<>> /\ s.dataQueue = <<>>
Next == Contact \/ Publish \/ RequestRelease \/ NativeStep \/ Consume
        \/ (Settled /\ UNCHANGED s)
Spec == Init /\ [][Next]_vars
        /\ WF_vars(Publish) /\ WF_vars(NativeStep) /\ WF_vars(Consume)
NoDelayedGrabAfterRelease == ~s.badGrab
NoStaleBeginAccepted == ~s.badBegin
QueuesEventuallySettle == <>[]Settled
NoStaleDropWitness == ~s.staleDropped
NoErrorWitness == ~s.failure
=============================================================================
