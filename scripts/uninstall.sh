#!/bin/sh
# Remove the scaleway-client binary.
#
# This script never deletes cloud resources, never deletes configuration,
# and never deletes the state database. Deleting the state database while
# deployments are open would hide resources that still bill.
set -eu

PREFIX="${PREFIX:-$HOME/.local}"
BIN="$PREFIX/bin/scaleway-client"
CONFIG_DIR="${XDG_CONFIG_HOME:-$HOME/.config}/scaleway-client"
STATE_DIR="${XDG_STATE_HOME:-$HOME/.local/state}/scaleway-client"

if [ -x "$BIN" ] && [ -e "$CONFIG_DIR/config.toml" ]; then
    echo "Before uninstalling, check that nothing is left running:"
    echo "  $BIN cleanup --dry-run"
    echo "  $BIN instance status"
    echo "  $BIN state backup <file>     # keep a copy of the catalog"
    if [ "${1:-}" != "--yes" ]; then
        echo "Re-run with --yes to remove the binary."
        exit 1
    fi
fi

rm -f "$BIN"
echo "removed $BIN"
echo "kept configuration: $CONFIG_DIR"
echo "kept state:         $STATE_DIR"
echo "Cloud resources are untouched. Remove the two directories by hand once"
echo "you are sure no deployment is open. Secrets in the OS keyring are yours to remove."
