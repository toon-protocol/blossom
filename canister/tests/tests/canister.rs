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

struct Harness {
    pic: PocketIc,
    canister: Principal,
    permitted: Principal,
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
        let canister = pic.create_canister();
        pic.add_cycles(canister, 100_000_000_000_000);
        pic.install_canister(canister, wasm(), encode_one(permitted).unwrap(), None);
        Self {
            pic,
            canister,
            permitted,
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
        .upgrade_canister(h.canister, wasm(), encode_one(h.permitted).unwrap(), None)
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
