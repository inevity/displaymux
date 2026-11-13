---- MODULE TransportLifetimeConcurrent ----
EXTENDS Naturals, FiniteSets

\* Outgoing application ownership with three overlapping cleanup calls, two
\* generations at one address, root Drop, and cancellation of self-cleanup.
\* connect.rs:573-630: compare identity + remove under one mutex; after removal
\* cancellation can drop a worker's fail_connection future at every later await.
\* Concurrent callers independently retain Arc<DTLSConn> through close, even if
\* a stale caller does not own the registry entry. Removing a registry owner
\* cancels both background tasks. Root Drop cancels child tasks asynchronously.
\* webrtc-dtls conn/mod.rs:495-514: closed CAS happens before notify await; only
\* the first caller notifies/wakes reader. A later close returns Ok immediately
\* even when the first close errored or is still blocked. modeled wake records
\* that distinction; successful later close MUST NOT invent reader wakeup.
\* Incoming disconnect/terminate calls are serialized by emulation.rs:291-487;
\* arbitrary concurrent incoming cleanups would not be faithful to that caller.
\* One external caller and separate ping/receive callers target either generation.
\* worker_refs distinguishes both background task Arcs: cancellation's
\* eventual drop is split from registry removal and root Drop. No kernel-FD
\* property: TransportLifetimeHandshake separately models dependency socket refs.
\* Native mapping: stale_failure_preserves_replacement_connection_and_heartbeat,
\* transport_failure_clears_reconnect_gate_before_receive_loop_exit, and the real
\* failed_dtls_close_releases_receive_task_and_socket exercise selected paths.

CONSTANTS FENCE_IDENTITY, OWN_TASKS, BOUNDED_CLOSE
ASSUME /\ FENCE_IDENTITY \in BOOLEAN /\ OWN_TASKS \in BOOLEAN
       /\ BOUNDED_CLOSE \in BOOLEAN
Ids == {1, 2}
WorkerCallers == {2, 3}
Callers == {1} \cup WorkerCallers
Phases == {"idle", "remove", "cas", "notify", "done", "canceled"}

VARIABLES registry, allocated, worker_refs, canceled, app_open, retired,
          phase, target, closed, reader_woken, result, root_dropped,
          stale_delete, false_wakeup, overlap_seen, repeat_success
vars == <<registry, allocated, worker_refs, canceled, app_open, retired,
          phase, target, closed, reader_woken, result, root_dropped,
          stale_delete, false_wakeup, overlap_seen, repeat_success>>

TypeOK ==
    /\ registry \in {0, 1, 2} /\ allocated \in SUBSET Ids
    /\ worker_refs \in SUBSET (allocated \X WorkerCallers)
    /\ canceled \in SUBSET allocated
    /\ app_open \in SUBSET allocated /\ retired \in SUBSET allocated
    /\ phase \in [Callers -> Phases] /\ target \in [Callers -> {0, 1, 2}]
    /\ closed \in SUBSET allocated /\ reader_woken \in SUBSET allocated
    /\ result \in [Callers -> {"none", "ok", "error", "hang", "timeout", "repeat_ok"}]
    /\ root_dropped \in BOOLEAN /\ stale_delete \in BOOLEAN
    /\ false_wakeup \in BOOLEAN /\ overlap_seen \in BOOLEAN
    /\ repeat_success \in BOOLEAN

Init ==
    /\ registry = 1 /\ allocated = {1} /\ worker_refs = {1} \X WorkerCallers
    /\ canceled = {} /\ app_open = {1} /\ retired = {}
    /\ phase = [caller \in Callers |-> "idle"]
    /\ target = [caller \in Callers |-> 0]
    /\ closed = {} /\ reader_woken = {}
    /\ result = [caller \in Callers |-> "none"]
    /\ root_dropped = FALSE /\ stale_delete = FALSE /\ false_wakeup = FALSE
    /\ overlap_seen = FALSE /\ repeat_success = FALSE

Active(caller) == phase[caller] \in {"remove", "cas", "notify"}
CallerHolds(id) == \E caller \in Callers : Active(caller) /\ target[caller] = id
WorkerHolds(id) == \E worker \in WorkerCallers : <<id, worker>> \in worker_refs

StartCleanup(caller, id) ==
    /\ phase[caller] = "idle" /\ id \in app_open
    /\ (caller = 1 => ~root_dropped)
    /\ (caller = 1 => registry = id)
    /\ (caller \in WorkerCallers =>
         <<id, caller>> \in worker_refs /\ id \notin canceled)
    /\ phase' = [phase EXCEPT ![caller] = "remove"]
    /\ target' = [target EXCEPT ![caller] = id]
    /\ retired' = retired \cup {id}
    /\ overlap_seen' = (overlap_seen \/ (\E other \in Callers \ {caller} : Active(other)))
    /\ UNCHANGED <<registry, allocated, worker_refs, canceled, app_open, closed,
         reader_woken, result, root_dropped, stale_delete, false_wakeup, repeat_success>>

ReplaceConnection ==
    /\ 2 \notin allocated /\ ~root_dropped
    /\ registry' = 2 /\ allocated' = allocated \cup {2}
    /\ worker_refs' = worker_refs \cup ({2} \X WorkerCallers)
    /\ app_open' = app_open \cup {2}
    /\ canceled' = IF OWN_TASKS /\ registry # 0 THEN canceled \cup {registry} ELSE canceled
    /\ retired' = IF registry # 0 THEN retired \cup {registry} ELSE retired
    /\ UNCHANGED <<phase, target, closed, reader_woken, result, root_dropped,
         stale_delete, false_wakeup, overlap_seen, repeat_success>>

RemoveExpected(caller) ==
    /\ phase[caller] = "remove"
    /\ LET removes == registry # 0 /\ (~FENCE_IDENTITY \/ registry = target[caller])
       IN /\ registry' = IF removes THEN 0 ELSE registry
          /\ canceled' = IF OWN_TASKS /\ removes THEN canceled \cup {registry} ELSE canceled
          /\ stale_delete' = (stale_delete \/ (removes /\ registry # target[caller]))
    /\ phase' = [phase EXCEPT ![caller] = "cas"]
    /\ UNCHANGED <<allocated, worker_refs, app_open, retired, target, closed,
         reader_woken, result, root_dropped, false_wakeup, overlap_seen, repeat_success>>

CloseCompareExchange(caller) ==
    /\ phase[caller] = "cas"
    /\ IF target[caller] \in closed THEN
         /\ phase' = [phase EXCEPT ![caller] = "done"]
         /\ result' = [result EXCEPT ![caller] = "repeat_ok"]
         /\ closed' = closed /\ repeat_success' = TRUE
       ELSE
         /\ phase' = [phase EXCEPT ![caller] = "notify"]
         /\ result' \in {[result EXCEPT ![caller] = outcome] : outcome \in {"ok", "error", "hang"}}
         /\ closed' = closed \cup {target[caller]}
         /\ repeat_success' = repeat_success
    /\ UNCHANGED <<registry, allocated, worker_refs, canceled, app_open, retired,
         target, reader_woken, root_dropped, stale_delete, false_wakeup, overlap_seen>>

NotifyReturns(caller) ==
    /\ phase[caller] = "notify" /\ result[caller] \in {"ok", "error"}
    /\ reader_woken' = IF result[caller] = "ok"
         THEN reader_woken \cup {target[caller]} ELSE reader_woken
    /\ phase' = [phase EXCEPT ![caller] = "done"]
    /\ UNCHANGED <<registry, allocated, worker_refs, canceled, app_open, retired,
         target, closed, result, root_dropped, stale_delete, false_wakeup,
         overlap_seen, repeat_success>>

CloseTimesOut(caller) ==
    /\ BOUNDED_CLOSE /\ phase[caller] = "notify" /\ result[caller] = "hang"
    /\ result' = [result EXCEPT ![caller] = "timeout"]
    /\ phase' = [phase EXCEPT ![caller] = "done"]
    /\ UNCHANGED <<registry, allocated, worker_refs, canceled, app_open, retired,
         target, closed, reader_woken, root_dropped, stale_delete, false_wakeup,
         overlap_seen, repeat_success>>

\* Each worker observes cancellation independently at its outer select.
CancelWorker(id, worker) ==
    /\ <<id, worker>> \in worker_refs /\ id \in canceled
    /\ worker_refs' = worker_refs \ {<<id, worker>>}
    /\ phase' = IF Active(worker) /\ target[worker] = id
         THEN [phase EXCEPT ![worker] = "canceled"] ELSE phase
    /\ UNCHANGED <<registry, allocated, canceled, app_open, retired, target,
         closed, reader_woken, result, root_dropped, stale_delete, false_wakeup,
         overlap_seen, repeat_success>>

RootDrop ==
    /\ ~root_dropped /\ ~Active(1) /\ root_dropped' = TRUE
    /\ canceled' = IF OWN_TASKS THEN canceled \cup allocated ELSE canceled
    /\ retired' = allocated
    /\ UNCHANGED <<registry, allocated, worker_refs, app_open, phase, target,
         closed, reader_woken, result, stale_delete, false_wakeup, overlap_seen, repeat_success>>

\* Rc<ConnectionMap> is released only after its root and all child task refs.
DropMap ==
    /\ root_dropped /\ worker_refs = {} /\ registry # 0
    /\ registry' = 0
    /\ UNCHANGED <<allocated, worker_refs, canceled, app_open, retired, phase,
         target, closed, reader_woken, result, root_dropped, stale_delete,
         false_wakeup, overlap_seen, repeat_success>>

DropLastApplicationArc(id) ==
    /\ id \in app_open /\ registry # id /\ ~WorkerHolds(id) /\ ~CallerHolds(id)
    /\ app_open' = app_open \ {id}
    /\ UNCHANGED <<registry, allocated, worker_refs, canceled, retired, phase,
         target, closed, reader_woken, result, root_dropped, stale_delete,
         false_wakeup, overlap_seen, repeat_success>>

Settled == (\A caller \in Callers : ~Active(caller)) /\ UNCHANGED vars
Next == ReplaceConnection \/ RootDrop \/ DropMap \/ Settled
    \/ (\E caller \in Callers, id \in Ids : StartCleanup(caller, id))
    \/ (\E caller \in Callers : RemoveExpected(caller) \/ CloseCompareExchange(caller)
          \/ NotifyReturns(caller) \/ CloseTimesOut(caller))
    \/ (\E id \in Ids : DropLastApplicationArc(id))
    \/ (\E id \in Ids, worker \in WorkerCallers : CancelWorker(id, worker))

SafetySpec == Init /\ [][Next]_vars
Spec == SafetySpec /\ WF_vars(DropMap)
    /\ (\A id \in Ids : WF_vars(DropLastApplicationArc(id)))
    /\ (\A id \in Ids, worker \in WorkerCallers : WF_vars(CancelWorker(id, worker)))
    /\ \A caller \in Callers :
         /\ WF_vars(RemoveExpected(caller)) /\ WF_vars(CloseCompareExchange(caller))
         /\ WF_vars(NotifyReturns(caller)) /\ WF_vars(CloseTimesOut(caller))

NoStaleCleanupDeletesReplacement == ~stale_delete
NoApplicationReleaseWithLiveRefs == \A id \in allocated \ app_open :
    registry # id /\ ~WorkerHolds(id) /\ ~CallerHolds(id)
EveryRetiredApplicationEventuallyReleased == \A id \in Ids :
    (id \in retired) ~> (id \notin app_open)
EveryCleanupEventuallyStops == \A caller \in Callers :
    Active(caller) ~> (phase[caller] \in {"done", "canceled"})
NoOverlapWitness == ~overlap_seen
NoThreeCallersOverlapWitness == ~(\A caller \in Callers : Active(caller))
NoRepeatedCloseSuccessWithoutWakeWitness == ~(repeat_success /\ closed \ reader_woken # {})
NoRootDropDuringCleanupWitness == ~(root_dropped /\ \E caller \in Callers : Active(caller))
=============================================================================
