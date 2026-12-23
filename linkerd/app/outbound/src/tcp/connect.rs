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
    #[cfg(not(feature = "allow-loopback"))]
    fn check_loopback(Remote(ServerAddr(addr)): Remote<ServerAddr>) -> io::Result<()> {
        // `Ipv6Addr::is_loopback` only matches `::1`, but connecting to an
        // IPv4-mapped address reaches the IPv4 interface it names, so the
        // address is unmapped before it is tested.
        if addr.ip().to_canonical().is_loopback() {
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

#[cfg(all(test, not(feature = "allow-loopback")))]
mod tests {
    use super::*;
    use linkerd_app_core::svc::ServiceExt;
    use std::net::{IpAddr, SocketAddr};
    use std::time::Duration;
    use tokio::net::TcpListener;

    /// Binds a listener on the loopback interface and drives the outbound TCP
    /// connect stack at it, asserting that the connection never happens.
    async fn assert_refused(ip: &str) {
        let _trace = linkerd_tracing::test::trace_init();

        let listener = TcpListener::bind(SocketAddr::from(([127, 0, 0, 1], 0)))
            .await
            .expect("must bind");
        let port = listener.local_addr().expect("must have an addr").port();

        let (outbound, _drain) = Outbound::for_test();
        let connect = outbound.to_tcp_connect().into_inner();

        let addr = SocketAddr::new(ip.parse::<IpAddr>().expect("valid IP address"), port);
        let target = Connect::new(
            Remote(ServerAddr(addr)),
            tls::ConditionalClientTls::None(tls::NoClientTls::Disabled),
        );
        let error = connect
            .oneshot(target)
            .await
            .expect_err("connections to the loopback interface must be refused");
        assert_eq!(error.kind(), io::ErrorKind::ConnectionRefused);

        // The guard must have failed the connection before it was dialed, so
        // the listener must not have anything pending.
        tokio::select! {
            res = listener.accept() => panic!("loopback listener accepted a connection: {res:?}"),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }

    #[tokio::test]
    async fn refuses_loopback() {
        assert_refused("127.0.0.1").await;
    }

    /// An IPv4-mapped address reaches the IPv4 interface it names, so the
    /// mapped form of a loopback address must be refused as well.
    #[tokio::test]
    async fn refuses_ipv4_mapped_loopback() {
        assert_refused("::ffff:127.0.0.1").await;
    }
}
