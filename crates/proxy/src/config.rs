//! `docs/api.md` §4 — configuration.
//!
//! Credentials are never stored here.

use crate::error::ProxyError;
use serde::Deserialize;
use std::collections::BTreeMap;
pub mod edit;

use serde::Serialize;

pub const DEFAULT_PORT: u16 = 8787;

/// Where the configuration lives.
///
/// `PROXENOS_HOME` overrides it, which is what makes the daemon testable
/// without touching the developer's own configuration.
pub fn config_dir() -> std::path::PathBuf {
    if let Some(home) = std::env::var_os("PROXENOS_HOME") {
        return std::path::PathBuf::from(home);
    }
    xdg_config_home().join("proxenos")
}

/// The base every per-user configuration directory hangs off.
///
/// Named separately because one caller needs the base itself rather than this
/// project's directory under it: a systemd user unit lives at
/// `<base>/systemd/user`, and that path is systemd's to decide, not ours.
/// `PROXENOS_HOME` deliberately does not move it — it names where *this*
/// project keeps its own files, and systemd reads `XDG_CONFIG_HOME` and
/// nothing else.
pub fn xdg_config_home() -> std::path::PathBuf {
    std::env::var_os("XDG_CONFIG_HOME")
        .map(std::path::PathBuf::from)
        .or_else(|| {
            std::env::var_os("HOME").map(|home| std::path::PathBuf::from(home).join(".config"))
        })
        .unwrap_or_else(std::env::temp_dir)
}

pub fn config_path() -> std::path::PathBuf {
    config_dir().join("config.toml")
}

/// The configuration as it is on disk now, or the one this daemon started with
/// where there is no file to read or it does not parse.
///
/// One reader for every question asked about an account that is not serving,
/// so what `env --account` prints and what a turn tagged with that account is
/// translated on cannot come from two different documents.
pub fn on_disk_or(
    path: Option<&std::path::Path>,
    started: &std::sync::Arc<Config>,
) -> std::sync::Arc<Config> {
    let Some(document) = path.and_then(|path| std::fs::read_to_string(path).ok()) else {
        return std::sync::Arc::clone(started);
    };
    match toml::from_str::<Config>(&document) {
        Ok(config) => std::sync::Arc::new(config),
        Err(error) => {
            tracing::warn!(%error, "configuration on disk does not parse; using the one this daemon started with");
            std::sync::Arc::clone(started)
        }
    }
}

/// Where the per-account token tally lives (§6.1).
///
/// Daemon state rather than configuration, and deliberately not the credential
/// store: it holds an account name and two token counts, and nothing that is
/// any part of a secret.
pub fn tally_path() -> std::path::PathBuf {
    config_dir().join("spend.json")
}

/// Where the per-account quota snapshots live (§6.1).
///
/// A sibling of the tally rather than the same file: the two are written on
/// different events and restored under different rules, and nothing in either
/// is any part of a secret.
pub fn quota_path() -> std::path::PathBuf {
    config_dir().join("quota.json")
}

/// When each account's quota endpoint was last asked (§8.3).
///
/// Kept on disk so a restarted daemon still knows, since a restart that
/// forgot would ask again at once.
pub fn asked_path() -> std::path::PathBuf {
    config_dir().join("asked.json")
}

/// The project was `codex-cc-proxy` before v0.5.0, and a store written under
/// that name does not stop existing because this binary got a new one.
///
/// Two ways an operator can still be pointing at the old name, each refused by
/// name rather than silently answered with an empty store — which would read
/// as every credential having vanished:
///
/// - the old environment variable is exported and the new one is not;
/// - nothing overrides the default, nothing exists at the new default path,
///   and a directory exists at the old one.
///
/// Nothing is migrated automatically. A daemon from the old binary may still
/// be running against that directory, and moving it underneath a live process
/// strands its socket and its credential writes. The refusal says exactly what
/// to run instead.
pub fn renamed_home_refusal() -> Option<String> {
    if std::env::var_os("PROXENOS_HOME").is_some() {
        return None;
    }
    if std::env::var_os("CODEX_CC_PROXY_HOME").is_some() {
        return Some(
            "the environment variable `CODEX_CC_PROXY_HOME` is set, but this project was \
             renamed and nothing reads it any more. Export `PROXENOS_HOME` with the same \
             value instead, then remove the old variable."
                .to_owned(),
        );
    }
    let new = config_dir();
    let old = new.with_file_name("codex-cc-proxy");
    if !new.exists() && old.exists() {
        return Some(format!(
            "your configuration and credentials live at {}, written before this project \
             was renamed. Stop any daemon still running from the old binary, then move the \
             directory: mv {} {}",
            old.display(),
            old.display(),
            new.display()
        ));
    }
    None
}

/// An example that can be copied verbatim into place.
pub const EXAMPLE: &str = r#"# Every key here has a default, so write only what you want to change. The one
# thing this daemon cannot default is which accounts it serves: declare them
# under [profiles] at the bottom, or store a key.

port = 8787

# Optional. Caps reasoning effort on every request, whatever the client asks
# for: one of none, minimal, low, medium, high, xhigh, max, ultra. `ultracode`
# is Claude Code's mode that runs at xhigh, and is read as xhigh.
#
# `ultra` exists only on some models and only on a paid plan. A model whose
# catalog entry does not offer it is capped below it; where the catalog offers
# it and the account cannot use it, the backend refuses the request and says so.
#
# Capped again by what the model accepts, and raised to its lowest level when it
# accepts nothing that low: `minimal` is refused by some models outright, so it
# is moved to the nearest they will take rather than sent and failed.
#
# These keys sit above the tables on purpose. In TOML a bare key written after
# a table header belongs to that table, so `effort` placed below `[tiers]` is
# `tiers.effort` — a different setting entirely.
# effort = "low"

# Consent for tier entries that pin another account, written as
# `haiku = { account = "spare", model = "..." }`. Off by default, and the
# default is a refusal rather than a fallback, because such an entry routes
# this client's traffic across accounts: main turns spend one account's quota
# while the pinned tier spends another's, invisibly to the session that is
# doing it. Turn it on only if that is what you mean.
# cross_account_tiers = true

# The Claude CLI this daemon runs on its own behalf: once to ask the program
# that owns a borrowed Anthropic profile to refresh its own grant, and once to
# read the version the quota request for that grant is made as. Neither serves
# a turn. Unset, the bare name `claude` is resolved through the daemon's PATH,
# which is not the shell's — a daemon started by launchd inherits a minimal one
# and the name does not resolve there.
# claude_program = "/opt/homebrew/bin/claude"

# The Codex CLI this daemon runs on its own behalf: a cheap `codex exec` turn to
# refresh a borrowed Codex grant it owns, the same way `claude_program` refreshes
# an Anthropic one. Unset, the bare name `codex` is resolved through the daemon's
# PATH, with the same launchd caveat.
# codex_program = "/opt/homebrew/bin/codex"

# The defaults, shown so they can be changed. An omitted tier takes the value
# below, and stays a default the catalog may replace where the account lacks it;
# uncommented, it is a statement nothing overrules. A tier written blank is
# refused rather than defaulted. WebFetch runs on
# the haiku tier, so that one matters more than it looks.
#
# A tier may also pin an account: `haiku = { account = "spare", model = "..." }`
# serves that tier's turns as `spare` whatever account serves the rest. Gated by
# `cross_account_tiers` above. Two tiers on one model must be served as the same
# account.
#
# A tier may state the effort the client starts its model at:
# `opus = { model = "...", effort = "high" }`, one of the client's own levels:
# low, medium, high, xhigh or max. It reaches the client in the
# launch settings as that model's own effort (`proxenos settings` shows it), so
# a session that names no effort runs opus at high and, say, sonnet at low. A
# session's `--effort` outranks it, and the ceiling above still caps what
# arrives. Two tiers on one model must agree on its effort. Both keys may sit in
# one table: `haiku = { account = "spare", model = "...", effort = "low" }`.
[tiers]
# opus   = "gpt-6.2-sol"
# sonnet = "gpt-6.1-terra"
# haiku  = "gpt-6-luna"
# fable  = "gpt-6.3-astra"

# What differs for one account, keyed by the name `accounts` lists it under.
# Two subscriptions on different plans are offered different models, and a key
# account beside a subscription need not overlap at all — so one mapping is only
# ever right for the models every account has. A tier an account does not name
# falls through to [tiers] above, and an `effort` here replaces the one above
# rather than being capped by it.
#
# [accounts.spare]
# effort = "low"
#
# [accounts.spare.tiers]
# opus = "gpt-5.5"

# Where the daemon listens, and what it demands from a caller.
#
# The default binds loopback and asks for nothing, which is the posture this
# project shipped with: every caller is already a local process running as the
# user.
#
# An `address` other than loopback opens a SECOND door rather than moving the
# first: `127.0.0.1` stays bound and stays open to local callers, and the
# stated address demands the token from every request. That is why a token is
# REQUIRED there — the daemon refuses to start with a non-loopback `address`
# and no token, naming both keys, rather than putting somebody's accounts on
# the network. Write the address other machines reach this one on; a wildcard
# (`0.0.0.0`) is refused, since it already covers `127.0.0.1` and the two doors
# could not both be bound.
#
# `token_file` is the better half of the pair: a file this daemon reads at
# startup, which must be `0600`. `token` puts the secret in this file, which is
# the one secret config.toml is allowed to hold — see docs/api.md §4 for why
# that exception exists and what it costs.
#
# [listen]
# address    = "100.64.0.2"
# token_file = "/Users/me/.config/proxenos/token"
# token      = "a-long-random-string"

[transport]
websocket   = true

# Compression on both transports: zstd on an HTTP body, `permessage-deflate` on
# the socket, negotiated during the upgrade. About two thirds off the wire in
# each direction. It saves bytes, never tokens — quota is unaffected either way.
compression = true

[instructions]
# Lead the system prompt with one line naming the model that is actually
# answering. The prompt the client sends opens by calling the model something
# else, and nothing in the client can be made to say otherwise.
identity = true

# A short budget telling the model to read the smallest slice that answers the
# question rather than whole files. On by default, and deliberately so: this
# conversation is replayed upstream on every turn and echoed back three times,
# so broad reading spends the context window quickly.
working_budget = true

# Optional. Placed after the working budget, so it outranks it. Keep it
# constant: text that changes between turns changes `instructions`, and that
# costs every delta and every cache hit.
# append = """
# Prefer ripgrep over find.
# """

# Policy the client applies to itself. It lives in the client's settings file,
# not its environment, so `env` cannot carry it — `settings` can, and so can the
# launcher. This proxy publishes it and never writes it into a file it does not
# own.
[client]
# Skills refused for a session served through here. Unset, `claude-api` is
# denied for a launch whose turns translate, and nothing is denied for one
# whose turns are all relayed — the skill documents the second provider's API,
# which is the wrong reference for a translated session and the right one for
# a relayed session. The deny is on by measurement: one invocation lands
# 73,000 to 93,000 bytes — roughly 18,000 to 23,000 tokens — in the
# conversation, where it stays for the rest of the session and is charged
# every turn, while a refused call costs a 43-byte error. A range because the
# figure moves with what else the session has loaded.
#
# Denying does not remove the skill from the listing the client sends, so the
# model may still reach for it once; what this stops is the load. Writing a
# list makes it the rule on both paths; an empty list allows everything, which
# is what someone building against that API wants.
# deny_skills = ["claude-api"]

# Suppress the connector notice the client prints whenever an auth token is set,
# which here is always.
disable_connectors = true

# Keep the client from starting its remote-control session at startup
# (`remoteControlAtStartup: false` in the client's settings). A session
# launched through a local proxy is a local decision.
disable_remote_control = true

# Keep the client from appending its commit attribution trailer to commits a
# launched session makes (`attribution.commit: ""` in the client's settings —
# an empty template appends nothing). Which model served a turn is not a fact a
# commit message is the place to record.
disable_commit_attribution = true

# Every key here has a default that is correct today and will not always be.
# They are configurable so a pinned binary can be repointed rather than rebuilt.
[upstream]
# What this proxy reports when asking for the model list. Not this crate's
# version. The backend filters the list by it — each model declares a minimum,
# and a version below every minimum returns an EMPTY LIST rather than an error,
# which reads exactly like an account with no models. Raise it when a new model
# is missing from `proxenos models` but exists for your account.
# client_version = "2.0.0"

# The share of a context window left usable once instructions, tool overhead,
# and output are accounted for, where the catalog states no share of its own.
# This is the figure the client is told, so it decides when compaction fires:
# lower compacts sooner and wastes window, higher risks a turn refused for
# length. A model whose catalog entry states its own share keeps that one.
# effective_window_percent = 95.0

# endpoint  = "https://chatgpt.com/backend-api/codex/responses"
# websocket = "wss://chatgpt.com/backend-api/codex/responses"
# catalog   = "https://chatgpt.com/backend-api/codex/models"

# Where the accounts come from. This daemon holds no subscription of its own: a
# grant is read from the profile of the program that already owns it, so an
# entry here says which program and which directory, and nothing else. No
# credential is written into this file and none is read out of it.
#
# Leaving `path` out means that program's STOCK profile — the one it uses with
# no variable set. That is a different profile from one naming the stock
# directory explicitly: on macOS the client picks its keychain item by whether
# `CLAUDE_CONFIG_DIR` was set at all, not by what it was set to. Writing the
# path out is not a way of saying "the default".
#
# One account per tool needs no paths at all:
#
# [profiles.codex]
# provider = "codex"
#
# [profiles.claude]
# provider = "anthropic"
#
# A second profile of the same program names its directory, absolute and
# unexpanded — a relative path or a leading `~` is refused rather than
# resolved, since a daemon's working directory is not yours:
#
# [profiles.work]
# provider = "codex"
# path     = "/Users/me/Library/Application Support/Agent Profiles/codex/p/997619b5"
#
# A key stored with `proxenos accounts add-key NAME --provider codex` (or
# `--provider anthropic`) is the other kind of account and needs nothing here.
"#;

/// Unknown keys are refused rather than ignored.
///
/// Tolerating them looks forgiving and is not: in TOML a top-level key written
/// after a table header belongs to that table, so `effort` below `[tiers]` is
/// `tiers.effort`. Ignored quietly, the operator believes they capped their
/// spending and every request runs at the backend's default instead. A
/// configuration key that does nothing is worse than one that is refused,
/// because only one of them says so.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default = "default_port")]
    pub port: u16,
    /// Consent for tier entries that name another account.
    ///
    /// Such an entry routes one client's traffic across accounts — main turns
    /// on one subscription's quota, a pinned tier on another's — which is a
    /// decision the operator must own. Absent, a cross-account entry refuses
    /// the daemon at startup and refuses `tiers.set` at write time, naming
    /// this key. Never a silent fallback to the serving account: that spends
    /// the wrong account's quota invisibly.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub cross_account_tiers: bool,
    /// The Claude CLI this daemon runs on its own behalf.
    ///
    /// Two things run it, and neither serves a turn: asking the program that
    /// owns a borrowed Anthropic profile to refresh its own grant (§8.4), and
    /// reading the version the quota request for that grant is made as.
    ///
    /// Absent means the bare name `claude`, resolved through the daemon's
    /// `PATH` — which is not the shell's. A daemon started by launchd inherits
    /// a minimal one, and the name does not resolve there, so write the path
    /// out where that is how this daemon starts.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub claude_program: Option<std::path::PathBuf>,
    /// Where the Codex CLI is, for the cheap turn the daemon runs to refresh a
    /// borrowed Codex grant it owns (§8.4). Unset, the bare name `codex`,
    /// resolved through the daemon's `PATH` — which launchd does not populate,
    /// so a supervised daemon needs the path written out.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub codex_program: Option<std::path::PathBuf>,
    #[serde(default)]
    pub tiers: Tiers,
    #[serde(default)]
    pub transport: TransportConfig,
    /// Where the daemon listens, and the token it demands.
    ///
    /// A table of its own rather than keys on `[transport]`: that table is
    /// about how this proxy reaches the *backend* — the websocket and the
    /// compression on it — and a listen address filed there would read as a
    /// property of the upstream connection. `port` stays where it is, at the
    /// top level, because it shipped there and §6 forbids moving a key.
    #[serde(default)]
    pub listen: ListenConfig,
    /// A ceiling on reasoning effort, for operators who care what a turn costs.
    ///
    /// The client cannot choose this: it does not know whose quota it is
    /// spending. Omitted means no ceiling, and the backend's own default
    /// applies — not that effort is zero.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
    #[serde(default)]
    pub instructions: InstructionsConfig,
    #[serde(default)]
    pub client: ClientConfig,
    #[serde(default)]
    pub upstream: UpstreamConfig,
    /// What differs for one account, keyed by the name it is filed under.
    ///
    /// A catalog is one account's menu (§7.0), so a mapping that is right for
    /// one account can name a model another account is not offered — two
    /// subscriptions on different plans is enough for that, and a key account
    /// beside a subscription need not overlap at all. What an account does not
    /// state falls through to the shared tables above, because the common case
    /// is a tier or two differing rather than a second mapping entire.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub accounts: BTreeMap<String, AccountConfig>,
    /// The profile directories this daemon borrows grants from (§8.4), keyed
    /// by the name the account is filed under.
    ///
    /// Paths only. A credential is never written here, and none is read from
    /// here either: this says where another program keeps one.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub profiles: BTreeMap<String, ProfileConfig>,
}

/// One borrowed profile: whose program owns it, and which directory it is.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct ProfileConfig {
    /// Which program's profile this is, and therefore which endpoint the grant
    /// inside it is spent against.
    pub provider: crate::auth::store::Provider,
    /// The profile directory: a `CODEX_HOME`, or a `CLAUDE_CONFIG_DIR`.
    ///
    /// **Absent means the stock profile** — the one that program uses when no
    /// variable designates a directory. That is a different profile from one
    /// naming the stock directory explicitly, and for Claude on macOS it is a
    /// different keychain item (§8.4). Writing the path out is not a way of
    /// saying "the default".
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<std::path::PathBuf>,
}

/// One account's overrides. Every field is what the shared table holds, and
/// every field is optional.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct AccountConfig {
    #[serde(default)]
    pub tiers: Tiers,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

/// Where the backend is, and what this client says it is.
///
/// These have defaults that are correct today and will not always be. They are
/// here so a pinned binary can be repointed rather than rebuilt — and because
/// `client_version` in particular fails in a way nothing else can diagnose.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct UpstreamConfig {
    /// The version this proxy reports when asking for the model catalog.
    ///
    /// Not this crate's version. The backend filters the catalog by it — each
    /// entry declares a minimum, and a version below every minimum returns an
    /// **empty list rather than an error**, which reads exactly like an account
    /// with no models. It goes stale as new models raise the bar, and when it
    /// does the symptom is a daemon that starts fine and offers nothing.
    #[serde(default = "default_client_version")]
    pub client_version: String,
    /// The share of a context window left usable once instructions, tool
    /// overhead, and output are accounted for. Applied where the catalog states
    /// no percentage of its own.
    ///
    /// This is the figure the client is told, so it decides when compaction
    /// fires. Lowering it compacts sooner and wastes window; raising it risks a
    /// turn refused for length, which the client cannot retry its way out of.
    #[serde(default = "default_effective_window_percent")]
    pub effective_window_percent: f64,
    #[serde(default = "default_endpoint")]
    pub endpoint: String,
    #[serde(default = "default_websocket")]
    pub websocket: String,
    #[serde(default = "default_catalog")]
    pub catalog: String,
    /// Where a quota figure can be asked for rather than waited for.
    ///
    /// The backend volunteers a snapshot at the head of every stream, and that
    /// remains the free path and the one §6 describes. This is for a front-end
    /// that has to show a figure before any turn has been made — a dashboard
    /// opened on a daemon that has been idle since it started.
    #[serde(default = "default_usage")]
    pub usage: String,
    /// Where the provider states its own incidents (§3 `incidents`): a
    /// public status page, asked for while a stored account is on it.
    #[serde(default = "default_status")]
    pub status: String,
    /// Where a key is spent, which is not where a grant is.
    ///
    /// A different endpoint with different billing, and the two must not be
    /// crossed: §8 makes that a refusal rather than something the wire
    /// discovers.
    #[serde(default)]
    pub key: KeyEndpoints,
    /// §9 — where a relayed turn goes.
    #[serde(default)]
    pub anthropic: AnthropicEndpoints,
}

/// The second provider's endpoints.
///
/// One entry, because the relay does one thing: it speaks the surface this
/// proxy already exposes, so there is no catalog to translate and no socket
/// protocol to speak. A model list for it would be a separate decision.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct AnthropicEndpoints {
    #[serde(default = "default_anthropic_endpoint")]
    pub endpoint: String,
    /// Where a borrowed grant's quota is asked for.
    ///
    /// Only a grant can ask. A key has no subscription behind it, and the
    /// long-lived subscription token that wears the same stem is refused here
    /// for want of a scope — which is the gap borrowing closed (§8.4).
    #[serde(default = "default_anthropic_usage_endpoint")]
    pub usage: String,
    /// Where a borrowed grant's plan is asked for, beside its quota.
    ///
    /// The quota body states no plan; this one states it by its display name
    /// (`ultra`), or by its type with its multiplier (`max 20x`). Asked at
    /// most hourly, and only where quota was already being asked for.
    #[serde(default = "default_anthropic_profile_endpoint")]
    pub profile: String,
    /// Where this provider states its own incidents (§3 `incidents`). Its
    /// unresolved list rather than its indicator, which goes green while a
    /// major incident is still being monitored.
    #[serde(default = "default_anthropic_status")]
    pub status: String,
}

impl Default for AnthropicEndpoints {
    fn default() -> Self {
        Self {
            endpoint: default_anthropic_endpoint(),
            usage: default_anthropic_usage_endpoint(),
            profile: default_anthropic_profile_endpoint(),
            status: default_anthropic_status(),
        }
    }
}

fn default_anthropic_endpoint() -> String {
    "https://api.anthropic.com/v1/messages".to_owned()
}

fn default_anthropic_usage_endpoint() -> String {
    "https://api.anthropic.com/api/oauth/usage".to_owned()
}

fn default_anthropic_profile_endpoint() -> String {
    "https://api.anthropic.com/api/oauth/profile".to_owned()
}

fn default_anthropic_status() -> String {
    crate::incidents::status_url(crate::auth::store::Provider::Anthropic).to_owned()
}

/// The endpoints an API key is spent against.
///
/// No socket. The WebSocket protocol here belongs to the subscription backend,
/// and nothing has been observed about a key endpoint speaking it — so a key
/// account uses HTTP, which is a normal operating mode rather than a
/// degradation (§4.2).
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct KeyEndpoints {
    #[serde(default = "default_key_endpoint")]
    pub endpoint: String,
    /// The model list. It is a different service, so it may answer in a shape
    /// this proxy cannot read; that falls back to the compiled list and says
    /// so, exactly as an unreachable catalog does (§7.0).
    #[serde(default = "default_key_catalog")]
    pub catalog: String,
}

impl Default for KeyEndpoints {
    fn default() -> Self {
        Self {
            endpoint: default_key_endpoint(),
            catalog: default_key_catalog(),
        }
    }
}

fn default_client_version() -> String {
    "2.0.0".to_owned()
}

fn default_effective_window_percent() -> f64 {
    95.0
}

fn default_key_endpoint() -> String {
    "https://api.openai.com/v1/responses".to_owned()
}

fn default_key_catalog() -> String {
    "https://api.openai.com/v1/models".to_owned()
}

fn default_endpoint() -> String {
    "https://chatgpt.com/backend-api/codex/responses".to_owned()
}

fn default_websocket() -> String {
    "wss://chatgpt.com/backend-api/codex/responses".to_owned()
}

fn default_catalog() -> String {
    "https://chatgpt.com/backend-api/codex/models".to_owned()
}

fn default_usage() -> String {
    "https://chatgpt.com/backend-api/wham/usage".to_owned()
}

fn default_status() -> String {
    crate::incidents::status_url(crate::auth::store::Provider::Codex).to_owned()
}

impl Default for UpstreamConfig {
    fn default() -> Self {
        Self {
            client_version: default_client_version(),
            effective_window_percent: default_effective_window_percent(),
            endpoint: default_endpoint(),
            websocket: default_websocket(),
            catalog: default_catalog(),
            key: KeyEndpoints::default(),
            anthropic: AnthropicEndpoints::default(),
            usage: default_usage(),
            status: default_status(),
        }
    }
}

/// §2.1 — what the proxy adds around the client's system prompt.
///
/// The prompt the client sends is written for a different model and opens by
/// saying so. Nothing else in the request tells the model what it actually is,
/// and nothing in the client can be made to — `--append-system-prompt` reaches
/// the same `system` field, so it can add to that prompt but never precede it.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct InstructionsConfig {
    /// Lead with one line naming the model that is actually answering.
    ///
    /// On by default: a model told it is a different product is being given a
    /// false premise on every turn, and that is not a neutral default.
    #[serde(default = "default_identity")]
    pub identity: bool,
    /// Operator text placed after the system prompt, where an instruction has
    /// to be in order to take precedence over the prompt above it.
    ///
    /// It must be stable for the life of a conversation: anything varying per
    /// turn changes `instructions`, which costs every delta and every cache hit
    /// (§4.3).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub append: Option<String>,
    /// Send the working budget of §2.1.
    ///
    /// On by default. This proxy is opinionated about it because the cost is
    /// measured: the conversation is replayed upstream every turn and echoed
    /// back three times, so broad reading spends the window fast.
    #[serde(default = "default_working_budget")]
    pub working_budget: bool,
}

/// §2.1 — the working budget, sent by default.
///
/// The premise is measured here, not borrowed: the whole conversation is
/// replayed upstream on every turn, and the backend echoes it back three times
/// per turn on top of that. Context pulled in is therefore paid for again on
/// every subsequent turn, and a read that did not change the next action is the
/// most expensive thing a turn can do.
///
/// This is on by default because the alternative was measured and is worse —
/// without it the window is spent quickly on reads that changed nothing.
///
/// **Written as decision rules, with no "always", "never", or "must".** Those
/// are reserved for real invariants; a shipped absolute that collides with the
/// client's own prompt destabilizes more than a missing detail would, and this
/// text sits underneath a prompt written for a different model that already
/// says a great deal.
const WORKING_BUDGET: &str = "\
# Working budget

This conversation is replayed in full on every turn, so anything pulled into \
context is paid for again on each turn that follows. Retrieval that did not \
change what you do next is the most expensive kind of waste here.

## Reading

Read the smallest slice that answers the question. Prefer a targeted search or \
a bounded line range over a whole file; read a file whole when most of it is \
needed, or when its structure is itself the question. What is already in \
context does not need reading again.

After a read, consider whether you can act. If you can, act. If a fact is still \
missing, name that fact and make one more targeted read for it.

## Tools and skills

Reach for a tool or a skill when its subject is what you are actually doing and \
it tells you something you would otherwise guess. One whose content you could \
predict from its description is rarely worth its cost. Having consulted one, \
prefer doing the work over collecting another.

These budgets take precedence over anything above that asks for broad reading \
or preemptive tool use before acting.";

fn default_identity() -> bool {
    true
}

fn default_working_budget() -> bool {
    true
}

impl Default for InstructionsConfig {
    fn default() -> Self {
        Self {
            identity: default_identity(),
            append: None,
            working_budget: default_working_budget(),
        }
    }
}

impl InstructionsConfig {
    /// The line that leads `instructions`, for the model actually answering.
    ///
    /// Names the client too, because "you are X" without saying where leaves
    /// the model to reconcile it with a harness prompt that says otherwise.
    /// Both halves are true, which is the only reason either is here.
    pub fn lead(&self, model: &str) -> Option<String> {
        self.identity.then(|| {
            format!(
                "You are {model}, answering through Claude Code, a terminal-based coding agent."
            )
        })
    }

    /// The working budget, when it is switched on.
    pub fn budget(&self) -> Option<&'static str> {
        self.working_budget.then_some(WORKING_BUDGET)
    }

    pub fn trailer(&self) -> Option<String> {
        self.append
            .as_deref()
            .map(str::trim)
            .filter(|text| !text.is_empty())
            .map(str::to_owned)
    }
}

/// §2.8 — policy the client applies to itself, which no environment variable
/// can carry.
///
/// Two of the things a client needs to be told live in its settings file rather
/// than its environment, so they cannot ride in an export. They are published
/// here and delivered by whoever starts the client; this proxy never installs
/// them into a file it does not own.
#[derive(Debug, Clone, serde::Deserialize, serde::Serialize)]
#[serde(deny_unknown_fields)]
pub struct ClientConfig {
    /// Skills refused for a session served through this proxy.
    ///
    /// `claude-api` is here by measurement. One invocation lands 73,000 to
    /// 93,000 bytes in the conversation — roughly 18,000 to 23,000 tokens — as a
    /// user text block that then sits in context for the rest of the session and
    /// is charged on every turn. A range because both ends were measured and the
    /// figure moves with what else the session has loaded; quoting one number
    /// would claim a precision the measurement does not have. A refused call costs a 43-byte error instead.
    ///
    /// The deny does **not** remove the skill from the listing the client
    /// sends, so the model may still reach for it; what it stops is the load.
    ///
    /// It is also the wrong reference for a *translated* session: it documents
    /// the second provider's model ids, prices, and parameters, and a model
    /// that reads it answers confidently about something it is not. A relayed
    /// session is served by the very provider it documents — which is why the
    /// default is resolved per launch (`effective_deny_skills`) rather than
    /// written here. `None` is "the default, whichever applies"; a written
    /// list is the operator's own rule and applies on either path.
    #[serde(default)]
    pub deny_skills: Option<Vec<String>>,
    /// Suppress the connector notice the client prints whenever an auth token
    /// is set, which is always, here.
    #[serde(default = "default_disable_connectors")]
    pub disable_connectors: bool,
    /// Keep the client from starting its remote-control session — a session
    /// launched through a local proxy is a local decision, not one to hand to
    /// a remote controller at startup.
    #[serde(default = "default_disable_remote_control")]
    pub disable_remote_control: bool,
    /// Keep the client from appending its commit attribution trailer.
    ///
    /// An empty commit template (`{"attribution": {"commit": ""}}`) is the
    /// client's own way of saying "append nothing". Which model served a turn
    /// is not a fact a commit message is the place to record, so this ships on
    /// every launch, translate or relay.
    #[serde(default = "default_disable_commit_attribution")]
    pub disable_commit_attribution: bool,
}

fn default_deny_skills() -> Vec<String> {
    vec!["claude-api".to_owned()]
}

fn default_disable_connectors() -> bool {
    true
}

fn default_disable_remote_control() -> bool {
    true
}

fn default_disable_commit_attribution() -> bool {
    true
}

impl Default for ClientConfig {
    fn default() -> Self {
        Self {
            deny_skills: None,
            disable_connectors: default_disable_connectors(),
            disable_remote_control: default_disable_remote_control(),
            disable_commit_attribution: default_disable_commit_attribution(),
        }
    }
}

impl ClientConfig {
    /// The skills a launch denies, resolved for the path its turns take.
    ///
    /// A written list is the operator's rule and applies on either path. Left
    /// unset, `claude-api` is denied only for a launch that translates: the
    /// skill documents the second provider's API — the wrong reference for a
    /// translated session, and the right one for a relayed session.
    pub fn effective_deny_skills(&self, translating: bool) -> Vec<String> {
        match &self.deny_skills {
            Some(skills) => skills.clone(),
            None if translating => default_deny_skills(),
            None => Vec::new(),
        }
    }

    /// The policy as the client's own settings keys, empty when there is
    /// nothing to say.
    ///
    /// **Always a map, never an absence.** Absence on the wire is reserved for
    /// a daemon that predates client policy entirely: one binary is both the
    /// daemon and the CLI, and upgrading the file on disk does not restart the
    /// daemon, so a newer CLI against an older daemon is the ordinary state
    /// after an upgrade. If "no policy" and "cannot answer" looked the same,
    /// nothing could tell the operator which one they had.
    ///
    /// The document a caller merges still carries no key for an empty policy,
    /// because merging an empty deny list over a real one is how a rule
    /// disappears. That is the renderer's job; this is the payload's.
    ///
    /// The operator writes a skill id and this writes the rule. Building the
    /// wrapper by hand is a step that fails silently — a rule the client does
    /// not recognize denies nothing and reports nothing.
    pub fn settings(&self, translating: bool) -> serde_json::Map<String, serde_json::Value> {
        let mut document = serde_json::Map::new();

        let deny = self.effective_deny_skills(translating);
        if !deny.is_empty() {
            let rules: Vec<serde_json::Value> = deny
                .iter()
                .map(|skill| serde_json::Value::from(format!("Skill({skill})")))
                .collect();
            document.insert(
                "permissions".to_owned(),
                serde_json::json!({ "deny": rules }),
            );
        }

        if self.disable_connectors {
            document.insert(
                "disableClaudeAiConnectors".to_owned(),
                serde_json::Value::Bool(true),
            );
        }

        if self.disable_remote_control {
            document.insert(
                "remoteControlAtStartup".to_owned(),
                serde_json::Value::Bool(false),
            );
        }

        if self.disable_commit_attribution {
            document.insert(
                "attribution".to_owned(),
                serde_json::json!({ "commit": "" }),
            );
        }

        document
    }
}

fn default_port() -> u16 {
    DEFAULT_PORT
}

impl Config {
    /// The effort ceiling, if one is set and recognized.
    ///
    /// An unrecognized value is an error rather than a silent fallback: an
    /// operator who wrote `effort = "cheap"` meant to cap their spending, and
    /// quietly ignoring it spends their quota at full rate.
    pub fn effort_ceiling(&self) -> Result<Option<proxenos_core::responses::Effort>, ProxyError> {
        self.effort_ceiling_for(None)
    }

    /// The ceiling in force for one account: its own where it states one, the
    /// shared one otherwise.
    ///
    /// An account section that states `effort` replaces the shared value rather
    /// than being capped by it. The shared line is a default for accounts that
    /// say nothing, and an operator who writes a different one for an account
    /// means that one.
    pub fn effort_ceiling_for(
        &self,
        account: Option<&str>,
    ) -> Result<Option<proxenos_core::responses::Effort>, ProxyError> {
        let effort = self
            .for_account(account)
            .and_then(|overrides| overrides.effort.as_ref())
            .or(self.effort.as_ref());
        let Some(effort) = effort else {
            return Ok(None);
        };
        parse_effort(effort).map(Some)
    }

    /// The tier mapping in force for one account: the shared table, with every
    /// tier the account names replacing it.
    pub fn tiers_for(&self, account: Option<&str>) -> Tiers {
        let Some(overrides) = self.for_account(account) else {
            return self.tiers.clone();
        };
        Tiers {
            opus: overrides.tiers.opus.clone().or(self.tiers.opus.clone()),
            sonnet: overrides.tiers.sonnet.clone().or(self.tiers.sonnet.clone()),
            haiku: overrides.tiers.haiku.clone().or(self.tiers.haiku.clone()),
            fable: overrides.tiers.fable.clone().or(self.tiers.fable.clone()),
        }
    }

    fn for_account(&self, account: Option<&str>) -> Option<&AccountConfig> {
        self.accounts.get(account?)
    }

    /// What the `cross_account_tiers` key consents to, as the value every
    /// resolve takes.
    pub fn cross_account_policy(&self) -> CrossAccountTiers {
        if self.cross_account_tiers {
            CrossAccountTiers::Permitted
        } else {
            CrossAccountTiers::Refused
        }
    }

    /// Check the values that parse but cannot work.
    ///
    /// Refused rather than clamped. A clamp makes an operator's mistake look
    /// like it was accepted, and both ends of this range fail silently: zero
    /// advertises a window of nothing so every turn is refused for length, and
    /// over a hundred advertises more window than exists so the guard that was
    /// meant to catch that stops catching it.
    pub fn validate(&self) -> Result<(), ProxyError> {
        let percent = self.upstream.effective_window_percent;
        if !(percent > 0.0 && percent <= 100.0) {
            return Err(ProxyError::invalid_request(format!(
                "`upstream.effective_window_percent = {percent}` is not a usable share of a \
                 context window. It must be greater than 0 and at most 100."
            )));
        }
        validate_profiles(&self.profiles)?;
        Ok(())
    }

    /// Read the configuration, or report why it could not be read.
    ///
    /// A missing file is not an error — it is a first run, and the message says
    /// what to write and where. An unreadable one *is* an error: silently
    /// falling back to defaults would start a daemon that ignores what the
    /// operator wrote.
    pub fn load() -> Result<Self, ProxyError> {
        let path = config_path();

        let raw = match std::fs::read_to_string(&path) {
            Ok(raw) => raw,
            // A missing file is not an error once every key has a default: it
            // is someone who has not needed to change anything yet. Where the
            // file would go is logged, because a default that cannot be found
            // is a default that cannot be changed.
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                tracing::info!(
                    path = %path.display(),
                    "no configuration file; using defaults. Write one there to change them"
                );
                return Ok(Self::default());
            }
            Err(error) => {
                return Err(ProxyError::invalid_request(format!(
                    "could not read {}: {error}",
                    path.display()
                )));
            }
        };

        toml::from_str(&raw).map_err(|error| {
            let hint = if error.to_string().contains("unknown field") {
                "\n\nA key in the wrong place reads as an unknown one. In TOML a bare \
                 key written after a table header belongs to that table, so a top-level \
                 setting has to sit above `[tiers]` and `[transport]`."
            } else {
                ""
            };
            ProxyError::invalid_request(format!("{} is not valid: {error}{hint}", path.display()))
        })
    }
}

impl Default for Config {
    fn default() -> Self {
        Self {
            port: DEFAULT_PORT,
            cross_account_tiers: false,
            tiers: Tiers::default(),
            transport: TransportConfig::default(),
            listen: ListenConfig::default(),
            effort: None,
            instructions: InstructionsConfig::default(),
            client: ClientConfig::default(),
            upstream: UpstreamConfig::default(),
            accounts: BTreeMap::new(),
            profiles: BTreeMap::new(),
            claude_program: None,
            codex_program: None,
        }
    }
}

/// One tier's value: a model id, or a table naming the model with what goes
/// with it.
///
/// The bare string is the form every configuration has always used and keeps
/// its meaning — the serving account, at whatever effort the client asks. The
/// table form adds an account the tier is pinned to (the cross-account form,
/// gated by `cross_account_tiers`), an effort the client starts the model at,
/// or both.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(untagged)]
pub enum TierValue {
    Model(String),
    Table(TierTable),
}

/// `{ model = "...", account = "...", effort = "..." }`, the last two optional.
///
/// `account` pins the tier: its turns are served as that account, whatever
/// account serves the rest of the session. `effort` is the level the client
/// starts this tier's model at, delivered in the launch settings (§2.2) as the
/// client's own per-model effort — a session's `--effort` still outranks it,
/// and the ceiling still caps what arrives.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TierTable {
    pub model: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub account: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub effort: Option<String>,
}

impl TierValue {
    fn model(&self) -> &str {
        match self {
            Self::Model(model) => model,
            Self::Table(table) => &table.model,
        }
    }

    fn account(&self) -> Option<&str> {
        match self {
            Self::Model(_) => None,
            Self::Table(table) => table.account.as_deref(),
        }
    }

    fn effort(&self) -> Option<&str> {
        match self {
            Self::Model(_) => None,
            Self::Table(table) => table.effort.as_deref(),
        }
    }
}

impl From<String> for TierValue {
    fn from(model: String) -> Self {
        Self::Model(model)
    }
}

impl From<&str> for TierValue {
    fn from(model: &str) -> Self {
        Self::Model(model.to_owned())
    }
}

/// Whether the configuration consents to tier entries that name another
/// account.
///
/// Carried as a parameter into every resolve rather than read from a field, so
/// a call site cannot forget the gate: features here have shipped inert because
/// nothing exercised the wiring, and a gate that has to be named to be skipped
/// cannot be skipped silently.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CrossAccountTiers {
    Permitted,
    Refused,
}

/// All four tiers must be mapped explicitly.
///
/// The client routes different work to different tiers, and background and
/// summarization traffic runs on the cheapest one. A defaulted mapping hides
/// which model handles that traffic and what it costs, so the mapping is stated
/// rather than inferred (§7.1).
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Tiers {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub opus: Option<TierValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sonnet: Option<TierValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub haiku: Option<TierValue>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub fable: Option<TierValue>,
}

#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct TransportConfig {
    #[serde(default = "yes")]
    pub websocket: bool,
    /// Compression on both transports.
    ///
    /// zstd on an HTTP body, announced with `Content-Encoding`, and
    /// `permessage-deflate` on the socket, offered during the upgrade and
    /// selected by the server. About two thirds off the wire in each direction.
    ///
    /// It saves bytes and never tokens. Turning it off is a supported thing to
    /// do and costs only bandwidth.
    #[serde(default = "yes")]
    pub compression: bool,
}

fn yes() -> bool {
    true
}

impl Default for TransportConfig {
    fn default() -> Self {
        Self {
            websocket: true,
            compression: true,
        }
    }
}

/// The default listen address: loopback, and nothing else.
pub const DEFAULT_LISTEN: &str = "127.0.0.1";

/// `docs/api.md` §4 — where the daemon listens, and what it demands.
///
/// Two keys, and the pairing between them is the whole point: an address
/// beyond loopback without a token is refused at startup, by name. Loopback
/// with no token is the posture this project shipped with and is unchanged.
#[derive(Debug, Clone, Default, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct ListenConfig {
    /// The address to bind. Unset is `127.0.0.1`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub address: Option<String>,
    /// The token every caller must present, read from this file.
    ///
    /// The better half of the pair: a secret in a file of its own can be
    /// `0600` and can be rotated without editing configuration. Refused when
    /// the file is group- or world-readable, because a token that anybody on
    /// the machine can read is not one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token_file: Option<std::path::PathBuf>,
    /// The token, written here.
    ///
    /// The one secret this file is allowed to hold, and a deliberate exception
    /// to §4's rule that it holds none — stated in the doc rather than left to
    /// be discovered. `token_file` is preferred; this exists because an
    /// operator who has already accepted a LAN-open daemon should not need a
    /// second file to make it safe.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub token: Option<String>,
}

/// What the daemon actually binds, and what it demands from a caller.
///
/// Resolved once, at startup, before anything binds. Held as one value so no
/// caller can read the address without the token beside it — the two are one
/// decision and reading them apart is how a non-loopback bind loses its guard.
#[derive(Debug, Clone)]
pub struct Listen {
    pub address: std::net::IpAddr,
    /// The token the remote door demands. `None` is the shipped posture: the
    /// loopback door alone, and no authentication anywhere.
    ///
    /// Never what the LOOPBACK door asks for — that door asks for nothing,
    /// whatever this holds. `remote_door` is the pairing that matters.
    pub token: Option<String>,
}

impl Listen {
    /// Whether this address is reachable only from this machine.
    #[must_use]
    pub fn is_loopback(&self) -> bool {
        self.address.is_loopback()
    }

    /// The second door, where the configuration opens one: the address to bind
    /// and the token it demands.
    ///
    /// **The loopback door is opened unconditionally and is not described
    /// here** — it is the daemon's own port on its own machine, always
    /// present, always asking nothing. This answers the other question: is
    /// there a door onto the network, and what guards it.
    ///
    /// The pair travels together because a caller that could read the address
    /// without the token would be one line away from binding it unguarded.
    /// `resolve_listen` has already proved the token is there.
    #[must_use]
    pub fn remote_door(&self) -> Option<(std::net::IpAddr, &str)> {
        if self.is_loopback() {
            return None;
        }
        self.token.as_deref().map(|token| (self.address, token))
    }

    /// Whether a token is configured that no door demands.
    ///
    /// A token beside a loopback address guards nothing: there is no remote
    /// door, and the loopback door asks nothing by design. That is a setting
    /// doing nothing, which is the shape this project refuses to leave silent
    /// — the daemon says so at startup. It is not an error: an operator moving
    /// an address back to loopback for an afternoon should not have to delete
    /// their token to do it.
    #[must_use]
    pub fn token_guards_nothing(&self) -> bool {
        self.is_loopback() && self.token.is_some()
    }
}

impl Config {
    /// Resolve the listen address and the token, or say why neither can stand.
    ///
    /// **The refusal is the feature.** A daemon bound past loopback with no
    /// token hands every stored account to anyone who can reach the port, and
    /// nothing about a healthy `status` would say so. It names both keys,
    /// because an operator who set one is one key away from the posture they
    /// meant.
    pub fn resolve_listen(&self) -> Result<Listen, ProxyError> {
        let stated = self.listen.address.as_deref().unwrap_or(DEFAULT_LISTEN);
        let address: std::net::IpAddr = stated.parse().map_err(|_| {
            ProxyError::invalid_request(format!(
                "`listen.address = \"{stated}\"` is not an IP address. Write `127.0.0.1` for \
                 loopback only, or an address of this machine to serve others."
            ))
        })?;

        // A wildcard cannot be split into two doors, so it is refused rather
        // than bound. Measured: with `SO_REUSEADDR` the BSDs let `0.0.0.0:P`
        // and `127.0.0.1:P` both bind and hand a loopback connection to the
        // more specific socket, while Linux refuses the second bind outright.
        // Either way the operator gets a posture they did not choose — an
        // unguarded door on macOS by accident, a daemon that will not start on
        // Linux — and neither failure says which it is.
        if address.is_unspecified() {
            return Err(ProxyError::invalid_request(format!(
                "`listen.address = \"{stated}\"` is a wildcard, and this daemon opens two doors \
                 — `127.0.0.1` for local callers, which asks for no token, and the stated \
                 address, which demands one. A wildcard already covers `127.0.0.1`, so the two \
                 cannot both be bound: write the address other machines reach this one on."
            )));
        }

        let token = self.listen_token()?;
        if !address.is_loopback() && token.is_none() {
            return Err(ProxyError::invalid_request(format!(
                "`listen.address = \"{stated}\"` reaches past this machine and no token is \
                 configured, so every stored account would be served to anyone who can reach \
                 the port. Set `listen.token_file` (a 0600 file holding the secret) or \
                 `listen.token` — the token guards that door only, and `127.0.0.1` keeps \
                 asking for nothing — or bind `127.0.0.1` alone."
            )));
        }

        Ok(Listen { address, token })
    }

    /// The token, from whichever key states it.
    ///
    /// `token_file` wins where both are written, and the two disagreeing is
    /// refused rather than resolved: an operator with a stale `token` beside a
    /// live file has two answers and no way to tell which one the daemon took.
    fn listen_token(&self) -> Result<Option<String>, ProxyError> {
        let from_file = self
            .listen
            .token_file
            .as_deref()
            .map(read_token_file)
            .transpose()?;
        match (from_file, self.listen.token.as_deref()) {
            (Some(file), Some(_)) => Err(ProxyError::invalid_request(format!(
                "`listen.token_file` and `listen.token` are both set and this daemon cannot \
                 tell which one you meant. Remove one. (The file holds {} bytes.)",
                file.len()
            ))),
            (Some(file), None) => Ok(Some(file)),
            (None, Some(inline)) => Ok(Some(non_empty(inline, "listen.token")?)),
            (None, None) => Ok(None),
        }
    }
}

/// Read a token from a file, refusing one anybody else on the machine can read.
///
/// A secret in a readable file is not a secret, and the failure is silent: the
/// daemon comes up, the token works, and every other account on the box has
/// it. Refused by name instead, with the command that fixes it.
fn read_token_file(path: &std::path::Path) -> Result<String, ProxyError> {
    let raw = std::fs::read_to_string(path).map_err(|error| {
        ProxyError::invalid_request(format!(
            "could not read `listen.token_file` at {}: {error}",
            path.display()
        ))
    })?;

    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = std::fs::metadata(path)
            .map_err(|error| {
                ProxyError::invalid_request(format!(
                    "could not read the permissions of {}: {error}",
                    path.display()
                ))
            })?
            .permissions()
            .mode()
            & 0o777;
        if mode & 0o077 != 0 {
            return Err(ProxyError::invalid_request(format!(
                "`listen.token_file` at {} is mode {mode:04o}, readable by somebody other than \
                 you. A token anybody on this machine can read is not one: `chmod 600 {}`.",
                path.display(),
                path.display()
            )));
        }
    }

    non_empty(
        raw.trim(),
        &format!("listen.token_file ({})", path.display()),
    )
}

/// A token that is present but empty is a mistake, not a token.
fn non_empty(value: &str, key: &str) -> Result<String, ProxyError> {
    let trimmed = value.trim();
    if trimmed.is_empty() {
        return Err(ProxyError::invalid_request(format!(
            "`{key}` is empty. Write the secret, or remove the key to serve loopback with no \
             authentication."
        )));
    }
    // The auth-token value separates its parts with whitespace (api §1), so
    // a token holding any could never be presented whole: the daemon would
    // come up and refuse every caller. Refused here instead, by name.
    if trimmed.chars().any(char::is_whitespace) {
        return Err(ProxyError::invalid_request(format!(
            "`{key}` holds whitespace, which the auth-token value splits on, so no client \
             could present it. Write a token without spaces."
        )));
    }
    Ok(trimmed.to_owned())
}

/// One tier, resolved.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedTier {
    pub tier: &'static str,
    pub model: String,
    /// The account this tier's turns are served as, where the entry pinned
    /// one. `None` is the serving account — the meaning every bare-string
    /// entry has always had.
    pub account: Option<String>,
    /// Whether this came from `DEFAULT_TIERS` rather than the configuration.
    ///
    /// A default is this proxy's guess about an account it has not seen; a
    /// stated model is the operator's decision. The catalog is allowed to
    /// overrule the first and never the second.
    pub defaulted: bool,
    /// Why this tier cannot serve, where the catalog says it cannot.
    ///
    /// The model stays what the operator stated — the decision is theirs and
    /// is never overruled — and this carries the reason beside it. `None` is a
    /// tier that resolves, which includes every tier of a mapping nothing has
    /// checked against a catalog yet.
    ///
    /// A tier rather than a daemon-wide flag because the blast radius is the
    /// whole point: one retired model marks one tier, and the other three keep
    /// serving.
    pub missing: Option<String>,
    /// The effort the client starts this tier's model at, where the entry
    /// states one: a recognized level, checked at resolution. Delivered in
    /// the launch settings; never applied to a request here, where the
    /// ceiling is the only thing that touches effort.
    pub effort: Option<String>,
}

/// §2.2 — the per-model effort the client starts each tier's model at, as the
/// client's own `modelSettings` document.
///
/// Keyed by the id the client sends, which is the tier's upstream model: the
/// environment names it as the tier's default, and the client resolves the
/// alias before it looks the effort up. `None` where no tier states one, so
/// an empty policy adds no key to the document. Delivered beside the client
/// policy, never written to a file this proxy does not own.
pub fn model_settings(tiers: &[ResolvedTier]) -> Option<serde_json::Value> {
    let mut map = serde_json::Map::new();
    for tier in tiers {
        if let Some(effort) = &tier.effort {
            map.insert(
                tier.model.clone(),
                serde_json::json!({ "effortLevel": effort }),
            );
        }
    }
    if map.is_empty() {
        None
    } else {
        Some(serde_json::Value::Object(map))
    }
}

/// Two tiers on one model must agree on its effort, or state none.
///
/// The client keys effort by model, not by tier, so `opus` at `high` and
/// `fable` at `medium` on the same id would deliver one of the two and keep
/// quiet about it. Refused by name instead, here and at `tiers.set`.
pub fn check_effort_conflicts(tiers: &[ResolvedTier]) -> Result<(), ProxyError> {
    for (index, tier) in tiers.iter().enumerate() {
        let Some(effort) = &tier.effort else {
            continue;
        };
        if let Some(other) = tiers.iter().take(index).find(|other| {
            other.model == tier.model && other.effort.as_ref().is_some_and(|e| e != effort)
        }) {
            return Err(ProxyError::invalid_request(format!(
                "tiers `{}` and `{}` both map to `{}` with different efforts ({} and {}). \
                 The client keeps one effort per model, so give them the same one, or \
                 state it on one tier only.",
                other.tier,
                tier.tier,
                tier.model,
                other.effort.as_deref().unwrap_or_default(),
                effort
            )));
        }
    }
    Ok(())
}

/// Two tiers on one model must be served as one account.
///
/// A request carries the model id a tier resolves to rather than the tier's
/// name, so tiers sharing an id are one route and the first of them decides who
/// pays for every turn on it. A bare tier is the account serving turns, which a
/// switch moves, so it never agrees with a pin. Refused by name here and at
/// `tiers.set`: served, it would spend an account nobody pointed at the turn.
pub fn check_account_conflicts(tiers: &[ResolvedTier]) -> Result<(), ProxyError> {
    let named = |tier: &ResolvedTier| match &tier.account {
        Some(account) => format!("`{account}`"),
        None => "the account serving turns".to_owned(),
    };
    for (index, tier) in tiers.iter().enumerate() {
        if let Some(other) = tiers
            .iter()
            .take(index)
            .find(|other| other.model == tier.model && other.account != tier.account)
        {
            return Err(ProxyError::invalid_request(format!(
                "tiers `{}` and `{}` both map to `{}` but are served as different accounts \
                 ({} and {}). A request carries a model id rather than a tier name, so nothing \
                 says which of them a turn belongs to. Give one of the tiers another model, or \
                 serve both as the same account.",
                other.tier,
                tier.tier,
                tier.model,
                named(other),
                named(tier)
            )));
        }
    }
    Ok(())
}

/// What each tier maps to when the configuration says nothing.
///
/// Stated rather than required. Demanding all four made the first run fail on a
/// file the operator had not written yet, and the concern it answered — that a
/// defaulted mapping hides which model serves background and summarization
/// traffic — is met better by `status`, which prints the mapping in use
/// whether or not it was written down.
///
/// `WebFetch` runs on the haiku tier, so a defaulted haiku is the one that most
/// needs to exist: unmapped, it breaks in a way that looks unrelated.
///
/// These are model ids, so they go stale. A default naming a retired model is
/// refused at startup by catalog validation, with the error saying what exists.
/// One effort name, or an error naming every value that would have worked.
///
/// An unrecognized value is an error rather than a silent fallback: an operator
/// who wrote `effort = "cheap"` meant to cap their spending, and quietly
/// ignoring it spends their quota at full rate.
/// What a `[profiles]` table must satisfy before a daemon starts on it.
///
/// Every refusal names the entry, because the operator's next move is to edit
/// one line of a file they can see.
pub fn validate_profiles(profiles: &BTreeMap<String, ProfileConfig>) -> Result<(), ProxyError> {
    let mut seen: BTreeMap<(&str, Option<&std::path::Path>), &str> = BTreeMap::new();

    for (name, profile) in profiles {
        if name.trim().is_empty() {
            return Err(ProxyError::invalid_request(
                "a profile name cannot be empty: it is what `accounts use` takes.".to_owned(),
            ));
        }

        if let Some(path) = &profile.path {
            // A tilde is the shell's, not ours. Expanding it here would make
            // one spelling of a path work and another fail, and for Claude on
            // macOS the spelling is part of the identity (§8.4).
            if path.to_string_lossy().starts_with('~') {
                return Err(ProxyError::invalid_request(format!(
                    "`profiles.{name}.path` starts with `~`, which nothing here expands. \
                     Write the path out in full."
                )));
            }
            if !path.is_absolute() {
                return Err(ProxyError::invalid_request(format!(
                    "`profiles.{name}.path` is relative. A profile is found from a daemon \
                     whose working directory is not the operator's, so it must be absolute."
                )));
            }
        }

        // Two names for one directory would report one account twice, and
        // `accounts use` would offer a choice that changes nothing.
        let key = (profile.provider.as_str(), profile.path.as_deref());
        if let Some(first) = seen.insert(key, name) {
            return Err(ProxyError::invalid_request(format!(
                "`profiles.{name}` and `profiles.{first}` are the same profile. \
                 One directory holds one grant, so it is one account."
            )));
        }
    }

    Ok(())
}

pub fn parse_effort(effort: &str) -> Result<proxenos_core::responses::Effort, ProxyError> {
    proxenos_core::responses::Effort::parse(effort).ok_or_else(|| {
        ProxyError::invalid_request(format!(
            "`{effort}` is not a recognized effort. \
             One of: none, minimal, low, medium, high, xhigh, max, ultra."
        ))
    })
}

/// The levels Claude Code takes as a model's `effortLevel` (and as
/// `--effort`), which is where a tier's effort is delivered (§2.2). A level
/// the backend has and the client does not (none, minimal, ultra) would
/// reach the client as a setting it refuses ("unrecognized effortLevel",
/// Claude Code 2.1.270), so the tier would start at nothing it named.
pub const CLIENT_EFFORTS: [&str; 5] = ["low", "medium", "high", "xhigh", "max"];

/// A tier's effort: one of the client's own levels.
pub fn parse_client_effort(effort: &str) -> Result<(), ProxyError> {
    if CLIENT_EFFORTS.contains(&effort) {
        return Ok(());
    }
    let why = if effort == "ultracode" {
        " `ultracode` is a mode the client turns on for a session with /effort, \
         not a level a model starts at; it runs at xhigh."
    } else {
        ""
    };
    Err(ProxyError::invalid_request(format!(
        "`{effort}` is not an effort the client starts a model at. \
         One of: low, medium, high, xhigh, max.{why}"
    )))
}

/// The four tier names, in the order they are reported.
///
/// Named once so an error can list them rather than describing them.
pub const TIER_NAMES: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

/// Each tier's shipped models, newest generation first, with the tiers ordered
/// from the top down. The head of each list is the default; the rest is where
/// a defaulted tier falls back to when an account's catalog lacks it.
const DEFAULT_TIERS: [(&str, &[&str]); 4] = [
    ("fable", &["gpt-6.3-astra", "gpt-6.2-astra", "gpt-6-astra"]),
    (
        "opus",
        &["gpt-6.2-sol", "gpt-6.1-sol", "gpt-6-sol", "gpt-5.6-sol"],
    ),
    ("sonnet", &["gpt-6.1-terra", "gpt-5.6-terra"]),
    ("haiku", &["gpt-6-luna", "gpt-5.6-luna"]),
];

/// Where a defaulted tier falls back to, in order: its own earlier
/// generations, then every tier below it, then the oldest model every account
/// has been seen to list.
pub fn default_candidates(tier: &str) -> impl Iterator<Item = &'static str> {
    DEFAULT_TIERS
        .iter()
        .skip_while(move |(name, _)| *name != tier)
        .flat_map(|(_, models)| models.iter().copied())
        .chain(["gpt-5.5"])
}

impl Tiers {
    /// Whether this table states a model for one tier, by name.
    pub fn states(&self, tier: &str) -> bool {
        match tier {
            "opus" => self.opus.is_some(),
            "sonnet" => self.sonnet.is_some(),
            "haiku" => self.haiku.is_some(),
            "fable" => self.fable.is_some(),
            _ => false,
        }
    }

    /// Resolve all four, defaulting the ones the configuration left out.
    ///
    /// A value that is present but blank is refused rather than defaulted. An
    /// omission is someone accepting the shipped answer; a blank is a mistake,
    /// and quietly replacing it would hide the mistake instead of naming it.
    pub fn resolve(
        &self,
        cross_account: CrossAccountTiers,
    ) -> Result<Vec<ResolvedTier>, ProxyError> {
        let entries = [
            ("opus", &self.opus),
            ("sonnet", &self.sonnet),
            ("haiku", &self.haiku),
            ("fable", &self.fable),
        ];

        let blank: Vec<&str> = entries
            .iter()
            .filter(|(_, value)| {
                value.as_ref().is_some_and(|value| {
                    value.model().trim().is_empty()
                        || value
                            .account()
                            .is_some_and(|account| account.trim().is_empty())
                        || value
                            .effort()
                            .is_some_and(|effort| effort.trim().is_empty())
                })
            })
            .map(|(tier, _)| *tier)
            .collect();

        if !blank.is_empty() {
            return Err(ProxyError::invalid_request(format!(
                "these tiers are mapped to an empty value: {}. Give each a model id, \
                 or remove the line to take the default.",
                blank.join(", ")
            )));
        }

        // The consent gate, before anything else about the entry is
        // considered. Falling back to the serving account instead would spend
        // the wrong account's quota invisibly, which is the exact failure the
        // gate exists to prevent.
        if cross_account == CrossAccountTiers::Refused
            && let Some((tier, value)) = entries
                .iter()
                .filter_map(|(tier, value)| value.as_ref().map(|value| (*tier, value)))
                .find(|(_, value)| value.account().is_some())
        {
            return Err(ProxyError::invalid_request(format!(
                "tier `{tier}` names account `{}`, which routes this client's traffic \
                 across accounts. That is a decision the operator owns: set \
                 `cross_account_tiers = true` in config.toml to permit it.",
                value.account().unwrap_or_default()
            )));
        }

        // An effort is checked where it is read, naming the tier: written
        // `effort = "cheap"`, the operator meant something, and a daemon that
        // started anyway would deliver nothing and say nothing.
        for (tier, value) in &entries {
            if let Some(effort) = value.as_ref().and_then(|value| value.effort()) {
                parse_client_effort(effort).map_err(|error| {
                    ProxyError::invalid_request(format!("tier `{tier}`: {}", error.message))
                })?;
            }
        }

        let resolved: Vec<ResolvedTier> = entries
            .iter()
            .map(|(tier, value)| ResolvedTier {
                tier,
                defaulted: value.is_none(),
                effort: value
                    .as_ref()
                    .and_then(|value| value.effort())
                    .map(str::to_owned),
                // Nothing has met a catalog yet. Marking is what the catalog
                // does to a resolved mapping, not something resolution knows.
                missing: None,
                account: value
                    .as_ref()
                    .and_then(|value| value.account())
                    .map(str::to_owned),
                model: value.as_ref().map_or_else(
                    || {
                        DEFAULT_TIERS
                            .iter()
                            .find(|(name, _)| name == tier)
                            .and_then(|(_, models)| models.first())
                            .map_or_else(String::new, |model| (*model).to_owned())
                    },
                    |value| value.model().to_owned(),
                ),
            })
            .collect();

        check_effort_conflicts(&resolved)?;
        check_account_conflicts(&resolved)?;

        // §7.2 — a `[1m]` marker makes the client believe it has roughly four
        // times the headroom it has, and auto-compaction would never fire
        // before the window overran.
        if let Some(marked) = resolved.iter().find(|tier| tier.model.contains("[1m]")) {
            return Err(ProxyError::invalid_request(format!(
                "tier `{}` maps to `{}`, which carries a [1m] marker: the client \
                 would assume a million-token window and never compact in time",
                marked.tier, marked.model
            )));
        }

        Ok(resolved)
    }
}
