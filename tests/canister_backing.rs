//! Black-box tests that only mean something on the canister backing: run with
//! `BLOSSOM_TEST_BACKING=canister` (see `tests/common/canister.rs`). On the disk backing each test
//! returns at once. The shared suite, `tests/blackbox.rs`, runs on both backings.

mod common;

use std::fmt::Write as _;
use std::io::Read as _;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant};

use common::{
    App, Canister, OPEN_CAP, Signer, canister_only, eventually, listed, now, random_blob,
    sha256_hex, snapshot, status,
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

fn upload(app: &App, signer: &Signer, body: &[u8]) -> Response {
    app.upload_as(signer, body, "application/octet-stream")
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
        snapshot(app.storage())
            .values()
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
    // Not recorded. The abandoned call may still land in the canister late; the next startup or
    // sweep then picks the blob up (the tests below), so this checks before either runs.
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
fn bytes_the_canister_gives_that_do_not_hash_to_the_name_are_502_and_logged() {
    let Some(app) = canister_app(&[]) else { return };
    let body = random_blob(1000);
    let hash = sha256_hex(&body);
    assert_eq!(status(&upload(&app, &Signer::random(), &body)), 201);
    app.canister().unwrap().corrupt(&body[100..164]);

    let from = app.log().len();
    let read = app.read(&hash).send().unwrap();
    assert_eq!(status(&read), 502);
    names_no_canister(&app, read);
    app.wait_for_log(from, |line| {
        line.contains(&hash) && line.contains("hash to")
    });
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

/// The canister's settings with `flag` and its value left out, and `extra` added.
fn settings_without(canister: &Canister, flag: &str, extra: &[String]) -> Vec<String> {
    let all = canister.settings();
    let mut kept: Vec<String> = all
        .chunks(2)
        .filter(|pair| pair[0] != flag)
        .flatten()
        .cloned()
        .collect();
    kept.extend_from_slice(extra);
    kept
}

/// Starts the app with `settings` and returns what it wrote to stderr as it refused to start.
/// Panics if it starts, or has not stopped within a minute.
fn refused_startup(settings: &[String]) -> String {
    let storage = tempfile::tempdir().unwrap();
    let settings: Vec<&str> = settings.iter().map(String::as_str).collect();
    let mut launch = App::launch(storage.path(), &settings);
    let mut child = launch
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // The app prints nothing on stdout until it is listening.
    let mut stdout = child.stdout.take().unwrap();
    let (said, heard) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let mut first = [0u8; 1];
        let _ = said.send(stdout.read(&mut first).unwrap_or(0) > 0);
    });
    let started = Instant::now();
    let status = loop {
        if let Some(status) = child.try_wait().unwrap() {
            break status;
        }
        let listening = heard.try_recv().unwrap_or(false);
        if listening || started.elapsed() > Duration::from_secs(60) {
            let _ = child.kill();
            let _ = child.wait();
            panic!("the app started, or neither started nor refused within a minute");
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let mut stderr = String::new();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut stderr)
        .unwrap();
    assert!(!status.success(), "the app exited cleanly: {stderr}");
    stderr
}

#[test]
fn each_missing_canister_setting_stops_startup_naming_it() {
    if !canister_only() {
        return;
    }
    let canister = Canister::start();
    for (flag, variable) in [
        ("--canister-id", "TOON_BLOB_CANISTER_ID"),
        ("--ic-url", "TOON_BLOB_IC_URL"),
        ("--ic-identity-file", "TOON_BLOB_IC_IDENTITY_FILE"),
    ] {
        let stderr = refused_startup(&settings_without(&canister, flag, &[]));
        assert!(stderr.contains(variable), "{flag} left out: {stderr}");
    }
}

#[test]
fn a_missing_or_unreadable_identity_key_file_stops_startup_naming_the_setting() {
    if !canister_only() {
        return;
    }
    let canister = Canister::start();
    let dir = tempfile::tempdir().unwrap();
    let not_a_key = dir.path().join("not-a-key.pem");
    std::fs::write(&not_a_key, "not a key").unwrap();
    for file in [dir.path().join("absent.pem"), not_a_key] {
        let extra = ["--ic-identity-file".to_owned(), file.display().to_string()];
        let stderr = refused_startup(&settings_without(&canister, "--ic-identity-file", &extra));
        assert!(
            stderr.contains("TOON_BLOB_IC_IDENTITY_FILE")
                && stderr.contains(&*file.to_string_lossy()),
            "{}: {stderr}",
            file.display()
        );
    }
}

#[test]
fn a_canister_that_cannot_be_reached_stops_startup() {
    if !canister_only() {
        return;
    }
    let canister = Canister::start();
    // Nothing listens on port 1.
    let extra = ["--ic-url".to_owned(), "http://127.0.0.1:1".to_owned()];
    let stderr = refused_startup(&settings_without(&canister, "--ic-url", &extra));
    assert!(stderr.contains("cannot be reached"), "{stderr}");
}

#[test]
fn an_identity_the_canister_does_not_permit_stops_startup() {
    if !canister_only() {
        return;
    }
    let canister = Canister::start();
    let dir = tempfile::tempdir().unwrap();
    let (stranger, principal) = common::canister::fresh_identity(dir.path());
    let extra = [
        "--ic-identity-file".to_owned(),
        stranger.display().to_string(),
    ];
    let stderr = refused_startup(&settings_without(&canister, "--ic-identity-file", &extra));
    assert!(
        stderr.contains("permitted") && stderr.contains(&principal.to_text()),
        "{stderr}"
    );
}

#[test]
fn a_given_root_key_is_used_instead_of_asking_the_network() {
    if !canister_only() {
        return;
    }
    let canister = Canister::start();
    // A root key the network does not hold: every answer fails its check, so startup is refused.
    let mut wrong = hex::decode(canister.root_key_hex()).unwrap();
    let last = wrong.len() - 1;
    wrong[last] ^= 1;
    let extra = ["--ic-root-key".to_owned(), hex::encode(&wrong)];
    refused_startup(&settings_without(&canister, "--ic-root-key", &extra));

    // The network's own key: the app starts and keeps a blob.
    let key = canister.root_key_hex();
    let app = App::start_on(canister, &["--ic-root-key", &key]);
    let signer = Signer::random();
    let body = b"kept with a given root key";
    let response = upload(&app, &signer, body);
    assert_eq!(response.status(), 201, "{:?}", response.text());
    assert!(app.canister().unwrap().holds(&sha256_hex(body)));
}

#[test]
fn an_empty_root_key_is_no_key_and_the_local_network_is_asked_for_its_own() {
    let Some(app) = canister_app(&["--ic-root-key", ""]) else {
        return;
    };
    let body = b"kept with an empty root key setting";
    let response = upload(&app, &Signer::random(), body);
    assert_eq!(response.status(), 201, "{:?}", response.text());
}

#[test]
fn a_root_key_that_is_not_hex_stops_startup_naming_the_setting() {
    if !canister_only() {
        return;
    }
    let canister = Canister::start();
    let extra = ["--ic-root-key".to_owned(), "not hex".to_owned()];
    let stderr = refused_startup(&settings_without(&canister, "--ic-root-key", &extra));
    assert!(stderr.contains("TOON_BLOB_IC_ROOT_KEY"), "{stderr}");
}

/// The largest blob one canister call carries.
const ONE_CALL_CEILING: u64 = blossom::config::CANISTER_CALL_MAX_BLOB_BYTES;

#[test]
fn a_size_limit_over_one_canister_call_stops_startup_naming_the_limit_and_the_ceiling() {
    if !canister_only() {
        return;
    }
    let canister = Canister::start();
    let over = (ONE_CALL_CEILING + 1).to_string();
    for (flag, variable) in [
        ("--max-blob-bytes", "TOON_BLOB_MAX_BLOB_BYTES"),
        ("--mirror-max-bytes", "TOON_MIRROR_MAX_BYTES"),
    ] {
        let extra = [flag.to_owned(), over.clone()];
        let stderr = refused_startup(&settings_without(&canister, flag, &extra));
        assert!(
            stderr.contains(variable)
                && stderr.contains(&over)
                && stderr.contains(&ONE_CALL_CEILING.to_string()),
            "{flag}: {stderr}"
        );
    }
}

#[test]
fn a_blob_at_the_one_call_ceiling_is_kept_and_read_back() {
    let ceiling = ONE_CALL_CEILING.to_string();
    let Some(app) = canister_app(&["--max-blob-bytes", &ceiling, "--mirror-max-bytes", &ceiling])
    else {
        return;
    };
    let body = random_blob(usize::try_from(ONE_CALL_CEILING).unwrap());
    assert_eq!(status(&upload(&app, &Signer::random(), &body)), 201);
    let read = app.read(&sha256_hex(&body)).send().unwrap();
    assert_eq!(read.bytes().unwrap().as_ref(), body.as_slice());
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

/// The hashes `owner` holds, sorted.
fn listed_hashes(app: &App, owner: &Signer) -> Vec<String> {
    let mut hashes: Vec<String> = listed(app, &owner.pubkey())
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
    if !canister_only() {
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
    assert_eq!(listed_hashes(&app, &first), both);
    assert_eq!(listed_hashes(&app, &second), vec![shared_hash]);
}

#[test]
fn a_blob_whose_bytes_on_disk_do_not_match_its_hash_fails_the_copy_and_is_not_copied() {
    if !canister_only() {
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
    if !canister_only() {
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

    eventually(
        "the canister still keeps the blob 30 s after its holding expired",
        || !canister.holds(&hash) && canister.holding_keys(&hash).is_empty(),
    );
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

/// The cycles balance a status line reports, if `line` is one, with the bytes held and blob count.
/// The line ends with the days of runway, which [`runway`] reads.
fn status_line(line: &str) -> Option<(u128, u64, u64)> {
    let rest = line.strip_prefix("canister status: cycles balance ")?;
    let (cycles, rest) = rest.split_once(", bytes held ")?;
    let (bytes, rest) = rest.split_once(", blob count ")?;
    let (count, _) = rest.split_once(", runway ")?;
    Some((
        cycles.parse().ok()?,
        bytes.parse().ok()?,
        count.parse().ok()?,
    ))
}

/// The days of runway a status line states, or `None` for an unbounded one.
fn runway(line: &str) -> Option<u128> {
    let days = line.split_once(", runway about ")?.1;
    days.strip_suffix(" days")?.parse().ok()
}

#[test]
fn the_log_shows_the_cycles_balance_bytes_held_and_blob_count_at_startup_and_on_every_sweep() {
    if !canister_only() {
        return;
    }
    let app = App::start_short_with(3600, 1, &OPEN_CAP);
    let first = app.wait_for_log(0, |line| status_line(line).is_some());
    let (cycles, bytes, count) = status_line(&app.log()[first]).unwrap();
    assert!(cycles > 0);
    assert_eq!((bytes, count), (0, 0));
    assert!(app.log()[first].ends_with(", runway unbounded (nothing held)"));

    let body = random_blob(1000);
    assert_eq!(status(&upload(&app, &Signer::random(), &body)), 201);
    // The next sweep reports the blob just kept, and how long the balance holds it.
    let kept = app.wait_for_log(first + 1, |line| {
        status_line(line).is_some_and(|(_, bytes, count)| bytes == 1000 && count == 1)
    });
    assert!(runway(&app.log()[kept]).is_some_and(|days| days > 0));
}

#[test]
fn startup_asks_the_canister_for_its_status_once_and_logs_that_answer() {
    // Never swept, so every status call is startup's.
    let Some(app) = canister_app(&[]) else { return };
    app.wait_for_log(0, |line| status_line(line).is_some());
    let asked = app
        .canister()
        .unwrap()
        .calls()
        .into_iter()
        .filter(|(_, method)| method == "status")
        .count();
    assert_eq!(asked, 1);
}

fn is_cycles_warning(line: &str) -> bool {
    line.starts_with("warning: the canister's cycles balance")
}

#[test]
fn a_warning_is_logged_when_the_cycles_balance_is_below_the_warning_level_and_not_above_it() {
    if !canister_only() {
        return;
    }
    // The harness funds each canister with 100 T cycles.
    let above_the_balance = App::start_short_with(
        3600,
        1,
        &[
            OPEN_CAP[0],
            OPEN_CAP[1],
            "--cycles-warning-level",
            "1000000000000000",
        ],
    );
    let warned = above_the_balance.wait_for_log(0, is_cycles_warning);
    // On every sweep too, not just at startup.
    above_the_balance.wait_for_log(warned + 1, is_cycles_warning);

    let below_the_balance = App::start_short_with(
        3600,
        1,
        &[OPEN_CAP[0], OPEN_CAP[1], "--cycles-warning-level", "1"],
    );
    let first = below_the_balance.wait_for_log(0, |line| status_line(line).is_some());
    below_the_balance.wait_for_log(first + 1, |line| status_line(line).is_some());
    assert!(
        !below_the_balance
            .log()
            .iter()
            .any(|line| is_cycles_warning(line)),
        "a warning was logged above the warning level"
    );
}

#[test]
fn a_warning_is_logged_when_the_balance_covers_fewer_days_than_the_warning_days() {
    if !canister_only() {
        return;
    }
    // 100 T cycles hold 1000 bytes for billions of days: more days than that are asked for.
    let app = App::start_short_with(
        3600,
        1,
        &[
            OPEN_CAP[0],
            OPEN_CAP[1],
            "--cycles-warning-days",
            "100000000000",
        ],
    );
    let from = app.wait_for_log(0, |line| status_line(line).is_some());
    // Nothing held: no runway to run short of.
    assert!(!app.log().iter().any(|line| is_cycles_warning(line)));
    assert_eq!(
        status(&upload(&app, &Signer::random(), &random_blob(1000))),
        201
    );
    let warned = app.wait_for_log(from, is_cycles_warning);
    assert!(
        app.log()[warned].contains("100000000000-day"),
        "{}",
        app.log()[warned]
    );
}

#[test]
fn a_failed_status_call_is_logged_and_stops_neither_the_app_nor_the_sweep() {
    if !canister_only() {
        return;
    }
    let app = App::start_short_with(3600, 1, &OPEN_CAP);
    let body = random_blob(1000);
    assert_eq!(status(&upload(&app, &Signer::random(), &body)), 201);

    let canister = app.canister().unwrap();
    canister.stop();
    let failed = app.wait_for_log(0, |line| {
        line.starts_with("warning: the canister's status could not be read")
    });
    // Still sweeping: the failure is logged again on the next pass.
    app.wait_for_log(failed + 1, |line| {
        line.starts_with("warning: the canister's status could not be read")
    });

    canister.resume();
    app.wait_for_log(failed + 1, |line| {
        status_line(line).is_some_and(|(_, bytes, count)| bytes == 1000 && count == 1)
    });
    assert_eq!(status(&app.read(&sha256_hex(&body)).send().unwrap()), 200);
}

#[test]
fn an_upload_that_would_pass_the_storage_cap_is_refused_and_not_kept_in_the_canister() {
    if !canister_only() {
        return;
    }
    let app = App::start_short_with(3600, 1, &["--storage-cap-bytes", "1500"]);
    let signer = Signer::random();
    let kept = random_blob(1000);
    assert_eq!(status(&upload(&app, &signer, &kept)), 201);
    let over = random_blob(1000);
    let refused = upload(&app, &signer, &over);
    assert_eq!(status(&refused), 507);
    names_no_canister(&app, refused);
    assert_eq!(status(&app.read(&sha256_hex(&over)).send().unwrap()), 404);

    let from = app.log().len();
    let line = app.wait_for_log(from, |line| status_line(line).is_some());
    let (_, bytes, count) = status_line(&app.log()[line]).unwrap();
    assert_eq!(
        (bytes, count),
        (1000, 1),
        "the canister holds more than the cap allowed"
    );
}

/// Names of calls that move cycles out of a canister or a wallet: the management canister's
/// `deposit_cycles`, a cycles wallet's `wallet_send`, the cycles ledger's `withdraw`, the cycles
/// minting canister's `notify_top_up`, and the Rust APIs that attach cycles to a call.
const SENDS_CYCLES: [&str; 12] = [
    "deposit_cycles",
    "wallet_send",
    "wallet_call",
    "notify_top_up",
    "provisional_top_up",
    "with_cycles",
    "call_with_payment",
    "msg_cycles_",
    "cycles_ledger",
    "ManagementCanister",
    "aaaaa-aa",
    "rkp4c-7iaaa-aaaaa-aaaaq-cai",
];

fn sources_under(dir: &std::path::Path) -> Vec<(std::path::PathBuf, String)> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir(dir).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() {
            found.extend(sources_under(&path));
        } else if path
            .extension()
            .is_some_and(|e| e == "rs" || e == "did" || e == "toml")
        {
            let text = std::fs::read_to_string(&path).unwrap();
            found.push((path, text));
        }
    }
    found
}

#[test]
fn nothing_in_the_blob_app_or_its_canister_can_send_cycles() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"));
    let mut sources = sources_under(&root.join("src"));
    sources.extend(sources_under(&root.join("canister/blob")));
    sources.push((
        root.join("Cargo.toml"),
        std::fs::read_to_string(root.join("Cargo.toml")).unwrap(),
    ));
    for (path, text) in &sources {
        for call in SENDS_CYCLES {
            assert!(
                !text.contains(call),
                "{} names {call:?}, which sends cycles",
                path.display()
            );
        }
    }
    // The blob app calls only the blob canister, whose methods are these and none moves cycles.
    let did = std::fs::read_to_string(root.join("canister/blob/blob.did")).unwrap();
    let service = did.split_once("service :").unwrap().1;
    let mut methods: Vec<&str> = service
        .lines()
        .map(str::trim)
        .filter(|line| !line.starts_with("//"))
        .filter_map(|line| line.split_once(" : (").map(|(name, _)| name))
        .collect();
    methods.sort_unstable();
    assert_eq!(
        methods,
        [
            "end",
            "fetch",
            "keep",
            "list_records",
            "list_records_certified",
            "remove",
            "set_permitted",
            "set_record",
            "status"
        ]
    );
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

fn upload_typed(app: &App, signer: &Signer, body: &[u8], content_type: &str) -> u16 {
    status(&app.upload_as(signer, body, content_type))
}

/// What `signer` holds, as `GET /list` answers it.
fn listed_by(app: &App, signer: &Signer) -> Vec<serde_json::Value> {
    listed(app, &signer.pubkey())
}

/// What a reader sees of a blob: status, the headers that carry its facts, and its bytes.
fn seen(app: &App, hash: &str) -> (u16, Option<String>, Option<String>, Vec<u8>) {
    let response = app.read(hash).send().unwrap();
    let header = |name: &str| {
        response
            .headers()
            .get(name)
            .map(|v| v.to_str().unwrap().to_owned())
    };
    let (code, content_type, sunset) =
        (status(&response), header("content-type"), header("sunset"));
    (
        code,
        content_type,
        sunset,
        response.bytes().unwrap().to_vec(),
    )
}

#[test]
fn a_fresh_storage_directory_on_a_canister_that_holds_blobs_serves_them_and_lists_them_for_their_owners()
 {
    let Some(app) = canister_app(&[]) else { return };
    let (first, second) = (Signer::random(), Signer::random());
    let (text, image, shared) = (random_blob(1000), random_blob(2000), random_blob(3000));
    assert_eq!(upload_typed(&app, &first, &text, "text/plain"), 201);
    assert_eq!(upload_typed(&app, &second, &image, "image/png"), 201);
    assert_eq!(upload_typed(&app, &first, &shared, "application/pdf"), 201);
    assert_eq!(upload_typed(&app, &second, &shared, "application/pdf"), 200);
    let hashes = [&text, &image, &shared].map(|b| sha256_hex(b));
    let before = hashes.clone().map(|h| seen(&app, &h));
    let lists = (listed_by(&app, &first), listed_by(&app, &second));

    let app = app.restart_fresh(&OPEN_CAP);
    assert_eq!(hashes.map(|h| seen(&app, &h)), before);
    assert_eq!((listed_by(&app, &first), listed_by(&app, &second)), lists);
    assert_eq!(lists.0.len(), 2);
    assert_eq!(lists.1.len(), 2);
}

#[test]
fn a_holding_the_canister_does_not_have_is_dropped_at_startup() {
    let Some(app) = canister_app(&[]) else { return };
    let (first, second) = (Signer::random(), Signer::random());
    let (shared, alone, kept) = (random_blob(1000), random_blob(1100), random_blob(1200));
    let [shared_hash, alone_hash, kept_hash] = [&shared, &alone, &kept].map(|b| sha256_hex(b));
    assert_eq!(status(&upload(&app, &first, &shared)), 201);
    assert_eq!(status(&upload(&app, &second, &shared)), 200);
    assert_eq!(status(&upload(&app, &first, &alone)), 201);
    assert_eq!(status(&upload(&app, &first, &kept)), 201);

    let canister = app.canister().unwrap();
    canister.end(&shared_hash, &first.pubkey());
    canister.remove(&alone_hash);
    let app = app.restart_with(&OPEN_CAP);

    let first_holds: Vec<String> = listed_by(&app, &first)
        .iter()
        .map(|d| d["sha256"].as_str().unwrap().to_owned())
        .collect();
    assert_eq!(first_holds, [kept_hash.as_str()]);
    assert_eq!(listed_by(&app, &second).len(), 1);
    assert_eq!(status(&app.read(&shared_hash).send().unwrap()), 200);
    assert_eq!(status(&app.read(&alone_hash).send().unwrap()), 404);
    assert_eq!(status(&app.read(&kept_hash).send().unwrap()), 200);
    // The owner whose record went can no longer delete the blob as theirs.
    assert_eq!(delete(&app, &first, &shared_hash), 403);
}

#[test]
fn a_holding_the_canister_has_is_added_at_startup_with_the_same_owner_expiry_type_and_size() {
    let Some(app) = canister_app(&[]) else { return };
    let beside = app.start_beside(&OPEN_CAP);
    let owner = Signer::random();
    let body = random_blob(5000);
    let hash = sha256_hex(&body);
    assert_eq!(upload_typed(&beside, &owner, &body, "text/csv"), 201);
    let (kept, list) = (seen(&beside, &hash), listed_by(&beside, &owner));
    assert_eq!(status(&app.read(&hash).send().unwrap()), 404);

    let app = app.restart_with(&OPEN_CAP);
    assert_eq!(seen(&app, &hash), kept);
    assert_eq!(listed_by(&app, &owner), list);
    assert_eq!(list[0]["size"], 5000);
    assert_eq!(list[0]["type"], "text/csv");
    // The owner's holding is theirs on the rebuilt server too.
    assert!(matches!(delete(&app, &owner, &hash), 200 | 204));
}

#[test]
fn a_blob_kept_in_the_canister_behind_a_running_servers_back_appears_after_the_next_sweep() {
    if !canister_only() {
        return;
    }
    // Swept every second.
    let app = App::start_short(3600, 1);
    let beside = app.start_beside(&OPEN_CAP);
    let owner = Signer::random();
    let body = random_blob(1000);
    let hash = sha256_hex(&body);
    assert_eq!(status(&upload(&beside, &owner, &body)), 201);
    eventually(
        "the blob kept behind the server's back never appeared",
        || status(&app.read(&hash).send().unwrap()) == 200,
    );
    assert_eq!(listed_by(&app, &owner).len(), 1);
    assert_eq!(seen(&app, &hash), seen(&beside, &hash));
}

#[test]
fn the_startup_rebuild_lists_the_canisters_records_through_consensus_not_a_query() {
    let Some(app) = canister_app(&[]) else { return };
    assert_eq!(
        status(&upload(&app, &Signer::random(), &random_blob(1000))),
        201
    );
    let app = app.restart_fresh(&OPEN_CAP);
    let calls = app.canister().unwrap().calls();
    assert!(
        calls.contains(&("call".into(), "list_records_certified".into())),
        "no consensus listing in {calls:?}"
    );
    assert!(
        !calls.iter().any(|(_, method)| method == "list_records"),
        "a query listing in {calls:?}"
    );
}

/// The holding keys the canister keeps on the blob `hash`, sorted.
fn sorted_keys(canister: &Canister, hash: &str) -> Vec<String> {
    let mut keys = canister.holding_keys(hash);
    keys.sort();
    keys
}

/// Two owners' holdings on one blob, the second taken `gap` after the first was asked for, with
/// a retention period of twice `gap`: the first expires while the second keeps the blob, for
/// about as long as `gap` again. Returns the app, the blob's hash, the first and second owner,
/// and when the first holding has surely expired.
fn two_holdings_a_gap_apart(gap: u32, sweep_secs: u32) -> (App, String, Signer, Signer, Instant) {
    let gap = Duration::from_secs(gap.into());
    let app = App::start_short(2 * u32::try_from(gap.as_secs()).unwrap(), sweep_secs);
    let (first, second) = (Signer::random(), Signer::random());
    let body = random_blob(1000);
    let hash = sha256_hex(&body);
    // Holdings run from when the app reads the request, between these two instants.
    let asked = Instant::now();
    assert_eq!(status(&upload(&app, &first, &body)), 201);
    let first_expired = Instant::now() + 2 * gap + Duration::from_millis(1100);
    std::thread::sleep((asked + gap).saturating_duration_since(Instant::now()));
    assert_eq!(status(&upload(&app, &second, &body)), 200);
    let mut owners = vec![first.pubkey(), second.pubkey()];
    owners.sort();
    assert_eq!(sorted_keys(app.canister().unwrap(), &hash), owners);
    (app, hash, first, second, first_expired)
}

#[test]
fn an_expired_holding_left_in_the_canister_is_not_rebuilt_and_its_record_is_ended() {
    if !canister_only() {
        return;
    }
    // Never swept: the record is still in the canister when the fresh server starts.
    let (app, hash, first, second, first_expired) = two_holdings_a_gap_apart(10, 3600);
    std::thread::sleep(first_expired.saturating_duration_since(Instant::now()));

    let app = app.restart_fresh(&OPEN_CAP);
    assert!(listed_by(&app, &first).is_empty());
    assert_eq!(listed_by(&app, &second).len(), 1);
    assert_eq!(status(&app.read(&hash).send().unwrap()), 200);
    assert_eq!(
        sorted_keys(app.canister().unwrap(), &hash),
        [second.pubkey()]
    );
}

#[test]
fn the_sweep_ends_an_expired_holdings_record_in_the_canister_while_another_keeps_the_blob() {
    if !canister_only() {
        return;
    }
    let (app, hash, _first, second, _) = two_holdings_a_gap_apart(10, 1);
    let canister = app.canister().unwrap();
    eventually(
        "the expired holding's record is still in the canister",
        || sorted_keys(canister, &hash) == [second.pubkey()],
    );
    assert_eq!(status(&app.read(&hash).send().unwrap()), 200);
}
