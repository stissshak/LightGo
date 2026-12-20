//! Server-side game rules: the context server hooks get ([`ServerCtx`]), the events they
//! see ([`DamageEvent`], [`KillEvent`], [`TriggerEvent`]), the built-in replicated
//! game state ([`PlayerInfo`], [`PlayerScore`], [`MatchState`]) and the [`GameMode`]
//! abstraction (score/time limits, respawn rules, teams, the match state machine) that
//! concrete modes (Deathmatch, Team Deathmatch in the optional `lg_fpskit` crate) build on.
//!
//! See `docs/learn/24-gameplay-framework.md` for the big picture, and
//! [`GamePlugin`] for where and when each hook runs.
//!
//! # Why game state lives in an ECS world on the server
//!
//! The server's simulation (movement, combat) is plain structs for speed and
//! determinism. Game *rules* are different: every game wants its own state (flags,
//! capture points, a round timer), and the replication should pick it up without the
//! engine knowing the types. So [`GameServer`](crate::GameServer) owns an
//! `lg_ecs::World` ([`ServerCtx::world`]) for that: hooks put components and resources
//! there, and components that `#[derive(Replicate)]` reach the clients automatically
//! ([`crate::replicate`]). Each player has an entity in it ([`ServerCtx::player_entity`])
//! carrying [`PlayerInfo`] and [`PlayerScore`].

use std::collections::BTreeMap;

use lg_core::Tick;
use lg_ecs::{Entity, World};
use lg_engine::combat::Loadout;
use lg_engine::{AabbWorld, MoveConfig, MoveState};
use lg_math::Vec3;
use lg_net::replication::ServerReplication;
use lg_reflect::ReplicaRegistry;

use crate::combat::Combat;
use crate::project::GamePlugin;

// ---------------------------------------------------------------------------------------
// Events
// ---------------------------------------------------------------------------------------

/// How the damage was dealt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DamageKind {
    /// A hitscan hit (rifle).
    Hitscan,
    /// An explosion (rocket splash, including direct hits and self damage).
    Splash,
}

/// Damage about to be applied (see [`GamePlugin::on_damage`]). Change `amount` or
/// `knockback` to modify it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DamageEvent {
    /// Server tick it happens on.
    pub tick: Tick,
    /// Player who caused it (`== victim` for self damage).
    pub attacker: u32,
    pub victim: u32,
    /// Hit points before armor (armor absorbs 2/3 of it). 0 = no damage, but the hit
    /// marker still shows.
    pub amount: u8,
    /// Weapon slot in the game's weapon table.
    pub weapon: u8,
    pub headshot: bool,
    pub kind: DamageKind,
    /// Velocity change for the victim (m/s; explosions only).
    pub knockback: Vec3,
}

/// What [`GamePlugin::on_damage`] decides.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DamageVerdict {
    /// Apply the (possibly modified) event.
    #[default]
    Apply,
    /// Drop it: no damage, no knockback, no hit marker.
    Cancel,
}

/// A player died (see [`GamePlugin::on_kill`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct KillEvent {
    pub tick: Tick,
    /// `== victim` for a suicide (own rocket).
    pub killer: u32,
    pub victim: u32,
    pub weapon: u8,
    pub headshot: bool,
}

impl KillEvent {
    #[must_use]
    pub fn is_suicide(&self) -> bool {
        self.killer == self.victim
    }
}

/// What kind of volume a player entered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TriggerKind {
    /// A plain `TriggerVolume` (no effect of its own: game logic only).
    Plain,
    JumpPad,
    Teleporter,
}

/// A player entered a gameplay volume (see [`GamePlugin::on_trigger`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TriggerEvent {
    pub tick: Tick,
    pub player: u32,
    /// The volume's entity in the *level* world (stable for a level file: entity order).
    pub volume: Entity,
    /// The volume entity's `Name`, if it has one (how game code usually recognizes it).
    pub name: Option<String>,
    pub kind: TriggerKind,
}

// ---------------------------------------------------------------------------------------
// Built-in replicated state
// ---------------------------------------------------------------------------------------

/// On every player's entity in the server's game world: which player it is. Replicated,
/// so a client can find the replicated entity of player `id` (its score, team, and any
/// game component a plugin adds to it).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, lg_reflect::Replicate)]
pub struct PlayerInfo {
    /// The player id (as in snapshots and the kill feed).
    pub id: u32,
}

/// A player's standing in the match (on the player's entity, replicated: the scoreboard).
/// `kills`/`deaths` are counted by the server for every game; `score` and `team` belong
/// to the game mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, lg_reflect::Replicate)]
pub struct PlayerScore {
    pub score: i32,
    pub kills: u16,
    pub deaths: u16,
    /// 0 in free-for-all modes; 1.. = team number.
    pub team: u8,
}

/// Where a match is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, lg_reflect::Replicate)]
pub enum MatchPhase {
    /// Before the match: kills don't count. Ends when the warmup time is over (and enough
    /// players are there).
    #[default]
    Warmup,
    /// The match: kills score; it ends at the score or time limit.
    Playing,
    /// Match over: the scoreboard shows the winner; damage is off. Then a new match.
    Ended,
}

/// The match as clients see it (one entity in the server's game world, replicated).
#[derive(Debug, Clone, PartialEq, Eq, Default, lg_reflect::Replicate)]
pub struct MatchState {
    /// The mode's name ("Deathmatch").
    pub mode: String,
    pub phase: MatchPhase,
    /// The tick the current phase ends on (0 = no limit).
    pub phase_end_tick: u32,
    /// 0 = no score limit.
    pub score_limit: i32,
    /// Team scores (index 0 = team 1); empty in free-for-all.
    pub team_scores: Vec<i32>,
    /// The winning player (free-for-all) once the match ended; `None` = draw / not over.
    pub winner_player: Option<u32>,
    /// The winning team (team modes) once the match ended.
    pub winner_team: Option<u8>,
    /// Matches played since the server started (1 for the first).
    pub match_number: u16,
}

/// Register the engine's built-in replicated types (every game has them).
pub fn register_builtin_replicated(registry: &mut ReplicaRegistry) {
    registry
        .register::<PlayerInfo>()
        .register::<PlayerScore>()
        .register::<MatchState>();
}

/// Server-world resource: player id -> its entity.
#[derive(Debug, Default)]
pub struct PlayerEntities(pub BTreeMap<u32, Entity>);

// ---------------------------------------------------------------------------------------
// ServerCtx
// ---------------------------------------------------------------------------------------

/// What a server hook gets: the game world, the tick, and safe access to the players.
///
/// Everything here acts on the *authoritative* state. Changes reach clients through
/// snapshots (player state, combat, replicated components) like any other server
/// decision.
pub struct ServerCtx<'a> {
    /// The server's game world: resources and entities of the game's rules (player
    /// entities, the match, flags, ...). Replicated components on its entities reach the
    /// clients.
    pub world: &'a mut World,
    /// The tick being simulated (hooks of one tick all see the same value).
    pub tick: Tick,
    /// Seconds per tick (fixed: 1/64).
    pub dt: f32,
    pub(crate) combat: &'a mut Combat,
    pub(crate) rep: &'a mut ServerReplication,
    pub(crate) level: &'a AabbWorld,
    pub(crate) move_cfg: &'a MoveConfig,
}

impl ServerCtx<'_> {
    /// Joined players, ascending by id.
    #[must_use]
    pub fn players(&self) -> Vec<u32> {
        self.world
            .resource::<PlayerEntities>()
            .map(|p| p.0.keys().copied().collect())
            .unwrap_or_default()
    }

    /// The player's entity in [`ServerCtx::world`] (has [`PlayerInfo`], [`PlayerScore`]).
    #[must_use]
    pub fn player_entity(&self, player: u32) -> Option<Entity> {
        self.world
            .resource::<PlayerEntities>()
            .and_then(|p| p.0.get(&player).copied())
    }

    /// Authoritative movement state (feet position, velocity, view angles, ...).
    #[must_use]
    pub fn state(&self, player: u32) -> Option<MoveState> {
        self.rep.state(player).copied()
    }

    /// Feet position.
    #[must_use]
    pub fn position(&self, player: u32) -> Option<Vec3> {
        self.state(player).map(|s| s.position)
    }

    #[must_use]
    pub fn is_alive(&self, player: u32) -> bool {
        self.combat.fighter(player).is_some_and(|f| f.alive())
    }

    #[must_use]
    pub fn health(&self, player: u32) -> Option<u8> {
        self.combat.fighter(player).map(|f| f.health)
    }

    /// Set a living player's health (1..=200; use damage to kill).
    pub fn set_health(&mut self, player: u32, health: u8) {
        if let Some(f) = self.combat.fighter_mut(player).filter(|f| f.alive()) {
            f.health = health.clamp(1, lg_engine::combat::MAX_OVERHEAL);
        }
        self.combat.publish(player, self.rep);
    }

    /// Move a player (feet position, facing `yaw`): counts as a teleport, so remote
    /// interpolation snaps instead of sliding, and the player's own prediction is
    /// corrected once.
    pub fn teleport(&mut self, player: u32, position: Vec3, yaw: f32) {
        if let Some(&s) = self.rep.state(player) {
            let next = MoveState {
                position,
                yaw,
                velocity: Vec3::ZERO,
                on_ground: false,
                ground_normal: Vec3::ZERO,
                teleport_seq: s.teleport_seq.wrapping_add(1),
                ..s
            };
            self.rep.set_state(player, next);
        }
    }

    /// Respawn `player` at the start of the next tick (at a respawn point, full health,
    /// fresh weapons), dead or alive. No death is counted.
    pub fn respawn(&mut self, player: u32) {
        self.combat
            .schedule_respawn(player, self.tick.next(), self.rep);
    }

    /// Change when a *dead* player respawns (a mode's respawn rule; call it from
    /// `on_kill`). The client learns it from the next snapshot.
    pub fn set_respawn_tick(&mut self, player: u32, at: Tick) {
        self.combat.set_respawn_tick(player, at, self.rep);
    }

    /// Ticks from death to respawn for future deaths.
    pub fn set_respawn_delay(&mut self, ticks: u32) {
        self.combat.set_respawn_ticks(ticks);
    }

    /// The player's [`PlayerScore`] (default if unknown).
    #[must_use]
    pub fn score(&self, player: u32) -> PlayerScore {
        self.player_entity(player)
            .and_then(|e| self.world.get::<PlayerScore>(e).copied())
            .unwrap_or_default()
    }

    /// Change a player's [`PlayerScore`] (replicated to everyone).
    pub fn update_score(&mut self, player: u32, f: impl FnOnce(&mut PlayerScore)) {
        if let Some(e) = self.player_entity(player)
            && let Some(s) = self.world.get_mut::<PlayerScore>(e)
        {
            f(s);
        }
    }

    /// Add `points` to a player's score.
    pub fn add_score(&mut self, player: u32, points: i32) {
        self.update_score(player, |s| s.score = s.score.saturating_add(points));
    }

    /// The player's team (0 = none).
    #[must_use]
    pub fn team(&self, player: u32) -> u8 {
        self.score(player).team
    }

    pub fn set_team(&mut self, player: u32, team: u8) {
        self.update_score(player, |s| s.team = team);
    }

    /// Zero every player's score, kills and deaths (a new match). Teams stay.
    pub fn reset_scores(&mut self) {
        for player in self.players() {
            self.update_score(player, |s| {
                *s = PlayerScore {
                    team: s.team,
                    ..PlayerScore::default()
                };
            });
        }
        self.combat.reset_counters(self.rep);
    }

    /// The weapons players spawn with.
    #[must_use]
    pub fn loadout(&self) -> Loadout {
        self.combat.loadout()
    }

    /// The level's collision (ray casts, line of sight).
    #[must_use]
    pub fn level(&self) -> &AabbWorld {
        self.level
    }

    /// The movement tuning in use.
    #[must_use]
    pub fn move_config(&self) -> &MoveConfig {
        self.move_cfg
    }

    /// The first entity with component `T` (e.g. the [`MatchState`] entity), if any.
    #[must_use]
    pub fn find<T: lg_ecs::Component>(&mut self) -> Option<Entity> {
        self.world.query::<(Entity, &T)>().map(|(e, _)| e).min()
    }
}

// ---------------------------------------------------------------------------------------
// Game modes
// ---------------------------------------------------------------------------------------

/// The numbers of a game mode. A game usually keeps them in a `mode.json` file in its
/// folder ([`ModeConfig::from_json`]; MCP tools and the editor can edit it there).
///
/// Times are in **ticks** (64 per second): the simulation never reads the wall clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct ModeConfig {
    /// The match ends when a player (team modes: a team) reaches this score. 0 = none.
    pub score_limit: i32,
    /// The match ends after this many ticks of play. 0 = none.
    pub time_limit_ticks: u32,
    /// Warmup before each match (kills don't count). 0 = start right away.
    pub warmup_ticks: u32,
    /// How long the end-of-match scoreboard stays before the next match.
    pub end_ticks: u32,
    /// Ticks from death to respawn.
    #[reflect(range(1, 100000))]
    pub respawn_ticks: u32,
    /// 0 = free for all; 2..=4 = that many teams.
    #[reflect(range(0, 4))]
    pub teams: u8,
    /// Can team mates hurt each other (team modes)?
    pub friendly_fire: bool,
    /// Warmup waits for at least this many players.
    pub min_players: u8,
}

impl Default for ModeConfig {
    fn default() -> Self {
        Self {
            score_limit: 20,
            time_limit_ticks: 10 * 60 * 64,
            warmup_ticks: 10 * 64,
            end_ticks: 8 * 64,
            respawn_ticks: lg_engine::combat::RESPAWN_TICKS,
            teams: 0,
            friendly_fire: false,
            min_players: 1,
        }
    }
}

impl ModeConfig {
    /// Parse a mode file (`{"score_limit": 30, ...}`; missing fields: defaults).
    ///
    /// # Errors
    /// Invalid JSON or a field of the wrong type / out of range.
    pub fn from_json(text: &str) -> Result<Self, String> {
        lg_reflect::from_json(text).map_err(|e| e.to_string())
    }

    /// Load a mode file from disk.
    ///
    /// # Errors
    /// Unreadable file or [`ModeConfig::from_json`] errors (the message names the file).
    pub fn load(path: impl AsRef<std::path::Path>) -> anyhow::Result<Self> {
        let path = path.as_ref();
        let text = std::fs::read_to_string(path)
            .map_err(|e| anyhow::anyhow!("cannot read {}: {e}", path.display()))?;
        Self::from_json(&text).map_err(|e| anyhow::anyhow!("{}: {e}", path.display()))
    }
}

/// Who won a match.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Winner {
    Player(u32),
    Team(u8),
    Draw,
}

/// A game mode: the scoring and win rules. The match flow around it (warmup -> playing
/// -> match end -> next match, respawn delay, friendly fire, team assignment, freezing
/// the scores) is the same for every mode and lives in [`ModeRules`], which turns a
/// `GameMode` into a [`GamePlugin`]:
///
/// ```
/// use lg_game::rules::{GameMode, KillEvent, ModeConfig, ModeRules, ServerCtx, Winner};
///
/// /// Most kills wins; suicides cost nothing.
/// struct KillCount(ModeConfig);
/// impl GameMode for KillCount {
///     fn name(&self) -> &str {
///         "Kill count"
///     }
///     fn config(&self) -> &ModeConfig {
///         &self.0
///     }
///     fn score_kill(&self, ctx: &mut ServerCtx<'_>, kill: &KillEvent) {
///         if !kill.is_suicide() {
///             ctx.add_score(kill.killer, 1);
///         }
///     }
/// }
/// let game = lg_game::Game::new("G", ".").with_plugin(ModeRules::new(KillCount(ModeConfig::default())));
/// assert_eq!(game.plugins.len(), 1);
/// ```
pub trait GameMode: Send + Sync + 'static {
    /// Shown on the scoreboard.
    fn name(&self) -> &str;

    fn config(&self) -> &ModeConfig;

    /// Points for a kill during play. Default (deathmatch): killer +1, suicide -1.
    fn score_kill(&self, ctx: &mut ServerCtx<'_>, kill: &KillEvent) {
        if kill.is_suicide() {
            ctx.add_score(kill.victim, -1);
        } else {
            ctx.add_score(kill.killer, 1);
        }
    }

    /// The team of a joining player (team modes). Default: the smallest team (lowest
    /// number on a tie); 0 in free-for-all.
    fn pick_team(&self, ctx: &mut ServerCtx<'_>, player: u32) -> u8 {
        let teams = self.config().teams;
        if teams == 0 {
            return 0;
        }
        let mut counts = vec![0usize; usize::from(teams)];
        for p in ctx.players() {
            let t = ctx.team(p);
            if p != player && t >= 1 && t <= teams {
                counts[usize::from(t - 1)] += 1;
            }
        }
        let best = (0..counts.len())
            .min_by_key(|&i| (counts[i], i))
            .unwrap_or(0);
        best as u8 + 1
    }

    /// The winner if the match must end now (`time_up`: the time limit ran out, so the
    /// leader wins or it's a draw), or `None` to keep playing. Default: the score limit
    /// rule on players (free-for-all) or team scores (team modes).
    fn check_winner(&self, ctx: &mut ServerCtx<'_>, time_up: bool) -> Option<Winner> {
        let cfg = self.config();
        let limit = cfg.score_limit;
        if cfg.teams > 0 {
            let scores = ctx
                .find::<MatchState>()
                .and_then(|e| ctx.world.get::<MatchState>(e))
                .map(|m| m.team_scores.clone())
                .unwrap_or_default();
            let best = scores.iter().copied().max()?;
            let leaders: Vec<usize> = (0..scores.len()).filter(|&i| scores[i] == best).collect();
            let reached = limit > 0 && best >= limit;
            return (reached || time_up).then(|| match leaders.as_slice() {
                [one] => Winner::Team(*one as u8 + 1),
                _ => Winner::Draw,
            });
        }
        let players = ctx.players();
        let best = players.iter().map(|&p| ctx.score(p).score).max()?;
        let leaders: Vec<u32> = players
            .into_iter()
            .filter(|&p| ctx.score(p).score == best)
            .collect();
        let reached = limit > 0 && best >= limit;
        let winner = match leaders.as_slice() {
            [one] => Winner::Player(*one),
            _ => Winner::Draw,
        };
        (reached || time_up).then_some(winner)
    }
}

/// The match flow of any [`GameMode`], as a [`GamePlugin`]: see [`GameMode`].
///
/// State machine (in [`MatchState::phase`], replicated):
///
/// ```text
///  Warmup --(warmup_ticks over, >= min_players)--> Playing
///  Playing --(score limit / time limit)----------> Ended (winner set, damage off)
///  Ended --(end_ticks over)----------------------> Warmup (or Playing if no warmup)
///                                                  scores reset, everyone respawns
/// ```
pub struct ModeRules<M: GameMode> {
    mode: M,
}

impl<M: GameMode> ModeRules<M> {
    #[must_use]
    pub fn new(mode: M) -> Self {
        Self { mode }
    }

    #[must_use]
    pub fn mode(&self) -> &M {
        &self.mode
    }

    fn match_entity(ctx: &mut ServerCtx<'_>) -> Option<Entity> {
        ctx.find::<MatchState>()
    }

    fn state(ctx: &mut ServerCtx<'_>) -> Option<MatchState> {
        let e = Self::match_entity(ctx)?;
        ctx.world.get::<MatchState>(e).cloned()
    }

    fn set_state(ctx: &mut ServerCtx<'_>, f: impl FnOnce(&mut MatchState)) {
        if let Some(e) = Self::match_entity(ctx)
            && let Some(m) = ctx.world.get_mut::<MatchState>(e)
        {
            f(m);
        }
    }

    fn end_tick(now: Tick, ticks: u32) -> u32 {
        if ticks == 0 { 0 } else { now.0 + ticks }
    }

    /// Start a match (from warmup or right away): scores to zero, everyone respawns.
    fn start_playing(&self, ctx: &mut ServerCtx<'_>) {
        let cfg = *self.mode.config();
        ctx.reset_scores();
        for p in ctx.players() {
            ctx.respawn(p);
        }
        let end = Self::end_tick(ctx.tick, cfg.time_limit_ticks);
        Self::set_state(ctx, |m| {
            m.phase = MatchPhase::Playing;
            m.phase_end_tick = end;
            m.team_scores = vec![0; usize::from(cfg.teams)];
            m.winner_player = None;
            m.winner_team = None;
        });
        log::info!("{}: match started", self.mode.name());
    }

    fn start_warmup(&self, ctx: &mut ServerCtx<'_>) {
        let cfg = *self.mode.config();
        ctx.reset_scores();
        for p in ctx.players() {
            ctx.respawn(p);
        }
        let end = Self::end_tick(ctx.tick, cfg.warmup_ticks.max(1));
        Self::set_state(ctx, |m| {
            m.phase = MatchPhase::Warmup;
            m.phase_end_tick = end;
            m.team_scores = vec![0; usize::from(cfg.teams)];
            m.winner_player = None;
            m.winner_team = None;
            m.match_number = m.match_number.wrapping_add(1);
        });
    }

    /// Recompute the team scores (the sum of the team's player scores: simple and always
    /// in sync) and end the match if someone reached the limit. Returns whether it ended.
    fn check_score_limit(&self, ctx: &mut ServerCtx<'_>) -> bool {
        let teams = self.mode.config().teams;
        if teams > 0 {
            let mut sums = vec![0i32; usize::from(teams)];
            for p in ctx.players() {
                let s = ctx.score(p);
                if s.team >= 1 && s.team <= teams {
                    sums[usize::from(s.team - 1)] += s.score;
                }
            }
            if Self::state(ctx).is_some_and(|m| m.team_scores != sums) {
                Self::set_state(ctx, |m| m.team_scores = sums);
            }
        }
        match self.mode.check_winner(ctx, false) {
            Some(w) => {
                self.end_match(ctx, w);
                true
            }
            None => false,
        }
    }

    fn end_match(&self, ctx: &mut ServerCtx<'_>, winner: Winner) {
        let end = Self::end_tick(ctx.tick, self.mode.config().end_ticks.max(1));
        Self::set_state(ctx, |m| {
            m.phase = MatchPhase::Ended;
            m.phase_end_tick = end;
            m.winner_player = match winner {
                Winner::Player(p) => Some(p),
                _ => None,
            };
            m.winner_team = match winner {
                Winner::Team(t) => Some(t),
                _ => None,
            };
        });
        log::info!("{}: match over, winner {winner:?}", self.mode.name());
    }
}

impl<M: GameMode> GamePlugin for ModeRules<M> {
    fn name(&self) -> &str {
        self.mode.name()
    }

    fn on_server_start(&self, ctx: &mut ServerCtx<'_>) {
        let cfg = *self.mode.config();
        ctx.set_respawn_delay(cfg.respawn_ticks);
        let warm = cfg.warmup_ticks > 0;
        ctx.world.spawn((MatchState {
            mode: self.mode.name().to_owned(),
            phase: if warm {
                MatchPhase::Warmup
            } else {
                MatchPhase::Playing
            },
            phase_end_tick: Self::end_tick(
                ctx.tick,
                if warm {
                    cfg.warmup_ticks
                } else {
                    cfg.time_limit_ticks
                },
            ),
            score_limit: cfg.score_limit,
            team_scores: vec![0; usize::from(cfg.teams)],
            winner_player: None,
            winner_team: None,
            match_number: 1,
        },));
    }

    fn on_player_join(&self, ctx: &mut ServerCtx<'_>, player: u32) {
        let team = self.mode.pick_team(ctx, player);
        ctx.set_team(player, team);
    }

    fn on_damage(&self, ctx: &mut ServerCtx<'_>, event: &mut DamageEvent) -> DamageVerdict {
        let phase = Self::state(ctx).map_or(MatchPhase::Playing, |m| m.phase);
        if phase == MatchPhase::Ended {
            return DamageVerdict::Cancel;
        }
        let cfg = self.mode.config();
        if cfg.teams > 0
            && !cfg.friendly_fire
            && event.attacker != event.victim
            && ctx.team(event.attacker) == ctx.team(event.victim)
        {
            return DamageVerdict::Cancel;
        }
        DamageVerdict::Apply
    }

    fn on_kill(&self, ctx: &mut ServerCtx<'_>, kill: &KillEvent) {
        if Self::state(ctx).is_some_and(|m| m.phase == MatchPhase::Playing) {
            self.mode.score_kill(ctx, kill);
            self.check_score_limit(ctx);
        }
    }

    fn on_tick(&self, ctx: &mut ServerCtx<'_>) {
        let Some(m) = Self::state(ctx) else {
            return;
        };
        let due = m.phase_end_tick != 0 && ctx.tick.0 >= m.phase_end_tick;
        // Points can come from anywhere (a game's own hooks: a jump pad, a flag capture),
        // not only kills: look at the score limit every tick of play.
        if m.phase == MatchPhase::Playing && !due && self.check_score_limit(ctx) {
            return;
        }
        match m.phase {
            MatchPhase::Warmup if due => {
                let enough = ctx.players().len() >= usize::from(self.mode.config().min_players);
                if enough {
                    self.start_playing(ctx);
                } else {
                    // Keep warming up; look again a second later.
                    let again = ctx.tick.0 + 64;
                    Self::set_state(ctx, |m| m.phase_end_tick = again);
                }
            }
            MatchPhase::Playing if due => {
                let w = self.mode.check_winner(ctx, true).unwrap_or(Winner::Draw);
                self.end_match(ctx, w);
            }
            MatchPhase::Ended if due => {
                if self.mode.config().warmup_ticks > 0 {
                    self.start_warmup(ctx);
                } else {
                    Self::set_state(ctx, |m| m.match_number = m.match_number.wrapping_add(1));
                    self.start_playing(ctx);
                }
            }
            _ => {}
        }
    }
}

// ---------------------------------------------------------------------------------------
// Scoreboard (client side)
// ---------------------------------------------------------------------------------------

/// One scoreboard line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ScoreRow {
    pub player: u32,
    pub team: u8,
    pub score: i32,
    pub kills: u16,
    pub deaths: u16,
}

/// What the scoreboard (Tab) shows, read from the replicated world on a client
/// ([`Scoreboard::from_world`]) or from the server's game world.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Scoreboard {
    /// `None` if the game has no [`MatchState`] (no mode installed).
    pub state: Option<MatchState>,
    /// Best first (score, then kills, then fewer deaths, then id).
    pub rows: Vec<ScoreRow>,
}

impl Scoreboard {
    /// Build from a world holding [`PlayerInfo`] + [`PlayerScore`] entities and (maybe)
    /// a [`MatchState`].
    #[must_use]
    pub fn from_world(world: &World) -> Self {
        let state = world
            .query_ref::<(Entity, &MatchState)>()
            .min_by_key(|(e, _)| *e)
            .map(|(_, m)| m.clone());
        let mut rows: Vec<ScoreRow> = world
            .query_ref::<(&PlayerInfo, &PlayerScore)>()
            .map(|(p, s)| ScoreRow {
                player: p.id,
                team: s.team,
                score: s.score,
                kills: s.kills,
                deaths: s.deaths,
            })
            .collect();
        rows.sort_by_key(|r| {
            (
                std::cmp::Reverse(r.score),
                std::cmp::Reverse(r.kills),
                r.deaths,
                r.player,
            )
        });
        Self { state, rows }
    }

    /// Seconds left in the current phase at server tick `now` (`None` = no limit).
    #[must_use]
    pub fn seconds_left(&self, now: Tick, tick_hz: u32) -> Option<u32> {
        let end = self.state.as_ref()?.phase_end_tick;
        (end != 0).then(|| end.saturating_sub(now.0).div_ceil(tick_hz.max(1)))
    }

    /// The scoreboard as text lines (the client's Tab overlay draws these; tests and the
    /// bot print them).
    #[must_use]
    pub fn lines(&self, now: Tick, tick_hz: u32, me: Option<u32>) -> Vec<String> {
        let mut out = Vec::new();
        if let Some(m) = &self.state {
            let phase = match m.phase {
                MatchPhase::Warmup => "WARMUP",
                MatchPhase::Playing => "PLAYING",
                MatchPhase::Ended => "MATCH OVER",
            };
            // Playing: time left; warmup / end screen: time until the (next) match.
            let label = if m.phase == MatchPhase::Playing {
                ""
            } else {
                "next "
            };
            let time = self
                .seconds_left(now, tick_hz)
                .map_or_else(String::new, |s| {
                    format!("  {label}{}:{:02}", s / 60, s % 60)
                });
            let limit = if m.score_limit > 0 {
                format!("  (to {})", m.score_limit)
            } else {
                String::new()
            };
            out.push(format!(
                "{}  #{}  {phase}{time}{limit}",
                m.mode, m.match_number
            ));
            if !m.team_scores.is_empty() {
                let teams: Vec<String> = m
                    .team_scores
                    .iter()
                    .enumerate()
                    .map(|(i, s)| format!("Team {}: {s}", i + 1))
                    .collect();
                out.push(teams.join("   "));
            }
            if m.phase == MatchPhase::Ended {
                out.push(match (m.winner_player, m.winner_team) {
                    (Some(p), _) => format!("WINNER: player {p}"),
                    (_, Some(t)) => format!("WINNER: team {t}"),
                    _ => "DRAW".to_owned(),
                });
            }
        }
        out.push(format!(
            "{:<12}{:>5}{:>7}{:>7}{:>7}",
            "PLAYER", "TEAM", "SCORE", "KILLS", "DEATHS"
        ));
        for r in &self.rows {
            let name = if Some(r.player) == me {
                format!("player {} *", r.player)
            } else {
                format!("player {}", r.player)
            };
            let team = if r.team == 0 {
                "-".to_owned()
            } else {
                r.team.to_string()
            };
            out.push(format!(
                "{name:<12}{team:>5}{:>7}{:>7}{:>7}",
                r.score, r.kills, r.deaths
            ));
        }
        out
    }
}

/// The server hooks of a plugin list, run in order. (Kept here so `GameServer` and the
/// tests call hooks the same way.)
pub(crate) fn run_damage_hooks(
    plugins: &[std::sync::Arc<dyn GamePlugin>],
    ctx: &mut ServerCtx<'_>,
    event: &mut DamageEvent,
) -> DamageVerdict {
    for p in plugins {
        if p.on_damage(ctx, event) == DamageVerdict::Cancel {
            return DamageVerdict::Cancel;
        }
    }
    DamageVerdict::Apply
}
