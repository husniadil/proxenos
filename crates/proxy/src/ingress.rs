//! `docs/api.md` §1 — the Anthropic Messages surface.
//!
//! The daemon binds loopback and authenticates nothing there: every caller
//! reaching that listener is already a local process running as the user. Told
//! to bind a reachable address, it opens that as a SECOND door — same state,
//! same router, plus `require_token` — and leaves the loopback one exactly as
//! it was. `Door` and `serving_router` below.

use crate::error::ProxyError;
use crate::upstream::Transport;
use axum::Json;
use axum::Router;
use axum::body::Body;
use axum::extract::DefaultBodyLimit;
use axum::extract::State;
use axum::http::HeaderValue;
use axum::http::StatusCode;
use axum::http::header;
use axum::response::IntoResponse;
use axum::response::Response;
use axum::routing::get;
use axum::routing::post;
use futures::StreamExt;
use futures::stream;
use proxenos_core::anthropic::MessagesRequest;
use proxenos_core::sse::encode_frame;
use proxenos_core::translate::ResponseOptions;
use proxenos_core::translate::ResponseTranslator;
use proxenos_core::translate::TranslateOptions;
use proxenos_core::translate::discovered_tool_names;
use proxenos_core::translate::translate_request;
use serde_json::Value;
use std::sync::Arc;

/// How a session's transport binding is built.
///
/// A factory rather than a transport, because the binding is per conversation:
/// latching, the pooled connection, and the previous response id all belong to
/// one conversation and must not be shared between two.
/// Builds the conduit for one conversation. Takes the session id because the
/// conduit carries it on every turn as the prompt cache scope (§2.7).
pub type ConduitFactory =
    Arc<dyn Fn(String) -> Arc<crate::upstream::conduit::Conduit> + Send + Sync>;

#[derive(Clone)]
pub struct AppState {
    /// §2.7 — the tier mapping and the operator's ceiling on reasoning effort,
    /// read together. Shared with the control socket, which can move both on a
    /// running daemon; a reader takes a snapshot, so a turn keeps the policy it
    /// started with.
    pub policy: Arc<crate::policy::Policy>,
    /// §7.2 — what the mapped models can actually hold.
    pub catalog: Arc<crate::catalog::CatalogSource>,
    /// Used when no factory is supplied — a single stateless transport, which
    /// is what the probes and most tests want.
    pub transport: Arc<dyn Transport>,
    /// Present in the running daemon. Its absence is what makes a test able to
    /// drive one fixed transport.
    pub conduits: Option<ConduitFactory>,
    /// Where captures are written. Always present: §5.4 records every empty
    /// stream regardless of whether capture was asked for, because an empty
    /// stream is always a defect and is otherwise invisible.
    pub recorder: Option<crate::recorder::Recorder>,
    /// Which captures are on, shared with the control socket so `record.start`
    /// changes what a running daemon does rather than reporting that it did.
    pub capture: Arc<crate::recorder::Switches>,
    /// The latest quota snapshot the backend volunteered, for whoever asks
    /// between turns.
    pub usage: Arc<crate::usage::UsageStore>,
    /// What the backend last said about a credential it refused, per account.
    ///
    /// Shared with the control socket, because the turn that learns it is not
    /// the thing that reports it: a refusal arrives on somebody's turn and is
    /// read by whoever asks afterwards (§8.4).
    pub refusals: Arc<crate::auth::refusals::Refusals>,
    /// §2.1 — what the proxy puts around the client's system prompt.
    pub instructions: Arc<crate::config::InstructionsConfig>,
    /// Per-conversation state: calibration, discovered tools, and the baseline
    /// the incremental path will use.
    pub sessions: Arc<crate::session::SessionStore>,
    /// §9 — where a turn belonging to the second provider goes.
    ///
    /// `None` in a daemon configured for one provider, which is every daemon
    /// until an account for the other is stored. Absent rather than a
    /// transport that refuses, because the routing decision is made before
    /// there is a request to refuse.
    pub relay: Option<Arc<crate::upstream::relay::Relay>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelMapping {
    pub requested: String,
    pub upstream: String,
    /// The account this tier's turns authenticate as, where the entry pinned
    /// one (`proxy-behavior.md` §7.1). `None` is the serving account, which is
    /// what every unpinned tier has always meant.
    ///
    /// Carried here rather than looked up beside the mapping because this
    /// table is the only thing a turn resolves against: an account left out of
    /// it reaches the transport as no account at all, and the turn is served
    /// by whoever happens to be selected.
    pub account: Option<String>,
    /// Why a turn on this tier cannot be served, where the catalog says it
    /// cannot (`proxy-behavior.md` §7.1).
    ///
    /// Carried on the routing table rather than looked up beside it for the
    /// same reason the account is: this table is the only thing a turn
    /// resolves against, and a refusal that needed a second lookup could
    /// disagree with the model the turn was already being prepared for.
    pub missing: Option<String>,
}

pub fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/messages", post(messages))
        .route("/v1/messages/count_tokens", post(count_tokens))
        .route("/v1/models", get(models))
        .fallback(not_found)
        // No size ceiling on a turn. The body extractor defaults to 2 MB, and a
        // real client's turn — a full system prompt and a large tool set — runs
        // well past that. The refusal was worse than the size: a plain-text 413
        // from the extractor is not an Anthropic error shape, so the client read
        // it as a retryable failure and looped on it, the turn never reaching
        // the backend. The backend's own limit is the real one; the sender is
        // the user's own client on this machine, or one that got past the
        // remote door's token (§6).
        .layer(DefaultBodyLimit::disable())
        .with_state(state)
}

async fn not_found() -> Response {
    ProxyError::not_found("unknown endpoint").into_response()
}

/// Which door a router is built for (`api.md` §1).
///
/// **The token is a property of the door, not of the peer.** A daemon told to
/// bind a reachable address opens two listeners over one state, and which one
/// a request arrived on is what decides whether it needs a token — never the
/// address the request appears to come from. Keying on the peer would be
/// untestable from a single machine, and would be wrong the moment anything
/// stood in front of the daemon: behind a reverse proxy every request is
/// loopback, so a peer-keyed exemption exempts the whole internet.
pub enum Door {
    /// `127.0.0.1` — every caller reaching this listener is already a local
    /// process running as the user, so nothing is asked of it. Always open,
    /// token configured or not: turning the token on used to shut the daemon's
    /// own machine out, because every local session's `ANTHROPIC_BASE_URL` is
    /// this address and a local launch has no token to present.
    Loopback,
    /// A stated address, reachable from other machines. Every request must
    /// carry the token.
    ///
    /// The token is held here rather than beside the door, so a remote door
    /// **cannot be constructed without one**. The invariant that made the
    /// startup refusal necessary is the same one, and this is where the type
    /// system can hold it.
    Remote { token: String },
}

/// What the daemon's own router carries beyond the turn surface.
///
/// One value rather than two arguments, so a caller cannot build a router that
/// exposes the control vocabulary and forgets which door it is on: both halves
/// of the posture arrive together or not at all.
pub struct Access {
    /// Which door this router answers on, and — for the remote one — the token
    /// it demands.
    pub door: Door,
    /// The §3 vocabulary, served over HTTP at `POST /control`. `None` leaves
    /// the endpoint absent, which is what a probe or a test wants.
    ///
    /// Served on **both** doors, guarded on the remote one by the same layer
    /// the turn surface is: `proxenos status` has to keep working on the
    /// daemon's own machine, and it has no token to present there.
    pub control: Option<crate::control::handler::ControlState>,
}

/// One door's router: the turn surface, the control endpoint, and — on the
/// remote door — the token guard over both.
///
/// Called once per door, over one shared `AppState` and one shared
/// `ControlState`. Both are cheap clones of `Arc`s, so the two doors are two
/// ways into one daemon rather than two daemons that happen to agree.
///
/// `router` stays as it is — it is what the probes and the ingress tests want,
/// and neither has a door or a control state to give.
pub fn serving_router(state: AppState, access: Access) -> Router {
    let mut router = router(state);
    if let Some(control) = access.control {
        router = router.merge(
            Router::new()
                .route("/control", post(control_over_http))
                .with_state(control),
        );
    }

    match access.door {
        Door::Loopback => router.layer(axum::middleware::from_fn(refuse_a_page)),
        Door::Remote { token } => router.layer(axum::middleware::from_fn_with_state(
            std::sync::Arc::<str>::from(token),
            require_token,
        )),
    }
}

/// Refuse a request that does not carry the daemon's token (`api.md` §1).
///
/// In the Anthropic error shape, like every other refusal here (§1.1): the
/// client's own retry logic reads this body, and a bare 401 from a middleware
/// is not something it can act on.
async fn require_token(
    State(token): State<std::sync::Arc<str>>,
    request: axum::extract::Request,
    next: axum::middleware::Next,
) -> Response {
    let presented = request
        .headers()
        .get(header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(parse_tags)
        .and_then(|tags| tags.token);

    match presented {
        Some(presented) if constant_time_eq(presented.as_bytes(), token.as_bytes()) => {
            next.run(request).await
        }
        // One sentence for both, on purpose: telling a caller whether the
        // token was absent or merely wrong is telling them where to look next.
        _ => ProxyError::authentication(
            "this daemon requires a token. Send it in `ANTHROPIC_AUTH_TOKEN` as \
             `proxenos-token:<secret>`, or set `PROXENOS_TOKEN` for the CLI.",
        )
        .into_response(),
    }
}

/// Refuse, at the loopback door, a request a browser made on a web page's
/// behalf.
///
/// That door authenticates nothing because every caller is a local process
/// running as the user, and a browser is one — acting for whatever page it
/// has open. A `text/plain` POST crosses origins with no preflight, so a page
/// could otherwise stop the daemon or move serving to another account. A
/// browser names the page it acts for (`Origin`, `Sec-Fetch-Site`); the client
/// and the CLI never do. A page that rebinds its own name to 127.0.0.1 is
/// same-origin to itself and arrives under its own name, so the host must be
/// one loopback answers to.
async fn refuse_a_page(request: axum::extract::Request, next: axum::middleware::Next) -> Response {
    let headers = request.headers();
    let from_a_page = headers.contains_key(header::ORIGIN)
        || headers
            .get("sec-fetch-site")
            .is_some_and(|site| site.as_bytes() != b"none");
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .map(|host| match host.rsplit_once(':') {
            Some((name, port)) if port.bytes().all(|b| b.is_ascii_digit()) => name,
            _ => host,
        });
    let loopback_host = host.is_none_or(|name| {
        name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "[::1]"
    });
    if from_a_page || !loopback_host {
        return ProxyError::authentication(
            "the loopback door answers local programs, not web pages or other hosts. \
             Reach this daemon from elsewhere through its `listen` address and token.",
        )
        .into_response();
    }
    next.run(request).await
}

/// Compare two secrets without leaking where they first differ.
///
/// Short-circuiting on the first differing byte turns a comparison into an
/// oracle: a caller that can time it recovers the token one byte at a time.
/// The length difference is unavoidable and is not the interesting half.
fn constant_time_eq(left: &[u8], right: &[u8]) -> bool {
    if left.len() != right.len() {
        return false;
    }
    left.iter()
        .zip(right)
        .fold(0_u8, |differences, (left, right)| {
            differences | (left ^ right)
        })
        == 0
}

/// `docs/api.md` §3 — the control vocabulary, over HTTP.
///
/// One request per body rather than the socket's line framing, because HTTP
/// already frames it. Everything below that is the same call: the same
/// `answer`, the same dispatch, the same JSON-RPC response — so a method
/// cannot behave one way here and another over the socket.
///
/// A JSON-RPC-level failure is still a 200 carrying an `error` member, which
/// is what the protocol says and what the socket does. The status codes this
/// endpoint uses are about reaching it at all.
///
/// **It reads nothing about who is calling.** It once checked the peer address
/// and refused a non-loopback caller on a daemon with no token; with two doors
/// that check answers the wrong question — the loopback door of a *tokened*
/// daemon is legitimately open and would have failed it — and the right
/// question is already answered by which listener the request arrived on. A
/// peer check left in beside a door check is an invitation to reason from the
/// wrong one.
async fn control_over_http(
    State(state): State<crate::control::handler::ControlState>,
    request: axum::extract::Request,
) -> Response {
    let body = match axum::body::to_bytes(request.into_body(), usize::MAX).await {
        Ok(body) => body,
        Err(error) => {
            return ProxyError::invalid_request(format!(
                "could not read the request body: {error}"
            ))
            .into_response();
        }
    };
    let line = String::from_utf8_lossy(&body);
    let answer = crate::control::answer(&state, &line).await;
    if !state.shutdown.requested() {
        return Json(answer).into_response();
    }

    // A stop asked for over HTTP, released only once the answer has gone,
    // the order the socket keeps. The body holds the release and lets go of it
    // when the server drops the body, which it does once it has taken the
    // last byte, in the same poll that flushes it. Nothing released it here
    // before, so a stop over HTTP answered `stopping` and the daemon kept
    // running until the next socket request happened to release it.
    let release = ReleaseWhenSent(Arc::clone(&state.shutdown));
    let body = bytes::Bytes::from(serde_json::to_vec(&answer).unwrap_or_default());
    let stream = stream::iter([Ok::<_, std::convert::Infallible>(body)]).map(move |chunk| {
        let _held = &release;
        chunk
    });
    (
        [
            (header::CONTENT_TYPE, "application/json"),
            (header::CONNECTION, "close"),
        ],
        Body::from_stream(stream),
    )
        .into_response()
}

/// Releases a requested stop when dropped. See `control_over_http`.
struct ReleaseWhenSent(Arc<crate::daemon::Shutdown>);

impl Drop for ReleaseWhenSent {
    fn drop(&mut self) {
        self.0.release();
    }
}

/// The mapped models, in the Anthropic list shape.
async fn models(State(state): State<AppState>) -> Response {
    let policy = state.policy.get();
    let data: Vec<Value> = policy
        .models()
        .iter()
        .map(|mapping| {
            serde_json::json!({
                "id": mapping.upstream,
                "display_name": mapping.upstream,
                "type": "model",
            })
        })
        .collect();

    Json(serde_json::json!({ "data": data })).into_response()
}

/// Pre-flight sizing. Returns an estimate, and says so in `docs/api.md` §5.
///
/// It is answered by the conversation's own estimator where the conversation is
/// known, so a session that has learned what upstream charges answers with that
/// knowledge. A fresh estimator per call would leave `count_tokens` permanently
/// uncalibrated no matter how long the session had run — which is not what §5
/// says, and not what a caller sizing a request would expect.
///
/// Sizing is read-only: a conversation the store does not know is answered from
/// a fresh estimator rather than entered into it. An entry made here would never
/// advance its baseline, an empty baseline extends into anything (§3.1), and at
/// capacity it would evict a conversation that is actually running.
async fn count_tokens(
    State(state): State<AppState>,
    body: Result<Json<MessagesRequest>, axum::extract::rejection::JsonRejection>,
) -> Response {
    let Json(request) = match body {
        Ok(body) => body,
        Err(rejection) => {
            return ProxyError::invalid_request(rejection.body_text()).into_response();
        }
    };

    let probe = translate_request(&request, &TranslateOptions::default());
    let estimate = match state.sessions.lookup(&probe.input, &request.model) {
        Some(session) => session
            .estimator
            .estimate_sending(&request, &session.discovered()),
        None => crate::estimate::estimate_input_tokens(&request),
    };

    Json(serde_json::json!({ "input_tokens": estimate })).into_response()
}

/// Just enough of a request to route it.
///
/// The relay forwards the body it was given, so nothing on that path may
/// re-serialize it — which means the routing decision has to be made from the
/// raw bytes, before the request is parsed into anything.
#[derive(serde::Deserialize)]
struct Routed {
    model: String,
}

/// What an account-tagged launch puts in front of the account name, in the
/// auth token value the client already sends (`api.md` §2.3).
///
/// The value is otherwise ignored by design, which is what makes it a channel
/// a launch can use without the client's argv or the wire gaining a secret:
/// the tag carries a *name*, and the credential it resolves to never leaves
/// this daemon.
pub const ACCOUNT_TAG: &str = "proxenos-account:";

/// What a caller puts in front of the daemon's token, in the same value
/// (`api.md` §1).
///
/// The token and the account tag share one header because the client only
/// offers one: `ANTHROPIC_AUTH_TOKEN` is what Claude Code sends and there is
/// no second field to put either in. Both are prefixed, and a value carrying
/// a token is read as **whitespace-separated parts** —
/// `proxenos-token:<secret> proxenos-account:<name>`, in either order.
pub const TOKEN_TAG: &str = "proxenos-token:";

/// What a caller's auth-token value says.
///
/// Everything here is optional: the value is ignored by design on a loopback
/// daemon with no token, which is what makes it a channel a launch can use
/// without the wire gaining a secret.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Tags {
    /// The daemon's own token, where the value carried one.
    pub token: Option<String>,
    /// The stored account this session's turns are made as.
    pub account: Option<String>,
}

/// Read the tags out of one auth-token value.
///
/// **A value with no token part is read exactly as it was before tokens
/// existed**: the whole string, tag prefix stripped, is the account name. That
/// is not tidiness — an account name may hold a space, and splitting a value
/// that was never multi-part would silently truncate it. Only a value that
/// announces a token is parsed as parts.
#[must_use]
pub fn parse_tags(value: &str) -> Tags {
    let value = value.strip_prefix("Bearer ").unwrap_or(value);

    if !value
        .split_whitespace()
        .any(|part| part.starts_with(TOKEN_TAG))
    {
        return Tags {
            token: None,
            account: value.strip_prefix(ACCOUNT_TAG).map(str::to_owned),
        };
    }

    // The token is one word. The account runs from its tag to the token's
    // part or to the end, in whichever order the two came: split on
    // whitespace, a name holding a space kept its first word, and the turn was
    // made as another account or refused as naming none.
    let mut tags = Tags::default();
    for part in value.split_whitespace() {
        if let Some(token) = part.strip_prefix(TOKEN_TAG) {
            tags.token = Some(token.to_owned());
        }
    }
    let account_at = if value.starts_with(ACCOUNT_TAG) {
        Some(0)
    } else {
        value
            .find(&format!(" {ACCOUNT_TAG}"))
            .map(|at| at.saturating_add(1))
    };
    if let Some(after) = account_at.and_then(|at| value.get(at.saturating_add(ACCOUNT_TAG.len())..))
    {
        let end = after.find(&format!(" {TOKEN_TAG}")).unwrap_or(after.len());
        tags.account = after.get(..end).map(str::to_owned);
    }
    tags
}

/// The value to put in `ANTHROPIC_AUTH_TOKEN` for a launch.
///
/// One place builds it, so the launcher and the parser cannot disagree about
/// the separator. `None` for both is the word the client needs and this daemon
/// ignores.
#[must_use]
pub fn auth_token_value(token: Option<&str>, account: Option<&str>) -> String {
    let mut parts = Vec::new();
    if let Some(token) = token {
        parts.push(format!("{TOKEN_TAG}{token}"));
    }
    if let Some(account) = account {
        parts.push(format!("{ACCOUNT_TAG}{account}"));
    }
    if parts.is_empty() {
        return "unused".to_owned();
    }
    parts.join(" ")
}

/// The mapping a request's model names: a tier by its name, else the id a
/// tier resolves to.
///
/// A client is handed the routing table's ids at launch (`/v1/models`), and
/// a newer client resolves a tier name to that id before sending, so the body
/// carries `gpt-…` where it once carried `sonnet`. The tier that owns the id
/// still decides who pays: without this, a pinned tier's id on a daemon whose
/// serving account relays was relayed as the serving account, to a provider
/// that had never heard of it. Two tiers of the first provider sharing an id
/// is ordinary; the first decides, as it always has for the translating path.
fn mapping_for<'a>(mappings: &'a [ModelMapping], model: &str) -> Option<&'a ModelMapping> {
    mappings
        .iter()
        .find(|mapping| mapping.requested == model)
        .or_else(|| mappings.iter().find(|mapping| mapping.upstream == model))
}

/// The tags one request carried.
fn tags_of(headers: &axum::http::HeaderMap) -> Tags {
    headers
        .get(axum::http::header::AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .map(parse_tags)
        .unwrap_or_default()
}

/// The account a launch tagged this turn with, if it tagged one.
fn tagged_account(headers: &axum::http::HeaderMap) -> Option<String> {
    tags_of(headers).account
}

async fn messages(
    State(state): State<AppState>,
    // Read for the ingress capture, and relayed as sent on the §9 path.
    // Routing never depends on a header.
    headers: axum::http::HeaderMap,
    // The query string, relayed as sent on the §9 path — `?beta=true` is
    // observed live. Routing never depends on it either.
    uri: axum::http::Uri,
    body: axum::body::Bytes,
) -> Response {
    // One snapshot for the whole turn. Taken before anything is translated, so
    // a mapping set mid-turn cannot move the model this request is already
    // being prepared for.
    let policy = state.policy.get();

    // §2.3 — the account an `exec --account` launch tagged this session with.
    // It is the launch's word on who pays, so it outranks the mapping's pins
    // on both paths: relay when the named account is on the second provider,
    // translate as it otherwise.
    let tagged = tagged_account(&headers);

    // §9.1 — routed before it is parsed. A body that does not even carry a
    // model falls through to the parse below, which is what states what is
    // wrong with it.
    if let Some(relay) = &state.relay
        && let Ok(routed) = serde_json::from_slice::<Routed>(&body)
    {
        let account = if let Some(tag) = &tagged {
            // The mapping's claims are not consulted for a tagged turn: `None`
            // here is a tag on the first provider, which falls through to the
            // translating path and authenticates as that account there. A name
            // the store does not hold is refused now, before the turn spends
            // anything, as whoever typed the launch flag would want to hear it.
            match relay.relaying_account(Some(tag)) {
                Ok(Some(name)) => Some(name),
                Ok(None) => match relay.holds(tag) {
                    Ok(true) => None,
                    Ok(false) => {
                        return ProxyError::authentication(format!(
                            "`{tag}` names no stored account; `proxenos accounts` \
                                 lists what this daemon holds"
                        ))
                        .into_response();
                    }
                    Err(error) => return error.into_response(),
                },
                Err(error) => return error.into_response(),
            }
        } else {
            let claimed = match relay.account_for(&routed.model, policy.models()) {
                Ok(claimed) => claimed,
                Err(error) => return error.into_response(),
            };

            // §9.1 — an id no relayed mapping claims still relays when the account
            // that would otherwise authenticate its translation is on the second
            // provider. Translating it would spend that credential against the
            // first provider's backend — a key leaking to an endpoint it was never
            // stored for. Relayed, the credential travels only to its own
            // provider, and that provider judges the id, which is the only
            // authoritative answer to whether it is served. A launch-time model
            // override rides on this: any id the account's subscription serves
            // works without a mapping edit.
            match claimed {
                Some(account) => Some(account),
                None => {
                    let pinned = mapping_for(policy.models(), &routed.model)
                        .and_then(|mapping| mapping.account.clone());
                    match relay.relaying_account(pinned.as_deref()) {
                        Ok(name) => name,
                        Err(error) => return error.into_response(),
                    }
                }
            }
        };

        if let Some(account) = account {
            // The id the *client* asked for, which on this path is the id
            // the backend sees: nothing here rewrites the model (§9). A
            // status line reads the client's own id, and the mapping alone
            // cannot answer it — a client is handed final ids at launch
            // and sends them for the session's life, so a tier remapped
            // mid-run leaves the mapping naming an id no running session
            // sends.
            state.usage.record_model(&routed.model);

            // Ingress capture, before anything leaves. Verbatim, for the
            // same reason the relay itself is: a capture rebuilt from this
            // proxy's own types would lose every field they do not model,
            // and a fixture that is not what the client sent is not a
            // fixture. Recording never fails a turn, so a body that cannot
            // be held as raw JSON is simply not captured.
            if state.capture.ingress()
                && let Some(recorder) = &state.recorder
                && let Ok(raw) = serde_json::from_slice::<&serde_json::value::RawValue>(&body)
            {
                recorder.record(
                    crate::recorder::Mode::Ingress,
                    raw,
                    crate::recorder::presentable_headers(&headers),
                    Vec::new(),
                    "Captured from a live client on the relay path (§9). The request is \
                         the bytes that were relayed, not a re-encoding of them. No \
                         credentials were involved: this is what the client sent, not what \
                         the backend replied.",
                );
            }

            return match relay.forward(&account, &headers, uri.query(), body).await {
                Ok(response) => {
                    // §8.4 — the relay hands the backend's status straight to
                    // the client, so a refused credential is a response rather
                    // than an error here. It is the only thing that can say a
                    // profile needs signing in again on a provider whose
                    // profile records no expiry, and nothing else on this path
                    // would notice it going by.
                    note_credential(&state, Some(&account), response.status(), || {
                        format!(
                            "the backend answered {} for this account's credential",
                            response.status()
                        )
                    });
                    // §9.4 — the second provider states quota in the headers of
                    // every turn, and for a subscription token that is the only
                    // place it states one. Read here rather than polled: it
                    // rode a turn already being made, and it is filed under the
                    // account that made it rather than whichever one is serving
                    // when someone later asks.
                    if let Some(snapshot) = crate::usage::Snapshot::from_headers(response.headers())
                    {
                        state.usage.record_for(
                            Some(&account),
                            &snapshot,
                            crate::usage::Source::Turn,
                        );
                    }
                    response
                }
                Err(error) => error.into_response(),
            };
        }
    }

    // §2.3 — from here on, the mapping is the tagged account's.
    //
    // The tag decides who serves the session, and a tier mapping is a
    // statement about one account's menu (§7.0): translated on the selection's
    // instead, a tagged turn asks that account's own credential for a model
    // stated for somebody else. Resolved after the relay block rather than
    // before it, so a relayed turn stays the bytes the client sent (§9) and
    // cannot be refused over a mapping it never consults.
    let policy = match state.policy.snapshot_for(&policy, tagged.as_deref()) {
        Ok(policy) => policy,
        Err(error) => return error.into_response(),
    };

    let Json(request) = match Json::<MessagesRequest>::from_bytes(&body) {
        Ok(body) => body,
        Err(rejection) => {
            return ProxyError::invalid_request(rejection.body_text()).into_response();
        }
    };

    let routed = mapping_for(policy.models(), &request.model);

    // §7.1 — a tier the catalog cannot serve is refused here, one turn at a
    // time, rather than at the daemon's start. Starting is what the other
    // three tiers and every worker on the box depend on; this turn is the only
    // thing that actually needs the model that went away, and it is told so in
    // the sentence the start used to refuse with.
    if let Some(reason) = routed.and_then(|mapping| mapping.missing.as_deref()) {
        return ProxyError::invalid_request(reason.to_owned()).into_response();
    }

    let upstream_model = routed.map(|mapping| mapping.upstream.clone());
    // §7.1 — the account this tier's turns are made as, where the entry pinned
    // one. Taken from the same snapshot as the model, so a turn cannot be
    // translated for one tier's model and authenticated as another's account.
    // A launch tag outranks the pin (§2.3): it is this session's word on who
    // pays, and a name the store does not hold is refused downstream rather
    // than silently served as anyone else.
    let account = tagged.or_else(|| routed.and_then(|mapping| mapping.account.clone()));

    // A turn past this point translates as an account on the first provider:
    // the block above already relayed every turn whose authenticating account
    // is on the second, so nothing here can spend a credential against a
    // backend it was not stored for.

    // Translated once with no session knowledge, purely to derive the item
    // sequence this conversation is identified by (§3.1).
    let probe = translate_request(&request, &TranslateOptions::default());
    let session = state.sessions.resolve(
        &probe.input,
        &crate::session::Scope {
            requested: request.model.clone(),
            model: upstream_model
                .clone()
                .unwrap_or_else(|| request.model.clone()),
            account: account.clone(),
        },
    );
    session.record_discovered(discovered_tool_names(&request));

    // §2.7 — the ceiling is the operator's, capped again by what this model
    // will actually accept.
    //
    // The client asks for a tier, not a model, so it cannot know that the model
    // behind it stops at `xhigh` while another goes to `max`. Forwarding an
    // effort the model does not support fails the turn for a reason the client
    // could not have anticipated or fixed.
    // One catalog for the whole turn. Taking it twice could straddle a switch
    // and cap an effort against a model from a list the other half of this
    // function never saw.
    let catalog = state.catalog.current();

    let catalog_entry = policy
        .models()
        .iter()
        .find(|mapping| mapping.requested == request.model)
        .map(|mapping| mapping.upstream.as_str())
        .or(Some(request.model.as_str()))
        .and_then(|model| catalog.get(model));

    let supported_efforts = catalog_entry
        .map(crate::catalog::Model::supported_efforts)
        .unwrap_or_default();

    let model_ceiling = policy
        .models()
        .iter()
        .find(|mapping| mapping.requested == request.model)
        .map(|mapping| mapping.upstream.as_str())
        .or(Some(request.model.as_str()))
        .and_then(|model| catalog.get(model))
        .and_then(crate::catalog::Model::highest_effort);

    // The ceiling also applies to a request that names no effort, so only the
    // operator's may stand alone. The model's caps theirs, and a request's own
    // effort is held to the model by `supported_efforts`. Standing alone it sent
    // every such request at the model's maximum, where with neither the field
    // is left out and the backend's default applies.
    let effort_ceiling = match (policy.effort_ceiling(), model_ceiling) {
        (Some(operator), Some(model)) => Some(operator.min(model)),
        (Some(operator), None) => Some(operator),
        (None, _) => None,
    };

    // Derived from the model that will answer, not the tier that was asked
    // for: the tier is a name the client chose and the model is what is
    // actually reading the prompt.
    let answering = upstream_model
        .clone()
        .unwrap_or_else(|| request.model.clone());

    let options = TranslateOptions {
        supported_efforts,
        instructions_lead: state.instructions.lead(&answering),
        instructions_budget: state.instructions.budget().map(str::to_owned),
        instructions_trailer: state.instructions.trailer(),
        system_as_developer: crate::catalog::system_as_developer(&answering),
        model: upstream_model,
        discovered_tools: session.discovered(),
        prompt_cache_key: Some(session.cache_key.clone()),
        effort_ceiling,
    };
    let mut translated = translate_request(&request, &options);

    // Which tier a turn arrived on is otherwise invisible, and it is the only
    // way to see that a secondary conversation — the client's own summarization
    // and search-refinement calls — really did route to the cheap tier rather
    // than the one the user is watching.
    tracing::debug!(
        requested = %request.model,
        upstream = %translated.model,
        "routing a turn"
    );

    // The id the *client* asked for, not the one it maps to: a status line reads
    // the client's own id, so that is the only one it can be recognized by.
    state.usage.record_model(&request.model);

    // What the conversation contained *before* this turn. The delta is computed
    // against this, and it has to be taken before the baseline moves.
    let (baseline_before_turn, previous_request, previous_response_id) = session.snapshot();

    // §3.3 — put back what the client could not replay.
    //
    // The server returns reasoning items the client never receives and could
    // never send again. Left out, the conversation the backend sees loses the
    // model's own reasoning every turn — and the replay stops matching the
    // baseline at that position, so every later turn is a full send.
    if let Some(reconciled) = baseline_before_turn.reconcile(&translated.input) {
        translated.input = reconciled.input;
    }

    // A brand-new session claims its conversation immediately, so a concurrent
    // request cannot match its empty baseline and join a conversation it has
    // nothing to do with. A session that has already completed a turn is left
    // alone until this one completes too — see `seed_if_unconfirmed`.
    session.seed_if_unconfirmed(&translated.input);

    // Ingress capture happens here, before anything is sent. It needs no
    // credentials because nothing upstream is involved yet.
    if state.capture.ingress()
        && let Some(recorder) = &state.recorder
        && let Ok(raw) = serde_json::to_value(&request)
    {
        recorder.record(
            crate::recorder::Mode::Ingress,
            &raw,
            crate::recorder::presentable_headers(&headers),
            Vec::new(),
            "Captured from a live client before translation. No credentials were \
             involved: this is what the client sent, not what the backend replied.",
        );
    }

    // §6.2 — the estimate carried in `message_start`, corrected by everything
    // this conversation has already learned.
    let (raw_estimate, estimate) = session
        .estimator
        .sizing_sending(&request, &session.discovered());

    // §7.2 — refuse a request the model cannot hold, before it is sent.
    //
    // Checking after the send would spend the request to learn what the
    // catalog already said, and return an opaque upstream rejection instead of
    // a sentence naming the limit.
    //
    // Only where the window is known. A model the catalog said nothing about is
    // unknown, not unlimited, and guessing one would refuse requests that would
    // have worked.
    if let Some(window) = catalog
        .get(&translated.model)
        .and_then(crate::catalog::Model::effective_window)
        && estimate > window
    {
        return ProxyError::invalid_request(format!(
            "this request is about {estimate} tokens, and `{}` holds about {window}. \
             Shorten the conversation or start a new one.",
            translated.model
        ))
        .into_response();
    }

    let events = match &state.conduits {
        Some(factory) => {
            let factory = Arc::clone(factory);
            let session_id = session.cache_key.clone();
            let conduit = session.conduit(move || factory(session_id)).await;
            match conduit
                .send(
                    &translated,
                    &baseline_before_turn,
                    previous_request.as_ref(),
                    previous_response_id.as_deref(),
                    account.as_deref(),
                )
                .await
            {
                Ok((events, _sent)) => {
                    state.refusals.clear(account.as_deref());
                    events
                }
                Err(error) => {
                    note_error(&state, account.as_deref(), &error);
                    return error.into_response();
                }
            }
        }
        None => match state
            .transport
            .stream(
                &translated.on_the_wire(false),
                Some(&session.cache_key),
                account.as_deref(),
            )
            .await
        {
            Ok(events) => {
                state.refusals.clear(account.as_deref());
                events
            }
            // Nothing has been written yet, so this can still be a status.
            Err(error) => {
                note_error(&state, account.as_deref(), &error);
                return error.into_response();
            }
        },
    };

    // An upstream refusal arriving before the response begins is not a
    // mid-stream failure. Nothing has been written to the client yet, so it can
    // still be a status — and it must be: a 200 whose body is one error frame
    // and no `message_start` is not a message the client can read, and it
    // reports it as an empty or malformed response rather than as the refusal
    // it is.
    //
    // Not just the first event. The backend opens a stream with a quota
    // snapshot and its own metadata before saying anything about the response,
    // so the refusal is the first event that *speaks to the outcome* rather
    // than the first event on the wire.
    let mut rate_limit_headers: Vec<(&'static str, String)> = Vec::new();
    let Peeked {
        seen: preamble,
        rest: events,
        ended,
    } = peek_preamble(events, PREAMBLE_WAIT).await;
    for event in &preamble {
        // A transport failure here is as early as a refusal event, and as
        // unreadable when framed behind a 200.
        let payload = match event {
            Ok(payload) => payload,
            Err(error) => {
                note_error(&state, account.as_deref(), error);
                return error.clone().into_response();
            }
        };
        if let Some(error) = upstream_refusal(payload) {
            note_error(&state, account.as_deref(), &error);
            return error.into_response();
        }
    }
    // The stream ended within the peek, every event preamble: it ended before
    // the response started. Streamed on, it would be a 200 with no frames at
    // all. A peek the wait cut short is not an end, and is streamed on.
    if ended
        && preamble.iter().all(|event| {
            event
                .as_ref()
                .is_ok_and(|payload| is_preamble_event(payload))
        })
    {
        let error = ProxyError::overloaded(
            "the backend ended the stream before the response started".to_owned(),
        );
        note_error(&state, account.as_deref(), &error);
        return error.into_response();
    }

    // The same preamble carries what quota is left, which is why it is read
    // here rather than during the stream: response headers are gone by then.
    if let Some(snapshot) = preamble
        .iter()
        .flatten()
        .find_map(|payload| crate::usage::Snapshot::parse(payload))
    {
        // §8.3 — filed under the account this turn was served as: the pin
        // where the tier named one, and the serving account otherwise. A
        // single latest figure would report the cheap tier's account as the
        // one being asked about.
        state
            .usage
            .record_for(account.as_deref(), &snapshot, crate::usage::Source::Turn);
        rate_limit_headers = snapshot.headers();
    }

    let events = futures::stream::iter(preamble).chain(events).boxed();

    let translator = ResponseTranslator::new(ResponseOptions {
        message_id: format!("msg_{}", uuid::Uuid::new_v4().simple()),
        // The client matches this against the model it asked for, not against
        // the upstream id it was mapped to.
        model: request.model.clone(),
        estimated_input_tokens: estimate,
    });

    let empty_stream_watch = state
        .recorder
        .clone()
        .zip(serde_json::to_value(&request).ok());

    let frames = frame_stream(
        events,
        translator,
        empty_stream_watch,
        Calibration {
            session: Arc::clone(&session),
            estimate,
            raw: raw_estimate,
        },
        Arc::clone(&session),
        translated,
        state.capture.upstream(),
        Spend {
            usage: Arc::clone(&state.usage),
            account: account.clone(),
        },
    );

    // §5.5 — the caller's own choice. The client always streams, so this is the
    // only fork in the response path it never takes.
    if request.wants_stream() {
        sse_response(frames, rate_limit_headers)
    } else {
        json_response(frames, rate_limit_headers).await
    }
}

/// Turn upstream events into Anthropic frames.
///
/// One state machine serves both answers: an event stream renders these to the
/// wire as they arrive, and a non-streaming answer folds the whole sequence
/// into one body. Calibration, session bookkeeping, and capture happen here, so
/// which shape the caller asked for changes what is written and nothing else.
fn frame_stream(
    events: crate::upstream::EventStream,
    translator: ResponseTranslator,
    empty_stream_watch: Option<(crate::recorder::Recorder, Value)>,
    calibration: Calibration,
    session: Arc<crate::session::Session>,
    sent: proxenos_core::responses::ResponsesRequest,
    record_upstream: bool,
    spend: Spend,
) -> impl futures::Stream<Item = Vec<proxenos_core::anthropic::Frame>> {
    let state = StreamState {
        translator,
        done: false,
        seen: Vec::new(),
        produced_content: false,
        errored: false,
        watch: empty_stream_watch,
        record_upstream,
        calibration,
        session,
        sent,
        spend,
    };

    stream::unfold((events, state), |(mut events, mut state)| async move {
        if state.done {
            return None;
        }

        match events.next().await {
            Some(Ok(payload)) => {
                if let Ok(parsed) = serde_json::from_str::<Value>(&payload) {
                    state.seen.push(parsed);
                }
                let frames = state.translator.push(&payload);
                if frames.iter().any(|frame| {
                    matches!(
                        frame,
                        proxenos_core::anthropic::Frame::ContentBlockDelta { .. }
                    )
                }) {
                    state.produced_content = true;
                }
                if frames
                    .iter()
                    .any(|frame| matches!(frame, proxenos_core::anthropic::Frame::Error { .. }))
                {
                    state.errored = true;
                }
                Some((frames, (events, state)))
            }
            Some(Err(error)) => {
                // On the streaming path the status is already sent, so a
                // mid-stream failure is an error frame rather than a status
                // change (§1.1). The fold reads the same frame and turns it
                // back into a status, which it still may: it has written
                // nothing.
                let frame = proxenos_core::anthropic::Frame::Error {
                    error: error.body(),
                };
                state.done = true;
                Some((vec![frame], (events, state)))
            }
            None => {
                let frames = state.translator.finish();
                state.done = true;
                state.calibrate();
                state.tally();
                state.close_turn();
                state.record_upstream_exchange();
                Some((frames, (events, state)))
            }
        }
    })
}

/// How long the event stream may go without writing before a ping is.
const KEEP_ALIVE: std::time::Duration = std::time::Duration::from_secs(15);

/// The frames, with a `ping` written for each `period` nothing else was, once
/// the message has started (§5.1).
///
/// A model reasoning before it writes can leave the response silent for
/// minutes, and an intermediary or the client reads silence as a dead
/// connection. The real surface writes pings, and only after `message_start`.
fn keep_alive(
    frames: impl futures::Stream<Item = Vec<proxenos_core::anthropic::Frame>> + Send + 'static,
    period: std::time::Duration,
) -> impl futures::Stream<Item = Vec<proxenos_core::anthropic::Frame>> + Send + 'static {
    stream::unfold(
        (Box::pin(frames), false),
        move |(mut frames, started)| async move {
            let next = if started {
                match tokio::time::timeout(period, frames.next()).await {
                    Ok(next) => next,
                    Err(_) => {
                        return Some((vec![proxenos_core::anthropic::Frame::Ping], (frames, true)));
                    }
                }
            } else {
                frames.next().await
            };
            let batch = next?;
            let started = started
                || batch.iter().any(|frame| {
                    matches!(frame, proxenos_core::anthropic::Frame::MessageStart { .. })
                });
            Some((batch, (frames, started)))
        },
    )
}

/// Render frames to the wire as they arrive.
///
/// Dropping this response cancels the upstream request with it: the stream is
/// owned by the response body, so a client that disconnects drops the whole
/// chain rather than leaving the backend generating into nothing (§5.3).
fn sse_response(
    frames: impl futures::Stream<Item = Vec<proxenos_core::anthropic::Frame>> + Send + 'static,
    rate_limit_headers: Vec<(&'static str, String)>,
) -> Response {
    let body = keep_alive(frames, KEEP_ALIVE).filter_map(|frames| async move {
        if frames.is_empty() {
            return None;
        }
        Some(Ok::<_, std::io::Error>(render(&frames)))
    });

    let mut response = Response::new(Body::from_stream(body));
    response.headers_mut().insert(
        header::CONTENT_TYPE,
        HeaderValue::from_static("text/event-stream"),
    );
    response
        .headers_mut()
        .insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));

    // §3 — what quota is left, in the headers this client reads it from. Set
    // here because headers are gone once the body starts, which is why the
    // snapshot had to be taken from the stream's preamble rather than during
    // it.
    for (name, value) in rate_limit_headers {
        if let (Ok(name), Ok(value)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    *response.status_mut() = StatusCode::OK;
    response
}

/// Fold the whole sequence into the one body the caller asked for.
///
/// Nothing is written until the turn is over, so a failure here is still a
/// status with an error body rather than a 200 carrying an error frame — the
/// opposite of the streaming path's constraint, for the same reason (§1.1).
async fn json_response(
    frames: impl futures::Stream<Item = Vec<proxenos_core::anthropic::Frame>>,
    rate_limit_headers: Vec<(&'static str, String)>,
) -> Response {
    let collected: Vec<proxenos_core::anthropic::Frame> =
        frames.flat_map(stream::iter).collect().await;

    let body = match proxenos_core::anthropic::aggregate(&collected) {
        Ok(body) => body,
        Err(error) => return ProxyError::from_frame(&error).into_response(),
    };

    let mut response = Json(body).into_response();
    for (name, value) in rate_limit_headers {
        if let (Ok(name), Ok(value)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            HeaderValue::from_str(&value),
        ) {
            response.headers_mut().insert(name, value);
        }
    }
    response
}

/// What this turn needs in order to correct its own estimate once upstream
/// reports the truth (§6.3).
struct Calibration {
    session: Arc<crate::session::Session>,
    estimate: u64,
    /// The raw size `estimate` was made from. The observation is filed
    /// against it, since the fit can move while the turn is in flight.
    raw: u64,
}

/// Where this turn's token counts are filed once upstream reports them.
///
/// The account rather than "whoever is serving", resolved at the moment the
/// turn was routed: a pinned tier spends the account it names (§7.1), and a
/// tally that resolved later would put its tokens under the serving account.
struct Spend {
    usage: Arc<crate::usage::UsageStore>,
    account: Option<String>,
}

struct StreamState {
    translator: ResponseTranslator,
    done: bool,
    seen: Vec<Value>,
    produced_content: bool,
    /// The provider ended this stream with an error, which the client was told
    /// (§5.4).
    errored: bool,
    watch: Option<(crate::recorder::Recorder, Value)>,
    /// Capture the exchange whether or not it was defective.
    record_upstream: bool,
    calibration: Calibration,
    session: Arc<crate::session::Session>,
    /// What this turn put on the wire. Its input together with what the server
    /// adds becomes the baseline the next turn must extend, and the request
    /// becomes the one the next delta is judged against — both only once a
    /// response exists to have come from it (§4.3).
    sent: proxenos_core::responses::ResponsesRequest,
    spend: Spend,
}

impl StreamState {
    /// §6.3 — fold this turn's true input count back into the session.
    ///
    /// The count is taken from the upstream event rather than from the frames
    /// emitted, because the frames carry the Anthropic conversion and the fit
    /// is against what upstream actually charged.
    fn calibrate(&self) {
        let Some(usage) = self
            .seen
            .iter()
            .rev()
            .find_map(|event| event.pointer("/response/usage"))
        else {
            return;
        };

        let input = usage.get("input_tokens").and_then(Value::as_u64);
        let Some(actual) = input else { return };
        if actual == 0 {
            return;
        }

        // Logged so the fit can be checked against real counts rather than a
        // modelled one — roadmap §L.
        tracing::debug!(
            estimated = self.calibration.estimate,
            actual,
            "input tokens"
        );

        self.calibration
            .session
            .estimator
            .observe_raw(self.calibration.raw, actual);
    }

    /// §8.3 — add what upstream charged this turn to the account that served
    /// it.
    ///
    /// The counts are read from the same completed event calibration reads,
    /// and are passed through exactly as given (§6.1). A turn upstream
    /// reported no usage for adds nothing: a zero here would read as a turn
    /// that cost nothing rather than one nobody counted.
    fn tally(&self) {
        let Some(usage) = self
            .seen
            .iter()
            .rev()
            .find_map(|event| event.pointer("/response/usage"))
        else {
            return;
        };

        let count = |name: &str| usage.get(name).and_then(Value::as_u64);
        let (Some(input), Some(output)) = (count("input_tokens"), count("output_tokens")) else {
            return;
        };

        self.spend
            .usage
            .record_spend(self.spend.account.as_deref(), input, output);
    }

    /// §3.3 and §4.3 — record what the server added, and what it called the
    /// response.
    ///
    /// The baseline is only correct once the server's own items are in it.
    /// Without them the next turn's delta would resend what the backend already
    /// has, or worse, be computed against a conversation neither side holds.
    fn close_turn(&self) {
        // Only a completed response is continued from. One that failed, or
        // ended on an `error` event, holds context the client never received,
        // and a delta attached to it is refused or silently wrong (§4.3).
        if !self
            .seen
            .iter()
            .any(|event| event.get("type").and_then(Value::as_str) == Some("response.completed"))
        {
            return;
        }

        let mut returned: Vec<proxenos_core::responses::InputItem> = Vec::new();
        let mut response_id = None;
        let mut unheld = false;

        for event in &self.seen {
            if let Some(id) = event.pointer("/response/id").and_then(Value::as_str) {
                response_id = Some(id.to_owned());
            }
            if event.get("type").and_then(Value::as_str) == Some("response.output_item.done")
                && let Some(item) = event.get("item")
            {
                match serde_json::from_value::<proxenos_core::responses::InputItem>(item.clone()) {
                    Ok(parsed) => returned.push(parsed),
                    // One the client replays but the baseline cannot hold:
                    // the replay would read as new and be sent again to a
                    // response that already has it, so nothing is continued.
                    Err(_)
                        if matches!(
                            item.get("type").and_then(Value::as_str),
                            Some("message" | "function_call")
                        ) =>
                    {
                        unheld = true;
                    }
                    Err(_) => {}
                }
            }
        }
        if unheld {
            response_id = None;
        }

        self.session.close(&self.sent, &returned, response_id);
    }

    /// §5.4 — a stream that completes having produced no content frames is
    /// recorded with its request and the upstream events that produced nothing.
    ///
    /// It is always a defect, and it is otherwise invisible: the client sees a
    /// well-formed empty turn and reports nothing wrong. A stream the provider
    /// ended with an error is neither, so it is not recorded.
    ///
    /// Under `record upstream` every exchange is recorded instead, defective or
    /// not — a fixture is made from a turn that worked.
    fn record_upstream_exchange(&mut self) {
        if (self.produced_content || self.errored) && !self.record_upstream {
            return;
        }
        let Some((recorder, request)) = self.watch.take() else {
            return;
        };

        let note = if self.produced_content {
            "Captured from a live exchange: the client's request, and the upstream \
             stream that answered it. Both halves are needed to replay it as a \
             fixture — the request cannot be inferred from the stream."
        } else {
            "An empty stream: the upstream events below produced no content at all. \
             Always a defect, and invisible without this record — the client sees a \
             well-formed turn that simply said nothing."
        };

        recorder.record(
            crate::recorder::Mode::Upstream,
            &request,
            Vec::new(),
            std::mem::take(&mut self.seen),
            note,
        );
    }
}

/// Read the opening events without consuming the rest.
///
/// Bounded, because this runs before a single byte reaches the client: reading
/// until the response starts would let a slow backend hold the status open
/// indefinitely. Four is past the preamble the backend actually sends and stops
/// well short of any response body. Bounded in time as well as in count: a
/// backend that sends its preamble and then nothing would hold the status for
/// as long as it stayed silent.
const PREAMBLE: usize = 4;

/// How long the peek waits for the response to start before it writes the
/// status with what it has (§5.1).
const PREAMBLE_WAIT: std::time::Duration = std::time::Duration::from_secs(10);

async fn peek_preamble(
    mut events: crate::upstream::EventStream,
    wait: std::time::Duration,
) -> Peeked {
    let deadline = tokio::time::Instant::now() + wait;
    let mut seen = Vec::new();
    let mut ended = false;
    while seen.len() < PREAMBLE {
        let Ok(next) = tokio::time::timeout_at(deadline, events.next()).await else {
            break;
        };
        let Some(event) = next else {
            ended = true;
            break;
        };
        let ends_preamble = event
            .as_ref()
            .ok()
            .is_some_and(|payload| !is_preamble_event(payload));
        seen.push(event);
        if ends_preamble {
            break;
        }
    }
    Peeked {
        seen,
        rest: events,
        ended,
    }
}

/// What the peek read, the stream after it, and whether the stream ended
/// within the peek rather than the wait running out.
struct Peeked {
    seen: Vec<Result<String, ProxyError>>,
    rest: crate::upstream::EventStream,
    ended: bool,
}

/// Whether an event precedes the response rather than being part of it.
///
/// Everything the backend namespaces to itself: the quota snapshot and the
/// response metadata. A `response.*` event is the response starting.
fn is_preamble_event(payload: &str) -> bool {
    serde_json::from_str::<Value>(payload)
        .ok()
        .and_then(|event| {
            event
                .get("type")
                .and_then(Value::as_str)
                .map(|kind| kind.starts_with("codex."))
        })
        .unwrap_or(false)
}

/// An upstream event that is a refusal rather than content.
///
/// The status the backend gave is carried through rather than replaced, so a
/// 400 stays a 400 and the client's retry logic sees what actually happened.
/// Remember, or forget, what the backend said about the credential a turn was
/// made with (§8.4).
///
/// Only what the backend said. An authentication error this proxy raised
/// before anything was sent — a profile it could not read, a grant past its
/// expiry — is a different fact with a different remedy, and telling an
/// operator to sign in again over one of those sends them to renew something
/// that is fine.
fn note_error(state: &AppState, account: Option<&str>, error: &ProxyError) {
    if !error.from_upstream {
        return;
    }
    note_credential(state, account, error.status, || error.message.clone());
}

/// The same, from a status that never became an error — the relay path, where
/// the backend's answer is handed to the client as it stands.
fn note_credential(
    state: &AppState,
    account: Option<&str>,
    status: axum::http::StatusCode,
    detail: impl FnOnce() -> String,
) {
    if matches!(
        status,
        axum::http::StatusCode::UNAUTHORIZED | axum::http::StatusCode::FORBIDDEN
    ) {
        state.refusals.record(account, status.as_u16(), detail());
        return;
    }
    // Anything else the backend answered means the credential was accepted,
    // whatever else went wrong with the turn. A rate limit is not a login
    // problem, and leaving a stale refusal up would send an operator to sign
    // in over one.
    state.refusals.clear(account);
}

fn upstream_refusal(payload: &str) -> Option<ProxyError> {
    let event: Value = serde_json::from_str(payload).ok()?;
    if event.get("type").and_then(Value::as_str) != Some("error") {
        return None;
    }

    let message = event
        .pointer("/error/message")
        .and_then(Value::as_str)
        .unwrap_or("the backend refused the request")
        .to_owned();

    let status = event
        .get("status")
        .and_then(Value::as_u64)
        .and_then(|status| u16::try_from(status).ok())
        .and_then(|status| StatusCode::from_u16(status).ok())
        .unwrap_or(StatusCode::BAD_GATEWAY);

    Some(ProxyError::from_upstream_status(status, message))
}

fn render(frames: &[proxenos_core::anthropic::Frame]) -> String {
    frames.iter().map(encode_frame).collect()
}

#[cfg(test)]
mod tests {
    use super::*;
    use proxenos_core::anthropic::Frame;

    fn started() -> Frame {
        Frame::MessageStart {
            message: proxenos_core::anthropic::MessageStart {
                id: "msg_1".to_owned(),
                kind: proxenos_core::anthropic::MessageLiteral::Message,
                role: proxenos_core::anthropic::AssistantLiteral::Assistant,
                model: "claude-sonnet-5".to_owned(),
                content: Vec::new(),
                stop_reason: None,
                stop_sequence: None,
                usage: proxenos_core::anthropic::Usage::default(),
            },
        }
    }

    /// A long stretch with nothing from upstream — a model reasoning before it
    /// writes — leaves the response silent, and an intermediary or the client
    /// reads silence as a dead connection. A ping is written for each quiet
    /// period once the message has started, as the real surface writes them.
    #[tokio::test]
    async fn a_quiet_stream_is_kept_alive_with_pings() {
        let period = std::time::Duration::from_millis(40);
        let frames = stream::iter(vec![vec![started()], vec![Frame::MessageStop]]).then(
            move |frames| async move {
                if matches!(frames.first(), Some(Frame::MessageStop)) {
                    tokio::time::sleep(period * 4).await;
                }
                frames
            },
        );

        let written: Vec<Vec<Frame>> = keep_alive(frames, period).collect().await;

        let pings = written
            .iter()
            .filter(|frames| matches!(frames.as_slice(), [Frame::Ping]))
            .count();
        assert!(pings >= 2, "{written:?}");
        assert!(matches!(
            written.first().map(Vec::as_slice),
            Some([Frame::MessageStart { .. }])
        ));
        assert!(matches!(
            written.last().map(Vec::as_slice),
            Some([Frame::MessageStop])
        ));
    }

    /// A backend that sends its preamble and then goes quiet does not hold
    /// the status: past the wait, the peek hands back what it has and the rest
    /// of the stream after it.
    #[tokio::test]
    async fn the_preamble_peek_is_bounded_in_time() {
        let preamble = r#"{"type":"codex.rate_limits"}"#.to_owned();
        let events: crate::upstream::EventStream = stream::iter(vec![Ok(preamble.clone())])
            .chain(stream::pending())
            .boxed();

        let peeked = tokio::time::timeout(
            std::time::Duration::from_secs(5),
            peek_preamble(events, std::time::Duration::from_millis(30)),
        )
        .await;

        let peeked = peeked.expect("the peek waited on a silent backend");
        assert_eq!(peeked.seen.len(), 1);
        assert_eq!(
            peeked.seen.first().and_then(|event| event.as_ref().ok()),
            Some(&preamble)
        );
        assert!(!peeked.ended, "a wait cut short read as the stream ending");
    }

    /// Nothing is written before the message starts: a ping ahead of
    /// `message_start` is not a frame the surface ever sends.
    #[tokio::test]
    async fn no_ping_precedes_the_message() {
        let period = std::time::Duration::from_millis(20);
        let frames = stream::iter(vec![vec![started()]]).then(move |frames| async move {
            tokio::time::sleep(period * 4).await;
            frames
        });

        let written: Vec<Vec<Frame>> = keep_alive(frames, period).collect().await;

        assert!(matches!(
            written.first().map(Vec::as_slice),
            Some([Frame::MessageStart { .. }])
        ));
    }
}
