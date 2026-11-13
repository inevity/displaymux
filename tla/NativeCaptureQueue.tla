---- MODULE NativeCaptureQueue ----
EXTENDS Naturals, Sequences

\* Focused source model at HEAD 425ef85. An initial native Begin has already
\* grabbed the Mac cursor and entered the bounded position-event queue.
\* macos.rs: callback holds InputCaptureState mutex across blocking_send;
\* CaptureTask handles Begin by awaiting capture.release(); release's producer
\* must acquire that same mutex before completing the oneshot.
\* LOCK_DURING_SEND=FALSE is a PROPOSED scheduling correction, not production:
\* finish callback state mutation and drop its mutex before waiting on send.
\* EARLY_SUCCESS=TRUE is a deliberate incorrect-acknowledgment mutant.
\* Capacity 1/2 are small queue abstractions; Capacity 32 checks the source size.
\* MAX_EVENTS bounds this finite burst, not the duration of callback blocking.
\* OS release may return success or error. Success, bookkeeping release, and
\* actual cursor visibility are distinct. No fairness is imposed on user input.

CONSTANTS CAPACITY, MAX_EVENTS, LOCK_DURING_SEND, EARLY_SUCCESS
ASSUME /\ CAPACITY \in Nat \ {0}
       /\ MAX_EVENTS \in Nat
       /\ MAX_EVENTS >= CAPACITY
       /\ LOCK_DURING_SEND \in BOOLEAN
       /\ EARLY_SUCCESS \in BOOLEAN

VARIABLES queue, mutex, callback, capture, producer, produced,
          native_captured, cursor_hidden, release_result, capture_result, receiver_open

vars == <<queue, mutex, callback, capture, producer, produced,
          native_captured, cursor_hidden, release_result, capture_result, receiver_open>>

TypeOK ==
    /\ queue \in Seq({"Begin", "Input"})
    /\ Len(queue) <= CAPACITY
    /\ mutex \in {"free", "callback", "producer"}
    /\ callback \in {"idle", "send", "blocked"}
    /\ capture \in {"poll_begin", "submit_release", "wait_release", "drop_receiver", "drain", "done"}
    /\ producer \in {"idle", "need_lock", "apply", "done"}
    /\ produced \in 0..MAX_EVENTS
    /\ native_captured \in BOOLEAN
    /\ cursor_hidden \in BOOLEAN
    /\ release_result \in {"none", "ok", "error"}
    /\ capture_result \in {"none", "ok", "error"}
    /\ receiver_open \in BOOLEAN

Init ==
    /\ queue = <<"Begin">>
    /\ mutex = "free"
    /\ callback = "idle"
    /\ capture = "poll_begin"
    /\ producer = "idle"
    /\ produced = 0
    /\ native_captured = TRUE
    /\ cursor_hidden = TRUE
    /\ release_result = "none"
    /\ capture_result = "none"
    /\ receiver_open = TRUE

CallbackAcquiresState ==
    /\ callback = "idle"
    /\ mutex = "free"
    /\ native_captured
    /\ produced < MAX_EVENTS
    /\ callback' = "send"
    /\ produced' = produced + 1
    /\ mutex' = IF LOCK_DURING_SEND THEN "callback" ELSE "free"
    /\ UNCHANGED <<queue, capture, producer, native_captured, cursor_hidden,
                    release_result, capture_result, receiver_open>>

CallbackSends ==
    /\ callback \in {"send", "blocked"}
    /\ receiver_open
    /\ Len(queue) < CAPACITY
    /\ queue' = Append(queue, "Input")
    /\ callback' = "idle"
    /\ mutex' = IF LOCK_DURING_SEND THEN "free" ELSE mutex
    /\ UNCHANGED <<capture, producer, produced, native_captured, cursor_hidden,
                    release_result, capture_result, receiver_open>>

CallbackBlocks ==
    /\ callback = "send"
    /\ receiver_open
    /\ Len(queue) = CAPACITY
    /\ callback' = "blocked"
    /\ UNCHANGED <<queue, mutex, capture, producer, produced, native_captured,
                    cursor_hidden, release_result, capture_result, receiver_open>>

ConsumeBegin ==
    /\ capture = "poll_begin"
    /\ Len(queue) > 0
    /\ Head(queue) = "Begin"
    /\ queue' = Tail(queue)
    /\ capture' = "submit_release"
    /\ UNCHANGED <<mutex, callback, producer, produced, native_captured,
                    cursor_hidden, release_result, capture_result, receiver_open>>

RequestRelease ==
    /\ capture = "submit_release"
    /\ producer = "idle"
    /\ capture' = "wait_release"
    /\ producer' = "need_lock"
    /\ UNCHANGED <<queue, mutex, callback, produced, native_captured,
                    cursor_hidden, release_result, capture_result, receiver_open>>

ProducerAcquiresState ==
    /\ producer = "need_lock"
    /\ mutex = "free"
    /\ producer' = "apply"
    /\ mutex' = "producer"
    /\ UNCHANGED <<queue, callback, capture, produced, native_captured,
                    cursor_hidden, release_result, capture_result, receiver_open>>

ProducerCompletesRelease ==
    /\ producer = "apply"
    /\ mutex = "producer"
    /\ \E result \in {"ok", "error"} :
         /\ release_result' = result
         /\ cursor_hidden' = IF result = "ok" THEN FALSE ELSE cursor_hidden
    /\ native_captured' = FALSE
    /\ mutex' = "free"
    /\ producer' = "done"
    /\ UNCHANGED <<queue, callback, capture, produced, capture_result, receiver_open>>

ReceiveReleaseResult ==
    /\ capture = "wait_release"
    /\ release_result # "none"
    /\ capture_result' = release_result
    /\ capture' = IF release_result = "ok" THEN "drain" ELSE "drop_receiver"
    /\ UNCHANGED <<queue, mutex, callback, producer, produced, native_captured,
                    cursor_hidden, release_result, receiver_open>>

\* A release error exits the capture session and drops the bounded receiver.
\* Closing it wakes a callback blocked in send; run_loop.stop alone is not
\* modeled as interrupting a callback already executing on the tap thread.
DropReceiverOnError ==
    /\ capture = "drop_receiver"
    /\ receiver_open' = FALSE
    /\ queue' = <<>>
    /\ capture' = "drain"
    /\ UNCHANGED <<mutex, callback, producer, produced, native_captured,
                    cursor_hidden, release_result, capture_result>>

CallbackSeesClosedReceiver ==
    /\ callback \in {"send", "blocked"}
    /\ ~receiver_open
    /\ callback' = "idle"
    /\ mutex' = IF LOCK_DURING_SEND THEN "free" ELSE mutex
    /\ UNCHANGED <<queue, capture, producer, produced, native_captured,
                    cursor_hidden, release_result, capture_result, receiver_open>>

PrematureSuccessMutant ==
    /\ EARLY_SUCCESS
    /\ capture = "wait_release"
    /\ release_result = "none"
    /\ capture_result' = "ok"
    /\ capture' = "drain"
    /\ UNCHANGED <<queue, mutex, callback, producer, produced, native_captured,
                    cursor_hidden, release_result, receiver_open>>

DrainQueuedEvent ==
    /\ capture = "drain"
    /\ Len(queue) > 0
    /\ queue' = Tail(queue)
    /\ UNCHANGED <<mutex, callback, capture, producer, produced,
                    native_captured, cursor_hidden, release_result, capture_result, receiver_open>>

Finish ==
    /\ capture = "drain"
    /\ queue = <<>>
    /\ callback = "idle"
    /\ producer = "done"
    /\ capture' = "done"
    /\ UNCHANGED <<queue, mutex, callback, producer, produced, native_captured,
                    cursor_hidden, release_result, capture_result, receiver_open>>

\* Intentional terminal self-loop only after release and queue settlement.
Terminal == capture = "done" /\ UNCHANGED vars

Next == CallbackAcquiresState \/ CallbackSends \/ CallbackBlocks
        \/ ConsumeBegin \/ RequestRelease \/ ProducerAcquiresState
        \/ ProducerCompletesRelease \/ ReceiveReleaseResult
        \/ DropReceiverOnError \/ CallbackSeesClosedReceiver
        \/ PrematureSuccessMutant \/ DrainQueuedEvent \/ Finish \/ Terminal

SafetySpec == Init /\ [][Next]_vars
\* Fairness covers scheduled internal work, not generation of native input.
Spec == SafetySpec
        /\ WF_vars(CallbackSends)
        /\ WF_vars(CallbackBlocks)
        /\ WF_vars(ConsumeBegin)
        /\ WF_vars(RequestRelease)
        /\ WF_vars(ProducerAcquiresState)
        /\ WF_vars(ProducerCompletesRelease)
        /\ WF_vars(ReceiveReleaseResult)
        /\ WF_vars(DropReceiverOnError)
        /\ WF_vars(CallbackSeesClosedReceiver)
        /\ WF_vars(DrainQueuedEvent)
        /\ WF_vars(Finish)

NoReleaseWaitCycle ==
    ~(callback = "blocked" /\ mutex = "callback"
      /\ Len(queue) = CAPACITY /\ capture = "wait_release"
      /\ producer = "need_lock")

SuccessMeansNativeReleaseCompleted ==
    capture_result = "ok" =>
      /\ release_result = "ok"
      /\ ~native_captured
      /\ ~cursor_hidden

MutexOwnershipConsistent ==
    /\ (mutex = "callback" => callback \in {"send", "blocked"})
    /\ (mutex = "producer" => producer = "apply")

ReleaseEventuallyReports ==
    (capture = "wait_release") ~> (capture_result # "none")
QueueEventuallySettles == <> (capture = "done")

\* Deliberately false witness invariants: failure is expected and proves reachability.
NoReleaseErrorWitness == release_result # "error"
NoFullQueueWitness == ~(Len(queue) = CAPACITY /\ capture = "wait_release")
=============================================================================
