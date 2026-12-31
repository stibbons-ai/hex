//! Dependency direction between the workspace crates, read from their manifests: Domain
//! depends on no workspace crate and only on UUID and serialization support, Application on
//! Domain alone, Adapters on Application and Domain. Server composes the service; the manual
//! eval composes only extraction. The CLI has no dependencies at all, runtime or dev, so it
//! cannot reach service state or the network except through the control socket.

use std::fs;
use std::path::Path;

const TABLES: [&str; 3] = ["dependencies", "dev-dependencies", "build-dependencies"];

/// The package name of every dependency in `manifest`, target-specific ones included,
/// resolving `package = …` renames, also when inherited from `workspace`'s dependencies.
fn dependencies(manifest: &toml::Table, workspace: &toml::Table) -> Vec<String> {
    let inherited = workspace
        .get("workspace")
        .and_then(|w| w.get("dependencies"))
        .and_then(toml::Value::as_table);
    let targets = manifest
        .get("target")
        .and_then(toml::Value::as_table)
        .into_iter()
        .flat_map(|targets| targets.values().filter_map(toml::Value::as_table));
    std::iter::once(manifest)
        .chain(targets)
        .flat_map(|table| TABLES.iter().filter_map(|name| table.get(*name)))
        .flat_map(|deps| deps.as_table().unwrap())
        .map(|(key, spec)| {
            let spec = match spec.get("workspace").and_then(toml::Value::as_bool) {
                Some(true) => inherited.and_then(|deps| deps.get(key)),
                _ => Some(spec),
            };
            spec.and_then(|spec| spec.get("package"))
                .and_then(toml::Value::as_str)
                .unwrap_or(key)
                .to_owned()
        })
        .collect()
}

fn parse(path: &Path) -> toml::Table {
    fs::read_to_string(path).unwrap().parse().unwrap()
}

#[test]
fn renamed_dependencies_resolve_to_their_package() {
    let workspace: toml::Table = r#"
        [workspace.dependencies]
        inherited = { package = "hex-domain", path = "crates/hex-domain" }
        plain = "1"
    "#
    .parse()
    .unwrap();
    let manifest: toml::Table = r#"
        [dependencies]
        libc = "0.2"
        inherited = { workspace = true }
        plain = { workspace = true }
        [dev-dependencies]
        x = { package = "hex-sync", path = "../hex-sync" }
        [target.'cfg(unix)'.build-dependencies]
        z = { package = "hex-cli", path = "../hex-cli" }
    "#
    .parse()
    .unwrap();
    let mut found = dependencies(&manifest, &workspace);
    found.sort();
    assert_eq!(
        found,
        ["hex-cli", "hex-domain", "hex-sync", "libc", "plain"]
    );
}

/// (crate, workspace crates it may depend on, external crates allowed: `None` for any)
type Rule = (
    &'static str,
    &'static [&'static str],
    Option<&'static [&'static str]>,
);

#[test]
fn workspace_crates_depend_only_inwards() {
    let workspace = parse(&Path::new(env!("CARGO_MANIFEST_DIR")).join("../../Cargo.toml"));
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

    let rules: [Rule; 7] = [
        ("hex-adapters", &["hex-application", "hex-domain"], None),
        ("hex-application", &["hex-domain"], Some(&[])),
        ("hex-cli", &[], Some(&[])),
        // toml only to test serde.
        ("hex-domain", &[], Some(&["serde", "toml", "uuid"])),
        (
            "hex-eval",
            &["hex-adapters", "hex-application", "hex-domain"],
            Some(&["serde", "serde_json", "tempfile"]),
        ),
        (
            "hex-server",
            &["hex-adapters", "hex-application", "hex-domain"],
            None,
        ),
        ("hex-sync", &[], None),
    ];
    assert_eq!(
        crates,
        rules.map(|(name, _, _)| name),
        "a crate without a rule"
    );
    for (name, inner, externals) in rules {
        let manifest = Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("..")
            .join(name)
            .join("Cargo.toml");
        for dep in dependencies(&parse(&manifest), &workspace) {
            let allowed = if crates.contains(&dep) {
                inner.contains(&dep.as_str())
            } else {
                externals.is_none_or(|allowed| allowed.contains(&dep.as_str()))
            };
            assert!(allowed, "{name} must not depend on {dep}");
        }
    }
}
