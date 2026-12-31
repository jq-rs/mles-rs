# Mles protocol v3 (draft)

Status: draft. The server implements sections 1 to 4. Section 5 is proposed.

v3 lets a client mark a frame as *ephemeral*: the server relays it but never
keeps it in history. This is for data that is stale within a second, such as
live typing. In v2 every frame is stored, so a long live-typed message can push
real messages out of a 200-frame history.

## 1. Connection

v3 uses its own WebSocket subprotocol, so a client can never talk v3 to a
server that would silently store everything:

    Sec-WebSocket-Protocol: mles-websocket-v3

A server without v3 refuses the handshake. `mles-websocket` still means v2 and
v2 clients need no change. The new subprotocol name is not registered with IANA.

The first frame is the same JSON text header as in v2:

    {"uid":"<user identification>","channel":"<selected channel>","auth":"<optional>"}

## 2. Frames

After the header, a client sends binary frames only. The first byte is the type:

| Byte   | Type      | Relayed | Stored in history |
|--------|-----------|---------|-------------------|
| `0x00` | Stored    | yes     | yes               |
| `0x01` | Ephemeral | yes     | no                |
| other  | Reserved  | server closes the connection | |

An empty frame or a text frame also closes the connection. The server relays
frames unchanged, including the type byte.

## 3. Delivery

- Stored frames are delivered as in v2.
- Ephemeral frames are best effort. The server drops one instead of waiting when
  a receiver is behind, so each must be useful without the previous ones.
- Join headers are not stored or replayed. In v2 each reconnect uses a slot.
- WebSocket pings are answered and are neither relayed nor stored.

- The newest connection wins. If the same uid joins a channel again, the server closes
  the older connection and serves the new one. In v2 the new one is refused, which locks
  out a phone that changed networks until its dead connection times out.

## 4. Coexistence with v2

A v2 channel and a v3 channel with the same name are different channels. The
server never bridges them.

## 5. Proposed additions (not implemented)

These also change the wire format or its meaning, so they should be decided
before v3 is declared stable.

1. **End-of-history marker.** One server frame after replay, so clients need not
   guess with timers when they have caught up.
2. **Resume position.** Stored frames get a sequence number and a client asks for
   those after the last one it has. Today every reconnect replays everything.
3. **Size limits.** A maximum frame size, and a history limit in bytes as well as
   in frames.
