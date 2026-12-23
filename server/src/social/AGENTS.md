<!-- Parent: ../../AGENTS.md -->

# Social Module

Friend management system (friend requests, blocking, presence).

## Purpose

- Send and receive friend requests
- Accept or reject incoming requests
- List friends, pending requests, blocked users
- Block and unblock users
- User presence/status (online, away, busy, offline)
- Future: Profiles, avatars, custom status

## Key Files

- `mod.rs` — Router setup for friend management endpoints
- `friends.rs` — Friend request handlers (send, accept, reject, block, list)
- `types.rs` — Request/response DTOs (FriendRequest, FriendResponse, etc.)

## For AI Agents

### Friendship Model

**Database Schema**:
```sql
CREATE TABLE friendships (
    id UUID PRIMARY KEY,
    requester_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    addressee_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    status friendship_status NOT NULL,  -- 'pending', 'accepted', 'blocked'
    created_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    updated_at TIMESTAMPTZ NOT NULL DEFAULT NOW(),
    UNIQUE (requester_id, addressee_id)
);
```

**Status Values**:
- `pending` — Friend request sent, awaiting response (unidirectional)
- `accepted` — Both users are friends (one row, in the direction of the request)
- `blocked` — The requester has blocked the addressee (unidirectional)

**Rows per pair**:
- A request or a friendship is **one** row. Queries look at both directions.
- A block is the blocker's own row (`requester_id` = blocker). If both block each other there are **two** `blocked` rows, one per side.
- `queries::find_friendship_between(a, b)` returns a block of either side first, then the row of `a`.
- `queries::lock_friendship_pair` (advisory lock 69) serializes blocks and friend requests of a pair, so no request is stored next to a block.
- Accept, reject, remove and unblock state the status they expect in the `WHERE` clause; if the row has become something else meanwhile, the answer is 404 `FRIENDSHIP_NOT_FOUND`.

### Friend Request Flow

**Send Request**:
```
POST /api/friends/request
{ "recipient_id": "uuid" }
```
**Validation**:
- Cannot send to yourself
- Cannot send if already friends or request pending
- Cannot send if you've blocked them or they've blocked you
- Creates one `pending` row (requester = sender)

**List Pending Requests** (incoming):
```
GET /api/friends/pending
```
Returns requests where `addressee_id = current_user AND status = 'pending'`

**Accept Request**:
```
POST /api/friends/:id/accept
```
**Actions**:
1. Verify the request exists and is addressed to the current user (`:id` is the friendship ID)
2. Update the row from `pending` to `accepted`
3. Broadcast WebSocket event to both users (future: `FriendAdded`)

**Reject Request**:
```
POST /api/friends/:id/reject
```
**Action**: Delete the row while it is `pending`

### Friend Listing

**List Friends**:
```
GET /api/friends
```
**Query**: `accepted` rows where the current user is requester or addressee

**Response** (enriched with user data):
```json
[
    {
        "user_id": "uuid",
        "username": "alice",
        "display_name": "Alice Wonderland",
        "status": "online",
        "avatar_url": "https://..."
    }
]
```

**Performance**: Join with `users` table to fetch friend details in single query.

### Blocking

**Block User**:
```
POST /api/friends/:id/block
```
**Actions**:
1. In one transaction, under the pair lock: the own row becomes `blocked` (insert or update)
2. The row of the other direction is deleted unless it is a block of the target
3. Target user cannot send friend requests to blocker
4. Blocker cannot see target's messages (future: filter in chat handlers)

**List Blocked Users**:
```
GET /api/friends/blocked
```
**Query**: `blocked` rows with `requester_id = current_user`

**Unblock**:
```
DELETE /api/friends/:id/block
```
Deletes only the own block (404 if there is none). A block of the other side stays in force, also on open sockets: they lift a block only after checking both directions in the database.

### Remove Friend

**Unfriend**:
```
DELETE /api/friends/:id
```
**Actions**:
1. Delete the row while it is `accepted` (`:id` is the friendship ID)
2. Broadcast `FriendRemoved` event (future)

### Presence System

**User Status** (in `users` table):
```rust
pub enum UserStatus {
    Online,
    Away,
    Busy,
    Offline,
}
```

**Status Updates**:
- Set to `online` on WebSocket connect (in `ws::handle_socket`)
- Set to `offline` on WebSocket disconnect
- Client can manually set `away` or `busy` via API (future: `POST /api/users/@me/status`)

**Presence Broadcasting** (future):
- When user status changes, broadcast to all friends via WebSocket
- Redis pub/sub pattern: `presence:{user_id}` channel
- Friends subscribe to presence updates on connect

### Privacy Considerations

**Friend Request Spam Prevention**:
- Rate limit: 20 req/60s (uses `RateLimitCategory::Social`)
- Consider: Max pending requests per user (e.g., 50 pending outgoing)
- Block users who send spam requests (manual moderation)

**Block Behavior**:
- Blocker cannot see blocked user's messages (filter in message list queries)
- Blocked user cannot join voice channels with blocker (future)
- Blocked user cannot see blocker's presence (always appears offline)

**Mutual Blocks**:
- If both users block each other, each has their own `blocked` row
- Each side lifts only their own; everything between them stays blocked until both rows are gone

### WebSocket Integration (Future)

**Events to Broadcast**:
```rust
// Server → Client events
FriendRequestReceived {
    from_user_id: Uuid,
    from_username: String,
}

FriendRequestAccepted {
    user_id: Uuid,
    username: String,
}

FriendRemoved {
    user_id: Uuid,
}

PresenceUpdate {
    user_id: Uuid,
    status: UserStatus,
    custom_status: Option<String>,
}
```

**Implementation**:
1. After friend action (accept, remove), call `ws::broadcast_to_user()`
2. Redis pub/sub on `user:{user_id}` channel (personal notifications)
3. Clients listen for friend events on WebSocket

### Testing

**Required Tests**:
- [ ] Send friend request (success)
- [ ] Send duplicate request (expect error)
- [ ] Send request to self (expect error)
- [ ] Accept friend request (verify the row is `accepted`)
- [ ] Reject friend request (verify row deleted)
- [ ] Block user (verify friendship deleted, block row created)
- [ ] Blocked user cannot send request (expect error)
- [ ] Unfriend (verify row deleted)
- [ ] List friends (verify only accepted status returned)
- [ ] List pending (verify only incoming requests returned)

### Common Pitfalls

**DO NOT**:
- Look at one direction only (a friendship or a block can be stored in either)
- Allow blocked users to interact (check block status in all social features)
- Forget to broadcast WebSocket events (users won't see real-time updates)
- Return sensitive user data (email, password_hash) in friend lists

**DO**:
- Check for existing relationships before creating new ones
- Filter blocked users in all social queries (messages, voice, profiles)
- Use transactions for multi-row operations (block = own row + row of the other side)
- Rate limit friend requests to prevent spam

### Future Enhancements

**User Profiles**:
```sql
ALTER TABLE users ADD COLUMN bio TEXT;
ALTER TABLE users ADD COLUMN avatar_url TEXT;
ALTER TABLE users ADD COLUMN banner_url TEXT;
ALTER TABLE users ADD COLUMN custom_status TEXT;
```

**Endpoints**:
- `GET /api/users/:id/profile` — Public profile (username, display name, avatar, bio)
- `PATCH /api/users/@me/profile` — Update own profile

**Friend Suggestions**:
- Mutual friends algorithm (friends of friends)
- Based on shared guilds
- Based on recent DM interactions

**Friend Notes**:
```sql
CREATE TABLE friend_notes (
    user_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    friend_id UUID NOT NULL REFERENCES users(id) ON DELETE CASCADE,
    note TEXT NOT NULL,
    PRIMARY KEY (user_id, friend_id)
);
```
Private notes visible only to note creator (like Discord's friend notes).

**Friend Categories/Groups** (future):
- "Gaming Friends", "Work", "Family" custom labels
- Client-side organization (stored in user preferences)
