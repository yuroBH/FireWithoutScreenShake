use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering};
use std::sync::Mutex;

use windows_sys::Win32::System::Memory::{VirtualFree, MEM_RELEASE};

use crate::config::{log_line, MOD_RECOIL_SPREAD, MOD_RETICLE_SHAKE, MOD_SCREEN_SHAKE};
use crate::memory::{
    alloc_near, flush_icache, install_inline_hook_n, is_readable_range, is_writable_range,
    make_rwx, monotonic_us, read_raw, restore_protect, safe_read_bytes, safe_write_bytes,
    uninstall_inline_hook_n, write_raw, ActiveInlineHookN,
};

// ============================================================================
// Shared timing: every validated local-player shot updates LAST_SHOT_US, even9
// when the merged module 1 (recoil/spread) is OFF, so modules 2 still detects firing.
// ============================================================================
pub static LAST_SHOT_US: AtomicU64 = AtomicU64::new(0);
pub static SHOT_HOOK_INSTALLED: AtomicBool = AtomicBool::new(false);
// Armed by a validated shot; camera-kick suppression holds the four kick
// fields at their pre-shot baseline instead of zeroing them to an absolute 0.
static CAM_KICK_ACTIVE: AtomicBool = AtomicBool::new(false);

#[derive(Clone, Copy)]
struct CamKickState {
    baseline: [f32; 4],
    baseline_valid: bool,
    window_id: u64,
    window_evals: u32,
    window_shots: u32,
    total_shots: u64,
}

impl CamKickState {
    const fn new() -> Self {
        Self {
            baseline: [0.0; 4],
            baseline_valid: false,
            window_id: 0,
            window_evals: 0,
            window_shots: 0,
            total_shots: 0,
        }
    }
}

static CAM_KICK_STATE: Mutex<CamKickState> = Mutex::new(CamKickState::new());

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
    let now = monotonic_us();
    let prev_shot = LAST_SHOT_US.load(Ordering::Relaxed);
    LAST_SHOT_US.store(now, Ordering::Relaxed);
    let became_active = !CAM_KICK_ACTIVE.swap(true, Ordering::AcqRel);
    let (win_id, win_shots, total_shots, base_valid, baseline) = {
        let mut st = CAM_KICK_STATE.lock().unwrap_or_else(|e| e.into_inner());
        st.total_shots = st.total_shots.saturating_add(1);
        if became_active {
            st.window_id = st.window_id.saturating_add(1);
            st.window_evals = 0;
            st.window_shots = 1;
        } else {
            st.window_shots = st.window_shots.saturating_add(1);
        }
        (
            st.window_id,
            st.window_shots,
            st.total_shots,
            st.baseline_valid,
            st.baseline,
        )
    };
    let gap_ms = if prev_shot == 0 {
        -1.0
    } else {
        now.saturating_sub(prev_shot) as f64 / 1000.0
    };
    let orbit = RECOIL_CAM_ORBIT.load(Ordering::Relaxed);
    log_line(&format!(
        "shot: total={} window={} win_shots={} gap_ms={:.1} new_window={} flags[spread={},shake={},reticle={}] in_vehicle={} orbit={:#x} baseline_valid={} baseline={}",
        total_shots,
        win_id,
        win_shots,
        gap_ms,
        became_active,
        MOD_RECOIL_SPREAD.load(Ordering::Relaxed),
        MOD_SCREEN_SHAKE.load(Ordering::Relaxed),
        MOD_RETICLE_SHAKE.load(Ordering::Relaxed),
        in_vehicle(),
        orbit,
        base_valid,
        fmt4(&baseline)
    ));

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
// Source writer for every kick channel: generic "base + additive items" evaluator
// at RVA 0x2A6690, called once per channel from the camera property dispatcher.
// It writes [desc+0x10] at 0x2A669B / 0x2A66D4. Hooking it lets us clamp the value
// immediately after the game writes it, before camera code reads the field.
const RECOIL_CAM_KICK_WRITER_RVA: u64 = 0x002a_6690;
const RECOIL_CAM_KICK_WRITER_PROLOGUE: [u8; 14] = [
    0x48, 0x8B, 0x51, 0x08, 0x48, 0x8B, 0x41, 0x10, 0x44, 0x8B, 0x02, 0x44, 0x89, 0x00,
];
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
static RECOIL_CAM_KICK_WRITER_HOOK: Mutex<Option<ActiveInlineHookN<14>>> = Mutex::new(None);
static RECOIL_CAM_NODE_HOOK: Mutex<Option<ActiveInlineHookN<19>>> = Mutex::new(None);
static RECOIL_CAM_SHAKE_HOOK: Mutex<Option<ActiveInlineHookN<29>>> = Mutex::new(None);
static RECOIL_CAM_EVAL_TRAMP: AtomicU64 = AtomicU64::new(0);
static RECOIL_CAM_KICK_WRITER_TRAMP: AtomicU64 = AtomicU64::new(0);
static RECOIL_CAM_KICK_WRITER_OK: AtomicBool = AtomicBool::new(false);
static RECOIL_CAM_NODE_TRAMP: AtomicU64 = AtomicU64::new(0);
static RECOIL_CAM_SHAKE_TRAMP: AtomicU64 = AtomicU64::new(0);
static RECOIL_CAM_BASE: AtomicU64 = AtomicU64::new(0);
static RECOIL_CAM_ORBIT: AtomicU64 = AtomicU64::new(0);

// Baseline mirror for the writer detour (lock-free read in the hot path).
static CAM_KICK_BASELINE_BITS: [AtomicU32; 4] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];
static CAM_KICK_BASELINE_PUBLISHED: AtomicBool = AtomicBool::new(false);
// Per-eval diagnostics: what the game tried to write before writer-level clamping.
static CAM_KICK_FRAME_WRITES: AtomicU32 = AtomicU32::new(0);
static CAM_KICK_FRAME_CLAMPED: AtomicU32 = AtomicU32::new(0);
static CAM_KICK_FRAME_MAX_DELTA_BITS: AtomicU32 = AtomicU32::new(0);
static CAM_KICK_FRAME_GAME_BITS: [AtomicU32; 4] = [
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
    AtomicU32::new(0),
];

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
fn kick_fields_finite(vals: &[f32; 4]) -> bool {
    vals.iter().all(|v| v.is_finite())
}

#[inline]
fn read_kick_fields(orbit: u64) -> [f32; 4] {
    let mut vals = [0.0f32; 4];
    for (i, off) in RECOIL_CAM_KICK_CLEAR_OFFS.iter().enumerate() {
        vals[i] = unsafe { read_raw::<f32>((orbit + *off) as usize) };
    }
    vals
}

#[inline]
fn write_kick_fields(orbit: u64, vals: &[f32; 4]) {
    for (i, off) in RECOIL_CAM_KICK_CLEAR_OFFS.iter().enumerate() {
        unsafe { write_raw::<f32>((orbit + *off) as usize, vals[i]) };
    }
}

#[inline]
fn publish_kick_baseline(baseline: &[f32; 4]) {
    for (i, v) in baseline.iter().enumerate() {
        CAM_KICK_BASELINE_BITS[i].store(v.to_bits(), Ordering::Release);
    }
    CAM_KICK_BASELINE_PUBLISHED.store(true, Ordering::Release);
}

#[inline]
fn unpublish_kick_baseline() {
    CAM_KICK_BASELINE_PUBLISHED.store(false, Ordering::Release);
}

#[inline]
fn published_kick_baseline() -> Option<[f32; 4]> {
    if !CAM_KICK_BASELINE_PUBLISHED.load(Ordering::Acquire) {
        return None;
    }
    let vals = [
        f32::from_bits(CAM_KICK_BASELINE_BITS[0].load(Ordering::Acquire)),
        f32::from_bits(CAM_KICK_BASELINE_BITS[1].load(Ordering::Acquire)),
        f32::from_bits(CAM_KICK_BASELINE_BITS[2].load(Ordering::Acquire)),
        f32::from_bits(CAM_KICK_BASELINE_BITS[3].load(Ordering::Acquire)),
    ];
    if kick_fields_finite(&vals) {
        Some(vals)
    } else {
        None
    }
}

#[inline]
fn reset_kick_frame_stats(baseline: &[f32; 4]) {
    CAM_KICK_FRAME_WRITES.store(0, Ordering::Relaxed);
    CAM_KICK_FRAME_CLAMPED.store(0, Ordering::Relaxed);
    CAM_KICK_FRAME_MAX_DELTA_BITS.store(0, Ordering::Relaxed);
    for i in 0..4 {
        CAM_KICK_FRAME_GAME_BITS[i].store(baseline[i].to_bits(), Ordering::Relaxed);
    }
}

// Runs immediately after the game's kick-channel writer computed and stored the
// new value, but still inside the camera evaluation that will read it. During an
// active shot window we capture the game's would-be value for release detection
// and reset the field to the pre-shot baseline before the caller can consume it.
extern "system" fn recoil_cam_kick_writer_detour(desc: u64) {
    let tramp = RECOIL_CAM_KICK_WRITER_TRAMP.load(Ordering::Acquire);
    if tramp == 0 {
        return;
    }
    let orig: extern "system" fn(u64) = unsafe { std::mem::transmute(tramp as usize) };
    let mut matched: Option<(usize, u64, [f32; 4])> = None;
    let orbit = RECOIL_CAM_ORBIT.load(Ordering::Acquire);
    if desc > 0x10000
        && orbit > 0x10000
        && CAM_KICK_ACTIVE.load(Ordering::Acquire)
        && MOD_SCREEN_SHAKE.load(Ordering::Relaxed)
        && !in_vehicle()
    {
        let dst = unsafe { read_raw::<u64>((desc + 0x10) as usize) };
        for (i, off) in RECOIL_CAM_KICK_CLEAR_OFFS.iter().enumerate() {
            if dst == orbit.wrapping_add(*off) {
                if let Some(baseline) = published_kick_baseline() {
                    matched = Some((i, dst, baseline));
                }
                break;
            }
        }
    }
    orig(desc);
    if let Some((i, dst, baseline)) = matched {
        let would_be = unsafe { read_raw::<f32>(dst as usize) };
        if would_be.is_finite() {
            CAM_KICK_FRAME_GAME_BITS[i].store(would_be.to_bits(), Ordering::Relaxed);
            let delta = (would_be - baseline[i]).abs();
            if delta.is_finite() {
                CAM_KICK_FRAME_MAX_DELTA_BITS.fetch_max(delta.to_bits(), Ordering::Relaxed);
            }
        }
        CAM_KICK_FRAME_WRITES.fetch_add(1, Ordering::Relaxed);
        unsafe { write_raw::<f32>(dst as usize, baseline[i]) };
        CAM_KICK_FRAME_CLAMPED.fetch_add(1, Ordering::Relaxed);
    }
}

#[inline]
fn kick_delta(vals: &[f32; 4], baseline: &[f32; 4]) -> [f32; 4] {
    [
        vals[0] - baseline[0],
        vals[1] - baseline[1],
        vals[2] - baseline[2],
        vals[3] - baseline[3],
    ]
}

#[inline]
fn max_abs4(vals: &[f32; 4]) -> f32 {
    vals.iter()
        .fold(0.0f32, |acc, v| acc.max(v.abs()))
}

fn fmt4(vals: &[f32; 4]) -> String {
    format!(
        "[{:.6},{:.6},{:.6},{:.6}]",
        vals[0], vals[1], vals[2], vals[3]
    )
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
    let orbit_arg_ok = orbit > 0x10000
        && rcx == orbit.wrapping_add(RECOIL_CAM_EVAL_ORBIT_ARG_OFF);
    let screen_on = MOD_SCREEN_SHAKE.load(Ordering::Relaxed);
    let mut fields_ready = false;
    let mut vehicle = false;
    if orbit_arg_ok && screen_on {
        vehicle = in_vehicle();
        if !vehicle {
            if CAM_EVAL_ORBIT_OK.load(Ordering::Relaxed) != orbit {
                // One validation covers all four kick fields (+0x50 .. +0x52C).
                let ok = is_writable_range((orbit + 0x50) as usize, 0x4DC);
                CAM_EVAL_ORBIT_OK.store(if ok { orbit } else { 0 }, Ordering::Relaxed);
            }
            fields_ready = CAM_EVAL_ORBIT_OK.load(Ordering::Relaxed) == orbit;
        }
    }

    let active_shot = CAM_KICK_ACTIVE.load(Ordering::Acquire);
    let mut hold_active = false;
    let mut baseline_fallback = false;
    let mut raw_pre = [0.0f32; 4];
    let mut baseline = [0.0f32; 4];

    if fields_ready && active_shot && !vehicle {
        raw_pre = read_kick_fields(orbit);
        if kick_fields_finite(&raw_pre) {
            let mut st = CAM_KICK_STATE.lock().unwrap_or_else(|e| e.into_inner());
            if !st.baseline_valid {
                st.baseline = raw_pre;
                st.baseline_valid = true;
                baseline_fallback = true;
            }
            baseline = st.baseline;
            drop(st);
            if kick_fields_finite(&baseline) {
                publish_kick_baseline(&baseline);
                // Hold the pre-shot baseline before camera evaluation, so the game's
                // new shot kick is never added on top of it.
                write_kick_fields(orbit, &baseline);
                reset_kick_frame_stats(&baseline);
                hold_active = true;
            }
        }
    }

    let orig: extern "system" fn(u64, u64) -> u64 = unsafe { std::mem::transmute(tramp as usize) };
    let ret = orig(rcx, rdx);

    if orbit_arg_ok && screen_on && !vehicle {
        if hold_active {
            let raw_post = read_kick_fields(orbit);
            // Restore the baseline again after orig; fields stay constant for the
            // entire firing window, so releasing the window cannot create a step.
            write_kick_fields(orbit, &baseline);

            let (win_id, win_eval, win_shots) = {
                let mut st = CAM_KICK_STATE.lock().unwrap_or_else(|e| e.into_inner());
                st.window_evals = st.window_evals.saturating_add(1);
                (st.window_id, st.window_evals, st.window_shots)
            };
            let now = monotonic_us();
            let last_shot = LAST_SHOT_US.load(Ordering::Relaxed);
            let elapsed_us = if last_shot == 0 {
                u64::MAX
            } else {
                now.saturating_sub(last_shot)
            };
            let elapsed_ms = if last_shot == 0 {
                -1.0
            } else {
                elapsed_us as f64 / 1000.0
            };
            let delta_pre = kick_delta(&raw_pre, &baseline);
            let delta_post = kick_delta(&raw_post, &baseline);
            let raw_max_delta = max_abs4(&delta_pre).max(max_abs4(&delta_post));
            let writer_used = RECOIL_CAM_KICK_WRITER_OK.load(Ordering::Relaxed);
            let writer_writes = CAM_KICK_FRAME_WRITES.load(Ordering::Relaxed);
            let writer_clamped = CAM_KICK_FRAME_CLAMPED.load(Ordering::Relaxed);
            let game_would = [
                f32::from_bits(CAM_KICK_FRAME_GAME_BITS[0].load(Ordering::Relaxed)),
                f32::from_bits(CAM_KICK_FRAME_GAME_BITS[1].load(Ordering::Relaxed)),
                f32::from_bits(CAM_KICK_FRAME_GAME_BITS[2].load(Ordering::Relaxed)),
                f32::from_bits(CAM_KICK_FRAME_GAME_BITS[3].load(Ordering::Relaxed)),
            ];
            let game_delta = kick_delta(&game_would, &baseline);
            let game_max_delta =
                f32::from_bits(CAM_KICK_FRAME_MAX_DELTA_BITS.load(Ordering::Relaxed));
            // With the writer hook active, release must follow what the game tried to
            // write (captured before clamping), not the already-clamped field values.
            let max_delta = if writer_used && writer_writes > 0 {
                game_max_delta
            } else {
                raw_max_delta
            };

            if win_eval <= 3 || win_eval % 5 == 0 {
                log_line(&format!(
                    "cam eval: window={} eval={} shots={} elapsed_ms={:.1} raw_pre={} baseline={} delta_pre={} raw_post={} delta_post={} game_would={} game_delta={} game_max_delta={:.6} max_delta={:.6} writer_used={} writer_writes={} writer_clamped={} hold=baseline{} orbit={:#x}",
                    win_id,
                    win_eval,
                    win_shots,
                    elapsed_ms,
                    fmt4(&raw_pre),
                    fmt4(&baseline),
                    fmt4(&delta_pre),
                    fmt4(&raw_post),
                    fmt4(&delta_post),
                    fmt4(&game_would),
                    fmt4(&game_delta),
                    game_max_delta,
                    max_delta,
                    writer_used,
                    writer_writes,
                    writer_clamped,
                    if baseline_fallback { " fallback_init" } else { "" },
                    orbit
                ));
            }

            if last_shot == 0 || elapsed_us > RECOIL_CAM_KICK_MAX_US {
                let reason = if last_shot == 0 { "no_shot" } else { "cap" };
                if LAST_SHOT_US.load(Ordering::Relaxed) == last_shot {
                    CAM_KICK_ACTIVE.store(false, Ordering::Release);
                    log_line(&format!(
                        "cam kick release: window={} reason={} elapsed_ms={:.1} eval={} shots={} raw_pre={} baseline={} raw_post={} max_delta={:.6} game_would={} game_delta={} game_max_delta={:.6} writer_writes={} writer_clamped={}",
                        win_id,
                        reason,
                        elapsed_ms,
                        win_eval,
                        win_shots,
                        fmt4(&raw_pre),
                        fmt4(&baseline),
                        fmt4(&raw_post),
                        max_delta,
                        fmt4(&game_would),
                        fmt4(&game_delta),
                        game_max_delta,
                        writer_writes,
                        writer_clamped
                    ));
                }
                return ret;
            }
            if elapsed_us >= RECOIL_CAM_KICK_MIN_US && max_delta <= RECOIL_CAM_KICK_EPS {
                if LAST_SHOT_US.load(Ordering::Relaxed) == last_shot {
                    CAM_KICK_ACTIVE.store(false, Ordering::Release);
                    log_line(&format!(
                        "cam kick release: window={} reason=delta_zero elapsed_ms={:.1} eval={} shots={} raw_pre={} baseline={} raw_post={} max_delta={:.6} game_would={} game_delta={} game_max_delta={:.6} writer_writes={} writer_clamped={}",
                        win_id,
                        elapsed_ms,
                        win_eval,
                        win_shots,
                        fmt4(&raw_pre),
                        fmt4(&baseline),
                        fmt4(&raw_post),
                        max_delta,
                        fmt4(&game_would),
                        fmt4(&game_delta),
                        game_max_delta,
                        writer_writes,
                        writer_clamped
                    ));
                }
            }
            return ret;
        }

        if active_shot && !vehicle && !kick_fields_finite(&raw_pre) {
            let last_shot = LAST_SHOT_US.load(Ordering::Relaxed);
            let (win_id, win_shots) = {
                let st = CAM_KICK_STATE.lock().unwrap_or_else(|e| e.into_inner());
                (st.window_id, st.window_shots)
            };
            if LAST_SHOT_US.load(Ordering::Relaxed) == last_shot {
                CAM_KICK_ACTIVE.store(false, Ordering::Release);
                let elapsed_ms = if last_shot == 0 {
                    -1.0
                } else {
                    monotonic_us().saturating_sub(last_shot) as f64 / 1000.0
                };
                log_line(&format!(
                    "cam kick release: window={} reason=nonfinite elapsed_ms={:.1} shots={} raw_pre={}",
                    win_id,
                    elapsed_ms,
                    win_shots,
                    fmt4(&raw_pre)
                ));
            }
            return ret;
        }

        // Outside a firing window, always refresh the pre-shot baseline from the
        // game's own post-eval values.
        if !CAM_KICK_ACTIVE.load(Ordering::Acquire) {
            let vals = read_kick_fields(orbit);
            if kick_fields_finite(&vals) {
                let initialized = {
                    let mut st = CAM_KICK_STATE.lock().unwrap_or_else(|e| e.into_inner());
                    if CAM_KICK_ACTIVE.load(Ordering::Acquire) {
                        false
                    } else {
                        let was_valid = st.baseline_valid;
                        st.baseline = vals;
                        st.baseline_valid = true;
                        publish_kick_baseline(&vals);
                        !was_valid
                    }
                };
                if initialized {
                    log_line(&format!(
                        "cam kick baseline: initialized orbit={:#x} values={}",
                        orbit,
                        fmt4(&vals)
                    ));
                }
            }
        }
        return ret;
    }

    if orbit_arg_ok && screen_on && vehicle {
        let was_active = CAM_KICK_ACTIVE.swap(false, Ordering::Release);
        let (win_id, win_shots) = {
            let mut st = CAM_KICK_STATE.lock().unwrap_or_else(|e| e.into_inner());
            let meta = (st.window_id, st.window_shots);
            st.baseline_valid = false;
            unpublish_kick_baseline();
            meta
        };
        if was_active {
            let last_shot = LAST_SHOT_US.load(Ordering::Relaxed);
            let elapsed_ms = if last_shot == 0 {
                -1.0
            } else {
                monotonic_us().saturating_sub(last_shot) as f64 / 1000.0
            };
            log_line(&format!(
                "cam kick release: window={} reason=vehicle elapsed_ms={:.1} shots={} baseline_reset=1",
                win_id, elapsed_ms, win_shots
            ));
        }
        if !VEHICLE_SKIP_LOGGED.swap(true, Ordering::Relaxed) {
            log_line("camera stabilization bypassed: vehicle/turret mode");
        }
        return ret;
    }

    if !screen_on {
        VEHICLE_SKIP_LOGGED.store(false, Ordering::Relaxed);
        let was_active = CAM_KICK_ACTIVE.swap(false, Ordering::Release);
        let (win_id, win_shots) = {
            let mut st = CAM_KICK_STATE.lock().unwrap_or_else(|e| e.into_inner());
            let meta = (st.window_id, st.window_shots);
            st.baseline_valid = false;
            unpublish_kick_baseline();
            meta
        };
        if was_active {
            let last_shot = LAST_SHOT_US.load(Ordering::Relaxed);
            let elapsed_ms = if last_shot == 0 {
                -1.0
            } else {
                monotonic_us().saturating_sub(last_shot) as f64 / 1000.0
            };
            log_line(&format!(
                "cam kick release: window={} reason=module_off elapsed_ms={:.1} shots={} baseline_reset=1",
                win_id, elapsed_ms, win_shots
            ));
        }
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
    pub cam_kick_writer: bool,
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
    let kick_writer = install_inline_hook_n(
        (base + RECOIL_CAM_KICK_WRITER_RVA) as usize,
        &RECOIL_CAM_KICK_WRITER_PROLOGUE,
        recoil_cam_kick_writer_detour as *const () as usize,
        &mut RECOIL_CAM_KICK_WRITER_HOOK
            .lock()
            .unwrap_or_else(|e| e.into_inner()),
        &RECOIL_CAM_KICK_WRITER_TRAMP,
    );
    if kick_writer.is_ok() {
        RECOIL_CAM_KICK_WRITER_OK.store(true, Ordering::Release);
    }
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
        "hook cam_eval={} ({}) cam_kick_writer={} ({}) cam_node={} ({}) cam_shake={} ({})",
        eval.is_ok(),
        eval.err().unwrap_or("ok"),
        kick_writer.is_ok(),
        kick_writer.err().unwrap_or("ok"),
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
        cam_kick_writer: kick_writer.is_ok(),
        cam_node: node.is_ok(),
        cam_shake: shake.is_ok(),
        aim_quat: aim.is_ok(),
        reticle: reticle.is_ok(),
        fov: fov.is_ok(),
    }
}

pub fn cleanup_hooks() {
    LAST_SHOT_US.store(0, Ordering::Relaxed);
    CAM_KICK_ACTIVE.store(false, Ordering::Release);
    unpublish_kick_baseline();
    if let Ok(mut st) = CAM_KICK_STATE.lock() {
        *st = CamKickState::new();
    }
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
    if let Ok(mut slot) = RECOIL_CAM_KICK_WRITER_HOOK.lock() {
        uninstall_inline_hook_n(&mut slot, &RECOIL_CAM_KICK_WRITER_TRAMP);
    }
    RECOIL_CAM_KICK_WRITER_OK.store(false, Ordering::Release);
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
