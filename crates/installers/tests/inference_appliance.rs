#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
//! The `inference-snap-appliance` recipe against the mock guest (QA-03).

mod support;

use scwc_application::ports::{InstallContext, Installer, InstallerRegistry};
use scwc_domain::{FailureClass, HealthReport, Scheme};
use scwc_installers::builtin;
use scwc_installers::inference_appliance::{
    AUTH_FILE, NAME, NGINX_CONF, SEALED_AUTH, TLS_CERT_FILE, TLS_KEY_FILE, TLS_REQUEST_FILE,
    VERSION, VERSION_TLS, VERSION_TLS_SELF_SIGNED, WEIGHTS_PROBE, checks, fact,
};
use scwc_test_support::{FakeGuest, guest_exit, guest_ok};
use secrecy::ExposeSecret;
use std::sync::Arc;
use support::*;

const SNAP: &str = "qwen3-6";
const KEY: &str = "sk-live-0123456789abcdefXYZ";
const TLS_CERT: &str =
    "-----BEGIN CERTIFICATE-----\nMIIBcertificatebody\n-----END CERTIFICATE-----\n";
const TLS_KEY: &str =
    "-----BEGIN PRIVATE KEY-----\nMIIEprivatekeymaterial\n-----END PRIVATE KEY-----\n";
const TLS_KEY_BODY: &str = "MIIEprivatekeymaterial";

const OS_2404: &str =
    "PRETTY_NAME=\"Ubuntu 24.04.1 LTS\"\nNAME=\"Ubuntu\"\nVERSION_ID=\"24.04\"\nID=ubuntu\n";
const SNAP_ROW: &str = "Name     Version  Rev  Tracking       Publisher   Notes\nqwen3-6  2.0.0    17   latest/stable  canonical✓  -\n";
const HELP: &str = "Usage:\n  qwen3-6 [command]\n\nAvailable Commands:\n  chat          Chat with the model\n  get           Print configuration\n  list-engines  List engines\n  set           Set configuration\n  show-machine  Show machine\n  status        Show status\n  use-engine    Select an engine\n  use-model     Select a model\n\nFlags:\n  -h, --help   help\n";
const HELP_NO_MODEL: &str = "Usage:\n  qwen3-6 [command]\n\nAvailable Commands:\n  get           Print configuration\n  status        Show status\n  use-engine    Select an engine\n";
const SUB_HELP: &str = "Usage:\n  qwen3-6 use-engine [<engine>|--auto] [flags]\n\nFlags:\n      --assume-yes   Do not prompt\n      --auto         Select automatically\n";
const SUB_HELP_PROMPTS: &str = "Usage:\n  qwen3-6 use-engine [<engine>|--auto] [flags]\n\nFlags:\n      --auto   Select automatically\n";
const GET_TABLE: &str = "Key              Value\nhttp.base-path   v1\nhttp.host        127.0.0.1\nhttp.port        8330\nwebui.http.port  8331\n";
const GET_TABLE_NO_WEBUI: &str =
    "Key             Value\nhttp.base-path  v1\nhttp.host       127.0.0.1\nhttp.port       8330\n";
const ENGINES: &str =
    "ENGINE      VENDOR  COMPAT\ncpu-avx2    intel   yes\nnvidia-gpu  nvidia  yes\n";
const STATUS_GPU: &str = "engine: nvidia-gpu\nservices:\n    server: active\nentrypoints:\n    openai:\n        url: http://127.0.0.1:8330/v1\nmodel:\n    name: qwen3.6-35b\n";
const STATUS_CPU: &str = "engine: cpu-avx2\nservices:\n    server: active\nentrypoints:\n    openai:\n        url: http://127.0.0.1:8330/v1\nmodel:\n    name: qwen3.6-35b\n";
const MODELS: &str = r#"{"object":"list","data":[{"id":"qwen3.6-35b","object":"model"}]}"#;
const CHAT: &str = r#"{"choices":[{"index":0,"message":{"role":"assistant","content":"Hello!"}}]}"#;
const STREAM: &str = "data: {\"choices\":[{\"delta\":{\"content\":\"Hel\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"lo\"}}]}\n\ndata: [DONE]\n\n";
const SS: &str = "LISTEN 0 511  0.0.0.0:8443   0.0.0.0:*\nLISTEN 0 4096 127.0.0.1:8330 0.0.0.0:*\nLISTEN 0 4096 127.0.0.1:8331 0.0.0.0:*\nLISTEN 0 128  0.0.0.0:22     0.0.0.0:*\n";
const UFW_STATUS: &str = "Status: active\n\nTo                         Action      From\n--                         ------      ----\n22/tcp                     ALLOW       Anywhere\n8443/tcp                   ALLOW       Anywhere\n22/tcp (v6)                ALLOW       Anywhere (v6)\n8443/tcp (v6)              ALLOW       Anywhere (v6)\n";
const SERVICES: &str =
    "Service         Startup  Current  Notes\nqwen3-6.server  enabled  active   -\n";
const CHANGES: &str = "ID   Status  Spawn               Ready               Summary\n3    Done    today at 10:00 UTC  today at 10:20 UTC  Install \"qwen3-6\" snap\n";
const SNAP_FILES: &str =
    "core24_1225.snap\nqwen3-6_17.snap\nqwen3-6+model-35b_4.comp\nsnapd_25202.snap\n";
const GLCORE: &str = "/usr/lib/x86_64-linux-gnu/libnvidia-glcore.so.580.95.05";

const CURL_CODE: [&str; 5] = ["curl", "--silent", "--show-error", "--max-time", "20"];
const CURL_MODELS: [&str; 5] = ["curl", "--silent", "--show-error", "--max-time", "30"];
const CURL_CHAT: [&str; 5] = ["curl", "--silent", "--show-error", "--max-time", "300"];
const CURL_STREAM: [&str; 2] = ["curl", "--no-buffer"];

const PARAMS: [(&str, &str); 4] = [
    ("snap", SNAP),
    ("backend_port", "8330"),
    ("management_port", "8331"),
    ("public_port", "8443"),
];

fn recipe() -> Arc<dyn Installer> {
    builtin().get(NAME, VERSION).unwrap()
}

fn recipe_tls() -> Arc<dyn Installer> {
    builtin().get(NAME, VERSION_TLS).unwrap()
}

/// A guest on which the appliance is installed, configured and healthy.
fn guest() -> Arc<FakeGuest> {
    let g = Arc::new(FakeGuest::default());
    // preflight
    g.on(&["cat", "/etc/os-release"], vec![guest_ok(OS_2404)]);
    g.on(&["uname", "-m"], vec![guest_ok("x86_64\n")]);
    g.on(&["uname", "-r"], vec![guest_ok("6.8.0-60-generic\n")]);
    g.on(&["df"], vec![guest_ok("        Avail\n214748364800\n")]);
    g.on(&["snap", "version"], vec![guest_ok("snap 2.66\n")]);
    g.on(&["findmnt"], vec![guest_ok("/dev/sda1\n")]);
    g.on(&["nvidia-smi"], vec![guest_ok("NVIDIA L4, 580.95.05\n")]);
    g.on(&["curl", "--version"], vec![guest_ok("curl 8.5.0\n")]);
    g.on(&["date", "+%s"], vec![guest_ok("1797000000\n")]);
    // install
    g.on(
        &["cat", "/sys/module/nvidia/version"],
        vec![guest_ok("580.95.05\n")],
    );
    g.on(&["test", "-e"], vec![guest_ok("")]);
    g.on(&["snap", "list", SNAP], vec![guest_ok(SNAP_ROW)]);
    g.on(&["dpkg-query"], vec![guest_ok("installed")]);
    g.on(&["apt-get"], vec![guest_ok("")]);
    g.on(&["modprobe"], vec![guest_ok("")]);
    g.on(&["/usr/lib/snapd/snap-discard-ns"], vec![guest_ok("")]);
    // configure
    g.on(&[SNAP, "--help"], vec![guest_ok(HELP)]);
    g.on(&[SNAP, "use-engine", "--help"], vec![guest_ok(SUB_HELP)]);
    g.on(&[SNAP, "use-model", "--help"], vec![guest_ok(SUB_HELP)]);
    g.on(&[SNAP, "use-engine"], vec![guest_ok("")]);
    g.on(&[SNAP, "use-model"], vec![guest_ok("")]);
    g.on(&[SNAP, "get"], vec![guest_ok(GET_TABLE)]);
    g.on(&[SNAP, "get", "http.port"], vec![guest_ok("8330\n")]);
    g.on(&[SNAP, "get", "http.host"], vec![guest_ok("127.0.0.1\n")]);
    g.on(&[SNAP, "get", "webui.http.port"], vec![guest_ok("8331\n")]);
    g.on(&[SNAP, "set"], vec![guest_ok("")]);
    g.on(&[SNAP, "list-engines"], vec![guest_ok(ENGINES)]);
    g.on(&[SNAP, "show-machine"], vec![guest_ok("cpu: x86_64\n")]);
    g.on(&[SNAP, "status"], vec![guest_ok(STATUS_GPU)]);
    g.on(&["install", "-d"], vec![guest_ok("")]);
    g.on(&["rm", "-f"], vec![guest_ok("")]);
    g.on(&["nginx", "-t"], vec![guest_ok("")]);
    g.on(&["systemctl"], vec![guest_ok("")]);
    g.on(&["ufw"], vec![guest_ok("")]);
    g.on(&["snap", "start"], vec![guest_ok("")]);
    g.on(&["snap", "stop"], vec![guest_ok("")]);
    g.on(&["snap", "restart"], vec![guest_ok("")]);
    g.on(&["sleep"], vec![guest_ok("")]);
    // validate
    g.on(&["snap", "changes"], vec![guest_ok(CHANGES)]);
    g.on(&["ls", "-1"], vec![guest_ok(SNAP_FILES)]);
    g.on(
        &["systemctl", "is-active", "nginx"],
        vec![guest_ok("active\n")],
    );
    g.on(
        &["systemctl", "is-enabled", "nginx"],
        vec![guest_ok("enabled\n")],
    );
    g.on(&["ss", "-Hltn"], vec![guest_ok(SS)]);
    g.on(&["ufw", "status"], vec![guest_ok(UFW_STATUS)]);
    g.on(&CURL_CODE, vec![guest_ok("401")]);
    g.on(&CURL_MODELS, vec![guest_ok(MODELS)]);
    g.on(&CURL_CHAT, vec![guest_ok(CHAT)]);
    g.on(&CURL_STREAM, vec![guest_ok(STREAM)]);
    g.on(&["snap", "services", SNAP], vec![guest_ok(SERVICES)]);
    // capture
    g.on(&["cat", AUTH_FILE], vec![guest_ok(SEALED_AUTH)]);
    g.on(&["cloud-init"], vec![guest_ok("")]);
    g.on(&["sync"], vec![guest_ok("")]);
    g
}

fn plain(g: &Arc<FakeGuest>, extra: &[(&str, &str)]) -> InstallContext {
    let mut params = PARAMS.to_vec();
    params.extend_from_slice(extra);
    ctx(g, &params, &[("api_key", KEY)])
}

fn with_tls(g: &Arc<FakeGuest>) -> InstallContext {
    ctx(
        g,
        &PARAMS,
        &[
            ("api_key", KEY),
            ("tls_certificate", TLS_CERT),
            ("tls_private_key", TLS_KEY),
        ],
    )
}

fn names(report: &HealthReport) -> Vec<&str> {
    report.checks.iter().map(|c| c.name.as_str()).collect()
}

fn check_of<'a>(report: &'a HealthReport, name: &str) -> &'a scwc_domain::HealthCheck {
    report.checks.iter().find(|c| c.name == name).unwrap()
}

/// The only failed check of a report.
fn only_failure<'a>(report: &'a HealthReport, name: &str) -> &'a scwc_domain::HealthCheck {
    assert_eq!(names(report), checks::ALL, "every check must be present");
    let failed: Vec<&str> = report
        .checks
        .iter()
        .filter(|c| !c.ok)
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(failed, [name], "{report:?}");
    check_of(report, name)
}

fn ran_containing(g: &FakeGuest, needle: &str) -> usize {
    g.argvs()
        .iter()
        .filter(|a| a.iter().any(|x| x == needle))
        .count()
}

// ---------------------------------------------------------------------------
// Parameters and secrets
// ---------------------------------------------------------------------------

#[tokio::test]
async fn parameters_are_validated_before_any_guest_command() {
    let cases: [(&[(&str, &str)], &str); 9] = [
        (
            &[
                ("snap", SNAP),
                ("backend_port", "8330"),
                ("public_port", "8443"),
                ("auth", "x"),
            ],
            "unknown parameter key",
        ),
        (
            &[("snap", SNAP), ("public_port", "8443")],
            "backend_port is missing",
        ),
        (
            &[("snap", SNAP), ("backend_port", "8330")],
            "public_port is missing",
        ),
        (
            &[("backend_port", "8330"), ("public_port", "8443")],
            "snap is missing",
        ),
        (
            &[
                ("snap", SNAP),
                ("backend_port", "8330"),
                ("public_port", "8330"),
            ],
            "must be distinct",
        ),
        (
            &[
                ("snap", SNAP),
                ("backend_port", "8330"),
                ("public_port", "8443"),
                ("management_port", "8443"),
            ],
            "must be distinct",
        ),
        (
            &[
                ("snap", SNAP),
                ("backend_port", "0"),
                ("public_port", "8443"),
            ],
            "backend_port has a malformed value",
        ),
        (
            &[
                ("snap", SNAP),
                ("backend_port", "8330"),
                ("public_port", "8443"),
                ("firewall", "iptables"),
            ],
            "firewall has a malformed value",
        ),
        (
            &[
                ("snap", "x; reboot"),
                ("backend_port", "8330"),
                ("public_port", "8443"),
            ],
            "snap has a malformed value",
        ),
    ];
    for (params, needle) in cases {
        let g = guest();
        let c = ctx(&g, params, &[("api_key", KEY)]);
        for e in [
            recipe().preflight(&c).await.unwrap_err(),
            recipe().install(&c).await.unwrap_err(),
            recipe().configure(&c).await.unwrap_err(),
            recipe().validate(&c).await.unwrap_err(),
            recipe().prepare_capture(&c).await.unwrap_err(),
            recipe().restore_finalize(&c).await.unwrap_err(),
            recipe().discover_endpoints(&c).await.unwrap_err(),
            recipe().facts(&c).await.unwrap_err(),
        ] {
            assert_plain_failure(&e, needle);
            assert_eq!(e.class, FailureClass::Configuration);
        }
        assert!(g.argvs().is_empty(), "no guest command may run");
        assert!(g.uploads.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn a_malformed_or_missing_key_is_refused_without_echo() {
    for bad in [
        "short",
        "has a space in it 0123456789",
        "quote\"0123456789abcdef",
        "semi;0123456789abcdef",
    ] {
        let g = guest();
        let c = ctx(&g, &PARAMS, &[("api_key", bad)]);
        for e in [
            recipe().preflight(&c).await.unwrap_err(),
            recipe().configure(&c).await.unwrap_err(),
            recipe().validate(&c).await.unwrap_err(),
            recipe().restore_finalize(&c).await.unwrap_err(),
        ] {
            assert_eq!(e.class, FailureClass::Configuration);
            assert_plain_failure(&e, "reference name: api_key) is not well formed");
            assert!(!e.message.contains(bad), "the key is echoed: {}", e.message);
        }
        assert!(g.argvs().is_empty());
        assert!(g.uploads.lock().unwrap().is_empty());
    }

    let g = guest();
    let e = recipe()
        .configure(&ctx(&g, &PARAMS, &[]))
        .await
        .unwrap_err();
    assert_plain_failure(&e, "reference name: api_key) was not supplied");
    assert!(g.argvs().is_empty());

    // Version 1-tls needs its two PEM secrets as well.
    let g = guest();
    let e = recipe_tls().configure(&plain(&g, &[])).await.unwrap_err();
    assert_plain_failure(&e, "reference name: tls_certificate) was not supplied");
    let c = ctx(
        &g,
        &PARAMS,
        &[
            ("api_key", KEY),
            ("tls_certificate", TLS_CERT),
            ("tls_private_key", "not-a-pem-value"),
        ],
    );
    let e = recipe_tls().configure(&c).await.unwrap_err();
    assert_plain_failure(&e, "reference name: tls_private_key) is not a PEM block");
    assert!(!e.message.contains("not-a-pem-value"));
    assert!(g.argvs().is_empty());
}

// ---------------------------------------------------------------------------
// Happy path
// ---------------------------------------------------------------------------

#[tokio::test]
async fn full_run_is_healthy_and_keeps_the_key_off_command_lines_and_logs() {
    let g = guest();
    let c = plain(&g, &[]);
    let r = recipe();

    let preflight = r.preflight(&c).await.unwrap();
    assert!(!preflight.changed);
    let log = preflight.log.join("\n");
    assert!(log.contains("gpu: NVIDIA L4, driver 580.95.05"), "{log}");
    assert!(
        log.contains("/var/lib/snapd is on the root filesystem"),
        "{log}"
    );

    let install = r.install(&c).await.unwrap();
    assert!(!install.changed, "everything was already installed");
    assert_eq!(g.ran(&["apt-get"]), 0);
    assert_eq!(g.ran(&["snap", "install"]), 0);

    let configure = r.configure(&c).await.unwrap();
    assert!(configure.changed);
    // Nothing to select and nothing to set on this guest.
    assert_eq!(ran_containing(&g, "--assume-yes"), 0);
    assert_eq!(g.ran(&[SNAP, "set"]), 0);
    assert_eq!(g.ran(&["snap", "restart"]), 0);
    assert_eq!(g.ran(&["nginx", "-t"]), 1);
    assert_eq!(g.ran(&["rm", "-f", "/etc/nginx/sites-enabled/default"]), 1);
    assert_eq!(g.ran(&["snap", "start", "--enable", SNAP]), 1);
    let log = configure.log.join("\n");
    assert!(log.contains("discovered commands:"), "{log}");
    assert!(log.contains("use-model"), "{log}");
    assert!(
        log.contains("discovered engines: cpu-avx2 nvidia-gpu"),
        "{log}"
    );

    let report = r.validate(&c).await.unwrap();
    assert_eq!(names(&report), checks::ALL);
    for check in &report.checks {
        assert!(check.ok, "{}: {}", check.name, check.detail);
        assert_clean_text(&check.detail);
    }
    assert!(check_of(&report, checks::GPU).detail.contains("NVIDIA L4"));
    assert!(
        check_of(&report, checks::ENGINE)
            .detail
            .contains("nvidia-gpu")
    );
    assert!(
        check_of(&report, checks::MODEL_LOCAL)
            .detail
            .contains("qwen3.6-35b")
    );
    assert!(
        check_of(&report, checks::MODELS)
            .detail
            .contains("qwen3.6-35b")
    );
    assert!(
        check_of(&report, checks::MODELS)
            .detail
            .contains("http://127.0.0.1:8443/v1")
    );

    // The key: on stdin for the three authenticated requests, in the
    // auth.conf upload, and nowhere else.
    assert_no_shell(&g);
    assert_eq!(assert_secret_only_on_stdin(&g, KEY), 3);
    for text in preflight
        .log
        .iter()
        .chain(&install.log)
        .chain(&configure.log)
        .chain(report.checks.iter().map(|c| &c.detail))
    {
        assert!(!text.contains(KEY), "the key is in a log: {text}");
        assert_clean_text(text);
    }
    let holding: Vec<String> = g
        .uploads
        .lock()
        .unwrap()
        .iter()
        .filter(|u| u.text().contains(KEY))
        .map(|u| u.path.clone())
        .collect();
    assert_eq!(holding, [AUTH_FILE]);
    let auth = g.uploaded("auth.conf").pop().unwrap();
    assert_eq!(auth.text(), format!("\"Bearer {KEY}\" 1;\n"));
    assert_eq!(auth.mode, 0o600);
    assert!(auth.sudo);
    // Authenticated requests take the header from a curl config on stdin.
    let commands = g.commands.lock().unwrap();
    let with_key: Vec<_> = commands
        .iter()
        .filter(|c| {
            c.stdin_secret
                .as_ref()
                .is_some_and(|s| s.expose_secret().contains(KEY))
        })
        .collect();
    for command in with_key {
        assert_eq!(command.argv[0], "curl");
        assert!(command.argv.windows(2).any(|w| w == ["--config", "-"]));
        assert!(
            command
                .argv
                .iter()
                .any(|a| a.starts_with("http://127.0.0.1:8443/v1/"))
        );
    }
}

#[tokio::test]
async fn nginx_configuration_is_a_buffer_free_authenticated_loopback_proxy() {
    let g = guest();
    recipe()
        .configure(&plain(&g, &[("request_timeout_secs", "900")]))
        .await
        .unwrap();
    let conf = g.uploaded("scaleway-client-inference.conf").pop().unwrap();
    assert_eq!(conf.path, NGINX_CONF);
    assert_eq!(conf.mode, 0o644);
    let text = conf.text();
    for needle in [
        "map $http_authorization $scwc_auth_ok {",
        "default 0;",
        "include /etc/scaleway-client/inference/auth.conf;",
        "listen 0.0.0.0:8443;",
        "if ($scwc_auth_ok = 0) { return 401; }",
        "proxy_pass http://127.0.0.1:8330;",
        "proxy_http_version 1.1;",
        "proxy_set_header Connection \"\";",
        "proxy_set_header Host $host;",
        "proxy_set_header Authorization \"\";",
        "proxy_buffering off;",
        "proxy_cache off;",
        "proxy_request_buffering off;",
        "proxy_read_timeout 900s;",
        "proxy_send_timeout 900s;",
        "client_max_body_size 32m;",
    ] {
        assert!(text.contains(needle), "missing {needle:?} in:\n{text}");
    }
    assert!(!text.contains("ssl"), "{text}");
    assert!(!text.contains(KEY));
    assert!(g.uploaded("tls.key").is_empty());
    // The configuration is tested before nginx is restarted.
    let events = g.events.lock().unwrap().clone();
    let at = |needle: &str| events.iter().position(|e| e.contains(needle)).unwrap();
    assert!(at("upload /etc/nginx/conf.d") < at("run nginx -t"));
    assert!(at("run nginx -t") < at("run systemctl restart nginx"));
    assert!(at("run systemctl enable nginx") < at("run systemctl restart nginx"));
}

#[tokio::test]
async fn tls_version_adds_ssl_lines_and_keeps_the_private_key_off_command_lines() {
    let g = guest();
    let c = with_tls(&g);
    let configure = recipe_tls().configure(&c).await.unwrap();
    let text = g
        .uploaded("scaleway-client-inference.conf")
        .pop()
        .unwrap()
        .text();
    assert!(text.contains("listen 0.0.0.0:8443 ssl;"), "{text}");
    assert!(text.contains("ssl_certificate /etc/scaleway-client/inference/tls.crt;"));
    assert!(text.contains("ssl_certificate_key /etc/scaleway-client/inference/tls.key;"));
    let key = g.uploaded("tls.key").pop().unwrap();
    assert_eq!(key.path, TLS_KEY_FILE);
    assert_eq!((key.mode, key.sudo), (0o600, true));
    assert_eq!(key.text(), TLS_KEY);
    assert_eq!(g.uploaded("tls.crt").pop().unwrap().path, TLS_CERT_FILE);

    let report = recipe_tls().validate(&c).await.unwrap();
    assert_eq!(names(&report), checks::ALL);
    assert!(report.is_healthy(), "{report:?}");
    assert_eq!(assert_secret_only_on_stdin(&g, TLS_KEY_BODY), 0);
    assert_eq!(assert_secret_only_on_stdin(&g, KEY), 3);
    assert_no_shell(&g);
    for text in configure
        .log
        .iter()
        .chain(report.checks.iter().map(|c| &c.detail))
    {
        assert!(
            !text.contains(TLS_KEY_BODY) && !text.contains(KEY),
            "{text}"
        );
    }
    // Requests use https on the guest's own address, without verification.
    let curls: Vec<Vec<String>> = g.argvs().into_iter().filter(|a| a[0] == "curl").collect();
    assert!(!curls.is_empty());
    for argv in curls
        .iter()
        .filter(|a| a.iter().any(|x| x.contains(":8443/")))
    {
        assert!(argv.iter().any(|x| x == "--insecure"), "{argv:?}");
        assert!(
            argv.iter()
                .any(|x| x.starts_with("https://127.0.0.1:8443/v1/")),
            "{argv:?}"
        );
    }

    let endpoints = recipe_tls().discover_endpoints(&c).await.unwrap();
    assert_eq!(endpoints[0].scheme, Scheme::Https);
}

#[tokio::test]
async fn firewall_allows_ssh_before_it_is_enabled() {
    let g = guest();
    recipe()
        .configure(&plain(&g, &[("ssh_port", "2222")]))
        .await
        .unwrap();
    let ufw: Vec<String> = g
        .events
        .lock()
        .unwrap()
        .iter()
        .filter(|e| e.starts_with("run ufw"))
        .cloned()
        .collect();
    // 2222 is the declared port, 22 the port this client is connected to.
    assert_eq!(
        ufw,
        [
            "run ufw allow 2222/tcp",
            "run ufw allow 22/tcp",
            "run ufw allow 8443/tcp",
            "run ufw --force enable",
        ]
    );
    assert_eq!(
        ran_containing(&g, "8330/tcp"),
        0,
        "the backend port is never opened"
    );
    assert_eq!(ran_containing(&g, "8331/tcp"), 0);

    let g = guest();
    recipe()
        .configure(&plain(&g, &[("firewall", "none")]))
        .await
        .unwrap();
    assert_eq!(g.ran(&["ufw"]), 0);
    let report = recipe()
        .validate(&plain(&g, &[("firewall", "none")]))
        .await
        .unwrap();
    assert_eq!(check_of(&report, checks::FIREWALL).detail, "not managed");
    assert!(report.is_healthy());
}

// ---------------------------------------------------------------------------
// Install
// ---------------------------------------------------------------------------

#[tokio::test]
async fn install_applies_the_nvidia_userspace_fix_with_argument_vectors_only() {
    let g = guest();
    // Missing before the fix, present after it.
    g.on(&["test", "-e"], vec![guest_exit(1, ""), guest_ok("")]);
    g.on(
        &["snap", "list", SNAP],
        vec![
            guest_exit(1, "error: no matching snaps installed"),
            guest_ok(SNAP_ROW),
        ],
    );
    g.on(&["snap", "install"], vec![guest_ok("")]);
    g.on(&["dpkg-query"], vec![guest_exit(1, "no packages found")]);
    let report = recipe()
        .install(&plain(&g, &[("channel", "latest/stable")]))
        .await
        .unwrap();
    assert!(report.changed);
    assert_no_shell(&g);
    assert_eq!(g.ran(&["test", "-e", GLCORE]), 2);
    assert_eq!(
        g.ran(&[
            "apt-get",
            "install",
            "-y",
            "-qq",
            "libnvidia-gl-580-server",
            "nvidia-headless-580-server-open",
            "nvidia-compute-utils-580-server",
            "libnvidia-compute-580-server",
            "nvidia-utils-580-server",
        ]),
        1
    );
    assert_eq!(g.ran(&["apt-get", "install", "-y", "nginx", "ufw"]), 1);
    assert_eq!(
        g.ran(&["snap", "install", SNAP, "--channel=latest/stable"]),
        1
    );
    let events = g.events.lock().unwrap().clone();
    let at = |needle: &str| events.iter().position(|e| e.starts_with(needle)).unwrap();
    assert!(at("run apt-get install -y -qq") < at("run modprobe -r nvidia_uvm"));
    assert!(at("run modprobe -r nvidia") < at("run modprobe nvidia"));
    assert!(at("run modprobe nvidia_uvm") < at("run snap install"));
    assert!(at("run snap install") < at("run /usr/lib/snapd/snap-discard-ns qwen3-6"));
    // apt runs non-interactively; the variable is not on the command line.
    for command in g
        .commands
        .lock()
        .unwrap()
        .iter()
        .filter(|c| c.argv[0] == "apt-get")
    {
        assert!(command.sudo);
        assert_eq!(command.env.len(), 1);
        assert_eq!(command.env[0].0, "DEBIAN_FRONTEND");
        assert_eq!(command.env[0].1.expose_secret(), "noninteractive");
    }
    assert_eq!(ran_containing(&g, "reboot"), 0);

    // Opt-out and CPU builds do not touch the driver.
    for extra in [("nvidia_userspace", "skip"), ("gpu", "none")] {
        let g = guest();
        g.on(&["test", "-e"], vec![guest_exit(1, "")]);
        recipe().install(&plain(&g, &[extra])).await.unwrap();
        assert_eq!(g.ran(&["apt-get"]), 0);
        assert_eq!(g.ran(&["modprobe"]), 0);
        assert_eq!(g.ran(&["test"]), 0);
    }

    // The library is still missing after the fix: explicit failure.
    let g = guest();
    g.on(&["test", "-e"], vec![guest_exit(1, "")]);
    let e = recipe().install(&plain(&g, &[])).await.unwrap_err();
    assert_plain_failure(&e, "is still missing");
    assert_eq!(e.class, FailureClass::Health);
}

#[tokio::test]
async fn preflight_requires_snapd_on_the_root_filesystem_and_a_recent_driver() {
    let g = guest();
    g.on(
        &[
            "findmnt",
            "-n",
            "-o",
            "SOURCE",
            "--target",
            "/var/lib/snapd",
        ],
        vec![guest_ok("/dev/sdb1\n")],
    );
    let e = recipe().preflight(&plain(&g, &[])).await.unwrap_err();
    assert_plain_failure(&e, "not on the root filesystem /dev/sda1");
    assert_eq!(g.ran(&["nvidia-smi"]), 0);

    let g = guest();
    g.on(&["nvidia-smi"], vec![guest_ok("NVIDIA L4, 535.183.01\n")]);
    let e = recipe().preflight(&plain(&g, &[])).await.unwrap_err();
    assert_plain_failure(&e, "NVIDIA driver 535 is too old");

    let g = guest();
    g.on(&["nvidia-smi"], vec![guest_exit(127, "not found")]);
    let e = recipe().preflight(&plain(&g, &[])).await.unwrap_err();
    assert_plain_failure(&e, "GPU status is unknown");
    assert_eq!(e.class, FailureClass::Contract);

    let g = guest();
    g.on(&["df"], vec![guest_ok("Avail\n21474836480\n")]);
    let e = recipe().preflight(&plain(&g, &[])).await.unwrap_err();
    assert_plain_failure(&e, "20 GiB free, 40 GiB required");

    let g = guest();
    let report = recipe()
        .preflight(&plain(&g, &[("gpu", "none")]))
        .await
        .unwrap();
    assert_eq!(g.ran(&["nvidia-smi"]), 0);
    assert!(report.log.join("\n").contains("not probed"));
}

// ---------------------------------------------------------------------------
// Engine and model selection
// ---------------------------------------------------------------------------

#[tokio::test]
async fn engine_selection_runs_with_assume_yes_only_when_the_engine_is_a_cpu_one() {
    // Already a GPU engine: nothing is selected (see the full run too).
    let g = guest();
    recipe().configure(&plain(&g, &[])).await.unwrap();
    assert_eq!(g.ran(&[SNAP, "use-engine"]), 0);

    // A CPU engine on a GPU guest: one automatic selection.
    let g = guest();
    g.on(
        &[SNAP, "status"],
        vec![guest_ok(STATUS_CPU), guest_ok(STATUS_GPU)],
    );
    let report = recipe().configure(&plain(&g, &[])).await.unwrap();
    assert_eq!(g.ran(&[SNAP, "use-engine", "--auto", "--assume-yes"]), 1);
    assert_eq!(ran_containing(&g, "--assume-yes"), 1);
    let selection = g
        .commands
        .lock()
        .unwrap()
        .iter()
        .find(|c| c.argv.iter().any(|a| a == "--assume-yes"))
        .cloned()
        .unwrap();
    assert!(selection.sudo);
    assert!(report.log.join("\n").contains("engine is now nvidia-gpu"));

    // gpu=none keeps a CPU engine.
    let g = guest();
    g.on(&[SNAP, "status"], vec![guest_ok(STATUS_CPU)]);
    recipe()
        .configure(&plain(&g, &[("gpu", "none")]))
        .await
        .unwrap();
    assert_eq!(g.ran(&[SNAP, "use-engine"]), 0);

    // A named engine is selected when it differs and is listed.
    let g = guest();
    g.on(
        &[SNAP, "status"],
        vec![guest_ok(STATUS_GPU), guest_ok(STATUS_CPU)],
    );
    recipe()
        .configure(&plain(&g, &[("engine", "cpu-avx2")]))
        .await
        .unwrap();
    assert_eq!(g.ran(&[SNAP, "use-engine", "cpu-avx2", "--assume-yes"]), 1);

    // A named engine that list-engines does not show is refused.
    let g = guest();
    let e = recipe()
        .configure(&plain(&g, &[("engine", "amd-gpu")]))
        .await
        .unwrap_err();
    assert_plain_failure(&e, "engine amd-gpu is not in the output of");
    assert_eq!(e.class, FailureClass::Configuration);
    assert_eq!(ran_containing(&g, "--assume-yes"), 0);
    assert!(g.uploads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn a_selection_command_that_would_prompt_is_a_contract_failure() {
    let g = guest();
    g.on(&[SNAP, "status"], vec![guest_ok(STATUS_CPU)]);
    g.on(
        &[SNAP, "use-engine", "--help"],
        vec![guest_ok(SUB_HELP_PROMPTS)],
    );
    let e = recipe().configure(&plain(&g, &[])).await.unwrap_err();
    assert_eq!(e.class, FailureClass::Contract);
    assert!(!e.gated);
    assert_plain_failure(&e, "does not show --assume-yes");
    assert_eq!(
        g.ran(&[SNAP, "use-engine", "--auto"]),
        0,
        "nothing that prompts may run"
    );
    assert_eq!(ran_containing(&g, "--assume-yes"), 0);
    assert!(g.uploads.lock().unwrap().is_empty());

    // The command itself is not in the help.
    let g = guest();
    g.on(&[SNAP, "status"], vec![guest_ok(STATUS_CPU)]);
    g.on(
        &[SNAP, "--help"],
        vec![guest_ok("Available Commands:\n  status  Show status\n")],
    );
    let e = recipe().configure(&plain(&g, &[])).await.unwrap_err();
    assert_eq!(e.class, FailureClass::Contract);
    assert_plain_failure(&e, "does not list the command use-engine");
    assert_eq!(g.ran(&[SNAP, "use-engine"]), 0);

    // The same rule guards the optional re-selection after a restore.
    let g = guest();
    g.on(
        &[SNAP, "use-engine", "--help"],
        vec![guest_ok(SUB_HELP_PROMPTS)],
    );
    let e = recipe()
        .restore_finalize(&plain(&g, &[("reselect_engine", "true")]))
        .await
        .unwrap_err();
    assert_eq!(e.class, FailureClass::Contract);
    assert_eq!(g.ran(&[SNAP, "use-engine", "--auto"]), 0);
}

#[tokio::test]
async fn a_requested_model_is_selected_only_through_a_discovered_command() {
    // Served already: no selection.
    let g = guest();
    recipe()
        .configure(&plain(&g, &[("model", "qwen3.6-35b")]))
        .await
        .unwrap();
    assert_eq!(g.ran(&[SNAP, "use-model"]), 0);
    assert_eq!(
        g.ran(&[
            "curl",
            "--silent",
            "--show-error",
            "--max-time",
            "30",
            "http://127.0.0.1:8330/v1/models"
        ]),
        1
    );

    // Not served, and the help has no use-model: explicit failure that
    // names the model actually served.
    let g = guest();
    g.on(&[SNAP, "--help"], vec![guest_ok(HELP_NO_MODEL)]);
    let e = recipe()
        .configure(&plain(&g, &[("model", "qwen3.6-9b")]))
        .await
        .unwrap_err();
    assert_eq!(e.class, FailureClass::Contract);
    assert_plain_failure(
        &e,
        "model qwen3.6-9b was requested but the snap serves qwen3.6-35b",
    );
    assert!(e.message.contains("no use-model command"), "{}", e.message);
    assert_eq!(g.ran(&[SNAP, "use-model"]), 0);
    assert!(g.uploads.lock().unwrap().is_empty());

    // Not served, use-model discovered: selected, then awaited.
    let g = guest();
    let after = r#"{"data":[{"id":"qwen3.6-9b"}]}"#;
    g.on(
        &CURL_MODELS,
        vec![
            guest_ok(r#"{"data":[]}"#),
            guest_ok(MODELS),
            guest_ok(MODELS),
            guest_ok(after),
        ],
    );
    recipe()
        .configure(&plain(&g, &[("model", "qwen3.6-9b")]))
        .await
        .unwrap();
    assert_eq!(g.ran(&[SNAP, "use-model", "qwen3.6-9b", "--assume-yes"]), 1);
    assert_eq!(g.ran(&["sleep", "10"]), 2, "the wait happens on the guest");
    assert_no_shell(&g);
}

#[tokio::test]
async fn ports_are_moved_to_loopback_and_the_second_port_only_when_the_key_exists() {
    let g = guest();
    g.on(
        &[SNAP, "get", "http.port"],
        vec![guest_ok("8443\n"), guest_ok("8330\n")],
    );
    g.on(
        &[SNAP, "get", "http.host"],
        vec![guest_ok("0.0.0.0\n"), guest_ok("127.0.0.1\n")],
    );
    recipe().configure(&plain(&g, &[])).await.unwrap();
    assert_eq!(g.ran(&[SNAP, "set", "http.port=8330"]), 1);
    assert_eq!(g.ran(&[SNAP, "set", "http.host=127.0.0.1"]), 1);
    assert_eq!(
        g.ran(&[SNAP, "set", "webui.http.port=8331"]),
        0,
        "already 8331"
    );
    assert_eq!(g.ran(&["snap", "restart", SNAP]), 1);

    let g = guest();
    g.on(&[SNAP, "get"], vec![guest_ok(GET_TABLE_NO_WEBUI)]);
    let report = recipe().configure(&plain(&g, &[])).await.unwrap();
    assert_eq!(g.ran(&[SNAP, "get", "webui.http.port"]), 0);
    assert_eq!(ran_containing(&g, "webui.http.port=8331"), 0);
    assert!(
        report
            .log
            .join("\n")
            .contains("the snap exposes no second port key"),
        "{:?}",
        report.log
    );

    // The setting did not take: explicit failure, nothing is exposed.
    let g = guest();
    g.on(&[SNAP, "get", "http.host"], vec![guest_ok("0.0.0.0\n")]);
    let e = recipe().configure(&plain(&g, &[])).await.unwrap_err();
    assert_plain_failure(&e, "http.host is not 127.0.0.1 after set and restart");
    assert_eq!(g.ran(&["ufw"]), 0);
    assert!(g.uploads.lock().unwrap().is_empty());
}

// ---------------------------------------------------------------------------
// Validate: each check can fail on its own
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unauthorized_check_fails_when_the_proxy_answers_without_a_key() {
    let g = guest();
    g.on(&CURL_CODE, vec![guest_ok("200"), guest_ok("401")]);
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    let check = only_failure(&report, checks::UNAUTHORIZED_REJECTED);
    assert!(
        check.detail.contains("without a key: 200"),
        "{}",
        check.detail
    );

    // A wrong key must be rejected as well.
    let g = guest();
    g.on(&CURL_CODE, vec![guest_ok("401"), guest_ok("200")]);
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    let check = only_failure(&report, checks::UNAUTHORIZED_REJECTED);
    assert!(
        check.detail.contains("with a wrong key: 200"),
        "{}",
        check.detail
    );
    // Both probes ask for the status code only, and neither holds the key.
    let probes: Vec<Vec<String>> = g
        .argvs()
        .into_iter()
        .filter(|a| a.iter().any(|x| x == "%{http_code}"))
        .collect();
    assert_eq!(probes.len(), 2);
    assert!(probes[0].iter().all(|a| !a.contains("Authorization")));
    assert!(
        probes[1]
            .iter()
            .any(|a| a.starts_with("Authorization: Bearer "))
    );
    assert_eq!(assert_secret_only_on_stdin(&g, KEY), 3);
}

#[tokio::test]
async fn streaming_check_fails_without_the_done_marker() {
    let g = guest();
    g.on(
        &CURL_STREAM,
        vec![guest_ok(
            "data: {\"choices\":[]}\n\ndata: {\"choices\":[]}\n\n",
        )],
    );
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    let check = only_failure(&report, checks::STREAMING);
    assert!(check.detail.contains("[DONE] missing"), "{}", check.detail);

    // A buffered, single-event answer is not a stream either.
    let g = guest();
    g.on(&CURL_STREAM, vec![guest_ok("data: [DONE]\n")]);
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    only_failure(&report, checks::STREAMING);

    let stream = g
        .commands
        .lock()
        .unwrap()
        .iter()
        .find(|c| c.argv.iter().any(|a| a == "--no-buffer"))
        .cloned()
        .unwrap();
    assert!(stream.argv.iter().any(|a| a.contains("\"stream\":true")));
}

#[tokio::test]
async fn ports_check_fails_when_a_local_port_is_reachable_from_outside() {
    let g = guest();
    g.on(
        &["ss", "-Hltn"],
        vec![guest_ok(&SS.replace("127.0.0.1:8330", "0.0.0.0:8330"))],
    );
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    let check = only_failure(&report, checks::PORTS_LOCAL_ONLY);
    assert!(
        check.detail.contains("the backend port listens on 0.0.0.0"),
        "{}",
        check.detail
    );

    let g = guest();
    g.on(
        &["ss", "-Hltn"],
        vec![guest_ok(&SS.replace("127.0.0.1:8331", "*:8331"))],
    );
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    let check = only_failure(&report, checks::PORTS_LOCAL_ONLY);
    assert!(
        check.detail.contains("the management port listens on *"),
        "{}",
        check.detail
    );

    let g = guest();
    g.on(
        &["ss", "-Hltn"],
        vec![guest_ok(&SS.replace("0.0.0.0:8443", "0.0.0.0:9999"))],
    );
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    let check = only_failure(&report, checks::PORTS_LOCAL_ONLY);
    assert!(
        check.detail.contains("nothing listens on public port 8443"),
        "{}",
        check.detail
    );
}

#[tokio::test]
async fn the_other_checks_fail_on_their_own_evidence() {
    // gpu: a CPU engine on a GPU guest is not hardware acceleration.
    let g = guest();
    g.on(&[SNAP, "status"], vec![guest_ok(STATUS_CPU)]);
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    let check = only_failure(&report, checks::GPU);
    assert!(check.detail.contains("cpu-avx2"), "{}", check.detail);
    let report = recipe()
        .validate(&plain(&g, &[("gpu", "none")]))
        .await
        .unwrap();
    assert!(report.is_healthy());
    assert_eq!(check_of(&report, checks::GPU).detail, "not required");

    // model_local: a download is still running.
    let g = guest();
    g.on(
        &["snap", "changes"],
        vec![guest_ok("ID  Status  Spawn  Ready  Summary\n4  Doing  today at 10:00 UTC  -  Install component\n")],
    );
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    only_failure(&report, checks::MODEL_LOCAL);

    // weights_on_boot_volume: no file of the snap.
    let g = guest();
    g.on(
        &["ls", "-1"],
        vec![guest_ok("core24_1225.snap\nqwen3-60_1.snap\n")],
    );
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    only_failure(&report, checks::WEIGHTS_ON_BOOT_VOLUME);

    // service: nginx is down.
    let g = guest();
    g.on(
        &["systemctl", "is-active", "nginx"],
        vec![guest_exit(3, "")],
    );
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    only_failure(&report, checks::SERVICE);

    // firewall: inactive, or a rule opens the backend.
    let g = guest();
    g.on(&["ufw", "status"], vec![guest_ok("Status: inactive\n")]);
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    let check = only_failure(&report, checks::FIREWALL);
    assert!(
        check.detail.contains("ufw is not active"),
        "{}",
        check.detail
    );
    let g = guest();
    g.on(
        &["ufw", "status"],
        vec![guest_ok(&format!(
            "{UFW_STATUS}8330/tcp                   ALLOW       Anywhere\n"
        ))],
    );
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    let check = only_failure(&report, checks::FIREWALL);
    assert!(
        check.detail.contains("local port 8330 is allowed"),
        "{}",
        check.detail
    );

    // autostart_enabled: the snap service is disabled.
    let g = guest();
    g.on(
        &["snap", "services", SNAP],
        vec![guest_ok(
            "Service         Startup   Current   Notes\nqwen3-6.server  disabled  inactive  -\n",
        )],
    );
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    only_failure(&report, checks::AUTOSTART_ENABLED);

    // inference: no choices.
    let g = guest();
    g.on(&CURL_CHAT, vec![guest_ok(r#"{"error":"busy"}"#)]);
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    only_failure(&report, checks::INFERENCE);
}

#[tokio::test]
async fn models_check_polls_within_the_startup_timeout_and_wants_the_exact_model() {
    // 60 seconds at 10 second intervals: six attempts, then failure. The
    // dependent checks are present and failed, not missing.
    let g = guest();
    g.on(&CURL_MODELS, vec![guest_ok(r#"{"data":[]}"#)]);
    let report = recipe()
        .validate(&plain(&g, &[("startup_timeout_secs", "60")]))
        .await
        .unwrap();
    assert_eq!(names(&report), checks::ALL);
    assert_eq!(g.ran(&CURL_MODELS), 6);
    assert_eq!(g.ran(&["sleep", "10"]), 5);
    let failed: Vec<&str> = report
        .checks
        .iter()
        .filter(|c| !c.ok)
        .map(|c| c.name.as_str())
        .collect();
    assert_eq!(
        failed,
        [checks::MODELS, checks::INFERENCE, checks::STREAMING]
    );
    assert!(
        check_of(&report, checks::INFERENCE)
            .detail
            .contains("not attempted")
    );

    // The model loads on the third attempt.
    let g = guest();
    g.on(
        &CURL_MODELS,
        vec![
            guest_ok(r#"{"data":[]}"#),
            guest_exit(52, "empty reply"),
            guest_ok(MODELS),
        ],
    );
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    assert!(report.is_healthy(), "{report:?}");
    assert_eq!(g.ran(&CURL_MODELS), 3);

    // Another model than the requested one is not accepted.
    let g = guest();
    let report = recipe()
        .validate(&plain(
            &g,
            &[("model", "qwen3.6-9b"), ("startup_timeout_secs", "60")],
        ))
        .await
        .unwrap();
    let check = check_of(&report, checks::MODELS);
    assert!(!check.ok);
    assert!(
        check.detail.contains("did not list qwen3.6-9b"),
        "{}",
        check.detail
    );
    assert!(
        check.detail.contains("listed: qwen3.6-35b"),
        "{}",
        check.detail
    );
}

// ---------------------------------------------------------------------------
// Capture and restore
// ---------------------------------------------------------------------------

#[tokio::test]
async fn prepare_capture_seals_the_key_and_keeps_autostart() {
    let g = guest();
    let c = plain(&g, &[]);
    recipe().configure(&c).await.unwrap();
    let report = recipe().prepare_capture(&c).await.unwrap();
    assert!(report.changed);

    let auth = g.uploaded("auth.conf").pop().unwrap();
    assert_eq!(auth.text(), SEALED_AUTH);
    assert!(!auth.text().contains("Bearer"));
    assert_eq!((auth.mode, auth.sudo), (0o600, true));
    assert_eq!(g.ran(&["rm", "-f", TLS_CERT_FILE, TLS_KEY_FILE]), 1);
    assert_eq!(g.ran(&["cat", AUTH_FILE]), 1, "the seal is read back");
    assert_eq!(g.ran(&["snap", "stop", SNAP]), 1);
    assert_eq!(
        ran_containing(&g, "--disable"),
        0,
        "the snap must start on a restored instance"
    );
    assert_eq!(g.ran(&["systemctl", "stop", "nginx"]), 1);
    assert_eq!(g.ran(&["systemctl", "disable"]), 0);
    assert_eq!(g.ran(&["cloud-init", "clean", "--logs", "--machine-id"]), 1);
    assert_eq!(g.ran(&["sync"]), 1);
    let log = report.log.join("\n");
    assert!(log.contains("the snapshot contains no API key"), "{log}");
    assert!(!log.contains(KEY));
    // The seal comes before anything else.
    let events = g.events.lock().unwrap().clone();
    let seal = events
        .iter()
        .rposition(|e| e == &format!("upload {AUTH_FILE}"))
        .unwrap();
    let stop = events
        .iter()
        .position(|e| e.starts_with("run snap stop"))
        .unwrap();
    assert!(seal < stop);
    assert_no_shell(&g);
    assert_eq!(assert_secret_only_on_stdin(&g, KEY), 0);

    // Sealing needs no secret at all.
    let g = guest();
    recipe()
        .prepare_capture(&ctx(&g, &PARAMS, &[]))
        .await
        .unwrap();

    // The read-back still shows a key: the capture is refused.
    let g = guest();
    g.on(
        &["cat", AUTH_FILE],
        vec![guest_ok(&format!("\"Bearer {KEY}\" 1;\n"))],
    );
    let e = recipe().prepare_capture(&plain(&g, &[])).await.unwrap_err();
    assert_eq!(e.class, FailureClass::Health);
    assert_plain_failure(&e, "still holds a key after sealing");
    assert!(!e.message.contains(KEY));
    assert_eq!(g.ran(&["snap", "stop"]), 0);
    assert_eq!(g.ran(&["sync"]), 0);
}

#[tokio::test]
async fn restore_finalize_injects_the_key_again() {
    let g = guest();
    let report = recipe().restore_finalize(&plain(&g, &[])).await.unwrap();
    assert!(report.changed);
    let auth = g.uploaded("auth.conf").pop().unwrap();
    assert_eq!(auth.text(), format!("\"Bearer {KEY}\" 1;\n"));
    assert_eq!((auth.mode, auth.sudo), (0o600, true));
    let events = g.events.lock().unwrap().clone();
    let at = |needle: &str| events.iter().position(|e| e.starts_with(needle)).unwrap();
    assert!(at("upload /etc/scaleway-client/inference/auth.conf") < at("run nginx -t"));
    assert!(at("run nginx -t") < at("run snap start --enable qwen3-6"));
    assert!(at("run snap start --enable qwen3-6") < at("run systemctl restart nginx"));
    assert!(at("run ufw allow 22/tcp") < at("run ufw --force enable"));
    assert_eq!(g.ran(&["ufw", "allow", "8443/tcp"]), 1);
    assert_eq!(
        g.ran(&[SNAP, "use-engine"]),
        0,
        "no re-selection unless asked"
    );
    assert_eq!(assert_secret_only_on_stdin(&g, KEY), 0);
    assert_no_shell(&g);
    assert!(!report.log.join("\n").contains(KEY));

    let g = guest();
    recipe()
        .restore_finalize(&plain(&g, &[("reselect_engine", "true")]))
        .await
        .unwrap();
    assert_eq!(g.ran(&[SNAP, "use-engine", "--auto", "--assume-yes"]), 1);

    // TLS files come back too.
    let g = guest();
    recipe_tls().restore_finalize(&with_tls(&g)).await.unwrap();
    assert_eq!(g.uploaded("tls.key").pop().unwrap().text(), TLS_KEY);
    assert_eq!(g.uploaded("tls.crt").pop().unwrap().text(), TLS_CERT);
    assert_eq!(assert_secret_only_on_stdin(&g, TLS_KEY_BODY), 0);

    // A broken configuration is found before anything is restarted.
    let g = guest();
    g.on(
        &["nginx", "-t"],
        vec![guest_exit(1, "nginx: configuration file test failed")],
    );
    let e = recipe()
        .restore_finalize(&plain(&g, &[]))
        .await
        .unwrap_err();
    assert_plain_failure(&e, "nginx -t");
    assert_eq!(g.ran(&["systemctl", "restart", "nginx"]), 0);
}

// ---------------------------------------------------------------------------
// Facts, endpoints, registry
// ---------------------------------------------------------------------------

#[tokio::test]
async fn facts_have_the_documented_keys() {
    let fingerprint = "a".repeat(64);
    let checksum = "b".repeat(64);
    let g = guest();
    g.on(
        &["python3", "-", SNAP],
        vec![guest_ok(&format!(
            "{{\"count\": 2, \"fingerprint\": \"{fingerprint}\", \"checksum\": \"{checksum}\"}}\n"
        ))],
    );
    g.on(
        &["cat", "/proc/sys/kernel/random/boot_id"],
        vec![guest_ok("0d7a2f8e-5b1c-4e9a-9c3d-2f6b8a1e4d70\n")],
    );
    let facts = recipe().facts(&plain(&g, &[])).await.unwrap();
    let expected = [
        (fact::OS, "ubuntu"),
        (fact::OS_VERSION, "24.04"),
        (fact::KERNEL, "6.8.0-60-generic"),
        (fact::ARCHITECTURE, "x86_64"),
        (fact::GPU_NAME, "NVIDIA L4"),
        (fact::NVIDIA_DRIVER, "580.95.05"),
        (fact::SNAP, SNAP),
        (fact::SNAP_VERSION, "2.0.0"),
        (fact::SNAP_REVISION, "17"),
        (fact::SNAP_CHANNEL, "latest/stable"),
        (fact::ENGINE, "nvidia-gpu"),
        (fact::MODEL, "qwen3.6-35b"),
        (fact::WEIGHTS_FINGERPRINT, fingerprint.as_str()),
        (fact::MODEL_CHECKSUM, checksum.as_str()),
        (fact::BOOT_ID, "0d7a2f8e-5b1c-4e9a-9c3d-2f6b8a1e4d70"),
        (fact::BACKEND_PORT, "8330"),
    ];
    assert_eq!(facts.len(), expected.len(), "{facts:?}");
    for (key, value) in expected {
        assert_eq!(facts.get(key).map(String::as_str), Some(value), "{key}");
    }
    // The probe is the fixed program, on stdin, with the snap name only.
    let probe = g
        .commands
        .lock()
        .unwrap()
        .iter()
        .find(|c| c.argv[0] == "python3")
        .cloned()
        .unwrap();
    assert_eq!(probe.argv, ["python3", "-", SNAP]);
    assert_eq!(probe.stdin_secret.unwrap().expose_secret(), WEIGHTS_PROBE);
    assert_no_shell(&g);

    // CPU build, checksum unavailable: three keys fewer, no GPU probe.
    let g = guest();
    g.on(
        &["python3", "-", SNAP],
        vec![guest_ok(&format!(
            "{{\"count\": 1, \"fingerprint\": \"{fingerprint}\"}}\n"
        ))],
    );
    g.on(
        &["cat", "/proc/sys/kernel/random/boot_id"],
        vec![guest_ok("0d7a2f8e\n")],
    );
    let facts = recipe()
        .facts(&plain(&g, &[("gpu", "none")]))
        .await
        .unwrap();
    assert_eq!(facts.len(), 13);
    assert!(!facts.contains_key(fact::GPU_NAME));
    assert!(!facts.contains_key(fact::NVIDIA_DRIVER));
    assert!(!facts.contains_key(fact::MODEL_CHECKSUM));
    assert_eq!(g.ran(&["nvidia-smi"]), 0);

    // Guest output is data: a hostile value is not copied, and an
    // unreadable probe is an explicit failure.
    let g = guest();
    g.on(
        &["uname", "-r"],
        vec![guest_ok("6.8.0$(reboot)\u{1b}[31m\n")],
    );
    g.on(
        &["python3", "-", SNAP],
        vec![guest_ok(&format!(
            "{{\"count\": 1, \"fingerprint\": \"{fingerprint}\", \"checksum\": \"; rm -rf /\"}}\n"
        ))],
    );
    g.on(
        &["cat", "/proc/sys/kernel/random/boot_id"],
        vec![guest_ok("0d7a2f8e\n")],
    );
    let facts = recipe().facts(&plain(&g, &[])).await.unwrap();
    assert_eq!(facts[fact::KERNEL], "6.8.0__reboot___31m");
    assert!(!facts.contains_key(fact::MODEL_CHECKSUM));
    let g = guest();
    g.on(
        &["python3", "-", SNAP],
        vec![guest_ok("{\"count\": 0, \"fingerprint\": \"x\"}\n")],
    );
    let e = recipe().facts(&plain(&g, &[])).await.unwrap_err();
    assert_plain_failure(&e, "could not be fingerprinted");
}

#[tokio::test]
async fn endpoint_is_the_public_port_and_needs_no_guest_command() {
    let g = guest();
    let endpoints = recipe().discover_endpoints(&plain(&g, &[])).await.unwrap();
    assert_eq!(endpoints.len(), 1);
    assert_eq!(endpoints[0].name, "openai");
    assert_eq!(endpoints[0].scheme, Scheme::Http);
    assert_eq!(endpoints[0].port, 8443);
    assert_eq!(endpoints[0].base_path, "/v1");
    assert!(g.argvs().is_empty());
}

#[test]
fn registry_lists_the_three_versions() {
    let registry = builtin();
    let plain = registry.get(NAME, VERSION).unwrap().descriptor();
    let tls = registry.get(NAME, VERSION_TLS).unwrap().descriptor();
    assert_eq!(
        (NAME, VERSION, VERSION_TLS),
        ("inference-snap-appliance", "1", "1-tls")
    );
    let self_signed = registry
        .get(NAME, VERSION_TLS_SELF_SIGNED)
        .unwrap()
        .descriptor();
    assert_eq!(VERSION_TLS_SELF_SIGNED, "1-tls-selfsigned");
    // A generated certificate needs no secret of its own.
    assert_eq!(self_signed.secret_refs, ["api_key"]);
    assert_eq!(plain.secret_refs, ["api_key"]);
    assert_eq!(
        tls.secret_refs,
        ["api_key", "tls_certificate", "tls_private_key"]
    );
    for d in [&plain, &tls, &self_signed] {
        assert!(d.capture_supported);
        assert!(d.requires_root);
        assert!(d.gated_steps.is_empty());
        assert_eq!(d.min_disk_gb, 40);
        for name in checks::ALL {
            assert!(d.validation.contains(name), "{name}");
        }
    }
    let listed: Vec<String> = registry
        .list()
        .into_iter()
        .filter(|d| d.name == NAME)
        .map(|d| d.version)
        .collect();
    assert_eq!(listed, ["1", "1-tls-selfsigned", "1-tls"]);
    assert!(registry.get(NAME, "2").is_none());
    assert_eq!(
        checks::ALL,
        [
            "gpu",
            "engine",
            "model_local",
            "weights_on_boot_volume",
            "service",
            "ports_local_only",
            "firewall",
            "unauthorized_rejected",
            "models",
            "inference",
            "streaming",
            "autostart_enabled",
        ]
    );
}

/// The application layer names the recipe, its secrets and its facts by
/// its own constants. They must be the recipe's.
#[test]
fn the_application_contract_matches_the_recipe() {
    use scwc_application::inference_build as app;
    use scwc_installers::inference_appliance as recipe;
    assert_eq!(app::RECIPE, recipe::NAME);
    assert_eq!(app::RECIPE_VERSION, recipe::VERSION);
    assert_eq!(app::RECIPE_VERSION_TLS, recipe::VERSION_TLS);
    assert_eq!(
        app::RECIPE_VERSION_TLS_SELF_SIGNED,
        recipe::VERSION_TLS_SELF_SIGNED
    );
    assert_eq!(
        app::fact::TLS_CERTIFICATE_PEM,
        recipe::fact::TLS_CERTIFICATE_PEM
    );
    assert_eq!(
        app::fact::TLS_CERTIFICATE_SHA256,
        recipe::fact::TLS_CERTIFICATE_SHA256
    );
    assert_eq!(app::secret::API_KEY, recipe::SECRET_API_KEY);
    assert_eq!(app::secret::TLS_CERTIFICATE, recipe::SECRET_TLS_CERTIFICATE);
    assert_eq!(app::secret::TLS_PRIVATE_KEY, recipe::SECRET_TLS_PRIVATE_KEY);
    for (a, r) in [
        (app::fact::OS, recipe::fact::OS),
        (app::fact::OS_VERSION, recipe::fact::OS_VERSION),
        (app::fact::KERNEL, recipe::fact::KERNEL),
        (app::fact::ARCHITECTURE, recipe::fact::ARCHITECTURE),
        (app::fact::GPU_NAME, recipe::fact::GPU_NAME),
        (app::fact::NVIDIA_DRIVER, recipe::fact::NVIDIA_DRIVER),
        (app::fact::SNAP, recipe::fact::SNAP),
        (app::fact::SNAP_VERSION, recipe::fact::SNAP_VERSION),
        (app::fact::SNAP_REVISION, recipe::fact::SNAP_REVISION),
        (app::fact::SNAP_CHANNEL, recipe::fact::SNAP_CHANNEL),
        (app::fact::ENGINE, recipe::fact::ENGINE),
        (app::fact::MODEL, recipe::fact::MODEL),
        (app::fact::MODEL_CHECKSUM, recipe::fact::MODEL_CHECKSUM),
        (
            app::fact::WEIGHTS_FINGERPRINT,
            recipe::fact::WEIGHTS_FINGERPRINT,
        ),
        (app::fact::BOOT_ID, recipe::fact::BOOT_ID),
    ] {
        assert_eq!(a, r);
    }
}

// --- version 1-tls-selfsigned -----------------------------------------------------

const GENERATED_CERT: &str =
    "-----BEGIN CERTIFICATE-----\nMIIBgeneratedcertificate+/=\n-----END CERTIFICATE-----\n";

fn recipe_self_signed() -> Arc<dyn Installer> {
    builtin().get(NAME, VERSION_TLS_SELF_SIGNED).unwrap()
}

#[tokio::test]
async fn self_signed_version_generates_the_certificate_on_the_guest_for_its_own_address() {
    let g = guest();
    g.on(&["openssl", "req"], vec![guest_ok("")]);
    g.on(&["chmod"], vec![guest_ok("")]);
    // No certificate secret is supplied: only the API key.
    let c = plain(&g, &[]);
    let host = c.target.host.to_string();
    recipe_self_signed().configure(&c).await.unwrap();

    // The request configuration names the address this client reaches the
    // guest at, and makes an end-entity certificate.
    let request = g.uploaded("tls-request.cnf").pop().unwrap();
    assert_eq!((request.mode, request.sudo), (0o600, true));
    let text = request.text();
    assert!(
        text.contains(&format!("subjectAltName = IP:{host}")),
        "{text}"
    );
    assert!(
        text.contains("basicConstraints = critical,CA:FALSE"),
        "{text}"
    );
    assert!(text.contains("extendedKeyUsage = serverAuth"), "{text}");

    // The key is generated on the guest: nothing uploads it, and the
    // command writes it to its file without printing it.
    assert!(g.uploaded("tls.key").is_empty());
    assert!(g.uploaded("tls.crt").is_empty());
    let openssl: Vec<Vec<String>> = g
        .argvs()
        .into_iter()
        .filter(|a| a.iter().any(|x| x == "openssl") && a.iter().any(|x| x == "req"))
        .collect();
    assert_eq!(openssl.len(), 1, "{openssl:?}");
    let argv = &openssl[0];
    for needed in [
        "-x509",
        "-nodes",
        "-config",
        TLS_REQUEST_FILE,
        TLS_KEY_FILE,
        TLS_CERT_FILE,
    ] {
        assert!(argv.iter().any(|x| x == needed), "{needed}: {argv:?}");
    }

    let nginx = g
        .uploaded("scaleway-client-inference.conf")
        .pop()
        .unwrap()
        .text();
    assert!(nginx.contains("listen 0.0.0.0:8443 ssl;"), "{nginx}");
    assert_no_shell(&g);
    assert_eq!(
        recipe_self_signed().discover_endpoints(&c).await.unwrap()[0].scheme,
        Scheme::Https
    );
}

#[tokio::test]
async fn self_signed_version_reports_the_certificate_and_prepare_capture_removes_it() {
    let fingerprint = "a".repeat(64);
    let g = guest();
    g.on(
        &["python3", "-", SNAP],
        vec![guest_ok(&format!(
            "{{\"count\": 2, \"fingerprint\": \"{fingerprint}\"}}\n"
        ))],
    );
    g.on(
        &["cat", "/proc/sys/kernel/random/boot_id"],
        vec![guest_ok("0d7a2f8e-5b1c-4e9a-9c3d-2f6b8a1e4d70\n")],
    );
    g.on(&["cat", TLS_CERT_FILE], vec![guest_ok(GENERATED_CERT)]);
    g.on(
        &["openssl", "x509"],
        vec![guest_ok(
            "sha256 Fingerprint=AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89:AB:CD:EF:01:23:45:67:89\n",
        )],
    );
    let c = plain(&g, &[]);
    let facts = recipe_self_signed().facts(&c).await.unwrap();
    assert_eq!(facts[fact::TLS_CERTIFICATE_PEM], GENERATED_CERT);
    assert_eq!(
        facts[fact::TLS_CERTIFICATE_SHA256],
        "abcdef0123456789abcdef0123456789abcdef0123456789abcdef0123456789"
    );
    // The private key is never read.
    assert!(
        g.argvs()
            .iter()
            .all(|a| !(a.iter().any(|x| x == "cat") && a.iter().any(|x| x == TLS_KEY_FILE)))
    );
    // Plain HTTP reports no certificate.
    let plain_facts = recipe().facts(&c).await.unwrap();
    assert!(!plain_facts.contains_key(fact::TLS_CERTIFICATE_PEM));

    // Sealing removes key and certificate: each instance makes its own.
    recipe_self_signed().prepare_capture(&c).await.unwrap();
    assert!(g.argvs().iter().any(|a| {
        a.iter().any(|x| x == "rm")
            && a.iter().any(|x| x == TLS_KEY_FILE)
            && a.iter().any(|x| x == TLS_CERT_FILE)
    }));
}

#[tokio::test]
async fn self_signed_version_ignores_a_reported_certificate_that_is_not_a_certificate() {
    let g = guest();
    g.on(
        &["python3", "-", SNAP],
        vec![guest_ok(&format!(
            "{{\"count\": 1, \"fingerprint\": \"{}\"}}\n",
            "a".repeat(64)
        ))],
    );
    g.on(
        &["cat", "/proc/sys/kernel/random/boot_id"],
        vec![guest_ok("0d7a2f8e-5b1c-4e9a-9c3d-2f6b8a1e4d70\n")],
    );
    g.on(
        &["cat", TLS_CERT_FILE],
        vec![guest_ok(
            "-----BEGIN PRIVATE KEY-----\nMIIE\n-----END PRIVATE KEY-----\n",
        )],
    );
    let facts = recipe_self_signed().facts(&plain(&g, &[])).await.unwrap();
    assert!(!facts.contains_key(fact::TLS_CERTIFICATE_PEM));
    assert!(!facts.contains_key(fact::TLS_CERTIFICATE_SHA256));
}

#[tokio::test]
async fn ports_check_waits_for_a_server_that_is_still_loading_its_model() {
    let g = guest();
    // Right after a boot only nginx and SSH listen; the snap's server opens
    // its port on the third look.
    let starting =
        "LISTEN 0 511  0.0.0.0:8443   0.0.0.0:*\nLISTEN 0 128  0.0.0.0:22     0.0.0.0:*\n";
    g.on(
        &["ss", "-Hltn"],
        vec![guest_ok(starting), guest_ok(starting), guest_ok(SS)],
    );
    let report = recipe().validate(&plain(&g, &[])).await.unwrap();
    assert!(check_of(&report, checks::PORTS_LOCAL_ONLY).ok, "{report:?}");
    assert!(report.is_healthy(), "{report:?}");
    assert_eq!(ran_containing(&g, "-Hltn"), 3);

    // A server that never comes up still fails, after the startup timeout.
    let g = guest();
    g.on(&["ss", "-Hltn"], vec![guest_ok(starting)]);
    let report = recipe()
        .validate(&plain(&g, &[("startup_timeout_secs", "60")]))
        .await
        .unwrap();
    let failed = check_of(&report, checks::PORTS_LOCAL_ONLY);
    assert!(!failed.ok);
    assert!(
        failed
            .detail
            .contains("nothing listens on backend port 8330")
    );
}

// --- backend_port = "auto" --------------------------------------------------------

#[tokio::test]
async fn an_unlisted_snap_keeps_its_own_port_and_is_never_reconfigured() {
    let g = guest();
    // The snap reports 8330 for http.port (see `guest`).
    let c = ctx(
        &g,
        &[
            ("snap", SNAP),
            ("backend_port", "auto"),
            ("public_port", "8443"),
        ],
        &[("api_key", KEY)],
    );
    recipe().configure(&c).await.unwrap();
    // No `set` ran: a port change can prompt, and nothing asked for one.
    assert_eq!(ran_containing(&g, "http.port="), 0);
    let nginx = g
        .uploaded("scaleway-client-inference.conf")
        .pop()
        .unwrap()
        .text();
    assert!(
        nginx.contains("proxy_pass http://127.0.0.1:8330;"),
        "{nginx}"
    );
    let report = recipe().validate(&c).await.unwrap();
    assert!(report.is_healthy(), "{report:?}");

    // A snap that does not report its port fails explicitly.
    let g = guest();
    g.on(&[SNAP, "get", "http.port"], vec![guest_ok("\n")]);
    let c = ctx(
        &g,
        &[
            ("snap", SNAP),
            ("backend_port", "auto"),
            ("public_port", "8443"),
        ],
        &[("api_key", KEY)],
    );
    let e = recipe().configure(&c).await.unwrap_err();
    assert!(e.message.contains("did not give a port"), "{}", e.message);
}
