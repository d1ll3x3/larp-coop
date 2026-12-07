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
        #[repr(u8)]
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
    SetEntityNoCollisionEntity = 0x7ddc_3c72_1fc8_40f9 @ 0x3c1_4850;
    FreezeEntityPosition = 0x294e_68ab_8261_0485 @ 0x3c0_8a00;
    GetVehiclePedIsUsing = 0xe5d1_5782_9f6b_52fe @ 0x4bf_5050;
    IsPedOnFoot = 0x4c80_a64d_fe01_1982 @ 0x4bd_1280;
    IsPedWalking = 0xd464_f8e5_21b3_e7b4 @ 0x44c_09c0;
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
    IsPositionOccupied = 0xbc7c_efea_7da3_5c12 @ 0x3e8_c290;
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
    // (entity) -> bool.
    IsEntityOnScreen = 0x2724_87e0_9ec3_ea2a @ 0x3c0_e320;
    // ().
    AnimpostfxStopAll = 0xb39b_02de_99a9_f5f2 @ 0x3c1_7330;
    // Stance (the two tasks first: the names follow each other in the binary's text).
    // (ped, duration ms).
    TaskDuck = 0x6794_53dc_5eb4_a040 @ 0x44c_4c30;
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
    IsScreenFadedIn = 0x0430_b50d_c806_5bd9 @ 0x3cd_48c0;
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
    // () -> level.
    GetSnowLevel = 0xbe41_e8f6_e1a2_8d8f @ 0x3e8_7bd0;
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
        assert_eq!(NATIVES.len(), 159);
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
