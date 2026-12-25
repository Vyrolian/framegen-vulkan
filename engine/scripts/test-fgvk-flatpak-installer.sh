#!/usr/bin/env bash
# Deterministic contract tests for the graphical framegen-vulkan Flatpak installer.
set -euo pipefail

installer="${1:-$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)/fgvk-install-flatpaks}"

fail() {
    echo "fgvk-flatpak-installer test failed: $*" >&2
    exit 1
}

[[ -x "$installer" ]] || fail "installer is not executable: $installer"
bash -n "$installer"

source "$(dirname -- "${BASH_SOURCE[0]}")/own-folder.sh"
own_folder_make test_root /tmp fgvk-flatpak-installer-contract
trap 'own_folder_remove "$test_root"' EXIT
package_root="$test_root/package"
fake_bin="$test_root/bin"
invocation_log="$test_root/flatpak.log"
mkdir -p "$package_root" "$fake_bin"
cp "$installer" "$package_root/install-flatpak"
chmod 0755 "$package_root/install-flatpak"
touch "$package_root/org.freedesktop.Platform.VulkanLayer.fgvkrender-24.08.flatpak"
printf '%s\n' \
    '#!/usr/bin/env bash' \
    'printf "%s\\n" "$*" >> "$FGVK_TEST_FLATPAK_LOG"' \
    'if [[ "$1" == install && "${FGVK_TEST_EXISTING:-}" == 1 ]]; then' \
    '    echo "org.freedesktop.Platform.VulkanLayer.fgvkrender already installed" >&2; exit 1' \
    'fi' \
    '[[ "$1" != "${FGVK_TEST_FAIL:-}" ]]' \
    > "$fake_bin/flatpak"
chmod 0755 "$fake_bin/flatpak"

env -u DISPLAY -u WAYLAND_DISPLAY \
    PATH="$fake_bin:$PATH" \
    FGVK_TEST_FLATPAK_LOG="$invocation_log" \
    FGVK_INSTALLER_ASSUME_YES=1 \
    FGVK_FLATPAK_RUNTIME=24.08 \
    "$package_root/install-flatpak" >/dev/null

package_root_physical="$(cd "$package_root" && pwd -P)"
expected="install --user --noninteractive $package_root_physical/org.freedesktop.Platform.VulkanLayer.fgvkrender-24.08.flatpak"
expected+=$'\n'"pin --user runtime/org.freedesktop.Platform.VulkanLayer.fgvkrender/x86_64/24.08"
[[ "$(<"$invocation_log")" == "$expected" ]] ||
    fail "installer did not invoke the selected user-scoped Flatpak bundle"

rm "$invocation_log"
touch "$package_root/org.freedesktop.Platform.VulkanLayer.fgvkrender-25.08.flatpak"
printf '1\n' | env -u DISPLAY -u WAYLAND_DISPLAY -u FGVK_FLATPAK_RUNTIME \
    PATH="$fake_bin:$PATH" \
    FGVK_TEST_FLATPAK_LOG="$invocation_log" \
    FGVK_INSTALLER_ASSUME_YES=1 \
    "$package_root/install-flatpak" >"$test_root/terminal.log" 2>&1
[[ "$(<"$invocation_log")" == "$expected" ]] ||
    fail "terminal runtime menu polluted the selected bundle path"

rm "$invocation_log"
touch "$package_root/org.freedesktop.Platform.VulkanLayer.fgvkrender-26.08.flatpak"
env -u DISPLAY -u WAYLAND_DISPLAY \
    PATH="$fake_bin:$PATH" \
    FGVK_TEST_FLATPAK_LOG="$invocation_log" \
    FGVK_INSTALLER_ASSUME_YES=1 \
    FGVK_FLATPAK_RUNTIME=26.08 \
    "$package_root/install-flatpak" >/dev/null
ref="runtime/org.freedesktop.Platform.VulkanLayer.fgvkrender/x86_64/26.08"
install_command="install --user --noninteractive $package_root_physical/org.freedesktop.Platform.VulkanLayer.fgvkrender-26.08.flatpak"
expected="$install_command
pin --user $ref"
[[ "$(<"$invocation_log")" == "$expected" ]] ||
    fail "installer did not install and pin only the selected runtime"

for step in install pin; do
    rm "$invocation_log"
    if env -u DISPLAY -u WAYLAND_DISPLAY PATH="$fake_bin:$PATH" \
        FGVK_TEST_FLATPAK_LOG="$invocation_log" FGVK_TEST_FAIL="$step" \
        FGVK_INSTALLER_ASSUME_YES=1 FGVK_FLATPAK_RUNTIME=26.08 \
        "$package_root/install-flatpak" >"$test_root/error.log" 2>&1; then
        fail "installer reported success after failed $step"
    fi
    if [[ "$step" == install ]]; then
        [[ "$(<"$invocation_log")" == "$install_command" ]] ||
            fail "installer pinned after failed install"
    else
        grep -Fq "flatpak pin --user $ref" "$test_root/error.log" ||
            fail "pin failure omitted the user-scoped recovery command"
    fi
done

rm "$invocation_log"
env -u DISPLAY -u WAYLAND_DISPLAY PATH="$fake_bin:$PATH" \
    FGVK_TEST_FLATPAK_LOG="$invocation_log" FGVK_TEST_EXISTING=1 \
    FGVK_INSTALLER_ASSUME_YES=1 FGVK_FLATPAK_RUNTIME=26.08 \
    "$package_root/install-flatpak" >/dev/null
expected="$install_command
info --user $ref
pin --user $ref"
[[ "$(<"$invocation_log")" == "$expected" ]] ||
    fail "installer did not check and pin the already installed user runtime"

rm "$invocation_log"
if env -u DISPLAY -u WAYLAND_DISPLAY PATH="$fake_bin:$PATH" \
    FGVK_TEST_FLATPAK_LOG="$invocation_log" FGVK_TEST_EXISTING=1 FGVK_TEST_FAIL=info \
    FGVK_INSTALLER_ASSUME_YES=1 FGVK_FLATPAK_RUNTIME=26.08 \
    "$package_root/install-flatpak" >"$test_root/error.log" 2>&1; then
    fail "installer accepted an unconfirmed existing runtime"
fi
if grep -q '^pin ' "$invocation_log"; then
    fail "installer pinned an unconfirmed existing runtime"
fi

rm "$invocation_log"
printf '%s\n' '#!/usr/bin/env bash' 'exit 1' > "$fake_bin/kdialog"
chmod 0755 "$fake_bin/kdialog"
env -u FGVK_FLATPAK_RUNTIME \
    PATH="$fake_bin:$PATH" DISPLAY=:test \
    FGVK_TEST_FLATPAK_LOG="$invocation_log" \
    FGVK_INSTALLER_ASSUME_YES=1 \
    "$package_root/install-flatpak" >/dev/null
[[ ! -e "$invocation_log" ]] || fail "cancelling the runtime menu still invoked Flatpak"

printf '%s\n' 'fgvk-flatpak-installer contract test passed'
