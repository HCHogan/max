//! Configuration file schema and validation.
//!
//! All settings are loaded from a single TOML file with strict parsing
//! (`deny_unknown_fields`); defaults live here, optional features are optional
//! sections, and secrets or private identifiers are stored in separate files
//! read at startup. See `docs/design/operations.md`.

use std::collections::BTreeMap;
use std::fmt;
use std::fs;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use chrono::FixedOffset;
use color_eyre::eyre::{Result, WrapErr, bail, ensure, eyre};
use max_core::item::Protocol;
use max_core::limits::{self, Setting};
use max_core::message::Platform;
use serde::Deserialize;
use tracing::level_filters::LevelFilter;

/// Top-level TOML configuration.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    /// Time zone offset for timestamps shown to the model (e.g., `+08:00`).
    #[serde(default = "china", deserialize_with = "offset")]
    pub utc_offset: FixedOffset,
    /// Path to a file listing bot owners, one `platform:native_id` per line
    /// (e.g., `qq:<user_openid>`).
    pub owners_file: Option<PathBuf>,
    /// Path to a file listing the accounts that may open a direct chat with
    /// Max, in `owners_file`'s form. Owners always may, and a direct chat
    /// that exists goes on; anyone else's first message is dropped.
    pub direct_file: Option<PathBuf>,
    #[serde(default)]
    pub log: Log,
    pub database: Database,
    /// LLM providers, models, and role selections.
    pub llm: Llm,
    /// Per-platform configuration tables keyed by platform name, parsed by each
    /// adapter in `max-cli`.
    #[serde(default)]
    pub platforms: BTreeMap<String, toml::Table>,
    /// MicroVM configuration; when `None`, tools report that VMs are disabled.
    pub vm: Option<Vm>,
    /// Media storage configuration; when `None`, media are not downloaded and
    /// the model sees only platform metadata.
    pub media: Option<Media>,
    /// Web search configuration; when `None`, `web_search` reports search is unavailable.
    pub search: Option<Search>,
    /// GitHub account used as git commit author in guest VMs; when `None`, no
    /// author is configured.
    pub github: Option<GitHub>,
    /// Host-proxied HTTP APIs accessible to VMs under `/api/<name>/...`, keyed
    /// by API name.
    #[serde(default)]
    pub api: BTreeMap<String, Api>,
    /// Default values for per-conversation configurable limits.
    #[serde(default)]
    pub limits: Limits,
}

/// Default values for per-conversation configurable limits (see [`Setting`]).
/// The idle window default comes from each provider's `idle_window_secs`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Limits {
    /// Default for [`Setting::CallTimeSecs`] when not overridden per conversation.
    pub call_time_secs: u64,
}

impl Default for Limits {
    fn default() -> Self {
        Self {
            call_time_secs: limits::CALL_TIME.as_secs(),
        }
    }
}

impl Limits {
    /// Returns the global default for `setting`, or `None` for
    /// [`Setting::IdleWindowSecs`] (which is determined by the active model's
    /// provider).
    #[must_use]
    pub fn default_of(&self, setting: Setting) -> Option<u64> {
        match setting {
            Setting::IdleWindowSecs => None,
            Setting::CallTimeSecs => Some(self.call_time_secs),
        }
    }

    fn check(&self) -> Result<()> {
        for setting in Setting::ALL {
            let (Some(value), range) = (self.default_of(setting), setting.range()) else {
                continue;
            };
            ensure!(
                range.contains(&value),
                "{} must be in {}..={}, got {value}",
                setting.as_str(),
                range.start(),
                range.end()
            );
        }
        Ok(())
    }
}

/// Exa web search configuration. See `docs/design/tools.md`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Search {
    /// Whether to try Exa's keyless MCP endpoint first (defaults to `true`).
    #[serde(default = "yes")]
    pub free: bool,
    /// Path to a file of Exa API keys (one per line, ignoring blank lines and
    /// `#` comments), tried in order after the keyless endpoint.
    pub api_key_file: Option<PathBuf>,
}

fn yes() -> bool {
    true
}

impl Search {
    /// Reads API keys from `api_key_file` in file order, or returns an empty
    /// vector if no file is configured.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read or contains no keys.
    pub fn api_keys(&self) -> Result<Vec<String>> {
        let Some(file) = &self.api_key_file else {
            return Ok(Vec::new());
        };
        let keys = lines(file)?;
        ensure!(!keys.is_empty(), "no API keys found in {}", file.display());
        Ok(keys)
    }

    fn check(&self) -> Result<()> {
        ensure!(
            self.free || self.api_key_file.is_some(),
            "search requires either free = true or api_key_file"
        );
        Ok(())
    }
}

/// GitHub commit author identity for guest VMs (the API token is configured
/// separately under `[api.github]`). See `docs/design/vm-and-jobs.md`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct GitHub {
    pub login: String,
    /// GitHub numeric user ID used to construct the noreply commit email.
    pub user_id: u64,
}

impl GitHub {
    /// Constructs the git commit [`Author`] using GitHub's noreply email format.
    fn author(&self) -> Author {
        Author {
            name: self.login.clone(),
            email: format!("{}+{}@users.noreply.github.com", self.user_id, self.login),
        }
    }

    fn check(&self) -> Result<()> {
        // Passed on the guest kernel command line, which splits on whitespace.
        ensure!(
            !self.login.is_empty()
                && self
                    .login
                    .bytes()
                    .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-'),
            "invalid GitHub login {:?}",
            self.login
        );
        Ok(())
    }
}

/// Host-proxied HTTP API callable from VMs at `/api/<name>/...`. The host
/// injects the secret before forwarding to `base_url`. See `docs/design/tools.md`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Api {
    /// Upstream base URL; the path suffix after `/api/<name>` is appended to it.
    pub base_url: BaseUrl,
    pub secret_file: PathBuf,
    /// Headers added to every proxied request; `{secret}` is replaced with the
    /// secret value (e.g., `Authorization = "Bearer {secret}"`).
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Query parameters added to every proxied request, also supporting `{secret}`.
    #[serde(default)]
    pub query: BTreeMap<String, String>,
    /// Allowlist of permitted requests (e.g., `POST /emails`); `None` allows all.
    pub allow: Option<Vec<Rule>>,
    /// Global hourly rate limit shared across all conversation VMs.
    pub per_hour: Option<u32>,
    /// Human-readable description shown to the model (purpose and documentation URL).
    pub about: String,
}

impl Api {
    /// Reads the API secret from `secret_file`.
    ///
    /// # Errors
    ///
    /// Returns an error if the secret file cannot be read or is empty.
    pub fn secret(&self) -> Result<String> {
        secret(&self.secret_file)
    }

    fn check(&self) -> Result<()> {
        let url = self.base_url.url();
        ensure!(
            matches!(url.scheme(), "https" | "http")
                && url.host().is_some()
                && url.query().is_none()
                && url.fragment().is_none(),
            "invalid API base_url {:?}",
            self.base_url.as_str()
        );
        ensure!(
            self.headers
                .values()
                .chain(self.query.values())
                .any(|value| value.contains("{secret}")),
            "no header or query parameter contains {{secret}}"
        );
        for (name, value) in &self.headers {
            reqwest::header::HeaderName::from_bytes(name.as_bytes())
                .wrap_err_with(|| format!("invalid header name {name:?}"))?;
            reqwest::header::HeaderValue::from_str(&value.replace("{secret}", "secret"))
                .wrap_err_with(|| format!("invalid header value {value:?}"))?;
        }
        ensure!(self.per_hour != Some(0), "per_hour must be greater than 0");
        ensure!(!self.about.trim().is_empty(), "about must not be empty");
        Ok(())
    }
}

/// Allowlist rule for a proxied API: an HTTP method (or `*` for any) and a
/// path pattern under `base_url` supporting `*` (single segment) and trailing
/// `**` (any remaining depth).
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Rule {
    text: String,
    method: Option<String>,
    segments: Vec<String>,
}

/// Error returned when a string is not a valid [`Rule`].
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid allow rule {0:?} (expected e.g. `POST /emails`)")]
pub struct NotARule(String);

impl TryFrom<String> for Rule {
    type Error = NotARule;

    fn try_from(text: String) -> Result<Self, NotARule> {
        let wrong = || NotARule(text.clone());
        let (method, path) = text.split_once(' ').ok_or_else(wrong)?;
        let method = match method {
            "*" => None,
            _ if !method.is_empty() && method.bytes().all(|byte| byte.is_ascii_uppercase()) => {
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
        if deep.is_some_and(|at| at + 1 != segments.len())
            || segments
                .iter()
                .any(|segment| segment == "." || segment == ".." || segment.contains(' '))
        {
            return Err(wrong());
        }
        Ok(Self {
            text,
            method,
            segments,
        })
    }
}

impl Rule {
    /// Returns `true` if this rule permits `method` on `path` (which must start
    /// with `/`).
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

impl std::fmt::Display for Rule {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.text)
    }
}

/// Git commit author identity for guest VMs.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Author {
    pub name: String,
    pub email: String,
}

/// Media storage configuration. See `docs/design/platforms.md`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Media {
    /// Root media directory; the content-addressed store lives under `objects/`.
    pub dir: PathBuf,
}

/// Validated URL preserving the original string from configuration for request
/// construction and prompt display.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct BaseUrl {
    text: String,
    url: reqwest::Url,
}

/// Error returned when a configuration URL fails to parse.
#[derive(Debug, thiserror::Error)]
#[error("invalid URL {text:?}: {why}")]
pub struct NotAUrl {
    text: String,
    why: <reqwest::Url as FromStr>::Err,
}

impl BaseUrl {
    /// Returns the raw URL string as written in the configuration file.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.text
    }

    /// Returns the parsed [`reqwest::Url`].
    #[must_use]
    pub fn url(&self) -> &reqwest::Url {
        &self.url
    }
}

impl TryFrom<String> for BaseUrl {
    type Error = NotAUrl;

    fn try_from(text: String) -> Result<Self, NotAUrl> {
        match text.parse() {
            Ok(url) => Ok(Self { text, url }),
            Err(why) => Err(NotAUrl { text, why }),
        }
    }
}

impl fmt::Display for BaseUrl {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.text)
    }
}

/// An account named in `owners_file` or `direct_file`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Listed {
    pub platform: Platform,
    /// Platform-specific user account ID.
    pub native_id: String,
}

fn china() -> FixedOffset {
    FixedOffset::east_opt(8 * 3600).expect("+08:00 is in range")
}

fn offset<'de, D: serde::Deserializer<'de>>(deserializer: D) -> Result<FixedOffset, D::Error> {
    let text = String::deserialize(deserializer)?;
    text.parse().map_err(|_| {
        serde::de::Error::custom(format!(
            "invalid UTC offset {text:?} (expected e.g. +08:00)"
        ))
    })
}

/// `[log]` section.
#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Log {
    /// Minimum log verbosity level.
    #[serde(default)]
    pub level: Level,
}

/// Tracing log level filter.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Level {
    Error,
    Warn,
    #[default]
    Info,
    Debug,
    Trace,
}

impl From<Level> for LevelFilter {
    fn from(level: Level) -> Self {
        match level {
            Level::Error => Self::ERROR,
            Level::Warn => Self::WARN,
            Level::Info => Self::INFO,
            Level::Debug => Self::DEBUG,
            Level::Trace => Self::TRACE,
        }
    }
}

/// `[database]` section.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Database {
    /// The SQLite database file, created on first start. Its directory also
    /// holds the file's `-wal` and `-shm` companions.
    pub path: PathBuf,
}

/// LLM configuration: providers, their models, and per-role selections.
/// See `docs/design/operations.md`.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Llm {
    /// Default model for conversation turns unless overridden via `/model`.
    pub default: Selection,
    /// Lightweight model used for intent classification.
    pub intent: Selection,
    /// Vision-capable model used to caption images and stickers; `None`
    /// disables captioning.
    pub caption: Option<Selection>,
    /// Default model for VM background agents (`fx`, proxied through the host
    /// service). When `None`, background agents and VM model proxying are
    /// disabled.
    pub job: Option<Selection>,
    /// Configured providers keyed by the `provider` prefix in `provider/model`.
    pub providers: BTreeMap<String, Provider>,
}

/// Model reference paired with an optional reasoning effort level.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub model: ModelRef,
    /// Provider-specific reasoning effort string.
    pub effort: Option<String>,
}

/// Qualified `provider/model` reference, split on the first `/`.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct ModelRef {
    /// Provider key in `[llm.providers]`.
    pub provider: String,
    /// Model ID sent to the provider API (may itself contain `/`).
    pub model: String,
}

/// Error returned when a string does not have the `provider/model` format.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid model {0:?} (expected provider/model)")]
pub struct NotAModel(String);

impl FromStr for ModelRef {
    type Err = NotAModel;

    fn from_str(text: &str) -> Result<Self, NotAModel> {
        let (provider, model) = text
            .split_once('/')
            .ok_or_else(|| NotAModel(text.to_owned()))?;
        Ok(Self {
            provider: provider.to_owned(),
            model: model.to_owned(),
        })
    }
}

impl TryFrom<String> for ModelRef {
    type Error = NotAModel;

    fn try_from(text: String) -> Result<Self, NotAModel> {
        text.parse()
    }
}

impl fmt::Display for ModelRef {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.provider, self.model)
    }
}

/// LLM provider connection settings and model catalog.
#[derive(Clone, Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Provider {
    /// Provider API base URL up to and including `/v1`.
    pub base_url: BaseUrl,
    pub protocol: ProtocolName,
    /// Path to the provider API key file, if authentication is required.
    pub api_key_file: Option<PathBuf>,
    /// Static headers attached to every request.
    #[serde(default)]
    pub headers: BTreeMap<String, String>,
    /// Number of retries after the initial attempt for retryable errors before
    /// any output has been emitted.
    #[serde(default = "retries")]
    pub retries: u32,
    /// Per-chunk and time-to-first-byte timeout in seconds (no total call timeout).
    #[serde(default = "stream_idle_timeout")]
    pub stream_idle_timeout_secs: u64,
    /// Core idle timeout in seconds, aligned with the provider's prompt cache TTL.
    #[serde(default = "idle_window")]
    pub idle_window_secs: u64,
    /// Insert explicit prompt cache breakpoints for Chat-protocol servers that
    /// require them (e.g., NInfer).
    #[serde(default)]
    pub cache_breakpoints: bool,
    /// Prompt cache TTL (`5m` or `1h`) for the Anthropic Messages protocol.
    #[serde(default)]
    pub cache_ttl: CacheTtl,
    /// Configured models keyed by API model ID.
    pub models: BTreeMap<String, Model>,
}

fn retries() -> u32 {
    2
}

fn stream_idle_timeout() -> u64 {
    120
}

/// Default `idle_window_secs` for a provider when omitted.
pub const IDLE_WINDOW_SECS: u64 = 300;

fn idle_window() -> u64 {
    IDLE_WINDOW_SECS
}

/// Wire protocol name in configuration.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum ProtocolName {
    /// OpenAI Responses API.
    Responses,
    /// OpenAI Chat Completions API.
    Chat,
    /// Anthropic Messages API.
    Messages,
}

impl From<ProtocolName> for Protocol {
    fn from(name: ProtocolName) -> Self {
        match name {
            ProtocolName::Responses => Self::Responses,
            ProtocolName::Chat => Self::Chat,
            ProtocolName::Messages => Self::Messages,
        }
    }
}

/// Prompt cache TTL setting in configuration.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize)]
pub enum CacheTtl {
    #[default]
    #[serde(rename = "5m")]
    FiveMinutes,
    #[serde(rename = "1h")]
    Hour,
}

impl From<CacheTtl> for max_llm::Ttl {
    fn from(ttl: CacheTtl) -> Self {
        match ttl {
            CacheTtl::FiveMinutes => Self::Short,
            CacheTtl::Hour => Self::Hour,
        }
    }
}

/// Per-model capabilities and pricing; table key is the API model ID.
#[derive(Clone, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Model {
    /// Context window size in tokens.
    pub context_window: u32,
    /// Maximum output tokens per response, if bounded.
    pub max_output: Option<u32>,
    /// Sampling temperature override, if set.
    pub temperature: Option<f64>,
    /// Nucleus sampling (`top_p`) override, if set.
    pub top_p: Option<f64>,
    /// Whether the model supports video input (e.g., Gemini over Chat; required
    /// for `tools.video`).
    #[serde(default)]
    pub video: bool,
    /// Token pricing used to estimate costs in `/status`; omitted models are
    /// flagged as unpriced.
    pub price: Option<Price>,
}

/// Model list price in USD per million tokens.
#[derive(Clone, Copy, Debug, PartialEq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Price {
    pub input: f64,
    /// Cached input price; defaults to `input` if omitted.
    pub cached: Option<f64>,
    /// Cache write price (Anthropic: 1.25x input for `5m`, 2x for `1h`);
    /// defaults to `input` if omitted.
    pub written: Option<f64>,
    /// Output token price (including reasoning tokens).
    pub output: f64,
}

/// MicroVM configuration populated by the NixOS module (systemd unit template,
/// helper binaries, and TAP slots). See `docs/design/vm-and-jobs.md`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Vm {
    /// Path to the guest image directory (kernel, initrd, and kernel cmdline)
    /// built by the flake's `guest` package.
    pub guest: PathBuf,
    /// Path to `mkfs.ext4` for initializing a new VM's store disk.
    pub mkfs: PathBuf,
    /// Path to `systemctl` used to start and stop VM units.
    pub systemctl: PathBuf,
    /// The host systemd's Varlink socket, asked which unit a caller is in and
    /// whether a VM's unit runs.
    #[serde(default = "systemd")]
    pub systemd: PathBuf,
    /// Systemd template unit prefix (e.g., `maxx-vm@`) whose instance names the
    /// VM directory. Running VMs as independent units lets them outlive `max`.
    pub unit: String,
    /// Directory where `max` symlinks booted guest images as GC roots so Nix GC
    /// does not collect images still in use by running VMs; `None` disables GC
    /// rooting.
    #[serde(default)]
    pub roots: Option<PathBuf>,
    /// Base directory containing per-conversation VM state directories.
    pub dir: PathBuf,
    /// Pre-allocated network TAP slots, one for each VM that is on: a
    /// conversation beyond them has no VM.
    pub slots: Vec<Slot>,
    /// DNS resolver IP addresses configured inside guest VMs.
    pub dns: Vec<IpAddr>,
    #[serde(default = "cpus")]
    pub cpus: u32,
    #[serde(default = "memory")]
    pub memory_mib: u32,
    /// Size in GiB of the ext4 disk backing guest Nix store additions.
    #[serde(default = "disk")]
    pub disk_gib: u32,
    /// The conversations, by id, whose turns are run by the agent in their
    /// VM: `max` starts no agent for them and takes the turns the VM's
    /// agent opens over the bus.
    #[serde(default)]
    pub agents: Vec<i64>,
    /// Git commit author populated from `[github]`.
    #[serde(skip)]
    pub author: Option<Author>,
    /// Prefix prepended to conversation IDs in VM instance names (empty for
    /// `max`, `"check-"` for `vm-check`).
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

/// Pre-configured host TAP interface and guest IP assignment for one VM slot.
#[derive(Clone, Debug, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Slot {
    pub tap: String,
    /// Guest IP address and prefix length.
    pub address: Cidr,
    /// Host-side gateway IP address on the TAP interface.
    pub gateway: IpAddr,
}

/// IP address with prefix length (e.g., `10.235.0.2/30`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Deserialize)]
#[serde(try_from = "String")]
pub struct Cidr {
    pub address: IpAddr,
    /// Network prefix length in bits.
    pub prefix: u8,
}

/// Error returned when a string is not a valid CIDR notation.
#[derive(Clone, Debug, PartialEq, Eq, thiserror::Error)]
#[error("invalid CIDR {0:?} (expected e.g. 10.235.0.2/30)")]
pub struct NotACidr(String);

impl FromStr for Cidr {
    type Err = NotACidr;

    fn from_str(text: &str) -> Result<Self, NotACidr> {
        let parsed = || {
            let (address, prefix) = text.split_once('/')?;
            let address: IpAddr = address.parse().ok()?;
            let prefix: u8 = prefix.parse().ok()?;
            let longest = if address.is_ipv4() { 32 } else { 128 };
            (prefix <= longest).then_some(Self { address, prefix })
        };
        parsed().ok_or_else(|| NotACidr(text.to_owned()))
    }
}

impl TryFrom<String> for Cidr {
    type Error = NotACidr;

    fn try_from(text: String) -> Result<Self, NotACidr> {
        text.parse()
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}/{}", self.address, self.prefix)
    }
}

impl Config {
    /// Loads and validates a TOML configuration file without reading referenced
    /// secret files.
    ///
    /// # Errors
    ///
    /// Returns an error if the file cannot be read, contains invalid TOML, or
    /// fails validation.
    pub fn load(path: &Path) -> Result<Self> {
        let text = fs::read_to_string(path)
            .wrap_err_with(|| format!("failed to read config {}", path.display()))?;
        Self::parse(&text).wrap_err_with(|| format!("invalid config {}", path.display()))
    }

    fn parse(text: &str) -> Result<Self> {
        let mut config: Self = toml::from_str(text)?;
        config.llm.check()?;
        config.limits.check().wrap_err("in limits")?;
        if let Some(vm) = &config.vm {
            vm.check().wrap_err("in vm")?;
        }
        if let Some(search) = &config.search {
            search.check().wrap_err("in search")?;
        }
        if let Some(github) = &config.github {
            github.check().wrap_err("in github")?;
        }
        for (name, api) in &config.api {
            ensure!(
                !name.is_empty()
                    && name.bytes().all(|byte| byte.is_ascii_lowercase()
                        || byte.is_ascii_digit()
                        || byte == b'-'),
                "invalid API name {name:?} (must use lowercase letters, digits, and '-')"
            );
            api.check().wrap_err_with(|| format!("in api.{name}"))?;
        }
        if let (Some(vm), Some(github)) = (&mut config.vm, &config.github) {
            vm.author = Some(github.author());
        }
        Ok(config)
    }

    /// Loads bot owner accounts from `owners_file`, validating that each
    /// references a platform in `on`.
    ///
    /// # Errors
    ///
    /// Returns an error if `owners_file` cannot be read, has a malformed entry,
    /// or references an unconfigured platform.
    pub fn owners(&self, on: &[Platform]) -> Result<Vec<Listed>> {
        listed(self.owners_file.as_deref(), on)
    }

    /// Loads the accounts of `direct_file`, which may open a direct chat with
    /// Max besides the owners.
    ///
    /// # Errors
    ///
    /// As [`Config::owners`], of `direct_file`.
    pub fn direct(&self, on: &[Platform]) -> Result<Vec<Listed>> {
        listed(self.direct_file.as_deref(), on)
    }
}

/// Reads the accounts listed in the file at `path`, one `platform:native_id`
/// per line, each on a platform in `on`; none without a file.
fn listed(path: Option<&Path>, on: &[Platform]) -> Result<Vec<Listed>> {
    let Some(path) = path else {
        return Ok(Vec::new());
    };
    lines(path)?
        .into_iter()
        .map(|line| {
            let (platform, id) = line.split_once(':').ok_or_else(|| {
                eyre!(
                    "{}: invalid entry {line:?} (expected platform:id)",
                    path.display()
                )
            })?;
            let parsed = platform.trim().parse().ok();
            let Some(platform) = parsed.filter(|platform| on.contains(platform)) else {
                bail!(
                    "{}: entry references unconfigured platform {platform:?}",
                    path.display()
                );
            };
            Ok(Listed {
                platform,
                native_id: id.trim().to_owned(),
            })
        })
        .collect()
}

impl Llm {
    /// Validates that every role selection references a configured model and
    /// supported protocol.
    fn check(&self) -> Result<()> {
        for name in self.providers.keys() {
            ensure!(
                !name.contains('/'),
                "provider name must not contain '/': {name:?}"
            );
        }
        let selections = [
            ("default", Some(&self.default)),
            ("intent", Some(&self.intent)),
            ("caption", self.caption.as_ref()),
            ("job", self.job.as_ref()),
        ];
        for (role, selection) in selections {
            if let Some(selection) = selection {
                self.model(&selection.model)
                    .wrap_err_with(|| format!("in llm.{role}"))?;
            }
        }
        if let Some(job) = &self.job {
            let (provider, _) = self.model(&job.model)?;
            ensure!(
                provider.protocol != ProtocolName::Messages,
                "llm.job: background agents only support chat and responses protocols"
            );
        }
        Ok(())
    }

    /// Looks up the configured [`Provider`] and [`Model`] for `reference`.
    ///
    /// # Errors
    ///
    /// Returns an error if the provider or model is not configured.
    pub fn model(&self, reference: &ModelRef) -> Result<(&Provider, &Model)> {
        let ModelRef { provider, model } = reference;
        let configured = self
            .providers
            .get(provider)
            .ok_or_else(|| eyre!("unknown provider {provider:?}"))?;
        let settings = configured
            .models
            .get(model)
            .ok_or_else(|| eyre!("unknown model {model:?} for provider {provider:?}"))?;
        Ok((configured, settings))
    }
}

impl Vm {
    fn check(&self) -> Result<()> {
        ensure!(!self.slots.is_empty(), "vm.slots must not be empty");
        let mut taps: Vec<&str> = self.slots.iter().map(|slot| slot.tap.as_str()).collect();
        taps.sort_unstable();
        taps.dedup();
        ensure!(
            taps.len() == self.slots.len(),
            "duplicate tap interface in vm.slots"
        );
        // Multi-queue TAP devices require at least 2 queue pairs in
        // cloud-hypervisor, which allocates one queue pair per vCPU.
        ensure!(self.cpus >= 2, "vm.cpus must be at least 2");
        ensure!(self.memory_mib >= 512, "vm.memory_mib must be at least 512");
        Ok(())
    }
}

impl Provider {
    /// Reads the provider's API key from `api_key_file`, if configured.
    ///
    /// # Errors
    ///
    /// Returns an error if the key file cannot be read or is empty.
    pub fn api_key(&self) -> Result<Option<String>> {
        self.api_key_file.as_deref().map(secret).transpose()
    }
}

/// Reads a secret from `path`, stripping trailing `\r`/`\n` line endings.
///
/// # Errors
///
/// Returns an error if the file cannot be read or is empty.
pub fn secret(path: &Path) -> Result<String> {
    let text = fs::read_to_string(path)
        .wrap_err_with(|| format!("failed to read secret {}", path.display()))?;
    let value = text.trim_end_matches(['\r', '\n']);
    ensure!(!value.is_empty(), "secret file {} is empty", path.display());
    Ok(value.to_owned())
}

/// Reads non-empty, non-comment (`#`) trimmed lines from `path`.
fn lines(path: &Path) -> Result<Vec<String>> {
    let text = fs::read_to_string(path)
        .wrap_err_with(|| format!("failed to read list {}", path.display()))?;
    Ok(text
        .lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect())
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
        assert!(!send.allows("POST", "/"));
        let one = rule("GET /emails/*");
        assert!(one.allows("GET", "/emails/re_123"));
        assert!(!one.allows("GET", "/emails/"));
        assert!(!one.allows("GET", "/emails/re_123/attachments"));
        let below = rule("* /domains/**");
        assert!(below.allows("DELETE", "/domains"));
        assert!(below.allows("GET", "/domains/d_1/verify"));
        assert!(!below.allows("GET", "/domainsx"));
        assert!(rule("GET /").allows("GET", "/"));
        assert!(!rule("GET /").allows("GET", "/emails"));
    }
}
