//! `coop-client inspect` — reads `coop-ipc` v28 shared memory as JSON or text.

use std::path::Path;
use std::time::Duration;

use anyhow::{Context, Result};
use coop_ipc::{
    AnimActionSlot, Ipc, LocalAnimSlot, LocalPopSnapshot, PopFunnelCounters, PopPedSlot, PopVehSlot, RemoteAnimSlot,
    RemotePopSnapshot, StorySnapshot, get_str,
};
use coop_proto::{PopPedKind, PopVehKind, Protagonist, ReviveKind, VehicleKind, pflag, pop_pflag, vflag};

fn revive_name(b: u8) -> &'static str {
    ReviveKind::from_u8(b).map_or("?", ReviveKind::name)
}

fn kind_name(b: u8) -> &'static str {
    VehicleKind::from_u8(b).map_or("?", VehicleKind::name)
}

fn role_name(b: u8) -> &'static str {
    Protagonist::from_u8(b).map_or("?", Protagonist::name)
}

fn escape_json(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

fn finite_or_zero(v: f32) -> f32 {
    if v.is_finite() { v } else { 0.0 }
}

fn vec3_json(v: [f32; 3]) -> String {
    format!("[{:.3},{:.3},{:.3}]", finite_or_zero(v[0]), finite_or_zero(v[1]), finite_or_zero(v[2]))
}

fn story_json(story: Option<&StorySnapshot>) -> String {
    let s = story.copied().unwrap_or_default();
    let obj = s.objective().map_or_else(|| "null".into(), vec3_json);
    format!(
        "{{\"valid\":{},\"host_id\":{},\"phase\":{},\"phase_code\":{},\"session_id\":{},\"mission_seq\":{},\"attempt_seq\":{},\"revision\":{},\"retry_armed\":{},\"host_connected\":{},\"objective\":{},\"last_outcome\":{},\"last_outcome_code\":{},\"last_outcome_mission_seq\":{},\"last_outcome_attempt_seq\":{}}}",
        s.is_valid(),
        s.host_id,
        escape_json(s.story_phase().name()),
        s.phase,
        s.session_id,
        s.mission_seq,
        s.attempt_seq,
        s.revision,
        s.retry_armed(),
        s.host_connected(),
        obj,
        escape_json(s.story_outcome().name()),
        s.last_outcome,
        s.last_outcome_mission_seq,
        s.last_outcome_attempt_seq,
    )
}

fn tasks_json(tasks: &coop_ipc::TaskSigSlot) -> String {
    let mut out = String::from("[");
    for (i, id) in tasks.as_slice().iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&id.to_string());
    }
    out.push(']');
    out
}

fn anim_action_json(a: &AnimActionSlot) -> String {
    format!(
        "{{\"layer\":{},\"kind\":{},\"phase\":{},\"flags\":{},\"instance_id\":{},\"elapsed_ms\":{},\"param_hash\":\"{:#x}\"}}",
        a.layer, a.kind, a.phase, a.flags, a.instance_id, a.elapsed_ms, a.param_hash
    )
}

fn anim_actions_json(items: &[AnimActionSlot]) -> String {
    let mut out = String::from("[");
    for (i, item) in items.iter().enumerate() {
        if i > 0 {
            out.push(',');
        }
        out.push_str(&anim_action_json(item));
    }
    out.push(']');
    out
}

fn local_anim_json(slot: Option<&LocalAnimSlot>) -> String {
    let Some(s) = slot else {
        return "null".into();
    };
    if !s.is_valid() {
        return "null".into();
    }
    format!(
        "{{\"valid\":true,\"epoch\":{},\"seq\":{},\"time_ms\":{},\"flags\":{},\"active\":{},\"edges\":{}}}",
        s.epoch,
        s.seq,
        s.time_ms,
        s.snap_flags,
        anim_actions_json(s.active_slice()),
        anim_actions_json(s.edge_slice()),
    )
}

fn remote_anim_json(slot: Option<&RemoteAnimSlot>) -> String {
    let Some(s) = slot else {
        return "null".into();
    };
    if !s.is_valid() {
        return "null".into();
    }
    let age_ms = if s.age_ms == u32::MAX { -1 } else { i64::from(s.age_ms) };
    format!(
        "{{\"valid\":true,\"epoch\":{},\"seq\":{},\"age_ms\":{},\"transit_ms\":{},\"time_ms\":{},\"flags\":{},\"active\":{},\"edges\":{}}}",
        s.epoch,
        s.seq,
        age_ms,
        s.transit_ms,
        s.time_ms,
        s.snap_flags,
        anim_actions_json(s.active_slice()),
        anim_actions_json(s.edge_slice()),
    )
}

fn remote_json(r: &coop_ipc::RemotePlayerSlot, anim: Option<&RemoteAnimSlot>) -> String {
    let wp = r.waypoint.get().map_or_else(|| "null".into(), vec3_json);
    let age_ms = if r.age_ms == u32::MAX { -1 } else { i64::from(r.age_ms) };
    format!(
        "{{\"id\":{},\"name\":{},\"role\":{},\"pos\":{},\"heading\":{:.3},\"health_pct\":{},\"paused\":{},\"in_mission\":{},\"in_cutscene\":{},\"outfit_hash\":\"{:#x}\",\"outfit_items\":{},\"waypoint\":{},\"in_vehicle\":{},\"vehicle_net_id\":{},\"seat\":{},\"ragdoll\":{},\"revive\":{},\"revive_pct\":{},\"flags\":{},\"vel\":{},\"move_speed\":{:.3},\"scenario_hash\":\"{:#x}\",\"weapon_hash\":\"{:#x}\",\"shots\":{},\"age_ms\":{},\"move_sub\":{},\"tasks\":{},\"anim\":{}}}",
        r.player_id,
        escape_json(&get_str(&r.name)),
        escape_json(role_name(r.role)),
        vec3_json(r.pos),
        finite_or_zero(r.heading),
        r.health_pct(),
        r.flags & pflag::PAUSED != 0,
        r.flags & pflag::IN_MISSION != 0,
        r.flags & pflag::IN_CUTSCENE != 0,
        r.outfit.hash,
        r.outfit.count,
        wp,
        r.flags & pflag::IN_VEHICLE != 0,
        r.vehicle_net_id,
        r.seat,
        r.flags & pflag::RAGDOLL != 0,
        escape_json(revive_name(r.revive)),
        r.revive_pct,
        r.flags,
        vec3_json(r.vel),
        finite_or_zero(r.move_speed),
        r.scenario_hash,
        r.weapon_hash,
        r.shots,
        age_ms,
        r.move_sub,
        tasks_json(&r.tasks),
        remote_anim_json(anim),
    )
}

fn pop_funnel_json(t: Option<&PopFunnelCounters>) -> String {
    let Some(f) = t else {
        return "null".into();
    };
    format!(
        "{{\"snapshot_seq\":{},\"pop_epoch\":{},\"peds_detected\":{},\"peds_eligible\":{},\"peds_registered\":{},\"peds_materialized\":{},\"vehs_detected\":{},\"vehs_eligible\":{},\"vehs_registered\":{},\"vehs_materialized\":{},\"police_detected\":{},\"police_synced\":{},\"mission_detected\":{},\"mission_synced\":{},\"excl_player_or_standin\":{},\"excl_shared_veh_dedup\":{},\"excl_dormant_pool\":{},\"excl_non_human_or_invalid\":{},\"excl_out_of_scope\":{},\"excl_orphan_occupant\":{},\"excl_census_overflow_peds\":{},\"excl_census_overflow_vehs\":{},\"excl_legacy_profile_cap\":{},\"defer_loading_model\":{},\"defer_asking_vehicle\":{},\"defer_waiting_parent_veh\":{},\"defer_script_veh_headroom\":{},\"defer_ped_pool_watermark\":{},\"defer_pending_veh_guard\":{},\"defer_model_budget_busy\":{},\"defer_spawn_rate_queued\":{},\"defer_cutscene\":{},\"defer_promoted_local\":{},\"srv_pending_registration\":{},\"script_veh_used\":{},\"script_veh_cap\":{},\"pending_veh_used\":{},\"pending_veh_cap\":{},\"despawn_explicit_total\":{},\"despawn_scope_total\":{},\"despawn_promoted_total\":{},\"despawn_manifest_expired_total\":{},\"rotation_turns_total\":{},\"look_asm_evicted_total\":{},\"recycle_hits_total\":{},\"create_failures_total\":{},\"ped_pool_used\":{},\"ped_pool_cap\":{},\"veh_pool_used\":{},\"veh_pool_cap\":{},\"srv_pressure_throttled\":{}}}",
        f.snapshot_seq,
        f.pop_epoch,
        f.peds_detected,
        f.peds_eligible,
        f.peds_registered,
        f.peds_materialized,
        f.vehs_detected,
        f.vehs_eligible,
        f.vehs_registered,
        f.vehs_materialized,
        f.police_detected,
        f.police_synced,
        f.mission_detected,
        f.mission_synced,
        f.excl_player_or_standin,
        f.excl_shared_veh_dedup,
        f.excl_dormant_pool,
        f.excl_non_human_or_invalid,
        f.excl_out_of_scope,
        f.excl_orphan_occupant,
        f.excl_census_overflow_peds,
        f.excl_census_overflow_vehs,
        f.excl_legacy_profile_cap,
        f.defer_loading_model,
        f.defer_asking_vehicle,
        f.defer_waiting_parent_veh,
        f.defer_script_veh_headroom,
        f.defer_ped_pool_watermark,
        f.defer_pending_veh_guard,
        f.defer_model_budget_busy,
        f.defer_spawn_rate_queued,
        f.defer_cutscene,
        f.defer_promoted_local,
        f.srv_pending_registration,
        f.script_veh_used,
        f.script_veh_cap,
        f.pending_veh_used,
        f.pending_veh_cap,
        f.despawn_explicit_total,
        f.despawn_scope_total,
        f.despawn_promoted_total,
        f.despawn_manifest_expired_total,
        f.rotation_turns_total,
        f.look_asm_evicted_total,
        f.recycle_hits_total,
        f.create_failures_total,
        f.ped_pool_used,
        f.ped_pool_cap,
        f.veh_pool_used,
        f.veh_pool_cap,
        f.srv_pressure_throttled,
    )
}

fn read_consistent<T>(mut f: impl FnMut() -> Option<T>) -> Option<T> {
    for _ in 0..16 {
        if let Some(val) = f() {
            return Some(val);
        }
        std::thread::yield_now();
    }
    // Under heavy CPU contention, the seqlock writer may be preempted briefly while writing a
    // 90 KiB snapshot; sleep 1 ms per retry (up to 50 ms) so `inspect --json` never emits a
    // spurious `null` region.
    for _ in 0..50 {
        std::thread::sleep(Duration::from_millis(1));
        if let Some(val) = f() {
            return Some(val);
        }
    }
    None
}

fn pop_ped_slot_json(p: &PopPedSlot) -> String {
    let kind = PopPedKind::from_u8(p.kind).map_or("?", |k| match k {
        PopPedKind::Ambient => "ambient",
        PopPedKind::Police => "police",
        PopPedKind::Combat => "combat",
        PopPedKind::MissionHostile => "mission",
    });
    format!(
        "{{\"net_id\":{},\"entity_gen\":{},\"kind\":{},\"tier\":{},\"flags\":{},\"model\":\"{:#x}\",\"veh_net_id\":{},\"parent_shared\":{},\"seat\":{},\"health\":{},\"weapon\":\"{:#x}\",\"pos\":{},\"vel\":{},\"heading\":{:.3},\"age_ms\":{}}}",
        p.net_id,
        p.entity_gen,
        escape_json(kind),
        p.priority_tier,
        p.flags,
        p.model_hash,
        p.veh_net_id,
        p.flags & pop_pflag::PARENT_SHARED_VEH != 0,
        p.seat,
        p.health,
        p.weapon,
        vec3_json(p.pos),
        vec3_json(p.vel),
        finite_or_zero(p.heading),
        p.age_ms,
    )
}

fn pop_veh_slot_json(v: &PopVehSlot) -> String {
    let kind = PopVehKind::from_u8(v.kind).map_or("?", |k| match k {
        PopVehKind::Ambient => "ambient",
        PopVehKind::Police => "police",
        PopVehKind::MissionLocked => "mission",
    });
    let speed = finite_or_zero(v.vel[0]).hypot(finite_or_zero(v.vel[1]));
    let moving = speed >= 0.4;
    format!(
        "{{\"net_id\":{},\"entity_gen\":{},\"kind\":{},\"veh_kind\":{},\"tier\":{},\"pop_type\":{},\"flags\":{},\"moving\":{},\"speed\":{:.2},\"model\":\"{:#x}\",\"look\":\"{:#x}\",\"pos\":{},\"vel\":{},\"rot\":{},\"age_ms\":{}}}",
        v.net_id,
        v.entity_gen,
        escape_json(kind),
        escape_json(kind_name(v.veh_kind)),
        v.priority_tier,
        v.pop_type,
        v.flags,
        moving,
        speed,
        v.model_hash,
        v.look_hash,
        vec3_json(v.pos),
        vec3_json(v.vel),
        vec3_json(v.rot),
        v.age_ms,
    )
}

fn pop_entities_json(pop_loc: Option<&LocalPopSnapshot>, pop_rem: Option<&RemotePopSnapshot>) -> String {
    let mut loc_vehs = Vec::new();
    let mut loc_peds = Vec::new();
    if let Some(l) = pop_loc {
        let vc = usize::from(l.veh_count).min(l.vehs.len());
        for v in l.vehs.iter().take(vc).filter(|v| v.active != 0 && v.net_id != 0) {
            loc_vehs.push(pop_veh_slot_json(v));
        }
        let pc = usize::from(l.ped_count).min(l.peds.len());
        for p in l.peds.iter().take(pc).filter(|p| p.active != 0 && p.net_id != 0) {
            loc_peds.push(pop_ped_slot_json(p));
        }
    }
    let mut rem_vehs = Vec::new();
    let mut rem_peds = Vec::new();
    let mut rem_moving = 0usize;
    let mut rem_parked = 0usize;
    let mut rem_police_vehs = 0usize;
    let mut rem_police_peds = 0usize;
    let mut rem_shared_parent_peds = 0usize;
    if let Some(r) = pop_rem {
        let vc = usize::from(r.zone.veh_count).min(r.vehs.len());
        for v in r.vehs.iter().take(vc).filter(|v| v.active != 0 && v.net_id != 0) {
            let speed = finite_or_zero(v.vel[0]).hypot(finite_or_zero(v.vel[1]));
            if speed >= 0.4 {
                rem_moving += 1;
            } else if v.flags & (vflag::POLICE_UNIT | vflag::SIRENS | vflag::MISSION_LOCKED) == 0 {
                rem_parked += 1;
            }
            if v.kind == PopVehKind::Police as u8 || (v.flags & vflag::POLICE_UNIT) != 0 {
                rem_police_vehs += 1;
            }
            rem_vehs.push(pop_veh_slot_json(v));
        }
        let pc = usize::from(r.zone.ped_count).min(r.peds.len());
        for p in r.peds.iter().take(pc).filter(|p| p.active != 0 && p.net_id != 0) {
            if p.kind == PopPedKind::Police as u8 {
                rem_police_peds += 1;
            }
            if p.flags & pop_pflag::PARENT_SHARED_VEH != 0 {
                rem_shared_parent_peds += 1;
            }
            rem_peds.push(pop_ped_slot_json(p));
        }
    }
    format!(
        "{{\"summary\":{{\"remote_moving_vehs\":{rem_moving},\"remote_parked_vehs\":{rem_parked},\"remote_police_vehs\":{rem_police_vehs},\"remote_police_peds\":{rem_police_peds},\"remote_shared_parent_peds\":{rem_shared_parent_peds}}},\"local_vehs\":[{}],\"local_peds\":[{}],\"remote_vehs\":[{}],\"remote_peds\":[{}]}}",
        loc_vehs.join(","),
        loc_peds.join(","),
        rem_vehs.join(","),
        rem_peds.join(","),
    )
}

/// Renders a single coherent JSON snapshot of the mapped `coop-ipc` v28 file.
pub fn snapshot_json(ipc: &Ipc) -> String {
    snapshot_json_with_entities(ipc, false)
}

/// Renders a single coherent JSON snapshot of the mapped `coop-ipc` v28 file,
/// optionally embedding per-ID `pop_entities` arrays for live population diagnosis.
pub fn snapshot_json_with_entities(ipc: &Ipc, include_entities: bool) -> String {
    let h = ipc.header();
    let loc = read_consistent(|| ipc.read_local());
    let cli = read_consistent(|| ipc.read_client());
    let pop_loc = if include_entities {
        read_consistent(|| {
            let mut buf = LocalPopSnapshot::boxed_default();
            ipc.read_pop_local_into(&mut buf).then_some(buf)
        })
    } else {
        None
    };
    let pop_rem = read_consistent(|| ipc.read_pop_remote_boxed());
    let story = read_consistent(|| ipc.read_story());
    let local_anim = read_consistent(|| ipc.read_local_anim());
    let remote_anim = read_consistent(|| ipc.read_remote_anim());
    let g2c_len = ipc.game_to_client().len();
    let c2g_len = ipc.client_to_game().len();
    let g2c_drop = ipc.game_to_client().dropped();
    let c2g_drop = ipc.client_to_game().dropped();

    let remotes_json: Vec<String> = cli
        .as_ref()
        .map(|c| {
            c.remotes
                .iter()
                .filter(|r| r.active != 0)
                .map(|r| {
                    let matched_anim = remote_anim.as_ref().and_then(|tbl| {
                        tbl.slots.iter().find(|a| a.active_peer != 0 && a.player_id == r.player_id)
                    });
                    remote_json(r, matched_anim)
                })
                .collect()
        })
        .unwrap_or_default();

    let world_json = cli.as_ref().map_or_else(
        || "null".into(),
        |c| {
            format!(
                "{{\"valid\":{},\"clock\":\"{:02}:{:02}:{:02}\",\"server_tick\":{},\"weather\":\"{:#x}\",\"wind_speed\":{:.2},\"rain\":{:.2},\"snow\":{:.2}}}",
                c.world.valid != 0,
                c.world.clock_hour,
                c.world.clock_min,
                c.world.clock_sec,
                c.world.server_tick,
                c.world.weather_hash,
                c.world.wind_speed,
                c.world.rain,
                c.world.snow,
            )
        },
    );

    let vehicles_json: Vec<String> = cli
        .as_ref()
        .map(|c| {
            c.vehicles
                .iter()
                .filter(|v| v.active != 0)
                .map(|v| {
                    format!(
                        "{{\"net_id\":{},\"owner_id\":{},\"tag\":{},\"model\":\"{:#x}\",\"kind\":{},\"pos\":{},\"rot\":{},\"vel\":{},\"flags\":{},\"age_ms\":{}}}",
                        v.net_id,
                        v.owner_id,
                        v.tag,
                        v.model,
                        escape_json(kind_name(v.kind)),
                        vec3_json(v.pos),
                        vec3_json(v.rot),
                        vec3_json(v.vel),
                        v.flags,
                        if v.age_ms == u32::MAX { -1 } else { i64::from(v.age_ms) },
                    )
                })
                .collect()
        })
        .unwrap_or_default();

    let party_json = cli.as_ref().map_or_else(
        || "null".into(),
        |c| {
            format!(
                "{{\"local_revive\":{},\"local_revive_pct\":{},\"local_reviver\":{},\"party_wanted\":{},\"wanted_epoch\":{},\"vehicle_count\":{}}}",
                escape_json(revive_name(c.party.local_revive)),
                c.party.local_revive_pct,
                c.party.local_reviver,
                c.party.party_wanted,
                c.party.wanted_epoch,
                c.party.vehicle_count,
            )
        },
    );

    let local_json = loc.as_ref().map_or_else(
        || "null".into(),
        |l| {
            format!(
                "{{\"valid\":{},\"pos\":{},\"heading\":{:.3},\"stand_ins\":{},\"natives_found\":{},\"natives_total\":{},\"paused\":{},\"in_mission\":{},\"in_cutscene\":{},\"vehicle_net_id\":{},\"seat\":{},\"owned_vehicles\":{},\"wanted_level\":{},\"wanted_epoch\":{},\"last_error\":{},\"flags\":{},\"move_sub\":{},\"scenario_hash\":\"{:#x}\",\"tasks\":{}}}",
                l.valid != 0,
                vec3_json(l.pos),
                l.heading,
                l.stand_ins,
                l.natives_found,
                l.natives_total,
                l.flags & pflag::PAUSED != 0,
                l.flags & pflag::IN_MISSION != 0,
                l.flags & pflag::IN_CUTSCENE != 0,
                l.vehicle_net_id,
                l.seat,
                l.owned.iter().filter(|o| o.active != 0).count(),
                l.wanted_level,
                l.wanted_epoch,
                escape_json(&get_str(&l.last_error)),
                l.flags,
                l.move_sub,
                l.scenario_hash,
                tasks_json(&l.tasks),
            )
        },
    );

    let pop_json = pop_rem.as_deref().map_or_else(
        || "null".into(),
        |p| {
            format!(
                "{{\"cell\":[{},{}],\"owner_id\":{},\"profile\":{},\"solo\":{},\"is_owner\":{},\"pop_epoch\":{},\"peds\":{},\"vehs\":{},\"activity\":{{\"state\":{},\"kind\":{},\"progress_pct\":{},\"timer_sec\":{},\"score\":{},\"label\":{}}}}}",
                p.zone.cell_x,
                p.zone.cell_y,
                p.zone.owner_id,
                p.zone.profile,
                p.zone.solo != 0,
                p.zone.is_owner != 0,
                p.zone.pop_epoch,
                p.zone.ped_count,
                p.zone.veh_count,
                p.activity.state,
                p.activity.kind,
                p.activity.progress_pct,
                p.activity.timer_sec,
                p.activity.score,
                escape_json(&get_str(&p.activity.label)),
            )
        },
    );
    let pop_funnel = pop_funnel_json(pop_rem.as_deref().map(|p| &p.telemetry));

    let magic = String::from_utf8_lossy(&h.magic).trim_end_matches('\0').to_owned();
    let entities_suffix = if include_entities {
        format!(",\"pop_entities\":{}", pop_entities_json(pop_loc.as_deref(), pop_rem.as_deref()))
    } else {
        String::new()
    };
    format!(
        "{{\"magic\":{},\"version\":{},\"struct_size\":{},\"feature_flags\":{},\"game_heartbeat\":{},\"client_heartbeat\":{},\"server_connected\":{},\"local_player_id\":{},\"assigned_role\":{},\"remote_count\":{},\"rtt_ms\":{},\"interp_delay_ms\":{},\"server_tick\":{},\"ped_pool_pct\":{},\"veh_pool_pct\":{},\"alloc_frag_pct\":{},\"veh_guard_armed\":{},\"attach_state\":{},\"vehicle_count\":{},\"local_revive\":{},\"revive_pct\":{},\"party_wanted\":{},\"pop_profile\":{},\"zone_role\":{},\"world_pop_peds_live\":{},\"world_pop_vehs_live\":{},\"world_pop_peds_registered\":{},\"world_pop_vehs_registered\":{},\"world_pop_peds_pending\":{},\"world_pop_vehs_pending\":{},\"script_veh_used\":{},\"script_veh_cap\":{},\"pending_veh_used\":{},\"pending_veh_cap\":{},\"world_pop_overflow_peds\":{},\"world_pop_overflow_vehs\":{},\"pop_epoch\":{},\"queues\":{{\"g2c_len\":{},\"c2g_len\":{},\"g2c_dropped\":{},\"c2g_dropped\":{}}},\"local\":{},\"local_anim\":{},\"world\":{},\"party\":{},\"pop\":{},\"pop_funnel\":{},\"story\":{},\"remotes\":[{}],\"vehicles\":[{}]{entities_suffix}}}",
        escape_json(&magic),
        h.version,
        h.struct_size,
        h.feature_flags,
        h.game_heartbeat,
        h.client_heartbeat,
        h.server_connected,
        h.local_player_id,
        escape_json(role_name(h.assigned_role)),
        h.remote_count,
        h.rtt_ms,
        h.interp_delay_ms,
        h.server_tick,
        h.ped_pool_pct,
        h.veh_pool_pct,
        h.alloc_frag_pct,
        h.veh_guard_armed,
        escape_json(&format!("{:?}", h.attach_state)),
        h.vehicle_count,
        escape_json(revive_name(h.local_revive)),
        h.revive_pct,
        h.party_wanted,
        h.pop_profile,
        h.zone_role,
        h.world_pop_peds_live,
        h.world_pop_vehs_live,
        h.world_pop_peds_registered,
        h.world_pop_vehs_registered,
        h.world_pop_peds_pending,
        h.world_pop_vehs_pending,
        h.script_veh_used,
        h.script_veh_cap,
        h.pending_veh_used,
        h.pending_veh_cap,
        h.world_pop_overflow_peds,
        h.world_pop_overflow_vehs,
        h.pop_epoch,
        g2c_len,
        c2g_len,
        g2c_drop,
        c2g_drop,
        local_json,
        local_anim_json(local_anim.as_ref()),
        world_json,
        party_json,
        pop_json,
        pop_funnel,
        story_json(story.as_ref()),
        remotes_json.join(","),
        vehicles_json.join(","),
    )
}

fn read_global_sidecar_json(ipc_path: &Path) -> Option<String> {
    let raw = std::fs::read_to_string(crate::global_cache::global_sidecar_path(ipc_path)).ok()?;
    let trimmed = raw.trim();
    (trimmed.starts_with('{') && trimmed.ends_with('}')).then(|| trimmed.to_owned())
}

pub fn snapshot_json_with_global(ipc: &Ipc, ipc_path: &Path, include_entities: bool, include_global: bool) -> String {
    let base = snapshot_json_with_entities(ipc, include_entities);
    if !include_global {
        return base;
    }
    let sidecar = read_global_sidecar_json(ipc_path).unwrap_or_else(|| "null".to_owned());
    let Some(stripped) = base.strip_suffix('}') else {
        return base;
    };
    format!("{stripped},\"global_pop\":{sidecar}}}")
}

pub fn inspect(path: &Path, once: bool, as_json: bool) -> Result<()> {
    inspect_with_global_options(path, once, as_json, false, false)
}

pub fn inspect_with_options(path: &Path, once: bool, as_json: bool, entities: bool) -> Result<()> {
    inspect_with_global_options(path, once, as_json, entities, false)
}

pub fn inspect_with_global_options(
    path: &Path,
    once: bool,
    as_json: bool,
    entities: bool,
    global_pop: bool,
) -> Result<()> {
    let ipc = Ipc::open_existing(path).with_context(|| format!("opening {}", path.display()))?;
    loop {
        if as_json {
            println!("{}", snapshot_json_with_global(&ipc, path, entities, global_pop));
        } else {
            let h = ipc.header();
            let cli = ipc.read_client();
            let story = ipc.read_story();
            let g2c_len = ipc.game_to_client().len();
            let c2g_len = ipc.client_to_game().len();
            let g2c_drop = ipc.game_to_client().dropped();
            let c2g_drop = ipc.client_to_game().dropped();
            println!(
                "== {} (v{}, {} B) | connected={} id={} role={} rtt={}ms delay={}ms tick={} | pools P={}% V={}% veh_guard={}",
                path.display(),
                h.version,
                h.struct_size,
                h.server_connected,
                h.local_player_id,
                role_name(h.assigned_role),
                h.rtt_ms,
                h.interp_delay_ms,
                h.server_tick,
                h.ped_pool_pct,
                h.veh_pool_pct,
                h.veh_guard_armed,
            );
            println!(
                "   game_hb={} client_hb={} attach={:?} features={:#x} queues(g2c={}/{}, c2g={}/{})",
                h.game_heartbeat, h.client_heartbeat, h.attach_state, h.feature_flags, g2c_len, g2c_drop, c2g_len, c2g_drop
            );
            if let Some(s) = story {
                println!(
                    "   story: valid={} host=#{} phase={} session={} mission={} attempt={} rev={} obj={:?} last_outcome={} (m={} a={})",
                    s.is_valid(),
                    s.host_id,
                    s.story_phase().name(),
                    s.session_id,
                    s.mission_seq,
                    s.attempt_seq,
                    s.revision,
                    s.objective(),
                    s.story_outcome().name(),
                    s.last_outcome_mission_seq,
                    s.last_outcome_attempt_seq,
                );
            }
            if let Some(c) = cli {
                if c.world.valid != 0 {
                    println!(
                        "   world: {:02}:{:02}:{:02} weather={:#x} wind={:.1} rain={:.2}",
                        c.world.clock_hour, c.world.clock_min, c.world.clock_sec, c.world.weather_hash, c.world.wind_speed, c.world.rain
                    );
                }
                println!(
                    "   party: revive={} ({}%) wanted={} (epoch {}) vehicles={}",
                    revive_name(c.party.local_revive),
                    c.party.local_revive_pct,
                    c.party.party_wanted,
                    c.party.wanted_epoch,
                    c.party.vehicle_count
                );
                for r in c.remotes.iter().filter(|r| r.active != 0) {
                    println!(
                        "   remote #{} {} [{}] pos={:.1?} hp={}% paused={} mission={} cutscene={} vehicle={} seat={} revive={}",
                        r.player_id,
                        get_str(&r.name),
                        role_name(r.role),
                        r.pos,
                        r.health_pct(),
                        r.flags & pflag::PAUSED != 0,
                        r.flags & pflag::IN_MISSION != 0,
                        r.flags & pflag::IN_CUTSCENE != 0,
                        r.vehicle_net_id,
                        r.seat,
                        revive_name(r.revive)
                    );
                }
                for v in c.vehicles.iter().filter(|v| v.active != 0) {
                    println!(
                        "   vehicle #{} owner #{} {} model={:#x} pos={:.1?} age={}ms",
                        v.net_id,
                        v.owner_id,
                        kind_name(v.kind),
                        v.model,
                        v.pos,
                        if v.age_ms == u32::MAX { -1 } else { i64::from(v.age_ms) }
                    );
                }
            }
            if entities
                && let Some(pr) = ipc.read_pop_remote_boxed()
            {
                let vc = usize::from(pr.zone.veh_count).min(pr.vehs.len());
                let pc = usize::from(pr.zone.ped_count).min(pr.peds.len());
                println!("   pop_remote (ep={}, vehs={}, peds={}):", pr.zone.pop_epoch, vc, pc);
                for v in pr.vehs.iter().take(vc).filter(|v| v.active != 0 && v.net_id != 0) {
                    println!(
                        "     pop_veh #{} gen={} tier={} kind={} model={:#x} flags={:#x} pos={:.1?} vel={:.1?} age={}ms",
                        v.net_id, v.entity_gen, v.priority_tier, v.kind, v.model_hash, v.flags, v.pos, v.vel, v.age_ms
                    );
                }
                for p in pr.peds.iter().take(pc).filter(|p| p.active != 0 && p.net_id != 0) {
                    println!(
                        "     pop_ped #{} gen={} tier={} kind={} model={:#x} veh={} shared={} seat={} flags={:#x} age={}ms",
                        p.net_id,
                        p.entity_gen,
                        p.priority_tier,
                        p.kind,
                        p.model_hash,
                        p.veh_net_id,
                        p.flags & pop_pflag::PARENT_SHARED_VEH != 0,
                        p.seat,
                        p.flags,
                        p.age_ms
                    );
                }
            }
            if global_pop {
                if let Some(js) = read_global_sidecar_json(path) {
                    println!("   global_pop: {js}");
                } else {
                    println!("   global_pop: <none>");
                }
            }
        }
        if once {
            return Ok(());
        }
        std::thread::sleep(Duration::from_millis(500));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn remote_json_exports_on_foot_flags_kinematics_scenario_and_weapon_fields() {
        let mut slot = coop_ipc::RemotePlayerSlot {
            active: 1,
            player_id: 2,
            role: Protagonist::Secondary as u8,
            age_ms: 42,
            pos: [1.5, 2.5, 3.5],
            vel: [5.6, -0.25, 0.0],
            move_speed: 5.606,
            heading: 1.57,
            flags: pflag::SPRINT | pflag::SCENARIO,
            move_sub: coop_proto::mflag::IN_COVER,
            scenario_hash: 0x1234_abcd,
            weapon_hash: 0,
            shots: 0,
            health: 200,
            max_health: 200,
            tasks: coop_ipc::TaskSigSlot { len: 2, _pad0: 0, ids: [0x0152, 0x0154, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0] },
            ..coop_ipc::RemotePlayerSlot::default()
        };
        slot.name[..9].copy_from_slice(b"MatrixBot");
        let mut ranim = RemoteAnimSlot {
            active_peer: 1,
            valid: 1,
            player_id: 2,
            snap_flags: 0,
            active_len: 1,
            edge_len: 1,
            transit_ms: 48,
            epoch: 9,
            seq: 17,
            age_ms: 12,
            time_ms: 5_000,
            ..RemoteAnimSlot::default()
        };
        ranim.active[0] = AnimActionSlot {
            layer: 1,
            kind: 6,
            phase: 1,
            flags: 0x10,
            instance_id: 4,
            elapsed_ms: 350,
            param_hash: 0x1122_3344,
        };
        ranim.edges[0] = AnimActionSlot {
            layer: 3,
            kind: 12,
            phase: 2,
            flags: 0,
            instance_id: 7,
            elapsed_ms: 140,
            param_hash: 0,
        };
        let js = remote_json(&slot, Some(&ranim));
        assert!(js.contains(&format!("\"flags\":{}", pflag::SPRINT | pflag::SCENARIO)), "{js}");
        assert!(js.contains("\"vel\":[5.600,-0.250,0.000]"), "{js}");
        assert!(js.contains("\"move_speed\":5.606"), "{js}");
        assert!(js.contains("\"scenario_hash\":\"0x1234abcd\""), "{js}");
        assert!(js.contains("\"weapon_hash\":\"0x0\""), "{js}");
        assert!(js.contains("\"shots\":0"), "{js}");
        assert!(js.contains("\"age_ms\":42"), "{js}");
        assert!(js.contains(&format!("\"move_sub\":{}", coop_proto::mflag::IN_COVER)), "{js}");
        assert!(js.contains("\"tasks\":[338,340]"), "{js}");
        assert!(js.contains("\"anim\":{\"valid\":true,\"epoch\":9,\"seq\":17,\"age_ms\":12,\"transit_ms\":48"), "{js}");
        assert!(js.contains("\"param_hash\":\"0x11223344\""), "{js}");
        // Existing keys stay intact for backward compatibility.
        assert!(js.contains("\"paused\":false"), "{js}");
        assert!(js.contains("\"in_vehicle\":false"), "{js}");
        // Absent anim cleanly exports null (Fallback A).
        assert!(remote_json(&slot, None).contains("\"anim\":null"));
    }

    #[test]
    fn story_json_exports_option_b_fields_with_zero_balance_fields() {
        let snap = StorySnapshot {
            valid: 1,
            host_id: 1,
            phase: coop_ipc::StoryPhase::Active as u8,
            last_outcome: coop_ipc::StoryOutcome::None as u8,
            objective_active: 1,
            flags: coop_ipc::story_flag::HOST_CONNECTED,
            session_id: 4,
            mission_seq: 2,
            attempt_seq: 3,
            revision: 9,
            last_outcome_mission_seq: 0,
            last_outcome_attempt_seq: 0,
            objective_pos: [120.0, -45.5, 11.25],
            ..StorySnapshot::default()
        };
        let js = story_json(Some(&snap));
        assert!(js.contains("\"valid\":true"), "{js}");
        assert!(js.contains("\"host_id\":1"), "{js}");
        assert!(js.contains("\"phase\":\"Active\""), "{js}");
        assert!(js.contains("\"phase_code\":1"), "{js}");
        assert!(js.contains("\"session_id\":4"), "{js}");
        assert!(js.contains("\"mission_seq\":2"), "{js}");
        assert!(js.contains("\"attempt_seq\":3"), "{js}");
        assert!(js.contains("\"revision\":9"), "{js}");
        assert!(js.contains("\"retry_armed\":false"), "{js}");
        assert!(js.contains("\"host_connected\":true"), "{js}");
        assert!(js.contains("\"objective\":[120.000,-45.500,11.250]"), "{js}");
        assert!(js.contains("\"last_outcome\":\"None\""), "{js}");
        assert!(!js.contains("cash") && !js.contains("reward") && !js.contains("balance"), "{js}");
    }

    #[test]
    fn pop_entities_json_exports_per_id_fields_and_moving_parked_summary() {
        let mut rem = RemotePopSnapshot::boxed_default();
        rem.zone.veh_count = 2;
        rem.zone.ped_count = 1;
        rem.vehs[0] = PopVehSlot {
            active: 1,
            net_id: 10,
            entity_gen: 2,
            kind: PopVehKind::Police as u8,
            veh_kind: VehicleKind::Ground as u8,
            priority_tier: 0,
            flags: vflag::POLICE_UNIT | vflag::SIRENS,
            model_hash: 0xDEAD_BEEF,
            pos: [10.0, 20.0, 3.0],
            vel: [12.0, 0.0, 0.0],
            age_ms: 45,
            ..PopVehSlot::default()
        };
        rem.vehs[1] = PopVehSlot {
            active: 1,
            net_id: 11,
            entity_gen: 1,
            kind: PopVehKind::Ambient as u8,
            veh_kind: VehicleKind::Ground as u8,
            priority_tier: 2,
            flags: vflag::HANDBRAKE,
            model_hash: 0xCAFE_BABE,
            pos: [15.0, 25.0, 3.0],
            vel: [0.0; 3],
            age_ms: 120,
            ..PopVehSlot::default()
        };
        rem.peds[0] = PopPedSlot {
            active: 1,
            net_id: 77,
            entity_gen: 3,
            kind: PopPedKind::Police as u8,
            priority_tier: 0,
            flags: pop_pflag::IN_VEH | pop_pflag::PARENT_SHARED_VEH,
            model_hash: 0x1234,
            veh_net_id: 500,
            seat: -1,
            health: 200,
            weapon: 0x9999,
            age_ms: 30,
            ..PopPedSlot::default()
        };
        let js = pop_entities_json(None, Some(&rem));
        assert!(js.contains("\"remote_moving_vehs\":1"), "{js}");
        assert!(js.contains("\"remote_parked_vehs\":1"), "{js}");
        assert!(js.contains("\"remote_police_vehs\":1"), "{js}");
        assert!(js.contains("\"remote_police_peds\":1"), "{js}");
        assert!(js.contains("\"remote_shared_parent_peds\":1"), "{js}");
        assert!(js.contains("\"net_id\":10,\"entity_gen\":2,\"kind\":\"police\""), "{js}");
        assert!(js.contains("\"net_id\":77,\"entity_gen\":3,\"kind\":\"police\""), "{js}");
        assert!(js.contains("\"parent_shared\":true"), "{js}");
    }
}
