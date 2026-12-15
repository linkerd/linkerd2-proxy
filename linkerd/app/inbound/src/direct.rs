use crate::{
    policy::{self, AllowPolicy},
    proxy_protocol, GatewayAddr, Inbound,
};
use linkerd_app_core::{
    identity, io, profiles,
    proxy::http,
    svc::{self, ExtractParam, InsertParam, Param},
    tls,
    transport::{self, metrics::SensorIo, ClientAddr, OrigDstAddr, Remote, ServerAddr},
    transport_header::{self, NewTransportHeaderServer, SessionProtocol, TransportHeader},
    Conditional, Error, Infallible, NameAddr, Result,
};
use std::{fmt::Debug, sync::Arc};
use thiserror::Error;
use tracing::{debug_span, info_span};

mod metrics;

pub use self::metrics::MetricsFamilies;

#[derive(Debug, Error)]
#[error("direct connections must be mutually authenticated")]
pub struct RefusedNoIdentity(());

#[derive(Debug, Error)]
#[error("direct connections require transport header negotiation")]
struct TransportHeaderRequired(());

#[derive(Debug, Clone)]
pub(crate) struct LocalTcp {
    client_addr: Remote<ClientAddr>,
    server_addr: Remote<ServerAddr>,
    client_id: tls::ClientId,
    params: Option<Arc<tls::NegotiatedParams>>,
    policy: policy::AllowPolicy,
}

#[derive(Debug, Clone)]
pub(crate) struct AuthorizedLocalTcp {
    addr: Remote<ServerAddr>,
    client_addr: Remote<ClientAddr>,
    client_id: tls::ClientId,
    params: Option<Arc<tls::NegotiatedParams>>,
    permit: policy::ServerPermit,
}

#[derive(Debug, Clone)]
pub(crate) struct LocalHttp {
    addr: Remote<ServerAddr>,
    policy: policy::AllowPolicy,
    client: ClientInfo,
    protocol: SessionProtocol,
}

type Local = svc::Either<LocalTcp, LocalHttp>;

#[derive(Debug, Clone)]
pub struct GatewayTransportHeader {
    pub target: NameAddr,
    pub protocol: Option<SessionProtocol>,
    pub client: ClientInfo,
    pub policy: policy::AllowPolicy,
}

/// Client connections *must* have an identity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ClientInfo {
    pub client_id: tls::ClientId,
    pub alpn: Option<tls::NegotiatedProtocol>,
    pub params: Option<Arc<tls::NegotiatedParams>>,
    pub client_addr: Remote<ClientAddr>,
    pub local_addr: OrigDstAddr,
}

type TlsIo<I> = tls::server::Io<identity::ServerIo<tls::server::DetectIo<I>>, I>;
type FwdIo<I> = SensorIo<io::PrefixedIo<TlsIo<I>>>;
pub type GatewayIo<I> = FwdIo<I>;

#[derive(Clone)]
struct TlsParams {
    timeout: tls::server::Timeout,
    identity: identity::Server,
}

impl<N> Inbound<N> {
    /// Builds a stack that handles connections that target the proxy's inbound port
    /// (i.e. without an SO_ORIGINAL_DST setting). This port behaves differently from
    /// the main proxy stack:
    ///
    /// 1. Protocol detection is always performed;
    /// 2. TLS is required;
    /// 3. A transport header is expected. It's not strictly required, as
    ///    gateways may need to accept HTTP requests from older proxy versions
    pub(crate) fn push_direct<T, I, NSvc>(
        self,
        policies: impl policy::GetPolicy + Clone + Send + Sync + 'static,
        gateway: svc::ArcNewTcp<GatewayTransportHeader, GatewayIo<I>>,
        http: svc::ArcNewTcp<LocalHttp, SensorIo<io::PrefixedIo<TlsIo<I>>>>,
    ) -> Inbound<svc::ArcNewTcp<T, I>>
    where
        T: Param<Remote<ClientAddr>> + Param<OrigDstAddr>,
        T: Clone + Send + 'static,
        I: io::AsyncRead + io::AsyncWrite + io::Peek + io::PeerAddr,
        I: Debug + Send + Sync + Unpin + 'static,
        N: svc::NewService<AuthorizedLocalTcp, Service = NSvc>,
        N: Clone + Send + Sync + Unpin + 'static,
        NSvc: svc::Service<FwdIo<I>, Response = ()> + Clone + Send + Sync + Unpin + 'static,
        NSvc::Error: Into<Error>,
        NSvc::Future: Send + Unpin,
    {
        self.map_stack(|config, rt, inner| {
            let detect_timeout = config.proxy.detect_protocol_timeout;
            let metrics = rt.metrics.direct.clone();

            let identity = rt
                .identity
                .server()
                .spawn_with_alpn(vec![transport_header::PROTOCOL.into()])
                .expect("TLS credential store must be held");

            inner
                .push(transport::metrics::NewServer::layer(
                    rt.metrics.proxy.transport.clone(),
                ))
                .check_new_service::<AuthorizedLocalTcp, _>()
                .push_map_target(|(permit, tcp): (policy::ServerPermit, LocalTcp)| {
                    AuthorizedLocalTcp {
                        addr: tcp.server_addr,
                        client_addr: tcp.client_addr,
                        client_id: tcp.client_id,
                        params: tcp.params,
                        permit,
                    }
                })
                .check_new_service::<(policy::ServerPermit, LocalTcp), _>()
                .push(policy::NewTcpPolicy::layer(rt.metrics.tcp_authz.clone()))
                .instrument(|_: &_| debug_span!("opaq"))
                .check_new_service::<LocalTcp, _>()
                // When the transport header is present, it may be used for either local TCP
                // forwarding, or we may be processing an HTTP gateway connection. HTTP gateway
                // connections that have a transport header must provide a target name as a part of
                // the header.
                .push_switch(
                    Ok::<Local, Infallible>,
                    svc::stack(http)
                        .push(transport::metrics::NewServer::layer(
                            rt.metrics.proxy.transport.clone(),
                        ))
                        .into_inner(),
                )
                .push_switch(
                    {
                        let policies = policies.clone();
                        move |(h, client): (TransportHeader, ClientInfo)| -> Result<_, Infallible> {
                            match h {
                                TransportHeader {
                                    port,
                                    name: None,
                                    protocol,
                                } => Ok(svc::Either::Left({
                                    // When the transport header targets an alternate port (but does
                                    // not identify an alternate target name), we check the new
                                    // target's policy (rather than the inbound proxy's address).
                                    let addr = (client.local_addr.ip(), port).into();
                                    let policy = policies.get_policy(OrigDstAddr(addr));
                                    match protocol {
                                        None => svc::Either::Left(LocalTcp {
                                            server_addr: Remote(ServerAddr(addr)),
                                            client_addr: client.client_addr,
                                            client_id: client.client_id,
                                            params: client.params,
                                            policy,
                                        }),
                                        Some(protocol) => {
                                            // When TransportHeader includes the protocol, but does not
                                            // include an alternate name we go through the Inbound HTTP
                                            // stack.
                                            svc::Either::Right(LocalHttp {
                                                addr: Remote(ServerAddr(addr)),
                                                policy,
                                                protocol,
                                                client,
                                            })
                                        }
                                    }
                                })),

                                TransportHeader {
                                    port,
                                    name: Some(name),
                                    protocol,
                                } => Ok(svc::Either::Right({
                                    // When the transport header provides an alternate target, the
                                    // connection is a gateway connection. We check the _gateway
                                    // address's_ policy (rather than the target address).
                                    let policy = policies.get_policy(client.local_addr);
                                    GatewayTransportHeader {
                                        target: NameAddr::from((name, port)),
                                        protocol,
                                        client,
                                        policy,
                                    }
                                })),
                            }
                        }
                    },
                    // HTTP detection is not necessary in this case, since the transport
                    // header indicates the connection's HTTP version.
                    svc::stack(gateway)
                        .push(transport::metrics::NewServer::layer(
                            rt.metrics.proxy.transport.clone(),
                        ))
                        .instrument(
                            |g: &GatewayTransportHeader| info_span!("gateway", dst = %g.target),
                        )
                        .into_inner(),
                )
                .check_new_service::<(TransportHeader, ClientInfo), _>()
                // Use ALPN to determine whether a transport header should be read.
                .push(metrics::NewRecord::layer(metrics))
                .push(svc::ArcNewService::layer())
                .push(NewTransportHeaderServer::layer(detect_timeout))
                .check_new_service::<ClientInfo, _>()
                .push_filter(|t: (tls::ConditionalServerTls, T)| -> Result<_> {
                    // Build a ClientInfo target for each accepted connection.
                    // Refuse the connection if it doesn't include an mTLS
                    // identity.
                    let client = ClientInfo::try_from(t)?;
                    if client.header_negotiated() {
                        Ok(client)
                    } else {
                        Err(TransportHeaderRequired(()).into())
                    }
                })
                .push(svc::ArcNewService::layer())
                .push(tls::NewDetectTls::<identity::Server, _, _>::layer(
                    TlsParams {
                        timeout: tls::server::Timeout(detect_timeout),
                        identity,
                    },
                ))
                .arc_new_tcp()
        })
    }
}

// === impl ClientInfo ===

impl<T> TryFrom<(tls::ConditionalServerTls, T)> for ClientInfo
where
    T: Param<OrigDstAddr>,
    T: Param<Remote<ClientAddr>>,
{
    type Error = Error;

    fn try_from((tls, addrs): (tls::ConditionalServerTls, T)) -> Result<Self, Self::Error> {
        match tls {
            Conditional::Some(tls::ServerTls::Established {
                client_id: Some(client_id),
                negotiated_protocol,
                params,
            }) => Ok(Self {
                client_id,
                alpn: negotiated_protocol,
                params,
                client_addr: addrs.param(),
                local_addr: addrs.param(),
            }),
            _ => Err(RefusedNoIdentity(()).into()),
        }
    }
}

impl ClientInfo {
    fn header_negotiated(&self) -> bool {
        self.alpn
            .as_ref()
            .map(|tls::NegotiatedProtocol(p)| p == transport_header::PROTOCOL)
            .unwrap_or(false)
    }
}

// === impl LocalTcp ===

impl Param<Remote<ClientAddr>> for LocalTcp {
    fn param(&self) -> Remote<ClientAddr> {
        self.client_addr
    }
}

impl Param<AllowPolicy> for LocalTcp {
    fn param(&self) -> AllowPolicy {
        self.policy.clone()
    }
}

impl Param<tls::ConditionalServerTls> for LocalTcp {
    fn param(&self) -> tls::ConditionalServerTls {
        tls::ConditionalServerTls::Some(tls::ServerTls::Established {
            client_id: Some(self.client_id.clone()),
            negotiated_protocol: None,
            params: self.params.clone(),
        })
    }
}

// === impl AuthorizedLocalTcp ===

impl Param<Remote<ServerAddr>> for AuthorizedLocalTcp {
    fn param(&self) -> Remote<ServerAddr> {
        self.addr
    }
}

impl Param<proxy_protocol::ConnectionKind> for AuthorizedLocalTcp {
    fn param(&self) -> proxy_protocol::ConnectionKind {
        // The client hinted opaque via the transport header, but the server
        // policy decides whether the port is opaque.
        match self.permit.protocol {
            policy::Protocol::Opaque(_) | policy::Protocol::Tls(_) => {
                proxy_protocol::ConnectionKind::OpaqueOrTls {
                    client_addr: self.client_addr,
                    client_id: Some(self.client_id.clone()),
                }
            }
            _ => proxy_protocol::ConnectionKind::NotOpaque,
        }
    }
}

impl Param<transport::labels::Key> for AuthorizedLocalTcp {
    fn param(&self) -> transport::labels::Key {
        transport::labels::Key::inbound_server(
            tls::ConditionalServerTlsLabels::Some(tls::ServerTlsLabels::Established {
                client_id: Some(self.client_id.clone()),
                params: self.params.clone(),
            }),
            self.addr.into(),
            self.permit.labels.server.clone(),
        )
    }
}

// === impl LocalHttp ===

impl Param<Remote<ServerAddr>> for LocalHttp {
    fn param(&self) -> Remote<ServerAddr> {
        self.addr
    }
}

impl Param<OrigDstAddr> for LocalHttp {
    fn param(&self) -> OrigDstAddr {
        self.client.local_addr
    }
}

impl Param<Remote<ClientAddr>> for LocalHttp {
    fn param(&self) -> Remote<ClientAddr> {
        self.client.client_addr
    }
}

impl Param<transport::labels::Key> for LocalHttp {
    fn param(&self) -> transport::labels::Key {
        transport::labels::Key::inbound_server(
            tls::ConditionalServerTlsLabels::Some(tls::ServerTlsLabels::Established {
                client_id: Some(self.client.client_id.clone()),
                params: self.client.params.clone(),
            }),
            self.addr.into(),
            self.policy.server_label(),
        )
    }
}

impl svc::Param<policy::AllowPolicy> for LocalHttp {
    fn param(&self) -> policy::AllowPolicy {
        self.policy.clone()
    }
}

impl svc::Param<http::Variant> for LocalHttp {
    fn param(&self) -> http::Variant {
        match self.protocol {
            SessionProtocol::Http1 => http::Variant::Http1,
            SessionProtocol::Http2 => http::Variant::H2,
        }
    }
}

impl svc::Param<http::normalize_uri::DefaultAuthority> for LocalHttp {
    fn param(&self) -> http::normalize_uri::DefaultAuthority {
        http::normalize_uri::DefaultAuthority(None)
    }
}

impl svc::Param<policy::ServerLabel> for LocalHttp {
    fn param(&self) -> policy::ServerLabel {
        self.policy.server_label()
    }
}

impl svc::Param<tls::ConditionalServerTls> for LocalHttp {
    fn param(&self) -> tls::ConditionalServerTls {
        tls::ConditionalServerTls::Some(tls::ServerTls::Established {
            client_id: Some(self.client.client_id.clone()),
            negotiated_protocol: self.client.alpn.clone(),
            params: self.client.params.clone(),
        })
    }
}

// === impl GatewayTransportHeader ===

impl Param<GatewayAddr> for GatewayTransportHeader {
    fn param(&self) -> GatewayAddr {
        GatewayAddr(self.target.clone())
    }
}

impl Param<transport::labels::Key> for GatewayTransportHeader {
    fn param(&self) -> transport::labels::Key {
        transport::labels::Key::inbound_server(
            self.param(),
            self.client.local_addr.into(),
            self.policy.server_label(),
        )
    }
}

impl Param<policy::AllowPolicy> for GatewayTransportHeader {
    fn param(&self) -> policy::AllowPolicy {
        self.policy.clone()
    }
}

impl Param<OrigDstAddr> for GatewayTransportHeader {
    fn param(&self) -> OrigDstAddr {
        self.client.local_addr
    }
}

impl Param<Remote<ClientAddr>> for GatewayTransportHeader {
    fn param(&self) -> Remote<ClientAddr> {
        self.client.client_addr
    }
}

impl Param<tls::ConditionalServerTls> for GatewayTransportHeader {
    fn param(&self) -> tls::ConditionalServerTls {
        tls::ConditionalServerTls::Some(tls::ServerTls::Established {
            client_id: Some(self.client.client_id.clone()),
            negotiated_protocol: self.client.alpn.clone(),
            params: self.client.params.clone(),
        })
    }
}

impl Param<tls::ConditionalServerTlsLabels> for GatewayTransportHeader {
    fn param(&self) -> tls::ConditionalServerTlsLabels {
        tls::ConditionalServerTlsLabels::Some(tls::ServerTlsLabels::Established {
            client_id: Some(self.client.client_id.clone()),
            params: self.client.params.clone(),
        })
    }
}

impl Param<tls::ClientId> for GatewayTransportHeader {
    fn param(&self) -> tls::ClientId {
        self.client.client_id.clone()
    }
}

impl Param<Option<SessionProtocol>> for GatewayTransportHeader {
    fn param(&self) -> Option<SessionProtocol> {
        self.protocol.clone()
    }
}

impl Param<profiles::LookupAddr> for GatewayTransportHeader {
    fn param(&self) -> profiles::LookupAddr {
        profiles::LookupAddr(self.target.clone().into())
    }
}

// === TlsParams ===

impl<T> ExtractParam<tls::server::Timeout, T> for TlsParams {
    #[inline]
    fn extract_param(&self, _: &T) -> tls::server::Timeout {
        self.timeout
    }
}

impl<T> ExtractParam<identity::Server, T> for TlsParams {
    #[inline]
    fn extract_param(&self, _: &T) -> identity::Server {
        self.identity.clone()
    }
}

impl<T> InsertParam<tls::ConditionalServerTls, T> for TlsParams {
    type Target = (tls::ConditionalServerTls, T);

    #[inline]
    fn insert_param(&self, tls: tls::ConditionalServerTls, target: T) -> Self::Target {
        (tls, target)
    }
}
