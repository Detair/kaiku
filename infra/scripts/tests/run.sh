#!/usr/bin/env bash
# Tests for infra/scripts/*.sh using the fake-docker shim (no Docker needed).
# Usage: bash infra/scripts/tests/run.sh
set -u

HERE="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
SCRIPTS="$(dirname "$HERE")"
WORK="$(mktemp -d)"
trap 'rm -rf "$WORK"' EXIT

mkdir -p "$WORK/bin"
cp "$HERE/fake-docker" "$WORK/bin/docker"
# The server's health endpoint (check 2) answers.
printf '#!/usr/bin/env bash\nexit 0\n' >"$WORK/bin/curl"
chmod +x "$WORK/bin/curl"
export PATH="$WORK/bin:$PATH"
export FAKE_DOCKER_LOG="$WORK/docker.log"

FAILED=0
check() { # check <description> <command...>
    local desc="$1"
    shift
    if "$@"; then
        echo "ok   - $desc"
    else
        echo "FAIL - $desc"
        FAILED=$((FAILED + 1))
    fi
}

# --- syntax -------------------------------------------------------------------
check "bash -n backup.sh" bash -n "$SCRIPTS/backup.sh"
check "bash -n upgrade-preflight.sh" bash -n "$SCRIPTS/upgrade-preflight.sh"
check "bash -n setup.sh" bash -n "$SCRIPTS/setup.sh"

# --- backup: ok ---------------------------------------------------------------
OK_DIR="$WORK/ok"
mkdir -p "$OK_DIR"
BACKUP_DIR="$OK_DIR" BACKUP_RUSTFS=false "$SCRIPTS/backup.sh" >"$WORK/ok.out" 2>&1
check "backup ok: exit 0" test $? -eq 0
shopt -s nullglob
files=("$OK_DIR"/kaiku-*.sql.gz)
check "backup ok: exactly one dump" test "${#files[@]}" -eq 1
check "backup ok: dump complete marker" bash -c 'zcat "$1" | grep -q "dump complete"' _ "${files[0]:-/nonexistent}"

# --- backup: failing dump -----------------------------------------------------
FAIL_DIR="$WORK/fail"
mkdir -p "$FAIL_DIR"
FAKE_DOCKER_MODE=fail BACKUP_DIR="$FAIL_DIR" BACKUP_RUSTFS=false "$SCRIPTS/backup.sh" >"$WORK/fail.out" 2>&1
rc=$?
check "backup fail: exit non-zero" test "$rc" -ne 0
left=("$FAIL_DIR"/*.sql.gz)
check "backup fail: no .sql.gz left behind" test "${#left[@]}" -eq 0

# --- backup: failure hook -------------------------------------------------------
FAKE_DOCKER_MODE=fail BACKUP_ON_FAILURE="touch '$WORK/hook'; false" \
    BACKUP_DIR="$FAIL_DIR" BACKUP_RUSTFS=false "$SCRIPTS/backup.sh" >"$WORK/hook.out" 2>&1
rc=$?
check "backup hook: runs when the backup fails" test -e "$WORK/hook"
check "backup hook: keeps the exit code of the backup" test "$rc" -eq 1
check "backup hook: a failing hook is reported" grep -q "BACKUP_ON_FAILURE failed" "$WORK/hook.out"
rm -f "$WORK/hook"
BACKUP_ON_FAILURE="touch '$WORK/hook'" BACKUP_DIR="$OK_DIR" BACKUP_RUSTFS=false "$SCRIPTS/backup.sh" >/dev/null 2>&1
check "backup hook: silent when the backup works" test ! -e "$WORK/hook"

# --- backup: object storage -----------------------------------------------------
VOL_DIR="$WORK/vol"
BACKUP_DIR="$VOL_DIR" "$SCRIPTS/backup.sh" >"$WORK/vol.out" 2>&1
rc=$?
check "backup rustfs: a missing volume is a failure" test "$rc" -eq 1
check "backup rustfs: the database dump is kept" bash -c "ls '$VOL_DIR'/kaiku-2*.sql.gz >/dev/null"

check "backup: exec used in-container POSTGRESQL_PASSWORD" grep -q 'POSTGRESQL_PASSWORD' "$FAKE_DOCKER_LOG"

# --- backup: truncated dump (docker exits 0, no trailer) -----------------------
TR_DIR="$WORK/trunc"
mkdir -p "$TR_DIR"
FAKE_DOCKER_MODE=truncated BACKUP_DIR="$TR_DIR" BACKUP_RUSTFS=false "$SCRIPTS/backup.sh" >"$WORK/trunc.out" 2>&1
rc=$?
check "backup truncated: exit non-zero" test "$rc" -ne 0
left=("$TR_DIR"/*.sql.gz)
check "backup truncated: no .sql.gz left behind" test "${#left[@]}" -eq 0

# --- preflight check 4: truncated latest dump is rejected ----------------------
mkdir -p "$WORK/pfbackups"
printf -- '-- PostgreSQL database dump\nSELECT 1;\n' | gzip > "$WORK/pfbackups/kaiku-2024-01-01_000000.sql.gz"

# --- preflight: migration version comparison (check 5) -------------------------
MIG="$WORK/migrations"
mkdir -p "$MIG" "$WORK/pfbackups"
touch "$MIG/20240101000001_a.sql" "$MIG/20240101000002_b.sql"
pf() { MIGRATIONS_DIR="$MIG" BACKUP_DIR="$WORK/pfbackups" "$SCRIPTS/upgrade-preflight.sh" 2>&1; }
out=$(pf)
check "preflight: truncated backup fails check 4" grep -q "corrupt or incomplete" <<<"$out"
rm -f "$WORK"/pfbackups/*.sql.gz
out=$(FAKE_DOCKER_MIGRATIONS="20240101000001" pf)
check "preflight: 1 pending migration reported" grep -q "1 pending migration" <<<"$out"
out=$(FAKE_DOCKER_MIGRATIONS="20240101000001 20240101000002 20240101000009" pf)
check "preflight: DB version unknown to repo fails" grep -q "missing from the repo" <<<"$out"

# --- preflight: PostgreSQL major version (check 7) ------------------------------
pf7() { COMPOSE_DIR="$WORK" pf; }
out=$(pf7)
check "preflight: same PostgreSQL major passes" grep -q "both PostgreSQL 18" <<<"$out"
out=$(FAKE_PG_DATA=17 pf7)
check "preflight: other PostgreSQL major fails" grep -q "data is PostgreSQL 17, the compose file starts PostgreSQL 18" <<<"$out"
out=$(FAKE_PG_IMAGE="" FAKE_PG_DATA=" " pf7)
check "preflight: unreadable PostgreSQL version fails" grep -q "could not compare" <<<"$out"

# --- dump-complete check under pipefail ---------------------------------------
# A `tail` shim that writes its lines slowly: `... | tail -n 5 | grep -q` lets
# grep exit at the marker, the next write raises SIGPIPE in tail, and pipefail
# turns a complete dump into a failure. The check must not depend on that race.
REAL_TAIL="$(command -v tail)"
mkdir -p "$WORK/slowtail"
cat >"$WORK/slowtail/tail" <<SHIM
#!/usr/bin/env bash
[ "\$*" = "-n 5" ] || exec "$REAL_TAIL" "\$@"
"$REAL_TAIL" -n 5 | while IFS= read -r line; do
    printf '%s\n' "\$line" || exit 141
    sleep 0.2
done
exit "\${PIPESTATUS[1]}"
SHIM
chmod +x "$WORK/slowtail/tail"

SP_DIR="$WORK/sigpipe"
mkdir -p "$SP_DIR"
PATH="$WORK/slowtail:$PATH" BACKUP_DIR="$SP_DIR" BACKUP_RUSTFS=false "$SCRIPTS/backup.sh" >"$WORK/sigpipe.out" 2>&1
check "backup sigpipe: complete dump accepted" test $? -eq 0
kept=("$SP_DIR"/kaiku-*.sql.gz)
check "backup sigpipe: dump kept" test "${#kept[@]}" -eq 1

rm -f "$WORK"/pfbackups/*.sql.gz
printf -- '-- PostgreSQL database dump\nSELECT 1;\n--\n-- PostgreSQL database dump complete\n--\n\n' \
    | gzip > "$WORK/pfbackups/kaiku-2024-01-02_000000.sql.gz"
out=$(PATH="$WORK/slowtail:$PATH" pf)
check "preflight sigpipe: complete backup passes check 4" grep -q "dump complete (" <<<"$out"

# --- preflight: rate limiter loaded (check 8) ----------------------------------
# Checks 1-7 pass in these runs (healthy containers, a complete backup from
# above, the repo's migrations applied, a parseable compose
# directory, one PostgreSQL major version), so
# the exit status is check 8's.
pf8() { COMPOSE_DIR="$WORK" MIN_FREE_DISK_PCT=0 FAKE_DOCKER_MIGRATIONS="20240101000001 20240101000002" pf; }
exits() { # exits <description> <expected> <actual>
    check "$1: exit $2" test "$3" -eq "$2"
}
# Log lines as the server writes them (one JSON object per line).
START='{"level":"INFO","fields":{"message":"Starting Kaiku Server","version":"1.0.0"}}'
LOADED='{"level":"INFO","fields":{"message":"Rate limiter initialized"}}'
FAILED_LINE='{"level":"WARN","fields":{"message":"Rate limiter initialization failed: NOPERM. Rate limiting disabled."}}'
FATAL='{"level":"ERROR","fields":{"message":"the server does not start: rate limiter not loaded","error":"rate limiting is enabled, but …"}}'
OFF='{"level":"INFO","fields":{"message":"Rate limiting disabled by configuration"}}'
LISTEN='{"level":"INFO","fields":{"message":"Server listening","address":"0.0.0.0:8080"}}'
REFUSED="NOPERM User default has no permissions to run the 'script|load' command"
log() { printf '%s\n' "$@"; }

out=$(FAKE_DOCKER_SERVER_LOG="$(log "$START" "$LOADED" "$LISTEN")" pf8)
rc=$?
exits "preflight 8: clean start, live test ok" 0 "$rc"
check "preflight 8: clean start: checks 1-7 pass as well" grep -q "Preflight OK — safe to deploy" <<<"$out"
check "preflight 8: clean start, live test ok: passes" grep -q "✓ the rate limiter loaded at the server's last start" <<<"$out"
for answer in "$REFUSED" "NOAUTH Authentication required." "AUTH failed: WRONGPASS invalid username-password pair or user is disabled."; do
    out=$(FAKE_DOCKER_SERVER_LOG="$(log "$START" "$LOADED" "$LISTEN")" FAKE_DOCKER_SCRIPT_LOAD="$answer" pf8)
    rc=$?
    exits "preflight 8: clean start, default user refused (${answer%% *})" 0 "$rc"
    check "preflight 8: clean start, default user refused (${answer%% *}): warns" grep -q "! WARNING: the rate limiter loaded at the server's last start, but the live test was refused for canis-valkey's default user" <<<"$out"
    check "preflight 8: clean start, default user refused (${answer%% *}): conditional" grep -q "if the server uses that user, the new version will not start" <<<"$out"
    check "preflight 8: clean start, default user refused (${answer%% *}): names the server's user" grep -q "valkey-cli --user <user>" <<<"$out"
    check "preflight 8: clean start, default user refused (${answer%% *}): no ✗" bash -c '! grep -q "✗.*rate limiter\|✗.*will not start" <<<"$1"' _ "$out"
done
STOREWIDE="ERR unknown command 'SCRIPT', with args beginning with: 'LOAD' 'return 1'"
out=$(FAKE_DOCKER_SERVER_LOG="$(log "$START" "$LOADED" "$LISTEN")" FAKE_DOCKER_SCRIPT_LOAD="$STOREWIDE" pf8)
rc=$?
exits "preflight 8: clean start, the store refuses the command itself" 1 "$rc"
check "preflight 8: clean start, the store refuses the command itself: fails" grep -q "✗ the rate limiter loaded at the server's last start, but canis-valkey refused SCRIPT LOAD" <<<"$out"
check "preflight 8: clean start, the store refuses the command itself: names the answer" grep -q "ERR unknown command 'SCRIPT'" <<<"$out"
check "preflight 8: clean start, the store refuses the command itself: no warning instead" bash -c '! grep -q "! WARNING: the rate limiter loaded" <<<"$1"' _ "$out"
out=$(FAKE_DOCKER_SERVER_LOG="$(log "$START" "$LOADED" "$LISTEN")" FAKE_DOCKER_VALKEY_EXEC_FAIL=1 pf8)
rc=$?
exits "preflight 8: clean start, no live test" 0 "$rc"
check "preflight 8: clean start, no live test: warns, not checked" grep -q "! WARNING: the rate limiter loaded at the server's last start; the live test on canis-valkey could not run" <<<"$out"
check "preflight 8: clean start, no live test: never claims a check" bash -c '! grep -q "✓ the rate limiter loaded" <<<"$1"' _ "$out"
out=$(FAKE_DOCKER_SERVER_LOG="$(log "$START" "$FAILED_LINE")" pf8)
rc=$?
exits "preflight 8: earlier version without limiter" 1 "$rc"
check "preflight 8: earlier version without limiter: fails" grep -q "✗ the server's last start logged 'Rate limiter initialization failed'" <<<"$out"
out=$(FAKE_DOCKER_SERVER_LOG="$(log "$START" "$LOADED" "$LISTEN" "$START" "$FATAL")" pf8)
rc=$?
exits "preflight 8: earlier success, then a refused start" 1 "$rc"
check "preflight 8: earlier success, then a refused start: fails" grep -q "✗ the server's last start was refused" <<<"$out"
check "preflight 8: earlier success, then a refused start: no ✓" bash -c '! grep -q "✓ the rate limiter loaded" <<<"$1"' _ "$out"
out=$(FAKE_DOCKER_SERVER_LOG="$(log "$START" "$LOADED" "$LISTEN" "$START")" pf8)
rc=$?
exits "preflight 8: an earlier start's success" 0 "$rc"
check "preflight 8: an earlier start's success does not count" grep -q "! WARNING: the server's last start logged nothing about the rate limiter" <<<"$out"
check "preflight 8: an earlier start's success: no ✓" bash -c '! grep -q "✓ the rate limiter loaded" <<<"$1"' _ "$out"
out=$(FAKE_DOCKER_SERVER_LOG="$(log "$START" "$FAILED_LINE" "$START" "$LOADED" "$LISTEN")" pf8)
rc=$?
exits "preflight 8: only the last start counts" 0 "$rc"
check "preflight 8: only the last start counts" grep -q "✓ the rate limiter loaded at the server's last start" <<<"$out"
out=$(FAKE_DOCKER_SERVER_LOG="$(log "$START" "$FAILED_LINE" '{"level":"INFO","fields":{"message":"note","text":"Rate limiter initialized"}}')" pf8)
rc=$?
exits "preflight 8: the words in another field" 1 "$rc"
check "preflight 8: the words in another field do not count" grep -q "✗ the server's last start logged 'Rate limiter initialization failed'" <<<"$out"
out=$(FAKE_DOCKER_SERVER_LOG="$(log "$START" "$OFF" "$LISTEN")" pf8)
rc=$?
exits "preflight 8: switched off" 0 "$rc"
check "preflight 8: switched off: passes" grep -q "✓ rate limiting is switched off" <<<"$out"
out=$(FAKE_DOCKER_SERVER_LOG="$(log "$LISTEN")" pf8)
rc=$?
exits "preflight 8: last start not in the log, live test ok" 0 "$rc"
check "preflight 8: last start not in the log, live test ok: warns" grep -q "! WARNING: the server's log no longer shows its last start" <<<"$out"
check "preflight 8: last start not in the log, live test ok: names the other user" grep -q "valkey-cli --user <user>" <<<"$out"
check "preflight 8: last start not in the log, live test ok: no ✗" bash -c '! grep -q "✗.*rate limiter\|✗.*last start" <<<"$1"' _ "$out"
out=$(FAKE_DOCKER_SERVER_LOG='' FAKE_DOCKER_SCRIPT_LOAD="$REFUSED" pf8)
rc=$?
exits "preflight 8: empty log, Valkey refuses" 1 "$rc"
check "preflight 8: empty log, Valkey refuses: fails" grep -q "✗ cannot tell from the server's log" <<<"$out"
check "preflight 8: empty log, Valkey refuses: names the answer" grep -q "did not accept SCRIPT LOAD: NOPERM" <<<"$out"
out=$(FAKE_DOCKER_SERVER_LOG='' FAKE_DOCKER_VALKEY_EXEC_FAIL=1 pf8)
rc=$?
exits "preflight 8: empty log, no live test" 1 "$rc"
check "preflight 8: empty log, no live test: fails" grep -q "✗ cannot tell from the server's log" <<<"$out"
out=$(FAKE_DOCKER_LOGS_FAIL=1 pf8)
rc=$?
exits "preflight 8: unreadable log" 1 "$rc"
check "preflight 8: unreadable log fails" grep -q "✗ could not read the canis-server logs" <<<"$out"

# An `awk` that dies while reading the log: the check must not read that as
# a start without a limiter message.
mkdir -p "$WORK/badawk"
printf '#!/usr/bin/env bash\ncat >/dev/null\nexit 2\n' >"$WORK/badawk/awk"
chmod +x "$WORK/badawk/awk"
out=$(PATH="$WORK/badawk:$PATH" FAKE_DOCKER_SERVER_LOG="$(log "$START" "$LOADED" "$LISTEN")" pf8)
rc=$?
exits "preflight 8: log reader fails" 1 "$rc"
check "preflight 8: log reader fails: fails" grep -q "✗ could not read the canis-server logs" <<<"$out"

# --- setup: settings of a new server ---------------------------------------------
SETUP="$WORK/setup"
setup() { # setup <directory> <options...>
    local dir="$1"
    shift
    mkdir -p "$dir"
    COMPOSE_DIR="$dir" WAIT_TRIES=1 "$SCRIPTS/setup.sh" "$@" </dev/null 2>&1
}
value() { sed -n "s/^$2=//p" "$1/.env"; } # value <directory> <variable>
HOME_ARGS=(--domain chat.example.com --email me@example.com --version v1.2.3-rc.1 --lan-ip 192.168.1.20)

out=$(setup "$SETUP/home" "${HOME_ARGS[@]}" --no-start)
check "setup home: exit 0" test $? -eq 0
check "setup home: only the owner reads .env" test "$(stat -c %a "$SETUP/home/.env")" = 600
check "setup home: version without v" test "$(value "$SETUP/home" KAIKU_VERSION)" = 1.2.3-rc.1
check "setup home: voice inside and outside" test "$(value "$SETUP/home" VOICE_ADVERTISE_ADDRESSES)" = chat.example.com,192.168.1.20
check "setup home: no TURN without a fixed address" test "$(value "$SETUP/home" COTURN_REPLICAS)$(value "$SETUP/home" TURN_SERVER)" = 0
check "setup home: signing keys are a pair" bash -c '
    test "$(sed -n "s/^JWT_PRIVATE_KEY=//p" "$1" | base64 -d | openssl pkey -pubout)" = \
         "$(sed -n "s/^JWT_PUBLIC_KEY=//p" "$1" | base64 -d)"' _ "$SETUP/home/.env"
for name in POSTGRES_PASSWORD VALKEY_PASSWORD MFA_ENCRYPTION_KEY S3_ACCESS_KEY S3_SECRET_KEY TURN_SHARED_SECRET GRAFANA_ADMIN_PASSWORD; do
    check "setup home: $name is made" grep -qE "^$name=[0-9a-f]{24,64}$" "$SETUP/home/.env"
    check "setup home: $name is not printed" bash -c '! grep -qF "$1" <<<"$2"' _ "$(value "$SETUP/home" "$name")" "$out"
done
check "setup home: every variable reaches the compose file or is named there" bash -c '
    for v in $(sed -n "s/^\([A-Z0-9_]*\)=.*/\1/p" "$1"); do
        grep -q "\${$v[:}]" "$2" || { echo "unused: $v"; exit 1; }
    done' _ "$SETUP/home/.env" "$SCRIPTS/../compose/docker-compose.yml"

before=$(cat "$SETUP/home/.env")
out=$(setup "$SETUP/home" "${HOME_ARGS[@]}" --no-start)
check "setup again: refuses" test $? -eq 1
check "setup again: .env untouched" test "$(cat "$SETUP/home/.env")" = "$before"

setup "$SETUP/fixed" "${HOME_ARGS[@]}" --public-ip 203.0.113.5 --no-start >/dev/null
check "setup fixed address: TURN on" test "$(value "$SETUP/fixed" COTURN_REPLICAS)" = 1
check "setup fixed address: PUBLIC_IP" test "$(value "$SETUP/fixed" PUBLIC_IP)" = 203.0.113.5

n=0
refused() { # refused <what> <options...>
    local what="$1"
    n=$((n + 1))
    shift
    setup "$SETUP/bad$n" "$@" --no-start >/dev/null
    check "setup refuses $what" test $? -eq 1
    check "setup refuses $what: writes nothing" test -z "$(ls -A "$SETUP/bad$n")"
}
refused "a missing domain" --email me@example.com --version 1.2.3 --lan-ip 192.168.1.20
refused "an address instead of a name" "${HOME_ARGS[@]}" --domain https://chat.example.com
refused "an IP as domain" "${HOME_ARGS[@]}" --domain 192.168.1.20
refused "a domain with a second line" "${HOME_ARGS[@]}" --domain $'chat.example.com\nPUBLIC_IP=1.2.3.4'
refused "a missing e-mail address" --domain chat.example.com --version 1.2.3 --lan-ip 192.168.1.20
refused "a wrong IP" "${HOME_ARGS[@]}" --public-ip 203.0.113.500

: >"$FAKE_DOCKER_LOG"
FAKE_DOCKER_BUCKET=200 setup "$SETUP/start" "${HOME_ARGS[@]}" >/dev/null
check "setup start: exit 0" test $? -eq 0
check "setup start: storage, bucket, then the rest" test "$(grep -o 'up -d.*\|exec -T rustfs' "$FAKE_DOCKER_LOG" | tr '\n' ',')" = "up -d rustfs,exec -T rustfs,up -d,"
check "setup start: waits for the server" grep -q "exec -T server curl" "$FAKE_DOCKER_LOG"
: >"$FAKE_DOCKER_LOG"
out=$(FAKE_DOCKER_BUCKET=503 setup "$SETUP/nobucket" "${HOME_ARGS[@]}")
check "setup start: no storage is a failure" test $? -eq 1
check "setup start: says where to look" grep -q "logs rustfs" <<<"$out"
before=$(cat "$SETUP/nobucket/.env")
out=$(setup "$SETUP/nobucket" --resume)
check "setup resume: exit 0" test $? -eq 0
check "setup resume: .env untouched" test "$(cat "$SETUP/nobucket/.env")" = "$before"
check "setup resume: names the address" grep -q "Open https://chat.example.com" <<<"$out"
out=$(FAKE_DOCKER_SERVER_DOWN=1 setup "$SETUP/nobucket" --resume)
check "setup start: a server that does not start is a failure" test $? -eq 1
check "setup start: no account hints then" bash -c '! grep -q setup-code <<<"$1"' _ "$out"
setup "$SETUP/none" --resume >/dev/null
check "setup resume: needs a .env" test $? -eq 1
setup "$SETUP/nobucket" --resume --no-start >/dev/null
check "setup resume: not together with --no-start" test $? -eq 1
out=$(FAKE_DOCKER_DOWN=1 setup "$SETUP/down" "${HOME_ARGS[@]}")
check "setup: Docker does not answer: failure" test $? -eq 1
check "setup: Docker does not answer: writes nothing" test ! -e "$SETUP/down/.env"
POSTGRES_PASSWORD=exported FAKE_DOCKER_ENV_LOG="$SETUP/env.log" setup "$SETUP/nobucket" --resume >/dev/null
check "setup: .env wins over exported variables" test "$(sort -u "$SETUP/env.log")" = "pg="
out=$(FAKE_DOCKER_VOLUMES=second_postgres_data setup "$SETUP/second" "${HOME_ARGS[@]}")
check "setup: data of another installation is a failure" test $? -eq 1
check "setup: data of another installation: writes nothing" test ! -e "$SETUP/second/.env"

if [ "$FAILED" -gt 0 ]; then
    echo "$FAILED check(s) failed"
    exit 1
fi
echo "All ops-script tests passed"
