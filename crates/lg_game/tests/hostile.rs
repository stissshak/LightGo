//! Regression tests for what fuzzing the message dispatch found (`docs/learn/31-fuzzing.md`):
//! the real [`GameServer`] and [`NetSession`] against peers that misbehave. Each test is a
//! minimized fuzz input, written out as the messages it stands for.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use lg_engine::PlayerInput;
use lg_engine::demo::box_room;
use lg_game::{GameServer, NetSession, NetStatus};
use lg_net::replication::Hello;
use lg_net::transport::{Channel, Client, ClientConfig, MemoryNetwork, Server, ServerConfig};

const TICK: Duration = Duration::from_micros(15_625);

fn addr(port: u16) -> SocketAddr {
    SocketAddr::from(([10, 0, 0, 1], port))
}

fn session(net: &MemoryNetwork, port: u16) -> NetSession {
    NetSession::with_socket(Box::new(net.socket(addr(port))), addr(1), box_room())
}

fn frame(c: &mut NetSession, now: Instant) {
    c.frame(now, TICK.as_secs_f32(), &mut |tick, _| PlayerInput {
        tick,
        ..PlayerInput::default()
    });
}

/// A client that refuses the server's rules says so and leaves at once (`NetSession::reject`
/// does exactly that). If somebody else's connection was completed in the same server tick,
/// that player got the freed slot, and the server, handling the refusal by slot number,
/// disconnected *them*.
#[test]
fn a_refusal_does_not_kick_the_next_client_in_that_slot() {
    let net = MemoryNetwork::new();
    let transport = Server::with_socket(Box::new(net.socket(addr(1))), ServerConfig::default());
    let mut server = GameServer::new(transport, box_room());
    let mut leaver = Client::with_socket(
        Box::new(net.socket(addr(2))),
        addr(1),
        ClientConfig::default(),
    );
    let mut now = Instant::now();
    while !leaver.is_connected() {
        now += TICK;
        leaver.update(now);
        server.tick(now);
    }
    assert_eq!(
        server.num_pending(),
        1,
        "it has the welcome, but did not answer"
    );

    let mut player = session(&net, 3);
    now += TICK;
    frame(&mut player, now); // connection request
    server.tick(now); // challenge

    let refusal = Hello::Reject {
        reason: "no".to_owned(),
    };
    leaver.send(Channel::Reliable, &refusal.encode()).unwrap();
    leaver.flush(now);
    leaver.disconnect(now);
    for _ in 0..60 {
        now += TICK;
        frame(&mut player, now); // the first one answers the challenge
        server.tick(now);
        assert!(
            !matches!(player.status(), NetStatus::Disconnected(_)),
            "kicked for what the previous client said"
        );
    }
    assert!(matches!(player.status(), NetStatus::Playing(_)));
    assert_eq!(server.num_players(), 1);
}
