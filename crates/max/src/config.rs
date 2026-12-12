//! The configuration file: one TOML file, parsed strictly
//! (`deny_unknown_fields`), with secrets and private ids in files of their
//! own that are read when max starts. See `docs/design/operations.md`.

use std::collections::BTreeMap;
use std::fmt;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::FixedOffset;
use color_eyre::eyre::{Result, WrapErr, bail, ensure, eyre};
use max_wire::{Platform, Protocol};
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// The chats' time zone, which `GET /info` gives the guests.
    #[serde(default = "china", deserialize_with = "offset")]
    pub utc_offset: FixedOffset,
    /// The bot's owners, one `platform:native_id` per line.
    pub owners_file: Option<PathBuf>,
    /// Who else may open a direct chat with the bot, in the same form.
    pub direct_file: Option<PathBuf>,
    #[serde(default)]
    pub log: Log,
    pub database: Database,
    pub media: Media,
    pub llm: Llm,
    /// Each platform's own table, which its adapter parses.
    #[serde(default)]
    pub platforms: BTreeMap<String, toml::Table>,
    pub vm: Option<Vm>,
    pub search: Option<Search>,
    pub github: Option<GitHub>,
    #[serde(default)]
    pub api: BTreeMap<String, Api>,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Log {
    /// A `tracing` filter, such as `info` or `max=debug,info`.
    #[serde(default = "info")]
    pub level: String,
}

impl Default for Log {
    fn default() -> Self {
        Self { level: info() }
    }
}

fn info() -> String {
    "info".into()
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    pub path: PathBuf,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Media {
    /// The content store's directory.
    pub dir: PathBuf,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Llm {
    /// The model a background agent calls when it names none.
    pub job: Option<Selection>,
    pub providers: BTreeMap<String, Provider>,
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    /// `provider/model`.
    pub model: String,
    pub effort: Option<String>,
}

#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    pub base_url: Url,
    pub protocol: Protocol,
    pub api_key_file: Option<PathBuf>,
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Retries a caller makes after an attempt that said nothing.
    #[serde(default = "retries")]
    pub retries: u32,
    /// How long `/llm` waits for the next chunk.
    #[serde(default = "stream_idle_timeout")]
    pub stream_idle_timeout_secs: u64,
    /// How long the provider keeps a prompt cache.
    #[serde(default = "idle_window")]
    pub idle_window_secs: u64,
    #[serde(default)]
    pub cache_breakpoints: bool,
    #[serde(default)]
    pub cache_ttl: CacheTtl,
    pub models: BTreeMap<String, Model>,
}

fn retries() -> u32 {
    2
}

fn stream_idle_timeout() -> u64 {
    120
}

fn idle_window() -> u64 {
    300
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub enum CacheTtl {
    #[default]
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    Hour,
}

#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    pub context_window: u32,
    pub max_output: Option<u32>,
    pub temperature: Option<f64>,
    pub top_p: Option<f64>,
    #[serde(default)]
    pub video: bool,
    /// What `/host usage` reckons a call cost by.
    pub price: Option<Price>,
}

/// USD per million tokens.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    /// Defaults to `input`.
    pub cached: Option<f64>,
    /// Defaults to `input`.
    pub written: Option<f64>,
    pub output: f64,
}

/// The VMs, as the NixOS module sets them up.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vm {
    /// The guest image's manifest (kernel, initrd, command line, version).
    pub guest: PathBuf,
    pub mkfs: PathBuf,
    pub systemctl: PathBuf,
    /// The host systemd's Varlink socket.
    #[serde(default = "systemd")]
    pub systemd: PathBuf,
    /// The template unit's prefix, such as `maxx-vm@`.
    pub unit: String,
    /// Where each running VM's image is rooted against Nix's GC.
    pub roots: Option<PathBuf>,
    /// The VMs' directories, one per sandbox, and `max.sock`.
    pub dir: PathBuf,
    /// One TAP slot for each VM that runs.
    pub slots: Vec<Slot>,
    pub dns: Vec<IpAddr>,
    #[serde(default = "cpus")]
    pub cpus: u32,
    #[serde(default = "memory")]
    pub memory_mib: u32,
    #[serde(default = "disk")]
    pub disk_gib: u32,
    /// The git author the guests commit as, from `[github]`.
    #[serde(skip)]
    pub author: Option<(String, String)>,
    /// Prepended to a sandbox id in a unit's name: `check-` under
    /// `vm-check`.
    #[serde(skip)]
    pub instances: String,
}

fn systemd() -> PathBuf {
    "/run/systemd/io.systemd.Manager".into()
}

fn cpus() -> u32 {
    2
}

fn memory() -> u32 {
    4096
}

fn disk() -> u32 {
    64
}

#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub tap: String,
    /// The guest's address with its prefix, such as `10.235.0.2/30`.
    pub address: String,
    pub gateway: IpAddr,
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Search {
    /// Whether the keyless search is tried.
    #[serde(default = "yes")]
    pub free: bool,
    /// Exa keys, one per line, taken in turn.
    pub api_key_file: Option<PathBuf>,
}

fn yes() -> bool {
    true
}

#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHub {
    pub login: String,
    pub user_id: u64,
}

/// An external API called with the host's key at `/api/{name}/...`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Api {
    pub base_url: Url,
    pub secret_file: PathBuf,
    /// Headers and query parameters sent with each call; `{secret}` in a
    /// value is the secret.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    #[serde(default)]
    pub query: BTreeMap<String, String>,
    /// The calls allowed, such as `POST /emails`; all when unset.
    pub allow: Option<Vec<Rule>>,
    pub per_hour: Option<u32>,
    /// What the API is, as `GET /info` lists it.
    pub about: String,
}

/// A URL as written in the file.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Url(pub reqwest::Url);

impl TryFrom<String> for Url {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let url: reqwest::Url = text
            .parse()
            .map_err(|error| format!("invalid URL {text:?}: {error}"))?;
        if !matches!(url.scheme(), "http" | "https") || url.host().is_none() {
            return Err(format!("{text:?} isn't an http(s) URL"));
        }
        Ok(Self(url))
    }
}

impl fmt::Display for Url {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.0.as_str().trim_end_matches('/'))
    }
}

/// A call an API allows: a method or `*`, and a path whose segments may be
/// `*` (one segment) or end in `**` (any below).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Rule {
    method: Option<String>,
    segments: Vec<String>,
}

impl TryFrom<String> for Rule {
    type Error = String;

    fn try_from(text: String) -> Result<Self, String> {
        let wrong = || format!("invalid allow rule {text:?} (expected e.g. `POST /emails`)");
        let (method, path) = text.split_once(' ').ok_or_else(wrong)?;
        let method = match method {
            "*" => None,
            _ if !method.is_empty() && method.bytes().all(|b| b.is_ascii_uppercase()) => {
                Some(method.to_owned())
            }
            _ => return Err(wrong()),
        };
        let segments: Vec<String> = path
            .strip_prefix('/')
            .ok_or_else(wrong)?
            .split('/')
            .map(str::to_owned)
            .collect();
        let deep = segments.iter().position(|segment| segment == "**");
        let odd = |segment: &String| segment == "." || segment == ".." || segment.contains(' ');
        if deep.is_some_and(|at| at + 1 != segments.len()) || segments.iter().any(odd) {
            return Err(wrong());
        }
        Ok(Self { method, segments })
    }
}

impl Rule {
    #[must_use]
    pub fn allows(&self, method: &str, path: &str) -> bool {
        if self.method.as_deref().is_some_and(|own| own != method) {
            return false;
        }
        let Some(path) = path.strip_prefix('/') else {
            return false;
        };
        let mut given = path.split('/');
        for segment in &self.segments {
            if segment == "**" {
                return true;
            }
            match given.next() {
                Some(part) if part == segment || (segment == "*" && !part.is_empty()) => {}
                _ => return false,
            }
        }
        given.next().is_none()
    }
}

fn china() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).expect("+08:00 is in range")
}

fn offset<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<FixedOffset, D::Error> {
    let text = String::deserialize(deserializer)?;
    FixedOffset::from_str(&text)
        .map_err(|_| serde::de::Error::custom(format!("invalid UTC offset {text:?}")))
}

impl Config {
    /// Reads and checks the file at `path`; secret files are read later.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read or isn't a valid
    /// configuration.
    pub fn load(path: &Path) -> Result<Self> {
        let text = std::fs::read_to_string(path)
            .wrap_err_with(|| format!("reading the configuration {}", path.display()))?;
        Self::parse(&text).wrap_err_with(|| format!("in {}", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        let mut config: Self = toml::from_str(text)?;
        if let Some(job) = &config.llm.job {
            let (provider, _) = config.llm.model(&job.model)?;
            ensure!(
                provider.protocol != Protocol::Messages,
                "llm.job: a background agent calls Chat or Responses"
            );
        }
        if let Some(vm) = &mut config.vm {
            ensure!(!vm.slots.is_empty(), "vm.slots is empty");
            // A multi-queue TAP wants a queue pair per vCPU, at least two.
            ensure!(vm.cpus >= 2, "vm.cpus must be at least 2");
            if let Some(github) = &config.github {
                let login = &github.login;
                // It goes on the guest's kernel command line.
                ensure!(
                    !login.is_empty()
                        && login
                            .bytes()
                            .all(|b| b.is_ascii_alphanumeric() || b == b'-'),
                    "invalid GitHub login {login:?}"
                );
                let email = format!("{}+{login}@users.noreply.github.com", github.user_id);
                vm.author = Some((login.clone(), email));
            }
        }
        if let Some(search) = &config.search {
            ensure!(
                search.free || search.api_key_file.is_some(),
                "search: free = true or an api_key_file"
            );
        }
        for (name, api) in &config.api {
            ensure!(
                !name.is_empty()
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-'),
                "invalid API name {name:?}"
            );
            ensure!(
                api.headers
                    .values()
                    .chain(api.query.values())
                    .any(|value| value.contains("{secret}")),
                "api.{name}: no header or query parameter has {{secret}}"
            );
            ensure!(api.per_hour != Some(0), "api.{name}: per_hour is 0");
        }
        Ok(config)
    }

    /// The bot's owners.
    ///
    /// # Errors
    ///
    /// Returns an error if the file can't be read or has a malformed line.
    pub fn owners(&self) -> Result<Vec<(Platform, String)>> {
        listed(self.owners_file.as_deref())
    }

    /// The accounts besides the owners that may chat with the bot directly.
    ///
    /// # Errors
    ///
    /// As [`Config::owners`].
    pub fn direct(&self) -> Result<Vec<(Platform, String)>> {
        listed(self.direct_file.as_deref())
    }
}

impl Llm {
    /// The provider and model `name`, `provider/model`, names.
    ///
    /// # Errors
    ///
    /// Returns an error if either isn't configured.
    pub fn model(&self, name: &str) -> Result<(&Provider, &Model)> {
        let (provider, model) = name
            .split_once('/')
            .ok_or_else(|| eyre!("invalid model {name:?} (expected provider/model)"))?;
        let configured =
            (self.providers.get(provider)).ok_or_else(|| eyre!("unknown provider {provider:?}"))?;
        let settings = (configured.models.get(model))
            .ok_or_else(|| eyre!("unknown model {model:?} of {provider:?}"))?;
        Ok((configured, settings))
    }
}

/// Reads a secret from `path`, without its line ending.
///
/// # Errors
///
/// Returns an error if the file can't be read or is empty.
pub fn secret(path: &Path) -> Result<String> {
    let text = std::fs::read_to_string(path)
        .wrap_err_with(|| format!("reading the secret {}", path.display()))?;
    let value = text.trim_end_matches(['\r', '\n']);
    ensure!(!value.is_empty(), "the secret {} is empty", path.display());
    Ok(value.to_owned())
}

/// The lines of `path` that aren't blank or `#` comments, trimmed.
///
/// # Errors
///
/// Returns an error if the file can't be read.
pub fn lines(path: &Path) -> Result<Vec<String>> {
    let text =
        std::fs::read_to_string(path).wrap_err_with(|| format!("reading {}", path.display()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect())
}

fn listed(path: Option<&Path>) -> Result<Vec<(Platform, String)>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    lines(path)?
        .into_iter()
        .map(|line| {
            let Some((platform, id)) = line.split_once(':') else {
                bail!("{}: {line:?} isn't platform:id", path.display());
            };
            let platform = match platform.trim() {
                "qq" => Platform::Qq,
                "discord" => Platform::Discord,
                other => bail!("{}: unknown platform {other:?}", path.display()),
            };
            Ok((platform, id.trim().to_owned()))
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn rules_match_methods_and_paths() {
        let rule = |text: &str| Rule::try_from(text.to_owned()).unwrap();
        let send = rule("POST /emails");
        assert!(send.allows("POST", "/emails"));
        assert!(!send.allows("GET", "/emails"));
        assert!(!send.allows("POST", "/emails/batch"));
        let one = rule("GET /emails/*");
        assert!(one.allows("GET", "/emails/re_123"));
        assert!(!one.allows("GET", "/emails/"));
        assert!(!one.allows("GET", "/emails/re_123/attachments"));
        let below = rule("* /domains/**");
        assert!(below.allows("DELETE", "/domains"));
        assert!(below.allows("GET", "/domains/d_1/verify"));
        assert!(!below.allows("GET", "/domainsx"));
    }
}
