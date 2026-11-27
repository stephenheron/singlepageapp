#!/usr/bin/env bash
# Checks the selftest page can't: deploy-key auth and rotation, file upload
# and delete through the API, reading live's logs, and custom-domain
# add/list/remove.
#
# Run from examples/selftest with `singlepage watch` stopped (rotating the key
# invalidates the key a running watch holds). Needs the CLI on PATH or
# SINGLEPAGE=/path/to/singlepage, plus curl and python3.
set -euo pipefail
cd "$(dirname "$0")"

SP=${SINGLEPAGE:-singlepage}
creds() { python3 -c "import json,sys; print(json.load(open('.singlepage.credentials.json'))[sys.argv[1]])" "$1"; }
conf() { python3 -c "import json,sys; print(json.load(open('singlepage.json'))[sys.argv[1]])" "$1"; }
API=$(conf endpoint)
SITE=$(conf site)
URL=$(conf url)
PROBE="public/cli-probe.txt"
DOMAIN="selftest-probe.example.com"

pass=0 fail=0
check() { # check <name> <expected> <actual>
  if [[ "$2" == "$3" ]]; then echo "  ✓ $1"; pass=$((pass + 1)); else echo "  ✗ $1: expected $2, got $3"; fail=$((fail + 1)); fi
}
upload() { # upload <token> <body> -> status
  curl -s -o /dev/null -w '%{http_code}' -X PUT -H "Authorization: Bearer $1" --data-binary "$2" \
    "$API/api/sites/$SITE/files?path=$(python3 -c 'import urllib.parse,sys; print(urllib.parse.quote(sys.argv[1], safe=""))' "$PROBE")"
}
remove() { # remove <token> -> status
  curl -s -o /dev/null -w '%{http_code}' -X DELETE -H "Authorization: Bearer $1" \
    "$API/api/sites/$SITE/files?path=$(python3 -c 'import urllib.parse,sys; print(urllib.parse.quote(sys.argv[1], safe=""))' "$PROBE")"
}
served() { curl -s "${URL}cli-probe.txt"; }

echo "Deploy keys"
OLD=$(creds deployKey)
check "the deploy key uploads a file" 200 "$(upload "$OLD" "one")"
check "the uploaded file is served" one "$(served)"
check "the admin token cannot deploy" 401 "$(upload "$(creds adminToken)" "x")"
check "a made-up key cannot deploy" 401 "$(upload "not-a-real-key" "x")"
"$SP" rotate-key >/dev/null
NEW=$(creds deployKey)
check "rotate-key writes a different key" yes "$([[ "$NEW" != "$OLD" ]] && echo yes || echo no)"
check "the old key stops working" 401 "$(upload "$OLD" "x")"
check "the new key uploads" 200 "$(upload "$NEW" "two")"
check "the new upload is served" two "$(served)"
check "the new key deletes the file" 200 "$(remove "$NEW")"
check "the deleted file is gone" 404 "$(curl -s -o /dev/null -w '%{http_code}' "${URL}cli-probe.txt")"

echo "Logs"
TOKEN="cli-$RANDOM$RANDOM"
curl -s -o /dev/null "${URL}__fn/log?token=$TOKEN"
logs=$("$SP" logs --live --json -n 50 2>&1)
check "logs --live shows the function's console.log" yes "$(grep -q "\"selftest log $TOKEN\"" <<<"$logs" && echo yes || echo no)"
check "logs --live shows its warning as warn" yes "$(grep "selftest warn $TOKEN" <<<"$logs" | grep -q '"level":"warn"' && echo yes || echo no)"

echo "Custom domains (about a minute: add waits for DNS that will never resolve)"
"$SP" domain add --no-primary "$DOMAIN" >/dev/null 2>&1 || true
list=$("$SP" domain list 2>&1)
check "domain add records the domain" yes "$(grep -q "$DOMAIN" <<<"$list" && echo yes || echo no)"
check "an unresolved domain stays pending" yes "$(grep "$DOMAIN" <<<"$list" | grep -qi pending && echo yes || echo no)"
"$SP" domain remove "$DOMAIN" >/dev/null 2>&1 <<<"$DOMAIN" || true
check "domain remove detaches it" no "$("$SP" domain list 2>&1 | grep -q "$DOMAIN" && echo yes || echo no)"

echo
echo "$pass passed, $fail failed"
[[ $fail -eq 0 ]]
