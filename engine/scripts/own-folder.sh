# shellcheck shell=bash
# Work folders for scripts. Source this file, then:
#
#   own_folder_make work_dir "${TMPDIR:-/tmp}" fgvk-something
#   trap 'own_folder_remove "$work_dir"' EXIT
#
# No script in this project deletes a folder with its contents by itself, and
# `scripts/dev.sh check-deletes` rejects one that does. The tool in own-folder/
# only deletes what was created inside a folder that it made. Without Cargo the
# folder simply stays.

own_folder_source="$(cd -- "$(dirname -- "${BASH_SOURCE[0]}")" && pwd -P)/own-folder"
own_folder_tool=

own_folder_build() {
    [[ -z "$own_folder_tool" ]] || return 0
    [[ "$(uname -s)" == Linux ]] && command -v cargo >/dev/null 2>&1 || return 1
    env -u CARGO_TARGET_DIR -u CARGO_BUILD_TARGET -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS \
        cargo build --quiet --release --locked --manifest-path "$own_folder_source/Cargo.toml" >&2 || return 1
    own_folder_tool="$own_folder_source/target/release/own-folder"
    [[ -x "$own_folder_tool" ]]
}

# own_folder_make VARIABLE PARENT NAME
own_folder_make() {
    local own_folder_parent own_folder_new
    own_folder_parent="$(cd -- "$2" && pwd -P)" || return 1
    if own_folder_build; then
        own_folder_new="$("$own_folder_tool" make "$own_folder_parent" "$3")" || return 1
    else
        own_folder_new="$(mktemp -d "$own_folder_parent/$3.XXXXXXXXXX")" || return 1
    fi
    [[ -n "$own_folder_new" && -d "$own_folder_new" ]] || return 1
    printf -v "$1" '%s' "$own_folder_new"
}

# own_folder_remove FOLDER: a refusal is reported, and the folder stays.
own_folder_remove() {
    if [[ -n "$own_folder_tool" ]]; then
        "$own_folder_tool" remove "$1" || printf 'The work folder stays at %s\n' "$1" >&2
    else
        printf 'The work folder stays at %s\n' "$1" >&2
    fi
    return 0
}
