#!/usr/bin/env bash
set -euo pipefail

repo_root="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
source "$repo_root/engine/scripts/own-folder.sh"
own_folder_make test_root "${TMPDIR:-/tmp}" fgvk-release-candidate-test
trap 'own_folder_remove "$test_root"' EXIT
fixture_repo="$test_root/repo"
mkdir -p "$fixture_repo/scripts" "$fixture_repo/engine/dist/flatpak/fgvk-render"
cp "$repo_root/scripts/check-release-candidate.sh" "$fixture_repo/scripts/"
mkdir -p "$fixture_repo/engine/scripts" "$fixture_repo/engine/rust/layer"
cp "$repo_root/engine/rust/layer/VkLayer_FGVK_render.json.in" "$fixture_repo/engine/rust/layer/"
cp "$repo_root/engine/scripts/fgvk-install-flatpaks" "$fixture_repo/engine/scripts/"
printf 'source %q\n' "$repo_root/engine/scripts/own-folder.sh" > "$fixture_repo/engine/scripts/own-folder.sh"
printf '0.0.0\n' > "$fixture_repo/engine/VERSION"
printf '%s\n' runtime-a runtime-b > "$fixture_repo/engine/dist/flatpak/fgvk-render/runtime-versions.txt"
printf 'engine source\n' > "$fixture_repo/engine/source.txt"

git -C "$fixture_repo" init -q -b main
git -C "$fixture_repo" config user.name 'Release test'
git -C "$fixture_repo" config user.email 'release-test@example.invalid'
git -C "$fixture_repo" add .
git -C "$fixture_repo" commit -qm 'Create candidate check fixture'
git init -q --bare "$test_root/origin.git"
git -C "$fixture_repo" remote add origin "$test_root/origin.git"
git -C "$fixture_repo" push -q -u origin main
source_commit="$(git -C "$fixture_repo" rev-parse HEAD)"
engine_commit="$(git -C "$fixture_repo" log -1 --format=%H -- engine)"
engine_short="${engine_commit:0:12}"
other_short="0123456789ab"

# make_host DIRECTORY FINGERPRINT [MODE]: writes a complete host payload tree.
make_host() {
  local directory="$1" fingerprint="$2" mode="${3:-complete}"
  mkdir -p "$directory/bin" "$directory/libexec/framegen-vulkan" "$directory/lib" "$directory/lib32" \
    "$directory/share/vulkan/implicit_layer.d"
  printf '0.0.0\n' > "$directory/framegen-vulkan-version.txt"
  printf '\177ELF\002' > "$directory/bin/fgvk"
  printf '#!/bin/sh\n' > "$directory/libexec/framegen-vulkan/fgvk-launch"
  printf '#!/bin/sh\n' > "$directory/libexec/framegen-vulkan/fgvk-installer"
  printf '\177ELF\002' > "$directory/libexec/framegen-vulkan/fgvk-cli"
  cp "$directory/libexec/framegen-vulkan/fgvk-installer" "$directory/install"
  chmod +x "$directory/install" "$directory/bin/fgvk" "$directory/libexec/framegen-vulkan/"*
  printf '\177ELF\002layer %s\n' "$fingerprint" > "$directory/lib/libfgvk-render.so"
  printf '\177ELF\001layer32 %s\n' "$fingerprint" > "$directory/lib32/libfgvk-render.so"
  local bits root relative suffix library
  for bits in 64 32; do
    suffix="" library=lib
    if [[ "$bits" == 32 ]]; then suffix=.x86; library=lib32; fi
    for root in share share/framegen-vulkan; do
      relative=../../..
      [[ "$root" == share ]] || relative+=/..
      mkdir -p "$directory/$root/vulkan/implicit_layer.d"
      sed -e "s|@LIBRARY@|$relative/$library/libfgvk-render.so|" -e "s|@BITS@|$bits|" \
        "$fixture_repo/engine/rust/layer/VkLayer_FGVK_render.json.in" \
        > "$directory/$root/vulkan/implicit_layer.d/VkLayer_FGVK_render$suffix.json"
    done
  done
  if [[ "$mode" == complete ]]; then
    (
      cd "$directory"
      find bin libexec lib lib32 share -type f -print | LC_ALL=C sort | xargs sha256sum
    ) > "$directory/framegen-vulkan-install-manifest.txt"
  else
    : > "$directory/framegen-vulkan-install-manifest.txt"
  fi
}

# make_host_archive ARCHIVE FINGERPRINT [MODE]
make_host_archive() {
  local archive="$1" fingerprint="$2" mode="${3:-complete}"
  local directory
  directory="$(mktemp -d "$test_root/host-tree.XXXXXX")"
  make_host "$directory" "$fingerprint" "$mode"
  tar -cJf "$archive" -C "$directory" .
}

# make_flatpak_archive ARCHIVE [MISSING_RUNTIME]
make_flatpak_archive() {
  local archive="$1" missing="${2:-}"
  local directory
  directory="$(mktemp -d "$test_root/flatpak-tree.XXXXXX")"
  cp "$fixture_repo/engine/scripts/fgvk-install-flatpaks" "$directory/install-flatpak"
  for runtime in runtime-a runtime-b; do
    if [[ "$runtime" != "$missing" ]]; then
      printf 'runtime/org.freedesktop.Platform.VulkanLayer.fgvkrender/x86_64/%s\n' "$runtime" > \
        "$directory/org.freedesktop.Platform.VulkanLayer.fgvkrender-$runtime.flatpak"
    fi
  done
  tar -cJf "$archive" -C "$directory" .
}

host_name="framegen-vulkan-v0.0.0-linux.tar.xz"
flatpak_name="framegen-vulkan-v0.0.0-flatpak.tar.xz"
mkdir -p "$test_root/candidates"

make_host_archive "$test_root/candidates/$host_name" "$engine_short"
make_flatpak_archive "$test_root/candidates/$flatpak_name"
"$fixture_repo/scripts/check-release-candidate.sh" \
  "$test_root/candidates/$host_name" "$test_root/candidates/$flatpak_name" > /dev/null
"$fixture_repo/scripts/check-release-candidate.sh" "$test_root/candidates/$host_name" > /dev/null

# A later commit outside engine/ does not stale the engine build fingerprint.
printf 'Developer guide changed.\n' > "$fixture_repo/DEVELOPING.md"
git -C "$fixture_repo" add DEVELOPING.md
git -C "$fixture_repo" commit -qm 'Update developer guide only'
git -C "$fixture_repo" push -q origin main
"$fixture_repo/scripts/check-release-candidate.sh" \
  "$test_root/candidates/$host_name" "$test_root/candidates/$flatpak_name" > /dev/null

expect_rejection() {
  local description="$1"
  shift
  if "$fixture_repo/scripts/check-release-candidate.sh" "$@" > /dev/null 2>&1; then
    echo "Release-candidate check accepted $description." >&2
    exit 1
  fi
}

mkdir -p "$test_root/candidates/stale"
make_host_archive "$test_root/candidates/stale/$host_name" "$other_short"
expect_rejection "a host built from another source commit" "$test_root/candidates/stale/$host_name"

mkdir -p "$test_root/candidates/dirty"
make_host_archive "$test_root/candidates/dirty/$host_name" "$engine_short.dirty.12345678"
expect_rejection "a host built from a dirty engine worktree" "$test_root/candidates/dirty/$host_name"

mkdir -p "$test_root/candidates/unchecked"
make_host_archive "$test_root/candidates/unchecked/$host_name" "$engine_short" no-manifest
expect_rejection "a host without an install manifest" "$test_root/candidates/unchecked/$host_name"

mkdir -p "$test_root/candidates/renamed"
make_host_archive "$test_root/candidates/renamed/framegen-vulkan-v9.9.9-linux.tar.xz" "$engine_short"
expect_rejection "a host with the wrong version name" "$test_root/candidates/renamed/framegen-vulkan-v9.9.9-linux.tar.xz"

mkdir -p "$test_root/candidates/incomplete-flatpak"
make_flatpak_archive "$test_root/candidates/incomplete-flatpak/$flatpak_name" runtime-b
expect_rejection "a Flatpak archive without every runtime" \
  "$test_root/candidates/$host_name" "$test_root/candidates/incomplete-flatpak/$flatpak_name"

echo 'Release-candidate archive checks passed.'
