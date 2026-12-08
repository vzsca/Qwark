#!/usr/bin/env bash
set -euo pipefail

binary="${1:?usage: smoke-installed-package.sh /absolute/path/to/qwark}"
binary="$(realpath "$binary")"
test -x "$binary"

root="$(mktemp -d)"
port="$(python3 - <<'PY'
import socket
s = socket.socket()
s.bind(("127.0.0.1", 0))
print(s.getsockname()[1])
s.close()
PY
)"
mkdir -p "$root/home" "$root/data" "$root/work/components"
export HOME="$root/home"
export XDG_DATA_HOME="$root/data"
export QWARK_COMPONENTS_DIR="$root/work/components"
export QWARK_API_PORT="$port"
base="http://127.0.0.1:$port"
stdout="$root/core.stdout.log"
stderr="$root/core.stderr.log"
cookie_jar="$root/cookies.txt"
password="Qwark-Smoke-$(python3 -c 'import secrets; print(secrets.token_hex(12))')"

pid=""
cleanup() {
  if [[ -n "$pid" ]] && kill -0 "$pid" 2>/dev/null; then
    kill "$pid" 2>/dev/null || true
    wait "$pid" 2>/dev/null || true
  fi
  rm -rf "$root"
}
trap cleanup EXIT

start_core() {
  (cd "$root/work" && exec "$binary") >"$stdout" 2>"$stderr" &
  pid=$!
  for _ in $(seq 1 60); do
    if ! kill -0 "$pid" 2>/dev/null; then
      cat "$stderr" >&2
      echo "Qwark exited before becoming ready" >&2
      return 1
    fi
    if curl --silent --fail "$base/healthz" >/dev/null; then
      return 0
    fi
    sleep 1
  done
  cat "$stderr" >&2
  echo "Qwark did not become ready within 60 seconds" >&2
  return 1
}

stop_core() {
  kill "$pid"
  wait "$pid" || true
  pid=""
}

start_core
curl --silent --show-error --fail "$base/signin" | grep --fixed-strings --quiet 'auth-bootstrap-token'
curl --silent --show-error --fail "$base/pages-assets/js/signin.js" | grep --fixed-strings --quiet 'bootstrap_token'
setup_token="$(awk '/Qwark first-run setup token/{getline; print; exit}' "$stdout" | tr -d '\r')"
[[ "$setup_token" =~ ^[[:xdigit:]]{64}$ ]]

status="$(curl --silent --show-error --fail "$base/v1/auth/status")"
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["setup_required"] is True' "$status"

register_code="$(curl --silent --show-error -o "$root/register.json" -w '%{http_code}' \
  -c "$cookie_jar" -H 'content-type: application/json' \
  -d "{\"username\":\"beta-smoke\",\"display_name\":\"Beta Smoke\",\"password\":\"$password\",\"bootstrap_token\":\"$setup_token\"}" \
  "$base/v1/auth/register")"
test "$register_code" = "201"
identity="$(curl --silent --show-error --fail -b "$cookie_jar" "$base/v1/auth/me")"
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["username"] == "beta-smoke"' "$identity"

stop_core
start_core

status="$(curl --silent --show-error --fail "$base/v1/auth/status")"
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["setup_required"] is False' "$status"

identity="$(curl --silent --show-error --fail -b "$cookie_jar" "$base/v1/auth/me")"
python3 -c 'import json,sys; assert json.loads(sys.argv[1])["username"] == "beta-smoke"' "$identity"

login_code="$(curl --silent --show-error -o "$root/login.json" -w '%{http_code}' \
  -c "$cookie_jar" -b "$cookie_jar" -H 'content-type: application/json' \
  -d "{\"username\":\"beta-smoke\",\"password\":\"$password\"}" \
  "$base/v1/auth/login")"
test "$login_code" = "200"

echo "Installed-package smoke test passed: first-run setup, owner registration, session persistence, restart and login."
