#!/usr/bin/env bash
set -euo pipefail
export PATH=/usr/bin:/bin

state=${1:?pass the Formicary deployment state directory}
if [[ ! "${SSH_ORIGINAL_COMMAND:-}" =~ ^deploy\ ([0-9a-f]{40})$ ]]; then
  echo "This key accepts only deploy followed by a full Git commit." >&2
  exit 64
fi
expected=${BASH_REMATCH[1]}

for attempt in {1..7}; do
  sudo -n systemctl start formicary-ci-update.service
  current=$(cat -- "$state/current/REVISION")
  if [[ "$current" == "$expected" ]]; then
    break
  fi
  if (( attempt < 7 )); then
    echo "Waiting for the release assets for $expected."
    sleep 5
  fi
done
if [[ "$current" != "$expected" ]]; then
  echo "Expected Formicary $expected, but $current is active. Check formicary-ci-update.service." >&2
  exit 1
fi
pid=$(systemctl show formicary.service --property=MainPID --value)
if [[ "$pid" == 0 ]] || [[ "$(readlink -f "/proc/$pid/exe")" != "$(readlink -f "$state/current/Formicary")" ]]; then
  echo "Formicary is not running the selected executable." >&2
  exit 1
fi
systemctl is-active --quiet formicary.service
echo "Formicary $current is running."
