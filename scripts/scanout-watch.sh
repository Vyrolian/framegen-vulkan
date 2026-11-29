#!/usr/bin/env bash
# SPDX-License-Identifier: GPL-3.0-or-later
# Live per-second view of how frames reached the screen, from wp_presentation
# flags in the newest framegen-vulkan pacing profile log.
#   direct = zero-copy: the compositor scanned the game's buffer out directly
#   copied = the compositor composited (copied) the frame first
#   vsync  = the compositor reported a vblank-synced flip (not proof of no tearing)
#   real / gen = the same split for real and generated outputs (FG on)
# Needs FGVK_PACING_PROFILE=1 (fgvk).
# Usage: scanout-watch.sh [log]
set -euo pipefail
# Newest log over 1 MB: the small ones written next to the game's are Wine helpers.
# The layer writes to ~/fgvk-logs, or $TMPDIR (else /tmp) when that is unusable.
newest() {
    find "$HOME/fgvk-logs" "${TMPDIR:-/tmp}" -maxdepth 1 -name "fgvk-pacing-$(id -u)-*.log" \
        "$@" -printf '%T@ %p\n' 2>/dev/null | sort -rn | head -1 | cut -d' ' -f2-
}
log="${1:-$(newest -size +1M)}"
[[ -n "$log" ]] || log="$(newest)"
[[ -n "$log" && -f "$log" ]] || { echo "no framegen-vulkan log found in ~/fgvk-logs or ${TMPDIR:-/tmp}" >&2; exit 1; }
echo "watching $log (Ctrl+C to stop)"
# A once-per-second tick keeps the report going while the game presents nothing.
{ tail -n0 -F "$log" 2>/dev/null & while sleep 1; do echo TICK; done; } | gawk '
    function report() {
        if (!last) return
        if (n)
            printf "%s  frames %4d  direct %3d%%  copied %3d%%  vsync %3d%%  |  real %4d direct %3d%%  gen %4d direct %3d%%\n",
                strftime("%H:%M:%S", last), n, 100*direct/n, 100*(n-direct)/n, 100*vsync/n,
                rn, rn ? 100*rd/rn : 0, gn, gn ? 100*gd/gn : 0
        else
            printf "%s  no presented frames (window not visible, game paused, or profile off)\n", strftime("%H:%M:%S", last)
        fflush()
    }
    {
        now = systime()
        if (now != last) { report(); last = now; n = direct = vsync = rn = rd = gn = gd = 0 }
    }
    /pacing-profile-output / && match($0, / feedback=([0-9]+)/, f) && match($0, / generated=([01])/, g) {
        gen[f[1]] = g[1]
    }
    /event=presented/ && match($0, /flags=([0-9]+)/, f) && match($0, / feedback=([0-9]+)/, b) {
        flags = f[1] + 0; d = and(flags, 8) ? 1 : 0
        n++; direct += d
        if (and(flags, 1)) vsync++
        if (b[1] in gen) {
            if (gen[b[1]] == 1) { gn++; gd += d } else { rn++; rd += d }
            delete gen[b[1]]
        }
    }
    /event=discarded/ && match($0, / feedback=([0-9]+)/, b) { delete gen[b[1]] }'
