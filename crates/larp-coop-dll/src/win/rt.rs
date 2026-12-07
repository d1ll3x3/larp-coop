//! Calling into the title: script command handlers (each checked by its id
//! before use) and the engine functions of [`crate::layout`] (each checked
//! by its first bytes before use). Only on the title's script thread.

use std::cell::Cell;
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};

use coop_ipc::{AppearanceSnapshot, MAX_OUTFIT_ITEMS, OutfitItemSnapshot};

use super::mem::{read, readable};
use crate::layout::{
    self, CASH_CURRENCY, CASH_GRANT_MODE, CASH_GRANT_VTABLE, CASH_ITEM, CashGrantEntry, CashGrantRequest, ENTITY_ID, ENTITY_KIND,
    ENTITY_MODEL, ENTITY_NUMBER, INVALID_TX_SENTINEL, INVENTORY_QUEUE, KIND_PED, KIND_VEHICLE, METAPED_ITEMS_CHUNKS, METAPED_ITEMS_COUNT,
    METAPED_LAYER_TYPES, METAPED_LAYERS, MODEL_KEY, MODEL_NUMBER, Matrix, NO_MODEL, OutfitHandle, PED_POOL, PedRecord, Pool, SCRIPT_LOCK,
    SITES, Site, VEHICLE_POOL, VehicleAsk, WeaponAcqCallbacks, WeaponAcqRequest, Zeroes,
};
use crate::native::{self, Args, CELLS, Context, Entity, Handler, NATIVES, Native};
use crate::outfit;
use crate::protagonist::{self, OutfitProbe, classify_outfit};
use crate::shield::ModelBudget;
use crate::vehicle::{self, VehicleKind};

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
static HANDLERS: [AtomicUsize; 224] = [const { AtomicUsize::new(0) }; 224];
const _: () = assert!(NATIVES.len() <= 224);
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

/// Finds extra script commands (secondary ped, visibility, waypoint) in a
/// single pass through the image's exception directory.
///
/// # Safety
/// As [`resolve_natives`].
pub unsafe fn resolve_extra_natives(base: usize, size: usize, info: Option<&crate::title::PeInfo>) -> Result<ExtraNatives, String> {
    let info = info.ok_or("no PE headers")?;
    let (rva, len) = (info.exception.0 as usize, info.exception.1 as usize);
    if rva == 0 || len < 12 {
        return Err("no exception directory".into());
    }
    let table = super::mem::image_bytes(base, size, rva, len).ok_or("exception directory not readable")?;
    let text = info.section(".text").ok_or("no .text")?;
    let (lo, hi) = (text.rva, text.rva.saturating_add(text.size));
    let functions: Vec<(u32, u32)> = crate::title::runtime_functions(&table).into_iter().filter(|(b, e)| *b >= lo && *e <= hi).collect();
    let scanned_functions = functions.len();
    let [secondary, set_visible, is_visible, waypoint_active, waypoint_coords, change_player_ped] = native::find_handlers(
        &functions,
        [
            native::SECONDARY_PLAYER_PED,
            native::SET_ENTITY_VISIBLE,
            native::IS_ENTITY_VISIBLE,
            native::IS_WAYPOINT_ACTIVE,
            native::GET_WAYPOINT_COORDS,
            native::CHANGE_PLAYER_PED,
        ],
        &|at, len| super::mem::image_bytes(base, size, at, len.min(size.saturating_sub(at))),
    );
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

/// A script command; `None` if this build lacks it.
///
/// # Safety
/// On the title's script thread; `args` are the cells the handler reads.
pub unsafe fn call(n: Native, args: Args) -> Option<[u64; 4]> {
    let h = HANDLERS[n as usize].load(Ordering::Relaxed);
    // SAFETY: a verified handler; the rest as this function's.
    (h != 0).then(|| unsafe { call_at(h, args.cells()) })
}

/// `GET_SECONDARY_PLAYER_PED()`.
///
/// # Safety
/// On the title's script thread.
pub unsafe fn secondary_ped() -> Option<Entity> {
    let h = SECONDARY.load(Ordering::Relaxed);
    // SAFETY: a verified handler with no arguments.
    (h != 0).then(|| unsafe { call_at(h, &[]) }).and_then(native::entity_of)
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
    // SAFETY: verified zero-argument handlers on the script thread.
    let active = unsafe { call_at(active_h, &[]) };
    if active[0] as u8 == 0 {
        return None;
    }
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
/// # Safety
/// On the title's script thread; `new_ped` is an existing ped entity.
pub unsafe fn change_player_ped(new_ped: Entity) -> bool {
    let h = CHANGE_PLAYER_PED.load(Ordering::Relaxed);
    if h == 0 || new_ped == [0, 0] {
        return false;
    }
    let args = Args::new().int(0).entity(new_ped).flag(false).flag(false).flag(false);
    // SAFETY: verified 5-arg (6-cell) handler in build 1.0.2.1.
    let r = unsafe { call_at(h, args.cells()) };
    r[0] as u8 != 0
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
///
/// # Safety
/// On the script thread.
pub unsafe fn locked<R>(work: impl FnOnce() -> R) -> R {
    SCRIPT_DEPTH.with(|d| d.set(d.get().saturating_add(1)));
    struct ScriptGuard;
    impl Drop for ScriptGuard {
        fn drop(&mut self) {
            SCRIPT_DEPTH.with(|d| d.set(d.get().saturating_sub(1)));
        }
    }
    let _depth = ScriptGuard;
    if !site(Site::LockEnter) || !site(Site::LockLeave) {
        return work();
    }
    type Lock = unsafe extern "system" fn(usize);
    let lock = BASE.load(Ordering::Relaxed) + SCRIPT_LOCK;
    // SAFETY: taken and given back as the title's own commands do.
    unsafe {
        at::<Lock>(Site::LockEnter)(lock);
        let out = work();
        at::<Lock>(Site::LockLeave)(lock);
        out
    }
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
pub fn appearance_of(model: u64, items: &[(u32, u32)]) -> AppearanceSnapshot {
    let kept = &items[..items.len().min(MAX_OUTFIT_ITEMS)];
    if model == 0 || kept.is_empty() {
        return AppearanceSnapshot::default();
    }
    let mut out = AppearanceSnapshot {
        model,
        hash: protagonist::appearance_hash(model, kept),
        count: kept.len() as u8,
        ..AppearanceSnapshot::default()
    };
    for (dst, &(item, palette)) in out.items.iter_mut().zip(kept) {
        *dst = OutfitItemSnapshot { item, palette };
    }
    out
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

/// Takes an entity the DLL made out of the world.
///
/// # Safety
/// `entity` is still there; on the script thread.
pub unsafe fn destroy(entity: usize) {
    if !site(Site::Destroy) || !readable(entity, 0x100) {
        return;
    }
    // SAFETY: the title's own function, under the script lock.
    unsafe { locked(|| at::<unsafe extern "system" fn(usize, u8)>(Site::Destroy)(entity, 0)) };
}

// ---- weapons ----

/// Whether stand-ins can be given a weapon through the title's own
/// inventory transaction in this build.
pub fn can_weapon_transactions() -> bool {
    layout::WEAPONS.iter().all(|s| site(*s)) && INVALID_TX_SENTINEL + 4 <= SIZE.load(Ordering::Relaxed)
}

/// How asking the title for a weapon went.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WeaponTx {
    /// The title took the transaction (the weapon arrives within a few ticks).
    Submitted,
    /// The person has no inventory component (fall back to the collection).
    NoInventory,
    /// The title refused it.
    Refused,
    /// The sites are missing or the person is unreadable.
    Unavailable,
}

/// Asks the title to add `weapon` to the inventory of the person `id`, as
/// its own weapon-pickup path does (no script command gives one weapon in
/// build 1.0.2.1). Whether it arrived is told by `HAS_PED_GOT_WEAPON` later.
///
/// # Safety
/// On the script thread; `id` is an existing person.
pub unsafe fn submit_weapon(id: Entity, weapon: u32) -> WeaponTx {
    if !can_weapon_transactions() || weapon == 0 {
        return WeaponTx::Unavailable;
    }
    let Some(invalid) = read::<u32>(BASE.load(Ordering::Relaxed) + INVALID_TX_SENTINEL) else {
        return WeaponTx::Unavailable;
    };
    // SAFETY: the title's own lookups and transaction, each begun as known,
    // called as its weapon-pickup path calls them; the request and the empty
    // callback storage outlive the call (the title copies what it keeps).
    unsafe {
        let Some(ped) = ped_of(id) else { return WeaponTx::Unavailable };
        let Some(number) = read::<u32>(ped + ENTITY_NUMBER) else { return WeaponTx::Unavailable };
        let inventory = at::<unsafe extern "system" fn(u32) -> usize>(Site::GetPedInventoryComp)(number);
        if inventory < 0x1_0000 {
            return WeaponTx::NoInventory;
        }
        let mut request = WeaponAcqRequest::new(weapon);
        let mut callbacks = WeaponAcqCallbacks::default();
        let mut tx = invalid;
        at::<unsafe extern "system" fn(usize, *mut u32, *mut WeaponAcqRequest, *mut WeaponAcqCallbacks)>(Site::SubmitWeaponAcq)(
            inventory + INVENTORY_QUEUE,
            &mut tx,
            &mut request,
            &mut callbacks,
        );
        if tx != invalid { WeaponTx::Submitted } else { WeaponTx::Refused }
    }
}

// ---- vehicles and scripts ----

/// Whether vehicles can be asked for in this build.
pub fn can_vehicles() -> bool {
    layout::VEHICLES.iter().all(|s| site(*s)) && CAN_ID.load(Ordering::Relaxed) && VEHICLE_POOL + 8 <= SIZE.load(Ordering::Relaxed)
}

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

/// The model key of an entity's model record.
pub fn model_key(entity: usize) -> Option<u64> {
    let model: usize = read(entity + ENTITY_MODEL)?;
    read::<u64>(model + MODEL_KEY).filter(|k| *k != 0)
}

/// The vehicle type field of the model of the vehicle record `entity`
/// (build 1.0.2.1), when that model is a vehicle's.
pub fn vehicle_type_of_record(entity: usize) -> Option<u32> {
    let model: usize = read(entity + ENTITY_MODEL)?;
    let kind: u8 = read(model + layout::MODEL_KIND_OFFSET)?;
    if kind & layout::MODEL_KIND_MASK != layout::MODEL_KIND_VEHICLE {
        return None;
    }
    read::<u32>(model + layout::VEHICLE_TYPE_OFFSET)
}

/// How vehicles of `model` move: the title's own `IS_THIS_MODEL_A_*`
/// commands first; if none says yes, the vehicle type of a vehicle of that
/// model in the world ([`vehicle_type_of_record`]); `None` if neither knows.
///
/// # Safety
/// On the script thread.
pub unsafe fn vehicle_kind_of_model(model: u64) -> Option<VehicleKind> {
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
    found.and_then(vehicle::kind_of_vehicle_type)
}

/// Asks the title for a vehicle of `model` at `pos` facing `heading`
/// (radians); whether it took the request (status 5).
///
/// # Safety
/// On the script thread; [`can_vehicles`]; the model is loaded.
pub unsafe fn ask_vehicle(model: u64, pos: [f32; 3], heading: f32) -> bool {
    let mut ask: VehicleAsk = layout::vehicle_ask(model, pos, heading);
    ask.parts = ask.parts_inline.as_ptr();
    let callbacks = [0u8; 0x60];
    let mut status = 0i32;
    // SAFETY: the title's own request, begun as known, called as its own
    // callers do, under the script lock; the callbacks are empty.
    unsafe {
        locked(|| {
            at::<unsafe extern "system" fn(*const VehicleAsk, *const [u8; 0x60], *mut i32) -> u32>(Site::VehicleRequest)(&ask, &callbacks, &mut status)
        });
    }
    status == 5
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

/// Every vehicle of the world: (its place in the pool, its record).
///
/// # Safety
/// On the script thread.
pub unsafe fn each_vehicle_at(mut each: impl FnMut(u16, usize)) {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if VEHICLE_POOL + 8 > size {
        return;
    }
    let Some(pool) = read::<usize>(base + VEHICLE_POOL) else { return };
    let Some(pool) = read::<Pool>(pool) else { return };
    if !pool.sane_for_vehicles() || !readable(pool.slots, 4 * pool.capacity as usize) {
        return;
    }
    for i in 0..pool.capacity as usize {
        let Some(state) = read::<u32>(pool.slots + 4 * i) else { continue };
        if !pool.in_use(state) {
            continue;
        }
        let record = pool.storage + i * pool.stride as usize;
        if read::<u8>(record + ENTITY_KIND) == Some(KIND_VEHICLE) {
            each(i as u16, record);
        }
    }
}

/// Every person of the world: (its place in the pool, the slot's generation,
/// its record). The pool header is checked first ([`Pool::sane_for_peds`]),
/// with the record size the title itself reads from it, and the slot states
/// are checked readable once, as a whole, before the walk (the records too,
/// when they are one committed block; otherwise each one).
///
/// # Safety
/// On the script thread.
pub unsafe fn each_ped_at(mut each: impl FnMut(u16, u16, usize)) {
    let (base, size) = (BASE.load(Ordering::Relaxed), SIZE.load(Ordering::Relaxed));
    if PED_POOL + 8 > size {
        return;
    }
    let Some(pool) = read::<usize>(base + PED_POOL) else { return };
    let Some(pool) = read::<Pool>(pool) else { return };
    let capacity = pool.capacity as usize;
    let span = capacity.saturating_mul(pool.stride as usize);
    if !pool.sane_for_peds() || !readable(pool.slots, 4 * capacity) {
        return;
    }
    // Records committed as one block are read directly; otherwise each is checked.
    let whole = readable(pool.storage, span);
    for i in 0..capacity {
        // SAFETY: inside the slot states checked readable above.
        let state = unsafe { std::ptr::read_unaligned((pool.slots + 4 * i) as *const u32) };
        if !pool.in_use(state) {
            continue;
        }
        let record = pool.storage + i * pool.stride as usize;
        let kind = if whole {
            // SAFETY: inside the records checked readable above.
            Some(unsafe { std::ptr::read_unaligned((record + ENTITY_KIND) as *const u8) })
        } else {
            read::<u8>(record + ENTITY_KIND)
        };
        if kind == Some(KIND_PED) {
            each(i as u16, Pool::generation(state), record);
        }
    }
}

// ---- cash ----

/// Whether the local player's cash can be read and granted through the
/// title's own transaction in this build.
pub fn can_cash() -> bool {
    let size = SIZE.load(Ordering::Relaxed);
    layout::CASH.iter().all(|s| site(*s)) && INVALID_TX_SENTINEL + 4 <= size && CASH_GRANT_VTABLE + 8 <= size
}

/// The local player's inventory (the title's own lookup; `None`: none now).
///
/// # Safety
/// On the script thread.
pub unsafe fn local_inventory() -> Option<usize> {
    if !can_cash() {
        return None;
    }
    // SAFETY: the title's own lookup, begun as known.
    let inventory = unsafe { at::<unsafe extern "system" fn() -> usize>(Site::GetLocalPlayerInventory)() };
    (inventory >= 0x1_0000 && readable(inventory, 8)).then_some(inventory)
}

/// The local player's cash as the title counts it (`None`: unknown now).
/// Read only: the title's own balance function.
///
/// # Safety
/// On the script thread.
pub unsafe fn read_cash_balance() -> Option<i64> {
    // SAFETY: the title's own lookup and balance, begun as known.
    unsafe {
        let inventory = local_inventory()?;
        let balance = at::<unsafe extern "system" fn(usize, u32, u32) -> i64>(Site::CashBalance)(inventory, CASH_CURRENCY, CASH_ITEM);
        (balance >= 0).then_some(balance)
    }
}

/// Asks the title to grant the local player `amount` of cash through its
/// own reward transaction (never a write to the inventory's memory):
/// whether it took the transaction. Whether the cash arrived is told by
/// [`read_cash_balance`] later.
///
/// # Safety
/// On the script thread.
pub unsafe fn submit_cash_grant(amount: u32) -> bool {
    if amount == 0 {
        return false;
    }
    let base = BASE.load(Ordering::Relaxed);
    let Some(invalid) = read::<u32>(base + INVALID_TX_SENTINEL) else { return false };
    // SAFETY: the title's own lookup and transaction, each begun as known,
    // called as its own reward path calls them; the request and its entry
    // outlive the call (the title copies both before it returns).
    unsafe {
        let Some(inventory) = local_inventory() else { return false };
        let entry: CashGrantEntry = layout::cash_entry(amount);
        let request = CashGrantRequest::new(base + CASH_GRANT_VTABLE, &entry);
        let mut tx = invalid;
        at::<unsafe extern "system" fn(usize, *mut u32, *const CashGrantRequest, u8)>(Site::GrantCash)(inventory, &mut tx, &request, CASH_GRANT_MODE);
        tx != invalid
    }
}

/// Every vehicle of the world (records).
///
/// # Safety
/// On the script thread.
pub unsafe fn each_vehicle(mut each: impl FnMut(usize)) {
    // SAFETY: as this function's.
    unsafe { each_vehicle_at(|_, record| each(record)) }
}
