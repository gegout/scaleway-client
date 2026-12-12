#!/bin/sh
# Install scaleway-client for the current user.
#
#   scripts/install.sh [--agent NAME] [--skills all|none|LIST]
#
# - builds the release binary with locked dependencies;
# - copies it to ${PREFIX:-$HOME/.local}/bin;
# - creates the configuration directory and, only if no configuration
#   exists yet, places the example there as config.toml.example;
# - with --agent NAME, and only then, runs
#   `scaleway-client agent install --agent NAME`, which registers the local
#   MCP server with that agent and copies the skills (--skills, default all).
#
# Running it again is safe: the binary is replaced, an existing
# configuration is kept, and `agent install` changes nothing that is
# already in place. It never uses sudo, never touches ~/.config/scw, never
# starts the supervisor and never contacts Scaleway.
set -eu

usage() {
    cat <<'EOF'
Usage: scripts/install.sh [--agent NAME] [--skills all|none|LIST]

  --agent NAME    After installing, register the local MCP server and the
                  skills with this agent: claude, codex, opencode,
                  antigravity or generic. Without it no agent is touched.
  --skills VALUE  Skills to copy for --agent: all (default), none, or a
                  comma-separated list of skill names.
  --help          Show this text.

Environment: PREFIX (default ~/.local), XDG_CONFIG_HOME.
EOF
}

AGENT=""
SKILLS="all"
while [ "$#" -gt 0 ]; do
    case "$1" in
        --agent)
            [ "$#" -ge 2 ] || { echo "--agent needs a name" >&2; exit 2; }
            AGENT="$2"
            shift 2
            ;;
        --agent=*)
            AGENT="${1#--agent=}"
            shift
            ;;
        --skills)
            [ "$#" -ge 2 ] || { echo "--skills needs a value" >&2; exit 2; }
            SKILLS="$2"
            shift 2
            ;;
        --skills=*)
            SKILLS="${1#--skills=}"
            shift
            ;;
        -h | --help)
            usage
            exit 0
            ;;
        *)
            echo "unknown argument: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
done

PREFIX="${PREFIX:-$HOME/.local}"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/scaleway-client"
ROOT="$(cd "$(dirname "$0")/.." && pwd)"
BIN="$PREFIX/bin/scaleway-client"

cd "$ROOT"
cargo build --locked --release

mkdir -p "$PREFIX/bin"
install -m 0755 target/release/scaleway-client "$BIN"
echo "installed $BIN"

mkdir -p "$CONFIG_DIR"
chmod 700 "$CONFIG_DIR"
if [ -e "$CONFIG_DIR/config.toml" ]; then
    echo "kept existing $CONFIG_DIR/config.toml"
else
    if [ ! -e "$CONFIG_DIR/config.toml.example" ]; then
        install -m 0600 config.example.toml "$CONFIG_DIR/config.toml.example"
    fi
    echo "no configuration yet: copy $CONFIG_DIR/config.toml.example to config.toml and fill it in"
fi

if [ -n "$AGENT" ]; then
    # Idempotent: keeps unrelated settings and backs up any file it changes.
    "$BIN" agent install --agent "$AGENT" --skills "$SKILLS" --binary "$BIN"
else
    echo "no agent was configured. On request: $BIN agent install --agent <claude|codex|opencode|antigravity|generic>"
fi

echo "next: scaleway-client config validate"
echo "the budget supervisor is never started implicitly: scaleway-client supervisor install"
