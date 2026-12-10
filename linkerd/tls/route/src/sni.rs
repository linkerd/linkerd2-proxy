use linkerd_dns as dns;
use linkerd_tls::ServerName;

/// Defines a way to match against SNI attributes of the TLS ClientHello
/// message in a TLS handshake. The SNI value being matched is the equivalent
/// of a hostname (as defined in RFC 1123) with 2 notable exceptions:
///
/// 1. IPs are not allowed in SNI names per RFC 6066.
/// 2. A hostname may be prefixed with a wildcard label (`*.`). The wildcard
///    label must appear by itself as the first label.
#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum MatchSni {
    Exact(String),

    /// Tokenized reverse list of DNS name suffix labels.
    ///
    /// For example: the match `*.example.com` is stored as `["com",
    /// "example"]`.
    Suffix(Vec<String>),
}

#[derive(Clone, Debug, Hash, PartialEq, Eq)]
pub enum SniMatch {
    Exact(usize),
    Suffix(usize),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, thiserror::Error)]
pub enum InvalidSni {
    #[error("invalid sni: {0}")]
    Invalid(#[from] dns::InvalidName),
}

// === impl MatchSni ===

impl std::str::FromStr for MatchSni {
    type Err = InvalidSni;

    fn from_str(sni: &str) -> Result<Self, Self::Err> {
        if let Some(sni) = sni.strip_prefix("*.") {
            return Ok(Self::Suffix(
                sni.split('.').map(|s| s.to_string()).rev().collect(),
            ));
        }

        Ok(Self::Exact(sni.to_string()))
    }
}

impl MatchSni {
    pub fn summarize_match(&self, sni: &ServerName) -> Option<SniMatch> {
        let mut sni = sni.as_str();

        match self {
            Self::Exact(h) => {
                if !h.ends_with('.') {
                    sni = sni.strip_suffix('.').unwrap_or(sni);
                }
                if h.eq_ignore_ascii_case(sni) {
                    Some(SniMatch::Exact(h.len()))
                } else {
                    None
                }
            }

            Self::Suffix(suffix) => {
                if suffix.first().map(|s| &**s) != Some("") {
                    sni = sni.strip_suffix('.').unwrap_or(sni);
                }
                let mut length = 0;
                for sfx in suffix.iter() {
                    sni = dns::strip_suffix_ignore_ascii_case(sni, sfx)?;
                    sni = sni.strip_suffix('.')?;
                    length += sfx.len() + 1;
                }

                Some(SniMatch::Suffix(length))
            }
        }
    }
}

// === impl SniMatch ===

impl std::cmp::PartialOrd for SniMatch {
    fn partial_cmp(&self, other: &Self) -> Option<std::cmp::Ordering> {
        Some(self.cmp(other))
    }
}

impl std::cmp::Ord for SniMatch {
    fn cmp(&self, other: &Self) -> std::cmp::Ordering {
        use std::cmp::Ordering;
        match (self, other) {
            (Self::Exact(l), Self::Exact(r)) => l.cmp(r),
            (Self::Suffix(l), Self::Suffix(r)) => l.cmp(r),
            (Self::Exact(_), Self::Suffix(_)) => Ordering::Greater,
            (Self::Suffix(_), Self::Exact(_)) => Ordering::Less,
        }
    }
}

#[cfg(feature = "proto")]
pub mod proto {
    use super::*;
    use linkerd2_proxy_api::tls_route as api;
    #[derive(Debug, thiserror::Error)]
    pub enum InvalidSniMatch {
        #[error("sni match must contain a match")]
        Missing,
    }
    // === impl MatchSni ===
    impl TryFrom<api::SniMatch> for MatchSni {
        type Error = InvalidSniMatch;
        fn try_from(hm: api::SniMatch) -> Result<Self, Self::Error> {
            match hm.r#match.ok_or(InvalidSniMatch::Missing)? {
                api::sni_match::Match::Exact(h) => Ok(MatchSni::Exact(h)),
                api::sni_match::Match::Suffix(sfx) => Ok(MatchSni::Suffix(sfx.reverse_labels)),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rstest::rstest;

    #[test]
    fn exact() {
        let m = "example.com"
            .parse::<MatchSni>()
            .expect("example.com parses");
        assert_eq!(m, MatchSni::Exact("example.com".to_string()));
        assert_eq!(
            m.summarize_match(&"example.com".parse().unwrap()),
            Some(SniMatch::Exact("example.com".len()))
        );
        assert_eq!(
            m.summarize_match(&"example.com.".parse().unwrap()),
            Some(SniMatch::Exact("example.com".len()))
        );
        assert_eq!(m.summarize_match(&"foo.example.com".parse().unwrap()), None);

        let m = "example.com."
            .parse::<MatchSni>()
            .expect("example.com parses");
        assert_eq!(m, MatchSni::Exact("example.com.".to_string()));
        assert_eq!(m.summarize_match(&"example.com".parse().unwrap()), None,);
        assert_eq!(
            m.summarize_match(&"example.com.".parse().unwrap()),
            Some(SniMatch::Exact("example.com.".len()))
        );
    }

    #[test]
    fn suffix() {
        let m = "*.example.com"
            .parse::<MatchSni>()
            .expect("*.example.com parses");
        assert_eq!(
            m,
            MatchSni::Suffix(vec!["com".to_string(), "example".to_string()])
        );

        assert_eq!(m.summarize_match(&"example.com".parse().unwrap()), None);
        assert_eq!(
            m.summarize_match(&"foo.example.com".parse().unwrap()),
            Some(SniMatch::Suffix(".example.com".len()))
        );
        assert_eq!(
            m.summarize_match(&"foo.example.com".parse().unwrap()),
            Some(SniMatch::Suffix(".example.com".len()))
        );
        assert_eq!(
            m.summarize_match(&"bar.foo.example.com".parse().unwrap()),
            Some(SniMatch::Suffix(".example.com".len()))
        );

        let m = "*.example.com."
            .parse::<MatchSni>()
            .expect("*.example.com. parses");
        assert_eq!(
            m,
            MatchSni::Suffix(vec![
                "".to_string(),
                "com".to_string(),
                "example".to_string()
            ])
        );
        assert_eq!(
            m.summarize_match(&"bar.foo.example.com".parse().unwrap()),
            None
        );
        assert_eq!(
            m.summarize_match(&"bar.foo.example.com.".parse().unwrap()),
            Some(SniMatch::Suffix(".example.com.".len()))
        );
    }

    // DNS names are case-insensitive (RFC 4343) and RFC 6066 requires the SNI
    // to be a DNS hostname, so neither side's case may affect the match.
    #[rstest]
    #[case::exact("Example.COM", "example.com", Some(SniMatch::Exact("example.com".len())))]
    #[case::exact_trailing_dot("Example.COM", "example.com.", Some(SniMatch::Exact("example.com".len())))]
    #[case::exact_rejects_subdomain("Example.COM", "foo.example.com", None)]
    #[case::rooted_exact("Example.COM.", "example.com.", Some(SniMatch::Exact("example.com.".len())))]
    #[case::rooted_exact_requires_trailing_dot("Example.COM.", "example.com", None)]
    #[case::suffix("*.Example.COM", "foo.example.com", Some(SniMatch::Suffix(".example.com".len())))]
    #[case::suffix_extra_label(
        "*.Example.COM",
        "bar.foo.example.com.",
        Some(SniMatch::Suffix(".example.com".len()))
    )]
    // The wildcard still requires at least one leading label.
    #[case::suffix_rejects_bare_name("*.Example.COM", "example.com", None)]
    fn case_insensitive(
        #[case] matches: &str,
        #[case] sni: &str,
        #[case] expected: Option<SniMatch>,
    ) {
        let m = matches.parse::<MatchSni>().expect("match parses");
        assert_eq!(m.summarize_match(&sni.parse().unwrap()), expected);
    }

    #[test]
    fn cmp() {
        assert!(SniMatch::Exact("example.com".len()) > SniMatch::Suffix(".example.com".len()));
        assert!(SniMatch::Exact("foo.example.com".len()) > SniMatch::Exact("example.com".len()));
        assert!(
            SniMatch::Suffix(".foo.example.com".len()) > SniMatch::Suffix(".example.com".len())
        );
        assert_eq!(
            SniMatch::Suffix(".foo.example.com".len()),
            SniMatch::Suffix(".bar.example.com".len())
        );
    }
}
