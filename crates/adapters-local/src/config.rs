//! Configuration and manifest files (CFG-01, CFG-02).
//!
//! * configuration: `~/.config/scaleway-client/config.toml`, or `--config`;
//! * state: `$XDG_STATE_HOME/scaleway-client`, default
//!   `~/.local/state/scaleway-client`.
//!
//! Unknown keys are rejected by the DTOs. Nothing here writes a file.

use scwc_application::config::{AppConfig, ConfigDto, EnvironmentManifest};
use scwc_application::error::{AppError, AppResult};
use std::path::{Path, PathBuf};

fn home() -> AppResult<PathBuf> {
    std::env::var_os("HOME")
        .filter(|h| !h.is_empty())
        .map(PathBuf::from)
        .ok_or_else(|| AppError::usage("HOME is not set; pass --config explicitly"))
}

pub fn default_config_path() -> AppResult<PathBuf> {
    let base = match std::env::var_os("XDG_CONFIG_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => home()?.join(".config"),
    };
    Ok(base.join("scaleway-client").join("config.toml"))
}

pub fn default_state_dir() -> AppResult<PathBuf> {
    let base = match std::env::var_os("XDG_STATE_HOME").filter(|v| !v.is_empty()) {
        Some(x) => PathBuf::from(x),
        None => home()?.join(".local").join("state"),
    };
    Ok(base.join("scaleway-client"))
}

/// Expand a leading `~/`. No other expansion happens: no variables, no
/// globbing, no shell.
pub fn expand_home(path: &str) -> AppResult<PathBuf> {
    match path.strip_prefix("~/") {
        Some(rest) => Ok(home()?.join(rest)),
        None => Ok(PathBuf::from(path)),
    }
}

fn read(path: &Path, what: &str) -> AppResult<String> {
    std::fs::read_to_string(path)
        .map_err(|e| AppError::usage(format!("{what} {}: {e}", path.display())))
}

pub fn parse_config(text: &str, origin: &str) -> AppResult<AppConfig> {
    let dto: ConfigDto =
        toml::from_str(text).map_err(|e| AppError::usage(format!("{origin}: {}", e.message())))?;
    dto.validate()
}

pub fn load_config(path: &Path) -> AppResult<AppConfig> {
    parse_config(
        &read(path, "cannot read configuration")?,
        &path.display().to_string(),
    )
}

pub fn parse_manifest(text: &str, origin: &str) -> AppResult<EnvironmentManifest> {
    toml::from_str(text).map_err(|e| AppError::usage(format!("{origin}: {}", e.message())))
}

pub fn load_manifest(path: &Path) -> AppResult<EnvironmentManifest> {
    parse_manifest(
        &read(path, "cannot read environment manifest")?,
        &path.display().to_string(),
    )
}

/// Parse an inference appliance manifest (`inference build --manifest`).
pub fn parse_inference_manifest(
    text: &str,
    origin: &str,
) -> AppResult<scwc_application::inference_build::InferenceManifest> {
    toml::from_str(text).map_err(|e| AppError::usage(format!("{origin}: {}", e.message())))
}

pub fn load_inference_manifest(
    path: &Path,
) -> AppResult<scwc_application::inference_build::InferenceManifest> {
    parse_inference_manifest(
        &read(path, "cannot read inference manifest")?,
        &path.display().to_string(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use scwc_domain::CostPolicy;

    const CONFIG: &str = include_str!("../../../config.example.toml");
    const NEMOTRON: &str = include_str!("../../../environments/nemotron.example.toml");

    fn filled(config: &str) -> String {
        config
            .replace(
                "<organization-uuid>",
                "11111111-1111-1111-1111-111111111111",
            )
            .replace("<project-uuid>", "22222222-2222-2222-2222-222222222222")
    }

    #[test]
    fn example_config_is_rejected_until_placeholders_are_filled() {
        let err = parse_config(CONFIG, "config.example.toml").unwrap_err();
        assert!(err.message.contains("placeholder"), "{}", err.message);
        let cfg = parse_config(&filled(CONFIG), "config.example.toml").unwrap();
        let p = cfg.profile(None).unwrap();
        assert_eq!(p.zone.as_str(), "fr-par-2");
        assert_eq!(cfg.timeouts.api_call_secs, 30);
        assert_eq!(cfg.timeouts.startup_secs, 1200);
        assert_eq!(cfg.timeouts.cleanup_secs, 600);
    }

    #[test]
    fn example_nemotron_manifest_carries_the_reference_values() {
        let m = parse_manifest(NEMOTRON, "nemotron.example.toml").unwrap();
        let env = m.to_revision(1, &CostPolicy::default()).unwrap();
        assert_eq!(env.zone.as_str(), "fr-par-2");
        assert_eq!(
            env.fixed_snapshot().unwrap().as_str(),
            "1b552e81-401d-4c15-b0b2-3c89e2d46c28"
        );
        let order: Vec<&str> = env
            .candidates
            .iter()
            .map(|c| c.commercial_type.as_str())
            .collect();
        assert_eq!(order, ["L40S-1-48G", "L40S-2-48G", "H100-1-80G"]);
        assert!(env.candidates[2].requires_inference_check);
        assert!(env.candidates[1].note.is_some());
        let chat = env.chat.as_ref().unwrap();
        assert_eq!(chat.model, "nemotron-3-nano-30b-a3b-q4-k-m");
        assert_eq!(chat.max_tokens, 4096);
        assert!((chat.temperature - 0.7).abs() < 1e-9);
        assert!(chat.allow_plain_http);
        assert!(chat.api_key_ref.is_some());
        let ep = env.chat_endpoint().unwrap();
        assert_eq!((ep.port, ep.base_path.as_str()), (8330, "/v1"));
        assert!(env.health.models_probe);
        assert!(env.health.smoke_test.is_some());
        assert_eq!(env.exit_policy, scwc_domain::ExitPolicy::KeepRunning);
    }

    #[test]
    fn unknown_keys_are_rejected() {
        let text = format!("{}\nsurprise = true\n", filled(CONFIG));
        assert!(parse_config(&text, "x").is_err());
        let text = NEMOTRON.replace("[chat]", "[chat]\ntypo_key = 1");
        assert!(parse_manifest(&text, "x").is_err());
    }

    #[test]
    fn home_expansion_is_the_only_expansion() {
        assert_eq!(expand_home("/abs/x").unwrap(), PathBuf::from("/abs/x"));
        assert_eq!(expand_home("$HOME/x").unwrap(), PathBuf::from("$HOME/x"));
        if std::env::var_os("HOME").is_some() {
            assert!(expand_home("~/x").unwrap().is_absolute());
        }
    }
}
