#!/usr/bin/env bash
# Build and install (or upgrade) tracti on another machine.
#
#   scripts/deploy.sh HOST
#
#   HOST     ssh destination, e.g. you@box2
#
# Ships the committed tree (git archive HEAD) to ~/.cache/tracti-src on HOST and
# runs `cargo install --locked --path crates/tracti` there. Nothing runs in the
# background afterwards: other machines pull HOST's usage by running
# `tracti sync export` there over SSH (see [[peers]] in docs/config.example.toml).
# Needs ssh access and a Rust toolchain (cargo) on HOST.
set -euo pipefail

usage() {
  sed -n '2,12p' "$0" | sed 's/^# \{0,1\}//' >&2
  exit 2
}

[[ $# -eq 1 ]] || usage
host=$1

cd "$(git rev-parse --show-toplevel)"
if [[ -n $(git status --porcelain --untracked-files=no) ]]; then
  echo "deploy: warning: uncommitted changes are not deployed (only HEAD is)" >&2
fi
rev=$(git rev-parse --short HEAD)

# Run the POSIX sh script on stdin on HOST, under the user's login shell so
# that PATH is set up as in a terminal (cargo on Linux and macOS alike).
remote() {
  ssh "$host" 'exec "$SHELL" -lc "exec sh -s"'
}

echo "==> checking $host"
remote <<'EOF'
export PATH="$HOME/.cargo/bin:$PATH"
if ! command -v cargo >/dev/null 2>&1; then
  echo "deploy: cargo not found on $(hostname) (not on the login shell's PATH)." >&2
  echo "deploy: install Rust there first: https://rustup.rs" >&2
  exit 1
fi
EOF

echo "==> copying $rev to $host:~/.cache/tracti-src"
git archive --format=tar HEAD |
  ssh "$host" 'rm -rf ~/.cache/tracti-src && mkdir -p ~/.cache/tracti-src && tar -xf - -C ~/.cache/tracti-src'

echo "==> building and installing tracti on $host"
remote <<'EOF'
set -eu
export PATH="$HOME/.cargo/bin:$PATH"
cd "$HOME/.cache/tracti-src"
cargo install --locked --path crates/tracti
tracti --version
EOF
