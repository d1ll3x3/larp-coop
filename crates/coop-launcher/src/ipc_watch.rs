//! Non-blocking reader for the `coop-ipc` v25 shared file, turning atomic
//! header values and seqlock snapshots into clean UI telemetry.

use std::path::{Path, PathBuf};

use coop_ipc::{AttachState, Ipc, Liveness, POOL_PCT_UNKNOWN, get_str};
use coop_proto::{Protagonist, ReviveKind, activity, pflag};

const LIVE_WINDOW_MS: u64 = 2500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverallStatus {
    Offline,
    ServerRunning,
    Connecting,
    Connected,
    Error,
}

impl OverallStatus {
    pub fn label(self) -> &'static str {
        match self {
            OverallStatus::Offline => "Offline",
            OverallStatus::ServerRunning => "Server Running",
            OverallStatus::Connecting => "Connecting",
            OverallStatus::Connected => "Connected",
            OverallStatus::Error => "Error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePeer {
    pub player_id: u8,
    pub name: String,
    pub role: String,
    pub health_pct: u8,
    pub paused: bool,
    pub dead: bool,
    pub in_vehicle: bool,
    pub age_ms: u32,
}

pub fn remote_label(p: &RemotePeer) -> String {
    let mut info = format!("{} [{} · {}%]", p.name, p.role, p.health_pct);
    if p.paused {
        info.push_str(" (Paused)");
    } else if p.dead {
        info.push_str(" DEAD");
    } else if p.in_vehicle {
        info.push_str(" VEH");
    }
    info
}

#[derive(Debug, Clone)]
pub struct LiveStatus {
    pub overall: OverallStatus,
    pub client_live: bool,
    pub server_connected: bool,
    pub game_live: bool,
    pub local_player_id: u8,
    pub local_role: String,
    /// Live 64-bit character model key reported by the local game DLL (`0` if offline/unknown).
    pub local_model_key: u64,
    pub rtt_ms: u16,
    pub interp_delay_ms: u16,
    pub server_tick: u32,
    pub attach_state: AttachState,
    pub natives_found: u16,
    pub natives_total: u16,
    pub stand_ins: u8,
    pub in_mission: bool,
    pub in_cutscene: bool,
    pub ped_pool_pct: Option<u8>,
    pub veh_pool_pct: Option<u8>,
    pub veh_guard_armed: bool,
    pub local_paused: bool,
    pub last_error: String,
    pub remotes: Vec<RemotePeer>,
    /// Shared vehicles known to `coop-client` (Phase 2).
    pub vehicles: u8,
    /// The local player's revive state (0 alive, 1 downed, 2 reviving, 3 dead).
    pub local_revive: u8,
    /// Revive progress of the local player, or of the teammate they revive.
    pub revive_pct: u8,
    /// Whether a teammate is being revived by the local player.
    pub reviving_other: bool,
    /// The authoritative party wanted level (0..=6).
    pub party_wanted: u8,
    /// Phase 4: streaming allocator fragmentation probe (`0..=100`, `None` if unavailable).
    pub alloc_frag_pct: Option<u8>,
    pub alloc_list_ok: bool,
    /// Phase 4: active population profile (`0=Off, 1=Light, 2=Medium, 3=Heavy`).
    pub pop_profile: u8,
    /// Phase 4: zone role (`0=Solo, 1=Owner, 2=Mirror`).
    pub zone_role: u8,
    /// Phase 4: live mirrored/owned world peds and vehicles.
    pub world_pop_peds_live: u8,
    pub world_pop_vehs_live: u8,
    /// Phase 4: cumulative object-pool recycle hits.
    pub pop_pool_hits: u16,
    /// Phase 4: active co-op activity status.
    pub activity_state: u8,
    pub activity_kind: u8,
    pub activity_progress_pct: u8,
    pub activity_timer_sec: u16,
    pub activity_score: u32,
    pub activity_label: String,
    /// Authoritative world clock & weather from `coop-server`.
    pub world_valid: bool,
    pub world_clock_hour: u8,
    pub world_clock_min: u8,
    pub world_weather_hash: u32,
    /// Session options mirrored in IPC header.
    pub friendly_fire: bool,
    pub nameplates_enabled: bool,
}

impl Default for LiveStatus {
    fn default() -> LiveStatus {
        LiveStatus {
            overall: OverallStatus::Offline,
            client_live: false,
            server_connected: false,
            game_live: false,
            local_player_id: 0,
            local_role: "-".into(),
            local_model_key: 0,
            rtt_ms: 0,
            interp_delay_ms: 0,
            server_tick: 0,
            attach_state: AttachState::None,
            natives_found: 0,
            natives_total: 0,
            stand_ins: 0,
            in_mission: false,
            in_cutscene: false,
            ped_pool_pct: None,
            veh_pool_pct: None,
            veh_guard_armed: false,
            local_paused: false,
            last_error: String::new(),
            remotes: Vec::new(),
            vehicles: 0,
            local_revive: 0,
            revive_pct: 0,
            reviving_other: false,
            party_wanted: 0,
            alloc_frag_pct: None,
            alloc_list_ok: false,
            pop_profile: 0,
            zone_role: 0,
            world_pop_peds_live: 0,
            world_pop_vehs_live: 0,
            pop_pool_hits: 0,
            activity_state: 0,
            activity_kind: 0,
            activity_progress_pct: 0,
            activity_timer_sec: 0,
            activity_score: 0,
            activity_label: String::new(),
            world_valid: false,
            world_clock_hour: 12,
            world_clock_min: 0,
            world_weather_hash: 0,
            friendly_fire: true,
            nameplates_enabled: true,
        }
    }
}

impl LiveStatus {
    pub fn players_online(&self) -> usize {
        if self.server_connected { 1 + self.remotes.len() } else { 0 }
    }
}

pub struct IpcMonitor {
    path: PathBuf,
    ipc: Option<Ipc>,
    client_live: Liveness,
    game_live: Liveness,
    status: LiveStatus,
}

impl IpcMonitor {
    pub fn new(path: PathBuf) -> IpcMonitor {
        IpcMonitor { path, ipc: None, client_live: Liveness::new(), game_live: Liveness::new(), status: LiveStatus::default() }
    }

    pub fn set_path(&mut self, path: PathBuf) {
        if self.path != path {
            self.path = path;
            self.ipc = None;
            self.client_live = Liveness::new();
            self.game_live = Liveness::new();
            self.status = LiveStatus::default();
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    pub fn status(&self) -> &LiveStatus {
        &self.status
    }

    /// Sends a Phase 4 co-op activity command to `coop-client` through the atomic IPC header mailbox.
    pub fn submit_activity_cmd(&mut self, action: u8, kind: u8, param: u16) -> bool {
        if self.ipc.is_none()
            && let Ok(mapped) = Ipc::open_existing(&self.path)
        {
            self.ipc = Some(mapped);
        }
        if let Some(ipc) = &self.ipc {
            ipc.submit_activity_cmd(action, kind, param);
            true
        } else {
            false
        }
    }

    /// Sends an authoritative Co-op Trainer world clock/weather/friendly-fire override through the IPC mailbox.
    pub fn submit_world_cmd(
        &mut self,
        clock_hour: Option<u8>,
        clock_minute: Option<u8>,
        freeze_clock: Option<bool>,
        weather_hash: Option<u32>,
        friendly_fire: Option<bool>,
    ) -> bool {
        if self.ipc.is_none()
            && let Ok(mapped) = Ipc::open_existing(&self.path)
        {
            self.ipc = Some(mapped);
        }
        if let Some(ipc) = &self.ipc {
            ipc.submit_world_cmd(clock_hour, clock_minute, freeze_clock, weather_hash, friendly_fire);
            true
        } else {
            false
        }
    }

    /// Toggles floating 3D teammate nameplates in the IPC header.
    pub fn set_nameplates_enabled(&mut self, on: bool) -> bool {
        if self.ipc.is_none()
            && let Ok(mapped) = Ipc::open_existing(&self.path)
        {
            self.ipc = Some(mapped);
        }
        if let Some(ipc) = &self.ipc {
            ipc.set_nameplates_enabled(on);
            true
        } else {
            false
        }
    }

    /// Sends a local Co-op Trainer sandbox command (`sandbox::CMD_*`) through the IPC mailbox.
    pub fn submit_sandbox_cmd(&mut self, cmd: u8, arg: u64) -> bool {
        if self.ipc.is_none()
            && let Ok(mapped) = Ipc::open_existing(&self.path)
        {
            self.ipc = Some(mapped);
        }
        if let Some(ipc) = &self.ipc {
            ipc.submit_sandbox_cmd(cmd, arg);
            true
        } else {
            false
        }
    }

    pub fn poll(&mut self, client_running: bool, server_running: bool, proc_error: Option<&str>) {
        if self.ipc.is_none()
            && let Ok(mapped) = Ipc::open_existing(&self.path)
        {
            self.ipc = Some(mapped);
        }
        let mut st = LiveStatus::default();
        if let Some(ipc) = &self.ipc {
            let h = ipc.header();
            st.client_live = self.client_live.observe(h.client_heartbeat, LIVE_WINDOW_MS);
            st.game_live = self.game_live.observe(h.game_heartbeat, LIVE_WINDOW_MS);
            st.friendly_fire = h.friendly_fire;
            st.nameplates_enabled = h.nameplates_enabled;

            if st.client_live {
                st.server_connected = h.server_connected;
                st.local_player_id = h.local_player_id;
                st.local_role = role_label(h.assigned_role);
                st.rtt_ms = h.rtt_ms;
                st.interp_delay_ms = h.interp_delay_ms;
                st.server_tick = h.server_tick;
                st.vehicles = h.vehicle_count;
                st.local_revive = h.local_revive;
                st.revive_pct = h.revive_pct.min(100);
                st.party_wanted = h.party_wanted.min(coop_proto::MAX_WANTED);
                st.pop_profile = h.pop_profile;
                st.zone_role = h.zone_role;
                st.activity_state = h.activity_state;
                st.activity_kind = h.activity_kind;
                st.activity_progress_pct = h.activity_progress_pct.min(100);
                st.activity_timer_sec = h.activity_timer_sec;
                st.activity_score = h.activity_score;
                if let Some(pr) = ipc.read_pop_remote() {
                    st.activity_label = get_str(&pr.activity.label);
                }
                if let Some(cs) = ipc.read_client() {
                    if cs.world.valid != 0 {
                        st.world_valid = true;
                        st.world_clock_hour = cs.world.clock_hour;
                        st.world_clock_min = cs.world.clock_min;
                        st.world_weather_hash = cs.world.weather_hash;
                    }
                    st.reviving_other = cs.remotes.iter().any(|r| r.active != 0 && r.revive == ReviveKind::Reviving as u8 && r.reviver == h.local_player_id);
                    let count = usize::from(h.remote_count).min(cs.remotes.len());
                    for slot in cs.remotes.iter().take(count).filter(|r| r.active != 0) {
                        st.remotes.push(RemotePeer {
                            player_id: slot.player_id,
                            name: get_str(&slot.name),
                            role: role_label(slot.role),
                            health_pct: slot.health_pct(),
                            paused: slot.flags & pflag::PAUSED != 0,
                            dead: slot.flags & pflag::DEAD != 0,
                            in_vehicle: slot.flags & pflag::IN_VEHICLE != 0,
                            age_ms: slot.age_ms,
                        });
                    }
                }
            }
            if st.game_live {
                st.attach_state = h.attach_state;
                st.ped_pool_pct = (h.ped_pool_pct != POOL_PCT_UNKNOWN).then(|| h.ped_pool_pct.min(100));
                st.veh_pool_pct = (h.veh_pool_pct != POOL_PCT_UNKNOWN).then(|| h.veh_pool_pct.min(100));
                st.alloc_frag_pct = (h.alloc_frag_pct != POOL_PCT_UNKNOWN).then(|| h.alloc_frag_pct.min(100));
                st.alloc_list_ok = h.alloc_list_ok;
                st.world_pop_peds_live = h.world_pop_peds_live;
                st.world_pop_vehs_live = h.world_pop_vehs_live;
                st.pop_pool_hits = h.pop_pool_hits;
                st.veh_guard_armed = h.veh_guard_armed;
                if let Some(loc) = ipc.read_local() {
                    st.local_model_key = loc.model_key;
                    st.natives_found = loc.natives_found;
                    st.natives_total = loc.natives_total;
                    st.stand_ins = loc.stand_ins;
                    st.in_mission = loc.flags & pflag::IN_MISSION != 0;
                    st.in_cutscene = loc.flags & pflag::IN_CUTSCENE != 0;
                    st.local_paused = loc.flags & pflag::PAUSED != 0;
                    st.last_error = get_str(&loc.last_error);
                }
            }
        }
        st.overall = classify_status(&st, client_running, server_running, proc_error);
        self.status = st;
    }
}

/// The Phase 2/3 line: `Vehicles: N shared · Revive: ... · Wanted ★★★`.
pub fn party_line(st: &LiveStatus) -> String {
    let revive = match ReviveKind::from_u8(st.local_revive).unwrap_or_default() {
        ReviveKind::Alive if st.reviving_other => format!("Reviving teammate {}%", st.revive_pct),
        ReviveKind::Alive => "Alive".to_owned(),
        ReviveKind::Downed => "Downed".to_owned(),
        ReviveKind::Reviving => format!("Being revived {}%", st.revive_pct),
        ReviveKind::Dead => "Dead (respawning)".to_owned(),
    };
    let stars = if st.party_wanted == 0 { "none".to_owned() } else { "\u{2605}".repeat(usize::from(st.party_wanted)) };
    format!("Vehicles: {} shared · Revive: {revive} · Wanted {stars}", st.vehicles)
}

/// Phase 4 open-world & allocator telemetry line:
/// `Pop: N peds · M cars (Owner/Mirror/Solo) | Pools P%/V% · Alloc F%`.
pub fn pop_telemetry_line(st: &LiveStatus) -> String {
    let fmt_pct = |p: Option<u8>| p.map_or_else(|| "--".to_owned(), |v| format!("{v}%"));
    let role = match st.zone_role {
        1 => "Owner",
        2 => "Mirror",
        _ => "Solo",
    };
    let mut line = format!(
        "Pop: {} peds · {} cars ({role}) | Pools {}/{} · Alloc {}",
        st.world_pop_peds_live,
        st.world_pop_vehs_live,
        fmt_pct(st.ped_pool_pct),
        fmt_pct(st.veh_pool_pct),
        fmt_pct(st.alloc_frag_pct),
    );
    if st.pop_pool_hits > 0 {
        line.push_str(&format!(" · Pool hits {}", st.pop_pool_hits));
    }
    line
}

/// Formats the current co-op activity status, or `None` when idle.
pub fn activity_line(st: &LiveStatus) -> Option<String> {
    if st.activity_state == 0 && st.activity_kind == activity::KIND_NONE {
        return None;
    }
    let kind_name = match st.activity_kind {
        activity::KIND_WANTED_ESCAPE => "Wanted Escape",
        activity::KIND_CHECKPOINT_RUN => "Checkpoint Run",
        activity::KIND_HOLDOUT => "Holdout",
        _ => "Activity",
    };
    let state_name = match st.activity_state {
        1 => "Active",
        2 => "Completed",
        3 => "Failed",
        _ => "Idle",
    };
    let detail = if st.activity_label.is_empty() { kind_name } else { st.activity_label.as_str() };
    Some(format!(
        "{detail} [{state_name}] · {}% · {}s · Score {}",
        st.activity_progress_pct, st.activity_timer_sec, st.activity_score
    ))
}

/// Live telemetry bar string matching the v2 header spec:
/// `Connected · RTT X ms · Role · Players online · Pools P%/V% · Crash Guard: Armed`.
pub fn telemetry_bar_line(st: &LiveStatus) -> String {
    let fmt_pct = |p: Option<u8>| p.map_or_else(|| "--".to_owned(), |v| format!("{v}%"));
    let guard = if st.game_live {
        if st.veh_guard_armed { "Armed" } else { "Unarmed" }
    } else {
        "Waiting"
    };
    format!(
        "{} · RTT {} ms · {} · {} player(s) online · Pools {}/{} · Crash Guard: {}",
        st.overall.label(),
        st.rtt_ms,
        st.local_role,
        st.players_online(),
        fmt_pct(st.ped_pool_pct),
        fmt_pct(st.veh_pool_pct),
        guard,
    )
}

fn role_label(role: u8) -> String {
    match Protagonist::from_u8(role) {
        Some(Protagonist::Primary) => "Primary".into(),
        Some(Protagonist::Secondary) => "Secondary".into(),
        _ => "Auto".into(),
    }
}

pub fn classify_status(st: &LiveStatus, client_running: bool, server_running: bool, proc_error: Option<&str>) -> OverallStatus {
    if proc_error.is_some() {
        return OverallStatus::Error;
    }
    if st.game_live
        && matches!(
            st.attach_state,
            AttachState::Error | AttachState::Conflict | AttachState::UnsupportedBuild | AttachState::Stopped
        )
    {
        return OverallStatus::Error;
    }
    if st.client_live {
        return if st.server_connected { OverallStatus::Connected } else { OverallStatus::Connecting };
    }
    if client_running {
        return OverallStatus::Connecting;
    }
    if server_running {
        return OverallStatus::ServerRunning;
    }
    OverallStatus::Offline
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_classification_and_telemetry_bar_cover_v2_states() {
        let mut st = LiveStatus::default();
        assert_eq!(classify_status(&st, false, false, None), OverallStatus::Offline);
        assert_eq!(classify_status(&st, false, true, None), OverallStatus::ServerRunning);
        assert_eq!(classify_status(&st, true, false, None), OverallStatus::Connecting);
        assert_eq!(classify_status(&st, false, false, Some("boom")), OverallStatus::Error);

        st.client_live = true;
        st.server_connected = true;
        st.local_role = "Primary".into();
        st.rtt_ms = 24;
        st.game_live = true;
        st.ped_pool_pct = Some(38);
        st.veh_pool_pct = Some(21);
        st.veh_guard_armed = true;
        st.remotes.push(RemotePeer {
            player_id: 2,
            name: "Bravo".into(),
            role: "Secondary".into(),
            health_pct: 95,
            paused: true,
            dead: false,
            in_vehicle: false,
            age_ms: 15,
        });
        st.overall = classify_status(&st, true, true, None);
        assert_eq!(st.overall, OverallStatus::Connected);
        assert_eq!(remote_label(&st.remotes[0]), "Bravo [Secondary · 95%] (Paused)");
        assert_eq!(
            telemetry_bar_line(&st),
            "Connected · RTT 24 ms · Primary · 2 player(s) online · Pools 38%/21% · Crash Guard: Armed"
        );
        assert_eq!(party_line(&st), "Vehicles: 0 shared · Revive: Alive · Wanted none");
        st.vehicles = 2;
        st.party_wanted = 3;
        st.local_revive = ReviveKind::Reviving as u8;
        st.revive_pct = 40;
        assert_eq!(party_line(&st), "Vehicles: 2 shared · Revive: Being revived 40% · Wanted \u{2605}\u{2605}\u{2605}");
        st.local_revive = 0;
        st.reviving_other = true;
        st.revive_pct = 70;
        assert!(party_line(&st).contains("Reviving teammate 70%"));

        st.zone_role = 2;
        st.world_pop_peds_live = 8;
        st.world_pop_vehs_live = 4;
        st.alloc_frag_pct = Some(14);
        assert_eq!(
            pop_telemetry_line(&st),
            "Pop: 8 peds · 4 cars (Mirror) | Pools 38%/21% · Alloc 14%"
        );
        assert!(activity_line(&st).is_none());
        st.activity_state = 1;
        st.activity_kind = activity::KIND_CHECKPOINT_RUN;
        st.activity_progress_pct = 40;
        st.activity_timer_sec = 95;
        st.activity_score = 400;
        st.activity_label = "Checkpoint 2/5".into();
        assert_eq!(
            activity_line(&st).as_deref(),
            Some("Checkpoint 2/5 [Active] · 40% · 95s · Score 400")
        );
    }

    #[test]
    fn ipc_monitor_maps_live_v25_shared_file_with_expected_magic_and_size() {
        let dir = std::env::temp_dir().join(format!("coop-launcher-ipc25-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let ipc_path = dir.join(coop_ipc::FILE_NAME);
        let ipc = Ipc::open(&ipc_path).expect("open fresh v25 IPC");
        let hdr = ipc.header();
        assert_eq!(hdr.magic, *b"LARPC25\0");
        assert_eq!(hdr.version, 25);
        assert_eq!(hdr.struct_size, 74_816);
        ipc.header_raw().client_heartbeat.store(1, std::sync::atomic::Ordering::Release);
        ipc.header_raw().server_connected.store(1, std::sync::atomic::Ordering::Release);
        ipc.header_raw().assigned_role.store(Protagonist::Primary as u8, std::sync::atomic::Ordering::Release);
        ipc.header_raw().local_player_id.store(1, std::sync::atomic::Ordering::Release);

        let mut mon = IpcMonitor::new(ipc_path.clone());
        mon.poll(true, true, None);
        assert!(mon.status().client_live);
        assert!(mon.status().server_connected);
        assert_eq!(mon.status().local_role, "Primary");
        assert_eq!(mon.status().overall, OverallStatus::Connected);

        drop(mon);
        drop(ipc);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
