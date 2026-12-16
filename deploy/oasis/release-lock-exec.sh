#!/usr/bin/env bash
# Shared non-blocking flock wrapper for live trading units.
# Holds LOCK_SH on $ALEPH_ROOT/releases across exec so:
#   1. Trading units cannot enter ExecStartPre/ExecStart while install.sh or rollback.sh holds LOCK_EX.
#   2. install.sh and rollback.sh cannot acquire LOCK_EX while any wrapped trading unit is starting or running.
#   3. exec preserves the trading binary as MainPID so SIGUSR1 drain and SIGTERM shutdown work unchanged.
set -euo pipefail

if [[ "$#" -lt 1 ]]; then
  printf 'Usage: %s COMMAND [ARGS...]\n' "$0" >&2
  exit 2
fi

root="${ALEPH_ROOT:-/opt/aleph-tx}"
python_bin="${ALEPH_PYTHON_BIN:-/usr/bin/python3}"
if [[ ! -d "$root/releases" || -L "$root/releases" ]]; then
  printf 'Release directory missing or invalid: %s/releases\n' "$root" >&2
  exit 1
fi

exec 9<"$root/releases"
if command -v flock >/dev/null 2>&1; then
  flock -s -n 9 || {
    printf 'Refusing to start %s while a release install/rollback holds %s/releases.\n' "$1" "$root" >&2
    exit 1
  }
else
  "$python_bin" -E -S -B -c 'import fcntl, sys
try: fcntl.flock(9, fcntl.LOCK_SH | fcntl.LOCK_NB)
except BlockingIOError: sys.exit("Refusing to start while a release install/rollback holds the release lock")'
fi

exec "$@"
