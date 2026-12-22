#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
# Install the staged Rust renderer as its own `fgvk-rust` command for this
# user. Run stage-renderer.sh first. `--uninstall` removes only these files.
set -euo pipefail
here=$(cd "$(dirname "$0")" && pwd -P)
data=${XDG_DATA_HOME:-$HOME/.local/share}
root=$data/fgvk-rust
command=$HOME/.local/bin/fgvk-rust
entry=$data/applications/framegen-vulkan-rust.desktop
case "${1:-}:$#" in
    :0) ;;
    --uninstall:1)
        rm -rf -- "$root"
        rm -f -- "$command" "$entry"
        echo "framegen-vulkan: removed fgvk-rust"
        exit ;;
    *) echo "usage: $0 [--uninstall]" >&2; exit 2 ;;
esac
staged=$here/target/attached
for file in lib/libfgvk_rust.so lib/libfgvk_attached.so libexec/framegen-vulkan/fgvk-launch \
    share/framegen-vulkan/rust/implicit_layer.d/VkLayer_FGVK_rust.json; do
    [[ -r $staged/$file ]] || { echo "framegen-vulkan: not staged: $file" >&2; exit 1; }
done
cargo build --manifest-path "$here/../fgvk-ui/Cargo.toml" --locked --release
ui=${CARGO_TARGET_DIR:-$here/../fgvk-ui/target}/release/fgvk
name=$(date +%Y%m%d-%H%M%S)-$(git -C "$here" rev-parse --short=8 HEAD 2>/dev/null || echo local)
mkdir -p -- "$root" "$(dirname "$command")" "$(dirname "$entry")"
new=$root/$name
trap '[[ -z ${new:-} ]] || rm -rf -- "$new"' EXIT
mkdir -- "$new"
cp -a -- "$staged/lib" "$staged/libexec" "$staged/share" "$new/"
install -Dm755 "$ui" "$new/bin/fgvk"
# Switch in one step. A running game keeps the folder it started from.
ln -sfn -- "$name" "$root/.current.new"
mv -T -- "$root/.current.new" "$root/current"
new=
install -Dm755 "$here/fgvk-rust" "$command"
cat >"$entry" <<EOF
[Desktop Entry]
Type=Application
Name=framegen-vulkan (Rust)
Comment=Frame generation settings for the Rust renderer
Exec=$command
Terminal=false
Categories=Settings;Game;
EOF
# Keep the previous build to go back to.
find "$root" -mindepth 1 -maxdepth 1 -type d -printf '%f\n' | sort -r | tail -n +3 |
    while IFS= read -r old; do rm -rf -- "${root:?}/$old"; done
echo "framegen-vulkan: installed $name as $command"
