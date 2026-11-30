//! `SyncError`: the route-facing error of the Moxfield sync engine.

use crate::moxfield_api::MoxfieldError;

/// Route-facing error classification, mirroring what `routes/moxfield.js`
/// probes on the Node error object: `error.code === 'ALLOCATION_CONFLICT'`,
/// `error instanceof MoxfieldError` (+ its `.status`), or a plain message.
#[derive(Clone, Debug)]
pub struct SyncError {
    pub message: String,
    pub kind: ErrKind,
}

#[derive(Clone, Debug, PartialEq)]
pub enum ErrKind {
    Plain,
    /// `MoxfieldError` with its HTTP status (0 = no status).
    Mox(u16),
    Conflict,
}

impl SyncError {
    pub(super) fn plain(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: ErrKind::Plain,
        }
    }

    pub(super) fn conflict(message: impl Into<String>) -> Self {
        Self {
            message: message.into(),
            kind: ErrKind::Conflict,
        }
    }

    pub(super) fn from_mox(e: MoxfieldError) -> Self {
        Self {
            message: e.message,
            kind: ErrKind::Mox(e.status),
        }
    }

    /// A transaction BEGIN/COMMIT failure, rendered with `Debug` exactly as
    /// the engine always has.
    pub(super) fn tx(e: impl std::fmt::Debug) -> Self {
        Self::plain(format!("{e:?}"))
    }
}

impl From<String> for SyncError {
    fn from(s: String) -> Self {
        Self::plain(s)
    }
}
