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
    } = authorized_body(&parts.headers, body, at, &state.config, "upload").await?;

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

/// A request body whose hash the request's authorization covers.
pub(crate) struct AuthorizedBody {
    pub authorization: Authorization,
    pub bytes: Bytes,
    pub hash: BlobHash,
}

/// The start of every write that carries its blob in the body (upload and media): verifies the
/// authorization for `verb`, checks `X-SHA-256` against its `x` tag, reads the body up to
/// `max_blob_bytes`, and checks the body's hash against both.
///
/// # Errors
/// [`ApiError::Unauthorized`] as [`Authorization::from_headers`]; [`ApiError::BadRequest`] when
/// `X-SHA-256` is not a sha256 hash or not in the `x` tag, or the body's hash is not in the `x`
/// tag or differs from `X-SHA-256`; [`ApiError::TooLarge`] for a body over the limit.
pub(crate) async fn authorized_body(
    headers: &HeaderMap,
    body: Body,
    at: u64,
    config: &Config,
    verb: &str,
) -> Result<AuthorizedBody, ApiError> {
    let authorization = Authorization::from_headers(headers, at, config, verb)?;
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
    use crate::auth::AUTH_KIND;
    use crate::auth::testing::signed_header;
    use axum::body::Body;
    use axum::http::HeaderMap;
    use clap::Parser;

    const NOW: u64 = 1_000_000;
    /// sha256 of `hello`.
    const HELLO: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";
    /// sha256 of the empty string.
    const EMPTY: &str = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";

    fn config() -> Config {
        Config::parse_from(["blossom", "--public-url", "https://blobs.test"])
    }

    fn request(tags: &[[&str; 2]], claimed: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        let auth = signed_header(AUTH_KIND, tags, NOW - 1, false);
        headers.insert(header::AUTHORIZATION, auth.parse().unwrap());
        if let Some(claimed) = claimed {
            headers.insert("x-sha-256", claimed.parse().unwrap());
        }
        headers
    }

    fn upload_of(x: &str) -> Vec<[&str; 2]> {
        vec![["t", "upload"], ["x", x], ["expiration", "2000000"]]
    }

    async fn read(headers: &HeaderMap, body: &'static str) -> Result<AuthorizedBody, ApiError> {
        authorized_body(headers, Body::from(body), NOW, &config(), "upload").await
    }

    fn bad_request(result: Result<AuthorizedBody, ApiError>) -> String {
        match result {
            Err(ApiError::BadRequest(why)) => why,
            Err(other) => panic!("expected 400, got {other:?}"),
            Ok(_) => panic!("expected 400, got a body"),
        }
    }

    #[tokio::test]
    async fn returns_the_authorization_bytes_and_hash() {
        let body = read(&request(&upload_of(HELLO), Some(HELLO)), "hello")
            .await
            .unwrap();
        assert_eq!(&body.bytes[..], b"hello");
        assert_eq!(body.hash, BlobHash::parse(HELLO).unwrap());
        assert_eq!(body.authorization.owner().len(), 64);
    }

    #[tokio::test]
    async fn refuses_a_missing_authorization() {
        let mut headers = request(&upload_of(HELLO), None);
        headers.remove(header::AUTHORIZATION);
        let result = read(&headers, "hello").await;
        assert!(matches!(result, Err(ApiError::Unauthorized(_))));
    }

    #[tokio::test]
    async fn refuses_an_authorization_for_another_server() {
        let mut tags = upload_of(HELLO);
        tags.push(["server", "other.test"]);
        let result = read(&request(&tags, None), "hello").await;
        assert!(matches!(result, Err(ApiError::Unauthorized(_))));
    }

    #[tokio::test]
    async fn refuses_a_claimed_hash_the_x_tag_does_not_cover() {
        let why = bad_request(read(&request(&upload_of(HELLO), Some(EMPTY)), "hello").await);
        assert_eq!(why, "X-SHA-256 does not match the authorization's x tag");
    }

    #[tokio::test]
    async fn refuses_a_body_the_x_tag_does_not_cover() {
        let why = bad_request(read(&request(&upload_of(HELLO), None), "").await);
        assert_eq!(
            why,
            "the body's sha256 does not match the authorization's x tag or X-SHA-256"
        );
    }

    #[tokio::test]
    async fn refuses_a_body_that_does_not_match_the_claimed_hash() {
        let mut tags = upload_of(HELLO);
        tags.push(["x", EMPTY]);
        let why = bad_request(read(&request(&tags, Some(EMPTY)), "hello").await);
        assert_eq!(
            why,
            "the body's sha256 does not match the authorization's x tag or X-SHA-256"
        );
    }
}
