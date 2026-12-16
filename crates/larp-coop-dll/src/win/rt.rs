//! Calling into the title: script command handlers (each checked by its id
//! before use) and the engine functions of [`crate::layout`] (each checked
//! by its first bytes before use). Only on the title's script thread.

use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, AtomicUsize, Ordering};

use coop_ipc::{MAX_OUTFIT_ITEMS, OutfitItemSnapshot, OutfitSnapshot};

use super::mem::{read, readable};
use crate::crash;
use crate::layout::{
    self, ENTITY_ID, ENTITY_KIND, ENTITY_MODEL, ENTITY_NUMBER, KIND_VEHICLE, METAPED_ITEMS_CHUNKS, METAPED_ITEMS_COUNT, METAPED_LAYER_TYPES,
    METAPED_LAYERS, MODEL_KEY, MODEL_NUMBER, Matrix, NO_MODEL, OutfitHandle, PED_POOL, PedRecord, Pool, SCRIPT_LOCK, SITES, Site,
    VEH_APP_FITTED_COUNT, VEH_APP_FITTED_ITEMS, VEH_APP_ITEM_RECIPE_HASH, VEHICLE_POOL, VehicleAsk, Zeroes,
};
use crate::native::{self, Args, CELLS, Context, Entity, Handler, NATIVES, Native};
use crate::outfit;
use crate::protagonist::{self, OutfitProbe, classify_outfit};
use crate::shield::ModelBudget;
use crate::vehicle::{self, LocalVehicleCaps, VehicleControlComp, VehicleControlWrite};

static BASE: AtomicUsize = AtomicUsize::new(0);
static SIZE: AtomicUsize = AtomicUsize::new(0);
/// Global cap on simultaneous in-flight `RequestModel` loads across the DLL.
static MODEL_BUDGET: Mutex<ModelBudget> = Mutex::new(ModelBudget::new());

thread_local! {
    /// Non-zero while executing inside [`locked`] on the title's script thread.
    static SCRIPT_DEPTH: Cell<u32> = const { Cell::new(0) };
}

fn in_script_thread() -> bool {
    SCRIPT_DEPTH.with(|d| d.get() > 0)
}

/// Whether `model` may enter `RequestModel` without exceeding the global cap.
pub fn can_request_model(model: u64) -> bool {
    MODEL_BUDGET.lock().unwrap_or_else(|e| e.into_inner()).can_request(model)
}

/// Reserves a global streaming slot for `model` (`false` if the cap is full).
pub fn begin_model_load(model: u64) -> bool {
    MODEL_BUDGET.lock().unwrap_or_else(|e| e.into_inner()).begin(model)
}

/// Releases `model`'s global streaming slot (on completion, timeout, or drop).
pub fn finish_model_load(model: u64) {
    MODEL_BUDGET.lock().unwrap_or_else(|e| e.into_inner()).finish(model);
}
/// Room for every command of [`NATIVES`] and the ones later phases add.
static HANDLERS: [AtomicUsize; 512] = [const { AtomicUsize::new(0) }; 512];
const _: () = assert!(NATIVES.len() <= 512);
static SECONDARY: AtomicUsize = AtomicUsize::new(0);
static SET_VISIBLE: AtomicUsize = AtomicUsize::new(0);
static IS_VISIBLE: AtomicUsize = AtomicUsize::new(0);
static WAYPOINT_ACTIVE: AtomicUsize = AtomicUsize::new(0);
static WAYPOINT_COORDS: AtomicUsize = AtomicUsize::new(0);
static CHANGE_PLAYER_PED: AtomicUsize = AtomicUsize::new(0);
static SITES_FOUND: AtomicU64 = AtomicU64::new(0);
static CAN_ID: AtomicBool = AtomicBool::new(false);

/// Extra script command offsets resolved via the PE exception directory.
#[derive(Debug, Clone, Copy, Default)]
pub struct ExtraNatives {
    pub secondary: Option<usize>,
    pub set_visible: Option<usize>,
    pub is_visible: Option<usize>,
    pub waypoint_active: Option<usize>,
    pub waypoint_coords: Option<usize>,
    pub change_player_ped: Option<usize>,
    pub scanned_functions: usize,
}

/// What happened when dressing a freshly created MetaPed stand-in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DressOutcome {
    MissingSites,
    UnreadablePed,
    NoMetaPedData,
    AppliedRequested(u32),
    AppliedPicked,
    AppliedFallback(u32),
    NoOutfitHandle,
}

/// Finds every command of [`NATIVES`]: (found, names missing).
///
/// # Safety
/// The image of `size` at `base` is mapped.
pub unsafe fn resolve_natives(base: usize, size: usize) -> (usize, Vec<String>) {
    BASE.store(base, Ordering::Relaxed);
    SIZE.store(size, Ordering::Relaxed);
    let mut found = 0;
    let mut missing = Vec::new();
    for (i, (n, id, at)) in NATIVES.iter().enumerate() {
        let ok = super::mem::image_bytes(base, size, *at, 0x400).is_some_and(|code| native::is_handler(&code, *id));
        HANDLERS[i].store(if ok { base + at } else { 0 }, Ordering::Relaxed);
        if ok {
            found += 1;
        } else {
            missing.push(format!("{n:?}"));
        }
    }
    (found, missing)
}

/// Known build `1.0.2.1` handler RVAs for the 6 extra natives (always verified
/// via [`native::is_handler`] before accepting; avoids scanning 299,257 PE
/// exception entries on Windows 11).
const KNOWN_EXTRA_RVAS_1021: [(usize, u64); 6] = [
    (0x450_0980, native::SECONDARY_PLAYER_PED),
    (0x3c1_4f80, native::SET_ENTITY_VISIBLE),
    (0x3c0_e7d0, native::IS_ENTITY_VISIBLE),
    (0x44c_0de0, native::IS_WAYPOINT_ACTIVE),
    (0x44b_e440, native::GET_WAYPOINT_COORDS),
    (0x44f_cea0, native::CHANGE_PLAYER_PED),
];

/// Finds extra script commands (secondary ped, visibility, waypoint, role switch):
/// first verifies known `1.0.2.1` RVAs in `< 0.01 ms`, falling back to a direct
/// zero-`VirtualQuery` pass over `.text` only if any RVA fails hash verification.
///
/// # Safety
/// As [`resolve_natives`].
pub unsafe fn resolve_extra_natives(base: usize, size: usize, info: Option<&crate::title::PeInfo>) -> Result<ExtraNatives, String> {
    let mut fast = [None; 6];
    let mut all_fast = true;
    for (dst, &(rva, id)) in fast.iter_mut().zip(&KNOWN_EXTRA_RVAS_1021) {
        if super::mem::image_bytes(base, size, rva, 0x400).is_some_and(|code| native::is_handler(&code, id)) {
            *dst = Some(rva);
        } else {
            all_fast = false;
        }
    }
    let ([secondary, set_visible, is_visible, waypoint_active, waypoint_coords, change_player_ped], scanned_functions) = if all_fast {
        (fast, 6)
    } else {
        let info = info.ok_or("no PE headers")?;
        let (rva, len) = (info.exception.0 as usize, info.exception.1 as usize);
        if rva == 0 || len < 12 {
            return Err("no exception directory".into());
        }
        let table = super::mem::image_bytes(base, size, rva, len).ok_or("exception directory not readable")?;
        let text = info.section(".text").ok_or("no .text")?;
        let (lo, hi) = (text.rva, text.rva.saturating_add(text.size));
        if (hi as usize) > size || !super::mem::allowed(base + lo as usize, (hi - lo) as usize, false) {
            return Err(".text not readable".into());
        }
        // SAFETY: `[base .. base + size)` with `.text` verified readable once above.
        let image_slice = unsafe { std::slice::from_raw_parts(base as *const u8, size) };
        let functions: Vec<(u32, u32)> = crate::title::runtime_functions(&table)
            .into_iter()
            .filter(|(b, e)| *b >= lo && *e <= hi)
            .collect();
        let n = functions.len();
        let found = native::find_handlers(
            &functions,
            [
                native::SECONDARY_PLAYER_PED,
                native::SET_ENTITY_VISIBLE,
                native::IS_ENTITY_VISIBLE,
                native::IS_WAYPOINT_ACTIVE,
                native::GET_WAYPOINT_COORDS,
                native::CHANGE_PLAYER_PED,
            ],
            &|at, len| {
                let end = at.saturating_add(len).min(size);
                (at < end).then(|| image_slice[at..end].to_vec())
            },
        );
        (found, n)
    };
    SECONDARY.store(secondary.map_or(0, |at| base + at), Ordering::Relaxed);
    SET_VISIBLE.store(set_visible.map_or(0, |at| base + at), Ordering::Relaxed);
    IS_VISIBLE.store(is_visible.map_or(0, |at| base + at), Ordering::Relaxed);
    WAYPOINT_ACTIVE.store(waypoint_active.map_or(0, |at| base + at), Ordering::Relaxed);
    WAYPOINT_COORDS.store(waypoint_coords.map_or(0, |at| base + at), Ordering::Relaxed);
    CHANGE_PLAYER_PED.store(change_player_ped.map_or(0, |at| base + at), Ordering::Relaxed);
    Ok(ExtraNatives { secondary, set_visible, is_visible, waypoint_active, waypoint_coords, change_player_ped, scanned_functions })
}

pub fn has(n: Native) -> bool {
    HANDLERS[n as usize].load(Ordering::Relaxed) != 0
}

/// Calls the handler at `handler` with `cells`.
///
/// # Safety
/// A verified handler; on the title's script thread, between its commands.
pub unsafe fn call_at(handler: usize, cells: &[u64]) -> [u64; 4] {
    let mut args = [0u64; CELLS];
    let len = cells.len().min(CELLS);
    args[..len].copy_from_slice(&cells[..len]);
    let mut results = [0u64; 4];
    let mut context = Context { args: args.as_mut_ptr(), results: results.as_mut_ptr(), args_len: len as i32, results_len: 4 };
    // SAFETY: as this function's.
    unsafe {
        let handler: Handler = std::mem::transmute(handler);
        handler(&mut context);
    }
    results
}

/// A script command; `None` if this build lacks it or a crash shield blocked an unsafe entity state.
///
/// # Safety
/// On the title's script thread; `args` are the cells the handler reads.
pub unsafe fn call(n: Native, args: Args) -> Option<[u64; 4]> {
    let h = HANDLERS[n as usize].load(Ordering::Relaxed);
    if h == 0 {
        return None;
    }
    let cells = args.cells();
    match n {
        Native::IsPedGettingIntoAVehicle | Native::GetVehiclePedIsEntering => {
            let id = [cells.first().copied().unwrap_or(0), cells.get(1).copied().unwrap_or(0)];
            // SAFETY: on the script thread; strictly read-only component validation.
            if !unsafe { ped_vehicle_entry_query_safe(id) } {
                static GUARDED: AtomicU32 = AtomicU32::new(0);
                if GUARDED.fetch_add(1, Ordering::Relaxed) < 5 {
                    log!("shield: skipped {n:?} on unready/deleting ped ({:#x})", id[0]);
                }
                return Some([0; 4]);
            }
        }
        Native::SetEntityHealth => {
            let id = [cells.first().copied().unwrap_or(0), cells.get(1).copied().unwrap_or(0)];
            // SAFETY: on the script thread; guards ped targets only (`ResolvePed` returns `Some` solely for peds).
            if unsafe { ped_health_guard_if_ped(id, false) } == Some(false) {
                static GUARDED: AtomicU32 = AtomicU32::new(0);
                if GUARDED.fetch_add(1, Ordering::Relaxed) < 5 {
                    log!("shield: skipped SetEntityHealth on deleting/unready ped ({:#x})", id[0]);
                }
                return None;
            }
        }
        Native::SetEntityAsMissionEntity => {
            let usage = script_entity_ext_pool_usage();
            if !crate::shield::script_ext_allows_alloc(usage, crate::shield::SCRIPT_EXT_RESERVE_CRITICAL) {
                let id = [cells.first().copied().unwrap_or(0), cells.get(1).copied().unwrap_or(0)];
                // SAFETY: on the script thread; read-only population-type inspection for critical-zone release handoffs.
                let already_mission = unsafe { is_entity_already_mission(id) };
                if !crate::shield::can_mark_mission_entity(usage, already_mission) {
                    static GUARDED: AtomicU32 = AtomicU32::new(0);
                    if GUARDED.fetch_add(1, Ordering::Relaxed) < 5 {
                        log!("shield: skipped SetEntityAsMissionEntity ({:#x}) — script ext pool {:?}", id[0], usage);
                    }
                    return None;
                }
            }
        }
        _ => {}
    }
    crash::push(super::clock_ms() as u32, crash::phase::NATIVE_CALL, NATIVES[n as usize].1, cells.first().copied().unwrap_or(0));
    // SAFETY: a verified handler; the rest as this function's.
    Some(unsafe { call_at(h, cells) })
}

/// `GET_SECONDARY_PLAYER_PED()`.
///
/// # Safety
/// On the title's script thread.
pub unsafe fn secondary_ped() -> Option<Entity> {
    let h = SECONDARY.load(Ordering::Relaxed);
    if h == 0 {
        return None;
    }
    crash::push(super::clock_ms() as u32, crash::phase::NATIVE_CALL, native::SECONDARY_PLAYER_PED, 0);
    // SAFETY: a verified handler with no arguments.
    native::entity_of(unsafe { call_at(h, &[]) })
}

/// `SET_ENTITY_VISIBLE(entity, visible)`.
///
/// # Safety
/// On the title's script thread.
pub unsafe fn set_visible(id: Entity, visible: bool) -> bool {
    let h = SET_VISIBLE.load(Ordering::Relaxed);
    if h == 0 {
        return false;
    }
    let args = Args::new().entity(id).flag(visible);
    crash::push(super::clock_ms() as u32, crash::phase::NATIVE_CALL, native::SET_ENTITY_VISIBLE, id[0]);
    // SAFETY: a verified handler taking `(Entity, bool)`.
    unsafe { call_at(h, args.cells()) };
    true
}

/// `IS_ENTITY_VISIBLE(entity)`.
///
/// # Safety
/// On the title's script thread.
pub unsafe fn is_visible(id: Entity) -> Option<bool> {
    let h = IS_VISIBLE.load(Ordering::Relaxed);
    (h != 0).then(|| {
        let args = Args::new().entity(id);
        crash::push(super::clock_ms() as u32, crash::phase::NATIVE_CALL, native::IS_ENTITY_VISIBLE, id[0]);
        // SAFETY: a verified handler taking `(Entity)` and returning `bool`.
        let r = unsafe { call_at(h, args.cells()) };
        r[0] as u8 != 0
    })
}

/// Current active map waypoint coordinates (`IS_WAYPOINT_ACTIVE` + `GET_WAYPOINT_COORDS`).
///
/// # Safety
/// On the title's script thread.
pub unsafe fn waypoint() -> Option<[f32; 3]> {
    let active_h = WAYPOINT_ACTIVE.load(Ordering::Relaxed);
    let coords_h = WAYPOINT_COORDS.load(Ordering::Relaxed);
    if active_h == 0 || coords_h == 0 {
        return None;
    }
    crash::push(super::clock_ms() as u32, crash::phase::NATIVE_CALL, native::IS_WAYPOINT_ACTIVE, 0);
    // SAFETY: verified zero-argument handlers on the script thread.
    let active = unsafe { call_at(active_h, &[]) };
    if active[0] as u8 == 0 {
        return None;
    }
    crash::push(super::clock_ms() as u32, crash::phase::NATIVE_CALL, native::GET_WAYPOINT_COORDS, 0);
    let v = native::vector_of(unsafe { call_at(coords_h, &[]) });
    (v.iter().all(|c| c.is_finite()) && !(v[0] == 0.0 && v[1] == 0.0)).then_some(v)
}

pub fn has_change_player_ped() -> bool {
    CHANGE_PLAYER_PED.load(Ordering::Relaxed) != 0
}

/// `CHANGE_PLAYER_PED(0, new_ped, false, false, false) -> bool`.
/// Preserves the original story ped alive (`cleanup_old = false`) so it can be
/// parked and restored cleanly.
///
/// Central fail-closed crash shield (`+0x56fac50`): verifies read-only that `new_ped`
/// resolves to a live, non-deleting story protagonist ped owning ECS slot `0x25`
/// (`Site::PedControlComp`, `0x4fa_1860`), which `CHANGE_PLAYER_PED -> FUN_142db3760 ->
/// FUN_145cd8710 -> FUN_1456fac50` dereferences unchecked (`[rcx + 0x15ac] = 30.0f`).
///
/// # Safety
/// On the title's script thread; `new_ped` is an existing ped entity.
pub unsafe fn change_player_ped(new_ped: Entity) -> bool {
    let h = CHANGE_PLAYER_PED.load(Ordering::Relaxed);
    if h == 0 || new_ped == [0, 0] {
        return false;
    }
    // SAFETY: on the script thread; strictly read-only pointer & ECS component inspection.
    let (allowed, model, deleting, has_ctrl_comp) = unsafe {
        locked(|| {
            let Some(ped) = ped_of(new_ped) else {
                return (false, 0u64, true, false);
            };
            let model = model_key(ped).unwrap_or(0);
            let is_story = crate::protagonist::known_role_for_model(model).is_some();
            let deleting = is_entity_being_destroyed_locked(ped);
            let has_ctrl_comp = if site(Site::PedControlComp) {
                read::<u32>(ped + ENTITY_NUMBER).is_some_and(|num| {
                    let comp = at::<unsafe extern "system" fn(u32) -> usize>(Site::PedControlComp)(num);
                    comp >= 0x1_0000
                })
            } else {
                false
            };
            let ok = crate::shield::can_change_player_ped(true, is_story, deleting, has_ctrl_comp);
            (ok, model, deleting, has_ctrl_comp)
        })
    };
    if !allowed {
        log!(
            "shield: blocked unsafe CHANGE_PLAYER_PED (ped={:#x}, model={model:#018x}, deleting={deleting}, ctrl_comp={has_ctrl_comp})",
            new_ped[0]
        );
        return false;
    }
    let args = Args::new().int(0).entity(new_ped).flag(false).flag(false).flag(false);
    crash::push(super::clock_ms() as u32, crash::phase::NATIVE_CALL, native::CHANGE_PLAYER_PED, new_ped[0]);
    // SAFETY: verified 5-arg (6-cell) handler in build 1.0.2.1 with live ECS slot `0x25` confirmed.
    let r = unsafe { call_at(h, args.cells()) };
    r[0] as u8 != 0
}

/// Asks the title's protagonist manager to stream and spawn the real story secondary
/// protagonist ped (preserving her native player character component, 200 HP, weapon
/// wheel inventory, and upper-body aiming clipsets).
///
/// # Safety
/// On the title's script thread.
pub unsafe fn request_story_protagonist_switch() -> bool {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 || !site(Site::SwitchProtagonist) || !site(Site::CurrentProtagonistKey) {
        return false;
    }
    let Some(mgr) = read::<usize>(base + layout::PROTAGONIST_MGR) else {
        return false;
    };
    if mgr < 0x1_0000 || !readable(mgr, 0x1a0) {
        return false;
    }
    let sec_key = read::<u32>(mgr + layout::PROTAGONIST_SECONDARY_KEY).unwrap_or(0);
    if sec_key == 0 {
        return false;
    }
    crash::push(
        super::clock_ms() as u32,
        crash::phase::ENGINE_CALL,
        SITES[Site::SwitchProtagonist as usize].1 as u64,
        u64::from(sec_key),
    );
    // SAFETY: script thread under `locked`; null 6th argument (`pos_info`) is explicitly
    // checked at `+0x284aa87` / `+0x284ab55` and streams the saved protagonist record.
    unsafe {
        locked(|| {
            let cur_key = at::<unsafe extern "system" fn() -> u32>(Site::CurrentProtagonistKey)();
            if cur_key == sec_key {
                return false;
            }
            let ctrl = mgr + layout::PROTAGONIST_SWITCH_CTRL;
            at::<unsafe extern "system" fn(usize, u32, u8, u8, u8, usize)>(Site::SwitchProtagonist)(
                ctrl, sec_key, 0, 0, 0, 0,
            );
            true
        })
    }
}

// ---- engine functions ----

/// Checks every site's first bytes: the sites missing.
///
/// # Safety
/// The image is mapped.
pub unsafe fn resolve_sites(base: usize, size: usize) -> Vec<String> {
    let mut found = 0u64;
    for (i, (_, at, head)) in SITES.iter().enumerate() {
        if super::mem::image_bytes(base, size, *at, head.len()).is_some_and(|code| code == *head) {
            found |= 1u64 << i;
        }
    }
    SITES_FOUND.store(found, Ordering::Relaxed);
    CAN_ID.store(super::mem::image_bytes(base, size, ENTITY_ID.0, ENTITY_ID.1.len()).is_some_and(|c| c == ENTITY_ID.1), Ordering::Relaxed);
    let mut missing: Vec<String> =
        layout::missing(found, &SITES.iter().map(|s| s.0).collect::<Vec<_>>()).iter().map(|s| format!("{s:?}")).collect();
    if !CAN_ID.load(Ordering::Relaxed) {
        missing.push("ENTITY_ID".into());
    }
    missing
}

fn site(s: Site) -> bool {
    SITES_FOUND.load(Ordering::Relaxed) & (1u64 << s as u8) != 0
}

pub fn can_people() -> bool {
    layout::PEOPLE.iter().all(|s| site(*s)) && CAN_ID.load(Ordering::Relaxed)
}

/// Whether layered MetaPed outfit items can be read and applied in this build.
pub fn can_outfit_items() -> bool {
    [
        Site::MetaPedComp,
        Site::ModelSex,
        Site::ItemHandle,
        Site::ItemHandlePalette,
        Site::ApplyOutfit,
        Site::LockEnter,
        Site::LockLeave,
    ]
    .iter()
    .all(|s| site(*s))
}

/// The function at `s` as `T`.
///
/// # Safety
/// `T` is the function's type; `s` was found.
unsafe fn at<T>(s: Site) -> T {
    let addr = BASE.load(Ordering::Relaxed) + SITES[s as usize].1;
    // SAFETY: as this function's.
    unsafe { std::mem::transmute_copy(&addr) }
}

/// Runs `work` holding the title's script lock (if both lock sites were found).
/// Acquires `SCRIPT_LOCK` only on the outermost entry for the calling thread
/// (`SCRIPT_DEPTH == 0`), avoiding redundant recursive `LockEnter`/`LockLeave`
/// FFI calls when nested helpers run inside a tick already holding the lock.
///
/// # Safety
/// On the script thread.
pub unsafe fn locked<R>(work: impl FnOnce() -> R) -> R {
    let outermost = SCRIPT_DEPTH.with(|d| {
        let prev = d.get();
        d.set(prev.saturating_add(1));
        prev == 0
    });
    let base = BASE.load(Ordering::Relaxed);
    let acquired = outermost && base != 0 && site(Site::LockEnter) && site(Site::LockLeave);
    struct ScriptGuard {
        lock: usize,
        unlock: bool,
    }
    impl Drop for ScriptGuard {
        fn drop(&mut self) {
            if self.unlock {
                type Lock = unsafe extern "system" fn(usize);
                // SAFETY: releases the exact outer `SCRIPT_LOCK` acquired in `locked`.
                unsafe { at::<Lock>(Site::LockLeave)(self.lock) };
            }
            SCRIPT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    let lock = base.wrapping_add(SCRIPT_LOCK);
    if acquired {
        type Lock = unsafe extern "system" fn(usize);
        // SAFETY: acquired once on the outermost entry for this thread.
        unsafe { at::<Lock>(Site::LockEnter)(lock) };
    }
    let _guard = ScriptGuard { lock, unlock: acquired };
    work()
}

/// The script id of the entity at `entity`.
///
/// # Safety
/// `entity` is an entity of the title's; on the script thread.
pub unsafe fn script_id(entity: usize) -> Option<Entity> {
    if !CAN_ID.load(Ordering::Relaxed) || entity < 0x1_0000 {
        return None;
    }
    let mut id: Entity = [0, 0];
    // SAFETY: the title's own function, begun as known.
    unsafe {
        let id_of: unsafe extern "system" fn(usize, *mut Entity, i32) = std::mem::transmute(BASE.load(Ordering::Relaxed) + ENTITY_ID.0);
        id_of(entity, &mut id, 2);
    }
    Some(id).filter(|id| *id != [0, 0])
}

/// The person behind a script id.
///
/// # Safety
/// On the script thread.
pub unsafe fn ped_of(id: Entity) -> Option<usize> {
    if !site(Site::ResolvePed) || id == [0, 0] {
        return None;
    }
    // SAFETY: the title's own lookup.
    let ped = unsafe { at::<unsafe extern "system" fn(*const Entity) -> usize>(Site::ResolvePed)(&id) };
    (ped > 0x1_0000 && readable(ped, 0x100)).then_some(ped)
}

/// The outfit a person wears (title's name hash; 0 none/unknown).
///
/// # Safety
/// `ped` is a person of the title's; on the script thread.
pub unsafe fn outfit_of(ped: usize) -> u32 {
    // SAFETY: as this function's.
    unsafe { outfit_probe(ped) }.outfit()
}

/// How reading a person's outfit went (reads only; the same path as
/// person-making recipe of build 1.0.2.1), for the log's diagnosis.
///
/// # Safety
/// `ped` is a person of the title's; on the script thread.
pub unsafe fn outfit_probe(ped: usize) -> OutfitProbe {
    if !site(Site::MetaPedComp) {
        return OutfitProbe::NoSite;
    }
    let Some(number) = read::<u32>(ped + ENTITY_NUMBER) else {
        return OutfitProbe::Unreadable("entity number");
    };
    // SAFETY: the title's own lookup by entity number.
    let comp = unsafe { at::<unsafe extern "system" fn(u32) -> usize>(Site::MetaPedComp)(number) };
    let comp = (comp >= 0x1_0000).then_some(comp);
    let layers = comp.and_then(|c| read::<u32>(c + 0x154));
    let first = comp.and_then(|c| read::<usize>(c + 0x158)).and_then(read::<usize>);
    let first = first.filter(|f| *f >= 0x1_0000);
    let kind = first.and_then(|f| read::<u8>(f + 0x3e8));
    let name = first.and_then(|f| read::<u32>(f + 0x3e0));
    classify_outfit(comp, layers, first, kind, name)
}

/// Whether `ped` has at least one MetaPed layer active (base outfit finished).
///
/// # Safety
/// `ped` is a person of the title's; on the script thread.
pub unsafe fn has_metaped_layers(ped: usize) -> bool {
    if !site(Site::MetaPedComp) {
        return false;
    }
    let Some(number) = read::<u32>(ped + ENTITY_NUMBER) else {
        return false;
    };
    // SAFETY: the title's own lookup by entity number.
    let comp = unsafe { at::<unsafe extern "system" fn(u32) -> usize>(Site::MetaPedComp)(number) };
    comp >= 0x1_0000 && read::<u32>(comp + METAPED_LAYERS).is_some_and(|n| n > 0)
}

/// A person's equipped MetaPed items, read in full.
#[derive(Debug, Clone, Default)]
pub struct MetaPedItems {
    /// Distinct `(item, palette)` pairs, in the title's order (ascending item hash).
    pub items: Vec<(u32, u32)>,
    /// Entries the title lists at `+0x160` (before de-duplication).
    #[allow(dead_code)]
    pub listed: usize,
    /// Layers at `+0x154` (the title refuses new items past 23).
    pub layers: u32,
}

/// The MetaPed component of `ped`.
unsafe fn metaped_comp(ped: usize) -> Option<usize> {
    if !site(Site::MetaPedComp) {
        return None;
    }
    let number = read::<u32>(ped + ENTITY_NUMBER)?;
    // SAFETY: the title's own lookup by entity number.
    let comp = unsafe { at::<unsafe extern "system" fn(u32) -> usize>(Site::MetaPedComp)(number) };
    (comp >= 0x1_0000).then_some(comp)
}

/// Reads every equipped MetaPed clothing item (with its material/palette)
/// from `ped`, up to [`outfit::READ_ITEMS_LIMIT`] entries.
///
/// # Safety
/// `ped` is a person of the title's; on the script thread.
pub unsafe fn metaped_items(ped: usize) -> Option<MetaPedItems> {
    // SAFETY: as this function's.
    let comp = unsafe { metaped_comp(ped) }?;
    let listed = read::<u32>(comp + METAPED_ITEMS_COUNT).unwrap_or(0) as usize;
    let layers = read::<u32>(comp + METAPED_LAYERS).unwrap_or(0);
    let mut items: Vec<(u32, u32)> = Vec::with_capacity(listed.min(outfit::READ_ITEMS_LIMIT));
    for i in 0..listed.min(outfit::READ_ITEMS_LIMIT) {
        let Some(chunk) = read::<usize>(comp + METAPED_ITEMS_CHUNKS + (i / 3) * 8).filter(|p| *p >= 0x1_0000) else {
            continue;
        };
        let entry = chunk + (i % 3) * 0x28;
        let palette = read::<usize>(entry)
            .filter(|p| *p >= 0x1_0000)
            .and_then(|p| read::<u32>(p + 0x3c))
            .unwrap_or(0);
        let item = read::<usize>(entry + 0x08)
            .filter(|p| *p >= 0x1_0000)
            .and_then(read::<u32>)
            .unwrap_or(0);
        if item == 0 {
            continue;
        }
        if let Some(existing) = items.iter_mut().find(|(it, _)| *it == item) {
            if existing.1 == 0 && palette != 0 {
                existing.1 = palette;
            }
            continue;
        }
        items.push((item, palette));
    }
    Some(MetaPedItems { items, listed, layers })
}

/// The appearance snapshot of `items` for `model`: the first
/// [`MAX_OUTFIT_ITEMS`] distinct items (all of them seen live so far).
pub fn appearance_of(model: u64, items: &[(u32, u32)]) -> OutfitSnapshot {
    let kept = &items[..items.len().min(MAX_OUTFIT_ITEMS)];
    if model == 0 || kept.is_empty() {
        return OutfitSnapshot::default();
    }
    let mut out = OutfitSnapshot {
        model,
        hash: protagonist::appearance_hash(model, kept),
        count: kept.len() as u8,
        ..OutfitSnapshot::default()
    };
    for (dst, &(item, palette)) in out.items.iter_mut().zip(kept) {
        *dst = OutfitItemSnapshot { item, palette };
    }
    out
}

/// Classifies each `(item, palette)` pair for `model` using the title's read-only
/// handle lookups (`ModelSex`, `ItemHandlePalette`, `ItemHandle`) without applying
/// any layer, so [`outfit::OutfitSync`] can drop unapplicable entries and prioritize
/// visible missing garments before slicing to the 23/24 layer budget.
///
/// # Safety
/// On the script thread.
pub unsafe fn probe_outfit_item_kinds(model: u64, items: &[(u32, u32)]) -> Vec<outfit::ItemKind> {
    if model == 0 || items.is_empty() || !site(Site::ModelSex) || !site(Site::ItemHandle) || !site(Site::ItemHandlePalette) {
        return items
            .iter()
            .map(|&(_, pal)| if pal != 0 { outfit::ItemKind::DrawableWithPalette } else { outfit::ItemKind::Drawable })
            .collect();
    }
    // SAFETY: verified read-only handle lookup sites under `SCRIPT_LOCK`.
    unsafe {
        locked(|| {
            let sex = at::<unsafe extern "system" fn(u64) -> u32>(Site::ModelSex)(model);
            let mut out = Vec::with_capacity(items.len());
            for &(item, palette) in items {
                if item == 0 {
                    out.push(outfit::ItemKind::Unapplicable);
                    continue;
                }
                let mut handle = OutfitHandle::default();
                let mut matched_palette = false;
                if palette != 0 {
                    at::<unsafe extern "system" fn(*mut OutfitHandle, u32, u32, u32) -> *mut OutfitHandle>(Site::ItemHandlePalette)(
                        &mut handle,
                        item,
                        sex,
                        palette,
                    );
                    if handle.outfit != 0 {
                        matched_palette = true;
                    }
                }
                if handle.outfit == 0 {
                    at::<unsafe extern "system" fn(*mut OutfitHandle, u32, u32) -> *mut OutfitHandle>(Site::ItemHandle)(
                        &mut handle,
                        item,
                        sex,
                    );
                }
                let kind = if handle.outfit == 0 {
                    outfit::ItemKind::Unapplicable
                } else if matched_palette {
                    outfit::ItemKind::DrawableWithPalette
                } else if handle.flags & 0x0f == 1 {
                    outfit::ItemKind::Drawable
                } else {
                    outfit::ItemKind::Composite
                };
                out.push(kind);
            }
            out
        })
    }
}

/// Hands layered MetaPed clothing items (with optional palette swatches) to
/// `ApplyOutfit` (mode 1: one item, one layer) for an already-dressed
/// stand-in `ped`: `(handed, skipped, capped)`. Nothing is handed once the
/// person is at the title's layer cap ([`outfit::MAX_PED_LAYERS`]); whether
/// an item took is only known by reading the person back later.
///
/// # Safety
/// `ped` is an existing MetaPed person of `model`; on the script thread.
pub unsafe fn apply_appearance_items(ped: usize, model: u64, items: &[(u32, u32)]) -> (usize, usize, bool) {
    if !can_outfit_items() || model == 0 || items.is_empty() {
        return (0, items.len(), false);
    }
    let Some(entity) = read::<u32>(ped + ENTITY_NUMBER) else {
        return (0, items.len(), false);
    };
    crash::push(super::clock_ms() as u32, crash::phase::ENGINE_CALL, SITES[Site::ApplyOutfit as usize].1 as u64, items.len() as u64);
    // SAFETY: verified engine sites called under the script lock in the exact
    // sequence of build 1.0.2.1's own layered item path.
    unsafe {
        locked(|| {
            let comp = at::<unsafe extern "system" fn(u32) -> usize>(Site::MetaPedComp)(entity);
            if comp < 0x1_0000 {
                return (0, items.len(), false);
            }
            let sex = at::<unsafe extern "system" fn(u64) -> u32>(Site::ModelSex)(model);
            let mut handed = 0usize;
            let mut skipped = 0usize;
            for &(item, palette) in items {
                if item == 0 {
                    skipped += 1;
                    continue;
                }
                let layers = read::<u32>(comp + METAPED_LAYERS).unwrap_or(0);
                if outfit::layer_budget(layers) == 0 {
                    return (handed, items.len() - handed, true);
                }
                let mut handle = OutfitHandle::default();
                if palette != 0 {
                    at::<unsafe extern "system" fn(*mut OutfitHandle, u32, u32, u32) -> *mut OutfitHandle>(Site::ItemHandlePalette)(
                        &mut handle,
                        item,
                        sex,
                        palette,
                    );
                }
                if handle.outfit == 0 {
                    at::<unsafe extern "system" fn(*mut OutfitHandle, u32, u32) -> *mut OutfitHandle>(Site::ItemHandle)(
                        &mut handle,
                        item,
                        sex,
                    );
                }
                if handle.outfit == 0 {
                    skipped += 1;
                    continue;
                }
                let layer_types = read::<usize>(comp + METAPED_LAYER_TYPES).unwrap_or(0);
                if site(Site::LayerPriority)
                    && layer_types >= 0x1_0000
                    && layers <= 64
                    && (layers == 0 || readable(layer_types, layers as usize))
                {
                    at::<unsafe extern "system" fn(u32, usize, *mut OutfitHandle)>(Site::LayerPriority)(layers, layer_types, &mut handle);
                } else {
                    handle.flags = (handle.flags & !0x00ff_0000) | (0x0f << 16);
                }
                let mut token = [0u32; 4];
                let none = Zeroes::default();
                at::<unsafe extern "system" fn(*mut [u32; 4], usize, u8, *const OutfitHandle, u8, *const Zeroes)>(Site::ApplyOutfit)(
                    &mut token, ped, 1, &handle, 2, &none,
                );
                handed += 1;
            }
            (handed, skipped, false)
        })
    }
}

/// The model number for a model key.
///
/// # Safety
/// On the script thread.
pub unsafe fn model_number(key: u64) -> Option<u32> {
    if !site(Site::ModelId) || key == 0 {
        return None;
    }
    let mut number = NO_MODEL;
    // SAFETY: the title's own lookup; the second try is its "any kind" way.
    unsafe {
        let find = at::<unsafe extern "system" fn(u64, *mut u32, u32)>(Site::ModelId);
        find(key, &mut number, 0);
        if number & NO_MODEL == NO_MODEL {
            find(key, &mut number, 1);
        }
    }
    (number & NO_MODEL != NO_MODEL).then_some(number)
}

/// A character model held in memory for a stand-in, mirror, or role switch.
/// Requested through the title's script commands (`RequestModel`,
/// `HasModelLoaded`, `SetModelAsNoLongerNeeded`), respecting the global
/// in-flight streaming cap and always releasing on completion, timeout, or drop.
#[derive(Debug, Default)]
pub struct ModelHold {
    model: u64,
    asked: bool,
    tracked: bool,
}

impl ModelHold {
    pub fn from_parts(model: u64, asked: bool) -> ModelHold {
        ModelHold { model, asked, tracked: false }
    }

    /// Consumes the hold without running [`Drop`] (used when a state machine
    /// tracks the raw `(model, asked)` pair and releases explicitly later).
    pub fn into_raw_asked(mut self) -> bool {
        let asked = self.asked;
        self.model = 0;
        self.asked = false;
        self.tracked = false;
        asked
    }

    /// # Safety
    /// On the script thread.
    pub unsafe fn ask(model: u64) -> ModelHold {
        // SAFETY: script commands on the script thread.
        unsafe {
            let loaded = call(Native::HasModelLoaded, Args::new().cell(model)).is_some_and(|r| r[0] as u8 != 0);
            if loaded || model == 0 {
                return ModelHold { model, asked: false, tracked: false };
            }
            if !begin_model_load(model) {
                return ModelHold::default();
            }
            call(Native::RequestModel, Args::new().cell(model).flag(false));
            ModelHold { model, asked: true, tracked: true }
        }
    }

    /// # Safety
    /// As [`ModelHold::ask`].
    pub unsafe fn loaded(&mut self) -> bool {
        let ok = self.model != 0 && unsafe { call(Native::HasModelLoaded, Args::new().cell(self.model)).is_some_and(|r| r[0] as u8 != 0) };
        if ok && self.tracked {
            finish_model_load(self.model);
            self.tracked = false;
        }
        ok
    }

    /// # Safety
    /// As [`ModelHold::ask`].
    pub unsafe fn release(&mut self) {
        let model = self.model;
        let asked = self.asked;
        let tracked = self.tracked;
        self.model = 0;
        self.asked = false;
        self.tracked = false;
        if tracked && model != 0 {
            finish_model_load(model);
        }
        if asked && model != 0 {
            // SAFETY: script command on the script thread.
            unsafe { call(Native::SetModelAsNoLongerNeeded, Args::new().cell(model)) };
        }
    }
}

impl Drop for ModelHold {
    fn drop(&mut self) {
        if self.tracked && self.model != 0 {
            finish_model_load(self.model);
            self.tracked = false;
        }
        if self.asked && self.model != 0 && in_script_thread() {
            // SAFETY: running inside `locked` on the title's script thread.
            unsafe { call(Native::SetModelAsNoLongerNeeded, Args::new().cell(self.model)) };
        }
        self.model = 0;
        self.asked = false;
    }
}

/// Makes a person of model `number` at `pos` facing `heading`, dressed in
/// `outfit` (falling back to `PickOutfit`, then `fallback_outfit`), in the
/// world and idle.
///
/// # Safety
/// On the script thread; [`can_people`]; the model is loaded.
pub unsafe fn make_person(number: u32, pos: [f32; 3], heading: f32, outfit: u32, fallback_outfit: u32) -> Option<(usize, DressOutcome)> {
    let ext_usage = script_entity_ext_pool_usage();
    if !crate::shield::script_ext_allows_alloc(ext_usage, crate::shield::SCRIPT_EXT_RESERVE_CRITICAL) {
        static GUARDED: AtomicU32 = AtomicU32::new(0);
        if GUARDED.fetch_add(1, Ordering::Relaxed) < 5 {
            log!("shield: deferred make_person ({number:#x}) — script ext pool {ext_usage:?}");
        }
        return None;
    }
    crash::push(super::clock_ms() as u32, crash::phase::ENGINE_CALL, SITES[Site::CreatePed as usize].1 as u64, u64::from(number));
    let matrix = Matrix(layout::upright(pos, heading));
    let mut record = PedRecord([0; 0x180]);
    // SAFETY: the title's own functions, each begun as known, called as the
    // recipe calls them, under the script lock.
    unsafe {
        locked(|| {
            at::<unsafe extern "system" fn(*mut PedRecord, *const u32, *const Matrix) -> *mut u8>(Site::PedParams)(&mut record, &number, &matrix);
            record.mark_as_script_ped();
            let ped = at::<unsafe extern "system" fn(*mut PedRecord) -> usize>(Site::CreatePed)(&mut record);
            if ped < 0x1_0000 {
                return None;
            }
            if site(Site::RandomVariation) {
                at::<unsafe extern "system" fn(usize, u32, u32)>(Site::RandomVariation)(ped, 0, 0);
            }
            at::<unsafe extern "system" fn(usize, u32, u32, u32, u64, u8)>(Site::AddToWorld)(ped, 0, 0, 0, 0, 0);
            let outcome = dress(ped, outfit, fallback_outfit);
            at::<unsafe extern "system" fn(usize)>(Site::ResetAlpha)(ped);
            if site(Site::ClearTasks) {
                at::<unsafe extern "system" fn(usize)>(Site::ClearTasks)(ped);
            }
            Some((ped, outcome))
        })
    }
}

/// Gives a MetaPed person an outfit (without one it has no body to draw).
unsafe fn dress(ped: usize, outfit: u32, fallback_outfit: u32) -> DressOutcome {
    if ![Site::MetaPedData, Site::PickOutfit, Site::ApplyOutfit].iter().all(|s| site(*s)) {
        return DressOutcome::MissingSites;
    }
    let (Some(entity), Some(model)) = (read::<u32>(ped + ENTITY_NUMBER), read::<usize>(ped + ENTITY_MODEL)) else {
        return DressOutcome::UnreadablePed;
    };
    let Some(number) = read::<u32>(model + MODEL_NUMBER) else {
        return DressOutcome::UnreadablePed;
    };
    // SAFETY: the title's own functions, begun as known, with a ped it just made.
    unsafe {
        if at::<unsafe extern "system" fn(u32) -> usize>(Site::MetaPedData)(entity) < 0x1_0000 {
            return DressOutcome::NoMetaPedData;
        }
        let mut handle = OutfitHandle::default();
        let mut outcome = DressOutcome::NoOutfitHandle;
        if outfit != 0 && site(Site::LookupOutfit) {
            at::<unsafe extern "system" fn(*mut OutfitHandle, u32, u32) -> *mut OutfitHandle>(Site::LookupOutfit)(&mut handle, number, outfit);
            if handle.outfit != 0 {
                outcome = DressOutcome::AppliedRequested(outfit);
            }
        }
        if handle.outfit == 0 {
            at::<unsafe extern "system" fn(*mut OutfitHandle, u32, *const u8) -> *mut OutfitHandle>(Site::PickOutfit)(
                &mut handle,
                number,
                std::ptr::null(),
            );
            if handle.outfit != 0 {
                outcome = DressOutcome::AppliedPicked;
            }
        }
        if handle.outfit == 0 && fallback_outfit != 0 && fallback_outfit != outfit && site(Site::LookupOutfit) {
            at::<unsafe extern "system" fn(*mut OutfitHandle, u32, u32) -> *mut OutfitHandle>(Site::LookupOutfit)(
                &mut handle,
                number,
                fallback_outfit,
            );
            if handle.outfit != 0 {
                outcome = DressOutcome::AppliedFallback(fallback_outfit);
            }
        }
        if handle.outfit == 0 {
            return DressOutcome::NoOutfitHandle;
        }
        let mut token = [0u32; 4];
        let none = Zeroes::default();
        at::<unsafe extern "system" fn(*mut [u32; 4], usize, u8, *const OutfitHandle, u8, *const Zeroes)>(Site::ApplyOutfit)(
            &mut token, ped, 2, &handle, 0, &none,
        );
        outcome
    }
}

/// Read-only lookup of an entity record's unique entity number (`[entity + ENTITY_NUMBER]`,
/// verified across vehicle and ped records in build `1.0.2.1`).
pub fn entity_number(entity: usize) -> Option<u32> {
    if !readable(entity, 0x100) {
        return None;
    }
    read::<u32>(entity + ENTITY_NUMBER)
}

/// Strictly read-only world position decoded directly from `[entity + ENTITY_POS]` (`+0x70`,
/// verified via `GetEntityCoords` `0x3c0_9d00` -> `0x035_01b0` -> `0x4dc_3790` across all
/// `CEntity` subclasses: `CVehicle`, `CPed`, and `CObject` in build `1.0.2.1`).
///
/// Pre-filtering distant pool records with `entity_pos` avoids allocating `SCRIPT_REF_POOL`
/// handles via `script_id` for out-of-range entities.
pub fn entity_pos(entity: usize) -> Option<[f32; 3]> {
    if entity < 0x1_0000 || !readable(entity + layout::ENTITY_POS, 16) {
        return None;
    }
    let raw = read::<[u8; 16]>(entity + layout::ENTITY_POS)?;
    layout::decode_entity_pos(raw)
}

/// Checks whether `entity` is already marked deleting or pending destruction, matching
/// build `1.0.2.1`'s `FUN_144ef4040` and `FUN_144ef3fe0` (`+0xb0 & 1`, `PedDestroyComp +0x10 & 2`
/// / `+0x14 & 3`, `VehDestroyComp +0x6a0 & 4` / `+0x6a4 & 1`). Fails closed (`true`) if the
/// record or required destroy component cannot be read.
///
/// Caller must already hold `SCRIPT_LOCK` on the script thread.
unsafe fn is_entity_being_destroyed_locked(entity: usize) -> bool {
    if entity < 0x1_0000 || !readable(entity, layout::ENTITY_DELETING_OFF + 1) {
        return true;
    }
    if read::<u8>(entity + layout::ENTITY_DELETING_OFF).is_none_or(|b| b & layout::ENTITY_DELETING_BIT != 0) {
        return true;
    }
    let Some(kind) = read::<u8>(entity + ENTITY_KIND) else {
        return true;
    };
    let Some(entity_num) = read::<u32>(entity + ENTITY_NUMBER) else {
        return true;
    };
    if kind == layout::KIND_PED && site(Site::PedDestroyComp) {
        // SAFETY: verified destroy component lookup under `SCRIPT_LOCK`.
        let comp = unsafe { at::<unsafe extern "system" fn(u32) -> usize>(Site::PedDestroyComp)(entity_num) };
        if comp < 0x1_0000 {
            return true;
        }
        let state = read::<u32>(comp + layout::PED_DESTROY_STATE_OFF);
        let flags = read::<u32>(comp + layout::PED_DESTROY_FLAG_OFF);
        return state.is_none_or(|s| s & layout::PED_DESTROY_STATE_DELETING_BIT != 0)
            || flags.is_none_or(|f| f & 0x3 != 0);
    }
    if kind == KIND_VEHICLE && site(Site::VehDestroyComp) {
        // SAFETY: verified destroy component lookup under `SCRIPT_LOCK`.
        let comp = unsafe { at::<unsafe extern "system" fn(u32) -> usize>(Site::VehDestroyComp)(entity_num) };
        if comp < 0x1_0000 {
            return true;
        }
        let state = read::<u32>(comp + layout::VEH_DESTROY_STATE_OFF);
        let flags = read::<u32>(comp + layout::VEH_DESTROY_FLAG_OFF);
        return state.is_none_or(|s| s & layout::VEH_DESTROY_STATE_DELETING_BIT != 0)
            || flags.is_none_or(|f| f & 0x1 != 0);
    }
    false
}

/// Strictly read-only check for whether `entity` is deleting or pending destruction
/// (`FUN_144ef4040` / `FUN_144ef3fe0`). Fails closed (`true`) when unreadable.
///
/// # Safety
/// On the script thread.
pub unsafe fn is_entity_being_destroyed(entity: usize) -> bool {
    // SAFETY: verified lookups under `SCRIPT_LOCK`.
    unsafe { locked(|| is_entity_being_destroyed_locked(entity)) }
}

/// Verifies that `IS_PED_GETTING_INTO_A_VEHICLE` and `GET_VEHICLE_PED_IS_ENTERING`
/// will not null-dereference `[PedFromNumber(num) + 0x650]` inside `FUN_142146630` (`+0x2146676`).
/// Fails closed (`false`) whenever the ped, its extensible holder, or task tree is unavailable.
///
/// # Safety
/// On the script thread.
pub unsafe fn ped_vehicle_entry_query_safe(id: Entity) -> bool {
    if id == [0, 0] || !site(Site::ResolvePed) || !site(Site::PedFromNumber) {
        return false;
    }
    // SAFETY: verified sites under `SCRIPT_LOCK`, read-only pointer checks only.
    unsafe {
        locked(|| {
            let Some(ped) = ped_of(id) else {
                return false;
            };
            let being_destroyed = is_entity_being_destroyed_locked(ped);
            let Some(number) = read::<u32>(ped + ENTITY_NUMBER) else {
                return false;
            };
            let holder = at::<unsafe extern "system" fn(u32) -> usize>(Site::PedFromNumber)(number);
            let has_holder = holder >= 0x1_0000;
            let has_task_tree = has_holder
                && read::<usize>(holder + layout::PED_INTEL).is_some_and(|p| p >= 0x1_0000 && readable(p, 0x40));
            crate::shield::can_query_ped_vehicle_entry(true, has_holder, has_task_tree, being_destroyed)
        })
    }
}

/// Evaluates build `1.0.2.1` `SetEntityHealth` safety if `id` resolves to a live ped
/// (`None` if `id` is not a ped, e.g. a vehicle or absent handle).
///
/// # Safety
/// On the script thread.
unsafe fn ped_health_guard_if_ped(id: Entity, require_existing_comp: bool) -> Option<bool> {
    if id == [0, 0] || !site(Site::ResolvePed) {
        return None;
    }
    // SAFETY: verified ECS component lookups under `SCRIPT_LOCK`, read-only memory checks only.
    unsafe {
        locked(|| {
            let ped = ped_of(id)?;
            let mut st = crate::shield::PedHealthGuardState {
                has_live_ped: true,
                ..crate::shield::PedHealthGuardState::default()
            };
            let Some(num) = read::<u32>(ped + ENTITY_NUMBER) else {
                return Some(false);
            };
            let ent_deleting = read::<u8>(ped + layout::ENTITY_DELETING_OFF)
                .is_none_or(|b| b & layout::ENTITY_DELETING_BIT != 0);
            st.being_destroyed = ent_deleting;
            if site(Site::PedDestroyComp) {
                let dcomp = at::<unsafe extern "system" fn(u32) -> usize>(Site::PedDestroyComp)(num);
                if dcomp >= 0x1_0000 && readable(dcomp, layout::PED_DESTROY_COMP_MIN_BYTES) {
                    st.has_destroy_comp = true;
                    if read::<u32>(dcomp + layout::PED_DESTROY_STATE_OFF)
                        .is_none_or(|s| s & layout::PED_DESTROY_STATE_DELETING_BIT != 0)
                    {
                        st.being_destroyed = true;
                    }
                    if read::<u32>(dcomp + layout::PED_DESTROY_FLAG_OFF).is_none_or(|f| f & 0x3 != 0) {
                        st.pending_destroy = true;
                    }
                }
            }
            if site(Site::PedFromNumber) {
                let holder = at::<unsafe extern "system" fn(u32) -> usize>(Site::PedFromNumber)(num);
                st.has_ped_holder = holder >= 0x1_0000;
            }
            if site(Site::PedHealthComp) {
                let hcomp = at::<unsafe extern "system" fn(u32) -> usize>(Site::PedHealthComp)(num);
                if hcomp >= 0x1_0000 {
                    st.has_health_comp = true;
                    st.health_inner_valid = read::<usize>(hcomp + layout::PED_HEALTH_INNER_OFF).is_some_and(|inner| {
                        inner >= 0x1_0000 && readable(inner + layout::PED_HEALTH_INNER_STAT_OFF, 8)
                    });
                }
            }
            Some(crate::shield::can_set_ped_health(st, require_existing_comp))
        })
    }
}

/// Whether `SET_ENTITY_HEALTH` can be invoked safely on ped `id` without tripping
/// `+0x1a44954` (`FUN_141a448f0` null-deref on unattached `PedHealthComp` `0x15`).
/// When `require_existing_comp` is `true`, also requires component `0x15` to already exist.
///
/// # Safety
/// On the script thread.
pub unsafe fn can_set_ped_health(id: Entity, require_existing_comp: bool) -> bool {
    // SAFETY: as this function's.
    unsafe { ped_health_guard_if_ped(id, require_existing_comp) }.unwrap_or(false)
}

/// Whether `id` already carries `POP_TYPE_MISSION` (`7`) in `[entity + 0xe8] >> 18 & 0xf`
/// (`FUN_141852bb0`). Used only inside the critical-reserve `SetEntityAsMissionEntity` path
/// so `release_mission_entity` can still hand off and release already-pinned entities.
///
/// # Safety
/// On the script thread.
unsafe fn is_entity_already_mission(id: Entity) -> bool {
    if id == [0, 0] {
        return false;
    }
    // SAFETY: on the script thread; strictly read-only record lookup.
    let rec = unsafe { locked(|| ped_of(id)) }.or_else(|| unsafe { vehicle_record_of(id) });
    let Some(rec) = rec else {
        return false;
    };
    read::<u32>(rec + layout::ENTITY_POP_TYPE_WORD)
        .is_some_and(|w| ((w >> layout::ENTITY_POP_TYPE_SHIFT) & layout::ENTITY_POP_TYPE_MASK) == layout::POP_TYPE_MISSION)
}

/// Checks whether `entity` can be cleanly enqueued for deferred destruction,
/// distinguishing ready entities from already-deleting/already-pending or
/// non-destroyable records using only verified build `1.0.2.1` flags.
///
/// # Safety
/// `entity` is a live record; on the script thread.
pub unsafe fn destroy_readiness(entity: usize) -> crate::pool::DestroyReadiness {
    use crate::pool::DestroyReadiness;

    let Some(entity_num) = entity_number(entity) else {
        return DestroyReadiness::NotDestroyable;
    };
    if read::<u8>(entity + layout::ENTITY_DELETING_OFF).is_some_and(|b| b & layout::ENTITY_DELETING_BIT != 0) {
        return DestroyReadiness::AlreadyPending;
    }
    match layout::destroy_route(entity_num) {
        layout::DestroyRoute::Vehicle => {
            if !site(Site::Destroy) {
                return DestroyReadiness::NotDestroyable;
            }
            if !site(Site::VehDestroyComp) {
                return DestroyReadiness::Ready;
            }
            // SAFETY: verified vehicle destroy component lookup under script lock.
            unsafe {
                locked(|| {
                    let comp = at::<unsafe extern "system" fn(u32) -> usize>(Site::VehDestroyComp)(entity_num);
                    if comp < 0x1_0000 {
                        return DestroyReadiness::NotDestroyable;
                    }
                    if read::<u32>(comp + layout::VEH_DESTROY_STATE_OFF)
                        .is_some_and(|s| s & layout::VEH_DESTROY_STATE_DELETING_BIT != 0)
                    {
                        return DestroyReadiness::AlreadyPending;
                    }
                    match read::<u32>(comp + layout::VEH_DESTROY_FLAG_OFF) {
                        Some(f) if f & 0x1 != 0 => DestroyReadiness::AlreadyPending,
                        Some(_) => DestroyReadiness::Ready,
                        None => DestroyReadiness::NotDestroyable,
                    }
                })
            }
        }
        layout::DestroyRoute::Ped => {
            if !site(Site::DestroyPed) {
                return DestroyReadiness::NotDestroyable;
            }
            if !site(Site::PedDestroyComp) {
                return DestroyReadiness::Ready;
            }
            // SAFETY: verified ped destroy component lookup under script lock.
            unsafe {
                locked(|| {
                    let comp = at::<unsafe extern "system" fn(u32) -> usize>(Site::PedDestroyComp)(entity_num);
                    if comp < 0x1_0000 {
                        return DestroyReadiness::NotDestroyable;
                    }
                    if read::<u32>(comp + layout::PED_DESTROY_STATE_OFF)
                        .is_some_and(|s| s & layout::PED_DESTROY_STATE_DELETING_BIT != 0)
                    {
                        return DestroyReadiness::AlreadyPending;
                    }
                    match read::<u32>(comp + layout::PED_DESTROY_FLAG_OFF) {
                        Some(f) if f & 0x3 != 0 => DestroyReadiness::AlreadyPending,
                        Some(_) => DestroyReadiness::Ready,
                        None => DestroyReadiness::NotDestroyable,
                    }
                })
            }
        }
        layout::DestroyRoute::Unsupported => DestroyReadiness::NotDestroyable,
    }
}

/// Takes an entity out of the world through its own type-verified deferred-destroy
/// queue (vehicles -> `Site::Destroy`, peds -> `Site::DestroyPed`), guarding against
/// null or already-queued destroy components and returning the exact [`crate::pool::DestroyOutcome`].
///
/// # Safety
/// `entity` is still there; on the script thread.
pub unsafe fn destroy_checked(entity: usize) -> crate::pool::DestroyOutcome {
    use crate::pool::DestroyOutcome;

    let Some(entity_num) = entity_number(entity) else {
        return DestroyOutcome::NotDestroyable;
    };
    if read::<u8>(entity + layout::ENTITY_DELETING_OFF).is_some_and(|b| b & layout::ENTITY_DELETING_BIT != 0) {
        return DestroyOutcome::AlreadyPending;
    }
    match layout::destroy_route(entity_num) {
        layout::DestroyRoute::Vehicle => {
            if !site(Site::Destroy) {
                return DestroyOutcome::NotDestroyable;
            }
            // SAFETY: verified vehicle destroy component lookup + vehicle deferred-destroy queue under script lock.
            unsafe {
                locked(|| {
                    if site(Site::VehDestroyComp) {
                        let comp = at::<unsafe extern "system" fn(u32) -> usize>(Site::VehDestroyComp)(entity_num);
                        if comp < 0x1_0000 {
                            return DestroyOutcome::NotDestroyable;
                        }
                        if read::<u32>(comp + layout::VEH_DESTROY_STATE_OFF)
                            .is_some_and(|s| s & layout::VEH_DESTROY_STATE_DELETING_BIT != 0)
                        {
                            return DestroyOutcome::AlreadyPending;
                        }
                        match read::<u32>(comp + layout::VEH_DESTROY_FLAG_OFF) {
                            Some(f) if f & 0x1 != 0 => return DestroyOutcome::AlreadyPending,
                            None => return DestroyOutcome::NotDestroyable,
                            Some(_) => {}
                        }
                    }
                    crash::push(
                        super::clock_ms() as u32,
                        crash::phase::ENGINE_CALL,
                        SITES[Site::Destroy as usize].1 as u64,
                        entity as u64,
                    );
                    at::<unsafe extern "system" fn(usize, u8)>(Site::Destroy)(entity, 0);
                    DestroyOutcome::Queued
                })
            }
        }
        layout::DestroyRoute::Ped => {
            if !site(Site::DestroyPed) {
                return DestroyOutcome::NotDestroyable;
            }
            // SAFETY: verified ped destroy component lookup + ped group/vehicle detach + ped deferred-destroy queue under script lock.
            unsafe {
                locked(|| {
                    if site(Site::PedDestroyComp) {
                        let comp = at::<unsafe extern "system" fn(u32) -> usize>(Site::PedDestroyComp)(entity_num);
                        if comp < 0x1_0000 {
                            return DestroyOutcome::NotDestroyable;
                        }
                        if read::<u32>(comp + layout::PED_DESTROY_STATE_OFF)
                            .is_some_and(|s| s & layout::PED_DESTROY_STATE_DELETING_BIT != 0)
                        {
                            return DestroyOutcome::AlreadyPending;
                        }
                        match read::<u32>(comp + layout::PED_DESTROY_FLAG_OFF) {
                            Some(f) if f & 0x3 != 0 => return DestroyOutcome::AlreadyPending,
                            None => return DestroyOutcome::NotDestroyable,
                            Some(_) => {}
                        }
                    }
                    crash::push(
                        super::clock_ms() as u32,
                        crash::phase::ENGINE_CALL,
                        SITES[Site::DestroyPed as usize].1 as u64,
                        entity as u64,
                    );
                    at::<unsafe extern "system" fn(usize, u8)>(Site::DestroyPed)(entity, 1);
                    DestroyOutcome::Queued
                })
            }
        }
        layout::DestroyRoute::Unsupported => DestroyOutcome::NotDestroyable,
    }
}

/// Fire-and-forget wrapper around [`destroy_checked`] for teardown paths.
///
/// # Safety
/// `entity` is still there; on the script thread.
pub unsafe fn destroy(entity: usize) {
    // SAFETY: delegated directly to `destroy_checked` on the script thread.
    let _ = unsafe { destroy_checked(entity) };
}

/// Whether direct C++ weapon acquisition (`SubmitWeaponAcq`, zero script-VM GC promise)
/// is available in this build.
pub fn can_weapons() -> bool {
    layout::WEAPONS.iter().all(|s| site(*s))
}

/// Grants `weapon` directly into `ped`'s inventory via the title's own C++ weapon
/// acquisition transaction (`GetPedInventoryComp` + `SubmitWeaponAcq`), completely
/// bypassing `GIVE_WEAPON_TO_PED`'s async script-VM GC promise.
///
/// # Safety
/// On the script thread; `ped` exists.
pub unsafe fn acquire_weapon(ped: Entity, weapon: u32) -> bool {
    if weapon == 0 || !can_weapons() {
        return false;
    }
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 {
        return false;
    }
    // SAFETY: verified C++ inventory & transaction sites called under `SCRIPT_LOCK`.
    unsafe {
        locked(|| {
            let Some(ped_ptr) = ped_of(ped) else { return false };
            let Some(entity_num) = read::<u32>(ped_ptr + ENTITY_NUMBER) else { return false };
            let inv = at::<unsafe extern "system" fn(u32) -> usize>(Site::GetPedInventoryComp)(entity_num);
            if inv < 0x1_0000 || !readable(inv + layout::INVENTORY_QUEUE, 0x20) {
                return false;
            }
            let invalid_tx = read::<u32>(base + layout::INVALID_TX_SENTINEL).unwrap_or(u32::MAX);
            let mut tx = invalid_tx;
            let mut req = layout::WeaponAcqRequest::new(weapon);
            let mut callbacks = layout::WeaponAcqCallbacks::default();
            crash::push(
                super::clock_ms() as u32,
                crash::phase::ENGINE_CALL,
                SITES[Site::SubmitWeaponAcq as usize].1 as u64,
                u64::from(weapon),
            );
            at::<unsafe extern "system" fn(usize, *mut u32, *mut layout::WeaponAcqRequest, *mut layout::WeaponAcqCallbacks)>(
                Site::SubmitWeaponAcq,
            )(inv + layout::INVENTORY_QUEUE, &raw mut tx, &raw mut req, &raw mut callbacks);
            tx != invalid_tx
        })
    }
}

// ---- melee action results ----

/// The latest non-zero action hash read from an unarmed swing in this game: a
/// runtime-verified fallback for stand-ins whose sender sent none.
static LAST_OBSERVED_MELEE_ACTION: AtomicU32 = AtomicU32::new(0);

fn melee_action_sites() -> bool {
    layout::MELEE_ACTIONS.iter().all(|s| site(*s))
}

/// Reads a ped's native on-foot locomotion stance (`0=stand, 1=crouch, 2=stealth, 3=alert, 4=prone`)
/// from the verified ped locomotion component (`0x4d9_f7c0`, `+0x14` current / `+0x18` target).
/// Strictly read-only and bounds-checked; returns `None` if the site or component is unavailable.
///
/// # Safety
/// On the script thread.
pub unsafe fn ped_loco_stance(ped: Entity) -> Option<u32> {
    if !site(Site::PedLocoFromNumber) {
        return None;
    }
    unsafe {
        locked(|| {
            let ped_ptr = ped_of(ped)?;
            let number = read::<u32>(ped_ptr + ENTITY_NUMBER)?;
            let loco = at::<unsafe extern "system" fn(u32) -> usize>(Site::PedLocoFromNumber)(number);
            if loco < 0x1_0000 || !readable(loco, 0x20) {
                return None;
            }
            let cur = read::<u32>(loco + 0x14)?;
            let tgt = read::<u32>(loco + 0x18)?;
            if cur <= 4 {
                if cur == 0 && (1..=4).contains(&tgt) {
                    Some(tgt)
                } else {
                    Some(cur)
                }
            } else {
                None
            }
        })
    }
}

/// The action-result hash `ped` is performing right now (0: none, or unreadable),
/// read the way the title's own melee-action query reads it.
///
/// # Safety
/// On the script thread.
pub unsafe fn active_melee_action_hash(ped: Entity) -> u32 {
    if !melee_action_sites() {
        return 0;
    }
    // SAFETY: called under `SCRIPT_LOCK` just like `IS_PED_PERFORMING_MELEE_ACTION` (`+0x4bd_1310`),
    // with each pointer checked readable before dereferencing.
    unsafe {
        locked(|| {
            let Some(ped_ptr) = ped_of(ped) else { return 0 };
            let Some(number) = read::<u32>(ped_ptr + ENTITY_NUMBER) else { return 0 };
            let wrap = at::<unsafe extern "system" fn(u32) -> usize>(Site::PedFromNumber)(number);
            if wrap < 0x1_0000 {
                return 0;
            }
            let Some(intel) = read::<usize>(wrap + layout::PED_INTEL) else { return 0 };
            // The task finder reads `[intel + 0x10]` and on.
            if intel < 0x1_0000 || !readable(intel, 0x40) {
                return 0;
            }
            let task = at::<unsafe extern "system" fn(usize) -> usize>(Site::FindMeleeActionTask)(intel);
            if task < 0x1_0000 {
                return 0;
            }
            let Some(result) = read::<usize>(task + layout::MELEE_TASK_RESULT) else { return 0 };
            if result < 0x1_0000 {
                return 0;
            }
            read::<u32>(result + layout::ACTION_RESULT_HASH).unwrap_or(0)
        })
    }
}

/// Remembers `hash`, read from an unarmed swing, as the fallback action for stand-ins.
pub fn observe_unarmed_melee_action(hash: u32) {
    if hash != 0 {
        LAST_OBSERVED_MELEE_ACTION.store(hash, Ordering::Relaxed);
    }
}

/// Fault-tolerant, read-only memory view for [`crate::task_tree`] walks.
struct LiveTaskMem {
    base: usize,
    size: usize,
}

impl crate::task_tree::TaskMem for LiveTaskMem {
    fn ptr(&self, at: usize) -> Option<usize> {
        read::<usize>(at).filter(|p| *p >= 0x1_0000)
    }
    fn u32(&self, at: usize) -> Option<u32> {
        read::<u32>(at)
    }
    fn image_rva(&self, addr: usize) -> Option<u32> {
        (self.base != 0 && addr >= self.base && addr - self.base < self.size).then(|| (addr - self.base) as u32)
    }
}

/// Strictly read-only snapshot of `ped`'s native task trees (`None` when unavailable).
/// Never calls into the title beyond the same holder lookup the melee-action read uses.
///
/// # Safety
/// On the script thread.
pub unsafe fn task_tree_snapshot(ped: Entity) -> Option<crate::task_tree::TaskTreeSnapshot> {
    if !layout::TASK_TREE_SITES.iter().all(|s| site(*s)) {
        return None;
    }
    let mem = LiveTaskMem { base: BASE.load(Ordering::Relaxed), size: SIZE.load(Ordering::Relaxed) };
    if mem.base == 0 || mem.size == 0 {
        return None;
    }
    // SAFETY: under `SCRIPT_LOCK` like the title's own task queries; every read is fault-tolerant.
    unsafe {
        locked(|| {
            let ped_ptr = ped_of(ped)?;
            let number = read::<u32>(ped_ptr + ENTITY_NUMBER)?;
            let holder = at::<unsafe extern "system" fn(u32) -> usize>(Site::PedFromNumber)(number);
            if holder < 0x1_0000 {
                return None;
            }
            Some(crate::task_tree::walk_all(&mem, holder))
        })
    }
}

/// Latest non-zero movement clipset hash observed while the local player was crouched:
/// gives real crouch-walking even when replaying older recordings without `mflag::CLIPSET`.
static LAST_OBSERVED_CROUCH_CLIPSET: AtomicU32 = AtomicU32::new(0);

pub fn observe_crouch_clipset(hash: u32) {
    if hash != 0 {
        LAST_OBSERVED_CROUCH_CLIPSET.store(hash, Ordering::Relaxed);
    }
}

pub fn cached_crouch_clipset() -> u32 {
    LAST_OBSERVED_CROUCH_CLIPSET.load(Ordering::Relaxed)
}

/// Active movement clipset hash on `ped` (`CPedMotionData +0x218`, else highest non-zero
/// entry in `+0x58..+0x78`; `0` when default/none or unreadable).
///
/// # Safety
/// On the script thread.
pub unsafe fn ped_movement_clipset(ped: Entity) -> u32 {
    if !layout::PED_MOTION_DATA.iter().all(|s| site(*s)) {
        return 0;
    }
    // SAFETY: called under `SCRIPT_LOCK` with verified RVAs/prologues (`ResolvePed` & `GetPedMotionData`),
    // using safe memory reads for every dereference.
    unsafe {
        locked(|| {
            let Some(ped_ptr) = ped_of(ped) else { return 0 };
            let Some(number) = read::<u32>(ped_ptr + ENTITY_NUMBER) else { return 0 };
            let motion = at::<unsafe extern "system" fn(u32) -> usize>(Site::GetPedMotionData)(number);
            if motion < 0x1_0000 {
                return 0;
            }
            if let Some(ov) = read::<u32>(motion + layout::PED_MOTION_OVERRIDE_CLIPSET)
                && ov != 0
            {
                return ov;
            }
            for slot in (0..layout::PED_MOTION_STACK_LEN).rev() {
                let off = layout::PED_MOTION_STACK_CLIPSETS + slot * 4;
                if let Some(h) = read::<u32>(motion + off)
                    && h != 0
                {
                    return h;
                }
            }
            0
        })
    }
}

/// The title's action-result table, checked readable as its lookup reads it (0: none).
unsafe fn action_table() -> usize {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 {
        return 0;
    }
    let Some(mgr) = read::<usize>(base + layout::ACTION_MGR) else { return 0 };
    if mgr < 0x1_0000 {
        return 0;
    }
    let Some(table) = read::<usize>(mgr + layout::ACTION_TABLE) else { return 0 };
    if table < 0x1_0000 || !readable(table, layout::ACTION_TABLE_COUNT + 2) {
        return 0;
    }
    let count = read::<u16>(table + layout::ACTION_TABLE_COUNT).unwrap_or(0) as usize;
    let entries = read::<usize>(table + layout::ACTION_TABLE_ENTRIES).unwrap_or(0);
    if count == 0 || count > 16_384 || entries < 0x1_0000 || !readable(entries, count * 16) {
        return 0;
    }
    table
}

/// The action hash a stand-in's swing should play: `preferred` (the sender's live hash),
/// else the last unarmed one seen here, else the title's default human swings, the first
/// the title's own action table knows; 0 when none is known (never a random entry).
///
/// # Safety
/// On the script thread.
pub unsafe fn resolve_melee_action_hash(preferred: u32) -> u32 {
    if !site(Site::LookupActionResult) {
        return 0;
    }
    // SAFETY: called under `SCRIPT_LOCK` like `TASK_MELEE` (`+0x44c_761f`); table checked readable.
    unsafe {
        locked(|| {
            let table = action_table();
            if table == 0 {
                return 0;
            }
            let lookup = at::<unsafe extern "system" fn(usize, u32) -> usize>(Site::LookupActionResult);
            crate::combat::pick_melee_action(
                preferred,
                LAST_OBSERVED_MELEE_ACTION.load(Ordering::Relaxed),
                &layout::DEFAULT_HUMAN_MELEE_ACTIONS,
                |hash| lookup(table, hash) >= 0x1_0000,
            )
        })
    }
}

// ---- scripts & live pool telemetry ----

/// The number of the script whose command is ridden on now.
///
/// # Safety
/// On the script thread.
pub unsafe fn script_now() -> Option<u32> {
    if !site(Site::ScriptNow) {
        return None;
    }
    let mut number = 0u32;
    // SAFETY: the title's own function, which writes the running script's number.
    unsafe { at::<unsafe extern "system" fn(*mut u32)>(Site::ScriptNow)(&raw mut number) };
    (number != 0).then_some(number)
}

/// Whether a script runs on the calling thread, as the title's own
/// `ScriptNow` reads it (thread-local script slot, then its state): safe on
/// any thread, where a thread without a script reads `Some(false)`. `None`
/// when that function was not found in this build.
pub fn on_script_thread() -> Option<bool> {
    if !site(Site::ScriptNow) {
        return None;
    }
    // SAFETY: `ScriptNow` reads the thread-local script slot and returns 0
    // without touching anything else when the calling thread has no script.
    Some(unsafe { script_now() }.is_some())
}

/// Whether the title's pause menu, world map, or frontend settings screen is
/// currently open (build `1.0.2.1`): used so [`crate::mission::StoryWatch`] never
/// mistakes opening `Esc` / Map for a story cutscene (`pflag::IN_CUTSCENE`).
pub fn is_pause_or_frontend_active() -> bool {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if base == 0 || size == 0 {
        return false;
    }
    if site(Site::PauseMenuActive) {
        // SAFETY: `CPauseMenu::IsActive` acquires its own internal lock and reads `.data` flags.
        let active = unsafe { at::<unsafe extern "system" fn() -> u8>(Site::PauseMenuActive)() };
        if active != 0 {
            return true;
        }
    }
    if layout::UI_FRONTEND_ACTIVE < size && read::<u8>(base + layout::UI_FRONTEND_ACTIVE).is_some_and(|b| b != 0) {
        return true;
    }
    if layout::UI_STATE_MGR + 8 <= size
        && let Some(mgr) = read::<usize>(base + layout::UI_STATE_MGR).filter(|p| *p >= 0x1_0000)
        && read::<u32>(mgr + layout::UI_STATE_OFFSET) == Some(layout::UI_STATE_PAUSE_MENU)
    {
        return true;
    }
    false
}

/// Releases any already-held `CPauseMenu` or Frontend `StartUserPause` handle via
/// `fwTimer::EndUserPause` when transitioning into live multiplayer.
///
/// # Safety
/// The verified `1.0.2.1` image is mapped at `BASE`.
pub unsafe fn release_active_menu_pauses() {
    if !site(Site::EndUserPause) {
        return;
    }
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if base == 0 {
        return;
    }
    for rva in [layout::CPAUSE_HANDLE, layout::FRONTEND_PAUSE_HANDLE] {
        if rva + 8 <= size && read::<usize>(base + rva).is_some_and(|h| h != 0) {
            // SAFETY: `EndUserPause` acquires `fwTimer`'s pause spinlock (`+0x744_6280`),
            // frees the handle if non-null, and zeroes `*(base + rva)`.
            unsafe {
                at::<unsafe extern "system" fn(*mut usize)>(Site::EndUserPause)((base + rva) as *mut usize);
            }
        }
    }
}

/// Switches `fwTimer`'s time-scale slot combine mode (`Site::SetTimeScaleCombineMode`):
/// `true` (`1` = MAX) prevents weapon/radio wheels from slowing simulation time in
/// live co-op; `false` (`0` = MIN) restores normal single-player slow-motion.
///
/// # Safety
/// The verified `1.0.2.1` image is mapped at `BASE`.
pub unsafe fn set_time_scale_combine_mode(no_slow_mo: bool) -> bool {
    if !site(Site::SetTimeScaleCombineMode) {
        return false;
    }
    let mode = crate::pause::time_scale_combine_mode(no_slow_mo);
    // SAFETY: verified 7-byte setter (`mov [rip+...], ecx ; ret`) in build 1.0.2.1.
    unsafe {
        at::<unsafe extern "system" fn(u32)>(Site::SetTimeScaleCombineMode)(mode);
    }
    true
}

/// The model key of an entity's model record.
pub fn model_key(entity: usize) -> Option<u64> {
    let model: usize = read(entity + ENTITY_MODEL)?;
    read::<u64>(model + MODEL_KEY).filter(|k| *k != 0)
}

// ---- vehicles ----

/// Whether proxies can be asked for in this build (the request site, the
/// lock, destroy, script ids and a sane vehicle pool).
pub fn can_vehicles() -> bool {
    layout::VEHICLES.iter().all(|s| site(*s)) && CAN_ID.load(Ordering::Relaxed) && VEHICLE_POOL + 8 <= SIZE.load(Ordering::Relaxed)
}

/// The vehicle type field of the model of the vehicle record `entity`, when
/// that model is a vehicle's (`[model_info + 0x1DC]`).
pub fn vehicle_type_of_record(entity: usize) -> Option<u32> {
    let model: usize = read(entity + ENTITY_MODEL)?;
    let kind: u8 = read(model + layout::MODEL_KIND_OFFSET)?;
    if kind & layout::MODEL_KIND_MASK != layout::MODEL_KIND_VEHICLE {
        return None;
    }
    read::<u32>(model + layout::VEHICLE_TYPE_OFFSET)
}

/// How vehicles of `model` move: the title's own `IS_THIS_MODEL_A_*`
/// commands first, else the vehicle type of one of that model in the world.
///
/// # Safety
/// On the script thread.
pub unsafe fn vehicle_kind_of_model(model: u64) -> Option<coop_proto::VehicleKind> {
    use coop_proto::VehicleKind;
    if model == 0 {
        return None;
    }
    let questions = [
        (Native::IsThisModelABoat, VehicleKind::Boat),
        (Native::IsThisModelAHeli, VehicleKind::Air),
        (Native::IsThisModelAPlane, VehicleKind::Air),
        (Native::IsThisModelABike, VehicleKind::Bike),
        (Native::IsThisModelABicycle, VehicleKind::Bike),
        (Native::IsThisModelAQuadbike, VehicleKind::Ground),
        (Native::IsThisModelACar, VehicleKind::Ground),
    ];
    for (n, kind) in questions {
        // SAFETY: as this function's; each takes the 64-bit model key alone.
        if unsafe { call(n, Args::new().cell(model)) }.is_some_and(|r| r[0] as u8 != 0) {
            return Some(kind);
        }
    }
    let mut found = None;
    // SAFETY: as this function's.
    unsafe {
        each_vehicle(|record| {
            if found.is_none() && model_key(record) == Some(model) {
                found = vehicle_type_of_record(record);
            }
        });
    }
    found.and_then(VehicleKind::from_vehicle_type)
}

static DISCOVERED_HELIS: Mutex<Option<(Vec<u64>, usize)>> = Mutex::new(None);
type PedCatalogState = Option<(Vec<(u64, u8)>, Option<usize>)>;
type PedRosterState = Option<(Vec<u64>, Option<usize>, Option<std::time::SystemTime>)>;

/// Cached live-discovered playable ped models `(model_key, sex_tag)` from `CModelInfo`
/// plus the currently active 0-based cursor (`None` until first selection).
static DISCOVERED_PEDS: Mutex<PedCatalogState> = Mutex::new(None);
/// Optional user-saved character roster loaded from `larp-coop-roster.txt` beside the IPC file.
static USER_ROSTER: Mutex<PedRosterState> = Mutex::new(None);

/// Scans build `1.0.2.1`'s live `CModelInfo` registry (`0x76d_5cd0` / `0x76d_5c98`, verified
/// from `Site::ModelId` `0x0bf_810`, `0x4e9_29d0`, and `IsThisModelAHeli` `0x213_bd70`) once,
/// verifies every candidate with `IsThisModelAHeli` + `IsModelValid`, and cycles through the
/// verified helicopter model keys on each call: returns `(model_key, 1_based_idx, total)`.
///
/// # Safety
/// On the script thread.
pub unsafe fn next_discovered_heli_model() -> Option<(u64, usize, usize)> {
    {
        let mut guard = DISCOVERED_HELIS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref models, ref mut cursor)) = *guard
            && !models.is_empty()
        {
            let idx = *cursor % models.len();
            let model = models[idx];
            *cursor = (idx + 1) % models.len();
            return Some((model, idx + 1, models.len()));
        }
    }

    if !site(Site::ModelId) || !site(Site::LockEnter) || !site(Site::LockLeave) {
        return None;
    }
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if base == 0 || layout::MODEL_INFO_HT_BUCKETS + 8 > size {
        return None;
    }
    let mut candidates = unsafe {
        locked(|| {
            let num_buckets = read::<u32>(base + layout::MODEL_INFO_HT_BUCKETS)? as usize;
            let ptr_array = read::<usize>(base + layout::MODEL_INFO_PTRS)?;
            let stride = read::<u32>(base + layout::MODEL_INFO_STRIDE)? as usize;
            let bitmap = read::<usize>(base + layout::MODEL_INFO_BITMAP)?;
            if num_buckets == 0 || num_buckets > 65_536 || ptr_array < 0x1_0000 || bitmap < 0x1_0000 || !(8..=256).contains(&stride) {
                return None;
            }
            let ht_base = base + layout::MODEL_INFO_HT_BASE;
            let mut found = Vec::new();
            for b in 0..num_buckets {
                let bucket = ht_base + layout::MODEL_INFO_HT_BUCKET_START + b * layout::MODEL_INFO_HT_BUCKET_STRIDE;
                if bucket + layout::MODEL_INFO_HT_BUCKET_STRIDE > base + size {
                    break;
                }
                let Some(count) = read::<u32>(bucket + layout::MODEL_INFO_HT_COUNT_OFF).map(|c| c as usize) else {
                    continue;
                };
                if count == 0 || count > 4096 {
                    continue;
                }
                let (Some(keys_ptr), Some(indices_ptr)) =
                    (read::<usize>(bucket + layout::MODEL_INFO_HT_KEYS_OFF), read::<usize>(bucket + layout::MODEL_INFO_HT_INDICES_OFF))
                else {
                    continue;
                };
                if keys_ptr < 0x1_0000 || indices_ptr < 0x1_0000 {
                    continue;
                }
                for j in 0..count {
                    let Some(raw_idx) = read::<u32>(indices_ptr + j * 4) else {
                        continue;
                    };
                    let idx = raw_idx & layout::MODEL_INFO_INDEX_MASK;
                    if idx == layout::MODEL_INFO_INDEX_MASK {
                        continue;
                    }
                    let Some(bm_byte) = read::<u8>(bitmap + (idx >> 3) as usize) else {
                        continue;
                    };
                    if (bm_byte >> (idx & 7)) & 1 == 0 {
                        continue;
                    }
                    let Some(mi) = read::<usize>(ptr_array + (idx as usize) * stride) else {
                        continue;
                    };
                    if mi < 0x1_0000 {
                        continue;
                    }
                    let Some(kind) = read::<u8>(mi + layout::MODEL_KIND_OFFSET) else {
                        continue;
                    };
                    if kind & layout::MODEL_KIND_MASK != layout::MODEL_KIND_VEHICLE {
                        continue;
                    }
                    if read::<u32>(mi + layout::VEHICLE_TYPE_OFFSET) != Some(layout::VEHICLE_TYPE_HELI) {
                        continue;
                    }
                    if let Some(hash) = read::<u64>(keys_ptr + j * 8).filter(|&h| h > 0xffff) {
                        found.push(hash);
                    }
                }
            }
            Some(found)
        })
    }?;
    candidates.sort_unstable();
    candidates.dedup();

    // Double-verify every discovered key through the title's own `IsThisModelAHeli` + `IsModelValid`.
    let mut verified = Vec::with_capacity(candidates.len());
    for hash in candidates {
        // SAFETY: script thread; both natives take the 64-bit model key alone.
        let is_heli = unsafe { call(Native::IsThisModelAHeli, Args::new().cell(hash)) }.is_some_and(|r| r[0] as u8 != 0);
        let is_valid = unsafe { call(Native::IsModelValid, Args::new().cell(hash)) }.is_some_and(|r| r[0] as u8 != 0);
        if is_heli && is_valid {
            verified.push(hash);
        }
    }
    if verified.is_empty() {
        return None;
    }
    let first = verified[0];
    let total = verified.len();
    let next_cursor = usize::from(total > 1);
    let mut guard = DISCOVERED_HELIS.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((verified, next_cursor));
    Some((first, 1, total))
}

/// Scans build `1.0.2.1`'s live `CModelInfo` registry once for playable ped models
/// (`kind & 7 == MODEL_KIND_PED`), excludes protagonists and the non-playable placeholder,
/// double-verifies each key with `IsModelValid`, and tags sex (`b'M'`, `b'F'`, or `b'U'`)
/// by self-calibrating `Site::ModelSex` against the two known protagonists.
///
/// # Safety
/// On the script thread.
pub unsafe fn ensure_ped_catalog() -> usize {
    {
        let guard = DISCOVERED_PEDS.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref models, _)) = *guard {
            return models.len();
        }
    }
    if !site(Site::ModelId) || !site(Site::LockEnter) || !site(Site::LockLeave) {
        return 0;
    }
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if base == 0 || layout::MODEL_INFO_HT_BUCKETS + 8 > size {
        return 0;
    }
    let Some(mut candidates) = (unsafe {
        locked(|| {
            let num_buckets = read::<u32>(base + layout::MODEL_INFO_HT_BUCKETS)? as usize;
            let ptr_array = read::<usize>(base + layout::MODEL_INFO_PTRS)?;
            let stride = read::<u32>(base + layout::MODEL_INFO_STRIDE)? as usize;
            let bitmap = read::<usize>(base + layout::MODEL_INFO_BITMAP)?;
            if num_buckets == 0 || num_buckets > 65_536 || ptr_array < 0x1_0000 || bitmap < 0x1_0000 || !(8..=256).contains(&stride) {
                return None;
            }
            let ht_base = base + layout::MODEL_INFO_HT_BASE;
            let mut found = Vec::new();
            for b in 0..num_buckets {
                let bucket = ht_base + layout::MODEL_INFO_HT_BUCKET_START + b * layout::MODEL_INFO_HT_BUCKET_STRIDE;
                if bucket + layout::MODEL_INFO_HT_BUCKET_STRIDE > base + size {
                    break;
                }
                let Some(count) = read::<u32>(bucket + layout::MODEL_INFO_HT_COUNT_OFF).map(|c| c as usize) else {
                    continue;
                };
                if count == 0 || count > 4096 {
                    continue;
                }
                let (Some(keys_ptr), Some(indices_ptr)) =
                    (read::<usize>(bucket + layout::MODEL_INFO_HT_KEYS_OFF), read::<usize>(bucket + layout::MODEL_INFO_HT_INDICES_OFF))
                else {
                    continue;
                };
                if keys_ptr < 0x1_0000 || indices_ptr < 0x1_0000 {
                    continue;
                }
                for j in 0..count {
                    let Some(raw_idx) = read::<u32>(indices_ptr + j * 4) else {
                        continue;
                    };
                    let idx = raw_idx & layout::MODEL_INFO_INDEX_MASK;
                    if idx == layout::MODEL_INFO_INDEX_MASK {
                        continue;
                    }
                    let Some(bm_byte) = read::<u8>(bitmap + (idx >> 3) as usize) else {
                        continue;
                    };
                    if (bm_byte >> (idx & 7)) & 1 == 0 {
                        continue;
                    }
                    let Some(mi) = read::<usize>(ptr_array + (idx as usize) * stride) else {
                        continue;
                    };
                    if mi < 0x1_0000 {
                        continue;
                    }
                    let Some(kind) = read::<u8>(mi + layout::MODEL_KIND_OFFSET) else {
                        continue;
                    };
                    if kind & layout::MODEL_KIND_MASK != layout::MODEL_KIND_PED {
                        continue;
                    }
                    if let Some(hash) = read::<u64>(keys_ptr + j * 8).filter(|&h| {
                        h > 0xffff
                            && crate::protagonist::is_playable_model(h)
                            && h != crate::protagonist::MODEL_PRIMARY
                            && h != crate::protagonist::MODEL_SECONDARY
                    }) {
                        found.push(hash);
                    }
                }
            }
            Some(found)
        })
    }) else {
        return 0;
    };
    candidates.sort_unstable();
    candidates.dedup();

    // Self-calibrate ModelSex against the two known story protagonists (male vs female).
    let sex_ref = if site(Site::ModelSex) {
        unsafe {
            locked(|| {
                let f = at::<unsafe extern "system" fn(u64) -> u32>(Site::ModelSex);
                let s_pri = f(crate::protagonist::MODEL_PRIMARY) & 1;
                let s_sec = f(crate::protagonist::MODEL_SECONDARY) & 1;
                (s_pri != s_sec).then_some((s_pri, s_sec))
            })
        }
    } else {
        None
    };

    let mut verified: Vec<(u64, u8)> = Vec::with_capacity(candidates.len());
    for hash in candidates {
        // SAFETY: script thread; `IsModelValid` takes the 64-bit model key alone.
        let is_valid = unsafe { call(Native::IsModelValid, Args::new().cell(hash)) }.is_some_and(|r| r[0] as u8 != 0);
        if !is_valid {
            continue;
        }
        let sex_tag = if let Some((s_pri, s_sec)) = sex_ref {
            let s = unsafe { locked(|| at::<unsafe extern "system" fn(u64) -> u32>(Site::ModelSex)(hash) & 1) };
            if s == s_pri {
                b'M'
            } else if s == s_sec {
                b'F'
            } else {
                b'U'
            }
        } else {
            b'U'
        };
        verified.push((hash, sex_tag));
    }
    let total = verified.len();
    if total == 0 {
        return 0;
    }
    let mut guard = DISCOVERED_PEDS.lock().unwrap_or_else(|e| e.into_inner());
    *guard = Some((verified, None));
    total
}

/// Returns a snapshot of verified non-protagonist playable ped model keys from the
/// discovered build catalog (running the one-time scan if not yet cached).
///
/// # Safety
/// On the script thread.
#[allow(dead_code)]
pub unsafe fn discovered_ped_models() -> Vec<u64> {
    // SAFETY: as this function's.
    if unsafe { ensure_ped_catalog() } == 0 {
        return Vec::new();
    }
    let guard = DISCOVERED_PEDS.lock().unwrap_or_else(|e| e.into_inner());
    guard
        .as_ref()
        .map(|(v, _)| v.iter().map(|(k, _)| *k).collect())
        .unwrap_or_default()
}

/// Writes the discovered playable ped catalog to `path` (`<hex_key> <M|F|U>` per line)
/// so `coop-launcher` can display the full searchable/scrollable list.
///
/// # Safety
/// On the script thread.
pub unsafe fn export_ped_catalog(path: &std::path::Path) -> Option<usize> {
    // SAFETY: as this function's.
    let total = unsafe { ensure_ped_catalog() };
    if total == 0 {
        return None;
    }
    let snapshot: Vec<(u64, u8)> = {
        let guard = DISCOVERED_PEDS.lock().unwrap_or_else(|e| e.into_inner());
        guard.as_ref().map(|(v, _)| v.clone()).unwrap_or_default()
    };
    if snapshot.is_empty() {
        return None;
    }
    let mut buf = String::with_capacity(snapshot.len() * 22 + 32);
    buf.push_str("# larp-coop ped catalog v1\n");
    for (key, sex) in &snapshot {
        use std::fmt::Write;
        let _ = writeln!(buf, "{key:#018x} {}", *sex as char);
    }
    let tmp = path.with_extension("txt.tmp");
    if std::fs::write(&tmp, &buf).is_ok() {
        let _ = std::fs::rename(&tmp, path).or_else(|_| std::fs::write(path, &buf));
    } else {
        let _ = std::fs::write(path, &buf);
    }
    Some(snapshot.len())
}

/// Reloads the user's saved character roster (`larp-coop-roster.txt`) beside the IPC file
/// whenever its modification time changes, verifying each key with `IsModelValid`.
///
/// # Safety
/// On the script thread.
pub unsafe fn refresh_user_roster(path: &std::path::Path) {
    let Ok(meta) = std::fs::metadata(path) else {
        let mut guard = USER_ROSTER.lock().unwrap_or_else(|e| e.into_inner());
        *guard = None;
        return;
    };
    let mtime = meta.modified().ok();
    {
        let guard = USER_ROSTER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((_, _, prev_mtime)) = *guard
            && mtime.is_some()
            && prev_mtime == mtime
        {
            return;
        }
    }
    let Ok(raw) = std::fs::read_to_string(path) else { return };
    let mut keys = Vec::new();
    for line in raw.lines() {
        let tok = line.split_whitespace().next().unwrap_or("");
        if tok.is_empty() || tok.starts_with('#') {
            continue;
        }
        let hex = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X")).unwrap_or(tok);
        let Ok(key) = u64::from_str_radix(hex, 16) else { continue };
        if key == 0 || keys.contains(&key) || !crate::protagonist::is_playable_model(key) {
            continue;
        }
        // SAFETY: script thread; `IsModelValid` checks the 64-bit model key.
        let valid = unsafe { call(Native::IsModelValid, Args::new().cell(key)) }.is_some_and(|r| r[0] as u8 != 0);
        if valid {
            keys.push(key);
        }
    }
    let mut guard = USER_ROSTER.lock().unwrap_or_else(|e| e.into_inner());
    if keys.is_empty() {
        *guard = None;
    } else {
        let prev_cur = guard.as_ref().and_then(|(_, c, _)| *c).filter(|&i| i < keys.len());
        *guard = Some((keys, prev_cur, mtime));
    }
}

/// Steps backward (`step < 0`), forward (`step > 0`), or randomly (`step == 0`) through the
/// user's saved roster (if present) or else the full discovered playable ped catalog:
/// returns `(model_key, 1_based_idx, total)`.
///
/// # Safety
/// On the script thread.
#[allow(dead_code)]
pub unsafe fn step_discovered_ped_model(step: i32, rand_seed: u64) -> Option<(u64, usize, usize)> {
    {
        let mut rguard = USER_ROSTER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref models, ref mut cursor, _)) = *rguard
            && !models.is_empty()
        {
            let len = models.len();
            let next_idx = pick_step_index(len, *cursor, step, rand_seed);
            *cursor = Some(next_idx);
            return Some((models[next_idx], next_idx + 1, len));
        }
    }
    // SAFETY: as this function's.
    if unsafe { ensure_ped_catalog() } == 0 {
        return None;
    }
    let mut guard = DISCOVERED_PEDS.lock().unwrap_or_else(|e| e.into_inner());
    let (models, cursor) = guard.as_mut()?;
    let len = models.len();
    if len == 0 {
        return None;
    }
    let next_idx = pick_step_index(len, *cursor, step, rand_seed);
    *cursor = Some(next_idx);
    Some((models[next_idx].0, next_idx + 1, len))
}

fn pick_step_index(len: usize, cursor: Option<usize>, step: i32, rand_seed: u64) -> usize {
    if step == 0 {
        let mut z = rand_seed.wrapping_add(0x9e37_79b9_7f4a_7c15);
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^= z >> 31;
        let mut pick = (z as usize) % len;
        if len > 1 && cursor == Some(pick) {
            pick = (pick + 1) % len;
        }
        pick
    } else if step > 0 {
        let s = (step as usize) % len;
        match cursor {
            None => 0,
            Some(c) => (c + s) % len,
        }
    } else {
        let s = (step.unsigned_abs() as usize) % len;
        match cursor {
            None => len - 1,
            Some(c) => (c + len - s) % len,
        }
    }
}

/// Syncs the roster/catalog cursor when switching directly to `model_key` and returns `(1_based_idx, total)` if found.
#[allow(dead_code)]
pub fn sync_discovered_ped_cursor(model_key: u64) -> Option<(usize, usize)> {
    let mut roster_hit = None;
    {
        let mut rguard = USER_ROSTER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref models, ref mut cursor, _)) = *rguard
            && let Some(idx) = models.iter().position(|&k| k == model_key)
        {
            *cursor = Some(idx);
            roster_hit = Some((idx + 1, models.len()));
        }
    }
    let mut guard = DISCOVERED_PEDS.lock().unwrap_or_else(|e| e.into_inner());
    let cat_hit = guard.as_mut().and_then(|(models, cursor)| {
        models.binary_search_by_key(&model_key, |&(k, _)| k).ok().map(|idx| {
            *cursor = Some(idx);
            (idx + 1, models.len())
        })
    });
    roster_hit.or(cat_hit)
}

/// Returns `(current_1_based_idx_or_0, total)` for in-game F1 menu display (prefers user roster when present).
pub fn ped_catalog_status() -> (usize, usize) {
    {
        let rguard = USER_ROSTER.lock().unwrap_or_else(|e| e.into_inner());
        if let Some((ref models, cur, _)) = *rguard
            && !models.is_empty()
        {
            return (cur.map_or(0, |c| c + 1), models.len());
        }
    }
    let guard = DISCOVERED_PEDS.lock().unwrap_or_else(|e| e.into_inner());
    match guard.as_ref() {
        Some((models, cur)) => (cur.map_or(0, |c| c + 1), models.len()),
        None => (0, 0),
    }
}

/// Finds the closest living human non-player NPC within `max_dist_m` of `my_pos`
/// (excluding `me` and any entity in `exclude`) and returns `(model_key, dist_m)`.
///
/// # Safety
/// On the script thread.
#[allow(dead_code)]
pub unsafe fn nearest_other_ped_model(me: Entity, my_pos: [f32; 3], exclude: &[Entity], max_dist_m: f32) -> Option<(u64, f32)> {
    let mut best: Option<(u64, f32)> = None;
    unsafe {
        each_ped(|rec| {
            let Some(id) = script_id(rec) else { return };
            if id == me || exclude.contains(&id) {
                return;
            }
            if call(Native::DoesEntityExist, Args::new().entity(id)).is_none_or(|r| r[0] as u8 == 0) {
                return;
            }
            if call(Native::IsEntityDead, Args::new().entity(id)).is_some_and(|r| r[0] as u8 != 0) {
                return;
            }
            if call(Native::IsPedHuman, Args::new().entity(id)).is_none_or(|r| r[0] as u8 == 0) {
                return;
            }
            if call(Native::IsPedAPlayer, Args::new().entity(id)).is_some_and(|r| r[0] as u8 != 0) {
                return;
            }
            let Some(model) = model_key(rec).filter(|&m| crate::protagonist::is_playable_model(m)) else {
                return;
            };
            let Some(r) = call(Native::GetEntityCoords, Args::new().entity(id).flag(true)) else {
                return;
            };
            let pos = [f32::from_bits(r[0] as u32), f32::from_bits(r[1] as u32), f32::from_bits(r[2] as u32)];
            if !pos.iter().all(|c| c.is_finite()) {
                return;
            }
            let d = ((pos[0] - my_pos[0]).powi(2) + (pos[1] - my_pos[1]).powi(2) + (pos[2] - my_pos[2]).powi(2)).sqrt();
            if d <= max_dist_m && best.is_none_or(|(_, bd)| d < bd) {
                best = Some((model, d));
            }
        });
    }
    best
}

/// Asks the title for a vehicle of `model` at `pos` facing `heading`
/// (radians); whether it took the request (status 5). The vehicle appears
/// in the pool a moment later.
///
/// # Safety
/// On the script thread; [`can_vehicles`]; the model is loaded.
pub unsafe fn ask_vehicle(model: u64, pos: [f32; 3], heading: f32) -> bool {
    if !can_vehicles() {
        return false;
    }
    if let Some((pend, cap)) = pending_vehicle_count()
        && pend >= layout::PENDING_VEH_GUARD
    {
        static WARNED: AtomicBool = AtomicBool::new(false);
        if !WARNED.swap(true, Ordering::Relaxed) {
            log!("vehicles: holding new vehicle requests (pending creation table {pend}/{cap} >= guard {})", layout::PENDING_VEH_GUARD);
        }
        return false;
    }
    let mut ask: VehicleAsk = layout::vehicle_ask(model, pos, heading);
    ask.parts = ask.parts_inline.as_ptr();
    let callbacks = [0u8; 0x60];
    let mut status = 0i32;
    crash::push(super::clock_ms() as u32, crash::phase::ENGINE_CALL, SITES[Site::VehicleRequest as usize].1 as u64, model);
    // SAFETY: the title's own request, begun as known, called as its own
    // callers do, under the script lock; the callbacks are empty.
    unsafe {
        locked(|| {
            at::<unsafe extern "system" fn(*const VehicleAsk, *const [u8; 0x60], *mut i32) -> u32>(Site::VehicleRequest)(&ask, &callbacks, &mut status)
        });
    }
    status == 5
}

/// Every vehicle of the world (records), from the title's vehicle pool.
///
/// # Safety
/// On the script thread.
pub unsafe fn each_vehicle(mut each: impl FnMut(usize)) {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if VEHICLE_POOL + 8 > size {
        return;
    }
    let Some(pool) = read::<usize>(base + VEHICLE_POOL) else { return };
    let Some(pool) = read::<Pool>(pool) else { return };
    let cap = pool.capacity as usize;
    let stride = pool.stride as usize;
    if !pool.sane_for_vehicles() || stride <= ENTITY_KIND || cap == 0 || cap > 4096 {
        return;
    }
    let mut slots_bytes = vec![0u8; 4 * cap];
    if !super::mem::read_into(pool.slots, &mut slots_bytes) {
        return;
    }
    for i in 0..cap {
        let off = 4 * i;
        let state = u32::from_le_bytes([slots_bytes[off], slots_bytes[off + 1], slots_bytes[off + 2], slots_bytes[off + 3]]);
        if !pool.in_use(state) {
            continue;
        }
        let record = pool.storage + i * stride;
        if read::<u8>(record + ENTITY_KIND) == Some(KIND_VEHICLE) {
            each(record);
        }
    }
}

/// Live `(steering, throttle, brake)` inputs read safely from Vehicle ECS Component `0x0C`
/// (`steering` in `[-1.0, 1.0]`, `throttle` in `[-1.0, 1.0]`, `brake` in `[0.0, 1.0]`),
/// falling back to `(0.0, 0.0, 0.0)` if any pointer or bounds check fails.
pub fn vehicle_controls(veh_ptr: usize) -> (f32, f32, f32) {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if veh_ptr < 0x1_0000
        || layout::ECS_COMP_META + 8 > size
        || layout::ECS_IDX_TABLE + 8 > size
        || layout::ECS_ROW_WIDTH + 4 > size
    {
        return (0.0, 0.0, 0.0);
    }
    let Some(entity_num) = read::<u32>(veh_ptr + ENTITY_NUMBER) else {
        return (0.0, 0.0, 0.0);
    };
    if entity_num & layout::ECS_VEH_ARCHETYPE_MASK != layout::ECS_VEH_ARCHETYPE {
        return (0.0, 0.0, 0.0);
    }
    let slot = (entity_num & layout::ECS_SLOT_MASK) as usize;
    let Some(row_width) = read::<u32>(base + layout::ECS_ROW_WIDTH).map(|w| w as usize) else {
        return (0.0, 0.0, 0.0);
    };
    if !(layout::ECS_COMP_VEH_CONTROL + 1..=0x400).contains(&row_width) {
        return (0.0, 0.0, 0.0);
    }
    let Some(idx_table) = read::<usize>(base + layout::ECS_IDX_TABLE).filter(|p| *p >= 0x1_0000) else {
        return (0.0, 0.0, 0.0);
    };
    let Some(idx_off) = slot.checked_mul(row_width).and_then(|v| v.checked_add(layout::ECS_COMP_VEH_CONTROL)).and_then(|v| v.checked_mul(2)) else {
        return (0.0, 0.0, 0.0);
    };
    let Some(comp_idx) = read::<u16>(idx_table.wrapping_add(idx_off)).filter(|&i| i != 0xffff) else {
        return (0.0, 0.0, 0.0);
    };
    let Some(comp_meta) = read::<usize>(base + layout::ECS_COMP_META).filter(|p| *p >= 0x1_0000) else {
        return (0.0, 0.0, 0.0);
    };
    let Some(pool_base) = read::<usize>(comp_meta + 0xc0).filter(|p| *p >= 0x1_0000) else {
        return (0.0, 0.0, 0.0);
    };
    let Some(pool_stride) = read::<usize>(comp_meta + 0xc8).filter(|s| (0x28..=0x4000).contains(s)) else {
        return (0.0, 0.0, 0.0);
    };
    let comp_ptr = pool_base.wrapping_add((comp_idx as usize).wrapping_mul(pool_stride));
    let Some(prop_count) = read::<u32>(comp_ptr + 0x1c).filter(|&n| n <= 64) else {
        return (0.0, 0.0, 0.0);
    };
    let Some(prop_ptr) = read::<usize>(comp_ptr + 0x20).filter(|p| *p >= 0x1_0000) else {
        return (0.0, 0.0, 0.0);
    };
    let prop_len = (prop_count as usize).saturating_mul(16);
    let mut prop_buf = [0u8; 64 * 16];
    if prop_len == 0 || prop_len > prop_buf.len() || !super::mem::read_into(prop_ptr, &mut prop_buf[..prop_len]) {
        return (0.0, 0.0, 0.0);
    }
    let mut steer = 0.0f32;
    let mut throttle = 0.0f32;
    let mut brake = 0.0f32;
    for i in 0..prop_count as usize {
        let base_off = i * 16;
        let key_lo = u32::from_le_bytes([prop_buf[base_off], prop_buf[base_off + 1], prop_buf[base_off + 2], prop_buf[base_off + 3]]);
        if key_lo != 0 {
            continue;
        }
        let key = u32::from_le_bytes([prop_buf[base_off + 4], prop_buf[base_off + 5], prop_buf[base_off + 6], prop_buf[base_off + 7]]);
        let val = f32::from_le_bytes([prop_buf[base_off + 8], prop_buf[base_off + 9], prop_buf[base_off + 10], prop_buf[base_off + 11]]);
        // Byte +0x0E (`[entry + 8 + 6]`): bits 0 or 1 indicate an active property value (`+0x4ec_2dfa`).
        let state = prop_buf[base_off + 14];
        if (state & 0x03) == 0 || !val.is_finite() {
            continue;
        }
        if key == layout::VEH_PROP_STEERING {
            steer = val.clamp(-1.0, 1.0);
        } else if key == layout::VEH_PROP_THROTTLE {
            throttle = val.clamp(-1.0, 1.0);
        } else if key == layout::VEH_PROP_BRAKE {
            brake = val.clamp(0.0, 1.0);
        }
    }
    (steer, throttle, brake)
}

/// Probes whether vehicle pool record `veh_ptr` owns a live ECS Component `0x0C`
/// (Vehicle Control). Fails closed ([`VehicleControlComp::Unknown`] or
/// [`VehicleControlComp::Absent`]) whenever the record, archetype, or lookup site is invalid.
///
/// # Safety
/// On the script thread.
pub unsafe fn vehicle_control_comp(veh_ptr: usize) -> VehicleControlComp {
    if veh_ptr < 0x1_0000 || !site(Site::GetVehControlComp) {
        return VehicleControlComp::Unknown;
    }
    let Some(entity_num) = read::<u32>(veh_ptr + ENTITY_NUMBER) else {
        return VehicleControlComp::Unknown;
    };
    if entity_num & layout::ECS_VEH_ARCHETYPE_MASK != layout::ECS_VEH_ARCHETYPE {
        return VehicleControlComp::Absent;
    }
    // SAFETY: called under `SCRIPT_LOCK` on the script thread with verified prologue.
    let comp = unsafe { locked(|| at::<unsafe extern "system" fn(u32) -> usize>(Site::GetVehControlComp)(entity_num)) };
    if comp < 0x1_0000 { VehicleControlComp::Absent } else { VehicleControlComp::Present }
}

/// Injects live per-frame `(steering, throttle, brake, handbrake)` control inputs into a
/// vehicle's ECS Component `0x0C` (`0x1002` script override flags, matching
/// `SET_VEHICLE_STEER_BIAS`) so proxies drive their wheels, drivetrain, and suspension
/// squat/dive natively without an idle AI driver dragging the handbrake.
///
/// Returns [`VehicleControlWrite::NoControlComponent`] or
/// [`VehicleControlWrite::UnknownOrUnavailable`] without writing when Component `0x0C` is
/// absent or unverified; callers must fail closed rather than falling back to unchecked
/// `SET_VEHICLE_STEER_BIAS` / `SET_VEHICLE_HANDBRAKE`.
///
/// # Safety
/// On the script thread.
pub unsafe fn set_vehicle_controls(veh_ptr: usize, steer: f32, throttle: f32, brake: f32, handbrake: f32) -> VehicleControlWrite {
    if veh_ptr < 0x1_0000 || !layout::VEHICLE_CONTROLS.iter().all(|s| site(*s)) {
        return VehicleControlWrite::UnknownOrUnavailable;
    }
    let Some(entity_num) = read::<u32>(veh_ptr + ENTITY_NUMBER) else {
        return VehicleControlWrite::UnknownOrUnavailable;
    };
    if entity_num & layout::ECS_VEH_ARCHETYPE_MASK != layout::ECS_VEH_ARCHETYPE {
        return VehicleControlWrite::NoControlComponent;
    }
    // SAFETY: called under `SCRIPT_LOCK` on the script thread with verified prologues;
    // `SetVehControlProp` clamps values internally and ignores unknown keys.
    unsafe {
        locked(|| {
            let comp = at::<unsafe extern "system" fn(u32) -> usize>(Site::GetVehControlComp)(entity_num);
            if comp < 0x1_0000 {
                return VehicleControlWrite::NoControlComponent;
            }
            let set = at::<unsafe extern "system" fn(usize, u64, *const [u32; 2], u32, u32)>(Site::SetVehControlProp);
            let write = |key: u32, val: f32, flags: u32| {
                let v = if val.is_finite() { val } else { 0.0 };
                let pair = [v.to_bits(), 0u32];
                set(comp, u64::from(key) << 32, &raw const pair, flags, 0);
            };
            // Engine vehicle driver (`0x140acb1d7..26d`) & `SetVehicleHandbrake` (`0x145299b5a`)
            // write `throttle`, `brake`, and `handbrake` with `flags = 0` (direct persistent set).
            // Using `0x1002` reverts to the idle AI ped's `brake/handbrake = 1.0` on alternate
            // 60+ FPS physics frames, locking all 4 wheels while moving.
            let steer_clamped = steer.clamp(-1.0, 1.0);
            write(layout::VEH_PROP_STEERING, steer_clamped, 0);
            write(layout::VEH_PROP_STEERING, steer_clamped, layout::VEH_CONTROL_OVERRIDE_FLAGS);
            write(layout::VEH_PROP_THROTTLE, throttle.clamp(-1.0, 1.0), 0);
            write(layout::VEH_PROP_BRAKE, brake.clamp(0.0, 1.0), 0);
            write(layout::VEH_PROP_HANDBRAKE, handbrake.clamp(0.0, 1.0), 0);
            VehicleControlWrite::Applied
        })
    }
}

/// Validates a cached vehicle pool record pointer against script handle `id`, falling back
/// to a fresh pool scan only if the cached record is absent or no longer backs `id`.
///
/// # Safety
/// On the script thread.
pub unsafe fn live_vehicle_record(cached_record: usize, id: Entity) -> Option<usize> {
    if id == [0, 0] {
        return None;
    }
    // SAFETY: as this function's.
    if cached_record >= 0x1_0000 && vehicle::record_matches_entity(cached_record, unsafe { script_id(cached_record) }, id) {
        return Some(cached_record);
    }
    unsafe { vehicle_record_of(id) }
}

/// Probes live local vehicle motion class and ECS Component `0x0C` presence directly from a
/// verified vehicle record, never silently assuming an unknown vehicle type is a car.
///
/// # Safety
/// On the script thread.
pub unsafe fn local_vehicle_caps(record: Option<usize>, fallback_model_kind: Option<coop_proto::VehicleKind>) -> LocalVehicleCaps {
    match record.filter(|&r| r >= 0x1_0000) {
        Some(rec) => {
            let known_kind = vehicle::resolve_live_vehicle_kind(vehicle_type_of_record(rec), fallback_model_kind);
            // SAFETY: as this function's.
            let control_comp = unsafe { vehicle_control_comp(rec) };
            LocalVehicleCaps::from_probes(known_kind, control_comp)
        }
        None => LocalVehicleCaps::from_probes(fallback_model_kind, VehicleControlComp::Unknown),
    }
}

/// Fail-closed wrapper for standalone `SET_VEHICLE_HANDBRAKE` calls (boarding hold, local
/// mute-freeze): invokes the native ONLY when the live vehicle record is verified to own
/// ECS Component `0x0C` ([`VehicleControlComp::Present`]).
///
/// # Safety
/// On the script thread.
pub unsafe fn set_vehicle_handbrake_safe(cached_record: Option<usize>, id: Entity, on: bool) -> bool {
    // SAFETY: as this function's.
    let Some(rec) = (unsafe { live_vehicle_record(cached_record.unwrap_or(0), id) }) else {
        return false;
    };
    let comp = unsafe { vehicle_control_comp(rec) };
    if !vehicle::should_invoke_handbrake_native(None, comp) {
        return false;
    }
    unsafe { call(Native::SetVehicleHandbrake, Args::new().entity(id).flag(on)) }.is_some()
}

/// Fail-closed control clear (`steer = throttle = brake = handbrake = 0.0`) on vehicle release,
/// handoff, or role transition. Uses verified ECS Component `0x0C` directly and never calls
/// unchecked `SET_VEHICLE_STEER_BIAS` or `SET_VEHICLE_HANDBRAKE` on absent/unknown vehicles.
///
/// # Safety
/// On the script thread.
pub unsafe fn clear_vehicle_controls_safe(cached_record: Option<usize>, id: Entity) -> VehicleControlWrite {
    // SAFETY: as this function's.
    let Some(rec) = (unsafe { live_vehicle_record(cached_record.unwrap_or(0), id) }) else {
        return VehicleControlWrite::UnknownOrUnavailable;
    };
    unsafe { set_vehicle_controls(rec, 0.0, 0.0, 0.0, 0.0) }
}

/// Finds the vehicle pool record backing script handle `id`.
///
/// # Safety
/// On the script thread.
pub unsafe fn vehicle_record_of(id: Entity) -> Option<usize> {
    let mut found = None;
    // SAFETY: as this function's.
    unsafe {
        each_vehicle(|r| {
            if found.is_none() && script_id(r) == Some(id) {
                found = Some(r);
            }
        });
    }
    found
}

/// Reads a vehicle's complete fitted visual recipe list (paint, finish, livery,
/// wheels, bumpers, roof, extras) from its `CVehicleAppearanceComponent` (read-only).
///
/// Returns `None` if the component site is unavailable or the fitted list is not
/// populated yet, letting callers fall back cleanly to the native 5-category query.
///
/// # Safety
/// On the script thread; `record` is a live vehicle pool record.
pub unsafe fn vehicle_fitted_recipes(record: usize) -> Option<Vec<u32>> {
    if !in_script_thread() || record < 0x1_0000 || !site(Site::VehAppearanceComp) {
        return None;
    }
    let entity_num = read::<u32>(record + ENTITY_NUMBER)?;
    if entity_num == 0 {
        return None;
    }
    // SAFETY: verified build 1.0.2.1 ECS component lookup (`0x4e6_8150`) under `SCRIPT_LOCK`,
    // with every pointer/length checked via `read`/`readable` before dereferencing.
    unsafe {
        locked(|| {
            let comp = at::<unsafe extern "system" fn(u32) -> usize>(Site::VehAppearanceComp)(entity_num);
            if comp < 0x1_0000 {
                return None;
            }
            let count = read::<u32>(comp + VEH_APP_FITTED_COUNT)? as usize;
            if count == 0 || count > 512 {
                return None;
            }
            let items_ptr = read::<usize>(comp + VEH_APP_FITTED_ITEMS)?;
            if items_ptr < 0x1_0000 || !readable(items_ptr, count * 8) {
                return None;
            }
            let mut out = Vec::with_capacity(count.min(coop_ipc::MAX_VEH_RECIPES));
            for i in 0..count {
                let item_ptr = read::<usize>(items_ptr + i * 8)?;
                if item_ptr < 0x1_0000 {
                    continue;
                }
                if let Some(hash) = read::<u32>(item_ptr + VEH_APP_ITEM_RECIPE_HASH)
                    && hash != 0
                {
                    out.push(hash);
                }
            }
            (!out.is_empty()).then_some(out)
        })
    }
}

/// Pure-native 5-category fallback (`PAINT1/2/3`, `PAINT1_TYPE`, `LIVERY`) via
/// `GET_VEHICLE_RECIPE_IN_CATEGORY`.
///
/// # Safety
/// On the script thread; `id` is a live vehicle script handle.
pub unsafe fn vehicle_category_recipes(id: Entity) -> Vec<u32> {
    let mut out = Vec::with_capacity(crate::veh_look::FALLBACK_CATEGORIES.len());
    for cat in crate::veh_look::FALLBACK_CATEGORIES {
        // SAFETY: verified 3-cell native (`0x5f92_5840_40af_fa8b`).
        if let Some(r) = unsafe { call(Native::GetVehicleRecipeInCategory, Args::new().entity(id).cell(u64::from(cat))) }
            && let Some(h) = crate::veh_look::is_valid_category_recipe(cat, r[0] as i32)
        {
            out.push(h);
        }
    }
    out
}

/// Captures a vehicle's visual variation as `(mode, raw_recipes)`, preferring the
/// complete fitted recipe list and falling back to the pure-native 5-category query.
///
/// # Safety
/// On the script thread; `id` is a live vehicle script handle (`record` may be `0`).
pub unsafe fn capture_vehicle_look(id: Entity, record: usize) -> Option<(u8, Vec<u32>)> {
    // SAFETY: validate cached record against live entity handle before inspecting component.
    let rec = unsafe { live_vehicle_record(record, id) };
    if let Some(r) = rec
        && let Some(full) = unsafe { vehicle_fitted_recipes(r) }
    {
        return Some((coop_proto::VEH_LOOK_FULL, full));
    }
    let fallback = unsafe { vehicle_category_recipes(id) };
    (!fallback.is_empty()).then_some((coop_proto::VEH_LOOK_CATEGORIES, fallback))
}

/// Applies the minimal recipe delta to make vehicle `id` visually match `target`.
///
/// Uses official `REMOVE_VEHICLE_RECIPE` / `ADD_VEHICLE_RECIPE` native script commands.
/// Returns `Some((removed_count, added_count))` on execution.
///
/// # Safety
/// On the script thread; `id` is a live vehicle script handle (`record` may be `0`).
pub unsafe fn apply_vehicle_look(id: Entity, record: usize, target: &crate::veh_look::DesiredLook) -> Option<(usize, usize)> {
    // SAFETY: validate cached record against live entity handle before inspecting component.
    let rec = unsafe { live_vehicle_record(record, id) };
    let (diff_mode, current) = if target.mode == coop_proto::VEH_LOOK_FULL {
        if let Some(r) = rec
            && let Some(full) = unsafe { vehicle_fitted_recipes(r) }
        {
            (coop_proto::VEH_LOOK_FULL, full)
        } else {
            // If current fitted list cannot be inspected yet, fall back to additive-only
            // so we never strip unknown base parts blindly.
            (coop_proto::VEH_LOOK_CATEGORIES, unsafe { vehicle_category_recipes(id) })
        }
    } else {
        (coop_proto::VEH_LOOK_CATEGORIES, unsafe { vehicle_category_recipes(id) })
    };

    let diff = crate::veh_look::plan_diff(diff_mode, &current, &target.recipes);
    for &r in &diff.remove {
        // SAFETY: verified 3-cell native (`0xbaf4_5734_dd93_7c4e`).
        let _ = unsafe { call(Native::RemoveVehicleRecipe, Args::new().entity(id).cell(u64::from(r))) };
    }
    for &r in &diff.add {
        // SAFETY: verified 3-cell native (`0xf8d9_720a_b963_3c40`).
        let _ = unsafe { call(Native::AddVehicleRecipe, Args::new().entity(id).cell(u64::from(r))) };
    }
    Some((diff.remove.len(), diff.add.len()))
}

/// Reads an entity's positive body-frame principal inertia `[Ix, Iy, Iz]` from its
/// live physics collider (`Site::GetEntityCollider` -> `[collider + 0x8]` `phInst*` ->
/// `Site::GetEntityLocalInertia`).
///
/// Used to feed exact `L_local = [Ix * d_wx, Iy * d_wy, Iz * d_wz]` into
/// `APPLY_FORCE_TO_ENTITY_CENTER_OF_MASS(..., local_frame = true, scale_by_inertia = false)`,
/// bypassing the build `1.0.2.1` `R * I_diag` sign flip at `0x3c2_b2e2`.
///
/// # Safety
/// On the script thread; `record` is a live entity record from the vehicle/ped pool.
pub unsafe fn entity_local_inertia(record: usize) -> Option<[f32; 3]> {
    if !in_script_thread()
        || record == 0
        || !site(Site::GetEntityCollider)
        || !site(Site::GetEntityLocalInertia)
        || !site(Site::LockEnter)
        || !site(Site::LockLeave)
    {
        return None;
    }
    let entity_num = read::<u32>(record + ENTITY_NUMBER)?;
    if entity_num == 0 {
        return None;
    }
    // SAFETY: called under `SCRIPT_LOCK` on the script thread with verified RVAs and prologues (`0x50b_b780` & `0x57_7660`).
    unsafe {
        locked(|| {
            let collider = at::<unsafe extern "system" fn(u32) -> usize>(Site::GetEntityCollider)(entity_num);
            if collider < 0x1_0000 {
                return None;
            }
            let ph_inst = read::<usize>(collider + 0x8)?;
            if ph_inst < 0x1_0000 {
                return None;
            }
            let mut out = [0.0f32; 4];
            at::<unsafe extern "system" fn(usize, *mut [f32; 4])>(Site::GetEntityLocalInertia)(ph_inst, &raw mut out);
            let inertia = [out[0].abs(), out[1].abs(), out[2].abs()];
            if inertia.iter().all(|v| v.is_finite() && (1.0..=5_000_000.0).contains(v)) {
                Some(inertia)
            } else {
                None
            }
        })
    }
}

/// Live `(used, capacity)` of the title's vehicle pool (`VEHICLE_POOL`).
///
/// # Safety
/// On the script thread.
pub unsafe fn vehicle_pool_fill() -> Option<(u32, u32)> {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if VEHICLE_POOL + 8 > size {
        return None;
    }
    let ptr = read::<usize>(base + VEHICLE_POOL)?;
    let pool = read::<Pool>(ptr)?;
    pool.sane_for_vehicles().then_some((pool.used, pool.capacity))
}

/// Strictly read-only `(script_vehicles, pending_vehicle_requests)` tracked against
/// build `1.0.2.1`'s hard 100-script-vehicle cap (`VEHICLE_SCRIPT_COUNT` + `VEHICLE_REQ_MGR + 0x64`).
pub fn script_vehicle_count() -> Option<(u32, u32)> {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if base == 0 || layout::VEHICLE_SCRIPT_COUNT + 4 > size {
        return None;
    }
    let script_vehs = read::<u32>(base + layout::VEHICLE_SCRIPT_COUNT).filter(|&n| n <= 4096)?;
    let pending = if layout::VEHICLE_REQ_MGR + 8 <= size {
        read::<usize>(base + layout::VEHICLE_REQ_MGR)
            .filter(|&p| p >= 0x1_0000)
            .and_then(|mgr| read::<u32>(mgr + layout::VEHICLE_REQ_PENDING_OFF))
            .filter(|&n| n <= 4096)
            .unwrap_or(0)
    } else {
        0
    };
    Some((script_vehs, pending))
}

/// Strictly read-only `(count, capacity)` of the world entity manager's pending
/// vehicle creation table (`WORLD_ENTITY_MGR + 0x3290`, capacity `100` in build 1.0.2.1).
pub fn pending_vehicle_count() -> Option<(u32, u32)> {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if base == 0 || layout::WORLD_ENTITY_MGR + 8 > size {
        return None;
    }
    let mgr = read::<usize>(base + layout::WORLD_ENTITY_MGR).filter(|&p| p >= 0x1_0000)?;
    let cap = read::<u32>(mgr + layout::PENDING_VEH_SET_OFF)?;
    if cap != layout::PENDING_VEH_CAP {
        return None;
    }
    let count = read::<u32>(mgr + layout::PENDING_VEH_SET_OFF + 4)?;
    Some((count, cap))
}

/// Strictly read-only `(used, capacity)` of the global script entity reference pool
/// (`SCRIPT_REF_POOL`, `+0x0c` cap, `+0x10` in-use in build 1.0.2.1).
pub fn script_ref_pool_usage() -> Option<(u32, u32)> {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if base == 0 || layout::SCRIPT_REF_POOL + 8 > size {
        return None;
    }
    let pool = read::<usize>(base + layout::SCRIPT_REF_POOL).filter(|&p| p >= 0x1_0000)?;
    let cap = read::<u32>(pool + 0x0c)?;
    let used = read::<u32>(pool + 0x10)?;
    (cap > 0 && cap <= 1_000_000 && used <= cap).then_some((used, cap))
}

/// Strictly read-only `(used, capacity, free_ok)` of `CScriptEntityExtension`
/// (`SCRIPT_ENTITY_EXT_POOL` = `DAT_147bc4fd8`, stride `0x78`), which backs
/// `Site::AddToWorld` and `SetEntityAsMissionEntity` (`FUN_140cb5900`).
pub fn script_entity_ext_pool_usage() -> Option<(u32, u32, bool)> {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if base == 0 || layout::SCRIPT_ENTITY_EXT_POOL + 8 > size {
        return None;
    }
    let ptr = read::<usize>(base + layout::SCRIPT_ENTITY_EXT_POOL).filter(|&p| p >= 0x1_0000)?;
    let pool = read::<Pool>(ptr)?;
    pool.sane_for_script_entity_ext().then_some((pool.used, pool.capacity, pool.has_free_slot()))
}

/// Live `(used, capacity)` of the title's person pool (`PED_POOL`).
///
/// # Safety
/// On the script thread.
pub unsafe fn ped_pool_fill() -> Option<(u32, u32)> {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if PED_POOL + 8 > size {
        return None;
    }
    let ptr = read::<usize>(base + PED_POOL)?;
    let pool = read::<Pool>(ptr)?;
    pool.sane_for_peds().then_some((pool.used, pool.capacity))
}

/// Every person of the world (records), from the title's person pool (`PED_POOL`).
///
/// # Safety
/// On the script thread.
pub unsafe fn each_ped(mut each: impl FnMut(usize)) {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if PED_POOL + 8 > size {
        return;
    }
    let Some(pool) = read::<usize>(base + PED_POOL) else { return };
    let Some(pool) = read::<Pool>(pool) else { return };
    let cap = pool.capacity as usize;
    let stride = pool.stride as usize;
    if !pool.sane_for_peds() || stride <= ENTITY_KIND || cap == 0 || cap > 8192 {
        return;
    }
    let mut slots_bytes = vec![0u8; 4 * cap];
    if !super::mem::read_into(pool.slots, &mut slots_bytes) {
        return;
    }
    for i in 0..cap {
        let off = 4 * i;
        let state = u32::from_le_bytes([slots_bytes[off], slots_bytes[off + 1], slots_bytes[off + 2], slots_bytes[off + 3]]);
        if !pool.in_use(state) {
            continue;
        }
        let record = pool.storage + i * stride;
        if read::<u8>(record + ENTITY_KIND) == Some(layout::KIND_PED) {
            each(record);
        }
    }
}

/// Dynamic world objects (`OBJECT_POOL`, kind `KIND_OBJECT`) within `max_xy_m` horizontally
/// and `max_dz_m` vertically of `center`. Decodes packed entity positions directly in memory
/// so distant objects never allocate script handles.
///
/// # Safety
/// On the script thread.
pub unsafe fn each_object_near(center: [f32; 3], max_xy_m: f32, max_dz_m: f32, mut each: impl FnMut(usize, [f32; 3])) {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if layout::OBJECT_POOL + 8 > size || !center.iter().all(|c| c.is_finite()) {
        return;
    }
    let Some(pool_ptr) = read::<usize>(base + layout::OBJECT_POOL) else { return };
    let Some(pool) = read::<Pool>(pool_ptr) else { return };
    let cap = pool.capacity as usize;
    let stride = pool.stride as usize;
    if !pool.sane_for_objects() || stride < layout::ENTITY_POS + 16 || cap == 0 || cap > 32_768 {
        return;
    }
    let mut slots_bytes = vec![0u8; 4 * cap];
    if !super::mem::read_into(pool.slots, &mut slots_bytes) {
        return;
    }
    let max_xy2 = max_xy_m * max_xy_m;
    for i in 0..cap {
        let off = 4 * i;
        let state = u32::from_le_bytes([slots_bytes[off], slots_bytes[off + 1], slots_bytes[off + 2], slots_bytes[off + 3]]);
        if !pool.in_use(state) {
            continue;
        }
        let record = pool.storage + i * stride;
        if read::<u8>(record + ENTITY_KIND) != Some(layout::KIND_OBJECT) {
            continue;
        }
        let Some(raw_pos) = read::<[u8; 16]>(record + layout::ENTITY_POS) else { continue };
        let Some(pos) = layout::decode_entity_pos(raw_pos) else { continue };
        let dx = pos[0] - center[0];
        let dy = pos[1] - center[1];
        if dx * dx + dy * dy <= max_xy2 && (pos[2] - center[2]).abs() <= max_dz_m {
            each(record, pos);
        }
    }
}

/// Read-only streaming range allocator fragmentation probe (build 1.0.2.1).
///
/// Never blocks on engine locks and uses bulk 4 KiB `ReadProcessMemory` chunks
/// (zero `VirtualQuery` calls, avoiding ~2 ms Windows 11 pool page-table walks).
/// Returns `(frag_pct: 0..=100, list_ok)`, falling back safely to `(0, true)`
/// if the globals are unreadable.
pub fn alloc_frag_probe() -> (u8, bool) {
    const CHUNK_NODES: usize = 256;
    const STRIDE: usize = layout::ALLOC_NODE_STRIDE;

    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if layout::ALLOC_SENTINEL + 2 > size {
        return (0, true);
    }
    let Some(nodes) = read::<usize>(base + layout::ALLOC_NODES).filter(|p| *p >= 0x1_0000) else {
        return (0, true);
    };
    let Some(count) = read::<u32>(base + layout::ALLOC_COUNT).filter(|&c| (4..=65_536).contains(&c)) else {
        return (0, true);
    };
    let Some(boundary) = read::<u16>(base + layout::ALLOC_BOUNDARY) else {
        return (0, true);
    };
    let Some(head) = read::<u16>(base + layout::ALLOC_HEAD) else {
        return (0, true);
    };
    let Some(sentinel) = read::<u16>(base + layout::ALLOC_SENTINEL) else {
        return (0, true);
    };
    let count_usize = count as usize;
    let boundary_usize = usize::from(boundary);
    if boundary_usize + 2 >= count_usize || usize::from(head) >= count_usize || usize::from(sentinel) >= count_usize {
        return (0, true);
    }

    let free_range_cap = count_usize.saturating_sub(boundary_usize).saturating_sub(2);
    if free_range_cap == 0 {
        return (0, true);
    }

    // Read `[0 .. count)` into a single buffer with one `ReadProcessMemory` call (`<= 1 MiB`),
    // then inspect both the `[boundary .. count)` occupancy and the `head -> sentinel` chain
    // purely in local RAM with zero further syscalls!
    let total_bytes = count_usize.saturating_mul(STRIDE);
    let mut buf = vec![0u8; total_bytes];
    // Chunked 64 KiB reads so even giant arrays stay fast and never call `VirtualQuery`.
    let chunk_bytes = CHUNK_NODES * STRIDE * 16;
    let mut offset = 0usize;
    while offset < total_bytes {
        let take = (total_bytes - offset).min(chunk_bytes);
        if !super::mem::read_into(nodes + offset, &mut buf[offset..offset + take]) {
            return (0, true);
        }
        offset += take;
    }

    let mut free_range_used = 0usize;
    for i in boundary_usize..count_usize {
        if i == usize::from(head) || i == usize::from(sentinel) {
            continue;
        }
        let at = i * STRIDE + 0x0c;
        let sz = u32::from_le_bytes([buf[at], buf[at + 1], buf[at + 2], buf[at + 3]]);
        if sz > 0 {
            free_range_used += 1;
        }
    }

    let mut cur = head;
    let mut list_ok = false;
    let max_steps = count_usize.min(4096);
    for _ in 0..=max_steps {
        if cur == sentinel {
            list_ok = true;
            break;
        }
        if usize::from(cur) >= count_usize {
            break;
        }
        let at = usize::from(cur) * STRIDE + 0x04;
        let next = u16::from_le_bytes([buf[at], buf[at + 1]]);
        if next == cur {
            break;
        }
        cur = next;
    }

    let pct = ((free_range_used * 100) / free_range_cap).min(100) as u8;
    (pct, list_ok)
}

/// Reads the title's live render-frame counter (`GET_FRAME_COUNT`, `DAT_14abbef44`).
/// Advances once per engine render frame even when paused or under frame generation.
pub fn engine_frame_count() -> u32 {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 {
        return 0;
    }
    read::<u32>(base + layout::ENGINE_FRAME_COUNT).unwrap_or(0)
}

/// Reads the active `DrawRectRt` double-buffer `(write_idx, slots_used)` pair
/// (`DAT_14a210d10` in `0..=1`, plus entry count at `+0x7d00`; hard cap `400`).
pub fn hud_rect_buffer_state() -> Option<(u32, u32)> {
    let base = BASE.load(Ordering::Relaxed);
    if base == 0 {
        return None;
    }
    let idx = read::<i32>(base + layout::DRAW_RECT_WRITE_IDX)?;
    if !(0..=1).contains(&idx) {
        return None;
    }
    let count_addr = base
        + layout::DRAW_RECT_BUF_BASE
        + (idx as usize) * layout::DRAW_RECT_BUF_STRIDE
        + layout::DRAW_RECT_COUNT_OFF;
    let used = read::<u32>(count_addr)?;
    Some((idx as u32, used))
}

/// Reads how many entries are currently queued in the active `DrawRectRt` write buffer
/// (hard engine cap: `layout::DRAW_RECT_ENGINE_CAP == 400`).
pub fn hud_rect_slots_used() -> u32 {
    hud_rect_buffer_state().map_or(0, |(_, used)| used)
}
