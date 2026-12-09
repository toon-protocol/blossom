//! Guards on this repo's half of the contract with the host bundle's connector: the compose file.
//! They read the files as text and parse them; nothing here needs Docker.

use std::fs;
use std::path::PathBuf;

use serde_yaml_ng::Value as Yaml;

fn repo_file(path: &str) -> String {
    let path = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join(path);
    fs::read_to_string(&path).unwrap_or_else(|e| panic!("{}: {e}", path.display()))
}

fn yaml(name: &str) -> Yaml {
    serde_yaml_ng::from_str(&repo_file(&format!("deploy/{name}"))).expect("valid YAML")
}

fn service<'a>(compose: &'a Yaml, name: &str) -> &'a Yaml {
    compose
        .get("services")
        .and_then(|s| s.get(name))
        .unwrap_or_else(|| panic!("service {name} missing"))
}

/// A YAML sequence as strings; numbers count too, since `expose: [3001]` is a number.
fn strings(value: Option<&Yaml>) -> Vec<String> {
    value
        .and_then(Yaml::as_sequence)
        .map(|seq| {
            seq.iter()
                .filter_map(|v| {
                    v.as_str()
                        .map(str::to_owned)
                        .or_else(|| v.as_u64().map(|n| n.to_string()))
                })
                .collect()
        })
        .unwrap_or_default()
}

#[test]
fn the_compose_file_runs_only_the_blob_app_unless_a_devnet_asks_for_its_local_ic() {
    let compose = yaml("docker-compose.yml");
    let services = compose["services"].as_mapping().unwrap();
    let always: Vec<_> = services
        .iter()
        .filter(|(_, service)| service.get("profiles").is_none())
        .filter_map(|(name, _)| name.as_str())
        .collect();
    assert_eq!(always, ["blossom"]);
    let names: Vec<_> = services.keys().filter_map(Yaml::as_str).collect();
    assert_eq!(names, ["blossom", "ic"]);
    assert_eq!(
        strings(service(&compose, "ic").get("profiles")),
        ["local-ic"]
    );
}

#[test]
fn the_local_ic_is_published_on_loopback_only_and_keeps_its_state_on_a_volume() {
    let compose = yaml("docker-compose.yml");
    let ic = service(&compose, "ic");
    for port in strings(ic.get("ports")) {
        assert!(port.starts_with("127.0.0.1:"), "{port}");
    }
    assert!(strings(ic.get("volumes")).contains(&"ic_state:/state".to_owned()));
    assert!(compose["volumes"].get("ic_state").is_some());
}

#[test]
fn blossom_joins_edge_blossom_under_the_alias_the_connector_delivers_to() {
    let compose = yaml("docker-compose.yml");
    let networks = service(&compose, "blossom")["networks"]
        .as_mapping()
        .unwrap();
    assert!(networks.contains_key("default"));
    assert_eq!(
        strings(networks["edge-blossom"].get("aliases")),
        ["blossom"]
    );
    assert_eq!(
        compose["networks"]["edge-blossom"]["external"].as_bool(),
        Some(true)
    );
}

#[test]
fn blossom_exposes_the_write_port_and_publishes_nothing() {
    let compose = yaml("docker-compose.yml");
    let blossom = service(&compose, "blossom");
    let exposed = strings(blossom.get("expose"));
    assert!(exposed.contains(&"3001".to_owned()), "{exposed:?}");
    assert!(blossom.get("ports").is_none(), "blossom publishes ports");
}

#[test]
fn blobs_live_on_a_named_volume() {
    let compose = yaml("docker-compose.yml");
    let mounts = strings(service(&compose, "blossom").get("volumes"));
    assert!(mounts.contains(&"blob_data:/data".to_owned()), "{mounts:?}");
    assert!(
        compose["volumes"].get("blob_data").is_some(),
        "blob_data must be a declared named volume"
    );
}

/// The relay's connector delivers to these paths on the write port; renaming one breaks it.
#[test]
fn the_paid_paths_are_served_on_the_write_port() {
    let source = repo_file("src/upload.rs");
    for path in ["/upload", "/mirror", "/media"] {
        assert!(
            source.contains(&format!(".route(\"{path}\", put(")),
            "the write port no longer serves PUT {path}"
        );
    }
}

/// The canister backing calls the network over HTTPS from the image; without CA certificates the
/// agent can't build its HTTP client and the app panics at startup.
#[test]
fn the_image_carries_the_ca_certificates() {
    let dockerfile = repo_file("Dockerfile");
    let runtime = dockerfile.rsplit("\nFROM ").next().unwrap();
    assert!(runtime.contains("ca-certificates"), "{runtime}");
}

/// deploy/auto-apply.sh run against a throwaway checkout: a local bare `origin`, and a stub
/// `docker` on PATH that logs each call and answers `manifest inspect` as told. Real git, no
/// Docker. The checkout runs commit `applied` and `origin/main` is one merge ahead.
struct Host {
    dir: PathBuf,
    applied: String,
    merged: String,
}

impl Host {
    fn checkout(&self) -> PathBuf {
        self.dir.join("checkout")
    }

    fn git(&self, args: &[&str], env: &[(&str, &str)]) -> String {
        git_in(&self.checkout(), args, env)
    }

    fn head(&self) -> String {
        self.git(&["rev-parse", "HEAD"], &[])
    }

    fn applied_file(&self) -> String {
        fs::read_to_string(self.checkout().join("deploy/.applied"))
            .unwrap()
            .trim()
            .to_owned()
    }

    fn docker_calls(&self) -> String {
        fs::read_to_string(self.dir.join("docker.log")).unwrap_or_default()
    }

    /// One tick of the timer, with the merge's image published or not.
    fn tick(&self, image_published: bool) -> std::process::Output {
        let path = format!(
            "{}:{}",
            self.dir.join("bin").display(),
            std::env::var("PATH").unwrap()
        );
        std::process::Command::new("bash")
            .arg(self.checkout().join("deploy/auto-apply.sh"))
            .envs(isolated_git())
            .env("PATH", path)
            .env("TOON_AUTOAPPLY_LOCK", self.dir.join("lock"))
            .env("STUB_LOG", self.dir.join("docker.log"))
            .env("MANIFEST_EXIT", if image_published { "0" } else { "1" })
            .output()
            .unwrap()
    }
}

fn isolated_git() -> [(&'static str, &'static str); 6] {
    [
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_AUTHOR_NAME", "t"),
        ("GIT_AUTHOR_EMAIL", "t@example.com"),
        ("GIT_COMMITTER_NAME", "t"),
        ("GIT_COMMITTER_EMAIL", "t@example.com"),
    ]
}

fn git_in(dir: &std::path::Path, args: &[&str], env: &[(&str, &str)]) -> String {
    let out = std::process::Command::new("git")
        .current_dir(dir)
        .args(args)
        .envs(isolated_git())
        .envs(env.iter().copied())
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?}: {out:?}");
    String::from_utf8(out.stdout).unwrap().trim().to_owned()
}

/// `merged_at` is the merge's committer date, as git reads it (e.g. "@1700000000 +0000").
fn host(name: &str, merged_at: Option<&str>) -> Host {
    let dir =
        std::env::temp_dir().join(format!("blossom-auto-apply-{name}-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    let checkout = dir.join("checkout");
    fs::create_dir_all(checkout.join("deploy")).unwrap();
    fs::create_dir_all(dir.join("bin")).unwrap();
    git_in(
        &dir,
        &["init", "-q", "--bare", "-b", "main", "origin.git"],
        &[],
    );
    git_in(&checkout, &["init", "-q", "-b", "main"], &[]);
    git_in(
        &checkout,
        &["remote", "add", "origin", "../origin.git"],
        &[],
    );
    for file in ["auto-apply.sh", "docker-compose.yml"] {
        fs::write(
            checkout.join("deploy").join(file),
            repo_file(&format!("deploy/{file}")),
        )
        .unwrap();
    }
    // Untracked, as on the host. IMAGE_TAG here must not unpin the image.
    fs::write(
        checkout.join(".gitignore"),
        "deploy/.env\ndeploy/.applied\n",
    )
    .unwrap();
    fs::write(
        checkout.join("deploy/.env"),
        "DOMAIN=blobs.example.com\nSTORAGE_CAP_BYTES=1000\nIMAGE_TAG=release\n",
    )
    .unwrap();
    // Logs every call; `manifest inspect` answers MANIFEST_EXIT, everything else succeeds.
    let stub = dir.join("bin/docker");
    fs::write(
        &stub,
        "#!/usr/bin/env bash\n\
         echo \"$* IMAGE_TAG=${IMAGE_TAG:-}\" >> \"$STUB_LOG\"\n\
         [ \"$1\" = manifest ] && exit \"$MANIFEST_EXIT\"\n\
         exit 0\n",
    )
    .unwrap();
    fs::set_permissions(&stub, std::os::unix::fs::PermissionsExt::from_mode(0o755)).unwrap();

    git_in(&checkout, &["add", "-A"], &[]);
    git_in(&checkout, &["commit", "-qm", "applied"], &[]);
    let applied = git_in(&checkout, &["rev-parse", "HEAD"], &[]);
    let date_env: Vec<(&str, &str)> = merged_at
        .map(|d| vec![("GIT_COMMITTER_DATE", d)])
        .unwrap_or_default();
    git_in(
        &checkout,
        &["commit", "-q", "--allow-empty", "-m", "merged"],
        &date_env,
    );
    let merged = git_in(&checkout, &["rev-parse", "HEAD"], &[]);
    git_in(&checkout, &["push", "-q", "origin", "main"], &[]);
    git_in(&checkout, &["reset", "-q", "--hard", &applied], &[]);
    fs::write(checkout.join("deploy/.applied"), format!("{applied}\n")).unwrap();
    Host {
        dir,
        applied,
        merged,
    }
}

/// CI publishes the merge's image minutes after the merge. Until then a tick must not apply the
/// merge with the previous `:release` and mark it applied: it waits, changing nothing.
#[test]
fn auto_apply_waits_for_the_image_built_from_the_merge() {
    let host = host("waits", None);
    let out = host.tick(false);
    let stdout = String::from_utf8_lossy(&out.stdout);
    assert!(out.status.success(), "{out:?}");
    assert!(
        stdout.contains(&format!(
            "waiting for ghcr.io/toon-protocol/blossom:sha-{}",
            host.merged
        )),
        "{stdout}"
    );
    assert_eq!(
        host.head(),
        host.applied,
        "fast-forwarded without the image"
    );
    assert_eq!(host.applied_file(), host.applied);
    assert!(
        !host.docker_calls().contains("compose"),
        "{}",
        host.docker_calls()
    );
    let _ = fs::remove_dir_all(&host.dir);
}

/// A red or skipped CI run never publishes. That must not wedge the host silently.
#[test]
fn auto_apply_fails_loudly_when_the_image_never_comes() {
    let two_hours_ago = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs()
        - 2 * 3600;
    let host = host("stale", Some(&format!("@{two_hours_ago} +0000")));
    let out = host.tick(false);
    assert!(!out.status.success(), "{out:?}");
    assert!(
        String::from_utf8_lossy(&out.stderr).contains("FAILED"),
        "{out:?}"
    );
    assert_eq!(host.head(), host.applied);
    assert_eq!(host.applied_file(), host.applied);
    let _ = fs::remove_dir_all(&host.dir);
}

/// Once the image exists, the tick applies the merge with exactly that image, whatever `.env` says.
#[test]
fn auto_apply_pins_the_image_built_from_the_commit_it_applies() {
    let host = host("pins", None);
    let out = host.tick(true);
    assert!(out.status.success(), "{out:?}");
    assert_eq!(host.head(), host.merged);
    assert_eq!(host.applied_file(), host.merged);
    let calls = host.docker_calls();
    let pinned = format!("IMAGE_TAG=sha-{}", host.merged);
    for call in [
        "compose -f docker-compose.yml pull",
        "compose -f docker-compose.yml up -d",
    ] {
        assert!(
            calls
                .lines()
                .any(|l| l.starts_with(call) && l.ends_with(&pinned)),
            "{call} not run with {pinned}:\n{calls}"
        );
    }
    let _ = fs::remove_dir_all(&host.dir);
}

#[test]
fn the_compose_file_takes_the_image_tag_auto_apply_pins() {
    let compose = yaml("docker-compose.yml");
    assert_eq!(
        service(&compose, "blossom")["image"].as_str(),
        Some("ghcr.io/toon-protocol/blossom:${IMAGE_TAG:-release}")
    );
}

/// auto-apply waits for `:sha-<commit>` of main's head, so CI must publish that tag for every
/// green push to main, docs-only ones included, or a docs merge would leave it waiting.
#[test]
fn ci_publishes_a_sha_tag_for_every_push_to_main() {
    let ci: Yaml =
        serde_yaml_ng::from_str(&repo_file(".github/workflows/ci.yml")).expect("valid YAML");
    let push = &ci["on"]["push"];
    assert!(
        push.get("paths").is_none() && push.get("paths-ignore").is_none(),
        "{push:?}"
    );
    let publish = &ci["jobs"]["publish"];
    let steps = publish["steps"].as_sequence().unwrap();
    let script = steps
        .iter()
        .filter_map(|s| s.get("run").and_then(Yaml::as_str))
        .find(|run| run.contains("docker push"))
        .expect("a publish step that pushes");
    assert!(script.contains("tags=(\"sha-$GITHUB_SHA\")"), "{script}");
}
