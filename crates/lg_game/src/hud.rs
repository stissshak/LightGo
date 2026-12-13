//! What the HUD shows, as plain data.
//!
//! [`CombatHud`] is produced by [`NetSession::hud`](crate::NetSession::hud) every frame. It
//! knows nothing about drawing: the renderer's HUD overlay (another crate's job) turns it
//! into text and shapes. Keeping it plain data means the headless bot and the tests can
//! check exactly what a player would see.
//!
//! Ages are in seconds of *real* (frame) time since the client learned about the event:
//! UI fades are presentation, not gameplay, so wall-clock time is fine here.

/// One hit marker (you hit someone).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitMarker {
    pub victim: u32,
    pub damage: u8,
    pub headshot: bool,
    /// This hit killed them (draw the marker red / bigger).
    pub killed: bool,
    pub age_secs: f32,
}

/// One kill feed line: "killer \[weapon\] victim".
#[derive(Debug, Clone, PartialEq)]
pub struct KillFeedEntry {
    pub killer: u32,
    pub victim: u32,
    pub weapon: &'static str,
    pub headshot: bool,
    /// You are the killer or the victim (highlight the line).
    pub involves_you: bool,
    pub age_secs: f32,
}

/// Recent damage you took (for a direction indicator / red flash).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DamageTaken {
    pub attacker: u32,
    pub damage: u8,
    pub age_secs: f32,
}

/// Everything the HUD needs for one frame.
#[derive(Debug, Clone, PartialEq, Default)]
pub struct CombatHud {
    /// Our player id, once connected.
    pub player_id: Option<u32>,
    pub health: u8,
    pub max_health: u8,
    pub alive: bool,
    /// Seconds until respawn while dead.
    pub respawn_in_secs: Option<f32>,
    /// Selected weapon slot (0 = rifle, 1 = launcher) and its name.
    pub weapon_slot: u8,
    pub weapon_name: &'static str,
    /// Rounds in the magazine (predicted: drops the instant you fire) / magazine size.
    pub ammo: u8,
    pub magazine: u8,
    /// Reserve rounds of the selected weapon (finite since pickups: refill from ammo
    /// items).
    pub reserve: u8,
    /// Armor points (0..=100; absorbs 2/3 of damage).
    pub armor: u8,
    /// Bit `i`: weapon `i` owned (draw unowned slots greyed out).
    pub owned_weapons: u8,
    pub reloading: bool,
    /// 0..1 while reloading.
    pub reload_progress: f32,
    pub kills: u16,
    pub deaths: u16,
    /// Hit markers from the last [`HIT_MARKER_SECS`], oldest first.
    pub hit_markers: Vec<HitMarker>,
    /// Kill feed lines from the last [`KILL_FEED_SECS`], oldest first (at most
    /// [`KILL_FEED_LINES`]).
    pub kill_feed: Vec<KillFeedEntry>,
    /// Damage taken in the last [`DAMAGE_TAKEN_SECS`].
    pub damage_taken: Vec<DamageTaken>,
}

/// How long hit markers stay listed.
pub const HIT_MARKER_SECS: f32 = 0.5;
/// How long kill feed lines stay listed.
pub const KILL_FEED_SECS: f32 = 6.0;
/// Most kill feed lines shown at once.
pub const KILL_FEED_LINES: usize = 5;
/// How long damage taken stays listed.
pub const DAMAGE_TAKEN_SECS: f32 = 1.0;
