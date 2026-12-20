//! LightGo's optional **first-person-shooter kit**: ready-made game modes built only on
//! the engine's public gameplay API (`lg_game::rules`).
//!
//! - [`Deathmatch`]: free for all; a kill is +1, a suicide -1; first to the score limit
//!   (or the leader when time runs out) wins.
//! - [`TeamDeathmatch`]: 2..=4 teams; a player's points add to the team's; no friendly
//!   fire unless the mode file says so.
//!
//! ```no_run
//! # fn main() -> anyhow::Result<()> {
//! use lg_fpskit::GameModeExt;
//! let game = lg_game::Game::new("My Game", ".").with_mode_file("mode.json")?;
//! # Ok(()) }
//! ```
//!
//! # Why a separate crate
//!
//! The engine (`lg_game`) owns the *mechanism*: the server hooks, the replicated
//! [`MatchState`](lg_game::MatchState) and scores, and the generic match flow
//! ([`ModeRules`]: warmup, playing, end, next match). Which modes exist and how they
//! score is shooter *policy*: a racing or co-op game wants none of it. Keeping the modes
//! here means:
//!
//! - games opt in (one dependency), and the engine core does not grow with every mode;
//! - this crate is the worked example of a gameplay plugin crate: it uses nothing a game
//!   project couldn't use itself, so a game can copy a mode and change it;
//! - later shooter-only rules (capture the flag, the weapon set, the aim bot) have an
//!   obvious home outside the core.
//!
//! Modes run only on the server (`GamePlugin` hooks; see `lg_game::project`): clients
//! never predict scores, they read the replicated state.

use std::path::Path;
use std::sync::Arc;

use lg_game::rules::{GameMode, KillEvent, ModeConfig, ModeRules, ServerCtx};
use lg_game::{Game, GamePlugin};

/// Free-for-all deathmatch. Its scoring is [`GameMode`]'s default.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct Deathmatch {
    pub config: ModeConfig,
}

impl GameMode for Deathmatch {
    fn name(&self) -> &str {
        "Deathmatch"
    }

    fn config(&self) -> &ModeConfig {
        &self.config
    }
}

/// Team deathmatch: like [`Deathmatch`], but players join the smallest team, team
/// mates can't hurt each other (unless `friendly_fire`), and killing a team mate costs a
/// point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TeamDeathmatch {
    pub config: ModeConfig,
}

impl Default for TeamDeathmatch {
    fn default() -> Self {
        Self {
            config: ModeConfig {
                teams: 2,
                score_limit: 50,
                ..ModeConfig::default()
            },
        }
    }
}

impl GameMode for TeamDeathmatch {
    fn name(&self) -> &str {
        "Team Deathmatch"
    }

    fn config(&self) -> &ModeConfig {
        &self.config
    }

    fn score_kill(&self, ctx: &mut ServerCtx<'_>, kill: &KillEvent) {
        let team_kill = ctx.team(kill.killer) == ctx.team(kill.victim);
        if kill.is_suicide() {
            ctx.add_score(kill.victim, -1);
        } else if team_kill {
            ctx.add_score(kill.killer, -1);
        } else {
            ctx.add_score(kill.killer, 1);
        }
    }
}

/// A deathmatch with these numbers, as a plugin for `Game::with_plugin`.
#[must_use]
pub fn deathmatch(config: ModeConfig) -> ModeRules<Deathmatch> {
    ModeRules::new(Deathmatch {
        config: ModeConfig { teams: 0, ..config },
    })
}

/// A team deathmatch with these numbers (`teams` 0 or 1 becomes 2).
#[must_use]
pub fn team_deathmatch(config: ModeConfig) -> ModeRules<TeamDeathmatch> {
    ModeRules::new(TeamDeathmatch {
        config: ModeConfig {
            teams: config.teams.clamp(2, 4),
            ..config
        },
    })
}

/// The mode a [`ModeConfig`] describes: [`TeamDeathmatch`] if it has teams, else
/// [`Deathmatch`].
#[must_use]
pub fn mode_for(config: ModeConfig) -> Arc<dyn GamePlugin> {
    if config.teams >= 2 {
        Arc::new(team_deathmatch(config))
    } else {
        Arc::new(deathmatch(config))
    }
}

/// Load a mode file (`ModeConfig` JSON; see [`ModeConfig::from_json`]) and pick the mode
/// with [`mode_for`].
///
/// # Errors
/// Unreadable file, bad JSON or out-of-range numbers (the message names the file).
pub fn load_mode(path: impl AsRef<Path>) -> anyhow::Result<Arc<dyn GamePlugin>> {
    Ok(mode_for(ModeConfig::load(path)?))
}

/// `Game` builder methods for the kit's modes.
pub trait GameModeExt: Sized {
    /// Add the mode described by the mode file `path` (relative to the game's root).
    ///
    /// # Errors
    /// See [`load_mode`].
    fn with_mode_file(self, path: impl AsRef<Path>) -> anyhow::Result<Self>;
}

impl GameModeExt for Game {
    fn with_mode_file(self, path: impl AsRef<Path>) -> anyhow::Result<Self> {
        let mode = load_mode(self.root.join(path))?;
        Ok(self.with_plugin_arc(mode))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mode_files_pick_the_mode() {
        let dm = mode_for(ModeConfig::from_json(r#"{"score_limit": 5}"#).unwrap());
        assert_eq!(dm.name(), "Deathmatch");
        let tdm = mode_for(ModeConfig::from_json(r#"{"teams": 2}"#).unwrap());
        assert_eq!(tdm.name(), "Team Deathmatch");
        assert!(ModeConfig::from_json(r#"{"teams": 9}"#).is_err());
        assert_eq!(
            team_deathmatch(ModeConfig::default()).mode().config.teams,
            2
        );
    }
}
