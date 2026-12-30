#![allow(non_snake_case)]

use std::cell::RefCell;
use std::collections::HashMap;
use std::ffi::c_void;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::GdiPlus::{
    FillModeAlternate, FlushIntentionFlush, GpBrush, Status, SmoothingModeAntiAlias,
    PixelOffsetModeHalf, UnitPixel, GdipAddPathArc, GdipClosePathFigure, GdipCreateFromHDC,
    GdipCreatePath, GdipCreatePen1, GdipCreateSolidFill, GdipDeleteBrush, GdipDeleteGraphics,
    GdipDeletePath, GdipDeletePen, GdipDrawLine, GdipDrawPath, GdipFillPath, GdipFlush,
    GdipSetPenEndCap, GdipSetPenStartCap, GdipSetPixelOffsetMode, GdipSetSmoothingMode, LineCapRound,
};
use windows::Win32::System::Registry::*;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::SystemServices::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Controls::Dialogs::*;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{format_hotkey, vk_label, Config, HK_ALT, HK_CONTROL, HK_SHIFT, HK_WIN, MIN_PIN_LEN};
use crate::lock::{run_lock, LockMode};
use crate::render::{clear_backdrop_cache, gplus_init, parse_color};
use crate::shield::ShieldState;
use crate::win::*;

const ID_DELAY: i32 = 301;
const ID_IDLE: i32 = 302;
const ID_PIN: i32 = 303;
const ID_COLOR: i32 = 304;
const ID_SEARCH: i32 = 305;

const W: i32 = 920;
const H: i32 = 820;
const ROW: i32 = 34;

fn cr(r: u8, g: u8, b: u8) -> COLORREF { COLORREF((b as u32) << 16 | (g as u32) << 8 | r as u32) }
const C_BG: COLORREF = COLORREF(0x120D0B);
const C_CARD: COLORREF = COLORREF(0x211814);
const C_INPUT: COLORREF = COLORREF(0x2B201B);
const C_BORDER: COLORREF = COLORREF(0x3B2D26);
const C_TEXT: COLORREF = COLORREF(0xF4ECE8);
const C_MUTED: COLORREF = COLORREF(0xA6938A);
const C_ACCENT: COLORREF = COLORREF(0xFF8B5E);

const UNINSTALL_KEYS: &[(&str, HKEY)] = &[
    (r"Software\Microsoft\Windows\CurrentVersion\Uninstall", HKEY_LOCAL_MACHINE),
    (r"Software\WOW6432Node\Microsoft\Windows\CurrentVersion\Uninstall", HKEY_LOCAL_MACHINE),
    (r"Software\Microsoft\Windows\CurrentVersion\Uninstall", HKEY_CURRENT_USER),
];

const SKIP_EXES: &[&str] = &[
    "uninstall", "unins", "setup", "install", "update", "repair", "redist",
    "crash", "helper", "msiexec", "regsvr", "privacylock", "explorer",
    "powershell", "cmd", "conhost", "runtimebroker", "dllhost", "svchost",
    // 运行时/组件/后台服务，不是用户可交互应用
    "runtime", "webview", "view2", "dotnet", "clr", "vcruntime", "msvcp", "ucrt",
    "svc", "service", "host", "targeting", "sdk", "package", "cache",
];

/// 注册表卸载项里属于运行时/开发组件/系统包的显示名关键词
const SKIP_LABELS: &[&str] = &[
    "runtime", "sdk", "targeting pack", "redistributable", "intellisense",
    "windows desktop", "winrt", "package cache", "hotfix", "security update",
];

/// 仅用于美化已扫描到程序的显示名，不预置任何未安装程序
const DISPLAY_NAMES: &[(&str, &str)] = &[
    ("weixin", "微信"), ("wechat", "微信"), ("weixinappex", "微信内置浏览器"),
    ("wechatappex", "微信网页组件"), ("wxwork", "企业微信"), ("dingtalk", "钉钉"),
    ("qq", "QQ"), ("feishu", "飞书"), ("lark", "飞书"),
    ("chrome", "Google Chrome"), ("msedge", "Microsoft Edge"),
    ("firefox", "Firefox"), ("vivaldi", "Vivaldi"), ("code", "VS Code"),
    ("cloudmusic", "网易云音乐"), ("steam", "Steam"), ("bilibili", "哔哩哔哩"),
    ("telegram", "Telegram"), ("discord", "Discord"),
];

const SWATCHES: &[&str] = &["10131B", "0B1120", "1A1024", "0C1416", "1B1410"];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Act {
    Close,
    Save,
    Cancel,
    ToggleAcrylic,
    PickImage,
    ClearImage,
    SliderBlur,
    SliderDim,
    Swatch(usize),
    ToggleBlur,
    ToggleSession,
    ToggleIdle,
    ToggleAutoRun,
    ToggleProc(usize),
    Scrollbar,
    Refresh,
    HotkeyLock,
    HotkeySettings,
    HotkeyUnlock,
    ClearHotkeyLock,
    ClearHotkeySettings,
    ClearHotkeyUnlock,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum HotkeyTarget { Lock, Settings, Unlock }

#[derive(Clone)]
struct Prog {
    process: String,
    label: String,
}

struct SettingsCtx {
    cfg: Config,
    progs: Vec<Prog>,
    query: String,
    scroll: usize,
    hover: Option<Act>,
    drag: Option<Act>,
    record: Option<HotkeyTarget>,
    done: bool,
    saved: bool,
    brush_input: HBRUSH,
}

thread_local! {
    static HITS: RefCell<Vec<(RECT, Act)>> = RefCell::new(Vec::new());
    static SELF_HW: RefCell<HWND> = RefCell::new(HWND::default());
    static RUNNING: RefCell<Vec<(String, String)>> = RefCell::new(Vec::new());
    static FONTS: RefCell<HashMap<(i32, bool), HFONT>> = RefCell::new(HashMap::new());
    static BRUSHES: RefCell<HashMap<u32, HBRUSH>> = RefCell::new(HashMap::new());
    static PENS: RefCell<HashMap<(u32, i32, bool), HPEN>> = RefCell::new(HashMap::new());
    static REAL_EXES: RefCell<std::collections::HashSet<String>> = RefCell::new(std::collections::HashSet::new());
}

/// 记录本机确实存在的 exe 名（不含扩展名，小写）；列表只放行这些项
fn mark_real(base: &str) {
    if base.len() >= 2 {
        REAL_EXES.with(|s| { s.borrow_mut().insert(base.to_ascii_lowercase()); });
    }
}

fn is_real(base: &str) -> bool {
    REAL_EXES.with(|s| s.borrow().contains(&base.to_ascii_lowercase()))
}

/// 从 DisplayIcon 提取真实文件路径（去掉 ,0 等图标索引）
fn icon_exe_path(s: &str) -> Option<std::path::PathBuf> {
    let p = s.trim().trim_matches('"').split(',').next().unwrap_or("").trim();
    if p.len() < 4 { return None; }
    Some(std::path::PathBuf::from(p))
}

unsafe fn cached_font(size: i32, bold: bool) -> HFONT {
    FONTS.with(|m| {
        let mut g = m.borrow_mut();
        *g.entry((size, bold)).or_insert_with(|| font(size, bold))
    })
}

unsafe fn cached_brush(color: COLORREF) -> HBRUSH {
    BRUSHES.with(|m| {
        let mut g = m.borrow_mut();
        *g.entry(color.0).or_insert_with(|| CreateSolidBrush(color))
    })
}

unsafe fn cached_pen(color: COLORREF, width: i32, null: bool) -> HPEN {
    PENS.with(|m| {
        let mut g = m.borrow_mut();
        *g.entry((color.0, width, null)).or_insert_with(|| {
            if null { CreatePen(PS_NULL, 0, COLORREF(0)) }
            else { CreatePen(PS_SOLID, width, color) }
        })
    })
}

unsafe fn clear_gdi_cache() {
    FONTS.with(|m| for &f in m.borrow().values() { let _ = DeleteObject(HGDIOBJ(f.0)); });
    BRUSHES.with(|m| for &b in m.borrow().values() { let _ = DeleteObject(HGDIOBJ(b.0)); });
    PENS.with(|m| for &p in m.borrow().values() { let _ = DeleteObject(HGDIOBJ(p.0)); });
    FONTS.with(|m| m.borrow_mut().clear());
    BRUSHES.with(|m| m.borrow_mut().clear());
    PENS.with(|m| m.borrow_mut().clear());
}

unsafe fn ctx_from(hwnd: HWND) -> Option<&'static mut SettingsCtx> {
    (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut SettingsCtx).as_mut()
}

fn font(size: i32, bold: bool) -> HFONT {
    unsafe {
        let face = to_wide("Microsoft YaHei UI");
        CreateFontW(
            -size, 0, 0, 0,
            if bold { FW_SEMIBOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
            0, 0, 0, DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY, DEFAULT_PITCH.0 as u32 | FF_SWISS.0 as u32,
            PCWSTR(face.as_ptr()),
        )
    }
}

unsafe fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

fn argb(c: COLORREF) -> u32 {
    let r = c.0 & 0xff;
    let g = (c.0 >> 8) & 0xff;
    let b = (c.0 >> 16) & 0xff;
    0xFF000000 | (r << 16) | (g << 8) | b
}

/// GDI+ 抗锯齿圆角矩形；失败时回退 GDI RoundRect。
/// 小尺寸开关/圆钮用 GDI RoundRect 会有明显锯齿毛刺。
unsafe fn fill_round(hdc: HDC, r: &RECT, radius: i32, color: COLORREF, border: Option<COLORREF>) {
    let fallback = || {
        let brush = cached_brush(color);
        let pen = match border {
            Some(c) => cached_pen(c, 1, false),
            None => cached_pen(COLORREF(0), 0, true),
        };
        let oldb = SelectObject(hdc, HGDIOBJ(brush.0));
        let oldp = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius, radius);
        let _ = SelectObject(hdc, oldb);
        let _ = SelectObject(hdc, oldp);
    };
    if !gplus_init() { fallback(); return; }
    let mut g = std::ptr::null_mut();
    if GdipCreateFromHDC(hdc, &mut g) != Status(0) { fallback(); return; }
    let _ = GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
    let _ = GdipSetPixelOffsetMode(g, PixelOffsetModeHalf);

    let x = r.left as f32;
    let y = r.top as f32;
    let w = (r.right - r.left) as f32;
    let h = (r.bottom - r.top) as f32;
    let d = (radius.max(1) as f32 * 2.0).min(w).min(h);
    let mut path = std::ptr::null_mut();
    if GdipCreatePath(FillModeAlternate, &mut path) == Status(0) {
        let _ = GdipAddPathArc(path, x, y, d, d, 180.0, 90.0);
        let _ = GdipAddPathArc(path, x + w - d, y, d, d, 270.0, 90.0);
        let _ = GdipAddPathArc(path, x + w - d, y + h - d, d, d, 0.0, 90.0);
        let _ = GdipAddPathArc(path, x, y + h - d, d, d, 90.0, 90.0);
        let _ = GdipClosePathFigure(path);
        let mut brush = std::ptr::null_mut();
        if GdipCreateSolidFill(argb(color), &mut brush) == Status(0) {
            let _ = GdipFillPath(g, brush as *mut GpBrush, path);
            let _ = GdipDeleteBrush(brush as *mut GpBrush);
        }
        if let Some(bc) = border {
            let mut pen = std::ptr::null_mut();
            if GdipCreatePen1(argb(bc), 1.0, UnitPixel, &mut pen) == Status(0) {
                let _ = GdipDrawPath(g, pen, path);
                let _ = GdipDeletePen(pen);
            }
        }
        let _ = GdipDeletePath(path);
    }
    let _ = GdipFlush(g, FlushIntentionFlush);
    let _ = GdipDeleteGraphics(g);
}

/// 用两条抗锯齿直线绘制严格居中的关闭 X（文字字形有内置边距，会视觉偏移）
unsafe fn draw_close_x(hdc: HDC, r: &RECT, color: COLORREF) {
    let cx = (r.left + r.right) as f32 / 2.0;
    let cy = (r.top + r.bottom) as f32 / 2.0;
    let d = 4.5;
    if gplus_init() {
        let mut g = std::ptr::null_mut();
        if GdipCreateFromHDC(hdc, &mut g) == Status(0) {
            let _ = GdipSetSmoothingMode(g, SmoothingModeAntiAlias);
            let _ = GdipSetPixelOffsetMode(g, PixelOffsetModeHalf);
            let mut pen = std::ptr::null_mut();
            if GdipCreatePen1(argb(color), 1.6, UnitPixel, &mut pen) == Status(0) {
                let _ = GdipSetPenStartCap(pen, LineCapRound);
                let _ = GdipSetPenEndCap(pen, LineCapRound);
                let _ = GdipDrawLine(g, pen, cx - d, cy - d, cx + d, cy + d);
                let _ = GdipDrawLine(g, pen, cx + d, cy - d, cx - d, cy + d);
                let _ = GdipDeletePen(pen);
            }
            let _ = GdipFlush(g, FlushIntentionFlush);
            let _ = GdipDeleteGraphics(g);
            return;
        }
    }
    let pen = cached_pen(color, 2, false);
    let old = SelectObject(hdc, HGDIOBJ(pen.0));
    let _ = MoveToEx(hdc, (cx - d) as i32, (cy - d) as i32, None);
    let _ = LineTo(hdc, (cx + d) as i32, (cy + d) as i32);
    let _ = MoveToEx(hdc, (cx + d) as i32, (cy - d) as i32, None);
    let _ = LineTo(hdc, (cx - d) as i32, (cy + d) as i32);
    let _ = SelectObject(hdc, old);
}

unsafe fn draw_text(hdc: HDC, r: &RECT, s: &str, size: i32, bold: bool, color: COLORREF, align: DRAW_TEXT_FORMAT) {
    let f = cached_font(size, bold);
    let old = SelectObject(hdc, HGDIOBJ(f.0));
    let _ = SetTextColor(hdc, color);
    let _ = SetBkMode(hdc, TRANSPARENT);
    let mut t = to_wide(s);
    let _ = DrawTextW(hdc, &mut t, r as *const RECT as *mut RECT, align);
    let _ = SelectObject(hdc, old);
}

unsafe fn in_rect(pt: &POINT, r: &RECT) -> bool {
    pt.x >= r.left && pt.x <= r.right && pt.y >= r.top && pt.y <= r.bottom
}

unsafe fn hit(rect: RECT, act: Act) {
    HITS.with(|h| h.borrow_mut().push((rect, act)));
}

unsafe fn draw_check(hdc: HDC, x: i32, y: i32, checked: bool, hover: bool) {
    let r = rect(x, y, 18, 18);
    let bg = if checked { C_ACCENT } else if hover { C_INPUT } else { C_CARD };
    let bd = if checked { C_ACCENT } else { C_BORDER };
    fill_round(hdc, &r, 4, bg, Some(bd));
    if checked {
        let pen = cached_pen(cr(255, 255, 255), 2, false);
        let old = SelectObject(hdc, HGDIOBJ(pen.0));
        let _ = MoveToEx(hdc, x + 4, y + 9, None);
        let _ = LineTo(hdc, x + 8, y + 13);
        let _ = LineTo(hdc, x + 14, y + 5);
        let _ = SelectObject(hdc, old);
    }
}

unsafe fn draw_toggle(hdc: HDC, x: i32, y: i32, on: bool) {
    let r = rect(x, y, 42, 22);
    fill_round(hdc, &r, 11, if on { C_ACCENT } else { C_INPUT }, Some(if on { C_ACCENT } else { C_BORDER }));
    let knob = if on { rect(x + 22, y + 3, 16, 16) } else { rect(x + 3, y + 3, 16, 16) };
    fill_round(hdc, &knob, 8, cr(255, 255, 255), None);
}

unsafe fn draw_slider(hdc: HDC, x: i32, y: i32, w: i32, value: u32, max: u32, accent: bool) {
    let track = rect(x, y + 9, w, 4);
    fill_round(hdc, &track, 2, C_INPUT, None);
    let pct = (value.min(max) as f32 / max.max(1) as f32).clamp(0.0, 1.0);
    let filled = rect(x, y + 9, ((w as f32 * pct).round() as i32).max(4), 4);
    fill_round(hdc, &filled, 2, if accent { C_ACCENT } else { C_MUTED }, None);
    let kx = x + (w as f32 * pct).round() as i32;
    let knob = rect(kx - 7, y + 2, 14, 18);
    fill_round(hdc, &knob, 7, cr(240, 244, 252), Some(C_BORDER));
}

unsafe fn draw_button(hdc: HDC, r: &RECT, label: &str, primary: bool, hover: bool) {
    let bg = if primary {
        if hover { cr(120, 155, 255) } else { C_ACCENT }
    } else if hover { C_BORDER } else { C_INPUT };
    fill_round(hdc, r, 7, bg, if primary { None } else { Some(C_BORDER) });
    draw_text(hdc, r, label, 13, true, if primary { cr(12, 14, 20) } else { C_TEXT },
        DT_CENTER | DT_VCENTER | DT_SINGLELINE);
}

type ProgMap = std::collections::HashMap<String, (String, u8)>;

fn insert_prog(map: &mut ProgMap, base: String, label: &str, prio: u8) {
    if base.len() < 2 || SKIP_EXES.iter().any(|k| base.contains(k)) { return; }
    let clean: String = label.trim().chars().take(32).collect();
    let label = if clean.is_empty() { base.clone() } else { clean };
    match map.get_mut(&base) {
        Some(e) if e.1 >= prio => {}
        Some(e) => { e.0 = label; e.1 = prio; }
        None => { map.insert(base, (label, prio)); }
    }
}

unsafe fn reg_string(key: HKEY, name: &str) -> Option<String> {
    let n = to_wide(name);
    let mut len = 0u32;
    if RegQueryValueExW(key, PCWSTR(n.as_ptr()), None, None, None, Some(&mut len)) != WIN32_ERROR(0) {
        return None;
    }
    if len == 0 || len > 65536 { return None; }
    let mut buf = vec![0u8; len as usize];
    if RegQueryValueExW(key, PCWSTR(n.as_ptr()), None, None, Some(buf.as_mut_ptr()), Some(&mut len)) != WIN32_ERROR(0) {
        return None;
    }
    let wide: Vec<u16> = buf.chunks_exact(2).map(|c| u16::from_le_bytes([c[0], c[1]])).collect();
    Some(String::from_utf16_lossy(&wide).trim_end_matches('\0').to_string())
}

fn norm_exe(s: &str) -> Option<String> {
    let s = s.trim().trim_matches('"').split(',').next().unwrap_or("").trim();
    let file = s.rsplit(['\\', '/']).next().unwrap_or("").trim();
    let base = file.rsplit_once('.').map(|(a, _)| a).unwrap_or(file).to_ascii_lowercase();
    if base.len() < 2 || SKIP_EXES.iter().any(|k| base.contains(k)) { return None; }
    Some(base)
}

/// 扫描注册表卸载项，拿到「已安装程序」的显示名和主程序 exe
unsafe fn reg_scan(map: &mut ProgMap) {
    for (path, root) in UNINSTALL_KEYS {
        let key_path = to_wide(path);
        let mut key = HKEY::default();
        if RegOpenKeyExW(*root, PCWSTR(key_path.as_ptr()), None, KEY_READ, &mut key) != WIN32_ERROR(0) {
            continue;
        }
        let mut idx = 0u32;
        loop {
            let mut name = vec![0u16; 256];
            let mut len = 256u32;
            if RegEnumKeyExW(key, idx, Some(PWSTR(name.as_mut_ptr())), &mut len, None, None, None, None) != WIN32_ERROR(0) {
                break;
            }
            idx += 1;
            let sub_name = String::from_utf16_lossy(&name[..len as usize]);
            let sub_path = to_wide(&format!("{path}\\{sub_name}"));
            let mut sub = HKEY::default();
            if RegOpenKeyExW(*root, PCWSTR(sub_path.as_ptr()), None, KEY_READ, &mut sub) != WIN32_ERROR(0) {
                continue;
            }
            let display = reg_string(sub, "DisplayName").unwrap_or_default();
            let icon = reg_string(sub, "DisplayIcon").unwrap_or_default();
            let _ = RegCloseKey(sub);
            let label = display.trim();
            // 跳过运行时/SDK/补丁等开发组件，它们不是用户要锁的隐私应用
            let low = label.to_ascii_lowercase();
            if SKIP_LABELS.iter().any(|k| low.contains(k)) { continue; }
            // 只认 DisplayIcon 指向的主程序；不再把 InstallLocation 下所有 exe 都套用同一显示名
            if let Some(b) = norm_exe(&icon) {
                // 卸载项可能残留：DisplayIcon 指向的文件不存在则不认
                if icon_exe_path(&icon).map(|p| p.is_file()).unwrap_or(false) {
                    mark_real(&b);
                    insert_prog(map, b, label, 3);
                }
            }
        }
        let _ = RegCloseKey(key);
    }
}

/// 只收目录的主程序 exe：优先与目录名匹配的，否则仅当该目录 exe 很少（≤4）才全收，
/// 避免把运行时/组件目录里几十个服务 exe 当成应用列出来
unsafe fn scan_exe_dir(map: &mut ProgMap, seen: &mut usize, dir: &std::path::Path, label: &str) {
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut exes: Vec<String> = Vec::new();
    for e in entries.flatten().take(60) {
        let p = e.path();
        if !p.is_file() || !p.extension().and_then(|s| s.to_str()).map(|s| s.eq_ignore_ascii_case("exe")).unwrap_or(false) {
            continue;
        }
        if let Some(stem) = p.file_stem().and_then(|s| s.to_str()) {
            exes.push(stem.to_ascii_lowercase());
        }
    }
    if exes.is_empty() { return; }
    let norm_label: String = label.chars()
        .filter(|c| c.is_ascii_alphanumeric())
        .flat_map(|c| c.to_lowercase())
        .collect();
    let matched: Vec<&String> = exes.iter()
        .filter(|b| !norm_label.is_empty() && b.len() >= 3 && (norm_label.contains(b.as_str()) || b.contains(&norm_label)))
        .collect();
    let chosen: Vec<&String> = if !matched.is_empty() {
        matched
    } else if exes.len() <= 4 {
        exes.iter().collect()
    } else {
        Vec::new()
    };
    for b in chosen {
        if *seen > 350 { return; }
        mark_real(b);
        insert_prog(map, b.clone(), label, 1);
        *seen += 1;
    }
}

/// 扫描常见安装目录中的 exe（顶层目录 + 一层子目录，带数量上限防卡顿）
unsafe fn dir_scan(map: &mut ProgMap) {
    let mut roots = Vec::new();
    for k in ["ProgramFiles", "ProgramFiles(x86)"] {
        if let Some(v) = std::env::var_os(k) { roots.push(std::path::PathBuf::from(v)); }
    }
    if let Some(local) = std::env::var_os("LOCALAPPDATA") {
        roots.push(std::path::PathBuf::from(local).join("Programs"));
    }
    let mut dirs = 0usize;
    let mut seen = 0usize;
    for root in roots {
        let Ok(top) = std::fs::read_dir(&root) else { continue };
        for e in top.flatten().take(250) {
            let p = e.path();
            if !p.is_dir() { continue; }
            dirs += 1;
            if dirs > 300 || seen > 350 { return; }
            let dir_label = p.file_name().and_then(|s| s.to_str()).unwrap_or("").to_string();
            scan_exe_dir(map, &mut seen, &p, &dir_label);
            if let Ok(sub) = std::fs::read_dir(&p) {
                for se in sub.flatten().take(30) {
                    let sp = se.path();
                    if sp.is_dir() {
                        let sl = sp.file_name().and_then(|s| s.to_str()).unwrap_or(&dir_label).to_string();
                        scan_exe_dir(map, &mut seen, &sp, &sl);
                    }
                }
            }
        }
    }
}

/// 扫描本机已安装与运行中的程序（不预置未安装项）
unsafe fn collect_programs(selected: &[String]) -> Vec<Prog> {
    let mut map: ProgMap = ProgMap::new();
    REAL_EXES.with(|s| s.borrow_mut().clear());
    RUNNING.with(|v| v.borrow_mut().clear());
    unsafe extern "system" fn cb(hwnd: HWND, _lp: LPARAM) -> BOOL {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() { return BOOL(1) }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let Some(proc) = process_name_of_pid(pid) else { return BOOL(1) };
        let mut r = RECT::default();
        if GetWindowRect(hwnd, &mut r).is_err() { return BOOL(1) }
        if r.right - r.left < 200 || r.bottom - r.top < 200 { return BOOL(1) }
        let title = window_text(hwnd);
        if title.is_empty() { return BOOL(1) }
        RUNNING.with(|v| v.borrow_mut().push((proc, title)));
        BOOL(1)
    }
    let _ = EnumWindows(Some(cb), LPARAM(0));
    RUNNING.with(|v| {
        for (proc, title) in v.borrow().iter() {
            let key = proc.to_ascii_lowercase();
            let base = key.strip_suffix(".exe").unwrap_or(&key).to_string();
            mark_real(&base);
            insert_prog(&mut map, base, title, 2);
        }
    });
    reg_scan(&mut map);
    dir_scan(&mut map);
    let sel: std::collections::HashSet<String> = selected.iter().map(|s| {
        let l = s.to_ascii_lowercase();
        l.strip_suffix(".exe").unwrap_or(&l).to_string()
    }).collect();
    let mut v: Vec<Prog> = map.into_iter().map(|(process, (label, _))| {
        let label = if label.eq_ignore_ascii_case(&process) {
            DISPLAY_NAMES.iter().find(|(k, _)| *k == process)
                .map(|(_, n)| (*n).to_string()).unwrap_or(label)
        } else { label };
        Prog { process, label }
    }).collect();
    // 只保留本机确有 exe 文件的程序，配置里残留的未安装项直接剔除
    v.retain(|p| is_real(&p.process));
    v.sort_by(|a, b| {
        let ac = sel.contains(&a.process);
        let bc = sel.contains(&b.process);
        bc.cmp(&ac).then_with(|| a.label.to_lowercase().cmp(&b.label.to_lowercase()))
    });
    v
}

unsafe fn text_of(hwnd: HWND, id: i32) -> String {
    let h = GetDlgItem(Some(hwnd), id).unwrap_or_default();
    if h.0.is_null() { return String::new() }
    let mut buf = [0u16; 256];
    let n = GetWindowTextW(h, &mut buf);
    String::from_utf16_lossy(&buf[..n as usize]).trim().to_string()
}

unsafe fn set_text(hwnd: HWND, id: i32, s: &str) {
    let h = GetDlgItem(Some(hwnd), id).unwrap_or_default();
    if !h.0.is_null() {
        let w = to_wide(s);
        let _ = SetWindowTextW(h, PCWSTR(w.as_ptr()));
    }
}

pub unsafe fn set_autorun(enable: bool) -> std::io::Result<()> {
    let key_path = to_wide(r"Software\Microsoft\Windows\CurrentVersion\Run");
    let mut key = HKEY::default();
    let open_res = RegOpenKeyExW(HKEY_CURRENT_USER, PCWSTR(key_path.as_ptr()), None, KEY_SET_VALUE, &mut key);
    if open_res != WIN32_ERROR(0) {
        return Err(std::io::Error::other(format!("RegOpenKeyExW: {open_res:?}")));
    }
    let name = to_wide("PrivacyLock");
    let res = if enable {
        let exe = std::env::current_exe()?.to_string_lossy().to_string();
        let val = format!("\"{exe}\"");
        let bytes: Vec<u8> = val.encode_utf16().flat_map(|u| u.to_le_bytes()).collect();
        RegSetValueExW(key, PCWSTR(name.as_ptr()), None, REG_SZ, Some(&bytes))
    } else {
        RegDeleteValueW(key, PCWSTR(name.as_ptr()))
    };
    let _ = RegCloseKey(key);
    if res != WIN32_ERROR(0) {
        return Err(std::io::Error::other(format!("registry error: {res:?}")));
    }
    Ok(())
}

unsafe fn pick_image() -> Option<String> {
    let hwnd = SELF_HW.with(|h| *h.borrow());
    let mut file = [0u16; 1024];
    let mut filter = to_wide("图片文件\0*.png;*.jpg;*.jpeg;*.bmp;*.webp\0所有文件\0*.*\0\0");
    let title = to_wide("选择遮罩背景图片");
    let mut ofn = OPENFILENAMEW {
        lStructSize: std::mem::size_of::<OPENFILENAMEW>() as u32,
        hwndOwner: hwnd,
        lpstrFilter: PCWSTR(filter.as_mut_ptr()),
        lpstrFile: PWSTR(file.as_mut_ptr()),
        nMaxFile: 1024,
        lpstrTitle: PCWSTR(title.as_ptr()),
        Flags: OFN_FILEMUSTEXIST | OFN_PATHMUSTEXIST,
        ..Default::default()
    };
    if GetOpenFileNameW(&mut ofn).as_bool() {
        let n = file.iter().position(|&c| c == 0).unwrap_or(1024);
        Some(String::from_utf16_lossy(&file[..n]))
    } else {
        None
    }
}

unsafe fn save(hwnd: HWND) {
    let Some(c) = ctx_from(hwnd) else { return };
    c.cfg.blur_delay_sec = text_of(hwnd, ID_DELAY).parse::<u32>().unwrap_or(0).min(3600);
    c.cfg.idle_minutes = text_of(hwnd, ID_IDLE).parse::<u32>().unwrap_or(5).min(1440);
    let pin = text_of(hwnd, ID_PIN);
    let color = text_of(hwnd, ID_COLOR);
    if color.len() == 6 && u32::from_str_radix(&color, 16).is_ok() {
        c.cfg.background_color = color;
    }
    if !pin.is_empty() {
        if pin.len() < MIN_PIN_LEN || !pin.bytes().all(|b| b.is_ascii_digit()) {
            let msg = to_wide(&format!("PIN 至少 {} 位数字，修改未保存", MIN_PIN_LEN));
            let title = to_wide("隐私锁设置");
            let _ = MessageBoxW(Some(hwnd), PCWSTR(msg.as_ptr()), PCWSTR(title.as_ptr()), MESSAGEBOX_STYLE(MB_OK.0 | MB_ICONWARNING.0));
            return;
        }
        if !c.cfg.pin_hash.is_empty() {
            let hinstance = HINSTANCE(GetWindowLongPtrW(hwnd, GWLP_HINSTANCE) as *mut c_void);
            if !run_lock(&mut c.cfg, hinstance, LockMode::VerifySettings, None) {
                return;
            }
        }
        c.cfg.set_pin(&pin);
    }
    c.cfg.protected_processes = c.progs.iter()
        .filter(|p| c.cfg.protected_processes.iter().any(|s| {
            let l = s.to_ascii_lowercase();
            l.strip_suffix(".exe").unwrap_or(&l) == p.process
        }))
        .map(|p| p.process.clone())
        .collect();
    if c.cfg.save().is_ok() {
        let _ = set_autorun(c.cfg.start_with_windows);
        clear_backdrop_cache();
        c.saved = true;
    }
    c.done = true;
    let _ = DestroyWindow(hwnd);
}

fn filtered_indices(c: &SettingsCtx) -> Vec<usize> {
    let q = c.query.trim().to_ascii_lowercase();
    c.progs.iter().enumerate()
        .filter(|(_, p)| q.is_empty() || p.label.to_ascii_lowercase().contains(&q) || p.process.contains(&q))
        .map(|(i, _)| i)
        .collect()
}

unsafe fn paint(hdc: HDC, c: &SettingsCtx) {
    HITS.with(|h| h.borrow_mut().clear());
    let bg = cached_brush(C_BG);
    let _ = FillRect(hdc, &rect(0, 0, W, H), bg);

    draw_text(hdc, &rect(28, 20, 600, 34), "隐私锁 · 设置", 22, true, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_text(hdc, &rect(28, 54, 700, 22), "扫描本机已安装程序自选保护对象，自定义遮蔽外观与触发方式", 12, false, C_MUTED, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    let close = rect(W - 48, 22, 28, 28);
    fill_round(hdc, &close, 6, if c.hover == Some(Act::Close) { C_BORDER } else { C_CARD }, Some(C_BORDER));
    draw_close_x(hdc, &close, C_MUTED);
    hit(close, Act::Close);

    // 左侧：程序多选
    let card = rect(24, 92, 412, 660);
    fill_round(hdc, &card, 12, C_CARD, Some(C_BORDER));
    draw_text(hdc, &rect(42, 106, 280, 28), "受保护程序", 16, true, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_text(hdc, &rect(42, 134, 350, 20), "本机已安装与运行中的程序，勾选后写入配置", 11, false, C_MUTED, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    let refresh = rect(340, 110, 80, 26);
    draw_button(hdc, &refresh, "重新扫描", false, c.hover == Some(Act::Refresh));
    hit(refresh, Act::Refresh);

    let list_top = 194;
    let list_h = 490;
    let visible = (list_h / ROW) as usize;
    let filtered = filtered_indices(c);
    let total = filtered.len();
    let max_scroll = total.saturating_sub(visible);
    let scroll = c.scroll.min(max_scroll);
    let list_w = 376;
    for i in 0..visible {
        let pos = scroll + i;
        if pos >= total { break }
        let idx = filtered[pos];
        let p = &c.progs[idx];
        let checked = c.cfg.protected_processes.iter().any(|s| {
            let l = s.to_ascii_lowercase();
            l.strip_suffix(".exe").unwrap_or(&l) == p.process
        });
        let row = rect(40, list_top + (i as i32) * ROW, list_w, ROW - 2);
        let hover = c.hover == Some(Act::ToggleProc(idx));
        if hover { fill_round(hdc, &row, 6, C_INPUT, None); }
        draw_check(hdc, row.left + 10, row.top + 8, checked, hover);
        draw_text(hdc, &rect(row.left + 38, row.top, 210, row.bottom - row.top), &p.label,
            13, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        draw_text(hdc, &rect(row.left + 246, row.top, 122, row.bottom - row.top), &p.process,
            11, false, C_MUTED, DT_RIGHT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
        hit(row, Act::ToggleProc(idx));
    }
    let sb = rect(422, list_top, 6, list_h);
    fill_round(hdc, &sb, 3, C_INPUT, None);
    if max_scroll > 0 {
        let th = ((list_h as f32 / total as f32) * visible as f32).max(28.0) as i32;
        let ty = list_top + (scroll as i32) * (list_h - th) / max_scroll as i32;
        let active = c.hover == Some(Act::Scrollbar) || c.drag == Some(Act::Scrollbar);
        fill_round(hdc, &rect(422, ty, 6, th), 3, if active { C_ACCENT } else { C_BORDER }, None);
    }
    hit(rect(414, list_top, 22, list_h), Act::Scrollbar);
    let selected_count = c.cfg.protected_processes.len();
    draw_text(hdc, &rect(42, 700, 360, 26), &format!("已选择 {selected_count} 个 · 本机发现 {} 个程序", c.progs.len()),
        12, true, C_ACCENT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

    // 右侧上：外观
    let outer = rect(452, 92, 444, 266);
    fill_round(hdc, &outer, 12, C_CARD, Some(C_BORDER));
    draw_text(hdc, &rect(470, 106, 400, 28), "遮蔽外观", 16, true, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

    draw_text(hdc, &rect(470, 144, 300, 24), "毛玻璃（模糊背后画面）", 13, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_toggle(hdc, 846, 145, c.cfg.acrylic);
    hit(rect(840, 138, 52, 36), Act::ToggleAcrylic);

    draw_text(hdc, &rect(470, 182, 100, 22), "背景图片", 13, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    let img_label = if c.cfg.background_image.is_empty() { "未选择（使用毛玻璃/纯色）" } else {
        std::path::Path::new(&c.cfg.background_image).file_name().and_then(|s| s.to_str()).unwrap_or("已选择图片")
    };
    draw_text(hdc, &rect(470, 206, 250, 24), img_label, 11, false, C_MUTED, DT_LEFT | DT_VCENTER | DT_SINGLELINE | DT_END_ELLIPSIS);
    let pick = rect(730, 200, 90, 28);
    draw_button(hdc, &pick, "选择图片", false, c.hover == Some(Act::PickImage));
    hit(pick, Act::PickImage);
    let clear = rect(828, 200, 52, 28);
    draw_button(hdc, &clear, "清除", false, c.hover == Some(Act::ClearImage));
    hit(clear, Act::ClearImage);

    draw_text(hdc, &rect(470, 244, 110, 22), "高斯模糊", 12, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_slider(hdc, 580, 244, 210, c.cfg.background_blur, 30, true);
    draw_text(hdc, &rect(800, 244, 70, 22), &format!("{}", c.cfg.background_blur), 12, true, C_ACCENT, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
    hit(rect(572, 238, 226, 34), Act::SliderBlur);

    draw_text(hdc, &rect(470, 282, 110, 22), "暗化强度", 12, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_slider(hdc, 580, 282, 210, c.cfg.background_dim, 90, false);
    draw_text(hdc, &rect(800, 282, 70, 22), &format!("{}%", c.cfg.background_dim), 12, true, C_TEXT, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);
    hit(rect(572, 276, 226, 34), Act::SliderDim);

    draw_text(hdc, &rect(470, 318, 65, 22), "底色", 12, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    for (i, sw) in SWATCHES.iter().enumerate() {
        let r = rect(540 + (i as i32) * 34, 320, 24, 18);
        let col = parse_color(sw);
        fill_round(hdc, &r, 5, col, Some(if c.cfg.background_color.eq_ignore_ascii_case(sw) { C_ACCENT } else { C_BORDER }));
        hit(r, Act::Swatch(i));
    }
    draw_text(hdc, &rect(730, 318, 45, 22), "HEX", 11, false, C_MUTED, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

    // 右侧中：触发
    let mid = rect(452, 368, 444, 184);
    fill_round(hdc, &mid, 12, C_CARD, Some(C_BORDER));
    draw_text(hdc, &rect(470, 378, 400, 24), "自动锁定", 16, true, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_text(hdc, &rect(470, 402, 412, 18), "会话制协同切换不重锁；离开全部受保护窗口按延迟重锁", 10, false, C_MUTED, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

    draw_text(hdc, &rect(470, 424, 210, 24), "失焦后遮挡窗口", 13, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_toggle(hdc, 846, 425, c.cfg.lock_on_blur);
    hit(rect(840, 418, 52, 36), Act::ToggleBlur);
    draw_text(hdc, &rect(700, 424, 70, 24), "延迟(秒)", 11, false, C_MUTED, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);

    draw_text(hdc, &rect(470, 452, 290, 24), "一次解锁放行全部（会话制）", 13, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_toggle(hdc, 846, 453, c.cfg.session_unlock);
    hit(rect(840, 446, 52, 36), Act::ToggleSession);

    draw_text(hdc, &rect(470, 480, 210, 24), "长时间无操作锁定", 13, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_toggle(hdc, 846, 481, c.cfg.lock_on_idle);
    hit(rect(840, 474, 52, 36), Act::ToggleIdle);
    draw_text(hdc, &rect(700, 480, 70, 24), "时长(分)", 11, false, C_MUTED, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);

    draw_text(hdc, &rect(470, 508, 250, 24), "开机自动启动", 13, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_toggle(hdc, 846, 509, c.cfg.start_with_windows);
    hit(rect(840, 502, 52, 36), Act::ToggleAutoRun);

    // 右侧下：自定义快捷键（锁定 / 设置 / 快捷解锁，均由用户自行录制）
    let hk = rect(452, 548, 444, 134);
    fill_round(hdc, &hk, 12, C_CARD, Some(C_BORDER));
    draw_text(hdc, &rect(470, 554, 400, 24), "快捷键", 15, true, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

    draw_text(hdc, &rect(470, 580, 62, 28), "锁定", 12, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    let hkl = rect(540, 580, 160, 28);
    let lbl_lock = if c.record == Some(HotkeyTarget::Lock) {
        "请按下组合键…"
    } else if c.cfg.hotkey_lock.is_empty() {
        "未设置"
    } else {
        &c.cfg.hotkey_lock
    };
    draw_button(hdc, &hkl, lbl_lock, c.record == Some(HotkeyTarget::Lock), c.hover == Some(Act::HotkeyLock));
    hit(hkl, Act::HotkeyLock);
    let clr_l = rect(708, 580, 46, 28);
    draw_button(hdc, &clr_l, "清空", false, c.hover == Some(Act::ClearHotkeyLock));
    hit(clr_l, Act::ClearHotkeyLock);
    draw_text(hdc, &rect(762, 580, 122, 28), "需含修饰键", 10, false, C_MUTED, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

    draw_text(hdc, &rect(470, 610, 62, 28), "设置", 12, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    let hks = rect(540, 610, 160, 28);
    let lbl_set = if c.record == Some(HotkeyTarget::Settings) {
        "请按下组合键…"
    } else if c.cfg.hotkey_settings.is_empty() {
        "未设置"
    } else {
        &c.cfg.hotkey_settings
    };
    draw_button(hdc, &hks, lbl_set, c.record == Some(HotkeyTarget::Settings), c.hover == Some(Act::HotkeySettings));
    hit(hks, Act::HotkeySettings);
    let clr_s = rect(708, 610, 46, 28);
    draw_button(hdc, &clr_s, "清空", false, c.hover == Some(Act::ClearHotkeySettings));
    hit(clr_s, Act::ClearHotkeySettings);

    draw_text(hdc, &rect(470, 640, 62, 28), "解锁", 12, false, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    let hku = rect(540, 640, 160, 28);
    let lbl_unlock = if c.record == Some(HotkeyTarget::Unlock) {
        "请按下组合键…"
    } else if c.cfg.hotkey_unlock.is_empty() {
        "未设置"
    } else {
        &c.cfg.hotkey_unlock
    };
    draw_button(hdc, &hku, lbl_unlock, c.record == Some(HotkeyTarget::Unlock), c.hover == Some(Act::HotkeyUnlock));
    hit(hku, Act::HotkeyUnlock);
    let clr_u = rect(708, 640, 46, 28);
    draw_button(hdc, &clr_u, "清空", false, c.hover == Some(Act::ClearHotkeyUnlock));
    hit(clr_u, Act::ClearHotkeyUnlock);
    draw_text(hdc, &rect(762, 640, 122, 28), "免 PIN", 10, false, C_MUTED, DT_LEFT | DT_VCENTER | DT_SINGLELINE);

    // 右侧下：PIN
    let bot = rect(452, 690, 444, 70);
    fill_round(hdc, &bot, 12, C_CARD, Some(C_BORDER));
    draw_text(hdc, &rect(470, 696, 200, 26), "修改解锁 PIN", 15, true, C_TEXT, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_text(hdc, &rect(470, 722, 240, 22), "至少 4 位数字，修改需验证当前 PIN", 11, false, C_MUTED, DT_LEFT | DT_VCENTER | DT_SINGLELINE);
    draw_text(hdc, &rect(680, 696, 62, 24), "新 PIN", 11, false, C_MUTED, DT_RIGHT | DT_VCENTER | DT_SINGLELINE);

    let cancel = rect(W - 210, H - 54, 84, 34);
    let save = rect(W - 116, H - 54, 92, 34);
    draw_button(hdc, &cancel, "取消", false, c.hover == Some(Act::Cancel));
    draw_button(hdc, &save, "保存设置", true, c.hover == Some(Act::Save));
    hit(cancel, Act::Cancel);
    hit(save, Act::Save);
}

/// 双缓冲绘制：全部画到内存 DC，再一次性拷贝到脏矩形，消除逐元素重绘闪烁
unsafe fn paint_buffered(hdc: HDC, c: &SettingsCtx, clip: &RECT) {
    let l = clip.left.max(0).min(W);
    let t = clip.top.max(0).min(H);
    let r = clip.right.max(l).min(W);
    let b = clip.bottom.max(t).min(H);
    if r <= l || b <= t { return; }
    // 整窗内存画布：GDI 与 GDI+ 均用客户区绝对坐标，避免 GDI+ 忽略
    // SetViewportOrgEx 导致局部失效时圆角/文字错位叠加
    let mem = CreateCompatibleDC(Some(hdc));
    let bmp = CreateCompatibleBitmap(hdc, W, H);
    if bmp.0.is_null() {
        let _ = DeleteDC(mem);
        return;
    }
    let oldbmp = SelectObject(mem, HGDIOBJ(bmp.0));
    paint(mem, c);
    let _ = BitBlt(hdc, l, t, r - l, b - t, Some(mem), l, t, SRCCOPY);
    let _ = SelectObject(mem, oldbmp);
    let _ = DeleteObject(HGDIOBJ(bmp.0));
    let _ = DeleteDC(mem);
}

/// 只失效某个交互控件的命中区域（基于最近一次 paint 登记的 HITS）
unsafe fn invalidate_act(hwnd: HWND, act: Option<Act>) {
    let Some(act) = act else { return };
    let r = HITS.with(|h| h.borrow().iter().rev().find(|(_, a)| *a == act).map(|(r, _)| *r));
    let Some(mut r) = r else {
        let _ = InvalidateRect(Some(hwnd), None, false);
        return;
    };
    r.left -= 3; r.top -= 3; r.right += 3; r.bottom += 3;
    let _ = InvalidateRect(Some(hwnd), Some(&r), false);
}

/// 列表内容整体位移（滚轮/搜索过滤）时整窗失效，避免旧行残留错位；
/// 配合 paint_buffered 的双缓冲，整窗重绘不会出现逐元素闪烁
unsafe fn invalidate_list(hwnd: HWND) {
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// 鼠标未移动但列表滚动后，按当前光标位置重算 hover
unsafe fn refresh_hover(hwnd: HWND, c: &mut SettingsCtx) {
    let mut pt = POINT::default();
    if GetCursorPos(&mut pt).is_err() || !ScreenToClient(hwnd, &mut pt).as_bool() {
        return;
    }
    c.hover = HITS.with(|h| {
        h.borrow().iter().rev().find(|(r, _)| in_rect(&pt, r)).map(|(_, a)| *a)
    });
}

unsafe fn invalidate_slider(hwnd: HWND, act: Act) {
    let r = match act {
        Act::SliderBlur => rect(572, 238, 300, 34),
        Act::SliderDim => rect(572, 276, 300, 34),
        _ => return,
    };
    let _ = InvalidateRect(Some(hwnd), Some(&r), false);
}

unsafe fn handle_click(hwnd: HWND, pt: POINT) {
    let Some(c) = ctx_from(hwnd) else { return };
    let act = HITS.with(|h| {
        h.borrow().iter().rev().find(|(r, _)| in_rect(&pt, r)).map(|(_, a)| *a)
    });
    let Some(act) = act else { return };
    match act {
        Act::Close | Act::Cancel => {
            c.done = true;
            let _ = DestroyWindow(hwnd);
        }
        Act::Save => save(hwnd),
        Act::ToggleAcrylic => {
            c.cfg.acrylic = !c.cfg.acrylic;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::PickImage => {
            if let Some(p) = pick_image() {
                c.cfg.background_image = p;
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::ClearImage => {
            c.cfg.background_image.clear();
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::ToggleBlur => {
            c.cfg.lock_on_blur = !c.cfg.lock_on_blur;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::ToggleSession => {
            c.cfg.session_unlock = !c.cfg.session_unlock;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::ToggleIdle => {
            c.cfg.lock_on_idle = !c.cfg.lock_on_idle;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::ToggleAutoRun => {
            c.cfg.start_with_windows = !c.cfg.start_with_windows;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::ToggleProc(idx) => {
            if let Some(p) = c.progs.get(idx).cloned() {
                let pos = c.cfg.protected_processes.iter().position(|s| {
                    let l = s.to_ascii_lowercase();
                    l.strip_suffix(".exe").unwrap_or(&l) == p.process
                });
                if let Some(i) = pos {
                    c.cfg.protected_processes.remove(i);
                } else {
                    c.cfg.protected_processes.push(p.process.clone());
                }
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::Refresh => {
            let selected = c.cfg.protected_processes.clone();
            c.progs = collect_programs(&selected);
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::Swatch(i) => {
            if let Some(s) = SWATCHES.get(i) {
                c.cfg.background_color = (*s).into();
                set_text(hwnd, ID_COLOR, s);
            }
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::SliderBlur | Act::SliderDim => {
            c.drag = Some(act);
            let _ = SetCapture(hwnd);
            update_slider(hwnd, pt, act);
        }
        Act::Scrollbar => {
            let (_, th, ty, _, _) = scrollbar_geom(c);
            c.drag = Some(act);
            let _ = SetCapture(hwnd);
            if pt.y < ty || pt.y > ty + th {
                update_scroll(hwnd, pt, false);
            } else {
                invalidate_act(hwnd, Some(Act::Scrollbar));
            }
        }
        Act::HotkeyLock | Act::HotkeySettings | Act::HotkeyUnlock => {
            c.record = Some(match act {
                Act::HotkeyLock => HotkeyTarget::Lock,
                Act::HotkeySettings => HotkeyTarget::Settings,
                _ => HotkeyTarget::Unlock,
            });
            let _ = SetFocus(Some(hwnd));
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::ClearHotkeyLock => {
            c.cfg.hotkey_lock.clear();
            c.record = None;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::ClearHotkeySettings => {
            c.cfg.hotkey_settings.clear();
            c.record = None;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
        Act::ClearHotkeyUnlock => {
            c.cfg.hotkey_unlock.clear();
            c.record = None;
            let _ = InvalidateRect(Some(hwnd), None, false);
        }
    }
}

/// 录制快捷键：从当前修饰键状态与刚按下的主键生成 "Ctrl+Alt+K"
unsafe fn record_hotkey(hwnd: HWND, vk: u32) {
    let Some(c) = ctx_from(hwnd) else { return };
    let Some(target) = c.record else { return };
    let mut mods = 0u32;
    if GetKeyState(VK_CONTROL.0 as i32) < 0 { mods |= HK_CONTROL; }
    if GetKeyState(VK_MENU.0 as i32) < 0 { mods |= HK_ALT; }
    if GetKeyState(VK_SHIFT.0 as i32) < 0 { mods |= HK_SHIFT; }
    if GetKeyState(VK_LWIN.0 as i32) < 0 || GetKeyState(VK_RWIN.0 as i32) < 0 { mods |= HK_WIN; }
    if mods == 0 { return; } // 拒绝单键全局热键，继续等待
    if let Some(s) = format_hotkey(mods, vk) {
        match target {
            HotkeyTarget::Lock => c.cfg.hotkey_lock = s,
            HotkeyTarget::Settings => c.cfg.hotkey_settings = s,
            HotkeyTarget::Unlock => c.cfg.hotkey_unlock = s,
        }
        c.record = None;
        let _ = InvalidateRect(Some(hwnd), None, false);
    }
}

const LIST_TOP: i32 = 194;
const LIST_H: i32 = 490;

/// 返回 (max_scroll, thumb_height, thumb_y, visible_rows, total_rows)
unsafe fn scrollbar_geom(c: &SettingsCtx) -> (usize, i32, i32, usize, usize) {
    let visible = (LIST_H / ROW) as usize;
    let total = filtered_indices(c).len();
    let max_scroll = total.saturating_sub(visible);
    let th = ((LIST_H as f32 / total.max(1) as f32) * visible as f32).max(28.0) as i32;
    let ty = LIST_TOP + (c.scroll.min(max_scroll) as i32) * (LIST_H - th).max(0) / max_scroll.max(1) as i32;
    (max_scroll, th, ty, visible, total)
}

unsafe fn update_scroll(hwnd: HWND, pt: POINT, dragging: bool) {
    let Some(c) = ctx_from(hwnd) else { return };
    let (max, th, _, _, _) = scrollbar_geom(c);
    if max == 0 { return; }
    let anchor = if dragging { th / 2 } else { 0 };
    let next = ((pt.y - LIST_TOP - anchor) as f32 / (LIST_H - th).max(1) as f32 * max as f32)
        .round().clamp(0.0, max as f32) as usize;
    if next != c.scroll {
        c.scroll = next;
        refresh_hover(hwnd, c);
        invalidate_list(hwnd);
    } else {
        invalidate_act(hwnd, Some(Act::Scrollbar));
    }
}

unsafe fn update_slider(hwnd: HWND, pt: POINT, act: Act) {
    let Some(c) = ctx_from(hwnd) else { return };
    let max = match act { Act::SliderBlur => 30, Act::SliderDim => 90, _ => return };
    let v = (((pt.x - 580) as f32 / 210.0) * max as f32).round().clamp(0.0, max as f32) as u32;
    match act {
        Act::SliderBlur => c.cfg.background_blur = v,
        Act::SliderDim => c.cfg.background_dim = v,
        _ => {}
    }
    invalidate_slider(hwnd, act);
}

thread_local! {
    static ORIG_EDIT: RefCell<Option<WNDPROC>> = const { RefCell::new(None) };
    static CARET_ON: std::cell::Cell<bool> = const { std::cell::Cell::new(true) };
}

/// 单行 EDIT 原生绘制的文字因字体上行留白视觉偏上；接管 WM_PAINT 严格居中绘制，
/// 并屏蔽原生光标、只保留与居中文字对齐的自绘闪烁光标。输入/选择/剪贴板仍走原生。
unsafe extern "system" fn edit_vcenter_proc(
    hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM,
) -> LRESULT {
    match msg {
        // 不调原过程：避免 EDIT 在 WM_SETFOCUS 里 CreateCaret/ShowCaret 生成第二根光标
        WM_SETFOCUS => {
            CARET_ON.set(true);
            let _ = SetTimer(Some(hwnd), 1, 500, None);
            let _ = InvalidateRect(Some(hwnd), None, false);
            return LRESULT(0);
        }
        WM_KILLFOCUS => {
            let _ = KillTimer(Some(hwnd), 1);
            CARET_ON.set(true);
            let _ = InvalidateRect(Some(hwnd), None, false);
            return LRESULT(0);
        }
        WM_TIMER if wparam.0 == 1 => {
            CARET_ON.set(!CARET_ON.get());
            let _ = InvalidateRect(Some(hwnd), None, false);
            return LRESULT(0);
        }
        WM_ERASEBKGND => return LRESULT(1),
        WM_IME_CHAR | WM_IME_STARTCOMPOSITION => return LRESULT(0),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let card = cached_brush(C_CARD);
            let _ = FillRect(hdc, &rc, card);
            fill_round(hdc, &rc, 6, C_INPUT, Some(C_BORDER));

            let mut buf = [0u16; 128];
            let len = GetWindowTextW(hwnd, &mut buf).min(buf.len() as i32) as usize;
            let style = GetWindowLongW(hwnd, GWL_STYLE) as u32;
            let mut wide = if (style & ES_PASSWORD as u32) != 0 {
                to_wide(&"●".repeat(buf[..len].iter().filter(|&&c| c != 0).count()))
            } else {
                buf[..len].to_vec()
            };
            let f = cached_font(12, false);
            let old = SelectObject(hdc, HGDIOBJ(f.0));
            let _ = SetTextColor(hdc, C_TEXT);
            let _ = SetBkMode(hdc, TRANSPARENT);
            let _ = DrawTextW(hdc, &mut wide, &mut rc, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

            if GetFocus() == hwnd && CARET_ON.get() && (style & ES_READONLY as u32) == 0 {
                let mut start = 0u32;
                let mut end = 0u32;
                let _ = SendMessageW(hwnd, EM_GETSEL,
                    Some(WPARAM(&mut start as *mut u32 as usize)),
                    Some(LPARAM(&mut end as *mut u32 as isize)));
                let pos = (end as usize).min(wide.len());
                let mut sz = SIZE::default();
                let _ = GetTextExtentPoint32W(hdc, &wide, &mut sz);
                let mut pre = SIZE::default();
                let _ = GetTextExtentPoint32W(hdc, &wide[..pos], &mut pre);
                let cx = rc.left + (rc.right - rc.left - sz.cx) / 2 + pre.cx;
                let pen = cached_pen(C_TEXT, 1, false);
                let op = SelectObject(hdc, HGDIOBJ(pen.0));
                let _ = MoveToEx(hdc, cx, rc.top + 4, None);
                let _ = LineTo(hdc, cx, rc.bottom - 4);
                let _ = SelectObject(hdc, op);
            }
            let _ = SelectObject(hdc, old);
            let _ = EndPaint(hwnd, &ps);
            return LRESULT(0);
        }
        _ => {
            let r = edit_call_orig(hwnd, msg, wparam, lparam);
            // 防御：原生 EDIT 某些输入消息可能重新 ShowCaret，隐掉
            if GetFocus() == hwnd { let _ = HideCaret(Some(hwnd)); }
            return r;
        }
    }
    edit_call_orig(hwnd, msg, wparam, lparam)
}

unsafe fn edit_call_orig(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let orig = ORIG_EDIT.with(|o| *o.borrow());
    if let Some(orig) = orig {
        CallWindowProcW(orig, hwnd, msg, wparam, lparam)
    } else {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

unsafe extern "system" fn settings_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            SELF_HW.with(|h| *h.borrow_mut() = hwnd);
            let c = &mut *(cs.lpCreateParams as *mut SettingsCtx);
            let inst = HINSTANCE(GetWindowLongPtrW(hwnd, GWLP_HINSTANCE) as *mut c_void);
            let mk_edit = |id: i32, x: i32, y: i32, w: i32, style: u32| -> HWND {
                CreateWindowExW(WINDOW_EX_STYLE(0), PCWSTR(to_wide("EDIT").as_ptr()), PCWSTR::null(),
                    WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_BORDER.0 | ES_AUTOHSCROLL as u32 | style),
                    x, y, w, 24, Some(hwnd), Some(HMENU(id as *mut c_void)), Some(inst), None)
                    .unwrap_or_default()
            };
            let _s = mk_edit(ID_SEARCH, 40, 158, 376, 0);
            let d = mk_edit(ID_DELAY, 774, 424, 58, ES_NUMBER as u32 | ES_CENTER as u32);
            let i = mk_edit(ID_IDLE, 774, 480, 58, ES_NUMBER as u32 | ES_CENTER as u32);
            let p = mk_edit(ID_PIN, 750, 696, 130, ES_PASSWORD as u32 | ES_CENTER as u32);
            let col = mk_edit(ID_COLOR, 780, 316, 88, ES_CENTER as u32);
            // 数字与 PIN 输入框关闭 IME，防止中文输入法吞掉字母区上方数字键
            disable_ime(d);
            disable_ime(i);
            disable_ime(p);
            for e in [d, i, p, col] {
                let prev = SetWindowLongPtrW(e, GWLP_WNDPROC, edit_vcenter_proc as usize as isize);
                ORIG_EDIT.with(|o| {
                    if o.borrow().is_none() {
                        *o.borrow_mut() = Some(std::mem::transmute::<isize, WNDPROC>(prev));
                    }
                });
            }
            let s = to_wide(&c.cfg.blur_delay_sec.to_string());
            let _ = SetWindowTextW(d, PCWSTR(s.as_ptr()));
            let s = to_wide(&c.cfg.idle_minutes.to_string());
            let _ = SetWindowTextW(i, PCWSTR(s.as_ptr()));
            let s = to_wide(&c.cfg.background_color);
            let _ = SetWindowTextW(col, PCWSTR(s.as_ptr()));
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            if let Some(c) = ctx_from(hwnd) {
                paint_buffered(hdc, c, &ps.rcPaint);
            }
            let _ = EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_NCHITTEST => {
            // 无标题栏窗口：顶部标题区按 HTCAPTION 交给系统原生拖动，排除关闭按钮
            let sp = POINT { x: (lparam.0 as i16) as i32, y: ((lparam.0 >> 16) as i16) as i32 };
            let mut cp = sp;
            if ScreenToClient(hwnd, &mut cp).as_bool() && cp.y >= 0 && cp.y < 92 {
                let close = rect(W - 56, 16, 44, 40);
                if !in_rect(&cp, &close) {
                    return LRESULT(HTCAPTION as isize);
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_COMMAND => {
            let id = (wparam.0 & 0xffff) as i32;
            let code = ((wparam.0 >> 16) & 0xffff) as u32;
            if id == ID_SEARCH && code == EN_CHANGE as u32 {
                if let Some(c) = ctx_from(hwnd) {
                    c.query = text_of(hwnd, ID_SEARCH);
                    c.scroll = 0;
                    invalidate_list(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let pt = POINT { x: (lparam.0 & 0xffff) as i32, y: ((lparam.0 >> 16) & 0xffff) as i32 };
            handle_click(hwnd, pt);
            LRESULT(0)
        }
        WM_MOUSEMOVE => {
            let pt = POINT { x: (lparam.0 as i16) as i32, y: ((lparam.0 >> 16) as i16) as i32 };
            if let Some(c) = ctx_from(hwnd) {
                if let Some(act) = c.drag {
                    match act {
                        Act::Scrollbar => update_scroll(hwnd, pt, true),
                        _ => update_slider(hwnd, pt, act),
                    }
                    return LRESULT(0);
                }
                let hov = HITS.with(|h| {
                    h.borrow().iter().rev().find(|(r, _)| in_rect(&pt, r)).map(|(_, a)| *a)
                });
                if hov != c.hover {
                    let old = c.hover;
                    c.hover = hov;
                    invalidate_act(hwnd, old);
                    invalidate_act(hwnd, hov);
                }
            }
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            if let Some(c) = ctx_from(hwnd) { c.drag = None; }
            let _ = ReleaseCapture();
            LRESULT(0)
        }
        WM_MOUSEWHEEL => {
            let delta = ((wparam.0 >> 16) as i16) as i32;
            let steps = if delta > 0 { 1 } else if delta < 0 { -1 } else { 0 };
            let mut pt = POINT::default();
            if steps != 0 && !GetCursorPos(&mut pt).is_err() && ScreenToClient(hwnd, &mut pt).as_bool() {
                if let Some(c) = ctx_from(hwnd) {
                    let act = HITS.with(|h| {
                        h.borrow().iter().rev().find(|(r, _)| in_rect(&pt, r)).map(|(_, a)| *a)
                    });
                    match act {
                        Some(a @ (Act::SliderBlur | Act::SliderDim)) => {
                            let (max, step, cur) = match a {
                                Act::SliderBlur => (30, 1, c.cfg.background_blur),
                                _ => (90, 3, c.cfg.background_dim),
                            };
                            let next = (cur as i32 + steps * step).clamp(0, max) as u32;
                            if next != cur {
                                match a {
                                    Act::SliderBlur => c.cfg.background_blur = next,
                                    _ => c.cfg.background_dim = next,
                                }
                                invalidate_slider(hwnd, a);
                            }
                        }
                        _ if in_rect(&pt, &rect(36, 190, 436, 684)) => {
                            let visible = LIST_H / ROW;
                            let max = filtered_indices(c).len().saturating_sub(visible as usize);
                            let before = c.scroll;
                            if steps < 0 { c.scroll = (c.scroll + 3).min(max); }
                            else { c.scroll = c.scroll.saturating_sub(3); }
                            if c.scroll != before {
                                refresh_hover(hwnd, c);
                                invalidate_list(hwnd);
                            }
                        }
                        _ => {}
                    }
                }
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let _ = SetTextColor(hdc, C_TEXT);
            let _ = SetBkColor(hdc, C_INPUT);
            let _ = SetBkMode(hdc, OPAQUE);
            if let Some(c) = ctx_from(hwnd) {
                return LRESULT(c.brush_input.0 as isize);
            }
            LRESULT(0)
        }
        WM_KEYDOWN | WM_SYSKEYDOWN => {
            let vk = wparam.0 as u32;
            if let Some(c) = ctx_from(hwnd) {
                if c.record.is_some() {
                    if vk == VK_ESCAPE.0 as u32 {
                        c.record = None;
                        let _ = InvalidateRect(Some(hwnd), None, false);
                    } else if !matches!(
                        vk,
                        0x10 | 0x11 | 0x12 | 0x5B | 0x5C // 单独按 Shift/Ctrl/Alt/Win
                    ) && vk_label(vk).is_some() {
                        record_hotkey(hwnd, vk);
                    }
                    return LRESULT(0);
                }
            }
            if vk == VK_ESCAPE.0 as u32 {
                if let Some(c) = ctx_from(hwnd) { c.done = true; }
                let _ = DestroyWindow(hwnd);
                return LRESULT(0);
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => {
            if let Some(c) = ctx_from(hwnd) { c.done = true; }
            let _ = DestroyWindow(hwnd);
            LRESULT(0)
        }
        WM_DESTROY => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 打开深色设置界面；返回是否点了保存
pub unsafe fn show_settings(cfg: &mut Config, shields: &mut ShieldState, hinstance: HINSTANCE) -> bool {
    let _guard = modal_guard();
    clear_gdi_cache();
    register_class("PrivacyLockSettings", settings_proc, hinstance, black_brush())
        .expect("register settings class");
    // 设置窗单例：重复触发只把已有窗口拉到前台，避免叠开多个实例
    let check = to_wide("PrivacyLockSettings");
    if let Ok(existing) = FindWindowW(PCWSTR(check.as_ptr()), PCWSTR::null()) {
        if !existing.0.is_null() {
            let _ = SetForegroundWindow(existing);
            return false;
        }
    }
    let selected = cfg.protected_processes.clone();
    let mut ctx = SettingsCtx {
        cfg: cfg.clone(),
        progs: collect_programs(&selected),
        query: String::new(),
        scroll: 0,
        hover: None,
        drag: None,
        record: None,
        done: false,
        saved: false,
        brush_input: CreateSolidBrush(C_INPUT),
    };
    let (sw, sh) = screen_size();
    let class = to_wide("PrivacyLockSettings");
    let title = to_wide("隐私锁设置");
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(WS_EX_TOPMOST.0),
        PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr()),
        WINDOW_STYLE(WS_POPUP.0 | WS_VISIBLE.0 | WS_CLIPCHILDREN.0),
        (sw - W) / 2, (sh - H) / 2, W, H,
        None, None, Some(hinstance), Some(&mut ctx as *mut _ as *const c_void),
    ).unwrap_or_default();

    let fg = GetForegroundWindow();
    let me = GetCurrentThreadId();
    let fg_tid = if fg.0.is_null() { 0 } else { GetWindowThreadProcessId(fg, None) };
    let my_tid = GetWindowThreadProcessId(hwnd, None);
    if fg_tid != 0 && fg_tid != my_tid { let _ = AttachThreadInput(me, fg_tid, true); }
    if fg_tid != my_tid { let _ = AttachThreadInput(me, my_tid, true); }
    let _ = BringWindowToTop(hwnd);
    let _ = SetForegroundWindow(hwnd);
    if fg_tid != my_tid { let _ = AttachThreadInput(me, my_tid, false); }
    if fg_tid != 0 && fg_tid != my_tid { let _ = AttachThreadInput(me, fg_tid, false); }

    let mut msg = MSG::default();
    let mut last = GetTickCount();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() && msg.message != WM_QUIT && !ctx.done {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
        // 设置界面打开期间继续维护遮挡（跟随移动/新窗口/非法前台），但不弹 PIN
        let now = GetTickCount();
        if now.wrapping_sub(last) >= 250 {
            last = now;
            let _ = shields.tick(cfg, hinstance, now);
        }
    }
    let _ = DeleteObject(HGDIOBJ(ctx.brush_input.0));
    clear_gdi_cache();
    if ctx.saved {
        *cfg = ctx.cfg;
    }
    ctx.saved
}
