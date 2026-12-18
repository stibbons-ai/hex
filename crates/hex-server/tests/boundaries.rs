//! Dependency direction between the workspace crates, read from their manifests: Domain
//! depends on nothing, Application on Domain, Adapters on Application and Domain, and only
//! the Server composes them. The CLI has no dependencies at all, so it cannot reach service
//! state or the network except through the control socket.

use std::fs;
use std::path::Path;

const TABLES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// Every dependency name in `crate_dir`'s manifest, target-specific ones included.
fn dependencies(crate_dir: &str) -> Vec<String> {
    let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("..")
        .join(crate_dir)
        .join("Cargo.toml");
    let manifest: toml::Table = fs::read_to_string(manifest).unwrap().parse().unwrap();
    let targets = manifest
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|targets| targets.values().filter_map(toml::Value::as_table));
    std::iter::once(&manifest)
        .chain(targets)
        .flat_map(|table| TABLES.iter().filter_map(|name| table.get(*name)))
        .flat_map(|deps| deps.as_table().unwrap().keys().cloned())
        .collect()
}

#[test]
fn workspace_crates_depend_only_inwards() {
    let workspace: toml::Table =
        fs::read_to_string(Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml"))
            .unwrap()
            .parse()
            .unwrap();
    assert_eq!(
        workspace["workspace"]["members"].as_array().unwrap(),
        &vec![toml::Value::from("crates/*")],
        "update the crate table below for new members"
    );
    let mut crates: Vec<String> = fs::read_dir(Path::new(env!("CARGO_MANIFEST_DIR")).join(".."))
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .collect();
    crates.sort();

    // (crate, workspace crates it may depend on, external crates allowed)
    let rules: [(&str, &[&str], bool); 6] = [
        ("hex-adapters", &["hex-application", "hex-domain"], true),
        ("hex-application", &["hex-domain"], false),
        ("hex-cli", &[], false),
        ("hex-domain", &[], false),
        (
            "hex-server",
            &["hex-adapters", "hex-application", "hex-domain"],
            true,
        ),
        ("hex-sync", &[], true),
    ];
    assert_eq!(
        crates,
        rules.map(|(name, _, _)| name),
        "a crate without a rule"
    );
    for (name, inner, externals) in rules {
        for dep in dependencies(name) {
            let allowed = if crates.contains(&dep) {
                inner.contains(&dep.as_str())
            } else {
                externals
            };
            assert!(allowed, "{name} must not depend on {dep}");
        }
    }
}
