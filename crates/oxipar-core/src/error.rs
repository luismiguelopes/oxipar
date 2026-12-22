//! Error type of the library.

use std::io;

use crate::job::{Cancelled, is_cancellation};

/// Errors returned by `oxipar-core`.
///
/// Damaged PAR2 data is *not* an error: the parser reports it as
/// [`crate::PacketIssue`]s and keeps going. Errors are reserved for conditions that
/// stop the operation, such as failing to read a file.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// An I/O error while accessing `source`.
    #[error("{source_name}: {error}")]
    Io {
        /// The file or stream being accessed.
        source_name: String,
        /// The underlying error.
        #[source]
        error: io::Error,
    },
    /// The [`crate::Job`] was cancelled.
    #[error("cancelled")]
    Cancelled,
}

impl From<Cancelled> for Error {
    fn from(_: Cancelled) -> Self {
        Self::Cancelled
    }
}

impl Error {
    pub(crate) fn io(source_name: &str, error: io::Error) -> Self {
        if is_cancellation(&error) {
            return Self::Cancelled;
        }
        Self::Io {
            source_name: source_name.to_owned(),
            error,
        }
    }
}
