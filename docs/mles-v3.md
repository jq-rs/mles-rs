# Mles protocol v3 (draft)

Status: draft, implemented by the server.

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

The first frame is the same JSON text header as in v2, with one optional addition:

    {"uid":"<user identification>","channel":"<selected channel>","auth":"<optional>",
     "after":"<optional position>"}

With `after` the connection is numbered (section 4): the client gets only what it has not
seen. Without it, the server sends its whole history first and frames as in section 2.

## 2. Frames

After the header, a client sends binary frames only. The first byte is the type:

| Byte   | Type      | Relayed | Stored in history |
|--------|-----------|---------|-------------------|
| `0x00` | Stored    | yes     | yes               |
| `0x01` | Ephemeral | yes     | no                |
| other  | Reserved  | server closes the connection | |

An empty frame, a text frame or a message of more than 1 MiB (1 048 576 bytes) also closes
the connection. The server relays frames unchanged, including the type byte, except for the
number on numbered connections.

## 3. Delivery

- Stored frames are relayed in order and replayed to clients that join later.
- Ephemeral frames are best effort. The server drops one instead of waiting when
  a receiver is behind, so each must be useful without the previous ones.
- Join headers are not stored or replayed. In v2 each reconnect uses a slot.
- The history has a limit in frames (`--limit`) but not in bytes. It is lost when the server
  restarts, or after 30 days without a frame.
- A client that is more than 256 frames behind is disconnected, so that others need not wait.
- WebSocket pings are answered and are neither relayed nor stored.
- The newest connection wins. If the same uid joins a channel again, the server closes
  the older connection and serves the new one. In v2 the new one is refused, which locks
  out a phone that changed networks until its dead connection times out.

## 4. Numbered connections

The server numbers the stored frames of a channel 1, 2, 3 and so on, and gives each history
a random id. A client that sends `after` in its header gets these frames from the server.
Numbers are 8 bytes, big-endian.

| Frame | Meaning |
|-------|---------|
| `0x00 number[8] content` | Stored frame, also from the history |
| `0x01 content` | Ephemeral frame, as in section 2 |
| `0x02 history[8] oldest[8]` | Comes first. `oldest` is the lowest number the server keeps, or the next one if it keeps none |
| `0x03 newest[8]` | The client has got all of the history |
| `0x04 number[8]` | Receipt: the server has stored the next frame of this client under this number |

`after` is `<history>:<number>`, with the history id as 16 hex digits and the number of the
last frame the client has, or empty if it has nothing. The server sends the stored frames
after that number. If the history is another one, or the position makes no sense, it sends
all it has. If `oldest` is more than one above the client's number, some are gone.

- Between `0x02` and `0x03` come only stored frames.
- Numbers never skip one, counting receipts. A client can therefore keep the last number it
  got as its position. It should save it together with the frame.
- Receipts come in the order in which the client sent its stored frames on this connection.
  What has no receipt when a connection ends may be lost, so the client sends it again. If
  the server had it after all, it is among the frames that the client gets first.
- What clients send does not change: section 2 applies to them.

## 5. Files

A server may keep encrypted files, such as videos, for owners of a license sold through
[zkLicensing](https://zklicensing.com). Uploading needs a license, reading does not. Files
are cut into parts of at most 4 MiB. The server knows the size of a part and which license
uploaded it, but not its content, its kind or which parts belong together.

All paths are under `/mles/v3/files/`. A part id, a claim key and a claimant are 32 random
bytes in lower case hex. Errors are JSON: `{"error":"<code>"}`.

| Request | Answer |
|---------|--------|
| `GET /` | `licenseApps`, `licenseNetwork`, `challenge`, `maxPart`, `quota` (bytes per license), `days` until files are deleted. Any other answer means that the server keeps no files. |
| `POST /session` with `licenseApp`, `publicKey`, `challenge`, `signature` and optionally `deviceKey`, `deviceSignature` | `token`, `seconds`, and `licenseExpires` (ISO 8601) if the license ends. `402 license` without a valid license, `403 device` if this device is not one of its devices, `503 license-check` if it cannot be checked now. |
| `PUT /<id>` with `Authorization: Bearer <token>` and optionally `Mles-Claim-Hash` | `201`. `401 session`, `409 exists`, `507 quota` (of this license), `507 full` (the server). |
| `GET /<id>` | The part. `404 not-found`, `409 claimed`. |
| `DELETE /<id>` with `Mles-Claim-Key` and `Mles-Claimant` | `204` for the first claimant, also when repeated. `409 claimed` for any other. |

**Session.** The signature is the `ActivationMessage` of the zklicensing SDK, made with the
owner key of the license. Its nonce is the first 31 bytes of
`SHA-256("Mles v3 files" || 0 || host || 0 || challenge)` as a little-endian number, where
`host` is in lower case and without a port. A server therefore cannot use the answer at
another server. The server derives the license hash from the public key and asks zkLicensing
whether that license is valid. A challenge lives 5 minutes, a session one hour.

**Devices.** If the vendor's app has a device limit (`deviceCap` above 0 at registration), a
license has that many device slots on the chain. A device has a random key of its own, and
the slot holds the hash of its public key, made like the license hash. The device signs the
same message as the owner, with its own key and hash, and sends `deviceKey` and
`deviceSignature`. A session needs both the license and one of its slots. The answer to
`POST /session`, also `403 device`, then has `devices`: `licenseApp` (the address where the
license is now), `cap`, `expirySlot`, `currentSlot` and `slots` as zkLicensing gives them,
also with a `name` to show for each device if it has one.
That is what a client needs to sign a change of a slot. The change itself goes to
zkLicensing, not to this server. A freed device keeps its session until that ends.

The server reads the slots at `<license-verify>/license/<licenseApp>/<license hash>`.

**Claiming.** `Mles-Claim-Hash` is the SHA-256 of the claim key, in hex. A claimed part is
deleted, but the server remembers the claimant for twice `days`. Two devices that both try
to claim a part therefore agree on who got it, which is how a phone hands its keys over.
