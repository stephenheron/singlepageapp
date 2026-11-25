#!/bin/bash
# Differential check: the same raw HTTP requests against the Bun server and the
# Rust binary, compared on status, headers (minus date/connection; set-cookie
# hidden until identity is ported, pass --keep-cookie to raw.ts to see it) and body.
#
#   crates/server/tools/differential/run.sh [bun_port] [rust_port]
#
# Needs: bun, a release build (cargo build --release), free ports.
set -euo pipefail
HERE=$(cd "$(dirname "$0")" && pwd)
REPO=$(cd "$HERE/../../../.." && pwd)
BUN_PORT=${1:-47311}
RUST_PORT=${2:-47321}
for port in $BUN_PORT $RUST_PORT; do
  if curl -s -o /dev/null "http://127.0.0.1:$port/up"; then echo "port $port is already in use" >&2; exit 1; fi
done
WORK=$(mktemp -d)
trap 'kill $(jobs -p) 2>/dev/null || true; rm -rf "$WORK"' EXIT

"$HERE/fixture.sh" "$WORK/sites-bun"
"$HERE/fixture.sh" "$WORK/sites-rust"
bun "$HERE/cases.ts" "$WORK/cases.json"

common=(SINGLEPAGE_APP_TOKEN=x SINGLEPAGE_MAX_BODY_BYTES=1000 TZ=UTC)
env -C "$REPO" "${common[@]}" NODE_ENV=production PORT=$BUN_PORT \
  SINGLEPAGE_SITES_DIR="$WORK/sites-bun" bun src/index.ts > "$WORK/bun.log" 2>&1 &
env "${common[@]}" PORT=$RUST_PORT SINGLEPAGE_SITES_DIR="$WORK/sites-rust" \
  "$REPO/target/release/singlepage-server" > "$WORK/rust.log" 2>&1 &
for port in $BUN_PORT $RUST_PORT; do
  for _ in $(seq 100); do curl -s -o /dev/null "http://127.0.0.1:$port/up" && break; sleep 0.1; done
done

bun "$HERE/raw.ts" $BUN_PORT "$WORK/cases.json" > "$WORK/bun.txt"
bun "$HERE/raw.ts" $RUST_PORT "$WORK/cases.json" > "$WORK/rust.txt"
bun "$HERE/casediff.ts" "$WORK/bun.txt" "$WORK/rust.txt"
out=$(mktemp "${TMPDIR:-/tmp}/singlepage-diff.XXXXXX")
diff -u "$WORK/bun.txt" "$WORK/rust.txt" > "$out" || true
echo "full diff: $out"
