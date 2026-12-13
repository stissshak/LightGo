//! Echo server + client in one process, over real UDP on 127.0.0.1, with the network
//! simulator making loopback behave like a mediocre internet connection.
//!
//! ```text
//! cargo run -p lg_net --example echo                 # 5 s, default bad network
//! cargo run -p lg_net --example echo -- 10           # 10 s
//! LIGHTGO_NETSIM="latency=30,loss=20" cargo run -p lg_net --example echo
//! ```
//!
//! The simulator is applied to the client's socket in both directions, so with the default
//! `latency=80,jitter=10,loss=5` the round trip is ~160 ms plus up to two 64 Hz ticks.
//!
//! Every tick the client sends an unreliable "input" (newest-wins data) and every 8th
//! tick a reliable "event". The server echoes each message back on the same channel.

use std::time::{Duration, Instant};

use lg_net::transport::*;

const TICK: Duration = Duration::from_micros(15_625); // 64 Hz

fn main() {
    let seconds: u64 = std::env::args()
        .nth(1)
        .and_then(|s| s.parse().ok())
        .unwrap_or(5);
    let sim = SimConfig::from_env()
        .or_else(|| SimConfig::parse("latency=80,jitter=10,loss=5,seed=1"))
        .expect("default sim config parses");
    println!(
        "simulating (each direction): latency {:?} +- {:?}, loss {:.0}%, dup {:.0}%, reorder {:.0}%",
        sim.outgoing.latency,
        sim.outgoing.jitter,
        sim.outgoing.loss * 100.0,
        sim.outgoing.duplicate * 100.0,
        sim.outgoing.reorder * 100.0
    );

    let mut server =
        Server::bind("127.0.0.1:0".parse().unwrap(), ServerConfig::default()).expect("bind server");
    let server_addr = server.local_addr().unwrap();
    let client_cfg = ClientConfig {
        sim: Some(sim),
        ..Default::default()
    };
    let mut client = Client::connect(server_addr, client_cfg).expect("bind client");
    println!(
        "server on {server_addr}, client on {}",
        client.local_addr().unwrap()
    );

    let start = Instant::now();
    let end = start + Duration::from_secs(seconds);
    let mut next_tick = start;
    let mut next_report = start + Duration::from_secs(1);
    let mut tick: u32 = 0;

    let (mut unrel_sent, mut unrel_back) = (0u32, 0u32);
    let (mut rel_sent, mut rel_back) = (0u32, 0u32);
    let mut rel_in_order = true;
    let mut acked_tickets = 0usize;
    let mut connected_at = None;

    while Instant::now() < end {
        let now = Instant::now();

        // --- server ---
        server.update(now);
        while let Some(ev) = server.receive() {
            match ev {
                ServerEvent::Connected(id) => println!("[server] {id:?} connected"),
                ServerEvent::Disconnected(id, why) => println!("[server] {id:?} left: {why:?}"),
                ServerEvent::Message(id, ch, bytes) => {
                    if let Err(e) = server.send(id, ch, &bytes) {
                        println!("[server] echo failed: {e}");
                    }
                }
            }
        }
        server.flush(now);

        // --- client ---
        client.update(now);
        while let Some(ev) = client.receive() {
            match ev {
                ClientEvent::Connected(id) => {
                    connected_at = Some(now);
                    println!("[client] connected as {id:?} after {:?}", now - start);
                }
                ClientEvent::Disconnected(why) => println!("[client] disconnected: {why:?}"),
                ClientEvent::Message(Channel::Unreliable, _) => unrel_back += 1,
                ClientEvent::Message(Channel::Reliable, bytes) => {
                    let n = u32::from_le_bytes(bytes[..4].try_into().unwrap());
                    rel_in_order &= n == rel_back;
                    rel_back += 1;
                }
            }
        }
        if client.is_connected() {
            client
                .send(Channel::Unreliable, &tick.to_le_bytes())
                .unwrap();
            unrel_sent += 1;
            if tick.is_multiple_of(8) {
                client
                    .send(Channel::Reliable, &rel_sent.to_le_bytes())
                    .unwrap();
                rel_sent += 1;
            }
            acked_tickets += client.drain_acked().count();
        }
        client.flush(now);

        if now >= next_report {
            next_report += Duration::from_secs(1);
            if let Some(s) = client.stats() {
                println!(
                    "[client] rtt {:6.1} ms (+-{:5.1})  loss {:4.1}%  sent {:5} pkts / {:6} B  resends {:3}",
                    s.rtt.as_secs_f64() * 1000.0,
                    s.rtt_variance.as_secs_f64() * 1000.0,
                    s.packet_loss * 100.0,
                    s.packets_sent,
                    s.bytes_sent,
                    s.reliable_resends,
                );
            }
        }

        tick += 1;
        next_tick += TICK;
        if let Some(d) = next_tick.checked_duration_since(Instant::now()) {
            std::thread::sleep(d);
        }
    }

    // Stop sending, and give echoes still in flight (~2 x latency) time to land.
    let drain_until = Instant::now() + Duration::from_millis(1000);
    while Instant::now() < drain_until {
        let now = Instant::now();
        server.update(now);
        while let Some(ev) = server.receive() {
            if let ServerEvent::Message(id, ch, b) = ev {
                let _ = server.send(id, ch, &b);
            }
        }
        server.flush(now);
        client.update(now);
        while let Some(ev) = client.receive() {
            match ev {
                ClientEvent::Message(Channel::Unreliable, _) => unrel_back += 1,
                ClientEvent::Message(Channel::Reliable, b) => {
                    let n = u32::from_le_bytes(b[..4].try_into().unwrap());
                    rel_in_order &= n == rel_back;
                    rel_back += 1;
                }
                _ => {}
            }
        }
        client.flush(now);
        std::thread::sleep(Duration::from_millis(2));
    }

    println!("---");
    if let Some(at) = connected_at {
        println!("connected after {:?}", at - start);
    }
    if let Some(s) = client.stats() {
        println!(
            "final rtt {:.1} ms, loss estimate {:.1}%",
            s.rtt.as_secs_f64() * 1000.0,
            s.packet_loss * 100.0
        );
    }
    println!(
        "unreliable: {unrel_sent} sent, {unrel_back} echoed ({:.1}%; two lossy hops, so ~{:.1}% expected)",
        100.0 * unrel_back as f64 / unrel_sent.max(1) as f64,
        100.0 * (1.0 - sim.outgoing.loss) * (1.0 - sim.incoming.loss)
    );
    println!("reliable:   {rel_sent} sent, {rel_back} echoed, in order: {rel_in_order}");
    println!("client messages acked by server: {acked_tickets}");
    client.disconnect(Instant::now());
}
