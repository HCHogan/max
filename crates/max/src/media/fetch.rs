//! Safe HTTP media fetching: single GET request restricted to public IP
//! addresses with a hard byte limit.

use std::error::Error as StdError;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use axum::body::Bytes;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::{Action, Attempt, Policy};
use reqwest::{Client, ClientBuilder, Response, Url, header};
use tokio::net::lookup_host;

/// End-to-end request timeout from connection establishment to last byte.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// Builds the HTTP client used for media downloads, restricted to public IPs
/// ([`is_public`]).
///
/// Chat members can supply arbitrary URLs (e.g., card previews or forwarded
/// attachments), and downloaded files become readable inside guest VMs that are
/// otherwise isolated from private networks.
///
/// Both initial URLs and redirect targets are validated: hostnames are
/// filtered via the custom DNS resolver (`PublicOnly`), while literal IP URLs
/// (which bypass DNS resolution) are checked by [`open`] and the redirect
/// policy (`hop`).
///
/// If an environment proxy is configured, reqwest delegates DNS resolution to
/// the proxy, so only literal IP URLs are checked locally.
///
/// # Errors
///
/// Returns an error if the HTTP client fails to build.
pub fn client() -> reqwest::Result<Client> {
    builder().build()
}

fn builder() -> ClientBuilder {
    Client::builder()
        .connect_timeout(Duration::from_secs(10))
        .timeout(TIMEOUT)
        .dns_resolver(PublicOnly)
        .redirect(Policy::custom(hop))
}

/// Returns `true` if `address` is a publicly routable IP address safe for
/// media downloads.
///
/// Rejects addresses that could reach internal or host-local services:
///
/// - loopback (`127.0.0.0/8`, `::1`) and unspecified / "this network"
///   (`0.0.0.0/8`, `::`): host-local services including `max` itself;
/// - private ranges (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`, and
///   IPv6 ULA `fc00::/7`): host LAN and VM TAP interfaces;
/// - CGNAT shared space (`100.64.0.0/10`): host tailnet;
/// - link-local (`169.254.0.0/16`, `fe80::/10`): link neighbors and cloud
///   metadata endpoints;
/// - broadcast and multicast (`255.255.255.255`, `224.0.0.0/4`, `ff00::/8`).
///
/// IPv4-mapped (`::ffff:a.b.c.d`) and IPv4-compatible (`::a.b.c.d`) IPv6
/// addresses are evaluated using their embedded IPv4 address.
///
/// `198.18.0.0/15` (benchmark range) is allowed because transparent proxies
/// commonly return fake-IP DNS answers in this block for public hostnames.
#[must_use]
pub fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_v4(address),
        // `::1` and `::` map via `to_ipv4` to 0.0.0.1 and 0.0.0.0 ("this network").
        IpAddr::V6(address) => match address.to_ipv4() {
            Some(held) => is_public_v4(held),
            None => {
                !(address.is_unique_local()
                    || address.is_unicast_link_local()
                    || address.is_multicast())
            }
        },
    }
}

fn is_public_v4(address: Ipv4Addr) -> bool {
    let [first, second, ..] = address.octets();
    let this_network = first == 0;
    let shared = first == 100 && second & 0b1100_0000 == 64;
    !(this_network
        || shared
        || address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_broadcast()
        || address.is_multicast())
}

/// Extracts a literal IP address from `url`'s host, if present (literal IPs
/// bypass the DNS resolver).
fn written(url: &Url) -> Option<IpAddr> {
    let host = url.host_str()?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.parse().ok()
}

/// Returns `Some(Error::NotPublic)` if `url` specifies a non-public literal IP.
fn refused(url: &Url) -> Option<Error> {
    written(url)
        .filter(|address| !is_public(*address))
        .map(Error::NotPublic)
}

/// System DNS resolver wrapper that filters out non-public IPs and rejects
/// hostnames resolving exclusively to non-public addresses.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> = lookup_host((name.as_str(), 0)).await?.collect();
            let public: Vec<SocketAddr> = found
                .iter()
                .copied()
                .filter(|address| is_public(address.ip()))
                .collect();
            match found.first() {
                Some(first) if public.is_empty() => Err(Error::NotPublic(first.ip()).into()),
                _ => Ok(Box::new(public.into_iter()) as Addrs),
            }
        })
    }
}

/// Redirect policy matching reqwest's default (up to 10 hops) while rejecting
/// redirects to non-public literal IP URLs.
fn hop(attempt: Attempt<'_>) -> Action {
    match refused(attempt.url()) {
        Some(error) => attempt.error(error),
        None => Policy::default().redirect(attempt),
    }
}

/// Streaming response body bounded by a maximum byte count.
#[derive(Debug)]
pub struct Body {
    response: Response,
    most: u64,
    read: u64,
}

/// Download failure.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// Payload exceeded the configured byte limit.
    #[error("too large")]
    TooLarge,
    /// Non-2xx HTTP status (e.g., 404 for an expired URL).
    #[error("HTTP {0}")]
    Status(u16),
    /// URL, DNS answer, or redirect resolved to a non-public IP (see [`is_public`]).
    #[error("refused, {0} isn't a public address")]
    NotPublic(IpAddr),
    /// Network, TLS, URL parse, or timeout error.
    #[error("{0}")]
    Failed(String),
}

impl Error {
    /// Returns `true` for transient errors (5xx, 429, or transport failures)
    /// and `false` for permanent errors (4xx, oversized, or non-public IP).
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::TooLarge | Self::NotPublic(_) => false,
            Self::Status(status) => *status >= 500 || *status == 429,
            Self::Failed(_) => true,
        }
    }
}

/// Opens a GET download for `url` using [`client`], returning the bounded
/// [`Body`] and parsed MIME type (if present). Rejects non-public targets and
/// responses whose `Content-Length` exceeds `most` bytes.
///
/// # Errors
///
/// Returns [`Error::Status`] on non-2xx responses, [`Error::TooLarge`] when
/// `Content-Length` exceeds `most`, [`Error::NotPublic`] when targeting a
/// non-public IP, and [`Error::Failed`] on invalid URLs or transport failures.
pub async fn open(http: &Client, url: &str, most: u64) -> Result<(Body, Option<String>), Error> {
    let url = Url::parse(url).map_err(|error| Error::Failed(error.to_string()))?;
    if let Some(error) = refused(&url) {
        return Err(error);
    }
    let response = http.get(url).send().await.map_err(failed)?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::Status(status.as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > most)
    {
        return Err(Error::TooLarge);
    }
    let mime = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|mime| mime.trim().to_ascii_lowercase())
        .filter(|mime| !mime.is_empty());
    let body = Body {
        response,
        most,
        read: 0,
    };
    Ok((body, mime))
}

impl Body {
    /// Reads the next response chunk, or `None` at EOF.
    ///
    /// # Errors
    ///
    /// Returns [`Error::TooLarge`] if cumulative bytes exceed `most`, or
    /// [`Error::Failed`] if reading from the stream fails.
    pub async fn chunk(&mut self) -> Result<Option<Bytes>, Error> {
        let Some(chunk) = self.response.chunk().await.map_err(failed)? else {
            return Ok(None);
        };
        self.read = self.read.saturating_add(chunk.len() as u64);
        if self.read > self.most {
            return Err(Error::TooLarge);
        }
        Ok(Some(chunk))
    }

    /// Reads the remainder of the body and appends it to `head`.
    ///
    /// # Errors
    ///
    /// Same as [`Body::chunk`].
    pub async fn rest(mut self, mut head: Vec<u8>) -> Result<Vec<u8>, Error> {
        // Reserve based on server-reported length (already verified <= `most`).
        let length = self.response.content_length().unwrap_or(0);
        head.reserve(
            usize::try_from(length)
                .unwrap_or(0)
                .saturating_sub(head.len()),
        );
        while let Some(chunk) = self.chunk().await? {
            head.extend_from_slice(&chunk);
        }
        Ok(head)
    }
}

/// Converts a `reqwest::Error`, unwrapping any nested [`Error::NotPublic`]
/// injected by the custom DNS resolver or redirect policy.
fn failed(error: reqwest::Error) -> Error {
    let mut cause: Option<&(dyn StdError + 'static)> = Some(&error);
    while let Some(under) = cause {
        if let Some(Error::NotPublic(address)) = under.downcast_ref() {
            return Error::NotPublic(*address);
        }
        cause = under.source();
    }
    Error::Failed(crate::causes::chain(&error))
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};

    use axum::Router;
    use axum::response::Redirect;
    use axum::routing::get;
    use tokio::net::TcpListener;

    use super::*;
    use crate::scope::Scope;

    #[test]
    fn only_public_addresses_pass() {
        let private = [
            "127.0.0.1",
            "127.255.255.254",
            "0.0.0.0",
            "0.1.2.3",
            "10.0.0.1",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.1",
            "100.64.0.1",
            "100.127.255.255",
            "169.254.169.254",
            "224.0.0.251",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fd7a:115c:a1e0::1",
            "fe80::1",
            "ff02::1",
            "::ffff:127.0.0.1",
            "::ffff:100.64.0.1",
            "::10.0.0.1",
        ];
        for address in private {
            assert!(!is_public(address.parse().unwrap()), "{address}");
        }
        let public = [
            "1.1.1.1",
            "100.63.255.255",
            "100.128.0.1",
            "172.32.0.1",
            "198.18.0.1",
            "198.19.255.255",
            "2606:4700:4700::1111",
            "::ffff:1.1.1.1",
        ];
        for address in public {
            assert!(is_public(address.parse().unwrap()), "{address}");
        }
    }

    /// Binds a non-blocking loopback TCP listener without accepting connections.
    fn loopback() -> (std::net::TcpListener, u16) {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    /// Returns `true` if no client has connected to `listener`.
    fn untouched(listener: &std::net::TcpListener) -> bool {
        matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock)
    }

    #[tokio::test]
    async fn a_url_with_a_loopback_address_is_refused_unconnected() {
        let (listener, port) = loopback();
        let http = client().unwrap();
        let v4 = IpAddr::from(Ipv4Addr::LOCALHOST);
        let mapped = IpAddr::from(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        // Alternate URL encodings of the same loopback address.
        for (host, address) in [
            ("127.0.0.1", v4),
            ("2130706433", v4),
            ("0x7f.1", v4),
            ("[::ffff:127.0.0.1]", mapped),
        ] {
            let url = format!("http://{host}:{port}/file");
            let error = open(&http, &url, 1024).await.unwrap_err();
            assert_eq!(error, Error::NotPublic(address), "{host}");
            assert!(!error.is_retryable());
        }
        assert!(untouched(&listener));
    }

    #[tokio::test]
    async fn a_name_that_resolves_to_loopback_is_refused_unconnected() {
        let (listener, port) = loopback();
        let http = builder().no_proxy().build().unwrap();
        let url = format!("http://localhost:{port}/file");
        let error = open(&http, &url, 1024).await.unwrap_err();
        assert!(
            matches!(error, Error::NotPublic(address) if address.is_loopback()),
            "{error:?}"
        );
        assert!(untouched(&listener));
    }

    #[tokio::test]
    async fn a_redirect_to_a_loopback_address_is_refused() {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let server = listener.local_addr().unwrap();
        let port = server.port();
        let inside = format!("http://127.0.0.1:{port}/inside");
        let reached = Arc::new(AtomicBool::new(false));
        let reach = Arc::clone(&reached);
        let app = Router::new()
            .route(
                "/",
                get(move || async move { Redirect::temporary(&inside) }),
            )
            .route("/file", get(|| async { "a file" }))
            .route(
                "/inside",
                get(move || async move { reach.store(true, Ordering::SeqCst) }),
            );
        let mut scope = Scope::new();
        scope.spawn(move |_| async move {
            let _ = axum::serve(listener, app).await;
        });
        // Bypass DNS resolution via a static host override so the test can
        // reach the local server before testing the redirect refusal.
        let http = builder()
            .no_proxy()
            .resolve("outside.test", server)
            .build()
            .unwrap();
        let (body, _) = open(&http, &format!("http://outside.test:{port}/file"), 1024)
            .await
            .unwrap();
        assert_eq!(body.rest(Vec::new()).await.unwrap(), b"a file");

        let error = open(&http, &format!("http://outside.test:{port}/"), 1024)
            .await
            .unwrap_err();
        assert_eq!(error, Error::NotPublic(Ipv4Addr::LOCALHOST.into()));
        assert!(!reached.load(Ordering::SeqCst));
    }
}
