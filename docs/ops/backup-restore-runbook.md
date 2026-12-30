# Backup & Restore Runbook

> Companion to `infra/scripts/backup.sh`. Covers what is backed up, how to
> restore each piece, the periodic restore drill, and the one-time VPS
> verification checklist.
>
> Created 2026-06-12. Deploys and all commands on the host are run by the
> operator — never automated. Container names (`canis-*`), the database name
> `voicechat` and the volume name `compose_rustfs_data` are those of the
> shipped `infra/compose/docker-compose.yml` started from `infra/compose/`.

## What is backed up

| Data | Mechanism | File pattern | Default retention |
|---|---|---|---|
| PostgreSQL (`voicechat` DB — all messages, guilds, users, keys metadata) | `pg_dump \| gzip` via the `canis-postgres` container | `kaiku-<ts>.sql.gz` | 7 days |
| RustFS object data (uploads, avatars, custom emoji) | tar of the docker volume | `kaiku-rustfs-<ts>.tar.gz` | 7 days |

Backups land in `/var/lib/kaiku/backups` on the VPS. Both archives are
integrity-checked (`gzip -t`) at creation time — an empty or truncated
archive fails the run loudly instead of rotting silently.

**Not covered, and you need it: `infra/compose/.env`.** It holds keys that
exist nowhere else. Keep a copy in a password manager or another safe place off
the host, and renew the copy whenever you change the file. Do not put it next to
the backups: whoever finds both can read everything.

| Without the old value of | a restored server loses |
|---|---|
| `MFA_ENCRYPTION_KEY` | all authenticator apps, SSO provider secrets, webhook signing secrets and webhook tokens |
| `JWT_PRIVATE_KEY`, `JWT_PUBLIC_KEY` | all sessions: everybody signs in again; without `AUTH_HMAC_KEY` also all recovery codes |
| `AUTH_HMAC_KEY` (if set) | open sign-ins and phone setups, all recovery codes |
| `PUBLIC_URL` / `DOMAIN` (if changed) | all passkeys and key phones |

Recovery codes that ended with their key are still counted in Settings until new ones are created there.

The passwords for PostgreSQL, Valkey and the object storage are in it too; they
can be set anew.

**Not covered, acceptable:** Valkey (ephemeral: sessions/presence/rate-limit state —
acceptable loss), Caddy certs (re-issued via ACME), monitoring data
(Prometheus/Tempo/Loki — operational, not user data).

> ⚠️ Off-host copies: `/var/lib/kaiku/backups` lives on the same disk as the
> data it protects. Until off-host sync exists (e.g. rclone to external
> storage), a disk failure loses both. Tracked as a follow-up below.

## One-time VPS verification checklist (operator)

The repo cannot see the VPS; verify these once and tick them off:

- [ ] Backup cron installed: `crontab -l` shows
      `0 3 * * * /opt/kaiku/infra/scripts/backup.sh >> /var/log/kaiku-backup.log 2>&1`
- [ ] A copy of `infra/compose/.env` lies off the host and is up to date
- [ ] You hear about a failed backup: `BACKUP_ON_FAILURE` in the cron line is a
      shell command that runs when the backup fails, for example
      `BACKUP_ON_FAILURE='curl -fsS -m 10 -d "Kaiku backup failed" https://ntfy.example.com/ops'`.
      Try it once with `BACKUP_DIR=/proc`, which cannot work. In a crontab, write
      `\%` for `%`
- [ ] Recent backups exist and are non-trivial:
      `ls -lah /var/lib/kaiku/backups | tail` (a fresh `.sql.gz` from last
      night, plausible size)
- [ ] RustFS volume name matches the script default:
      `docker volume ls | grep rustfs` — if it isn't `compose_rustfs_data`,
      set `RUSTFS_VOLUME=<actual>` in the cron line
- [ ] The server really stores uploads in the bundled RustFS (the backup only
      covers that): `S3_ENDPOINT=http://rustfs:9000` in the compose `.env`. If
      you use another S3 storage, back that up separately; the RustFS part of
      the script then archives an empty volume

## Restore: PostgreSQL

```bash
# 0. Only on a new host: check out the release you ran before (git checkout
#    v<version>), put your copy of .env back to infra/compose/.env and the
#    backups to /var/lib/kaiku/backups. Remove a line POSTGRES_IMAGE=… (that
#    image exists only on the old host). Then start the stack once:
#    docker compose up -d

# 1. Stop the app server so nothing writes mid-restore
docker stop canis-server

# 2. Recreate the database from the dump
docker exec canis-postgres sh -c 'PGPASSWORD="$POSTGRESQL_PASSWORD" psql -U "$POSTGRESQL_USERNAME" -d postgres \
    -c "DROP DATABASE IF EXISTS voicechat_restore;" \
    -c "CREATE DATABASE voicechat_restore OWNER voicechat;"'
gzip -t /var/lib/kaiku/backups/kaiku-<ts>.sql.gz && \
  gunzip -c /var/lib/kaiku/backups/kaiku-<ts>.sql.gz | \
  docker exec -i canis-postgres sh -c 'PGPASSWORD="$POSTGRESQL_PASSWORD" psql -v ON_ERROR_STOP=1 -U "$POSTGRESQL_USERNAME" -d voicechat_restore'
# Any ERROR: stop here. The running database is untouched so far.

# 3. Sanity-check the restored DB (counts should be plausible)
docker exec canis-postgres sh -c 'PGPASSWORD="$POSTGRESQL_PASSWORD" psql -U "$POSTGRESQL_USERNAME" -d voicechat_restore \
  -c "SELECT count(*) FROM users;" -c "SELECT count(*) FROM messages;"'

# 4. Swap: rename old DB aside, promote the restore
docker exec canis-postgres sh -c 'PGPASSWORD="$POSTGRESQL_PASSWORD" psql -U "$POSTGRESQL_USERNAME" -d postgres -c \
  "ALTER DATABASE voicechat RENAME TO voicechat_old; \
   ALTER DATABASE voicechat_restore RENAME TO voicechat;"'

# 5. Restart and verify health. Going back to an older release? Then not this
#    step: continue with the upgrade playbook, Rollback B
docker start canis-server
curl -sf https://<your-domain>/health
```

Drop `voicechat_old` only after a day of verified operation.

## Restore: RustFS objects

```bash
docker stop canis-rustfs
# Reads the whole archive before it deletes anything
docker run --rm \
  -v compose_rustfs_data:/data \
  -v /var/lib/kaiku/backups:/backup:ro \
  alpine sh -c 'a=/backup/kaiku-rustfs-<ts>.tar.gz; tar tzf $a >/dev/null \
    && find /data -mindepth 1 -delete && tar xzf $a -C /data'
docker start canis-rustfs
# Verify: open any older uploaded image in the app
```

## Restore drill (quarterly — ~20 minutes)

The backup you have never restored is a hope, not a backup.

1. Pick yesterday's `.sql.gz`; restore it into `voicechat_drill`
   (steps 2–3 above with the drill name — **skip the swap, step 4**).
2. Verify counts and spot-check one recent message:
   `SELECT content FROM messages ORDER BY created_at DESC LIMIT 1;`
3. Extract one file from the RustFS archive to /tmp and open it:
   `tar tzf kaiku-rustfs-<ts>.tar.gz | head` then extract one entry.
4. `DROP DATABASE voicechat_drill;` and delete the /tmp extraction.
5. Record the drill date below.

| Drill date | Backup used | Result | Operator |
|---|---|---|---|
| _none yet_ | | | |

## Follow-ups

- [ ] Off-host backup sync (rclone/restic target) — single-disk risk above
- [ ] Encrypt backups at rest (the spec promises "encrypted backups";
      today's archives are plaintext gzip on the VPS disk)
