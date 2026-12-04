#!/usr/bin/env bash
# Build the Rust plugin, lint/test it, then drive the Crush tests through the
# host-approved plugin path (crush-pkg run --rust-plugin ... --plugin-export ...).
set -euo pipefail
ROOT="$(cd "$(dirname "$0")" && pwd)"
CRUSH_PKG="${CRUSH_PKG:-crush-pkg}"
# Build into the repo's own target/ (ignore any CARGO_TARGET_DIR in the environment).
TARGET="$ROOT/target"
MANIFEST="$ROOT/plugin/Cargo.toml"
LIB="$TARGET/release/libcrush_grep_plugin.so"
GRANTS=(--plugin-export rust.grep --plugin-export rust.walk --plugin-export rust.grep_version)

echo "== cargo build --release"
cargo build --release --manifest-path "$MANIFEST" --target-dir "$TARGET"
echo "== cargo test"
cargo test --manifest-path "$MANIFEST" --target-dir "$TARGET"
echo "== cargo clippy -D warnings"
cargo clippy --manifest-path "$MANIFEST" --target-dir "$TARGET" -- -D warnings

[ -f "$LIB" ] || { echo "FAIL: $LIB not built"; exit 1; }

echo "== crush tests (granted exports, CRUSH_GREP_ROOT=tests/fixtures)"
(cd "$ROOT/tests" && CRUSH_GREP_ROOT="$ROOT/tests/fixtures" \
    "$CRUSH_PKG" run --rust-plugin "$LIB" "${GRANTS[@]}")

echo "== ungranted export must fail with 'unknown capability'"
set +e
OUT="$(cd "$ROOT/tests" && CRUSH_GREP_ROOT="$ROOT/tests/fixtures" \
    "$CRUSH_PKG" run --rust-plugin "$LIB" --plugin-export rust.grep 2>&1)"
RC=$?
set -e
if [ "$RC" -eq 0 ] || ! grep -q "unknown capability" <<<"$OUT"; then
    echo "FAIL: expected 'unknown capability' failure, rc=$RC:"
    echo "$OUT"
    exit 1
fi
echo "OK: $(grep -m1 'unknown capability' <<<"$OUT")"

echo "== no plugin at all must also fail with 'unknown capability'"
set +e
OUT="$(cd "$ROOT/tests" && "$CRUSH_PKG" run 2>&1)"
RC=$?
set -e
if [ "$RC" -eq 0 ] || ! grep -q "unknown capability" <<<"$OUT"; then
    echo "FAIL: expected 'unknown capability' failure, rc=$RC:"
    echo "$OUT"
    exit 1
fi
echo "OK: $(grep -m1 'unknown capability' <<<"$OUT")"

echo "== example CLI: grep 'fn main' in this repo"
OUT="$(cd "$ROOT/examples/cli" && CRUSH_GREP_ROOT="$ROOT" \
    "$CRUSH_PKG" run --rust-plugin "$LIB" "${GRANTS[@]}" -- 'fn main' "$ROOT")"
echo "$OUT" | grep -v '^\(building\|running\|  \)'
grep -q '^examples/cli/src/main.crush:.*fn main' <<<"$OUT" || { echo "FAIL: CLI did not find fn main"; exit 1; }

echo "== crush-pkg check (capabilities declared)"
(cd "$ROOT" && "$CRUSH_PKG" check)

echo "ALL GREEN"
