use std::ffi::c_void;
use std::mem::size_of;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use windows_sys::Win32::System::Memory::{
    VirtualAlloc, VirtualFree, VirtualProtect, VirtualQuery, MEMORY_BASIC_INFORMATION, MEM_COMMIT,
    MEM_RELEASE, MEM_RESERVE, PAGE_EXECUTE_READ, PAGE_EXECUTE_READWRITE, PAGE_EXECUTE_WRITECOPY,
    PAGE_GUARD, PAGE_NOACCESS, PAGE_READONLY, PAGE_READWRITE, PAGE_WRITECOPY,
};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

const PROCESS_ACCESS_FLAGS: u32 = 0x1FF; // mask off PAGE_NOCACHE / PAGE_WRITECOMBINE / PAGE_TARGETS_*

#[inline]
fn base_protect(p: u32) -> u32 {
    p & PROCESS_ACCESS_FLAGS
}

/// Validates that `[addr, addr + len)` is committed and readable in the current process.
pub fn is_readable_range(addr: usize, len: usize) -> bool {
    if addr < 0x10000 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut cur = addr;
    let mut steps = 0u32;
    while cur < end && steps < 64 {
        steps += 1;
        let mut mbi = unsafe { std::mem::zeroed::<MEMORY_BASIC_INFORMATION>() };
        let n = unsafe {
            VirtualQuery(
                cur as *const c_void,
                &mut mbi,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if n == 0 || mbi.State != MEM_COMMIT {
            return false;
        }
        if mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD) != 0 {
            return false;
        }
        let prot = base_protect(mbi.Protect);
        let readable = matches!(
            prot,
            PAGE_READONLY
                | PAGE_READWRITE
                | PAGE_WRITECOPY
                | PAGE_EXECUTE_READ
                | PAGE_EXECUTE_READWRITE
                | PAGE_EXECUTE_WRITECOPY
        );
        if !readable {
            return false;
        }
        let reg_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if reg_end <= cur {
            return false;
        }
        cur = reg_end;
    }
    cur >= end
}

/// Validates that `[addr, addr + len)` is committed and writable in the current process.
pub fn is_writable_range(addr: usize, len: usize) -> bool {
    if addr < 0x10000 || len == 0 {
        return false;
    }
    let Some(end) = addr.checked_add(len) else {
        return false;
    };
    let mut cur = addr;
    let mut steps = 0u32;
    while cur < end && steps < 64 {
        steps += 1;
        let mut mbi = unsafe { std::mem::zeroed::<MEMORY_BASIC_INFORMATION>() };
        let n = unsafe {
            VirtualQuery(
                cur as *const c_void,
                &mut mbi,
                size_of::<MEMORY_BASIC_INFORMATION>(),
            )
        };
        if n == 0 || mbi.State != MEM_COMMIT {
            return false;
        }
        if mbi.Protect & (PAGE_NOACCESS | PAGE_GUARD) != 0 {
            return false;
        }
        let prot = base_protect(mbi.Protect);
        let writable = matches!(
            prot,
            PAGE_READWRITE | PAGE_WRITECOPY | PAGE_EXECUTE_READWRITE | PAGE_EXECUTE_WRITECOPY
        );
        if !writable {
            return false;
        }
        let reg_end = (mbi.BaseAddress as usize).saturating_add(mbi.RegionSize);
        if reg_end <= cur {
            return false;
        }
        cur = reg_end;
    }
    cur >= end
}

pub fn safe_read<T: Copy>(addr: usize) -> Option<T> {
    if !is_readable_range(addr, size_of::<T>()) {
        return None;
    }
    Some(unsafe { std::ptr::read_unaligned(addr as *const T) })
}

pub fn safe_write<T: Copy>(addr: usize, val: T) -> bool {
    if !is_writable_range(addr, size_of::<T>()) {
        return false;
    }
    unsafe { std::ptr::write_unaligned(addr as *mut T, val) };
    true
}

pub fn safe_read_bytes(addr: usize, dst: &mut [u8]) -> bool {
    if dst.is_empty() || !is_readable_range(addr, dst.len()) {
        return false;
    }
    unsafe { std::ptr::copy_nonoverlapping(addr as *const u8, dst.as_mut_ptr(), dst.len()) };
    true
}

pub fn safe_write_bytes(addr: usize, src: &[u8]) -> bool {
    if src.is_empty() || !is_writable_range(addr, src.len()) {
        return false;
    }
    unsafe { std::ptr::copy_nonoverlapping(src.as_ptr(), addr as *mut u8, src.len()) };
    true
}

/// Raw unaligned read; caller must have validated the containing range once with
/// `is_readable_range` (avoids one VirtualQuery per scalar field).
#[inline]
pub unsafe fn read_raw<T: Copy>(addr: usize) -> T {
    unsafe { std::ptr::read_unaligned(addr as *const T) }
}

/// Raw unaligned write; caller must have validated the containing range once with
/// `is_writable_range`.
#[inline]
pub unsafe fn write_raw<T: Copy>(addr: usize, val: T) {
    unsafe { std::ptr::write_unaligned(addr as *mut T, val) };
}

/// Allocates a 4 KiB RWX page within ±2 GiB of `anchor` for a rel32 jump stub.
pub fn alloc_near(anchor: usize) -> Option<*mut u8> {
    const STEP: usize = 0x10_0000;
    const MAX_DIST: usize = 0x7000_0000;
    let aligned = anchor & !0xFFFF;
    let mut dist = STEP;
    while dist <= MAX_DIST {
        for cand in [aligned.saturating_sub(dist), aligned.saturating_add(dist)] {
            if cand < 0x10000 {
                continue;
            }
            let ptr = unsafe {
                VirtualAlloc(
                    cand as *const c_void,
                    4096,
                    MEM_COMMIT | MEM_RESERVE,
                    PAGE_EXECUTE_READWRITE,
                )
            };
            if !ptr.is_null() {
                let p = ptr as usize;
                let rel = (p as isize) - ((anchor + 5) as isize);
                if i32::try_from(rel).is_ok() {
                    return Some(ptr.cast::<u8>());
                }
                unsafe {
                    let _ = VirtualFree(ptr, 0, MEM_RELEASE);
                }
            }
        }
        dist += STEP;
    }
    None
}

pub fn alloc_rwx_page() -> Option<*mut u8> {
    let ptr = unsafe {
        VirtualAlloc(
            std::ptr::null(),
            4096,
            MEM_COMMIT | MEM_RESERVE,
            PAGE_EXECUTE_READWRITE,
        )
    };
    if ptr.is_null() {
        None
    } else {
        Some(ptr.cast::<u8>())
    }
}

pub fn flush_icache(addr: *const u8, len: usize) {
    unsafe {
        let _ = windows_sys::Win32::System::Diagnostics::Debug::FlushInstructionCache(
            GetCurrentProcess(),
            addr.cast(),
            len,
        );
    }
}

pub fn make_rwx(addr: usize, len: usize) -> Option<u32> {
    let mut old = 0u32;
    let ok = unsafe {
        VirtualProtect(addr as *const c_void, len, PAGE_EXECUTE_READWRITE, &mut old)
    };
    if ok == 0 {
        None
    } else {
        Some(old)
    }
}

pub fn restore_protect(addr: usize, len: usize, prot: u32) {
    let mut tmp = 0u32;
    unsafe {
        let _ = VirtualProtect(addr as *const c_void, len, prot, &mut tmp);
    }
}

pub struct ActiveInlineHookN<const N: usize> {
    target: usize,
    orig_bytes: [u8; N],
    trampoline: *mut u8,
}

unsafe impl<const N: usize> Send for ActiveInlineHookN<N> {}

/// Installs a 14-byte absolute indirect jump (`FF 25 00 00 00 00` + addr64) padded with NOPs
/// after verifying the complete RIP-free prologue bytes `[u8; N]`.
pub fn install_inline_hook_n<const N: usize>(
    target: usize,
    expected_prologue: &[u8; N],
    detour: usize,
    slot: &mut Option<ActiveInlineHookN<N>>,
    trampoline_out: &AtomicU64,
) -> Result<(), &'static str> {
    const { assert!(N >= 14 && N <= 32); }
    if slot.is_some() {
        return Ok(());
    }
    if target < 0x10000 {
        return Err("target address invalid");
    }
    let Some(cur) = safe_read::<[u8; N]>(target) else {
        return Err("target prologue unreadable");
    };
    if &cur != expected_prologue {
        return Err("target prologue bytes mismatch");
    }
    let tramp = match alloc_rwx_page() {
        Some(p) => p,
        None => return Err("VirtualAlloc for trampoline failed"),
    };
    let ret_addr = (target + N) as u64;
    let mut tbuf = [0x90u8; 48];
    tbuf[0..N].copy_from_slice(expected_prologue);
    tbuf[N..N + 6].copy_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]);
    tbuf[N + 6..N + 14].copy_from_slice(&ret_addr.to_le_bytes());
    let total_len = N + 14;
    unsafe {
        std::ptr::copy_nonoverlapping(tbuf.as_ptr(), tramp, total_len);
    }
    flush_icache(tramp, total_len);
    trampoline_out.store(tramp as usize as u64, Ordering::Release);

    let mut patch = [0x90u8; N];
    patch[0..6].copy_from_slice(&[0xFF, 0x25, 0x00, 0x00, 0x00, 0x00]);
    patch[6..14].copy_from_slice(&(detour as u64).to_le_bytes());

    let Some(old_prot) = make_rwx(target, N) else {
        trampoline_out.store(0, Ordering::Release);
        unsafe {
            let _ = VirtualFree(tramp.cast(), 0, MEM_RELEASE);
        }
        return Err("VirtualProtect on hook target failed");
    };
    unsafe {
        std::ptr::copy_nonoverlapping(patch.as_ptr(), target as *mut u8, N);
    }
    restore_protect(target, N, old_prot);
    flush_icache(target as *const u8, N);
    *slot = Some(ActiveInlineHookN {
        target,
        orig_bytes: *expected_prologue,
        trampoline: tramp,
    });
    Ok(())
}

pub fn uninstall_inline_hook_n<const N: usize>(
    slot: &mut Option<ActiveInlineHookN<N>>,
    trampoline_out: &AtomicU64,
) {
    let Some(h) = slot.take() else {
        return;
    };
    if let Some(old_prot) = make_rwx(h.target, N) {
        unsafe {
            std::ptr::copy_nonoverlapping(h.orig_bytes.as_ptr(), h.target as *mut u8, N);
        }
        restore_protect(h.target, N, old_prot);
        flush_icache(h.target as *const u8, N);
    }
    trampoline_out.store(0, Ordering::Release);
    unsafe {
        let _ = VirtualFree(h.trampoline.cast(), 0, MEM_RELEASE);
    }
}

static START: std::sync::OnceLock<Instant> = std::sync::OnceLock::new();

#[inline]
pub fn monotonic_us() -> u64 {
    let start = START.get_or_init(Instant::now);
    start.elapsed().as_micros() as u64
}