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

is_mask_file() {
  local path=$1 target
  if [[ -L "$path" ]]; then
    target=$(readlink "$path" 2>/dev/null || true)
    [[ "$target" == "/dev/null" ]] && return 0
    [[ "$(readlink -f "$path" 2>/dev/null || true)" == "/dev/null" ]] && return 0
    return 1
  fi
  # Per systemd.unit(5), an empty (0-byte) regular file in /etc or /run masks the unit.
  [[ -f "$path" && ! -s "$path" ]]
}

# Verify a unit's effective mask status across $systemd_dir, $ALEPH_RUNTIME_SYSTEMD_DIR, and systemd.
# Returns:
#   0 = verified masked and inactive/failed (must NOT write, overwrite, shadow, or delete $systemd_dir/$unit)
#   1 = verified unmasked (safe to install/restore/compare $systemd_dir/$unit)
#   2 = fail closed (systemctl unavailable/error, masked while active/deactivating, or unknown mask source)
unit_mask_guard() {
  local unit=$1
  local etc_path="$systemd_dir/$unit"
  local runtime_dir="${ALEPH_RUNTIME_SYSTEMD_DIR:-/run/systemd/system}"
  local run_path="$runtime_dir/$unit"
  local etc_masked=0 run_masked=0 etc_exists=0
  if is_mask_file "$etc_path"; then
    etc_masked=1
  fi
  if [[ -e "$etc_path" || -L "$etc_path" ]]; then
    etc_exists=1
  fi
  if [[ "$etc_exists" -eq 0 ]] && is_mask_file "$run_path"; then
    run_masked=1
  fi

  if ! command -v systemctl >/dev/null 2>&1; then
    printf 'Cannot verify systemd mask state for %s (systemctl not found).\n' "$unit" >&2
    return 2
  fi

  local query_unit="$unit"
  if [[ "$unit" == *@.* ]]; then
    # systemctl show requires an instantiated unit name for templates (e.g. aleph-tx-alert@.service).
    query_unit="${unit/@./@aleph-mask-probe.}"
  fi

  local rc=0 properties="" load="" active="" file_state=""
  properties=$(systemctl show -p LoadState -p ActiveState -p UnitFileState "$query_unit") || rc=$?
  load=$(sed -n 's/^LoadState=//p' <<< "$properties")
  active=$(sed -n 's/^ActiveState=//p' <<< "$properties")
  file_state=$(sed -n 's/^UnitFileState=//p' <<< "$properties")

  if [[ ( "$rc" -ne 0 && "$rc" -ne 4 ) || -z "$load" || -z "$active" ]]; then
    printf 'Cannot verify systemd mask state for %s (rc=%s load=%s active=%s file_state=%s).\n' \
      "$unit" "$rc" "${load:-missing}" "${active:-missing}" "${file_state:-missing}" >&2
    return 2
  fi

  local systemd_masked=0
  if [[ "$load" == "masked" || "$file_state" == "masked" || "$file_state" == "masked-runtime" ]]; then
    systemd_masked=1
  fi

  if [[ "$systemd_masked" -eq 1 || "$etc_masked" -eq 1 || "$run_masked" -eq 1 ]]; then
    if [[ "$active" != "inactive" && "$active" != "failed" ]]; then
      printf 'Refusing to modify masked unit %s with unexpected ActiveState=%s (LoadState=%s UnitFileState=%s).\n' \
        "$unit" "$active" "$load" "${file_state:-unknown}" >&2
      return 2
    fi
    if [[ "$etc_masked" -eq 1 || "$run_masked" -eq 1 ]]; then
      return 0
    fi
    printf 'Unit %s is masked (LoadState=%s UnitFileState=%s) via an unverified mask source outside %s and %s; refusing to overwrite or shadow.\n' \
      "$unit" "$load" "${file_state:-unknown}" "$systemd_dir" "$runtime_dir" >&2
    return 2
  fi

  return 1
}

verify_unit_mask_guards() {
  local unit guard_rc
  for unit in "${managed_units[@]}"; do
    guard_rc=0
    unit_mask_guard "$unit" || guard_rc=$?
    if [[ "$guard_rc" -ne 0 && "$guard_rc" -ne 1 ]]; then
      return 1
    fi
  done
}

restore_unit_archive() {
  local target=$1 outgoing=$2 unit guard_rc
  local -a unmasked_units=()
  # Two-pass update: verify every managed unit's mask state BEFORE mutating any file in $systemd_dir.
  for unit in "${managed_units[@]}"; do
    guard_rc=0
    unit_mask_guard "$unit" || guard_rc=$?
    if [[ "$guard_rc" -eq 0 ]]; then
      continue
    elif [[ "$guard_rc" -eq 1 ]]; then
      unmasked_units+=("$unit")
    else
      return 1
    fi
  done
  for unit in "${unmasked_units[@]}"; do
    if [[ -f "$target/systemd/$unit" ]]; then
      run_priv install -m 0644 "$target/systemd/$unit" "$systemd_dir/" || return 1
    elif [[ -n "$outgoing" && -f "$outgoing/systemd/$unit" && -f "$systemd_dir/$unit" ]] &&
         cmp -s "$outgoing/systemd/$unit" "$systemd_dir/$unit"; then
      run_priv rm -f "$systemd_dir/$unit" || return 1
    fi
  done
}
