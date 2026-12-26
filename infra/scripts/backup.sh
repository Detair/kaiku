#!/usr/bin/env bash
# Daily backup for Kaiku: PostgreSQL dump + (optional) RustFS object data.
#
# Usage:
#   ./infra/scripts/backup.sh
#
# Crontab (daily at 03:00):
#   0 3 * * * /opt/kaiku/infra/scripts/backup.sh >> /var/log/kaiku-backup.log 2>&1
#
# Restore procedure + drill checklist: docs/ops/backup-restore-runbook.md
#
# Environment variables (all optional, defaults shown):
#   BACKUP_DIR=/var/lib/kaiku/backups
#   POSTGRES_CONTAINER=canis-postgres
#   RETENTION_DAYS=7
#   BACKUP_RUSTFS=true            # also archive the RustFS data volume
#   RUSTFS_VOLUME=compose_rustfs_data   # docker volume holding object data
#                                       # (verify: docker volume ls | grep rustfs)
#   RUSTFS_RETENTION_DAYS=7
#   BACKUP_ON_FAILURE=            # shell command to run when the backup fails,
#                                 # e.g. 'curl -fsS -m 10 -d "Kaiku backup failed" https://ntfy.example.com/ops'

set -euo pipefail

# Tell somebody: a line in a log file is only seen by who looks there.
on_exit() {
    local rc=$?
    if [ "$rc" -ne 0 ] && [ -n "${BACKUP_ON_FAILURE:-}" ]; then
        sh -c "$BACKUP_ON_FAILURE" \
            || echo "[$(date)] ERROR: BACKUP_ON_FAILURE failed as well" >&2
    fi
    exit "$rc"
}
trap on_exit EXIT

BACKUP_DIR="${BACKUP_DIR:-/var/lib/kaiku/backups}"
CONTAINER="${POSTGRES_CONTAINER:-canis-postgres}"
RETENTION_DAYS="${RETENTION_DAYS:-7}"
BACKUP_RUSTFS="${BACKUP_RUSTFS:-true}"
RUSTFS_VOLUME="${RUSTFS_VOLUME:-compose_rustfs_data}"
RUSTFS_RETENTION_DAYS="${RUSTFS_RETENTION_DAYS:-7}"
TIMESTAMP=$(date +%Y-%m-%d_%H%M%S)
BACKUP_FILE="${BACKUP_DIR}/kaiku-${TIMESTAMP}.sql.gz"
RUSTFS_FILE="${BACKUP_DIR}/kaiku-rustfs-${TIMESTAMP}.tar.gz"

mkdir -p "$BACKUP_DIR"

echo "[$(date)] Starting backup..."

# --- PostgreSQL ------------------------------------------------------------

# Credentials come from the Bitnami env inside the container (POSTGRESQL_*).
# Single quotes: the variables must expand inside the container, not here.
if ! docker exec "$CONTAINER" sh -c \
    'PGPASSWORD="$POSTGRESQL_PASSWORD" pg_dump -U "$POSTGRESQL_USERNAME" "$POSTGRESQL_DATABASE"' \
    | gzip > "$BACKUP_FILE"; then
    echo "[$(date)] ERROR: pg_dump failed!" >&2
    rm -f "$BACKUP_FILE"
    exit 1
fi

# Verify: non-empty, the gzip stream is intact, and pg_dump reached its
# trailer (a failed dump piped through gzip still yields a ~20-byte valid
# gzip file, so integrity alone is not enough). The tail is captured first:
# `tail | grep -q` under pipefail can fail on SIGPIPE once grep has matched.
if [ -s "$BACKUP_FILE" ] && gzip -t "$BACKUP_FILE" 2>/dev/null \
    && grep -q "PostgreSQL database dump complete" <<<"$(zcat "$BACKUP_FILE" | tail -n 5)"; then
    SIZE=$(du -h "$BACKUP_FILE" | cut -f1)
    echo "[$(date)] Postgres backup complete: $BACKUP_FILE ($SIZE)"
else
    echo "[$(date)] ERROR: Postgres backup missing, corrupt or incomplete!" >&2
    rm -f "$BACKUP_FILE"
    exit 1
fi

# --- RustFS object data (uploads, avatars, emoji) ---------------------------
# Archives the docker volume contents. RustFS keeps running during the tar;
# for the beta's traffic level a live snapshot is acceptable (worst case: a
# file uploaded mid-backup lands in the next day's archive).

FAILED=0
if [ "$BACKUP_RUSTFS" = "true" ]; then
    if docker volume inspect "$RUSTFS_VOLUME" >/dev/null 2>&1; then
        if docker run --rm \
            -v "${RUSTFS_VOLUME}:/data:ro" \
            -v "${BACKUP_DIR}:/backup" \
            alpine tar czf "/backup/$(basename "$RUSTFS_FILE")" -C /data . \
            && [ -s "$RUSTFS_FILE" ] && gzip -t "$RUSTFS_FILE" 2>/dev/null; then
            SIZE=$(du -h "$RUSTFS_FILE" | cut -f1)
            echo "[$(date)] RustFS backup complete: $RUSTFS_FILE ($SIZE)"
        else
            echo "[$(date)] ERROR: RustFS backup missing or corrupt!" >&2
            rm -f "$RUSTFS_FILE"
            FAILED=1
        fi
    else
        echo "[$(date)] ERROR: RustFS volume '$RUSTFS_VOLUME' not found, uploads are not backed up." \
            "Set RUSTFS_VOLUME, or BACKUP_RUSTFS=false if they are stored elsewhere" >&2
        FAILED=1
    fi
fi

# --- Retention ---------------------------------------------------------------

find "$BACKUP_DIR" -name "kaiku-2*.sql.gz" -mtime +"$RETENTION_DAYS" -delete
find "$BACKUP_DIR" -name "kaiku-rustfs-*.tar.gz" -mtime +"$RUSTFS_RETENTION_DAYS" -delete
REMAINING=$(find "$BACKUP_DIR" -name "kaiku-*.gz" | wc -l)
echo "[$(date)] Retained $REMAINING backup file(s)"
exit "$FAILED"
