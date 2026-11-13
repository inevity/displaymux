---- MODULE EdgeHandoff ----
EXTENDS Naturals, FiniteSets, Sequences

\* Asynchronous boundary model for the controller and BOTH remote peers.
\* msg.epoch/session are ghost provenance when absent from the real packet.
\* Strict=FALSE models deployed acceptance, not imagined wire fencing.
\* Strict=TRUE specifies the stronger contract that implementation must meet.
CONSTANTS Strict, MaxEpisodes, MaxMessages, TTL
Peers == {"mac", "windows"}
Hosts == Peers \cup {"linux"}
Episodes == 0..MaxEpisodes
Sessions == 1..2
ASSUME /\ Strict \in BOOLEAN /\ MaxEpisodes >= 2 /\ MaxMessages >= 2 /\ TTL >= 2

\* Historical configurations retain their original contract. The implementation
\* configurations enable the explicit completion receipt and synchronous Mac
\* warp. Receipt identity/restart/HTTP races are checked in NativeCaptureReceipt.
ReceiptProtocol == FALSE
EnabledReceiptProtocol == TRUE
SynchronousMacCenter == FALSE
EnabledSynchronousMacCenter == TRUE

Empty == [peer |-> "linux", epoch |-> 0, session |-> 1]
Serials == 0..(2 * MaxEpisodes)
Packet(kind, p, e, g) == [kind |-> kind, peer |-> p, epoch |-> e, session |-> g, serial |-> 0]
ReleasePacket(kind, p, e, g, serial) == [Packet(kind, p, e, g) EXCEPT !.serial = serial]
Kinds == {"Enter", "Ack", "Leave", "LeaveAck", "Release", "ReleaseAck", "Renew", "Input"}
TokenType == [peer : Hosts, epoch : Episodes, session : Sessions]
Event(kind, p, e, g, h) ==
    [kind |-> kind, peer |-> p, epoch |-> e, session |-> g, handle |-> h]
EmptyEvent == Event("contact", "linux", 0, 1, 0)
Remove(q, i) == SubSeq(q, 1, i - 1) \o SubSeq(q, i + 1, Len(q))

VARIABLES s, pc
vars == <<s, pc>>

InitialRecord == [
    epoch |-> 0, target |-> "linux", phase |-> "idle",
    tvAvailable |-> TRUE, tvActual |-> "linux", tvObserved |-> "linux",
    verifiedEpoch |-> 0, grantEpoch |-> 0, daemonOwner |-> "linux",
    nativeOwner |-> "linux", forwarding |-> FALSE, releasing |-> FALSE,
    nativeConfirmed |-> TRUE, releaseReceipt |-> 0, grabConsumed |-> FALSE,
    capturePC |-> "idle", httpPending |-> FALSE, releaseNotice |-> FALSE,
    nativeReleaseAvailable |-> TRUE, fallback |-> FALSE, timer |-> 0,
    hubIntent |-> "none", hubIntentPeer |-> "linux", hubIntentTimer |-> 0,
    readiness |-> [p \in Peers |-> [keyboard |-> TRUE, pointer |-> TRUE]],
    connected |-> [p \in Peers |-> TRUE], sessions |-> [p \in Peers |-> 1],
    leaseSession |-> 1,
    entered |-> [p \in Peers |-> 0], registration |-> [p \in Peers |-> 0],
    known |-> [p \in Peers |-> 0], cancelled |-> [p \in Peers |-> 0],
    centered |-> [p \in Peers |-> 0], centerRequest |-> [p \in Peers |-> Empty],
    enterPC |-> [p \in Peers |-> "none"], pendingEnter |-> [p \in Peers |-> Empty],
    pendingLeave |-> Empty, pendingReleaseAck |-> Empty,
    notifications |-> [p \in Peers |-> <<>>],
    nativeEvent |-> [p \in Peers |-> EmptyEvent],
    mappedEvent |-> [p \in Peers |-> EmptyEvent], serviceReturn |-> [p \in Peers |-> Empty],
    returnIntent |-> [p \in Peers |-> "none"],
    returnEpoch |-> [p \in Peers |-> 0], returnTimer |-> [p \in Peers |-> 0],
    releaseSerial |-> [p \in Peers |-> 0], serviceSerial |-> [p \in Peers |-> 0],
    retry |-> [p \in Peers |-> 0], retrySerial |-> [p \in Peers |-> 0],
    pendingAckSerial |-> 0, network |-> <<>>,
    badNative |-> FALSE, badService |-> FALSE, badWire |-> FALSE,
    badLeave |-> FALSE, badRenew |-> FALSE, badForward |-> FALSE,
    badCenter |-> FALSE, badInput |-> FALSE, badLateCenter |-> FALSE,
    sawReturn |-> FALSE, sawReentry |-> FALSE, sawOtherPeer |-> FALSE,
    previousTarget |-> "linux"]
Init == /\ s = InitialRecord /\ pc = 0

Ready(p) == s.connected[p] /\ s.readiness[p].keyboard /\ s.readiness[p].pointer
Current(p, e, g) == p = s.target /\ e = s.epoch /\ g = s.leaseSession
Busy == s.phase # "idle" \/ s.nativeOwner # "linux" \/ s.releasing
        \/ s.pendingLeave # Empty \/ s.releaseNotice
TypeOK ==
    /\ pc \in 0..64
    /\ s.epoch \in Episodes /\ s.target \in Hosts
    /\ s.phase \in {"idle", "waking", "command", "verify", "grant", "active",
                     "fallback_command", "fallback_verify", "fallback_input", "deferred"}
    /\ s.nativeOwner \in Hosts /\ s.daemonOwner \in Hosts
    /\ s.capturePC \in {"idle", "authorizing", "authorized", "sending"}
    /\ s.httpPending \in BOOLEAN /\ s.releaseNotice \in BOOLEAN
    /\ s.nativeConfirmed \in BOOLEAN /\ s.releaseReceipt \in Episodes
    /\ s.grabConsumed \in BOOLEAN
    /\ s.tvActual \in Hosts /\ s.tvObserved \in Hosts
    /\ s.verifiedEpoch \in Episodes /\ s.grantEpoch \in Episodes
    /\ s.leaseSession \in Sessions /\ s.sessions \in [Peers -> Sessions]
    /\ s.entered \in [Peers -> Episodes] /\ s.registration \in [Peers -> Episodes]
    /\ s.known \in [Peers -> Episodes] /\ s.cancelled \in [Peers -> Episodes]
    /\ s.centered \in [Peers -> Episodes]
    /\ s.enterPC \in [Peers -> {"none", "releasing", "centering", "acknowledging"}]
    /\ s.pendingEnter \in [Peers -> TokenType]
    /\ s.pendingLeave \in TokenType /\ s.pendingReleaseAck \in TokenType
    /\ s.centerRequest \in [Peers -> TokenType] /\ s.serviceReturn \in [Peers -> TokenType]
    /\ s.nativeEvent \in [Peers -> [kind : {"contact", "retreat"}, peer : Hosts,
                           epoch : Episodes, session : Sessions, handle : Episodes]]
    /\ s.mappedEvent \in [Peers -> [kind : {"contact", "retreat"}, peer : Hosts,
                           epoch : Episodes, session : Sessions, handle : Episodes]]
    /\ \A p \in Peers : Len(s.notifications[p]) <= MaxMessages
          /\ s.notifications[p] \in Seq([kind : {"Entered", "Left"}, peer : Peers,
                                         epoch : Episodes, session : Sessions, serial : {0}])
    /\ s.returnIntent \in [Peers -> {"none", "primed", "rearmed"}]
    /\ s.returnEpoch \in [Peers -> Episodes] /\ s.retry \in [Peers -> Episodes]
    /\ s.releaseSerial \in [Peers -> Serials] /\ s.serviceSerial \in [Peers -> Serials]
    /\ s.retrySerial \in [Peers -> Serials] /\ s.pendingAckSerial \in Serials
    /\ s.timer \in 0..TTL /\ s.hubIntentTimer \in 0..TTL
    /\ s.returnTimer \in [Peers -> 0..TTL]
    /\ Len(s.network) <= MaxMessages
    /\ s.network \in Seq([kind : Kinds, peer : Peers, epoch : Episodes, session : Sessions, serial : Serials])
    /\ s.readiness \in [Peers -> [keyboard : BOOLEAN, pointer : BOOLEAN]]
    /\ s.connected \in [Peers -> BOOLEAN]
    /\ s.hubIntent \in {"none", "primed", "rearmed", "confirmed"}
    /\ s.hubIntentPeer \in Hosts /\ s.previousTarget \in Hosts
    /\ \A name \in {"tvAvailable", "forwarding", "releasing", "nativeReleaseAvailable",
                    "fallback", "badNative", "badService", "badWire", "badLeave",
                    "badRenew", "badForward", "badCenter", "badInput", "badLateCenter",
                    "sawReturn", "sawReentry", "sawOtherPeer"} : s[name] \in BOOLEAN

\* Native release-before-candidate is the interface checked separately in
\* NativeCaptureQueue. HubContact is a released candidate, never a grab.
HubContact(p) ==
    /\ ~Busy /\ p \in Peers
    /\ s' = [s EXCEPT
       !.hubIntent = IF s.hubIntentPeer = p /\ s.hubIntent = "rearmed"
                       /\ s.hubIntentTimer > 0 THEN "confirmed" ELSE "primed",
       !.hubIntentPeer = p,
       !.hubIntentTimer = IF s.hubIntentPeer = p /\ s.hubIntent = "primed"
                             /\ s.hubIntentTimer > 0 THEN @ ELSE TTL]
HubRetreat(p) ==
    /\ s.hubIntentPeer = p /\ s.hubIntent \in {"primed", "rearmed"} /\ s.hubIntentTimer > 0
    /\ s' = [s EXCEPT !.hubIntent = "rearmed", !.hubIntentTimer = TTL]
Request(p) ==
    /\ ~Busy /\ s.epoch < MaxEpisodes /\ p \in Peers
    /\ s.hubIntent = "confirmed" /\ s.hubIntentPeer = p /\ s.hubIntentTimer > 0
    /\ s.tvAvailable
    /\ s' = [s EXCEPT !.epoch = @ + 1, !.target = p,
       !.phase = IF Ready(p) THEN "command" ELSE "waking", !.timer = TTL,
       !.leaseSession = s.sessions[p], !.grantEpoch = 0, !.verifiedEpoch = 0,
       !.hubIntent = "none", !.hubIntentTimer = 0,
       !.sawReentry = s.sawReentry \/ s.previousTarget = p,
       !.sawOtherPeer = s.sawOtherPeer \/
                        (s.previousTarget \in Peers /\ s.previousTarget # p),
       !.previousTarget = p]
WakeReady == /\ s.phase = "waking" /\ Ready(s.target) /\ s.timer > 0
             /\ s' = [s EXCEPT !.phase = "command"]
\* Command acceptance and fresh observation remain distinct from ownership.
CommandAck == /\ s.phase = "command" /\ s.tvAvailable /\ s.timer > 0
              /\ s' = [s EXCEPT !.phase = "verify", !.tvActual = s.target]
Observe(epoch, host) ==
    /\ s.phase = "verify" /\ epoch \in Episodes /\ host \in Hosts
    /\ s' = IF epoch = s.epoch /\ host = s.target /\ s.tvActual = host
            THEN [s EXCEPT !.tvObserved = host, !.verifiedEpoch = epoch]
            ELSE s
Grant == /\ s.phase = "verify" /\ s.verifiedEpoch = s.epoch
         /\ s.tvObserved = s.target /\ Ready(s.target) /\ s.timer > 0
         /\ s.sessions[s.target] = s.leaseSession
         /\ s' = [s EXCEPT !.phase = "grant", !.grantEpoch = s.epoch,
                            !.timer = TTL, !.nativeConfirmed = FALSE, !.grabConsumed = FALSE]
NativeGrab ==
    /\ s.phase = "grant" /\ s.nativeOwner = "linux" /\ s.capturePC = "idle"
    /\ ~ReceiptProtocol \/ ~s.grabConsumed
    /\ s' = [s EXCEPT !.nativeOwner = s.target, !.capturePC = "authorizing",
                      !.grabConsumed = TRUE]
HubCommit ==
    /\ s.phase = "grant" /\ s.grantEpoch = s.epoch /\ s.timer > 0
    /\ Ready(s.target) /\ s.sessions[s.target] = s.leaseSession
    /\ s.capturePC = "authorizing" /\ ~s.releasing
    /\ s' = [s EXCEPT !.capturePC = "authorized", !.httpPending = TRUE]
SendEnter ==
    /\ s.capturePC = "authorized" /\ s.nativeOwner \in Peers
    /\ Len(s.network) < MaxMessages
    /\ s' = [s EXCEPT !.capturePC = "sending",
         !.network = Append(@, Packet("Enter", s.target, s.epoch, s.leaseSession))]
RetryEnter ==
    /\ s.capturePC = "sending" /\ ~s.forwarding /\ s.nativeOwner \in Peers
    /\ Len(s.network) < MaxMessages
    /\ s' = [s EXCEPT !.network = Append(@, Packet("Enter", s.target, s.epoch, s.leaseSession))]
DaemonCommit ==
    /\ s.httpPending
    /\ s.phase = "grant" /\ s.nativeOwner = s.target /\ s.timer > 0
    /\ Ready(s.target) /\ s.sessions[s.target] = s.leaseSession
    /\ s' = [s EXCEPT !.phase = "active", !.daemonOwner = s.target,
                      !.timer = TTL, !.httpPending = FALSE]

\* Receiver validation uses only receiver-known identity, session and cancellation
\* fences. It cannot read the controller's current owner or pending lease.
ReceiverCurrent(t) ==
    /\ t.session = s.sessions[t.peer]
    /\ t.epoch = s.known[t.peer] /\ t.epoch > s.cancelled[t.peer]
ReceiveEnter(i) ==
    /\ i \in 1..Len(s.network) /\ s.network[i].kind = "Enter"
    /\ LET m == s.network[i]
           token == [peer |-> m.peer, epoch |-> m.epoch, session |-> m.session]
           admissible == ~Strict \/ (m.session = s.sessions[m.peer]
                         /\ m.epoch >= s.known[m.peer] /\ m.epoch > s.cancelled[m.peer])
           duplicate == s.entered[m.peer] # 0
                         /\ (~Strict \/ s.entered[m.peer] = m.epoch)
           start == admissible /\ ~duplicate
                    /\ (s.pendingEnter[m.peer] = Empty
                        \/ (ReceiptProtocol /\ s.pendingEnter[m.peer] # token))
           retire == ReceiptProtocol /\ start /\ s.entered[m.peer] # 0
           ack == admissible /\ duplicate
       IN /\ (~ack \/ Len(s.network) <= MaxMessages)
          /\ (~retire \/ Len(s.notifications[m.peer]) < MaxMessages)
          /\ s' = [s EXCEPT !.network = IF ack
                 THEN Append(Remove(@, i), Packet("Ack", m.peer, s.entered[m.peer], m.session))
                 ELSE Remove(@, i),
             !.pendingEnter[m.peer] = IF start THEN token ELSE @,
             !.enterPC[m.peer] = IF start THEN "releasing" ELSE @,
             !.known[m.peer] = IF start THEN m.epoch ELSE @,
             !.entered[m.peer] = IF retire THEN 0 ELSE @,
             !.retry[m.peer] = IF ReceiptProtocol /\ start THEN 0 ELSE @,
             !.notifications[m.peer] = IF retire
                 THEN Append(@, Packet("Left", m.peer, s.entered[m.peer], m.session)) ELSE @,
             !.badCenter = s.badCenter \/ (ack /\ s.centered[m.peer] # s.entered[m.peer])]
ReceiverReleased(p) ==
    /\ p \in Peers /\ s.pendingEnter[p] # Empty /\ s.enterPC[p] = "releasing"
    /\ s' = [s EXCEPT !.enterPC[p] = "centering"]
CenterPosted(p) ==
    /\ p \in Peers /\ s.pendingEnter[p] # Empty /\ s.enterPC[p] = "centering"
    /\ s.centerRequest[p] = Empty
    /\ (~Strict \/ ReceiverCurrent(s.pendingEnter[p]))
    /\ s' = [s EXCEPT !.centerRequest[p] = IF SynchronousMacCenter THEN Empty ELSE s.pendingEnter[p],
       \* SetCursorPos returns after its API effect; CGEvent::post does not.
       !.centered[p] = IF p = "windows" \/ SynchronousMacCenter
                      THEN s.pendingEnter[p].epoch ELSE @,
       !.enterPC[p] = IF Strict /\ p = "mac" /\ ~SynchronousMacCenter
                     THEN "centering" ELSE "acknowledging"]
NativeCenterCompleted(p) ==
    /\ p \in Peers
    /\ IF SynchronousMacCenter THEN UNCHANGED s
       ELSE /\ s.centerRequest[p] # Empty
            /\ LET c == s.centerRequest[p]
                   accept == ~Strict \/ (ReceiverCurrent(c) /\ s.pendingEnter[p] = c)
               IN s' = [s EXCEPT !.centerRequest[p] = Empty,
                  !.centered[p] = IF accept THEN c.epoch ELSE @,
                  !.enterPC[p] = IF accept /\ s.pendingEnter[p] = c THEN "acknowledging" ELSE @,
                  !.badLateCenter = s.badLateCenter \/
                      (p = "mac" /\ accept /\ (~ReceiverCurrent(c) \/ s.pendingEnter[p] # c))]
EnterAckSent(p) ==
    /\ p \in Peers /\ s.pendingEnter[p] # Empty /\ s.enterPC[p] = "acknowledging"
    /\ Len(s.network) < MaxMessages
    /\ Len(s.notifications[p]) < MaxMessages
    /\ LET e == s.pendingEnter[p].epoch
           g == s.pendingEnter[p].session
           accept == ~Strict \/ (ReceiverCurrent(s.pendingEnter[p]) /\ s.centered[p] = e)
       IN s' = [s EXCEPT !.entered[p] = IF accept THEN e ELSE @, !.enterPC[p] = "none",
          !.network = IF accept THEN Append(@, Packet("Ack", p, e, g)) ELSE @,
          !.notifications[p] = IF accept THEN Append(@, Packet("Entered", p, e, g)) ELSE @,
          !.pendingEnter[p] = Empty,
          !.badCenter = s.badCenter \/ (accept /\ s.centered[p] # e)]
EnterFailed(p) ==
    /\ p \in Peers /\ s.pendingEnter[p] # Empty
    /\ LET e == s.pendingEnter[p].epoch
       IN s' = [s EXCEPT !.pendingEnter[p] = Empty, !.enterPC[p] = "none",
          !.cancelled[p] = IF Strict /\ e > @ THEN e ELSE @]
RegisterReturn(p) ==
    /\ p \in Peers /\ s.notifications[p] # <<>>
    /\ LET n == Head(s.notifications[p])
           enter == n.kind = "Entered"
           accept == ~Strict \/ n.session = s.sessions[p]
       IN s' = [s EXCEPT !.notifications[p] = Tail(@),
          !.registration[p] = IF ~accept THEN @ ELSE IF enter THEN n.epoch ELSE 0,
          !.mappedEvent[p] = IF accept /\ ~enter THEN EmptyEvent ELSE @,
          !.returnIntent[p] = IF accept /\ ~enter THEN "none" ELSE @,
          !.returnTimer[p] = IF accept /\ ~enter THEN 0 ELSE @]
ReceiveAck(i) ==
    /\ i \in 1..Len(s.network) /\ s.network[i].kind = "Ack"
    /\ LET m == s.network[i]
           accept == s.nativeOwner = m.peer /\ ~s.releasing
                      /\ (~Strict \/ Current(m.peer, m.epoch, m.session))
       IN s' = [s EXCEPT !.network = Remove(@, i),
          !.forwarding = s.forwarding \/ accept,
          !.badForward = s.badForward \/
             (accept /\ ~Current(m.peer, m.epoch, m.session))]

\* EdgeGeometry supplies physical contact/retreat proof. Each queue boundary
\* below can retain an old event while Leave and a new Enter run independently.
ProduceNative(p, kind) ==
    /\ p \in Peers /\ kind \in {"contact", "retreat"}
    /\ s.registration[p] # 0 /\ s.nativeEvent[p] = EmptyEvent
    /\ s' = [s EXCEPT !.nativeEvent[p] =
        Event(kind, p, s.registration[p], s.sessions[p], 0)]
MapNativeContact(p) ==
    /\ p \in Peers /\ s.nativeEvent[p] # EmptyEvent /\ s.mappedEvent[p] = EmptyEvent
    /\ LET n == s.nativeEvent[p]
           accept == s.registration[n.peer] # 0
              /\ (~Strict \/ (n.epoch = s.registration[n.peer]
                              /\ n.session = s.sessions[n.peer]))
       IN s' = [s EXCEPT !.nativeEvent[p] = EmptyEvent,
          !.mappedEvent[p] = IF accept THEN [n EXCEPT !.handle = s.registration[n.peer]] ELSE EmptyEvent,
          !.badNative = s.badNative \/ (accept /\ (n.epoch # s.registration[n.peer]
                                                    \/ n.session # s.sessions[n.peer]))]
ConsumeContact(p) ==
    /\ p \in Peers /\ s.mappedEvent[p] # EmptyEvent
    /\ LET m == s.mappedEvent[p]
           accept == s.registration[p] # 0 /\ m.handle = s.registration[p]
             /\ (~Strict \/ (m.epoch = s.registration[p] /\ m.session = s.sessions[p]))
           confirm == accept /\ m.kind = "contact" /\ s.returnIntent[p] = "rearmed"
                      /\ s.returnTimer[p] > 0
           selectedEpoch == m.handle
       IN /\ (~confirm \/ (s.serviceReturn[p] = Empty /\ s.releaseSerial[p] < 2 * MaxEpisodes))
          /\ s' = [s EXCEPT !.mappedEvent[p] = EmptyEvent,
             !.returnIntent[p] = IF ~accept THEN @ ELSE IF confirm THEN "none"
                 ELSE IF m.kind = "contact" THEN
                     (IF @ = "rearmed" THEN @ ELSE "primed")
                 ELSE IF @ \in {"primed", "rearmed"} /\ s.returnTimer[p] > 0 THEN "rearmed" ELSE @,
             !.returnEpoch[p] = IF accept THEN selectedEpoch ELSE @,
             !.returnTimer[p] = IF ~accept THEN @ ELSE IF confirm THEN 0
                 ELSE IF m.kind = "contact" /\ s.returnIntent[p] = "primed" THEN @ ELSE TTL,
             !.serviceReturn[p] = IF confirm THEN [peer |-> p, epoch |-> selectedEpoch,
                                                 session |-> m.session] ELSE @,
             !.releaseSerial[p] = IF confirm THEN @ + 1 ELSE @,
             !.serviceSerial[p] = IF confirm THEN s.releaseSerial[p] + 1 ELSE @]
SendReturn(p) ==
    /\ p \in Peers /\ s.serviceReturn[p] # Empty /\ Len(s.network) < MaxMessages
    /\ LET r == s.serviceReturn[p]
           accept == s.entered[r.peer] # 0
              /\ (~Strict \/ (r.epoch = s.entered[r.peer] /\ ReceiverCurrent(r)))
       IN s' = [s EXCEPT !.serviceReturn[p] = Empty,
          !.network = IF accept THEN Append(@,
              ReleasePacket("Release", r.peer, r.epoch, r.session, s.serviceSerial[p])) ELSE @,
          !.retry[r.peer] = IF accept THEN r.epoch ELSE @,
          !.retrySerial[r.peer] = IF accept THEN s.serviceSerial[p] ELSE @,
          !.badService = s.badService \/ (accept /\ (r.epoch # s.entered[r.peer]
                                                      \/ r.session # s.sessions[r.peer]))]
RetryReturn(p) ==
    /\ p \in Peers /\ s.retry[p] # 0 /\ Len(s.network) < MaxMessages
    /\ s' = [s EXCEPT !.network = Append(@,
        ReleasePacket("Release", p, s.retry[p], s.sessions[p], s.retrySerial[p]))]
ReceiveReturn(i) ==
    /\ i \in 1..Len(s.network) /\ s.network[i].kind = "Release"
    /\ LET m == s.network[i]
           \* capture.rs filters other handles before matching ReleaseRequest.
           accept == s.nativeOwner = m.peer /\ (~Strict \/ Current(m.peer, m.epoch, m.session))
           changesOwner == accept /\ ~s.releasing
       IN s' = [s EXCEPT !.network = Remove(@, i),
          !.releasing = s.releasing \/ changesOwner,
          !.pendingReleaseAck = IF accept
              THEN [peer |-> m.peer, epoch |-> m.epoch, session |-> m.session] ELSE @,
          !.pendingAckSerial = IF accept THEN m.serial ELSE @,
          !.forwarding = IF changesOwner THEN FALSE ELSE @,
          !.badWire = s.badWire \/ (changesOwner /\ ~Current(m.peer, m.epoch, m.session)),
          !.sawReturn = s.sawReturn \/ changesOwner]

NativeRelease ==
    /\ s.releasing /\ s.nativeReleaseAvailable /\ s.nativeOwner \in Peers
    /\ s.pendingLeave = Empty
    /\ LET p == s.nativeOwner
       IN s' = [s EXCEPT !.nativeOwner = "linux", !.forwarding = FALSE,
          !.releasing = FALSE, !.capturePC = "idle",
          !.releaseReceipt = IF ReceiptProtocol THEN s.epoch ELSE @,
          !.pendingLeave = [peer |-> p, epoch |-> s.epoch, session |-> s.leaseSession]]
\* Receipt is delivered independently of the native effect, Leave and TV work.
\* The consumer compares identities; it does not read nativeOwner. A rejected
\* receipt is consumed, and cannot clear a later grant's unconfirmed state.
NativeCaptureReported ==
    /\ ReceiptProtocol /\ s.releaseReceipt # 0
    /\ LET current == s.releaseReceipt = s.epoch
           cancels == current /\ s.phase \in {"waking", "command", "verify", "grant", "active"}
       IN s' = [s EXCEPT !.releaseReceipt = 0,
          !.nativeConfirmed = IF current THEN TRUE ELSE @,
          !.httpPending = IF cancels THEN FALSE ELSE @,
          !.fallback = s.fallback \/ cancels,
          !.daemonOwner = IF cancels THEN "linux" ELSE @,
          !.phase = IF cancels THEN (IF s.tvAvailable THEN "fallback_command" ELSE "deferred")
                    ELSE IF current /\ s.phase = "fallback_input" THEN "idle" ELSE @]
\* Grant failure can occur before any native grab. Reconciliation still awaits
\* a native release call; its successful result can confirm that local state.
ConfirmAlreadyLocal ==
    /\ ReceiptProtocol /\ s.nativeOwner = "linux" /\ ~s.nativeConfirmed
    /\ s.nativeReleaseAvailable
    /\ s.releaseReceipt = 0
    /\ s.phase \in {"fallback_command", "fallback_verify", "fallback_input", "deferred"}
    /\ s' = [s EXCEPT !.releaseReceipt = s.epoch]
\* Best-effort wire cleanup cannot prevent the native release action above.
SendLeave ==
    /\ s.pendingLeave # Empty /\ Len(s.network) < MaxMessages
    /\ LET l == s.pendingLeave
       IN s' = [s EXCEPT !.pendingLeave = Empty, !.releaseNotice = TRUE,
          !.network = Append(@, Packet("Leave", l.peer, l.epoch, l.session))]
LeaveSendFailed == /\ s.pendingLeave # Empty
                   /\ s' = [s EXCEPT !.pendingLeave = Empty, !.releaseNotice = TRUE]
\* ClientReleased is emitted after native release AND awaited network cleanup.
ServiceReleased ==
    /\ s.releaseNotice /\ s.nativeOwner = "linux"
    /\ s' = [s EXCEPT !.releaseNotice = FALSE, !.fallback = TRUE,
       !.daemonOwner = "linux", !.httpPending = FALSE,
       !.phase = IF s.tvAvailable THEN "fallback_command" ELSE "deferred"]
SendReleaseAck ==
    /\ s.pendingReleaseAck # Empty /\ s.nativeOwner = "linux"
    /\ Len(s.network) < MaxMessages
    /\ LET a == s.pendingReleaseAck
       IN s' = [s EXCEPT !.pendingReleaseAck = Empty,
          !.network = Append(@, ReleasePacket("ReleaseAck", a.peer, a.epoch, a.session, s.pendingAckSerial))]
ReceiveReleaseAck(i) ==
    /\ i \in 1..Len(s.network) /\ s.network[i].kind = "ReleaseAck"
    /\ LET a == s.network[i]
       IN s' = [s EXCEPT !.network = Remove(@, i),
          !.retry[a.peer] = IF s.retrySerial[a.peer] = a.serial
                            /\ (~Strict \/ (a.session = s.sessions[a.peer] /\ a.epoch = s.retry[a.peer]))
                           THEN 0 ELSE @]
ReceiveLeave(i) ==
    /\ i \in 1..Len(s.network) /\ s.network[i].kind = "Leave"
    /\ LET m == s.network[i]
           accept == ~Strict \/ (m.epoch >= s.known[m.peer] /\ m.session = s.sessions[m.peer])
           cancelPending == s.pendingEnter[m.peer] # Empty /\ accept
           notify == accept /\ s.entered[m.peer] # 0
       IN /\ (~notify \/ Len(s.notifications[m.peer]) < MaxMessages)
          /\ (s' = [s EXCEPT !.network = IF ReceiptProtocol THEN Remove(@, i)
                    ELSE Append(Remove(@, i), Packet(IF Strict THEN "LeaveAck" ELSE "Ack", m.peer, m.epoch, m.session)),
               !.entered[m.peer] = IF accept THEN 0 ELSE @,
               !.notifications[m.peer] = IF notify
                   THEN Append(@, Packet("Left", m.peer,
                       IF ReceiptProtocol THEN s.entered[m.peer] ELSE m.epoch, m.session)) ELSE @,
               !.cancelled[m.peer] = IF Strict /\ accept /\ m.epoch > @ THEN m.epoch ELSE @,
               !.pendingEnter[m.peer] = IF cancelPending THEN Empty ELSE @,
               !.enterPC[m.peer] = IF cancelPending THEN "none" ELSE @,
               \* Service applies Left asynchronously; native position queues survive.
               !.retry[m.peer] = IF accept THEN 0 ELSE @,
               !.badLeave = s.badLeave \/ (accept /\ s.entered[m.peer] # 0
                    /\ (m.epoch < s.entered[m.peer] \/ m.session # s.sessions[m.peer]))])
QueueRenew ==
    /\ s.phase = "active" /\ Len(s.network) < MaxMessages
    /\ s' = [s EXCEPT !.network = Append(@, Packet("Renew", s.target, s.epoch, s.leaseSession))]
ReceiveRenew(i) ==
    /\ i \in 1..Len(s.network) /\ s.network[i].kind = "Renew"
    /\ LET m == s.network[i]
           identity == Current(m.peer, m.epoch, m.session)
           valid == s.phase = "active" /\ identity /\ Ready(m.peer)
           invalidates == ~valid /\ s.phase = "active" /\ (~Strict \/ identity)
       IN s' = [s EXCEPT !.network = Remove(@, i), !.timer = IF valid THEN TTL ELSE @,
          !.releasing = s.releasing \/ invalidates,
          !.forwarding = IF invalidates THEN FALSE ELSE @,
          !.badRenew = s.badRenew \/ (invalidates /\ ~identity)]
QueueInput ==
    /\ s.forwarding /\ s.nativeOwner \in Peers /\ Len(s.network) < MaxMessages
    /\ s' = [s EXCEPT !.network = Append(@, Packet("Input", s.target, s.epoch, s.leaseSession))]
ReceiveInput(i) ==
    /\ i \in 1..Len(s.network) /\ s.network[i].kind = "Input"
    /\ LET m == s.network[i]
           current == m.epoch = s.entered[m.peer] /\ m.epoch = s.known[m.peer]
                      /\ m.session = s.sessions[m.peer]
                      /\ m.epoch > s.cancelled[m.peer]
           accept == ~Strict \/ current
       IN s' = [s EXCEPT !.network = Remove(@, i),
          !.badInput = s.badInput \/ (accept /\ ~current)]
ReceiveLeaveAck(i) ==
    /\ i \in 1..Len(s.network) /\ s.network[i].kind = "LeaveAck"
    /\ s' = [s EXCEPT !.network = Remove(@, i)]

FallbackAck == /\ s.phase = "fallback_command" /\ s.tvAvailable
               /\ s' = [s EXCEPT !.phase = "fallback_verify", !.tvActual = "linux"]
FallbackObserved ==
    /\ s.phase = "fallback_verify" /\ s.tvAvailable /\ s.tvActual = "linux"
    \* TV observation cannot read or wait on the native capture task implicitly.
    /\ s' = [s EXCEPT
       !.phase = IF ReceiptProtocol /\ ~s.nativeConfirmed THEN "fallback_input" ELSE "idle",
       !.fallback = FALSE,
       !.tvObserved = "linux", !.target = IF s.nativeOwner = "linux" THEN "linux" ELSE @,
       !.grantEpoch = 0, !.timer = 0]
TVReconnect == /\ ~s.tvAvailable
               /\ s' = [s EXCEPT !.tvAvailable = TRUE,
                    !.phase = IF s.fallback THEN "fallback_command" ELSE @]
TVDisconnect == /\ s.tvAvailable
                /\ s' = [s EXCEPT !.tvAvailable = FALSE,
                   !.releasing = s.releasing \/ s.nativeOwner \in Peers,
                   !.forwarding = FALSE]
Failure ==
    /\ s.phase \in {"waking", "command", "verify", "grant", "active"}
    /\ s' = [s EXCEPT !.releasing = s.nativeOwner \in Peers, !.forwarding = FALSE,
       !.fallback = TRUE, !.daemonOwner = "linux",
       !.phase = IF s.tvAvailable THEN "fallback_command" ELSE "deferred"]
ManualTV(host) ==
    /\ host \in Hosts
    /\ s' = [s EXCEPT !.tvActual = host]
ObserveManualTV ==
    /\ s.phase = "active" /\ s.tvActual # s.nativeOwner
    /\ s' = [s EXCEPT !.tvObserved = s.tvActual,
       !.releasing = s.nativeOwner \in Peers, !.forwarding = FALSE]
Readiness(p, k, pt) ==
    /\ p \in Peers /\ k \in BOOLEAN /\ pt \in BOOLEAN
    /\ s' = [s EXCEPT !.readiness[p] = [keyboard |-> k, pointer |-> pt],
       !.releasing = s.releasing \/ (s.nativeOwner = p /\ ~(k /\ pt)),
       !.forwarding = IF s.nativeOwner = p /\ ~(k /\ pt) THEN FALSE ELSE @]
Restart(p) ==
    /\ p \in Peers /\ s.sessions[p] = 1
    /\ s' = [s EXCEPT !.sessions[p] = 2, !.entered[p] = 0, !.registration[p] = 0,
       !.retry[p] = 0, !.returnIntent[p] = "none", !.returnTimer[p] = 0,
       !.releasing = s.releasing \/ s.nativeOwner = p,
       !.pendingEnter[p] = Empty, !.enterPC[p] = "none",
       !.notifications[p] = <<>>, !.mappedEvent[p] = EmptyEvent,
       !.serviceReturn[p] = Empty,
       !.forwarding = IF s.nativeOwner = p THEN FALSE ELSE @]
\* Backend readiness generation changes do not clear ListenTask's entered set.
BackendRestart(p) ==
    /\ p \in Peers /\ s.sessions[p] = 1
    /\ s' = [s EXCEPT !.sessions[p] = 2,
       !.readiness[p] = [keyboard |-> FALSE, pointer |-> FALSE],
       !.releasing = s.releasing \/ s.nativeOwner = p,
       !.forwarding = IF s.nativeOwner = p THEN FALSE ELSE @]
Connection(p, available) ==
    /\ p \in Peers /\ available \in BOOLEAN
    /\ s' = [s EXCEPT !.connected[p] = available,
       !.releasing = s.releasing \/ (s.nativeOwner = p /\ ~available),
       !.forwarding = IF s.nativeOwner = p /\ ~available THEN FALSE ELSE @]
ReleaseAvailability(available) ==
    /\ s.releasing /\ available \in BOOLEAN
    /\ s' = [s EXCEPT !.nativeReleaseAvailable = available]
Drop(i) == /\ i \in 1..Len(s.network) /\ s' = [s EXCEPT !.network = Remove(@, i)]
\* Separate copies survive independent delivery, loss and reordering of any kind.
Duplicate(i) == /\ i \in 1..Len(s.network) /\ Len(s.network) < MaxMessages
                /\ s' = [s EXCEPT !.network = Append(@, s.network[i])]
Tick ==
    /\ s.timer > 0 \/ s.hubIntentTimer > 0 \/ \E p \in Peers : s.returnTimer[p] > 0
    /\ s' = [s EXCEPT !.timer = IF @ > 0 THEN @ - 1 ELSE @,
       !.hubIntentTimer = IF @ > 0 THEN @ - 1 ELSE @,
       !.hubIntent = IF s.hubIntentTimer = 1 THEN "none" ELSE @,
       !.returnTimer = [p \in Peers |-> IF s.returnTimer[p] > 0 THEN s.returnTimer[p] - 1 ELSE 0],
       !.returnIntent = [p \in Peers |-> IF s.returnTimer[p] = 1 THEN "none" ELSE s.returnIntent[p]]]
Expire == /\ s.timer = 0 /\ s.phase \in {"waking", "command", "verify", "grant", "active"}
          /\ Failure

SystemNext ==
    \/ (\E p \in Peers : HubContact(p) \/ HubRetreat(p) \/ Request(p)
                            \/ RegisterReturn(p) \/ RetryReturn(p) \/ Restart(p) \/ BackendRestart(p)
                            \/ ReceiverReleased(p) \/ CenterPosted(p) \/ NativeCenterCompleted(p)
                            \/ EnterAckSent(p) \/ EnterFailed(p) \/ MapNativeContact(p)
                            \/ ConsumeContact(p) \/ SendReturn(p))
    \/ (\E p \in Peers, kind \in {"contact", "retreat"} : ProduceNative(p, kind))
    \/ (\E p \in Peers, k \in BOOLEAN, pt \in BOOLEAN : Readiness(p, k, pt))
    \/ (\E p \in Peers, available \in BOOLEAN : Connection(p, available))
    \/ (\E available \in BOOLEAN : ReleaseAvailability(available))
    \/ (\E e \in Episodes, h \in Hosts : Observe(e, h))
    \/ (\E i \in 1..Len(s.network) : ReceiveEnter(i) \/ ReceiveAck(i) \/ ReceiveReturn(i)
                               \/ ReceiveLeave(i) \/ ReceiveLeaveAck(i) \/ ReceiveRenew(i)
                               \/ ReceiveInput(i) \/ ReceiveReleaseAck(i)
                               \/ Drop(i) \/ Duplicate(i))
    \/ (\E h \in Hosts : ManualTV(h)) \/ ObserveManualTV
    \/ WakeReady \/ CommandAck \/ Grant \/ NativeGrab \/ HubCommit \/ SendEnter \/ RetryEnter \/ DaemonCommit
    \/ NativeRelease \/ NativeCaptureReported \/ ConfirmAlreadyLocal
    \/ SendLeave \/ LeaveSendFailed \/ ServiceReleased
    \/ SendReleaseAck
    \/ QueueRenew \/ QueueInput \/ FallbackAck \/ FallbackObserved \/ TVReconnect \/ TVDisconnect
    \/ Failure \/ Tick \/ Expire \/ UNCHANGED s
Next == SystemNext /\ UNCHANGED pc

\* Safety has no fairness assumptions. Idle/stable input is explicit stuttering;
\* therefore CHECK_DEADLOCK covers relation totality, not ownership progress.
Spec == Init /\ [][Next]_vars

NoStaleNativeMapping == ~s.badNative
NoStaleServiceReturn == ~s.badService
NoStaleWireReturn == ~s.badWire
NoStaleLeave == ~s.badLeave
NoStaleRenewal == ~s.badRenew
NoStaleForwarding == ~s.badForward
NoEarlyCenterAck == ~s.badCenter
NoStaleInput == ~s.badInput
NoStaleCenterCompletion == ~s.badLateCenter
LocalBeforeFallbackCompletes == s.phase = "idle" => s.nativeOwner = "linux"
ForwardingHasOwner == s.forwarding => s.nativeOwner \in Peers /\ ~s.releasing
NoReturnWitness == ~s.sawReturn
NoReentryWitness == ~s.sawReentry
NoOtherPeerWitness == ~s.sawOtherPeer

\* Safety-only quotient. These six fields feed only themselves or witness
\* diagnostics, never an enabledness guard or a configured safety obligation.
\* Keyboard/pointer readiness is read only as their conjunction by Ready;
\* Readiness assigns both flags independently in one action, and BackendRestart
\* sets both false. Thus every member has the same projected successors.
\* Release serials are hidden only while their associated command/retry is
\* absent. Every action making that command live assigns its serial afresh;
\* an Ack for an absent retry leaves retry=0 regardless of the old serial.
\* Unused grant/observation epochs and completed gesture targets are similarly
\* hidden outside the guards that read them. Fresh preparation resets them.
\* A centered epoch matters only to an entered visit or an acknowledging Enter;
\* synchronous centering assigns it before either can become visible.
\* Do NOT use this view with the witness predicates or liveness configurations.
SafetyView == <<pc,
    [field \in DOMAIN s \ {"daemonOwner", "returnEpoch", "previousTarget",
                            "sawReturn", "sawReentry", "sawOtherPeer"} |->
       CASE field = "readiness" ->
              [p \in Peers |-> s.readiness[p].keyboard /\ s.readiness[p].pointer]
         [] field = "serviceSerial" ->
              [p \in Peers |-> IF s.serviceReturn[p] = Empty THEN 0 ELSE s.serviceSerial[p]]
         [] field = "retrySerial" ->
              [p \in Peers |-> IF s.retry[p] = 0 THEN 0 ELSE s.retrySerial[p]]
         [] field = "pendingAckSerial" -> IF s.pendingReleaseAck = Empty THEN 0 ELSE s.pendingAckSerial
         [] field = "grantEpoch" -> IF s.phase = "grant" THEN s.grantEpoch ELSE 0
         [] field = "verifiedEpoch" -> IF s.phase = "verify" THEN s.verifiedEpoch ELSE 0
         [] field = "hubIntentPeer" -> IF s.hubIntent = "none" THEN "linux" ELSE s.hubIntentPeer
         [] field = "target" -> IF s.phase = "idle" /\ s.nativeOwner = "linux" THEN "linux" ELSE s.target
         [] field = "centered" -> [p \in Peers |->
              IF s.entered[p] # 0 \/ s.enterPC[p] = "acknowledging" THEN s.centered[p] ELSE 0]
         [] OTHER -> s[field]]>>
ProjectionFacts ==
    /\ (s.phase = "grant" => s.grantEpoch = s.epoch)
    /\ (s.phase \in {"waking", "command"} => s.verifiedEpoch = 0)

\* Witnesses are explicit source-action schedules from Init, never invented
\* boundary states. They check reachability/property wiring, NOT all SystemNext
\* interleavings. pc is a driver only and stays zero in the unrestricted Spec.
WitnessPeer == "mac"
WindowsWitnessPeer == "windows"
OtherWitnessPeer == CHOOSE p \in Peers : p # WitnessPeer
Drive(A) == (A /\ pc' = pc + 1) \/ (NativeCaptureReported /\ UNCHANGED pc)
EpisodeSteps(n, p, e, i) ==
    CASE pc = n      -> HubContact(p)
      [] pc = n + 1  -> HubRetreat(p)
      [] pc = n + 2  -> HubContact(p)
      [] pc = n + 3  -> Request(p)
      [] pc = n + 4  -> CommandAck
      [] pc = n + 5  -> Observe(e, p)
      [] pc = n + 6  -> Grant
      [] pc = n + 7  -> NativeGrab
      [] pc = n + 8  -> HubCommit
      [] pc = n + 9  -> DaemonCommit
      [] pc = n + 10 -> SendEnter
      [] pc = n + 11 -> ReceiveEnter(i)
      [] pc = n + 12 -> ReceiverReleased(p)
      [] pc = n + 13 -> CenterPosted(p)
      [] pc = n + 14 -> NativeCenterCompleted(p)
      [] pc = n + 15 -> EnterAckSent(p)
      [] pc = n + 16 -> RegisterReturn(p)
      [] pc = n + 17 -> ReceiveAck(i)
      [] OTHER -> FALSE
ReturnIntentSteps(n) ==
    CASE pc = n     -> ProduceNative(WitnessPeer, "contact")
      [] pc = n + 1 -> MapNativeContact(WitnessPeer)
      [] pc = n + 2 -> ConsumeContact(WitnessPeer)
      [] pc = n + 3 -> ProduceNative(WitnessPeer, "retreat")
      [] pc = n + 4 -> MapNativeContact(WitnessPeer)
      [] pc = n + 5 -> ConsumeContact(WitnessPeer)
      [] pc = n + 6 -> ProduceNative(WitnessPeer, "contact")
      [] pc = n + 7 -> MapNativeContact(WitnessPeer)
      [] pc = n + 8 -> ConsumeContact(WitnessPeer)
      [] OTHER -> FALSE
\* The implemented wire has no Leave acknowledgment. Preserve the old driver
\* step as stuttering for that mode, without inventing a production packet.
DiscardLeaveReply(i) == IF ReceiptProtocol THEN UNCHANGED s ELSE Drop(i)
CleanupSteps(n, i) ==
    CASE pc = n     -> Failure
      [] pc = n + 1 -> NativeRelease
      [] pc = n + 2 -> SendLeave
      [] pc = n + 3 -> ServiceReleased
      [] pc = n + 4 -> ReceiveLeave(i)
      [] pc = n + 5 -> RegisterReturn(WitnessPeer)
      [] pc = n + 6 -> DiscardLeaveReply(i)
      [] pc = n + 7 -> FallbackAck
      [] pc = n + 8 -> FallbackObserved
      [] OTHER -> FALSE
NativeWitnessNext ==
    \/ Drive(EpisodeSteps(0, WitnessPeer, 1, 1)
          \/ (pc = 18 /\ ProduceNative(WitnessPeer, "contact"))
          \/ CleanupSteps(19, 1) \/ EpisodeSteps(28, WitnessPeer, 2, 1)
          \/ (pc = 46 /\ MapNativeContact(WitnessPeer)))
    \/ (pc = 47 /\ UNCHANGED vars)
ServiceWitnessNext ==
    \/ Drive(EpisodeSteps(0, WitnessPeer, 1, 1) \/ ReturnIntentSteps(18)
          \/ CleanupSteps(27, 1) \/ EpisodeSteps(36, WitnessPeer, 2, 1)
          \/ (pc = 54 /\ SendReturn(WitnessPeer)))
    \/ (pc = 55 /\ UNCHANGED vars)
WireWitnessNext(p) ==
    \/ Drive(EpisodeSteps(0, WitnessPeer, 1, 1) \/ ReturnIntentSteps(18)
          \/ (pc = 27 /\ SendReturn(WitnessPeer)) \/ CleanupSteps(28, 2)
          \/ EpisodeSteps(37, p, 2, 2) \/ (pc = 55 /\ ReceiveReturn(1)))
    \/ (pc = 56 /\ UNCHANGED vars)
DelayedWitnessNext(kind) ==
    \/ Drive(EpisodeSteps(0, WitnessPeer, 1, 1)
          \/ (pc = 18 /\ IF kind = "Input" THEN QueueInput ELSE QueueRenew)
          \/ CleanupSteps(19, 2) \/ EpisodeSteps(28, WitnessPeer, 2, 2)
          \/ (pc = 46 /\ IF kind = "Input" THEN ReceiveInput(1) ELSE ReceiveRenew(1)))
    \/ (pc = 47 /\ UNCHANGED vars)
LeaveWitnessNext ==
    \/ Drive(EpisodeSteps(0, WitnessPeer, 1, 1)
          \/ (pc = 18 /\ Failure) \/ (pc = 19 /\ NativeRelease)
          \/ (pc = 20 /\ SendLeave) \/ (pc = 21 /\ ServiceReleased)
          \/ (pc = 22 /\ Duplicate(1)) \/ (pc = 23 /\ ReceiveLeave(2))
          \/ (pc = 24 /\ DiscardLeaveReply(2)) \/ (pc = 25 /\ RegisterReturn(WitnessPeer))
          \/ (pc = 26 /\ FallbackAck) \/ (pc = 27 /\ FallbackObserved)
          \/ EpisodeSteps(28, WitnessPeer, 2, 2) \/ (pc = 46 /\ ReceiveLeave(1)))
    \/ (pc = 47 /\ UNCHANGED vars)
AckWitnessNext ==
    \/ Drive((pc < 17 /\ EpisodeSteps(0, WitnessPeer, 1, 1))
          \/ (pc = 17 /\ Duplicate(1)) \/ (pc = 18 /\ ReceiveAck(1))
          \/ CleanupSteps(19, 2) \/ EpisodeSteps(28, WitnessPeer, 2, 2)
          \/ (pc = 46 /\ ReceiveAck(1)))
    \/ (pc = 47 /\ UNCHANGED vars)
LostLeaveWitnessNext ==
    \/ Drive(EpisodeSteps(0, WitnessPeer, 1, 1)
          \/ (pc = 18 /\ Failure) \/ (pc = 19 /\ NativeRelease)
          \/ (pc = 20 /\ LeaveSendFailed) \/ (pc = 21 /\ ServiceReleased)
          \/ (pc = 22 /\ FallbackAck) \/ (pc = 23 /\ FallbackObserved)
          \/ (pc <= 35 /\ EpisodeSteps(24, WitnessPeer, 2, 1))
          \/ (Strict /\ pc >= 36 /\ EpisodeSteps(24, WitnessPeer, 2, 1))
          \/ (~Strict /\ pc = 36 /\ ReceiveAck(1))
          \/ (~Strict /\ pc \in 37..41 /\ UNCHANGED s))
    \/ (pc = 42 /\ UNCHANGED vars)
NativeWitnessSpec == Init /\ [][NativeWitnessNext]_vars
ServiceWitnessSpec == Init /\ [][ServiceWitnessNext]_vars
WireWitnessSpec == Init /\ [][WireWitnessNext(WitnessPeer)]_vars
OtherPeerWitnessSpec == Init /\ [][WireWitnessNext(OtherWitnessPeer)]_vars
InputWitnessSpec == Init /\ [][DelayedWitnessNext("Input")]_vars
RenewWitnessSpec == Init /\ [][DelayedWitnessNext("Renew")]_vars
LeaveWitnessSpec == Init /\ [][LeaveWitnessNext]_vars
AckWitnessSpec == Init /\ [][AckWitnessNext]_vars
LostLeaveWitnessSpec == Init /\ [][LostLeaveWitnessNext]_vars
NoCompletedWitness == pc < 47

\* These schedules exercise the independently owned peer state and native
\* work which survives cancellation of its requester. They remain witnesses,
\* not restrictions used by the unrestricted Spec.
OverlapWitnessNext ==
    \/ Drive((pc < 14 /\ EpisodeSteps(0, "mac", 1, 1))
        \/ (pc = 14 /\ Failure) \/ (pc = 15 /\ NativeRelease)
        \/ (pc = 16 /\ LeaveSendFailed) \/ (pc = 17 /\ ServiceReleased)
        \/ (pc = 18 /\ FallbackAck) \/ (pc = 19 /\ FallbackObserved)
        \/ (pc >= 20 /\ pc < 34 /\ EpisodeSteps(20, "windows", 2, 1)))
    \/ (pc = 34 /\ UNCHANGED vars)
OverlapWitnessSpec == Init /\ [][OverlapWitnessNext]_vars
NoConcurrentPeerHandoffs == ~(s.pendingEnter["mac"] # Empty /\ s.pendingEnter["windows"] # Empty)
LateCenterWitnessNext ==
    \/ Drive((pc < 14 /\ EpisodeSteps(0, "mac", 1, 1))
        \/ (pc = 14 /\ EnterFailed("mac"))
        \/ (pc = 15 /\ NativeCenterCompleted("mac")))
    \/ (pc = 16 /\ UNCHANGED vars)
LateCenterWitnessSpec == Init /\ [][LateCenterWitnessNext]_vars
ReturnWitnessNext ==
    \/ Drive(EpisodeSteps(0, WitnessPeer, 1, 1) \/ ReturnIntentSteps(18)
        \/ (pc = 27 /\ SendReturn(WitnessPeer)) \/ (pc = 28 /\ ReceiveReturn(1))
        \/ (pc = 29 /\ NativeRelease) \/ (pc = 30 /\ SendLeave)
        \/ (pc = 31 /\ ServiceReleased) \/ (pc = 32 /\ ReceiveLeave(1))
        \/ (pc = 33 /\ RegisterReturn(WitnessPeer)) \/ (pc = 34 /\ DiscardLeaveReply(1))
        \/ (pc = 35 /\ SendReleaseAck) \/ (pc = 36 /\ ReceiveReleaseAck(1))
        \/ (pc = 37 /\ FallbackAck) \/ (pc = 38 /\ FallbackObserved))
    \/ (pc = 39 /\ UNCHANGED vars)
ReturnWitnessSpec == Init /\ [][ReturnWitnessNext]_vars
NoCompletedReturn == ~(pc = 39 /\ s.nativeOwner = "linux" /\ s.tvObserved = "linux"
                        /\ s.retry[WitnessPeer] = 0 /\ s.registration[WitnessPeer] = 0)
EarlyCenterWitnessNext ==
    \/ Drive((pc < 14 /\ EpisodeSteps(0, WitnessPeer, 1, 1))
        \/ (pc = 14 /\ EnterAckSent(WitnessPeer)))
    \/ (pc = 15 /\ UNCHANGED vars)
EarlyCenterWitnessSpec == Init /\ [][EarlyCenterWitnessNext]_vars

\* Separate quiescent recovery contract: no new requests, manual TV changes,
\* disconnects, or further native failures. TV/native availability can initially
\* be false; eventual recovery/completion of the named actions is weakly fair.
\* No fairness/delivery assumption is made for network cleanup.
RecoveryInit ==
    /\ pc = 0
    /\ \E p \in Peers, tv \in BOOLEAN, native \in BOOLEAN :
       s = [InitialRecord EXCEPT !.epoch = 1, !.target = p, !.phase = "deferred",
            !.nativeConfirmed = FALSE,
            !.nativeOwner = p, !.daemonOwner = "linux", !.releasing = TRUE,
            !.fallback = TRUE, !.tvAvailable = tv, !.nativeReleaseAvailable = native,
            !.tvActual = p, !.tvObserved = p, !.previousTarget = p]
UngrabbedRecoveryInit ==
    /\ pc = 0
    /\ s = [InitialRecord EXCEPT !.epoch = 1, !.target = "mac", !.phase = "fallback_command",
             !.nativeConfirmed = FALSE, !.fallback = TRUE, !.tvActual = "mac", !.tvObserved = "mac"]
NativeRecovers == /\ ~s.nativeReleaseAvailable
                  /\ s' = [s EXCEPT !.nativeReleaseAvailable = TRUE]
RecoveryNext ==
    /\ NativeRelease \/ NativeCaptureReported \/ ConfirmAlreadyLocal
         \/ SendLeave \/ LeaveSendFailed \/ ServiceReleased \/ FallbackAck \/ FallbackObserved
         \/ TVReconnect \/ NativeRecovers \/ UNCHANGED s
    /\ UNCHANGED pc
RecoverySpec == RecoveryInit /\ [][RecoveryNext]_vars
    /\ WF_vars(NativeRecovers /\ UNCHANGED pc)
    /\ WF_vars(NativeRelease /\ UNCHANGED pc)
    /\ WF_vars(NativeCaptureReported /\ UNCHANGED pc)
    /\ WF_vars(ConfirmAlreadyLocal /\ UNCHANGED pc)
    /\ WF_vars(TVReconnect /\ UNCHANGED pc)
    /\ WF_vars((SendLeave \/ LeaveSendFailed) /\ UNCHANGED pc)
    /\ WF_vars(ServiceReleased /\ UNCHANGED pc)
    /\ WF_vars(FallbackAck /\ UNCHANGED pc)
    /\ WF_vars(FallbackObserved /\ UNCHANGED pc)
RecoveryCompletes == <> (s.phase = "idle" /\ s.nativeOwner = "linux")
=============================================================================
