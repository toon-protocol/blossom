//! The paid write: what the upload, mirror and media routes share once each has turned its request
//! into bytes, a declared type, an owner and a payment.
//!
//! A route adapter calls [`Opened::open`] first, which verifies the payment statement and the
//! authorization, then (for a route that reads a body) [`Opened::match_hash`] on the bytes the
//! authorization covers, then [`Opened::accept`], which has Keeping accept the blob and answers
//! with its descriptor and `Sunset`. This module also owns the descriptor and `Sunset` formats,
//! which the public port's reads use too.

use axum::Json;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use serde::Serialize;

use crate::auth::Authorization;
use crate::error::ApiError;
use crate::hash::BlobHash;
use crate::keeping::{PaidBlob, Recorded};
use crate::payment::Payment;
use crate::state::{SharedState, now};

/// What a hash that does not match the authorization answers: each route keeps its own status.
#[derive(Clone, Copy, Debug)]
pub(crate) enum Mismatch {
    /// The client sent the wrong bytes or the wrong claim (upload, media): `400`.
    BadRequest,
    /// The source sent the wrong bytes (mirror): `409`.
    Conflict,
}

/// A paid write whose payment statement and authorization have been verified.
pub(crate) struct Opened {
    at: u64,
    payment: Payment,
    authorization: Authorization,
    claimed: Option<BlobHash>,
}

impl Opened {
    /// Verifies the payment statement and the authorization for `verb` in `headers`.
    ///
    /// # Errors
    /// [`ApiError::PaymentStatement`] or [`ApiError::Unauthorized`].
    pub(crate) fn open(
        state: &SharedState,
        headers: &HeaderMap,
        verb: &str,
    ) -> Result<Self, ApiError> {
        let at = now();
        Ok(Self {
            at,
            payment: crate::headers::payment_statement(headers)?,
            authorization: crate::auth::authorize(headers, at, &state.config.domain(), verb)?,
            claimed: None,
        })
    }

    /// Reads the `X-SHA-256` the client states, refusing one the authorization does not cover.
    ///
    /// # Errors
    /// [`ApiError::BadRequest`] when it is not a sha256 hash or not the authorization's `x` tag.
    pub(crate) fn with_claim(mut self, headers: &HeaderMap) -> Result<Self, ApiError> {
        self.claimed = crate::headers::claimed_hash(headers)?;
        if let Some(claimed) = &self.claimed
            && !self.authorization.covers(claimed)
        {
            return Err(ApiError::BadRequest(
                "X-SHA-256 does not match the authorization's x tag".into(),
            ));
        }
        Ok(self)
    }

    /// The time the write was opened, unix seconds.
    pub(crate) fn at(&self) -> u64 {
        self.at
    }

    /// Checks the bytes the authorization covers hash to its `x` tag (and to `X-SHA-256`).
    ///
    /// # Errors
    /// [`ApiError::BadRequest`] or [`ApiError::Conflict`] as `mismatch` says.
    pub(crate) fn match_hash(&self, hash: &BlobHash, mismatch: Mismatch) -> Result<(), ApiError> {
        if self.authorization.covers(hash) && self.claimed.as_ref().is_none_or(|c| c == hash) {
            return Ok(());
        }
        Err(match mismatch {
            Mismatch::BadRequest => ApiError::BadRequest(
                "the body's sha256 does not match the authorization's x tag or X-SHA-256".into(),
            ),
            Mismatch::Conflict => ApiError::Conflict(
                "the fetched bytes do not hash to the authorization's x tag".into(),
            ),
        })
    }

    /// Keeping accepts the blob (acceptance check, bytes and holding), held by the authorization's
    /// signer. Answers with the descriptor and `Sunset`: `201` when the holding is new.
    ///
    /// # Errors
    /// Whatever Keeping refuses with.
    pub(crate) async fn accept(
        self,
        state: &SharedState,
        bytes: axum::body::Bytes,
        content_type: String,
    ) -> Result<Response, ApiError> {
        let hash = BlobHash::of(&bytes);
        let blob = PaidBlob {
            hash: hash.clone(),
            bytes,
            content_type,
            owner: self.authorization.owner().to_owned(),
            payment: self.payment,
        };
        let size = blob.size();
        let at = self.at;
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
}

/// The `Sunset` header (RFC 8594): when a blob's retention ends. Both ports send it.
pub const SUNSET: HeaderName = HeaderName::from_static("sunset");

/// An HTTP-date `Sunset` header value for a unix-seconds expiry.
pub(crate) fn sunset_value(expires_at: u64) -> HeaderValue {
    let when = std::time::UNIX_EPOCH + std::time::Duration::from_secs(expires_at);
    HeaderValue::from_str(&httpdate::fmt_http_date(when))
        .unwrap_or_else(|_| HeaderValue::from_static(""))
}

// The BUD-02 blob descriptor, with BUD-08 `nip94` tags.

/// A BUD-02 blob descriptor with BUD-08 `nip94` tags.
#[derive(Debug, Serialize)]
pub struct Descriptor {
    pub url: String,
    pub sha256: String,
    pub size: u64,
    #[serde(rename = "type")]
    pub content_type: String,
    pub uploaded: u64,
    pub nip94: Vec<Vec<String>>,
}

impl Descriptor {
    #[must_use]
    pub fn new(
        public_url: &str,
        hash: &BlobHash,
        size: u64,
        content_type: String,
        uploaded: u64,
    ) -> Self {
        let url = blob_url(public_url, hash, &content_type);
        Self {
            nip94: vec![
                vec!["url".into(), url.clone()],
                vec!["m".into(), content_type.clone()],
                vec!["x".into(), hash.to_string()],
                vec!["size".into(), size.to_string()],
            ],
            url,
            sha256: hash.to_string(),
            size,
            content_type,
            uploaded,
        }
    }
}

fn blob_url(public_url: &str, hash: &BlobHash, content_type: &str) -> String {
    let essence = content_type.split(';').next().unwrap_or("").trim();
    match mime_guess::get_mime_extensions_str(essence).and_then(|e| e.first()) {
        Some(ext) => format!("{public_url}/{hash}.{ext}"),
        None => format!("{public_url}/{hash}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use crate::state::AppState;
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    use clap::Parser;
    use k256::schnorr::signature::hazmat::PrehashSigner;
    use k256::schnorr::{Signature, SigningKey};
    use sha2::{Digest, Sha256};

    fn state(dir: &std::path::Path) -> SharedState {
        let config = Config::parse_from([
            "blossom",
            "--public-url=https://blobs.test",
            &format!("--storage-dir={}", dir.display()),
            "--storage-cap-bytes=1000000",
        ]);
        AppState::open(config).unwrap()
    }

    fn authorization(verb: &str, hash: &BlobHash) -> String {
        let key = SigningKey::from_bytes(&[9u8; 32]).unwrap();
        let pubkey = hex::encode(key.verifying_key().to_bytes());
        let (created_at, content) = (now() - 10, "Upload blob");
        let tags = [
            vec!["t".to_owned(), verb.to_owned()],
            vec!["x".to_owned(), hash.to_string()],
            vec!["expiration".to_owned(), (now() + 600).to_string()],
        ];
        let id = Sha256::digest(
            serde_json::to_string(&(0, &pubkey, created_at, 24242, &tags, content)).unwrap(),
        );
        let sig: Signature = key.sign_prehash(&id).unwrap();
        let event = serde_json::json!({
            "id": hex::encode(id), "pubkey": pubkey, "created_at": created_at, "kind": 24242,
            "tags": tags, "content": content, "sig": hex::encode(sig.to_bytes()),
        });
        format!("Nostr {}", STANDARD.encode(event.to_string()))
    }

    fn headers(authorization: Option<String>, payment: bool) -> HeaderMap {
        let mut h = HeaderMap::new();
        if payment {
            h.insert("x-toon-payer", "0xchannelkey".parse().unwrap());
            h.insert("x-toon-amount", "1010".parse().unwrap());
            h.insert("x-toon-chain", "evm:31337".parse().unwrap());
        }
        if let Some(a) = authorization {
            h.insert("authorization", a.parse().unwrap());
        }
        h
    }

    #[tokio::test]
    async fn a_new_blob_is_201_and_the_same_bytes_again_are_200() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let bytes = axum::body::Bytes::from_static(b"some blob bytes");
        let h = headers(Some(authorization("upload", &BlobHash::of(&bytes))), true);
        let mut statuses = Vec::new();
        for _ in 0..2 {
            let opened = Opened::open(&state, &h, "upload").unwrap();
            opened
                .match_hash(&BlobHash::of(&bytes), Mismatch::BadRequest)
                .unwrap();
            let response = opened
                .accept(&state, bytes.clone(), "text/plain".into())
                .await
                .unwrap();
            assert!(response.headers().contains_key(SUNSET));
            statuses.push(response.status());
        }
        assert_eq!(statuses, [StatusCode::CREATED, StatusCode::OK]);
    }

    #[tokio::test]
    async fn opening_needs_a_payment_statement_and_an_authorization_for_the_verb() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let hash = BlobHash::of(b"x");
        let auth = authorization("upload", &hash);
        assert!(matches!(
            Opened::open(&state, &headers(Some(auth.clone()), false), "upload"),
            Err(ApiError::PaymentStatement)
        ));
        assert!(matches!(
            Opened::open(&state, &headers(None, true), "upload"),
            Err(ApiError::Unauthorized(_))
        ));
        assert!(matches!(
            Opened::open(&state, &headers(Some(auth), true), "media"),
            Err(ApiError::Unauthorized(_))
        ));
    }

    #[tokio::test]
    async fn a_hash_mismatch_keeps_each_routes_status() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let covered = BlobHash::of(b"covered");
        let other = BlobHash::of(b"other");
        let h = headers(Some(authorization("upload", &covered)), true);
        let opened = Opened::open(&state, &h, "upload").unwrap();
        assert!(opened.match_hash(&covered, Mismatch::BadRequest).is_ok());
        assert!(matches!(
            opened.match_hash(&other, Mismatch::BadRequest),
            Err(ApiError::BadRequest(_))
        ));
        assert!(matches!(
            opened.match_hash(&other, Mismatch::Conflict),
            Err(ApiError::Conflict(_))
        ));
    }

    #[tokio::test]
    async fn a_stated_x_sha_256_must_be_covered_and_match_the_body() {
        let dir = tempfile::tempdir().unwrap();
        let state = state(dir.path());
        let covered = BlobHash::of(b"covered");
        let other = BlobHash::of(b"other");
        let mut h = headers(Some(authorization("upload", &covered)), true);

        h.insert("x-sha-256", other.to_string().parse().unwrap());
        let opened = Opened::open(&state, &h, "upload").unwrap();
        assert!(matches!(
            opened.with_claim(&h),
            Err(ApiError::BadRequest(_))
        ));

        h.insert("x-sha-256", covered.to_string().parse().unwrap());
        let opened = Opened::open(&state, &h, "upload")
            .unwrap()
            .with_claim(&h)
            .unwrap();
        assert!(opened.match_hash(&covered, Mismatch::BadRequest).is_ok());
    }
}
