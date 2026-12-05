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
const TOTALS_MEMORY: MemoryId = MemoryId::new(3);

const HASH_LEN: usize = 32;
/// A holding key and a record are small by design; the canister refuses anything larger.
const MAX_HOLDING_KEY_LEN: usize = 1024;
const MAX_RECORD_LEN: usize = 64 * 1024;

/// The most records one page returns, however large the caller asks for.
const MAX_PAGE_RECORDS: usize = 1000;
/// A page stops adding records once their keys and records add up to this many bytes, so a reply
/// stays well under the 2 MiB message limit. It always holds at least one record, even at limit 0.
const MAX_PAGE_BYTES: usize = 1024 * 1024;

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub enum KeepError {
    HashMismatch,
    BadHash,
    TooLarge,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub enum SetRecordError {
    BadHash,
    TooLarge,
    NotHeld,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub struct HoldingRecord {
    pub hash: Vec<u8>,
    pub holding_key: String,
    pub record: Vec<u8>,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub struct Page {
    pub records: Vec<HoldingRecord>,
    /// The cursor for the next page; absent on the last.
    pub next: Option<Vec<u8>>,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
pub struct Status {
    pub cycles: candid::Nat,
    pub bytes_held: u64,
    pub blob_count: u64,
}

/// The bytes, kept as one value per hash.
type Bytes = StableBTreeMap<[u8; HASH_LEN], Blob, Memory>;
/// The records, keyed by the hash followed by the holding key, so one hash's records are contiguous.
type Records = StableBTreeMap<RecordKey, Blob, Memory>;

/// Stores a newtype over `Vec<u8>` as its bytes, with no length bound.
macro_rules! storable_as_bytes {
    ($t:ty) => {
        impl Storable for $t {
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
    };
}

/// A byte string stored as itself, with no length bound.
#[derive(Clone, Debug)]
struct Blob(Vec<u8>);

storable_as_bytes!(Blob);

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

storable_as_bytes!(RecordKey);

/// How much the canister holds, kept in step with the bytes map.
#[derive(Clone, Copy, Default)]
struct Totals {
    bytes_held: u64,
    blob_count: u64,
}

impl Storable for Totals {
    fn to_bytes(&self) -> std::borrow::Cow<'_, [u8]> {
        let mut out = Vec::with_capacity(16);
        out.extend_from_slice(&self.bytes_held.to_le_bytes());
        out.extend_from_slice(&self.blob_count.to_le_bytes());
        std::borrow::Cow::Owned(out)
    }
    fn into_bytes(self) -> Vec<u8> {
        self.to_bytes().into_owned()
    }
    fn from_bytes(bytes: std::borrow::Cow<'_, [u8]>) -> Self {
        Self {
            bytes_held: u64::from_le_bytes(bytes[..8].try_into().unwrap()),
            blob_count: u64::from_le_bytes(bytes[8..16].try_into().unwrap()),
        }
    }
    const BOUND: ic_stable_structures::storable::Bound =
        ic_stable_structures::storable::Bound::Bounded {
            max_size: 16,
            is_fixed_size: true,
        };
}

impl State {
    fn add_blob(&mut self, hash: [u8; HASH_LEN], bytes: Blob) {
        let mut totals = *self.totals.get();
        totals.bytes_held += bytes.0.len() as u64;
        totals.blob_count += 1;
        self.totals.set(totals);
        self.bytes.insert(hash, bytes);
    }

    fn drop_blob(&mut self, hash: &[u8; HASH_LEN]) {
        if let Some(bytes) = self.bytes.remove(hash) {
            let mut totals = *self.totals.get();
            totals.bytes_held -= bytes.0.len() as u64;
            totals.blob_count -= 1;
            self.totals.set(totals);
        }
    }

    /// The record keys of one hash, in order.
    fn keys_of(&self, hash: &[u8; HASH_LEN]) -> Vec<RecordKey> {
        self.records
            .range(RecordKey(hash.to_vec())..)
            .map(|entry| entry.key().clone())
            .take_while(|key| key.0.starts_with(hash))
            .collect()
    }
}

struct State {
    permitted: StableCell<Blob, Memory>,
    totals: StableCell<Totals, Memory>,
    bytes: Bytes,
    records: Records,
}

thread_local! {
    static MEMORY_MANAGER: RefCell<MemoryManager<DefaultMemoryImpl>> =
        RefCell::new(MemoryManager::init(DefaultMemoryImpl::default()));
    static STATE: RefCell<State> = RefCell::new(MEMORY_MANAGER.with_borrow(|m| State {
        permitted: StableCell::init(m.get(PERMITTED_MEMORY), Blob(Vec::new())),
        totals: StableCell::init(m.get(TOTALS_MEMORY), Totals::default()),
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

fn parse_hash(hash: &[u8]) -> Result<[u8; HASH_LEN], KeepError> {
    hash.try_into().map_err(|_| KeepError::BadHash)
}

#[update]
fn keep(
    hash: Vec<u8>,
    bytes: Vec<u8>,
    holding_key: String,
    holding_record: Vec<u8>,
) -> Result<(), KeepError> {
    require_permitted();
    let hash = parse_hash(&hash)?;
    if holding_key.len() > MAX_HOLDING_KEY_LEN || holding_record.len() > MAX_RECORD_LEN {
        return Err(KeepError::TooLarge);
    }
    if Sha256::digest(&bytes).as_slice() != hash {
        return Err(KeepError::HashMismatch);
    }
    STATE.with_borrow_mut(|s| {
        if !s.bytes.contains_key(&hash) {
            s.add_blob(hash, Blob(bytes));
        }
        s.records
            .insert(RecordKey::new(&hash, &holding_key), Blob(holding_record));
    });
    Ok(())
}

#[query]
fn fetch(hash: Vec<u8>) -> Option<Vec<u8>> {
    require_permitted();
    let hash = parse_hash(&hash).ok()?;
    STATE.with_borrow(|s| s.bytes.get(&hash).map(|b| b.0))
}

#[update]
fn end(hash: Vec<u8>, holding_key: String) -> bool {
    require_permitted();
    let Ok(hash) = parse_hash(&hash) else {
        return false;
    };
    STATE.with_borrow_mut(|s| {
        if s.records
            .remove(&RecordKey::new(&hash, &holding_key))
            .is_none()
        {
            return false;
        }
        let any_left = s
            .records
            .range(RecordKey(hash.to_vec())..)
            .next()
            .is_some_and(|entry| entry.key().0.starts_with(&hash));
        if !any_left {
            s.drop_blob(&hash);
        }
        true
    })
}

/// Sets the record for a holding on a blob already held, without resending the bytes.
#[update]
fn set_record(
    hash: Vec<u8>,
    holding_key: String,
    holding_record: Vec<u8>,
) -> Result<(), SetRecordError> {
    require_permitted();
    let hash = hash.try_into().map_err(|_| SetRecordError::BadHash)?;
    if holding_key.len() > MAX_HOLDING_KEY_LEN || holding_record.len() > MAX_RECORD_LEN {
        return Err(SetRecordError::TooLarge);
    }
    STATE.with_borrow_mut(|s| {
        if !s.bytes.contains_key(&hash) {
            return Err(SetRecordError::NotHeld);
        }
        s.records
            .insert(RecordKey::new(&hash, &holding_key), Blob(holding_record));
        Ok(())
    })
}

/// Removes a blob's bytes and every record on it. True if the blob was held.
#[update]
fn remove(hash: Vec<u8>) -> bool {
    require_permitted();
    let Ok(hash) = parse_hash(&hash) else {
        return false;
    };
    STATE.with_borrow_mut(|s| {
        for key in s.keys_of(&hash) {
            s.records.remove(&key);
        }
        let held = s.bytes.contains_key(&hash);
        s.drop_blob(&hash);
        held
    })
}

/// One page of records in key order, strictly after the cursor `after` (the `next` of the page before).
fn page(after: Option<Vec<u8>>, limit: u64) -> Page {
    use std::ops::Bound::{Excluded, Unbounded};
    let limit = usize::try_from(limit).map_or(MAX_PAGE_RECORDS, |l| l.min(MAX_PAGE_RECORDS));
    let start = after.map_or(Unbounded, |k| Excluded(RecordKey(k)));
    STATE.with_borrow(|s| {
        let mut records = Vec::new();
        let mut size = 0;
        let mut last = None;
        let mut more = false;
        for entry in s.records.range((start, Unbounded)) {
            let (key, record) = (entry.key(), entry.value());
            let entry_size = key.0.len() + record.0.len();
            if !records.is_empty() && (records.len() >= limit || size + entry_size > MAX_PAGE_BYTES)
            {
                more = true;
                break;
            }
            size += entry_size;
            last = Some(key.0.clone());
            records.push(HoldingRecord {
                hash: key.0[..HASH_LEN].to_vec(),
                holding_key: String::from_utf8_lossy(&key.0[HASH_LEN..]).into_owned(),
                record: record.0,
            });
        }
        Page {
            records,
            next: if more { last } else { None },
        }
    })
}

/// Lists records, paged, as a query: fast, but not certified by consensus.
#[query]
fn list_records(after: Option<Vec<u8>>, limit: u64) -> Page {
    require_permitted();
    page(after, limit)
}

/// The same listing as an update call, which goes through consensus, so a rebuild can trust it.
#[update]
fn list_records_certified(after: Option<Vec<u8>>, limit: u64) -> Page {
    require_permitted();
    page(after, limit)
}

#[query]
fn status() -> Status {
    require_permitted();
    let totals = STATE.with_borrow(|s| *s.totals.get());
    Status {
        cycles: ic_cdk::api::canister_cycle_balance().into(),
        bytes_held: totals.bytes_held,
        blob_count: totals.blob_count,
    }
}

/// Replaces the permitted identity. Only a controller of the canister may; the permitted identity
/// gets no say, so an operator can replace a server's key.
#[update]
fn set_permitted(permitted: Principal) {
    if !ic_cdk::api::is_controller(&ic_cdk::api::msg_caller()) {
        ic_cdk::trap("caller is not a controller");
    }
    STATE.with_borrow_mut(|s| s.permitted.set(Blob(permitted.as_slice().to_vec())));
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
