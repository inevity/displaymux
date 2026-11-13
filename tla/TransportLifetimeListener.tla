---- MODULE TransportLifetimeListener ----
EXTENDS Naturals, FiniteSets

\* Incoming FD ownership across one port replacement. Two remote peers on old
\* listener 1 (logical connections 1,2); peer 1 can reconnect through listener 2
\* (logical connection 3). Thus three logical connections use AT MOST TWO FDs.
\* Source: listen.rs new/accept/change-port/terminate/read_loop; dependency
\* webrtc-dtls listener.rs:listen/accept/close and conn/mod.rs:285-412,495-514;
\* webrtc-util conn_udp_listener.rs:ListenerImpl/read_loop/get_udp_conn/UdpConn.
\* Listener close signals its UDP multiplexer; accepted UdpConn objects do not
\* close the socket, and remain strongly owned by the listener's internal map.
\* Replacing/dropping the DTLSListener releases that map only after mux exit.
\* Each accepted DTLS reader/writer and application registry/read task can keep
\* the shared old socket alive. Dropping the LanMouseListener API object alone
\* detaches, rather than aborts, its JoinHandle: there is NO Drop implementation.
\* Its closed port-request channel subsequently makes the accept task panic and
\* drop its listener when that branch is scheduled; that exit is modeled too.
\* Explicit terminate requests abort; successful conn.close wakes the DTLS reader;
\* a first close error sets closed=true but does not wake it. No fairness is
\* assumed for peer closure, owner drop, port changes or successful close.
\* This ownership projection abstracts the serial close loop and mutex waits;
\* the base TransportLifetime model independently exposes its error/hang/lock
\* behavior. Packet writers here have no pending IO: conditional IO draining and
\* its negative control are checked in TransportLifetimeHandshake.
\* Final Arc drop/OS FD closure is modeled semantics, not a kernel-level proof.

Sockets == {1, 2}
Conns == {1, 2, 3}
SocketOf(conn) == IF conn = 3 THEN 2 ELSE 1
On(socket) == {conn \in Conns : SocketOf(conn) = socket}

VARIABLES owner, accept_task, abort_requested, active, prepared, changed,
          listener_refs, mux_readers, listener_map, registry, app_readers,
          dtls_readers, packet_writers, close_result, signal, socket_open,
          retired, terminate_requested
vars == <<owner, accept_task, abort_requested, active, prepared, changed,
          listener_refs, mux_readers, listener_map, registry, app_readers,
          dtls_readers, packet_writers, close_result, signal, socket_open,
          retired, terminate_requested>>

TypeOK ==
    /\ owner \in BOOLEAN /\ accept_task \in BOOLEAN /\ abort_requested \in BOOLEAN
    /\ active \in {0, 1, 2} /\ prepared \in BOOLEAN /\ changed \in BOOLEAN
    /\ listener_refs \in SUBSET Sockets /\ mux_readers \in SUBSET Sockets
    /\ listener_map \in SUBSET Conns /\ registry \in SUBSET Conns
    /\ app_readers \in SUBSET Conns /\ dtls_readers \in SUBSET Conns
    /\ packet_writers \in SUBSET Conns
    /\ close_result \in [Conns -> {"none", "ok", "error"}]
    /\ signal \in SUBSET Conns /\ socket_open \in SUBSET Sockets
    /\ retired \in SUBSET Sockets /\ terminate_requested \in BOOLEAN

Init ==
    /\ owner = TRUE /\ accept_task = TRUE /\ abort_requested = FALSE
    /\ active = 1 /\ prepared = FALSE /\ changed = FALSE
    /\ listener_refs = {1} /\ mux_readers = {1} /\ listener_map = {}
    /\ registry = {} /\ app_readers = {} /\ dtls_readers = {} /\ packet_writers = {}
    /\ close_result = [conn \in Conns |-> "none"] /\ signal = {}
    /\ socket_open = {1} /\ retired = {} /\ terminate_requested = FALSE

Accept(conn) ==
    /\ accept_task /\ ~abort_requested /\ active = SocketOf(conn)
    /\ conn \notin listener_map /\ conn \notin registry
    /\ listener_map' = listener_map \cup {conn}
    /\ registry' = registry \cup {conn} /\ app_readers' = app_readers \cup {conn}
    /\ dtls_readers' = dtls_readers \cup {conn}
    /\ packet_writers' = packet_writers \cup {conn}
    /\ UNCHANGED <<owner, accept_task, abort_requested, active, prepared, changed,
         listener_refs, mux_readers, close_result, signal, socket_open, retired,
         terminate_requested>>

PrepareNewListener ==
    /\ accept_task /\ ~abort_requested /\ active = 1 /\ ~prepared /\ ~changed
    /\ prepared' = TRUE
    /\ listener_refs' = listener_refs \cup {2} /\ mux_readers' = mux_readers \cup {2}
    /\ socket_open' = socket_open \cup {2}
    /\ UNCHANGED <<owner, accept_task, abort_requested, active, changed,
         listener_map, registry, app_readers, dtls_readers, packet_writers,
         close_result, signal, retired, terminate_requested>>

CommitPortChange ==
    /\ accept_task /\ ~abort_requested /\ prepared
    /\ active' = 2 /\ changed' = TRUE /\ prepared' = FALSE
    /\ listener_refs' = listener_refs \ {1} /\ retired' = retired \cup {1}
    /\ UNCHANGED <<owner, accept_task, abort_requested, mux_readers, listener_map,
         registry, app_readers, dtls_readers, packet_writers, close_result,
         signal, socket_open, terminate_requested>>

RequestTerminate ==
    /\ owner /\ ~terminate_requested
    /\ terminate_requested' = TRUE /\ abort_requested' = TRUE
    /\ retired' = retired \cup listener_refs
    /\ UNCHANGED <<owner, accept_task, active, prepared, changed, listener_refs,
         mux_readers, listener_map, registry, app_readers, dtls_readers,
         packet_writers, close_result, signal, socket_open>>

AbortAcceptTask ==
    /\ accept_task /\ (abort_requested \/ ~owner)
    /\ accept_task' = FALSE /\ active' = 0 /\ prepared' = FALSE
    /\ retired' = retired \cup listener_refs /\ listener_refs' = {}
    /\ UNCHANGED <<owner, abort_requested, changed, mux_readers, listener_map,
         registry, app_readers, dtls_readers, packet_writers, close_result,
         signal, socket_open, terminate_requested>>

\* Explicit terminate keeps the API owner until all serial close calls return.
\* Hangs are checked in the base model; here close returns either ok or error.
DropApiOwner ==
    /\ owner
    /\ (terminate_requested =>
         \A conn \in registry : close_result[conn] # "none")
    /\ owner' = FALSE
    /\ UNCHANGED <<accept_task, abort_requested, active, prepared, changed,
         listener_refs, mux_readers, listener_map, registry, app_readers,
         dtls_readers, packet_writers, close_result, signal, socket_open,
         retired, terminate_requested>>

CloseReturns(conn, outcome) ==
    /\ owner /\ conn \in registry /\ close_result[conn] = "none"
    /\ outcome \in {"ok", "error"}
    /\ close_result' = [close_result EXCEPT ![conn] = outcome]
    /\ signal' = IF outcome = "ok" THEN signal \cup {conn} ELSE signal
    /\ UNCHANGED <<owner, accept_task, abort_requested, active, prepared, changed,
         listener_refs, mux_readers, listener_map, registry, app_readers,
         dtls_readers, packet_writers, socket_open, retired, terminate_requested>>

PeerCloses(conn) ==
    /\ conn \in dtls_readers /\ conn \notin signal
    /\ signal' = signal \cup {conn}
    /\ UNCHANGED <<owner, accept_task, abort_requested, active, prepared, changed,
         listener_refs, mux_readers, listener_map, registry, app_readers,
         dtls_readers, packet_writers, close_result, socket_open, retired,
         terminate_requested>>

DtlsReaderStops(conn) ==
    /\ conn \in dtls_readers
    /\ (conn \in signal \/ (conn \notin registry /\ conn \notin app_readers))
    /\ dtls_readers' = dtls_readers \ {conn}
    /\ UNCHANGED <<owner, accept_task, abort_requested, active, prepared, changed,
         listener_refs, mux_readers, listener_map, registry, app_readers,
         packet_writers, close_result, signal, socket_open, retired,
         terminate_requested>>

AppReaderStops(conn) ==
    /\ conn \in app_readers /\ conn \notin dtls_readers
    /\ app_readers' = app_readers \ {conn} /\ registry' = registry \ {conn}
    /\ UNCHANGED <<owner, accept_task, abort_requested, active, prepared, changed,
         listener_refs, mux_readers, listener_map, dtls_readers, packet_writers,
         close_result, signal, socket_open, retired, terminate_requested>>

WriterStops(conn) ==
    /\ conn \in packet_writers
    /\ conn \notin registry /\ conn \notin app_readers /\ conn \notin dtls_readers
    /\ packet_writers' = packet_writers \ {conn}
    /\ UNCHANGED <<owner, accept_task, abort_requested, active, prepared, changed,
         listener_refs, mux_readers, listener_map, registry, app_readers,
         dtls_readers, close_result, signal, socket_open, retired,
         terminate_requested>>

MuxReaderStops(socket) ==
    /\ socket \in mux_readers /\ socket \notin listener_refs
    /\ mux_readers' = mux_readers \ {socket}
    /\ UNCHANGED <<owner, accept_task, abort_requested, active, prepared, changed,
         listener_refs, listener_map, registry, app_readers, dtls_readers,
         packet_writers, close_result, signal, socket_open, retired,
         terminate_requested>>

ListenerMapDrops(socket) ==
    /\ socket \notin listener_refs /\ socket \notin mux_readers
    /\ listener_map \cap On(socket) # {}
    /\ listener_map' = listener_map \ On(socket)
    /\ UNCHANGED <<owner, accept_task, abort_requested, active, prepared, changed,
         listener_refs, mux_readers, registry, app_readers, dtls_readers,
         packet_writers, close_result, signal, socket_open, retired,
         terminate_requested>>

SocketHasRefs(socket) == socket \in listener_refs \cup mux_readers \/
    (listener_map \cup registry \cup app_readers \cup dtls_readers \cup packet_writers)
      \cap On(socket) # {}

FinalSocketArcDrops(socket) ==
    /\ socket \in socket_open /\ ~SocketHasRefs(socket)
    /\ socket_open' = socket_open \ {socket}
    /\ UNCHANGED <<owner, accept_task, abort_requested, active, prepared, changed,
         listener_refs, mux_readers, listener_map, registry, app_readers,
         dtls_readers, packet_writers, close_result, signal, retired,
         terminate_requested>>

Next == PrepareNewListener \/ CommitPortChange \/ RequestTerminate
    \/ AbortAcceptTask \/ DropApiOwner
    \/ (\E conn \in Conns : Accept(conn) \/ PeerCloses(conn)
          \/ DtlsReaderStops(conn) \/ AppReaderStops(conn) \/ WriterStops(conn))
    \/ (\E conn \in Conns, outcome \in {"ok", "error"} : CloseReturns(conn, outcome))
    \/ (\E socket \in Sockets : MuxReaderStops(socket) \/ ListenerMapDrops(socket)
          \/ FinalSocketArcDrops(socket))

SafetySpec == Init /\ [][Next]_vars
Spec == SafetySpec /\ WF_vars(AbortAcceptTask)
    /\ (\A conn \in Conns : WF_vars(DtlsReaderStops(conn))
          /\ WF_vars(AppReaderStops(conn)) /\ WF_vars(WriterStops(conn)))
    /\ \A socket \in Sockets : WF_vars(MuxReaderStops(socket))
          /\ WF_vars(ListenerMapDrops(socket)) /\ WF_vars(FinalSocketArcDrops(socket))

NoSocketClosesWithRefs == \A socket \in Sockets :
    SocketHasRefs(socket) => socket \in socket_open
OneFdPerListenerNotPerConnection == Cardinality(socket_open) <= 2
RetiredDrainedListenerEventuallyCloses == \A socket \in Sockets :
    (socket \in retired /\ registry \cap On(socket) = {}
       /\ app_readers \cap On(socket) = {}) ~> (socket \notin socket_open)
ApiOwnerDropAloneClosesSockets == (~owner) ~> (socket_open = {})
TerminateReturningClosesSockets == (~owner /\ terminate_requested) ~> (socket_open = {})
SuccessfulTerminateEventuallyClosesSockets ==
    (~owner /\ terminate_requested /\
      \A conn \in registry : close_result[conn] = "ok") ~> (socket_open = {})

NoThreeConnsTwoSocketsWitness == ~(registry = Conns /\ socket_open = Sockets)
NoOldSocketRetentionWitness == ~(changed /\ 1 \notin listener_refs
    /\ 1 \notin mux_readers /\ listener_map \cap On(1) = {}
    /\ registry \cap On(1) # {} /\ 1 \in socket_open)
NoPlainDropDetachedTaskWitness == ~(~owner /\ ~terminate_requested /\ accept_task)
=============================================================================
