//! `coop-proto` v2 — Dual-channel wire protocol over BLAKE3-sealed UDP.
//!
//! - **Unreliable fast lane (30 Hz)**: [`UnreliableMsg::PlayerState`],
//!   [`UnreliableMsg::WorldTick`], [`UnreliableMsg::RelAck`], and reserved
//!   Phase 2 [`UnreliableMsg::VehicleUpdate`].
//! - **Reliable ACK lane** (`rel_seq`, `ack`, `ack_bits`, retransmitted every
//!   150 ms up to 20 times): [`ReliableMsg::Hello`], [`ReliableMsg::Welcome`],
//!   [`ReliableMsg::Refuse`], [`ReliableMsg::PlayerJoined`],
//!   [`ReliableMsg::PlayerLeft`], [`ReliableMsg::Appearance`],
//!   [`ReliableMsg::Waypoint`], [`ReliableMsg::Ping`], [`ReliableMsg::Pong`],
//!   [`ReliableMsg::Goodbye`], and reserved Phase 2 vehicle lifecycle messages.
//!
//! Every sealed datagram is guaranteed `<= MAX_DATAGRAM` (`1100` bytes).
//! Pure Rust, zero `unsafe`.

pub mod interp;
pub mod reliable;
pub mod seal;

use std::fmt;

pub use reliable::{ACK_FLUSH_MS, MAX_RETRIES, OutboundReliable, RELIABLE_HEADER_BYTES, RETRANSMIT_MS, ReliableChannel};
pub use seal::{HEADER as SEAL_HEADER, Key, OpenError, ReplayGuard, TAG as SEAL_TAG, new_run};

/// Wire protocol version (`v2.0`).
pub const VERSION: u8 = 20;
/// Maximum sealed UDP datagram size (bytes) to avoid IP fragmentation.
pub const MAX_DATAGRAM: usize = 1100;
/// Maximum concurrent players supported by a `coop-server` instance.
pub const MAX_PLAYERS: usize = 4;
/// Maximum UTF-8 bytes in a player display name.
pub const MAX_NAME_BYTES: usize = 32;
/// Maximum clothing/appearance items per chunk (64 * 8 = 512 B, well under MTU).
pub const MAX_OUTFIT_ITEMS: usize = 64;
/// Coordinate validity clamp (metres from origin).
pub const MAX_COORD: f32 = 20_000.0;
/// Default authoritative server tick rate (Hz).
pub const DEFAULT_TICK_HZ: u8 = 30;
/// Default UDP port.
pub const DEFAULT_PORT: u16 = 27060;

/// Player state flag bitmask carried on every [`PlayerState`].
pub mod pflag {
    pub const CROUCH: u16 = 1 << 0;
    pub const AIM: u16 = 1 << 1;
    pub const SPRINT: u16 = 1 << 2;
    pub const PAUSED: u16 = 1 << 3;
    pub const DEAD: u16 = 1 << 4;
    pub const IN_MISSION: u16 = 1 << 5;
    pub const IN_CUTSCENE: u16 = 1 << 6;
    pub const JUMPING: u16 = 1 << 7;
    pub const FALLING: u16 = 1 << 8;
    pub const SWIMMING: u16 = 1 << 9;
    /// Reserved for Phase 2 vehicles.
    pub const IN_VEHICLE: u16 = 1 << 10;
    pub const KNOWN: u16 = 0x07ff;
}

/// Protagonist role assigned deterministically by `coop-server`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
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

    pub fn parse(s: &str) -> Option<Protagonist> {
        match s.trim().to_ascii_lowercase().as_str() {
            "auto" | "any" | "0" | "" => Some(Protagonist::Any),
            "primary" | "p1" | "a" | "1" => Some(Protagonist::Primary),
            "secondary" | "p2" | "b" | "2" => Some(Protagonist::Secondary),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            Protagonist::Any => "auto",
            Protagonist::Primary => "primary",
            Protagonist::Secondary => "secondary",
        }
    }

    pub fn other(self) -> Protagonist {
        match self {
            Protagonist::Primary => Protagonist::Secondary,
            Protagonist::Secondary => Protagonist::Primary,
            Protagonist::Any => Protagonist::Primary,
        }
    }
}

/// Assigns a deterministic protagonist role given currently active peers' roles.
/// Reuses freed roles cleanly when a player disconnects and reconnects.
pub fn assign_role(requested: Protagonist, taken: &[Protagonist]) -> Protagonist {
    let has_primary = taken.contains(&Protagonist::Primary);
    let has_secondary = taken.contains(&Protagonist::Secondary);
    match requested {
        Protagonist::Primary if !has_primary => Protagonist::Primary,
        Protagonist::Secondary if !has_secondary => Protagonist::Secondary,
        Protagonist::Any => {
            if !has_primary {
                Protagonist::Primary
            } else if !has_secondary {
                Protagonist::Secondary
            } else {
                Protagonist::Primary
            }
        }
        other => {
            if !has_primary {
                Protagonist::Primary
            } else if !has_secondary {
                Protagonist::Secondary
            } else {
                other
            }
        }
    }
}

/// Why `coop-server` refused a `Hello`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum RefuseReason {
    BadVersion = 1,
    ServerFull = 2,
    BadName = 3,
    ShuttingDown = 4,
}

impl RefuseReason {
    pub fn from_u8(b: u8) -> Option<RefuseReason> {
        match b {
            1 => Some(RefuseReason::BadVersion),
            2 => Some(RefuseReason::ServerFull),
            3 => Some(RefuseReason::BadName),
            4 => Some(RefuseReason::ShuttingDown),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            RefuseReason::BadVersion => "protocol version mismatch",
            RefuseReason::ServerFull => "server full",
            RefuseReason::BadName => "invalid player name",
            RefuseReason::ShuttingDown => "server shutting down",
        }
    }
}

/// Why a peer left the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(u8)]
pub enum LeaveReason {
    Quit = 1,
    Timeout = 2,
    Kicked = 3,
    ServerShutdown = 4,
}

impl LeaveReason {
    pub fn from_u8(b: u8) -> Option<LeaveReason> {
        match b {
            1 => Some(LeaveReason::Quit),
            2 => Some(LeaveReason::Timeout),
            3 => Some(LeaveReason::Kicked),
            4 => Some(LeaveReason::ServerShutdown),
            _ => None,
        }
    }

    pub fn name(self) -> &'static str {
        match self {
            LeaveReason::Quit => "disconnected",
            LeaveReason::Timeout => "timed out",
            LeaveReason::Kicked => "kicked",
            LeaveReason::ServerShutdown => "server shutting down",
        }
    }
}

/// Unreliable 30 Hz player kinematic & stance snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct PlayerState {
    pub player_id: u8,
    pub seq: u32,
    pub time_ms: u32,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub flags: u16,
    pub weapon_hash: u32,
    pub health: u16,
    pub max_health: u16,
    pub move_speed: f32,
    pub model_key: u64,
    pub outfit_hash: u32,
    pub aim_at: [f32; 3],
}

impl PlayerState {
    pub fn has(&self, bit: u16) -> bool {
        self.flags & bit != 0
    }

    pub fn health_pct(&self) -> u8 {
        if self.max_health == 0 {
            return if self.health > 0 { 100 } else { 0 };
        }
        ((u32::from(self.health) * 100) / u32::from(self.max_health)).min(100) as u8
    }
}

/// Server-authoritative world clock & weather tick.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct WorldTick {
    pub server_tick: u32,
    pub clock_hour: u8,
    pub clock_min: u8,
    pub clock_sec: u8,
    pub weather_hash: u32,
    pub wind_speed: f32,
    pub wind_dir: f32,
    pub rain: f32,
    pub snow: f32,
}

/// Unreliable fast-lane messages (30 Hz / low-latency).
#[derive(Debug, Clone, PartialEq)]
pub enum UnreliableMsg {
    PlayerState(PlayerState),
    WorldTick(WorldTick),
    /// Standalone reliable-channel ACK flush when no outbound reliable message is pending.
    RelAck { ack: u32, ack_bits: u32 },
    /// Reserved for Phase 2 vehicle kinematic updates.
    VehicleUpdate {
        net_id: u32,
        owner_id: u8,
        seq: u32,
        pos: [f32; 3],
        vel: [f32; 3],
        rot: [f32; 3],
        flags: u16,
    },
}

/// Reliable ACK-tracked messages (guaranteed, deduplicated).
#[derive(Debug, Clone, PartialEq)]
pub enum ReliableMsg {
    Hello {
        client_ver: u8,
        name: String,
        requested_role: Protagonist,
    },
    Welcome {
        player_id: u8,
        assigned_role: Protagonist,
        max_players: u8,
        tick_hz: u8,
        server_time_ms: u64,
    },
    Refuse {
        reason: RefuseReason,
    },
    PlayerJoined {
        player_id: u8,
        role: Protagonist,
        name: String,
    },
    PlayerLeft {
        player_id: u8,
        reason: LeaveReason,
    },
    Appearance {
        player_id: u8,
        model_key: u64,
        outfit_hash: u32,
        chunk_idx: u8,
        chunk_count: u8,
        items: Vec<(u32, u32)>,
    },
    Waypoint {
        player_id: u8,
        active: bool,
        x: f32,
        y: f32,
        z: f32,
    },
    Ping {
        sent_ms: u64,
    },
    Pong {
        sent_ms: u64,
        server_ms: u64,
    },
    Goodbye {
        player_id: u8,
    },
    /// Reserved for Phase 2 authoritative vehicle spawning.
    VehicleSpawn {
        net_id: u32,
        owner_id: u8,
        model_key: u64,
        kind: u8,
        pos: [f32; 3],
        heading: f32,
    },
    /// Reserved for Phase 2 atomic vehicle ownership transfer.
    VehicleOwnerTransfer {
        net_id: u32,
        new_owner_id: u8,
        seat: i8,
    },
    /// Reserved for Phase 2 vehicle despawn.
    VehicleDespawn {
        net_id: u32,
    },
}

/// Wire packet decoded after BLAKE3 opening.
#[derive(Debug, Clone, PartialEq)]
pub enum Packet {
    Unreliable(UnreliableMsg),
    Reliable { rel_seq: u32, ack: u32, ack_bits: u32, msg: ReliableMsg },
}

/// Wire kind bytes (1..=15 unreliable, 16..=63 reliable).
pub mod kind {
    pub const PLAYER_STATE: u8 = 1;
    pub const WORLD_TICK: u8 = 2;
    pub const REL_ACK: u8 = 3;
    pub const VEHICLE_UPDATE: u8 = 4;

    pub const HELLO: u8 = 16;
    pub const WELCOME: u8 = 17;
    pub const REFUSE: u8 = 18;
    pub const PLAYER_JOINED: u8 = 19;
    pub const PLAYER_LEFT: u8 = 20;
    pub const APPEARANCE: u8 = 21;
    pub const WAYPOINT: u8 = 22;
    pub const PING: u8 = 23;
    pub const PONG: u8 = 24;
    pub const GOODBYE: u8 = 25;

    pub const VEHICLE_SPAWN: u8 = 32;
    pub const VEHICLE_OWNER_TRANSFER: u8 = 33;
    pub const VEHICLE_DESPAWN: u8 = 34;

    pub fn is_reliable(k: u8) -> bool {
        k >= 16
    }
}

impl UnreliableMsg {
    pub fn kind(&self) -> u8 {
        match self {
            UnreliableMsg::PlayerState(_) => kind::PLAYER_STATE,
            UnreliableMsg::WorldTick(_) => kind::WORLD_TICK,
            UnreliableMsg::RelAck { .. } => kind::REL_ACK,
            UnreliableMsg::VehicleUpdate { .. } => kind::VEHICLE_UPDATE,
        }
    }
}

impl ReliableMsg {
    pub fn kind(&self) -> u8 {
        match self {
            ReliableMsg::Hello { .. } => kind::HELLO,
            ReliableMsg::Welcome { .. } => kind::WELCOME,
            ReliableMsg::Refuse { .. } => kind::REFUSE,
            ReliableMsg::PlayerJoined { .. } => kind::PLAYER_JOINED,
            ReliableMsg::PlayerLeft { .. } => kind::PLAYER_LEFT,
            ReliableMsg::Appearance { .. } => kind::APPEARANCE,
            ReliableMsg::Waypoint { .. } => kind::WAYPOINT,
            ReliableMsg::Ping { .. } => kind::PING,
            ReliableMsg::Pong { .. } => kind::PONG,
            ReliableMsg::Goodbye { .. } => kind::GOODBYE,
            ReliableMsg::VehicleSpawn { .. } => kind::VEHICLE_SPAWN,
            ReliableMsg::VehicleOwnerTransfer { .. } => kind::VEHICLE_OWNER_TRANSFER,
            ReliableMsg::VehicleDespawn { .. } => kind::VEHICLE_DESPAWN,
        }
    }
}

/// Wire decode error.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DecodeError {
    UnknownKind(u8),
    Truncated,
    Trailing,
    InvalidValue,
}

impl fmt::Display for DecodeError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            DecodeError::UnknownKind(k) => write!(f, "unknown packet kind {k}"),
            DecodeError::Truncated => f.write_str("truncated packet"),
            DecodeError::Trailing => f.write_str("trailing bytes"),
            DecodeError::InvalidValue => f.write_str("invalid field value"),
        }
    }
}

impl std::error::Error for DecodeError {}

// ---- binary writer / reader ----

struct Writer(Vec<u8>);

impl Writer {
    fn new(cap: usize) -> Writer {
        Writer(Vec::with_capacity(cap))
    }
    fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    fn i8(&mut self, v: i8) {
        self.0.push(v as u8);
    }
    fn u16(&mut self, v: u16) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn f32(&mut self, v: f32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    fn vec3(&mut self, v: [f32; 3]) {
        self.f32(v[0]);
        self.f32(v[1]);
        self.f32(v[2]);
    }
    fn str_u8(&mut self, s: &str) {
        let mut cut = s.len().min(MAX_NAME_BYTES);
        while cut > 0 && !s.is_char_boundary(cut) {
            cut -= 1;
        }
        let bytes = &s.as_bytes()[..cut];
        self.u8(bytes.len() as u8);
        self.0.extend_from_slice(bytes);
    }
    fn finish(self) -> Vec<u8> {
        self.0
    }
}

struct Reader<'a> {
    buf: &'a [u8],
    pos: usize,
}

impl<'a> Reader<'a> {
    fn new(buf: &'a [u8]) -> Reader<'a> {
        Reader { buf, pos: 0 }
    }
    fn take(&mut self, n: usize) -> Result<&'a [u8], DecodeError> {
        let end = self.pos.checked_add(n).ok_or(DecodeError::Truncated)?;
        if end > self.buf.len() {
            return Err(DecodeError::Truncated);
        }
        let s = &self.buf[self.pos..end];
        self.pos = end;
        Ok(s)
    }
    fn u8(&mut self) -> Result<u8, DecodeError> {
        Ok(self.take(1)?[0])
    }
    fn i8(&mut self) -> Result<i8, DecodeError> {
        Ok(self.u8()? as i8)
    }
    fn u16(&mut self) -> Result<u16, DecodeError> {
        Ok(u16::from_le_bytes(self.take(2)?.try_into().expect("2")))
    }
    fn u32(&mut self) -> Result<u32, DecodeError> {
        Ok(u32::from_le_bytes(self.take(4)?.try_into().expect("4")))
    }
    fn u64(&mut self) -> Result<u64, DecodeError> {
        Ok(u64::from_le_bytes(self.take(8)?.try_into().expect("8")))
    }
    fn f32(&mut self) -> Result<f32, DecodeError> {
        let v = f32::from_le_bytes(self.take(4)?.try_into().expect("4"));
        if !v.is_finite() {
            return Err(DecodeError::InvalidValue);
        }
        Ok(v)
    }
    fn coord3(&mut self) -> Result<[f32; 3], DecodeError> {
        let v = [self.f32()?, self.f32()?, self.f32()?];
        if v.iter().any(|c| c.abs() > MAX_COORD) {
            return Err(DecodeError::InvalidValue);
        }
        Ok(v)
    }
    fn vec3(&mut self) -> Result<[f32; 3], DecodeError> {
        Ok([self.f32()?, self.f32()?, self.f32()?])
    }
    fn str_u8(&mut self) -> Result<String, DecodeError> {
        let len = usize::from(self.u8()?);
        if len > MAX_NAME_BYTES {
            return Err(DecodeError::InvalidValue);
        }
        let s = std::str::from_utf8(self.take(len)?).map_err(|_| DecodeError::InvalidValue)?;
        Ok(s.to_owned())
    }
    fn end(&self) -> Result<(), DecodeError> {
        if self.pos == self.buf.len() { Ok(()) } else { Err(DecodeError::Trailing) }
    }
}

/// Encodes an unreliable message body.
pub fn encode_unreliable(msg: &UnreliableMsg) -> Vec<u8> {
    let mut w = Writer::new(80);
    match msg {
        UnreliableMsg::PlayerState(s) => {
            w.u8(s.player_id);
            w.u32(s.seq);
            w.u32(s.time_ms);
            w.vec3(s.pos);
            w.vec3(s.vel);
            w.f32(s.heading);
            let flags = s.flags & pflag::KNOWN;
            w.u16(flags);
            w.u32(s.weapon_hash);
            w.u16(s.health);
            w.u16(s.max_health);
            w.f32(s.move_speed);
            w.u64(s.model_key);
            w.u32(s.outfit_hash);
            if flags & pflag::AIM != 0 {
                w.vec3(s.aim_at);
            }
        }
        UnreliableMsg::WorldTick(t) => {
            w.u32(t.server_tick);
            w.u8(t.clock_hour % 24);
            w.u8(t.clock_min % 60);
            w.u8(t.clock_sec % 60);
            w.u32(t.weather_hash);
            w.f32(t.wind_speed);
            w.f32(t.wind_dir);
            w.f32(t.rain);
            w.f32(t.snow);
        }
        UnreliableMsg::RelAck { ack, ack_bits } => {
            w.u32(*ack);
            w.u32(*ack_bits);
        }
        UnreliableMsg::VehicleUpdate { net_id, owner_id, seq, pos, vel, rot, flags } => {
            w.u32(*net_id);
            w.u8(*owner_id);
            w.u32(*seq);
            w.vec3(*pos);
            w.vec3(*vel);
            w.vec3(*rot);
            w.u16(*flags);
        }
    }
    w.finish()
}

/// Encodes a reliable message payload (without the 12-byte reliable header).
pub fn encode_reliable_payload(msg: &ReliableMsg) -> Vec<u8> {
    let mut w = Writer::new(64);
    match msg {
        ReliableMsg::Hello { client_ver, name, requested_role } => {
            w.u8(*client_ver);
            w.u8(*requested_role as u8);
            w.str_u8(name);
        }
        ReliableMsg::Welcome { player_id, assigned_role, max_players, tick_hz, server_time_ms } => {
            w.u8(*player_id);
            w.u8(*assigned_role as u8);
            w.u8(*max_players);
            w.u8(*tick_hz);
            w.u64(*server_time_ms);
        }
        ReliableMsg::Refuse { reason } => {
            w.u8(*reason as u8);
        }
        ReliableMsg::PlayerJoined { player_id, role, name } => {
            w.u8(*player_id);
            w.u8(*role as u8);
            w.str_u8(name);
        }
        ReliableMsg::PlayerLeft { player_id, reason } => {
            w.u8(*player_id);
            w.u8(*reason as u8);
        }
        ReliableMsg::Appearance { player_id, model_key, outfit_hash, chunk_idx, chunk_count, items } => {
            w.u8(*player_id);
            w.u64(*model_key);
            w.u32(*outfit_hash);
            w.u8(*chunk_idx);
            w.u8(*chunk_count);
            let count = items.len().min(MAX_OUTFIT_ITEMS);
            w.u8(count as u8);
            for &(item, pal) in items.iter().take(count) {
                w.u32(item);
                w.u32(pal);
            }
        }
        ReliableMsg::Waypoint { player_id, active, x, y, z } => {
            w.u8(*player_id);
            w.u8(u8::from(*active));
            if *active {
                w.f32(*x);
                w.f32(*y);
                w.f32(*z);
            }
        }
        ReliableMsg::Ping { sent_ms } => {
            w.u64(*sent_ms);
        }
        ReliableMsg::Pong { sent_ms, server_ms } => {
            w.u64(*sent_ms);
            w.u64(*server_ms);
        }
        ReliableMsg::Goodbye { player_id } => {
            w.u8(*player_id);
        }
        ReliableMsg::VehicleSpawn { net_id, owner_id, model_key, kind, pos, heading } => {
            w.u32(*net_id);
            w.u8(*owner_id);
            w.u64(*model_key);
            w.u8(*kind);
            w.vec3(*pos);
            w.f32(*heading);
        }
        ReliableMsg::VehicleOwnerTransfer { net_id, new_owner_id, seat } => {
            w.u32(*net_id);
            w.u8(*new_owner_id);
            w.i8(*seat);
        }
        ReliableMsg::VehicleDespawn { net_id } => {
            w.u32(*net_id);
        }
    }
    w.finish()
}

/// Decodes a reliable message payload (after stripping the 12-byte reliable header).
pub fn decode_reliable_payload(k: u8, payload: &[u8]) -> Result<ReliableMsg, DecodeError> {
    let mut r = Reader::new(payload);
    let msg = match k {
        kind::HELLO => {
            let client_ver = r.u8()?;
            let requested_role = Protagonist::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let name = r.str_u8()?;
            ReliableMsg::Hello { client_ver, name, requested_role }
        }
        kind::WELCOME => {
            let player_id = r.u8()?;
            let assigned_role = Protagonist::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let max_players = r.u8()?;
            let tick_hz = r.u8()?;
            let server_time_ms = r.u64()?;
            if player_id == 0 || max_players == 0 || tick_hz == 0 {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::Welcome { player_id, assigned_role, max_players, tick_hz, server_time_ms }
        }
        kind::REFUSE => {
            let reason = RefuseReason::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            ReliableMsg::Refuse { reason }
        }
        kind::PLAYER_JOINED => {
            let player_id = r.u8()?;
            let role = Protagonist::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            let name = r.str_u8()?;
            if player_id == 0 {
                return Err(DecodeError::InvalidValue);
            }
            ReliableMsg::PlayerJoined { player_id, role, name }
        }
        kind::PLAYER_LEFT => {
            let player_id = r.u8()?;
            let reason = LeaveReason::from_u8(r.u8()?).ok_or(DecodeError::InvalidValue)?;
            ReliableMsg::PlayerLeft { player_id, reason }
        }
        kind::APPEARANCE => {
            let player_id = r.u8()?;
            let model_key = r.u64()?;
            let outfit_hash = r.u32()?;
            let chunk_idx = r.u8()?;
            let chunk_count = r.u8()?;
            let count = usize::from(r.u8()?);
            if count > MAX_OUTFIT_ITEMS || chunk_count == 0 || chunk_idx >= chunk_count {
                return Err(DecodeError::InvalidValue);
            }
            let mut items = Vec::with_capacity(count);
            for _ in 0..count {
                items.push((r.u32()?, r.u32()?));
            }
            ReliableMsg::Appearance { player_id, model_key, outfit_hash, chunk_idx, chunk_count, items }
        }
        kind::WAYPOINT => {
            let player_id = r.u8()?;
            let active_byte = r.u8()?;
            if active_byte > 1 {
                return Err(DecodeError::InvalidValue);
            }
            let active = active_byte == 1;
            let [x, y, z] = if active { r.coord3()? } else { [0.0; 3] };
            ReliableMsg::Waypoint { player_id, active, x, y, z }
        }
        kind::PING => ReliableMsg::Ping { sent_ms: r.u64()? },
        kind::PONG => ReliableMsg::Pong { sent_ms: r.u64()?, server_ms: r.u64()? },
        kind::GOODBYE => ReliableMsg::Goodbye { player_id: r.u8()? },
        kind::VEHICLE_SPAWN => {
            let net_id = r.u32()?;
            let owner_id = r.u8()?;
            let model_key = r.u64()?;
            let kind = r.u8()?;
            let pos = r.coord3()?;
            let heading = r.f32()?;
            ReliableMsg::VehicleSpawn { net_id, owner_id, model_key, kind, pos, heading }
        }
        kind::VEHICLE_OWNER_TRANSFER => {
            let net_id = r.u32()?;
            let new_owner_id = r.u8()?;
            let seat = r.i8()?;
            ReliableMsg::VehicleOwnerTransfer { net_id, new_owner_id, seat }
        }
        kind::VEHICLE_DESPAWN => ReliableMsg::VehicleDespawn { net_id: r.u32()? },
        other => return Err(DecodeError::UnknownKind(other)),
    };
    r.end()?;
    Ok(msg)
}

/// Decodes a packet body (unreliable or reliable) after BLAKE3 opening.
pub fn decode_packet(k: u8, body: &[u8]) -> Result<Packet, DecodeError> {
    if kind::is_reliable(k) {
        if body.len() < RELIABLE_HEADER_BYTES {
            return Err(DecodeError::Truncated);
        }
        let rel_seq = u32::from_le_bytes(body[0..4].try_into().expect("4"));
        let ack = u32::from_le_bytes(body[4..8].try_into().expect("4"));
        let ack_bits = u32::from_le_bytes(body[8..12].try_into().expect("4"));
        if rel_seq == 0 {
            return Err(DecodeError::InvalidValue);
        }
        let msg = decode_reliable_payload(k, &body[RELIABLE_HEADER_BYTES..])?;
        return Ok(Packet::Reliable { rel_seq, ack, ack_bits, msg });
    }
    let mut r = Reader::new(body);
    let msg = match k {
        kind::PLAYER_STATE => {
            let player_id = r.u8()?;
            let seq = r.u32()?;
            let time_ms = r.u32()?;
            let pos = r.coord3()?;
            let vel = r.vec3()?;
            let heading = r.f32()?;
            let flags = r.u16()?;
            if flags & !pflag::KNOWN != 0 {
                return Err(DecodeError::InvalidValue);
            }
            let weapon_hash = r.u32()?;
            let health = r.u16()?;
            let max_health = r.u16()?;
            let move_speed = r.f32()?;
            let model_key = r.u64()?;
            let outfit_hash = r.u32()?;
            let aim_at = if flags & pflag::AIM != 0 { r.coord3()? } else { [0.0; 3] };
            UnreliableMsg::PlayerState(PlayerState {
                player_id,
                seq,
                time_ms,
                pos,
                vel,
                heading,
                flags,
                weapon_hash,
                health,
                max_health,
                move_speed,
                model_key,
                outfit_hash,
                aim_at,
            })
        }
        kind::WORLD_TICK => {
            let server_tick = r.u32()?;
            let clock_hour = r.u8()?;
            let clock_min = r.u8()?;
            let clock_sec = r.u8()?;
            if clock_hour >= 24 || clock_min >= 60 || clock_sec >= 60 {
                return Err(DecodeError::InvalidValue);
            }
            let weather_hash = r.u32()?;
            let wind_speed = r.f32()?;
            let wind_dir = r.f32()?;
            let rain = r.f32()?;
            let snow = r.f32()?;
            UnreliableMsg::WorldTick(WorldTick {
                server_tick,
                clock_hour,
                clock_min,
                clock_sec,
                weather_hash,
                wind_speed,
                wind_dir,
                rain,
                snow,
            })
        }
        kind::REL_ACK => UnreliableMsg::RelAck { ack: r.u32()?, ack_bits: r.u32()? },
        kind::VEHICLE_UPDATE => {
            let net_id = r.u32()?;
            let owner_id = r.u8()?;
            let seq = r.u32()?;
            let pos = r.coord3()?;
            let vel = r.vec3()?;
            let rot = r.vec3()?;
            let flags = r.u16()?;
            UnreliableMsg::VehicleUpdate { net_id, owner_id, seq, pos, vel, rot, flags }
        }
        other => return Err(DecodeError::UnknownKind(other)),
    };
    r.end()?;
    Ok(Packet::Unreliable(msg))
}

/// Seals an unreliable message into an authenticated UDP datagram.
pub fn seal_unreliable(key: &Key, sender: u8, run: u32, number: u32, msg: &UnreliableMsg) -> Vec<u8> {
    let body = encode_unreliable(msg);
    seal::seal(key, seal::Header { kind: msg.kind(), sender, run, number }, &body)
}

/// Seals a reliable outbound frame into an authenticated UDP datagram.
pub fn seal_reliable(key: &Key, sender: u8, run: u32, number: u32, frame: &OutboundReliable) -> Vec<u8> {
    let mut body = Vec::with_capacity(RELIABLE_HEADER_BYTES + frame.payload.len());
    body.extend_from_slice(&frame.rel_seq.to_le_bytes());
    body.extend_from_slice(&frame.ack.to_le_bytes());
    body.extend_from_slice(&frame.ack_bits.to_le_bytes());
    body.extend_from_slice(&frame.payload);
    seal::seal(key, seal::Header { kind: frame.kind, sender, run, number }, &body)
}

/// Opens and decodes a sealed UDP datagram.
pub fn open_packet(key: &Key, datagram: &[u8]) -> Result<(seal::Header, Packet), PacketError> {
    let (hdr, body) = seal::open(key, datagram).map_err(PacketError::Open)?;
    let pkt = decode_packet(hdr.kind, &body).map_err(PacketError::Decode)?;
    Ok((hdr, pkt))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PacketError {
    Open(OpenError),
    Decode(DecodeError),
}

impl fmt::Display for PacketError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PacketError::Open(e) => write!(f, "open error: {e:?}"),
            PacketError::Decode(e) => write!(f, "decode error: {e}"),
        }
    }
}

impl std::error::Error for PacketError {}

/// Splits an appearance item list into MTU-safe reliable `Appearance` chunks.
pub fn appearance_chunks(player_id: u8, model_key: u64, outfit_hash: u32, items: &[(u32, u32)]) -> Vec<ReliableMsg> {
    if items.is_empty() {
        return vec![ReliableMsg::Appearance {
            player_id,
            model_key,
            outfit_hash,
            chunk_idx: 0,
            chunk_count: 1,
            items: Vec::new(),
        }];
    }
    let chunks: Vec<&[(u32, u32)]> = items.chunks(MAX_OUTFIT_ITEMS).collect();
    let total = chunks.len().min(u8::MAX as usize) as u8;
    chunks
        .into_iter()
        .take(total as usize)
        .enumerate()
        .map(|(idx, slice)| ReliableMsg::Appearance {
            player_id,
            model_key,
            outfit_hash,
            chunk_idx: idx as u8,
            chunk_count: total,
            items: slice.to_vec(),
        })
        .collect()
}

/// Jenkins one-at-a-time lowercase hash (matches the title's weather/name hashes).
pub fn joaat(name: &str) -> u32 {
    let mut h = 0u32;
    for b in name.bytes() {
        h = h.wrapping_add(u32::from(b.to_ascii_lowercase()));
        h = h.wrapping_add(h << 10);
        h ^= h >> 6;
    }
    h = h.wrapping_add(h << 3);
    h ^= h >> 11;
    h.wrapping_add(h << 15)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_unreliable_and_reliable_message_roundtrips_under_mtu() {
        let key = Key::from_secret("v2-test-secret");
        let unreliable = [
            UnreliableMsg::PlayerState(PlayerState {
                player_id: 2,
                seq: 42,
                time_ms: 12_345,
                pos: [100.5, -200.25, 30.0],
                vel: [1.5, -0.5, 0.0],
                heading: 2.35,
                flags: pflag::CROUCH | pflag::AIM | pflag::SPRINT,
                weapon_hash: 0x1b06_d571,
                health: 180,
                max_health: 200,
                move_speed: 3.2,
                model_key: 0x6b13_b6b4_3f95_9856,
                outfit_hash: 0x81cb_12c0,
                aim_at: [110.0, -195.0, 31.5],
            }),
            UnreliableMsg::WorldTick(WorldTick {
                server_tick: 999,
                clock_hour: 14,
                clock_min: 35,
                clock_sec: 12,
                weather_hash: joaat("CLEAR"),
                wind_speed: 4.5,
                wind_dir: 1.2,
                rain: 0.0,
                snow: 0.0,
            }),
            UnreliableMsg::RelAck { ack: 12, ack_bits: 0x00ff_00ff },
            UnreliableMsg::VehicleUpdate {
                net_id: 7,
                owner_id: 1,
                seq: 88,
                pos: [1.0, 2.0, 3.0],
                vel: [10.0, 0.0, 0.0],
                rot: [0.0, 0.0, 1.5],
                flags: 3,
            },
        ];
        for (i, msg) in unreliable.iter().enumerate() {
            let pkt = seal_unreliable(&key, 1, 77, i as u32 + 1, msg);
            assert!(pkt.len() <= MAX_DATAGRAM, "unreliable packet {} bytes > {MAX_DATAGRAM}", pkt.len());
            let (_, decoded) = open_packet(&key, &pkt).unwrap();
            assert_eq!(decoded, Packet::Unreliable(msg.clone()));
        }

        let reliable = [
            ReliableMsg::Hello { client_ver: VERSION, name: "Player1".into(), requested_role: Protagonist::Primary },
            ReliableMsg::Welcome { player_id: 1, assigned_role: Protagonist::Primary, max_players: 4, tick_hz: 30, server_time_ms: 50_000 },
            ReliableMsg::Refuse { reason: RefuseReason::ServerFull },
            ReliableMsg::PlayerJoined { player_id: 2, role: Protagonist::Secondary, name: "Player2".into() },
            ReliableMsg::PlayerLeft { player_id: 2, reason: LeaveReason::Timeout },
            ReliableMsg::Appearance {
                player_id: 1,
                model_key: 0xfbf1_dae4_1545_b75d,
                outfit_hash: 0xdead_beef,
                chunk_idx: 0,
                chunk_count: 1,
                items: (0..MAX_OUTFIT_ITEMS as u32).map(|k| (k + 1, k * 2)).collect(),
            },
            ReliableMsg::Waypoint { player_id: 1, active: true, x: 500.0, y: -600.0, z: 25.0 },
            ReliableMsg::Waypoint { player_id: 1, active: false, x: 0.0, y: 0.0, z: 0.0 },
            ReliableMsg::Ping { sent_ms: 123_456 },
            ReliableMsg::Pong { sent_ms: 123_456, server_ms: 123_500 },
            ReliableMsg::Goodbye { player_id: 1 },
            ReliableMsg::VehicleSpawn { net_id: 1, owner_id: 1, model_key: 0x1234, kind: 0, pos: [1.0, 2.0, 3.0], heading: 0.5 },
            ReliableMsg::VehicleOwnerTransfer { net_id: 1, new_owner_id: 2, seat: -1 },
            ReliableMsg::VehicleDespawn { net_id: 1 },
        ];
        for (i, msg) in reliable.iter().enumerate() {
            let frame = OutboundReliable {
                kind: msg.kind(),
                rel_seq: i as u32 + 1,
                ack: i as u32,
                ack_bits: 0x5555,
                payload: encode_reliable_payload(msg),
            };
            let pkt = seal_reliable(&key, 1, 77, i as u32 + 100, &frame);
            assert!(pkt.len() <= MAX_DATAGRAM, "reliable packet {} bytes > {MAX_DATAGRAM}", pkt.len());
            let (_, decoded) = open_packet(&key, &pkt).unwrap();
            assert_eq!(
                decoded,
                Packet::Reliable { rel_seq: frame.rel_seq, ack: frame.ack, ack_bits: frame.ack_bits, msg: msg.clone() }
            );
        }
    }

    #[test]
    fn role_assignment_is_deterministic_and_reuses_freed_slots() {
        assert_eq!(assign_role(Protagonist::Any, &[]), Protagonist::Primary);
        assert_eq!(assign_role(Protagonist::Any, &[Protagonist::Primary]), Protagonist::Secondary);
        // Primary left, Secondary stayed -> newcomer gets Primary.
        assert_eq!(assign_role(Protagonist::Any, &[Protagonist::Secondary]), Protagonist::Primary);
        // Explicit preference honored when free.
        assert_eq!(assign_role(Protagonist::Secondary, &[]), Protagonist::Secondary);
        assert_eq!(assign_role(Protagonist::Secondary, &[Protagonist::Secondary]), Protagonist::Primary);
    }

    #[test]
    fn invalid_flags_nan_and_out_of_range_coords_are_rejected() {
        let key = Key::from_secret("pw");
        let bad = UnreliableMsg::PlayerState(PlayerState { pos: [MAX_COORD + 10.0, 0.0, 0.0], ..PlayerState::default() });
        let pkt = seal_unreliable(&key, 1, 1, 1, &bad);
        assert_eq!(open_packet(&key, &pkt), Err(PacketError::Decode(DecodeError::InvalidValue)));
    }
}
