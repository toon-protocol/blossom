//! The blob canister: bytes named by sha256 and one opaque record per holding.
//!
//! Its one invariant: a blob's bytes are held exactly while it has at least one record.
//! It knows no rule about retention, price or acceptance; the blob app owns those.

#![allow(clippy::needless_pass_by_value)] // the Candid decoder hands each argument over owned

use std::cell::RefCell;

use candid::{CandidType, Principal};
use ic_cdk::{init, query, update};
use ic_stable_structures::memory_manager::{MemoryId, MemoryManager, VirtualMemory};
use ic_stable_structures::{DefaultMemoryImpl, StableBTreeMap, StableCell, Storable};
use serde::Deserialize;
use sha2::{Digest, Sha256};

type Memory = VirtualMemory<DefaultMemoryImpl>;

const PERMITTED_MEMORY: MemoryId = MemoryId::new(0);
const BYTES_MEMORY: MemoryId = MemoryId::new(1);
const RECORDS_MEMORY: MemoryId = MemoryId::new(2);

const HASH_LEN: usize = 32;
/// A holding key and a record are small by design; the canister refuses anything larger.
pub const MAX_HOLDING_KEY_LEN: usize = 1024;
pub const MAX_RECORD_LEN: usize = 64 * 1024;

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub enum KeepError {
    HashMismatch,
    BadHash,
    TooLarge,
}

/// The bytes, kept as one value per hash.
type Bytes = StableBTreeMap<[u8; HASH_LEN], Blob, Memory>;
/// The records, keyed by the hash followed by the holding key, so one hash's records are contiguous.
type Records = StableBTreeMap<RecordKey, Blob, Memory>;

/// A byte string stored as itself, with no length bound.
#[derive(Clone, Debug)]
struct Blob(Vec<u8>);

impl Storable for Blob {
    fn to_bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        std::borrow::Cow::Borrowed(&self.0)
    }
    fn into_bytes(self) -> Vec<u8> {
        self.0
    }
    fn from_bytes(bytes: std::borrow::Cow<'_, [u8]>) -> Self {
        Self(bytes.into_owned())
    }
    const BOUND: ic_stable_structures::storable::Bound =
        ic_stable_structures::storable::Bound::Unbounded;
}

#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord)]
struct RecordKey(Vec<u8>);

impl RecordKey {
    fn new(hash: &[u8; HASH_LEN], holding_key: &str) -> Self {
        let mut key = Vec::with_capacity(HASH_LEN + holding_key.len());
        key.extend_from_slice(hash);
        key.extend_from_slice(holding_key.as_bytes());
        Self(key)
    }
}

impl Storable for RecordKey {
    fn to_bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        std::borrow::Cow::Borrowed(&self.0)
    }
    fn into_bytes(self) -> Vec<u8> {
        self.0
    }
    fn from_bytes(bytes: std::borrow::Cow<'_, [u8]>) -> Self {
        Self(bytes.into_owned())
    }
    const BOUND: ic_stable_structures::storable::Bound =
        ic_stable_structures::storable::Bound::Unbounded;
}

struct State {
    permitted: StableCell<Blob, Memory>,
    bytes: Bytes,
    records: Records,
}

thread_local! {
    static MEMORY_MANAGER: RefCell<MemoryManager<DefaultMemoryImpl>> =
        RefCell::new(MemoryManager::init(DefaultMemoryImpl::default()));
    static STATE: RefCell<State> = RefCell::new(MEMORY_MANAGER.with_borrow(|m| State {
        permitted: StableCell::init(m.get(PERMITTED_MEMORY), Blob(Vec::new())),
        bytes: Bytes::init(m.get(BYTES_MEMORY)),
        records: Records::init(m.get(RECORDS_MEMORY)),
    }));
}

#[init]
fn init(permitted: Principal) {
    STATE.with_borrow_mut(|s| s.permitted.set(Blob(permitted.as_slice().to_vec())));
}

/// Rejects every caller but the permitted identity.
fn require_permitted() {
    let caller = ic_cdk::api::msg_caller();
    let allowed = STATE.with_borrow(|s| s.permitted.get().0 == caller.as_slice());
    if !allowed {
        ic_cdk::trap("caller is not the permitted identity");
    }
}

fn hash_key(hash: &[u8]) -> Result<[u8; HASH_LEN], KeepError> {
    hash.try_into().map_err(|_| KeepError::BadHash)
}

#[update]
fn keep(
    hash: Vec<u8>,
    bytes: Vec<u8>,
    holding_key: String,
    record: Vec<u8>,
) -> Result<(), KeepError> {
    require_permitted();
    let hash = hash_key(&hash)?;
    if holding_key.len() > MAX_HOLDING_KEY_LEN || record.len() > MAX_RECORD_LEN {
        return Err(KeepError::TooLarge);
    }
    if Sha256::digest(&bytes).as_slice() != hash {
        return Err(KeepError::HashMismatch);
    }
    STATE.with_borrow_mut(|s| {
        if !s.bytes.contains_key(&hash) {
            s.bytes.insert(hash, Blob(bytes));
        }
        s.records
            .insert(RecordKey::new(&hash, &holding_key), Blob(record));
    });
    Ok(())
}

#[query]
fn fetch(hash: Vec<u8>) -> Option<Vec<u8>> {
    require_permitted();
    let hash = hash_key(&hash).ok()?;
    STATE.with_borrow(|s| s.bytes.get(&hash).map(|b| b.0))
}

#[update]
fn end(hash: Vec<u8>, holding_key: String) -> bool {
    require_permitted();
    let Ok(hash) = hash_key(&hash) else {
        return false;
    };
    STATE.with_borrow_mut(|s| {
        if s.records
            .remove(&RecordKey::new(&hash, &holding_key))
            .is_none()
        {
            return false;
        }
        let first = RecordKey(hash.to_vec());
        let any_left = s
            .records
            .range(first..)
            .next()
            .is_some_and(|entry| entry.key().0.starts_with(&hash));
        if !any_left {
            s.bytes.remove(&hash);
        }
        true
    })
}

ic_cdk::export_candid!();

#[cfg(test)]
mod tests {
    use candid_parser::utils::{CandidSource, service_equal};

    /// The checked-in Candid file is the interface; the code must export exactly it.
    #[test]
    fn candid_file_matches_the_code() {
        let exported = super::__export_service();
        service_equal(
            CandidSource::Text(&exported),
            CandidSource::File(std::path::Path::new("blob.did")),
        )
        .expect("blob.did differs from the interface the code exports");
    }
}
