//! Distance-vector routing learned from signed announcements, with sequence numbers (loop-free, like DSDV).
use crate::identity::{addr_of, verify, Addr};
use crate::packet::Announce;
use std::collections::HashMap;
use std::time::{Duration, Instant};

/// A route not refreshed for this long is dropped (announcements are sent every 30 s on fast links). Routes learned over a
/// radio live longer, because radio announcements are rarer.
pub const ROUTE_TTL: Duration = Duration::from_secs(150);

/// A way to reach a neighbour: which transport, and the peer's address on it.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct Link {
    pub transport: usize,
    pub peer: String,
}

#[derive(Clone, Debug)]
pub struct Route {
    pub link: Link,
    pub hops: u8,
    pub seq: u64,
    pub vk: [u8; 32],
    pub xpub: [u8; 32],
    pub sig: Vec<u8>,
    pub heard: Instant,
    pub ttl: Duration,
    /// Path MTU beyond the first hop (see [`Announce::mtu`]).
    pub mtu: u16,
}

/// What an announcement did to the table.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Nothing new (an old or duplicate announcement).
    None,
    /// Same path, newer sequence number: the node is still alive.
    Refresh,
    /// A new node, or a different or shorter path.
    Path,
}

#[derive(Default)]
pub struct Routes(pub HashMap<Addr, Route>);

impl Routes {
    /// Handle an announcement heard on `link`. Returns the announced address if the table changed (so it must be forwarded).
    pub fn update(&mut self, a: &Announce, link: &Link, me: &Addr) -> Option<Addr> {
        let addr = addr_of(&a.vk);
        if addr == *me || !verify(&a.vk, &Announce::signed_bytes(&a.vk, &a.xpub, a.seq), &a.sig) {
            return None;
        }
        (self.update_verified(a, link, ROUTE_TTL, usize::MAX) != Change::None).then_some(addr)
    }

    /// Same as `update` for an announcement whose signature was already checked. A new node is refused once the table
    /// holds `max` routes.
    pub fn update_verified(&mut self, a: &Announce, link: &Link, ttl: Duration, max: usize) -> Change {
        let addr = addr_of(&a.vk);
        let (hops, full) = (a.hops.saturating_add(1), self.0.len() >= max);
        let change = match self.0.get_mut(&addr) {
            None if full => return Change::None,
            None => Change::Path,
            Some(r) if a.seq > r.seq => {
                if r.link == *link && r.hops == hops {
                    Change::Refresh
                } else {
                    Change::Path
                }
            }
            Some(r) if a.seq == r.seq && hops < r.hops => Change::Path,
            Some(r) => {
                // Same announcement arriving again over the current link: the route is still alive.
                if r.seq == a.seq && r.link == *link {
                    r.heard = Instant::now();
                }
                return Change::None;
            }
        };
        let route = Route { link: link.clone(), hops, seq: a.seq, vk: a.vk, xpub: a.xpub, sig: a.sig.clone(), heard: Instant::now(), ttl, mtu: a.mtu };
        self.0.insert(addr, route);
        change
    }

    /// Drop routes that have gone silent. Returns how many were removed.
    pub fn expire(&mut self) -> usize {
        let before = self.0.len();
        self.0.retain(|_, r| r.heard.elapsed() < r.ttl);
        before - self.0.len()
    }
}
