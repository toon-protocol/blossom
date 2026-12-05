//! The harness's canister mode: a local `PocketIC` with the blob canister installed, which the app
//! under test is pointed at. Local network only; nothing here can reach mainnet.
//!
//! Set `BLOSSOM_TEST_BACKING=canister` to run the suite on the canister backing. It then needs
//! `POCKET_IC_BIN` (the pinned server from `scripts/fetch-pocket-ic.sh`; without it the pocket-ic
//! crate would fetch an unpinned server itself, so the harness refuses) and the canister's wasm,
//! from `BLOB_CANISTER_WASM` or else where `canister/` builds it.

use std::path::PathBuf;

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
    /// The network address the app is given.
    pub url: String,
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
        let url = pic.make_live(None).to_string();
        Self {
            pic,
            id,
            controller,
            permitted,
            url,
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

    /// The bytes the canister keeps under the hex `hash`, asked as the permitted identity.
    pub fn fetch(&self, hash: &str) -> Option<Vec<u8>> {
        let reply = self
            .pic
            .query_call(
                self.id,
                self.permitted,
                "fetch",
                encode_one(serde_bytes::ByteBuf::from(hex::decode(hash).unwrap())).unwrap(),
            )
            .unwrap();
        decode_one::<Option<serde_bytes::ByteBuf>>(&reply)
            .unwrap()
            .map(serde_bytes::ByteBuf::into_vec)
    }

    /// Every holding the canister keeps, as (hex hash, holding key) pairs, in its order.
    pub fn holdings(&self) -> Vec<(String, String)> {
        // The record's own bytes are left out: Candid drops fields a reader does not ask for.
        #[derive(CandidType, Deserialize)]
        struct Record {
            hash: serde_bytes::ByteBuf,
            holding_key: String,
        }
        #[derive(CandidType, Deserialize)]
        struct Page {
            records: Vec<Record>,
            next: Option<serde_bytes::ByteBuf>,
        }
        let mut found = Vec::new();
        let mut after: Option<serde_bytes::ByteBuf> = None;
        loop {
            let reply = self
                .pic
                .query_call(
                    self.id,
                    self.permitted,
                    "list_records",
                    encode_args((after, 1000u64)).unwrap(),
                )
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
