#!/bin/sh
set -eu
server= session= key=
while [ "$#" -gt 0 ]; do
  case "$1" in
    --server) server=$2;; --session) session=$2;; --key) key=$2;; *) echo 'Unknown worker argument' >&2; exit 2;;
  esac
  shift 2
done
case "$server" in https://*) ;; *) echo 'HTTPS server required' >&2; exit 2;; esac
[ -n "$session" ] && [ -n "$key" ] || { echo 'Worker credentials missing' >&2; exit 2; }
folder=$(mktemp -d)
trap 'rm -rf "$folder"' EXIT HUP INT TERM
curl --fail --silent --show-error --proto '=https' --header "X-MAI-Agent-Secret: $key" "$server/remote/agent/$session/binary/linux" -o "$folder/mai-worker"
chmod 700 "$folder/mai-worker"
export MAI_REMOTE_SERVER="$server" MAI_REMOTE_SESSION="$session" MAI_REMOTE_KEY="$key"
export MAI_CLIENT_WORKSPACE_ROOT="${MAI_CLIENT_WORKSPACE_ROOT:-$PWD}"
"$folder/mai-worker"
