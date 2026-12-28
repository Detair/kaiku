<!-- Parent: ../../AGENTS.md -->

# Chat Module

Text messaging with end-to-end encryption (E2EE) using vodozemac (Olm/Megolm), file uploads to S3-compatible storage.

## Purpose

- Channel-based text messaging (guild channels + DMs)
- Message CRUD (create, list, edit, delete)
- File attachments with S3 storage
- Direct message (DM) channel management
- E2EE metadata support (future: actual encryption in client)

## Key Files

- `mod.rs` — Router setup for channels, messages, DM endpoints
- `channels.rs` — Channel CRUD handlers (list, create, update, delete, member list)
- `messages.rs` — Message handlers (list, create, edit, delete)
- `dm.rs` — DM channel creation and management
- `uploads.rs` — File upload/download handlers with multipart form support
- `send.rs` — Shared send path: `authorize_send` (access, permissions, blocks, mentions, content filter) and `dispatch_new_message` (broadcast, crosspost, push wake via `push::spawn_wake_for_new_message`, bot events) used by both text messages and uploads
- `mentions.rs` — C21 @mention tokenizer (`extract_mentions`) and per-user push targets (`resolve_mention_targets`)
- `s3.rs` — S3Client wrapper for object storage (AWS S3, RustFS, etc.)

## For AI Agents

### Message Architecture

**Channel Types**:
- Guild text channels (type: `text`, linked to guild via `guild_id`)
- DM channels (type: `dm`, `guild_id` is NULL, linked via `dm_participants` table)
- Guild voice channels (type: `voice`, messages not supported yet)

**Message Model** (in `db::models`):
```rust
{
    id: Uuid,
    channel_id: Uuid,
    author_id: Uuid,
    content: String,
    created_at: DateTime,
    updated_at: Option<DateTime>,
    // E2EE fields (currently unused, client-side encryption planned)
    is_encrypted: bool,
    encryption_version: Option<String>,
}
```

**Soft Deletes**: Messages set `deleted_at` timestamp instead of hard delete. Content replaced with `[deleted]` in responses.

**Attachment clean-up** (migration `20261123000000`): a message that becomes soft-deleted loses its `file_attachments` rows in the same transaction (trigger `messages_soft_delete_attachments`), and every removed attachment row (also by FK cascade: channel, server, forum post) queues its original/thumbnail/medium keys in `storage_pending_deletes` (trigger `file_attachments_queue_objects`). The object-cleanup worker (`storage_cleanup::spawn`, its own task every 30 s, started in `main.rs`) deletes the objects; `spawn_drain(state, keys)` tries exactly the keys a delete just queued (message delete, admin account deletion). Claims use `FOR UPDATE SKIP LOCKED` plus a 5-min lease, each delete has a 10 s limit, a tick at most 200 keys and 20 s, split into two lanes of 100 (due retries, longest-due first; never-tried keys, newest first; each lane may use what the other leaves); `spawn` returns a `CleanupWorker` whose `shutdown()` stops it after the store call in progress; failures back off 1 min doubling to 6 h (`attempts`, `next_attempt_at`) and are logged at error level once per key — at its 8th failed attempt or after 6 h in the queue, whichever comes first (`escalates`) — never dropped; the admin guide (`docs/admin-guide/ops/observability-runbook.md`, "Files that cannot be deleted") says how to find them. The same worker removes attachment rows of messages deleted before the migration in batches of 200 (`storage_cleanup_backfill`). Gauges `kaiku_storage_pending_deletes`, `kaiku_storage_oldest_pending_delete_seconds`. Account deletion (`remove_files_of_user`, both ways) locks the user's messages first, like every other delete, removes their attachment rows and queues the profile picture and data exports before the user row goes. **Uploads** (`uploads.rs`) use the same outbox the other way round: `storage_cleanup::UploadKeys::announce` queues the keys of the original and both variants, due after `UPLOAD_GRACE` (30 min), **before** the first write to the object store; the transaction that inserts the attachment row takes the keys it references out again (`keep_in`), so its commit hands those objects to the row; an announced variant that was not stored stays queued and is removed. An upload that fails or whose request is cancelled at any point (client gone, server shutting down, process killed) leaves its keys queued and the worker deletes the objects; dropping the guard makes them due at once.

### Author Shape and Presence

`AuthorProfile` (`types.rs`) is `{ id, username, display_name, avatar_url, status }`. `status` is a wire-compat placeholder that is always `"offline"` (`AUTHOR_STATUS_PLACEHOLDER`); message, pin, thread and bot-gateway payloads never carry live presence. Live presence reaches clients only through the WebSocket presence store (`presence_update` events to the presence audience). Do not populate `status` from `users.status`.

### File Upload Flow

**Storage Options**:
1. S3-compatible (AWS S3, RustFS, DigitalOcean Spaces) if `AppState.s3.is_some()`
2. Fallback: Return error if S3 not configured (local filesystem not supported)

**Upload Endpoint**: `POST /api/messages/upload`
- Multipart form: `file` field with binary data
- Returns `{ "url": "https://bucket.s3.region.amazonaws.com/path", "file_id": "uuid" }`
- Stores metadata in `message_attachments` table

**Combined Upload**: `POST /api/messages/channel/:channel_id/upload`
- Create message + upload file in single request
- Multipart form: `file` + `content` (optional text)
- Order: parse multipart → size/MIME/magic-byte validation → `send::authorize_send`
  (same rules as text, plus `ATTACH_FILES`) → S3 configured (503) → upload
  variants + original under `attachments/{channel}/{message_id}/{file_id}.{ext}`
  → one transaction inserting message (pre-chosen UUIDv7) + attachment →
  `send::dispatch_new_message`
- Atomic: a storage failure leaves no message row; the keys of the original
  and both variants are queued in `storage_pending_deletes` before anything
  is stored and taken out by the transaction that inserts the rows, so a DB
  failure or a cancelled request leaves the objects to the clean-up worker
- New send paths must go through `send::authorize_send` and
  `send::dispatch_new_message`; do not duplicate the checks

**Attachment access** (`get_attachment`, `download`, `get_signed_url`): `authorize_attachment_read` resolves the attachment's channel (`db::find_attachment_channel`, message not deleted) and requires `permissions::require_channel_access`. Unknown, deleted and refused attachments all answer 403 `FORBIDDEN`.

**Download Endpoint**: `GET /api/messages/attachments/:id/download`
- Outside `require_auth`, layered with `optional_auth`: an `Authorization: Bearer` header works (a bad header → 401)
- Deprecated `?token=jwt` (one more release for old clients): `uploads::strip_download_token`, the outermost router layer, moves it out of the URI into a `QueryToken` extension before the trace/metrics layers record the URI; first use per process logs one warning
- Generates signed S3 URL (presigned, `S3_PRESIGN_EXPIRY`, default 300 s)
- Returns redirect to S3 URL or proxied file content

**Size Limits**: request bodies are limited to 1 MiB (`api::DEFAULT_BODY_LIMIT`); only the routes that accept files raise it — message uploads to `max_upload_size` (`MAX_UPLOAD_SIZE`), avatars to `max_avatar_size` (5 MiB), emojis to `max_emoji_size`.

**Security Considerations**:
- Validate file type (future: restrict to images, videos, documents)
- Scan for malware (future: integrate with ClamAV or similar)
- Check user has permission to upload to channel
- S3 bucket should be private (no public-read ACL)
- Use presigned URLs with short expiry (300 s by default)

### S3 Configuration

**Required Environment Variables**:
```bash
S3_ENDPOINT=https://s3.us-east-1.amazonaws.com
S3_REGION=us-east-1
S3_BUCKET=voicechat-uploads
S3_ACCESS_KEY=AKIA...
S3_SECRET_KEY=...
S3_PUBLIC_URL=https://files.example.com  # Optional: address clients can reach; without it links go through the server
```

**S3Client Methods**:
- `upload(key, data, content_type)` — Upload bytes to S3
- `get_presigned_url(key, expiry)` — Generate download URL
- `delete(key)` — Remove object (for message deletion)

**Path Convention**: `{channel_id}/{message_id}/{filename}` (deterministic, avoids collisions)

### E2EE Integration (Future)

**Current State**: Messages stored in plaintext. `is_encrypted` always `false`.

**Planned** (vodozemac):
- Client generates Olm identity keys
- Olm 1:1 for DMs, Megolm for group channels
- Server stores encrypted content (opaque bytes)
- Server never has decryption keys
- Client handles encryption/decryption

**Agent Guidance**: When implementing E2EE:
1. Update `Message` model to store `Vec<u8>` instead of `String` for `content`
2. Add key distribution endpoints (clients share public keys)
3. Server blindly forwards encrypted payloads
4. Verify E2EE changes with Faramir (ensure no key leakage)

### DM Channel Logic

**Creation**:
- `POST /api/dm` with `{ "recipient_id": "uuid" }`
- Checks if DM already exists between users (via `dm_participants` table)
- Creates new channel (type: `dm`) if not exists
- Adds both users to `dm_participants`

**Listing**: `GET /api/dm` returns all DM channels for current user (joins `dm_participants`)

**Leave DM**: `POST /api/dm/:id/leave` removes user from `dm_participants` (other user retains access)

**Read Receipts**: `POST /api/dm/:id/read` updates `last_read_message_id` in `dm_participants` (future feature)

### Mentions (C21)

**Syntax**: `@username` counts only when the `@` starts the text or follows whitespace or one of `( [ { < " ' ,`; the username is `[A-Za-z0-9_]{3,32}` (lowercased) and is not glued to a further letter/digit. Fenced and inline code spans are stripped first, so e-mail addresses and code never mention anyone. `@everyone`/`@here` follow the same boundary rule.

**Rules**:
- `extract_mentions` is the only tokenizer: `detect_mention_type` (message-level `mention_type`) and the `MENTION_EVERYONE` check in `authorize_send` both use it. Do not add `contains("@...")` checks.
- `MentionSet.usernames` is deduplicated and capped at `MAX_MENTIONED_USERNAMES` (20).
- `resolve_mention_targets` returns push targets for guild channels only: author dropped, every target must pass `permissions::require_channel_access`, block in either direction (one batched Postgres `friendships` query, the source of truth; the Redis block cache is not consulted) or a failed block lookup drops the target. `@everyone` loads at most 101 members; the result is capped at `MENTION_EVERYONE_PUSH_CAP` (100). `@here` never pushes.

### Message Editing

**Rules**:
- Only author can edit (enforce in handler)
- Sets `updated_at` timestamp
- Broadcasts `MessageEdit` event via WebSocket (see `ws::ServerEvent`)
- No edit history (future: store revisions in separate table)

**Permissions**: Check `author_id == current_user_id` before allowing edit/delete.

### Pagination

**List Messages**: `GET /api/messages/channel/:channel_id?before={message_id}&limit=50`
- Default limit: 50 messages
- `before` parameter for cursor-based pagination (returns messages older than cursor)
- Ordered by `created_at DESC` (newest first)

**Performance**: Index on `(channel_id, created_at)` in PostgreSQL for fast lookups.

### WebSocket Integration

**Real-time Events** (broadcasted via Redis pub/sub):
- `MessageNew` — New message created
- `MessageEdit` — Message edited
- `MessageDelete` — Message deleted

**Flow**:
1. Handler creates message in DB
2. Calls `ws::broadcast_to_channel()` with `ServerEvent::MessageNew`
3. WebSocket module publishes to Redis `channel:{channel_id}`
4. All connected clients subscribed to channel receive event

See `ws/mod.rs` for event definitions.

### Testing

**Required Tests**:
- [ ] Create message in channel user has access to
- [ ] Reject message if user not member of channel
- [ ] Edit message as author (success)
- [ ] Edit message as non-author (403 Forbidden)
- [ ] Delete message (soft delete, content replaced)
- [ ] Upload file, verify metadata saved
- [ ] Download file with valid token
- [ ] Pagination (before cursor, limit)

### Common Pitfalls

**DO NOT**:
- Return full message content in list responses without pagination (OOM on large channels)
- Allow editing/deleting messages by non-authors (security bug)
- Store files on local filesystem (breaks horizontal scaling)
- Use sequential IDs (use UUIDv7 for time-ordered IDs)

**DO**:
- Validate channel membership before message operations
- Broadcast WebSocket events after DB commit (not before)
- Use transactions for combined operations (message + attachment)
- Clean up S3 objects when messages are permanently deleted
