use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Mutex;

use windows_sys::Win32::System::Memory::{VirtualFree, MEM_RELEASE};

use crate::config::{log_line, MOD_RECOIL_SPREAD, MOD_RETICLE_SHAKE, MOD_SCREEN_SHAKE};
use crate::memory::{
    alloc_near, flush_icache, install_inline_hook_n, is_readable_range, is_writable_range,
    make_rwx, monotonic_us, read_raw, restore_protect, safe_read_bytes, safe_write_bytes,
    uninstall_inline_hook_n, write_raw, ActiveInlineHookN,
};

// ============================================================================
// Shared timing: every validated local-player shot updates LAST_SHOT_US, even
// when the merged module 1 (recoil/spread) is OFF, so modules 2 still detects firing.
// ============================================================================
pub static LAST_SHOT_US: AtomicU64 = AtomicU64::new(0);
pub static SHOT_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
// Armed by a validated shot; camera-kick suppression clears this as soon as
// the four kick fields are already near zero (or after the hard cap).
static CAM_KICK_ACTIVE: AtomicBool = AtomicBool::new(false);

// ============================================================================
// 1) Per-bullet no-spread + validated shot timestamp (`0x0253_00C2`)
// ============================================================================
const SHOT_STEP_HOOK_RVA: u64 = 0x0253_00C2;
const SHOT_STEP_RETURN_RVA: u64 = 0x0253_00C8;
const SHOT_STEP_ORIG_BYTES: [u8; 6] = [0x48, 0x89, 0xF9, 0x48, 0x89, 0xF2];
const SHOT_RECORD_SHOOTER_OFF: usize = 0x50;
const SHOT_RECORD_UNSPREAD_OFF: usize = 0x140;
const SHOT_RECORD_SPREAD_OFF: usize = 0x150;

static SHOT_LOCAL_PED_PTR_ADDR: AtomicU64 = AtomicU64::new(0);
static SHOT_PED_ADDR_OK: AtomicU64 = AtomicU64::new(0);
static SHOT_NOSPREAD_HOOK: Mutex<Option<(usize, usize)>> = Mutex::new(None);

extern "system" fn shot_nospread_callback(shot_ctx: u64, shot_record: u64) {
    let ped_ptr_addr = SHOT_LOCAL_PED_PTR_ADDR.load(Ordering::Relaxed);
    if ped_ptr_addr < 0x10000 {
        return;
    }
    if SHOT_PED_ADDR_OK.load(Ordering::Relaxed) != ped_ptr_addr {
        if !is_readable_range(ped_ptr_addr as usize, 8) {
            return;
        }
        SHOT_PED_ADDR_OK.store(ped_ptr_addr, Ordering::Relaxed);
    }
    let local_ped = unsafe { read_raw::<u64>(ped_ptr_addr as usize) };
    if local_ped < 0x10000 {
        return;
    }
    let mut rec = shot_record;
    if rec < 0x10000 && shot_ctx >= 0x10000 {
        rec = if is_readable_range((shot_ctx + 0x48) as usize, 8) {
            unsafe { read_raw::<u64>((shot_ctx + 0x48) as usize) }
        } else {
            0
        };
    }
    if !(0x10000..=0x0000_7FFF_FFFF_F000).contains(&rec) || (rec & 0xF) != 0 {
        return;
    }
    // One range validation covers shooter (+0x50), unspread (+0x140..+0x14C) and spread (+0x150..+0x15C).
    if !is_readable_range(rec as usize, 0x160) || !is_writable_range(rec as usize + SHOT_RECORD_SPREAD_OFF, 12) {
        return;
    }
    let shooter = unsafe { read_raw::<u64>((rec as usize) + SHOT_RECORD_SHOOTER_OFF) };
    if shooter != local_ped {
        return;
    }
    // Always stamp validated local-player shots so camera/aim modules work even when
    // the bullet-spread module itself is toggled OFF.
    LAST_SHOT_US.store(monotonic_us(), Ordering::Relaxed);
    CAM_KICK_ACTIVE.store(true, Ordering::Release);

    if !MOD_RECOIL_SPREAD.load(Ordering::Relaxed) {
        return;
    }
    let mut unspread = [0f32; 3];
    for (i, v) in unspread.iter_mut().enumerate() {
        *v = unsafe { read_raw::<f32>((rec as usize) + SHOT_RECORD_UNSPREAD_OFF + i * 4) };
        if !v.is_finite() {
            return;
        }
    }
    for (i, &v) in unspread.iter().enumerate() {
        let cur = unsafe { read_raw::<f32>((rec as usize) + SHOT_RECORD_SPREAD_OFF + i * 4) };
        if cur.to_bits() != v.to_bits() {
            unsafe { write_raw::<f32>((rec as usize) + SHOT_RECORD_SPREAD_OFF + i * 4, v) };
        }
    }
}

fn write_shot_nospread_stub(dst: *mut u8, callback: usize, return_to: usize) -> bool {
    let mut code = [0u8; 55];
    code[0..6].copy_from_slice(&SHOT_STEP_ORIG_BYTES);
    code[6] = 0x50; // push rax
    code[7] = 0x51; // push rcx
    code[8] = 0x52; // push rdx
    code[9..11].copy_from_slice(&[0x41, 0x50]); // push r8
    code[11..13].copy_from_slice(&[0x41, 0x51]); // push r9
    code[13..15].copy_from_slice(&[0x41, 0x52]); // push r10
    code[15..17].copy_from_slice(&[0x41, 0x53]); // push r11
    code[17] = 0x9C; // pushfq
    code[18..22].copy_from_slice(&[0x48, 0x83, 0xEC, 0x20]); // sub rsp, 0x20
    code[22..24].copy_from_slice(&[0x48, 0xB8]); // mov rax, imm64
    code[24..32].copy_from_slice(&(callback as u64).to_le_bytes());
    code[32..34].copy_from_slice(&[0xFF, 0xD0]); // call rax
    code[34..38].copy_from_slice(&[0x48, 0x83, 0xC4, 0x20]); // add rsp, 0x20
    code[38] = 0x9D; // popfq
    code[39..41].copy_from_slice(&[0x41, 0x5B]); // pop r11
    code[41..43].copy_from_slice(&[0x41, 0x5A]); // pop r10
    code[43..45].copy_from_slice(&[0x41, 0x59]); // pop r9
    code[45..47].copy_from_slice(&[0x41, 0x58]); // pop r8
    code[47] = 0x5A; // pop rdx
    code[48] = 0x59; // pop rcx
    code[49] = 0x58; // pop rax
    code[50] = 0xE9; // jmp rel32
    let rel = (return_to as isize) - ((dst as usize as isize) + 55);
    let Ok(rel32) = i32::try_from(rel) else {
        return false;
    };
    code[51..55].copy_from_slice(&rel32.to_le_bytes());
    unsafe {
        std::ptr::copy_nonoverlapping(code.as_ptr(), dst, code.len());
    }
    flush_icache(dst, code.len());
    true
}

fn install_shot_hook(base: u64, local_player_ped_rva: u64) -> Result<(), &'static str> {
    let mut guard = SHOT_NOSPREAD_HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return Ok(());
    }
    let site = (base + SHOT_STEP_HOOK_RVA) as usize;
    let return_to = (base + SHOT_STEP_RETURN_RVA) as usize;
    let mut cur = [0u8; 6];
    if !safe_read_bytes(site, &mut cur) || cur != SHOT_STEP_ORIG_BYTES {
        return Err("target prologue bytes mismatch");
    }
    let Some(stub_mem) = alloc_near(site) else {
        return Err("alloc_near failed");
    };
    if !write_shot_nospread_stub(
        stub_mem,
        shot_nospread_callback as *const () as usize,
        return_to,
    ) {
        unsafe {
            let _ = VirtualFree(stub_mem.cast(), 0, MEM_RELEASE);
        }
        return Err("stub rel32 out of range");
    }
    let rel = (stub_mem as usize as isize) - ((site + 5) as isize);
    let Ok(rel32) = i32::try_from(rel) else {
        unsafe {
            let _ = VirtualFree(stub_mem.cast(), 0, MEM_RELEASE);
        }
        return Err("site rel32 out of range");
    };
    let mut patch = [0u8; 6];
    patch[0] = 0xE9;
    patch[1..5].copy_from_slice(&rel32.to_le_bytes());
    patch[5] = 0x90;
    let Some(old_prot) = make_rwx(site, 6) else {
        unsafe {
            let _ = VirtualFree(stub_mem.cast(), 0, MEM_RELEASE);
        }
        return Err("VirtualProtect failed");
    };
    unsafe {
        std::ptr::copy_nonoverlapping(patch.as_ptr(), site as *mut u8, 6);
    }
    restore_protect(site, 6, old_prot);
    flush_icache(site as *const u8, 6);
    SHOT_LOCAL_PED_PTR_ADDR.store(base + local_player_ped_rva, Ordering::Release);
    SHOT_HOOK_INSTALLED.store(true, Ordering::Release);
    *guard = Some((site, stub_mem as usize));
    Ok(())
}

// ============================================================================
// 2) Camera stabilization: orbit kick + sway nodes + camera-shake modifier
// ============================================================================
const RECOIL_CAM_SHAKE_APPLY_RVA: u64 = 0x0073_8060;
const RECOIL_CAM_SHAKE_MODIFIER_VT_RVA: u64 = 0x066c_8430;
const RECOIL_CAM_SHAKE_HOLD_US: u64 = 800_000;
// Camera-kick (orbit.eval) release policy: unavoidable minimum hold while the
// kick impulse is still arriving, then threshold-based release, with a hard cap.
const RECOIL_CAM_KICK_MIN_US: u64 = 200_000;
const RECOIL_CAM_KICK_MAX_US: u64 = 1_500_000;
const RECOIL_CAM_KICK_EPS: f32 = 0.002;
const RECOIL_CAM_SHAKE_PROLOGUE: [u8; 29] = [
    0x41, 0x57, 0x41, 0x56, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x50, 0xC5, 0x78, 0x29, 0x44,
    0x24, 0x40, 0xC5, 0xF8, 0x29, 0x7C, 0x24, 0x30, 0xC5, 0xF8, 0x29, 0x74, 0x24, 0x20,
];
const RECOIL_CAM_EVAL_RVA: u64 = 0x007c_6ae0;
const RECOIL_CAM_NODE_GETTER_RVA: u64 = 0x002d_65d0;
const RECOIL_CAM_ORBIT_VT_RVA: u64 = 0x065b_8c00;
const RECOIL_CAM_SWAY_NODE_VT_RVA: u64 = 0x065c_27b0;
const RECOIL_CAM_EVAL_ORBIT_ARG_OFF: u64 = 0x518;
const RECOIL_CAM_SWAY_NODE_BINDING_OFFS: [u64; 2] = [0x198, 0x338];
const RECOIL_CAM_KICK_CLEAR_OFFS: [u64; 4] = [0x390, 0x528, 0x50, 0x1f0];
const RECOIL_CAM_EVAL_PROLOGUE: [u8; 14] = [
    0x56, 0x48, 0x83, 0xEC, 0x20, 0x48, 0x89, 0xCE, 0x48, 0x83, 0xC1, 0x18, 0x31, 0xD2,
];
const RECOIL_CAM_NODE_GETTER_PROLOGUE: [u8; 19] = [
    0x41, 0x57, 0x41, 0x56, 0x41, 0x54, 0x56, 0x57, 0x53, 0x48, 0x83, 0xEC, 0x48, 0xC5, 0xF8,
    0x29, 0x74, 0x24, 0x30,
];

static RECOIL_CAM_EVAL_HOOK: Mutex<Option<ActiveInlineHookN<14>>> = Mutex::new(None);
static RECOIL_CAM_NODE_HOOK: Mutex<Option<ActiveInlineHookN<19>>> = Mutex::new(None);
static RECOIL_CAM_SHAKE_HOOK: Mutex<Option<ActiveInlineHookN<29>>> = Mutex::new(None);
static RECOIL_CAM_EVAL_TRAMP: AtomicU64 = AtomicU64::new(0);
static RECOIL_CAM_NODE_TRAMP: AtomicU64 = AtomicU64::new(0);
static RECOIL_CAM_SHAKE_TRAMP: AtomicU64 = AtomicU64::new(0);
static RECOIL_CAM_BASE: AtomicU64 = AtomicU64::new(0);
static RECOIL_CAM_ORBIT: AtomicU64 = AtomicU64::new(0);

// Minimal vehicle/turret guard: skip camera and aim stabilizers while the local
// player is in a vehicle, so mounted-gun camera rotation is not altered.
const CURRENT_VEHICLE_RVA: u64 = 0x0AB7_60C8;
static VEHICLE_GLOBAL_BASE_OK: AtomicU64 = AtomicU64::new(0);
static VEHICLE_SKIP_LOGGED: AtomicBool = AtomicBool::new(false);

#[inline]
fn in_vehicle() -> bool {
    let base = RECOIL_CAM_BASE.load(Ordering::Relaxed);
    if base <= 0x10000 {
        return false;
    }
    let addr = base.wrapping_add(CURRENT_VEHICLE_RVA) as usize;
    if VEHICLE_GLOBAL_BASE_OK.load(Ordering::Relaxed) != base {
        if !is_readable_range(addr, 8) {
            return false;
        }
        VEHICLE_GLOBAL_BASE_OK.store(base, Ordering::Relaxed);
    }
    let veh = unsafe { read_raw::<u64>(addr) };
    veh > 0x10000
}

#[inline]
fn recoil_cam_orbit_from_eval_arg(rcx: u64) -> u64 {
    let base = RECOIL_CAM_BASE.load(Ordering::Relaxed);
    if base <= 0x10000 || rcx <= RECOIL_CAM_EVAL_ORBIT_ARG_OFF {
        return 0;
    }
    let cand = rcx.wrapping_sub(RECOIL_CAM_EVAL_ORBIT_ARG_OFF);
    // Fast path: once the orbit object is known, no VirtualQuery is needed per call.
    if RECOIL_CAM_ORBIT.load(Ordering::Acquire) == cand {
        return cand;
    }
    if !is_readable_range(cand as usize, 8) {
        return 0;
    }
    if unsafe { read_raw::<u64>(cand as usize) } == base.wrapping_add(RECOIL_CAM_ORBIT_VT_RVA) {
        cand
    } else {
        0
    }
}

#[inline]
fn firing_within(hold_us: u64) -> bool {
    let last_shot = LAST_SHOT_US.load(Ordering::Relaxed);
    last_shot != 0 && monotonic_us().saturating_sub(last_shot) <= hold_us
}

static CAM_SHAKE_THIS_OK: AtomicU64 = AtomicU64::new(0);
static CAM_SHAKE_STATE_OK: AtomicU64 = AtomicU64::new(0);

extern "system" fn recoil_cam_shake_apply_detour(this: u64, dt: f32, state: u64) -> bool {
    let tramp = RECOIL_CAM_SHAKE_TRAMP.load(Ordering::Acquire);
    if tramp == 0 {
        return false;
    }
    let orig: extern "system" fn(u64, f32, u64) -> bool = unsafe { std::mem::transmute(tramp as usize) };
    let mut backup = [0u8; 0xa8];
    let mut backed_up = false;
    // Cheap gate first: outside the firing window this detour does zero memory access.
    if MOD_SCREEN_SHAKE.load(Ordering::Relaxed)
        && !in_vehicle()
        && firing_within(RECOIL_CAM_SHAKE_HOLD_US)
    {
        let base = RECOIL_CAM_BASE.load(Ordering::Relaxed);
        if base > 0x10000 && this > 0x10000 && state > 0x10000 {
            let this_ok = if CAM_SHAKE_THIS_OK.load(Ordering::Relaxed) == this {
                true
            } else if is_readable_range(this as usize, 8)
                && unsafe { read_raw::<u64>(this as usize) }
                    == base.wrapping_add(RECOIL_CAM_SHAKE_MODIFIER_VT_RVA)
            {
                CAM_SHAKE_THIS_OK.store(this, Ordering::Relaxed);
                true
            } else {
                false
            };
            if this_ok {
                if CAM_SHAKE_STATE_OK.load(Ordering::Relaxed) != state {
                    let ok = is_readable_range(state as usize, 0xa8)
                        && is_writable_range(state as usize, 0xa8);
                    CAM_SHAKE_STATE_OK.store(if ok { state } else { 0 }, Ordering::Relaxed);
                }
                if CAM_SHAKE_STATE_OK.load(Ordering::Relaxed) == state {
                    unsafe {
                        std::ptr::copy_nonoverlapping(
                            state as *const u8,
                            backup.as_mut_ptr(),
                            backup.len(),
                        );
                    }
                    backed_up = true;
                }
            }
        }
    }
    let ret = orig(this, dt, state);
    if backed_up {
        unsafe {
            std::ptr::copy_nonoverlapping(backup.as_ptr(), state as *mut u8, backup.len());
        }
    }
    ret
}

static CAM_EVAL_ORBIT_OK: AtomicU64 = AtomicU64::new(0);
static CAM_SWAY_NODE_A: AtomicU64 = AtomicU64::new(0);
static CAM_SWAY_NODE_B: AtomicU64 = AtomicU64::new(0);
static CAM_SWAY_BINDINGS_ORBIT: AtomicU64 = AtomicU64::new(0);
static CAM_SWAY_REFRESH_ORBIT: AtomicU64 = AtomicU64::new(0);
static CAM_SWAY_REFRESH_LAST_US: AtomicU64 = AtomicU64::new(0);
static CAM_SWAY_OUT_OK: AtomicU64 = AtomicU64::new(0);

fn is_sway_node_ptr(node: u64, base: u64) -> bool {
    if node <= 0x10000 {
        return false;
    }
    if !is_readable_range(node as usize, 8) {
        return false;
    }
    unsafe { read_raw::<u64>(node as usize) == base.wrapping_add(RECOIL_CAM_SWAY_NODE_VT_RVA) }
}

/// Reads the two sway-node binding pointers from the orbit object (read-only raw
/// reads after a one-time range validation). Refreshed at most once per second
/// so camera-mode changes are picked up without any per-frame VirtualQuery.
fn refresh_cam_sway_nodes() {
    let base = RECOIL_CAM_BASE.load(Ordering::Relaxed);
    let orbit = RECOIL_CAM_ORBIT.load(Ordering::Acquire);
    if base <= 0x10000 || orbit <= 0x10000 {
        return;
    }
    let now = monotonic_us();
    if CAM_SWAY_REFRESH_ORBIT.load(Ordering::Relaxed) == orbit
        && now.saturating_sub(CAM_SWAY_REFRESH_LAST_US.load(Ordering::Relaxed)) < 1_000_000
    {
        return;
    }
    CAM_SWAY_REFRESH_ORBIT.store(orbit, Ordering::Relaxed);
    CAM_SWAY_REFRESH_LAST_US.store(now, Ordering::Relaxed);

    if CAM_SWAY_BINDINGS_ORBIT.load(Ordering::Relaxed) != orbit {
        let ok = is_readable_range((orbit + RECOIL_CAM_SWAY_NODE_BINDING_OFFS[0]) as usize, 8)
            && is_readable_range((orbit + RECOIL_CAM_SWAY_NODE_BINDING_OFFS[1]) as usize, 8);
        CAM_SWAY_BINDINGS_ORBIT.store(if ok { orbit } else { 0 }, Ordering::Relaxed);
        if !ok {
            CAM_SWAY_NODE_A.store(0, Ordering::Relaxed);
            CAM_SWAY_NODE_B.store(0, Ordering::Relaxed);
            return;
        }
    }

    let old_a = CAM_SWAY_NODE_A.load(Ordering::Relaxed);
    let old_b = CAM_SWAY_NODE_B.load(Ordering::Relaxed);
    let n0 = unsafe {
        read_raw::<u64>((orbit + RECOIL_CAM_SWAY_NODE_BINDING_OFFS[0]) as usize)
    };
    let n1 = unsafe {
        read_raw::<u64>((orbit + RECOIL_CAM_SWAY_NODE_BINDING_OFFS[1]) as usize)
    };
    let new_a = if n0 == old_a {
        old_a
    } else if is_sway_node_ptr(n0, base) {
        n0
    } else {
        0
    };
    let new_b = if n1 == old_b {
        old_b
    } else if is_sway_node_ptr(n1, base) {
        n1
    } else {
        0
    };
    CAM_SWAY_NODE_A.store(new_a, Ordering::Relaxed);
    CAM_SWAY_NODE_B.store(new_b, Ordering::Relaxed);
}

extern "system" fn recoil_cam_eval_detour(rcx: u64, rdx: u64) -> u64 {
    let tramp = RECOIL_CAM_EVAL_TRAMP.load(Ordering::Acquire);
    if tramp == 0 {
        return 0;
    }
    let orbit = recoil_cam_orbit_from_eval_arg(rcx);
    if orbit > 0x10000 {
        RECOIL_CAM_ORBIT.store(orbit, Ordering::Release);
    }
    let orig: extern "system" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(tramp as usize) };
    let ret = orig(rcx, rdx);
    if orbit <= 0x10000 || rcx != orbit.wrapping_add(RECOIL_CAM_EVAL_ORBIT_ARG_OFF) {
        return ret;
    }
    if !MOD_SCREEN_SHAKE.load(Ordering::Relaxed) || !CAM_KICK_ACTIVE.load(Ordering::Acquire) {
        return ret;
    }
    if in_vehicle() {
        // Mounted guns reuse the same camera rotation slots for turret aiming;
        // clearing them here would amplify the turret's turn sensitivity.
        CAM_KICK_ACTIVE.store(false, Ordering::Release);
        if !VEHICLE_SKIP_LOGGED.swap(true, Ordering::Relaxed) {
            log_line("camera stabilization bypassed: vehicle/turret mode");
        }
        return ret;
    }
    VEHICLE_SKIP_LOGGED.store(false, Ordering::Relaxed);

    let last_shot = LAST_SHOT_US.load(Ordering::Relaxed);
    if last_shot == 0 {
        CAM_KICK_ACTIVE.store(false, Ordering::Release);
        return ret;
    }
    let now = monotonic_us();
    let elapsed = now.saturating_sub(last_shot);

    if CAM_EVAL_ORBIT_OK.load(Ordering::Relaxed) != orbit {
        // One validation covers all four kick fields (+0x50 .. +0x52C).
        let ok = is_writable_range((orbit + 0x50) as usize, 0x4DC);
        CAM_EVAL_ORBIT_OK.store(if ok { orbit } else { 0 }, Ordering::Relaxed);
        if !ok {
            return ret;
        }
    }

    let mut max_abs = 0.0f32;
    let mut finite = true;
    for off in RECOIL_CAM_KICK_CLEAR_OFFS {
        let v = unsafe { read_raw::<f32>((orbit + off) as usize) };
        if !v.is_finite() {
            finite = false;
            break;
        }
        max_abs = max_abs.max(v.abs());
    }
    if !finite {
        CAM_KICK_ACTIVE.store(false, Ordering::Release);
        log_line(&format!(
            "cam kick release: reason=nonfinite elapsed_ms={:.0}",
            elapsed as f64 / 1000.0
        ));
        return ret;
    }

    if elapsed > RECOIL_CAM_KICK_MAX_US {
        CAM_KICK_ACTIVE.store(false, Ordering::Release);
        log_line(&format!(
            "cam kick release: reason=cap elapsed_ms={:.0} residual={:.5}",
            elapsed as f64 / 1000.0,
            max_abs
        ));
        return ret;
    }

    let should_clear = elapsed < RECOIL_CAM_KICK_MIN_US || max_abs > RECOIL_CAM_KICK_EPS;
    if !should_clear {
        CAM_KICK_ACTIVE.store(false, Ordering::Release);
        log_line(&format!(
            "cam kick release: reason=zero elapsed_ms={:.0} residual={:.5}",
            elapsed as f64 / 1000.0,
            max_abs
        ));
        return ret;
    }

    for off in RECOIL_CAM_KICK_CLEAR_OFFS {
        unsafe { write_raw::<f32>((orbit + off) as usize, 0.0) };
    }
    ret
}

extern "system" fn recoil_cam_node_detour(rcx: u64, rdx: u64) -> u64 {
    let tramp = RECOIL_CAM_NODE_TRAMP.load(Ordering::Acquire);
    if tramp == 0 {
        return 0;
    }
    let orig: extern "system" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(tramp as usize) };
    let ret = orig(rcx, rdx);
    if rdx > 0x10000
        && MOD_SCREEN_SHAKE.load(Ordering::Relaxed)
        && !in_vehicle()
        && firing_within(RECOIL_CAM_SHAKE_HOLD_US)
    {
        refresh_cam_sway_nodes();
        let a = CAM_SWAY_NODE_A.load(Ordering::Relaxed);
        let b = CAM_SWAY_NODE_B.load(Ordering::Relaxed);
        if (a != 0 && rcx == a) || (b != 0 && rcx == b) {
            if CAM_SWAY_OUT_OK.load(Ordering::Relaxed) != rdx {
                if !is_writable_range(rdx as usize, 4) {
                    return ret;
                }
                CAM_SWAY_OUT_OK.store(rdx, Ordering::Relaxed);
            }
            unsafe { write_raw::<f32>(rdx as usize, 0.0) };
        }
    }
    ret
}

// ============================================================================
// 3) Aim quaternion suppression (`0x0103_C570`)
// ============================================================================
const RECOIL_AIM_QUAT_RVA: u64 = 0x0103_C570;
const RECOIL_AIM_QUAT_BUILDER_RVA: u64 = 0x0103_C690;
const RECOIL_AIM_GLOBAL_PTR_RVA: u64 = 0x074F_8AA8;
const RECOIL_AIM_QUAT_PROLOGUE: [u8; 14] = [
    0x56, 0x48, 0x83, 0xEC, 0x20, 0x48, 0x89, 0xCE, 0xE8, 0xF3, 0x6E, 0x31, 0xFF, 0xC5,
];
static RECOIL_AIM_QUAT_HOOK: Mutex<Option<ActiveInlineHookN<14>>> = Mutex::new(None);
static RECOIL_AIM_QUAT_TRAMP: AtomicU64 = AtomicU64::new(0);
static RECOIL_AIM_BASE: AtomicU64 = AtomicU64::new(0);
static RECOIL_AIM_BASE_OK: AtomicU64 = AtomicU64::new(0);
static RECOIL_AIM_G_OK: AtomicU64 = AtomicU64::new(0);

fn aim_global_packed(base: u64) -> Option<u64> {
    let global_addr = (base + RECOIL_AIM_GLOBAL_PTR_RVA) as usize;
    if RECOIL_AIM_BASE_OK.load(Ordering::Relaxed) != base {
        if !is_readable_range(global_addr, 8) {
            return None;
        }
        RECOIL_AIM_BASE_OK.store(base, Ordering::Relaxed);
    }
    let g = unsafe { read_raw::<u64>(global_addr) };
    if g <= 0x10000 {
        return None;
    }
    if RECOIL_AIM_G_OK.load(Ordering::Relaxed) != g {
        if !is_readable_range((g + 0x88) as usize, 8) {
            return None;
        }
        RECOIL_AIM_G_OK.store(g, Ordering::Relaxed);
    }
    Some(unsafe { read_raw::<u64>((g + 0x88) as usize) })
}

extern "system" fn recoil_aim_quat_detour(out: *mut f32) {
    let base = RECOIL_AIM_BASE.load(Ordering::Relaxed);
    if base <= 0x10000 || out.is_null() {
        return;
    }
    let (lo, hi) = aim_global_packed(base)
        .map(|packed| (f32::from_bits(packed as u32), f32::from_bits((packed >> 32) as u32)))
        .unwrap_or((0.5, 0.5));
    let build: extern "system" fn(*mut f32, f32, f32) =
        unsafe { std::mem::transmute((base + RECOIL_AIM_QUAT_BUILDER_RVA) as usize) };
    build(out, lo, hi);
    if MOD_RECOIL_SPREAD.load(Ordering::Relaxed)
        && !in_vehicle()
        && firing_within(RECOIL_CAM_SHAKE_HOLD_US)
    {
        let ident = [0.0f32, 0.0, 0.0, 1.0];
        let bytes = unsafe {
            std::slice::from_raw_parts(ident.as_ptr() as *const u8, std::mem::size_of_val(&ident))
        };
        let _ = safe_write_bytes(out as usize, bytes);
    }
}

// ============================================================================
// 4) HUD reticle Scaleform clamp (`0x01F6_9F10`)
// ============================================================================
const RECOIL_RETICLE_UPDATE_RVA: u64 = 0x01F6_9F10;
const RECOIL_RETICLE_ACCURACY_OFF: u64 = 0x164;
const RECOIL_RETICLE_SWAY_X_OFF: u64 = 0x174;
const RECOIL_RETICLE_SWAY_Y_OFF: u64 = 0x178;
const RECOIL_RETICLE_UPDATE_PROLOGUE: [u8; 15] = [
    0x56, 0x57, 0x48, 0x83, 0xEC, 0x28, 0x8B, 0x81, 0x4C, 0x01, 0x00, 0x00, 0x48, 0x89, 0xD6,
];
static RECOIL_RETICLE_UPDATE_HOOK: Mutex<Option<ActiveInlineHookN<15>>> = Mutex::new(None);
static RECOIL_RETICLE_UPDATE_TRAMP: AtomicU64 = AtomicU64::new(0);
static RECOIL_RETICLE_OBJ_OK: AtomicU64 = AtomicU64::new(0);

extern "system" fn recoil_reticle_update_detour(rcx: u64, rdx: u64) {
    let tramp = RECOIL_RETICLE_UPDATE_TRAMP.load(Ordering::Acquire);
    if tramp == 0 {
        return;
    }
    if rcx > 0x10000 && RECOIL_RETICLE_OBJ_OK.load(Ordering::Relaxed) != rcx {
        let ok = is_writable_range((rcx + RECOIL_RETICLE_ACCURACY_OFF) as usize, 0x18);
        RECOIL_RETICLE_OBJ_OK.store(if ok { rcx } else { 0 }, Ordering::Relaxed);
    }
    if rcx > 0x10000 && RECOIL_RETICLE_OBJ_OK.load(Ordering::Relaxed) == rcx {
        if MOD_RECOIL_SPREAD.load(Ordering::Relaxed) {
            unsafe { write_raw::<f32>((rcx + RECOIL_RETICLE_ACCURACY_OFF) as usize, 1.0) };
        }
        if MOD_RETICLE_SHAKE.load(Ordering::Relaxed) {
            unsafe {
                write_raw::<f32>((rcx + RECOIL_RETICLE_SWAY_X_OFF) as usize, 0.0);
                write_raw::<f32>((rcx + RECOIL_RETICLE_SWAY_Y_OFF) as usize, 0.0);
            }
        }
    }
    let orig: extern "system" fn(u64, u64) = unsafe { std::mem::transmute(tramp as usize) };
    orig(rcx, rdx);
    crate::tick::note_gameplay_ready();
    crate::tick::maybe_game_tick(16_000);
}

// ============================================================================
// 5) Firing camera FOV stabilizer
// Hook the camera-snapshot function entry (`0x05489F0`) with a custom relocated
// trampoline so it works whether or not another mod already owns the old
// callsite at `0xA81960`. After the snapshot returns, clamp cam_fov_deg.
// ============================================================================
const CAM_SNAPSHOT_FN_RVA: u64 = 0x0548_9F0;
const CAM_FOV_DEG_RVA: u64 = 0x0A02_CF90;
// Full relocated unit: sub rsp,0x48; cmp [rip+disp],0; jne +0x3E; lea rcx,[rsp+0x30]
const CAM_SNAPSHOT_PROLOGUE_18: [u8; 18] = [
    0x48, 0x83, 0xEC, 0x48, 0x83, 0x3D, 0x75, 0xE5, 0x60, 0x0A, 0x00, 0x75, 0x3E, 0x48, 0x8D,
    0x4C, 0x24, 0x30,
];
const FOV_TARGET_OFFSET_DEG: f32 = 1.0;
const FOV_HOLD_US: u64 = 350_000;
static CAM_FOV_ADDR: AtomicU64 = AtomicU64::new(0);
static CAM_FOV_ADDR_OK: AtomicU64 = AtomicU64::new(0);
static FOV_BASELINE_BITS: AtomicU64 = AtomicU64::new(0); // low 32 bits = f32 bits
static FOV_FAR_SINCE_US: AtomicU64 = AtomicU64::new(0);
static CAM_FOV_HOOK: Mutex<Option<CamFovHook>> = Mutex::new(None);

struct CamFovHook {
    target: usize,
    orig_bytes: [u8; 18],
    page: *mut u8,
}
unsafe impl Send for CamFovHook {}

fn stabilize_firing_fov(raw_fov: f32, fov_addr: usize) {
    if fov_addr <= 0x10000 || !raw_fov.is_finite() || !(10.0..=125.0).contains(&raw_fov) {
        return;
    }
    let now = monotonic_us();
    let last_shot = LAST_SHOT_US.load(Ordering::Relaxed);
    let firing = last_shot != 0 && now.saturating_sub(last_shot) <= FOV_HOLD_US;
    let mut baseline = f32::from_bits(FOV_BASELINE_BITS.load(Ordering::Relaxed) as u32);
    if !baseline.is_finite() || !(10.0..=125.0).contains(&baseline) {
        baseline = 0.0;
    }
    if firing {
        if baseline <= 0.0 {
            return;
        }
        FOV_FAR_SINCE_US.store(0, Ordering::Relaxed);
        if raw_fov >= baseline - 1.0 && raw_fov <= baseline + 6.0 {
            let target = (baseline + FOV_TARGET_OFFSET_DEG).clamp(10.0, 125.0);
            unsafe { write_raw::<f32>(fov_addr, target) };
        }
        return;
    }
    if baseline <= 0.0 {
        FOV_BASELINE_BITS.store(raw_fov.to_bits() as u64, Ordering::Relaxed);
        FOV_FAR_SINCE_US.store(0, Ordering::Relaxed);
        return;
    }
    let diff = raw_fov - baseline;
    if diff.abs() <= 1.5 {
        FOV_FAR_SINCE_US.store(0, Ordering::Relaxed);
        let nb = baseline + diff * 0.08;
        FOV_BASELINE_BITS.store(nb.to_bits() as u64, Ordering::Relaxed);
        return;
    }
    let prev_far = FOV_FAR_SINCE_US.load(Ordering::Relaxed);
    if prev_far == 0 {
        FOV_FAR_SINCE_US.store(now.max(1), Ordering::Relaxed);
    } else {
        let need = if diff > 0.0 { 800_000 } else { 4_000_000 };
        if now.saturating_sub(prev_far) >= need {
            FOV_BASELINE_BITS.store(raw_fov.to_bits() as u64, Ordering::Relaxed);
            FOV_FAR_SINCE_US.store(0, Ordering::Relaxed);
        }
    }
}

pub fn reset_fov_baseline() {
    FOV_BASELINE_BITS.store(0, Ordering::Relaxed);
    FOV_FAR_SINCE_US.store(0, Ordering::Relaxed);
}

extern "system" fn fov_post_update() {
    crate::tick::maybe_game_tick(16_000);
    if !MOD_SCREEN_SHAKE.load(Ordering::Relaxed) {
        return;
    }
    if in_vehicle() {
        reset_fov_baseline();
        return;
    }
    let fov_addr = CAM_FOV_ADDR.load(Ordering::Relaxed) as usize;
    if fov_addr <= 0x10000 {
        return;
    }
    if CAM_FOV_ADDR_OK.load(Ordering::Relaxed) as usize != fov_addr {
        let ok = is_writable_range(fov_addr, 4);
        CAM_FOV_ADDR_OK.store(if ok { fov_addr as u64 } else { 0 }, Ordering::Relaxed);
        if !ok {
            return;
        }
    }
    let raw = unsafe { read_raw::<f32>(fov_addr) };
    stabilize_firing_fov(raw, fov_addr);
}

fn install_cam_fov_entry_hook(base: u64) -> Result<(), &'static str> {
    let mut guard = CAM_FOV_HOOK.lock().unwrap_or_else(|e| e.into_inner());
    if guard.is_some() {
        return Ok(());
    }
    let target = (base + CAM_SNAPSHOT_FN_RVA) as usize;
    let mut cur = [0u8; 18];
    if !safe_read_bytes(target, &mut cur) || cur != CAM_SNAPSHOT_PROLOGUE_18 {
        return Err("target prologue bytes mismatch");
    }
    let orig_disp = i32::from_le_bytes([cur[6], cur[7], cur[8], cur[9]]);
    let global_addr = ((target + 11) as isize).wrapping_add(orig_disp as isize);
    let page = alloc_near(target).ok_or("VirtualAlloc near failed")?;
    let tramp = page as usize;
    let detour = tramp + 0x100;

    // Trampoline relocates the whole 18-byte unit (the 14-byte hook patch would cut
    // into `lea rcx,[rsp+0x30]`):
    //   sub rsp,0x48
    //   cmp dword ptr [rip+new_disp], 0
    //   jne +0x13             -> jump abs(target+0x4B), static-camera fallback
    //   lea rcx,[rsp+0x30]
    //   jmp abs(target+0x12)  -> resume at `call 0x4f8c5c0`
    let mut t = [0x90u8; 64];
    t[0..4].copy_from_slice(&[0x48, 0x83, 0xEC, 0x48]);
    t[4] = 0x83;
    t[5] = 0x3D;
    let new_disp = global_addr - ((tramp + 11) as isize);
    let Ok(new_disp32) = i32::try_from(new_disp) else {
        unsafe {
            let _ = VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
        return Err("trampoline disp32 out of range");
    };
    t[6..10].copy_from_slice(&new_disp32.to_le_bytes());
    t[10] = 0x00;
    // 11..13 jne +0x13 (to offset 32); 13..18 lea rcx,[rsp+0x30]
    t[11] = 0x75;
    t[12] = 0x13;
    t[13..18].copy_from_slice(&[0x48, 0x8D, 0x4C, 0x24, 0x30]);
    // 18..32: jmp abs(target+0x12)
    t[18..24].copy_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]);
    t[24..32].copy_from_slice(&((target + 0x12) as u64).to_le_bytes());
    // 32..46: jmp abs(target+0x4B)
    t[32..38].copy_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]);
    t[38..46].copy_from_slice(&((target + 0x4B) as u64).to_le_bytes());

    // Detour stub at page+0x100: call trampoline, then call fov_post_update while
    // preserving the original function's return value and volatile registers.
    let mut d = [0x90u8; 80];
    d[0..4].copy_from_slice(&[0x48, 0x83, 0xEC, 0x28]); // sub rsp,0x28
    d[4..6].copy_from_slice(&[0x48, 0xB8]); // mov rax, tramp
    d[6..14].copy_from_slice(&(tramp as u64).to_le_bytes());
    d[14..16].copy_from_slice(&[0xFF, 0xD0]); // call rax
    d[16] = 0x50; // push rax
    d[17] = 0x51; // push rcx
    d[18] = 0x52; // push rdx
    d[19..21].copy_from_slice(&[0x41, 0x50]); // push r8
    d[21..23].copy_from_slice(&[0x41, 0x51]); // push r9
    d[23..25].copy_from_slice(&[0x41, 0x52]); // push r10
    d[25..27].copy_from_slice(&[0x41, 0x53]); // push r11
    d[27] = 0x9C; // pushfq
    d[28..32].copy_from_slice(&[0x48, 0x83, 0xEC, 0x20]); // sub rsp,0x20
    d[32..34].copy_from_slice(&[0x48, 0xB8]); // mov rax, post_fn
    d[34..42].copy_from_slice(&(fov_post_update as *const () as u64).to_le_bytes());
    d[42..44].copy_from_slice(&[0xFF, 0xD0]); // call rax
    d[44..48].copy_from_slice(&[0x48, 0x83, 0xC4, 0x20]); // add rsp,0x20
    d[48] = 0x9D; // popfq
    d[49..51].copy_from_slice(&[0x41, 0x5B]); // pop r11
    d[51..53].copy_from_slice(&[0x41, 0x5A]); // pop r10
    d[53..55].copy_from_slice(&[0x41, 0x59]); // pop r9
    d[55..57].copy_from_slice(&[0x41, 0x58]); // pop r8
    d[57] = 0x5A; // pop rdx
    d[58] = 0x59; // pop rcx
    d[59] = 0x58; // pop rax
    d[60..64].copy_from_slice(&[0x48, 0x83, 0xC4, 0x28]); // add rsp,0x28
    d[64] = 0xC3; // ret

    unsafe {
        std::ptr::copy_nonoverlapping(t.as_ptr(), page, 64);
        std::ptr::copy_nonoverlapping(d.as_ptr(), page.add(0x100), 80);
    }
    flush_icache(page, 0x100 + 80);

    // Patch entry: FF 25 00 00 00 00 <detour64> + 4 NOPs (18 bytes total).
    let mut patch = [0x90u8; 18];
    patch[0..6].copy_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]);
    patch[6..14].copy_from_slice(&(detour as u64).to_le_bytes());
    let Some(old_prot) = make_rwx(target, 18) else {
        unsafe {
            let _ = VirtualFree(page.cast(), 0, MEM_RELEASE);
        }
        return Err("VirtualProtect on hook target failed");
    };
    unsafe {
        std::ptr::copy_nonoverlapping(patch.as_ptr(), target as *mut u8, 18);
    }
    restore_protect(target, 18, old_prot);
    flush_icache(target as *const u8, 18);

    CAM_FOV_ADDR.store(base + CAM_FOV_DEG_RVA, Ordering::Release);
    *guard = Some(CamFovHook {
        target,
        orig_bytes: cur,
        page,
    });
    Ok(())
}

// ============================================================================
// Hook install orchestration
// ============================================================================
pub struct HookReport {
    pub shot: bool,
    pub cam_eval: bool,
    pub cam_node: bool,
    pub cam_shake: bool,
    pub aim_quat: bool,
    pub reticle: bool,
    pub fov: bool,
}

pub fn install_all(base: u64, local_player_ped_rva: u64) -> HookReport {
    let shot = install_shot_hook(base, local_player_ped_rva);
    log_line(&format!(
        "hook shot={} ({})",
        shot.is_ok(),
        shot.err().unwrap_or("ok")
    ));

    RECOIL_CAM_BASE.store(base, Ordering::Relaxed);
    let eval = install_inline_hook_n(
        (base + RECOIL_CAM_EVAL_RVA) as usize,
        &RECOIL_CAM_EVAL_PROLOGUE,
        recoil_cam_eval_detour as *const () as usize,
        &mut RECOIL_CAM_EVAL_HOOK.lock().unwrap_or_else(|e| e.into_inner()),
        &RECOIL_CAM_EVAL_TRAMP,
    );
    let node = install_inline_hook_n(
        (base + RECOIL_CAM_NODE_GETTER_RVA) as usize,
        &RECOIL_CAM_NODE_GETTER_PROLOGUE,
        recoil_cam_node_detour as *const () as usize,
        &mut RECOIL_CAM_NODE_HOOK.lock().unwrap_or_else(|e| e.into_inner()),
        &RECOIL_CAM_NODE_TRAMP,
    );
    let shake = install_inline_hook_n(
        (base + RECOIL_CAM_SHAKE_APPLY_RVA) as usize,
        &RECOIL_CAM_SHAKE_PROLOGUE,
        recoil_cam_shake_apply_detour as *const () as usize,
        &mut RECOIL_CAM_SHAKE_HOOK.lock().unwrap_or_else(|e| e.into_inner()),
        &RECOIL_CAM_SHAKE_TRAMP,
    );
    log_line(&format!(
        "hook cam_eval={} ({}) cam_node={} ({}) cam_shake={} ({})",
        eval.is_ok(),
        eval.err().unwrap_or("ok"),
        node.is_ok(),
        node.err().unwrap_or("ok"),
        shake.is_ok(),
        shake.err().unwrap_or("ok"),
    ));

    RECOIL_AIM_BASE.store(base, Ordering::Relaxed);
    let aim = install_inline_hook_n(
        (base + RECOIL_AIM_QUAT_RVA) as usize,
        &RECOIL_AIM_QUAT_PROLOGUE,
        recoil_aim_quat_detour as *const () as usize,
        &mut RECOIL_AIM_QUAT_HOOK.lock().unwrap_or_else(|e| e.into_inner()),
        &RECOIL_AIM_QUAT_TRAMP,
    );
    log_line(&format!(
        "hook aim_quat={} ({})",
        aim.is_ok(),
        aim.err().unwrap_or("ok")
    ));

    let reticle = install_inline_hook_n(
        (base + RECOIL_RETICLE_UPDATE_RVA) as usize,
        &RECOIL_RETICLE_UPDATE_PROLOGUE,
        recoil_reticle_update_detour as *const () as usize,
        &mut RECOIL_RETICLE_UPDATE_HOOK
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        &RECOIL_RETICLE_UPDATE_TRAMP,
    );
    log_line(&format!(
        "hook reticle={} ({})",
        reticle.is_ok(),
        reticle.err().unwrap_or("ok")
    ));

    let fov = install_cam_fov_entry_hook(base);
    log_line(&format!(
        "hook fov={} ({})",
        fov.is_ok(),
        fov.err().unwrap_or("ok")
    ));

    HookReport {
        shot: shot.is_ok(),
        cam_eval: eval.is_ok(),
        cam_node: node.is_ok(),
        cam_shake: shake.is_ok(),
        aim_quat: aim.is_ok(),
        reticle: reticle.is_ok(),
        fov: fov.is_ok(),
    }
}

pub fn cleanup_hooks() {
    LAST_SHOT_US.store(0, Ordering::Relaxed);
    SHOT_LOCAL_PED_PTR_ADDR.store(0, Ordering::Relaxed);
    SHOT_HOOK_INSTALLED.store(false, Ordering::Relaxed);
    if let Ok(mut g) = SHOT_NOSPREAD_HOOK.lock() {
        if let Some((site, stub)) = g.take() {
            if let Some(old_prot) = make_rwx(site, 6) {
                unsafe {
                    std::ptr::copy_nonoverlapping(SHOT_STEP_ORIG_BYTES.as_ptr(), site as *mut u8, 6);
                }
                restore_protect(site, 6, old_prot);
                flush_icache(site as *const u8, 6);
            }
            if stub != 0 {
                unsafe {
                    let _ = VirtualFree(stub as *mut c_void, 0, 0x8000); // MEM_RELEASE
                }
            }
        }
    }
    if let Ok(mut slot) = RECOIL_CAM_EVAL_HOOK.lock() {
        uninstall_inline_hook_n(&mut slot, &RECOIL_CAM_EVAL_TRAMP);
    }
    if let Ok(mut slot) = RECOIL_CAM_NODE_HOOK.lock() {
        uninstall_inline_hook_n(&mut slot, &RECOIL_CAM_NODE_TRAMP);
    }
    if let Ok(mut slot) = RECOIL_CAM_SHAKE_HOOK.lock() {
        uninstall_inline_hook_n(&mut slot, &RECOIL_CAM_SHAKE_TRAMP);
    }
    if let Ok(mut slot) = RECOIL_AIM_QUAT_HOOK.lock() {
        uninstall_inline_hook_n(&mut slot, &RECOIL_AIM_QUAT_TRAMP);
    }
    if let Ok(mut slot) = RECOIL_RETICLE_UPDATE_HOOK.lock() {
        uninstall_inline_hook_n(&mut slot, &RECOIL_RETICLE_UPDATE_TRAMP);
    }
    if let Ok(mut g) = CAM_FOV_HOOK.lock() {
        if let Some(h) = g.take() {
            if let Some(old_prot) = make_rwx(h.target, 18) {
                unsafe {
                    std::ptr::copy_nonoverlapping(h.orig_bytes.as_ptr(), h.target as *mut u8, 18);
                }
                restore_protect(h.target, 18, old_prot);
                flush_icache(h.target as *const u8, 18);
            }
            unsafe {
                let _ = VirtualFree(h.page.cast(), 0, 0x8000);
            }
        }
    }
}
