//! Black-box tests that only mean something on the canister backing: run with
//! `BLOSSOM_TEST_BACKING=canister` (see `tests/common/canister.rs`). On the disk backing each test
//! returns at once. The shared suite, `tests/blackbox.rs`, runs on both backings.

mod common;

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

use common::{
    App, Canister, OPEN_CAP, Signer, canister_mode, now, random_blob, sha256_hex, status,
};
use reqwest::blocking::Response;

/// An app on the canister backing with an open storage cap and `extra` settings, or `None` when
/// the suite runs on disk.
fn canister_app(extra: &[&str]) -> Option<App> {
    if !canister_only() {
        return None;
    }
    let mut settings = OPEN_CAP.to_vec();
    settings.extend_from_slice(extra);
    Some(App::start_with(&settings))
}

/// Whether the suite runs on the canister backing; says so when it does not.
fn canister_only() -> bool {
    if !canister_mode() {
        eprintln!("canister backing only: set BLOSSOM_TEST_BACKING=canister");
    }
    canister_mode()
}

fn upload(app: &App, signer: &Signer, body: &[u8]) -> Response {
    app.upload(body)
        .header("authorization", signer.upload_authorization(body))
        .header("content-type", "application/octet-stream")
        .send()
        .unwrap()
}

/// Every file under `dir`, read whole.
fn files_under(dir: &std::path::Path) -> Vec<Vec<u8>> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(files_under(&path));
        } else {
            found.push(std::fs::read(&path).unwrap_or_default());
        }
    }
    found
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// No header or body of `response` names the canister or the network it is on.
fn names_no_canister(app: &App, response: Response) {
    let canister = app.canister().unwrap();
    let mut text = String::new();
    for (name, value) in response.headers() {
        let _ = writeln!(
            text,
            "{name}: {}",
            String::from_utf8_lossy(value.as_bytes())
        );
    }
    text.push_str(&String::from_utf8_lossy(&response.bytes().unwrap()));
    let text = text.to_lowercase();
    for word in [
        "canister",
        "internet computer",
        "cycles",
        "replica",
        "pocket",
        &canister.id.to_text(),
        &canister.url.to_lowercase(),
    ] {
        assert!(!text.contains(word), "a response names {word:?}: {text}");
    }
}

#[test]
fn an_uploaded_blob_is_read_back_and_its_bytes_are_not_on_the_servers_disk() {
    let Some(app) = canister_app(&[]) else { return };
    let body = random_blob(4096);
    assert_eq!(status(&upload(&app, &Signer::random(), &body)), 201);
    let read = app.read(&sha256_hex(&body)).send().unwrap();
    assert_eq!(status(&read), 200);
    assert_eq!(read.bytes().unwrap().as_ref(), body.as_slice());
    let marker = &body[..64];
    assert!(
        files_under(app.storage())
            .iter()
            .all(|file| !contains(file, marker)),
        "the blob's bytes are on the server's disk"
    );
}

#[test]
fn a_write_the_canister_does_not_confirm_in_time_is_refused_with_r00_and_nothing_is_recorded() {
    let Some(app) = canister_app(&["--canister-write-deadline-ms", "1"]) else {
        return;
    };
    let body = random_blob(1000);
    let response = upload(&app, &Signer::random(), &body);
    assert_eq!(status(&response), 504);
    assert!(
        response
            .headers()
            .get("x-reason")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("R00")
    );
    names_no_canister(&app, response);
    let app = app.restart_with(&OPEN_CAP);
    assert_eq!(status(&app.read(&sha256_hex(&body)).send().unwrap()), 404);
}

#[test]
fn with_the_canister_stopped_a_live_blob_is_503_with_retry_after_and_an_unknown_one_404() {
    let Some(app) = canister_app(&[]) else { return };
    let body = random_blob(1000);
    assert_eq!(status(&upload(&app, &Signer::random(), &body)), 201);
    app.canister().unwrap().stop();

    let read = app.read(&sha256_hex(&body)).send().unwrap();
    assert_eq!(status(&read), 503);
    assert!(read.headers().contains_key("retry-after"));
    names_no_canister(&app, read);
    // No live holding: answered from the database, without calling the canister.
    let unknown = app.read(&sha256_hex(&random_blob(10))).send().unwrap();
    assert_eq!(status(&unknown), 404);

    app.canister().unwrap().resume();
    assert_eq!(status(&app.read(&sha256_hex(&body)).send().unwrap()), 200);
}

#[test]
fn with_the_canister_stopped_an_upload_is_refused_and_nothing_is_recorded() {
    let Some(app) = canister_app(&[]) else { return };
    app.canister().unwrap().stop();
    let body = random_blob(1000);
    let response = upload(&app, &Signer::random(), &body);
    assert_eq!(status(&response), 504);
    names_no_canister(&app, response);
    app.canister().unwrap().resume();
    assert_eq!(status(&app.read(&sha256_hex(&body)).send().unwrap()), 404);
}

#[test]
fn no_answer_to_an_upload_or_a_read_names_the_canister() {
    let Some(app) = canister_app(&[]) else { return };
    let body = random_blob(1000);
    let hash = sha256_hex(&body);
    names_no_canister(&app, upload(&app, &Signer::random(), &body));
    names_no_canister(&app, app.read(&hash).send().unwrap());
    names_no_canister(
        &app,
        app.read(&hash).header("range", "bytes=0-9").send().unwrap(),
    );
    names_no_canister(
        &app,
        app.preflight(body.len(), "application/octet-stream", Some(&hash))
            .send()
            .unwrap(),
    );
}

/// Runs the copy command over the disk deployment in `storage`, into `canister`, with `extra`
/// settings.
fn copy(storage: &Path, canister: &Canister, extra: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_blossom"))
        .args(["--public-url", "http://blobs.test", "--storage-dir"])
        .arg(storage)
        .args(canister.settings())
        .args(extra)
        .arg("copy-to-canister")
        .output()
        .unwrap()
}

/// The copy command's closing line: what it copied, skipped and failed.
fn summary(output: &Output) -> String {
    let stdout = String::from_utf8_lossy(&output.stdout);
    stdout.lines().last().unwrap_or_default().to_owned()
}

/// Every file under `dir` by path, read whole, but for the database's shared-memory index
/// (`-shm`): any reader of a database, the app's own included, updates it, and it holds no data.
fn snapshot(dir: &Path) -> BTreeMap<PathBuf, Vec<u8>> {
    let mut found = BTreeMap::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(snapshot(&path));
        } else if !path.to_string_lossy().ends_with("-shm") {
            found.insert(path.clone(), std::fs::read(&path).unwrap());
        }
    }
    found
}

fn listed(app: &App, owner: &Signer) -> Vec<String> {
    let response = app
        .read(&format!("list/{}", owner.pubkey()))
        .send()
        .unwrap();
    assert_eq!(status(&response), 200);
    let mut hashes: Vec<String> = response
        .json::<Vec<serde_json::Value>>()
        .unwrap()
        .iter()
        .map(|b| b["sha256"].as_str().unwrap().to_owned())
        .collect();
    hashes.sort();
    hashes
}

fn sorted<const N: usize>(pairs: [(&str, &str); N]) -> Vec<(String, String)> {
    let mut pairs: Vec<(String, String)> = pairs
        .iter()
        .map(|(h, k)| ((*h).to_owned(), (*k).to_owned()))
        .collect();
    pairs.sort();
    pairs
}

fn canister_holdings(canister: &Canister) -> Vec<(String, String)> {
    let mut holdings = canister.holdings();
    holdings.sort();
    holdings
}

#[test]
fn the_copy_command_moves_a_disk_deployment_into_the_canister_and_a_second_run_copies_nothing() {
    if !canister_mode() {
        return;
    }
    let disk = App::start_on_disk(&OPEN_CAP);
    let (first, second) = (Signer::random(), Signer::random());
    let (alone, shared) = (random_blob(5000), random_blob(6000));
    assert_eq!(status(&upload(&disk, &first, &alone)), 201);
    assert_eq!(status(&upload(&disk, &first, &shared)), 201);
    assert_eq!(status(&upload(&disk, &second, &shared)), 200);
    let (alone_hash, shared_hash) = (sha256_hex(&alone), sha256_hex(&shared));
    let before = snapshot(disk.storage());
    let canister = Canister::start();

    let output = copy(disk.storage(), &canister, &[]);
    assert!(output.status.success(), "{output:?}");
    assert_eq!(summary(&output), "copied 2 blob(s), skipped 0, failed 0");
    let after = snapshot(disk.storage());
    let changed: Vec<&PathBuf> = before
        .keys()
        .chain(after.keys())
        .filter(|path| before.get(*path) != after.get(*path))
        .collect();
    assert!(changed.is_empty(), "the copy changed {changed:?}");
    assert_eq!(
        canister_holdings(&canister),
        sorted([
            (&alone_hash, &first.pubkey()),
            (&shared_hash, &first.pubkey()),
            (&shared_hash, &second.pubkey()),
        ])
    );

    let again = copy(disk.storage(), &canister, &[]);
    assert!(again.status.success(), "{again:?}");
    assert_eq!(summary(&again), "copied 0 blob(s), skipped 2, failed 0");

    let app = disk.restart_on(canister, &OPEN_CAP);
    for body in [&alone, &shared] {
        let read = app.read(&sha256_hex(body)).send().unwrap();
        assert_eq!(status(&read), 200);
        assert_eq!(read.bytes().unwrap().as_ref(), body.as_slice());
    }
    let mut both = vec![alone_hash.clone(), shared_hash.clone()];
    both.sort();
    assert_eq!(listed(&app, &first), both);
    assert_eq!(listed(&app, &second), vec![shared_hash]);
}

#[test]
fn a_blob_whose_bytes_on_disk_do_not_match_its_hash_fails_the_copy_and_is_not_copied() {
    if !canister_mode() {
        return;
    }
    let disk = App::start_on_disk(&OPEN_CAP);
    let signer = Signer::random();
    let (good, bad) = (random_blob(1000), random_blob(1000));
    assert_eq!(status(&upload(&disk, &signer, &good)), 201);
    assert_eq!(status(&upload(&disk, &signer, &bad)), 201);
    let bad_hash = sha256_hex(&bad);
    let file = disk
        .storage()
        .join("blobs")
        .join(&bad_hash[..2])
        .join(&bad_hash);
    std::fs::write(&file, b"not the blob").unwrap();
    let canister = Canister::start();

    let output = copy(disk.storage(), &canister, &[]);
    assert!(!output.status.success(), "{output:?}");
    assert_eq!(summary(&output), "copied 1 blob(s), skipped 0, failed 1");
    assert!(String::from_utf8_lossy(&output.stderr).contains(&bad_hash));
    assert!(canister.holds(&sha256_hex(&good)));
    assert!(!canister.holds(&bad_hash));
}

#[test]
fn expired_holdings_and_taken_down_blobs_are_not_copied() {
    if !canister_mode() {
        return;
    }
    let (early, late) = (Signer::random(), Signer::random());
    let (expired, shared, taken_down, kept) = (
        random_blob(100),
        random_blob(200),
        random_blob(300),
        random_blob(400),
    );
    let disk = App::start_on_disk_short(2, &OPEN_CAP);
    assert_eq!(status(&upload(&disk, &early, &expired)), 201);
    assert_eq!(status(&upload(&disk, &early, &shared)), 201);
    let disk = disk.restart_with(&OPEN_CAP);
    assert_eq!(status(&upload(&disk, &late, &shared)), 200);
    assert_eq!(status(&upload(&disk, &late, &taken_down)), 201);
    assert_eq!(status(&upload(&disk, &late, &kept)), 201);
    // The early holdings expire; the sweep has not run, so the database still has them.
    std::thread::sleep(std::time::Duration::from_secs(3));
    let canister = Canister::start();

    let output = copy(
        disk.storage(),
        &canister,
        &["--blocked-blobs", &sha256_hex(&taken_down)],
    );
    assert!(output.status.success(), "{output:?}");
    assert_eq!(summary(&output), "copied 2 blob(s), skipped 0, failed 0");
    assert_eq!(
        canister_holdings(&canister),
        sorted([
            (&sha256_hex(&shared), &late.pubkey()),
            (&sha256_hex(&kept), &late.pubkey()),
        ])
    );
    assert!(!canister.holds(&sha256_hex(&expired)));
    assert!(!canister.holds(&sha256_hex(&taken_down)));
}

#[test]
fn uploading_a_held_blob_again_extends_the_holding_and_sends_no_bytes_to_the_canister() {
    let Some(app) = canister_app(&[]) else { return };
    let canister = app.canister().unwrap();
    let (owner, second_owner) = (Signer::random(), Signer::random());
    let body = random_blob(200_000);
    let hash = sha256_hex(&body);
    assert_eq!(status(&upload(&app, &owner, &body)), 201);
    assert!(canister.bytes_sent() > 200_000);

    for signer in [&owner, &second_owner] {
        let before = canister.bytes_sent();
        assert_eq!(status(&upload(&app, signer, &body)), 200);
        let sent = canister.bytes_sent() - before;
        assert!(
            sent < 20_000,
            "{sent} bytes went to the canister for a held blob"
        );
    }
    // One copy of the bytes, one holding per owner on it.
    assert!(canister.holds(&hash));
    let mut keys = canister.holding_keys(&hash);
    keys.sort();
    let mut owners = vec![owner.pubkey(), second_owner.pubkey()];
    owners.sort();
    assert_eq!(keys, owners);
}

fn delete(app: &App, signer: &Signer, hash: &str) -> u16 {
    let authorization = signer.authorization("delete", hash, now() - 10, now() + 600);
    let response = app
        .client
        .delete(format!("{}/{hash}", app.public_url))
        .header("authorization", authorization)
        .send()
        .unwrap();
    status(&response)
}

#[test]
fn one_of_two_owners_deleting_leaves_the_blob_and_the_second_removes_its_bytes_from_the_canister() {
    let Some(app) = canister_app(&[]) else { return };
    let canister = app.canister().unwrap();
    let (first, second) = (Signer::random(), Signer::random());
    let body = random_blob(1000);
    let hash = sha256_hex(&body);
    assert_eq!(status(&upload(&app, &first, &body)), 201);
    assert_eq!(status(&upload(&app, &second, &body)), 200);

    assert!(matches!(delete(&app, &first, &hash), 200 | 204));
    assert_eq!(status(&app.read(&hash).send().unwrap()), 200);
    assert!(canister.holds(&hash));
    assert_eq!(canister.holding_keys(&hash), [second.pubkey()]);

    assert!(matches!(delete(&app, &second, &hash), 200 | 204));
    assert_eq!(status(&app.read(&hash).send().unwrap()), 404);
    assert!(!canister.holds(&hash));
    assert!(canister.holding_keys(&hash).is_empty());
}

#[test]
fn after_the_last_holding_expires_the_sweep_removes_the_bytes_from_the_canister() {
    if !canister_only() {
        return;
    }
    // A three-second retention period, swept every second.
    let app = App::start_short(3, 1);
    let canister = app.canister().unwrap();
    let body = random_blob(1000);
    let hash = sha256_hex(&body);
    assert_eq!(status(&upload(&app, &Signer::random(), &body)), 201);
    assert!(canister.holds(&hash));

    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(30);
    while canister.holds(&hash) || !canister.holding_keys(&hash).is_empty() {
        assert!(
            std::time::Instant::now() < deadline,
            "the canister still keeps the blob 30 s after its holding expired"
        );
        std::thread::sleep(std::time::Duration::from_millis(250));
    }
    assert_eq!(status(&app.read(&hash).send().unwrap()), 404);
}

#[test]
fn a_takedown_removes_the_bytes_and_every_holding_from_the_canister_and_the_blob_stays_refused() {
    let Some(app) = canister_app(&[]) else { return };
    let (first, second) = (Signer::random(), Signer::random());
    let (taken, kept) = (random_blob(1000), random_blob(1100));
    let (hash, kept_hash) = (sha256_hex(&taken), sha256_hex(&kept));
    assert_eq!(status(&upload(&app, &first, &taken)), 201);
    assert_eq!(status(&upload(&app, &second, &taken)), 200);
    assert_eq!(status(&upload(&app, &first, &kept)), 201);

    let blocked = [OPEN_CAP[0], OPEN_CAP[1], "--blocked-blobs", &hash];
    let app = app.restart_with(&blocked);
    let canister = app.canister().unwrap();
    assert!(!canister.holds(&hash));
    assert!(canister.holding_keys(&hash).is_empty());
    assert!(canister.holds(&kept_hash));

    let app = app.restart_with(&blocked);
    assert_eq!(status(&upload(&app, &first, &taken)), 403);
    assert_eq!(status(&app.read(&hash).send().unwrap()), 404);
    assert!(!app.canister().unwrap().holds(&hash));
    assert_eq!(status(&app.read(&kept_hash).send().unwrap()), 200);
}

/// Prints how long paid writes and reads take end to end on the canister backing, for choosing
/// the write deadline: `cargo test --test canister_backing measure -- --ignored --nocapture`.
/// A local `PocketIC` finalizes faster than mainnet, where an update takes about 2 s.
#[test]
#[ignore = "a measurement, not a check"]
fn measure_paid_write_latency() {
    let Some(app) = canister_app(&[]) else { return };
    let signer = Signer::random();
    for size in [1_000, 100_000, 1_000_000, 1_992_294] {
        let mut writes = Vec::new();
        let mut reads = Vec::new();
        for _ in 0..5 {
            let body = random_blob(size);
            let started = std::time::Instant::now();
            assert_eq!(status(&upload(&app, &signer, &body)), 201);
            writes.push(started.elapsed().as_millis());
            let started = std::time::Instant::now();
            let read = app.read(&sha256_hex(&body)).send().unwrap();
            assert_eq!(read.bytes().unwrap().len(), size);
            reads.push(started.elapsed().as_millis());
        }
        writes.sort_unstable();
        reads.sort_unstable();
        println!(
            "{size} bytes: write ms min {} median {} max {}; read ms min {} median {} max {}",
            writes[0], writes[2], writes[4], reads[0], reads[2], reads[4]
        );
    }
}
