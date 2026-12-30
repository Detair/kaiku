# Development Scripts

This directory contains utility scripts for development and maintenance.

## File Upload Setup

### `init-rustfs.sh`

Initializes RustFS (S3-compatible storage) for local development.

**Prerequisites**: `mc` ([MinIO Client](https://min.io/docs/minio/linux/reference/minio-mc.html)) installed locally, or use Docker method (recommended).

**Usage**:

```bash
# Method 1: Via Docker (recommended - no local installation needed)
docker run --rm --network container:canis-dev-rustfs --entrypoint sh minio/mc -c "\
  mc alias set local http://localhost:9000 rustfsdev rustfsdev_secret && \
  mc mb --ignore-existing local/voicechat && \
  mc anonymous set none local/voicechat"

# Method 2: Using the script (requires mc client on host)
./scripts/init-rustfs.sh
```

**What it does**:
1. Configures mc client to connect to local RustFS instance
2. Creates the `voicechat` bucket if it doesn't exist
3. Sets bucket policy to private (access via presigned URLs only)

**When to run**:
- First time setting up file uploads
- After running `docker compose down -v` (removes volumes)
- If file uploads return "Bucket not found" errors

See [File Uploads Development Guide](../docs/developer-guide/development/file-uploads.md) for complete setup instructions.

## Documentation Governance

### `check_docs_governance.py`

Validates documentation governance guardrails:

1. `docs/developer-guide/project/roadmap.md` metadata and plan links
2. `CHANGELOG.md` roadmap-alignment block consistency
3. `docs/developer-guide/plans/PLAN_LIFECYCLE.md` supersession integrity
4. `docs/developer-guide/project/RELEASE_NOTES_TEMPLATE.md` required headings

**Usage**:

```bash
python3 scripts/check_docs_governance.py
```

### `check_ci_guardrails.py`

Validates CI anti-regression rules derived from previous CI breakages:

1. Native deps come from `.github/actions/setup-native-deps` (incl. Windows libvpx), PR workflows never reference the updater signing key, and `release.yml` keeps a buildable matrix/Dockerfile, pushes the server image only after every build and the draft release (`push-image`), verifies updater signatures and serialises runs per tag
2. Setup integration tests keep DB-isolated strict assertions
3. Attachment anti-enumeration tests keep deterministic 403 behavior
4. Password and token hashing appears only in `server/src/auth/kdf.rs`

**Usage**:

```bash
python3 scripts/check_ci_guardrails.py
```

### `smoke_sign_in_load.sh`

Starts PostgreSQL, Valkey and a server image with a 256 MB memory limit, sends 60 sign-ins,
registrations, recoveries and "Secure my account" starts at once each, and checks that the server
keeps running, stays healthy and never uses 200 MB. The release workflow runs it on the new image.

**Usage** (Linux, host network, ports 55951, 56951 and 18951 on 127.0.0.1):

```bash
CONTAINER_CLI=podman scripts/smoke_sign_in_load.sh localhost/kaiku-server:test
```

### `generate_release_notes.py`

Generates standardized milestone release notes from `CHANGELOG.md` `[Unreleased]`.

**Usage**:

```bash
python3 scripts/generate_release_notes.py \
  --version v0.1.0 \
  --output /tmp/release-notes.md
```

`--max-chars N` trims entries so the notes fit in N characters (GitHub caps a
release body at 125,000). Each section keeps a share proportional to its size
and ends with a link to `--changelog-url` when trimmed. `release.yml` uses
`--max-chars 100000`.

## Real Playwright Runner

### `run-e2e-real.sh`

Runs a real end-to-end Playwright flow from a clean state in one command:

1. Reset containers and volumes
2. Start PostgreSQL/Valkey/RustFS
3. Run SQL migrations
4. Initialize RustFS bucket
5. Start backend server
6. Run Playwright spec
7. Cleanup stack (unless `--keep-stack`)

**Usage**:

```bash
./scripts/run-e2e-real.sh
./scripts/run-e2e-real.sh --spec e2e/onboarding.spec.ts
./scripts/run-e2e-real.sh --spec e2e/gates.spec.ts --spec e2e/status-presence.spec.ts
./scripts/run-e2e-real.sh --project firefox -- --headed
```

By default, the runner executes Playwright with `--workers=1` for deterministic real-stack behavior.
Override with `PLAYWRIGHT_WORKERS=<n>` if needed.

You can also run it via Make:

```bash
make e2e-real
```

For a full real smoke batch (gates + status-presence + chat-core):

```bash
make e2e-real-smoke
```
