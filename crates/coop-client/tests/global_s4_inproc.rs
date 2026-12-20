//! Sync v3 / S4: in-process end-to-end tests of the global active directory (server) and the
//! client cache, through a seeded lossy link. Deterministic and fast (no sockets, no game):
//! - loss of unreliable pages/deltas with recovery through the cache's sync requests;
//! - reconnection (cache reset + directory re-attach) back to full parity;
//! - generation-fenced removals and id reuse;
//! - priorities under saturation (near entities reach the cache before far ones, every tier
//!   keeps being updated).
//!
//! The reliable lane (despawns, sync requests) is modelled as lossless-but-delayed by one
//! tick, as the real reliable channel retransmits.

use std::collections::BTreeMap;

use coop_client::global_cache::GlobalPopCache;
use coop_proto::global_pop::GlobalPopEntry;
use coop_proto::{PopPedKind, PopVehKind, ReliableMsg, UnreliableMsg, VehicleKind, pop_despawn_reason, vflag};
use coop_server::global_pop::GlobalPopDirectory;

struct Link {
    state: u64,
    loss: f64,
    sent: u64,
    dropped: u64,
}

impl Link {
    fn new(seed: u64, loss: f64) -> Self {
        // splitmix64 of the seed: distinct seeds give distinct, non-zero streams.
        let mut z = seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        Self { state: if z == 0 { 1 } else { z }, loss, sent: 0, dropped: 0 }
    }
    fn set_loss(&mut self, loss: f64) {
        self.loss = loss;
    }
    fn drop_next(&mut self) -> bool {
        let mut x = self.state;
        x ^= x >> 12;
        x ^= x << 25;
        x ^= x >> 27;
        self.state = x;
        let r = (x.wrapping_mul(0x2545_f491_4f6c_dd1d) >> 11) as f64 / (1u64 << 53) as f64;
        self.sent += 1;
        let d = r < self.loss;
        if d {
            self.dropped += 1;
        }
        d
    }
}

fn veh(id: u16, generation: u16, owner: u8, x: f32) -> GlobalPopEntry {
    GlobalPopEntry {
        net_id: id,
        entity_gen: generation,
        owner_id: owner,
        kind: PopVehKind::Ambient as u8,
        sub_kind: VehicleKind::Ground as u8,
        pop_type: 2,
        flags: vflag::ENGINE_ON,
        model_hash: 0xbeef_0000 + u64::from(id),
        veh_net_id: 0,
        pos: [x, 0.0, 5.0],
        heading: 0.0,
    }
}

fn ped(id: u16, generation: u16, owner: u8, x: f32) -> GlobalPopEntry {
    GlobalPopEntry {
        net_id: id,
        entity_gen: generation,
        owner_id: owner,
        kind: PopPedKind::Ambient as u8,
        sub_kind: 0,
        pop_type: 0,
        flags: 0,
        model_hash: 0xcafe_0000 + u64::from(id),
        veh_net_id: 0,
        pos: [x, 5.0, 5.0],
        heading: 0.0,
    }
}

/// One tick: server plans for `pid`, the link drops some unreliable messages, the cache applies
/// the rest; the cache's sync request (if any) reaches the server on the reliable lane.
fn pump(dir: &mut GlobalPopDirectory, cache: &mut GlobalPopCache, pid: u8, pos: [f32; 3], now: u64, link: &mut Link) {
    let out = dir.plan_peer_tick(pid, pos, [0.0; 3], false, now);
    for m in out.reliable_despawns {
        if let ReliableMsg::PopGlobalDespawn { sync_epoch, server_total_peds, server_total_vehs, peds, vehicles, .. } = m {
            cache.apply_despawn(sync_epoch, server_total_peds, server_total_vehs, &peds, &vehicles, now);
        }
    }
    for m in out.unreliable {
        if link.drop_next() {
            continue;
        }
        match m {
            UnreliableMsg::PopGlobalPage {
                sync_epoch,
                snapshot_seq,
                is_veh,
                page_idx,
                page_count,
                server_total_peds,
                server_total_vehs,
                entries,
            } => cache.apply_page(
                sync_epoch,
                snapshot_seq,
                is_veh,
                page_idx,
                page_count,
                server_total_peds,
                server_total_vehs,
                &entries,
                now,
            ),
            UnreliableMsg::PopGlobalDelta { sync_epoch, is_veh, server_total_peds, server_total_vehs, deltas } => {
                cache.apply_delta(sync_epoch, is_veh, server_total_peds, server_total_vehs, &deltas, now);
            }
            _ => {}
        }
    }
    if let Some(ReliableMsg::PopGlobalSyncReq { sync_epoch, snapshot_seq, full_resync, missing_ped_pages, missing_veh_pages }) =
        cache.poll_sync_req(now)
    {
        dir.handle_sync_req(pid, pos, sync_epoch, snapshot_seq, full_resync, &missing_ped_pages, &missing_veh_pages, now);
    }
}

/// Server-side truth `(generation, owner)` per id, kept by the test next to the directory.
type Truth = (BTreeMap<u16, (u16, u8)>, BTreeMap<u16, (u16, u8)>);

/// Parity of ids and generations with the directory, and of `(generation, owner)` with the
/// test's own truth when given.
fn parity_full(dir: &GlobalPopDirectory, cache: &GlobalPopCache, truth: Option<&Truth>) -> (bool, usize, usize) {
    let want_p = dir.ped_ids_and_gens();
    let want_v = dir.veh_ids_and_gens();
    let got_p: BTreeMap<u16, u16> = cache.peds().iter().map(|(&k, e)| (k, e.entry.entity_gen)).collect();
    let got_v: BTreeMap<u16, u16> = cache.vehs().iter().map(|(&k, e)| (k, e.entry.entity_gen)).collect();
    let mut ok = want_p == got_p && want_v == got_v;
    if let Some((tp, tv)) = truth {
        let own_p: BTreeMap<u16, (u16, u8)> = cache.peds().iter().map(|(&k, e)| (k, (e.entry.entity_gen, e.entry.owner_id))).collect();
        let own_v: BTreeMap<u16, (u16, u8)> = cache.vehs().iter().map(|(&k, e)| (k, (e.entry.entity_gen, e.entry.owner_id))).collect();
        ok = ok && &own_p == tp && &own_v == tv;
    }
    (ok, got_p.len(), got_v.len())
}

fn parity(dir: &GlobalPopDirectory, cache: &GlobalPopCache) -> (bool, usize, usize) {
    parity_full(dir, cache, None)
}

fn populate(dir: &mut GlobalPopDirectory, peds: u16, vehs: u16, now: u64) {
    for i in 0..peds {
        dir.upsert_ped(ped(i + 1, 1, 2, f32::from(i) * 3.0), 1.0, false, now);
    }
    for i in 0..vehs {
        dir.upsert_veh(veh(i + 1, 1, 2, f32::from(i) * 3.0), 8.0, false, now);
    }
}

/// Ticks until parity or `max_ms`; returns the time parity was reached.
fn run_until_parity(
    dir: &mut GlobalPopDirectory,
    cache: &mut GlobalPopCache,
    pid: u8,
    pos: [f32; 3],
    start: u64,
    max_ms: u64,
    link: &mut Link,
) -> Option<u64> {
    let mut now = start;
    while now <= start + max_ms {
        pump(dir, cache, pid, pos, now, link);
        if parity(dir, cache).0 {
            return Some(now);
        }
        now += 33;
    }
    None
}

#[test]
fn loss_recovers_full_parity_through_sync_requests_across_seeds() {
    for (loss, seeds, max_ms) in [(0.10, 20u64, 30_000u64), (0.30, 5, 60_000)] {
        let mut worst = 0u64;
        let mut dropped = 0u64;
        for seed in 1..=seeds {
            let mut dir = GlobalPopDirectory::new(1);
            populate(&mut dir, 400, 500, 1_000);
            let mut cache = GlobalPopCache::default();
            cache.on_connected(1_000);
            dir.attach_recipient(1, [0.0; 3], 1_000);
            let mut link = Link::new(seed * 7919, loss);
            let t = run_until_parity(&mut dir, &mut cache, 1, [0.0; 3], 1_000, max_ms, &mut link)
                .unwrap_or_else(|| panic!("loss {loss} seed {seed}: no parity in {max_ms} ms: {:?}", parity(&dir, &cache)));
            worst = worst.max(t - 1_000);
            dropped += link.dropped;
        }
        eprintln!("s4 loss {:.0} %: {seeds} seeds, all reached parity, worst {worst} ms, {dropped} datagrams dropped", loss * 100.0);
        assert!(dropped > 0);
    }
}

#[test]
fn reconnection_resets_and_reaches_parity_again_including_changes_while_away() {
    let mut dir = GlobalPopDirectory::new(1);
    populate(&mut dir, 200, 300, 1_000);
    let mut cache = GlobalPopCache::default();
    cache.on_connected(1_000);
    dir.attach_recipient(1, [0.0; 3], 1_000);
    let mut link = Link::new(3, 0.02);
    let t1 = run_until_parity(&mut dir, &mut cache, 1, [0.0; 3], 1_000, 20_000, &mut link).expect("first parity");

    // Disconnect: while away, entities die, an id is reused with a new generation, others are born.
    dir.detach_recipient(1);
    for id in 1..=20u16 {
        assert!(dir.remove_veh(id, pop_despawn_reason::EXPLICIT_OWNER));
    }
    dir.upsert_veh(veh(5, 2, 2, 999.0), 8.0, false, t1 + 100); // id 5 reused, generation 2
    for id in 601..=640u16 {
        dir.upsert_ped(ped(id, 1, 3, 50.0), 1.0, false, t1 + 100);
    }

    // Reconnect.
    cache.reset();
    cache.on_connected(t1 + 5_000);
    dir.attach_recipient(1, [0.0; 3], t1 + 5_000);
    let t2 = run_until_parity(&mut dir, &mut cache, 1, [0.0; 3], t1 + 5_000, 20_000, &mut link)
        .unwrap_or_else(|| panic!("no parity after reconnect: {:?}", parity(&dir, &cache)));
    eprintln!("s4 reconnect: first parity {} ms, parity again {} ms after reconnect", t1 - 1_000, t2 - (t1 + 5_000));
    assert!(t2 > t1);
    assert_eq!(cache.vehs().get(&5).map(|e| e.entry.entity_gen), Some(2), "reused id carries the new generation");
    assert!(cache.vehs().get(&6).is_none(), "removed while away stays removed");
    assert!(cache.peds().contains_key(&640), "born while away is present");
}

/// Delivers one planned tick, but HOLDS the reliable despawns instead of applying them.
fn pump_holding_despawns(
    dir: &mut GlobalPopDirectory,
    cache: &mut GlobalPopCache,
    pid: u8,
    now: u64,
    held: &mut Vec<ReliableMsg>,
) {
    let out = dir.plan_peer_tick(pid, [0.0; 3], [0.0; 3], false, now);
    held.extend(out.reliable_despawns);
    for m in out.unreliable {
        if let UnreliableMsg::PopGlobalPage {
            sync_epoch,
            snapshot_seq,
            is_veh,
            page_idx,
            page_count,
            server_total_peds,
            server_total_vehs,
            entries,
        } = m
        {
            cache.apply_page(sync_epoch, snapshot_seq, is_veh, page_idx, page_count, server_total_peds, server_total_vehs, &entries, now);
        }
    }
}

#[test]
fn late_despawn_of_the_old_life_after_the_new_life_arrived_is_ignored() {
    let mut dir = GlobalPopDirectory::new(1);
    populate(&mut dir, 10, 30, 1_000);
    let mut cache = GlobalPopCache::default();
    cache.on_connected(1_000);
    dir.attach_recipient(1, [0.0; 3], 1_000);
    let mut link = Link::new(11, 0.0);
    let t = run_until_parity(&mut dir, &mut cache, 1, [0.0; 3], 1_000, 10_000, &mut link).expect("parity");
    assert_eq!(cache.vehs().get(&7).map(|e| e.entry.entity_gen), Some(1));

    // Remove id 7 (generation 1) and reuse it at once (generation 2). The despawn of the old life
    // is held back; the birth of the new life is delivered first.
    assert!(dir.remove_veh(7, pop_despawn_reason::EXPLICIT_OWNER));
    dir.upsert_veh(veh(7, 2, 2, 12.0), 8.0, false, t + 10);
    let mut held = Vec::new();
    let mut now = t + 33;
    while now < t + 5_000 && cache.vehs().get(&7).map(|e| e.entry.entity_gen) != Some(2) {
        pump_holding_despawns(&mut dir, &mut cache, 1, now, &mut held);
        now += 33;
    }
    // Intermediate assertion: the new life is in the cache and the old despawn is still pending.
    assert_eq!(cache.vehs().get(&7).map(|e| e.entry.entity_gen), Some(2), "new life delivered first");
    let held_old = held.iter().any(|m| matches!(m, ReliableMsg::PopGlobalDespawn { vehicles, .. } if vehicles.contains(&(7, 1))));
    assert!(held_old, "the old-generation despawn must be among the held frames: {held:?}");

    // Now deliver the late despawn explicitly.
    for m in held {
        if let ReliableMsg::PopGlobalDespawn { sync_epoch, server_total_peds, server_total_vehs, peds, vehicles, .. } = m {
            cache.apply_despawn(sync_epoch, server_total_peds, server_total_vehs, &peds, &vehicles, now);
        }
    }
    assert_eq!(cache.vehs().get(&7).map(|e| e.entry.entity_gen), Some(2), "late (7, gen 1) despawn must not delete the new life");
    assert!(run_until_parity(&mut dir, &mut cache, 1, [0.0; 3], now + 33, 5_000, &mut link).is_some());
}

#[test]
fn owner_reassignment_without_generation_change_converges_under_loss() {
    let mut dir = GlobalPopDirectory::new(1);
    let mut truth: Truth = (BTreeMap::new(), BTreeMap::new());
    for i in 1..=200u16 {
        dir.upsert_veh(veh(i, 1, 2, f32::from(i) * 4.0), 8.0, false, 1_000);
        truth.1.insert(i, (1, 2));
    }
    for i in 1..=100u16 {
        dir.upsert_ped(ped(i, 1, 2, f32::from(i) * 4.0), 1.0, false, 1_000);
        truth.0.insert(i, (1, 2));
    }
    let mut cache = GlobalPopCache::default();
    cache.on_connected(1_000);
    dir.attach_recipient(1, [0.0; 3], 1_000);
    let mut link = Link::new(17, 0.10);
    let mut now = 1_000;
    while !parity_full(&dir, &cache, Some(&truth)).0 {
        pump(&mut dir, &mut cache, 1, [0.0; 3], now, &mut link);
        now += 33;
        assert!(now < 31_000, "no initial parity: {:?}", parity_full(&dir, &cache, Some(&truth)));
    }
    // Hand 60 vehicles (near and far) and 30 peds to owner 3, same generation.
    let start = now;
    for i in (1..=200u16).step_by(3).take(60) {
        dir.upsert_veh(veh(i, 1, 3, f32::from(i) * 4.0), 8.0, false, now);
        truth.1.insert(i, (1, 3));
    }
    for i in (1..=100u16).step_by(3).take(30) {
        dir.upsert_ped(ped(i, 1, 3, f32::from(i) * 4.0), 1.0, false, now);
        truth.0.insert(i, (1, 3));
    }
    assert!(!parity_full(&dir, &cache, Some(&truth)).0, "the cache must not know the new owners yet");
    while !parity_full(&dir, &cache, Some(&truth)).0 {
        now += 33;
        pump(&mut dir, &mut cache, 1, [0.0; 3], now, &mut link);
        assert!(now < start + 60_000, "owners did not converge in 60 s: {:?}", parity_full(&dir, &cache, Some(&truth)));
    }
    eprintln!("s4 owner reassignment: converged {} ms after the handover (10 % loss)", now - start);
}

#[test]
fn saturation_serves_near_before_far_and_no_tier_starves() {
    // 1,500 vehicles spread to 3 km plus 800 peds; a recipient at the origin. Ids grow with
    // distance REVERSED (id 1 is the farthest) so id order cannot pass for distance order.
    let mut dir = GlobalPopDirectory::new(1);
    let x_of = |id: u16| f32::from(1_500 - id) * 2.0;
    for id in 1..=1_500u16 {
        dir.upsert_veh(veh(id, 1, 2, x_of(id)), 8.0, false, 1_000);
    }
    for i in 0..800u16 {
        dir.upsert_ped(ped(i + 1, 1, 2, f32::from(i) * 3.5), 1.0, false, 1_000);
    }
    let mut cache = GlobalPopCache::default();
    cache.on_connected(1_000);
    dir.attach_recipient(1, [0.0; 3], 1_000);
    let mut link = Link::new(5, 0.05);
    // Catch-up order: when do the nearest and the farthest vehicle first reach the cache?
    let mut seen: BTreeMap<u16, u64> = BTreeMap::new();
    let mut now = 1_000;
    let t = loop {
        pump(&mut dir, &mut cache, 1, [0.0; 3], now, &mut link);
        for id in [1u16, 750, 1_500] {
            if !seen.contains_key(&id) && cache.vehs().contains_key(&id) {
                seen.insert(id, now - 1_000);
            }
        }
        if parity(&dir, &cache).0 {
            break now;
        }
        assert!(now < 61_000, "no parity under saturation: {:?}", parity(&dir, &cache));
        now += 33;
    };
    eprintln!("s4 saturation: parity after {} ms; first seen during catch-up (ms): {seen:?}", t - 1_000);

    // Steady state: move every vehicle and check each LOD tier keeps receiving updates.
    let moved: Vec<u16> = vec![1_500, 1_476, 1_400, 1_000, 100]; // 0 m, 48 m, 200 m, 1,000 m, 2,800 m
    for &id in &moved {
        dir.upsert_veh(veh(id, 1, 2, x_of(id) + 30.0), 8.0, false, t + 50);
    }
    let mut now = t + 66;
    let deadline = t + 30_000;
    let mut first_update: BTreeMap<u16, u64> = BTreeMap::new();
    while now <= deadline && first_update.len() < moved.len() {
        pump(&mut dir, &mut cache, 1, [0.0; 3], now, &mut link);
        for &id in &moved {
            let want = x_of(id) + 30.0;
            if !first_update.contains_key(&id)
                && cache.vehs().get(&id).is_some_and(|e| (e.entry.pos[0] - want).abs() < 2.5)
            {
                first_update.insert(id, now - t);
            }
        }
        now += 33;
    }
    eprintln!("s4 saturation: first steady update after a move (ms): {first_update:?}");
    assert_eq!(first_update.len(), moved.len(), "every tier must be updated within 30 s: {first_update:?}");
    // Near before far (tier cadence 10 Hz .. 0.2 Hz): the nearest update arrives no later than the farthest.
    assert!(first_update[&1_500] <= first_update[&100], "{first_update:?}");
    assert!(first_update[&1_500] <= 2_000, "near entity updated slowly: {first_update:?}");
}

/// Time (ms) until the cache shows `new_owner` for every handed-over vehicle, or `None` after 30 s.
/// `n` vehicles spread over 0..1.2 km; every third one changes owner, generation unchanged.
fn owner_convergence_ms(loss: f64, seed: u64, new_owner: u8) -> Option<u64> {
    let mut dir = GlobalPopDirectory::new(1);
    for i in 1..=150u16 {
        dir.upsert_veh(veh(i, 1, 2, f32::from(i) * 8.0), 0.0, false, 1_000);
    }
    let mut cache = GlobalPopCache::default();
    cache.on_connected(1_000);
    dir.attach_recipient(1, [0.0; 3], 1_000);
    let mut lossless = Link::new(seed, 0.0);
    let t = run_until_parity(&mut dir, &mut cache, 1, [0.0; 3], 1_000, 20_000, &mut lossless)?;
    let handed: Vec<u16> = (1..=150u16).step_by(3).collect();
    for &i in &handed {
        dir.upsert_veh(veh(i, 1, new_owner, f32::from(i) * 8.0), 0.0, false, t);
    }
    let mut link = Link::new(seed, loss);
    let mut now = t;
    while now <= t + 30_000 {
        now += 33;
        pump(&mut dir, &mut cache, 1, [0.0; 3], now, &mut link);
        if handed.iter().all(|i| cache.vehs().get(i).is_some_and(|e| e.entry.owner_id == new_owner)) {
            return Some(now - t);
        }
    }
    None
}

#[test]
fn owner_edge_reaches_observer_and_new_owner_quickly_with_and_without_loss() {
    // Before the bounded identity re-sends (RC5 directory), 10 % loss gave 20,064 ms for an
    // observer and no convergence within 30 s for a recipient acquiring the entity.
    for (label, loss, owner, limit_ms) in [
        ("observer, no loss", 0.0, 3u8, 100u64),
        ("new owner, no loss", 0.0, 1, 100),
        ("observer, 10 % loss", 0.10, 3, 1_500),
        ("new owner, 10 % loss", 0.10, 1, 1_500),
    ] {
        let times: Vec<u64> = (1..=30u64)
            .map(|s| owner_convergence_ms(loss, s * 31, owner).unwrap_or_else(|| panic!("[{label}] seed {s}: no convergence in 30 s")))
            .collect();
        let worst = *times.iter().max().expect("seeds");
        eprintln!("s4 owner edge [{label}]: worst {worst} ms over 30 seeds");
        assert!(worst <= limit_ms, "[{label}] worst {worst} ms > {limit_ms} ms");
    }
}

#[test]
fn identity_resends_are_bounded_in_bytes() {
    let mut dir = GlobalPopDirectory::new(1);
    for i in 1..=300u16 {
        dir.upsert_veh(veh(i, 1, 2, f32::from(i) * 8.0), 0.0, false, 1_000);
    }
    let mut cache = GlobalPopCache::default();
    cache.on_connected(1_000);
    dir.attach_recipient(1, [0.0; 3], 1_000);
    let mut link = Link::new(1, 0.0);
    let t = run_until_parity(&mut dir, &mut cache, 1, [0.0; 3], 1_000, 20_000, &mut link).expect("parity");
    // Quiet baseline over 3 s.
    let b0 = dir.recipient_tx_bytes(1);
    for k in 1..=90u64 {
        pump(&mut dir, &mut cache, 1, [0.0; 3], t + k * 33, &mut link);
    }
    let quiet = dir.recipient_tx_bytes(1) - b0;
    // Hand over 100 vehicles, then 3 s of ticks.
    let t2 = t + 90 * 33;
    for i in (1..=300u16).step_by(3) {
        dir.upsert_veh(veh(i, 1, 3, f32::from(i) * 8.0), 0.0, false, t2);
    }
    let b1 = dir.recipient_tx_bytes(1);
    for k in 1..=90u64 {
        pump(&mut dir, &mut cache, 1, [0.0; 3], t2 + k * 33, &mut link);
    }
    let handover = dir.recipient_tx_bytes(1) - b1;
    eprintln!("s4 identity resend bytes: quiet 3 s = {quiet} B, 100-vehicle handover 3 s = {handover} B");
    // One birth page per 26 entities: 4 pages x 3 sends ~ 12 pages ~ 12 KB at most, plus the quiet traffic.
    assert!(handover <= quiet + 14_000, "handover cost {handover} B (quiet {quiet} B)");
}

/// Hands `ids` over to `new_owner` and returns the ms until the cache shows it for all of them.
/// `drop_ms` = a total blackout of unreliable messages right after the handover.
fn handover_ms(seed: u64, new_owner: u8, ids: &[u16], total: u16, drop_ms: u64, loss_after: f64, max_ms: u64) -> Option<u64> {
    let mut dir = GlobalPopDirectory::new(1);
    for i in 1..=total {
        dir.upsert_veh(veh(i, 1, 2, f32::from(i) * 2.0), 0.0, false, 1_000);
    }
    let mut cache = GlobalPopCache::default();
    cache.on_connected(1_000);
    dir.attach_recipient(1, [0.0; 3], 1_000);
    let mut link = Link::new(seed, 0.0);
    let t = run_until_parity(&mut dir, &mut cache, 1, [0.0; 3], 1_000, 30_000, &mut link)?;
    for &i in ids {
        dir.upsert_veh(veh(i, 1, new_owner, f32::from(i) * 2.0), 0.0, false, t);
    }
    let mut now = t;
    link.set_loss(1.0);
    while now <= t + max_ms {
        now += 33;
        if now >= t + drop_ms {
            link.set_loss(loss_after);
        }
        pump(&mut dir, &mut cache, 1, [0.0; 3], now, &mut link);
        if ids.iter().all(|i| cache.vehs().get(i).is_some_and(|e| e.entry.owner_id == new_owner)) {
            return Some(now - t);
        }
    }
    None
}

#[test]
fn new_owner_recovers_after_a_blackout_longer_than_the_quick_repeats() {
    // A 1.5 s blackout swallows the first page and both quick repeats (at +400 and +800 ms).
    let ids: Vec<u16> = (1..=60u16).collect();
    for seed in 1..=20u64 {
        let new_owner = handover_ms(seed, 1, &ids, 120, 1_500, 0.10, 90_000)
            .unwrap_or_else(|| panic!("seed {seed}: new owner never learned after a 1.5 s blackout"));
        let observer = handover_ms(seed, 3, &ids, 120, 1_500, 0.10, 90_000);
        eprintln!("s4 blackout 1.5 s seed {seed}: new owner {new_owner} ms, observer {observer:?} ms");
        // Refreshes at +2, +7, +17 s after the handover: under 10 % loss the first three cover it.
        assert!(new_owner <= 18_000, "new owner should recover within the first three spaced refreshes, got {new_owner} ms");
    }
}

#[test]
fn saturated_budget_does_not_merge_or_lose_identity_repeats() {
    // 1,200 simultaneous handovers to this recipient: far more birth pages than one tick or the
    // steady budget allows, under 10 % loss. Every id must converge.
    let ids: Vec<u16> = (1..=1_200u16).collect();
    let ms = handover_ms(7, 1, &ids, 1_200, 0, 0.10, 120_000).expect("all 1,200 handovers must converge");
    eprintln!("s4 saturated identity changes: 1,200 ids converged in {ms} ms");
}

#[test]
fn late_old_identity_page_is_repaired_by_the_owner_refresh() {
    let mut dir = GlobalPopDirectory::new(1);
    for i in 1..=30u16 {
        dir.upsert_veh(veh(i, 1, 2, f32::from(i) * 2.0), 0.0, false, 1_000);
    }
    let mut cache = GlobalPopCache::default();
    cache.on_connected(1_000);
    dir.attach_recipient(1, [0.0; 3], 1_000);
    let mut link = Link::new(5, 0.0);
    let t = run_until_parity(&mut dir, &mut cache, 1, [0.0; 3], 1_000, 10_000, &mut link).expect("parity");
    // An old identity page (owner 2) is captured, then ownership moves to this recipient.
    let old_page = UnreliableMsg::PopGlobalPage {
        sync_epoch: dir.sync_epoch(),
        snapshot_seq: 0,
        is_veh: true,
        page_idx: 0,
        page_count: 1,
        server_total_peds: 0,
        server_total_vehs: 30,
        entries: vec![veh(9, 1, 2, 18.0)],
    };
    dir.upsert_veh(veh(9, 1, 1, 18.0), 0.0, false, t);
    let mut now = t;
    while cache.vehs().get(&9).map(|e| e.entry.owner_id) != Some(1) {
        now += 33;
        pump(&mut dir, &mut cache, 1, [0.0; 3], now, &mut link);
        assert!(now < t + 2_000, "new owner page not applied");
    }
    // The reordered old page arrives late and regresses the cache (no wire-level order for births).
    if let UnreliableMsg::PopGlobalPage { sync_epoch, snapshot_seq, is_veh, page_idx, page_count, server_total_peds, server_total_vehs, entries } = old_page {
        cache.apply_page(sync_epoch, snapshot_seq, is_veh, page_idx, page_count, server_total_peds, server_total_vehs, &entries, now);
    }
    let regressed = cache.vehs().get(&9).map(|e| e.entry.owner_id) == Some(2);
    // The spaced owner refresh must repair it.
    let t_old = now;
    while cache.vehs().get(&9).map(|e| e.entry.owner_id) != Some(1) {
        now += 33;
        pump(&mut dir, &mut cache, 1, [0.0; 3], now, &mut link);
        assert!(now < t_old + 45_000, "late old page never repaired");
    }
    eprintln!("s4 late old page: regressed={regressed}, repaired {} ms later", now - t_old);
}

/// Sync v3 / S10: 2,400 active entities spread over ~4 km, four recipients at different places,
/// 5 % loss, entities moving every tick. Directory = server records; cache = each client's copy;
/// physical presence (what a game materializes) is not simulated here.
#[test]
fn s10_scale_2400_entities_four_recipients_parity_cost_and_no_far_starvation() {
    use std::time::Instant;
    let mut dir = GlobalPopDirectory::new(1);
    let n_peds = 1_200u16;
    let n_vehs = 1_200u16;
    let place = |i: u16| -> f32 { f32::from(i % 400) * 10.0 }; // 0..4 km along x
    for i in 1..=n_peds {
        dir.upsert_ped(ped(i, 1, 2 + (i % 3) as u8, place(i)), 1.0, false, 1_000);
    }
    for i in 1..=n_vehs {
        dir.upsert_veh(veh(i, 1, 2 + (i % 3) as u8, place(i)), 8.0, false, 1_000);
    }
    assert_eq!(dir.total_entities(), 2_400);
    let recipients: [(u8, [f32; 3]); 4] = [(1, [0.0; 3]), (5, [1_300.0, 0.0, 0.0]), (6, [2_600.0, 0.0, 0.0]), (7, [3_900.0, 0.0, 0.0])];
    let mut caches: Vec<GlobalPopCache> = (0..4).map(|_| GlobalPopCache::default()).collect();
    let mut links: Vec<Link> = (0..4).map(|k| Link::new(100 + k, 0.05)).collect();
    for (k, (pid, pos)) in recipients.iter().enumerate() {
        caches[k].on_connected(1_000);
        dir.attach_recipient(*pid, *pos, 1_000);
    }
    let mut parity_at: [Option<u64>; 4] = [None; 4];
    let mut tick_cpu_us: Vec<u128> = Vec::new();
    let mut now = 1_000u64;
    let mut tick = 0u64;
    let offset = |tick: u64| (tick / 3 % 40) as f32 * 0.5; // advances 0.5 m every 3 ticks, wraps at 20 m
    while now < 61_000 {
        // Every 3rd tick, 1 in 10 vehicles moves (traffic), with the same generation and owner.
        if tick.is_multiple_of(3) {
            for i in (1..=n_vehs).step_by(10) {
                dir.upsert_veh(veh(i, 1, 2 + (i % 3) as u8, place(i) + offset(tick)), 8.0, false, now);
            }
        }
        tick += 1;
        let t0 = Instant::now();
        for (k, (pid, pos)) in recipients.iter().enumerate() {
            pump(&mut dir, &mut caches[k], *pid, *pos, now, &mut links[k]);
        }
        tick_cpu_us.push(t0.elapsed().as_micros());
        for k in 0..4 {
            if parity_at[k].is_none() && parity(&dir, &caches[k]).0 {
                parity_at[k] = Some(now - 1_000);
            }
        }
        now += 33;
    }
    let bytes: Vec<u64> = recipients.iter().map(|(pid, _)| dir.recipient_tx_bytes(*pid)).collect();
    tick_cpu_us.sort_unstable();
    let p50 = tick_cpu_us[tick_cpu_us.len() / 2];
    let p99 = tick_cpu_us[tick_cpu_us.len() * 99 / 100];
    let cache_bytes = caches[0].peds().len() * std::mem::size_of::<coop_client::global_cache::CachedGlobalEntity>()
        + caches[0].vehs().len() * std::mem::size_of::<coop_client::global_cache::CachedGlobalEntity>();
    eprintln!(
        "s10 scale: 2,400 entities, 4 recipients, 5 % loss, 60 s: parity at {parity_at:?} ms; tx bytes per recipient {bytes:?} (avg {:.1} KB/s); server plan + client apply per tick p50 {p50} us p99 {p99} us ({} build, 4 recipients); cache payload ~{} KB per client",
        bytes.iter().sum::<u64>() as f64 / 4.0 / 60.0 / 1024.0,
        if cfg!(debug_assertions) { "debug" } else { "release" },
        cache_bytes / 1024
    );
    for (k, p) in parity_at.iter().enumerate() {
        assert!(p.is_some_and(|t| t <= 20_000), "recipient {k} parity: {parity_at:?}");
    }
    // Every recipient holds every entity (directory parity), wherever it stands.
    for c in &caches {
        assert_eq!(c.peds().len() + c.vehs().len(), 2_400);
    }
    // No far starvation: the farthest moving vehicle from recipient 1 (~3.99 km) was updated.
    let far_id = (1..=n_vehs).step_by(10).max_by(|a, b| place(*a).total_cmp(&place(*b))).expect("ids");
    let want = dir.veh_ids_and_gens();
    assert!(want.contains_key(&far_id));
    let got_x = caches[0].vehs().get(&far_id).map(|e| e.entry.pos[0]).expect("far vehicle cached");
    let near_id = (1..=n_vehs).step_by(10).min_by(|a, b| place(*a).total_cmp(&place(*b))).expect("ids");
    let near_x = caches[0].vehs().get(&near_id).map(|e| e.entry.pos[0]).expect("near vehicle cached");
    let truth_off = offset(tick - 1);
    eprintln!(
        "s10 freshness at the end: near offset seen {:.1} m, far offset seen {:.1} m, truth {truth_off:.1} m (moves 0..19.5 m)",
        near_x - place(near_id),
        got_x - place(far_id)
    );
    // The far vehicle (~3.99 km) must have received at least one update after it started moving.
    assert!(got_x - place(far_id) > 0.0, "far vehicle never updated: {got_x} vs {}", place(far_id));
    assert!((near_x - place(near_id) - truth_off).abs() <= 2.0, "near vehicle must be current");
}

/// Sync v3 / S11: soak. One recipient through phases of 0 %, 10 % and 30 % loss with jitter
/// (reordering of unreliable messages up to `jitter_ms`), 5 s blackouts, a reconnection per cycle,
/// and constant churn (births, deaths, id reuse with a new generation, owner changes). After every
/// phase the cache must return to full `(id, generation, owner)` parity. Simulated minutes default
/// to 6 (`S11_SOAK_MIN` to change); reports simulated vs real duration.
#[test]
fn s11_soak_loss_jitter_cuts_reconnect_and_churn() {
    use std::collections::BTreeMap as Map;
    use std::time::Instant;
    let minutes: u64 = std::env::var("S11_SOAK_MIN").ok().and_then(|v| v.parse().ok()).unwrap_or(6);
    let start_wall = Instant::now();
    let mut dir = GlobalPopDirectory::new(1);
    let mut truth: Truth = (Map::new(), Map::new());
    let mut gens: Map<u16, u16> = Map::new();
    for i in 1..=300u16 {
        dir.upsert_veh(veh(i, 1, 2, f32::from(i) * 5.0), 8.0, false, 1_000);
        truth.1.insert(i, (1, 2));
        gens.insert(i, 1);
    }
    for i in 1..=200u16 {
        dir.upsert_ped(ped(i, 1, 2, f32::from(i) * 5.0), 1.0, false, 1_000);
        truth.0.insert(i, (1, 2));
    }
    let mut cache = GlobalPopCache::default();
    cache.on_connected(1_000);
    dir.attach_recipient(1, [0.0; 3], 1_000);
    let mut link = Link::new(4242, 0.0);
    let mut rng = Link::new(77, 0.0);
    let mut queue: Vec<(u64, UnreliableMsg)> = Vec::new();
    let phases: [(f64, u64); 3] = [(0.0, 20), (0.10, 60), (0.30, 120)]; // (loss, jitter ms)
    let mut now = 1_000u64;
    let mut recoveries: Vec<(String, u64)> = Vec::new();
    let mut churn = 0u32;
    let end = 1_000 + minutes * 60_000;
    let mut phase_idx = 0usize;
    while now < end {
        let (loss, jitter) = phases[phase_idx % 3];
        let phase_end = (now + 60_000).min(end);
        link.set_loss(loss);
        let blackout = (now + 20_000, now + 25_000);
        let mut churn_tick = 0u64;
        while now < phase_end {
            // Churn every 500 ms: one death, one id reuse, one owner change, one birth.
            if churn_tick.is_multiple_of(15) {
                churn += 1;
                let v = 1 + (churn % 300) as u16;
                let g = gens[&v].wrapping_add(1).max(1);
                gens.insert(v, g);
                dir.upsert_veh(veh(v, g, 3, f32::from(v) * 5.0), 8.0, false, now);
                truth.1.insert(v, (g, 3));
                let o = 1 + ((churn * 7) % 300) as u16;
                let (og, oo) = truth.1[&o];
                let new_owner = if oo == 2 { 4 } else { 2 };
                dir.upsert_veh(veh(o, og, new_owner, f32::from(o) * 5.0), 8.0, false, now);
                truth.1.insert(o, (og, new_owner));
                let p = 1 + ((churn * 13) % 200) as u16;
                if truth.0.remove(&p).is_some() {
                    dir.remove_ped(p, coop_proto::pop_despawn_reason::EXPLICIT_OWNER);
                } else {
                    dir.upsert_ped(ped(p, 1, 2, f32::from(p) * 5.0), 1.0, false, now);
                    truth.0.insert(p, (1, 2));
                }
            }
            churn_tick += 1;
            let out = dir.plan_peer_tick(1, [0.0; 3], [0.0; 3], false, now);
            let dark = now >= blackout.0 && now < blackout.1;
            for m in out.reliable_despawns {
                if let ReliableMsg::PopGlobalDespawn { sync_epoch, server_total_peds, server_total_vehs, peds, vehicles, .. } = m {
                    cache.apply_despawn(sync_epoch, server_total_peds, server_total_vehs, &peds, &vehicles, now);
                }
            }
            for m in out.unreliable {
                if dark || link.drop_next() {
                    continue;
                }
                rng.set_loss(0.0);
                let _ = rng.drop_next();
                let delay = rng.state % (jitter + 1);
                queue.push((now + delay, m));
            }
            queue.sort_by_key(|(t, _)| *t);
            while queue.first().is_some_and(|(t, _)| *t <= now) {
                let (_, m) = queue.remove(0);
                match m {
                    UnreliableMsg::PopGlobalPage { sync_epoch, snapshot_seq, is_veh, page_idx, page_count, server_total_peds, server_total_vehs, entries } => {
                        cache.apply_page(sync_epoch, snapshot_seq, is_veh, page_idx, page_count, server_total_peds, server_total_vehs, &entries, now);
                    }
                    UnreliableMsg::PopGlobalDelta { sync_epoch, is_veh, server_total_peds, server_total_vehs, deltas } => {
                        cache.apply_delta(sync_epoch, is_veh, server_total_peds, server_total_vehs, &deltas, now);
                    }
                    _ => {}
                }
            }
            if !dark
                && let Some(ReliableMsg::PopGlobalSyncReq { sync_epoch, snapshot_seq, full_resync, missing_ped_pages, missing_veh_pages }) =
                    cache.poll_sync_req(now)
            {
                dir.handle_sync_req(1, [0.0; 3], sync_epoch, snapshot_seq, full_resync, &missing_ped_pages, &missing_veh_pages, now);
            }
            now += 33;
        }
        // Reconnect at the end of every third phase.
        if phase_idx % 3 == 2 {
            cache.reset();
            cache.on_connected(now);
            dir.detach_recipient(1);
            dir.attach_recipient(1, [0.0; 3], now);
            queue.clear();
        }
        // Recovery window: churn stops, link at 10 % loss, until parity (or 60 s).
        link.set_loss(0.10);
        let t0 = now;
        loop {
            pump(&mut dir, &mut cache, 1, [0.0; 3], now, &mut link);
            now += 33;
            if parity_full(&dir, &cache, Some(&truth)).0 {
                break;
            }
            assert!(now - t0 < 60_000, "phase {phase_idx} (loss {loss}, jitter {jitter} ms) never recovered: {:?}", parity_full(&dir, &cache, Some(&truth)));
        }
        recoveries.push((format!("loss {:.0}% jitter {jitter}ms{}", loss * 100.0, if phase_idx % 3 == 2 { " +reconnect" } else { "" }), now - t0));
        phase_idx += 1;
    }
    let wall = start_wall.elapsed();
    let worst = recoveries.iter().map(|r| r.1).max().unwrap_or(0);
    eprintln!(
        "s11 soak: simulated {:.1} min, real {:.2} s ({} build), {} phases, churn events {churn}, worst recovery {worst} ms; recoveries {recoveries:?}",
        (now - 1_000) as f64 / 60_000.0,
        wall.as_secs_f64(),
        if cfg!(debug_assertions) { "debug" } else { "release" },
        recoveries.len()
    );
    assert!(recoveries.len() >= 3);
}

/// Pulido soak: four recipients, 2,400 entities, churn (owner changes, id reuse, births/deaths,
/// motion), phases of 0/10/30 % loss with 20/60/120 ms reordering jitter, a 600 ms burst per phase and
/// a reconnection of recipient 4 per cycle. Run twice on identical traffic: `ordered = false` (control:
/// cache ignores packet order) and `ordered = true` (the client's packet-ordered cache). Reports parity
/// recovery, position error and age p95 by distance band, bytes and CPU.
fn pulido_soak(ordered: bool, minutes: u64) -> (Vec<u64>, [f64; 3], [f64; 3], f64, u128, u64) {
    use std::collections::BTreeMap as Map;
    use std::time::Instant;
    let mut dir = GlobalPopDirectory::new(1);
    let place = |i: u16| -> f32 { f32::from(i % 400) * 10.0 };
    let mut truth_v: Map<u16, (u16, u8)> = Map::new();
    for i in 1..=1_200u16 {
        dir.upsert_ped(ped(i, 1, 2, place(i)), 1.0, false, 1_000);
        dir.upsert_veh(veh(i, 1, 2, place(i)), 8.0, false, 1_000);
        truth_v.insert(i, (1, 2));
    }
    let rec: [(u8, [f32; 3]); 4] = [(1, [0.0; 3]), (5, [1_300.0, 0.0, 0.0]), (6, [2_600.0, 0.0, 0.0]), (7, [3_900.0, 0.0, 0.0])];
    let mut caches: Vec<GlobalPopCache> = (0..4).map(|_| GlobalPopCache::default()).collect();
    let mut links: Vec<Link> = (0..4).map(|k| Link::new(900 + k, 0.0)).collect();
    let mut jit = Link::new(31, 0.0);
    let mut queues: Vec<Vec<(u64, u32, UnreliableMsg)>> = vec![Vec::new(); 4];
    let mut pkt: [u32; 4] = [0; 4];
    for (k, (pid, pos)) in rec.iter().enumerate() {
        caches[k].on_connected(1_000);
        dir.attach_recipient(*pid, *pos, 1_000);
    }
    let phases: [(f64, u64); 3] = [(0.0, 20), (0.10, 60), (0.30, 120)];
    let mut now = 1_000u64;
    let mut recov: Vec<u64> = Vec::new();
    let mut cpu: Vec<u128> = Vec::new();
    let mut tick = 0u64;
    let mut churn = 0u32;
    let end = 1_000 + minutes * 60_000;
    let mut phase = 0usize;
    let mut err_band: [Vec<f64>; 3] = Default::default();
    let mut age_band: [Vec<f64>; 3] = Default::default();
    while now < end {
        let (loss, jitter) = phases[phase % 3];
        let phase_end = (now + 30_000).min(end);
        for l in &mut links {
            l.set_loss(loss);
        }
        let burst = (now + 10_000, now + 10_600);
        while now < phase_end {
            if tick.is_multiple_of(15) {
                churn += 1;
                let o = 1 + (churn * 7 % 1_200) as u16;
                let (g, own) = truth_v[&o];
                let n_own = if own == 2 { 3 } else { 2 };
                dir.upsert_veh(veh(o, g, n_own, place(o)), 8.0, false, now);
                truth_v.insert(o, (g, n_own));
                let r = 1 + (churn * 13 % 1_200) as u16;
                let (g2, own2) = truth_v[&r];
                dir.upsert_veh(veh(r, g2.wrapping_add(1).max(1), own2, place(r)), 8.0, false, now);
                truth_v.insert(r, (g2.wrapping_add(1).max(1), own2));
            }
            if tick.is_multiple_of(3) {
                for i in (1..=1_200u16).step_by(10) {
                    let (g, own) = truth_v[&i];
                    dir.upsert_veh(veh(i, g, own, place(i) + (tick / 3 % 40) as f32 * 0.5), 8.0, false, now);
                }
            }
            tick += 1;
            let t0 = Instant::now();
            let dark = now >= burst.0 && now < burst.1;
            for (k, (pid, pos)) in rec.iter().enumerate() {
                let out = dir.plan_peer_tick(*pid, *pos, [0.0; 3], false, now);
                for m in out.reliable_despawns {
                    if let ReliableMsg::PopGlobalDespawn { sync_epoch, server_total_peds, server_total_vehs, peds, vehicles, .. } = m {
                        caches[k].apply_despawn(sync_epoch, server_total_peds, server_total_vehs, &peds, &vehicles, now);
                    }
                }
                for m in out.unreliable {
                    pkt[k] = pkt[k].wrapping_add(1);
                    if dark || links[k].drop_next() {
                        continue;
                    }
                    let _ = jit.drop_next();
                    queues[k].push((now + jit.state % (jitter + 1), pkt[k], m));
                }
                queues[k].sort_by_key(|(t, _, _)| *t);
                while queues[k].first().is_some_and(|(t, _, _)| *t <= now) {
                    let (_, p, m) = queues[k].remove(0);
                    let order = ordered.then_some((1u32, p));
                    match m {
                        UnreliableMsg::PopGlobalPage { sync_epoch, snapshot_seq, is_veh, page_idx, page_count, server_total_peds, server_total_vehs, entries } => {
                            caches[k].apply_page_ordered(sync_epoch, snapshot_seq, is_veh, page_idx, page_count, server_total_peds, server_total_vehs, &entries, order, now);
                        }
                        UnreliableMsg::PopGlobalDelta { sync_epoch, is_veh, server_total_peds, server_total_vehs, deltas } => {
                            caches[k].apply_delta_ordered(sync_epoch, is_veh, server_total_peds, server_total_vehs, &deltas, order, now);
                        }
                        _ => {}
                    }
                }
                if !dark
                    && let Some(ReliableMsg::PopGlobalSyncReq { sync_epoch, snapshot_seq, full_resync, missing_ped_pages, missing_veh_pages }) =
                        caches[k].poll_sync_req(now)
                {
                    dir.handle_sync_req(*pid, *pos, sync_epoch, snapshot_seq, full_resync, &missing_ped_pages, &missing_veh_pages, now);
                }
            }
            cpu.push(t0.elapsed().as_micros());
            // Sample error/age by distance from recipient 1 once per second.
            if tick.is_multiple_of(30) {
                let want = dir.veh_ids_and_gens();
                for (&id, &g) in &want {
                    if let Some(e) = caches[0].vehs().get(&id).filter(|e| e.entry.entity_gen == g) {
                        let truth_x = place(id) + if id % 10 == 1 { (tick / 3 % 40) as f32 * 0.5 } else { 0.0 };
                        let d = place(id);
                        let band = if d < 60.0 { 0 } else if d < 800.0 { 1 } else { 2 };
                        err_band[band].push(f64::from((e.entry.pos[0] - truth_x).abs()));
                        age_band[band].push(now.saturating_sub(e.last_heard_ms) as f64);
                    }
                }
            }
            now += 33;
        }
        if phase % 3 == 2 {
            caches[3].reset();
            caches[3].on_connected(now);
            dir.detach_recipient(7);
            dir.attach_recipient(7, rec[3].1, now);
            queues[3].clear();
        }
        // Recovery at 10 % loss without reordering until all four reach id/generation/owner parity.
        for l in &mut links {
            l.set_loss(0.10);
        }
        let t0 = now;
        loop {
            for (k, (pid, pos)) in rec.iter().enumerate() {
                pump(&mut dir, &mut caches[k], *pid, *pos, now, &mut links[k]);
            }
            now += 33;
            let owners_ok = caches.iter().all(|c| {
                truth_v.iter().all(|(id, (g, o))| c.vehs().get(id).is_some_and(|e| e.entry.entity_gen == *g && e.entry.owner_id == *o))
            });
            if owners_ok && caches.iter().all(|c| parity(&dir, c).0) {
                break;
            }
            assert!(now - t0 < 90_000, "phase {phase} never recovered (ordered={ordered})");
        }
        recov.push(now - t0);
        phase += 1;
    }
    let p95 = |v: &mut Vec<f64>| {
        if v.is_empty() {
            return 0.0;
        }
        v.sort_by(f64::total_cmp);
        v[(v.len() - 1) * 95 / 100]
    };
    let err = [p95(&mut err_band[0]), p95(&mut err_band[1]), p95(&mut err_band[2])];
    let age = [p95(&mut age_band[0]), p95(&mut age_band[1]), p95(&mut age_band[2])];
    cpu.sort_unstable();
    let kbps = rec.iter().map(|(p, _)| dir.recipient_tx_bytes(*p)).sum::<u64>() as f64 / 4.0 / ((now - 1_000) as f64 / 1000.0) / 1024.0;
    (recov, err, age, kbps, cpu[cpu.len() * 95 / 100], u64::from(churn))
}

#[test]
fn pulido_soak_four_clients_2400_entities_control_vs_ordered_cache() {
    let minutes: u64 = std::env::var("PULIDO_SOAK_MIN").ok().and_then(|v| v.parse().ok()).unwrap_or(3);
    let wall = std::time::Instant::now();
    let control = pulido_soak(false, minutes);
    let ordered = pulido_soak(true, minutes);
    eprintln!(
        "pulido soak {minutes} min x2 ({} build, {:.1} s real): control recov max {} ms err p95 <60/<800/>800 m = {:.2?} age p95 ms = {:.0?} | ordered recov max {} ms err p95 = {:.2?} age p95 ms = {:.0?} | {:.1} KB/s per recipient, cpu p95 {} us/tick (4 recipients), churn {}",
        if cfg!(debug_assertions) { "debug" } else { "release" },
        wall.elapsed().as_secs_f64(),
        control.0.iter().max().unwrap_or(&0),
        control.1,
        control.2,
        ordered.0.iter().max().unwrap_or(&0),
        ordered.1,
        ordered.2,
        ordered.3,
        ordered.4,
        ordered.5
    );
    // Both recover every phase (asserted inside); the ordered cache must never be worse at p95.
    for b in 0..3 {
        assert!(ordered.1[b] <= control.1[b] + 0.01, "band {b}: ordered {:?} vs control {:?}", ordered.1, control.1);
    }
}

/// Pulido (beyond 77 s): a new owner whose every identity page is lost for 90 s (past the five spaced
/// refreshes at +2/+7/+17/+37/+77 s) must still learn it owns the entity once the link returns.
#[test]
fn new_owner_recovers_after_a_blackout_longer_than_all_spaced_refreshes() {
    let ids: Vec<u16> = (1..=20u16).collect();
    let ms = handover_ms(17, 1, &ids, 40, 90_000, 0.0, 240_000);
    eprintln!("pulido owner blackout 90 s: recovered after {ms:?} ms");
    assert!(ms.is_some_and(|t| t <= 90_000 + 61_000), "new owner stale after a 90 s blackout: {ms:?}");
}

/// Pulido (extra): 20 simulated minutes of heavy churn (births, deaths, id reuse, owner changes) with
/// one recipient connected and one that left at the start and comes back at the end. Memory stays
/// bounded (the connected cache holds exactly the live set, no dead ids accumulate) and the late
/// reconnection reaches full id + generation + owner parity.
#[test]
fn pulido_late_reconnect_after_20_min_churn_and_bounded_cache() {
    use std::collections::BTreeMap as Map;
    let mut dir = GlobalPopDirectory::new(1);
    let mut truth: Truth = (Map::new(), Map::new());
    for i in 1..=400u16 {
        dir.upsert_veh(veh(i, 1, 2, f32::from(i) * 4.0), 8.0, false, 1_000);
        truth.1.insert(i, (1, 2));
    }
    let mut on = GlobalPopCache::default();
    on.on_connected(1_000);
    dir.attach_recipient(1, [0.0; 3], 1_000);
    let mut late = GlobalPopCache::default();
    late.on_connected(1_000);
    dir.attach_recipient(2, [0.0; 3], 1_000);
    let mut l1 = Link::new(61, 0.05);
    let mut l2 = Link::new(62, 0.05);
    let mut now = 1_000u64;
    // Both sync once, then recipient 2 leaves.
    while !(parity(&dir, &on).0 && parity(&dir, &late).0) {
        pump(&mut dir, &mut on, 1, [0.0; 3], now, &mut l1);
        pump(&mut dir, &mut late, 2, [0.0; 3], now, &mut l2);
        now += 33;
    }
    dir.detach_recipient(2);
    let mut next_id = 401u16;
    let mut max_cached = 0usize;
    let mut k = 0u32;
    let end = now + 20 * 60_000;
    while now < end {
        if k.is_multiple_of(15) {
            // Death of the oldest id, a birth with a fresh id, an id reuse and an owner change.
            if let Some((&dead, _)) = truth.1.iter().next() {
                dir.remove_veh(dead, coop_proto::pop_despawn_reason::EXPLICIT_OWNER);
                truth.1.remove(&dead);
            }
            dir.upsert_veh(veh(next_id, 1, 2, f32::from(next_id % 400) * 4.0), 8.0, false, now);
            truth.1.insert(next_id, (1, 2));
            next_id = if next_id >= 60_000 { 401 } else { next_id + 1 };
            let r = *truth.1.keys().nth((k as usize / 15) % truth.1.len()).expect("ids");
            let (g, o) = truth.1[&r];
            let (ng, no) = (g.wrapping_add(1).max(1), if o == 2 { 3 } else { 2 });
            dir.upsert_veh(veh(r, ng, no, f32::from(r % 400) * 4.0), 8.0, false, now);
            truth.1.insert(r, (ng, no));
        }
        k += 1;
        pump(&mut dir, &mut on, 1, [0.0; 3], now, &mut l1);
        max_cached = max_cached.max(on.vehs().len());
        now += 33;
    }
    // Late return: fresh cache, re-attach.
    late.reset();
    late.on_connected(now);
    dir.attach_recipient(2, [0.0; 3], now);
    let t0 = now;
    loop {
        pump(&mut dir, &mut on, 1, [0.0; 3], now, &mut l1);
        pump(&mut dir, &mut late, 2, [0.0; 3], now, &mut l2);
        now += 33;
        if parity_full(&dir, &late, Some(&truth)).0 && parity_full(&dir, &on, Some(&truth)).0 {
            break;
        }
        assert!(now - t0 < 60_000, "late reconnect never converged");
    }
    eprintln!(
        "pulido late reconnect: live set {} vehicles after 20 min churn ({} ids born), connected cache peak {} entries, late parity after {} ms",
        truth.1.len(),
        next_id - 401,
        max_cached,
        now - t0
    );
    assert!(max_cached <= truth.1.len() + 8, "dead ids must not accumulate in the cache: peak {max_cached} vs live {}", truth.1.len());
}
