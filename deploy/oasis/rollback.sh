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
had_pending_rollback=0
pending_target=""
pending_from=""
if [[ -f "$intent" ]]; then
  had_pending_rollback=1
  {
    IFS= read -r pending_target || true
    IFS= read -r pending_from || true
  } < "$intent"
  if [[ -z "$release" ]]; then
    release=$pending_target
  fi
  if [[ "$pending_from" =~ ^[0-9]{8}-[a-z0-9]{12}$ ]] &&
     [[ "$release" == "$pending_target" || "$pending_from" != "$release" ]]; then
    current_name=$pending_from
    current_target="$root/releases/$pending_from"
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
if ! has_verified_release_markers "$release"; then
  printf 'Refusing rollback to unverified release (missing or mismatched %s/.verified).\n' "$target" >&2
  exit 1
fi

check_stopped_units() {
  if [[ -x "$script_dir/check-stopped-units.sh" || -f "$script_dir/check-stopped-units.sh" ]]; then
    bash "$script_dir/check-stopped-units.sh"
    return
  fi
  verify_stopped_trading_units
}

check_stopped_units
verify_release_sha256sums "$target" archive
validate_unit_archive "$target" "$systemd_dir"
plan_unit_archive
verify_release_unit_plan "$target" "$current_target"

unit_count=0
for unit in ${planned_unmasked_units[@]+"${planned_unmasked_units[@]}"}; do
  if [[ -f "$target/systemd/$unit" ]]; then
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

wrote_new_intent=0
if [[ "$had_pending_rollback" -eq 0 || "$release" != "$pending_target" ]]; then
  printf '%s\n%s\n' "$release" "$current_name" | run_priv tee "$intent.tmp" >/dev/null
  run_priv mv -f "$intent.tmp" "$intent"
  wrote_new_intent=1
fi
if ! apply_planned_unit_archive "$target" "$current_target"; then
  if [[ "$wrote_new_intent" -eq 1 && "$unit_archive_mutated" -eq 0 ]]; then
    if [[ "$had_pending_rollback" -eq 1 ]]; then
      printf '%s\n%s\n' "$pending_target" "$pending_from" | run_priv tee "$intent.tmp" >/dev/null
      run_priv mv -f "$intent.tmp" "$intent"
    else
      run_priv rm -f "$intent"
    fi
  fi
  exit 1
fi
# Re-verify all trading units right before flipping current or touching systemd so a
# late-starting trading service never runs concurrently with rollback cutover.
if ! verify_stopped_trading_units; then
  printf 'Trading unit became active before switching current to %s; aborting rollback switch and keeping %s.\n' "$release" "$intent" >&2
  exit 1
fi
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
