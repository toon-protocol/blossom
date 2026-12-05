//! BUD-11 authorization: a kind 24242 Nostr event in `Authorization: Nostr <base64>`.

use axum::http::{HeaderMap, header};
use base64::Engine;
use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use nostr::event::{Event, Tag};

use crate::config::Config;
use crate::error::ApiError;
use crate::hash::BlobHash;

pub(crate) const AUTH_KIND: u16 = 24242;

/// Reads a NIP-01 event. Its `pubkey` must be 64 lowercase hex characters, as NIP-01 writes it:
/// the `nostr` crate would also take an `npub` or a `nostr:` URI there.
pub(crate) fn read_event(json: &[u8]) -> Option<Event> {
    #[derive(serde::Deserialize)]
    struct Pubkey<'a> {
        pubkey: &'a str,
    }
    let Pubkey { pubkey } = serde_json::from_slice(json).ok()?;
    let lowercase_hex = pubkey.len() == 64
        && pubkey
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b));
    lowercase_hex.then(|| Event::from_json(json).ok()).flatten()
}

/// Whether the event's id is the hash of its content and its signature is its pubkey's.
pub(crate) fn verify_event(event: &Event) -> Result<(), &'static str> {
    event
        .verify()
        .map_err(|_| "the event's id or signature is wrong")
}

/// A verified authorization: who signed it, and which blob hashes it covers.
#[derive(Debug)]
pub struct Authorization {
    owner: String,
    hashes: Vec<BlobHash>,
}

impl Authorization {
    /// The signer's pubkey (64 hex characters). This is the blob's owner.
    #[must_use]
    pub fn owner(&self) -> &str {
        &self.owner
    }

    #[must_use]
    pub fn covers(&self, hash: &BlobHash) -> bool {
        self.hashes.contains(hash)
    }

    /// Verifies a request's `Authorization` header for the action `verb` at time `now`, on the
    /// server `config` describes. This is the only place a route reads that header, so every
    /// route checks the same things.
    ///
    /// # Errors
    /// As [`Authorization::verify_for`].
    pub fn from_headers(
        headers: &HeaderMap,
        now: u64,
        config: &Config,
        verb: &str,
    ) -> Result<Self, ApiError> {
        let value = headers
            .get(header::AUTHORIZATION)
            .and_then(|v| v.to_str().ok());
        Self::verify_for(value, now, &config.domain(), verb)
    }

    /// Verifies the `Authorization` header value for an upload at time `now` (unix seconds).
    /// `domain` is this server's lowercase domain name: an authorization that carries `server`
    /// tags must name it in one of them.
    ///
    /// # Errors
    /// As [`Authorization::verify_for`] with the verb `upload`.
    pub fn verify(header: Option<&str>, now: u64, domain: &str) -> Result<Self, ApiError> {
        Self::verify_for(header, now, domain, "upload")
    }

    /// Verifies the `Authorization` header value for the action `verb` at time `now`, on the
    /// server whose lowercase domain name is `domain`.
    ///
    /// # Errors
    /// [`ApiError::Unauthorized`] when the header is absent or malformed, the signature or id is
    /// wrong, the kind is not 24242, `created_at` is in the future, `expiration` is missing or
    /// past, `t` is not `verb`, there is no `x` tag holding a sha256 hash, or `server` tags are
    /// present and none names `domain`.
    pub fn verify_for(
        header: Option<&str>,
        now: u64,
        domain: &str,
        verb: &str,
    ) -> Result<Self, ApiError> {
        let denied = |why: &str| ApiError::Unauthorized(format!("invalid authorization: {why}"));
        let header =
            header.ok_or_else(|| ApiError::Unauthorized("authorization required".into()))?;
        let encoded = header
            .strip_prefix("Nostr ")
            .ok_or_else(|| denied("expected `Nostr <base64 event>`"))?
            .trim();
        let json = STANDARD
            .decode(encoded)
            .or_else(|_| URL_SAFE_NO_PAD.decode(encoded.trim_end_matches('=')))
            .map_err(|_| denied("not base64"))?;
        let event = read_event(&json).ok_or_else(|| denied("not an event"))?;

        if event.kind.as_u16() != AUTH_KIND {
            return Err(denied("kind must be 24242"));
        }
        if event.created_at.as_secs() > now {
            return Err(denied("created_at is in the future"));
        }
        let tag = |name: &'static str| {
            event
                .tags
                .iter()
                .map(Tag::as_slice)
                .filter(move |t| t.first().map(String::as_str) == Some(name))
        };
        let expiration = tag("expiration")
            .find_map(|t| t.get(1)?.parse::<u64>().ok())
            .ok_or_else(|| denied("no expiration tag"))?;
        if expiration <= now {
            return Err(denied("expired"));
        }
        if !tag("t").any(|t| t.get(1).map(String::as_str) == Some(verb)) {
            return Err(denied(&format!("not authorized for {verb}")));
        }
        let mut servers = tag("server").filter_map(|t| t.get(1)).peekable();
        if servers.peek().is_some() && !servers.any(|s| s.eq_ignore_ascii_case(domain)) {
            return Err(denied("not scoped to this server"));
        }
        let hashes: Vec<BlobHash> = tag("x")
            .filter_map(|t| BlobHash::parse(t.get(1)?))
            .collect();
        if hashes.is_empty() {
            return Err(denied("no x tag with a sha256 hash"));
        }
        verify_event(&event).map_err(denied)?;
        Ok(Self {
            owner: event.pubkey.to_hex(),
            hashes,
        })
    }
}

/// Signed authorization headers for unit tests in this crate.
#[cfg(test)]
pub(crate) mod testing {
    use base64::Engine;
    use base64::engine::general_purpose::STANDARD;
    use k256::schnorr::signature::hazmat::PrehashSigner;
    use k256::schnorr::{Signature, SigningKey};
    use sha2::{Digest, Sha256};

    /// An `Authorization` header value: an event of `kind` with `tags`, signed by a fixed key.
    /// `tamper` changes the content after signing.
    pub(crate) fn signed_header(
        kind: u16,
        tags: &[[&str; 2]],
        created_at: u64,
        tamper: bool,
    ) -> String {
        let key = SigningKey::from_bytes(&[7u8; 32]).unwrap();
        let pubkey = hex::encode(key.verifying_key().to_bytes());
        let tags: Vec<Vec<String>> = tags
            .iter()
            .map(|t| t.iter().map(|s| (*s).to_owned()).collect())
            .collect();
        let content = "Upload";
        let id = Sha256::digest(
            serde_json::to_string(&(0, &pubkey, created_at, kind, &tags, content)).unwrap(),
        );
        let sig: Signature = key.sign_prehash(&id).unwrap();
        let content = if tamper { "Tampered" } else { content };
        let event = serde_json::json!({
            "id": hex::encode(id), "pubkey": pubkey, "created_at": created_at, "kind": kind,
            "tags": tags, "content": content, "sig": hex::encode(sig.to_bytes()),
        });
        format!("Nostr {}", STANDARD.encode(event.to_string()))
    }
}

#[cfg(test)]
mod tests {
    use super::testing::signed_header as header;
    use super::*;

    const NOW: u64 = 1_000_000;

    const X: &str = "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824";

    fn good_tags() -> [[&'static str; 2]; 3] {
        [["t", "upload"], ["x", X], ["expiration", "2000000"]]
    }

    fn config(public_url: &str) -> Config {
        use clap::Parser;
        Config::parse_from(["blossom", "--public-url", public_url])
    }

    fn headers(value: Option<&str>) -> HeaderMap {
        let mut headers = HeaderMap::new();
        if let Some(value) = value {
            headers.insert(header::AUTHORIZATION, value.parse().unwrap());
        }
        headers
    }

    fn unauthorized(result: Result<Authorization, ApiError>) -> String {
        match result {
            Err(ApiError::Unauthorized(why)) => why,
            other => panic!("expected 401, got {other:?}"),
        }
    }

    #[test]
    fn from_headers_reads_the_authorization_header() {
        let h = header(AUTH_KIND, &good_tags(), NOW - 1, false);
        let auth = Authorization::from_headers(
            &headers(Some(&h)),
            NOW,
            &config("https://blobs.test"),
            "upload",
        )
        .unwrap();
        assert!(auth.covers(&BlobHash::parse(X).unwrap()));
    }

    #[test]
    fn from_headers_refuses_a_missing_header() {
        let why = unauthorized(Authorization::from_headers(
            &headers(None),
            NOW,
            &config("https://blobs.test"),
            "upload",
        ));
        assert_eq!(why, "authorization required");
    }

    #[test]
    fn from_headers_checks_server_tags_against_the_configured_domain() {
        let mut tags = good_tags().to_vec();
        tags.push(["server", "blobs.test"]);
        let h = header(AUTH_KIND, &tags, NOW - 1, false);
        let on = |url| Authorization::from_headers(&headers(Some(&h)), NOW, &config(url), "upload");
        assert!(on("https://Blobs.Test:8443/path").is_ok());
        let why = unauthorized(on("https://other.test"));
        assert_eq!(why, "invalid authorization: not scoped to this server");
    }

    #[test]
    fn from_headers_checks_the_action() {
        let h = header(AUTH_KIND, &good_tags(), NOW - 1, false);
        let for_verb = |verb| {
            Authorization::from_headers(
                &headers(Some(&h)),
                NOW,
                &config("https://blobs.test"),
                verb,
            )
        };
        assert!(for_verb("upload").is_ok());
        let why = unauthorized(for_verb("delete"));
        assert_eq!(why, "invalid authorization: not authorized for delete");
    }

    #[test]
    fn accepts_a_valid_authorization() {
        let h = header(AUTH_KIND, &good_tags(), NOW - 1, false);
        let auth = Authorization::verify(Some(&h), NOW, "blobs.test").unwrap();
        assert_eq!(auth.owner().len(), 64);
    }

    #[test]
    fn a_verb_authorization_is_only_good_for_that_verb() {
        let h = header(
            AUTH_KIND,
            &[["t", "delete"], ["x", X], ["expiration", "2000000"]],
            NOW - 1,
            false,
        );
        assert!(Authorization::verify_for(Some(&h), NOW, "blobs.test", "delete").is_ok());
        assert!(Authorization::verify_for(Some(&h), NOW, "blobs.test", "upload").is_err());
        assert!(Authorization::verify(Some(&h), NOW, "blobs.test").is_err());
    }

    #[test]
    fn server_tags_must_name_this_server() {
        let with = |servers: &[&'static str]| {
            let mut tags = good_tags().to_vec();
            tags.extend(servers.iter().map(|s| ["server", *s]));
            let h = header(AUTH_KIND, &tags, NOW - 1, false);
            Authorization::verify(Some(&h), NOW, "blobs.test").is_ok()
        };
        assert!(with(&[]), "no server tag means any server");
        assert!(with(&["other.test", "Blobs.Test"]));
        assert!(!with(&["other.test"]));
    }

    /// `header`'s event with its `pubkey` field rewritten, the id and signature left as signed.
    fn with_pubkey(header: &str, rewrite: impl Fn(&str) -> String) -> String {
        let json = STANDARD
            .decode(header.strip_prefix("Nostr ").unwrap())
            .unwrap();
        let mut event: serde_json::Value = serde_json::from_slice(&json).unwrap();
        event["pubkey"] = rewrite(event["pubkey"].as_str().unwrap()).into();
        format!("Nostr {}", STANDARD.encode(event.to_string()))
    }

    #[test]
    fn a_pubkey_not_in_lowercase_hex_is_refused() {
        use nostr::key::PublicKey;
        use nostr::nips::nip19::ToBech32;
        let h = header(AUTH_KIND, &good_tags(), NOW - 1, false);
        let npub = |hex: &str| PublicKey::from_hex(hex).unwrap().to_bech32().unwrap();
        for rewritten in [
            with_pubkey(&h, str::to_uppercase),
            with_pubkey(&h, npub),
            with_pubkey(&h, |hex| format!("nostr:{}", npub(hex))),
        ] {
            assert!(Authorization::verify(Some(&rewritten), NOW, "blobs.test").is_err());
        }
    }

    #[test]
    fn refuses_each_defect() {
        let v = |h: &str| Authorization::verify(Some(h), NOW, "blobs.test").is_err();
        assert!(Authorization::verify(None, NOW, "blobs.test").is_err());
        assert!(v("Bearer x"));
        assert!(v(&header(AUTH_KIND, &good_tags(), NOW - 1, true)));
        assert!(v(&header(1, &good_tags(), NOW - 1, false)));
        assert!(v(&header(AUTH_KIND, &good_tags(), NOW + 5, false)));
        assert!(v(&header(
            AUTH_KIND,
            &[["t", "delete"], ["x", X], ["expiration", "2000000"]],
            NOW - 1,
            false
        )));
        assert!(v(&header(
            AUTH_KIND,
            &[["t", "upload"], ["x", X], ["expiration", "999"]],
            NOW - 1,
            false
        )));
        assert!(v(&header(
            AUTH_KIND,
            &[["t", "upload"], ["x", X]],
            NOW - 1,
            false
        )));
        assert!(v(&header(
            AUTH_KIND,
            &[["t", "upload"], ["expiration", "2000000"]],
            NOW - 1,
            false
        )));
    }
}
