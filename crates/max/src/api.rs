//! Host-authenticated HTTP API proxy (`/api/{name}/...`) for VMs.
//!
//! Guest requests arrive without credentials; Max validates method/path allow
//! rules and in-memory global hourly rate limits, injects host-held secrets
//! into headers or query parameters, and streams responses back (without
//! following redirects, so secrets cannot leak to third-party origins). See
//! `docs/design/tools.md`.

use std::collections::{BTreeMap, VecDeque};
use std::fmt;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, State};
use axum::http::header::{self, HeaderName, HeaderValue};
use axum::http::{HeaderMap, Method, StatusCode, Uri};
use axum::response::Response;
use axum::routing::any;
use color_eyre::eyre::{Result, WrapErr};
use reqwest::Url;
use reqwest::redirect::Policy;
use tokio::time::timeout;
use tracing::info;

use crate::config::{self, Rule};
use crate::http::Calling;
use crate::llm::{CONNECT, LARGEST, chunks, refuse};
use max_wire::Api as Listed;

/// The window `per_hour` counts calls in.
const HOUR: Duration = Duration::from_secs(3600);

/// Idle timeout for response headers and between body chunks (no total timeout).
const IDLE: Duration = Duration::from_secs(60);

/// Hop-by-hop, `Expect` (handled by our HTTP server), `Accept-Encoding`, and
/// caller credential headers stripped before forwarding upstream.
const DROPPED: [HeaderName; 11] = [
    header::HOST,
    header::AUTHORIZATION,
    header::PROXY_AUTHORIZATION,
    header::CONNECTION,
    header::TE,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::UPGRADE,
    header::CONTENT_LENGTH,
    header::EXPECT,
    header::ACCEPT_ENCODING,
];
/// Headers by which some servers take another method than the request's:
/// with one, a call that an API's rules allow would be one they don't.
const OVERRIDES: [&str; 3] = [
    "x-http-method-override",
    "x-http-method",
    "x-method-override",
];
/// Hop-by-hop response headers stripped before returning to the VM.
const UNANSWERED: [HeaderName; 4] = [
    header::CONNECTION,
    header::TRAILER,
    header::TRANSFER_ENCODING,
    header::CONTENT_LENGTH,
];

/// Loaded host-keyed API configurations, and what a conversation's programs
/// are told of them (`Ledger.Info`).
#[derive(Default)]
pub struct Apis {
    table: BTreeMap<String, Api>,
    /// The APIs as a program of a conversation is told of them.
    listed: Vec<Listed>,
}

/// Formats `Apis` by API names only so secrets are never printed.
impl fmt::Debug for Apis {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_set().entries(self.table.keys()).finish()
    }
}

struct Api {
    base: Url,
    /// Raw and query-encoded forms of the secret, redacted if echoed in response headers.
    secret: [String; 2],
    headers: HeaderMap,
    query: Vec<(String, String)>,
    allow: Option<Vec<Rule>>,
    per_hour: Option<u32>,
    /// Timestamps of requests sent in the current rolling 1-hour window.
    sent: Mutex<VecDeque<Instant>>,
}

impl Apis {
    /// Loads all configured APIs and reads their secret files.
    ///
    /// # Errors
    ///
    /// Returns an error if a secret file cannot be read or produces an invalid
    /// HTTP header value.
    pub fn load(configured: &BTreeMap<String, config::Api>) -> Result<Self> {
        let mut table = BTreeMap::new();
        for (name, api) in configured {
            let loaded = Api::load(api).wrap_err_with(|| format!("in api.{name}"))?;
            table.insert(name.clone(), loaded);
        }
        Ok(Self {
            table,
            listed: listed(configured),
        })
    }

    /// The configured APIs, without their secrets: what `Ledger.Info` lists.
    #[must_use]
    pub fn listed(&self) -> &[Listed] {
        &self.listed
    }
}

/// The configured APIs as a program is told of them: where each leads,
/// what it is for, and what the host lets through.
fn listed(configured: &BTreeMap<String, config::Api>) -> Vec<Listed> {
    let listed = |(name, api): (&String, &config::Api)| Listed {
        name: name.clone(),
        about: api.about.trim().to_owned(),
    };
    configured.iter().map(listed).collect()
}

impl Api {
    fn load(api: &config::Api) -> Result<Self> {
        let secret = config::secret(&api.secret_file)?;
        let mut headers = HeaderMap::new();
        for (name, value) in &api.headers {
            let mut value = HeaderValue::from_str(&value.replace("{secret}", &secret))
                .wrap_err("the secret doesn't go in a header")?;
            value.set_sensitive(true);
            headers.insert(HeaderName::from_bytes(name.as_bytes())?, value);
        }
        let query = api
            .query
            .iter()
            .map(|(name, value)| (name.clone(), value.replace("{secret}", &secret)))
            .collect();
        // Capture the exact form-urlencoded representation `url` emits for query params.
        let mut asked = api.base_url.0.clone();
        asked.query_pairs_mut().clear().append_pair("", &secret);
        let in_query = asked.query().unwrap_or_default()[1..].to_owned();
        Ok(Self {
            base: api.base_url.0.clone(),
            secret: [secret, in_query],
            headers,
            query,
            allow: api.allow.clone(),
            per_hour: api.per_hour,
            sent: Mutex::default(),
        })
    }

    /// Resolves `path` and `query` under `self.base`, returning `(upstream_url,
    /// normalized_subpath)` with configured query secrets appended. Returns
    /// `None` if `path` contains encoded path separators/dots (`%2f`, `%5c`,
    /// `%2e`) or escapes `self.base`'s origin or path prefix.
    fn url(&self, path: &str, query: Option<&str>) -> Option<(Url, String)> {
        let lower = path.to_ascii_lowercase();
        if ["%2f", "%5c", "%2e"]
            .iter()
            .any(|code| lower.contains(code))
        {
            return None;
        }
        let mut text = self.base.as_str().trim_end_matches('/').to_owned();
        text.push_str(path);
        if let Some(query) = query {
            text.push('?');
            text.push_str(query);
        }
        let mut url = Url::parse(&text).ok()?;
        if url.origin() != self.base.origin() {
            return None;
        }
        let below = match url
            .path()
            .strip_prefix(self.base.path().trim_end_matches('/'))?
        {
            "" => "/".to_owned(),
            below if below.starts_with('/') => below.to_owned(),
            _ => return None,
        };
        if !self.query.is_empty() {
            let kept: Vec<(String, String)> = url
                .query_pairs()
                .filter(|(name, _)| self.query.iter().all(|(own, _)| own != name))
                .map(|(name, value)| (name.into_owned(), value.into_owned()))
                .collect();
            url.query_pairs_mut()
                .clear()
                .extend_pairs(kept)
                .extend_pairs(&self.query);
        }
        Some((url, below))
    }

    /// Returns whether a response header leaks the raw or URL-encoded secret
    /// (for example, a redirect `Location` echoing query credentials).
    fn tells(&self, value: &HeaderValue) -> bool {
        let value = value.as_bytes();
        self.secret.iter().any(|secret| {
            !secret.is_empty()
                && value
                    .windows(secret.len())
                    .any(|window| window == secret.as_bytes())
        })
    }

    fn allows(&self, method: &Method, below: &str) -> bool {
        self.allow
            .as_ref()
            .is_none_or(|allow| allow.iter().any(|rule| rule.allows(method.as_str(), below)))
    }

    /// Consumes one slot in the global in-memory rolling hourly quota at `now`;
    /// returns `false` if the limit is exhausted. Resets on process restart.
    fn take(&self, now: Instant) -> bool {
        let Some(per_hour) = self.per_hour else {
            return true;
        };
        let mut sent = self.sent.lock().unwrap_or_else(PoisonError::into_inner);
        while sent
            .front()
            .is_some_and(|&at| now.duration_since(at) >= HOUR)
        {
            sent.pop_front();
        }
        if sent.len() >= per_hour as usize {
            return false;
        }
        sent.push_back(now);
        true
    }
}

#[derive(Clone)]
struct Forward {
    apis: Arc<Apis>,
    client: reqwest::Client,
}

/// Builds the `/api/{*rest}` proxy router for VMs.
///
/// # Panics
///
/// Panics if constructing the `reqwest::Client` fails.
pub fn router(apis: Arc<Apis>) -> Router {
    // Do not follow redirects on the host, or injected auth headers could be
    // sent to an untrusted redirect target.
    let client = reqwest::Client::builder()
        .connect_timeout(CONNECT)
        .redirect(Policy::none())
        .build()
        .expect("a client with a connect timeout builds");
    let forward = Forward { apis, client };
    Router::new()
        .route("/api/{*rest}", any(call))
        .layer(DefaultBodyLimit::max(LARGEST))
        .with_state(forward)
}

async fn call(
    State(forward): State<Forward>,
    Calling(sandbox): Calling,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    let rest = uri.path().strip_prefix("/api/").unwrap_or_default();
    let (name, path) = rest.find('/').map_or((rest, ""), |at| rest.split_at(at));
    let Some(api) = forward.apis.table.get(name) else {
        let names: Vec<&str> = forward.apis.table.keys().map(String::as_str).collect();
        let message = if names.is_empty() {
            "the host has no keyed APIs configured".to_owned()
        } else {
            format!(
                "there is no API named {name}; there are: {}",
                names.join(", ")
            )
        };
        return refuse(StatusCode::NOT_FOUND, &message);
    };
    let Some((url, below)) = api.url(path, uri.query()) else {
        return refuse(StatusCode::BAD_REQUEST, &format!("{name} has no such path"));
    };
    // A TRACE is answered with the request as its server got it, the key
    // too, and a CONNECT is a tunnel: neither is a call of an API.
    if method == Method::TRACE || method == Method::CONNECT {
        return refuse(
            StatusCode::METHOD_NOT_ALLOWED,
            &format!("{method} isn't forwarded"),
        );
    }
    if !api.allows(&method, &below) {
        info!(sandbox, api = name, %method, path = %below, "refused an API call");
        return refuse(
            StatusCode::FORBIDDEN,
            &format!("{name} doesn't allow {method} {below}"),
        );
    }
    if !api.take(Instant::now()) {
        info!(sandbox, api = name, %method, path = %below, "an API's calls ran out for the hour");
        let per_hour = api.per_hour.unwrap_or_default();
        return refuse(
            StatusCode::TOO_MANY_REQUESTS,
            &format!("{name}'s {per_hour} calls for this hour are used up"),
        );
    }
    let mut sent = headers;
    for dropped in &DROPPED {
        sent.remove(dropped);
    }
    for dropped in OVERRIDES {
        sent.remove(dropped);
    }
    for (field, value) in &api.headers {
        sent.insert(field, value.clone());
    }
    let mut sending = forward.client.request(method.clone(), url).headers(sent);
    if !body.is_empty() {
        sending = sending.body(body);
    }
    let answer = match timeout(IDLE, sending.send()).await {
        Ok(Ok(answer)) => answer,
        // Strip the URL before formatting so query secrets are never logged or returned.
        Ok(Err(error)) => {
            let error = error.without_url().to_string();
            info!(sandbox, api = name, %method, path = %below, error, "an API call failed");
            return refuse(
                StatusCode::BAD_GATEWAY,
                &format!("can't reach {name}: {error}"),
            );
        }
        Err(_) => {
            let quiet = format!("{name} said nothing for {} seconds", IDLE.as_secs());
            return refuse(StatusCode::GATEWAY_TIMEOUT, &quiet);
        }
    };
    let status = answer.status();
    info!(sandbox, api = name, %method, path = %below, status = status.as_u16(), "called an API for the VM");
    let mut response = Response::builder().status(status);
    for (field, value) in answer.headers() {
        if api.tells(value) {
            info!(sandbox, api = name, header = %field, "an API's answer had the key in a header, which isn't passed on");
        } else if !UNANSWERED.contains(field) {
            response = response.header(field, value);
        }
    }
    response
        .body(Body::from_stream(chunks(answer, IDLE, None)))
        .unwrap_or_else(|_| {
            refuse(
                StatusCode::BAD_GATEWAY,
                &format!("{name}'s answer couldn't be passed on"),
            )
        })
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn secret_file() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("max-api-{:016x}", rand::random::<u64>()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("mail-api-key");
        std::fs::write(&file, "s3cret\n").unwrap();
        file
    }

    fn mail(base_url: &str) -> config::Api {
        let rule = |text: &str| Rule::try_from(text.to_owned()).unwrap();
        config::Api {
            base_url: base_url.to_owned().try_into().unwrap(),
            secret_file: secret_file(),
            headers: BTreeMap::from([("Authorization".into(), "Bearer {secret}".into())]),
            query: BTreeMap::new(),
            allow: Some(vec![
                rule("POST /emails"),
                rule("GET /emails/*"),
                rule("GET /moved"),
            ]),
            per_hour: Some(3),
            about: "发邮件。".into(),
        }
    }

    #[test]
    fn a_call_stays_below_the_base() {
        let mut api = mail("https://mail.example/v1/");
        api.query = BTreeMap::from([("key".into(), "{secret}".into())]);
        let api = Api::load(&api).unwrap();
        let url = |path: &str, query: Option<&str>| {
            api.url(path, query)
                .map(|(url, below)| (url.to_string(), below))
        };
        assert_eq!(
            url("/emails", Some("key=mine&page=2")),
            Some((
                "https://mail.example/v1/emails?page=2&key=s3cret".into(),
                "/emails".into()
            ))
        );
        assert_eq!(
            url("", None),
            Some(("https://mail.example/v1?key=s3cret".into(), "/".into()))
        );
        for away in [
            "/../emails",
            "/%2e%2E/emails",
            "/emails%2Fbatch",
            "/a%5C..%5Cb",
            "/emails/../../v2",
        ] {
            assert_eq!(url(away, None), None, "{away}");
        }
        // Normalized path remains under the base URL.
        assert_eq!(
            url("/domains/../emails", None).map(|(_, below)| below),
            Some("/emails".into())
        );
    }

    /// Verifies that response headers containing the raw or query-encoded secret
    /// (e.g. a redirect `Location` echoing query params) are detected and stripped.
    #[test]
    fn an_answer_s_header_with_the_key_isn_t_passed_on() {
        let mut api = mail("https://mail.example/v1/");
        std::fs::write(&api.secret_file, "s3cret/+\n").unwrap();
        api.query = BTreeMap::from([("key".into(), "{secret}".into())]);
        let api = Api::load(&api).unwrap();
        let header = |value: &str| HeaderValue::from_str(value).unwrap();
        let (asked, _) = api.url("/emails", None).unwrap();
        assert!(asked.as_str().ends_with("?key=s3cret%2F%2B"), "{asked}");
        assert!(api.tells(&header(&format!("{asked}/"))));
        assert!(api.tells(&header("https://elsewhere.example/?next=s3cret/+")));
        assert!(!api.tells(&header("https://mail.example/v1/emails/")));
        assert!(!api.tells(&header("application/json")));
    }
}
