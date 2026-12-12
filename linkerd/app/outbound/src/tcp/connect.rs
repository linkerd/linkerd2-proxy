use crate::Outbound;
use futures::future;
use linkerd_app_core::{
    io, svc, tls,
    transport::{addrs::*, ConnectTcp},
};
use std::task::{Context, Poll};

#[derive(Clone, Debug)]
pub struct Connect {
    addr: Remote<ServerAddr>,
    tls: tls::ConditionalClientTls,
}

/// Prevents outbound connections on the loopback interface, unless the
/// `allow-loopback` feature is enabled.
#[derive(Clone, Debug)]
pub struct PreventLoopback<S>(S);

// === impl Outbound ===

impl Outbound<()> {
    pub fn to_tcp_connect(&self) -> Outbound<PreventLoopback<ConnectTcp>> {
        let connect = PreventLoopback(ConnectTcp::new(
            self.config.proxy.connect.keepalive,
            self.config.proxy.connect.user_timeout,
        ));
        self.clone().with_stack(connect)
    }
}

// === impl PreventLoopback ===

impl<S> PreventLoopback<S> {
    /// Returns true when `addr` targets the loopback interface.
    ///
    /// `Ipv6Addr::is_loopback` only matches `::1`, but connecting to an
    /// IPv4-mapped address reaches the IPv4 interface it names, so addresses
    /// are unmapped before they are tested.
    #[cfg(any(test, not(feature = "allow-loopback")))]
    fn is_loopback(Remote(ServerAddr(addr)): Remote<ServerAddr>) -> bool {
        addr.ip().to_canonical().is_loopback()
    }

    #[cfg(not(feature = "allow-loopback"))]
    fn check_loopback(addr: Remote<ServerAddr>) -> io::Result<()> {
        if Self::is_loopback(addr) {
            return Err(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "Outbound proxy cannot initiate connections on the loopback interface",
            ));
        }

        Ok(())
    }

    #[cfg(feature = "allow-loopback")]
    // the Result is necessary to have the same type signature regardless of
    // whether or not the `allow-loopback` feature is enabled...
    fn check_loopback(_: Remote<ServerAddr>) -> io::Result<()> {
        Ok(())
    }
}

impl<T, S> svc::Service<T> for PreventLoopback<S>
where
    T: svc::Param<Remote<ServerAddr>>,
    S: svc::Service<T, Error = io::Error>,
{
    type Response = S::Response;
    type Error = io::Error;
    type Future = future::Either<S::Future, future::Ready<io::Result<S::Response>>>;

    #[inline]
    fn poll_ready(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.0.poll_ready(cx)
    }

    fn call(&mut self, ep: T) -> Self::Future {
        if let Err(e) = Self::check_loopback(ep.param()) {
            return future::Either::Right(future::err(e));
        }

        future::Either::Left(self.0.call(ep))
    }
}

// === impl Connect ===

impl Connect {
    pub fn new(addr: Remote<ServerAddr>, tls: tls::ConditionalClientTls) -> Self {
        Self { addr, tls }
    }
}

impl svc::Param<Remote<ServerAddr>> for Connect {
    fn param(&self) -> Remote<ServerAddr> {
        self.addr
    }
}

impl svc::Param<tls::ConditionalClientTls> for Connect {
    fn param(&self) -> tls::ConditionalClientTls {
        self.tls.clone()
    }
}

#[cfg(test)]
impl Connect {
    pub fn addr(&self) -> &Remote<ServerAddr> {
        &self.addr
    }

    pub fn tls(&self) -> &tls::ConditionalClientTls {
        &self.tls
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::{IpAddr, SocketAddr};

    fn is_loopback(ip: &str) -> bool {
        let ip = ip.parse::<IpAddr>().expect("valid IP address");
        PreventLoopback::<()>::is_loopback(Remote(ServerAddr(SocketAddr::new(ip, 4191))))
    }

    #[test]
    fn loopback_addrs() {
        assert!(is_loopback("127.0.0.1"));
        assert!(is_loopback("127.1.2.3"));
        assert!(is_loopback("::1"));
        // An IPv4-mapped address reaches the IPv4 interface it names, so these
        // target the loopback interface as well.
        assert!(is_loopback("::ffff:127.0.0.1"));
        assert!(is_loopback("::ffff:127.1.2.3"));
    }

    #[test]
    fn non_loopback_addrs() {
        assert!(!is_loopback("10.1.2.3"));
        assert!(!is_loopback("::ffff:10.1.2.3"));
        assert!(!is_loopback("fd00::1"));
    }
}
