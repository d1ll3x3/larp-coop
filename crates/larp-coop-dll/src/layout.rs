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
}

/// `(entity_ptr, *mut Entity, 2)`: the 16-byte script id of an entity.
pub const ENTITY_ID: (usize, &[u8]) = (0x2a_6520, &[0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xec, 0x38]);
/// The script lock, and the pools of the world's vehicles and people.
pub const SCRIPT_LOCK: usize = 0xaad_44e0;
pub const VEHICLE_POOL: usize = 0xabb_e8c8;
pub const PED_POOL: usize = 0xabb_6918;
/// In an entity: its model's record, its kind, its number among entities.
pub const ENTITY_MODEL: usize = 0x20;
pub const ENTITY_KIND: usize = 0x30;
pub const ENTITY_NUMBER: usize = 0x9c;
/// In a model record: its number and key.
pub const MODEL_NUMBER: usize = 0x5c;
pub const MODEL_KEY: usize = 0x60;
/// A model number that is none.
pub const NO_MODEL: u32 = 0x3f_ffff;
/// Entity kinds at [`ENTITY_KIND`].
pub const KIND_VEHICLE: u8 = 2;
pub const KIND_PED: u8 = 3;
/// MetaPed component offsets for layered clothing items (build 1.0.2.1).
pub const METAPED_LAYERS: usize = 0x154;
pub const METAPED_ITEMS_COUNT: usize = 0x160;
pub const METAPED_ITEMS_CHUNKS: usize = 0x168;
pub const METAPED_LAYER_TYPES: usize = 0x300;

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
    assert!(offset_of!(Pool, slots) == 0x28);
    assert!(SITES.len() <= 32);
};

impl Pool {
    /// Whether this looks like the title's vehicle pool, as its own code
    /// reads it: records of 0x100 bytes, 1..=16384 of them, mask 0x1ffff.
    pub fn sane_for_vehicles(&self) -> bool {
        self.storage != 0 && self.slots != 0 && self.stride == 0x100 && (1..=16_384).contains(&self.capacity) && self.mask == 0x1_ffff
    }

    /// Whether slot state `state` is a record in use.
    pub fn in_use(&self, state: u32) -> bool {
        state & self.mask == self.mask
    }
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
pub fn missing(found: u32, needed: &[Site]) -> Vec<Site> {
    needed.iter().copied().filter(|s| found & (1 << *s as u8) == 0).collect()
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
        assert_eq!(SITES.len(), 25);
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
    fn missing_sites_are_named() {
        let all = (1u32 << SITES.len()) - 1;
        assert!(missing(all, PEOPLE).is_empty());
        let without_destroy = all & !(1 << Site::Destroy as u8);
        assert_eq!(missing(without_destroy, PEOPLE), vec![Site::Destroy]);
    }
}
