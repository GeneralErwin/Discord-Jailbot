#!/usr/bin/env bash
#
# GitHub auto-updater. Run on the SERVER, in the bot folder.
#
#   bash scripts/autoupdate.sh
#
# The systemd timer runs this every 5 minutes. This script:
#   1. Fetches the latest code from GitHub.
#   2. If the code changed, it pulls it.
#   3. Then it rebuilds the bot and restarts PM2 process "baby".
#      It uses scripts/update.sh for the build and the restart.
#   4. If the code is the same, it does nothing and exits.
#
# It keeps your .env file and your data/ folder. Git does not touch them.
# It stops at once if you changed files by hand on the server.
# It stops at once if the new code fails to build. The old bot keeps running.
#
# You can force a rebuild with the same code like this:
#   FORCE=1 bash scripts/autoupdate.sh

set -euo pipefail
cd "$(dirname "$0")/.."

export HOME="${HOME:-/root}"
export PATH="$HOME/.cargo/bin:/usr/local/bin:/usr/bin:/bin:$PATH"
export GIT_TERMINAL_PROMPT=0

branch="${BRANCH:-main}"
log="data/autoupdate.log"

# Only one updater runs at a time. A second run exits without error.
mkdir -p data
exec 9>"data/.autoupdate.lock"
if ! flock -n 9; then
  echo "$(date '+%Y-%m-%d %H:%M:%S') another updater is running. Skip." >>"$log"
  exit 0
fi

{
  echo "=== $(date '+%Y-%m-%d %H:%M:%S') check ==="

  # Stop if you changed files on the server by hand. Auto-update must not eat them.
  if [ -n "$(git status --porcelain)" ]; then
    echo "Local changes on the server. Stop. No update." >&2
    git status --short >&2
    echo "Fix the server files first, then run again." >&2
    exit 1
  fi

  git fetch origin "$branch"

  local_head=$(git rev-parse HEAD)
  remote_head=$(git rev-parse "origin/$branch")

  if [ "$local_head" = "$remote_head" ] && [ "${FORCE:-0}" != "1" ]; then
    echo "Already up to date: ${local_head:0:7}"
    exit 0
  fi

  echo "New code on GitHub: ${local_head:0:7} -> ${remote_head:0:7}"
  echo "Pulling the new code."
  git pull --ff-only origin "$branch"

  echo "Building the new bot and restarting baby."
  PM2_APP="${PM2_APP:-baby}" bash scripts/update.sh

  echo "Done. Bot is now at ${remote_head:0:7}."
} >>"$log" 2>&1

tail -n 20 "$log"
