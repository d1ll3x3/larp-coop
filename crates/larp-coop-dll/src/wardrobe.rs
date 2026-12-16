//! Opt-in local co-op persistent wardrobe (clothing & hair) per `(profile, role, model)`.
//!
//! Safety invariants:
//! - Never modifies game save files, inventory components, or player cash.
//! - Never auto-captures shop/wardrobe/barber previews or unconfirmed purchases:
//!   saving requires an explicit user confirmation action in safe free-roam state.
//! - Strictly opt-in: `auto_restore` defaults to `false`; explicit restore or
//!   opt-in auto-restore applies only when `saved.key.model == current_model`
//!   (never cross-model) and strictly within `outfit::MAX_PED_LAYERS` (`23/24`).
//! - All disk persistence runs asynchronously off the engine/script thread via a
//!   bounded background worker performing `write(tmp) + sync_all + atomic rename`.

use std::collections::BTreeMap;
use std::fmt::Write as _;
use std::fs::{self, File};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, mpsc};
use std::thread::{self, JoinHandle};

use coop_ipc::MAX_OUTFIT_ITEMS;

use crate::native::Entity;
use crate::outfit::{self, Item, ItemKind, OutfitStep, OutfitSync, Plan, Verified, VerifyOutcome};
use crate::protagonist::{self, ROLE_ANY, ROLE_PRIMARY, ROLE_SECONDARY};

/// Version header for the sidecar co-op wardrobe file (`larp-coop-wardrobe.txt`).
pub const FILE_HEADER: &str = "# larp-coop wardrobe v1";
/// Maximum entries kept in one wardrobe file (bounds file size and parse cost).
pub const MAX_ENTRIES: usize = 64;
/// Maximum byte length of a wardrobe file accepted on load (128 KiB).
pub const MAX_FILE_BYTES: usize = 128 * 1024;
/// Maximum sanitized characters in a stable profile identifier.
pub const MAX_PROFILE_LEN: usize = 32;
/// Bounded queue depth for asynchronous background disk writes.
const WRITER_QUEUE_CAP: usize = 4;

/// Stable lookup key scoping a saved look to one local profile, logical role slot,
/// and exact 64-bit engine character model (protagonist or NPC).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct WardrobeKey {
    pub profile: String,
    pub role: u8,
    pub model: u64,
}

impl WardrobeKey {
    pub fn new(profile: &str, role: u8, model: u64) -> Self {
        WardrobeKey {
            profile: sanitize_profile(profile),
            role: normalize_role(role),
            model,
        }
    }
}

/// One validated saved clothing/hair snapshot for [`WardrobeKey`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WardrobeEntry {
    pub key: WardrobeKey,
    pub hash: u32,
    pub items: Vec<Item>,
}

/// Complete in-memory co-op wardrobe store (serialized to `larp-coop-wardrobe.txt`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct WardrobeStore {
    /// Strictly opt-in (`false` by default): when `true`, automatically restores a matching
    /// saved look once per settled free-roam ped lifetime (never in missions/previews/vehicles).
    pub auto_restore: bool,
    entries: BTreeMap<WardrobeKey, WardrobeEntry>,
}

/// Gameplay context checked fail-closed before saving or restoring local clothing/hair.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct WardrobeContext {
    pub world_settled: bool,
    pub has_ped: bool,
    pub ped_deleting: bool,
    pub has_metaped_layers: bool,
    pub model: u64,
    pub in_mission: bool,
    pub in_cutscene: bool,
    pub loading: bool,
    pub faded: bool,
    pub player_switching: bool,
    pub role_switch_loading: bool,
    pub gameplay_cam_raw: bool,
    pub pause_or_frontend: bool,
    pub in_item_interaction: bool,
    pub in_vehicle: bool,
    pub dead_or_downed: bool,
    pub ragdoll: bool,
}

/// Explicit fail-closed reason a save or restore was blocked.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum GateDenial {
    WorldUnsettled,
    InvalidPedOrModel,
    NotCustomizable,
    InMissionOrCutscene,
    SwitchingOrFaded,
    PreviewOrMenuActive,
    DeadOrIncapacitated,
    InVehicle,
}

impl GateDenial {
    pub fn toast(self) -> &'static str {
        match self {
            GateDenial::WorldUnsettled => "WORLD LOADING",
            GateDenial::InvalidPedOrModel => "INVALID PED",
            GateDenial::NotCustomizable => "NO METAPED LOOK",
            GateDenial::InMissionOrCutscene => "BLOCKED IN MISSION",
            GateDenial::SwitchingOrFaded => "WAIT FOR SWITCH",
            GateDenial::PreviewOrMenuActive => "EXIT PREVIEW/PHONE",
            GateDenial::DeadOrIncapacitated => "NOT WHILE DOWN",
            GateDenial::InVehicle => "EXIT VEHICLE FIRST",
        }
    }
}

/// Fail-closed validation failure when attempting to restore a saved entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RestoreDenial {
    Gate(GateDenial),
    NoSavedLook,
    ModelMismatch { saved: u64, current: u64 },
    EmptyLook,
}

impl RestoreDenial {
    pub fn toast(self) -> &'static str {
        match self {
            RestoreDenial::Gate(g) => g.toast(),
            RestoreDenial::NoSavedLook => "NO SAVED LOOK",
            RestoreDenial::ModelMismatch { .. } => "MODEL MISMATCH",
            RestoreDenial::EmptyLook => "EMPTY SAVED LOOK",
        }
    }
}

/// Result of saving the currently equipped look.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SaveError {
    Gate(GateDenial),
    EmptyLook,
    StoreFull,
}

impl SaveError {
    pub fn toast(self) -> &'static str {
        match self {
            SaveError::Gate(g) => g.toast(),
            SaveError::EmptyLook => "NO EQUIPPED ITEMS",
            SaveError::StoreFull => "WARDROBE FULL",
        }
    }
}

/// Normalizes a role byte to `ROLE_ANY` / `ROLE_PRIMARY` / `ROLE_SECONDARY`.
pub fn normalize_role(role: u8) -> u8 {
    match role {
        ROLE_PRIMARY => ROLE_PRIMARY,
        ROLE_SECONDARY => ROLE_SECONDARY,
        _ => ROLE_ANY,
    }
}

/// Derives the logical role bucket for wardrobe storage without altering role selection:
/// uses the assigned session role when present, else infers the protagonist role offline.
pub fn effective_wardrobe_role(assigned_role: u8, local_model: u64) -> u8 {
    effective_wardrobe_role_in_session(false, assigned_role, local_model)
}

/// Session-aware wardrobe role bucket:
/// - `Primary` / `Secondary` ALWAYS keep their assigned logical role regardless of skin/model.
/// - Connected extra (`ROLE_ANY`) players ALWAYS stay in the `any` bucket (never colliding
///   with `primary`/`secondary` even briefly before their safe NPC switch completes).
/// - Offline (`!server_connected`), infers the protagonist role from `local_model` when known.
pub fn effective_wardrobe_role_in_session(server_connected: bool, assigned_role: u8, local_model: u64) -> u8 {
    let assigned = normalize_role(assigned_role);
    if assigned != ROLE_ANY {
        return assigned;
    }
    if server_connected {
        return ROLE_ANY;
    }
    protagonist::known_role_for_model(local_model).unwrap_or(ROLE_ANY)
}

/// Sanitizes an arbitrary identifier into a stable lowercase `[a-z0-9_-]` profile tag
/// (max [`MAX_PROFILE_LEN`] chars, zero path separators/spaces/secrets; falls back to `"default"`).
pub fn sanitize_profile(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len().min(MAX_PROFILE_LEN));
    for ch in raw.chars() {
        if out.len() >= MAX_PROFILE_LEN {
            break;
        }
        if ch.is_ascii_alphanumeric() {
            out.push(ch.to_ascii_lowercase());
        } else if (ch == '_' || ch == '-') && !out.is_empty() && !out.ends_with(['_', '-']) {
            out.push(ch);
        }
    }
    while out.ends_with(['_', '-']) {
        out.pop();
    }
    if out.is_empty() { "default".to_owned() } else { out }
}

/// Derives a stable, path-free profile tag from an optional explicit profile name or
/// the IPC file stem (never recording directory paths or usernames).
pub fn stable_profile_id(explicit_profile: Option<&str>, ipc_path: Option<&Path>) -> String {
    if let Some(raw) = explicit_profile {
        let s = sanitize_profile(raw);
        if s != "default" || raw.trim().eq_ignore_ascii_case("default") {
            return s;
        }
    }
    if let Some(stem) = ipc_path.and_then(|p| p.file_stem()).and_then(|s| s.to_str()) {
        return sanitize_profile(stem);
    }
    "default".to_owned()
}

/// Fail-closed check ensuring local gameplay is in safe free-roam state (never inside
/// missions, cutscenes, shop/wardrobe/barber previews, phone interactions, or vehicles).
pub fn check_safe_for_wardrobe(ctx: WardrobeContext) -> Result<(), GateDenial> {
    if !ctx.world_settled {
        return Err(GateDenial::WorldUnsettled);
    }
    if !ctx.has_ped || ctx.ped_deleting || !protagonist::is_playable_model(ctx.model) {
        return Err(GateDenial::InvalidPedOrModel);
    }
    if !ctx.has_metaped_layers {
        return Err(GateDenial::NotCustomizable);
    }
    if ctx.in_mission || ctx.in_cutscene {
        return Err(GateDenial::InMissionOrCutscene);
    }
    if ctx.loading || ctx.faded || ctx.player_switching || ctx.role_switch_loading {
        return Err(GateDenial::SwitchingOrFaded);
    }
    // Shop, wardrobe, and barber previews disable raw gameplay camera or open frontend/item UI.
    if !ctx.gameplay_cam_raw || ctx.pause_or_frontend || ctx.in_item_interaction {
        return Err(GateDenial::PreviewOrMenuActive);
    }
    if ctx.dead_or_downed || ctx.ragdoll {
        return Err(GateDenial::DeadOrIncapacitated);
    }
    if ctx.in_vehicle {
        return Err(GateDenial::InVehicle);
    }
    Ok(())
}

/// Deduplicates, cleans, and caps raw `(item, palette)` entries to [`MAX_OUTFIT_ITEMS`].
pub fn clean_items(raw: &[Item]) -> Vec<Item> {
    let mut out: Vec<Item> = Vec::with_capacity(raw.len().min(MAX_OUTFIT_ITEMS));
    for &(item, palette) in raw {
        if item == 0 {
            continue;
        }
        if let Some(existing) = out.iter_mut().find(|(i, _)| *i == item) {
            if existing.1 == 0 && palette != 0 {
                existing.1 = palette;
            }
            continue;
        }
        if out.len() >= MAX_OUTFIT_ITEMS {
            break;
        }
        out.push((item, palette));
    }
    out
}

/// Strictly validates that `entry` belongs to `current_model` and carries non-empty items.
pub fn validate_entry_for_model(entry: &WardrobeEntry, current_model: u64) -> Result<(), RestoreDenial> {
    if !protagonist::is_playable_model(current_model) {
        return Err(RestoreDenial::Gate(GateDenial::InvalidPedOrModel));
    }
    if entry.key.model != current_model {
        return Err(RestoreDenial::ModelMismatch { saved: entry.key.model, current: current_model });
    }
    if entry.items.is_empty() {
        return Err(RestoreDenial::EmptyLook);
    }
    Ok(())
}

fn role_token(role: u8) -> &'static str {
    match normalize_role(role) {
        ROLE_PRIMARY => "primary",
        ROLE_SECONDARY => "secondary",
        _ => "any",
    }
}

fn parse_role_token(tok: &str) -> Option<u8> {
    match tok {
        "any" => Some(ROLE_ANY),
        "primary" => Some(ROLE_PRIMARY),
        "secondary" => Some(ROLE_SECONDARY),
        _ => None,
    }
}

fn parse_hex_u64(tok: &str) -> Option<u64> {
    let hex = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X"))?;
    if hex.is_empty() || hex.len() > 16 {
        return None;
    }
    u64::from_str_radix(hex, 16).ok()
}

fn parse_hex_u32(tok: &str) -> Option<u32> {
    let hex = tok.strip_prefix("0x").or_else(|| tok.strip_prefix("0X"))?;
    if hex.is_empty() || hex.len() > 8 {
        return None;
    }
    u32::from_str_radix(hex, 16).ok()
}

impl WardrobeStore {
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn get(&self, key: &WardrobeKey) -> Option<&WardrobeEntry> {
        self.entries.get(key)
    }

    pub fn has_saved(&self, key: &WardrobeKey) -> bool {
        self.entries.contains_key(key)
    }

    pub fn entries(&self) -> impl Iterator<Item = &WardrobeEntry> {
        self.entries.values()
    }

    /// Saves `raw_items` for `key` after checking [`check_safe_for_wardrobe`] and model match.
    pub fn save_explicit(&mut self, ctx: WardrobeContext, key: WardrobeKey, raw_items: &[Item]) -> Result<&WardrobeEntry, SaveError> {
        check_safe_for_wardrobe(ctx).map_err(SaveError::Gate)?;
        if key.model != ctx.model || !protagonist::is_playable_model(key.model) {
            return Err(SaveError::Gate(GateDenial::InvalidPedOrModel));
        }
        let items = clean_items(raw_items);
        if items.is_empty() {
            return Err(SaveError::EmptyLook);
        }
        if !self.entries.contains_key(&key) && self.entries.len() >= MAX_ENTRIES {
            return Err(SaveError::StoreFull);
        }
        let hash = protagonist::appearance_hash(key.model, &items);
        let entry = WardrobeEntry { key: key.clone(), hash, items };
        self.entries.insert(key.clone(), entry);
        Ok(&self.entries[&key])
    }

    /// Removes the saved entry for `key`, returning `true` if one existed.
    pub fn clear_entry(&mut self, key: &WardrobeKey) -> bool {
        self.entries.remove(key).is_some()
    }

    /// Looks up and validates the saved entry for `key` against `ctx` (fail-closed on
    /// unsafe gameplay state or model mismatch).
    pub fn lookup_for_restore(&self, ctx: WardrobeContext, key: &WardrobeKey) -> Result<&WardrobeEntry, RestoreDenial> {
        check_safe_for_wardrobe(ctx).map_err(RestoreDenial::Gate)?;
        let entry = self.entries.get(key).ok_or(RestoreDenial::NoSavedLook)?;
        validate_entry_for_model(entry, ctx.model)?;
        Ok(entry)
    }

    /// Deterministic ASCII serialization (`larp-coop-wardrobe.txt`, zero paths or secrets).
    pub fn serialize(&self) -> String {
        let mut out = String::with_capacity(self.entries.len() * 256 + 64);
        let _ = writeln!(out, "{FILE_HEADER}");
        let _ = writeln!(out, "auto_restore={}", u8::from(self.auto_restore));
        for entry in self.entries.values() {
            let _ = write!(
                out,
                "entry profile={} role={} model={:#018x} hash={:#010x} items=",
                entry.key.profile,
                role_token(entry.key.role),
                entry.key.model,
                entry.hash
            );
            for (idx, &(item, pal)) in entry.items.iter().enumerate() {
                if idx > 0 {
                    out.push(',');
                }
                let _ = write!(out, "{item:#010x}:{pal:#010x}");
            }
            out.push('\n');
        }
        out
    }

    /// Strict parser rejecting wrong headers, oversized inputs, invalid models, and
    /// checksum-corrupted lines while preserving valid entries.
    pub fn parse(raw: &str) -> Result<(WardrobeStore, usize), String> {
        if raw.len() > MAX_FILE_BYTES {
            return Err(format!("wardrobe file exceeds {} bytes", MAX_FILE_BYTES));
        }
        let mut lines = raw.lines().map(str::trim).filter(|l| !l.is_empty());
        let Some(first) = lines.next() else {
            return Err("empty wardrobe file".to_owned());
        };
        if first != FILE_HEADER {
            return Err(format!("unexpected wardrobe header '{first}'"));
        }
        let mut store = WardrobeStore::default();
        let mut rejected = 0usize;
        for line in lines {
            if line.starts_with('#') {
                continue;
            }
            if let Some(val) = line.strip_prefix("auto_restore=") {
                match val.trim() {
                    "0" | "false" => store.auto_restore = false,
                    "1" | "true" => store.auto_restore = true,
                    _ => rejected += 1,
                }
                continue;
            }
            let Some(rest) = line.strip_prefix("entry ") else {
                rejected += 1;
                continue;
            };
            if store.entries.len() >= MAX_ENTRIES {
                rejected += 1;
                continue;
            }
            match parse_entry_line(rest) {
                Some(entry) => {
                    store.entries.insert(entry.key.clone(), entry);
                }
                None => rejected += 1,
            }
        }
        Ok((store, rejected))
    }

    /// Loads an existing wardrobe file from disk (`Ok(Default)` if missing; warns/errors if corrupt).
    pub fn load_file(path: &Path) -> Result<(WardrobeStore, usize), String> {
        match fs::metadata(path) {
            Ok(meta) if meta.len() as usize > MAX_FILE_BYTES => {
                return Err(format!("wardrobe file too large ({} bytes)", meta.len()));
            }
            Ok(_) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((WardrobeStore::default(), 0)),
            Err(e) => return Err(format!("stat wardrobe file: {e}")),
        }
        let raw = fs::read_to_string(path).map_err(|e| format!("read wardrobe file: {e}"))?;
        WardrobeStore::parse(&raw)
    }
}

fn parse_entry_line(rest: &str) -> Option<WardrobeEntry> {
    let mut profile: Option<&str> = None;
    let mut role: Option<u8> = None;
    let mut model: Option<u64> = None;
    let mut hash: Option<u32> = None;
    let mut items_str: Option<&str> = None;
    for tok in rest.split_whitespace() {
        let (k, v) = tok.split_once('=')?;
        match k {
            "profile" => profile = Some(v),
            "role" => role = parse_role_token(v),
            "model" => model = parse_hex_u64(v),
            "hash" => hash = parse_hex_u32(v),
            "items" => items_str = Some(v),
            _ => return None,
        }
    }
    let raw_profile = profile?;
    let clean_profile = sanitize_profile(raw_profile);
    if clean_profile != raw_profile || clean_profile.is_empty() {
        return None;
    }
    let role = role?;
    let model = model.filter(|&m| protagonist::is_playable_model(m))?;
    let hash = hash.filter(|&h| h != 0)?;
    let items_str = items_str?;
    if items_str.is_empty() {
        return None;
    }
    let mut parsed_items: Vec<Item> = Vec::new();
    for pair in items_str.split(',') {
        let (it_s, pal_s) = pair.split_once(':')?;
        let item = parse_hex_u32(it_s).filter(|&i| i != 0)?;
        let pal = parse_hex_u32(pal_s)?;
        parsed_items.push((item, pal));
        if parsed_items.len() > MAX_OUTFIT_ITEMS {
            return None;
        }
    }
    let items = clean_items(&parsed_items);
    if items.is_empty() || items.len() != parsed_items.len() {
        return None;
    }
    if protagonist::appearance_hash(model, &items) != hash {
        return None;
    }
    let key = WardrobeKey { profile: clean_profile, role, model };
    Some(WardrobeEntry { key, hash, items })
}

/// Active local-ped restore state machine reusing [`OutfitSync`] (capped strictly at `23/24` layers).
#[derive(Debug, Clone, Default)]
pub struct LocalRestoreJob {
    ped_id: Entity,
    model: u64,
    hash: u32,
    items: Vec<Item>,
    sync: OutfitSync,
    active: bool,
    explicit: bool,
    /// `(ped_id, model)` already auto-restored once so opt-in auto-restore never loops.
    auto_applied_for: Option<(Entity, u64)>,
}

/// Action emitted by [`LocalRestoreJob::step`] for the thin FFI layer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum LocalRestoreStep {
    Idle,
    /// Aborted because gameplay left safe free-roam or the ped/model changed mid-restore.
    Aborted(GateDenial),
    /// Ask FFI to read current MetaPed items + probe applicability and call [`LocalRestoreJob::plan`].
    NeedPlan { model: u64, hash: u32 },
    /// Apply one small batch of prioritized items via `ApplyOutfit` mode 1.
    Apply(Vec<Item>),
    /// Read local ped back and call [`LocalRestoreJob::verified`].
    Verify,
}

impl LocalRestoreJob {
    pub fn is_active(&self) -> bool {
        self.active
    }

    pub fn is_explicit(&self) -> bool {
        self.explicit
    }

    pub fn items(&self) -> &[Item] {
        &self.items
    }

    pub fn model(&self) -> u64 {
        self.model
    }

    pub fn cancel(&mut self) {
        self.active = false;
        self.explicit = false;
        self.items.clear();
        self.sync.reset();
    }

    /// Clears the per-ped auto-restore latch (e.g. after explicit save/clear or toggling auto-restore).
    pub fn reset_auto_latch(&mut self) {
        self.auto_applied_for = None;
    }

    /// Starts an explicit restore job for `ped_id` after verifying `ctx` and exact model match.
    pub fn begin(&mut self, ped_id: Entity, ctx: WardrobeContext, entry: &WardrobeEntry) -> Result<(), RestoreDenial> {
        self.begin_with_mode(ped_id, ctx, entry, true)
    }

    fn begin_with_mode(
        &mut self,
        ped_id: Entity,
        ctx: WardrobeContext,
        entry: &WardrobeEntry,
        explicit: bool,
    ) -> Result<(), RestoreDenial> {
        check_safe_for_wardrobe(ctx).map_err(RestoreDenial::Gate)?;
        validate_entry_for_model(entry, ctx.model)?;
        self.ped_id = ped_id;
        self.model = ctx.model;
        self.hash = entry.hash;
        self.items = entry.items.clone();
        self.sync.reset();
        self.active = true;
        self.explicit = explicit;
        self.auto_applied_for = Some((ped_id, ctx.model));
        Ok(())
    }

    /// Triggers a one-shot opt-in auto-restore if `store.auto_restore == true`, `ctx` is safe,
    /// a matching entry exists for `key`, and this `(ped_id, model)` has not already been restored.
    pub fn maybe_begin_auto(&mut self, ped_id: Entity, ctx: WardrobeContext, store: &WardrobeStore, key: &WardrobeKey) -> bool {
        if !store.auto_restore || self.active {
            return false;
        }
        if self.auto_applied_for == Some((ped_id, ctx.model)) {
            return false;
        }
        let Ok(entry) = store.lookup_for_restore(ctx, key) else {
            return false;
        };
        self.begin_with_mode(ped_id, ctx, entry, false).is_ok()
    }

    /// Advances the active local restore job one tick, aborting immediately if gameplay
    /// becomes unsafe or the ped/model changes.
    pub fn step(&mut self, ped_id: Entity, ctx: WardrobeContext, now: f64) -> LocalRestoreStep {
        if !self.active {
            return LocalRestoreStep::Idle;
        }
        if ped_id != self.ped_id || ctx.model != self.model {
            self.cancel();
            return LocalRestoreStep::Aborted(GateDenial::InvalidPedOrModel);
        }
        if let Err(denial) = check_safe_for_wardrobe(ctx) {
            self.cancel();
            return LocalRestoreStep::Aborted(denial);
        }
        if self.sync.wants_plan(self.hash, now) {
            return LocalRestoreStep::NeedPlan { model: self.model, hash: self.hash };
        }
        match self.sync.step(now) {
            OutfitStep::Nothing => LocalRestoreStep::Idle,
            OutfitStep::Apply(batch) => LocalRestoreStep::Apply(batch),
            OutfitStep::Verify => LocalRestoreStep::Verify,
        }
    }

    pub fn plan(
        &mut self,
        here: &[Item],
        layers: u32,
        now: f64,
        classify: impl FnMut(Item) -> ItemKind,
    ) -> Plan {
        let p = self.sync.plan_with_kinds(self.hash, &self.items, here, layers, now, classify);
        if p.to_apply == 0 {
            self.active = false;
        }
        p
    }

    pub fn stop_at_cap(&mut self, now: f64) {
        self.sync.stop(now);
    }

    pub fn verified(&mut self, here: &[Item], layers: u32, now: f64) -> (Verified, VerifyOutcome) {
        let v = outfit::verify(&self.items, here);
        let outcome = self.sync.verified(v, layers, now);
        if !outcome.will_retry_or_recheck() {
            self.active = false;
        }
        (v, outcome)
    }
}

/// Atomically writes `contents` to `path` via a unique sibling temp file, `sync_all`,
/// and atomic rename (cleaning up the temp file on any error).
pub fn atomic_write_text(path: &Path, contents: &str) -> Result<(), String> {
    static TMP_SEQ: AtomicU64 = AtomicU64::new(0);
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        fs::create_dir_all(parent).map_err(|e| format!("create wardrobe dir: {e}"))?;
    }
    let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let file_name = path.file_name().and_then(|n| n.to_str()).unwrap_or("larp-coop-wardrobe.txt");
    let tmp_name = format!("{file_name}.tmp.{}.{seq}", std::process::id());
    let tmp_path = path.with_file_name(tmp_name);

    let write_res = (|| -> Result<(), String> {
        let mut f = File::create(&tmp_path).map_err(|e| format!("create tmp: {e}"))?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let _ = f.set_permissions(fs::Permissions::from_mode(0o600));
        }
        f.write_all(contents.as_bytes()).map_err(|e| format!("write tmp: {e}"))?;
        f.sync_all().map_err(|e| format!("sync tmp: {e}"))?;
        drop(f);
        fs::rename(&tmp_path, path).map_err(|e| format!("atomic rename: {e}"))?;
        Ok(())
    })();

    if write_res.is_err() {
        let _ = fs::remove_file(&tmp_path);
    }
    write_res
}

/// Asynchronous background writer so saving/clearing wardrobe entries NEVER blocks the engine thread.
pub struct WardrobeWriter {
    path: PathBuf,
    tx: Option<mpsc::SyncSender<String>>,
    worker: Option<JoinHandle<()>>,
    completed_writes: Arc<AtomicU64>,
    last_error: Arc<Mutex<Option<String>>>,
}

impl WardrobeWriter {
    pub fn spawn(path: PathBuf) -> Self {
        let (tx, rx) = mpsc::sync_channel::<String>(WRITER_QUEUE_CAP);
        let completed_writes = Arc::new(AtomicU64::new(0));
        let last_error = Arc::new(Mutex::new(None));
        let worker_path = path.clone();
        let worker_done = Arc::clone(&completed_writes);
        let worker_err = Arc::clone(&last_error);
        let worker = thread::Builder::new()
            .name("larp-wardrobe-io".to_owned())
            .spawn(move || {
                while let Ok(mut payload) = rx.recv() {
                    // Coalesce burst saves so only the newest snapshot is written to disk.
                    while let Ok(newer) = rx.try_recv() {
                        payload = newer;
                    }
                    match atomic_write_text(&worker_path, &payload) {
                        Ok(()) => {
                            worker_done.fetch_add(1, Ordering::Release);
                            if let Ok(mut e) = worker_err.lock() {
                                *e = None;
                            }
                        }
                        Err(msg) => {
                            if let Ok(mut e) = worker_err.lock() {
                                *e = Some(msg);
                            }
                        }
                    }
                }
            })
            .ok();
        WardrobeWriter {
            path,
            tx: worker.is_some().then_some(tx),
            worker,
            completed_writes,
            last_error,
        }
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    /// Non-blocking enqueue from the script thread (`false` if queue is full or worker stopped).
    pub fn try_enqueue(&self, serialized: String) -> bool {
        self.tx.as_ref().is_some_and(|tx| tx.try_send(serialized).is_ok())
    }

    pub fn completed_writes(&self) -> u64 {
        self.completed_writes.load(Ordering::Acquire)
    }

    pub fn take_last_error(&self) -> Option<String> {
        self.last_error.try_lock().ok().and_then(|mut g| g.take())
    }

    /// Drains pending writes and joins the background thread (used in tests and clean teardown).
    pub fn shutdown(&mut self) {
        self.tx = None;
        if let Some(h) = self.worker.take() {
            let _ = h.join();
        }
    }
}

impl Drop for WardrobeWriter {
    fn drop(&mut self) {
        self.shutdown();
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::protagonist::{MODEL_PLACEHOLDER, MODEL_PRIMARY, MODEL_SECONDARY};

    const NPC_MODEL: u64 = 0x0027_32c4_9a2b_3b85;
    const WHITE: u32 = 0x44e2_1c90;
    const RED: u32 = 0x1e2f_0834;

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
    fn safety_gate_blocks_previews_missions_vehicles_and_non_metapeds() {
        let ok = safe_ctx(MODEL_SECONDARY);
        assert_eq!(check_safe_for_wardrobe(ok), Ok(()));
        // Shop / wardrobe / barber preview cameras disable raw gameplay cam or raise frontend UI.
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
        assert_eq!(
            check_safe_for_wardrobe(WardrobeContext { in_vehicle: true, ..ok }),
            Err(GateDenial::InVehicle)
        );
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
            check_safe_for_wardrobe(WardrobeContext { role_switch_loading: true, ..ok }),
            Err(GateDenial::SwitchingOrFaded)
        );
    }

    #[test]
    fn store_roundtrips_per_profile_role_model_and_rejects_cross_model_and_tampering() {
        let mut store = WardrobeStore::default();
        assert!(!store.auto_restore, "opt-in auto_restore must default to false");

        let k_sec = WardrobeKey::new("larp-coop-v2", ROLE_SECONDARY, MODEL_SECONDARY);
        let k_npc = WardrobeKey::new("larp-coop-v2", ROLE_SECONDARY, NPC_MODEL);
        let k_pri = WardrobeKey::new("larp-coop-v2", ROLE_PRIMARY, MODEL_PRIMARY);

        let sec_items = vec![(0x1111_0001, RED), (0x2222_0002, WHITE), (0x1111_0001, RED), (0, WHITE)];
        let npc_items = vec![(0x3333_0003, WHITE)];
        let pri_items = vec![(0x4444_0004, 0)];

        store.save_explicit(safe_ctx(MODEL_SECONDARY), k_sec.clone(), &sec_items).unwrap();
        store.save_explicit(safe_ctx(NPC_MODEL), k_npc.clone(), &npc_items).unwrap();
        store.save_explicit(safe_ctx(MODEL_PRIMARY), k_pri.clone(), &pri_items).unwrap();
        assert_eq!(store.len(), 3);

        // Cross-model application is strictly forbidden!
        let saved_sec = store.get(&k_sec).unwrap();
        assert_eq!(
            validate_entry_for_model(saved_sec, MODEL_PRIMARY),
            Err(RestoreDenial::ModelMismatch { saved: MODEL_SECONDARY, current: MODEL_PRIMARY })
        );
        assert_eq!(
            validate_entry_for_model(saved_sec, NPC_MODEL),
            Err(RestoreDenial::ModelMismatch { saved: MODEL_SECONDARY, current: NPC_MODEL })
        );
        assert_eq!(
            store.lookup_for_restore(safe_ctx(MODEL_PRIMARY), &k_sec),
            Err(RestoreDenial::ModelMismatch { saved: MODEL_SECONDARY, current: MODEL_PRIMARY })
        );

        // Serialize + parse roundtrip preserves exact entries and auto_restore flag.
        store.auto_restore = true;
        let text = store.serialize();
        let (parsed, rejected) = WardrobeStore::parse(&text).unwrap();
        assert_eq!(rejected, 0);
        assert_eq!(parsed, store);

        // Tampering with checksum or adding malformed lines rejects bad entries without crashing.
        let tampered = format!(
            "{text}entry profile=larp-coop-v2 role=secondary model=0x6b13b6b43f959856 hash=0xdeadbeef items=0x11110001:0x44e21c90\nentry garbage\n"
        );
        let (parsed2, rejected2) = WardrobeStore::parse(&tampered).unwrap();
        assert_eq!(rejected2, 2);
        assert_eq!(parsed2, store);
    }

    #[test]
    fn stable_profile_id_never_leaks_directories_or_secrets() {
        let p = Path::new("/var/run/private_dir/larp-coop-v2.ipc");
        assert_eq!(stable_profile_id(None, Some(p)), "larp-coop-v2");
        assert_eq!(stable_profile_id(Some("My_Profile 01!"), Some(p)), "my_profile01");
        assert_eq!(stable_profile_id(Some("///"), Some(p)), "larp-coop-v2");
        assert_eq!(stable_profile_id(Some("///"), None), "default");
        assert_eq!(effective_wardrobe_role(ROLE_ANY, MODEL_SECONDARY), ROLE_SECONDARY);
        assert_eq!(effective_wardrobe_role(ROLE_ANY, MODEL_PRIMARY), ROLE_PRIMARY);
        assert_eq!(effective_wardrobe_role(ROLE_SECONDARY, NPC_MODEL), ROLE_SECONDARY);
        assert_eq!(effective_wardrobe_role_in_session(true, ROLE_ANY, MODEL_PRIMARY), ROLE_ANY);
        assert_eq!(effective_wardrobe_role_in_session(true, ROLE_PRIMARY, NPC_MODEL), ROLE_PRIMARY);
        assert_eq!(effective_wardrobe_role_in_session(true, ROLE_SECONDARY, NPC_MODEL), ROLE_SECONDARY);
    }

    #[test]
    fn local_restore_job_respects_opt_in_aborts_on_preview_and_caps_honestly() {
        let mut store = WardrobeStore::default();
        let key = WardrobeKey::new("test", ROLE_SECONDARY, MODEL_SECONDARY);
        let items: Vec<Item> = (1..=26u32).map(|i| (i * 100, RED)).collect();
        store.save_explicit(safe_ctx(MODEL_SECONDARY), key.clone(), &items).unwrap();

        let ped: Entity = [0x101, 0];
        let mut job = LocalRestoreJob::default();
        // Auto-restore is OFF by default -> never starts automatically!
        assert!(!job.maybe_begin_auto(ped, safe_ctx(MODEL_SECONDARY), &store, &key));
        assert!(!job.is_active());

        // Turn opt-in auto-restore ON -> triggers once for this ped, never loops.
        store.auto_restore = true;
        assert!(job.maybe_begin_auto(ped, safe_ctx(MODEL_SECONDARY), &store, &key));
        assert!(job.is_active());
        assert_eq!(
            job.step(ped, safe_ctx(MODEL_SECONDARY), 100.0),
            LocalRestoreStep::NeedPlan { model: MODEL_SECONDARY, hash: store.get(&key).unwrap().hash }
        );
        let plan = job.plan(&[], 1, 100.0, |_| ItemKind::DrawableWithPalette);
        assert_eq!((plan.to_apply, plan.over_budget), (22, 4), "never exceeds 23/24 layer budget");

        // Opening a shop preview mid-restore immediately aborts!
        assert_eq!(
            job.step(ped, WardrobeContext { gameplay_cam_raw: false, ..safe_ctx(MODEL_SECONDARY) }, 110.0),
            LocalRestoreStep::Aborted(GateDenial::PreviewOrMenuActive)
        );
        assert!(!job.is_active());
        // Does NOT auto-retrigger for the same (ped, model) after aborting unless explicit restore or ped changes.
        assert!(!job.maybe_begin_auto(ped, safe_ctx(MODEL_SECONDARY), &store, &key));

        // Explicit restore on new ped works and reports honest CappedIncomplete at 23/24.
        let ped2: Entity = [0x202, 0];
        job.begin(ped2, safe_ctx(MODEL_SECONDARY), store.get(&key).unwrap()).unwrap();
        let _ = job.plan(&[], 1, 500.0, |_| ItemKind::DrawableWithPalette);
        let (_, o1) = job.verified(&items[..22], 23, 2_000.0);
        assert!(matches!(o1, VerifyOutcome::CappedRecheckScheduled { .. }));
        assert!(job.is_active());
        let (_, o2) = job.verified(&items[..22], 23, 4_500.0);
        assert!(matches!(o2, VerifyOutcome::CappedIncomplete { present: 22, wanted: 26, layers: 23, .. }));
        assert!(!o2.is_verified());
        assert!(!job.is_active());
    }

    #[test]
    fn background_writer_performs_atomic_off_thread_writes_without_leaving_temp_files() {
        let dir = std::env::temp_dir().join(format!("larp-wardrobe-test-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        fs::create_dir_all(&dir).unwrap();
        let path = dir.join("larp-coop-wardrobe.txt");

        let mut store = WardrobeStore::default();
        let key = WardrobeKey::new("qa", ROLE_PRIMARY, MODEL_PRIMARY);
        store.save_explicit(safe_ctx(MODEL_PRIMARY), key.clone(), &[(0xabc0_0001, RED)]).unwrap();

        let mut writer = WardrobeWriter::spawn(path.clone());
        assert!(writer.try_enqueue(store.serialize()));
        // Second save coalesces cleanly on background thread.
        store.auto_restore = true;
        store.save_explicit(safe_ctx(MODEL_PRIMARY), key, &[(0xabc0_0001, RED), (0xabc0_0002, WHITE)]).unwrap();
        assert!(writer.try_enqueue(store.serialize()));
        writer.shutdown();

        assert!(writer.completed_writes() >= 1);
        assert!(writer.take_last_error().is_none());

        let (loaded, rejected) = WardrobeStore::load_file(&path).unwrap();
        assert_eq!(rejected, 0);
        assert_eq!(loaded, store);

        // Verify zero leftover `.tmp` files in directory.
        let entries: Vec<String> = fs::read_dir(&dir)
            .unwrap()
            .filter_map(|e| e.ok().and_then(|x| x.file_name().into_string().ok()))
            .collect();
        assert_eq!(entries, vec!["larp-coop-wardrobe.txt"]);
        let _ = fs::remove_dir_all(&dir);
    }
}
