//! Shared helpers for the recipe tests. Only the mock guest is used.
#![allow(dead_code)]

use scwc_application::ports::{GuestTarget, HostKeyPolicy, InstallContext, InstallError};
use scwc_test_support::{FakeGuest, RecordingProgress};
use secrecy::{ExposeSecret, SecretString};
use std::collections::BTreeMap;
use std::net::Ipv4Addr;
use std::sync::Arc;

pub fn ctx(
    guest: &Arc<FakeGuest>,
    params: &[(&str, &str)],
    secrets: &[(&str, &str)],
) -> InstallContext {
    InstallContext {
        guest: guest.clone(),
        target: GuestTarget {
            host: Ipv4Addr::new(192, 0, 2, 10),
            port: 22,
            user: "ubuntu".to_owned(),
            key_ref: "ssh-key".to_owned(),
            host_key: HostKeyPolicy::Pinned("192.0.2.10 ssh-ed25519 AAAA".to_owned()),
        },
        params: params
            .iter()
            .map(|(k, v)| ((*k).to_owned(), (*v).to_owned()))
            .collect::<BTreeMap<_, _>>(),
        secrets: secrets
            .iter()
            .map(|(k, v)| ((*k).to_owned(), SecretString::from((*v).to_owned())))
            .collect(),
        progress: Arc::new(RecordingProgress::default()),
    }
}

/// No argv may start a shell or carry a shell command string.
pub fn assert_no_shell(guest: &FakeGuest) {
    for argv in guest.argvs() {
        for (i, arg) in argv.iter().enumerate() {
            let is_shell = matches!(
                arg.as_str(),
                "sh" | "bash" | "dash" | "zsh" | "/bin/sh" | "/bin/bash"
            );
            assert!(!is_shell, "a shell appears in argv: {argv:?}");
            assert!(
                !(arg == "-c" && i > 0),
                "a -c argument appears in argv: {argv:?}"
            );
        }
    }
}

/// The secret is in no argv. Returns how many commands carried it on stdin.
pub fn assert_secret_only_on_stdin(guest: &FakeGuest, secret: &str) -> usize {
    let commands = guest.commands.lock().unwrap();
    let mut on_stdin = 0;
    for c in commands.iter() {
        for arg in &c.argv {
            assert!(
                !arg.contains(secret),
                "secret found in argv: {:?}",
                c.argv[0]
            );
        }
        if let Some(s) = &c.stdin_secret
            && s.expose_secret().contains(secret)
        {
            on_stdin += 1;
        }
    }
    on_stdin
}

pub fn assert_clean_text(text: &str) {
    assert!(
        !text.chars().any(|c| c.is_control()),
        "control character in text: {text:?}"
    );
    assert!(
        text.chars().count() <= 420,
        "text is not bounded: {} chars",
        text.chars().count()
    );
}

pub fn assert_gated(e: &InstallError) {
    assert!(e.gated, "expected a gated error, got: {e:?}");
}

pub fn assert_plain_failure(e: &InstallError, needle: &str) {
    assert!(!e.gated, "unexpected gate: {e:?}");
    assert!(
        e.message.contains(needle),
        "message {:?} does not contain {needle:?}",
        e.message
    );
    assert_clean_text(&e.message);
}
