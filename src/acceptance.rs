//! The acceptance check every paid path runs, and the free preflight (`HEAD /upload`) runs too:
//! the takedown list, the blob size limit, the content-type allowlist and the total storage cap.

use axum::http::HeaderMap;

use crate::error::ApiError;
use crate::hash::BlobHash;

/// What a client says it will upload. A preflight that states no hash is checked as a new blob.
#[derive(Clone, Debug)]
pub struct Candidate {
    pub size: u64,
    pub content_type: String,
    pub hash: Option<BlobHash>,
}

/// The operator's limits on what is accepted, from the settings.
#[derive(Clone, Debug)]
pub struct Policy {
    pub max_blob_bytes: u64,
    /// The media types (essences) uploads may carry; none listed means any.
    pub allowed_content_types: Vec<String>,
    /// The total bytes the operator allows kept; unset refuses every upload.
    pub storage_cap_bytes: Option<u64>,
}

impl Policy {
    /// An empty setting (`TOON_BLOB_ALLOWED_CONTENT_TYPES=`) lists nothing, so it is no allowlist.
    #[must_use]
    pub fn new(
        max_blob_bytes: u64,
        allowed_content_types: Option<&[String]>,
        storage_cap_bytes: Option<u64>,
    ) -> Self {
        Self {
            max_blob_bytes,
            allowed_content_types: allowed_content_types
                .into_iter()
                .flatten()
                .map(|a| essence(a))
                .filter(|a| !a.is_empty())
                .collect(),
            storage_cap_bytes,
        }
    }
}

/// What Keeping knows about the candidate at the time of the check.
#[derive(Clone, Copy, Debug)]
pub struct Standing {
    /// The operator took the candidate's hash down.
    pub taken_down: bool,
    /// A live holding is already on the candidate's hash.
    pub already_kept: bool,
    /// The bytes kept now.
    pub kept_bytes: u64,
}

/// # Errors
/// [`ApiError::TakenDown`] for a hash the operator took down, [`ApiError::TooLarge`] over the
/// size limit, [`ApiError::UnsupportedType`] outside the allowlist, [`ApiError::StorageFull`] when
/// the cap is unset or the blob's bytes would not fit.
pub fn check(policy: &Policy, candidate: &Candidate, standing: &Standing) -> Result<(), ApiError> {
    if standing.taken_down {
        return Err(ApiError::TakenDown);
    }
    if candidate.size > policy.max_blob_bytes {
        return Err(ApiError::TooLarge(policy.max_blob_bytes));
    }
    let allowed = &policy.allowed_content_types;
    if !allowed.is_empty() && !allowed.contains(&essence(&candidate.content_type)) {
        return Err(ApiError::UnsupportedType(candidate.content_type.clone()));
    }
    let cap = policy.storage_cap_bytes.ok_or(ApiError::StorageFull)?;
    // Bytes already kept add nothing, so extending a holding is never refused for space.
    if !standing.already_kept && standing.kept_bytes.saturating_add(candidate.size) > cap {
        return Err(ApiError::StorageFull);
    }
    Ok(())
}

/// The media type without parameters, lowercased: `Text/Plain; charset=utf-8` is `text/plain`.
fn essence(content_type: &str) -> String {
    content_type
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase()
}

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

#[cfg(test)]
mod tests {
    use super::*;

    fn policy(cap: Option<u64>, allowed: Option<&[&str]>) -> Policy {
        let allowed: Option<Vec<String>> =
            allowed.map(|a| a.iter().map(|s| (*s).to_owned()).collect());
        Policy::new(100, allowed.as_deref(), cap)
    }

    fn candidate(size: u64, content_type: &str) -> Candidate {
        Candidate {
            size,
            content_type: content_type.into(),
            hash: None,
        }
    }

    const FRESH: Standing = Standing {
        taken_down: false,
        already_kept: false,
        kept_bytes: 0,
    };

    fn refusal(policy: &Policy, candidate: &Candidate, standing: &Standing) -> Option<ApiError> {
        check(policy, candidate, standing).err()
    }

    #[test]
    fn a_taken_down_hash_is_refused_first() {
        let standing = Standing {
            taken_down: true,
            ..FRESH
        };
        assert!(matches!(
            refusal(
                &policy(Some(1000), None),
                &candidate(1000, "x/y"),
                &standing
            ),
            Some(ApiError::TakenDown)
        ));
    }

    #[test]
    fn over_the_size_limit_is_refused_and_the_limit_itself_fits() {
        let p = policy(Some(1000), None);
        assert!(check(&p, &candidate(100, "a/b"), &FRESH).is_ok());
        assert!(matches!(
            refusal(&p, &candidate(101, "a/b"), &FRESH),
            Some(ApiError::TooLarge(100))
        ));
    }

    #[test]
    fn with_no_cap_set_everything_is_refused() {
        assert!(matches!(
            refusal(&policy(None, None), &candidate(1, "a/b"), &FRESH),
            Some(ApiError::StorageFull)
        ));
    }

    #[test]
    fn an_empty_allowlist_allows_any_type() {
        for allowed in [None, Some(&[][..]), Some(&[""][..]), Some(&[" ; "][..])] {
            assert!(check(&policy(Some(10), allowed), &candidate(1, "a/b"), &FRESH).is_ok());
        }
    }

    #[test]
    fn the_allowlist_matches_the_essence_ignoring_case_and_parameters() {
        let p = policy(Some(10), Some(&["Text/Plain ", "image/png"]));
        for ok in ["text/plain", "TEXT/PLAIN; charset=utf-8", " image/png"] {
            assert!(check(&p, &candidate(1, ok), &FRESH).is_ok(), "{ok}");
        }
        assert!(matches!(
            refusal(&p, &candidate(1, "text/html"), &FRESH),
            Some(ApiError::UnsupportedType(t)) if t == "text/html"
        ));
    }

    #[test]
    fn essence_drops_parameters_and_lowercases() {
        assert_eq!(essence("Text/Plain; charset=utf-8"), "text/plain");
        assert_eq!(essence(""), "");
    }

    #[test]
    fn the_cap_counts_kept_bytes_plus_the_candidate() {
        let p = policy(Some(50), None);
        let kept = |kept_bytes| Standing {
            kept_bytes,
            ..FRESH
        };
        assert!(check(&p, &candidate(10, "a/b"), &kept(40)).is_ok());
        assert!(matches!(
            refusal(&p, &candidate(11, "a/b"), &kept(40)),
            Some(ApiError::StorageFull)
        ));
        // The sum cannot wrap around the cap.
        assert!(matches!(
            refusal(&p, &candidate(10, "a/b"), &kept(u64::MAX)),
            Some(ApiError::StorageFull)
        ));
    }

    #[test]
    fn an_existing_blob_is_never_refused_for_space() {
        let standing = Standing {
            already_kept: true,
            kept_bytes: 50,
            ..FRESH
        };
        assert!(check(&policy(Some(50), None), &candidate(100, "a/b"), &standing).is_ok());
        // But an unset cap still refuses, and so do the other limits.
        assert!(check(&policy(None, None), &candidate(1, "a/b"), &standing).is_err());
        assert!(check(&policy(Some(50), None), &candidate(101, "a/b"), &standing).is_err());
    }
}
