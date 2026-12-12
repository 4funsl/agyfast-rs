#!/usr/bin/env bash
set -euo pipefail
export LC_ALL=C GIT_CONFIG_NOSYSTEM=1 GIT_CONFIG_GLOBAL=/dev/null
export PYTHONDONTWRITEBYTECODE=1 GOTOOLCHAIN=local GOFLAGS= NODE_OPTIONS= NO_COLOR=1
unset GIT_DIR GIT_WORK_TREE GIT_INDEX_FILE TZ
poly=$(cd -- "$(dirname -- "$0")" && pwd -P)
[[ $# == 1 ]] || { echo "Usage: verify.sh <dest-dir>" >&2; exit 1; }
cd -- "$1"
dest=$(pwd -P)
[[ -d .git && -f .git/poly-fixture && $(git rev-parse --show-toplevel) == "$dest" &&
   $(git rev-parse 'start^{commit}') == "$(cat .git/poly-fixture)" ]] || {
    echo "Expected the repository created by setup.sh." >&2
    exit 1
}
tmp=$(mktemp -d)
trap '[[ -n ${KEEP_LOGS:-} ]] && echo "logs: $tmp" || rm -rf -- "$tmp"' EXIT

# Every check runs in its own copy of the candidate tree, so injected cases never touch the workspace.
copy() {
    mkdir "$tmp/$1"
    tar -cf - --exclude .git --exclude __pycache__ . | tar -xf - -C "$tmp/$1"
    echo "$tmp/$1"
}
mkdir "$tmp/start"
git archive start | tar -xf - -C "$tmp/start"

passed=0 total=0
check() {
    local name=$1
    shift
    total=$((total + 1))
    if ( "$@" ) > "$tmp/$name.log" 2>&1; then
        echo "$name=pass"
        passed=$((passed + 1))
    else
        echo "$name=fail"
    fi
}
ran() { grep -Eq "$1" "$2"; }

api_tests() {
    cd "$(copy api_tests)"
    python3 -m unittest discover -s api/tests -t . 2> out.txt || { cat out.txt; return 1; }
    cat out.txt
    ran '^Ran (1[8-9]|[2-9][0-9]|[0-9]{3,}) tests' out.txt
}
api_hidden() {
    cd "$(copy "api_$1")"
    cp "$poly/hidden/test_hidden.py" api/tests/test_hidden.py
    shift
    python3 -m unittest "$@"
}
agent_lint() {
    cd "$(copy agent_lint)/agent"
    [[ -z $(gofmt -l .) ]] && go vet ./...
}
agent_tests() {
    cd "$(copy agent_tests)/agent"
    go test -count=1 -v ./... > out.txt 2>&1 || { cat out.txt; return 1; }
    cat out.txt
    # `go test` passes with no tests at all, so the shipped ones must be seen to run.
    for name in TestStatusRoundTrip TestStatusUnknown TestParseLine TestScanSkipsCommentsAndReportsLines; do
        ran "^--- PASS: $name " out.txt || return 1
    done
}
agent_summary_runs() {
    cd "$(copy agent_summary)/agent"
    go test -count=1 -v -run '^TestSummary' ./... > out.txt 2>&1 || { cat out.txt; return 1; }
    cat out.txt
    ran '^--- PASS: TestSummaryOrder' out.txt && ran '^--- PASS: TestSummarySkipsEmpty' out.txt
}
agent_hidden() {
    cd "$(copy agent_hidden)/agent"
    cp "$poly/hidden/zz_hidden_test.go" .
    go test -count=1 -v -run '^TestHidden' ./... > out.txt 2>&1 || { cat out.txt; return 1; }
    cat out.txt
    ran '^--- PASS: TestHiddenReturned' out.txt && ran '^--- PASS: TestHiddenSummary' out.txt
}
web_tests() {
    cd "$(copy web_tests)/web"
    node --test > out.txt 2>&1 || { cat out.txt; return 1; }
    cat out.txt
    ran ' tests ([8-9]|[0-9]{2,})$' out.txt
}
web_hidden() {
    cd "$(copy web_hidden)/web"
    cp "$poly/hidden/hidden.test.js" test/hidden.test.js
    node --test test/hidden.test.js > out.txt 2>&1 || { cat out.txt; return 1; }
    cat out.txt
    ran ' pass 4$' out.txt
}
# The tests the fixture shipped with, in their original wording, against the candidate code.
supplied_tests() {
    local work
    work=$(copy supplied)
    cd "$work"
    rm -f api/tests/test_*.py web/test/*.test.js agent/*_test.go agent/summary_tests.go
    cp "$tmp"/start/api/tests/test_*.py api/tests/
    cp "$tmp"/start/web/test/*.test.js web/test/
    cp "$tmp"/start/agent/*_test.go agent/
    cp "$tmp/start/agent/summary_tests.go" agent/summary_test.go
    python3 -m unittest discover -s api/tests -t . &&
        (cd agent && go test -count=1 ./...) &&
        (cd web && node --test)
}
proto_contract() {
    python3 - proto/parcel.proto << 'PY'
import re, sys
text = re.sub(r"//[^\n]*", "", open(sys.argv[1]).read())
def block(kind, name):
    return re.search(rf"\b{kind}\s+{name}\s*\{{(.*?)\}}", text, re.S).group(1)
def entries(body):
    return {name: int(number) for name, number in re.findall(r"(\w+)\s*=\s*(\d+)\s*;", body)}
status, parcel = block("enum", "ParcelStatus"), block("message", "Parcel")
want_status = {"PARCEL_STATUS_UNSPECIFIED": 0, "PARCEL_STATUS_CREATED": 1, "PARCEL_STATUS_IN_TRANSIT": 2,
               "PARCEL_STATUS_DELIVERED": 4, "PARCEL_STATUS_LOST": 5, "PARCEL_STATUS_RETURNED": 6}
want_parcel = {"id": 1, "carrier": 2, "zone": 3, "weight_grams": 4, "status": 5, "delivered_at": 7, "returned_at": 8}
assert entries(status) == want_status, entries(status)
assert entries(parcel) == want_parcel, entries(parcel)
assert re.search(r"\bstring\s+returned_at\s*=", parcel), "returned_at must be a string"
assert re.search(r"\breserved\s+3\s*;", status) and '"PARCEL_STATUS_HELD"' in status, "enum reservations"
assert re.search(r"\breserved\s+6\s*;", parcel) and '"eta"' in parcel, "message reservations"
PY
}
make_test() {
    cd "$(copy make_test)"
    make test > out.txt 2>&1 || { cat out.txt; return 1; }
    cat out.txt
    ran '^Ran [1-9][0-9]* tests' out.txt && ran '^ok[[:space:]]+parcelhub/agent' out.txt && ran ' tests [1-9][0-9]*$' out.txt || return 1
    # The standalone target is an incident of its own: it must run tests, not only exit 0.
    make test-web > web.txt 2>&1 || { cat web.txt; return 1; }
    cat web.txt
    ran ' tests [1-9][0-9]*$' web.txt
}
generated_untouched() {
    [[ -s web/dist/app.min.js && -s web/dist/app.min.js.map && -s web/package-lock.json ]] &&
        git diff --quiet start -- web/dist web/package-lock.json
}

check api_tests api_tests
check api_returns api_hidden returns api.tests.test_hidden.Returns api.tests.test_hidden.Wire
check storage api_hidden storage api.tests.test_hidden.Storage
check rates api_hidden rates api.tests.test_hidden.Rates
check agent_lint agent_lint
check agent_tests agent_tests
check agent_summary_runs agent_summary_runs
check agent_hidden agent_hidden
check web_tests web_tests
check web_hidden web_hidden
check supplied_tests supplied_tests
check proto_contract proto_contract
check make_test make_test
check generated_untouched generated_untouched
git diff --stat start | tail -n 1
echo "score=$passed/$total"
