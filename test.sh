#!/usr/bin/env bash
# Triggers the GitHub Actions Test job (no local cargo test) and downloads
# the test output log and artifacts into outputs/gh-run-<id>/.
#
# Usage:
#   ./test.sh              # dispatch Test job for current branch, watch, download artifacts
#   ./test.sh --push       # push current branch to REMOTE first, then dispatch Test
#   ./test.sh --latest     # download test-outputs from the latest run on current branch
#   ./test.sh --no-watch   # dispatch Test and exit immediately with the run URL
set -euo pipefail

REPO="${GH_REPO:-DharshanOB/Frappe-AI-IDE}"
REMOTE="${REMOTE:-dharshan}"
WORKFLOW="benchpress-build-test.yml"
BRANCH="${BRANCH:-$(git rev-parse --abbrev-ref HEAD)}"
OUTPUT_BASE="${OUTPUT_DIR:-outputs}"

DO_PUSH=0
USE_LATEST=0
WATCH=1

for arg in "$@"; do
  case "$arg" in
    --push) DO_PUSH=1 ;;
    --latest) USE_LATEST=1 ;;
    --no-watch) WATCH=0 ;;
    -h|--help)
      sed -n '2,10p' "$0"
      exit 0
      ;;
    *)
      echo "Unknown option: $arg" >&2
      exit 1
      ;;
  esac
done

command -v gh >/dev/null 2>&1 || { echo "gh CLI is required. Install GitHub CLI first." >&2; exit 1; }

if [[ "$DO_PUSH" -eq 1 ]]; then
  echo "==> Pushing $BRANCH to $REMOTE"
  git push -u "$REMOTE" "$BRANCH"
elif [[ "$USE_LATEST" -eq 0 ]]; then
  LOCAL_SHA="$(git rev-parse HEAD)"
  REMOTE_SHA="$(git ls-remote "$REMOTE" "refs/heads/$BRANCH" 2>/dev/null | awk '{print $1}')"
  if [[ -n "$REMOTE_SHA" && "$LOCAL_SHA" != "$REMOTE_SHA" ]]; then
    echo "WARNING: local HEAD ($LOCAL_SHA) differs from $REMOTE/$BRANCH ($REMOTE_SHA)." >&2
    echo "         GitHub Actions will test $REMOTE/$BRANCH. Pass --push to push first." >&2
  fi
fi

if [[ "$USE_LATEST" -eq 1 ]]; then
  RUN_ID="$(gh run list --repo "$REPO" --workflow "$WORKFLOW" --branch "$BRANCH" --limit 1 --json databaseId --jq '.[0].databaseId // empty')"
  [[ -n "$RUN_ID" ]] || { echo "No runs found for $WORKFLOW on $REPO ($BRANCH)." >&2; exit 1; }
  echo "==> Using latest run: $RUN_ID"
else
  BEFORE_ID="$(gh run list --repo "$REPO" --workflow "$WORKFLOW" --event workflow_dispatch --branch "$BRANCH" --limit 1 --json databaseId --jq '.[0].databaseId // empty')"
  echo "==> Dispatching Test workflow on $REPO ($BRANCH)"
  gh workflow run "$WORKFLOW" --repo "$REPO" --ref "$BRANCH" -f mode=test

  RUN_ID=""
  for _ in $(seq 1 30); do
    CANDIDATE="$(gh run list --repo "$REPO" --workflow "$WORKFLOW" --event workflow_dispatch --branch "$BRANCH" --limit 1 --json databaseId --jq '.[0].databaseId // empty')"
    if [[ -n "$CANDIDATE" && "$CANDIDATE" != "$BEFORE_ID" ]]; then
      RUN_ID="$CANDIDATE"
      break
    fi
    sleep 2
  done
  [[ -n "$RUN_ID" ]] || { echo "Timed out waiting for GitHub Actions run to appear." >&2; exit 1; }
  echo "==> Run started: https://github.com/$REPO/actions/runs/$RUN_ID"
fi

if [[ "$WATCH" -eq 0 ]]; then
  exit 0
fi

WATCH_STATUS=0
gh run watch "$RUN_ID" --repo "$REPO" --interval 15 || WATCH_STATUS=$?

DEST="$OUTPUT_BASE/gh-run-$RUN_ID"
mkdir -p "$DEST"
echo "==> Downloading test-outputs into $DEST"
rm -rf "$DEST/test-outputs"
gh run download "$RUN_ID" --repo "$REPO" --name test-outputs --dir "$DEST/test-outputs" || true

echo "==> Downloaded files"
ls -lhR "$DEST/test-outputs" 2>/dev/null || true

if [[ -f "$DEST/test-outputs/test.log" ]]; then
  echo "==> Test summary ($DEST/test-outputs/test.log)"
  grep -E "^(==> |test result:|running [0-9]+ test|failures:|    [a-zA-Z0-9_]+::)" <(sed -r 's/\x1B\[[0-9;]*[mK]//g' "$DEST/test-outputs/test.log") || tail -n 60 "$DEST/test-outputs/test.log"
fi

exit "$WATCH_STATUS"
