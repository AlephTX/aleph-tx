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
release_layout="${ALEPH_RELEASE_LAYOUT:-current}"
case "$release_layout" in
  current|lean_pair_basis) ;;
  *)
    printf 'Unsupported ALEPH_RELEASE_LAYOUT=%s (expected current or lean_pair_basis).\n' "$release_layout" >&2
    exit 1
    ;;
esac
dest="$root/releases/$release"

run_priv() {
  if [[ "${ALEPH_NO_SUDO:-0}" == "1" || "${EUID:-$(id -u)}" -eq 0 ]]; then
    "$@"
  else
    sudo -n "$@"
  fi
}

source "$script_dir/release-state.sh"

generate_release_sha256sums() {
  local rel_dir=$1
  local layout=${2:-$release_layout}
  local -a targets=()
  local entry base
  if [[ -L "$rel_dir/bin" || ! -d "$rel_dir/bin" ]]; then
    printf 'Invalid release bin directory in %s\n' "$rel_dir" >&2
    return 1
  fi
  while IFS= read -r -d '' entry; do
    base="${entry#"$rel_dir/bin/"}"
    if [[ ! "$base" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ || "$base" == *$'\n'* || "$base" == *".."* || -L "$entry" || ! -f "$entry" ]]; then
      printf 'Invalid, hidden, non-regular, or symlinked release binary: %s\n' "$entry" >&2
      return 1
    fi
    targets+=("bin/$base")
  done < <(LC_ALL=C find "$rel_dir/bin" -maxdepth 1 -mindepth 1 -print0)
  if [[ ${#targets[@]} -gt 0 ]]; then
    local -a sorted_targets=()
    while IFS= read -r entry; do
      [[ -n "$entry" ]] && sorted_targets+=("$entry")
    done < <(printf '%s\n' "${targets[@]}" | LC_ALL=C sort)
    targets=("${sorted_targets[@]}")
  fi
  if [[ "$layout" == "lean_pair_basis" ]]; then
    if [[ -L "$rel_dir/lib" || -e "$rel_dir/lib/lighter-signer-linux-amd64.so" || -L "$rel_dir/lib/lighter-signer-linux-amd64.so" ]]; then
      printf 'Unexpected native signer or symlinked lib directory in lean_pair_basis release %s\n' "$rel_dir" >&2
      return 1
    fi
    if [[ ${#targets[@]} -eq 0 ]]; then
      printf 'No release binaries found for SHA256SUMS in %s\n' "$rel_dir" >&2
      return 1
    fi
  else
    if [[ -L "$rel_dir/lib" || -L "$rel_dir/lib/lighter-signer-linux-amd64.so" || ! -f "$rel_dir/lib/lighter-signer-linux-amd64.so" ]]; then
      printf 'Missing or symlinked native signer in %s/lib\n' "$rel_dir" >&2
      return 1
    fi
    targets+=("lib/lighter-signer-linux-amd64.so")
    if [[ ${#targets[@]} -le 1 ]]; then
      printf 'No release binaries found for SHA256SUMS in %s\n' "$rel_dir" >&2
      return 1
    fi
  fi
  (cd "$rel_dir" && LC_ALL=C sha256_gen "${targets[@]}") | run_priv tee "$rel_dir/SHA256SUMS" >/dev/null
  run_priv chmod 0644 "$rel_dir/SHA256SUMS"
}

verify_release_ldd() {
  local rel_dir=$1
  local layout=${2:-$release_layout}
  local default_check_ldd=0
  if [[ "$(uname -s)" == "Linux" ]]; then
    default_check_ldd=1
  fi
  if [[ "${ALEPH_INSTALL_CHECK_LDD:-$default_check_ldd}" != "1" ]]; then
    return 0
  fi
  if ! command -v ldd >/dev/null 2>&1; then
    printf 'Required ldd binary not found while dynamic-dependency verification is enabled.\n' >&2
    return 1
  fi
  local -a check_targets=()
  local bin_path base ldd_out ldd_rc
  if [[ -L "$rel_dir/bin" || ! -d "$rel_dir/bin" ]]; then
    printf 'ldd check failed: missing or symlinked bin directory in %s\n' "$rel_dir" >&2
    return 1
  fi
  while IFS= read -r -d '' bin_path; do
    base="${bin_path#"$rel_dir/bin/"}"
    if [[ ! "$base" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ || "$base" == *$'\n'* || "$base" == *".."* || -L "$bin_path" || ! -f "$bin_path" ]]; then
      printf 'ldd check failed: invalid, hidden, non-regular, or symlinked target %s\n' "$bin_path" >&2
      return 1
    fi
    check_targets+=("$bin_path")
  done < <(LC_ALL=C find "$rel_dir/bin" -maxdepth 1 -mindepth 1 -print0)
  if [[ "$layout" == "lean_pair_basis" ]]; then
    if [[ -L "$rel_dir/lib" || -e "$rel_dir/lib/lighter-signer-linux-amd64.so" || -L "$rel_dir/lib/lighter-signer-linux-amd64.so" ]]; then
      printf 'ldd check failed: unexpected native signer or symlinked lib directory in lean_pair_basis release %s\n' "$rel_dir" >&2
      return 1
    fi
  elif [[ -e "$rel_dir/lib/lighter-signer-linux-amd64.so" || -L "$rel_dir/lib/lighter-signer-linux-amd64.so" ]]; then
    check_targets+=("$rel_dir/lib/lighter-signer-linux-amd64.so")
  fi
  if [[ ${#check_targets[@]} -eq 0 ]]; then
    printf 'ldd check failed: no binaries or signer found in %s\n' "$rel_dir" >&2
    return 1
  fi
  for bin_path in "${check_targets[@]}"; do
    if [[ -L "$bin_path" || ! -f "$bin_path" ]]; then
      printf 'ldd check failed: non-regular or symlinked target %s\n' "$bin_path" >&2
      return 1
    fi
    ldd_out=""
    ldd_rc=0
    if [[ "$layout" == "lean_pair_basis" ]]; then
      ldd_out=$(LC_ALL=C ldd "$bin_path" 2>&1) || ldd_rc=$?
      if grep -Fq "lighter-signer-linux-amd64.so" <<< "$ldd_out"; then
        printf 'Lean pair_basis binary unexpectedly links lighter-signer-linux-amd64.so (%s):\n%s\n' "$bin_path" "$ldd_out" >&2
        return 1
      fi
    else
      ldd_out=$(LC_ALL=C LD_LIBRARY_PATH="$rel_dir/lib${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}" ldd "$bin_path" 2>&1) || ldd_rc=$?
    fi
    if grep -Fq "not found" <<< "$ldd_out"; then
      printf 'Unresolved dynamic library dependency in %s:\n%s\n' "$bin_path" "$ldd_out" >&2
      return 1
    fi
    if [[ "$ldd_rc" -ne 0 ]] && ! grep -Eqi 'not a dynamic executable|statically linked' <<< "$ldd_out"; then
      printf 'ldd check failed (rc=%d) for %s:\n%s\n' "$ldd_rc" "$bin_path" "$ldd_out" >&2
      return 1
    fi
  done
}

rollback_on_failure() {
  local reason=$1
  printf 'Health verification failed after switching to %s: %s\n' "$release" "$reason" >&2
  if [[ -n "$prev_name" ]] && is_verified_release "$prev_name"; then
    printf 'Auto-rolling back to %s...\n' "$(basename "$prev_release")" >&2
    bash "$script_dir/rollback.sh" "$prev_name" || printf 'Automatic rollback failed.\n' >&2
  else
    printf 'No rollback-capable previous release found (prev_release=%s).\n' "${prev_release:-none}" >&2
  fi
  exit 1
}

activate_release() {
  local previous_has_manifest=0
  if [[ -n "$prev_name" ]]; then
    has_verified_release_markers "$prev_name" || {
      printf 'Previous release %s is unverified.\n' "$prev_name" >&2
      exit 1
    }
    verify_release_sha256sums "$prev_release" archive || exit 1
    validate_unit_archive "$prev_release" "$systemd_dir" "$dest/systemd" || {
      printf 'Previous release %s failed rollback-candidate archive verification.\n' "$prev_name" >&2
      exit 1
    }
    previous_has_manifest=$target_has_verified_unit_manifest
  fi
  verify_release_sha256sums "$dest" "" "$release_layout" || exit 1
  verify_release_ldd "$dest" "$release_layout" || exit 1
  validate_unit_archive "$dest" "$systemd_dir" || exit 1
  # Re-verify all trading units under lock_release_tree and validate every managed unit
  # (including ensuring required core units are unmasked) BEFORE any filesystem or pointer mutation.
  verify_stopped_trading_units || exit 1
  plan_unit_archive || exit 1
  if [[ -n "$prev_name" ]]; then
    # Rehearse the effective rollback units before publishing any recovery marker.
    verify_release_unit_plan "$prev_release" "$dest" "$previous_has_manifest" || exit 1
  fi
  # Rehearse the incoming release's effective units before mutating /etc/systemd/system or current.
  verify_release_unit_plan "$dest" "$prev_release" || exit 1
  local created_pending_install=0
  if [[ -n "$prev_name" ]]; then
    write_release_marker "$root/.previous_verified_release" "$prev_name"
    printf '%s\n%s\n' "$prev_name" "$release" | run_priv tee "$root/.pending_rollback.tmp" >/dev/null
    run_priv mv -f "$root/.pending_rollback.tmp" "$root/.pending_rollback"
  elif [[ "$had_pending_install" -eq 0 ]]; then
    write_release_marker "$root/.pending_install" "$release"
    created_pending_install=1
  fi
  if ! apply_planned_unit_archive "$dest" "$prev_release"; then
    if [[ "$unit_archive_mutated" -eq 0 ]]; then
      if [[ -n "$prev_name" ]]; then
        run_priv rm -f "$root/.pending_rollback"
      elif [[ "$created_pending_install" -eq 1 ]]; then
        run_priv rm -f "$root/.pending_install"
      fi
      exit 1
    fi
    rollback_on_failure "install systemd units"
  fi
  # Re-verify all trading units right before flipping current or touching systemd so a
  # late-starting trading service never runs concurrently with release cutover.
  if ! verify_stopped_trading_units; then
    printf 'Trading unit became active before switching current to %s; aborting switch and keeping recovery marker.\n' "$release" >&2
    exit 1
  fi
  run_priv ln -sfn "$dest" "$root/.current-$release"
  run_priv mv -Tf "$root/.current-$release" "$root/current"
  # On 2-vCPU hosts (e.g. t2d-standard-2), preserve 4-vCPU baseline unit templates while
  # auto-installing a non-destructive drop-in pinning CPUAffinity=2 services to core 1.
  local host_cpus
  host_cpus=$(nproc 2>/dev/null || printf '0')
  if [[ "$host_cpus" -eq 2 ]]; then
    for aff_unit in aleph-tx-arcus-xyz.service aleph-tx-pair-basis.service; do
      [[ -f "$dest/systemd/$aff_unit" ]] || continue
      local dropin_dir="$systemd_dir/${aff_unit}.d"
      local dropin_file="$dropin_dir/10-2vcpu-affinity.conf"
      if [[ ! -e "$dropin_file" ]]; then
        run_priv install -d -m 0755 "$dropin_dir"
        printf '[Service]\nCPUAffinity=\nCPUAffinity=1\n' | run_priv tee "$dropin_file" >/dev/null
        run_priv chmod 0644 "$dropin_file"
      fi
    done
  fi
  if [[ "${ALEPH_RUN_PREFLIGHT_CHECK:-1}" == "1" ]]; then
    local preflight_out
    if ! preflight_out=$(run_priv "$python_bin" -E -S -B "$dest/preflight_node.py" --check \
        --etc-dir "$etc_dir" --systemd-dir "$systemd_dir" --release-dir "$dest" 2>&1); then
      printf '%s\n' "$preflight_out" >&2
      rollback_on_failure "preflight_node check failed"
    fi
  fi
  run_priv systemctl daemon-reload || rollback_on_failure "systemctl daemon-reload exited $?"
  run_priv systemctl enable aleph-tx-feeder.service aleph-tx-monitor.service ||
    rollback_on_failure "systemctl enable exited $?"
  # Capture streams, flywheel timers and live trading units are never restarted here.
  run_priv systemctl restart aleph-tx-feeder.service aleph-tx-monitor.service ||
    rollback_on_failure "systemctl restart exited $?"
  check_active_release "$release" || rollback_on_failure "active services or release identity"
  write_release_marker "$dest/.verified" "$release"
  run_priv rm -f "$root/.pending_rollback" "$root/.pending_install" "$dest/.staging"
  printf 'Verified release %s.\n' "$release"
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
lock_release_tree
if [[ -f "$root/.pending_rollback" ]]; then
  printf 'Complete the pending rollback before installing a release.\n' >&2
  exit 1
fi
prev_release=""
prev_name=""
had_pending_install=0
if [[ -f "$root/.pending_install" ]]; then
  had_pending_install=1
  pending_install_rel=$(cat "$root/.pending_install")
  if [[ "$pending_install_rel" != "$release" ]]; then
    printf 'Incomplete first install for %s left partial system units; retry %s with matching metadata or clean up before installing %s.\n' \
      "$pending_install_rel" "$pending_install_rel" "$release" >&2
    exit 1
  fi
  if [[ ! -d "$dest" || -L "$dest" ]] || ! matches_snapshot "$dest" "$release" "$source_sha" "$commit" "$release_layout"; then
    printf 'Incomplete first install %s does not match source metadata.\n' "$release" >&2
    exit 1
  fi
  if [[ -f "$dest/.staging" && $(cat "$dest/.staging") == "$release" ]] && has_unit_archive "$dest"; then
    activate_release
    exit 0
  fi
  if [[ ! -e "$dest/.staging" && -L "$root/current" ]] &&
     [[ "$(readlink -f "$root/current")" == "$(readlink -f "$dest")" ]] &&
     has_verified_release_markers "$release"; then
    verify_release_sha256sums "$dest" "" "$release_layout" || exit 1
    verify_release_ldd "$dest" "$release_layout" || exit 1
    validate_unit_archive "$dest" "$systemd_dir" || exit 1
    verify_release_unit_plan "$dest" || exit 1
    check_active_release "$release" || exit 1
    run_priv rm -f "$root/.pending_install"
    printf 'Verified current release %s.\n' "$release"
    exit 0
  fi
  printf 'Incomplete first install %s cannot be resumed (missing staged unit archive).\n' "$release" >&2
  exit 1
fi
if [[ -e "$root/current" || -L "$root/current" ]]; then
  releases_dir=$(readlink -f "$root/releases")
  prev_release=$(readlink -f "$root/current")
  prev_name=$(basename "$prev_release")
  if [[ ! -L "$root/current" || ! "$prev_name" =~ ^[0-9]{8}-[a-z0-9]{12}$ ||
        ! -d "$prev_release" || "$prev_release" != "$releases_dir/$prev_name" ||
        -L "$root/releases/$prev_name" || $(release_manifest_id "$prev_release") != "$prev_name" ]]; then
    printf 'Invalid current release or manifest.\n' >&2
    exit 1
  fi
  # Verify the active payload before same-ID acceptance, legacy marker repair
  # or staging a new release that depends on this rollback target.
  verify_release_sha256sums "$prev_release" archive || exit 1
  if [[ "$prev_name" == "$release" ]]; then
    if ! matches_snapshot "$dest" "$release" "$source_sha" "$commit" "$release_layout"; then
      printf 'Release ID already in use for different source metadata.\n' >&2
      exit 1
    fi
    if [[ -f "$dest/.staging" && $(cat "$dest/.staging") == "$release" ]] && has_unit_archive "$dest"; then
      # Only a snapshot that completed its offline checks can resume an interrupted activation.
      prev_name=""
      prev_release=""
      if [[ -f "$root/.previous_verified_release" ]]; then
        recorded=$(cat "$root/.previous_verified_release")
        if [[ "$recorded" != "$release" ]] && is_verified_release "$recorded"; then
          prev_name=$recorded
          prev_release="$root/releases/$recorded"
        fi
      fi
      activate_release
      exit 0
    fi
    if has_verified_release_markers "$release"; then
      validate_unit_archive "$dest" "$systemd_dir" || exit 1
      verify_release_unit_plan "$dest" || exit 1
      check_active_release "$release"
      printf 'Verified current release %s.\n' "$release"
      exit 0
    fi
  fi
  if [[ -e "$prev_release/.staging" ]]; then
    printf 'Current release is still staging. Restore a verified release before retrying.\n' >&2
    exit 1
  fi
  if [[ ! -e "$prev_release/.verified" ]]; then
    # Markerless historical releases need fresh process and release-identity evidence.
    check_active_release "$prev_name"
    if [[ ! -e "$prev_release/systemd" ]]; then
      archive=$(run_priv mktemp -d "$prev_release/.systemd.XXXXXXXX")
      for unit in "${managed_units[@]}"; do
        guard_rc=0
        unit_mask_guard "$unit" || guard_rc=$?
        if [[ "$guard_rc" -eq 0 ]]; then
          continue
        elif [[ "$guard_rc" -ne 1 ]]; then
          exit 1
        fi
        if [[ -f "$systemd_dir/$unit" ]]; then
          run_priv install -m 0644 "$systemd_dir/$unit" "$archive/"
        fi
      done
      run_priv chmod 0755 "$archive"
      [[ -s "$archive/aleph-tx-feeder.service" && -s "$archive/aleph-tx-monitor.service" ]] ||
        { printf 'Incomplete legacy unit archive.\n' >&2; exit 1; }
      run_priv mv "$archive" "$prev_release/systemd"
    fi
    has_unit_archive "$prev_release" || { printf 'Incomplete legacy unit archive.\n' >&2; exit 1; }
    for unit in "${managed_units[@]}"; do
      guard_rc=0
      unit_mask_guard "$unit" || guard_rc=$?
      if [[ "$guard_rc" -eq 0 ]]; then
        continue
      elif [[ "$guard_rc" -ne 1 ]]; then
        exit 1
      fi
      if [[ -e "$systemd_dir/$unit" || -e "$prev_release/systemd/$unit" ]]; then
        cmp -s "$systemd_dir/$unit" "$prev_release/systemd/$unit" ||
          { printf 'Legacy unit archive differs from installed %s.\n' "$unit" >&2; exit 1; }
      fi
    done
    generate_systemd_sha256sums "$prev_release"
    write_release_marker "$prev_release/.verified" "$prev_name"
  fi
  has_verified_release_markers "$prev_name" || { printf 'Current release is unverified.\n' >&2; exit 1; }
  if [[ "$prev_name" == "$release" ]]; then
    validate_unit_archive "$prev_release" "$systemd_dir" || {
      printf 'Current release %s failed archive verification.\n' "$prev_name" >&2
      exit 1
    }
    verify_release_unit_plan "$prev_release" || exit 1
    printf 'Verified current release %s.\n' "$release"
    exit 0
  fi
  # For verified manifestless historical releases (e.g. pre-295741b3 releases without
  # systemd-SHA256SUMS), if every unmasked managed unit in $systemd_dir matches
  # $prev_release/systemd exactly, backfill systemd-SHA256SUMS so auto-rollback can
  # cleanly remove newly introduced wrapped units (such as aleph-tx-pair-basis.service).
  expect_rc=0
  release_expects_systemd_manifest "$prev_release" || expect_rc=$?
  if [[ "$expect_rc" -eq 1 ]]; then
    all_units_match=1
    for unit in "${managed_units[@]}"; do
      guard_rc=0
      unit_mask_guard "$unit" || guard_rc=$?
      if [[ "$guard_rc" -eq 0 ]]; then
        continue
      elif [[ "$guard_rc" -ne 1 ]]; then
        exit 1
      fi
      if [[ -e "$systemd_dir/$unit" || -e "$prev_release/systemd/$unit" ]]; then
        if [[ ! -f "$systemd_dir/$unit" || -L "$systemd_dir/$unit" ||
              ! -f "$prev_release/systemd/$unit" || -L "$prev_release/systemd/$unit" ]] ||
           ! cmp -s "$systemd_dir/$unit" "$prev_release/systemd/$unit"; then
          all_units_match=0
          break
        fi
      fi
    done
    if [[ "$all_units_match" -eq 1 ]]; then
      generate_systemd_sha256sums "$prev_release" || exit 1
    fi
  elif [[ "$expect_rc" -ne 0 ]]; then
    printf 'Current release %s has invalid release.json.\n' "$prev_name" >&2
    exit 1
  fi
  # Validate $prev_release against BOTH installed units and incoming $script_dir units
  # BEFORE staging $dest or writing any /etc/* host configuration!
  validate_unit_archive "$prev_release" "$systemd_dir" "$script_dir" || {
    printf 'Current release %s failed rollback-candidate archive verification.\n' "$prev_name" >&2
    exit 1
  }
fi

if [[ -e "$dest" || -L "$dest" ]]; then
  if [[ ! -d "$dest" || -L "$dest" || ! -e "$dest/.staging" ]]; then
    printf 'Release ID already in use: %s\n' "$release" >&2
    exit 1
  fi
  if [[ -e "$dest/release.json" ]] && ! matches_snapshot "$dest" "$release" "$source_sha" "$commit" "$release_layout"; then
    printf 'Failed attempt for this release ID has different source metadata.\n' >&2
    exit 1
  fi
  # Preserve the inactive failed attempt outside rollback discovery.
  run_priv install -d -m 0755 "$root/failed-releases"
  failed=$(run_priv mktemp -d "$root/failed-releases/$release.XXXXXXXX")
  run_priv mv "$dest" "$failed/"
fi
stage=$(run_priv mktemp -d "$root/releases/.stage-$release.XXXXXXXX")
run_priv touch "$stage/.staging"
printf '{"id":"%s","source_sha256":"%s","base_commit":"%s","release_layout":"%s","systemd_manifest":"systemd-SHA256SUMS","systemd_manifest_version":2}\n' \
  "$release" "$source_sha" "$commit" "$release_layout" |
  run_priv tee "$stage/release.json" >/dev/null
run_priv chmod 0755 "$stage"
run_priv mv "$stage" "$dest"
if [[ "$release_layout" == "lean_pair_basis" ]]; then
  run_priv install -d -m 0755 "$dest/bin" "$dest/dashboard" "$dest/examples" "$dest/scripts" "$dest/systemd"
  release_bins=(pair_basis)
else
  run_priv install -d -m 0755 "$dest/bin" "$dest/lib" "$dest/dashboard" "$dest/examples" "$dest/scripts" "$dest/systemd"
  release_bins=(arcus_xyz_basis pair_basis entropy_lighter_basis arcus_lighter_basis arcus_rh_turnover cross_venue lighter_inventory_mm lighter_queue_mm)
  if [[ -f target/release/track01_track02_shadow ]]; then
    release_bins+=(track01_track02_shadow)
  fi
fi
bin_paths=(feeder/feeder-app feeder/perp-capture)
for bin_name in "${release_bins[@]}"; do
  bin_paths+=("target/release/$bin_name")
done
run_priv install -m 0755 "${bin_paths[@]}" "$dest/bin/"
if [[ "$release_layout" != "lean_pair_basis" ]]; then
  run_priv install -m 0644 src/native/lighter-signer-linux-amd64.so "$dest/lib/"
fi
generate_release_sha256sums "$dest" "$release_layout"
verify_release_sha256sums "$dest" "" "$release_layout"
run_priv install -m 0644 examples/{crypto_funding_paper,equity_basis_paper}.json "$dest/examples/"
run_priv install -m 0644 deploy/oasis/{monitor,telemetry_store,alerts,quote_consumption,archive_health,sync_monitor_env,preflight_node}.py "$dest/"
run_priv install -m 0755 deploy/oasis/rollback.sh "$dest/rollback.sh"
run_priv install -m 0755 deploy/oasis/release-lock-exec.sh "$dest/release-lock-exec.sh"
run_priv install -m 0644 deploy/oasis/release-state.sh "$dest/"
run_priv install -m 0755 \
  scripts/{capture_timing,archive_public_capture,inventory_public_sources,quant_lakehouse,flywheel_sync,perp_rolling_runner,onboard_exchange_env,verify_venue_readiness,pair_basis_attribution,pair_basis_egress,pair_basis_egress_checks,pair_basis_egress_history,pair_basis_egress_sample,pair_basis_evidence,pair_basis_journal,pair_basis_stop_capacity,pair_basis_stop_capture}.py \
  "$dest/scripts/"
if [[ "$release_layout" != "lean_pair_basis" ]]; then
  run_priv install -m 0755 \
    scripts/{live_attribution,run_oos_validation_gate,ant_rth_replay,rth_ant_prereg_tool,aleph_sealed_eval_gateway,dead_hypothesis_gate,lakehouse_grid}.py \
    "$dest/scripts/"
fi
staged_units=()
for unit in "${managed_units[@]}"; do
  if [[ "$release_layout" == "lean_pair_basis" ]] &&
     [[ "$unit" == "aleph-tx-live.service" || "$unit" == "aleph-tx-arcus-xyz.service" ]]; then
    continue
  fi
  staged_units+=("$unit")
done
for unit in "${staged_units[@]}"; do
  run_priv install -m 0644 "deploy/oasis/$unit" "$dest/systemd/"
done
generate_systemd_sha256sums "$dest"
run_priv cp -R --no-preserve=ownership dashboard/dist/. "$dest/dashboard/"
run_priv chmod -R u=rwX,go=rX "$dest/dashboard"

if [[ "${ALEPH_VERIFY_PORTABLE_RPATH:-1}" == "1" || "${ALEPH_PORTABLE_RELEASE:-0}" == "1" ]]; then
  if command -v readelf >/dev/null 2>&1; then
    for bin_name in "${release_bins[@]}"; do
      rpath_dump=$(readelf -d "$dest/bin/$bin_name" 2>/dev/null || true)
      if grep -E '(/Users/|/home/|/tmp/|/__w/)' <<< "$rpath_dump" >/dev/null; then
        printf 'Non-portable DT_RPATH/DT_RUNPATH detected in %s\n' "$dest/bin/$bin_name" >&2
        exit 1
      fi
      if [[ "$release_layout" == "lean_pair_basis" ]] && grep -Fq 'lighter-signer-linux-amd64.so' <<< "$rpath_dump"; then
        printf 'Lean pair_basis binary unexpectedly links lighter-signer-linux-amd64.so: %s\n' "$dest/bin/$bin_name" >&2
        exit 1
      fi
    done
  else
    printf 'Warning: readelf not found; skipping portable RPATH verification.\n' >&2
  fi
fi

verify_release_ldd "$dest" "$release_layout"

# Check the staged entry points with imports limited to the release and standard library.
for staged_sh in "$dest/release-lock-exec.sh" "$dest/release-state.sh" "$dest/rollback.sh"; do
  bash -n "$staged_sh"
done
"$python_bin" -E -S -B "$dest/scripts/perp_rolling_runner.py" --help >/dev/null
"$python_bin" -E -S -B "$dest/scripts/flywheel_sync.py" ship-public --help >/dev/null
if [[ "$release_layout" != "lean_pair_basis" ]]; then
  "$python_bin" -E -S -B "$dest/scripts/aleph_sealed_eval_gateway.py" --help >/dev/null
  "$python_bin" -E -S -B "$dest/scripts/dead_hypothesis_gate.py" --help >/dev/null
  "$python_bin" -E -S -B "$dest/scripts/live_attribution.py" --help >/dev/null
fi
"$python_bin" -E -S -B "$dest/scripts/pair_basis_egress.py" --help >/dev/null
"$python_bin" -E -S -B "$dest/preflight_node.py" --help >/dev/null
"$python_bin" -E -S -B "$dest/telemetry_store.py" --help >/dev/null
"$dest/bin/perp-capture" -check -duration 5m -binance BTCUSDT -arcus-ws NVDA-USD -arcus-trades -arcus-funding-interval 5m \
  -hyperliquid io:NVDA -hl-fast-book -hl-trades -hl-funding-interval 5m \
  -lighter 110 -lighter-trades -lighter-robinhood 15 -lighter-robinhood-trades -lighter-clock-refresh 4m >/dev/null

# A dry smoke check verifies the deployed executable and native loader before switching releases.
if [[ "$release_layout" == "lean_pair_basis" ]]; then
  "$dest/bin/pair_basis" --help >/dev/null
else
  LD_LIBRARY_PATH="$dest/lib" "$dest/bin/cross_venue" perp-replay "$dest/examples/crypto_funding_paper.json" >/dev/null
fi

if [[ ! -e "$etc_dir/feeder.toml" ]]; then
  run_priv install -m 0644 deploy/oasis/feeder.toml "$etc_dir/feeder.toml"
fi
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
  if ! run_priv test -e "$etc_dir/monitor.env"; then
    run_priv install -m 0600 /dev/null "$etc_dir/monitor.env"
  fi
  run_priv chmod 0600 "$etc_dir/monitor.env"
  if ! run_priv "$python_bin" -c 'import pathlib, sys; d = pathlib.Path(sys.argv[1]).read_bytes(); sys.exit(0 if not d or d.endswith(b"\n") else 1)' "$etc_dir/monitor.env"; then
    printf '\n' | run_priv tee -a "$etc_dir/monitor.env" >/dev/null
  fi
  token=$("$python_bin" -c 'import secrets; print(secrets.token_urlsafe(24))')
  printf 'ALEPH_MONITOR_CONTROL_TOKEN=%s\n' "$token" | run_priv tee -a "$etc_dir/monitor.env" >/dev/null
  unset token
fi
run_priv chmod 0600 "$etc_dir/monitor.env"

write_release_marker "$dest/.staging" "$release"
activate_release
