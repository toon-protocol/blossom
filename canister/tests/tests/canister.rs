//! The blob canister's wasm, installed under `PocketIC` and called only through its Candid interface.
//! Everything runs on `PocketIC`'s local network; nothing here can reach mainnet.

use std::path::PathBuf;
use std::time::Instant;

use candid::{CandidType, Principal, decode_one, encode_args, encode_one};
use pocket_ic::{PocketIc, PocketIcBuilder, RejectResponse};
use serde::Deserialize;
use sha2::{Digest, Sha256};

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
enum KeepError {
    HashMismatch,
    BadHash,
    TooLarge,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq)]
enum SetRecordError {
    BadHash,
    TooLarge,
    NotHeld,
}

#[derive(CandidType, Deserialize, Debug, PartialEq, Eq, Clone)]
struct HoldingRecord {
    hash: Vec<u8>,
    holding_key: String,
    record: Vec<u8>,
}

#[derive(CandidType, Deserialize, Debug)]
struct Page {
    records: Vec<HoldingRecord>,
    next: Option<Vec<u8>>,
}

#[derive(CandidType, Deserialize, Debug)]
struct Status {
    cycles: candid::Nat,
    bytes_held: u64,
    blob_count: u64,
}

struct Harness {
    pic: PocketIc,
    canister: Principal,
    permitted: Principal,
    controller: Principal,
}

fn wasm() -> Vec<u8> {
    let path = std::env::var("BLOB_CANISTER_WASM").map_or_else(
        |_| {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("../target/wasm32-unknown-unknown/release/blob_canister.wasm")
        },
        PathBuf::from,
    );
    std::fs::read(&path)
        .unwrap_or_else(|e| panic!("build the wasm first ({}): {e}", path.display()))
}

fn principal(n: u8) -> Principal {
    Principal::self_authenticating([n])
}

/// `len` bytes that don't repeat in short runs, so a large blob can't compress into a small one.
fn pseudo_random_bytes(len: usize) -> Vec<u8> {
    (0u32..)
        .map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8)
        .take(len)
        .collect()
}

impl Harness {
    fn new() -> Self {
        let pic = PocketIcBuilder::new().with_application_subnet().build();
        let permitted = principal(1);
        let controller = principal(9);
        let canister = pic.create_canister_with_settings(Some(controller), None);
        pic.add_cycles(canister, 100_000_000_000_000);
        pic.install_canister(
            canister,
            wasm(),
            encode_one(permitted).unwrap(),
            Some(controller),
        );
        Self {
            pic,
            canister,
            permitted,
            controller,
        }
    }

    fn keep_as(
        &self,
        caller: Principal,
        hash: &[u8],
        bytes: &[u8],
        key: &str,
        record: &[u8],
    ) -> Result<Result<(), KeepError>, RejectResponse> {
        let arg = encode_args((
            hash.to_vec(),
            bytes.to_vec(),
            key.to_string(),
            record.to_vec(),
        ))
        .unwrap();
        self.pic
            .update_call(self.canister, caller, "keep", arg)
            .map(|r| decode_one(&r).unwrap())
    }

    fn keep(&self, bytes: &[u8], key: &str) -> Result<(), KeepError> {
        self.keep_as(
            self.permitted,
            &Sha256::digest(bytes),
            bytes,
            key,
            b"record",
        )
        .unwrap()
    }

    fn fetch_as(&self, caller: Principal, hash: &[u8]) -> Result<Option<Vec<u8>>, RejectResponse> {
        let arg = encode_one(hash.to_vec()).unwrap();
        self.pic
            .query_call(self.canister, caller, "fetch", arg)
            .map(|r| decode_one(&r).unwrap())
    }

    fn fetch(&self, bytes: &[u8]) -> Option<Vec<u8>> {
        self.fetch_as(self.permitted, &Sha256::digest(bytes))
            .unwrap()
    }

    fn end_as(&self, caller: Principal, hash: &[u8], key: &str) -> Result<bool, RejectResponse> {
        let arg = encode_args((hash.to_vec(), key.to_string())).unwrap();
        self.pic
            .update_call(self.canister, caller, "end", arg)
            .map(|r| decode_one(&r).unwrap())
    }

    fn end(&self, bytes: &[u8], key: &str) -> bool {
        self.end_as(self.permitted, &Sha256::digest(bytes), key)
            .unwrap()
    }

    fn set_record_as(
        &self,
        caller: Principal,
        hash: &[u8],
        key: &str,
        record: &[u8],
    ) -> Result<Result<(), SetRecordError>, RejectResponse> {
        let arg = encode_args((hash.to_vec(), key.to_string(), record.to_vec())).unwrap();
        self.pic
            .update_call(self.canister, caller, "set_record", arg)
            .map(|r| decode_one(&r).unwrap())
    }

    fn set_record(&self, bytes: &[u8], key: &str, record: &[u8]) -> Result<(), SetRecordError> {
        self.set_record_as(self.permitted, &Sha256::digest(bytes), key, record)
            .unwrap()
    }

    fn remove_as(&self, caller: Principal, hash: &[u8]) -> Result<bool, RejectResponse> {
        let arg = encode_one(hash.to_vec()).unwrap();
        self.pic
            .update_call(self.canister, caller, "remove", arg)
            .map(|r| decode_one(&r).unwrap())
    }

    fn remove(&self, bytes: &[u8]) -> bool {
        self.remove_as(self.permitted, &Sha256::digest(bytes))
            .unwrap()
    }

    fn list_as(
        &self,
        caller: Principal,
        certified: bool,
        after: Option<Vec<u8>>,
        limit: u64,
    ) -> Result<Page, RejectResponse> {
        let arg = encode_args((after, limit)).unwrap();
        if certified {
            self.pic
                .update_call(self.canister, caller, "list_records_certified", arg)
        } else {
            self.pic
                .query_call(self.canister, caller, "list_records", arg)
        }
        .map(|r| decode_one(&r).unwrap())
    }

    fn list_all(&self, certified: bool, limit: u64) -> Vec<HoldingRecord> {
        let mut all = Vec::new();
        let mut after = None;
        loop {
            let page = self
                .list_as(self.permitted, certified, after, limit)
                .unwrap();
            all.extend(page.records);
            match page.next {
                Some(next) => after = Some(next),
                None => return all,
            }
        }
    }

    fn status_as(&self, caller: Principal) -> Result<Status, RejectResponse> {
        self.pic
            .query_call(self.canister, caller, "status", encode_args(()).unwrap())
            .map(|r| decode_one(&r).unwrap())
    }

    fn status(&self) -> Status {
        self.status_as(self.permitted).unwrap()
    }

    fn set_permitted_as(
        &self,
        caller: Principal,
        permitted: Principal,
    ) -> Result<(), RejectResponse> {
        self.pic
            .update_call(
                self.canister,
                caller,
                "set_permitted",
                encode_one(permitted).unwrap(),
            )
            .map(|_| ())
    }

    fn stable_memory_pages(&self) -> usize {
        self.pic.get_stable_memory(self.canister).len() / 65536
    }
}

#[test]
fn a_kept_blob_is_fetched_back_byte_for_byte() {
    let h = Harness::new();
    let bytes: Vec<u8> = (0..=255u8).cycle().take(10_000).collect();
    h.keep(&bytes, "a").unwrap();
    assert_eq!(h.fetch(&bytes), Some(bytes));
}

#[test]
fn an_unknown_hash_fetches_nothing() {
    let h = Harness::new();
    assert_eq!(h.fetch(b"never kept"), None);
}

#[test]
fn bytes_that_do_not_hash_to_their_name_are_refused() {
    let h = Harness::new();
    let wrong_name = Sha256::digest(b"something else");
    let result = h
        .keep_as(h.permitted, &wrong_name, b"the bytes", "a", b"r")
        .unwrap();
    assert_eq!(result, Err(KeepError::HashMismatch));
    assert_eq!(h.fetch_as(h.permitted, &wrong_name).unwrap(), None);
    assert_eq!(
        h.fetch(b"the bytes"),
        None,
        "a refused keep leaves nothing behind"
    );
}

#[test]
fn a_hash_that_is_not_32_bytes_is_refused() {
    let h = Harness::new();
    let result = h.keep_as(h.permitted, b"short", b"x", "a", b"r").unwrap();
    assert_eq!(result, Err(KeepError::BadHash));
}

#[test]
fn an_oversize_holding_key_or_record_is_refused() {
    let h = Harness::new();
    let hash = Sha256::digest(b"x");
    let long_key = "k".repeat(1025);
    assert_eq!(
        h.keep_as(h.permitted, &hash, b"x", &long_key, b"r")
            .unwrap(),
        Err(KeepError::TooLarge)
    );
    let big_record = vec![0u8; 64 * 1024 + 1];
    assert_eq!(
        h.keep_as(h.permitted, &hash, b"x", "a", &big_record)
            .unwrap(),
        Err(KeepError::TooLarge)
    );
    assert_eq!(h.fetch(b"x"), None);
}

#[test]
fn keeping_the_same_hash_twice_stores_the_bytes_once() {
    // Stable memory grows in 8 MiB buckets, so six copies of a ~1.9 MiB blob would have to
    // grow it if the bytes were stored again; one copy per hash must not.
    let bytes = pseudo_random_bytes(1_900_000);
    let h = Harness::new();
    h.keep(&bytes, "a").unwrap();
    let pages = h.stable_memory_pages();
    h.keep(&bytes, "a").unwrap();
    for key in ["b", "c", "d", "e", "f"] {
        h.keep(&bytes, key).unwrap();
    }
    assert_eq!(
        h.stable_memory_pages(),
        pages,
        "more holdings on the same hash grow only the records"
    );
    assert_eq!(h.fetch(&bytes), Some(bytes));
}

#[test]
fn a_second_holding_key_adds_a_second_record() {
    let h = Harness::new();
    let bytes = b"shared".to_vec();
    h.keep(&bytes, "a").unwrap();
    h.keep(&bytes, "b").unwrap();
    // Two records: ending one leaves the bytes, ending the other removes them.
    assert!(h.end(&bytes, "a"));
    assert_eq!(h.fetch(&bytes), Some(bytes.clone()));
    assert!(h.end(&bytes, "b"));
    assert_eq!(h.fetch(&bytes), None);
}

#[test]
fn ending_the_last_holding_removes_the_bytes_and_ending_one_of_two_leaves_them() {
    let h = Harness::new();
    let bytes = b"held twice".to_vec();
    h.keep(&bytes, "a").unwrap();
    h.keep(&bytes, "b").unwrap();
    assert!(h.end(&bytes, "a"));
    assert_eq!(h.fetch(&bytes), Some(bytes.clone()));
    assert!(
        !h.end(&bytes, "a"),
        "a holding already ended is not ended again"
    );
    assert_eq!(h.fetch(&bytes), Some(bytes.clone()));
    assert!(h.end(&bytes, "b"));
    assert_eq!(h.fetch(&bytes), None);
}

#[test]
fn ending_a_holding_never_touches_another_blobs_bytes() {
    let h = Harness::new();
    h.keep(b"one", "a").unwrap();
    h.keep(b"two", "a").unwrap();
    assert!(h.end(b"one", "a"));
    assert_eq!(h.fetch(b"one"), None);
    assert_eq!(h.fetch(b"two"), Some(b"two".to_vec()));
}

#[test]
fn a_key_that_extends_another_holding_key_is_a_different_holding() {
    let h = Harness::new();
    h.keep(b"data", "a").unwrap();
    h.keep(b"data", "ab").unwrap();
    assert!(h.end(b"data", "a"));
    assert_eq!(h.fetch(b"data"), Some(b"data".to_vec()));
}

#[test]
fn every_method_refuses_a_caller_that_is_not_the_permitted_identity() {
    let h = Harness::new();
    let bytes = b"mine".to_vec();
    let hash = Sha256::digest(&bytes);
    h.keep(&bytes, "a").unwrap();

    for stranger in [principal(2), Principal::anonymous()] {
        assert!(
            h.keep_as(stranger, &hash, &bytes, "b", b"r").is_err(),
            "keep"
        );
        assert!(h.fetch_as(stranger, &hash).is_err(), "fetch");
        assert!(h.end_as(stranger, &hash, "a").is_err(), "end");
        assert!(
            h.set_record_as(stranger, &hash, "a", b"x").is_err(),
            "set_record"
        );
        assert!(h.remove_as(stranger, &hash).is_err(), "remove");
        assert!(
            h.list_as(stranger, false, None, 10).is_err(),
            "list_records"
        );
        assert!(
            h.list_as(stranger, true, None, 10).is_err(),
            "list_records_certified"
        );
        assert!(h.status_as(stranger).is_err(), "status");
    }
    // Nothing the strangers tried had any effect.
    assert_eq!(h.fetch(&bytes), Some(bytes.clone()));
    assert!(h.end(&bytes, "a"));
    assert_eq!(h.fetch(&bytes), None);
}

#[test]
fn the_bytes_survive_an_upgrade() {
    let h = Harness::new();
    h.keep(b"durable", "a").unwrap();
    h.pic
        .upgrade_canister(
            h.canister,
            wasm(),
            encode_one(h.permitted).unwrap(),
            Some(h.controller),
        )
        .unwrap();
    assert_eq!(h.fetch(b"durable"), Some(b"durable".to_vec()));
    assert!(h.end(b"durable", "a"));
    assert_eq!(h.fetch(b"durable"), None);
}

/// Just under the 2 MiB ingress limit on a call, which is the largest blob a caller can send in one.
/// Run with `--nocapture` to see the numbers the PR reports.
#[test]
fn a_blob_just_under_2_mib_is_kept_and_fetched() {
    const SIZE: usize = 2 * 1024 * 1024 - 1024;
    let h = Harness::new();
    let bytes = pseudo_random_bytes(SIZE);

    let cycles = h.pic.cycle_balance(h.canister);
    let t = Instant::now();
    h.keep(&bytes, "a").unwrap();
    let keep_time = t.elapsed();
    let keep_cycles = cycles - h.pic.cycle_balance(h.canister);

    let t = Instant::now();
    let fetched = h.fetch(&bytes);
    let fetch_time = t.elapsed();
    assert_eq!(fetched.as_deref(), Some(bytes.as_slice()));

    let pages = h.stable_memory_pages();
    println!(
        "{SIZE} bytes: keep {keep_time:?} ({keep_cycles} cycles), fetch {fetch_time:?}, \
         stable memory {pages} pages ({} KiB)",
        pages * 64
    );

    let t = Instant::now();
    assert!(h.end(&bytes, "a"));
    println!("end {:?}", t.elapsed());
    assert_eq!(h.fetch(&bytes), None);
}

#[test]
fn setting_a_record_on_a_held_blob_changes_it_and_stores_no_bytes() {
    let bytes = pseudo_random_bytes(1_900_000);
    let h = Harness::new();
    h.keep(&bytes, "a").unwrap();
    let pages = h.stable_memory_pages();
    let before = h.status().bytes_held;
    h.set_record(&bytes, "a", b"changed").unwrap();
    h.set_record(&bytes, "b", b"new holding").unwrap();
    let records = h.list_all(false, 100);
    let get = |k: &str| {
        records
            .iter()
            .find(|r| r.holding_key == k)
            .map(|r| r.record.clone())
    };
    assert_eq!(get("a"), Some(b"changed".to_vec()));
    assert_eq!(get("b"), Some(b"new holding".to_vec()));
    assert_eq!(h.status().bytes_held, before);
    assert_eq!(h.stable_memory_pages(), pages);
}

#[test]
fn setting_a_record_on_a_blob_not_held_is_refused() {
    let h = Harness::new();
    assert_eq!(
        h.set_record(b"absent", "a", b"r"),
        Err(SetRecordError::NotHeld)
    );
    assert!(h.list_all(false, 10).is_empty());
    h.keep(b"x", "a").unwrap();
    assert!(h.end(b"x", "a"));
    assert_eq!(h.set_record(b"x", "a", b"r"), Err(SetRecordError::NotHeld));
    assert!(h.list_all(false, 10).is_empty());
}

#[test]
fn a_bad_hash_is_refused_by_set_record() {
    let h = Harness::new();
    assert_eq!(
        h.set_record_as(h.permitted, b"short", "a", b"r").unwrap(),
        Err(SetRecordError::BadHash)
    );
}

#[test]
fn a_record_over_the_size_limit_is_refused_by_set_record() {
    let h = Harness::new();
    h.keep(b"x", "a").unwrap();
    let hash = Sha256::digest(b"x");
    let big = vec![0u8; 64 * 1024 + 1];
    assert_eq!(
        h.set_record_as(h.permitted, &hash, "a", &big).unwrap(),
        Err(SetRecordError::TooLarge)
    );
    let long_key = "k".repeat(1025);
    assert_eq!(
        h.set_record_as(h.permitted, &hash, &long_key, b"r")
            .unwrap(),
        Err(SetRecordError::TooLarge)
    );
    let at_limit = vec![0u8; 64 * 1024];
    assert_eq!(h.set_record(b"x", "a", &at_limit), Ok(()));
}

#[test]
fn removing_a_blob_removes_its_bytes_and_every_record() {
    let h = Harness::new();
    h.keep(b"doomed", "a").unwrap();
    h.keep(b"doomed", "b").unwrap();
    h.keep(b"kept", "a").unwrap();
    assert!(h.remove(b"doomed"));
    assert_eq!(h.fetch(b"doomed"), None);
    let left = h.list_all(false, 10);
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].hash, Sha256::digest(b"kept").to_vec());
    assert_eq!(h.fetch(b"kept"), Some(b"kept".to_vec()));
    assert!(!h.remove(b"doomed"), "nothing left to remove");
    assert_eq!(
        h.set_record(b"doomed", "a", b"r"),
        Err(SetRecordError::NotHeld)
    );
}

#[test]
fn listing_returns_every_record_across_pages_by_query_and_by_consensus() {
    let h = Harness::new();
    for i in 0..5u8 {
        for key in ["a", "b", "ab"] {
            h.keep(&[i], key).unwrap();
        }
    }
    let by_query = h.list_all(false, 4);
    let by_consensus = h.list_all(true, 4);
    assert_eq!(by_query.len(), 15);
    assert_eq!(by_query, by_consensus);
    assert_eq!(
        h.list_all(false, 1000),
        by_query,
        "page size doesn't change the answer"
    );
    let mut keys: Vec<_> = by_query
        .iter()
        .map(|r| (r.hash.clone(), r.holding_key.clone()))
        .collect();
    let before = keys.clone();
    keys.sort();
    keys.dedup();
    assert_eq!(keys, before, "records come in key order, each once");
    let first = h.list_as(h.permitted, false, None, 4).unwrap();
    assert_eq!(first.records.len(), 4);
    assert!(first.next.is_some());
}

#[test]
fn listing_an_empty_canister_returns_an_empty_last_page() {
    let h = Harness::new();
    let page = h.list_as(h.permitted, true, None, 10).unwrap();
    assert!(page.records.is_empty());
    assert!(page.next.is_none());
}

#[test]
fn status_tracks_keeps_and_removals() {
    let h = Harness::new();
    let s = h.status();
    assert_eq!((s.bytes_held, s.blob_count), (0, 0));
    assert!(s.cycles > 0u8);

    h.keep(b"12345", "a").unwrap();
    h.keep(b"12345", "b").unwrap();
    h.keep(b"abc", "a").unwrap();
    let s = h.status();
    assert_eq!((s.bytes_held, s.blob_count), (8, 2));

    assert!(h.end(b"12345", "a"));
    assert_eq!(h.status().blob_count, 2);
    assert!(h.end(b"12345", "b"));
    let s = h.status();
    assert_eq!((s.bytes_held, s.blob_count), (3, 1));

    assert!(h.remove(b"abc"));
    let s = h.status();
    assert_eq!((s.bytes_held, s.blob_count), (0, 0));
}

#[test]
fn only_a_controller_can_change_the_permitted_identity() {
    let h = Harness::new();
    let new_key = principal(3);
    h.keep(b"mine", "a").unwrap();

    assert!(h.set_permitted_as(h.permitted, new_key).is_err());
    assert!(h.set_permitted_as(new_key, new_key).is_err());
    assert!(h.set_permitted_as(Principal::anonymous(), new_key).is_err());
    assert!(h.fetch_as(h.permitted, &Sha256::digest(b"mine")).is_ok());

    h.set_permitted_as(h.controller, new_key).unwrap();
    let hash = Sha256::digest(b"mine");
    assert!(
        h.fetch_as(h.permitted, &hash).is_err(),
        "old identity refused"
    );
    assert_eq!(h.fetch_as(new_key, &hash).unwrap(), Some(b"mine".to_vec()));
}

#[test]
fn bytes_are_held_exactly_while_a_record_exists_in_any_order_of_operations() {
    #[derive(Clone, Copy, Debug)]
    enum Op {
        Keep(&'static str),
        Set(&'static str),
        End(&'static str),
        Remove,
    }
    use Op::{End, Keep, Remove, Set};
    let sequences: &[&[Op]] = &[
        &[Keep("a"), Set("a"), End("a"), Set("a"), Keep("a")],
        &[Keep("a"), Keep("b"), Set("c"), End("a"), End("b"), Remove],
        &[
            Keep("a"),
            Keep("b"),
            Remove,
            End("a"),
            Set("b"),
            Keep("b"),
            End("b"),
        ],
        &[
            Set("a"),
            End("a"),
            Remove,
            Keep("a"),
            Remove,
            Keep("b"),
            Set("a"),
            End("b"),
            End("a"),
        ],
    ];
    let h = Harness::new();
    let bytes = b"invariant".to_vec();
    let hash = Sha256::digest(&bytes).to_vec();
    for ops in sequences {
        for op in *ops {
            match *op {
                Keep(k) => h.keep(&bytes, k).unwrap(),
                Set(k) => {
                    let _ = h.set_record(&bytes, k, b"s");
                }
                End(k) => {
                    h.end(&bytes, k);
                }
                Remove => {
                    h.remove(&bytes);
                }
            }
            let records = h
                .list_all(true, 10)
                .iter()
                .filter(|r| r.hash == hash)
                .count();
            let held = h.fetch(&bytes).is_some();
            assert_eq!(held, records > 0, "after {op:?} in {ops:?}");
            assert_eq!(h.status().blob_count, u64::from(held), "count after {op:?}");
        }
        // Leave nothing behind for the next sequence.
        h.remove(&bytes);
    }
}

#[test]
fn records_and_the_totals_survive_an_upgrade() {
    let h = Harness::new();
    h.keep(b"durable", "a").unwrap();
    h.set_record(b"durable", "b", b"second").unwrap();
    h.pic
        .upgrade_canister(
            h.canister,
            wasm(),
            encode_one(h.permitted).unwrap(),
            Some(h.controller),
        )
        .unwrap();
    let hash = Sha256::digest(b"durable").to_vec();
    let record = |key: &str, record: &[u8]| HoldingRecord {
        hash: hash.clone(),
        holding_key: key.to_string(),
        record: record.to_vec(),
    };
    assert_eq!(
        h.list_all(true, 10),
        vec![record("a", b"record"), record("b", b"second")]
    );
    let s = h.status();
    assert_eq!((s.bytes_held, s.blob_count), (7, 1));
    assert_eq!(h.fetch(b"durable"), Some(b"durable".to_vec()));
    h.set_record(b"durable", "a", b"after").unwrap();
}

#[test]
fn a_changed_permitted_identity_survives_an_upgrade() {
    let h = Harness::new();
    let new_key = principal(3);
    h.set_permitted_as(h.controller, new_key).unwrap();
    h.pic
        .upgrade_canister(
            h.canister,
            wasm(),
            encode_one(h.permitted).unwrap(),
            Some(h.controller),
        )
        .unwrap();
    assert!(h.status_as(new_key).is_ok());
    assert!(h.status_as(h.permitted).is_err());
}

#[test]
fn a_page_counts_holding_keys_towards_its_byte_cap() {
    let h = Harness::new();
    let bytes = b"keys count";
    let hash = Sha256::digest(bytes);
    let record = vec![0u8; 1024];
    // 600 holdings of about 2 KiB each, keys and records, is over the 1 MiB page cap, though
    // the records alone are not.
    for i in 0..600 {
        let key = format!("{i:04}{}", "k".repeat(1020));
        h.keep_as(h.permitted, &hash, bytes, &key, &record)
            .unwrap()
            .unwrap();
    }
    let first = h.list_as(h.permitted, true, None, 1000).unwrap();
    assert!(first.next.is_some());
    assert!(first.records.len() < 600);
    assert_eq!(h.list_all(true, 1000).len(), 600);
}
