//! Where a connection may go, whoever supplied its URL.
//!
//! An MCP URL can come from an app or a user, and Faber is the one that
//! dials it, from inside Faber's network. So every connection, whatever
//! [`UrlPolicy`](crate::UrlPolicy) admitted it, passes this guard too:
//!
//! - **`https` only**, with no credentials in the URL.
//! - **No redirects.** A `3xx` is the server's answer, not a new place to go.
//! - **Resolved once, then pinned.** The host is resolved when the
//!   connection opens, every address it gave is checked, and the HTTP client
//!   only ever dials those addresses. A name that later resolves elsewhere
//!   (DNS rebinding) changes nothing for an open connection.
//! - **Public addresses only.** A host with any address in a private,
//!   loopback, link-local (which holds the cloud metadata endpoints),
//!   carrier-grade NAT, documentation, multicast or otherwise reserved range
//!   is refused, as is an address literal in one.
//!
//! [`Egress::allow_local`] turns off the last rule and allows `http`, for a
//! server on this machine during development and tests.

use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::sync::Arc;

use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use url::{Host, Url};

use crate::Refused;

/// The guard every connection passes. See the module docs.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Egress {
    allow_local: bool,
}

impl Egress {
    /// Public `https` hosts only. What production runs.
    pub const fn strict() -> Self {
        Egress { allow_local: false }
    }

    /// Also `http`, and hosts on this machine or the local network.
    pub const fn allow_local() -> Self {
        Egress { allow_local: true }
    }

    /// The checks that need no network: scheme, credentials, and an
    /// address literal's range.
    pub fn check_url(&self, url: &Url) -> Result<(), Refused> {
        match url.scheme() {
            "https" => {}
            "http" if self.allow_local => {}
            _ => return Err(Refused::Scheme),
        }
        if !url.username().is_empty() || url.password().is_some() {
            return Err(Refused::Credentials);
        }
        match url.host() {
            None => Err(Refused::NoHost),
            Some(Host::Ipv4(ip)) => self.check_ip(IpAddr::V4(ip)),
            Some(Host::Ipv6(ip)) => self.check_ip(IpAddr::V6(ip)),
            Some(Host::Domain(_)) => Ok(()),
        }
    }

    fn check_ip(&self, ip: IpAddr) -> Result<(), Refused> {
        if self.allow_local || is_public(ip) {
            Ok(())
        } else {
            Err(Refused::Address(ip))
        }
    }

    /// Resolves the URL's host and checks every address, returning the ones
    /// the connection is pinned to.
    pub(crate) async fn resolve(&self, url: &Url) -> Result<Pinned, Refused> {
        self.check_url(url)?;
        let port = url.port_or_known_default().ok_or(Refused::NoHost)?;
        let host = match url.host() {
            Some(Host::Domain(domain)) => domain.to_owned(),
            // A literal is dialed as given and was checked above; reqwest
            // does not consult the resolver for it.
            Some(Host::Ipv4(_) | Host::Ipv6(_)) => return Ok(Pinned::literal()),
            None => return Err(Refused::NoHost),
        };
        let addrs: Vec<SocketAddr> = tokio::net::lookup_host((host.as_str(), port))
            .await
            .map_err(|error| Refused::Resolve(error.to_string()))?
            .collect();
        if addrs.is_empty() {
            return Err(Refused::Resolve("the host has no addresses".into()));
        }
        // Every address, not just one: a name that answers with a public
        // address and a private one is not one to trust with either.
        for addr in &addrs {
            self.check_ip(addr.ip())?;
        }
        Ok(Pinned {
            host: Some(host),
            addrs: Arc::from(addrs),
        })
    }
}

/// The addresses a connection was resolved to, and the resolver that only
/// ever answers with them.
#[derive(Clone, Debug)]
pub(crate) struct Pinned {
    host: Option<String>,
    addrs: Arc<[SocketAddr]>,
}

impl Pinned {
    fn literal() -> Self {
        Pinned {
            host: None,
            addrs: Arc::from(Vec::new()),
        }
    }
}

impl Resolve for Pinned {
    fn resolve(&self, name: Name) -> Resolving {
        let answer = match &self.host {
            Some(host) if host.eq_ignore_ascii_case(name.as_str()) => {
                let pinned = Arc::clone(&self.addrs);
                let addrs: Addrs = Box::new((0..pinned.len()).map(move |at| pinned[at]));
                Ok(addrs)
            }
            // Redirects are off and the client talks to one URL, so another
            // name is a bug; it is refused rather than looked up.
            _ => Err(format!("{} is not this connection's host", name.as_str()).into()),
        };
        Box::pin(std::future::ready(answer))
    }
}

/// Whether an address is one Faber may dial for a user-supplied URL.
pub fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => is_public_v4(ip),
        IpAddr::V6(ip) => is_public_v6(ip),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    let reserved = a == 0 // "this network"
        || a == 10 // private
        || a == 127 // loopback
        || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT, Alibaba's metadata
        || (a == 169 && b == 254) // link-local, the cloud metadata endpoints
        || (a == 172 && (16..32).contains(&b)) // private
        || (a == 192 && b == 0 && c == 0) // IETF protocol assignments
        || (a == 192 && b == 0 && c == 2) // documentation
        || (a == 192 && b == 88 && c == 99) // 6to4 relay anycast
        || (a == 192 && b == 168) // private
        || (a == 198 && (18..20).contains(&b)) // benchmarking
        || (a == 198 && b == 51 && c == 100) // documentation
        || (a == 203 && b == 0 && c == 113) // documentation
        || a >= 224; // multicast, reserved, broadcast
    !reserved
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    // An address that carries an IPv4 one reaches that one.
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let segments = ip.segments();
    match segments {
        // ::/128 unspecified, ::1 loopback, and the deprecated
        // IPv4-compatible ::a.b.c.d.
        [0, 0, 0, 0, 0, 0, _, _] => false,
        // 64:ff9b::/96 NAT64 and 64:ff9b:1::/48 local NAT64: the IPv4
        // address in the low bits.
        [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => is_public_v4(embedded(hi, lo)),
        [0x64, 0xff9b, 1, ..] => false,
        // 6to4: the IPv4 address in the second and third segments.
        [0x2002, hi, lo, ..] => is_public_v4(embedded(hi, lo)),
        // 100::/64 discard.
        [0x100, 0, 0, 0, ..] => false,
        // 2001:db8::/32 documentation; 2001::/23 IETF protocol assignments
        // (Teredo among them) beyond the few global ones is not worth
        // carving: refuse the block.
        [0x2001, 0xdb8, ..] => false,
        [0x2001, second, ..] if second < 0x200 => false,
        // 3fff::/20 documentation.
        [first, ..] if first & 0xfff0 == 0x3ff0 => false,
        // fc00::/7 unique local (AWS's fd00:ec2::254 metadata among them),
        // fe80::/10 link-local, fec0::/10 site-local, ff00::/8 multicast.
        [first, ..] if first & 0xfe00 == 0xfc00 => false,
        [first, ..] if first & 0xffc0 == 0xfe80 => false,
        [first, ..] if first & 0xffc0 == 0xfec0 => false,
        [first, ..] if first & 0xff00 == 0xff00 => false,
        _ => true,
    }
}

fn embedded(hi: u16, lo: u16) -> Ipv4Addr {
    let [a, b] = hi.to_be_bytes();
    let [c, d] = lo.to_be_bytes();
    Ipv4Addr::new(a, b, c, d)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn public(text: &str) -> bool {
        is_public(text.parse().unwrap())
    }

    #[test]
    fn refuses_private_and_reserved_v4() {
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "100.100.100.200",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.0.0.8",
            "192.0.2.1",
            "192.168.1.1",
            "198.18.0.1",
            "198.51.100.7",
            "203.0.113.9",
            "224.0.0.1",
            "240.0.0.1",
            "255.255.255.255",
        ] {
            assert!(!public(ip), "{ip} should be refused");
        }
    }

    #[test]
    fn admits_public_v4() {
        for ip in [
            "1.1.1.1",
            "8.8.8.8",
            "172.32.0.1",
            "100.128.0.1",
            "192.0.1.1",
        ] {
            assert!(public(ip), "{ip} should be admitted");
        }
    }

    #[test]
    fn refuses_private_and_reserved_v6() {
        for ip in [
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:169.254.169.254",
            "::127.0.0.1",
            "64:ff9b::10.0.0.1",
            "64:ff9b:1::1",
            "2002:7f00:1::",
            "2002:a9fe:a9fe::1",
            "100::1",
            "2001:db8::1",
            "2001::1",
            "3fff::1",
            "fc00::1",
            "fd00:ec2::254",
            "fe80::1",
            "fec0::1",
            "ff02::1",
        ] {
            assert!(!public(ip), "{ip} should be refused");
        }
    }

    #[test]
    fn admits_public_v6() {
        for ip in [
            "2606:4700:4700::1111",
            "2a00:1450:4001::200e",
            "::ffff:8.8.8.8",
            "64:ff9b::808:808",
            "2002:808:808::1",
        ] {
            assert!(public(ip), "{ip} should be admitted");
        }
    }

    #[test]
    fn strict_url_rules() {
        let strict = Egress::strict();
        let check = |url: &str| strict.check_url(&Url::parse(url).unwrap());
        assert_eq!(check("https://example.com/mcp"), Ok(()));
        assert_eq!(check("http://example.com/mcp"), Err(Refused::Scheme));
        assert_eq!(check("ftp://example.com/mcp"), Err(Refused::Scheme));
        assert_eq!(
            check("https://user:pass@example.com/mcp"),
            Err(Refused::Credentials)
        );
        assert_eq!(
            check("https://127.0.0.1/mcp"),
            Err(Refused::Address("127.0.0.1".parse().unwrap()))
        );
        assert_eq!(
            check("https://[::1]/mcp"),
            Err(Refused::Address("::1".parse().unwrap()))
        );
    }

    #[test]
    fn allow_local_admits_http_and_loopback() {
        let local = Egress::allow_local();
        assert_eq!(
            local.check_url(&Url::parse("http://127.0.0.1:8080/mcp").unwrap()),
            Ok(())
        );
        assert_eq!(
            local.check_url(&Url::parse("ftp://127.0.0.1/mcp").unwrap()),
            Err(Refused::Scheme)
        );
    }

    #[tokio::test]
    async fn resolve_refuses_a_name_for_loopback() {
        let refused = Egress::strict()
            .resolve(&Url::parse("https://localhost/mcp").unwrap())
            .await
            .unwrap_err();
        assert!(matches!(refused, Refused::Address(ip) if ip.is_loopback()));
    }

    #[tokio::test]
    async fn pinned_answers_only_its_host() {
        let pinned = Egress::allow_local()
            .resolve(&Url::parse("http://localhost:9/mcp").unwrap())
            .await
            .unwrap();
        let addrs: Vec<_> = pinned
            .resolve("LOCALHOST".parse().unwrap())
            .await
            .unwrap()
            .collect();
        assert!(!addrs.is_empty());
        assert!(
            pinned
                .resolve("example.com".parse().unwrap())
                .await
                .is_err()
        );
    }
}
