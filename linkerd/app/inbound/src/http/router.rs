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
use linkerd_idle_cache::IdleCache;
use std::{
    fmt,
    net::{IpAddr, SocketAddr},
    time::Duration,
};
use tracing::{debug, debug_span};

pub mod metrics;

/// Logical addresses held in profile discovery per stack.
pub(crate) const MAX_DISCOVERY_ADDRS: usize = 64;

/// Per-client-IP share of `MAX_DISCOVERY_ADDRS`.
pub(crate) const MAX_DISCOVERY_ADDRS_PER_CLIENT: usize = 16;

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
    labels: tap::Labels,
    admission: DiscoveryAdmission,
}

/// Admits logical addresses to profile discovery via per-client and global pools.
/// Clients are keyed by IP, so all connections from one pod share a pool.
#[derive(Clone)]
pub(crate) struct DiscoveryAdmission {
    /// Shared across clients.
    global_limit: IdleCache<(u16, NameAddr), ()>,
    /// Keyed by client IP.
    per_client_limit: IdleCache<Option<IpAddr>, IdleCache<(u16, NameAddr), ()>>,
    /// Idle timeout for all pools.
    idle: Duration,
    /// Refusals, by full pool.
    skipped: metrics::DiscoverySkipped,
}

/// Outcome of `DiscoveryAdmission::admit`.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum Admission {
    Admitted,
    Refused,
}

/// Describes a logical request target.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
struct Logical {
    /// The request's logical destination. Used for profile discovery.
    logical: Option<NameAddr>,
    addr: Remote<ServerAddr>,
    http: http::Variant,
    tls: tls::ConditionalServerTls,
    permit: policy::HttpRoutePermit,
    labels: tap::Labels,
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
    /// Builds the discovery admission state shared by a listener's HTTP stacks.
    pub(crate) fn discovery_admission(&self) -> DiscoveryAdmission {
        DiscoveryAdmission::new(
            self.config.discovery_idle_timeout,
            self.runtime.metrics.discovery_skipped.clone(),
        )
    }

    pub(crate) fn push_http_router<T, P>(
        self,
        profiles: P,
        admission: DiscoveryAdmission,
    ) -> Inbound<svc::ArcNewCloneHttp<T>>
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
                .push(svc::NewOneshotRoute::layer_via(move |t: &policy::Permitted<T>| {
                    LogicalPerRequest::new(t, admission.clone())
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

impl LogicalPerRequest {
    fn new<T>(target: &T, admission: DiscoveryAdmission) -> Self
    where
        T: Param<Remote<ServerAddr>>,
        T: Param<tls::ConditionalServerTls>,
        T: Param<HttpRoutePermit>,
    {
        let permit: HttpRoutePermit = target.param();

        let labels = [
            ("srv", &permit.labels.route.server.0),
            ("route", &permit.labels.route.route),
            ("authz", &permit.labels.authz),
        ]
        .into_iter()
        .flat_map(|(k, v)| {
            [
                (format!("{k}_group"), v.group().to_string()),
                (format!("{k}_kind"), v.kind().to_string()),
                (format!("{k}_name"), v.name().to_string()),
            ]
        })
        .collect::<std::collections::BTreeMap<_, _>>();

        Self {
            server: target.param(),
            tls: target.param(),
            permit,
            labels: labels.into(),
            admission,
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

        // A name refused by a pool is routed as if the request had no logical name.
        let client = req.extensions().get::<Remote<ClientAddr>>().map(|a| a.ip());
        let port = self.server.port();

        let logical = logical.and_then(|addr| match self.admission.admit(client, port, &addr) {
            Admission::Admitted => Some(addr),
            Admission::Refused => None,
        });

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
            labels: self.labels.clone(),
        })
    }
}

// === impl DiscoveryAdmission ===

impl DiscoveryAdmission {
    pub(crate) fn new(idle: Duration, skipped: metrics::DiscoverySkipped) -> Self {
        Self {
            global_limit: IdleCache::new_with_limit(idle, MAX_DISCOVERY_ADDRS),
            per_client_limit: IdleCache::new(idle),
            idle,
            skipped,
        }
    }

    /// Decides whether `client` may use `addr` for profile discovery.
    fn admit(&self, client: Option<IpAddr>, port: u16, addr: &NameAddr) -> Admission {
        let idle_duration = self.idle;
        let key = (port, addr.clone());
        let per_client_pool = self.per_client_limit.get_or_insert_with(client, |_| {
            IdleCache::new_with_limit(idle_duration, MAX_DISCOVERY_ADDRS_PER_CLIENT)
        });

        // A refusal leaves the other pool untouched: a client slot is taken
        // only after the global one.
        let refused = match per_client_pool.get(&key) {
            Some(_slot) => match self.global_limit.try_get_or_insert_with(key, |_| ()) {
                Some(_slot) => None,
                None => Some("global"),
            },
            None if per_client_pool.is_full() => Some("per_client"),
            None => match self
                .global_limit
                .try_get_or_insert_with(key.clone(), |_| ())
            {
                None => Some("global"),
                // A concurrent fill can still take the last client slot.
                Some(_slot) => match per_client_pool.try_get_or_insert_with(key, |_| ()) {
                    Some(_slot) => None,
                    None => Some("per_client"),
                },
            },
        };

        match refused {
            None => Admission::Admitted,
            Some("per_client") => {
                debug!(%addr, port, ?client, "Skipping discovery, client pool is full");
                self.skipped
                    .get_or_create(&[("reason", "per_client")])
                    .inc();
                Admission::Refused
            }
            Some(_) => {
                debug!(%addr, port, ?client, "Skipping discovery, global pool is full");
                self.skipped.get_or_create(&[("reason", "global")]).inc();
                Admission::Refused
            }
        }
    }
}

impl fmt::Debug for DiscoveryAdmission {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("DiscoveryAdmission")
            .field("idle", &self.idle)
            .finish_non_exhaustive()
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
        Some(self.labels.clone())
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

    const IDLE: Duration = Duration::from_secs(20);

    /// Admission under test plus the metric family handed to it.
    struct Pools {
        /// Admission under test.
        admission: DiscoveryAdmission,
        /// Skip counters shared with `admission`.
        skipped: metrics::DiscoverySkipped,
    }

    impl Pools {
        /// Builds an admission with `IDLE` and a fresh skip counter family.
        fn new() -> Self {
            let skipped = metrics::DiscoverySkipped::default();
            Self {
                admission: DiscoveryAdmission::new(IDLE, skipped.clone()),
                skipped,
            }
        }

        /// Offers name `i` of client `n` on `port`.
        fn admit(&self, n: usize, port: u16, i: usize) -> Admission {
            let client = IpAddr::from([10, 0, 0, u8::try_from(n).unwrap()]);
            let addr = format!("c{n}-s{i}.ns.svc.cluster.local:80")
                .parse()
                .unwrap();
            self.admission.admit(Some(client), port, &addr)
        }

        /// Admits `MAX_DISCOVERY_ADDRS_PER_CLIENT` names for client `n`, asserting each.
        fn fill_client(&self, n: usize) {
            for i in 0..MAX_DISCOVERY_ADDRS_PER_CLIENT {
                assert_eq!(
                    self.admit(n, 80, i),
                    Admission::Admitted,
                    "client {n} refused within its pool at name {i}"
                );
            }
        }

        /// Fills the global pool from client `n` on, with `admitted` names already held.
        ///
        /// Returns the first unused client.
        fn fill_global(&self, mut n: usize, mut admitted: usize) -> usize {
            // Each client takes up to its share until the global pool is full.
            while admitted < MAX_DISCOVERY_ADDRS {
                let take = (MAX_DISCOVERY_ADDRS - admitted).min(MAX_DISCOVERY_ADDRS_PER_CLIENT);
                for i in 0..take {
                    assert_eq!(
                        self.admit(n, 80, i),
                        Admission::Admitted,
                        "client {n} refused at name {i} with {admitted} names held"
                    );
                }
                admitted += take;
                n += 1;
            }
            n
        }

        /// Returns the skip count for `reason`.
        fn skipped(&self, reason: &'static str) -> u64 {
            self.skipped.get_or_create(&[("reason", reason)]).get()
        }
    }

    /// The global pool holds `MAX_DISCOVERY_ADDRS` names across clients and a global refusal takes no client slot.
    ///
    /// Fills the global pool, then overfills a new client, catching a wrong global size or a client slot taken on refusal.
    #[tokio::test(flavor = "current_thread")]
    async fn global_refusal_takes_no_client_slot() {
        tokio::time::pause();
        let pools = Pools::new();
        let next = pools.fill_global(1, 0);

        // Past its own share, a new client is still refused as `global`.
        let offered = MAX_DISCOVERY_ADDRS_PER_CLIENT + 1;
        for i in 0..offered {
            assert_eq!(
                pools.admit(next, 80, i),
                Admission::Refused,
                "client {next} admitted past the global pool at name {i}"
            );
        }
        assert_eq!(pools.skipped("global"), u64::try_from(offered).unwrap());
        assert_eq!(pools.skipped("per_client"), 0);
    }

    /// A client holds `MAX_DISCOVERY_ADDRS_PER_CLIENT` names and a client refusal takes no global slot.
    ///
    /// Overfills client 1, then fills the rest from other clients, catching a wrong client size or a global slot taken on refusal.
    #[tokio::test(flavor = "current_thread")]
    async fn full_client_pool_takes_no_global_slot() {
        tokio::time::pause();
        let pools = Pools::new();
        pools.fill_client(1);

        // One more is refused as `per_client`.
        assert_eq!(
            pools.admit(1, 80, MAX_DISCOVERY_ADDRS_PER_CLIENT),
            Admission::Refused,
            "client 1 held more than {MAX_DISCOVERY_ADDRS_PER_CLIENT} names"
        );
        assert_eq!(pools.skipped("per_client"), 1);

        // The other clients take every remaining global slot.
        pools.fill_global(2, MAX_DISCOVERY_ADDRS_PER_CLIENT);
        assert_eq!(pools.skipped("global"), 0);
    }

    /// Pool slots free once their names go idle.
    ///
    /// Fills client 1, waits out the idle timeout and retries, catching slots never freed.
    #[tokio::test(flavor = "current_thread")]
    async fn slots_free_after_idle() {
        tokio::time::pause();
        let pools = Pools::new();
        pools.fill_client(1);
        assert_eq!(
            pools.admit(1, 80, MAX_DISCOVERY_ADDRS_PER_CLIENT),
            Admission::Refused,
            "client 1 held more than {MAX_DISCOVERY_ADDRS_PER_CLIENT} names"
        );

        // `admit` holds no handle, so all entries go idle.
        tokio::time::sleep(IDLE * 2).await;

        // The refused name now fits.
        assert_eq!(
            pools.admit(1, 80, MAX_DISCOVERY_ADDRS_PER_CLIENT),
            Admission::Admitted,
            "client 1 refused after idle"
        );
    }

    /// The pool key includes the orig-dst port.
    ///
    /// Offers one name on more ports than a pool holds, catching a key on the name alone.
    #[tokio::test(flavor = "current_thread")]
    async fn pool_key_includes_port() {
        tokio::time::pause();
        let pools = Pools::new();
        let ports = u16::try_from(MAX_DISCOVERY_ADDRS_PER_CLIENT).unwrap();

        // Each port takes a slot.
        for port in 1..=ports {
            assert_eq!(
                pools.admit(1, port, 0),
                Admission::Admitted,
                "name refused within the pool on port {port}"
            );
        }

        // One port too many is refused.
        assert_eq!(
            pools.admit(1, ports + 1, 0),
            Admission::Refused,
            "one name held more than {MAX_DISCOVERY_ADDRS_PER_CLIENT} slots across ports"
        );
    }
}
