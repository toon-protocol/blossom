//! The harness's canister mode: a local `PocketIC` with the blob canister installed, which the app
//! under test is pointed at. Local network only; nothing here can reach mainnet.
//!
//! Set `BLOSSOM_TEST_BACKING=canister` to run the suite on the canister backing. It then needs
//! `POCKET_IC_BIN` (the pinned server from `scripts/fetch-pocket-ic.sh`; without it the pocket-ic
//! crate would fetch an unpinned server itself, so the harness refuses) and the canister's wasm,
//! from `BLOB_CANISTER_WASM` or else where `canister/` builds it.

use std::io::{Read, Write};
use std::net::{Shutdown, TcpListener, TcpStream};
use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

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
    /// The PEM of the permitted identity, in a directory of its own.
    pub identity_file: PathBuf,
    _keys: tempfile::TempDir,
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
        let keys = tempfile::tempdir().unwrap();
        let identity_file = keys.path().join("identity.pem");
        let pem = PrivateKey::generate().serialize_pkcs8_pem(PrivateKeyFormat::Pkcs8v2);
        std::fs::write(&identity_file, &pem).unwrap();
        let permitted = BasicIdentity::from_pem(pem.as_bytes())
            .unwrap()
            .sender()
            .unwrap();

        let mut pic = PocketIcBuilder::new()
            .with_nns_subnet()
            .with_application_subnet()
            .build();
        let controller = Principal::self_authenticating([9]);
        let subnet = pic.topology().get_app_subnets()[0];
        let id = pic.create_canister_on_subnet(Some(controller), None, subnet);
        pic.add_cycles(id, 100_000_000_000_000);
        pic.install_canister(id, wasm(), encode_one(permitted).unwrap(), Some(controller));
        let (url, sent) = meter(&pic.make_live(None));
        Self {
            pic,
            id,
            controller,
            permitted,
            url,
            sent,
            identity_file,
            _keys: keys,
        }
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

/// A loopback relay in front of the network at `upstream`: its address, and the count of bytes
/// sent through it towards the network.
fn meter(upstream: &reqwest::Url) -> (String, Arc<AtomicU64>) {
    let target = format!(
        "{}:{}",
        upstream.host_str().unwrap(),
        upstream.port_or_known_default().unwrap()
    );
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/", listener.local_addr().unwrap());
    let sent = Arc::new(AtomicU64::new(0));
    let counted = sent.clone();
    std::thread::spawn(move || {
        for client in listener.incoming() {
            let (Ok(client), Ok(server)) = (client, TcpStream::connect(&target)) else {
                continue;
            };
            let (client_back, server_back) =
                (client.try_clone().unwrap(), server.try_clone().unwrap());
            let counted = counted.clone();
            std::thread::spawn(move || pump(client, server, Some(&counted)));
            std::thread::spawn(move || pump(server_back, client_back, None));
        }
    });
    (url, sent)
}

/// Copies `from` to `to` until either side closes, adding what it copies to `counted`.
fn pump(mut from: TcpStream, mut to: TcpStream, counted: Option<&AtomicU64>) {
    let mut buffer = vec![0; 64 * 1024];
    while let Ok(n @ 1..) = from.read(&mut buffer) {
        if let Some(counted) = counted {
            counted.fetch_add(n as u64, Ordering::SeqCst);
        }
        if to.write_all(&buffer[..n]).is_err() {
            break;
        }
    }
    let _ = to.shutdown(Shutdown::Write);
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
