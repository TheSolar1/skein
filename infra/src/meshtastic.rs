//! Meshtastic transport: carries Skein packets as `PRIVATE_APP` (port 256) payloads through a Meshtastic radio.
//!
//! The radio is reached over the Meshtastic stream API, on TCP (a node with Wi-Fi listens on port 4403, as does
//! `meshtasticd`) or USB serial. Messages are protobuf, framed as `0x94 0xC3 <len u16 BE> <protobuf>`. Only the handful of
//! fields we need are encoded here by hand, so there is no protobuf dependency.
//!
//! Skein does all the routing itself, so packets are sent with `hop_limit` 0 (the radio never re-floods them).
//! The Meshtastic channel key still encrypts the radio hop; Skein's own end-to-end encryption sits on top of it.
//!
//! The transport reads the radio's LoRa settings when it connects and paces itself to stay inside the band's duty-cycle
//! limit (10 % of each hour in Europe) instead of overflowing the radio's queue. It reconnects on its own when the radio
//! reboots or the cable is pulled, and keeps the link alive with heartbeats.
use crate::radio::{self, Budget, Modem, Preset, Region};
use crate::transport::Transport;
use async_trait::async_trait;
use std::{
    io,
    sync::{atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering}, Arc, Mutex, Weak},
    time::{Duration, Instant},
};
use tokio::{
    io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt},
    net::TcpStream,
    sync::{mpsc, Mutex as AsyncMutex, Notify},
};

pub const PRIVATE_APP: u64 = 256;
pub const ADMIN_APP: u64 = 6;
/// Largest `Data.payload` a Meshtastic packet carries.
pub const MAX_PAYLOAD: usize = 233;
pub const BROADCAST: u32 = 0xFFFF_FFFF;
const HEARTBEAT: Duration = Duration::from_secs(300);

// ── Minimal protobuf encoding ────────────────────────────────────────────────
fn put_varint(out: &mut Vec<u8>, mut v: u64) {
    loop {
        let b = (v & 0x7f) as u8;
        v >>= 7;
        if v == 0 {
            out.push(b);
            return;
        }
        out.push(b | 0x80);
    }
}
fn put_tag(out: &mut Vec<u8>, field: u32, wire: u8) {
    put_varint(out, ((field << 3) | wire as u32) as u64);
}
fn put_uint(out: &mut Vec<u8>, field: u32, v: u64) {
    put_tag(out, field, 0);
    put_varint(out, v);
}
fn put_fixed32(out: &mut Vec<u8>, field: u32, v: u32) {
    put_tag(out, field, 5);
    out.extend_from_slice(&v.to_le_bytes());
}
fn put_bytes(out: &mut Vec<u8>, field: u32, b: &[u8]) {
    put_tag(out, field, 2);
    put_varint(out, b.len() as u64);
    out.extend_from_slice(b);
}

enum Val<'a> {
    Var(u64),
    Fix32(u32),
    Bytes(&'a [u8]),
    /// A 64-bit fixed field: skipped, we never need one.
    Skip,
}

fn get_varint(b: &[u8], i: &mut usize) -> Option<u64> {
    let (mut v, mut shift) = (0u64, 0);
    loop {
        let x = *b.get(*i)?;
        *i += 1;
        v |= ((x & 0x7f) as u64) << shift;
        if x & 0x80 == 0 {
            return Some(v);
        }
        shift += 7;
        if shift > 63 {
            return None;
        }
    }
}

/// Every field of a message: number, value, and the byte range it occupies (tag included).
fn fields(b: &[u8]) -> Vec<(u32, Val<'_>, std::ops::Range<usize>)> {
    let (mut i, mut out) = (0, vec![]);
    while i < b.len() {
        let start = i;
        let Some(t) = get_varint(b, &mut i) else { break };
        let val = match t & 7 {
            0 => get_varint(b, &mut i).map(Val::Var),
            1 => b.get(i..i + 8).map(|_| {
                i += 8;
                Val::Skip
            }),
            2 => get_varint(b, &mut i).and_then(|n| {
                let end = i.checked_add(n as usize).filter(|e| *e <= b.len())?;
                let s = &b[i..end];
                i = end;
                Some(Val::Bytes(s))
            }),
            5 => b.get(i..i + 4).map(|x| {
                i += 4;
                Val::Fix32(u32::from_le_bytes(x.try_into().unwrap()))
            }),
            _ => None,
        };
        match val {
            Some(v) => out.push(((t >> 3) as u32, v, start..i)),
            None => break,
        }
    }
    out
}

fn parse(b: &[u8]) -> impl Iterator<Item = (u32, Val<'_>)> {
    fields(b).into_iter().map(|(f, v, _)| (f, v))
}

/// The message without the given fields (byte for byte otherwise), or None if it does not parse completely.
fn without(b: &[u8], drop: &[u32]) -> Option<Vec<u8>> {
    let f = fields(b);
    if f.last().map_or(0, |(_, _, r)| r.end) != b.len() {
        return None;
    }
    Some(f.into_iter().filter(|(n, _, _)| !drop.contains(n)).flat_map(|(_, _, r)| b[r].to_vec()).collect())
}

// ── LoRa settings ────────────────────────────────────────────────────────────
/// The radio's LoRa settings (`Config.LoRaConfig`). The original bytes are kept, so a change rewrites only the fields it
/// touches and every other setting of the radio stays exactly as it was.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct LoraConfig {
    pub raw: Vec<u8>,
    pub use_preset: bool,
    pub preset: u64,
    pub bandwidth: u64,
    pub spread_factor: u64,
    pub coding_rate: u64,
    pub region: u64,
    pub tx_power: i32,
    pub channel_num: u64,
    pub override_duty_cycle: bool,
    pub override_frequency: f32,
}

impl LoraConfig {
    pub fn parse(b: &[u8]) -> Self {
        let mut c = LoraConfig { raw: b.to_vec(), ..Default::default() };
        for (f, v) in parse(b) {
            match (f, v) {
                (1, Val::Var(x)) => c.use_preset = x != 0,
                (2, Val::Var(x)) => c.preset = x,
                (3, Val::Var(x)) => c.bandwidth = x,
                (4, Val::Var(x)) => c.spread_factor = x,
                (5, Val::Var(x)) => c.coding_rate = x,
                (7, Val::Var(x)) => c.region = x,
                (10, Val::Var(x)) => c.tx_power = x as i64 as i32,
                (11, Val::Var(x)) => c.channel_num = x,
                (12, Val::Var(x)) => c.override_duty_cycle = x != 0,
                (14, Val::Fix32(x)) => c.override_frequency = f32::from_bits(x),
                _ => {}
            }
        }
        c
    }

    pub fn preset(&self) -> Option<&'static Preset> {
        if self.use_preset {
            radio::preset_by_id(self.preset)
        } else {
            None
        }
    }

    /// The modulation in use (custom settings when the radio does not use a preset). LongFast when it cannot be told.
    pub fn modem(&self) -> Modem {
        if self.use_preset {
            return match (radio::preset_by_id(self.preset), self.preset) {
                (Some(p), _) => p.modem,
                (None, 2) => Modem { sf: 12, bw_hz: 62_500, cr: 8 }, // VeryLongSlow, deprecated
                _ => radio::DEFAULT_MODEM,
            };
        }
        let bw_hz = match self.bandwidth {
            31 => 31_250,
            62 => 62_500,
            200 => 203_125,
            400 => 406_250,
            800 => 812_500,
            1600 => 1_625_000,
            b => (b as u32).saturating_mul(1000),
        };
        if !(7..=12).contains(&self.spread_factor) || !(5..=8).contains(&self.coding_rate) || bw_hz == 0 {
            return radio::DEFAULT_MODEM;
        }
        Modem { sf: self.spread_factor as u32, bw_hz, cr: self.coding_rate as u32 }
    }

    pub fn region(&self) -> Option<&'static Region> {
        radio::region(self.region)
    }

    /// Duty-cycle limit the radio works under (1.0 = none). 10 % when the region is unknown, to stay on the safe side.
    pub fn duty(&self) -> f64 {
        if self.override_duty_cycle {
            1.0
        } else {
            self.region().map_or(0.1, |r| r.duty)
        }
    }

    /// Centre frequency in MHz, when it can be worked out (slot 0 means "picked from the channel name" by the radio).
    pub fn freq_mhz(&self) -> Option<f64> {
        if self.override_frequency > 0.0 {
            return Some(self.override_frequency as f64);
        }
        let (r, bw) = (self.region()?, self.modem().bw_hz);
        let n = r.slots(bw);
        if n == 1 {
            return Some(r.slot_mhz(bw, 1));
        }
        (self.channel_num >= 1 && self.channel_num <= n as u64).then(|| r.slot_mhz(bw, self.channel_num as u32))
    }

    /// "LongFast" or "custom SF12 125 kHz 4/8".
    pub fn name(&self) -> String {
        match self.preset() {
            Some(p) => p.label.to_string(),
            None => {
                let m = self.modem();
                format!("custom SF{} {} kHz 4/{}", m.sf, m.bw_hz as f64 / 1000.0, m.cr)
            }
        }
    }

    /// The same settings with another preset, frequency slot (from 1) and/or power (dBm, 0 = the most the band allows).
    /// Every other field is kept byte for byte.
    pub fn with(&self, preset: Option<&Preset>, slot: Option<u32>, power: Option<i32>) -> Result<LoraConfig, String> {
        let region = self.region().ok_or("the radio has no known region: set it once with the Meshtastic app")?;
        let bw = preset.map_or(self.modem().bw_hz, |p| p.modem.bw_hz);
        let slots = region.slots(bw);
        if slots == 0 {
            return Err(format!("this preset is {} kHz wide: it does not fit {} ({}–{} MHz)", bw / 1000, region.name, region.start_mhz, region.end_mhz));
        }
        if let Some(s) = slot {
            if s == 0 || s > slots {
                return Err(format!("slot must be 1 to {slots} for this preset in {}", region.name));
            }
        }
        if let Some(p) = power {
            if !(0..=region.max_dbm).contains(&p) {
                return Err(format!("power must be 0 to {} dBm in {} (0 = the most allowed)", region.max_dbm, region.name));
            }
        }
        let (mut drop, mut add) = (vec![], vec![]);
        if let Some(p) = preset {
            drop.extend([1, 2]);
            put_uint(&mut add, 1, 1);
            put_uint(&mut add, 2, p.id);
        }
        // A slot that no longer exists with the new bandwidth would put the radio outside the band.
        let slot = slot.map(u64::from).or((self.channel_num > slots as u64).then_some(0));
        if let Some(s) = slot {
            drop.push(11);
            put_uint(&mut add, 11, s);
        }
        if let Some(p) = power {
            drop.push(10);
            put_uint(&mut add, 10, p as i64 as u64);
        }
        let mut raw = without(&self.raw, &drop).ok_or("could not read the radio's settings")?;
        raw.extend(add);
        Ok(LoraConfig::parse(&raw))
    }
}

// ── Messages ─────────────────────────────────────────────────────────────────
/// `MeshPacket { from?, to, decoded: Data { portnum, payload, want_response? }, id }`
fn mesh_packet(from: Option<u32>, to: u32, id: u32, port: u64, payload: &[u8], want_response: bool) -> Vec<u8> {
    let mut data = vec![];
    put_uint(&mut data, 1, port);
    put_bytes(&mut data, 2, payload);
    if want_response {
        put_uint(&mut data, 3, 1);
    }
    let mut p = vec![];
    if let Some(f) = from {
        put_fixed32(&mut p, 1, f);
    }
    put_fixed32(&mut p, 2, to);
    put_bytes(&mut p, 4, &data);
    put_fixed32(&mut p, 6, id);
    p // hop_limit stays 0: Skein routes, the radio must not re-flood
}

/// `ToRadio { packet }`
pub fn to_radio_packet(to: u32, id: u32, payload: &[u8]) -> Vec<u8> {
    let mut o = vec![];
    put_bytes(&mut o, 1, &mesh_packet(None, to, id, PRIVATE_APP, payload, false));
    o
}
/// `ToRadio { want_config_id }`: asks the radio to start streaming to us (and to send its settings).
pub fn to_radio_hello(nonce: u32) -> Vec<u8> {
    let mut o = vec![];
    put_uint(&mut o, 3, nonce as u64);
    o
}
/// `ToRadio { heartbeat: {} }`: keeps an idle connection open.
pub fn to_radio_heartbeat() -> Vec<u8> {
    vec![(7 << 3) | 2, 0]
}
/// `ToRadio { packet: to our own radio, ADMIN_APP: AdminMessage { set_config: Config { lora } } }`. An admin message
/// from the client of the radio itself is trusted by the firmware, no remote-admin key involved.
pub fn to_radio_set_lora(me: u32, id: u32, lora: &[u8]) -> Vec<u8> {
    let mut config = vec![];
    put_bytes(&mut config, 6, lora);
    let mut admin = vec![];
    put_bytes(&mut admin, 34, &config);
    let mut o = vec![];
    put_bytes(&mut o, 1, &mesh_packet(None, me, id, ADMIN_APP, &admin, true));
    o
}
/// `FromRadio { packet }` as a radio would deliver a received message (used by the tests' fake radio).
pub fn from_radio_packet(from: u32, to: u32, id: u32, payload: &[u8]) -> Vec<u8> {
    let mut o = vec![];
    put_bytes(&mut o, 2, &mesh_packet(Some(from), to, id, PRIVATE_APP, payload, false));
    o
}
/// `FromRadio { config: Config { lora } }` (used by the tests' fake radio).
pub fn from_radio_lora(lora: &[u8]) -> Vec<u8> {
    let mut config = vec![];
    put_bytes(&mut config, 6, lora);
    let mut o = vec![];
    put_bytes(&mut o, 5, &config);
    o
}
pub fn frame(msg: &[u8]) -> Vec<u8> {
    let mut f = vec![0x94, 0xC3, (msg.len() >> 8) as u8, msg.len() as u8];
    f.extend_from_slice(msg);
    f
}

#[derive(Debug, PartialEq)]
pub enum FromRadio {
    /// A `PRIVATE_APP` packet from node `from`.
    Packet { from: u32, to: u32, payload: Vec<u8> },
    /// Our own node number (from `MyNodeInfo`).
    MyNum(u32),
    /// The radio's LoRa settings.
    Lora(LoraConfig),
    /// The radio restarted.
    Rebooted,
    Other,
}

pub fn decode_from_radio(buf: &[u8]) -> FromRadio {
    for (f, v) in parse(buf) {
        match (f, v) {
            (2, Val::Bytes(p)) => {
                let (mut from, mut to, mut payload, mut port) = (0, 0, None, 0);
                for (pf, pv) in parse(p) {
                    match (pf, pv) {
                        (1, Val::Fix32(x)) => from = x,
                        (2, Val::Fix32(x)) => to = x,
                        (4, Val::Bytes(d)) => {
                            for (df, dv) in parse(d) {
                                match (df, dv) {
                                    (1, Val::Var(x)) => port = x,
                                    (2, Val::Bytes(b)) => payload = Some(b.to_vec()),
                                    _ => {}
                                }
                            }
                        }
                        _ => {}
                    }
                }
                return match payload {
                    Some(payload) if port == PRIVATE_APP => FromRadio::Packet { from, to, payload },
                    _ => FromRadio::Other,
                };
            }
            (3, Val::Bytes(info)) => {
                if let Some((_, Val::Var(n))) = parse(info).find(|(f, _)| *f == 1) {
                    return FromRadio::MyNum(n as u32);
                }
            }
            (5, Val::Bytes(config)) => {
                if let Some((_, Val::Bytes(lora))) = parse(config).find(|(f, _)| *f == 6) {
                    return FromRadio::Lora(LoraConfig::parse(lora));
                }
            }
            (8, Val::Var(_)) => return FromRadio::Rebooted,
            _ => {}
        }
    }
    FromRadio::Other
}

/// What a radio receives from the app: `(to, id, payload)` of a `PRIVATE_APP` packet (used by the tests' fake radio).
pub fn decode_to_radio_packet(buf: &[u8]) -> Option<(u32, u32, Vec<u8>)> {
    let Some((_, Val::Bytes(p))) = parse(buf).find(|(f, _)| *f == 1) else { return None };
    let (mut to, mut id, mut payload) = (0, 0, None);
    for (f, v) in parse(p) {
        match (f, v) {
            (2, Val::Fix32(x)) => to = x,
            (6, Val::Fix32(x)) => id = x,
            (4, Val::Bytes(d)) => payload = parse(d).find_map(|(f, v)| if let (2, Val::Bytes(b)) = (f, v) { Some(b.to_vec()) } else { None }),
            _ => {}
        }
    }
    payload.map(|pl| (to, id, pl))
}

/// Read one frame, skipping noise (the radio also prints debug text on the stream).
pub async fn read_frame<R: AsyncReadExt + Unpin>(r: &mut R) -> io::Result<Vec<u8>> {
    loop {
        if r.read_u8().await? != 0x94 || r.read_u8().await? != 0xC3 {
            continue;
        }
        let len = r.read_u16().await? as usize;
        if len > 512 {
            continue;
        }
        let mut buf = vec![0u8; len];
        r.read_exact(&mut buf).await?;
        return Ok(buf);
    }
}

// ── The transport ────────────────────────────────────────────────────────────
/// Where the radio is: a TCP address (`192.168.1.50:4403`) or a serial port (`COM5`, `/dev/ttyUSB0`).
#[derive(Clone, Debug)]
pub enum Target {
    Tcp(String),
    Serial(String),
}

type Rd = Box<dyn AsyncRead + Send + Unpin>;
type Wr = Box<dyn AsyncWrite + Send + Unpin>;

async fn dial(t: &Target) -> io::Result<(Rd, Wr)> {
    match t {
        Target::Tcp(a) => {
            let (r, w) = TcpStream::connect(a).await?.into_split();
            Ok((Box::new(r), Box::new(w)))
        }
        Target::Serial(p) => {
            use tokio_serial::SerialPortBuilderExt;
            let sp = tokio_serial::new(p, 115_200).open_native_async().map_err(io::Error::other)?;
            let (r, w) = tokio::io::split(sp);
            Ok((Box::new(r), Box::new(w)))
        }
    }
}

/// Wake the serial console (it needs a few bytes to leave its text mode) and ask the radio to stream to us.
async fn handshake(w: &mut Wr) -> io::Result<()> {
    w.write_all(&[0x94; 32]).await?;
    w.write_all(&frame(&to_radio_hello(rand_u32()))).await?;
    w.flush().await
}

struct Shared {
    label: String,
    writer: AsyncMutex<Option<Wr>>,
    peers: Mutex<Vec<String>>,
    lora: Mutex<Option<LoraConfig>>,
    lora_seen: Notify,
    me: AtomicU32,
    connected: AtomicBool,
    pacing: AtomicBool,
    budget: Mutex<Budget>,
    duty_override: Mutex<Option<f64>>,
    last_rx: Mutex<Instant>,
    sent: AtomicU64,
    heard: AtomicU64,
}

impl Shared {
    async fn write(&self, bytes: &[u8]) -> io::Result<()> {
        match self.writer.lock().await.as_mut() {
            Some(w) => w.write_all(bytes).await,
            None => Err(io::Error::new(io::ErrorKind::NotConnected, "radio disconnected")),
        }
    }
    fn modem(&self) -> Modem {
        self.lora.lock().unwrap().as_ref().map_or(radio::DEFAULT_MODEM, |c| c.modem())
    }
}

pub struct Meshtastic {
    shared: Arc<Shared>,
    rx: AsyncMutex<mpsc::Receiver<(String, Vec<u8>)>>,
    next_id: AtomicU32,
}

/// Peers are named after the radio node number: `!0a1b2c3d`.
fn peer_name(n: u32) -> String {
    format!("!{n:08x}")
}
fn peer_num(s: &str) -> Option<u32> {
    if s == "broadcast" {
        return Some(BROADCAST);
    }
    u32::from_str_radix(s.strip_prefix('!')?, 16).ok()
}

impl Meshtastic {
    /// Connect to a radio's TCP stream API, e.g. `192.168.1.50:4403`.
    pub async fn connect(addr: &str) -> io::Result<Self> {
        Self::open(Target::Tcp(addr.into())).await
    }

    /// Open a radio's USB serial port, e.g. `COM5` or `/dev/ttyUSB0` (115200 baud, same framing as TCP).
    pub async fn connect_serial(port: &str) -> io::Result<Self> {
        Self::open(Target::Serial(port.into())).await
    }

    /// Connect, and reconnect by itself whenever the link breaks.
    pub async fn open(target: Target) -> io::Result<Self> {
        let (rd, wr) = dial(&target).await?;
        let label = match &target {
            Target::Tcp(a) | Target::Serial(a) => a.clone(),
        };
        Self::start(label, rd, wr, Some(target)).await
    }

    /// Run the stream API over any byte stream (no reconnection).
    pub async fn over<R, W>(rd: R, wr: W) -> io::Result<Self>
    where
        R: AsyncRead + Send + Unpin + 'static,
        W: AsyncWrite + Send + Unpin + 'static,
    {
        Self::start("stream".into(), Box::new(rd), Box::new(wr), None).await
    }

    async fn start(label: String, rd: Rd, mut wr: Wr, target: Option<Target>) -> io::Result<Self> {
        handshake(&mut wr).await?;
        let (tx, rx) = mpsc::channel(256);
        let shared = Arc::new(Shared {
            label,
            writer: AsyncMutex::new(Some(wr)),
            peers: Default::default(),
            lora: Default::default(),
            lora_seen: Notify::new(),
            me: AtomicU32::new(0),
            connected: AtomicBool::new(true),
            pacing: AtomicBool::new(true),
            budget: Mutex::new(Budget::new(0.1)),
            duty_override: Default::default(),
            last_rx: Mutex::new(Instant::now()),
            sent: AtomicU64::new(0),
            heard: AtomicU64::new(0),
        });
        tokio::spawn(run(shared.clone(), rd, target, tx));
        tokio::spawn(heartbeat(Arc::downgrade(&shared)));
        Ok(Meshtastic { shared, rx: AsyncMutex::new(rx), next_id: AtomicU32::new(rand_u32()) })
    }

    pub fn label(&self) -> &str {
        &self.shared.label
    }

    /// The radio's LoRa settings, waiting up to `wait` for the radio to send them.
    pub async fn lora_config(&self, wait: Duration) -> Option<LoraConfig> {
        let deadline = tokio::time::Instant::now() + wait;
        loop {
            let seen = self.shared.lora_seen.notified();
            if let Some(c) = self.shared.lora.lock().unwrap().clone() {
                return Some(c);
            }
            tokio::time::timeout_at(deadline, seen).await.ok()?;
        }
    }

    /// Write new LoRa settings to the radio. It saves them and restarts; this transport then reconnects by itself.
    pub async fn write_lora(&self, c: &LoraConfig) -> io::Result<()> {
        let mut me = 0;
        for _ in 0..100 {
            me = self.shared.me.load(Ordering::Relaxed);
            if me != 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        if me == 0 {
            return Err(io::Error::other("the radio did not say its node number"));
        }
        self.shared.write(&frame(&to_radio_set_lora(me, rand_u32(), &c.raw))).await
    }

    /// Use this duty-cycle limit instead of the band's (0.0 to 1.0), e.g. 0.01 for a 1 % sub-band.
    pub fn set_duty(&self, duty: f64) {
        *self.shared.duty_override.lock().unwrap() = Some(duty);
        self.shared.budget.lock().unwrap().set_duty(duty);
    }
}

/// Read from the radio; when the link breaks, reconnect with growing pauses (1 s up to 30 s).
async fn run(shared: Arc<Shared>, mut rd: Rd, target: Option<Target>, tx: mpsc::Sender<(String, Vec<u8>)>) {
    loop {
        read_loop(&shared, &mut rd, &tx).await;
        shared.connected.store(false, Ordering::Relaxed);
        *shared.writer.lock().await = None;
        let Some(target) = &target else { return };
        let mut pause = Duration::from_secs(1);
        loop {
            if tx.is_closed() {
                return;
            }
            tokio::time::sleep(pause).await;
            if let Ok((r, mut w)) = dial(target).await {
                if handshake(&mut w).await.is_ok() {
                    rd = r;
                    *shared.writer.lock().await = Some(w);
                    shared.connected.store(true, Ordering::Relaxed);
                    break;
                }
            }
            pause = (pause * 2).min(Duration::from_secs(30));
        }
    }
}

async fn read_loop(shared: &Shared, rd: &mut Rd, tx: &mpsc::Sender<(String, Vec<u8>)>) {
    while let Ok(buf) = read_frame(rd).await {
        *shared.last_rx.lock().unwrap() = Instant::now();
        match decode_from_radio(&buf) {
            FromRadio::MyNum(n) => shared.me.store(n, Ordering::Relaxed),
            FromRadio::Lora(c) => {
                let duty = shared.duty_override.lock().unwrap().unwrap_or(c.duty());
                shared.budget.lock().unwrap().set_duty(duty);
                *shared.lora.lock().unwrap() = Some(c);
                shared.lora_seen.notify_waiters();
            }
            FromRadio::Rebooted => {
                let _ = shared.write(&frame(&to_radio_hello(rand_u32()))).await;
            }
            FromRadio::Packet { from, to, payload } => {
                let me = shared.me.load(Ordering::Relaxed);
                if from == me || !(to == BROADCAST || me == 0 || to == me) {
                    continue;
                }
                shared.heard.fetch_add(1, Ordering::Relaxed);
                let name = peer_name(from);
                {
                    let mut k = shared.peers.lock().unwrap();
                    if !k.contains(&name) {
                        k.push(name.clone());
                    }
                }
                if tx.send((name, payload)).await.is_err() {
                    return;
                }
            }
            FromRadio::Other => {}
        }
    }
}

/// Every 5 minutes: a heartbeat, or a fresh request for the radio's state if it has been silent for a long time.
async fn heartbeat(shared: Weak<Shared>) {
    loop {
        tokio::time::sleep(HEARTBEAT).await;
        let Some(s) = shared.upgrade() else { return };
        let quiet = s.last_rx.lock().unwrap().elapsed() > HEARTBEAT * 3;
        let msg = if quiet { to_radio_hello(rand_u32()) } else { to_radio_heartbeat() };
        let _ = s.write(&frame(&msg)).await;
    }
}

fn rand_u32() -> u32 {
    use rand_core::{OsRng, RngCore};
    OsRng.next_u32()
}

#[async_trait]
impl Transport for Meshtastic {
    fn name(&self) -> &str {
        "meshtastic"
    }
    fn mtu(&self) -> usize {
        MAX_PAYLOAD
    }
    async fn send(&self, peer: &str, data: &[u8]) -> io::Result<()> {
        if data.len() > MAX_PAYLOAD {
            return Err(io::Error::other("packet larger than a Meshtastic payload"));
        }
        let to = peer_num(peer).ok_or_else(|| io::Error::other("bad Meshtastic peer"))?;
        if !self.shared.connected.load(Ordering::Relaxed) {
            return Err(io::Error::new(io::ErrorKind::NotConnected, "radio disconnected"));
        }
        if self.shared.pacing.load(Ordering::Relaxed) {
            let air = self.shared.modem().packet_airtime(data.len());
            let wait = self.shared.budget.lock().unwrap().reserve(air, Instant::now());
            if !wait.is_zero() {
                tokio::time::sleep(wait).await;
            }
        }
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        self.shared.write(&frame(&to_radio_packet(to, id, data))).await?;
        self.shared.sent.fetch_add(1, Ordering::Relaxed);
        Ok(())
    }
    async fn recv(&self) -> io::Result<(String, Vec<u8>)> {
        self.rx.lock().await.recv().await.ok_or_else(|| io::Error::new(io::ErrorKind::ConnectionAborted, "radio connection closed"))
    }
    fn peers(&self) -> Vec<String> {
        self.shared.peers.lock().unwrap().clone()
    }
    /// One broadcast reaches every neighbour in radio range.
    fn flood_peers(&self) -> Vec<String> {
        vec!["broadcast".into()]
    }
    fn backlog(&self) -> Duration {
        if self.shared.pacing.load(Ordering::Relaxed) {
            self.shared.budget.lock().unwrap().backlog(Instant::now())
        } else {
            Duration::ZERO
        }
    }
    fn packet_time(&self) -> Duration {
        if self.shared.pacing.load(Ordering::Relaxed) {
            let air = self.shared.modem().packet_airtime(MAX_PAYLOAD);
            self.shared.budget.lock().unwrap().spacing(air)
        } else {
            Duration::ZERO
        }
    }
    fn set_pacing(&self, on: bool) {
        self.shared.pacing.store(on, Ordering::Relaxed);
    }
    fn info(&self) -> serde_json::Value {
        let s = &self.shared;
        let lora = s.lora.lock().unwrap().clone();
        let me = s.me.load(Ordering::Relaxed);
        let (duty, left) = {
            let mut b = s.budget.lock().unwrap();
            (b.duty(), b.left(Instant::now()))
        };
        serde_json::json!({
            "radio": s.label,
            "connected": s.connected.load(Ordering::Relaxed),
            "node": (me != 0).then(|| peer_name(me)),
            "region": lora.as_ref().and_then(|c| c.region()).map(|r| r.name),
            "preset": lora.as_ref().map(|c| c.name()),
            "freq_mhz": lora.as_ref().and_then(|c| c.freq_mhz()),
            "power_dbm": lora.as_ref().map(|c| c.tx_power),
            "airtime_ms": s.modem().packet_airtime(MAX_PAYLOAD).as_millis() as u64,
            "duty_pct": duty * 100.0,
            "budget_left_pct": (left * 100.0).round(),
            "pacing": s.pacing.load(Ordering::Relaxed),
            "sent": s.sent.load(Ordering::Relaxed),
            "heard": s.heard.load(Ordering::Relaxed),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// LoRaConfig of a typical European radio: region EU_868, preset LongFast (0, so absent), 27 dBm, tx enabled, hop 3.
    fn eu_radio() -> Vec<u8> {
        let mut b = vec![];
        put_uint(&mut b, 1, 1); // use_preset
        put_uint(&mut b, 7, 3); // region EU_868
        put_uint(&mut b, 8, 3); // hop_limit
        put_uint(&mut b, 9, 1); // tx_enabled
        put_uint(&mut b, 10, 27); // tx_power
        put_uint(&mut b, 103, 0x1234); // ignore_incoming (unknown to us, must survive)
        b
    }

    #[test]
    fn lora_settings_roundtrip_and_change_only_what_is_asked() {
        let c = LoraConfig::parse(&eu_radio());
        assert_eq!((c.region, c.tx_power, c.name()), (3, 27, "LongFast".to_string()));
        assert_eq!(c.freq_mhz(), Some(869.525));
        let slow = c.with(radio::preset("long-slow"), Some(2), Some(22)).unwrap();
        assert_eq!((slow.name(), slow.channel_num, slow.tx_power), ("LongSlow".to_string(), 2, 22));
        assert!((slow.freq_mhz().unwrap() - 869.5875).abs() < 1e-9);
        // Fields we do not know (hop limit, tx enabled, ignore list) are carried over unchanged.
        for f in [8u32, 9, 103] {
            let v = |raw: &[u8]| parse(raw).find_map(|(n, v)| if let (true, Val::Var(x)) = (n == f, v) { Some(x) } else { None });
            assert_eq!(v(&slow.raw), v(&c.raw), "field {f}");
        }
        assert!(c.with(radio::preset("short-turbo"), None, None).is_err(), "500 kHz does not fit EU_868");
        assert!(c.with(None, Some(2), None).is_err(), "LongFast has a single slot in EU_868");
        assert!(c.with(None, None, Some(30)).is_err(), "over the EU_868 power limit");
    }

    #[test]
    fn negative_power_and_lora_message_decode() {
        let mut b = eu_radio();
        put_uint(&mut b, 10, -3i64 as u64);
        assert_eq!(LoraConfig::parse(&b).tx_power, -3);
        match decode_from_radio(&from_radio_lora(&eu_radio())) {
            FromRadio::Lora(c) => assert_eq!(c.region, 3),
            other => panic!("{other:?}"),
        }
        assert_eq!(to_radio_heartbeat(), vec![0x3a, 0x00]);
    }
}
