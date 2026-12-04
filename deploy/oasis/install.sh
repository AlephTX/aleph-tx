#!/usr/bin/env bash
# Run from the built source snapshot on oasis: deploy/oasis/install.sh RELEASE SHA256 COMMIT
set -euo pipefail
script_dir="$(cd -- "$(dirname -- "$0")" && pwd)"
cd -- "$script_dir/../.."
release=${1:?Pass a release ID}
source_sha=${2:?Pass the source archive SHA-256}
commit=${3:?Pass the base commit}
[[ "$release" =~ ^[0-9]{8}-[a-z0-9]{12}$ && "$source_sha" =~ ^[a-f0-9]{64}$ && "$commit" =~ ^[a-f0-9]{12,40}$ ]]

root="${ALEPH_ROOT:-/opt/aleph-tx}"
etc_dir="${ALEPH_ETC_DIR:-/etc/aleph-tx}"
prereg_dir="${ALEPH_PREREG_DIR:-/etc/aleph-tx/prereg}"
systemd_dir="${ALEPH_SYSTEMD_DIR:-/etc/systemd/system}"
tmpfiles_dir="${ALEPH_TMPFILES_DIR:-/etc/tmpfiles.d}"
polkit_dir="${ALEPH_POLKIT_DIR:-/etc/polkit-1/rules.d}"
needrestart_dir="${ALEPH_NEEDRESTART_DIR:-/etc/needrestart/conf.d}"
status_url="${ALEPH_STATUS_URL:-http://127.0.0.1:8765/api/status}"
python_bin="${ALEPH_PYTHON_BIN:-/usr/bin/python3}"
dest="$root/releases/$release"

run_priv() {
  if [[ "${ALEPH_NO_SUDO:-0}" == "1" || "${EUID:-$(id -u)}" -eq 0 ]]; then
    "$@"
  else
    sudo -n "$@"
  fi
}

# The SPA is built off-host (make dashboard-build) so the VM needs no Node toolchain.
if [[ ! -f dashboard/dist/index.html ]]; then
  printf 'Missing dashboard/dist; run make dashboard-build before snapshotting.\n' >&2
  exit 1
fi

bash "$script_dir/check-stopped-units.sh"

if [[ "${ALEPH_SKIP_USERADD:-0}" != "1" ]]; then
  for user in aleph-tx aleph-tx-trader; do
    if ! getent passwd "$user" >/dev/null; then
      run_priv useradd --system --user-group --home-dir /nonexistent --shell /usr/sbin/nologin "$user"
    fi
  done
fi

run_priv install -d -m 0755 "$root/releases" "$etc_dir" "$prereg_dir"
run_priv mkdir -m 0755 "$dest"
run_priv touch "$dest/.staging"
run_priv install -d -m 0755 "$dest/bin" "$dest/lib" "$dest/dashboard" "$dest/examples" "$dest/scripts" "$dest/systemd"

release_bins=(arcus_xyz_basis entropy_lighter_basis arcus_rh_turnover cross_venue lighter_inventory_mm)
if [[ -f target/release/track01_track02_shadow ]]; then
  release_bins+=(track01_track02_shadow)
fi
bin_paths=(feeder/feeder-app feeder/perp-capture)
for bin_name in "${release_bins[@]}"; do
  bin_paths+=("target/release/$bin_name")
done
run_priv install -m 0755 "${bin_paths[@]}" "$dest/bin/"
run_priv install -m 0644 src/native/lighter-signer-linux-amd64.so "$dest/lib/"
run_priv install -m 0644 examples/{crypto_funding_paper,equity_basis_paper}.json "$dest/examples/"
run_priv install -m 0644 deploy/oasis/{monitor,telemetry_store,alerts,sync_monitor_env}.py "$dest/"
run_priv install -m 0755 deploy/oasis/rollback.sh "$dest/rollback.sh"
run_priv install -m 0755 \
  scripts/{capture_timing,archive_public_capture,inventory_public_sources,quant_lakehouse,flywheel_sync,live_attribution,perp_rolling_runner,run_oos_validation_gate,ant_rth_replay,rth_ant_prereg_tool,onboard_exchange_env,verify_venue_readiness,aleph_sealed_eval_gateway,dead_hypothesis_gate}.py \
  "$dest/scripts/"
run_priv install -m 0644 deploy/oasis/*.service deploy/oasis/*.timer "$dest/systemd/"
run_priv cp -R --no-preserve=ownership dashboard/dist/. "$dest/dashboard/"
run_priv chmod -R u=rwX,go=rX "$dest/dashboard"
printf '{"id":"%s","source_sha256":"%s","base_commit":"%s"}\n' "$release" "$source_sha" "$commit" |
  run_priv tee "$dest/release.json" >/dev/null

if [[ "${ALEPH_VERIFY_PORTABLE_RPATH:-1}" == "1" || "${ALEPH_PORTABLE_RELEASE:-0}" == "1" ]]; then
  if command -v readelf >/dev/null 2>&1; then
    for bin_name in "${release_bins[@]}"; do
      rpath_dump=$(readelf -d "$dest/bin/$bin_name" 2>/dev/null || true)
      if grep -E '(/Users/|/home/|/tmp/|/__w/)' <<< "$rpath_dump" >/dev/null; then
        printf 'Non-portable DT_RPATH/DT_RUNPATH detected in %s\n' "$dest/bin/$bin_name" >&2
        exit 1
      fi
    done
  else
    printf 'Warning: readelf not found; skipping portable RPATH verification.\n' >&2
  fi
fi

# Check the staged Python entry points with imports limited to the release and standard library.
"$python_bin" -E -S -B "$dest/scripts/perp_rolling_runner.py" --help >/dev/null
"$python_bin" -E -S -B "$dest/scripts/flywheel_sync.py" ship-public --help >/dev/null
"$python_bin" -E -S -B "$dest/scripts/aleph_sealed_eval_gateway.py" --help >/dev/null

# A dry replay checks the deployed executable and native loader before switching releases.
LD_LIBRARY_PATH="$dest/lib" "$dest/bin/cross_venue" perp-replay "$dest/examples/crypto_funding_paper.json" >/dev/null

# Preserve legacy previous-release systemd units before overwriting $systemd_dir.
prev_release=""
if [[ -L "$root/current" ]]; then
  prev_release=$(readlink -f "$root/current" || true)
  if [[ -n "$prev_release" && -d "$prev_release" && ! -d "$prev_release/systemd" ]]; then
    shopt -s nullglob
    legacy_units=("$systemd_dir/"aleph-tx-*.service "$systemd_dir/"aleph-tx-*.timer "$systemd_dir/"aleph-perp-capture-*.service)
    shopt -u nullglob
    if [[ "${#legacy_units[@]}" -gt 0 ]]; then
      run_priv install -d -m 0755 "$prev_release/systemd"
      run_priv install -m 0644 "${legacy_units[@]}" "$prev_release/systemd/"
    fi
  fi
  if [[ -n "$prev_release" && -d "$prev_release/systemd" && ! -e "$prev_release/.staging" && ! -f "$prev_release/.verified" ]]; then
    printf '%s\n' "$(basename "$prev_release")" | run_priv tee "$prev_release/.verified.tmp" >/dev/null
    run_priv mv -f "$prev_release/.verified.tmp" "$prev_release/.verified"
  fi
fi

if [[ ! -e "$etc_dir/feeder.toml" ]]; then
  run_priv install -m 0644 deploy/oasis/feeder.toml "$etc_dir/feeder.toml"
fi
for unit in feeder monitor live arcus-xyz flywheel; do
  run_priv install -m 0644 "deploy/oasis/aleph-tx-$unit.service" "$systemd_dir/"
done
run_priv install -m 0644 deploy/oasis/aleph-tx-alert@.service "$systemd_dir/"
run_priv install -m 0644 deploy/oasis/aleph-tx-flywheel.timer "$systemd_dir/"
for stream in crypto rwa bulk; do
  run_priv install -m 0644 "deploy/oasis/aleph-perp-capture-$stream.service" "$systemd_dir/"
done
run_priv install -d -m 0755 "$tmpfiles_dir" "$polkit_dir"
run_priv install -m 0644 deploy/oasis/aleph-tx-telemetry.conf "$tmpfiles_dir/aleph-tx-telemetry.conf"
run_priv systemd-tmpfiles --create "$tmpfiles_dir/aleph-tx-telemetry.conf"
# JavaScript rules need polkit >= 0.106 (Ubuntu 23.10+, Debian 13+).
run_priv install -m 0644 deploy/oasis/50-aleph-tx-monitor.rules "$polkit_dir/"
if [[ -d "$needrestart_dir" ]]; then
  run_priv install -m 0644 deploy/oasis/50-aleph-tx-needrestart.conf "$needrestart_dir/50-aleph-tx.conf"
fi
# Emergency-stop token: generated once, root-only, read by systemd via EnvironmentFile.
if ! run_priv grep -q '^ALEPH_MONITOR_CONTROL_TOKEN=' "$etc_dir/monitor.env" 2>/dev/null; then
  token=$("$python_bin" -c 'import secrets; print(secrets.token_urlsafe(24))')
  printf 'ALEPH_MONITOR_CONTROL_TOKEN=%s\n' "$token" | run_priv tee -a "$etc_dir/monitor.env" >/dev/null
  unset token
fi
run_priv chmod 0600 "$etc_dir/monitor.env"

rollback_on_failure() {
  local reason=$1
  printf 'Health verification failed after switching to %s: %s\n' "$release" "$reason" >&2
  if [[ -n "$prev_release" && -d "$prev_release/systemd" ]]; then
    printf 'Auto-rolling back to %s...\n' "$(basename "$prev_release")" >&2
    bash "$script_dir/rollback.sh" "$(basename "$prev_release")" || true
  else
    printf 'No rollback-capable previous release found (prev_release=%s).\n' "${prev_release:-none}" >&2
  fi
  exit 1
}

run_priv ln -s "$dest" "$root/.current-$release"
run_priv mv -Tf "$root/.current-$release" "$root/current"

set +e
run_priv systemctl daemon-reload
reload_rc=$?
if [[ "$reload_rc" -ne 0 ]]; then
  set -e
  rollback_on_failure "systemctl daemon-reload exited $reload_rc"
fi

run_priv systemctl enable aleph-tx-feeder.service aleph-tx-monitor.service
enable_rc=$?
if [[ "$enable_rc" -ne 0 ]]; then
  set -e
  rollback_on_failure "systemctl enable exited $enable_rc"
fi

# Never restart aleph-perp-capture-* or aleph-tx-flywheel.timer during deploy.
run_priv systemctl restart aleph-tx-feeder.service aleph-tx-monitor.service
restart_rc=$?
if [[ "$restart_rc" -ne 0 ]]; then
  set -e
  rollback_on_failure "systemctl restart exited $restart_rc"
fi

for unit in aleph-tx-feeder.service aleph-tx-monitor.service; do
  if ! run_priv systemctl is-active --quiet "$unit"; then
    set -e
    rollback_on_failure "$unit is not active after restart"
  fi
done

status_json=$(curl --fail --silent --show-error --retry 10 --retry-connrefused --retry-delay 1 --max-time 4 "$status_url")
curl_rc=$?
set -e
if [[ "$curl_rc" -ne 0 ]]; then
  rollback_on_failure "curl $status_url exited $curl_rc"
fi

if ! observed_id=$("$python_bin" -c 'import json, sys; d = json.load(sys.stdin); r = d.get("release") or {}; print(r.get("id") or "")' <<< "$status_json" 2>/dev/null); then
  rollback_on_failure "malformed JSON from $status_url"
fi
if [[ "$observed_id" != "$release" ]]; then
  rollback_on_failure "stale status release.id=${observed_id:-empty} expected=$release"
fi

run_priv rm -f "$dest/.staging"
printf '%s\n' "$release" | run_priv tee "$dest/.verified.tmp" >/dev/null
run_priv mv -f "$dest/.verified.tmp" "$dest/.verified"
if [[ -n "$prev_release" && "$prev_release" != "$dest" ]]; then
  printf '%s\n' "$(basename "$prev_release")" | run_priv tee "$root/.previous_verified_release.tmp" >/dev/null
  run_priv mv -f "$root/.previous_verified_release.tmp" "$root/.previous_verified_release"
fi

if command -v jq >/dev/null 2>&1; then
  printf '%s\n' "$status_json" | jq .
else
  printf '%s\n' "$status_json"
fi
