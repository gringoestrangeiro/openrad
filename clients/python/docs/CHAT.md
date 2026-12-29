# Radmin VPN chat protocol (OpenRad Python reference)

Chat runs entirely on the **authenticated control session** with the
coordination server (the same encrypted TLV channel as login, networks and
peer offers). There is no peer-to-peer chat traffic. Sources: decompiled
`RvControlSvc.exe` (`rvpn::chat::*`) and `RvROLClient.dll` (packet classes),
confirmed against the live service (protocol version 75) with two synthetic
OpenRad identities.

All values below use the normal control TLV: `BE32 size, BE32 tag, value`;
the tag's high byte is the kind (`0x00` container, `0x01` u32 BE, `0x02` u64
BE, `0x03` UTF-16BE + `00 01`, `0x04` FILETIME u64 BE, `0x0B` bool as **4-byte
u32**, `0x0D` 16-byte ID, `0x0E` **UTF-8 + one NUL**).

## Operations

| Direction | Op (`0x0100031f` / `0x01000320`) | Container | Meaning |
| --- | --- | --- | --- |
| client → server | 48 | `0x1348` | ChatCommand |
| client → server | 49 | `0x1358` | ChatGetNodes (names of up to 50 RIDs) |
| server → client | 47 | `0x1349` | ChatCommandReply |
| server → client | 48 | `0x134C` | ChatEvents |
| server → client | 49 | `0x1359` | ChatNodes |

The DLL only sends chat when the server protocol version (`0x010001F1` in
LoginComplete) is ≥ 56; the live service reports 75.

### ChatCommand (client op 48)

```
0x1348 {
  0x02000340 u64  request id   (echoed in the reply; any nonzero value)
  0x0100034A u32  sequence     (echoed; OpenRad uses the request id)
  0x1352 {                     CChatCommand (0x4B0790)
    0x01000380 u32 type        (table below)
    0x020001E1 u64 peer RID            (if nonzero)
    0x02000381 u64 chat id             (if nonzero)
    0x0D000309 16B network id          (if nonzero)
    0x01000384 u32 client local id     (send: nonzero, client counter)
    0x02000383 u64 message id          (repeatable)
    0x0E000386     UTF-8 text + NUL
    0x01000385 u32 message status      (1 sent, 2 delivered, 3 read)
    0x01000397 u32 history direction   (0 before, 1 after, 2 around, 3 by id)
    0x0B00039E u32 history: include the anchor message
    0x010003C2 u32 report reason
  }
}
```

| Type | Name | Fields | Reply |
| --- | --- | --- | --- |
| 0 | open private chat | peer RID | chat id + "created" system message + nodes |
| 1 | close private chat | chat id | empty; closer gets a ChatLeft event |
| 2 | send message | chat id, local id, text | message id |
| 3 | edit own message | chat id, 1 message id, text | FILETIME; edit event |
| 4 | delete own messages | chat id, message ids | FILETIME; delete event (error 20 for others' messages) |
| 5/6 | add/remove member | chat id, RID | (not used by OpenRad) |
| 7/8 | block/unblock | RID | (not used by OpenRad) |
| 9 | history | anchor message id, direction, include flag, chat id | messages (`0x1346` list) |
| 10 | message status | chat id, message id, status | **no reply** (peer gets a status event) |
| 11 | typing | chat id | **no reply** (peer gets a typing event) |
| 13 | report message | message id, reason, text | (not used by OpenRad) |
| 14 | network chat | network id | the Windows service refuses this locally (error 1036) |

Type 12 is invalid. The service rejects anything above 14.

### ChatCommandReply (server op 47)

```
0x1349 { 0x02000340 request id, 0x0100034A sequence, 0x010001D2 error (0 = ok),
         0x1351 { 0x01000380 type, [0x02000381 chat id], [0x02000383 message id...],
                  [0x04000389 FILETIME], [0x1346 message...], [0x1317 node...] } }
```

Observed errors: **20** = not permitted (for example, deleting someone else's
message). **30** = flood limit: a second message within about 1–2 s is
refused, and a refused attempt also restarts the window. Spacing of 2 s was
always accepted. OpenRad paces sends and edits 2 s apart and retries error 30
up to 5 times.

### ChatEvents (server op 48)

`0x134C { 0x010003A6 u32 event counter, then any mix of: }`

| Container | Event | Fields |
| --- | --- | --- |
| `0x1347` | new/reopened private chat | chat id, ≤3 × `0x02000383` (latest id), optional `0x01000388`, `0x1317` peer node |
| `0x1346` | new/changed message | CMessage (below) |
| `0x134A` | message status | chat id, message id, `0x01000385` status (≤3) |
| `0x134B` | typing | chat id, `0x020001E1` RID |
| `0x1357` | chat left/closed | chat id |

The sender receives its own messages as events too. A peer's first message
in a new private chat arrives as `0x1346` **before** the `0x1347` chat in the
same record, so apply chat records first.

### CMessage `0x1346`

```
0x02000381 chat id
0x01000382 kind: 0 text, 1 private chat created, 137 member left, 138 member joined
0x02000383 message id   [optional 2nd: related message]
0x020001E1 author RID   [optional 2nd: subject, e.g. the invited peer]
0x01000387 flags: bit0 deleted (no text); bit1 is set on live new messages
0x0E000386 text (kind 0 and not deleted)
0x04000389 FILETIME of the last edit/deletion (absent on new messages)
```

Message and chat IDs are **snowflakes**: `(id >> 22)` is milliseconds since
`2022-01-01T00:00:00Z` (`1640995200000`). This is the only send time; events
carry no timestamp. Edits and deletions reuse the message ID.

### Where chat IDs come from

* **Network chat** (public and private networks): every network entry
  (`0x1315` in the op-38 snapshot, op-37 join/create replies, `0x1329`/`0x1323`
  in op-41 changes) carries `0x02000381` chat id and optionally the latest
  `0x02000383` message id. Members can send immediately; no join command is
  needed. Public-network snapshots may omit the latest message id. In that
  case, request history before a "now" snowflake:
  `((now_ms - epoch) << 22) | 0x3FFFFF`.
* **Private chat**: type 0 with the peer RID returns the chat id. Existing
  private chats appear in the op-38 snapshot as `0x1347` children of `0x1316`
  (next to `0x1315`/`0x1317`). Their nested `0x1317` node may contain an
  **empty** `0x030001C9` (value `00 01` only), so decode it leniently.

### History (type 9)

`chat id + anchor message id + 0x01000397 direction + 0x0B00039E include`.
The server picks the page size. Before/after exclude the anchor unless the
include flag is set. Deleted messages are skipped in before/after pages but
returned by direction 3 (exact IDs). History messages have no flags field
unless deleted.

### ChatGetNodes (op 49)

Request: `0x1358 { 0x02000340 request id, 0x0200030F u64 cursor (0), 1–50 × 0x020001E1 }`.
Reply: `0x1359 { 0x02000340, 0x0200030F, 0x1317 node... }`. Use it to name
authors in public chats who are not in your peer list.

### Receipts

The peer is shown "delivered" after a type-10 status 2 for the message, and
"read" after status 3. Status 3 is only relayed once status 2 has been sent.
OpenRad sends status 2 automatically for incoming private messages; `chat
read` sends status 3.

## Python API

Engine commands (in-memory `OpenRad.command`, localhost UDP `COMMAND`, CLI):

| op | fields | result |
| --- | --- | --- |
| `chat_list` | — | `chats[]` (`chat_id, type, name, network_id/peer, last_message_id`) |
| `chat_open` | `rid` | chat entry |
| `chat_send` | target, `text` | `chat_id, message_id, time_ms` (opens a private chat if needed) |
| `chat_history` | target, `count`, `before`/`after` | `messages[]` (with `author_name`) |
| `chat_read` | target, `message_id?`, `status?` (`read`/`delivered`) | ok |
| `chat_typing` / `chat_close` | target | ok |
| `chat_edit` | target, `message_id`, `text` | ok |
| `chat_delete` | target, `message_ids` | ok |

Target is one of `network` (joined name or hex network ID), `rid` (private
chat) or `chat_id`. Events: `HELLO {"subscribe":["chat"]}` on the UDP API
delivers opcode **67 (RX_CHAT)** with a JSON payload. `OpenRad.chat_events()`
is the asyncio equivalent. Each event has `event` (`message`, `status`,
`typing`, `private_chat`, `chat_left`), `chat_type`, `chat_name` and `own`.

```sh
python3 openrad.py chat list
python3 openrad.py chat send --network "My network" hello everyone
python3 openrad.py chat send --rid 123456789 hi
python3 openrad.py chat history --network "My network" --count 20
python3 openrad.py chat listen
```

Live validation: two `run` services on throwaway profiles exchanged network
and private messages, typing, edit, delete and delivered/read receipts. A
public network's history was read without posting.
