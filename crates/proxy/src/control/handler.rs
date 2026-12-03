//! What the control socket's methods actually do.
//!
//! The daemon holds authoritative state and every front-end is a client of this
//! interface. The CLI has no privileged path of its own, so a second front-end
//! needs no new daemon work.

use crate::auth::authorize::Authorizer;
use crate::auth::store::AccountStore;
use crate::error::ProxyError;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;

/// The range the client accepts for `CLAUDE_CODE_AUTO_COMPACT_WINDOW`.
///
/// Read from the client, not chosen here: it answers anything else with
/// "Expected 'auto' or 100k–1M tokens", and the settings key of the same
/// meaning is declared to discard an out-of-range value silently. Both ends
/// matter — a small model can fall under the floor, and a large window with a
/// low `upstream.effective_window_percent` can too.
const COMPACT_WINDOW_FLOOR: u64 = 100_000;
const COMPACT_WINDOW_CEILING: u64 = 1_000_000;

/// Everything the methods read.
#[derive(Clone)]
pub struct ControlState {
    pub port: u16,
    /// Whether the supervisor of §2.6 is what started this process, decided
    /// once at startup and carried rather than re-read.
    ///
    /// Carried because the honest answer is not always in this process's
    /// environment: launchd names the job it started, and systemd names
    /// nothing, so Linux is settled by asking the manager — I/O, which belongs
    /// where the daemon already does its startup I/O and not in a status
    /// handler that answers on every call. `None` where nothing established
    /// it, which a renderer prints as silence rather than "not supervised".
    pub supervised: Option<bool>,
    /// The live policy: the tier mapping and the effort ceiling, shared with
    /// the ingress so a change here moves what routes turns rather than only
    /// what this socket reports.
    pub policy: Arc<crate::policy::Policy>,
    pub catalog: Arc<crate::catalog::CatalogSource>,
    pub credentials: Arc<dyn AccountStore>,
    /// The same switches the ingress path reads, so starting a capture here
    /// changes what the next turn does.
    pub capture: Arc<crate::recorder::Switches>,
    /// The same store the ingress path writes to, so this reports the quota as
    /// of the last turn rather than a figure of its own.
    pub usage: Arc<crate::usage::UsageStore>,
    /// What the backend last said about a credential it refused, per account.
    ///
    /// The same store the turn path writes to, so a refusal that arrived on
    /// somebody's turn is what this socket reports (§8.4).
    pub refusals: Arc<crate::auth::refusals::Refusals>,
    /// The authorization flow, if one is running. Held here because there is
    /// exactly one callback port and every front-end shares it.
    /// The configuration this daemon started from.
    ///
    /// What this daemon started from, kept as the answer of last resort:
    /// nothing here routes a turn by itself, and a change meant to outlive the
    /// process belongs in the file where the comments explaining it live. What
    /// this socket can move on a running daemon it moves through `policy` and
    /// through the store, not by replacing this — `config.reload` re-reads the
    /// file and applies the parts that can move, and this stays the
    /// configuration a file that no longer parses falls back to.
    ///
    /// Held whole rather than as the two slices that were needed first. An
    /// account's tier mapping has to be resolved against the shared tables at
    /// the moment a switch happens, so the shared tables have to be here.
    pub config: Arc<crate::config::Config>,
    /// The stop signal the daemon's own run loop waits on. Shared, so asking
    /// here moves the process rather than only answering about it.
    pub shutdown: Arc<crate::daemon::Shutdown>,
    /// The grant, for the two things this socket reports about it: whether it
    /// has been refused, and the token a quota request is made with. `None`
    /// where the daemon holds no credentials at all.
    pub tokens: Option<Arc<crate::auth::grants::Grants>>,
    pub usage_endpoint: String,
    /// Where the second provider states quota. Separate because it is a
    /// different endpoint answering in a different shape (§8.4).
    pub anthropic_usage_endpoint: String,
    /// Where the second provider states an account's plan, beside its quota.
    pub anthropic_profile_endpoint: String,
    /// The live conversations. A switch has to reach them: a conduit fixes its
    /// account on the connection at dial and reuses it for the conversation's
    /// life, so a session left alone keeps being served as the account it
    /// started on.
    pub sessions: Arc<crate::session::SessionStore>,
    /// Where a persisted change is written. `None` in tests, which must never
    /// touch an operator's file.
    pub config_path: Option<std::path::PathBuf>,
}

/// Dispatch one method.
pub async fn dispatch(
    state: &ControlState,
    method: &str,
    params: Option<&Value>,
) -> Result<Value, ProxyError> {
    match method {
        "status" => Ok(status(state)),
        // §2.2 — the same `{"account": name}` the environment takes, and for
        // the same reason: a launch reads this list to decide whether the id
        // it was given has a long-context variant, and the menu that answers
        // that is the serving account's (§9.1).
        "models" => models(state, params).await,
        "tiers" => tiers(state, params),
        // Two halves, because the client has two configuration surfaces and
        // only one of them is the environment. `variables` keeps the shape it
        // has always had; `settings` is additive, and **always present** — an
        // empty object where there is no policy. Absence is reserved for a
        // daemon that predates this, which is the ordinary state after an
        // upgrade that has not restarted anything.
        "env" => {
            // One listing for both halves. On a machine serving from a
            // borrowed profile every listing is a keychain read, so a method
            // that asks twice pays twice (§8.4).
            let accounts = state.credentials.accounts().unwrap_or_default();
            // §2.2 — whose environment this is. `exec --account` decides who
            // serves every turn of the session it starts (§2.3), so the
            // environment it hands the client has to be that account's, not
            // the selection's.
            let named = named_account(params, &accounts)?;
            let tiers = launch_mapping(state, &accounts, named.as_deref())?;
            // §7.0/§7.2 — the window comes from the account that will serve
            // this session's turns, not the one in force. A session tagged
            // onto another account (`exec --account`) resolves its tier ids
            // there, and their windows live in that account's catalog; read
            // against the serving account's list they are not found and the
            // stated window is dropped, leaving the client on its 200,000
            // assumption. `models` already reads the named account's catalog
            // (§7.0); the launch environment now reads the same one. Taken
            // before `serving` consumes `named`.
            let catalog = catalog_for(state, &accounts, named.as_deref()).await;
            let serving = named.or_else(|| serving_name_of(&accounts));
            let mut settings = state.config.client.settings(any_tier_translates(
                &tiers,
                &accounts,
                serving.as_deref(),
            ));
            // §2.2 — each tier's own effort, keyed by the model the client
            // will name; no key where no tier states one.
            if let Some(per_model) = crate::config::model_settings(&tiers) {
                settings.insert("modelSettings".to_owned(), per_model);
            }
            Ok(json!({
                "variables": environment(state, &accounts, &tiers, serving.as_deref(), &catalog),
                "settings": settings,
            }))
        }
        "usage" => Ok(usage(state)),
        // §3 — the providers' own incidents, as their status pages state
        // them; the same list `usage` carries, on its own for a reader that
        // wants nothing else.
        "incidents" => Ok(state.usage.incidents().to_json()),
        "accounts.remove" => remove_account(state, params).await,
        "accounts" => accounts(state),
        "accounts.select" => select_account(state, params).await,
        "accounts.rename" => rename_account(state, params),
        "record.start" => {
            // Defaulting to ingress is the safe default and the documented
            // one: it is the mode that needs no credentials and spends
            // nothing. Starting an upstream capture has to be asked for by
            // name, because it bills every turn that follows.
            let requested = params
                .and_then(|params| params.get("mode"))
                .and_then(Value::as_str)
                .unwrap_or("ingress");
            let mode = match requested {
                "ingress" => crate::recorder::Mode::Ingress,
                "upstream" => crate::recorder::Mode::Upstream,
                other => {
                    return Err(ProxyError::invalid_request(format!(
                        "unknown capture mode `{other}`; expected `ingress` or `upstream`"
                    )));
                }
            };
            state.capture.start(mode);
            Ok(json!({ "recording": true, "mode": requested }))
        }
        // Answers, then goes. The release happens after this response is
        // written — see `Shutdown`. Under a supervisor this is how a running
        // daemon is replaced by the build on disk.
        "shutdown" => {
            state.shutdown.request();
            Ok(json!({ "stopping": true, "version": version() }))
        }
        "record.stop" => {
            state.capture.stop();
            Ok(json!({ "recording": false }))
        }
        "config.reload" => reload_config(state),
        "tiers.set" => set_tiers(state, params),
        "effort.set" => set_effort(state, params),
        "cross_account_tiers.set" => set_cross_account(state, params),
        "usage.refresh" => refresh_usage(state).await,
        "usage.record" => record_usage(state, params),
        // Answers, then goes, exactly as `shutdown` does: the new binary is
        // in place by the time the answer is written, and the supervisor
        // starts it when this process is gone.
        "update" => update(state, params).await,
        "doctor" => Err(ProxyError::invalid_request(format!(
            "`{method}` is not implemented yet"
        ))),
        other => Err(ProxyError::not_found(format!("unknown method `{other}`"))),
    }
}

/// §3 `update` — replace this daemon's binary with a published release, then
/// stop so the supervisor starts the new one.
///
/// Every refusal is decided before anything is downloaded, and a failure after
/// that leaves the installed binary as it was. Only once the new file is in
/// place is the stop requested, and the process goes after this answer is
/// written, the way `shutdown` does.
async fn update(state: &ControlState, params: Option<&Value>) -> Result<Value, ProxyError> {
    use crate::update;

    let requested = update::requested_version(params)?;
    if state.shutdown.requested() {
        return Err(ProxyError::invalid_request(
            "this daemon is already stopping; ask the one that replaces it",
        ));
    }

    let executable = std::env::current_exe()
        .and_then(std::fs::canonicalize)
        .map_err(|error| {
            ProxyError::invalid_request(format!("could not find this daemon's own binary: {error}"))
        })?;
    let bin_dir = update::bin_dir(
        std::env::var_os("HOME")
            .map(std::path::PathBuf::from)
            .as_deref(),
        std::env::var_os(update::BIN_DIR_VAR)
            .map(std::path::PathBuf::from)
            .as_deref(),
    )
    // Resolved like the executable, so a home reached through a symlink
    // compares as the directory it is.
    .map(|dir| std::fs::canonicalize(&dir).unwrap_or(dir));
    let target = update::target();
    if let Some(refused) = update::refusal(&update::Situation {
        requested: &requested,
        running: version(),
        supervised: state.supervised,
        executable: &executable,
        bin_dir: bin_dir.as_deref(),
        target,
    }) {
        return Err(ProxyError::invalid_request(refused));
    }
    let Some(target) = target else {
        return Err(ProxyError::invalid_request(
            "no release binary is published for this platform",
        ));
    };
    let Some(_running) = update::Running::claim() else {
        return Err(ProxyError::invalid_request(
            "an update is already running on this daemon",
        ));
    };

    let base = std::env::var(update::RELEASES_VAR)
        .ok()
        .filter(|base| !base.is_empty())
        .unwrap_or_else(|| update::RELEASES.to_owned());
    let client = reqwest::Client::builder()
        .connect_timeout(std::time::Duration::from_secs(30))
        .timeout(std::time::Duration::from_secs(300))
        .build()
        .map_err(|error| {
            ProxyError::invalid_request(format!("could not build a client: {error}"))
        })?;
    let work = std::env::temp_dir().join(format!("proxenos-update-{}", uuid::Uuid::new_v4()));
    std::fs::create_dir_all(&work).map_err(|error| {
        ProxyError::invalid_request(format!("could not create {}: {error}", work.display()))
    })?;

    let installed = match update::fetch(&client, &base, &requested, target, &work).await {
        Ok(downloaded) => update::install(&downloaded, &executable, &requested),
        Err(error) => Err(error),
    };
    let _ = std::fs::remove_dir_all(&work);
    let to = installed?;

    tracing::info!(from = version(), %to, path = %executable.display(), "updated; stopping so the supervisor starts the new binary");
    state.shutdown.request();
    Ok(json!({
        "from": version(),
        "to": to,
        "path": executable.display().to_string(),
        "restarting": true,
    }))
}

/// Whether any tier's turns translate (§9.1), which is what the client-policy
/// default turns on: the denied skill documents the second provider's API, the
/// wrong reference only where turns are translated away from it.
///
/// An empty mapping answers `true`, keeping a daemon with nothing mapped on
/// the policy it had before the relay existed.
///
/// `serving` is the account the turns would be made as where a caller named
/// one, and `None` is the selection — the fallback every unpinned tier has
/// always taken.
fn any_tier_translates(
    tiers: &[crate::config::ResolvedTier],
    accounts: &[crate::auth::store::Account],
    serving: Option<&str>,
) -> bool {
    if tiers.is_empty() {
        return true;
    }
    tiers
        .iter()
        .any(|tier| !crate::upstream::relay::relays(accounts, tier.account.as_deref().or(serving)))
}

/// The account a method was asked about, checked against the store.
///
/// A name with nothing behind it is refused rather than falling through to
/// whoever is selected: the caller asked about one account, and answering
/// about another is the failure `exec --account` already refuses at launch
/// (§2.3).
fn named_account(
    params: Option<&Value>,
    accounts: &[crate::auth::store::Account],
) -> Result<Option<String>, ProxyError> {
    let Some(name) = params
        .and_then(|params| params.get("account"))
        .and_then(Value::as_str)
    else {
        return Ok(None);
    };
    if !accounts.iter().any(|account| account.name == name) {
        return Err(ProxyError::invalid_request(format!(
            "`{name}` names no stored account; this daemon holds {}",
            accounts
                .iter()
                .map(|account| format!("`{}`", account.name))
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }
    Ok(Some(name.to_owned()))
}

/// The tier mapping a session served as this account would run on.
///
/// The mapping in force is the serving account's, resolved when it was
/// selected and moved since by anything `tiers.set` did — so it is the answer
/// for the selection and for a caller naming it. Any other account is resolved
/// from the configuration instead, through the same two functions
/// `accounts.select` resolves it with, because nothing has ever put that
/// account's mapping in force to be read.
fn launch_mapping(
    state: &ControlState,
    accounts: &[crate::auth::store::Account],
    named: Option<&str>,
) -> Result<Vec<crate::config::ResolvedTier>, ProxyError> {
    let snapshot = state.policy.get();
    let in_force = || snapshot.tiers().to_vec();
    let Some(named) = named else {
        return Ok(in_force());
    };
    if serving_name_of(accounts).as_deref() == Some(named) {
        return Ok(in_force());
    }
    configuration(state)
        .tiers_for(Some(named))
        .resolve(snapshot.cross_account())
}

/// The name the store files the selected account under.
///
/// The name rather than the account id: an account section is keyed by it, and
/// a key account has no id at all.
fn serving_name_of(accounts: &[crate::auth::store::Account]) -> Option<String> {
    accounts
        .iter()
        .find(|account| account.selected)
        .map(|account| account.name.clone())
}

/// This binary's version, reported so a caller can see whether the daemon
/// answering it is the same build it was invoked from. One file is both, and
/// replacing it on disk does not restart what is already running — so the
/// string carries a build id, and two builds of one version number differ
/// (`crate::version`).
fn version() -> &'static str {
    crate::version::build()
}

/// Minted once, when this process starts.
///
/// A stop is observed by watching what answers afterwards, and "it went" cannot
/// be read from a socket falling silent: a supervisor that restarts inside the
/// first poll never leaves a gap, and one that throttles respawns leaves a gap
/// far longer than anything worth waiting for. Both make absence a statement
/// about timing rather than about the daemon. This changes exactly when the
/// process does, so the same observation holds either way.
static INSTANCE: std::sync::LazyLock<String> =
    std::sync::LazyLock::new(|| uuid::Uuid::new_v4().to_string());

fn status(state: &ControlState) -> Value {
    let stored = state.credentials.accounts().unwrap_or_default();
    let catalog = state.catalog.current();
    let serving = stored.iter().find(|account| account.selected);
    let authenticated = match serving {
        Some(account) => {
            // Two sources know the plan, and they can disagree. The backend
            // reports it on every turn; the grant reports what it was when the
            // operator last authenticated and is never updated unless a refresh
            // happens to return a new id token. The live one wins, and which
            // one answered is said out loud — a plan read to explain an
            // entitlement refusal is worth nothing if its age is unknown.
            //
            // A key has neither source. It reports no plan rather than a
            // plausible one, the same as every other field a grant carries and
            // it does not.
            let (plan, source) = match state.usage.latest().and_then(|latest| latest.plan) {
                Some(plan) => (Some(plan), Some("backend")),
                // Null rather than `grant` where there is no grant: naming a
                // source that does not exist for this account attributes a
                // missing figure to something that was never asked.
                None => match account.plan.clone() {
                    Some(plan) => (Some(plan), Some("grant")),
                    None => (None, None),
                },
            };

            json!({
                // Connected means there is a credential to spend, whichever
                // kind it is. Reading the grant alone reported a daemon that
                // could serve every turn as not connected, and advised a login
                // that would not have helped.
                "connected": true,
                // A grant the backend has refused is terminal: every turn after
                // it fails, and nothing else here would say so — `connected`
                // stays true because the credential is still there and still
                // readable. A front-end that could not tell would show a
                // healthy provider while every dispatch failed. Asked only of a
                // grant: the reader finds no grant behind a key and would call
                // every key dead, and a key the backend refuses is `refused`.
                "dead": account.kind == "grant"
                    && state.tokens.as_ref().is_some_and(|tokens| tokens.is_dead()),
                // What this daemon calls the account, and what the backend
                // calls it. The first is what selects it; the second is what
                // appears on a request.
                "account": account.name.clone(),
                // Where that account was read from, for one this daemon does
                // not hold. A name is the operator's label; this is the thing
                // they can go and look at (§8.4).
                "source": account.source.clone(),
                // Said here as well as on the row, because `status` is what a
                // front-end reads and the consequence is turns billed to an
                // account nobody pointed at them.
                "identity_changed": account.identity_changed,
                // What it authenticates with, because that decides which
                // endpoint it is spent against and what it can be asked for.
                "kind": account.kind,
                // The other half of that decision: which provider's endpoint.
                "provider": account.provider,
                "account_id": account.account_id.clone(),
                // Reported, never acted on. Null where neither source said
                // anything: a defaulted plan would either explain away a
                // refusal that has another cause or deny one that is real.
                "plan": plan,
                "plan_source": source,
                "email": account.email.clone(),
                "expires_at": account.expires_at,
                // What the backend last said about this credential, if it
                // refused one. Distinct from `dead`, which is this side
                // failing to read or spend the grant at all: this one is a
                // credential that was read, sent, and turned away (§8.4).
                //
                // Null where there is none, and a reader has to treat that as
                // absent: the row it came from omits the key entirely, and one
                // that took `null` for a refusal reported every healthy
                // account as refused.
                "refused": state.refusals.get(&account.name),
                // When the operator has to sign in to the owning program
                // again, where that is known at all. Null on a Codex profile
                // and on a key, which record nothing equivalent (§8.4).
                "login_expires_at": account.login_expires_at,
                // Every stored account, so the answer that says a connection
                // exists also says what else could serve one. Present and
                // empty rather than absent.
                "accounts": &stored,
            })
        }
        // Present and empty rather than absent, on the answer a front-end most
        // wants it on: nothing is connected, and these are the accounts it
        // could connect as.
        None => json!({ "connected": false, "accounts": &stored }),
    };

    json!({
        "port": state.port,
        "base_url": format!("http://127.0.0.1:{}", state.port),
        "auth": authenticated,
        "tiers": tier_map(state),
        // The ceiling, because a capped turn SUCCEEDS. It is simply shallower
        // than it was asked to be, and nothing else anywhere would ever mention
        // that every request a front-end makes is being capped. Null means no
        // ceiling, which is not the same as a ceiling at the highest value.
        "effort_ceiling": state
            .policy
            .get()
            .effort_ceiling()
            .and_then(|effort| serde_json::to_value(effort).ok()),
        // Mapped models the catalog knows but withholds. These pass validation,
        // so without this nothing would ever mention that a tier points at a
        // model the backend does not offer. Present and empty rather than
        // absent, so "nothing withheld" is distinguishable from "not reported".
        "unlisted_tiers": catalog.unlisted(&mapped_models(state, &stored)),
        // Tiers whose stated model this account's catalog does not carry.
        // These do not stop the daemon and are not substituted — the model is
        // the operator's decision — so without this nothing would say that a
        // tier is up but refusing every turn. Present and empty rather than
        // absent, so "nothing missing" is distinguishable from "not reported".
        "missing_tiers": missing_tiers(state),
        // Whether a tier may pin another account (§7.1). Reported so a
        // front-end knows before it asks, rather than learning from the
        // refusal; the flag is always persisted, so this is what the file
        // says as much as what the daemon holds.
        "cross_account_tiers": cross_account_permitted(state),
        // Whether the catalog is the backend's or the fallback list. A caller
        // that cannot tell would report an unvalidated mapping as a validated
        // one.
        "catalog_authoritative": catalog.authoritative,
        // §9.1 — the fetched catalog is not a relay-serving daemon's menu at
        // all; its list is the curated one, and the renderer says that
        // instead of reporting a validation that was never owed.
        "catalog_curated": serving_account_relays(&stored),
        // Whether the list describes the account now serving turns. A switch
        // asks for it again, but best effort: a failed fetch keeps the list
        // already in force rather than withdrawing models the account has, so
        // it can still be the previous account's menu — and presenting that as
        // this one's would deny models this account has and offer models it
        // does not.
        "catalog_stale": catalog.is_stale_for(serving_account(&stored).as_deref()),
        "catalog_account": catalog.fetched_for.clone(),
        // Every method this build answers. A front-end that needs one has to
        // establish it is there, and §12 forbids inferring that from the
        // version: comparing versions forces a policy about which differences
        // matter and gets it wrong for a patched build or a forgotten bump.
        // Without this the only thing to compare was the version, so that is
        // what callers did. Present and empty is impossible — a daemon that
        // answered this call answers `status` — so absence means a build older
        // than the field, and a caller reading none should ask and read the
        // refusal rather than assume.
        "methods": crate::control::protocol::METHODS,
        // The build actually serving this socket, which is not necessarily the
        // build the caller was invoked from.
        "version": version(),
        // This process, as distinct from any other that serves the same socket.
        "instance": &*INSTANCE,
        // The process serving it, so `status` names what `stop`, `supervisor`
        // and `start` all talk about.
        "pid": std::process::id(),
        // Whether the supervisor of §2.6 is what started it. Null where this
        // side cannot tell, which a renderer reports as silence: "not
        // supervised" is a claim, and a platform with no supervisor here has
        // no standing to make it.
        "supervised": state.supervised,
        // Policy this daemon publishes for whoever starts the client. Reported
        // under the configuration's own key names, because the person reading
        // this arrived holding "Skill execution blocked by permission rules" —
        // a message that names nobody — and what they need next is the key that
        // undoes it.
        "client": {
            // The list a launch would actually apply, not the raw key: a
            // reader chasing "Skill execution blocked" needs the rule in
            // force, and an all-relay mapping has no default deny in force.
            "deny_skills": state
                .config
                .client
                .effective_deny_skills(any_tier_translates(
                    state.policy.get().tiers(),
                    &stored,
                    None,
                )),
            "disable_connectors": state.config.client.disable_connectors,
            "disable_remote_control": state.config.client.disable_remote_control,
        },
        "recording": state.capture.any(),
    })
}

async fn models(state: &ControlState, params: Option<&Value>) -> Result<Value, ProxyError> {
    let stored = state.credentials.accounts().unwrap_or_default();
    // Whose menu this is. A name the store does not hold is refused rather
    // than answered about the selection, the same as `env` (§2.2).
    let named = named_account(params, &stored)?;

    // §9.1 — an account on the second provider is not on the fetched
    // catalog's menu at all. Its list is the curated one, and the payload
    // says curated so no renderer presents it as a fetch that failed.
    if crate::upstream::relay::relays(&stored, named.as_deref()) {
        let catalog = crate::catalog::Catalog::relay();
        let entries: Vec<Value> = catalog
            .selectable()
            .iter()
            .map(|model| {
                json!({
                    "id": model.id,
                    "context_window": model.context_window,
                    "effective_window": model.effective_window(),
                })
            })
            .collect();

        return Ok(json!({
            "models": entries,
            "authoritative": false,
            "curated": true,
            // Whose list this is. The renderer names it, and naming it from
            // the payload keeps the answer with the account it came from.
            "provider": provider_of(&stored, named.as_deref()),
            "stale": false,
        }));
    }

    let asked = account_id_of(&stored, named.as_deref());
    let catalog = catalog_for(state, &stored, named.as_deref()).await;
    let entries: Vec<Value> = catalog
        .selectable()
        .iter()
        .map(|model| {
            json!({
                "id": model.id,
                // Null rather than a number where the window is unknown. A
                // figure here would be invented, and §7.0 forbids that.
                "context_window": model.context_window,
                "effective_window": model.effective_window(),
            })
        })
        .collect();

    Ok(json!({
        "models": entries,
        "authoritative": catalog.authoritative,
        // The catalog is one account's menu (§7.0), so a list fetched for
        // somebody else is stale for whoever this was asked about — the
        // account a launch names as readily as the selection.
        "stale": catalog.is_stale_for(asked.as_deref()),
    }))
}

fn tiers(state: &ControlState, params: Option<&Value>) -> Result<Value, ProxyError> {
    let stored = state.credentials.accounts().unwrap_or_default();
    let named = named_account(params, &stored)?;
    // §7.1 — another account's mapping is its own section of the file,
    // resolved the way a switch to it would resolve it, and read from the
    // file so a `tiers.set` made for it since the daemon started is seen.
    // Its `missing_tiers` are a question for that account's catalog, which
    // is not in force here, so the answer carries none rather than the
    // serving account's.
    if let Some(name) = named
        && !stored
            .iter()
            .any(|account| account.selected && account.name == name)
    {
        let config = config_on_disk(state)?;
        let resolved = config
            .tiers_for(Some(&name))
            .resolve(config.cross_account_policy())?;
        return Ok(json!({
            "tiers": tier_map_of(&resolved),
            "account": name,
            "cross_account_tiers": cross_account_permitted(state),
        }));
    }
    Ok(json!({
        "tiers": tier_map(state),
        "missing_tiers": missing_tiers(state),
        "cross_account_tiers": cross_account_permitted(state),
    }))
}

fn cross_account_permitted(state: &ControlState) -> bool {
    state.policy.get().cross_account() == crate::config::CrossAccountTiers::Permitted
}

/// Every model a tier points at, once each.
fn mapped_models(state: &ControlState, accounts: &[crate::auth::store::Account]) -> Vec<String> {
    // Relayed tiers excluded, for the reason validation excludes them: the
    // catalog is the first provider's menu (§9.1), so it has nothing to say
    // about whether an id on the other provider is offered or withheld.
    crate::upstream::relay::validated_models(accounts, state.policy.get().tiers())
        .into_iter()
        .collect::<std::collections::BTreeSet<_>>()
        .into_iter()
        .collect()
}

/// The tiers the catalog in force cannot serve, by name.
///
/// Names rather than reasons: the reason is a whole sentence naming every
/// model the account does have, and a table cell is not where an operator
/// reads one. A turn on the tier is refused with the reason itself.
fn missing_tiers(state: &ControlState) -> Vec<&'static str> {
    state
        .policy
        .get()
        .tiers()
        .iter()
        .filter(|tier| tier.missing.is_some())
        .map(|tier| tier.tier)
        .collect()
}

fn tier_map(state: &ControlState) -> Value {
    tier_map_of(state.policy.get().tiers())
}

fn tier_map_of(tiers: &[crate::config::ResolvedTier]) -> Value {
    let mut map = serde_json::Map::new();
    for tier in tiers {
        // The same two shapes the configuration takes: a string for the
        // serving account at the client's own effort, an object where the
        // tier pins another account or states an effort.
        let value = if tier.account.is_none() && tier.effort.is_none() {
            Value::from(tier.model.clone())
        } else {
            let mut table = serde_json::Map::new();
            if let Some(account) = &tier.account {
                table.insert("account".to_owned(), Value::from(account.clone()));
            }
            table.insert("model".to_owned(), Value::from(tier.model.clone()));
            if let Some(effort) = &tier.effort {
                table.insert("effort".to_owned(), Value::from(effort.clone()));
            }
            Value::Object(table)
        };
        map.insert(tier.tier.to_owned(), value);
    }
    Value::Object(map)
}

/// What quota is left, as of the last turn.
///
/// Read from the snapshot the backend opens each stream with, never polled and
/// never computed. Before a turn has been made there is nothing to report, and
/// that is said rather than answered with zeroes — an invented quota figure
/// reads as headroom that may not be there.
fn usage(state: &ControlState) -> Value {
    let mut answer = match state.usage.latest() {
        Some(snapshot) => snapshot.to_json(),
        // Why, in the terms of the account being asked about. A single
        // account's figure is this block and nothing is repeated under its own
        // name below (§8.3), so a generic "none has been made yet" is the only
        // thing a lone key account's operator ever reads — and for that
        // account no turn will ever produce one.
        None => json!({
            "known": false,
            "detail": serving_unavailable(state),
        }),
    };

    // Who pays for the next turn, whether or not a quota figure is known.
    //
    // A borrowed grant makes this worth saying out loud: the account paying is
    // a directory the operator signed into somewhere else, and it can change
    // under them without this daemon doing anything. A name alone is their own
    // label, so the identity the credential carries travels with it.
    if let Some(object) = answer.as_object_mut()
        && let Some(account) = state
            .credentials
            .accounts()
            .ok()
            .and_then(|accounts| accounts.into_iter().find(|account| account.selected))
    {
        object.insert(
            "serving".to_owned(),
            json!({
                "account": account.name,
                "provider": account.provider,
                "email": account.email,
                "plan": account.plan,
                "account_id": account.account_id,
            }),
        );
    }

    // Which sessions this quota belongs to. A status line is configured once and
    // renders for every session the client runs, including sessions pointed
    // somewhere else entirely; without this it would paint one account's quota
    // over another's. Reported whether or not a quota is known, because the
    // question is about who is asking rather than about the answer.
    //
    // The configured tiers and the ids turns were actually made against: a
    // client that names a model itself passes it straight through, so the tiers
    // alone would not recognize its own session.
    let mut served: Vec<String> = state
        .policy
        .get()
        .tiers()
        .iter()
        .map(|tier| tier.model.clone())
        .chain(state.usage.served())
        .collect();
    served.sort_unstable();
    served.dedup();
    if let Some(object) = answer.as_object_mut() {
        object.insert("models".to_owned(), json!(served));
        object.insert("accounts".to_owned(), json!(per_account(state)));
        // The providers' own incidents beside the quota: a figure that says
        // headroom is left reads differently while the provider is down.
        object.insert(
            "incidents".to_owned(),
            json!(state.usage.incidents().open()),
        );
    }
    answer
}

/// `proxy-behavior.md` §8.3 — every account this daemon holds, and what is
/// known about its quota.
///
/// The stored accounts rather than the figures, so an account with nothing to
/// report appears saying so. A meter listing only accounts that have a figure
/// cannot tell "no quota left to show" from "no account there", and the first
/// reading of an empty list is that everything is fine.
fn per_account(state: &ControlState) -> Vec<Value> {
    state
        .credentials
        .accounts()
        .unwrap_or_default()
        .into_iter()
        .map(|account| {
            let mut entry = match state.usage.latest_for(&account.name) {
                Some(measured) => {
                    let mut figure = measured.snapshot.to_json();
                    if let Some(object) = figure.as_object_mut() {
                        // How it was come by and when. A figure that rode a
                        // turn and one that was asked for are both true and
                        // differently stale, and nothing here ages either.
                        object.insert("source".to_owned(), json!(measured.source.as_str()));
                        object.insert("measured_at".to_owned(), json!(measured.at));
                    }
                    figure
                }
                // Absent, with the reason — which differs, and each reason
                // sends whoever reads it somewhere different. The sentence is
                // for a reader; the code beside it is for a renderer, which
                // cannot tell those cases apart by matching on prose.
                None => {
                    let (reason, detail) = unavailable(state, &account);
                    json!({
                        "known": false,
                        "reason": reason,
                        "detail": detail,
                    })
                }
            };

            if let Some(object) = entry.as_object_mut() {
                object.insert("account".to_owned(), json!(account.name));
                object.insert("provider".to_owned(), json!(account.provider));
                object.insert("serving".to_owned(), json!(account.selected));
                // What this daemon has counted as the account (§6.1). Carried
                // on every row rather than only on a metered one: it is a
                // count, and a row with a quota percentage has one too.
                object.insert(
                    "served_tokens".to_owned(),
                    json!(state.usage.spent_for(&account.name).total()),
                );
            }
            entry
        })
        .collect()
}

/// Why the account serving turns has no figure, where one can be named.
fn serving_unavailable(state: &ControlState) -> String {
    state
        .credentials
        .accounts()
        .unwrap_or_default()
        .into_iter()
        .find(|account| account.selected)
        .map_or_else(
            || "the backend reports quota when a turn is made; none has been made yet".to_owned(),
            |account| unavailable(state, &account).1,
        )
}

/// Why an account has no figure: a code a renderer can act on, and the
/// sentence a reader gets.
///
/// Two answers to one question because they are read by different things. The
/// sentence says everything; the code is the same fact in a word, so a table
/// can put `no turn yet` in a cell without matching on prose that is free to
/// be reworded.
fn unavailable(
    state: &ControlState,
    account: &crate::auth::store::Account,
) -> (&'static str, String) {
    // Every reason names the provider it is about. The block prints one row
    // per account and the providers differ between rows, so "this provider"
    // leaves the reader to work out which one the sentence means.
    let provider = &account.provider;
    if account.provider == crate::auth::store::Provider::Anthropic.as_str() {
        // §8.2 — this provider files a subscription setup token and an API key
        // as the same kind, and they are metered in opposite ways. The
        // sentence below is true of the token and reassuringly false of the
        // key, so a key that said which it is gets its own.
        if account.kind == "key" {
            let served = served_as(state, &account.name);
            match account.key_flavour {
                Some("api_key") => {
                    // The same absence §8.2 states for the other provider's
                    // key: not a figure pending but a ceiling that does not
                    // exist. No cost is stated and none is estimated; the one
                    // honest quantity beside it is what this daemon counted.
                    return (
                        "metered",
                        format!(
                            "an anthropic API key has no quota ceiling; it is metered per token, \
                             so nothing here bounds its spend ({served})"
                        ),
                    );
                }
                Some("subscription_token") => {}
                // A prefix is evidence, not proof, and a file written before
                // the field existed carries none at all. Either way this
                // daemon does not know which meter the account is on, and both
                // other sentences would be claiming it does — one that a
                // figure is coming, one that none ever will.
                _ => {
                    return (
                        "unknown_key_kind",
                        format!(
                            "this daemon has not recorded which kind of anthropic key this \
                             account holds, so it cannot say whether a quota figure will ever \
                             arrive for it ({served})"
                        ),
                    );
                }
            }
        }
        // §9.4 — this provider states quota in the response headers of every
        // relayed turn, and for a subscription token that is the only place it
        // states one: its usage endpoint refuses that credential for want of a
        // scope. So the reader is one turn away from a figure, and saying the
        // provider reports none would send them looking for a feature instead.
        //
        // What is absent is this daemon's record of such a turn, which is not
        // the same as the account having relayed none: a turn relayed by a CLI
        // process reads the same headers and exits with them. The sentence
        // says which of the two it is describing.
        return (
            "no_relayed_turn",
            format!(
                "{provider} states quota on every turn; this daemon has recorded no relayed \
                 turn as this account yet"
            ),
        );
    }
    if account.provider != crate::auth::store::Provider::Codex.as_str() {
        // `roadmap.md` §L — whether this provider answers a quota question at
        // all is unmeasured, and a figure of zero would be an answer nobody
        // gave.
        return (
            "not_reported",
            format!("{provider} does not report a quota to this proxy yet"),
        );
    }
    if account.kind == "key" {
        // §8.2 — the figure is a subscription entitlement, and a key is not
        // one. But "no quota" is the one absence on this list that is not a
        // figure pending: a key has no ceiling because it is metered per
        // token, so the row with no percentage is the row whose spend is
        // unbounded. Saying only that it holds no quota renders exactly that
        // row as the one with nothing to watch.
        //
        // No cost is stated and none is estimated — nothing here knows a price
        // list. What is stated instead is a quantity upstream counted: the
        // tokens this daemon has served as the account, carried across
        // restarts (§6.1), which is a floor under its real spend rather than
        // the whole of it, and is said to be one.
        let served = served_as(state, &account.name);
        return (
            "metered",
            format!(
                "a key has no quota ceiling; it is metered per token, so nothing here bounds \
                 its spend ({served})"
            ),
        );
    }
    // Same reading as the relay case above: the store speaks for itself, and a
    // turn made outside this daemon leaves it nothing to speak from.
    (
        "no_turn",
        format!(
            "{provider} reports quota when a turn is made; this daemon has recorded no turn \
             as this account yet"
        ),
    )
}

/// What can honestly stand beside a row with no ceiling: the tokens this daemon
/// has served as the account, counted across restarts (§6.1) and said to be a
/// floor under the account's real spend rather than the whole of it. A count,
/// never a cost.
fn served_as(state: &ControlState, name: &str) -> String {
    let spent = state.usage.spent_for(name);
    if spent.total() == 0 {
        return "no turn has been served as it yet".to_owned();
    }
    format!(
        "{} tokens served as it by this daemon, and turns made elsewhere are not counted",
        spent.total()
    )
}

/// `docs/api.md` §2.1 — the environment Claude Code needs.
///
/// All four tier variables are always emitted. `WebFetch` runs on the haiku
/// tier, so an unmapped haiku breaks it in a way that looks unrelated to tier
/// mapping.
/// `serving` names the account this session's turns would be made as, where a
/// caller named one. `None` is the selection.
pub fn environment(
    state: &ControlState,
    accounts: &[crate::auth::store::Account],
    tiers: &[crate::config::ResolvedTier],
    serving: Option<&str>,
    catalog: &crate::catalog::Catalog,
) -> Vec<(String, String)> {
    let config = configuration(state);
    let stated = |tier: &crate::config::ResolvedTier| {
        let account = tier.account.as_deref().or(serving);
        account
            .and_then(|name| config.accounts.get(name))
            .is_some_and(|section| section.tiers.states(tier.tier))
    };
    environment_for(
        state.port,
        state.config.client.disable_connectors,
        tiers,
        catalog,
        accounts,
        serving,
        &stated,
    )
}

/// The same rendering, over the pieces it actually reads.
///
/// Split out so the launch contract can be probed (`docs/api.md` §2.2) without
/// a daemon: the probe has to assert on what a launch renders, and a renderer
/// reachable only through a running `ControlState` cannot be asked.
///
/// `stated` answers whether the account a tier is served as names that tier's
/// model in its own `[accounts.<name>.tiers]` section. It decides one thing,
/// below: whether an unpinned, relayed tier's id is handed to the client.
pub fn environment_for(
    port: u16,
    disable_connectors: bool,
    tiers: &[crate::config::ResolvedTier],
    catalog: &crate::catalog::Catalog,
    accounts: &[crate::auth::store::Account],
    serving: Option<&str>,
    stated: &dyn Fn(&crate::config::ResolvedTier) -> bool,
) -> Vec<(String, String)> {
    let mut variables = vec![
        (
            "ANTHROPIC_BASE_URL".to_owned(),
            format!("http://127.0.0.1:{port}"),
        ),
        // Must be set for the client's sake. Its value is ignored.
        ("ANTHROPIC_AUTH_TOKEN".to_owned(), "unused".to_owned()),
    ];

    // The environment half of `client.disable_connectors`. The settings key
    // (`disableClaudeAiConnectors`) silences the client's connector notice;
    // this variable is the client's own documented opt-out for the
    // claude.ai-hosted servers themselves. One configuration key drives both,
    // because they are one intent — and without this half, a launch configured
    // by exports alone runs with the connectors it asked to disable. Whether
    // the current client still honours it is a §L question (`docs/roadmap.md`),
    // like the notice.
    if disable_connectors {
        variables.push(("ENABLE_CLAUDEAI_MCP_SERVERS".to_owned(), "false".to_owned()));
    }

    // Which side of §9.1 each tier is on, asked once. Everything below turns on
    // it: the two window variables and the long-context flag are global to the
    // client, so a mapping that is not entirely on one provider has to pick.
    let relaying = |tier: &&crate::config::ResolvedTier| {
        crate::upstream::relay::relays(accounts, tier.account.as_deref().or(serving))
    };

    // A translated tier always hands its id over: the client bakes it in and
    // sends it for the session, and translation is what makes it serve. A
    // relayed tier decides nothing (§9.1), and unless the operator named its
    // model for the relaying account — a pin in the shared table, or an entry
    // in that account's own section — its id came from the shared table,
    // which is the first provider's menu. Handing that id over sends the
    // second provider a model it never had; seen live as `--model haiku`
    // arriving there as `gpt-5.6-luna`. Left unset, the client's own id for
    // the tier relays verbatim, which is the one id known to work there.
    for tier in tiers {
        if relaying(&tier) && tier.account.is_none() && !stated(tier) {
            continue;
        }
        variables.push((
            format!("ANTHROPIC_DEFAULT_{}_MODEL", tier.tier.to_uppercase()),
            tier.model.clone(),
        ));
    }
    let translating = tiers.iter().any(|tier| !relaying(&tier));
    let relayed = tiers.iter().any(|tier| relaying(&tier));

    // The client disables deferred tool loading the moment its base URL is
    // not a first-party host — it cannot know what stands behind the proxy.
    // `ENABLE_TOOL_SEARCH=true` is the client's own documented override, and
    // both paths carry the contract it needs: the relay forwards
    // `defer_loading` and `tool_reference` verbatim to a backend that runs
    // the search itself, and the translating path carries client-driven
    // discovery (`proxy-behavior.md` §2.5). Measured on both, live: an MCP
    // set costing ~101k tokens loaded up front defers to zero and the turns
    // succeed.
    variables.push(("ENABLE_TOOL_SEARCH".to_owned(), "true".to_owned()));

    // §7.2 — the real window, where the catalog knows it.
    //
    // The client cannot recognize these model ids, so it assumes 200,000 and
    // says so. That assumption is safe but wrong: it compacts a session with a
    // quarter of its context still unused. Stating the figure replaces a guess
    // with a measurement.
    //
    // The smallest window across the mapped tiers, because one value covers
    // them all and the smallest is the only one that cannot overrun. The
    // effective window rather than the raw one, for the same reason the guard
    // uses it (§7.0): what is left after instructions, tools and output.
    //
    // The ceiling carried the RAW window for a release, on the grounds that
    // the client's meter is drawn against it and read short by that share. The
    // guard in `ingress.rs` is what settles it: this daemon refuses a turn
    // above the EFFECTIVE window, by name and before it is sent. A meter drawn
    // against the raw window therefore offered a band of context this same
    // process would not accept, and the two figures a person can see — the
    // meter and the refusal — named different limits. A ceiling that reads
    // short is a smaller fault than one that cannot be reached.
    //
    // Not stated at all once any tier is relayed (§7.2). The client recognizes
    // those ids itself, this catalog is not their menu, and one variable
    // governs every tier — so the figure that covers a translated tier would
    // also govern a relayed one, where nothing else checks it: the translating
    // path has this proxy's own window guard behind it and the relay path has
    // none.
    if let Some(window) = tiers
        .iter()
        .filter(|_| !relayed)
        .filter_map(|tier| catalog.get(&tier.model))
        .filter_map(crate::catalog::Model::effective_window)
        .min()
    {
        variables.push((
            "CLAUDE_CODE_MAX_CONTEXT_TOKENS".to_owned(),
            window.to_string(),
        ));

        // And compact at it.
        //
        // Stating the window alone is worse than saying nothing: the client
        // stops applying its own 200,000 assumption and, not recognizing the
        // model, enforces no limit at all — the session grows until the backend
        // refuses it. Early compaction wastes context; late compaction fails
        // the session, and this is the setting that decides which (§7.2).
        //
        // Only within the range the client will accept. Its own parser answers
        // anything else with "Expected 'auto' or 100k–1M tokens", and the
        // equivalent settings key is declared to *discard* an out-of-range
        // value rather than reject it. A figure outside the range is therefore
        // not an early compaction or a late one — it is no setting at all, and
        // nothing would say so. Reported instead, where a reader can see it.
        if (COMPACT_WINDOW_FLOOR..=COMPACT_WINDOW_CEILING).contains(&window) {
            variables.push((
                "CLAUDE_CODE_AUTO_COMPACT_WINDOW".to_owned(),
                window.to_string(),
            ));
        } else {
            tracing::warn!(
                window,
                floor = COMPACT_WINDOW_FLOOR,
                ceiling = COMPACT_WINDOW_CEILING,
                "the effective window is outside the range the client accepts for \
                 auto-compaction, so it is not set; the client will use its own default \
                 and may compact later than this window allows"
            );
        }
    }

    // Load-bearing for an id the client cannot recognize: without it the client
    // appends `[1m]` and assumes four times the context the model has (§7.2).
    //
    // Omitted where every tier is relayed. The flag also strips
    // `context-1m-2025-08-07` from the beta list the client sends, so on that
    // path it denies an entitlement the account may hold, and there is no
    // unrecognized id left for it to protect. A split mapping keeps it: losing
    // an entitlement is a smaller session than it could have been, while a
    // fabricated million-token window is a session that overruns.
    if translating {
        variables.push(("CLAUDE_CODE_DISABLE_1M_CONTEXT".to_owned(), "1".to_owned()));
    }

    // Auto mode asks the backend to run its safety classifier inside the turn,
    // through a `safeguards` request field answered by `safeguard_results`. The
    // relay forwards both verbatim (measured live: no fallback notice, tool-use
    // ids intact), so a relayed session keeps that. The translating backend has
    // neither, and the client finds out mid-session, stopping on a notice before
    // falling back to classifier requests of its own. Saying so at launch skips
    // the stop; the requests it makes instead are what the fallback makes anyway.
    // Keyed on any tier translating, because the variable is global and one
    // translated turn is enough to drop the session to the fallback.
    if translating {
        variables.push(("CLAUDE_CODE_AUTO_MODE_SERVER".to_owned(), "0".to_owned()));
    }
    variables
}

/// `tiers.set` — point a tier at a different model, on a running daemon.
///
/// **Validated against the catalog, exactly as startup validates it.** That
/// check is the entire reason this daemon owns the mapping rather than a
/// front-end: it is the side holding the catalog. Skipping it here would let a
/// caller point a tier at a model the backend will not serve, and the failure
/// would arrive a turn later as a refusal the client cannot act on.
///
/// **Partial.** Naming one tier changes that tier. The alternative — treating
/// the argument as the whole mapping — would let a caller that knows about one
/// tier silently unset the three it did not mention.
///
/// **It does not touch the configuration file.** The file is what the daemon
/// reads at startup, so a change made here lasts until it stops; that is
/// reported back rather than left to be discovered. Writing the file would mean
/// rewriting a document whose comments explain why each key is what it is, and
/// a change that outlives the process should be made where those comments are.
fn set_tiers(state: &ControlState, params: Option<&Value>) -> Result<Value, ProxyError> {
    let requested = params
        .and_then(|params| params.get("tiers"))
        .and_then(Value::as_object)
        .ok_or_else(|| {
            ProxyError::invalid_request(
                "`tiers.set` needs a `tiers` object, for example {\"tiers\":{\"sonnet\":\"…\"}}",
            )
        })?;

    if requested.is_empty() {
        return Err(ProxyError::invalid_request(
            "`tiers.set` was given no tiers to set",
        ));
    }

    let snapshot = state.policy.get();
    let (target, applies_now) = write_target(state, params)?;
    // The mapping this change lands in: the one in force for the serving
    // account, and that account's own as the file states it for any other.
    // Checked against the wrong one, a write is refused over another account's
    // conflict, or passes one that the next switch then refuses.
    let mut tiers = match (&target, applies_now) {
        (Some(account), false) => configuration(state)
            .tiers_for(Some(account))
            .resolve(snapshot.cross_account())?,
        _ => snapshot.tiers().to_vec(),
    };

    // Each value in the same two forms the configuration file takes: a model
    // id, or `{ model, account?, effort? }` — the account the tier is pinned
    // to, the effort the client starts its model at.
    let mut changes: Vec<(&String, String, Option<String>, Option<String>)> = Vec::new();
    for (name, value) in requested {
        let (model, pin, effort) = match value {
            Value::String(model) => (model.clone(), None, None),
            Value::Object(table) => {
                let field = |field: &str| -> Result<Option<String>, ProxyError> {
                    match table.get(field) {
                        None => Ok(None),
                        Some(Value::String(value)) => Ok(Some(value.clone())),
                        Some(_) => Err(ProxyError::invalid_request(format!(
                            "`{field}` for `{name}` must be a string"
                        ))),
                    }
                };
                let model = field("model")?.ok_or_else(|| {
                    ProxyError::invalid_request(format!(
                        "a tier table is {{\"model\": …}} with an optional \"account\" and \
                         \"effort\"; `{name}` is missing `model`"
                    ))
                })?;
                (model, field("account")?, field("effort")?)
            }
            _ => {
                return Err(ProxyError::invalid_request(format!(
                    "the value for `{name}` must be a model id, or \
                     {{\"model\": …, \"account\": …, \"effort\": …}}"
                )));
            }
        };

        // A blank is a mistake rather than a preference — the same rule the
        // configuration applies, for the same reason.
        if model.trim().is_empty()
            || pin.as_deref().is_some_and(|pin| pin.trim().is_empty())
            || effort
                .as_deref()
                .is_some_and(|effort| effort.trim().is_empty())
        {
            return Err(ProxyError::invalid_request(format!(
                "the model for `{name}` is blank; a tier cannot be unset, only pointed elsewhere"
            )));
        }
        if let Some(effort) = &effort {
            crate::config::parse_client_effort(effort).map_err(|error| {
                ProxyError::invalid_request(format!("tier `{name}`: {}", error.message))
            })?;
        }
        // §7.2 — the rule the file is held to, so nothing written here is
        // refused by the next start.
        if model.contains("[1m]") {
            return Err(ProxyError::invalid_request(format!(
                "tier `{name}` maps to `{model}`, which carries a [1m] marker: the client \
                 would assume a million-token window and never compact in time"
            )));
        }

        // The write-time half of the consent gate. The startup half refuses
        // the file; this refuses the socket, so a front-end cannot write what
        // a restart would then refuse to load. Read from the live policy, not
        // the startup configuration: consent granted over the socket applies
        // to the next call, not the next restart.
        if pin.is_some() && snapshot.cross_account() == crate::config::CrossAccountTiers::Refused {
            return Err(ProxyError::invalid_request(format!(
                "pinning `{name}` to another account routes this client's traffic across \
                 accounts. That is a decision the operator owns: set \
                 `cross_account_tiers = true` in config.toml to permit it, or pass \
                 `--allow-cross-account` to `proxenos tiers set`."
            )));
        }

        let entry = tiers
            .iter_mut()
            .find(|tier| tier.tier == name.as_str())
            .ok_or_else(|| {
                ProxyError::invalid_request(format!(
                    "unknown tier `{name}`; expected one of: {}",
                    crate::config::TIER_NAMES.join(", ")
                ))
            })?;

        entry.model = model.clone();
        entry.account = pin.clone();
        entry.effort = effort.clone();
        // Set by the operator, so the catalog may never overrule it — the same
        // meaning `defaulted` carries when the mapping comes from the file.
        entry.defaulted = false;
        // A model named now is judged now; the mark it had is about the old one.
        entry.missing = None;
        changes.push((name, model, pin, effort));
    }
    crate::config::check_effort_conflicts(&tiers)?;
    crate::config::check_account_conflicts(&tiers)?;

    // Only against a catalog that can speak for the account being changed. The
    // list in force is the serving account's menu (§7.0), and a mapping written
    // for another account is not a claim about it — refusing `gpt-5.5` for a
    // spare account because the account serving turns is not offered it is the
    // exact case per-account mappings exist for. A pinned tier is that case in
    // one entry: its model belongs to the pinned account's menu, so it is
    // excluded here rather than refused over somebody else's list.
    if applies_now {
        // And only over the tiers this catalog is a menu for: a pinned entry
        // belongs to another account's list and a relayed one to another
        // provider's. `validated_models` holds both exclusions, and holding
        // them in one place is what keeps this door and the daemon's start
        // from disagreeing about what is valid.
        // The tiers being set, not the whole mapping: a tier already marked
        // missing is refused at its turns, not here over somebody else's set.
        let changed: Vec<crate::config::ResolvedTier> = tiers
            .iter()
            .filter(|tier| changes.iter().any(|(name, ..)| name.as_str() == tier.tier))
            .cloned()
            .collect();
        state
            .catalog
            .current()
            .validate(&crate::upstream::relay::validated_models(
                &state.credentials.accounts()?,
                &changed,
            ))?;
    }

    // Persisting is asked for, never assumed. A front-end changing a mapping to
    // try something is not the same as an operator changing what this daemon is,
    // and only the caller knows which it is doing.
    let persist = params
        .and_then(|params| params.get("persist"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Written BEFORE it is applied. A write that fails leaves the daemon as it
    // was, so the error the caller gets is the whole story; applying first
    // would leave it running a policy nobody chose, reported as a failure, and
    // gone at the next restart.
    if !applies_now && !persist {
        return Err(ProxyError::invalid_request(
            "that account is not the one serving turns, so this would change nothing \
             unless it is written: pass `persist`, or select the account first",
        ));
    }

    let persisted = if persist {
        write_config(state, |document| {
            let mut document = document.to_owned();
            for (name, model, pin, effort) in &changes {
                // Written where the value is read from. An account section
                // shadows the shared table for the tiers it names (§4), so a
                // change written to the shared one would be in force on this
                // daemon and gone at the next start — written and left looking
                // applied, which is the one thing this method must not do.
                let under = target
                    .clone()
                    .or_else(|| shadowing_account(state, |tiers| tier_named(tiers, name)));
                document = crate::config::edit::set_tier(
                    &document,
                    under.as_deref(),
                    name,
                    model,
                    pin.as_deref(),
                    effort.as_deref(),
                )?;
            }
            Ok(document)
        })?
    } else {
        false
    };

    if applies_now {
        state.policy.set_tiers(tiers);
    }

    Ok(json!({
        "tiers": tier_map(state),
        // Said out loud, every time. A caller that believed this persisted
        // would find the old mapping back after a restart and have no way to
        // know why.
        "persisted": persisted,
        // Whose mapping this was. Null is the shared table, which is what a
        // caller naming no account changed.
        "account": target,
        // Three answers, not two. A change written for an account that is not
        // serving turns is deliberately not applied here, and calling that "in
        // effect now" tells a front-end a mapping is live for an account this
        // daemon is not making requests as.
        "detail": match (persisted, applies_now) {
            (true, true) => "in effect now, and written to the configuration file",
            (true, false) => {
                "written to the configuration file; that account is not serving turns, \
                 so nothing here changed"
            }
            (false, _) => "in effect until the daemon stops; the configuration file is unchanged",
        },
    }))
}

/// Whose configuration a persisted change belongs in, and whether it takes
/// effect on this daemon now.
///
/// `None` is the shared table, which is what a caller naming no account means
/// and what a single-account operator wants to see edited. A named account that
/// is not the one serving turns changes nothing here — the mapping in force
/// belongs to the account being served — so such a call is only meaningful when
/// it is written.
fn write_target(
    state: &ControlState,
    params: Option<&Value>,
) -> Result<(Option<String>, bool), ProxyError> {
    let Some(named) = params
        .and_then(|params| params.get("account"))
        .and_then(Value::as_str)
    else {
        return Ok((None, true));
    };

    let stored = state.credentials.accounts()?;
    if !stored.iter().any(|account| account.name == named) {
        return Err(ProxyError::invalid_request(format!(
            "no account named `{named}`; stored: {}",
            stored
                .iter()
                .map(|account| account.name.as_str())
                .collect::<Vec<_>>()
                .join(", ")
        )));
    }

    let applies_now = serving_name(state).as_deref() == Some(named);
    Ok((Some(named.to_owned()), applies_now))
}

/// The configuration as it is on disk, falling back to what this daemon started
/// from.
///
/// The account tables are the one part this daemon **writes** — `tiers.set` and
/// `effort.set` persist into them and a rename moves them — so resolving them
/// from a startup snapshot means a daemon that cannot see its own writes. The
/// two failures that produced are both silent: a mapping persisted for an
/// account and then ignored when that account is selected, and a later change
/// written to the shared table because the section this daemon just created is
/// not in the snapshot that decides where to write.
///
/// The rest of the configuration is read at startup and again on
/// `config.reload`, and between those nothing here writes it, so nothing else
/// can disagree with itself.
///
/// A file that no longer parses keeps the snapshot: the daemon is already
/// running on it, and refusing a switch over a file the operator has half
/// edited would be a worse answer than using what is in force.
fn configuration(state: &ControlState) -> Arc<crate::config::Config> {
    crate::config::on_disk_or(state.config_path.as_deref(), &state.config)
}

/// The serving account, where its own section already states the thing about to
/// be written — which is what decides where that value is read from.
fn shadowing_account(
    state: &ControlState,
    states_it: impl Fn(&crate::config::Tiers) -> bool,
) -> Option<String> {
    let serving = serving_name(state)?;
    let section = configuration(state).accounts.get(&serving).cloned()?;
    states_it(&section.tiers).then_some(serving)
}

/// The same, for the ceiling.
fn shadowing_effort(state: &ControlState) -> Option<String> {
    let serving = serving_name(state)?;
    let section = configuration(state).accounts.get(&serving).cloned()?;
    section.effort.is_some().then_some(serving)
}

/// Whether a mapping states this tier by name.
fn tier_named(tiers: &crate::config::Tiers, tier: &str) -> bool {
    match tier {
        "opus" => tiers.opus.is_some(),
        "sonnet" => tiers.sonnet.is_some(),
        "haiku" => tiers.haiku.is_some(),
        "fable" => tiers.fable.is_some(),
        _ => false,
    }
}

/// Apply an edit to the configuration file's text.
///
/// The file is read fresh rather than rewritten from anything held in memory:
/// the operator may have edited it since this daemon started, and overwriting
/// those edits to persist an unrelated one is not a trade this makes.
fn write_config(
    state: &ControlState,
    edit: impl FnOnce(&str) -> Result<String, ProxyError>,
) -> Result<bool, ProxyError> {
    let Some(path) = state.config_path.as_ref() else {
        return Err(ProxyError::invalid_request(
            "this daemon has no configuration file to write",
        ));
    };

    // A missing file is a first run, not a failure — every key has a default.
    // Starting from the shipped example rather than an empty document keeps the
    // comments that explain what else can be set.
    let document = match std::fs::read_to_string(path) {
        Ok(document) => document,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::config::EXAMPLE.to_owned()
        }
        Err(error) => {
            return Err(ProxyError::invalid_request(format!(
                "could not read {}: {error}",
                path.display()
            )));
        }
    };

    let written = edit(&document)?;

    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    write_private(path, &written).map_err(|error| {
        ProxyError::invalid_request(format!("could not write {}: {error}", path.display()))
    })?;

    Ok(true)
}

/// Write the configuration file readable by its owner alone.
///
/// It can hold `listen.token` inline, and a token anybody on the machine can
/// read opens the reachable door to all of them. A file left looser is
/// tightened as it is written.
///
/// It is written beside and renamed over the file: every turn reads the
/// configuration, and a write in place left a window in which a turn read it
/// half-written. The temporary carries this process id, so two writers never
/// share one. A file that is a link is written where the link points, so the
/// rename replaces that file and the link stays. A link whose target is not
/// there yet is followed one step, so the file is made where it points, and a
/// link into a directory that does not exist fails as writing through it did.
fn write_private(path: &std::path::Path, contents: &str) -> std::io::Result<()> {
    let is_link = std::fs::symlink_metadata(path).is_ok_and(|meta| meta.file_type().is_symlink());
    let path = if is_link {
        match std::fs::canonicalize(path) {
            Ok(target) => target,
            Err(_) => {
                let target = std::fs::read_link(path)?;
                path.parent()
                    .map_or_else(|| target.clone(), |parent| parent.join(&target))
            }
        }
    } else {
        path.to_path_buf()
    };
    let path = path.as_path();
    let mut pending = path.to_path_buf().into_os_string();
    pending.push(format!(".{}.pending", std::process::id()));
    let pending = std::path::PathBuf::from(pending);

    let mut options = std::fs::OpenOptions::new();
    options.write(true).create(true).truncate(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
        options.mode(0o600);
        let mut file = options.open(&pending)?;
        file.set_permissions(std::fs::Permissions::from_mode(0o600))?;
        std::io::Write::write_all(&mut file, contents.as_bytes())?;
    }
    #[cfg(not(unix))]
    {
        let mut file = options.open(&pending)?;
        std::io::Write::write_all(&mut file, contents.as_bytes())?;
    }
    std::fs::rename(&pending, path).inspect_err(|_| {
        let _ = std::fs::remove_file(&pending);
    })
}

/// `effort.set` — raise, lower, or remove the operator's ceiling on reasoning
/// effort, on a running daemon.
///
/// The ceiling caps every turn regardless of what the client asked for, and a
/// capped turn **succeeds** — it is simply shallower than it was asked to be.
/// Nothing about that is visible to the caller that asked for more, which is
/// why it is worth being able to change without a restart: a ceiling set once
/// for one purpose otherwise silently governs every front-end that arrives
/// later.
///
/// `null` removes it. That is not the same as setting it to the highest value
/// the catalog happens to list: with no ceiling the only cap left is the
/// model's own, which is the thing the client cannot anticipate and this proxy
/// applies for it.
fn set_effort(state: &ControlState, params: Option<&Value>) -> Result<Value, ProxyError> {
    let requested = params
        .and_then(|params| params.get("effort"))
        .ok_or_else(|| {
            ProxyError::invalid_request(
                "`effort.set` needs an `effort`, or null to remove the ceiling",
            )
        })?;

    let ceiling = match requested {
        Value::Null => None,
        Value::String(name) => Some(crate::config::parse_effort(name)?),
        other => {
            return Err(ProxyError::invalid_request(format!(
                "`effort` must be a string or null, not {other}"
            )));
        }
    };

    let persist = params
        .and_then(|params| params.get("persist"))
        .and_then(Value::as_bool)
        .unwrap_or(false);

    // Written before it is applied, for the same reason `tiers.set` is.
    let (target, applies_now) = write_target(state, params)?;
    if !applies_now && !persist {
        return Err(ProxyError::invalid_request(
            "that account is not the one serving turns, so this would change nothing \
             unless it is written: pass `persist`, or select the account first",
        ));
    }

    // Written before it is applied, for the same reason `tiers.set` is.
    let persisted = if persist {
        let effort = requested.as_str().map(str::to_owned);
        // Written where the value is read from, exactly as a tier is: an
        // account section stating `effort` replaces the shared line for that
        // account (§4).
        let under = target.clone().or_else(|| shadowing_effort(state));
        write_config(state, |document| {
            crate::config::edit::set_effort(document, under.as_deref(), effort.as_deref())
        })?
    } else {
        false
    };

    // What is in force after this, which is not always what was asked for. A
    // `null` written under an account removes that account's override, and the
    // shared ceiling applies again (§4) — reporting "no ceiling" there would be
    // a figure that lasts until the next start and then quietly comes back.
    let effective = if persisted {
        let reported = target.clone().or_else(|| serving_name(state));
        configuration(state).effort_ceiling_for(reported.as_deref())?
    } else {
        ceiling
    };

    if applies_now {
        state.policy.set_effort_ceiling(effective);
    }

    Ok(json!({
        "effort": effective
            .and_then(|effort| serde_json::to_value(effort).ok())
            .unwrap_or(Value::Null),
        "persisted": persisted,
        "account": target,
        // Three answers, not two. A change written for an account that is not
        // serving turns is deliberately not applied here, and calling that "in
        // effect now" tells a front-end a mapping is live for an account this
        // daemon is not making requests as.
        "detail": match (persisted, applies_now) {
            (true, true) => "in effect now, and written to the configuration file",
            (true, false) => {
                "written to the configuration file; that account is not serving turns, \
                 so nothing here changed"
            }
            (false, _) => "in effect until the daemon stops; the configuration file is unchanged",
        },
    }))
}

/// The account id of the account serving turns, where there is one.
/// Whether the account serving turns is on the second provider (§9.1) — the
/// account an unpinned tier's turns are relayed as.
fn serving_account_relays(accounts: &[crate::auth::store::Account]) -> bool {
    crate::upstream::relay::relays(accounts, None)
}

/// The provider of the account serving turns, for the rows that name it.
///
/// Falls back to the store's own default rather than to a role word: the
/// operator sees these ids in every accounts listing, and a row that declines
/// to name one is the row they have to guess about.
fn serving_provider(accounts: &[crate::auth::store::Account]) -> &'static str {
    accounts
        .iter()
        .find(|account| account.selected)
        .map(|account| account.provider)
        .unwrap_or_else(|| crate::auth::store::Provider::Codex.as_str())
}

/// Read off the listing rather than by loading the credential again: the row
/// carries the id the grant carries, and on a borrowed profile a second read
/// is a second keychain spawn (§8.4).
fn serving_account(accounts: &[crate::auth::store::Account]) -> Option<String> {
    account_id_of(accounts, None)
}

/// The catalog to read for the account a request names.
///
/// The serving account's list in force, or — when that list cannot speak for
/// the named account (it was fetched for another, or is only the fallback) —
/// that account's own, fetched as it (§7.0). A session tagged onto another
/// account (`exec --account`) resolves its tier ids and their windows in that
/// account's menu, not the serving account's; `models` and the launch
/// environment both need the same resolution, so it lives here once. Nothing
/// is put in force by it — the serving account's routing keeps its list — and
/// a fetch that fails, or a daemon with no credentials to ask with, answers
/// with what is in force.
async fn catalog_for(
    state: &ControlState,
    accounts: &[crate::auth::store::Account],
    named: Option<&str>,
) -> std::sync::Arc<crate::catalog::Catalog> {
    let asked = account_id_of(accounts, named);
    let in_force = state.catalog.current();
    let own = match (
        named,
        in_force.is_stale_for(asked.as_deref()) || !in_force.authoritative,
    ) {
        (Some(name), true) => match authorizer(state) {
            Some(authorizer) => match authorizer.authorize(Some(name)).await {
                Ok(authorization) => state.catalog.fetch_for(&authorization).await,
                Err(error) => {
                    tracing::info!(%error, account = %name, "the account's catalog was not asked for");
                    None
                }
            },
            None => None,
        },
        _ => None,
    };
    match own {
        Some(own) => std::sync::Arc::new(own),
        None => in_force,
    }
}

/// The same id for whichever account a method was asked about: the one it
/// names, or the selection where it named none.
fn account_id_of(accounts: &[crate::auth::store::Account], named: Option<&str>) -> Option<String> {
    accounts
        .iter()
        .find(|account| match named {
            Some(named) => account.name == named,
            None => account.selected,
        })
        .and_then(|account| account.account_id.clone())
}

/// The provider of whichever account a method was asked about. `None` where
/// the store holds nobody to answer for, which a renderer reads as silence.
fn provider_of(
    accounts: &[crate::auth::store::Account],
    named: Option<&str>,
) -> Option<&'static str> {
    accounts
        .iter()
        .find(|account| match named {
            Some(named) => account.name == named,
            None => account.selected,
        })
        .map(|account| account.provider)
}

/// Each account as it is reported, plus what the backend last said about it.
///
/// Merged here rather than carried on `Account`: the store knows what a
/// credential is and where it came from, and what a backend made of it is
/// something a turn learned afterwards (§8.4). The row is the place they meet.
fn with_refusals(state: &ControlState, accounts: &[crate::auth::store::Account]) -> Vec<Value> {
    accounts
        .iter()
        .map(|account| {
            let mut row = serde_json::to_value(account).unwrap_or_else(|_| json!({}));
            if let Some(refusal) = state.refusals.get(&account.name)
                && let Some(object) = row.as_object_mut()
            {
                object.insert(
                    "refused".to_owned(),
                    serde_json::to_value(&refusal).unwrap_or_else(|_| json!({})),
                );
            }
            row
        })
        .collect()
}

/// `accounts` — every stored grant, and which one serves turns.
fn accounts(state: &ControlState) -> Result<Value, ProxyError> {
    let accounts = state.credentials.accounts()?;
    Ok(json!({
        "selected": accounts
            .iter()
            .find(|account| account.selected)
            .map(|account| account.name.clone()),
        "accounts": with_refusals(state, &accounts),
        // Whether these are the operator's own entries or the stock profiles
        // this daemon read because none were written down. A front-end that
        // could not tell would present a found account as a declared one.
        "discovered": state.credentials.discovered_profiles(),
        // Credentials this daemon holds but no longer reads. Skipping one
        // silently reads as a credential that vanished (§8.4).
        "ignored_grants": state.credentials.ignored_grants().unwrap_or_default(),
    }))
}

/// `accounts.rename` — change what this daemon calls an account.
///
/// The grant is untouched and so is the account id the backend knows it by;
/// what moves is the name `accounts.select` takes. A login carrying no label
/// names the account by that id, which is not something anyone wants to type.
fn rename_account(state: &ControlState, params: Option<&Value>) -> Result<Value, ProxyError> {
    let named = |key: &str| {
        params
            .and_then(|params| params.get(key))
            .and_then(Value::as_str)
    };
    let (Some(from), Some(to)) = (named("account"), named("name")) else {
        return Err(ProxyError::invalid_request(
            "name both halves: {\"account\": \"...\", \"name\": \"...\"}",
        ));
    };

    // The store first, because it is the half that can refuse: an unknown name,
    // or one already taken (`auth/store.rs`). Writing the file first meant a
    // refused rename still moved the section, so the account that already held
    // the new name silently inherited another account's mapping and the other
    // lost its own.
    //
    // The file is what must not be left behind, so a write that fails puts the
    // name back rather than leaving the account and its section apart.
    state.credentials.rename(from, to)?;
    let moved = match move_account_section(state, from, to) {
        Ok(moved) => moved,
        Err(error) => {
            let _ = state.credentials.rename(to, from);
            return Err(error);
        }
    };
    state.usage.rename(from, to);
    state.refusals.rename(from, to);

    Ok(json!({
        "renamed": from,
        "name": to,
        // Whether anything in the configuration file moved with it. False is
        // the ordinary answer: most accounts have no section at all.
        "moved_configuration": moved,
    }))
}

/// Move an account's own tables in the configuration file, if it has any.
///
/// Nothing is written where there is nothing to move, so an account that never
/// had a section does not cause a file to be created from the shipped example.
/// A daemon with no configuration file to write is only a failure if there was
/// something to write.
fn move_account_section(state: &ControlState, from: &str, to: &str) -> Result<bool, ProxyError> {
    let Some(path) = state.config_path.as_ref() else {
        return Ok(false);
    };
    let document = match std::fs::read_to_string(path) {
        Ok(document) => document,
        // No file is nothing to move. Anything else is a file this could not
        // read, and treating the two alike renames the account and leaves its
        // section under the old name while reporting that nothing moved.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
        Err(error) => {
            return Err(ProxyError::invalid_request(format!(
                "could not read {}: {error}",
                path.display()
            )));
        }
    };
    let Some(moved) = crate::config::edit::rename_account(&document, from, to)? else {
        return Ok(false);
    };

    write_private(path, &moved).map(|()| true).map_err(|error| {
        ProxyError::invalid_request(format!(
            "could not write {}: {error}. The account was not renamed, because its \
                 tier mapping is filed under the old name and would have been left behind.",
            path.display()
        ))
    })
}

/// `accounts.select` — choose the account every following turn is made as.
///
/// The selection is written to the store the ingress authenticates through, so
/// it moves what routes turns rather than only what this socket reports. Two
/// things travel with it: the quota, which belongs to the account that was
/// serving, and a refusal, which belongs to the grant that was being spent.
async fn select_account(state: &ControlState, params: Option<&Value>) -> Result<Value, ProxyError> {
    let name = params
        .and_then(|params| params.get("account"))
        .and_then(Value::as_str)
        .ok_or_else(|| {
            ProxyError::invalid_request("name the account to select: {\"account\": \"...\"}")
        })?;

    // What to go back to if the account cannot be served. Read before the
    // switch, because after it there is nothing left that remembers.
    let previous = serving_name(state);
    // The provider on each side of the move, read before the switch for the
    // same reason: afterwards there is nothing left that remembers which
    // provider was answering.
    let previous_provider = selected_provider(&state.credentials.accounts().unwrap_or_default());

    // The account already serving is not a switch. Everything below is what a
    // switch costs — the catalog fetched again, every conversation ended, every
    // figure dropped — and all of it would be paid to arrive where the daemon
    // already is. Said as such, so a second `accounts use` does not report a
    // move that never happened.
    if previous.as_deref() == Some(name) {
        return Ok(json!({
            "selected": name,
            "provider": previous_provider,
            "previous_provider": previous_provider,
            "unchanged": true,
        }));
    }

    // Until the switch has landed or been put back (`CatalogSource::hold`).
    let _moving = state.catalog.hold().await;
    state.credentials.select(name)?;

    // The catalog first, because the mapping is validated against it and it is
    // the new account's menu that decides (§7.0).
    let catalog_refreshed = refresh_catalog(state).await;

    if let Err(refusal) =
        put_mapping_in_force(state, &configuration(state), Some(name), Absent::Refuse)
    {
        // Back where it was, catalog included. A daemon left serving an account
        // whose every turn is dispatched to a model the backend will not answer
        // for fails one turn later, upstream, saying nothing about tier mapping.
        if let Some(previous) = previous
            && state.credentials.select(&previous).is_ok()
        {
            refresh_catalog(state).await;
            return Err(refusal);
        }
        return Err(ProxyError::invalid_request(format!(
            "{refusal}\n\nThe previous account could not be restored, so this daemon is \
             now serving `{name}` with a mapping it cannot serve. Fix the mapping, or \
             select another account."
        )));
    }

    // §8.3 — every account's figure is held under its own name and survives a
    // select, because it still describes the account it was taken from. What
    // does not survive is a figure no account could be named for: reported
    // where the daemon-wide figure is reported, it would read as the newly
    // selected account's headroom.
    state.usage.forget_unattributed();
    // The conversations already bound to the previous account. Each pays a
    // full upload on its next turn, which is what §4.3 resolves every
    // ambiguity toward anyway — and the alternative is a conversation billed
    // to an account the operator has just moved off.
    state.sessions.clear();

    Ok(json!({
        "selected": name,
        // Which provider now answers, and which one did a moment ago. A switch
        // within one provider changes whose quota is spent; a switch across
        // them changes the backend, the path a turn takes and the subscription
        // drawn down, and the two cannot be reported by the same sentence.
        // Absent where the store does not say, rather than guessed.
        "provider": serving_provider(&state.credentials.accounts().unwrap_or_default()),
        "previous_provider": previous_provider,
        // The catalog is one account's menu (`proxy-behavior.md` §7.0), so it
        // is asked for again as the account now serving. Said out loud because
        // a fetch that failed leaves the previous account's list in force, and
        // everything downstream of it — the models offered, the efforts
        // allowed, what `tiers.set` will accept — still describes that account.
        "catalog_refreshed": catalog_refreshed,
        // The mapping this account is served by, which is not necessarily the
        // one that was routing turns a moment ago.
        "tiers": tier_map(state),
    }))
}

/// `cross_account_tiers.set` — grant or revoke consent for pinned tiers.
///
/// **Always persisted.** The other setters persist on request because a
/// front-end trying something is not an operator changing what the daemon is;
/// consent is the operator changing what the daemon is, by definition, and a
/// grant that evaporated at the next restart would leave the file refusing a
/// mapping the operator explicitly permitted.
///
/// Written before it is applied, like every persisted change here: a write
/// that fails leaves the daemon as it was, so the error is the whole story.
fn set_cross_account(state: &ControlState, params: Option<&Value>) -> Result<Value, ProxyError> {
    let enabled = params
        .and_then(|params| params.get("enabled"))
        .and_then(Value::as_bool)
        .ok_or_else(|| {
            ProxyError::invalid_request("`cross_account_tiers.set` needs `enabled`: true or false")
        })?;

    // Revoking while a pin is in force would write a file this daemon will
    // refuse to start from — a refusal the operator only meets at the next
    // restart, with no way back but an edit. Refused now instead, naming what
    // still needs the consent.
    if !enabled {
        let mut pinned: Vec<String> = state
            .policy
            .get()
            .tiers()
            .iter()
            .filter(|tier| tier.account.is_some())
            .map(|tier| tier.tier.to_owned())
            .collect();
        // And every pin the file states, for any account: a pin in a section
        // not in force now is refused the moment that account serves or a
        // session is tagged onto it.
        let config = configuration(state);
        for account in
            std::iter::once(None).chain(config.accounts.keys().map(|name| Some(name.as_str())))
        {
            let resolved = config
                .tiers_for(account)
                .resolve(crate::config::CrossAccountTiers::Permitted)
                .unwrap_or_default();
            for tier in resolved.iter().filter(|tier| tier.account.is_some()) {
                let named = match account {
                    Some(account) => format!("{} (under `[accounts.{account}]`)", tier.tier),
                    None => tier.tier.to_owned(),
                };
                if !pinned.contains(&named) {
                    pinned.push(named);
                }
            }
        }
        if !pinned.is_empty() {
            return Err(ProxyError::invalid_request(format!(
                "consent cannot be revoked while {} still pin{} another account; point the \
                 tier{} back at a model first",
                pinned.join(", "),
                if pinned.len() == 1 { "s" } else { "" },
                if pinned.len() == 1 { "" } else { "s" },
            )));
        }
    }

    let persisted = write_config(state, |document| {
        crate::config::edit::set_cross_account_tiers(document, enabled)
    })?;

    state.policy.set_cross_account(if enabled {
        crate::config::CrossAccountTiers::Permitted
    } else {
        crate::config::CrossAccountTiers::Refused
    });

    Ok(json!({ "cross_account_tiers": enabled, "persisted": persisted }))
}

/// Resolve one account's mapping, check the catalog can serve it, and put it in
/// force.
///
/// A catalog is one account's menu (§7.0), so the mapping that was routing
/// turns a moment ago describes the account just moved off.
///
/// **Validated only against a catalog that describes this account.** Two things
/// stop it otherwise, and both are §7.1: a fallback list is not the backend's
/// answer, which `validate` skips on its own; and a refetch that failed leaves
/// the previous account's list in force, which would refuse this account's
/// mapping over a menu belonging to somebody else. Where that happens the
/// switch goes ahead and `catalog_stale` says the list is not this account's,
/// which is the honest report and the documented one.
///
/// **What an absent model costs depends on who asked.** A switch is the
/// operator naming an account a moment ago: refusing it is immediate feedback,
/// nothing that was serving stops serving, and the daemon stays where it was.
/// A reload has no such fallback — it is the one move an operator has left
/// after a daemon came up with a tier marked, so it applies the file and marks
/// what the catalog cannot serve rather than refusing the whole mapping over
/// one tier.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Absent {
    /// Refuse the whole mapping, naming the model and the list.
    Refuse,
    /// Apply it, marking the tiers that cannot serve.
    Mark,
}

fn put_mapping_in_force(
    state: &ControlState,
    config: &crate::config::Config,
    account: Option<&str>,
    absent: Absent,
) -> Result<(), ProxyError> {
    let mut tiers = config
        .tiers_for(account)
        .resolve(config.cross_account_policy())?;
    let ceiling = config.effort_ceiling_for(account)?;

    let catalog = state.catalog.current();
    let stored = state.credentials.accounts().unwrap_or_default();
    if !catalog.is_stale_for(serving_account(&stored).as_deref()) {
        // A shipped default naming a model this account cannot see is replaced
        // rather than carried, the same way the daemon's start replaces it: a
        // default is this proxy's guess and the catalog may overrule it. The
        // start did this and this path did not, so a mapping that started
        // cleanly was refused when the same file was reloaded.
        let substituted = catalog.substitute_unavailable_defaults(&mut tiers);
        if !substituted.is_empty() {
            tracing::info!(
                tiers = substituted.join(", "),
                "some default tier mappings were substituted for models this account has"
            );
        }

        // The third door onto the rule the daemon's start and `tiers.set` use,
        // through the same function: this list is the account being switched
        // to, and a pinned or relayed tier names another menu entirely.
        match absent {
            Absent::Refuse => catalog
                .validate(&crate::upstream::relay::validated_models(&stored, &tiers))
                .map_err(|refusal| match account {
                    // The advice is an account section, so it is only advice
                    // where there is an account to write one for.
                    Some(account) => refused_switch(&refusal, account),
                    None => refusal,
                })?,
            Absent::Mark => {
                let checked = crate::upstream::relay::validated_tiers(&stored, &tiers);
                if let Some(refusal) = catalog.mark_missing(&mut tiers, &checked) {
                    tracing::warn!("{}", refusal.message);
                }
            }
        }
    }

    state.policy.set_tiers(tiers);
    state.policy.set_effort_ceiling(ceiling);
    Ok(())
}

/// The refusal, with the way to hold a mapping that works for both accounts.
///
/// A catalog is one account's menu (§7.0), so a mapping written once for the
/// daemon is only ever right for the models every account has. The bare
/// refusal names the id and the list and stops there, which leaves an operator
/// editing `[tiers]` before every switch and undoing it after. The section
/// that replaces a tier for one account is what they actually want, and it is
/// named here rather than left to be found in the documentation.
fn refused_switch(refusal: &ProxyError, account: &str) -> ProxyError {
    ProxyError::invalid_request(format!(
        "{}\n\nA catalog is one account's menu, so a mapping that suits another \
         account can name a model this one is not offered. Write what differs \
         under `[accounts.{account}.tiers]` in config.toml: it replaces the \
         tiers it names for this account only, and leaves the shared `[tiers]` \
         table serving the rest.",
        refusal.message
    ))
}

/// The name the store files the account serving turns under.
///
/// The name rather than the account id, because that is what an account section
/// in the configuration is keyed by and what every account verb takes — and a
/// key account has no id at all.
fn serving_name(state: &ControlState) -> Option<String> {
    state
        .credentials
        .accounts()
        .ok()?
        .into_iter()
        .find(|account| account.selected)
        .map(|account| account.name)
}

/// Which provider the account serving turns is spent against, or nothing where
/// no account is serving. Distinct from `serving_provider`, which answers for
/// what a turn would be dispatched to and so falls back to the default: a
/// switch reports what the store actually says, and an absent answer is the
/// first selection rather than a provider to name.
fn selected_provider(accounts: &[crate::auth::store::Account]) -> Option<&'static str> {
    provider_of(accounts, None)
}

/// Fetch the catalog again for the account now serving turns.
///
/// Best effort. A failure keeps the list already in force rather than
/// replacing it with the fallback: fetch failure is not evidence that a model
/// went away (§7.1), and withdrawing models the account has would be the worse
/// wrong answer. The caller is told which happened.
async fn refresh_catalog(state: &ControlState) -> bool {
    let Some(authorizer) = authorizer(state) else {
        return false;
    };
    let Ok(authorization) = authorizer.authorize(None).await else {
        return false;
    };
    state.catalog.refresh(&authorization).await
}

/// How often the daemon looks for the grant serving turns having become
/// another account (`follow_serving_account`).
pub const FOLLOW: std::time::Duration = std::time::Duration::from_secs(15);
/// How long it waits after a refetch for that account failed before asking
/// again, so a backend that is down is not asked four times a minute.
pub const FOLLOW_RETRY: std::time::Duration = std::time::Duration::from_secs(300);

/// Fetch the catalog again where the grant serving turns now belongs to
/// another account than the list in force was fetched for (§7.0).
///
/// A borrowed grant becomes another account without this daemon being asked:
/// the owning program signs in as somebody else and the profile keeps its
/// name (§8.4). The list is then the previous account's menu, so it is asked
/// for again as the account now serving, and the mapping is put back in force
/// against it the way `config.reload` does. A tier the new menu lacks is
/// marked rather than the mapping refused, since nobody asked for this move
/// and a refusal would have nobody to tell.
///
/// `None` where there is nothing to follow: the list describes the account
/// serving, or makes no claim about one, or the account relays and has no list
/// here (§9.1). Otherwise whether the refetch landed; a failed one keeps the
/// list in force, which goes on saying it is stale.
pub async fn follow_serving_account(state: &ControlState) -> Option<bool> {
    let _moving = state.catalog.hold().await;
    let stored = state.credentials.accounts().ok()?;
    let held = state.catalog.current();
    let serving = serving_account(&stored);
    if serving_account_relays(&stored) || !held.is_stale_for(serving.as_deref()) {
        return None;
    }
    // The grant is another account now, which hands over the way
    // `accounts.select` does (§4.1): a pooled socket belongs to the account
    // that opened it, and a conversation left bound to one went on as the old
    // account over it, spending its quota under the new one's name. Cleared
    // whether or not the catalog answers, so a failed refetch, which is tried
    // again, never leaves a socket carrying turns as the account before.
    state.usage.forget_unattributed();
    state.sessions.clear();
    if !refresh_catalog(state).await {
        return Some(false);
    }
    let name = serving_name(state);
    if let Err(error) =
        put_mapping_in_force(state, &configuration(state), name.as_deref(), Absent::Mark)
    {
        tracing::warn!(%error, "the tier mapping could not be put back in force");
    }
    tracing::info!(
        account = name.as_deref().unwrap_or("-"),
        from = held.fetched_for.as_deref().unwrap_or("-"),
        to = serving.as_deref().unwrap_or("-"),
        "the grant serving turns became another account; model catalog fetched again"
    );
    Some(true)
}

/// How often the daemon asks again for the list of the account it already
/// serves (`refetch_catalog`).
pub const CATALOG_REFETCH: std::time::Duration = std::time::Duration::from_secs(6 * 60 * 60);

/// Fetch the catalog again for the account it was fetched for (§7.0).
///
/// A provider adds a model without this daemon being asked, and the list was
/// fetched once at the start, so a daemon running for a week did not offer a
/// model released in that week. Where the ids changed, the mapping is put back
/// in force against the new list the way `config.reload` does, so a defaulted
/// tier substituted for want of its newest model takes that model once the
/// account has it. A list with the same ids leaves the mapping alone.
///
/// `None` where there is nothing to ask: the account relays and has no list
/// here (§9.1). Otherwise whether the refetch landed; a failed one keeps the
/// list in force.
pub async fn refetch_catalog(state: &ControlState) -> Option<bool> {
    let _moving = state.catalog.hold().await;
    let stored = state.credentials.accounts().ok()?;
    if serving_account_relays(&stored) {
        return None;
    }
    let before: Vec<String> = state
        .catalog
        .current()
        .ids()
        .into_iter()
        .map(str::to_owned)
        .collect();
    if !refresh_catalog(state).await {
        return Some(false);
    }
    let after = state.catalog.current();
    if after.ids() == before.iter().map(String::as_str).collect::<Vec<_>>() {
        return Some(true);
    }
    let name = serving_name(state);
    if let Err(error) =
        put_mapping_in_force(state, &configuration(state), name.as_deref(), Absent::Mark)
    {
        tracing::warn!(%error, "the tier mapping could not be put back in force");
    }
    tracing::info!(
        account = name.as_deref().unwrap_or("-"),
        models = after.ids().join(", "),
        "the model catalog changed; the tier mapping was put back in force against it"
    );
    Some(true)
}

/// The credential of the account serving turns, resolved the same way every
/// upstream path resolves it.
///
/// Built here rather than held, because it is two handles and no state: a
/// stored one would be a third place the selection could be read from.
fn authorizer(state: &ControlState) -> Option<crate::auth::authorize::AccountAuthorizer> {
    state.tokens.as_ref().map(|tokens| {
        crate::auth::authorize::AccountAuthorizer::new(
            Arc::clone(&state.credentials),
            Arc::clone(tokens),
        )
    })
}

/// `accounts.remove` — remove one account.
///
/// With nothing named it clears the account serving turns, which is what a
/// caller that knows of only one means by it. The rest stay usable, and the
/// answer says which one went: a front-end that could not tell would have to
/// guess what it just did.
async fn remove_account(state: &ControlState, params: Option<&Value>) -> Result<Value, ProxyError> {
    let named = params
        .and_then(|params| params.get("account"))
        .and_then(Value::as_str);

    // A removal that hands over is a switch (`CatalogSource::hold`).
    let _moving = state.catalog.hold().await;
    let serving = state
        .credentials
        .accounts()?
        .into_iter()
        .find(|account| account.selected)
        .map(|account| account.name);

    // Unnamed means the serving account, and with nothing serving there is
    // nothing to remove: removing has always been safe to run twice, and the
    // second run is this.
    let cleared = match named.map(str::to_owned).or_else(|| serving.clone()) {
        Some(name) => {
            // Two kinds of account, two ways to be rid of one. A key is this
            // daemon's own and the store drops it. A declared profile is a
            // line in `[profiles]` naming a directory another program owns:
            // what goes is the line, and the grant stays exactly where it is
            // (§8.4).
            if discovered_profile(state, &name)? {
                return Err(found_not_declared(&name));
            }
            if declared_profile(state, &name)? {
                remove_declared_profile(state, &name)?;
            } else {
                state.credentials.remove(&name)?;
            }
            Some(name)
        }
        None => None,
    };

    // §8.3 — the figure that went with the account, whether or not it was the
    // one serving turns. A quota is an account's entitlement, and the account
    // is gone; leaving it behind would report headroom for a subscription this
    // daemon can no longer spend.
    if let Some(name) = &cleared {
        state.usage.forget(name);
        // And what the backend said about its credential. The account is gone;
        // a refusal left behind would be advice about signing in to something
        // that is no longer here.
        state.refusals.forget(name);
    }

    // Handing over to another account is a switch by another name, so what
    // travels with a switch travels here: the conversations bound to the grant
    // that went, and the catalog that described its plan. Removing an idle
    // account changes nothing about the account serving turns — while dropping
    // its refusal would leave `status` reporting a healthy grant while every
    // dispatch failed.
    let handed_over = cleared.is_some() && cleared == serving;
    if handed_over {
        state.usage.forget_unattributed();
        state.sessions.clear();
    }

    let remaining = state.credentials.accounts()?;
    Ok(json!({
        "removed": cleared,
        // Who serves turns now. Removing the account that was serving hands
        // over to another, and a caller that has to ask a second question to
        // learn which is a caller that will report the wrong one.
        "serving": remaining.iter().find(|account| account.selected).map(|account| account.name.clone()),
        // How many are left, because `serving` alone cannot tell an empty
        // store from a full one nobody has chosen between — and the advice
        // for those two is opposite: sign in, or choose.
        "remaining": remaining.len(),
        "catalog_refreshed": handed_over && refresh_catalog(state).await,
    }))
}

/// What a reload cannot move, and what a restart is for.
///
/// Named rather than described as "the rest": an operator who is told only
/// what was applied has to work out by elimination whether the thing they
/// edited was in it, and the parts that need a restart are the ones whose
/// value is read once and handed to something that keeps it — the instructions
/// a session was opened with, the client program a profile is refreshed
/// through, the transport and upstream settings a conduit dialed with, and the
/// port the listener is already bound to.
const NEEDS_RESTART: [&str; 8] = [
    "instructions",
    "client",
    "transport",
    "upstream",
    "port",
    "listen",
    "claude_program",
    "codex_program",
];

/// `config.reload` — re-read config.toml into the running daemon.
///
/// **What can move, moves; what cannot is named.** `[profiles]` is swapped
/// into the store every turn authenticates through, and the tier mapping and
/// effort ceiling are resolved for the account serving turns and validated
/// against the catalog already held — the same path `accounts.select` uses, so
/// a file that would refuse a switch refuses a reload too. Nothing is fetched:
/// a reload is an operator's edit taking effect, not a reason to spend a
/// request.
///
/// **A file that does not parse changes nothing.** The daemon is already
/// running on a configuration that did parse, and replacing it with half of a
/// broken one is worse than keeping it — the same rule §3 already states for
/// the account tables.
///
/// **A turn in flight keeps what it started with**, exactly as `tiers.set`
/// leaves it: readers take a snapshot of the policy, and the store is read per
/// request.
/// The configuration as the file has it now — or, for a daemon with no
/// file, the one it started with.
fn config_on_disk(state: &ControlState) -> Result<crate::config::Config, ProxyError> {
    let Some(path) = state.config_path.as_ref() else {
        return Ok((*state.config).clone());
    };
    let config = match std::fs::read_to_string(path) {
        Ok(document) => toml::from_str::<crate::config::Config>(&document).map_err(|error| {
            ProxyError::invalid_request(format!(
                "{} is not valid: {error}\n\nNothing was reloaded; this daemon is still \
                 running on the configuration it had.",
                path.display()
            ))
        })?,
        // A missing file is every key's default, which is what starting
        // without one means. Refusing here would make deleting the file a
        // state the daemon could not be told about.
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
            crate::config::Config::default()
        }
        Err(error) => {
            return Err(ProxyError::invalid_request(format!(
                "could not read {}: {error}. Nothing was reloaded.",
                path.display()
            )));
        }
    };
    config.validate()?;
    Ok(config)
}

fn reload_config(state: &ControlState) -> Result<Value, ProxyError> {
    if state.config_path.is_none() {
        return Err(ProxyError::invalid_request(
            "this daemon has no configuration file to re-read",
        ));
    }
    let config = config_on_disk(state)?;

    // Everything that can refuse the file is asked before anything is
    // applied, for every account the reload could leave serving: a refusal
    // after the profiles swap would leave them live under the old mapping.
    for account in
        std::iter::once(None).chain(config.accounts.keys().map(|name| Some(name.as_str())))
    {
        config
            .tiers_for(account)
            .resolve(config.cross_account_policy())?;
        config.effort_ceiling_for(account)?;
    }

    let mut reloaded = Vec::new();

    let serving_before = serving_identity(state);
    let (profiles, discovered) = crate::auth::accounts::profiles_of(&config);
    if state.credentials.set_profiles(profiles, discovered) {
        reloaded.push("profiles");
    }
    // A serving name now read from somewhere else is a switch in all but
    // name, and hands over the same way `accounts.select` does: conversations
    // bound to the old credential go, or they go on as it over their sockets.
    if serving_identity(state) != serving_before {
        state.usage.forget_unattributed();
        state.sessions.clear();
    }

    // The mapping is resolved for whoever serves turns now — which the swap
    // above may have changed — and through the same validated path a switch
    // takes. With nobody serving there is no account section to resolve
    // against, and the shared tables are the whole answer.
    let serving = serving_name(state);
    put_mapping_in_force(state, &config, serving.as_deref(), Absent::Mark)?;
    // The consent the mapping was just resolved under, or `status` denies the
    // pins now routing turns and the next pinned set is refused.
    state
        .policy
        .set_cross_account(config.cross_account_policy());
    reloaded.push("tiers");
    reloaded.push("effort");

    Ok(json!({
        "reloaded": reloaded,
        // Who serves turns now, and how many accounts there are. A reload can
        // take the serving profile away — the selection still names it, and
        // nothing answers the next turn — and the caller has to hear that
        // from here rather than from a refused turn.
        "serving": serving,
        "remaining": state.credentials.accounts()?.len(),
        // Said every time, not only when one of them changed. A caller that
        // has to know which keys a reload cannot reach should not have to
        // discover it from a key it happened to edit.
        "needs_restart": NEEDS_RESTART,
    }))
}

/// What tells the serving account apart from another one called the same.
#[derive(PartialEq)]
struct ServingIdentity {
    name: String,
    provider: &'static str,
    kind: &'static str,
    account_id: Option<String>,
    source: Option<String>,
}

fn serving_identity(state: &ControlState) -> Option<ServingIdentity> {
    let accounts = state.credentials.accounts().ok()?;
    let serving = accounts.into_iter().find(|account| account.selected)?;
    Some(ServingIdentity {
        name: serving.name,
        provider: serving.provider,
        kind: serving.kind,
        account_id: serving.account_id,
        source: serving.source,
    })
}

/// Whether this account is a profile the operator wrote into `[profiles]`.
///
/// Read off the listing's own `declared`, which is the one place both halves
/// of the store are already merged and the one field that separates the three
/// cases: a declared profile has a line to delete, a discovered one has none,
/// and a grant left in this daemon's own credential file by an older version
/// is neither and is the store's to drop. An unknown name is none of them —
/// the store's own refusal names what is available, and it is a better one
/// than anything here.
fn declared_profile(state: &ControlState, name: &str) -> Result<bool, ProxyError> {
    Ok(state
        .credentials
        .accounts()?
        .into_iter()
        .any(|account| account.name == name && account.declared))
}

/// Whether this name is a profile this daemon found rather than one it was
/// given (§8.4) — the case with nothing to remove.
fn discovered_profile(state: &ControlState, name: &str) -> Result<bool, ProxyError> {
    if !state.credentials.discovered_profiles() {
        return Ok(false);
    }
    Ok(state
        .credentials
        .accounts()?
        .into_iter()
        .any(|account| account.name == name && account.kind == "grant"))
}

/// Remove a declared profile: delete its `[profiles]` entry, then re-read the
/// file into this daemon.
///
/// **The grant is not touched.** It belongs to the program that owns the
/// directory, and this daemon never writes one (§8.4) — so what is removed is
/// this daemon's view of it, and signing in to that program again is not
/// something the operator has to do.
///
/// What a profile nobody declared is refused with.
///
/// There is no line to delete: `[profiles]` is empty, and the stock profile of
/// each program is being read because of that. Both halves are said, because
/// only the pair explains why an account this daemon is plainly serving cannot
/// be taken off it.
fn found_not_declared(name: &str) -> ProxyError {
    ProxyError::invalid_request(format!(
        "`{name}` was found, not declared: `[profiles]` is empty, so the stock profile \
         of each program is being read and there is no entry to remove. Write the \
         profiles you want into `[profiles]` — `accounts login NAME --provider \
         codex|anthropic` writes one — and the set you write is the set that is read."
    ))
}

fn remove_declared_profile(state: &ControlState, name: &str) -> Result<(), ProxyError> {
    let mut removed = false;
    write_config(state, |document| {
        match crate::config::edit::remove_profile(document, name)? {
            Some(written) => {
                removed = true;
                Ok(written)
            }
            // Nothing to write, and the file is left alone. Returning it
            // unchanged keeps `write_config`'s one shape while making this a
            // write that changes nothing.
            None => Ok(document.to_owned()),
        }
    })?;

    if !removed {
        return Err(ProxyError::invalid_request(format!(
            "the configuration file declares no profile called `{name}`, so there is \
             nothing to remove. `accounts` lists the declared ones."
        )));
    }

    // The store still answers for the profile until the file is read again,
    // and a daemon that reported an account gone while still serving it is the
    // divergence this whole surface exists to avoid.
    reload_config(state)?;
    Ok(())
}

/// `usage.refresh` — ask the backend for a quota figure now, per account.
///
/// The free path stays the primary one: the backend volunteers a snapshot at
/// the head of every stream, and `usage` reports that. This is for the case
/// that path cannot cover — an account that is held but not serving, whose
/// headroom is exactly the question asked *before* switching to it, and which
/// the free path can only answer by making it the serving account first.
///
/// Every account is asked for on its own credential and its figure recorded
/// under its own name (§8.3). Asking is not serving: a named authorization
/// reads one account by name and neither reads nor writes the selection, so
/// nothing about which account serves turns moves here.
async fn refresh_usage(state: &ControlState) -> Result<Value, ProxyError> {
    refresh_usage_within(state, REFRESH_BUDGET).await
}

/// How long one sweep may spend asking owning clients to refresh.
///
/// One client run for the whole sweep, not one per account. A profile is asked
/// by starting the program that owns it and waiting for it to exit (§8.4), and
/// four lapsed profiles asked in turn is four minutes of a caller that looks
/// hung — nothing here or in the CLI times out. So the first account that
/// needs it may spend the lot, and the ones after it are reported without
/// being asked.
pub const REFRESH_BUDGET: std::time::Duration = crate::auth::borrowed::poke::DEADLINE;

/// What a row says about an account the budget ran out before.
const NOT_ASKED: &str = "It was not asked to refresh: one sweep spends at most one client run, \
                         and an earlier account used it. Run the client once in that profile, or \
                         ask again.";

/// The sweep, with its budget stated rather than assumed.
///
/// Separate so the bound can be asserted on without a test that waits a minute
/// to watch it hold.
pub async fn refresh_usage_within(
    state: &ControlState,
    budget: std::time::Duration,
) -> Result<Value, ProxyError> {
    let Some(authorizer) = authorizer(state) else {
        return Err(ProxyError::authentication(
            "there are no credentials to ask with; declare a profile under `[profiles]`, \
             or store a key with `proxenos accounts add-key NAME --provider codex|anthropic`",
        ));
    };

    let accounts = state.credentials.accounts()?;
    // One client for the sweep. Each account still gets its own request with
    // its own credential; what is shared is a connection pool, not a
    // credential.
    let client = reqwest::Client::new();

    let started = std::time::Instant::now();
    let mut rows = Vec::with_capacity(accounts.len());
    for account in &accounts {
        // Read before the ask, not after: what decides whether this account
        // may run a client is what earlier accounts have already spent.
        let may_ask = started.elapsed() < budget;
        // Asked for one at a time. A refusal, an expiry, or a dead endpoint
        // belongs to the account it happened to, and a sweep that abandoned
        // itself on the first one would leave every later row blank — which
        // reads as "no quota left to show" rather than "not asked".
        // §8.3 — once an hour per account, answered or not, and nothing past
        // it. Only a grant is ever asked, so only a grant spends the hour.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        let held = if account.kind == "grant" {
            state.usage.claim_ask(&account.name, now).err()
        } else {
            None
        };
        let asked = match held {
            // Held: the figure already stored, saying why it was not asked.
            // A row that went blank for the hour would read as nothing known.
            Some(at) => Ok(Err(held_detail(at, now))),
            None => ask_for(state, &authorizer, &client, account, may_ask)
                .await
                .map(Ok),
        };
        let mut row = match asked {
            Ok(Err(held)) => match state.usage.latest_for(&account.name) {
                Some(measured) => {
                    let mut row = measured.snapshot.to_json();
                    if let Some(object) = row.as_object_mut() {
                        object.insert("detail".to_owned(), json!(held));
                    }
                    row
                }
                None => json!({ "known": false, "detail": held }),
            },
            Ok(Ok(snapshot)) => {
                // Recorded where the stream path records its own, under the
                // account it was asked for as, and saying it was asked for
                // rather than volunteered.
                state
                    .usage
                    .record_for(Some(&account.name), &snapshot, crate::usage::Source::Fetch);
                snapshot.to_json()
            }
            // Only on a grant, and only where the budget is the reason it
            // could not be asked: appending this to a key's row would explain
            // a refusal that has another cause entirely.
            Err(detail) if !may_ask && account.kind == "grant" => {
                json!({ "known": false, "detail": format!("{detail} {NOT_ASKED}") })
            }
            Err(detail) => json!({ "known": false, "detail": detail }),
        };
        if let Some(object) = row.as_object_mut() {
            object.insert("account".to_owned(), json!(account.name));
            object.insert("provider".to_owned(), json!(account.provider));
            object.insert("serving".to_owned(), json!(account.selected));
        }
        rows.push(row);
    }

    // The serving account's own outcome at the top level, which is the shape
    // this method has always answered with and the shape `usage` answers with.
    // A caller reading only that is untouched by the sweep beneath it.
    let mut answer = rows
        .iter()
        .find(|row| row.get("serving") == Some(&json!(true)))
        .cloned()
        .unwrap_or_else(|| {
            json!({
                "known": false,
                "detail": serving_unavailable(state),
            })
        });
    if let Some(object) = answer.as_object_mut() {
        object.insert("accounts".to_owned(), json!(rows));
    }
    Ok(answer)
}

/// §8.3 `usage.record` — the second provider's own client's figure, as its
/// status line was handed it, filed under the account of that profile.
///
/// The client states the five-hour and seven-day windows in every status
/// line payload of a subscribed session, and that costs nothing. So this is
/// the path a borrowed Claude account's figure normally arrives by, and the
/// quota endpoint is the fallback for an account no session is running on.
///
/// The profile is named the way the client was launched: `config_dir` is its
/// `CLAUDE_CONFIG_DIR`, absent for the stock profile. An account is matched
/// on exactly that, since a stated stock directory is a different profile
/// (§8.4). No match records nothing and says so: a figure filed under a
/// guessed account would be the wrong account's quota with a fresh age.
fn record_usage(state: &ControlState, params: Option<&Value>) -> Result<Value, ProxyError> {
    let params = params.ok_or_else(|| ProxyError::invalid_request("usage.record needs params"))?;
    let config_dir = match params.get("config_dir") {
        None | Some(Value::Null) => None,
        Some(Value::String(dir)) if !dir.is_empty() => Some(std::path::PathBuf::from(dir)),
        Some(_) => {
            return Err(ProxyError::invalid_request(
                "`config_dir` is a directory, or absent for the stock profile",
            ));
        }
    };
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|elapsed| elapsed.as_secs())
        .unwrap_or_default();
    let limits = params.get("rate_limits");
    let windows: Vec<crate::usage::Window> = [("five_hour", 300), ("seven_day", 10_080)]
        .into_iter()
        .filter_map(|(key, minutes)| {
            let window = limits?.get(key)?;
            let used = window.get("used_percentage")?.as_f64()?;
            let resets = window.get("resets_at")?.as_u64()?;
            (used.is_finite() && (0.0..=100.0).contains(&used) && resets > now).then(|| {
                crate::usage::Window {
                    used_percent: used,
                    window_minutes: Some(minutes),
                    resets_at: Some(resets),
                    ..crate::usage::Window::default()
                }
            })
        })
        .collect();
    if windows.is_empty() {
        return Ok(json!({ "recorded": false, "detail": "no window to record" }));
    }

    let same = |a: &std::path::Path, b: &std::path::Path| {
        a == b || std::fs::canonicalize(a).ok() == std::fs::canonicalize(b).ok()
    };
    let (profiles, _) = crate::auth::accounts::profiles_of(&state.config);
    let Some(profile) = profiles.into_iter().find(|profile| {
        profile.provider == crate::auth::store::Provider::Anthropic
            && match (&profile.config_dir, &config_dir) {
                (None, None) => true,
                (Some(a), Some(b)) => same(a, b),
                _ => false,
            }
    }) else {
        return Ok(json!({
            "recorded": false,
            "detail": "no anthropic profile is launched from that directory",
        }));
    };

    // The previous figure with these two windows replaced: the plan, the
    // credit and each model's own window are the endpoint's, and a status
    // line states none of them. A kept window whose reset has passed is
    // dropped rather than given this record's age, since it describes a
    // window back at zero.
    let mut snapshot = state
        .usage
        .latest_for(&profile.name)
        .map(|measured| measured.snapshot)
        .unwrap_or_default();
    // A status line states a window's figure and never the provider's word on
    // it, so a window it replaces passes that word on while it is the same
    // window (the same reset). Dropping it read a window the provider had
    // marked as near its limit as one with nothing to say. The endpoint's
    // reset is RFC 3339 with its fraction cut and the status line's is whole
    // seconds, so a minute either way is the same reset: the next window of
    // the same length resets a whole window later.
    //
    // A window's figure only climbs, so one lower than the kept figure for the
    // same reset is a window the provider started again without moving its
    // reset (measured: a weekly window reset at 99% kept its reset, and its
    // `critical` rode the new 9%). Or it is a session on the same account
    // whose last turn is older than the kept figure. Either way the provider's
    // word on the old figure is not this one's, and each model's own window,
    // which only the endpoint states, may describe a week that is over. The
    // endpoint is the one that can say, so it is asked.
    let same_reset = |a: Option<u64>, b: Option<u64>| matches!((a, b), (Some(a), Some(b)) if a.abs_diff(b) <= 60);
    let mut windows = windows;
    let mut fell = false;
    for new in &mut windows {
        if let Some(kept) = snapshot.windows.iter().find(|kept| {
            !kept.is_stale_at(now)
                && kept.window_minutes == new.window_minutes
                && same_reset(kept.resets_at, new.resets_at)
        }) {
            if new.used_percent < kept.used_percent {
                fell = true;
            } else {
                new.status.clone_from(&kept.status);
            }
        }
    }
    snapshot.windows.retain(|kept| {
        !kept.is_stale_at(now)
            && !windows
                .iter()
                .any(|new| new.window_minutes == kept.window_minutes)
    });
    snapshot.windows.extend(windows);
    state.usage.record_for(
        Some(&profile.name),
        &snapshot,
        crate::usage::Source::StatusLine,
    );
    if !fell {
        return Ok(json!({ "recorded": true, "account": profile.name }));
    }
    let asked = ask_after_a_fall(state, &profile.name, now);
    Ok(json!({ "recorded": true, "account": profile.name, "asked": asked }))
}

/// Ask one account's endpoint in the background, after its status line figure
/// fell, and say whether the ask was started.
///
/// The hour is claimed here, before the answer, so a second fall inside it
/// says `false` at once. The ask itself runs on its own task: the status line
/// waits on this answer, and an endpoint takes longer than a status line may.
/// It never runs the owning client to refresh a lapsed grant, since nobody
/// asked for a program to start. A lapsed grant is refused and the figure
/// stays as recorded.
fn ask_after_a_fall(state: &ControlState, name: &str, now: u64) -> bool {
    let Some(authorizer) = authorizer(state) else {
        return false;
    };
    let Some(account) = state
        .credentials
        .accounts()
        .unwrap_or_default()
        .into_iter()
        .find(|account| account.name == name && account.kind == "grant")
    else {
        return false;
    };
    if state.usage.claim_ask(name, now).is_err() {
        return false;
    }
    let state = state.clone();
    tokio::spawn(async move {
        let client = reqwest::Client::new();
        match ask_for(&state, &authorizer, &client, &account, false).await {
            Ok(snapshot) => {
                state
                    .usage
                    .record_for(Some(&account.name), &snapshot, crate::usage::Source::Fetch)
            }
            Err(detail) => {
                tracing::info!(account = %account.name, %detail, "the quota endpoint asked after a fall did not answer");
            }
        }
    });
    true
}

/// What a row says about an account whose hour is not up.
fn held_detail(asked: u64, now: u64) -> String {
    let minutes = |secs: u64| secs.div_ceil(60).max(1);
    let since = now.saturating_sub(asked);
    format!(
        "It was asked {} min ago, and the quota endpoint is asked at most once an hour. \
         It can be asked again in {} min.",
        since / 60,
        minutes(crate::usage::ASK_EVERY_SECS.saturating_sub(since)),
    )
}

/// One account's figure, asked for on its own credential.
///
/// `Err` is the sentence that row carries instead — never another account's,
/// and never a figure invented for a row that could not be asked.
async fn ask_for(
    state: &ControlState,
    authorizer: &crate::auth::authorize::AccountAuthorizer,
    client: &reqwest::Client,
    account: &crate::auth::store::Account,
    may_ask: bool,
) -> Result<crate::usage::Snapshot, String> {
    // Only where a figure is possible. A key holds no subscription
    // entitlement, and the long-lived subscription token that wears the same
    // stem is refused at the second provider's quota endpoint for want of a
    // scope (§9.4) — so a key of either provider gains nothing from a request
    // that exists to be refused. A grant does: both providers answer one for a
    // grant, which on the second provider is what borrowing made possible
    // (§8.4).
    if account.kind != "grant" {
        return Err(unavailable(state, account).1);
    }

    // A lapsed grant is asked about before it is spent, and the wait is the
    // point: the caller wants the figure that comes after the refresh, and
    // answering first would answer with the grant it was called about. Only
    // where asking can work at all — the rule, and both of its refusals, live
    // in `refresh_borrowed` (§8.4).
    //
    // Off the runtime, because it runs a process and waits for it. Nothing
    // else on this daemon should stop while a client starts up.
    //
    // Where the sweep's budget is spent the account is asked for anyway,
    // without the refresh. A grant that is still live answers as it always
    // did; a lapsed one refuses, and the row says both why it refused and why
    // nothing was run for it.
    if may_ask {
        let credentials = Arc::clone(&state.credentials);
        let asked = account.name.clone();
        tokio::task::spawn_blocking(move || credentials.refresh_borrowed(&asked))
            .await
            .map_err(|error| format!("could not ask for a refresh: {error}"))?
            .map_err(|error| error.message)?;
    }

    let authorization = authorizer
        .authorize(Some(&account.name))
        .await
        .map_err(|error| error.message)?;

    // Each provider states quota at its own endpoint, in its own shape.
    let anthropic = account.provider == crate::auth::store::Provider::Anthropic.as_str();
    let endpoint = if anthropic {
        &state.anthropic_usage_endpoint
    } else {
        &state.usage_endpoint
    };
    let claude_program = state
        .config
        .claude_program
        .as_deref()
        .unwrap_or_else(|| std::path::Path::new(crate::auth::borrowed::poke::PROGRAM));

    let mut snapshot = crate::usage::fetch(client, endpoint, &authorization, claude_program)
        .await
        .map_err(|error| error.message)?;

    // The second provider's quota body states neither the plan nor what the
    // subscription behind the account is doing; its profile endpoint beside it
    // states both, multiplier included. One request answers both, asked at most
    // hourly, and a declined answer leaves each absent rather than invented.
    if anthropic {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|elapsed| elapsed.as_secs())
            .unwrap_or_default();
        let profile = match state.usage.cached_profile(&account.name, now) {
            Some(profile) => Some(profile),
            None => {
                let profile = crate::usage::fetch_anthropic_profile(
                    client,
                    &state.anthropic_profile_endpoint,
                    &authorization,
                    claude_program,
                )
                .await;
                if let Some(profile) = &profile {
                    state.usage.record_profile(&account.name, profile, now);
                }
                profile
            }
        };
        if let Some(profile) = profile {
            if snapshot.plan.is_none() {
                snapshot.plan.clone_from(&profile.plan);
            }
            // An active subscription is silence (§8.4); anything else is the
            // provider's own word, passed through.
            snapshot.subscription_status = profile.stated_status().map(str::to_owned);
        }
    }

    Ok(snapshot)
}
