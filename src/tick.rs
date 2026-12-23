use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use crate::config::{log_line, MOD_RECOIL_SPREAD, MOD_RETICLE_SHAKE, MOD_SCREEN_SHAKE};
use crate::hooks::reset_fov_baseline;
use crate::memory::{
    is_readable_range, is_writable_range, monotonic_us, read_raw, write_raw,
};

// Verified GTA6 1.0.2.1 / LMB RVAs & offsets (same build as Menyoo DX12 v4.3.2)
const LOCAL_PLAYER_PED_RVA: u64 = 0x0AB5_6E38;
const CURRENT_VEHICLE_RVA: u64 = 0x0AB7_60C8;
const PED_ENTITY_ID_OFF: u64 = 0x9C;
const FN_GET_PED_WEAPON_MGR_RVA: u64 = 0x051C_ADA0;
const FN_GET_CURRENT_WEAPON_RVA: u64 = 0x0509_75B0;
const WEP_MGR_ACTIVE_SLOT_OFF: u64 = 0x1410;
const WEP_ITEM_INFO_OFF: u64 = 0x28;
const ITEM_INFO_WEP_PTR_OFF: u64 = 0x28;
const WEP_HOLDER_INFO_OFF: u64 = 0x10;
const WEP_HOLDER_WEAPON_HASH_OFF: u64 = 0x20;
const WEP_HASH_UNARMED: u32 = 0xA271_9263;

const WEP_INFO_WEAPON_TYPE_OFF: u64 = 0x28;
const NO_RECOIL_WEAPON_TYPE_FIREARM: u32 = 2;
const WEP_INFO_ACC_RECORD_PTR_OFF: u64 = 0x68;
const WEP_INFO_WEAPON_HASH_OFF: u64 = 0x90;
const ACC_RECORD_WEAPON_HASH_OFF: u64 = 0x20;
const ACC_RECORD_FIELD_OFFS: [u64; 3] = [0x24, 0x4C, 0x50]; // spread, base inaccuracy, recoil inaccuracy

const WEP_INFO_CAMERA_FOV_OFF: u64 = 0x228;
const WEP_INFO_CAMERA_MIN_TIME_OFF: u64 = 0x234;
const WEP_INFO_CAMERA_AMPLITUDE_OFF: u64 = 0x238;
const WEP_INFO_SHAKE_HASH_OFFS: [u64; 2] = [0x22C, 0x230];
const CWEAPON_AMMO_HOLDER_OFF: u64 = 0x18;
const AMMO_HOLDER_RECORD_PTR_OFF: u64 = 0x10;
const AMMO_RECORD_ID_OFF: u64 = 0x10;
const AMMO_RECORD_SHAKE_HASH_OFF: u64 = 0x94;
const MODEL_INFO_VEH_TYPE_OFF: u64 = 0x1DC;

#[derive(Default)]
struct WeaponCache {
    cur_wep: u64,
    wep_holder: u64,
    wep_info: u64,
    holder_hash: u32,
    acc_ptr_raw: u64,
    acc_rec: Option<usize>,
    acc_writable: bool,
    cam_valid: bool,
    ammo_holder: u64,
    ammo_holder_ok: bool,
    ammo_rec: u64,
    ammo_rec_ok: bool,
}

struct Backup {
    acc_floats: Vec<(usize, f32)>,
    shake_hashes: Vec<(usize, u32)>,
    last_logged_wep: u64,
    last_logged_hash: u32,
    ped_global_ok: bool,
    veh_global_ok: bool,
    cached_ped: u64,
    cached_ent_id: u32,
    cache: Option<WeaponCache>,
    // Negative cache for non-firearm / unresolved active weapon, avoids per-frame VirtualQuery.
    neg_cur_wep: u64,
    neg_wep_holder: u64,
    neg_hash: u32,
    neg_retry_at_us: u64,
    // Validate vehicle/model info once per vehicle pointer instead of every frame.
    veh_ptr: u64,
    veh_aircraft: bool,
}

static BACKUP: Mutex<Backup> = Mutex::new(Backup {
    acc_floats: Vec::new(),
    shake_hashes: Vec::new(),
    last_logged_wep: 0,
    last_logged_hash: 0,
    ped_global_ok: false,
    veh_global_ok: false,
    cached_ped: 0,
    cached_ent_id: 0,
    cache: None,
    neg_cur_wep: 0,
    neg_wep_holder: 0,
    neg_hash: 0,
    neg_retry_at_us: 0,
    veh_ptr: 0,
    veh_aircraft: false,
});

static TICK_DIAG_FAIL_ONCE: AtomicU64 = AtomicU64::new(0);
static TICK_DIAG_SUM_US: AtomicU64 = AtomicU64::new(0);
static TICK_DIAG_COUNT: AtomicU64 = AtomicU64::new(0);
static TICK_GAME_BASE: AtomicU64 = AtomicU64::new(0);
static TICK_LAST_US: AtomicU64 = AtomicU64::new(0);
static TICK_IN_PROGRESS: AtomicBool = AtomicBool::new(false);
static TOAST_NOTIFIED: AtomicBool = AtomicBool::new(false);

/// Called from the HUD reticle update hook when the loading splash starts; the
/// menu thread then pops the startup hint once the world has finished loading.
pub fn note_gameplay_ready() {
    if TOAST_NOTIFIED
        .compare_exchange(false, true, Ordering::AcqRel, Ordering::Relaxed)
        .is_ok()
    {
        crate::menu::request_startup_toast();
    }
}

#[inline]
fn read_u64_raw(addr: u64) -> u64 {
    unsafe { read_raw::<u64>(addr as usize) }
}

#[inline]
fn read_u32_raw(addr: u64) -> u32 {
    unsafe { read_raw::<u32>(addr as usize) }
}

#[inline]
fn read_f32_raw(addr: u64) -> f32 {
    unsafe { read_raw::<f32>(addr as usize) }
}

fn read_acc_record(wep_holder: u64, wep_info: u64) -> Option<(usize, [f32; 3])> {
    if !is_readable_range(wep_info as usize, 0x240) {
        return None;
    }
    let wep_hash = read_u32_raw(wep_info + WEP_INFO_WEAPON_HASH_OFF);
    if wep_hash == 0 {
        return None;
    }
    let rec = read_u64_raw(wep_holder + WEP_INFO_ACC_RECORD_PTR_OFF);
    if rec <= 0x10000 || (rec & 7) != 0 {
        return None;
    }
    if !is_readable_range(rec as usize, 0x54) {
        return None;
    }
    if read_u32_raw(rec + ACC_RECORD_WEAPON_HASH_OFF) != wep_hash {
        return None;
    }
    let spread = read_f32_raw(rec + ACC_RECORD_FIELD_OFFS[0]);
    let base_inacc = read_f32_raw(rec + ACC_RECORD_FIELD_OFFS[1]);
    let recoil = read_f32_raw(rec + ACC_RECORD_FIELD_OFFS[2]);
    if !spread.is_finite() || !(0.0..=100.0).contains(&spread) {
        return None;
    }
    if !base_inacc.is_finite() || !(-1.0..=10.0).contains(&base_inacc) {
        return None;
    }
    if !recoil.is_finite() || !(-1.0..=10.0).contains(&recoil) {
        return None;
    }
    for v in [spread, base_inacc, recoil] {
        if v != 0.0 && v.abs() < 1e-4 {
            return None;
        }
    }
    Some((rec as usize, [spread, base_inacc, recoil]))
}

fn camera_block_valid(wep_info: u64) -> bool {
    if !is_readable_range((wep_info + WEP_INFO_CAMERA_FOV_OFF) as usize, 0x14) {
        return false;
    }
    let fov = read_f32_raw(wep_info + WEP_INFO_CAMERA_FOV_OFF);
    let min_time = read_u32_raw(wep_info + WEP_INFO_CAMERA_MIN_TIME_OFF);
    let amp = read_f32_raw(wep_info + WEP_INFO_CAMERA_AMPLITUDE_OFF);
    fov.is_finite()
        && (1.0..=179.0).contains(&fov)
        && min_time <= 0x927C0
        && amp.is_finite()
        && (-10.0..=100.0).contains(&amp)
}

fn refresh_acc_cache(c: &mut WeaponCache) {
    // wep_holder was validated for 0x78 bytes when the cache was built.
    let raw = read_u64_raw(c.wep_holder + WEP_INFO_ACC_RECORD_PTR_OFF);
    c.acc_ptr_raw = raw;
    c.acc_rec = None;
    c.acc_writable = false;
    if raw <= 0x10000 || (raw & 7) != 0 {
        return;
    }
    if let Some((rec, _)) = read_acc_record(c.wep_holder, c.wep_info) {
        c.acc_rec = Some(rec);
        c.acc_writable = is_writable_range(rec + ACC_RECORD_FIELD_OFFS[0] as usize, 0x30);
    }
}

fn validate_ammo_record(c: &mut WeaponCache) {
    c.ammo_rec = 0;
    c.ammo_rec_ok = false;
    if !c.ammo_holder_ok || c.ammo_holder <= 0x10000 {
        return;
    }
    let rec = read_u64_raw(c.ammo_holder + AMMO_HOLDER_RECORD_PTR_OFF);
    c.ammo_rec = rec;
    if rec <= 0x10000 || (rec & 7) != 0 {
        return;
    }
    let id_addr = (rec + AMMO_RECORD_ID_OFF) as usize;
    let hash_addr = (rec + AMMO_RECORD_SHAKE_HASH_OFF) as usize;
    if !is_readable_range(id_addr, 4) || read_u32_raw(rec + AMMO_RECORD_ID_OFF) == 0 {
        return;
    }
    if !is_writable_range(hash_addr, 4) {
        return;
    }
    c.ammo_rec_ok = true;
}

fn refresh_ammo_cache(c: &mut WeaponCache) {
    c.ammo_holder = 0;
    c.ammo_holder_ok = false;
    c.ammo_rec = 0;
    c.ammo_rec_ok = false;
    if !is_readable_range(c.cur_wep as usize, 0x30) {
        return;
    }
    // cur_wep was validated for 0x30 bytes when the cache was built.
    let holder = read_u64_raw(c.cur_wep + CWEAPON_AMMO_HOLDER_OFF);
    if holder <= 0x10000 || (holder & 7) != 0 {
        return;
    }
    if !is_readable_range((holder + AMMO_HOLDER_RECORD_PTR_OFF) as usize, 8) {
        return;
    }
    c.ammo_holder = holder;
    c.ammo_holder_ok = true;
    validate_ammo_record(c);
}

#[inline]
fn clear_weapon_neg_cache(bk: &mut Backup) {
    bk.neg_cur_wep = 0;
    bk.neg_wep_holder = 0;
    bk.neg_hash = 0;
    bk.neg_retry_at_us = 0;
}

#[inline]
fn set_weapon_neg_cache(bk: &mut Backup, cur_wep: u64, wep_holder: u64, hash: u32) {
    bk.neg_cur_wep = cur_wep;
    bk.neg_wep_holder = wep_holder;
    bk.neg_hash = hash;
    bk.neg_retry_at_us = if wep_holder == 0 {
        monotonic_us().saturating_add(300_000)
    } else {
        0
    };
}

/// Resolves and caches the active weapon chain. VirtualQuery is only used when the
/// active CWeapon / ped / accuracy / ammo pointers actually change, never per tick.
/// Non-firearm / unresolved weapons are negatively cached so unarmed states do not
/// run per-frame range validation.
fn ensure_weapon_cache(bk: &mut Backup, base: u64) -> bool {
    if !bk.ped_global_ok {
        if !is_readable_range((base + LOCAL_PLAYER_PED_RVA) as usize, 8) {
            return false;
        }
        bk.ped_global_ok = true;
    }
    let ped = read_u64_raw(base + LOCAL_PLAYER_PED_RVA);
    if ped <= 0x10000 {
        bk.cache = None;
        bk.cached_ped = 0;
        clear_weapon_neg_cache(bk);
        return false;
    }
    if bk.cached_ped != ped {
        if !is_readable_range((ped + PED_ENTITY_ID_OFF) as usize, 4) {
            bk.cache = None;
            bk.cached_ped = 0;
            clear_weapon_neg_cache(bk);
            return false;
        }
        bk.cached_ped = ped;
        bk.cached_ent_id = read_u32_raw(ped + PED_ENTITY_ID_OFF);
        bk.cache = None;
        clear_weapon_neg_cache(bk);
    }
    let ent_id = bk.cached_ent_id;
    if ent_id == 0 {
        bk.cache = None;
        return false;
    }
    let get_mgr: extern "system" fn(u32) -> u64 =
        unsafe { std::mem::transmute((base + FN_GET_PED_WEAPON_MGR_RVA) as usize) };
    let mgr = get_mgr(ent_id);
    if mgr < 0x10000 {
        bk.cache = None;
        return false;
    }
    let get_cur: extern "system" fn(u64, u32) -> u64 =
        unsafe { std::mem::transmute((base + FN_GET_CURRENT_WEAPON_RVA) as usize) };
    let cur_wep = get_cur(mgr + WEP_MGR_ACTIVE_SLOT_OFF, 0);
    if cur_wep <= 0x10000 || (cur_wep & 7) != 0 {
        bk.cache = None;
        clear_weapon_neg_cache(bk);
        return false;
    }

    // Fast negative path: same non-firearm CWeapon pointer. If the holder hash is
    // still unchanged, skip all range validation this tick.
    if bk.neg_cur_wep == cur_wep {
        if bk.neg_wep_holder != 0 {
            let h = read_u32_raw(bk.neg_wep_holder + WEP_HOLDER_WEAPON_HASH_OFF);
            if h == bk.neg_hash {
                return false;
            }
        } else if monotonic_us() < bk.neg_retry_at_us {
            return false;
        }
        clear_weapon_neg_cache(bk);
    }

    if let Some(c) = bk.cache.as_ref() {
        if c.cur_wep == cur_wep {
            // Fast integrity check using already-validated pointers.
            let h1 = read_u32_raw(c.wep_holder + WEP_HOLDER_WEAPON_HASH_OFF);
            let h2 = read_u32_raw(c.wep_info + 8);
            if h1 == c.holder_hash && h2 == c.holder_hash {
                return true;
            }
        }
    }

    bk.cache = None;
    // Build a new validated cache (runs once per weapon switch).
    if !is_readable_range(cur_wep as usize, 0x30) {
        set_weapon_neg_cache(bk, cur_wep, 0, 0);
        return false;
    }
    let item_info = read_u64_raw(cur_wep + WEP_ITEM_INFO_OFF);
    if item_info <= 0x10000 || (item_info & 7) != 0 {
        set_weapon_neg_cache(bk, cur_wep, 0, 0);
        return false;
    }
    if !is_readable_range((item_info + ITEM_INFO_WEP_PTR_OFF) as usize, 8) {
        set_weapon_neg_cache(bk, cur_wep, 0, 0);
        return false;
    }
    let wep_holder = read_u64_raw(item_info + ITEM_INFO_WEP_PTR_OFF);
    if wep_holder <= 0x10000 || (wep_holder & 7) != 0 {
        set_weapon_neg_cache(bk, cur_wep, 0, 0);
        return false;
    }
    if !is_readable_range(wep_holder as usize, 0x78) {
        set_weapon_neg_cache(bk, cur_wep, 0, 0);
        return false;
    }
    let holder_hash = read_u32_raw(wep_holder + WEP_HOLDER_WEAPON_HASH_OFF);
    if holder_hash == 0 || holder_hash == WEP_HASH_UNARMED {
        set_weapon_neg_cache(bk, cur_wep, wep_holder, holder_hash);
        return false;
    }
    let wep_info = read_u64_raw(wep_holder + WEP_HOLDER_INFO_OFF);
    if wep_info <= 0x10000 || (wep_info & 7) != 0 {
        set_weapon_neg_cache(bk, cur_wep, wep_holder, holder_hash);
        return false;
    }
    if !is_readable_range(wep_info as usize, 0x240) {
        set_weapon_neg_cache(bk, cur_wep, wep_holder, holder_hash);
        return false;
    }
    if read_u32_raw(wep_info + 8) != holder_hash {
        set_weapon_neg_cache(bk, cur_wep, wep_holder, holder_hash);
        return false;
    }
    if read_u32_raw(wep_info + WEP_INFO_WEAPON_TYPE_OFF) != NO_RECOIL_WEAPON_TYPE_FIREARM {
        set_weapon_neg_cache(bk, cur_wep, wep_holder, holder_hash);
        return false;
    }
    clear_weapon_neg_cache(bk);
    let mut c = WeaponCache {
        cur_wep,
        wep_holder,
        wep_info,
        holder_hash,
        ..Default::default()
    };
    refresh_acc_cache(&mut c);
    refresh_ammo_cache(&mut c);
    c.cam_valid = camera_block_valid(wep_info);
    bk.cache = Some(c);
    true
}

fn refresh_dynamic_caches(c: &mut WeaponCache) {
    // Re-read the two dynamic pointers cheaply; revalidate only when they change.
    let acc_raw = read_u64_raw(c.wep_holder + WEP_INFO_ACC_RECORD_PTR_OFF);
    if acc_raw != c.acc_ptr_raw {
        refresh_acc_cache(c);
    }
    let holder = read_u64_raw(c.cur_wep + CWEAPON_AMMO_HOLDER_OFF);
    if holder != c.ammo_holder {
        refresh_ammo_cache(c);
    } else if c.ammo_holder_ok {
        let rec = read_u64_raw(c.ammo_holder + AMMO_HOLDER_RECORD_PTR_OFF);
        if rec != c.ammo_rec {
            validate_ammo_record(c);
        }
    }
}

fn restore_acc_floats(bk: &mut Backup) {
    for (addr, orig_val) in bk.acc_floats.drain(..) {
        if addr > 0x10000 && is_writable_range(addr, 4) {
            unsafe { write_raw::<f32>(addr, orig_val) };
        }
    }
}

fn restore_shake_hashes(bk: &mut Backup) {
    for (addr, orig_hash) in bk.shake_hashes.drain(..) {
        if addr > 0x10000 && is_writable_range(addr, 4) {
            unsafe { write_raw::<u32>(addr, orig_hash) };
        }
    }
}

fn apply_accuracy_zero_bk(bk: &mut Backup) {
    let Some((rec, wep_info, wep_holder)) = bk.cache.as_ref().and_then(|c| {
        if c.acc_writable {
            c.acc_rec.map(|r| (r, c.wep_info, c.wep_holder))
        } else {
            None
        }
    }) else {
        return;
    };
    let wep_hash = read_u32_raw(wep_info + WEP_INFO_WEAPON_HASH_OFF);
    if wep_hash == 0 || read_u32_raw((rec + ACC_RECORD_WEAPON_HASH_OFF as usize) as u64) != wep_hash
    {
        // Stale cache: force a full re-resolve on the next tick.
        let _ = wep_holder;
        bk.cache = None;
        return;
    }
    let mut vals = [0f32; 3];
    for (i, &off) in ACC_RECORD_FIELD_OFFS.iter().enumerate() {
        vals[i] = read_f32_raw((rec + off as usize) as u64);
    }
    for (i, &off) in ACC_RECORD_FIELD_OFFS.iter().enumerate() {
        let addr = rec + off as usize;
        let orig = vals[i];
        if orig != 0.0
            && bk.acc_floats.len() < 256
            && !bk.acc_floats.iter().any(|&(a, _)| a == addr)
        {
            bk.acc_floats.push((addr, orig));
        }
        unsafe { write_raw::<f32>(addr, 0.0) };
    }
}

fn apply_shake_hash_zero_bk(bk: &mut Backup) {
    let Some(c) = bk.cache.as_ref() else {
        return;
    };
    if !c.cam_valid {
        return;
    }
    let wep_info = c.wep_info;
    let mut wep_hashes = [0u32; 2];
    for (i, &off) in WEP_INFO_SHAKE_HASH_OFFS.iter().enumerate() {
        wep_hashes[i] = read_u32_raw(wep_info + off);
    }
    for (i, &off) in WEP_INFO_SHAKE_HASH_OFFS.iter().enumerate() {
        let h = wep_hashes[i];
        if h != 0 {
            let addr = (wep_info + off) as usize;
            if bk.shake_hashes.len() < 256 && !bk.shake_hashes.iter().any(|&(a, _)| a == addr) {
                bk.shake_hashes.push((addr, h));
            }
            unsafe { write_raw::<u32>(addr, 0) };
        }
    }
    if !c.ammo_rec_ok || c.ammo_rec == 0 {
        return;
    }
    let addr = (c.ammo_rec + AMMO_RECORD_SHAKE_HASH_OFF) as usize;
    let h = unsafe { read_raw::<u32>(addr) };
    if h != 0 {
        if bk.shake_hashes.len() < 256 && !bk.shake_hashes.iter().any(|&(a, _)| a == addr) {
            bk.shake_hashes.push((addr, h));
        }
        unsafe { write_raw::<u32>(addr, 0) };
    }
}

fn in_aircraft(bk: &mut Backup, base: u64) -> bool {
    if !bk.veh_global_ok {
        if !is_readable_range((base + CURRENT_VEHICLE_RVA) as usize, 8) {
            return false;
        }
        bk.veh_global_ok = true;
    }
    let veh = read_u64_raw(base + CURRENT_VEHICLE_RVA);
    if veh <= 0x10000 {
        bk.veh_ptr = 0;
        bk.veh_aircraft = false;
        return false;
    }
    if veh != bk.veh_ptr {
        bk.veh_ptr = veh;
        bk.veh_aircraft = false;
        if is_readable_range((veh + 0x20) as usize, 8) {
            let mi = read_u64_raw(veh + 0x20);
            if mi > 0x10000 && is_readable_range((mi + MODEL_INFO_VEH_TYPE_OFF) as usize, 1) {
                let vt = unsafe { read_raw::<u8>((mi + MODEL_INFO_VEH_TYPE_OFF) as usize) };
                bk.veh_aircraft = matches!(vt, 1 | 5 | 6);
            }
        }
    }
    bk.veh_aircraft
}

pub fn apply_tick(base: u64) {
    let accurate_on = MOD_RECOIL_SPREAD.load(Ordering::Relaxed);
    let screen_on = MOD_SCREEN_SHAKE.load(Ordering::Relaxed);
    let any_on = accurate_on
        || screen_on
        || MOD_RETICLE_SHAKE.load(Ordering::Relaxed);

    let mut bk = match BACKUP.try_lock() {
        Ok(g) => g,
        Err(_) => return,
    };

    // Cleanly restore each module's snapshotted floats/hashes as soon as it is toggled OFF.
    if !accurate_on && !bk.acc_floats.is_empty() {
        restore_acc_floats(&mut bk);
    }
    if !screen_on && !bk.shake_hashes.is_empty() {
        restore_shake_hashes(&mut bk);
    }
    if !screen_on {
        reset_fov_baseline();
    }

    if !accurate_on && !screen_on {
        return;
    }

    if !ensure_weapon_cache(&mut bk, base) {
        if any_on && TICK_DIAG_FAIL_ONCE.swap(1, Ordering::Relaxed) == 0 {
            log_line("tick: active weapon resolve_failed (normal while unarmed/menu/transition)");
        }
        return;
    }
    TICK_DIAG_FAIL_ONCE.store(0, Ordering::Relaxed);
    if let Some(c) = bk.cache.as_mut() {
        refresh_dynamic_caches(c);
    }

    let (wep_info, holder_hash) = {
        let c = bk.cache.as_ref().unwrap();
        (c.wep_info, c.holder_hash)
    };
    if bk.last_logged_wep != wep_info || bk.last_logged_hash != holder_hash {
        bk.last_logged_wep = wep_info;
        bk.last_logged_hash = holder_hash;
        let c = bk.cache.as_ref().unwrap();
        let acc_ok = c.acc_rec.is_some();
        let cam_ok = c.cam_valid;
        log_line(&format!(
            "tick: weapon wep_info={wep_info:#x} hash={holder_hash:#x} acc_ok={acc_ok} cam_ok={cam_ok}"
        ));
    }

    if accurate_on {
        apply_accuracy_zero_bk(&mut bk);
    }
    if screen_on && !in_aircraft(&mut bk, base) {
        apply_shake_hash_zero_bk(&mut bk);
    }
}

pub fn set_game_base(base: u64) {
    TICK_GAME_BASE.store(base, Ordering::Release);
}

/// Called from game-thread hooks (reticle update / camera snapshot). Never calls
/// game script getters from a foreign background thread.
pub fn maybe_game_tick(min_interval_us: u64) {
    let base = TICK_GAME_BASE.load(Ordering::Acquire);
    if base <= 0x10000 {
        return;
    }
    let now = monotonic_us();
    let last = TICK_LAST_US.load(Ordering::Relaxed);
    if now.saturating_sub(last) < min_interval_us {
        return;
    }
    if TICK_IN_PROGRESS.swap(true, Ordering::AcqRel) {
        return;
    }
    let t0 = monotonic_us();
    apply_tick(base);
    let dt = monotonic_us().saturating_sub(t0);
    let sum = TICK_DIAG_SUM_US.fetch_add(dt, Ordering::Relaxed) + dt;
    let cnt = TICK_DIAG_COUNT.fetch_add(1, Ordering::Relaxed) + 1;
    if cnt >= 120 {
        log_line(&format!("tick perf: avg={}us calls={}", sum / cnt, cnt));
        TICK_DIAG_SUM_US.store(0, Ordering::Relaxed);
        TICK_DIAG_COUNT.store(0, Ordering::Relaxed);
    }
    TICK_LAST_US.store(now, Ordering::Relaxed);
    TICK_IN_PROGRESS.store(false, Ordering::Release);
}