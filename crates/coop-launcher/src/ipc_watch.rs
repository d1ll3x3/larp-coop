//! Non-blocking reader for the `coop-ipc` shared file, turning raw seqlock
//! snapshots into clean UI status indicators.

use std::path::{Path, PathBuf};

use coop_ipc::{AttachState, Ipc, Liveness, POOL_PCT_UNKNOWN, SessionPhase, get_str};
use coop_proto::{Protagonist, pose};

const LIVE_WINDOW_MS: u64 = 2500;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OverallStatus {
    Offline,
    HostingWaiting,
    Connecting,
    Connected,
    Error,
}

impl OverallStatus {
    pub fn label(self) -> &'static str {
        match self {
            OverallStatus::Offline => "Offline",
            OverallStatus::HostingWaiting => "Hosting · Waiting",
            OverallStatus::Connecting => "Connecting",
            OverallStatus::Connected => "Connected",
            OverallStatus::Error => "Error",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RemotePeer {
    pub name: String,
    pub role: String,
    pub health_pct: u8,
    pub in_vehicle: bool,
    pub downed: bool,
    pub age_ms: u32,
    /// Their revive as a line ("Partner downed - move close to revive", ...).
    pub revive: Option<String>,
    /// Their game is paused (its pause menu open): still in the session.
    pub paused: bool,
}

/// A remote player as one line: name, role and health, then what they are doing.
pub fn remote_label(p: &RemotePeer) -> String {
    let mut info = format!("{} [{} · {}%]", p.name, p.role, p.health_pct);
    if p.paused {
        info.push_str(" (Paused)");
    } else if p.downed {
        info.push_str(" DOWN");
    } else if p.in_vehicle {
        info.push_str(" VEH");
    }
    if let Some(line) = p.revive.as_ref().filter(|_| !p.paused) {
        info.push_str(" · ");
        info.push_str(line);
    }
    info
}

#[derive(Debug, Clone)]
pub struct LiveStatus {
    pub overall: OverallStatus,
    pub bridge_live: bool,
    pub game_live: bool,
    pub phase: SessionPhase,
    pub is_host: bool,
    pub local_role: String,
    pub rtt_ms: u32,
    pub interp_delay_ms: u16,
    pub attach_state: AttachState,
    pub natives_found: u16,
    pub natives_total: u16,
    pub stand_ins: u32,
    pub in_mission: bool,
    pub in_cutscene: bool,
    pub cutscene_hold: bool,
    pub mirror_npcs_count: u8,
    pub world_npcs_active: u8,
    pub world_vehs_active: u8,
    pub ped_pool_pct: Option<u8>,
    pub veh_pool_pct: Option<u8>,
    pub local_cash: i64,
    /// The local player's revive as a line ("Being revived... 40%", ...).
    pub local_revive: Option<String>,
    /// The local game is paused.
    pub local_paused: bool,
    pub last_error: String,
    pub remotes: Vec<RemotePeer>,
}

impl Default for LiveStatus {
    fn default() -> LiveStatus {
        LiveStatus {
            overall: OverallStatus::Offline,
            bridge_live: false,
            game_live: false,
            phase: SessionPhase::Off,
            is_host: false,
            local_role: "-".into(),
            rtt_ms: 0,
            interp_delay_ms: 0,
            attach_state: AttachState::None,
            natives_found: 0,
            natives_total: 0,
            stand_ins: 0,
            in_mission: false,
            in_cutscene: false,
            cutscene_hold: false,
            mirror_npcs_count: 0,
            world_npcs_active: 0,
            world_vehs_active: 0,
            ped_pool_pct: None,
            veh_pool_pct: None,
            local_cash: -1,
            local_revive: None,
            local_paused: false,
            last_error: String::new(),
            remotes: Vec::new(),
        }
    }
}

pub struct IpcMonitor {
    path: PathBuf,
    ipc: Option<Ipc>,
    bridge_live: Liveness,
    game_live: Liveness,
    status: LiveStatus,
}

impl IpcMonitor {
    pub fn new(path: PathBuf) -> IpcMonitor {
        IpcMonitor {
            path,
            ipc: None,
            bridge_live: Liveness::new(),
            game_live: Liveness::new(),
            status: LiveStatus::default(),
        }
    }

    pub fn set_path(&mut self, path: PathBuf) {
        if self.path != path {
            self.path = path;
            self.ipc = None;
            self.bridge_live = Liveness::new();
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

    pub fn poll(&mut self, bridge_running: bool, proc_error: Option<&str>) {
        if self.ipc.is_none()
            && let Ok(mapped) = Ipc::open_existing(&self.path)
        {
            self.ipc = Some(mapped);
        }
        let mut st = LiveStatus::default();
        if let Some(ipc) = &self.ipc {
            if let Some(b) = ipc.read_bridge() {
                st.bridge_live = self.bridge_live.observe(b.bridge_heartbeat, LIVE_WINDOW_MS);
                if st.bridge_live {
                    st.phase = SessionPhase::from_u32(b.session_phase);
                    st.is_host = b.is_host != 0;
                    st.local_role = role_label(b.local_role);
                    st.rtt_ms = b.rtt_ms;
                    st.interp_delay_ms = b.interp_delay_ms;
                    let count = usize::from(b.remote_count).min(b.remotes.len());
                    for slot in b.remotes.iter().take(count).filter(|r| r.active != 0) {
                        st.remotes.push(RemotePeer {
                            name: get_str(&slot.name),
                            role: role_label(slot.role),
                            health_pct: slot.state.health_pct.min(100),
                            in_vehicle: slot.state.flags & 1 != 0,
                            downed: slot.state.pose_flags & pose::DOWNED != 0,
                            age_ms: slot.age_ms,
                            revive: coop_ipc::revive_text(&slot.state, false),
                            paused: slot.state.pose_flags & pose::PAUSED != 0,
                        });
                    }
                }
            }
            if let Some(g) = ipc.read_game() {
                st.game_live = self.game_live.observe(g.game_heartbeat, LIVE_WINDOW_MS);
                if st.game_live {
                    st.attach_state = AttachState::from_u32(g.attach_state);
                    st.natives_found = g.natives_found;
                    st.natives_total = g.natives_total;
                    st.stand_ins = g.stand_ins;
                    st.in_mission = g.local.pose_flags & pose::IN_MISSION != 0;
                    st.in_cutscene = g.local.pose_flags & pose::IN_CUTSCENE != 0;
                    st.cutscene_hold = g.cutscene_hold != 0;
                    st.mirror_npcs_count = g.mirror_npcs_count;
                    st.world_npcs_active = g.world_npcs_active;
                    st.world_vehs_active = g.world_vehs_active;
                    st.ped_pool_pct = (g.ped_pool_pct != POOL_PCT_UNKNOWN).then(|| g.ped_pool_pct.min(100));
                    st.veh_pool_pct = (g.veh_pool_pct != POOL_PCT_UNKNOWN).then(|| g.veh_pool_pct.min(100));
                    st.local_cash = g.local_cash;
                    st.local_revive = coop_ipc::revive_text(&g.local, true);
                    st.local_paused = g.local.pose_flags & pose::PAUSED != 0;
                    st.last_error = get_str(&g.last_error);
                }
            }
        }
        st.overall = classify_status(&st, bridge_running, proc_error);
        self.status = st;
    }
}

/// Compact live OneSync bubble and pool occupancy telemetry line for the
/// launcher header and exported `ipc-status.txt`.
pub fn bubble_telemetry_line(st: &LiveStatus) -> String {
    let fmt_pct = |p: Option<u8>| p.map_or_else(|| "--".to_owned(), |v| format!("{v}%"));
    format!(
        "World Bubble: {} NPCs · {} Vehicles | Pools: Ped {} · Veh {}",
        st.world_npcs_active,
        st.world_vehs_active,
        fmt_pct(st.ped_pool_pct),
        fmt_pct(st.veh_pool_pct),
    )
}

fn role_label(role: u8) -> String {
    match Protagonist::from_u8(role) {
        Some(Protagonist::Primary) => "Primary".into(),
        Some(Protagonist::Secondary) => "Secondary".into(),
        _ => "Auto".into(),
    }
}

pub fn classify_status(st: &LiveStatus, bridge_running: bool, proc_error: Option<&str>) -> OverallStatus {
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
    if st.bridge_live {
        return match st.phase {
            SessionPhase::Joined => OverallStatus::Connected,
            SessionPhase::Hosting => {
                if !st.remotes.is_empty() {
                    OverallStatus::Connected
                } else {
                    OverallStatus::HostingWaiting
                }
            }
            SessionPhase::Connecting | SessionPhase::Lost => OverallStatus::Connecting,
            SessionPhase::Refused => OverallStatus::Error,
            SessionPhase::Off => OverallStatus::Offline,
        };
    }
    if bridge_running {
        return OverallStatus::Connecting;
    }
    OverallStatus::Offline
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn status_classification_covers_offline_connecting_connected_error() {
        let mut st = LiveStatus::default();
        assert_eq!(classify_status(&st, false, None), OverallStatus::Offline);
        assert_eq!(classify_status(&st, true, None), OverallStatus::Connecting);
        assert_eq!(classify_status(&st, false, Some("failed")), OverallStatus::Error);

        st.bridge_live = true;
        st.phase = SessionPhase::Hosting;
        assert_eq!(classify_status(&st, true, None), OverallStatus::HostingWaiting);
        assert_eq!(OverallStatus::HostingWaiting.label(), "Hosting · Waiting");
        st.remotes.push(RemotePeer {
            name: "Player2".into(),
            role: "Secondary".into(),
            health_pct: 100,
            in_vehicle: false,
            downed: false,
            age_ms: 10,
            revive: None,
            paused: true,
        });
        assert_eq!(remote_label(&st.remotes[0]), "Player2 [Secondary · 100%] (Paused)");
        assert_eq!(classify_status(&st, true, None), OverallStatus::Connected);

        st.phase = SessionPhase::Refused;
        assert_eq!(classify_status(&st, true, None), OverallStatus::Error);
    }

    #[test]
    fn bubble_telemetry_formats_counts_and_pool_percentages() {
        let mut st = LiveStatus::default();
        assert_eq!(bubble_telemetry_line(&st), "World Bubble: 0 NPCs · 0 Vehicles | Pools: Ped -- · Veh --");
        st.world_npcs_active = 28;
        st.world_vehs_active = 14;
        st.ped_pool_pct = Some(41);
        st.veh_pool_pct = Some(33);
        assert_eq!(bubble_telemetry_line(&st), "World Bubble: 28 NPCs · 14 Vehicles | Pools: Ped 41% · Veh 33%");
    }
}
