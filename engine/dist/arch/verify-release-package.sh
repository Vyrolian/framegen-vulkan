#!/usr/bin/env bash
# Build the synchronized Arch recipe against one exact local Renderer archive.
# With an output path, the exact verified package is retained for publication.
# Without one, the validation build remains disposable and is not installed.

set -euo pipefail

script_dir="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
recipe_dir="${FGVK_ARCH_RECIPE_DIR:-$script_dir}"
package_epoch="${SOURCE_DATE_EPOCH:-}"
if [[ -n "$package_epoch" && ! "$package_epoch" =~ ^[0-9]+$ ]]; then
    echo "SOURCE_DATE_EPOCH must be a Unix timestamp, received: $package_epoch" >&2
    exit 2
fi
if [[ -n "$package_epoch" ]]; then
    export SOURCE_DATE_EPOCH="$package_epoch"
fi

usage() {
    echo "Usage: verify-release-package.sh <framegen-vulkan-vX.Y.Z-linux.tar.xz> [output-package]" >&2
}

if (($# < 1 || $# > 2)); then
    usage
    exit 2
fi

archive_argument="$1"
if [[ ! -f "$archive_argument" ]]; then
    echo "Arch package verification archive is missing: $archive_argument" >&2
    exit 1
fi
archive_dir="$(cd "$(dirname "$archive_argument")" && pwd -P)"
archive_path="$archive_dir/$(basename "$archive_argument")"

pkgver="$(sed -n 's/^pkgver=\(.*\)$/\1/p' "$recipe_dir/PKGBUILD" | head -n 1)"
pkgrel="$(sed -n 's/^pkgrel=\(.*\)$/\1/p' "$recipe_dir/PKGBUILD" | head -n 1)"
if [[ -z "$pkgver" || -z "$pkgrel" ]]; then
    echo "Could not read pkgver and pkgrel from $recipe_dir/PKGBUILD" >&2
    exit 1
fi

expected_archive="framegen-vulkan-v${pkgver}-linux.tar.xz"
if [[ "$(basename "$archive_path")" != "$expected_archive" ]]; then
    echo "Arch package verification expected $expected_archive, received $(basename "$archive_path")" >&2
    exit 1
fi

expected_package="framegen-vulkan-bin-${pkgver}-${pkgrel}-x86_64.pkg.tar.zst"
output_path=""
if (($# == 2)); then
    output_argument="$2"
    output_name="$(basename "$output_argument")"
    if [[ "$output_name" != "$expected_package" ]]; then
        echo "Arch package output must be named $expected_package, received $output_name" >&2
        exit 1
    fi
    output_dir="$(cd "$(dirname "$output_argument")" && pwd -P)"
    output_path="$output_dir/$output_name"
fi

if ! command -v makepkg >/dev/null 2>&1 || ! command -v fakeroot >/dev/null 2>&1; then
    echo "Arch package verification needs makepkg and fakeroot on the host. On Arch Linux, install them with: sudo pacman -S --needed base-devel" >&2
    exit 1
fi

for command in bsdtar find od readelf; do
    if ! command -v "$command" >/dev/null 2>&1; then
        echo "Required command not found: $command" >&2
        exit 1
    fi
done

source "$script_dir/../../scripts/own-folder.sh"
own_folder_make work_dir "${TMPDIR:-/tmp}" fgvk-arch-release-package
cleanup() {
    own_folder_remove "$work_dir"
}
trap cleanup EXIT

cp -- "$recipe_dir/PKGBUILD" "$recipe_dir/framegen-vulkan-bin.install" "$work_dir/"
cp -- "$archive_path" "$work_dir/$expected_archive"
mkdir -p "$work_dir/home" "$work_dir/config"

(
    cd "$work_dir"
    HOME="$work_dir/home" \
        XDG_CONFIG_HOME="$work_dir/config" \
        SRCDEST="$work_dir" \
        PKGDEST="$work_dir" \
        BUILDDIR="$work_dir" \
        makepkg --nodeps --noconfirm
)

mapfile -t package_files < <(
    find "$work_dir" -maxdepth 1 -type f \
        -name "framegen-vulkan-bin-${pkgver}-${pkgrel}-*.pkg.tar.*" \
        ! -name '*.sig' -print
)
if ((${#package_files[@]} != 1)); then
    echo "Expected exactly one built Arch package, found ${#package_files[@]}." >&2
    exit 1
fi

package_entries="$(bsdtar -tf "${package_files[0]}")"
for required_entry in \
    .INSTALL \
    usr/bin/fgvk \
    usr/libexec/framegen-vulkan/fgvk-cli \
    usr/libexec/framegen-vulkan/fgvk-launch \
    usr/lib/libfgvk-render.so \
    usr/lib32/libfgvk-render.so; do
    if ! grep -Fqx "$required_entry" <<< "$package_entries"; then
        echo "Built Arch package is missing $required_entry" >&2
        exit 1
    fi
done

if grep -Eq '(^|/)fgvk-installer$|(^|/)\.config/framegen-vulkan/' <<< "$package_entries"; then
    echo "Built Arch package contains a user-local installer or profile path." >&2
    exit 1
fi
if grep -Eq '^usr/share/applications/|^usr/bin/[^/]+-ui$' <<< "$package_entries"; then
    echo "Built Arch package contains desktop entries or the removed configuration app." >&2
    exit 1
fi

package_info="$(bsdtar -xOf "${package_files[0]}" .PKGINFO)"
for required_identity in \
    "pkgname = framegen-vulkan-bin" \
    "pkgver = ${pkgver}-${pkgrel}" \
    "arch = x86_64"; do
    if ! grep -Fqx "$required_identity" <<< "$package_info"; then
        echo "Built Arch package has the wrong internal identity; missing: $required_identity" >&2
        exit 1
    fi
done

packaged_renderer_version="$(
    bsdtar -xOf "${package_files[0]}" \
        usr/share/doc/framegen-vulkan-bin/framegen-vulkan-version.txt |
        tr -d '[:space:]'
)"
if [[ "$packaged_renderer_version" != "$pkgver" ]]; then
    echo "Built Arch package contains Renderer $packaged_renderer_version instead of $pkgver." >&2
    exit 1
fi

# makepkg --nodeps cannot detect a new DT_NEEDED entry in the prebuilt archive.
# Keep the known ELF dependencies aligned with the package's declared depends.
mkdir -p "$work_dir/audit"
bsdtar -xf "${package_files[0]}" -C "$work_dir/audit"
while IFS= read -r -d '' audited_binary; do
    if [[ "$(od -An -tx1 -N4 "$audited_binary" | tr -d '[:space:]')" != 7f454c46 ]]; then
        continue
    fi
    binary_path="${audited_binary#"$work_dir/audit/"}"
    case "$binary_path" in
        usr/bin/* | usr/lib/* | usr/lib32/* | usr/libexec/framegen-vulkan/fgvk-cli) ;;
        *)
            echo "Built Arch package has an ELF in an unreviewed location: $binary_path." >&2
            exit 1 ;;
    esac
    elf_header="$(readelf -h "$audited_binary")"
    dynamic_section="$(readelf -d "$audited_binary")"

    architecture_prefix=""
    expected_class=ELF64
    if [[ "$binary_path" == usr/lib32/* ]]; then
        architecture_prefix=lib32-
        expected_class=ELF32
    fi
    if ! grep -Eq "Class: *$expected_class$" <<< "$elf_header"; then
        echo "Built Arch package has the wrong ELF class for $binary_path; expected $expected_class." >&2
        exit 1
    fi

    while IFS= read -r soname; do
        [[ -n "$soname" ]] || continue
        case "$soname" in
            libc.so.6 | libm.so.6 | ld-linux.so.2 | ld-linux-x86-64.so.2)
                dependency="${architecture_prefix}glibc" ;;
            libgcc_s.so.1 | libstdc++.so.6)
                dependency="${architecture_prefix}gcc-libs" ;;
            libX11.so.6)
                dependency="${architecture_prefix}libx11" ;;
            libGLX.so.0 | libOpenGL.so.0)
                dependency=libglvnd ;;
            *)
                echo "Built Arch package has an unreviewed ELF dependency: $binary_path needs $soname." >&2
                exit 1 ;;
        esac
        if [[ -n "$architecture_prefix" ]]; then
            case "$dependency" in
                libglvnd)
                    echo "Built Arch package has an unreviewed 32-bit dependency: $binary_path needs $soname." >&2
                    exit 1 ;;
            esac
        fi
        if ! grep -Fqx "depend = $dependency" <<< "$package_info"; then
            echo "Built Arch package lacks dependency $dependency for $binary_path ($soname)." >&2
            exit 1
        fi
    done < <(sed -n 's/.*Shared library: \[\([^]]*\)\].*/\1/p' <<< "$dynamic_section")
done < <(find "$work_dir/audit" -type f -print0)

if [[ -n "$output_path" ]]; then
    output_tmp="${output_path}.tmp.$$"
    trap 'own_folder_remove "$work_dir"; rm -f -- "$output_tmp"' EXIT
    install -Dm644 "${package_files[0]}" "$output_tmp"
    mv -f -- "$output_tmp" "$output_path"
    echo "Verified Arch release package: $output_path"
fi

echo "Verified Arch package build for framegen-vulkan $pkgver ($expected_archive)."
