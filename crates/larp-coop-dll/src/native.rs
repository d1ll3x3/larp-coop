//! The title's script commands (build 1.0.2.1): ids, handler offsets, the
//! check that a handler is the one with an id, and the argument cells.
//!
//! A handler takes one argument, `{args, results, args_len, results_len}`:
//! arguments are 8-byte cells (an entity is two cells, a 16-byte id; a
//! vector two cells of four floats; a number or flag one), results go to
//! their own cells. A handler begins `cmp dword [rcx+10h], 0 ; js`, and the
//! branch for a negative count writes the handler's own 64-bit id to the
//! first argument cell. Nothing in the image maps names to handlers, so a
//! handler here is its image offset, and its id is compared before anything
//! calls it: a title whose bytes differ gets none of this.
//!
//! Names, ids and argument cells come from a community native database for
//! build 1.0.2.1 (CC BY 4.0); see NOTICE.md.

/// A 16-byte entity id; zero is no entity.
pub type Entity = [u64; 2];

/// The most cells one call passes.
pub const CELLS: usize = 24;

/// Extra build 1.0.2.1 script commands resolved through the image's exception
/// directory (each `RUNTIME_FUNCTION` checked with [`is_handler`]).
pub const SECONDARY_PLAYER_PED: u64 = 0xDA47_D31E_9BE2_9968;
pub const SET_ENTITY_VISIBLE: u64 = 0x37B2_7ED0_E86B_4B03;
pub const IS_ENTITY_VISIBLE: u64 = 0x805B_FB35_0036_9134;
pub const IS_WAYPOINT_ACTIVE: u64 = 0x3954_A11B_DFD4_E440;
pub const GET_WAYPOINT_COORDS: u64 = 0x3C08_78C4_D64C_F2F8;
/// `CHANGE_PLAYER_PED(player_index: u8, new_ped: Entity, keep_tasks: bool, reset_damage: bool, cleanup_old: bool) -> bool`.
pub const CHANGE_PLAYER_PED: u64 = 0x0AB7_68C9_0340_657C;

/// The argument cells of one call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Args {
    cells: [u64; CELLS],
    len: usize,
}

impl Default for Args {
    fn default() -> Args {
        Args { cells: [0; CELLS], len: 0 }
    }
}

impl Args {
    pub fn new() -> Args {
        Args::default()
    }

    pub fn cell(mut self, value: u64) -> Args {
        if self.len < CELLS {
            self.cells[self.len] = value;
            self.len += 1;
        }
        self
    }

    pub fn entity(self, e: Entity) -> Args {
        self.cell(e[0]).cell(e[1])
    }

    pub fn int(self, v: i32) -> Args {
        self.cell(u64::from(v as u32))
    }

    pub fn flag(self, v: bool) -> Args {
        self.cell(u64::from(v))
    }

    pub fn float(self, v: f32) -> Args {
        self.cell(u64::from(v.to_bits()))
    }

    /// x, y, z and an unused fourth float, in two cells.
    pub fn vector(self, v: [f32; 3]) -> Args {
        let pair = |a: f32, b: f32| u64::from(a.to_bits()) | u64::from(b.to_bits()) << 32;
        self.cell(pair(v[0], v[1])).cell(pair(v[2], 0.0))
    }

    pub fn cells(&self) -> &[u64] {
        &self.cells[..self.len]
    }
}

pub fn vector_of(cells: [u64; 4]) -> [f32; 3] {
    [f32::from_bits(cells[0] as u32), f32::from_bits((cells[0] >> 32) as u32), f32::from_bits(cells[1] as u32)]
}

pub fn float_of(cells: [u64; 4]) -> f32 {
    f32::from_bits(cells[0] as u32)
}

pub fn entity_of(cells: [u64; 4]) -> Option<Entity> {
    Some([cells[0], cells[1]]).filter(|e| *e != [0, 0])
}

/// The context a handler takes.
#[repr(C)]
pub struct Context {
    pub args: *mut u64,
    pub results: *mut u64,
    pub args_len: i32,
    pub results_len: i32,
}

const _: () = {
    assert!(std::mem::size_of::<Context>() == 24);
    assert!(std::mem::offset_of!(Context, results) == 8);
    // The handler's own check: `cmp dword [rcx+10h], 0`.
    assert!(std::mem::offset_of!(Context, args_len) == 0x10);
};

pub type Handler = unsafe extern "system" fn(*mut Context);

macro_rules! natives {
    ($($name:ident = $id:literal @ $rva:literal;)*) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        #[repr(u16)]
        pub enum Native { $($name,)* }

        /// Each command's id and handler image offset, in the order of [`Native`].
        pub const NATIVES: &[(Native, u64, usize)] = &[
            $((Native::$name, $id, $rva),)*
        ];
    };
}

natives! {
    GetGameTimer = 0x582c_0998_b098_1713 @ 0x3e8_5810;
    DoesEntityExist = 0xd1f0_e988_2bd4_2914 @ 0x3c0_7510;
    PlayerPedId = 0x6471_f11f_f69d_8a77 @ 0x450_4480;
    GetEntityCoords = 0x6c66_0bb2_5792_a0f9 @ 0x3c0_9d00;
    GetEntityHeading = 0x91d0_aaf8_3dcf_226a @ 0x3c0_9ed0;
    GetEntityRotation = 0x3cd3_4b70_1f63_5079 @ 0x3c0_a7b0;
    GetEntitySpeed = 0x5acc_207e_0494_5aef @ 0x3c0_a900;
    GetEntitySpeedVector = 0x95be_623a_0d24_f67e @ 0x3c0_a880;
    GetEntityModel = 0x6def_2c9a_2589_560c @ 0x3c0_a460;
    GetEntityHealth = 0x158c_3f08_7dc9_7878 @ 0x3c0_9f50;
    IsEntityDead = 0x18af_b445_82a4_e077 @ 0x3c0_ddb0;
    IsEntityInAir = 0xb68d_ff49_7791_c813 @ 0x3c0_ded0;
    SetEntityCoordsNoOffset = 0x53e2_5c7a_dc65_ccae @ 0x3c1_36d0;
    SetEntityHeading = 0xba3b_9ae4_30d4_63f9 @ 0x3c1_3b80;
    SetEntityRotation = 0x0121_bbe1_6337_ceb2 @ 0x3c1_4d00;
    SetEntityVelocity = 0x9169_2e90_e366_4484 @ 0x3c1_4f10;
    SetEntityInvincible = 0x3bd9_0347_5a3c_78c9 @ 0x3c1_4370;
    SetEntityAsMissionEntity = 0xf7d1_a791_23e6_3d77 @ 0x3c1_2f00;
    // (*mut Entity): one cell (pointer to 16-byte entity handle); zeroes handle on success.
    SetEntityAsNoLongerNeeded = 0xc9ab_631c_da6a_22bd @ 0x3c1_2f70;
    SetEntityNoCollisionEntity = 0x7ddc_3c72_1fc8_40f9 @ 0x3c1_4850;
    FreezeEntityPosition = 0x294e_68ab_8261_0485 @ 0x3c0_8a00;
    GetVehiclePedIsUsing = 0xe5d1_5782_9f6b_52fe @ 0x4bf_5050;
    IsPedOnFoot = 0x4c80_a64d_fe01_1982 @ 0x4bd_1280;
    IsPedRunning = 0xe890_d75d_3ad7_9003 @ 0x44c_1430;
    IsPedSprinting = 0xd3f0_3e97_a81b_a832 @ 0x44c_14b0;
    IsPedJumping = 0xff5f_4068_3125_43a6 @ 0x4bd_0ea0;
    IsPedFalling = 0x0e3b_205c_046d_5efd @ 0x4bd_0500;
    IsPedSwimming = 0xed6a_4b3d_621c_d89c @ 0x4bd_1ab0;
    IsPedRagdoll = 0xa7e3_a4aa_b81b_1688 @ 0x4bd_1410;
    SetBlockingOfNonTemporaryEvents = 0x9268_240b_6075_56b2 @ 0x4bd_5cb0;
    SetPedKeepTask = 0xf043_fd10_68e2_c789 @ 0x4bd_95e0;
    SetPedCanRagdoll = 0xa95a_b1d5_4ed7_c88f @ 0x4bd_83b0;
    SetPedDesiredHeading = 0xd557_018f_55a5_8131 @ 0x4bd_89b0;
    SetPedDesiredMoveBlendRatio = 0x8e96_ed3a_e167_d537 @ 0x44c_3900;
    ClearPedTasks = 0xe950_0d32_1e10_c3ed @ 0x44b_d630;
    ClearPedTasksImmediately = 0x834c_df67_555c_b075 @ 0x44b_d5c0;
    TaskGoStraightToCoord = 0xb0e1_9074_2894_a84b @ 0x44c_5be0;
    TaskStandStill = 0x126c_e6a6_6e64_1ec1 @ 0x44c_84e0;
    TaskJump = 0xfb1f_984e_f51b_f79e @ 0x44c_6ef0;
    SetPedIntoVehicle = 0x61e3_f9c2_08a4_f29d @ 0x4bf_8ea0;
    GetPedInVehicleSeat = 0x8f49_ac99_44bf_22dd @ 0x4a8_5110;
    IsPedInAnyVehicle = 0xe2da_35f4_6685_4298 @ 0x4bf_5e90;
    // (ped: Entity, veh: Entity, flags: i32, target_or_none: Entity, p4: u64, p5: i32): nine cells.
    TaskLeaveVehicle = 0x5b6f_41fd_2c24_319e @ 0x44c_74a0;
    SetVehicleEngineOn = 0x3465_d187_49b3_05eb @ 0x4a9_3160;
    SetVehicleForwardSpeed = 0x60ed_0918_0606_d50b @ 0x4a9_33c0;
    RequestModel = 0x9db9_03cf_05d7_01c5 @ 0x446_1060;
    HasModelLoaded = 0x622a_2e49_ed7c_4747 @ 0x446_95e0;
    SetModelAsNoLongerNeeded = 0xd742_b065_b526_9106 @ 0x446_0770;
    IsModelValid = 0xf848_f103_c6d3_7271 @ 0x445_f9b0;
    GetClockHours = 0x3d4e_6e66_37d3_0df7 @ 0x3cd_0e10;
    GetClockMinutes = 0x47dc_2440_b1e9_ddce @ 0x3cd_0e60;
    SetClockTime = 0x04d2_1127_c5ad_3a60 @ 0x3cd_69a0;
    SetPedDensityMultiplierThisFrame = 0x20e1_0293_d13a_dd21 @ 0x4bd_8960;
    SetScenarioPedDensityMultiplierThisFrame = 0x5e3f_c767_85aa_9ebc @ 0x4bd_b5e0;
    SetAmbientPedDensityMultiplierThisFrame = 0x1df5_91da_54f2_aac0 @ 0x4bd_bd40;
    SetVehicleDensityMultiplierThisFrame = 0x03d8_4ecc_9f9c_8b14 @ 0x4a9_2990;
    SetRandomVehicleDensityMultiplierThisFrame = 0x6f1e_15f3_e06e_2bbb @ 0x4a9_0fd0;
    SetParkedVehicleDensityMultiplierThisFrame = 0xc729_e2b5_0120_5689 @ 0x4a9_08c0;
    BlipAddForCoords = 0x0969_2ffd_aab2_62ac @ 0x44b_bfe0;
    SetBlipCoords = 0x1dc2_b631_b009_8b0a @ 0x44c_28c0;
    RemoveBlip = 0xb855_5ab5_0d3c_3625 @ 0x44c_2080;
    DoesBlipExist = 0xbf7f_4c4e_327d_05e8 @ 0x44b_db20;
    // (blip: i32) -> Vector3: one cell; null-checks blip handle via `FUN_1415446d0` and reads coords via vtable `+0x28`.
    GetBlipCoords = 0x6842_59fc_dfe3_ce68 @ 0x44b_e560;
    SetEntityHealth = 0x7420_54ea_53d8_9812 @ 0x3c1_3be0;
    HasEntityBeenDamagedByEntity = 0xeebc_5379_8491_8413 @ 0x3c0_d1a0;
    ClearEntityLastDamageEntity = 0xb231_02f0_44e6_5382 @ 0x3c0_63a0;
    HasCollisionLoadedAroundEntity = 0xad46_30a3_414e_9ff6 @ 0x3c0_ce60;
    // (entity, bool): three cells; keeps static world collision streamed around an entity.
    SetEntityLoadCollisionFlag = 0x12b7_f8d1_6461_1ce5 @ 0x3c1_4600;
    GetGroundZAndNormalFor3dCoord = 0x9ce6_1954_d5d6_3565 @ 0x3e8_5910;
    GetClockSeconds = 0x9d4a_0f7f_49ef_e541 @ 0x3cd_0f00;
    GetCurrWeatherState = 0xcbd0_eb0d_f539_864d @ 0x3e8_89d0;
    SetCurrWeatherState = 0x5e21_92a2_05c1_c357 @ 0x3e9_2010;
    GetScreenCoordFromWorldCoord = 0x3374_f139_34af_2850 @ 0x3c0_c570;
    IsVehicleSeatFree = 0x355b_131b_1fad_3e4e @ 0x4a8_a720;
    // Weapons, aiming and gunfire (build 1.0.2.1; cells as the handlers read them).
    // (ped) -> weapon hash.
    GetPedCurrentHeldWeapon = 0xa8fe_d254_7bda_3a0f @ 0x4a8_5c40;
    // (ped, *mut u32, attach point, bool) -> bool.
    GetCurrentPedWeapon = 0x465f_e2ab_c578_1bb4 @ 0x4a8_2950;
    // (ped, weapon, force in hand, attach point, bool, bool, int).
    SetCurrentPedWeapon = 0xab68_83f3_5209_6d4d @ 0x4a8_eca0;
    // (ped, weapon, int, bool) -> bool.
    HasPedGotWeapon = 0x770b_d743_7213_4fd0 @ 0x4a8_81d0;
    // (weapon) -> bool.
    IsWeaponValid = 0xa30c_cb4c_6c83_8ee9 @ 0x4a8_ba90;
    // (weapon) -> bool.
    IsWeaponAGun = 0x1142_46a2_8fa4_1d68 @ 0x4a8_ae30;
    // (ped, bool): sets infinite reserve ammo across all weapons (`FUN_141db4130`).
    SetPedInfiniteAmmoAll = 0xb974_9640_0434_a90c @ 0x4a9_0bd0;
    // (ped, bool).
    SetPedInfiniteAmmoClip = 0x4943_58be_0455_e1f9 @ 0x4a9_0c30;
    // (ped, collection, loadout).
    GiveWeaponCollectionToPed = 0x338d_a2fb_7665_fb50 @ 0x4a8_7ea0;
    // (ped, attach point) -> entity.
    GetCurrentPedWeaponEntityIndex = 0x650f_4a03_c4c6_f56c @ 0x4a8_2850;
    // (ped) -> bool.
    IsPedShooting = 0x32f8_0e5e_cb9e_97d7 @ 0x4bd_1930;
    // () -> player index.
    GetPlayerIndex = 0x26a8_372b_b81c_7a4f @ 0x450_1320;
    // (player) -> bool.
    IsPlayerFreeAiming = 0xb41e_3162_6c90_6982 @ 0x450_3140;
    // (player) -> bool.
    IsPlayerTargettingAnything = 0xf06c_a07c_b9fa_3991 @ 0x450_3370;
    // (player, *mut entity) -> bool.
    GetEntityPlayerIsFreeAimingAt = 0xf47c_f152_597e_83ee @ 0x44f_f1e0;
    // (player, *mut entity) -> bool.
    GetPlayerTargetEntity = 0x6637_598f_5199_c222 @ 0x450_14d0;
    // () -> vector.
    GetGameplayCamCoord = 0xf467_a691_a6ac_dfdf @ 0x3cd_1e40;
    // (rotation order) -> vector, radians in this build.
    GetGameplayCamRot = 0xa7d6_a859_fdad_2d4a @ 0x3cd_1fc0;
    // (ped, go to, aim at, move blend, float, int, int, firing pattern, target entity): 13 cells.
    TaskGoToCoordWhileAimingAtCoord = 0xc7a4_753f_eece_a54c @ 0x44c_5f80;
    // (from, to, damage, bool, weapon, owner, audible, speed, invisible): 12 cells.
    ShootSingleBulletBetweenCoords = 0x389f_90d3_7989_ab34 @ 0x3e8_44a0;
    // Health, going down and getting up, the screen.
    // (ped) -> int.
    GetPedMaxHealth = 0x17cd_b10c_b8ff_5be9 @ 0x4bc_d2c0;
    // (entity) -> int: two cells, as the handler reads them.
    GetEntityMaxHealth = 0x92e8_f3c3_ea28_a89f @ 0x3c0_a3e0;
    // (ped) -> bool: two cells, as the handler reads them.
    IsPedDeadOrDying = 0x7736_afc7_cce8_2124 @ 0x4bd_0030;
    // (ped) -> bool.
    IsPedFatallyInjured = 0xa912_a57f_27c6_baf8 @ 0x4bd_0580;
    // (ped).
    ResurrectPed = 0x7463_9fca_8e43_717c @ 0x4bd_5550;
    // (ped).
    ReviveInjuredPed = 0x7732_6631_7275_327c @ 0x4bd_5680;
    // (pad group, action hash, bool).
    DisableControlAction = 0xf863_0943_0166_4992 @ 0x4bc_94f0;
    // (pad group): one cell (`0` = gameplay controls; per-frame, auto-restores when not called).
    DisableAllControlActions = 0xef83_5089_d654_67a5 @ 0x4bc_9550;
    // (entity) -> bool.
    IsEntityOnScreen = 0x2724_87e0_9ec3_ea2a @ 0x3c0_e320;
    // ().
    AnimpostfxStopAll = 0xb39b_02de_99a9_f5f2 @ 0x3c1_7330;
    // Stance (the two tasks first: the names follow each other in the binary's text).
    // (ped, duration ms).
    TaskDuck = 0x6794_53dc_5eb4_a040 @ 0x44c_4c30;
    // (ped, speed, instant, p3, p4, p5, ladder): nine cells (`0x1444c4690`, verified via disassembly).
    TaskClimbLadder = 0xd7a5_c7eb_4936_7806 @ 0x44c_4690;
    // (ped): two cells, as the handler reads them.
    TaskClimb = 0xbcae_ed0e_7626_033d @ 0x44c_4720;
    // (ped) -> bool.
    IsPedDucking = 0x4a3a_1814_99f7_9ef6 @ 0x4bd_0260;
    // (ped) -> bool.
    IsPedClimbing = 0xb740_19dc_ac17_34b0 @ 0x4bc_ff40;
    // (ped) -> bool.
    IsPedVaulting = 0x0a8c_f4a1_ee83_8f2e @ 0x4bd_1cd0;
    // (ped) -> bool.
    IsPedDiving = 0x9010_64ee_aad8_47db @ 0x4bd_0090;
    // Missions, cutscenes and the people around (build 1.0.2.1; every one
    // checked against its handler's bytes, cells as the handlers read them).
    // () -> bool: the byte SET_MISSION_FLAG writes.
    GetMissionFlag = 0xdddb_538e_4c47_4272 @ 0x3e8_6cf0;
    // () -> bool.
    IsScreenFadedOut = 0x20d0_07b8_0ab8_d37f @ 0x3cd_4910;
    // () -> bool.
    IsScreenFadingOut = 0x1847_72ff_fd0c_6410 @ 0x3cd_49b0;
    // () -> bool.
    IsGameplayCamRendering = 0xb7cb_1bed_799f_158e @ 0x3cd_4260;
    // () -> bool.
    IsCinematicCamRendering = 0xce55_2407_4083_87f8 @ 0x3cd_3d20;
    // () -> bool.
    GetIsLoadingScreenActive = 0x6f9a_64f3_8e2b_40a7 @ 0x3cc_e040;
    // (entity) -> bool.
    IsEntityAMissionEntity = 0xb24b_442e_ec7e_6f09 @ 0x3c0_d820;
    // (entity) -> bool.
    IsEntityAPed = 0xd225_b15a_307e_896e @ 0x3c0_d880;
    // (ped) -> bool.
    IsPedHuman = 0x566d_8862_467f_f9e2 @ 0x4bd_0a10;
    // (ped) -> bool.
    IsPedAPlayer = 0x7393_4974_edac_b3cb @ 0x4bc_fb50;
    // (ped, target or none) -> bool: four cells.
    IsPedInCombat = 0x9959_d871_b7a6_0e03 @ 0x3cd_46a0;
    // (ped) -> bool.
    IsPedFleeing = 0xc7e0_7b7d_4433_1ff4 @ 0x4bd_05e0;
    // (ped, ped) -> relationship (4 dislike, 5 hate): four cells.
    GetRelationshipBetweenPeds = 0xf150_8ede_145a_52c5 @ 0x4bc_e450;
    // (ped, group hash).
    SetPedRelationshipGroupHash = 0x7d62_226d_37f5_8b53 @ 0x4bd_a5d0;
    // (relationship, group, group).
    SetRelationshipBetweenGroups = 0xc8a5_c852_40da_1476 @ 0x4bd_b410;
    // (vector).
    RequestCollisionAtCoord = 0x9d5f_cc36_f5c8_df0e @ 0x446_9e80;
    // Vehicles of every kind and the start-up camera (build 1.0.2.1; every
    // id checked against its handler's bytes, cells as the handlers read them).
    // (vehicle, false, 0, false) -> bool: five cells.
    SetVehicleOnGroundProperly = 0xfe1f_80ad_8d9c_ccda @ 0x4a9_4020;
    // (vehicle) -> bool.
    IsVehicleOnAllWheels = 0xd69a_b11f_f2a2_ee6a @ 0x4a8_a420;
    // (vehicle, bool).
    SetVehicleGravity = 0x588a_dbcc_60b3_3179 @ 0x4a9_34e0;
    // (vehicle, bool).
    SetVehicleHandbrake = 0x3b16_68ef_6e41_ae51 @ 0x4a9_3540;
    // (ped) -> bool.
    IsPedGettingIntoAVehicle = 0xa8dd_b871_44f9_d4d4 @ 0x4bf_5b70;
    // (ped, false) -> vehicle: three cells.
    GetVehiclePedIsEntering = 0x27c8_5a03_06d9_6e51 @ 0x4bf_4fc0;
    // (ped, int: 1 never knocked off, 0 the default).
    SetPedCanBeKnockedOffVehicle = 0xe4b8_83b7_859a_ca96 @ 0x4bf_8da0;
    // (entity, proof mask, bool): a mask in this build, not one flag per proof.
    SetEntityProofs = 0x9076_f447_0511_f663 @ 0x3c1_4ac0;
    // () -> bool: a character switch (and its camera) is under way.
    IsPlayerSwitchInProgress = 0xad68_86e2_12df_34e0 @ 0x445_fe00;
    // (model key, one 64-bit cell) -> bool, each.
    IsThisModelACar = 0x5385_2e42_645e_00e9 @ 0x4a8_9840;
    IsThisModelAPlane = 0x5350_7852_9427_c5e3 @ 0x4a8_9960;
    IsThisModelAQuadbike = 0xeafc_eb0e_8164_eabf @ 0x4a8_99c0;
    IsThisModelAHeli = 0x6241_eb3f_464a_92e9 @ 0x4a8_98a0;
    IsThisModelABike = 0xdeda_3388_8cce_42e0 @ 0x4a8_9780;
    IsThisModelABicycle = 0xd7ca_5ae9_d45f_5198 @ 0x4a8_9720;
    IsThisModelABoat = 0xa48b_c4ea_8663_0383 @ 0x4a8_97e0;
    // Weapons of every kind, hand to hand, and explosions shown with zero
    // damage (build 1.0.2.1; every id checked against its handler's bytes).
    // The two melee tasks of this build take one cell (a pointer to a
    // parameter block), not a ped and a target: neither is used here.
    // (weapon hash) -> group hash: one cell.
    GetWeaponTypeGroup = 0xae66_00da_1235_eb35 @ 0x4a8_7c60;
    // (weapon hash) -> bool: one cell.
    IsWeaponMeleeWeapon = 0x2bdf_bf25_6a6c_7c23 @ 0x4a8_b250;
    // (weapon hash) -> bool: one cell.
    IsWeaponThrowable = 0xed25_7dee_cf18_3e94 @ 0x4a8_b9d0;
    // (ped) -> bool.
    IsPedInMeleeCombat = 0xe152_aea6_b1df_64d3 @ 0x4bd_0af0;
    // (ped, action type, flags) -> bool: four cells.
    IsPedPerformingMeleeAction = 0x0667_f028_2335_e6e2 @ 0x4bd_1300;
    // (ped) -> bool: two cells (combat action stance active).
    IsPedUsingActionMode = 0x2f7a_08ba_ff18_cb97 @ 0x4bd_1c70;
    // (ped, enable, duration_ms): four cells (`-1` holds combat action stance until cleared).
    SetPedUsingActionMode = 0x1f04_ac98_28a5_330a @ 0x4bd_a960;
    // (ped) -> entity.
    GetMeleeTargetForPed = 0xed68_02c6_e75c_1611 @ 0x4bc_b5b0;
    // (vector, type, damage scale, audible, invisible, camera shake): seven cells.
    AddExplosion = 0x6256_dacf_8290_a709 @ 0x3c0_4930;
    // (type or -1, vector, radius) -> bool: four cells.
    IsExplosionInSphere = 0x27d3_446f_29d2_27b9 @ 0x3c0_e9d0;
    // The police and the sky (build 1.0.2.1; every id checked against its
    // handler's bytes). The wanted commands take the player's person (an
    // entity, two cells), not a player number.
    // (ped) -> level 0..=6.
    GetPlayerWantedLevel = 0xf674_0262_543a_cd06 @ 0x3e8_85a0;
    // (ped, level): 0 clears, 1..=5 raises at once; three cells.
    RaisePlayerWantedLevel = 0x88c9_7e5e_37d8_2c5f @ 0x3e9_1db0;
    // (ped).
    ClearPlayerWantedLevel = 0x6d73_8559_b1b4_6693 @ 0x3e8_3400;
    // (bool): one cell.
    SetCreateRandomCops = 0xfdb2_ac92_efd1_974d @ 0x4bd_5f60;
    // () -> m/s.
    GetWindSpeed = 0xfbee_af5b_0048_18b1 @ 0x3e8_8b10;
    // (m/s): one cell.
    SetWindSpeed = 0x23fb_5660_2ff3_d27d @ 0x3e9_21a0;
    // (radians): one cell.
    SetWindDirection = 0xa0a8_2dd5_d52b_bf6e @ 0x3e9_2150;
    // () -> level.
    GetRainLevel = 0x3ecf_ddb4_6ce4_a0b3 @ 0x3e8_7050;
    // (level; -1 gives it back to the weather): one cell.
    SetRain = 0xd97c_f029_e6c2_03fa @ 0x3e9_13f0;
    // Phase 2/3 (build 1.0.2.1; each id found once in the image as its
    // handler's own id write, cells as the handlers read them).
    // (ped, amount, bone, source entity, bool, weapon): eight cells; takes the
    // health off and queues the title's damage event (hit reaction).
    ApplyDamageToPed = 0x29c0_e72b_968e_a831 @ 0x4bd_88b0;
    // (ped, *mut i64) -> bool: three cells.
    GetPedLastDamageBone = 0x4261_5b63_28a6_9f09 @ 0x4bd_cfe0;
    // (paused, int): two cells; holds in free roam.
    PauseClock = 0x6d40_c881_b2e5_a6f3 @ 0x3cd_53c0;
    // (vector, heading radians, int, int, vector, bool): eight cells.
    NetworkResurrectLocalPlayer = 0x557c_5304_15dc_3b61 @ 0x4c1_5360;
    // (ped) -> bool.
    IsPedGettingUp = 0x0d0f_f113_d58b_1e2a @ 0x44c_0660;
    // (vehicle) -> int.
    GetVehicleMaxNumberOfPassengers = 0xea19_d1f9_563a_a0e3 @ 0x4a8_4370;
    // (entity, int): three cells.
    SetEntityMaxHealth = 0x7a68_274a_e991_8309 @ 0x3c1_4790;
    // Vehicle fidelity & melee playback (build 1.0.2.1; byte-verified via disassembly).
    // (vehicle, steer: f32 [-1.0..=1.0]): three cells; visibly turns front wheels.
    SetVehicleSteerBias = 0x1611_b03c_7b25_51ee @ 0x4a9_4900;
    // (vehicle, bool): three cells; toggles rear brake lights.
    SetVehicleBrakeLights = 0x50da_6ad7_e069_1af6 @ 0x4a9_2030;
    // (vehicle, bool): three cells; toggles emergency siren lights/audio.
    SetVehicleSiren = 0x1b91_07b9_a2dd_ff65 @ 0x4a9_4780;
    // (vehicle) -> bool: two cells; whether emergency siren is active.
    IsVehicleSirenOn = 0x2bd8_340a_7e06_12f6 @ 0x4a8_a7e0;
    // (*mut MeleeSettings): one cell; plays a real melee attack against target entity.
    TaskMelee = 0x4c72_e4f5_b7d3_662f @ 0x44c_7610;
    // (float): one cell; scales AI melee damage (0.0 while connected so relayed impacts own damage).
    SetAiMeleeWeaponDamageModifier = 0x22be_8dab_99b9_f212 @ 0x4bd_d200;
    // (): zero cells; restores default AI melee damage modifier.
    ResetAiMeleeWeaponDamageModifier = 0x2e29_c3c0_b91a_9583 @ 0x4bd_d150;
    // Phase 4 open-world population, police AI & mission wingman (build 1.0.2.1; byte-verified via disassembly).
    // (ped) -> u32: two cells; ped's current relationship group hash.
    GetPedRelationshipGroupHash = 0x9d26_a0fb_8242_2fb7 @ 0x4bc_d6a0;
    // (ped, bool): three cells; toggles law dispatch for player ped.
    EnableDispatchLaw2 = 0xb59b_3dec_8efb_b72b @ 0x3e9_2890;
    // (ped, bool): three cells; toggles police ignore flag on player ped.
    SetPoliceIgnorePlayer = 0x3cdc_5451_252f_7504 @ 0x3e9_0ff0;
    // (ped, i32): three cells; configures ped law AI behaviour flags.
    SetPedLawBehaviour = 0x0e8b_d0b8_7e65_22a1 @ 0x3e9_0cc0;
    // (driver, target, flags): FIVE cells (not four!).
    TaskVehicleChase = 0xfc9c_4cac_c3f7_571c @ 0x44c_8f40;
    // (ped, target, p2, p3, p4, p5): eight cells; pass (ped, target, 0, 16, 0, 0).
    TaskCombatPed = 0xf845_3b7b_0e99_1b7b @ 0x44c_4990;
    // (ped, aggressiveness: f32 [0.0..=1.0]): three cells.
    SetDriverAggressiveness = 0x35ef_b1c3_58ce_09f7 @ 0x4bd_6800;
    // (entity, idx: i32): THREE cells (not two!); non-zero if entity has a blip.
    GetBlipFromEntity = 0x4292_902f_92d3_be57 @ 0x44c_c350;
    // (veh, bool): three cells; keeps siren lights/audio active without driver.
    SetSirenWithNoDriver = 0x4691_430d_e010_f97c @ 0x4bf_9430;
    // (veh): two cells; repairs vehicle cleanly before pool reuse.
    SetVehicleFixed = 0x562e_51a9_867e_ed7d @ 0x4a9_3300;
    // (veh) -> f32: two cells; reads engine health (0..=1000).
    GetVehicleEngineHealth = 0xbc4d_df7e_6f24_0053 @ 0x4a8_65d0;
    // (veh, health: f32): three cells; writes engine health.
    SetVehicleEngineHealth = 0x74b9_ab10_7423_a466 @ 0x4a9_3100;
    // 3rd-person Bot spectate/control camera & streaming focus (build 1.0.2.1; byte-verified via disassembly).
    // (cam_hash: u32 [0x0192_86a9], active: bool) -> Cam (i32, -1 on failure): two cells.
    CreateCamera = 0x15b9_93b9_a832_0786 @ 0x3cc_fe80;
    // (cam: i32, active: bool): two cells.
    SetCamActive = 0x9ec7_ff37_78d6_a435 @ 0x3cd_64a0;
    // (cam: i32, pos: Vector3, cut_pos: bool): four cells.
    SetCamCoord = 0x611b_6219_0611_82be @ 0x3cd_6540;
    // (cam: i32, fov_deg: f32 [clamped 1..130]): two cells.
    SetCamFov = 0x7726_2bd6_d899_91a6 @ 0x3cd_6640;
    // (cam: i32, target: Vector3): three cells.
    PointCamAtCoord = 0xe3c5_bf3d_6b74_c6cb @ 0x3cd_5500;
    // (render: bool, ease: bool, ease_ms: i32, lock_interp_src: bool, stop_params_mode: bool, options: i32): six cells.
    RenderScriptCams = 0x1b6b_d1b0_ccd7_ee98 @ 0x3cd_5ee0;
    // (cam: i32, destroy_globally: bool [ALWAYS true from ridden hooks]): two cells.
    DestroyCam = 0x2802_aeba_b198_1f49 @ 0x3cd_00e0;
    // (cam: i32) -> bool: one cell.
    DoesCamExist = 0x89b0_28fb_eac5_2ba8 @ 0x3cd_0250;
    // () -> f32 (degrees): zero cells.
    GetGameplayCamFov = 0x3113_91af_0956_91a5 @ 0x3cd_1ea0;
    // (entity: Entity): two cells; shifts streaming focus to entity.
    SetFocusEntity = 0x70b4_2cf6_6aa5_122a @ 0x446_a1c0;
    // (): zero cells; restores streaming focus to local player ped.
    ClearFocus = 0x1b6c_1041_7933_5083 @ 0x445_c750;
    // Boarding, full combat playback, physics velocity & in-game HUD/radar (build 1.0.2.1; byte-verified via disassembly).
    // (rt_slot: i32 [-1 = main screen], x: f32, y: f32, w: f32, h: f32, heading: f32, r: i32, g: i32, b: i32, a: i32): ten cells.
    DrawRectRt = 0xc55c_0c33_d58c_ec75 @ 0x3c0_7a00;
    // (order: i32): one cell.
    SetScriptGfxDrawOrder = 0xe374_c7eb_3033_87c6 @ 0x3c1_5f20;
    // (pos: Vector3, r: i32, g: i32, b: i32, range: f32, intensity: f32): seven cells.
    DrawLightWithRange = 0xf206_d80b_2d26_1fb3 @ 0x3c0_7a90;
    // (blip: i32, scale: f32) -> bool: two cells.
    SetBlipScale = 0x84d0_5da8_2c78_bbe9 @ 0x44b_ce30;
    // (blip: i32, sprite: i32, instant: bool): three cells.
    SetBlipSprite = 0xf812_ada3_8b08_b2cd @ 0x44c_29c0;
    // (blip: i32, modifier_hash: u32) -> bool: two cells.
    BlipAddModifier = 0x40e9_21d0_99d2_c9b5 @ 0x44b_c2f0;
    // (blip: i32, modifier_hash: u32) -> bool: two cells.
    BlipRemoveModifier = 0xc287_3e90_4fa6_2842 @ 0x44b_c550;
    // (pos: Vector3, radius: f32, p2: bool): four cells.
    SetPausemapCoordsWithRadius = 0xb8d7_38a4_1f77_b3e7 @ 0x44c_3850;
    // (): zero cells.
    ClearPausemapCoords = 0xbfd3_57d5_8360_b320 @ 0x44b_d350;
    // (ped: Entity, veh: Entity, timeout_ms: i32, seat: i32, speed: f32, flags: i32): eight cells.
    TaskEnterVehicle = 0xb92f_6357_3df1_af55 @ 0x4bf_a020;
    // (ped: Entity) -> i32: two cells.
    GetSeatPedIsTryingToEnter = 0x29be_432d_90b3_7a53 @ 0x4bc_e880;
    // (ped: Entity, target: Entity, firing_pattern: i32, p3: i32, p4: bool): seven cells.
    TaskForceFireAtEntityWhileAiming = 0xce08_ad99_dbe9_13d0 @ 0x44c_5a50;
    // (ped: Entity, shoot_rate: i32 [0..=1000]): three cells.
    SetPedShootRate = 0x66f8_ad23_9eb2_5fdd @ 0x3cd_84d0;
    // (entity: Entity, p1: i32 [0 = world space]) -> Vector3: three cells.
    GetEntityVelocity = 0x2730_6b56_b7fa_2d4e @ 0x3c0_aab0;
    // (entity: Entity, can_be_damaged: bool, rel_group_hash: u32): four cells.
    SetEntityCanBeDamagedByRelationshipGroup = 0x79b6_1fea_f10e_504e @ 0x3c1_32b0;
    // (veh: Entity) -> bool: two cells.
    IsVehicleInBurnout = 0x03f9_f3b7_c0af_d657 @ 0x4a8_a220;
    // Ped max-health & anti-carjacking door/jack commands (build 1.0.2.1; byte-verified via disassembly).
    // (ped: Entity, max_health: i32): three cells; unlike SetEntityMaxHealth (no-op on peds), sets ped max health.
    SetPedMaxHealth = 0xb0cb_e62c_0a09_c873 @ 0x4bd_9830;
    // (veh: Entity, door_id: i32, lock_status: i32): four cells (`0` = front-left driver door; `2` = locked, `1` = unlocked).
    SetVehicleIndividualDoorsLocked = 0x6a33_bf09_560e_28ae @ 0x4a9_3910;
    // (ped: Entity) -> bool: two cells.
    IsPedJacking = 0xe204_9e25_b51b_006e @ 0x4bd_0e20;
    // (ped: Entity) -> bool: two cells.
    IsPedBeingJacked = 0x20e6_76ec_65b6_801d @ 0x4bc_fcc0;
    // Multiplayer pause control, ambient population suppression & sweeper, boat anchors, and ped AI obedience
    // (build 1.0.2.1; every id checked against its handler's bytes).
    // (paused: bool): one cell.
    SetGamePaused = 0xd74e_21b5_0513_f772 @ 0x3e9_06e0;
    // (can_pause: bool): one cell.
    SetThisScriptCanBePaused = 0x8609_15e7_cdea_c891 @ 0x3e8_2970;
    // (p0: bool, p1: bool): two cells.
    DisableAmbientRoadPopulation = 0x577d_a37a_3923_3d5c @ 0x44f_e260;
    // (): zero cells.
    EnableAmbientRoadPopulation = 0x1add_715e_436f_420b @ 0x44f_e670;
    // (enabled: bool): one cell.
    SetRandomBoats = 0xb1c9_2478_0bb2_bb92 @ 0x4a9_0f30;
    // (vehicle: Entity, anchored: bool): three cells.
    SetBoatAnchor = 0xfa46_d9a6_5154_fbb0 @ 0x4a8_e620;
    // (vehicle: Entity, distance: f32): three cells.
    SetBoatLowLodAnchorDistance = 0xaaf2_9560_1cd9_eacd @ 0x4a8_e740;
    // (vehicle: Entity, p1: bool, p2: bool): four cells.
    SetBoatRemainsAnchoredWhilePlayerIsDriver = 0xfa65_c858_d798_8e0c @ 0x4a8_e7a0;
    // (ped: Entity, attribute_flags: i32, enable: bool): four cells.
    SetPedFleeAttributes = 0x8371_2836_8f5d_2eec @ 0x4bd_8d60;
    // (ped: Entity, attribute_index: i32, enable: bool): four cells.
    SetPedCombatAttributes = 0xf86a_1fe6_6088_6b8c @ 0x3cd_7a40;
    // (ped: Entity, flag_id: i32, value: bool): four cells.
    SetPedConfigFlag = 0x40be_3b9c_e6ec_01b3 @ 0x4bd_8670;
    // (entity: Entity) -> population type (1..=6 random/ambient, 7 permanent, 8 mission/script, 9 replay): two cells.
    GetEntityPopulationType = 0x4928_47a4_521d_779d @ 0x3c0_a5a0;
    // Direct weapon granting & visibility, muzzle-flash / ignore-entity gunfire, ladder climbing,
    // scenarios and prop melee (build 1.0.2.1; every id checked against its handler's bytes).
    // Ten cells, an async promise-box command like the title's own ped/vehicle creation: only
    // called while the current script thread may own entities (see `combat::give_weapon_args`).
    // (ped [2], item guid 0 [2], weapon_hash [1], (ammo << 32) | 1 [1], 0 [1], equip_now [1], promise tag 0 [1], promise type 0 [1]).
    GiveWeaponToPed = 0xf6b9_0b9a_3b4f_8493 @ 0x4a8_7f20;
    // (ped: Entity, visible: bool, deselect: bool, p3: bool): five cells.
    SetPedCurrentWeaponVisible = 0x0212_658f_f8da_5b33 @ 0x4a9_0a10;
    // (ped: Entity) -> bool: two cells.
    IsPedCurrentWeaponHolstered = 0x272e_fad1_4226_3dca @ 0x4a8_9310;
    // (ped: Entity, target: Vector3): four cells; fires the ped's own held weapon.
    SetPedShootsAtCoord = 0x28f4_8961_60de_2579 @ 0x4bd_ad20;
    // (from, to, damage, bool, weapon, owner, audible, speed, invisible, ignore: Entity, target: Entity): 16 cells.
    ShootSingleBulletBetweenCoordsIgnoreEntity = 0xf485_d074_1c58_8bd1 @ 0x3e8_43b0;
    // (ped: Entity) -> bool: two cells.
    IsPedClimbingLadder = 0x4972_ad4a_a69b_cbdb @ 0x4bc_fec0;
    // (ped: Entity, p1: i32) -> bool: three cells.
    IsPedUsingAnyScenario = 0x7f07_aebc_a854_b5cf @ 0x445_fc30;
    // (ped: Entity) -> bool: two cells.
    PedHasUseScenarioTask = 0x3786_3328_d6a1_c331 @ 0x446_0af0;
    // (ped: Entity) -> u32 scenario type hash (0 if none): two cells.
    GetScenarioPointTypePedIsUsing = 0xaa78_625d_d2fa_8e44 @ 0x445_f1e0;
    // (ped: Entity, scenario_hash: u32) -> bool: three cells.
    IsPedUsingScenarioHash = 0xa837_dd93_cb29_53ee @ 0x445_fcb0;
    // (ped: Entity, scenario_hash: u32, duration_ms: i32, play_enter_anim: bool, p4: i32, heading_rad: f32, p6: bool): eight cells.
    TaskStartScenarioInPlaceHash = 0xedd6_eab0_adb4_abc9 @ 0x44c_85f0;
    // (ped: Entity, pos: Vector3, radius: f32, duration_ms: i32, warp: bool, p5: bool, p6: bool, p7: bool): ten cells.
    TaskUseNearestScenarioToCoord = 0x9991_d4f1_cdd4_0215 @ 0x44c_8ad0;
    // (ped: Entity): two cells.
    SetPedShouldPlayNormalScenarioExit = 0xb0d5_2467_5c56_d663 @ 0x446_24f0;
    // (pos: Vector3, radius: f32, model: u64 [0 = any object], p3: u64, p4: bool) -> Entity: six cells.
    GetClosestObjectOfType = 0xb6c9_bc96_1ebc_05dd @ 0x4c1_32f0;
    // (entity: Entity, pos: Vector3, x_axis: bool, y_axis: bool, z_axis: i32, clear_area: i32, p6: f32): nine cells.
    SetEntityCoords = 0xf9f5_fd94_f97b_c258 @ 0x3c1_3760;
    // (entity: Entity): two cells; refreshes MLO interior / portal room visibility after a warp.
    ClearRoomForEntity = 0x4035_ec57_5e89_d2a4 @ 0x3e8_3270;
    // Underwater swimming & cover task (build 1.0.2.1; byte-verified via disassembly).
    // (entity: Entity) -> f32 [0.0..=1.0]: two cells; reads buoyancy submergence ratio `[buoyancy + 0x44]`.
    GetEntitySubmergedLevel = 0xc026_17ce_b588_3c08 @ 0x3c0_a970;
    // (ped: Entity) -> bool: two cells; true when buoyancy submergence ratio equals 1.0f.
    IsPedSwimmingUnderWater = 0xac66_d0cb_3fdb_7965 @ 0x4bd_1a30;
    // Non-warp rigid-body physics impulse / angular-impulse at center of mass (build 1.0.2.1; byte-verified at 0x3c0_57c0 -> 0x3c2_b200).
    // (entity: Entity [2], force_type: i32 [1], vec: Vector3 [2], unused: i32 [1], is_dir_rel: bool [1], scale_by_mass_or_inertia: bool [1], apply_to_attachments: bool [1]): nine cells.
    // force_type 1 = linear impulse (vtable +0xf8), 5 = angular impulse (vtable +0x100); never calls SetMatrix(bWarp=1) or resets vehicle contact state.
    ApplyForceToEntityCenterOfMass = 0xaccb_24c8_ce25_8313 @ 0x3c0_57c0;
    // Unified Layer-1 on-foot animation natives (build 1.0.2.1; byte-verified via disassembly).
    // (ped: Entity [2], clipset_hash: u32 [1]): three cells; applies a movement clipset override on CPedMotionData (+0x218).
    SetPedMovementClipset = 0xee6a_12b8_ebb9_4842 @ 0x4bd_a2a0;
    // (ped: Entity [2]): two cells; clears the active movement clipset override on CPedMotionData (+0x218 -> 0).
    ResetPedMovementClipset = 0x67ce_305f_ca5a_9dd2 @ 0x4bc_8360;
    // Reload mirror (build 1.0.2.1; verified against decompiled handlers).
    // (ped: Entity [2], out_guid_ptr: *mut [u32; 4] [1]): three cells; packs primary-hand weapon inventory GUID (`FUN_14213c840`).
    GetCurrentPedWeaponGuid = 0x4507_ab24_f1a1_bd0e @ 0x4a8_5010;
    // (weapon_obj: Entity [2], out_guid_ptr: *mut [u32; 4] [1]) -> bool: three cells; packs held weapon object GUID (`FUN_144a99350`).
    GetWeaponObjectGuid = 0xead9_3914_f4f2_ae6f @ 0x4a9_6890;
    // (ped: Entity [2], out_guid_ptr: *mut [u32; 4] [1], weapon_hash_or_0: u32 [1], include_holstered: bool [1]): five cells; packs inventory GUID (`FUN_144aade80`).
    GetPedInventoryWeaponGuid = 0x9baa_b367_846c_7be1 @ 0x4a8_5740;
    // (ped: Entity [2], guid_ptr: *const [u32; 4] [1], ammo: i32 [1]) -> bool: four cells; empties/sets clip by inventory GUID (`FUN_144aa3f60`).
    SetAmmoInClip = 0x29a3_4b68_232d_56cb @ 0x4a8_e1c0;
    // (ped: Entity [2]) -> bool: two cells; resolves the ped and asks its weapon to reload (`0x144aa6150`),
    // which succeeds when clip < max AND (reserve_ammo > 0 || infinite_ammo) (`0x1450aa8f0`).
    MakePedReload = 0x0081_04ec_861e_1aee @ 0x4a8_bda0;
    // (ped: Entity [2]): two cells (the documented bool is never read); gives the reload task (`0x1444df610`).
    TaskReloadWeapon = 0xa946_32d2_9d2d_6e90 @ 0x44c_7f90;
    // (ped: Entity [2]) -> bool: two cells.
    IsPedReloading = 0x739b_a6ae_db4e_ff39 @ 0x4bd_1550;
    // Stage 1 native animation & weapon overhaul (build 1.0.2.1; handler-verified via decompilation).
    // (ped: Entity [2], params_ptr: u64 [1]): three cells; 0x68-byte CTaskGun param block (mode 0=aim, 1=fire).
    TaskShootWithWeapon = 0xd675_188d_f755_6a17 @ 0x44c_8cf0;
    // (ped: Entity [2], unused: i32 [1], immediately: bool [1]): four cells; hides held weapons cleanly on holster.
    HidePedWeapons = 0x21c3_9c13_0333_7791 @ 0x4a8_85a0;
    // (ped: Entity [2], stance: u32 [1], apply: bool [1]): four cells; sets native on-foot crouch/stealth/prone stance (0..=4) when `apply == true`.
    TaskSetCrouchMovement = 0x1979_0927_da74_ab5d @ 0x44c_8120;
    // (ped: Entity [2], action_hash: u32 [1]) -> bool: three cells; chains melee action on active CTaskMelee.
    SetPedMeleeAction = 0xc8e3_8bf8_3b75_0bdf @ 0x4bd_9c20;
    // (entity: Entity [2], bone_hash: u32 [1]) -> i32: three cells; resolves bone index by JOAAT hash (-1 if absent).
    GetEntityBoneIndexByName = 0x3893_edb1_4535_7016 @ 0x3c0_9b00;
    // (entity: Entity [2], bone_index: i32 [1]) -> Vector3: three cells; world position of entity bone.
    GetWorldPositionOfEntityBone = 0xcb97_e35a_7d30_5af1 @ 0x3c0_ccf0;
    // Native Block-1 locomotion controller (build 1.0.2.1; handler-verified via decompilation).
    // (ped: Entity [2], heading_rad: f32 [1], timeout_ms: i32 [1]): four cells; turns ped cleanly in place (cmd id 0x02).
    TaskAchieveHeading = 0x6780_e0c2_6c46_c5c8 @ 0x44c_42e0;
    // (ped: Entity [2], rate: f32 [1]): three cells; scales locomotion playback rate (engine-clamped to <= 1.15).
    SetPedMoveRateOverride = 0x5af5_c62e_f7a4_07f0 @ 0x4bd_6370;
    // (ped: Entity [2], cmd_id: u32 [1]) -> i32: three cells; live script task status (0/1=active, >=3=ended/absent).
    GetScriptTaskStatus = 0x79cd_772a_880e_4147 @ 0x44b_f470;
    // Exact vehicle variation recipe commands (build 1.0.2.1; handler-verified via decompilation).
    // (vehicle: Entity [2], recipe_hash: u32 [1]): three cells; queues adding a visual recipe.
    AddVehicleRecipe = 0xf8d9_720a_b963_3c40 @ 0x4a7_e390;
    // (vehicle: Entity [2], recipe_hash: u32 [1]): three cells; queues removing a visual recipe.
    RemoveVehicleRecipe = 0xbaf4_5734_dd93_7c4e @ 0x4a8_cf40;
    // (vehicle: Entity [2], category_hash: u32 [1]) -> i32: three cells; active recipe hash in category (0 if none).
    GetVehicleRecipeInCategory = 0x5f92_5840_40af_fa8b @ 0x4a8_2780;
    // Gameplay camera relative angle preservation across character switches (build 1.0.2.1; disassembly-verified).
    // () -> f32: zero cells; gameplay camera relative heading in radians.
    GetGameplayCamRelativeHeading = 0xfb76_6755_3b54_0ac9 @ 0x3cd_1f00;
    // () -> f32: zero cells; gameplay camera relative pitch in radians.
    GetGameplayCamRelativePitch = 0x57fc_07d8_6655_2144 @ 0x3cd_1f60;
    // (heading_rad: f32 [1], pitch_rad: f32 [1]): two cells; sets both immediately with zero blend.
    SetGameplayCamRelativeRotation = 0x19a2_2eb7_9460_2c16 @ 0x3cd_0020;
    // Mechanical & visual vehicle damage sync (build 1.0.2.1; handler-verified via decompilation).
    // (veh: Entity [2]) -> f32: two cells; reads body health (0..=1000).
    GetVehicleBodyHealth = 0x81cc_3e91_bdee_c47a @ 0x4a8_6150;
    // (veh: Entity [2], hp: f32 [1]): three cells; writes body health (drives HUD health indicator).
    SetVehicleBodyHealth = 0x0d73_985f_aa33_551b @ 0x4a9_1fd0;
    // (veh: Entity [2]) -> f32: two cells; reads petrol tank health.
    GetVehiclePetrolTankHealth = 0x92af_6741_e1a5_64ca @ 0x4a8_7020;
    // (veh: Entity [2], hp: f32 [1]): three cells; writes petrol tank health.
    SetVehiclePetrolTankHealth = 0x1c41_36b3_954d_6e71 @ 0x4a9_4170;
    // (veh: Entity [2]) -> f32: two cells; reads dirt level (0.0..=15.0).
    GetVehicleDirtLevel = 0x08de_c777_10f8_6aaa @ 0x4a8_63a0;
    // (veh: Entity [2], dirt: f32 [1]): three cells; writes dirt level.
    SetVehicleDirtLevel = 0x116e_a2f5_8a73_cb9f @ 0x4a9_2aa0;
    // (veh: Entity [2], wheel_idx: i32 [1], completely: bool [1]) -> bool: four cells.
    IsVehicleTyreBurst = 0x0522_993d_5719_2214 @ 0x4a8_aaf0;
    // (veh: Entity [2], wheel_idx: i32 [1], on_rim: bool [1], p3: f32 [1]): five cells.
    SetVehicleTyreBurst = 0x7ebe_f0d1_e7e8_8c8d @ 0x4a9_4c70;
    // (veh: Entity [2], wheel_idx: i32 [1]): three cells.
    SetVehicleTyreFixed = 0xe96d_f8fd_94b9_3678 @ 0x4a9_4ce0;
    // (veh: Entity [2], win_idx: i32 [1]) -> bool: three cells.
    IsVehicleWindowIntact = 0xc1fa_4ed3_f186_ef59 @ 0x4a8_abd0;
    // (veh: Entity [2], win_idx: i32 [1]): three cells.
    SmashVehicleWindow = 0x6e20_d1c3_6cf3_23ae @ 0x4a9_5660;
    // (veh: Entity [2], door_idx: i32 [1]) -> bool: three cells.
    IsVehicleDoorDamaged = 0xfd52_cbfd_1686_44a9 @ 0x4a8_9f20;
    // (veh: Entity [2], door_idx: i32 [1], delete_door: bool [1]): four cells.
    SetVehicleDoorBroken = 0x5e39_287f_6999_30df @ 0x4a9_2bc0;
    // Frame sync, phone safety guard, strict mirror generator suppression, and authoritative law detection (build 1.0.2.1; handler-verified).
    // () -> i32: zero cells; engine frame counter (`DAT_14abbef44`, advances every render frame even when paused).
    GetFrameCount = 0x030e_ff3e_8820_56a7 @ 0x3e8_5700;
    // (ped: Entity [2], running_only: bool [1]) -> bool: three cells; true when ped runs item-interaction / mobile phone task 0x162.
    IsPedInItemInteraction = 0x0742_f412_1381_b7f0 @ 0x44c_08d0;
    // (ped: Entity [2], except_use_weapon: bool [1], p2: bool [1]) -> bool: four cells; true when ped is in cover (`FUN_1444f3ef0`).
    IsPedInCover = 0x9f0e_5aaa_c37e_c2b4 @ 0x44c_0af0;
    // (ped: Entity [2]): two cells; clears secondary upper-body task without interrupting locomotion.
    ClearPedSecondaryTask = 0x06df_28f8_e893_1309 @ 0x44b_d4d0;
    // (mult: f32 [1]): one cell; scales ambient road vehicle density multiplier (`DAT_14a4a7d18`).
    SetAmbientVehicleDensityMultiplierThisFrame = 0x48e2_4b32_73b0_167d @ 0x4a9_2940;
    // (min_pos: Vector3 [2], max_pos: Vector3 [2], active: bool [1]): five cells; enables/disables parked/generated vehicles in AABB.
    SetAllVehicleGeneratorsActiveInArea = 0x62af_3f33_444e_cb04 @ 0x4a8_de20;
    // (): zero cells; clears all script vehicle-generator suppression boxes.
    SetAllVehicleGeneratorsActive = 0x775f_d3db_c2a6_9191 @ 0x4a8_df50;
    // (ped: Entity [2]) -> bool: two cells; authoritative law-enforcement / police ped flag (`PedDestroyComp + 0x3c & 1`).
    IsPedLawEnforcement = 0xcc53_2654_bf7a_e433 @ 0x3e8_c080;
    // Drive-by combat, vehicle explosions, and MLO/interior portal room sync (build 1.0.2.1; handler-verified).
    // (ped: Entity [2], coord: Vector3 [2]): four cells; aims vehicle-seated ped at world coord.
    TaskVehicleAimAtCoord = 0x07bb_43f0_bb83_e161 @ 0x44c_bf90;
    // (ped: Entity [2], coord: Vector3 [2], p2: f32 [1]): five cells; fires from vehicle at world coord.
    TaskVehicleShootAtCoord = 0x2c63_6492_ae6f_8691 @ 0x44c_c070;
    // (veh: Entity [2], p1: u64 [1], audible: bool [1], owner: Entity [2]): six cells; detonates destroyed vehicle.
    ExplodeVehicle = 0x13a8_9628_8a23_1261 @ 0x4a8_1600;
    // (ent: Entity [2]) -> i32: two cells; returns active MLO interior pool handle (0 if outdoors).
    GetInteriorFromEntity = 0xa89b_909e_4be8_9767 @ 0x3e8_5e00;
    // (ent: Entity [2], interior_handle: i32 [1]): three cells (decomp-verified `FUN_143eb37f0`); forces entity room portal.
    ForceRoomForEntity = 0xb368_96ba_43d6_5676 @ 0x3e8_4810;
    // Vehicle lights, high beams, turn indicators, horn, wheeled burnout, and interior seat shuffle
    // (build 1.0.2.1; handler RVAs, cell layouts, null-checks, and .rdata light hashes decomp-verified).
    // (veh: Entity [2], light_hash: u32 [1]) -> bool: three cells; null-checked (`FUN_144ab14c0`).
    GetVehicleLightOn = 0x67ab_7a08_3869_3a63 @ 0x4a8_3f70;
    // (veh: Entity [2], mode: i32 [1] [0=Auto,1=Off,2=On], delay_mode: i32 [1], delay_ms: i32 [1]): five cells; null-checked (`FUN_145e8b870`).
    SetVehicleHeadlightState = 0x4f5d_183c_846c_fe99 @ 0x4a8_fb40;
    // (veh: Entity [2], on: bool [1]): three cells; null-checked (`FUN_144a9d660`, hash `0xe3a0bac9`).
    SetVehicleFullbeam = 0x9408_ec23_8c9c_66b2 @ 0x4a9_3480;
    // (veh: Entity [2], left: bool [1]) -> bool: three cells; null-checked (`FUN_144aa7640`, `true` = left `0xe91d4563`, `false` = right `0xf9c8d7fc`).
    IsVehicleIndicatorLightOn = 0x7210_8d97_7846_c5d0 @ 0x4a8_a280;
    // (veh: Entity [2], left: bool [1], on: bool [1]): four cells; null-checked.
    SetVehicleIndicatorLights = 0x1561_a233_a564_614a @ 0x4a9_38a0;
    // (driver_ped: Entity [2]) -> bool: two cells; null-checked (`FUN_144be7370`, true within 250 ms of horn event `0xc5`).
    IsPedPressingHorn = 0x379e_c409_c764_e2e7 @ 0x4bd_1390;
    // (veh: Entity [2], duration_ms: i32 [1]): three cells; null-checked (`FUN_144aa58d0`).
    PlayVehicleHornForDuration = 0x7301_8455_ac00_2583 @ 0x4a8_c540;
    // (veh: Entity [2]): two cells; null-checked (`FUN_14158b360`).
    StopVehicleHorn = 0xf11e_7ccd_193a_47cc @ 0x4a9_5a40;
    // (veh: Entity [2], on: bool [1]): three cells; WARNING: `FUN_144a9ed00` dereferences `FUN_1400f7490` without null-check — MUST gate on `is_verified_wheeled()` only!
    SetVehicleBurnout = 0x59d3_075d_3cda_5945 @ 0x4a9_2150;
    // (ped: Entity [2], veh: Entity [2], target_seat: i32 [1]): five cells; null-checked (`FUN_1444de150`, starts `CTaskInVehicleSeatShuffle` `0xb0`).
    TaskShuffleToNextVehicleSeat = 0x4259_bc14_8557_fdf6 @ 0x44c_8410;
    // Vehicle open-door & whole-vehicle lock commands (build 1.0.2.1; handler RVAs, cell layouts, and null-checks decomp-verified).
    // (veh: Entity [2], door_id: i32 [1]) -> bool: three cells; null-checked (`FUN_144ab67d0`), verifies door component + door_id entry exist.
    DoesVehicleHaveDoor = 0x668e_1bdb_c2da_5019 @ 0x4a8_0ef0;
    // (veh: Entity [2]) -> i32: two cells; null-checked (`FUN_144aaeb60`), returns door count (0 if no door component).
    GetNumberOfVehicleDoors = 0x187c_6817_1888_220c @ 0x4a8_4e20;
    // (veh: Entity [2], door_id: i32 [1]) -> f32 [0.0..=1.0]: three cells; null-checked (`FUN_144aac040`).
    GetVehicleDoorAngleRatio = 0x098a_5d55_219f_ebd4 @ 0x4a8_6410;
    // (veh: Entity [2], door_id: i32 [1], loose: bool [1], open_instantly: bool [1]): five cells;
    // MUST gate on `DoesVehicleHaveDoor(veh, door_id)` so `FUN_144a9db30` never falls through to unchecked `FUN_14047d150`.
    SetVehicleDoorOpen = 0x5b98_dbed_aaf3_1c6d @ 0x4a9_2e20;
    // (veh: Entity [2], door_id: i32 [1], close_instantly: bool [1]): four cells; null-checked (`FUN_144a9da10`).
    SetVehicleDoorShut = 0xe02f_15f6_95c3_db46 @ 0x4a9_2e90;
    // (veh: Entity [2]) -> i32: two cells; null-checked (`FUN_144aabff0`), reads lock status at `comp + 0xf4c`.
    GetVehicleDoorLockStatus = 0xb0db_962c_3798_02eb @ 0x4a8_6480;
    // (veh: Entity [2], lock_status: i32 [1]): three cells; null-checked (`FUN_140fc5030` rejects `> 20`; never pass `11` or `4`).
    SetVehicleDoorsLocked = 0xf8a2_aa26_6908_7595 @ 0x4a9_2fe0;
}

/// The commands ridden for a seat on the script thread, and their first
/// whole instructions (room for a 5-byte jump, none RIP-relative).
pub const RIDES: [(Native, &[u8]); 2] = [
    // push rsi ; sub rsp, 20h
    (Native::GetGameTimer, &[0x56, 0x48, 0x83, 0xec, 0x20]),
    // push rsi ; push rdi ; sub rsp, 38h
    (Native::DoesEntityExist, &[0x56, 0x57, 0x48, 0x83, 0xec, 0x38]),
];
/// Bytes written at a ridden command (the jump plus nops to one word).
pub const FIRST: usize = 8;
const _: () = {
    let mut i = 0;
    while i < RIDES.len() {
        assert!(RIDES[i].1.len() >= 5 && RIDES[i].1.len() <= FIRST);
        // The 8 bytes lie in one cache line: one atomic store changes them.
        assert!(NATIVES[RIDES[i].0 as usize].2 % 64 <= 64 - FIRST);
        i += 1;
    }
};

/// Whether `code` (a function's first bytes) is the handler with `id`.
pub fn is_handler(code: &[u8], id: u64) -> bool {
    let head = &code[..code.len().min(0x28)];
    let Some(cmp) = head.windows(4).position(|w| w == [0x83, 0x79, 0x10, 0x00]) else {
        return false;
    };
    let mut at = cmp + 4;
    let mov = |at: usize| matches!(code.get(at), Some(0x48 | 0x49 | 0x4c)) && code.get(at + 1) == Some(&0x89);
    if mov(at) {
        at += 3;
    }
    let target = match (code.get(at), code.get(at + 1)) {
        (Some(0x78), Some(rel)) => (at + 2).checked_add_signed(isize::from(*rel as i8)),
        (Some(0x0f), Some(0x88)) => code.get(at + 2..at + 6).and_then(|rel| {
            let rel = i32::from_le_bytes(rel.try_into().expect("4 bytes"));
            (at + 6).checked_add_signed(rel as isize)
        }),
        _ => None,
    };
    let Some(target) = target else { return false };
    let mut write = vec![0x48, 0xb9];
    write.extend(id.to_le_bytes());
    write.extend([0x48, 0x89, 0x08]);
    code.get(target..(target + 24).min(code.len())).is_some_and(|block| block.windows(write.len()).any(|w| w == write))
}

/// Finds multiple handlers by id in a single pass over the image's functions
/// (`begin`/`end` image offsets, as the exception directory lists them).
/// Each slot is `Some(offset)` only when exactly one function matches that id.
pub fn find_handlers<const N: usize>(functions: &[(u32, u32)], ids: [u64; N], read: &dyn Fn(usize, usize) -> Option<Vec<u8>>) -> [Option<usize>; N] {
    #[derive(Clone, Copy)]
    enum Match {
        None,
        One(usize),
        Ambiguous,
    }
    let needles: [[u8; 8]; N] = std::array::from_fn(|i| ids[i].to_le_bytes());
    let mut found = [Match::None; N];
    for &(begin, end) in functions {
        if end <= begin {
            continue;
        }
        let Some(code) = read(begin as usize, 0x100) else { continue };
        for i in 0..N {
            if matches!(found[i], Match::Ambiguous) {
                continue;
            }
            if !code.windows(8).any(|w| w == needles[i]) || !is_handler(&code, ids[i]) {
                continue;
            }
            found[i] = match found[i] {
                Match::None => Match::One(begin as usize),
                Match::One(prev) if prev == begin as usize => Match::One(prev),
                _ => Match::Ambiguous,
            };
        }
    }
    std::array::from_fn(|i| match found[i] {
        Match::One(at) => Some(at),
        Match::None | Match::Ambiguous => None,
    })
}

/// The handler with `id` among the image's functions (`begin`/`end` image
/// offsets, as the exception directory lists them). `read(offset, len)`
/// gives the image's bytes. `None` unless exactly one function matches.
pub fn find_handler(functions: &[(u32, u32)], id: u64, read: &dyn Fn(usize, usize) -> Option<Vec<u8>>) -> Option<usize> {
    find_handlers(functions, [id], read)[0]
}

#[cfg(test)]
mod tests {
    use super::*;

    /// GET_GAME_TIMER as the title has it.
    fn timer_handler(id: u64) -> Vec<u8> {
        let mut code = vec![0x56, 0x48, 0x83, 0xec, 0x20, 0x83, 0x79, 0x10, 0x00, 0x48, 0x89, 0xce, 0x78, 0x14];
        code.resize(0x22, 0x90);
        code.extend([0x48, 0x8b, 0x06, 0x48, 0xb9]);
        code.extend(id.to_le_bytes());
        code.extend([0x48, 0x89, 0x08, 0xeb, 0xda]);
        code
    }

    #[test]
    fn a_handler_is_known_by_the_id_it_writes() {
        let id = 0x582c_0998_b098_1713_u64;
        let code = timer_handler(id);
        assert!(is_handler(&code, id));
        assert!(!is_handler(&code, id + 1));
        assert!(!is_handler(&[0x90; 64], id));
        // The long form of js.
        let mut long = vec![0x83, 0x79, 0x10, 0x00, 0x0f, 0x88, 0x10, 0, 0, 0];
        long.resize(0x1a, 0xcc);
        long.extend([0x48, 0xb9]);
        long.extend(7u64.to_le_bytes());
        long.extend([0x48, 0x89, 0x08]);
        assert!(is_handler(&long, 7));
    }

    #[test]
    fn cells_are_laid_out_as_the_handlers_read_them() {
        let args = Args::new().entity([7, 9]).vector([1.0, 2.0, 3.0]).flag(true).int(-1).float(0.5);
        let c = args.cells();
        assert_eq!(c.len(), 7);
        assert_eq!((c[0], c[1]), (7, 9));
        assert_eq!(vector_of([c[2], c[3], 0, 0]), [1.0, 2.0, 3.0]);
        assert_eq!(c[4], 1);
        assert_eq!(c[5], 0xffff_ffff);
        assert_eq!(float_of([c[6], 0, 0, 0]), 0.5);
        assert_eq!(entity_of([0, 0, 1, 1]), None);
        assert_eq!(entity_of([3, 0, 0, 0]), Some([3, 0]));
        // Never more than CELLS.
        let mut a = Args::new();
        for i in 0..40 {
            a = a.cell(i);
        }
        assert_eq!(a.cells().len(), CELLS);
    }

    #[test]
    fn every_command_has_its_own_place() {
        assert_eq!(NATIVES.len(), 317);
        for (i, (native, id, at)) in NATIVES.iter().enumerate() {
            assert_eq!(*native as usize, i);
            assert!(NATIVES[..i].iter().all(|(_, other, place)| other != id && place != at), "{native:?} twice");
        }
        let extras = [SECONDARY_PLAYER_PED, SET_ENTITY_VISIBLE, IS_ENTITY_VISIBLE, IS_WAYPOINT_ACTIVE, GET_WAYPOINT_COORDS, CHANGE_PLAYER_PED];
        for (i, &extra) in extras.iter().enumerate() {
            assert!(NATIVES.iter().all(|(_, id, _)| *id != extra), "extra {extra:#x} collides with NATIVES");
            assert!(extras[..i].iter().all(|other| *other != extra), "duplicate extra {extra:#x}");
        }
    }

    #[test]
    fn the_secondary_ped_handler_is_found_only_when_unique() {
        let mut image = vec![0xccu8; 0x500];
        let handler = timer_handler(SECONDARY_PLAYER_PED);
        image[0x100..0x100 + handler.len()].copy_from_slice(&handler);
        let other = timer_handler(SET_ENTITY_VISIBLE);
        image[0x200..0x200 + other.len()].copy_from_slice(&other);
        let read = |at: usize, len: usize| image.get(at..(at + len).min(image.len())).map(<[u8]>::to_vec);
        let functions = [(0x80, 0xf0), (0x100, 0x140), (0x200, 0x240), (0x300, 0x300)];
        assert_eq!(find_handler(&functions, SECONDARY_PLAYER_PED, &read), Some(0x100));
        assert_eq!(find_handler(&functions, SET_ENTITY_VISIBLE, &read), Some(0x200));
        assert_eq!(find_handler(&functions, 0x2222, &read), None);
        assert_eq!(
            find_handlers(&functions, [SECONDARY_PLAYER_PED, SET_ENTITY_VISIBLE, 0x2222], &read),
            [Some(0x100), Some(0x200), None]
        );
        let mut twice = image.clone();
        twice[0x300..0x300 + handler.len()].copy_from_slice(&handler);
        let read2 = |at: usize, len: usize| twice.get(at..(at + len).min(twice.len())).map(<[u8]>::to_vec);
        let functions = [(0x100, 0x140), (0x200, 0x240), (0x300, 0x340)];
        assert_eq!(find_handler(&functions, SECONDARY_PLAYER_PED, &read2), None, "ambiguous");
        assert_eq!(find_handlers(&functions, [SECONDARY_PLAYER_PED, SET_ENTITY_VISIBLE], &read2), [None, Some(0x200)]);
    }
}
