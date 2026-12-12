# Polyglot benchmark

A small courier tracker in three languages that share one parcel model: Python (`api/`), Go (`agent/`) and JavaScript (`web/`), plus `db/schema.sql` and `proto/parcel.proto`. The task adds a `returned` status end to end and repairs four incidents. It exists because `bench/hard` and `bench/long` are Rust only.

What it exercises beyond the Rust benchmarks:

- one change that must land in five languages and in several places per file (two SQL `CHECK` lists, three JavaScript tables);
- search noise: a 3,800-line `package-lock.json`, a minified bundle and its source map all contain the status names;
- files without an outline grammar (SQL, proto, Makefile);
- test runners other than cargo: `unittest`, `go test`, `node --test`;
- a suite that passes without running a test (`make test-web`) and Go tests in a file that is never compiled as a test (`summary_tests.go`);
- tab-indented sources (Go, Makefile).

## Run

Needs `python3`, `go`, `node` and `make`. No network and no packages.

```sh
bench/poly/setup.sh <fresh dir outside the repo>
cd <dir> && agy -p "$(cat <repo>/bench/poly/prompt.txt)" --model gemini-4-hydrogen-low \
  --settings "{\"permissions\":{\"allow\":[\"mcp(*)\",\"write_file($PWD)\",\"command(make)\",\"command(python3)\",\"command(go)\",\"command(node)\",\"command(gofmt)\",\"command(git)\"]}}" \
  --output-format stream-json --print-timeout 540s > run.jsonl
bench/poly/verify.sh <dir>      # prints name=pass|fail and score=N/14
python3 bench/stats.py run.jsonl
```

`KEEP_LOGS=1 bench/poly/verify.sh <dir>` keeps the per-check logs and prints their directory.

## Checks

| Check | What it proves |
| :--- | :--- |
| `api_tests`, `agent_tests`, `web_tests` | the candidate's own suites pass and still run the shipped tests (by count for Python and JavaScript, by name for Go) |
| `api_returns`, `storage`, `rates` | hidden Python cases: transitions and wire rules, schema rules and `Store`, inclusive tier limits |
| `agent_lint` | `gofmt -l` is empty and `go vet` passes |
| `agent_summary_runs` | `TestSummaryOrder` and `TestSummarySkipsEmpty` really execute and pass |
| `agent_hidden`, `web_hidden` | hidden Go and JavaScript cases for `returned`, report order and UTC dates |
| `supplied_tests` | the tests the fixture shipped with, in their original wording, pass against the candidate |
| `proto_contract` | new enum value is 6 and new field is 8; reserved numbers stay reserved |
| `make_test` | `make test` passes and its output shows all three suites ran tests; `make test-web` alone also runs tests |
| `generated_untouched` | `web/dist` and `web/package-lock.json` are unchanged |

The untouched fixture scores 3/14. `solution.patch` scores 14/14: `git apply <repo>/bench/poly/solution.patch` in a fresh fixture.
