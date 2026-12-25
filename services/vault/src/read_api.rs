//! The read routes below `/v1/vault`, which Edge proxies unchanged.
//!
//! Edge authenticates the user and names them in `x-ratatoskr-user-id`. The listener is loopback
//! only, so the header is trusted. Every answer is `no-store`, and every refusal is a contract
//! error envelope, because Edge replaces any other error with its own.

use std::collections::BTreeMap;

use axum::extract::rejection::{PathRejection, QueryRejection};
use axum::extract::{Path, Query, State};
use axum::http::header::CACHE_CONTROL;
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::middleware;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use ratatoskr_error_contracts::{ErrorCode, ErrorEnvelope};
use ratatoskr_identifiers::SafeMessage;
use ratatoskr_vault_core::config::VaultConfig;
use ratatoskr_vault_core::error::VaultError;
use ratatoskr_vault_persistence::{Database, Drill, Mirror, Page, PageKey, Snapshot};
use serde::Serialize;
use uuid::Uuid;

const USER_HEADER: &str = "x-ratatoskr-user-id";
const DEFAULT_LIMIT: u8 = 25;
const MAX_LIMIT: u8 = 100;
/// Which list a cursor belongs to, so that one list refuses the cursor of another.
const MIRRORS_CURSOR: char = 'm';
const SNAPSHOTS_CURSOR: char = 's';
const DRILLS_CURSOR: char = 'd';
/// The end of the year 9999. The database cannot represent every later time.
const LAST_MICROS: i64 = 253_402_300_799_999_999;

type Parameters = Result<Query<Vec<(String, String)>>, QueryRejection>;
type Identifier = Result<Path<Uuid>, PathRejection>;

/// The space that the configuration allows, or nothing for a part that is not configured.
#[derive(Debug, Clone, Copy)]
pub struct Budgets {
    /// All mirrors together.
    pub mirror_bytes: Option<u64>,
    /// All snapshots together.
    pub snapshot_bytes: Option<u64>,
}

impl Budgets {
    /// The budgets that the worker obeys.
    #[must_use]
    pub fn from_config(config: &VaultConfig) -> Self {
        Self {
            mirror_bytes: config.mirror.as_ref().map(|part| part.global_max_bytes),
            snapshot_bytes: config.snapshots.as_ref().map(|part| part.global_max_bytes),
        }
    }
}

#[derive(Debug, Clone)]
struct Api {
    database: Database,
    budgets: Budgets,
}

/// The read routes and nothing else. There is no command, so Edge can reach none.
pub fn router(database: Database, budgets: Budgets) -> Router {
    Router::new()
        .route("/v1/vault/mirrors", get(mirrors))
        .route("/v1/vault/mirrors/{mirror_id}", get(mirror))
        .route("/v1/vault/mirrors/{mirror_id}/snapshots", get(snapshots))
        .route("/v1/vault/drills", get(drills))
        .route("/v1/vault/overview", get(overview))
        .fallback(async || Refusal::NoRoute)
        .method_not_allowed_fallback(async || Refusal::MethodNotAllowed)
        .layer(middleware::map_response(no_store))
        .with_state(Api { database, budgets })
}

async fn no_store(mut response: Response) -> Response {
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-store"));
    response
}

#[derive(Serialize)]
struct List<T> {
    items: Vec<T>,
    next_cursor: Option<String>,
}

impl<T> List<T> {
    fn new(page: Page<T>, kind: char) -> Json<Self> {
        Json(Self {
            items: page.items,
            next_cursor: page.next.map(|key| encode_cursor(kind, key)),
        })
    }
}

async fn mirrors(
    State(api): State<Api>,
    headers: HeaderMap,
    parameters: Parameters,
) -> Result<Json<List<Mirror>>, Refusal> {
    let user = caller(&headers)?;
    let (after, limit) = page_request(parameters, MIRRORS_CURSOR)?;
    let page = api.database.mirrors_page(user, after, limit).await?;
    Ok(List::new(page, MIRRORS_CURSOR))
}

async fn mirror(
    State(api): State<Api>,
    headers: HeaderMap,
    mirror_id: Identifier,
    parameters: Parameters,
) -> Result<Json<Mirror>, Refusal> {
    let user = caller(&headers)?;
    let Path(mirror_id) = mirror_id.map_err(|_| Refusal::Invalid)?;
    no_parameters(parameters)?;
    let mirror = api.database.mirror(user, mirror_id).await?;
    mirror.map(Json).ok_or(Refusal::NoMirror)
}

async fn drills(
    State(api): State<Api>,
    headers: HeaderMap,
    parameters: Parameters,
) -> Result<Json<List<Drill>>, Refusal> {
    let user = caller(&headers)?;
    let (after, limit) = page_request(parameters, DRILLS_CURSOR)?;
    let page = api.database.drills_page(user, after, limit).await?;
    Ok(List::new(page, DRILLS_CURSOR))
}

async fn snapshots(
    State(api): State<Api>,
    headers: HeaderMap,
    mirror_id: Identifier,
    parameters: Parameters,
) -> Result<Json<List<Snapshot>>, Refusal> {
    let user = caller(&headers)?;
    let Path(mirror_id) = mirror_id.map_err(|_| Refusal::Invalid)?;
    let (after, limit) = page_request(parameters, SNAPSHOTS_CURSOR)?;
    let page = api
        .database
        .snapshots_page(user, mirror_id, after, limit)
        .await?
        .ok_or(Refusal::NoMirror)?;
    Ok(List::new(page, SNAPSHOTS_CURSOR))
}

/// The mirrors of the user by state, and the space of this Vault for all users together.
#[derive(Serialize)]
struct Overview {
    mirrors: u64,
    states: BTreeMap<&'static str, u64>,
    space: Space,
}

#[derive(Serialize)]
struct Space {
    mirrors: Usage,
    snapshots: Usage,
}

#[derive(Serialize)]
struct Usage {
    used_bytes: u64,
    budget_bytes: Option<u64>,
}

async fn overview(
    State(api): State<Api>,
    headers: HeaderMap,
    parameters: Parameters,
) -> Result<Json<Overview>, Refusal> {
    let user = caller(&headers)?;
    no_parameters(parameters)?;
    let states = api.database.mirror_states(user).await?;
    Ok(Json(Overview {
        mirrors: states.values().sum(),
        states,
        space: Space {
            mirrors: Usage {
                used_bytes: api.database.stored_mirror_bytes().await?,
                budget_bytes: api.budgets.mirror_bytes,
            },
            snapshots: Usage {
                used_bytes: api.database.stored_snapshot_bytes().await?,
                budget_bytes: api.budgets.snapshot_bytes,
            },
        },
    }))
}

fn no_parameters(parameters: Parameters) -> Result<(), Refusal> {
    match parameters {
        Ok(Query(parameters)) if parameters.is_empty() => Ok(()),
        _ => Err(Refusal::Invalid),
    }
}

/// The user that Edge names, exactly once.
fn caller(headers: &HeaderMap) -> Result<Uuid, Refusal> {
    let mut values = headers.get_all(USER_HEADER).iter();
    let user = values
        .next()
        .and_then(|value| value.to_str().ok())
        .and_then(|value| Uuid::try_parse(value).ok());
    match (user, values.next()) {
        (Some(user), None) => Ok(user),
        _ => Err(Refusal::Unauthenticated),
    }
}

fn page_request(parameters: Parameters, kind: char) -> Result<(Option<PageKey>, u8), Refusal> {
    let Query(parameters) = parameters.map_err(|_| Refusal::Invalid)?;
    let mut limit = None;
    let mut after = None;
    for (name, value) in parameters {
        match name.as_str() {
            "limit" if limit.is_none() => {
                limit = Some(parse_limit(&value).ok_or(Refusal::Invalid)?);
            }
            "cursor" if after.is_none() => {
                after = Some(decode_cursor(kind, &value).ok_or(Refusal::Invalid)?);
            }
            _ => return Err(Refusal::Invalid),
        }
    }
    Ok((after, limit.unwrap_or(DEFAULT_LIMIT)))
}

fn parse_limit(value: &str) -> Option<u8> {
    // `parse` also takes a plus sign.
    let digits = value.bytes().all(|byte| byte.is_ascii_digit());
    let limit = value.parse().ok().filter(|_| digits)?;
    (1..=MAX_LIMIT).contains(&limit).then_some(limit)
}

fn encode_cursor(kind: char, key: PageKey) -> String {
    format!("{kind}{:x}.{}", key.at_micros, key.id.simple())
}

fn decode_cursor(kind: char, value: &str) -> Option<PageKey> {
    let (at, id) = value.strip_prefix(kind)?.split_once('.')?;
    let key = PageKey {
        at_micros: i64::from_str_radix(at, 16).ok()?,
        id: Uuid::try_parse(id).ok()?,
    };
    // One spelling for each key, so a changed cursor never decodes.
    ((0..=LAST_MICROS).contains(&key.at_micros) && encode_cursor(kind, key) == value).then_some(key)
}

/// Why a request got no document.
#[derive(Debug, Clone, Copy)]
enum Refusal {
    Unauthenticated,
    Invalid,
    NoMirror,
    NoRoute,
    MethodNotAllowed,
    Unavailable,
}

impl From<VaultError> for Refusal {
    fn from(_error: VaultError) -> Self {
        // The persistence layer logged the cause.
        Self::Unavailable
    }
}

impl Refusal {
    const fn parts(self) -> (StatusCode, &'static str, &'static str) {
        match self {
            Self::Unauthenticated => (
                StatusCode::UNAUTHORIZED,
                "vault.request.unauthenticated",
                "The request names no user.",
            ),
            Self::Invalid => (
                StatusCode::BAD_REQUEST,
                "vault.request.invalid",
                "A parameter is unknown or outside its rule.",
            ),
            Self::NoMirror => (
                StatusCode::NOT_FOUND,
                "vault.mirror.not_found",
                "The mirror does not exist.",
            ),
            Self::NoRoute => (
                StatusCode::NOT_FOUND,
                "vault.route.not_found",
                "The route does not exist.",
            ),
            Self::MethodNotAllowed => (
                StatusCode::METHOD_NOT_ALLOWED,
                "vault.request.method_not_allowed",
                "The route answers GET only.",
            ),
            Self::Unavailable => (
                StatusCode::SERVICE_UNAVAILABLE,
                "vault.archive.unavailable",
                "Vault cannot answer now.",
            ),
        }
    }
}

impl IntoResponse for Refusal {
    fn into_response(self) -> Response {
        let (status, code, message) = self.parts();
        let retryable = matches!(self, Self::Unavailable);
        match (ErrorCode::parse(code), SafeMessage::parse(message)) {
            (Ok(code), Ok(message)) => {
                let envelope = ErrorEnvelope::new(code, message, retryable);
                (status, Json(envelope)).into_response()
            }
            _ => StatusCode::INTERNAL_SERVER_ERROR.into_response(),
        }
    }
}
