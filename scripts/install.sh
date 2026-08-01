#!/bin/sh
set -eu

source_url=https://github.com/bebiksior/codex-automations/archive/refs/tags/v0.2.0.tar.gz
project_dir=

case $0 in
    */*)
        candidate_dir=$(CDPATH='' cd -- "$(dirname -- "$0")/.." && pwd)
        if [ -f "$candidate_dir/Cargo.toml" ] &&
            grep -q '^name = "codex-automations"$' "$candidate_dir/Cargo.toml"; then
            project_dir=$candidate_dir
        fi
        ;;
esac

if [ "$(uname -s)" != "Linux" ]; then
    echo "error: codex-automations supports Linux with systemd user services" >&2
    exit 1
fi

require_command() {
    command_name=$1
    if ! command -v "$command_name" >/dev/null 2>&1; then
        echo "error: required command '$command_name' was not found in PATH" >&2
        exit 1
    fi
}

for command_name in cargo codex git systemctl systemd-run; do
    require_command "$command_name"
done
if [ -z "$project_dir" ]; then
    require_command curl
    require_command tar
fi

echo "Installing codex-automations..."
if [ -n "$project_dir" ]; then
    cargo install --locked --force --path "$project_dir"
else
    source_dir=$(mktemp -d "${TMPDIR:-/tmp}/codex-automations.XXXXXX")
    cleanup() {
        rm -rf -- "$source_dir"
    }
    trap cleanup 0 1 2 15

    mkdir "$source_dir/source"
    curl --proto '=https' --tlsv1.2 -fsSL \
        --output "$source_dir/source.tar.gz" "$source_url"
    tar -xzf "$source_dir/source.tar.gz" \
        --strip-components=1 -C "$source_dir/source"
    cargo install --locked --force --path "$source_dir/source"

    cleanup
    trap - 0 1 2 15
fi

cargo_root=${CARGO_INSTALL_ROOT:-${CARGO_HOME:-$HOME/.cargo}}
automation_bin=$cargo_root/bin/codex-automations
if [ ! -x "$automation_bin" ] && command -v codex-automations >/dev/null 2>&1; then
    automation_bin=$(command -v codex-automations)
fi

if [ ! -x "$automation_bin" ]; then
    echo "error: cargo completed but codex-automations was not found" >&2
    exit 1
fi

exec "$automation_bin" setup "$@"
