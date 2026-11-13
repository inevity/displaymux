---- MODULE TransportLifetimeHandshake ----
EXTENDS Naturals, FiniteSets

\* Source-derived pre-registry ownership, independent of application cleanup.
\* connect.rs:50-97 binds one UDP socket per outgoing connect; connect_any's
\* JoinSet drops/aborts losers, including completed-but-unconsumed outputs.
\* The outgoing five-second timeout or root task cancellation drops the entire
\* DTLSConn::new future. Incoming listen.rs:132-184 drops accept on its two-second
\* select timer, port change, or task abort. They share a UDP listener socket.
\* webrtc-dtls conn/mod.rs:285-412: constructor starts reader and packet writer;
\* reader_close sender belongs to DTLSConn, reader owns another packet sender.
\* Dropping the constructor/object closes reader_close; reader exit drops its
\* packet sender; writer exits only after queued/in-flight sends finish.
\* webrtc-util conn_udp_listener.rs:188-248 retains UdpConn in a listener map,
\* UdpConn owns the shared listener socket; UdpConn::close is a no-op (283-285).
\* These two incoming IDs represent DIFFERENT remote addresses on one listener.
\* Same-address reconnection on a new listener is covered in the main model.
\* App transitions lump synchronous Rust drop operations; scheduler-delayed
\* abort completion, reader exit, writer IO and final socket drop are separate.
\* IO_PROGRESS is an EXPLICIT environment assumption for conditional liveness,
\* never a source guarantee. FALSE admits a permanently blocked dependency send.
\* Final socket drop models standard Arc/OS close semantics, not kernel proof.
\* Native mapping: timed_out_connect_releases_its_udp_socket and
\* active_client_starts_connection_without_input_send exercise selected outgoing
\* timeout/root-drop traces; they do not establish incoming map or all-IO behavior.

CONSTANTS DIRECTION, IO_PROGRESS, DROP_SIGNALS_READER
ASSUME /\ DIRECTION \in {"outgoing", "incoming"}
       /\ IO_PROGRESS \in BOOLEAN /\ DROP_SIGNALS_READER \in BOOLEAN
Ids == {1, 2}
SocketIds == {0, 1, 2}
SocketOf(id) == IF DIRECTION = "outgoing" THEN id ELSE 0
AppStates == {"idle", "bound", "handshake", "ready", "kept", "dropped"}
ReaderStates == {"absent", "running", "gone"}
WriterStates == {"absent", "idle", "sending", "gone"}

VARIABLES app, reader, writer, abort_requested, socket_open,
          listener_owner, listener_reader, listener_map, winner,
          timed_out, handshake_error, owner_drop, canceled_ready
vars == <<app, reader, writer, abort_requested, socket_open,
          listener_owner, listener_reader, listener_map, winner,
          timed_out, handshake_error, owner_drop, canceled_ready>>

TypeOK ==
    /\ app \in [Ids -> AppStates]
    /\ reader \in [Ids -> ReaderStates]
    /\ writer \in [Ids -> WriterStates]
    /\ abort_requested \in SUBSET Ids
    /\ socket_open \in SUBSET SocketIds
    /\ listener_owner \in BOOLEAN /\ listener_reader \in BOOLEAN
    /\ listener_map \in SUBSET Ids /\ winner \in {0, 1, 2}
    /\ timed_out \in SUBSET Ids /\ handshake_error \in SUBSET Ids
    /\ owner_drop \in BOOLEAN /\ canceled_ready \in BOOLEAN

Init ==
    /\ app = [id \in Ids |-> "idle"]
    /\ reader = [id \in Ids |-> "absent"]
    /\ writer = [id \in Ids |-> "absent"]
    /\ abort_requested = {}
    /\ socket_open = IF DIRECTION = "incoming" THEN {0} ELSE {}
    /\ listener_owner = (DIRECTION = "incoming")
    /\ listener_reader = (DIRECTION = "incoming")
    /\ listener_map = {} /\ winner = 0 /\ timed_out = {}
    /\ handshake_error = {} /\ owner_drop = FALSE /\ canceled_ready = FALSE

BindOrAcceptVirtual(id) ==
    /\ app[id] = "idle" /\ ~owner_drop
    /\ winner = 0
    /\ (DIRECTION = "incoming" => listener_owner)
    /\ app' = [app EXCEPT ![id] = "bound"]
    /\ socket_open' = socket_open \cup {SocketOf(id)}
    /\ listener_map' = IF DIRECTION = "incoming"
                         THEN listener_map \cup {id} ELSE listener_map
    /\ UNCHANGED <<reader, writer, abort_requested, listener_owner,
         listener_reader, winner, timed_out, handshake_error, owner_drop,
         canceled_ready>>

ConstructDtls(id) ==
    /\ app[id] = "bound" /\ id \notin abort_requested
    /\ (DIRECTION = "incoming" => \A other \in Ids \ {id} :
         app[other] \notin {"handshake", "ready", "kept"})
    /\ app' = [app EXCEPT ![id] = "handshake"]
    /\ reader' = [reader EXCEPT ![id] = "running"]
    /\ writer' = [writer EXCEPT ![id] = "idle"]
    /\ UNCHANGED <<abort_requested, socket_open, listener_owner, listener_reader,
         listener_map, winner, timed_out, handshake_error, owner_drop, canceled_ready>>

SendFlight(id) ==
    /\ app[id] = "handshake" /\ writer[id] = "idle"
    /\ id \notin abort_requested
    /\ writer' = [writer EXCEPT ![id] = "sending"]
    /\ UNCHANGED <<app, reader, abort_requested, socket_open, listener_owner,
         listener_reader, listener_map, winner, timed_out, handshake_error,
         owner_drop, canceled_ready>>

SendCompletesOrErrors(id) ==
    /\ writer[id] = "sending"
    /\ writer' = [writer EXCEPT ![id] = "idle"]
    /\ UNCHANGED <<app, reader, abort_requested, socket_open, listener_owner,
         listener_reader, listener_map, winner, timed_out, handshake_error,
         owner_drop, canceled_ready>>

HandshakeCompletes(id) ==
    /\ app[id] = "handshake" /\ writer[id] = "idle"
    /\ id \notin abort_requested
    /\ app' = [app EXCEPT ![id] = "ready"]
    /\ UNCHANGED <<reader, writer, abort_requested, socket_open, listener_owner,
         listener_reader, listener_map, winner, timed_out, handshake_error,
         owner_drop, canceled_ready>>

HandshakeErrors(id) ==
    /\ (app[id] = "bound" \/ (app[id] = "handshake" /\ writer[id] = "idle"))
    /\ app' = [app EXCEPT ![id] = "dropped"]
    /\ handshake_error' = handshake_error \cup {id}
    /\ UNCHANGED <<reader, writer, abort_requested, socket_open, listener_owner,
         listener_reader, listener_map, winner, timed_out, owner_drop, canceled_ready>>

TimeoutOrAcceptSelectCancels(id) ==
    /\ app[id] \in {"bound", "handshake"}
    /\ app' = [app EXCEPT ![id] = "dropped"]
    /\ timed_out' = timed_out \cup {id}
    /\ UNCHANGED <<reader, writer, abort_requested, socket_open, listener_owner,
         listener_reader, listener_map, winner, handshake_error, owner_drop,
         canceled_ready>>

TakeWinner(id) ==
    /\ app[id] = "ready" /\ winner = 0 /\ ~owner_drop
    /\ id \notin abort_requested
    /\ winner' = id
    /\ app' = [app EXCEPT ![id] = "kept"]
    /\ abort_requested' = IF DIRECTION = "outgoing"
         THEN abort_requested \cup {other \in Ids \ {id} : app[other] # "idle"}
         ELSE abort_requested
    /\ UNCHANGED <<reader, writer, socket_open, listener_owner,
         listener_reader, listener_map, timed_out, handshake_error, owner_drop,
         canceled_ready>>

\* Root cancellation also aborts an uninserted winner; the actual token survives
\* insertion through its child. This model ends before normal application reads.
DropOwner ==
    /\ ~owner_drop
    /\ owner_drop' = TRUE
    /\ abort_requested' = abort_requested \cup {id \in Ids : app[id] # "idle"}
    /\ listener_owner' = FALSE
    /\ UNCHANGED <<app, reader, writer, socket_open, listener_reader,
         listener_map, winner, timed_out, handshake_error, canceled_ready>>

AbortFutureDropsObject(id) ==
    /\ id \in abort_requested
    /\ app[id] \in {"bound", "handshake", "ready", "kept"}
    /\ app' = [app EXCEPT ![id] = "dropped"]
    /\ canceled_ready' = (canceled_ready \/ app[id] = "ready")
    /\ UNCHANGED <<reader, writer, abort_requested, socket_open, listener_owner,
         listener_reader, listener_map, winner, timed_out, handshake_error, owner_drop>>

ReaderSeesDroppedSender(id) ==
    /\ DROP_SIGNALS_READER /\ app[id] = "dropped"
    /\ reader[id] = "running"
    /\ reader' = [reader EXCEPT ![id] = "gone"]
    /\ UNCHANGED <<app, writer, abort_requested, socket_open, listener_owner,
         listener_reader, listener_map, winner, timed_out, handshake_error,
         owner_drop, canceled_ready>>

WriterSeesAllSendersDropped(id) ==
    /\ app[id] = "dropped" /\ reader[id] \in {"absent", "gone"}
    /\ writer[id] = "idle"
    /\ writer' = [writer EXCEPT ![id] = "gone"]
    /\ UNCHANGED <<app, reader, abort_requested, socket_open, listener_owner,
         listener_reader, listener_map, winner, timed_out, handshake_error,
         owner_drop, canceled_ready>>

ListenerTaskObservesClose ==
    /\ ~listener_owner /\ listener_reader
    /\ listener_reader' = FALSE
    /\ UNCHANGED <<app, reader, writer, abort_requested, socket_open, listener_owner,
         listener_map, winner, timed_out, handshake_error, owner_drop, canceled_ready>>

ListenerMapDrops ==
    /\ ~listener_owner /\ ~listener_reader /\ listener_map # {}
    /\ listener_map' = {}
    /\ UNCHANGED <<app, reader, writer, abort_requested, socket_open, listener_owner,
         listener_reader, winner, timed_out, handshake_error, owner_drop, canceled_ready>>

AppHolds(id) == app[id] \in {"bound", "handshake", "ready", "kept"}
DependencyHolds(id) == reader[id] = "running" \/ writer[id] \in {"idle", "sending"}
SocketHasRefs(socket) ==
    (socket = 0 /\ (listener_owner \/ listener_reader \/ listener_map # {}))
    \/ (\E id \in Ids : SocketOf(id) = socket /\ (AppHolds(id) \/ DependencyHolds(id)))

FinalSocketArcDrops(socket) ==
    /\ socket \in socket_open /\ ~SocketHasRefs(socket)
    /\ socket_open' = socket_open \ {socket}
    /\ UNCHANGED <<app, reader, writer, abort_requested, listener_owner,
         listener_reader, listener_map, winner, timed_out, handshake_error,
         owner_drop, canceled_ready>>

Next == (\E id \in Ids : BindOrAcceptVirtual(id) \/ ConstructDtls(id)
          \/ SendFlight(id) \/ SendCompletesOrErrors(id) \/ HandshakeCompletes(id)
          \/ HandshakeErrors(id) \/ TimeoutOrAcceptSelectCancels(id)
          \/ TakeWinner(id) \/ AbortFutureDropsObject(id)
          \/ ReaderSeesDroppedSender(id) \/ WriterSeesAllSendersDropped(id))
        \/ DropOwner \/ ListenerTaskObservesClose \/ ListenerMapDrops
        \/ (\E socket \in SocketIds : FinalSocketArcDrops(socket))

SafetySpec == Init /\ [][Next]_vars
Spec == SafetySpec
    /\ WF_vars(ListenerTaskObservesClose) /\ WF_vars(ListenerMapDrops)
    /\ (\A socket \in SocketIds : WF_vars(FinalSocketArcDrops(socket)))
    /\ \A id \in Ids :
         /\ WF_vars(AbortFutureDropsObject(id))
         /\ WF_vars(ReaderSeesDroppedSender(id))
         /\ WF_vars(WriterSeesAllSendersDropped(id))
         /\ (IO_PROGRESS => WF_vars(SendCompletesOrErrors(id)))

NoSocketClosedWithLiveRefs == \A socket \in SocketIds :
    SocketHasRefs(socket) => socket \in socket_open
IncomingUsesOneSocket == DIRECTION = "incoming" => socket_open \subseteq {0}
OutgoingHasNoListenerMap == DIRECTION = "outgoing" => listener_map = {}
CanceledConstructorReleasesDependencyRefs == \A id \in Ids :
    (app[id] = "dropped") ~> (~DependencyHolds(id))
OutgoingCanceledSocketEventuallyCloses == DIRECTION = "outgoing" =>
    \A id \in Ids : (app[id] = "dropped") ~> (id \notin socket_open)
StoppedListenerEventuallyClosesSocket ==
    (owner_drop /\ \A id \in Ids : ~AppHolds(id)) ~> (socket_open = {})

NoTimeoutWitness == timed_out = {}
NoHandshakeErrorWitness == handshake_error = {}
NoCompletedLoserWitness == ~(winner # 0 /\ canceled_ready /\
    \E id \in Ids \ {winner} : app[id] = "dropped")
NoSharedRetentionWitness == ~(DIRECTION = "incoming" /\
    (\E id \in Ids : app[id] = "dropped" /\ ~DependencyHolds(id)) /\
    listener_map # {} /\ 0 \in socket_open)
NoDroppedOwnerInFlightWitness == ~(owner_drop /\
    \E id \in Ids : id \in abort_requested /\ app[id] = "handshake")
=============================================================================
