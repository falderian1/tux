#!/usr/bin/env bash
# Quality gates for tux (fast tier by default; pass --full for tmux e2e + PTY).
set -euo pipefail

mode="${1:-fast}"
export TERM=xterm-256color
export LANG=C.UTF-8
export TZ=UTC
export INSTA_UPDATE=no

cargo fmt --check
cargo clippy --offline --all-targets -- -D warnings
cargo test --offline --lib --bin tux --test integration --test tui

if [ "$mode" = "--full" ] || [ "$mode" = "full" ]; then
  cargo test --offline --test pty -- --test-threads=1
  cargo test --offline --test tui_e2e
fi
