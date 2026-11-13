---- MODULE TransportLifetime ----
EXTENDS Naturals, FiniteSets

\* Source boundary: connect.rs ActiveConnection/Drop, fail_connection,
\* disconnect and receive_loop; listen.rs disconnect, terminate and read_loop.
\* Two connection generations share a logical peer/address. Registry references,
\* worker references, cleanup's retained Arc, transport close, and application
\* connection release are distinct. A close error/hang does NOT imply cleanup.
\* One explicit failure/shutdown request plus one racing replacement is bounded.
\* Incoming same-address accepts can coexist in the Vec after listener/port
\* replacement; one listener's internal UDP map reuses the same virtual conn.
\* disconnect snapshots all matching generations.
\* Outgoing registry replacement cancels the removed generation in current code.
\* Incoming termination holds its registry mutex while awaiting serial closes.
\* Fixed incoming ownership/bounded close is PROPOSED, not implemented.
\* Unmodeled: dependency-internal DTLS tasks, kernel failure after last Arc drop,
\* handshake cancellation before registry insertion, and simultaneous cleanup
\* callers. Those require additional correspondence evidence, not assumption of
\* this model's success. logical_open counts application connection objects,
\* NOT kernel file descriptors. Incoming UdpConn objects share one listener UDP
\* socket, and the dependency's listener map also owns those virtual connections.
\* Outgoing DTLS reader/writer tasks own socket Arcs independently of this model.
\* TransportLifetimeHandshake checks those pre-insertion/dependency/socket axes;
\* TransportLifetimeConcurrent checks overlapping outgoing cleanup callers.
\* TransportLifetimeListener checks shared sockets across listener replacement.
\* DropConnectionOwner abstracts actual outgoing Drop, but explicit incoming
\* terminate(). LanMouseListener has no Drop implementation that aborts its task.

CONSTANTS DIRECTION, OWN_TASKS, REMOVE_BEFORE_CLOSE, BOUNDED_CLOSE,
          DROP_HOLDS_LOCK, FENCE_IDENTITY
ASSUME /\ DIRECTION \in {"outgoing", "incoming"}
       /\ OWN_TASKS \in BOOLEAN
       /\ REMOVE_BEFORE_CLOSE \in BOOLEAN
       /\ BOUNDED_CLOSE \in BOOLEAN
       /\ DROP_HOLDS_LOCK \in BOOLEAN
       /\ FENCE_IDENTITY \in BOOLEAN

Ids == {1, 2}
WorkerStates == {"absent", "running", "remove_registry", "gone"}
JobStates == {"none", "start", "remove", "close", "waiting", "done"}

VARIABLES allocated, registry, workers, canceled, retired, transport_closed,
          logical_open, job, job_id, remaining, job_origin, close_result,
          owner_dropped, registry_locked, stale_delete
vars == <<allocated, registry, workers, canceled, retired, transport_closed,
          logical_open, job, job_id, remaining, job_origin, close_result,
          owner_dropped, registry_locked, stale_delete>>

TypeOK ==
    /\ allocated \in SUBSET Ids
    /\ registry \in SUBSET allocated
    /\ workers \in [Ids -> WorkerStates]
    /\ canceled \in SUBSET allocated
    /\ retired \in SUBSET allocated
    /\ transport_closed \in SUBSET allocated
    /\ logical_open \in SUBSET allocated
    /\ job \in JobStates
    /\ job_id \in {0, 1, 2}
    /\ remaining \in SUBSET allocated
    /\ job_origin \in {"external", "worker", "drop"}
    /\ close_result \in {"none", "ok", "error", "hang", "timeout", "canceled"}
    /\ owner_dropped \in BOOLEAN
    /\ registry_locked \in BOOLEAN
    /\ stale_delete \in BOOLEAN

Init ==
    /\ allocated = {1}
    /\ registry = {1}
    /\ workers = [id \in Ids |-> IF id = 1 THEN "running" ELSE "absent"]
    /\ canceled = {}
    /\ retired = {}
    /\ transport_closed = {}
    /\ logical_open = {1}
    /\ job = "none"
    /\ job_id = 0
    /\ remaining = {}
    /\ job_origin = "external"
    /\ close_result = "none"
    /\ owner_dropped = FALSE
    /\ registry_locked = FALSE
    /\ stale_delete = FALSE

ReplaceConnection ==
    /\ 2 \notin allocated
    /\ ~owner_dropped
    /\ ~registry_locked
    /\ allocated' = allocated \cup {2}
    /\ registry' = IF DIRECTION = "outgoing" THEN {2} ELSE registry \cup {2}
    /\ workers' = [workers EXCEPT ![2] = "running"]
    /\ logical_open' = logical_open \cup {2}
    /\ canceled' = IF DIRECTION = "outgoing" /\ OWN_TASKS
                    THEN canceled \cup registry ELSE canceled
    /\ retired' = IF DIRECTION = "outgoing" THEN retired \cup registry ELSE retired
    /\ UNCHANGED <<transport_closed, job, job_id, remaining, job_origin,
                    close_result, owner_dropped, registry_locked, stale_delete>>

RequestFailure(id, origin) ==
    /\ job = "none"
    /\ id \in allocated /\ id \in logical_open
    /\ ~registry_locked
    /\ origin \in {"external", "worker"}
    /\ (origin = "worker" => DIRECTION = "outgoing" /\ workers[id] = "running")
    /\ remaining' = IF DIRECTION = "incoming" THEN registry ELSE {id}
    /\ retired' = retired \cup remaining'
    /\ job' = IF remaining' = {} THEN "done" ELSE "start"
    /\ job_id' = id
    /\ job_origin' = origin
    /\ UNCHANGED <<allocated, registry, workers, canceled, transport_closed,
                    logical_open, close_result, owner_dropped,
                    registry_locked, stale_delete>>

DropConnectionOwner ==
    /\ job = "none"
    /\ ~registry_locked
    /\ owner_dropped' = TRUE
    /\ retired' = allocated
    /\ job_origin' = "drop"
    /\ IF DIRECTION = "outgoing" THEN
         /\ canceled' = IF OWN_TASKS THEN allocated ELSE canceled
         /\ registry' = {}
         /\ remaining' = {}
         /\ job' = "done"
         /\ registry_locked' = FALSE
       ELSE
         /\ canceled' = canceled
         /\ registry' = registry
         /\ remaining' = registry
         /\ job' = IF registry = {} THEN "done" ELSE "start"
         /\ registry_locked' = (DROP_HOLDS_LOCK /\ registry # {})
    /\ UNCHANGED <<allocated, workers, transport_closed, logical_open, job_id,
                    close_result, stale_delete>>

StartTarget ==
    /\ job = "start"
    /\ remaining # {}
    /\ job_id' = IF 1 \in remaining THEN 1 ELSE 2
    /\ job' = "remove"
    /\ close_result' = "none"
    /\ UNCHANGED <<allocated, registry, workers, canceled, retired,
                    transport_closed, logical_open, remaining, job_origin,
                    owner_dropped, registry_locked, stale_delete>>

RemoveRegistryBeforeClose ==
    /\ job = "remove"
    /\ LET removed == IF ~REMOVE_BEFORE_CLOSE THEN {}
                       ELSE IF DIRECTION = "outgoing" /\ ~FENCE_IDENTITY
                         THEN registry
                       ELSE registry \cap {job_id}
       IN
       /\ registry' = registry \ removed
       /\ canceled' = IF OWN_TASKS THEN canceled \cup removed ELSE canceled
       /\ stale_delete' = (stale_delete \/
            (DIRECTION = "outgoing" /\ job_id = 1 /\ 2 \in removed))
    /\ job' = "close"
    /\ UNCHANGED <<allocated, workers, retired, transport_closed, logical_open,
                    job_id, remaining, job_origin, close_result,
                    owner_dropped, registry_locked>>

CallClose ==
    /\ job = "close"
    /\ job' = "waiting"
    /\ close_result' \in {"ok", "error", "hang"}
    /\ UNCHANGED <<allocated, registry, workers, canceled, retired,
                    transport_closed, logical_open, job_id, remaining, job_origin,
                    owner_dropped, registry_locked, stale_delete>>

CompleteTarget ==
    /\ job = "waiting"
    /\ close_result \in {"ok", "error"}
    /\ transport_closed' = IF close_result = "ok"
                              THEN transport_closed \cup {job_id}
                              ELSE transport_closed
    /\ remaining' = remaining \ {job_id}
    /\ job' = IF remaining' = {} THEN "done" ELSE "start"
    /\ registry_locked' = IF remaining' = {} THEN FALSE ELSE registry_locked
    /\ UNCHANGED <<allocated, registry, workers, canceled, retired, logical_open,
                    job_id, job_origin, close_result, owner_dropped, stale_delete>>

CloseDeadlineExpires ==
    /\ BOUNDED_CLOSE
    /\ job = "waiting" /\ close_result = "hang"
    /\ close_result' = "timeout"
    /\ remaining' = remaining \ {job_id}
    /\ job' = IF remaining' = {} THEN "done" ELSE "start"
    /\ registry_locked' = IF remaining' = {} THEN FALSE ELSE registry_locked
    /\ UNCHANGED <<allocated, registry, workers, canceled, retired,
                    transport_closed, logical_open, job_id, job_origin,
                    owner_dropped, stale_delete>>

CancelWorker(id) ==
    /\ id \in canceled
    /\ workers[id] \in {"running", "remove_registry"}
    /\ workers' = [workers EXCEPT ![id] = "gone"]
    /\ IF job_origin = "worker" /\ job_id = id
           /\ job \in {"start", "remove", "close", "waiting"} THEN
         /\ job' = "done"
         /\ remaining' = {}
         /\ close_result' = "canceled"
       ELSE
         /\ UNCHANGED <<job, remaining, close_result>>
    /\ UNCHANGED <<allocated, registry, canceled, retired, transport_closed,
                    logical_open, job_id, job_origin, owner_dropped,
                    registry_locked, stale_delete>>

\* Network/peer action is optional, and is deliberately not fair: a broken
\* peer must not be assumed to unblock our receive task after local close fails.
PeerCloses(id) ==
    /\ id \in logical_open /\ id \notin transport_closed
    /\ transport_closed' = transport_closed \cup {id}
    /\ UNCHANGED <<allocated, registry, workers, canceled, retired, logical_open,
                    job, job_id, remaining, job_origin, close_result,
                    owner_dropped, registry_locked, stale_delete>>

ReceiverObservesClosure(id) ==
    /\ id \in transport_closed
    /\ workers[id] = "running"
    /\ workers' = [workers EXCEPT ![id] = "remove_registry"]
    /\ UNCHANGED <<allocated, registry, canceled, retired, transport_closed,
                    logical_open, job, job_id, remaining, job_origin, close_result,
                    owner_dropped, registry_locked, stale_delete>>

ReceiverFinishes(id) ==
    /\ workers[id] = "remove_registry"
    /\ ~registry_locked
    /\ workers' = [workers EXCEPT ![id] = "gone"]
    /\ registry' = registry \ {id}
    /\ UNCHANGED <<allocated, canceled, retired, transport_closed, logical_open,
                    job, job_id, remaining, job_origin, close_result,
                    owner_dropped, registry_locked, stale_delete>>

CleanupHolds(id) ==
    id \in remaining /\ job \notin {"none", "done"}

DropLastApplicationReference(id) ==
    /\ id \in logical_open
    /\ id \notin registry
    /\ workers[id] = "gone"
    /\ ~CleanupHolds(id)
    /\ logical_open' = logical_open \ {id}
    /\ UNCHANGED <<allocated, registry, workers, canceled, retired,
                    transport_closed, job, job_id, remaining, job_origin,
                    close_result, owner_dropped, registry_locked, stale_delete>>

\* A finished bounded experiment may stop; this cannot mask an unreclaimed
\* retired connection because every liveness obligation is still checked.
Settled == job = "done" /\ UNCHANGED vars

Next == ReplaceConnection
        \/ (\E id \in Ids, origin \in {"external", "worker"} : RequestFailure(id, origin))
        \/ DropConnectionOwner \/ StartTarget \/ RemoveRegistryBeforeClose
        \/ CallClose \/ CompleteTarget \/ CloseDeadlineExpires
        \/ (\E id \in Ids : CancelWorker(id) \/ PeerCloses(id)
              \/ ReceiverObservesClosure(id) \/ ReceiverFinishes(id)
              \/ DropLastApplicationReference(id))
        \/ Settled

SafetySpec == Init /\ [][Next]_vars
Spec == SafetySpec
        /\ WF_vars(StartTarget)
        /\ WF_vars(RemoveRegistryBeforeClose)
        /\ WF_vars(CallClose)
        /\ WF_vars(CompleteTarget)
        /\ WF_vars(CloseDeadlineExpires)
        /\ \A id \in Ids :
             /\ WF_vars(CancelWorker(id))
             /\ WF_vars(ReceiverObservesClosure(id))
             /\ WF_vars(ReceiverFinishes(id))
             /\ WF_vars(DropLastApplicationReference(id))

NoStaleCleanupDeletesReplacement == ~stale_delete
LogicalReleaseRequiresNoApplicationRefs ==
    \A id \in allocated \ logical_open :
      /\ id \notin registry
      /\ workers[id] = "gone"
      /\ ~CleanupHolds(id)
RemovedOwnedWorkersAreCanceled ==
    OWN_TASKS => \A id \in retired \ registry :
      workers[id] = "running" => id \in canceled

RetiredEventuallyReleased == \A id \in Ids : (id \in retired) ~> (id \notin logical_open)
CleanupEventuallyReturns == (job \notin {"none", "done"}) ~> (job = "done")
CloseErrorEventuallyReleased ==
    (close_result = "error" /\ job = "done") ~> (retired \cap logical_open = {})

NoCloseErrorWitness == close_result # "error"
NoCloseHangWitness == close_result # "hang"
NoRacingReplacementWitness == ~(job_id = 1 /\ 2 \in registry /\ job = "remove")
NoDropWitness == ~owner_dropped
=============================================================================
