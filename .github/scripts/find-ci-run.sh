#!/usr/bin/env bash
# Find the CI run whose files a release tag promotes, waiting for it when it is not done yet.
# Needs GITHUB_REPOSITORY, GITHUB_SHA and GITHUB_OUTPUT. Prints progress and writes run_id.
set -euo pipefail
endpoint="repos/${GITHUB_REPOSITORY}/actions/workflows/ci.yml/runs?head_sha=${GITHUB_SHA}&event=push&per_page=20"
rerun_requested=""
refused=0

for attempt in $(seq 1 240); do
  if ! run_id="$(gh api "$endpoint" --jq \
      '[.workflow_runs[] | select(.head_branch == "master" and .status == "completed" and .conclusion == "success")] | sort_by(.created_at) | reverse | .[0].id // empty')"; then
    echo "GitHub could not be queried for the CI run for $GITHUB_SHA." >&2
    exit 1
  fi
  if [ -n "$run_id" ]; then
    echo "Found successful CI run $run_id for $GITHUB_SHA."
    echo "run_id=$run_id" >>"$GITHUB_OUTPUT"
    exit 0
  fi

  if ! latest="$(gh api "$endpoint" --jq \
      '[.workflow_runs[] | select(.head_branch == "master")] | sort_by(.created_at) | reverse | .[0] | if . == null then empty else [.id, .status, (.conclusion // "-"), .html_url, .run_attempt] | @tsv end')"; then
    echo "GitHub could not be queried for the latest CI status for $GITHUB_SHA." >&2
    exit 1
  fi
  if [ -n "$latest" ]; then
    IFS=$'\t' read -r latest_id latest_status latest_conclusion latest_url latest_attempt <<<"$latest"
    if [ "$latest_status" = "completed" ]; then
      case "$latest_conclusion" in
        cancelled)
          # A cancelled run (superseded concurrency group, runner capacity,
          # manual cancel) produced no artifacts and says nothing about the
          # code. Re-run it once instead of failing the release, then keep
          # waiting on the re-run.
          if [ "$rerun_requested" = "$latest_id" ]; then
            echo "CI run $latest_id was cancelled again after a requested re-run: $latest_url" >&2
            exit 1
          fi
          echo "CI run $latest_id was cancelled; requesting a re-run (attempt $attempt/240)."
          if ! gh run rerun -R "$GITHUB_REPOSITORY" "$latest_id"; then
            echo "Could not re-run cancelled CI run $latest_id: $latest_url" >&2
            exit 1
          fi
          rerun_requested="$latest_id"
          ;;
        success)
          # The run completed between the two queries above; accept it
          # directly instead of failing the tag on the race.
          echo "Found successful CI run $latest_id for $GITHUB_SHA."
          echo "run_id=$latest_id" >>"$GITHUB_OUTPUT"
          exit 0
          ;;
        failure)
          # GitHub gives up on a job when it has no runner for it, and the run then ends as a
          # failure although no check failed. ci-rescue re-runs those jobs too, but only while
          # the queue is short, and either one may get there first.
          if ! ran="$(gh api --paginate \
              "repos/${GITHUB_REPOSITORY}/actions/runs/$latest_id/attempts/$latest_attempt/jobs?per_page=100" --jq \
              '.jobs[] | select(.conclusion != "success" and .conclusion != "skipped" and (.steps | length) > 0) | .name')"; then
            echo "GitHub could not be queried for the jobs of CI run $latest_id." >&2
            exit 1
          fi
          if [ -n "$ran" ]; then
            echo "The CI run for this commit failed in: $ran. $latest_url" >&2
            exit 1
          fi
          if [ "$latest_attempt" -ge 3 ]; then
            echo "GitHub did not start every job of CI run $latest_id in $latest_attempt attempts: $latest_url" >&2
            exit 1
          fi
          echo "GitHub never started some jobs of CI run $latest_id; re-running them (attempt $attempt/240)."
          if ! gh run rerun -R "$GITHUB_REPOSITORY" "$latest_id" --failed; then
            # Usually ci-rescue started the re-run a moment ago, which the next look shows.
            refused=$((refused + 1))
            if [ "$refused" -ge 4 ]; then
              echo "Could not re-run CI run $latest_id: $latest_url" >&2
              exit 1
            fi
          fi
          ;;
        *)
          echo "The CI run for this commit ended with conclusion '$latest_conclusion': $latest_url" >&2
          exit 1
          ;;
      esac
    else
      echo "CI run $latest_id is $latest_status; waiting (attempt $attempt/240)."
    fi
  else
    echo "No CI run is visible for $GITHUB_SHA yet; waiting (attempt $attempt/240)."
  fi
  sleep 15
done

echo "Timed out waiting for a successful CI run for $GITHUB_SHA." >&2
exit 1
