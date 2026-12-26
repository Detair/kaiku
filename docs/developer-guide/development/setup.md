# Development Setup Guide

This guide covers setting up the Kaiku development environment.

## Standardized Multi-Project Setup

For a reusable CachyOS setup pattern that you can apply across repositories,
see [CachyOS Multi-Project Development Environment Manual](cachyos-dev-environment-manual.md).

## Prerequisites

- Docker with Compose, or Podman with `podman-compose`
- Rust (the version in `Cargo.toml`, `rust-version`, or newer)
- Bun (install: `curl -fsSL https://bun.sh/install | bash`)
- OpenSSL (creates the key pair in `.env`)
- Optional: Node.js 18+ (Playwright), `sqlx-cli` (`make install-tools`)

## Quick Start

```bash
make setup    # .env with a fresh key pair, PostgreSQL and Valkey, migrations, client packages
make server   # http://localhost:8080
```

`make setup` starts:
- **PostgreSQL** on port 5433 (user: `voicechat`, password: `voicechat_dev`)
- **Valkey** on port 6379

It keeps an existing `.env`; `make setup-clean` creates a new one and **deletes the
development database**. The server applies migrations itself when it starts.

`.env.example` is the template for a deployment with `infra/compose/`, not for
development.

### Start the Client (Tauri Desktop)

In a new terminal:

```bash
cd client
bun install
bun run tauri dev
```

This starts both the Vite dev server and the Tauri desktop app.

### Start the Web Frontend Only

For web-only development (no Tauri):

```bash
cd client
bun run dev
```

The web frontend will be available at https://localhost:5173 (with a self-signed
certificate; `PUBLIC_URL` in `.env` must be this address).

### Create accounts

Create them in the web client (**Create account**). The first account needs the
server setup code: the server prints a line `First account: enter the server setup
code …` while it has no account. It becomes the admin and needs a passkey or a key
phone. For further accounts, choose **Open** in the set-up wizard; new servers
start with registration closed.

An account needs a passkey, a key phone or an authenticator app within 30 minutes,
otherwise the server deletes it again.
Without a passkey device: Chrome DevTools, **More tools**, **WebAuthn**, enable the
virtual authenticator.

## Troubleshooting

### Database Connection Errors

If you see "password authentication failed for user 'voicechat'":

1. Check that Docker containers are running:
   ```bash
   docker compose -f docker-compose.dev.yml ps
   ```

2. Verify the password in `.env` matches the Docker container:
   ```bash
   # Check container environment
   docker exec canis-dev-postgres env | grep POSTGRESQL_PASSWORD
   # Should show: POSTGRESQL_PASSWORD=voicechat_dev

   # Check .env file
   grep DATABASE_URL .env
   # Should include: voicechat_dev
   ```

3. If the password is wrong, update `.env`:
   ```
   DATABASE_URL=postgres://voicechat:voicechat_dev@localhost:5433/voicechat
   ```

### Port Already in Use

If you get "Address already in use" errors:

```bash
# Find and kill existing server process
pkill -f vc-server

# Or kill by port
lsof -ti:8080 | xargs kill
```

## Database Management

### Reset Database

```bash
# Stop all containers and remove volumes
docker compose -f docker-compose.dev.yml down -v

# Start fresh
docker compose -f docker-compose.dev.yml up -d

# Wait for PostgreSQL to be ready
sleep 3

# Run migrations (server does this automatically on startup)
cargo run -p vc-server
```

### Access Database

```bash
# In the container
make db-shell

# Or using psql from host
PGPASSWORD=voicechat_dev psql -h localhost -p 5433 -U voicechat -d voicechat
```

## API

With `ENABLE_API_DOCS=true` in `.env` the server shows all endpoints at
http://localhost:8080/api/docs. Automated API tests: `server/tests/integration/`.

## Development Workflow

1. Make backend changes in `server/src/`
2. Database schema changes require new migration: `sqlx migrate add <name>`
3. Run migrations: `sqlx migrate run`
4. Test with `cargo test`
5. Make frontend changes in `client/src/`
6. Both server and client support hot reload during development

## File Uploads (Optional)

To enable file uploads in development, start RustFS:

```bash
# Start with storage profile
docker compose -f docker-compose.dev.yml --profile storage up -d

# Initialize the bucket (uses minio/mc container since RustFS doesn't bundle mc)
docker run --rm --network container:canis-dev-rustfs --entrypoint sh minio/mc -c "\
  mc alias set local http://localhost:9000 rustfsdev rustfsdev_secret && \
  mc mb --ignore-existing local/voicechat"
```

See [File Uploads Development Guide](file-uploads.md) for details.

## Additional Resources

- [Project Specification](../project/specification.md)
- [Architecture Documentation](../architecture/overview.md)
- [Standards & Protocols](standards.md)
- [CI Pipeline](ci.md)
- [File Uploads Development Guide](file-uploads.md)
