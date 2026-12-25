#!/usr/bin/env bash
set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
repo_root="$(cd "$script_dir/../../.." && pwd)"
source "$repo_root/engine/scripts/own-folder.sh"
own_folder_make work_dir "${TMPDIR:-/tmp}" fgvk-arch-package-test
export FGVK_TEST_WORK_DIR="$work_dir"
cleanup() {
    own_folder_remove "$work_dir"
}
trap cleanup EXIT

set_pkgrel() {
    python3 - "$1" "$2" <<'PY'
import re
import sys

path, value = sys.argv[1:]
with open(path, encoding="utf-8") as source_file:
    contents = source_file.read()
updated, count = re.subn(
    r"^pkgrel=.*$", f"pkgrel={value}", contents, flags=re.MULTILINE
)
if count != 1:
    raise SystemExit("expected exactly one pkgrel assignment")
with open(path, "w", encoding="utf-8") as destination_file:
    destination_file.write(updated)
PY
}

"$script_dir/check-release-pin.sh" >/dev/null
grep -Fq "'libx11'" "$script_dir/PKGBUILD"
grep -Fq 'done < framegen-vulkan-install-manifest.txt' "$script_dir/PKGBUILD"
grep -Fqx '        share/doc/framegen-vulkan/COPYRIGHT.md' "$script_dir/PKGBUILD"
grep -Fqx '        share/doc/framegen-vulkan/LICENSE' "$script_dir/PKGBUILD"
grep -Fqx '        share/doc/framegen-vulkan/themes/example.toml' "$script_dir/PKGBUILD"
grep -Fq 'sudo pacman -S --needed base-devel' \
    "$script_dir/verify-release-package.sh"
grep -Fq 'command -v makepkg >/dev/null 2>&1 || ! command -v fakeroot' \
    "$script_dir/verify-release-package.sh"
grep -Fq "own_folder_remove \"\$work_dir\"; rm -f -- \"\$output_tmp\"' EXIT" \
    "$script_dir/verify-release-package.sh"
bash -n "$script_dir/verify-release-package.sh"
bash -n "$repo_root/engine/scripts/package-local-release.sh"

fake_tools="$work_dir/fake-tools"
mkdir -p "$fake_tools"
cat > "$fake_tools/makepkg" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
[[ "$*" == "--nodeps --cleanbuild --noconfirm" ]]
[[ -f "framegen-vulkan-v${FGVK_TEST_PKGVER}-linux.tar.xz" ]]
package_root="$(mktemp -d "$FGVK_TEST_WORK_DIR/fake-package.XXXXXX")"
mkdir -p \
    "$package_root/usr/bin" \
    "$package_root/usr/libexec/framegen-vulkan" \
    "$package_root/usr/lib" \
    "$package_root/usr/lib32" \
    "$package_root/usr/share/doc/framegen-vulkan-bin"
touch \
    "$package_root/usr/bin/fgvk" \
    "$package_root/usr/libexec/framegen-vulkan/fgvk-cli" \
    "$package_root/usr/libexec/framegen-vulkan/fgvk-launch" \
    "$package_root/usr/lib/libfgvk-render.so" \
    "$package_root/usr/lib32/libfgvk-render.so"
for binary_path in \
    usr/bin/fgvk \
    usr/libexec/framegen-vulkan/fgvk-cli \
    usr/lib/libfgvk-render.so \
    usr/lib32/libfgvk-render.so; do
    printf '\177ELF' > "$package_root/$binary_path"
done
if [[ "${FGVK_TEST_ADD_NEW_ELF:-0}" == 1 ]]; then
    printf '\177ELF' > "$package_root/usr/lib/libfuture.so"
fi
if [[ "${FGVK_TEST_ADD_UNREVIEWED_SHARED_ELF:-0}" == 1 ]]; then
    mkdir -p "$package_root/usr/share/framegen-vulkan"
    printf '\177ELF' > "$package_root/usr/share/framegen-vulkan/libfuture.so"
fi
printf '%s\n' install-script > "$package_root/.INSTALL"
printf '%s\n' \
    'pkgname = framegen-vulkan-bin' \
    "pkgver = ${FGVK_TEST_PACKAGE_VERSION_OVERRIDE:-${FGVK_TEST_PKGVER}-${FGVK_TEST_PKGREL}}" \
    'arch = x86_64' \
    'depend = glibc' \
    'depend = gcc-libs' \
    'depend = lib32-gcc-libs' \
    > "$package_root/.PKGINFO"
if [[ "${FGVK_TEST_OMIT_LIB32_GLIBC:-0}" != 1 ]]; then
    printf '%s\n' 'depend = lib32-glibc' >> "$package_root/.PKGINFO"
fi
printf '%s\n' "${FGVK_TEST_RENDERER_VERSION_OVERRIDE:-$FGVK_TEST_PKGVER}" \
    > "$package_root/usr/share/doc/framegen-vulkan-bin/framegen-vulkan-version.txt"
tar -cf "framegen-vulkan-bin-${FGVK_TEST_PKGVER}-${FGVK_TEST_PKGREL}-x86_64.pkg.tar.zst" \
    -C "$package_root" .INSTALL .PKGINFO usr
EOF
cat > "$fake_tools/bsdtar" <<'EOF'
#!/bin/sh
exec tar "$@"
EOF
cat > "$fake_tools/readelf" <<'EOF'
#!/bin/sh
set -eu
case "$1" in
    -h)
        case "$2" in
            */lib32/*) printf '  Class:                             ELF32\n' ;;
            *) printf '  Class:                             ELF64\n' ;;
        esac ;;
    -d)
        printf ' 0x00000001 (NEEDED)             Shared library: [libc.so.6]\n'
        case "$2" in
            */lib32/*) printf ' 0x00000001 (NEEDED)             Shared library: [libgcc_s.so.1]\n' ;;
            *) printf ' 0x00000001 (NEEDED)             Shared library: [libstdc++.so.6]\n' ;;
        esac
        if [ -n "${FGVK_TEST_EXTRA_NEEDED:-}" ]; then
            printf ' 0x00000001 (NEEDED)             Shared library: [%s]\n' "$FGVK_TEST_EXTRA_NEEDED"
        fi
        case "$2" in
            */libfuture.so) printf ' 0x00000001 (NEEDED)             Shared library: [libunexpected.so.1]\n' ;;
            */libexec/framegen-vulkan/fgvk-cli)
                if [ "${FGVK_TEST_TOOLKIT_NEEDED:-0}" = 1 ]; then
                    printf ' 0x00000001 (NEEDED)             Shared library: [libsimulated-toolkit.so.1]\n'
                fi ;;
        esac ;;
    *) exit 2 ;;
esac
EOF
cat > "$fake_tools/fakeroot" <<'EOF'
#!/bin/sh
exit 0
EOF
chmod +x "$fake_tools/makepkg" "$fake_tools/bsdtar" "$fake_tools/readelf" "$fake_tools/fakeroot"
current_pkgver="$(sed -n 's/^pkgver=\(.*\)$/\1/p' "$script_dir/PKGBUILD")"
current_pkgrel="$(sed -n 's/^pkgrel=\(.*\)$/\1/p' "$script_dir/PKGBUILD")"
fake_archive="$work_dir/framegen-vulkan-v${current_pkgver}-linux.tar.xz"
touch "$fake_archive"
retained_package="$work_dir/framegen-vulkan-bin-${current_pkgver}-${current_pkgrel}-x86_64.pkg.tar.zst"
FGVK_TEST_PKGVER="$current_pkgver" \
    FGVK_TEST_PKGREL="$current_pkgrel" \
    PATH="$fake_tools:/usr/bin:/bin" \
    "$script_dir/verify-release-package.sh" \
        "$fake_archive" "$retained_package" >/dev/null
[[ -f "$retained_package" ]]
# Read the whole listing before grep -q can close the pipe and fail tar under pipefail.
tar -tf "$retained_package" > "$work_dir/retained-files"
grep -Fqx usr/bin/fgvk "$work_dir/retained-files"
grep -Fqx usr/libexec/framegen-vulkan/fgvk-launch "$work_dir/retained-files"
if FGVK_TEST_PKGVER="$current_pkgver" \
        FGVK_TEST_PKGREL="$current_pkgrel" \
        FGVK_TEST_TOOLKIT_NEEDED=1 \
        PATH="$fake_tools:/usr/bin:/bin" \
        "$script_dir/verify-release-package.sh" "$fake_archive" \
        >/dev/null 2>&1; then
    echo "Arch release package accepted an unreviewed toolkit dependency" >&2
    exit 1
fi
if FGVK_TEST_PKGVER="$current_pkgver" \
        FGVK_TEST_PKGREL="$current_pkgrel" \
        FGVK_TEST_EXTRA_NEEDED=libunexpected.so.1 \
        PATH="$fake_tools:/usr/bin:/bin" \
        "$script_dir/verify-release-package.sh" "$fake_archive" \
        >/dev/null 2>&1; then
    echo "Arch release package accepted an unreviewed ELF dependency" >&2
    exit 1
fi
if FGVK_TEST_PKGVER="$current_pkgver" \
        FGVK_TEST_PKGREL="$current_pkgrel" \
        FGVK_TEST_ADD_NEW_ELF=1 \
        PATH="$fake_tools:/usr/bin:/bin" \
        "$script_dir/verify-release-package.sh" "$fake_archive" \
        >/dev/null 2>&1; then
    echo "Arch release package skipped an added ELF file" >&2
    exit 1
fi
if FGVK_TEST_PKGVER="$current_pkgver" \
        FGVK_TEST_PKGREL="$current_pkgrel" \
        FGVK_TEST_ADD_UNREVIEWED_SHARED_ELF=1 \
        PATH="$fake_tools:/usr/bin:/bin" \
        "$script_dir/verify-release-package.sh" "$fake_archive" \
        >/dev/null 2>&1; then
    echo "Arch release package accepted an ELF file under /usr/share" >&2
    exit 1
fi
if FGVK_TEST_PKGVER="$current_pkgver" \
        FGVK_TEST_PKGREL="$current_pkgrel" \
        FGVK_TEST_OMIT_LIB32_GLIBC=1 \
        PATH="$fake_tools:/usr/bin:/bin" \
        "$script_dir/verify-release-package.sh" "$fake_archive" \
        >/dev/null 2>&1; then
    echo "Arch release package accepted a missing declared dependency" >&2
    exit 1
fi
if FGVK_TEST_PKGVER="$current_pkgver" \
        FGVK_TEST_PKGREL="$current_pkgrel" \
        PATH="$fake_tools:/usr/bin:/bin" \
        "$script_dir/verify-release-package.sh" \
        "$fake_archive" "$work_dir/wrong-package-name.pkg.tar.zst" \
        >/dev/null 2>&1; then
    echo "Arch release package verification accepted the wrong output name" >&2
    exit 1
fi
if FGVK_TEST_PKGVER="$current_pkgver" \
        FGVK_TEST_PKGREL="$current_pkgrel" \
        FGVK_TEST_PACKAGE_VERSION_OVERRIDE="${current_pkgver}-99" \
        PATH="$fake_tools:/usr/bin:/bin" \
        "$script_dir/verify-release-package.sh" "$fake_archive" \
        >/dev/null 2>&1; then
    echo "Arch release package verification accepted a stale internal package version" >&2
    exit 1
fi
if FGVK_TEST_PKGVER="$current_pkgver" \
        FGVK_TEST_PKGREL="$current_pkgrel" \
        FGVK_TEST_RENDERER_VERSION_OVERRIDE=0.0.0 \
        PATH="$fake_tools:/usr/bin:/bin" \
        "$script_dir/verify-release-package.sh" "$fake_archive" \
        >/dev/null 2>&1; then
    echo "Arch release package verification accepted a stale embedded Renderer version" >&2
    exit 1
fi
touch "$work_dir/wrong-name.tar.xz"
if PATH="$fake_tools:/usr/bin:/bin" \
        "$script_dir/verify-release-package.sh" "$work_dir/wrong-name.tar.xz" \
        >/dev/null 2>&1; then
    echo "Arch release package verification accepted the wrong archive name" >&2
    exit 1
fi

mapping_root="$work_dir/mapping"
mapping_pkgdir="$work_dir/mapping-package"
mkdir -p \
    "$mapping_root/bin" \
    "$mapping_root/libexec/framegen-vulkan" \
    "$mapping_root/share/applications" \
    "$mapping_root/share/framegen-vulkan/future"
printf '%s\n' tool > "$mapping_root/bin/future-tool"
printf '%s\n' installer > "$mapping_root/libexec/framegen-vulkan/fgvk-installer"
printf '%s\n' fgvk > "$mapping_root/bin/fgvk"
printf '%s\n' launcher > "$mapping_root/libexec/framegen-vulkan/fgvk-launch"
printf '%s\n' entry > "$mapping_root/share/applications/legacy-entry"
printf '%s\n' future > "$mapping_root/share/framegen-vulkan/future/payload.dat"
mkdir -p "$mapping_root/share/doc/framegen-vulkan"
printf '%s\n' copyright > "$mapping_root/share/doc/framegen-vulkan/COPYRIGHT.md"
printf '%s\n' gpl > "$mapping_root/share/doc/framegen-vulkan/LICENSE"
mkdir -p "$mapping_root/share/doc/framegen-vulkan/themes"
printf '%s\n' example > "$mapping_root/share/doc/framegen-vulkan/themes/example.toml"
(
    # shellcheck disable=SC1091
    . "$script_dir/PKGBUILD"
    pkgdir="$mapping_pkgdir"
    cd "$mapping_root"
    _fgvk_install_payload_file bin/future-tool
    _fgvk_install_payload_file bin/fgvk
    _fgvk_install_payload_file libexec/framegen-vulkan/fgvk-installer
    _fgvk_install_payload_file libexec/framegen-vulkan/fgvk-launch
    _fgvk_install_payload_file share/applications/legacy-entry
    _fgvk_install_payload_file share/framegen-vulkan/future/payload.dat
    _fgvk_install_payload_file share/doc/framegen-vulkan/COPYRIGHT.md
    _fgvk_install_payload_file share/doc/framegen-vulkan/LICENSE
    _fgvk_install_payload_file share/doc/framegen-vulkan/themes/example.toml
    if _fgvk_install_payload_file ../escape 2>/dev/null; then
        echo "Arch package accepted an unsafe manifest path" >&2
        exit 1
    fi
)
[[ -x "$mapping_pkgdir/usr/bin/future-tool" ]]
[[ -x "$mapping_pkgdir/usr/bin/fgvk" ]]
[[ -x "$mapping_pkgdir/usr/libexec/framegen-vulkan/fgvk-launch" ]]
[[ -f "$mapping_pkgdir/usr/share/framegen-vulkan/future/payload.dat" ]]
[[ -f "$mapping_pkgdir/usr/share/licenses/framegen-vulkan-bin/COPYRIGHT.md" ]]
[[ -f "$mapping_pkgdir/usr/share/licenses/framegen-vulkan-bin/LICENSE" ]]
[[ ! -e "$mapping_pkgdir/usr/share/doc/framegen-vulkan-bin/LICENSE" ]]
[[ -f "$mapping_pkgdir/usr/share/doc/framegen-vulkan-bin/themes/example.toml" ]]
[[ ! -e "$mapping_pkgdir/usr/libexec/framegen-vulkan/fgvk-installer" ]]
[[ ! -e "$mapping_pkgdir/usr/share/applications/legacy-entry" ]]

standalone_marker_home="$work_dir/standalone-marker-home"
mkdir -p "$standalone_marker_home/.local/lib"
printf '%s\n' standalone > \
    "$standalone_marker_home/.local/lib/libfgvk-render.so"
(
    # shellcheck disable=SC1091
    . "$script_dir/framegen-vulkan-bin.install"
    [[ "$(fgvk_renderer_bin_user_local_owner "$standalone_marker_home")" == unknown ]]
)

cp "$script_dir/PKGBUILD" "$work_dir/PKGBUILD"
python3 - "$repo_root/engine/renderer-release.json" "$work_dir/package.json" <<'PY'
import json
import sys

source, destination = sys.argv[1:]
with open(source, encoding="utf-8") as source_file:
    manifest = json.load(source_file)
version = "9.8.7"
repository = "https://github.com/example/framegen-vulkan"
tag = f"v{version}"
name = f"framegen-vulkan-v{version}-linux.tar.xz"
manifest["remote_binary"] = [{
    "name": name,
    "version": version,
    "source_repository": repository,
    "release_tag": tag,
    "url": f"{repository}/releases/download/{tag}/{name}",
    "sha256hash": "ab" * 32,
}]
with open(destination, "w", encoding="utf-8") as destination_file:
    json.dump(manifest, destination_file, indent=2)
    destination_file.write("\n")
PY

set_pkgrel "$work_dir/PKGBUILD" 42
python3 "$script_dir/sync-release-pin.py" \
    "$work_dir/package.json" "$work_dir/PKGBUILD" >/dev/null
grep -Fqx 'pkgver=9.8.7' "$work_dir/PKGBUILD"
grep -Fqx 'pkgrel=1' "$work_dir/PKGBUILD"
grep -Fqx "sha256sums=('$(printf 'ab%.0s' {1..32})')" "$work_dir/PKGBUILD"
"$script_dir/check-release-pin.sh" \
    "$work_dir/PKGBUILD" "$work_dir/package.json" >/dev/null

set_pkgrel "$work_dir/PKGBUILD" 7
python3 "$script_dir/sync-release-pin.py" \
    "$work_dir/package.json" "$work_dir/PKGBUILD" >/dev/null
grep -Fqx 'pkgrel=7' "$work_dir/PKGBUILD"

# Exercise the first public pin as well as an update to an existing pin.
printf '%s\n' '{"remote_binary":[]}' > "$work_dir/package.json"
native_archive="$work_dir/framegen-vulkan-v9.8.7-linux.tar.xz"
flatpak_archive="$work_dir/framegen-vulkan-v9.8.7-flatpak.tar.xz"
arch_package="$work_dir/framegen-vulkan-bin-9.8.7-7-x86_64.pkg.tar.zst"
node "$repo_root/engine/scripts/pin-renderer-release.mjs" \
    "$work_dir/package.json" \
    9.8.7 v9.8.7 "$(printf 'cd%.0s' {1..20})" \
    example/framegen-vulkan \
    "$native_archive" "$(printf '12%.0s' {1..32})" \
    "$flatpak_archive" "$(printf '34%.0s' {1..32})" \
    "$arch_package" "$(printf '56%.0s' {1..32})" >/dev/null
node -e '
const binary = require(process.argv[1]).remote_binary[0];
if (!binary.arch_package ||
    binary.arch_package.name !== "framegen-vulkan-bin-9.8.7-7-x86_64.pkg.tar.zst" ||
    binary.arch_package.sha256hash !== "56".repeat(32)) process.exit(1);
' "$work_dir/package.json"
node "$repo_root/engine/scripts/pin-renderer-release.mjs" \
    "$work_dir/package.json" \
    9.8.7 v9.8.7 "$(printf 'cd%.0s' {1..20})" \
    example/framegen-vulkan \
    "$native_archive" "$(printf '12%.0s' {1..32})" \
    "$flatpak_archive" "$(printf '34%.0s' {1..32})" >/dev/null
node -e '
const binary = require(process.argv[1]).remote_binary[0];
if (Object.prototype.hasOwnProperty.call(binary, "arch_package")) process.exit(1);
' "$work_dir/package.json"

python3 "$script_dir/sync-release-pin.py" \
    "$work_dir/package.json" "$work_dir/PKGBUILD" >/dev/null
"$script_dir/check-release-pin.sh" \
    "$work_dir/PKGBUILD" "$work_dir/package.json" >/dev/null
grep -Fqx 'url="https://github.com/example/framegen-vulkan"' "$work_dir/PKGBUILD"
printf '%s\n' '{"remote_binary":[]}' > "$work_dir/unpublished.json"
if "$script_dir/check-release-pin.sh" \
    "$work_dir/PKGBUILD" "$work_dir/unpublished.json" >"$work_dir/pin-drift.log" 2>&1; then
    echo "Arch package check accepted a download source with no public pin" >&2
    exit 1
fi

test_home="$work_dir/home with spaces"
mkdir -p "$test_home/.local/share/framegen-vulkan"
printf '%s\n' '{"owner":"\033[31mhostile"}' \
    > "$test_home/.local/share/framegen-vulkan/active-renderer.json"
tree_hash() {
    python3 - "$1" <<'PY'
import hashlib
import sys
from pathlib import Path

root = Path(sys.argv[1])
digest = hashlib.sha256()
for path in sorted(item for item in root.rglob("*") if item.is_file()):
    digest.update(str(path.relative_to(root)).encode())
    digest.update(b"\0")
    digest.update(path.read_bytes())
print(digest.hexdigest())
PY
}

before_hash="$(tree_hash "$test_home")"
hook_output="$work_dir/hooks.out"
(
    # shellcheck disable=SC1091
    . "$script_dir/framegen-vulkan-bin.install"
    fgvk_renderer_bin_user_homes() {
        printf '%s\n' "$test_home"
    }
    pre_install
    post_install
    pre_upgrade
    post_upgrade
    pre_remove
    post_remove
) > "$hook_output"
after_hash="$(tree_hash "$test_home")"

[[ "$before_hash" == "$after_hash" ]]
grep -Fq "$test_home (owner: unknown)" "$hook_output"
if grep -Fq 'hostile' "$hook_output"; then
    echo "Arch package hooks exposed an untrusted owner value" >&2
    exit 1
fi

local_release_fixture="$work_dir/local-release-fixture"
local_release_output="$local_release_fixture/out"
mkdir -p "$local_release_fixture/scripts" "$local_release_fixture/dist/arch"
cp "$repo_root/engine/scripts/package-local-release.sh" \
    "$local_release_fixture/scripts/package-local-release.sh"
printf 'source %q\n' "$repo_root/engine/scripts/own-folder.sh" \
    > "$local_release_fixture/scripts/own-folder.sh"
cp "$script_dir/PKGBUILD" "$local_release_fixture/dist/arch/PKGBUILD"
cp "$script_dir/framegen-vulkan-bin.install" \
    "$local_release_fixture/dist/arch/framegen-vulkan-bin.install"
cp "$local_release_fixture/dist/arch/PKGBUILD" \
    "$work_dir/local-release-original-PKGBUILD"
printf '%s\n' 9.8.7 > "$local_release_fixture/VERSION"

cat > "$local_release_fixture/scripts/package-local.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
mkdir -p "$(dirname "$1")"
printf '%s\n' local-host-archive > "$1"
EOF
cat > "$local_release_fixture/scripts/package-flatpaks.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
mkdir -p "$(dirname "$1")"
printf '%s\n' local-flatpak-archive > "$1"
EOF
cat > "$local_release_fixture/dist/arch/verify-release-package.sh" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
archive="$1"
output="$2"
[[ "$(basename "$archive")" == "framegen-vulkan-v9.8.7-linux.tar.xz" ]]
[[ "$(basename "$output")" == "framegen-vulkan-bin-9.8.7-1-x86_64.pkg.tar.zst" ]]
grep -Fqx 'pkgver=9.8.7' "$script_dir/PKGBUILD"
grep -Fqx 'pkgrel=1' "$script_dir/PKGBUILD"
grep -Fqx 'source=("framegen-vulkan-v9.8.7-linux.tar.xz")' "$script_dir/PKGBUILD"
checksum="$(sha256sum "$archive" | awk '{print $1}')"
grep -Fqx "sha256sums=('$checksum')" "$script_dir/PKGBUILD"
printf '%s\n' local-arch-package > "$output"
EOF
chmod +x \
    "$local_release_fixture/scripts/package-local-release.sh" \
    "$local_release_fixture/scripts/package-local.sh" \
    "$local_release_fixture/scripts/package-flatpaks.sh" \
    "$local_release_fixture/dist/arch/verify-release-package.sh"

"$local_release_fixture/scripts/package-local-release.sh" \
    "$local_release_output" >/dev/null
[[ -f "$local_release_output/framegen-vulkan-v9.8.7-linux.tar.xz" ]]
[[ -f "$local_release_output/framegen-vulkan-v9.8.7-flatpak.tar.xz" ]]
[[ -f "$local_release_output/framegen-vulkan-bin-9.8.7-1-x86_64.pkg.tar.zst" ]]
[[ -f "$local_release_output/SHA256SUMS" ]]
(
    cd "$local_release_output"
    sha256sum --check SHA256SUMS >/dev/null
)
cmp -s \
    "$local_release_fixture/dist/arch/PKGBUILD" \
    "$work_dir/local-release-original-PKGBUILD"

printf '%s\n' "Arch package contract tests passed."
