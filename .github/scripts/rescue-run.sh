#!/usr/bin/env bash
# Re-run a finished workflow run whose only problem is that GitHub never started some of its jobs.
#
# When macOS runners are short, GitHub gives up on a queued job after 15 minutes or more. The job
# ends as "cancelled" without a single step, and the run usually ends as "failure", as if a test
# had failed. Needs RUN_ID, RUN_ATTEMPT, WORKFLOW_ID, HEAD_BRANCH, HEAD_SHA,
# WORKFLOW_NAME and CONCLUSION.
set -euo pipefail
repo="repos/${GITHUB_REPOSITORY}"

# A cancelled master ci run leaves a release tag without files to promote, so it gets one full
# re-run whatever the reason.
if [ "$CONCLUSION" = cancelled ] && [ "$HEAD_BRANCH" = master ] && [ "$WORKFLOW_NAME" = ci ] &&
  [ "$RUN_ATTEMPT" = 1 ]; then
  echo "Re-running the cancelled master run."
  exec gh run rerun -R "$GITHUB_REPOSITORY" "$RUN_ID"
fi

# Each line is "<job id> <steps that exist>" for a job that did not pass.
bad="$(gh api --paginate "$repo/actions/runs/$RUN_ID/attempts/$RUN_ATTEMPT/jobs?per_page=100" --jq \
  '.jobs[] | select(.conclusion != "success" and .conclusion != "skipped") | "\(.id) \(.steps | length)"')"
[ -n "$bad" ] || { echo "No job failed."; exit 0; }
while read -r job steps; do
  if [ "$steps" != 0 ]; then
    echo "Job $job really ran, so its result stands."
    exit 0
  fi
  # A job cancelled by a newer push has no steps either. Only GitHub's own message tells them apart.
  dropped="$(gh api "$repo/check-runs/$job/annotations" --jq \
    '[.[] | select(.message | startswith("The job was not acquired by Runner"))] | length')"
  if [ "$dropped" = 0 ]; then
    echo "Job $job was not dropped by GitHub."
    exit 0
  fi
done <<<"$bad"

# Runs of one branch share a concurrency group, so re-running an old one could cancel a newer one.
# matching-refs answers with an empty list, not an error, when the branch is gone.
tip="$(gh api "$repo/git/matching-refs/heads/$HEAD_BRANCH" --jq \
  ".[] | select(.ref == \"refs/heads/$HEAD_BRANCH\") | .object.sha")"
if [ "$tip" != "$HEAD_SHA" ]; then
  echo "$HEAD_BRANCH has moved on or is gone."
  exit 0
fi
newest="$(gh api "$repo/actions/workflows/$WORKFLOW_ID/runs?head_sha=$HEAD_SHA&per_page=100" --jq \
  '[.workflow_runs[].id] | max')"
if [ "$newest" != "$RUN_ID" ]; then
  echo "Run $newest already replaced this one."
  exit 0
fi

echo "GitHub never started: $(cut -d' ' -f1 <<<"$bad" | paste -sd' ' -). Re-running."
gh run rerun -R "$GITHUB_REPOSITORY" "$RUN_ID" --failed
