#!/usr/bin/env bash
# Show the size of build data in this checkout. Removes nothing.
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
cache_dir="$repo_root/build/cache/flatpak"
tmp_dir="$repo_root/build/work/flatpak"

usage() {
    cat <<'EOF'
Usage: scripts/prune-steamos-flatpak-cache.sh

Reports the persistent Flatpak development cache used by framegen-vulkan's SteamOS
development commands. It removes nothing.

Options:
  -h, --help  Show this help.

Without the cache, later builds download the Flatpak SDK dependencies again.
EOF
}

while (($#)); do
    case "$1" in
        -h|--help)
            usage
            exit 0
            ;;
        *)
            echo "Unknown option: $1" >&2
            usage >&2
            exit 2
            ;;
    esac
    shift
done

report_dir() {
    local label="$1"
    local path="$2"

    if [[ -e "$path" ]]; then
        printf '%s: ' "$label"
        du -sh "$path"
    else
        printf '%s: not present\n' "$label"
    fi
}

echo "Flatpak development cache for: $repo_root"
report_dir "Download cache" "$cache_dir"
report_dir "Temporary staging" "$tmp_dir"

printf '\nNothing is removed. If you no longer need them, delete these folders yourself:\n'
for path in "$cache_dir" "$tmp_dir"; do
    [[ ! -e "$path" ]] || printf '  %s\n' "$path"
done
