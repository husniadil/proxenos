//! `docs/api.md` §3 — the control socket.
//!
//! Driven over a real socket, because "the CLI holds no state of its own" is
//! only true if every verb genuinely goes through this interface.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::indexing_slicing)]

use pretty_assertions::assert_eq;
use proxenos::auth::authorize::Authorizer;
use proxenos::auth::store::AccountStore;
use proxenos::auth::store::CredentialStore;
use proxenos::auth::store::Credentials;
use proxenos::auth::store::FileStore;
use proxenos::auth::store::Provider;
use proxenos::catalog::Catalog;
use proxenos::catalog::CatalogSource;
use proxenos::config::ResolvedTier;
use proxenos::control;
use proxenos::control::handler::ControlState;
use proxenos::control::handler::{follow_serving_account, refetch_catalog};
use proxenos::control::protocol::METHODS;
use serde_json::Value;
use serde_json::json;
use std::sync::Arc;

/// An unsigned JWT carrying the given claims. Nothing here verifies one, and
/// nothing should — see the note on the `jwt` module.
fn id_token(claims: Value) -> String {
    use base64::Engine;
    let encode = |value: &[u8]| base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(value);
    format!(
        "{}.{}.{}",
        encode(br#"{"alg":"none"}"#),
        encode(claims.to_string().as_bytes()),
        encode(b"signature")
    )
}

fn tiers() -> Vec<ResolvedTier> {
    vec![
        ResolvedTier {
            effort: None,
            defaulted: false,
            missing: None,
            account: None,
            tier: "opus",
            model: "gpt-5.6-terra".to_owned(),
        },
        ResolvedTier {
            effort: None,
            defaulted: false,
            missing: None,
            account: None,
            tier: "sonnet",
            model: "gpt-5.6-terra".to_owned(),
        },
        ResolvedTier {
            effort: None,
            defaulted: false,
            missing: None,
            account: None,
            tier: "haiku",
            model: "gpt-5.4-mini".to_owned(),
        },
        ResolvedTier {
            effort: None,
            defaulted: false,
            missing: None,
            account: None,
            tier: "fable",
            model: "gpt-5.4-mini".to_owned(),
        },
    ]
}

struct Harness {
    path: std::path::PathBuf,
    /// The configuration file a persisted change is written to — inside the
    /// temp directory, never the operator's.
    config_file: std::path::PathBuf,
    store: Arc<FileStore>,
    /// The file the store reads. Held so a test can write the shape a file
    /// written before a field existed had, which is the only way to assert
    /// what such an account reports.
    credentials_path: std::path::PathBuf,
    /// The same policy the ingress routes turns from. Asserting on this is the
    /// difference between testing that a method echoes a value back and testing
    /// that it moved anything.
    policy: Arc<proxenos::policy::Policy>,
    /// The same store the ingress path writes a quota snapshot into.
    usage: Arc<proxenos::usage::UsageStore>,
    /// The same switches the ingress path would read. Asserting on these is
    /// the difference between testing that a flag round-trips and testing that
    /// the method does anything.
    switches: Arc<proxenos::recorder::Switches>,
    /// The configuration this harness's daemon started from. Held so a
    /// test can switch it off and assert that nothing is left behind.
    config: Arc<proxenos::config::Config>,
    /// The same signal the daemon's own run loop waits on, so a test can assert
    /// a stop actually moved something rather than only answering.
    shutdown: Arc<proxenos::daemon::Shutdown>,
    /// The same conversations the ingress serves, so a test can assert a
    /// switch reached them rather than only reached the store.
    sessions: Arc<proxenos::session::SessionStore>,
    /// The state behind the socket, where a test calls what no method
    /// exposes: the daemon's own loop that follows the grant serving turns.
    /// Held by the harness whose catalog can be fetched again.
    control: Option<ControlState>,
    _dir: tempfile::TempDir,
}

impl Harness {
    async fn start() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("control.sock");
        let store = Arc::new(FileStore::new(dir.path().join("credentials.json")));
        let switches = Arc::new(proxenos::recorder::Switches::default());
        // Bound to the credential store the way the daemon binds it, so a
        // figure recorded here is filed under whoever is selected — which is
        // what every per-account assertion below is about.
        let usage = Arc::new(proxenos::usage::UsageStore::for_accounts(
            Arc::clone(&store) as Arc<dyn AccountStore>,
        ));
        let policy = Arc::new(proxenos::policy::Policy::new(
            proxenos::policy::Snapshot::new(
                tiers(),
                None,
                proxenos::config::CrossAccountTiers::Refused,
            ),
        ));
        // The mapping matches this harness's catalog. A switch re-resolves the
        // mapping from configuration, so a default that names models the
        // catalog does not have would make every switch refuse itself.
        let config = Arc::new(proxenos::config::Config {
            tiers: proxenos::config::Tiers {
                opus: Some("gpt-5.6-terra".into()),
                sonnet: Some("gpt-5.6-terra".into()),
                haiku: Some("gpt-5.6-terra".into()),
                fable: Some("gpt-5.6-terra".into()),
            },
            ..proxenos::config::Config::default()
        });
        let shutdown = Arc::new(proxenos::daemon::Shutdown::default());
        let sessions = Arc::new(proxenos::session::SessionStore::new());

        let state = ControlState {
            supervised: None,
            port: 8787,
            policy: Arc::clone(&policy),
            catalog: Arc::new(CatalogSource::fixed(
                Catalog::parse(
                    r#"{"data":[{"id":"gpt-5.6-terra","context_window":272000},
                                {"id":"gpt-5.4-mini","context_window":200000}]}"#,
                    95.0,
                )
                .unwrap(),
            )),
            credentials: Arc::clone(&store) as Arc<dyn AccountStore>,
            capture: Arc::clone(&switches),
            usage: Arc::clone(&usage),
            refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
            config: Arc::clone(&config),
            shutdown: Arc::clone(&shutdown),
            // No credentials to ask with, and no endpoint that would answer:
            // no test may reach the network.
            tokens: None,
            usage_endpoint: String::new(),
            anthropic_usage_endpoint: String::new(),
            anthropic_profile_endpoint: String::new(),
            // Inside the temp directory, always. A test that could reach an
            // operator's real configuration would be a test that edits the
            // machine it runs on.
            sessions: Arc::clone(&sessions),
            config_path: Some(dir.path().join("config.toml")),
        };

        let socket = path.clone();
        tokio::spawn(async move {
            let _ = control::serve(&socket, state).await;
        });

        // Wait for the socket to appear rather than sleeping a fixed interval.
        for _ in 0..100 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        Self {
            path,
            config_file: dir.path().join("config.toml"),
            credentials_path: dir.path().join("credentials.json"),
            store,
            policy,
            switches,
            usage,
            config,
            shutdown,
            sessions,
            control: None,
            _dir: dir,
        }
    }

    /// The same harness, answering on a socket whose daemon holds this grant.
    async fn with_tokens(self, tokens: Arc<proxenos::auth::grants::Grants>) -> Self {
        let catalog = r#"{"data":[{"id":"gpt-5.6-terra","context_window":272000}]}"#;
        self.respawn_with(catalog, "gpt-5.6-terra", Some(tokens))
            .await
    }

    /// The same harness, answering on a socket whose daemon writes to another
    /// configuration path — for the tests about what a failed write does.
    async fn with_config(self, config_file: std::path::PathBuf) -> Self {
        let harness = Self {
            config_file,
            ..self
        };
        let catalog = r#"{"data":[{"id":"gpt-5.6-terra","context_window":272000},
                                  {"id":"gpt-5.4-mini","context_window":200000}]}"#;
        harness.respawn(catalog, "gpt-5.6-terra").await
    }

    /// The same harness, publishing the caller's client policy — for the tests
    /// about what switching it off leaves behind.
    async fn with_client(self, client: proxenos::config::ClientConfig) -> Self {
        let harness = Self {
            config: Arc::new(proxenos::config::Config {
                client,
                ..proxenos::config::Config::default()
            }),
            ..self
        };
        let catalog = r#"{"data":[{"id":"gpt-5.6-terra","context_window":272000},
                                  {"id":"gpt-5.4-mini","context_window":200000}]}"#;
        harness.respawn(catalog, "gpt-5.4-mini").await
    }

    /// The same harness, whose daemon started from this configuration — for
    /// the tests about a mapping that belongs to one account.
    async fn with_configuration(self, config: proxenos::config::Config) -> Self {
        let harness = Self {
            config: Arc::new(config),
            ..self
        };
        let catalog = r#"{"data":[{"id":"gpt-5.6-terra","context_window":272000},
                                  {"id":"gpt-5.4-mini","context_window":200000}]}"#;
        harness.respawn(catalog, "gpt-5.6-terra").await
    }

    /// The same harness, whose catalog was fetched for the named account.
    async fn with_catalog_for(self, account: &str) -> Self {
        let catalog = r#"{"data":[{"id":"gpt-5.6-terra","context_window":272000}]}"#;
        let catalog = Catalog::parse(catalog, 95.0)
            .unwrap()
            .fetched_for(account.to_owned());
        let path = self._dir.path().join("control-3.sock");
        let policy = Arc::clone(&self.policy);
        let state = ControlState {
            supervised: None,
            port: 8787,
            policy: Arc::clone(&policy),
            catalog: Arc::new(CatalogSource::fixed(catalog)),
            credentials: Arc::clone(&self.store) as Arc<dyn AccountStore>,
            capture: Arc::clone(&self.switches),
            usage: Arc::clone(&self.usage),
            refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
            config: Arc::clone(&self.config),
            shutdown: Arc::clone(&self.shutdown),
            tokens: None,
            usage_endpoint: String::new(),
            anthropic_usage_endpoint: String::new(),
            anthropic_profile_endpoint: String::new(),
            sessions: Arc::clone(&self.sessions),
            config_path: Some(self.config_file.clone()),
        };
        let socket = path.clone();
        tokio::spawn(async move {
            let _ = control::serve(&socket, state).await;
        });
        for _ in 0..100 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Self { path, ..self }
    }

    /// The same harness, whose catalog comes from a real endpoint and can be
    /// fetched again. The daemon starts holding what it fetched for the
    /// account selected now, exactly as `run` does.
    async fn with_catalog_source(self, endpoint: &str) -> Self {
        let tokens = Arc::new(proxenos::auth::grants::Grants::new(
            Arc::clone(&self.store) as Arc<dyn CredentialStore>,
            Arc::new(proxenos::auth::grants::SystemClock),
        ));
        let catalog = Arc::new(CatalogSource::new(
            Catalog::fallback(),
            endpoint.to_owned(),
            String::new(),
            "0.0.0",
            95.0,
        ));
        let authorization = proxenos::auth::authorize::AccountAuthorizer::new(
            Arc::clone(&self.store) as Arc<dyn AccountStore>,
            Arc::clone(&tokens),
        )
        .authorize(None)
        .await
        .expect("a stored grant");
        catalog.refresh(&authorization).await;

        let path = self._dir.path().join("control-4.sock");
        let state = ControlState {
            supervised: None,
            port: 8787,
            policy: Arc::clone(&self.policy),
            catalog,
            credentials: Arc::clone(&self.store) as Arc<dyn AccountStore>,
            capture: Arc::clone(&self.switches),
            usage: Arc::clone(&self.usage),
            refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
            config: Arc::clone(&self.config),
            shutdown: Arc::clone(&self.shutdown),
            tokens: Some(tokens),
            usage_endpoint: String::new(),
            anthropic_usage_endpoint: String::new(),
            anthropic_profile_endpoint: String::new(),
            sessions: Arc::clone(&self.sessions),
            config_path: Some(self.config_file.clone()),
        };
        let held = Some(state.clone());
        let socket = path.clone();
        tokio::spawn(async move {
            let _ = control::serve(&socket, state).await;
        });
        for _ in 0..100 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Self {
            path,
            control: held,
            ..self
        }
    }

    /// A harness whose catalog and single mapped model are the caller's, for
    /// tests about what a particular window produces.
    async fn with_catalog(catalog: &str, model: &str) -> Self {
        let harness = Self::start().await;
        harness.respawn(catalog, model).await
    }

    async fn respawn(self, catalog: &str, model: &str) -> Self {
        self.respawn_with(catalog, model, None).await
    }

    async fn respawn_with(
        self,
        catalog: &str,
        model: &str,
        tokens: Option<Arc<proxenos::auth::grants::Grants>>,
    ) -> Self {
        let tiers: Vec<ResolvedTier> = ["opus", "sonnet", "haiku", "fable"]
            .into_iter()
            .map(|tier| ResolvedTier {
                effort: None,
                defaulted: false,
                missing: None,
                account: None,
                tier,
                model: model.to_owned(),
            })
            .collect();

        let path = self._dir.path().join("control-2.sock");
        // Seeded from the configuration this daemon "started from", exactly
        // as startup seeds the real one.
        let policy = Arc::new(proxenos::policy::Policy::new(
            proxenos::policy::Snapshot::new(tiers, None, self.config.cross_account_policy()),
        ));
        let state = ControlState {
            supervised: None,
            port: 8787,
            policy: Arc::clone(&policy),
            catalog: Arc::new(CatalogSource::fixed(Catalog::parse(catalog, 95.0).unwrap())),
            credentials: Arc::clone(&self.store) as Arc<dyn AccountStore>,
            capture: Arc::clone(&self.switches),
            usage: Arc::clone(&self.usage),
            refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
            config: Arc::clone(&self.config),
            shutdown: Arc::clone(&self.shutdown),
            tokens,
            usage_endpoint: String::new(),
            anthropic_usage_endpoint: String::new(),
            anthropic_profile_endpoint: String::new(),
            sessions: Arc::clone(&self.sessions),
            config_path: Some(self.config_file.clone()),
        };

        let socket = path.clone();
        tokio::spawn(async move {
            let _ = control::serve(&socket, state).await;
        });
        for _ in 0..100 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }

        Self {
            path,
            policy,
            ..self
        }
    }

    /// The same harness, whose daemon can ask a quota endpoint — a loopback
    /// stand-in, never the network.
    ///
    /// Held apart from `respawn_with` because the endpoint is the whole point:
    /// every other spawn here sets it empty precisely so no test can reach out.
    async fn with_quota_endpoint(self, endpoint: &str) -> Self {
        let tokens = Arc::new(proxenos::auth::grants::Grants::new(
            Arc::clone(&self.store) as Arc<dyn CredentialStore>,
            Arc::new(proxenos::auth::grants::SystemClock),
        ));
        let path = self._dir.path().join("control-quota.sock");
        let state = ControlState {
            supervised: None,
            port: 8787,
            policy: Arc::clone(&self.policy),
            catalog: Arc::new(CatalogSource::fixed(
                Catalog::parse(
                    r#"{"data":[{"id":"gpt-5.6-terra","context_window":272000}]}"#,
                    95.0,
                )
                .unwrap(),
            )),
            credentials: Arc::clone(&self.store) as Arc<dyn AccountStore>,
            capture: Arc::clone(&self.switches),
            usage: Arc::clone(&self.usage),
            refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
            config: Arc::clone(&self.config),
            shutdown: Arc::clone(&self.shutdown),
            tokens: Some(tokens),
            usage_endpoint: endpoint.to_owned(),
            anthropic_usage_endpoint: String::new(),
            anthropic_profile_endpoint: String::new(),
            sessions: Arc::clone(&self.sessions),
            config_path: Some(self.config_file.clone()),
        };
        let socket = path.clone();
        tokio::spawn(async move {
            let _ = control::serve(&socket, state).await;
        });
        for _ in 0..100 {
            if path.exists() {
                break;
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        Self { path, ..self }
    }

    async fn call(&self, method: &str) -> Result<Value, proxenos::error::ProxyError> {
        control::call(&self.path, method, None).await
    }

    /// A call with parameters, whose error is reduced to its message — every
    /// assertion here is about what the refusal says, not about its code.
    async fn call_with(&self, method: &str, params: Value) -> Result<Value, String> {
        control::call(&self.path, method, Some(params))
            .await
            .map_err(|error| error.message)
    }
}

/// Every documented method answers over the socket. A method in the vocabulary
/// that the daemon does not know is a contract this project has already
/// published and cannot honour.
#[tokio::test]
async fn every_documented_method_is_answered() {
    let harness = Harness::start().await;

    for method in METHODS {
        let result = harness.call(method).await;
        match result {
            Ok(_) => {}
            Err(error) => assert!(
                !error.message.contains("unknown method"),
                "`{method}` is documented but the daemon does not know it"
            ),
        }
    }
}

/// `status` publishes the same vocabulary, so a front-end can establish a
/// method is there instead of comparing versions (§12). The two lists must be
/// the same one: a method answered but not published is one no caller will
/// use, and a method published but not answered is the contract above.
#[tokio::test]
async fn status_publishes_every_method_it_answers() {
    let harness = Harness::start().await;

    let status = harness.call("status").await.unwrap();
    let published: Vec<&str> = status["methods"]
        .as_array()
        .expect("status carries methods")
        .iter()
        .map(|method| method.as_str().expect("a method is a string"))
        .collect();
    assert_eq!(published, METHODS.to_vec(), "{status}");
}

#[tokio::test]
async fn incidents_are_answered_before_any_page_was_asked() {
    let harness = Harness::start().await;

    let answer = harness.call("incidents").await.unwrap();
    assert_eq!(answer["incidents"], serde_json::json!([]));
    assert_eq!(answer["providers"], serde_json::json!([]));
    assert!(answer["checked_at"].is_null(), "{answer}");

    // The same list rides on `usage`, beside the quota.
    let usage = harness.call("usage").await.unwrap();
    assert_eq!(usage["incidents"], serde_json::json!([]));
}

#[tokio::test]
async fn an_unknown_method_is_refused_by_name() {
    let harness = Harness::start().await;

    let error = harness
        .call("definitely.not.a.method")
        .await
        .expect_err("an unknown method should fail");

    assert!(
        error.message.contains("definitely.not.a.method"),
        "{}",
        error.message
    );
}

#[tokio::test]
async fn status_reports_the_base_url_and_tiers() {
    let harness = Harness::start().await;

    let status = harness.call("status").await.unwrap();

    assert_eq!(status["base_url"], json!("http://127.0.0.1:8787"));
    assert_eq!(status["auth"]["connected"], json!(false));
    assert_eq!(status["tiers"]["haiku"], json!("gpt-5.4-mini"));
    // Whether the mapping was validated against a real catalog or merely
    // against the fallback list. A caller that cannot tell would report an
    // unvalidated mapping as a validated one.
    assert_eq!(status["catalog_authoritative"], json!(true));
    // Whether a tier may pin another account, stated so a front-end knows
    // before it asks rather than from the refusal. The harness grants none.
    assert_eq!(status["cross_account_tiers"], json!(false));
    let tiers = harness.call("tiers").await.unwrap();
    assert_eq!(tiers["cross_account_tiers"], json!(false));
}

#[tokio::test]
async fn status_reflects_stored_credentials() {
    let harness = Harness::start().await;
    harness
        .store
        .save(&Credentials {
            access_token: "a".to_owned(),
            refresh_token: "r".to_owned(),
            id_token: None,
            account_id: Some("acct_9".to_owned()),
            expires_at: Some(9_999_999_999),
        })
        .unwrap();

    let status = harness.call("status").await.unwrap();

    assert_eq!(status["auth"]["connected"], json!(true));
    assert_eq!(status["auth"]["account_id"], json!("acct_9"));
}

/// The plan and the identity behind the grant are reported, because they are
/// the local half of an explanation the backend never gives.
///
/// A refusal names the value it rejected — an effort, a model — and not the
/// entitlement that was missing. Knowing the plan is what turns that into a
/// checkable fact instead of a guess.
#[tokio::test]
async fn status_reports_the_plan_and_identity_behind_the_grant() {
    let harness = Harness::start().await;
    harness
        .store
        .save(&Credentials {
            access_token: "a".to_owned(),
            refresh_token: "r".to_owned(),
            id_token: Some(id_token(json!({
                "email": "someone@example.com",
                "https://api.openai.com/auth": {
                    "chatgpt_account_id": "acct_9",
                    "chatgpt_plan_type": "plus",
                },
            }))),
            account_id: Some("acct_9".to_owned()),
            expires_at: Some(9_999_999_999),
        })
        .unwrap();

    let status = harness.call("status").await.unwrap();

    assert_eq!(status["auth"]["plan"], json!("plus"));
    assert_eq!(status["auth"]["email"], json!("someone@example.com"));
    assert_eq!(status["auth"]["expires_at"], json!(9_999_999_999u64));
}

/// A grant whose token says nothing claims nothing. An absent plan is absent,
/// never defaulted — a guessed "free" would explain away a refusal that has
/// some other cause, and a guessed "plus" would deny one that is real.
#[tokio::test]
async fn status_claims_no_plan_it_was_not_told() {
    let harness = Harness::start().await;
    harness
        .store
        .save(&Credentials {
            access_token: "a".to_owned(),
            refresh_token: "r".to_owned(),
            id_token: None,
            account_id: Some("acct_9".to_owned()),
            expires_at: None,
        })
        .unwrap();

    let status = harness.call("status").await.unwrap();

    assert_eq!(status["auth"]["connected"], json!(true));
    assert!(status["auth"]["plan"].is_null());
    assert!(status["auth"]["email"].is_null());
}

/// A tier mapped onto a model the catalog withholds is named in `status`.
///
/// It passed validation — the catalog knows the id — so nothing else in the
/// system would ever mention that the model is not among the ones on offer.
#[tokio::test]
async fn status_names_a_tier_mapped_onto_a_withheld_model() {
    let harness = Harness::start().await;

    let status = harness.call("status").await.unwrap();

    // The harness maps nothing hidden, so there is nothing to report — and the
    // field is present and empty rather than absent, so a caller can tell
    // "nothing withheld" from "this daemon does not report it".
    assert_eq!(status["unlisted_tiers"], json!([]));
}

/// `accounts.remove` clears credentials, and is safe to run twice.
#[tokio::test]
async fn removing_clears_credentials() {
    let harness = Harness::start().await;
    harness
        .store
        .save(&Credentials {
            access_token: "a".to_owned(),
            refresh_token: "r".to_owned(),
            id_token: None,
            account_id: None,
            expires_at: None,
        })
        .unwrap();

    harness.call("accounts.remove").await.unwrap();
    assert!(harness.store.load().unwrap().is_none());

    harness.call("accounts.remove").await.unwrap();
}

/// §2.1 — all four tier variables, plus the context floor. `WebFetch` runs on
/// the haiku tier, so an unmapped haiku breaks it in a way that looks unrelated
/// to tier mapping.
#[tokio::test]
async fn env_emits_all_four_tiers_and_the_context_floor() {
    let harness = Harness::start().await;

    let result = harness.call("env").await.unwrap();
    let variables: Vec<(String, String)> = result["variables"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| {
            (
                entry[0].as_str().unwrap().to_owned(),
                entry[1].as_str().unwrap().to_owned(),
            )
        })
        .collect();

    let names: Vec<&str> = variables.iter().map(|(name, _)| name.as_str()).collect();

    for required in [
        "ANTHROPIC_BASE_URL",
        "ANTHROPIC_AUTH_TOKEN",
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_FABLE_MODEL",
        "CLAUDE_CODE_DISABLE_1M_CONTEXT",
    ] {
        assert!(
            names.contains(&required),
            "{required} is missing from `env`"
        );
    }

    let lookup = |name: &str| {
        variables
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.clone())
            .unwrap()
    };

    assert_eq!(lookup("ANTHROPIC_BASE_URL"), "http://127.0.0.1:8787");
    assert_eq!(lookup("ANTHROPIC_DEFAULT_HAIKU_MODEL"), "gpt-5.4-mini");
    assert_eq!(lookup("CLAUDE_CODE_DISABLE_1M_CONTEXT"), "1");
    // The translating path cannot carry `safeguards` / `safeguard_results`, so
    // the client is told up front to run auto mode's classifier itself rather
    // than discover the gap mid-session and stop to say so.
    assert_eq!(lookup("CLAUDE_CODE_AUTO_MODE_SERVER"), "0");
}

/// The token is required for the client's sake and its value is ignored, so it
/// must not look like a real one.
#[tokio::test]
async fn the_emitted_auth_token_is_visibly_a_placeholder() {
    let harness = Harness::start().await;
    let result = harness.call("env").await.unwrap();
    let rendered = result.to_string();

    assert!(rendered.contains("\"ANTHROPIC_AUTH_TOKEN\",\"unused\""));
}

#[tokio::test]
async fn models_lists_windows_and_says_where_they_came_from() {
    let harness = Harness::start().await;

    let result = harness.call("models").await.unwrap();

    assert_eq!(result["authoritative"], json!(true));

    // Looked up rather than indexed: the order is the catalog's own and says
    // nothing about the contract. Indexing made this test fail when two model
    // ids simply sorted differently.
    let terra = result["models"]
        .as_array()
        .unwrap()
        .iter()
        .find(|model| model["id"] == json!("gpt-5.6-terra"))
        .expect("the mapped model should be listed");

    assert_eq!(terra["context_window"], json!(272_000));
}

/// A model with no known window reports null, not a number. Any figure here
/// would be invented.
#[tokio::test]
async fn an_unknown_window_is_reported_as_null() {
    let dir = tempfile::tempdir().unwrap();
    let state = ControlState {
        supervised: None,
        port: 1,
        policy: Arc::new(proxenos::policy::Policy::new(
            proxenos::policy::Snapshot::new(
                tiers(),
                None,
                proxenos::config::CrossAccountTiers::Refused,
            ),
        )),
        catalog: Arc::new(CatalogSource::fixed(Catalog::fallback())),
        credentials: Arc::new(FileStore::new(dir.path().join("c.json"))),
        capture: Arc::new(proxenos::recorder::Switches::default()),
        usage: Arc::new(proxenos::usage::UsageStore::default()),
        refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
        config: Arc::new(proxenos::config::Config::default()),
        shutdown: Arc::new(proxenos::daemon::Shutdown::default()),
        tokens: None,
        usage_endpoint: String::new(),
        anthropic_usage_endpoint: String::new(),
        anthropic_profile_endpoint: String::new(),
        sessions: Arc::new(proxenos::session::SessionStore::new()),
        config_path: None,
    };

    let response = control::answer(
        &state,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "models" }).to_string(),
    )
    .await;
    let result = response.result.unwrap();

    assert_eq!(result["authoritative"], json!(false));
    assert_eq!(result["models"][0]["context_window"], Value::Null);
}

/// Quota that has never been reported is unknown, not zero. A zeroed window
/// reads as "no quota used" rather than "not yet known".
#[tokio::test]
async fn unseen_quota_reports_unknown_rather_than_zero() {
    let harness = Harness::start().await;

    let usage = harness.call("usage").await.unwrap();

    assert_eq!(usage["known"], json!(false));
    assert!(usage.get("used_percent").is_none());
}

/// `usage` names the models this daemon serves.
///
/// That is what lets a globally-configured status line tell a session running
/// through this proxy from one running against its own provider. Reported
/// whether or not a quota has been seen, because the question is about which
/// session is asking rather than about the answer.
#[tokio::test]
async fn usage_names_the_models_this_daemon_serves() {
    let harness = Harness::start().await;

    let usage = harness.call("usage").await.unwrap();
    let served: Vec<&str> = usage["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| model.as_str().unwrap())
        .collect();

    assert!(served.contains(&"gpt-5.6-terra"));
    assert!(served.contains(&"gpt-5.4-mini"));
    // Each id once, however many tiers map to it.
    assert_eq!(served.len(), 2);
}

/// Starting a capture over the socket changes what the daemon captures.
///
/// Asserted on the switches the ingress path actually reads, not only on what
/// `status` reports back. A method that reports success and changes nothing is
/// the failure this project refuses everywhere else, and only the first of
/// those two assertions can catch it.
#[tokio::test]
async fn recording_can_be_started_and_stopped() {
    let harness = Harness::start().await;

    assert_eq!(
        harness.call("status").await.unwrap()["recording"],
        json!(false)
    );

    control::call(
        &harness.path,
        "record.start",
        Some(json!({ "mode": "ingress" })),
    )
    .await
    .unwrap();
    assert!(harness.switches.ingress(), "ingress capture should be on");
    assert!(
        !harness.switches.upstream(),
        "and the mode that spends quota should not have been started for it"
    );
    assert_eq!(
        harness.call("status").await.unwrap()["recording"],
        json!(true)
    );

    harness.call("record.stop").await.unwrap();
    assert!(!harness.switches.ingress());
    assert_eq!(
        harness.call("status").await.unwrap()["recording"],
        json!(false)
    );
}

/// The costly mode has to be named. It bills every turn that follows, so it is
/// never what an unqualified `record.start` means.
#[tokio::test]
async fn upstream_capture_must_be_asked_for_by_name() {
    let harness = Harness::start().await;

    control::call(&harness.path, "record.start", None)
        .await
        .unwrap();
    assert!(harness.switches.ingress());
    assert!(!harness.switches.upstream());

    control::call(
        &harness.path,
        "record.start",
        Some(json!({ "mode": "upstream" })),
    )
    .await
    .unwrap();
    assert!(harness.switches.upstream());
}

/// A mode nobody implements is refused rather than silently treated as the
/// default, which would start the wrong capture and report success.
#[tokio::test]
async fn an_unknown_capture_mode_is_refused() {
    let harness = Harness::start().await;

    let error = control::call(
        &harness.path,
        "record.start",
        Some(json!({ "mode": "sideways" })),
    )
    .await
    .expect_err("an unknown mode should be refused");

    assert!(error.message.contains("sideways"), "{}", error.message);
    assert!(!harness.switches.ingress());
    assert!(!harness.switches.upstream());
}

/// A malformed line does not take the connection down with it.
#[tokio::test]
async fn a_malformed_request_is_reported_without_closing_the_socket() {
    let dir = tempfile::tempdir().unwrap();
    let state = ControlState {
        supervised: None,
        port: 1,
        policy: Arc::new(proxenos::policy::Policy::new(
            proxenos::policy::Snapshot::new(
                tiers(),
                None,
                proxenos::config::CrossAccountTiers::Refused,
            ),
        )),
        catalog: Arc::new(CatalogSource::fixed(Catalog::fallback())),
        credentials: Arc::new(FileStore::new(dir.path().join("c.json"))),
        capture: Arc::new(proxenos::recorder::Switches::default()),
        usage: Arc::new(proxenos::usage::UsageStore::default()),
        refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
        config: Arc::new(proxenos::config::Config::default()),
        shutdown: Arc::new(proxenos::daemon::Shutdown::default()),
        tokens: None,
        usage_endpoint: String::new(),
        anthropic_usage_endpoint: String::new(),
        anthropic_profile_endpoint: String::new(),
        sessions: Arc::new(proxenos::session::SessionStore::new()),
        config_path: None,
    };

    let response = control::answer(&state, "{ not json").await;
    assert_eq!(response.error.map(|error| error.code), Some(-32700));

    // The next request on the same connection still works.
    let response = control::answer(
        &state,
        &json!({ "jsonrpc": "2.0", "id": 2, "method": "status" }).to_string(),
    )
    .await;
    assert!(response.result.is_some());
}

/// The socket can clear credentials, so the filesystem is its access control.
#[cfg(unix)]
#[tokio::test]
async fn the_socket_is_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let harness = Harness::start().await;
    let mode = std::fs::metadata(&harness.path)
        .unwrap()
        .permissions()
        .mode();

    assert_eq!(
        mode & 0o077,
        0,
        "the control socket must not be reachable by others"
    );
}

// ---------------------------------------------------------------------------
// Rendering. Presentation only — the daemon decides what is true.
// ---------------------------------------------------------------------------

use proxenos::render;

#[tokio::test]
async fn env_renders_as_shell_exports() {
    let harness = Harness::start().await;
    let result = harness.call("env").await.unwrap();

    let rendered = render::env_shell(&result);

    assert!(rendered.contains("export ANTHROPIC_BASE_URL=http://127.0.0.1:8787"));
    assert!(rendered.contains("export ANTHROPIC_DEFAULT_HAIKU_MODEL=gpt-5.4-mini"));
    assert!(rendered.contains("export CLAUDE_CODE_DISABLE_1M_CONTEXT=1"));
}

#[tokio::test]
async fn env_renders_as_a_settings_fragment() {
    let harness = Harness::start().await;
    let result = harness.call("env").await.unwrap();

    let parsed: Value = serde_json::from_str(&render::settings_json(&result)).unwrap();

    assert_eq!(
        parsed["env"]["ANTHROPIC_DEFAULT_FABLE_MODEL"],
        json!("gpt-5.4-mini")
    );
    assert_eq!(parsed["env"]["CLAUDE_CODE_DISABLE_1M_CONTEXT"], json!("1"));
}

/// The payload carries both halves of what a client needs, under names of their
/// own. A caller reading only `variables` is untouched by this, which is what
/// makes it safe to add underneath one that already exists.
#[tokio::test]
async fn the_env_payload_carries_the_client_policy_beside_the_variables() {
    let harness = Harness::start().await;
    let result = harness.call("env").await.unwrap();

    assert!(
        result["variables"].is_array(),
        "the existing half must keep its shape: {result}"
    );
    assert_eq!(
        result["settings"],
        json!({
            "permissions": { "deny": ["Skill(claude-api)"] },
            "disableClaudeAiConnectors": true,
            "remoteControlAtStartup": false,
            "attribution": { "commit": "" },
        })
    );
}

/// The one payload both launch surfaces read carries the attribution opt-out.
///
/// `proxenos env` renders this document and `proxenos exec` passes it to the
/// client as `--settings`; both read the same `settings` object off the same
/// control call, so asserting it here covers both deliveries.
#[tokio::test]
async fn the_launch_settings_disable_commit_attribution() {
    let harness = Harness::start().await;
    let result = harness.call("env").await.unwrap();

    assert_eq!(result["settings"]["attribution"], json!({ "commit": "" }));

    let parsed: Value = serde_json::from_str(&render::settings_json(&result)).unwrap();
    assert_eq!(
        parsed["attribution"],
        json!({ "commit": "" }),
        "the rendered document is what a client actually reads: {parsed}"
    );
}

/// The connector opt-out is the one piece of client policy with an environment
/// half. `disableClaudeAiConnectors` silences the client's notice; this
/// variable is the client's documented switch for the claude.ai-hosted servers
/// themselves. One configuration key, both renderings — an export-only launch
/// (`proxenos env`) otherwise runs with the connectors it asked to disable.
#[tokio::test]
async fn disabling_connectors_also_reaches_the_environment() {
    let harness = Harness::start().await;
    let result = harness.call("env").await.unwrap();

    let variables = render::variables(&result);
    assert!(
        variables
            .iter()
            .any(|(name, value)| name == "ENABLE_CLAUDEAI_MCP_SERVERS" && value == "false"),
        "the connector half of the policy has an environment variable and it is missing: {result}"
    );
}

/// One document, complete on its own.
///
/// Measured: a settings file's `env` key routes without help. A client started
/// with no `ANTHROPIC_*` in its environment, reading only this document, still
/// reached the proxy. So this rendering is not half a configuration waiting for
/// an `eval` — it is the whole thing, and it carries the policy an export
/// cannot.
#[tokio::test]
async fn the_settings_rendering_is_a_complete_configuration() {
    let harness = Harness::start().await;
    let result = harness.call("env").await.unwrap();

    let parsed: Value = serde_json::from_str(&render::settings_json(&result)).unwrap();

    assert_eq!(
        parsed["env"]["ANTHROPIC_BASE_URL"],
        json!("http://127.0.0.1:8787")
    );
    assert_eq!(
        parsed["permissions"]["deny"],
        json!(["Skill(claude-api)"]),
        "the policy half belongs in the same document as the routing half"
    );
    assert_eq!(parsed["disableClaudeAiConnectors"], json!(true));
}

/// Shell exports carry routing and say so.
///
/// A deny rule has no environment variable — checked against the whole settings
/// schema, there is none — so this rendering is incomplete by construction. The
/// comment is the only place a reader finds that out at the moment it matters,
/// and `eval` steps over it.
#[tokio::test]
async fn shell_exports_name_what_they_cannot_carry() {
    let harness = Harness::start().await;
    let result = harness.call("env").await.unwrap();

    let rendered = render::env_shell(&result);

    assert!(
        rendered.contains("export ANTHROPIC_BASE_URL=http://127.0.0.1:8787"),
        "{rendered}"
    );
    assert!(
        !rendered.contains("Skill(claude-api)"),
        "a deny rule is not an environment variable: {rendered}"
    );
    assert!(
        rendered.lines().any(|line| line.starts_with('#')),
        "the gap has to be stated where it is discovered: {rendered}"
    );
    assert!(
        rendered.contains("settings"),
        "the comment has to name the rendering that does carry it: {rendered}"
    );
}

/// Switched off leaves nothing behind.
///
/// The absent key is the assertion. A document that always carries an empty
/// `permissions` block would look like a policy to whoever merges it, and
/// merging an empty deny list over a real one is how a rule disappears.
#[tokio::test]
async fn a_client_policy_switched_off_leaves_no_trace() {
    let harness = Harness::start()
        .await
        .with_client(proxenos::config::ClientConfig {
            deny_skills: Some(Vec::new()),
            disable_connectors: false,
            disable_remote_control: false,
            disable_commit_attribution: false,
        })
        .await;
    let result = harness.call("env").await.unwrap();

    // Present and empty: see `the_policy_half_is_present_and_empty_rather_than_absent`
    // for why absence has to stay reserved for a daemon that predates this.
    assert_eq!(result["settings"], json!({}), "{result}");

    let parsed: Value = serde_json::from_str(&render::settings_json(&result)).unwrap();
    assert!(parsed["env"].is_object(), "{parsed}");
    assert!(parsed.get("permissions").is_none(), "{parsed}");
    assert!(
        parsed.get("disableClaudeAiConnectors").is_none(),
        "{parsed}"
    );

    let rendered = render::env_shell(&result);
    assert!(
        !rendered.lines().any(|line| line.starts_with('#')),
        "there is no gap left to warn about: {rendered}"
    );

    assert!(
        !render::variables(&result)
            .iter()
            .any(|(name, _)| name == "ENABLE_CLAUDEAI_MCP_SERVERS"),
        "a policy switched off must not leave its environment half behind: {result}"
    );
}

/// An all-relay launch carries no skill deny by default.
///
/// The default deny exists because the bundled skill documents the second
/// provider's API — the wrong reference for a session translated to the first,
/// and a 73,000–93,000-byte load either way. A session whose every turn is
/// relayed is served by the very provider the skill documents, so the default
/// has nothing to protect and stays out of the document. An explicit
/// `client.deny_skills` stays the operator's own rule and applies on either
/// path.
#[tokio::test]
async fn an_all_relay_launch_carries_no_skill_deny_by_default() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("relay", "relay-key-value", Provider::Anthropic)
        .unwrap();
    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": {
                "opus": "claude-opus-5",
                "sonnet": "claude-sonnet-5",
                "haiku": "claude-haiku-4-5",
                "fable": "claude-fable-5",
            }}),
        )
        .await
        .unwrap();

    let result = harness.call("env").await.unwrap();
    assert_eq!(
        result["settings"],
        json!({
            "disableClaudeAiConnectors": true,
            "remoteControlAtStartup": false,
            "attribution": { "commit": "" },
        }),
        "{result}"
    );

    // And status reports what a launch would actually apply, so the reader is
    // not sent chasing a rule that is not in force.
    let status = harness.call("status").await.unwrap();
    assert_eq!(status["client"]["deny_skills"], json!([]));
}

/// `models` for a serving account on the second provider answers from the
/// built-in second-provider list, windows included.
///
/// That provider's list endpoint names ids but states no windows, so the
/// windows here are curated from its published documentation rather than
/// fetched — and the payload says `curated`, so no renderer presents the list
/// as a fetch that failed.
#[tokio::test]
async fn models_for_a_relay_account_lists_the_second_providers_models() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("relay", "relay-key-value", Provider::Anthropic)
        .unwrap();

    let result = harness.call("models").await.unwrap();
    let windows: std::collections::BTreeMap<&str, Option<u64>> = result["models"]
        .as_array()
        .unwrap()
        .iter()
        .map(|model| {
            (
                model["id"].as_str().unwrap(),
                model["context_window"].as_u64(),
            )
        })
        .collect();

    // The million-token window belongs to the `[1m]`-suffixed id — the
    // client's own long-context selector, relayed verbatim — and the plain id
    // stays at the standard window. Fable 5.2's standard window is the
    // million, with no variant.
    assert_eq!(windows.len(), 24, "{result}");
    assert_eq!(windows["claude-fable-5-2"], Some(1_000_000), "{result}");
    assert!(!windows.contains_key("claude-fable-5-2[1m]"), "{result}");
    for plain in [
        "claude-fable-5-1",
        "claude-fable-5",
        "claude-opus-5-5",
        "claude-opus-5",
        "claude-sonnet-5-5",
        "claude-sonnet-5",
        "claude-haiku-5-5",
        "claude-opus-4-8",
        "claude-opus-4-7",
        "claude-opus-4-6",
        "claude-opus-4-5",
        "claude-sonnet-4-6",
        "claude-sonnet-4-5",
        "claude-haiku-4-5",
    ] {
        assert_eq!(windows[plain], Some(200_000), "{plain}");
    }
    for long in [
        "claude-fable-5-1[1m]",
        "claude-fable-5[1m]",
        "claude-opus-5-5[1m]",
        "claude-opus-5[1m]",
        "claude-sonnet-5-5[1m]",
        "claude-sonnet-5[1m]",
        "claude-haiku-5-5[1m]",
        "claude-opus-4-8[1m]",
        "claude-opus-4-7[1m]",
    ] {
        assert_eq!(windows[long], Some(1_000_000), "{long}");
    }
    assert_eq!(result["curated"], json!(true));

    let rendered = render::models(&result, None);
    assert!(rendered.contains("claude-opus-4-7"), "{rendered}");
    assert!(
        !rendered.contains("fallback list"),
        "curated is not a failed fetch: {rendered}"
    );
}

/// Every launch forces the client's tool search on.
///
/// The client disables deferred tool loading the moment its base URL is not a
/// first-party host — it cannot know what stands behind the proxy, so it
/// assumes not. Both paths carry the contract: the relay forwards
/// `defer_loading` and `tool_reference` verbatim to a backend that runs the
/// search itself, and the translating path carries client-driven discovery
/// (`proxy-behavior.md` §2.5). Measured on both, live: an MCP set costing
/// ~101k tokens loaded up front defers to zero and the turns succeed.
#[tokio::test]
async fn every_launch_forces_tool_search_on() {
    let harness = Harness::start().await;

    // The translating default.
    let translated = harness.call("env").await.unwrap();
    assert!(
        render::variables(&translated)
            .iter()
            .any(|(name, value)| name == "ENABLE_TOOL_SEARCH" && value == "true"),
        "{translated}"
    );

    harness
        .store
        .add_key("relay", "relay-key-value", Provider::Anthropic)
        .unwrap();
    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": {
                "opus": "claude-opus-5",
                "sonnet": "claude-sonnet-5",
                "haiku": "claude-haiku-4-5",
                "fable": "claude-fable-5",
            }}),
        )
        .await
        .unwrap();

    // And the relayed one.
    let relayed = harness.call("env").await.unwrap();
    assert!(
        render::variables(&relayed)
            .iter()
            .any(|(name, value)| name == "ENABLE_TOOL_SEARCH" && value == "true"),
        "{relayed}"
    );
}

/// The status catalog line for a relay-serving daemon says what the list is —
/// curated — rather than reporting a validation that was never owed. The
/// first provider's catalog has nothing to say about these ids (§9.1).
#[tokio::test]
async fn status_for_a_relay_account_reports_a_curated_catalog() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("relay", "relay-key-value", Provider::Anthropic)
        .unwrap();

    let result = harness.call("status").await.unwrap();
    let rendered = render::status(&result);
    assert!(!rendered.contains("has not been validated"), "{rendered}");
    assert!(rendered.contains("curated"), "{rendered}");
}

/// The client refuses a denied skill with "Skill execution blocked by
/// permission rules" and names nobody. This is where the person holding that
/// message finds out what blocked it and which key to change.
#[tokio::test]
async fn status_names_the_client_policy_and_the_key_that_sets_it() {
    let harness = Harness::start().await;
    let result = harness.call("status").await.unwrap();

    assert_eq!(result["client"]["deny_skills"], json!(["claude-api"]));
    assert_eq!(result["client"]["disable_connectors"], json!(true));

    let rendered = render::status(&result);
    assert!(
        rendered.contains("claude-api"),
        "the blocked skill has to be named: {rendered}"
    );
    assert!(
        rendered.contains("deny_skills"),
        "and so has the key that undoes it: {rendered}"
    );
}

/// Nothing denied, nothing said. A status line reporting an empty policy would
/// have the reader looking for a rule that is not there.
#[tokio::test]
async fn status_stays_quiet_when_nothing_is_denied() {
    let harness = Harness::start()
        .await
        .with_client(proxenos::config::ClientConfig {
            deny_skills: Some(Vec::new()),
            disable_connectors: true,
            disable_remote_control: true,
            disable_commit_attribution: false,
        })
        .await;
    let result = harness.call("status").await.unwrap();

    let rendered = render::status(&result);
    assert!(
        !rendered.contains("deny_skills"),
        "there is no denial to attribute: {rendered}"
    );
}

/// The rendered status names the plan and the account, because that is the
/// surface a person reads when a turn was refused and they want to know why.
#[tokio::test]
async fn the_rendered_status_names_the_plan_and_the_account() {
    let harness = Harness::start().await;
    harness
        .store
        .save(&Credentials {
            access_token: "a".to_owned(),
            refresh_token: "r".to_owned(),
            id_token: Some(id_token(json!({
                "email": "someone@example.com",
                "https://api.openai.com/auth": { "chatgpt_plan_type": "free" },
            }))),
            account_id: Some("acct_9".to_owned()),
            expires_at: Some(9_999_999_999),
        })
        .unwrap();

    let rendered = render::status(&harness.call("status").await.unwrap());

    assert!(rendered.contains("free"), "{rendered}");
    assert!(rendered.contains("someone@example.com"), "{rendered}");
}

/// An unknown plan says so rather than printing a blank or a guess.
#[tokio::test]
async fn the_rendered_status_does_not_invent_a_plan() {
    let harness = Harness::start().await;
    harness
        .store
        .save(&Credentials {
            access_token: "a".to_owned(),
            refresh_token: "r".to_owned(),
            id_token: None,
            account_id: Some("acct_9".to_owned()),
            expires_at: None,
        })
        .unwrap();

    let rendered = render::status(&harness.call("status").await.unwrap());

    assert!(rendered.contains("acct_9"), "{rendered}");
    assert!(
        !rendered.contains("plan"),
        "a plan it was never told should not be printed at all: {rendered}"
    );
}

/// A tier pointing at a withheld model is said out loud, naming the model.
///
/// This is the case that starts cleanly and then behaves oddly: validation
/// passed, so nothing refused it, but the model is not among the ones offered.
#[test]
fn the_rendered_status_names_a_withheld_model() {
    let rendered = render::status(&json!({
        "base_url": "http://127.0.0.1:8787",
        "auth": { "connected": true, "account_id": "acct_9" },
        "tiers": { "opus": "internal-preview" },
        "catalog_authoritative": true,
        "unlisted_tiers": ["internal-preview"],
    }));

    assert!(rendered.contains("internal-preview"), "{rendered}");
    assert!(
        rendered.to_lowercase().contains("not offered")
            || rendered.to_lowercase().contains("withheld"),
        "{rendered}"
    );
}

/// Nothing withheld prints no warning at all.
#[test]
fn the_rendered_status_is_quiet_when_nothing_is_withheld() {
    let rendered = render::status(&json!({
        "base_url": "http://127.0.0.1:8787",
        "auth": { "connected": false },
        "tiers": { "opus": "gpt-5.6-terra" },
        "catalog_authoritative": true,
        "unlisted_tiers": [],
    }));

    assert!(!rendered.to_lowercase().contains("withheld"), "{rendered}");
    assert!(
        !rendered.to_lowercase().contains("not offered"),
        "{rendered}"
    );
}

/// A reader must be able to tell an unvalidated mapping from a validated one.
#[tokio::test]
async fn status_says_when_the_catalog_was_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let state = ControlState {
        supervised: None,
        port: 8787,
        policy: Arc::new(proxenos::policy::Policy::new(
            proxenos::policy::Snapshot::new(
                tiers(),
                None,
                proxenos::config::CrossAccountTiers::Refused,
            ),
        )),
        catalog: Arc::new(CatalogSource::fixed(Catalog::fallback())),
        credentials: Arc::new(FileStore::new(dir.path().join("c.json"))),
        capture: Arc::new(proxenos::recorder::Switches::default()),
        usage: Arc::new(proxenos::usage::UsageStore::default()),
        refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
        config: Arc::new(proxenos::config::Config::default()),
        shutdown: Arc::new(proxenos::daemon::Shutdown::default()),
        tokens: None,
        usage_endpoint: String::new(),
        anthropic_usage_endpoint: String::new(),
        anthropic_profile_endpoint: String::new(),
        sessions: Arc::new(proxenos::session::SessionStore::new()),
        config_path: None,
    };

    let response = control::answer(
        &state,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "status" }).to_string(),
    )
    .await;
    let rendered = render::status(&response.result.unwrap());

    assert!(rendered.contains("has not been validated"), "{rendered}");
}

/// An unknown window prints as unknown. Printing a figure nobody measured is
/// how an assumption becomes a fact.
#[tokio::test]
async fn models_prints_unknown_rather_than_a_number() {
    let dir = tempfile::tempdir().unwrap();
    let state = ControlState {
        supervised: None,
        port: 1,
        policy: Arc::new(proxenos::policy::Policy::new(
            proxenos::policy::Snapshot::new(
                tiers(),
                None,
                proxenos::config::CrossAccountTiers::Refused,
            ),
        )),
        catalog: Arc::new(CatalogSource::fixed(Catalog::fallback())),
        credentials: Arc::new(FileStore::new(dir.path().join("c.json"))),
        capture: Arc::new(proxenos::recorder::Switches::default()),
        usage: Arc::new(proxenos::usage::UsageStore::default()),
        refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
        config: Arc::new(proxenos::config::Config::default()),
        shutdown: Arc::new(proxenos::daemon::Shutdown::default()),
        tokens: None,
        usage_endpoint: String::new(),
        anthropic_usage_endpoint: String::new(),
        anthropic_profile_endpoint: String::new(),
        sessions: Arc::new(proxenos::session::SessionStore::new()),
        config_path: None,
    };

    let response = control::answer(
        &state,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "models" }).to_string(),
    )
    .await;
    let rendered = render::models(&response.result.unwrap(), None);

    assert!(rendered.contains("window unknown"), "{rendered}");
    assert!(rendered.contains("fallback list"), "{rendered}");
}

/// Not connected reads as an instruction, not as a state. Someone running
/// `status` for the first time needs to know what to do next.
#[tokio::test]
async fn status_tells_an_unauthenticated_user_what_to_do() {
    let harness = Harness::start().await;
    let rendered = render::status(&harness.call("status").await.unwrap());

    assert!(rendered.contains("login"), "{rendered}");
}

/// §7.2 — `env` states the real window when the catalog knows it.
///
/// The client cannot recognize these model ids, so it assumes 200,000 and says
/// so in a warning. That assumption is safe but wrong: a session compacts with
/// a quarter of its context unused. Stating the measured figure replaces a
/// guess with a fact.
#[tokio::test]
async fn env_states_the_real_context_window() {
    let harness = Harness::start().await;
    let result = harness.call("env").await.unwrap();
    let rendered = render::env_shell(&result);

    // The tiers here map to two models, 272000 and 200000. One variable covers
    // all four tiers, so the smallest wins — it is the only one that cannot
    // overrun. And the effective window rather than the raw one: 200000 × 95%,
    // the same figure the ingress guard refuses a turn above.
    assert!(
        rendered.contains("export CLAUDE_CODE_MAX_CONTEXT_TOKENS=190000"),
        "{rendered}"
    );

    // Stating the window without also setting where to compact is worse than
    // saying nothing: the client drops its own 200,000 assumption and, not
    // recognizing the model, then enforces no limit at all.
    assert!(
        rendered.contains("export CLAUDE_CODE_AUTO_COMPACT_WINDOW=190000"),
        "{rendered}"
    );
}

/// With no catalog there is no window to state, and none is invented. A guessed
/// figure here would make the client compact against a number nobody measured.
#[tokio::test]
async fn env_states_no_window_when_the_catalog_is_unavailable() {
    let dir = tempfile::tempdir().unwrap();
    let state = ControlState {
        supervised: None,
        port: 8787,
        policy: Arc::new(proxenos::policy::Policy::new(
            proxenos::policy::Snapshot::new(
                tiers(),
                None,
                proxenos::config::CrossAccountTiers::Refused,
            ),
        )),
        catalog: Arc::new(CatalogSource::fixed(Catalog::fallback())),
        credentials: Arc::new(FileStore::new(dir.path().join("c.json"))),
        capture: Arc::new(proxenos::recorder::Switches::default()),
        usage: Arc::new(proxenos::usage::UsageStore::default()),
        refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
        config: Arc::new(proxenos::config::Config::default()),
        shutdown: Arc::new(proxenos::daemon::Shutdown::default()),
        tokens: None,
        usage_endpoint: String::new(),
        anthropic_usage_endpoint: String::new(),
        anthropic_profile_endpoint: String::new(),
        sessions: Arc::new(proxenos::session::SessionStore::new()),
        config_path: None,
    };

    let response = control::answer(
        &state,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": "env" }).to_string(),
    )
    .await;
    let rendered = render::env_shell(&response.result.unwrap());

    assert!(
        !rendered.contains("CLAUDE_CODE_MAX_CONTEXT_TOKENS"),
        "{rendered}"
    );
    // The one-sided floor is still set.
    assert!(rendered.contains("CLAUDE_CODE_DISABLE_1M_CONTEXT=1"));
}

/// The plan the backend reported on the last turn wins over the one in the
/// grant.
///
/// Two sources say what plan this account is on. The id token says what it was
/// when the operator last authenticated; the backend says what it is now, on
/// every turn, in the snapshot it opens each stream with. Preferring the token
/// would report a stale plan indefinitely after an upgrade — and the plan is
/// read precisely to explain refusals that turn on entitlement.
#[tokio::test]
async fn a_plan_the_backend_reported_wins_over_the_one_in_the_grant() {
    let harness = Harness::start().await;
    harness
        .store
        .save(&Credentials {
            access_token: "a".to_owned(),
            refresh_token: "r".to_owned(),
            id_token: Some(id_token(json!({
                "https://api.openai.com/auth": { "chatgpt_plan_type": "free" },
            }))),
            account_id: Some("acct_9".to_owned()),
            expires_at: None,
        })
        .unwrap();

    let snapshot = proxenos::usage::Snapshot::parse(
        &json!({
            "type": "codex.rate_limits",
            "plan_type": "plus",
            "rate_limits": { "limit_reached": false },
        })
        .to_string(),
    )
    .expect("a rate-limit event");
    harness.usage.record(&snapshot);

    let status = harness.call("status").await.unwrap();

    assert_eq!(status["auth"]["plan"], json!("plus"));
}

/// With no turn yet made there is nothing more current, so the grant's claim
/// stands — labelled as what it is rather than dropped.
#[tokio::test]
async fn the_grants_plan_is_used_until_the_backend_has_said_otherwise() {
    let harness = Harness::start().await;
    harness
        .store
        .save(&Credentials {
            access_token: "a".to_owned(),
            refresh_token: "r".to_owned(),
            id_token: Some(id_token(json!({
                "https://api.openai.com/auth": { "chatgpt_plan_type": "free" },
            }))),
            account_id: Some("acct_9".to_owned()),
            expires_at: None,
        })
        .unwrap();

    let status = harness.call("status").await.unwrap();

    assert_eq!(status["auth"]["plan"], json!("free"));
    assert_eq!(status["auth"]["plan_source"], json!("grant"));
}

// ---------------------------------------------------------------------------
// The compaction window has a range the client will accept, and a value outside
// it is not an error the operator ever sees.
// ---------------------------------------------------------------------------

/// A window the client cannot parse is not emitted at all.
///
/// The client accepts `CLAUDE_CODE_AUTO_COMPACT_WINDOW` only between 100,000
/// and 1,000,000 — its own parser says "Expected 'auto' or 100k–1M tokens", and
/// the equivalent settings key is declared `.min(1e5).max(1e6).catch(void 0)`,
/// which **silently discards** anything outside that. Emitting 81,600 therefore
/// does not compact early; it does nothing, and nothing says so.
///
/// Omitting it is not a fix — the client falls back to a window larger than the
/// model has — so this is reported loudly rather than papered over. What it must
/// not do is emit a number that is quietly thrown away.
#[tokio::test]
async fn a_window_below_what_the_client_accepts_is_not_emitted() {
    let harness = Harness::with_catalog(
        r#"{"data":[{"id":"tiny","context_window":80000,
                     "effective_context_window_percent":100.0}]}"#,
        "tiny",
    )
    .await;

    let variables = harness.call("env").await.unwrap();
    let rendered = render::env_shell(&variables);

    assert!(
        !rendered.contains("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
        "a window the client discards should not be emitted: {rendered}"
    );
}

/// A window inside the range is emitted as before.
#[tokio::test]
async fn a_window_the_client_accepts_is_emitted() {
    let harness = Harness::with_catalog(
        r#"{"data":[{"id":"roomy","context_window":272000,
                     "effective_context_window_percent":95.0}]}"#,
        "roomy",
    )
    .await;

    let rendered = render::env_shell(&harness.call("env").await.unwrap());

    assert!(
        rendered.contains("CLAUDE_CODE_AUTO_COMPACT_WINDOW=258400"),
        "{rendered}"
    );
}

/// Above the range is discarded for the same reason, in the other direction.
#[tokio::test]
async fn a_window_above_what_the_client_accepts_is_not_emitted() {
    let harness = Harness::with_catalog(
        r#"{"data":[{"id":"huge","context_window":2000000,
                     "effective_context_window_percent":100.0}]}"#,
        "huge",
    )
    .await;

    let rendered = render::env_shell(&harness.call("env").await.unwrap());

    assert!(
        !rendered.contains("CLAUDE_CODE_AUTO_COMPACT_WINDOW"),
        "{rendered}"
    );
}

/// A tier mapping can be set on a running daemon, and it moves what routes turns.
///
/// Asserted on the policy the ingress reads, not only on what `tiers`
/// echoes back. A method that reported a new mapping while turns kept going to
/// the old model would be the exact failure this project refuses everywhere
/// else — and only the first of these two assertions can catch it.
#[tokio::test]
async fn setting_the_tier_mapping_moves_what_routes_turns() {
    let harness = Harness::start().await;

    let result = harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "sonnet": "gpt-5.4-mini" } }),
        )
        .await
        .unwrap();

    assert_eq!(result["tiers"]["sonnet"], json!("gpt-5.4-mini"));
    // Untouched tiers keep what they had: a partial set is a change to the
    // tiers named, never a replacement of the whole mapping.
    assert_eq!(result["tiers"]["opus"], json!("gpt-5.6-terra"));

    let routed = harness.policy.get();
    assert_eq!(
        routed
            .models()
            .iter()
            .find(|mapping| mapping.requested == "sonnet")
            .map(|mapping| mapping.upstream.as_str()),
        Some("gpt-5.4-mini")
    );
}

/// A model the catalog does not have is refused, and the refusal names what it
/// does have.
///
/// This is the whole reason the daemon owns the mapping rather than a
/// front-end: it is the side holding the catalog. A set that skipped this check
/// would let a caller point a tier at a model the backend will not serve, and
/// the failure would arrive one turn later, as a 400 the client cannot fix.
#[tokio::test]
async fn setting_a_tier_to_a_model_the_catalog_lacks_is_refused() {
    let harness = Harness::start().await;

    let error = harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "sonnet": "gpt-9-imaginary" } }),
        )
        .await
        .unwrap_err();

    assert!(error.contains("gpt-9-imaginary"), "{error}");
    // And nothing moved.
    assert_eq!(
        harness
            .policy
            .get()
            .models()
            .iter()
            .find(|mapping| mapping.requested == "sonnet")
            .map(|mapping| mapping.upstream.as_str()),
        Some("gpt-5.6-terra")
    );
}

/// A tier marked at startup is the operator's to repair with `tiers.set`.
///
/// Setting it to a model the catalog has clears the mark, so its turns are
/// served again; and while it is still marked, setting another tier is judged
/// on that tier alone rather than refused over the marked one's model.
#[tokio::test]
async fn setting_a_marked_tier_clears_the_mark_and_others_can_still_move() {
    let harness = Harness::start().await;
    let mut marked = tiers();
    marked[3].model = "gpt-9-gone".to_owned();
    marked[3].missing = Some("tier `fable` cannot serve: gpt-9-gone is not offered".to_owned());
    harness.policy.set_tiers(marked);

    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "sonnet": "gpt-5.4-mini" } }),
        )
        .await
        .expect("another tier moves while fable is marked");

    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "fable": "gpt-5.6-terra" } }),
        )
        .await
        .expect("the marked tier is set to a model the catalog has");

    let fable = harness
        .policy
        .get()
        .tiers()
        .iter()
        .find(|tier| tier.tier == "fable")
        .cloned()
        .unwrap();
    assert_eq!(fable.model, "gpt-5.6-terra");
    assert_eq!(
        fable.missing, None,
        "the repaired tier still refuses its turns"
    );
}

/// §7.2 — the socket refuses a `[1m]` id the same way the file does.
///
/// The catalog check does not always run (a relayed or pinned tier, another
/// account's mapping), and a write it let through would be persisted where
/// the next start refuses to load it.
#[tokio::test]
async fn setting_a_tier_to_a_one_million_marker_is_refused_by_name() {
    let harness = Harness::start().await;

    let error = harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "opus": "gpt-5.6-terra[1m]" } }),
        )
        .await
        .unwrap_err();

    assert!(error.contains("[1m] marker"), "{error}");
}

/// An unknown tier name is refused rather than quietly added.
#[tokio::test]
async fn setting_an_unknown_tier_name_is_refused() {
    let harness = Harness::start().await;

    let error = harness
        .call_with("tiers.set", json!({ "tiers": { "hyper": "gpt-5.4-mini" } }))
        .await
        .unwrap_err();

    assert!(error.contains("hyper"), "{error}");
}

/// The effort ceiling can be raised on a running daemon.
///
/// It caps every turn regardless of what the client asked for, so a ceiling set
/// once at startup silently downgrades every request a front-end makes after —
/// and nothing about that failure is visible: the turns succeed, they are just
/// shallower than they were asked to be.
#[tokio::test]
async fn the_effort_ceiling_can_be_raised_without_a_restart() {
    let harness = Harness::start().await;

    let result = harness
        .call_with("effort.set", json!({ "effort": "high" }))
        .await
        .unwrap();

    assert_eq!(result["effort"], json!("high"));
    assert_eq!(
        harness.policy.get().effort_ceiling(),
        Some(proxenos_core::responses::Effort::High)
    );
    // And `status` says so. A capped turn succeeds, so without this nothing
    // anywhere would ever mention that every request is being capped.
    assert_eq!(
        harness.call("status").await.unwrap()["effort_ceiling"],
        json!("high")
    );
}

/// And removed entirely, which is not the same as setting it to the highest
/// value the catalog happens to list.
#[tokio::test]
async fn the_effort_ceiling_can_be_removed() {
    let harness = Harness::start().await;

    harness
        .call_with("effort.set", json!({ "effort": "high" }))
        .await
        .unwrap();
    let result = harness
        .call_with("effort.set", json!({ "effort": null }))
        .await
        .unwrap();

    assert_eq!(result["effort"], Value::Null);
    assert_eq!(harness.policy.get().effort_ceiling(), None);
    // Null, not the highest value the catalog lists: with no ceiling the only
    // cap left is the model's own.
    assert_eq!(
        harness.call("status").await.unwrap()["effort_ceiling"],
        Value::Null
    );
}

/// `tiers.set` takes the same two forms the file does: a model id, or
/// `{ account, model }` pinning the tier to another account. The pinned form is
/// the write-time half of the consent gate — `proxy-behavior.md` §7.1 refuses it at
/// the daemon's start AND here, so a front-end cannot write what a restart will
/// then refuse to load.
#[tokio::test]
async fn a_cross_account_tier_set_without_consent_is_refused() {
    let harness = Harness::start().await;

    let error = harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "haiku": { "account": "spare", "model": "gpt-5.4-mini" } } }),
        )
        .await
        .unwrap_err();

    assert!(
        error.contains("cross_account_tiers"),
        "the refusal names the consent key: {error}"
    );
    // And nothing moved.
    assert_eq!(
        harness
            .policy
            .get()
            .tiers()
            .iter()
            .find(|tier| tier.tier == "haiku")
            .and_then(|tier| tier.account.clone()),
        None
    );
}

/// With consent, a pinned tier moves routing and is reported with its pin. The
/// pinned model is deliberately one this harness's catalog does not have: a
/// catalog is one account's menu, so it cannot speak for the account the pin
/// names, and validating against it would refuse the exact case pins exist for.
#[tokio::test]
async fn a_cross_account_tier_set_with_consent_pins_the_tier() {
    let harness = Harness::start()
        .await
        .with_configuration(proxenos::config::Config {
            cross_account_tiers: true,
            tiers: proxenos::config::Tiers {
                opus: Some("gpt-5.6-terra".into()),
                sonnet: Some("gpt-5.6-terra".into()),
                haiku: Some("gpt-5.6-terra".into()),
                fable: Some("gpt-5.6-terra".into()),
            },
            ..proxenos::config::Config::default()
        })
        .await;

    let result = harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "haiku": { "account": "spare", "model": "claude-haiku-4-5" } } }),
        )
        .await
        .unwrap();

    assert_eq!(
        result["tiers"]["haiku"],
        json!({ "account": "spare", "model": "claude-haiku-4-5" }),
        "a pinned tier is reported with its pin"
    );
    assert_eq!(
        result["tiers"]["opus"],
        json!("gpt-5.6-terra"),
        "a bare tier keeps its shape"
    );

    let routed = harness.policy.get();
    let haiku = routed
        .tiers()
        .iter()
        .find(|tier| tier.tier == "haiku")
        .unwrap()
        .clone();
    assert_eq!(haiku.model, "claude-haiku-4-5");
    assert_eq!(haiku.account.as_deref(), Some("spare"));

    // The status rendering names the pin — a pinned tier printed as its model
    // alone would hide which account it spends.
    let status = harness.call("status").await.unwrap();
    let rendered = render::status(&status);
    let haiku = rendered
        .lines()
        .find(|line| line.starts_with("haiku"))
        .unwrap_or_else(|| panic!("no haiku row: {rendered}"));
    assert!(
        haiku.contains("claude-haiku-4-5") && haiku.contains("as spare"),
        "{rendered}"
    );
}

/// The write-time half of the rule the file is held to: a pin on a model
/// another tier serves as a different account is refused naming both tiers, and
/// nothing moves. Tiers set in one call are judged together, which is how two
/// tiers sharing a pin leave it.
#[tokio::test]
async fn a_tier_set_that_splits_one_model_across_accounts_is_refused_by_name() {
    let harness = Harness::start()
        .await
        .with_configuration(proxenos::config::Config {
            cross_account_tiers: true,
            ..proxenos::config::Config::default()
        })
        .await;
    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "haiku": "gpt-5.4-mini", "fable": "gpt-5.4-mini" } }),
        )
        .await
        .unwrap();

    let error = harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "haiku": { "account": "spare", "model": "gpt-5.4-mini" } } }),
        )
        .await
        .unwrap_err();
    assert!(error.contains("`haiku`"), "{error}");
    assert!(error.contains("`fable`"), "{error}");
    assert_eq!(
        harness.call("tiers").await.unwrap()["tiers"]["haiku"],
        json!("gpt-5.4-mini"),
        "the refused set moved nothing"
    );

    let pinned = json!({ "account": "spare", "model": "gpt-5.4-mini" });
    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "haiku": pinned, "fable": pinned } }),
        )
        .await
        .expect("both tiers moved in one call agree");
    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "haiku": "gpt-5.4-mini", "fable": "gpt-5.4-mini" } }),
        )
        .await
        .expect("and leave the pin the same way");
}

/// Consent is granted over the socket and takes effect without a restart —
/// `api.md` §4: a persisted configuration key, written through the
/// control socket so both the CLI and a front-end can set it deliberately.
/// Always persisted, because a consent that evaporated at the next restart
/// would leave the file refusing a mapping the operator explicitly permitted.
#[tokio::test]
async fn consent_granted_over_the_socket_takes_effect_without_a_restart() {
    let harness = Harness::start().await;

    let pinned = json!({ "tiers": { "haiku": { "account": "spare", "model": "m" } } });
    let refused = harness.call_with("tiers.set", pinned.clone()).await;
    assert!(refused.is_err(), "consent has not been granted yet");

    let result = harness
        .call_with("cross_account_tiers.set", json!({ "enabled": true }))
        .await
        .unwrap();
    assert_eq!(result["cross_account_tiers"], json!(true));
    assert_eq!(result["persisted"], json!(true));

    let written = std::fs::read_to_string(&harness.config_file).unwrap();
    assert!(
        written.contains("\ncross_account_tiers = true"),
        "the consent must be durable: {written}"
    );

    harness
        .call_with("tiers.set", pinned)
        .await
        .expect("the granted consent applies to the next call, not the next restart");
}

/// Revoking consent while a pin is in force is refused naming the pin. The
/// alternative writes a file the daemon will refuse to start from — a refusal
/// the operator only meets at the next restart, with no way back but an edit.
#[tokio::test]
async fn consent_cannot_be_revoked_while_a_pin_is_in_force() {
    let harness = Harness::start().await;
    harness
        .call_with("cross_account_tiers.set", json!({ "enabled": true }))
        .await
        .unwrap();

    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "haiku": { "account": "spare", "model": "m" } } }),
        )
        .await
        .unwrap();

    let error = harness
        .call_with("cross_account_tiers.set", json!({ "enabled": false }))
        .await
        .unwrap_err();
    assert!(
        error.contains("haiku"),
        "the refusal names the pin still in force: {error}"
    );
}

/// A change asks to be persisted; it is never persisted by default.
///
/// A front-end changing a mapping to try something is not the same as an
/// operator changing what this daemon is, and only the caller knows which it is
/// doing. Asserted on the file, because "persisted: false" in the reply is what
/// a method that silently wrote would also say.
#[tokio::test]
async fn a_change_is_not_written_to_the_configuration_unless_asked() {
    let harness = Harness::start().await;

    let result = harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "sonnet": "gpt-5.4-mini" } }),
        )
        .await
        .unwrap();

    assert_eq!(result["persisted"], json!(false));
    assert!(
        !harness.config_file.exists(),
        "nothing should have been written to the configuration"
    );
}

/// And when it is asked for, the file says so afterwards.
#[tokio::test]
async fn a_persisted_change_survives_in_the_file() {
    let harness = Harness::start().await;
    std::fs::write(
        &harness.config_file,
        "# why this is what it is\n[tiers]\nsonnet = \"gpt-5.6-terra\"\n",
    )
    .unwrap();

    let result = harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "sonnet": "gpt-5.4-mini" }, "persist": true }),
        )
        .await
        .unwrap();

    assert_eq!(result["persisted"], json!(true));

    let written = std::fs::read_to_string(&harness.config_file).unwrap();
    assert!(written.contains(r#"sonnet = "gpt-5.4-mini""#), "{written}");
    // The comment is the whole reason this is a text edit rather than a
    // re-serialization. Losing it would be invisible: the file would still
    // parse, still work, and never again explain itself.
    assert!(written.contains("# why this is what it is"), "{written}");
}

/// A refused value is never written. The check that refuses it runs before
/// anything reaches the file, so a daemon cannot be left with a configuration
/// it will not start from.
#[tokio::test]
async fn a_refused_effort_never_reaches_the_file() {
    let harness = Harness::start().await;
    std::fs::write(&harness.config_file, "port = 8787\n").unwrap();

    let error = harness
        .call_with("effort.set", json!({ "effort": "cheap", "persist": true }))
        .await
        .unwrap_err();

    assert!(error.contains("cheap"), "{error}");
    assert_eq!(
        std::fs::read_to_string(&harness.config_file).unwrap(),
        "port = 8787\n"
    );
}

/// A change that could not be written leaves the daemon as it was.
///
/// The caller is told the write failed; a daemon that had already moved would
/// be running a policy nobody chose, reported as an error, and gone at the next
/// restart. Validate, then persist, then apply — so the only ordering where the
/// two can disagree is the one where nothing was asked to be persisted at all.
#[tokio::test]
async fn a_change_that_cannot_be_written_is_not_applied_either() {
    let harness = Harness::start().await;

    // A configuration that reads fine and cannot be written: the read leg has
    // to succeed, or this would prove the wrong half of the ordering.
    let unwritable = unwritable_config(harness.config_file.parent().unwrap());
    let harness = harness.with_config(unwritable).await;

    let before = harness.policy.get();

    let error = harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "sonnet": "gpt-5.4-mini" }, "persist": true }),
        )
        .await
        .unwrap_err();
    assert!(error.contains("could not write"), "{error}");
    assert_eq!(harness.policy.get().tiers(), before.tiers());

    let error = harness
        .call_with("effort.set", json!({ "effort": "high", "persist": true }))
        .await
        .unwrap_err();
    assert!(error.contains("could not write"), "{error}");
    assert_eq!(
        harness.policy.get().effort_ceiling(),
        before.effort_ceiling()
    );
}

/// A configuration path that reads and cannot be written, whoever runs the
/// suite. On unix it is a link into a directory that does not exist: reading
/// finds no file, which is a first run, and writing has nowhere to create one.
/// A read-only file would not do there, because root writes it anyway.
#[cfg(unix)]
fn unwritable_config(dir: &std::path::Path) -> std::path::PathBuf {
    let link = dir.join("dangling.toml");
    std::os::unix::fs::symlink(dir.join("missing").join("config.toml"), &link).unwrap();
    link
}

/// A configuration path that reads and cannot be written. Windows enforces
/// the read-only attribute for administrators too.
#[cfg(not(unix))]
fn unwritable_config(dir: &std::path::Path) -> std::path::PathBuf {
    let file = dir.join("read-only.toml");
    std::fs::write(&file, "port = 8787\n").unwrap();
    let mut permissions = std::fs::metadata(&file).unwrap().permissions();
    permissions.set_readonly(true);
    std::fs::set_permissions(&file, permissions).unwrap();
    file
}

/// A grant that cannot be spent is reported as such.
///
/// `connected` stays true — the account is still there and still readable — so
/// without this nothing anywhere says the provider is finished. A front-end
/// would show it healthy while every turn failed with an authentication error,
/// which is the worst of both: no figure to act on and no reason to look.
///
/// What makes it true has changed with §8.4: there is no refresh token to be
/// retired here, so this is the grant having lapsed while the program that owns
/// the profile has not yet renewed it.
#[tokio::test]
async fn status_reports_a_grant_that_cannot_be_spent() {
    let harness = Harness::start().await;
    let live = Credentials {
        access_token: "a".to_owned(),
        refresh_token: "r".to_owned(),
        id_token: None,
        account_id: Some("acct_9".to_owned()),
        expires_at: Some(4_000_000_000),
    };
    harness.store.save(&live).unwrap();

    let tokens = Arc::new(proxenos::auth::grants::Grants::new(
        Arc::clone(&harness.store) as Arc<dyn CredentialStore>,
        Arc::new(proxenos::auth::grants::SystemClock),
    ));

    let harness = harness.with_tokens(Arc::clone(&tokens)).await;
    assert_eq!(
        harness.call("status").await.unwrap()["auth"]["dead"],
        json!(false)
    );

    // The same account, lapsed. Nothing is retired and nothing is remembered:
    // the answer is read from the store each time it is asked.
    harness
        .store
        .save(&Credentials {
            expires_at: Some(1_000),
            ..live
        })
        .unwrap();
    assert!(tokens.access_token().is_err());
    assert!(tokens.is_dead());

    let status = harness.call("status").await.unwrap();
    assert_eq!(status["auth"]["connected"], json!(true));
    assert_eq!(status["auth"]["dead"], json!(true));
}

// ---------------------------------------------------------------------------
// Version skew. One binary is both the daemon and the CLI, and upgrading the
// file on disk does not restart the daemon — so a newer CLI talking to an older
// daemon is the ordinary state after an upgrade, not an exotic one.
// ---------------------------------------------------------------------------

/// Present and empty rather than absent.
///
/// Absence has to mean exactly one thing. With the key omitted when the policy
/// is empty, a daemon that predates client policy and a daemon told to publish
/// none look identical from here, and the CLI cannot tell the operator which it
/// is. Same rule `unlisted_tiers` already follows.
#[tokio::test]
async fn the_policy_half_is_present_and_empty_rather_than_absent() {
    let harness = Harness::start()
        .await
        .with_client(proxenos::config::ClientConfig {
            deny_skills: Some(Vec::new()),
            disable_connectors: false,
            disable_remote_control: false,
            disable_commit_attribution: false,
        })
        .await;
    let result = harness.call("env").await.unwrap();

    assert_eq!(
        result["settings"],
        json!({}),
        "no policy is still an answer, and has to be reported as one: {result}"
    );
}

/// The capability is read from the payload, not from a version comparison.
///
/// Comparing version strings forces a policy about which differences matter and
/// gets it wrong for anyone running a patched build or anyone who forgets to
/// raise the number. The question actually being asked is whether this daemon
/// can answer for the policy, and the payload answers it directly.
#[test]
fn a_daemon_that_predates_the_policy_is_told_apart_from_one_that_has_none() {
    let predates = json!({ "variables": [] });
    let has_none = json!({ "variables": [], "settings": {} });

    let error = control::require_client_policy(&predates)
        .expect_err("a daemon that cannot answer for the policy must not be assumed to have none");
    assert!(
        error.message.contains("older build"),
        "the refusal has to name the situation: {}",
        error.message
    );
    assert!(
        error.message.to_lowercase().contains("restart the daemon"),
        "and what to do: {}",
        error.message
    );

    control::require_client_policy(&has_none)
        .expect("a daemon that published an empty policy answered the question");
}

/// `status` names both versions when they differ, and this is where an operator
/// looks first when something behaves as though a change never landed.
#[test]
fn status_names_a_version_skew_between_the_daemon_and_this_binary() {
    let stale = json!({
        "base_url": "http://127.0.0.1:8787",
        "version": "0.0.1-from-before",
        "auth": { "connected": false },
    });

    let rendered = render::status(&stale);
    assert!(
        rendered.contains("0.0.1-from-before"),
        "the daemon's version has to appear: {rendered}"
    );
    assert!(
        rendered.contains(proxenos::version::build()),
        "and this binary's, so the two can be compared at a glance: {rendered}"
    );
    assert!(
        rendered.to_lowercase().contains("restart the daemon"),
        "and what to do about it: {rendered}"
    );
}

/// Agreement is the common case and says nothing. A line that appears on every
/// run is one nobody reads on the run that matters.
#[tokio::test]
async fn status_is_quiet_when_the_daemon_is_this_binary() {
    let harness = Harness::start().await;
    let result = harness.call("status").await.unwrap();

    assert_eq!(result["version"], json!(proxenos::version::build()));
    let rendered = render::status(&result);
    assert!(
        !rendered.to_lowercase().contains("restart the daemon"),
        "nothing to warn about: {rendered}"
    );
}

/// Shell exports keep working against an older daemon, because everything they
/// carry is routing and an older daemon has all of it. They say what is
/// missing, which is the whole reason this path is allowed to continue.
#[test]
fn shell_exports_keep_working_against_an_older_daemon_and_say_so() {
    let predates = json!({
        "variables": [["ANTHROPIC_BASE_URL", "http://127.0.0.1:8787"]],
    });

    let rendered = render::env_shell(&predates);
    assert!(
        rendered.contains("export ANTHROPIC_BASE_URL=http://127.0.0.1:8787"),
        "routing still works: {rendered}"
    );
    assert!(
        rendered.to_lowercase().contains("restart the daemon"),
        "and the reason the policy is missing is named: {rendered}"
    );
}

/// The answer arrives before the process goes.
///
/// A caller that saw the connection close with no reply could not tell a clean
/// stop from a crash, and the whole point of asking over the socket rather than
/// with a signal is that the asker learns what happened. So the request marks
/// the intent, and the run loop is only released once the response has been
/// written. This asserts both halves in the order they have to happen: a reply
/// came back, and only then did the signal the daemon waits on fire.
#[tokio::test]
async fn a_stop_answers_first_and_releases_the_run_loop_after() {
    let harness = Harness::start().await;

    let result = harness.call("shutdown").await.unwrap();
    assert_eq!(result["stopping"], json!(true));
    assert_eq!(
        result["version"],
        json!(proxenos::version::build()),
        "the answer says which build is going away: {result}"
    );

    tokio::time::timeout(std::time::Duration::from_secs(2), harness.shutdown.wait())
        .await
        .expect("the run loop should be released once the answer has been written");
}

/// `update` refuses what it cannot do before touching anything, and a refused
/// update arms no stop: a daemon that went down after saying no would be the
/// worst of both.
#[tokio::test]
async fn an_update_this_daemon_cannot_do_is_refused_and_it_keeps_running() {
    let harness = Harness::start().await;

    let refused = harness.call_with("update", json!({})).await.unwrap_err();
    assert!(refused.contains("needs"), "{refused}");

    let refused = harness
        .call_with("update", json!({ "version": "v999.0.0" }))
        .await
        .unwrap_err();
    assert!(refused.contains("without the leading `v`"), "{refused}");

    // Supervision is not established in this harness, which is the first
    // refusal a well-formed request meets.
    let refused = harness
        .call_with("update", json!({ "version": "999.0.0" }))
        .await
        .unwrap_err();
    assert!(
        refused.contains("not running under its supervisor"),
        "{refused}"
    );

    let waited = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        harness.shutdown.wait(),
    )
    .await;
    assert!(waited.is_err(), "a refused update stops nothing");
}

/// Until it is asked for, nothing is armed. A run loop released by anything
/// other than an explicit stop would be a daemon that exits on its own.
#[tokio::test]
async fn nothing_arms_a_stop_that_was_not_asked_for() {
    let harness = Harness::start().await;
    harness.call("status").await.unwrap();

    let waited = tokio::time::timeout(
        std::time::Duration::from_millis(300),
        harness.shutdown.wait(),
    )
    .await;
    assert!(waited.is_err(), "no stop was requested, so nothing fires");
}

/// Two builds can carry the same version string and one still be older than a
/// feature. Then the string says nothing and the missing field is the only
/// evidence there is, so `status` reads that instead.
#[test]
fn status_names_an_older_build_even_when_the_version_string_matches() {
    let same_version_older_build = json!({
        "base_url": "http://127.0.0.1:8787",
        "version": proxenos::version::build(),
        "auth": { "connected": false },
    });

    let rendered = render::status(&same_version_older_build);
    assert!(
        rendered.contains("older build"),
        "the version matches, so only the missing field can say this: {rendered}"
    );
}

/// A daemon old enough not to report a version at all — which is what every
/// build before this one is. Naming a number it never sent would be inventing
/// one.
#[test]
fn status_does_not_invent_a_version_the_daemon_never_sent() {
    let ancient = json!({
        "base_url": "http://127.0.0.1:8787",
        "auth": { "connected": false },
    });

    let rendered = render::status(&ancient);
    assert!(rendered.contains("restart it"), "{rendered}");
    assert!(
        !rendered.contains("nothing,"),
        "no invented figure, and no sentence built around one: {rendered}"
    );
}

/// A stop is observed by what answers afterwards, and silence is a statement
/// about timing rather than about the daemon: a supervisor quick enough leaves
/// no gap to see, and one that throttles a respawn leaves a gap longer than any
/// sensible wait. The identity is what actually changes when the process does.
#[tokio::test]
async fn status_carries_an_identity_for_the_process_answering() {
    let harness = Harness::start().await;
    let first = harness.call("status").await.unwrap();

    let instance = first["instance"]
        .as_str()
        .expect("an answering daemon has to be identifiable");
    assert!(!instance.is_empty());

    // Stable within one process: an id that changed per call would report a
    // restart on every poll.
    let second = harness.call("status").await.unwrap();
    assert_eq!(second["instance"], first["instance"]);
}

// ---------------------------------------------------------------------------
// §3 — more than one account.
// ---------------------------------------------------------------------------

fn grant(account: &str, token: &str) -> Credentials {
    Credentials {
        access_token: token.to_owned(),
        refresh_token: format!("refresh-{account}"),
        id_token: Some(id_token(json!({
            "email": format!("{account}@example.test"),
            "https://api.openai.com/auth": {
                "chatgpt_account_id": account,
                "chatgpt_plan_type": "plus",
            },
        }))),
        account_id: Some(account.to_owned()),
        expires_at: Some(1_800_000_000),
    }
}

/// `accounts` lists what is stored and says which one serves turns. A
/// front-end that could not tell would offer a switch with no current value.
#[tokio::test]
async fn accounts_lists_what_is_stored_and_which_one_serves_turns() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();

    let listed = harness.call("accounts").await.unwrap();
    let accounts = listed["accounts"].as_array().expect("a list of accounts");

    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0]["name"], json!("acct_one"));
    assert_eq!(accounts[0]["selected"], json!(false));
    assert_eq!(accounts[1]["name"], json!("acct_two"));
    assert_eq!(accounts[1]["selected"], json!(true));
    // Something a person can tell two accounts apart by.
    assert_eq!(accounts[1]["email"], json!("acct_two@example.test"));
    assert_eq!(listed["selected"], json!("acct_two"));

    // And no token reaches a caller. This answer leaves the process.
    let rendered = listed.to_string();
    for secret in ["a-one", "a-two", "refresh-acct_one", "refresh-acct_two"] {
        assert!(!rendered.contains(secret), "leaked {secret}: {rendered}");
    }
}

/// `accounts.select` moves what serves turns, not only what `status` reports.
///
/// The store is what every request authenticates through, so the assertion is
/// on the grant that comes out of it rather than on the answer this method
/// gives about itself.
#[tokio::test]
async fn selecting_an_account_moves_the_grant_that_serves_turns() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();
    assert_eq!(harness.store.load().unwrap().unwrap().access_token, "a-two");

    let answer = harness
        .call_with("accounts.select", json!({ "account": "acct_one" }))
        .await
        .unwrap();

    assert_eq!(answer["selected"], json!("acct_one"));
    assert_eq!(
        harness.store.load().unwrap().unwrap().access_token,
        "a-one",
        "the selection did not reach the store every request reads"
    );

    let status = harness.call("status").await.unwrap();
    assert_eq!(status["auth"]["account"], json!("acct_one"));
    assert_eq!(status["auth"]["account_id"], json!("acct_one"));
}

/// A quota belongs to an account (§8.3). Carrying the previous account's
/// snapshot across a switch would report headroom the new account may not
/// have, which is the direction that costs something.
///
/// The figure is not discarded — it is held under the account that earned it,
/// and reported for that account. What changes is which account the top of the
/// answer is about.
#[tokio::test]
async fn selecting_an_account_does_not_report_the_previous_accounts_quota() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();
    harness.usage.record(&proxenos::usage::Snapshot {
        plan: Some("plus".to_owned()),
        ..Default::default()
    });
    assert!(harness.call("usage").await.unwrap()["known"] == json!(true));

    harness
        .call_with("accounts.select", json!({ "account": "acct_one" }))
        .await
        .unwrap();

    let usage = harness.call("usage").await.unwrap();
    assert_eq!(
        usage["known"],
        json!(false),
        "the previous account's quota survived the switch: {usage}"
    );
}

/// Selecting something that is not stored says what is.
#[tokio::test]
async fn selecting_an_unknown_account_names_the_stored_ones() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();

    let error = harness
        .call_with("accounts.select", json!({ "account": "ghost" }))
        .await
        .expect_err("an unknown account should be refused");

    assert!(error.contains("ghost"), "{error}");
    assert!(error.contains("acct_one"), "{error}");

    // And naming nothing at all is refused rather than silently doing nothing.
    let error = harness
        .call_with("accounts.select", json!({}))
        .await
        .expect_err("a call naming no account should be refused");
    assert!(error.contains("account"), "{error}");
}

/// `status` names the account serving turns and what else is stored, so the
/// answer that reports a connection also reports what it is connected as.
#[tokio::test]
async fn status_names_the_serving_account_and_the_others() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();

    let status = harness.call("status").await.unwrap();

    assert_eq!(status["auth"]["connected"], json!(true));
    assert_eq!(status["auth"]["account"], json!("acct_two"));
    let accounts = status["auth"]["accounts"]
        .as_array()
        .expect("status should list the stored accounts");
    assert_eq!(accounts.len(), 2);
    assert_eq!(accounts[0]["name"], json!("acct_one"));
    assert_eq!(accounts[1]["selected"], json!(true));
}

/// `accounts.remove` names the account it cleared and leaves the rest usable.
#[tokio::test]
async fn removing_names_the_account_it_cleared_and_leaves_the_rest() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();

    harness.store.select("acct_two").unwrap();

    // With nothing named, the account serving turns is the one that goes.
    let answer = harness.call("accounts.remove").await.unwrap();
    assert_eq!(answer["removed"], json!("acct_two"));
    // Who serves turns now, so a caller does not have to ask again.
    assert_eq!(answer["serving"], json!("acct_one"));
    assert_eq!(
        harness.store.load().unwrap().unwrap().access_token,
        "a-one",
        "the remaining account must still serve turns"
    );

    // Naming one clears that one.
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();
    let answer = harness
        .call_with("accounts.remove", json!({ "account": "acct_one" }))
        .await
        .unwrap();
    assert_eq!(answer["removed"], json!("acct_one"));
    let listed = harness.call("accounts").await.unwrap();
    assert_eq!(listed["accounts"].as_array().unwrap().len(), 1);
    assert_eq!(listed["accounts"][0]["name"], json!("acct_two"));

    // Clearing the last one empties the store, and doing it again is safe.
    let answer = harness.call("accounts.remove").await.unwrap();
    assert_eq!(answer["serving"], Value::Null, "nothing is left to serve");
    assert!(harness.store.load().unwrap().is_none());
    harness.call("accounts.remove").await.unwrap();
}

/// A refusal is about a grant. Switching accounts replaces the grant, so the
/// refusal has to go with it — otherwise the daemon reports the new account as
/// dead and refuses to spend it without ever having tried.
#[tokio::test]
async fn switching_accounts_clears_a_refusal_that_belonged_to_the_old_grant() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(
            &Credentials {
                expires_at: Some(1),
                ..grant("acct_two", "a-two")
            },
            None,
        )
        .unwrap();
    harness.store.select("acct_two").unwrap();

    // Nothing is contacted: the grant above has simply lapsed, and §8.4 reads
    // that from the store rather than asking anyone about it.
    let tokens = Arc::new(proxenos::auth::grants::Grants::new(
        Arc::clone(&harness.store) as Arc<dyn CredentialStore>,
        Arc::new(proxenos::auth::grants::SystemClock),
    ));
    tokens.access_token().expect_err("the grant is refused");
    assert!(tokens.is_dead());

    let harness = harness.with_tokens(Arc::clone(&tokens)).await;
    assert_eq!(
        harness.call("status").await.unwrap()["auth"]["dead"],
        json!(true)
    );

    harness
        .call_with("accounts.select", json!({ "account": "acct_one" }))
        .await
        .unwrap();

    assert!(
        !tokens.is_dead(),
        "the refusal belonged to the grant that was just switched away from"
    );
    assert_eq!(
        harness.call("status").await.unwrap()["auth"]["dead"],
        json!(false)
    );
}

/// What an operator sees. The account serving turns is marked, because a list
/// of names with no current value is the one thing this verb must not print.
#[tokio::test]
async fn the_rendered_account_list_marks_the_one_serving_turns() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();

    let rendered = render::accounts(&harness.call("accounts").await.unwrap());

    let serving: Vec<&str> = rendered
        .lines()
        .filter(|line| line.starts_with('*'))
        .collect();
    assert_eq!(
        serving.len(),
        1,
        "exactly one account serves turns: {rendered}"
    );
    assert!(serving[0].contains("acct_two"), "{rendered}");
    assert!(rendered.contains("acct_one@example.test"), "{rendered}");

    // An empty store says what to do about it rather than printing nothing.
    harness.call("accounts.remove").await.unwrap();
    harness.call("accounts.remove").await.unwrap();
    let rendered = render::accounts(&harness.call("accounts").await.unwrap());
    assert!(rendered.contains("login"), "{rendered}");
}

/// Removing an account that was not serving turns leaves the serving one's
/// quota and its refusal alone.
///
/// Both belong to the grant being spent. Dropping the snapshot costs the
/// operator a figure they had; dropping a refusal is worse — `status` would
/// report a healthy grant while every dispatch kept failing, which is the one
/// thing that field exists to prevent.
#[tokio::test]
async fn removing_an_idle_account_leaves_the_serving_grant_alone() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_spare", "a-spare"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_serving", "a-serving"), None)
        .unwrap();
    harness.store.select("acct_serving").unwrap();
    harness.usage.record(&proxenos::usage::Snapshot {
        plan: Some("plus".to_owned()),
        ..Default::default()
    });

    harness
        .call_with("accounts.remove", json!({ "account": "acct_spare" }))
        .await
        .unwrap();

    assert_eq!(
        harness.call("usage").await.unwrap()["known"],
        json!(true),
        "the serving account's quota was discarded with another account"
    );
    assert_eq!(
        harness.store.load().unwrap().unwrap().access_token,
        "a-serving"
    );
}

/// §3 — `auth.accounts` is present and empty rather than absent, including on
/// the answer that says nothing is connected. That is the state a front-end
/// most wants the list on, and a caller written to the documented contract
/// would read `undefined` where the document promised `[]`.
#[tokio::test]
async fn status_lists_accounts_even_when_nothing_is_connected() {
    let harness = Harness::start().await;

    let status = harness.call("status").await.unwrap();

    assert_eq!(status["auth"]["connected"], json!(false));
    assert_eq!(status["auth"]["accounts"], json!([]));
}

/// A switch reaches conversations already in flight.
///
/// A conduit sets its account on the connection at dial and reuses it for the
/// life of the conversation, so a session bound to the previous account would
/// keep being billed to it — and keep being refused by it — until the socket
/// dropped. Live sessions are dropped so the next turn dials again. That costs
/// a full upload for each one, which is the direction §4.3 already resolves
/// every ambiguity toward.
#[tokio::test]
async fn selecting_an_account_ends_conversations_bound_to_the_previous_one() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();

    let input = vec![proxenos_core::responses::InputItem::Message {
        role: proxenos_core::responses::ItemRole::User,
        content: Vec::new(),
    }];
    let _session = harness.sessions.resolve(&input, &test_scope());
    assert_eq!(harness.sessions.len(), 1);

    harness
        .call_with("accounts.select", json!({ "account": "acct_two" }))
        .await
        .unwrap();

    assert!(
        harness.sessions.is_empty(),
        "a conversation bound to the previous account survived the switch"
    );
}

/// Selecting the account that is already serving moves nothing, and so ends
/// nothing. Seen live: a second `accounts use` on the same account reported a
/// switch that had not happened, and a switch clears every conversation and
/// every figure bound to the previous account — which here is the same one.
#[tokio::test]
async fn selecting_the_serving_account_changes_nothing_and_says_so() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness
        .call_with("accounts.select", json!({ "account": "acct_one" }))
        .await
        .unwrap();

    let input = vec![proxenos_core::responses::InputItem::Message {
        role: proxenos_core::responses::ItemRole::User,
        content: Vec::new(),
    }];
    let _session = harness.sessions.resolve(&input, &test_scope());
    assert_eq!(harness.sessions.len(), 1);

    let answer = harness
        .call_with("accounts.select", json!({ "account": "acct_one" }))
        .await
        .unwrap();

    assert_eq!(answer["selected"], json!("acct_one"));
    assert_eq!(answer["unchanged"], json!(true));
    assert_eq!(
        harness.sessions.len(),
        1,
        "a conversation was ended by a switch that moved nothing"
    );
    assert_eq!(
        proxenos::render::selected_account(&answer),
        "already serving turns as acct_one on codex"
    );
}

/// A catalog describes one account's plan. After a switch it describes the
/// account that is no longer serving, and says so.
///
/// It is fetched once, at startup, with the account selected then. Nothing
/// refetches it, so `models` and the tier validation behind `tiers.set` go on
/// answering for the previous plan — a free account keeps being told it cannot
/// have what a Plus account offers, and the other way round. Until a refetch
/// exists, the answer states that the list was not fetched for the account
/// being served rather than presenting it as this account's menu.
#[tokio::test]
async fn the_catalog_says_when_it_was_fetched_for_another_account() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();

    // Fetched for the account serving turns: nothing to flag.
    let harness = harness.with_catalog_for("acct_two").await;
    assert_eq!(
        harness.call("status").await.unwrap()["catalog_stale"],
        json!(false)
    );
    assert_eq!(harness.call("models").await.unwrap()["stale"], json!(false));

    harness
        .call_with("accounts.select", json!({ "account": "acct_one" }))
        .await
        .unwrap();

    let status = harness.call("status").await.unwrap();
    assert_eq!(
        status["catalog_stale"],
        json!(true),
        "the catalog still claims to describe the account now serving: {status}"
    );
    assert_eq!(harness.call("models").await.unwrap()["stale"], json!(true));
    assert!(
        render::status(&status).contains("acct_two"),
        "an operator should be told which account the list belongs to: {}",
        render::status(&status)
    );
}

/// A configuration mapping every tier of each named account onto the one model
/// that account's catalog offers.
///
/// The stub answers a different model per account, which is the situation this
/// exists for: two accounts with disjoint menus cannot share one mapping.
fn mapping_per_account(accounts: &[&str]) -> proxenos::config::Config {
    let mut config = proxenos::config::Config::default();
    for account in accounts {
        let model = format!("model-for-{account}");
        config.accounts.insert(
            (*account).to_owned(),
            proxenos::config::AccountConfig {
                tiers: proxenos::config::Tiers {
                    opus: Some(model.clone().into()),
                    sonnet: Some(model.clone().into()),
                    haiku: Some(model.clone().into()),
                    fable: Some(model.into()),
                },
                effort: None,
            },
        );
    }
    config
}

/// A switch refetches the catalog for the account now serving.
///
/// The list is one account's menu, so after a switch it has to be asked for
/// again. Nothing here reaches the network: the stub answers on loopback and
/// keys its answer on the account header, which is also what proves the
/// refetch was made *as* the new account rather than merely made.
#[tokio::test]
async fn selecting_an_account_refetches_the_catalog_as_that_account() {
    let catalogs = CatalogServer::start().await;
    let harness = Harness::start()
        .await
        .with_configuration(mapping_per_account(&["acct_one", "acct_two"]))
        .await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();

    let harness = harness.with_catalog_source(&catalogs.url).await;

    // The daemon started holding what it fetched for the account selected
    // then, which the stub answers with a model only that account has.
    let models = harness.call("models").await.unwrap();
    assert_eq!(models["models"][0]["id"], json!("model-for-acct_two"));

    let answer = harness
        .call_with("accounts.select", json!({ "account": "acct_one" }))
        .await
        .unwrap();
    assert_eq!(answer["catalog_refreshed"], json!(true));

    let models = harness.call("models").await.unwrap();
    assert_eq!(
        models["models"][0]["id"],
        json!("model-for-acct_one"),
        "the list still describes the account that stopped serving turns"
    );
    assert_eq!(
        models["stale"],
        json!(false),
        "a list fetched for this account is not stale"
    );
    assert_eq!(
        harness.call("status").await.unwrap()["catalog_stale"],
        json!(false)
    );

    assert_eq!(
        catalogs.accounts(),
        vec!["acct_two".to_owned(), "acct_one".to_owned()],
        "the refetch has to be made as the account now serving"
    );
}

/// A grant that becomes another account has its catalog fetched again.
///
/// The program that owns a borrowed profile signs it in as somebody else, and
/// nothing asks this daemon to switch: the name stays, the account changes.
/// The list in force still describes the account before, so the daemon's own
/// loop asks for it again as the one now serving. The mapping goes back in
/// force against it with a tier the new menu lacks marked, the way a reload
/// marks it, since nobody asked for the move and a refusal would reach nobody.
#[tokio::test]
async fn a_grant_that_becomes_another_account_has_its_catalog_fetched_again() {
    let catalogs = CatalogServer::start().await;
    let harness = Harness::start()
        .await
        .with_configuration(mapping_per_account(&["acct_two"]))
        .await;
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();
    let harness = harness.with_catalog_source(&catalogs.url).await;
    let state = harness.control.clone().expect("a state that can refetch");

    assert_eq!(
        follow_serving_account(&state).await,
        None,
        "the list describes the account serving; there is nothing to follow"
    );

    // A conversation bound while the grant was acct_two.
    let input = vec![proxenos_core::responses::InputItem::Message {
        role: proxenos_core::responses::ItemRole::User,
        content: Vec::new(),
    }];
    let _session = harness.sessions.resolve(&input, &test_scope());
    assert_eq!(harness.sessions.len(), 1);

    // The owning program signs the profile in as another account.
    harness.store.save(&grant("acct_three", "a-three")).unwrap();
    assert_eq!(
        harness.call("status").await.unwrap()["catalog_stale"],
        json!(true)
    );

    assert_eq!(follow_serving_account(&state).await, Some(true));
    assert!(
        harness.sessions.is_empty(),
        "a conversation bound to the account the grant used to be survived the move"
    );

    let models = harness.call("models").await.unwrap();
    assert_eq!(
        models["models"][0]["id"],
        json!("model-for-acct_three"),
        "the list still describes the account the grant used to be"
    );
    let status = harness.call("status").await.unwrap();
    assert_eq!(status["catalog_stale"], json!(false));
    assert_eq!(status["catalog_account"], json!("acct_three"));
    assert_eq!(
        status["missing_tiers"].as_array().map(Vec::len),
        Some(4),
        "a tier the new menu lacks is marked, not refused: {status}"
    );
    assert_eq!(
        catalogs.accounts(),
        vec!["acct_two".to_owned(), "acct_three".to_owned()],
        "the refetch has to be made as the account the grant now is"
    );
    assert_eq!(
        follow_serving_account(&state).await,
        None,
        "followed once, the next look finds nothing to do"
    );
}

/// A refetch that fails after a grant became another account keeps the list in
/// force, and the list goes on saying whose it is.
#[tokio::test]
async fn a_failed_follow_keeps_the_list_and_says_it_is_stale() {
    let catalogs = CatalogServer::start().await;
    let harness = Harness::start()
        .await
        .with_configuration(mapping_per_account(&["acct_two"]))
        .await;
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();
    let harness = harness.with_catalog_source(&catalogs.url).await;
    let state = harness.control.clone().expect("a state that can refetch");
    let tiers_before = harness.call("status").await.unwrap()["tiers"].clone();

    harness.store.save(&grant("acct_three", "a-three")).unwrap();
    catalogs.refuse();

    assert_eq!(follow_serving_account(&state).await, Some(false));

    let status = harness.call("status").await.unwrap();
    assert_eq!(status["catalog_stale"], json!(true));
    assert_eq!(status["catalog_account"], json!("acct_two"));
    assert_eq!(
        status["tiers"], tiers_before,
        "a fetch that failed moved the mapping"
    );
}

/// The list of the account already served is asked for again, and a model
/// the provider added since takes the tier mapped onto it.
///
/// A refetch whose ids match changes nothing; one that finds the new model
/// puts the mapping back in force, which clears the mark the tier carried for
/// want of it. A failed one keeps the list.
#[tokio::test]
async fn a_refetch_finds_a_model_added_since_the_start() {
    let catalogs = CatalogServer::start().await;
    let harness = Harness::start()
        .await
        .with_configuration(mapping_per_account(&["acct_two"]))
        .await;
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();
    let harness = harness.with_catalog_source(&catalogs.url).await;
    let state = harness.control.clone().expect("a state that can refetch");
    std::fs::write(
        &harness.config_file,
        "[accounts.acct_two.tiers]\n\
         opus = \"model-added-later\"\n\
         sonnet = \"model-for-acct_two\"\n\
         haiku = \"model-for-acct_two\"\n\
         fable = \"model-for-acct_two\"\n",
    )
    .unwrap();
    harness.call("config.reload").await.unwrap();
    let missing = |status: &Value| status["missing_tiers"].clone();
    let before = harness.call("status").await.unwrap();
    assert_eq!(missing(&before), json!(["opus"]), "{before}");

    assert_eq!(refetch_catalog(&state).await, Some(true));
    assert_eq!(
        missing(&harness.call("status").await.unwrap()),
        json!(["opus"]),
        "the same list moved the mapping"
    );

    catalogs.add("model-added-later");
    assert_eq!(refetch_catalog(&state).await, Some(true));
    let after = harness.call("status").await.unwrap();
    assert_eq!(missing(&after), json!([]), "{after}");
    let models = harness.call("models").await.unwrap();
    assert!(
        models["models"]
            .as_array()
            .unwrap()
            .iter()
            .any(|model| model["id"] == json!("model-added-later")),
        "{models}"
    );

    catalogs.refuse();
    assert_eq!(refetch_catalog(&state).await, Some(false));
    assert_eq!(
        harness.call("models").await.unwrap()["models"],
        models["models"],
        "a failed refetch replaced the list"
    );
}

/// `tiers` asked about another account reads that account's own mapping.
///
/// A tier is one account's mapping (§7.1): the section in force is the
/// serving account's, and a launch pinned to another (`exec --account`) runs
/// on that account's section. Read from the file, so a `tiers.set` made for
/// it since the daemon started is seen; and with no `missing_tiers`, because
/// those are a question for a catalog that is not in force here.
#[tokio::test]
async fn tiers_asked_about_another_account_reads_its_own_mapping() {
    let harness = Harness::start()
        .await
        .with_configuration(mapping_per_account(&["acct_one", "acct_two"]))
        .await;
    // Read from the file, not the daemon's copy: the file is where a
    // `tiers.set` for another account lands after start.
    std::fs::write(
        &harness.config_file,
        toml::to_string(&*harness.config).unwrap(),
    )
    .unwrap();
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();

    let other = harness
        .call_with("tiers", json!({ "account": "acct_one" }))
        .await
        .unwrap();
    assert_eq!(other["tiers"]["opus"], json!("model-for-acct_one"));
    assert_eq!(other["tiers"]["fable"], json!("model-for-acct_one"));
    assert_eq!(other["account"], json!("acct_one"));
    assert!(
        other.get("missing_tiers").is_none(),
        "another account's catalog is not in force, so nothing is claimed missing"
    );

    let unknown = harness
        .call_with("tiers", json!({ "account": "nobody" }))
        .await
        .expect_err("a name the store does not hold is refused");
    assert!(unknown.contains("nobody"), "{unknown}");
}

/// `models` asked about another account fetches that account's own menu, as
/// that account, and leaves the list in force alone.
///
/// A catalog is one account's menu (§7.0): a paid plan's and a free plan's
/// differ, so the serving account's list cannot answer for a named other. The
/// stub keys its answer on the account header, which is what proves the fetch
/// was made as the account asked about; the serving account's routing keeps
/// the list it had.
#[tokio::test]
async fn models_asked_about_another_account_fetches_as_that_account() {
    let catalogs = CatalogServer::start().await;
    let harness = Harness::start()
        .await
        .with_configuration(mapping_per_account(&["acct_one", "acct_two"]))
        .await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();
    let harness = harness.with_catalog_source(&catalogs.url).await;

    let other = harness
        .call_with("models", json!({ "account": "acct_one" }))
        .await
        .unwrap();
    assert_eq!(other["models"][0]["id"], json!("model-for-acct_one"));
    assert_eq!(other["authoritative"], json!(true));
    assert_eq!(
        other["stale"],
        json!(false),
        "a list fetched for the account asked about is not stale"
    );

    let serving = harness.call("models").await.unwrap();
    assert_eq!(
        serving["models"][0]["id"],
        json!("model-for-acct_two"),
        "the list in force is still the serving account's"
    );
    assert_eq!(
        catalogs.accounts(),
        vec!["acct_two".to_owned(), "acct_one".to_owned()],
        "the fetch has to be made as the account asked about"
    );
}

/// A refetch that fails keeps the list already in force.
///
/// Fetch failure is not evidence that a model went away (§7.1). Replacing a
/// real list with the fallback on a network blink would withdraw models the
/// account has, and every tier mapped to one would start reading as withheld.
#[tokio::test]
async fn a_failed_refetch_keeps_the_catalog_already_in_force() {
    let catalogs = CatalogServer::start().await;
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();
    let harness = harness.with_catalog_source(&catalogs.url).await;
    assert_eq!(
        harness.call("models").await.unwrap()["models"][0]["id"],
        json!("model-for-acct_two")
    );

    catalogs.refuse();
    let answer = harness
        .call_with("accounts.select", json!({ "account": "acct_one" }))
        .await
        .unwrap();

    assert_eq!(
        answer["selected"],
        json!("acct_one"),
        "the switch still happened"
    );
    assert_eq!(answer["catalog_refreshed"], json!(false));
    let models = harness.call("models").await.unwrap();
    assert_eq!(
        models["models"][0]["id"],
        json!("model-for-acct_two"),
        "a failed fetch replaced the list with something else"
    );
    // And it says the list is not this account's, which is the honest report
    // when it could not be replaced.
    assert_eq!(models["stale"], json!(true));
}

/// Two accounts on different plans, switched between in both directions,
/// with nothing edited in between.
///
/// This is what one shared `[tiers]` table cannot do: a catalog is one
/// account's menu (§7.0), so a table naming a model only one plan offers
/// refuses every switch to the other. `[accounts.<name>.tiers]` is the way to
/// hold a mapping that is right for both, and the switch resolves the account
/// being moved *to* — so the round trip has to be accepted without the
/// operator touching the file at any point in it.
#[tokio::test]
async fn switching_between_accounts_with_different_catalogs_needs_no_config_edit() {
    let catalogs = CatalogServer::start().await;
    let harness = Harness::start()
        .await
        .with_configuration(mapping_per_account(&["acct_one", "acct_two"]))
        .await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();
    let harness = harness.with_catalog_source(&catalogs.url).await;

    let written = std::fs::read_to_string(&harness.config_file).unwrap_or_default();

    for account in ["acct_one", "acct_two", "acct_one"] {
        harness
            .call_with("accounts.select", json!({ "account": account }))
            .await
            .unwrap_or_else(|error| {
                panic!("the switch to {account} should be accepted as written: {error}")
            });

        let expected = format!("model-for-{account}");
        let serving: Vec<String> = harness
            .policy
            .get()
            .tiers()
            .iter()
            .map(|tier| tier.model.clone())
            .collect();
        assert!(
            !serving.is_empty() && serving.iter().all(|model| *model == expected),
            "every tier should serve {expected}, not {serving:?}"
        );
    }

    assert_eq!(
        std::fs::read_to_string(&harness.config_file).unwrap_or_default(),
        written,
        "no switch may need the configuration file changed"
    );
}

/// The launch window is the tagged account's own, not the serving account's.
///
/// A session tagged onto another account (`exec --account`) resolves its tier
/// ids in that account's mapping, and their windows live in that account's
/// catalog. Before the env method read the same catalog `models` does, it read
/// the serving account's list in force, did not find the tagged account's
/// models there, and dropped the window — so the client fell back to 200,000
/// and compacted early. Serving `acct_two`, asked as `acct_one`, the window is
/// `acct_one`'s model's, fetched as `acct_one`: 272,000 at the default 95%
/// effective share. (`proxy-behavior.md` §7.2.)
#[tokio::test]
async fn the_launch_window_is_the_tagged_accounts_own() {
    let catalogs = CatalogServer::start().await;
    let harness = Harness::start()
        .await
        .with_configuration(mapping_per_account(&["acct_one", "acct_two"]))
        .await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();
    let harness = harness.with_catalog_source(&catalogs.url).await;

    let rendered = render::env_shell(
        &harness
            .call_with("env", json!({ "account": "acct_one" }))
            .await
            .unwrap(),
    );

    assert!(
        rendered.contains("CLAUDE_CODE_MAX_CONTEXT_TOKENS=258400"),
        "the tagged account's own window should be stated: {rendered}"
    );
    assert!(
        rendered.contains("CLAUDE_CODE_AUTO_COMPACT_WINDOW=258400"),
        "{rendered}"
    );
}

/// What the stub carries: what it was asked for, and whether it is refusing.
type CatalogState = (
    Arc<std::sync::Mutex<Vec<String>>>,
    Arc<std::sync::atomic::AtomicBool>,
    Arc<std::sync::Mutex<Vec<String>>>,
);

/// A catalog stub on loopback, answering per account.
struct CatalogServer {
    url: String,
    seen: Arc<std::sync::Mutex<Vec<String>>>,
    refusing: Arc<std::sync::atomic::AtomicBool>,
    added: Arc<std::sync::Mutex<Vec<String>>>,
}

impl CatalogServer {
    async fn start() -> Self {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let refusing = Arc::new(std::sync::atomic::AtomicBool::new(false));
        let added = Arc::new(std::sync::Mutex::new(Vec::new()));
        let state = (Arc::clone(&seen), Arc::clone(&refusing), Arc::clone(&added));

        let app = axum::Router::new().route(
            "/models",
            axum::routing::get(
                |axum::extract::State(state): axum::extract::State<CatalogState>,
                 headers: axum::http::HeaderMap| async move {
                    let (seen, refusing, added) = state;
                    let account = headers
                        .get("chatgpt-account-id")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or("unknown")
                        .to_owned();
                    if refusing.load(std::sync::atomic::Ordering::SeqCst) {
                        return (axum::http::StatusCode::SERVICE_UNAVAILABLE, String::new());
                    }
                    if let Ok(mut seen) = seen.lock() {
                        seen.push(account.clone());
                    }
                    let mut data = vec![
                        json!({ "id": format!("model-for-{account}"), "context_window": 272_000 }),
                    ];
                    if let Ok(added) = added.lock() {
                        data.extend(
                            added
                                .iter()
                                .map(|id| json!({ "id": id, "context_window": 272_000 })),
                        );
                    }
                    (
                        axum::http::StatusCode::OK,
                        json!({ "data": data }).to_string(),
                    )
                },
            ),
        );
        let app = app.with_state(state);

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });

        Self {
            url: format!("http://{addr}/models"),
            seen,
            refusing,
            added,
        }
    }

    /// A model every account's list carries from now on, the way a provider
    /// adds one while a daemon runs.
    fn add(&self, id: &str) {
        if let Ok(mut added) = self.added.lock() {
            added.push(id.to_owned());
        }
    }

    fn refuse(&self) {
        self.refusing
            .store(true, std::sync::atomic::Ordering::SeqCst);
    }

    fn accounts(&self) -> Vec<String> {
        self.seen
            .lock()
            .map(|seen| seen.clone())
            .unwrap_or_default()
    }
}

/// Removing the account that was serving turns hands over to another one,
/// which is a switch by another name: the catalog is asked for again as
/// whoever serves now.
#[tokio::test]
async fn removing_the_serving_account_refetches_the_catalog() {
    let catalogs = CatalogServer::start().await;
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();
    let harness = harness.with_catalog_source(&catalogs.url).await;

    let answer = harness.call("accounts.remove").await.unwrap();

    assert_eq!(answer["removed"], json!("acct_two"));
    assert_eq!(answer["catalog_refreshed"], json!(true));
    assert_eq!(
        harness.call("models").await.unwrap()["models"][0]["id"],
        json!("model-for-acct_one")
    );
    assert_eq!(
        catalogs.accounts(),
        vec!["acct_two".to_owned(), "acct_one".to_owned()]
    );
}

/// An account whose grant carried no email is still identified by the id the
/// backend knows it by. A null field is not a value, and treating it as one
/// hides something the answer is carrying.
#[tokio::test]
async fn the_account_list_falls_back_to_the_id_when_there_is_no_email() {
    let harness = Harness::start().await;
    harness
        .store
        .add(
            &Credentials {
                access_token: "a".to_owned(),
                refresh_token: "r".to_owned(),
                id_token: None,
                account_id: Some("acct_nameless".to_owned()),
                expires_at: None,
            },
            None,
        )
        .unwrap();

    let rendered = render::accounts(&harness.call("accounts").await.unwrap());

    assert!(rendered.contains("acct_nameless"), "{rendered}");
    assert!(!rendered.contains("id unknown"), "{rendered}");
}

/// `accounts.rename` moves the name in the store every request reads, and the
/// account keeps serving turns under it.
#[tokio::test]
async fn renaming_an_account_moves_the_name_it_is_selected_by() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();

    let answer = harness
        .call_with(
            "accounts.rename",
            json!({ "account": "acct_one", "name": "work" }),
        )
        .await
        .unwrap();

    assert_eq!(answer["renamed"], json!("acct_one"));
    assert_eq!(answer["name"], json!("work"));

    let listed = harness.call("accounts").await.unwrap();
    assert_eq!(listed["accounts"][0]["name"], json!("work"));
    assert_eq!(listed["selected"], json!("work"));
    assert_eq!(
        listed["accounts"][0]["account_id"],
        json!("acct_one"),
        "the id the backend knows it by does not move"
    );
    assert_eq!(
        harness.store.load().unwrap().unwrap().access_token,
        "a-one",
        "the grant should be untouched"
    );

    // The new name is what selects it, and a call naming neither half is
    // refused rather than doing something arbitrary.
    harness
        .call_with("accounts.select", json!({ "account": "work" }))
        .await
        .unwrap();
    let error = harness
        .call_with("accounts.rename", json!({ "account": "work" }))
        .await
        .expect_err("a rename with no new name should be refused");
    assert!(error.contains("name"), "{error}");
}

/// §3 — an account says what it authenticates with. The two kinds are spent
/// against different endpoints, so a listing that did not distinguish them
/// would leave an operator guessing which of their accounts is which.
#[tokio::test]
async fn accounts_and_status_say_what_kind_each_account_is() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add_key("billing", "key-secret", Provider::Codex)
        .unwrap();
    harness.store.select("billing").unwrap();

    let listed = harness.call("accounts").await.unwrap();
    assert_eq!(listed["accounts"][0]["kind"], json!("grant"));
    assert_eq!(listed["accounts"][1]["kind"], json!("key"));
    assert_eq!(listed["selected"], json!("billing"));
    assert!(
        !listed.to_string().contains("key-secret"),
        "the key reached a caller: {listed}"
    );

    let status = harness.call("status").await.unwrap();
    assert_eq!(status["auth"]["accounts"][1]["kind"], json!("key"));

    // And an operator sees it: a key has no address to show, so the column
    // that tells two accounts apart says what it is instead of nothing.
    let rendered = render::accounts(&listed);
    assert!(rendered.contains("key"), "{rendered}");
    assert!(rendered.contains("acct_one@example.test"), "{rendered}");
}

/// A daemon serving turns as a key is connected.
///
/// `status` read the grant, and a key is not one, so an account that could
/// serve every turn reported not connected with `login` as the advice — the
/// one thing that would not help.
#[tokio::test]
async fn status_reports_a_key_account_as_connected() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("billing", "key-secret", Provider::Codex)
        .unwrap();

    let status = harness.call("status").await.unwrap();

    assert_eq!(status["auth"]["connected"], json!(true));
    assert_eq!(status["auth"]["account"], json!("billing"));
    assert_eq!(status["auth"]["kind"], json!("key"));
    // None of these exist behind a key, and none is invented.
    assert_eq!(status["auth"]["account_id"], Value::Null);
    assert_eq!(status["auth"]["email"], Value::Null);
    assert_eq!(status["auth"]["expires_at"], Value::Null);
    assert_eq!(status["auth"]["plan"], Value::Null);
    assert_eq!(status["auth"]["dead"], json!(false));

    let rendered = render::status(&status);
    assert!(rendered.contains("billing"), "{rendered}");
    assert!(rendered.contains("key"), "{rendered}");
    assert!(!rendered.contains("not connected"), "{rendered}");
}

/// A daemon serving a key, with the grant reader the daemon really holds, is
/// not dead.
///
/// The reader asks the store for a grant, and a key is none, so `dead` read
/// true for every key daemon and a front-end showed a working provider as
/// unusable. The test above passes no reader, which is why it never saw it.
#[tokio::test]
async fn status_does_not_report_a_key_account_as_dead() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("billing", "key-secret", Provider::Codex)
        .unwrap();
    let tokens = Arc::new(proxenos::auth::grants::Grants::new(
        Arc::clone(&harness.store) as Arc<dyn CredentialStore>,
        Arc::new(proxenos::auth::grants::SystemClock),
    ));

    let harness = harness.with_tokens(Arc::clone(&tokens)).await;
    let status = harness.call("status").await.unwrap();

    assert_eq!(status["auth"]["kind"], json!("key"));
    assert_eq!(status["auth"]["dead"], json!(false));
}

/// A missing plan names no source. `grant` is where the fallback reads it
/// from, and an account holding a key has none — attributing a null to it says
/// something was asked that never was.
#[tokio::test]
async fn a_key_account_reports_no_plan_and_no_source_for_one() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("billing", "key-secret", Provider::Codex)
        .unwrap();

    let status = harness.call("status").await.unwrap();
    assert_eq!(status["auth"]["plan"], Value::Null);
    assert_eq!(status["auth"]["plan_source"], Value::Null);

    // A grant still says where its plan came from.
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness.store.select("acct_one").unwrap();
    let status = harness.call("status").await.unwrap();
    assert_eq!(status["auth"]["plan"], json!("plus"));
    assert_eq!(status["auth"]["plan_source"], json!("grant"));
}

/// A grant this daemon knows no address or id for is not a key, and does not
/// read as one.
#[tokio::test]
async fn a_thin_grant_is_not_rendered_as_a_key() {
    let harness = Harness::start().await;
    harness
        .store
        .add(
            &Credentials {
                access_token: "a".to_owned(),
                refresh_token: "r".to_owned(),
                id_token: None,
                account_id: None,
                expires_at: None,
            },
            Some("mystery"),
        )
        .unwrap();

    let rendered = render::accounts(&harness.call("accounts").await.unwrap());
    assert!(rendered.contains("mystery"), "{rendered}");
    assert!(!rendered.contains("key"), "{rendered}");
}

/// A configuration whose named account maps a tier to `model`.
fn mapping_for(account: &str, model: &str) -> proxenos::config::Config {
    let mut config = proxenos::config::Config::default();
    // The shared table names a model this harness's catalog has, so what the
    // account does not override still validates — the assertion is about the
    // one tier it does.
    config.tiers = proxenos::config::Tiers {
        opus: Some("gpt-5.6-terra".into()),
        sonnet: Some("gpt-5.6-terra".into()),
        haiku: Some("gpt-5.6-terra".into()),
        fable: Some("gpt-5.6-terra".into()),
    };
    config.accounts.insert(
        account.to_owned(),
        proxenos::config::AccountConfig {
            tiers: proxenos::config::Tiers {
                opus: Some(model.to_owned().into()),
                ..proxenos::config::Tiers::default()
            },
            effort: Some("low".to_owned()),
        },
    );
    config
}

/// A switch puts the account's own mapping in force.
///
/// A catalog is one account's menu, so the mapping that was routing turns a
/// moment ago describes the account just moved off. Leaving it in place is how
/// a switch ends with every turn dispatched to a model this account is not
/// offered.
#[tokio::test]
async fn selecting_an_account_puts_its_own_mapping_in_force() {
    let harness = Harness::start()
        .await
        .with_configuration(mapping_for("acct_one", "gpt-5.4-mini"))
        .await;
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();

    harness
        .call_with("accounts.select", json!({ "account": "acct_one" }))
        .await
        .unwrap();

    let opus = harness
        .policy
        .get()
        .tiers()
        .iter()
        .find(|tier| tier.tier == "opus")
        .unwrap()
        .model
        .clone();
    assert_eq!(
        opus, "gpt-5.4-mini",
        "the selected account's mapping did not reach what routes turns"
    );
    assert_eq!(
        harness.policy.get().effort_ceiling(),
        Some(proxenos_core::responses::Effort::Low),
        "the selected account's ceiling did not reach what routes turns"
    );
}

/// A switch whose mapping the target account cannot serve is refused, and
/// leaves the daemon exactly where it was.
///
/// The alternative is a daemon serving an account whose every turn is
/// dispatched to a model the backend will not answer for — a failure that
/// arrives one turn later, upstream, saying nothing about tier mapping.
#[tokio::test]
async fn a_switch_the_target_account_cannot_serve_is_refused() {
    let harness = Harness::start()
        .await
        .with_configuration(mapping_for("acct_one", "a-model-this-account-has-not"))
        .await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness.store.select("acct_two").unwrap();

    let error = harness
        .call_with("accounts.select", json!({ "account": "acct_one" }))
        .await
        .unwrap_err();

    assert!(
        error.contains("a-model-this-account-has-not"),
        "the refusal should name the model: {error}"
    );
    // The tier table is shared and a catalog is one account's menu (§7.0), so
    // this recurs on every switch between accounts on different plans. Naming
    // only the model reads as a broken mapping rather than as one belonging to
    // a different account, and the operator hits it again on the way back.
    assert!(
        error.contains("acct_one") && error.contains("[accounts.acct_one.tiers]"),
        "the refusal should say whose menu refused, and how to give that \
         account its own mapping: {error}"
    );
    assert_eq!(
        harness.store.load().unwrap().unwrap().access_token,
        "a-two",
        "a refused switch must leave the store where it was"
    );
}

/// Renaming an account takes its configuration with it.
///
/// The section is keyed by the name, so a rename that left it behind would
/// detach a mapping from the account it was written for — and a section naming
/// nobody is not an error, so nothing would say so. Only the header moves: what
/// the operator wrote about why a tier is what it is stays where it was.
#[tokio::test]
async fn renaming_an_account_moves_its_configuration_section() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("spare"))
        .unwrap();
    std::fs::write(
        &harness.config_file,
        "[accounts.spare]\n\
         effort = \"low\"\n\n\
         # opus is terra here because this account is on the plan that has it\n\
         [accounts.spare.tiers]\n\
         opus = \"gpt-5.6-terra\"\n",
    )
    .unwrap();

    let answer = harness
        .call_with(
            "accounts.rename",
            json!({ "account": "spare", "name": "work" }),
        )
        .await
        .unwrap();

    assert_eq!(answer["moved_configuration"], json!(true));
    let written = std::fs::read_to_string(&harness.config_file).unwrap();
    assert!(
        written.contains("[accounts.work]") && written.contains("[accounts.work.tiers]"),
        "both tables should have moved: {written}"
    );
    assert!(
        !written.contains("[accounts.spare"),
        "nothing should still be filed under the old name: {written}"
    );
    assert!(
        written.contains("# opus is terra here because this account is on the plan that has it"),
        "the comment explaining the mapping should survive: {written}"
    );
    assert!(
        written.contains("effort = \"low\""),
        "the body of each table should survive: {written}"
    );
}

/// An account with no section is renamed without the file being touched.
///
/// Most accounts have none. Writing one out of the shipped example for a
/// rename would put a file on disk the operator never asked for.
#[tokio::test]
async fn renaming_an_account_with_no_section_writes_nothing() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("spare"))
        .unwrap();

    let answer = harness
        .call_with(
            "accounts.rename",
            json!({ "account": "spare", "name": "work" }),
        )
        .await
        .unwrap();

    assert_eq!(answer["moved_configuration"], json!(false));
    assert!(
        !harness.config_file.exists(),
        "a rename with nothing to move should not create a configuration file"
    );
}

/// A persisted tier change is written where the value is read from.
///
/// The serving account's section shadows the shared table for the tiers it
/// names, so writing the shared one would leave the change in force on this
/// daemon and gone at the next start — written, and left looking applied.
#[tokio::test]
async fn a_persisted_tier_is_written_under_the_account_that_shadows_it() {
    let harness = Harness::start()
        .await
        .with_configuration(mapping_for("spare", "gpt-5.6-terra"))
        .await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("spare"))
        .unwrap();
    std::fs::write(
        &harness.config_file,
        "[tiers]\n\
         opus   = \"gpt-5.6-terra\"\n\
         sonnet = \"gpt-5.6-terra\"\n\n\
         [accounts.spare.tiers]\n\
         opus = \"gpt-5.6-terra\"\n",
    )
    .unwrap();

    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "opus": "gpt-5.4-mini", "sonnet": "gpt-5.4-mini" }, "persist": true }),
        )
        .await
        .unwrap();

    let written: toml::Value =
        toml::from_str(&std::fs::read_to_string(&harness.config_file).unwrap()).unwrap();
    assert_eq!(
        written["accounts"]["spare"]["tiers"]["opus"].as_str(),
        Some("gpt-5.4-mini"),
        "opus is shadowed by the account section, so that is where it belongs"
    );
    assert_eq!(
        written["tiers"]["sonnet"].as_str(),
        Some("gpt-5.4-mini"),
        "sonnet is not shadowed, so the shared table is where it is read from"
    );
    assert_eq!(
        written["tiers"]["opus"].as_str(),
        Some("gpt-5.6-terra"),
        "the shared opus is not what this account reads, and was not touched"
    );
}

/// A change aimed at an account that is not serving turns is written and not
/// applied, and says which.
#[tokio::test]
async fn a_tier_set_for_another_account_is_written_but_not_in_force() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("spare"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), Some("work"))
        .unwrap();
    harness.store.select("work").unwrap();

    let before = harness.policy.get().tiers().to_vec();
    harness
        .call_with(
            "tiers.set",
            json!({ "account": "spare", "tiers": { "opus": "gpt-5.4-mini" }, "persist": true }),
        )
        .await
        .unwrap();

    let written: toml::Value =
        toml::from_str(&std::fs::read_to_string(&harness.config_file).unwrap()).unwrap();
    assert_eq!(
        written["accounts"]["spare"]["tiers"]["opus"].as_str(),
        Some("gpt-5.4-mini")
    );
    assert_eq!(
        harness.policy.get().tiers(),
        before,
        "the account serving turns is `work`, so nothing routing should have moved"
    );
}

/// The same call without `persist` would change nothing anywhere, and says so
/// rather than answering as though it did something.
#[tokio::test]
async fn a_tier_set_for_another_account_without_persist_is_refused() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("spare"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), Some("work"))
        .unwrap();
    harness.store.select("work").unwrap();

    let error = harness
        .call_with(
            "tiers.set",
            json!({ "account": "spare", "tiers": { "opus": "gpt-5.4-mini" } }),
        )
        .await
        .unwrap_err();

    assert!(error.contains("persist"), "{error}");
}

/// A mapping written for another account is not validated against the serving
/// account's catalog.
///
/// The list in force is one account's menu, and a mapping written for a
/// different account makes no claim about it. Refusing here would refuse the
/// case per-account mappings exist for: a model one plan has and the other
/// does not.
#[tokio::test]
async fn a_tier_set_for_another_account_is_not_judged_by_this_ones_catalog() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("spare"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), Some("work"))
        .unwrap();
    harness.store.select("work").unwrap();

    harness
        .call_with(
            "tiers.set",
            json!({
                "account": "spare",
                "tiers": { "opus": "a-model-only-spare-has" },
                "persist": true,
            }),
        )
        .await
        .unwrap();

    let written: toml::Value =
        toml::from_str(&std::fs::read_to_string(&harness.config_file).unwrap()).unwrap();
    assert_eq!(
        written["accounts"]["spare"]["tiers"]["opus"].as_str(),
        Some("a-model-only-spare-has")
    );
}

/// A mapping this daemon persisted is in force when that account is selected.
///
/// Write it, then switch to it, is the feature's own workflow. Resolving from a
/// startup snapshot meant the section had been written, the switch reported
/// success, and the shared table went into force instead — silently, until a
/// restart.
#[tokio::test]
async fn a_mapping_persisted_here_is_what_a_switch_puts_in_force() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("spare"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), Some("work"))
        .unwrap();

    std::fs::write(
        &harness.config_file,
        "[tiers]\n\
         opus   = \"gpt-5.6-terra\"\n\
         sonnet = \"gpt-5.6-terra\"\n\
         haiku  = \"gpt-5.6-terra\"\n\
         fable  = \"gpt-5.6-terra\"\n",
    )
    .unwrap();

    harness
        .call_with(
            "tiers.set",
            json!({
                "account": "spare",
                "tiers": { "opus": "gpt-5.4-mini" },
                "persist": true,
            }),
        )
        .await
        .unwrap();
    harness
        .call_with("accounts.select", json!({ "account": "spare" }))
        .await
        .unwrap();

    let opus = harness
        .policy
        .get()
        .tiers()
        .iter()
        .find(|tier| tier.tier == "opus")
        .unwrap()
        .model
        .clone();
    assert_eq!(
        opus, "gpt-5.4-mini",
        "the section this daemon wrote was not what the switch resolved"
    );
}

/// A change persisted after the daemon created a section goes into that
/// section, not into the shared table it now shadows.
#[tokio::test]
async fn a_second_persisted_change_lands_where_the_first_one_put_the_section() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("work"))
        .unwrap();

    std::fs::write(
        &harness.config_file,
        "[tiers]\n\
         opus   = \"gpt-5.6-terra\"\n\
         sonnet = \"gpt-5.6-terra\"\n\
         haiku  = \"gpt-5.6-terra\"\n\
         fable  = \"gpt-5.6-terra\"\n",
    )
    .unwrap();

    harness
        .call_with(
            "tiers.set",
            json!({
                "account": "work",
                "tiers": { "opus": "gpt-5.4-mini" },
                "persist": true,
            }),
        )
        .await
        .unwrap();
    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "opus": "gpt-5.6-terra" }, "persist": true }),
        )
        .await
        .unwrap();

    let written: toml::Value =
        toml::from_str(&std::fs::read_to_string(&harness.config_file).unwrap()).unwrap();
    assert_eq!(
        written["accounts"]["work"]["tiers"]["opus"].as_str(),
        Some("gpt-5.6-terra"),
        "the second change was written to a table the first one now shadows"
    );
}

/// A rename the store refuses leaves the configuration file alone.
///
/// Writing the file first meant a refused rename still moved the section: the
/// account already holding the new name inherited another account's mapping,
/// and the other lost its own, with the error saying nothing about the file.
#[tokio::test]
async fn a_refused_rename_does_not_move_the_section() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("alpha"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), Some("bravo"))
        .unwrap();
    let before = "[accounts.alpha.tiers]\nopus = \"gpt-5.6-terra\"\n";
    std::fs::write(&harness.config_file, before).unwrap();

    harness
        .call_with(
            "accounts.rename",
            json!({ "account": "alpha", "name": "bravo" }),
        )
        .await
        .unwrap_err();

    assert_eq!(
        std::fs::read_to_string(&harness.config_file).unwrap(),
        before,
        "a refused rename rewrote the configuration file"
    );
}

/// A rename onto a name whose section is still in the file is refused.
///
/// Removing an account leaves its section behind, so a name can be free in
/// the store and taken in the file. Moving onto it would define one table
/// twice, which TOML refuses — and the daemon would fail to start on a file the
/// operator never edited.
#[tokio::test]
async fn a_rename_onto_an_occupied_section_is_refused() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("alpha"))
        .unwrap();
    std::fs::write(
        &harness.config_file,
        "[accounts.alpha.tiers]\nopus = \"gpt-5.6-terra\"\n\n\
         [accounts.bravo.tiers]\nopus = \"gpt-5.4-mini\"\n",
    )
    .unwrap();

    let error = harness
        .call_with(
            "accounts.rename",
            json!({ "account": "alpha", "name": "bravo" }),
        )
        .await
        .unwrap_err();

    assert!(error.contains("bravo"), "{error}");
    let names: Vec<String> = harness
        .store
        .accounts()
        .unwrap()
        .into_iter()
        .map(|account| account.name)
        .collect();
    assert_eq!(
        names,
        vec!["alpha".to_owned()],
        "a refused rename must leave the store where it was"
    );
}

/// What the daemon holds about an account follows it to its new name. The
/// quota and the tally are keyed by name, so a rename that moved only the
/// store left `usage` blank for the account and its spend at zero.
#[tokio::test]
async fn a_rename_carries_what_the_daemon_measured_for_the_account() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("alpha"))
        .unwrap();
    harness.usage.record_spend(Some("alpha"), 1200, 34);

    harness
        .call_with(
            "accounts.rename",
            json!({ "account": "alpha", "name": "bravo" }),
        )
        .await
        .unwrap();

    assert_eq!(harness.usage.spent_for("bravo").total(), 1234);
    assert_eq!(harness.usage.spent_for("alpha").total(), 0);
}

/// A mapping written for another account is checked against that account's
/// mapping. The serving one's efforts say nothing about it: judged against
/// them, a valid write for `spare` was refused over a conflict only the
/// serving account had.
#[tokio::test]
async fn a_write_for_another_account_is_checked_against_its_own_mapping() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("work"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), Some("spare"))
        .unwrap();
    harness.store.select("work").unwrap();
    let mut serving = tiers();
    serving[0].effort = Some("high".to_owned());
    harness.policy.set_tiers(serving);
    std::fs::write(
        &harness.config_file,
        "[accounts.spare.tiers]\nopus = \"gpt-5.4-mini\"\n",
    )
    .unwrap();

    harness
        .call_with(
            "tiers.set",
            json!({
                "tiers": { "sonnet": { "model": "gpt-5.6-terra", "effort": "low" } },
                "account": "spare",
                "persist": true,
            }),
        )
        .await
        .expect("spare maps opus elsewhere, so nothing in its mapping conflicts");
}

/// Removing an account's ceiling reports the shared one, which is what applies.
///
/// `null` under an account section removes that account's override rather than
/// removing every ceiling. Reporting "no ceiling" would be a figure that lasted
/// until the next start and then quietly came back.
#[tokio::test]
async fn removing_an_accounts_ceiling_leaves_the_shared_one_in_force() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("work"))
        .unwrap();
    std::fs::write(
        &harness.config_file,
        "effort = \"medium\"\n\n[accounts.work]\neffort = \"high\"\n",
    )
    .unwrap();

    let answer = harness
        .call_with("effort.set", json!({ "effort": null, "persist": true }))
        .await
        .unwrap();

    assert_eq!(
        answer["effort"],
        json!("medium"),
        "the shared ceiling is what applies once the override is gone"
    );
    assert_eq!(
        harness.policy.get().effort_ceiling(),
        Some(proxenos_core::responses::Effort::Medium),
        "what routes turns disagreed with what a restart would produce"
    );
}

/// A change written for an account that is not serving turns does not report
/// itself as in effect.
#[tokio::test]
async fn a_change_for_another_account_does_not_claim_to_be_in_effect() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("spare"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), Some("work"))
        .unwrap();
    harness.store.select("work").unwrap();

    let answer = harness
        .call_with(
            "tiers.set",
            json!({
                "account": "spare",
                "tiers": { "opus": "gpt-5.4-mini" },
                "persist": true,
            }),
        )
        .await
        .unwrap();

    assert_eq!(answer["account"], json!("spare"));
    assert!(
        !answer["detail"].as_str().unwrap().contains("in effect now"),
        "nothing here changed, and the answer said it had: {}",
        answer["detail"]
    );
}

/// Consent is not revoked while the file still pins an account anywhere,
/// including a section not in force now: that account's turns, or a session
/// tagged onto it, would be refused from then on.
#[tokio::test]
async fn consent_is_not_revoked_while_the_file_pins_an_account() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("spare"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), Some("work"))
        .unwrap();
    harness.store.select("work").unwrap();
    std::fs::write(
        &harness.config_file,
        "cross_account_tiers = true\n\n[accounts.spare.tiers]\nhaiku = { account = \"work\", model = \"gpt-5.6-luna\" }\n",
    )
    .unwrap();

    let refusal = harness
        .call_with("cross_account_tiers.set", json!({ "enabled": false }))
        .await
        .expect_err("spare's section still pins work");
    assert!(refusal.contains("spare"), "{refusal}");
}

/// A ceiling written for another account reports that account's ceiling, the
/// one its turns will run under, not the serving account's.
#[tokio::test]
async fn a_ceiling_written_for_another_account_reports_that_accounts_ceiling() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("spare"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), Some("work"))
        .unwrap();
    harness.store.select("work").unwrap();
    std::fs::write(&harness.config_file, "effort = \"medium\"\n").unwrap();

    let answer = harness
        .call_with(
            "effort.set",
            json!({ "effort": "low", "account": "spare", "persist": true }),
        )
        .await
        .unwrap();

    assert_eq!(answer["account"], json!("spare"));
    assert_eq!(answer["effort"], json!("low"), "{answer}");
}

/// §9.1 — a tier whose turns are relayed is not measured against the first
/// provider's catalog.
///
/// The id belongs to the second provider and is absent from this list by
/// construction, so validating it here refuses a mapping that is correct, with
/// a message naming a menu it was never offered on.
#[tokio::test]
async fn setting_a_relay_bound_tier_is_not_refused_by_the_first_providers_catalog() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("relay", "relay-key-value", Provider::Anthropic)
        .unwrap();
    harness.store.select("relay").unwrap();

    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "sonnet": "claude-sonnet-5" } }),
        )
        .await
        .expect("a relayed id is not the catalog's to refuse");

    assert_eq!(
        harness
            .policy
            .get()
            .tiers()
            .iter()
            .find(|tier| tier.tier == "sonnet")
            .map(|tier| tier.model.as_str()),
        Some("claude-sonnet-5")
    );
}

/// The same tier is not reported as a model the backend withholds, either.
///
/// The catalog here hides an entry under the relayed id — contrived, so that
/// the exclusion is observable at all — because an id the first provider has
/// never heard of would drop out of that report by accident rather than by
/// rule, and an accident is not a thing a later change has to keep.
#[tokio::test]
async fn a_relay_bound_tier_is_not_reported_as_a_withheld_model() {
    let harness = Harness::with_catalog(
        r#"{"data":[{"id":"gpt-5.6-terra","context_window":272000},
                    {"id":"claude-sonnet-5","context_window":200000,"visibility":"hide"}]}"#,
        "gpt-5.6-terra",
    )
    .await;
    harness
        .store
        .add_key("relay", "relay-key-value", Provider::Anthropic)
        .unwrap();
    harness.store.select("relay").unwrap();
    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "sonnet": "claude-sonnet-5" } }),
        )
        .await
        .unwrap();

    let status = harness.call("status").await.unwrap();
    assert_eq!(
        status["unlisted_tiers"],
        json!([]),
        "the first provider's catalog does not speak for a relayed id"
    );
}

/// A daemon whose `env` answers for exactly this mapping and these accounts.
///
/// Built by hand rather than through the harness because the cases below turn
/// on which provider each tier's account is on, and that is the one thing the
/// harness fixes at start.
async fn env_for(
    dir: &tempfile::TempDir,
    tiers: Vec<ResolvedTier>,
    accounts: impl Fn(&FileStore),
) -> Value {
    env_for_with(dir, tiers, accounts, proxenos::config::Config::default()).await
}

/// The same, over a stated configuration: the account sections are what
/// decide whether a relayed tier hands its id to the client at all.
async fn env_for_with(
    dir: &tempfile::TempDir,
    tiers: Vec<ResolvedTier>,
    accounts: impl Fn(&FileStore),
    config: proxenos::config::Config,
) -> Value {
    env_asking(dir, tiers, accounts, config, None)
        .await
        .result
        .unwrap()
}

/// The same, asking `env` for the account a launch would be served as
/// (`api.md` §2.2), and answering with the whole response so a refusal can be
/// read as one.
async fn env_asking(
    dir: &tempfile::TempDir,
    tiers: Vec<ResolvedTier>,
    accounts: impl Fn(&FileStore),
    config: proxenos::config::Config,
    account: Option<&str>,
) -> proxenos::control::protocol::Response {
    asking(dir, "env", tiers, accounts, config, account).await
}

/// The same for `models`: the list a launch reads to decide whether an id has
/// a long-context variant to upgrade to (`api.md` §3).
async fn models_asking(
    dir: &tempfile::TempDir,
    tiers: Vec<ResolvedTier>,
    accounts: impl Fn(&FileStore),
    account: Option<&str>,
) -> proxenos::control::protocol::Response {
    asking(
        dir,
        "models",
        tiers,
        accounts,
        proxenos::config::Config::default(),
        account,
    )
    .await
}

/// One method, asked of one daemon, optionally about one account.
async fn asking(
    dir: &tempfile::TempDir,
    method: &str,
    tiers: Vec<ResolvedTier>,
    accounts: impl Fn(&FileStore),
    config: proxenos::config::Config,
    account: Option<&str>,
) -> proxenos::control::protocol::Response {
    let store = Arc::new(FileStore::new(dir.path().join("credentials.json")));
    accounts(&store);
    let state = ControlState {
        supervised: None,
        port: 8787,
        policy: Arc::new(proxenos::policy::Policy::new(
            proxenos::policy::Snapshot::new(
                tiers,
                None,
                proxenos::config::CrossAccountTiers::Permitted,
            ),
        )),
        catalog: Arc::new(CatalogSource::fixed(
            Catalog::parse(
                r#"{"data":[{"id":"gpt-5.6-terra","context_window":272000},
                            {"id":"gpt-5.4-mini","context_window":200000}]}"#,
                95.0,
            )
            .unwrap(),
        )),
        credentials: store as Arc<dyn AccountStore>,
        capture: Arc::new(proxenos::recorder::Switches::default()),
        usage: Arc::new(proxenos::usage::UsageStore::default()),
        refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
        config: Arc::new(config),
        shutdown: Arc::new(proxenos::daemon::Shutdown::default()),
        tokens: None,
        usage_endpoint: String::new(),
        anthropic_usage_endpoint: String::new(),
        anthropic_profile_endpoint: String::new(),
        sessions: Arc::new(proxenos::session::SessionStore::new()),
        config_path: None,
    };

    let params = account.map(|account| json!({ "account": account }));
    control::answer(
        &state,
        &json!({ "jsonrpc": "2.0", "id": 1, "method": method, "params": params }).to_string(),
    )
    .await
}

fn relayed(name: &'static str) -> impl Fn(&FileStore) {
    move |store: &FileStore| {
        store
            .add_key(name, "relay-key-value", Provider::Anthropic)
            .unwrap();
        store.select(name).unwrap();
    }
}

/// §7.2 — a mapping served entirely by the relay states no window at all.
///
/// The client recognizes these ids natively and already knows their windows, so
/// an override here would replace a real figure with one the first provider's
/// catalog cannot supply. And `CLAUDE_CODE_DISABLE_1M_CONTEXT` is omitted:
/// measured, it strips `context-1m-2025-08-07` from the beta list on the wire,
/// so setting it would deny an entitlement the account may actually hold.
#[tokio::test]
async fn an_all_relay_mapping_states_no_window_and_no_long_context_flag() {
    let dir = tempfile::tempdir().unwrap();
    let result = env_for(
        &dir,
        ["opus", "sonnet", "haiku", "fable"]
            .into_iter()
            .map(|tier| ResolvedTier {
                effort: None,
                defaulted: false,
                missing: None,
                account: None,
                tier,
                model: "claude-sonnet-5".to_owned(),
            })
            .collect(),
        relayed("relay"),
    )
    .await;

    // All three renderings of one variable set: the shell exports, the settings
    // document, and the list `exec` puts on the child.
    let shell = render::env_shell(&result);
    let settings: Value = serde_json::from_str(&render::settings_json(&result)).unwrap();
    let injected: std::collections::BTreeMap<String, String> =
        render::variables(&result).into_iter().collect();

    for absent in [
        "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
        "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
        "CLAUDE_CODE_DISABLE_1M_CONTEXT",
        "CLAUDE_CODE_AUTO_MODE_SERVER",
    ] {
        assert!(!shell.contains(absent), "{absent} in {shell}");
        assert_eq!(settings["env"][absent], Value::Null, "{absent} in settings");
        assert!(!injected.contains_key(absent), "{absent} in exec's injects");
    }

    // And no model id either (§7.2): these came from the shared table, which
    // is the first provider's menu. A relayed tier decides nothing, and
    // handing the client an id from that table sends the other provider a
    // model it never had — seen live as `--model haiku` arriving at the second
    // provider as `gpt-5.6-luna`. Absent the variable, the client's own id for
    // the tier relays verbatim, which is the one id that is known to work.
    for tier in ["OPUS", "SONNET", "HAIKU", "FABLE"] {
        let variable = format!("ANTHROPIC_DEFAULT_{tier}_MODEL");
        assert!(!shell.contains(&variable), "{variable} in {shell}");
        assert_eq!(
            settings["env"][&variable],
            Value::Null,
            "{variable} in settings"
        );
        assert!(
            !injected.contains_key(&variable),
            "{variable} in exec's injects"
        );
    }
}

/// §7.2 — a relayed tier hands its id over only where the operator named it
/// for the relaying account.
///
/// `[accounts.<name>.tiers]` is a statement about that account's own menu; the
/// shared table is not. One tier stated, one left to the table: the stated one
/// reaches the client and the other is left to the client's own default.
#[tokio::test]
async fn a_relayed_tier_hands_over_only_the_id_its_account_names() {
    let dir = tempfile::tempdir().unwrap();
    let config: proxenos::config::Config = toml::from_str(
        r#"
[tiers]
opus = "gpt-5.6-terra"
sonnet = "gpt-5.6-terra"
haiku = "gpt-5.4-mini"
fable = "gpt-5.6-terra"

[accounts.relay.tiers]
sonnet = "claude-sonnet-5"
"#,
    )
    .unwrap();
    let tiers = [
        ("opus", "gpt-5.6-terra"),
        ("sonnet", "claude-sonnet-5"),
        ("haiku", "gpt-5.4-mini"),
        ("fable", "gpt-5.6-terra"),
    ]
    .into_iter()
    .map(|(tier, model)| ResolvedTier {
        effort: None,
        defaulted: false,
        missing: None,
        account: None,
        tier,
        model: model.to_owned(),
    })
    .collect();
    let result = env_for_with(&dir, tiers, relayed("relay"), config).await;
    let injected: std::collections::BTreeMap<String, String> =
        render::variables(&result).into_iter().collect();

    assert_eq!(
        injected
            .get("ANTHROPIC_DEFAULT_SONNET_MODEL")
            .map(String::as_str),
        Some("claude-sonnet-5")
    );
    for absent in [
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_FABLE_MODEL",
    ] {
        assert!(!injected.contains_key(absent), "{absent} in {injected:?}");
    }
}

/// A selection on the first provider, with an account on the second stored
/// beside it. The fork of §9.1 falls one way for the selection and the other
/// way for the launch account, which is the whole of what the cases below turn
/// on.
fn a_translating_selection_beside_a_relay_account(store: &FileStore) {
    store
        .add(
            &Credentials {
                access_token: "serving".to_owned(),
                refresh_token: "refresh".to_owned(),
                id_token: None,
                account_id: Some("acct_serving".to_owned()),
                expires_at: Some(u64::MAX / 2),
            },
            None,
        )
        .unwrap();
    store
        .add_key("relay", "relay-key-value", Provider::Anthropic)
        .unwrap();
    store.select("acct_serving").unwrap();
}

/// The shared table, as an operator on the first provider would write it.
fn a_first_provider_mapping() -> Vec<ResolvedTier> {
    [
        ("opus", "gpt-5.6-terra"),
        ("sonnet", "gpt-5.6-terra"),
        ("haiku", "gpt-5.4-mini"),
        ("fable", "gpt-5.6-terra"),
    ]
    .into_iter()
    .map(|(tier, model)| ResolvedTier {
        effort: None,
        defaulted: false,
        missing: None,
        account: None,
        tier,
        model: model.to_owned(),
    })
    .collect()
}

fn injected(result: &Value) -> std::collections::BTreeMap<String, String> {
    render::variables(result).into_iter().collect()
}

/// §2.2 — `env` for a named account answers for that account's side of the
/// fork, not the selection's.
///
/// `exec --account` decides who serves every turn of the session it starts
/// (§2.3), and the launch it starts has to be handed the environment that
/// decision produces. Handed the selection's instead, a session tagged with an
/// account on the second provider is given the first provider's ids and sends
/// them: seen live as the backend refusing `gpt-5.6-luna` as an unrecognized
/// model, with `--model claude-sonnet-5` the only way past it.
#[tokio::test]
async fn the_environment_for_a_named_account_takes_that_accounts_side_of_the_fork() {
    let dir = tempfile::tempdir().unwrap();

    // Unasked, nothing moves: the selection translates, so every tier still
    // hands its id over.
    let selection = env_for(
        &dir,
        a_first_provider_mapping(),
        a_translating_selection_beside_a_relay_account,
    )
    .await;
    assert_eq!(
        injected(&selection)
            .get("ANTHROPIC_DEFAULT_SONNET_MODEL")
            .map(String::as_str),
        Some("gpt-5.6-terra")
    );

    let dir = tempfile::tempdir().unwrap();
    let launch = env_asking(
        &dir,
        a_first_provider_mapping(),
        a_translating_selection_beside_a_relay_account,
        proxenos::config::Config::default(),
        Some("relay"),
    )
    .await
    .result
    .unwrap();
    let injected = injected(&launch);

    for absent in [
        "ANTHROPIC_DEFAULT_OPUS_MODEL",
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_FABLE_MODEL",
        "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
        "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
        "CLAUDE_CODE_DISABLE_1M_CONTEXT",
        "CLAUDE_CODE_AUTO_MODE_SERVER",
    ] {
        assert!(!injected.contains_key(absent), "{absent} in {injected:?}");
    }

    // The policy half takes the same account: every tier of this session
    // relays, so the skill documenting the second provider's API is the right
    // reference rather than the wrong one.
    assert_eq!(launch["settings"]["permissions"], Value::Null);
}

/// §2.2 — and it hands over the ids the operator stated for that account.
///
/// `[accounts.<name>.tiers]` is a statement about that account's own menu, and
/// it is read for the account the launch names exactly as it is read for the
/// account that is selected.
#[tokio::test]
async fn the_environment_for_a_named_account_states_the_ids_that_account_names() {
    let dir = tempfile::tempdir().unwrap();
    let config: proxenos::config::Config = toml::from_str(
        r#"
[tiers]
opus   = "gpt-5.6-terra"
sonnet = "gpt-5.6-terra"
haiku  = "gpt-5.4-mini"
fable  = "gpt-5.6-terra"

[accounts.relay.tiers]
opus = "claude-opus-5"
"#,
    )
    .unwrap();

    let launch = env_asking(
        &dir,
        a_first_provider_mapping(),
        a_translating_selection_beside_a_relay_account,
        config,
        Some("relay"),
    )
    .await
    .result
    .unwrap();
    let injected = injected(&launch);

    assert_eq!(
        injected
            .get("ANTHROPIC_DEFAULT_OPUS_MODEL")
            .map(String::as_str),
        Some("claude-opus-5")
    );
    for absent in [
        "ANTHROPIC_DEFAULT_SONNET_MODEL",
        "ANTHROPIC_DEFAULT_HAIKU_MODEL",
        "ANTHROPIC_DEFAULT_FABLE_MODEL",
    ] {
        assert!(!injected.contains_key(absent), "{absent} in {injected:?}");
    }
}

/// The other direction: a launch named onto an account that translates gets
/// that account's mapping, section and all.
///
/// The selection relays here, so the mapping in force states nothing. The
/// account the launch names is on the first provider and its section replaces
/// the tiers it names, exactly as a switch to it would resolve them.
#[tokio::test]
async fn the_environment_for_a_translating_account_resolves_its_own_section() {
    let dir = tempfile::tempdir().unwrap();
    let config: proxenos::config::Config = toml::from_str(
        r#"
[tiers]
opus   = "gpt-5.6-terra"
sonnet = "gpt-5.6-terra"
haiku  = "gpt-5.6-terra"
fable  = "gpt-5.6-terra"

[accounts.spare.tiers]
haiku = "gpt-5.4-mini"
"#,
    )
    .unwrap();

    let launch = env_asking(
        &dir,
        Vec::new(),
        |store: &FileStore| {
            store
                .add_key("relay", "relay-key-value", Provider::Anthropic)
                .unwrap();
            store
                .add_key("spare", "spare-key-value", Provider::Codex)
                .unwrap();
            store.select("relay").unwrap();
        },
        config,
        Some("spare"),
    )
    .await
    .result
    .unwrap();
    let injected = injected(&launch);

    assert_eq!(
        injected
            .get("ANTHROPIC_DEFAULT_HAIKU_MODEL")
            .map(String::as_str),
        Some("gpt-5.4-mini")
    );
    assert_eq!(
        injected
            .get("ANTHROPIC_DEFAULT_OPUS_MODEL")
            .map(String::as_str),
        Some("gpt-5.6-terra")
    );
    // Every tier translates for this account, so the window the catalog knows
    // is stated and the long-context flag comes back.
    assert_eq!(
        injected
            .get("CLAUDE_CODE_DISABLE_1M_CONTEXT")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        injected
            .get("CLAUDE_CODE_AUTO_MODE_SERVER")
            .map(String::as_str),
        Some("0")
    );
}

/// §2.3 — `exec --account` says which mapping the session was given.
///
/// The flag decides the payer, which `serving as` already prints, and the
/// provider whose ids the client is handed, which nothing else does. Both
/// readings are covered here: a mapping stated for the account, and one left
/// to the client's own ids.
#[tokio::test]
async fn a_named_launch_reports_the_mapping_it_was_given() {
    let dir = tempfile::tempdir().unwrap();
    let config: proxenos::config::Config = toml::from_str(
        r#"
[accounts.relay.tiers]
opus = "claude-opus-5"
"#,
    )
    .unwrap();

    let stated = env_asking(
        &dir,
        a_first_provider_mapping(),
        a_translating_selection_beside_a_relay_account,
        config,
        Some("relay"),
    )
    .await
    .result
    .unwrap();
    assert_eq!(
        render::tier_mapping_line(&stated, "relay"),
        "tier models for `relay`: opus=claude-opus-5; the client's own id for sonnet, haiku, \
         fable"
    );

    let dir = tempfile::tempdir().unwrap();
    let bare = env_asking(
        &dir,
        a_first_provider_mapping(),
        a_translating_selection_beside_a_relay_account,
        proxenos::config::Config::default(),
        Some("relay"),
    )
    .await
    .result
    .unwrap();
    assert_eq!(
        render::tier_mapping_line(&bare, "relay"),
        "tier models for `relay`: the client's own ids, sent as they are"
    );
}

/// A name the store does not hold is refused by name.
///
/// The launch flag is checked against the store before anything starts
/// (§2.3), and this is the other end of that check: falling back to whoever is
/// selected would hand the caller an environment for an account they did not
/// ask for.
#[tokio::test]
async fn the_environment_for_an_unknown_account_is_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let refusal = env_asking(
        &dir,
        a_first_provider_mapping(),
        a_translating_selection_beside_a_relay_account,
        proxenos::config::Config::default(),
        Some("no-such-account"),
    )
    .await
    .error
    .expect("an account the store does not hold has no environment to answer with");

    assert!(
        refusal.message.contains("no-such-account"),
        "{}",
        refusal.message
    );
}

/// §3 — `models` for a named account lists that account's menu.
///
/// The list is what decides whether a plain `--model` id has a long-context
/// variant to be upgraded to, and only a relayed account has one at all
/// (§9.1). Answered for the selection while the session is served as somebody
/// else, a launch tagged onto an account on the second provider is measured
/// against the first provider's menu: no `[1m]` variant is found, and the
/// session runs on the standard window the flag was asked to leave behind.
#[tokio::test]
async fn the_model_list_for_a_named_account_is_that_accounts_menu() {
    let dir = tempfile::tempdir().unwrap();

    // Unasked, nothing moves: the selection translates, so the list is the
    // catalog's and carries no curated ids.
    let selection = models_asking(
        &dir,
        a_first_provider_mapping(),
        a_translating_selection_beside_a_relay_account,
        None,
    )
    .await
    .result
    .unwrap();
    assert_ne!(selection["curated"], json!(true));

    let dir = tempfile::tempdir().unwrap();
    let named = models_asking(
        &dir,
        a_first_provider_mapping(),
        a_translating_selection_beside_a_relay_account,
        Some("relay"),
    )
    .await
    .result
    .unwrap();

    assert_eq!(named["curated"], json!(true));
    assert_eq!(named["provider"], json!("anthropic"));

    let ids: Vec<&str> = named["models"]
        .as_array()
        .unwrap()
        .iter()
        .filter_map(|model| model["id"].as_str())
        .collect();
    assert!(
        ids.contains(&"claude-sonnet-5[1m]"),
        "the long-context variant is what a launch upgrades to: {ids:?}"
    );
}

/// A name the store does not hold is refused by name here too.
///
/// The launch checks the flag against the store before anything starts
/// (§2.3); answering about the selection instead would measure the session's
/// `--model` against a menu belonging to somebody else.
#[tokio::test]
async fn the_model_list_for_an_unknown_account_is_refused_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let refusal = models_asking(
        &dir,
        a_first_provider_mapping(),
        a_translating_selection_beside_a_relay_account,
        Some("no-such-account"),
    )
    .await
    .error
    .expect("an account the store does not hold has no menu to answer with");

    assert!(
        refusal.message.contains("no-such-account"),
        "{}",
        refusal.message
    );
}

/// §7.2 — a mapping split across both providers states no window either, and
/// keeps the flag.
///
/// The override is global to the client, and only one side of a split mapping
/// can be right. The window is omitted because a figure taken from the first
/// provider's catalog would govern the relayed tier too, where nothing checks
/// it — the translating path has the proxy's own window guard behind it and the
/// relay path has nothing. The flag is kept for the opposite reason: without it
/// the client appends `[1m]` to the ids it does not recognize and assumes four
/// times the context they have.
#[tokio::test]
async fn a_mixed_mapping_states_no_window_and_keeps_the_long_context_flag() {
    let dir = tempfile::tempdir().unwrap();
    let result = env_for(
        &dir,
        vec![
            ResolvedTier {
                effort: None,
                defaulted: false,
                missing: None,
                account: None,
                tier: "opus",
                model: "gpt-5.6-terra".to_owned(),
            },
            ResolvedTier {
                effort: None,
                defaulted: false,
                missing: None,
                account: None,
                tier: "sonnet",
                model: "gpt-5.6-terra".to_owned(),
            },
            ResolvedTier {
                effort: None,
                defaulted: false,
                missing: None,
                account: None,
                tier: "fable",
                model: "gpt-5.4-mini".to_owned(),
            },
            ResolvedTier {
                effort: None,
                defaulted: false,
                missing: None,
                account: Some("relay".to_owned()),
                tier: "haiku",
                model: "claude-haiku-5".to_owned(),
            },
        ],
        |store: &FileStore| {
            store
                .add(
                    &Credentials {
                        access_token: "serving".to_owned(),
                        refresh_token: "refresh".to_owned(),
                        id_token: None,
                        account_id: Some("acct_serving".to_owned()),
                        expires_at: Some(u64::MAX / 2),
                    },
                    None,
                )
                .unwrap();
            store
                .add_key("relay", "relay-key-value", Provider::Anthropic)
                .unwrap();
            store.select("acct_serving").unwrap();
        },
    )
    .await;

    let shell = render::env_shell(&result);
    let settings: Value = serde_json::from_str(&render::settings_json(&result)).unwrap();
    let injected: std::collections::BTreeMap<String, String> =
        render::variables(&result).into_iter().collect();

    for absent in [
        "CLAUDE_CODE_MAX_CONTEXT_TOKENS",
        "CLAUDE_CODE_AUTO_COMPACT_WINDOW",
    ] {
        assert!(!shell.contains(absent), "{absent} in {shell}");
        assert_eq!(settings["env"][absent], Value::Null, "{absent} in settings");
        assert!(!injected.contains_key(absent), "{absent} in exec's injects");
    }

    assert!(
        shell.contains("export CLAUDE_CODE_DISABLE_1M_CONTEXT=1"),
        "{shell}"
    );
    assert_eq!(
        settings["env"]["CLAUDE_CODE_DISABLE_1M_CONTEXT"],
        json!("1")
    );
    assert_eq!(
        injected
            .get("CLAUDE_CODE_DISABLE_1M_CONTEXT")
            .map(String::as_str),
        Some("1")
    );
    assert_eq!(
        injected
            .get("ANTHROPIC_DEFAULT_HAIKU_MODEL")
            .map(String::as_str),
        Some("claude-haiku-5")
    );
}

/// A switch is not refused over a pinned tier either.
///
/// The third door onto the same rule (§7.1). The catalog fetched for the
/// account being switched to is that account's menu, and a pinned tier names
/// another one — so measuring it here refuses a switch that is correct, and
/// leaves the daemon on an account the operator asked to leave.
#[tokio::test]
async fn a_switch_is_not_refused_over_a_pinned_tiers_model() {
    let mut config = proxenos::config::Config {
        cross_account_tiers: true,
        ..proxenos::config::Config::default()
    };
    config.tiers = proxenos::config::Tiers {
        opus: Some("gpt-5.6-terra".into()),
        sonnet: Some("gpt-5.6-terra".into()),
        haiku: Some("gpt-5.6-terra".into()),
        fable: Some("gpt-5.6-terra".into()),
    };
    config.accounts.insert(
        "acct_one".to_owned(),
        proxenos::config::AccountConfig {
            tiers: proxenos::config::Tiers {
                haiku: Some(proxenos::config::TierValue::Table(
                    proxenos::config::TierTable {
                        account: Some("acct_two".to_owned()),
                        model: "a-model-this-catalog-has-not".to_owned(),
                        effort: None,
                    },
                )),
                ..proxenos::config::Tiers::default()
            },
            effort: None,
        },
    );

    let harness = Harness::start().await.with_configuration(config).await;
    // The second account first, so it is the one a lone store selects and the
    // call below is a switch rather than a re-selection that moves nothing.
    harness
        .store
        .add(&grant("acct_two", "a-two"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();

    harness
        .call_with("accounts.select", json!({ "account": "acct_one" }))
        .await
        .expect("a pinned model is not the serving account's catalog to refuse");

    assert_eq!(
        harness
            .policy
            .get()
            .tiers()
            .iter()
            .find(|tier| tier.tier == "haiku")
            .and_then(|tier| tier.account.as_deref()),
        Some("acct_two"),
        "the pinned mapping should be the one in force"
    );
}

/// A snapshot with a percentage nothing else in these tests reports.
fn quota(used_percent: f64) -> proxenos::usage::Snapshot {
    // Relative to the clock the renderer reads, with the remainder pinned
    // mid-hour: a fixed epoch drifts through an exact day boundary once a
    // day, where `until` drops the hours and every verbatim row narrows.
    let resets_at = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .expect("clock")
        .as_secs()
        + 21 * 86_400
        + 12 * 3_600
        + 1_800;
    proxenos::usage::Snapshot {
        plan: Some("plus".to_owned()),
        limit_reached: false,
        windows: vec![proxenos::usage::Window {
            used_percent,
            window_minutes: Some(300),
            resets_at: Some(resets_at),
            ..proxenos::usage::Window::default()
        }],
        ..proxenos::usage::Snapshot::default()
    }
}

/// **Build 2.** The per-account figures join the answer rather than replacing
/// it: the serving account stays exactly where it has always been, and each
/// account is named with its own figure and how fresh that figure is.
#[tokio::test]
async fn usage_names_each_account_beside_the_serving_figure() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_spare", "a-spare"), Some("spare"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_main", "a-main"), Some("main"))
        .unwrap();
    harness.store.select("main").unwrap();

    // A turn served as the pinned account, and one as the serving account.
    harness
        .usage
        .record_for(Some("spare"), &quota(77.0), proxenos::usage::Source::Turn);
    harness
        .usage
        .record_for(None, &quota(11.0), proxenos::usage::Source::Turn);

    let usage = harness.call("usage").await.unwrap();

    // Unchanged where a reader already looks.
    assert_eq!(usage["known"], json!(true));
    assert_eq!(usage["plan"], json!("plus"));
    assert_eq!(usage["windows"][0]["used_percent"], json!(11.0));
    assert!(usage["models"].is_array());

    let accounts = usage["accounts"].as_array().expect("named figures");
    let by_name = |name: &str| {
        accounts
            .iter()
            .find(|entry| entry["account"] == json!(name))
            .unwrap_or_else(|| panic!("`{name}` should be reported: {usage}"))
            .clone()
    };

    let main = by_name("main");
    assert_eq!(main["known"], json!(true));
    assert_eq!(main["serving"], json!(true));
    assert_eq!(main["windows"][0]["used_percent"], json!(11.0));
    assert_eq!(main["source"], json!("turn"));
    assert!(
        main["measured_at"].as_u64().unwrap_or_default() > 0,
        "a figure states the moment it was taken: {main}"
    );

    let spare = by_name("spare");
    assert_eq!(spare["serving"], json!(false));
    assert_eq!(
        spare["windows"][0]["used_percent"],
        json!(77.0),
        "the pinned account's own figure is reported as its own: {spare}"
    );
}

/// **Build 3.** An account with no figure says it has none, and says why.
/// Never a zero, and never another account's.
#[tokio::test]
async fn an_account_with_no_figure_reports_unavailable() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_main", "a-main"), Some("main"))
        .unwrap();
    // A key holds no subscription entitlement, and the second provider's
    // quota endpoint is an open question — neither reports a plausible figure.
    harness
        .store
        .add_key("billing", "key-secret", Provider::Codex)
        .unwrap();
    harness
        .store
        .add_key("relay", "relay-secret", Provider::Anthropic)
        .unwrap();
    harness.store.select("main").unwrap();
    harness
        .usage
        .record_for(None, &quota(11.0), proxenos::usage::Source::Turn);

    let usage = harness.call("usage").await.unwrap();
    let accounts = usage["accounts"].as_array().expect("named figures");
    let by_name = |name: &str| {
        accounts
            .iter()
            .find(|entry| entry["account"] == json!(name))
            .unwrap_or_else(|| panic!("`{name}` should be reported: {usage}"))
            .clone()
    };

    for name in ["billing", "relay"] {
        let entry = by_name(name);
        assert_eq!(entry["known"], json!(false), "{entry}");
        assert!(
            entry.get("windows").is_none(),
            "a window nobody reported must not be rendered at all: {entry}"
        );
        assert!(
            entry["detail"].as_str().is_some_and(|why| !why.is_empty()),
            "an unavailable figure says why: {entry}"
        );
    }
    assert_eq!(by_name("main")["known"], json!(true));

    // "None has been relayed" is a claim about the world; what this daemon can
    // say is that none reached it. A turn relayed by `doctor --live` spends the
    // account for real and dies with that process, so the two genuinely differ.
    let relayed = by_name("relay")["detail"].as_str().unwrap().to_owned();
    assert!(relayed.contains("this daemon"), "{relayed}");

    // A key is the one credential kind whose spend is metered per token, so an
    // absence stated on its own reads as safety — the row that most deserves a
    // number is the only one whose silence sounds reassuring.
    let keyed = by_name("billing")["detail"].as_str().unwrap().to_owned();
    assert!(keyed.contains("metered per token"), "{keyed}");
}

/// Why a second-provider account has no figure yet points at the turn that
/// would supply one.
///
/// Its quota rides the response headers of every relayed turn, so "this
/// provider does not report a quota" is not what is going on — the reader is
/// one turn away from a figure, and telling them otherwise sends them looking
/// for a feature instead of making a turn.
#[tokio::test]
async fn a_second_provider_account_is_told_a_turn_supplies_its_figure() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("relay", "relay-secret", Provider::Anthropic)
        .unwrap();

    let usage = harness.call("usage").await.unwrap();
    let entry = usage["accounts"]
        .as_array()
        .expect("named figures")
        .iter()
        .find(|entry| entry["account"] == json!("relay"))
        .expect("`relay` should be reported")
        .clone();

    assert_eq!(entry["known"], json!(false), "{entry}");
    let detail = entry["detail"].as_str().unwrap_or_default();
    assert!(
        detail.contains("turn"),
        "the reason should point at a turn, not at a missing capability: {detail}"
    );
}

/// A key's row is the one that must not read as reassurance.
///
/// Every other absence on this list is a figure pending: make a turn, or wait
/// for a provider to answer. A key's is permanent, and it is permanent because
/// there is no ceiling — the row with no percentage is the row whose spend is
/// unbounded. Saying only that it holds no subscription quota renders the
/// account that bills for every token as the one with nothing to watch.
#[tokio::test]
async fn a_key_says_its_spend_is_unbounded_rather_than_that_it_has_no_quota() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("billing", "key-secret", Provider::Codex)
        .unwrap();

    let usage = harness.call("usage").await.unwrap();
    let detail = usage["accounts"][0]["detail"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

    assert!(
        detail.contains("metered per token"),
        "the row must say what a key is billed on: {detail}"
    );
    assert!(
        detail.contains("bounds its spend") || detail.contains("unbounded"),
        "the absence of a ceiling is the point, not the absence of a figure: {detail}"
    );
    assert!(
        detail.contains("no turn has been served as it yet"),
        "with nothing served, the quantity is stated as none rather than omitted: {detail}"
    );
    // Nothing upstream did not supply. No cost, no estimate, no price list.
    for invented in ["$", "approximately", "estimated", "roughly"] {
        assert!(
            !detail.contains(invented),
            "a key's row states no cost: {detail}"
        );
    }
}

/// And once turns have been served as it, the row states a quantity — tokens
/// upstream counted, never a cost. It is a floor under the account's real
/// spend, and says so rather than reading as the whole of it.
#[tokio::test]
async fn a_key_states_the_tokens_served_as_it() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("billing", "key-secret", Provider::Codex)
        .unwrap();
    harness.usage.record_spend(Some("billing"), 1_200, 340);

    let usage = harness.call("usage").await.unwrap();
    let detail = usage["accounts"][0]["detail"]
        .as_str()
        .unwrap_or_default()
        .to_owned();

    assert!(
        detail.contains("1540 tokens served as it"),
        "the quantity is upstream's counts, summed: {detail}"
    );
    assert!(
        detail.contains("elsewhere are not counted"),
        "a floor under the real spend has to say it is one: {detail}"
    );
    assert!(!detail.contains('$'), "still no cost: {detail}");
}

/// Where a key is the only account, the per-account block is not printed at
/// all (§8.3) — so the daemon-wide line is the only thing its operator reads,
/// and answering it with "none has been made yet" promises a figure that will
/// never arrive.
#[tokio::test]
async fn a_lone_key_is_not_told_a_turn_will_supply_its_figure() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("billing", "key-secret", Provider::Codex)
        .unwrap();
    harness.store.select("billing").unwrap();

    let usage = harness.call("usage").await.unwrap();
    let detail = usage["detail"].as_str().unwrap_or_default().to_owned();

    assert_eq!(usage["known"], json!(false), "{usage}");
    assert!(
        detail.contains("metered per token"),
        "the daemon-wide line answers for the account being asked about: {detail}"
    );
    assert!(
        !detail.contains("none has been made yet"),
        "no turn will ever supply this account a quota figure: {detail}"
    );
}

/// A figure asked for over the socket says it was asked for. Both are
/// legitimate and differently stale, so neither is reported as the other.
#[tokio::test]
async fn a_figure_asked_for_says_it_was_asked_for() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_main", "a-main"), Some("main"))
        .unwrap();
    harness
        .usage
        .record_for(None, &quota(11.0), proxenos::usage::Source::Fetch);

    let usage = harness.call("usage").await.unwrap();
    assert_eq!(usage["accounts"][0]["source"], json!("fetch"));
}

/// The CLI shows every account's figure, and never prints one account's
/// headroom under another's name.
#[tokio::test]
async fn the_rendered_usage_names_every_account() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_spare", "a-spare"), Some("spare"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_main", "a-main"), Some("main"))
        .unwrap();
    harness
        .usage
        .record_for(Some("spare"), &quota(77.0), proxenos::usage::Source::Turn);

    let rendered = render::usage(&harness.call("usage").await.unwrap());

    // No turn as the serving account has reached this daemon, and it says so
    // rather than borrowing the pinned account's figure.
    let row = |name: &str| {
        rendered
            .lines()
            .find(|line| line.contains(name))
            .unwrap_or_else(|| panic!("no row for {name} in:\n{rendered}"))
    };
    assert!(row("main").contains("no turn yet"), "{rendered}");
    assert!(row("spare").contains("77% of 5h"), "{rendered}");
    assert!(row("spare").contains("last turn"), "{rendered}");
    // And the long sentence is said once, under the table, rather than on
    // every row that has no figure.
    assert_eq!(
        rendered.matches("`usage --refresh`").count(),
        1,
        "{rendered}"
    );
}

/// What a person actually reads, verbatim, for the account that bills per
/// token — beside a subscription showing a percentage, which is the comparison
/// that made the old line read as safety.
#[tokio::test]
async fn the_rendered_usage_line_for_a_key_does_not_read_as_reassurance() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_main", "a-main"), Some("main"))
        .unwrap();
    harness
        .store
        .add_key("billing", "key-secret", Provider::Codex)
        .unwrap();
    harness.store.select("main").unwrap();
    harness
        .usage
        .record_for(None, &quota(93.0), proxenos::usage::Source::Turn);
    harness.usage.record_spend(Some("billing"), 1_200, 340);

    let rendered = render::usage(&harness.call("usage").await.unwrap());
    let line = rendered
        .lines()
        .find(|line| line.contains("billing"))
        .unwrap_or_default();

    assert_eq!(
        line,
        "  billing  codex     1540 tok   -           -          per token"
    );
    // The count is not a ceiling, and the note under the table is where that
    // is said — once, rather than in every metered row.
    assert!(
        rendered.contains("a metered row has no ceiling to report"),
        "{rendered}"
    );
    // And the subscription beside it still shows the percentage it always did.
    assert!(rendered.contains("93% of 5h"), "{rendered}");
}

/// **Build 4, at the socket.** A select changes which account the answer is
/// about and invalidates nothing: each figure still describes the account it
/// was taken from, so switching back reports it again rather than a blank.
#[tokio::test]
async fn selecting_another_account_keeps_every_accounts_figure() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_spare", "a-spare"), Some("spare"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_main", "a-main"), Some("main"))
        .unwrap();
    harness.store.select("main").unwrap();
    harness
        .usage
        .record_for(Some("spare"), &quota(77.0), proxenos::usage::Source::Turn);
    harness
        .usage
        .record_for(None, &quota(11.0), proxenos::usage::Source::Turn);

    harness
        .call_with("accounts.select", json!({ "account": "spare" }))
        .await
        .unwrap();

    let usage = harness.call("usage").await.unwrap();
    assert_eq!(
        usage["windows"][0]["used_percent"],
        json!(77.0),
        "the answer should now be about the account that serves turns: {usage}"
    );
    let main = usage["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["account"] == json!("main"))
        .expect("the account that stopped serving is still an account")
        .clone();
    assert_eq!(
        main["windows"][0]["used_percent"],
        json!(11.0),
        "a figure that describes `main` still describes it after a select: {main}"
    );
}

/// **Build 4, the other half.** Removing an account drops its figure, serving
/// or idle: the entitlement belongs to a subscription this daemon can no longer
/// spend.
#[tokio::test]
async fn removing_an_account_drops_that_accounts_figure() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_spare", "a-spare"), Some("spare"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_main", "a-main"), Some("main"))
        .unwrap();
    harness.store.select("main").unwrap();
    harness
        .usage
        .record_for(Some("spare"), &quota(77.0), proxenos::usage::Source::Turn);
    harness
        .usage
        .record_for(None, &quota(11.0), proxenos::usage::Source::Turn);

    harness
        .call_with("accounts.remove", json!({ "account": "spare" }))
        .await
        .unwrap();

    // Asserted on the store the ingress writes into, not only on what the
    // answer lists: an account that is gone would drop off the list either way.
    assert!(
        harness.usage.latest_for("spare").is_none(),
        "the forgotten account's figure outlived the account"
    );
    assert!(
        harness.usage.latest_for("main").is_some(),
        "the serving account's figure went with someone else's removal"
    );
}

/// The read of the tier mapping is named like every other read on this socket.
/// `status`, `models`, `accounts`, `usage`, and `env` are all bare nouns, and a
/// lone `.get` among them is a name a caller has to remember separately.
#[tokio::test]
async fn the_tier_mapping_is_read_under_a_bare_noun() {
    let harness = Harness::start().await;

    let mapping = harness.call("tiers").await.expect("tiers answers");
    assert!(mapping["tiers"].is_object(), "answered {mapping}");

    let gone = harness
        .call("tiers.get")
        .await
        .expect_err("no longer a method");
    assert!(
        gone.message.contains("unknown method"),
        "answered {}",
        gone.message
    );
}

/// A serving account on the second provider makes the tier mapping inert
/// (`proxy-behavior.md` §9.1), and the render says so.
///
/// The four tier rows printed with no qualifier read as "your turns go to
/// these models". For a relay-serving account they do not: every id relays
/// verbatim, and the mapping decides nothing. A pinned tier is the exception
/// and stays live, because a pin names its own account.
#[test]
fn the_rendered_status_says_ids_relay_when_the_serving_account_relays() {
    let rendered = render::status(&json!({
        "base_url": "http://127.0.0.1:8787",
        "auth": { "connected": true, "account": "sub", "kind": "key", "provider": "anthropic" },
        "tiers": {
            "opus": "claude-opus-5",
            "haiku": { "model": "gpt-5.6-luna", "account": "work" },
        },
    }));

    assert!(
        rendered.contains("relay"),
        "the relay behavior must be stated: {rendered}"
    );
    assert!(
        rendered.contains("claude-opus-5") && rendered.contains("inert"),
        "an unpinned row must be marked inert: {rendered}"
    );
    let pinned = rendered
        .lines()
        .find(|line| line.starts_with("haiku"))
        .unwrap_or_else(|| panic!("no haiku row: {rendered}"));
    assert!(
        pinned.contains("gpt-5.6-luna") && pinned.contains("as work"),
        "a pinned row stays live and keeps its pin: {rendered}"
    );
    assert!(
        !pinned.contains("inert"),
        "a pinned row must not be marked inert: {rendered}"
    );
}

/// The same render for an account on the first provider says nothing about
/// relaying, and leaves every row unqualified.
#[test]
fn the_rendered_status_is_quiet_about_relaying_for_a_translating_account() {
    let rendered = render::status(&json!({
        "base_url": "http://127.0.0.1:8787",
        "auth": { "connected": true, "account": "work", "provider": "codex" },
        "tiers": { "opus": "gpt-5.6-terra" },
    }));

    assert!(!rendered.contains("inert"), "{rendered}");
    assert!(!rendered.to_lowercase().contains("relay"), "{rendered}");
}

/// §3 — the socket belongs to the home it serves.
///
/// The derivation used to be `$TMPDIR/proxenos.sock` regardless of
/// `PROXENOS_HOME`, so a CLI isolated into a temporary home still reached the
/// real daemon whenever the two shared a `TMPDIR` — and every login path ends
/// in `accounts.select` over that socket. An isolated login could therefore
/// switch the account the operator's own daemon serves.
#[test]
fn the_socket_lives_inside_proxenos_home_when_one_is_set() {
    let dir = tempfile::tempdir().unwrap();

    // SAFETY-adjacent: the variable is scoped to this process, and the test is
    // the only reader.
    unsafe { std::env::set_var("PROXENOS_HOME", dir.path()) };
    let path = control::default_path();
    unsafe { std::env::remove_var("PROXENOS_HOME") };

    assert_eq!(path, dir.path().join("proxenos.sock"));
}

/// The other half of the same rule: with no home named, nothing moves. An
/// operator's running daemon is addressed by the path it already bound.
#[test]
fn without_proxenos_home_the_socket_stays_in_the_temporary_directory() {
    unsafe { std::env::remove_var("PROXENOS_HOME") };
    let path = control::default_path();

    assert_eq!(path, std::env::temp_dir().join("proxenos.sock"));
}

/// A unix socket address is capped at `sun_path` bytes, and a derived path
/// over that cap fails in the least legible way available: the bind fails while
/// the HTTP port comes up fine, so the daemon looks healthy and every CLI verb
/// gets connection refused. Both ends say the path and the cap instead.
#[tokio::test]
async fn an_over_long_socket_path_is_refused_at_bind_and_at_dial_naming_the_cap() {
    let dir = tempfile::tempdir().unwrap();
    let mut home = dir.path().to_path_buf();
    while home.as_os_str().len() <= control::PATH_LIMIT {
        home.push("a-directory-with-a-long-name");
    }
    let path = home.join("proxenos.sock");

    let dial = control::call(&path, "status", None)
        .await
        .expect_err("an unaddressable path cannot be dialed");
    assert!(
        dial.message.contains(&path.display().to_string())
            && dial.message.contains(&control::PATH_LIMIT.to_string()),
        "{}",
        dial.message
    );

    let state = probe_state(dir.path());
    let bind = control::serve(&path, state)
        .await
        .expect_err("an unaddressable path cannot be bound");
    assert!(
        bind.message.contains(&path.display().to_string())
            && bind.message.contains(&control::PATH_LIMIT.to_string()),
        "{}",
        bind.message
    );
}

/// `status` reports the supervision the daemon settled at startup, not a
/// reading of its own.
///
/// The field used to be re-derived on every call from this process's
/// environment, which is the only thing available to a status handler and is
/// not an answer on Linux at all. It is carried now, so what the socket
/// reports is what the daemon established when it started — and a test can
/// state all three answers without a supervisor anywhere near it.
#[tokio::test]
async fn status_reports_the_supervision_recorded_at_startup() {
    for recorded in [Some(true), Some(false), None] {
        let dir = tempfile::tempdir().unwrap();
        let state = ControlState {
            supervised: recorded,
            ..probe_state(dir.path())
        };
        let status = proxenos::control::handler::dispatch(&state, "status", None)
            .await
            .expect("status answers");
        assert_eq!(status["supervised"], json!(recorded), "{status}");
    }
}

/// The smallest state `serve` will accept. It answers nothing here — the bind
/// is refused before the listener exists.
fn probe_state(dir: &std::path::Path) -> ControlState {
    ControlState {
        supervised: None,
        port: 8787,
        policy: Arc::new(proxenos::policy::Policy::new(
            proxenos::policy::Snapshot::new(
                tiers(),
                None,
                proxenos::config::CrossAccountTiers::Refused,
            ),
        )),
        catalog: Arc::new(CatalogSource::fixed(
            Catalog::parse(
                r#"{"data":[{"id":"gpt-5.6-terra","context_window":272000}]}"#,
                95.0,
            )
            .unwrap(),
        )),
        credentials: Arc::new(FileStore::new(dir.join("credentials.json")))
            as Arc<dyn AccountStore>,
        capture: Arc::new(proxenos::recorder::Switches::default()),
        usage: Arc::new(proxenos::usage::UsageStore::default()),
        refusals: std::sync::Arc::new(proxenos::auth::refusals::Refusals::default()),
        config: Arc::new(proxenos::config::Config::default()),
        shutdown: Arc::new(proxenos::daemon::Shutdown::default()),
        tokens: None,
        usage_endpoint: String::new(),
        anthropic_usage_endpoint: String::new(),
        anthropic_profile_endpoint: String::new(),
        sessions: Arc::new(proxenos::session::SessionStore::new()),
        config_path: Some(dir.join("config.toml")),
    }
}

/// Two providers in one store make an unnamed provider a guess. Every row
/// names its own, whatever the credential kind, and still shows the address or
/// the kind that tells two rows apart.
#[tokio::test]
async fn every_rendered_account_row_names_its_provider() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), None)
        .unwrap();
    harness
        .store
        .add_key("billing", "key-secret", Provider::Codex)
        .unwrap();
    harness
        .store
        .add_key("personal", "oat-secret", Provider::Anthropic)
        .unwrap();

    let rendered = render::accounts(&harness.call("accounts").await.unwrap());

    let row = |name: &str| {
        rendered
            .lines()
            .find(|line| line.contains(name))
            .unwrap_or_else(|| panic!("no row for {name}: {rendered}"))
            .to_owned()
    };

    // The provider, on every row — the oauth grant included.
    let oauth = row("acct_one");
    assert!(oauth.contains("codex"), "{rendered}");
    assert!(oauth.contains("acct_one@example.test"), "{rendered}");

    let key_codex = row("billing");
    assert!(key_codex.contains("codex"), "{rendered}");
    assert!(key_codex.contains("key"), "{rendered}");

    let key_anthropic = row("personal");
    assert!(key_anthropic.contains("anthropic"), "{rendered}");
    assert!(key_anthropic.contains("key"), "{rendered}");
}

/// The auth line names the provider for an oauth account, not only for a key.
///
/// The provider used to be printed only where it was not the one this proxy
/// started with, so a grant on the default provider rendered as an address and
/// nothing else. With two providers in the store that row is the one an
/// operator has to guess about — the same rule the accounts listing already
/// carries.
#[test]
fn the_rendered_status_names_the_provider_for_an_oauth_account() {
    let rendered = render::status(&json!({
        "base_url": "http://127.0.0.1:8787",
        "auth": {
            "connected": true,
            "email": "someone@example.com",
            "provider": "codex",
        },
    }));

    assert!(
        rendered.contains("connected (someone@example.com, codex)"),
        "the oauth account's provider must be named: {rendered}"
    );
}

/// Operator-facing rows name a provider by its stored id, never by an ordinal.
///
/// "the second provider" is the spec's internal vocabulary for a role. It says
/// nothing to a person reading `status`, who has `codex` and `anthropic` in
/// front of them in every accounts listing.
#[test]
fn the_rendered_status_names_the_relay_provider_rather_than_its_ordinal() {
    let rendered = render::status(&json!({
        "base_url": "http://127.0.0.1:8787",
        "auth": { "connected": true, "account": "sub", "kind": "key", "provider": "anthropic" },
        "tiers": { "opus": "claude-opus-5" },
        "catalog_curated": true,
    }));

    assert!(
        rendered.contains("relay verbatim to anthropic"),
        "the routing line must name the provider: {rendered}"
    );
    assert!(
        rendered.contains("built-in list for anthropic"),
        "the catalog line must name the provider: {rendered}"
    );
    assert!(
        !rendered.contains("second provider"),
        "no ordinal phrasing survives: {rendered}"
    );
}

/// The curated `models` note names the provider whose list it is.
#[test]
fn the_rendered_models_note_names_the_provider_whose_list_is_curated() {
    let rendered = render::models(
        &json!({
            "models": [],
            "authoritative": false,
            "curated": true,
            "provider": "anthropic",
        }),
        None,
    );

    assert!(
        rendered.contains("anthropic's list is built in"),
        "the curated note must name the provider: {rendered}"
    );
    assert!(!rendered.contains("second provider"), "{rendered}");
}

/// A per-account usage reason names the provider it is talking about.
///
/// "this provider" leaves the reader to work out which of the two accounts in
/// the block it refers to; the row is the only place the answer would be.
#[tokio::test]
async fn a_usage_reason_names_the_provider_it_describes() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_main", "a-main"), Some("main"))
        .unwrap();
    harness
        .store
        // A setup token, so the row is the one whose figure is genuinely one
        // turn away (§8.2). What is asserted is which provider the sentence
        // names, and an unclassified key answers a different question.
        .add_key("relay", "sk-ant-oat01-relay", Provider::Anthropic)
        .unwrap();
    harness.store.select("main").unwrap();

    let usage = harness.call("usage").await.unwrap();
    let relay = usage["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["account"] == json!("relay"))
        .unwrap()
        .clone();
    let detail = relay["detail"].as_str().unwrap();

    assert!(
        detail.starts_with("anthropic states quota"),
        "the reason must name the provider: {detail}"
    );
    assert!(!detail.contains("this provider"), "{detail}");

    let main = usage["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["account"] == json!("main"))
        .unwrap()
        .clone();
    assert!(
        main["detail"]
            .as_str()
            .unwrap()
            .starts_with("codex reports quota"),
        "{main}"
    );
}

/// An absent figure is a statement about this daemon's record, not about the
/// account.
///
/// A turn relayed by a CLI process reads the same quota headers the ingress
/// path does, and that process exits with them. "None has been relayed as this
/// account" is then false of the account while being true of the store, and
/// the reader has no way to tell which one the sentence meant. Every reason
/// for an absent figure says whose knowledge it is describing.
#[tokio::test]
async fn an_absent_figure_describes_the_store_not_the_account() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_main", "a-main"), Some("main"))
        .unwrap();
    harness
        .store
        .add_key("relay", "relay-secret", Provider::Anthropic)
        .unwrap();

    let usage = harness.call("usage").await.unwrap();
    let accounts = usage["accounts"].as_array().expect("named figures");

    for name in ["main", "relay"] {
        let entry = accounts
            .iter()
            .find(|entry| entry["account"] == json!(name))
            .unwrap_or_else(|| panic!("`{name}` should be reported: {usage}"))
            .clone();
        let detail = entry["detail"].as_str().unwrap_or_default().to_owned();
        assert!(
            detail.contains("this daemon"),
            "the reason should name whose record it describes: {detail}"
        );
        assert!(
            !detail.contains("has been relayed as this account")
                && !detail.contains("has been made as this account"),
            "the reason must not claim the account itself has spent nothing: {detail}"
        );
    }

    // The rendered block is what the operator reads, and it is the sentence
    // that has to be true.
    let rendered = render::usage(&usage);
    eprintln!("{rendered}");
    assert!(
        !rendered.contains("none has been relayed as this account"),
        "{rendered}"
    );
}

/// The daemon-wide line makes the same claim under the same limit.
///
/// It is the block a single-account daemon prints, so if it overclaims the
/// per-account fix (`proxy-behavior.md` §6.1) reaches nobody.
#[tokio::test]
async fn the_daemon_wide_absence_describes_the_store_too() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_main", "a-main"), Some("main"))
        .unwrap();

    let usage = harness.call("usage").await.unwrap();
    let detail = usage["detail"].as_str().unwrap_or_default().to_owned();

    assert_eq!(usage["known"], json!(false), "{usage}");
    assert!(
        detail.contains("this daemon"),
        "the reason should name whose record it describes: {detail}"
    );
    assert!(
        !detail.contains("none has been made yet"),
        "the reason must not claim nothing has been spent anywhere: {detail}"
    );
}

/// §3 — a switch says how far it moved.
///
/// A switch between two accounts on one provider changes whose quota is spent.
/// A switch across providers changes which backend answers, which path the turn
/// takes, and which subscription is drawn down. The same six words cannot stand
/// for both, so the answer carries the provider on each side of the move and the
/// rendered line says which of the two just happened.
#[tokio::test]
async fn a_switch_says_whether_it_crossed_providers() {
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_one", "a-one"), Some("main"))
        .unwrap();
    harness
        .store
        .add(&grant("acct_two", "a-two"), Some("spare"))
        .unwrap();
    harness
        .store
        .add_key("relay", "relay-secret", Provider::Anthropic)
        .unwrap();
    harness.store.select("main").unwrap();

    let same = harness
        .call_with("accounts.select", json!({ "account": "spare" }))
        .await
        .unwrap();
    assert_eq!(same["provider"], json!("codex"));
    assert_eq!(same["previous_provider"], json!("codex"));
    assert_eq!(
        render::selected_account(&same),
        "serving turns as spare on codex\nstill on codex, so the same backend answers and \
         another account's quota is spent"
    );

    let crossed = harness
        .call_with("accounts.select", json!({ "account": "relay" }))
        .await
        .unwrap();
    assert_eq!(crossed["provider"], json!("anthropic"));
    assert_eq!(crossed["previous_provider"], json!("codex"));
    assert_eq!(
        render::selected_account(&crossed),
        "serving turns as relay on anthropic\ncodex to anthropic, so a different backend on a \
         different subscription answers every turn"
    );
}

/// The first account stored had nothing serving before it, and a line claiming
/// a provider changed would be inventing the half it cannot know.
#[test]
fn a_first_selection_names_the_provider_without_claiming_a_move() {
    assert_eq!(
        render::selected_account(&json!({ "selected": "main", "provider": "codex" })),
        "serving turns as main on codex"
    );
    assert_eq!(
        render::selected_account(&json!({ "selected": "main" })),
        "serving turns as main"
    );
    assert_eq!(render::selected_account(&json!({})), "no account selected");
}

/// §8.2 — a subscription setup token and an API key are both filed as `key` on
/// anthropic, and they are metered in opposite ways. One line cannot be true of
/// both: for the setup token a figure genuinely arrives on the next relayed
/// turn, and for the API key none ever will, because it is metered per token
/// with no ceiling at all.
#[tokio::test]
async fn an_anthropic_key_says_which_of_the_two_it_is() {
    let harness = Harness::start().await;
    harness
        .store
        .add_key("subscription", "sk-ant-oat01-value", Provider::Anthropic)
        .unwrap();
    harness
        .store
        .add_key("metered", "sk-ant-api03-value", Provider::Anthropic)
        .unwrap();

    let usage = harness.call("usage").await.unwrap();
    let detail = |name: &str| {
        usage["accounts"]
            .as_array()
            .unwrap()
            .iter()
            .find(|entry| entry["account"] == json!(name))
            .unwrap_or_else(|| panic!("`{name}` should be reported: {usage}"))["detail"]
            .as_str()
            .unwrap()
            .to_owned()
    };

    assert_eq!(
        detail("subscription"),
        "anthropic states quota on every turn; this daemon has recorded no relayed \
         turn as this account yet"
    );
    assert_eq!(
        detail("metered"),
        "an anthropic API key has no quota ceiling; it is metered per token, so nothing \
         here bounds its spend (no turn has been served as it yet)"
    );
}

/// An account stored before the flavour was recorded, and a key whose shape
/// matches neither, are the same case: this daemon does not know which of the
/// two it holds. The line says that and claims nothing further — not that a
/// figure is pending, and not that none will ever come.
#[tokio::test]
async fn an_unclassified_anthropic_key_claims_neither_meter() {
    let harness = Harness::start().await;
    // What a file written before the field existed holds: a key, a provider,
    // and no flavour. Nothing re-reads the secret to classify it after the
    // fact, so this is exactly the legacy row.
    std::fs::write(
        &harness.credentials_path,
        r#"{"selected":"legacy","accounts":[{"name":"legacy","provider":"anthropic","kind":"key","api_key":"stored-before-the-field"}]}"#,
    )
    .unwrap();

    let usage = harness.call("usage").await.unwrap();
    let detail = usage["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|entry| entry["account"] == json!("legacy"))
        .unwrap_or_else(|| panic!("`legacy` should be reported: {usage}"))["detail"]
        .as_str()
        .unwrap()
        .to_owned();

    assert_eq!(
        detail,
        "this daemon has not recorded which kind of anthropic key this account holds, \
         so it cannot say whether a quota figure will ever arrive for it \
         (no turn has been served as it yet)"
    );
}

/// A loopback quota endpoint that answers per account, so one account's answer
/// can be asserted not to be another's. Nothing here reaches the network.
struct QuotaEndpoint {
    url: String,
}

impl QuotaEndpoint {
    /// `answers` maps the `chatgpt-account-id` header to a body; an account
    /// with no entry is answered with a server error, which is how a per-row
    /// failure is produced without a network to fail against.
    async fn start(answers: Vec<(&'static str, &'static str)>) -> Self {
        use axum::routing::get;
        let answers: std::collections::HashMap<&str, &str> = answers.into_iter().collect();
        let app = axum::Router::new().route(
            "/quota",
            get(move |headers: axum::http::HeaderMap| {
                let answers = answers.clone();
                async move {
                    let account = headers
                        .get("chatgpt-account-id")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    match answers.get(account.as_str()) {
                        Some(body) => (axum::http::StatusCode::OK, (*body).to_owned()),
                        None => (
                            axum::http::StatusCode::INTERNAL_SERVER_ERROR,
                            String::from("{}"),
                        ),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            url: format!("http://{addr}/quota"),
        }
    }
}

/// The shape the quota endpoint answers with (`usage::Snapshot::parse_rest`).
fn quota_body(used: f64) -> String {
    format!(
        r#"{{"plan_type":"plus","rate_limit":{{"primary_window":{{"used_percent":{used},"limit_window_seconds":18000,"reset_at":1900000000}}}}}}"#
    )
}

/// `proxy-behavior.md` §8.3 — a figure can be asked for per account, so an
/// account that is held and has never served gets one too.
///
/// The account kept as a spare is the one whose headroom decides whether to
/// switch to it, and becoming the serving account to find out is the question
/// answering itself. Asking must move nothing: the serving account is asserted
/// identical either side of the ask.
#[tokio::test]
async fn a_stored_account_that_never_served_can_be_asked_for_a_figure() {
    let endpoint = QuotaEndpoint::start(vec![
        ("acct_serving", Box::leak(quota_body(11.0).into_boxed_str())),
        ("acct_spare", Box::leak(quota_body(72.0).into_boxed_str())),
    ])
    .await;
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_serving", "a-serving"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_spare", "a-spare"), None)
        .unwrap();
    harness.store.select("acct_serving").unwrap();
    let harness = harness.with_quota_endpoint(&endpoint.url).await;

    let serving_before = harness.call("usage").await.unwrap()["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["serving"] == json!(true))
        .unwrap()["account"]
        .clone();
    assert_eq!(serving_before, json!("acct_serving"));

    harness.call("usage.refresh").await.unwrap();

    let answer = harness.call("usage").await.unwrap();
    let rows = answer["accounts"].as_array().unwrap();
    let row = |name: &str| {
        rows.iter()
            .find(|row| row["account"] == json!(name))
            .unwrap_or_else(|| panic!("no row for {name}: {answer}"))
            .clone()
    };

    let spare = row("acct_spare");
    assert_eq!(spare["known"], json!(true), "{answer}");
    assert_eq!(spare["serving"], json!(false), "{answer}");
    assert_eq!(spare["windows"][0]["used_percent"], json!(72.0), "{answer}");
    // §8.3 — asked for, not volunteered by a turn. The two are differently
    // stale and the meter has to say which one this is.
    assert_eq!(spare["source"], json!("fetch"), "{answer}");

    let serving = row("acct_serving");
    assert_eq!(
        serving["windows"][0]["used_percent"],
        json!(11.0),
        "{answer}"
    );

    // Task 20's rule: authorization by name neither reads nor writes the
    // selection.
    let serving_after = rows
        .iter()
        .find(|row| row["serving"] == json!(true))
        .unwrap()["account"]
        .clone();
    assert_eq!(serving_after, serving_before, "{answer}");
    assert_eq!(
        harness.store.load().unwrap().unwrap().access_token,
        "a-serving",
        "asking for a figure moved which account serves turns"
    );
}

/// One account's failure is that account's, and says so on its own row.
///
/// A sweep that abandoned itself on the first refusal would leave every later
/// account blank, and blank reads as "no quota left to show" rather than "not
/// asked". Each row carries what happened to it.
#[tokio::test]
async fn one_accounts_failure_leaves_every_other_rows_figure_alone() {
    // `acct_broken` has no answer configured, so the stand-in refuses it.
    let endpoint = QuotaEndpoint::start(vec![(
        "acct_good",
        Box::leak(quota_body(43.0).into_boxed_str()),
    )])
    .await;
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_broken", "a-broken"), None)
        .unwrap();
    harness
        .store
        .add(&grant("acct_good", "a-good"), None)
        .unwrap();
    harness.store.select("acct_good").unwrap();
    let harness = harness.with_quota_endpoint(&endpoint.url).await;

    let refreshed = harness.call("usage.refresh").await.unwrap();
    let asked = refreshed["accounts"].as_array().unwrap();
    let broken = asked
        .iter()
        .find(|row| row["account"] == json!("acct_broken"))
        .unwrap();
    assert_eq!(broken["known"], json!(false), "{refreshed}");
    assert!(
        broken["detail"].as_str().unwrap().contains("500"),
        "the row does not say what happened to it: {refreshed}"
    );

    let answer = harness.call("usage").await.unwrap();
    let rows = answer["accounts"].as_array().unwrap();
    let good = rows
        .iter()
        .find(|row| row["account"] == json!("acct_good"))
        .unwrap();
    assert_eq!(good["known"], json!(true), "{answer}");
    assert_eq!(good["windows"][0]["used_percent"], json!(43.0), "{answer}");

    let broken = rows
        .iter()
        .find(|row| row["account"] == json!("acct_broken"))
        .unwrap();
    assert_eq!(broken["known"], json!(false), "{answer}");
}

/// A row that cannot have a figure keeps the sentence it has rather than
/// gaining a failed request.
///
/// A key holds no subscription entitlement, and asking for one spends a
/// request to be told so in words that name neither half.
#[tokio::test]
async fn an_account_that_cannot_have_a_figure_is_not_asked_for_one() {
    let endpoint = QuotaEndpoint::start(vec![(
        "acct_grant",
        Box::leak(quota_body(5.0).into_boxed_str()),
    )])
    .await;
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_grant", "a-grant"), None)
        .unwrap();
    harness
        .store
        .add_key("keyed", "sk-test", Provider::Codex)
        .unwrap();
    harness.store.select("acct_grant").unwrap();
    let harness = harness.with_quota_endpoint(&endpoint.url).await;

    let refreshed = harness.call("usage.refresh").await.unwrap();
    let keyed = refreshed["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == json!("keyed"))
        .unwrap();
    assert_eq!(keyed["known"], json!(false), "{refreshed}");
    assert!(
        keyed["detail"]
            .as_str()
            .unwrap()
            .contains("no quota ceiling"),
        "the key row lost the sentence it already had: {refreshed}"
    );
}

/// Asking for a figure does not refresh a grant the operator did not select.
///
/// A refresh rotates a token family, and a second holder of the same grant is
/// left holding a token the rotation retired — by a sweep it never asked for.
/// So an expired spare says what is wrong with it rather than being renewed in
/// the background.
#[tokio::test]
async fn asking_does_not_refresh_the_grant_of_an_account_that_was_not_selected() {
    let endpoint = QuotaEndpoint::start(vec![(
        "acct_serving",
        Box::leak(quota_body(9.0).into_boxed_str()),
    )])
    .await;
    let harness = Harness::start().await;
    harness
        .store
        .add(
            &Credentials {
                expires_at: Some(1),
                ..grant("acct_expired", "a-expired")
            },
            None,
        )
        .unwrap();
    harness
        .store
        .add(&grant("acct_serving", "a-serving"), None)
        .unwrap();
    harness.store.select("acct_serving").unwrap();
    let harness = harness.with_quota_endpoint(&endpoint.url).await;

    let refreshed = harness.call("usage.refresh").await.unwrap();
    let expired = refreshed["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .find(|row| row["account"] == json!("acct_expired"))
        .unwrap();
    assert_eq!(expired["known"], json!(false), "{refreshed}");
    assert!(
        expired["detail"].as_str().unwrap().contains("expired"),
        "{refreshed}"
    );

    assert_eq!(
        harness
            .store
            .credential_for("acct_expired")
            .unwrap()
            .grant()
            .unwrap()
            .access_token,
        "a-expired",
        "asking for a figure rotated a token family nobody selected"
    );
    // And the account that was selected still is.
    assert_eq!(
        harness.store.load().unwrap().unwrap().access_token,
        "a-serving"
    );
}

// --- config.reload --------------------------------------------------------
//
// `[profiles]`, the tier mapping and the effort ceiling were read once at
// startup, so an operator who declared a profile had an account that did not
// appear until the daemon stopped. These drive the handler directly rather
// than through the harness above, because the store that has profiles to swap
// is the one built from a configuration file.

/// A daemon over the declared profiles of `config`, writing to `dir`.
///
/// Its own builder rather than a variant of the harness: the harness serves a
/// key store, which has no `[profiles]` to re-read, and a reload with nothing
/// to swap would assert nothing.
fn reloadable(dir: &std::path::Path, config: proxenos::config::Config) -> ControlState {
    let store: Arc<dyn AccountStore> =
        Arc::new(proxenos::auth::accounts::Accounts::from_config(&config, dir).expect("builds"));
    let policy = Arc::new(proxenos::policy::Policy::new(
        proxenos::policy::Snapshot::new(
            tiers(),
            None,
            proxenos::config::CrossAccountTiers::Refused,
        ),
    ));
    ControlState {
        supervised: None,
        port: 8787,
        policy,
        catalog: Arc::new(CatalogSource::fixed(
            Catalog::parse(
                r#"{"data":[{"id":"gpt-5.6-terra","context_window":272000},
                            {"id":"gpt-5.4-mini","context_window":200000}]}"#,
                95.0,
            )
            .unwrap(),
        )),
        credentials: store,
        capture: Arc::new(proxenos::recorder::Switches::default()),
        usage: Arc::new(proxenos::usage::UsageStore::default()),
        refusals: Arc::new(proxenos::auth::refusals::Refusals::default()),
        config: Arc::new(config),
        shutdown: Arc::new(proxenos::daemon::Shutdown::default()),
        tokens: None,
        usage_endpoint: String::new(),
        anthropic_usage_endpoint: String::new(),
        anthropic_profile_endpoint: String::new(),
        sessions: Arc::new(proxenos::session::SessionStore::new()),
        config_path: Some(dir.join("config.toml")),
    }
}

/// A configuration declaring one profile per name, and a mapping this
/// harness's catalog can serve.
fn config_declaring(profiles: &[(&str, &str)]) -> String {
    let mut document = String::from(
        "[tiers]\nopus = \"gpt-5.6-terra\"\nsonnet = \"gpt-5.6-terra\"\n\
         haiku = \"gpt-5.6-terra\"\nfable = \"gpt-5.6-terra\"\n",
    );
    for (name, path) in profiles {
        document.push_str(&format!(
            "\n[profiles.{name}]\nprovider = \"codex\"\npath = \"{path}\"\n"
        ));
    }
    document
}

/// A profile declared while the daemon is running is served without a
/// restart. `[profiles]` was read once at startup, so a login that wrote an
/// entry left the operator with an account that did not appear until something
/// stopped the daemon.
#[tokio::test]
async fn reloading_declares_a_profile_without_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut started_with = proxenos::config::Config::default();
    started_with.profiles.insert(
        "work".to_owned(),
        proxenos::config::ProfileConfig {
            provider: Provider::Codex,
            path: Some(std::path::PathBuf::from("/profiles/work")),
        },
    );
    let state = reloadable(dir.path(), started_with);

    let before = proxenos::control::handler::dispatch(&state, "accounts", None)
        .await
        .unwrap();
    assert_eq!(before["accounts"].as_array().unwrap().len(), 1, "{before}");

    std::fs::write(
        dir.path().join("config.toml"),
        config_declaring(&[("work", "/profiles/work"), ("spare", "/profiles/spare")]),
    )
    .unwrap();

    let answer = proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .unwrap();
    assert!(
        answer["reloaded"]
            .as_array()
            .unwrap()
            .contains(&json!("profiles")),
        "{answer}"
    );

    let after = proxenos::control::handler::dispatch(&state, "accounts", None)
        .await
        .unwrap();
    let names: Vec<&str> = after["accounts"]
        .as_array()
        .unwrap()
        .iter()
        .map(|account| account["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["spare", "work"], "{after}");
}

/// A reload that takes away the serving profile says so. The selection names
/// an account that is no longer there, so nothing serves the next turn — and a
/// reload that reported only "profiles" would leave that to be found out from
/// a refused turn.
#[tokio::test]
async fn reloading_away_the_serving_profile_says_nothing_serves() {
    let dir = tempfile::tempdir().unwrap();
    let mut started_with = proxenos::config::Config::default();
    for name in ["work", "spare"] {
        started_with.profiles.insert(
            name.to_owned(),
            proxenos::config::ProfileConfig {
                provider: Provider::Codex,
                path: Some(std::path::PathBuf::from(format!("/profiles/{name}"))),
            },
        );
    }
    let state = reloadable(dir.path(), started_with);
    // Selected through the store rather than the socket: a switch resolves
    // the mapping against the harness catalog, and the mapping is not what
    // this test is about.
    state.credentials.select("work").unwrap();

    std::fs::write(
        dir.path().join("config.toml"),
        config_declaring(&[("spare", "/profiles/spare")]),
    )
    .unwrap();

    let answer = proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .unwrap();
    assert_eq!(answer["serving"], Value::Null, "{answer}");
    assert_eq!(answer["remaining"], json!(1), "{answer}");
    assert_eq!(
        proxenos::render::reloaded_config(&answer),
        "reloaded config.toml: profiles, tiers, effort\nstill needs a restart: instructions, \
         client, transport, upstream, port, listen, claude_program, codex_program\nno account \
         is serving turns — the one that was \
         is no longer declared; choose one with `proxenos accounts use NAME`"
    );
}

/// The file's consent to cross-account pins moves with the mapping it permits.
/// Putting the pins in force while the live policy still said "refused" left
/// `status` denying what was routing turns, and refused the next pinned set.
#[tokio::test]
async fn reloading_carries_the_files_cross_account_consent() {
    let dir = tempfile::tempdir().unwrap();
    let state = reloadable(dir.path(), proxenos::config::Config::default());

    std::fs::write(
        dir.path().join("config.toml"),
        format!("cross_account_tiers = true\n{}", config_declaring(&[])),
    )
    .unwrap();

    proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .unwrap();

    assert_eq!(
        state.policy.get().cross_account(),
        proxenos::config::CrossAccountTiers::Permitted
    );
}

/// A reload that points the serving name at another credential hands over
/// like a switch: the conversations bound to the old one are dropped, or they
/// go on over sockets authenticated as a grant the file no longer names.
#[tokio::test]
async fn reloading_the_serving_profile_elsewhere_drops_its_conversations() {
    let dir = tempfile::tempdir().unwrap();
    let mut started_with = proxenos::config::Config::default();
    started_with.profiles.insert(
        "work".to_owned(),
        proxenos::config::ProfileConfig {
            provider: Provider::Codex,
            path: Some(std::path::PathBuf::from("/profiles/work")),
        },
    );
    let state = reloadable(dir.path(), started_with);
    state.credentials.select("work").unwrap();
    let input: Vec<proxenos_core::responses::InputItem> = serde_json::from_value(json!([{
        "type": "message",
        "role": "user",
        "content": [{ "type": "input_text", "text": "hello" }],
    }]))
    .unwrap();
    state.sessions.resolve(&input, &test_scope());
    assert_eq!(state.sessions.len(), 1);

    std::fs::write(
        dir.path().join("config.toml"),
        config_declaring(&[("work", "/profiles/somebody-else")]),
    )
    .unwrap();
    proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .unwrap();

    assert_eq!(state.sessions.len(), 0);
}

/// A reload that leaves the serving account where it was keeps its
/// conversations: dropping them costs every one a full upload for nothing.
#[tokio::test]
async fn reloading_around_the_serving_profile_keeps_its_conversations() {
    let dir = tempfile::tempdir().unwrap();
    let mut started_with = proxenos::config::Config::default();
    started_with.profiles.insert(
        "work".to_owned(),
        proxenos::config::ProfileConfig {
            provider: Provider::Codex,
            path: Some(std::path::PathBuf::from("/profiles/work")),
        },
    );
    let state = reloadable(dir.path(), started_with);
    state.credentials.select("work").unwrap();
    let input: Vec<proxenos_core::responses::InputItem> = serde_json::from_value(json!([{
        "type": "message",
        "role": "user",
        "content": [{ "type": "input_text", "text": "hello" }],
    }]))
    .unwrap();
    state.sessions.resolve(&input, &test_scope());

    std::fs::write(
        dir.path().join("config.toml"),
        config_declaring(&[("work", "/profiles/work"), ("spare", "/profiles/spare")]),
    )
    .unwrap();
    proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .unwrap();

    assert_eq!(state.sessions.len(), 1);
}

/// The mapping moves with the file, through the same validated path a switch
/// takes — so what routes turns changes, not only what this socket reports.
#[tokio::test]
async fn reloading_puts_the_files_mapping_in_force() {
    let dir = tempfile::tempdir().unwrap();
    let state = reloadable(dir.path(), proxenos::config::Config::default());

    std::fs::write(
        dir.path().join("config.toml"),
        "[tiers]\nopus = \"gpt-5.6-terra\"\nsonnet = \"gpt-5.6-terra\"\n\
         haiku = \"gpt-5.4-mini\"\nfable = \"gpt-5.4-mini\"\n",
    )
    .unwrap();

    proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .unwrap();

    let snapshot = state.policy.get();
    let haiku = snapshot
        .tiers()
        .iter()
        .find(|tier| tier.tier == "haiku")
        .unwrap();
    assert_eq!(haiku.model, "gpt-5.4-mini");
    // And the routing table the ingress reads, not only the tiers `status`
    // prints: a snapshot where those two disagree serves a model nobody chose.
    assert!(
        snapshot
            .models()
            .iter()
            .any(|mapping| mapping.requested == "haiku" && mapping.upstream == "gpt-5.4-mini"),
        "the routing table did not move with the tiers"
    );
}

/// A file that no longer parses is refused with the parse error, and the
/// daemon keeps what it was running on — the same rule §3 already states for
/// the account tables.
#[tokio::test]
async fn reloading_a_file_that_does_not_parse_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let state = reloadable(dir.path(), proxenos::config::Config::default());
    let before = state.policy.get();

    std::fs::write(dir.path().join("config.toml"), "[tiers\nopus = ").unwrap();

    let error = proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .expect_err("a file that does not parse is refused");

    assert!(error.message.contains("is not valid"), "{}", error.message);
    assert!(error.message.contains("still running"), "{}", error.message);
    assert_eq!(*state.policy.get(), *before);
}

/// A file that parses but cannot be applied (here an effort nothing
/// recognizes) is refused before any of it is applied. Declaring the profiles
/// first and failing on the mapping after would leave a new account set live,
/// under the old mapping, with an answer saying nothing was reloaded.
#[tokio::test]
async fn reloading_a_file_that_cannot_be_applied_changes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let mut started_with = proxenos::config::Config::default();
    started_with.profiles.insert(
        "work".to_owned(),
        proxenos::config::ProfileConfig {
            provider: Provider::Codex,
            path: Some(std::path::PathBuf::from("/profiles/work")),
        },
    );
    let state = reloadable(dir.path(), started_with);

    let document = format!(
        "effort = \"cheap\"\n{}",
        config_declaring(&[("work", "/profiles/work"), ("spare", "/profiles/spare")])
    );
    std::fs::write(dir.path().join("config.toml"), document).unwrap();

    proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .expect_err("an effort nothing recognizes is refused");

    let after = proxenos::control::handler::dispatch(&state, "accounts", None)
        .await
        .unwrap();
    assert_eq!(after["accounts"].as_array().unwrap().len(), 1, "{after}");
}

/// What a reload cannot reach is named every time, not left to be discovered
/// by an operator whose edit silently did nothing.
#[tokio::test]
async fn reloading_names_what_still_needs_a_restart() {
    let dir = tempfile::tempdir().unwrap();
    let state = reloadable(dir.path(), proxenos::config::Config::default());
    std::fs::write(dir.path().join("config.toml"), config_declaring(&[])).unwrap();

    let answer = proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .unwrap();

    let restart = answer["needs_restart"].as_array().unwrap();
    for key in [
        "instructions",
        "client",
        "transport",
        "upstream",
        "port",
        "listen",
        "claude_program",
        "codex_program",
    ] {
        assert!(restart.contains(&json!(key)), "{answer}");
    }
}

/// The rendering prints both halves. An operator told only what was applied
/// has to work out by elimination whether the key they edited was in it.
#[test]
fn the_reload_rendering_names_both_halves() {
    let rendered = proxenos::render::reloaded_config(&json!({
        "reloaded": ["profiles", "tiers", "effort"],
        "needs_restart": ["port"],
    }));

    assert!(rendered.contains("profiles, tiers, effort"), "{rendered}");
    assert!(
        rendered.contains("still needs a restart: port"),
        "{rendered}"
    );
}

// --- a stated model the catalog no longer carries ---------------------------
//
// §7.1 — the operator's decision stands and the daemon stays up. A reload is
// the move an operator has left after a daemon came up with a tier marked, so
// it applies the file and marks what cannot serve rather than refusing the
// whole mapping over one tier.

/// Which tiers the policy in force says cannot serve.
fn marked(state: &ControlState) -> Vec<&'static str> {
    state
        .policy
        .get()
        .tiers()
        .iter()
        .filter(|tier| tier.missing.is_some())
        .map(|tier| tier.tier)
        .collect()
}

/// A reload naming a model this catalog does not carry applies anyway, marks
/// that tier, and leaves the other three serving.
///
/// Refusing the whole mapping over one tier is what the daemon's start used to
/// do, and it is how one retired model took every worker on a box down with it.
#[tokio::test]
async fn reloading_a_mapping_with_an_absent_model_marks_the_tier_and_applies_the_rest() {
    let dir = tempfile::tempdir().unwrap();
    let state = reloadable(dir.path(), proxenos::config::Config::default());

    std::fs::write(
        dir.path().join("config.toml"),
        "[tiers]\nopus = \"gpt-5.6-terra\"\nsonnet = \"gpt-5.6-terra\"\n\
         haiku = \"gpt-5.4-mini\"\nfable = \"gpt-5.6-sol\"\n",
    )
    .unwrap();

    proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .expect("a tier the catalog cannot serve does not refuse the reload");

    assert_eq!(marked(&state), vec!["fable"]);

    let snapshot = state.policy.get();
    let fable = snapshot
        .tiers()
        .iter()
        .find(|tier| tier.tier == "fable")
        .unwrap();
    assert_eq!(
        fable.model, "gpt-5.6-sol",
        "the stated id is kept, never substituted"
    );
    let reason = fable.missing.as_deref().unwrap();
    assert!(reason.contains("fable"), "{reason}");
    assert!(reason.contains("gpt-5.6-sol"), "{reason}");
    assert!(reason.contains("gpt-5.4-mini"), "{reason}");

    // And the rest of the mapping is what the file says, routing included.
    assert!(
        snapshot
            .models()
            .iter()
            .any(|mapping| mapping.requested == "haiku" && mapping.upstream == "gpt-5.4-mini"),
        "the tiers that resolve still moved with the file"
    );
}

/// `status` names the marked tier, so a front-end can show it without parsing
/// a sentence out of a log.
#[tokio::test]
async fn status_names_the_tiers_the_catalog_cannot_serve() {
    let dir = tempfile::tempdir().unwrap();
    let state = reloadable(dir.path(), proxenos::config::Config::default());
    std::fs::write(
        dir.path().join("config.toml"),
        "[tiers]\nopus = \"gpt-5.6-terra\"\nsonnet = \"gpt-5.6-terra\"\n\
         haiku = \"gpt-5.6-terra\"\nfable = \"gpt-5.6-sol\"\n",
    )
    .unwrap();
    proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .unwrap();

    let answer = proxenos::control::handler::dispatch(&state, "status", None)
        .await
        .unwrap();
    assert_eq!(answer["missing_tiers"], json!(["fable"]), "{answer}");

    // And on the mapping's own method, which is what the model list reads.
    let tiers = proxenos::control::handler::dispatch(&state, "tiers", None)
        .await
        .unwrap();
    assert_eq!(tiers["missing_tiers"], json!(["fable"]), "{tiers}");
}

/// Fixing the file and reloading recovers. The mark is re-derived every time,
/// so nothing has to remember to clear it.
#[tokio::test]
async fn reloading_a_fixed_mapping_clears_the_mark() {
    let dir = tempfile::tempdir().unwrap();
    let state = reloadable(dir.path(), proxenos::config::Config::default());
    let path = dir.path().join("config.toml");

    std::fs::write(
        &path,
        "[tiers]\nopus = \"gpt-5.6-terra\"\nsonnet = \"gpt-5.6-terra\"\n\
         haiku = \"gpt-5.6-terra\"\nfable = \"gpt-5.6-sol\"\n",
    )
    .unwrap();
    proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .unwrap();
    assert_eq!(marked(&state), vec!["fable"]);

    std::fs::write(
        &path,
        "[tiers]\nopus = \"gpt-5.6-terra\"\nsonnet = \"gpt-5.6-terra\"\n\
         haiku = \"gpt-5.6-terra\"\nfable = \"gpt-5.4-mini\"\n",
    )
    .unwrap();
    proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .unwrap();

    assert!(marked(&state).is_empty(), "the mark is gone");
    let answer = proxenos::control::handler::dispatch(&state, "status", None)
        .await
        .unwrap();
    assert_eq!(answer["missing_tiers"], json!([]), "{answer}");
}

/// A *defaulted* model the catalog lacks is overruled, not marked and not
/// refused. A default is this proxy's guess about an account it has never
/// seen, and the catalog is allowed to overrule a guess.
///
/// The daemon's start did this and a reload did not, so a mapping that started
/// cleanly was refused when the same file was reloaded.
#[tokio::test]
async fn reloading_overrules_a_defaulted_model_the_catalog_lacks() {
    let dir = tempfile::tempdir().unwrap();
    let state = reloadable(dir.path(), proxenos::config::Config::default());

    // No `[tiers]` at all, so every tier takes DEFAULT_TIERS — and this
    // catalog carries only one of the models those name.
    std::fs::write(dir.path().join("config.toml"), "port = 8787\n").unwrap();

    proxenos::control::handler::dispatch(&state, "config.reload", None)
        .await
        .expect("a defaulted model the catalog lacks is not a refusal");

    assert!(
        marked(&state).is_empty(),
        "a guess is overruled, not marked"
    );
    let snapshot = state.policy.get();
    for tier in snapshot.tiers() {
        assert!(
            tier.defaulted,
            "every tier here came from the defaults: {}",
            tier.tier
        );
        assert!(
            ["gpt-5.6-terra", "gpt-5.4-mini"].contains(&tier.model.as_str()),
            "`{}` took `{}`, which this catalog does not have",
            tier.tier,
            tier.model
        );
    }
}

/// §2.8 — a tier's effort reaches the client as its own per-model setting,
/// keyed by the model the client will name, beside the policy the launch
/// already carries. `tiers` reports it in the table form the file takes, and
/// setting the bare form again takes the key out of the document.
#[tokio::test]
async fn a_tiers_effort_rides_the_launch_settings_as_model_settings() {
    let harness = Harness::start().await;
    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "opus": { "model": "gpt-5.4-mini", "effort": "high" } } }),
        )
        .await
        .unwrap();

    let tiers = harness.call("tiers").await.unwrap();
    assert_eq!(
        tiers["tiers"]["opus"],
        json!({ "model": "gpt-5.4-mini", "effort": "high" })
    );
    let env = harness.call("env").await.unwrap();
    assert_eq!(
        env["settings"]["modelSettings"],
        json!({ "gpt-5.4-mini": { "effortLevel": "high" } })
    );

    harness
        .call_with("tiers.set", json!({ "tiers": { "opus": "gpt-5.4-mini" } }))
        .await
        .unwrap();
    let env = harness.call("env").await.unwrap();
    assert!(
        env["settings"].get("modelSettings").is_none(),
        "{}",
        env["settings"]
    );
    assert_eq!(
        harness.call("tiers").await.unwrap()["tiers"]["opus"],
        json!("gpt-5.4-mini")
    );
}

/// An effort the client would not recognize is refused naming the tier, and
/// two tiers on one model that disagree are refused naming both — the client
/// keeps one effort per model, and a silent choice between the two is the
/// failure this refuses.
#[tokio::test]
async fn an_unrecognized_or_conflicting_tier_effort_is_refused_by_name() {
    let harness = Harness::start().await;
    let error = harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "opus": { "model": "gpt-5.4-mini", "effort": "cheap" } } }),
        )
        .await
        .unwrap_err();
    assert!(error.contains("opus"), "{error}");
    assert!(error.contains("cheap"), "{error}");

    harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "opus": { "model": "gpt-5.4-mini", "effort": "high" } } }),
        )
        .await
        .unwrap();
    let error = harness
        .call_with(
            "tiers.set",
            json!({ "tiers": { "fable": { "model": "gpt-5.4-mini", "effort": "medium" } } }),
        )
        .await
        .unwrap_err();
    assert!(error.contains("opus"), "{error}");
    assert!(error.contains("fable"), "{error}");
    // The refused set moved nothing.
    assert_eq!(
        harness.call("tiers").await.unwrap()["tiers"]["fable"],
        json!("gpt-5.4-mini")
    );
}

/// A second daemon on the same socket path is refused rather than taking the
/// socket over. A different port (`--port`, `PROXENOS_PORT`) passes the port
/// check, and removing the socket first left the first daemon serving turns
/// while every CLI verb, `stop` included, reached the second.
#[cfg(unix)]
#[tokio::test]
async fn a_second_daemon_does_not_take_a_live_control_socket() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("proxenos.sock");
    let first = reloadable(dir.path(), proxenos::config::Config::default());
    let socket = path.clone();
    tokio::spawn(async move {
        let _ = control::serve(&socket, first).await;
    });
    for _ in 0..100 {
        if path.exists() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }

    let second = reloadable(dir.path(), proxenos::config::Config::default());
    let refused = tokio::time::timeout(
        std::time::Duration::from_secs(2),
        control::serve(&path, second),
    )
    .await
    .expect("the second serve should return rather than run")
    .expect_err("the socket is live");
    assert!(refused.message.contains("already"), "{}", refused.message);
}

/// A quota endpoint that counts what reaches it, answering every account the
/// same way: a body, or a refusal with the status given.
struct CountingQuota {
    url: String,
    hits: Arc<std::sync::atomic::AtomicUsize>,
}

impl CountingQuota {
    async fn start(answer: Result<String, u16>) -> Self {
        use axum::routing::get;
        let hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counted = Arc::clone(&hits);
        let app = axum::Router::new().route(
            "/quota",
            get(move || {
                let answer = answer.clone();
                let counted = Arc::clone(&counted);
                async move {
                    counted.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    match answer {
                        Ok(body) => (axum::http::StatusCode::OK, body),
                        Err(code) => (
                            axum::http::StatusCode::from_u16(code).unwrap(),
                            String::from("{}"),
                        ),
                    }
                }
            }),
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            let _ = axum::serve(listener, app).await;
        });
        Self {
            url: format!("http://{addr}/quota"),
            hits,
        }
    }

    fn hits(&self) -> usize {
        self.hits.load(std::sync::atomic::Ordering::SeqCst)
    }
}

/// §8.3 — an account's quota endpoint is asked at most once an hour, however
/// many sweeps ask. The second sweep's row keeps the figure it has and says
/// why it was not asked, rather than going blank for the hour.
#[tokio::test]
async fn a_second_sweep_within_the_hour_does_not_reach_the_endpoint() {
    let endpoint = CountingQuota::start(Ok(quota_body(21.0))).await;
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_serving", "a-serving"), None)
        .unwrap();
    harness.store.select("acct_serving").unwrap();
    let harness = harness.with_quota_endpoint(&endpoint.url).await;

    harness.call("usage.refresh").await.unwrap();
    let second = harness.call("usage.refresh").await.unwrap();
    assert_eq!(endpoint.hits(), 1, "{second}");

    let row = &second["accounts"][0];
    assert_eq!(row["known"], json!(true), "{second}");
    assert_eq!(row["windows"][0]["used_percent"], json!(21.0), "{second}");
    assert!(
        row["detail"]
            .as_str()
            .unwrap()
            .contains("at most once an hour"),
        "{second}"
    );
}

/// A refusal spends the hour too. Counted from an answer, a 429 would be
/// asked again at once, which is what keeps an endpoint refusing.
#[tokio::test]
async fn a_refused_ask_is_not_asked_again_within_the_hour() {
    let endpoint = CountingQuota::start(Err(429)).await;
    let harness = Harness::start().await;
    harness
        .store
        .add(&grant("acct_serving", "a-serving"), None)
        .unwrap();
    harness.store.select("acct_serving").unwrap();
    let harness = harness.with_quota_endpoint(&endpoint.url).await;

    let first = harness.call("usage.refresh").await.unwrap();
    assert!(
        first["accounts"][0]["detail"]
            .as_str()
            .unwrap()
            .contains("429"),
        "{first}"
    );
    let second = harness.call("usage.refresh").await.unwrap();
    assert_eq!(
        endpoint.hits(),
        1,
        "a refused ask was asked again: {second}"
    );
    assert_eq!(second["accounts"][0]["known"], json!(false), "{second}");
}

/// A status line's own quota, in the shape the client hands it.
fn status_limits(five: f64, seven: f64) -> Value {
    json!({
        "five_hour": { "used_percentage": five, "resets_at": 1_900_000_000u64 },
        "seven_day": { "used_percentage": seven, "resets_at": 1_900_500_000u64 },
    })
}

/// §8.3 — the client's own status line is the normal road for a borrowed
/// Claude account's figure: filed under the profile it was launched with,
/// replacing the two windows it states and keeping what only the endpoint
/// states (the plan, each model's own window).
#[tokio::test]
async fn a_status_lines_quota_is_filed_under_the_profile_it_ran_in() {
    let harness = Harness::start().await;
    let earlier = proxenos::usage::Snapshot {
        plan: Some("max 20x".into()),
        windows: vec![
            proxenos::usage::Window {
                used_percent: 3.0,
                window_minutes: Some(300),
                resets_at: Some(1_900_000_000),
                ..Default::default()
            },
            proxenos::usage::Window {
                used_percent: 40.0,
                label: Some("Fable".into()),
                resets_at: Some(1_900_500_000),
                ..Default::default()
            },
        ],
        ..Default::default()
    };
    harness
        .usage
        .record_for(Some("claude"), &earlier, proxenos::usage::Source::Fetch);

    let answer = harness
        .call_with(
            "usage.record",
            json!({ "config_dir": null, "rate_limits": status_limits(7.0, 17.0) }),
        )
        .await
        .unwrap();
    assert_eq!(answer, json!({ "recorded": true, "account": "claude" }));

    let measured = harness.usage.latest_for("claude").unwrap();
    assert_eq!(measured.source, proxenos::usage::Source::StatusLine);
    assert_eq!(measured.snapshot.plan.as_deref(), Some("max 20x"));
    let used = |minutes: Option<u64>, label: Option<&str>| {
        measured
            .snapshot
            .windows
            .iter()
            .find(|w| w.window_minutes == minutes && w.label.as_deref() == label)
            .map(|w| w.used_percent)
    };
    assert_eq!(used(Some(300), None), Some(7.0));
    assert_eq!(used(Some(10_080), None), Some(17.0));
    assert_eq!(used(None, Some("Fable")), Some(40.0));
}

/// A status line that states the seven-day window alone (its five-hour one
/// is over) keeps the windows in their order, shortest first and then the
/// named ones, and drops the kept five-hour figure whose reset has passed.
#[tokio::test]
async fn a_status_line_keeps_the_windows_in_order_and_drops_a_reset_one() {
    let harness = Harness::start().await;
    let window = |minutes: Option<u64>, label: Option<&str>, used: f64, resets: u64| {
        proxenos::usage::Window {
            used_percent: used,
            window_minutes: minutes,
            label: label.map(str::to_owned),
            resets_at: Some(resets),
            ..Default::default()
        }
    };
    let earlier = proxenos::usage::Snapshot {
        windows: vec![
            window(Some(300), None, 3.0, 1),
            window(Some(10_080), None, 70.0, 1_900_500_000),
            window(None, Some("Fable"), 40.0, 1_900_500_000),
        ],
        ..Default::default()
    };
    harness
        .usage
        .record_for(Some("claude"), &earlier, proxenos::usage::Source::Fetch);

    let seven_only =
        json!({ "seven_day": { "used_percentage": 75.0, "resets_at": 1_900_500_000u64 } });
    let answer = harness
        .call_with("usage.record", json!({ "rate_limits": seven_only }))
        .await
        .unwrap();
    assert_eq!(answer["recorded"], json!(true), "{answer}");
    let order: Vec<_> = harness
        .usage
        .latest_for("claude")
        .unwrap()
        .snapshot
        .windows
        .iter()
        .map(|w| (w.window_minutes, w.label.clone(), w.used_percent))
        .collect();
    assert_eq!(
        order,
        vec![
            (Some(10_080), None, 75.0),
            (None, Some("Fable".to_owned()), 40.0)
        ]
    );

    let both = harness
        .call_with(
            "usage.record",
            json!({ "rate_limits": status_limits(7.0, 76.0) }),
        )
        .await
        .unwrap();
    assert_eq!(both["recorded"], json!(true), "{both}");
    let order: Vec<_> = harness
        .usage
        .latest_for("claude")
        .unwrap()
        .snapshot
        .windows
        .iter()
        .map(|w| (w.window_minutes, w.label.clone()))
        .collect();
    assert_eq!(
        order,
        vec![
            (Some(300), None),
            (Some(10_080), None),
            (None, Some("Fable".to_owned()))
        ]
    );
}

/// A status line states no window's status, so the provider's word on a
/// window (asked for at the endpoint) is kept while the status line's figure
/// is for the same window, and dropped once it is for the next one.
#[tokio::test]
async fn a_status_line_keeps_the_providers_word_on_the_same_window() {
    let harness = Harness::start().await;
    let window = |minutes: u64, resets: u64| proxenos::usage::Window {
        used_percent: 90.0,
        window_minutes: Some(minutes),
        resets_at: Some(resets),
        status: Some("warning".into()),
        ..Default::default()
    };
    let earlier = proxenos::usage::Snapshot {
        // The endpoint's reset carries a fraction the parse cuts, a second
        // off the status line's whole one.
        windows: vec![window(300, 1_899_999_999), window(10_080, 1_899_000_000)],
        ..Default::default()
    };
    harness
        .usage
        .record_for(Some("claude"), &earlier, proxenos::usage::Source::Fetch);

    let answer = harness
        .call_with(
            "usage.record",
            json!({ "rate_limits": status_limits(94.0, 95.0) }),
        )
        .await
        .unwrap();
    assert_eq!(answer["recorded"], json!(true), "{answer}");

    let measured = harness.usage.latest_for("claude").unwrap();
    let status = |minutes: u64| {
        measured
            .snapshot
            .windows
            .iter()
            .find(|w| w.window_minutes == Some(minutes))
            .map(|w| (w.used_percent, w.status.clone()))
            .unwrap()
    };
    assert_eq!(
        status(300),
        (94.0, Some("warning".to_owned())),
        "the same window"
    );
    assert_eq!(status(10_080), (95.0, None), "a later window");
}

/// A window's figure only climbs, so one that fell under the same reset
/// describes a window the provider started again, and the word it had on the
/// old figure is not passed on. Measured: the provider reset a weekly window
/// at 99% without moving its reset, and `critical` rode the new 9%.
#[tokio::test]
async fn a_status_line_figure_that_fell_does_not_keep_the_providers_word() {
    let harness = Harness::start().await;
    let earlier = proxenos::usage::Snapshot {
        windows: vec![proxenos::usage::Window {
            used_percent: 99.0,
            window_minutes: Some(10_080),
            resets_at: Some(1_900_500_000),
            status: Some("critical".into()),
            ..Default::default()
        }],
        ..Default::default()
    };
    harness
        .usage
        .record_for(Some("claude"), &earlier, proxenos::usage::Source::Fetch);

    let seven_only =
        json!({ "seven_day": { "used_percentage": 9.0, "resets_at": 1_900_500_000u64 } });
    let answer = harness
        .call_with("usage.record", json!({ "rate_limits": seven_only }))
        .await
        .unwrap();
    assert_eq!(answer["recorded"], json!(true), "{answer}");

    let measured = harness.usage.latest_for("claude").unwrap();
    let window = measured
        .snapshot
        .windows
        .iter()
        .find(|w| w.window_minutes == Some(10_080))
        .unwrap();
    assert_eq!((window.used_percent, window.status.clone()), (9.0, None));
}

/// A figure filed under a guessed account is another account's quota with a
/// fresh age, so a directory no profile is launched from records nothing.
#[tokio::test]
async fn a_status_line_from_an_unknown_profile_records_nothing() {
    let harness = Harness::start().await;
    let answer = harness
        .call_with(
            "usage.record",
            json!({ "config_dir": "/nowhere/claude", "rate_limits": status_limits(7.0, 17.0) }),
        )
        .await
        .unwrap();
    assert_eq!(answer["recorded"], json!(false), "{answer}");
    assert!(harness.usage.latest_for("claude").is_none());

    // A window already over, or a figure outside 0..100, is no window.
    let stale = json!({ "five_hour": { "used_percentage": 7.0, "resets_at": 1u64 } });
    let answer = harness
        .call_with("usage.record", json!({ "rate_limits": stale }))
        .await
        .unwrap();
    assert_eq!(answer["recorded"], json!(false), "{answer}");
}

/// The configuration file a daemon writes is its owner's alone.
///
/// It can hold `listen.token` inline, and a token anybody on the machine can
/// read opens the reachable door to all of them. A file that was looser is
/// tightened by the write.
#[cfg(unix)]
#[tokio::test]
async fn the_configuration_file_is_written_owner_only() {
    use std::os::unix::fs::PermissionsExt;

    let harness = Harness::start().await;
    harness
        .call_with("effort.set", json!({ "effort": "high", "persist": true }))
        .await
        .unwrap();
    let mode =
        |path: &std::path::Path| std::fs::metadata(path).unwrap().permissions().mode() & 0o777;
    assert_eq!(mode(&harness.config_file), 0o600, "a new file");

    std::fs::set_permissions(&harness.config_file, std::fs::Permissions::from_mode(0o644)).unwrap();
    harness
        .call_with("effort.set", json!({ "effort": "low", "persist": true }))
        .await
        .unwrap();
    assert_eq!(mode(&harness.config_file), 0o600, "a file that was 0644");
    assert!(
        std::fs::read_to_string(&harness.config_file)
            .unwrap()
            .contains("low")
    );
}

/// A configuration file that is a link stays one.
///
/// The write is renamed over the file, so it goes where the link points:
/// renamed over the link itself, it would put a copy in the link's place and
/// the file it named would never see the change.
#[cfg(unix)]
#[tokio::test]
async fn a_linked_configuration_file_is_written_through_its_link() {
    let harness = Harness::start().await;
    let target = harness.config_file.with_extension("target.toml");
    std::fs::write(&target, "").unwrap();
    let _ = std::fs::remove_file(&harness.config_file);
    std::os::unix::fs::symlink(&target, &harness.config_file).unwrap();

    harness
        .call_with("effort.set", json!({ "effort": "high", "persist": true }))
        .await
        .unwrap();
    assert!(
        std::fs::symlink_metadata(&harness.config_file)
            .unwrap()
            .file_type()
            .is_symlink(),
        "the link was replaced"
    );
    assert!(std::fs::read_to_string(&target).unwrap().contains("high"));
}

/// The scope a conversation is held to, for a test that resolves one
/// directly rather than through a turn.
fn test_scope() -> proxenos::session::Scope {
    proxenos::session::Scope {
        requested: "claude-sonnet-5".to_owned(),
        model: "claude-sonnet-5".to_owned(),
        account: None,
    }
}
