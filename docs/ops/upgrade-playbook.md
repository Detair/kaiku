# Upgrade Playbook

> Phase 8 "self-hosted upgrade safety" (Goal 5 item 3). How to upgrade a
> Kaiku deployment safely, and how to get back when an upgrade goes wrong.
> Companion script: `infra/scripts/upgrade-preflight.sh`.
> Backup/restore details: `docs/ops/backup-restore-runbook.md`.

## Compatibility matrix

Server and clients ship in **lockstep** — the WebSocket protocol and REST
surface are not versioned, so always upgrade server, web client and apps to
the same release.

| Server | Web client | Desktop client | Android | Status |
|---|---|---|---|---|
| release N | release N | release N | release N | ✅ the only supported combination |
| release N | release N | release N−1 | — | ⚠️ usually works for text chat; voice/WS event changes may break — not tested, don't rely on it |

The desktop app updates itself only between final releases. A release
candidate is updated by hand: install the newer version from the releases
page (the same applies to the Android APK).

This table must gain real rows when the protocol gets versioned
(prerequisite for non-lockstep upgrades and the desktop auto-updater
serving older servers).

## Safe upgrade windows

- Prefer low-activity hours (check Grafana for the daily usage trough, and
  pick a time after the nightly backup cron has produced a fresh dump).
- Never upgrade with active voice calls if avoidable: container restart
  drops all calls (clients auto-rejoin, but it's user-visible).
- Never upgrade with a failed or stale backup — the preflight enforces it.

## Upgrade procedure

All commands run on the host that runs the compose stack, from the checkout
(shown as `/opt/kaiku`, the path `infra/scripts/setup-beta.sh` uses; adjust it
and set `COMPOSE_DIR`/`MIGRATIONS_DIR`/`BACKUP_DIR` for the scripts if yours
differs). Deploys are operator-run, never automated.

```bash
# 0. Note what you go back to if the upgrade fails
cd /opt/kaiku
git rev-parse HEAD                                         # the checkout
docker inspect canis-server --format '{{.Config.Image}}'   # the version

# 1. Switch the checkout to the new release (compose file, migrations, scripts)
git fetch --tags && git checkout v<new-version>
#    and set KAIKU_VERSION=<new-version> in infra/compose/.env (no leading "v").
#    Nothing changes for your users yet.

# 2. Preflight: fix every ✗ and read every warning before continuing. With your
#    own Valkey, or a restricted Valkey user, also test by hand that the server
#    may load its scripts, or it will not start ("The server no longer starts
#    without its rate limiter" in docs/admin-guide/self-hosting.md). The compose stack does not
#    publish the server's port, so point the health check at your domain:
HEALTH_URL=https://<your-domain>/health infra/scripts/upgrade-preflight.sh

# 3. Fetch the new images while the old server is still running
cd infra/compose
docker compose pull server web

# 4. Stop the server and take a backup. After new migrations this backup is the
#    only way back (Rollback B), so nothing may be written after it.
#    The new release starts only when the backup worked. If it did not:
#    `docker start canis-server` brings the old server back.
docker stop canis-server
../scripts/backup.sh && docker compose up -d   # add --profile monitoring if you run it

# 5. Caddy reads its settings from a file of the checkout, but only at the start
docker compose restart caddy

# 6. Verify
curl -sf https://<your-domain>/health
docker logs canis-server --since 5m | grep -iE 'error|migrat' | head
# In the app: log in, open a channel, send a message, join voice briefly.
```

Migrations ship in the server image and apply automatically on server start.
Watch the logs in step 6 — a migration failure leaves the server
crash-looping and is your signal to roll back.

`infra/scripts/deploy.sh` is not a general deploy tool: it connects to one fixed
host. Use the steps above.

> Without `HEALTH_URL` the preflight's second check requests
> `http://localhost:8080/health`, which the compose file does not publish on
> the host: it would report ✗ and the script would end with `PREFLIGHT FAILED`
> and exit code 1 even though the server is healthy.

## Rollback

**Decide fast.** Two situations:

### A. New version misbehaves, no new migrations ran

Go back to what you noted in step 0 and restart:

```bash
cd /opt/kaiku && git checkout <previous-commit>
cd infra/compose
# set KAIKU_VERSION=<previous-version> in .env
docker compose up -d --no-deps server web
docker compose restart caddy
curl -sf https://<your-domain>/health
```

`--no-deps` keeps the older compose file from replacing PostgreSQL and the other
services as well. Releases up to 1.0.0-rc.5 call their server image `latest`:
going back to one of them, do not pull, the image is still on the host.

### B. New migrations ran (schema changed)

There is no way back within the database. The project has no down-migrations,
and a server **refuses to start** on a database that contains migrations it does
not know (`migration … was previously applied but is missing in the resolved
migrations`). Going back to the previous image alone therefore never works.

1. Stop the server: `docker stop canis-server`.
2. Restore the database from the backup of step 4: **steps 2 to 4** of
   **Restore: PostgreSQL** in
   [backup-restore-runbook.md](backup-restore-runbook.md). Do **not** run its
   step 5: `docker start` would start the new version again, which applies its
   migrations to the restored database.
3. Start the previous version as in (A).

Messages sent since that backup are lost, which is why it is taken with the
server stopped. If the new version works apart from a bug you can live with,
waiting for a fixed release loses nothing.

## After any rollback

- Note what broke in the release's GitHub issue/PR before memories fade.
- Keep the failed image digest for debugging; don't retry the upgrade
  until the cause is understood.

## PostgreSQL major versions

PostgreSQL opens only a data directory of its own major version. The compose
file fixes the image (PostgreSQL 18), and `docker compose up -d` replaces a
container as soon as the file names another image. If your data is older, the
preflight fails at check 7 and prints two lines like

```
docker tag sha256:… kaiku-postgres:17
and POSTGRES_IMAGE=kaiku-postgres:17 in /opt/kaiku/infra/compose/.env
```

Do both. The PostgreSQL you have then stays, and the Kaiku upgrade can go ahead.
It gets no security fixes any more, so move the data soon.

To move the data to the new major version:

```bash
cd /opt/kaiku/infra/compose
docker stop canis-server
/opt/kaiku/infra/scripts/backup.sh                       # note the .sql.gz it prints; stop here if it fails
docker compose stop postgres && docker compose rm -f postgres
docker volume ls | grep postgres                         # usually compose_postgres_data
# Keep the old data: copy the volume, then empty the original
# (the original goes only when the copy worked)
docker volume create kaiku_postgres_old
docker run --rm -v compose_postgres_data:/from:ro -v kaiku_postgres_old:/to alpine \
    sh -c '[ -z "$(ls -A /to)" ] && cp -a /from/. /to/' && docker volume rm compose_postgres_data
# Remove POSTGRES_IMAGE from .env, then start the new, empty PostgreSQL
docker compose up -d postgres
```

Then load the dump with steps 2 to 5 of **Restore: PostgreSQL** in
[backup-restore-runbook.md](backup-restore-runbook.md). Delete the volume
`kaiku_postgres_old` only after some days without trouble.
