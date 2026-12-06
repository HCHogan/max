//! Downloading a medium: one GET, from a public address only, read up to
//! a limit.

use std::error::Error as StdError;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use axum::body::Bytes;
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::{Action, Attempt, Policy};
use reqwest::{Client, ClientBuilder, Response, Url, header};
use tokio::net::lookup_host;

/// What a download may take, from connecting to the last byte.
pub const TIMEOUT: Duration = Duration::from_secs(60);

/// The client downloads go through. It connects only to public addresses
/// ([`is_public`]): a URL in a message is a chat member's to choose (a
/// card's preview, an attachment's line in a forward's transcript), and
/// what is downloaded can be read back in the VM, which is itself kept
/// off every private address.
///
/// Each address a download connects to is checked, a redirect's as the
/// first URL's: what a name resolves to by the client's resolver
/// (`PublicOnly`), and an address written in a URL, which is never
/// resolved, by [`open`] for the first URL and by the redirect policy
/// (`hop`) for each one after.
///
/// A proxy the environment names is used as by any reqwest client, and
/// it looks a download's name up itself: behind one, only the addresses
/// written in URLs are checked.
///
/// # Errors
///
/// If the HTTP client can't be made.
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

/// Whether `address` is on the public internet, where a download may
/// connect. These aren't, each for what a chat member would reach there
/// through the host:
///
/// - loopback (`127.0.0.0/8`, `::1`) and "this network" with the
///   unspecified address (`0.0.0.0/8`, `::`): the host itself, max's own
///   service and whatever else listens there;
/// - private networks (`10.0.0.0/8`, `172.16.0.0/12`, `192.168.0.0/16`,
///   and IPv6's unique local `fc00::/7`): the host's LAN and the VMs'
///   taps;
/// - carrier-grade NAT's shared space (`100.64.0.0/10`): the host's
///   tailnet;
/// - link-local (`169.254.0.0/16`, `fe80::/10`): the host's neighbours on
///   a link, and a cloud's metadata service;
/// - broadcast and multicast (`255.255.255.255`, `224.0.0.0/4`,
///   `ff00::/8`): nobody's own address.
///
/// An IPv6 address that holds an IPv4 one, mapped (`::ffff:a.b.c.d`) or
/// compatible (`::a.b.c.d`), is judged as the one it holds.
///
/// `198.18.0.0/15`, set aside for benchmarks, is public here: a
/// transparent proxy's fake-IP DNS answers in it for public names.
#[must_use]
pub fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_v4(address),
        // `::1` and `::` hold 0.0.0.1 and 0.0.0.0, of "this network".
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

/// The address `url` is written with, if it has one in place of a name:
/// the client connects to it without asking its resolver.
fn written(url: &Url) -> Option<IpAddr> {
    let host = url.host_str()?;
    let host = host.trim_start_matches('[').trim_end_matches(']');
    host.parse().ok()
}

/// Why `url` is refused, if it is written with an address that isn't
/// public.
fn refused(url: &Url) -> Option<Error> {
    written(url)
        .filter(|address| !is_public(*address))
        .map(Error::NotPublic)
}

/// The client's resolver: the system's, as reqwest's own is, keeping of
/// what a name resolves to only the public addresses. A name with none is
/// refused.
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

/// The client's redirect policy: reqwest's own, up to 10 in a row, but
/// none to a URL written with an address that isn't public.
fn hop(attempt: Attempt<'_>) -> Action {
    match refused(attempt.url()) {
        Some(error) => attempt.error(error),
        None => Policy::default().redirect(attempt),
    }
}

/// A download's body, read as it comes, up to a limit.
#[derive(Debug)]
pub struct Body {
    response: Response,
    most: u64,
    read: u64,
}

/// Why a download failed.
#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum Error {
    /// More than the limit: only what QQ said about it is kept.
    #[error("too large")]
    TooLarge,
    /// The server's answer, such as 404 for an address that expired.
    #[error("HTTP {0}")]
    Status(u16),
    /// It leads, by its URL, a name's addresses or a redirect, to an
    /// address downloads don't go to: see [`is_public`].
    #[error("refused, {0} isn't a public address")]
    NotPublic(IpAddr),
    /// The connection failed or timed out.
    #[error("{0}")]
    Failed(String),
}

impl Error {
    /// A server error or a broken connection may go another way next
    /// time; an expired address, a file too large or an address that
    /// isn't public won't.
    #[must_use]
    pub fn is_retryable(&self) -> bool {
        match self {
            Self::TooLarge | Self::NotPublic(_) => false,
            Self::Status(status) => *status >= 500 || *status == 429,
            Self::Failed(_) => true,
        }
    }
}

/// Starts downloading `url` with [`client`]'s client, and says what the
/// server said it is. One the server says is over `most` bytes is
/// refused, and so is one that leads to an address that isn't public.
///
/// # Errors
///
/// [`Error::Status`] for an answer that isn't a success,
/// [`Error::TooLarge`] for one the server says is over `most`,
/// [`Error::NotPublic`] for one that leads to an address that isn't
/// public, and [`Error::Failed`] when it isn't a URL or the connection
/// fails.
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
    /// The next piece, None at the end. Past the limit, the download is
    /// too large.
    ///
    /// # Errors
    ///
    /// [`Error::TooLarge`] once more than the limit has come, and
    /// [`Error::Failed`] when the connection breaks.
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

    /// The whole body: `head`, what was read of it already, and the rest.
    ///
    /// # Errors
    ///
    /// As [`Body::chunk`].
    pub async fn rest(mut self, mut head: Vec<u8>) -> Result<Vec<u8>, Error> {
        // As long as the server says, which is within the limit.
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

/// What a failed request says: the refusal among its causes, where the
/// resolver or the redirect policy put it, or else all of them.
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

    /// A listener on a loopback port, which keeps what connects to it
    /// waiting, unaccepted.
    fn loopback() -> (std::net::TcpListener, u16) {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        (listener, port)
    }

    /// Whether nothing has connected to `listener`.
    fn untouched(listener: &std::net::TcpListener) -> bool {
        matches!(listener.accept(), Err(error) if error.kind() == ErrorKind::WouldBlock)
    }

    #[tokio::test]
    async fn a_url_with_a_loopback_address_is_refused_unconnected() {
        let (listener, port) = loopback();
        let http = client().unwrap();
        let v4 = IpAddr::from(Ipv4Addr::LOCALHOST);
        let mapped = IpAddr::from(Ipv4Addr::LOCALHOST.to_ipv6_mapped());
        // The same address, as a URL may spell it.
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
        // The one way to a server here that the client's checks let by:
        // a name it is told the address of, and doesn't resolve.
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
