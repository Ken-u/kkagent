#!/usr/bin/env bash
#
# The embeddable core (`kkagent-sdk`, and the C ABI built on it) must not pull
# a C database into its dependency tree: that is what lets it build for a
# platform where bundled SQLite is hard to cross-compile. SQLite is an optional
# cargo feature (`sqlite`) of kkagent-core / kkagent-protocol / kkagent-sdk and
# is only enabled by the products that want it.
#
#   ./scripts/check-portable-core.sh
#
# Checks, in order:
#   1. the normal + build dependency tree of each portable crate has no SQLite;
#   2. those crates still build and the C ABI still passes its tests in exactly
#      that configuration (`-p` builds do not unify features with the products).

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

PORTABLE_CRATES=(kkagent-sdk kkagent-ffi)

for crate in "${PORTABLE_CRATES[@]}"; do
    leaked=$(cargo tree -p "$crate" -e normal,build --prefix none \
        | grep -E '^(rusqlite|libsqlite3-sys) ' || true)
    if [ -n "$leaked" ]; then
        echo "error: $crate depends on SQLite:" >&2
        echo "$leaked" >&2
        echo "enable the 'sqlite' feature only in crates that need the database" >&2
        exit 1
    fi
    echo "ok: $crate has no SQLite in its dependency tree"
done

cargo check "${PORTABLE_CRATES[@]/#/-p=}" --locked
cargo test -p kkagent-ffi --locked
