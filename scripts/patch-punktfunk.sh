#!/usr/bin/env bash
# Changes the pinned punktfunk checkout before the build, where upstream has no knob:
#
# - the shared settings screen stops a webOS TV's manual bitrate at 200 Mbps: here at 300;
# - a TV with both a cable and Wi-Fi routes the stream over Wi-Fi: here it takes the cable
#   (patches/punktfunk-wired-link.patch);
# - only the automatic bitrate can move mid-stream: here a set one can too
#   (patches/punktfunk-request-bitrate.patch, for src/session/boost.rs);
# - the Refresh row has no 120 Hz stream for a game held at 60: here it does
#   (patches/punktfunk-refresh-120-60.patch, for `stream_mode` in src/runtime/mod.rs);
# - an early loss ask leaves out the frames lost whole before it, and the host then builds its
#   anchor on one of them: here it starts at the first missing frame, as in upstream's 95d9afe66
#   (patches/punktfunk-early-loss-ask.patch).
#
# Cargo does not notice an edited checkout: the workflow's cache key hashes this file and the
# patches, so a change never meets an old build. Fails when a change no longer fits, so that a moved
# revision cannot ship without it silently.
set -euo pipefail

root=$(cd "$(dirname "$0")/.." && pwd)
ceiling=300_000
cargo fetch --locked --manifest-path "$root/Cargo.toml"

rev=$(sed -n 's/^pf-console-ui = .*rev = "\([0-9a-f]*\)".*/\1/p' "$root/Cargo.toml")
[ -n "$rev" ] || { echo "no pf-console-ui revision in Cargo.toml" >&2; exit 1; }
dirs=("${CARGO_HOME:-$HOME/.cargo}"/git/checkouts/punktfunk-*/"${rev:0:7}"*)
[ "${#dirs[@]}" -eq 1 ] && [ -d "${dirs[0]}" ] || { echo "expected one checkout, got: ${dirs[*]}" >&2; exit 1; }
cd "${dirs[0]}"

rows=crates/client/pf-console-ui/src/screens/settings/rows.rs
sed -i "s/^\( *crate::platform::Platform::WebOS => \)200_000,$/\1${ceiling},/" "$rows"
[ "$(grep -c "Platform::WebOS => ${ceiling},$" "$rows")" -eq 1 ] || {
    echo "the webOS bitrate ceiling is not where it was in $rows" >&2
    exit 1
}
echo "webOS bitrate ceiling: ${ceiling} kbps"

for patch in "$root"/patches/*.patch; do
    if patch -p1 --batch --dry-run --reverse --force <"$patch" >/dev/null 2>&1; then
        echo "already in: ${patch##*/}"
    else
        patch -p1 --batch --forward --fuzz=0 <"$patch"
    fi
done
