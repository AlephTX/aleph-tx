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

current_name=""
if [[ -L "$root/current" ]]; then
  current_target=$(readlink -f "$root/current" || true)
  if [[ -n "$current_target" ]]; then
    current_name=$(basename "$current_target")
  fi
fi

is_verified_release() {
  local name=$1
  local cand="$root/releases/$name"
  local verified_id=""
  [[ -n "$name" && "$name" != */* && "$name" != "." && "$name" != ".." ]] || return 1
  [[ -d "$cand" && ! -e "$cand/.staging" && -d "$cand/systemd" && -f "$cand/.verified" ]] || return 1
  verified_id=$(head -n 1 "$cand/.verified" | tr -d '[:space:]')
  [[ "$verified_id" == "$name" ]]
}

if [[ -z "$release" ]]; then
  if [[ ! -d "$root/releases" ]]; then
    printf 'Releases directory not found: %s\n' "$root/releases" >&2
    exit 1
  fi
  if [[ -f "$root/.previous_verified_release" ]]; then
    recorded=$(head -n 1 "$root/.previous_verified_release" | tr -d '[:space:]')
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

shopt -s nullglob
unit_files=("$target/systemd/"*.service "$target/systemd/"*.timer)
shopt -u nullglob
if [[ "${#unit_files[@]}" -eq 0 ]]; then
  printf 'No archived .service or .timer units found in %s/systemd\n' "$target" >&2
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
    aleph-tx-entropy-lighter.service
    aleph-tx-arcus-rh.service
  )
  local unit rc properties load active
  for unit in "${units[@]}"; do
    rc=0
    properties=$(systemctl show -p LoadState -p ActiveState "$unit") || rc=$?
    load=$(sed -n 's/^LoadState=//p' <<< "$properties")
    active=$(sed -n 's/^ActiveState=//p' <<< "$properties")
    case "$rc/$load/$active" in
      0/loaded/inactive|0/loaded/failed|0/not-found/inactive|4/not-found/inactive) ;;
      *) printf 'Cannot verify stopped unit %s (rc=%s load=%s active=%s).\n' "$unit" "$rc" "$load" "$active" >&2; exit 1 ;;
    esac
  done
}

check_stopped_units

if [[ "$dry_run" -eq 1 ]]; then
  printf '[dry-run] target=%s\n' "$target"
  printf '[dry-run] restore %d unit file(s) from %s/systemd to %s\n' "${#unit_files[@]}" "$target" "$systemd_dir"
  printf '[dry-run] switch symlink %s/current -> %s\n' "$root" "$target"
  printf '[dry-run] systemctl daemon-reload\n'
  printf '[dry-run] systemctl restart aleph-tx-feeder.service aleph-tx-monitor.service\n'
  printf '[dry-run] verify %s\n' "$status_url"
  exit 0
fi

run_priv install -m 0644 "${unit_files[@]}" "$systemd_dir/"
run_priv ln -s "$target" "$root/.current-rollback-$release"
run_priv mv -Tf "$root/.current-rollback-$release" "$root/current"
run_priv systemctl daemon-reload
# Never restart aleph-perp-capture-* or aleph-tx-flywheel.timer during rollback.
run_priv systemctl restart aleph-tx-feeder.service aleph-tx-monitor.service
for unit in aleph-tx-feeder.service aleph-tx-monitor.service; do
  run_priv systemctl is-active --quiet "$unit"
done

status_json=$(curl --fail --silent --show-error --retry 10 --retry-connrefused --retry-delay 1 --max-time 4 "$status_url")
if [[ -f "$target/release.json" ]] && command -v "$python_bin" >/dev/null 2>&1; then
  observed_id=$("$python_bin" -c 'import json, sys; d = json.load(sys.stdin); r = d.get("release") or {}; print(r.get("id") or "")' <<< "$status_json")
  if [[ "$observed_id" != "$release" ]]; then
    printf 'Rollback verification failed: stale release.id=%s expected=%s\n' "${observed_id:-empty}" "$release" >&2
    exit 1
  fi
fi
if command -v jq >/dev/null 2>&1; then
  printf '%s\n' "$status_json" | jq .
else
  printf '%s\n' "$status_json"
fi
