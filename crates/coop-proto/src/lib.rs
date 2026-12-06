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
pub const VERSION: u8 = 1;
/// The most remote players one game shows (and one session takes besides the host).
pub const MAX_REMOTES: usize = 8;
/// The longest player name in bytes of UTF-8.
pub const MAX_NAME: usize = 24;
/// The most layered outfit items synced for one player (a full `Appearance`
/// is 15 + 8·64 = 527 bytes of body, well inside one datagram).
pub const MAX_OUTFIT_ITEMS: usize = 64;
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
    /// A synthetic state (bot or `--fake-pos`), not read from a game.
    pub const SYNTHETIC: u16 = 1 << 15;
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
}

impl PlayerState {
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
        self.u32(s.time_ms);
        self.u8(s.role as u8);
        self.u16(s.flags);
        self.u8(s.gait as u8);
        self.vector(s.position);
        self.vector(s.velocity);
        self.f32(s.heading);
        self.u16(s.health);
        self.u64(s.model);
        self.u32(s.outfit);
        if s.has(flag::IN_VEHICLE) {
            self.u64(s.vehicle.model);
            self.vector(s.vehicle.position);
            self.vector(s.vehicle.rotation);
            self.vector(s.vehicle.velocity);
            self.u8(s.vehicle.seat as u8);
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
            vehicle: VehicleState::default(),
        };
        if s.has(flag::IN_VEHICLE) {
            s.vehicle = VehicleState {
                model: self.u64()?,
                position: self.vector()?,
                rotation: self.vector()?,
                velocity: self.vector()?,
                seat: self.u8()? as i8,
            };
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
        }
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
        let (kind, body) = Message::Leave.encode();
        assert!(body.is_empty());
        assert_eq!(Message::decode(kind, &body), Some(Message::Leave));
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
