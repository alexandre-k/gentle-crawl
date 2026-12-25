//! SSRF-safe public URL checks, DNS resolution, and HTTP client builder.

use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

/// True when `ip` is a globally routable public address (not private, loopback,
/// link-local, unspecified, broadcast, multicast, `0.0.0.0/8`, CGNAT
/// `100.64.0.0/10`, IPv6 ULA `fc00::/7`, or an IPv4-mapped form of any of those).
pub fn is_public(ip: &IpAddr) -> bool {
    match ip {
        IpAddr::V4(v) => {
            let o = v.octets();
            !(v.is_private()
                || v.is_loopback()
                || v.is_link_local()
                || v.is_unspecified()
                || v.is_broadcast()
                || v.is_multicast()
                || o[0] == 0
                || (o[0] == 100 && (64..128).contains(&o[1])))
        }
        IpAddr::V6(v) => {
            if let Some(m) = v.to_ipv4_mapped() {
                return is_public(&IpAddr::V4(m));
            }
            let s = v.segments();
            !(v.is_loopback()
                || v.is_unspecified()
                || v.is_multicast()
                || (s[0] & 0xfe00) == 0xfc00
                || (s[0] & 0xffc0) == 0xfe80)
        }
    }
}

/// Refuse non-http(s), IP literals in private ranges and obviously internal names.
pub fn public_url(url: &str) -> Result<reqwest::Url, String> {
    let u = reqwest::Url::parse(url.trim()).map_err(|e| e.to_string())?;
    if !matches!(u.scheme(), "http" | "https") {
        return Err("only http(s) links".into());
    }
    let host = u.host_str().unwrap_or("").to_ascii_lowercase();
    if host.is_empty()
        || host == "localhost"
        || !host.contains('.')
        || [".local", ".svc", ".internal", ".lan", ".home.arpa", ".localhost"]
            .iter()
            .any(|s| host.ends_with(s))
        || host.contains(".svc.")
    {
        return Err("internal host".into());
    }
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>()
        && !is_public(&ip)
    {
        return Err("private address".into());
    }
    Ok(u)
}

/// Can this host send to IPv6 addresses? Asks the kernel for a route once; a UDP
/// connect sends nothing.
fn has_ipv6() -> bool {
    static HAS_IPV6: OnceLock<bool> = OnceLock::new();
    *HAS_IPV6.get_or_init(|| std::net::UdpSocket::bind("[::]:0").is_ok_and(|s| s.connect("[2000::1]:443").is_ok()))
}

/// The addresses to try for a site: public ones this host has a route to, at most
/// two of each kind, since every address tried takes a slot on the line.
pub fn usable(all: impl Iterator<Item = SocketAddr>, ipv6: bool) -> Result<Vec<SocketAddr>, &'static str> {
    let mut public = all.filter(|a| is_public(&a.ip())).peekable();
    if public.peek().is_none() {
        return Err("host resolves only to private addresses");
    }
    let (mut v4, mut v6) = (0, 0);
    let addrs: Vec<SocketAddr> = public
        .filter(|a| {
            let n = if a.is_ipv4() { &mut v4 } else { &mut v6 };
            *n += 1;
            *n <= 2 && (a.is_ipv4() || ipv6)
        })
        .collect();
    if addrs.is_empty() { Err("host has only IPv6 addresses, and this server has no IPv6") } else { Ok(addrs) }
}

/// DNS resolver that drops private and internal addresses, also across redirects.
#[derive(Debug, Clone, Copy, Default)]
pub struct PublicResolver;

impl reqwest::dns::Resolve for PublicResolver {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        Box::pin(async move {
            let addrs = usable(tokio::net::lookup_host((name.as_str(), 0)).await?, has_ipv6())?;
            Ok(Box::new(addrs.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

/// A `reqwest::ClientBuilder` configured with [`PublicResolver`], connection
/// counting on `line`, short idle pooling, and up to four redirects.
pub fn client_builder(line: &Arc<crate::line::Line>, user_agent: &str) -> reqwest::ClientBuilder {
    reqwest::Client::builder()
        .timeout(Duration::from_secs(20))
        .connect_timeout(Duration::from_secs(6))
        .redirect(reqwest::redirect::Policy::limited(4))
        .dns_resolver(Arc::new(PublicResolver))
        .connector_layer(crate::line::Count(line.clone()))
        .pool_max_idle_per_host(1)
        .pool_idle_timeout(Duration::from_secs(15))
        .user_agent(user_agent)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn addresses_worth_trying() {
        let a = |s: &str| -> Vec<SocketAddr> { s.split(' ').map(|x| SocketAddr::new(x.parse().unwrap(), 0)).collect() };
        let all = a("2606:4700::1 2606:4700::2 2606:4700::3 104.16.0.1 104.16.0.2 104.16.0.3");
        assert_eq!(usable(all.iter().copied(), false).unwrap(), a("104.16.0.1 104.16.0.2"));
        assert_eq!(usable(all.iter().copied(), true).unwrap(), a("2606:4700::1 2606:4700::2 104.16.0.1 104.16.0.2"));
        assert!(usable(a("2606:4700::1").into_iter(), false).unwrap_err().contains("no IPv6"));
        assert!(usable(a("10.0.0.1 ::1").into_iter(), true).unwrap_err().contains("private"));
    }

    #[test]
    fn private_targets() {
        assert!(!is_public(&"192.168.8.1".parse().unwrap()));
        assert!(!is_public(&"10.43.0.1".parse().unwrap()));
        assert!(!is_public(&"100.100.1.1".parse().unwrap()));
        assert!(!is_public(&"::ffff:127.0.0.1".parse().unwrap()));
        assert!(is_public(&"1.1.1.1".parse().unwrap()));
        assert!(public_url("http://billing.billing.svc.cluster.local:8081/").is_err());
        assert!(public_url("http://127.0.0.1/").is_err());
        assert!(public_url("file:///etc/passwd").is_err());
        assert!(public_url("http://intranet/").is_err());
        assert!(public_url("https://www.reuters.com/world/").is_ok());
    }
}
