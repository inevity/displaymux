use crate::{
    ActorCommand, ActorEvent, ActorPayload, ApplyResult, AuthoritySessionId, AuthorityState,
    ClipboardPayload, ClipboardReason, HandoffEnvelope, HandoffId, HostId, NativeGeneration,
    OperationResult, OwnershipEpoch, OwnershipToken, PrepareResult, ProcessSessionId, SnapshotId,
    StagedSnapshot, WireMessage,
};

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct PeerPreparation {
    pub handoff: HandoffEnvelope,
    pub baseline_generation: Option<NativeGeneration>,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub enum PeerCommand {
    Actor(ActorCommand),
    SendControl(WireMessage),
    SendPayload(WireMessage),
}

#[derive(Debug)]
pub struct PeerCoordinator {
    local_host: HostId,
    server_host: HostId,
    process_session_id: ProcessSessionId,
    max_bytes: usize,
    authority_state: Option<AuthorityState>,
    preparation: Option<PeerPreparation>,
}

impl PeerCoordinator {
    pub fn new(
        local_host: HostId,
        server_host: HostId,
        process_session_id: ProcessSessionId,
        max_bytes: usize,
    ) -> Self {
        Self {
            local_host,
            server_host,
            process_session_id,
            max_bytes,
            authority_state: None,
            preparation: None,
        }
    }

    pub fn local_host(&self) -> &HostId {
        &self.local_host
    }

    pub fn server_host(&self) -> &HostId {
        &self.server_host
    }

    pub fn authority_state(&self) -> Option<&AuthorityState> {
        self.authority_state.as_ref()
    }

    pub fn preparation(&self) -> Option<&PeerPreparation> {
        self.preparation.as_ref()
    }

    pub fn actor_initial_token(&self) -> OwnershipToken {
        self.authority_state
            .as_ref()
            .map(|state| state.current_token.clone())
            .unwrap_or_else(|| OwnershipToken {
                authority_session_id: AuthoritySessionId::new(0),
                ownership_epoch: OwnershipEpoch::new(0),
                owner_host_id: self.server_host.clone(),
            })
    }

    pub fn on_actor_unavailable(&mut self) {
        self.preparation = None;
    }

    pub fn capture_provisional(&self) -> Result<Vec<PeerCommand>, ClipboardReason> {
        let Some(state) = self.authority_state.as_ref() else {
            return Err(ClipboardReason::StaleOwnerToken);
        };
        if state.current_token.owner_host_id != self.local_host {
            return Err(ClipboardReason::StaleOwnerToken);
        }
        Ok(vec![PeerCommand::Actor(ActorCommand::CaptureProvisional {
            source_token: state.current_token.clone(),
            max_bytes: self.max_bytes,
        })])
    }

    pub fn server_disconnected(&mut self, host_id: &HostId) -> Vec<PeerCommand> {
        if *host_id != self.server_host {
            return Vec::new();
        }
        let handoff_id = self
            .authority_state
            .as_ref()
            .and_then(|state| state.active_handoff.as_ref())
            .map(|handoff| handoff.handoff_id)
            .or_else(|| {
                self.preparation
                    .as_ref()
                    .map(|prep| prep.handoff.handoff_id)
            });
        self.authority_state = None;
        self.preparation = None;
        handoff_id
            .map(|handoff_id| vec![PeerCommand::Actor(ActorCommand::CancelHandoff { handoff_id })])
            .unwrap_or_default()
    }

    pub fn handle_wire_message(&mut self, message: WireMessage) -> Vec<PeerCommand> {
        match message {
            WireMessage::AuthorityState(state) => self.accept_authority_state(state),
            WireMessage::PrepareTarget(handoff) => {
                self.preparation = Some(PeerPreparation {
                    handoff: handoff.clone(),
                    baseline_generation: None,
                });
                vec![PeerCommand::Actor(ActorCommand::PrepareTarget {
                    handoff_id: handoff.handoff_id,
                    target_token: handoff.target_token,
                })]
            }
            WireMessage::OwnershipActivated(handoff) => {
                if let Some(state) = self.authority_state.as_mut() {
                    state.current_token = handoff.target_token.clone();
                    state.active_handoff = Some(handoff.clone());
                }
                vec![PeerCommand::Actor(ActorCommand::ActivateTarget {
                    handoff_id: handoff.handoff_id,
                    target_token: handoff.target_token,
                })]
            }
            WireMessage::SnapshotDeliver(payload) => self.stage_delivered_snapshot(payload),
            WireMessage::CancelHandoff(handoff_id) => {
                if self
                    .preparation
                    .as_ref()
                    .is_some_and(|prep| prep.handoff.handoff_id == handoff_id)
                {
                    self.preparation = None;
                }
                if let Some(state) = self.authority_state.as_mut() {
                    if state
                        .active_handoff
                        .as_ref()
                        .is_some_and(|handoff| handoff.handoff_id == handoff_id)
                    {
                        state.active_handoff = None;
                    }
                }
                vec![PeerCommand::Actor(ActorCommand::CancelHandoff {
                    handoff_id,
                })]
            }
            WireMessage::ClipboardHello(_)
            | WireMessage::PrepareResult(_)
            | WireMessage::SnapshotOffer(_)
            | WireMessage::ApplyResult(_)
            | WireMessage::ProtocolError(_) => Vec::new(),
        }
    }

    pub fn handle_actor_event(
        &mut self,
        command: &ActorCommand,
        event: ActorEvent,
    ) -> Vec<PeerCommand> {
        match event {
            ActorEvent::Prepared {
                handoff_id,
                target_token,
                process_session_id,
                baseline_generation,
            } => {
                let handoff = match self.preparation.as_mut() {
                    Some(preparation)
                        if preparation.handoff.handoff_id == handoff_id
                            && preparation.handoff.target_token == target_token
                            && preparation.handoff.target_process_session_id
                                == process_session_id =>
                    {
                        preparation.baseline_generation = Some(baseline_generation);
                        Some(preparation.handoff.clone())
                    }
                    _ => None,
                };
                handoff
                    .map(|handoff| {
                        vec![self.prepare_result_command(
                            &handoff,
                            Some(baseline_generation),
                            OperationResult::Completed,
                        )]
                    })
                    .unwrap_or_default()
            }
            ActorEvent::Captured {
                handoff_id,
                snapshot_id,
                ..
            } => vec![PeerCommand::Actor(ActorCommand::PublishSnapshot {
                handoff_id,
                snapshot_id,
            })],
            ActorEvent::Applied(identity) => {
                let handoff = self.handoff(identity.handoff_id);
                if self
                    .preparation
                    .as_ref()
                    .is_some_and(|prep| prep.handoff.handoff_id == identity.handoff_id)
                {
                    self.preparation = None;
                }
                handoff
                    .map(|handoff| {
                        vec![self.apply_result_command(
                            &handoff,
                            identity.snapshot_id,
                            OperationResult::Completed,
                        )]
                    })
                    .unwrap_or_default()
            }
            ActorEvent::Skipped { handoff_id, reason }
            | ActorEvent::BackendUnavailable { handoff_id, reason } => {
                let Some(handoff_id) = handoff_id else {
                    return Vec::new();
                };
                self.skip_for_command(command, handoff_id, reason)
            }
            ActorEvent::AuthoritySynchronized { .. }
            | ActorEvent::Generation(_)
            | ActorEvent::ProvisionalCaptured { .. }
            | ActorEvent::Activated { .. }
            | ActorEvent::Staged { .. }
            | ActorEvent::Published { .. }
            | ActorEvent::Canceled { .. }
            | ActorEvent::Shutdown => Vec::new(),
        }
    }

    pub fn actor_command_failed(
        &mut self,
        command: &ActorCommand,
        reason: ClipboardReason,
    ) -> Vec<PeerCommand> {
        let handoff_id = match command {
            ActorCommand::PrepareTarget { handoff_id, .. }
            | ActorCommand::BindProvisional { handoff_id, .. }
            | ActorCommand::PublishSnapshot { handoff_id, .. }
            | ActorCommand::ActivateTarget { handoff_id, .. } => *handoff_id,
            ActorCommand::StageSnapshot(stage) => stage.handoff_id,
            ActorCommand::SynchronizeAuthority { .. }
            | ActorCommand::ObserveGeneration
            | ActorCommand::CaptureSource { .. }
            | ActorCommand::CaptureProvisional { .. }
            | ActorCommand::CancelHandoff { .. }
            | ActorCommand::Shutdown => return Vec::new(),
        };
        self.skip_for_command(command, handoff_id, reason)
    }

    pub fn handle_actor_payload(&self, payload: ActorPayload) -> Vec<PeerCommand> {
        let Some(handoff) = self.handoff(payload.handoff_id) else {
            return Vec::new();
        };
        if handoff.source_token != payload.source_token
            || handoff.source_process_session_id != self.process_session_id
            || payload.snapshot_id.source_process_session_id != self.process_session_id
        {
            return Vec::new();
        }
        vec![PeerCommand::SendPayload(WireMessage::SnapshotOffer(
            ClipboardPayload {
                handoff,
                snapshot_id: payload.snapshot_id,
                data: payload.data,
            },
        ))]
    }

    fn accept_authority_state(&mut self, state: AuthorityState) -> Vec<PeerCommand> {
        let active_handoff = state.active_handoff.clone();
        let current_token = state.current_token.clone();
        if self.authority_state.as_ref().is_some_and(|previous| {
            previous.current_token.authority_session_id != current_token.authority_session_id
        }) {
            self.preparation = None;
        }
        self.authority_state = Some(state);
        let mut commands = vec![PeerCommand::Actor(ActorCommand::SynchronizeAuthority {
            current_token,
        })];
        if let Some(handoff) = active_handoff {
            if handoff.source_token.owner_host_id == self.local_host {
                commands.push(PeerCommand::Actor(ActorCommand::BindProvisional {
                    handoff_id: handoff.handoff_id,
                    source_token: handoff.source_token,
                }));
            }
        }
        commands
    }

    fn stage_delivered_snapshot(&self, payload: ClipboardPayload) -> Vec<PeerCommand> {
        let baseline_generation = match self.preparation.as_ref() {
            Some(preparation)
                if preparation.handoff.handoff_id == payload.handoff.handoff_id
                    && preparation.handoff.target_token == payload.handoff.target_token =>
            {
                preparation.baseline_generation
            }
            _ => None,
        };
        let Some(baseline_generation) = baseline_generation else {
            return Vec::new();
        };
        vec![PeerCommand::Actor(ActorCommand::StageSnapshot(
            StagedSnapshot {
                handoff_id: payload.handoff.handoff_id,
                snapshot_id: payload.snapshot_id,
                target_token: payload.handoff.target_token,
                target_process_session_id: payload.handoff.target_process_session_id,
                baseline_generation,
                data: payload.data,
            },
        ))]
    }

    fn skip_for_command(
        &mut self,
        command: &ActorCommand,
        handoff_id: HandoffId,
        reason: ClipboardReason,
    ) -> Vec<PeerCommand> {
        match command {
            ActorCommand::PrepareTarget { .. } => {
                let handoff = self.handoff(handoff_id);
                if self
                    .preparation
                    .as_ref()
                    .is_some_and(|prep| prep.handoff.handoff_id == handoff_id)
                {
                    self.preparation = None;
                }
                handoff
                    .map(|handoff| {
                        vec![self.prepare_result_command(
                            &handoff,
                            None,
                            OperationResult::Skipped(reason),
                        )]
                    })
                    .unwrap_or_default()
            }
            ActorCommand::StageSnapshot(stage) => self
                .handoff(handoff_id)
                .map(|handoff| {
                    vec![self.apply_result_command(
                        &handoff,
                        stage.snapshot_id,
                        OperationResult::Skipped(reason),
                    )]
                })
                .unwrap_or_default(),
            _ => vec![PeerCommand::SendControl(WireMessage::ProtocolError(reason))],
        }
    }

    fn handoff(&self, handoff_id: HandoffId) -> Option<HandoffEnvelope> {
        self.preparation
            .as_ref()
            .map(|preparation| &preparation.handoff)
            .filter(|handoff| handoff.handoff_id == handoff_id)
            .cloned()
            .or_else(|| {
                self.authority_state
                    .as_ref()?
                    .active_handoff
                    .as_ref()
                    .filter(|handoff| handoff.handoff_id == handoff_id)
                    .cloned()
            })
    }

    fn prepare_result_command(
        &self,
        handoff: &HandoffEnvelope,
        baseline_generation: Option<NativeGeneration>,
        result: OperationResult,
    ) -> PeerCommand {
        PeerCommand::SendControl(WireMessage::PrepareResult(PrepareResult {
            handoff_id: handoff.handoff_id,
            target_token: handoff.target_token.clone(),
            target_process_session_id: self.process_session_id,
            baseline_generation,
            result,
        }))
    }

    fn apply_result_command(
        &self,
        handoff: &HandoffEnvelope,
        snapshot_id: SnapshotId,
        result: OperationResult,
    ) -> PeerCommand {
        PeerCommand::SendControl(WireMessage::ApplyResult(ApplyResult {
            handoff_id: handoff.handoff_id,
            target_token: handoff.target_token.clone(),
            target_process_session_id: self.process_session_id,
            snapshot_id,
            post_write_generation: None,
            result,
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{AppliedIdentity, ClipboardData, ClipboardKind, HandoffEpoch, SnapshotSequence};

    const SERVER_PROCESS: ProcessSessionId = ProcessSessionId::new(10);
    const LOCAL_PROCESS: ProcessSessionId = ProcessSessionId::new(40);
    const AUTHORITY_SESSION: AuthoritySessionId = AuthoritySessionId::new(20);

    fn peer() -> PeerCoordinator {
        PeerCoordinator::new(
            HostId::from("mac"),
            HostId::from("linux"),
            LOCAL_PROCESS,
            1024,
        )
    }

    fn token(session: AuthoritySessionId, epoch: u64, owner: &str) -> OwnershipToken {
        OwnershipToken {
            authority_session_id: session,
            ownership_epoch: OwnershipEpoch::new(epoch),
            owner_host_id: HostId::from(owner),
        }
    }

    fn handoff(
        epoch: u64,
        source: (&str, ProcessSessionId),
        target: (&str, ProcessSessionId),
    ) -> HandoffEnvelope {
        HandoffEnvelope {
            handoff_id: HandoffId {
                authority_session_id: AUTHORITY_SESSION,
                handoff_epoch: HandoffEpoch::new(epoch),
            },
            source_token: token(AUTHORITY_SESSION, epoch - 1, source.0),
            source_process_session_id: source.1,
            target_token: token(AUTHORITY_SESSION, epoch, target.0),
            target_process_session_id: target.1,
        }
    }

    fn target_handoff(epoch: u64) -> HandoffEnvelope {
        handoff(epoch, ("linux", SERVER_PROCESS), ("mac", LOCAL_PROCESS))
    }

    fn source_handoff(epoch: u64) -> HandoffEnvelope {
        handoff(epoch, ("mac", LOCAL_PROCESS), ("linux", SERVER_PROCESS))
    }

    fn snapshot_id(process: ProcessSessionId, sequence: u64) -> SnapshotId {
        SnapshotId {
            source_process_session_id: process,
            sequence: SnapshotSequence::new(sequence),
        }
    }

    #[test]
    fn initial_token_defaults_to_server_and_follows_authority_state() {
        let mut peer = peer();
        assert_eq!(
            peer.actor_initial_token(),
            token(AuthoritySessionId::new(0), 0, "linux")
        );

        let state = AuthorityState {
            authority_process_session_id: SERVER_PROCESS,
            current_token: token(AUTHORITY_SESSION, 3, "mac"),
            active_handoff: None,
        };
        let commands = peer.handle_wire_message(WireMessage::AuthorityState(state));
        assert_eq!(
            commands,
            vec![PeerCommand::Actor(ActorCommand::SynchronizeAuthority {
                current_token: token(AUTHORITY_SESSION, 3, "mac"),
            })]
        );
        assert_eq!(
            peer.actor_initial_token(),
            token(AUTHORITY_SESSION, 3, "mac")
        );
    }

    #[test]
    fn authority_state_binds_provisional_only_when_local_host_is_source() {
        let mut peer = peer();
        let outbound = source_handoff(2);
        let commands = peer.handle_wire_message(WireMessage::AuthorityState(AuthorityState {
            authority_process_session_id: SERVER_PROCESS,
            current_token: outbound.source_token.clone(),
            active_handoff: Some(outbound.clone()),
        }));
        assert_eq!(
            commands,
            vec![
                PeerCommand::Actor(ActorCommand::SynchronizeAuthority {
                    current_token: outbound.source_token.clone(),
                }),
                PeerCommand::Actor(ActorCommand::BindProvisional {
                    handoff_id: outbound.handoff_id,
                    source_token: outbound.source_token,
                }),
            ]
        );

        let inbound = target_handoff(3);
        let commands = peer.handle_wire_message(WireMessage::AuthorityState(AuthorityState {
            authority_process_session_id: SERVER_PROCESS,
            current_token: inbound.source_token.clone(),
            active_handoff: Some(inbound.clone()),
        }));
        assert_eq!(
            commands,
            vec![PeerCommand::Actor(ActorCommand::SynchronizeAuthority {
                current_token: inbound.source_token,
            })]
        );
    }

    #[test]
    fn authority_session_change_clears_previous_preparation() {
        let mut peer = peer();
        let handoff = target_handoff(1);
        peer.handle_wire_message(WireMessage::AuthorityState(AuthorityState {
            authority_process_session_id: SERVER_PROCESS,
            current_token: handoff.source_token.clone(),
            active_handoff: None,
        }));
        peer.handle_wire_message(WireMessage::PrepareTarget(handoff));
        assert!(peer.preparation().is_some());

        peer.handle_wire_message(WireMessage::AuthorityState(AuthorityState {
            authority_process_session_id: ProcessSessionId::new(11),
            current_token: token(AuthoritySessionId::new(21), 0, "linux"),
            active_handoff: None,
        }));
        assert!(peer.preparation().is_none());
    }

    #[test]
    fn prepare_deliver_activate_and_apply_complete_target_handoff() {
        let mut peer = peer();
        let handoff = target_handoff(1);

        let prepare_cmds = peer.handle_wire_message(WireMessage::PrepareTarget(handoff.clone()));
        assert_eq!(
            prepare_cmds,
            vec![PeerCommand::Actor(ActorCommand::PrepareTarget {
                handoff_id: handoff.handoff_id,
                target_token: handoff.target_token.clone(),
            })]
        );
        assert!(peer.authority_state().is_none());

        let prepared_cmds = peer.handle_actor_event(
            &ActorCommand::PrepareTarget {
                handoff_id: handoff.handoff_id,
                target_token: handoff.target_token.clone(),
            },
            ActorEvent::Prepared {
                handoff_id: handoff.handoff_id,
                target_token: handoff.target_token.clone(),
                process_session_id: LOCAL_PROCESS,
                baseline_generation: NativeGeneration::new(7),
            },
        );
        assert_eq!(
            prepared_cmds,
            vec![PeerCommand::SendControl(WireMessage::PrepareResult(
                PrepareResult {
                    handoff_id: handoff.handoff_id,
                    target_token: handoff.target_token.clone(),
                    target_process_session_id: LOCAL_PROCESS,
                    baseline_generation: Some(NativeGeneration::new(7)),
                    result: OperationResult::Completed,
                }
            ))]
        );

        let snap = snapshot_id(SERVER_PROCESS, 1);
        let data = ClipboardData::text(b"hello").unwrap();
        let deliver_cmds =
            peer.handle_wire_message(WireMessage::SnapshotDeliver(ClipboardPayload {
                handoff: handoff.clone(),
                snapshot_id: snap,
                data: data.clone(),
            }));
        assert_eq!(
            deliver_cmds,
            vec![PeerCommand::Actor(ActorCommand::StageSnapshot(
                StagedSnapshot {
                    handoff_id: handoff.handoff_id,
                    snapshot_id: snap,
                    target_token: handoff.target_token.clone(),
                    target_process_session_id: LOCAL_PROCESS,
                    baseline_generation: NativeGeneration::new(7),
                    data,
                }
            ))]
        );

        let activate_cmds =
            peer.handle_wire_message(WireMessage::OwnershipActivated(handoff.clone()));
        assert_eq!(
            activate_cmds,
            vec![PeerCommand::Actor(ActorCommand::ActivateTarget {
                handoff_id: handoff.handoff_id,
                target_token: handoff.target_token.clone(),
            })]
        );

        let applied_cmds = peer.handle_actor_event(
            &ActorCommand::ActivateTarget {
                handoff_id: handoff.handoff_id,
                target_token: handoff.target_token.clone(),
            },
            ActorEvent::Applied(AppliedIdentity {
                handoff_id: handoff.handoff_id,
                snapshot_id: snap,
            }),
        );
        assert_eq!(
            applied_cmds,
            vec![PeerCommand::SendControl(WireMessage::ApplyResult(
                ApplyResult {
                    handoff_id: handoff.handoff_id,
                    target_token: handoff.target_token,
                    target_process_session_id: LOCAL_PROCESS,
                    snapshot_id: snap,
                    post_write_generation: None,
                    result: OperationResult::Completed,
                }
            ))]
        );
        assert!(peer.preparation().is_none());
    }

    #[test]
    fn ownership_activated_updates_existing_authority_state() {
        let mut peer = peer();
        let handoff = target_handoff(1);
        peer.handle_wire_message(WireMessage::AuthorityState(AuthorityState {
            authority_process_session_id: SERVER_PROCESS,
            current_token: handoff.source_token.clone(),
            active_handoff: None,
        }));

        peer.handle_wire_message(WireMessage::OwnershipActivated(handoff.clone()));

        let state = peer.authority_state().unwrap();
        assert_eq!(state.current_token, handoff.target_token);
        assert_eq!(state.active_handoff, Some(handoff));
    }

    #[test]
    fn snapshot_deliver_is_ignored_without_matching_prepared_baseline() {
        let mut peer = peer();
        let handoff = target_handoff(1);
        let payload = ClipboardPayload {
            handoff: handoff.clone(),
            snapshot_id: snapshot_id(SERVER_PROCESS, 1),
            data: ClipboardData::text(b"hello").unwrap(),
        };

        assert!(
            peer.handle_wire_message(WireMessage::SnapshotDeliver(payload.clone()))
                .is_empty()
        );

        peer.handle_wire_message(WireMessage::PrepareTarget(handoff));
        // Baseline generation not recorded yet.
        assert!(
            peer.handle_wire_message(WireMessage::SnapshotDeliver(payload))
                .is_empty()
        );
    }

    #[test]
    fn cancel_handoff_clears_only_matching_preparation() {
        let mut peer = peer();
        let first = target_handoff(1);
        let second = target_handoff(2);
        peer.handle_wire_message(WireMessage::PrepareTarget(second.clone()));

        let cmds = peer.handle_wire_message(WireMessage::CancelHandoff(first.handoff_id));
        assert_eq!(
            cmds,
            vec![PeerCommand::Actor(ActorCommand::CancelHandoff {
                handoff_id: first.handoff_id,
            })]
        );
        assert_eq!(
            peer.preparation().map(|prep| prep.handoff.handoff_id),
            Some(second.handoff_id)
        );

        peer.handle_wire_message(WireMessage::CancelHandoff(second.handoff_id));
        assert!(peer.preparation().is_none());
    }

    #[test]
    fn capture_provisional_and_source_payload_offer_paths() {
        let mut peer = peer();
        assert_eq!(
            peer.capture_provisional(),
            Err(ClipboardReason::StaleOwnerToken)
        );

        let outbound = source_handoff(2);
        peer.handle_wire_message(WireMessage::AuthorityState(AuthorityState {
            authority_process_session_id: SERVER_PROCESS,
            current_token: outbound.source_token.clone(),
            active_handoff: Some(outbound.clone()),
        }));
        assert_eq!(
            peer.capture_provisional(),
            Ok(vec![PeerCommand::Actor(ActorCommand::CaptureProvisional {
                source_token: outbound.source_token.clone(),
                max_bytes: 1024,
            })])
        );

        let snap = snapshot_id(LOCAL_PROCESS, 1);
        let capture_cmds = peer.handle_actor_event(
            &ActorCommand::BindProvisional {
                handoff_id: outbound.handoff_id,
                source_token: outbound.source_token.clone(),
            },
            ActorEvent::Captured {
                handoff_id: outbound.handoff_id,
                source_token: outbound.source_token.clone(),
                snapshot_id: snap,
                kind: ClipboardKind::Text,
                bytes: 4,
            },
        );
        assert_eq!(
            capture_cmds,
            vec![PeerCommand::Actor(ActorCommand::PublishSnapshot {
                handoff_id: outbound.handoff_id,
                snapshot_id: snap,
            })]
        );

        let data = ClipboardData::text(b"copy").unwrap();
        let offer_cmds = peer.handle_actor_payload(ActorPayload {
            handoff_id: outbound.handoff_id,
            snapshot_id: snap,
            source_token: outbound.source_token.clone(),
            data: data.clone(),
        });
        assert_eq!(
            offer_cmds,
            vec![PeerCommand::SendPayload(WireMessage::SnapshotOffer(
                ClipboardPayload {
                    handoff: outbound.clone(),
                    snapshot_id: snap,
                    data: data.clone(),
                }
            ))]
        );

        // Mismatched snapshot source session is dropped.
        assert!(
            peer.handle_actor_payload(ActorPayload {
                handoff_id: outbound.handoff_id,
                snapshot_id: snapshot_id(SERVER_PROCESS, 1),
                source_token: outbound.source_token,
                data,
            })
            .is_empty()
        );
    }

    #[test]
    fn skip_and_actor_queue_failure_emit_expected_wire_responses() {
        let mut peer = peer();
        let handoff = target_handoff(1);
        peer.handle_wire_message(WireMessage::PrepareTarget(handoff.clone()));

        let prepare_cmd = ActorCommand::PrepareTarget {
            handoff_id: handoff.handoff_id,
            target_token: handoff.target_token.clone(),
        };
        let cmds = peer.actor_command_failed(&prepare_cmd, ClipboardReason::BackendUnavailable);
        assert_eq!(
            cmds,
            vec![PeerCommand::SendControl(WireMessage::PrepareResult(
                PrepareResult {
                    handoff_id: handoff.handoff_id,
                    target_token: handoff.target_token.clone(),
                    target_process_session_id: LOCAL_PROCESS,
                    baseline_generation: None,
                    result: OperationResult::Skipped(ClipboardReason::BackendUnavailable),
                }
            ))]
        );
        assert!(peer.preparation().is_none());

        // StageSnapshot skip/failure emits ApplyResult(Skipped).
        peer.handle_wire_message(WireMessage::PrepareTarget(handoff.clone()));
        let snap = snapshot_id(SERVER_PROCESS, 2);
        let stage_cmd = ActorCommand::StageSnapshot(StagedSnapshot {
            handoff_id: handoff.handoff_id,
            snapshot_id: snap,
            target_token: handoff.target_token.clone(),
            target_process_session_id: LOCAL_PROCESS,
            baseline_generation: NativeGeneration::new(3),
            data: ClipboardData::Empty,
        });
        let stage_cmds = peer.actor_command_failed(&stage_cmd, ClipboardReason::BackendUnavailable);
        assert_eq!(
            stage_cmds,
            vec![PeerCommand::SendControl(WireMessage::ApplyResult(
                ApplyResult {
                    handoff_id: handoff.handoff_id,
                    target_token: handoff.target_token.clone(),
                    target_process_session_id: LOCAL_PROCESS,
                    snapshot_id: snap,
                    post_write_generation: None,
                    result: OperationResult::Skipped(ClipboardReason::BackendUnavailable),
                }
            ))]
        );

        // Other handoff commands emit ProtocolError.
        let activate_cmd = ActorCommand::ActivateTarget {
            handoff_id: handoff.handoff_id,
            target_token: handoff.target_token,
        };
        assert_eq!(
            peer.actor_command_failed(&activate_cmd, ClipboardReason::BackendUnavailable),
            vec![PeerCommand::SendControl(WireMessage::ProtocolError(
                ClipboardReason::BackendUnavailable
            ))]
        );

        // Non-handoff commands emit nothing on queue failure.
        assert!(
            peer.actor_command_failed(
                &ActorCommand::SynchronizeAuthority {
                    current_token: token(AUTHORITY_SESSION, 0, "linux"),
                },
                ClipboardReason::BackendUnavailable,
            )
            .is_empty()
        );
        assert!(
            peer.actor_command_failed(
                &ActorCommand::CancelHandoff {
                    handoff_id: handoff.handoff_id,
                },
                ClipboardReason::BackendUnavailable,
            )
            .is_empty()
        );
    }

    #[test]
    fn server_disconnect_resets_state_and_cancels_active_handoff() {
        let mut peer = peer();
        let handoff = target_handoff(1);
        peer.handle_wire_message(WireMessage::PrepareTarget(handoff.clone()));

        assert!(peer.server_disconnected(&HostId::from("other")).is_empty());
        assert!(peer.preparation().is_some());

        let cmds = peer.server_disconnected(&HostId::from("linux"));
        assert_eq!(
            cmds,
            vec![PeerCommand::Actor(ActorCommand::CancelHandoff {
                handoff_id: handoff.handoff_id,
            })]
        );
        assert!(peer.authority_state().is_none());
        assert!(peer.preparation().is_none());
    }
}
