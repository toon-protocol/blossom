//! The harness's canister mode: a local `PocketIC` with the blob canister installed, which the app
//! under test is pointed at. Local network only; nothing here can reach mainnet.
//!
//! Set `BLOSSOM_TEST_BACKING=canister` to run the suite on the canister backing. It then needs
//! `POCKET_IC_BIN` (the pinned server from `scripts/fetch-pocket-ic.sh`; without it the pocket-ic
//! crate would fetch an unpinned server itself, so the harness refuses) and the canister's wasm,
//! from `BLOB_CANISTER_WASM` or else where `canister/` builds it.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Condvar, Mutex, PoisonError};

use candid::{CandidType, Deserialize, Principal, decode_one, encode_args, encode_one};
use ic_agent::Identity;
use ic_agent::identity::BasicIdentity;
use ic_ed25519::{PrivateKey, PrivateKeyFormat};
use pocket_ic::{PocketIc, PocketIcBuilder};

/// Whether the suite runs on the canister backing (`BLOSSOM_TEST_BACKING=canister`).
pub fn canister_mode() -> bool {
    match std::env::var("BLOSSOM_TEST_BACKING").as_deref() {
        Ok("canister") => true,
        Ok("disk" | "") | Err(_) => false,
        Ok(other) => panic!("BLOSSOM_TEST_BACKING={other:?}: use disk or canister"),
    }
}

/// How many canisters, each on its own live `PocketIC`, the suite runs at once. Each server takes
/// several cores; with one per test thread a loaded runner answers calls so slowly that reads miss
/// their deadline, and tests that wait out a retention period miss their window.
const LIVE_CANISTERS: usize = 4;

/// The canisters running now, out of [`LIVE_CANISTERS`].
static RUNNING: Mutex<usize> = Mutex::new(0);
static FREED: Condvar = Condvar::new();

/// One of the [`LIVE_CANISTERS`] places, held while a canister runs.
struct Place;

impl Place {
    fn take() -> Self {
        let mut running = RUNNING.lock().unwrap_or_else(PoisonError::into_inner);
        while *running >= LIVE_CANISTERS {
            running = FREED.wait(running).unwrap_or_else(PoisonError::into_inner);
        }
        *running += 1;
        Self
    }
}

impl Drop for Place {
    fn drop(&mut self) {
        *RUNNING.lock().unwrap_or_else(PoisonError::into_inner) -= 1;
        FREED.notify_one();
    }
}

/// Whether the suite runs on the canister backing; says so when it does not. A canister-only test
/// returns at once when this is false.
pub fn canister_only() -> bool {
    if !canister_mode() {
        eprintln!("canister backing only: set BLOSSOM_TEST_BACKING=canister");
    }
    canister_mode()
}

/// One blob canister on its own local `PocketIC` instance, reachable over HTTP like a network, and
/// the identity file of the one caller it permits.
pub struct Canister {
    pic: PocketIc,
    pub id: Principal,
    controller: Principal,
    permitted: Principal,
    /// The network address the app is given: a relay in front of the network that counts what
    /// the app sends.
    pub url: String,
    sent: Arc<AtomicU64>,
    calls: Calls,
    /// The PEM of the permitted identity, in a directory of its own.
    pub identity_file: PathBuf,
    _keys: tempfile::TempDir,
    // Dropped last, once the server above has stopped.
    _place: Place,
}

impl Canister {
    /// A fresh canister that permits a fresh identity, on a live local network.
    pub fn start() -> Self {
        assert!(
            std::env::var_os("POCKET_IC_BIN").is_some(),
            "canister mode needs POCKET_IC_BIN: run scripts/fetch-pocket-ic.sh and point it there"
        );
        assert!(
            std::env::var_os("BLOSSOM_TEST_IMAGE").is_none(),
            "canister mode runs against the binary, not an image"
        );
        let place = Place::take();
        let keys = tempfile::tempdir().unwrap();
        let (identity_file, permitted) = fresh_identity(keys.path());

        let mut pic = PocketIcBuilder::new()
            .with_nns_subnet()
            .with_application_subnet()
            .build();
        let controller = Principal::self_authenticating([9]);
        let subnet = pic.topology().get_app_subnets()[0];
        let id = pic.create_canister_on_subnet(Some(controller), None, subnet);
        pic.add_cycles(id, 100_000_000_000_000);
        pic.install_canister(id, wasm(), encode_one(permitted).unwrap(), Some(controller));
        let (url, sent, calls) = meter(&pic.make_live(None));
        Self {
            pic,
            id,
            controller,
            permitted,
            url,
            sent,
            calls,
            identity_file,
            _keys: keys,
            _place: place,
        }
    }

    /// The network's root key, DER-encoded, as hex.
    pub fn root_key_hex(&self) -> String {
        hex::encode(
            self.pic
                .root_key()
                .expect("a PocketIC network with an NNS subnet has a root key"),
        )
    }

    /// The settings that point the app at this canister.
    pub fn settings(&self) -> Vec<String> {
        vec![
            "--backing".into(),
            "canister".into(),
            "--canister-id".into(),
            self.id.to_text(),
            "--ic-url".into(),
            self.url.clone(),
            "--ic-identity-file".into(),
            self.identity_file.display().to_string(),
        ]
    }

    /// Stops the canister: it answers no call until [`Canister::resume`].
    pub fn stop(&self) {
        self.pic
            .stop_canister(self.id, Some(self.controller))
            .unwrap();
    }

    pub fn resume(&self) {
        self.pic
            .start_canister(self.id, Some(self.controller))
            .unwrap();
    }

    /// How many bytes the app has sent to the network so far, requests and their bodies included.
    pub fn bytes_sent(&self) -> u64 {
        self.sent.load(Ordering::SeqCst)
    }

    /// Every canister method the app has called so far, in order, with how: `"call"` for an
    /// update call, which goes through consensus, or `"query"`, answered by one node.
    pub fn calls(&self) -> Vec<(String, String)> {
        self.calls.lock().unwrap().clone()
    }

    /// Ends `key`'s holding on the blob hash `hash` (hex) behind the app's back, as the app would.
    pub fn end(&self, hash: &str, key: &str) {
        let arg = encode_args((hex::decode(hash).unwrap(), key)).unwrap();
        let reply = self
            .pic
            .update_call(self.id, self.permitted, "end", arg)
            .unwrap();
        assert!(decode_one::<bool>(&reply).unwrap(), "no record to end");
    }

    /// Removes the blob hash `hash` (hex) and every record on it behind the app's back.
    pub fn remove(&self, hash: &str) {
        let arg = encode_one(hex::decode(hash).unwrap()).unwrap();
        let reply = self
            .pic
            .update_call(self.id, self.permitted, "remove", arg)
            .unwrap();
        assert!(decode_one::<bool>(&reply).unwrap(), "no blob to remove");
    }

    /// Changes one byte of the blob whose bytes contain `marker`, in the canister's stable memory:
    /// bytes kept under a name they no longer hash to, which the canister itself would refuse.
    pub fn corrupt(&self, marker: &[u8]) {
        let mut memory = self.pic.get_stable_memory(self.id);
        let at = memory
            .windows(marker.len())
            .position(|window| window == marker)
            .expect("no blob holds the marker");
        memory[at] ^= 0xff;
        self.pic.set_stable_memory(
            self.id,
            memory,
            pocket_ic::common::rest::BlobCompression::NoCompression,
        );
    }

    /// Whether the canister holds bytes under the blob hash `hash` (hex), asked as the app would.
    pub fn holds(&self, hash: &str) -> bool {
        let arg = encode_one(hex::decode(hash).unwrap()).unwrap();
        let reply = self
            .pic
            .query_call(self.id, self.permitted, "fetch", arg)
            .unwrap();
        decode_one::<Option<Vec<u8>>>(&reply).unwrap().is_some()
    }

    /// Every record the canister keeps, as (hex hash, holding key) pairs, in its order.
    pub fn holdings(&self) -> Vec<(String, String)> {
        let mut found = Vec::new();
        let mut after: Option<Vec<u8>> = None;
        loop {
            let arg = encode_args((after, 1000_u64)).unwrap();
            let reply = self
                .pic
                .query_call(self.id, self.permitted, "list_records", arg)
                .unwrap();
            let page: Page = decode_one(&reply).unwrap();
            found.extend(
                page.records
                    .into_iter()
                    .map(|r| (hex::encode(r.hash), r.holding_key)),
            );
            match page.next {
                Some(next) => after = Some(next),
                None => return found,
            }
        }
    }

    /// The holding keys of every record the canister keeps on the blob hash `hash` (hex).
    pub fn holding_keys(&self, hash: &str) -> Vec<String> {
        let hash = hex::decode(hash).unwrap();
        let mut keys = Vec::new();
        let mut after: Option<Vec<u8>> = None;
        loop {
            let arg = encode_args((after, 1000_u64)).unwrap();
            let reply = self
                .pic
                .query_call(self.id, self.permitted, "list_records", arg)
                .unwrap();
            let page: Page = decode_one(&reply).unwrap();
            keys.extend(
                page.records
                    .into_iter()
                    .filter(|r| r.hash == hash)
                    .map(|r| r.holding_key),
            );
            match page.next {
                Some(next) => after = Some(next),
                None => return keys,
            }
        }
    }
}

/// A listed record, without its record bytes: Candid lets a reader leave fields out.
#[derive(CandidType, Deserialize)]
struct Listed {
    hash: Vec<u8>,
    holding_key: String,
}

#[derive(CandidType, Deserialize)]
struct Page {
    records: Vec<Listed>,
    next: Option<Vec<u8>>,
}

/// The canister methods called through the relay: (request type, method name).
type Calls = Arc<Mutex<Vec<(String, String)>>>;

/// A loopback relay in front of the network at `upstream`: its address, the count of bytes sent
/// through it towards the network, and the calls made through it.
fn meter(upstream: &reqwest::Url) -> (String, Arc<AtomicU64>, Calls) {
    let target = format!(
        "{}:{}",
        upstream.host_str().unwrap(),
        upstream.port_or_known_default().unwrap()
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let sent = Arc::new(AtomicU64::new(0));
    let counted = sent.clone();
    let calls = Calls::default();
    let seen = calls.clone();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let (Ok(client), Ok(server)) = (client, TcpStream::connect(&target)) else {
                continue;
            };
            let (client_back, server_back) =
                (client.try_clone().unwrap(), server.try_clone().unwrap());
            let counted = counted.clone();
            let mut reader = CallReader::new(seen.clone());
            std::thread::spawn(move || {
                pump(client, server, |chunk| {
                    counted.fetch_add(chunk.len() as u64, Ordering::SeqCst);
                    reader.read(chunk);
                });
            });
            std::thread::spawn(move || pump(server_back, client_back, |_| {}));
        }
    });
    (url, sent, calls)
}

/// Copies `from` to `to` until either side closes, showing each chunk to `watch` first.
fn pump(mut from: TcpStream, mut to: TcpStream, mut watch: impl FnMut(&[u8])) {
    let mut buffer = vec![0; 64 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buffer) {
        watch(&buffer[..n]);
        if to.write_all(&buffer[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
}

/// A fresh Ed25519 identity written as a PEM file in `dir`, and its principal.
pub fn fresh_identity(dir: &Path) -> (PathBuf, Principal) {
    let file = dir.join("identity.pem");
    let pem = PrivateKey::generate().serialize_pkcs8_pem(PrivateKeyFormat::Pkcs8v2);
    std::fs::write(&file, &pem).unwrap();
    let principal = BasicIdentity::from_pem(pem.as_bytes())
        .unwrap()
        .sender()
        .unwrap();
    (file, principal)
}

/// Picks the calls out of one connection's requests. A request's CBOR body names its
/// `request_type` (`call`, `query`, `read_state`) and then, for a call or query, its
/// `method_name`, both as text keys with text values.
struct CallReader {
    calls: Calls,
    /// Bytes not yet read past: a key or value may be cut between chunks.
    pending: Vec<u8>,
    request_type: Option<String>,
}

impl CallReader {
    const REQUEST_TYPE: &[u8] = b"\x6crequest_type";
    const METHOD_NAME: &[u8] = b"\x6bmethod_name";

    fn new(calls: Calls) -> Self {
        Self {
            calls,
            pending: Vec::new(),
            request_type: None,
        }
    }

    fn read(&mut self, chunk: &[u8]) {
        self.pending.extend_from_slice(chunk);
        let mut done = 0;
        let mut at = 0;
        while at < self.pending.len() {
            let rest = &self.pending[at..];
            let key = [Self::REQUEST_TYPE, Self::METHOD_NAME]
                .into_iter()
                .find(|key| rest.starts_with(key));
            let Some(key) = key else {
                at += 1;
                continue;
            };
            let Some((value, used)) = text(&rest[key.len()..]) else {
                break; // cut off: read it with the next chunk
            };
            if key == Self::REQUEST_TYPE {
                self.request_type = Some(value);
            } else if let Some(kind) = self.request_type.take() {
                self.calls.lock().unwrap().push((kind, value));
            }
            at += key.len() + used;
            done = at;
        }
        let keep_from = done.max(self.pending.len().saturating_sub(64));
        self.pending.drain(..keep_from);
    }
}

/// A CBOR text string at the start of `bytes` (shorter than 256 bytes), and how many bytes it took.
fn text(bytes: &[u8]) -> Option<(String, usize)> {
    let (len, start) = match *bytes.first()? {
        head @ 0x60..=0x77 => (usize::from(head - 0x60), 1),
        0x78 => (usize::from(*bytes.get(1)?), 2),
        _ => return Some((String::new(), 0)),
    };
    let value = bytes.get(start..start + len)?;
    Some((String::from_utf8_lossy(value).into_owned(), start + len))
}

fn wasm() -> Vec<u8> {
    let path = std::env::var_os("BLOB_CANISTER_WASM").map_or_else(
        || {
            PathBuf::from(env!("CARGO_MANIFEST_DIR"))
                .join("canister/target/wasm32-unknown-unknown/release/blob_canister.wasm")
        },
        PathBuf::from,
    );
    std::fs::read(&path).unwrap_or_else(|e| {
        panic!(
            "the blob canister's wasm is not at {}: build it from canister/ \
             (cargo build --target wasm32-unknown-unknown --release -p blob-canister) or set \
             BLOB_CANISTER_WASM ({e})",
            path.display()
        )
    })
}
