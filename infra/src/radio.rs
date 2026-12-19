//! LoRa radio maths for Meshtastic radios: modem presets, time on air, frequency slots and an airtime budget that keeps a
//! radio inside the duty-cycle limit of its band. No I/O: the Meshtastic transport paces itself with [`Budget`], and
//! `skein radio` uses the rest to show the range/speed trade-off of every preset.
use std::time::{Duration, Instant};

/// A LoRa modulation.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Modem {
    /// Spreading factor, 7 to 12: each step up doubles the time on air and adds about 2.5 dB of link budget.
    pub sf: u32,
    pub bw_hz: u32,
    /// Coding rate denominator: 5 means 4/5 (least redundancy) up to 8 for 4/8.
    pub cr: u32,
}

/// Preamble length Meshtastic uses, in symbols.
const PREAMBLE: f64 = 16.0;
/// Bytes Meshtastic adds around a payload on the air: the 16-byte radio header and the `Data` protobuf framing.
pub const FRAME_OVERHEAD: usize = 24;
/// Longest LoRa frame.
pub const MAX_FRAME: usize = 255;
/// What a radio uses when nothing else is known: Meshtastic's default, LongFast.
pub const DEFAULT_MODEM: Modem = Modem { sf: 11, bw_hz: 250_000, cr: 5 };

impl Modem {
    /// Length of one symbol in seconds.
    pub fn symbol(&self) -> f64 {
        (1u64 << self.sf) as f64 / self.bw_hz as f64
    }
    /// Raw bit rate on the air (bit/s).
    pub fn bitrate(&self) -> f64 {
        self.sf as f64 * self.bw_hz as f64 / (1u64 << self.sf) as f64 * 4.0 / self.cr as f64
    }
    /// Time on air of a frame of `len` bytes (Semtech AN1200.13: explicit header, CRC on, low data rate optimisation when
    /// a symbol lasts longer than 16 ms).
    pub fn airtime(&self, len: usize) -> Duration {
        let (ts, sf) = (self.symbol(), self.sf as f64);
        let de = if ts > 0.016 { 2.0 } else { 0.0 };
        let payload = ((8.0 * len as f64 - 4.0 * sf + 44.0) / (4.0 * (sf - de))).ceil().max(0.0) * self.cr as f64;
        Duration::from_secs_f64((PREAMBLE + 4.25 + 8.0 + payload) * ts)
    }
    /// Time on air of a Meshtastic packet carrying `payload` bytes of application data.
    pub fn packet_airtime(&self, payload: usize) -> Duration {
        self.airtime((payload + FRAME_OVERHEAD).min(MAX_FRAME))
    }
}

/// A Meshtastic modem preset.
pub struct Preset {
    /// Meshtastic `ModemPreset` number.
    pub id: u64,
    /// Name on the command line.
    pub key: &'static str,
    pub label: &'static str,
    pub modem: Modem,
    /// Receiver sensitivity (dBm): Meshtastic's published link budget minus its 22 dBm reference power.
    pub sens_dbm: f64,
}

/// From the fastest (shortest range) to the slowest (longest range).
pub const PRESETS: &[Preset] = &[
    Preset { id: 8, key: "short-turbo", label: "ShortTurbo", modem: Modem { sf: 7, bw_hz: 500_000, cr: 5 }, sens_dbm: -118.0 },
    Preset { id: 6, key: "short-fast", label: "ShortFast", modem: Modem { sf: 7, bw_hz: 250_000, cr: 5 }, sens_dbm: -121.0 },
    Preset { id: 5, key: "short-slow", label: "ShortSlow", modem: Modem { sf: 8, bw_hz: 250_000, cr: 5 }, sens_dbm: -123.5 },
    Preset { id: 4, key: "medium-fast", label: "MediumFast", modem: Modem { sf: 9, bw_hz: 250_000, cr: 5 }, sens_dbm: -126.0 },
    Preset { id: 3, key: "medium-slow", label: "MediumSlow", modem: Modem { sf: 10, bw_hz: 250_000, cr: 5 }, sens_dbm: -128.5 },
    Preset { id: 0, key: "long-fast", label: "LongFast", modem: Modem { sf: 11, bw_hz: 250_000, cr: 5 }, sens_dbm: -131.0 },
    Preset { id: 7, key: "long-moderate", label: "LongModerate", modem: Modem { sf: 11, bw_hz: 125_000, cr: 8 }, sens_dbm: -134.0 },
    Preset { id: 1, key: "long-slow", label: "LongSlow", modem: Modem { sf: 12, bw_hz: 125_000, cr: 8 }, sens_dbm: -136.5 },
];

pub fn preset(key: &str) -> Option<&'static Preset> {
    let key = key.to_ascii_lowercase().replace(['_', ' '], "-");
    PRESETS.iter().find(|p| p.key == key || p.label.to_ascii_lowercase() == key.replace('-', ""))
}
pub fn preset_by_id(id: u64) -> Option<&'static Preset> {
    PRESETS.iter().find(|p| p.id == id)
}

/// Extra reach from `db` more link budget, in open terrain (free-space loss grows by 6 dB per doubling of distance).
pub fn range_factor(db: f64) -> f64 {
    10f64.powf(db / 20.0)
}

/// A Meshtastic region: the band a radio may use, its duty-cycle limit and its power limit.
pub struct Region {
    /// Meshtastic `RegionCode` number.
    pub id: u64,
    pub name: &'static str,
    pub start_mhz: f64,
    pub end_mhz: f64,
    /// Share of each hour the radio may transmit (1.0 = no limit).
    pub duty: f64,
    pub max_dbm: i32,
}

/// EU_868 is the 869.40–869.65 MHz sub-band: 500 mW ERP and a 10 % duty cycle, the most generous of the 868 MHz band.
pub const REGIONS: &[Region] = &[
    Region { id: 1, name: "US", start_mhz: 902.0, end_mhz: 928.0, duty: 1.0, max_dbm: 30 },
    Region { id: 2, name: "EU_433", start_mhz: 433.0, end_mhz: 434.0, duty: 0.1, max_dbm: 12 },
    Region { id: 3, name: "EU_868", start_mhz: 869.4, end_mhz: 869.65, duty: 0.1, max_dbm: 27 },
    Region { id: 6, name: "ANZ", start_mhz: 915.0, end_mhz: 928.0, duty: 1.0, max_dbm: 30 },
];

pub fn region(id: u64) -> Option<&'static Region> {
    REGIONS.iter().find(|r| r.id == id)
}

impl Region {
    /// How many separate frequencies ("slots") of this bandwidth fit in the band.
    pub fn slots(&self, bw_hz: u32) -> u32 {
        ((self.end_mhz - self.start_mhz) * 1e6 / bw_hz as f64 + 1e-6).floor() as u32
    }
    /// Centre frequency (MHz) of slot `n`, counted from 1 like Meshtastic's `channel_num`.
    pub fn slot_mhz(&self, bw_hz: u32, n: u32) -> f64 {
        self.start_mhz + bw_hz as f64 / 2e6 + n.saturating_sub(1) as f64 * bw_hz as f64 / 1e6
    }
}

/// Airtime budget under a duty-cycle limit. A token bucket refilled at 85 % of the allowed rate and holding at most 10 % of
/// an hour's allowance, so that no one-hour window goes over the limit. Packets are also spaced so they never overlap on the
/// air, with a margin for the radio's own listen-before-talk delay.
pub struct Budget {
    duty: f64,
    /// Seconds of airtime available (negative: borrowed by the last packet).
    tokens: f64,
    at: Instant,
    busy_until: Instant,
}

impl Budget {
    pub fn new(duty: f64) -> Self {
        let (duty, now) = (duty.clamp(0.001, 1.0), Instant::now());
        Budget { duty, tokens: duty * 360.0, at: now, busy_until: now }
    }
    pub fn duty(&self) -> f64 {
        self.duty
    }
    pub fn set_duty(&mut self, duty: f64) {
        self.duty = duty.clamp(0.001, 1.0);
        self.tokens = self.tokens.min(self.cap());
    }
    fn rate(&self) -> f64 {
        self.duty * 0.85
    }
    fn cap(&self) -> f64 {
        self.duty * 360.0
    }
    fn refill(&mut self, now: Instant) {
        let dt = now.saturating_duration_since(self.at).as_secs_f64();
        if now > self.at {
            self.at = now;
        }
        self.tokens = (self.tokens + dt * self.rate()).min(self.cap());
    }
    fn wait_for(&mut self, need: f64, now: Instant) -> Duration {
        self.refill(now);
        let credit = if self.duty >= 1.0 || self.tokens >= need { 0.0 } else { (need - self.tokens) / self.rate() };
        let busy = self.busy_until.saturating_duration_since(now).as_secs_f64();
        Duration::from_secs_f64(credit.max(busy))
    }
    /// How long a packet handed over at `now` would wait.
    pub fn backlog(&mut self, now: Instant) -> Duration {
        self.wait_for(0.0, now)
    }
    /// Book `air` of airtime for a packet handed over at `now`; returns how long to wait before sending it.
    pub fn reserve(&mut self, air: Duration, now: Instant) -> Duration {
        let a = air.as_secs_f64();
        let wait = self.wait_for(a.min(self.cap()), now);
        if self.duty < 1.0 {
            self.tokens -= a;
        }
        self.busy_until = now + wait + guard(air);
        wait
    }
    /// Time per packet once the budget is spent (steady state).
    pub fn spacing(&self, air: Duration) -> Duration {
        let gap = guard(air);
        if self.duty >= 1.0 {
            gap
        } else {
            gap.max(Duration::from_secs_f64(air.as_secs_f64() / self.rate()))
        }
    }
    /// Share of the airtime allowance left right now (1.0 = full).
    pub fn left(&mut self, now: Instant) -> f64 {
        self.refill(now);
        (self.tokens / self.cap()).clamp(0.0, 1.0)
    }
}

/// A packet occupies the air for `air`, then the radio waits a random back-off before the next one.
fn guard(air: Duration) -> Duration {
    air + air / 10 + Duration::from_millis(300)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn time_on_air_matches_known_values() {
        // A full Meshtastic packet on LongFast lasts about 2.2 s, on LongSlow about 14 s.
        let lf = preset("long-fast").unwrap().modem.packet_airtime(233).as_secs_f64();
        assert!((lf - 2.157).abs() < 0.01, "LongFast {lf}");
        let ls = preset("LongSlow").unwrap().modem.packet_airtime(233).as_secs_f64();
        assert!((13.5..15.0).contains(&ls), "LongSlow {ls}");
        assert!((DEFAULT_MODEM.bitrate() - 1074.0).abs() < 1.0);
    }

    #[test]
    fn eu868_slots() {
        let eu = region(3).unwrap();
        assert_eq!(eu.slots(250_000), 1);
        assert!((eu.slot_mhz(250_000, 1) - 869.525).abs() < 1e-9);
        assert_eq!(eu.slots(125_000), 2);
        assert_eq!(eu.slots(500_000), 0, "ShortTurbo does not fit EU_868");
        assert_eq!(region(2).unwrap().slots(250_000), 4);
    }

    #[test]
    fn budget_never_exceeds_the_duty_cycle() {
        for (duty, air) in [(0.1, 2.157), (0.1, 14.2), (1.0, 2.157)] {
            let mut b = Budget::new(duty);
            let (start, air) = (Instant::now(), Duration::from_secs_f64(air));
            let mut t = start;
            let mut sends = vec![];
            while t < start + Duration::from_secs(4 * 3600) {
                t += b.reserve(air, t);
                sends.push(t);
                t += Duration::from_millis(1);
            }
            // Airtime in every one-hour window that starts at a packet.
            for (i, s) in sends.iter().enumerate() {
                let n = sends[i..].iter().take_while(|x| **x < *s + Duration::from_secs(3600)).count();
                assert!(n as f64 * air.as_secs_f64() <= 3600.0 * duty + 1e-6, "duty {duty}: {n} packets in an hour");
            }
            let first_hour = sends.iter().filter(|x| **x < start + Duration::from_secs(3600)).count() as f64 * air.as_secs_f64();
            assert!(first_hour >= 3600.0 * duty * 0.75, "duty {duty}: only {first_hour} s used");
        }
    }
}
