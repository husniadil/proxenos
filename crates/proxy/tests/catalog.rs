//! `docs/proxy-behavior.md` §7.0 — the model catalog.

#![allow(clippy::expect_used, clippy::unwrap_used, clippy::indexing_slicing)]

use pretty_assertions::assert_eq;
use proxenos::auth::authorize::Authorization;
use proxenos::auth::authorize::Kind;
use proxenos::catalog::Catalog;

/// The share the shipping configuration applies. Stated here rather than
/// imported so that a change to the default has to be made deliberately in two
/// places, one of which is a test that says what the figure means.
const SHIPPING: f64 = 95.0;

const SAMPLE: &str = r#"{
  "data": [
    {
      "id": "gpt-5.6-terra",
      "context_window": 272000,
      "max_context_window": 400000,
      "effective_context_window_percent": 95.0,
      "is_visible": true
    },
    {
      "id": "gpt-5.4-mini",
      "context_window": 200000,
      "is_visible": true
    },
    {
      "id": "internal-preview",
      "context_window": 100000,
      "is_visible": false
    },
    { "id": "windowless" }
  ]
}"#;

/// The shape the backend actually returns: `slug` rather than `id`,
/// `visibility` as a word rather than a boolean, and reasoning levels as
/// objects.
const LIVE_SHAPE: &str = r#"{
  "models": [
    {
      "slug": "gpt-5.6-luna",
      "context_window": 272000,
      "max_context_window": 272000,
      "visibility": "list",
      "supported_reasoning_levels": [
        { "effort": "low", "description": "Fast responses with lighter reasoning" },
        { "effort": "medium", "description": "Balances speed and reasoning depth" }
      ]
    },
    {
      "slug": "codex-auto-review",
      "context_window": 272000,
      "visibility": "hide"
    }
  ]
}"#;

/// §7.0 — visibility arrives as a word, not a boolean.
///
/// Reading it as a boolean field that is never present made every entry look
/// visible, including the ones explicitly marked hidden — so a model the
/// backend withholds was offered for mapping.
#[test]
fn a_hidden_model_is_withheld_however_visibility_is_spelled() {
    let catalog = Catalog::parse(LIVE_SHAPE, SHIPPING).expect("the live shape should parse");

    let offered: Vec<&str> = catalog
        .selectable()
        .iter()
        .map(|model| model.id.as_str())
        .collect();

    assert_eq!(offered, vec!["gpt-5.6-luna"]);
    // Withheld from selection, still known.
    assert!(catalog.get("codex-auto-review").is_some());
}

/// The efforts a model accepts are read from the catalog, so a ceiling naming
/// one it does not support can be recognized rather than sent and rejected.
#[test]
fn supported_efforts_are_read_from_the_catalog() {
    let catalog = Catalog::parse(LIVE_SHAPE, SHIPPING).unwrap();
    let luna = catalog.get("gpt-5.6-luna").unwrap();

    assert_eq!(luna.efforts, vec!["low", "medium"]);
}

/// An entry keyed by `slug` is the same as one keyed by `id`.
#[test]
fn the_live_shape_yields_real_windows() {
    let catalog = Catalog::parse(LIVE_SHAPE, SHIPPING).unwrap();
    let luna = catalog.get("gpt-5.6-luna").unwrap();

    assert_eq!(luna.context_window, Some(272_000));
    // No stated percentage, so the default applies rather than the whole window.
    assert_eq!(luna.effective_window(), Some(258_400));
}

#[test]
fn the_catalog_parses_ids_and_windows() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).expect("the catalog should parse");

    assert!(catalog.authoritative);
    assert_eq!(
        catalog.get("gpt-5.6-terra").and_then(|m| m.context_window),
        Some(272_000)
    );
}

/// Where both windows are present the smaller-scoped one wins. The maximum
/// describes a ceiling this account may not have, so trusting it would let
/// requests through that the account cannot actually serve.
#[test]
fn the_smaller_scoped_window_is_authoritative() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    let model = catalog.get("gpt-5.6-terra").unwrap();

    assert_eq!(model.context_window, Some(272_000));
    assert_ne!(model.context_window, Some(400_000));
}

/// The effective window reserves headroom for instructions, tool overhead, and
/// output.
#[test]
fn the_effective_window_applies_the_percentage() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();

    assert_eq!(
        catalog.get("gpt-5.6-terra").unwrap().effective_window(),
        Some(258_400)
    );
    // Stating no percentage means the default applies, not that all of the
    // window is usable.
    assert_eq!(
        catalog.get("gpt-5.4-mini").unwrap().effective_window(),
        Some(190_000)
    );
}

/// A model with no stated window is unknown, not assumed. A guessed window
/// either rejects requests that would have worked or forwards ones that cannot,
/// and both are worse than declining to guess.
#[test]
fn a_model_with_no_window_is_unknown_rather_than_assumed() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    let model = catalog
        .get("windowless")
        .expect("it should still be listed");

    assert_eq!(model.context_window, None);
    assert_eq!(model.effective_window(), None);
}

/// Hidden entries are not offered for mapping, but their metadata is kept: a
/// session may reference a model the picker filters out, and knowing its window
/// is better than not.
#[test]
fn hidden_models_are_withheld_from_selection_but_still_known() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();

    assert!(
        !catalog
            .selectable()
            .iter()
            .any(|model| model.id == "internal-preview")
    );

    assert_eq!(
        catalog
            .get("internal-preview")
            .and_then(|m| m.context_window),
        Some(100_000),
        "its window should still be known"
    );
}

#[test]
fn a_mapping_onto_known_models_validates() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    assert!(catalog.validate(&["gpt-5.6-terra".to_owned()]).is_ok());
}

#[test]
fn a_mapping_onto_an_unknown_model_is_rejected_and_says_what_exists() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();

    let error = catalog
        .validate(&["gpt-4-imaginary".to_owned()])
        .expect_err("an unknown model should be rejected");

    assert!(
        error.message.contains("gpt-4-imaginary"),
        "{}",
        error.message
    );
    assert!(
        error.message.contains("gpt-5.6-terra"),
        "the error should name what is available: {}",
        error.message
    );
}

/// A mapping onto a hidden model validates, and that is the problem.
///
/// `validate` asks whether the catalog knows the id, and it knows the hidden
/// ones too — so a tier mapped onto a withheld model starts cleanly and then
/// never appears in `models`. Nothing else in the system would mention it.
#[test]
fn a_tier_mapped_onto_a_withheld_model_is_reported_without_being_refused() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    let mapped = ["internal-preview".to_owned()];

    assert!(
        catalog.validate(&mapped).is_ok(),
        "a hidden model is known, so it is not a mapping error"
    );
    assert_eq!(catalog.unlisted(&mapped), vec!["internal-preview"]);
}

/// A mapping onto listed models has nothing to report.
#[test]
fn a_mapping_onto_listed_models_is_not_flagged() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    assert!(catalog.unlisted(&["gpt-5.6-terra".to_owned()]).is_empty());
}

/// A model the catalog never mentioned is not "withheld" — it is unknown, and
/// `validate` is what speaks to that. Reporting it here as well would say the
/// same thing twice in two different vocabularies.
#[test]
fn an_unknown_model_is_not_reported_as_withheld() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    assert!(catalog.unlisted(&["gpt-4-imaginary".to_owned()]).is_empty());
}

/// An unreachable catalog withholds nothing, because it knows nothing. Every
/// mapped model would otherwise read as hidden the moment the network blinked.
#[test]
fn an_unavailable_catalog_reports_nothing_as_withheld() {
    assert!(
        Catalog::fallback()
            .unlisted(&["gpt-5.6-terra".to_owned()])
            .is_empty()
    );
}

/// §7.1 — an unreachable catalog skips validation rather than failing it. Fetch
/// failure is not evidence that a model went away, and refusing to start
/// because the network was briefly unavailable is the worse failure.
#[test]
fn an_unavailable_catalog_skips_validation_instead_of_failing_it() {
    let catalog = Catalog::fallback();

    assert!(!catalog.authoritative);
    assert!(
        catalog.validate(&["anything-at-all".to_owned()]).is_ok(),
        "validation must be skipped, not failed"
    );
}

/// The fallback carries ids only. Inventing windows for it would make the guard
/// fire on figures nobody measured.
#[test]
fn the_fallback_states_no_windows() {
    let catalog = Catalog::fallback();

    assert!(!catalog.ids().is_empty());
    for model in catalog.selectable() {
        assert_eq!(
            model.context_window, None,
            "{} should carry no invented window",
            model.id
        );
    }
}

/// The fallback names the current generation, so an unreachable catalog does
/// not hide the models a default points at.
#[test]
fn the_fallback_names_the_current_generation() {
    let catalog = Catalog::fallback();

    for id in ["gpt-6-astra", "gpt-6.1-sol", "gpt-6-luna"] {
        assert!(catalog.get(id).is_some(), "{id} should be in the fallback");
    }
}

/// A catalog that arrives unreadable is an error rather than an empty catalog.
/// An empty one reads as "no models exist", which would fail every mapping.
#[test]
fn an_unreadable_catalog_is_an_error() {
    assert!(Catalog::parse("{{ not json", SHIPPING).is_err());
}

/// A body naming neither list is not an account with no models. Read as one,
/// it was an authoritative empty catalog, and every tier the check reached was
/// marked missing. It is refused as unreadable, so the fallback list stands
/// in. A list that is present and empty is still an empty catalog.
#[test]
fn a_body_with_neither_list_is_unreadable_rather_than_empty() {
    for body in [r#"{}"#, r#"{"object":"list"}"#, r#"{"error":"later"}"#] {
        let error = Catalog::parse(body, SHIPPING).expect_err(body);
        assert!(error.message.contains("model catalog"), "{}", error.message);
    }

    for body in [r#"{"data":[]}"#, r#"{"models":[]}"#] {
        let catalog = Catalog::parse(body, SHIPPING).expect(body);
        assert!(catalog.ids().is_empty(), "{body}");
        assert!(catalog.authoritative, "{body}");
    }
}

/// Some responses key the list differently. Both shapes parse.
#[test]
fn either_list_key_parses() {
    let catalog = Catalog::parse(
        r#"{"models":[{"slug":"gpt-5.6-terra","context_window":1000}]}"#,
        SHIPPING,
    )
    .expect("the alternate shape should parse");

    assert_eq!(
        catalog.get("gpt-5.6-terra").and_then(|m| m.context_window),
        Some(1_000)
    );
}

/// The configured share is the one applied, not a compiled-in constant.
///
/// This is the figure the client is told, and the client compacts against it.
/// A configuration key that parses and then changes nothing would leave an
/// operator believing they had moved it.
#[test]
fn the_configured_share_is_what_the_window_is_measured_against() {
    let catalog = Catalog::parse(SAMPLE, 50.0).unwrap();

    assert_eq!(
        catalog.get("gpt-5.4-mini").unwrap().effective_window(),
        Some(100_000),
        "half of a 200,000 window"
    );
}

/// A share stated by the catalog itself still wins over the configured default.
/// The default is what applies where the catalog said nothing — it is not an
/// override of what the backend reported about its own model.
#[test]
fn a_share_the_catalog_states_is_not_overridden_by_the_default() {
    let catalog = Catalog::parse(SAMPLE, 50.0).unwrap();

    assert_eq!(
        catalog.get("gpt-5.6-terra").unwrap().effective_window(),
        Some(258_400),
        "the entry states 95% of its own, and that is authoritative"
    );
}

// ---------------------------------------------------------------------------
// What the fetch actually sends. The configured client version is the one that
// goes on the wire, because a version the backend does not like returns an
// empty list rather than an error — and an empty list is indistinguishable from
// an account with no models.
// ---------------------------------------------------------------------------

/// A catalog endpoint that records the query it was asked with.
async fn recording_catalog() -> (String, std::sync::Arc<std::sync::Mutex<Vec<String>>>) {
    use axum::extract::RawQuery;
    use axum::extract::State;
    use axum::routing::get;

    type Seen = std::sync::Arc<std::sync::Mutex<Vec<String>>>;

    let seen: Seen = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));

    async fn handle(State(seen): State<Seen>, RawQuery(query): RawQuery) -> &'static str {
        if let Ok(mut seen) = seen.lock() {
            seen.push(query.unwrap_or_default());
        }
        r#"{"data":[{"id":"gpt-5.6-luna","context_window":272000}]}"#
    }

    let app = axum::Router::new()
        .route("/models", get(handle))
        .with_state(std::sync::Arc::clone(&seen));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    (format!("http://{addr}/models"), seen)
}

/// A grant's authorization, for the fetch tests: the header set a
/// subscription endpoint expects.
fn subscription_auth(token: &str) -> Authorization {
    Authorization {
        account: None,
        kind: Kind::Subscription,
        provider: proxenos::auth::store::Provider::Codex,
        headers: vec![
            ("authorization".to_owned(), format!("Bearer {token}")),
            (
                "originator".to_owned(),
                proxenos::upstream::http::ORIGINATOR.to_owned(),
            ),
        ],
    }
}

#[tokio::test]
async fn the_configured_client_version_is_the_one_sent() {
    let (endpoint, seen) = recording_catalog().await;

    let catalog = proxenos::catalog::fetch(
        &reqwest::Client::new(),
        &endpoint,
        &subscription_auth("token"),
        "9.9.9",
        SHIPPING,
    )
    .await
    .expect("the stub answers, so a catalog comes back");

    assert!(catalog.authoritative);
    let queries = seen.lock().unwrap().clone();
    assert_eq!(queries, vec!["client_version=9.9.9".to_owned()]);
}

/// And the configured share reaches the models the fetch returns, not just the
/// ones parsed directly. This is the path the daemon actually takes.
#[tokio::test]
async fn a_fetched_catalog_carries_the_configured_share() {
    let (endpoint, _) = recording_catalog().await;

    let catalog = proxenos::catalog::fetch(
        &reqwest::Client::new(),
        &endpoint,
        &subscription_auth("token"),
        "2.0.0",
        25.0,
    )
    .await
    .expect("the stub answers, so a catalog comes back");

    assert_eq!(
        catalog.get("gpt-5.6-luna").unwrap().effective_window(),
        Some(68_000),
        "a quarter of a 272,000 window"
    );
}

/// A model mapped to several tiers is named once.
///
/// Four tiers pointing at one model produced "gpt-5.6-luna, gpt-5.6-luna,
/// gpt-5.6-luna, gpt-5.6-luna", which reads as four separate problems and
/// buries the one that matters — that the catalog came back empty.
#[test]
fn a_model_mapped_to_several_tiers_is_named_once() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    let mapped = vec![
        "gpt-4-imaginary".to_owned(),
        "gpt-4-imaginary".to_owned(),
        "gpt-4-imaginary".to_owned(),
    ];

    let error = catalog
        .validate(&mapped)
        .expect_err("still a mapping error");

    assert_eq!(
        error.message.matches("gpt-4-imaginary").count(),
        1,
        "{}",
        error.message
    );
}

/// An empty catalog says so, rather than printing an empty list and leaving the
/// reader to infer it. This is what a stale `client_version` looks like, and it
/// is the one case where the list of alternatives is the least useful part.
#[test]
fn an_empty_catalog_explains_itself_rather_than_listing_nothing() {
    let catalog = Catalog::parse(r#"{"data":[]}"#, SHIPPING).unwrap();

    let error = catalog
        .validate(&["gpt-5.6-luna".to_owned()])
        .expect_err("an empty catalog cannot satisfy a mapping");

    assert!(
        error.message.contains("client_version"),
        "the reader needs to be pointed at the cause: {}",
        error.message
    );
}

// ---------------------------------------------------------------------------
// Defaults are a guess about the account; a stated model is a decision. The
// catalog is allowed to overrule the first and never the second.
// ---------------------------------------------------------------------------

use proxenos::config::ResolvedTier;

fn tier(name: &'static str, model: &str, defaulted: bool) -> ResolvedTier {
    ResolvedTier {
        effort: None,
        tier: name,
        model: model.to_owned(),
        defaulted,
        missing: None,
        account: None,
    }
}

/// A defaulted model the account cannot see is replaced, not refused.
///
/// `gpt-5.6-sol` is plan-gated and absent from a free account's catalog, so a
/// shipped default naming it would refuse to start for most people — which is
/// the opposite of what a default is for. The same applies whenever a model is
/// renamed or retired out from under a released binary.
#[test]
fn a_defaulted_model_the_catalog_lacks_is_substituted() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    let mut tiers = vec![
        tier("opus", "gpt-5.6-terra", true),
        tier("fable", "gpt-5.6-absent", true),
    ];

    let swapped = catalog.substitute_unavailable_defaults(&mut tiers);

    assert_eq!(swapped, vec!["fable".to_owned()]);
    assert_eq!(
        tiers[0].model, "gpt-5.6-terra",
        "an available default stands"
    );
    assert_eq!(
        tiers[1].model, "gpt-5.6-terra",
        "and the absent one takes a model this account actually has"
    );
}

/// A defaulted tier walks back through its own earlier generations, then down
/// through the tiers below it, and takes the first model this account lists.
///
/// Measured shapes: a free account lists `gpt-6-luna` but neither sol nor
/// astra, so every upper tier lands on terra and haiku keeps the newest luna.
#[test]
fn a_defaulted_tier_falls_back_through_its_generations_then_the_tier_below() {
    let free = Catalog::parse(
        r#"{"data":[
            {"id":"gpt-6-luna","is_visible":true},
            {"id":"gpt-5.6-terra","is_visible":true},
            {"id":"gpt-5.6-luna","is_visible":true},
            {"id":"gpt-5.5","is_visible":true}
        ]}"#,
        SHIPPING,
    )
    .unwrap();
    let mut tiers = proxenos::config::Tiers::default()
        .resolve(proxenos::config::CrossAccountTiers::Refused)
        .unwrap();

    free.substitute_unavailable_defaults(&mut tiers);

    let model = |name: &str| {
        tiers
            .iter()
            .find(|tier| tier.tier == name)
            .map(|tier| tier.model.clone())
            .unwrap()
    };
    assert_eq!(model("fable"), "gpt-5.6-terra");
    assert_eq!(model("opus"), "gpt-5.6-terra");
    assert_eq!(model("sonnet"), "gpt-5.6-terra");
    assert_eq!(model("haiku"), "gpt-6-luna");

    let without_new_sol = Catalog::parse(
        r#"{"data":[
            {"id":"gpt-5.6-sol","is_visible":true},
            {"id":"gpt-5.6-terra","is_visible":true}
        ]}"#,
        SHIPPING,
    )
    .unwrap();
    let mut tiers = vec![tier("opus", "gpt-6-sol", true)];

    without_new_sol.substitute_unavailable_defaults(&mut tiers);

    assert_eq!(
        tiers[0].model, "gpt-5.6-sol",
        "the previous generation first"
    );

    // A paid account whose catalog has not yet listed the newest sol keeps
    // opus on the sol before it rather than dropping a generation.
    let without_newest_sol = Catalog::parse(
        r#"{"data":[
            {"id":"gpt-6-sol","is_visible":true},
            {"id":"gpt-5.6-sol","is_visible":true}
        ]}"#,
        SHIPPING,
    )
    .unwrap();
    let mut tiers = proxenos::config::Tiers::default()
        .resolve(proxenos::config::CrossAccountTiers::Refused)
        .unwrap();
    tiers.retain(|tier| tier.tier == "opus");

    without_newest_sol.substitute_unavailable_defaults(&mut tiers);

    assert_eq!(tiers[0].model, "gpt-6-sol", "the sol one step back");

    // The same for sonnet: an account that has not listed the newest terra
    // keeps the terra it had.
    let without_newest_terra = Catalog::parse(
        r#"{"data":[
            {"id":"gpt-5.6-terra","is_visible":true},
            {"id":"gpt-5.6-luna","is_visible":true}
        ]}"#,
        SHIPPING,
    )
    .unwrap();
    let mut tiers = proxenos::config::Tiers::default()
        .resolve(proxenos::config::CrossAccountTiers::Refused)
        .unwrap();
    tiers.retain(|tier| tier.tier == "sonnet");
    without_newest_terra.substitute_unavailable_defaults(&mut tiers);
    assert_eq!(tiers[0].model, "gpt-5.6-terra", "the terra one step back");

    // A paid account whose catalog has not listed the 6.2 generation keeps
    // fable and opus on the astra and the sol it had.
    let without_six_two = Catalog::parse(
        r#"{"data":[
            {"id":"gpt-6-astra","is_visible":true},
            {"id":"gpt-6.1-sol","is_visible":true},
            {"id":"gpt-6-sol","is_visible":true}
        ]}"#,
        SHIPPING,
    )
    .unwrap();
    let mut tiers = proxenos::config::Tiers::default()
        .resolve(proxenos::config::CrossAccountTiers::Refused)
        .unwrap();
    tiers.retain(|tier| tier.tier == "fable" || tier.tier == "opus");
    without_six_two.substitute_unavailable_defaults(&mut tiers);
    let model = |name: &str| {
        tiers
            .iter()
            .find(|tier| tier.tier == name)
            .map(|tier| tier.model.clone())
            .unwrap()
    };
    assert_eq!(model("fable"), "gpt-6-astra", "the astra one step back");
    assert_eq!(model("opus"), "gpt-6.1-sol", "the sol one step back");
}

/// A model the operator stated is never substituted. They may know something
/// the catalog does not, and silently serving a different model than the one
/// asked for is worse than refusing — `validate` is what speaks to it.
#[test]
fn a_stated_model_is_never_substituted() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    let mut tiers = vec![tier("opus", "gpt-5.6-absent", false)];

    let swapped = catalog.substitute_unavailable_defaults(&mut tiers);

    assert!(swapped.is_empty());
    assert_eq!(tiers[0].model, "gpt-5.6-absent");
}

/// A default is never substituted onto a model a pin claims: tiers sharing an
/// id are one route, so the default's turns would be served as that account.
#[test]
fn a_default_is_not_substituted_onto_a_pinned_model() {
    let catalog = Catalog::parse(
        r#"{"data":[
            {"id":"gpt-5.6-terra","is_visible":true},
            {"id":"gpt-5.5","is_visible":true}
        ]}"#,
        SHIPPING,
    )
    .unwrap();
    let mut pinned = tier("opus", "gpt-5.6-terra", false);
    pinned.account = Some("spare".to_owned());
    let mut tiers = vec![pinned, tier("fable", "gpt-5.6-absent", true)];

    catalog.substitute_unavailable_defaults(&mut tiers);

    assert_eq!(tiers[1].model, "gpt-5.5");
}

/// An unreachable catalog substitutes nothing. Fetch failure is not evidence
/// that a model went away, and swapping on it would change the mapping every
/// time the network blinked.
#[test]
fn an_unavailable_catalog_substitutes_nothing() {
    let mut tiers = vec![tier("fable", "gpt-5.6-absent", true)];
    assert!(
        Catalog::fallback()
            .substitute_unavailable_defaults(&mut tiers)
            .is_empty()
    );
    assert_eq!(tiers[0].model, "gpt-5.6-absent");
}

// ---------------------------------------------------------------------------
// §8.2 — a catalog is fetched from the endpoint its credential belongs to.
// ---------------------------------------------------------------------------

/// A key's model list comes from the key endpoint, and a grant's from the
/// subscription one.
///
/// The endpoint used to be chosen once, when the daemon started, from whichever
/// account was selected then. Switching kinds afterwards refetched from the
/// endpoint the *previous* kind belonged to — sending a key to a host it was
/// never issued for, with the secret in the header. That is the crossing §8.2
/// says cannot happen.
#[tokio::test]
async fn a_catalog_is_fetched_from_the_endpoint_its_credential_belongs_to() {
    let subscription = recording_catalog().await;
    let key = recording_catalog().await;

    let source = proxenos::catalog::CatalogSource::new(
        Catalog::fallback(),
        subscription.0.clone(),
        key.0.clone(),
        "2.0.0",
        SHIPPING,
    );

    assert!(source.refresh(&subscription_auth("grant-token")).await);
    assert_eq!(subscription.1.lock().unwrap().len(), 1);
    assert_eq!(
        key.1.lock().unwrap().len(),
        0,
        "a grant asked the key endpoint"
    );

    assert!(
        source
            .refresh(&Authorization {
                account: None,
                kind: Kind::Key,
                provider: proxenos::auth::store::Provider::Codex,
                headers: vec![("authorization".to_owned(), "Bearer key-secret".to_owned())],
            })
            .await
    );
    assert_eq!(
        key.1.lock().unwrap().len(),
        1,
        "the key's list should come from the key endpoint"
    );
    assert_eq!(
        subscription.1.lock().unwrap().len(),
        1,
        "the key was sent to the subscription endpoint"
    );
}

/// Both endpoints are the translating provider's. An Anthropic credential,
/// a key or a grant, is never sent to either: the secret would leave for a
/// provider it does not belong to, whatever the fetch then answered.
#[tokio::test]
async fn an_anthropic_credential_is_never_sent_for_a_catalog() {
    let subscription = recording_catalog().await;
    let key = recording_catalog().await;
    let source = proxenos::catalog::CatalogSource::new(
        Catalog::fallback(),
        subscription.0.clone(),
        key.0.clone(),
        "2.0.0",
        SHIPPING,
    );

    for kind in [Kind::Key, Kind::Subscription] {
        let fetched = source
            .fetch_for(&Authorization {
                account: None,
                kind,
                provider: proxenos::auth::store::Provider::Anthropic,
                headers: vec![(
                    "authorization".to_owned(),
                    "Bearer anthropic-secret".to_owned(),
                )],
            })
            .await;
        assert!(fetched.is_none());
    }
    assert_eq!(subscription.1.lock().unwrap().len(), 0);
    assert_eq!(key.1.lock().unwrap().len(), 0);
}

// ---------------------------------------------------------------------------
// §7.1 — a stated model the catalog lacks marks its tier rather than stopping
// the daemon. One tier's model going away used to take every worker on the box
// with it.
// ---------------------------------------------------------------------------

/// The four tier names, as a mapping resolves them.
const ALL_TIERS: [&str; 4] = ["opus", "sonnet", "haiku", "fable"];

/// A stated model the catalog does not carry marks its tier and leaves the
/// rest alone.
///
/// The stated id is kept: the operator's decision is never overruled, and a
/// mark that replaced it would hide which model they asked for.
#[test]
fn a_stated_model_the_catalog_lacks_marks_its_tier_rather_than_refusing() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    let mut tiers = vec![
        tier("opus", "gpt-5.6-terra", false),
        tier("fable", "gpt-5.6-absent", false),
    ];

    let summary = catalog.mark_missing(&mut tiers, &ALL_TIERS);

    assert!(tiers[0].missing.is_none(), "a model the catalog has serves");
    assert_eq!(
        tiers[1].model, "gpt-5.6-absent",
        "the stated id is kept, not replaced"
    );
    let reason = tiers[1].missing.as_deref().expect("fable should be marked");
    assert!(reason.contains("fable"), "{reason}");
    assert!(reason.contains("gpt-5.6-absent"), "{reason}");
    assert!(
        reason.contains("gpt-5.6-terra"),
        "the reason names what is available: {reason}"
    );

    let summary = summary.expect("the caller needs one sentence to log");
    assert!(summary.message.contains("gpt-5.6-absent"), "{summary}");
}

/// Every tier missing is still not a refusal — the daemon starts, and the
/// operator can reload once the file is fixed.
#[test]
fn every_tier_missing_is_reported_without_refusing() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    let mut tiers: Vec<_> = ALL_TIERS
        .iter()
        .map(|name| tier(name, "gpt-5.6-absent", false))
        .collect();

    let summary = catalog
        .mark_missing(&mut tiers, &ALL_TIERS)
        .expect("something to say");

    assert!(tiers.iter().all(|tier| tier.missing.is_some()));
    // Deduplicated, the way the refusal always was: four tiers pointing at one
    // missing model is one problem.
    assert_eq!(summary.message.matches("gpt-5.6-absent").count(), 1);
}

/// A tier this catalog is not a menu for is never marked. A pinned entry
/// belongs to another account's list and a relayed one to another provider's,
/// and refusing its turns over this list would name a menu it was never
/// offered on.
#[test]
fn a_tier_this_catalog_does_not_speak_for_is_not_marked() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    let mut tiers = vec![tier("fable", "claude-opus-5", false)];

    assert!(catalog.mark_missing(&mut tiers, &["opus"]).is_none());
    assert!(tiers[0].missing.is_none());
}

/// An unreachable catalog marks nothing. Fetch failure is not evidence that a
/// model went away, and marking on it would refuse every turn the moment the
/// network blinked.
#[test]
fn an_unavailable_catalog_marks_nothing() {
    let mut tiers = vec![tier("fable", "gpt-5.6-absent", false)];

    assert!(
        Catalog::fallback()
            .mark_missing(&mut tiers, &ALL_TIERS)
            .is_none()
    );
    assert!(tiers[0].missing.is_none());
}

/// Marking again clears a tier whose model came back. This is what a reload
/// after fixing config.toml rests on.
#[test]
fn marking_again_clears_a_tier_the_catalog_now_carries() {
    let catalog = Catalog::parse(SAMPLE, SHIPPING).unwrap();
    let mut tiers = vec![tier("fable", "gpt-5.6-absent", false)];
    catalog.mark_missing(&mut tiers, &ALL_TIERS);
    assert!(tiers[0].missing.is_some());

    tiers[0].model = "gpt-5.6-terra".to_owned();
    assert!(catalog.mark_missing(&mut tiers, &ALL_TIERS).is_none());
    assert!(tiers[0].missing.is_none());
}

/// An empty catalog still explains itself, marking rather than refusing. This
/// is what a stale `client_version` looks like, and the reason has to say so
/// on every tier it marks.
#[test]
fn an_empty_catalog_explains_itself_when_it_marks() {
    let catalog = Catalog::parse(r#"{"data":[]}"#, SHIPPING).unwrap();
    let mut tiers = vec![tier("fable", "gpt-5.6-luna", false)];

    catalog.mark_missing(&mut tiers, &ALL_TIERS);

    let reason = tiers[0].missing.as_deref().expect("marked");
    assert!(reason.contains("client_version"), "{reason}");
}

/// §2.1 — only the models measured to place `instructions` after `input`
/// carry the system prompt as a `developer` item. The shipped defaults keep
/// `instructions`, which they cache.
#[test]
fn only_the_measured_models_carry_the_system_prompt_in_input() {
    assert!(proxenos::catalog::system_as_developer("gpt-6.2-sol"));
    assert!(proxenos::catalog::system_as_developer("gpt-6.2-astra"));
    assert!(proxenos::catalog::system_as_developer("gpt-6.3-astra"));
    for model in ["gpt-6.1-sol", "gpt-6-astra", "gpt-6.1-terra", "gpt-6-luna"] {
        assert!(!proxenos::catalog::system_as_developer(model), "{model}");
    }
}
