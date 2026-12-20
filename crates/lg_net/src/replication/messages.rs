//! The two replication messages and their wire formats.
//!
//! - [`InputMessage`] (client -> server, every tick): the last few inputs, so one lost
//!   packet costs nothing (the next one repeats the inputs).
//! - [`Snapshot`] (server -> client, every snapshot tick): the world as this client needs
//!   it, delta-compressed against a snapshot the client has confirmed it received. Since
//!   milestone 6 it also carries the own combat state ([`OwnCombat`]), projectiles
//!   ([`ProjectileState`]) and fast gameplay events ([`GameEvent`]: hit markers,
//!   explosions).
//! - [`ReliableMessage`] (server -> client, reliable channel): kill feed and respawns,
//!   things that must arrive exactly once but may be a little late.
//! - Since the gameplay framework (protocol 5) snapshots also carry the game's
//!   *replicated components* ([`NetEntity`], see `docs/learn/24-gameplay-framework.md`),
//!   and the connection starts with a welcome message (`super::welcome`).
//!
//! Both decoders treat the bytes as hostile: every read is bounds-checked, every count is
//! capped before allocating, unknown bits are rejected, and nothing panics (see the fuzz
//! test). The transport frames the payload (tells us where it starts and ends).
//!
//! # Why the own state is not quantized
//!
//! Prediction compares the client's predicted `MoveState` with the server's *bit for bit*
//! and, on a mismatch, re-simulates from the server's state. If we rounded the position to
//! 4 mm, the client would restart from a state the server never had, and the next
//! comparison would differ again: a correction every snapshot, forever. Velocity and the
//! sub-tick `eye_height` matter just as much (one bit of velocity error grows). So the own
//! state goes as raw `f32` bits: ~50 bytes once per snapshot is cheap, and delta
//! compression sends only the fields that changed (a player standing still costs 2 bytes).

use lg_core::Tick;
use lg_engine::combat::{MAX_ARMOR, MAX_HEALTH, MAX_OVERHEAL, MAX_WEAPONS, WeaponState};
use lg_engine::pickup::MAX_PICKUPS;
use lg_engine::{MoveState, PlayerInput};
use lg_math::Vec3;

use super::DecodeError;
use super::codec::{Reader, Writer};
use super::quant;

/// First byte of every replication message, so a channel can carry several kinds.
pub const MSG_INPUT: u8 = 1;
/// See [`MSG_INPUT`].
pub const MSG_SNAPSHOT: u8 = 2;
/// See [`MSG_INPUT`]: a kill feed entry ([`ReliableMessage::Kill`]).
pub const MSG_KILL: u8 = 3;
/// See [`MSG_INPUT`]: a player (re)spawned ([`ReliableMessage::Spawn`]).
pub const MSG_SPAWN: u8 = 4;
/// See [`MSG_INPUT`]: one part of the server's welcome (`super::welcome::Welcome`).
pub const MSG_WELCOME: u8 = 5;
/// See [`MSG_INPUT`]: the client's answer to the welcome (`super::welcome::Hello`).
pub const MSG_HELLO: u8 = 6;

/// Upper bound on inputs in one [`InputMessage`] (decode rejects more).
pub const MAX_INPUTS_PER_MESSAGE: usize = 16;
/// Upper bound on players in one [`Snapshot`] (decode rejects more). The game targets 16;
/// the wire format allows a margin.
pub const MAX_SNAPSHOT_PLAYERS: usize = 64;
/// Upper bound on projectiles in one [`Snapshot`].
pub const MAX_SNAPSHOT_PROJECTILES: usize = 64;
/// Upper bound on events in one [`Snapshot`] (the server sends at most the newest ones).
pub const MAX_SNAPSHOT_EVENTS: usize = 32;
/// A delta snapshot names its baseline as `tick - baseline_tick` in one byte.
pub const MAX_BASELINE_AGE: u32 = 255;
/// Upper bound on replicated entities in one [`Snapshot`] (decode rejects more).
pub const MAX_NET_ENTITIES: usize = 1024;
/// Upper bound on replicated components per entity.
pub const MAX_NET_COMPONENTS_PER_ENTITY: usize = 32;
/// Component indices are one byte on the wire: at most this many replicated component
/// *types* per game (the welcome's table).
pub const MAX_NET_COMPONENT_TYPES: usize = 255;
/// Largest encoded size of one replicated component (bytes).
pub const MAX_NET_COMPONENT_BYTES: usize = 512;

/// Bytes per input on the wire: `PlayerInput::to_bytes` minus its 4-byte tick (the ticks
/// of a message's inputs are consecutive, so only the newest is sent).
const INPUT_BODY_LEN: usize = PlayerInput::ENCODED_LEN - 4;

// ---------------------------------------------------------------------------------------
// InputMessage
// ---------------------------------------------------------------------------------------

/// Client -> server, sent every client tick.
///
/// Wire format:
///
/// | bytes | field                                                       |
/// |-------|-------------------------------------------------------------|
/// | 1     | [`MSG_INPUT`]                                               |
/// | 4     | `newest_tick` (u32)                                         |
/// | 4     | `last_snapshot` tick, `u32::MAX` = none yet                 |
/// | 1     | input count `n` (0..=16)                                    |
/// | 8 * n | inputs, oldest first; input `i` has tick `newest - (n-1-i)` |
///
/// With the default 8 inputs: 10 + 64 = **74 bytes** (~4.7 KB/s at 64 Hz, before the
/// transport's header). (Milestone 6 added one byte per input: `view_age`, for lag
/// compensation; it was 66 bytes before.)
#[derive(Debug, Clone, PartialEq, Default)]
pub struct InputMessage {
    /// Consecutive ticks, oldest first. The encoder trusts only the newest tick and
    /// numbers the rest backwards from it (see [`InputMessage::new`]).
    pub inputs: Vec<PlayerInput>,
    /// The newest snapshot tick the client has received *and decoded*. The server uses it
    /// as a delta baseline ack and, later, for lag compensation ("what did this player see
    /// when they fired?").
    pub last_snapshot: Option<Tick>,
}

impl InputMessage {
    /// Build from the newest inputs (at most [`MAX_INPUTS_PER_MESSAGE`] are kept). The
    /// ticks are renumbered to be consecutive, ending at the last input's tick.
    #[must_use]
    pub fn new(inputs: &[PlayerInput], last_snapshot: Option<Tick>) -> Self {
        let start = inputs.len().saturating_sub(MAX_INPUTS_PER_MESSAGE);
        let mut inputs = inputs[start..].to_vec();
        if let Some(newest) = inputs.last().map(|i| i.tick.0) {
            let n = inputs.len() as u32;
            for (i, input) in inputs.iter_mut().enumerate() {
                input.tick = Tick(newest.wrapping_sub(n - 1 - i as u32));
            }
        }
        Self {
            inputs,
            last_snapshot,
        }
    }

    #[must_use]
    pub fn newest_tick(&self) -> Option<Tick> {
        self.inputs.last().map(|i| i.tick)
    }

    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let n = self.inputs.len().min(MAX_INPUTS_PER_MESSAGE);
        let inputs = &self.inputs[self.inputs.len() - n..];
        let mut w = Writer::with_capacity(10 + n * INPUT_BODY_LEN);
        w.u8(MSG_INPUT);
        w.u32(inputs.last().map_or(0, |i| i.tick.0));
        w.u32(self.last_snapshot.map_or(u32::MAX, |t| t.0));
        w.u8(n as u8);
        for input in inputs {
            // Reuse lg_engine's 12-byte input encoding, minus the tick.
            w.bytes(&input.to_bytes()[4..]);
        }
        w.into_bytes()
    }

    /// # Errors
    /// [`DecodeError`] on any malformed input.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(bytes);
        let ty = r.u8()?;
        if ty != MSG_INPUT {
            return Err(DecodeError::WrongMessageType(ty));
        }
        let newest = r.u32()?;
        let last_snapshot = match r.u32()? {
            u32::MAX => None,
            t => Some(Tick(t)),
        };
        let n = usize::from(r.u8()?);
        if n > MAX_INPUTS_PER_MESSAGE {
            return Err(DecodeError::TooMany {
                what: "inputs",
                n,
                max: MAX_INPUTS_PER_MESSAGE,
            });
        }
        // Ticks below 0 would be nonsense (and would wrap): reject.
        if n > 0 && (newest as usize) < n - 1 {
            return Err(DecodeError::BadTick);
        }
        let mut inputs = Vec::with_capacity(n);
        for i in 0..n {
            let tick = newest - (n - 1 - i) as u32;
            let mut buf = [0u8; PlayerInput::ENCODED_LEN];
            buf[..4].copy_from_slice(&tick.to_le_bytes());
            buf[4..].copy_from_slice(r.take(INPUT_BODY_LEN)?);
            inputs.push(PlayerInput::from_bytes(&buf).map_err(DecodeError::Input)?);
        }
        r.finish()?;
        Ok(Self {
            inputs,
            last_snapshot,
        })
    }
}

// ---------------------------------------------------------------------------------------
// Snapshot
// ---------------------------------------------------------------------------------------

/// Another player as seen in a snapshot: quantized (see [`quant`]). Stored as integers so
/// "did it change?" is exact and deltas are small integers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RemotePlayer {
    /// The player's id (= the controlling client's id).
    pub id: u32,
    /// Feet position in 1/256 m units.
    pub pos: [i32; 3],
    pub yaw: u16,
    pub pitch: i16,
    pub crouched: bool,
    pub on_ground: bool,
    /// Dead players stay in the list (drawn lying down) with `alive == false`.
    pub alive: bool,
    /// Weapon in hand (index into the game's `WeaponTable`, < 128).
    pub weapon: u8,
    /// Shots fired, wrapping. When it changes between two snapshots the player fired
    /// (that many times): clients draw their tracers / muzzle flashes from it. One byte
    /// instead of a "fired" event per shot.
    pub fire_seq: u8,
    /// Teleports so far, wrapping (`MoveState::teleport_seq`). When it changes between
    /// two snapshots, interpolation snaps instead of sliding across the map.
    pub teleport_seq: u8,
}

impl RemotePlayer {
    /// From a movement state; alive, holding weapon 0, no shots yet (see
    /// [`RemotePlayer::with_combat`]).
    #[must_use]
    pub fn from_state(id: u32, s: &MoveState) -> Self {
        Self {
            id,
            pos: quant::quantize_pos(s.position),
            yaw: quant::quantize_yaw(s.yaw),
            pitch: quant::quantize_pitch(s.pitch),
            crouched: s.crouched,
            on_ground: s.on_ground,
            alive: true,
            weapon: 0,
            fire_seq: 0,
            teleport_seq: s.teleport_seq,
        }
    }

    /// Set the public combat fields.
    #[must_use]
    pub fn with_combat(self, c: PublicCombat) -> Self {
        Self {
            alive: c.alive,
            weapon: c.weapon & 0x7f,
            fire_seq: c.fire_seq,
            ..self
        }
    }

    #[must_use]
    pub fn position(&self) -> Vec3 {
        quant::dequantize_pos(self.pos)
    }

    #[must_use]
    pub fn yaw_rad(&self) -> f32 {
        quant::dequantize_yaw(self.yaw)
    }

    #[must_use]
    pub fn pitch_rad(&self) -> f32 {
        quant::dequantize_pitch(self.pitch)
    }
}

/// What everybody may know about a player's fighting state (see [`RemotePlayer`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PublicCombat {
    pub alive: bool,
    pub weapon: u8,
    pub fire_seq: u8,
}

impl Default for PublicCombat {
    fn default() -> Self {
        Self {
            alive: true,
            weapon: 0,
            fire_seq: 0,
        }
    }
}

/// The owning client's own combat state: lossless, because the client predicts the
/// weapon part and compares it with this exactly (like the own [`MoveState`]).
///
/// Health, death and the score are *not* predicted (only the server decides damage):
/// the client just shows them.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct OwnCombat {
    /// 0..=200 (above 100 is overheal, decaying 1/s).
    pub health: u8,
    /// 0..=100; absorbs 2/3 of damage (`lg_engine::combat::absorb_damage`).
    pub armor: u8,
    /// `Some(t)`: dead, respawns at the start of server tick `t`. `None`: alive.
    pub respawn_tick: Option<Tick>,
    pub weapon: WeaponState,
    pub kills: u16,
    pub deaths: u16,
}

impl Default for OwnCombat {
    fn default() -> Self {
        Self {
            health: MAX_HEALTH,
            armor: 0,
            respawn_tick: None,
            weapon: WeaponState::default(),
            kills: 0,
            deaths: 0,
        }
    }
}

impl OwnCombat {
    #[must_use]
    pub fn alive(&self) -> bool {
        self.respawn_tick.is_none()
    }
}

/// A projectile in a snapshot, quantized like remote players (4 mm, 1/64 m/s).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ProjectileState {
    /// Server id, unique among live projectiles.
    pub id: u16,
    pub weapon: u8,
    pub owner: u32,
    /// Fired on this tick. With `owner` it matches a client's *predicted* rocket to the
    /// server's real one.
    pub spawn_tick: Tick,
    pub pos: [i32; 3],
    pub vel: [i16; 3],
}

impl ProjectileState {
    #[must_use]
    pub fn position(&self) -> Vec3 {
        quant::dequantize_pos(self.pos)
    }

    #[must_use]
    pub fn velocity(&self) -> Vec3 {
        quant::dequantize_vel(self.vel)
    }
}

/// What happened (see [`GameEvent`]).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum GameEventKind {
    /// You hit `victim` (hit marker, hit sound). `killed`: that hit killed them.
    Hit {
        victim: u32,
        damage: u8,
        headshot: bool,
        killed: bool,
    },
    /// `attacker` hurt you (damage direction indicator).
    Hurt { attacker: u32, damage: u8 },
    /// Something exploded here (visual effect for everyone).
    Explosion { pos: [i32; 3], weapon: u8 },
    /// `player` took item `item` (index into the level's `PickupItems`). Sent to
    /// everyone: the taker plays the pickup sound and replays weapon/ammo grants on its
    /// weapon prediction; others may play a distant pickup sound. The item's *visibility*
    /// comes from [`ItemStates`], not from this event (events can be dropped when there
    /// are too many; the bitset is always right).
    Pickup { item: u8, player: u32 },
}

/// Availability of every pickup item of the level: bit `i` set = item `i` is there to
/// take. `count` items in total (<= [`MAX_PICKUPS`], so one `u64` is enough).
///
/// Delta coding: a snapshot carries this only when it differs from its baseline's (items
/// change a few times a minute, so nearly every snapshot spends 0 bytes on them); a full
/// snapshot carries it whenever `count > 0`. Wire: varint count + `ceil(count / 8)` bytes
/// (little-endian bits): 9 bytes for 64 items, worst case.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct ItemStates {
    pub count: u8,
    pub bits: u64,
}

impl ItemStates {
    /// All `count` items available (a fresh level).
    #[must_use]
    pub fn all(count: usize) -> Self {
        let count = count.min(MAX_PICKUPS);
        let bits = if count >= 64 {
            u64::MAX
        } else {
            (1u64 << count) - 1
        };
        Self {
            count: count as u8,
            bits,
        }
    }

    /// Is item `i` available? (`false` for indices past `count`.)
    #[must_use]
    pub fn available(&self, i: usize) -> bool {
        i < usize::from(self.count) && self.bits & (1u64 << i) != 0
    }

    pub fn set(&mut self, i: usize, available: bool) {
        if i < usize::from(self.count) {
            if available {
                self.bits |= 1u64 << i;
            } else {
                self.bits &= !(1u64 << i);
            }
        }
    }
}

/// A gameplay event carried *inside* snapshots (unreliable channel).
///
/// Why not the reliable channel? Hit markers must be fast: a reliable message stuck behind
/// a lost packet waits for its resend (one RTT or more), and a hit marker that shows up
/// 200 ms late is worse than useless. Instead the server repeats each event in every
/// snapshot until the client acks a snapshot that contained it (the delta-baseline ack we
/// already have), so a lost packet costs at most one snapshot interval, never a resend
/// timeout. The client drops repeats by tick (it only takes events newer than the
/// previous newest snapshot it processed).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct GameEvent {
    /// Server tick the event happened on.
    pub tick: Tick,
    pub kind: GameEventKind,
}

/// Messages on the reliable channel (server -> client).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReliableMessage {
    /// Kill feed: `killer` killed `victim` with `weapon` on `tick`. `killer == victim` is a
    /// suicide (own rocket).
    Kill {
        tick: Tick,
        killer: u32,
        victim: u32,
        weapon: u8,
        headshot: bool,
    },
    /// `player` (re)spawned on `tick`.
    Spawn { tick: Tick, player: u32 },
}

impl ReliableMessage {
    /// Wire format: `u8` type ([`MSG_KILL`] / [`MSG_SPAWN`]), `u32` tick, then
    /// Kill: varint killer, varint victim, u8 weapon, u8 flags (bit0 headshot);
    /// Spawn: varint player. 9-12 bytes.
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(12);
        match *self {
            Self::Kill {
                tick,
                killer,
                victim,
                weapon,
                headshot,
            } => {
                w.u8(MSG_KILL);
                w.u32(tick.0);
                w.varint(killer);
                w.varint(victim);
                w.u8(weapon);
                w.u8(u8::from(headshot));
            }
            Self::Spawn { tick, player } => {
                w.u8(MSG_SPAWN);
                w.u32(tick.0);
                w.varint(player);
            }
        }
        w.into_bytes()
    }

    /// # Errors
    /// [`DecodeError`] on malformed bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(bytes);
        let ty = r.u8()?;
        let tick = Tick(r.u32()?);
        let msg = match ty {
            MSG_KILL => {
                let killer = r.varint()?;
                let victim = r.varint()?;
                let weapon = r.u8()?;
                let flags = r.u8()?;
                if flags & !1 != 0 {
                    return Err(DecodeError::UnknownBits(flags));
                }
                Self::Kill {
                    tick,
                    killer,
                    victim,
                    weapon,
                    headshot: flags & 1 != 0,
                }
            }
            MSG_SPAWN => Self::Spawn {
                tick,
                player: r.varint()?,
            },
            other => return Err(DecodeError::WrongMessageType(other)),
        };
        r.finish()?;
        Ok(msg)
    }
}

/// One replicated entity as it travels in snapshots: its network id and its replicated
/// components, each as `(component index, encoded bytes)`, sorted by index.
///
/// `lg_net` does not know what the bytes mean: the component index points into the
/// table the server sent in its welcome (`super::welcome::Welcome::components`), and
/// `lg_game::replicate` turns the bytes back into ECS components with the game's
/// `#[derive(Replicate)]` code. Here they are opaque, which keeps this crate free of
/// game types and makes the delta rule trivially correct: a component is resent exactly
/// when its bytes differ from the baseline's.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct NetEntity {
    /// Server-assigned, never reused while the server runs (`lg_game::replicate::NetId`).
    pub id: u32,
    /// `(component index, bytes)`, ascending by index, indices unique.
    pub components: Vec<(u8, Vec<u8>)>,
}

impl NetEntity {
    /// The bytes of component `index`, if present.
    #[must_use]
    pub fn component(&self, index: u8) -> Option<&[u8]> {
        self.components
            .binary_search_by_key(&index, |(i, _)| *i)
            .ok()
            .map(|i| self.components[i].1.as_slice())
    }

    /// Encoded size of this entity when sent in full (bytes, an estimate within a byte
    /// or two of the real varints): used by the server's per-snapshot budget.
    #[must_use]
    pub fn full_size(&self) -> usize {
        4 + 2
            + self
                .components
                .iter()
                .map(|(_, b)| 3 + b.len())
                .sum::<usize>()
    }
}

/// Look up `id` in an id-sorted entity list.
fn find_entity(list: &[NetEntity], id: u32) -> Option<&NetEntity> {
    list.binary_search_by_key(&id, |e| e.id)
        .ok()
        .map(|i| &list[i])
}

/// What one client is told about the world at one server tick (the decoded, logical
/// form; the wire form may be a delta, see [`Snapshot::encode`]).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct Snapshot {
    /// Server tick this snapshot describes (state *after* simulating that tick).
    pub tick: Tick,
    /// The tick of the last input applied to this client's player; `own` is the state
    /// right after it. With our tick-aligned server this equals `tick` (see
    /// `docs/learn/06b-replication.md`), but the format doesn't assume it.
    pub last_processed_input: Tick,
    /// True if the server had no input from this client for `last_processed_input` and
    /// repeated the previous one. Prediction will (likely) be corrected.
    pub input_repeated: bool,
    /// `newest input tick received - tick` when the snapshot was built: how many ticks
    /// early this client's inputs arrive. The clock sync steers this toward its margin.
    /// `None` before the server has received any input.
    pub input_slack: Option<i8>,
    /// This client's own player, full precision. `None` if it has no player (spectating,
    /// dead, not yet spawned).
    pub own: Option<MoveState>,
    /// Every *other* player, sorted by id, ids unique.
    pub players: Vec<RemotePlayer>,
    /// This client's health, weapons and score. `None` before the game logic set it.
    pub own_combat: Option<OwnCombat>,
    /// Every live projectile, sorted by id, ids unique. Sent in full (not delta coded:
    /// they move every tick anyway, see the size notes on [`Snapshot::encode`]).
    pub projectiles: Vec<ProjectileState>,
    /// Recent events for this client, oldest first (see [`GameEvent`]).
    pub events: Vec<GameEvent>,
    /// Which pickup items are on the floor (see [`ItemStates`]; delta coded).
    pub items: ItemStates,
    /// The game's replicated entities this client may see, sorted by id (see
    /// [`NetEntity`]; delta coded per component against the baseline).
    pub replicated: Vec<NetEntity>,
}

// Own-state field mask bits.
const OWN_POS: u8 = 1 << 0;
const OWN_VEL: u8 = 1 << 1;
const OWN_YAW: u8 = 1 << 2;
const OWN_PITCH: u8 = 1 << 3;
const OWN_NORMAL: u8 = 1 << 4;
const OWN_EYE: u8 = 1 << 5;
/// Gameplay-volume state: `trigger_cooldown` (u16) + `teleport_seq` (u8).
const OWN_TRIGGERS: u8 = 1 << 6;
const OWN_ALL: u8 = 0b111_1111;
// Own-state bool bits.
const OWN_ON_GROUND: u8 = 1 << 0;
const OWN_CROUCHED: u8 = 1 << 1;
const OWN_JUMP_HELD: u8 = 1 << 2;
const OWN_BOOLS: u8 = 0b111;

// Snapshot header flags.
const SNAP_HAS_OWN: u8 = 1 << 0;
const SNAP_INPUT_REPEATED: u8 = 1 << 1;
const SNAP_HAS_SLACK: u8 = 1 << 2;
const SNAP_HAS_COMBAT: u8 = 1 << 3;
/// Item states differ from the baseline's (or full snapshot with items): they follow.
const SNAP_HAS_ITEMS: u8 = 1 << 4;
/// Replicated entities differ from the baseline's: the changes follow (protocol 5).
const SNAP_HAS_REPLICATED: u8 = 1 << 5;
const SNAP_FLAGS: u8 = 0b11_1111;
/// Replicated entity entry flag: the entity is gone (no component lists follow).
const NE_DESPAWNED: u8 = 1 << 0;

// Remote player masks. Full form: only the two bool bits. Delta form: changed fields + bools.
const RP_X: u8 = 1 << 0;
const RP_Y: u8 = 1 << 1;
const RP_Z: u8 = 1 << 2;
const RP_YAW: u8 = 1 << 3;
const RP_PITCH: u8 = 1 << 4;
const RP_CROUCHED: u8 = 1 << 5;
const RP_ON_GROUND: u8 = 1 << 6;
/// Delta form only: the three "extra" bytes (alive + weapon, fire_seq, teleport_seq)
/// follow. (Full form: always present.)
const RP_COMBAT: u8 = 1 << 7;
/// Combat byte: bit 7 = alive, bits 0-6 = weapon.
const RP_ALIVE: u8 = 1 << 7;

// Event types.
const EV_HIT: u8 = 1;
const EV_HURT: u8 = 2;
const EV_EXPLOSION: u8 = 3;
const EV_PICKUP: u8 = 4;
const EV_HIT_HEADSHOT: u8 = 1 << 0;
const EV_HIT_KILLED: u8 = 1 << 1;
const RP_BOOLS: u8 = RP_CROUCHED | RP_ON_GROUND;

/// Bitwise field equality (`==` on f32 says `0.0 == -0.0`, which is not "the same bits").
fn same_bits(a: f32, b: f32) -> bool {
    a.to_bits() == b.to_bits()
}

fn same_vec(a: Vec3, b: Vec3) -> bool {
    same_bits(a.x, b.x) && same_bits(a.y, b.y) && same_bits(a.z, b.z)
}

/// Bit-for-bit equality of two movement states: what prediction compares.
#[must_use]
pub fn move_state_bits_eq(a: &MoveState, b: &MoveState) -> bool {
    same_vec(a.position, b.position)
        && same_vec(a.velocity, b.velocity)
        && same_bits(a.yaw, b.yaw)
        && same_bits(a.pitch, b.pitch)
        && same_vec(a.ground_normal, b.ground_normal)
        && same_bits(a.eye_height, b.eye_height)
        && a.on_ground == b.on_ground
        && a.crouched == b.crouched
        && a.jump_held == b.jump_held
        && a.trigger_cooldown == b.trigger_cooldown
        && a.teleport_seq == b.teleport_seq
}

fn rp_combat(p: &RemotePlayer) -> u8 {
    (p.weapon & 0x7f) | if p.alive { RP_ALIVE } else { 0 }
}

fn rp_bools(p: &RemotePlayer) -> u8 {
    let mut m = 0;
    if p.crouched {
        m |= RP_CROUCHED;
    }
    if p.on_ground {
        m |= RP_ON_GROUND;
    }
    m
}

/// Look up `id` in a slice sorted by id.
fn find_player(players: &[RemotePlayer], id: u32) -> Option<&RemotePlayer> {
    players
        .binary_search_by_key(&id, |p| p.id)
        .ok()
        .map(|i| &players[i])
}

impl Snapshot {
    /// Encode, delta-compressed against `baseline` if given (and usable: older than this
    /// snapshot by 1..=[`MAX_BASELINE_AGE`] ticks; otherwise a full snapshot is written).
    ///
    /// Wire format:
    ///
    /// ```text
    /// u8      MSG_SNAPSHOT
    /// u32     tick
    /// u8      baseline age (tick - baseline tick); 0 = full snapshot, no baseline
    /// varint  tick - last_processed_input
    /// u8      flags: bit0 own present, bit1 input repeated, bit2 slack present,
    ///         bit3 combat present, bit4 item states present, bit5 replicated changes
    /// [i8]    input slack (if bit2)
    /// [own]   (if bit0) u8 field mask, u8 bools, then each masked field as raw f32 bits:
    ///         position(12) velocity(12) yaw(4) pitch(4) ground_normal(12) eye_height(4)
    ///         then (mask bit6) u16 trigger_cooldown + u8 teleport_seq (protocol 3)
    ///         Fields missing from the mask equal the baseline's own state (or the
    ///         default state if the baseline has none).
    /// varint  removed count, then that many ids (varint, ascending): players in the
    ///         baseline that are gone now
    /// varint  entry count, then entries ascending by id:
    ///         varint id, then
    ///         - id not in baseline (new/full): u8 bools, zigzag x, y, z, u16 yaw, i16 pitch
    ///         - id in baseline (delta):        u8 mask (changed fields + bools), then
    ///           zigzag(new - old) for each changed field
    ///         players in the baseline that did not change at all are omitted.
    ///         Full entries end with 3 extra bytes (bit7 alive + weapon, fire_seq,
    ///         teleport_seq); delta entries carry them only if mask bit7 is set.
    /// [combat] (if flags bit3) u8 health, u8 armor, u8 dead flag,
    ///         [zigzag respawn tick - tick], weapon: u8 slot, u8 owned bits,
    ///         u8 n (weapons sent, <= 7; trailing all-zero ones are left out),
    ///         (u8 ammo, u8 reserve) per sent weapon, u8 cooldown, u8 reload_left,
    ///         u8 spray, u8 since_shot; varint kills, varint deaths
    /// [items] (if flags bit4) varint count, ceil(count / 8) bytes of availability bits
    /// [replicated] (if flags bit5) varint count of changed entities, ascending by id:
    ///         varint id, u8 flags (bit0 despawned); if not despawned:
    ///         u8 n_set, n_set x (u8 component index, varint len, len bytes),
    ///         u8 n_unset, n_unset x u8 component index (removed components).
    ///         An id not in the baseline is a new entity (n_unset = 0). Entities and
    ///         components equal to the baseline's are omitted.
    /// varint  projectile count, then ascending by id: u16 id, u8 weapon, varint owner,
    ///         varint (tick - spawn tick), zigzag x y z (1/256 m), i16 vx vy vz (1/64 m/s)
    /// varint  event count, then each: u8 type, varint (tick - event tick), payload
    ///         (hit: varint victim, u8 damage, u8 flags; hurt: varint attacker, u8 damage;
    ///         explosion: zigzag x y z, u8 weapon; pickup: u8 item, varint player)
    /// ```
    ///
    /// Size budget: the whole snapshot must fit one message (1174 bytes, see
    /// `transport::MAX_MESSAGE_SIZE`). Worst case measured in `lg_game`'s tests: 16
    /// players + 20 rockets + events + 64 pickup items, full (no baseline).
    #[must_use]
    pub fn encode(&self, baseline: Option<&Snapshot>) -> Vec<u8> {
        let baseline =
            baseline.filter(|b| b.tick < self.tick && self.tick.0 - b.tick.0 <= MAX_BASELINE_AGE);
        let mut w = Writer::with_capacity(64 + self.players.len() * 16);
        w.u8(MSG_SNAPSHOT);
        w.u32(self.tick.0);
        w.u8(baseline.map_or(0, |b| (self.tick.0 - b.tick.0) as u8));
        w.varint(self.tick.0.wrapping_sub(self.last_processed_input.0));
        let mut flags = 0;
        if self.own.is_some() {
            flags |= SNAP_HAS_OWN;
        }
        if self.input_repeated {
            flags |= SNAP_INPUT_REPEATED;
        }
        if self.input_slack.is_some() {
            flags |= SNAP_HAS_SLACK;
        }
        if self.own_combat.is_some() {
            flags |= SNAP_HAS_COMBAT;
        }
        let base_items = baseline.map(|b| b.items).unwrap_or_default();
        if self.items != base_items {
            flags |= SNAP_HAS_ITEMS;
        }
        let empty_ents: &[NetEntity] = &[];
        let base_ents = baseline.map_or(empty_ents, |b| &b.replicated);
        if self.replicated != base_ents {
            flags |= SNAP_HAS_REPLICATED;
        }
        w.u8(flags);
        if let Some(slack) = self.input_slack {
            w.i8(slack);
        }

        if let Some(own) = &self.own {
            let base = baseline.and_then(|b| b.own);
            encode_own(&mut w, own, base.as_ref());
        }
        if let Some(c) = &self.own_combat {
            encode_combat(&mut w, c, self.tick);
        }
        if flags & SNAP_HAS_ITEMS != 0 {
            let count = usize::from(self.items.count).min(MAX_PICKUPS);
            w.varint(count as u32);
            let bytes = self.items.bits.to_le_bytes();
            w.bytes(&bytes[..count.div_ceil(8)]);
        }
        if flags & SNAP_HAS_REPLICATED != 0 {
            encode_replicated(&mut w, &self.replicated, base_ents);
        }

        // Players: removed ids, then new/changed entries. Both lists are merges of two
        // id-sorted lists.
        let empty: &[RemotePlayer] = &[];
        let base_players = baseline.map_or(empty, |b| &b.players);
        let removed: Vec<u32> = base_players
            .iter()
            .filter(|b| find_player(&self.players, b.id).is_none())
            .map(|b| b.id)
            .collect();
        w.varint(removed.len() as u32);
        for id in removed {
            w.varint(id);
        }

        let mut entries = Writer::default();
        let mut n_entries = 0u32;
        for p in &self.players {
            match find_player(base_players, p.id) {
                None => {
                    entries.varint(p.id);
                    entries.u8(rp_bools(p));
                    for axis in p.pos {
                        entries.zigzag(axis);
                    }
                    entries.u16(p.yaw);
                    entries.i16(p.pitch);
                    entries.u8(rp_combat(p));
                    entries.u8(p.fire_seq);
                    entries.u8(p.teleport_seq);
                    n_entries += 1;
                }
                Some(old) if old == p => {} // unchanged: omitted
                Some(old) => {
                    let mut mask = rp_bools(p);
                    for (i, bit) in [RP_X, RP_Y, RP_Z].into_iter().enumerate() {
                        if p.pos[i] != old.pos[i] {
                            mask |= bit;
                        }
                    }
                    if p.yaw != old.yaw {
                        mask |= RP_YAW;
                    }
                    if p.pitch != old.pitch {
                        mask |= RP_PITCH;
                    }
                    if rp_combat(p) != rp_combat(old)
                        || p.fire_seq != old.fire_seq
                        || p.teleport_seq != old.teleport_seq
                    {
                        mask |= RP_COMBAT;
                    }
                    entries.varint(p.id);
                    entries.u8(mask);
                    for (i, bit) in [RP_X, RP_Y, RP_Z].into_iter().enumerate() {
                        if mask & bit != 0 {
                            entries.zigzag(p.pos[i].wrapping_sub(old.pos[i]));
                        }
                    }
                    if mask & RP_YAW != 0 {
                        // Wrapping difference as i16: turning from 65535 to 0 is +1.
                        entries.zigzag(i32::from(p.yaw.wrapping_sub(old.yaw) as i16));
                    }
                    if mask & RP_PITCH != 0 {
                        entries.zigzag(i32::from(p.pitch.wrapping_sub(old.pitch)));
                    }
                    if mask & RP_COMBAT != 0 {
                        entries.u8(rp_combat(p));
                        entries.u8(p.fire_seq);
                        entries.u8(p.teleport_seq);
                    }
                    n_entries += 1;
                }
            }
        }
        w.varint(n_entries);
        w.bytes(&entries.into_bytes());

        w.varint(self.projectiles.len().min(MAX_SNAPSHOT_PROJECTILES) as u32);
        for p in self.projectiles.iter().take(MAX_SNAPSHOT_PROJECTILES) {
            w.u16(p.id);
            w.u8(p.weapon);
            w.varint(p.owner);
            w.varint(self.tick.0.saturating_sub(p.spawn_tick.0));
            for axis in p.pos {
                w.zigzag(axis);
            }
            for axis in p.vel {
                w.i16(axis);
            }
        }

        // The newest events if there are too many (old ones are the likeliest to have
        // been seen already).
        let skip = self.events.len().saturating_sub(MAX_SNAPSHOT_EVENTS);
        w.varint((self.events.len() - skip) as u32);
        for e in &self.events[skip..] {
            let back = self.tick.0.saturating_sub(e.tick.0);
            match e.kind {
                GameEventKind::Hit {
                    victim,
                    damage,
                    headshot,
                    killed,
                } => {
                    w.u8(EV_HIT);
                    w.varint(back);
                    w.varint(victim);
                    w.u8(damage);
                    let mut f = 0;
                    if headshot {
                        f |= EV_HIT_HEADSHOT;
                    }
                    if killed {
                        f |= EV_HIT_KILLED;
                    }
                    w.u8(f);
                }
                GameEventKind::Hurt { attacker, damage } => {
                    w.u8(EV_HURT);
                    w.varint(back);
                    w.varint(attacker);
                    w.u8(damage);
                }
                GameEventKind::Explosion { pos, weapon } => {
                    w.u8(EV_EXPLOSION);
                    w.varint(back);
                    for axis in pos {
                        w.zigzag(axis);
                    }
                    w.u8(weapon);
                }
                GameEventKind::Pickup { item, player } => {
                    w.u8(EV_PICKUP);
                    w.varint(back);
                    w.u8(item);
                    w.varint(player);
                }
            }
        }
        w.into_bytes()
    }

    /// Read just the tick and the baseline tick (if delta) from encoded bytes, so the
    /// receiver can find the baseline before decoding.
    ///
    /// # Errors
    /// [`DecodeError`] if the header is malformed.
    pub fn peek_header(bytes: &[u8]) -> Result<(Tick, Option<Tick>), DecodeError> {
        let mut r = Reader::new(bytes);
        let ty = r.u8()?;
        if ty != MSG_SNAPSHOT {
            return Err(DecodeError::WrongMessageType(ty));
        }
        let tick = r.u32()?;
        let age = u32::from(r.u8()?);
        let baseline = if age == 0 {
            None
        } else {
            Some(Tick(tick.checked_sub(age).ok_or(DecodeError::BadTick)?))
        };
        Ok((Tick(tick), baseline))
    }

    /// Decode. `baseline` must be the snapshot named by the header (see
    /// [`Snapshot::peek_header`]); pass `None` for a full snapshot.
    ///
    /// # Errors
    /// [`DecodeError::MissingBaseline`] if the message is a delta and `baseline` is not
    /// the right snapshot; other [`DecodeError`]s on malformed bytes.
    pub fn decode(bytes: &[u8], baseline: Option<&Snapshot>) -> Result<Snapshot, DecodeError> {
        let (tick, base_tick) = Self::peek_header(bytes)?;
        let baseline = match base_tick {
            None => None,
            Some(t) => match baseline {
                Some(b) if b.tick == t => Some(b),
                _ => return Err(DecodeError::MissingBaseline(t)),
            },
        };
        let mut r = Reader::new(bytes);
        r.take(6)?; // type + tick + age, already parsed
        let input_back = r.varint()?;
        let last_processed_input =
            Tick(tick.0.checked_sub(input_back).ok_or(DecodeError::BadTick)?);
        let flags = r.u8()?;
        if flags & !SNAP_FLAGS != 0 {
            return Err(DecodeError::UnknownBits(flags));
        }
        let input_slack = if flags & SNAP_HAS_SLACK != 0 {
            Some(r.i8()?)
        } else {
            None
        };
        let own = if flags & SNAP_HAS_OWN != 0 {
            let base = baseline.and_then(|b| b.own).unwrap_or_default();
            Some(decode_own(&mut r, &base)?)
        } else {
            None
        };
        let own_combat = if flags & SNAP_HAS_COMBAT != 0 {
            Some(decode_combat(&mut r, tick)?)
        } else {
            None
        };
        let items = if flags & SNAP_HAS_ITEMS != 0 {
            let count = r.count(MAX_PICKUPS, "items")?;
            let mut bytes = [0u8; 8];
            for b in bytes.iter_mut().take(count.div_ceil(8)) {
                *b = r.u8()?;
            }
            let bits = u64::from_le_bytes(bytes);
            // Bits past `count` must be 0: one canonical encoding per state.
            if count < 64 && bits >> count != 0 {
                return Err(DecodeError::BadValue);
            }
            ItemStates {
                count: count as u8,
                bits,
            }
        } else {
            baseline.map(|b| b.items).unwrap_or_default()
        };
        let empty_ents: &[NetEntity] = &[];
        let base_ents = baseline.map_or(empty_ents, |b| &b.replicated);
        let replicated = if flags & SNAP_HAS_REPLICATED != 0 {
            decode_replicated(&mut r, base_ents)?
        } else {
            base_ents.to_vec()
        };

        let empty: &[RemotePlayer] = &[];
        let base_players = baseline.map_or(empty, |b| &b.players);
        let n_removed = r.count(base_players.len(), "removed players")?;
        let mut removed = Vec::with_capacity(n_removed);
        for _ in 0..n_removed {
            let id = r.varint()?;
            if removed.last().is_some_and(|&last| id <= last)
                || find_player(base_players, id).is_none()
            {
                return Err(DecodeError::BadPlayerList);
            }
            removed.push(id);
        }

        let n_entries = r.count(MAX_SNAPSHOT_PLAYERS, "players")?;
        let mut changed: Vec<RemotePlayer> = Vec::with_capacity(n_entries);
        for _ in 0..n_entries {
            let id = r.varint()?;
            if changed.last().is_some_and(|last| id <= last.id) || removed.contains(&id) {
                return Err(DecodeError::BadPlayerList);
            }
            let p = match find_player(base_players, id) {
                None => {
                    let bools = r.u8()?;
                    if bools & !RP_BOOLS != 0 {
                        return Err(DecodeError::UnknownBits(bools));
                    }
                    let pos = [r.zigzag()?, r.zigzag()?, r.zigzag()?];
                    let yaw = r.u16()?;
                    let pitch = r.i16()?;
                    let combat = r.u8()?;
                    RemotePlayer {
                        id,
                        pos,
                        yaw,
                        pitch,
                        crouched: bools & RP_CROUCHED != 0,
                        on_ground: bools & RP_ON_GROUND != 0,
                        alive: combat & RP_ALIVE != 0,
                        weapon: combat & !RP_ALIVE,
                        fire_seq: r.u8()?,
                        teleport_seq: r.u8()?,
                    }
                }
                Some(old) => {
                    // All 8 mask bits are defined since milestone 6 (bit 7 = combat), so
                    // there are no unknown bits left to reject here.
                    let mask = r.u8()?;
                    let mut p = *old;
                    for (i, bit) in [RP_X, RP_Y, RP_Z].into_iter().enumerate() {
                        if mask & bit != 0 {
                            p.pos[i] = old.pos[i].wrapping_add(r.zigzag()?);
                        }
                    }
                    if mask & RP_YAW != 0 {
                        let d = i16::try_from(r.zigzag()?).map_err(|_| DecodeError::BadValue)?;
                        p.yaw = old.yaw.wrapping_add(d as u16);
                    }
                    if mask & RP_PITCH != 0 {
                        let d = i16::try_from(r.zigzag()?).map_err(|_| DecodeError::BadValue)?;
                        p.pitch = old.pitch.wrapping_add(d);
                    }
                    if mask & RP_COMBAT != 0 {
                        let combat = r.u8()?;
                        p.alive = combat & RP_ALIVE != 0;
                        p.weapon = combat & !RP_ALIVE;
                        p.fire_seq = r.u8()?;
                        p.teleport_seq = r.u8()?;
                    }
                    p.crouched = mask & RP_CROUCHED != 0;
                    p.on_ground = mask & RP_ON_GROUND != 0;
                    p
                }
            };
            changed.push(p);
        }

        let n_proj = r.count(MAX_SNAPSHOT_PROJECTILES, "projectiles")?;
        let mut projectiles: Vec<ProjectileState> = Vec::with_capacity(n_proj);
        for _ in 0..n_proj {
            let id = r.u16()?;
            if projectiles.last().is_some_and(|last| id <= last.id) {
                return Err(DecodeError::BadValue);
            }
            let weapon = r.u8()?;
            let owner = r.varint()?;
            let back = r.varint()?;
            let spawn_tick = Tick(tick.0.checked_sub(back).ok_or(DecodeError::BadTick)?);
            let pos = [r.zigzag()?, r.zigzag()?, r.zigzag()?];
            let vel = [r.i16()?, r.i16()?, r.i16()?];
            projectiles.push(ProjectileState {
                id,
                weapon,
                owner,
                spawn_tick,
                pos,
                vel,
            });
        }

        let n_events = r.count(MAX_SNAPSHOT_EVENTS, "events")?;
        let mut events = Vec::with_capacity(n_events);
        for _ in 0..n_events {
            let ty = r.u8()?;
            let back = r.varint()?;
            let ev_tick = Tick(tick.0.checked_sub(back).ok_or(DecodeError::BadTick)?);
            let kind = match ty {
                EV_HIT => {
                    let victim = r.varint()?;
                    let damage = r.u8()?;
                    let f = r.u8()?;
                    if f & !(EV_HIT_HEADSHOT | EV_HIT_KILLED) != 0 {
                        return Err(DecodeError::UnknownBits(f));
                    }
                    GameEventKind::Hit {
                        victim,
                        damage,
                        headshot: f & EV_HIT_HEADSHOT != 0,
                        killed: f & EV_HIT_KILLED != 0,
                    }
                }
                EV_HURT => GameEventKind::Hurt {
                    attacker: r.varint()?,
                    damage: r.u8()?,
                },
                EV_EXPLOSION => GameEventKind::Explosion {
                    pos: [r.zigzag()?, r.zigzag()?, r.zigzag()?],
                    weapon: r.u8()?,
                },
                EV_PICKUP => GameEventKind::Pickup {
                    item: r.u8()?,
                    player: r.varint()?,
                },
                _ => return Err(DecodeError::BadValue),
            };
            events.push(GameEvent {
                tick: ev_tick,
                kind,
            });
        }
        r.finish()?;

        // Merge: baseline players (minus removed, minus changed) + changed, sorted by id.
        let mut players: Vec<RemotePlayer> = base_players
            .iter()
            .filter(|b| !removed.contains(&b.id) && find_player(&changed, b.id).is_none())
            .copied()
            .collect();
        players.extend(changed);
        players.sort_unstable_by_key(|p| p.id);
        if players.len() > MAX_SNAPSHOT_PLAYERS {
            return Err(DecodeError::TooMany {
                what: "players",
                n: players.len(),
                max: MAX_SNAPSHOT_PLAYERS,
            });
        }

        Ok(Snapshot {
            tick,
            last_processed_input,
            input_repeated: flags & SNAP_INPUT_REPEATED != 0,
            input_slack,
            own,
            players,
            own_combat,
            projectiles,
            events,
            items,
            replicated,
        })
    }
}

/// The replicated section of [`Snapshot::encode`]: only entities/components whose bytes
/// differ from the baseline's. Lists are id-sorted, so this is a merge of two sorted lists.
fn encode_replicated(w: &mut Writer, now: &[NetEntity], base: &[NetEntity]) {
    let mut out = Writer::default();
    let mut n = 0u32;
    // Gone since the baseline (ids in `base` only), merged in id order with the rest.
    let mut ids: Vec<u32> = now.iter().map(|e| e.id).collect();
    ids.extend(
        base.iter()
            .map(|e| e.id)
            .filter(|id| find_entity(now, *id).is_none()),
    );
    ids.sort_unstable();
    for id in ids {
        let (cur, old) = (find_entity(now, id), find_entity(base, id));
        match (cur, old) {
            (None, Some(_)) => {
                out.varint(id);
                out.u8(NE_DESPAWNED);
                n += 1;
            }
            (Some(c), old) if old != Some(c) => {
                let set: Vec<&(u8, Vec<u8>)> = c
                    .components
                    .iter()
                    .filter(|(i, b)| old.and_then(|o| o.component(*i)) != Some(b.as_slice()))
                    .collect();
                let unset: Vec<u8> = old.map_or_else(Vec::new, |o| {
                    o.components
                        .iter()
                        .filter(|(i, _)| c.component(*i).is_none())
                        .map(|(i, _)| *i)
                        .collect()
                });
                out.varint(id);
                out.u8(0);
                out.u8(set.len() as u8);
                for (i, bytes) in set {
                    out.u8(*i);
                    out.varint(bytes.len() as u32);
                    out.bytes(bytes);
                }
                out.u8(unset.len() as u8);
                for i in unset {
                    out.u8(i);
                }
                n += 1;
            }
            _ => {} // unchanged
        }
    }
    w.varint(n);
    w.bytes(&out.into_bytes());
}

/// Inverse of [`encode_replicated`]: the baseline's entities with the changes applied.
fn decode_replicated(
    r: &mut Reader<'_>,
    base: &[NetEntity],
) -> Result<Vec<NetEntity>, DecodeError> {
    let n = r.count(MAX_NET_ENTITIES, "replicated entities")?;
    let mut out: Vec<NetEntity> = Vec::with_capacity(base.len() + n);
    let mut base_iter = base.iter().peekable();
    let mut last: Option<u32> = None;
    for _ in 0..n {
        let id = r.varint()?;
        if last.is_some_and(|l| id <= l) {
            return Err(DecodeError::BadValue);
        }
        last = Some(id);
        // Unchanged baseline entities before this id carry over.
        while let Some(b) = base_iter.next_if(|b| b.id < id) {
            out.push(b.clone());
        }
        let old = base_iter.next_if(|b| b.id == id);
        let flags = r.u8()?;
        if flags & !NE_DESPAWNED != 0 {
            return Err(DecodeError::UnknownBits(flags));
        }
        if flags & NE_DESPAWNED != 0 {
            if old.is_none() {
                return Err(DecodeError::BadValue); // despawning something we never had
            }
            continue;
        }
        let mut comps: Vec<(u8, Vec<u8>)> = old.map_or_else(Vec::new, |o| o.components.clone());
        let n_set = r.count(MAX_NET_COMPONENTS_PER_ENTITY, "replicated components")?;
        let mut prev: Option<u8> = None;
        for _ in 0..n_set {
            let index = r.u8()?;
            if prev.is_some_and(|p| index <= p) || usize::from(index) >= MAX_NET_COMPONENT_TYPES {
                return Err(DecodeError::BadValue);
            }
            prev = Some(index);
            let len = r.count(MAX_NET_COMPONENT_BYTES, "component bytes")?;
            let bytes = r.take(len)?.to_vec();
            match comps.binary_search_by_key(&index, |(i, _)| *i) {
                Ok(i) => comps[i].1 = bytes,
                Err(i) => comps.insert(i, (index, bytes)),
            }
        }
        let n_unset = r.count(MAX_NET_COMPONENTS_PER_ENTITY, "removed components")?;
        for _ in 0..n_unset {
            let index = r.u8()?;
            match comps.binary_search_by_key(&index, |(i, _)| *i) {
                Ok(i) => {
                    comps.remove(i);
                }
                Err(_) => return Err(DecodeError::BadValue),
            }
        }
        if comps.len() > MAX_NET_COMPONENTS_PER_ENTITY {
            return Err(DecodeError::BadValue);
        }
        out.push(NetEntity {
            id,
            components: comps,
        });
    }
    out.extend(base_iter.cloned());
    if out.len() > MAX_NET_ENTITIES {
        return Err(DecodeError::TooMany {
            what: "replicated entities",
            n: out.len(),
            max: MAX_NET_ENTITIES,
        });
    }
    Ok(out)
}

fn encode_combat(w: &mut Writer, c: &OwnCombat, tick: Tick) {
    w.u8(c.health);
    w.u8(c.armor);
    w.u8(u8::from(c.respawn_tick.is_some()));
    if let Some(t) = c.respawn_tick {
        w.zigzag(t.0.wrapping_sub(tick.0) as i32);
    }
    let ws = &c.weapon;
    w.u8(ws.slot);
    w.u8(ws.owned);
    // Only as many weapons as hold something: a 2-weapon game sends 2 pairs, not 7.
    let n = (0..MAX_WEAPONS)
        .rev()
        .find(|&i| ws.ammo[i] != 0 || ws.reserve[i] != 0)
        .map_or(0, |i| i + 1);
    w.u8(n as u8);
    for (a, r) in ws.ammo.iter().zip(ws.reserve.iter()).take(n) {
        w.u8(*a);
        w.u8(*r);
    }
    w.u8(ws.cooldown);
    w.u8(ws.reload_left);
    w.u8(ws.spray);
    w.u8(ws.since_shot);
    w.varint(u32::from(c.kills));
    w.varint(u32::from(c.deaths));
}

fn decode_combat(r: &mut Reader<'_>, tick: Tick) -> Result<OwnCombat, DecodeError> {
    let health = r.u8()?;
    let armor = r.u8()?;
    if health > MAX_OVERHEAL || armor > MAX_ARMOR {
        return Err(DecodeError::BadValue);
    }
    let dead = r.u8()?;
    if dead > 1 {
        return Err(DecodeError::UnknownBits(dead));
    }
    let respawn_tick = if dead == 1 {
        Some(Tick(tick.0.wrapping_add(r.zigzag()? as u32)))
    } else {
        None
    };
    let slot = r.u8()?;
    let owned = r.u8()?;
    let n = r.count(MAX_WEAPONS, "weapons")?;
    let mut ammo = [0u8; MAX_WEAPONS];
    let mut reserve = [0u8; MAX_WEAPONS];
    for (a, res) in ammo.iter_mut().zip(reserve.iter_mut()).take(n) {
        *a = r.u8()?;
        *res = r.u8()?;
    }
    let weapon = WeaponState {
        slot,
        ammo,
        reserve,
        owned,
        cooldown: r.u8()?,
        reload_left: r.u8()?,
        spray: r.u8()?,
        since_shot: r.u8()?,
    };
    // Only the shape is checked here (this crate does not know the game's weapon table);
    // the client checks the numbers against the table it got in the welcome
    // (`WeaponState::is_valid`) before trusting them.
    if usize::from(weapon.slot) >= MAX_WEAPONS || u32::from(weapon.owned) >> MAX_WEAPONS != 0 {
        return Err(DecodeError::BadValue);
    }
    let kills = u16::try_from(r.varint()?).map_err(|_| DecodeError::BadValue)?;
    let deaths = u16::try_from(r.varint()?).map_err(|_| DecodeError::BadValue)?;
    Ok(OwnCombat {
        health,
        armor,
        respawn_tick,
        weapon,
        kills,
        deaths,
    })
}

fn encode_own(w: &mut Writer, own: &MoveState, base: Option<&MoveState>) {
    let mut mask = OWN_ALL;
    if let Some(b) = base {
        mask = 0;
        if !same_vec(own.position, b.position) {
            mask |= OWN_POS;
        }
        if !same_vec(own.velocity, b.velocity) {
            mask |= OWN_VEL;
        }
        if !same_bits(own.yaw, b.yaw) {
            mask |= OWN_YAW;
        }
        if !same_bits(own.pitch, b.pitch) {
            mask |= OWN_PITCH;
        }
        if !same_vec(own.ground_normal, b.ground_normal) {
            mask |= OWN_NORMAL;
        }
        if !same_bits(own.eye_height, b.eye_height) {
            mask |= OWN_EYE;
        }
        if own.trigger_cooldown != b.trigger_cooldown || own.teleport_seq != b.teleport_seq {
            mask |= OWN_TRIGGERS;
        }
    }
    let mut bools = 0;
    if own.on_ground {
        bools |= OWN_ON_GROUND;
    }
    if own.crouched {
        bools |= OWN_CROUCHED;
    }
    if own.jump_held {
        bools |= OWN_JUMP_HELD;
    }
    w.u8(mask);
    w.u8(bools);
    if mask & OWN_POS != 0 {
        w.vec3(own.position);
    }
    if mask & OWN_VEL != 0 {
        w.vec3(own.velocity);
    }
    if mask & OWN_YAW != 0 {
        w.f32(own.yaw);
    }
    if mask & OWN_PITCH != 0 {
        w.f32(own.pitch);
    }
    if mask & OWN_NORMAL != 0 {
        w.vec3(own.ground_normal);
    }
    if mask & OWN_EYE != 0 {
        w.f32(own.eye_height);
    }
    if mask & OWN_TRIGGERS != 0 {
        w.u16(own.trigger_cooldown);
        w.u8(own.teleport_seq);
    }
}

fn decode_own(r: &mut Reader<'_>, base: &MoveState) -> Result<MoveState, DecodeError> {
    let mask = r.u8()?;
    if mask & !OWN_ALL != 0 {
        return Err(DecodeError::UnknownBits(mask));
    }
    let bools = r.u8()?;
    if bools & !OWN_BOOLS != 0 {
        return Err(DecodeError::UnknownBits(bools));
    }
    let mut s = *base;
    if mask & OWN_POS != 0 {
        s.position = r.vec3()?;
    }
    if mask & OWN_VEL != 0 {
        s.velocity = r.vec3()?;
    }
    if mask & OWN_YAW != 0 {
        s.yaw = r.f32()?;
    }
    if mask & OWN_PITCH != 0 {
        s.pitch = r.f32()?;
    }
    if mask & OWN_NORMAL != 0 {
        s.ground_normal = r.vec3()?;
    }
    if mask & OWN_EYE != 0 {
        s.eye_height = r.f32()?;
    }
    if mask & OWN_TRIGGERS != 0 {
        s.trigger_cooldown = r.u16()?;
        s.teleport_seq = r.u8()?;
    }
    s.on_ground = bools & OWN_ON_GROUND != 0;
    s.crouched = bools & OWN_CROUCHED != 0;
    s.jump_held = bools & OWN_JUMP_HELD != 0;
    Ok(s)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lg_engine::{Buttons, MoveConfig};
    use lg_math::Vec2;

    fn input(t: u32) -> PlayerInput {
        PlayerInput {
            tick: Tick(t),
            move_axis: Vec2::new(0.5, -1.0),
            look_delta: Vec2::new(0.01 * t as f32, -0.002),
            jump: t.is_multiple_of(3),
            crouch: t.is_multiple_of(2),
            buttons: Buttons::FIRE,
            weapon_slot: (t % 3) as u8,
            view_age: (t * 7) as u8,
        }
        .quantized()
    }

    #[test]
    fn input_message_round_trip() {
        let inputs: Vec<_> = (100..108).map(input).collect();
        let msg = InputMessage::new(&inputs, Some(Tick(95)));
        let bytes = msg.encode();
        assert_eq!(bytes.len(), 74);
        let back = InputMessage::decode(&bytes).unwrap();
        assert_eq!(back, msg);
        assert_eq!(back.newest_tick(), Some(Tick(107)));

        let empty = InputMessage::new(&[], None);
        assert_eq!(InputMessage::decode(&empty.encode()).unwrap(), empty);
    }

    #[test]
    fn input_message_keeps_newest_16() {
        let inputs: Vec<_> = (1..=40).map(input).collect();
        let msg = InputMessage::new(&inputs, None);
        assert_eq!(msg.inputs.len(), MAX_INPUTS_PER_MESSAGE);
        assert_eq!(msg.inputs[0].tick, Tick(25));
    }

    #[test]
    fn input_message_rejects_tick_underflow() {
        let msg = InputMessage::new(&[input(0), input(1), input(2)], None);
        let mut bytes = msg.encode();
        bytes[1..5].copy_from_slice(&1u32.to_le_bytes()); // newest 1 with 3 inputs
        assert_eq!(InputMessage::decode(&bytes), Err(DecodeError::BadTick));
    }

    fn state(i: u32) -> MoveState {
        let mut s = MoveState::new(
            Vec3::new(i as f32, 0.01, -2.5 * i as f32),
            &MoveConfig::default(),
        );
        s.velocity = Vec3::new(1.5, 0.0, -0.25);
        s.yaw = 0.3 * i as f32 - 2.0;
        s.on_ground = i.is_multiple_of(2);
        s
    }

    #[test]
    fn own_state_is_lossless() {
        let mut own = state(3);
        own.position = Vec3::new(-0.0, 1.234_567_8, f32::MIN_POSITIVE);
        let snap = Snapshot {
            tick: Tick(10),
            last_processed_input: Tick(10),
            own: Some(own),
            ..Default::default()
        };
        let back = Snapshot::decode(&snap.encode(None), None).unwrap();
        assert!(move_state_bits_eq(&back.own.unwrap(), &own));
    }

    #[test]
    fn trigger_state_and_teleport_seq_round_trip() {
        // Own state: the cooldown and the teleport counter are predicted state, so they
        // must arrive exactly (full and delta).
        let mut own = state(1);
        own.trigger_cooldown = 300;
        own.teleport_seq = 255;
        let mut other = state(2);
        other.teleport_seq = 7;
        let base = Snapshot {
            tick: Tick(10),
            last_processed_input: Tick(10),
            own: Some(own),
            players: vec![RemotePlayer::from_state(4, &other)],
            ..Default::default()
        };
        let full = Snapshot::decode(&base.encode(None), None).unwrap();
        assert_eq!(full, base);
        assert_eq!(full.players[0].teleport_seq, 7);

        // Only the counters change: delta carries them (and nothing else of the own state).
        let mut own2 = own;
        own2.teleport_seq = 0; // wrapped
        own2.trigger_cooldown = 0;
        other.teleport_seq = 8;
        let snap = Snapshot {
            tick: Tick(11),
            last_processed_input: Tick(11),
            own: Some(own2),
            players: vec![RemotePlayer::from_state(4, &other)],
            ..Default::default()
        };
        let bytes = snap.encode(Some(&base));
        let back = Snapshot::decode(&bytes, Some(&base)).unwrap();
        assert_eq!(back, snap);
        assert!(move_state_bits_eq(&back.own.unwrap(), &own2));
        assert!(
            !move_state_bits_eq(&own, &own2),
            "the counters are compared"
        );
    }

    #[test]
    fn delta_requires_matching_baseline() {
        let base = Snapshot {
            tick: Tick(5),
            ..Default::default()
        };
        let snap = Snapshot {
            tick: Tick(9),
            last_processed_input: Tick(9),
            ..Default::default()
        };
        let bytes = snap.encode(Some(&base));
        assert_eq!(
            Snapshot::peek_header(&bytes).unwrap(),
            (Tick(9), Some(Tick(5)))
        );
        assert_eq!(
            Snapshot::decode(&bytes, None),
            Err(DecodeError::MissingBaseline(Tick(5)))
        );
        assert_eq!(Snapshot::decode(&bytes, Some(&base)).unwrap(), snap);
    }

    #[test]
    fn delta_handles_spawn_despawn_and_changes() {
        let players = |ids: &[u32], shift: i32| -> Vec<RemotePlayer> {
            ids.iter()
                .map(|&id| {
                    let mut p = RemotePlayer::from_state(id, &state(id));
                    p.pos[0] += shift;
                    p
                })
                .collect()
        };
        let base = Snapshot {
            tick: Tick(100),
            last_processed_input: Tick(100),
            own: Some(state(1)),
            players: players(&[2, 3, 5, 7], 0),
            ..Default::default()
        };
        let mut now = Snapshot {
            tick: Tick(104),
            last_processed_input: Tick(104),
            input_slack: Some(-3),
            input_repeated: true,
            own: Some(state(1)),
            players: players(&[3, 5, 9], 0),
            ..Default::default()
        };
        now.players[1].pos[0] += 40; // id 5 moved
        now.players[1].yaw = now.players[1].yaw.wrapping_add(65_000); // and turned
        now.players[1].crouched = true;
        now.players[0].alive = false; // id 3 died
        now.players[0].fire_seq = 250;
        let full = now.encode(None);
        let delta = now.encode(Some(&base));
        assert!(delta.len() < full.len());
        assert_eq!(Snapshot::decode(&full, None).unwrap(), now);
        assert_eq!(Snapshot::decode(&delta, Some(&base)).unwrap(), now);
    }

    #[test]
    fn combat_projectiles_and_events_round_trip() {
        let mut weapon = WeaponState::default();
        weapon.ammo[0] = 7;
        weapon.reserve[0] = 77;
        weapon.owned = 0b11;
        weapon.cooldown = 3;
        weapon.slot = 1;
        let snap = Snapshot {
            tick: Tick(5000),
            last_processed_input: Tick(5000),
            own: Some(state(1)),
            own_combat: Some(OwnCombat {
                health: 0,
                armor: 42,
                respawn_tick: Some(Tick(5150)),
                weapon,
                kills: 300,
                deaths: 2,
            }),
            players: vec![
                RemotePlayer::from_state(4, &state(4)).with_combat(PublicCombat {
                    alive: false,
                    weapon: 1,
                    fire_seq: 9,
                }),
            ],
            projectiles: vec![
                ProjectileState {
                    id: 3,
                    weapon: 1,
                    owner: 4,
                    spawn_tick: Tick(4990),
                    pos: [-5000, 300, 12_000],
                    vel: [1600, 0, -32_000],
                },
                ProjectileState {
                    id: 65_000,
                    weapon: 1,
                    owner: 1,
                    spawn_tick: Tick(5000),
                    pos: [0, 0, 0],
                    vel: [0, -1, 0],
                },
            ],
            events: vec![
                GameEvent {
                    tick: Tick(4999),
                    kind: GameEventKind::Hit {
                        victim: 4,
                        damage: 75,
                        headshot: true,
                        killed: true,
                    },
                },
                GameEvent {
                    tick: Tick(5000),
                    kind: GameEventKind::Hurt {
                        attacker: 4,
                        damage: 12,
                    },
                },
                GameEvent {
                    tick: Tick(5000),
                    kind: GameEventKind::Explosion {
                        pos: [1, -2, 3],
                        weapon: 1,
                    },
                },
            ],
            ..Default::default()
        };
        let bytes = snap.encode(None);
        assert_eq!(Snapshot::decode(&bytes, None).unwrap(), snap);
        // And as a delta against a snapshot with different combat values.
        let base = Snapshot {
            tick: Tick(4998),
            players: vec![RemotePlayer::from_state(4, &state(4))],
            ..snap.clone()
        };
        let delta = snap.encode(Some(&base));
        assert_eq!(Snapshot::decode(&delta, Some(&base)).unwrap(), snap);
    }

    #[test]
    fn item_states_are_delta_coded() {
        let mut items = ItemStates::all(64);
        items.set(3, false);
        let full = Snapshot {
            tick: Tick(100),
            items,
            ..Default::default()
        };
        let bytes = full.encode(None);
        assert_eq!(Snapshot::decode(&bytes, None).unwrap(), full);
        // Same items as the baseline: not sent at all.
        let same = Snapshot {
            tick: Tick(101),
            ..full.clone()
        };
        let delta = same.encode(Some(&full));
        let empty = Snapshot {
            tick: Tick(101),
            ..Default::default()
        }
        .encode(None);
        assert_eq!(delta.len(), empty.len(), "unchanged items cost 0 bytes");
        assert_eq!(Snapshot::decode(&delta, Some(&full)).unwrap(), same);
        // A change: count + 8 bytes.
        let mut changed = same.clone();
        changed.tick = Tick(102);
        changed.items.set(3, true);
        changed.items.set(63, false);
        let delta = changed.encode(Some(&full));
        assert_eq!(delta.len(), empty.len() + 9);
        assert_eq!(Snapshot::decode(&delta, Some(&full)).unwrap(), changed);
        // Few items: few bytes; stray bits past `count` are rejected.
        let small = Snapshot {
            tick: Tick(5),
            items: ItemStates::all(6),
            ..Default::default()
        };
        let mut bytes = small.encode(None);
        assert_eq!(Snapshot::decode(&bytes, None).unwrap(), small);
        // The items byte, then 0 removed, 0 players, 0 projectiles, 0 events.
        let last = bytes.len() - 5;
        bytes[last] |= 0x80;
        assert_eq!(Snapshot::decode(&bytes, None), Err(DecodeError::BadValue));
        // Pickup events round trip.
        let ev = Snapshot {
            tick: Tick(9),
            events: vec![GameEvent {
                tick: Tick(8),
                kind: GameEventKind::Pickup {
                    item: 63,
                    player: 300,
                },
            }],
            ..Default::default()
        };
        assert_eq!(Snapshot::decode(&ev.encode(None), None).unwrap(), ev);
    }

    #[test]
    fn hostile_combat_values_are_rejected() {
        let snap = Snapshot {
            tick: Tick(10),
            own_combat: Some(OwnCombat::default()),
            ..Default::default()
        };
        let bytes = snap.encode(None);
        // Byte layout: type, tick(4), age, input back, flags, then combat: health first.
        let health_at = 8;
        assert_eq!(bytes[health_at], MAX_HEALTH);
        let mut bad = bytes.clone();
        bad[health_at] = 201; // overheal caps at 200
        assert_eq!(Snapshot::decode(&bad, None), Err(DecodeError::BadValue));
        let mut bad = bytes.clone();
        bad[health_at + 1] = 101; // armor caps at 100
        assert_eq!(Snapshot::decode(&bad, None), Err(DecodeError::BadValue));
        let mut bad = bytes.clone();
        bad[health_at + 4] = 0x80; // owned bit of a weapon that doesn't exist
        assert_eq!(Snapshot::decode(&bad, None), Err(DecodeError::BadValue));
        let mut bad = bytes;
        bad[health_at + 3] = 9; // weapon slot out of range
        assert_eq!(Snapshot::decode(&bad, None), Err(DecodeError::BadValue));
    }

    #[test]
    fn reliable_messages_round_trip() {
        for m in [
            ReliableMessage::Kill {
                tick: Tick(123_456),
                killer: 3,
                victim: 200,
                weapon: 1,
                headshot: true,
            },
            ReliableMessage::Spawn {
                tick: Tick(9),
                player: 15,
            },
        ] {
            let b = m.encode();
            assert!(b.len() <= 12);
            assert_eq!(ReliableMessage::decode(&b).unwrap(), m);
            assert!(ReliableMessage::decode(&b[..b.len() - 1]).is_err());
        }
        assert!(ReliableMessage::decode(&[MSG_SNAPSHOT, 0, 0, 0, 0]).is_err());
    }

    #[test]
    fn too_old_baseline_falls_back_to_full() {
        let base = Snapshot::default();
        let snap = Snapshot {
            tick: Tick(1000),
            last_processed_input: Tick(1000),
            ..Default::default()
        };
        let bytes = snap.encode(Some(&base));
        assert_eq!(Snapshot::peek_header(&bytes).unwrap().1, None);
    }

    fn ent(id: u32, comps: &[(u8, &[u8])]) -> NetEntity {
        NetEntity {
            id,
            components: comps.iter().map(|(i, b)| (*i, b.to_vec())).collect(),
        }
    }

    #[test]
    fn replicated_entities_round_trip_full_and_delta() {
        let base = Snapshot {
            tick: Tick(10),
            replicated: vec![
                ent(1, &[(0, &[1, 2]), (1, &[7])]),
                ent(2, &[(0, &[3])]),
                ent(5, &[(2, &[0; 20])]),
            ],
            ..Default::default()
        };
        let full = base.encode(None);
        assert_eq!(Snapshot::decode(&full, None).unwrap(), base);

        // Next: entity 1 changes one component and loses the other, 2 is gone, 5 is
        // unchanged, 9 is new.
        let now = Snapshot {
            tick: Tick(12),
            replicated: vec![
                ent(1, &[(0, &[1, 3])]),
                ent(5, &[(2, &[0; 20])]),
                ent(9, &[(0, &[4]), (4, &[5, 6])]),
            ],
            ..Default::default()
        };
        let delta = now.encode(Some(&base));
        assert_eq!(Snapshot::decode(&delta, Some(&base)).unwrap(), now);
        // The unchanged 20-byte component is not resent.
        assert!(delta.len() < now.encode(None).len() - 20, "{}", delta.len());

        // Nothing changed: the section costs nothing (the flag stays off).
        let same = Snapshot {
            tick: Tick(13),
            replicated: now.replicated.clone(),
            ..Default::default()
        };
        let empty = Snapshot {
            tick: Tick(13),
            replicated: Vec::new(),
            ..Default::default()
        };
        assert_eq!(
            same.encode(Some(&now)).len(),
            empty
                .encode(Some(&Snapshot {
                    tick: Tick(12),
                    ..Default::default()
                }))
                .len()
        );
    }

    #[test]
    fn bad_replicated_sections_are_rejected() {
        let base = Snapshot {
            tick: Tick(10),
            replicated: vec![ent(1, &[(0, &[1])])],
            ..Default::default()
        };
        let now = Snapshot {
            tick: Tick(11),
            replicated: Vec::new(),
            ..Default::default()
        };
        // A delta that despawns entity 1 can't be decoded against a baseline without it.
        let delta = now.encode(Some(&base));
        let wrong_base = Snapshot {
            tick: Tick(10),
            ..Default::default()
        };
        assert_eq!(
            Snapshot::decode(&delta, Some(&wrong_base)),
            Err(DecodeError::BadValue)
        );
        // Unsorted component indices in a hand-built full snapshot are rejected.
        let mut bad = Snapshot {
            tick: Tick(3),
            replicated: vec![ent(4, &[(2, &[1]), (1, &[2])])],
            ..Default::default()
        }
        .encode(None);
        assert!(Snapshot::decode(&bad, None).is_err());
        bad.truncate(bad.len() - 3);
        assert!(Snapshot::decode(&bad, None).is_err());
    }
}
