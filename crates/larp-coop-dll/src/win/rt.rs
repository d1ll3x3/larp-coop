//! Calling into the title: script command handlers (each checked by its id
//! before use) and the engine functions of [`crate::layout`] (each checked
//! by its first bytes before use). Only on the title's script thread.

use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};

use super::mem::{read, readable};
use crate::layout::{
    self, ENTITY_ID, ENTITY_KIND, ENTITY_MODEL, ENTITY_NUMBER, KIND_VEHICLE, MODEL_KEY, MODEL_NUMBER, Matrix, NO_MODEL,
    OutfitHandle, PedRecord, Pool, SCRIPT_LOCK, SITES, Site, VEHICLE_POOL, VehicleAsk, Zeroes,
};
use crate::native::{self, Args, CELLS, Context, Entity, Handler, NATIVES, Native};
use crate::protagonist::{OutfitProbe, classify_outfit};

static BASE: AtomicUsize = AtomicUsize::new(0);
static SIZE: AtomicUsize = AtomicUsize::new(0);
static HANDLERS: [AtomicUsize; 96] = [const { AtomicUsize::new(0) }; 96];
const _: () = assert!(NATIVES.len() <= 96);
static SECONDARY: AtomicUsize = AtomicUsize::new(0);
static SITES_FOUND: AtomicU32 = AtomicU32::new(0);
static CAN_ID: AtomicBool = AtomicBool::new(false);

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

/// Finds `GET_SECONDARY_PLAYER_PED` through the exception directory.
///
/// # Safety
/// As [`resolve_natives`].
pub unsafe fn resolve_secondary(base: usize, size: usize, info: Option<&crate::title::PeInfo>) -> Result<usize, String> {
    let info = info.ok_or("no PE headers")?;
    let (rva, len) = (info.exception.0 as usize, info.exception.1 as usize);
    if rva == 0 || len < 12 {
        return Err("no exception directory".into());
    }
    let table = super::mem::image_bytes(base, size, rva, len).ok_or("exception directory not readable")?;
    let text = info.section(".text").ok_or("no .text")?;
    let (lo, hi) = (text.rva, text.rva.saturating_add(text.size));
    let functions: Vec<(u32, u32)> = crate::title::runtime_functions(&table).into_iter().filter(|(b, e)| *b >= lo && *e <= hi).collect();
    let n = functions.len();
    let at = native::find_handler(&functions, native::SECONDARY_PLAYER_PED, &|at, len| {
        super::mem::image_bytes(base, size, at, len.min(size.saturating_sub(at)))
    })
    .ok_or_else(|| format!("not found among {n} functions"))?;
    SECONDARY.store(base + at, Ordering::Relaxed);
    Ok(at)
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

// ---- engine functions ----

/// Checks every site's first bytes: the sites missing.
///
/// # Safety
/// The image is mapped.
pub unsafe fn resolve_sites(base: usize, size: usize) -> Vec<String> {
    let mut found = 0u32;
    for (i, (_, at, head)) in SITES.iter().enumerate() {
        if super::mem::image_bytes(base, size, *at, head.len()).is_some_and(|code| code == *head) {
            found |= 1 << i;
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
    SITES_FOUND.load(Ordering::Relaxed) & (1 << s as u8) != 0
}

pub fn can_people() -> bool {
    layout::PEOPLE.iter().all(|s| site(*s)) && CAN_ID.load(Ordering::Relaxed)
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

/// Runs `work` holding the title's script lock.
///
/// # Safety
/// On the script thread; the lock's sites were found.
unsafe fn locked<R>(work: impl FnOnce() -> R) -> R {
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

/// A model held in memory for a stand-in.
#[derive(Debug, Default)]
pub struct ModelHold(u32);

impl ModelHold {
    /// # Safety
    /// On the script thread; people can be made.
    pub unsafe fn ask(number: u32) -> ModelHold {
        let mut token = 0u32;
        // SAFETY: the title's own request, which writes its token.
        unsafe { at::<unsafe extern "system" fn(*mut u32, u32) -> *mut u32>(Site::RequestModel)(&mut token, number) };
        ModelHold(token)
    }

    /// # Safety
    /// As [`ModelHold::ask`].
    pub unsafe fn loaded(&self) -> bool {
        // SAFETY: the title's own check of a token it gave.
        unsafe { at::<unsafe extern "system" fn(*const u32) -> u8>(Site::ModelLoaded)(&self.0) != 0 }
    }

    /// # Safety
    /// As [`ModelHold::ask`].
    pub unsafe fn release(&mut self) {
        if self.0 & 0x3fff != 0 {
            // SAFETY: the title's own release of a token it gave.
            unsafe { at::<unsafe extern "system" fn(*mut u32)>(Site::ReleaseModel)(&mut self.0) };
        }
        self.0 = 0;
    }
}

/// Makes a person of model `number` at `pos` facing `heading`, dressed in
/// `outfit` (or one of the model's own), in the world and idle.
///
/// # Safety
/// On the script thread; [`can_people`]; the model is loaded.
pub unsafe fn make_person(number: u32, pos: [f32; 3], heading: f32, outfit: u32) -> Option<usize> {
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
            dress(ped, outfit);
            at::<unsafe extern "system" fn(usize)>(Site::ResetAlpha)(ped);
            if site(Site::ClearTasks) {
                at::<unsafe extern "system" fn(usize)>(Site::ClearTasks)(ped);
            }
            Some(ped)
        })
    }
}

/// Gives a MetaPed person an outfit (without one it has no body to draw).
unsafe fn dress(ped: usize, outfit: u32) {
    if ![Site::MetaPedData, Site::PickOutfit, Site::ApplyOutfit].iter().all(|s| site(*s)) {
        return;
    }
    let (Some(entity), Some(model)) = (read::<u32>(ped + ENTITY_NUMBER), read::<usize>(ped + ENTITY_MODEL)) else {
        return;
    };
    let Some(number) = read::<u32>(model + MODEL_NUMBER) else { return };
    // SAFETY: the title's own functions, begun as known, with a ped it just made.
    unsafe {
        if at::<unsafe extern "system" fn(u32) -> usize>(Site::MetaPedData)(entity) < 0x1_0000 {
            return;
        }
        let mut handle = OutfitHandle::default();
        if outfit != 0 && site(Site::LookupOutfit) {
            at::<unsafe extern "system" fn(*mut OutfitHandle, u32, u32) -> *mut OutfitHandle>(Site::LookupOutfit)(&mut handle, number, outfit);
        }
        if handle.outfit == 0 {
            at::<unsafe extern "system" fn(*mut OutfitHandle, u32, *const u8) -> *mut OutfitHandle>(Site::PickOutfit)(
                &mut handle,
                number,
                std::ptr::null(),
            );
        }
        if handle.outfit == 0 {
            return;
        }
        let mut token = [0u32; 4];
        let none = Zeroes::default();
        at::<unsafe extern "system" fn(*mut [u32; 4], usize, u8, *const OutfitHandle, u8, *const Zeroes)>(Site::ApplyOutfit)(
            &mut token, ped, 2, &handle, 0, &none,
        );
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

/// Every vehicle of the world (records).
///
/// # Safety
/// On the script thread.
pub unsafe fn each_vehicle(mut each: impl FnMut(usize)) {
    // SAFETY: as this function's.
    unsafe { each_vehicle_at(|_, record| each(record)) }
}
