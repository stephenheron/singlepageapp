#!/bin/sh
# Re-vendor the web-platform-tests files that tests/wpt.rs runs.
#
#   crates/sandbox/tests/wpt/update.sh [commit]
#
# Copies every *.any.js test in the directories below, each helper script
# their `// META: script=` lines name, testharness.js and the licence, at the
# given wpt commit (default: the tip of master), and records the commit in
# COMMIT. Afterwards run `WPT_RECORD=1 cargo test -p singlepage-sandbox
# --test wpt` and review the diff of expectations.json and the counts in
# docs/sandbox-web-apis.md.
set -eu

DIRS="dom/events dom/abort fetch/api/headers fetch/api/request fetch/api/response html/webappapis/structured-clone"
HERE=$(cd "$(dirname "$0")" && pwd)
WORK=$(mktemp -d)
trap 'rm -rf "$WORK"' EXIT

git init --quiet "$WORK/wpt"
cd "$WORK/wpt"
git fetch --quiet --depth 1 --filter=blob:none https://github.com/web-platform-tests/wpt.git "${1:-master}"
git checkout --quiet FETCH_HEAD -- $DIRS common fetch/api/resources resources/testharness.js LICENSE.md
COMMIT=$(git rev-parse FETCH_HEAD)

find "$HERE" -mindepth 1 -maxdepth 1 ! -name update.sh ! -name expectations.json ! -name README.md -exec rm -rf {} +

copy() {
  mkdir -p "$HERE/$(dirname "$1")"
  cp "$1" "$HERE/$1"
}

copy resources/testharness.js
copy LICENSE.md
for t in $(find $DIRS -name '*.any.js' | sort); do
  copy "$t"
  dir=$(dirname "$t")
  for s in $(sed -n 's|^// META: script=||p' "$t"); do
    case "$s" in
      /*) p=${s#/} ;;
      *) p=$(python3 -c 'import os,sys; print(os.path.normpath(os.path.join(sys.argv[1], sys.argv[2])))' "$dir" "$s") ;;
    esac
    [ -f "$p" ] && copy "$p"
  done
done
echo "$COMMIT" > "$HERE/COMMIT"
echo "Vendored wpt $COMMIT"
