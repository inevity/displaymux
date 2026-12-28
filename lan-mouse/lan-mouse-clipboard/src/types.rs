use sha2::{Digest, Sha256};
#[cfg(test)]
use std::sync::{
    Weak,
    atomic::{AtomicUsize, Ordering},
};
use std::{
    fmt,
    sync::{Arc, OnceLock},
};

macro_rules! integer_id {
    ($name:ident, $inner:ty) => {
        #[derive(Clone, Copy, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
        pub struct $name($inner);

        impl $name {
            pub const fn new(value: $inner) -> Self {
                Self(value)
            }

            pub const fn get(self) -> $inner {
                self.0
            }
        }
    };
}

integer_id!(ProcessSessionId, u128);
integer_id!(AuthoritySessionId, u128);
integer_id!(OwnershipEpoch, u64);
integer_id!(HandoffEpoch, u64);
integer_id!(SnapshotSequence, u64);
integer_id!(NativeGeneration, u64);

#[derive(Clone, Debug, Eq, Hash, Ord, PartialEq, PartialOrd)]
pub struct HostId(Arc<str>);

impl HostId {
    pub fn new(value: impl Into<Arc<str>>) -> Self {
        Self(value.into())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for HostId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for HostId {
    fn from(value: &str) -> Self {
        Self::new(value)
    }
}

impl From<String> for HostId {
    fn from(value: String) -> Self {
        Self::new(value)
    }
}

#[derive(Clone, Debug, Eq, Hash, PartialEq)]
pub struct OwnershipToken {
    pub authority_session_id: AuthoritySessionId,
    pub ownership_epoch: OwnershipEpoch,
    pub owner_host_id: HostId,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct HandoffId {
    pub authority_session_id: AuthoritySessionId,
    pub handoff_epoch: HandoffEpoch,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct SnapshotId {
    pub source_process_session_id: ProcessSessionId,
    pub sequence: SnapshotSequence,
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub enum ClipboardKind {
    Text,
    Empty,
}

#[derive(Clone)]
pub struct ClipboardText(Arc<ClipboardTextInner>);

struct ClipboardTextInner {
    text: String,
    digest: OnceLock<[u8; 32]>,
    #[cfg(test)]
    digest_computations: AtomicUsize,
}

#[cfg(test)]
pub(crate) struct ClipboardTextWeak(Weak<ClipboardTextInner>);

#[cfg(test)]
impl ClipboardTextWeak {
    pub(crate) fn is_alive(&self) -> bool {
        self.0.upgrade().is_some()
    }
}

impl ClipboardText {
    pub fn from_string(text: String) -> Self {
        Self(Arc::new(ClipboardTextInner {
            text,
            digest: OnceLock::new(),
            #[cfg(test)]
            digest_computations: AtomicUsize::new(0),
        }))
    }

    pub fn from_utf8(bytes: Vec<u8>) -> Result<Self, ClipboardReason> {
        let text = String::from_utf8(bytes).map_err(|_| ClipboardReason::InvalidUtf8)?;
        Ok(Self::from_string(text))
    }

    pub(crate) fn from_verified_utf8_with_digest(text: String, digest: [u8; 32]) -> Self {
        let cell = OnceLock::new();
        let _ = cell.set(digest);
        Self(Arc::new(ClipboardTextInner {
            text,
            digest: cell,
            #[cfg(test)]
            digest_computations: AtomicUsize::new(0),
        }))
    }

    pub fn as_str(&self) -> &str {
        &self.0.text
    }

    pub fn as_bytes(&self) -> &[u8] {
        self.0.text.as_bytes()
    }

    pub fn len(&self) -> usize {
        self.0.text.len()
    }

    pub fn is_empty(&self) -> bool {
        self.0.text.is_empty()
    }

    pub fn cached_sha256(&self) -> Option<[u8; 32]> {
        self.0.digest.get().copied()
    }

    pub fn sha256(&self) -> [u8; 32] {
        *self.0.digest.get_or_init(|| {
            #[cfg(test)]
            self.0.digest_computations.fetch_add(1, Ordering::Relaxed);
            Sha256::digest(self.0.text.as_bytes()).into()
        })
    }

    #[cfg(test)]
    pub(crate) fn digest_computation_count(&self) -> usize {
        self.0.digest_computations.load(Ordering::Relaxed)
    }

    #[cfg(test)]
    pub(crate) fn downgrade(&self) -> ClipboardTextWeak {
        ClipboardTextWeak(Arc::downgrade(&self.0))
    }
}

impl PartialEq for ClipboardText {
    fn eq(&self, other: &Self) -> bool {
        Arc::ptr_eq(&self.0, &other.0) || self.0.text == other.0.text
    }
}

impl Eq for ClipboardText {}

impl AsRef<str> for ClipboardText {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<[u8]> for ClipboardText {
    fn as_ref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl From<String> for ClipboardText {
    fn from(value: String) -> Self {
        Self::from_string(value)
    }
}

impl From<&str> for ClipboardText {
    fn from(value: &str) -> Self {
        Self::from_string(value.to_owned())
    }
}

impl fmt::Debug for ClipboardText {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ClipboardText")
            .field("bytes", &self.len())
            .finish()
    }
}

#[derive(Clone, Eq, PartialEq)]
pub enum ClipboardData {
    Text(ClipboardText),
    Empty,
    Unavailable(ClipboardReason),
}

impl ClipboardData {
    pub fn from_string(value: String) -> Self {
        Self::Text(ClipboardText::from_string(value))
    }

    pub fn from_utf8(bytes: Vec<u8>) -> Result<Self, ClipboardReason> {
        ClipboardText::from_utf8(bytes).map(Self::Text)
    }

    pub fn text(value: impl AsRef<[u8]>) -> Result<Self, ClipboardReason> {
        let text = std::str::from_utf8(value.as_ref()).map_err(|_| ClipboardReason::InvalidUtf8)?;
        Ok(Self::from_string(text.to_owned()))
    }

    pub fn as_str(&self) -> Option<&str> {
        match self {
            Self::Text(text) => Some(text.as_str()),
            Self::Empty | Self::Unavailable(_) => None,
        }
    }

    pub fn kind(&self) -> Result<ClipboardKind, ClipboardReason> {
        match self {
            Self::Text(_) => Ok(ClipboardKind::Text),
            Self::Empty => Ok(ClipboardKind::Empty),
            Self::Unavailable(reason) => Err(*reason),
        }
    }

    pub fn len(&self) -> usize {
        match self {
            Self::Text(text) => text.len(),
            Self::Empty | Self::Unavailable(_) => 0,
        }
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    pub fn is_explicit_empty(&self) -> bool {
        matches!(self, Self::Empty)
    }
}

impl fmt::Debug for ClipboardData {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Text(text) => f.debug_struct("Text").field("bytes", &text.len()).finish(),
            Self::Empty => f.write_str("Empty"),
            Self::Unavailable(reason) => f.debug_tuple("Unavailable").field(reason).finish(),
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
#[non_exhaustive]
pub enum ClipboardReason {
    CapabilityMissing,
    BackendUnavailable,
    PermissionDenied,
    PrivateContent,
    UnsupportedFormat,
    Oversize,
    SourceChanged,
    TargetNotPrepared,
    DestinationChanged,
    StaleAuthoritySession,
    StalePeerSession,
    StaleHandoff,
    StaleOwnerToken,
    Duplicate,
    ChannelUnavailable,
    TransferTimeout,
    ProtocolError,
    IntegrityFailed,
    InvalidUtf8,
    Canceled,
    QueueFull,
    IdentityExhausted,
}

impl ClipboardReason {
    pub const fn code(self) -> &'static str {
        match self {
            Self::CapabilityMissing => "capability_missing",
            Self::BackendUnavailable => "backend_unavailable",
            Self::PermissionDenied => "permission_denied",
            Self::PrivateContent => "private_content",
            Self::UnsupportedFormat => "unsupported_format",
            Self::Oversize => "oversize",
            Self::SourceChanged => "source_changed",
            Self::TargetNotPrepared => "target_not_prepared",
            Self::DestinationChanged => "destination_changed",
            Self::StaleAuthoritySession => "stale_authority_session",
            Self::StalePeerSession => "stale_peer_session",
            Self::StaleHandoff => "stale_handoff",
            Self::StaleOwnerToken => "stale_owner_token",
            Self::Duplicate => "duplicate",
            Self::ChannelUnavailable => "channel_unavailable",
            Self::TransferTimeout => "transfer_timeout",
            Self::ProtocolError => "protocol_error",
            Self::IntegrityFailed => "integrity_failed",
            Self::InvalidUtf8 => "invalid_utf8",
            Self::Canceled => "canceled",
            Self::QueueFull => "queue_full",
            Self::IdentityExhausted => "identity_exhausted",
        }
    }
}

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub struct AppliedIdentity {
    pub handoff_id: HandoffId,
    pub snapshot_id: SnapshotId,
}

#[derive(Clone, Debug, Eq, PartialEq)]
pub struct StagedSnapshot {
    pub handoff_id: HandoffId,
    pub snapshot_id: SnapshotId,
    pub target_token: OwnershipToken,
    pub target_process_session_id: ProcessSessionId,
    pub baseline_generation: NativeGeneration,
    pub data: ClipboardData,
}
