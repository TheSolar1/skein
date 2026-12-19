//! A transport moves opaque datagrams between neighbours. UDP is implemented here; radio adapters plug in the same way.
use async_trait::async_trait;
use std::{
    io,
    net::SocketAddr,
    sync::Mutex,
    time::{Duration, Instant},
};
use tokio::net::UdpSocket;

#[async_trait]
pub trait Transport: Send + Sync {
    fn name(&self) -> &str;
    /// Largest datagram this link carries (UDP ~1200 bytes; LoRa/Meshtastic ~230).
    fn mtu(&self) -> usize;
    async fn send(&self, peer: &str, data: &[u8]) -> io::Result<()>;
    async fn recv(&self) -> io::Result<(String, Vec<u8>)>;
    /// Neighbours we know about.
    fn peers(&self) -> Vec<String>;
    /// Where a flooded packet is sent. A broadcast medium (radio) sends once to everyone instead of once per neighbour.
    fn flood_peers(&self) -> Vec<String> {
        self.peers()
    }
    /// How long a packet handed over now would wait before it goes out (a radio spending its duty cycle). Lets the node
    /// spread traffic over several radios.
    fn backlog(&self) -> Duration {
        Duration::ZERO
    }
    /// Typical time per full packet in a long transfer (zero on fast links).
    fn packet_time(&self) -> Duration {
        Duration::ZERO
    }
    /// Turn airtime pacing on or off (the tests run fake radios at full speed).
    fn set_pacing(&self, _on: bool) {}
    /// Details for the node panel.
    fn info(&self) -> serde_json::Value {
        serde_json::Value::Null
    }
}

struct Peer {
    addr: String,
    /// Given on the command line: kept even when silent.
    configured: bool,
    heard: Instant,
}

pub struct Udp {
    sock: UdpSocket,
    peers: Mutex<Vec<Peer>>,
    /// Random id put in our beacons so we ignore our own broadcast.
    beacon_id: [u8; 8],
}

/// Local-network discovery needs no internet and no setup: every few seconds a node broadcasts `SKEINHI` + id + its port,
/// and whoever hears it adds the sender as a peer.
const BEACON: &[u8; 7] = b"SKEINHI";
pub const DISCOVERY_PORT: u16 = 7777;
/// A learned peer silent for this long is forgotten (every node announces itself every 30 s).
const PEER_SILENCE: Duration = Duration::from_secs(600);
/// Beacons are not authenticated: cap how many peers anyone on the network can make us talk to.
const MAX_PEERS: usize = 256;

impl Udp {
    pub async fn bind(listen: SocketAddr, peers: Vec<String>) -> io::Result<Self> {
        let mut beacon_id = [0u8; 8];
        rand_core::RngCore::fill_bytes(&mut rand_core::OsRng, &mut beacon_id);
        let now = Instant::now();
        let peers = peers.into_iter().map(|addr| Peer { addr, configured: true, heard: now }).collect();
        Ok(Udp { sock: UdpSocket::bind(listen).await?, peers: Mutex::new(peers), beacon_id })
    }
    /// Start announcing ourselves to the local network (Wi-Fi, Ethernet, a hotspot) with no internet needed.
    pub fn discover(self: &std::sync::Arc<Self>) {
        let me = self.clone();
        tokio::spawn(async move {
            let _ = me.sock.set_broadcast(true);
            let mut msg = BEACON.to_vec();
            msg.extend_from_slice(&me.beacon_id);
            msg.extend_from_slice(&me.local_addr().port().to_be_bytes());
            loop {
                let _ = me.sock.send_to(&msg, ("255.255.255.255", DISCOVERY_PORT)).await;
                tokio::time::sleep(Duration::from_secs(5)).await;
            }
        });
    }
    pub fn local_addr(&self) -> SocketAddr {
        self.sock.local_addr().expect("bound socket")
    }
    /// Remember (or refresh) a peer that talked to us.
    fn learn(&self, addr: String) {
        let mut p = self.peers.lock().unwrap();
        p.retain(|x| x.configured || x.heard.elapsed() < PEER_SILENCE);
        match p.iter().position(|x| x.addr == addr) {
            Some(i) => p[i].heard = Instant::now(),
            None if p.len() < MAX_PEERS => p.push(Peer { addr, configured: false, heard: Instant::now() }),
            None => {}
        }
    }
}

#[async_trait]
impl Transport for Udp {
    fn name(&self) -> &str {
        "udp"
    }
    fn mtu(&self) -> usize {
        1200
    }
    async fn send(&self, peer: &str, data: &[u8]) -> io::Result<()> {
        let addr = tokio::net::lookup_host(peer).await?.next().ok_or_else(|| io::Error::other("unresolvable peer"))?;
        self.sock.send_to(data, addr).await.map(|_| ())
    }
    async fn recv(&self) -> io::Result<(String, Vec<u8>)> {
        let mut buf = vec![0u8; 2048];
        loop {
            let (n, from) = match self.sock.recv_from(&mut buf).await {
                Ok(x) => x,
                // Windows reports "port unreachable" from an earlier send as an error on the next receive: not fatal.
                Err(e) if matches!(e.kind(), io::ErrorKind::ConnectionReset | io::ErrorKind::ConnectionRefused) => continue,
                Err(e) => return Err(e),
            };
            if n == BEACON.len() + 10 && buf.starts_with(BEACON) {
                if buf[7..15] != self.beacon_id {
                    let port = u16::from_be_bytes([buf[15], buf[16]]);
                    self.learn(SocketAddr::new(from.ip(), port).to_string());
                }
                continue;
            }
            // Learn peers that talk to us, so nodes behind NAT or without a configured peer list still get announcements.
            let from = from.to_string();
            self.learn(from.clone());
            return Ok((from, buf[..n].to_vec()));
        }
    }
    fn peers(&self) -> Vec<String> {
        self.peers.lock().unwrap().iter().map(|p| p.addr.clone()).collect()
    }
}
