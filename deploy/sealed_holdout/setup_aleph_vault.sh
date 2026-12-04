#!/usr/bin/env bash
# Idempotent Linux host-admin provisioning for OS-level W41-W43 sealed holdout DAC isolation.
# Intended strictly for Ubuntu/Debian Linux data-lake hosts (not dev laptops).

set -euo pipefail

if [[ "$(uname -s)" != "Linux" ]]; then
  echo "setup_aleph_vault.sh is intended for Linux data-lake hosts only." >&2
  exit 1
fi
if [[ "$(id -u)" -ne 0 ]]; then
  echo "Run as root on the Linux lakehouse host." >&2
  exit 1
fi

VAULT_USER="${ALEPH_VAULT_USER:-aleph-vault}"
VAULT_DIR="${ALEPH_VAULT_DIR:-/mnt/e/AlephTX-Lakehouse/tokyo_holdout_vault}"
REPO_DIR="${ALEPH_REPO_DIR:-/opt/aleph-tx}"
PREREG_DIR="/etc/aleph-tx/prereg"
STATE_DIR="/var/lib/aleph-vault"
RUNS_DIR="${STATE_DIR}/runs"
SUDOERS_FILE="/etc/sudoers.d/aleph-sealed-eval"
GATEWAY_LIBEXEC="/usr/local/libexec/aleph-sealed-eval.py"
GATEWAY_WRAPPER="/usr/local/bin/aleph-sealed-eval"

if ! id -u "${VAULT_USER}" >/dev/null 2>&1; then
  useradd --system --no-create-home --shell /usr/sbin/nologin "${VAULT_USER}"
fi

install -d -o "${VAULT_USER}" -g "${VAULT_USER}" -m 0700 "${VAULT_DIR}"
chown -R "${VAULT_USER}:${VAULT_USER}" "${VAULT_DIR}"
chmod 0700 "${VAULT_DIR}"

install -d -o "${VAULT_USER}" -g "${VAULT_USER}" -m 0700 "${STATE_DIR}" "${RUNS_DIR}"
chown -R "${VAULT_USER}:${VAULT_USER}" "${STATE_DIR}"
chmod 0700 "${STATE_DIR}" "${RUNS_DIR}"

install -d -o root -g root -m 0755 /etc/aleph-tx "${PREREG_DIR}" /usr/local/libexec /usr/local/bin
GATEWAY_SRC=""
for candidate in \
  "${REPO_DIR}/scripts/aleph_sealed_eval_gateway.py" \
  "${REPO_DIR}/current/scripts/aleph_sealed_eval_gateway.py"; do
  if [[ -f "${candidate}" ]]; then
    GATEWAY_SRC="${candidate}"
    break
  fi
done
if [[ -z "${GATEWAY_SRC}" ]]; then
  echo "Missing aleph_sealed_eval_gateway.py under ${REPO_DIR}/scripts or ${REPO_DIR}/current/scripts" >&2
  exit 1
fi
install -o root -g root -m 0755 "${GATEWAY_SRC}" "${GATEWAY_LIBEXEC}"

cat > "${GATEWAY_WRAPPER}" <<'EOF'
#!/usr/bin/env bash
set -euo pipefail
exec /usr/bin/python3 -I /usr/local/libexec/aleph-sealed-eval.py "$@"
EOF
chown root:root "${GATEWAY_WRAPPER}"
chmod 0755 "${GATEWAY_WRAPPER}"

CALLER_USER="${SUDO_USER:-aleph}"
cat > "${SUDOERS_FILE}" <<EOF
# Allow only the single-shot blind evaluation gateway under ${VAULT_USER}; never raw shell/ls.
Defaults!${GATEWAY_WRAPPER} env_reset
${CALLER_USER} ALL=(${VAULT_USER}) NOPASSWD: ${GATEWAY_WRAPPER}
EOF
chown root:root "${SUDOERS_FILE}"
chmod 0440 "${SUDOERS_FILE}"
visudo -cf "${SUDOERS_FILE}"

echo "Provisioned OS-isolated holdout vault (${VAULT_DIR} -> ${VAULT_USER}:0700), ${STATE_DIR}, ${GATEWAY_LIBEXEC}, and ${GATEWAY_WRAPPER}."
