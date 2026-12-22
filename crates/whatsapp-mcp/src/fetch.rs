//! A file named by a URL. Only https on the public internet: no proxy, no redirect that leaves it,
//! and no address that isn't public. An IP is checked here, before any socket, so a private address is
//! never dialled. A name is resolved by [`PublicOnly`], which drops any answer that isn't public.

use std::{
    fs::File,
    net::{IpAddr, SocketAddr},
    path::Path,
    sync::{Arc, OnceLock},
    time::Duration,
};

use reqwest::{
    dns::{Addrs, Name, Resolve, Resolving},
    header, redirect,
};
use rustls::{ClientConfig, RootCertStore};
use tokio::io::AsyncWriteExt as _;
use url::Url;
use whatsapp_core::media::SEND_MAX;

/// Without a byte arriving, or in all.
const STALLED: Duration = Duration::from_secs(30);
const TIMEOUT: Duration = Duration::from_hours(1);
/// Share links often go through one or two addresses to reach the file.
const REDIRECTS_MAX: usize = 5;

pub const TOO_LARGE: &str = "The file is larger than 2 GB, so it wasn't sent.";

/// A downloaded file, the media type the answer named, and its name.
pub struct Fetched {
    /// An unnamed temporary file, from its start.
    pub file: File,
    /// Its length, at most [`SEND_MAX`].
    pub size: u64,
    /// The `Content-Type`.
    pub mime: Option<String>,
    /// From `Content-Disposition`, or else the end of the address the file came from.
    pub name: Option<String>,
}

/// Downloads the file at `address` to disk.
///
/// # Errors
/// The address isn't public https, or leads to one that isn't, doesn't answer with a file, or
/// answers with more than [`SEND_MAX`] bytes.
pub async fn file(address: &str) -> Result<Fetched, String> {
    let url = public_https(address)?;
    let unreachable = |why: &str| format!("The file couldn't be fetched: {why}.");
    let mut response = http()?.get(url).send().await.map_err(|error| {
        unreachable(if error.is_redirect() {
            "it redirects too many times, or somewhere that isn't on the public internet"
        } else {
            "the address didn't answer, or isn't on the public internet"
        })
    })?;
    let status = response.status();
    if !status.is_success() {
        return Err(unreachable(&format!("it answered {status}")));
    }
    if response
        .content_length()
        .is_some_and(|length| length > SEND_MAX)
    {
        return Err(TOO_LARGE.to_owned());
    }
    let name = response
        .headers()
        .get(header::CONTENT_DISPOSITION)
        .and_then(|value| disposition_name(&String::from_utf8_lossy(value.as_bytes())))
        .or_else(|| address_name(response.url()));
    let mime = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .map(str::to_owned);
    if is_web_page(mime.as_deref(), name.as_deref()) {
        return Err(
            "The address gives a web page, not a file. A share link may need its direct \
             download address."
                .to_owned(),
        );
    }
    let unsaved = |_| "The file couldn't be saved while it downloaded.".to_owned();
    let mut file = tokio::fs::File::from_std(tempfile::tempfile().map_err(unsaved)?);
    let mut size = 0_u64;
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| unreachable("the download broke off"))?
    {
        size = size.saturating_add(chunk.len() as u64);
        if size > SEND_MAX {
            return Err(TOO_LARGE.to_owned());
        }
        file.write_all(&chunk).await.map_err(unsaved)?;
    }
    file.flush().await.map_err(unsaved)?;
    if size == 0 {
        return Err("The address answered with an empty file, so it wasn't sent.".to_owned());
    }
    Ok(Fetched {
        file: file.into_std().await,
        size,
        mime: mime.filter(|mime| !mime.starts_with("text/html")),
        name,
    })
}

/// Whether an answer is a page to look at, as a share link's often is, unless a page was asked for.
fn is_web_page(mime: Option<&str>, name: Option<&str>) -> bool {
    mime.is_some_and(|mime| mime.starts_with("text/html"))
        && !name
            .and_then(|name| Path::new(name).extension())
            .is_some_and(|end| end.eq_ignore_ascii_case("html") || end.eq_ignore_ascii_case("htm"))
}

/// The name a `Content-Disposition` gives, `filename*` before `filename`.
fn disposition_name(value: &str) -> Option<String> {
    let parameter = |wanted: &str| {
        value.split(';').skip(1).find_map(|part| {
            let (name, value) = part.split_once('=')?;
            name.trim()
                .eq_ignore_ascii_case(wanted)
                .then(|| value.trim().trim_matches('"').to_owned())
        })
    };
    let extended = parameter("filename*").and_then(|value| {
        let encoded = value.splitn(3, '\'').nth(2)?;
        Some(percent_decoded(encoded))
    });
    extended.or_else(|| parameter("filename")).and_then(|name| {
        let name = name.rsplit(['/', '\\']).next().unwrap_or_default().trim();
        (!name.is_empty()).then(|| name.to_owned())
    })
}

fn address_name(url: &Url) -> Option<String> {
    url.path_segments()
        .and_then(|mut segments| segments.next_back())
        .filter(|name| !name.is_empty())
        .map(percent_decoded)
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

/// Whether to follow a redirect to `url` after `followed` others. The address is the server's word
/// from here on, so it's held to the same rules as the one given.
fn may_follow(followed: usize, url: &Url) -> bool {
    followed <= REDIRECTS_MAX && public_https(url.as_str()).is_ok()
}

fn blocked_name(host: &str) -> bool {
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host == "localhost"
        || host.ends_with(".localhost")
        || Path::new(&host)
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
        .connect_timeout(Duration::from_secs(10))
        .read_timeout(STALLED)
        .timeout(TIMEOUT)
        .https_only(true)
        .redirect(redirect::Policy::custom(|attempt| {
            if may_follow(attempt.previous().len(), attempt.url()) {
                attempt.follow()
            } else {
                attempt.error("not public, or too many redirects")
            }
        }))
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
    fn a_redirect_goes_only_to_a_public_https_address() {
        let to = |address: &str| may_follow(1, &Url::parse(address).unwrap());
        assert!(to("https://example.com/file"));
        assert!(!to("http://example.com/file"));
        assert!(!to("https://127.0.0.1/file"));
        assert!(!to("https://[::1]/file"));
        assert!(!to("https://metadata.localhost/"));
        let public = Url::parse("https://example.com/file").unwrap();
        assert!(may_follow(REDIRECTS_MAX, &public));
        assert!(!may_follow(REDIRECTS_MAX + 1, &public));
    }

    #[test]
    fn a_file_is_named_by_the_answer_first() {
        let name = |value: &str| disposition_name(value);
        assert_eq!(
            name("attachment; filename=\"report 1.pdf\"").as_deref(),
            Some("report 1.pdf")
        );
        assert_eq!(
            name("attachment; filename=\"r.pdf\"; filename*=UTF-8''r%C3%A9sum%C3%A9.pdf")
                .as_deref(),
            Some("résumé.pdf")
        );
        assert_eq!(
            name("attachment; filename=\"../../etc/passwd\"").as_deref(),
            Some("passwd")
        );
        assert_eq!(name("inline"), None);
        assert_eq!(name("attachment; filename=\"\""), None);
        let url = Url::parse("https://example.com/a/my%20file.zip?dl=1").unwrap();
        assert_eq!(address_name(&url).as_deref(), Some("my file.zip"));
    }

    #[test]
    fn a_share_page_isn_t_taken_for_the_file() {
        let page = Some("text/html; charset=utf-8");
        assert!(is_web_page(page, Some("report.pdf")));
        assert!(is_web_page(page, None));
        assert!(!is_web_page(page, Some("Index.HTML")));
        assert!(!is_web_page(Some("application/pdf"), None));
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
