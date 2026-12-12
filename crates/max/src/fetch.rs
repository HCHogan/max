//! Fetching a chat's files before their event is recorded: one GET, to
//! public addresses only, within a size cap and a time budget, into the
//! content store.
//!
//! Chat members can put any URL in a message (a card's preview, a
//! forwarded file), and what is fetched is readable in the guests, which
//! are otherwise kept off private networks: the URL, each DNS answer and
//! each redirect must be a public address ([`is_public`]).

use std::error::Error as StdError;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use max_wire::{MediaKind, Unfetched};
use reqwest::dns::{Addrs, Name, Resolve, Resolving};
use reqwest::redirect::{Action, Attempt, Policy};
use reqwest::{Client, ClientBuilder, Url, header};
use tokio::net::lookup_host;
use tokio::time::{Instant, sleep, timeout_at};

use crate::store::Store;

/// The largest file kept.
pub const LARGEST: u64 = 64 << 20;
/// How long a picture may take, both tries.
const PICTURE: Duration = Duration::from_secs(10);
/// How long any other file may take, both tries.
const FILE: Duration = Duration::from_secs(20);
/// The wait before the one retry of a transient failure.
const AGAIN: Duration = Duration::from_millis(500);

/// The client for chat files.
///
/// # Panics
///
/// Panics if the client can't be built, which a fixed configuration can't
/// make happen.
#[must_use]
pub fn client() -> Client {
    builder().build().expect("the fetching client builds")
}

/// The client's settings, to which a test adds its own names.
pub fn builder() -> ClientBuilder {
    Client::builder()
        .connect_timeout(Duration::from_secs(5))
        .dns_resolver(PublicOnly)
        .redirect(Policy::custom(hop))
}

/// A file fetched into the store.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Fetched {
    pub sha256: String,
    pub size: u64,
    pub mime: Option<String>,
}

/// Fetches `url` into `store` within the budget of a file of `kind`,
/// trying once more after a transient failure while the budget lasts.
///
/// # Errors
///
/// Returns why the file wasn't kept.
pub async fn fetch(
    http: &Client,
    store: &Store,
    url: &str,
    kind: MediaKind,
) -> Result<Fetched, Unfetched> {
    let budget = match kind {
        MediaKind::Image | MediaKind::Sticker => PICTURE,
        MediaKind::Video | MediaKind::Audio | MediaKind::File => FILE,
    };
    let deadline = Instant::now() + budget;
    let mut tried = false;
    loop {
        let error = match timeout_at(deadline, once(http, store, url)).await {
            Ok(Ok(fetched)) => return Ok(fetched),
            Ok(Err(error)) => error,
            Err(_) => return Err(Unfetched::Timeout),
        };
        let retryable = match &error {
            Error::TooBig | Error::NotPublic(_) | Error::Store(_) => false,
            Error::Status(status) => *status >= 500 || *status == 429,
            Error::Failed(_) => true,
        };
        if tried || !retryable || Instant::now() + AGAIN >= deadline {
            tracing::debug!(%error, "a chat's file wasn't fetched");
            return Err(match error {
                Error::TooBig => Unfetched::TooBig,
                _ => Unfetched::DownloadFailed,
            });
        }
        tried = true;
        sleep(AGAIN).await;
    }
}

#[derive(Debug, thiserror::Error)]
enum Error {
    #[error("too big")]
    TooBig,
    #[error("HTTP {0}")]
    Status(u16),
    #[error("{0} isn't a public address")]
    NotPublic(IpAddr),
    #[error("{0}")]
    Failed(String),
    #[error("storing it: {0}")]
    Store(std::io::Error),
}

async fn once(http: &Client, store: &Store, url: &str) -> Result<Fetched, Error> {
    let url = Url::parse(url).map_err(|error| Error::Failed(error.to_string()))?;
    if let Some(address) = refused(&url) {
        return Err(Error::NotPublic(address));
    }
    let mut response = http.get(url).send().await.map_err(failed)?;
    let status = response.status();
    if !status.is_success() {
        return Err(Error::Status(status.as_u16()));
    }
    if response
        .content_length()
        .is_some_and(|length| length > LARGEST)
    {
        return Err(Error::TooBig);
    }
    let mime = response
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.split(';').next())
        .map(|mime| mime.trim().to_ascii_lowercase())
        .filter(|mime| !mime.is_empty());
    let mut partial = store.partial().await.map_err(Error::Store)?;
    while let Some(chunk) = response.chunk().await.map_err(failed)? {
        if partial.size() + chunk.len() as u64 > LARGEST {
            return Err(Error::TooBig);
        }
        partial.write(&chunk).await.map_err(Error::Store)?;
    }
    let (sha256, size) = partial.finish().await.map_err(Error::Store)?;
    Ok(Fetched { sha256, size, mime })
}

/// Whether `address` is publicly routable: not loopback, unspecified,
/// private (the host's LAN and the VMs' TAPs), CGNAT (the tailnet),
/// link-local (cloud metadata), broadcast or multicast. An IPv6 address
/// holding an IPv4 one is judged by that. `198.18.0.0/15` passes: proxies
/// answer DNS with fake addresses there.
#[must_use]
pub fn is_public(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_public_v4(address),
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
    let shared = first == 100 && second & 0b1100_0000 == 64;
    !(first == 0
        || shared
        || address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || address.is_broadcast()
        || address.is_multicast())
}

/// The non-public address `url` names literally, which no DNS answer
/// passes through.
fn refused(url: &Url) -> Option<IpAddr> {
    let host = url.host_str()?;
    let address: IpAddr = host
        .trim_start_matches('[')
        .trim_end_matches(']')
        .parse()
        .ok()?;
    (!is_public(address)).then_some(address)
}

/// The system's resolver, keeping only public answers.
struct PublicOnly;

impl Resolve for PublicOnly {
    fn resolve(&self, name: Name) -> Resolving {
        Box::pin(async move {
            let found: Vec<SocketAddr> = lookup_host((name.as_str(), 0)).await?.collect();
            let public: Vec<SocketAddr> = (found.iter().copied())
                .filter(|address| is_public(address.ip()))
                .collect();
            match found.first() {
                Some(first) if public.is_empty() => Err(Error::NotPublic(first.ip()).into()),
                _ => Ok(Box::new(public.into_iter()) as Addrs),
            }
        })
    }
}

fn hop(attempt: Attempt<'_>) -> Action {
    match refused(attempt.url()) {
        Some(address) => attempt.error(Error::NotPublic(address)),
        None => Policy::default().redirect(attempt),
    }
}

/// A transport error, or the refusal the resolver or a redirect put in it.
fn failed(error: reqwest::Error) -> Error {
    let mut cause: Option<&(dyn StdError + 'static)> = Some(&error);
    while let Some(under) = cause {
        if let Some(Error::NotPublic(address)) = under.downcast_ref() {
            return Error::NotPublic(*address);
        }
        cause = under.source();
    }
    Error::Failed(error.without_url().to_string())
}

#[cfg(test)]
mod tests {
    use std::io::ErrorKind;

    use super::*;

    #[test]
    fn only_public_addresses_pass() {
        let private = [
            "127.0.0.1",
            "0.0.0.0",
            "10.0.0.1",
            "172.16.0.1",
            "192.168.1.1",
            "100.64.0.1",
            "169.254.169.254",
            "224.0.0.251",
            "255.255.255.255",
            "::1",
            "::",
            "fc00::1",
            "fe80::1",
            "::ffff:127.0.0.1",
            "::10.0.0.1",
        ];
        for address in private {
            assert!(!is_public(address.parse().unwrap()), "{address}");
        }
        for address in ["1.1.1.1", "100.128.0.1", "198.18.0.1", "2606:4700::1111"] {
            assert!(is_public(address.parse().unwrap()), "{address}");
        }
    }

    #[tokio::test]
    async fn loopback_is_refused_before_connecting() {
        let listener = std::net::TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).unwrap();
        listener.set_nonblocking(true).unwrap();
        let port = listener.local_addr().unwrap().port();
        let dir = std::env::temp_dir().join(format!("max-fetch-{:016x}", rand::random::<u64>()));
        let store = Store::open(&dir).await.unwrap();
        let http = builder().no_proxy().build().unwrap();
        for host in ["127.0.0.1", "2130706433", "[::ffff:127.0.0.1]", "localhost"] {
            let url = format!("http://{host}:{port}/file");
            let fetched = fetch(&http, &store, &url, MediaKind::File).await;
            assert_eq!(fetched, Err(Unfetched::DownloadFailed), "{host}");
        }
        let untouched = matches!(listener.accept(), Err(e) if e.kind() == ErrorKind::WouldBlock);
        assert!(untouched);
        let _ = std::fs::remove_dir_all(dir);
    }
}
