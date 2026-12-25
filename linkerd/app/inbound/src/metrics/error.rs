mod http;
mod tcp;

pub(crate) use self::{http::HttpErrorMetrics, tcp::TcpErrorMetrics};
use crate::{
    policy::{HttpRouteNotFound, HttpRouteUnauthorized, ServerUnauthorized},
    proxy_protocol::ProxyProtocolNotOpaque,
    GatewayDomainInvalid, GatewayLoop,
};
use linkerd_app_core::{
    cause_ref,
    errors::{FailFastError, LoadShedError},
    metrics::legacy::FmtLabels,
    proxy::http::DetectError,
    tls,
};
use std::fmt;

/// Inbound proxy error types.
#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
enum ErrorKind {
    FailFast,
    LoadShed,
    GatewayDomainInvalid,
    GatewayLoop,
    Io,
    ProxyProtocolNotOpaque,
    TlsDetectTimeout,
    Unexpected,
}

// === impl ErrorKind ===

impl ErrorKind {
    fn mk(err: &(dyn std::error::Error + 'static)) -> Option<Self> {
        // A client that closes before protocol detection, as TCP health
        // checks do, is not a proxy error. It is counted in the protocol
        // detection metrics instead.
        // The Io variant is transparent, so its source is not the I/O
        // error itself; classify it explicitly.
        if let Some(err) = cause_ref::<DetectError>(err) {
            return match err {
                DetectError::ClosedBeforeDetection => None,
                DetectError::Io(_) => Some(ErrorKind::Io),
            };
        }

        // Policy-related metrics are tracked separately.
        if err.is::<ServerUnauthorized>()
            || err.is::<HttpRouteUnauthorized>()
            || err.is::<HttpRouteNotFound>()
        {
            return None;
        }

        if err.is::<FailFastError>() {
            Some(ErrorKind::FailFast)
        } else if err.is::<std::io::Error>() {
            Some(ErrorKind::Io)
        } else if err.is::<tls::server::ServerTlsTimeoutError>() {
            Some(ErrorKind::TlsDetectTimeout)
        } else if err.is::<GatewayDomainInvalid>() {
            Some(ErrorKind::GatewayDomainInvalid)
        } else if err.is::<GatewayLoop>() {
            Some(ErrorKind::GatewayLoop)
        } else if err.is::<ProxyProtocolNotOpaque>() {
            Some(ErrorKind::ProxyProtocolNotOpaque)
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
                ErrorKind::TlsDetectTimeout => "tls detection timeout",
                ErrorKind::GatewayLoop => "gateway loop",
                ErrorKind::GatewayDomainInvalid => "gateway domain invalid",
                ErrorKind::Io => "i/o",
                ErrorKind::ProxyProtocolNotOpaque => "proxy protocol not opaque",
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
