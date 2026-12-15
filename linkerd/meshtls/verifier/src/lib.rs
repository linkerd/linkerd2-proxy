use linkerd_error::Result;
use linkerd_identity::Id;
use std::io;

fn extract_ids_from_cert(cert: &[u8]) -> Result<Vec<Id>> {
    use x509_parser::prelude::*;
    let (_, c) = X509Certificate::from_der(cert)?;
    let names = c
        .subject_alternative_name()?
        .map(|x| &x.value.general_names);

    if let Some(names) = names {
        return Ok(names
            .iter()
            .filter_map(|n| {
                let id = match n {
                    GeneralName::DNSName(dns) => Id::parse_dns_name(dns),
                    GeneralName::URI(uri) => Id::parse_uri(uri),
                    _ => return None,
                };

                match id {
                    Ok(id) => Some(id),
                    Err(error) => {
                        tracing::warn!(%error, "SAN name {} could not be parsed", n);
                        None
                    }
                }
            })
            .collect());
    }
    Ok(Vec::default())
}

pub fn client_identity(cert: &[u8]) -> Option<Id> {
    let ids = extract_ids_from_cert(cert)
        .map_err(|error| tracing::warn!(%error, "Failed to extract tls id from client end cert"))
        .ok()?;

    ids.first().cloned()
}

pub fn verify_id(cert: &[u8], expected_id: &Id) -> io::Result<()> {
    let ids = extract_ids_from_cert(cert)
        .map_err(|error| tracing::warn!(%error, "Failed to extract tls id from client end cert"))
        .ok()
        .unwrap_or_default();

    if ids.contains(expected_id) {
        return Ok(());
    }

    Err(io::Error::other("certificate does not match TLS identity"))
}

#[derive(Copy, Clone, Debug, PartialEq, Eq, Hash)]
pub struct CertAlgorithms {
    // Algorithm for public key
    pub key: &'static str,
    /// Algorithm the issuer used to sign the certificate
    pub signature: &'static str,
}

pub fn cert_algorithms(cert: &[u8]) -> Option<CertAlgorithms> {
    use x509_parser::{
        der_parser::oid::Oid, objects::oid_registry, oid_registry::OID_KEY_TYPE_EC_PUBLIC_KEY,
        prelude::*,
    };

    let (_, c) = X509Certificate::from_der(cert)
        .map_err(|error| tracing::warn!(%error, "Failed to parse certificate"))
        .ok()?;

    // Registry entries are keyed by owned OIDs, so the certificate's borrowed
    // OIDs must be copied before lookup.
    let name = |oid: &Oid<'_>| {
        oid_registry()
            .get(&oid.to_owned())
            .map_or("unknown", |e| e.sn())
    };

    // For EC keys, the curve (e.g. secp384r1) is more descriptive than the
    // key type (e.g. id-ecPublicKey).
    let spki = &c.public_key().algorithm;
    let curve = spki
        .parameters
        .as_ref()
        .filter(|_| spki.algorithm == OID_KEY_TYPE_EC_PUBLIC_KEY)
        .and_then(|p| p.as_oid().ok());
    let key = match curve {
        Some(curve) => name(&curve),
        None => name(&spki.algorithm),
    };

    Some(CertAlgorithms {
        key,
        signature: name(&c.signature_algorithm.algorithm),
    })
}

#[cfg(test)]
mod tests {
    use crate::{cert_algorithms, client_identity, verify_id, CertAlgorithms};
    use linkerd_identity::Id;
    use rcgen::{CertificateParams, KeyPair, SanType};
    use rstest::rstest;

    fn generate_cert_with_names(subject_alt_names: Vec<SanType>) -> Vec<u8> {
        let key = KeyPair::generate().expect("should generate key");
        let mut params = CertificateParams::default();
        params.subject_alt_names = subject_alt_names;

        params
            .self_signed(&key)
            .expect("should generate cert")
            .der()
            .to_vec()
    }

    #[test]
    pub fn cert_with_dns_san_matches_dns_id() {
        let dns_name = "foo.ns1.serviceaccount.identity.linkerd.cluster.local";
        let cert = generate_cert_with_names(vec![SanType::DnsName(dns_name.parse().unwrap())]);
        let id = Id::parse_dns_name(dns_name).expect("should parse DNS id");
        assert!(verify_id(&cert, &id).is_ok());
    }

    #[test]
    fn cert_with_spiffe_san_matches_spiffe_id() {
        let spiffe_uri = "spiffe://identity.linkerd.cluster.local/ns/ns1/sa/foo";
        let cert = generate_cert_with_names(vec![SanType::URI(spiffe_uri.parse().unwrap())]);
        let id = Id::parse_uri(spiffe_uri).expect("should parse SPIFFE id");
        assert!(verify_id(&cert, &id).is_ok());
    }

    #[test]
    pub fn cert_with_dns_san_does_not_match_dns_id() {
        let dns_name_cert = vec![SanType::DnsName(
            "foo.ns1.serviceaccount.identity.linkerd.cluster.local"
                .parse()
                .unwrap(),
        )];
        let dns_name = "bar.ns1.serviceaccount.identity.linkerd.cluster.local";

        let cert = generate_cert_with_names(dns_name_cert);
        let id = Id::parse_dns_name(dns_name).expect("should parse DNS id");
        assert!(verify_id(&cert, &id).is_err());
    }

    #[test]
    fn cert_with_dns_san_does_not_match_spiffe_id() {
        let dns_name_cert = vec![SanType::DnsName(
            "bar.ns1.serviceaccount.identity.linkerd.cluster.local"
                .parse()
                .unwrap(),
        )];
        let spiffe_uri = "spiffe://some-trust-comain/some-system/some-component";

        let cert = generate_cert_with_names(dns_name_cert);
        let id = Id::parse_uri(spiffe_uri).expect("should parse SPIFFE id");
        assert!(verify_id(&cert, &id).is_err());
    }

    #[test]
    fn cert_with_no_san_does_not_verify_for_dns_id() {
        let dns_name = "bar.ns1.serviceaccount.identity.linkerd.cluster.local";
        let cert = generate_cert_with_names(vec![]);
        let id = Id::parse_dns_name(dns_name).expect("should parse DNS id");
        assert!(verify_id(&cert, &id).is_err());
    }

    #[test]
    fn cert_with_no_san_does_not_verify_for_spiffe_id() {
        let spiffe_uri = "spiffe://some-trust-comain/some-system/some-component";
        let cert = generate_cert_with_names(vec![]);
        let id = Id::parse_uri(spiffe_uri).expect("should parse SPIFFE id");
        assert!(verify_id(&cert, &id).is_err());
    }

    #[test]
    fn cert_with_multiple_sans_one_matches_dns_id() {
        let foo_dns_id = "foo.ns1.serviceaccount.identity.linkerd.cluster.local";
        let bar_dns_id = "bar.ns1.serviceaccount.identity.linkerd.cluster.local";
        let spiffe_id = "spiffe://some-trust-comain/some-system/some-component";

        let cert = generate_cert_with_names(vec![
            SanType::DnsName(foo_dns_id.parse().unwrap()),
            SanType::DnsName(bar_dns_id.parse().unwrap()),
            SanType::URI(spiffe_id.parse().unwrap()),
        ]);
        let id = Id::parse_dns_name(foo_dns_id).expect("should parse DNS id");
        assert!(verify_id(&cert, &id).is_ok());
    }

    #[test]
    fn cert_with_dns_multiple_sans_one_matches_spiffe_id() {
        let foo_dns_id = "foo.ns1.serviceaccount.identity.linkerd.cluster.local";
        let bar_dns_id = "bar.ns1.serviceaccount.identity.linkerd.cluster.local";
        let spiffe_id = "spiffe://some-trust-comain/some-system/some-component";

        let cert = generate_cert_with_names(vec![
            SanType::DnsName(foo_dns_id.parse().unwrap()),
            SanType::DnsName(bar_dns_id.parse().unwrap()),
            SanType::URI(spiffe_id.parse().unwrap()),
        ]);
        let id = Id::parse_uri(spiffe_id).expect("should parse SPIFFE id");
        assert!(verify_id(&cert, &id).is_ok());
    }

    #[test]
    fn cert_with_dns_multiple_sans_none_matches_dns_id() {
        let foo_dns_id = "foo.ns1.serviceaccount.identity.linkerd.cluster.local";
        let bar_dns_id = "bar.ns1.serviceaccount.identity.linkerd.cluster.local";
        let nar_dns_id = "nar.ns1.serviceaccount.identity.linkerd.cluster.local";
        let spiffe_id = "spiffe://some-trust-comain/some-system/some-component";

        let cert = generate_cert_with_names(vec![
            SanType::DnsName(foo_dns_id.parse().unwrap()),
            SanType::DnsName(bar_dns_id.parse().unwrap()),
            SanType::URI(spiffe_id.parse().unwrap()),
        ]);
        let id = Id::parse_dns_name(nar_dns_id).expect("should parse DNS id");
        assert!(verify_id(&cert, &id).is_err());
    }

    #[test]
    fn cert_with_multiple_sans_none_matches_spiffe_id() {
        let foo_dns_id = "foo.ns1.serviceaccount.identity.linkerd.cluster.local";
        let bar_dns_id = "bar.ns1.serviceaccount.identity.linkerd.cluster.local";
        let nar_dns_id = "nar.ns1.serviceaccount.identity.linkerd.cluster.local";
        let spiffe_id = "spiffe://some-trust-comain/some-system/some-component";

        let cert = generate_cert_with_names(vec![
            SanType::DnsName(foo_dns_id.parse().unwrap()),
            SanType::DnsName(bar_dns_id.parse().unwrap()),
            SanType::DnsName(nar_dns_id.parse().unwrap()),
        ]);
        let id = Id::parse_uri(spiffe_id).expect("should parse SPIFFE id");
        assert!(verify_id(&cert, &id).is_err());
    }

    #[test]
    fn can_extract_spiffe_client_identity_one_san() {
        let spiffe_id = "spiffe://some-trust-comain/some-system/some-component";

        let cert = generate_cert_with_names(vec![SanType::URI(spiffe_id.parse().unwrap())]);
        let id = Id::parse_uri(spiffe_id).expect("should parse SPIFFE id");
        let client_id = client_identity(&cert);
        assert_eq!(client_id, Some(id));
    }

    #[test]
    fn can_extract_spiffe_client_identity_many_sans() {
        let spiffe_id = "spiffe://some-trust-comain/some-system/some-component";
        let bar_dns_id = "bar.ns1.serviceaccount.identity.linkerd.cluster.local";
        let nar_dns_id = "nar.ns1.serviceaccount.identity.linkerd.cluster.local";

        let cert = generate_cert_with_names(vec![
            SanType::URI(spiffe_id.parse().unwrap()),
            SanType::DnsName(bar_dns_id.parse().unwrap()),
            SanType::DnsName(nar_dns_id.parse().unwrap()),
        ]);
        let id = Id::parse_uri(spiffe_id).expect("should parse SPIFFE id");
        let client_id = client_identity(&cert);
        assert_eq!(client_id, Some(id));
    }

    #[test]
    fn can_extract_dns_client_identity_one_san() {
        let dns_id = "foo.ns1.serviceaccount.identity.linkerd.cluster.local";

        let cert = generate_cert_with_names(vec![SanType::DnsName(dns_id.parse().unwrap())]);
        let id = Id::parse_dns_name(dns_id).expect("should parse DNS id");
        let client_id = client_identity(&cert);
        assert_eq!(client_id, Some(id));
    }

    #[test]
    fn can_extract_dns_client_identity_many_sans() {
        let dns_id = "foo.ns1.serviceaccount.identity.linkerd.cluster.local";
        let bar_dns_id = "bar.ns1.serviceaccount.identity.linkerd.cluster.local";
        let nar_dns_id = "nar.ns1.serviceaccount.identity.linkerd.cluster.local";
        let spiffe_id = "spiffe://some-trust-comain/some-system/some-component";

        let cert = generate_cert_with_names(vec![
            SanType::DnsName(dns_id.parse().unwrap()),
            SanType::DnsName(bar_dns_id.parse().unwrap()),
            SanType::DnsName(nar_dns_id.parse().unwrap()),
            SanType::URI(spiffe_id.parse().unwrap()),
        ]);
        let id = Id::parse_dns_name(dns_id).expect("should parse DNS id");
        let client_id = client_identity(&cert);
        assert_eq!(client_id, Some(id));
    }

    #[test]
    fn extracts_dns_client_id_when_others_not_uri_or_dns() {
        let dns_id = "foo.ns1.serviceaccount.identity.linkerd.cluster.local";
        let email_san_1 = "foo@foo.com";
        let email_san_2 = "bar@bar.com";

        let cert = generate_cert_with_names(vec![
            SanType::DnsName(dns_id.parse().unwrap()),
            SanType::Rfc822Name(email_san_1.parse().unwrap()),
            SanType::Rfc822Name(email_san_2.parse().unwrap()),
        ]);
        let id = Id::parse_dns_name(dns_id).expect("should parse DNS id");
        let client_id = client_identity(&cert);
        assert_eq!(client_id, Some(id));
    }

    #[test]
    fn extracts_spiffe_client_id_when_others_not_uri_or_dns() {
        let spiffe_id = "spiffe://some-trust-comain/some-system/some-component";
        let email_san_1 = "foo@foo.com";
        let email_san_2 = "bar@bar.com";

        let cert = generate_cert_with_names(vec![
            SanType::URI(spiffe_id.parse().unwrap()),
            SanType::Rfc822Name(email_san_1.parse().unwrap()),
            SanType::Rfc822Name(email_san_2.parse().unwrap()),
        ]);
        let id = Id::parse_uri(spiffe_id).expect("should parse SPIFFE id");
        let client_id = client_identity(&cert);
        assert_eq!(client_id, Some(id));
    }

    #[test]
    fn skips_dns_san_with_trailing_dot() {
        let dns_id = "foo.ns1.serviceaccount.identity.linkerd.cluster.local.";

        let cert = generate_cert_with_names(vec![SanType::DnsName(dns_id.parse().unwrap())]);
        let client_id = client_identity(&cert);
        assert_eq!(client_id, None);
    }

    #[rstest]
    #[case::ecdsa_p256_sha256(&rcgen::PKCS_ECDSA_P256_SHA256, "prime256v1", "ecdsa-with-SHA256")]
    #[case::ecdsa_p384_sha384(&rcgen::PKCS_ECDSA_P384_SHA384, "secp384r1", "ecdsa-with-SHA384")]
    #[case::ecdsa_p521_sha256(&rcgen::PKCS_ECDSA_P521_SHA256, "secp521r1", "ecdsa-with-SHA256")]
    #[case::ecdsa_p521_sha384(&rcgen::PKCS_ECDSA_P521_SHA384, "secp521r1", "ecdsa-with-SHA384")]
    #[case::ecdsa_p521_sha512(&rcgen::PKCS_ECDSA_P521_SHA512, "secp521r1", "ecdsa-with-SHA512")]
    #[case::ed25519(&rcgen::PKCS_ED25519, "ed25519", "ed25519")]
    #[case::rsa_sha256(&rcgen::PKCS_RSA_SHA256, "rsaEncryption", "sha256WithRSAEncryption")]
    #[case::rsa_sha384(&rcgen::PKCS_RSA_SHA384, "rsaEncryption", "sha384WithRSAEncryption")]
    #[case::rsa_sha512(&rcgen::PKCS_RSA_SHA512, "rsaEncryption", "sha512WithRSAEncryption")]
    fn extracts_cert_algorithms(
        #[case] alg: &'static rcgen::SignatureAlgorithm,
        #[case] key: &'static str,
        #[case] signature: &'static str,
    ) {
        let key_pair = KeyPair::generate_for(alg).expect("should generate key");
        let cert = CertificateParams::default()
            .self_signed(&key_pair)
            .expect("should generate cert");
        assert_eq!(
            cert_algorithms(cert.der()),
            Some(CertAlgorithms { key, signature }),
        );
    }

    #[test]
    fn cert_algorithms_of_invalid_cert() {
        assert_eq!(cert_algorithms(b"not a certificate"), None);
    }
}
