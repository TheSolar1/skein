//! A Skein node: signed announcements -> routes, name gossip, encrypted request/response with chunked bulk transfer.
//!
//! Radio airtime is scarce and shared, so radio links get special care: announcements go out every 10 minutes there instead
//! of every 30 seconds, a relay waits a random moment before repeating a broadcast and stays quiet when enough neighbours
//! already did (counter-based flood suppression), and a neighbour heard over several radios (several frequencies) gets
//! its traffic spread over all of them, so their speeds add up.
use crate::crypto::{open, seal, session_key, session_open, session_seal, SessionCounter};
use crate::identity::{addr_of, fmt_addr, hex_addr, verify, Addr, Identity};
use crate::naming::{valid_name, NameRecord, Names};
use crate::packet::*;
use crate::routing::{Change, Link, Route, Routes, ROUTE_TTL};
use crate::transport::Transport;
use rand_core::{OsRng, RngCore};
use std::{
    collections::HashMap,
    fmt, io,
    path::{Component, Path, PathBuf},
    sync::{atomic::{AtomicUsize, Ordering}, Arc, Mutex},
    time::{Duration, Instant},
};
use tokio::{io::{AsyncReadExt, AsyncSeekExt}, sync::Semaphore};

/// Largest file served over fast links, and over radio links (a big file would hold a shared radio channel for hours).
const MAX_FILE: u64 = 512 << 20;
pub const MAX_FILE_RADIO: u64 = 256 << 10;
/// Bytes of a chunk message that are not file data: packet header, sealed box, signature, key, framing.
const OVERHEAD: usize = 220;
/// Radio links (below this MTU) use compact session packets: header 34 + counter 8 + tag 16 + message framing.
const RADIO_MTU: usize = 1000;
const OVERHEAD_SESSION: usize = 80;
/// How often a node announces itself on fast links, and by default on radio links (an announcement costs about 2 s of
/// airtime on LongFast, and Europe allows 6 minutes of transmission per hour).
const ANNOUNCE_FAST: Duration = Duration::from_secs(30);
pub const ANNOUNCE_RADIO: Duration = Duration::from_secs(600);
/// Bounds that keep a hostile or broken neighbour from exhausting memory or airtime.
const MAX_ROUTES: usize = 4096;
const MAX_TRANSFERS_PER_PEER: usize = 4;
const MAX_TRANSFERS: usize = 32;
const MAX_HANDLERS: usize = 512;
const MAX_CHUNKS: u32 = 1 << 20;
const REPLAY_WINDOW: Duration = Duration::from_secs(600);
const MAX_REPLAY: usize = 16384;
/// A radio rebroadcast is dropped when this many copies were already heard.
const SUPPRESS_COPIES: u32 = 3;

#[derive(Clone, Debug, PartialEq)]
pub enum FetchError {
    NoRoute,
    NotFound,
    TooLarge(u64),
    Timeout,
}
impl fmt::Display for FetchError {
    fn fmt(&self, f: &mut fmt::Formatter) -> fmt::Result {
        match self {
            FetchError::NoRoute => f.write_str("no route to that node: it is offline, or its announcement has not reached this node yet"),
            FetchError::NotFound => f.write_str("not found"),
            FetchError::TooLarge(n) => write!(f, "too large for a radio link: {} KB (the limit is {} KB)", n / 1024, MAX_FILE_RADIO / 1024),
            FetchError::Timeout => f.write_str("timed out: the node stopped answering"),
        }
    }
}

struct Reasm {
    from: Addr,
    path: String,
    total: u32,
    chunks: Vec<Option<Vec<u8>>>,
    got: u32,
    bytes: u64,
    end: Option<FetchError>,
    started: Instant,
    last_data: Option<Instant>,
    /// Average seconds between two chunks.
    gap: f64,
}

/// A file being sent. Chunks are read from disk when needed, never kept in memory.
struct Served {
    file: PathBuf,
    size: usize,
    /// 0 while the transfer is starting.
    total: u32,
    sent: u32,
    at: Instant,
    resending: bool,
}

/// Who is at the other end of a link, learned from its own announcement (hops 0).
struct Neighbour {
    addr: Addr,
    heard: Instant,
    ttl: Duration,
}

pub struct Node {
    pub id: Identity,
    transports: Vec<Arc<dyn Transport>>,
    routes: Mutex<Routes>,
    names: Mutex<Names>,
    my_names: Mutex<Vec<NameRecord>>,
    site: Mutex<Option<PathBuf>>,
    /// Files never served even inside the shared folder (private key, counter file).
    hidden: Mutex<Vec<PathBuf>>,
    incoming: Mutex<HashMap<u32, Reasm>>,
    served: Mutex<HashMap<(Addr, u32), Served>>,
    neigh: Mutex<HashMap<Link, Neighbour>>,
    /// Per peer: highest counter seen and a bitmap of the 64 before it (replay protection).
    sess_rx: Mutex<HashMap<Addr, (u64, u64)>>,
    /// One counter for session nonces and announcement/name sequence numbers: it never goes back.
    ctr: Mutex<SessionCounter>,
    /// Data packets already received (replay protection for the non-radio format).
    seen: Mutex<HashMap<(Addr, u32), Instant>>,
    hello_at: Mutex<HashMap<Link, Instant>>,
    radio_fwd: Mutex<HashMap<(usize, Addr), Instant>>,
    copies: Mutex<HashMap<(usize, [u8; 32], u64), (u32, Instant)>>,
    new_origins: Mutex<HashMap<Link, (f64, Instant)>>,
    radio_announce: Mutex<Duration>,
    handlers: Arc<Semaphore>,
    turn: AtomicUsize,
    started: Instant,
}

fn jitter(d: Duration) -> Duration {
    d.mul_f64(0.9 + OsRng.next_u32() as f64 / u32::MAX as f64 * 0.2)
}

fn name_key(r: &NameRecord) -> [u8; 32] {
    *blake3::hash(&[r.name.as_bytes(), &r.owner[..]].concat()).as_bytes()
}

async fn read_full(f: &mut tokio::fs::File, buf: &mut [u8]) -> io::Result<usize> {
    let mut n = 0;
    while n < buf.len() {
        let k = f.read(&mut buf[n..]).await?;
        if k == 0 {
            break;
        }
        n += k;
    }
    Ok(n)
}

impl Node {
    pub fn new(id: Identity, transports: Vec<Arc<dyn Transport>>) -> Arc<Self> {
        Arc::new(Node {
            id,
            transports,
            routes: Default::default(),
            names: Default::default(),
            my_names: Default::default(),
            site: Default::default(),
            hidden: Default::default(),
            incoming: Default::default(),
            served: Default::default(),
            neigh: Default::default(),
            sess_rx: Default::default(),
            ctr: Default::default(),
            seen: Default::default(),
            hello_at: Default::default(),
            radio_fwd: Default::default(),
            copies: Default::default(),
            new_origins: Default::default(),
            radio_announce: Mutex::new(ANNOUNCE_RADIO),
            handlers: Arc::new(Semaphore::new(MAX_HANDLERS)),
            turn: AtomicUsize::new(0),
            started: Instant::now(),
        })
    }

    /// Keep the counter in `path`, so it never repeats after a restart, even with a wrong clock. Call before `start`.
    pub fn set_state_file(&self, path: &Path) -> io::Result<()> {
        *self.ctr.lock().unwrap() = SessionCounter::open(path)?;
        Ok(())
    }
    /// Never serve this file, even if it sits inside the shared folder.
    pub fn protect(&self, path: &Path) {
        if let Ok(p) = std::fs::canonicalize(path) {
            self.hidden.lock().unwrap().push(p);
        }
    }
    /// How often to announce on radio links (default 10 minutes, 30 s at least).
    pub fn set_radio_announce(&self, d: Duration) {
        *self.radio_announce.lock().unwrap() = d.max(Duration::from_secs(30));
    }
    fn radio_announce(&self) -> Duration {
        *self.radio_announce.lock().unwrap()
    }
    fn is_radio(&self, t: usize) -> bool {
        self.transports[t].mtu() < RADIO_MTU
    }
    fn link_ttl(&self, l: &Link) -> Duration {
        if self.is_radio(l.transport) {
            self.radio_announce() * 3 + Duration::from_secs(60)
        } else {
            ROUTE_TTL
        }
    }
    fn next_seq(&self) -> u64 {
        self.ctr.lock().unwrap().next()
    }

    /// Start receiving on every transport and announce ourselves periodically.
    pub fn start(self: &Arc<Self>) {
        for (i, t) in self.transports.iter().enumerate() {
            let (node, t) = (self.clone(), t.clone());
            tokio::spawn(async move {
                loop {
                    match t.recv().await {
                        Ok((peer, data)) => {
                            // Overloaded by a flood of packets: drop them rather than queue without bound.
                            let Ok(permit) = node.handlers.clone().try_acquire_owned() else { continue };
                            let node = node.clone();
                            tokio::spawn(async move {
                                node.handle(Link { transport: i, peer }, data).await;
                                drop(permit);
                            });
                        }
                        Err(e) if e.kind() == io::ErrorKind::ConnectionAborted => break, // gone for good
                        Err(_) => tokio::time::sleep(Duration::from_millis(200)).await,
                    }
                }
            });
        }
        let node = self.clone();
        tokio::spawn(async move {
            let n = node.transports.len();
            let (mut due, mut peers, mut first) = (vec![Instant::now(); n], vec![0; n], true);
            loop {
                let now = Instant::now();
                for i in 0..n {
                    // Announce when due, and at once when a new neighbour appears on a fast link (local discovery).
                    let count = node.transports[i].peers().len();
                    let new_peer = count > peers[i] && !node.is_radio(i);
                    peers[i] = count;
                    if now >= due[i] || new_peer {
                        due[i] = now + jitter(if node.is_radio(i) { node.radio_announce() } else { ANNOUNCE_FAST });
                        let (node, ask) = (node.clone(), first);
                        tokio::spawn(async move { node.announce_on(i, ask).await });
                    }
                }
                first = false;
                node.housekeeping();
                tokio::time::sleep(Duration::from_secs(1)).await;
            }
        });
    }

    fn housekeeping(&self) {
        let radio = self.radio_announce();
        self.routes.lock().unwrap().expire();
        self.neigh.lock().unwrap().retain(|_, n| n.heard.elapsed() < n.ttl);
        self.radio_fwd.lock().unwrap().retain(|_, t| t.elapsed() < radio * 2);
        self.copies.lock().unwrap().retain(|_, (_, t)| t.elapsed() < Duration::from_secs(120));
        self.hello_at.lock().unwrap().retain(|_, t| t.elapsed() < radio);
        self.new_origins.lock().unwrap().retain(|_, (_, t)| t.elapsed() < Duration::from_secs(600));
        self.served.lock().unwrap().retain(|_, s| s.at.elapsed() < Duration::from_secs(900));
        self.seen.lock().unwrap().retain(|_, t| t.elapsed() < REPLAY_WINDOW);
    }

    /// Share a folder and register `name.skein` for it.
    pub async fn publish(self: &Arc<Self>, dir: PathBuf, name: &str) -> Result<(), String> {
        if !valid_name(name) {
            return Err("name must be 1-63 characters: a-z, 0-9, '-' (and must not look like an address)".into());
        }
        let root = tokio::fs::canonicalize(&dir).await.map_err(|e| format!("cannot share {}: {e}", dir.display()))?;
        if !root.is_dir() {
            return Err(format!("{} is not a folder", dir.display()));
        }
        *self.site.lock().unwrap() = Some(root);
        let rec = NameRecord::new(name, self.id.vk(), self.next_seq(), |m| self.id.sign(m));
        if !self.names.lock().unwrap().insert(rec.clone()) {
            return Err(format!("{name}.skein is already owned by another key"));
        }
        self.my_names.lock().unwrap().push(rec.clone());
        self.flood(&self.packet(KIND_NAME, [0; 16], enc(&rec)), None).await;
        Ok(())
    }

    pub fn resolve(&self, name: &str) -> Option<Addr> {
        self.names.lock().unwrap().resolve(name)
    }
    pub fn known_names(&self) -> Vec<(String, Addr)> {
        let mut v: Vec<_> = self.names.lock().unwrap().0.values().map(|r| (r.name.clone(), r.addr())).collect();
        v.sort();
        v
    }
    pub fn route_count(&self) -> usize {
        self.routes.lock().unwrap().0.len()
    }
    /// `(chunks received, chunks in total)` of a download in progress.
    pub fn progress(&self, dst: &Addr, path: &str) -> Option<(u32, u32)> {
        self.incoming.lock().unwrap().values().find(|r| r.from == *dst && r.path == path).map(|r| (r.got, r.total))
    }

    /// Snapshot for the control panel.
    pub fn status(&self) -> serde_json::Value {
        let via = |l: &Link| format!("{} {}", self.transports[l.transport].name(), l.peer);
        let routes: Vec<_> = self.routes.lock().unwrap().0.iter().map(|(a, r)| serde_json::json!({
            "addr": fmt_addr(a), "hops": r.hops, "via": via(&r.link), "age": r.heard.elapsed().as_secs(), "radio": self.path_mtu(r) < RADIO_MTU,
        })).collect();
        let links: Vec<_> = self.transports.iter().map(|t| serde_json::json!({"name": t.name(), "mtu": t.mtu(), "peers": t.peers().len(), "info": t.info()})).collect();
        let mut by: HashMap<Addr, Vec<String>> = HashMap::new();
        for (l, n) in self.neigh.lock().unwrap().iter() {
            by.entry(n.addr).or_default().push(via(l));
        }
        let neighbours: Vec<_> = by.into_iter().map(|(a, mut v)| {
            v.sort();
            serde_json::json!({"addr": fmt_addr(&a), "links": v})
        }).collect();
        let mine: Vec<_> = self.my_names.lock().unwrap().iter().map(|r| r.name.clone()).collect();
        let names: Vec<_> = self.known_names().into_iter().map(|(n, a)| serde_json::json!({"name": n, "addr": fmt_addr(&a), "mine": mine.contains(&n)})).collect();
        let incoming: Vec<_> = self.incoming.lock().unwrap().values().map(|r| serde_json::json!({
            "addr": fmt_addr(&r.from), "path": r.path, "got": r.got, "total": r.total, "secs": r.started.elapsed().as_secs(),
        })).collect();
        let serving = self.served.lock().unwrap().values().filter(|s| s.total == 0 || s.sent < s.total).count();
        serde_json::json!({
            "addr": fmt_addr(&self.id.addr()), "hex": hex_addr(&self.id.addr()), "uptime": self.started.elapsed().as_secs(), "links": links, "neighbours": neighbours,
            "routes": routes, "names": names, "incoming": incoming, "serving": serving,
        })
    }

    // ── Control plane ────────────────────────────────────────────────────────
    fn packet(&self, kind: u8, dst: Addr, body: Vec<u8>) -> Packet {
        Packet { kind, ttl: DEFAULT_TTL, id: OsRng.next_u32(), src: self.id.addr(), dst, body }
    }

    fn own_announce(&self) -> Announce {
        let (vk, xpub, seq) = (self.id.vk(), self.id.xpub(), self.next_seq());
        Announce { vk, xpub, seq, hops: 0, mtu: u16::MAX, sig: self.id.sign(&Announce::signed_bytes(&vk, &xpub, seq)) }
    }

    async fn announce_on(&self, i: usize, ask: bool) {
        self.flood_on(i, &self.packet(KIND_ANNOUNCE, [0; 16], enc(&self.own_announce())), None).await;
        if ask {
            self.flood_on(i, &self.packet(KIND_HELLO_REQ, [0; 16], vec![]), None).await;
        }
        let mine = self.my_names.lock().unwrap().clone();
        for r in mine {
            self.flood_on(i, &self.packet(KIND_NAME, [0; 16], enc(&r)), None).await;
        }
    }

    async fn raw_send(&self, link: &Link, p: &Packet) {
        let _ = self.transports[link.transport].send(&link.peer, &enc(p)).await;
    }

    /// Send to every neighbour on transport `i`, except `except`.
    async fn flood_on(&self, i: usize, p: &Packet, except: Option<&Link>) {
        let bytes = enc(p);
        for peer in self.transports[i].flood_peers() {
            let link = Link { transport: i, peer };
            if Some(&link) != except {
                let _ = self.transports[i].send(&link.peer, &bytes).await;
            }
        }
    }

    async fn flood(&self, p: &Packet, except: Option<&Link>) {
        for i in 0..self.transports.len() {
            self.flood_on(i, p, except).await;
        }
    }

    /// Give a neighbour everything we know (our announcement, routes, names). At most once per 20 s on a fast link and
    /// once per half radio period on a radio link, whatever asks for it.
    async fn hello(&self, link: &Link) {
        let gap = if self.is_radio(link.transport) { self.radio_announce() / 2 } else { Duration::from_secs(20) };
        {
            let mut h = self.hello_at.lock().unwrap();
            if h.get(link).is_some_and(|t| t.elapsed() < gap) {
                return;
            }
            h.insert(link.clone(), Instant::now());
        }
        self.raw_send(link, &self.packet(KIND_ANNOUNCE, [0; 16], enc(&self.own_announce()))).await;
        // Not the routes it gave us itself (split horizon).
        let routes: Vec<_> = self.routes.lock().unwrap().0.values().filter(|r| r.link != *link).cloned().collect();
        for r in routes {
            let mtu = self.path_mtu(&r).min(u16::MAX as usize) as u16;
            let a = Announce { vk: r.vk, xpub: r.xpub, seq: r.seq, hops: r.hops, mtu, sig: r.sig };
            self.raw_send(link, &Packet { kind: KIND_ANNOUNCE, ttl: DEFAULT_TTL, id: 0, src: addr_of(&r.vk), dst: [0; 16], body: enc(&a) }).await;
        }
        let names: Vec<_> = self.names.lock().unwrap().0.values().cloned().collect();
        for n in names {
            self.raw_send(link, &self.packet(KIND_NAME, [0; 16], enc(&n))).await;
        }
    }

    async fn handle(self: Arc<Self>, link: Link, bytes: Vec<u8>) {
        let Some(p) = dec::<Packet>(&bytes) else { return };
        match p.kind {
            KIND_ANNOUNCE => self.on_announce(link, p).await,
            KIND_NAME => self.on_name(link, p).await,
            KIND_HELLO_REQ => self.hello(&link).await,
            KIND_DATA if p.dst == self.id.addr() => self.receive_data(p).await,
            KIND_SESSION if p.dst == self.id.addr() => self.receive_session(p).await,
            KIND_DATA | KIND_SESSION if p.ttl > 1 => self.relay(p).await,
            _ => {}
        }
    }

    async fn on_announce(self: &Arc<Self>, link: Link, p: Packet) {
        let Some(mut a) = dec::<Announce>(&p.body) else { return };
        let origin = addr_of(&a.vk);
        if origin == self.id.addr() || !verify(&a.vk, &Announce::signed_bytes(&a.vk, &a.xpub, a.seq), &a.sig) {
            return;
        }
        if self.is_radio(link.transport) {
            self.copy_heard(link.transport, a.vk, a.seq);
        }
        let known = self.routes.lock().unwrap().0.contains_key(&origin);
        if !known && !self.allow_new_origin(&link) {
            return;
        }
        let ttl = self.link_ttl(&link);
        if a.hops == 0 {
            // Heard from the node itself: it is a direct neighbour on this link. A new one gets our whole table.
            let fresh = {
                let mut n = self.neigh.lock().unwrap();
                let fresh = n.get(&link).map_or(true, |x| x.addr != origin);
                n.insert(link.clone(), Neighbour { addr: origin, heard: Instant::now(), ttl });
                fresh
            };
            if fresh {
                let (node, link) = (self.clone(), link.clone());
                tokio::spawn(async move { node.hello(&link).await });
            }
        }
        let change = self.routes.lock().unwrap().update_verified(&a, &link, ttl, MAX_ROUTES);
        if change == Change::None || p.ttl <= 1 {
            return;
        }
        // For the next node, the path beyond its first hop (us) includes the link this copy came over.
        a.mtu = a.mtu.min(self.transports[link.transport].mtu().min(u16::MAX as usize) as u16);
        a.hops = a.hops.saturating_add(1);
        let (key, fwd) = ((a.vk, a.seq), Packet { ttl: p.ttl - 1, body: enc(&a), ..p });
        self.forward(fwd, &link, key, Some(origin), change == Change::Path).await;
    }

    async fn on_name(self: &Arc<Self>, link: Link, p: Packet) {
        let Some(r) = dec::<NameRecord>(&p.body) else { return };
        let key = (name_key(&r), r.seq);
        if self.is_radio(link.transport) {
            self.copy_heard(link.transport, key.0, key.1);
        }
        if p.ttl > 1 && self.names.lock().unwrap().insert(r) {
            self.forward(Packet { ttl: p.ttl - 1, ..p }, &link, key, None, true).await;
        }
    }

    /// A neighbour may introduce only so many new nodes per minute: fake keys cost nothing to make.
    fn allow_new_origin(&self, link: &Link) -> bool {
        let (cap, per_sec) = if self.is_radio(link.transport) { (64.0, 0.2) } else { (1024.0, 16.0) };
        let mut m = self.new_origins.lock().unwrap();
        let e = m.entry(link.clone()).or_insert((cap, Instant::now()));
        e.0 = (e.0 + e.1.elapsed().as_secs_f64() * per_sec).min(cap);
        e.1 = Instant::now();
        if e.0 < 1.0 {
            return false;
        }
        e.0 -= 1.0;
        true
    }

    fn copy_heard(&self, t: usize, key: [u8; 32], seq: u64) {
        self.copies.lock().unwrap().entry((t, key, seq)).or_insert((0, Instant::now())).0 += 1;
    }
    fn copies_heard(&self, t: usize, key: [u8; 32], seq: u64) -> u32 {
        self.copies.lock().unwrap().get(&(t, key, seq)).map_or(0, |e| e.0)
    }

    /// Pass a flooded packet on: right away on fast links; on a radio, after a random pause of 0.3–3 s, and not at all if
    /// enough neighbours already repeated it. On a radio, a mere refresh of a node is repeated at most once per period.
    async fn forward(self: &Arc<Self>, p: Packet, from: &Link, key: ([u8; 32], u64), origin: Option<Addr>, path_change: bool) {
        for i in 0..self.transports.len() {
            if !self.is_radio(i) {
                self.flood_on(i, &p, Some(from)).await;
                continue;
            }
            if let Some(o) = origin {
                let period = self.radio_announce() * 8 / 10;
                let mut f = self.radio_fwd.lock().unwrap();
                if !path_change && f.get(&(i, o)).is_some_and(|t| t.elapsed() < period) {
                    continue;
                }
                f.insert((i, o), Instant::now());
            }
            let (node, p) = (self.clone(), p.clone());
            tokio::spawn(async move {
                tokio::time::sleep(Duration::from_millis(300 + (OsRng.next_u32() % 2700) as u64)).await;
                if node.copies_heard(i, key.0, key.1) < SUPPRESS_COPIES {
                    node.flood_on(i, &p, None).await;
                }
            });
        }
    }

    // ── Links to a neighbour: fast first, several radios in turn ─────────────
    /// The links to the neighbour behind `link` that can carry `len` bytes: fast links first, then radios, the least busy
    /// first. Links equally free take turns, so several radios on different frequencies add their speeds.
    fn candidates(&self, link: &Link, len: usize) -> Vec<Link> {
        let mut c = self.links_to(link);
        c.retain(|l| self.transports[l.transport].mtu() >= len);
        let mut keyed: Vec<_> = c.into_iter().map(|l| ((self.is_radio(l.transport), self.transports[l.transport].backlog().as_millis() / 50), l)).collect();
        if keyed.is_empty() {
            return vec![];
        }
        keyed.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| (a.1.transport, &a.1.peer).cmp(&(b.1.transport, &b.1.peer))));
        let lead = keyed.iter().take_while(|k| k.0 == keyed[0].0).count();
        keyed[..lead].rotate_left(self.turn.fetch_add(1, Ordering::Relaxed) % lead);
        keyed.into_iter().map(|(_, l)| l).collect()
    }

    /// Every link to the neighbour at the other end of `link` (`link` included).
    fn links_to(&self, link: &Link) -> Vec<Link> {
        let mut c: Vec<Link> = {
            let n = self.neigh.lock().unwrap();
            match n.get(link) {
                Some(me) => n.iter().filter(|(_, v)| v.addr == me.addr).map(|(l, _)| l.clone()).collect(),
                None => vec![],
            }
        };
        if !c.contains(link) {
            c.push(link.clone());
        }
        c
    }

    async fn send_bonded(&self, link: &Link, bytes: &[u8]) -> bool {
        for l in self.candidates(link, bytes.len()) {
            if self.transports[l.transport].send(&l.peer, bytes).await.is_ok() {
                return true;
            }
        }
        false
    }

    /// Smallest packet along the route (first hop included).
    fn path_mtu(&self, r: &Route) -> usize {
        (r.mtu as usize).min(self.transports[r.link.transport].mtu())
    }

    fn route_parts(&self, dst: &Addr) -> Result<(Link, u16, [u8; 32], [u8; 32]), FetchError> {
        let r = self.routes.lock().unwrap();
        let route = r.0.get(dst).ok_or(FetchError::NoRoute)?;
        Ok((route.link.clone(), route.mtu, route.xpub, route.vk))
    }

    /// Packet size to `dst` through the link we would use now.
    fn mtu_to(&self, dst: &Addr) -> Result<usize, FetchError> {
        let (link, beyond, _, _) = self.route_parts(dst)?;
        let first = self.links_to(&link).iter().map(|l| self.transports[l.transport].mtu()).max().unwrap_or(0);
        Ok((beyond as usize).min(first))
    }

    async fn relay(&self, p: Packet) {
        let next = self.routes.lock().unwrap().0.get(&p.dst).map(|r| r.link.clone());
        if let Some(next) = next {
            self.send_bonded(&next, &enc(&Packet { ttl: p.ttl - 1, ..p })).await;
        }
    }

    // ── Data plane: end-to-end encrypted and signed ──────────────────────────
    async fn send_msg(&self, dst: Addr, msg: &Msg) -> Result<usize, FetchError> {
        let mtu = self.mtu_to(&dst)?;
        let (link, _, xpub, vk) = self.route_parts(&dst)?;
        let src = self.id.addr();
        let p = if mtu < RADIO_MTU {
            // A radio on the way: every byte counts. No signature or ephemeral key per packet; an AEAD key derived from both
            // static keys authenticates the pair, and a counter that never repeats stops replays.
            let ctr = self.next_seq();
            let key = session_key(self.id.xsecret(), &xpub, &self.id.vk(), &vk);
            let mut body = ctr.to_be_bytes().to_vec();
            body.extend(session_seal(&key, (src > dst) as u8, ctr, &aad(&src, &dst, 0), &enc(msg)));
            Packet { kind: KIND_SESSION, ttl: DEFAULT_TTL, id: 0, src, dst, body }
        } else {
            let id = OsRng.next_u32();
            let aad = aad(&src, &dst, id);
            let msg = enc(msg);
            let inner = Inner { from_vk: self.id.vk(), sig: self.id.sign(&[&aad[..], &msg].concat()), msg };
            Packet { kind: KIND_DATA, ttl: DEFAULT_TTL, id, src, dst, body: seal(&xpub, &aad, &enc(&inner)) }
        };
        self.send_bonded(&link, &enc(&p)).await; // a lost packet is re-requested
        Ok(mtu)
    }

    async fn receive_data(self: Arc<Self>, p: Packet) {
        let aad = aad(&p.src, &p.dst, p.id);
        let Some(inner) = open(self.id.xsecret(), &aad, &p.body).and_then(|b| dec::<Inner>(&b)) else { return };
        if addr_of(&inner.from_vk) != p.src || !verify(&inner.from_vk, &[&aad[..], &inner.msg].concat(), &inner.sig) {
            return;
        }
        {
            // A recorded packet played again is dropped (a replayed request would make us send a whole file again).
            let mut seen = self.seen.lock().unwrap();
            if seen.len() >= MAX_REPLAY {
                seen.retain(|_, t| t.elapsed() < REPLAY_WINDOW / 4);
                if seen.len() >= MAX_REPLAY {
                    seen.clear();
                }
            }
            if seen.insert((p.src, p.id), Instant::now()).is_some() {
                return;
            }
        }
        let Some(msg) = dec::<Msg>(&inner.msg) else { return };
        self.dispatch(p.src, msg).await;
    }

    async fn receive_session(self: Arc<Self>, p: Packet) {
        if p.body.len() < 8 + 16 {
            return;
        }
        let ctr = u64::from_be_bytes(p.body[..8].try_into().unwrap());
        let (xpub, vk) = match self.routes.lock().unwrap().0.get(&p.src) {
            Some(r) => (r.xpub, r.vk),
            None => return, // we have not heard its announcement yet
        };
        let key = session_key(self.id.xsecret(), &xpub, &self.id.vk(), &vk);
        let Some(plain) = session_open(&key, (p.src > p.dst) as u8, ctr, &aad(&p.src, &p.dst, 0), &p.body[8..]) else { return };
        if !self.fresh_counter(p.src, ctr) {
            return;
        }
        let Some(msg) = dec::<Msg>(&plain) else { return };
        self.dispatch(p.src, msg).await;
    }

    /// Sliding-window replay check: true the first time a counter is seen (and not older than 64 behind the newest).
    fn fresh_counter(&self, src: Addr, ctr: u64) -> bool {
        let mut w = self.sess_rx.lock().unwrap();
        let e = w.entry(src).or_insert((0, 0));
        if ctr > e.0 {
            let shift = ctr - e.0;
            e.1 = if shift >= 64 { 0 } else { e.1 << shift };
            e.1 |= 1;
            e.0 = ctr;
            true
        } else {
            let off = e.0 - ctr;
            if off >= 64 || (e.1 >> off) & 1 == 1 {
                return false;
            }
            e.1 |= 1 << off;
            true
        }
    }

    /// Radio pacing: `Duration::ZERO` turns it off (tests with fake radios), anything else turns it on. Radios pace
    /// themselves from their real time on air and the band's duty cycle.
    pub fn set_radio_pace(&self, d: Duration) {
        for t in &self.transports {
            t.set_pacing(!d.is_zero());
        }
    }

    async fn dispatch(self: Arc<Self>, src: Addr, msg: Msg) {
        match msg {
            Msg::Get { req, path } => {
                tokio::spawn(async move { self.serve(src, req, path).await });
            }
            Msg::Resend { req, missing } => {
                tokio::spawn(async move { self.resend(src, req, missing).await });
            }
            Msg::NotFound { req } => self.end_fetch(src, req, FetchError::NotFound),
            Msg::TooLarge { req, size } => self.end_fetch(src, req, FetchError::TooLarge(size)),
            Msg::Chunk { req, idx, total, data } => {
                let mut inc = self.incoming.lock().unwrap();
                let Some(r) = inc.get_mut(&req).filter(|r| r.from == src) else { return };
                if r.chunks.is_empty() && total > 0 && total <= MAX_CHUNKS {
                    r.total = total;
                    r.chunks = vec![None; total as usize];
                }
                if total == r.total && (idx as usize) < r.chunks.len() && r.chunks[idx as usize].is_none() && r.bytes + data.len() as u64 <= MAX_FILE {
                    r.bytes += data.len() as u64;
                    r.chunks[idx as usize] = Some(data);
                    r.got += 1;
                    let now = Instant::now();
                    if let Some(t) = r.last_data {
                        let g = (now - t).as_secs_f64();
                        r.gap = if r.got <= 2 { g } else { 0.7 * r.gap + 0.3 * g };
                    }
                    r.last_data = Some(now);
                }
            }
        }
    }

    fn end_fetch(&self, src: Addr, req: u32, e: FetchError) {
        if let Some(r) = self.incoming.lock().unwrap().get_mut(&req).filter(|r| r.from == src) {
            r.end = Some(e);
        }
    }

    /// Resolve a request path inside the shared folder. Refused: `..`, hidden files and folders (`.git`, `.env`), Windows
    /// stream names, links that lead outside the folder, and the node's own key and counter files.
    async fn file_path(&self, path: &str) -> Option<PathBuf> {
        let root = self.site.lock().unwrap().clone()?;
        let mut rel = PathBuf::new();
        for c in Path::new(path.trim_start_matches('/')).components() {
            match c {
                Component::Normal(s) => {
                    let s = s.to_str()?;
                    if s.starts_with('.') || s.contains(':') {
                        return None;
                    }
                    rel.push(s);
                }
                _ => return None,
            }
        }
        if rel.as_os_str().is_empty() || path.ends_with('/') {
            rel.push("index.html");
        }
        let full = tokio::fs::canonicalize(root.join(rel)).await.ok()?;
        let hidden = self.hidden.lock().unwrap().contains(&full);
        (full.starts_with(&root) && !hidden).then_some(full)
    }

    async fn serve(&self, to: Addr, req: u32, path: String) {
        {
            let mut s = self.served.lock().unwrap();
            // The requester repeats Get until the first chunk arrives: one transfer per request.
            if s.contains_key(&(to, req)) {
                return;
            }
            let busy = |peer: Option<Addr>| s.iter().filter(|(k, v)| (v.total == 0 || v.sent < v.total) && peer.map_or(true, |p| k.0 == p)).count();
            if busy(Some(to)) >= MAX_TRANSFERS_PER_PEER || busy(None) >= MAX_TRANSFERS {
                return; // busy: the requester asks again a little later
            }
            s.insert((to, req), Served { file: PathBuf::new(), size: 0, total: 0, sent: 0, at: Instant::now(), resending: false });
        }
        if let Err(reply) = self.serve_inner(to, req, &path).await {
            self.served.lock().unwrap().remove(&(to, req));
            if let Some(m) = reply {
                let _ = self.send_msg(to, &m).await;
            }
        }
    }

    async fn serve_inner(&self, to: Addr, req: u32, path: &str) -> Result<(), Option<Msg>> {
        let mtu = self.mtu_to(&to).map_err(|_| None)?;
        let radio = mtu < RADIO_MTU;
        let file = self.file_path(path).await.ok_or(Some(Msg::NotFound { req }))?;
        let meta = tokio::fs::metadata(&file).await.ok().filter(|m| m.is_file()).ok_or(Some(Msg::NotFound { req }))?;
        if meta.len() > if radio { MAX_FILE_RADIO } else { MAX_FILE } {
            return Err(Some(Msg::TooLarge { req, size: meta.len() }));
        }
        let size = mtu.saturating_sub(if radio { OVERHEAD_SESSION } else { OVERHEAD }).max(16);
        let total = meta.len().div_ceil(size as u64).max(1) as u32;
        let mut f = tokio::fs::File::open(&file).await.map_err(|_| Some(Msg::NotFound { req }))?;
        if let Some(s) = self.served.lock().unwrap().get_mut(&(to, req)) {
            (s.file, s.size, s.total, s.at) = (file, size, total, Instant::now());
        }
        let mut buf = vec![0u8; size];
        for i in 0..total {
            let n = read_full(&mut f, &mut buf).await.map_err(|_| None)?;
            self.send_msg(to, &Msg::Chunk { req, idx: i, total, data: buf[..n].to_vec() }).await.map_err(|_| None)?;
            if let Some(s) = self.served.lock().unwrap().get_mut(&(to, req)) {
                (s.sent, s.at) = (i + 1, Instant::now());
            }
            if !radio && i % 32 == 31 {
                tokio::time::sleep(Duration::from_millis(2)).await; // gentle pacing; lost chunks are re-requested
            }
        }
        Ok(())
    }

    async fn resend(&self, to: Addr, req: u32, missing: Vec<u32>) {
        let (file, size, total, sent) = {
            let mut s = self.served.lock().unwrap();
            let Some(t) = s.get_mut(&(to, req)) else { return };
            if t.resending || t.total == 0 {
                return; // a batch is already going out; the requester will ask again
            }
            t.resending = true;
            (t.file.clone(), t.size, t.total, t.sent)
        };
        if let Ok(mut f) = tokio::fs::File::open(&file).await {
            let mut buf = vec![0u8; size];
            // Chunks not sent yet are still on their way: only those already sent can be missing.
            for idx in missing.into_iter().filter(|i| *i < sent).take(200) {
                if f.seek(io::SeekFrom::Start(idx as u64 * size as u64)).await.is_err() {
                    break;
                }
                let Ok(n) = read_full(&mut f, &mut buf).await else { break };
                if self.send_msg(to, &Msg::Chunk { req, idx, total, data: buf[..n].to_vec() }).await.is_err() {
                    break;
                }
            }
        }
        if let Some(t) = self.served.lock().unwrap().get_mut(&(to, req)) {
            (t.resending, t.at) = (false, Instant::now());
        }
    }

    /// Download `path` from the node at `dst`. Missing chunks are re-requested until the file is complete; it gives up
    /// when nothing has come for a while (30 s on fast links, longer over radio).
    pub async fn fetch(self: &Arc<Self>, dst: Addr, path: &str) -> Result<Vec<u8>, FetchError> {
        let req = OsRng.next_u32();
        let r = Reasm { from: dst, path: path.into(), total: 0, chunks: vec![], got: 0, bytes: 0, end: None, started: Instant::now(), last_data: None, gap: 0.0 };
        self.incoming.lock().unwrap().insert(req, r);
        let result = self.fetch_inner(dst, req, path).await;
        self.incoming.lock().unwrap().remove(&req);
        result
    }

    async fn fetch_inner(&self, dst: Addr, req: u32, path: &str) -> Result<Vec<u8>, FetchError> {
        let mtu = self.mtu_to(&dst)?;
        let (hops, per_packet) = {
            let r = self.routes.lock().unwrap();
            let route = r.0.get(&dst).ok_or(FetchError::NoRoute)?;
            (route.hops.max(1) as u32, self.transports[route.link.transport].packet_time())
        };
        // The first answer needs a round trip over every hop, at radio speed on radio hops.
        let mut ask_after = Duration::from_millis(1500) + per_packet.min(Duration::from_secs(10)) * hops;
        let give_up = Duration::from_secs(30).max(per_packet * 6);
        // A Resend message must fit in one packet: about 3 bytes per missing index.
        let limit = if mtu < RADIO_MTU { (mtu.saturating_sub(100) / 3).clamp(4, 150) } else { 150 };
        self.send_msg(dst, &Msg::Get { req, path: path.into() }).await?;
        let mut asked = Instant::now();
        loop {
            tokio::time::sleep(Duration::from_millis(100)).await;
            let missing = {
                let mut inc = self.incoming.lock().unwrap();
                let r = inc.get_mut(&req).ok_or(FetchError::Timeout)?;
                if let Some(e) = r.end.take() {
                    return Err(e);
                }
                if r.total > 0 && r.got == r.total {
                    return Ok(r.chunks.iter().flatten().flatten().copied().collect());
                }
                let quiet = r.last_data.unwrap_or(r.started).elapsed();
                if quiet > give_up {
                    return Err(FetchError::Timeout);
                }
                // Once chunks flow, ask again after three average gaps of silence.
                let wait = if r.got >= 2 { Duration::from_secs_f64((r.gap * 3.0).max(1.5)) } else { ask_after };
                if quiet.min(asked.elapsed()) < wait {
                    continue;
                }
                (0..r.total).filter(|i| r.chunks[*i as usize].is_none()).take(limit).collect::<Vec<_>>()
            };
            asked = Instant::now();
            ask_after = (ask_after * 2).min(Duration::from_secs(60)); // back off while nothing comes
            let again = if missing.is_empty() { Msg::Get { req, path: path.into() } } else { Msg::Resend { req, missing } };
            self.send_msg(dst, &again).await?;
        }
    }
}
