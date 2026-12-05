//! The write port: `PUT /upload`, `PUT /mirror` and `PUT /media`, reached only through the connector.

use crate::auth::Authorization;
use crate::config::Config;
use crate::descriptor::Descriptor;
use crate::error::{ApiError, read_body};
use crate::hash::BlobHash;
use crate::keeping::{PaidBlob, Recorded};
use crate::payment::Payment;
use crate::state::{SharedState, now};
use crate::sunset::{SUNSET, sunset_value};
use axum::body::{Body, Bytes};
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
    let AuthorizedBody {
        authorization,
        bytes,
        hash,
    } = authorized_body(&state.config, &parts.headers, body, at, None).await?;

    let content_type = crate::headers::declared_type(&parts.headers, header::CONTENT_TYPE.as_str());
    let blob = PaidBlob {
        hash,
        bytes,
        content_type,
        owner: authorization.owner().to_owned(),
        payment,
    };
    accept_and_hold(&state, blob, at).await
}

/// A request body whose authorization is verified and whose bytes hash to it.
pub(crate) struct AuthorizedBody {
    pub(crate) authorization: Authorization,
    pub(crate) bytes: Bytes,
    pub(crate) hash: BlobHash,
}

/// How upload and media open: verifies the authorization for `verb` (as
/// [`crate::auth::authorize`]), checks a stated `X-SHA-256` is in its `x` tag, reads the body up to
/// `max_blob_bytes`, then checks the body hashes to both.
///
/// # Errors
/// [`ApiError::Unauthorized`] for the authorization, [`ApiError::BadRequest`] for a claimed or body
/// hash that does not match, and whatever reading the body fails with.
pub(crate) async fn authorized_body(
    config: &Config,
    headers: &HeaderMap,
    body: Body,
    at: u64,
    verb: Option<&str>,
) -> Result<AuthorizedBody, ApiError> {
    let authorization = crate::auth::authorize(headers, at, config, verb)?;
    let claimed = crate::headers::claimed_hash(headers)?;
    if let Some(claimed) = &claimed
        && !authorization.covers(claimed)
    {
        return Err(ApiError::BadRequest(
            "X-SHA-256 does not match the authorization's x tag".into(),
        ));
    }

    let read_limit = usize::try_from(config.max_blob_bytes).unwrap_or(usize::MAX);
    let bytes = read_body(body, read_limit).await?;
    let hash = BlobHash::of(&bytes);
    if !authorization.covers(&hash) || claimed.is_some_and(|c| c != hash) {
        return Err(ApiError::BadRequest(
            "the body's sha256 does not match the authorization's x tag or X-SHA-256".into(),
        ));
    }
    Ok(AuthorizedBody {
        authorization,
        bytes,
        hash,
    })
}

/// The part of a paid write every route shares: Keeping accepts the blob (acceptance check, bytes
/// and holding). Answers with the descriptor and `Sunset`.
pub(crate) async fn accept_and_hold(
    state: &SharedState,
    blob: PaidBlob,
    at: u64,
) -> Result<Response, ApiError> {
    let (size, hash) = (blob.size(), blob.hash.clone());
    let job_state = state.clone();
    let recorded = tokio::task::spawn_blocking(move || job_state.keeping.accept(&blob, at))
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::auth::tests::{NOW, X, config, good_tags, signed};

    /// The body whose sha256 is [`X`].
    const BODY: &str = "hello";

    fn headers(authorization: Option<&str>, claimed: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(value) = authorization {
            headers.insert(header::AUTHORIZATION, value.parse().unwrap());
        }
        if let Some(value) = claimed {
            headers.insert("x-sha-256", value.parse().unwrap());
        }
        headers
    }

    async fn open(headers: &HeaderMap, body: &'static str) -> Result<AuthorizedBody, ApiError> {
        authorized_body(&config(), headers, Body::from(body), NOW, None).await
    }

    fn bad_request(result: Result<AuthorizedBody, ApiError>) -> String {
        match result {
            Err(ApiError::BadRequest(message)) => message,
            Err(e) => panic!("expected a 400, got {e:?}"),
            Ok(_) => panic!("expected a 400, got the body"),
        }
    }

    #[tokio::test]
    async fn returns_the_authorization_bytes_and_hash() {
        let h = signed(&good_tags());
        let body = open(&headers(Some(&h), Some(X)), BODY).await.unwrap();
        assert_eq!(body.bytes, BODY.as_bytes());
        assert_eq!(body.hash.to_string(), X);
        assert!(body.authorization.covers(&body.hash));
    }

    #[tokio::test]
    async fn refuses_a_missing_authorization() {
        assert!(matches!(
            open(&headers(None, None), BODY).await,
            Err(ApiError::Unauthorized(_))
        ));
    }

    #[tokio::test]
    async fn refuses_an_authorization_for_another_domain() {
        let mut tags = good_tags().to_vec();
        tags.push(["server", "other.test"]);
        assert!(matches!(
            open(&headers(Some(&signed(&tags)), None), BODY).await,
            Err(ApiError::Unauthorized(_))
        ));
    }

    #[tokio::test]
    async fn refuses_a_claimed_hash_not_in_the_x_tag() {
        let h = signed(&good_tags());
        let other = BlobHash::of(b"other").to_string();
        assert_eq!(
            bad_request(open(&headers(Some(&h), Some(&other)), BODY).await),
            "X-SHA-256 does not match the authorization's x tag"
        );
    }

    #[tokio::test]
    async fn refuses_a_body_that_does_not_hash_to_the_x_tag_or_the_claim() {
        let h = signed(&good_tags());
        let message = "the body's sha256 does not match the authorization's x tag or X-SHA-256";
        assert_eq!(
            bad_request(open(&headers(Some(&h), None), "other").await),
            message
        );
        let other = BlobHash::of(b"other").to_string();
        let both = signed(&[
            ["t", "upload"],
            ["x", X],
            ["x", &other],
            ["expiration", "2000000"],
        ]);
        assert_eq!(
            bad_request(open(&headers(Some(&both), Some(X)), "other").await),
            message,
            "covered by the x tag but not the claim"
        );
    }
}
