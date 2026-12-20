//! The gameplay framework end to end (`lg_game::rules`, `project::GamePlugin` server
//! hooks, the welcome handshake, replicated components, match modes), with a real server
//! and real clients over the in-memory network (`lg_game::testing::TestMatch`).

use std::net::SocketAddr;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use lg_core::Tick;
use lg_ecs::World;
use lg_engine::combat::{Loadout, WeaponTable};
use lg_game::replicate::ClientReplicator;
use lg_game::rules::{
    DamageEvent, DamageVerdict, GameMode, KillEvent, MatchPhase, MatchState, ModeConfig, ModeRules,
    PlayerScore, ServerCtx, TriggerEvent,
};
use lg_game::testing::{Brain, Idle, TestMatch};
use lg_game::{AimBot, BotConfig, GamePlugin, GameServer, NetStatus};
use lg_net::replication::{Hello, MSG_WELCOME, WelcomeAssembler};
use lg_net::transport::{Channel, Client, ClientConfig, ClientEvent, MemoryNetwork};
use lg_reflect::ReplicaRegistry;

/// A team's flag: the replicated component of these tests.
#[derive(Debug, Clone, PartialEq, lg_reflect::Replicate)]
struct Flag {
    team: u8,
    carried_by: Option<u32>,
}

/// Player A (client 0) shoots, B (client 1) stands still.
fn shooter_and_target() -> Vec<Box<dyn Brain>> {
    vec![
        Box::new(AimBot::new(
            BotConfig {
                aim_error: 0.0,
                strafe: false,
                ..BotConfig::default()
            },
            1,
        )),
        Box::new(Idle),
    ]
}

/// Records every hook call ("tick hook args") and can change damage.
#[derive(Default)]
struct Recorder {
    log: Arc<Mutex<Vec<String>>>,
    /// Damage rule: `None` = leave it; `Some(0)` = cancel; `Some(n)` = set the amount.
    damage: Option<u8>,
}

impl Recorder {
    fn push(&self, ctx: &ServerCtx<'_>, what: String) {
        self.log
            .lock()
            .unwrap()
            .push(format!("{} {what}", ctx.tick.0));
    }
}

impl GamePlugin for Recorder {
    fn name(&self) -> &str {
        "recorder"
    }
    fn on_server_start(&self, ctx: &mut ServerCtx<'_>) {
        self.push(ctx, "start".into());
    }
    fn on_player_join(&self, ctx: &mut ServerCtx<'_>, player: u32) {
        self.push(ctx, format!("join {player}"));
    }
    fn on_player_leave(&self, ctx: &mut ServerCtx<'_>, player: u32) {
        self.push(ctx, format!("leave {player}"));
    }
    fn on_damage(&self, ctx: &mut ServerCtx<'_>, e: &mut DamageEvent) -> DamageVerdict {
        self.push(
            ctx,
            format!("damage {}->{} {}", e.attacker, e.victim, e.amount),
        );
        match self.damage {
            Some(0) => DamageVerdict::Cancel,
            Some(n) => {
                e.amount = n;
                DamageVerdict::Apply
            }
            None => DamageVerdict::Apply,
        }
    }
    fn on_kill(&self, ctx: &mut ServerCtx<'_>, k: &KillEvent) {
        self.push(ctx, format!("kill {}->{}", k.killer, k.victim));
    }
    fn on_trigger(&self, ctx: &mut ServerCtx<'_>, t: &TriggerEvent) {
        self.push(ctx, format!("trigger {}", t.player));
    }
    fn on_tick(&self, ctx: &mut ServerCtx<'_>) {
        // Every tick would drown the log: every 64th.
        if ctx.tick.0.is_multiple_of(64) {
            self.push(ctx, "tick".into());
        }
    }
}

fn recorded_match(damage: Option<u8>, secs: u64) -> (Vec<String>, TestMatch) {
    let log = Arc::new(Mutex::new(Vec::new()));
    let rec = Recorder {
        log: Arc::clone(&log),
        damage,
    };
    let mut m = TestMatch::new(2, |s| {
        s.add_plugin(Arc::new(rec));
        s.set_loadout(Loadout::default());
    });
    let mut brains = shooter_and_target();
    m.run(Duration::from_secs(secs), &mut brains);
    let log = log.lock().unwrap().clone();
    (log, m)
}

#[test]
fn hooks_run_in_order_and_deterministically() {
    let (log, m) = recorded_match(None, 8);
    assert!(m.all_playing());
    assert!(log[0].ends_with(" start"), "{log:?}");
    let pos = |what: &str| log.iter().position(|l| l.contains(what));
    let join_a = pos("join 0").expect("A joined");
    let join_b = pos("join 1").expect("B joined");
    assert!(join_a > 0 && join_b > 0);
    let damage = pos("damage 0->1").expect("A hurt B");
    let kill = pos("kill 0->1").expect("A killed B");
    assert!(
        join_a < damage && join_b < damage && damage < kill,
        "{log:?}"
    );
    // The kill comes after the damage that caused it, on the same tick.
    let killing_damage = log[..kill]
        .iter()
        .rev()
        .find(|l| l.contains("damage"))
        .unwrap();
    assert_eq!(
        killing_damage.split(' ').next(),
        log[kill].split(' ').next()
    );
    // Same inputs, same network, same seed: the same hook calls on the same ticks.
    let (again, _) = recorded_match(None, 8);
    assert_eq!(log, again);
    let calls = m.server.hook_calls();
    assert_eq!(calls["on_server_start"], 1);
    assert_eq!(calls["on_player_join"], 2);
    assert!(calls["on_tick"] >= 8 * 64 - 2);
}

#[test]
fn damage_hooks_can_modify_and_cancel() {
    // Cancel everything: B is never hurt, though A hits.
    let (log, m) = recorded_match(Some(0), 6);
    assert!(log.iter().any(|l| l.contains("damage 0->1")));
    assert_eq!(m.server.combat().fighter(1).unwrap().health, 100);
    assert_eq!(m.server.combat_stats().kills, 0);

    // Every hit does 100: each hit kills (one damage call per kill).
    let (log, m) = recorded_match(Some(100), 6);
    let kills = log.iter().filter(|l| l.contains("kill 0->1")).count();
    assert!(kills >= 1, "{log:?}");
    let hits_on_live_b: Vec<&String> = log.iter().filter(|l| l.contains("damage 0->1")).collect();
    // Hits on a dead B are not damage events at all (it isn't hittable while dead).
    assert_eq!(hits_on_live_b.len(), kills, "{log:?}");
    // The engine counted the kills on the replicated scores.
    let w = m.server.game_world();
    let a = w
        .query_ref::<(&lg_game::PlayerInfo, &PlayerScore)>()
        .find(|(p, _)| p.id == 0)
        .unwrap()
        .1;
    assert_eq!(usize::from(a.kills), kills);
}

#[test]
fn clients_predict_with_the_servers_weapons_and_movement() {
    let mut weapons = WeaponTable::builtin();
    weapons.weapons[0].damage = 50.0;
    weapons.weapons[0].name = "big rifle".into();
    let mut cfg = lg_engine::MoveConfig::default();
    cfg.max_speed *= 1.25;
    let mut m = TestMatch::new(1, |s| {
        s.set_move_config(cfg);
        s.set_weapons(Arc::new(weapons.clone()));
    });
    let mut brains: Vec<Box<dyn Brain>> = vec![Box::new(Idle)];
    assert!(m.run_until(Duration::from_secs(3), &mut brains, TestMatch::all_playing));
    let c = &m.clients[0];
    assert_eq!(**c.weapons(), weapons);
    assert_eq!(c.move_config(), cfg);
    assert_eq!(c.hud().weapon_name, "big rifle");
    let welcome = c.welcome().unwrap();
    assert_eq!(welcome.content_hash(), m.server.welcome().content_hash());
}

/// Registers `Flag`, spawns one, moves it between players every 32 ticks.
struct FlagPlugin;

impl GamePlugin for FlagPlugin {
    fn name(&self) -> &str {
        "flag"
    }
    fn register_replicated(&self, registry: &mut ReplicaRegistry) {
        registry.register::<Flag>();
    }
    fn on_server_start(&self, ctx: &mut ServerCtx<'_>) {
        ctx.world.spawn((Flag {
            team: 1,
            carried_by: None,
        },));
    }
    fn on_tick(&self, ctx: &mut ServerCtx<'_>) {
        if !ctx.tick.0.is_multiple_of(32) {
            return;
        }
        let players = ctx.players();
        let holder =
            (!players.is_empty()).then(|| players[(ctx.tick.0 / 32) as usize % players.len()]);
        if let Some(e) = ctx.find::<Flag>() {
            ctx.world.get_mut::<Flag>(e).unwrap().carried_by = holder;
        }
    }
}

#[test]
fn replicated_components_reach_the_clients() {
    let mut m = TestMatch::new(0, |s| s.add_plugin(Arc::new(FlagPlugin)));
    for _ in 0..2 {
        m.add_client(|c| {
            let mut r = lg_game::project::replica_registry();
            r.register::<Flag>();
            c.set_replica_registry(r);
        });
    }
    let mut brains: Vec<Box<dyn Brain>> = vec![Box::new(Idle), Box::new(Idle)];
    assert!(m.run_until(Duration::from_secs(3), &mut brains, TestMatch::all_playing));
    let mut holders = std::collections::BTreeSet::new();
    for _ in 0..40 {
        m.run(Duration::from_millis(100), &mut brains);
        let w = m.clients[0].replicated().unwrap();
        let flags: Vec<&Flag> = w.query_ref::<&Flag>().collect();
        assert_eq!(flags.len(), 1);
        assert_eq!(flags[0].team, 1);
        holders.insert(flags[0].carried_by);
    }
    // Both players carried it at some point, as the server moved it.
    assert!(
        holders.contains(&Some(0)) && holders.contains(&Some(1)),
        "{holders:?}"
    );
    // The scores (built-in replicated components) are there too.
    let board = m.clients[1].scoreboard();
    assert_eq!(board.rows.len(), 2);
    let rep = m.clients[0].replicator().unwrap();
    assert_eq!(rep.unknown_components(), 0);
    assert_eq!(rep.bad_components(), 0);
}

#[test]
fn a_client_that_does_not_know_a_replicated_type_is_refused() {
    // The server replicates `Flag`; this client's game doesn't have it.
    let mut m = TestMatch::new(1, |s| s.add_plugin(Arc::new(FlagPlugin)));
    let mut brains: Vec<Box<dyn Brain>> = vec![Box::new(Idle)];
    m.run(Duration::from_secs(2), &mut brains);
    assert_eq!(m.clients[0].status(), NetStatus::Rejected);
    assert!(m.clients[0].rejected().unwrap().contains("Flag"));
    assert_eq!(m.server.num_players(), 0);
    assert_eq!(m.server.num_pending(), 0, "the server dropped it");
}

#[test]
fn a_client_with_other_rules_is_kicked() {
    // A raw transport client that answers the welcome with the wrong hash.
    let net = MemoryNetwork::new();
    let server_addr = SocketAddr::from(([10, 0, 0, 1], 27015));
    let transport = lg_net::transport::Server::with_socket(
        Box::new(net.socket(server_addr)),
        lg_net::transport::ServerConfig::default(),
    );
    let mut server = GameServer::new(transport, lg_engine::demo::box_room());
    let mut client = Client::with_socket(
        Box::new(net.socket(SocketAddr::from(([10, 0, 0, 9], 40_000)))),
        server_addr,
        ClientConfig::default(),
    );
    let mut assembler = WelcomeAssembler::default();
    let mut welcomed = None;
    let mut kicked = false;
    let mut now = Instant::now();
    for _ in 0..300 {
        now += Duration::from_millis(16);
        server.tick(now);
        client.update(now);
        while let Some(ev) = client.receive() {
            match ev {
                ClientEvent::Message(Channel::Reliable, bytes)
                    if bytes.first() == Some(&MSG_WELCOME) =>
                {
                    if let Some((w, hash)) = assembler.push(&bytes).unwrap() {
                        assert_eq!(hash, server.welcome().content_hash());
                        assert_eq!(w.weapons, WeaponTable::builtin());
                        welcomed = Some(hash);
                        let wrong = Hello::Ready {
                            content_hash: hash ^ 1,
                        };
                        client.send(Channel::Reliable, &wrong.encode()).unwrap();
                    }
                }
                ClientEvent::Disconnected(_) => kicked = true,
                _ => {}
            }
        }
        client.flush(now);
        if kicked {
            break;
        }
        assert_eq!(server.num_players(), 0, "never joins");
    }
    assert!(welcomed.is_some());
    assert!(kicked);
    assert_eq!(server.num_pending(), 0);
}

/// Deathmatch to 2 with short phases.
struct ShortDeathmatch(ModeConfig);

impl GameMode for ShortDeathmatch {
    fn name(&self) -> &str {
        "Short DM"
    }
    fn config(&self) -> &ModeConfig {
        &self.0
    }
}

fn short_mode() -> ModeConfig {
    ModeConfig {
        score_limit: 2,
        time_limit_ticks: 64 * 60,
        warmup_ticks: 64,
        end_ticks: 128,
        respawn_ticks: 64,
        teams: 0,
        friendly_fire: false,
        min_players: 2,
    }
}

fn phase(w: &World) -> Option<MatchState> {
    w.query_ref::<&MatchState>().next().cloned()
}

#[test]
fn a_match_goes_warmup_playing_ended_and_again_and_clients_see_it() {
    // An open plane: the respawn ring (`lg_game::spawn`) is made for arenas and puts
    // players outside the small test room.
    let open = lg_engine::AabbWorld::with_ground(0.0);
    let mut m = TestMatch::on_level(open, 2, |s| {
        s.add_plugin(Arc::new(ModeRules::new(ShortDeathmatch(short_mode()))));
    });
    let mut brains = shooter_and_target();
    let state = |m: &TestMatch| phase(m.server.game_world()).unwrap();
    assert!(m.run_until(Duration::from_secs(3), &mut brains, TestMatch::all_playing));
    assert_eq!(state(&m).match_number, 1);
    // Warmup waits for 2 players, then lasts 64 ticks.
    assert!(m.run_until(Duration::from_secs(5), &mut brains, |m| {
        state(m).phase == MatchPhase::Playing
    }));
    // A kills B twice: A wins.
    let ended = m.run_until(Duration::from_secs(30), &mut brains, |m| {
        state(m).phase == MatchPhase::Ended
    });
    assert!(
        ended,
        "{:?} {:?} {:?} elapsed {:?}",
        state(&m),
        m.server.combat_stats(),
        m.server
            .game_world()
            .query_ref::<&PlayerScore>()
            .collect::<Vec<_>>(),
        m.elapsed()
    );
    let s = state(&m);
    assert_eq!(s.winner_player, Some(0));
    assert_eq!(s.mode, "Short DM");
    // Clients see the end (scores replicated) within a round trip or two.
    assert!(m.run_until(Duration::from_millis(500), &mut brains, |m| {
        m.clients.iter().all(|c| {
            let b = c.scoreboard();
            b.state
                .as_ref()
                .is_some_and(|s| s.phase == MatchPhase::Ended)
                && b.rows
                    .first()
                    .is_some_and(|r| r.player == 0 && r.score == 2)
        })
    }));
    let lines = m.clients[1]
        .scoreboard()
        .lines(Tick(0), lg_game::TICK_RATE_HZ, Some(1));
    assert!(
        lines.iter().any(|l| l.contains("WINNER: player 0")),
        "{lines:?}"
    );
    // No damage while the scoreboard is up.
    let kills = m.server.combat_stats().kills;
    // Then: warmup of match 2, scores back to zero.
    assert!(m.run_until(Duration::from_secs(5), &mut brains, |m| {
        state(m).match_number == 2
    }));
    assert_eq!(m.server.combat_stats().kills, kills);
    assert_eq!(state(&m).phase, MatchPhase::Warmup);
    let w = m.server.game_world();
    assert!(
        w.query_ref::<&PlayerScore>()
            .all(|s| s.score == 0 && s.kills == 0)
    );
}

/// Bandwidth of replicated components: the same 2-player match with and without a
/// changing `Flag` (and the built-in scores), measured in snapshot bytes. Run with
/// `--nocapture` to see the numbers.
#[test]
fn replicated_bandwidth() {
    let measure = |plugin: bool| {
        let mut m = TestMatch::new(0, |s| {
            if plugin {
                s.add_plugin(Arc::new(FlagPlugin));
            }
        });
        for _ in 0..2 {
            m.add_client(|c| {
                let mut r = lg_game::project::replica_registry();
                r.register::<Flag>();
                c.set_replica_registry(r);
            });
        }
        let mut brains: Vec<Box<dyn Brain>> = vec![Box::new(Idle), Box::new(Idle)];
        assert!(m.run_until(Duration::from_secs(3), &mut brains, TestMatch::all_playing));
        let before = m.clients[0].replication().stats();
        m.run(Duration::from_secs(10), &mut brains);
        let after = m.clients[0].replication().stats();
        (after.snapshot_bytes - before.snapshot_bytes) as f64
            / (after.snapshots_received - before.snapshots_received) as f64
    };
    let base = measure(false);
    let flag = measure(true);
    println!(
        "avg snapshot: {base:.1} B (players + scores) | {flag:.1} B with a Flag changing every 0.5 s \
         (+{:.1} B/snapshot)",
        flag - base
    );
    assert!(
        flag - base < 8.0,
        "a rarely changing component costs almost nothing"
    );

    // Sizes of the encodings themselves (the delta sends a changed component whole).
    let full_score = lg_reflect::replicate::to_bytes(&PlayerScore {
        score: 17,
        kills: 20,
        deaths: 3,
        team: 1,
    });
    let flag_bytes = lg_reflect::replicate::to_bytes(&Flag {
        team: 2,
        carried_by: Some(5),
    });
    println!(
        "encoded: PlayerScore {} B, Flag {} B, MatchState {} B",
        full_score.len(),
        flag_bytes.len(),
        lg_reflect::replicate::to_bytes(&MatchState::default()).len()
    );
    assert!(full_score.len() <= 8);

    // A 16-player match on the wire: full (no baseline) and after one kill (delta).
    let (info, score, state) = (0u8, 1u8, 2u8); // indices in the component table
    let mut ents: Vec<lg_net::replication::NetEntity> = (0..16u32)
        .map(|p| lg_net::replication::NetEntity {
            id: p + 2,
            components: vec![
                (
                    info,
                    lg_reflect::replicate::to_bytes(&lg_game::PlayerInfo { id: p }),
                ),
                (
                    score,
                    lg_reflect::replicate::to_bytes(&PlayerScore {
                        score: 3,
                        kills: 3,
                        deaths: 2,
                        team: 0,
                    }),
                ),
            ],
        })
        .collect();
    ents.insert(
        0,
        lg_net::replication::NetEntity {
            id: 1,
            components: vec![(
                state,
                lg_reflect::replicate::to_bytes(&MatchState {
                    mode: "Deathmatch".into(),
                    score_limit: 20,
                    ..MatchState::default()
                }),
            )],
        },
    );
    let empty = lg_net::replication::Snapshot::default();
    let base = lg_net::replication::Snapshot {
        replicated: ents.clone(),
        ..empty.clone()
    };
    let mut after_kill = base.clone();
    after_kill.tick = Tick(1);
    for i in [1, 2] {
        after_kill.replicated[i].components[1].1 = lg_reflect::replicate::to_bytes(&PlayerScore {
            score: 4,
            kills: 4,
            deaths: 3,
            team: 0,
        });
    }
    let overhead = empty.encode(None).len();
    let full = base.encode(None).len() - overhead;
    let delta = after_kill.encode(Some(&base)).len() - empty.encode(Some(&empty)).len();
    let same = lg_net::replication::Snapshot {
        tick: Tick(1),
        ..base.clone()
    };
    let unchanged = same.encode(Some(&base)).len() - empty.encode(Some(&empty)).len();
    println!(
        "16 players + match state: {full} B in a full snapshot, {delta} B after a kill (2 scores changed), {unchanged} B when nothing changed"
    );
    assert!(full < 300, "{full}");
    assert!(delta < 40, "{delta}");
    // The client side ignores what it can't place.
    let r = ClientReplicator::from_welcome(lg_game::project::replica_registry(), &[]).unwrap();
    assert_eq!(r.unknown_components(), 0);
}

/// +5 points per trigger entered (the template's jump pad rule, on any volume here).
struct TriggerPoints(Arc<Mutex<Vec<String>>>);

impl GamePlugin for TriggerPoints {
    fn name(&self) -> &str {
        "trigger points"
    }
    fn on_trigger(&self, ctx: &mut ServerCtx<'_>, t: &TriggerEvent) {
        self.0
            .lock()
            .unwrap()
            .push(format!("{} {:?} {:?}", t.player, t.name, t.kind));
        ctx.add_score(t.player, 5);
    }
}

#[test]
fn entering_a_volume_triggers_once_and_can_score() {
    use lg_engine::gameplay::Volume;
    use lg_engine::{Aabb, GameplayVolumes, VolumeEffect};
    let log = Arc::new(Mutex::new(Vec::new()));
    let plugin = TriggerPoints(Arc::clone(&log));
    // A strip along +Z through player 0's spawn point (0, 0, 3), not player 1's.
    let mut scratch = World::new();
    let volume = scratch.spawn((0u8,));
    let mut m = TestMatch::on_level(lg_engine::AabbWorld::with_ground(0.0), 2, |s| {
        s.set_volumes(GameplayVolumes {
            volumes: vec![Volume {
                entity: volume,
                aabb: Aabb::new(
                    lg_math::Vec3::new(-1.0, 0.0, 1.0),
                    lg_math::Vec3::new(1.0, 3.0, 5.0),
                ),
                effect: VolumeEffect::None,
            }],
            unresolved: Vec::new(),
        });
        s.set_volume_names([(volume, "goal".to_owned())].into());
        s.add_plugin(Arc::new(plugin));
    });
    let mut brains: Vec<Box<dyn Brain>> = vec![Box::new(Idle), Box::new(Idle)];
    m.run(Duration::from_secs(3), &mut brains);
    let log = log.lock().unwrap().clone();
    assert_eq!(
        log,
        ["0 Some(\"goal\") Plain"],
        "standing inside: one entry only"
    );
    let board = m.clients[1].scoreboard();
    let row = board.rows.iter().find(|r| r.player == 0).unwrap();
    assert_eq!(row.score, 5, "the score reached the other client");
}
