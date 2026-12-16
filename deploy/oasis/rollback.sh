#!/usr/bin/env bash
# Atomic full-state rollback for oasis: deploy/oasis/rollback.sh [--dry-run] [RELEASE]
set -euo pipefail

usage() {
  printf 'Usage: %s [--dry-run] [RELEASE]\n' "$0" >&2
}

dry_run=0
release=""
while [[ "$#" -gt 0 ]]; do
  case "$1" in
    --dry-run)
      dry_run=1
      shift
      ;;
    -h|--help)
      usage
      exit 0
      ;;
    -*)
      printf 'Unknown option: %s\n' "$1" >&2
      usage
      exit 2
      ;;
    *)
      if [[ -n "$release" ]]; then
        printf 'Unexpected extra argument: %s\n' "$1" >&2
        usage
        exit 2
      fi
      release="$1"
      shift
      ;;
  esac
done

root="${ALEPH_ROOT:-/opt/aleph-tx}"
systemd_dir="${ALEPH_SYSTEMD_DIR:-/etc/systemd/system}"
status_url="${ALEPH_STATUS_URL:-http://127.0.0.1:8765/api/status}"
python_bin="${ALEPH_PYTHON_BIN:-/usr/bin/python3}"
script_dir="$(cd -- "$(dirname -- "$0")" && pwd)"

run_priv() {
  if [[ "${ALEPH_NO_SUDO:-0}" == "1" || "${EUID:-$(id -u)}" -eq 0 ]]; then
    "$@"
  else
    sudo -n "$@"
  fi
}

source "$script_dir/release-state.sh"
if [[ ! -d "$root/releases" ]]; then
  printf 'Releases directory not found: %s\n' "$root/releases" >&2
  exit 1
fi
lock_release_tree
current_name=""
current_target=""
if [[ -L "$root/current" ]]; then
  resolved=$(readlink -f "$root/current" || true)
  if [[ -n "$resolved" && -d "$resolved" && "$(dirname "$resolved")" == "$(readlink -f "$root/releases")" ]]; then
    current_target=$resolved
    current_name=$(basename "$resolved")
  fi
fi

intent="$root/.pending_rollback"
pending_target=""
if [[ -f "$intent" ]]; then
  {
    IFS= read -r pending_target
    IFS= read -r pending_from
  } < "$intent"
  if [[ -z "$release" || "$release" == "$pending_target" ]]; then
    release=$pending_target
    if [[ "$pending_from" =~ ^[0-9]{8}-[a-z0-9]{12}$ ]]; then
      current_name=$pending_from
      current_target="$root/releases/$pending_from"
    fi
  fi
fi

if [[ -z "$release" ]]; then
  if [[ -f "$root/.previous_verified_release" ]]; then
    recorded=$(cat "$root/.previous_verified_release")
    if [[ "$recorded" != "$current_name" ]] && is_verified_release "$recorded"; then
      release="$recorded"
    fi
  fi
  if [[ -z "$release" ]]; then
    # Pick the newest verified (non-.staging + matching .verified marker) release other than active.
    while IFS= read -r candidate; do
      name=$(basename "$candidate")
      [[ "$name" != "$current_name" ]] || continue
      is_verified_release "$name" || continue
      release="$name"
      break
    done < <(ls -1dt "$root/releases"/* 2>/dev/null || true)
  fi
fi

if [[ -z "$release" || "$release" == */* || "$release" == "." || "$release" == ".." ]]; then
  printf 'Could not determine a valid target rollback release.\n' >&2
  exit 1
fi

target="$root/releases/$release"
if [[ -e "$target/.staging" ]]; then
  printf 'Refusing rollback to incomplete staging release: %s\n' "$target" >&2
  exit 1
fi
if [[ ! -d "$target" || ! -d "$target/systemd" ]]; then
  printf 'Missing release or archived systemd directory: %s/systemd\n' "$target" >&2
  exit 1
fi
if ! is_verified_release "$release"; then
  printf 'Refusing rollback to unverified release (missing or mismatched %s/.verified).\n' "$target" >&2
  exit 1
fi

check_stopped_units() {
  if [[ -x "$script_dir/check-stopped-units.sh" || -f "$script_dir/check-stopped-units.sh" ]]; then
    bash "$script_dir/check-stopped-units.sh"
    return
  fi
  local units=(
    aleph-tx-live.service
    aleph-tx-arcus-xyz.service
    aleph-tx-pair-basis.service
    aleph-tx-entropy-lighter.service
    aleph-tx-arcus-rh.service
    aleph-tx-arcus-core-mu.service
    aleph-tx-xyz-lighter.service
  )
  local unit rc properties load active
  for unit in "${units[@]}"; do
    rc=0
    properties=$(systemctl show -p LoadState -p ActiveState "$unit") || rc=$?
    load=$(sed -n 's/^LoadState=//p' <<< "$properties")
    active=$(sed -n 's/^ActiveState=//p' <<< "$properties")
    case "$rc/$load/$active" in
      0/loaded/inactive|0/loaded/failed|0/masked/inactive|0/masked/failed|0/not-found/inactive|4/not-found/inactive) ;;
      *) printf 'Cannot verify stopped unit %s (rc=%s load=%s active=%s).\n' "$unit" "$rc" "$load" "$active" >&2; exit 1 ;;
    esac
  done
}

check_stopped_units
verify_unit_mask_guards

unit_count=0
for unit in "${managed_units[@]}"; do
  guard_rc=0
  unit_mask_guard "$unit" || guard_rc=$?
  if [[ "$guard_rc" -eq 1 && -f "$target/systemd/$unit" ]]; then
    unit_count=$((unit_count+1))
  fi
done

if [[ "$dry_run" -eq 1 ]]; then
  printf '[dry-run] target=%s\n' "$target"
  printf '[dry-run] restore %d unit file(s) from %s/systemd to %s\n' "$unit_count" "$target" "$systemd_dir"
  printf '[dry-run] switch symlink %s/current -> %s\n' "$root" "$target"
  printf '[dry-run] systemctl daemon-reload\n'
  printf '[dry-run] systemctl restart aleph-tx-feeder.service aleph-tx-monitor.service\n'
  printf '[dry-run] verify %s\n' "$status_url"
  exit 0
fi

if [[ "$release" != "$pending_target" ]]; then
  printf '%s\n%s\n' "$release" "$current_name" | run_priv tee "$intent.tmp" >/dev/null
  run_priv mv -f "$intent.tmp" "$intent"
fi
restore_unit_archive "$target" "$current_target"
run_priv ln -sfn "$target" "$root/.current-rollback-$release"
run_priv mv -Tf "$root/.current-rollback-$release" "$root/current"
run_priv systemctl daemon-reload
# Never restart aleph-perp-capture-* or aleph-tx-flywheel.timer during rollback.
run_priv systemctl restart aleph-tx-feeder.service aleph-tx-monitor.service
check_active_release "$release"
if [[ -n "$current_name" && "$current_name" != "$release" ]] && is_verified_release "$current_name"; then
  write_release_marker "$root/.previous_verified_release" "$current_name"
fi
run_priv rm -f "$intent"
printf 'Verified rollback to %s.\n' "$release"
