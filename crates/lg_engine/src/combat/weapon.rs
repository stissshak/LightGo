//! Weapons as data ([`WeaponDef`] rows in a [`WeaponTable`]), the per-tick weapon state
//! machine ([`weapon_step`]) and where a shot goes ([`shot_direction`]).
//!
//! # Timers are counted in ticks, not stored as "ready at tick N"
//!
//! [`WeaponState`] says "3 ticks of cooldown left", never "can fire at tick 1234". Both
//! work, but countdowns make the state self-contained: it doesn't matter which tick number
//! it is, two equal states behave identically forever. That keeps the snapshot field tiny
//! (one byte), and it makes "is my predicted weapon state the same as the server's?" a
//! plain `==`.
//!
//! # The weapon table is data, and it travels
//!
//! Until the gameplay framework (docs/learn/24) the weapons were a `const` array compiled
//! into the engine. Now a game supplies its own [`WeaponTable`] (usually a `weapons.json`
//! file in its folder), and every function that needs a weapon's numbers takes the table
//! as an argument. Why an argument and not a global? Because an online client must
//! predict with *the server's* table, which it only learns when it connects (the server
//! sends it in the welcome message, `lg_net::replication::welcome`), and one process may
//! run a server and several clients at once (tests, offline play).

use lg_core::Tick;
use lg_math::Vec3;

use crate::input::{Buttons, PlayerInput};
use crate::sim_math;

/// Most weapons a game can have: the input's slot request has 3 bits (1..=7, see
/// `PlayerInput::weapon_slot`), and [`WeaponState::owned`] is one byte.
pub const MAX_WEAPONS: usize = 7;

/// How a weapon's shots travel.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
pub enum FireMode {
    /// Instant hit along a ray (the server checks it with lag compensation).
    Hitscan(HitscanDef),
    /// A simulated projectile (a server-side entity, stepped every tick).
    Projectile(ProjectileDef),
}

impl Default for FireMode {
    fn default() -> Self {
        Self::Hitscan(HitscanDef::default())
    }
}

/// Hitscan parameters.
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct HitscanDef {
    /// Nothing is hit beyond this distance (m).
    #[reflect(range(0.0, 10000.0))]
    pub range: f32,
    /// Full damage up to this distance (m)...
    pub falloff_start: f32,
    /// ...then linearly less, down to `min_falloff` x damage at this distance and beyond.
    pub falloff_end: f32,
    /// Damage multiplier at and beyond `falloff_end` (0..1).
    #[reflect(range(0.0, 1.0))]
    pub min_falloff: f32,
}

impl Default for HitscanDef {
    fn default() -> Self {
        Self {
            range: 200.0,
            falloff_start: 25.0,
            falloff_end: 80.0,
            min_falloff: 0.6,
        }
    }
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
#[derive(Debug, Clone, Copy, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct ProjectileDef {
    /// Launch speed (m/s).
    #[reflect(range(0.1, 2000.0))]
    pub speed: f32,
    /// Downward acceleration (m/s^2); 0 = flies straight.
    pub gravity: f32,
    /// Collision radius (m): the projectile is swept as a cube of this half size.
    #[reflect(range(0.0, 5.0))]
    pub radius: f32,
    /// Disappears (without exploding) after this many ticks.
    pub lifetime_ticks: u32,
    /// Explosion radius (m). Damage and knockback fall off linearly from the center...
    #[reflect(range(0.0, 100.0))]
    pub splash_radius: f32,
    /// ...to this fraction at the edge (and 0 beyond it).
    #[reflect(range(0.0, 1.0))]
    pub splash_min_factor: f32,
    /// Damage to the shooter from their own explosion, as a fraction (rocket jumping
    /// should cost some health, not kill you).
    #[reflect(range(0.0, 10.0))]
    pub self_damage_factor: f32,
    /// Velocity change (m/s) given to a player at the explosion center, pushing them away
    /// from it. Scaled like the damage.
    pub knockback: f32,
}

impl Default for ProjectileDef {
    fn default() -> Self {
        Self {
            speed: 25.0,
            gravity: 0.0,
            radius: 0.1,
            lifetime_ticks: 320,
            splash_radius: 3.5,
            splash_min_factor: 0.2,
            self_damage_factor: 0.5,
            knockback: 9.0,
        }
    }
}

/// Recoil ("spray pattern") and spread of consecutive shots.
///
/// Shot `n` of a burst (n = 0 for the first) goes `min(n * kick, max_kick)` above the
/// crosshair, swings sideways by `sway * sin(0.9 n)`, plus a pseudo-random jitter (the
/// *spread*) of up to `jitter_base + jitter_per_shot * min(n, 10)` radians. The pattern is
/// learnable (it is the same every burst, like CS), and the jitter is seeded by (tick,
/// player) so it is the same on client and server.
#[derive(Debug, Clone, Copy, PartialEq, Default, lg_reflect::Reflect)]
#[reflect(default)]
pub struct RecoilDef {
    /// Radians the aim climbs per shot of a burst.
    pub kick_per_shot: f32,
    /// Most the aim climbs (radians).
    pub max_kick: f32,
    /// Sideways swing amplitude (radians).
    pub sway: f32,
    /// Spread of every shot, first included (radians, +-).
    pub jitter_base: f32,
    /// Extra spread per shot of the burst (radians, up to 10 shots).
    pub jitter_per_shot: f32,
    /// Ticks without firing after which the next shot is a "first shot" again.
    pub recovery_ticks: u8,
}

/// Everything that makes a weapon *that* weapon. Plain data: tweaking a gun is editing a
/// table (the game's `weapons.json`), not code.
///
/// The fields below are *simulation* data, except `sound` and `effect`, which only the
/// client's presentation reads. All of it is part of the welcome message and of
/// its content hash (`lg_net::replication::Welcome::content_hash`): a client predicts with
/// exactly the server's numbers.
#[derive(Debug, Clone, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct WeaponDef {
    /// Short unique name (HUD, kill feed, logs, pickups in tools).
    pub name: String,
    /// Hitscan or projectile, with that mode's parameters.
    pub fire: FireMode,
    /// Damage of a body hit at close range (for projectiles: of the explosion center).
    #[reflect(range(0.0, 1000.0))]
    pub damage: f32,
    /// Head hits do `damage * headshot_multiplier` (hitscan only).
    #[reflect(range(0.0, 100.0))]
    pub headshot_multiplier: f32,
    /// Ticks between shots, the fire *rate* (6 ticks at 64 Hz = 10.7 shots/s).
    #[reflect(range(1, 255))]
    pub fire_interval_ticks: u8,
    /// Rounds per magazine.
    #[reflect(range(1, 255))]
    pub magazine: u8,
    /// Most rounds carried *outside* the magazine (reserve). Reloading moves rounds from
    /// the reserve into the magazine; ammo pickups refill the reserve up to this cap.
    pub max_reserve: u8,
    /// Reserve rounds you get with the weapon: at spawn (if the loadout owns it) or when a
    /// weapon pickup gives it to you.
    pub spawn_reserve: u8,
    /// Ticks a reload takes.
    pub reload_ticks: u8,
    /// Ticks after switching to this weapon before it can fire ("draw time").
    pub switch_ticks: u8,
    /// Recoil pattern and spread.
    pub recoil: RecoilDef,
    /// Shot sound: a sound file stem in `assets/sounds/` (`rifle_shot`, `rocket_launch`).
    /// Empty = the default sound of the fire mode. Presentation only.
    pub sound: String,
    /// Shot effect: `tracer` (hitscan line) or `rocket` (projectile model + explosion).
    /// Empty = the default of the fire mode. Presentation only.
    pub effect: String,
}

impl Default for WeaponDef {
    fn default() -> Self {
        Self {
            name: "weapon".to_owned(),
            fire: FireMode::default(),
            damage: 25.0,
            headshot_multiplier: 1.0,
            fire_interval_ticks: 6,
            magazine: 30,
            max_reserve: 90,
            spawn_reserve: 30,
            reload_ticks: 128,
            switch_ticks: 16,
            recoil: RecoilDef::default(),
            sound: String::new(),
            effect: String::new(),
        }
    }
}

impl WeaponDef {
    /// The shot sound's file stem: [`WeaponDef::sound`], or the fire mode's default.
    #[must_use]
    pub fn sound_name(&self) -> &str {
        match (self.sound.as_str(), self.fire) {
            ("", FireMode::Projectile(_)) => "rocket_launch",
            ("", FireMode::Hitscan(_)) => "rifle_shot",
            (s, _) => s,
        }
    }

    /// The shot effect: [`WeaponDef::effect`], or the fire mode's default.
    #[must_use]
    pub fn effect_name(&self) -> &str {
        match (self.effect.as_str(), self.fire) {
            ("", FireMode::Projectile(_)) => "rocket",
            ("", FireMode::Hitscan(_)) => "tracer",
            (s, _) => s,
        }
    }

    /// The projectile parameters, if this weapon fires projectiles.
    #[must_use]
    pub fn projectile(&self) -> Option<&ProjectileDef> {
        match &self.fire {
            FireMode::Projectile(p) => Some(p),
            FireMode::Hitscan(_) => None,
        }
    }
}

/// Index of the hitscan rifle in [`WeaponTable::builtin`] (and the arena's table).
pub const RIFLE: u8 = 0;
/// Index of the rocket launcher in [`WeaponTable::builtin`] (and the arena's table).
pub const LAUNCHER: u8 = 1;

/// A game's weapons: slot `i` is selected with key `i + 1`. Between 1 and
/// [`MAX_WEAPONS`] rows, validated on creation ([`WeaponTable::new`]).
///
/// File format (`weapons.json` in a game folder): `{"weapons": [ {WeaponDef}, ... ]}`;
/// every field may be left out (defaults), see [`WeaponDef`].
#[derive(Debug, Clone, PartialEq, lg_reflect::Reflect)]
#[reflect(default)]
pub struct WeaponTable {
    /// The weapons, in slot order.
    pub weapons: Vec<WeaponDef>,
}

impl Default for WeaponTable {
    fn default() -> Self {
        Self::builtin()
    }
}

impl WeaponTable {
    /// A validated table.
    ///
    /// # Errors
    /// A message naming the first problem ([`WeaponTable::validate`]).
    pub fn new(weapons: Vec<WeaponDef>) -> Result<Self, String> {
        let table = Self { weapons };
        table.validate()?;
        Ok(table)
    }

    /// The engine's built-in weapons, used when a game supplies none: the hitscan rifle
    /// and the rocket launcher of the arena game (its `weapons.json` holds the same
    /// numbers; a test in `games/arena` checks that).
    #[must_use]
    pub fn builtin() -> Self {
        Self {
            weapons: vec![
                WeaponDef {
                    name: "rifle".to_owned(),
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
                    sound: "rifle_shot".to_owned(),
                    effect: "tracer".to_owned(),
                },
                WeaponDef {
                    name: "launcher".to_owned(),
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
                    recoil: RecoilDef::default(),
                    sound: "rocket_launch".to_owned(),
                    effect: "rocket".to_owned(),
                },
            ],
        }
    }

    /// Check what the simulation relies on: 1..=[`MAX_WEAPONS`] rows, unique non-empty
    /// names, finite numbers, a positive fire interval, a spawn reserve within the cap.
    ///
    /// # Errors
    /// A message naming the weapon and the field.
    pub fn validate(&self) -> Result<(), String> {
        if self.weapons.is_empty() || self.weapons.len() > MAX_WEAPONS {
            return Err(format!(
                "a weapon table has 1 to {MAX_WEAPONS} weapons, this one {}",
                self.weapons.len()
            ));
        }
        for (i, w) in self.weapons.iter().enumerate() {
            let at = format!("weapon {i} ({:?})", w.name);
            if w.name.is_empty() || w.name.len() > 32 {
                return Err(format!("{at}: name must be 1 to 32 bytes"));
            }
            if self.weapons[..i].iter().any(|o| o.name == w.name) {
                return Err(format!("{at}: duplicate name"));
            }
            if w.sound.len() > 32 || w.effect.len() > 32 {
                return Err(format!("{at}: sound/effect names are at most 32 bytes"));
            }
            if w.fire_interval_ticks == 0 || w.magazine == 0 {
                return Err(format!(
                    "{at}: fire_interval_ticks and magazine must be > 0"
                ));
            }
            if w.spawn_reserve > w.max_reserve {
                return Err(format!("{at}: spawn_reserve > max_reserve"));
            }
            let mut floats = vec![
                w.damage,
                w.headshot_multiplier,
                w.recoil.kick_per_shot,
                w.recoil.max_kick,
                w.recoil.sway,
                w.recoil.jitter_base,
                w.recoil.jitter_per_shot,
            ];
            match w.fire {
                FireMode::Hitscan(h) => {
                    floats.extend([h.range, h.falloff_start, h.falloff_end, h.min_falloff]);
                }
                FireMode::Projectile(p) => {
                    if p.speed.is_nan() || p.speed <= 0.0 || p.radius < 0.0 || p.splash_radius < 0.0
                    {
                        return Err(format!("{at}: projectile speed must be > 0, radii >= 0"));
                    }
                    floats.extend([
                        p.speed,
                        p.gravity,
                        p.radius,
                        p.splash_radius,
                        p.splash_min_factor,
                        p.self_damage_factor,
                        p.knockback,
                    ]);
                }
            }
            if floats.iter().any(|f| !f.is_finite()) || w.damage < 0.0 {
                return Err(format!("{at}: numbers must be finite, damage >= 0"));
            }
        }
        Ok(())
    }

    /// Parse and validate a weapons file (`{"weapons": [...]}`).
    ///
    /// # Errors
    /// Invalid JSON, a field of the wrong type or out of range, or a table that fails
    /// [`WeaponTable::validate`].
    pub fn from_json(text: &str) -> Result<Self, String> {
        let table: Self = lg_reflect::from_json(text).map_err(|e| e.to_string())?;
        table.validate()?;
        Ok(table)
    }

    /// The table as a pretty JSON weapons file.
    #[must_use]
    pub fn to_json(&self) -> String {
        lg_reflect::to_json(self)
    }

    /// Number of weapons.
    #[must_use]
    pub fn len(&self) -> usize {
        self.weapons.len()
    }

    /// Never true for a validated table.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.weapons.is_empty()
    }

    /// Weapon `slot`, if it exists.
    #[must_use]
    pub fn get(&self, slot: u8) -> Option<&WeaponDef> {
        self.weapons.get(usize::from(slot))
    }

    /// Weapon `slot`, clamped to the last one (callers hold a validated slot; the clamp
    /// only keeps a bug from panicking).
    #[must_use]
    pub fn def(&self, slot: u8) -> &WeaponDef {
        &self.weapons[usize::from(slot).min(self.weapons.len().saturating_sub(1))]
    }

    /// The slot of the weapon called `name`.
    #[must_use]
    pub fn slot_of(&self, name: &str) -> Option<u8> {
        self.weapons
            .iter()
            .position(|w| w.name == name)
            .map(|i| i as u8)
    }

    /// Weapon `slot`'s name, or `"?"`.
    #[must_use]
    pub fn name(&self, slot: u8) -> &str {
        self.get(slot).map_or("?", |w| w.name.as_str())
    }

    /// Every weapon's bit set (see [`weapon_bit`]).
    #[must_use]
    pub fn all_bits(&self) -> u8 {
        ((1u16 << self.weapons.len().min(MAX_WEAPONS)) - 1) as u8
    }
}

/// Bit of weapon `slot` in [`WeaponState::owned`] / [`Loadout::owned`].
#[must_use]
pub const fn weapon_bit(slot: u8) -> u8 {
    1 << slot
}

/// Which weapons a player (re)spawns with. A game rule like the movement config: the
/// server and every client must use the *same* loadout, because the client predicts its
/// weapon on the respawn tick from it. The server sends its loadout in the welcome
/// message, so this holds by construction online.
///
/// The default owns only the first weapon (the rifle in the arena): the rocket launcher
/// comes from a `Pickup`, so controlling the map's weapon spawn matters (Quake style).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, lg_reflect::Reflect)]
#[reflect(default)]
pub struct Loadout {
    /// Bit `i` set: weapon `i` is owned at spawn (full magazine + `spawn_reserve`). Bits
    /// past the end of the weapon table are ignored.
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
        Self { owned: 0x7f }
    }
}

/// The local, predicted part of a player's weapons. Everything is an integer (exact on
/// every machine), and timers count down (see the module docs). The arrays have room for
/// [`MAX_WEAPONS`]; entries past the table's length stay 0.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct WeaponState {
    /// Selected weapon: index into the [`WeaponTable`].
    pub slot: u8,
    /// Rounds in each weapon's magazine.
    pub ammo: [u8; MAX_WEAPONS],
    /// Rounds carried outside the magazine, per weapon (<= `max_reserve`). Reloads take
    /// from here; ammo pickups add here.
    pub reserve: [u8; MAX_WEAPONS],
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
        Self::spawn_with(&WeaponTable::builtin(), &Loadout::default())
    }
}

impl WeaponState {
    /// A freshly spawned player: owned weapons loaded with their spawn reserve, the
    /// lowest owned slot out, ready to fire.
    #[must_use]
    pub fn spawn_with(table: &WeaponTable, loadout: &Loadout) -> Self {
        let owned = loadout.owned & table.all_bits();
        let mut ammo = [0; MAX_WEAPONS];
        let mut reserve = [0; MAX_WEAPONS];
        for (i, def) in table.weapons.iter().enumerate().take(MAX_WEAPONS) {
            if owned & weapon_bit(i as u8) != 0 {
                ammo[i] = def.magazine;
                reserve[i] = def.spawn_reserve;
            }
        }
        let slot = (0..MAX_WEAPONS as u8)
            .find(|&i| owned & weapon_bit(i) != 0)
            .unwrap_or(0);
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

    /// The selected weapon's definition.
    #[must_use]
    pub fn def<'t>(&self, table: &'t WeaponTable) -> &'t WeaponDef {
        table.def(self.slot)
    }

    /// Rounds in the selected weapon.
    #[must_use]
    pub fn current_ammo(&self) -> u8 {
        self.ammo[usize::from(self.slot).min(MAX_WEAPONS - 1)]
    }

    /// Reserve rounds of the selected weapon.
    #[must_use]
    pub fn current_reserve(&self) -> u8 {
        self.reserve[usize::from(self.slot).min(MAX_WEAPONS - 1)]
    }

    /// Is weapon `slot` owned?
    #[must_use]
    pub fn owns(&self, slot: u8) -> bool {
        usize::from(slot) < MAX_WEAPONS && self.owned & weapon_bit(slot) != 0
    }

    /// Is the state possible with `table` (from the network: never trust it blindly)?
    #[must_use]
    pub fn is_valid(&self, table: &WeaponTable) -> bool {
        let n = table.len().min(MAX_WEAPONS);
        usize::from(self.slot) < n
            && self.owned & !table.all_bits() == 0
            // A reload starts at `reload_ticks` and counts down, and switching cancels it.
            && self.reload_left <= self.def(table).reload_ticks
            && (0..MAX_WEAPONS).all(|i| match table.weapons.get(i) {
                Some(d) => self.ammo[i] <= d.magazine && self.reserve[i] <= d.max_reserve,
                None => self.ammo[i] == 0 && self.reserve[i] == 0,
            })
    }

    /// Ammo pickup: add `amount` reserve rounds to `weapon` (owned or not: like Quake you
    /// can carry rockets before finding the launcher), capped at `max_reserve`. Returns
    /// `false` (pickup refused, the item stays) if the reserve was already full or the
    /// weapon index is unknown. Integer math only: the client replays it exactly.
    pub fn grant_ammo(&mut self, table: &WeaponTable, weapon: u8, amount: u8) -> bool {
        let i = usize::from(weapon);
        let Some(def) = table.get(weapon).filter(|_| i < MAX_WEAPONS) else {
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
    pub fn grant_weapon(&mut self, table: &WeaponTable, slot: u8) -> bool {
        let i = usize::from(slot);
        let Some(def) = table.get(slot).filter(|_| i < MAX_WEAPONS) else {
            return false;
        };
        if self.owns(slot) {
            return self.grant_ammo(table, slot, def.spawn_reserve);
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
    /// Index into the [`WeaponTable`].
    pub weapon: u8,
    /// Position in the burst (0 = first shot), for the recoil pattern.
    pub spray_index: u8,
}

/// Advance one player's weapons by one tick with that tick's input. Returns the new state
/// and the shot fired this tick, if any. Pure and deterministic (integers only).
///
/// Order within a tick: timers tick down -> weapon switch -> reload progress/start -> fire.
/// A dead player's weapons don't change at all (`alive == false`); the server resets them
/// on respawn with [`WeaponState::spawn_with`].
#[must_use]
pub fn weapon_step(
    table: &WeaponTable,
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
    if s.since_shot > s.def(table).recoil.recovery_ticks {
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
        s.cooldown = s.def(table).switch_ticks;
        s.reload_left = 0; // switching cancels a reload (the magazine stays as it was)
        s.spray = 0;
    }

    let def = s.def(table);
    let slot = usize::from(s.slot).min(MAX_WEAPONS - 1);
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
pub fn shot_direction(
    table: &WeaponTable,
    yaw: f32,
    pitch: f32,
    shot: Shot,
    tick: Tick,
    player: u32,
) -> Vec3 {
    let r = table.def(shot.weapon).recoil;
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

    fn table() -> WeaponTable {
        WeaponTable::builtin()
    }

    fn spawn() -> WeaponState {
        WeaponState::spawn_with(&table(), &Loadout::default())
    }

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
            let (next, shot) = weapon_step(&table(), &s, inp, true);
            s = next;
            shots += u32::from(shot.is_some());
        }
        (s, shots)
    }

    #[test]
    fn fire_rate_and_magazine() {
        let fire = input(Buttons::FIRE, 0);
        // Holding fire for 60 ticks with a 6-tick interval: shots at 0, 6, ..., 54 = 10.
        let (s, shots) = run(spawn(), &fire, 60);
        assert_eq!(shots, 10);
        assert_eq!(s.current_ammo(), 20);
        // Empty the magazine: then holding fire starts a reload instead.
        let (s, shots) = run(s, &fire, 6 * 20);
        assert_eq!((shots, s.current_ammo()), (20, 0));
        let (s, _) = weapon_step(&table(), &s, &fire, true);
        assert!(s.reload_left > 0, "empty + trigger reloads");
    }

    #[test]
    fn reload_takes_its_time_and_refills() {
        let fire = input(Buttons::FIRE, 0);
        let (s, _) = run(spawn(), &fire, 1);
        let (s, _) = weapon_step(&table(), &s, &input(Buttons::RELOAD, 0), true);
        let def = table().weapons[usize::from(RIFLE)].clone();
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
            WeaponState::spawn_with(&table(), &Loadout::all()),
            &input(Buttons::FIRE, 0),
            1,
        );
        let (s, _) = weapon_step(&table(), &s, &input(Buttons::RELOAD, 0), true);
        let (s, shot) = weapon_step(&table(), &s, &input(Buttons::FIRE, 2), true);
        assert_eq!((s.slot, s.reload_left, shot), (LAUNCHER, 0, None));
        let draw = table().weapons[usize::from(LAUNCHER)].switch_ticks;
        let (s, shots) = run(s, &input(Buttons::FIRE, 0), u32::from(draw) - 1);
        assert_eq!(shots, 0);
        let (s, shots) = run(s, &input(Buttons::FIRE, 0), 1);
        assert_eq!(shots, 1);
        assert_eq!(s.ammo[..2], [29, 3], "the rifle kept its magazine");
        // Selecting the slot you already hold does nothing (repeat-safe).
        let (t, _) = weapon_step(&table(), &s, &input(Buttons::NONE, 2), true);
        assert_eq!(t.cooldown, s.cooldown - 1);
        // Out-of-range slot (no third weapon): ignored.
        let (t, _) = weapon_step(&table(), &s, &input(Buttons::NONE, 3), true);
        assert_eq!(t.slot, LAUNCHER);
    }

    #[test]
    fn unowned_weapons_cant_be_selected_until_picked_up() {
        let s = spawn();
        assert_eq!(s.owned, weapon_bit(RIFLE));
        assert_eq!(s.ammo[usize::from(LAUNCHER)], 0);
        let (t, _) = weapon_step(&table(), &s, &input(Buttons::NONE, 2), true);
        assert_eq!(t.slot, RIFLE, "launcher not owned");
        let mut s = s;
        assert!(s.grant_weapon(&table(), LAUNCHER));
        let def = table().weapons[usize::from(LAUNCHER)].clone();
        assert_eq!((s.ammo[1], s.reserve[1]), (def.magazine, def.spawn_reserve));
        let (t, _) = weapon_step(&table(), &s, &input(Buttons::NONE, 2), true);
        assert_eq!(t.slot, LAUNCHER);
        // Owned already: a second weapon pickup is ammo, until the reserve is full.
        assert!(s.grant_weapon(&table(), LAUNCHER));
        assert_eq!(s.reserve[1], 2 * def.spawn_reserve);
        while s.grant_weapon(&table(), LAUNCHER) {}
        assert_eq!(s.reserve[1], def.max_reserve);
        assert!(s.is_valid(&table()));
    }

    #[test]
    fn reserve_is_finite_and_ammo_pickups_cap() {
        let fire = input(Buttons::FIRE, 0);
        let def = table().weapons[usize::from(RIFLE)].clone();
        let total = u32::from(def.magazine) + u32::from(def.spawn_reserve);
        // Hold fire long enough to empty everything (reloads included).
        let (s, shots) = run(spawn(), &fire, 20_000);
        assert_eq!(shots, total, "magazine + reserve, then nothing");
        assert_eq!((s.ammo[0], s.reserve[0], s.reload_left), (0, 0, 0));
        // Reload with an empty reserve does nothing.
        let (t, _) = weapon_step(&table(), &s, &input(Buttons::RELOAD, 0), true);
        assert_eq!(t.reload_left, 0);
        // A partial reserve fills the magazine only partly.
        let mut s = s;
        assert!(s.grant_ammo(&table(), RIFLE, 10));
        let (s, _) = run(s, &input(Buttons::RELOAD, 0), 1);
        let (s, _) = run(s, &PlayerInput::default(), u32::from(def.reload_ticks));
        assert_eq!((s.ammo[0], s.reserve[0]), (10, 0));
        // Caps.
        let mut s = s;
        while s.grant_ammo(&table(), RIFLE, 50) {}
        assert_eq!(s.reserve[0], def.max_reserve);
        assert!(
            !s.grant_ammo(&table(), RIFLE, 1),
            "full: the item stays on the floor"
        );
        assert!(!s.grant_ammo(&table(), 9, 1), "unknown weapon");
    }

    #[test]
    fn dead_players_dont_shoot() {
        let s = spawn();
        let (t, shot) = weapon_step(&table(), &s, &input(Buttons::FIRE, 0), false);
        assert_eq!((t, shot), (s, None));
    }

    #[test]
    fn spray_pattern_climbs_and_resets() {
        let fire = input(Buttons::FIRE, 0);
        let mut s = spawn();
        let mut spray = Vec::new();
        for _ in 0..30 {
            let (next, shot) = weapon_step(&table(), &s, &fire, true);
            s = next;
            if let Some(shot) = shot {
                spray.push(shot.spray_index);
            }
        }
        assert_eq!(spray, vec![0, 1, 2, 3, 4]);
        let (s, _) = run(s, &PlayerInput::default(), 40);
        let (_, shot) = weapon_step(&table(), &s, &fire, true);
        assert_eq!(shot.unwrap().spray_index, 0, "recovered after a pause");
    }

    #[test]
    fn shot_direction_is_deterministic_and_bounded() {
        let first = Shot {
            weapon: RIFLE,
            spray_index: 0,
        };
        // First rifle shot is perfectly accurate.
        let d = shot_direction(&table(), 0.3, -0.1, first, Tick(77), 3);
        assert!(d.abs_diff_eq(view_direction(0.3, -0.1), 1e-7));
        let later = Shot {
            weapon: RIFLE,
            spray_index: 8,
        };
        let a = shot_direction(&table(), 0.3, -0.1, later, Tick(77), 3);
        let b = shot_direction(&table(), 0.3, -0.1, later, Tick(77), 3);
        assert_eq!(
            a.to_array().map(f32::to_bits),
            b.to_array().map(f32::to_bits)
        );
        let c = shot_direction(&table(), 0.3, -0.1, later, Tick(78), 3);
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
        let FireMode::Hitscan(h) = table().weapons[0].fire else {
            panic!()
        };
        assert_eq!(h.falloff(10.0), 1.0);
        assert!((h.falloff(1000.0) - 0.6).abs() < 1e-6);
        let mid = h.falloff((h.falloff_start + h.falloff_end) * 0.5);
        assert!((mid - 0.8).abs() < 1e-5);
    }

    #[test]
    fn tables_validate_and_round_trip_json() {
        let t = table();
        assert!(t.validate().is_ok());
        assert_eq!(WeaponTable::from_json(&t.to_json()).unwrap(), t);
        assert_eq!(t.all_bits(), 0b11);
        assert_eq!(t.slot_of("launcher"), Some(LAUNCHER));
        assert_eq!(t.name(9), "?");
        // Partial JSON: missing fields come from the defaults.
        let one =
            WeaponTable::from_json(r#"{"weapons": [{"name": "pistol", "damage": 30}]}"#).unwrap();
        assert_eq!(one.weapons[0].damage, 30.0);
        assert_eq!(one.weapons[0].magazine, WeaponDef::default().magazine);
        // Broken tables are refused with a reason.
        assert!(WeaponTable::new(Vec::new()).is_err());
        assert!(WeaponTable::new(vec![WeaponDef::default(); 8]).is_err());
        let dup = vec![WeaponDef::default(), WeaponDef::default()];
        assert!(WeaponTable::new(dup).unwrap_err().contains("duplicate"));
        let bad = WeaponDef {
            fire_interval_ticks: 0,
            ..WeaponDef::default()
        };
        assert!(WeaponTable::new(vec![bad]).is_err());
        let nan = WeaponDef {
            damage: f32::NAN,
            ..WeaponDef::default()
        };
        assert!(WeaponTable::new(vec![nan]).is_err());
        assert!(WeaponTable::from_json(r#"{"weapons": [{"magazine": 0}]}"#).is_err());
    }

    #[test]
    fn states_are_checked_against_their_table() {
        let one = WeaponTable::new(vec![WeaponDef::default()]).unwrap();
        let s = WeaponState::spawn_with(&one, &Loadout::all());
        assert_eq!(s.owned, 1, "bits past the table are ignored");
        assert!(s.is_valid(&one));
        // A state from the two-weapon table (launcher owned) is impossible with one.
        let two = WeaponState::spawn_with(&table(), &Loadout::all());
        assert!(!two.is_valid(&one));
        assert!(!{ s }.grant_weapon(&one, 1), "no weapon 1 in this table");
        // Found by fuzzing (`client_dispatch`): a reload with more ticks left than a reload
        // takes was accepted, and the HUD showed a negative reload progress.
        let reload_left = one.def(0).reload_ticks;
        assert!(WeaponState { reload_left, ..s }.is_valid(&one));
        let reload_left = reload_left + 1;
        assert!(!WeaponState { reload_left, ..s }.is_valid(&one));
    }
}
