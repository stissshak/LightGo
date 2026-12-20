//! The kit's modes in a real (in-process) match: `lg_game::testing::TestMatch`.

use std::sync::Arc;
use std::time::Duration;

use lg_fpskit::{deathmatch, team_deathmatch};
use lg_game::rules::{MatchPhase, MatchState, ModeConfig, PlayerScore, ServerCtx};
use lg_game::testing::{Brain, Idle, TestMatch};
use lg_game::{AimBot, BotConfig, GamePlugin, PlayerInfo};

fn quick(teams: u8) -> ModeConfig {
    ModeConfig {
        score_limit: 2,
        warmup_ticks: 0,
        end_ticks: 64,
        respawn_ticks: 64,
        teams,
        ..ModeConfig::default()
    }
}

fn brains() -> Vec<Box<dyn Brain>> {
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

fn state(m: &TestMatch) -> MatchState {
    m.server
        .game_world()
        .query_ref::<&MatchState>()
        .next()
        .cloned()
        .unwrap()
}

fn scores(m: &TestMatch) -> Vec<(u32, PlayerScore)> {
    let mut v: Vec<(u32, PlayerScore)> = m
        .server
        .game_world()
        .query_ref::<(&PlayerInfo, &PlayerScore)>()
        .map(|(i, s)| (i.id, *s))
        .collect();
    v.sort_by_key(|(id, _)| *id);
    v
}

/// An open plane (the respawn ring is made for arenas, not the tiny test room).
fn open_match(setup: impl FnOnce(&mut lg_game::GameServer)) -> TestMatch {
    TestMatch::on_level(lg_engine::AabbWorld::with_ground(0.0), 2, setup)
}

#[test]
fn deathmatch_first_to_the_limit_wins() {
    let mut m = open_match(|s| s.add_plugin(Arc::new(deathmatch(quick(0)))));
    let mut b = brains();
    assert!(m.run_until(Duration::from_secs(40), &mut b, |m| {
        state(m).phase == MatchPhase::Ended
    }));
    let s = state(&m);
    assert_eq!(s.mode, "Deathmatch");
    assert_eq!(s.winner_player, Some(0));
    assert_eq!(scores(&m)[0].1.score, 2);
    assert_eq!(scores(&m)[1].1.deaths, 2);
}

#[test]
fn team_deathmatch_splits_teams_and_sums_scores() {
    let mut m = open_match(|s| s.add_plugin(Arc::new(team_deathmatch(quick(2)))));
    let mut b = brains();
    assert!(m.run_until(Duration::from_secs(40), &mut b, |m| {
        state(m).phase == MatchPhase::Ended
    }));
    let sc = scores(&m);
    assert_eq!((sc[0].1.team, sc[1].1.team), (1, 2), "smallest team first");
    let s = state(&m);
    assert_eq!(s.team_scores, vec![2, 0]);
    assert_eq!(s.winner_team, Some(1));
    // Clients see the team scores.
    m.run(Duration::from_millis(300), &mut b);
    let board = m.clients[1].scoreboard();
    assert_eq!(board.state.unwrap().team_scores, vec![2, 0]);
}

/// Puts everyone on team 1 (after the mode picked a team: plugins run in order).
struct AllOnOneTeam;

impl GamePlugin for AllOnOneTeam {
    fn name(&self) -> &str {
        "one team"
    }
    fn on_player_join(&self, ctx: &mut ServerCtx<'_>, player: u32) {
        ctx.set_team(player, 1);
    }
}

#[test]
fn no_friendly_fire_in_team_deathmatch() {
    let mut m = open_match(|s| {
        s.add_plugin(Arc::new(team_deathmatch(quick(2))));
        s.add_plugin(Arc::new(AllOnOneTeam));
    });
    let mut b = brains();
    m.run(Duration::from_secs(8), &mut b);
    assert!(m.server.combat_stats().hitscan_hits > 0, "A did hit B");
    assert_eq!(m.server.combat().fighter(1).unwrap().health, 100);
    assert_eq!(m.server.combat_stats().kills, 0);
}
