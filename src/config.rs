use std::fs::{self, OpenOptions};
use std::io::Write;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::OnceLock;

use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::System::LibraryLoader::GetModuleFileNameW;

pub static MOD_RECOIL_SPREAD: AtomicBool = AtomicBool::new(true); // 1: 后坐力抬升 + 准星扩散 + 子弹散布（合并）
pub static MOD_SCREEN_SHAKE: AtomicBool = AtomicBool::new(true); // 2: 消除屏幕抖动
pub static MOD_RETICLE_SHAKE: AtomicBool = AtomicBool::new(true); // 3: 消除准星抖动

static UI_ZH: AtomicBool = AtomicBool::new(true);

pub fn init_language() {
    // Optional test override: FWSS_LANG=zh|en; otherwise follow Windows display language.
    let zh = match std::env::var("FWSS_LANG") {
        Ok(v) if v.eq_ignore_ascii_case("en") => false,
        Ok(v) if v.eq_ignore_ascii_case("zh") => true,
        _ => {
            let lang_id = unsafe { GetUserDefaultUILanguage() };
            let primary = lang_id & 0x03FF;
            match primary {
                // Simplified and Traditional Chinese (zh-CN / zh-SG / zh-TW / zh-HK / zh-MO ...).
                0x04 => true,
                // English.
                0x09 => false,
                // All other system languages default to English.
                _ => false,
            }
        }
    };
    UI_ZH.store(zh, Ordering::Relaxed);
}

#[inline]
pub fn is_zh() -> bool {
    UI_ZH.load(Ordering::Relaxed)
}

static MOD_DIR: OnceLock<PathBuf> = OnceLock::new();
static INIT_LOG: OnceLock<()> = OnceLock::new();

pub fn init_dirs(hinst: usize) {
    let _ = MOD_DIR.get_or_init(|| {
        let mut buf = vec![0u16; 1024];
        let n = unsafe {
            GetModuleFileNameW(hinst as *mut std::ffi::c_void, buf.as_mut_ptr(), buf.len() as u32)
        } as usize;
        if n > 0 && n < buf.len() {
            let s = String::from_utf16_lossy(&buf[..n]);
            let p = PathBuf::from(s);
            if let Some(dir) = p.parent() {
                return dir.to_path_buf();
            }
        }
        std::env::current_exe()
            .ok()
            .and_then(|p| p.parent().map(|d| d.to_path_buf()))
            .unwrap_or_else(|| PathBuf::from("."))
    });
    let _ = INIT_LOG.get_or_init(|| {});
}

pub fn mod_dir() -> PathBuf {
    MOD_DIR
        .get()
        .cloned()
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn ini_path() -> PathBuf {
    mod_dir().join("FireWithoutScreenShake.ini")
}

pub fn log_path() -> PathBuf {
    mod_dir().join("FireWithoutScreenShake.log")
}

pub fn log_line(msg: &str) {
    let path = log_path();
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let _ = writeln!(f, "[Fire without screen shake] {msg}");
        let _ = f.flush();
    }
}

pub fn parse_bool(s: &str) -> Option<bool> {
    match s.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

pub fn load_config() {
    let path = ini_path();
    let Ok(text) = fs::read_to_string(&path) else {
        // No config yet -> keep defaults (all 3 ON) and write a fresh template.
        save_config();
        return;
    };
    let mut has_new_key = false;
    for raw in text.lines() {
        let line = raw.split(['#', ';']).next().unwrap_or("").trim();
        if line.is_empty() || line.starts_with('[') {
            continue;
        }
        let Some((k, v)) = line.split_once('=') else {
            continue;
        };
        let Some(b) = parse_bool(v) else { continue };
        match k.trim().to_ascii_lowercase().as_str() {
            "recoil_spread" => {
                has_new_key = true;
                MOD_RECOIL_SPREAD.store(b, Ordering::Relaxed);
            }
            // Legacy 4-module key: old "accurate" maps to the merged module.
            "accurate" => MOD_RECOIL_SPREAD.store(b, Ordering::Relaxed),
            "screen_shake" => MOD_SCREEN_SHAKE.store(b, Ordering::Relaxed),
            "reticle_shake" => MOD_RETICLE_SHAKE.store(b, Ordering::Relaxed),
            _ => {}
        }
    }
    if !has_new_key {
        // Migrate old 4-module INI to the new 3-module template.
        save_config();
    }
}

pub fn save_config() {
    let path = ini_path();
    let text = if is_zh() {
        format!(
            "; Fire without screen shake 独立模组配置（作者：yuroBH，true = 开启，false = 关闭）\r\n\
             [modules]\r\n\
             ; 1. 超级精准（连射不抬枪 / 准星不扩圈 / 弹道不散）\r\n\
             recoil_spread={}\r\n\
             ; 2. 消除屏幕抖动（镜头晃动 + FOV 稳定）\r\n\
             screen_shake={}\r\n\
             ; 3. 消除准星抖动（HUD 准星不跳动）\r\n\
             reticle_shake={}\r\n",
            MOD_RECOIL_SPREAD.load(Ordering::Relaxed),
            MOD_SCREEN_SHAKE.load(Ordering::Relaxed),
            MOD_RETICLE_SHAKE.load(Ordering::Relaxed)
        )
    } else {
        format!(
            "; Fire without screen shake config (author: yuroBH; true = ON, false = OFF)\r\n\
             [modules]\r\n\
             ; 1. Super Accuracy (no recoil climb / no reticle bloom / no bullet spread)\r\n\
             recoil_spread={}\r\n\
             ; 2. No Screen Shake (no camera sway / stable FOV)\r\n\
             screen_shake={}\r\n\
             ; 3. No Reticle Shake (no HUD reticle sway)\r\n\
             reticle_shake={}\r\n",
            MOD_RECOIL_SPREAD.load(Ordering::Relaxed),
            MOD_SCREEN_SHAKE.load(Ordering::Relaxed),
            MOD_RETICLE_SHAKE.load(Ordering::Relaxed)
        )
    };
    let _ = fs::write(path, text);
}

pub fn set_flag(idx: usize, on: bool) {
    match idx {
        0 => MOD_RECOIL_SPREAD.store(on, Ordering::Relaxed),
        1 => MOD_SCREEN_SHAKE.store(on, Ordering::Relaxed),
        2 => MOD_RETICLE_SHAKE.store(on, Ordering::Relaxed),
        _ => return,
    }
    save_config();
}

pub fn get_flag(idx: usize) -> bool {
    match idx {
        0 => MOD_RECOIL_SPREAD.load(Ordering::Relaxed),
        1 => MOD_SCREEN_SHAKE.load(Ordering::Relaxed),
        2 => MOD_RETICLE_SHAKE.load(Ordering::Relaxed),
        _ => false,
    }
}

pub fn toggle_flag(idx: usize) {
    let v = !get_flag(idx);
    set_flag(idx, v);
    let names = if is_zh() {
        ["超级精准", "消除屏幕抖动", "消除准星抖动"]
    } else {
        ["Super Accuracy", "No Screen Shake", "No Reticle Shake"]
    };
    log_line(&format!("module[{}] {} = {}", idx + 1, names[idx], if v { "ON" } else { "OFF" }));
}