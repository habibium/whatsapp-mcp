//! A file named by a URL. Only https on the public internet: no redirect, no proxy, and no
//! address that isn't public. An IP is checked here, before any socket, so a private address is
//! never dialled. A name is resolved by [`PublicOnly`], which drops any answer that isn't public.

use std::{
    net::{IpAddr, SocketAddr},
    sync::{Arc, OnceLock},
    time::Duration,
};

use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    header, redirect,
};
use rustls::{ClientConfig, RootCertStore};
use url::Url;
use whatsapp_core::media::FILE_MAX;

const TIMEOUT: Duration = Duration::from_secs(30);

/// The bytes, the media type the answer named, and the file name the path ends in.
pub struct Fetched {
    /// The body, at most 16 MB.
    pub bytes: Vec<u8>,
    /// The `Content-Type`, without a `text/html` answer.
    pub mime: Option<String>,
    /// The last path segment, percent-decoded.
    pub name: Option<String>,
}

/// The file at `address`.
///
/// # Errors
/// The address isn't public https, doesn't answer with a file, or answers with more than 16 MB.
pub async fn file(address: &str) -> Result<Fetched, String> {
    let url = public_https(address)?;
    let name = url
        .path_segments()
        .and_then(|mut segments| segments.next_back())
        .filter(|name| !name.is_empty())
        .map(percent_decoded);
    let unreachable = |why: &str| format!("The file couldn't be fetched: {why}.");
    let mut response =
        http()?.get(url).send().await.map_err(|_| {
            unreachable("the address didn't answer, or isn't on the public internet")
        })?;
    let status = response.status();
    if status.is_redirection() {
        return Err(unreachable(
            "it redirects elsewhere; give the address it leads to",
        ));
    }
    if !status.is_success() {
        return Err(unreachable(&format!("it answered {status}")));
    }
    if response
        .content_length()
        .is_some_and(|length| length > FILE_MAX as u64)
    {
        return Err("The file is larger than 16 MB, so it wasn't sent.".to_owned());
    }
    let mime = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned)
        .filter(|mime| !mime.starts_with("text/html"));
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| unreachable("the download broke off"))?
    {
        if bytes.len().saturating_add(chunk.len()) > FILE_MAX {
            return Err("The file is larger than 16 MB, so it wasn't sent.".to_owned());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Fetched { bytes, mime, name })
}

/// Accepts a public https URL and nothing else. No network.
///
/// # Errors
/// The address isn't https, has no host, or names a private, local, or otherwise non-public IP.
pub fn public_https(address: &str) -> Result<Url, String> {
    let url = Url::parse(address.trim())
        .ok()
        .filter(|url| url.scheme() == "https" && url.host().is_some())
        .ok_or_else(|| "`url` must be an https address.".to_owned())?;
    if url.host_str().is_some_and(blocked_name) {
        return Err("`url` must be an https address on the public internet.".to_owned());
    }
    let private = match url.host() {
        Some(url::Host::Ipv4(ip)) => !is_public(IpAddr::V4(ip)),
        Some(url::Host::Ipv6(ip)) => !is_public(IpAddr::V6(ip)),
        Some(url::Host::Domain(_)) | None => false,
    };
    if private {
        return Err("`url` must be an https address on the public internet.".to_owned());
    }
    Ok(url)
}

fn blocked_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || std::path::Path::new(&host)
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("local"))
}

fn percent_decoded(text: &str) -> String {
    url::form_urlencoded::parse(format!("n={}", text.replace('+', "%2B")).as_bytes())
        .next()
        .map_or_else(|| text.to_owned(), |(_, value)| value.into_owned())
}

fn http() -> Result<&'static reqwest::Client, String> {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    if let Some(client) = CLIENT.get() {
        return Ok(client);
    }
    let tls =
        ClientConfig::builder_with_provider(Arc::new(rustls::crypto::ring::default_provider()))
            .with_safe_default_protocol_versions()
            .map_err(|_| "Couldn't start a secure connection.".to_owned())?
            .with_root_certificates(RootCertStore {
                roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
            })
            .with_no_client_auth();
    let built = reqwest::Client::builder()
        .tls_backend_preconfigured(tls)
        .user_agent(concat!("whatsapp-mcp/", env!("CARGO_PKG_VERSION")))
        .timeout(TIMEOUT)
        .https_only(true)
        .redirect(redirect::Policy::none())
        .no_proxy()
        .dns_resolver(Arc::new(PublicOnly))
        .build()
        .map_err(|_| "Couldn't start a secure connection.".to_owned())?;
    Ok(CLIENT.get_or_init(|| built))
}

/// Resolves names to public addresses only. The connection uses an address this returned.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let addrs: Vec<SocketAddr> = tokio::net::lookup_host((name.as_str(), 0))
                .await?
                .filter(|addr| is_public(addr.ip()))
                .collect();
            if addrs.is_empty() {
                return Err("the name has no public address".into());
            }
            Ok(Box::new(addrs.into_iter()) as Addrs)
        })
    }
}

fn is_public(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => {
            let [a, b, c, _] = ip.octets();
            !(ip.is_private()
                || ip.is_loopback()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || ip.is_multicast()
                || ip.is_documentation()
                || a == 0
                || (a == 100 && b & 0xc0 == 64)
                || (a == 192 && b == 0 && c == 0)
                || (a == 198 && b & 0xfe == 18)
                || a >= 240)
        }
        IpAddr::V6(ip) => {
            let segments = ip.segments();
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_multicast()
                || ip.is_unique_local()
                || ip.is_unicast_link_local()
                || segments[..6] == [0; 6]
                || (segments[0] == 0x2001 && segments[1] == 0xdb8)
                || (segments[0] == 0x64 && segments[1] == 0xff9b))
        }
    }
}

#[cfg(test)]
mod tests {
    use std::net::{Ipv4Addr, Ipv6Addr};

    use super::*;

    #[test]
    fn only_public_addresses_pass() {
        assert!(is_public(IpAddr::V4(Ipv4Addr::new(8, 8, 8, 8))));
        assert!(!is_public(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        assert!(!is_public(IpAddr::V4(Ipv4Addr::new(10, 1, 2, 3))));
        assert!(!is_public(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 1))));
        assert!(!is_public(IpAddr::V4(Ipv4Addr::new(169, 254, 1, 1))));
        assert!(!is_public(IpAddr::V4(Ipv4Addr::new(100, 64, 0, 1))));
        assert!(!is_public(IpAddr::V6(Ipv6Addr::LOCALHOST)));
        assert!(!is_public("2001:db8::1".parse().unwrap()));
    }

    #[test]
    fn a_url_is_refused_before_any_connection() {
        assert!(public_https("http://example.com/a").is_err());
        assert!(public_https("https://127.0.0.1/a").is_err());
        assert!(public_https("https://localhost/a").is_err());
        assert!(public_https("https://10.0.0.1/a").is_err());
        assert!(public_https("https://8.8.8.8/a").is_ok());
        assert!(public_https("not a url").is_err());
    }

    #[test]
    fn a_names_escapes_are_undone() {
        assert_eq!(percent_decoded("March%20invoice.pdf"), "March invoice.pdf");
        assert_eq!(percent_decoded("a+b.txt"), "a+b.txt");
    }
}
