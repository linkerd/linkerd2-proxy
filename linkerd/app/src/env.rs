use crate::{dns, gateway, inbound, outbound, policy, spire, trace_collector};
use linkerd_app_core::{
    addr,
    config::*,
    control::{Config as ControlConfig, ControlAddr},
    proxy::{
        http::{h1, h2, HeaderName},
        tap,
    },
    tls,
    transport::{Backlog, DualListenAddr, Keepalive, ListenAddr, UserTimeout},
    AddrMatch, Conditional, IpMatch, IpNet,
};
use std::{collections::HashSet, net::SocketAddr, path::PathBuf, sync::Arc, time::Duration};
use thiserror::Error;
use tracing::{debug, error, info, warn};

mod control;
mod http2;
mod identity;
mod trace;
mod types;

use self::types::*;

/// The strings used to build a configuration.
pub trait Strings {
    /// Retrieves the value for the key `key`.
    ///
    /// `key` must be one of the `ENV_` values below.
    fn get(&self, key: &str) -> Result<Option<String>, EnvError>;
}

/// An implementation of `Strings` that reads the values from environment variables.
pub struct Env;

/// Errors produced when loading a `Config` struct.
#[derive(Clone, Debug, Error)]
pub enum EnvError {
    #[error("invalid environment variable")]
    InvalidEnvVar,
    #[error("no destination service configured")]
    NoDestinationAddress,
    #[error("no policy service configured")]
    NoPolicyAddress,
    #[error("linkerd identity requires a TLS Id and server name to be the same")]
    TlsIdAndServerNameNotMatching,
}

#[derive(Debug, Error, Eq, PartialEq)]
pub enum ParseError {
    #[error("not a valid duration")]
    NotADuration,
    #[error("not a valid DNS domain suffix")]
    NotADomainSuffix,
    #[error("not a boolean value: {0}")]
    NotABool(
        #[from]
        #[source]
        std::str::ParseBoolError,
    ),
    #[error("not an integer: {0}")]
    NotAnInteger(
        #[from]
        #[source]
        std::num::ParseIntError,
    ),
    #[error("not a floating-point number: {0}")]
    NotAFloat(
        #[from]
        #[source]
        std::num::ParseFloatError,
    ),
    #[error("not a valid subnet mask")]
    NotANetwork,
    #[error("host is not an IP address")]
    HostIsNotAnIpAddress,
    #[error("not a valid IP address: {0}")]
    NotAnIp(
        #[from]
        #[source]
        std::net::AddrParseError,
    ),
    #[error("not a valid port range")]
    NotAPortRange,
    #[error("not a valid header name")]
    NotAHeaderName,
    #[error("{0}")]
    AddrError(#[source] addr::Error),
    #[error("only two addresses are supported")]
    TooManyAddrs,
    #[error("not a valid identity name")]
    NameError,
    #[error("could not read token source")]
    InvalidTokenSource,
    #[error("invalid trust anchors")]
    InvalidTrustAnchors,
    #[error("not a valid port policy: {0}")]
    InvalidPortPolicy(String),

    #[error("authority labels may only be set to 'unsafe'")]
    NotAnAuthorityLabelsSetting,
}

// Environment variables to look at when loading the configuration
pub const ENV_OUTBOUND_LISTEN_ADDR: &str = "LINKERD2_PROXY_OUTBOUND_LISTEN_ADDR";
pub const ENV_OUTBOUND_LISTEN_ADDRS: &str = "LINKERD2_PROXY_OUTBOUND_LISTEN_ADDRS";
pub const ENV_INBOUND_LISTEN_ADDR: &str = "LINKERD2_PROXY_INBOUND_LISTEN_ADDR";
pub const ENV_CONTROL_LISTEN_ADDR: &str = "LINKERD2_PROXY_CONTROL_LISTEN_ADDR";
pub const ENV_ADMIN_LISTEN_ADDR: &str = "LINKERD2_PROXY_ADMIN_LISTEN_ADDR";

pub const ENV_METRICS_RETAIN_IDLE: &str = "LINKERD2_PROXY_METRICS_RETAIN_IDLE";

pub const ENV_SHUTDOWN_ENDPOINT_ENABLED: &str = "LINKERD2_PROXY_SHUTDOWN_ENDPOINT_ENABLED";

const ENV_INGRESS_MODE: &str = "LINKERD2_PROXY_INGRESS_MODE";

const ENV_INBOUND_HTTP_QUEUE_CAPACITY: &str = "LINKERD2_PROXY_INBOUND_HTTP_QUEUE_CAPACITY";
const ENV_INBOUND_HTTP_FAILFAST_TIMEOUT: &str = "LINKERD2_PROXY_INBOUND_HTTP_FAILFAST_TIMEOUT";

const ENV_OUTBOUND_TCP_QUEUE_CAPACITY: &str = "LINKERD2_PROXY_OUTBOUND_TCP_QUEUE_CAPACITY";
const ENV_OUTBOUND_TCP_FAILFAST_TIMEOUT: &str = "LINKERD2_PROXY_OUTBOUND_TCP_FAILFAST_TIMEOUT";
const ENV_OUTBOUND_HTTP_QUEUE_CAPACITY: &str = "LINKERD2_PROXY_OUTBOUND_HTTP_QUEUE_CAPACITY";
const ENV_OUTBOUND_HTTP_FAILFAST_TIMEOUT: &str = "LINKERD2_PROXY_OUTBOUND_HTTP_FAILFAST_TIMEOUT";

pub const ENV_INBOUND_DETECT_TIMEOUT: &str = "LINKERD2_PROXY_INBOUND_DETECT_TIMEOUT";
const ENV_OUTBOUND_DETECT_TIMEOUT: &str = "LINKERD2_PROXY_OUTBOUND_DETECT_TIMEOUT";

const ENV_INBOUND_CONNECT_TIMEOUT: &str = "LINKERD2_PROXY_INBOUND_CONNECT_TIMEOUT";
const ENV_OUTBOUND_CONNECT_TIMEOUT: &str = "LINKERD2_PROXY_OUTBOUND_CONNECT_TIMEOUT";

const ENV_INBOUND_ACCEPT_KEEPALIVE: &str = "LINKERD2_PROXY_INBOUND_ACCEPT_KEEPALIVE";
const ENV_OUTBOUND_ACCEPT_KEEPALIVE: &str = "LINKERD2_PROXY_OUTBOUND_ACCEPT_KEEPALIVE";

const ENV_INBOUND_CONNECT_KEEPALIVE: &str = "LINKERD2_PROXY_INBOUND_CONNECT_KEEPALIVE";
const ENV_OUTBOUND_CONNECT_KEEPALIVE: &str = "LINKERD2_PROXY_OUTBOUND_CONNECT_KEEPALIVE";

const ENV_INBOUND_ACCEPT_USER_TIMEOUT: &str = "LINKERD2_PROXY_INBOUND_ACCEPT_USER_TIMEOUT";
const ENV_OUTBOUND_ACCEPT_USER_TIMEOUT: &str = "LINKERD2_PROXY_OUTBOUND_ACCEPT_USER_TIMEOUT";

const ENV_INBOUND_CONNECT_USER_TIMEOUT: &str = "LINKERD2_PROXY_INBOUND_CONNECT_USER_TIMEOUT";
const ENV_OUTBOUND_CONNECT_USER_TIMEOUT: &str = "LINKERD2_PROXY_OUTBOUND_CONNECT_USER_TIMEOUT";

const ENV_INBOUND_TCP_LISTEN_BACKLOG: &str = "LINKERD2_PROXY_INBOUND_TCP_LISTEN_BACKLOG";
const ENV_OUTBOUND_TCP_LISTEN_BACKLOG: &str = "LINKERD2_PROXY_OUTBOUND_TCP_LISTEN_BACKLOG";

const ENV_INBOUND_MAX_IDLE_CONNS_PER_ENDPOINT: &str = "LINKERD2_PROXY_MAX_IDLE_CONNS_PER_ENDPOINT";
const ENV_OUTBOUND_MAX_IDLE_CONNS_PER_ENDPOINT: &str =
    "LINKERD2_PROXY_OUTBOUND_MAX_IDLE_CONNS_PER_ENDPOINT";

pub const ENV_INBOUND_MAX_IN_FLIGHT: &str = "LINKERD2_PROXY_INBOUND_MAX_IN_FLIGHT";
pub const ENV_OUTBOUND_MAX_IN_FLIGHT: &str = "LINKERD2_PROXY_OUTBOUND_MAX_IN_FLIGHT";

const ENV_OUTBOUND_DISABLE_INFORMATIONAL_HEADERS: &str =
    "LINKERD2_PROXY_OUTBOUND_DISABLE_INFORMATIONAL_HEADERS";

const ENV_OUTBOUND_METRICS_HOSTNAME_LABELS: &str =
    "LINKERD2_PROXY_OUTBOUND_METRICS_HOSTNAME_LABELS";
const ENV_INBOUND_METRICS_AUTHORITY_LABELS: &str =
    "LINKERD2_PROXY_INBOUND_METRICS_AUTHORITY_LABELS";

const ENV_TRACE_ATTRIBUTES_PATH: &str = "LINKERD2_PROXY_TRACE_ATTRIBUTES_PATH";
const ENV_TRACE_SERVICE_NAME: &str = "LINKERD2_PROXY_TRACE_SERVICE_NAME";
const ENV_TRACE_EXTRA_ATTRIBUTES: &str = "LINKERD2_PROXY_TRACE_EXTRA_ATTRIBUTES";
// This doesn't have the LINKERD2_ prefix because it is a conventional env var from OpenTelemetry:
// https://opentelemetry.io/docs/specs/otel/configuration/sdk-environment-variables/#general-sdk-configuration
const ENV_OTEL_TRACE_ATTRIBUTES: &str = "OTEL_RESOURCE_ATTRIBUTES";

/// Constrains which destination names may be used for profile/route discovery.
///
/// The value is a comma-separated list of domain name suffixes that may be
/// resolved via the destination service. A value of `.` indicates that all
/// domains should be discovered via the service.
///
/// If specified and empty, the destination service is not used for route discovery.
///
/// If unspecified, a default value is used.
pub const ENV_DESTINATION_PROFILE_SUFFIXES: &str = "LINKERD2_PROXY_DESTINATION_PROFILE_SUFFIXES";

/// Constrains which destination addresses may be used for profile/route discovery.
///
/// The value is a comma-separated list of networks that may be
/// resolved via the destination service.
///
/// If specified and empty, the destination service is not used for route discovery.
///
/// If unspecified, a default value is used.
pub const ENV_DESTINATION_PROFILE_NETWORKS: &str = "LINKERD2_PROXY_DESTINATION_PROFILE_NETWORKS";

/// Constrains which destination names are permitted.
///
/// If unspecified or empty, no inbound gateway is configured.
pub const ENV_INBOUND_GATEWAY_SUFFIXES: &str = "LINKERD2_PROXY_INBOUND_GATEWAY_SUFFIXES";

// These *disable* our protocol detection for connections whose SO_ORIGINAL_DST
// has a port in the provided list.
pub const ENV_INBOUND_PORTS_DISABLE_PROTOCOL_DETECTION: &str =
    "LINKERD2_PROXY_INBOUND_PORTS_DISABLE_PROTOCOL_DETECTION";

/// Ports for which the proxy should prepend a HAProxy PROXY protocol v2
/// header (carrying the real client address and, when available, its
/// verified mTLS identity) onto the TCP connection opened to the local
/// application.
pub const ENV_INBOUND_PORTS_PROXY_PROTOCOL_V2: &str =
    "LINKERD2_PROXY_INBOUND_PORTS_PROXY_PROTOCOL_V2";

pub const ENV_INBOUND_PORTS_REQUIRE_IDENTITY: &str =
    "LINKERD2_PROXY_INBOUND_PORTS_REQUIRE_IDENTITY";

pub const ENV_INBOUND_PORTS_REQUIRE_TLS: &str = "LINKERD2_PROXY_INBOUND_PORTS_REQUIRE_TLS";

/// Configures the default port policy for inbound connections.
///
/// This must parse to a valid port policy (one of: `deny`, `authenticated`,
/// `unauthenticated`, or `tls-unauthenticated` ).
///
/// By default, this is `unauthenticated`.
pub const ENV_INBOUND_DEFAULT_POLICY: &str = "LINKERD2_PROXY_INBOUND_DEFAULT_POLICY";

/// Configures the default policy for outbound connections: whether the proxy
/// may fall back to a cleartext connection to a target endpoint that has no
/// mesh identity.
///
/// The proxy accepts only the subset of the inbound value vocabulary that maps
/// to meaningful outbound behavior: `all-unauthenticated` (permit cleartext to
/// unmeshed targets — today's behavior), `all-authenticated` (require a mesh
/// identity for every outbound endpoint), and `cluster-authenticated` (require
/// a mesh identity only for endpoints within the cluster networks).
///
/// By default, this is `all-unauthenticated`.
pub const ENV_OUTBOUND_DEFAULT_POLICY: &str = "LINKERD2_PROXY_OUTBOUND_DEFAULT_POLICY";

pub const ENV_INBOUND_PORTS: &str = "LINKERD2_PROXY_INBOUND_PORTS";
pub const ENV_POLICY_SVC_BASE: &str = "LINKERD2_PROXY_POLICY_SVC";
pub const ENV_POLICY_WORKLOAD: &str = "LINKERD2_PROXY_POLICY_WORKLOAD";
pub const ENV_POLICY_CLUSTER_NETWORKS: &str = "LINKERD2_PROXY_POLICY_CLUSTER_NETWORKS";

pub const ENV_INBOUND_IPS: &str = "LINKERD2_PROXY_INBOUND_IPS";

pub const ENV_IDENTITY_DISABLED: &str = "LINKERD2_PROXY_IDENTITY_DISABLED";
pub const ENV_IDENTITY_DIR: &str = "LINKERD2_PROXY_IDENTITY_DIR";
pub const ENV_IDENTITY_TRUST_ANCHORS: &str = "LINKERD2_PROXY_IDENTITY_TRUST_ANCHORS";
pub const ENV_IDENTITY_TOKEN_FILE: &str = "LINKERD2_PROXY_IDENTITY_TOKEN_FILE";
pub const ENV_IDENTITY_MIN_REFRESH: &str = "LINKERD2_PROXY_IDENTITY_MIN_REFRESH";
pub const ENV_IDENTITY_MAX_REFRESH: &str = "LINKERD2_PROXY_IDENTITY_MAX_REFRESH";

/// This config is here for backwards compatibility. If set, both the tls id and the server
/// name will be set to the value specified in this config. The values needs to be a DNS
/// name
pub const ENV_IDENTITY_IDENTITY_LOCAL_NAME: &str = "LINKERD2_PROXY_IDENTITY_LOCAL_NAME";
/// Configures the TLS Id of the proxy inbound server. The value is expected to match the
/// DNS or URI SAN of the leaf certificate that will be provisioned to this proxy.
pub const ENV_IDENTITY_IDENTITY_SERVER_ID: &str = "LINKERD2_PROXY_IDENTITY_SERVER_ID";
/// Configures the server name of this proxy. This value is expected to match the value
/// that clients include in the SNI extension of the ClientHello, whenever they try to
/// establish a TLS connection that shall be terminated by this proxy
pub const ENV_IDENTITY_IDENTITY_SERVER_NAME: &str = "LINKERD2_PROXY_IDENTITY_SERVER_NAME";

// If this config is set, then the proxy will be configured to use Spire as identity
// provider. On Unix systems this needs to be a path to a UDS while on Windows - a
// named pipe path.
pub const ENV_IDENTITY_SPIRE_WORKLOAD_API_ADDRESS: &str =
    "LINKERD2_PROXY_IDENTITY_SPIRE_WORKLOAD_API_ADDRESS";
pub const ENV_IDENTITY_SPIRE_SOCKET: &str = "LINKERD2_PROXY_IDENTITY_SPIRE_SOCKET";

pub const IDENTITY_SPIRE_BASE: &str = "LINKERD2_PROXY_IDENTITY_SPIRE";
const DEFAULT_SPIRE_BACKOFF: ExponentialBackoff =
    ExponentialBackoff::new_unchecked(Duration::from_millis(100), Duration::from_secs(1), 0.1);
const SPIFFE_ID_URI_SCHEME: &str = "spiffe";

pub const ENV_IDENTITY_SVC_BASE: &str = "LINKERD2_PROXY_IDENTITY_SVC";

pub const ENV_DESTINATION_SVC_BASE: &str = "LINKERD2_PROXY_DESTINATION_SVC";

pub const ENV_HOSTNAME: &str = "HOSTNAME";

pub const ENV_TRACE_COLLECTOR_SVC_BASE: &str = "LINKERD2_PROXY_TRACE_COLLECTOR_SVC";

pub const ENV_DESTINATION_CONTEXT: &str = "LINKERD2_PROXY_DESTINATION_CONTEXT";
pub const ENV_DESTINATION_PROFILE_INITIAL_TIMEOUT: &str =
    "LINKERD2_PROXY_DESTINATION_PROFILE_INITIAL_TIMEOUT";

pub const ENV_TAP_SVC_NAME: &str = "LINKERD2_PROXY_TAP_SVC_NAME";

/// The maximum number of concurrent tap connections permitted, without regard
/// to the caller's identity.
pub const ENV_TAP_CONCURRENT: &str = "LINKERD2_PROXY_TAP_CONCURRENT";
/// The maximum lifetime of a tap connection.
pub const ENV_TAP_LIFETIME: &str = "LINKERD2_PROXY_TAP_LIFETIME";
/// A comma-separated allow-list of header names that a cluster administrator
/// permits to be included in tap output when a tap client requests header
/// extraction. If unset, a built-in default of safe headers is used. If set
/// to an empty string, no headers are extracted.
pub const ENV_TAP_HEADERS_ALLOW: &str = "LINKERD2_PROXY_TAP_HEADERS_ALLOW";

/// Configures a minimum value for the TTL of DNS lookups.
///
/// Lookups with TTLs below this value will use this value instead.
const ENV_DNS_MIN_TTL: &str = "LINKERD2_PROXY_DNS_MIN_TTL";
/// Configures a maximum value for the TTL of DNS lookups.
///
/// Lookups with TTLs above this value will use this value instead.
const ENV_DNS_MAX_TTL: &str = "LINKERD2_PROXY_DNS_MAX_TTL";

/// Configure the stream or connection level flow control setting for HTTP2.
///
/// If unspecified, the default value of 65,535 is used.
const ENV_INITIAL_STREAM_WINDOW_SIZE: &str = "LINKERD2_PROXY_HTTP2_INITIAL_STREAM_WINDOW_SIZE";
const ENV_INITIAL_CONNECTION_WINDOW_SIZE: &str =
    "LINKERD2_PROXY_HTTP2_INITIAL_CONNECTION_WINDOW_SIZE";

/// Configure the maximum size of header list that the sender is prepared to accept.
const ENV_HTTP2_SETTINGS_MAX_HEADER_LIST_SIZE: &str =
    "LINKERD2_PROXY_HTTP2_SETTINGS_MAX_HEADER_LIST_SIZE";

const ENV_INBOUND_HTTP1_CONNECTION_POOL_IDLE_TIMEOUT: &str =
    "LINKERD2_PROXY_INBOUND_HTTP1_CONNECTION_POOL_IDLE_TIMEOUT";
const ENV_OUTBOUND_HTTP1_CONNECTION_POOL_IDLE_TIMEOUT: &str =
    "LINKERD2_PROXY_OUTBOUND_HTTP1_CONNECTION_POOL_IDLE_TIMEOUT";

const ENV_SHUTDOWN_GRACE_PERIOD: &str = "LINKERD2_PROXY_SHUTDOWN_GRACE_PERIOD";

// Default values for various configuration fields
const DEFAULT_OUTBOUND_LISTEN_ADDR: &str = "127.0.0.1:4140";
pub const DEFAULT_INBOUND_LISTEN_ADDR: &str = "0.0.0.0:4143";
pub const DEFAULT_CONTROL_LISTEN_ADDR: &str = "0.0.0.0:4190";

const DEFAULT_ADMIN_LISTEN_ADDR: &str = "127.0.0.1:4191";
const DEFAULT_METRICS_RETAIN_IDLE: Duration = Duration::from_secs(10 * 60);

const DEFAULT_INBOUND_HTTP_QUEUE_CAPACITY: usize = 10_000;
const DEFAULT_INBOUND_HTTP_FAILFAST_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_INBOUND_DETECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_INBOUND_CONNECT_TIMEOUT: Duration = Duration::from_millis(300);
const DEFAULT_INBOUND_CONNECT_BACKOFF: ExponentialBackoff =
    ExponentialBackoff::new_unchecked(Duration::from_millis(100), Duration::from_secs(10), 0.1);

const DEFAULT_OUTBOUND_TCP_QUEUE_CAPACITY: usize = 10_000;
const DEFAULT_OUTBOUND_TCP_FAILFAST_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_OUTBOUND_HTTP_QUEUE_CAPACITY: usize = 10_000;
const DEFAULT_OUTBOUND_HTTP_FAILFAST_TIMEOUT: Duration = Duration::from_secs(3);
const DEFAULT_OUTBOUND_DETECT_TIMEOUT: Duration = Duration::from_secs(10);
const DEFAULT_OUTBOUND_CONNECT_TIMEOUT: Duration = Duration::from_secs(1);
const DEFAULT_OUTBOUND_CONNECT_BACKOFF: ExponentialBackoff =
    ExponentialBackoff::new_unchecked(Duration::from_millis(100), Duration::from_secs(60), 0.1);

const DEFAULT_CONTROL_QUEUE_CAPACITY: usize = 100;
const DEFAULT_CONTROL_FAILFAST_TIMEOUT: Duration = Duration::from_secs(10);

const DEFAULT_INITIAL_STREAM_WINDOW_SIZE: u32 = 65_535; // Protocol default
const DEFAULT_INITIAL_CONNECTION_WINDOW_SIZE: u32 = 1048576; // 1MB ~ 16 streams at capacity

// 2 minutes seems like a reasonable amount of time to wait for connections to close...
const DEFAULT_SHUTDOWN_GRACE_PERIOD: Duration = Duration::from_secs(2 * 60);

// This configuration limits the amount of time Linkerd retains cached clients &
// connections for a given destination ip:port, as referenced by the application
// client.
//
// After this timeout expires, the proxy will need to re-resolve destination
// metadata. The outbound default of 5s matches Kubernetes' default DNS TTL. On
// the outbound side, especially, we want to use a limited idle timeout since
// stale clients/connections can have a severe memory impact, especially when
// the application communicates with many destinations.
const ENV_OUTBOUND_DISCOVERY_IDLE_TIMEOUT: &str = "LINKERD2_PROXY_OUTBOUND_DISCOVERY_IDLE_TIMEOUT";
const DEFAULT_OUTBOUND_DISCOVERY_IDLE_TIMEOUT: Duration = Duration::from_secs(5);

// On the inbound side, we may lookup per-port policy or per-service profile
// configuration. We are more permissive in retaining inbound configuration,
// because we expect this to be a generally lower-cardinality set of
// configurations to discover.
const ENV_INBOUND_DISCOVERY_IDLE_TIMEOUT: &str = "LINKERD2_PROXY_INBOUND_DISCOVERY_IDLE_TIMEOUT";
const DEFAULT_INBOUND_DISCOVERY_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

// XXX This default inbound connection idle timeout should be less than or equal
// to the server's idle timeout so that we don't try to reuse a connection as it
// is being timed out of the server.
//
// TODO(ver) this should be made configurable per-server from the proxy API.
const DEFAULT_INBOUND_HTTP1_CONNECTION_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(3);

// TODO(ver) This should be configurable at the load balancer level.
const DEFAULT_OUTBOUND_HTTP1_CONNECTION_POOL_IDLE_TIMEOUT: Duration = Duration::from_secs(3);

// By default, we limit the number of connections that may be opened per-host.
// We pick a high number (10k) that shouldn't interfere with most workloads, but
// will prevent issues with our outbound HTTP client from exhausting the file
// descriptors available to the process.
const DEFAULT_INBOUND_MAX_IDLE_CONNS_PER_ENDPOINT: usize = 10_000;
const DEFAULT_OUTBOUND_MAX_IDLE_CONNS_PER_ENDPOINT: usize = 10_000;

// These settings limit the number of requests that have not received responses,
// including those buffered in the proxy and dispatched to the destination
// service.
const DEFAULT_INBOUND_MAX_IN_FLIGHT: usize = 100_000;
const DEFAULT_OUTBOUND_MAX_IN_FLIGHT: usize = 100_000;

// The default maximum number of concurrent tap connections permitted,
// without regard to the caller's identity.
const DEFAULT_TAP_CONCURRENT: usize = 100;
// The default tap lifetime of a connection in seconds
const DEFAULT_TAP_LIFETIME: Duration = Duration::from_secs(90);

const DEFAULT_DESTINATION_PROFILE_SUFFIXES: &str = "svc.cluster.local.";
const DEFAULT_DESTINATION_PROFILE_SKIP_TIMEOUT: Duration = Duration::from_millis(500);

const DEFAULT_IDENTITY_MIN_REFRESH: Duration = Duration::from_secs(10);
const DEFAULT_IDENTITY_MAX_REFRESH: Duration = Duration::from_secs(60 * 60 * 24);

const INBOUND_CONNECT_BASE: &str = "INBOUND_CONNECT";
const OUTBOUND_CONNECT_BASE: &str = "OUTBOUND_CONNECT";

/// Load a `App` by reading ENV variables.
pub fn parse_config<S: Strings>(strings: &S) -> Result<super::Config, EnvError> {
    // Parse all the environment variables. `parse` will log any errors so
    // defer returning any errors until all of them have been parsed.
    let outbound_listener_addr = parse(strings, ENV_OUTBOUND_LISTEN_ADDR, parse_socket_addr);
    let outbound_listener_addrs = parse(strings, ENV_OUTBOUND_LISTEN_ADDRS, parse_socket_addrs);
    let inbound_listener_addr = parse(strings, ENV_INBOUND_LISTEN_ADDR, parse_socket_addr);
    let admin_listener_addr = parse(strings, ENV_ADMIN_LISTEN_ADDR, parse_socket_addr);

    let inbound_detect_timeout = parse(strings, ENV_INBOUND_DETECT_TIMEOUT, parse_duration);
    let inbound_connect_timeout = parse(strings, ENV_INBOUND_CONNECT_TIMEOUT, parse_duration);
    let inbound_http_queue_capacity = parse(strings, ENV_INBOUND_HTTP_QUEUE_CAPACITY, parse_number);
    let inbound_http_failfast_timeout =
        parse(strings, ENV_INBOUND_HTTP_FAILFAST_TIMEOUT, parse_duration);

    let outbound_detect_timeout = parse(strings, ENV_OUTBOUND_DETECT_TIMEOUT, parse_duration);
    let outbound_tcp_queue_capacity = parse(strings, ENV_OUTBOUND_TCP_QUEUE_CAPACITY, parse_number);
    let outbound_tcp_failfast_timeout =
        parse(strings, ENV_OUTBOUND_TCP_FAILFAST_TIMEOUT, parse_duration);
    let outbound_http_queue_capacity =
        parse(strings, ENV_OUTBOUND_HTTP_QUEUE_CAPACITY, parse_number);
    let outbound_http_failfast_timeout =
        parse(strings, ENV_OUTBOUND_HTTP_FAILFAST_TIMEOUT, parse_duration);
    let outbound_connect_timeout = parse(strings, ENV_OUTBOUND_CONNECT_TIMEOUT, parse_duration);

    let inbound_accept_keepalive = parse(strings, ENV_INBOUND_ACCEPT_KEEPALIVE, parse_duration);
    let outbound_accept_keepalive = parse(strings, ENV_OUTBOUND_ACCEPT_KEEPALIVE, parse_duration);

    let inbound_tcp_listen_backlog =
        parse(strings, ENV_INBOUND_TCP_LISTEN_BACKLOG, parse_number::<u32>);
    let outbound_tcp_listen_backlog = parse(
        strings,
        ENV_OUTBOUND_TCP_LISTEN_BACKLOG,
        parse_number::<u32>,
    );

    let inbound_connect_keepalive = parse(strings, ENV_INBOUND_CONNECT_KEEPALIVE, parse_duration);
    let outbound_connect_keepalive = parse(strings, ENV_OUTBOUND_CONNECT_KEEPALIVE, parse_duration);

    let inbound_accept_user_timeout =
        parse(strings, ENV_INBOUND_ACCEPT_USER_TIMEOUT, parse_duration);
    let outbound_accept_user_timeout =
        parse(strings, ENV_OUTBOUND_ACCEPT_USER_TIMEOUT, parse_duration);

    let inbound_connect_user_timeout =
        parse(strings, ENV_INBOUND_CONNECT_USER_TIMEOUT, parse_duration);
    let outbound_connect_user_timeout =
        parse(strings, ENV_OUTBOUND_CONNECT_USER_TIMEOUT, parse_duration);

    let shutdown_grace_period = parse(strings, ENV_SHUTDOWN_GRACE_PERIOD, parse_duration);

    let inbound_discovery_idle_timeout =
        parse(strings, ENV_INBOUND_DISCOVERY_IDLE_TIMEOUT, parse_duration);
    let outbound_discovery_idle_timeout =
        parse(strings, ENV_OUTBOUND_DISCOVERY_IDLE_TIMEOUT, parse_duration);

    let inbound_max_idle_per_endpoint = parse(
        strings,
        ENV_INBOUND_MAX_IDLE_CONNS_PER_ENDPOINT,
        parse_number,
    );
    let outbound_max_idle_per_endpoint = parse(
        strings,
        ENV_OUTBOUND_MAX_IDLE_CONNS_PER_ENDPOINT,
        parse_number,
    );

    let inbound_max_in_flight = parse(strings, ENV_INBOUND_MAX_IN_FLIGHT, parse_number);
    let outbound_max_in_flight = parse(strings, ENV_OUTBOUND_MAX_IN_FLIGHT, parse_number);

    let metrics_retain_idle = parse(strings, ENV_METRICS_RETAIN_IDLE, parse_duration);

    let control_receive_limits = control::mk_receive_limits(strings)?;

    let shutdown_endpoint_enabled = parse(strings, ENV_SHUTDOWN_ENDPOINT_ENABLED, parse_bool);

    // DNS

    let dns_min_ttl = parse(strings, ENV_DNS_MIN_TTL, parse_duration);
    let dns_max_ttl = parse(strings, ENV_DNS_MAX_TTL, parse_duration);

    let hostname = strings.get(ENV_HOSTNAME);

    let trace_collector_addr = parse_control_addr(strings, ENV_TRACE_COLLECTOR_SVC_BASE);

    let gateway_suffixes = parse(strings, ENV_INBOUND_GATEWAY_SUFFIXES, parse_dns_suffixes);

    let dst_addr = parse_control_addr(strings, ENV_DESTINATION_SVC_BASE);
    let dst_token = strings.get(ENV_DESTINATION_CONTEXT);
    let dst_profile_skip_timeout = parse(
        strings,
        ENV_DESTINATION_PROFILE_INITIAL_TIMEOUT,
        parse_duration,
    );
    let dst_profile_suffixes = parse(
        strings,
        ENV_DESTINATION_PROFILE_SUFFIXES,
        parse_dns_suffixes,
    );
    let dst_profile_networks = parse(strings, ENV_DESTINATION_PROFILE_NETWORKS, parse_networks);

    let tap = parse_tap_config(strings);

    let initial_stream_window_size = parse(strings, ENV_INITIAL_STREAM_WINDOW_SIZE, parse_number)?
        .unwrap_or(DEFAULT_INITIAL_STREAM_WINDOW_SIZE);
    let initial_connection_window_size =
        parse(strings, ENV_INITIAL_CONNECTION_WINDOW_SIZE, parse_number)?
            .unwrap_or(DEFAULT_INITIAL_CONNECTION_WINDOW_SIZE);
    let settings_max_header_list_size = parse(
        strings,
        ENV_HTTP2_SETTINGS_MAX_HEADER_LIST_SIZE,
        parse_number,
    )?;

    let dst_profile_suffixes = dst_profile_suffixes?
        .unwrap_or_else(|| parse_dns_suffixes(DEFAULT_DESTINATION_PROFILE_SUFFIXES).unwrap());
    let dst_profile_networks = dst_profile_networks?.unwrap_or_default();

    let inbound_ips = {
        let ips = parse(strings, ENV_INBOUND_IPS, parse_ip_set)?.unwrap_or_default();
        if ips.is_empty() {
            info!("`{ENV_INBOUND_IPS}` allowlist not configured, allowing all target addresses",);
        } else {
            debug!(allowed = ?ips, "Only allowing connections targeting `{ENV_INBOUND_IPS}`");
        }
        std::sync::Arc::new(ips)
    };

    // The cluster networks scope both the inbound and outbound cluster-scoped
    // default policies.
    let cluster_nets =
        parse(strings, ENV_POLICY_CLUSTER_NETWORKS, parse_networks)?.unwrap_or_else(|| {
            info!("{ENV_POLICY_CLUSTER_NETWORKS} not set; cluster-scoped modes are unsupported",);
            Default::default()
        });

    let outbound = {
        let ingress_mode = parse(strings, ENV_INGRESS_MODE, parse_bool)?.unwrap_or(false);

        // Instances can opt out of receiving informational headers by setting this configuration.
        // These headers are also omitted by default if ingress-mode is enabled.
        let disable_headers = parse(
            strings,
            ENV_OUTBOUND_DISABLE_INFORMATIONAL_HEADERS,
            parse_bool,
        )?
        .unwrap_or(ingress_mode);

        let addr = match outbound_listener_addrs? {
            Some(addrs) if addrs.len() == 1 => DualListenAddr(addrs[0], None),
            Some(addrs) if addrs.len() == 2 => DualListenAddr(addrs[0], Some(addrs[1])),
            _ => {
                let addr = outbound_listener_addr?
                    .unwrap_or_else(|| parse_socket_addr(DEFAULT_OUTBOUND_LISTEN_ADDR).unwrap());
                DualListenAddr(addr, None)
            }
        };

        let keepalive = Keepalive(outbound_accept_keepalive?);
        let user_timeout = UserTimeout(outbound_accept_user_timeout?);
        let backlog = Backlog(outbound_tcp_listen_backlog?);
        let server = ServerConfig {
            addr,
            keepalive,
            user_timeout,
            backlog,
            http2: http2::parse_server(strings, "LINKERD2_PROXY_OUTBOUND_SERVER_HTTP2")?,
        };
        let discovery_idle_timeout =
            outbound_discovery_idle_timeout?.unwrap_or(DEFAULT_OUTBOUND_DISCOVERY_IDLE_TIMEOUT);
        let max_idle =
            outbound_max_idle_per_endpoint?.unwrap_or(DEFAULT_OUTBOUND_MAX_IDLE_CONNS_PER_ENDPOINT);
        let keepalive = Keepalive(outbound_connect_keepalive?);
        let user_timeout = UserTimeout(outbound_connect_user_timeout?);
        let connection_pool_timeout = parse(
            strings,
            ENV_OUTBOUND_HTTP1_CONNECTION_POOL_IDLE_TIMEOUT,
            parse_duration,
        )?;

        let connect = ConnectConfig {
            keepalive,
            user_timeout,
            timeout: outbound_connect_timeout?.unwrap_or(DEFAULT_OUTBOUND_CONNECT_TIMEOUT),
            backoff: parse_backoff(
                strings,
                OUTBOUND_CONNECT_BASE,
                DEFAULT_OUTBOUND_CONNECT_BACKOFF,
            )?,
            http2: h2::ClientParams {
                flow_control: Some(h2::FlowControl::Fixed {
                    initial_stream_window_size,
                    initial_connection_window_size,
                }),
                max_header_list_size: settings_max_header_list_size,
                ..Default::default()
            },
            http1: h1::PoolSettings {
                max_idle,
                idle_timeout: connection_pool_timeout
                    .unwrap_or(DEFAULT_OUTBOUND_HTTP1_CONNECTION_POOL_IDLE_TIMEOUT),
            },
        };

        let detect_protocol_timeout =
            outbound_detect_timeout?.unwrap_or(DEFAULT_OUTBOUND_DETECT_TIMEOUT);

        let tcp_queue_capacity =
            outbound_tcp_queue_capacity?.unwrap_or(DEFAULT_OUTBOUND_TCP_QUEUE_CAPACITY);
        let tcp_failfast_timeout =
            outbound_tcp_failfast_timeout?.unwrap_or(DEFAULT_OUTBOUND_TCP_FAILFAST_TIMEOUT);
        let http_queue_capacity =
            outbound_http_queue_capacity?.unwrap_or(DEFAULT_OUTBOUND_HTTP_QUEUE_CAPACITY);
        let http_failfast_timeout =
            outbound_http_failfast_timeout?.unwrap_or(DEFAULT_OUTBOUND_HTTP_FAILFAST_TIMEOUT);

        // The default outbound policy: whether the proxy may fall back to a
        // cleartext connection to a target with no mesh identity. When unset,
        // cleartext is permitted (preserving today's behavior).
        let default_policy = parse(strings, ENV_OUTBOUND_DEFAULT_POLICY, |s| {
            parse_outbound_default_policy(s, &cluster_nets)
        })?
        .unwrap_or_else(|| {
            // TODO: promote to `warn!` (mirroring the inbound default policy)
            // once the control plane always injects a value.
            debug!(
                "{} was not set; using `all-unauthenticated`",
                ENV_OUTBOUND_DEFAULT_POLICY
            );
            outbound::policy::DefaultPolicy::Allow
        });
        let cluster_networks = IpMatch::new(cluster_nets.clone());

        outbound::Config {
            ingress_mode,
            emit_headers: !disable_headers,
            default_policy,
            cluster_networks,
            allow_discovery: AddrMatch::new(dst_profile_suffixes.clone(), dst_profile_networks),
            proxy: ProxyConfig {
                server,
                connect,
                max_in_flight_requests: outbound_max_in_flight?
                    .unwrap_or(DEFAULT_OUTBOUND_MAX_IN_FLIGHT),
                detect_protocol_timeout,
            },
            inbound_ips: inbound_ips.clone(),
            discovery_idle_timeout,
            tcp_connection_queue: QueueConfig {
                capacity: tcp_queue_capacity,
                failfast_timeout: tcp_failfast_timeout,
            },
            http_request_queue: QueueConfig {
                capacity: http_queue_capacity,
                failfast_timeout: http_failfast_timeout,
            },
        }
    };

    let gateway = gateway::Config {
        allow_discovery: gateway_suffixes?.into_iter().flatten().collect(),
    };

    let admin_listener_addr = admin_listener_addr?
        .unwrap_or_else(|| parse_socket_addr(DEFAULT_ADMIN_LISTEN_ADDR).unwrap());

    let inbound = {
        let addr = DualListenAddr(
            inbound_listener_addr?
                .unwrap_or_else(|| parse_socket_addr(DEFAULT_INBOUND_LISTEN_ADDR).unwrap()),
            None,
        );
        let keepalive = Keepalive(inbound_accept_keepalive?);
        let user_timeout = UserTimeout(inbound_accept_user_timeout?);
        let backlog = Backlog(inbound_tcp_listen_backlog?);
        let server = ServerConfig {
            addr,
            keepalive,
            user_timeout,
            backlog,
            http2: http2::parse_server(strings, "LINKERD2_PROXY_INBOUND_SERVER_HTTP2")?,
        };
        let discovery_idle_timeout =
            inbound_discovery_idle_timeout?.unwrap_or(DEFAULT_INBOUND_DISCOVERY_IDLE_TIMEOUT);
        let max_idle =
            inbound_max_idle_per_endpoint?.unwrap_or(DEFAULT_INBOUND_MAX_IDLE_CONNS_PER_ENDPOINT);
        let connection_pool_timeout = parse(
            strings,
            ENV_INBOUND_HTTP1_CONNECTION_POOL_IDLE_TIMEOUT,
            parse_duration,
        )?
        .unwrap_or(DEFAULT_INBOUND_HTTP1_CONNECTION_POOL_IDLE_TIMEOUT);
        let keepalive = Keepalive(inbound_connect_keepalive?);
        let user_timeout = UserTimeout(inbound_connect_user_timeout?);
        let connect = ConnectConfig {
            keepalive,
            user_timeout,
            timeout: inbound_connect_timeout?.unwrap_or(DEFAULT_INBOUND_CONNECT_TIMEOUT),
            backoff: parse_backoff(
                strings,
                INBOUND_CONNECT_BASE,
                DEFAULT_INBOUND_CONNECT_BACKOFF,
            )?,
            http2: h2::ClientParams {
                flow_control: Some(h2::FlowControl::Fixed {
                    initial_stream_window_size,
                    initial_connection_window_size,
                }),
                max_header_list_size: settings_max_header_list_size,
                ..Default::default()
            },
            http1: h1::PoolSettings {
                max_idle,
                idle_timeout: connection_pool_timeout,
            },
        };

        let detect_protocol_timeout =
            inbound_detect_timeout?.unwrap_or(DEFAULT_INBOUND_DETECT_TIMEOUT);

        let unsafe_authority_labels = parse(strings, ENV_INBOUND_METRICS_AUTHORITY_LABELS, |s| {
            if s.is_empty() {
                Ok(false)
            } else if s.eq_ignore_ascii_case("unsafe") {
                Ok(true)
            } else {
                Err(ParseError::NotAnAuthorityLabelsSetting)
            }
        })?
        .unwrap_or(false);

        // Determine the ports on which a PROXY protocol v2 header should be
        // prepended to connections forwarded to the application.
        let proxy_protocol_v2_ports = parse(
            strings,
            ENV_INBOUND_PORTS_PROXY_PROTOCOL_V2,
            parse_port_range_set,
        )?
        // If the environment variable is not set, no ports are configured,
        // and that's fine.
        .unwrap_or_default();

        // Ensure that connections that directly target the inbound port are secured (unless
        // identity is disabled).
        let policy = {
            let inbound_port = ListenAddr(server.addr.0).port();

            // We always configure a default policy. This policy applies when no other policy is
            // configured, especially when the port is not documented in via `ENV_INBOUND_PORTS`.
            let default = parse(strings, ENV_INBOUND_DEFAULT_POLICY, |s| {
                parse_default_policy(s, cluster_nets, detect_protocol_timeout)
            })?
            .unwrap_or_else(|| {
                warn!(
                    "{} was not set; using `all-unauthenticated`",
                    ENV_INBOUND_DEFAULT_POLICY
                );
                inbound::policy::defaults::all_unauthenticated(detect_protocol_timeout).into()
            });

            // Load the the set of all known inbound ports to be discovered
            // eagerly during initialization.
            let mut ports = match parse(strings, ENV_INBOUND_PORTS, parse_port_range_set)? {
                Some(ports) => ports.into_iter().flatten().collect::<HashSet<_>>(),
                None => {
                    debug!("No inbound ports specified via {ENV_INBOUND_PORTS}",);
                    Default::default()
                }
            };
            if !gateway.allow_discovery.is_empty() {
                // Add the inbound port to the set of ports to be discovered if the proxy is
                // configured as a gateway. If there are no suffixes configured in the
                // gateway, it's not worth maintaining the extra policy watch (which will be
                // the more common case).
                ports.insert(inbound_port);
            }

            // Ensure that the admin server port is included in policy discovery.
            ports.insert(admin_listener_addr.port());

            // Determine any pre-configured opaque ports.
            let opaque_ports = parse(
                strings,
                ENV_INBOUND_PORTS_DISABLE_PROTOCOL_DETECTION,
                parse_port_range_set,
            )?
            // If the `INBOUND_PORTS_DISABLE_PROTOCOL_DETECTION` environment
            // variable is not set, then there are no default opaque ports,
            // and that's fine.
            .unwrap_or_default();

            inbound::policy::Config::Discover {
                default,
                ports,
                cache_max_idle_age: discovery_idle_timeout,
                opaque_ports,
            }
        };

        inbound::Config {
            allow_discovery: dst_profile_suffixes.into_iter().collect(),
            proxy: ProxyConfig {
                server,
                connect,
                max_in_flight_requests: inbound_max_in_flight?
                    .unwrap_or(DEFAULT_INBOUND_MAX_IN_FLIGHT),
                detect_protocol_timeout,
            },
            policy,
            profile_skip_timeout: dst_profile_skip_timeout?
                .unwrap_or(DEFAULT_DESTINATION_PROFILE_SKIP_TIMEOUT),
            allowed_ips: inbound_ips.into(),

            discovery_idle_timeout,
            http_request_queue: QueueConfig {
                capacity: inbound_http_queue_capacity?
                    .unwrap_or(DEFAULT_INBOUND_HTTP_QUEUE_CAPACITY),
                failfast_timeout: inbound_http_failfast_timeout?
                    .unwrap_or(DEFAULT_INBOUND_HTTP_FAILFAST_TIMEOUT),
            },
            unsafe_authority_labels,
            proxy_protocol_v2_ports,
        }
    };

    let dst = {
        let addr = dst_addr?.ok_or(EnvError::NoDestinationAddress)?;
        let connect = if addr.addr.is_loopback() {
            inbound.proxy.connect.clone()
        } else {
            outbound.proxy.connect.clone()
        };
        let failfast_timeout = if addr.addr.is_loopback() {
            inbound.http_request_queue.failfast_timeout
        } else {
            outbound.http_request_queue.failfast_timeout
        };
        let limits = addr
            .addr
            .is_loopback()
            .then(control::ReceiveLimits::default)
            .unwrap_or(control_receive_limits);
        super::dst::Config {
            context: dst_token?.unwrap_or_default(),
            control: ControlConfig {
                addr,
                connect,
                buffer: QueueConfig {
                    capacity: DEFAULT_CONTROL_QUEUE_CAPACITY,
                    failfast_timeout,
                },
            },
            limits,
        }
    };

    let policy = {
        let addr =
            parse_control_addr(strings, ENV_POLICY_SVC_BASE)?.ok_or(EnvError::NoPolicyAddress)?;
        // The workload, which is opaque from the proxy's point-of-view, is sent to the
        // policy controller to support policy discovery.
        let workload = strings.get(ENV_POLICY_WORKLOAD)?.ok_or_else(|| {
            error!("{ENV_POLICY_WORKLOAD} must be set with {ENV_POLICY_SVC_BASE}_ADDR",);
            EnvError::InvalidEnvVar
        })?;

        let limits = addr
            .addr
            .is_loopback()
            .then(control::ReceiveLimits::default)
            .unwrap_or(control_receive_limits);

        let control = {
            let connect = if addr.addr.is_loopback() {
                inbound.proxy.connect.clone()
            } else {
                outbound.proxy.connect.clone()
            };
            ControlConfig {
                addr,
                connect,
                buffer: QueueConfig {
                    capacity: DEFAULT_CONTROL_QUEUE_CAPACITY,
                    failfast_timeout: DEFAULT_CONTROL_FAILFAST_TIMEOUT,
                },
            }
        };
        let export_hostname_labels =
            parse(strings, ENV_OUTBOUND_METRICS_HOSTNAME_LABELS, parse_bool)?.unwrap_or(false);

        policy::Config {
            control,
            workload,
            limits,
            export_hostname_labels,
        }
    };

    let admin = super::admin::Config {
        metrics_retain_idle: metrics_retain_idle?.unwrap_or(DEFAULT_METRICS_RETAIN_IDLE),
        server: ServerConfig {
            addr: DualListenAddr(admin_listener_addr, None),
            keepalive: inbound.proxy.server.keepalive,
            user_timeout: inbound.proxy.server.user_timeout,
            backlog: inbound.proxy.server.backlog,
            http2: inbound.proxy.server.http2.clone(),
        },

        // TODO(ver) Currently we always enable profiling when the pprof feature
        // is enabled. In the future, this should be driven by runtime
        // configuration.
        #[cfg(feature = "pprof")]
        enable_profiling: true,
        enable_shutdown: shutdown_endpoint_enabled?.unwrap_or_default(),
    };

    let dns = dns::Config {
        min_ttl: dns_min_ttl?,
        max_ttl: dns_max_ttl?,
    };

    let trace_collector = match trace_collector_addr? {
        None => trace_collector::Config::Disabled,
        Some(addr) => {
            let connect = if addr.addr.is_loopback() {
                inbound.proxy.connect.clone()
            } else {
                outbound.proxy.connect.clone()
            };
            let failfast_timeout = if addr.addr.is_loopback() {
                inbound.http_request_queue.failfast_timeout
            } else {
                outbound.http_request_queue.failfast_timeout
            };

            let attributes = trace::TraceAttributes::new(strings).into_labels();

            trace_collector::Config::Enabled(Box::new(trace_collector::EnabledConfig {
                attributes,
                hostname: hostname?,
                control: ControlConfig {
                    addr,
                    connect,
                    buffer: QueueConfig {
                        capacity: DEFAULT_CONTROL_QUEUE_CAPACITY,
                        failfast_timeout,
                    },
                },
            }))
        }
    };

    let tap = tap?
        .map(
            |(addr, permitted_client_id, max_concurrent, max_lifetime, header_allowlist)| {
                super::tap::Config::Enabled {
                    permitted_client_id,
                    max_concurrent,
                    max_lifetime,
                    header_allowlist,
                    config: ServerConfig {
                        addr: DualListenAddr(addr, None),
                        keepalive: inbound.proxy.server.keepalive,
                        user_timeout: inbound.proxy.server.user_timeout,
                        backlog: inbound.proxy.server.backlog,
                        http2: inbound.proxy.server.http2.clone(),
                    },
                }
            },
        )
        .unwrap_or(super::tap::Config::Disabled);

    let identity = self::identity::parse_identity_config(strings, &inbound, &outbound)?;

    Ok(super::Config {
        admin,
        dns,
        dst,
        tap,
        trace_collector,
        policy,
        identity,
        outbound,
        gateway,
        inbound,
        shutdown_grace_period: shutdown_grace_period?.unwrap_or(DEFAULT_SHUTDOWN_GRACE_PERIOD),
    })
}

// === impl Env ===

impl Strings for Env {
    fn get(&self, key: &str) -> Result<Option<String>, EnvError> {
        use std::env;

        match env::var(key) {
            Ok(value) => Ok(Some(value)),
            Err(env::VarError::NotPresent) => Ok(None),
            Err(env::VarError::NotUnicode(_)) => {
                error!("{key} is not encoded in Unicode");
                Err(EnvError::InvalidEnvVar)
            }
        }
    }
}

impl Env {
    pub fn try_config(&self) -> Result<super::Config, EnvError> {
        parse_config(self)
    }
}

// === Parsing ===

/// There is a dependency on identity being enabled for tap to work. The
/// status of tap is determined by the ENV_TAP_SVC_NAME env variable being set
/// or not set.
///
/// - If identity is disabled, tap is disabled, but a warning is issued if
///   ENV_TAP_SVC_NAME is set.
/// - If identity is enabled, the status of tap is determined by
///   ENV_TAP_SVC_NAME.
#[allow(clippy::type_complexity)]
fn parse_tap_config(
    strings: &dyn Strings,
) -> Result<
    Option<(
        SocketAddr,
        tls::server::ClientId,
        usize,
        Duration,
        Arc<HashSet<HeaderName>>,
    )>,
    EnvError,
> {
    let tap_concurrent = parse(strings, ENV_TAP_CONCURRENT, parse_number::<usize>);
    let tap_lifetime = parse(strings, ENV_TAP_LIFETIME, parse_duration);
    let tap_identity = parse(strings, ENV_TAP_SVC_NAME, parse_identity)?;
    let tap_header_allowlist = parse(strings, ENV_TAP_HEADERS_ALLOW, parse_header_name_set);
    let addr = parse(strings, ENV_CONTROL_LISTEN_ADDR, parse_socket_addr)?
        .unwrap_or_else(|| parse_socket_addr(DEFAULT_CONTROL_LISTEN_ADDR).unwrap());
    if let Some(id) = tap_identity {
        let header_allowlist = tap_header_allowlist?.unwrap_or_else(tap::default_header_allowlist);
        return Ok(Some((
            addr,
            tls::ClientId(id),
            tap_concurrent?.unwrap_or(DEFAULT_TAP_CONCURRENT),
            tap_lifetime?.unwrap_or(DEFAULT_TAP_LIFETIME),
            Arc::new(header_allowlist),
        )));
    }
    Ok(None)
}

pub(super) fn parse<T, Parse>(
    strings: &dyn Strings,
    name: &str,
    parse: Parse,
) -> Result<Option<T>, EnvError>
where
    Parse: FnOnce(&str) -> Result<T, ParseError>,
{
    match strings.get(name)? {
        Some(ref s) => {
            let r = parse(s).map_err(|parse_error| {
                error!("{name}={s:?} is not valid: {parse_error:?}");
                EnvError::InvalidEnvVar
            })?;
            Ok(Some(r))
        }
        None => Ok(None),
    }
}

#[allow(dead_code)]
fn parse_deprecated<T, Parse>(
    strings: &dyn Strings,
    name: &str,
    deprecated_name: &str,
    f: Parse,
) -> Result<Option<T>, EnvError>
where
    Parse: Copy,
    Parse: Fn(&str) -> Result<T, ParseError>,
{
    match parse(strings, name, f)? {
        Some(v) => Ok(Some(v)),
        None => {
            let v = parse(strings, deprecated_name, f)?;
            if v.is_some() {
                warn!("{} has been deprecated; use {}", deprecated_name, name);
            }
            Ok(v)
        }
    }
}

fn parse_default_policy(
    s: &str,
    cluster_nets: HashSet<IpNet>,
    detect_timeout: Duration,
) -> Result<inbound::policy::DefaultPolicy, ParseError> {
    match s {
        "deny" => Ok(inbound::policy::DefaultPolicy::Deny),
        "all-authenticated" => {
            Ok(inbound::policy::defaults::all_authenticated(detect_timeout).into())
        }
        "all-unauthenticated" => {
            Ok(inbound::policy::defaults::all_unauthenticated(detect_timeout).into())
        }

        // If cluster networks are configured, support cluster-scoped default policies.
        name if cluster_nets.is_empty() => Err(ParseError::InvalidPortPolicy(name.to_string())),
        "cluster-authenticated" => Ok(inbound::policy::defaults::cluster_authenticated(
            cluster_nets,
            detect_timeout,
        )
        .into()),
        "cluster-unauthenticated" => Ok(inbound::policy::defaults::cluster_unauthenticated(
            cluster_nets,
            detect_timeout,
        )
        .into()),

        "audit" => Ok(inbound::policy::defaults::audit(detect_timeout).into()),

        name => Err(ParseError::InvalidPortPolicy(name.to_string())),
    }
}

/// Parses the default *outbound* policy.
///
/// The outbound default policy expresses an *mTLS requirement*: whether the
/// proxy may fall back to a cleartext connection to a target that has no mesh
/// identity. The accepted subset of the inbound value vocabulary is:
///
/// * `all-unauthenticated` (the default) permits cleartext to unmeshed targets
///   (today's behavior).
/// * `all-authenticated` requires a mesh identity for every outbound endpoint.
/// * `cluster-authenticated` requires a mesh identity only for endpoints within
///   the cluster networks; it is only accepted when
///   `LINKERD2_PROXY_POLICY_CLUSTER_NETWORKS` is non-empty (mirroring inbound).
///
/// The remaining inbound values (`deny`, `cluster-unauthenticated`, `audit`)
/// have no meaningful outbound mapping and are rejected as invalid.
fn parse_outbound_default_policy(
    s: &str,
    cluster_nets: &HashSet<IpNet>,
) -> Result<outbound::policy::DefaultPolicy, ParseError> {
    use outbound::policy::DefaultPolicy;
    match s {
        "all-unauthenticated" => Ok(DefaultPolicy::Allow),
        "all-authenticated" => Ok(DefaultPolicy::RequireIdentity),

        // Cluster-scoped enforcement requires knowing the cluster networks.
        "cluster-authenticated" if cluster_nets.is_empty() => {
            Err(ParseError::InvalidPortPolicy(s.to_string()))
        }
        "cluster-authenticated" => Ok(DefaultPolicy::RequireIdentityWithinCluster),

        name => Err(ParseError::InvalidPortPolicy(name.to_string())),
    }
}

pub fn parse_backoff<S: Strings>(
    strings: &S,
    base: &str,
    default: ExponentialBackoff,
) -> Result<ExponentialBackoff, EnvError> {
    let min_env = format!("LINKERD2_PROXY_{base}_EXP_BACKOFF_MIN");
    let min = parse(strings, &min_env, parse_duration);
    let max_env = format!("LINKERD2_PROXY_{base}_EXP_BACKOFF_MAX");
    let max = parse(strings, &max_env, parse_duration);
    let jitter_env = format!("LINKERD2_PROXY_{base}_EXP_BACKOFF_JITTER");
    let jitter = parse(strings, &jitter_env, parse_number::<f64>);

    match (min?, max?, jitter?) {
        (None, None, None) => Ok(default),
        (Some(min), Some(max), jitter) => {
            ExponentialBackoff::try_new(min, max, jitter.unwrap_or_default()).map_err(|error| {
                error!(message="Invalid backoff", %error, %min_env, ?min, %max_env, ?max, %jitter_env, ?jitter);
                EnvError::InvalidEnvVar
            })
        }
        _ => {
            error!("You need to specify either all of {min_env} {max_env} {jitter_env} or none of them to use the default backoff");
            Err(EnvError::InvalidEnvVar)
        }
    }
}

pub fn parse_control_addr<S: Strings>(
    strings: &S,
    base: &str,
) -> Result<Option<ControlAddr>, EnvError> {
    let a = parse(strings, &format!("{base}_ADDR"), parse_addr)?;
    let n = parse(strings, &format!("{base}_NAME"), parse_dns_name)?;
    match (a, n) {
        (None, None) => Ok(None),
        (Some(ref addr), _) if addr.is_loopback() => Ok(Some(ControlAddr {
            addr: addr.clone(),
            identity: Conditional::None(tls::NoClientTls::Loopback),
        })),
        (Some(addr), Some(name)) => Ok(Some(ControlAddr {
            addr,
            identity: Conditional::Some(tls::ClientTls::new(
                tls::ServerId(name.clone().into()),
                tls::ServerName(name),
            )),
        })),
        _ => {
            error!("{base}_ADDR and {base}_NAME must be specified together");
            Err(EnvError::InvalidEnvVar)
        }
    }
}

#[cfg(test)]
impl Strings for std::collections::HashMap<&'static str, &'static str> {
    fn get(&self, key: &str) -> Result<Option<String>, EnvError> {
        Ok(self.get(key).map(ToString::to_string))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use outbound::policy::DefaultPolicy;
    use std::collections::HashMap;

    fn cluster_nets() -> HashSet<IpNet> {
        Some("10.0.0.0/8".parse::<IpNet>().unwrap())
            .into_iter()
            .collect()
    }

    #[test]
    fn outbound_default_policy_accepted_values() {
        let nets = cluster_nets();
        assert_eq!(
            parse_outbound_default_policy("all-unauthenticated", &nets),
            Ok(DefaultPolicy::Allow),
        );
        assert_eq!(
            parse_outbound_default_policy("all-authenticated", &nets),
            Ok(DefaultPolicy::RequireIdentity),
        );
        assert_eq!(
            parse_outbound_default_policy("cluster-authenticated", &nets),
            Ok(DefaultPolicy::RequireIdentityWithinCluster),
        );
    }

    #[test]
    fn outbound_default_policy_cluster_requires_cluster_networks() {
        // `cluster-authenticated` needs cluster networks to scope enforcement;
        // without them it is rejected (mirroring the inbound behavior).
        let empty = HashSet::new();
        assert_eq!(
            parse_outbound_default_policy("cluster-authenticated", &empty),
            Err(ParseError::InvalidPortPolicy(
                "cluster-authenticated".to_string()
            )),
        );
        // `all-unauthenticated` / `all-authenticated` do not need them.
        assert_eq!(
            parse_outbound_default_policy("all-unauthenticated", &empty),
            Ok(DefaultPolicy::Allow),
        );
        assert_eq!(
            parse_outbound_default_policy("all-authenticated", &empty),
            Ok(DefaultPolicy::RequireIdentity),
        );
    }

    #[test]
    fn outbound_default_policy_rejects_unsupported_values() {
        // These inbound values have no meaningful outbound mTLS mapping.
        let nets = cluster_nets();
        for value in ["deny", "cluster-unauthenticated", "audit", "bogus"] {
            assert_eq!(
                parse_outbound_default_policy(value, &nets),
                Err(ParseError::InvalidPortPolicy(value.to_string())),
                "{value} must be rejected",
            );
        }
    }

    #[test]
    fn outbound_default_policy_env() {
        let nets = cluster_nets();

        // Unset yields `None` so the caller applies the `all-unauthenticated`
        // default (preserving today's behavior).
        let env = HashMap::<&'static str, &'static str>::default();
        assert_eq!(
            parse(&env, ENV_OUTBOUND_DEFAULT_POLICY, |s| {
                parse_outbound_default_policy(s, &nets)
            })
            .unwrap(),
            None,
        );

        let mut env = HashMap::default();
        env.insert(ENV_OUTBOUND_DEFAULT_POLICY, "all-authenticated");
        assert_eq!(
            parse(&env, ENV_OUTBOUND_DEFAULT_POLICY, |s| {
                parse_outbound_default_policy(s, &nets)
            })
            .unwrap(),
            Some(DefaultPolicy::RequireIdentity),
        );

        env.insert(ENV_OUTBOUND_DEFAULT_POLICY, "nonsense");
        assert!(parse(&env, ENV_OUTBOUND_DEFAULT_POLICY, |s| {
            parse_outbound_default_policy(s, &nets)
        })
        .is_err());
    }
}
