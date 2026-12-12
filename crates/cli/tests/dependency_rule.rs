//! The dependency rule (spec 2.1): domain ← application and ports ←
//! adapters ← composition root, checked with `cargo metadata`.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeMap;
use std::process::Command;

/// Normal (non-dev) dependencies of each workspace package.
fn normal_dependencies() -> BTreeMap<String, Vec<String>> {
    let output = Command::new(env!("CARGO"))
        .args([
            "metadata",
            "--format-version",
            "1",
            "--no-deps",
            "--offline",
            "--locked",
        ])
        .current_dir(env!("CARGO_MANIFEST_DIR"))
        .output()
        .expect("cargo metadata runs");
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    let meta: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    meta["packages"]
        .as_array()
        .unwrap()
        .iter()
        .map(|p| {
            let deps = p["dependencies"]
                .as_array()
                .unwrap()
                .iter()
                .filter(|d| d["kind"].is_null())
                .map(|d| d["name"].as_str().unwrap().to_owned())
                .collect();
            (p["name"].as_str().unwrap().to_owned(), deps)
        })
        .collect()
}

const ADAPTERS: [&str; 5] = [
    "scwc-adapters-scaleway",
    "scwc-adapters-local",
    "scwc-installers",
    "scwc-inference",
    "scwc-mcp-server",
];
/// Transport, database, SDK and UI crates the inner layers must not use.
const OUTER_ONLY: [&str; 9] = [
    "rmcp",
    "rusqlite",
    "reqwest",
    "clap",
    "indicatif",
    "toml",
    "tracing-subscriber",
    "rand",
    "futures",
];

#[test]
fn domain_depends_on_no_workspace_crate_and_no_outer_crate() {
    let deps = normal_dependencies();
    let domain = &deps["scwc-domain"];
    assert!(!domain.iter().any(|d| d.starts_with("scwc-")), "{domain:?}");
    for forbidden in OUTER_ONLY
        .iter()
        .chain(["tokio", "async-trait", "secrecy"].iter())
    {
        assert!(
            !domain.contains(&(*forbidden).to_owned()),
            "domain uses {forbidden}"
        );
    }
}

#[test]
fn application_depends_only_on_the_domain() {
    let deps = normal_dependencies();
    let app = &deps["scwc-application"];
    let workspace: Vec<&String> = app.iter().filter(|d| d.starts_with("scwc-")).collect();
    assert_eq!(workspace, ["scwc-domain"]);
    for forbidden in OUTER_ONLY {
        assert!(
            !app.contains(&forbidden.to_owned()),
            "application uses {forbidden}"
        );
    }
}

#[test]
fn adapters_depend_inward_only_and_never_on_each_other() {
    let deps = normal_dependencies();
    for adapter in ADAPTERS {
        for d in deps[adapter]
            .iter()
            .filter(|d| d.starts_with("scwc-") || *d == "scaleway-client")
        {
            assert!(
                d == "scwc-domain" || d == "scwc-application",
                "{adapter} depends on {d}"
            );
        }
    }
}

#[test]
fn only_the_composition_root_wires_adapters_and_test_support_stays_out_of_production() {
    let deps = normal_dependencies();
    let root = &deps["scaleway-client"];
    for adapter in ADAPTERS {
        assert!(
            root.contains(&adapter.to_owned()),
            "root does not wire {adapter}"
        );
    }
    for (package, list) in &deps {
        if package != "scwc-test-support" {
            assert!(
                !list.contains(&"scwc-test-support".to_owned()),
                "{package} ships test support"
            );
        }
        assert!(
            !list.contains(&"scaleway-client".to_owned()),
            "{package} depends on the binary"
        );
    }
}
