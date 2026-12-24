#!/usr/bin/env bash
set -euo pipefail

SCRIPT_DIR="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="$(cd -- "$SCRIPT_DIR/.." && pwd)"
cd "$REPO_ROOT"
GENERATED_DIR=admin-ui/src/api/generated

# A filter matching zero tests succeeds, so only count files from this run.
mkdir -p "$GENERATED_DIR"
rm -f "$GENERATED_DIR"/*.ts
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
