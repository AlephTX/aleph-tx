#!/usr/bin/env bash
# Shared by the source installer and the self-contained rollback command.
managed_units=(
  aleph-tx-feeder.service aleph-tx-monitor.service aleph-tx-live.service
  aleph-tx-arcus-xyz.service aleph-tx-pair-basis.service
  aleph-tx-flywheel.service aleph-tx-alert@.service
  aleph-tx-flywheel.timer aleph-perp-capture-crypto.service
  aleph-perp-capture-rwa.service aleph-perp-capture-bulk.service
)

lock_release_tree() {
  # An automatic rollback inherits the installer's open file description.
  if ! "$python_bin" -c 'import os, sys
try: same = os.path.samestat(os.fstat(9), os.stat(sys.argv[1]))
except OSError: same = False
sys.exit(not same)' "$root/releases"; then
    exec 9<"$root/releases"
  fi
  "$python_bin" -c 'import fcntl, sys
try: fcntl.flock(9, fcntl.LOCK_EX | fcntl.LOCK_NB)
except BlockingIOError: sys.exit("Release operation already in progress")'
}

release_manifest_id() {
  "$python_bin" -c 'import json, sys
with open(sys.argv[1]) as f: print(json.load(f)["id"])' "$1/release.json"
}

matches_snapshot() {
  "$python_bin" -c 'import json, sys
with open(sys.argv[1]) as f: m = json.load(f)
sys.exit((m.get("id"), m.get("source_sha256"), m.get("base_commit")) != tuple(sys.argv[2:]))' "$1/release.json" "$2" "$3" "$4"
}

has_unit_archive() {
  [[ -d "$1/systemd" && ! -L "$1/systemd" &&
     -s "$1/systemd/aleph-tx-feeder.service" && -s "$1/systemd/aleph-tx-monitor.service" ]]
}

is_verified_release() {
  local name=$1 cand="$root/releases/$1"
  [[ "$name" =~ ^[0-9]{8}-[a-z0-9]{12}$ &&
     -d "$cand" && ! -L "$cand" && ! -e "$cand/.staging" && -f "$cand/.verified" ]] &&
    has_unit_archive "$cand" && [[ $(cat "$cand/.verified") == "$name" ]] &&
    [[ $(release_manifest_id "$cand") == "$name" ]]
}

active_release_id() {
  curl --fail --silent --show-error --retry 10 --retry-connrefused --retry-delay 1 --max-time 4 "$status_url" |
    "$python_bin" -c 'import json, sys; print(json.load(sys.stdin)["release"]["id"])'
}

check_active_release() {
  local expected=$1 unit observed
  for unit in aleph-tx-feeder.service aleph-tx-monitor.service; do
    if ! run_priv systemctl is-active --quiet "$unit"; then
      printf '%s is not active\n' "$unit" >&2
      return 1
    fi
  done
  observed=$(active_release_id) || return 1
  if [[ "$observed" != "$expected" ]]; then
    printf 'stale status release.id=%s expected=%s\n' "$observed" "$expected" >&2
    return 1
  fi
}

write_release_marker() {
  printf '%s\n' "$2" | run_priv tee "$1.tmp" >/dev/null &&
    run_priv mv -f "$1.tmp" "$1"
}

is_masked_unit() {
  local path=$1 target
  [[ -L "$path" ]] || return 1
  target=$(readlink "$path" 2>/dev/null || true)
  [[ "$target" == "/dev/null" ]] && return 0
  [[ "$(readlink -f "$path" 2>/dev/null || true)" == "/dev/null" ]]
}

restore_unit_archive() {
  local target=$1 outgoing=$2 unit
  for unit in "${managed_units[@]}"; do
    if is_masked_unit "$systemd_dir/$unit"; then
      continue
    fi
    if [[ -f "$target/systemd/$unit" ]]; then
      run_priv install -m 0644 "$target/systemd/$unit" "$systemd_dir/" || return 1
    elif [[ -n "$outgoing" && -f "$outgoing/systemd/$unit" && -f "$systemd_dir/$unit" ]] &&
         cmp -s "$outgoing/systemd/$unit" "$systemd_dir/$unit"; then
      run_priv rm -f "$systemd_dir/$unit" || return 1
    fi
  done
}
