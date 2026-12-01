use crate::codec::Code;
use crate::is::ConnectStatus;
use std::fmt;

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// Malformed or unexpected data on the wire.
    Protocol(String),
    /// The scanner refused the IS connection (busy, reserved by another host, …).
    Refused(ConnectStatus),
    /// A mode switch (`FS X/Y/Z`) was not acknowledged.
    Nak(u8),
    /// The reply header carried `#err <part> <factor>`, e.g. `ADF ` / `PE  `.
    Scanner {
        part: Code,
        factor: Code,
    },
    /// The reply header carried `#nrd <reason>` that is not retryable.
    NotReady(Code),
    /// Reply code differs from the request code (`UNKN`, `INVD`, …).
    UnexpectedReply {
        request: Code,
        reply: Code,
    },
    /// `#par` was not `OK  ` after PARA/PARB.
    ParameterRejected(Code),
    /// The operation was cancelled by the caller (progress callback returned it).
    Cancelled,
    /// Image decoding/encoding or an Epson plugin failed.
    PostProcess(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

impl Error {
    /// `#err ADF PE  ` – paper empty. A normal end of an ADF batch.
    pub fn is_paper_empty(&self) -> bool {
        matches!(self, Error::Scanner { factor, .. } if factor.as_str() == "PE")
    }
}

/// Human-readable text for an `#err`/`#ERR` factor code.
pub fn describe_factor(factor: &str) -> &'static str {
    match factor.trim_end() {
        "OPN" => "cover open",
        "PJ" => "paper jam",
        "PE" => "no paper in the feeder",
        "ERR" => "fatal scanner error",
        "LTF" => "lamp failure",
        "LOCK" => "carriage locked",
        "DFED" => "double feed detected",
        "DTCL" => "tray closed",
        "AUTH" => "authentication failed",
        "PERM" => "no permission",
        "BTLO" => "battery low",
        "SEP" => "separation lever position",
        "PPRT" => "paper protection triggered",
        "PSKW" => "paper skewed",
        "LIFT" => "ADF lifted",
        "STK" => "stacker error",
        "PRMW" => "remove the paper",
        _ => "unknown",
    }
}

impl fmt::Display for Error {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Error::Io(e) => write!(f, "I/O error: {e}"),
            Error::Protocol(s) => write!(f, "protocol error: {s}"),
            Error::Refused(s) => write!(f, "connection refused by scanner: {s}"),
            Error::Nak(b) => write!(f, "mode switch not acknowledged (got 0x{b:02x})"),
            Error::Scanner { part, factor } => {
                write!(
                    f,
                    "scanner error: {} ({}/{})",
                    describe_factor(factor.as_str()),
                    part.as_str().trim_end(),
                    factor.as_str().trim_end()
                )
            }
            Error::NotReady(r) => write!(f, "scanner not ready: {r}"),
            Error::UnexpectedReply { request, reply } => {
                write!(f, "unexpected reply {reply} to request {request}")
            }
            Error::ParameterRejected(c) => write!(f, "scan parameters rejected (#par {c})"),
            Error::Cancelled => write!(f, "cancelled"),
            Error::PostProcess(s) => write!(f, "post-processing: {s}"),
        }
    }
}

impl std::error::Error for Error {}
