#!/bin/bash
# Usage: bash docker/prepare-fonts.sh OUTPUT [CACHE]
# Publish only verified manifest entries. Never expose the cache as a context.
set -euo pipefail
manifest="$(dirname "$0")/fonts.sha256"
output="${1:?missing output directory}"
cache="${2:-}"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

matches() {
    [[ -f "$1" ]] && printf '%s  %s\n' "$2" "$1" | sha256sum --check --status
}

download() {
    # Leaving --retry-delay unset gives curl exponential backoff (1s, 2s, 4s, ...).
    # Fail over quickly from the mirror, allow a longer window on the origin.
    curl -fsSL --retry "${3:-8}" --retry-all-errors --retry-max-time 600 \
        --connect-timeout 15 --max-time 120 "$1" -o "$2"
}

fetch_asset() {
    local spec="$1" path="$2" digest="$3" destination="$4"
    local url="${spec%%#*}" member="$path" archive mirror
    if [[ "$url" == *.zip ]]; then
        # A release archive may supply both a font and its license.
        archive="$tmp/$(printf '%s' "$url" | sha256sum | cut -d' ' -f1).zip"
        if [[ ! -f "$archive" ]]; then
            download "$url" "$archive"
        fi
        if [[ "$spec" == *#* ]]; then
            member="${spec#*#}"
        fi
        unzip -p "$archive" "$member" > "$destination"
    elif [[ "$url" =~ ^https://raw\.githubusercontent\.com/([^/]+/[^/]+)/([^/]+)/(.+)$ ]]; then
        mirror="https://cdn.jsdelivr.net/gh/${BASH_REMATCH[1]}@${BASH_REMATCH[2]}/${BASH_REMATCH[3]}"
        if download "$mirror" "$destination" 2 && matches "$destination" "$digest"; then
            return
        fi
        echo "Mirror unavailable or invalid for $path, trying origin" >&2
        download "$url" "$destination"
    else
        download "$url" "$destination"
    fi
    if ! matches "$destination" "$digest"; then
        echo "SHA-256 mismatch for $path" >&2
        exit 1
    fi
}

while read -r digest path spec; do
    if [[ ! "$digest" =~ ^[0-9a-f]{64}$ || ! "$path" =~ ^(licenses/)?[a-zA-Z0-9_-]+\.(otf|ttf|txt)$ || "$spec" != https://* ]]; then
        echo "Invalid font manifest entry for $path" >&2
        exit 1
    fi
    if [[ -n "$cache" ]] && matches "$cache/$path" "$digest"; then
        install -Dm 644 "$cache/$path" "$output/$path"
        continue
    fi
    echo "Fetching $path"
    fetch_asset "$spec" "$path" "$digest" "$tmp/download"
    install -Dm 644 "$tmp/download" "$output/$path"
    if [[ -n "$cache" ]]; then
        install -Dm 644 "$tmp/download" "$cache/$path"
    fi
done < "$manifest"
