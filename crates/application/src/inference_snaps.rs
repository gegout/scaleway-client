//! The Canonical inference snaps this client knows by name.
//!
//! Source: the inference snaps documentation,
//! <https://documentation.ubuntu.com/inference-snaps/reference/snaps/> (the
//! list of snaps) and
//! <https://documentation.ubuntu.com/inference-snaps/reference/network-ports/>
//! (the port registry), as read on 13 December 2026.
//!
//! Only what those pages state is recorded here: the snap name, its title
//! and its two reserved ports. The first port is the one the snap's API
//! listens on; the documentation reserves the second for future use.
//! Engines and model identifiers are not listed by the documentation: it
//! says to read them from the installed snap (`list-engines`, `status`,
//! `GET /v1/models`), which is what the `inference-snap-appliance` recipe
//! does. Nothing about a snap is guessed here.

/// One documented inference snap.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SnapInfo {
    /// Name in the Snap Store.
    pub name: &'static str,
    pub title: &'static str,
    /// Port of the snap's OpenAI-compatible API.
    pub api_port: u16,
    /// Second reserved port. Kept closed to the outside.
    pub reserved_port: u16,
    /// False for a snap that does not serve chat completions (embeddings,
    /// speech recognition). The appliance validation is a chat completion,
    /// so such a snap is refused instead of being half validated.
    pub chat: bool,
}

const fn snap(name: &'static str, title: &'static str, api_port: u16) -> SnapInfo {
    SnapInfo {
        name,
        title,
        api_port,
        reserved_port: api_port + 1,
        chat: true,
    }
}

const fn not_chat(info: SnapInfo) -> SnapInfo {
    SnapInfo {
        chat: false,
        ..info
    }
}

/// The port registry, in its documented order.
pub const SNAPS: [SnapInfo; 25] = [
    snap("deepseek-r1", "DeepSeek R1", 8324),
    snap("qwen-vl", "Qwen 2.5 VL", 8326),
    snap("gemma3", "Gemma3", 8328),
    snap("nemotron-3-nano", "Nemotron 3 Nano", 8330),
    snap("nemotron-3-super", "Nemotron 3 Super", 8332),
    snap("nemotron-3-nano-omni", "Nemotron 3 Nano Omni", 8334),
    snap("gemma4", "Gemma4", 8336),
    snap("qwen3", "Qwen 3", 8338),
    snap("qwen3-coder", "Qwen 3 Coder", 8340),
    snap("qwen3-6", "Qwen 3.6", 8342),
    snap("smollm2", "SmolLM2", 8344),
    snap("nemotron-3-5-lightning", "Nemotron 3.5 Lightning", 8346),
    not_chat(snap("nomic-embed-text-v1-5", "Nomic Embed Text v1.5", 8348)),
    not_chat(snap("whisper-asr", "Whisper ASR", 8350)),
    snap("qwen3-5", "Qwen 3.5", 8352),
    snap("glm-4-7-flash", "GLM 4.7 Flash", 8354),
    snap("qwen3-8", "Qwen 3.8", 8356),
    snap("glm-ocr", "GLM-OCR", 8358),
    snap("phi4", "Phi 4", 8360),
    snap("mimo-v2-6", "MiMo v2.6", 8362),
    snap("openjev", "OpenJev", 8364),
    snap("clef-flash", "Clef Flash", 8366),
    snap("nemotron-3-5-super-vl", "Nemotron 3.5 Super VL", 8368),
    snap("nemotron-3-5-bolt", "Nemotron 3.5 Bolt", 8370),
    snap("qwen4", "Qwen 4", 8374),
];

/// The documented snap of that name.
pub fn lookup(name: &str) -> Option<&'static SnapInfo> {
    SNAPS.iter().find(|s| s.name == name)
}

/// Every known snap name, for an error message.
pub fn names() -> Vec<&'static str> {
    SNAPS.iter().map(|s| s.name).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn names_and_ports_are_unique_and_paired() {
        let mut names: Vec<_> = SNAPS.iter().map(|s| s.name).collect();
        names.sort_unstable();
        names.dedup();
        assert_eq!(names.len(), SNAPS.len());
        let mut ports: Vec<u16> = SNAPS
            .iter()
            .flat_map(|s| [s.api_port, s.reserved_port])
            .collect();
        ports.sort_unstable();
        ports.dedup();
        assert_eq!(ports.len(), SNAPS.len() * 2);
        for s in &SNAPS {
            assert_eq!(s.api_port % 2, 0, "{}", s.name);
            assert_eq!(s.reserved_port, s.api_port + 1);
        }
    }

    #[test]
    fn documented_examples() {
        let nano = lookup("nemotron-3-nano").unwrap();
        assert_eq!((nano.api_port, nano.reserved_port), (8330, 8331));
        assert_eq!(lookup("qwen3-6").unwrap().api_port, 8342);
        assert_eq!(lookup("smollm2").unwrap().api_port, 8344);
        assert!(!lookup("whisper-asr").unwrap().chat);
        assert!(lookup("not-a-snap").is_none());
    }
}
