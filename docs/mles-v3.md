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

A server without v3 refuses the handshake, and this server refuses v2
(`mles-websocket`). The new subprotocol name is not registered with IANA.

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

- Stored frames are relayed in order and replayed to clients that join later.
- Ephemeral frames are best effort. The server drops one instead of waiting when
  a receiver is behind, so each must be useful without the previous ones.
- Join headers are not stored or replayed. In v2 each reconnect uses a slot.
- WebSocket pings are answered and are neither relayed nor stored.
- The newest connection wins. If the same uid joins a channel again, the server closes
  the older connection and serves the new one. In v2 the new one is refused, which locks
  out a phone that changed networks until its dead connection times out.

## 4. Files

A server may keep encrypted files, such as videos, for owners of a license sold through
[zkLicensing](https://zklicensing.com). Uploading needs a license, reading does not. Files
are cut into parts of at most 4 MiB. The server knows the size of a part and which license
uploaded it, but not its content, its kind or which parts belong together.

All paths are under `/mles/v3/files/`. A part id, a claim key and a claimant are 32 random
bytes in lower case hex. Errors are JSON: `{"error":"<code>"}`.

| Request | Answer |
|---------|--------|
| `GET /` | `licenseApps`, `licenseNetwork`, `challenge`, `maxPart`, `quota` (bytes per license), `days` until files are deleted. Any other answer means that the server keeps no files. |
| `POST /session` with `licenseApp`, `publicKey`, `challenge`, `signature` | `token`, `seconds`. `402 license` without a valid license, `503 license-check` if it cannot be checked now. |
| `PUT /<id>` with `Authorization: Bearer <token>` and optionally `Mles-Claim-Hash` | `201`. `401 session`, `409 exists`, `507 quota` (of this license), `507 full` (the server). |
| `GET /<id>` | The part. `404 not-found`, `409 claimed`. |
| `DELETE /<id>` with `Mles-Claim-Key` and `Mles-Claimant` | `204` for the first claimant, also when repeated. `409 claimed` for any other. |

**Session.** The signature is the `ActivationMessage` of the zklicensing SDK, made with the
owner key of the license. Its nonce is the first 31 bytes of
`SHA-256("Mles v3 files" || 0 || host || 0 || challenge)` as a little-endian number, where
`host` is in lower case and without a port. A server therefore cannot use the answer at
another server. The server derives the license hash from the public key and asks zkLicensing
whether that license is valid. A challenge lives 5 minutes, a session one hour.

**Claiming.** `Mles-Claim-Hash` is the SHA-256 of the claim key, in hex. A claimed part is
deleted, but the server remembers the claimant for twice `days`. Two devices that both try
to claim a part therefore agree on who got it, which is how a phone hands its keys over.

## 5. Proposed additions (not implemented)

These also change the wire format or its meaning, so they should be decided
before v3 is declared stable.

1. **End-of-history marker.** One server frame after replay, so clients need not
   guess with timers when they have caught up.
2. **Resume position.** Stored frames get a sequence number and a client asks for
   those after the last one it has. Today every reconnect replays everything.
3. **Size limits.** A maximum frame size, and a history limit in bytes as well as
   in frames.
