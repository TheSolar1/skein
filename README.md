# Skein

An encrypted overlay network for places where the usual internet is missing or not trusted, with two parts:

| Folder | What it is |
|---|---|
| [`site/`](site) | **Coverage map** of France: every mobile radio mast (ANFR open data, ~51,000 supports), how far its signal reaches **with terrain**, and the antenna you would need at any point you click. |
| [`infra/`](infra) | **The Skein software** (Rust): own addresses, own routing protocol, `.skein` names usable in a normal browser, end-to-end encryption, and large file transfers. |

## Status

Early skeleton. What works today is tested; what does not exist yet is listed honestly below.

**Works**
- Addresses derived from public keys (`5c1e:…`, 128-bit, like IPv6).
- Signed route announcements, distance-vector routing with sequence numbers, multi-hop relaying.
- Names: `name.skein`, first come first served, owned by a key, signed and gossiped (no central registry, no DNS server).
- Everything between nodes is end-to-end encrypted (X25519 + ChaCha20-Poly1305) and signed (Ed25519). Relays only see the routing header.
- Bulk transfer: chunked, with lost chunks re-requested. Tested: 700 KB through a relay over real UDP sockets.
- Browser access with no setup: open `http://NAME.skein.localhost:8080/` (browsers resolve `*.localhost` to your own machine).
- Runs as a normal user: no admin rights, no drivers, no special licence (UDP sockets only).

- **Meshtastic transport** (`--mesh radio-host:4403` or `--serial COM5`): Skein packets ride in Meshtastic `PRIVATE_APP` payloads through the radio's stream API. On radio links Skein switches to **compact session packets** (key derived from both nodes' static keys, no per-packet signature): about 70 bytes of overhead, so ~150 bytes of file data per 233-byte radio packet instead of ~13. The transport reads the radio's LoRa settings and **paces itself on the real time on air and the band's duty cycle** (10 % in Europe), reconnects by itself when the radio reboots or the cable is pulled, and sends heartbeats.
- **Several radios at once** (`--serial COM5 --serial COM6`, or an 868 MHz and a 433 MHz radio): each on its own frequency; traffic to a neighbour heard on several of them is spread over all of them, so their speeds add up. Tested: a transfer split ~50/50 over two radio channels.
- **Range against speed**: `skein radio --serial COM5` shows the radio's preset, frequency slot, power, time on air and sustained speed, and what every preset would give (link budget, range factor, speed). `--preset long-slow --slot 2 --power 22 --apply` writes new settings (only the fields asked for; every other setting is kept byte for byte).
- **Radio airtime is spent carefully**: announcements every 10 minutes on radio links (30 s on fast links), random delay before repeating a broadcast and silence when 3 neighbours already did (flood suppression), table dumps only to new neighbours and rate-limited, lost chunks re-asked at a pace measured from the link, and a file limit of 256 KB per radio transfer.
- **Security hardening**: the private key, the counter file and hidden files (`.git`, `.env`) are never served, nor files reached through links out of the shared folder; a damaged key file is never overwritten; the session counter is kept on disk so a nonce can never repeat, even on a Raspberry Pi that boots with a wrong clock; replayed data packets are dropped; routes, names, peers, transfers and packet handlers are bounded; the gateway refuses foreign Host headers (DNS rebinding) and puts every site on its own origin.
- Works with no internet: nodes on the same local network find each other by broadcast (UDP 7777, `--no-discover` to disable); radio links need no network at all. On Windows, an unreachable peer no longer stops the node from receiving.
- Tested with fake radios (TCP) and real UDP sockets: 22 Rust tests (`cargo test`). **Not yet tested on real radio hardware.**

**Not done yet**
- **BitChat (Bluetooth) transport** and Meshtastic over BLE. Needs real devices to develop against; not started.
- Everything radio has only met fake radios so far: the settings change (`skein radio --apply`) in particular must be tried on a real board first.
- Congestion control between nodes, a hop-count-only metric, no protection against a relay that lies about its distance (it can attract and drop traffic; it still cannot read it).
- The map does not yet show live Skein nodes, only the ones in `site/data/skein-nodes.json` and those you add.

## Coverage map (`site/`)

**Live: https://thesolar1.github.io/skein/** (served from the `gh-pages` branch; refresh it with `git subtree split --prefix site -b gh-pages && git push -f origin gh-pages`).

The map shows the nodes that transmit **our network** (Skein, green) and **the other mesh networks** (Meshtastic, blue; a France snapshot of the public Meshtastic map), plus mobile masts as an optional reference layer.

- Click a node, or press **Zones for nodes in view**: the area it reaches is painted in colours that say **which antenna you need** (stock dipole, 5 dBi omni, small/medium/long Yagi, dish), computed over real terrain, with the antenna size for the chosen band in the legend and the area (km²) of each colour.
- **Colour the zones by** *antenna needed* or by *signal quality* (excellent / good / fair / marginal, from the link margin with your receiving antenna), so you see how reliable the reception is, not just whether it exists.
- **Directional antennas** (Yagi, sector panel, dish) have a pointing direction and a beam pattern: the zone is lopsided and reaches farther where the antenna points. Omni and dipole antennas cover all directions.
- Click anywhere on the zones: the antenna needed at that exact spot (Yagi length or dish diameter).
- **Link two nodes**: click two nodes (or any two points). The map checks the direct link (distance, signal, margin in dB, free-space vs terrain loss, terrain profile, antenna gain missing) **and then the whole network**: it searches a route through other nodes acting as relays (Skein only, or Skein + Meshtastic routers, or all), lists the hops, or tells you how far the signal gets and where a relay is missing. Then it says **what would make the link work or go faster**: the fastest LoRa preset that stays reliable, the longer-range preset that closes it, the antenna height that clears the terrain, and the sustained speed with one or two radios. **Copy a link to this check** shares it (`?link=lat1,lon1,lat2,lon2`).
- **Go to a town or an address** (OpenStreetMap search) or **to my position**; settings and the open tab are remembered in the browser; long computations can be stopped (button or Escape); messages show on top of the map, also on a phone.
- **Place a node** with its antenna (type and length: dipole, omni, Yagi, panel, dish; the gain is computed per band) and one or several signals (868 MHz, 433 MHz, 2.4 GHz, each with its power); then to see what your own Skein node would cover; **Export my nodes** gives JSON to send as a pull request to `site/data/skein-nodes.json` (it is empty today: no Skein node exists yet).
- Bands: 868 MHz and 433 MHz LoRa, 2.4 GHz Wi-Fi/BLE, 5 GHz Wi-Fi (all licence-free). For LoRa, pick the **Meshtastic preset** (LongSlow … ShortFast): it sets the sensitivity and shows time on air, speed and range against LongFast. Power, sensitivity and antenna heights are adjustable; 868 MHz defaults to 22 dBm, what typical boards send in Meshtastic's 869.4–869.65 MHz band.
- Share a view: `?view=lat,lon,zoom&zones=1`.

Model: free-space loss + single knife-edge diffraction over the terrain profile (ITU-R P.526 approximation), earth radius k = 4/3, 300 m grid. An estimate for planning, not a survey. Meshtastic positions are what each owner chose to publish (many are blurred), and only position, role and hardware are kept. Data: Meshtastic map (`site/data/build_mesh.py`), ANFR masts (`build_emitters.py`, Licence Ouverte 2.0), elevation by Mapterhorn.

Tests: `node site/test/propagation.test.js`.

## The software (`infra/`)

```
cd infra
cargo test                                   # unit tests, 3-node relay over UDP, fake radios
cargo run --release -- run --site ./mysite --name hello --peer some.host:7777
cargo run --release -- run --serial COM5 --serial COM6        # two radios on two frequencies
cargo run --release -- radio --serial COM5                     # see the radio's settings and every preset
```

Then anyone connected to the same network opens `http://hello.skein.localhost:8080/`. The node panel is `http://localhost:8080/` (links, radios and their airtime budget, neighbours, transfers, names, routes). A page coming slowly over the radio shows its progress and appears when complete; downloads stay cached 10 minutes. `skein addr` prints your address. Your private key is `skein.key` (and `skein.counter` next to it): back it up, never share it.

Packet layout and trust model: [`infra/PROTOCOL.md`](infra/PROTOCOL.md).

## Radio rules (France)

No licence is needed for the licence-free ISM bands (433 MHz, 868 MHz, 2.4 GHz) within the legal power and duty-cycle limits. 868 MHz: 25 mW ERP and 1 % duty cycle on most sub-bands, but 500 mW ERP and 10 % in 869.40–869.65 MHz, the sub-band Meshtastic uses in Europe (EU_868). 433 MHz: 10 mW ERP, 10 %. Skein paces each radio to stay under its band's duty cycle (`--duty` sets another limit, e.g. for a radio moved to a 1 % sub-band). Check the current ARCEP/ANFR rules before building a radio link.

## Licence

MIT.
