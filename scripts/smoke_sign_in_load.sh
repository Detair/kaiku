#!/usr/bin/env bash
# Smoke test: many sign-ins at once in a small memory limit (the release runs
# this on the image it just built).
# usage: [CONTAINER_CLI=podman] scripts/smoke_sign_in_load.sh IMAGE
#
# Starts PostgreSQL, Valkey and IMAGE (256 MB, no swap) on the host network,
# sends 60 requests at once to each of sign-in, registration, recovery and
# "Secure my account", and fails unless every request got the expected answer, the server
# still runs, was not stopped for its memory, answers /health and never used
# 200 MB. Rate limits are off, so that every request reaches its handler.
#
# Needs Linux with cgroup v2, curl and openssl. Uses the ports 55951
# (PostgreSQL), 56951 (Valkey) and 18951 (server) on 127.0.0.1 and removes its
# own containers at the end.
set -euo pipefail

if [[ $# -ne 1 ]]; then
    echo "usage: [CONTAINER_CLI=docker|podman] $0 IMAGE" >&2
    exit 2
fi
image="$1"
cli="${CONTAINER_CLI:-docker}"
postgres_image="${POSTGRES_IMAGE:-docker.io/library/postgres:18}"
valkey_image="${VALKEY_IMAGE:-docker.io/valkey/valkey:9.1-alpine}"

requests=60
limit_mb=256
peak_limit_mb=200
pg_port=55951
vk_port=56951
port=18951
base="http://127.0.0.1:${port}"
pg="kaiku-load-smoke-pg-$$"
vk="kaiku-load-smoke-vk-$$"
server="kaiku-load-smoke-server-$$"

work="$(mktemp -d)"
cleanup() {
    "$cli" rm -f "$server" "$vk" "$pg" >/dev/null 2>&1 || true
    rm -rf "$work"
}
trap cleanup EXIT

fail() {
    echo "FAIL: $*" >&2
    "$cli" logs --tail 30 "$server" >&2 || true
    exit 1
}

# wait_for WHAT COMMAND...: try for 60 seconds.
wait_for() {
    local what="$1"
    shift
    for _ in $(seq 1 120); do
        "$@" >/dev/null 2>&1 && return 0
        sleep 0.5
    done
    fail "$what did not become ready"
}

sql() { "$cli" exec "$pg" psql -h 127.0.0.1 -p "$pg_port" -U postgres -d kaiku -v ON_ERROR_STOP=1 -qtAc "$1"; }

openssl genpkey -algorithm ed25519 -out "$work/jwt.pem"
openssl pkey -in "$work/jwt.pem" -pubout -out "$work/jwt.pub"

"$cli" run -d --network=host --name "$pg" \
    -e POSTGRES_PASSWORD=postgres -e POSTGRES_DB=kaiku -e PGPORT="$pg_port" \
    "$postgres_image" -c listen_addresses=127.0.0.1 >/dev/null
"$cli" run -d --network=host --name "$vk" \
    "$valkey_image" valkey-server --bind 127.0.0.1 --port "$vk_port" >/dev/null
wait_for "PostgreSQL" sql "SELECT 1"
wait_for "Valkey" "$cli" exec "$vk" valkey-cli -p "$vk_port" ping

"$cli" run -d --network=host --name "$server" \
    --memory="${limit_mb}m" --memory-swap="${limit_mb}m" \
    -e BIND_ADDRESS="127.0.0.1:${port}" \
    -e DATABASE_URL="postgres://postgres:postgres@127.0.0.1:${pg_port}/kaiku" \
    -e REDIS_URL="redis://127.0.0.1:${vk_port}" \
    -e PUBLIC_URL="http://localhost:${port}" \
    -e JWT_PRIVATE_KEY="$(base64 -w0 "$work/jwt.pem")" \
    -e JWT_PUBLIC_KEY="$(base64 -w0 "$work/jwt.pub")" \
    -e RATE_LIMIT_ENABLED=false \
    "$image" >/dev/null
wait_for "the server" curl -fsS "$base/health"

# With one account and open registration, every registration hashes its password.
sql "INSERT INTO users (username, display_name) VALUES ('smoke_owner', 'Smoke');
     UPDATE server_config SET value = '\"open\"'::jsonb WHERE key = 'registration_policy';"

# burst NAME PATH BODY: send BODY to PATH all at once; "@" in it is the
# number of the request. Prints how often each status came.
# Each line of the result is the status and the Retry-After header, if any.
burst() {
    local name="$1" path="$2" body="$3"
    seq 1 "$requests" | xargs -P "$requests" -I@ curl -sS -o /dev/null -m 60 \
        -w '%{http_code} %header{retry-after}\n' -H 'Content-Type: application/json' -H 'X-Kaiku-Client: android' \
        -d "$body" "$base$path" >"$work/$name" 2>"$work/$name.err" || true
    echo "$name: $(cut -d' ' -f1 "$work/$name" | sort | uniq -c | awk '{printf "%s%s x %s", (NR > 1 ? ", " : ""), $2, $1}')"
}

password="zq8#vT4p-smoke"
challenge="$(printf 'A%.0s' $(seq 1 43))"
burst sign-in /auth/login \
    "{\"username\":\"smoke_user_@\",\"password\":\"$password\",\"client_challenge\":\"$challenge\"}"
burst registration /auth/register \
    "{\"username\":\"smoke_user_@\",\"password\":\"$password\"}"
# With a code as the second factor a recovery needs no password check at all.
burst recovery /auth/account-requests \
    "{\"username\":\"smoke_user_@\",\"purpose\":\"recovery\",\"recovery_code\":\"ABCDE-FGHIJ-KLM\",\"second\":{\"type\":\"totp\",\"code\":\"000000\"},\"lost\":\"none\"}"
burst secure-account /auth/account-requests \
    "{\"username\":\"smoke_user_@\",\"purpose\":\"bootstrap\",\"first\":{\"type\":\"password\",\"password\":\"$password\"},\"totp_code\":\"000000\"}"

[[ "$("$cli" inspect --format '{{.State.Running}}' "$server")" == true ]] \
    || fail "the server stopped (out of memory: $("$cli" inspect --format '{{.State.OOMKilled}}' "$server"))"
[[ "$("$cli" inspect --format '{{.State.OOMKilled}}' "$server")" == false ]] \
    || fail "the server ran out of memory"
curl -fsS -m 10 -o /dev/null "$base/health" || fail "/health does not answer"

# expect NAME WANTED [ALSO]: every answer is WANTED or ALSO, at least one is
# WANTED, and a 503 says when to try again.
expect() {
    local name="$1" wanted="$2" also="${3:-$2}"
    [[ "$(grep -cE "^($wanted|$also)( |\$)" "$work/$name")" -eq "$requests" ]] \
        || fail "$name: expected only $wanted${3:+ or $3}: $(head -3 "$work/$name.err")"
    grep -qE "^$wanted( |\$)" "$work/$name" || fail "$name: no request was answered $wanted"
    if grep -E '^503' "$work/$name" | grep -qvE '^503 [0-9]+$'; then
        fail "$name: a 503 without Retry-After"
    fi
}
expect sign-in 401 503
expect registration 201 503
expect recovery 401
expect secure-account 401 503

peak="$("$cli" exec "$server" cat /sys/fs/cgroup/memory.peak)"
[[ "$peak" =~ ^[0-9]+$ ]] || fail "no memory.peak (needs cgroup v2): $peak"
echo "memory peak: $((peak / 1048576)) MB (limit ${limit_mb} MB, allowed below ${peak_limit_mb} MB)"
((peak < peak_limit_mb * 1048576)) || fail "the memory peak is too high"
echo "OK"
