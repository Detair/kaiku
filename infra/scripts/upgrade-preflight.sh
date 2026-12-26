#!/usr/bin/env bash
# Pre-upgrade safety checks for Kaiku. Run ON THE VPS before any deploy.
#
# Usage (on the VPS):
#   /opt/kaiku/infra/scripts/upgrade-preflight.sh
#
# Exits non-zero if any check fails — do not deploy until all pass.
# Companion playbook: docs/ops/upgrade-playbook.md
#
# Environment variables (defaults shown):
#   COMPOSE_DIR=/opt/kaiku/infra/compose
#   BACKUP_DIR=/var/lib/kaiku/backups
#   MIGRATIONS_DIR=/opt/kaiku/server/migrations
#   POSTGRES_CONTAINER=canis-postgres
#   HEALTH_URL=http://localhost:8080/health   # compose does not publish the
#                                             # server port: use https://<domain>/health
#   MIN_FREE_DISK_PCT=20
#   MAX_BACKUP_AGE_HOURS=26

set -uo pipefail

COMPOSE_DIR="${COMPOSE_DIR:-/opt/kaiku/infra/compose}"
BACKUP_DIR="${BACKUP_DIR:-/var/lib/kaiku/backups}"
MIGRATIONS_DIR="${MIGRATIONS_DIR:-/opt/kaiku/server/migrations}"
PG="${POSTGRES_CONTAINER:-canis-postgres}"
HEALTH_URL="${HEALTH_URL:-http://localhost:8080/health}"
MIN_FREE_DISK_PCT="${MIN_FREE_DISK_PCT:-20}"
MAX_BACKUP_AGE_HOURS="${MAX_BACKUP_AGE_HOURS:-26}"

FAILURES=0

pass() { echo "  ✓ $1"; }
fail() {
    echo "  ✗ $1" >&2
    FAILURES=$((FAILURES + 1))
}

echo "=== Kaiku upgrade preflight ($(date)) ==="

# --- 1. Core services healthy ------------------------------------------------
echo "[1/7] Service health"
for c in canis-server "$PG" canis-valkey canis-caddy; do
    state=$(docker inspect --format '{{.State.Status}}{{if .State.Health}}/{{.State.Health.Status}}{{end}}' "$c" 2>/dev/null || echo "missing")
    case "$state" in
        running | running/healthy) pass "$c: $state" ;;
        *) fail "$c: $state" ;;
    esac
done

# --- 2. Server HTTP health ----------------------------------------------------
echo "[2/7] Server /health endpoint"
if curl -sf --max-time 5 "$HEALTH_URL" > /dev/null; then
    pass "server responds healthy"
else
    fail "server /health did not respond OK"
fi

# --- 3. Disk space -------------------------------------------------------------
echo "[3/7] Disk space (need >${MIN_FREE_DISK_PCT}% free)"
used_pct=$(df --output=pcent / | tail -1 | tr -dc '0-9')
free_pct=$((100 - used_pct))
if [ "$free_pct" -gt "$MIN_FREE_DISK_PCT" ]; then
    pass "${free_pct}% free on /"
else
    fail "only ${free_pct}% free on / — image pull + old image may not fit"
fi

# --- 4. Backup recency ----------------------------------------------------------
echo "[4/7] Backup recency (<${MAX_BACKUP_AGE_HOURS}h, integrity-checked)"
latest_backup=$(find "$BACKUP_DIR" -name 'kaiku-2*.sql.gz' -printf '%T@ %p\n' 2>/dev/null | sort -rn | head -1 | cut -d' ' -f2-)
if [ -z "$latest_backup" ]; then
    fail "no postgres backup found in $BACKUP_DIR — run infra/scripts/backup.sh first"
else
    age_hours=$(( ($(date +%s) - $(stat -c %Y "$latest_backup")) / 3600 ))
    if [ "$age_hours" -lt "$MAX_BACKUP_AGE_HOURS" ] && gzip -t "$latest_backup" 2>/dev/null \
        && grep -q "PostgreSQL database dump complete" <<<"$(zcat "$latest_backup" | tail -n 5)"; then
        pass "latest backup ${age_hours}h old, gzip intact, dump complete ($(basename "$latest_backup"))"
    else
        fail "latest backup is ${age_hours}h old, corrupt or incomplete — take a fresh one before upgrading"
    fi
fi

# --- 5. Pending migrations (informational gate) --------------------------------
echo "[5/7] Migration delta (repo vs database)"
# Compare versions (numeric filename prefixes vs _sqlx_migrations.version),
# not counts: a renamed or missing migration must not hide behind equal totals.
repo_versions=$(find "$MIGRATIONS_DIR" -maxdepth 1 -name '*.sql' -printf '%f\n' 2>/dev/null \
    | sed -n 's/^\([0-9][0-9]*\)_.*/\1/p' | sed 's/^0*\([0-9]\)/\1/' | sort -u)
if db_versions=$(docker exec "$PG" sh -c \
    'PGPASSWORD="$POSTGRESQL_PASSWORD" psql -U "$POSTGRESQL_USERNAME" -d "$POSTGRESQL_DATABASE" -tAc "SELECT version FROM _sqlx_migrations"' 2>/dev/null); then
    db_versions=$(printf '%s\n' "$db_versions" | sed '/^$/d' | sort -u)
    unknown=$(comm -13 <(printf '%s\n' "$repo_versions") <(printf '%s\n' "$db_versions") | sed '/^$/d')
    pending=$(comm -23 <(printf '%s\n' "$repo_versions") <(printf '%s\n' "$db_versions") | sed '/^$/d')
    if [ -n "$unknown" ]; then
        fail "database has migration version(s) missing from the repo ($(echo "$unknown" | tr '\n' ' ')) — checkout is older than the running data; git pull first"
    else
        pending_count=$(printf '%s' "$pending" | grep -c . || true)
        pass "$pending_count pending migration(s) will apply on server start"
        if [ "$pending_count" -gt 0 ]; then
            echo "    NOTE: there are NO down-migrations — rollback after a migration"
            echo "    means restoring the database from backup (see the playbook)."
        fi
    fi
else
    fail "could not read _sqlx_migrations from the database"
fi

# --- 6. Compose config + rollback reference -------------------------------------
echo "[6/7] Compose config & current image (record for rollback)"
if (cd "$COMPOSE_DIR" && docker compose config -q 2>/dev/null); then
    pass "docker compose config parses"
else
    fail "docker compose config is invalid — fix before deploying"
fi
# .Image, not the tag: the tag may point to a newer image by now
server_image=$(docker inspect -f '{{.Image}}' canis-server 2>/dev/null || true)
current_image=""
if [ -n "$server_image" ]; then
    current_image=$(docker image inspect --format '{{index .RepoDigests 0}}' "$server_image" 2>/dev/null || true)
    # Locally built images have no RepoDigests: fall back to the image id.
    [ -n "$current_image" ] || current_image=$(docker image inspect --format '{{.Id}}' "$server_image" 2>/dev/null || true)
fi
[ -n "$current_image" ] || current_image="unknown"
echo "    Current server image (pin this for rollback): $current_image"

# --- 7. PostgreSQL major version --------------------------------------------------
# PostgreSQL only opens a data directory of its own major version. `up -d`
# replaces the container as soon as the compose file names another image, so
# compare before that happens. Pulls the image if it is not there yet.
echo "[7/7] PostgreSQL major version (data directory vs compose image)"
data_major=$(docker exec "$PG" sh -c 'cat "${PGDATA:-/bitnami/postgresql/data}/PG_VERSION"' 2>/dev/null | tr -dc '0-9')
pg_image=$(cd "$COMPOSE_DIR" && docker compose config --images postgres 2>/dev/null | head -1)
image_major=""
if [ -n "$pg_image" ]; then
    image_major=$(docker run --rm --entrypoint postgres "$pg_image" --version 2>/dev/null \
        | sed -n 's/^postgres (PostgreSQL) \([0-9][0-9]*\).*/\1/p')
fi
if [ -z "$data_major" ] || [ -z "$image_major" ]; then
    fail "could not compare (data: '${data_major:-?}', image: '${image_major:-?}') — check by hand before 'docker compose up -d'"
elif [ "$data_major" = "$image_major" ]; then
    pass "data and image are both PostgreSQL $data_major"
else
    running_image=$(docker inspect -f '{{.Image}}' "$PG" 2>/dev/null || true)
    fail "the data is PostgreSQL $data_major, the compose file starts PostgreSQL $image_major, which cannot open it"
    echo "    Keep the PostgreSQL you have for now:"
    echo "      docker tag ${running_image:-<image id>} kaiku-postgres:$data_major"
    echo "      and POSTGRES_IMAGE=kaiku-postgres:$data_major in $COMPOSE_DIR/.env"
    echo "    Moving the data: docs/ops/upgrade-playbook.md, \"PostgreSQL major versions\"."
fi

echo
if [ "$FAILURES" -gt 0 ]; then
    echo "PREFLIGHT FAILED: $FAILURES check(s) — do not deploy."
    exit 1
fi
echo "Preflight OK — safe to deploy."
