//! Black-box harness: starts the app and talks only to its two ports.
//!
//! By default it spawns the built binary on ephemeral ports. Set `BLOSSOM_TEST_IMAGE` to an image
//! (for example `blossom:ci`) to run the same suite against that image instead: every app the
//! suite starts is then its own container, on the host network with the same flags, so the image
//! is held to every test the binary is.
//! The harness acts as the connector on the write port (it writes the payment statement itself)
//! and as a Blossom client on the public port.
//!
//! Set `BLOSSOM_TEST_BACKING=canister` to run the same suite on the canister backing: every app
//! the suite starts then gets its own blob canister on a local `PocketIC` (see [`canister`]).

#![allow(dead_code)]

pub mod canister;

use std::collections::BTreeMap;
use std::io::{BufRead, BufReader};
use std::ops::{Deref, DerefMut};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use k256::schnorr::SigningKey;
use k256::schnorr::signature::hazmat::PrehashSigner;
use reqwest::blocking::{Client, RequestBuilder, Response};
use sha2::{Digest, Sha256};

// Not every test file uses every helper.
#[allow(unused_imports)]
pub use canister::{Canister, canister_mode, canister_only};

/// How long [`poll`] waits before it fails.
const POLL_LIMIT: Duration = Duration::from_secs(30);

/// Asks `check` every 50 ms until it gives a value, failing with `failure()` after 30 s.
pub fn poll<T>(failure: impl Fn() -> String, mut check: impl FnMut() -> Option<T>) -> T {
    let started = Instant::now();
    loop {
        if let Some(found) = check() {
            return found;
        }
        assert!(started.elapsed() < POLL_LIMIT, "{}", failure());
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// Waits until `check` holds, failing with `what` after 30 s.
pub fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    poll(|| what.to_owned(), || check().then_some(()));
}

/// Every file under `dir` by path, read whole, but for the database's shared-memory index
/// (`-shm`): any reader of a database, the app's own included, updates it, and it holds no data.
pub fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(snapshot(&path));
        } else if !path.to_string_lossy().ends_with("-shm") {
            found.insert(path.clone(), std::fs::read(&path).unwrap_or_default());
        }
    }
    found
}

/// The descriptors `GET /list/<rest>` answers, where `rest` is a pubkey and any query.
pub fn listed(app: &App, rest: &str) -> Vec<serde_json::Value> {
    let response = app.read(&format!("list/{rest}")).send().unwrap();
    assert_eq!(status(&response), 200);
    response.json().unwrap()
}

/// The write deadline an app on the canister backing gets unless a test sets its own.
pub const TEST_WRITE_DEADLINE_MS: &str = "30000";

/// A storage cap large enough that no test reaches it.
pub const OPEN_CAP: [&str; 2] = ["--storage-cap-bytes", "1000000000"];

pub struct App {
    pub write_url: String,
    pub public_url: String,
    pub client: Client,
    // Fields drop in this order: the process is killed, then its container is removed, and only
    // then is the storage it had open deleted.
    child: Child,
    launch: Launch,
    // Only `restart_with` takes it, to hand it to the next app.
    storage: Option<tempfile::TempDir>,
    // In canister mode, the canister the app keeps its blobs in; handed over like `storage`, and
    // shared with any app started beside this one.
    canister: Option<Arc<Canister>>,
    // Every line the app has written to its log (stderr) so far.
    log: Arc<Mutex<Vec<String>>>,
}

impl App {
    /// The app with a generous storage cap, so the paid path is open.
    pub fn start() -> Self {
        Self::spawn(3600, 3600, &OPEN_CAP)
    }

    /// An app with a retention period and sweep interval of a few seconds, for the expiry tests.
    pub fn start_short(retention_secs: u32, sweep_secs: u32) -> Self {
        Self::spawn(retention_secs, sweep_secs, &OPEN_CAP)
    }

    /// The app with exactly `settings` as its limits (and no storage cap unless they give one).
    pub fn start_with(settings: &[&str]) -> Self {
        Self::spawn(3600, 3600, settings)
    }

    /// An app with a short retention period and sweep interval, and exactly `settings`.
    pub fn start_short_with(retention_secs: u32, sweep_secs: u32, settings: &[&str]) -> Self {
        Self::spawn(retention_secs, sweep_secs, settings)
    }

    /// The lines the app has logged so far.
    pub fn log(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// The index of the first line logged at or after line `from` that `matches`, waiting up to
    /// 30 s for it.
    pub fn wait_for_log(&self, from: usize, matches: impl Fn(&str) -> bool) -> usize {
        let found = poll(
            || {
                format!(
                    "no matching line logged; the log was:\n{}",
                    self.log().join("\n")
                )
            },
            || self.log().iter().skip(from).position(|line| matches(line)),
        );
        from + found
    }

    /// The app on the disk backing even in canister mode, with exactly `settings` as its limits:
    /// a deployment to copy into a canister.
    pub fn start_on_disk(settings: &[&str]) -> Self {
        Self::spawn_in(tempfile::tempdir().unwrap(), None, 3600, 3600, settings)
    }

    /// [`App::start_on_disk`] with a retention period of `retention_secs`.
    pub fn start_on_disk_short(retention_secs: u32, settings: &[&str]) -> Self {
        Self::spawn_in(
            tempfile::tempdir().unwrap(),
            None,
            retention_secs,
            3600,
            settings,
        )
    }

    /// Stops this app and starts another on the same storage, keeping its blobs in `canister`.
    pub fn restart_on(mut self, canister: Canister, settings: &[&str]) -> Self {
        let storage = self.storage.take().unwrap();
        drop(self);
        Self::spawn_in(storage, Some(Arc::new(canister)), 3600, 3600, settings)
    }

    /// A `HEAD /upload` on the public port, with the headers a client would send.
    pub fn preflight(
        &self,
        length: usize,
        content_type: &str,
        hash: Option<&str>,
    ) -> RequestBuilder {
        let request = self
            .client
            .head(format!("{}/upload", self.public_url))
            .header("x-content-length", length.to_string())
            .header("x-content-type", content_type);
        match hash {
            Some(hash) => request.header("x-sha-256", hash),
            None => request,
        }
    }

    /// Stops this app and starts another on the same storage with `settings`.
    pub fn restart_with(mut self, settings: &[&str]) -> Self {
        let storage = self.storage.take().unwrap();
        let canister = self.canister.take();
        drop(self);
        Self::spawn_in(storage, canister, 3600, 3600, settings)
    }

    /// Stops this app and starts another with `settings` on a fresh storage directory, pointed at
    /// the same canister: the server-loss case.
    pub fn restart_fresh(mut self, settings: &[&str]) -> Self {
        let canister = self.canister.take();
        drop(self);
        Self::spawn_in(tempfile::tempdir().unwrap(), canister, 3600, 3600, settings)
    }

    /// A second app with `settings` on its own fresh storage directory, keeping its blobs in the
    /// same canister as this one: a writer behind this app's back.
    pub fn start_beside(&self, settings: &[&str]) -> Self {
        Self::spawn_in(
            tempfile::tempdir().unwrap(),
            self.canister.clone(),
            3600,
            3600,
            settings,
        )
    }

    /// The canister this app keeps its blobs in, in canister mode.
    pub fn canister(&self) -> Option<&Canister> {
        self.canister.as_deref()
    }

    /// The storage directory the app was started on.
    pub fn storage(&self) -> &Path {
        self.storage.as_ref().unwrap().path()
    }

    /// Whether the suite runs against an image, where `connector` resolves as it does in a bundle.
    pub fn is_image() -> bool {
        std::env::var_os("BLOSSOM_TEST_IMAGE").is_some()
    }

    /// An app on `canister`, with an open storage cap and `settings`.
    pub fn start_on(canister: Canister, settings: &[&str]) -> Self {
        let mut all = OPEN_CAP.to_vec();
        all.extend_from_slice(settings);
        Self::spawn_in(
            tempfile::tempdir().unwrap(),
            Some(Arc::new(canister)),
            3600,
            3600,
            &all,
        )
    }

    fn spawn(retention_secs: u32, sweep_secs: u32, settings: &[&str]) -> Self {
        Self::spawn_in(
            tempfile::tempdir().unwrap(),
            canister_mode().then(|| Arc::new(Canister::start())),
            retention_secs,
            sweep_secs,
            settings,
        )
    }

    /// The app on ephemeral ports over `storage`, with `settings`, not yet started: for the
    /// tests that watch it start (or fail to). Keep the `Launch` until the app is done with:
    /// dropping it removes the app's container.
    pub fn launch(storage: &Path, settings: &[&str]) -> Launch {
        let mut launch = Launch::new(storage);
        launch
            .args([
                "--write-addr",
                "127.0.0.1:0",
                "--public-addr",
                "127.0.0.1:0",
            ])
            .args(["--public-url", "http://blobs.test"])
            .args(settings)
            .arg("--storage-dir")
            .arg(storage);
        launch
    }

    fn spawn_in(
        storage: tempfile::TempDir,
        canister: Option<Arc<Canister>>,
        retention_secs: u32,
        sweep_secs: u32,
        settings: &[&str],
    ) -> Self {
        let mut launch = Self::launch(storage.path(), settings);
        if let Some(canister) = &canister {
            launch.args(canister.settings());
            // A paid write's deadline is set for mainnet, not for a loaded test runner: only the
            // tests about the deadline set a short one.
            if !settings.contains(&"--canister-write-deadline-ms") {
                launch.args(["--canister-write-deadline-ms", TEST_WRITE_DEADLINE_MS]);
            }
        }
        let mut child = launch
            .args(["--retention-secs", &retention_secs.to_string()])
            .args(["--sweep-interval-secs", &sweep_secs.to_string()])
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .unwrap();
        let log = Arc::new(Mutex::new(Vec::new()));
        let stderr = BufReader::new(child.stderr.take().unwrap());
        let collected = Arc::clone(&log);
        std::thread::spawn(move || {
            for line in stderr.lines().map_while(Result::ok) {
                // Echoed so a failing test still shows what the app logged.
                eprintln!("{line}");
                collected.lock().unwrap().push(line);
            }
        });
        let mut lines = BufReader::new(child.stdout.take().unwrap()).lines();
        let mut address = |prefix: &str| {
            let line = lines.next().unwrap().unwrap();
            format!("http://{}", line.strip_prefix(prefix).unwrap())
        };
        let write_url = address("write port listening on ");
        let public_url = address("public port listening on ");
        Self {
            write_url,
            public_url,
            client: Client::new(),
            child,
            storage: Some(storage),
            canister,
            launch,
            log,
        }
    }

    /// A `PUT /upload` on the write port with a correct payment statement and no authorization.
    pub fn upload(&self, body: &[u8]) -> RequestBuilder {
        self.client
            .put(format!("{}/upload", self.write_url))
            .header("x-toon-payer", "0xchannelkey")
            .header("x-toon-amount", "1010")
            .header("x-toon-chain", "evm:31337")
            .body(body.to_vec())
    }

    /// A paid upload of `body` as `signer`, stating `content_type`.
    pub fn upload_as(&self, signer: &Signer, body: &[u8], content_type: &str) -> Response {
        self.upload(body)
            .header("authorization", signer.upload_authorization(body))
            .header("content-type", content_type)
            .send()
            .unwrap()
    }

    pub fn read(&self, path: &str) -> RequestBuilder {
        self.client.get(format!("{}/{path}", self.public_url))
    }
}

impl Drop for App {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// Where a container finds `connector`: any private address, as the bundle's compose network would
/// give it one. Nothing listens there; the mirror guard must refuse before connecting.
pub const CONNECTOR_ADDRESS: &str = "172.18.0.2";

/// Containers this test process has started, so each gets its own name.
static STARTED: AtomicU32 = AtomicU32::new(0);

/// How the app is started: the built binary, or with `BLOSSOM_TEST_IMAGE` set, a container of that
/// image. A container runs on the host network, so it binds loopback like the binary and reaches
/// the suite's loopback origins. It mounts `storage` at the same path and runs as its owner, so
/// the flags are the binary's own. Dropping it removes the container: killing `docker run` alone
/// would leave it running.
pub struct Launch {
    command: Command,
    container: Option<String>,
}

impl Launch {
    fn new(storage: &Path) -> Self {
        let Ok(image) = std::env::var("BLOSSOM_TEST_IMAGE") else {
            return Self {
                command: Command::new(env!("CARGO_BIN_EXE_blossom")),
                container: None,
            };
        };
        let name = format!(
            "blossom-test-{}-{}",
            std::process::id(),
            STARTED.fetch_add(1, Ordering::Relaxed)
        );
        let owner = std::fs::metadata(storage).unwrap();
        let mount = format!("{0}:{0}", storage.display());
        let mut command = Command::new("docker");
        command
            .args(["run", "--rm", "--network", "host", "--name", &name])
            .args(["--user", &format!("{}:{}", owner.uid(), owner.gid())])
            .args(["--add-host", &format!("connector:{CONNECTOR_ADDRESS}")])
            .args(["--volume", &mount])
            .arg(image);
        Self {
            command,
            container: Some(name),
        }
    }
}

impl Deref for Launch {
    type Target = Command;
    fn deref(&self) -> &Command {
        &self.command
    }
}

impl DerefMut for Launch {
    fn deref_mut(&mut self) -> &mut Command {
        &mut self.command
    }
}

impl Drop for Launch {
    fn drop(&mut self) {
        if let Some(name) = &self.container {
            let _ = Command::new("docker")
                .args(["rm", "--force", name])
                .stdout(Stdio::null())
                .stderr(Stdio::null())
                .status();
        }
    }
}

pub fn now() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
}

pub fn sha256_hex(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A Nostr identity that signs BUD-11 authorizations and NIP-56 reports.
pub struct Signer(SigningKey);

impl Signer {
    pub fn random() -> Self {
        Self(SigningKey::from_bytes(&rand::random::<[u8; 32]>()).unwrap())
    }

    pub fn pubkey(&self) -> String {
        hex::encode(self.0.verifying_key().to_bytes())
    }

    /// A signed kind 24242 event as an `Authorization` header value.
    pub fn authorization(
        &self,
        verb: &str,
        hash: &str,
        created_at: u64,
        expiration: u64,
    ) -> String {
        let tags = vec![
            vec!["t".to_owned(), verb.to_owned()],
            vec!["x".to_owned(), hash.to_owned()],
            vec!["expiration".to_owned(), expiration.to_string()],
        ];
        let pubkey = self.pubkey();
        let content = "Upload blob";
        let id = Sha256::digest(
            serde_json::to_string(&(0, &pubkey, created_at, 24242, &tags, content)).unwrap(),
        );
        let sig: k256::schnorr::Signature = self.0.sign_prehash(&id).unwrap();
        let event = serde_json::json!({
            "id": hex::encode(id), "pubkey": pubkey, "created_at": created_at, "kind": 24242,
            "tags": tags, "content": content, "sig": hex::encode(sig.to_bytes()),
        });
        format!("Nostr {}", STANDARD.encode(event.to_string()))
    }

    /// A valid upload authorization for `body`.
    pub fn upload_authorization(&self, body: &[u8]) -> String {
        self.authorization("upload", &sha256_hex(body), now() - 10, now() + 600)
    }

    /// A signed NIP-56 report event (kind `kind`) with the given tags, as a request body.
    pub fn report(&self, kind: u64, tags: &[Vec<&str>], tamper: bool) -> String {
        let tags: Vec<Vec<String>> = tags
            .iter()
            .map(|t| t.iter().map(|s| (*s).to_owned()).collect())
            .collect();
        let pubkey = self.pubkey();
        let created_at = now();
        let id = Sha256::digest(
            serde_json::to_string(&(0, &pubkey, created_at, kind, &tags, "illegal")).unwrap(),
        );
        let sig: k256::schnorr::Signature = self.0.sign_prehash(&id).unwrap();
        let content = if tamper { "changed" } else { "illegal" };
        serde_json::json!({
            "id": hex::encode(id), "pubkey": pubkey, "created_at": created_at, "kind": kind,
            "tags": tags, "content": content, "sig": hex::encode(sig.to_bytes()),
        })
        .to_string()
    }
}

/// Random bytes, so a rerun against a long-lived container never collides with an old blob.
pub fn random_blob(len: usize) -> Vec<u8> {
    (0..len).map(|_| rand::random::<u8>()).collect()
}

pub fn status(response: &Response) -> u16 {
    response.status().as_u16()
}
