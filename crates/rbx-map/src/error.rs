//! Error type for map parsing and conversion.
//!
//! Mirrors the Python reader/converter, which raise `FormatError` for any
//! malformed input. We keep a single error enum so callers (the bot) can show a
//! short, safe message without leaking internal detail.

use std::fmt;

#[derive(Debug)]
pub enum Error {
    /// The input file is not valid or contains something we cannot represent.
    /// Message is human-readable and safe to surface in a bounded form.
    Format(String),
    /// Underlying IO failure (reading the uploaded file, etc.).
    Io(std::io::Error),
}

impl Error {
    pub fn format(msg: impl Into<String>) -> Self {
        Error::Format(msg.into())
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Format(m) => write!(f, "{m}"),
            Error::Io(e) => write!(f, "io error: {e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;
