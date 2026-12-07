//! Non-blocking reader for the `coop-ipc` v20 shared file, turning atomic
//! header values and seqlock snapshots into clean UI telemetry.

use std::path::{Path, PathBuf};

use coop_ipc::{AttachState, Ipc, Liveness, POOL_PCT_UNKNOWN, get_str};
use coop_proto::{Protagonist, pflag};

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

            if st.client_live {
                st.server_connected = h.server_connected;
                st.local_player_id = h.local_player_id;
                st.local_role = role_label(h.assigned_role);
                st.rtt_ms = h.rtt_ms;
                st.interp_delay_ms = h.interp_delay_ms;
                st.server_tick = h.server_tick;
                if let Some(cs) = ipc.read_client() {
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
                st.veh_guard_armed = h.veh_guard_armed;
                if let Some(loc) = ipc.read_local() {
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
    }
}
