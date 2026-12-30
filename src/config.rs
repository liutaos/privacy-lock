use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::fs;
use std::path::PathBuf;
use windows::core::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::win::to_wide;

/// PIN 最少位数，不设上限（用户可自定更长）
pub const MIN_PIN_LEN: usize = 4;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Config {
    /// 失焦后遮挡受保护窗口
    pub lock_on_blur: bool,
    /// 会话制：输一次 PIN 放行全部受保护窗口，直到手动锁定或空闲锁定
    #[serde(default = "default_session_unlock")]
    pub session_unlock: bool,
    /// 失焦延迟（秒），0 = 立即
    pub blur_delay_sec: u32,
    /// 长时间无操作自动锁定
    pub lock_on_idle: bool,
    /// 空闲时长（分钟）
    pub idle_minutes: u32,
    /// 受保护进程名（不含 .exe，不区分大小写）
    pub protected_processes: Vec<String>,
    /// 开机自启
    pub start_with_windows: bool,
    /// PIN 的 SHA-256 十六进制；为空表示首次运行需设置
    pub pin_hash: String,
    /// 自定义遮罩背景图片路径（留空 = 纯色/毛玻璃）
    #[serde(default)]
    pub background_image: String,
    /// 背景图高斯模糊半径（0-30）
    #[serde(default = "default_blur")]
    pub background_blur: u32,
    /// 背景暗化百分比（0-90），保证文字可读与防窥
    #[serde(default = "default_dim")]
    pub background_dim: u32,
    /// 启用 Acrylic 毛玻璃（无背景图时透出背后模糊画面）
    #[serde(default = "default_acrylic")]
    pub acrylic: bool,
    /// 遮罩底色 RGB 十六进制，如 "10131B"
    #[serde(default = "default_bg_color")]
    pub background_color: String,
    /// 立即锁定全局快捷键，如 "Ctrl+Alt+L"；留空 = 禁用
    #[serde(default = "default_hotkey_lock")]
    pub hotkey_lock: String,
    /// 打开设置全局快捷键，如 "Ctrl+Alt+S"；留空 = 禁用
    #[serde(default = "default_hotkey_settings")]
    pub hotkey_settings: String,
    #[serde(default = "default_hotkey_unlock")]
    pub hotkey_unlock: String,
}

fn default_session_unlock() -> bool { true }
fn default_blur() -> u32 { 12 }
fn default_dim() -> u32 { 60 }
fn default_acrylic() -> bool { true }
fn default_bg_color() -> String { "10131B".into() }
fn default_hotkey_lock() -> String { "Ctrl+Alt+Shift+L".into() }
fn default_hotkey_settings() -> String { "Ctrl+Alt+Shift+S".into() }
fn default_hotkey_unlock() -> String { "Ctrl+Alt+Shift+U".into() }

/// 与 Win32 MOD_ALT / MOD_CONTROL / MOD_SHIFT / MOD_WIN 一致
pub const HK_ALT: u32 = 0x0001;
pub const HK_CONTROL: u32 = 0x0002;
pub const HK_SHIFT: u32 = 0x0004;
pub const HK_WIN: u32 = 0x0008;

fn vk_name(vk: u32) -> Option<&'static str> {
    match vk {
        0x30..=0x39 | 0x41..=0x5A => None, // 数字/字母单独处理
        0x70..=0x7B => None,               // F1..F12 单独处理
        0x20 => Some("Space"),
        0x0D => Some("Enter"),
        0x1B => Some("Esc"),
        0x09 => Some("Tab"),
        0x08 => Some("Backspace"),
        0x24 => Some("Home"),
        0x23 => Some("End"),
        0x2D => Some("Insert"),
        0x2E => Some("Delete"),
        0x21 => Some("PgUp"),
        0x22 => Some("PgDn"),
        0x25 => Some("Left"),
        0x26 => Some("Up"),
        0x27 => Some("Right"),
        0x28 => Some("Down"),
        0x14 => Some("CapsLock"),
        0x90 => Some("NumLock"),
        0xBA => Some(";"),
        0xBB => Some("="),
        0xBC => Some(","),
        0xBD => Some("-"),
        0xBE => Some("."),
        0xBF => Some("/"),
        0xC0 => Some("`"),
        0xDB => Some("["),
        0xDC => Some("\\"),
        0xDD => Some("]"),
        0xDE => Some("'"),
        _ => None,
    }
}

/// 虚拟键码转可读键名（用于录制快捷键）
pub fn vk_label(vk: u32) -> Option<String> {
    if (0x41..=0x5A).contains(&vk) {
        return Some(((vk as u8) as char).to_string());
    }
    if (0x30..=0x39).contains(&vk) {
        return Some(((vk as u8) as char).to_string());
    }
    if (0x70..=0x7B).contains(&vk) {
        return Some(format!("F{}", vk - 0x6F));
    }
    vk_name(vk).map(str::to_string)
}

/// 修饰键位 + 虚拟键码转标准显示串
pub fn format_hotkey(mods: u32, vk: u32) -> Option<String> {
    let mut s = String::new();
    if mods & HK_CONTROL != 0 { s.push_str("Ctrl+"); }
    if mods & HK_ALT != 0 { s.push_str("Alt+"); }
    if mods & HK_SHIFT != 0 { s.push_str("Shift+"); }
    if mods & HK_WIN != 0 { s.push_str("Win+"); }
    if mods == 0 { return None; }
    s.push_str(&vk_label(vk)?);
    Some(s)
}

fn key_vk(p: &str) -> Option<u32> {
    if p.len() == 1 {
        let c = p.chars().next()?.to_ascii_uppercase();
        let code = c as u32;
        if (0x30..=0x39).contains(&code) || (0x41..=0x5A).contains(&code) {
            return Some(code);
        }
        return match p {
            ";" => Some(0xBA), "=" => Some(0xBB), "," => Some(0xBC),
            "-" => Some(0xBD), "." => Some(0xBE), "/" => Some(0xBF),
            "`" => Some(0xC0), "[" => Some(0xDB), "\\" => Some(0xDC),
            "]" => Some(0xDD), "'" => Some(0xDE),
            _ => None,
        };
    }
    let low = p.to_ascii_lowercase();
    match low.as_str() {
        "space" => Some(0x20), "enter" => Some(0x0D), "esc" | "escape" => Some(0x1B),
        "tab" => Some(0x09), "backspace" => Some(0x08),
        "home" => Some(0x24), "end" => Some(0x23), "insert" => Some(0x2D),
        "delete" => Some(0x2E), "pgup" | "pageup" => Some(0x21),
        "pgdn" | "pagedown" => Some(0x22),
        "left" => Some(0x25), "up" => Some(0x26),
        "right" => Some(0x27), "down" => Some(0x28),
        "capslock" => Some(0x14), "numlock" => Some(0x90),
        _ => low.strip_prefix('f')
            .and_then(|n| n.parse::<u32>().ok())
            .filter(|n| (1..=12).contains(n))
            .map(|n| 0x6F + n),
    }
}

/// 解析 "Ctrl+Alt+L" 之类的快捷键串；必须包含至少一个修饰键和一个主键
pub fn parse_hotkey(s: &str) -> Option<(u32, u32)> {
    let parts: Vec<&str> = s.split('+').map(str::trim).filter(|p| !p.is_empty()).collect();
    if parts.len() < 2 { return None; }
    let mut mods = 0u32;
    let mut vk = 0u32;
    for (i, p) in parts.iter().enumerate() {
        let m = match p.to_ascii_lowercase().as_str() {
            "ctrl" | "control" => HK_CONTROL,
            "alt" => HK_ALT,
            "shift" => HK_SHIFT,
            "win" | "meta" | "super" => HK_WIN,
            _ => 0,
        };
        if m != 0 {
            mods |= m;
            continue;
        }
        if i + 1 != parts.len() { return None; }
        vk = key_vk(p)?;
    }
    if mods == 0 || vk == 0 { return None; }
    Some((mods, vk))
}

impl Default for Config {
    fn default() -> Self {
        Self {
            lock_on_blur: true,
            session_unlock: default_session_unlock(),
            blur_delay_sec: 0,
            lock_on_idle: true,
            idle_minutes: 5,
            // 不预置未安装程序；由设置界面扫描本机已安装程序后用户自行勾选
            protected_processes: Vec::new(),
            start_with_windows: false,
            pin_hash: String::new(),
            background_image: String::new(),
            background_blur: default_blur(),
            background_dim: default_dim(),
            acrylic: true,
            background_color: default_bg_color(),
            hotkey_lock: default_hotkey_lock(),
            hotkey_settings: default_hotkey_settings(),
            hotkey_unlock: default_hotkey_unlock(),
        }
    }
}

fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(|d| d.to_path_buf()))
        .unwrap_or_else(|| PathBuf::from("."))
}

pub fn config_path() -> PathBuf {
    exe_dir().join("privacy-lock.json")
}

impl Config {
    pub fn load() -> Self {
        let path = config_path();
        let bak = path.with_extension("json.bak");
        match fs::read_to_string(&path) {
            Ok(text) => match serde_json::from_str(&text) {
                Ok(cfg) => cfg,
                Err(_) => {
                    // 主配置损坏：先尝试从上一份有效备份恢复
                    if let Ok(btext) = fs::read_to_string(&bak) {
                        if let Ok(cfg) = serde_json::from_str::<Self>(&btext) {
                            let _ = cfg.save();
                            return cfg;
                        }
                    }
                    // 无有效备份：保留损坏文件供排查，不静默覆盖，并明确告警
                    unsafe {
                        let msg = to_wide("配置文件 privacy-lock.json 损坏且无有效备份，已使用默认配置。\nPIN 与受保护程序需重新设置，原损坏文件已保留。");
                        let title = to_wide("隐私锁 · 配置异常");
                        let _ = MessageBoxW(None, PCWSTR(msg.as_ptr()), PCWSTR(title.as_ptr()), MESSAGEBOX_STYLE(MB_OK.0 | MB_ICONWARNING.0));
                    }
                    Self::default()
                }
            },
            Err(_) => {
                let cfg = Self::default();
                let _ = cfg.save();
                cfg
            }
        }
    }

    /// 原子写 + 保留上一份有效配置备份，避免断电/崩溃写坏配置导致静默重置
    pub fn save(&self) -> std::io::Result<()> {
        let path = config_path();
        if let Ok(old) = fs::read(&path) {
            if serde_json::from_slice::<Self>(&old).is_ok() {
                let _ = fs::write(path.with_extension("json.bak"), old);
            }
        }
        let text = serde_json::to_string_pretty(self).unwrap();
        let tmp = path.with_extension("json.tmp");
        fs::write(&tmp, text)?;
        fs::rename(&tmp, path)
    }

    pub fn is_protected(&self, process_name: &str) -> bool {
        let lower = process_name.to_ascii_lowercase();
        let base = lower.strip_suffix(".exe").unwrap_or(&lower);
        self.protected_processes.iter().any(|p| {
            let p = p.trim().to_ascii_lowercase();
            let p = p.strip_suffix(".exe").unwrap_or(&p);
            !p.is_empty() && (p == base || base.starts_with(&format!("{p}_")) || base == format!("{p}app"))
        })
    }

    pub fn verify_pin(&self, pin: &str) -> bool {
        if self.pin_hash.is_empty() {
            return false;
        }
        hash_pin(pin).eq_ignore_ascii_case(&self.pin_hash)
    }

    pub fn set_pin(&mut self, pin: &str) {
        self.pin_hash = hash_pin(pin);
    }
}

pub fn hash_pin(pin: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(b"privacy-lock-v1:");
    hasher.update(pin.as_bytes());
    hex::encode(hasher.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pin_set_and_verify() {
        let mut cfg = Config::default();
        assert!(!cfg.verify_pin("1234")); // 首次未设 PIN
        cfg.set_pin("1234");
        assert!(cfg.verify_pin("1234"));
        assert!(!cfg.verify_pin("9999"));
        assert_ne!(cfg.pin_hash, "1234"); // 不存明文
    }

    #[test]
    fn process_name_matching() {
        let cfg = Config {
            protected_processes: vec!["WeChat".into(), "chrome.exe".into()],
            ..Default::default()
        };
        assert!(cfg.is_protected("WeChat.exe"));
        assert!(cfg.is_protected("wechat"));
        assert!(cfg.is_protected("chrome.exe"));
        assert!(cfg.is_protected("Chrome"));
        assert!(!cfg.is_protected("explorer.exe"));
    }

    #[test]
    fn old_config_compatibility() {
        let old = r#"{"lock_on_blur":true,"blur_delay_sec":0,"lock_on_idle":true,"idle_minutes":5,"protected_processes":["Weixin"],"start_with_windows":false,"pin_hash":""}"#;
        let cfg: Config = serde_json::from_str(old).unwrap();
        assert_eq!(cfg.protected_processes, vec!["Weixin"]);
        assert!(cfg.acrylic);
        assert_eq!(cfg.background_blur, 12);
        assert_eq!(cfg.background_dim, 60);
        assert_eq!(cfg.background_color, "10131B");
        assert!(cfg.session_unlock);
        assert_eq!(cfg.hotkey_lock, "Ctrl+Alt+Shift+L");
        assert_eq!(cfg.hotkey_settings, "Ctrl+Alt+Shift+S");
        assert_eq!(cfg.hotkey_unlock, "Ctrl+Alt+Shift+U");
        assert!(Config::default().protected_processes.is_empty());
    }

    #[test]
    fn hotkey_parse_and_format() {
        assert_eq!(parse_hotkey("Ctrl+Alt+L"), Some((HK_CONTROL | HK_ALT, 0x4C)));
        assert_eq!(parse_hotkey("win + shift + F12"), Some((HK_WIN | HK_SHIFT, 0x7B)));
        assert_eq!(parse_hotkey("Ctrl+Space"), Some((HK_CONTROL, 0x20)));
        assert_eq!(parse_hotkey("Ctrl+-"), Some((HK_CONTROL, 0xBD)));
        assert_eq!(parse_hotkey("L"), None); // 不允许无修饰键的全局热键
        assert_eq!(parse_hotkey(""), None);
        assert_eq!(format_hotkey(HK_CONTROL | HK_ALT, 0x4C).as_deref(), Some("Ctrl+Alt+L"));
        assert_eq!(format_hotkey(HK_WIN | HK_SHIFT, 0x7B).as_deref(), Some("Shift+Win+F12"));
        assert_eq!(format_hotkey(0, 0x4C), None);
    }
}
