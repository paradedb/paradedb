#!/usr/bin/env bash
set -euo pipefail

repo=paradedb/paradedb
ref=${1:?Pass the branch with the comparison workflows}
mode=${2:-both}
case "$mode" in
  both) arms=(local s3) ;;
  local | s3) arms=("$mode") ;;
  *)
    echo "Expected local, s3 or both" >&2
    exit 2
    ;;
esac

sha=$(git rev-parse HEAD)
check_ref() {
  [[ "$(gh api "repos/$repo/commits/$ref" --jq .sha)" == "$sha" ]] || {
    echo "Remote benchmark revision differs from $sha" >&2
    exit 1
  }
}
check_ref
if [[ "$mode" != local ]]; then
  gh variable get S3_BENCHMARK_ROLE_ARN --repo "$repo" >/dev/null
fi

dispatch() {
  local workflow=$1
  shift
  check_ref
  gh workflow run "benchmark-pg_search-$workflow.yml" --repo "$repo" --ref "$ref" \
    -f segment_storage="$arm" "$@"
}

for arm in "${arms[@]}"; do
  dispatch queries -f size=all -f index=all -f publish_baseline=false
  dispatch benchmarker -f dataset=hackernews
  dispatch benchmarker-hn -f engine=pg_search
  dispatch benchmarker-cohere -f engine=pg_search -f size=all
  dispatch stressgres
done
