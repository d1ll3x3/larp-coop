//! `coop-ipc` v20 — Shared-memory IPC between `larp_coop.dll` and `coop-client`.
//!
//! Layout (`IpcFile`, cache-line aligned, zero heap allocations):
//! 1. [`Header`] (64 B): atomic heartbeats, PIDs, `feature_flags`, RTT,
//!    `server_connected`, `local_player_id`, `assigned_role`, `ped_pool_pct`,
//!    `veh_pool_pct`, `veh_guard_armed`, `attach_state`.
//! 2. `Region<LocalSnapshot>`: seqlock-protected continuous local player state
//!    written by the DLL and read by `coop-client`.
//! 3. `Region<ClientState>`: seqlock-protected authoritative world + up to 4
//!    interpolated remote player slots written by `coop-client` and read by DLL.
//! 4. Two lock-free SPSC ring-buffer event queues (`game_to_client` and
//!    `client_to_game`, 64 × 80 B slots each) with `Acquire`/`Release` atomic
//!    `head`/`tail` indices for discrete reliable events (`PlayerJoined`,
//!    `PlayerLeft`, `OutfitSync`, `Waypoint`, `ClockWeather`, `FeatureFlags`,
//!    plus reserved Phase 2 vehicle ownership events).

use std::io;
use std::mem::{align_of, offset_of, size_of};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, AtomicU16, AtomicU32, AtomicU64, Ordering, fence};

/// Shared-memory magic bytes (`v2.0`).
pub const MAGIC: [u8; 8] = *b"LARPC20\0";
/// Shared-memory layout version.
pub const VERSION: u32 = 20;
/// Maximum remote players stored in `ClientState`.
pub const MAX_REMOTES: usize = 4;
/// Maximum MetaPed clothing items carried in `OutfitSnapshot`.
pub const MAX_OUTFIT_ITEMS: usize = 64;
/// Capacity of each SPSC event ring buffer (must be a power of 2).
pub const QUEUE_CAP: usize = 64;
const QUEUE_MASK: u32 = (QUEUE_CAP as u32) - 1;
/// Sentinel value when a pool's occupancy could not be read.
pub const POOL_PCT_UNKNOWN: u8 = 255;

pub const ENV_PATH: &str = "LARP_COOP_IPC";
pub const FILE_NAME: &str = "larp-coop-v2.ipc";

/// Feature-flag bitmask controlling every DLL subsystem independently.
///
/// Phase 1 default turns on ONLY players, outfits, blips, waypoints, clock/weather,
/// role alignment, and companion dedup. Vehicles, combat, traffic, and climb
/// stay OFF until their respective phases pass real-world stability gates.
pub mod feature {
    pub const PLAYERS: u32 = 1 << 0;
    pub const OUTFITS: u32 = 1 << 1;
    pub const BLIPS: u32 = 1 << 2;
    pub const WAYPOINTS: u32 = 1 << 3;
    pub const CLOCK_WEATHER: u32 = 1 << 4;
    pub const ROLE_SWITCH: u32 = 1 << 5;
    pub const DEDUP_SECONDARY: u32 = 1 << 6;
    /// Phase 2 (OFF in Phase 1).
    pub const VEHICLES: u32 = 1 << 7;
    /// Phase 3 (OFF in Phase 1).
    pub const COMBAT: u32 = 1 << 8;
    /// Phase 4 (OFF in Phase 1).
    pub const WORLD_TRAFFIC: u32 = 1 << 9;
    /// Phase 3 optional (OFF in Phase 1).
    pub const CLIMB_ASSIST: u32 = 1 << 10;

    pub const PHASE1_DEFAULT: u32 =
        PLAYERS | OUTFITS | BLIPS | WAYPOINTS | CLOCK_WEATHER | ROLE_SWITCH | DEDUP_SECONDARY;
}

/// DLL attachment lifecycle state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum AttachState {
    #[default]
    None = 0,
    Searching = 1,
    WaitingScripts = 2,
    Attached = 3,
    UnsupportedBuild = 4,
    Conflict = 5,
    Error = 6,
    Stopped = 7,
}

impl AttachState {
    pub fn from_u8(v: u8) -> AttachState {
        match v {
            1 => AttachState::Searching,
            2 => AttachState::WaitingScripts,
            3 => AttachState::Attached,
            4 => AttachState::UnsupportedBuild,
            5 => AttachState::Conflict,
            6 => AttachState::Error,
            7 => AttachState::Stopped,
            _ => AttachState::None,
        }
    }
}

/// Discrete event kinds passing through the SPSC ring buffers.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(u8)]
pub enum EventKind {
    #[default]
    None = 0,
    PlayerJoined = 1,
    PlayerLeft = 2,
    OutfitSync = 3,
    Waypoint = 4,
    ClockWeather = 5,
    FeatureFlags = 6,
    /// Reserved for Phase 2 vehicles.
    VehicleSpawn = 16,
    VehicleOwnerTransfer = 17,
    VehicleDespawn = 18,
}

impl EventKind {
    pub fn from_u8(v: u8) -> EventKind {
        match v {
            1 => EventKind::PlayerJoined,
            2 => EventKind::PlayerLeft,
            3 => EventKind::OutfitSync,
            4 => EventKind::Waypoint,
            5 => EventKind::ClockWeather,
            6 => EventKind::FeatureFlags,
            16 => EventKind::VehicleSpawn,
            17 => EventKind::VehicleOwnerTransfer,
            18 => EventKind::VehicleDespawn,
            _ => EventKind::None,
        }
    }
}

/// Fixed-size 80-byte event slot for the lock-free SPSC ring buffers.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct IpcEvent {
    pub kind: u8,
    pub player_id: u8,
    pub role: u8,
    pub flags: u8,
    pub u32_a: u32,
    pub u32_b: u32,
    pub _pad0: u32,
    pub u64_a: u64,
    pub f32_a: [f32; 3],
    pub f32_b: [f32; 3],
    pub name: [u8; 32],
}

impl Default for IpcEvent {
    fn default() -> IpcEvent {
        IpcEvent {
            kind: 0,
            player_id: 0,
            role: 0,
            flags: 0,
            u32_a: 0,
            u32_b: 0,
            _pad0: 0,
            u64_a: 0,
            f32_a: [0.0; 3],
            f32_b: [0.0; 3],
            name: [0; 32],
        }
    }
}

impl IpcEvent {
    pub fn event_kind(&self) -> EventKind {
        EventKind::from_u8(self.kind)
    }

    pub fn player_joined(player_id: u8, role: u8, name: &str) -> IpcEvent {
        let mut ev = IpcEvent { kind: EventKind::PlayerJoined as u8, player_id, role, ..IpcEvent::default() };
        put_str(&mut ev.name, name);
        ev
    }

    pub fn player_left(player_id: u8, reason: u8) -> IpcEvent {
        IpcEvent { kind: EventKind::PlayerLeft as u8, player_id, flags: reason, ..IpcEvent::default() }
    }

    pub fn outfit_sync(player_id: u8, model_key: u64, outfit_hash: u32, item_count: u32) -> IpcEvent {
        IpcEvent {
            kind: EventKind::OutfitSync as u8,
            player_id,
            u32_a: outfit_hash,
            u32_b: item_count,
            u64_a: model_key,
            ..IpcEvent::default()
        }
    }

    pub fn waypoint(player_id: u8, active: bool, pos: [f32; 3]) -> IpcEvent {
        IpcEvent {
            kind: EventKind::Waypoint as u8,
            player_id,
            flags: u8::from(active),
            f32_a: if active { pos } else { [0.0; 3] },
            ..IpcEvent::default()
        }
    }

    pub fn feature_flags(mask: u32) -> IpcEvent {
        IpcEvent { kind: EventKind::FeatureFlags as u8, u32_a: mask, ..IpcEvent::default() }
    }
}

/// Lock-free Single-Producer Single-Consumer ring buffer of [`IpcEvent`].
#[repr(C, align(64))]
pub struct SpscQueue {
    head: AtomicU32,
    _pad_head: [u8; 60],
    tail: AtomicU32,
    dropped: AtomicU32,
    _pad_tail: [u8; 56],
    slots: [IpcEvent; QUEUE_CAP],
}

impl SpscQueue {
    /// Pushes one event (producer side only). Returns `false` and increments
    /// `dropped` if the queue is full (never blocks or allocates).
    ///
    /// # Safety
    /// Only one thread/process may call `push` on this queue at a time.
    pub unsafe fn push(&self, event: IpcEvent) -> bool {
        let head = self.head.load(Ordering::Relaxed);
        let tail = self.tail.load(Ordering::Acquire);
        if head.wrapping_sub(tail) >= QUEUE_CAP as u32 {
            self.dropped.fetch_add(1, Ordering::Relaxed);
            return false;
        }
        let idx = (head & QUEUE_MASK) as usize;
        // SAFETY: SPSC contract guarantees consumer never reads `idx` until
        // `head` is published with `Release` below.
        unsafe {
            let dst = self.slots.as_ptr().add(idx) as *mut IpcEvent;
            std::ptr::write_volatile(dst, event);
        }
        self.head.store(head.wrapping_add(1), Ordering::Release);
        true
    }

    /// Pops the oldest event (consumer side only), or `None` if empty.
    ///
    /// # Safety
    /// Only one thread/process may call `pop` on this queue at a time.
    pub unsafe fn pop(&self) -> Option<IpcEvent> {
        let tail = self.tail.load(Ordering::Relaxed);
        let head = self.head.load(Ordering::Acquire);
        if head == tail {
            return None;
        }
        let idx = (tail & QUEUE_MASK) as usize;
        // SAFETY: Producer finished writing `idx` before advancing `head` with `Release`.
        let ev = unsafe { std::ptr::read_volatile(self.slots.as_ptr().add(idx)) };
        self.tail.store(tail.wrapping_add(1), Ordering::Release);
        Some(ev)
    }

    pub fn dropped(&self) -> u32 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn len(&self) -> u32 {
        let head = self.head.load(Ordering::Acquire);
        let tail = self.tail.load(Ordering::Acquire);
        head.wrapping_sub(tail).min(QUEUE_CAP as u32)
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }
}

/// Shared-memory 64-byte atomic header.
#[repr(C, align(64))]
pub struct Header {
    pub magic: [u8; 8],
    pub version: u32,
    pub struct_size: u32,
    pub game_heartbeat: AtomicU64,
    pub client_heartbeat: AtomicU64,
    pub feature_flags: AtomicU32,
    pub game_pid: AtomicU32,
    pub client_pid: AtomicU32,
    pub server_tick: AtomicU32,
    pub rtt_ms: AtomicU16,
    pub interp_delay_ms: AtomicU16,
    pub server_connected: AtomicU8,
    pub local_player_id: AtomicU8,
    pub assigned_role: AtomicU8,
    pub remote_count: AtomicU8,
    pub ped_pool_pct: AtomicU8,
    pub veh_pool_pct: AtomicU8,
    pub veh_guard_armed: AtomicU8,
    pub attach_state: AtomicU8,
    pub _pad: [u8; 4],
}

/// Snapshot of header values read atomically for diagnostics & UI.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct HeaderSnapshot {
    pub magic: [u8; 8],
    pub version: u32,
    pub struct_size: u32,
    pub game_heartbeat: u64,
    pub client_heartbeat: u64,
    pub feature_flags: u32,
    pub game_pid: u32,
    pub client_pid: u32,
    pub server_tick: u32,
    pub rtt_ms: u16,
    pub interp_delay_ms: u16,
    pub server_connected: bool,
    pub local_player_id: u8,
    pub assigned_role: u8,
    pub remote_count: u8,
    pub ped_pool_pct: u8,
    pub veh_pool_pct: u8,
    pub veh_guard_armed: bool,
    pub attach_state: AttachState,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[repr(C)]
pub struct OutfitItemSnapshot {
    pub item: u32,
    pub palette: u32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[repr(C)]
pub struct OutfitSnapshot {
    pub model: u64,
    pub hash: u32,
    pub count: u8,
    pub _pad: [u8; 3],
    pub items: [OutfitItemSnapshot; MAX_OUTFIT_ITEMS],
}

impl Default for OutfitSnapshot {
    fn default() -> OutfitSnapshot {
        OutfitSnapshot {
            model: 0,
            hash: 0,
            count: 0,
            _pad: [0; 3],
            items: [OutfitItemSnapshot::default(); MAX_OUTFIT_ITEMS],
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct WaypointSnapshot {
    pub active: u8,
    pub _pad: [u8; 3],
    pub pos: [f32; 3],
}

impl WaypointSnapshot {
    pub fn at(pos: [f32; 3]) -> WaypointSnapshot {
        WaypointSnapshot { active: 1, _pad: [0; 3], pos }
    }

    pub fn get(&self) -> Option<[f32; 3]> {
        (self.active != 0 && self.pos.iter().all(|c| c.is_finite())).then_some(self.pos)
    }
}

/// Local player & engine snapshot published by `larp_coop.dll`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct LocalSnapshot {
    pub valid: u8,
    pub role: u8,
    pub stand_ins: u8,
    pub engine_ok: u8,
    pub natives_found: u16,
    pub natives_total: u16,
    pub time_ms: u32,
    pub flags: u16,
    pub health: u16,
    pub max_health: u16,
    pub _pad0: u16,
    pub weapon_hash: u32,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub move_speed: f32,
    pub aim_at: [f32; 3],
    pub outfit_hash: u32,
    pub model_key: u64,
    pub secondary_model: u64,
    pub secondary_outfit: u32,
    pub secondary_ped_present: u8,
    pub secondary_parked: u8,
    pub blips_active: u8,
    pub role_warning: u8,
    pub waypoint: WaypointSnapshot,
    pub outfit: OutfitSnapshot,
    pub last_error: [u8; 128],
}

impl Default for LocalSnapshot {
    fn default() -> LocalSnapshot {
        LocalSnapshot {
            valid: 0,
            role: 0,
            stand_ins: 0,
            engine_ok: 0,
            natives_found: 0,
            natives_total: 0,
            time_ms: 0,
            flags: 0,
            health: 0,
            max_health: 0,
            _pad0: 0,
            weapon_hash: 0,
            pos: [0.0; 3],
            vel: [0.0; 3],
            heading: 0.0,
            move_speed: 0.0,
            aim_at: [0.0; 3],
            outfit_hash: 0,
            model_key: 0,
            secondary_model: 0,
            secondary_outfit: 0,
            secondary_ped_present: 0,
            secondary_parked: 0,
            blips_active: 0,
            role_warning: 0,
            waypoint: WaypointSnapshot::default(),
            outfit: OutfitSnapshot::default(),
            last_error: [0; 128],
        }
    }
}

/// Authoritative server clock & weather written by `coop-client`.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct AuthoritativeWorld {
    pub valid: u8,
    pub clock_hour: u8,
    pub clock_min: u8,
    pub clock_sec: u8,
    pub server_tick: u32,
    pub weather_hash: u32,
    pub _pad0: u32,
    pub wind_speed: f32,
    pub wind_dir: f32,
    pub rain: f32,
    pub snow: f32,
}

/// One interpolated remote player slot written by `coop-client`.
#[derive(Debug, Clone, Copy, PartialEq)]
#[repr(C)]
pub struct RemotePlayerSlot {
    pub active: u8,
    pub player_id: u8,
    pub role: u8,
    pub _pad0: u8,
    pub age_ms: u32,
    pub name: [u8; 32],
    pub time_ms: u32,
    pub flags: u16,
    pub health: u16,
    pub max_health: u16,
    pub _pad1: u16,
    pub weapon_hash: u32,
    pub pos: [f32; 3],
    pub vel: [f32; 3],
    pub heading: f32,
    pub move_speed: f32,
    pub aim_at: [f32; 3],
    pub outfit_hash: u32,
    pub model_key: u64,
    pub waypoint: WaypointSnapshot,
    pub outfit: OutfitSnapshot,
}

impl Default for RemotePlayerSlot {
    fn default() -> RemotePlayerSlot {
        RemotePlayerSlot {
            active: 0,
            player_id: 0,
            role: 0,
            _pad0: 0,
            age_ms: 0,
            name: [0; 32],
            time_ms: 0,
            flags: 0,
            health: 0,
            max_health: 0,
            _pad1: 0,
            weapon_hash: 0,
            pos: [0.0; 3],
            vel: [0.0; 3],
            heading: 0.0,
            move_speed: 0.0,
            aim_at: [0.0; 3],
            outfit_hash: 0,
            model_key: 0,
            waypoint: WaypointSnapshot::default(),
            outfit: OutfitSnapshot::default(),
        }
    }
}

impl RemotePlayerSlot {
    pub fn health_pct(&self) -> u8 {
        if self.max_health == 0 {
            return if self.health > 0 { 100 } else { 0 };
        }
        ((u32::from(self.health) * 100) / u32::from(self.max_health)).min(100) as u8
    }
}

/// Complete client -> game state written by `coop-client` at 50 Hz.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
#[repr(C)]
pub struct ClientState {
    pub world: AuthoritativeWorld,
    pub remotes: [RemotePlayerSlot; MAX_REMOTES],
}

/// Seqlock-protected region for `T` (`size_of::<T>()` must be a multiple of 8).
#[repr(C, align(64))]
pub struct Region<T> {
    seq: AtomicU64,
    _pad: [u8; 56],
    data: T,
}

impl<T: Copy> Region<T> {
    const WORDS: usize = size_of::<T>() / 8;

    fn words(&self) -> &[AtomicU64] {
        // SAFETY: `T` is `repr(C)` with 8-byte alignment and size multiple of 8.
        unsafe { std::slice::from_raw_parts((&raw const self.data).cast::<AtomicU64>(), Self::WORDS) }
    }

    pub fn write(&self, value: &T) {
        let mut s = self.seq.load(Ordering::Relaxed);
        // Take over an odd seq left by a dead writer if necessary.
        if s & 1 == 0 {
            let _ = self.seq.compare_exchange(s, s.wrapping_add(1), Ordering::Relaxed, Ordering::Relaxed);
            s = s.wrapping_add(1);
        }
        fence(Ordering::Release);
        // SAFETY: reading `value` as 8-byte words (`T: Copy`, size multiple of 8).
        let src = unsafe { std::slice::from_raw_parts((value as *const T).cast::<u64>(), Self::WORDS) };
        for (dst, &word) in self.words().iter().zip(src) {
            dst.store(word, Ordering::Relaxed);
        }
        self.seq.store(s.wrapping_add(1), Ordering::Release);
    }

    pub fn read(&self) -> Option<T> {
        let mut raw = [0u64; 512];
        assert!(Self::WORDS <= raw.len());
        for _ in 0..64 {
            let s1 = self.seq.load(Ordering::Acquire);
            if s1 & 1 != 0 {
                std::hint::spin_loop();
                continue;
            }
            for (dst, src) in raw[..Self::WORDS].iter_mut().zip(self.words()) {
                *dst = src.load(Ordering::Relaxed);
            }
            fence(Ordering::Acquire);
            let s2 = self.seq.load(Ordering::Relaxed);
            if s1 == s2 {
                // SAFETY: `raw` holds a consistent snapshot of `T`.
                let out = unsafe { std::ptr::read_unaligned(raw.as_ptr().cast::<T>()) };
                return Some(out);
            }
        }
        None
    }
}

/// Complete shared-memory file layout.
#[repr(C, align(64))]
pub struct IpcFile {
    pub header: Header,
    pub local: Region<LocalSnapshot>,
    pub client: Region<ClientState>,
    pub game_to_client: SpscQueue,
    pub client_to_game: SpscQueue,
}

pub const FILE_SIZE: usize = size_of::<IpcFile>();

const _: () = {
    assert!(size_of::<Header>() == 64);
    assert!(align_of::<Header>() == 64);
    assert!(size_of::<IpcEvent>() == 80);
    assert!(size_of::<SpscQueue>() == 5248);
    assert!(size_of::<OutfitSnapshot>() == 528);
    assert!(size_of::<WaypointSnapshot>() == 16);
    assert!(size_of::<LocalSnapshot>() == 768);
    assert!(size_of::<LocalSnapshot>().is_multiple_of(8));
    assert!(size_of::<AuthoritativeWorld>() == 32);
    assert!(size_of::<RemotePlayerSlot>() == 656);
    assert!(size_of::<ClientState>() == 2656);
    assert!(size_of::<ClientState>().is_multiple_of(8));
    assert!(offset_of!(IpcFile, header) == 0);
    assert!(offset_of!(IpcFile, local) == 64);
    assert!(offset_of!(IpcFile, client) == 896);
    assert!(offset_of!(IpcFile, game_to_client) == 3648);
    assert!(offset_of!(IpcFile, client_to_game) == 8896);
    assert!(FILE_SIZE == 14_144);
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Opened {
    Created,
    Attached,
    ResetVersion(u32),
}

/// Mapped handle to the v20 shared-memory file.
pub struct Ipc {
    map: platform::Mapping,
    opened: Opened,
}

// SAFETY: `Ipc` wraps a process-wide shared mapping whose fields are synchronized
// exclusively through atomics, seqlocks, and SPSC queues.
unsafe impl Send for Ipc {}
unsafe impl Sync for Ipc {}

impl Ipc {
    /// Opens or creates the IPC file, initializing the v20 header when new or upgrading an old version.
    pub fn open(path: &Path) -> io::Result<Ipc> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            let _ = std::fs::create_dir_all(parent);
        }
        let map = platform::Mapping::open(path, FILE_SIZE)?;
        // SAFETY: mapping is `FILE_SIZE` bytes, page-aligned (>= 64 B).
        let file = unsafe { &*map.ptr().cast::<IpcFile>() };
        let opened = if file.header.magic == MAGIC && file.header.version == VERSION && file.header.struct_size == FILE_SIZE as u32 {
            Opened::Attached
        } else {
            let old = if file.header.magic == MAGIC { Some(file.header.version) } else { None };
            // SAFETY: fresh or version-mismatched file; zeroing whole layout before publishing header.
            unsafe {
                std::ptr::write_bytes(map.ptr(), 0, FILE_SIZE);
                let hdr = &mut *map.ptr().cast::<Header>();
                hdr.version = VERSION;
                hdr.struct_size = FILE_SIZE as u32;
                hdr.feature_flags.store(feature::PHASE1_DEFAULT, Ordering::Relaxed);
                hdr.ped_pool_pct.store(POOL_PCT_UNKNOWN, Ordering::Relaxed);
                hdr.veh_pool_pct.store(POOL_PCT_UNKNOWN, Ordering::Relaxed);
                fence(Ordering::Release);
                hdr.magic = MAGIC;
            }
            match old {
                Some(v) => Opened::ResetVersion(v),
                None => Opened::Created,
            }
        };
        Ok(Ipc { map, opened })
    }

    /// Opens an existing IPC file without creating or resetting it.
    pub fn open_existing(path: &Path) -> io::Result<Ipc> {
        let meta = std::fs::metadata(path)?;
        if meta.len() < FILE_SIZE as u64 {
            return Err(io::Error::new(io::ErrorKind::InvalidData, "IPC file smaller than v20 layout"));
        }
        let map = platform::Mapping::open(path, FILE_SIZE)?;
        // SAFETY: mapping is valid for `FILE_SIZE`.
        let file = unsafe { &*map.ptr().cast::<IpcFile>() };
        if file.header.magic != MAGIC || file.header.version != VERSION || file.header.struct_size != FILE_SIZE as u32 {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("unexpected IPC header (v{}, {} bytes)", file.header.version, file.header.struct_size),
            ));
        }
        Ok(Ipc { map, opened: Opened::Attached })
    }

    pub fn opened(&self) -> Opened {
        self.opened
    }

    fn file(&self) -> &IpcFile {
        // SAFETY: valid for the lifetime of `self.map`.
        unsafe { &*self.map.ptr().cast::<IpcFile>() }
    }

    pub fn header_raw(&self) -> &Header {
        &self.file().header
    }

    pub fn header(&self) -> HeaderSnapshot {
        let h = &self.file().header;
        HeaderSnapshot {
            magic: h.magic,
            version: h.version,
            struct_size: h.struct_size,
            game_heartbeat: h.game_heartbeat.load(Ordering::Acquire),
            client_heartbeat: h.client_heartbeat.load(Ordering::Acquire),
            feature_flags: h.feature_flags.load(Ordering::Acquire),
            game_pid: h.game_pid.load(Ordering::Relaxed),
            client_pid: h.client_pid.load(Ordering::Relaxed),
            server_tick: h.server_tick.load(Ordering::Relaxed),
            rtt_ms: h.rtt_ms.load(Ordering::Relaxed),
            interp_delay_ms: h.interp_delay_ms.load(Ordering::Relaxed),
            server_connected: h.server_connected.load(Ordering::Acquire) != 0,
            local_player_id: h.local_player_id.load(Ordering::Acquire),
            assigned_role: h.assigned_role.load(Ordering::Acquire),
            remote_count: h.remote_count.load(Ordering::Acquire),
            ped_pool_pct: h.ped_pool_pct.load(Ordering::Relaxed),
            veh_pool_pct: h.veh_pool_pct.load(Ordering::Relaxed),
            veh_guard_armed: h.veh_guard_armed.load(Ordering::Relaxed) != 0,
            attach_state: AttachState::from_u8(h.attach_state.load(Ordering::Acquire)),
        }
    }

    pub fn read_local(&self) -> Option<LocalSnapshot> {
        self.file().local.read()
    }

    pub fn write_local(&self, value: &LocalSnapshot) {
        self.file().local.write(value);
    }

    pub fn read_client(&self) -> Option<ClientState> {
        self.file().client.read()
    }

    pub fn write_client(&self, value: &ClientState) {
        self.file().client.write(value);
    }

    pub fn game_to_client(&self) -> &SpscQueue {
        &self.file().game_to_client
    }

    pub fn client_to_game(&self) -> &SpscQueue {
        &self.file().client_to_game
    }
}

/// Default shared-memory file path (`LARP_COOP_IPC` env var if set, else temp dir).
pub fn default_path() -> PathBuf {
    if let Some(p) = std::env::var_os(ENV_PATH).filter(|v| !v.is_empty()) {
        return PathBuf::from(p);
    }
    std::env::temp_dir().join(FILE_NAME)
}

/// Writes UTF-8 `s` into a fixed NUL-terminated buffer without splitting a code point.
pub fn put_str(dst: &mut [u8], s: &str) {
    dst.fill(0);
    if dst.is_empty() {
        return;
    }
    let mut cut = s.len().min(dst.len() - 1);
    while cut > 0 && !s.is_char_boundary(cut) {
        cut -= 1;
    }
    dst[..cut].copy_from_slice(&s.as_bytes()[..cut]);
}

/// Reads a NUL-terminated UTF-8 string from a fixed buffer.
pub fn get_str(src: &[u8]) -> String {
    let end = src.iter().position(|&b| b == 0).unwrap_or(src.len());
    String::from_utf8_lossy(&src[..end]).into_owned()
}

/// Tracks whether a monotonic heartbeat counter moved within `fresh_ms`.
#[derive(Debug, Clone, Copy, Default)]
pub struct Liveness {
    last: u64,
    changed_at: Option<std::time::Instant>,
}

impl Liveness {
    pub const fn new() -> Liveness {
        Liveness { last: 0, changed_at: None }
    }

    pub fn observe(&mut self, counter: u64, fresh_ms: u64) -> bool {
        let now = std::time::Instant::now();
        if counter != self.last {
            self.last = counter;
            self.changed_at = Some(now);
        }
        counter != 0 && self.changed_at.is_some_and(|t| now.duration_since(t).as_millis() as u64 <= fresh_ms)
    }
}

#[cfg(unix)]
mod platform {
    use std::io;
    use std::os::fd::AsRawFd;
    use std::path::Path;

    pub struct Mapping {
        ptr: *mut u8,
        len: usize,
        _file: std::fs::File,
    }

    impl Mapping {
        pub fn open(path: &Path, len: usize) -> io::Result<Mapping> {
            let file = std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(false).open(path)?;
            if file.metadata()?.len() < len as u64 {
                file.set_len(len as u64)?;
            }
            // SAFETY: shared mapping of `len` bytes from an open file of at least `len` bytes.
            let ptr = unsafe {
                libc::mmap(
                    std::ptr::null_mut(),
                    len,
                    libc::PROT_READ | libc::PROT_WRITE,
                    libc::MAP_SHARED,
                    file.as_raw_fd(),
                    0,
                )
            };
            if ptr == libc::MAP_FAILED {
                return Err(io::Error::last_os_error());
            }
            Ok(Mapping { ptr: ptr.cast(), len, _file: file })
        }

        pub fn ptr(&self) -> *mut u8 {
            self.ptr
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: owned mapping.
            unsafe { libc::munmap(self.ptr.cast(), self.len) };
        }
    }
}

#[cfg(windows)]
mod platform {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;

    use windows_sys::Win32::Foundation::{CloseHandle, GENERIC_READ, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE};
    use windows_sys::Win32::Storage::FileSystem::{
        CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE, OPEN_ALWAYS,
    };
    use windows_sys::Win32::System::Memory::{
        CreateFileMappingW, FILE_MAP_READ, FILE_MAP_WRITE, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile, PAGE_READWRITE,
        UnmapViewOfFile,
    };

    pub struct Mapping {
        ptr: *mut u8,
        mapping: HANDLE,
        _file: std::fs::File,
    }

    impl Mapping {
        pub fn open(path: &Path, len: usize) -> io::Result<Mapping> {
            let wide: Vec<u16> = path.as_os_str().encode_wide().chain([0]).collect();
            // SAFETY: NUL-terminated UTF-16 path with full sharing flags.
            let handle = unsafe {
                CreateFileW(
                    wide.as_ptr(),
                    GENERIC_READ | GENERIC_WRITE,
                    FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
                    std::ptr::null(),
                    OPEN_ALWAYS,
                    FILE_ATTRIBUTE_NORMAL,
                    std::ptr::null_mut(),
                )
            };
            if handle == INVALID_HANDLE_VALUE {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: owned file handle.
            let file = unsafe { std::fs::File::from_raw_handle(handle as _) };
            if file.metadata()?.len() < len as u64 {
                file.set_len(len as u64)?;
            }
            // SAFETY: file mapping of `len` bytes.
            let mapping = unsafe { CreateFileMappingW(handle, std::ptr::null(), PAGE_READWRITE, 0, len as u32, std::ptr::null()) };
            if mapping.is_null() {
                return Err(io::Error::last_os_error());
            }
            // SAFETY: mapped view of `len` bytes.
            let view = unsafe { MapViewOfFile(mapping, FILE_MAP_READ | FILE_MAP_WRITE, 0, 0, len) };
            if view.Value.is_null() {
                let e = io::Error::last_os_error();
                // SAFETY: owned handle.
                unsafe { CloseHandle(mapping) };
                return Err(e);
            }
            Ok(Mapping { ptr: view.Value.cast(), mapping, _file: file })
        }

        pub fn ptr(&self) -> *mut u8 {
            self.ptr
        }
    }

    impl Drop for Mapping {
        fn drop(&mut self) {
            // SAFETY: owned view and mapping handle.
            unsafe {
                UnmapViewOfFile(MEMORY_MAPPED_VIEW_ADDRESS { Value: self.ptr.cast() });
                CloseHandle(self.mapping);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn v20_layout_and_feature_flags_are_exact() {
        assert_eq!(VERSION, 20);
        assert_eq!(FILE_SIZE, 14_144);
        assert_eq!(feature::PHASE1_DEFAULT & feature::VEHICLES, 0, "vehicles OFF in Phase 1");
        assert_eq!(feature::PHASE1_DEFAULT & feature::COMBAT, 0, "combat OFF in Phase 1");
        assert_eq!(feature::PHASE1_DEFAULT & feature::WORLD_TRAFFIC, 0, "traffic OFF in Phase 1");
        assert_eq!(feature::PHASE1_DEFAULT & feature::CLIMB_ASSIST, 0, "climb assist OFF in Phase 1");
        assert_ne!(feature::PHASE1_DEFAULT & feature::PLAYERS, 0);
        assert_ne!(feature::PHASE1_DEFAULT & feature::OUTFITS, 0);
        assert_ne!(feature::PHASE1_DEFAULT & feature::CLOCK_WEATHER, 0);
    }

    #[test]
    fn strings_fit_safely_on_utf8_boundaries() {
        let mut buf = [0xffu8; 8];
        put_str(&mut buf, "Zoë-long-name");
        assert_eq!(buf[7], 0);
        assert_eq!(get_str(&buf), "Zoë-lo");
    }

    #[test]
    fn liveness_tracks_moving_heartbeat() {
        let mut l = Liveness::new();
        assert!(!l.observe(0, 500));
        assert!(l.observe(1, 500));
        std::thread::sleep(std::time::Duration::from_millis(25));
        assert!(!l.observe(1, 10));
        assert!(l.observe(2, 500));
    }
}
