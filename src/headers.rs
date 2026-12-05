//! What a client states in request headers, read the same way by every route that reads it: the
//! upload, mirror and media routes and the preflight, so a preflight checks what the paid write
//! would.

use axum::http::HeaderMap;

use crate::error::ApiError;
use crate::hash::BlobHash;
use crate::payment::Payment;

/// The content type a client states in header `name`; `application/octet-stream` when it states
/// none. The preflight and the paid upload read it the same way, so they check the same type.
pub fn declared_type(headers: &HeaderMap, name: &str) -> String {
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
pub fn claimed_hash(headers: &HeaderMap) -> Result<Option<BlobHash>, ApiError> {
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

/// The connector's payment statement (`X-TOON-Payer` / `-Amount` / `-Chain`).
///
/// # Errors
/// [`ApiError::PaymentStatement`] when a header is missing, empty or malformed.
pub fn payment_statement(headers: &HeaderMap) -> Result<Payment, ApiError> {
    let text = |name: &str| {
        headers
            .get(name)
            .and_then(|v| v.to_str().ok())
            .ok_or(ApiError::PaymentStatement)
    };
    Payment::from_statement(
        text("x-toon-payer")?,
        text("x-toon-amount")?,
        text("x-toon-chain")?,
    )
}
