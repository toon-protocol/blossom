//! The write port: `PUT /upload`, `PUT /mirror` and `PUT /media`, reached only through the connector.

use crate::auth::Authorization;
use crate::descriptor::Descriptor;
use crate::error::{ApiError, read_body};
use crate::hash::BlobHash;
use crate::keeping::Recorded;
use crate::payment::Payment;
use crate::state::{SharedState, now};
use crate::sunset::{SUNSET, sunset_value};
use axum::body::Bytes;
use axum::extract::{Request, State};
use axum::http::{HeaderMap, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::put;
use axum::{Json, Router};

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/upload", put(upload))
        .route("/mirror", put(crate::mirror::mirror))
        .route("/media", put(crate::media::media))
        .with_state(state)
}

async fn upload(State(state): State<SharedState>, request: Request) -> Result<Response, ApiError> {
    let (parts, body) = request.into_parts();
    let at = now();

    let payment = Payment::from_headers(&parts.headers)?;
    let authorization = Authorization::verify(
        parts
            .headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok()),
        at,
        &state.config.domain(),
    )?;
    let claimed = claimed_hash(&parts.headers)?;
    if let Some(claimed) = &claimed
        && !authorization.covers(claimed)
    {
        return Err(ApiError::BadRequest(
            "X-SHA-256 does not match the authorization's x tag".into(),
        ));
    }

    let read_limit = usize::try_from(state.config.max_blob_bytes).unwrap_or(usize::MAX);
    let bytes = read_body(body, read_limit).await?;
    let hash = BlobHash::of(&bytes);
    if !authorization.covers(&hash) || claimed.is_some_and(|c| c != hash) {
        return Err(ApiError::BadRequest(
            "the body's sha256 does not match the authorization's x tag or X-SHA-256".into(),
        ));
    }

    let content_type = declared_type(&parts.headers, header::CONTENT_TYPE.as_str());
    accept_and_hold(
        &state,
        bytes,
        hash,
        content_type,
        authorization,
        payment,
        at,
    )
    .await
}

/// The part of a paid write every route shares: Keeping accepts the blob (acceptance check, bytes
/// and holding). Answers with the descriptor and `Sunset`.
pub(crate) async fn accept_and_hold(
    state: &SharedState,
    bytes: Bytes,
    hash: BlobHash,
    content_type: String,
    authorization: Authorization,
    payment: Payment,
    at: u64,
) -> Result<Response, ApiError> {
    let size = bytes.len() as u64;
    let job_state = state.clone();
    let job_hash = hash.clone();
    let recorded = tokio::task::spawn_blocking(move || {
        job_state.keeping.accept(
            &job_hash,
            &content_type,
            &bytes,
            authorization.owner(),
            &payment,
            at,
        )
    })
    .await
    .map_err(ApiError::internal)??;

    let Recorded {
        created,
        content_type,
        uploaded,
        sunset,
        ..
    } = recorded;
    let descriptor = Descriptor::new(
        state.config.public_url(),
        &hash,
        size,
        content_type,
        uploaded,
    );
    let mut response = Json(descriptor).into_response();
    if created {
        *response.status_mut() = StatusCode::CREATED;
    }
    response.headers_mut().insert(SUNSET, sunset_value(sunset));
    Ok(response)
}

/// The content type a client states in header `name`; `application/octet-stream` when it states
/// none. The preflight and the paid upload read it the same way, so they check the same type.
pub(crate) fn declared_type(headers: &HeaderMap, name: &str) -> String {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::trim)
        .filter(|v| !v.is_empty())
        .unwrap_or("application/octet-stream")
        .to_owned()
}

/// The hash a client states in `X-SHA-256`, if any. The preflight and the paid upload both refuse
/// a header that is not a sha256 hash.
///
/// # Errors
/// [`ApiError::BadRequest`] when the header is not a sha256 hash.
pub(crate) fn claimed_hash(headers: &HeaderMap) -> Result<Option<BlobHash>, ApiError> {
    headers
        .get("x-sha-256")
        .map(|v| {
            v.to_str()
                .ok()
                .and_then(|s| BlobHash::parse(s.trim()))
                .ok_or_else(|| ApiError::BadRequest("X-SHA-256 is not a sha256 hash".into()))
        })
        .transpose()
}
