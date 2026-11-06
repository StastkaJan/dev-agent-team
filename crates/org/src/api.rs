//! The HTTP layer of spec §7.5 "API": a thin shell over `rules`. Every handler authenticates and acts in one
//! transaction, so a token revoked in between can never act. The bearer token is read from `Authorization` only and
//! never logged or echoed. A request's body, path and query are checked only after authentication, so a caller
//! without a live token learns nothing but the one 401.
use crate::clock::Clock;
use crate::db::Db;
use crate::relay;
use crate::rules::{self, Caller, Refusal};
use crate::wire::{self, ApiError, ErrorBody};
use axum::body::Bytes;
use axum::extract::rejection::PathRejection;
use axum::extract::{DefaultBodyLimit, FromRequest, FromRequestParts, Path, Request, State};
use axum::http::request::Parts;
use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rusqlite::Transaction;
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::sync::{Arc, Mutex};
use std::time::Duration;

/// Every request body except the relay's usage report (decision 22).
pub const BODY_LIMIT: usize = 16 * 1024;
/// The relay's usage report (decision 22).
pub const USAGE_BODY_LIMIT: usize = 2 << 20;

/// Days `GET /v1/audit` looks back without `since`.
const AUDIT_DEFAULT_DAYS: i64 = 30;
/// Days `GET /v1/usage` covers without `from`, today included.
const USAGE_DEFAULT_DAYS: i64 = 30;

/// A refusal as `(status, {error: {code, message[, live]}})`.
#[derive(Debug)]
pub struct Fail(pub Refusal);

impl From<Refusal> for Fail {
    fn from(r: Refusal) -> Fail {
        Fail(r)
    }
}

impl IntoResponse for Fail {
    fn into_response(self) -> Response {
        let r = self.0;
        let status = StatusCode::from_u16(r.status).unwrap_or(StatusCode::INTERNAL_SERVER_ERROR);
        let body = ApiError {
            error: ErrorBody {
                code: r.code.to_string(),
                message: r.message,
                live: r.live,
            },
        };
        (status, Json(body)).into_response()
    }
}

/// No `Debug`: it holds the relay key.
#[derive(Clone)]
pub(crate) struct AppState {
    db: Db,
    clock: Clock,
    /// The relay service key (decision 12); `None`: both relay endpoints are 404.
    relay_key: Option<Arc<str>>,
    /// Held before every `POST /v1/relay/usage` answer (tests; zero otherwise).
    usage_delay: Arc<Mutex<Duration>>,
}

impl AppState {
    pub(crate) fn new(
        db: Db,
        clock: Clock,
        relay_key: Option<String>,
        usage_delay: Arc<Mutex<Duration>>,
    ) -> AppState {
        AppState {
            db,
            clock,
            relay_key: relay_key.map(Arc::from),
            usage_delay,
        }
    }

    /// The relay endpoints' check: 404 without a configured key, the one 401 for any other bearer.
    fn relay(&self, bearer: &Bearer) -> Result<(), Fail> {
        match &self.relay_key {
            None => Err(Fail(Refusal::not_found("no such endpoint"))),
            Some(k) if relay::key_ok(k, &bearer.0) => Ok(()),
            Some(_) => Err(Fail(Refusal::unauthorized())),
        }
    }

    /// Authenticates `bearer` and runs `f` as that caller, both in one transaction. The time is read once the
    /// transaction holds the database: a request queued behind another writer must not judge expiry or the
    /// last-admin rule by the time it arrived.
    async fn act<T: Send + 'static>(
        &self,
        bearer: Bearer,
        f: impl FnOnce(&Transaction, &Caller, i64) -> Result<T, Refusal> + Send + 'static,
    ) -> Result<T, Fail> {
        let clock = self.clock.clone();
        let token = bearer.0;
        Ok(self
            .db
            .tx(move |tx| {
                let now = clock();
                let by = rules::authenticate(tx, &token, now)?;
                f(tx, &by, now)
            })
            .await?)
    }
}

/// The token of `Authorization: Bearer <token>`, or "" when there is none (which `authenticate` refuses with the
/// one 401). No `Debug`: it must never reach a log line.
pub(crate) struct Bearer(String);

impl<S: Send + Sync> FromRequestParts<S> for Bearer {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, _: &S) -> Result<Bearer, Infallible> {
        Ok(Bearer(bearer_token(&parts.headers)))
    }
}

/// The token of `Authorization: Bearer <token>`, or "".
pub(crate) fn bearer_token(headers: &axum::http::HeaderMap) -> String {
    headers
        .get(header::AUTHORIZATION)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split_once(' '))
        // The scheme is case-insensitive (RFC 9110 §11.1).
        .filter(|(scheme, _)| scheme.eq_ignore_ascii_case("bearer"))
        .map(|(_, token)| token.trim().to_string())
        .unwrap_or_default()
}

/// A JSON body, or the 400 `invalid` to answer once the caller is authenticated: wrong content type, over
/// the route's limit (`BODY_LIMIT`, or `USAGE_BODY_LIMIT`), bad JSON or the wrong shape, each with a fixed message that echoes nothing. An empty body reads as
/// `{}`; unknown fields are accepted (decision 22).
pub(crate) struct Body<T>(Result<T, Refusal>);

/// Why a JSON body wasn't read.
enum Unread {
    /// Over the route's limit.
    TooLarge,
    Refused(Refusal),
}

impl<S: Send + Sync, T: DeserializeOwned> FromRequest<S> for Body<T> {
    type Rejection = Infallible;

    async fn from_request(req: Request, state: &S) -> Result<Body<T>, Infallible> {
        Ok(Body(json_body(req, state).await.map_err(|e| match e {
            Unread::TooLarge => Refusal::invalid(UNREADABLE),
            Unread::Refused(r) => r,
        })))
    }
}

const UNREADABLE: &str = "the request body is over this endpoint's limit or unreadable";

/// `Body`'s reading, telling a body over the route's limit apart.
async fn json_body<S: Send + Sync, T: DeserializeOwned>(
    req: Request,
    state: &S,
) -> Result<T, Unread> {
    let json_type = req
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .and_then(|v| v.split(';').next())
        .is_some_and(|v| {
            let v = v.trim().to_ascii_lowercase();
            v == "application/json" || v.ends_with("+json")
        });
    let timed_out = req.extensions().get::<crate::gate::BodyTimedOut>().cloned();
    let bytes = match Bytes::from_request(req, state).await {
        Ok(b) => b,
        Err(_) if timed_out.is_some_and(|t| t.is_set()) => {
            return Err(Unread::Refused(Refusal {
                status: 408,
                ..Refusal::invalid("the request body took too long")
            }));
        }
        Err(e) if e.status() == StatusCode::PAYLOAD_TOO_LARGE => return Err(Unread::TooLarge),
        Err(_) => return Err(Unread::Refused(Refusal::invalid(UNREADABLE))),
    };
    if bytes.is_empty() {
        return parse(b"{}").map_err(Unread::Refused);
    }
    if !json_type {
        return Err(Unread::Refused(Refusal::invalid(
            "the request body must be application/json",
        )));
    }
    parse(&bytes).map_err(Unread::Refused)
}

fn parse<T: DeserializeOwned>(b: &[u8]) -> Result<T, Refusal> {
    serde_json::from_slice(b)
        .map_err(|_| Refusal::invalid("the request body isn't the JSON this endpoint takes"))
}

/// The query string as `T`, or the 400 `invalid` to answer once the caller is authenticated.
pub(crate) struct Query<T>(Result<T, Refusal>);

impl<S: Send + Sync, T: DeserializeOwned> FromRequestParts<S> for Query<T> {
    type Rejection = Infallible;

    async fn from_request_parts(parts: &mut Parts, state: &S) -> Result<Query<T>, Infallible> {
        Ok(Query(
            axum::extract::Query::<T>::from_request_parts(parts, state)
                .await
                .map(|q| q.0)
                .map_err(|_| Refusal::invalid("the query string doesn't parse")),
        ))
    }
}

fn path(p: Result<Path<String>, PathRejection>) -> Result<String, Refusal> {
    p.map(|p| p.0)
        .map_err(|_| Refusal::not_found("no such resource"))
}

/// The router of the §7.5 endpoints: members' and admins', and the relay's.
pub(crate) fn router(state: AppState) -> Router {
    Router::new()
        .route("/v1/whoami", get(whoami))
        .route("/v1/tokens", post(mint).get(list))
        .route("/v1/tokens/self", post(mint_self))
        .route("/v1/tokens/{id}", get(token).delete(revoke))
        .route("/v1/handles/{handle}/recover", post(recover))
        .route("/v1/audit", get(audit))
        .route("/v1/usage", get(usage))
        .route(wire::ADMISSION_PATH, get(admission))
        // The inner layer wins over the router-wide 16 KiB below.
        .route(
            wire::USAGE_PATH,
            post(post_usage).layer(DefaultBodyLimit::max(USAGE_BODY_LIMIT)),
        )
        .fallback(|| async { Fail(Refusal::not_found("no such endpoint")) })
        .method_not_allowed_fallback(|| async {
            Fail(Refusal {
                status: 405,
                ..Refusal::invalid("method not allowed")
            })
        })
        .layer(DefaultBodyLimit::max(BODY_LIMIT))
        .with_state(state)
}

/// 201 with the body.
struct Created<T>(T);

impl<T: Serialize> IntoResponse for Created<T> {
    fn into_response(self) -> Response {
        (StatusCode::CREATED, Json(self.0)).into_response()
    }
}

async fn whoami(State(s): State<AppState>, b: Bearer) -> Result<Json<wire::Whoami>, Fail> {
    s.act(b, rules::whoami).await.map(Json)
}

async fn mint(
    State(s): State<AppState>,
    b: Bearer,
    Body(req): Body<wire::MintRequest>,
) -> Result<Created<wire::Minted>, Fail> {
    s.act(b, move |tx, by, now| rules::mint(tx, by, &req?, now))
        .await
        .map(Created)
}

async fn mint_self(
    State(s): State<AppState>,
    b: Bearer,
    Body(req): Body<wire::SelfRequest>,
) -> Result<Created<wire::Minted>, Fail> {
    s.act(b, move |tx, by, now| rules::mint_self(tx, by, &req?, now))
        .await
        .map(Created)
}

async fn list(
    State(s): State<AppState>,
    b: Bearer,
    Query(q): Query<rules::ListFilter>,
) -> Result<Json<wire::TokenList>, Fail> {
    s.act(b, move |tx, by, now| rules::list(tx, by, &q?, now))
        .await
        .map(Json)
}

async fn token(
    State(s): State<AppState>,
    b: Bearer,
    id: Result<Path<String>, PathRejection>,
) -> Result<Json<wire::TokenDetail>, Fail> {
    s.act(b, move |tx, by, now| rules::token(tx, by, &path(id)?, now))
        .await
        .map(Json)
}

#[derive(Deserialize)]
struct RevokeQuery {
    #[serde(default)]
    compromised: bool,
}

async fn revoke(
    State(s): State<AppState>,
    b: Bearer,
    id: Result<Path<String>, PathRejection>,
    Query(q): Query<RevokeQuery>,
) -> Result<Json<wire::Revoked>, Fail> {
    s.act(b, move |tx, by, now| {
        rules::revoke(tx, by, &path(id)?, q?.compromised, now)
    })
    .await
    .map(Json)
}

async fn recover(
    State(s): State<AppState>,
    b: Bearer,
    handle: Result<Path<String>, PathRejection>,
    Body(req): Body<wire::RecoverRequest>,
) -> Result<Created<wire::Minted>, Fail> {
    s.act(b, move |tx, by, now| {
        rules::recover(tx, by, &path(handle)?, &req?, now)
    })
    .await
    .map(Created)
}

#[derive(Deserialize)]
struct AuditQuery {
    since: Option<i64>,
}

async fn audit(
    State(s): State<AppState>,
    b: Bearer,
    Query(q): Query<AuditQuery>,
) -> Result<Json<wire::AuditList>, Fail> {
    s.act(b, move |tx, by, now| {
        let since = q?.since.unwrap_or(now - AUDIT_DEFAULT_DAYS * 86_400);
        rules::audit(tx, by, since)
    })
    .await
    .map(Json)
}

#[derive(Deserialize)]
struct UsageQuery {
    from: Option<String>,
    to: Option<String>,
}

async fn usage(
    State(s): State<AppState>,
    b: Bearer,
    Query(q): Query<UsageQuery>,
) -> Result<Json<wire::UsageList>, Fail> {
    s.act(b, move |tx, by, now| {
        let q = q?;
        let from = q
            .from
            .unwrap_or_else(|| crate::day::utc_day(now - (USAGE_DEFAULT_DAYS - 1) * 86_400));
        let to = q.to.unwrap_or_else(|| crate::day::utc_day(now));
        relay::usage(tx, by, &from, &to)
    })
    .await
    .map(Json)
}

async fn admission(State(s): State<AppState>, b: Bearer) -> Result<Json<wire::Snapshot>, Fail> {
    s.relay(&b)?;
    let clock = s.clock.clone();
    Ok(Json(
        s.db.tx(move |tx| Ok(relay::snapshot(tx, clock())?)).await?,
    ))
}

#[derive(Serialize)]
struct Stored {
    stored: usize,
}

/// The relay key is checked before the body (up to 2 MiB) is read: a caller without it costs no buffering.
/// A body over the limit is 413 `too_large`, not 400: the relay then posts smaller batches (R3b decision 13).
async fn post_usage(
    State(s): State<AppState>,
    b: Bearer,
    req: Request,
) -> Result<Json<Stored>, Fail> {
    let delay = *s.usage_delay.lock().unwrap_or_else(|e| e.into_inner());
    if !delay.is_zero() {
        tokio::time::sleep(delay).await;
    }
    s.relay(&b)?;
    let report: wire::UsageReport = match json_body(req, &s).await {
        Ok(r) => r,
        Err(Unread::TooLarge) => {
            return Err(Fail(Refusal {
                status: 413,
                code: "too_large",
                ..Refusal::invalid(format!(
                    "the usage report is over {USAGE_BODY_LIMIT} bytes: post fewer counters"
                ))
            }))
        }
        Err(Unread::Refused(r)) => return Err(Fail(r)),
    };
    let clock = s.clock.clone();
    let stored =
        s.db.tx(move |tx| relay::record_usage(tx, &report, clock()))
            .await?;
    Ok(Json(Stored { stored }))
}
