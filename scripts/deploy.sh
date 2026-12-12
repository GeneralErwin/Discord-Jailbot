#!/usr/bin/env bash
#
# Fast update from this PC to the server: one compressed SSH stream,
# then a release build and a PM2 restart of "baby" on the server.
#
# Usage (from the project root, in Git Bash):
#   bash scripts/deploy.sh
#   bash scripts/deploy.sh root@167.99.229.93 "/root/Coughing Baby VS hydrogen bomb"
#
# Only the source is sent. `target/`, `data/` and `.git/` are excluded.
# `.env` is excluded too, so the token on the server is never overwritten.

set -euo pipefail

target="${1:-root@167.99.229.93}"
remote_dir="${2:-/root/Coughing Baby VS hydrogen bomb}"
key="${SSH_KEY:-C:/Users/batuh/.ssh/SSHes}"

# Quote the remote folder for the remote shell. It has spaces in it.
remote_q="'${remote_dir//\'/\'\\\'\'}'"

ssh_opts=(-o BatchMode=yes -o ConnectTimeout=15 -o StrictHostKeyChecking=accept-new)
[ -f "$key" ] && ssh_opts+=(-i "$key")

echo "Uploading source to ${target}:${remote_dir} ..."
tar \
  --exclude=./target \
  --exclude=./data \
  --exclude=./.git \
  --exclude=./.freebuff \
  --exclude=./.vscode \
  --exclude=./.env \
  -czf - . \
  | ssh "${ssh_opts[@]}" "$target" "set -e
      export PATH=\"\$HOME/.cargo/bin:\$PATH\"
      mkdir -p $remote_q
      tar -xzf - -C $remote_q
      cd $remote_q
      PM2_APP=baby bash scripts/update.sh"

echo "Done."
