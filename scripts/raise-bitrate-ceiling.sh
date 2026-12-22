#!/usr/bin/env bash
# Lifts the TV's manual bitrate ceiling from 200 to 300 Mbps in the shared settings screen.
#
# The ceiling is a constant in pf-console-ui, a git dependency with no knob for it, so this edits
# cargo's checkout of the pinned revision before the build. Cargo does not notice an edited
# checkout: the workflow's cache key hashes this file, so a new value never meets an old build.
# It fails when the line is not there exactly once: a moved revision must not ship 200 silently.
set -euo pipefail

ceiling=300_000
cargo fetch --locked

rev=$(sed -n 's/^pf-console-ui = .*rev = "\([0-9a-f]*\)".*/\1/p' Cargo.toml)
[ -n "$rev" ] || { echo "no pf-console-ui revision in Cargo.toml" >&2; exit 1; }
rows=("${CARGO_HOME:-$HOME/.cargo}"/git/checkouts/punktfunk-*/"${rev:0:7}"*/crates/client/pf-console-ui/src/screens/settings/rows.rs)
[ "${#rows[@]}" -eq 1 ] && [ -f "${rows[0]}" ] || { echo "expected one checkout, got: ${rows[*]}" >&2; exit 1; }

sed -i "s/^\( *crate::platform::Platform::WebOS => \)200_000,$/\1${ceiling},/" "${rows[0]}"
[ "$(grep -c "Platform::WebOS => ${ceiling},$" "${rows[0]}")" -eq 1 ] || {
    echo "the webOS bitrate ceiling is not where it was in ${rows[0]}" >&2
    exit 1
}
echo "webOS bitrate ceiling: ${ceiling} kbps"
