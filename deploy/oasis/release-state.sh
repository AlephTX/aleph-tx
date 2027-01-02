#!/usr/bin/env bash
# Shared by the source installer and the self-contained rollback command.
python_bin="${python_bin:-${ALEPH_PYTHON_BIN:-python3}}"
managed_units=(
  aleph-tx-feeder.service aleph-tx-monitor.service aleph-tx-live.service
  aleph-tx-arcus-xyz.service aleph-tx-pair-basis.service
  aleph-tx-flywheel.timer aleph-tx-flywheel.service
  aleph-tx-alert@.service aleph-tx-telemetry-prune.timer
  aleph-tx-telemetry-prune.service aleph-perp-capture-crypto.service
  aleph-perp-capture-rwa.service aleph-perp-capture-bulk.service
)
trading_units=(
  aleph-tx-live.service
  aleph-tx-arcus-xyz.service
  aleph-tx-pair-basis.service
  aleph-tx-entropy-lighter.service
  aleph-tx-arcus-rh.service
  aleph-tx-arcus-core-mu.service
  aleph-tx-xyz-lighter.service
  aleph-tx-lighter-queue-mm.service
)
required_core_units=(
  aleph-tx-feeder.service
  aleph-tx-monitor.service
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
  "$python_bin" -E -S -B -c 'import json, sys
with open(sys.argv[1], encoding="utf-8") as f:
    m = json.load(f)
expected = tuple(sys.argv[2:5])
actual = (m.get("id"), m.get("source_sha256"), m.get("base_commit"))
if actual != expected:
    sys.exit(1)
expected_layout = sys.argv[5] if len(sys.argv) > 5 else ""
if expected_layout:
    actual_layout = m.get("release_layout", "current")
    if actual_layout != expected_layout:
        sys.exit(1)
sys.exit(0)' "$1/release.json" "$2" "$3" "$4" "${5:-}"
}

sha256_gen() {
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$@"
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 "$@"
  else
    printf 'Neither sha256sum nor shasum found.\n' >&2
    return 1
  fi
}

sha256_check() {
  local sums_file=$1
  if command -v sha256sum >/dev/null 2>&1; then
    sha256sum -c "$sums_file" >/dev/null
  elif command -v shasum >/dev/null 2>&1; then
    shasum -a 256 -c "$sums_file" >/dev/null
  else
    printf 'Neither sha256sum nor shasum found.\n' >&2
    return 1
  fi
}

verify_release_sha256sums() {
  local rel_dir=$1
  local mode=${2:-}
  local expected_layout=${3:-}
  local sums_path="$rel_dir/SHA256SUMS"
  local -a required_bins=()
  local -a legacy_base_bins=(feeder-app perp-capture cross_venue lighter_inventory_mm)
  local -a manifest_bins=(arcus_xyz_basis entropy_lighter_basis arcus_lighter_basis arcus_rh_turnover)
  local layout
  layout=$("$python_bin" -E -S -B -c '
import json, pathlib, sys
root = pathlib.Path(sys.argv[1])
mode = sys.argv[2]
meta = root / "release.json"
if meta.is_symlink() or not meta.is_file():
    sys.exit("Missing or symlinked release.json")
data = json.loads(meta.read_text(encoding="utf-8"))
if not isinstance(data, dict):
    sys.exit("Invalid release.json")
if "release_layout" in data:
    raw = data["release_layout"]
    if not isinstance(raw, str) or raw not in {"current", "lean_pair_basis"}:
        sys.exit(f"Unsupported release_layout in {meta}: {raw!r}")
    print(raw)
elif mode != "archive":
    print("current")
elif "systemd_manifest" in data or "systemd_manifest_version" in data:
    print("current")
elif (root / "bin/pair_basis").exists() or (root / "bin/pair_basis").is_symlink():
    print("current")
elif (root / "bin/lighter_queue_mm").exists() or (root / "bin/lighter_queue_mm").is_symlink():
    print("queue")
else:
    print("early")
' "$rel_dir" "$mode") || return 1
  if [[ -n "$expected_layout" && "$layout" != "$expected_layout" ]]; then
    printf 'SHA256SUMS verification failed: release layout mismatch in %s (got %s, expected %s)\n' \
      "$rel_dir" "$layout" "$expected_layout" >&2
    return 1
  fi
  case "$layout" in
    lean_pair_basis)
      required_bins=(feeder-app perp-capture pair_basis)
      ;;
    current)
      required_bins=("${legacy_base_bins[@]}" "${manifest_bins[@]}" pair_basis lighter_queue_mm)
      ;;
    queue)
      required_bins=("${legacy_base_bins[@]}" "${manifest_bins[@]}" lighter_queue_mm)
      ;;
    early)
      required_bins=("${legacy_base_bins[@]}")
      if [[ -e "$sums_path" || -L "$sums_path" ]]; then
        required_bins+=("${manifest_bins[@]}")
      fi
      ;;
    *) return 1 ;;
  esac
  if [[ -L "$rel_dir/bin" || ! -d "$rel_dir/bin" || -L "$rel_dir/lib" ]]; then
    printf 'Missing or symlinked release bin/lib directory in %s\n' "$rel_dir" >&2
    return 1
  fi
  if [[ "$layout" != "lean_pair_basis" && ! -d "$rel_dir/lib" ]]; then
    printf 'Missing or symlinked release bin/lib directory in %s\n' "$rel_dir" >&2
    return 1
  fi
  local entry base
  local -a expected_targets=()
  while IFS= read -r -d '' entry; do
    base="${entry#"$rel_dir/bin/"}"
    if [[ ! "$base" =~ ^[A-Za-z0-9][A-Za-z0-9._-]*$ || "$base" == *$'\n'* || "$base" == *".."* || -L "$entry" || ! -f "$entry" ]]; then
      printf 'SHA256SUMS verification failed: invalid, hidden, non-regular, or symlinked binary %s\n' "$entry" >&2
      return 1
    fi
    expected_targets+=("bin/$base")
  done < <(LC_ALL=C find "$rel_dir/bin" -maxdepth 1 -mindepth 1 -print0)
  if [[ ${#expected_targets[@]} -eq 0 ]]; then
    printf 'SHA256SUMS verification failed: no binaries in %s/bin\n' "$rel_dir" >&2
    return 1
  fi
  local required_bin
  for required_bin in "${required_bins[@]}"; do
    if [[ -L "$rel_dir/bin/$required_bin" || ! -f "$rel_dir/bin/$required_bin" ]]; then
      printf 'SHA256SUMS verification failed: missing required binary bin/%s in %s\n' "$required_bin" "$rel_dir" >&2
      return 1
    fi
    if ! "$python_bin" -E -S -B -c 'import os, stat, sys
st = os.lstat(sys.argv[1])
sys.exit(0 if stat.S_ISREG(st.st_mode) and (stat.S_IMODE(st.st_mode) & 0o555) == 0o555 else 1)
' "$rel_dir/bin/$required_bin"; then
      printf 'non_executable_release_binary bin/%s\n' "$required_bin" >&2
      return 1
    fi
  done
  if [[ "$layout" == "lean_pair_basis" ]]; then
    if [[ -L "$rel_dir/lib/lighter-signer-linux-amd64.so" ]]; then
      printf 'SHA256SUMS verification failed: symlinked native signer in %s\n' "$rel_dir" >&2
      return 1
    fi
    if [[ -e "$rel_dir/lib/lighter-signer-linux-amd64.so" ]]; then
      if [[ "$mode" != "archive" || ! -f "$rel_dir/lib/lighter-signer-linux-amd64.so" ]]; then
        printf 'SHA256SUMS verification failed: unexpected native signer in lean_pair_basis release %s\n' "$rel_dir" >&2
        return 1
      fi
      # Allow archived lean_pair_basis releases created prior to dropping the native signer
      # only when their SHA256SUMS manifest and digest still match exactly.
      expected_targets+=("lib/lighter-signer-linux-amd64.so")
    fi
  else
    if [[ -L "$rel_dir/lib/lighter-signer-linux-amd64.so" || ! -f "$rel_dir/lib/lighter-signer-linux-amd64.so" ]]; then
      printf 'SHA256SUMS verification failed: missing or symlinked native signer in %s\n' "$rel_dir" >&2
      return 1
    fi
    expected_targets+=("lib/lighter-signer-linux-amd64.so")
  fi
  if [[ "$layout" == early && ! -e "$sums_path" && ! -L "$sums_path" ]]; then
    # Before b4cd4823 there was no binary manifest. Core bin/lib integrity above
    # still applies; when SHA256SUMS is present, verify every entry below.
    return 0
  fi
  if [[ -L "$sums_path" || ! -f "$sums_path" || ! -s "$sums_path" ]]; then
    printf 'Missing, symlinked, or empty SHA256SUMS in %s\n' "$rel_dir" >&2
    return 1
  fi

  local expected_sorted listed_raw listed_sorted listed_unique line fname
  expected_sorted=$(printf '%s\n' "${expected_targets[@]}" | LC_ALL=C sort)
  listed_raw=""
  while IFS= read -r line || [[ -n "$line" ]]; do
    if [[ ! "$line" =~ ^[0-9a-f]{64}[[:space:]][[:space:]](bin/[A-Za-z0-9._-]+|lib/lighter-signer-linux-amd64\.so)$ ]]; then
      printf 'SHA256SUMS verification failed: invalid entry format in %s\n' "$sums_path" >&2
      return 1
    fi
    fname="${BASH_REMATCH[1]}"
    if [[ "$fname" == *".."* || "$fname" == /* ]]; then
      printf 'SHA256SUMS verification failed: unsafe path %s in %s\n' "$fname" "$sums_path" >&2
      return 1
    fi
    listed_raw+="${fname}"$'\n'
  done < "$sums_path"
  listed_sorted=$(printf '%s' "$listed_raw" | LC_ALL=C sort)
  listed_unique=$(printf '%s' "$listed_raw" | LC_ALL=C sort -u)
  if [[ "$listed_sorted" != "$listed_unique" || "$listed_sorted" != "$expected_sorted" ]]; then
    printf 'SHA256SUMS verification failed: file manifest mismatch in %s\n' "$rel_dir" >&2
    return 1
  fi
  if ! (cd "$rel_dir" && LC_ALL=C sha256_check "SHA256SUMS"); then
    printf 'SHA256SUMS verification failed in %s\n' "$rel_dir" >&2
    return 1
  fi
}

is_managed_unit() {
  local cand=$1 u
  for u in "${managed_units[@]}"; do
    [[ "$u" == "$cand" ]] && return 0
  done
  return 1
}

# Determine whether a release expects a verified systemd-SHA256SUMS manifest.
# Returns:
#   0 = expects systemd-SHA256SUMS (file/symlink present, or release.json declares systemd_manifest)
#   1 = legacy pre-manifest release (valid non-symlink release.json object without systemd_manifest)
#   2 = fail closed (missing, symlinked, or malformed release.json)
release_expects_systemd_manifest() {
  local rel_dir=$1 rc=0
  "$python_bin" -E -S -B -c '
import json, os, pathlib, stat, sys
rel = pathlib.Path(sys.argv[1])
sums = rel / "systemd-SHA256SUMS"
rj = rel / "release.json"
try:
    st = os.lstat(rj)
except OSError:
    sys.exit(2)
if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode):
    sys.exit(2)
try:
    data = json.loads(rj.read_text(encoding="utf-8"))
except Exception:
    sys.exit(2)
if not isinstance(data, dict):
    sys.exit(2)
if sums.exists() or sums.is_symlink() or bool(data.get("systemd_manifest")):
    sys.exit(0)
sys.exit(1)
' "$rel_dir" || rc=$?
  return "$rc"
}

generate_systemd_sha256sums() {
  local rel_dir=$1 content
  content=$("$python_bin" -E -S -B -c '
import hashlib, os, pathlib, stat, subprocess, sys
rel = pathlib.Path(sys.argv[1])
managed = set(sys.argv[2].split())
required = set(sys.argv[3].split())
sdir = rel / "systemd"
try:
    st_dir = os.lstat(sdir)
except OSError:
    sys.exit(f"Invalid release systemd directory in {rel}")
if stat.S_ISLNK(st_dir.st_mode) or not stat.S_ISDIR(st_dir.st_mode):
    sys.exit(f"Invalid release systemd directory in {rel}")

def references_release_lock(path: pathlib.Path) -> bool:
    for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
        stripped = raw.strip()
        if not stripped or stripped.startswith(("#", ";")):
            continue
        if "release-lock-exec.sh" in stripped:
            return True
    return False

entries = sorted(os.listdir(sdir))
seen = set()
lines = []
needs_wrapper = False
for name in entries:
    if name not in managed:
        sys.exit(f"Unexpected file in release systemd archive: {sdir / name}")
    p = sdir / name
    st = os.lstat(p)
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode) or st.st_size <= 0:
        sys.exit(f"Invalid archived unit file: {p}")
    seen.add(name)
    if references_release_lock(p):
        needs_wrapper = True
    digest = hashlib.sha256(p.read_bytes()).hexdigest()
    lines.append(f"{digest}  systemd/{name}")
missing = sorted(required - seen)
if missing:
    sys.exit(f"Missing required core unit(s) {missing} in {sdir}")
if needs_wrapper:
    wrapper = rel / "release-lock-exec.sh"
    try:
        wst = os.lstat(wrapper)
    except OSError:
        sys.exit(f"Missing, symlinked, or non-executable release-lock-exec.sh in {rel}")
    if (
        stat.S_ISLNK(wst.st_mode)
        or not stat.S_ISREG(wst.st_mode)
        or wst.st_size <= 0
        or (stat.S_IMODE(wst.st_mode) & 0o555) != 0o555
    ):
        sys.exit(f"Missing, symlinked, or non-executable release-lock-exec.sh in {rel}")
    proc = subprocess.run(["bash", "-n", str(wrapper)], capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        err = (proc.stderr or proc.stdout).strip()
        sys.exit(f"Invalid bash syntax in {wrapper}: {err}")
    w_digest = hashlib.sha256(wrapper.read_bytes()).hexdigest()
    lines.append(f"{w_digest}  release-lock-exec.sh")
print("\n".join(lines))
' "$rel_dir" "${managed_units[*]}" "${required_core_units[*]}") || return 1
  printf '%s\n' "$content" | run_priv tee "$rel_dir/systemd-SHA256SUMS" >/dev/null
  run_priv chmod 0644 "$rel_dir/systemd-SHA256SUMS"
}

target_has_verified_unit_manifest=0

# Validate a target release archived systemd directory (and release-lock-exec.sh whenever referenced)
# BEFORE any mutation (shared by install pre-checks, dry-run, and rollback execution).
validate_unit_archive() {
  local rel_dir=$1 installed_dir=${2:-${systemd_dir:-}} incoming_dir=${3:-} expected_id=${4:-} out rc=0
  local runtime_dir="${ALEPH_RUNTIME_SYSTEMD_DIR:-/run/systemd/system}"
  target_has_verified_unit_manifest=0
  out=$("$python_bin" -E -S -B -c '
import hashlib, json, os, pathlib, re, stat, subprocess, sys
rel = pathlib.Path(sys.argv[1])
managed = set(sys.argv[2].split())
required = set(sys.argv[3].split())
installed_dir = sys.argv[4]
incoming_dir = sys.argv[5]
expected_id = sys.argv[6]
runtime_dir = sys.argv[7]
sdir = rel / "systemd"
try:
    st_dir = os.lstat(sdir)
except OSError:
    sys.exit(f"Missing or symlinked archived systemd directory: {sdir}")
if stat.S_ISLNK(st_dir.st_mode) or not stat.S_ISDIR(st_dir.st_mode):
    sys.exit(f"Missing or symlinked archived systemd directory: {sdir}")

sums_path = rel / "systemd-SHA256SUMS"
rel_json = rel / "release.json"
try:
    rj_st = os.lstat(rel_json)
except OSError:
    sys.exit(f"Missing release.json in {rel}")
if stat.S_ISLNK(rj_st.st_mode) or not stat.S_ISREG(rj_st.st_mode):
    sys.exit(f"Symlinked or non-regular release.json in {rel}")
try:
    rel_meta = json.loads(rel_json.read_text(encoding="utf-8"))
except Exception as exc:
    sys.exit(f"Malformed release.json in {rel}: {exc}")
if not isinstance(rel_meta, dict):
    sys.exit(f"Invalid release.json object in {rel}")
if expected_id and rel_meta.get("id") != expected_id:
    sys.exit(f"Release manifest id mismatch in {rel}: expected {expected_id}")
expects_manifest = (
    sums_path.exists()
    or sums_path.is_symlink()
    or bool(rel_meta.get("systemd_manifest"))
)

def references_release_lock(path: pathlib.Path) -> bool:
    for raw in path.read_text(encoding="utf-8", errors="replace").splitlines():
        stripped = raw.strip()
        if not stripped or stripped.startswith(("#", ";")):
            continue
        if "release-lock-exec.sh" in stripped:
            return True
    return False

def verify_wrapper() -> pathlib.Path:
    wrapper = rel / "release-lock-exec.sh"
    try:
        wst = os.lstat(wrapper)
    except OSError:
        sys.exit(f"Missing, symlinked, or non-executable release-lock-exec.sh in {rel}")
    if (
        stat.S_ISLNK(wst.st_mode)
        or not stat.S_ISREG(wst.st_mode)
        or wst.st_size <= 0
        or (stat.S_IMODE(wst.st_mode) & 0o555) != 0o555
    ):
        sys.exit(f"Missing, symlinked, or non-executable release-lock-exec.sh in {rel}")
    proc = subprocess.run(["bash", "-n", str(wrapper)], capture_output=True, text=True, check=False)
    if proc.returncode != 0:
        err = (proc.stderr or proc.stdout).strip()
        sys.exit(f"Invalid bash syntax in {wrapper}: {err}")
    return wrapper

for core in sorted(required):
    cp = sdir / core
    try:
        cst = os.lstat(cp)
    except OSError:
        sys.exit(f"Missing, symlinked, or empty required archived unit {core} in {sdir}")
    if stat.S_ISLNK(cst.st_mode) or not stat.S_ISREG(cst.st_mode) or cst.st_size <= 0:
        sys.exit(f"Missing, symlinked, or empty required archived unit {core} in {sdir}")

actual = []
archived_names = set()
needs_wrapper = False
for name in sorted(os.listdir(sdir)):
    p = sdir / name
    st = os.lstat(p)
    if stat.S_ISLNK(st.st_mode) or not stat.S_ISREG(st.st_mode) or st.st_size <= 0:
        sys.exit(f"Invalid archived unit file: {p}")
    if name in managed:
        actual.append(f"systemd/{name}")
        archived_names.add(name)
        if references_release_lock(p):
            needs_wrapper = True
    elif expects_manifest:
        sys.exit(f"Unexpected file in archived systemd directory: {p}")

if not expects_manifest:
    def is_mask_path(path: pathlib.Path) -> bool:
        try:
            st = os.lstat(path)
        except OSError:
            return False
        if stat.S_ISLNK(st.st_mode):
            try:
                raw_target = os.readlink(path)
            except OSError:
                raw_target = ""
            if raw_target == "/dev/null":
                return True
            try:
                return str(path.resolve(strict=False)) == "/dev/null"
            except OSError:
                return False
        return stat.S_ISREG(st.st_mode) and st.st_size == 0

    def is_host_masked(unit_name: str) -> bool:
        if installed_dir:
            ep = pathlib.Path(installed_dir) / unit_name
            if is_mask_path(ep):
                return True
            if ep.exists() or ep.is_symlink():
                return False
        if runtime_dir:
            rp = pathlib.Path(runtime_dir) / unit_name
            if is_mask_path(rp):
                return True
        return False

    for name in sorted(managed - archived_names):
        if is_host_masked(name):
            continue
        for extra_arg in (installed_dir, incoming_dir):
            if not extra_arg:
                continue
            extra_path = pathlib.Path(extra_arg)
            if not extra_path.is_dir():
                continue
            candidate = extra_path / name
            try:
                cst = os.lstat(candidate)
            except OSError:
                continue
            if stat.S_ISLNK(cst.st_mode) or not stat.S_ISREG(cst.st_mode) or cst.st_size <= 0:
                continue
            if references_release_lock(candidate):
                needs_wrapper = True
                break
        if needs_wrapper:
            break
    if needs_wrapper:
        verify_wrapper()
    print("verified_manifest=0")
    sys.exit(0)

if needs_wrapper:
    verify_wrapper()

manifest_version = rel_meta.get("systemd_manifest_version", 1)
if isinstance(manifest_version, bool) or not isinstance(manifest_version, int) or manifest_version < 1:
    sys.exit(f"Invalid systemd_manifest_version in {rel_json}: {manifest_version!r}")

try:
    mst = os.lstat(sums_path)
except OSError:
    sys.exit(f"Missing, symlinked, or empty systemd-SHA256SUMS in {rel}")
if stat.S_ISLNK(mst.st_mode) or not stat.S_ISREG(mst.st_mode) or mst.st_size <= 0:
    sys.exit(f"Missing, symlinked, or empty systemd-SHA256SUMS in {rel}")

line_re = re.compile(r"^([0-9a-f]{64})  (systemd/[A-Za-z0-9@._-]+|release-lock-exec\.sh)$")
listed = {}
for raw_line in sums_path.read_text(encoding="utf-8").splitlines():
    m = line_re.match(raw_line)
    if not m:
        sys.exit(f"systemd-SHA256SUMS verification failed: invalid entry format in {sums_path}")
    digest, fname = m.group(1), m.group(2)
    if ".." in fname or fname in listed:
        sys.exit(f"systemd-SHA256SUMS verification failed: invalid or duplicate entry {fname} in {sums_path}")
    if fname.startswith("systemd/"):
        unit_name = fname[len("systemd/"):]
        if unit_name not in managed:
            sys.exit(f"systemd-SHA256SUMS verification failed: invalid or duplicate entry {fname} in {sums_path}")
    listed[fname] = digest

if "release-lock-exec.sh" in listed:
    verify_wrapper()

expected_files = list(actual)
if (needs_wrapper and manifest_version >= 2) or "release-lock-exec.sh" in listed:
    expected_files.append("release-lock-exec.sh")

if sorted(listed.keys()) != sorted(expected_files):
    sys.exit(f"systemd-SHA256SUMS verification failed: unit archive manifest mismatch in {rel}")
for core in sorted(required):
    if f"systemd/{core}" not in listed:
        sys.exit(f"systemd-SHA256SUMS verification failed: missing required unit {core} in {rel}")
for fname, expected in sorted(listed.items()):
    got = hashlib.sha256((rel / fname).read_bytes()).hexdigest()
    if got != expected:
        sys.exit(f"systemd-SHA256SUMS verification failed: digest mismatch for {fname} in {rel}")
print("verified_manifest=1")
' "$rel_dir" "${managed_units[*]}" "${required_core_units[*]}" "$installed_dir" "$incoming_dir" "$expected_id" "$runtime_dir") || rc=$?
  if [[ "$rc" -ne 0 ]]; then
    return 1
  fi
  if [[ "$out" == "verified_manifest=1" ]]; then
    target_has_verified_unit_manifest=1
  fi
}

has_unit_archive() {
  local rel_dir=$1 expect_rc=0
  [[ -d "$rel_dir/systemd" && ! -L "$rel_dir/systemd" &&
     ! -L "$rel_dir/systemd/aleph-tx-feeder.service" && -f "$rel_dir/systemd/aleph-tx-feeder.service" && -s "$rel_dir/systemd/aleph-tx-feeder.service" &&
     ! -L "$rel_dir/systemd/aleph-tx-monitor.service" && -f "$rel_dir/systemd/aleph-tx-monitor.service" && -s "$rel_dir/systemd/aleph-tx-monitor.service" ]] || return 1
  release_expects_systemd_manifest "$rel_dir" || expect_rc=$?
  if [[ "$expect_rc" -eq 0 ]]; then
    [[ ! -L "$rel_dir/systemd-SHA256SUMS" && -f "$rel_dir/systemd-SHA256SUMS" && -s "$rel_dir/systemd-SHA256SUMS" ]] || return 1
  elif [[ "$expect_rc" -ne 1 ]]; then
    return 1
  fi
}

has_verified_release_markers() {
  local name=$1 cand="$root/releases/$1"
  [[ "$name" =~ ^[0-9]{8}-[a-z0-9]{12}$ &&
     -d "$cand" && ! -L "$cand" && ! -e "$cand/.staging" && -f "$cand/.verified" &&
     -d "$cand/systemd" && ! -L "$cand/systemd" &&
     ! -L "$cand/systemd/aleph-tx-feeder.service" && -f "$cand/systemd/aleph-tx-feeder.service" && -s "$cand/systemd/aleph-tx-feeder.service" &&
     ! -L "$cand/systemd/aleph-tx-monitor.service" && -f "$cand/systemd/aleph-tx-monitor.service" && -s "$cand/systemd/aleph-tx-monitor.service" &&
     $(cat "$cand/.verified") == "$name" ]] &&
    [[ $(release_manifest_id "$cand") == "$name" ]]
}

is_verified_release() {
  local name=$1 cand="$root/releases/$1"
  [[ "$name" =~ ^[0-9]{8}-[a-z0-9]{12}$ &&
     -d "$cand" && ! -L "$cand" && ! -e "$cand/.staging" && -f "$cand/.verified" &&
     $(cat "$cand/.verified") == "$name" ]] &&
    (validate_unit_archive "$cand" "${systemd_dir:-}" "" "$name" >/dev/null 2>&1)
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

is_trading_unit() {
  local cand=$1 u
  for u in "${trading_units[@]}"; do
    [[ "$u" == "$cand" ]] && return 0
  done
  return 1
}

is_required_core_unit() {
  local cand=$1 u
  for u in "${required_core_units[@]}"; do
    [[ "$u" == "$cand" ]] && return 0
  done
  return 1
}

verify_stopped_trading_units() {
  local unit rc properties load active
  if ! command -v systemctl >/dev/null 2>&1; then
    printf 'Cannot verify stopped trading units (systemctl not found).\n' >&2
    return 1
  fi
  for unit in "${trading_units[@]}"; do
    rc=0
    properties=$(systemctl show -p LoadState -p ActiveState "$unit") || rc=$?
    load=$(sed -n 's/^LoadState=//p' <<< "$properties")
    active=$(sed -n 's/^ActiveState=//p' <<< "$properties")
    case "$rc/$load/$active" in
      0/loaded/inactive|0/loaded/failed|0/masked/inactive|0/masked/failed|0/not-found/inactive|4/not-found/inactive) ;;
      *) printf 'Cannot verify stopped unit %s (rc=%s load=%s active=%s).\n' "$unit" "$rc" "$load" "$active" >&2; return 1 ;;
    esac
  done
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

# Verify a unit's effective mask and trading-unit safety across $systemd_dir,
# $ALEPH_RUNTIME_SYSTEMD_DIR, and systemd.
# Returns:
#   0 = verified masked and inactive/failed (must NOT write, overwrite, shadow, or delete $systemd_dir/$unit)
#   1 = verified unmasked (safe to install/restore/compare $systemd_dir/$unit)
#   2 = fail closed (systemctl unavailable/error, active trading unit, masked required core unit,
#       masked while active/deactivating, or unknown mask source)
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

  if is_trading_unit "$unit" && [[ "$active" != "inactive" && "$active" != "failed" ]]; then
    printf 'Refusing to proceed while trading unit %s is not stopped (ActiveState=%s LoadState=%s).\n' \
      "$unit" "$active" "$load" >&2
    return 2
  fi

  local systemd_masked=0
  if [[ "$load" == "masked" || "$file_state" == "masked" || "$file_state" == "masked-runtime" ]]; then
    systemd_masked=1
  fi

  if [[ "$systemd_masked" -eq 1 || "$etc_masked" -eq 1 || "$run_masked" -eq 1 ]]; then
    if is_required_core_unit "$unit"; then
      printf 'Required core service %s is masked (LoadState=%s UnitFileState=%s); refusing to proceed.\n' \
        "$unit" "$load" "${file_state:-unknown}" >&2
      return 2
    fi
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

planned_unmasked_units=()
unit_archive_mutated=0

plan_unit_archive() {
  local unit guard_rc
  planned_unmasked_units=()
  for unit in "${managed_units[@]}"; do
    guard_rc=0
    unit_mask_guard "$unit" || guard_rc=$?
    if [[ "$guard_rc" -eq 0 ]]; then
      continue
    elif [[ "$guard_rc" -eq 1 ]]; then
      planned_unmasked_units+=("$unit")
    else
      planned_unmasked_units=()
      return 1
    fi
  done
}

outgoing_unit_unchanged() {
  local outgoing=$1 unit=$2
  [[ -n "$outgoing" && -f "$outgoing/systemd/$unit" && -f "$systemd_dir/$unit" ]] &&
    cmp -s "$outgoing/systemd/$unit" "$systemd_dir/$unit"
}

# Verify consumers before writing a recovery intent. With only a target
# argument recheck the installed units without planning any replacements.
# An explicit third argument is the previous release's manifest bit during
# activation. The incoming templates would be installed and still unchanged
# at auto-rollback, even if no copy exists on this host yet.
verify_release_unit_plan() {
  local target=$1 unit
  local -a args=(--check-release-units --release-dir "$target" --systemd-dir "$systemd_dir")
  if [[ $# -gt 1 ]]; then
    for unit in ${planned_unmasked_units[@]+"${planned_unmasked_units[@]}"}; do
      if [[ -f "$target/systemd/$unit" ]]; then
        args+=(--restore-unit "$unit")
      elif [[ $# -eq 3 && -f "$2/systemd/$unit" ]]; then
        if [[ "$3" -eq 1 ]]; then
          args+=(--remove-unit "$unit")
        else
          args+=(--retain-template "$2/systemd/$unit")
        fi
      elif [[ $# -eq 2 && "$target_has_verified_unit_manifest" -eq 1 ]] && outgoing_unit_unchanged "$2" "$unit"; then
        args+=(--remove-unit "$unit")
      fi
    done
  fi
  run_priv "$python_bin" -E -S -B "$script_dir/preflight_node.py" "${args[@]}"
}

apply_planned_unit_archive() {
  local target=$1 outgoing=$2 unit guard_rc
  local runtime_dir="${ALEPH_RUNTIME_SYSTEMD_DIR:-/run/systemd/system}"
  unit_archive_mutated=0
  for unit in ${planned_unmasked_units[@]+"${planned_unmasked_units[@]}"}; do
    # Re-verify mask and active state immediately before writing/removing this unit to close TOCTOU races.
    guard_rc=0
    unit_mask_guard "$unit" || guard_rc=$?
    if [[ "$guard_rc" -eq 0 ]]; then
      printf 'Mask appeared for %s during unit update; preserving mask and aborting.\n' "$unit" >&2
      return 1
    elif [[ "$guard_rc" -ne 1 ]]; then
      return 1
    fi
    if is_mask_file "$systemd_dir/$unit" ||
       { [[ ! -e "$systemd_dir/$unit" && ! -L "$systemd_dir/$unit" ]] && is_mask_file "$runtime_dir/$unit"; }; then
      printf 'Mask appeared for %s during unit update; preserving mask and aborting.\n' "$unit" >&2
      return 1
    fi
    if [[ -f "$target/systemd/$unit" ]]; then
      if [[ -L "$target/systemd/$unit" || ! -s "$target/systemd/$unit" ]]; then
        printf 'Invalid archived unit file: %s/systemd/%s\n' "$target" "$unit" >&2
        return 1
      fi
      unit_archive_mutated=1
      run_priv install -m 0644 "$target/systemd/$unit" "$systemd_dir/" || return 1
    elif outgoing_unit_unchanged "$outgoing" "$unit"; then
      if [[ "$target_has_verified_unit_manifest" -ne 1 ]]; then
        printf 'Refusing to auto-delete %s without verified systemd-SHA256SUMS manifest in %s; keeping installed unit.\n' \
          "$unit" "$target" >&2
        continue
      fi
      unit_archive_mutated=1
      if [[ "$unit" != *@.* ]]; then
        run_priv systemctl disable --now "$unit" >/dev/null 2>&1 || true
      fi
      run_priv rm -f "$systemd_dir/$unit" || return 1
    fi
  done
}

restore_unit_archive() {
  local target=$1 outgoing=$2
  validate_unit_archive "$target" "${systemd_dir:-}" || return 1
  plan_unit_archive || return 1
  apply_planned_unit_archive "$target" "$outgoing"
}
