//! Error type of the library.

use std::io;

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
}

impl Error {
    pub(crate) fn io(source_name: &str, error: io::Error) -> Self {
        Self::Io {
            source_name: source_name.to_owned(),
            error,
        }
    }
}
