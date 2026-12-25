mod http;
mod tcp;

pub(crate) use self::{http::Http, tcp::Tcp};
use crate::http::IdentityRequired;
use linkerd_app_core::{
    cause_ref,
    errors::{FailFastError, LoadShedError},
    metrics::legacy::FmtLabels,
    proxy::http::{DetectError, ResponseTimeoutError},
};
use std::fmt;

/// Outbound proxy error types.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
enum ErrorKind {
    FailFast,
    IdentityRequired,
    Io,
    ResponseTimeout,
    Unexpected,
    LoadShed,
}

// === impl ErrorKind ===

impl ErrorKind {
    fn mk(err: &(dyn std::error::Error + 'static)) -> Option<Self> {
        // A client that closes before protocol detection is not a proxy
        // error. It is counted in the protocol detection metrics instead.
        // The Io variant is transparent, so its source is not the I/O
        // error itself; classify it explicitly.
        if let Some(err) = cause_ref::<DetectError>(err) {
            return match err {
                DetectError::ClosedBeforeDetection => None,
                DetectError::Io(_) => Some(ErrorKind::Io),
            };
        }

        if err.is::<std::io::Error>() {
            Some(ErrorKind::Io)
        } else if err.is::<IdentityRequired>() {
            Some(ErrorKind::IdentityRequired)
        } else if err.is::<FailFastError>() {
            Some(ErrorKind::FailFast)
        } else if err.is::<ResponseTimeoutError>() {
            Some(ErrorKind::ResponseTimeout)
        } else if err.is::<LoadShedError>() {
            Some(ErrorKind::LoadShed)
        } else if let Some(e) = err.source() {
            Self::mk(e)
        } else {
            Some(ErrorKind::Unexpected)
        }
    }
}

impl FmtLabels for ErrorKind {
    fn fmt_labels(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "error=\"{}\"",
            match self {
                ErrorKind::LoadShed => "loadshed",
                ErrorKind::FailFast => "failfast",
                ErrorKind::IdentityRequired => "identity required",
                ErrorKind::Io => "i/o",
                ErrorKind::ResponseTimeout => "response timeout",
                ErrorKind::Unexpected => "unexpected",
            }
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_before_detection_is_not_a_tcp_error() {
        let err = DetectError::ClosedBeforeDetection;
        assert_eq!(ErrorKind::mk(&err), None);
    }

    #[test]
    fn detection_io_error_is_a_tcp_error() {
        let err = DetectError::Io(std::io::Error::new(
            std::io::ErrorKind::ConnectionReset,
            "connection reset",
        ));
        assert_eq!(ErrorKind::mk(&err), Some(ErrorKind::Io));
    }
}
