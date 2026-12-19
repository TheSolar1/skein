# Skein protocol (v1 draft)

All integers are encoded with bincode varints. A **packet** is `{kind, ttl, id, src, dst, body}`; the header is in clear so relays can route. Maximum 16 hops.

## Identity and addresses
- A node has an Ed25519 key. Its X25519 key is derived from the same 32-byte seed.
- Address = `5c1e` + first 14 bytes of `blake3(ed25519_public_key)`. An address therefore proves nothing without its key, and a key cannot claim someone else's address.
- Written `5c1e:xxxx:…` (8 groups), or as 32 hex digits when it must be a host name (`5c1e….skein.localhost`).

## Counter
One counter per node gives the sequence numbers of announcements and name records, and the nonces of session packets. It starts from the clock (milliseconds) or from the reservation saved in `skein.counter`, whichever is higher, and reserves blocks of 65 536 on disk before using them. It never goes back, even when the clock does (a Raspberry Pi without a clock battery and without internet boots in 1970), so a nonce is never reused and a restarted node's announcements are never taken for old ones.

## Kinds
1. **Announce** `{vk, xpub, seq, hops, mtu, sig}`. `sig` covers `vk, xpub, seq` (not `hops` nor `mtu`). Flooded to neighbours; a receiver keeps it when `seq` is newer, or equal with fewer hops, then forwards it with `hops + 1`. `mtu` is the smallest packet size on the way from the announcing node (path MTU): a route that crosses a radio hop uses radio-sized packets end to end. An announcement heard with `hops = 0` comes from a direct neighbour; a new neighbour gets a table dump (its own announce, every route except those learned from it, all names), at most once per 20 s on a fast link and once per 5 minutes on a radio.
2. **Name** `{name, owner, seq, sig}`. Valid when `name` matches `[a-z0-9-]{1,63}`, does not look like an address in hex, and the signature verifies under `owner`. The first owner keeps the name; only the same owner can publish a higher `seq`. A name resolves to the address of its owner's key.
3. **Data**. `body` = sealed box (ephemeral X25519 → recipient key, ChaCha20-Poly1305, associated data = `src‖dst‖id`) containing `{from_vk, sig, msg}`. The recipient checks that `addr(from_vk) == src` and that `sig` covers `src‖dst‖id‖msg`, and drops a `(src, id)` already seen in the last 10 minutes. Messages: `Get`, `Chunk`, `Resend`, `NotFound`, `TooLarge`.
4. **Session** (paths with an MTU below 1000). `body` = `counter(8 bytes, big endian) ‖ ChaCha20-Poly1305` under a key derived from X25519(static, static) and both public keys; nonce = direction byte + counter; associated data = `src‖dst`. Authenticates the pair without a signature; a 64-wide sliding window rejects replays.
5. **Hello request**, empty body: "I just started, send me what you know". Answered with the same table dump a new neighbour gets. Sent once at start.

## Radio links
- Announcements every 10 minutes (`--radio-announce`), 30 s on fast links. Routes learned over a radio live 3 periods plus a minute, 150 s otherwise.
- A flooded packet is repeated on a radio after a random 0.3–3 s, and not at all if 3 copies of it were already heard there (counter-based suppression). A mere refresh (same path, newer `seq`) is repeated on a radio at most once per 0.8 period.
- Several radios to the same neighbour (several frequencies) are used together: each packet takes the least busy one, equally free ones take turns.
- A neighbour may introduce at most 64 new nodes at once on a radio (one more every 5 s), 1 024 on a fast link (16 per second).

## Meshtastic
Packets are carried as port 256 (`PRIVATE_APP`) payloads (max 233 bytes) sent with `hop_limit` 0: Skein does the routing. Floods are one broadcast; unicast uses the neighbour's radio node number as the next hop. The transport reads `Config.LoRaConfig` from the radio and books the time on air of every packet against the band's duty cycle (a token bucket refilled at 85 % of the allowed rate, holding 10 % of an hour's allowance). `skein radio --apply` writes `AdminMessage.set_config.lora` to the local radio, keeping every field it does not change.

## Bulk transfer
`Get{req, path}` is answered with `Chunk{req, idx, total, data}` messages sized from the path MTU, read from disk as they are sent. A repeated `Get` for the same request does not start a second transfer. The requester asks again with `Resend` (or `Get` before the first chunk) after three average gaps between chunks without anything new (1.5 s at least; at first one radio packet time per hop), backing off up to a minute, and gives up after 30 s without data on fast links (6 radio packet times over radio). The server resends only chunks it already sent. Limits: 512 MB per file, 256 KB over radio (`TooLarge`), 4 transfers per requester and 32 in all.

## Gateway
`NAME.skein.localhost` and `<address in hex>.skein.localhost` are separate origins; the panel lives on `localhost`. `/_/5c1e:…/` redirects to the address's own origin. On loopback, other Host headers are refused. Downloads are shared between requests and cached 10 minutes; a page still loading after 3 s shows a progress page that polls `/.skein/progress`.

## What an observer sees
Source and destination addresses and packet sizes. Not the content, the path requested, or the file names.

## Known limits
- Name squatting is possible (first come first served, no cost). Owners can be pinned by key outside the protocol.
- No forward secrecy for the recipient's static key if it leaks later (the sender side is ephemeral).
- `hops` and `mtu` are not signed: a relay can claim to be closer than it is, attract traffic and drop it (it still cannot read or alter it). Fixing that needs per-hop authentication (e.g. hash chains as in SEAD).
- A replayed data packet older than 10 minutes is answered again; the session window is not kept across restarts of the receiver.
