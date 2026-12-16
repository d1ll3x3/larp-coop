//! The title's own functions and records used beside the script commands
//! (build 1.0.2.1, image offsets), as pure data: which function is where and
//! how it begins (checked before any call), the records they read, and the
//! matrix a new person is made with.
//!
//! Adapted from earlier GPL-3.0-or-later co-op and trainer implementations
//! for the same build (see NOTICE.md).

macro_rules! sites {
    ($($name:ident = $at:literal, [$($b:literal),* $(,)?];)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u8)]
        pub enum Site { $($name,)* }

        /// Each function's image offset and first bytes, in the order of [`Site`].
        pub const SITES: &[(Site, usize, &[u8])] = &[
            $((Site::$name, $at, &[$($b),*]),)*
        ];
    };
}

sites! {
    PedParams = 0x9a_c2e0, [0x56, 0x57, 0x48, 0x83, 0xec, 0x38, 0xc5, 0xf8, 0x29, 0x74, 0x24, 0x20];
    CreatePed = 0x3b6_a750, [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x80, 0x79, 0x08, 0x22];
    AddToWorld = 0xcb_5900, [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x38];
    RandomVariation = 0x128_ac60, [0x56, 0x53, 0x48, 0x83, 0xec, 0x58, 0x44, 0x89, 0xc3, 0x41, 0x89, 0xd0];
    ResetAlpha = 0x3c2_8c50, [0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x85, 0xc9, 0x74, 0x4f];
    Destroy = 0x9e_a7e0, [0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce, 0x8b, 0x89, 0x9c, 0x00, 0x00, 0x00];
    ModelId = 0xb_f810, [0x56, 0x57, 0x55, 0x53, 0x48, 0x85, 0xc9, 0x74, 0x4b];
    RequestModel = 0x3b2_5440, [0x56, 0x48, 0x83, 0xec, 0x60, 0x89, 0x54, 0x24, 0x48, 0x48, 0x89, 0xce];
    ModelLoaded = 0x51e_7ff0, [0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x89, 0xce, 0xe8];
    ReleaseModel = 0x52d_56f0, [0x56, 0x48, 0x83, 0xec, 0x20, 0x0f, 0xb7, 0x01, 0xa9, 0xff, 0x3f, 0x00, 0x00];
    ClearTasks = 0x44f_7690, [0x56, 0x57, 0x48, 0x81, 0xec, 0xb8, 0x00, 0x00, 0x00, 0x48, 0x85, 0xc9];
    MetaPedData = 0xfe_83b0, [0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x06, 0x00];
    MetaPedComp = 0x50a_16e0, [0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x06, 0x00];
    LookupOutfit = 0x75_e940, [0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0xb8];
    PickOutfit = 0x75_f0e0, [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x89, 0xce, 0x89, 0xd1, 0x4c, 0x89, 0xc7];
    ApplyOutfit = 0x279_7ae0, [0x56, 0x57, 0x48, 0x81, 0xec, 0x98, 0x00, 0x00, 0x00, 0x4d, 0x89, 0xca, 0x45, 0x89, 0xc3];
    ModelSex = 0x279_9490, [0x56, 0x48, 0x83, 0xec, 0x20, 0x31, 0xd2, 0x45, 0x31, 0xc0, 0x31, 0xf6];
    ItemHandle = 0x1a6_78a0, [0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x44, 0x89, 0xc5, 0x89, 0x11];
    ItemHandlePalette = 0x1a6_7930, [0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x44, 0x89, 0xc0, 0x44, 0x89, 0xc5];
    LayerPriority = 0x399_7e50, [0x41, 0xb1, 0x0f, 0x85, 0xc9, 0x74, 0x3f, 0x89, 0xc8, 0x31, 0xc9];
    VehicleRequest = 0x4ab_e250, [0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0x68, 0x08, 0x00, 0x00];
    ResolvePed = 0x526_e340, [0x56, 0x48, 0x83, 0xec, 0x20, 0xe8];
    ScriptNow = 0x4f6_1e80, [0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30, 0x48, 0x8d, 0x7c, 0x24, 0x2c];
    LockEnter = 0x4b40, [0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x55, 0x53, 0x48, 0x83, 0xec, 0x28, 0x8b, 0x69, 0x1c];
    LockLeave = 0x4d9_dab0, [0x48, 0x8b, 0x01, 0xff, 0x49, 0x10, 0x75, 0x2a];
    // `(entity number) -> inventory component` (0: none).
    GetPedInventoryComp = 0x4d_d470, [0x48, 0x83, 0xec, 0x28, 0xe8, 0x17, 0x00, 0x00, 0x00, 0x48, 0x85, 0xc0];
    // `(inventory + 0x190, *mut transaction, *mut WeaponAcqRequest, *mut [u64; 13] callbacks)`.
    SubmitWeaponAcq = 0x2ee_4c60, [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53];
    // `() -> local player's inventory` (0: none): the player's person, then its inventory component.
    GetLocalPlayerInventory = 0x2ed_e700, [0x48, 0x8b, 0x05, 0x31, 0x87, 0xc7, 0x07, 0x48, 0x85, 0xc0, 0x74, 0x0b];
    // `(inventory, currency, item) -> i64`: how much of `item` the inventory holds.
    CashBalance = 0xb1_ef00, [0x56, 0x57, 0x53, 0x48, 0x81, 0xec, 0xa0, 0x00, 0x00, 0x00, 0x48, 0x89];
    // `(inventory, *mut transaction, *const CashGrantRequest, mode 2)`: the title's own grant
    // transaction (it deep-copies the request and its entries before queueing).
    GrantCash = 0x1bd_fab0, [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48];
    // `() -> u8`: thread-safe pause menu active check (`CPauseMenu::IsActive`).
    PauseMenuActive = 0x57_3640, [0x56, 0x53, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d, 0x35, 0x33, 0x96, 0x35, 0x07];
    // `(*mut usize)`: releases a `StartUserPause` handle and zeroes `*handle` (`fwTimer::EndUserPause`).
    EndUserPause = 0x59a_31d0, [0x56, 0x57, 0x48, 0x83, 0xec, 0x28, 0x48, 0x8d, 0x3d, 0xa3, 0x30, 0xaa, 0x01];
    // `(ctrl_ptr, protagonist_key, b0, b1, b2, pos_info_or_null)`: streams/switches to a real story protagonist.
    SwitchProtagonist = 0x284_aa10, [0x41, 0x57, 0x41, 0x56, 0x41, 0x55, 0x41, 0x54, 0x56, 0x57, 0x55, 0x53];
    // `() -> u32`: protagonist key of the currently controlled player ped (0 if none).
    CurrentProtagonistKey = 0x5cd_08e0, [0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x8b, 0x05, 0x4c, 0x65, 0xe8, 0x04];
    // `(entity_number: u32) -> *const u8` (0: none): resolves a ped's extensible record from `[ped + 0x9c]`.
    PedFromNumber = 0x4da_10f0, [0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x06, 0x00];
    // `(intel_ptr: usize) -> *const u8` (0: none): finds the active melee action-result task (type `0x8b`).
    FindMeleeActionTask = 0x52f_0240, [0xba, 0x8b, 0x00, 0x00, 0x00, 0xe9, 0xf6, 0xe7, 0xc4, 0xff];
    // `(action_table: usize, hash: u32) -> usize` (0: not found): binary-searches `[*(ACTION_MGR) + 0x8]`.
    LookupActionResult = 0x13d_7dc0, [0x56, 0x44, 0x0f, 0xb7, 0x81, 0xa8, 0x00, 0x00, 0x00, 0x4d, 0x85, 0xc0];
    // `(entity_num: u32) -> usize` (0: none): resolves Vehicle ECS Component `0x0C` (Vehicle Control).
    GetVehControlComp = 0x4ec_2d10, [0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x04, 0x00, 0x75, 0x3a];
    // `(comp: usize, key_hi: u64, val_pair: *const [u32; 2], flags: u32, extra: u32)`: sets a Vehicle Control property.
    SetVehControlProp = 0x529_9a50, [0x48, 0x83, 0xec, 0x38, 0x8b, 0x44, 0x24, 0x60, 0x4d, 0x8b, 0x10, 0x4c, 0x8d, 0x44, 0x24, 0x30];
    // `(mode: u32)`: selects `fwTimer` time-scale slot combination (`0` = min / slow-mo wins, `1` = max / real-time 1.0 wins).
    SetTimeScaleCombineMode = 0x222_6a90, [0x89, 0x0d, 0x1a, 0x0e, 0x95, 0x08, 0xc3];
    // `(ped: usize, cleanup: u8)`: checks ped destroy component `+0x12` for null, detaches from groups/vehicles, and queues onto the ped deferred-destroy ring buffer (`0x140cde330`).
    DestroyPed = 0x124_ce40, [0x48, 0x83, 0xec, 0x28, 0x84, 0xd2, 0x74, 0x21, 0x8b, 0x89, 0x9c, 0x00, 0x00, 0x00];
    // `(entity_num: u32) -> usize` (0: none): resolves Vehicle destroy component `+0x0d` (type `0x40000`).
    VehDestroyComp = 0x4db_6340, [0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x04, 0x00, 0x75, 0x3a];
    // `(entity_num: u32) -> usize` (0: none): resolves Ped destroy component `+0x12` (type `0x60000`).
    PedDestroyComp = 0x4e5_9150, [0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x06, 0x00, 0x75, 0x3a];
    // `(entity_num: u32) -> usize` (0: none): resolves an entity's live physics collider (`phCollider*`).
    GetEntityCollider = 0x50b_b780, [0xb8, 0x11, 0x05, 0x00, 0x00, 0x48, 0x8d, 0x15, 0x24, 0x3c, 0xb0, 0x05];
    // `(ph_inst: usize, out_inertia: *mut [f32; 4])`: reads positive body-frame principal inertia `[Ix, Iy, Iz]`.
    GetEntityLocalInertia = 0x57_7660, [0x56, 0x48, 0x83, 0xec, 0x20, 0x48, 0x83, 0xe1, 0xf0, 0x48, 0x89, 0xd6];
    // `(entity_num: u32) -> usize` (0: none): resolves `CPedMotionData` component `+0x2e` (type `0x60000`).
    GetPedMotionData = 0x4dd_79f0, [0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x06, 0x00, 0x75, 0x3a];
    // `(entity_num: u32) -> usize` (0: none): resolves ped locomotion stance component (`+0x14` current, `+0x18` target, 0..=4).
    PedLocoFromNumber = 0x4d9_f7c0, [0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x06, 0x00];
    // `(entity_num: u32) -> usize` (0: none): resolves Vehicle appearance component (type `0x40000`, slot `+0x1e`).
    VehAppearanceComp = 0x4e6_8150, [0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x04, 0x00, 0x75, 0x3a];
    // `(entity_num: u32) -> usize` (0: none): resolves Ped health component `0x15` (`FUN_145049640`).
    PedHealthComp = 0x504_9640, [0xb8, 0x11, 0x05, 0x00, 0x00, 0x48, 0x8d, 0x15, 0x64, 0x5d, 0xb7, 0x05];
    // `(entity_num: u32) -> usize` (0: none): resolves Ped control component `0x25` (`FUN_144fa1860`),
    // dereferenced unchecked by `CHANGE_PLAYER_PED` -> `FUN_142db3760` -> `FUN_145cd8710` -> `+0x56fac50`.
    PedControlComp = 0x4fa_1860, [0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x06, 0x00, 0x75, 0x3a];
}

/// Verified `CVehicleAppearanceComponent` read-only fitted recipe list offsets (build `1.0.2.1`, `FUN_141244dc0`).
pub const VEH_APP_FITTED_COUNT: usize = 0x304;
pub const VEH_APP_FITTED_ITEMS: usize = 0x308;
pub const VEH_APP_ITEM_RECIPE_HASH: usize = 0x20;

/// Verified engine render-frame counter (`GET_FRAME_COUNT`, `DAT_14abbef44`) and
/// `DrawRectRt` double-buffered 400-quad script-GFX pool offsets (build `1.0.2.1`, `FUN_1429e31f0`).
pub const ENGINE_FRAME_COUNT: usize = 0x0abb_ef44;
pub const DRAW_RECT_WRITE_IDX: usize = 0x0a21_0d10;
pub const DRAW_RECT_BUF_BASE: usize = 0x092c_76f0;
pub const DRAW_RECT_BUF_STRIDE: usize = 0x7d08;
pub const DRAW_RECT_COUNT_OFF: usize = 0x7d00;
pub const DRAW_RECT_ENGINE_CAP: u32 = 400;

/// Verified `CPedMotionData` offsets (build 1.0.2.1: `0x3c9_70b0`, `0x3c9_71c0`, `0x3c9_72f0`):
/// script override clipset hash (`+0x218`) and 8-slot active movement clipset stack (`+0x58`).
pub const PED_MOTION_OVERRIDE_CLIPSET: usize = 0x218;
pub const PED_MOTION_STACK_CLIPSETS: usize = 0x58;
pub const PED_MOTION_STACK_LEN: usize = 8;
/// Sites needed to inspect a ped's active movement clipset read-only.
pub const PED_MOTION_DATA: &[Site] = &[Site::ResolvePed, Site::GetPedMotionData];

/// Entity-number type mask and tags for safe deferred-destroy queue routing.
pub const ENTITY_KIND_MASK: u32 = 0x003e_0000;
pub const ENTITY_KIND_VEH: u32 = 0x0004_0000;
pub const ENTITY_KIND_PED: u32 = 0x0006_0000;
/// Pending-destroy and deleting-state flag offsets verified in build `1.0.2.1`
/// (`FUN_144ef4040` / `FUN_144ef3fe0` / `FUN_141852bb0`).
pub const ENTITY_DELETING_OFF: usize = 0xb0;
pub const ENTITY_DELETING_BIT: u8 = 0x1;
pub const ENTITY_POP_TYPE_WORD: usize = 0xe8;
pub const ENTITY_POP_TYPE_SHIFT: u32 = 18;
pub const ENTITY_POP_TYPE_MASK: u32 = 0xf;
pub const POP_TYPE_MISSION: u32 = 7;
pub const VEH_DESTROY_STATE_OFF: usize = 0x6a0;
pub const VEH_DESTROY_STATE_DELETING_BIT: u32 = 0x4;
pub const VEH_DESTROY_FLAG_OFF: usize = 0x6a4;
pub const PED_DESTROY_STATE_OFF: usize = 0x10;
pub const PED_DESTROY_STATE_DELETING_BIT: u32 = 0x2;
pub const PED_DESTROY_FLAG_OFF: usize = 0x14;
/// Minimum readable prefix of `PedDestroyComp` (`FUN_144befae0` reads byte `+0x2b`).
pub const PED_DESTROY_COMP_MIN_BYTES: usize = 0x2c;
/// `PedHealthComp` (`0x15`) inner block pointer (`+0x20`) and stat field (`+0x68`)
/// dereferenced without null checks in `FUN_141a448f0` (`+0x1a44954`) and `FUN_14191d9b0`.
pub const PED_HEALTH_INNER_OFF: usize = 0x20;
pub const PED_HEALTH_INNER_STAT_OFF: usize = 0x68;

/// Which engine deferred-destroy queue owns an entity based on `[entity + 0x9c]`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DestroyRoute {
    Vehicle,
    Ped,
    Unsupported,
}

/// Classifies an entity number (`[entity + 0x9c]`) into the exact destroy queue that owns it.
/// Routing a ped into the vehicle destroy queue (`Site::Destroy`) leaves its ped destroy
/// component unmarked and causes null-deref crashes in engine population cleanup (`+0x24a5eee`).
pub const fn destroy_route(entity_number: u32) -> DestroyRoute {
    match entity_number & ENTITY_KIND_MASK {
        ENTITY_KIND_VEH => DestroyRoute::Vehicle,
        ENTITY_KIND_PED => DestroyRoute::Ped,
        _ => DestroyRoute::Unsupported,
    }
}

/// Action manager singleton pointer in `.data` (`[mgr + 0x8]` = the sorted action-result table).
pub const ACTION_MGR: usize = 0x0abb_6490;
/// In the action-result table: its entry array (16-byte `{ hash: u32, _pad: u32, result: usize }`)
/// and the `u16` entry count, as [`Site::LookupActionResult`] reads them.
pub const ACTION_TABLE: usize = 0x8;
pub const ACTION_TABLE_ENTRIES: usize = 0xa0;
pub const ACTION_TABLE_COUNT: usize = 0xa8;
/// Ped extensible record -> task tree holder, active melee task -> its action result,
/// action result -> its `u32` hash (as the melee-action query command reads them).
pub const PED_INTEL: usize = 0x650;
pub const MELEE_TASK_RESULT: usize = 0x128;
pub const ACTION_RESULT_HASH: usize = 0x10;
/// Ped task trees, read strictly read-only by the task-tree probe (build `1.0.2.1`).
///
/// The holder returned by [`Site::PedFromNumber`] keeps four task-tree pointers at
/// `+0x650` / `+0x658` / `+0x660` / `+0x668` (every one searched by the title's task
/// finder `0x144f3ea40`; the combined finder `0x145203960` takes `+0x650` and `+0x660`).
/// A tree keeps its active priority slot (`i32`, `-1` = idle) at `+0x10` and one root
/// task per slot at `+0x20 + slot * 8` (the finder walks slots `0..=5`). A task keeps
/// its type id in the low 11 bits of `+0xd0` (`0x7ff` = invalid) and `[task + 0x68]`
/// child tasks inline at `+0x20 + k * 8` (so at most 9).
pub const TASK_TREE_OFFSETS: [usize; 4] = [0x650, 0x658, 0x660, 0x668];
pub const TASK_TREE_ACTIVE: usize = 0x10;
pub const TASK_TREE_SLOTS: usize = 0x20;
pub const TASK_TREE_MAX_SLOT: usize = 5;
pub const TASK_TYPE_WORD: usize = 0xd0;
pub const TASK_TYPE_MASK: u32 = 0x7ff;
pub const TASK_TYPE_INVALID: u32 = 0x7ff;
pub const TASK_CHILDREN: usize = 0x20;
pub const TASK_CHILD_COUNT: usize = 0x68;
pub const TASK_MAX_CHILDREN: usize = (TASK_CHILD_COUNT - TASK_CHILDREN) / 8;
/// The sites the task-tree probe needs.
pub const TASK_TREE_SITES: &[Site] = &[Site::ResolvePed, Site::PedFromNumber];
const _: () = assert!(TASK_TREE_OFFSETS[0] == PED_INTEL && TASK_MAX_CHILDREN == 9);
/// Verified unarmed human melee action-result hashes captured in live build `1.0.2.1` gameplay.
pub const DEFAULT_HUMAN_MELEE_ACTIONS: [u32; 4] = [0x1368_4847, 0xf1cd_ead7, 0xd36b_5cd6, 0x825d_cd4c];
/// The sites reading and validating melee action hashes.
pub const MELEE_ACTIONS: &[Site] = &[Site::ResolvePed, Site::PedFromNumber, Site::FindMeleeActionTask, Site::LookupActionResult];

/// `fwTimer::StartUserPause(mask: u8) -> usize` image offset and first 7 whole
/// instruction bytes (`push rsi ; push rdi ; push rbx ; sub rsp, 30h`), diverted
/// so `Esc` / map / settings menus open while the 3D world runs live underneath.
pub const USER_PAUSE_AT: usize = 0x222_69b0;
pub const USER_PAUSE_HEAD: &[u8] = &[0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x30];
const _: () = {
    assert!(USER_PAUSE_HEAD.len() >= 5 && USER_PAUSE_HEAD.len() <= 8);
    assert!(USER_PAUSE_AT % 64 <= 64 - 8);
};

/// Pause / frontend UI globals in `.data` (build `1.0.2.1`): used read-only to avoid
/// mistaking the pause/map menu for a story cutscene, and to release any pre-held
/// menu pause handles via [`Site::EndUserPause`] when multiplayer goes live.
pub const UI_FRONTEND_ACTIVE: usize = 0x0984_8c01;
pub const UI_STATE_MGR: usize = 0x0aae_3b70;
pub const UI_STATE_OFFSET: usize = 0x1a0;
pub const UI_STATE_PAUSE_MENU: u32 = 4;
pub const CPAUSE_HANDLE: usize = 0x078c_cb00;
pub const FRONTEND_PAUSE_HANDLE: usize = 0x07bb_4c98;
/// Story protagonist manager pointer in `.data`, secondary protagonist key (`+0x138`),
/// and inline protagonist-switch controller offset (`+0x158`) in build `1.0.2.1`.
pub const PROTAGONIST_MGR: usize = 0x0a94_b7a8;
pub const PROTAGONIST_SECONDARY_KEY: usize = 0x138;
pub const PROTAGONIST_SWITCH_CTRL: usize = 0x158;

/// The `u32` a weapon transaction id keeps when the title refused it.
pub const INVALID_TX_SENTINEL: usize = 0x0ab3_cd80;
/// Where an inventory component's transaction queue begins.
pub const INVENTORY_QUEUE: usize = 0x190;

/// The grant request's virtual table (`.rdata`).
pub const CASH_GRANT_VTABLE: usize = 0x670_ed20;
/// The currency and the item the wallet is counted in.
pub const CASH_CURRENCY: u32 = 0x7c40_7083;
pub const CASH_ITEM: u32 = 0x96f2_de61;
/// The entry a cash grant carries.
pub const CASH_REWARD_ITEM: u32 = 0x64c3_5a35;
/// The grant request's kind and reason, as the title's own reward path fills them.
pub const CASH_GRANT_KIND: u32 = 0xbc94_03c8;
pub const CASH_GRANT_REASON: u32 = 0xe945_8527;
/// The mode `GrantCash` is called with.
pub const CASH_GRANT_MODE: u8 = 2;

/// The sites reading and granting the local player's cash need.
pub const CASH: &[Site] = &[Site::GetLocalPlayerInventory, Site::CashBalance, Site::GrantCash];

/// One entry of a cash grant: the item and the amount (a float, as the title keeps it).
#[repr(C)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CashGrantEntry {
    pub item: u32,
    pub amount: f32,
    pub flags: u32,
}

/// The title's grant request, as its own reward path fills it (`GrantCash`
/// reads it and copies both arrays before it returns).
#[repr(C, align(8))]
#[derive(Debug, Clone, Copy)]
pub struct CashGrantRequest {
    pub vtable: usize,
    pub context: u64,
    pub kind: u32,
    pub flags: u32,
    pub reason: u32,
    pub reserved: u32,
    pub capacity: u32,
    pub count: u32,
    pub entries: *const CashGrantEntry,
    pub extra_capacity: u32,
    pub extra_count: u32,
    pub extra: usize,
}

impl CashGrantRequest {
    /// The request granting the one `entry`, with the virtual table at `vtable`
    /// (the image base plus [`CASH_GRANT_VTABLE`]). `entry` must outlive the call.
    pub fn new(vtable: usize, entry: &CashGrantEntry) -> CashGrantRequest {
        CashGrantRequest {
            vtable,
            context: 0,
            kind: CASH_GRANT_KIND,
            flags: 0,
            reason: CASH_GRANT_REASON,
            reserved: 0,
            capacity: 1,
            count: 1,
            entries: entry,
            extra_capacity: 0,
            extra_count: 0,
            extra: 0,
        }
    }
}

/// The entry granting `amount` of cash.
pub fn cash_entry(amount: u32) -> CashGrantEntry {
    CashGrantEntry { item: CASH_REWARD_ITEM, amount: amount as f32, flags: 0 }
}

/// The sites giving a stand-in a weapon needs.
pub const WEAPONS: &[Site] = &[Site::ResolvePed, Site::GetPedInventoryComp, Site::SubmitWeaponAcq];

/// The title's request to add one weapon to an inventory, as its own
/// weapon-pickup path fills it (`SubmitWeaponAcq` reads it).
#[repr(C, align(16))]
#[derive(Debug, Clone, Copy)]
pub struct WeaponAcqRequest {
    pub reserved: [u8; 0x28],
    pub inventory_slot_override: u64,
    pub context: [u8; 0x34],
    pub weapon: u32,
    pub source_context: u32,
    pub source_inventory: u32,
    pub reason: u32,
    pub ammo_quantity: u32,
    pub slot_key: u32,
    pub reserved_after_slot: u32,
    pub flags: [u8; 8],
    /// The tail up to 0x90, explicit so every byte handed to the title is zero (never padding).
    pub tail: [u8; 8],
}

impl WeaponAcqRequest {
    /// The request for `weapon`, everything else as the title's own path sets it.
    pub fn new(weapon: u32) -> WeaponAcqRequest {
        WeaponAcqRequest {
            reserved: [0; 0x28],
            inventory_slot_override: 0x1_0000_0001,
            context: [0; 0x34],
            weapon,
            source_context: 0,
            source_inventory: 0,
            reason: 0xe519_1663,
            ammo_quantity: 0,
            slot_key: 0xa121_2100,
            reserved_after_slot: 0,
            flags: [0; 8],
            tail: [0; 8],
        }
    }
}

/// The callback storage `SubmitWeaponAcq` takes (left empty: the title owns the transaction).
#[repr(C, align(16))]
#[derive(Debug, Default)]
pub struct WeaponAcqCallbacks(pub [u64; 13]);

/// `(entity_ptr, *mut Entity, 2)`: the 16-byte script id of an entity.
pub const ENTITY_ID: (usize, &[u8]) = (0x2a_6520, &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x38]);
/// The script lock, and the pools of the world's vehicles, people, and objects.
pub const SCRIPT_LOCK: usize = 0xaad_44e0;
pub const VEHICLE_POOL: usize = 0xabb_e8c8;
pub const PED_POOL: usize = 0xabb_6918;
/// Read-only live script/mission vehicle counter (`vehicleCountByPopType[7]`, hard-capped at `< 0x65` = `100`
/// in build `1.0.2.1` `0x164_2a80`) and vehicle request manager (`+0x64` = pending requests, `0x4ab_8720`).
pub const VEHICLE_SCRIPT_COUNT: usize = 0xa4a_ca50;
pub const VEHICLE_REQ_MGR: usize = 0xa92_2f10;
pub const VEHICLE_REQ_PENDING_OFF: usize = 0x64;
/// Read-only world entity manager global pointer (`+0x3290` pending vehicle creation set:
/// `u32 cap = 100, u32 count, u32 ids[100]`, overflow past 100 corrupts the object lock at `+0x3428`).
pub const WORLD_ENTITY_MGR: usize = 0x99a_ad30;
pub const PENDING_VEH_SET_OFF: usize = 0x3290;
pub const PENDING_VEH_CAP: u32 = 100;
/// Refuse new vehicle creation requests while the pending vehicle table holds at least this many entries.
pub const PENDING_VEH_GUARD: u32 = 60;
/// Read-only global script entity reference pool header pointer (`+0x0c` cap u32, `+0x10` in-use u32).
pub const SCRIPT_REF_POOL: usize = 0x98f_84a0;
/// Read-only `CScriptEntityExtension` pool pointer (`DAT_147bc4fd8`, stride `0x78`, `Pool` layout)
/// allocated by `Site::AddToWorld` / `SetEntityAsMissionEntity` (`FUN_140cb5900`).
/// Exhausting its free list (`(_free as u32) == POOL_FREE_EMPTY`) triggers `int3` at `+0xcb5a5b`.
pub const SCRIPT_ENTITY_EXT_POOL: usize = 0x7bc_4fd8;
pub const SCRIPT_ENTITY_EXT_STRIDE: u32 = 0x78;
pub const POOL_FREE_EMPTY: u32 = 0x1_fffe;
/// Verified build `1.0.2.1` world object pool (`0x5ad_8f2c`, `0x1d3_2e49`, stride `0x110`).
pub const OBJECT_POOL: usize = 0xabb_e2e8;
pub const OBJECT_STRIDE: u32 = 0x110;
/// The bounds a person record's size must fall in (read from the pool header).
pub const PED_STRIDE_MIN: u32 = 0x100;
pub const PED_STRIDE_MAX: u32 = 0x2000;
/// In an entity: its model's record, its kind, its packed world position, and its entity number.
pub const ENTITY_MODEL: usize = 0x20;
pub const ENTITY_KIND: usize = 0x30;
pub const ENTITY_POS: usize = 0x70;
pub const ENTITY_NUMBER: usize = 0x9c;
/// In a model record: its number and key.
pub const MODEL_NUMBER: usize = 0x5c;
pub const MODEL_KEY: usize = 0x60;
/// A model number that is none.
pub const NO_MODEL: u32 = 0x3f_ffff;
/// In a model record: its kind in the low three bits of this byte
/// ([`MODEL_KIND_VEHICLE`] for a vehicle's), and in a vehicle's model record
/// the vehicle type (`m_vehicleType`), as the `IS_THIS_MODEL_A_*` commands
/// of build 1.0.2.1 read them.
pub const MODEL_KIND_OFFSET: usize = 0x99;
pub const MODEL_KIND_MASK: u8 = 0x7;
pub const MODEL_KIND_VEHICLE: u8 = 5;
/// Verified build `1.0.2.1` `CModelInfo` kind for ped models (`FUN_14075f0e0`).
pub const MODEL_KIND_PED: u8 = 6;
pub const VEHICLE_TYPE_OFFSET: usize = 0x1dc;
/// Verified build `1.0.2.1` `m_vehicleType` value for helicopters (`0x213_bd70` / `IsThisModelAHeli`).
pub const VEHICLE_TYPE_HELI: u32 = 5;
/// Verified build `1.0.2.1` `CModelInfo` store & hash-table globals (`0x0bf_810`, `0x4e9_29d0`).
pub const MODEL_INFO_PTRS: usize = 0x76d_5c98;
pub const MODEL_INFO_STRIDE: usize = 0x76d_5ca0;
pub const MODEL_INFO_BITMAP: usize = 0x76d_5cc0;
pub const MODEL_INFO_HT_BASE: usize = 0x76d_5cd0;
pub const MODEL_INFO_HT_BUCKETS: usize = 0x76d_5cd4;
pub const MODEL_INFO_HT_BUCKET_START: usize = 0x08;
pub const MODEL_INFO_HT_BUCKET_STRIDE: usize = 0x58;
pub const MODEL_INFO_HT_COUNT_OFF: usize = 0x04;
pub const MODEL_INFO_HT_KEYS_OFF: usize = 0x08;
pub const MODEL_INFO_HT_INDICES_OFF: usize = 0x18;
pub const MODEL_INFO_INDEX_MASK: u32 = 0x003f_ffff;
/// Entity kinds at [`ENTITY_KIND`].
pub const KIND_VEHICLE: u8 = 2;
pub const KIND_PED: u8 = 3;
pub const KIND_OBJECT: u8 = 4;
/// MetaPed component offsets for layered clothing items (build 1.0.2.1).
pub const METAPED_LAYERS: usize = 0x154;
pub const METAPED_ITEMS_COUNT: usize = 0x160;
pub const METAPED_ITEMS_CHUNKS: usize = 0x168;
pub const METAPED_LAYER_TYPES: usize = 0x300;
/// Read-only ECS Component `0x0C` (Vehicle Control) globals & property keys (build 1.0.2.1).
pub const ECS_ROW_WIDTH: usize = 0xabb_dfe4;
pub const ECS_IDX_TABLE: usize = 0xabb_dff0;
pub const ECS_COMP_META: usize = 0xabb_e000;
pub const ECS_VEH_ARCHETYPE_MASK: u32 = 0x003e_0000;
pub const ECS_VEH_ARCHETYPE: u32 = 0x0004_0000;
pub const ECS_SLOT_MASK: u32 = 0x0001_ffff;
pub const ECS_COMP_VEH_CONTROL: usize = 0x0c;
pub const VEH_PROP_STEERING: u32 = 0x74d5_e091;
pub const VEH_PROP_THROTTLE: u32 = 0xea01_51dc;
pub const VEH_PROP_BRAKE: u32 = 0x0e83_633c;
pub const VEH_PROP_HANDBRAKE: u32 = 0x281e_61a5;
/// Per-frame script override flags used by `SET_VEHICLE_STEER_BIAS` (`+0x4a9_c27f`).
pub const VEH_CONTROL_OVERRIDE_FLAGS: u32 = 0x1002;
/// The sites writing live vehicle control inputs (`steering`, `throttle`, `brake`).
pub const VEHICLE_CONTROLS: &[Site] = &[Site::GetVehControlComp, Site::SetVehControlProp];
/// Read-only streaming range allocator globals for fragmentation probing (build 1.0.2.1).
pub const ALLOC_COUNT: usize = 0x908_f01c;
pub const ALLOC_NODES: usize = 0x908_f020;
pub const ALLOC_BOUNDARY: usize = 0x908_f02e;
pub const ALLOC_HEAD: usize = 0x908_f030;
pub const ALLOC_SENTINEL: usize = 0x908_f032;
pub const ALLOC_NODE_STRIDE: usize = 20;

/// The sites asking for a vehicle needs (plus the vehicle pool and ENTITY_ID).
pub const VEHICLES: &[Site] = &[Site::VehicleRequest, Site::Destroy, Site::LockEnter, Site::LockLeave];

/// The sites a person needs (making, dressing is optional but wanted).
/// Character models are requested through the script commands (`RequestModel`,
/// `HasModelLoaded`, `SetModelAsNoLongerNeeded`), not the inner function sites.
pub const PEOPLE: &[Site] = &[
    Site::PedParams,
    Site::CreatePed,
    Site::AddToWorld,
    Site::ResetAlpha,
    Site::Destroy,
    Site::ModelId,
    Site::LockEnter,
    Site::LockLeave,
];

#[repr(C, align(16))]
pub struct Matrix(pub [f32; 16]);

/// The creation record +0x9ac2e0 fills and +0x3b6a750 reads.
#[repr(C, align(16))]
pub struct PedRecord(pub [u8; 0x180]);

impl PedRecord {
    /// The kind of ped, and of its making, that a script's ped has.
    pub fn mark_as_script_ped(&mut self) {
        self.0[0x00..0x02].copy_from_slice(&1u16.to_le_bytes());
        self.0[0x04..0x08].copy_from_slice(&7u32.to_le_bytes());
        self.0[0x08..0x0a].copy_from_slice(&6u16.to_le_bytes());
        self.0[0x60] = 0;
        self.0[0x64] = 1;
        self.0[0x69] = 1;
    }
}

#[repr(C)]
#[derive(Debug, Default)]
pub struct OutfitHandle {
    pub outfit: u32,
    pub kind: u32,
    pub flags: u32,
}

#[repr(C, align(16))]
#[derive(Default)]
pub struct Zeroes(pub [u64; 4]);

/// The title's vehicle request, as +0x4abe250 reads it (vehicles: kept here
/// so its layout is checked now).
#[repr(C, align(16))]
pub struct VehicleAsk {
    pub model: u64,
    pub random_type: u32,
    pub _pad0: u32,
    pub variant: usize,
    pub config: u32,
    pub slot: i32,
    pub position: [f32; 4],
    pub heading: f32,
    pub placement: f32,
    pub options: [u8; 0x18],
    pub lift: f32,
    pub spacing: f32,
    pub _pad1: [u8; 8],
    pub parts_capacity: u32,
    pub parts_count: u32,
    pub parts: *const u32,
    pub parts_inline: [u32; 9],
    pub _pad2: [u8; 12],
    pub rotation: [f32; 4],
    pub script: u32,
    pub source: i32,
    pub adjust: f32,
    pub _pad3: u32,
}

/// The title's pool header (vehicles, people).
#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct Pool {
    pub storage: usize,
    pub stride: u32,
    pub capacity: u32,
    pub used: u32,
    pub _reserved: u32,
    pub _pages: usize,
    pub _free: u64,
    pub slots: usize,
    pub mask: u32,
}

const _: () = {
    use std::mem::{offset_of, size_of};
    assert!(size_of::<VehicleAsk>() == 0xc0);
    assert!(offset_of!(VehicleAsk, slot) == 0x1c);
    assert!(offset_of!(VehicleAsk, position) == 0x20);
    assert!(offset_of!(VehicleAsk, heading) == 0x30);
    assert!(offset_of!(VehicleAsk, options) == 0x38);
    assert!(offset_of!(VehicleAsk, lift) == 0x50);
    assert!(offset_of!(VehicleAsk, parts_capacity) == 0x60);
    assert!(offset_of!(VehicleAsk, parts) == 0x68);
    assert!(offset_of!(VehicleAsk, parts_inline) == 0x70);
    assert!(offset_of!(VehicleAsk, rotation) == 0xa0);
    assert!(offset_of!(VehicleAsk, script) == 0xb0);
    assert!(offset_of!(VehicleAsk, adjust) == 0xb8);
    assert!(size_of::<PedRecord>() == 0x180);
    assert!(std::mem::align_of::<PedRecord>() == 16);
    assert!(size_of::<Matrix>() == 64);
    assert!(size_of::<OutfitHandle>() == 12);
    assert!(offset_of!(Pool, capacity) == 0x0c);
    assert!(offset_of!(Pool, used) == 0x10);
    assert!(offset_of!(Pool, _free) == 0x20);
    assert!(offset_of!(Pool, slots) == 0x28);
    assert!(SITES.len() <= 64);
    assert!(size_of::<CashGrantEntry>() == 12);
    assert!(size_of::<CashGrantRequest>() == 0x40);
    assert!(std::mem::align_of::<CashGrantRequest>() == 8);
    assert!(offset_of!(CashGrantRequest, kind) == 0x10);
    assert!(offset_of!(CashGrantRequest, reason) == 0x18);
    assert!(offset_of!(CashGrantRequest, capacity) == 0x20);
    assert!(offset_of!(CashGrantRequest, entries) == 0x28);
    assert!(offset_of!(CashGrantRequest, extra_capacity) == 0x30);
    assert!(offset_of!(CashGrantRequest, extra) == 0x38);
    assert!(size_of::<WeaponAcqRequest>() == 0x90);
    assert!(std::mem::align_of::<WeaponAcqRequest>() == 16);
    assert!(offset_of!(WeaponAcqRequest, inventory_slot_override) == 0x28);
    assert!(offset_of!(WeaponAcqRequest, weapon) == 0x64);
    assert!(offset_of!(WeaponAcqRequest, reason) == 0x70);
    assert!(offset_of!(WeaponAcqRequest, slot_key) == 0x78);
    assert!(offset_of!(WeaponAcqRequest, flags) == 0x80);
    assert!(offset_of!(WeaponAcqRequest, tail) == 0x88);
    assert!(size_of::<WeaponAcqCallbacks>() == 104 + 8);
};

impl Pool {
    /// Whether this looks like the title's vehicle pool, as its own code
    /// reads it: records of 0x100 bytes, 1..=16384 of them, mask 0x1ffff.
    pub fn sane_for_vehicles(&self) -> bool {
        self.storage != 0 && self.slots != 0 && self.stride == 0x100 && (1..=16_384).contains(&self.capacity) && self.mask == 0x1_ffff
    }

    /// Whether this looks like the title's person pool, as its own code reads
    /// it. The record size is read from the header by the title itself
    /// (`mov r11d, [pool+8]` before each index), never a constant in its code,
    /// so it is only bounded here: 0x100..=0x2000 bytes.
    pub fn sane_for_peds(&self) -> bool {
        self.storage != 0
            && self.slots != 0
            && (PED_STRIDE_MIN..=PED_STRIDE_MAX).contains(&self.stride)
            && (1..=16_384).contains(&self.capacity)
            && self.mask == 0x1_ffff
    }

    /// Whether this looks like the title's object pool (`OBJECT_POOL`, stride `0x110`).
    pub fn sane_for_objects(&self) -> bool {
        self.storage != 0
            && self.slots != 0
            && self.stride == OBJECT_STRIDE
            && (1..=32_768).contains(&self.capacity)
            && self.mask == 0x1_ffff
    }

    /// Whether this looks like the title's `CScriptEntityExtension` pool
    /// (`SCRIPT_ENTITY_EXT_POOL`, stride `0x78`, mask `0x1ffff`).
    pub fn sane_for_script_entity_ext(&self) -> bool {
        self.storage != 0
            && self.slots != 0
            && self.stride == SCRIPT_ENTITY_EXT_STRIDE
            && (1..=16_384).contains(&self.capacity)
            && self.mask == 0x1_ffff
    }

    /// Whether the lock-free pool free list still holds at least one free slot.
    /// Low 32 bits equal [`POOL_FREE_EMPTY`] (`0x1fffe`) when empty (`FUN_140cb5900` -> `int3`).
    pub fn has_free_slot(&self) -> bool {
        (self._free as u32) != POOL_FREE_EMPTY && self.used < self.capacity
    }

    /// The generation the title keeps in a slot's upper bits (its handles are
    /// `(state & 0xfffe0000) | index`).
    pub fn generation(state: u32) -> u16 {
        (state >> 17) as u16
    }

    /// Whether slot state `state` is a record in use.
    pub fn in_use(&self, state: u32) -> bool {
        state & self.mask == self.mask
    }
}

/// Decodes a 16-byte packed entity position at `[entity + ENTITY_POS]` (`0x4dc_3790`):
/// `[local_x: f32, local_y: f32, world_z: f32, cell_x: i16, cell_y: i16]` where each
/// spatial grid cell spans `32.0 m` (`0x615_9c90`).
pub fn decode_entity_pos(raw: [u8; 16]) -> Option<[f32; 3]> {
    let lx = f32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
    let ly = f32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
    let lz = f32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]);
    let cx = i16::from_le_bytes([raw[12], raw[13]]);
    let cy = i16::from_le_bytes([raw[14], raw[15]]);
    let out = [lx + f32::from(cx) * 32.0, ly + f32::from(cy) * 32.0, lz];
    out.iter().all(|c| c.is_finite()).then_some(out)
}

/// The title's vehicle request for `model` at `at` facing `heading`
/// (radians), filled as its own plain path fills it. `parts` must then be
/// pointed at `parts_inline` by the caller (the record does not move after).
pub fn vehicle_ask(model: u64, at: [f32; 3], heading: f32) -> VehicleAsk {
    let mut options = [0u8; 0x18];
    // +0x3a and +0x45, the two the title's plain path sets.
    options[2] = 1;
    options[0xd] = 1;
    VehicleAsk {
        model,
        random_type: 0,
        _pad0: 0,
        variant: 0,
        config: 0,
        slot: -1,
        position: [at[0], at[1], at[2], 0.0],
        heading,
        placement: 0.0,
        options,
        lift: 0.0,
        spacing: 3.0,
        _pad1: [0; 8],
        parts_capacity: 9,
        parts_count: 0,
        parts: std::ptr::null(),
        parts_inline: [0; 9],
        _pad2: [0; 12],
        rotation: [0.0; 4],
        script: 0,
        source: -1,
        adjust: 0.0,
        _pad3: 0,
    }
}

/// The matrix of something upright at `at` facing `heading` (radians, 0
/// north, counter-clockwise): right, forward, up, position.
pub fn upright(at: [f32; 3], heading: f32) -> [f32; 16] {
    let (sin, cos) = heading.sin_cos();
    [cos, sin, 0.0, 0.0, -sin, cos, 0.0, 0.0, 0.0, 0.0, 1.0, 0.0, at[0], at[1], at[2], 0.0]
}

/// Which sites of `found` (bit per [`Site`]) are missing from `needed`.
pub fn missing(found: u64, needed: &[Site]) -> Vec<Site> {
    needed.iter().copied().filter(|s| found & (1u64 << *s as u8) == 0).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_upright_matrix_faces_its_heading() {
        let m = upright([1.0, 2.0, 3.0], 0.0);
        assert_eq!(&m[0..3], &[1.0, 0.0, 0.0]);
        assert_eq!(&m[4..7], &[-0.0, 1.0, 0.0]);
        assert_eq!(&m[12..15], &[1.0, 2.0, 3.0]);
        let m = upright([0.0; 3], std::f32::consts::FRAC_PI_2);
        assert!((m[4] + 1.0).abs() < 1e-6 && m[5].abs() < 1e-6, "{:?}", &m[4..7]);
        // Orthonormal for any heading.
        for k in 0..16 {
            let m = upright([0.0; 3], k as f32 * 0.4);
            let dot = m[0] * m[4] + m[1] * m[5];
            let len = (m[0] * m[0] + m[1] * m[1]).sqrt();
            assert!(dot.abs() < 1e-6 && (len - 1.0).abs() < 1e-6);
        }
    }

    #[test]
    fn every_site_is_listed_once_and_in_order() {
        assert_eq!(SITES.len(), 50);
        assert_eq!(USER_PAUSE_HEAD.len(), 7);
        assert_eq!(SITES[Site::SetTimeScaleCombineMode as usize].1, 0x222_6a90);
        assert_eq!(SITES[Site::SetTimeScaleCombineMode as usize].2, &[0x89, 0x0d, 0x1a, 0x0e, 0x95, 0x08, 0xc3]);
        assert_eq!(SITES[Site::GetEntityCollider as usize].1, 0x50b_b780);
        assert_eq!(SITES[Site::GetEntityLocalInertia as usize].1, 0x57_7660);
        assert_eq!(SITES[Site::PedHealthComp as usize].1, 0x504_9640);
        assert_eq!(
            SITES[Site::PedHealthComp as usize].2,
            &[0xb8, 0x11, 0x05, 0x00, 0x00, 0x48, 0x8d, 0x15, 0x64, 0x5d, 0xb7, 0x05]
        );
        assert_eq!(SITES[Site::PedControlComp as usize].1, 0x4fa_1860);
        assert_eq!(
            SITES[Site::PedControlComp as usize].2,
            &[0x89, 0xc8, 0x25, 0x00, 0x00, 0x3e, 0x00, 0x3d, 0x00, 0x00, 0x06, 0x00, 0x75, 0x3a]
        );
        for (i, (site, at, head)) in SITES.iter().enumerate() {
            assert_eq!(*site as usize, i);
            assert!(head.len() >= 5, "{site:?}");
            assert!(SITES[..i].iter().all(|(_, place, _)| place != at), "{site:?} twice");
        }
    }

    #[test]
    fn a_script_ped_record_is_marked_as_the_recipe_says() {
        let mut r = PedRecord([0xaa; 0x180]);
        r.mark_as_script_ped();
        assert_eq!(&r.0[0..2], &[1, 0]);
        assert_eq!(&r.0[4..8], &[7, 0, 0, 0]);
        assert_eq!(&r.0[8..10], &[6, 0]);
        assert_eq!((r.0[0x60], r.0[0x64], r.0[0x69]), (0, 1, 1));
        assert_eq!(r.0[0x61], 0xaa, "nothing else touched");
    }

    #[test]
    fn the_vehicle_pool_and_request_are_checked_as_the_title_has_them() {
        let pool = Pool { storage: 0x1000, stride: 0x100, capacity: 300, used: 5, _reserved: 0, _pages: 0, _free: 0, slots: 0x2000, mask: 0x1_ffff };
        assert!(pool.sane_for_vehicles());
        assert!(pool.in_use(0x1_ffff) && pool.in_use(0xff_ffff) && !pool.in_use(0x1_fffe));
        assert!(!Pool { stride: 0x110, ..pool }.sane_for_vehicles());
        assert!(!Pool { capacity: 0, ..pool }.sane_for_vehicles());
        assert!(!Pool { capacity: 20_000, ..pool }.sane_for_vehicles());
        assert!(!Pool { mask: 0xffff, ..pool }.sane_for_vehicles());
        assert!(!Pool { storage: 0, ..pool }.sane_for_vehicles());
        let a = vehicle_ask(0xabc, [1.0, 2.0, 3.0], 1.5);
        let bytes = unsafe { std::slice::from_raw_parts((&raw const a).cast::<u8>(), std::mem::size_of::<VehicleAsk>()) };
        assert_eq!(&bytes[0..8], &0xabcu64.to_le_bytes());
        assert_eq!(&bytes[0x1c..0x20], &(-1i32).to_le_bytes(), "slot -1");
        assert_eq!(&bytes[0x20..0x24], &1.0f32.to_le_bytes());
        assert_eq!(&bytes[0x30..0x34], &1.5f32.to_le_bytes(), "heading");
        assert_eq!((bytes[0x3a], bytes[0x45]), (1, 1), "the two options the plain path sets");
        assert_eq!(&bytes[0x54..0x58], &3.0f32.to_le_bytes(), "spacing");
        assert_eq!(&bytes[0x60..0x64], &9u32.to_le_bytes(), "parts capacity");
        assert_eq!(&bytes[0xb4..0xb8], &(-1i32).to_le_bytes(), "source -1");
        assert_eq!((KIND_VEHICLE, KIND_PED), (2, 3));
        assert_eq!(VEHICLES.len(), 4);
    }

    #[test]
    fn a_weapon_request_is_filled_as_the_title_fills_it() {
        let r = WeaponAcqRequest::new(0x1234_5678);
        // SAFETY: reading a plain repr(C) value's bytes.
        let bytes = unsafe { std::slice::from_raw_parts((&raw const r).cast::<u8>(), std::mem::size_of::<WeaponAcqRequest>()) };
        assert_eq!(bytes.len(), 0x90);
        assert!(bytes[..0x28].iter().all(|b| *b == 0));
        assert_eq!(&bytes[0x28..0x30], &0x1_0000_0001u64.to_le_bytes());
        assert_eq!(&bytes[0x64..0x68], &0x1234_5678u32.to_le_bytes());
        assert_eq!(&bytes[0x70..0x74], &0xe519_1663u32.to_le_bytes());
        assert_eq!(&bytes[0x78..0x7c], &0xa121_2100u32.to_le_bytes());
        assert!(bytes[0x80..0x90].iter().all(|b| *b == 0));
        assert_eq!((INVALID_TX_SENTINEL, INVENTORY_QUEUE), (0x0ab3_cd80, 0x190));
        assert_eq!(WEAPONS, &[Site::ResolvePed, Site::GetPedInventoryComp, Site::SubmitWeaponAcq]);
        assert_eq!(SITES[Site::SubmitWeaponAcq as usize].1, 0x2ee_4c60);
        assert_eq!(SITES[Site::GetPedInventoryComp as usize].1, 0x4d_d470);
    }

    #[test]
    fn a_cash_grant_is_laid_out_as_the_title_reads_it() {
        let entry = cash_entry(100_000);
        assert_eq!((entry.item, entry.amount, entry.flags), (0x64c3_5a35, 100_000.0, 0));
        let r = CashGrantRequest::new(0x1_4670_ed20, &entry);
        // SAFETY: reading a plain repr(C) value's bytes.
        let bytes = unsafe { std::slice::from_raw_parts((&raw const r).cast::<u8>(), std::mem::size_of::<CashGrantRequest>()) };
        assert_eq!(bytes.len(), 0x40);
        assert_eq!(&bytes[0..8], &0x1_4670_ed20u64.to_le_bytes());
        assert!(bytes[8..0x10].iter().all(|b| *b == 0), "no context");
        assert_eq!(&bytes[0x10..0x14], &0xbc94_03c8u32.to_le_bytes());
        assert_eq!(&bytes[0x18..0x1c], &0xe945_8527u32.to_le_bytes());
        assert_eq!(&bytes[0x20..0x28], &[1, 0, 0, 0, 1, 0, 0, 0], "one entry, room for one");
        assert_eq!(&bytes[0x28..0x30], &((&raw const entry) as u64).to_le_bytes());
        assert!(bytes[0x30..0x40].iter().all(|b| *b == 0), "no extra entries");
        // Every amount a batch can carry is exact as a float.
        assert_eq!(cash_entry(99_999).amount as u32, 99_999);
        assert_eq!((CASH_CURRENCY, CASH_ITEM, CASH_GRANT_VTABLE, CASH_GRANT_MODE), (0x7c40_7083, 0x96f2_de61, 0x670_ed20, 2));
        assert_eq!(CASH, &[Site::GetLocalPlayerInventory, Site::CashBalance, Site::GrantCash]);
        assert_eq!(SITES[Site::GetLocalPlayerInventory as usize].1, 0x2ed_e700);
        assert_eq!(SITES[Site::CashBalance as usize].1, 0xb1_ef00);
        assert_eq!(SITES[Site::GrantCash as usize].1, 0x1bd_fab0);
    }

    #[test]
    fn the_person_pool_is_checked_with_its_own_record_size() {
        let pool = Pool { storage: 0x1000, stride: 0x6a0, capacity: 1200, used: 80, _reserved: 0, _pages: 0, _free: 0, slots: 0x2000, mask: 0x1_ffff };
        assert!(pool.sane_for_peds());
        assert!(!pool.sane_for_vehicles(), "a person record is not 0x100 bytes");
        assert!(Pool { stride: PED_STRIDE_MIN, ..pool }.sane_for_peds());
        assert!(Pool { stride: PED_STRIDE_MAX, ..pool }.sane_for_peds());
        assert!(!Pool { stride: 0xff, ..pool }.sane_for_peds());
        assert!(!Pool { stride: 0x2001, ..pool }.sane_for_peds());
        assert!(!Pool { capacity: 0, ..pool }.sane_for_peds());
        assert!(!Pool { capacity: 16_385, ..pool }.sane_for_peds());
        assert!(!Pool { mask: 0xffff, ..pool }.sane_for_peds());
        assert!(!Pool { slots: 0, ..pool }.sane_for_peds());
        assert!(!Pool { storage: 0, ..pool }.sane_for_peds());
        // A handle's upper bits are the slot's generation.
        assert_eq!(Pool::generation(0x0006_0000 | 0x1_ffff), 3);
        assert_eq!(Pool::generation(0xfffe_0000 | 0x1_ffff), 0x7fff);
    }

    #[test]
    fn the_melee_action_sites_are_where_the_title_has_them() {
        assert_eq!(SITES[Site::PedFromNumber as usize].1, 0x4da_10f0);
        assert_eq!(SITES[Site::FindMeleeActionTask as usize].1, 0x52f_0240);
        assert_eq!(SITES[Site::LookupActionResult as usize].1, 0x13d_7dc0);
        // `mov edx, 0x8b ; jmp` (the melee action-result task type).
        assert_eq!(&SITES[Site::FindMeleeActionTask as usize].2[..5], &[0xba, 0x8b, 0, 0, 0]);
        // `movzx r8d, word [rcx + 0xa8]`: the table's entry count.
        assert_eq!(SITES[Site::LookupActionResult as usize].2[5] as usize, ACTION_TABLE_COUNT);
        assert_eq!((ACTION_MGR, ACTION_TABLE, ACTION_TABLE_ENTRIES), (0x0abb_6490, 0x8, 0xa0));
        assert_eq!((PED_INTEL, MELEE_TASK_RESULT, ACTION_RESULT_HASH), (0x650, 0x128, 0x10));
        assert_eq!(DEFAULT_HUMAN_MELEE_ACTIONS, [0x1368_4847, 0xf1cd_ead7, 0xd36b_5cd6, 0x825d_cd4c]);
        assert_eq!(MELEE_ACTIONS.len(), 4);
    }

    #[test]
    fn the_vehicle_control_sites_and_properties_match_build_1021() {
        assert_eq!(SITES[Site::GetVehControlComp as usize].1, 0x4ec_2d10);
        assert_eq!(SITES[Site::SetVehControlProp as usize].1, 0x529_9a50);
        assert_eq!(VEHICLE_CONTROLS, &[Site::GetVehControlComp, Site::SetVehControlProp]);
        assert_eq!(
            (VEH_PROP_STEERING, VEH_PROP_THROTTLE, VEH_PROP_BRAKE, VEH_PROP_HANDBRAKE, VEH_CONTROL_OVERRIDE_FLAGS),
            (0x74d5_e091, 0xea01_51dc, 0x0e83_633c, 0x281e_61a5, 0x1002)
        );
    }

    #[test]
    fn missing_sites_are_named() {
        let all = (1u64 << SITES.len()) - 1;
        assert!(missing(all, PEOPLE).is_empty());
        let without_destroy = all & !(1 << Site::Destroy as u8);
        assert_eq!(missing(without_destroy, PEOPLE), vec![Site::Destroy]);
    }

    #[test]
    fn destroy_routes_vehicles_and_peds_to_their_own_queues() {
        assert_eq!(destroy_route(0x0004_0012), DestroyRoute::Vehicle);
        assert_eq!(destroy_route(0x1204_ffff), DestroyRoute::Vehicle);
        assert_eq!(destroy_route(0x0006_0045), DestroyRoute::Ped);
        assert_eq!(destroy_route(0xfe06_1234), DestroyRoute::Ped);
        assert_eq!(destroy_route(0x0002_0001), DestroyRoute::Unsupported);
        assert_eq!(destroy_route(0), DestroyRoute::Unsupported);
        assert_eq!(SITES[Site::DestroyPed as usize].1, 0x124_ce40);
        assert_eq!(SITES[Site::VehDestroyComp as usize].1, 0x4db_6340);
        assert_eq!(SITES[Site::PedDestroyComp as usize].1, 0x4e5_9150);
        assert_eq!(SITES[Site::GetPedMotionData as usize].1, 0x4dd_79f0);
        assert_eq!((PED_MOTION_OVERRIDE_CLIPSET, PED_MOTION_STACK_CLIPSETS, PED_MOTION_STACK_LEN), (0x218, 0x58, 8));
    }

    #[test]
    fn object_pool_and_packed_entity_position_decode_match_build_1021() {
        let pool = Pool { storage: 0x1000, stride: OBJECT_STRIDE, capacity: 4096, used: 120, _reserved: 0, _pages: 0, _free: 0, slots: 0x2000, mask: 0x1_ffff };
        assert!(pool.sane_for_objects());
        assert!(!Pool { stride: 0x100, ..pool }.sane_for_objects());
        assert!(!Pool { capacity: 0, ..pool }.sane_for_objects());
        assert_eq!((OBJECT_POOL, OBJECT_STRIDE, ENTITY_POS, KIND_OBJECT), (0xabb_e2e8, 0x110, 0x70, 4));

        // Verify negative and positive 32 m cell offsets + local coordinates.
        let mut raw = [0u8; 16];
        raw[0..4].copy_from_slice(&1.5f32.to_le_bytes());
        raw[4..8].copy_from_slice(&(-4.25f32).to_le_bytes());
        raw[8..12].copy_from_slice(&7.0f32.to_le_bytes());
        raw[12..14].copy_from_slice(&(-74i16).to_le_bytes());
        raw[14..16].copy_from_slice(&(-172i16).to_le_bytes());
        let p = decode_entity_pos(raw).unwrap();
        assert!((p[0] - (-2366.5)).abs() < 1e-4);
        assert!((p[1] - (-5508.25)).abs() < 1e-4);
        assert!((p[2] - 7.0).abs() < 1e-4);
    }

    #[test]
    fn script_entity_ext_pool_and_crash_guard_offsets_match_build_1021() {
        let pool = Pool {
            storage: 0x1000,
            stride: SCRIPT_ENTITY_EXT_STRIDE,
            capacity: 600,
            used: 120,
            _reserved: 0,
            _pages: 0,
            _free: 0x0000_0005_0000_0042,
            slots: 0x2000,
            mask: 0x1_ffff,
        };
        assert!(pool.sane_for_script_entity_ext());
        assert!(pool.has_free_slot());
        // Exact ABA-tagged empty sentinel observed in live crash (`rax = 0x2580001fffe`).
        assert!(!Pool { _free: 0x0000_0258_0001_fffe, ..pool }.has_free_slot());
        assert!(!Pool { used: 600, ..pool }.has_free_slot());
        assert!(!Pool { stride: 0x80, ..pool }.sane_for_script_entity_ext());
        assert!(!Pool { capacity: 0, ..pool }.sane_for_script_entity_ext());
        assert!(!Pool { mask: 0xffff, ..pool }.sane_for_script_entity_ext());
        assert_eq!(
            (
                SCRIPT_ENTITY_EXT_POOL,
                SCRIPT_ENTITY_EXT_STRIDE,
                POOL_FREE_EMPTY,
                ENTITY_DELETING_OFF,
                ENTITY_POP_TYPE_WORD,
                PED_DESTROY_STATE_OFF,
                VEH_DESTROY_STATE_OFF,
                PED_HEALTH_INNER_OFF,
                PED_HEALTH_INNER_STAT_OFF,
            ),
            (0x7bc_4fd8, 0x78, 0x1_fffe, 0xb0, 0xe8, 0x10, 0x6a0, 0x20, 0x68)
        );
    }
}
