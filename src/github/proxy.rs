//! The proxy requests go through, from `HTTP_PROXY`, `HTTPS_PROXY`, and `NO_PROXY` in
//! either case. `ALL_PROXY` and the system's own settings are not read.

use super::gh::variable;
use crate::error::{Error, Result};
use std::net::IpAddr;
use url::Url;

#[derive(Clone, Debug, Default)]
pub struct Proxies {
    http: Option<Url>,
    https: Option<Url>,
    exempt: Vec<Exempt>,
    /// A CGI server sets `HTTP_PROXY` from a request's own header.
    cgi: bool,
}

/// An entry of `NO_PROXY`.
#[derive(Clone, Debug)]
enum Exempt {
    All,
    Network(IpAddr, u32),
    Address(IpAddr, Option<u16>),
    /// A domain written with its leading dot, and whether it names its own host too.
    Domain {
        suffix: String,
        host: bool,
        port: Option<u16>,
    },
}

impl Proxies {
    pub fn from_env() -> Self {
        Self::read(variable)
    }

    fn read(variable: impl Fn(&str) -> Option<String>) -> Self {
        let any = |upper, lower| variable(upper).or_else(|| variable(lower));
        Self {
            http: any("HTTP_PROXY", "http_proxy").and_then(|value| parse(&value)),
            https: any("HTTPS_PROXY", "https_proxy").and_then(|value| parse(&value)),
            exempt: exemptions(&any("NO_PROXY", "no_proxy").unwrap_or_default()),
            cgi: variable("REQUEST_METHOD").is_some(),
        }
    }

    /// The proxy of a URL, if it has one.
    pub fn of(&self, url: &Url) -> Option<Url> {
        let proxy = match url.scheme() {
            "https" => self.https.as_ref(),
            "http" => self.http.as_ref(),
            _ => None,
        }?;
        (!self.is_exempt(url)).then(|| proxy.clone())
    }

    /// Refuse a proxy that whoever sent the CGI request may have chosen.
    pub fn check(&self, url: &Url) -> Result<()> {
        if self.cgi && url.scheme() == "http" && self.http.is_some() {
            return Err(Error::message(
                "refusing to use HTTP_PROXY value in CGI environment; see golang.org/s/cgihttpproxy",
            ));
        }
        Ok(())
    }

    fn is_exempt(&self, url: &Url) -> bool {
        let Some(host) = url.host_str() else {
            return false;
        };
        let host = host.trim_matches(['[', ']']).to_lowercase();
        let port = url.port_or_known_default();
        let address: Option<IpAddr> = host.parse().ok();
        if host == "localhost" || address.is_some_and(|address| address.is_loopback()) {
            return true;
        }
        self.exempt
            .iter()
            .any(|exempt| exempt.holds(&host, address, port))
    }
}

impl Exempt {
    fn holds(&self, host: &str, address: Option<IpAddr>, port: Option<u16>) -> bool {
        match (self, address) {
            (Self::All, _) => true,
            (Self::Network(network, bits), Some(address)) => in_network(address, *network, *bits),
            (Self::Address(exempt, only), Some(address)) => {
                *exempt == address && (only.is_none() || *only == port)
            }
            (
                Self::Domain {
                    suffix,
                    host: own,
                    port: only,
                },
                None,
            ) => {
                (host.ends_with(suffix) || (*own && *host == suffix[1..]))
                    && (only.is_none() || *only == port)
            }
            _ => false,
        }
    }
}

fn in_network(address: IpAddr, network: IpAddr, bits: u32) -> bool {
    match (address, network) {
        (IpAddr::V4(address), IpAddr::V4(network)) => {
            let shift = 32u32.saturating_sub(bits);
            let prefix = |ip: std::net::Ipv4Addr| ip.to_bits().checked_shr(shift).unwrap_or(0);
            prefix(address) == prefix(network)
        }
        (IpAddr::V6(address), IpAddr::V6(network)) => {
            let shift = 128u32.saturating_sub(bits);
            let prefix = |ip: std::net::Ipv6Addr| ip.to_bits().checked_shr(shift).unwrap_or(0);
            prefix(address) == prefix(network)
        }
        _ => false,
    }
}

/// Read a proxy's address, which may leave out its scheme.
fn parse(value: &str) -> Option<Url> {
    let whole = Url::parse(value).ok().filter(Url::has_host);
    let mut url = whole.or_else(|| Url::parse(&format!("http://{value}")).ok())?;
    if matches!(url.scheme(), "socks5" | "socks5h") {
        // Names are resolved by the proxy either way.
        let port = url.port().unwrap_or(1080);
        url = Url::parse(&url.as_str().replacen("socks5:", "socks5h:", 1)).ok()?;
        url.set_port(Some(port)).ok()?;
    }
    Some(url)
}

fn exemptions(list: &str) -> Vec<Exempt> {
    let mut exempt = Vec::new();
    for entry in list.split(',') {
        let entry = entry.trim().to_lowercase();
        if entry == "*" {
            return vec![Exempt::All];
        }
        exempt.extend(exemption(&entry));
    }
    exempt
}

fn exemption(entry: &str) -> Option<Exempt> {
    if let Some((network, bits)) = entry.split_once('/')
        && let (Ok(network), Ok(bits)) = (network.parse::<IpAddr>(), bits.parse::<u32>())
        && bits <= if network.is_ipv4() { 32 } else { 128 }
    {
        return Some(Exempt::Network(network, bits));
    }
    if let Ok(address) = entry.parse() {
        return Some(Exempt::Address(address, None));
    }
    let (host, port) = match entry.rsplit_once(':') {
        Some((host, port)) => (host, Some(port.parse().ok()?)),
        None => (entry, None),
    };
    let host = host.trim_matches(['[', ']']);
    if let Ok(address) = host.parse() {
        return Some(Exempt::Address(address, port));
    }
    let host = host
        .strip_prefix('*')
        .filter(|rest| rest.starts_with('.'))
        .unwrap_or(host);
    if host.is_empty() {
        return None;
    }
    let own = !host.starts_with('.');
    Some(Exempt::Domain {
        suffix: if own {
            format!(".{host}")
        } else {
            host.to_owned()
        },
        host: own,
        port,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(text: &str) -> Url {
        Url::parse(text).unwrap()
    }

    #[test]
    fn exemptions_match_hosts_ports_and_networks() {
        let cases = [
            ("github.com", "https://api.github.com/", true),
            ("github.com", "https://github.com/", true),
            ("github.com", "https://notgithub.com/", false),
            (".github.com", "https://github.com/", false),
            ("*.github.com", "https://api.github.com/", true),
            ("api.github.com:443", "https://api.github.com/", true),
            ("api.github.com:8443", "https://api.github.com/", false),
            ("API.GitHub.com", "https://api.github.com/", true),
            ("other, *", "https://api.github.com/", true),
            ("10.0.0.0/8", "https://10.1.2.3/", true),
            ("10.0.0.0/8", "https://11.1.2.3/", false),
            ("0.0.0.0/0", "https://11.1.2.3/", true),
            ("10.1.2.3", "https://10.1.2.3/", true),
            ("10.1.2.3:80", "https://10.1.2.3/", false),
            ("[fd00::1]:443", "https://[fd00::1]/", true),
            ("fd00::/8", "https://[fd00::1]/", true),
            ("fd00::/8", "https://10.1.2.3/", false),
            (
                "github.com:bad, ,:80,10.0.0.0/99",
                "https://api.github.com/",
                false,
            ),
            ("", "https://localhost:9/", true),
            ("", "https://127.0.0.1/", true),
            ("", "https://api.github.com/", false),
        ];
        for (list, target, exempt) in cases {
            let proxies = Proxies {
                https: parse("proxy:1"),
                exempt: exemptions(list),
                ..Proxies::default()
            };
            assert_eq!(
                proxies.of(&url(target)).is_none(),
                exempt,
                "{list} {target}"
            );
        }
    }

    #[test]
    fn addresses_may_leave_out_their_scheme() {
        for (value, want) in [
            ("127.0.0.1:8080", Some("http://127.0.0.1:8080/")),
            ("proxy:8080", Some("http://proxy:8080/")),
            ("https://proxy", Some("https://proxy/")),
            ("socks5://proxy", Some("socks5h://proxy:1080")),
            ("socks5h://u:p@proxy:9", Some("socks5h://u:p@proxy:9")),
            ("a b", None),
        ] {
            assert_eq!(parse(value).map(String::from).as_deref(), want, "{value}");
        }
    }

    #[test]
    fn only_the_variables_that_name_proxies_are_read() {
        let host = |set: &[(&str, &str)]| {
            let read = |name: &str| {
                let found = set.iter().find(|(known, _)| *known == name);
                found.map(|(_, value)| (*value).to_owned())
            };
            let proxy = Proxies::read(read).of(&url("https://api.github.com/"))?;
            proxy.host_str().map(str::to_owned)
        };
        assert_eq!(
            host(&[("ALL_PROXY", "a"), ("all_proxy", "b"), ("HTTP_PROXY", "c")]),
            None
        );
        assert_eq!(
            host(&[("https_proxy", "low"), ("ALL_PROXY", "a")]).as_deref(),
            Some("low")
        );
        assert_eq!(
            host(&[("HTTPS_PROXY", "up"), ("https_proxy", "low")]).as_deref(),
            Some("up")
        );
        assert_eq!(
            host(&[("HTTPS_PROXY", "up"), ("no_proxy", "github.com")]),
            None
        );
    }

    #[test]
    fn each_scheme_has_its_own_proxy() {
        let mut proxies = Proxies {
            http: parse("plain:1"),
            https: parse("secure:2"),
            ..Proxies::default()
        };
        let host = |proxies: &Proxies, target| proxies.of(&url(target)).map(String::from);
        assert_eq!(
            host(&proxies, "http://x/").as_deref(),
            Some("http://plain:1/")
        );
        assert_eq!(
            host(&proxies, "https://x/").as_deref(),
            Some("http://secure:2/")
        );
        assert_eq!(host(&proxies, "ftp://x/"), None);
        assert!(proxies.check(&url("http://x/")).is_ok());
        proxies.cgi = true;
        assert!(proxies.check(&url("http://x/")).is_err());
        assert!(proxies.check(&url("https://x/")).is_ok());
    }
}
