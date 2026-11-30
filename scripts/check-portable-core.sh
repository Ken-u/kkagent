#!/usr/bin/env bash
#
# The embeddable core (`kkagent-sdk`, and the C ABI built on it) must stay easy
# to build for any platform: no C database, no TLS library or C toolchain unless
# the host asks for them. Everything non-essential is an opt-in cargo feature:
#
#   sqlite  SQLite-backed records, usage history, trash, export   (kkagent-sdk)
#   http    the built-in HTTPS client for model calls, on by default
#   image   decode / downscale images for vision, on by default
#   (kkagent-core also has mcp / zip / web; the SDK never enables them)
#
# `--no-default-features` is the portable profile: the model client has no
# transport of its own and the host installs one (`set_http_transport` /
# `kk_set_http_transport`).
#
#   ./scripts/check-portable-core.sh
#
# Checks, in order:
#   1. the dependency tree of each portable crate has none of the forbidden
#      native / heavy crates, in the portable profile and in the default one;
#   2. those crates build, and the C ABI passes its tests, in exactly those
#      configurations (`-p` builds do not unify features with the products).

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

PORTABLE_CRATES=(kkagent-sdk kkagent-ffi)

# Never in either profile: the database, the MCP SDK, archives, a second TLS
# back end (aws-lc needs cmake), and the system TLS bindings.
ALWAYS_FORBIDDEN='rusqlite|libsqlite3-sys|rmcp|zip|aws-lc-rs|aws-lc-sys|aws-lc-fips-sys|cmake|openssl|openssl-sys|native-tls'
# Also absent from the portable profile: any HTTP client or TLS library, and
# image codecs.
PORTABLE_FORBIDDEN="$ALWAYS_FORBIDDEN|reqwest|hyper|hyper-util|hyper-rustls|h2|rustls|rustls-webpki|ring|webpki-roots|image|png|jpeg-decoder|zune-jpeg"

assert_tree_free_of() {
    local crate=$1 profile=$2 pattern=$3
    shift 3
    local leaked
    leaked=$(cargo tree -p "$crate" "$@" -e normal,build --prefix none \
        | sed -E 's/ \((\*|proc-macro)\)//g' \
        | grep -E "^($pattern) " | sort -u || true)
    if [ -n "$leaked" ]; then
        echo "error: $crate ($profile) depends on:" >&2
        echo "$leaked" >&2
        exit 1
    fi
    echo "ok: $crate ($profile) is free of: ${pattern//|/, }"
}

for crate in "${PORTABLE_CRATES[@]}"; do
    assert_tree_free_of "$crate" "--no-default-features" "$PORTABLE_FORBIDDEN" --no-default-features
    assert_tree_free_of "$crate" "default features" "$ALWAYS_FORBIDDEN"
done

# Portable profile: builds, and the host-supplied transport carries a whole turn.
cargo check "${PORTABLE_CRATES[@]/#/-p=}" --no-default-features --locked
cargo test -p kkagent-ffi --no-default-features --locked

# Default profile.
cargo check "${PORTABLE_CRATES[@]/#/-p=}" --locked
cargo test -p kkagent-ffi --locked
