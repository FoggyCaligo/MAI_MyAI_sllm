#!/usr/bin/env bash
set -Eeuo pipefail
mai_script_dir="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)"
mai_repo_root="$(cd -- "$mai_script_dir/.." && pwd -P)"
mai_action="${1:-start}"
if (( $# )); then shift; fi
mai_stage=
mai_suffix=
case "$(uname -s)" in MINGW*|MSYS*|CYGWIN*) mai_suffix=.exe;; esac
mai_cleanup() { if [[ -n "$mai_stage" ]]; then rm -rf -- "$mai_stage"; fi; }
trap mai_cleanup EXIT
case "$mai_action" in
  restart|update|stop|status)
    [[ -f "$mai_repo_root/MAI_MEMORY/rust-manager.command" ]] || { echo 'Native manager가 실행 중이 아닙니다. start로 실행하세요.' >&2; exit 1; }
    mai_active_manager="$(cat -- "$mai_repo_root/MAI_MEMORY/rust-manager.command")"
    mai_stage="$(mktemp -d "${TMPDIR:-/tmp}/mai-control-XXXXXXXX")"
    cp -- "$mai_active_manager" "$mai_stage/mai-manager$mai_suffix"
    mai_options=()
    if [[ "$mai_action" == update ]]; then mai_action=restart; mai_options=(--update); fi
    "$mai_stage/mai-manager$mai_suffix" "$mai_action" --root "$mai_repo_root" "${mai_options[@]}" "$@"
    ;;
  start)
    command -v cargo >/dev/null || { echo 'Rust cargo가 필요합니다.' >&2; exit 127; }
    cargo build --release --locked --manifest-path "$mai_script_dir/Cargo.toml" -p mai-web --bins
    mai_options=()
    if [[ "${1:-}" == --external-llama ]]; then mai_options=(--external-llama); shift; fi
    mai_resume=()
    while true; do
      mai_stage="$(mktemp -d "${TMPDIR:-/tmp}/mai-supervisor-XXXXXXXX")"
      cargo run --quiet --release --locked --manifest-path "$mai_script_dir/Cargo.toml" -p mai-web --bin mai-manager -- stage --root "$mai_repo_root" --directory "$mai_stage"
      if "$mai_stage/mai-manager$mai_suffix" supervise --root "$mai_repo_root" "${mai_options[@]}" "${mai_resume[@]}" "$@"; then mai_code=0; else mai_code=$?; fi
      mai_cleanup; mai_stage=
      if (( mai_code != 75 )); then exit "$mai_code"; fi
      mai_resume=(--resume)
    done
    ;;
  install|install-model|resolve-runtime|update-runtime)
    exec cargo run --release --locked --manifest-path "$mai_script_dir/Cargo.toml" -p mai-web --bin mai-manager -- "$mai_action" --root "$mai_repo_root" "$@"
    ;;
  check|init-memory)
    command -v cargo >/dev/null || { echo 'Rust cargo가 필요합니다.' >&2; exit 127; }
    exec cargo run --release --locked --manifest-path "$mai_script_dir/Cargo.toml" -p mai-web --bin mai-web -- --root "$mai_repo_root" "--$mai_action" "$@"
    ;;
  test)
    exec cargo test --workspace --locked --manifest-path "$mai_script_dir/Cargo.toml" "$@"
    ;;
  *) echo '사용법: ./rust/mai.sh start [--external-llama] | restart | update | stop | status | install [--model ornith|gemma] | install-model | resolve-runtime | update-runtime | check | init-memory | test' >&2; exit 2 ;;
esac
