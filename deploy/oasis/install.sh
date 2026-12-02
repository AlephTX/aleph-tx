#!/usr/bin/env bash
# Run from the built source snapshot on oasis: deploy/oasis/install.sh RELEASE SHA256 COMMIT
set -euo pipefail
cd -- "$(dirname -- "$0")/../.."
release=${1:?Pass a release ID}
source_sha=${2:?Pass the source archive SHA-256}
commit=${3:?Pass the base commit}
[[ "$release" =~ ^[0-9]{8}-[a-z0-9]{12}$ && "$source_sha" =~ ^[a-f0-9]{64}$ && "$commit" =~ ^[a-f0-9]{12,40}$ ]]
root=/opt/aleph-tx
dest="$root/releases/$release"
# The SPA is built off-host (make dashboard-build) so the VM needs no Node toolchain.
if [[ ! -f dashboard/dist/index.html ]]; then
  printf 'Missing dashboard/dist; run make dashboard-build before snapshotting.\n' >&2
  exit 1
fi

bash deploy/oasis/check-stopped-units.sh

for user in aleph-tx aleph-tx-trader; do
  if ! getent passwd "$user" >/dev/null; then
    sudo -n useradd --system --user-group --home-dir /nonexistent --shell /usr/sbin/nologin "$user"
  fi
done
sudo -n install -d -m 0755 "$root/releases" /etc/aleph-tx /etc/aleph-tx/prereg
sudo -n mkdir -m 0755 "$dest"
sudo -n install -d -m 0755 "$dest/bin" "$dest/lib" "$dest/dashboard" "$dest/examples" "$dest/scripts" "$dest/systemd"
sudo -n install -m 0755 feeder/feeder-app feeder/perp-capture \
  target/release/{arcus_xyz_basis,entropy_lighter_basis,arcus_rh_turnover,cross_venue,lighter_inventory_mm} "$dest/bin/"
sudo -n install -m 0644 src/native/lighter-signer-linux-amd64.so "$dest/lib/"
sudo -n install -m 0644 examples/{crypto_funding_paper,equity_basis_paper}.json "$dest/examples/"
sudo -n install -m 0644 deploy/oasis/{monitor,telemetry_store,alerts,sync_monitor_env}.py "$dest/"
sudo -n install -m 0755 deploy/oasis/rollback.sh "$dest/rollback.sh"
sudo -n install -m 0755 \
  scripts/{capture_timing,archive_public_capture,inventory_public_sources,quant_lakehouse,flywheel_sync,live_attribution,perp_rolling_runner,run_oos_validation_gate,ant_rth_replay,rth_ant_prereg_tool,onboard_exchange_env,verify_venue_readiness}.py \
  "$dest/scripts/"
sudo -n install -m 0644 deploy/oasis/*.service deploy/oasis/*.timer "$dest/systemd/"
sudo -n cp -R --no-preserve=ownership dashboard/dist/. "$dest/dashboard/"
sudo -n chmod -R u=rwX,go=rX "$dest/dashboard"
printf '{"id":"%s","source_sha256":"%s","base_commit":"%s"}\n' "$release" "$source_sha" "$commit" |
  sudo -n tee "$dest/release.json" >/dev/null

if [[ "${ALEPH_VERIFY_PORTABLE_RPATH:-1}" == "1" || "${ALEPH_PORTABLE_RELEASE:-0}" == "1" ]]; then
  if command -v readelf >/dev/null 2>&1; then
    for bin_name in arcus_xyz_basis entropy_lighter_basis arcus_rh_turnover cross_venue lighter_inventory_mm; do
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
/usr/bin/python3 -E -S -B "$dest/scripts/perp_rolling_runner.py" --help >/dev/null
/usr/bin/python3 -E -S -B "$dest/scripts/flywheel_sync.py" ship-public --help >/dev/null

# A dry replay checks the deployed executable and native loader before switching releases.
LD_LIBRARY_PATH="$dest/lib" "$dest/bin/cross_venue" perp-replay "$dest/examples/crypto_funding_paper.json" >/dev/null
if [[ ! -e /etc/aleph-tx/feeder.toml ]]; then
  sudo -n install -m 0644 deploy/oasis/feeder.toml /etc/aleph-tx/feeder.toml
fi
for unit in feeder monitor live arcus-xyz flywheel; do
  sudo -n install -m 0644 "deploy/oasis/aleph-tx-$unit.service" /etc/systemd/system/
done
sudo -n install -m 0644 deploy/oasis/aleph-tx-alert@.service /etc/systemd/system/
sudo -n install -m 0644 deploy/oasis/aleph-tx-flywheel.timer /etc/systemd/system/
for stream in crypto rwa bulk; do
  sudo -n install -m 0644 "deploy/oasis/aleph-perp-capture-$stream.service" /etc/systemd/system/
done
sudo -n install -m 0644 deploy/oasis/aleph-tx-telemetry.conf /etc/tmpfiles.d/aleph-tx-telemetry.conf
sudo -n systemd-tmpfiles --create /etc/tmpfiles.d/aleph-tx-telemetry.conf
# JavaScript rules need polkit >= 0.106 (Ubuntu 23.10+, Debian 13+).
sudo -n install -m 0644 deploy/oasis/50-aleph-tx-monitor.rules /etc/polkit-1/rules.d/
if [[ -d /etc/needrestart/conf.d ]]; then
  sudo -n install -m 0644 deploy/oasis/50-aleph-tx-needrestart.conf /etc/needrestart/conf.d/50-aleph-tx.conf
fi
# Emergency-stop token: generated once, root-only, read by systemd via EnvironmentFile.
if ! sudo -n grep -q '^ALEPH_MONITOR_CONTROL_TOKEN=' /etc/aleph-tx/monitor.env 2>/dev/null; then
  token=$(python3 -c 'import secrets; print(secrets.token_urlsafe(24))')
  printf 'ALEPH_MONITOR_CONTROL_TOKEN=%s\n' "$token" | sudo -n tee -a /etc/aleph-tx/monitor.env >/dev/null
  unset token
fi
sudo -n chmod 0600 /etc/aleph-tx/monitor.env

prev_release=""
if [[ -L "$root/current" ]]; then
  prev_release=$(readlink -f "$root/current" || true)
fi

sudo -n ln -s "$dest" "$root/.current-$release"
sudo -n mv -Tf "$root/.current-$release" "$root/current"
sudo -n systemctl daemon-reload
sudo -n systemctl enable aleph-tx-feeder.service aleph-tx-monitor.service
# Never restart aleph-perp-capture-* or aleph-tx-flywheel.timer during deploy.
sudo -n systemctl restart aleph-tx-feeder.service aleph-tx-monitor.service

if ! status_json=$(curl --fail --silent --show-error --retry 10 --retry-connrefused --retry-delay 1 --max-time 4 http://127.0.0.1:8765/api/status); then
  printf 'Health check failed after switching to %s.\n' "$release" >&2
  if [[ -n "$prev_release" && -d "$prev_release/systemd" ]]; then
    printf 'Auto-rolling back to %s...\n' "$(basename "$prev_release")" >&2
    bash deploy/oasis/rollback.sh "$(basename "$prev_release")"
  else
    printf 'No rollback-capable previous release found (prev_release=%s).\n' "${prev_release:-none}" >&2
  fi
  exit 1
fi
printf '%s\n' "$status_json" | jq .
