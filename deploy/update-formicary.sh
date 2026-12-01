#!/usr/bin/env bash
set -euo pipefail
umask 077

state=${1:?pass a deployment state directory}
release_url=${2:?pass the GitHub Release download base URL}
health_url=${3:?pass the local Formicary base URL}
database=${4:?pass the active Formicary SQLite path}
ref_url=${5:?pass the GitHub API URL for the production branch}
archive=formicary-linux-x86_64.tar.gz
manifest=formicary-linux-x86_64.sha256

mkdir -p "$state/releases"
exec 9>"$state/update.lock"
flock -n 9 || exit 0
previous=$(readlink -f "$state/current")
test -x "$previous/Formicary"

stage=$(mktemp -d "$state/.update.XXXXXXXX")
trap 'rm -rf -- "$stage"' EXIT
# The rolling GitHub asset URLs are reused by successive releases.
request_id=$(date +%s%N)
download() {
  curl --fail --silent --show-error --location --proto '=https' --proto-redir '=https' \
    --header 'Cache-Control: no-cache' --connect-timeout 10 --max-time 150 --output "$2" "$release_url/$1?formicary-update=$request_id"
}
download "$manifest" "$stage/manifest"
read -r digest revision extra < "$stage/manifest"
if [[ ! "$digest" =~ ^[a-f0-9]{64}$ || ! "$revision" =~ ^[a-f0-9]{40}$ || -n "$extra" ]]; then
  echo "Invalid release manifest" >&2
  exit 1
fi
if [[ -f "$previous/REVISION" && "$(< "$previous/REVISION")" == "$revision" ]]; then
  exit 0
fi
if [[ -f "$state/failed" && "$(< "$state/failed")" == "$digest" ]]; then
  exit 0
fi

download "$archive" "$stage/$archive"
printf '%s  %s\n' "$digest" "$stage/$archive" | sha256sum --check --status
mkdir "$stage/release"
tar -xzf "$stage/$archive" --directory "$stage/release" --no-same-owner --no-same-permissions
test -x "$stage/release/Formicary"
test -f "$stage/release/ui/index.html"
test "$(< "$stage/release/REVISION")" = "$revision"
head=$(curl --fail --silent --show-error --proto '=https' \
  --header 'Cache-Control: no-cache' --connect-timeout 10 --max-time 20 "$ref_url?formicary-update=$request_id" \
  | python3 -c 'import json, sys; print(json.load(sys.stdin)["object"]["sha"])')
if [[ "$head" != "$revision" ]]; then
  echo "Production branch advanced past $revision. Waiting for its tested package."
  exit 0
fi
schema=$(< "$stage/release/DB_SCHEMA")
[[ "$schema" =~ ^[0-9]+$ ]]

destination="$state/releases/$revision-$digest"
if [[ ! -d "$destination" ]]; then
  mv -T -- "$stage/release" "$destination"
fi

db_copy() {
  python3 - "$1" "$2" <<'PY'
from pathlib import Path
import sqlite3
import sys

source, target = map(Path, sys.argv[1:])
with sqlite3.connect(source.as_uri() + "?mode=ro", uri=True) as original:
    with sqlite3.connect(target) as copy:
        original.backup(copy)
PY
}

current_schema=$(python3 - "$database" <<'PY'
from pathlib import Path
import sqlite3
import sys

with sqlite3.connect(Path(sys.argv[1]).as_uri() + "?mode=ro", uri=True) as db:
    print(db.execute("PRAGMA user_version").fetchone()[0])
PY
)
if (( schema < current_schema )); then
  echo "Release $revision cannot read database schema $current_schema" >&2
  exit 1
fi
backup=""
if (( schema > current_schema )); then
  backup="$state/auth-before-$revision.sqlite3"
  sudo -n systemctl stop formicary.service
  if ! db_copy "$database" "$backup"; then
    sudo -n systemctl start formicary.service
    exit 1
  fi
fi

point_current() {
  ln -sf -- "$1" "$stage/current" &&
    mv -Tf -- "$stage/current" "$state/current"
}

healthy() {
  for ((attempt = 0; attempt < 30; attempt++)); do
    if systemctl is-active --quiet formicary.service \
      && curl --fail --silent --max-time 2 --output /dev/null "$health_url/api" \
      && curl --fail --silent --max-time 2 --output /dev/null "$health_url/ui/"; then
      return 0
    fi
    sleep 1
  done
  return 1
}

if point_current "$destination" && sudo -n systemctl restart formicary.service && healthy; then
  printf '%s\n' "$previous" > "$state/previous"
  printf '%s\n' "$revision" > "$state/active-revision"
  if [[ -n "$backup" ]]; then
    echo "Pre-migration database backup: $backup"
  fi
  echo "Activated Formicary $revision"
  exit 0
fi

printf '%s\n' "$digest" > "$state/failed"
echo "Formicary $revision failed health checks. Restoring $previous" >&2
sudo -n systemctl stop formicary.service
if [[ -n "$backup" ]]; then
  db_copy "$backup" "$database"
fi
point_current "$previous"
sudo -n systemctl start formicary.service
healthy || { echo "Previous Formicary release did not recover" >&2; exit 1; }
exit 1
