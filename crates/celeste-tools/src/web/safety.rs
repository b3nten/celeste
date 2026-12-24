use celeste_core::ToolError;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use std::net::IpAddr;
use url::{Host, Url};

// Conservative subset of globally routable unicast. Exclude special-use,
// transition and documentation ranges even when parts of them are routable.
fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => !matches!(
            v.octets(),
            [0 | 10 | 127 | 224..=255, ..]
                | [100, 64..=127, ..]
                | [169, 254, ..]
                | [172, 16..=31, ..]
                | [192, 0, 0 | 2, _]
                | [192, 88, 99, _]
                | [192, 168, ..]
                | [198, 18 | 19, ..]
                | [198, 51, 100, _]
                | [203, 0, 113, _]
                | [168, 63, 129, 16]
        ),
        IpAddr::V6(v) => {
            let [a, b, ..] = v.segments();
            (0x2000..=0x3fff).contains(&a)
                && !matches!(
                    (a, b),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}

pub(super) fn url(raw: &str) -> Result<Url, ToolError> {
    let invalid = || ToolError::invalid("expected a public HTTP(S) URL without credentials");
    if raw.chars().count() > 8192 || raw.chars().any(super::unsafe_char) || raw.contains('\\') {
        return Err(invalid());
    }
    let url = Url::parse(raw).map_err(|_| invalid())?;
    if !matches!(url.scheme(), "http" | "https")
        || !url.username().is_empty()
        || url.password().is_some()
        || url.as_str().len() > 8192
    {
        return Err(invalid());
    }
    let allowed = match url.host().ok_or_else(invalid)? {
        Host::Ipv4(ip) => public(ip.into()),
        Host::Ipv6(ip) => public(ip.into()),
        Host::Domain(name) => {
            let name = name.trim_end_matches('.');
            name.contains('.')
                && ![".localhost", ".local", ".internal", ".home.arpa"]
                    .iter()
                    .any(|suffix| name.ends_with(suffix))
        }
    };
    if !allowed {
        return Err(invalid());
    }
    Ok(url)
}

/// Check the actual addresses handed to the connector, not a separate DNS preflight.
pub(super) struct PublicDns;
impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addresses: Vec<_> = tokio::net::lookup_host((name.as_str(), 0)).await?.collect();
            if addresses.is_empty() || addresses.iter().any(|a| !public(a.ip())) {
                return Err("destination is not public".into());
            }
            Ok(Box::new(addresses.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn validates_destinations() {
        for s in [
            "file:///etc/passwd",
            "http://user:pass@example.org/",
            "http://localhost.",
            "http://127.1",
            "http://0x7f000001",
            "http://169.254.169.254",
            "http://10.0.0.1",
            "http://[::ffff:127.0.0.1]",
            "http://[::1]",
            "http://[fc00::1]",
            "http://[fe80::1]",
        ] {
            assert!(url(s).is_err(), "{s}");
        }
        for s in [
            "https://docs.rs/",
            "https://1.1.1.1",
            "http://[2606:4700:4700::1111]",
        ] {
            assert!(url(s).is_ok());
        }
    }
}
