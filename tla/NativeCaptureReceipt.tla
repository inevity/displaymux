---- MODULE NativeCaptureReceipt ----
EXTENDS Naturals, Sequences

\* Source contract: protocol.rs::NativeCaptureReleased and
\* switch.rs::confirm_local_capture. The worker reads the controller fence,
\* clears the capture permit, awaits native release, then posts that fence.
\* Prepare and reconciliation share Service.switch_task; cancelling preparation
\* revokes its permit before release. Native command ordering is the separate
\* NativeCaptureOrdering contract. TV observation never reads native ownership.
CONSTANTS FenceReceipts, MaxGenerations, MaxSessions, Capacity
ASSUME /\ FenceReceipts \in BOOLEAN /\ MaxGenerations >= 2
       /\ MaxSessions >= 2 /\ Capacity >= 2

None == <<0, 0>>
Fences == (1..MaxSessions) \X (0..MaxGenerations)
VARIABLE s
vars == <<s>>
Fence == <<s.session, s.generation>>
Remove(q, i) == SubSeq(q, 1, i - 1) \o SubSeq(q, i + 1, Len(q))
Initial == [session |-> 1, generation |-> 0, phase |-> "fallback",
            confirmed |-> FALSE, native |-> None, permit |-> None,
            preparing |-> FALSE, worker |-> "idle", readFence |-> None,
            packets |-> <<>>, badStale |-> FALSE, released |-> FALSE,
            failed |-> FALSE, sawPending |-> FALSE, sawGrant |-> FALSE]
Init == s = Initial
TypeOK ==
    /\ s.session \in 1..MaxSessions /\ s.generation \in 0..MaxGenerations
    /\ s.phase \in {"idle", "prepare", "grant", "active", "fallback", "input_pending"}
    /\ s.native \in Fences \cup {None} /\ s.permit \in Fences \cup {None}
    /\ s.readFence \in Fences \cup {None}
    /\ s.worker \in {"idle", "release", "post"}
    /\ s.packets \in Seq(Fences) /\ Len(s.packets) <= Capacity
    /\ \A b \in {s.confirmed, s.preparing, s.badStale, s.released,
                  s.failed, s.sawPending, s.sawGrant} : b \in BOOLEAN

Prepare ==
    /\ s.phase = "idle" /\ s.worker = "idle" /\ s.permit = None
    /\ s.generation < MaxGenerations
    /\ s' = [s EXCEPT !.generation = @ + 1, !.phase = "prepare", !.preparing = TRUE]
Grant ==
    /\ s.phase = "prepare" /\ s.preparing /\ s.worker = "idle"
    /\ s' = [s EXCEPT !.phase = "grant", !.confirmed = FALSE,
                      !.permit = Fence, !.preparing = FALSE, !.sawGrant = TRUE]
Grab ==
    /\ s.permit # None /\ s.native = None
    /\ s' = [s EXCEPT !.native = s.permit, !.permit = None,
                      !.phase = IF s.phase = "grant" THEN "active" ELSE @]
Fallback ==
    /\ s.phase \in {"prepare", "grant", "active"}
    /\ s' = [s EXCEPT !.phase = "fallback", !.preparing = FALSE, !.permit = None]
ObserveTV ==
    /\ s.phase = "fallback"
    /\ s' = [s EXCEPT !.phase = IF s.confirmed THEN "idle" ELSE "input_pending",
                      !.sawPending = s.sawPending \/ ~s.confirmed]

\* GET precedes release. A controller restart or another transaction can occur
\* before POST; only matching session AND generation are a valid receipt.
ReadFence ==
    /\ s.worker = "idle"
    /\ s.phase \in {"idle", "fallback", "input_pending"}
    /\ s' = [s EXCEPT !.readFence = Fence, !.worker = "release",
                      !.permit = None, !.preparing = FALSE]
ReleaseSuccess ==
    /\ s.worker = "release"
    /\ s' = [s EXCEPT !.native = None, !.worker = "post", !.released = TRUE]
ReleaseFailure ==
    /\ s.worker = "release"
    /\ s' = [s EXCEPT !.worker = "idle", !.failed = TRUE]
PostReceipt ==
    /\ s.worker = "post" /\ Len(s.packets) < Capacity
    /\ s' = [s EXCEPT !.worker = "idle", !.packets = Append(@, s.readFence)]
CancelWorker ==
    /\ s.worker # "idle"
    /\ s' = [s EXCEPT !.worker = "idle"]
Deliver(i) ==
    /\ i \in 1..Len(s.packets)
    /\ LET matching == s.packets[i] = Fence
           accept == ~FenceReceipts \/ matching
       IN s' = [s EXCEPT !.packets = Remove(@, i),
            !.confirmed = IF accept THEN TRUE ELSE @,
            !.phase = IF ~accept THEN @ ELSE
                         IF @ = "input_pending" THEN "idle"
                         ELSE IF @ \in {"prepare", "grant", "active"} THEN "fallback" ELSE @,
            !.badStale = s.badStale \/ (accept /\ ~matching)]
Drop(i) == /\ i \in 1..Len(s.packets)
           /\ s' = [s EXCEPT !.packets = Remove(@, i)]
Duplicate(i) == /\ i \in 1..Len(s.packets) /\ Len(s.packets) < Capacity
                /\ s' = [s EXCEPT !.packets = Append(@, s.packets[i])]
Restart ==
    /\ s.session < MaxSessions
    /\ s' = [s EXCEPT !.session = @ + 1, !.generation = 0,
           !.phase = "fallback", !.confirmed = FALSE, !.preparing = FALSE]
Next == Prepare \/ Grant \/ Grab \/ Fallback \/ ObserveTV \/ ReadFence
        \/ ReleaseSuccess \/ ReleaseFailure \/ PostReceipt \/ CancelWorker \/ Restart
        \/ (\E i \in 1..Len(s.packets) : Deliver(i) \/ Drop(i) \/ Duplicate(i))
        \/ UNCHANGED s
Spec == Init /\ [][Next]_vars
IdleRequiresNativeLocal == s.phase = "idle" => s.native = None
ConfirmationRequiresNativeLocal == s.confirmed => s.native = None
StaleReceiptCannotRevokeCurrent == ~s.badStale
NoGrantWitness == ~s.sawGrant
NoPendingWitness == ~s.sawPending
NoFailureThenReleaseWitness == ~(s.failed /\ s.released /\ s.confirmed)
NoRestartWithOldReceiptWitness == ~(s.session = 2 /\ \E i \in 1..Len(s.packets) : s.packets[i][1] = 1)

\* Quiescent recovery: no new requests/restarts/cancellation or packet loss.
\* Native completion and returning HTTP work are assumed available here.
RecoveryInit == s = [Initial EXCEPT !.generation = 1, !.native = <<1, 1>>]
RecoveryNext == ObserveTV \/ ReadFence \/ ReleaseSuccess \/ PostReceipt
                \/ (\E i \in 1..Len(s.packets) : Deliver(i)) \/ UNCHANGED s
RecoverySpec == RecoveryInit /\ [][RecoveryNext]_vars
    /\ WF_vars(ObserveTV) /\ WF_vars(ReadFence) /\ WF_vars(ReleaseSuccess)
    /\ WF_vars(PostReceipt) /\ WF_vars(\E i \in 1..Len(s.packets) : Deliver(i))
RecoveryCompletes == <> (s.phase = "idle" /\ s.native = None /\ s.confirmed)
=============================================================================
