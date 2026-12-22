//! The connection handshake *of the game* (on top of the transport's handshake): the
//! server tells a new client the rules it must predict with, the client checks it can
//! play by them and answers.
//!
//! # Why the server sends its rules
//!
//! Client-side prediction only works if the client simulates *exactly* what the server
//! will (`docs/learn/06-netcode.md`). Before the gameplay framework the weapon table and
//! the movement tuning were compiled into both binaries, so "the same" held as long as
//! both were built from the same source. Now a game supplies them as data (a
//! `weapons.json`, `Game::with_move_config`), and a server may run a newer file than an
//! old client. So the server sends its own:
//!
//! ```text
//! client                                   server
//!   | -- transport handshake (packet.rs) --> |
//!   | <-- MSG_WELCOME part 1/n ------------- |  reliable, ordered
//!   | <-- MSG_WELCOME part n/n ------------- |
//!   |  check hash, check components          |
//!   | -- MSG_HELLO Ready(hash) ------------> |  server checks the hash again,
//!   |                                        |  then the player joins the game
//!   | <-- snapshots ------------------------ |
//! ```
//!
//! [`Welcome`] carries the weapon table, the movement config, the spawn loadout, and the
//! table of replicated component types (name + stable id) that later snapshots index
//! into. Everything in it is covered by a 64-bit [`Welcome::content_hash`] (FNV-1a over
//! the encoded body): the client recomputes it to detect corruption or a version skew,
//! and echoes it in its [`Hello`] so the server knows the client accepted *these* rules.
//!
//! Why reliable messages split in parts? The transport does not fragment (one message <=
//! `MAX_MESSAGE_SIZE` = 1174 bytes, see `transport/mod.rs`), and a table of 7 weapons with
//! names can exceed that. Reliable messages arrive in order, exactly once, so splitting
//! the encoded welcome into numbered parts and concatenating them is all it takes.
//!
//! Failure modes, and what happens:
//! - corrupted / mismatching hash, unknown component type, invalid weapon table: the
//!   client answers `Hello::Reject { reason }` and disconnects; the server logs the reason.
//! - a client answering with a different hash: the server kicks it.

use lg_engine::MoveConfig;
use lg_engine::combat::{
    FireMode, HitscanDef, Loadout, MAX_WEAPONS, ProjectileDef, RecoilDef, WeaponDef, WeaponTable,
};

use super::DecodeError;
use super::codec::{Reader, Writer};
use super::messages::{MAX_NET_COMPONENT_TYPES, MSG_HELLO, MSG_WELCOME};

/// Payload bytes per welcome part (a part is 3 header bytes + this; well below the
/// transport's 1174-byte message limit).
pub const WELCOME_PART_BYTES: usize = 1000;
/// A welcome has at most this many parts (bounds what a client buffers).
pub const MAX_WELCOME_PARTS: usize = 16;
/// Longest [`Hello::Reject`] reason on the wire (bytes). The encoder cuts longer ones,
/// and the decoder rejects longer ones, so both agree on what a valid message is.
pub const MAX_REJECT_REASON: usize = 200;

/// One replicated component type, as the server registered it.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ComponentInfo {
    /// Stable id: FNV-1a 32 of `name` (`lg_reflect::replicate::net_id`).
    pub id: u32,
    /// The type's network name (the Rust type name unless renamed).
    pub name: String,
}

/// What the server tells every client right after it connects. See the module docs.
#[derive(Debug, Clone, PartialEq)]
pub struct Welcome {
    /// The game's name (logs; a client may warn when it differs from its own).
    pub game: String,
    /// Simulation rate (ticks per second).
    pub tick_hz: u32,
    /// Weapons the client predicts with.
    pub weapons: WeaponTable,
    /// Movement tuning the client predicts with.
    pub movement: MoveConfig,
    /// Weapons players (re)spawn with.
    pub loadout: Loadout,
    /// Replicated component types; snapshot entries name them by index into this list.
    pub components: Vec<ComponentInfo>,
}

/// The client's answer to a [`Welcome`] (reliable, client -> server).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Hello {
    /// "I will predict with the rules whose hash is this": the server lets us join.
    Ready { content_hash: u64 },
    /// "I can't play by these rules" (and the client disconnects).
    Reject { reason: String },
}

/// Why a welcome could not be accepted.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum WelcomeError {
    #[error("malformed welcome: {0}")]
    Decode(DecodeError),
    #[error("welcome hash mismatch: stated {stated:#018x}, content {actual:#018x}")]
    HashMismatch { stated: u64, actual: u64 },
    #[error("invalid weapon table: {0}")]
    BadWeapons(String),
    /// A movement config `movement::step` cannot run with (it would panic the client on
    /// its first predicted tick, see `MoveConfig::validate`).
    #[error("invalid movement config: {0}")]
    BadMovement(String),
    #[error("welcome parts out of order (got {got}, expected {expected})")]
    PartOrder { got: u8, expected: u8 },
}

impl From<DecodeError> for WelcomeError {
    fn from(e: DecodeError) -> Self {
        Self::Decode(e)
    }
}

/// FNV-1a, 64 bit: a tiny, well-known, *stable* hash (the same on every platform and
/// Rust version, unlike `std`'s `DefaultHasher`, whose output may change between
/// releases). Not cryptographic: it detects accidents (version skew, corruption), not
/// attackers. A cheating client can lie about anything it simulates anyway; the server
/// stays authoritative.
#[must_use]
pub fn fnv1a64(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for &b in bytes {
        h ^= u64::from(b);
        h = h.wrapping_mul(0x0000_0100_0000_01b3);
    }
    h
}

impl Welcome {
    /// The canonical binary form of everything in the welcome (what the hash covers).
    #[must_use]
    pub fn encode_body(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(512);
        string(&mut w, &self.game);
        w.u32(self.tick_hz);
        w.u8(self.weapons.len() as u8);
        for def in &self.weapons.weapons {
            encode_weapon(&mut w, def);
        }
        encode_move(&mut w, &self.movement);
        w.u8(self.loadout.owned);
        w.varint(self.components.len() as u32);
        for c in &self.components {
            w.u32(c.id);
            string(&mut w, &c.name);
        }
        w.into_bytes()
    }

    /// Hash of [`Welcome::encode_body`]: equal hashes = equal rules.
    #[must_use]
    pub fn content_hash(&self) -> u64 {
        fnv1a64(&self.encode_body())
    }

    /// Decode a body and check it is usable (valid weapon table, sane counts).
    ///
    /// # Errors
    /// [`WelcomeError`] on malformed bytes or an invalid weapon table.
    pub fn decode_body(bytes: &[u8]) -> Result<Self, WelcomeError> {
        let mut r = Reader::new(bytes);
        let game = read_string(&mut r)?;
        let tick_hz = r.u32()?;
        let n = r.u8()?;
        if n == 0 || usize::from(n) > MAX_WEAPONS {
            return Err(DecodeError::BadValue.into());
        }
        let mut weapons = Vec::with_capacity(usize::from(n));
        for _ in 0..n {
            weapons.push(decode_weapon(&mut r)?);
        }
        let weapons = WeaponTable::new(weapons).map_err(WelcomeError::BadWeapons)?;
        let movement = decode_move(&mut r)?;
        movement.validate().map_err(WelcomeError::BadMovement)?;
        let loadout = Loadout { owned: r.u8()? };
        let nc = r.count(MAX_NET_COMPONENT_TYPES, "component types")?;
        let mut components = Vec::with_capacity(nc);
        for _ in 0..nc {
            components.push(ComponentInfo {
                id: r.u32()?,
                name: read_string(&mut r)?,
            });
        }
        r.finish()?;
        Ok(Self {
            game,
            tick_hz,
            weapons,
            movement,
            loadout,
            components,
        })
    }

    /// The reliable messages that carry this welcome: `[MSG_WELCOME, part, parts, ...]`,
    /// the parts' payloads concatenated being `content_hash (u64 LE) ++ body`.
    #[must_use]
    pub fn to_messages(&self) -> Vec<Vec<u8>> {
        let body = self.encode_body();
        let mut all = fnv1a64(&body).to_le_bytes().to_vec();
        all.extend_from_slice(&body);
        let chunks: Vec<&[u8]> = all.chunks(WELCOME_PART_BYTES).collect();
        let parts = chunks.len();
        chunks
            .into_iter()
            .enumerate()
            .map(|(i, c)| {
                let mut m = vec![MSG_WELCOME, i as u8, parts as u8];
                m.extend_from_slice(c);
                m
            })
            .collect()
    }
}

/// Collects welcome parts until the welcome is complete.
#[derive(Debug, Default)]
pub struct WelcomeAssembler {
    buf: Vec<u8>,
    next: u8,
}

impl WelcomeAssembler {
    /// Feed one `MSG_WELCOME` message. Returns `Ok(None)` while parts are missing,
    /// `Ok(Some((welcome, hash)))` when complete and verified.
    ///
    /// # Errors
    /// Malformed or out-of-order parts, a hash that doesn't match the content, or an
    /// unusable weapon table.
    pub fn push(&mut self, msg: &[u8]) -> Result<Option<(Welcome, u64)>, WelcomeError> {
        let mut r = Reader::new(msg);
        let ty = r.u8()?;
        if ty != MSG_WELCOME {
            return Err(DecodeError::WrongMessageType(ty).into());
        }
        let part = r.u8()?;
        let parts = r.u8()?;
        if parts == 0 || usize::from(parts) > MAX_WELCOME_PARTS || part >= parts {
            return Err(DecodeError::BadValue.into());
        }
        if part != self.next {
            return Err(WelcomeError::PartOrder {
                got: part,
                expected: self.next,
            });
        }
        self.buf.extend_from_slice(&msg[3..]);
        self.next += 1;
        if self.next < parts {
            return Ok(None);
        }
        let all = std::mem::take(&mut self.buf);
        self.next = 0;
        let Some((hash, body)) = all.split_first_chunk::<8>() else {
            return Err(DecodeError::Truncated.into());
        };
        let stated = u64::from_le_bytes(*hash);
        let actual = fnv1a64(body);
        if stated != actual {
            return Err(WelcomeError::HashMismatch { stated, actual });
        }
        Ok(Some((Welcome::decode_body(body)?, actual)))
    }
}

impl Hello {
    /// `[MSG_HELLO, 0, hash u64]` or `[MSG_HELLO, 1, reason]`, the reason a string of at
    /// most [`MAX_REJECT_REASON`] bytes (cut at a character boundary).
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut w = Writer::with_capacity(16);
        w.u8(MSG_HELLO);
        match self {
            Self::Ready { content_hash } => {
                w.u8(0);
                w.bytes(&content_hash.to_le_bytes());
            }
            Self::Reject { reason } => {
                w.u8(1);
                let mut end = reason.len().min(MAX_REJECT_REASON);
                while !reason.is_char_boundary(end) {
                    end -= 1;
                }
                string(&mut w, &reason[..end]);
            }
        }
        w.into_bytes()
    }

    /// # Errors
    /// [`DecodeError`] on malformed bytes.
    pub fn decode(bytes: &[u8]) -> Result<Self, DecodeError> {
        let mut r = Reader::new(bytes);
        let ty = r.u8()?;
        if ty != MSG_HELLO {
            return Err(DecodeError::WrongMessageType(ty));
        }
        let hello = match r.u8()? {
            0 => {
                let b = r.take(8)?;
                let mut a = [0u8; 8];
                a.copy_from_slice(b);
                Self::Ready {
                    content_hash: u64::from_le_bytes(a),
                }
            }
            1 => Self::Reject {
                reason: read_string_max(&mut r, MAX_REJECT_REASON)?,
            },
            _ => return Err(DecodeError::BadValue),
        };
        r.finish()?;
        Ok(hello)
    }
}

// --- field codecs -----------------------------------------------------------------------

fn string(w: &mut Writer, s: &str) {
    w.varint(s.len() as u32);
    w.bytes(s.as_bytes());
}

fn read_string(r: &mut Reader<'_>) -> Result<String, DecodeError> {
    read_string_max(r, 256)
}

fn read_string_max(r: &mut Reader<'_>, max: usize) -> Result<String, DecodeError> {
    let n = r.count(max, "string bytes")?;
    String::from_utf8(r.take(n)?.to_vec()).map_err(|_| DecodeError::BadValue)
}

fn bool_byte(r: &mut Reader<'_>) -> Result<bool, DecodeError> {
    match r.u8()? {
        0 => Ok(false),
        1 => Ok(true),
        _ => Err(DecodeError::BadValue),
    }
}

/// Every field, in declaration order. The destructuring (no `..`) makes adding a field to
/// `WeaponDef` a compile error here, so the wire format can't silently miss it.
fn encode_weapon(w: &mut Writer, def: &WeaponDef) {
    let WeaponDef {
        name,
        fire,
        damage,
        headshot_multiplier,
        fire_interval_ticks,
        magazine,
        max_reserve,
        spawn_reserve,
        reload_ticks,
        switch_ticks,
        recoil,
        sound,
        effect,
    } = def;
    string(w, name);
    match fire {
        FireMode::Hitscan(HitscanDef {
            range,
            falloff_start,
            falloff_end,
            min_falloff,
        }) => {
            w.u8(0);
            for f in [range, falloff_start, falloff_end, min_falloff] {
                w.f32(*f);
            }
        }
        FireMode::Projectile(ProjectileDef {
            speed,
            gravity,
            radius,
            lifetime_ticks,
            splash_radius,
            splash_min_factor,
            self_damage_factor,
            knockback,
        }) => {
            w.u8(1);
            for f in [speed, gravity, radius] {
                w.f32(*f);
            }
            w.u32(*lifetime_ticks);
            for f in [
                splash_radius,
                splash_min_factor,
                self_damage_factor,
                knockback,
            ] {
                w.f32(*f);
            }
        }
    }
    w.f32(*damage);
    w.f32(*headshot_multiplier);
    for b in [
        fire_interval_ticks,
        magazine,
        max_reserve,
        spawn_reserve,
        reload_ticks,
        switch_ticks,
    ] {
        w.u8(*b);
    }
    let RecoilDef {
        kick_per_shot,
        max_kick,
        sway,
        jitter_base,
        jitter_per_shot,
        recovery_ticks,
    } = recoil;
    for f in [kick_per_shot, max_kick, sway, jitter_base, jitter_per_shot] {
        w.f32(*f);
    }
    w.u8(*recovery_ticks);
    string(w, sound);
    string(w, effect);
}

fn decode_weapon(r: &mut Reader<'_>) -> Result<WeaponDef, DecodeError> {
    let name = read_string(r)?;
    let fire = match r.u8()? {
        0 => FireMode::Hitscan(HitscanDef {
            range: r.f32()?,
            falloff_start: r.f32()?,
            falloff_end: r.f32()?,
            min_falloff: r.f32()?,
        }),
        1 => FireMode::Projectile(ProjectileDef {
            speed: r.f32()?,
            gravity: r.f32()?,
            radius: r.f32()?,
            lifetime_ticks: r.u32()?,
            splash_radius: r.f32()?,
            splash_min_factor: r.f32()?,
            self_damage_factor: r.f32()?,
            knockback: r.f32()?,
        }),
        _ => return Err(DecodeError::BadValue),
    };
    Ok(WeaponDef {
        name,
        fire,
        damage: r.f32()?,
        headshot_multiplier: r.f32()?,
        fire_interval_ticks: r.u8()?,
        magazine: r.u8()?,
        max_reserve: r.u8()?,
        spawn_reserve: r.u8()?,
        reload_ticks: r.u8()?,
        switch_ticks: r.u8()?,
        recoil: RecoilDef {
            kick_per_shot: r.f32()?,
            max_kick: r.f32()?,
            sway: r.f32()?,
            jitter_base: r.f32()?,
            jitter_per_shot: r.f32()?,
            recovery_ticks: r.u8()?,
        },
        sound: read_string(r)?,
        effect: read_string(r)?,
    })
}

/// Floats as raw bits: prediction needs the server's exact values (`docs/learn/04`).
fn encode_move(w: &mut Writer, m: &MoveConfig) {
    let MoveConfig {
        max_speed,
        ground_accel,
        friction,
        stop_speed,
        air_accel,
        air_wish_speed_cap,
        gravity,
        jump_height,
        auto_bunnyhop,
        crouch_speed_factor,
        half_width,
        stand_height,
        crouch_height,
        stand_eye_height,
        crouch_eye_height,
        eye_height_speed,
        step_height,
        min_ground_normal_y,
        max_pitch,
    } = m;
    for f in [
        max_speed,
        ground_accel,
        friction,
        stop_speed,
        air_accel,
        air_wish_speed_cap,
        gravity,
        jump_height,
    ] {
        w.f32(*f);
    }
    w.u8(u8::from(*auto_bunnyhop));
    for f in [
        crouch_speed_factor,
        half_width,
        stand_height,
        crouch_height,
        stand_eye_height,
        crouch_eye_height,
        eye_height_speed,
        step_height,
        min_ground_normal_y,
        max_pitch,
    ] {
        w.f32(*f);
    }
}

fn decode_move(r: &mut Reader<'_>) -> Result<MoveConfig, DecodeError> {
    Ok(MoveConfig {
        max_speed: r.f32()?,
        ground_accel: r.f32()?,
        friction: r.f32()?,
        stop_speed: r.f32()?,
        air_accel: r.f32()?,
        air_wish_speed_cap: r.f32()?,
        gravity: r.f32()?,
        jump_height: r.f32()?,
        auto_bunnyhop: bool_byte(r)?,
        crouch_speed_factor: r.f32()?,
        half_width: r.f32()?,
        stand_height: r.f32()?,
        crouch_height: r.f32()?,
        stand_eye_height: r.f32()?,
        crouch_eye_height: r.f32()?,
        eye_height_speed: r.f32()?,
        step_height: r.f32()?,
        min_ground_normal_y: r.f32()?,
        max_pitch: r.f32()?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn sample() -> Welcome {
        Welcome {
            game: "Arena".to_owned(),
            tick_hz: 64,
            weapons: WeaponTable::builtin(),
            movement: MoveConfig {
                gravity: 17.5,
                ..MoveConfig::default()
            },
            loadout: Loadout::default(),
            components: vec![ComponentInfo {
                id: 0x1234_5678,
                name: "Flag".to_owned(),
            }],
        }
    }

    fn assemble(msgs: &[Vec<u8>]) -> Result<Option<(Welcome, u64)>, WelcomeError> {
        let mut a = WelcomeAssembler::default();
        let mut last = Ok(None);
        for m in msgs {
            last = a.push(m);
            if last.is_err() {
                break;
            }
        }
        last
    }

    #[test]
    fn round_trip_exact_and_hashed() {
        let w = sample();
        let msgs = w.to_messages();
        assert_eq!(msgs.len(), 1);
        let (back, hash) = assemble(&msgs).unwrap().unwrap();
        assert_eq!(back, w);
        assert_eq!(hash, w.content_hash());
        // Every float bit survives (prediction needs the exact values).
        assert_eq!(
            back.movement.max_pitch.to_bits(),
            w.movement.max_pitch.to_bits()
        );
        // Any change changes the hash.
        let mut other = sample();
        other.weapons.weapons[0].damage = 26.0;
        assert_ne!(other.content_hash(), w.content_hash());
    }

    #[test]
    fn big_welcomes_are_split_into_parts() {
        let mut w = sample();
        w.weapons = WeaponTable::new(
            (0..7)
                .map(|i| WeaponDef {
                    name: format!("weapon_with_a_long_name_{i}"),
                    sound: "a_rather_long_sound_name_xx".to_owned(),
                    effect: "a_rather_long_effect_name_x".to_owned(),
                    ..WeaponDef::default()
                })
                .collect(),
        )
        .unwrap();
        w.components = (0..40)
            .map(|i| ComponentInfo {
                id: i,
                name: format!("SomeReplicatedComponent{i}"),
            })
            .collect();
        let msgs = w.to_messages();
        assert!(msgs.len() >= 2, "{} parts", msgs.len());
        assert!(msgs.iter().all(|m| m.len() <= WELCOME_PART_BYTES + 3));
        let (back, _) = assemble(&msgs).unwrap().unwrap();
        assert_eq!(back, w);
        // Parts out of order are refused.
        let mut swapped = msgs.clone();
        swapped.swap(0, 1);
        assert!(matches!(
            assemble(&swapped),
            Err(WelcomeError::PartOrder { .. })
        ));
    }

    #[test]
    fn corruption_and_bad_tables_are_rejected() {
        let msgs = sample().to_messages();
        // Flip one byte of the body: the hash no longer matches.
        let mut bad = msgs.clone();
        let last = bad[0].len() - 1;
        bad[0][last] ^= 0x40;
        assert!(matches!(
            assemble(&bad),
            Err(WelcomeError::HashMismatch { .. })
        ));
        // A correctly hashed but invalid weapon table (fire interval 0).
        let mut w = sample();
        w.weapons.weapons[0].fire_interval_ticks = 0;
        assert!(matches!(
            assemble(&w.to_messages()),
            Err(WelcomeError::BadWeapons(_))
        ));
        // Garbage never panics.
        for len in 0..40 {
            let junk: Vec<u8> = (0..len).map(|i| (i * 37 + 5) as u8).collect();
            let _ = WelcomeAssembler::default().push(&junk);
            let _ = Hello::decode(&junk);
        }
    }

    /// Found by `fuzz/fuzz_targets/welcome.rs`: a welcome whose movement config makes
    /// `movement::step` panic. `step` clamps the pitch to `[-max_pitch, max_pitch]` and the
    /// eye height change to `[-eye_height_speed * dt, eye_height_speed * dt]`, and
    /// `f32::clamp` panics when min > max, so a negative value in either field crashes the
    /// client on its first predicted tick. The weapon table is validated on decode; the
    /// movement config must be too.
    #[test]
    fn movement_config_that_would_panic_the_client_is_rejected() {
        let world = lg_engine::AabbWorld::with_ground(0.0);
        for bad in [
            MoveConfig {
                max_pitch: -1.0,
                ..MoveConfig::default()
            },
            MoveConfig {
                eye_height_speed: -1.0,
                ..MoveConfig::default()
            },
        ] {
            let mut w = sample();
            w.movement = bad;
            let result = assemble(&w.to_messages());
            assert!(
                matches!(result, Err(WelcomeError::BadMovement(_))),
                "accepted a movement config that panics movement::step: {bad:?}"
            );
            // What the client would do with it next (kept so the test shows the crash).
            if let Ok(Some((w, _))) = result {
                let s = lg_engine::MoveState::new(lg_math::Vec3::ZERO, &w.movement);
                let input = lg_engine::PlayerInput::default();
                let _ = lg_engine::step(&s, &input, &w.movement, &world, 1.0 / 64.0);
            }
        }
    }

    /// Found by `fuzz/fuzz_targets/hello.rs` (round-trip check, not a panic): the encoder
    /// cuts a reject reason to 200 bytes, but the decoder accepts up to 256, so a message
    /// our own encoder can never produce decodes fine and re-encodes differently.
    #[test]
    fn hello_reject_reason_longer_than_the_encoder_writes_is_rejected() {
        let mut bytes = vec![MSG_HELLO, 1, 201, 1]; // varint 201 = [0xC9, 0x01]
        bytes[2] = 0xC9;
        bytes.extend(std::iter::repeat_n(b'a', 201));
        let decoded = Hello::decode(&bytes);
        assert!(
            matches!(decoded, Err(DecodeError::TooMany { .. })),
            "a 201-byte reason decoded: {:?}",
            decoded.map(|h| h.encode().len())
        );
        // Exactly the limit still round-trips.
        let h = Hello::Reject {
            reason: "a".repeat(MAX_REJECT_REASON),
        };
        assert_eq!(Hello::decode(&h.encode()), Ok(h));
    }

    #[test]
    fn hello_round_trip() {
        for h in [
            Hello::Ready {
                content_hash: 0xdead_beef_0102_0304,
            },
            Hello::Reject {
                reason: "unknown component Flag".to_owned(),
            },
        ] {
            assert_eq!(Hello::decode(&h.encode()).unwrap(), h);
        }
    }
}
