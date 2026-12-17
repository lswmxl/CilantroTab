#!/usr/bin/env bash
# Run win/shard.sh for $ROLE, tee to $1, and on failure publish the log
# tail as a release asset (publicly readable without auth, unlike job
# logs/artifacts) plus ::error:: annotations, then exit with shard.sh's
# exit code.
set -uo pipefail
LOGFILE="${1:?}"
bash win/shard.sh 2>&1 | tee "$LOGFILE"
rc="${PIPESTATUS[0]}"
if [ "$rc" != 0 ]; then
  tail -n 200 "$LOGFILE" > fail-tail.txt
  asset="fail-${ROLE}-${SHARD_INDEX:-0}-${ROUND_ID:-manual}.txt"
  cp fail-tail.txt "$asset"
  gh release view build-state-150-shards-win --repo "$GITHUB_REPOSITORY" \
    >/dev/null 2>&1 \
    || gh release create build-state-150-shards-win \
         --repo "$GITHUB_REPOSITORY" \
         --title "shard outputs win150 (internal)" \
         --notes "internal relay state; delete after use" >/dev/null 2>&1 \
    || true
  gh release upload build-state-150-shards-win --repo "$GITHUB_REPOSITORY" \
    --clobber "$asset" || true
  tail -n 15 "$LOGFILE" | while IFS= read -r line; do
    echo "::error::${line//%/%25}"
  done
fi
exit "$rc"
