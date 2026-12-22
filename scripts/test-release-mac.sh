#!/usr/bin/env bash
# Exercise the real coordinator without contacting GitHub or starting a Mac.
set -euo pipefail
cd "$(dirname "$0")"
tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT
export PATH="$tmp:$PATH" GITHUB_REPOSITORY=example/test GITHUB_SERVER_URL=https://github.com
export GITHUB_SHA=abc GITHUB_REF_NAME=v1 GITHUB_OUTPUT="$tmp/output" calls="$tmp/calls"
cat > "$tmp/gh" <<'MOCK'
#!/usr/bin/env bash
set -eu
case "$*" in
  */dispatches*)
    echo dispatch >> "$calls"
    wc -l < "$calls" | tr -d ' ' ;;
  */annotations*)
    if [[ $scenario == cancelled ]]; then
      echo '[{"message":"The run was canceled."}]'
    else
      echo '[{"message":"The job was not acquired by Runner of type hosted even after multiple attempts"}]'
    fi ;;
  */jobs*)
    runner=0 steps='[]' conclusion=cancelled
    case $scenario in
      assigned) runner=123 ;;
      started) steps='[{"name":"Build"}]' ;;
      signing) runner=123 steps='[{"name":"Sign"}]' conclusion=failure ;;
    esac
    # Apply the coordinator's actual --jq filter to the job.
    jq -r "$4" <<JSON
{"jobs":[{"id":42,"name":"macos","conclusion":"$conclusion","runner_id":$runner,"steps":$steps}]}
JSON
    ;;
  */runs/*)
    id=${2##*/}
    case $scenario in
      moved) echo 'def completed success' ;;
      cancelled) echo 'abc completed cancelled' ;;
      signing) echo 'abc completed failure' ;;
      *) if (( id > misses )); then echo 'abc completed success'; else echo 'abc completed failure'; fi ;;
    esac ;;
  *) exit 1 ;;
esac
MOCK
chmod +x "$tmp/gh"

check() {
  export scenario=$1 misses=$2
  local expected=$3 result=success
  : > "$calls"
  : > "$GITHUB_OUTPUT"
  bash release-mac.sh start > "$tmp/log" 2>&1
  [[ $(cat "$GITHUB_OUTPUT") == run_id=1 ]]
  : > "$GITHUB_OUTPUT"
  bash release-mac.sh join 1 >> "$tmp/log" 2>&1 || result=failure
  if [[ $result != "$4" || $(cat "$GITHUB_OUTPUT") != "${5:-}" ]] || (( $(wc -l < "$calls") != expected )); then
    cat "$tmp/log"
    echo "Unexpected result for $scenario" >&2
    exit 1
  fi
  echo "PASS $scenario"
}

# Scenario, number of initial misses, expected dispatches, result and selected run.
check immediate 0 1 success run_id=1
check repeated 3 4 success run_id=4
check last 5 6 success run_id=6
check exhausted 6 6 failure
check cancelled 1 1 failure
check assigned 1 1 failure
check started 1 1 failure
check moved 0 1 failure
check signing 0 1 failure
