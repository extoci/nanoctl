#!/usr/bin/env bash
# Has this exact content already passed this job? Usage: content-pass.sh <name> <git pathspec>...
#
# A job that passes uploads a tiny artifact named after a hash of every file it depends on.
# Artifacts can be looked up from any branch, so a merge can reuse the pass its pull request got.
# Writes `artifact` (the marker name) and `passed` to GITHUB_OUTPUT. It fails open: a manual run, a
# re-run, an API error or an unknown answer all mean "not passed", so the job runs.
set -euo pipefail

name="$1"
shift
# The index lists the mode, content hash and path of every checked-out file.
files="$(git ls-files --stage -- "$@")"
[ -n "$files" ] || { echo "No files match: $*" >&2; exit 1; }
artifact="pass-$name-$(printf '%s\n' "$files" | git hash-object --stdin)"

passed=false
if [ "$GITHUB_EVENT_NAME" != workflow_dispatch ] && [ "${GITHUB_RUN_ATTEMPT:-1}" = 1 ]; then
  # A fork can upload an artifact with any name, so only markers from this repository count.
  if run="$(gh api "repos/${GITHUB_REPOSITORY}/actions/artifacts?name=${artifact}&per_page=100" --jq \
    '[.artifacts[] | select((.expired | not) and .workflow_run.head_repository_id == .workflow_run.repository_id and .workflow_run.repository_id != null)][0].workflow_run.id // empty')" &&
    [ -n "$run" ]; then
    passed=true
    echo "$name already passed with identical files: https://github.com/${GITHUB_REPOSITORY}/actions/runs/$run"
  fi
fi
echo "artifact=$artifact passed=$passed"
{
  echo "artifact=$artifact"
  echo "passed=$passed"
} >>"$GITHUB_OUTPUT"
