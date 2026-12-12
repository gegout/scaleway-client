//! Catalog tests (design v2, sections 3 and 4): registration, references,
//! search, removal protection, export and import. All fakes (QA-03).
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use scwc_adapters_local::LocalManifestIo;
use scwc_application::catalog::*;
use scwc_application::error::ErrorKind;
use scwc_application::ports::*;
use scwc_domain::*;
use scwc_test_support::*;
use std::path::{Path, PathBuf};
use std::sync::Arc;

fn catalog(h: &Harness) -> Catalog {
    Catalog::new(h.ports.clone(), Arc::new(LocalManifestIo))
}

fn examples() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../catalog")
}

fn r(text: &str) -> CatalogRef {
    CatalogRef::parse(text).unwrap()
}

const HARDWARE: &str = r#"
schema = "scaleway-client/v1"
kind = "hardware"
name = "gpu-l4"
version = "1.0.0"
description = "One L4"
tags = ["gpu", "inference"]
[requirements]
min_gpus = 1
gpu_model = "L4"
[[candidates]]
type = "L4-1-24G"
[[candidates]]
type = "L40S-1-48G"
[max_hourly_price]
amount = "1.50"
currency = "EUR"
"#;

const APPLICATION: &str = r#"
schema = "scaleway-client/v1"
kind = "application"
name = "nemotron"
version = "1.0.0"
description = "Chat model"
tags = ["inference"]
[[install.steps]]
name = "configure"
run = "set -e\necho configured > /opt/marker"
sudo = true
[[endpoints]]
name = "api"
scheme = "http"
port = 8080
protocol = "openai"
"#;

const SERVICE: &str = r#"
schema = "scaleway-client/v1"
kind = "service"
name = "nemotron-chat"
version = "1.0.0"
description = "Chat on one L4"
tags = ["gpu", "chat"]
hardware = "gpu-l4"
application = "nemotron"
[base]
image = "ubuntu_noble"
[ssh]
user = "root"
key_ref = "/home/me/.ssh/id_ed25519"
[policy]
lease_secs = 14400
suspend_mode = "stop"
reuse = true
[chat]
model = "nemotron-3-nano"
api_key_ref = "file:nemotron_api_key"
allow_plain_http = true
"#;

async fn reg(c: &Catalog, text: &str) -> Registered {
    c.register_text(text, ManifestFormat::Toml, None, "cli")
        .await
        .unwrap()
}

async fn reg_err(c: &Catalog, text: &str) -> scwc_application::AppError {
    c.register_text(text, ManifestFormat::Toml, None, "cli")
        .await
        .unwrap_err()
}

async fn register_trio(c: &Catalog) {
    reg(c, HARDWARE).await;
    reg(c, APPLICATION).await;
    reg(c, SERVICE).await;
}

async fn put_instance(h: &Harness, state: ServiceState) -> ServiceInstance {
    let mut instance = ServiceInstance::new(
        "nemotron-chat",
        Version::parse("1.0.0").unwrap(),
        Some("claude".into()),
        h.profile.name.clone(),
        h.profile.project.clone(),
        h.profile.zone.clone(),
        SuspendMode::Stop,
        h.clock.now(),
    );
    instance.state = state;
    save_instance(h, &instance).await;
    instance
}

async fn save_instance(h: &Harness, instance: &ServiceInstance) {
    h.ports
        .catalog
        .put_document(
            SERVICE_INSTANCE_KIND,
            &instance.id.to_string(),
            &serde_json::to_string(instance).unwrap(),
            h.clock.now(),
        )
        .await
        .unwrap();
}

#[tokio::test]
async fn cat_v2_every_example_manifest_parses_validates_and_registers() {
    let h = Harness::new();
    let c = catalog(&h);
    let dir = examples();
    let mut files: Vec<PathBuf> = std::fs::read_dir(&dir)
        .unwrap()
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "toml"))
        .collect();
    files.sort();
    assert_eq!(files.len(), 21, "{files:?}");

    // Every file parses and passes the pure validation on its own.
    for file in &files {
        let manifest = c
            .load(file)
            .await
            .unwrap_or_else(|e| panic!("{}: {e}", file.display()));
        manifest.validate().unwrap();
        let prefix = format!("{}-", manifest.kind());
        let name = file.file_name().unwrap().to_string_lossy().into_owned();
        assert!(
            name.starts_with(&prefix),
            "{name} holds a {}",
            manifest.kind()
        );
    }

    // The directory imports in dependency order, whatever the file order.
    let registered = c.import(&dir, "cli").await.unwrap();
    assert_eq!(registered.len(), 21);
    assert!(
        registered
            .iter()
            .all(|r| r.outcome == RegisterOutcome::Created)
    );
    let count = |kind| registered.iter().filter(|r| r.kind == kind).count();
    assert_eq!(count(EntityKind::Hardware), 3);
    assert_eq!(count(EntityKind::Application), 9);
    assert_eq!(count(EntityKind::Service), 8);
    assert_eq!(count(EntityKind::Budget), 1);

    // With the catalog filled, every file validates, references included.
    for file in &files {
        let report = c.validate_file(file).await.unwrap();
        assert_eq!(report.would, RegisterOutcome::Unchanged, "{}", report.key);
    }

    // The examples say what the task asked for.
    let small = c.hardware(&r("cpu-small")).await.unwrap();
    assert_eq!(small.candidates[0].commercial_type.as_str(), "PLAY2-PICO");
    let l4 = c.hardware(&r("gpu-l4")).await.unwrap();
    let types: Vec<&str> = l4
        .candidates
        .iter()
        .map(|c| c.commercial_type.as_str())
        .collect();
    assert_eq!(types, ["L4-1-24G", "L40S-1-48G"]);
    let nginx = c.application(&r("nginx-container")).await.unwrap();
    assert_eq!(
        nginx.install.containers[0].image,
        "docker.io/library/nginx:1.27"
    );
    assert_eq!(nginx.health[0].kind, HealthKind::Http);
    let gemma = c.application(&r("inference-gemma")).await.unwrap();
    let recipe = gemma.install.recipe.unwrap();
    assert_eq!(
        (recipe.name.as_str(), recipe.version.as_str()),
        ("inference-snap", "1")
    );
    let anbox = c.application(&r("anbox")).await.unwrap();
    assert_eq!(anbox.install.recipe.unwrap().name, "anbox-cloud-appliance");
    assert!(anbox.secret_env["ubuntu_pro_token"].starts_with("keyring:"));
    let web = c.service(&r("web-demo")).await.unwrap();
    assert_eq!(web.hardware.unwrap().name, "cpu-small");
    assert_eq!(web.application.unwrap().name, "nginx-container");
    let gemma = c.service(&r("inference-gemma")).await.unwrap();
    assert_eq!(gemma.policy.suspend_mode, SuspendMode::Release);
    assert_eq!(
        c.service(&r("anbox-appliance"))
            .await
            .unwrap()
            .candidates
            .len(),
        2
    );

    // `script =` was read at registration: the stored step is inline.
    let hello = c.application(&r("hello-script")).await.unwrap();
    assert!(!hello.has_unresolved_files());
    assert_eq!(hello.install.steps[0].script, None);
    assert!(
        hello.install.steps[0]
            .run
            .as_ref()
            .unwrap()
            .contains("/opt/hello")
    );

    // The budget is a policy keyed by its scope.
    let stored = h
        .ports
        .catalog
        .get_document("budget.policy", "project")
        .await
        .unwrap()
        .unwrap();
    let policy: BudgetPolicy = serde_json::from_str(&stored).unwrap();
    assert_eq!(policy.name, "project-default");
    assert_eq!(policy.limits.len(), 2);
    assert_eq!(policy.max_instances(), Some(2));
}

#[tokio::test]
async fn cat_v2_the_recipes_of_the_examples_use_real_parameter_names() {
    // Parameter names the recipes accept (crates/installers, KEYS).
    let inference = [
        "snap",
        "channel",
        "revision",
        "gpu",
        "min_free_disk_gb",
        "http_port",
        "http_host",
        "engine",
        "model",
        "auth_proxy",
    ];
    let anbox = ["gpu", "require_kvm", "node_prepared"];
    let h = Harness::new();
    let c = catalog(&h);
    for (file, allowed) in [
        ("application-inference-gemma.toml", &inference[..]),
        ("application-anbox.toml", &anbox[..]),
    ] {
        let Manifest::Application(app) = c.load(&examples().join(file)).await.unwrap() else {
            panic!("application expected")
        };
        let recipe = app.install.recipe.unwrap();
        for key in recipe.params.keys() {
            assert!(allowed.contains(&key.as_str()), "{file}: {key}");
        }
    }
}

#[tokio::test]
async fn cat_v2_a_stored_name_and_version_is_immutable() {
    let h = Harness::new();
    let c = catalog(&h);
    let first = reg(&c, HARDWARE).await;
    assert_eq!(first.outcome, RegisterOutcome::Created);
    assert_eq!(first.key, "gpu-l4@1.0.0");
    assert_eq!(first.kind, EntityKind::Hardware);

    // Identical content is a no-op, whatever the formatting.
    let again = reg(&c, &format!("# a comment\n{HARDWARE}")).await;
    assert_eq!(again.outcome, RegisterOutcome::Unchanged);
    assert_eq!(
        h.ports
            .catalog
            .list_audit(10, Some("catalog."))
            .await
            .unwrap()
            .len(),
        1
    );

    // Different content under the same version is a conflict.
    let changed = HARDWARE.replace("One L4", "Two L4");
    let err = reg_err(&c, &changed).await;
    assert_eq!(err.kind, ErrorKind::Usage);
    assert!(err.message.contains("immutable"), "{}", err.message);
    assert_eq!(
        c.hardware(&r("gpu-l4@1.0.0")).await.unwrap().description,
        "One L4"
    );

    // A new version is a new entry. Unversioned references mean the
    // highest version, compared numerically.
    for version in ["1.9.0", "1.10.0"] {
        let text = changed.replace("1.0.0", version);
        assert_eq!(reg(&c, &text).await.outcome, RegisterOutcome::Created);
    }
    assert_eq!(
        c.resolve(EntityKind::Hardware, &r("gpu-l4")).await.unwrap(),
        r("gpu-l4@1.10.0")
    );
    assert_eq!(
        c.hardware(&r("gpu-l4")).await.unwrap().description,
        "Two L4"
    );
    assert_eq!(
        c.hardware(&r("gpu-l4@1.0.0")).await.unwrap().description,
        "One L4"
    );
    let CatalogItem::Hardware(got) = c.get(EntityKind::Hardware, "gpu-l4@1.9.0").await.unwrap()
    else {
        panic!("hardware expected")
    };
    assert_eq!(got.version.to_string(), "1.9.0");
    let err = c
        .get(EntityKind::Hardware, "gpu-l4@2.0.0")
        .await
        .unwrap_err();
    assert!(
        err.message.contains("not in the catalog"),
        "{}",
        err.message
    );
    assert!(c.get(EntityKind::Hardware, "nothing").await.is_err());
    assert_eq!(c.list(Some(EntityKind::Hardware)).await.unwrap().len(), 3);
}

#[tokio::test]
async fn cat_v2_validate_writes_nothing_and_reports_what_register_would_do() {
    let h = Harness::new();
    let c = catalog(&h);
    let manifest = c.parse(HARDWARE, ManifestFormat::Toml, "test").unwrap();
    let report = c.validate(&manifest).await.unwrap();
    assert_eq!(report.would, RegisterOutcome::Created);
    assert_eq!(report.key, "gpu-l4@1.0.0");
    assert!(c.list(None).await.unwrap().is_empty());
    assert!(
        h.ports
            .catalog
            .list_audit(10, None)
            .await
            .unwrap()
            .is_empty()
    );

    c.register(&manifest, "cli").await.unwrap();
    assert_eq!(
        c.validate(&manifest).await.unwrap().would,
        RegisterOutcome::Unchanged
    );
    let changed = c
        .parse(
            &HARDWARE.replace("One L4", "x"),
            ManifestFormat::Toml,
            "test",
        )
        .unwrap();
    assert!(
        c.validate(&changed)
            .await
            .unwrap_err()
            .message
            .contains("immutable")
    );
}

#[tokio::test]
async fn cat_v2_manifests_are_parsed_strictly() {
    let h = Harness::new();
    let c = catalog(&h);
    let parse = |text: &str| c.parse(text, ManifestFormat::Toml, "m.toml").unwrap_err();
    let e = parse(&HARDWARE.replace("kind = \"hardware\"", ""));
    assert!(
        e.message.contains("m.toml: kind is missing"),
        "{}",
        e.message
    );
    let e = parse(&HARDWARE.replace("kind = \"hardware\"", "kind = \"server\""));
    assert!(e.message.contains("unknown manifest kind"), "{}", e.message);
    let e = parse(&HARDWARE.replace("kind = \"hardware\"", "kind = \"artifact\""));
    assert!(e.message.contains("unknown manifest kind"), "{}", e.message);
    let e = parse(&HARDWARE.replace("description", "descriptoin"));
    assert!(e.message.contains("unknown field"), "{}", e.message);
    let e = parse(&HARDWARE.replace("scaleway-client/v1", "scaleway-client/v9"));
    assert!(
        e.message.contains("unsupported manifest schema"),
        "{}",
        e.message
    );
    let e = parse(&HARDWARE.replace("gpu-l4", "GPU_L4"));
    assert!(e.message.contains("invalid name"), "{}", e.message);
    let e = parse("name = ");
    assert_eq!(e.kind, ErrorKind::Usage);
    // JSON is accepted where it is asked for.
    let json = serde_json::json!({
        "schema": "scaleway-client/v1", "kind": "hardware", "name": "cpu", "version": "1",
        "candidates": [{"type": "PLAY2-PICO"}]
    });
    let m = c
        .parse(&json.to_string(), ManifestFormat::Json, "m.json")
        .unwrap();
    assert_eq!(m.key(), "cpu@1");
    assert!(c.parse("{", ManifestFormat::Json, "m.json").is_err());
}

#[tokio::test]
async fn inv_5_a_secret_value_in_a_manifest_is_refused_and_not_echoed() {
    let h = Harness::new();
    let c = catalog(&h);
    let text = format!("{APPLICATION}\n[secret_env]\nAPI_TOKEN = \"tok-PLAIN-SECRET-123\"\n");
    let err = reg_err(&c, &text).await;
    assert!(err.message.contains("never a value"), "{}", err.message);
    assert!(!err.message.contains("tok-PLAIN-SECRET-123"));
    assert!(c.list(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn cat_v2_service_references_must_resolve() {
    let h = Harness::new();
    let c = catalog(&h);
    // Hardware is missing.
    let err = reg_err(&c, SERVICE).await;
    assert!(
        err.message
            .contains("service nemotron-chat: hardware gpu-l4 is not in the catalog"),
        "{}",
        err.message
    );
    reg(&c, HARDWARE).await;
    // The application is missing.
    let err = reg_err(&c, SERVICE).await;
    assert!(
        err.message
            .contains("application nemotron is not in the catalog"),
        "{}",
        err.message
    );
    let manifest = c.parse(SERVICE, ManifestFormat::Toml, "s").unwrap();
    assert!(c.validate(&manifest).await.is_err());
    reg(&c, APPLICATION).await;
    assert_eq!(
        c.validate(&manifest).await.unwrap().would,
        RegisterOutcome::Created
    );
    assert_eq!(reg(&c, SERVICE).await.outcome, RegisterOutcome::Created);

    // A pinned version that does not exist.
    let pinned = SERVICE
        .replace("nemotron-chat", "pinned")
        .replace("hardware = \"gpu-l4\"", "hardware = \"gpu-l4@9.0.0\"");
    let err = reg_err(&c, &pinned).await;
    assert!(
        err.message.contains("gpu-l4@9.0.0 is not in the catalog"),
        "{}",
        err.message
    );

    // An artifact base must be a known, available artifact.
    let from_artifact = SERVICE
        .replace("nemotron-chat", "from-artifact")
        .replace("image = \"ubuntu_noble\"", "artifact = \"snap-golden\"");
    let err = reg_err(&c, &from_artifact).await;
    assert!(
        err.message
            .contains("artifact snap-golden is not in the catalog"),
        "{}",
        err.message
    );
    let mut artifact = Artifact::imported(
        "snap-golden".into(),
        ArtifactKind::Snapshot,
        h.profile.project.clone(),
        h.profile.zone.clone(),
    );
    artifact.state = ArtifactState::Deleted;
    h.ports.catalog.put_artifact(&artifact).await.unwrap();
    let err = reg_err(&c, &from_artifact).await;
    assert!(
        err.message.contains("is deleted, not available"),
        "{}",
        err.message
    );
    artifact.state = ArtifactState::Available;
    h.ports.catalog.put_artifact(&artifact).await.unwrap();
    reg(&c, &from_artifact).await;

    // Chat needs an openai endpoint, and plain HTTP needs acceptance.
    let no_accept = SERVICE
        .replace("nemotron-chat", "strict")
        .replace("allow_plain_http = true", "allow_plain_http = false");
    let err = reg_err(&c, &no_accept).await;
    assert!(err.message.contains("plain HTTP"), "{}", err.message);
    let plain_app = APPLICATION
        .replace("name = \"nemotron\"", "name = \"plain\"")
        .replace("protocol = \"openai\"", "protocol = \"http\"");
    reg(&c, &plain_app).await;
    let no_chat_endpoint = SERVICE
        .replace("nemotron-chat", "no-endpoint")
        .replace("application = \"nemotron\"", "application = \"plain\"");
    let err = reg_err(&c, &no_chat_endpoint).await;
    assert!(
        err.message.contains("chat needs an openai endpoint"),
        "{}",
        err.message
    );
}

#[tokio::test]
async fn inv_7_a_zonal_base_refuses_hardware_that_lists_zones() {
    let h = Harness::new();
    let c = catalog(&h);
    let zoned = HARDWARE.replace(
        "type = \"L4-1-24G\"",
        "type = \"L4-1-24G\"\nzone = \"fr-par-1\"",
    );
    reg(&c, &zoned).await;
    reg(&c, APPLICATION).await;
    // An image label may fall back across the listed zones.
    reg(&c, SERVICE).await;
    // A snapshot is zonal and is never substituted.
    let from_snapshot = SERVICE
        .replace("nemotron-chat", "from-snapshot")
        .replace("image = \"ubuntu_noble\"", "snapshot = \"snap-1\"");
    let err = reg_err(&c, &from_snapshot).await;
    assert!(
        err.message
            .contains("only when the service boots from an image"),
        "{}",
        err.message
    );
}

#[tokio::test]
async fn cat_v2_local_files_are_embedded_at_registration() {
    let h = Harness::new();
    let c = catalog(&h);
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(
        dir.path().join("configure.sh"),
        "#!/bin/sh\necho from-file\n",
    )
    .unwrap();
    std::fs::create_dir(dir.path().join("conf")).unwrap();
    std::fs::write(dir.path().join("conf/app.conf"), "listen 8080;\n").unwrap();
    let text = r#"
schema = "scaleway-client/v1"
kind = "application"
name = "filed"
version = "1.0.0"
[[install.files]]
source = "./conf/app.conf"
dest = "/etc/app/app.conf"
mode = "0600"
[[install.steps]]
name = "configure"
script = "configure.sh"
"#;
    let manifest_path = dir.path().join("filed.toml");
    std::fs::write(&manifest_path, text).unwrap();

    // Without a directory, file references are refused.
    let err = reg_err(&c, text).await;
    assert!(
        err.message.contains("refers to local files"),
        "{}",
        err.message
    );
    // A parsed manifest that was not resolved cannot be stored either.
    let unresolved = c.parse(text, ManifestFormat::Toml, "t").unwrap();
    assert!(c.register(&unresolved, "cli").await.is_err());

    let registered = c.register_file(&manifest_path, "cli").await.unwrap();
    assert_eq!(registered.outcome, RegisterOutcome::Created);
    // Registering the same file again changes nothing.
    assert_eq!(
        c.register_file(&manifest_path, "cli")
            .await
            .unwrap()
            .outcome,
        RegisterOutcome::Unchanged
    );

    // The stored application does not need the directory any more.
    drop(dir);
    let app = c.application(&r("filed")).await.unwrap();
    assert!(!app.has_unresolved_files());
    assert_eq!(app.install.steps[0].script, None);
    assert_eq!(
        app.install.steps[0].run.as_deref(),
        Some("#!/bin/sh\necho from-file\n")
    );
    assert_eq!(
        app.install.files[0].content.as_deref(),
        Some("listen 8080;\n")
    );
    let source = app.install.files[0].source.as_ref().unwrap();
    assert!(Path::new(source).is_absolute(), "{source}");
    assert!(source.ends_with("conf/app.conf"), "{source}");
}

#[tokio::test]
async fn cat_v2_file_references_are_bounded_and_stay_inside_the_manifest_directory() {
    let h = Harness::new();
    let c = catalog(&h);
    let dir = tempfile::tempdir().unwrap();
    let inner = dir.path().join("inner");
    std::fs::create_dir(&inner).unwrap();
    std::fs::write(dir.path().join("outside.sh"), "echo outside\n").unwrap();
    std::fs::write(inner.join("big.sh"), vec![b'x'; MAX_MANIFEST_BYTES + 1]).unwrap();
    std::fs::write(inner.join("binary.sh"), [0xff, 0xfe, 0x00, 0x80]).unwrap();
    let app = |script: &str| {
        format!(
            "schema = \"scaleway-client/v1\"\nkind = \"application\"\nname = \"a\"\nversion = \"1\"\n[[install.steps]]\nname = \"s\"\nscript = \"{script}\"\n"
        )
    };
    let try_register = |script: &'static str| {
        let (c, inner, text) = (c.clone(), inner.clone(), app(script));
        async move {
            c.register_text(&text, ManifestFormat::Toml, Some(&inner), "cli")
                .await
                .unwrap_err()
                .message
        }
    };
    let e = try_register("../outside.sh").await;
    assert!(e.contains("inside the manifest directory"), "{e}");
    let e = try_register("/etc/passwd").await;
    assert!(e.contains("inside the manifest directory"), "{e}");
    let e = try_register("big.sh").await;
    assert!(e.contains("larger than"), "{e}");
    let e = try_register("binary.sh").await;
    assert!(e.contains("not UTF-8"), "{e}");
    let e = try_register("missing.sh").await;
    assert!(e.contains("cannot read"), "{e}");
    assert!(c.list(None).await.unwrap().is_empty());

    // A manifest file larger than the bound is refused before parsing.
    let big = dir.path().join("big.toml");
    std::fs::write(&big, vec![b'#'; MAX_MANIFEST_BYTES + 1]).unwrap();
    assert!(
        c.load(&big)
            .await
            .unwrap_err()
            .message
            .contains("larger than")
    );
}

#[tokio::test]
async fn cat_v2_search_matches_names_descriptions_tags_and_hardware() {
    let h = Harness::new();
    let c = catalog(&h);
    register_trio(&c).await;
    reg(&c, &HARDWARE.replace("1.0.0", "1.1.0")).await;
    reg(
        &c,
        "schema = \"scaleway-client/v1\"\nkind = \"hardware\"\nname = \"cpu-small\"\nversion = \"1.0.0\"\ndescription = \"Tiny\"\ntags = [\"cpu\"]\n[[candidates]]\ntype = \"PLAY2-PICO\"\n",
    )
    .await;
    let mut artifact = Artifact::imported(
        NEMOTRON_SNAPSHOT.into(),
        ArtifactKind::Snapshot,
        h.profile.project.clone(),
        h.profile.zone.clone(),
    );
    artifact.application = Some("nemotron-golden".into());
    h.ports.catalog.put_artifact(&artifact).await.unwrap();

    let names = |found: Vec<CatalogSummary>| -> Vec<String> {
        found
            .into_iter()
            .map(|s| format!("{}/{}", s.kind, s.name))
            .collect()
    };
    let search = |q: &'static str, kind: Option<EntityKind>, tags: &'static [&'static str]| {
        let c = c.clone();
        async move {
            let tags: Vec<String> = tags.iter().map(|t| (*t).to_owned()).collect();
            c.search(q, kind, &tags).await.unwrap()
        }
    };

    // An empty query lists everything once, highest version only.
    let all = search("", None, &[]).await;
    assert_eq!(all.len(), 5);
    let l4 = all.iter().find(|s| s.name == "gpu-l4").unwrap();
    assert_eq!(l4.version.as_ref().unwrap().to_string(), "1.1.0");
    assert_eq!(l4.details["versions"], "1.0.0, 1.1.0");

    // Case-insensitive, on name and description.
    assert_eq!(
        names(search("NEMOTRON", Some(EntityKind::Application), &[]).await),
        ["application/nemotron"]
    );
    assert_eq!(
        names(search("tiny", None, &[]).await),
        ["hardware/cpu-small"]
    );
    // Hardware: candidate types and GPU model.
    assert_eq!(
        names(search("play2-pico", None, &[]).await),
        ["hardware/cpu-small"]
    );
    assert_eq!(
        names(search("l40s-1-48g", Some(EntityKind::Hardware), &[]).await),
        ["hardware/gpu-l4"]
    );
    assert_eq!(
        names(search("L4", Some(EntityKind::Hardware), &[]).await),
        ["hardware/gpu-l4"]
    );
    // Every word must match.
    assert_eq!(
        names(search("chat l4", None, &[]).await),
        ["service/nemotron-chat"]
    );
    assert!(search("chat play2", None, &[]).await.is_empty());
    // Tags.
    assert_eq!(
        names(search("", None, &["GPU"]).await),
        ["hardware/gpu-l4", "service/nemotron-chat"]
    );
    assert_eq!(
        names(search("", None, &["gpu", "chat"]).await),
        ["service/nemotron-chat"]
    );
    assert!(search("", None, &["nope"]).await.is_empty());
    // The kind filter.
    assert_eq!(
        names(search("", Some(EntityKind::Service), &[]).await),
        ["service/nemotron-chat"]
    );

    // Artifacts are the fourth entity type, with their provenance.
    let found = search("golden", None, &[]).await;
    assert_eq!(found.len(), 1);
    assert_eq!(found[0].kind, EntityKind::Artifact);
    assert_eq!(found[0].name, NEMOTRON_SNAPSHOT);
    assert_eq!(found[0].version, None);
    assert!(found[0].details["provenance"].contains("imported"));
    assert_eq!(found[0].details["protected"], "true");
    assert!(found[0].tags.contains(&"protected".to_owned()));
    assert_eq!(
        names(search("", Some(EntityKind::Artifact), &["snapshot"]).await).len(),
        1
    );
    let CatalogItem::Artifact(got) = c
        .get(EntityKind::Artifact, NEMOTRON_SNAPSHOT)
        .await
        .unwrap()
    else {
        panic!("artifact expected")
    };
    assert!(got.protected);
    // A deleted artifact is listed but not offered by search.
    artifact.state = ArtifactState::Deleted;
    h.ports.catalog.put_artifact(&artifact).await.unwrap();
    assert!(search("golden", None, &[]).await.is_empty());
    assert_eq!(c.list(Some(EntityKind::Artifact)).await.unwrap().len(), 1);
}

#[tokio::test]
async fn cat_v2_removal_is_refused_while_something_refers_to_the_entry() {
    let h = Harness::new();
    let c = catalog(&h);
    register_trio(&c).await;

    // The service refers to the hardware and to the application.
    let err = c
        .remove(EntityKind::Hardware, "gpu-l4", "cli")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert_eq!(err.kind.exit_code(), 6);
    assert!(
        err.message.contains("service nemotron-chat@1.0.0"),
        "{}",
        err.message
    );
    let err = c
        .remove(EntityKind::Application, "nemotron@1.0.0", "cli")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);

    // With a second version, the unversioned reference is still satisfied:
    // one of the two may go, the last one may not.
    reg(&c, &HARDWARE.replace("1.0.0", "2.0.0")).await;
    let removed = c
        .remove(EntityKind::Hardware, "gpu-l4@1.0.0", "cli")
        .await
        .unwrap();
    assert_eq!(removed.key, "gpu-l4@1.0.0");
    assert!(
        c.remove(EntityKind::Hardware, "gpu-l4", "cli")
            .await
            .is_err()
    );

    // A live instance protects its service; a destroyed one does not.
    let mut instance = put_instance(&h, ServiceState::Suspended).await;
    let err = c
        .remove(EntityKind::Service, "nemotron-chat", "claude")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::PolicyRefused);
    assert!(
        err.message.contains(&instance.id.to_string()),
        "{}",
        err.message
    );
    assert!(err.message.contains("suspended"), "{}", err.message);
    instance.state = ServiceState::Failed;
    save_instance(&h, &instance).await;
    assert!(
        c.remove(EntityKind::Service, "nemotron-chat", "claude")
            .await
            .is_err()
    );
    instance.state = ServiceState::Destroyed;
    save_instance(&h, &instance).await;
    let removed = c
        .remove(EntityKind::Service, "nemotron-chat", "claude")
        .await
        .unwrap();
    assert_eq!(
        removed,
        Removed {
            kind: EntityKind::Service,
            key: "nemotron-chat@1.0.0".into()
        }
    );

    // Nothing refers to the hardware or the application any more.
    c.remove(EntityKind::Hardware, "gpu-l4", "cli")
        .await
        .unwrap();
    c.remove(EntityKind::Application, "nemotron", "cli")
        .await
        .unwrap();
    assert!(c.list(None).await.unwrap().is_empty());
    let err = c
        .remove(EntityKind::Application, "nemotron", "cli")
        .await
        .unwrap_err();
    assert_eq!(err.kind, ErrorKind::Usage);

    // Removals are audited with their actor.
    let audit = h
        .ports
        .catalog
        .list_audit(100, Some("catalog.remove"))
        .await
        .unwrap();
    assert_eq!(audit.len(), 4);
    assert!(
        audit
            .iter()
            .any(|a| a.actor == "claude" && a.subject == "service/nemotron-chat@1.0.0")
    );
    assert!(audit.iter().all(|a| a.decision == "done"));
}

#[tokio::test]
async fn inv_3_the_catalog_never_removes_an_artifact() {
    let h = Harness::new();
    let c = catalog(&h);
    let artifact = Artifact::imported(
        NEMOTRON_SNAPSHOT.into(),
        ArtifactKind::Snapshot,
        h.profile.project.clone(),
        h.profile.zone.clone(),
    );
    h.ports.catalog.put_artifact(&artifact).await.unwrap();
    let err = c
        .remove(EntityKind::Artifact, NEMOTRON_SNAPSHOT, "cli")
        .await
        .unwrap_err();
    assert!(
        err.message.contains("artifact delete flow"),
        "{}",
        err.message
    );
    assert!(
        h.ports
            .catalog
            .get_artifact(NEMOTRON_SNAPSHOT)
            .await
            .unwrap()
            .is_some()
    );
    assert!(h.cloud.mutations().is_empty());
}

const BUDGET: &str = r#"
kind = "budget"
name = "project-default"
scope = "project"
[[limits]]
window = "day"
amount = "5.00"
currency = "EUR"
max_instances = 2
max_gpus = 1
allowed_hardware = []
[max_hourly_price]
amount = "1.50"
currency = "EUR"
[thresholds]
warn = 0.7
throttle = 0.9
hard_stop = 1.0
[actions]
throttle = ["notify", "reject_new", "cheaper_hardware", "reduce_concurrency", "suspend_idle"]
hard_stop = ["notify", "reject_new", "suspend_idle", "stop_running"]
reserve_hours = 1
"#;

#[tokio::test]
async fn cat_v2_budget_manifests_are_stored_as_policies_keyed_by_scope() {
    let h = Harness::new();
    let c = catalog(&h);
    // The example of design section 7, as written.
    let first = reg(&c, BUDGET).await;
    assert_eq!(first.kind, EntityKind::Budget);
    assert_eq!(first.key, "project");
    assert_eq!(first.outcome, RegisterOutcome::Created);
    assert_eq!(reg(&c, BUDGET).await.outcome, RegisterOutcome::Unchanged);
    // A policy is configuration: new content replaces the old.
    let raised = BUDGET.replace("5.00", "8.00");
    assert_eq!(reg(&c, &raised).await.outcome, RegisterOutcome::Updated);
    let docs = h
        .ports
        .catalog
        .list_documents("budget.policy")
        .await
        .unwrap();
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].0, "project");
    let CatalogItem::Budget(policy) = c.get(EntityKind::Budget, "project-default").await.unwrap()
    else {
        panic!("budget expected")
    };
    assert_eq!(policy.limits[0].amount.to_string(), "8.00");
    assert_eq!(policy.reserve_hours().to_string(), "1");
    // One name cannot name two scopes.
    let other_scope = BUDGET.replace("scope = \"project\"", "scope = \"account\"");
    let err = reg_err(&c, &other_scope).await;
    assert!(err.message.contains("already used"), "{}", err.message);
    // Budgets show up in the catalog listing and can be removed by name.
    assert_eq!(
        c.list(Some(EntityKind::Budget)).await.unwrap()[0].details["scope"],
        "project"
    );
    c.remove(EntityKind::Budget, "project-default", "cli")
        .await
        .unwrap();
    assert!(
        h.ports
            .catalog
            .list_documents("budget.policy")
            .await
            .unwrap()
            .is_empty()
    );
}

#[tokio::test]
async fn cat_v2_export_and_import_round_trip_without_overwriting() {
    let h = Harness::new();
    let c = catalog(&h);
    c.import(&examples(), "cli").await.unwrap();
    reg(&c, &HARDWARE.replace("1.0.0", "2.0.0")).await;
    let dir = tempfile::tempdir().unwrap();
    let out = dir.path().join("export");

    let written = c.export(&out).await.unwrap();
    assert_eq!(written.len(), 22);
    assert!(out.join("hardware-gpu-l4-1.0.0.toml").exists());
    assert!(out.join("hardware-gpu-l4-2.0.0.toml").exists());
    assert!(out.join("service-web-demo-1.0.0.toml").exists());
    assert!(out.join("budget-project-default.toml").exists());
    let hello = std::fs::read_to_string(out.join("application-hello-script-1.0.0.toml")).unwrap();
    assert!(hello.contains("kind = \"application\""), "{hello}");
    assert!(hello.contains("/opt/hello"), "{hello}");
    assert!(!hello.contains("script ="), "{hello}");

    // A second export into the same directory writes nothing.
    let before = std::fs::read(out.join("hardware-gpu-l4-1.0.0.toml")).unwrap();
    std::fs::remove_file(out.join("budget-project-default.toml")).unwrap();
    let err = c.export(&out).await.unwrap_err();
    assert!(err.message.contains("never overwrites"), "{}", err.message);
    assert!(!out.join("budget-project-default.toml").exists());
    assert_eq!(
        std::fs::read(out.join("hardware-gpu-l4-1.0.0.toml")).unwrap(),
        before
    );
    std::fs::remove_dir_all(&out).unwrap();
    c.export(&out).await.unwrap();

    // Importing the export into the same catalog changes nothing.
    let same = c.import(&out, "cli").await.unwrap();
    assert_eq!(same.len(), 22);
    assert!(same.iter().all(|r| r.outcome == RegisterOutcome::Unchanged));

    // Importing it into an empty catalog reproduces every entity.
    let h2 = Harness::new();
    let c2 = catalog(&h2);
    let imported = c2.import(&out, "cli").await.unwrap();
    assert!(
        imported
            .iter()
            .all(|r| r.outcome == RegisterOutcome::Created)
    );
    for kind in [
        EntityKind::Hardware,
        EntityKind::Application,
        EntityKind::Service,
    ] {
        let doc = kind.document_kind().unwrap();
        let a = h.ports.catalog.list_documents(doc).await.unwrap();
        let b = h2.ports.catalog.list_documents(doc).await.unwrap();
        assert_eq!(a, b, "{kind}");
        assert!(!a.is_empty());
    }
    assert_eq!(
        h.ports
            .catalog
            .list_documents("budget.policy")
            .await
            .unwrap(),
        h2.ports
            .catalog
            .list_documents("budget.policy")
            .await
            .unwrap()
    );
    assert_eq!(c2.list(None).await.unwrap(), c.list(None).await.unwrap());

    // One file, and JSON, import too.
    let h3 = Harness::new();
    let c3 = catalog(&h3);
    let one = c3
        .import(&out.join("hardware-cpu-small-1.0.0.toml"), "cli")
        .await
        .unwrap();
    assert_eq!(one.len(), 1);
    let json_dir = dir.path().join("json");
    std::fs::create_dir(&json_dir).unwrap();
    let manifest = c.parse(APPLICATION, ManifestFormat::Toml, "a").unwrap();
    std::fs::write(
        json_dir.join("app.json"),
        serde_json::to_string(&manifest).unwrap(),
    )
    .unwrap();
    std::fs::write(json_dir.join("README.md"), "not a manifest").unwrap();
    let from_json = c3.import(&json_dir, "cli").await.unwrap();
    assert_eq!(from_json.len(), 1);
    assert_eq!(from_json[0].key, "nemotron@1.0.0");
    // An import that cannot resolve a reference stores nothing from the
    // failing file and names it.
    let h4 = Harness::new();
    let err = catalog(&h4)
        .import(&out.join("service-web-demo-1.0.0.toml"), "cli")
        .await
        .unwrap_err();
    assert!(
        err.message.contains("service-web-demo-1.0.0.toml"),
        "{}",
        err.message
    );
    assert!(
        err.message.contains("not in the catalog"),
        "{}",
        err.message
    );
    let empty = dir.path().join("empty");
    std::fs::create_dir(&empty).unwrap();
    assert!(c.import(&empty, "cli").await.is_err());
}

#[tokio::test]
async fn cat_v2_a_recipe_unknown_to_this_build_is_a_note_not_an_error() {
    let h = Harness::new();
    let c = catalog(&h);
    let report = c
        .validate_file(&examples().join("application-anbox.toml"))
        .await
        .unwrap();
    assert!(
        report
            .notes
            .iter()
            .any(|n| n.contains("anbox-cloud-appliance@1 is not known")),
        "{:?}",
        report.notes
    );
}
