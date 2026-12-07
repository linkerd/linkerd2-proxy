use crate::{
    policy::{self, HttpRoutePermit},
    proxy_protocol, stack_labels, Inbound,
};
use linkerd_app_core::{
    classify, errors, http_tracing, profiles,
    proxy::{http, tap},
    svc::{self, ExtractParam, Param},
    tls,
    transport::{self, ClientAddr, Remote, ServerAddr},
    Error, Infallible, NameAddr, Result,
};
use std::{
    collections::BTreeMap,
    fmt,
    hash::{Hash, Hasher},
    net::SocketAddr,
    sync::{Arc, OnceLock},
};
use tracing::{debug, debug_span};

pub mod metrics;

/// Describes an HTTP client target.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Http {
    addr: Remote<ServerAddr>,
    params: http::client::Params,
    permit: policy::HttpRoutePermit,
}

/// Builds `Logical` targets for each HTTP request.
#[derive(Clone, Debug)]
struct LogicalPerRequest {
    server: Remote<ServerAddr>,
    tls: tls::ConditionalServerTls,
    permit: policy::HttpRoutePermit,
}

/// Describes a logical request target.
#[derive(Clone, Debug)]
struct Logical {
    /// The request's logical destination. Used for profile discovery.
    logical: Option<NameAddr>,
    addr: Remote<ServerAddr>,
    http: http::Variant,
    tls: tls::ConditionalServerTls,
    permit: policy::HttpRoutePermit,
    labels: OnceLock<tap::Labels>,
}

/// Describes a resolved profile for a logical service.
#[derive(Clone, Debug)]
struct Profile {
    addr: profiles::LogicalAddr,
    logical: Logical,
    profiles: profiles::Receiver,
}

#[derive(Clone, Debug)]
struct ProfileRoute {
    profile: Profile,
    route: profiles::http::Route,
}

#[derive(Copy, Clone, Debug)]
struct ClientRescue;

#[derive(Debug, thiserror::Error)]
struct LogicalError {
    logical: Option<NameAddr>,
    addr: Remote<ServerAddr>,
    #[source]
    source: Error,
}

// === impl Inbound ===

impl<C> Inbound<C> {
    pub(crate) fn push_http_router<T, P>(self, profiles: P) -> Inbound<svc::ArcNewCloneHttp<T>>
    where
        T: Param<http::Variant>
            + Param<Remote<ServerAddr>>
            + Param<Remote<ClientAddr>>
            + Param<tls::ConditionalServerTls>
            + Param<policy::AllowPolicy>,
        T: Clone + Send + Sync + Unpin + 'static,
        P: profiles::GetProfile<Error = Error>,
        C: svc::MakeConnection<Http> + Clone + Send + Sync + Unpin + 'static,
        C::Connection: Send + Unpin,
        C::Metadata: Send,
        C::Future: Send,
    {
        self.map_stack(|config, rt, connect| {
            let allow_profile = config.allow_discovery.clone();
            let unsafe_authority_labels = config.unsafe_authority_labels;
            let h1_params = config.proxy.connect.http1;
            let h2_params = config.proxy.connect.http2.clone();

            // Creates HTTP clients for each inbound port & HTTP settings.
            let http = connect
                .push(svc::layer::mk(|inner: C| inner.into_service()))
                .check_service::<Http>()
                .push(svc::stack::BoxFuture::layer())
                .check_service::<Http>()
                .push(transport::metrics::Client::layer(rt.metrics.proxy.transport.clone()))
                .check_service::<Http>()
                .push_map_target(|(_version, target)| target)
                .push(http::client::layer())
                .check_service::<Http>()
                .push_on_service(svc::MapErr::layer_boxed())
                .into_new_service()
                .push_new_reconnect(config.proxy.connect.backoff)
                .push_map_target(move |t: Logical| {
                    Http {
                        addr: t.addr,
                        permit: t.permit,
                        params: match t.http {
                            http::Variant::Http1 => http::client::Params::Http1(h1_params),
                            http::Variant::H2 => http::client::Params::H2(h2_params.clone())
                        },
                    }
                })
                // Handle connection-level errors eagerly so that we can report 5XX failures in tap
                // and metrics. HTTP error metrics are not incremented here so that errors are not
                // double-counted--i.e., endpoint metrics track these responses and error metrics
                // track proxy errors that occur higher in the stack.
                .push(ClientRescue::layer())
                // Registers the stack to be tapped.
                .push(tap::NewTapHttp::layer(rt.tap.clone()))
                // Records metrics for each `Logical`.
                .push(
                    rt.metrics
                        .proxy
                        .http_endpoint
                        .to_layer_via::<classify::Response, _, _, _>(
                            endpoint_labels(unsafe_authority_labels),
                        ),
                )
                .push_on_service(http_tracing::client(rt.span_sink.clone(), super::trace_labels()))
                .push_on_service(http::BoxResponse::layer())
                .arc_new_http();

            // Attempts to discover a service profile for each logical target (as
            // informed by the request's headers). The stack is cached until a
            // request has not been received for `cache_max_idle_age`.
            let router = http
                .clone()
                .check_new_service::<Logical, http::Request<http::BoxBody>>()
                .push_map_target(|p: Profile| p.logical)
                .push(profiles::http::NewProxyRouter::layer(
                    // If the request matches a route, use a per-route proxy to
                    // wrap the inner service.
                    svc::proxies()
                        .push_map_target(|r: ProfileRoute| r.profile.logical)
                        .push_on_service(http::BoxRequest::layer())
                        .push(
                            rt.metrics
                                .proxy
                                .http_profile_route
                                .to_layer::<classify::Response, _, _>(),
                        )
                        .push_on_service(http::BoxResponse::layer())
                        // Configure a per-route response classifier based on the profile.
                        .push(classify::NewClassify::layer())
                        .push_http_insert_target::<profiles::http::Route>()
                        .push_map_target(|(route, profile)| ProfileRoute { route, profile })
                        .push_on_service(svc::MapErr::layer(Error::from))
                        .into_inner(),
                ))
                .arc_new_http()
                .push_switch(
                    // If the profile was resolved to a logical (service) address, build a profile
                    // stack to include route-level metrics, etc. Otherwise, skip this stack and use
                    // the underlying target stack directly.
                    |(rx, logical): (Option<profiles::Receiver>, Logical)| -> Result<_, Infallible> {
                        if let Some(rx) = rx {
                            if let Some(addr) = rx.logical_addr() {
                                return Ok(svc::Either::Left(Profile {
                                    addr,
                                    logical,
                                    profiles: rx,
                                }));
                            }
                        }
                        Ok(svc::Either::Right(logical))
                    },
                    http.clone().into_inner(),
                )
                .check_new_service::<(Option<profiles::Receiver>, Logical), http::Request<_>>();

            let discover = router.clone()
                .check_new_service::<(Option<profiles::Receiver>, Logical), http::Request<_>>()
                .lift_new_with_target()
                .check_new_new_service::<Logical, Option<profiles::Receiver>, http::Request<_>>()
                .push_new_cached_discover(profiles.into_service(), config.discovery_idle_timeout)
                .check_new_service::<Logical, http::Request<_>>()
                .push_switch(
                    move |logical: Logical| -> Result<_, Infallible> {
                        // If the target includes a logical named address and it exists in the set of
                        // allowed discovery suffixes, use that address for discovery. Otherwise, fail
                        // discovery (so that we skip the profile stack above).
                        let addr = match logical.logical.clone() {
                            Some(addr) => addr,
                            None => return Ok(svc::Either::Right((None, logical))),
                        };
                        if !allow_profile.matches(addr.name()) {
                            tracing::debug!(
                                %addr,
                                suffixes = %allow_profile,
                                "Skipping discovery, address not in configured DNS suffixes",
                            );
                            return Ok(svc::Either::Right((None, logical)));
                        }
                        Ok(svc::Either::Left(logical))
                    },
                    router
                        .check_new_service::<(Option<profiles::Receiver>, Logical), http::Request<_>>()
                        .into_inner()
                )
                .check_new_service::<Logical, http::Request<_>>()
                .instrument(|_: &Logical| debug_span!("profile"))
                .arc_new_http();

            discover
                // Skip the profile stack if it takes too long to become ready.
                .push_when_unready(config.profile_skip_timeout, http.into_inner())
                .push_on_service(
                    rt.metrics.proxy.stack.layer(stack_labels("http", "logical")),
                )
                .push(svc::NewQueue::layer_via(config.http_request_queue))
                .push_new_idle_cached(config.discovery_idle_timeout)
                .push_on_service(http::Retain::layer())
                .push_on_service(http::BoxResponse::layer())
                // Configure default response classification early. It may be
                // overridden by profile routes above.
                .push(classify::NewClassify::layer_default())
                .check_new_service::<Logical, http::Request<http::BoxBody>>()
                .instrument(|t: &Logical| {
                    let name = t.logical.as_ref().map(tracing::field::display);
                    debug_span!("http", name)
                })
                // Routes each request to a target, obtains a service for that target, and
                // dispatches the request.
                .check_new_service::<Logical, http::Request<http::BoxBody>>()
                .push_on_service(svc::LoadShed::layer())
                .push(svc::NewMapErr::layer_from_target::<LogicalError, _>())
                .lift_new()
                .check_new_new::<policy::Permitted<T>, Logical>()
                .push(svc::ArcNewService::layer())
                .push(svc::NewOneshotRoute::layer_via(|t: &policy::Permitted<T>| {
                    LogicalPerRequest::from(t)
                }))
                .push(self::metrics::layer(&rt.metrics))
                .check_new_service::<policy::Permitted<T>, http::Request<http::BoxBody>>()
                .push(svc::ArcNewService::layer())
                .push(policy::NewHttpPolicy::layer(rt.metrics.http_authz.clone()))
                // Used by tap.
                .push_http_insert_target::<tls::ConditionalServerTls>()
                .push_http_insert_target::<Remote<ClientAddr>>()
                .arc_new_clone_http()
        })
    }
}

// === impl LogicalPerRequest ===

impl<'a, T> From<&'a T> for LogicalPerRequest
where
    T: Param<Remote<ServerAddr>>,
    T: Param<tls::ConditionalServerTls>,
    T: Param<HttpRoutePermit>,
{
    fn from(target: &'a T) -> Self {
        Self {
            server: target.param(),
            tls: target.param(),
            permit: target.param(),
        }
    }
}

impl<B> svc::router::SelectRoute<http::Request<B>> for LogicalPerRequest {
    type Key = Logical;
    type Error = Infallible;

    fn select(&self, req: &http::Request<B>) -> Result<Self::Key, Infallible> {
        use linkerd_app_core::{
            http_request_authority_addr, http_request_host_addr, CANONICAL_DST_HEADER,
        };
        use std::str::FromStr;

        // Try to read a logical named address from the request. First check the canonical-dst
        // header as set by the client proxy; otherwise fallback to the request's `:authority` or
        // `host` headers. If these values include a numeric address, no logical name will be used.
        // This value is used for profile discovery.
        let logical = req
            .headers()
            .get(CANONICAL_DST_HEADER)
            .and_then(|dst| {
                let dst = dst.to_str().ok()?;
                let addr = NameAddr::from_str(dst).ok()?;
                debug!(%addr, "using {}", CANONICAL_DST_HEADER);
                Some(addr)
            })
            .or_else(|| http_request_authority_addr(req).ok()?.into_name_addr())
            .or_else(|| http_request_host_addr(req).ok()?.into_name_addr());

        Ok(Logical {
            logical,
            addr: self.server,
            tls: self.tls.clone(),
            permit: self.permit.clone(),
            // Use the request's HTTP version (i.e. as modified by orig-proto downgrading).
            http: req
                .version()
                .try_into()
                .expect("HTTP version must be valid"),
            labels: OnceLock::new(),
        })
    }
}

// === impl Route ===

impl Param<profiles::http::Route> for ProfileRoute {
    fn param(&self) -> profiles::http::Route {
        self.route.clone()
    }
}

impl Param<linkerd_app_core::metrics::ProfileRouteLabels> for ProfileRoute {
    fn param(&self) -> linkerd_app_core::metrics::ProfileRouteLabels {
        linkerd_app_core::metrics::ProfileRouteLabels::inbound(
            self.profile.addr.clone(),
            &self.route,
        )
    }
}

impl Param<classify::Request> for ProfileRoute {
    fn param(&self) -> classify::Request {
        self.route.response_classes().clone().into()
    }
}

impl Param<http::ResponseTimeout> for ProfileRoute {
    fn param(&self) -> http::ResponseTimeout {
        http::ResponseTimeout(self.route.timeout())
    }
}

// === impl Profile ===

impl Param<profiles::Receiver> for Profile {
    fn param(&self) -> profiles::Receiver {
        self.profiles.clone()
    }
}

// === impl Logical ===

impl PartialEq for Logical {
    fn eq(&self, other: &Self) -> bool {
        let Self {
            logical,
            addr,
            http,
            tls,
            permit,
            labels: _, // derived from `permit`
        } = self;
        *logical == other.logical
            && *addr == other.addr
            && *http == other.http
            && *tls == other.tls
            && *permit == other.permit
    }
}

impl Eq for Logical {}

impl Hash for Logical {
    fn hash<H: Hasher>(&self, state: &mut H) {
        let Self {
            logical,
            addr,
            http,
            tls,
            permit,
            labels: _, // derived from `permit`
        } = self;
        (logical, addr, http, tls, permit).hash(state);
    }
}

impl From<Profile> for Logical {
    fn from(Profile { logical, .. }: Profile) -> Self {
        logical
    }
}

impl Param<u16> for Logical {
    fn param(&self) -> u16 {
        self.addr.port()
    }
}

impl Param<profiles::LookupAddr> for Logical {
    fn param(&self) -> profiles::LookupAddr {
        profiles::LookupAddr(
            self.logical
                .clone()
                .map(Into::into)
                .unwrap_or_else(|| (*self.addr).into()),
        )
    }
}

impl Param<transport::labels::Key> for Logical {
    fn param(&self) -> transport::labels::Key {
        transport::labels::Key::InboundClient
    }
}

fn endpoint_labels(
    unsafe_authority_labels: bool,
) -> impl svc::ExtractParam<linkerd_app_core::metrics::EndpointLabels, Logical> + Clone {
    move |t: &Logical| -> linkerd_app_core::metrics::EndpointLabels {
        linkerd_app_core::metrics::InboundEndpointLabels {
            tls: t.tls.as_ref().map(|t| t.labels()),
            authority: unsafe_authority_labels
                .then(|| t.logical.as_ref().map(|d| d.as_http_authority()))
                .flatten(),
            target_addr: t.addr.into(),
            policy: t.permit.labels.clone(),
        }
        .into()
    }
}

fn tap_dst_labels(permit: &HttpRoutePermit) -> tap::Labels {
    let srv = &permit.labels.route.server.0;
    let route = &permit.labels.route.route;
    let authz = &permit.labels.authz;
    Arc::new(BTreeMap::from([
        ("srv_group".to_string(), srv.group().to_string()),
        ("srv_kind".to_string(), srv.kind().to_string()),
        ("srv_name".to_string(), srv.name().to_string()),
        ("route_group".to_string(), route.group().to_string()),
        ("route_kind".to_string(), route.kind().to_string()),
        ("route_name".to_string(), route.name().to_string()),
        ("authz_group".to_string(), authz.group().to_string()),
        ("authz_kind".to_string(), authz.kind().to_string()),
        ("authz_name".to_string(), authz.name().to_string()),
    ]))
}

impl tap::Inspect for Logical {
    fn src_addr<B>(&self, req: &http::Request<B>) -> Option<SocketAddr> {
        req.extensions().get::<Remote<ClientAddr>>().map(|a| **a)
    }

    fn src_tls<B>(&self, req: &http::Request<B>) -> tls::ConditionalServerTls {
        req.extensions()
            .get::<tls::ConditionalServerTls>()
            .cloned()
            .unwrap_or(tls::ConditionalServerTls::None(tls::NoServerTls::Disabled))
    }

    fn dst_addr<B>(&self, _: &http::Request<B>) -> Option<SocketAddr> {
        Some(self.addr.into())
    }

    fn dst_labels<B>(&self, _: &http::Request<B>) -> Option<tap::Labels> {
        Some(Arc::clone(
            self.labels.get_or_init(|| tap_dst_labels(&self.permit)),
        ))
    }

    fn dst_tls<B>(&self, _: &http::Request<B>) -> tls::ConditionalClientTls {
        tls::ConditionalClientTls::None(tls::NoClientTls::Loopback)
    }

    fn route_labels<B>(&self, req: &http::Request<B>) -> Option<tap::Labels> {
        req.extensions()
            .get::<profiles::http::Route>()
            .map(|r| r.labels().clone())
    }

    fn is_outbound<B>(&self, _: &http::Request<B>) -> bool {
        false
    }
}

// === impl Http ===

impl Param<Remote<ServerAddr>> for Http {
    fn param(&self) -> Remote<ServerAddr> {
        self.addr
    }
}

impl Param<http::client::Params> for Http {
    fn param(&self) -> http::client::Params {
        self.params.clone()
    }
}

impl Param<transport::labels::Key> for Http {
    fn param(&self) -> transport::labels::Key {
        transport::labels::Key::InboundClient
    }
}

impl Param<proxy_protocol::ConnectionKind> for Http {
    fn param(&self) -> proxy_protocol::ConnectionKind {
        // PROXY protocol is not supported for HTTP.
        proxy_protocol::ConnectionKind::NotOpaque
    }
}

// === impl ClientRescue ===

impl ClientRescue {
    pub fn layer<N>(
    ) -> impl svc::layer::Layer<N, Service = errors::NewRespondService<Self, Self, N>> + Clone {
        errors::respond::layer(Self)
    }
}

impl<T> ExtractParam<Self, T> for ClientRescue {
    #[inline]
    fn extract_param(&self, _: &T) -> Self {
        *self
    }
}

impl ExtractParam<errors::respond::EmitHeaders, Logical> for ClientRescue {
    #[inline]
    fn extract_param(&self, t: &Logical) -> errors::respond::EmitHeaders {
        // Only emit informational headers to meshed peers.
        let emit = t
            .tls
            .value()
            .map(|tls| match tls {
                tls::ServerTls::Established { client_id, .. } => client_id.is_some(),
                _ => false,
            })
            .unwrap_or(false);
        errors::respond::EmitHeaders(emit)
    }
}

impl errors::HttpRescue<Error> for ClientRescue {
    fn rescue(&self, error: Error) -> Result<errors::SyntheticHttpResponse> {
        if errors::is_caused_by::<std::io::Error>(&*error) {
            return Ok(errors::SyntheticHttpResponse::bad_gateway(error));
        }
        if errors::is_caused_by::<errors::ConnectTimeout>(&*error) {
            return Ok(errors::SyntheticHttpResponse::gateway_timeout(error));
        }

        Err(error)
    }
}

// === impl LogicalError ===

impl From<(&Logical, Error)> for LogicalError {
    fn from((logical, source): (&Logical, Error)) -> Self {
        Self {
            logical: logical.logical.clone(),
            addr: logical.addr,
            source,
        }
    }
}

impl fmt::Display for LogicalError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self {
            logical,
            addr,
            source,
        } = self;
        write!(f, "server {addr}")?;
        if let Some(logical) = logical {
            write!(f, ": service {logical}")?;
        }
        write!(f, ": {source}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::policy::Meta;
    use linkerd_app_core::{
        metrics::{RouteAuthzLabels, RouteLabels, ServerLabel},
        svc::router::SelectRoute,
        transport::OrigDstAddr,
    };
    use std::{collections::BTreeMap, sync::Arc};

    struct Target(HttpRoutePermit);

    impl Param<Remote<ServerAddr>> for Target {
        fn param(&self) -> Remote<ServerAddr> {
            Remote(ServerAddr(([127, 0, 0, 1], 80).into()))
        }
    }

    impl Param<tls::ConditionalServerTls> for Target {
        fn param(&self) -> tls::ConditionalServerTls {
            tls::ConditionalServerTls::None(tls::NoServerTls::Disabled)
        }
    }

    impl Param<HttpRoutePermit> for Target {
        fn param(&self) -> HttpRoutePermit {
            self.0.clone()
        }
    }

    #[test]
    fn tap_dst_labels() {
        let meta = |kind: &str, name: &str| {
            Arc::new(Meta::Resource {
                group: "policy.linkerd.io".into(),
                kind: kind.into(),
                name: name.into(),
            })
        };
        let permit = HttpRoutePermit {
            dst: OrigDstAddr(([192, 0, 2, 2], 80).into()),
            labels: RouteAuthzLabels {
                route: RouteLabels {
                    server: ServerLabel(meta("Server", "test-server"), 80),
                    route: meta("HTTPRoute", "test-route"),
                },
                authz: meta("AuthorizationPolicy", "test-authz"),
            },
        };
        let expected = [
            ("srv_group", "policy.linkerd.io"),
            ("srv_kind", "Server"),
            ("srv_name", "test-server"),
            ("route_group", "policy.linkerd.io"),
            ("route_kind", "HTTPRoute"),
            ("route_name", "test-route"),
            ("authz_group", "policy.linkerd.io"),
            ("authz_kind", "AuthorizationPolicy"),
            ("authz_name", "test-authz"),
        ]
        .into_iter()
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect::<BTreeMap<_, _>>();

        let req = http::Request::new(());
        let logical = LogicalPerRequest::from(&Target(permit))
            .select(&req)
            .expect("select is infallible");

        let labels = tap::Inspect::dst_labels(&logical, &req);
        assert_eq!(labels.as_deref(), Some(&expected));
    }
}
