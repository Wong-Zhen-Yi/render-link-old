#!/usr/bin/env bash
# Install render-offload and render-worker.py from this repo into ~/.local/bin
# and ~/.local/share/render-offload. Pass --deploy to also push render-worker.py
# to the configured remote worker (only do so when pool_jobs is idle).
set -euo pipefail

here=$(cd "$(dirname "$0")" && pwd)
bin_dir="${HOME}/.local/bin"
share_dir="${HOME}/.local/share/render-offload"

mkdir -p "$bin_dir" "$share_dir"

if [ -f "$share_dir/render-worker.py" ] && ! cmp -s "$here/render-worker.py" "$share_dir/render-worker.py"; then
  cp -p "$share_dir/render-worker.py" "$share_dir/render-worker.py.bak"
  echo "Backed up previous worker to $share_dir/render-worker.py.bak"
fi

install -m 755 "$here/render-offload" "$bin_dir/render-offload"
install -m 755 "$here/render-worker.py" "$share_dir/render-worker.py"
echo "Installed $bin_dir/render-offload and $share_dir/render-worker.py"

if [ "${1:-}" = "--deploy" ]; then
  shift
  "$bin_dir/render-offload" deploy-worker "$@"
fi
