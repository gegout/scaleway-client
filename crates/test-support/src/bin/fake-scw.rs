//! A stand-in for the `scw` binary, for process-level tests (QA-03).
//!
//! It records its argument vector and its whole environment next to itself
//! (`calls.jsonl`), so tests can prove child isolation (SEC-02), and serves
//! the SYNTHETIC tool set over stdio.
#![allow(clippy::unwrap_used, clippy::expect_used)]

use scwc_test_support::upstream::{FakeUpstream, Reply};
use std::io::Write;
use std::path::PathBuf;

fn record(dir: &std::path::Path, value: serde_json::Value) {
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(dir.join("calls.jsonl"))
    {
        let _ = writeln!(f, "{value}");
    }
}

#[tokio::main(flavor = "current_thread")]
async fn main() {
    let argv: Vec<String> = std::env::args().collect();
    // The directory of argv[0], not of the resolved executable: tests place
    // a link to this binary in a scratch directory.
    let dir = PathBuf::from(&argv[0])
        .parent()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("."));
    let env: serde_json::Map<String, serde_json::Value> = std::env::vars()
        .map(|(k, v)| (k, serde_json::Value::String(v)))
        .collect();
    record(&dir, serde_json::json!({"argv": argv[1..], "env": env}));

    let args: Vec<&str> = argv[1..].iter().map(String::as_str).collect();
    match args.as_slice() {
        ["version", ..] => println!("Version    2.68.0-fake\nBuildDate  synthetic"),
        ["mcp", "server", "serve", rest @ ..] => {
            if rest.iter().any(|a| a.contains("streamable-http")) {
                eprintln!("fake-scw: HTTP transport must never be requested");
                std::process::exit(2);
            }
            // Diagnostics go to stderr; stdout carries MCP messages only.
            eprintln!("Starting MCP server version 2.68.0-fake");
            eprintln!(
                "Config path: {}",
                std::env::var("SCW_CONFIG_PATH").unwrap_or_default()
            );
            let upstream = FakeUpstream::new();
            if let Ok(text) = std::fs::read_to_string(dir.join("scenario.json"))
                && let Ok(scenario) = serde_json::from_str::<serde_json::Value>(&text)
            {
                if scenario["legacy_only"] == serde_json::json!(true) {
                    upstream.set_legacy_only(true);
                }
                if let Some(n) = scenario["page_size"].as_u64() {
                    upstream.set_page_size(n as usize);
                }
                if let Some(replies) = scenario["replies"].as_object() {
                    for (tool, value) in replies {
                        upstream.on(tool, vec![Reply::Json(value.clone())]);
                    }
                }
            }
            let filters: Vec<String> = rest.iter().map(|s| (*s).to_owned()).collect();
            upstream.serve_on(tokio::io::stdin(), tokio::io::stdout(), &filters);
            // Log tool calls until the client goes away.
            let mut seen = 0;
            loop {
                tokio::time::sleep(std::time::Duration::from_millis(20)).await;
                let calls = upstream.calls();
                for (tool, arguments) in &calls[seen..] {
                    record(
                        &dir,
                        serde_json::json!({"tool": tool, "arguments": arguments}),
                    );
                }
                seen = calls.len();
                if upstream.finished() {
                    break;
                }
            }
        }
        _ => {
            eprintln!("fake-scw: unsupported arguments");
            std::process::exit(2);
        }
    }
}
