#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"
GENERATED_DIR=admin-ui/src/api/generated

mkdir -p "$GENERATED_DIR"
# The exporter replaces files in place. Lock the stable directory inode until
# the shell exits, including any rollback in the EXIT trap.
exec 9<"$GENERATED_DIR"
if command -v flock >/dev/null 2>&1; then
  flock -x 9
elif command -v python3 >/dev/null 2>&1; then
  python3 -c 'import fcntl; fcntl.flock(9, fcntl.LOCK_EX)'
else
  echo "Binding export requires flock or Python 3 for exclusive access" >&2
  exit 1
fi

shopt -s nullglob dotglob
originals=("$GENERATED_DIR"/*.ts)
backup_dir="$(mktemp -d)"
backup_ready=0

restore_bindings() {
  mkdir -p "$GENERATED_DIR" || return 1
  rm -f -- "$GENERATED_DIR"/*.ts || return 1
  if (( ${#originals[@]} )); then
    cp -pP -- "$backup_dir"/*.ts "$GENERATED_DIR/"
  fi
}

cleanup() {
  local status=$?
  if (( status != 0 && backup_ready )); then
    if ! restore_bindings; then
      echo "Could not restore generated bindings. Backup retained in $backup_dir" >&2
      exit "$status"
    fi
  fi
  rm -rf -- "$backup_dir"
  exit "$status"
}
trap cleanup EXIT
trap 'exit 129' HUP
trap 'exit 130' INT
trap 'exit 143' TERM

# Only roll back after a complete snapshot. The exporter also clears this directory.
if (( ${#originals[@]} )); then
  cp -pP -- "${originals[@]}" "$backup_dir/"
fi
backup_ready=1

# A filter matching zero tests succeeds, so only count files from this run.
rm -f -- "$GENERATED_DIR"/*.ts
cargo test --package emby-dto --features ts-bindings --locked "$@" admin::export_bindings -- --exact

if [[ ! -f "$GENERATED_DIR/index.ts" || ! -s "$GENERATED_DIR/index.ts" ]]; then
  echo "Missing or empty $GENERATED_DIR/index.ts" >&2
  exit 1
fi

files=("$GENERATED_DIR"/*.ts)
if (( ${#files[@]} < 2 )); then
  echo "No DTOs generated in $GENERATED_DIR" >&2
  exit 1
fi

if grep -nw 'bigint' "${files[@]}" >&2; then
  echo "Generated API types must use number instead of bigint for JSON numbers" >&2
  exit 1
elif [[ $? -ne 1 ]]; then
  echo "Failed to check generated API types" >&2
  exit 1
fi

printf 'Generated %d TypeScript files in %s (including index.ts)\n' "${#files[@]}" "$GENERATED_DIR"
