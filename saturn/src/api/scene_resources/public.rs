use crate::tools::ssrf_guard;
use reqwest013::dns::{Addrs, Name, Resolve, Resolving};
use std::{
    net::{IpAddr, SocketAddr},
    sync::Arc,
};

// Exclude special-use space beyond the runtime's private-network policy.
fn routable(ip: IpAddr) -> bool {
    if ssrf_guard::is_hard_denied_ip(&ip) || !ssrf_guard::is_public_ip(&ip) {
        return false;
    }
    match ip {
        IpAddr::V4(v4) => {
            !v4.is_documentation()
                && !matches!(
                    v4.octets(),
                    [192, 0, 0, _] | [192, 88, 99, _] | [198, 18..=19, ..] | [224..=255, ..]
                )
        }
        IpAddr::V6(v6) => {
            // Global unicast only, minus protocol, test and transition ranges.
            let [first, second, ..] = v6.segments();
            (0x2000..=0x3fff).contains(&first)
                && !matches!(
                    (first, second),
                    (0x2001, 0..=0x1ff | 0xdb8) | (0x2002 | 0x3ffe, _) | (0x3fff, 0..=0xfff)
                )
        }
    }
}

pub(super) fn host_allowed(url: &url::Url) -> bool {
    match url.host() {
        Some(url::Host::Ipv4(ip)) => routable(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => routable(IpAddr::V6(ip)),
        Some(url::Host::Domain(_)) => true,
        None => false,
    }
}

struct PublicDns;

fn checked_answers(addrs: Vec<SocketAddr>) -> std::io::Result<Addrs> {
    if addrs.is_empty() || addrs.iter().any(|a| !routable(a.ip())) {
        return Err(std::io::ErrorKind::PermissionDenied.into());
    }
    Ok(Box::new(addrs.into_iter()))
}

// Hand only the checked answer to the connector, with no second lookup.
impl Resolve for PublicDns {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let answers = tokio::net::lookup_host((name.as_str(), 0)).await?;
            Ok(checked_answers(answers.collect())?)
        })
    }
}

pub(super) fn client() -> reqwest013::Result<reqwest013::Client> {
    reqwest013::Client::builder()
        .https_only(true)
        .no_proxy()
        .no_gzip()
        .redirect(reqwest013::redirect::Policy::none())
        .dns_resolver(Arc::new(PublicDns))
        .pool_max_idle_per_host(0)
        .timeout(super::DEADLINE)
        .build()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn special_use_literals_and_mixed_dns_answers_are_denied() {
        let public: SocketAddr = "8.8.8.8:443".parse().unwrap();
        let v6 = "[2606:4700:4700::1111]:443".parse().unwrap();
        let answers = vec![public, v6];
        assert_eq!(
            checked_answers(answers.clone())
                .unwrap()
                .collect::<Vec<_>>(),
            answers
        );
        assert!(checked_answers(vec![]).is_err());
        for address in [
            "10.1.1.1",
            "127.0.0.1",
            "169.254.169.254",
            "192.0.0.1",
            "192.0.2.5",
            "192.88.99.9",
            "198.18.0.0",
            "198.19.255.255",
            "198.51.100.20",
            "203.0.113.9",
            "240.0.0.2",
            "fec0::1",
            "2001:2::1",
            "2001:db8::1",
            "3fff:fff::1",
            "::ffff:198.18.0.1",
            "64:ff9b::c612:1",
            "2002:c612:1::1",
        ] {
            let ip: IpAddr = address.parse().unwrap();
            let host = match ip {
                IpAddr::V4(_) => ip.to_string(),
                IpAddr::V6(_) => format!("[{ip}]"),
            };
            assert!(
                super::super::public_url(&format!("https://{host}/")).is_err(),
                "{address}"
            );
            assert!(
                checked_answers(vec![public, SocketAddr::new(ip, 443)]).is_err(),
                "{address}"
            );
        }
    }
}
