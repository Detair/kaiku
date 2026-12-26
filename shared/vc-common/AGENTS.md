# vc-common

**Parent:** [../AGENTS.md](../AGENTS.md)

The only item the server and the desktop client import from this crate is `protocol::PcType` (`publisher` | `subscriber`, the peer connection an ICE candidate belongs to).

Everything else (`ClientEvent` and `ServerEvent` in `src/protocol/`, the domain types in `src/types/`, the error types) is unused. It is **not** the live wire format: do not add or change events or types here expecting an effect. The live WebSocket protocol is listed under "WebSocket protocol" in the root [AGENTS.md](../../AGENTS.md).

`PcType` is part of the wire format, so a change to it affects the web and Android clients too.
