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
fn the_compose_file_runs_only_the_blob_app() {
    let compose = yaml("docker-compose.yml");
    let names: Vec<_> = compose["services"]
        .as_mapping()
        .unwrap()
        .keys()
        .filter_map(Yaml::as_str)
        .collect();
    assert_eq!(names, ["blossom"]);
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
