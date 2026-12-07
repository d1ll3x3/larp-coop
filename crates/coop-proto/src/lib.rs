//! larp-coop wire protocol (version [`VERSION`]).
//!
//! Every UDP datagram is a [`seal`]ed packet: a 12-byte clear header (magic,
//! version, kind, sender, run, number), a body enciphered with a BLAKE3 XOF
//! stream, and a 16-byte BLAKE3 tag. The bodies are the [`Message`]s of this
//! module, little-endian, laid out by hand (no serde) so that the Linux and
//! Windows builds of `coop-bridge` agree byte for byte.
//!
//! Session shape: one `host` and up to [`MAX_REMOTES`] clients (`join` or
//! `bot`). The host numbers itself [`HOST_ID`] and each client 1..=8, gives
//! each a protagonist ([`Protagonist`]) and relays every client's state to
//! the other clients.
//!
//! The packet shape and seal follow an earlier GPL-3.0-or-later co-op
//! protocol for the same title; the message set is this project's own.
#![forbid(unsafe_code)]

pub mod bot;
pub mod interp;
pub mod seal;

/// The protocol version both ends must speak (in every packet header).
///
/// Version 2: combat and stance in every state (weapon, shot counter, health
/// percentage, pose bits, aim point while aiming) and [`Message::Revive`].
/// [`Message::WorldNpcs`], [`Message::NpcHit`] and [`Message::PartyReward`]
/// were added later as new kinds: an older peer drops them as unknown, so the
/// version stays 2.
pub const VERSION: u8 = 2;
/// The most combat and mission people the host shares in one [`Message::WorldNpcs`].
pub const MAX_MIRROR_NPCS: usize = 12;
/// The largest mission cash reward one [`Message::PartyReward`] carries.
pub const MAX_PARTY_REWARD: u32 = 500_000;
/// The most remote players one game shows (and one session takes besides the host).
pub const MAX_REMOTES: usize = 8;
/// The longest player name in bytes of UTF-8.
pub const MAX_NAME: usize = 24;
/// The most layered outfit items synced for one player (a full `Appearance`
/// is 15 + 8·64 = 527 bytes of body, well inside one datagram).
pub const MAX_OUTFIT_ITEMS: usize = 64;
/// The farthest a map coordinate may be from the origin (m), as positions are checked.
pub const MAX_COORD: f32 = 20_000.0;
/// The UDP port a host listens on unless told otherwise.
pub const DEFAULT_PORT: u16 = 27060;
/// Sender byte of the host, and of a client that has no number yet.
pub const HOST_ID: u8 = 0;
pub const NEWCOMER: u8 = 0xfe;

/// One of the title's two playable protagonists. Each co-op player plays one.
///
/// By default the host is [`Protagonist::Primary`], a joining client or a bot
/// [`Protagonist::Secondary`]; `Any` asks the host to choose (`--role auto`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
#[repr(u8)]
pub enum Protagonist {
    #[default]
    Any = 0,
    Primary = 1,
    Secondary = 2,
}

impl Protagonist {
    pub fn from_u8(b: u8) -> Option<Protagonist> {
        match b {
            0 => Some(Protagonist::Any),
            1 => Some(Protagonist::Primary),
            2 => Some(Protagonist::Secondary),
            _ => None,
        }
    }

    /// The other protagonist (`Any` stays `Any`).
    pub fn complement(self) -> Protagonist {
        match self {
            Protagonist::Primary => Protagonist::Secondary,
            Protagonist::Secondary => Protagonist::Primary,
            Protagonist::Any => Protagonist::Any,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Protagonist::Any => "auto",
            Protagonist::Primary => "primary",
            Protagonist::Secondary => "secondary",
        }
    }

    /// `primary` (`p1`, `a`, `1`), `secondary` (`p2`, `b`, `2`) or `auto`/`any`
    /// (`0`); case ignored.
    pub fn parse(text: &str) -> Option<Protagonist> {
        match text.trim().to_lowercase().as_str() {
            "primary" | "p1" | "a" | "1" => Some(Protagonist::Primary),
            "secondary" | "p2" | "b" | "2" => Some(Protagonist::Secondary),
            "auto" | "any" | "0" => Some(Protagonist::Any),
            _ => None,
        }
    }
}

impl std::fmt::Display for Protagonist {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.name())
    }
}

/// The protagonist the host gives a client that asks for `requested`, when
/// the host plays `host` and the other clients already play `taken`.
///
/// - The two protagonists are never doubled while one is free: a request
///   for the host's own protagonist, or `auto`, gets the free one (the
///   host's complement first).
/// - A request for a free protagonist is granted.
/// - With both already played (a third player), the request stands (or the
///   host's complement for `auto`): two of one protagonist cannot be avoided
///   then, and how such a third player is shown is left to the game side.
pub fn assign_role(host: Protagonist, requested: Protagonist, taken: &[Protagonist]) -> Protagonist {
    let busy = |p: Protagonist| p == host || taken.contains(&p);
    if requested != Protagonist::Any && !busy(requested) {
        return requested;
    }
    let preferred = match host {
        Protagonist::Any => Protagonist::Secondary,
        h => h.complement(),
    };
    for candidate in [preferred, Protagonist::Primary, Protagonist::Secondary] {
        if !busy(candidate) {
            return candidate;
        }
    }
    if requested != Protagonist::Any { requested } else { preferred }
}

/// What a player is doing, as bits of [`PlayerState::flags`].
pub mod flag {
    /// In a vehicle: the vehicle fields are sent.
    pub const IN_VEHICLE: u16 = 1 << 0;
    pub const JUMPING: u16 = 1 << 1;
    /// Off the ground and not swimming: falling or thrown.
    pub const IN_AIR: u16 = 1 << 2;
    pub const SWIMMING: u16 = 1 << 3;
    pub const RAGDOLL: u16 = 1 << 4;
    pub const DEAD: u16 = 1 << 5;
    /// Carries extended vehicle ownership metadata (`net_id`, `kind`) while `IN_VEHICLE`.
    pub const VEHICLE_META: u16 = 1 << 6;
    /// A synthetic state (bot or `--fake-pos`), not read from a game.
    pub const SYNTHETIC: u16 = 1 << 15;
}

/// What a player's body is doing, as bits of [`PlayerState::pose`].
pub mod pose {
    /// Crouched.
    pub const DUCKING: u16 = 1 << 0;
    pub const CLIMBING: u16 = 1 << 1;
    pub const VAULTING: u16 = 1 << 2;
    /// Diving into water.
    pub const DIVING: u16 = 1 << 3;
    /// Aiming a gun: [`PlayerState::aim_at`] is sent.
    pub const AIMING: u16 = 1 << 4;
    /// Down (low health, waiting for a partner's revive).
    pub const DOWNED: u16 = 1 << 5;
    /// In a story mission (the title's mission flag).
    pub const IN_MISSION: u16 = 1 << 6;
    /// In a cutscene, a scripted camera, a fade or a loading screen.
    pub const IN_CUTSCENE: u16 = 1 << 7;
    /// Every bit this version knows; others are refused.
    pub const KNOWN: u16 = DUCKING | CLIMBING | VAULTING | DIVING | AIMING | DOWNED | IN_MISSION | IN_CUTSCENE;
}

/// What a mirrored person is doing, as bits of [`MirrorNpc::flags`].
pub mod npc_flag {
    /// Fights the players (in combat, or dislikes or hates them).
    pub const HOSTILE: u8 = 1 << 0;
    pub const DEAD: u8 = 1 << 1;
    pub const SHOOTING: u8 = 1 << 2;
    pub const AIMING: u8 = 1 << 3;
    /// Every bit this version knows; others are refused.
    pub const KNOWN: u8 = HOSTILE | DEAD | SHOOTING | AIMING;
}

/// One combat or mission person of the host's world, for the guests to mirror.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct MirrorNpc {
    /// The host's number for this person (stable while it lives; never 0).
    pub id: u16,
    /// The title's 64-bit model key.
    pub model: u64,
    pub position: [f32; 3],
    /// Radians, 0 north, counter-clockwise.
    pub heading: f32,
    /// The weapon in hand (0: none).
    pub weapon: u32,
    /// 0..=100.
    pub health_pct: u8,
    /// [`npc_flag`] bits.
    pub flags: u8,
}

impl MirrorNpc {
    pub fn has(&self, f: u8) -> bool {
        self.flags & f != 0
    }
}

/// How fast a player on foot moves.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum Gait {
    #[default]
    Still = 0,
    Walk = 1,
    Run = 2,
    Sprint = 3,
}

impl Gait {
    pub fn from_u8(b: u8) -> Gait {
        match b {
            1 => Gait::Walk,
            2 => Gait::Run,
            3 => Gait::Sprint,
            _ => Gait::Still,
        }
    }
}

/// Coarse vehicle physics domain for ground/water/air synchronization.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum VehicleKind {
    #[default]
    Ground = 0,
    Bike = 1,
    Boat = 2,
    Air = 3,
}

impl VehicleKind {
    pub fn from_u8(b: u8) -> Option<VehicleKind> {
        match b {
            0 => Some(VehicleKind::Ground),
            1 => Some(VehicleKind::Bike),
            2 => Some(VehicleKind::Boat),
            3 => Some(VehicleKind::Air),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            VehicleKind::Ground => "ground",
            VehicleKind::Bike => "bike",
            VehicleKind::Boat => "boat",
            VehicleKind::Air => "air",
        }
    }
}

/// The vehicle a player is in.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct VehicleState {
    /// The title's 64-bit model key.
    pub model: u64,
    pub position: [f32; 3],
    /// Radians: pitch, roll, yaw (rotation order 2).
    pub rotation: [f32; 3],
    pub velocity: [f32; 3],
    /// -1: the driver's seat.
    pub seat: i8,
    /// Physics class (ground, bike, boat, air).
    pub kind: VehicleKind,
    /// Host-authoritative network vehicle ID (0 = unassigned).
    pub net_id: u16,
}

/// One player at one moment, as their own game has them.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PlayerState {
    /// The sender's clock in ms; it only has to run evenly.
    pub time_ms: u32,
    pub role: Protagonist,
    pub flags: u16,
    pub gait: Gait,
    pub position: [f32; 3],
    pub velocity: [f32; 3],
    /// Radians, as the title counts them: 0 is north, counter-clockwise.
    pub heading: f32,
    pub health: u16,
    /// The title's 64-bit model key of the character (0: not known).
    pub model: u64,
    /// The outfit, by the title's name hash for it (0: not known).
    pub outfit: u32,
    /// With [`flag::IN_VEHICLE`].
    pub vehicle: VehicleState,
    /// The weapon in hand, by the title's hash for it (0: none).
    pub weapon: u32,
    /// A wrapping count of the shots fired (each new one is shown once).
    pub shots: u8,
    /// Health as a percentage of the most (0..=100).
    pub health_pct: u8,
    /// [`pose`] bits.
    pub pose: u16,
    /// Where they aim, with [`pose::AIMING`] (otherwise zero).
    pub aim_at: [f32; 3],
}

impl PlayerState {
    pub fn posed(&self, p: u16) -> bool {
        self.pose & p != 0
    }

    pub fn has(&self, f: u16) -> bool {
        self.flags & f != 0
    }
}

/// The host's world: clock and weather (two weather-type hashes and the mix
/// from the first to the second, 0..1).
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WorldState {
    pub hour: u8,
    pub minute: u8,
    pub second: u8,
    pub weather: u32,
    pub weather_next: u32,
    pub weather_mix: f32,
}

impl WorldState {
    pub fn seconds(&self) -> i32 {
        i32::from(self.hour) * 3600 + i32::from(self.minute) * 60 + i32::from(self.second)
    }

    /// Seconds between the two clocks, the short way round midnight.
    pub fn clock_apart(&self, other: &WorldState) -> i32 {
        let apart = (self.seconds() - other.seconds()).rem_euclid(86_400);
        apart.min(86_400 - apart)
    }
}

/// Why a host turns a client away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum Refusal {
    Full = 1,
    Version = 2,
}

impl Refusal {
    fn from_u8(b: u8) -> Option<Refusal> {
        match b {
            1 => Some(Refusal::Full),
            2 => Some(Refusal::Version),
            _ => None,
        }
    }
}

/// One entry of the host's roster.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Member {
    pub id: u8,
    pub role: Protagonist,
    pub name: String,
}

/// One equipped layered clothing item (MetaPed item hash and optional palette/swatch hash).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct OutfitItem {
    pub item: u32,
    pub palette: u32,
}

/// A player's equipped layered outfit items for `model`.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Appearance {
    pub model: u64,
    pub hash: u32,
    pub items: Vec<OutfitItem>,
}

/// Deterministic 32-bit FNV-1a digest of `(model, items)` (never 0 when `items` is non-empty).
pub fn appearance_hash(model: u64, items: &[OutfitItem]) -> u32 {
    if model == 0 || items.is_empty() {
        return 0;
    }
    let mut h: u32 = 0x811c_9dc5;
    for b in model.to_le_bytes() {
        h ^= u32::from(b);
        h = h.wrapping_mul(0x0100_0193);
    }
    for it in items.iter().take(MAX_OUTFIT_ITEMS) {
        for b in it.item.to_le_bytes().into_iter().chain(it.palette.to_le_bytes()) {
            h ^= u32::from(b);
            h = h.wrapping_mul(0x0100_0193);
        }
    }
    if h == 0 { 1 } else { h }
}

/// A player's map waypoint: `active` with where it is, or cleared.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WaypointState {
    pub active: bool,
    /// Meaningful only while `active`.
    pub position: [f32; 3],
}

impl WaypointState {
    pub const CLEARED: WaypointState = WaypointState { active: false, position: [0.0; 3] };

    pub fn at(position: [f32; 3]) -> WaypointState {
        WaypointState { active: true, position }
    }

    /// Whether `self` is worth sending again after `last` was sent: set,
    /// cleared, or moved more than `moved_m` metres (in the map plane).
    pub fn differs(&self, last: &WaypointState, moved_m: f32) -> bool {
        match (self.active, last.active) {
            (true, true) => (self.position[0] - last.position[0]).hypot(self.position[1] - last.position[1]) > moved_m,
            (a, b) => a != b,
        }
    }
}

/// The body of one packet.
#[derive(Debug, Clone, PartialEq)]
pub enum Message {
    /// A client asks in, wishing to play `role` (`Any`: the host chooses).
    Hello { version: u8, role: Protagonist, name: String },
    /// The host takes the client in as `id`, playing `role`; the host plays
    /// `host_role` under `host_name`.
    Welcome { id: u8, role: Protagonist, host_role: Protagonist, host_name: String },
    /// The state of player `player` (the sender's own, or relayed by the host).
    State { player: u8, state: PlayerState },
    /// The host's clock and weather.
    World(WorldState),
    /// A clock reading to be echoed in a [`Message::Pong`] (round trip).
    Ping(u32),
    Pong(u32),
    /// Everyone in the session (from the host).
    Roster(Vec<Member>),
    /// The sender leaves.
    Leave,
    Refuse(Refusal),
    /// Layered outfit items of `player` (the sender's own, or relayed by the host).
    Appearance { player: u8, appearance: Appearance },
    /// The map waypoint of `player` (the sender's own, or relayed by the host).
    Waypoint { player: u8, waypoint: WaypointState },
    /// Player `from` revived the downed player `target` (sent up to three
    /// times; `seq` tells repeats apart from a new revive). The host relays it
    /// to `target`.
    Revive { from: u8, target: u8, seq: u32 },
    /// The host's combat and mission people near it (at most
    /// [`MAX_MIRROR_NPCS`]; empty: none any more), numbered `seq` (wrapping)
    /// so an older list arriving late is told apart.
    WorldNpcs { seq: u16, npcs: Vec<MirrorNpc> },
    /// A guest hit the host's person `npc_id` for `damage` with `weapon`
    /// (guest to host only; the sender is the shooter).
    NpcHit { npc_id: u16, damage: u16, weapon: u32 },
    /// The host earned `amount` of mission cash, shared (host to guests; sent
    /// up to three times, `seq` tells repeats apart).
    PartyReward { seq: u32, amount: u32 },
}

const HELLO: u8 = 1;
const WELCOME: u8 = 2;
const STATE: u8 = 3;
const WORLD: u8 = 4;
const PING: u8 = 5;
const PONG: u8 = 6;
const ROSTER: u8 = 7;
const LEAVE: u8 = 8;
const REFUSE: u8 = 9;
const APPEARANCE: u8 = 10;
const WAYPOINT: u8 = 11;
const REVIVE: u8 = 12;
const WORLD_NPCS: u8 = 13;
const NPC_HIT: u8 = 14;
const PARTY_REWARD: u8 = 15;

struct Writer(Vec<u8>);

impl Writer {
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend(v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend(v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend(v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.0.extend(v.to_le_bytes());
    }
    fn vector(&mut self, v: [f32; 3]) {
        v.into_iter().for_each(|c| self.f32(c));
    }
    fn name(&mut self, name: &str) {
        let name = clean_name(name);
        self.u8(name.len() as u8);
        self.0.extend(name.as_bytes());
    }
    fn state(&mut self, s: &PlayerState) {
        let has_veh = s.has(flag::IN_VEHICLE);
        let has_meta = has_veh && (s.vehicle.net_id != 0 || s.vehicle.kind != VehicleKind::Ground);
        let flags = if has_meta { s.flags | flag::VEHICLE_META } else { s.flags & !flag::VEHICLE_META };
        self.u32(s.time_ms);
        self.u8(s.role as u8);
        self.u16(flags);
        self.u8(s.gait as u8);
        self.vector(s.position);
        self.vector(s.velocity);
        self.f32(s.heading);
        self.u16(s.health);
        self.u64(s.model);
        self.u32(s.outfit);
        if has_veh {
            self.u64(s.vehicle.model);
            self.vector(s.vehicle.position);
            self.vector(s.vehicle.rotation);
            self.vector(s.vehicle.velocity);
            self.u8(s.vehicle.seat as u8);
        }
        self.u32(s.weapon);
        self.u8(s.shots);
        self.u8(s.health_pct.min(100));
        self.u16(s.pose & pose::KNOWN);
        if s.posed(pose::AIMING) {
            self.vector(s.aim_at);
        }
        if has_meta {
            self.u16(s.vehicle.net_id);
            self.u8(s.vehicle.kind as u8);
        }
    }
}

struct Reader<'a>(&'a [u8]);

impl Reader<'_> {
    fn take<const N: usize>(&mut self) -> Option<[u8; N]> {
        let (head, rest) = self.0.split_first_chunk::<N>()?;
        self.0 = rest;
        Some(*head)
    }
    fn u8(&mut self) -> Option<u8> {
        self.take::<1>().map(|b| b[0])
    }
    fn u16(&mut self) -> Option<u16> {
        self.take().map(u16::from_le_bytes)
    }
    fn u32(&mut self) -> Option<u32> {
        self.take().map(u32::from_le_bytes)
    }
    fn u64(&mut self) -> Option<u64> {
        self.take().map(u64::from_le_bytes)
    }
    /// A finite float only: a NaN or infinity never reaches the game.
    fn f32(&mut self) -> Option<f32> {
        self.take().map(f32::from_le_bytes).filter(|v| v.is_finite())
    }
    fn vector(&mut self) -> Option<[f32; 3]> {
        Some([self.f32()?, self.f32()?, self.f32()?])
    }
    fn role(&mut self) -> Option<Protagonist> {
        Protagonist::from_u8(self.u8()?)
    }
    fn name(&mut self) -> Option<String> {
        let len = usize::from(self.u8()?);
        if len > MAX_NAME || len > self.0.len() {
            return None;
        }
        let (bytes, rest) = self.0.split_at(len);
        self.0 = rest;
        Some(clean_name(std::str::from_utf8(bytes).ok()?))
    }
    fn state(&mut self) -> Option<PlayerState> {
        let mut s = PlayerState {
            time_ms: self.u32()?,
            role: self.role()?,
            flags: self.u16()?,
            gait: Gait::from_u8(self.u8()?),
            position: self.vector()?,
            velocity: self.vector()?,
            heading: self.f32()?,
            health: self.u16()?,
            model: self.u64()?,
            outfit: self.u32()?,
            ..PlayerState::default()
        };
        if s.has(flag::VEHICLE_META) && !s.has(flag::IN_VEHICLE) {
            return None;
        }
        if s.has(flag::IN_VEHICLE) {
            s.vehicle = VehicleState {
                model: self.u64()?,
                position: self.vector()?,
                rotation: self.vector()?,
                velocity: self.vector()?,
                seat: self.u8()? as i8,
                kind: VehicleKind::Ground,
                net_id: 0,
            };
        }
        s.weapon = self.u32()?;
        s.shots = self.u8()?;
        s.health_pct = self.u8().filter(|p| *p <= 100)?;
        s.pose = self.u16().filter(|p| p & !pose::KNOWN == 0)?;
        if s.posed(pose::AIMING) {
            s.aim_at = self.vector().filter(|v| v.iter().all(|c| c.abs() <= MAX_COORD))?;
        }
        if s.has(flag::VEHICLE_META) {
            s.vehicle.net_id = self.u16()?;
            s.vehicle.kind = VehicleKind::from_u8(self.u8()?)?;
            s.flags &= !flag::VEHICLE_META;
        }
        Some(s)
    }
}

/// A name as shown: printable, at most [`MAX_NAME`] bytes, never empty.
pub fn clean_name(name: &str) -> String {
    let mut out = String::new();
    for c in name.trim().chars().filter(|c| !c.is_control()) {
        if out.len() + c.len_utf8() > MAX_NAME {
            break;
        }
        out.push(c);
    }
    if out.is_empty() {
        out.push_str("Player");
    }
    out
}

impl Message {
    /// The kind byte for the packet header, and the body.
    pub fn encode(&self) -> (u8, Vec<u8>) {
        let mut w = Writer(Vec::with_capacity(96));
        let kind = match self {
            Message::Hello { version, role, name } => {
                w.u8(*version);
                w.u8(*role as u8);
                w.name(name);
                HELLO
            }
            Message::Welcome { id, role, host_role, host_name } => {
                w.u8(*id);
                w.u8(*role as u8);
                w.u8(*host_role as u8);
                w.name(host_name);
                WELCOME
            }
            Message::State { player, state } => {
                w.u8(*player);
                w.state(state);
                STATE
            }
            Message::World(world) => {
                w.u8(world.hour);
                w.u8(world.minute);
                w.u8(world.second);
                w.u32(world.weather);
                w.u32(world.weather_next);
                w.f32(world.weather_mix);
                WORLD
            }
            Message::Ping(t) => {
                w.u32(*t);
                PING
            }
            Message::Pong(t) => {
                w.u32(*t);
                PONG
            }
            Message::Roster(members) => {
                let n = members.len().min(MAX_REMOTES + 1);
                w.u8(n as u8);
                for m in &members[..n] {
                    w.u8(m.id);
                    w.u8(m.role as u8);
                    w.name(&m.name);
                }
                ROSTER
            }
            Message::Leave => LEAVE,
            Message::Refuse(why) => {
                w.u8(*why as u8);
                REFUSE
            }
            Message::Appearance { player, appearance } => {
                w.u8(*player);
                w.u64(appearance.model);
                w.u32(appearance.hash);
                let n = appearance.items.len().min(MAX_OUTFIT_ITEMS);
                w.u8(n as u8);
                for it in &appearance.items[..n] {
                    w.u32(it.item);
                    w.u32(it.palette);
                }
                APPEARANCE
            }
            Message::Waypoint { player, waypoint } => {
                w.u8(*player);
                w.u8(u8::from(waypoint.active));
                if waypoint.active {
                    w.vector(waypoint.position);
                }
                WAYPOINT
            }
            Message::Revive { from, target, seq } => {
                w.u8(*from);
                w.u8(*target);
                w.u32(*seq);
                REVIVE
            }
            Message::WorldNpcs { seq, npcs } => {
                w.u16(*seq);
                let n = npcs.len().min(MAX_MIRROR_NPCS);
                w.u8(n as u8);
                for p in &npcs[..n] {
                    w.u16(p.id);
                    w.u64(p.model);
                    w.vector(p.position);
                    w.f32(p.heading);
                    w.u32(p.weapon);
                    w.u8(p.health_pct.min(100));
                    w.u8(p.flags & npc_flag::KNOWN);
                }
                WORLD_NPCS
            }
            Message::NpcHit { npc_id, damage, weapon } => {
                w.u16(*npc_id);
                w.u16(*damage);
                w.u32(*weapon);
                NPC_HIT
            }
            Message::PartyReward { seq, amount } => {
                w.u32(*seq);
                w.u32((*amount).min(MAX_PARTY_REWARD));
                PARTY_REWARD
            }
        };
        (kind, w.0)
    }

    /// The message of kind `kind` in `body`; `None` for anything malformed,
    /// including trailing bytes and non-finite floats.
    pub fn decode(kind: u8, body: &[u8]) -> Option<Message> {
        let mut r = Reader(body);
        let message = match kind {
            HELLO => Message::Hello { version: r.u8()?, role: r.role()?, name: r.name()? },
            WELCOME => Message::Welcome {
                id: r.u8()?,
                role: r.role()?,
                host_role: r.role()?,
                host_name: r.name()?,
            },
            STATE => Message::State { player: r.u8()?, state: r.state()? },
            WORLD => Message::World(WorldState {
                hour: r.u8().filter(|h| *h < 24)?,
                minute: r.u8().filter(|m| *m < 60)?,
                second: r.u8().filter(|s| *s < 60)?,
                weather: r.u32()?,
                weather_next: r.u32()?,
                weather_mix: r.f32()?.clamp(0.0, 1.0),
            }),
            PING => Message::Ping(r.u32()?),
            PONG => Message::Pong(r.u32()?),
            ROSTER => {
                let n = usize::from(r.u8()?);
                if n > MAX_REMOTES + 1 {
                    return None;
                }
                let mut members = Vec::with_capacity(n);
                for _ in 0..n {
                    members.push(Member { id: r.u8()?, role: r.role()?, name: r.name()? });
                }
                Message::Roster(members)
            }
            LEAVE => Message::Leave,
            REFUSE => Message::Refuse(Refusal::from_u8(r.u8()?)?),
            APPEARANCE => {
                let player = r.u8()?;
                let model = r.u64()?;
                let hash = r.u32()?;
                let n = usize::from(r.u8()?);
                if n > MAX_OUTFIT_ITEMS {
                    return None;
                }
                let mut items = Vec::with_capacity(n);
                for _ in 0..n {
                    items.push(OutfitItem { item: r.u32()?, palette: r.u32()? });
                }
                Message::Appearance { player, appearance: Appearance { model, hash, items } }
            }
            WAYPOINT => {
                let player = r.u8()?;
                let waypoint = match r.u8()? {
                    0 => WaypointState::CLEARED,
                    1 => WaypointState::at(r.vector().filter(|v| v.iter().all(|c| c.abs() <= MAX_COORD))?),
                    _ => return None,
                };
                Message::Waypoint { player, waypoint }
            }
            REVIVE => Message::Revive { from: r.u8()?, target: r.u8()?, seq: r.u32()? },
            WORLD_NPCS => {
                let seq = r.u16()?;
                let n = usize::from(r.u8()?);
                if n > MAX_MIRROR_NPCS {
                    return None;
                }
                let mut npcs = Vec::with_capacity(n);
                for _ in 0..n {
                    npcs.push(MirrorNpc {
                        id: r.u16().filter(|id| *id != 0)?,
                        model: r.u64()?,
                        position: r.vector().filter(|v| v.iter().all(|c| c.abs() <= MAX_COORD))?,
                        heading: r.f32()?,
                        weapon: r.u32()?,
                        health_pct: r.u8().filter(|p| *p <= 100)?,
                        flags: r.u8().filter(|f| f & !npc_flag::KNOWN == 0)?,
                    });
                }
                Message::WorldNpcs { seq, npcs }
            }
            NPC_HIT => Message::NpcHit { npc_id: r.u16().filter(|id| *id != 0)?, damage: r.u16()?, weapon: r.u32()? },
            PARTY_REWARD => Message::PartyReward { seq: r.u32()?, amount: r.u32().filter(|a| (1..=MAX_PARTY_REWARD).contains(a))? },
            _ => return None,
        };
        r.0.is_empty().then_some(message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn walking() -> PlayerState {
        PlayerState {
            time_ms: 123_456,
            role: Protagonist::Secondary,
            flags: flag::JUMPING | flag::SYNTHETIC,
            gait: Gait::Run,
            position: [-1200.5, 3301.25, 31.0],
            velocity: [3.5, -0.25, 0.0],
            heading: 4.71,
            health: 200,
            model: 0x1234_5678_9abc_def0,
            outfit: 0xdead_beef,
            vehicle: VehicleState::default(),
            weapon: 0x1b06_d571,
            shots: 250,
            health_pct: 87,
            pose: pose::DUCKING,
            aim_at: [0.0; 3],
        }
    }

    fn aiming() -> PlayerState {
        PlayerState { pose: pose::AIMING | pose::VAULTING, aim_at: [-1180.0, 3340.5, 33.0], shots: 3, ..walking() }
    }

    fn driving() -> PlayerState {
        PlayerState {
            flags: flag::IN_VEHICLE,
            role: Protagonist::Primary,
            vehicle: VehicleState {
                model: 0x0bad_cafe_0000_0001,
                position: [10.0, 20.0, 30.0],
                rotation: [0.1, -0.2, 3.0],
                velocity: [15.0, 0.0, -1.0],
                seat: -1,
                ..VehicleState::default()
            },
            ..walking()
        }
    }

    fn roundtrip(m: Message) {
        let (kind, body) = m.encode();
        assert_eq!(Message::decode(kind, &body), Some(m.clone()), "{m:?}");
        // One byte short, or one too many, is not a message.
        if !body.is_empty() {
            assert_eq!(Message::decode(kind, &body[..body.len() - 1]), None, "{m:?} short");
        }
        let mut long = body.clone();
        long.push(0);
        assert_eq!(Message::decode(kind, &long), None, "{m:?} long");
    }

    #[test]
    fn every_message_roundtrips() {
        for role in [Protagonist::Any, Protagonist::Primary, Protagonist::Secondary] {
            roundtrip(Message::Hello { version: VERSION, role, name: "Dani".into() });
            roundtrip(Message::Welcome {
                id: 3,
                role,
                host_role: role.complement(),
                host_name: "Host ñ".into(),
            });
        }
        roundtrip(Message::State { player: 0, state: walking() });
        roundtrip(Message::State { player: 7, state: driving() });
        roundtrip(Message::State { player: 2, state: aiming() });
        roundtrip(Message::State { player: 2, state: PlayerState { pose: pose::DOWNED, health_pct: 10, ..driving() } });
        roundtrip(Message::Revive { from: 1, target: 0, seq: 7 });
        roundtrip(Message::Revive { from: 0, target: 3, seq: u32::MAX });
        roundtrip(Message::World(WorldState {
            hour: 23,
            minute: 59,
            second: 1,
            weather: 0xaabb_ccdd,
            weather_next: 7,
            weather_mix: 0.25,
        }));
        roundtrip(Message::Ping(u32::MAX));
        roundtrip(Message::Pong(17));
        roundtrip(Message::Roster(vec![
            Member { id: 0, role: Protagonist::Primary, name: "host".into() },
            Member { id: 1, role: Protagonist::Secondary, name: "BotTest".into() },
        ]));
        roundtrip(Message::Refuse(Refusal::Full));
        roundtrip(Message::Refuse(Refusal::Version));
        let items = vec![
            OutfitItem { item: 0x1122_3344, palette: 0x5566_7788 },
            OutfitItem { item: 0x99aa_bbcc, palette: 0 },
        ];
        roundtrip(Message::Appearance {
            player: 0,
            appearance: Appearance {
                model: 0x1234_5678_9abc_def0,
                hash: appearance_hash(0x1234_5678_9abc_def0, &items),
                items,
            },
        });
        roundtrip(Message::Waypoint { player: 2, waypoint: WaypointState::at([-1234.5, 2500.25, 31.0]) });
        roundtrip(Message::Waypoint { player: 0, waypoint: WaypointState::CLEARED });
        let (kind, body) = Message::Leave.encode();
        assert!(body.is_empty());
        assert_eq!(Message::decode(kind, &body), Some(Message::Leave));
    }

    #[test]
    fn vehicle_kind_and_net_id_roundtrip_for_every_kind() {
        for kind in [VehicleKind::Ground, VehicleKind::Bike, VehicleKind::Boat, VehicleKind::Air] {
            assert_eq!(VehicleKind::from_u8(kind as u8), Some(kind));
            for net_id in [0u16, 1, 0x1234, u16::MAX] {
                let mut s = driving();
                s.vehicle.kind = kind;
                s.vehicle.net_id = net_id;
                roundtrip(Message::State { player: 1, state: s });
                let (k, body) = Message::State { player: 1, state: s }.encode();
                let Some(Message::State { state: back, .. }) = Message::decode(k, &body) else { panic!("{s:?}") };
                assert_eq!((back.vehicle.kind, back.vehicle.net_id), (kind, net_id));
                assert_eq!(back.flags & flag::VEHICLE_META, 0, "the wire-only bit never reaches the caller");
            }
        }
        assert_eq!(VehicleKind::from_u8(4), None);
        assert_eq!(VehicleKind::default(), VehicleKind::Ground);
        assert_eq!([VehicleKind::Ground.name(), VehicleKind::Air.name()], ["ground", "air"]);
    }

    #[test]
    fn vehicle_metadata_costs_nothing_when_absent_and_three_bytes_when_present() {
        let (_, plain) = Message::State { player: 1, state: driving() }.encode();
        let tagged = PlayerState { vehicle: VehicleState { kind: VehicleKind::Boat, net_id: 9, ..driving().vehicle }, ..driving() };
        let (_, meta) = Message::State { player: 1, state: tagged }.encode();
        assert_eq!(meta.len(), plain.len() + 3);
        // On foot, whatever the vehicle fields say, nothing is written for them.
        let foot = PlayerState { vehicle: VehicleState { kind: VehicleKind::Air, net_id: 5, ..VehicleState::default() }, ..walking() };
        let (_, a) = Message::State { player: 1, state: foot }.encode();
        let (_, b) = Message::State { player: 1, state: walking() }.encode();
        assert_eq!(a, b);
        // A caller that leaves VEHICLE_META set by mistake on a plain state does not corrupt it.
        let stray = PlayerState { flags: driving().flags | flag::VEHICLE_META, ..driving() };
        let (k, body) = Message::State { player: 1, state: stray }.encode();
        assert_eq!(Message::decode(k, &body), Some(Message::State { player: 1, state: driving() }));
    }

    #[test]
    fn malformed_vehicle_metadata_is_rejected() {
        let tagged = PlayerState { vehicle: VehicleState { kind: VehicleKind::Air, net_id: 0x0102, ..driving().vehicle }, ..driving() };
        let (k, body) = Message::State { player: 1, state: tagged }.encode();
        // The kind is the last byte: anything above 3 is no kind at all.
        for bad in [4u8, 7, 0xff] {
            let mut b = body.clone();
            *b.last_mut().unwrap() = bad;
            assert_eq!(Message::decode(k, &b), None, "kind {bad}");
        }
        // VEHICLE_META without IN_VEHICLE: rejected (flags sit after player, time and role).
        let (k, mut b) = Message::State { player: 1, state: walking() }.encode();
        let flags = u16::from_le_bytes([b[6], b[7]]) | flag::VEHICLE_META;
        b[6..8].copy_from_slice(&flags.to_le_bytes());
        assert_eq!(Message::decode(k, &b), None);
        // Truncated metadata is not a message either.
        assert_eq!(Message::decode(k, &body[..body.len() - 2]), None);
    }

    #[test]
    fn appearance_hash_and_limits_work() {
        let items = [OutfitItem { item: 0x10, palette: 0x20 }, OutfitItem { item: 0x30, palette: 0 }];
        assert_eq!(appearance_hash(0, &items), 0);
        assert_eq!(appearance_hash(0x1234, &[]), 0);
        let h1 = appearance_hash(0x1234, &items);
        let h2 = appearance_hash(0x1234, &[OutfitItem { item: 0x10, palette: 0x21 }, OutfitItem { item: 0x30, palette: 0 }]);
        assert_ne!(h1, 0);
        assert_ne!(h1, h2);
        // Reject item count > MAX_OUTFIT_ITEMS.
        let mut bad = vec![0u8; 1 + 8 + 4 + 1];
        bad[13] = (MAX_OUTFIT_ITEMS + 1) as u8;
        assert_eq!(Message::decode(APPEARANCE, &bad), None);
    }

    #[test]
    fn a_full_64_item_appearance_fits_one_sealed_datagram() {
        assert_eq!(MAX_OUTFIT_ITEMS, 64);
        let items: Vec<OutfitItem> =
            (0..MAX_OUTFIT_ITEMS as u32).map(|i| OutfitItem { item: 0x8000_0000 | i, palette: 0x44e2_1c90 }).collect();
        let model = 0xfbf1_dae4_1545_b75d;
        let m = Message::Appearance { player: 3, appearance: Appearance { model, hash: appearance_hash(model, &items), items: items.clone() } };
        let (kind, body) = m.encode();
        assert_eq!(body.len(), 1 + 8 + 4 + 1 + 8 * MAX_OUTFIT_ITEMS);
        assert_eq!(Message::decode(kind, &body), Some(m));
        let key = seal::Key::from_secret("fits");
        let packet = seal::seal(&key, seal::Header { kind, sender: 1, run: 1, number: 1 }, &body);
        assert!(packet.len() < 1200, "{} bytes", packet.len());
        assert_eq!(seal::open(&key, &packet).map(|(_, b)| b), Ok(body.clone()));
        // The upper half of the hash range (dropped by the old 32-item cap) is hashed too.
        let mut fewer = items.clone();
        fewer.truncate(32);
        assert_ne!(appearance_hash(model, &items), appearance_hash(model, &fewer));
        // More than the cap is never encoded.
        let mut too_many = items;
        too_many.push(OutfitItem { item: 1, palette: 0 });
        let (_, body) = Message::Appearance { player: 3, appearance: Appearance { model, hash: 1, items: too_many } }.encode();
        assert_eq!(body.len(), 1 + 8 + 4 + 1 + 8 * MAX_OUTFIT_ITEMS);
    }

    #[test]
    fn the_protagonist_travels_in_each_state() {
        for role in [Protagonist::Any, Protagonist::Primary, Protagonist::Secondary] {
            let state = PlayerState { role, ..walking() };
            let (kind, body) = Message::State { player: 1, state }.encode();
            match Message::decode(kind, &body) {
                Some(Message::State { state: got, .. }) => assert_eq!(got.role, role),
                other => panic!("{other:?}"),
            }
        }
        // An unknown protagonist byte is not a state.
        let (kind, mut body) = Message::State { player: 1, state: walking() }.encode();
        body[1 + 4] = 9;
        assert_eq!(Message::decode(kind, &body), None);
    }

    #[test]
    fn non_finite_numbers_and_bad_fields_are_refused() {
        let (kind, mut body) = Message::State { player: 1, state: walking() }.encode();
        // position.x is after player(1) time(4) role(1) flags(2) gait(1).
        body[9..13].copy_from_slice(&f32::NAN.to_le_bytes());
        assert_eq!(Message::decode(kind, &body), None);
        let (kind, mut body) = Message::World(WorldState::default()).encode();
        body[0] = 24;
        assert_eq!(Message::decode(kind, &body), None);
        assert_eq!(Message::decode(200, &[]), None);
        let (kind, mut body) = Message::Hello { version: 1, role: Protagonist::Any, name: "x".into() }.encode();
        body[2] = 200; // a name longer than what follows
        assert_eq!(Message::decode(kind, &body), None);
    }

    #[test]
    fn waypoints_are_compact_and_strictly_checked() {
        // player + active, and the position only while active.
        let (kind, body) = Message::Waypoint { player: 1, waypoint: WaypointState::CLEARED }.encode();
        assert_eq!((kind, body.len()), (WAYPOINT, 2));
        let set = Message::Waypoint { player: 1, waypoint: WaypointState::at([MAX_COORD, -MAX_COORD, 0.0]) };
        let (kind, body) = set.encode();
        assert_eq!(body.len(), 2 + 12);
        assert_eq!(Message::decode(kind, &body), Some(set));
        // A cleared waypoint carries no position: trailing bytes are refused.
        let mut cleared_with_tail = body.clone();
        cleared_with_tail[1] = 0;
        assert_eq!(Message::decode(kind, &cleared_with_tail), None);
        // Neither another "active" byte nor a missing position.
        let mut odd = body.clone();
        odd[1] = 2;
        assert_eq!(Message::decode(kind, &odd), None);
        assert_eq!(Message::decode(kind, &body[..2]), None);
        // Non-finite or off-map coordinates.
        for bad in [f32::NAN, f32::INFINITY, f32::NEG_INFINITY, MAX_COORD + 1.0, -30_000.0] {
            for axis in 0..3 {
                let mut b = body.clone();
                b[2 + 4 * axis..6 + 4 * axis].copy_from_slice(&bad.to_le_bytes());
                assert_eq!(Message::decode(kind, &b), None, "{bad} on axis {axis}");
            }
        }
        // What counts as a change worth sending.
        let a = WaypointState::at([10.0, 10.0, 0.0]);
        assert!(!a.differs(&a, 2.0));
        assert!(!WaypointState::at([11.5, 10.0, 50.0]).differs(&a, 2.0), "height alone (and 1.5 m) is no move");
        assert!(WaypointState::at([12.5, 10.0, 0.0]).differs(&a, 2.0));
        assert!(WaypointState::CLEARED.differs(&a, 2.0) && a.differs(&WaypointState::CLEARED, 2.0));
        assert!(!WaypointState::CLEARED.differs(&WaypointState { active: false, position: [5.0; 3] }, 2.0));
    }

    #[test]
    fn combat_and_stance_travel_compactly_and_are_checked() {
        // The aim point travels only while aiming: 12 bytes more.
        let (_, plain) = Message::State { player: 1, state: walking() }.encode();
        let (kind, aimed) = Message::State { player: 1, state: aiming() }.encode();
        assert_eq!(aimed.len(), plain.len() + 12);
        // Not aiming: whatever aim point the sender had is not sent, and arrives as zero.
        let stray = PlayerState { aim_at: [5.0; 3], ..walking() };
        let (k, b) = Message::State { player: 1, state: stray }.encode();
        assert_eq!(b.len(), plain.len());
        match Message::decode(k, &b) {
            Some(Message::State { state, .. }) => assert_eq!(state.aim_at, [0.0; 3]),
            other => panic!("{other:?}"),
        }
        // The tail: weapon(4) shots(1) health_pct(1) pose(2) aim(12).
        let tail = aimed.len() - 20;
        assert_eq!(&aimed[tail..tail + 4], &0x1b06_d571u32.to_le_bytes());
        assert_eq!(aimed[tail + 4], 3);
        assert_eq!(aimed[tail + 5], 87);
        // A health percentage over 100, an unknown pose bit or an off-map aim point is no state.
        let mut bad = aimed.clone();
        bad[tail + 5] = 101;
        assert_eq!(Message::decode(kind, &bad), None);
        let mut bad = aimed.clone();
        bad[tail + 7] = 0x80;
        assert_eq!(Message::decode(kind, &bad), None);
        for v in [f32::NAN, MAX_COORD * 2.0] {
            let mut bad = aimed.clone();
            bad[tail + 8..tail + 12].copy_from_slice(&v.to_le_bytes());
            assert_eq!(Message::decode(kind, &bad), None, "{v}");
        }
        // The sender's health percentage is capped and its unknown pose bits dropped.
        let (k, b) = Message::State { player: 1, state: PlayerState { health_pct: 250, pose: 0xff00 | pose::DIVING, ..walking() } }.encode();
        match Message::decode(k, &b) {
            Some(Message::State { state, .. }) => assert_eq!((state.health_pct, state.pose), (100, pose::DIVING)),
            other => panic!("{other:?}"),
        }
        // Pose bits are distinct, and the reserved ones are kept for later.
        let all = [pose::DUCKING, pose::CLIMBING, pose::VAULTING, pose::DIVING, pose::AIMING, pose::DOWNED, pose::IN_MISSION, pose::IN_CUTSCENE];
        assert_eq!(all.iter().fold(0, |a, b| a | b), pose::KNOWN);
        assert_eq!(pose::KNOWN.count_ones(), 8);
        // A revive is 6 bytes; the version moved with the state's shape.
        let (kind, body) = Message::Revive { from: 1, target: 0, seq: 9 }.encode();
        assert_eq!((kind, body.len()), (REVIVE, 6));
        assert_eq!(VERSION, 2);
    }

    fn hostile(id: u16) -> MirrorNpc {
        MirrorNpc {
            id,
            model: 0x0123_4567_89ab_cdef,
            position: [-1200.0 + f32::from(id), 3300.5, 31.25],
            heading: 2.5,
            weapon: 0x1b06_d571,
            health_pct: 64,
            flags: npc_flag::HOSTILE | npc_flag::SHOOTING | npc_flag::AIMING,
        }
    }

    #[test]
    fn the_people_around_the_host_travel_compactly_and_are_checked() {
        roundtrip(Message::WorldNpcs { seq: 0, npcs: vec![] });
        roundtrip(Message::WorldNpcs { seq: u16::MAX, npcs: vec![hostile(1), MirrorNpc { flags: npc_flag::DEAD, health_pct: 0, ..hostile(2) }] });
        let full = Message::WorldNpcs { seq: 7, npcs: (1..=MAX_MIRROR_NPCS as u16).map(hostile).collect() };
        roundtrip(full.clone());
        // 32 bytes a person: a full list is well inside one datagram.
        let (kind, body) = full.encode();
        assert_eq!((kind, body.len()), (WORLD_NPCS, 3 + 32 * MAX_MIRROR_NPCS));
        let key = seal::Key::from_secret("npcs");
        let packet = seal::seal(&key, seal::Header { kind, sender: 0, run: 1, number: 1 }, &body);
        assert!(packet.len() < 450, "{} bytes", packet.len());
        // More than the cap is never encoded; a count over it is no message.
        let (_, body) = Message::WorldNpcs { seq: 1, npcs: (1..=20).map(hostile).collect() }.encode();
        assert_eq!(body.len(), 3 + 32 * MAX_MIRROR_NPCS);
        let mut bad = body.clone();
        bad[2] = (MAX_MIRROR_NPCS + 1) as u8;
        assert_eq!(Message::decode(WORLD_NPCS, &bad), None);
        // One person: id(2) model(8) position(12) heading(4) weapon(4) health(1) flags(1).
        let (_, one) = Message::WorldNpcs { seq: 1, npcs: vec![hostile(5)] }.encode();
        let refused = |at: usize, bytes: &[u8]| {
            let mut b = one.clone();
            b[at..at + bytes.len()].copy_from_slice(bytes);
            Message::decode(WORLD_NPCS, &b).is_none()
        };
        assert!(refused(3, &0u16.to_le_bytes()), "id 0 is no person");
        assert!(refused(13, &f32::NAN.to_le_bytes()), "non-finite position");
        assert!(refused(17, &(MAX_COORD * 2.0).to_le_bytes()), "off the map");
        assert!(refused(25, &f32::INFINITY.to_le_bytes()), "non-finite heading");
        assert!(refused(33, &[101]), "health over 100");
        assert!(refused(34, &[0x10]), "an unknown flag");
        // The sender's unknown flags are dropped and its health capped.
        let (k, b) = Message::WorldNpcs { seq: 1, npcs: vec![MirrorNpc { flags: 0xf0 | npc_flag::DEAD, health_pct: 250, ..hostile(9) }] }.encode();
        match Message::decode(k, &b) {
            Some(Message::WorldNpcs { npcs, .. }) => assert_eq!((npcs[0].flags, npcs[0].health_pct), (npc_flag::DEAD, 100)),
            other => panic!("{other:?}"),
        }
        assert!(hostile(1).has(npc_flag::SHOOTING) && !hostile(1).has(npc_flag::DEAD));
        assert_eq!(npc_flag::KNOWN, 0x0f);
    }

    #[test]
    fn hits_and_rewards_are_small_and_checked() {
        roundtrip(Message::NpcHit { npc_id: 0x4001, damage: 35, weapon: 0x1b06_d571 });
        roundtrip(Message::NpcHit { npc_id: u16::MAX, damage: u16::MAX, weapon: 0 });
        let (kind, body) = Message::NpcHit { npc_id: 3, damage: 1, weapon: 2 }.encode();
        assert_eq!((kind, body.len()), (NPC_HIT, 8));
        let mut zero = body.clone();
        zero[0..2].copy_from_slice(&0u16.to_le_bytes());
        assert_eq!(Message::decode(kind, &zero), None, "no person 0");
        roundtrip(Message::PartyReward { seq: 1, amount: 1 });
        roundtrip(Message::PartyReward { seq: u32::MAX, amount: MAX_PARTY_REWARD });
        let (kind, body) = Message::PartyReward { seq: 4, amount: 250 }.encode();
        assert_eq!((kind, body.len()), (PARTY_REWARD, 8));
        // Nothing, or more than the cap, is no reward; the sender caps its own.
        for bad in [0u32, MAX_PARTY_REWARD + 1, u32::MAX] {
            let mut b = body.clone();
            b[4..8].copy_from_slice(&bad.to_le_bytes());
            assert_eq!(Message::decode(kind, &b), None, "{bad}");
        }
        let (k, b) = Message::PartyReward { seq: 9, amount: 2_000_000 }.encode();
        assert_eq!(Message::decode(k, &b), Some(Message::PartyReward { seq: 9, amount: MAX_PARTY_REWARD }));
        assert_eq!((WORLD_NPCS, NPC_HIT, PARTY_REWARD), (13, 14, 15));
    }

    #[test]
    fn names_are_cleaned() {
        assert_eq!(clean_name("  "), "Player");
        assert_eq!(clean_name("a\u{7}b"), "ab");
        let long = "ñ".repeat(40);
        assert!(clean_name(&long).len() <= MAX_NAME);
    }

    #[test]
    fn protagonists_complement_and_parse() {
        assert_eq!(Protagonist::Primary.complement(), Protagonist::Secondary);
        assert_eq!(Protagonist::Secondary.complement(), Protagonist::Primary);
        assert_eq!(Protagonist::Any.complement(), Protagonist::Any);
        assert_eq!(Protagonist::parse("Secondary"), Some(Protagonist::Secondary));
        assert_eq!(Protagonist::parse("PRIMARY"), Some(Protagonist::Primary));
        for (alias, want) in [("p1", Protagonist::Primary), ("A", Protagonist::Primary), ("1", Protagonist::Primary), ("p2", Protagonist::Secondary), ("b", Protagonist::Secondary), ("2", Protagonist::Secondary), ("0", Protagonist::Any)] {
            assert_eq!(Protagonist::parse(alias), Some(want), "{alias}");
        }
        assert_eq!(Protagonist::parse("auto"), Some(Protagonist::Any));
        assert_eq!(Protagonist::parse("third"), None);
        for b in 0..=2u8 {
            assert_eq!(Protagonist::from_u8(b).map(|p| p as u8), Some(b));
        }
        assert_eq!(Protagonist::from_u8(3), None);
    }

    #[test]
    fn roles_are_assigned_without_doubling_while_one_is_free() {
        use Protagonist::*;
        // Defaults: host Primary, client Secondary.
        assert_eq!(assign_role(Primary, Secondary, &[]), Secondary);
        // auto: the host's complement.
        assert_eq!(assign_role(Primary, Any, &[]), Secondary);
        assert_eq!(assign_role(Secondary, Any, &[]), Primary);
        // A collision with the host is resolved to the complement.
        assert_eq!(assign_role(Primary, Primary, &[]), Secondary);
        assert_eq!(assign_role(Secondary, Secondary, &[]), Primary);
        // A host that plays either: a client gets what it asks, auto gets Secondary.
        assert_eq!(assign_role(Any, Primary, &[]), Primary);
        assert_eq!(assign_role(Any, Any, &[]), Secondary);
        assert_eq!(assign_role(Any, Any, &[Secondary]), Primary);
        // A third player: both are played, the request stands.
        assert_eq!(assign_role(Primary, Secondary, &[Secondary]), Secondary);
        assert_eq!(assign_role(Primary, Any, &[Secondary]), Secondary);
        assert_eq!(assign_role(Primary, Primary, &[Secondary]), Primary);
    }

    #[test]
    fn clocks_are_compared_round_midnight() {
        let a = WorldState { hour: 23, minute: 59, second: 30, ..WorldState::default() };
        let b = WorldState { hour: 0, minute: 0, second: 30, ..WorldState::default() };
        assert_eq!(a.clock_apart(&b), 60);
        assert_eq!(b.clock_apart(&a), 60);
    }
}
