#![deny(rust_2018_idioms, clippy::disallowed_methods, clippy::disallowed_types)]
#![forbid(unsafe_code)]

mod util;

use rstest::rstest;
use tokio_rustls::rustls::crypto::{aws_lc_rs::kx_group, SupportedKxGroup};

#[test]
fn fails_processing_cert_when_wrong_id_configured() {
    util::fails_processing_cert_when_wrong_id_configured();
}

#[tokio::test(flavor = "current_thread")]
async fn plaintext() {
    util::plaintext().await;
}

#[tokio::test(flavor = "current_thread")]
async fn proxy_to_proxy_tls_works() {
    util::proxy_to_proxy_tls_works().await;
}

// Covers interop of different key exchange preferences
// across proxy versions.
#[rstest]
#[case::x25519mlkem768(vec![kx_group::X25519MLKEM768])]
#[case::x25519(vec![kx_group::X25519])]
#[case::secp256r1(vec![kx_group::SECP256R1])]
#[case::secp384r1(vec![kx_group::SECP384R1])]
#[case::fips(vec![kx_group::SECP384R1, kx_group::SECP256R1])]
#[tokio::test(flavor = "current_thread")]
async fn negotiates_with_peer_kx_groups(#[case] kx_groups: Vec<&'static dyn SupportedKxGroup>) {
    util::negotiates_with_peer_kx_groups(kx_groups).await;
}

#[tokio::test(flavor = "current_thread")]
async fn proxy_to_proxy_tls_pass_through_when_identity_does_not_match() {
    util::proxy_to_proxy_tls_pass_through_when_identity_does_not_match().await;
}
