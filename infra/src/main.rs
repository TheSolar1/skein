use skein::{
    gateway,
    identity::{fmt_addr, hex_addr, Identity},
    meshtastic::{LoraConfig, Meshtastic, Target, MAX_PAYLOAD},
    node::{Node, ANNOUNCE_RADIO},
    radio::{self, PRESETS},
    transport::{Transport, Udp},
};
use std::{path::PathBuf, sync::Arc, time::Duration};

const USAGE: &str = "\
skein run   [--listen 0.0.0.0:7777] [--peer HOST:PORT]... [--site DIR --name NAME]
            [--mesh RADIO-HOST:4403]... [--serial COM5]... [--duty PERCENT] [--radio-announce SECONDS]
            [--gateway 127.0.0.1:8080] [--key skein.key] [--no-discover]
    Several --mesh/--serial radios, each on its own frequency, are used together: their speeds add up.
skein radio (--mesh RADIO-HOST:4403 | --serial COM5) [--preset NAME] [--slot N] [--power DBM] [--apply]
    Shows the radio's LoRa settings and the range and speed of every preset. Changes them only with --apply.
skein addr  [--key skein.key]";

#[derive(Default)]
struct Args {
    listen: Option<String>,
    gateway: Option<String>,
    key: Option<PathBuf>,
    peers: Vec<String>,
    site: Option<PathBuf>,
    name: Option<String>,
    mesh: Vec<String>,
    serial: Vec<String>,
    duty: Option<f64>,
    radio_announce: Option<u64>,
    no_discover: bool,
    preset: Option<String>,
    slot: Option<u32>,
    power: Option<i32>,
    apply: bool,
}

fn fail(msg: impl std::fmt::Display) -> ! {
    eprintln!("error: {msg}");
    std::process::exit(1)
}

fn parse_args(mut it: impl Iterator<Item = String>) -> Args {
    let mut a = Args::default();
    while let Some(flag) = it.next() {
        match flag.as_str() {
            "--no-discover" => a.no_discover = true,
            "--apply" => a.apply = true,
            "-h" | "--help" => {
                println!("{USAGE}");
                std::process::exit(0)
            }
            _ => {
                const WITH_VALUE: [&str; 13] = ["--listen", "--peer", "--site", "--name", "--mesh", "--serial", "--gateway", "--key", "--duty", "--radio-announce", "--preset", "--slot", "--power"];
                if !WITH_VALUE.contains(&flag.as_str()) {
                    fail(format!("unknown option {flag}\n\n{USAGE}"));
                }
                let Some(v) = it.next() else { fail(format!("{flag} needs a value\n\n{USAGE}")) };
                let num = |what: &str| -> f64 { v.parse().unwrap_or_else(|_| fail(format!("{flag}: {what} expected, got {v:?}"))) };
                match flag.as_str() {
                    "--listen" => a.listen = Some(v),
                    "--peer" => a.peers.push(v),
                    "--site" => a.site = Some(v.into()),
                    "--name" => a.name = Some(v),
                    "--mesh" => a.mesh.push(v),
                    "--serial" => a.serial.push(v),
                    "--gateway" => a.gateway = Some(v),
                    "--key" => a.key = Some(v.into()),
                    "--duty" => a.duty = Some(num("a percentage")),
                    "--radio-announce" => a.radio_announce = Some(num("seconds") as u64),
                    "--preset" => a.preset = Some(v),
                    "--slot" => a.slot = Some(num("a slot number") as u32),
                    "--power" => a.power = Some(num("dBm") as i32),
                    _ => fail(format!("unknown option {flag}\n\n{USAGE}")),
                }
            }
        }
    }
    a
}

#[tokio::main]
async fn main() {
    let mut args = std::env::args().skip(1);
    let cmd = args.next().unwrap_or_default();
    let a = parse_args(args);
    let key = a.key.clone().unwrap_or_else(|| PathBuf::from("skein.key"));
    match cmd.as_str() {
        "addr" => println!("{}", fmt_addr(&load_key(&key).addr())),
        "run" => run(a, key).await,
        "radio" => radio_cmd(a).await,
        "-h" | "--help" | "help" => println!("{USAGE}"),
        _ => fail(format!("unknown command {cmd:?}\n\n{USAGE}")),
    }
}

fn load_key(key: &PathBuf) -> Identity {
    Identity::load_or_create(key).unwrap_or_else(|e| fail(format!("cannot use the key file {}: {e}", key.display())))
}

async fn open_radio(t: Target, duty: Option<f64>) -> Meshtastic {
    let what = match &t {
        Target::Tcp(a) => format!("the Meshtastic radio at {a}"),
        Target::Serial(p) => format!("the serial port {p}"),
    };
    let r = Meshtastic::open(t).await.unwrap_or_else(|e| fail(format!("cannot reach {what}: {e}")));
    if let Some(d) = duty {
        r.set_duty((d / 100.0).clamp(0.001, 1.0));
    }
    r
}

async fn run(a: Args, key: PathBuf) {
    let id = load_key(&key);
    let listen = a.listen.unwrap_or_else(|| "0.0.0.0:7777".into());
    let gw = a.gateway.unwrap_or_else(|| "127.0.0.1:8080".into());
    let listen_addr = listen.parse().unwrap_or_else(|_| fail(format!("--listen {listen}: expected IP:PORT")));
    let gw_addr = gw.parse().unwrap_or_else(|_| fail(format!("--gateway {gw}: expected IP:PORT")));
    let udp = Udp::bind(listen_addr, a.peers).await.unwrap_or_else(|e| {
        fail(format!("cannot listen on UDP {listen}: {e}\n(is another skein running? use another port: --listen 0.0.0.0:7778)"))
    });
    let udp = Arc::new(udp);
    if !a.no_discover {
        udp.discover();
    }
    let mut transports = vec![udp as Arc<dyn Transport>];
    let targets = a.mesh.into_iter().map(Target::Tcp).chain(a.serial.into_iter().map(Target::Serial));
    for t in targets {
        transports.push(Arc::new(open_radio(t, a.duty).await));
    }
    let radios = transports.len() - 1;

    let node = Node::new(id, transports.clone());
    let state = key.with_extension("counter");
    if let Err(e) = node.set_state_file(&state) {
        eprintln!("warning: cannot keep the counter file {}: {e}", state.display());
    }
    node.protect(&key);
    node.protect(&state);
    node.set_radio_announce(a.radio_announce.map_or(ANNOUNCE_RADIO, Duration::from_secs));
    node.start();

    let addr = node.id.addr();
    println!("Skein node {}", fmt_addr(&addr));
    println!("  links: UDP {listen}{}", if a.no_discover { "" } else { " (finds other nodes on this network by itself, no internet needed)" });
    for t in &transports[1..] {
        let i = t.info();
        println!("  radio {} connected", i["radio"].as_str().unwrap_or("?"));
    }
    if radios > 1 {
        println!("  {radios} radios: traffic to a neighbour heard on several of them is spread over all of them");
    }
    let port = gw_addr_port(&gw);
    if let (Some(dir), Some(name)) = (a.site, a.name.as_deref()) {
        if dir.canonicalize().ok().zip(key.canonicalize().ok()).is_some_and(|(d, k)| k.starts_with(d)) {
            println!("  note: {} is inside the shared folder; it is never served, but keeping it elsewhere is safer", key.display());
        }
        match node.publish(dir, name).await {
            Ok(()) => println!("  publishing http://{name}.skein.localhost:{port}/"),
            Err(e) => fail(e),
        }
    }
    println!("  node panel  http://localhost:{port}/");
    println!("  open a site http://NAME.skein.localhost:{port}/   (this node: http://{}.skein.localhost:{port}/)", hex_addr(&addr));
    if let Err(e) = gateway::serve(node, gw_addr).await {
        fail(format!("cannot open the gateway on {gw}: {e}\n(port in use? try --gateway 127.0.0.1:8081)"));
    }
}

fn gw_addr_port(gw: &str) -> &str {
    gw.rsplit(':').next().unwrap_or("8080")
}

/// `skein radio`: show the radio's LoRa settings, what each preset would give, and change them with `--apply`.
async fn radio_cmd(a: Args) {
    let target = match (a.mesh.first(), a.serial.first()) {
        (Some(m), None) => Target::Tcp(m.clone()),
        (None, Some(s)) => Target::Serial(s.clone()),
        _ => fail(format!("give one radio: --mesh HOST:4403 or --serial COM5\n\n{USAGE}")),
    };
    let r = open_radio(target, None).await;
    let Some(cfg) = r.lora_config(Duration::from_secs(15)).await else {
        fail("the radio did not send its LoRa settings within 15 s (is it a Meshtastic radio with the serial or TCP API on?)")
    };
    println!("{}", describe(r.label(), &cfg));
    let power = if cfg.tx_power > 0 { cfg.tx_power as f64 } else { cfg.region().map_or(22, |r| r.max_dbm.min(22)) as f64 };
    let cur = cfg.preset().map_or(-131.0, |p| p.sens_dbm);
    println!("\nPresets (range against speed). Every radio that must hear this one needs the same preset and slot.");
    println!("  {:<14} {:>12} {:>9} {:>9} {:>8} {:>10} {:>14}", "preset", "modulation", "budget", "vs now", "range", "speed", "1 packet/air");
    for p in PRESETS {
        let fits = cfg.region().is_none_or(|r| r.slots(p.modem.bw_hz) > 0);
        let gain = cur - p.sens_dbm;
        println!(
            "  {:<14} {:>12} {:>6.1} dB {:>+6.1} dB {:>7.1}× {:>6.2} kb/s {:>12.1} s{}",
            p.key,
            format!("SF{} {}k", p.modem.sf, p.modem.bw_hz / 1000),
            power - p.sens_dbm,
            gain,
            radio::range_factor(gain),
            p.modem.bitrate() / 1000.0,
            p.modem.packet_airtime(MAX_PAYLOAD).as_secs_f64(),
            if fits { "" } else { "   (too wide for this band)" },
        );
    }
    println!("  range: in open terrain, compared with the current preset; hills and buildings reduce it.");
    if let Some(reg) = cfg.region() {
        if reg.duty < 1.0 {
            println!("  {}: {}% duty cycle, so a radio sends at most {:.0} s per hour; Skein spreads its packets to stay under it.", reg.name, reg.duty * 100.0, reg.duty * 3600.0);
        }
        println!("  More speed without losing range: a second radio on another slot (or a 433 MHz one) next to this one; run both with --serial A --serial B.");
    }
    if a.preset.is_none() && a.slot.is_none() && a.power.is_none() {
        return;
    }
    let preset = a.preset.as_deref().map(|k| radio::preset(k).unwrap_or_else(|| fail(format!("unknown preset {k:?}: {}", PRESETS.iter().map(|p| p.key).collect::<Vec<_>>().join(", ")))));
    let new = cfg.with(preset, a.slot, a.power).unwrap_or_else(|e| fail(e));
    println!("\nNew settings:\n{}", describe(r.label(), &new));
    if !a.apply {
        println!("Nothing written yet: add --apply to write these settings to the radio.");
        return;
    }
    r.write_lora(&new).await.unwrap_or_else(|e| fail(format!("could not write to the radio: {e}")));
    println!("Written. The radio saves the settings and restarts in a few seconds.");
    tokio::time::sleep(Duration::from_secs(2)).await;
}

fn describe(label: &str, c: &LoraConfig) -> String {
    let m = c.modem();
    let freq = c.freq_mhz().map_or("slot picked from the channel name".into(), |f| format!("{f:.4} MHz"));
    let slot = match (c.region(), c.channel_num) {
        (Some(r), 0) => format!("auto, {} possible", r.slots(m.bw_hz)),
        (Some(r), n) => format!("{n} of {}", r.slots(m.bw_hz)),
        (None, n) => n.to_string(),
    };
    let air = m.packet_airtime(MAX_PAYLOAD);
    let duty = c.duty();
    format!(
        "radio {label}: {} · {} (SF{}, {} kHz, 4/{}) · slot {slot} · {freq} · power {}\n  a full packet ({MAX_PAYLOAD} bytes) takes {:.2} s on the air; {:.0} bit/s on the air, about {:.0} bit/s sustained with the {}% duty cycle",
        c.region().map_or("region not set", |r| r.name),
        c.name(),
        m.sf,
        m.bw_hz as f64 / 1000.0,
        m.cr,
        if c.tx_power > 0 { format!("{} dBm", c.tx_power) } else { "the most allowed".into() },
        air.as_secs_f64(),
        m.bitrate(),
        m.bitrate() * duty * 0.85,
        (duty * 100.0).round(),
    )
}
