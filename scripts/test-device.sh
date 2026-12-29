#!/usr/bin/env bash
# End-to-end Linux smoke test. Use only disposable TPM state, credentials,
# service socket and profiles. No root, desktop session or SSH server needed.
set -euo pipefail
set +x
umask 077
for tool in swtpm dbus-run-session gnome-keyring-daemon tpm2_getcap cargo python3; do
    command -v "$tool" >/dev/null || { echo "Missing $tool" >&2; exit 1; }
done

cd "$(dirname "$0")/.."
cargo build --locked --bin teal
export TEAL_TEST_BIN TEAL_TEST_LIB
TEAL_TEST_BIN=$(realpath "${CARGO_TARGET_DIR:-target}/debug/teal")
TEAL_TEST_LIB=$(cargo test --locked --lib --no-run --message-format=json |
    python3 -c 'import json, sys
print(next(m["executable"] for m in map(json.loads, sys.stdin) if m.get("executable") and m["target"]["name"] == "teal"))')
root=$(mktemp -d)
export HOME="$root" XDG_RUNTIME_DIR="$root/run" XDG_DATA_HOME="$root/data"
export TEAL_RUNTIME_DIR="$root/teal" XDG_CONFIG_HOME="$root/config"
unset TEAL_CONFIG TEAL_PID TEAL_PANE_TOKEN GNOME_KEYRING_CONTROL
mkdir "$XDG_RUNTIME_DIR" "$XDG_DATA_HOME" "$XDG_CONFIG_HOME"
cleanup() {
    if [[ -f "$root/pid" ]]; then kill "$(cat "$root/pid")" 2>/dev/null || true; fi
    rm -rf "$root"
}
trap cleanup EXIT

port=$((20000 + RANDOM % 10000))
export TPM2TOOLS_TCTI="swtpm:host=127.0.0.1,port=$port"
swtpm socket --tpm2 --tpmstate "dir=$root" \
    --server "type=tcp,port=$port,bindaddr=127.0.0.1" \
    --ctrl "type=tcp,port=$((port+1)),bindaddr=127.0.0.1" \
    --flags not-need-init,startup-clear --pid "file=$root/pid" --daemon
export TEAL_TEST_ADDRESS="127.0.0.1:$((port+2))"
dbus-run-session -- bash -euo pipefail <<'TEST'
printf disposable | gnome-keyring-daemon --unlock --components=secrets >/dev/null
device() { "$TEAL_TEST_BIN" +ssh --devices "$@"; }
trap 'device stop 2>/dev/null || true' EXIT

device create seed
device delete-key seed --confirm
before=$(tpm2_getcap handles-persistent)
# Only the test binary supplies a disposable password verifier. Reopen its
# saved registry with the production service for all management checks.
TEAL_DISPOSABLE_TEST="$XDG_CONFIG_HOME" "$TEAL_TEST_LIB" --ignored --exact \
    remote::device::server::tests::simulated_tpm_profile
device host "$TEAL_TEST_ADDRESS"
device check host --json | python3 -c 'import json, os, sys
assert json.load(sys.stdin) == {"name":"host", "address":os.environ["TEAL_TEST_ADDRESS"], "status":"listening"}'
device check home
device host "$TEAL_TEST_ADDRESS"
id=$(device --json | python3 -c 'import json, os, sys
client, = json.load(sys.stdin)
assert client["account"] == "owner" and client["hostname"] == os.uname().nodename
assert client["status"] == "active"
print(client["id"])')
[[ $id =~ ^[0-9a-f]{32}$ ]]
[[ $(device | awk '$2 == "active" {print $1}') == "${id:0:8}" ]]
device suspend "$id"
if device check home 2>/dev/null; then echo "Suspended login succeeded" >&2; exit 1; fi
device resume "$id"
device check home
device revoke "$id"
[[ $(device --json) == '[]' ]]
if device check home 2>/dev/null; then echo "Revoked login succeeded" >&2; exit 1; fi
device forget home
device delete-key home --confirm
device stop
device delete-key host --confirm
[[ $(tpm2_getcap handles-persistent) == "$before" ]]
echo "Device smoke test passed"
TEST
