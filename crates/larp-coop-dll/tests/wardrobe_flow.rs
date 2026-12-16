//! End-to-end pure verification of the opt-in local co-op persistent wardrobe:
//! fail-closed preview/mission/vehicle/non-MetaPed gates, per-(profile, role, model)
//! isolation across protagonists and NPCs, strict cross-model rejection, bounded 23/24
//! layer restore + zero-work settle, off-thread atomic persistence, and F1/F7 Row 14 HUD budget.

use std::fs;
use std::path::Path;

use coop_ipc::{PartyState, RemotePlayerSlot};
use larp_coop::hud::{HudEngine, HudInput, HudPlan, MAX_RECTS_PER_FRAME};
use larp_coop::menu::{CoopMenu, MENU_ROWS, MenuAction, MenuKeys};
use larp_coop::native::Entity;
use larp_coop::outfit::{Item, ItemKind, VerifyOutcome};
use larp_coop::protagonist::{MODEL_PLACEHOLDER, MODEL_PRIMARY, MODEL_SECONDARY, ROLE_PRIMARY, ROLE_SECONDARY};
use larp_coop::wardrobe::{
    GateDenial, LocalRestoreJob, LocalRestoreStep, RestoreDenial, WardrobeContext, WardrobeKey, WardrobeStore,
    WardrobeWriter, check_safe_for_wardrobe, effective_wardrobe_role, stable_profile_id, validate_entry_for_model,
};

const NPC_MODEL: u64 = 0x0027_32c4_9a2b_3b85;
const RED: u32 = 0x1e2f_0834;
const WHITE: u32 = 0x44e2_1c90;

fn safe_ctx(model: u64) -> WardrobeContext {
    WardrobeContext {
        world_settled: true,
        has_ped: true,
        ped_deleting: false,
        has_metaped_layers: true,
        model,
        in_mission: false,
        in_cutscene: false,
        loading: false,
        faded: false,
        player_switching: false,
        role_switch_loading: false,
        gameplay_cam_raw: true,
        pause_or_frontend: false,
        in_item_interaction: false,
        in_vehicle: false,
        dead_or_downed: false,
        ragdoll: false,
    }
}

#[test]
fn wardrobe_blocks_previews_missions_vehicles_and_non_metaped_fail_closed() {
    let ok = safe_ctx(MODEL_SECONDARY);
    assert_eq!(check_safe_for_wardrobe(ok), Ok(()));
    assert_eq!(
        check_safe_for_wardrobe(WardrobeContext { gameplay_cam_raw: false, ..ok }),
        Err(GateDenial::PreviewOrMenuActive)
    );
    assert_eq!(
        check_safe_for_wardrobe(WardrobeContext { pause_or_frontend: true, ..ok }),
        Err(GateDenial::PreviewOrMenuActive)
    );
    assert_eq!(
        check_safe_for_wardrobe(WardrobeContext { in_item_interaction: true, ..ok }),
        Err(GateDenial::PreviewOrMenuActive)
    );
    assert_eq!(
        check_safe_for_wardrobe(WardrobeContext { in_mission: true, ..ok }),
        Err(GateDenial::InMissionOrCutscene)
    );
    assert_eq!(
        check_safe_for_wardrobe(WardrobeContext { in_cutscene: true, ..ok }),
        Err(GateDenial::InMissionOrCutscene)
    );
    assert_eq!(check_safe_for_wardrobe(WardrobeContext { in_vehicle: true, ..ok }), Err(GateDenial::InVehicle));
    assert_eq!(
        check_safe_for_wardrobe(WardrobeContext { has_metaped_layers: false, ..ok }),
        Err(GateDenial::NotCustomizable)
    );
    assert_eq!(
        check_safe_for_wardrobe(WardrobeContext { model: MODEL_PLACEHOLDER, ..ok }),
        Err(GateDenial::InvalidPedOrModel)
    );
    assert_eq!(
        check_safe_for_wardrobe(WardrobeContext { ped_deleting: true, ..ok }),
        Err(GateDenial::InvalidPedOrModel)
    );
    assert_eq!(
        check_safe_for_wardrobe(WardrobeContext { dead_or_downed: true, ..ok }),
        Err(GateDenial::DeadOrIncapacitated)
    );
    assert_eq!(
        check_safe_for_wardrobe(WardrobeContext { ragdoll: true, ..ok }),
        Err(GateDenial::DeadOrIncapacitated)
    );
    assert_eq!(
        check_safe_for_wardrobe(WardrobeContext { role_switch_loading: true, ..ok }),
        Err(GateDenial::SwitchingOrFaded)
    );
}

#[test]
fn wardrobe_isolates_protagonists_and_npcs_blocks_cross_model_and_writes_atomically() {
    let dir = std::env::temp_dir().join(format!(
        "larp-coop-wardrobe-int-{}-{}",
        std::process::id(),
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_nanos())
            .unwrap_or(0)
    ));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let path = dir.join("larp-coop-wardrobe.txt");

    let profile = stable_profile_id(None, Some(Path::new("/private/path/larp-coop-v2.ipc")));
    assert_eq!(profile, "larp-coop-v2");
    assert_eq!(effective_wardrobe_role(0, MODEL_PRIMARY), ROLE_PRIMARY);
    assert_eq!(effective_wardrobe_role(0, MODEL_SECONDARY), ROLE_SECONDARY);
    assert_eq!(effective_wardrobe_role(ROLE_SECONDARY, NPC_MODEL), ROLE_SECONDARY);

    let mut store = WardrobeStore::default();
    assert!(!store.auto_restore, "opt-in auto_restore must default to false");

    let k_pri = WardrobeKey::new(&profile, ROLE_PRIMARY, MODEL_PRIMARY);
    let k_sec = WardrobeKey::new(&profile, ROLE_SECONDARY, MODEL_SECONDARY);
    let k_npc = WardrobeKey::new(&profile, ROLE_SECONDARY, NPC_MODEL);

    store.save_explicit(safe_ctx(MODEL_PRIMARY), k_pri.clone(), &[(0x1001, RED)]).unwrap();
    store
        .save_explicit(safe_ctx(MODEL_SECONDARY), k_sec.clone(), &[(0x2001, RED), (0x2002, WHITE)])
        .unwrap();
    store.save_explicit(safe_ctx(NPC_MODEL), k_npc.clone(), &[(0x3001, WHITE)]).unwrap();
    assert_eq!(store.len(), 3);

    // Cross-model application is rejected fail-closed.
    assert_eq!(
        validate_entry_for_model(store.get(&k_sec).unwrap(), MODEL_PRIMARY),
        Err(RestoreDenial::ModelMismatch { saved: MODEL_SECONDARY, current: MODEL_PRIMARY })
    );
    assert_eq!(
        store.lookup_for_restore(safe_ctx(NPC_MODEL), &k_sec),
        Err(RestoreDenial::ModelMismatch { saved: MODEL_SECONDARY, current: NPC_MODEL })
    );

    // Off-thread atomic writer coalesces and leaves zero `.tmp` artifacts.
    let mut writer = WardrobeWriter::spawn(path.clone());
    assert!(writer.try_enqueue(store.serialize()));
    store.auto_restore = true;
    assert!(writer.try_enqueue(store.serialize()));
    writer.shutdown();
    assert!(writer.completed_writes() >= 1);
    assert!(writer.take_last_error().is_none());

    let (loaded, rejected) = WardrobeStore::load_file(&path).unwrap();
    assert_eq!(rejected, 0);
    assert_eq!(loaded, store);

    let files: Vec<String> = fs::read_dir(&dir)
        .unwrap()
        .filter_map(|e| e.ok().and_then(|x| x.file_name().into_string().ok()))
        .collect();
    assert_eq!(files, vec!["larp-coop-wardrobe.txt"]);
    let _ = fs::remove_dir_all(&dir);
}

#[test]
fn wardrobe_restore_job_settles_on_noop_aborts_on_preview_and_caps_honestly() {
    let mut store = WardrobeStore::default();
    let key = WardrobeKey::new("test", ROLE_SECONDARY, MODEL_SECONDARY);
    let items: Vec<Item> = (1..=26u32).map(|i| (i * 100, RED)).collect();
    store.save_explicit(safe_ctx(MODEL_SECONDARY), key.clone(), &items).unwrap();

    let ped1: Entity = [0x101, 0];
    let mut job = LocalRestoreJob::default();

    // Auto-restore OFF by default -> never starts on its own.
    assert!(!job.maybe_begin_auto(ped1, safe_ctx(MODEL_SECONDARY), &store, &key));
    assert!(!job.is_active());

    // Zero-work plan (player already wearing saved look) settles immediately so job never stays stuck active.
    job.begin(ped1, safe_ctx(MODEL_SECONDARY), store.get(&key).unwrap()).unwrap();
    assert!(job.is_explicit());
    assert!(matches!(job.step(ped1, safe_ctx(MODEL_SECONDARY), 100.0), LocalRestoreStep::NeedPlan { .. }));
    let noop = job.plan(&items, 4, 100.0, |_| ItemKind::DrawableWithPalette);
    assert_eq!(noop.to_apply, 0);
    assert!(!job.is_active(), "zero-work restore plan must settle immediately");

    // Opt-in auto-restore starts once for a new ped, caps strictly at 23/24, and aborts on shop preview.
    store.auto_restore = true;
    let ped2: Entity = [0x202, 0];
    assert!(job.maybe_begin_auto(ped2, safe_ctx(MODEL_SECONDARY), &store, &key));
    assert!(!job.is_explicit());
    let plan = job.plan(&[], 1, 200.0, |_| ItemKind::DrawableWithPalette);
    assert_eq!((plan.to_apply, plan.over_budget), (22, 4));
    assert_eq!(
        job.step(ped2, WardrobeContext { gameplay_cam_raw: false, ..safe_ctx(MODEL_SECONDARY) }, 220.0),
        LocalRestoreStep::Aborted(GateDenial::PreviewOrMenuActive)
    );
    assert!(!job.is_active());
    assert!(!job.maybe_begin_auto(ped2, safe_ctx(MODEL_SECONDARY), &store, &key));

    // Honest 23/24 verification outcome (never claims Verified when capped).
    let ped3: Entity = [0x303, 0];
    job.begin(ped3, safe_ctx(MODEL_SECONDARY), store.get(&key).unwrap()).unwrap();
    let _ = job.plan(&[], 1, 500.0, |_| ItemKind::DrawableWithPalette);
    let (_, o1) = job.verified(&items[..22], 23, 2_000.0);
    assert!(matches!(o1, VerifyOutcome::CappedRecheckScheduled { .. }));
    let (_, o2) = job.verified(&items[..22], 23, 4_500.0);
    assert!(matches!(o2, VerifyOutcome::CappedIncomplete { present: 22, wanted: 26, layers: 23, .. }));
    assert!(!o2.is_verified());
    assert!(!job.is_active());
}

#[test]
fn coop_menu_row_14_requires_explicit_accept_and_all_15_rows_fit_hud_budget() {
    assert_eq!(MENU_ROWS, 15);
    let mut menu = CoopMenu::default();
    let none = MenuKeys::default();
    let up = MenuKeys { up: true, ..none };
    let down = MenuKeys { down: true, ..none };
    let right = MenuKeys { right: true, ..none };
    let accept = MenuKeys { accept: true, ..none };

    // Open menu, step up once to wrap straight onto Row 14 (wardrobe).
    assert_eq!(menu.step(MenuKeys { toggle: true, ..none }, true, true, 10.0), MenuAction::None);
    assert_eq!(menu.step(none, true, true, 20.0), MenuAction::None);
    menu.sync_wardrobe(true, false);
    assert_eq!(menu.step(up, true, true, 30.0), MenuAction::None);
    assert_eq!(menu.step(none, true, true, 40.0), MenuAction::None);
    assert_eq!(menu.view(50.0).selected, 14);

    // Browsing options never triggers save/restore/clear until explicit accept.
    assert_eq!(menu.step(accept, true, true, 60.0), MenuAction::WardrobeSave);
    assert_eq!(menu.step(none, true, true, 70.0), MenuAction::None);
    assert_eq!(menu.step(right, true, true, 80.0), MenuAction::None);
    assert_eq!(menu.step(none, true, true, 90.0), MenuAction::None);
    assert_eq!(menu.step(accept, true, true, 100.0), MenuAction::WardrobeRestore);
    assert_eq!(menu.step(none, true, true, 110.0), MenuAction::None);
    assert_eq!(menu.step(right, true, true, 120.0), MenuAction::None);
    assert_eq!(menu.step(none, true, true, 130.0), MenuAction::None);
    assert_eq!(menu.step(accept, true, true, 140.0), MenuAction::WardrobeToggleAuto);
    assert_eq!(menu.step(none, true, true, 150.0), MenuAction::None);
    assert_eq!(menu.step(right, true, true, 160.0), MenuAction::None);
    assert_eq!(menu.step(none, true, true, 170.0), MenuAction::None);
    assert_eq!(menu.step(accept, true, true, 180.0), MenuAction::WardrobeClear);

    // Sweep all 15 rows through HudEngine in both default (Primary/Secondary) and Extra (Any) modes
    // and confirm zero clipping past MAX_RECTS_PER_FRAME.
    let mut eng = HudEngine::default();
    let mut plan = HudPlan::default();
    let party = PartyState::default();
    let remotes: [RemotePlayerSlot; 0] = [];
    for is_extra in [false, true] {
        menu.sync_identity_mode(is_extra, false);
        menu.set_toast("EXP NPC: NO PHONE/WALLET (ENTER)", 190.0);
        for idx in 0..MENU_ROWS {
            let t = 200.0 + (idx as f64) * 40.0;
            let mv = menu.view(t);
            eng.build_with_extras(
                &HudInput {
                    in_cutscene: false,
                    local_pos: Some([0.0, 0.0, 10.0]),
                    party: &party,
                    remotes: &remotes,
                    activity: None,
                    now_ms: t,
                },
                false,
                Some(&mv),
                &mut plan,
                |_| Some([0.5, 0.5]),
            );
            assert!(
                plan.rects.len() <= MAX_RECTS_PER_FRAME,
                "is_extra={is_extra} row {} exceeded HUD rect cap: {}",
                mv.selected,
                plan.rects.len()
            );
            let _ = menu.step(down, true, true, t + 10.0);
            let _ = menu.step(none, true, true, t + 20.0);
        }
    }
}

#[test]
fn four_player_extra_any_standins_never_duplicate_protagonists_and_roles_stay_stable() {
    use larp_coop::protagonist::{
        ROLE_ANY, VERIFIED_EXTRA_NPC_MODELS, fallback_extra_npc_for_peer, is_non_protagonist_playable_model,
        role_warning_in_session,
    };
    use larp_coop::walk::{ModelFrom, choose_model_with_extra};
    use larp_coop::wardrobe::effective_wardrobe_role_in_session;

    let extra3 = fallback_extra_npc_for_peer(3);
    let extra4 = fallback_extra_npc_for_peer(4);
    assert_ne!(extra3, extra4);
    assert!(is_non_protagonist_playable_model(extra3));
    assert!(is_non_protagonist_playable_model(extra4));

    // Even if Extra Player #3 briefly sends 0 or MODEL_PRIMARY / MODEL_SECONDARY during join or hospital
    // respawn, remote peers ALWAYS spawn their safe non-protagonist ExtraNpc fallback (never duplicating!).
    for raw_model in [0, MODEL_PRIMARY, MODEL_SECONDARY] {
        let (chosen, _, from) = choose_model_with_extra(
            (raw_model, 0),
            ROLE_ANY,
            extra3,
            Some((MODEL_SECONDARY, 0x11)),
            (MODEL_PRIMARY, 0x22),
            ROLE_PRIMARY,
            true,
        );
        assert_eq!((chosen, from), (extra3, ModelFrom::ExtraNpc));
    }

    // Once Extra Player #3 sends their real non-protagonist NPC model, peers display it directly.
    let (chosen_live, outfit_live, from_live) = choose_model_with_extra(
        (VERIFIED_EXTRA_NPC_MODELS[0], 0x55),
        ROLE_ANY,
        extra3,
        Some((MODEL_SECONDARY, 0x11)),
        (MODEL_PRIMARY, 0x22),
        ROLE_PRIMARY,
        true,
    );
    assert_eq!((chosen_live, outfit_live, from_live), (VERIFIED_EXTRA_NPC_MODELS[0], 0x55, ModelFrom::Remote));

    // Primary/Secondary wearing explicit experimental NPC skin NEVER alters their logical role or triggers false role mismatch!
    assert_eq!(effective_wardrobe_role_in_session(true, ROLE_PRIMARY, NPC_MODEL), ROLE_PRIMARY);
    assert_eq!(effective_wardrobe_role_in_session(true, ROLE_SECONDARY, NPC_MODEL), ROLE_SECONDARY);
    assert_eq!(effective_wardrobe_role_in_session(true, ROLE_ANY, MODEL_PRIMARY), ROLE_ANY);
    assert!(!role_warning_in_session(
        true,
        ROLE_PRIMARY,
        NPC_MODEL,
        &[(ROLE_SECONDARY, MODEL_SECONDARY), (ROLE_ANY, extra3)]
    ));
    // Connected Extra (ROLE_ANY) stays natively on their local protagonist while publishing their
    // remote civilian NPC via `remote_published_model` -> zero false role_warning_in_session!
    assert!(!role_warning_in_session(
        true,
        ROLE_ANY,
        extra3,
        &[(ROLE_PRIMARY, MODEL_PRIMARY), (ROLE_SECONDARY, MODEL_SECONDARY)]
    ));
    assert!(!role_warning_in_session(
        true,
        ROLE_ANY,
        MODEL_PRIMARY,
        &[(ROLE_PRIMARY, MODEL_PRIMARY), (ROLE_SECONDARY, MODEL_SECONDARY)]
    ));

    // Verify real `coop_ipc::Ipc` v28 header delivery (`server_connected=1, local_player_id=3, assigned_role=0`)
    // flows directly into DLL `ExtraRoleGate` -> `remote_published_model` with ZERO local `CHANGE_PLAYER_PED`
    // while remote RC2/RC3 peers render a deterministic verified non-protagonist street civilian NPC.
    use coop_ipc::Ipc;
    use larp_coop::protagonist::{ExtraRoleGate, LocalRoleSwitch, SwitchEvent, SwitchWorld, remote_published_model};
    use std::sync::atomic::Ordering;

    let dir = std::env::temp_dir().join(format!("larp-dll-any-ipc-{}", std::process::id()));
    let _ = fs::remove_dir_all(&dir);
    fs::create_dir_all(&dir).unwrap();
    let ipc_path = dir.join("p3.ipc");
    let ipc = Ipc::open(&ipc_path).expect("open IPC v28");
    ipc.header_raw().server_connected.store(1, Ordering::Release);
    ipc.header_raw().local_player_id.store(3, Ordering::Release);
    ipc.header_raw().assigned_role.store(ROLE_ANY, Ordering::Release);

    let hdr = ipc.header();
    assert_eq!(hdr.version, 28);
    assert!(hdr.server_connected);
    assert_eq!(hdr.local_player_id, 3);
    assert_eq!(hdr.assigned_role, ROLE_ANY);

    let mut gate = ExtraRoleGate::default();
    assert!(!gate.is_extra_active(hdr.server_connected, hdr.local_player_id, hdr.assigned_role, 1_000.0));
    assert!(gate.is_extra_active(hdr.server_connected, hdr.local_player_id, hdr.assigned_role, 1_200.0));
    let (published_npc, clear_outfit) = remote_published_model(true, hdr.local_player_id, MODEL_PRIMARY);
    assert!(clear_outfit);
    assert_eq!(published_npc, 0x1ac3_3233_2a7e_7c3f);
    assert!(is_non_protagonist_playable_model(published_npc));
    assert_ne!(published_npc, MODEL_PRIMARY);
    assert_ne!(published_npc, MODEL_SECONDARY);

    struct SimpleSwitch {
        current: Entity,
        change_calls: usize,
    }
    impl SwitchWorld for SimpleSwitch {
        fn can_switch(&self) -> bool { true }
        fn model_number(&mut self, _: u64) -> Option<u32> { Some(77) }
        fn request_model(&mut self, _: u64) -> bool { true }
        fn model_loaded(&mut self, _: u64) -> bool { true }
        fn release_model(&mut self, _: u64, _: bool) {}
        fn spawn_ped(&mut self, _: u32, _: [f32; 3], _: f32, _: u32) -> Option<(usize, Entity)> {
            Some((0x3000, [301, 0]))
        }
        fn change_player_ped(&mut self, new_ped: Entity) -> bool {
            self.change_calls += 1;
            self.current = new_ped;
            true
        }
        fn player_ped(&mut self) -> Option<Entity> { Some(self.current) }
        fn exists(&mut self, _: Entity) -> bool { true }
        fn dead(&mut self, _: Entity) -> bool { false }
        fn coords(&mut self, _: Entity) -> Option<[f32; 3]> { Some([10.0, 20.0, 25.0]) }
        fn park_original(&mut self, _: Entity, _: [f32; 3]) {}
        fn unpark_original(&mut self, _: Entity, _: [f32; 3]) {}
        fn destroy_ped(&mut self, _: usize, _: Entity) {}
    }

    let me: Entity = [10, 0];
    let mut w = SimpleSwitch { current: me, change_calls: 0 };
    let mut sw = LocalRoleSwitch::default();
    assert!(!sw.set_extra_npc_model(Some(published_npc)));
    assert!(!sw.set_custom_model(Some(published_npc)));
    assert_eq!(
        sw.step(&mut w, true, hdr.assigned_role, MODEL_PRIMARY, me, [10.0, 20.0, 25.0], 0.0, false, 0, 1_200.0),
        SwitchEvent::Nothing
    );
    assert_eq!(w.change_calls, 0);
    assert_eq!(w.current, me);
    drop(ipc);
    let _ = fs::remove_dir_all(&dir);
}
