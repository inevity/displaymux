use input_event::{Event as InputEvent, KeyboardEvent, PointerEvent};
use num_enum::{IntoPrimitive, TryFromPrimitive, TryFromPrimitiveError};
use paste::paste;
use std::{
    fmt::{Debug, Display, Formatter},
    mem::size_of,
};
use thiserror::Error;

/// This wire revision requires ownership identities on every input/control packet.
pub const PROTOCOL_VERSION: u8 = 2;
const MAGIC: [u8; 2] = *b"LM";
const HEADER_SIZE: usize = MAGIC.len() + 2;
const OWNERSHIP_SIZE: usize = 3 * size_of::<u64>();
/// Largest packet: header + ownership + pointer time and two motion deltas.
pub const MAX_EVENT_SIZE: usize =
    HEADER_SIZE + OWNERSHIP_SIZE + size_of::<u32>() + 2 * size_of::<f64>();

/// One visit to a receiving backend, distinct from its transport and release serial.
#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct Ownership {
    pub source_epoch: u64,
    pub receiver_epoch: u64,
    pub lease_epoch: u64,
}

impl Ownership {
    pub fn is_valid(self) -> bool {
        self.source_epoch != 0 && self.receiver_epoch != 0 && self.lease_epoch != 0
    }
}

/// error type for protocol violations
#[derive(Debug, Error)]
pub enum ProtocolError {
    #[error("unsupported wire protocol")]
    UnsupportedProtocol,
    #[error("invalid packet length")]
    InvalidLength,
    #[error("invalid ownership identity")]
    InvalidOwnership,
    /// event type does not exist
    #[error("invalid event id: `{0}`")]
    InvalidEventId(#[from] TryFromPrimitiveError<EventType>),
    /// position type does not exist
    #[error("invalid event id: `{0}`")]
    InvalidPosition(#[from] TryFromPrimitiveError<Position>),
}

/// Position of a client
#[derive(Clone, Copy, Debug, Eq, PartialEq, TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum Position {
    Left,
    Right,
    Top,
    Bottom,
}

impl Display for Position {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        let pos = match self {
            Position::Left => "left",
            Position::Right => "right",
            Position::Top => "top",
            Position::Bottom => "bottom",
        };
        write!(f, "{pos}")
    }
}

/// main lan-mouse protocol event type
#[derive(Clone, Copy, Debug, PartialEq)]
pub enum ProtoEvent {
    /// notify a client that the cursor entered its region at the given position
    /// [`ProtoEvent::Ack`] must name the same ownership visit.
    Enter {
        position: Position,
        ownership: Ownership,
    },
    /// notify a client that the cursor left its region
    Leave { ownership: Ownership },
    /// acknowledge an [`ProtoEvent::Enter`] after receiver preparation completes
    Ack { ownership: Ownership },
    /// Input event
    Input {
        event: InputEvent,
        ownership: Ownership,
    },
    /// Ping event for tracking unresponsive clients.
    /// A client has to respond with [`ProtoEvent::Pong`].
    Ping,
    /// Response to [`ProtoEvent::Ping`]. Receipt proves peer liveness; the
    /// payload summarizes input availability for diagnostics, while
    /// [`ProtoEvent::Readiness`] is authoritative for input-bundle gating.
    Pong(bool),
    /// Build identification, sent after authentication and repeated by the
    /// heartbeat to recover from packet loss. The receiver echoes its build;
    /// a mismatch cannot authorize Enter. `commit` is the eight-byte ASCII
    /// short commit hash from `shadow_rs`'s `SHORT_COMMIT`.
    Hello { commit: [u8; 8] },
    /// Atomic input-path readiness for this process instance.
    /// A peer is controllable only when both capability bits are true and the
    /// session epoch still matches the lease reserved by the sender.
    Readiness {
        keyboard_ready: bool,
        pointer_ready: bool,
        session_epoch: u64,
    },
    /// Ask the current capture owner to release its backend. The receiver
    /// acknowledges this epoch only after backend release completes.
    ReleaseRequest {
        ownership: Ownership,
        release_epoch: u64,
    },
    /// Confirms that the matching release request completed.
    ReleaseAck {
        ownership: Ownership,
        release_epoch: u64,
    },
}

impl Display for ProtoEvent {
    fn fmt(&self, f: &mut Formatter<'_>) -> std::fmt::Result {
        match self {
            ProtoEvent::Enter {
                position,
                ownership,
            } => write!(f, "Enter({position}, {ownership:?})"),
            ProtoEvent::Leave { ownership } => write!(f, "Leave({ownership:?})"),
            ProtoEvent::Ack { ownership } => write!(f, "Ack({ownership:?})"),
            ProtoEvent::Input { event, ownership } => write!(f, "{event} ({ownership:?})"),
            ProtoEvent::Ping => write!(f, "ping"),
            ProtoEvent::Pong(control_ready) => {
                write!(
                    f,
                    "pong: {}",
                    if *control_ready {
                        "input ready"
                    } else {
                        "input unavailable"
                    }
                )
            }
            ProtoEvent::Hello { commit } => {
                let s = std::str::from_utf8(commit).unwrap_or("????????");
                write!(f, "Hello({s})")
            }
            ProtoEvent::Readiness {
                keyboard_ready,
                pointer_ready,
                session_epoch,
            } => write!(
                f,
                "Readiness(keyboard={keyboard_ready}, pointer={pointer_ready}, session={session_epoch})"
            ),
            ProtoEvent::ReleaseRequest {
                ownership,
                release_epoch,
            } => {
                write!(f, "ReleaseRequest({ownership:?}, {release_epoch})")
            }
            ProtoEvent::ReleaseAck {
                ownership,
                release_epoch,
            } => {
                write!(f, "ReleaseAck({ownership:?}, {release_epoch})")
            }
        }
    }
}

#[derive(TryFromPrimitive, IntoPrimitive)]
#[repr(u8)]
pub enum EventType {
    PointerMotion,
    PointerButton,
    PointerAxis,
    PointerAxisValue120,
    KeyboardKey,
    KeyboardModifiers,
    Ping,
    Pong,
    Enter,
    Leave,
    Ack,
    Hello,
    Readiness,
    ReleaseRequest,
    ReleaseAck,
}

impl ProtoEvent {
    fn event_type(&self) -> EventType {
        match self {
            ProtoEvent::Input { event, .. } => match event {
                InputEvent::Pointer(p) => match p {
                    PointerEvent::Motion { .. } => EventType::PointerMotion,
                    PointerEvent::Button { .. } => EventType::PointerButton,
                    PointerEvent::Axis { .. } => EventType::PointerAxis,
                    PointerEvent::AxisDiscrete120 { .. } => EventType::PointerAxisValue120,
                },
                InputEvent::Keyboard(k) => match k {
                    KeyboardEvent::Key { .. } => EventType::KeyboardKey,
                    KeyboardEvent::Modifiers { .. } => EventType::KeyboardModifiers,
                },
            },
            ProtoEvent::Ping => EventType::Ping,
            ProtoEvent::Pong(_) => EventType::Pong,
            ProtoEvent::Enter { .. } => EventType::Enter,
            ProtoEvent::Leave { .. } => EventType::Leave,
            ProtoEvent::Ack { .. } => EventType::Ack,
            ProtoEvent::Hello { .. } => EventType::Hello,
            ProtoEvent::Readiness { .. } => EventType::Readiness,
            ProtoEvent::ReleaseRequest { .. } => EventType::ReleaseRequest,
            ProtoEvent::ReleaseAck { .. } => EventType::ReleaseAck,
        }
    }

    pub fn ownership(&self) -> Option<Ownership> {
        match *self {
            Self::Enter { ownership, .. }
            | Self::Leave { ownership }
            | Self::Ack { ownership }
            | Self::Input { ownership, .. }
            | Self::ReleaseRequest { ownership, .. }
            | Self::ReleaseAck { ownership, .. } => Some(ownership),
            _ => None,
        }
    }
}

impl TryFrom<&[u8]> for ProtoEvent {
    type Error = ProtocolError;

    fn try_from(mut buf: &[u8]) -> Result<Self, Self::Error> {
        if decode_u8(&mut buf)? != MAGIC[0]
            || decode_u8(&mut buf)? != MAGIC[1]
            || decode_u8(&mut buf)? != PROTOCOL_VERSION
        {
            return Err(ProtocolError::UnsupportedProtocol);
        }
        let event_type = decode_u8(&mut buf)?;
        let event_type = EventType::try_from(event_type)?;
        let ownership = match event_type {
            EventType::Ping | EventType::Pong | EventType::Hello | EventType::Readiness => None,
            _ => {
                let ownership = Ownership {
                    source_epoch: decode_u64(&mut buf)?,
                    receiver_epoch: decode_u64(&mut buf)?,
                    lease_epoch: decode_u64(&mut buf)?,
                };
                if !ownership.is_valid() {
                    return Err(ProtocolError::InvalidOwnership);
                }
                Some(ownership)
            }
        };
        let owned = || ownership.expect("ownership-bearing event type");
        let event = match event_type {
            EventType::PointerMotion => Self::Input {
                ownership: owned(),
                event: InputEvent::Pointer(PointerEvent::Motion {
                    time: decode_u32(&mut buf)?,
                    dx: decode_f64(&mut buf)?,
                    dy: decode_f64(&mut buf)?,
                }),
            },
            EventType::PointerButton => Self::Input {
                ownership: owned(),
                event: InputEvent::Pointer(PointerEvent::Button {
                    time: decode_u32(&mut buf)?,
                    button: decode_u32(&mut buf)?,
                    state: decode_u32(&mut buf)?,
                }),
            },
            EventType::PointerAxis => Self::Input {
                ownership: owned(),
                event: InputEvent::Pointer(PointerEvent::Axis {
                    time: decode_u32(&mut buf)?,
                    axis: decode_u8(&mut buf)?,
                    value: decode_f64(&mut buf)?,
                }),
            },
            EventType::PointerAxisValue120 => Self::Input {
                ownership: owned(),
                event: InputEvent::Pointer(PointerEvent::AxisDiscrete120 {
                    axis: decode_u8(&mut buf)?,
                    value: decode_i32(&mut buf)?,
                }),
            },
            EventType::KeyboardKey => Self::Input {
                ownership: owned(),
                event: InputEvent::Keyboard(KeyboardEvent::Key {
                    time: decode_u32(&mut buf)?,
                    key: decode_u32(&mut buf)?,
                    state: decode_u8(&mut buf)?,
                }),
            },
            EventType::KeyboardModifiers => Self::Input {
                ownership: owned(),
                event: InputEvent::Keyboard(KeyboardEvent::Modifiers {
                    depressed: decode_u32(&mut buf)?,
                    latched: decode_u32(&mut buf)?,
                    locked: decode_u32(&mut buf)?,
                    group: decode_u32(&mut buf)?,
                }),
            },
            EventType::Ping => Self::Ping,
            EventType::Pong => Self::Pong(decode_u8(&mut buf)? != 0),
            EventType::Enter => Self::Enter {
                position: decode_u8(&mut buf)?.try_into()?,
                ownership: owned(),
            },
            EventType::Leave => Self::Leave { ownership: owned() },
            EventType::Ack => Self::Ack { ownership: owned() },
            EventType::Hello => {
                let mut commit = [0u8; 8];
                for b in commit.iter_mut() {
                    *b = decode_u8(&mut buf)?;
                }
                Self::Hello { commit }
            }
            EventType::Readiness => Self::Readiness {
                keyboard_ready: decode_u8(&mut buf)? != 0,
                pointer_ready: decode_u8(&mut buf)? != 0,
                session_epoch: decode_u64(&mut buf)?,
            },
            EventType::ReleaseRequest => Self::ReleaseRequest {
                ownership: owned(),
                release_epoch: decode_u64(&mut buf)?,
            },
            EventType::ReleaseAck => Self::ReleaseAck {
                ownership: owned(),
                release_epoch: decode_u64(&mut buf)?,
            },
        };
        if !buf.is_empty() {
            return Err(ProtocolError::InvalidLength);
        }
        Ok(event)
    }
}

impl From<ProtoEvent> for ([u8; MAX_EVENT_SIZE], usize) {
    fn from(event: ProtoEvent) -> Self {
        let mut buf = [0u8; MAX_EVENT_SIZE];
        let mut len = 0usize;
        {
            let mut buf = &mut buf[..];
            let buf = &mut buf;
            let len = &mut len;
            encode_u8(buf, len, MAGIC[0]);
            encode_u8(buf, len, MAGIC[1]);
            encode_u8(buf, len, PROTOCOL_VERSION);
            encode_u8(buf, len, event.event_type() as u8);
            if let Some(ownership) = event.ownership() {
                encode_u64(buf, len, ownership.source_epoch);
                encode_u64(buf, len, ownership.receiver_epoch);
                encode_u64(buf, len, ownership.lease_epoch);
            }
            match event {
                ProtoEvent::Input { event, .. } => match event {
                    InputEvent::Pointer(p) => match p {
                        PointerEvent::Motion { time, dx, dy } => {
                            encode_u32(buf, len, time);
                            encode_f64(buf, len, dx);
                            encode_f64(buf, len, dy);
                        }
                        PointerEvent::Button {
                            time,
                            button,
                            state,
                        } => {
                            encode_u32(buf, len, time);
                            encode_u32(buf, len, button);
                            encode_u32(buf, len, state);
                        }
                        PointerEvent::Axis { time, axis, value } => {
                            encode_u32(buf, len, time);
                            encode_u8(buf, len, axis);
                            encode_f64(buf, len, value);
                        }
                        PointerEvent::AxisDiscrete120 { axis, value } => {
                            encode_u8(buf, len, axis);
                            encode_i32(buf, len, value);
                        }
                    },
                    InputEvent::Keyboard(k) => match k {
                        KeyboardEvent::Key { time, key, state } => {
                            encode_u32(buf, len, time);
                            encode_u32(buf, len, key);
                            encode_u8(buf, len, state);
                        }
                        KeyboardEvent::Modifiers {
                            depressed,
                            latched,
                            locked,
                            group,
                        } => {
                            encode_u32(buf, len, depressed);
                            encode_u32(buf, len, latched);
                            encode_u32(buf, len, locked);
                            encode_u32(buf, len, group);
                        }
                    },
                },
                ProtoEvent::Ping => {}
                ProtoEvent::Pong(alive) => encode_u8(buf, len, alive as u8),
                ProtoEvent::Enter { position, .. } => encode_u8(buf, len, position as u8),
                ProtoEvent::Leave { .. } | ProtoEvent::Ack { .. } => {}
                ProtoEvent::Hello { commit } => {
                    for b in commit.iter() {
                        encode_u8(buf, len, *b);
                    }
                }
                ProtoEvent::Readiness {
                    keyboard_ready,
                    pointer_ready,
                    session_epoch,
                } => {
                    encode_u8(buf, len, keyboard_ready as u8);
                    encode_u8(buf, len, pointer_ready as u8);
                    encode_u64(buf, len, session_epoch);
                }
                ProtoEvent::ReleaseRequest { release_epoch, .. }
                | ProtoEvent::ReleaseAck { release_epoch, .. } => {
                    encode_u64(buf, len, release_epoch);
                }
            }
        }
        (buf, len)
    }
}

macro_rules! decode_impl {
    ($t:ty) => {
        paste! {
            fn [<decode_ $t>](data: &mut &[u8]) -> Result<$t, ProtocolError> {
                let (int_bytes, rest) = data
                    .split_at_checked(size_of::<$t>())
                    .ok_or(ProtocolError::InvalidLength)?;
                *data = rest;
                Ok($t::from_be_bytes(int_bytes.try_into().unwrap()))
            }
        }
    };
}

decode_impl!(u8);
decode_impl!(u32);
decode_impl!(u64);
decode_impl!(i32);
decode_impl!(f64);

macro_rules! encode_impl {
    ($t:ty) => {
        paste! {
            fn [<encode_ $t>](buf: &mut &mut [u8], amt: &mut usize, n: $t) {
                let src = n.to_be_bytes();
                let data = std::mem::take(buf);
                let (int_bytes, rest) = data.split_at_mut(size_of::<$t>());
                int_bytes.copy_from_slice(&src);
                *amt += size_of::<$t>();
                *buf = rest
            }
        }
    };
}

encode_impl!(u8);
encode_impl!(u32);
encode_impl!(u64);
encode_impl!(i32);
encode_impl!(f64);

#[cfg(test)]
mod tests {
    use super::*;

    fn ownership() -> Ownership {
        Ownership {
            source_epoch: 1,
            receiver_epoch: 2,
            lease_epoch: 3,
        }
    }

    #[test]
    fn readiness_round_trips_both_capabilities_and_session_epoch() {
        let event = ProtoEvent::Readiness {
            keyboard_ready: true,
            pointer_ready: false,
            session_epoch: 0x0102_0304_0506_0708,
        };
        let (encoded, length): ([u8; MAX_EVENT_SIZE], usize) = event.into();
        assert_eq!(encoded[HEADER_SIZE - 1], EventType::Readiness as u8);
        assert_eq!(length, HEADER_SIZE + 10);
        match ProtoEvent::try_from(&encoded[..length]).unwrap() {
            ProtoEvent::Readiness {
                keyboard_ready,
                pointer_ready,
                session_epoch,
            } => {
                assert!(keyboard_ready);
                assert!(!pointer_ready);
                assert_eq!(session_epoch, 0x0102_0304_0506_0708);
            }
            other => panic!("unexpected event: {other:?}"),
        }
    }

    #[test]
    fn readiness_appends_without_renumbering_existing_events() {
        assert_eq!(EventType::Ping as u8, 6);
        assert_eq!(EventType::Pong as u8, 7);
        assert_eq!(EventType::Enter as u8, 8);
        assert_eq!(EventType::Leave as u8, 9);
        assert_eq!(EventType::Ack as u8, 10);
        assert_eq!(EventType::Hello as u8, 11);
        assert_eq!(EventType::Readiness as u8, 12);
        assert_eq!(EventType::ReleaseRequest as u8, 13);
        assert_eq!(EventType::ReleaseAck as u8, 14);
    }

    #[test]
    fn release_handshake_round_trips_epoch() {
        for event in [
            ProtoEvent::ReleaseRequest {
                ownership: ownership(),
                release_epoch: 0x0102_0304_0506_0708,
            },
            ProtoEvent::ReleaseAck {
                ownership: ownership(),
                release_epoch: 0x1112_1314_1516_1718,
            },
        ] {
            let expected = match event {
                ProtoEvent::ReleaseRequest { release_epoch, .. }
                | ProtoEvent::ReleaseAck { release_epoch, .. } => release_epoch,
                _ => unreachable!(),
            };
            let (encoded, length): ([u8; MAX_EVENT_SIZE], usize) = event.into();
            assert_eq!(length, HEADER_SIZE + OWNERSHIP_SIZE + 8);
            match ProtoEvent::try_from(&encoded[..length]).unwrap() {
                ProtoEvent::ReleaseRequest {
                    ownership: received,
                    release_epoch,
                }
                | ProtoEvent::ReleaseAck {
                    ownership: received,
                    release_epoch,
                } => {
                    assert_eq!(received, ownership());
                    assert_eq!(release_epoch, expected);
                }
                other => panic!("unexpected event: {other:?}"),
            }
        }
    }

    #[test]
    fn every_packet_round_trips_and_rejects_truncation_and_trailing_bytes() {
        let ownership = ownership();
        let mut events = vec![
            ProtoEvent::Enter {
                position: Position::Left,
                ownership,
            },
            ProtoEvent::Leave { ownership },
            ProtoEvent::Ack { ownership },
            ProtoEvent::Ping,
            ProtoEvent::Pong(true),
            ProtoEvent::Hello {
                commit: *b"12345678",
            },
            ProtoEvent::Readiness {
                keyboard_ready: false,
                pointer_ready: true,
                session_epoch: 42,
            },
            ProtoEvent::ReleaseRequest {
                ownership,
                release_epoch: u64::MAX,
            },
            ProtoEvent::ReleaseAck {
                ownership,
                release_epoch: u64::MAX,
            },
        ];
        for event in [
            InputEvent::Pointer(PointerEvent::Motion {
                time: u32::MAX,
                dx: -12.5,
                dy: 42.0,
            }),
            InputEvent::Pointer(PointerEvent::Button {
                time: 1,
                button: 272,
                state: 1,
            }),
            InputEvent::Pointer(PointerEvent::Axis {
                time: 2,
                axis: 1,
                value: -3.5,
            }),
            InputEvent::Pointer(PointerEvent::AxisDiscrete120 {
                axis: 0,
                value: i32::MIN,
            }),
            InputEvent::Keyboard(KeyboardEvent::Key {
                time: 3,
                key: 42,
                state: 0,
            }),
            InputEvent::Keyboard(KeyboardEvent::Modifiers {
                depressed: 1,
                latched: 2,
                locked: 3,
                group: 4,
            }),
        ] {
            events.push(ProtoEvent::Input { event, ownership });
        }
        let mut largest = 0;
        for event in events {
            let (bytes, len): ([u8; MAX_EVENT_SIZE], usize) = event.into();
            largest = largest.max(len);
            assert_eq!(ProtoEvent::try_from(&bytes[..len]).unwrap(), event);
            for truncated in 0..len {
                assert!(
                    ProtoEvent::try_from(&bytes[..truncated]).is_err(),
                    "accepted truncated {event:?} at {truncated}"
                );
            }
            let mut oversized = bytes[..len].to_vec();
            oversized.push(0);
            assert!(matches!(
                ProtoEvent::try_from(oversized.as_slice()),
                Err(ProtocolError::InvalidLength)
            ));
        }
        assert_eq!(largest, MAX_EVENT_SIZE);
    }

    #[test]
    fn old_wire_revision_and_empty_ownership_are_rejected() {
        let (mut bytes, len): ([u8; MAX_EVENT_SIZE], usize) = ProtoEvent::Leave {
            ownership: ownership(),
        }
        .into();
        bytes[2] = PROTOCOL_VERSION - 1;
        assert!(matches!(
            ProtoEvent::try_from(&bytes[..len]),
            Err(ProtocolError::UnsupportedProtocol)
        ));
        bytes[2] = PROTOCOL_VERSION;
        bytes[HEADER_SIZE..HEADER_SIZE + 8].fill(0);
        assert!(matches!(
            ProtoEvent::try_from(&bytes[..len]),
            Err(ProtocolError::InvalidOwnership)
        ));
    }
}
