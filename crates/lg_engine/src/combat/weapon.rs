//! Weapons as data ([`WeaponDef`]), the per-tick weapon state machine ([`weapon_step`])
//! and where a shot goes ([`shot_direction`]).
//!
//! # Timers are counted in ticks, not stored as "ready at tick N"
//!
//! [`WeaponState`] says "3 ticks of cooldown left", never "can fire at tick 1234". Both
//! work, but countdowns make the state self-contained: it doesn't matter which tick number
//! it is, two equal states behave identically forever. That keeps the snapshot field tiny
//! (one byte), and it makes "is my predicted weapon state the same as the server's?" a
//! plain `==`.

use lg_core::Tick;
use lg_math::Vec3;

use crate::input::{Buttons, PlayerInput};
use crate::sim_math;

/// How a weapon's shots travel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum FireMode {
    /// Instant hit along a ray (the server checks it with lag compensation).
    Hitscan(HitscanDef),
    /// A simulated projectile (a server-side entity, stepped every tick).
    Projectile(ProjectileDef),
}

/// Hitscan parameters.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct HitscanDef {
    /// Nothing is hit beyond this distance (m).
    pub range: f32,
    /// Full damage up to this distance (m)...
    pub falloff_start: f32,
    /// ...then linearly less, down to `min_falloff` x damage at this distance and beyond.
    pub falloff_end: f32,
    pub min_falloff: f32,
}

impl HitscanDef {
    /// Damage multiplier at `distance` meters (1 near, `min_falloff` far).
    #[must_use]
    pub fn falloff(&self, distance: f32) -> f32 {
        if distance <= self.falloff_start {
            return 1.0;
        }
        let span = (self.falloff_end - self.falloff_start).max(1e-3);
        let t = ((distance - self.falloff_start) / span).min(1.0);
        1.0 + (self.min_falloff - 1.0) * t
    }
}

/// Projectile parameters (a rocket by default; give it gravity for a grenade).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ProjectileDef {
    /// Launch speed (m/s).
    pub speed: f32,
    /// Downward acceleration (m/s^2); 0 = flies straight.
    pub gravity: f32,
    /// Collision radius (m): the projectile is swept as a cube of this half size.
    pub radius: f32,
    /// Disappears (without exploding) after this many ticks.
    pub lifetime_ticks: u32,
    /// Explosion radius (m). Damage and knockback fall off linearly from the center...
    pub splash_radius: f32,
    /// ...to this fraction at the edge (and 0 beyond it).
    pub splash_min_factor: f32,
    /// Damage to the shooter from their own explosion, as a fraction (rocket jumping
    /// should cost some health, not kill you).
    pub self_damage_factor: f32,
    /// Velocity change (m/s) given to a player at the explosion center, pushing them away
    /// from it. Scaled like the damage.
    pub knockback: f32,
}

/// Recoil ("spray pattern") and spread of consecutive shots.
///
/// Shot `n` of a burst (n = 0 for the first) goes `min(n * kick, max_kick)` above the
/// crosshair, swings sideways by `sway * sin(0.9 n)`, plus a pseudo-random jitter of up to
/// `jitter_base + jitter_per_shot * min(n, 10)` radians. The pattern is learnable (it is
/// the same every burst, like CS), and the jitter is seeded by (tick, player) so it is the
/// same on client and server.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct RecoilDef {
    pub kick_per_shot: f32,
    pub max_kick: f32,
    pub sway: f32,
    pub jitter_base: f32,
    pub jitter_per_shot: f32,
    /// Ticks without firing after which the next shot is a "first shot" again.
    pub recovery_ticks: u8,
}

/// Everything that makes a weapon *that* weapon. Plain data: tweaking a gun is editing a
/// table, not code.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WeaponDef {
    pub name: &'static str,
    pub fire: FireMode,
    /// Damage of a body hit at close range (for projectiles: of the explosion center).
    pub damage: f32,
    /// Head hits do `damage * headshot_multiplier` (hitscan only).
    pub headshot_multiplier: f32,
    /// Ticks between shots (6 ticks at 64 Hz = 10.7 shots/s).
    pub fire_interval_ticks: u8,
    pub magazine: u8,
    /// Most rounds carried *outside* the magazine (reserve). Reloading moves rounds from
    /// the reserve into the magazine; ammo pickups refill the reserve up to this cap.
    pub max_reserve: u8,
    /// Reserve rounds you get with the weapon: at spawn (if the loadout owns it) or when a
    /// weapon pickup gives it to you.
    pub spawn_reserve: u8,
    pub reload_ticks: u8,
    /// Ticks after switching to this weapon before it can fire ("draw time").
    pub switch_ticks: u8,
    pub recoil: RecoilDef,
}

/// Index of the hitscan rifle in [`WEAPONS`].
pub const RIFLE: u8 = 0;
/// Index of the rocket launcher in [`WEAPONS`].
pub const LAUNCHER: u8 = 1;
/// Number of weapons every player carries.
pub const NUM_WEAPONS: usize = 2;

/// The weapon table. Slot `i` is selected with key `i + 1`.
pub const WEAPONS: [WeaponDef; NUM_WEAPONS] = [
    WeaponDef {
        name: "rifle",
        fire: FireMode::Hitscan(HitscanDef {
            range: 200.0,
            falloff_start: 25.0,
            falloff_end: 80.0,
            min_falloff: 0.6,
        }),
        // 4 body shots or 2 head shots (25 x 3 = 75) kill.
        damage: 25.0,
        headshot_multiplier: 3.0,
        fire_interval_ticks: 6,
        magazine: 30,
        max_reserve: 180,
        spawn_reserve: 90,
        reload_ticks: 141, // 2.2 s
        switch_ticks: 16,  // 0.25 s
        recoil: RecoilDef {
            kick_per_shot: 0.006,
            max_kick: 0.05,
            sway: 0.012,
            jitter_base: 0.0,
            jitter_per_shot: 0.0012,
            recovery_ticks: 24,
        },
    },
    WeaponDef {
        name: "launcher",
        fire: FireMode::Projectile(ProjectileDef {
            speed: 25.0,
            gravity: 0.0,
            radius: 0.1,
            lifetime_ticks: 320, // 5 s = 125 m
            splash_radius: 3.5,
            splash_min_factor: 0.2,
            self_damage_factor: 0.5,
            knockback: 9.0,
        }),
        damage: 100.0,
        headshot_multiplier: 1.0,
        fire_interval_ticks: 51, // 0.8 s
        magazine: 4,
        max_reserve: 20,
        spawn_reserve: 6,
        reload_ticks: 160, // 2.5 s
        switch_ticks: 24,
        recoil: RecoilDef {
            kick_per_shot: 0.0,
            max_kick: 0.0,
            sway: 0.0,
            jitter_base: 0.0,
            jitter_per_shot: 0.0,
            recovery_ticks: 0,
        },
    },
];

/// Bit of weapon `slot` in [`WeaponState::owned`] / [`Loadout::owned`].
#[must_use]
pub const fn weapon_bit(slot: u8) -> u8 {
    1 << slot
}

/// Every weapon bit set.
pub const ALL_WEAPONS: u8 = (1 << NUM_WEAPONS) - 1;

/// Which weapons a player (re)spawns with. A game rule like the movement config: the
/// server and every client must use the *same* loadout, because the client predicts its
/// weapon on the respawn tick from it (a mismatch costs one weapon correction per
/// respawn, nothing worse).
///
/// The default owns only the rifle: the rocket launcher comes from a `Pickup`, so
/// controlling the map's weapon spawn matters (Quake style).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Loadout {
    /// Bit `i` set: weapon `i` is owned at spawn (full magazine + `spawn_reserve`).
    pub owned: u8,
}

impl Default for Loadout {
    fn default() -> Self {
        Self {
            owned: weapon_bit(RIFLE),
        }
    }
}

impl Loadout {
    /// Everything owned at spawn (the pre-pickup behaviour; tests of the launcher use it).
    #[must_use]
    pub const fn all() -> Self {
        Self {
            owned: ALL_WEAPONS,
        }
    }
}

/// The local, predicted part of a player's weapons. Everything is an integer (exact on
/// every machine), and timers count down (see the module docs).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WeaponState {
    /// Selected weapon: index into [`WEAPONS`].
    pub slot: u8,
    /// Rounds in each weapon's magazine.
    pub ammo: [u8; NUM_WEAPONS],
    /// Rounds carried outside the magazine, per weapon (<= `max_reserve`). Reloads take
    /// from here; ammo pickups add here.
    pub reserve: [u8; NUM_WEAPONS],
    /// Bit `i` ([`weapon_bit`]): weapon `i` is owned (can be selected).
    pub owned: u8,
    /// Ticks until the selected weapon may fire (after a shot or a switch).
    pub cooldown: u8,
    /// Ticks until the running reload finishes; 0 = not reloading.
    pub reload_left: u8,
    /// Shots in the current burst (the recoil pattern index).
    pub spray: u8,
    /// Ticks since the last shot (saturating), for recoil recovery.
    pub since_shot: u8,
}

impl Default for WeaponState {
    fn default() -> Self {
        Self::spawn()
    }
}

impl WeaponState {
    /// A freshly spawned player with the default [`Loadout`] (rifle only).
    #[must_use]
    pub fn spawn() -> Self {
        Self::spawn_with(&Loadout::default())
    }

    /// A freshly spawned player: owned weapons loaded with their spawn reserve, the
    /// lowest owned slot out, ready to fire.
    #[must_use]
    pub fn spawn_with(loadout: &Loadout) -> Self {
        let owned = loadout.owned & ALL_WEAPONS;
        let mut ammo = [0; NUM_WEAPONS];
        let mut reserve = [0; NUM_WEAPONS];
        for (i, def) in WEAPONS.iter().enumerate() {
            if owned & weapon_bit(i as u8) != 0 {
                ammo[i] = def.magazine;
                reserve[i] = def.spawn_reserve;
            }
        }
        let slot = (0..NUM_WEAPONS as u8)
            .find(|&i| owned & weapon_bit(i) != 0)
            .unwrap_or(RIFLE);
        Self {
            slot,
            ammo,
            reserve,
            owned,
            cooldown: 0,
            reload_left: 0,
            spray: 0,
            since_shot: u8::MAX,
        }
    }

    #[must_use]
    pub fn def(&self) -> &'static WeaponDef {
        &WEAPONS[usize::from(self.slot).min(NUM_WEAPONS - 1)]
    }

    /// Rounds in the selected weapon.
    #[must_use]
    pub fn current_ammo(&self) -> u8 {
        self.ammo[usize::from(self.slot).min(NUM_WEAPONS - 1)]
    }

    /// Reserve rounds of the selected weapon.
    #[must_use]
    pub fn current_reserve(&self) -> u8 {
        self.reserve[usize::from(self.slot).min(NUM_WEAPONS - 1)]
    }

    /// Is weapon `slot` owned?
    #[must_use]
    pub fn owns(&self, slot: u8) -> bool {
        usize::from(slot) < NUM_WEAPONS && self.owned & weapon_bit(slot) != 0
    }

    /// Is the state valid (from the network: never trust it blindly)?
    #[must_use]
    pub fn is_valid(&self) -> bool {
        usize::from(self.slot) < NUM_WEAPONS
            && self.owned & !ALL_WEAPONS == 0
            && WEAPONS
                .iter()
                .enumerate()
                .all(|(i, d)| self.ammo[i] <= d.magazine && self.reserve[i] <= d.max_reserve)
    }

    /// Ammo pickup: add `amount` reserve rounds to `weapon` (owned or not: like Quake you
    /// can carry rockets before finding the launcher), capped at `max_reserve`. Returns
    /// `false` (pickup refused, the item stays) if the reserve was already full or the
    /// weapon index is unknown. Integer math only: the client replays it exactly.
    pub fn grant_ammo(&mut self, weapon: u8, amount: u8) -> bool {
        let i = usize::from(weapon);
        let Some(def) = WEAPONS.get(i) else {
            return false;
        };
        if self.reserve[i] >= def.max_reserve || amount == 0 {
            return false;
        }
        self.reserve[i] = self.reserve[i].saturating_add(amount).min(def.max_reserve);
        true
    }

    /// Weapon pickup. Not owned yet: it becomes owned with a full magazine and at least
    /// its `spawn_reserve`. Already owned: acts as an ammo pickup of `spawn_reserve`
    /// rounds (refused when that reserve is full). Does *not* switch weapons: the player
    /// decides (auto-switching in the middle of a fight is a classic annoyance).
    pub fn grant_weapon(&mut self, slot: u8) -> bool {
        let i = usize::from(slot);
        let Some(def) = WEAPONS.get(i) else {
            return false;
        };
        if self.owns(slot) {
            return self.grant_ammo(slot, def.spawn_reserve);
        }
        self.owned |= weapon_bit(slot);
        self.ammo[i] = def.magazine;
        self.reserve[i] = self.reserve[i].max(def.spawn_reserve);
        true
    }
}

/// A shot fired this tick, as decided by [`weapon_step`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Shot {
    /// Index into [`WEAPONS`].
    pub weapon: u8,
    /// Position in the burst (0 = first shot), for the recoil pattern.
    pub spray_index: u8,
}

/// Advance one player's weapons by one tick with that tick's input. Returns the new state
/// and the shot fired this tick, if any. Pure and deterministic (integers only).
///
/// Order within a tick: timers tick down -> weapon switch -> reload progress/start -> fire.
/// A dead player's weapons don't change at all (`alive == false`); the server resets them
/// on respawn with [`WeaponState::spawn`].
#[must_use]
pub fn weapon_step(
    state: &WeaponState,
    input: &PlayerInput,
    alive: bool,
) -> (WeaponState, Option<Shot>) {
    if !alive {
        return (*state, None);
    }
    let mut s = *state;
    s.cooldown = s.cooldown.saturating_sub(1);
    s.since_shot = s.since_shot.saturating_add(1);
    if s.since_shot > s.def().recoil.recovery_ticks {
        s.spray = 0;
    }

    // Switch: `weapon_slot` n selects index n - 1 (0 = no request).
    // (Written without `if let ... &&` chains: those need Rust 1.88, our MSRV is 1.87.)
    // Only owned weapons can be selected (a request for an unowned one is ignored).
    let want = input
        .weapon_slot
        .checked_sub(1)
        .filter(|&w| s.owns(w) && w != s.slot);
    if let Some(want) = want {
        s.slot = want;
        s.cooldown = s.def().switch_ticks;
        s.reload_left = 0; // switching cancels a reload (the magazine stays as it was)
        s.spray = 0;
    }

    let def = *s.def();
    let slot = usize::from(s.slot);
    let fire = input.buttons.contains(Buttons::FIRE);
    if s.reload_left > 0 {
        s.reload_left -= 1;
        if s.reload_left == 0 {
            // Move what fits (and what we have) from the reserve into the magazine.
            let take = (def.magazine - s.ammo[slot]).min(s.reserve[slot]);
            s.ammo[slot] += take;
            s.reserve[slot] -= take;
        }
    } else if s.ammo[slot] < def.magazine
        && s.reserve[slot] > 0
        && (input.buttons.contains(Buttons::RELOAD) || (fire && s.ammo[slot] == 0))
    {
        // Manual reload, or pulling the trigger on an empty magazine.
        s.reload_left = def.reload_ticks;
        s.spray = 0;
    }

    let mut shot = None;
    if fire && s.reload_left == 0 && s.cooldown == 0 && s.ammo[slot] > 0 {
        s.ammo[slot] -= 1;
        s.cooldown = def.fire_interval_ticks;
        shot = Some(Shot {
            weapon: s.slot,
            spray_index: s.spray,
        });
        s.spray = s.spray.saturating_add(1);
        s.since_shot = 0;
    }
    (s, shot)
}

/// The unit vector a player at `yaw`/`pitch` looks along (movement conventions: yaw 0
/// looks down -Z, positive yaw turns left, positive pitch looks up).
#[must_use]
pub fn view_direction(yaw: f32, pitch: f32) -> Vec3 {
    let (sy, cy) = sim_math::sin_cos(yaw);
    let (sp, cp) = sim_math::sin_cos(pitch);
    Vec3::new(-sy * cp, sp, -cy * cp)
}

/// A deterministic pseudo-random number in `[-1, 1)` from `(tick, player, salt)`.
///
/// This is the SplitMix64 finalizer: a few multiplies and xor-shifts that scramble the
/// bits so neighboring inputs give unrelated outputs. No state is kept, so the client
/// (predicting its own shot) and the server (checking it) get the same number as long as
/// they agree on the tick and the player id, which they do by construction.
fn hash_unit(tick: Tick, player: u32, salt: u64) -> f32 {
    let mut z =
        (u64::from(tick.0) << 32 | u64::from(player)) ^ salt.wrapping_mul(0x9E37_79B9_7F4A_7C15);
    z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
    z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
    z ^= z >> 31;
    // Top 24 bits -> exactly representable in f32 -> [0, 1) -> [-1, 1).
    let unit = (z >> 40) as f32 / (1u32 << 24) as f32;
    unit * 2.0 - 1.0
}

/// Where shot `shot` fired on `tick` by `player`, looking at `yaw`/`pitch`, really goes:
/// the view direction bent by the recoil pattern and the seeded jitter. Client (tracer,
/// predicted rocket) and server (the real hit check) both call this.
#[must_use]
pub fn shot_direction(yaw: f32, pitch: f32, shot: Shot, tick: Tick, player: u32) -> Vec3 {
    let r = WEAPONS[usize::from(shot.weapon).min(NUM_WEAPONS - 1)].recoil;
    let n = f32::from(shot.spray_index);
    let kick = (n * r.kick_per_shot).min(r.max_kick);
    let sway = r.sway * sim_math::sin(0.9 * n);
    let jitter = r.jitter_base + r.jitter_per_shot * n.min(10.0);
    let jx = hash_unit(tick, player, 1) * jitter;
    let jy = hash_unit(tick, player, 2) * jitter;
    view_direction(yaw + sway + jx, pitch + kick + jy)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn input(buttons: Buttons, slot: u8) -> PlayerInput {
        PlayerInput {
            buttons,
            weapon_slot: slot,
            ..PlayerInput::default()
        }
    }

    /// Run `n` ticks with `input`, return the state and the number of shots.
    fn run(mut s: WeaponState, inp: &PlayerInput, n: u32) -> (WeaponState, u32) {
        let mut shots = 0;
        for _ in 0..n {
            let (next, shot) = weapon_step(&s, inp, true);
            s = next;
            shots += u32::from(shot.is_some());
        }
        (s, shots)
    }

    #[test]
    fn fire_rate_and_magazine() {
        let fire = input(Buttons::FIRE, 0);
        // Holding fire for 60 ticks with a 6-tick interval: shots at 0, 6, ..., 54 = 10.
        let (s, shots) = run(WeaponState::spawn(), &fire, 60);
        assert_eq!(shots, 10);
        assert_eq!(s.current_ammo(), 20);
        // Empty the magazine: then holding fire starts a reload instead.
        let (s, shots) = run(s, &fire, 6 * 20);
        assert_eq!((shots, s.current_ammo()), (20, 0));
        let (s, _) = weapon_step(&s, &fire, true);
        assert!(s.reload_left > 0, "empty + trigger reloads");
    }

    #[test]
    fn reload_takes_its_time_and_refills() {
        let fire = input(Buttons::FIRE, 0);
        let (s, _) = run(WeaponState::spawn(), &fire, 1);
        let (s, _) = weapon_step(&s, &input(Buttons::RELOAD, 0), true);
        let def = WEAPONS[usize::from(RIFLE)];
        assert_eq!(s.reload_left, def.reload_ticks);
        let (s2, shots) = run(s, &fire, u32::from(def.reload_ticks) - 1);
        assert_eq!(shots, 0, "can't fire while reloading");
        assert_eq!(s2.current_ammo(), 29);
        let (s3, shots) = run(s2, &fire, 1);
        assert_eq!(
            (s3.reload_left, shots),
            (0, 1),
            "reload done: fires on that tick"
        );
        assert_eq!(s3.current_ammo(), def.magazine - 1);
    }

    #[test]
    fn switching_has_a_draw_time_and_cancels_reload() {
        // Own both weapons (the default loadout has only the rifle).
        let (s, _) = run(
            WeaponState::spawn_with(&Loadout::all()),
            &input(Buttons::FIRE, 0),
            1,
        );
        let (s, _) = weapon_step(&s, &input(Buttons::RELOAD, 0), true);
        let (s, shot) = weapon_step(&s, &input(Buttons::FIRE, 2), true);
        assert_eq!((s.slot, s.reload_left, shot), (LAUNCHER, 0, None));
        let draw = WEAPONS[usize::from(LAUNCHER)].switch_ticks;
        let (s, shots) = run(s, &input(Buttons::FIRE, 0), u32::from(draw) - 1);
        assert_eq!(shots, 0);
        let (s, shots) = run(s, &input(Buttons::FIRE, 0), 1);
        assert_eq!(shots, 1);
        assert_eq!(s.ammo, [29, 3], "the rifle kept its magazine");
        // Selecting the slot you already hold does nothing (repeat-safe).
        let (t, _) = weapon_step(&s, &input(Buttons::NONE, 2), true);
        assert_eq!(t.cooldown, s.cooldown - 1);
        // Out-of-range slot: ignored.
        let (t, _) = weapon_step(&s, &input(Buttons::NONE, 3), true);
        assert_eq!(t.slot, LAUNCHER);
    }

    #[test]
    fn unowned_weapons_cant_be_selected_until_picked_up() {
        let s = WeaponState::spawn();
        assert_eq!(s.owned, weapon_bit(RIFLE));
        assert_eq!(s.ammo[usize::from(LAUNCHER)], 0);
        let (t, _) = weapon_step(&s, &input(Buttons::NONE, 2), true);
        assert_eq!(t.slot, RIFLE, "launcher not owned");
        let mut s = s;
        assert!(s.grant_weapon(LAUNCHER));
        let def = WEAPONS[usize::from(LAUNCHER)];
        assert_eq!(
            (s.ammo[1], s.reserve[1]),
            (def.magazine, def.spawn_reserve)
        );
        let (t, _) = weapon_step(&s, &input(Buttons::NONE, 2), true);
        assert_eq!(t.slot, LAUNCHER);
        // Owned already: a second weapon pickup is ammo, until the reserve is full.
        assert!(s.grant_weapon(LAUNCHER));
        assert_eq!(s.reserve[1], 2 * def.spawn_reserve);
        while s.grant_weapon(LAUNCHER) {}
        assert_eq!(s.reserve[1], def.max_reserve);
        assert!(s.is_valid());
    }

    #[test]
    fn reserve_is_finite_and_ammo_pickups_cap() {
        let fire = input(Buttons::FIRE, 0);
        let def = WEAPONS[usize::from(RIFLE)];
        let total = u32::from(def.magazine) + u32::from(def.spawn_reserve);
        // Hold fire long enough to empty everything (reloads included).
        let (s, shots) = run(WeaponState::spawn(), &fire, 20_000);
        assert_eq!(shots, total, "magazine + reserve, then nothing");
        assert_eq!((s.ammo[0], s.reserve[0], s.reload_left), (0, 0, 0));
        // Reload with an empty reserve does nothing.
        let (t, _) = weapon_step(&s, &input(Buttons::RELOAD, 0), true);
        assert_eq!(t.reload_left, 0);
        // A partial reserve fills the magazine only partly.
        let mut s = s;
        assert!(s.grant_ammo(RIFLE, 10));
        let (s, _) = run(s, &input(Buttons::RELOAD, 0), 1);
        let (s, _) = run(s, &PlayerInput::default(), u32::from(def.reload_ticks));
        assert_eq!((s.ammo[0], s.reserve[0]), (10, 0));
        // Caps.
        let mut s = s;
        while s.grant_ammo(RIFLE, 50) {}
        assert_eq!(s.reserve[0], def.max_reserve);
        assert!(!s.grant_ammo(RIFLE, 1), "full: the item stays on the floor");
        assert!(!s.grant_ammo(9, 1), "unknown weapon");
    }

    #[test]
    fn dead_players_dont_shoot() {
        let s = WeaponState::spawn();
        let (t, shot) = weapon_step(&s, &input(Buttons::FIRE, 0), false);
        assert_eq!((t, shot), (s, None));
    }

    #[test]
    fn spray_pattern_climbs_and_resets() {
        let fire = input(Buttons::FIRE, 0);
        let mut s = WeaponState::spawn();
        let mut spray = Vec::new();
        for _ in 0..30 {
            let (next, shot) = weapon_step(&s, &fire, true);
            s = next;
            if let Some(shot) = shot {
                spray.push(shot.spray_index);
            }
        }
        assert_eq!(spray, vec![0, 1, 2, 3, 4]);
        let (s, _) = run(s, &PlayerInput::default(), 40);
        let (_, shot) = weapon_step(&s, &fire, true);
        assert_eq!(shot.unwrap().spray_index, 0, "recovered after a pause");
    }

    #[test]
    fn shot_direction_is_deterministic_and_bounded() {
        let first = Shot {
            weapon: RIFLE,
            spray_index: 0,
        };
        // First rifle shot is perfectly accurate.
        let d = shot_direction(0.3, -0.1, first, Tick(77), 3);
        assert!(d.abs_diff_eq(view_direction(0.3, -0.1), 1e-7));
        let later = Shot {
            weapon: RIFLE,
            spray_index: 8,
        };
        let a = shot_direction(0.3, -0.1, later, Tick(77), 3);
        let b = shot_direction(0.3, -0.1, later, Tick(77), 3);
        assert_eq!(
            a.to_array().map(f32::to_bits),
            b.to_array().map(f32::to_bits)
        );
        let c = shot_direction(0.3, -0.1, later, Tick(78), 3);
        assert_ne!(a, c, "jitter depends on the tick");
        // Recoil kicks up, by at most max_kick + jitter.
        assert!(a.y > view_direction(0.3, -0.1).y);
        assert!(a.dot(view_direction(0.3, -0.1)) > 0.99);
        assert!((a.length() - 1.0).abs() < 1e-5);
    }

    #[test]
    fn hash_is_spread_out() {
        let mut sum = 0.0;
        for t in 0..1000 {
            let v = hash_unit(Tick(t), 5, 1);
            assert!((-1.0..1.0).contains(&v));
            sum += v;
        }
        assert!((sum / 1000.0f32).abs() < 0.1, "mean {}", sum / 1000.0);
    }

    #[test]
    fn falloff() {
        let FireMode::Hitscan(h) = WEAPONS[0].fire else {
            panic!()
        };
        assert_eq!(h.falloff(10.0), 1.0);
        assert!((h.falloff(1000.0) - 0.6).abs() < 1e-6);
        let mid = h.falloff((h.falloff_start + h.falloff_end) * 0.5);
        assert!((mid - 0.8).abs() < 1e-5);
    }
}
