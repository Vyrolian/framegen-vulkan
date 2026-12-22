#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-only
# Copyright (C) 2026 Vyrolian
set -euo pipefail
source_dir=$1
build_dir=$2
headers=$3
bridge=$4
here=$(cd "$(dirname "$0")" && pwd)
"${CXX:-c++}" -std=c++23 -m64 -O2 -fPIC -shared -fvisibility=hidden \
    -Wl,-z,defs -Wl,--exclude-libs,ALL -I"$source_dir/fgvk-backend/include" \
    -I"$source_dir/fgvk-common/include" -I"$headers" "$here/bridge/attached.cpp" \
    "$build_dir/fgvk-backend/libfgvk-backend.a" "$build_dir/fgvk-common/libfgvk-common.a" \
    -ldl -pthread -o "$bridge"
if readelf -d "$bridge" | grep -F 'libvulkan'; then
    echo 'framegen-vulkan: unexpected loader dependency in attached bridge' >&2
    exit 1
fi
