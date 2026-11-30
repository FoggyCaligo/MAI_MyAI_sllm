#!/usr/bin/env bash
set -Eeuo pipefail
mai_repo_root="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
mai_action="${1:-start}"
if (( $# )); then shift; fi
command -v cargo >/dev/null || { echo 'Rust cargo가 필요합니다. Rust 설치 후 다시 실행하세요.' >&2; exit 127; }
case "$mai_action" in
  start)
    cargo build --release --locked --manifest-path "$mai_repo_root/rust/Cargo.toml" -p mai-web --bins
    mai_mode=(--manage-llama)
    if [[ "${1:-}" == --external-llama ]]; then mai_mode=(); shift; fi
    exec cargo run --release --locked --manifest-path "$mai_repo_root/rust/Cargo.toml" -p mai-web -- --root "$mai_repo_root" "${mai_mode[@]}" "$@"
    ;;
  check)
    exec cargo run --release --locked --manifest-path "$mai_repo_root/rust/Cargo.toml" -p mai-web -- --root "$mai_repo_root" --check "$@"
    ;;
  init-memory)
    exec cargo run --release --locked --manifest-path "$mai_repo_root/rust/Cargo.toml" -p mai-web -- --root "$mai_repo_root" --init-memory "$@"
    ;;
  test)
    exec cargo test --workspace --locked --manifest-path "$mai_repo_root/rust/Cargo.toml" "$@"
    ;;
  *) echo '사용법: ./mai.sh start [--external-llama] | check | init-memory | test' >&2; exit 2 ;;
esac
