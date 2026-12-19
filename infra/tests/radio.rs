//! Two Skein nodes talk through a fake Meshtastic radio network (a hub that speaks the stream API over TCP):
//! checks the protobuf framing, the 233-byte payload limit, compact session packets and bulk transfer over radio.
use skein::{identity::*, meshtastic::*, node::Node, transport::Transport};
use std::{sync::{atomic::{AtomicUsize, Ordering}, Arc}, time::Duration};
use tokio::{io::AsyncWriteExt, net::TcpListener, sync::broadcast};

/// Start `n` fake radios that relay every packet to the others; returns their addresses and the largest payload seen.
async fn fake_radios(n: usize) -> (Vec<String>, Arc<AtomicUsize>) {
    let (addrs, biggest, _) = fake_radios_counted(n).await;
    (addrs, biggest)
}

/// Same, also counting the packets sent on this channel. Each call is a separate channel (another frequency).
async fn fake_radios_counted(n: usize) -> (Vec<String>, Arc<AtomicUsize>, Arc<AtomicUsize>) {
    let (bus, _) = broadcast::channel::<(usize, u32, u32, Vec<u8>)>(4096);
    let (addrs, biggest, count) = (std::cell::RefCell::new(vec![]), Arc::new(AtomicUsize::new(0)), Arc::new(AtomicUsize::new(0)));
    for i in 0..n {
        let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
        addrs.borrow_mut().push(l.local_addr().unwrap().to_string());
        let (bus, biggest, count) = (bus.clone(), biggest.clone(), count.clone());
        tokio::spawn(async move {
            let (s, _) = l.accept().await.unwrap();
            let (mut rd, mut wr) = s.into_split();
            let mut sub = bus.subscribe();
            let me = 0x1000 + i as u32;
            tokio::spawn(async move {
                while let Ok((from, to, id, payload)) = sub.recv().await {
                    if from != i && (to == BROADCAST || to == me) {
                        let f = frame(&from_radio_packet(0x1000 + from as u32, to, id, &payload));
                        if wr.write_all(&f).await.is_err() {
                            return;
                        }
                    }
                }
            });
            while let Ok(buf) = read_frame(&mut rd).await {
                if let Some((to, id, payload)) = decode_to_radio_packet(&buf) {
                    biggest.fetch_max(payload.len(), Ordering::Relaxed);
                    count.fetch_add(1, Ordering::Relaxed);
                    let _ = bus.send((i, to, id, payload));
                }
            }
        });
    }
    (addrs.into_inner(), biggest, count)
}

#[test]
fn protobuf_roundtrip() {
    let payload = vec![7u8; 233];
    let from_radio = from_radio_packet(0xdead_beef, 0x1234, 9, &payload);
    assert_eq!(decode_from_radio(&from_radio), FromRadio::Packet { from: 0xdead_beef, to: 0x1234, payload: payload.clone() });
    assert_eq!(decode_to_radio_packet(&to_radio_packet(BROADCAST, 5, &payload)), Some((BROADCAST, 5, payload)));
    assert_eq!(decode_from_radio(&[0x08, 0x01]), FromRadio::Other);
}

#[tokio::test(flavor = "multi_thread")]
async fn bulk_transfer_over_meshtastic() {
    let dir = std::env::temp_dir().join(format!("skein-radio-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let data: Vec<u8> = (0..30_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
    std::fs::write(dir.join("page.bin"), &data).unwrap();

    let (addrs, biggest) = fake_radios(2).await;
    let mk = |addr: String| async move {
        let radio = Meshtastic::connect(&addr).await.unwrap();
        let n = Node::new(Identity::generate(), vec![Arc::new(radio) as Arc<dyn Transport>]);
        n.set_radio_pace(Duration::ZERO);
        n.start();
        n
    };
    let (a, b) = (mk(addrs[0].clone()).await, mk(addrs[1].clone()).await);
    b.publish(dir.clone(), "radio").await.unwrap();
    let baddr = b.id.addr();
    for _ in 0..100 {
        if a.resolve("radio") == Some(baddr) && a.route_count() >= 1 {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(a.resolve("radio"), Some(baddr), "name did not arrive over the radio");
    assert_eq!(a.fetch(baddr, "/page.bin").await.unwrap(), data);
    let max = biggest.load(Ordering::Relaxed);
    assert!(max <= MAX_PAYLOAD, "a packet of {max} bytes does not fit a Meshtastic payload");
    println!("largest radio payload: {max} bytes");
    std::fs::remove_dir_all(&dir).ok();
}

#[test]
fn silent_routes_expire() {
    use skein::{identity::Identity, packet::Announce, routing::{Link, Routes, ROUTE_TTL}};
    let (me, other) = (Identity::generate(), Identity::generate());
    let (vk, xpub, seq) = (other.vk(), other.xpub(), 1);
    let a = Announce { vk, xpub, seq, hops: 0, mtu: u16::MAX, sig: other.sign(&Announce::signed_bytes(&vk, &xpub, seq)) };
    let mut r = Routes::default();
    r.update(&a, &Link { transport: 0, peer: "x".into() }, &me.addr());
    assert_eq!(r.expire(), 0);
    for v in r.0.values_mut() {
        v.heard -= ROUTE_TTL + std::time::Duration::from_secs(1);
    }
    assert_eq!(r.expire(), 1);
    assert!(r.0.is_empty());
}

#[tokio::test]
async fn beacon_adds_a_peer_without_internet() {
    use skein::transport::{Transport, Udp};
    use std::sync::Arc;
    let a = Arc::new(Udp::bind("127.0.0.1:0".parse().unwrap(), vec![]).await.unwrap());
    let b = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let mut beacon = b"SKEINHI".to_vec();
    beacon.extend_from_slice(&[9; 8]);
    beacon.extend_from_slice(&4242u16.to_be_bytes());
    b.send_to(&beacon, a.local_addr()).await.unwrap();
    b.send_to(b"real packet", a.local_addr()).await.unwrap();
    let (_, data) = a.recv().await.unwrap(); // the beacon is swallowed, the real packet comes through
    assert_eq!(data, b"real packet");
    assert!(a.peers().contains(&"127.0.0.1:4242".to_string()));
}

/// Two radios per node, each on its own channel: one transfer is spread over both, and still arrives intact.
#[tokio::test(flavor = "multi_thread")]
async fn two_radios_share_a_transfer() {
    let dir = std::env::temp_dir().join(format!("skein-bond-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let data: Vec<u8> = (0..20_000u32).map(|i| (i.wrapping_mul(2654435761) >> 24) as u8).collect();
    std::fs::write(dir.join("page.bin"), &data).unwrap();

    let (ch1, _, sent1) = fake_radios_counted(2).await;
    let (ch2, _, sent2) = fake_radios_counted(2).await;
    let mk = |a: String, b: String| async move {
        let r1 = Meshtastic::connect(&a).await.unwrap();
        let r2 = Meshtastic::connect(&b).await.unwrap();
        let n = Node::new(Identity::generate(), vec![Arc::new(r1) as Arc<dyn Transport>, Arc::new(r2)]);
        n.set_radio_pace(Duration::ZERO);
        n.start();
        n
    };
    let (a, b) = (mk(ch1[0].clone(), ch2[0].clone()).await, mk(ch1[1].clone(), ch2[1].clone()).await);
    b.publish(dir.clone(), "bonded").await.unwrap();
    let baddr = b.id.addr();
    for _ in 0..100 {
        let both = a.status()["neighbours"][0]["links"].as_array().map_or(0, |l| l.len()) == 2;
        if a.resolve("bonded") == Some(baddr) && both {
            break;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    let (before1, before2) = (sent1.load(Ordering::Relaxed), sent2.load(Ordering::Relaxed));
    assert_eq!(a.fetch(baddr, "/page.bin").await.unwrap(), data);
    let (n1, n2) = (sent1.load(Ordering::Relaxed) - before1, sent2.load(Ordering::Relaxed) - before2);
    println!("packets on channel 1: {n1}, channel 2: {n2}");
    assert!(n1 >= 30 && n2 >= 30, "both radios must carry the transfer ({n1} / {n2})");
    std::fs::remove_dir_all(&dir).ok();
}

/// The radio drops the connection (reboot, cable pulled): the transport reconnects by itself and receives again.
#[tokio::test]
async fn radio_reconnects_by_itself() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = l.local_addr().unwrap().to_string();
    let radio = Meshtastic::connect(&addr).await.unwrap();
    let (first, _) = l.accept().await.unwrap();
    drop(first); // the radio goes away
    let (mut second, _) = tokio::time::timeout(Duration::from_secs(10), l.accept()).await.expect("no reconnection").unwrap();
    second.write_all(&frame(&from_radio_packet(0x42, BROADCAST, 1, b"hello again"))).await.unwrap();
    let (peer, data) = tokio::time::timeout(Duration::from_secs(5), radio.recv()).await.unwrap().unwrap();
    assert_eq!((peer.as_str(), data.as_slice()), ("!00000042", &b"hello again"[..]));
}

/// Airtime pacing follows the radio's own settings: a LongSlow radio is paced far slower than a LongFast one.
#[tokio::test]
async fn pacing_follows_the_radio_settings() {
    let l = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let radio = Meshtastic::connect(&l.local_addr().unwrap().to_string()).await.unwrap();
    let (mut s, _) = l.accept().await.unwrap();
    // LoRaConfig { use_preset: true, modem_preset: LONG_SLOW (1), region: EU_868 (3) }
    s.write_all(&frame(&from_radio_lora(&[0x08, 0x01, 0x10, 0x01, 0x38, 0x03]))).await.unwrap();
    let cfg = radio.lora_config(Duration::from_secs(5)).await.expect("settings");
    assert_eq!((cfg.name().as_str(), cfg.region().unwrap().name), ("LongSlow", "EU_868"));
    let t = radio.packet_time().as_secs_f64();
    assert!(t > 100.0, "a full LongSlow packet at 10 % duty cycle needs over 100 s of spacing, got {t}");
}
