//! Guest execution tests (design-v2 section 6; INV-5, SEC-05, QA-03).
//! Everything runs against `FakeGuest`: no SSH, no network.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use scwc_application::error::ErrorKind;
use scwc_application::guest::*;
use scwc_application::ports::*;
use scwc_domain::*;
use scwc_test_support::*;
use secrecy::SecretString;
use std::net::Ipv4Addr;
use std::path::PathBuf;
use std::sync::atomic::Ordering;

const PLAIN: &str = "plain-VALUE-7731";
const SECRET: &str = "hf-SECRET-VALUE-9c1d";
const SCRIPT: &str = "#!/bin/bash\necho \"training $MODEL\"; ./train.sh --epochs 3\n";

fn target() -> GuestTarget {
    GuestTarget {
        host: Ipv4Addr::new(203, 0, 113, 7),
        port: 22,
        user: "ubuntu".into(),
        key_ref: "/home/op/.ssh/id_ed25519".into(),
        host_key: HostKeyPolicy::RecordForDeployment(DeploymentId::generate()),
    }
}

fn service(h: &Harness) -> GuestService {
    GuestService::from_ports(&h.ports)
}

fn secret(value: &str) -> SecretString {
    SecretString::from(value.to_owned())
}

fn helper(verb: &str) -> [&str; 3] {
    ["bash", JOB_HELPER_PATH, verb]
}

/// Script the fake so that a job can be started.
fn allow_start(h: &Harness) {
    h.guest.on(&helper("start"), vec![guest_ok("started=1\n")]);
}

async fn started_job(h: &Harness, request: &JobRequest) -> (GuestService, GuestJob) {
    allow_start(h);
    let s = service(h);
    let job = s
        .start_job(&target(), &DeploymentId::generate(), request)
        .await
        .unwrap();
    (s, job)
}

/// A fresh directory for files a test creates locally.
fn scratch_dir() -> PathBuf {
    let dir = std::env::temp_dir().join(format!("scwc-guest-test-{}", OperationId::generate()));
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn assert_no_value_in_arguments(h: &Harness) {
    for arg in h.guest.all_arguments() {
        assert!(!arg.contains(PLAIN), "plain value in argv: {arg}");
        assert!(!arg.contains(SECRET), "secret value in argv: {arg}");
    }
}

// --- synchronous run ----------------------------------------------------------------

#[tokio::test]
async fn inv_5_run_env_values_reach_the_guest_only_in_a_0600_file_that_is_removed() {
    let h = Harness::new();
    h.guest.on(
        &["timeout"],
        vec![guest_ok(&format!(
            "model is {PLAIN}\nthe token is {SECRET} ok\n"
        ))],
    );
    h.guest.on(&["rm"], vec![guest_ok("")]);
    let request = RunRequest::script(SCRIPT)
        .sudo(true)
        .working_dir("/srv/app")
        .timeout(30)
        .env("MODEL", PLAIN)
        .secret_env("HF_TOKEN", secret(SECRET));
    let result = service(&h).run(&target(), &request).await.unwrap();

    // The values exist on the guest only in the environment file.
    assert_no_value_in_arguments(&h);
    let uploads = h.guest.uploaded(".env");
    assert_eq!(uploads.len(), 1);
    let env = &uploads[0];
    assert!(env.path.starts_with("/tmp/scwc-run-"), "{}", env.path);
    assert_eq!(env.mode, 0o600);
    assert!(env.sudo);
    assert_eq!(env.text(), format!("MODEL={PLAIN}\nHF_TOKEN={SECRET}\n"));

    // Upload, run, then remove: in that order.
    let events = h.guest.events.lock().unwrap().clone();
    assert_eq!(events.len(), 3, "{events:?}");
    assert_eq!(events[0], format!("upload {}", env.path));
    assert!(events[1].starts_with("run timeout "));
    assert_eq!(events[2], format!("run rm -f -- {}", env.path));

    // The wrapper is fixed text; the script is on stdin, not in argv.
    let command = h.guest.commands.lock().unwrap()[0].clone();
    let expected: Vec<String> = [
        "timeout",
        "--signal=TERM",
        "--kill-after=5",
        "30",
        "bash",
        "-c",
        RUN_WRAPPER,
        "scwc-run",
        env.path.as_str(),
        "/srv/app",
        "bash",
        "-s",
    ]
    .iter()
    .map(|s| (*s).to_owned())
    .collect();
    assert_eq!(command.argv, expected);
    assert!(command.sudo);
    assert!(command.stdin_secret.is_some());
    assert!(command.env.is_empty());
    assert!(
        !h.guest
            .all_arguments()
            .iter()
            .any(|a| a.contains("train.sh"))
    );

    // The secret is redacted from what comes back; nothing is stored.
    assert_eq!(result.exit_code, 0);
    assert!(!result.stdout.contains(SECRET), "{}", result.stdout);
    assert!(result.stdout.contains("[REDACTED]"));
    assert!(!serde_json::to_string(&result).unwrap().contains(SECRET));
    assert!(result.warnings.is_empty());
    let documents = h
        .ports
        .catalog
        .list_documents(JOB_DOCUMENT_KIND)
        .await
        .unwrap();
    assert!(documents.is_empty());
    // Debug output of the request never shows the secret either.
    assert!(!format!("{request:?}").contains(SECRET));
}

#[tokio::test]
async fn guest_run_argv_stays_an_argument_vector_and_needs_no_file() {
    let h = Harness::new();
    h.guest.on(&["timeout"], vec![guest_exit(3, "boom")]);
    let request = RunRequest::argv(["nvidia-smi", "--query; reboot", "$(id)"]);
    let result = service(&h).run(&target(), &request).await.unwrap();
    assert_eq!(result.exit_code, 3);
    assert_eq!(result.stderr, "boom");
    assert!(!result.timed_out);
    assert!(h.guest.uploads.lock().unwrap().is_empty());
    assert_eq!(h.guest.ran(&["rm"]), 0);
    let command = h.guest.commands.lock().unwrap()[0].clone();
    assert_eq!(
        command.argv[..8],
        [
            "timeout",
            "--signal=TERM",
            "--kill-after=5",
            "120",
            "bash",
            "-c",
            RUN_WRAPPER,
            "scwc-run"
        ]
    );
    // No environment file, no working directory, then the user's arguments
    // one by one: nothing is joined into shell text.
    assert_eq!(
        command.argv[8..],
        ["-", "-", "nvidia-smi", "--query; reboot", "$(id)"]
    );
    assert!(!command.sudo);
    assert!(command.stdin_secret.is_none());
    // The local limit is only a backstop behind the guest-side timeout.
    assert_eq!(command.timeout_secs, 140);
}

#[tokio::test]
async fn guest_run_reports_a_guest_side_timeout() {
    let h = Harness::new();
    h.guest.on(&["timeout"], vec![guest_exit(124, "")]);
    let result = service(&h)
        .run(&target(), &RunRequest::argv(["sleep", "999"]).timeout(5))
        .await
        .unwrap();
    assert!(result.timed_out);
    assert_eq!(result.exit_code, 124);
}

#[tokio::test]
async fn inv_5_run_failure_is_redacted_and_the_env_file_is_still_removed() {
    let h = Harness::new();
    h.guest.on(
        &["timeout"],
        vec![Err(GuestError {
            class: FailureClass::Network,
            message: format!("connection lost while sending {SECRET}"),
        })],
    );
    // The removal fails as well: the caller must be told.
    h.guest
        .on(&["rm"], vec![guest_exit(1, "read-only file system")]);
    let request = RunRequest::argv(["true"]).secret_env("HF_TOKEN", secret(SECRET));
    let e = service(&h).run(&target(), &request).await.unwrap_err();
    assert_eq!(e.class, Some(FailureClass::Network));
    assert!(!e.message.contains(SECRET), "{}", e.message);
    assert!(e.message.contains("could not be removed"), "{}", e.message);
    assert_eq!(h.guest.ran(&["rm", "-f", "--"]), 1);

    // A successful command with a failed removal carries a warning.
    h.guest.on(&["timeout"], vec![guest_ok("done")]);
    let result = service(&h).run(&target(), &request).await.unwrap();
    assert_eq!(result.warnings.len(), 1);
    assert!(!result.warnings[0].contains(SECRET));
}

#[tokio::test]
async fn guest_run_refuses_bad_requests_before_anything_reaches_the_guest() {
    let h = Harness::new();
    let s = service(&h);
    let t = target();
    let multi_line = format!("first\n{SECRET}");
    let cases = vec![
        RunRequest::argv(["true"]).secret_env("TOKEN", secret(&multi_line)),
        RunRequest::argv(["true"]).env("NOT VALID", "x"),
        RunRequest::argv(["true"]).env("A=B", "x"),
        RunRequest::argv(["true"])
            .env("X", "1")
            .secret_env("X", secret("2222")),
        RunRequest::argv(["true"]).working_dir("relative/dir"),
        RunRequest::argv(["true"]).working_dir("/a\nb"),
        RunRequest::argv(["true"]).timeout(0),
        RunRequest::argv(["true"]).timeout(MAX_RUN_TIMEOUT_SECS + 1),
        RunRequest::argv(Vec::<String>::new()),
        RunRequest::argv(["a\0b"]),
        RunRequest::script("   \n"),
    ];
    for request in cases {
        let e = s.run(&t, &request).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Usage, "{}", e.message);
        assert!(!e.message.contains(SECRET), "{}", e.message);
    }
    assert!(h.guest.commands.lock().unwrap().is_empty());
    assert!(h.guest.uploads.lock().unwrap().is_empty());
}

#[tokio::test]
async fn sec_05_run_output_is_sanitized_and_bounded() {
    let h = Harness::new();
    let noisy = format!(
        "password: hunter2\n\u{1b}[31mred\u{1b}[0m\n{}",
        "line\n".repeat(5_000)
    );
    h.guest.on(&["timeout"], vec![guest_ok(&noisy)]);
    let result = service(&h)
        .run(&target(), &RunRequest::argv(["cat", "/var/log/x"]))
        .await
        .unwrap();
    assert!(!result.stdout.contains("hunter2"));
    assert!(!result.stdout.contains('\u{1b}'));
    assert!(result.truncated);
    assert!(result.stdout.lines().count() <= 400);
}

// --- jobs ---------------------------------------------------------------------------

#[tokio::test]
async fn guest_job_script_and_env_are_files_and_the_wrapper_argv_is_constant() {
    let h = Harness::new();
    let request = JobRequest::script("train", SCRIPT)
        .working_dir("/srv/my app")
        .timeout(600)
        .env("MODEL", PLAIN)
        .secret_env("HF_TOKEN", secret(SECRET));
    let deployment = DeploymentId::generate();
    allow_start(&h);
    let s = service(&h);
    let job = s.start_job(&target(), &deployment, &request).await.unwrap();
    let dir = format!("{JOBS_DIR}/{}", job.id);
    assert_eq!(job.id.guest_dir(), dir);

    // Four uploads, all with sudo: the fixed helper, the script as it is,
    // the 0600 environment file and the working directory.
    let uploads = h.guest.uploads.lock().unwrap().clone();
    let paths: Vec<&str> = uploads.iter().map(|u| u.path.as_str()).collect();
    assert_eq!(
        paths,
        [
            JOB_HELPER_PATH,
            &format!("{dir}/script"),
            &format!("{dir}/env"),
            &format!("{dir}/cwd")
        ]
    );
    assert!(uploads.iter().all(|u| u.sudo));
    assert_eq!(uploads[0].text(), JOB_HELPER);
    assert_eq!(uploads[0].mode, 0o755);
    assert_eq!(uploads[1].text(), SCRIPT);
    assert_eq!(uploads[2].mode, 0o600);
    assert_eq!(
        uploads[2].text(),
        format!("MODEL={PLAIN}\nHF_TOKEN={SECRET}\n")
    );
    assert_eq!(uploads[3].text(), "/srv/my app\n");

    // Exactly one command: the helper, parameterized by the UUID, numbers
    // and the validated user name. Nothing from the script or the
    // environment is in it.
    let commands = h.guest.commands.lock().unwrap().clone();
    assert_eq!(commands.len(), 1);
    assert_eq!(
        commands[0].argv,
        [
            "bash",
            JOB_HELPER_PATH,
            "start",
            job.id.as_str(),
            "600",
            "ubuntu",
            "0"
        ]
    );
    assert!(commands[0].sudo);
    assert!(commands[0].stdin_secret.is_none());
    assert_no_value_in_arguments(&h);
    for arg in h.guest.all_arguments() {
        assert!(
            !arg.contains("train.sh") && !arg.contains("/srv/my app"),
            "{arg}"
        );
    }

    // A second job differs from the first only by its UUID.
    let other = s.start_job(&target(), &deployment, &request).await.unwrap();
    let commands = h.guest.commands.lock().unwrap().clone();
    let normalized = |argv: &[String], id: &JobId| -> Vec<String> {
        argv.iter()
            .map(|a| a.replace(id.as_str(), "<id>"))
            .collect()
    };
    assert_ne!(job.id, other.id);
    assert_eq!(
        normalized(&commands[0].argv, &job.id),
        normalized(&commands[1].argv, &other.id)
    );

    // The local record holds no value and no script.
    let stored = h
        .ports
        .catalog
        .get_document(JOB_DOCUMENT_KIND, job.id.as_str())
        .await
        .unwrap()
        .unwrap();
    assert!(
        !stored.contains(SECRET) && !stored.contains(PLAIN),
        "{stored}"
    );
    assert!(!stored.contains("train.sh"));
    assert!(!format!("{job:?}").contains(SECRET));
    assert_eq!(job.last_known_state, JobState::Running);
    assert_eq!(job.name, "train");
    assert_eq!(job.deployment, deployment);
    assert_eq!(job.timeout_secs, Some(600));
    assert_eq!(job.created_at, h.clock.now());
}

#[tokio::test]
async fn guest_job_argv_is_uploaded_nul_separated_and_root_jobs_run_as_root() {
    let h = Harness::new();
    let request = JobRequest::argv(
        "serve",
        ["python3", "-m", "http.server", "--bind", "a b; reboot"],
    )
    .sudo(true);
    let (_, job) = started_job(&h, &request).await;
    let argv = h.guest.uploaded("/argv");
    assert_eq!(argv.len(), 1);
    assert_eq!(
        argv[0].bytes,
        b"python3\0-m\0http.server\0--bind\0a b; reboot\0"
    );
    assert!(h.guest.uploaded("/env").is_empty());
    assert!(h.guest.uploaded("/script").is_empty());
    let commands = h.guest.commands.lock().unwrap().clone();
    assert_eq!(
        commands[0].argv,
        [
            "bash",
            JOB_HELPER_PATH,
            "start",
            job.id.as_str(),
            "0",
            "root",
            "0"
        ]
    );
    assert!(!h.guest.all_arguments().iter().any(|a| a.contains("reboot")));
    assert!(job.run_as_root);
}

#[tokio::test]
async fn guest_job_lifecycle_running_then_succeeded_is_recorded() {
    let h = Harness::new();
    let (s, job) = started_job(&h, &JobRequest::script("etl", "exit 0\n")).await;
    h.guest.on(
        &helper("status"),
        vec![
            guest_ok(
                "exists=1\npersistent=0\ncancelled=0\nalive=1\nstarted=1797066600\ntimeout=0\n",
            ),
            guest_ok(
                "exists=1\npersistent=0\ncancelled=0\nalive=0\nstarted=1797066600\n\
                 finished=1797066660\nexit=0\ntimeout=0\n",
            ),
        ],
    );
    let running = s.job_status(&target(), &job.id).await.unwrap();
    assert_eq!(running.state, JobState::Running);
    assert_eq!(running.exit_code, None);
    assert_eq!(running.started_at, Some(Timestamp(1_797_066_600)));
    assert_eq!(running.finished_at, None);

    h.clock.advance(60);
    let done = s.job_status(&target(), &job.id).await.unwrap();
    assert_eq!(done.state, JobState::Succeeded);
    assert_eq!(done.exit_code, Some(0));
    assert_eq!(done.finished_at, Some(Timestamp(1_797_066_660)));
    assert!(done.state.is_terminal());

    // The status command is the helper with the UUID and nothing else.
    let last = h.guest.commands.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        last.argv,
        ["bash", JOB_HELPER_PATH, "status", job.id.as_str()]
    );
    assert!(last.sudo);

    // The record follows the guest.
    let record = s.get_job(&job.id).await.unwrap().unwrap();
    assert_eq!(record.last_known_state, JobState::Succeeded);
    assert_eq!(record.updated_at, h.clock.now());
    assert_eq!(record.created_at, job.created_at);
}

#[tokio::test]
async fn guest_job_failed_timed_out_and_unknown_states() {
    let h = Harness::new();
    let (s, job) = started_job(&h, &JobRequest::script("etl", "exit 2\n").timeout(60)).await;
    let t = target();
    let status = |text: &'static str| {
        h.guest.on(&helper("status"), vec![guest_ok(text)]);
    };

    status("exists=1\nalive=0\nstarted=100\nfinished=130\nexit=2\ntimeout=60\n");
    let failed = s.job_status(&t, &job.id).await.unwrap();
    assert_eq!(
        (failed.state, failed.exit_code),
        (JobState::Failed, Some(2))
    );

    status("exists=1\nalive=0\nstarted=100\nfinished=160\nexit=124\ntimeout=60\n");
    let timed_out = s.job_status(&t, &job.id).await.unwrap();
    assert_eq!(timed_out.state, JobState::TimedOut);
    assert_eq!(timed_out.exit_code, Some(124));
    assert_eq!(
        s.get_job(&job.id).await.unwrap().unwrap().last_known_state,
        JobState::TimedOut
    );

    // The runner vanished without an exit code: failed, with the reason.
    status("exists=1\nalive=0\nstarted=100\ntimeout=60\n");
    let lost = s.job_status(&t, &job.id).await.unwrap();
    assert_eq!(lost.state, JobState::Failed);
    assert!(
        lost.detail
            .unwrap()
            .contains("without recording an exit code")
    );

    // The guest does not know the job: unknown, and the record keeps the
    // last state that was actually observed.
    h.guest.on(
        &helper("status"),
        vec![Ok(GuestOutput {
            exit_code: 3,
            stdout: "exists=0\n".into(),
            stderr: String::new(),
        })],
    );
    let unknown = s.job_status(&t, &job.id).await.unwrap();
    assert_eq!(unknown.state, JobState::Unknown);
    assert_eq!(
        s.get_job(&job.id).await.unwrap().unwrap().last_known_state,
        JobState::Failed
    );

    // What a guest prints is data. It cannot name a state or inject one.
    status("exists=1\nalive=0\nstate=succeeded\nexit=0; rm -rf /\nstarted=abc\n");
    let odd = s.job_status(&t, &job.id).await.unwrap();
    assert_eq!(odd.state, JobState::Unknown);
    assert_eq!(odd.exit_code, None);
}

#[tokio::test]
async fn guest_job_cancel_sends_the_grace_period_and_reads_the_state() {
    let h = Harness::new();
    let (s, job) = started_job(&h, &JobRequest::argv("sleeper", ["sleep", "3600"])).await;
    h.guest
        .on(&helper("cancel"), vec![guest_ok("cancelled=1\n")]);
    h.guest.on(
        &helper("status"),
        vec![guest_ok(
            "exists=1\npersistent=0\ncancelled=1\nalive=0\nstarted=100\nfinished=140\n",
        )],
    );
    let status = s.cancel_job(&target(), &job.id).await.unwrap();
    assert_eq!(status.state, JobState::Cancelled);
    assert_eq!(status.exit_code, None);
    let cancel = h
        .guest
        .commands
        .lock()
        .unwrap()
        .iter()
        .find(|c| c.argv.get(2).map(String::as_str) == Some("cancel"))
        .cloned()
        .unwrap();
    assert_eq!(
        cancel.argv,
        ["bash", JOB_HELPER_PATH, "cancel", job.id.as_str(), "10"]
    );
    assert!(cancel.sudo);
    // The connection outlives the grace period.
    assert!(cancel.timeout_secs > CANCEL_GRACE_SECS);
    assert_eq!(
        s.get_job(&job.id).await.unwrap().unwrap().last_known_state,
        JobState::Cancelled
    );

    // A job the guest does not know cannot be cancelled.
    h.guest.on(
        &helper("cancel"),
        vec![Ok(GuestOutput {
            exit_code: 3,
            stdout: "exists=0\n".into(),
            stderr: String::new(),
        })],
    );
    let e = s
        .cancel_job(&target(), &JobId::generate())
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Usage);
}

#[tokio::test]
async fn guest_job_persistent_is_a_systemd_unit() {
    let h = Harness::new();
    let request = JobRequest::script("api", "exec ./serve\n")
        .persistent(true)
        .sudo(true)
        .secret_env("API_KEY", secret(SECRET));
    let (s, job) = started_job(&h, &request).await;
    assert!(job.persistent);
    assert_eq!(job.id.unit_name(), format!("scwc-job-{}.service", job.id));
    // The persistent flag is the last, validated argument of `start`.
    let start = h.guest.commands.lock().unwrap()[0].clone();
    assert_eq!(
        start.argv,
        [
            "bash",
            JOB_HELPER_PATH,
            "start",
            job.id.as_str(),
            "0",
            "root",
            "1"
        ]
    );
    assert_no_value_in_arguments(&h);

    // The unit commands live in the fixed helper that was uploaded.
    let uploaded = h.guest.uploaded("scwc-job-helper.sh")[0].text();
    for needle in [
        "unit=\"scwc-job-$id.service\"",
        "unit_dir=/etc/systemd/system",
        "Restart=on-failure",
        "systemctl daemon-reload",
        "systemctl enable --now \"$unit\"",
        "systemctl is-active --quiet \"$unit\"",
        "systemctl disable --now \"$unit\"",
        "WantedBy=multi-user.target",
    ] {
        assert!(uploaded.contains(needle), "helper lacks {needle}");
    }

    h.guest.on(
        &helper("status"),
        vec![guest_ok(
            "exists=1\npersistent=1\ncancelled=0\nalive=1\nstarted=100\ntimeout=0\n",
        )],
    );
    let status = s.job_status(&target(), &job.id).await.unwrap();
    assert!(status.persistent);
    assert_eq!(status.state, JobState::Running);

    // A unit that failed and is being restarted is still running.
    h.guest.on(
        &helper("status"),
        vec![guest_ok(
            "exists=1\npersistent=1\nalive=1\nstarted=100\nexit=1\ntimeout=0\n",
        )],
    );
    let status = s.job_status(&target(), &job.id).await.unwrap();
    assert_eq!(status.state, JobState::Running);
}

#[tokio::test]
async fn guest_job_logs_page_by_byte_offsets() {
    let h = Harness::new();
    let (s, job) = started_job(&h, &JobRequest::script("etl", "seq 1 5\n")).await;
    let t = target();
    h.guest.on(
        &helper("logs"),
        vec![
            guest_ok("size=10 offset=0 count=4\n1\n2\n"),
            guest_ok("size=10 offset=4 count=6\n3\n4\n5\n"),
            guest_ok("size=10 offset=10 count=0\n"),
            guest_ok("size=10 offset=6 count=4\n4\n5\n"),
        ],
    );
    let first = s.job_logs(&t, &job.id, Some(0), 4).await.unwrap();
    assert_eq!(first.text, "1\n2");
    assert_eq!((first.offset, first.next_offset, first.size), (0, 4, 10));
    assert!(first.truncated);

    let second = s
        .job_logs(&t, &job.id, Some(first.next_offset), 1_000_000_000)
        .await
        .unwrap();
    assert_eq!(second.text, "3\n4\n5");
    assert_eq!((second.offset, second.next_offset), (4, 10));
    assert!(!second.truncated);

    let end = s
        .job_logs(&t, &job.id, Some(second.next_offset), 100)
        .await
        .unwrap();
    assert_eq!(
        (end.text.as_str(), end.next_offset, end.truncated),
        ("", 10, false)
    );

    let tail = s.job_logs(&t, &job.id, None, 4).await.unwrap();
    assert_eq!((tail.offset, tail.next_offset), (6, 10));

    // Offsets and sizes are numbers; the size is clamped to the bound.
    let logs: Vec<Vec<String>> = h
        .guest
        .argvs()
        .into_iter()
        .filter(|a| a.get(2).map(String::as_str) == Some("logs"))
        .map(|a| a[3..].to_vec())
        .collect();
    let id = job.id.as_str();
    assert_eq!(logs[0], [id, "0", "4", "300"]);
    assert_eq!(logs[1], [id, "4", "49152", "300"]);
    assert_eq!(logs[2], [id, "10", "100", "300"]);
    assert_eq!(logs[3], [id, "tail", "4", "300"]);
}

#[tokio::test]
async fn sec_05_job_logs_are_sanitized_and_a_bad_header_is_an_error() {
    let h = Harness::new();
    let (s, job) = started_job(&h, &JobRequest::script("etl", "true\n")).await;
    let t = target();
    h.guest.on(
        &helper("logs"),
        vec![guest_ok(
            "size=60 offset=0 count=60\nAuthorization: Bearer abc.def-123\n\u{1b}]0;owned\u{7}done",
        )],
    );
    let chunk = s.job_logs(&t, &job.id, Some(0), 1000).await.unwrap();
    assert!(!chunk.text.contains("abc.def-123"), "{}", chunk.text);
    assert!(!chunk.text.contains('\u{1b}') && !chunk.text.contains('\u{7}'));
    assert!(chunk.text.contains("done"));

    for header in [
        "",
        "size=ten offset=0 count=1\nx",
        "hello\nsize=1 offset=0 count=1",
    ] {
        h.guest.on(&helper("logs"), vec![guest_ok(header)]);
        let e = s.job_logs(&t, &job.id, Some(0), 1000).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Failure, "{header:?}");
    }
    // A guest cannot push the offset past its own bound.
    h.guest.on(
        &helper("logs"),
        vec![guest_ok("size=999999999 offset=0 count=999999999\nx")],
    );
    let chunk = s.job_logs(&t, &job.id, Some(0), 1000).await.unwrap();
    assert_eq!(chunk.next_offset, MAX_LOG_CHUNK_BYTES);
    assert!(s.job_logs(&t, &job.id, Some(0), 0).await.is_err());
}

#[tokio::test]
async fn guest_job_record_survives_as_a_document_and_list_jobs_finds_it() {
    let h = Harness::new();
    allow_start(&h);
    let s = service(&h);
    let (dep_a, dep_b) = (DeploymentId::generate(), DeploymentId::generate());
    let first = s
        .start_job(&target(), &dep_a, &JobRequest::script("one", "true\n"))
        .await
        .unwrap();
    h.clock.advance(10);
    let second = s
        .start_job(
            &target(),
            &dep_a,
            &JobRequest::script("two", "true\n").persistent(true),
        )
        .await
        .unwrap();
    let third = s
        .start_job(&target(), &dep_b, &JobRequest::script("three", "true\n"))
        .await
        .unwrap();

    // The record is a plain document of kind `guest.job`, keyed by UUID.
    let documents = h
        .ports
        .catalog
        .list_documents(JOB_DOCUMENT_KIND)
        .await
        .unwrap();
    assert_eq!(documents.len(), 3);
    let json = h
        .ports
        .catalog
        .get_document(JOB_DOCUMENT_KIND, first.id.as_str())
        .await
        .unwrap()
        .unwrap();
    let value: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(value["id"], first.id.as_str());
    assert_eq!(value["deployment"], dep_a.to_string());
    assert_eq!(value["name"], "one");
    assert_eq!(value["persistent"], false);
    assert_eq!(value["last_known_state"], "running");
    assert_eq!(value["created_at"], first.created_at.seconds());

    // A new service over the same store finds the jobs: nothing is cached.
    let again = GuestService::from_ports(&h.ports);
    let of_a = again.list_jobs(Some(&dep_a)).await.unwrap();
    assert_eq!(
        of_a.iter().map(|j| j.id.clone()).collect::<Vec<_>>(),
        [first.id.clone(), second.id.clone()]
    );
    assert!(of_a[1].persistent);
    let of_b = again.list_jobs(Some(&dep_b)).await.unwrap();
    assert_eq!(of_b, std::slice::from_ref(&third));
    assert_eq!(again.list_jobs(None).await.unwrap().len(), 3);
    assert!(
        again
            .list_jobs(Some(&DeploymentId::generate()))
            .await
            .unwrap()
            .is_empty()
    );
    assert_eq!(again.get_job(&third.id).await.unwrap(), Some(third));
    assert_eq!(again.get_job(&JobId::generate()).await.unwrap(), None);
}

#[tokio::test]
async fn guest_job_remove_refuses_a_running_job_and_marks_the_record() {
    let h = Harness::new();
    let deployment = DeploymentId::generate();
    allow_start(&h);
    let s = service(&h);
    let job = s
        .start_job(&target(), &deployment, &JobRequest::script("etl", "true\n"))
        .await
        .unwrap();
    h.guest.on(
        &helper("remove"),
        vec![
            guest_exit(65, "job is still running; cancel it first"),
            guest_ok("removed=1\n"),
        ],
    );
    let e = s.remove_job(&target(), &job.id).await.unwrap_err();
    assert_eq!(e.kind, ErrorKind::Usage);
    assert_eq!(s.list_jobs(Some(&deployment)).await.unwrap().len(), 1);

    s.remove_job(&target(), &job.id).await.unwrap();
    let last = h.guest.commands.lock().unwrap().last().unwrap().clone();
    assert_eq!(
        last.argv,
        ["bash", JOB_HELPER_PATH, "remove", job.id.as_str()]
    );
    assert!(s.list_jobs(Some(&deployment)).await.unwrap().is_empty());
    assert!(s.get_job(&job.id).await.unwrap().unwrap().removed);
}

#[tokio::test]
async fn guest_job_start_failure_cleans_the_guest_and_is_recorded() {
    let h = Harness::new();
    let s = service(&h);
    let deployment = DeploymentId::generate();
    let request = JobRequest::script("etl", SCRIPT).secret_env("HF_TOKEN", secret(SECRET));

    // The helper refuses to start: the directory (with the env file) goes.
    h.guest.on(
        &helper("start"),
        vec![guest_exit(
            66,
            &format!("systemd could not start; saw {SECRET}"),
        )],
    );
    h.guest.on(&helper("remove"), vec![guest_ok("removed=1\n")]);
    let e = s
        .start_job(&target(), &deployment, &request)
        .await
        .unwrap_err();
    assert!(!e.message.contains(SECRET), "{}", e.message);
    assert_eq!(h.guest.ran(&helper("remove")), 1);
    assert!(s.list_jobs(Some(&deployment)).await.unwrap().is_empty());
    let documents = h
        .ports
        .catalog
        .list_documents(JOB_DOCUMENT_KIND)
        .await
        .unwrap();
    assert_eq!(documents.len(), 1);
    assert!(documents[0].1.contains("\"last_known_state\":\"failed\""));

    // The upload fails and so does the cleanup: the record stays listed and
    // the error says what may remain.
    h.guest.fail_uploads(Some(GuestError {
        class: FailureClass::Network,
        message: "connection reset".into(),
    }));
    h.guest.on(&helper("remove"), vec![guest_exit(1, "")]);
    let e = s
        .start_job(&target(), &deployment, &request)
        .await
        .unwrap_err();
    assert_eq!(e.class, Some(FailureClass::Network));
    assert!(
        e.message.contains("may remain on the guest"),
        "{}",
        e.message
    );
    let left = s.list_jobs(Some(&deployment)).await.unwrap();
    assert_eq!(left.len(), 1);
    assert_eq!(left[0].last_known_state, JobState::Failed);

    // Bad requests never reach the guest and leave no record.
    h.guest.fail_uploads(None);
    let before = h.guest.commands.lock().unwrap().len();
    for bad in [
        JobRequest::script("bad name!", "true\n"),
        JobRequest::script("", "true\n"),
        JobRequest::script("ok", "true\n").timeout(0),
        JobRequest::script("ok", "true\n").working_dir("relative"),
        JobRequest::script("ok", "true\n").env("X", "a\nb"),
        JobRequest::argv("ok", Vec::<String>::new()),
    ] {
        let e = s.start_job(&target(), &deployment, &bad).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Usage, "{}", e.message);
    }
    assert_eq!(h.guest.commands.lock().unwrap().len(), before);
    assert_eq!(
        h.ports
            .catalog
            .list_documents(JOB_DOCUMENT_KIND)
            .await
            .unwrap()
            .len(),
        2
    );
}

// --- file transfer ------------------------------------------------------------------

#[tokio::test]
async fn guest_download_refuses_overwrite_and_oversize() {
    let h = Harness::new();
    let s = service(&h);
    let t = target();
    let dir = scratch_dir();
    h.guest.serve_download("/srv/out/result.bin", b"0123456789");

    let local = dir.join("result.bin");
    let n = s
        .download(&t, "/srv/out/result.bin", &local, 10, true)
        .await
        .unwrap();
    assert_eq!(n, 10);
    assert_eq!(std::fs::read(&local).unwrap(), b"0123456789");
    assert_eq!(
        h.guest.download_requests.lock().unwrap().clone(),
        [("/srv/out/result.bin".to_owned(), 10, true)]
    );

    // The local file exists now: refused before the guest is asked.
    std::fs::write(&local, b"mine").unwrap();
    let e = s
        .download(&t, "/srv/out/result.bin", &local, 10, false)
        .await
        .unwrap_err();
    assert_eq!(e.kind, ErrorKind::Usage);
    assert!(e.message.contains("never overwrites"), "{}", e.message);
    assert_eq!(std::fs::read(&local).unwrap(), b"mine");
    assert_eq!(h.guest.download_requests.lock().unwrap().len(), 1);

    // Larger than the bound: a clean failure and no local file.
    let small = dir.join("small.bin");
    let e = s
        .download(&t, "/srv/out/result.bin", &small, 9, false)
        .await
        .unwrap_err();
    assert!(
        e.message.contains("larger than the limit of 9 bytes"),
        "{}",
        e.message
    );
    assert!(!small.exists());

    // Path validation.
    let other = dir.join("other.bin");
    for bad in ["relative/path", "", "/a\nb", "/a\0b"] {
        let e = s.download(&t, bad, &other, 10, false).await.unwrap_err();
        assert_eq!(e.kind, ErrorKind::Usage, "{bad:?}");
    }
    assert!(s.download(&t, "/srv/x", &other, 0, false).await.is_err());
    assert_eq!(h.guest.download_requests.lock().unwrap().len(), 2);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[tokio::test]
async fn guest_upload_is_bounded_and_validated() {
    let h = Harness::new();
    let s = service(&h);
    let t = target();
    let dir = scratch_dir();

    let n = s
        .upload(
            &t,
            GuestContent::Bytes(b"key: value\n".to_vec()),
            "/etc/app/config.yaml",
            0o640,
            true,
            1024,
        )
        .await
        .unwrap();
    assert_eq!(n, 11);
    let local = dir.join("weights.bin");
    std::fs::write(&local, vec![7u8; 2048]).unwrap();
    let n = s
        .upload(
            &t,
            GuestContent::LocalFile(local.clone()),
            "/srv/weights.bin",
            0o644,
            false,
            4096,
        )
        .await
        .unwrap();
    assert_eq!(n, 2048);
    let uploads = h.guest.uploads.lock().unwrap().clone();
    assert_eq!(uploads.len(), 2);
    assert_eq!(
        (uploads[0].path.as_str(), uploads[0].mode, uploads[0].sudo),
        ("/etc/app/config.yaml", 0o640, true)
    );
    assert_eq!(uploads[0].bytes, b"key: value\n");
    assert_eq!(uploads[1].bytes.len(), 2048);
    assert!(!uploads[1].sudo);

    // Too large, missing, not a file, bad path, bad mode: nothing is sent.
    let cases: Vec<(GuestContent, &str, u32, u64)> = vec![
        (
            GuestContent::LocalFile(local.clone()),
            "/srv/w",
            0o644,
            2047,
        ),
        (GuestContent::Bytes(vec![0; 10]), "/srv/w", 0o644, 9),
        (
            GuestContent::LocalFile(dir.join("missing")),
            "/srv/w",
            0o644,
            4096,
        ),
        (GuestContent::LocalFile(dir.clone()), "/srv/w", 0o644, 4096),
        (GuestContent::Bytes(vec![0; 1]), "srv/w", 0o644, 4096),
        (
            GuestContent::Bytes(vec![0; 1]),
            "/srv/w\n/etc/passwd",
            0o644,
            4096,
        ),
        (GuestContent::Bytes(vec![0; 1]), "/srv/w", 0o10644, 4096),
    ];
    for (content, path, mode, max) in cases {
        let e = s
            .upload(&t, content, path, mode, false, max)
            .await
            .unwrap_err();
        assert_eq!(e.kind, ErrorKind::Usage, "{}", e.message);
    }
    assert_eq!(h.guest.uploads.lock().unwrap().len(), 2);
    // In-memory content never shows up in debug output.
    let shown = format!("{:?}", GuestContent::Bytes(SECRET.as_bytes().to_vec()));
    assert!(!shown.contains(SECRET), "{shown}");
    std::fs::remove_dir_all(&dir).unwrap();
}

// --- health probes --------------------------------------------------------------------

#[tokio::test]
async fn guest_probes_run_on_the_guest_against_loopback() {
    let h = Harness::new();
    let s = service(&h);
    let t = target();

    // TCP: bash /dev/tcp with a fixed script; the port is an argument.
    h.guest.on(
        &["timeout", "5", "bash"],
        vec![guest_ok(""), guest_exit(1, "refused")],
    );
    let up = s.probe_tcp(&t, 8000).await;
    assert_eq!((up.name.as_str(), up.ok), ("tcp:8000", true));
    let down = s.probe_tcp(&t, 8000).await;
    assert!(!down.ok);
    assert_eq!(
        h.guest.argvs()[0],
        [
            "timeout",
            "5",
            "bash",
            "-c",
            TCP_PROBE,
            "scwc-probe",
            "8000"
        ]
    );
    assert!(TCP_PROBE.contains("/dev/tcp/127.0.0.1/"));

    // HTTP: curl against 127.0.0.1, only the status code is read.
    h.guest.on(
        &["curl"],
        vec![
            guest_ok("200"),
            guest_ok("503"),
            guest_exit(7, ""),
            guest_ok("<html>200</html>"),
        ],
    );
    let ok = s.probe_http(&t, 8000, "/v1/models?x=$(id)", 200).await;
    assert!(ok.ok, "{}", ok.detail);
    assert_eq!(ok.detail, "HTTP 200");
    let wrong = s.probe_http(&t, 8000, "/health", 200).await;
    assert!(!wrong.ok);
    assert_eq!(wrong.detail, "HTTP 503, expected 200");
    assert!(!s.probe_http(&t, 8000, "/health", 200).await.ok);
    assert!(!s.probe_http(&t, 8000, "/health", 200).await.ok);
    let curl = h
        .guest
        .argvs()
        .into_iter()
        .find(|a| a[0] == "curl")
        .unwrap();
    assert_eq!(
        curl.last().unwrap(),
        "http://127.0.0.1:8000/v1/models?x=$(id)"
    );
    assert_eq!(curl[curl.len() - 2], "--");
    // Bad probe definitions are unhealthy and never reach the guest.
    let before = h.guest.commands.lock().unwrap().len();
    assert!(!s.probe_http(&t, 8000, "no-slash", 200).await.ok);
    assert!(!s.probe_http(&t, 8000, "/a b", 200).await.ok);
    assert!(!s.probe_tcp(&t, 0).await.ok);
    assert_eq!(h.guest.commands.lock().unwrap().len(), before);

    // Command: exit code 0 is healthy; the script is on stdin.
    h.guest.on(
        &["timeout", "--signal=TERM"],
        vec![guest_ok("fine"), guest_exit(2, "model missing")],
    );
    assert!(
        s.probe_command(&t, "test -f /srv/model.gguf\n", 15)
            .await
            .ok
    );
    let bad = s.probe_command(&t, "test -f /srv/model.gguf\n", 15).await;
    assert!(!bad.ok);
    assert_eq!(bad.detail, "exit code 2: model missing");
    assert!(
        !h.guest
            .all_arguments()
            .iter()
            .any(|a| a.contains("model.gguf"))
    );

    // Without curl on the guest the probe says so.
    let bare = Harness::new();
    let check = service(&bare).probe_http(&t, 80, "/", 200).await;
    assert_eq!(check.detail, "curl is not installed on the guest");

    // An unreachable guest is an unhealthy check, not an error.
    bare.guest.on(
        &["timeout"],
        vec![Err(GuestError {
            class: FailureClass::Network,
            message: "SSH connection failed".into(),
        })],
    );
    let check = service(&bare).probe_tcp(&t, 80).await;
    assert!(!check.ok && check.detail.contains("SSH connection failed"));
}

#[tokio::test]
async fn guest_wait_healthy_retries_on_the_clock() {
    let h = Harness::new();
    let s = service(&h);
    let t = target();
    let probes = [
        Probe::Tcp { port: 8000 },
        Probe::Http {
            port: 8000,
            path: "/health".into(),
            expect_status: 200,
        },
    ];
    // The port opens on the third round; HTTP is fine throughout.
    h.guest.on(
        &["timeout", "5", "bash"],
        vec![guest_exit(1, ""), guest_exit(1, ""), guest_ok("")],
    );
    h.guest.on(&["curl"], vec![guest_ok("200")]);
    let start = h.clock.now();
    let wait = s.wait_healthy(&t, &probes, 5, 10).await;
    assert_eq!(wait.attempts, 3);
    assert!(wait.report.is_healthy());
    assert_eq!(wait.report.checks.len(), 2);
    assert_eq!(h.clock.slept_secs.load(Ordering::SeqCst), 20);
    assert_eq!(wait.report.checked_at, start.plus_secs(20));
    assert_eq!(h.guest.ran(&["curl"]), 3);

    // Never healthy: the first round plus `retries` more, then the last report.
    let h = Harness::new();
    h.guest
        .on(&["timeout", "5", "bash"], vec![guest_exit(1, "")]);
    let wait = service(&h)
        .wait_healthy(&t, &[Probe::Tcp { port: 9 }], 4, 3)
        .await;
    assert_eq!(wait.attempts, 5);
    assert!(!wait.report.is_healthy());
    assert_eq!(h.clock.slept_secs.load(Ordering::SeqCst), 12);
    assert_eq!(h.guest.ran(&["timeout"]), 5);

    // No retries: one round, no sleep. No probes: nothing proves health.
    let wait = service(&h)
        .wait_healthy(&t, &[Probe::Tcp { port: 9 }], 0, 3)
        .await;
    assert_eq!(wait.attempts, 1);
    assert_eq!(h.clock.slept_secs.load(Ordering::SeqCst), 12);
    let wait = service(&h).wait_healthy(&t, &[], 10, 3).await;
    assert_eq!(wait.attempts, 1);
    assert!(!wait.report.is_healthy());
    assert_eq!(h.clock.slept_secs.load(Ordering::SeqCst), 12);

    // A probe definition is plain data for a later application engine.
    let json = serde_json::to_string(&probes[1]).unwrap();
    assert_eq!(
        json,
        r#"{"type":"http","port":8000,"path":"/health","expect_status":200}"#
    );
}

// --- tunnel ---------------------------------------------------------------------------

#[tokio::test]
async fn guest_tunnel_passes_through_and_closes() {
    let h = Harness::new();
    let s = service(&h);
    let t = target();
    let mut tunnel = s
        .open_tunnel(&t, &TunnelSpec::new(18080, 8000))
        .await
        .unwrap();
    assert_eq!(tunnel.local_port(), 18080);
    assert_eq!(h.guest.open_tunnels(), 1);
    let record = h.guest.tunnels.lock().unwrap()[0].clone();
    assert_eq!(record.spec.remote_host, "127.0.0.1");
    assert_eq!(record.spec.remote_port, 8000);
    tunnel.close().await.unwrap();
    tunnel.close().await.unwrap();
    assert_eq!(h.guest.open_tunnels(), 0);

    // Port 0 asks the adapter for a free port; dropping closes the tunnel.
    let any = s
        .open_tunnel(&t, &TunnelSpec::new(0, 5432).remote_host("db.internal"))
        .await
        .unwrap();
    assert_ne!(any.local_port(), 0);
    assert_eq!(h.guest.open_tunnels(), 1);
    drop(any);
    assert_eq!(h.guest.open_tunnels(), 0);

    // Bad specifications never reach the adapter.
    for spec in [
        TunnelSpec::new(18080, 0),
        TunnelSpec::new(18080, 80).remote_host("-oProxyCommand=x"),
        TunnelSpec::new(18080, 80).remote_host("a b"),
        TunnelSpec::new(18080, 80).remote_host(""),
    ] {
        let e = s.open_tunnel(&t, &spec).await.err().unwrap();
        assert_eq!(e.kind, ErrorKind::Usage);
    }
    assert_eq!(h.guest.tunnels.lock().unwrap().len(), 2);

    h.guest.fail_tunnels(Some(GuestError {
        class: FailureClass::Authentication,
        message: "SSH host key verification failed".into(),
    }));
    let e = s
        .open_tunnel(&t, &TunnelSpec::new(18080, 8000))
        .await
        .err()
        .unwrap();
    assert_eq!(e.kind, ErrorKind::AuthPermission);
}
