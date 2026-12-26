mod config;
mod hooks;
mod memory;
mod menu;
mod tick;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Memory::{
    VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT, PAGE_GUARD, PAGE_NOACCESS,
};
use windows_sys::Win32::System::Threading::CreateThread;

use crate::memory::{safe_read_bytes, safe_read};

static HINST: AtomicUsize = AtomicUsize::new(0);
static BOOT_STARTED: AtomicBool = AtomicBool::new(false);

pub const LOCAL_PLAYER_PED_RVA: u64 = 0x0AB5_6E38;

// Stable GTA6 1.0.2.1 code anchors (not touched by Menyoo's hooks) used to identify
// the manually mapped title image base inside larp.exe.
const BASE_ANCHORS: [(u64, &[u8]); 4] = [
    (
        0x0548_9F0,
        &[0x48, 0x83, 0xEC, 0x48, 0x83, 0x3D, 0x75, 0xE5, 0x60, 0x0A, 0x00, 0x75, 0x3E, 0x48],
    ),
    (
        0x0548_A60,
        &[0x56, 0x53, 0x48, 0x83, 0xEC, 0x28, 0x8B, 0x05, 0xB4, 0xE4, 0x60, 0x0A, 0x85, 0xC0, 0x75, 0x0B],
    ),
    (
        0x04F8_C5C0,
        &[0x56, 0x48, 0x83, 0xEC, 0x30, 0x48, 0x89, 0xCE, 0xE8, 0x53, 0x00, 0x00, 0x00, 0x48, 0x85, 0xC0],
    ),
    (
        0x04F8_C620,
        &[0x8B, 0x05, 0xFA, 0xA8, 0xBC, 0x05, 0x85, 0xC0, 0x0F, 0x84, 0x72, 0x00, 0x00, 0x00, 0x83, 0xF8],
    ),
];

fn game_image_size(base: usize) -> Option<u32> {
    if safe_read::<u16>(base)? != 0x5A4D {
        return None;
    }
    let e_lfanew = safe_read::<u32>(base + 0x3C)?;
    let nt = base.wrapping_add(e_lfanew as usize);
    if safe_read::<u32>(nt)? != 0x0000_4550 {
        return None;
    }
    safe_read::<u32>(nt + 0x50)
}

fn validate_game_base(base: usize) -> bool {
    if base < 0x10000 || (base & 0xFFFF) != 0 {
        return false;
    }
    for (rva, expected) in BASE_ANCHORS {
        let addr = base.wrapping_add(rva as usize);
        let mut buf = [0u8; 32];
        let n = expected.len();
        if !safe_read_bytes(addr, &mut buf[..n]) {
            return false;
        }
        if &buf[..n] != expected {
            return false;
        }
    }
    // Do not require one exact SizeOfImage. Launchers may append sections
    // while keeping the same GTA6 code anchors and hook RVAs:
    //   original GTA6 1.0.2.1 / LMB: 0xB06D000
    //   Darner native image:        0xB073000
    // The four anchors above are the primary identity check. If readable,
    // just verify that the candidate starts with a plausible PE image.
    if let Some(mz) = safe_read::<u16>(base) {
        if mz != 0x5A4D {
            return false;
        }
        if let Some(e_lfanew) = safe_read::<u32>(base + 0x3C) {
            let nt = base.wrapping_add(e_lfanew as usize);
            if let Some(sig) = safe_read::<u32>(nt) {
                if sig != 0x0000_4550 {
                    return false;
                }
            }
        }
    }
    true
}

fn scan_game_base_once() -> Option<usize> {
    let main_mod = unsafe { GetModuleHandleW(std::ptr::null()) as usize };
    // Fast probe of the standard preferred 64-bit image base.
    if validate_game_base(0x1_4000_0000) {
        return Some(0x1_4000_0000);
    }
    // A launcher may execute the game image as its own main module (Darner),
    // so check it explicitly before walking all committed regions.
    if main_mod >= 0x10000 && validate_game_base(main_mod) {
        return Some(main_mod);
    }
    let mut cur: usize = 0x10000;
    let mut mbi = unsafe { std::mem::zeroed::<MEMORY_BASIC_INFORMATION>() };
    let max_addr: usize = 0x0000_7FFF_FFFF_0000;
    let mut probed = 0usize;
    let mut last_alloc = 0usize;
    while cur < max_addr && probed < 524_288 {
        probed += 1;
        let n = unsafe {
            VirtualQuery(
                cur as *const c_void,
                &mut mbi,
                std::mem::size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if n == 0 || mbi.RegionSize == 0 {
            break;
        }
        let rb = mbi.BaseAddress as usize;
        let ab = mbi.AllocationBase as usize;
        let readable = mbi.State == MEM_COMMIT
            && (mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD)) == 0
            && mbi.Protect != 0;
        if readable {
            if ab != last_alloc {
                last_alloc = ab;
                if ab >= 0x10000 && validate_game_base(ab) {
                    return Some(ab);
                }
            }
            if rb != ab && rb >= 0x10000 && (rb & 0xFFFF) == 0 && validate_game_base(rb) {
                return Some(rb);
            }
        }
        let next = rb.saturating_add(mbi.RegionSize);
        if next <= cur {
            break;
        }
        cur = next;
    }
    None
}

unsafe extern "system" fn boot_thread(_param: *mut c_void) -> u32 {
    let hinst = HINST.load(Ordering::Relaxed);
    config::init_dirs(hinst);
    config::init_language();
    config::load_config();
    let _ = std::fs::write(config::log_path(), ""); // fresh log for this run
    config::log_line(&format!(
        "==== Fire without screen shake standalone starting pid={} version={} ====",
        std::process::id(),
        env!("CARGO_PKG_VERSION")
    ));
    config::log_line(&format!(
        "config: recoil_spread={} screen_shake={} reticle_shake={} dir={}",
        config::MOD_RECOIL_SPREAD.load(Ordering::Relaxed),
        config::MOD_SCREEN_SHAKE.load(Ordering::Relaxed),
        config::MOD_RETICLE_SHAKE.load(Ordering::Relaxed),
        config::mod_dir().display()
    ));
    config::log_line(&format!(
        "ui_language={}",
        if config::is_zh() { "zh" } else { "en" }
    ));
    config::log_line(&format!(
        "build: version={} camera_kick_mode=writer_clamp rich_log=3",
        env!("CARGO_PKG_VERSION")
    ));
    config::log_line(
        "log fields: raw_pre=kick fields before hold; baseline=held pre-shot values; delta_pre=raw_pre-baseline; raw_post=fields after orig; delta_post=raw_post-baseline; game_would=value game writer tried to store before writer clamp; game_delta=game_would-baseline; game_max_delta=release metric from writer would-be values; writer_writes/writer_clamped=source writer hook hit counts; elapsed_ms=time since last shot",
    );

    let mut attempts = 0u32;
    let base = loop {
        if let Some(b) = scan_game_base_once() {
            break b;
        }
        attempts += 1;
        if attempts == 1 || attempts % 20 == 0 {
            config::log_line(&format!("waiting for GTA6 1.0.2.1 image base... attempt {attempts}"));
        }
        std::thread::sleep(std::time::Duration::from_millis(500));
    };
    let image_size = game_image_size(base).unwrap_or(0);
    config::log_line(&format!(
        "found game image base={base:#x} size_of_image={image_size:#x}"
    ));

    let report = hooks::install_all(base as u64, LOCAL_PLAYER_PED_RVA);
    config::log_line(&format!(
        "hooks summary: shot={} cam_eval={} cam_kick_writer={} cam_node={} cam_shake={} aim_quat={} reticle={} fov={}",
        report.shot,
        report.cam_eval,
        report.cam_kick_writer,
        report.cam_node,
        report.cam_shake,
        report.aim_quat,
        report.reticle,
        report.fov
    ));

    tick::set_game_base(base as u64);
    let _ = std::thread::Builder::new()
        .name("FireNoShakeMenu".into())
        .spawn(menu::run_menu_thread);
    config::log_line("startup complete");
    0
}

#[no_mangle]
pub extern "system" fn DllMain(hinst: *mut c_void, reason: u32, reserved: *mut c_void) -> i32 {
    if reason == 1 {
        // DLL_PROCESS_ATTACH: strictly loader-lock safe (only atomics + CreateThread).
        HINST.store(hinst as usize, Ordering::Relaxed);
        if !BOOT_STARTED.swap(true, Ordering::AcqRel) {
            unsafe {
                let _ = CreateThread(
                    std::ptr::null(),
                    0,
                    Some(boot_thread),
                    std::ptr::null(),
                    0,
                    std::ptr::null_mut(),
                );
            }
        }
    } else if reason == 0 && reserved.is_null() {
        // DLL_PROCESS_DETACH: avoid blocking/loader-lock risky work; OS is tearing us down.
    }
    1
}

#[no_mangle]
pub extern "system" fn FireWithoutScreenShakeMarker() -> u32 {
    0x46575353 // "FWSS"
}
