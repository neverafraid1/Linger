#!/bin/bash
# Usage: bash docker/prepare-fonts.sh OUTPUT [CACHE]
# Only SHA-256-verified files from the manifest enter the build context.
set -euo pipefail
manifest="$(dirname "$0")/fonts.sha256"
output="${1:?missing output directory}"
cache="${2:-}"
mkdir -p "$output/licenses"
tmp="$(mktemp -d)"
mkdir -p "$tmp/zips"
trap 'rm -rf "$tmp"' EXIT

matches() {
    [[ -f "$1" ]] && printf '%s  %s\n' "$2" "$1" | sha256sum --check --status
}

fetch_url() {
    curl -fsSL --retry 4 --retry-all-errors --retry-max-time 120 \
        --connect-timeout 15 --max-time 120 "$1" -o "$2"
}

while read -r digest path spec; do
    [[ "$digest" =~ ^[0-9a-f]{64}$ && "$spec" == https://* ]]
    if [[ -n "$cache" ]] && matches "$cache/$path" "$digest"; then
        install -m 644 "$cache/$path" "$output/$path"
        continue
    fi

    base_url="${spec%%#*}"
    zip_member="$path"
    if [[ "$spec" == *#* ]]; then
        zip_member="${spec#*#}"
    fi

    # Prefer immutable multi-CDN mirror ahead of raw.githubusercontent.com,
    # whose Git packfile backend frequently returns HTTP 503 on large monorepos
    # (google/fonts, notofonts/noto-cjk). Every response is SHA-256 verified.
    candidates=()
    if [[ "$base_url" =~ ^https://raw\.githubusercontent\.com/([^/]+)/([^/]+)/([^/]+)/(.+)$ ]]; then
        candidates+=("https://cdn.jsdelivr.net/gh/${BASH_REMATCH[1]}/${BASH_REMATCH[2]}@${BASH_REMATCH[3]}/${BASH_REMATCH[4]}")
    fi
    candidates+=("$base_url")

    echo "Fetching $path"
    rm -f "$tmp/download"
    if [[ "$base_url" == *.zip ]]; then
        zip_key="$(printf '%s' "$base_url" | sha256sum | awk '{print $1}')"
        zip_file="$tmp/zips/$zip_key.zip"
        if [[ ! -s "$zip_file" ]]; then
            zip_ok=0
            for candidate in "${candidates[@]}"; do
                if fetch_url "$candidate" "$zip_file.part"; then
                    mv "$zip_file.part" "$zip_file"
                    zip_ok=1
                    break
                fi
                echo "Retrying $path via fallback origin..." >&2
            done
            if (( ! zip_ok )); then
                echo "Failed to download archive for $path" >&2
                exit 1
            fi
        fi
        unzip -p "$zip_file" "$zip_member" > "$tmp/download"
        if ! matches "$tmp/download" "$digest"; then
            rm -f "$zip_file"
            echo "SHA-256 mismatch for $path" >&2
            exit 1
        fi
    else
        fetched=0
        for candidate in "${candidates[@]}"; do
            if fetch_url "$candidate" "$tmp/download" && matches "$tmp/download" "$digest"; then
                fetched=1
                break
            fi
            echo "Retrying $path via fallback origin..." >&2
        done
        if (( ! fetched )); then
            echo "Failed to fetch or verify SHA-256 for $path" >&2
            exit 1
        fi
    fi

    install -m 644 "$tmp/download" "$output/$path"
    if [[ -n "$cache" ]]; then
        install -Dm 644 "$tmp/download" "$cache/$path"
    fi
done < "$manifest"
