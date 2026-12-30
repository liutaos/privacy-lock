#![allow(non_snake_case)]

use std::cell::RefCell;
use std::ffi::c_void;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Graphics::GdiPlus::*;
use windows::Win32::System::LibraryLoader::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::Config;
use crate::win::*;

#[repr(C)]
struct AccentPolicy {
    accent_state: u32,
    accent_flags: u32,
    gradient_color: u32,
    animation_id: u32,
}

#[repr(C)]
struct WindowCompositionAttributeData {
    attribute: u32,
    data: *const c_void,
    size: u32,
}

type FnSWCA = unsafe extern "system" fn(HWND, *mut WindowCompositionAttributeData) -> BOOL;

unsafe fn swca() -> Option<FnSWCA> {
    static FN: std::sync::OnceLock<Option<FnSWCA>> = std::sync::OnceLock::new();
    *FN.get_or_init(|| {
        let m = GetModuleHandleW(PCWSTR(to_wide("user32.dll").as_ptr())).ok()?;
        let p = GetProcAddress(m, PCSTR(b"SetWindowCompositionAttribute\0".as_ptr()))?;
        Some(std::mem::transmute::<*const (), FnSWCA>(p as *const ()))
    })
}

const ACCENT_ENABLE_ACRYLICBLURBEHIND: u32 = 3;
const WCA_ACCENT_POLICY: u32 = 19;

/// 解析 "#RRGGBB" 或 "RRGGBB"，返回 COLORREF(0x00BBGGRR)
pub fn parse_color(s: &str) -> COLORREF {
    let s = s.trim().trim_start_matches('#');
    if s.len() != 6 {
        return COLORREF(0x001B1310);
    }
    let r = u8::from_str_radix(&s[0..2], 16).unwrap_or(0x10);
    let g = u8::from_str_radix(&s[2..4], 16).unwrap_or(0x13);
    let b = u8::from_str_radix(&s[4..6], 16).unwrap_or(0x1B);
    COLORREF((b as u32) << 16 | (g as u32) << 8 | r as u32)
}

/// 给窗口启用 Acrylic 毛玻璃（仅当模糊强度为 0 时由 DWM 接管；>0 走可调抓屏模糊）
pub unsafe fn apply_acrylic(hwnd: HWND, cfg: &Config) {
    let enabled = cfg.acrylic && cfg.background_image.is_empty() && cfg.background_blur == 0;
    let c = parse_color(&cfg.background_color);
    let r = (c.0 & 0xff) as u8;
    let g = ((c.0 >> 8) & 0xff) as u8;
    let b = ((c.0 >> 16) & 0xff) as u8;
    // 暗化越高，毛玻璃底色越不透明
    let alpha = (255u32.saturating_sub(cfg.background_dim.saturating_mul(2) as u32)).clamp(80, 235) as u8;
    let gradient = (alpha as u32) << 24 | (b as u32) << 16 | (g as u32) << 8 | r as u32;
    let policy = AccentPolicy {
        accent_state: if enabled { ACCENT_ENABLE_ACRYLICBLURBEHIND } else { 0 },
        accent_flags: 2,
        gradient_color: gradient,
        animation_id: 0,
    };
    let mut data = WindowCompositionAttributeData {
        attribute: WCA_ACCENT_POLICY,
        data: &policy as *const _ as *const c_void,
        size: std::mem::size_of::<AccentPolicy>() as u32,
    };
    if let Some(f) = swca() {
        let _ = f(hwnd, &mut data);
    }
}

struct Cache {
    key: String,
    bmp: HBITMAP,
    w: i32,
    h: i32,
}

thread_local! {
    static CACHE: RefCell<Option<Cache>> = RefCell::new(None);
    static GPLUS_TOKEN: RefCell<usize> = RefCell::new(0);
}

pub unsafe fn gplus_init() -> bool {
    let mut token = GPLUS_TOKEN.with(|t| *t.borrow());
    if token == 0 {
        let input = GdiplusStartupInput {
            GdiplusVersion: 1,
            DebugEventCallback: 0,
            SuppressBackgroundThread: BOOL(0),
            SuppressExternalCodecs: BOOL(0),
        };
        let st = GdiplusStartup(&mut token, &input, std::ptr::null_mut());
        if st != Status(0) {
            return false;
        }
        GPLUS_TOKEN.with(|t| *t.borrow_mut() = token);
    }
    true
}

unsafe fn make_dib(w: i32, h: i32) -> Option<(HDC, HBITMAP, *mut u8, HGDIOBJ)> {
    let screen = GetDC(None);
    let hdc = CreateCompatibleDC(Some(screen));
    let _ = ReleaseDC(None, screen);
    if hdc.0.is_null() {
        return None;
    }
    let mut bmi = BITMAPINFO::default();
    bmi.bmiHeader.biSize = std::mem::size_of::<BITMAPINFOHEADER>() as u32;
    bmi.bmiHeader.biWidth = w;
    bmi.bmiHeader.biHeight = -h; // 顶向下
    bmi.bmiHeader.biPlanes = 1;
    bmi.bmiHeader.biBitCount = 32;
    bmi.bmiHeader.biCompression = BI_RGB.0;
    let mut bits: *mut c_void = std::ptr::null_mut();
    let std::result::Result::Ok(bmp) = CreateDIBSection(Some(hdc), &bmi, DIB_RGB_COLORS, &mut bits, None, 0) else {
        let _ = DeleteDC(hdc);
        return None;
    };
    if bmp.0.is_null() {
        let _ = DeleteDC(hdc);
        return None;
    }
    let old = SelectObject(hdc, HGDIOBJ(bmp.0));
    Some((hdc, bmp, bits as *mut u8, old))
}

/// 三趟盒式模糊逼近高斯（可分离，滑动窗口 O(wh)，水平+垂直）
unsafe fn box_blur(bits: *mut u8, w: i32, h: i32, radius: i32) {
    if radius <= 0 || bits.is_null() {
        return;
    }
    let w = w as usize;
    let h = h as usize;
    let r = radius as usize;
    let mut tmp = vec![0u8; w * h * 4];
    let len = w * h * 4;
    let src = std::slice::from_raw_parts(bits, len);
    for _pass in 0..3 {
        // 水平：滑动窗口
        for y in 0..h {
            let row = y * w;
            let mut lo = 0usize;
            let mut hi = 0usize;
            let mut sum = [0u32; 4];
            for x in 0..w {
                let want_lo = x.saturating_sub(r);
                let want_hi = (x + r + 1).min(w);
                while lo < want_lo {
                    let i = (row + lo) * 4;
                    for c in 0..4 { sum[c] -= src[i + c] as u32; }
                    lo += 1;
                }
                while hi < want_hi {
                    let i = (row + hi) * 4;
                    for c in 0..4 { sum[c] += src[i + c] as u32; }
                    hi += 1;
                }
                let n = (hi - lo) as u32;
                let o = (row + x) * 4;
                for c in 0..4 { tmp[o + c] = (sum[c] / n) as u8; }
            }
        }
        // 垂直：滑动窗口
        for x in 0..w {
            let mut lo = 0usize;
            let mut hi = 0usize;
            let mut sum = [0u32; 4];
            for y in 0..h {
                let want_lo = y.saturating_sub(r);
                let want_hi = (y + r + 1).min(h);
                while lo < want_lo {
                    let i = (lo * w + x) * 4;
                    for c in 0..4 { sum[c] -= tmp[i + c] as u32; }
                    lo += 1;
                }
                while hi < want_hi {
                    let i = (hi * w + x) * 4;
                    for c in 0..4 { sum[c] += tmp[i + c] as u32; }
                    hi += 1;
                }
                let n = (hi - lo) as u32;
                let o = (y * w + x) * 4;
                let dst = std::slice::from_raw_parts_mut(bits, len);
                for c in 0..4 { dst[o + c] = (sum[c] / n) as u8; }
            }
        }
    }
}

unsafe fn load_gdiplus_bitmap(path: &str) -> Option<HBITMAP> {
    if !gplus_init() {
        return None;
    }
    let p = to_wide(path);
    let mut gp: *mut GpBitmap = std::ptr::null_mut();
    if GdipCreateBitmapFromFile(PCWSTR(p.as_ptr()), &mut gp) != Ok {
        return None;
    }
    let mut hbm = HBITMAP::default();
    let st = GdipCreateHBITMAPFromBitmap(gp, &mut hbm, 0);
    let _ = GdipDisposeImage(gp as *mut GpImage);
    if st != Ok || hbm.0.is_null() {
        return None;
    }
    Some(hbm)
}

/// 预渲染模糊+暗化背景（1/4 分辨率做模糊，再放大，避免全屏逐像素卡顿）
unsafe fn build_backdrop(cfg: &Config, w: i32, h: i32) -> Option<HBITMAP> {
    let src_bmp = load_gdiplus_bitmap(&cfg.background_image)?;
    let mut b = BITMAP::default();
    GetObjectW(HGDIOBJ(src_bmp.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut b as *mut _ as *mut c_void));
    let (sw, sh) = (src_bmp_width(&b), src_bmp_height(&b));
    let mut src_dc = CreateCompatibleDC(None);
    let old_src = SelectObject(src_dc, HGDIOBJ(src_bmp.0));

    // cover 裁切，保持比例铺满目标
    let scale = (w as f32 / sw as f32).max(h as f32 / sh as f32);
    let cw = (w as f32 / scale).round() as i32;
    let ch = (h as f32 / scale).round() as i32;
    let sx = (sw - cw) / 2;
    let sy = (sh - ch) / 2;

    let small_w = (w / 4).max(64);
    let small_h = (h / 4).max(64);
    let (small_dc, small_bmp, small_bits, small_old) = make_dib(small_w, small_h)?;
    let _ = SetStretchBltMode(small_dc, HALFTONE);
    let _ = StretchBlt(
        small_dc, 0, 0, small_w, small_h,
        Some(src_dc), sx, sy, cw, ch, SRCCOPY,
    );

    let radius = ((cfg.background_blur / 4) as i32).clamp(0, 10);
    box_blur(small_bits, small_w, small_h, radius);

    // 暗化混入背景色
    let dim = (cfg.background_dim.clamp(0, 90) as f32) / 100.0;
    let col = parse_color(&cfg.background_color);
    let br = (col.0 & 0xff) as f32;
    let bg = ((col.0 >> 8) & 0xff) as f32;
    let bb = ((col.0 >> 16) & 0xff) as f32;
    let count = (small_w * small_h * 4) as usize;
    let data = std::slice::from_raw_parts_mut(small_bits, count);
    for px in data.chunks_exact_mut(4) {
        px[0] = (px[0] as f32 * (1.0 - dim) + bb * dim) as u8;
        px[1] = (px[1] as f32 * (1.0 - dim) + bg * dim) as u8;
        px[2] = (px[2] as f32 * (1.0 - dim) + br * dim) as u8;
    }

    let (full_dc, full_bmp, _, full_old) = make_dib(w, h)?;
    let _ = SetStretchBltMode(full_dc, HALFTONE);
    let _ = StretchBlt(full_dc, 0, 0, w, h, Some(small_dc), 0, 0, small_w, small_h, SRCCOPY);

    let _ = SelectObject(small_dc, small_old);
    let _ = DeleteDC(small_dc);
    let _ = DeleteObject(HGDIOBJ(small_bmp.0));
    let _ = SelectObject(full_dc, full_old);
    let _ = DeleteDC(full_dc);
    let _ = SelectObject(src_dc, old_src);
    let _ = DeleteDC(src_dc);
    let _ = DeleteObject(HGDIOBJ(src_bmp.0));
    Some(full_bmp)
}

fn src_bmp_width(b: &BITMAP) -> i32 { b.bmWidth.max(1) }
fn src_bmp_height(b: &BITMAP) -> i32 { b.bmHeight.abs().max(1) }

/// 在 WM_PAINT 中绘制遮罩背景；返回 true 表示已绘制（false = 交给 Acrylic 合成器）
pub unsafe fn paint_backdrop(hdc: HDC, rect: &RECT, cfg: &Config) -> bool {
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if w <= 0 || h <= 0 {
        return false;
    }
    if !cfg.background_image.is_empty() {
        let key = format!("{}|{}|{}|{}|{}|{}", cfg.background_image, cfg.background_blur, cfg.background_dim, cfg.background_color, w, h);
        let mut bmp: Option<HBITMAP> = None;
        CACHE.with(|c| {
            let mut guard = c.borrow_mut();
            let need = guard.as_ref().map(|x| x.key != key).unwrap_or(true);
            if need {
                if let Some(nb) = build_backdrop(cfg, w, h) {
                    if let Some(old) = guard.as_ref() {
                        let _ = DeleteObject(HGDIOBJ(old.bmp.0));
                    }
                    *guard = Some(Cache { key: key.clone(), bmp: nb, w, h });
                } else {
                    *guard = None;
                }
            }
            bmp = guard.as_ref().map(|x| x.bmp);
        });
        if let Some(bmp) = bmp {
            let mem = CreateCompatibleDC(Some(hdc));
            let old = SelectObject(mem, HGDIOBJ(bmp.0));
            let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
            let _ = SelectObject(mem, old);
            let _ = DeleteDC(mem);
            return true;
        }
    }
    if cfg.acrylic {
        // Acrylic 由 DWM 合成，不填充不透明色
        return false;
    }
    let brush = CreateSolidBrush(parse_color(&cfg.background_color));
    let _ = FillRect(hdc, rect, brush);
    let _ = DeleteObject(HGDIOBJ(brush.0));
    true
}

thread_local! {
    static SCREEN_CACHE: RefCell<std::collections::HashMap<String, HBITMAP>> =
        RefCell::new(std::collections::HashMap::new());
}

const PW_RENDERFULLCONTENT: u32 = 2;
type FnPrintWindow = unsafe extern "system" fn(HWND, HDC, u32) -> BOOL;

unsafe fn print_window_fn() -> Option<FnPrintWindow> {
    static FN: std::sync::OnceLock<Option<FnPrintWindow>> = std::sync::OnceLock::new();
    *FN.get_or_init(|| {
        let m = GetModuleHandleW(PCWSTR(to_wide("user32.dll").as_ptr())).ok()?;
        let p = GetProcAddress(m, PCSTR(b"PrintWindow\0".as_ptr()))?;
        Some(std::mem::transmute::<*const (), FnPrintWindow>(p as *const ()))
    })
}

fn window_blur_key(cfg: &Config, target: HWND, rect: &RECT) -> String {
    format!("win|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
        target.0 as isize,
        rect.left, rect.top, rect.right, rect.bottom,
        cfg.acrylic, cfg.background_blur, cfg.background_dim, cfg.background_color, cfg.background_image)
}

unsafe fn build_window_blur(cfg: &Config, target: HWND, rect: &RECT) -> Option<HBITMAP> {
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    if w <= 0 || h <= 0 || target.0.is_null() {
        return None;
    }
    // 在遮罩创建前直接抓目标锁定窗口自身的内容，而不是抓屏幕/主屏
    let (full_dc, full_bmp, _, full_old) = make_dib(w, h)?;
    let ok = print_window_fn()
        .map(|f| f(target, full_dc, PW_RENDERFULLCONTENT).as_bool())
        .unwrap_or(false);
    if !ok {
        // 少数不支持 DWM 重定向的窗口退回窗口 DC
        let wdc = GetWindowDC(Some(target));
        if !wdc.0.is_null() {
            let _ = BitBlt(full_dc, 0, 0, w, h, Some(wdc), 0, 0, SRCCOPY);
            let _ = ReleaseDC(Some(target), wdc);
        }
    }

    // 窗口模糊至少暗化 48%：避免亮色窗口（白文档/聊天背景）把白色提示字冲淡
    let out = blur_full_dc(cfg, full_dc, w, h, 48);
    let _ = SelectObject(full_dc, full_old);
    let _ = DeleteDC(full_dc);
    let _ = DeleteObject(HGDIOBJ(full_bmp.0));
    out
}

/// 把 full_dc 中的 w×h 原图缩半、三趟盒式模糊并暗化，返回模糊后的位图。
/// `min_dim` 为最低暗化百分比：用户把 background_dim 调得很低时仍保证白字可读、隐私不透。
unsafe fn blur_full_dc(cfg: &Config, full_dc: HDC, w: i32, h: i32, min_dim: u32) -> Option<HBITMAP> {
    let small_w = (w / 2).max(32);
    let small_h = (h / 2).max(32);
    let (small_dc, small_bmp, small_bits, small_old) = make_dib(small_w, small_h)?;
    let _ = SetStretchBltMode(small_dc, HALFTONE);
    let _ = StretchBlt(small_dc, 0, 0, small_w, small_h, Some(full_dc), 0, 0, w, h, SRCCOPY);

    // 1/2 分辨率下半径 0..15，三趟盒式模糊；30 档等效原图 sigma ≈ 52px
    let radius = ((cfg.background_blur as i32) * 15 / 30).clamp(0, 15);
    box_blur(small_bits, small_w, small_h, radius);

    let dim = (cfg.background_dim.max(min_dim).clamp(0, 90) as f32) / 100.0;
    let col = parse_color(&cfg.background_color);
    let br = (col.0 & 0xff) as f32;
    let bg = ((col.0 >> 8) & 0xff) as f32;
    let bb = ((col.0 >> 16) & 0xff) as f32;
    let count = (small_w * small_h * 4) as usize;
    let data = std::slice::from_raw_parts_mut(small_bits, count);
    for px in data.chunks_exact_mut(4) {
        px[0] = (px[0] as f32 * (1.0 - dim) + bb * dim) as u8;
        px[1] = (px[1] as f32 * (1.0 - dim) + bg * dim) as u8;
        px[2] = (px[2] as f32 * (1.0 - dim) + br * dim) as u8;
    }

    let (out_dc, out_bmp, _, out_old) = make_dib(w, h)?;
    let _ = SetStretchBltMode(out_dc, HALFTONE);
    let _ = StretchBlt(out_dc, 0, 0, w, h, Some(small_dc), 0, 0, small_w, small_h, SRCCOPY);

    let _ = SelectObject(out_dc, out_old);
    let _ = DeleteDC(out_dc);
    let _ = SelectObject(small_dc, small_old);
    let _ = DeleteDC(small_dc);
    let _ = DeleteObject(HGDIOBJ(small_bmp.0));
    Some(out_bmp)
}

thread_local! {
    /// 紧凑对话框独立模糊缓存，避免污染盾牌的目标窗口模糊缓存
    static DIALOG_BLUR: RefCell<Option<(String, HBITMAP)>> = const { RefCell::new(None) };
}

/// 在对话框显示之前预抓背后真实屏幕并写入 DIALOG_BLUR 缓存，
/// 避免窗口已经可见后 BitBlt 抓到自身像素造成发白/自反馈。
pub unsafe fn precache_screen_blur(hwnd: HWND, cfg: &Config) {
    if !cfg.acrylic || cfg.background_blur == 0 { return; }
    let mut cr = RECT::default();
    let mut p = POINT { x: 0, y: 0 };
    if GetClientRect(hwnd, &mut cr).is_err() || !ClientToScreen(hwnd, &mut p).as_bool() {
        return;
    }
    build_screen_blur(p.x, p.y, cr.right, cr.bottom, cfg);
}

unsafe fn build_screen_blur(sx: i32, sy: i32, w: i32, h: i32, cfg: &Config) -> Option<HBITMAP> {
    if w <= 0 || h <= 0 || !cfg.acrylic || cfg.background_blur == 0 { return None; }
    let key = format!("{}|{}|{}|{}|{}|{}|{}|{}",
        sx, sy, w, h, cfg.acrylic, cfg.background_blur, cfg.background_dim, cfg.background_color);
    DIALOG_BLUR.with(|c| {
        let mut g = c.borrow_mut();
        let need = g.as_ref().map(|(k, _)| k != &key).unwrap_or(true);
        if need {
            if let Some(old) = g.take() {
                let _ = DeleteObject(HGDIOBJ(old.1.0));
            }
            let screen = GetDC(None);
            if screen.0.is_null() { return None; }
            let (full_dc, full_bmp, _, full_old) = make_dib(w, h)?;
            let _ = BitBlt(full_dc, 0, 0, w, h, Some(screen), sx, sy, SRCCOPY);
            let _ = ReleaseDC(None, screen);
            // 对话框至少暗化 62%：亮色壁纸/云层下白字仍清晰，不透出可读内容
            let out = blur_full_dc(cfg, full_dc, w, h, 62);
            let _ = SelectObject(full_dc, full_old);
            let _ = DeleteDC(full_dc);
            let _ = DeleteObject(HGDIOBJ(full_bmp.0));
            let Some(out) = out else { return None; };
            *g = Some((key.clone(), out));
        }
        g.as_ref().map(|(_, b)| *b)
    })
}

/// 抓取对话框背后真实屏幕区域并模糊绘制，避免设置验证小窗出现纯黑底
pub unsafe fn paint_screen_blur(hdc: HDC, sx: i32, sy: i32, w: i32, h: i32, cfg: &Config) -> bool {
    let Some(bmp) = build_screen_blur(sx, sy, w, h, cfg) else { return false; };
    let mem = CreateCompatibleDC(Some(hdc));
    let old = SelectObject(mem, HGDIOBJ(bmp.0));
    let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
    let _ = SelectObject(mem, old);
    let _ = DeleteDC(mem);
    true
}

/// 遮罩创建前预抓目标窗口并缓存可调模糊背景；返回 true 表示本次新生成（需要重绘）
pub unsafe fn cache_window_blur(cfg: &Config, target: HWND, rect: &RECT) -> bool {
    if !cfg.acrylic || !cfg.background_image.is_empty() || cfg.background_blur == 0 {
        return false;
    }
    let key = window_blur_key(cfg, target, rect);
    if SCREEN_CACHE.with(|c| c.borrow().contains_key(&key)) {
        return false;
    }
    let Some(bmp) = build_window_blur(cfg, target, rect) else { return false; };
    SCREEN_CACHE.with(|c| {
        let mut guard = c.borrow_mut();
        if guard.len() >= 8 {
            if let Some(old_key) = guard.keys().next().cloned() {
                if let Some(old) = guard.remove(&old_key) {
                    let _ = DeleteObject(HGDIOBJ(old.0));
                }
            }
        }
        guard.insert(key, bmp);
    });
    true
}

/// 绘制缓存的可调模糊背景；返回 true 表示已绘制
pub unsafe fn paint_window_blur(hdc: HDC, target: HWND, rect: &RECT, cfg: &Config) -> bool {
    let key = window_blur_key(cfg, target, rect);
    let bmp = SCREEN_CACHE.with(|c| c.borrow().get(&key).copied());
    let Some(bmp) = bmp else { return false; };
    let w = rect.right - rect.left;
    let h = rect.bottom - rect.top;
    let mem = CreateCompatibleDC(Some(hdc));
    let old = SelectObject(mem, HGDIOBJ(bmp.0));
    let _ = BitBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, SRCCOPY);
    let _ = SelectObject(mem, old);
    let _ = DeleteDC(mem);
    true
}

#[repr(C)]
struct BlendFunction {
    blend_op: u8,
    blend_flags: u8,
    source_constant_alpha: u8,
    alpha_format: u8,
}
type FnAlphaBlend = unsafe extern "system" fn(
    HDC, i32, i32, i32, i32, HDC, i32, i32, i32, i32, BlendFunction,
) -> BOOL;

unsafe fn alpha_blend_fn() -> Option<FnAlphaBlend> {
    static FN: std::sync::OnceLock<Option<FnAlphaBlend>> = std::sync::OnceLock::new();
    *FN.get_or_init(|| {
        // msimg32.dll 默认未被加载，GetModuleHandleW 会失败导致 AlphaBlend 永远退回实色兜底
        let m = LoadLibraryW(PCWSTR(to_wide("msimg32.dll").as_ptr())).ok()?;
        let p = GetProcAddress(m, PCSTR(b"AlphaBlend\0".as_ptr()))?;
        Some(std::mem::transmute::<*const (), FnAlphaBlend>(p as *const ()))
    })
}

/// 圆角真玻璃：SDF 像素级生成透光雾面 + 顶部光泽 + 1px 半透明内高光边，
/// 不使用任何实色边框，彻底消除「深色框 + 色差描边」的塑料感。
/// `highlight` 为内高光强度 0..255，0 表示纯雾面无亮边。
pub unsafe fn glass_round(
    hdc: HDC, r: &RECT, radius: i32, rgb: (u8, u8, u8), alpha: u8, highlight: u8,
) {
    let w = (r.right - r.left).max(1);
    let h = (r.bottom - r.top).max(1);
    if let Some((mdc, bmp, bits, old)) = make_dib(w, h) {
        let rad = (radius.min(w / 2).min(h / 2)).max(1) as f32;
        let data = std::slice::from_raw_parts_mut(bits, (w * h * 4) as usize);
        for y in 0..h as usize {
            let cy = (y as f32 + 0.5).clamp(rad, h as f32 - rad);
            for x in 0..w as usize {
                let cx = (x as f32 + 0.5).clamp(rad, w as f32 - rad);
                let qx = x as f32 + 0.5 - cx;
                let qy = y as f32 + 0.5 - cy;
                let sd = (qx * qx + qy * qy).sqrt() - rad;
                let o = (y * w as usize + x) * 4;
                if sd <= 0.0 {
                    // 有符号距离：圆角矩形任一点到边界的真实像素距离
                    let dist = -sd;
                    let t = y as f32 / h as f32;
                    let glow = (1.0 - t) * (1.0 - t);
                    let mut a = alpha.saturating_add((glow * 24.0) as u8);
                    let mut mix = glow * 0.30;
                    if highlight > 0 && dist <= 1.8 {
                        // 1px 半透明内高光，顶/左更亮，底/右渐弱，模拟玻璃折射亮边
                        let e = (1.0 - dist / 1.8) * (highlight as f32 / 255.0)
                            * if (y as i32) < h / 2 { 1.0 } else { 0.55 };
                        a = a.saturating_add((e * 120.0) as u8);
                        mix = (mix + e * 0.72).min(0.96);
                    }
                    let rr = rgb.0 as f32 * (1.0 - mix) + 242.0 * mix;
                    let gg = rgb.1 as f32 * (1.0 - mix) + 247.0 * mix;
                    let bb = rgb.2 as f32 * (1.0 - mix) + 255.0 * mix;
                    // AC_SRC_ALPHA 要求预乘 RGB
                    data[o] = ((bb as u32 * a as u32 + 127) / 255) as u8;
                    data[o + 1] = ((gg as u32 * a as u32 + 127) / 255) as u8;
                    data[o + 2] = ((rr as u32 * a as u32 + 127) / 255) as u8;
                    data[o + 3] = a;
                } else {
                    data[o] = 0;
                    data[o + 1] = 0;
                    data[o + 2] = 0;
                    data[o + 3] = 0;
                }
            }
        }
        let bf = BlendFunction { blend_op: 0, blend_flags: 0, source_constant_alpha: 255, alpha_format: 1 };
        let ok = alpha_blend_fn()
            .map(|f| f(hdc, r.left, r.top, w, h, mdc, 0, 0, w, h, bf).as_bool())
            .unwrap_or(false);
        if !ok {
            let brush = CreateSolidBrush(COLORREF(
                ((rgb.2 as u32 * alpha as u32 / 255) << 16)
                    | ((rgb.1 as u32 * alpha as u32 / 255) << 8)
                    | (rgb.0 as u32 * alpha as u32 / 255),
            ));
            let d = (radius * 2).max(2);
            let region = CreateRoundRectRgn(r.left, r.top, r.right + 1, r.bottom + 1, d, d);
            if !region.0.is_null() {
                let _ = FillRgn(hdc, region, brush);
                let _ = DeleteObject(HGDIOBJ(region.0));
            }
            let _ = DeleteObject(HGDIOBJ(brush.0));
        }
        let _ = SelectObject(mdc, old);
        let _ = DeleteDC(mdc);
        let _ = DeleteObject(HGDIOBJ(bmp.0));
    }
}

/// 按尺寸找已缓存的目标窗口模糊图并拉伸铺满，让解锁叠层延续锁定状态的模糊/暗化视觉
pub unsafe fn paint_locked_blur(hdc: HDC, w: i32, h: i32, cfg: &Config) -> bool {
    if w <= 0 || h <= 0 {
        return false;
    }
    let suffix = format!(
        "|{}|{}|{}|{}|{}",
        cfg.acrylic, cfg.background_blur, cfg.background_dim,
        cfg.background_color, cfg.background_image
    );
    let bmp = SCREEN_CACHE.with(|c| {
        let g = c.borrow();
        g.iter()
            .find(|(k, _)| k.ends_with(&suffix))
            .map(|(_, v)| *v)
    });
    let Some(bmp) = bmp else { return false; };
    let mut bm = BITMAP::default();
    if GetObjectW(HGDIOBJ(bmp.0), std::mem::size_of::<BITMAP>() as i32, Some(&mut bm as *mut _ as *mut c_void)) == 0 {
        return false;
    }
    let mem = CreateCompatibleDC(Some(hdc));
    let old = SelectObject(mem, HGDIOBJ(bmp.0));
    let _ = SetStretchBltMode(hdc, HALFTONE);
    let _ = StretchBlt(hdc, 0, 0, w, h, Some(mem), 0, 0, bm.bmWidth, bm.bmHeight.abs(), SRCCOPY);
    let _ = SelectObject(mem, old);
    let _ = DeleteDC(mem);
    true
}

/// SDF 圆角覆盖率（1px 抗锯齿），返回 0..max_alpha
fn sdf_round_coverage(x: i32, y: i32, r: &RECT, radius: f32, max_alpha: u8) -> u8 {
    let px = x as f32 + 0.5;
    let py = y as f32 + 0.5;
    let (l, t, rr, bb) = (r.left as f32, r.top as f32, r.right as f32, r.bottom as f32);
    if rr <= l || bb <= t { return 0; }
    let rad = radius.min((rr - l) / 2.0).min((bb - t) / 2.0);
    let cx = px.clamp(l + rad, rr - rad);
    let cy = py.clamp(t + rad, bb - rad);
    let sd = ((px - cx).powi(2) + (py - cy).powi(2)).sqrt() - rad;
    let cov = (-sd + 0.6).clamp(0.0, 1.2) / 1.2;
    (max_alpha as f32 * cov + 0.5) as u8
}

/// 分层窗口抗锯齿圆角卡片：把 paint 的结果与 SDF 圆角 alpha 遮罩合成后交给
/// UpdateLayeredWindow，彻底消除 SetWindowRgn 二值裁剪的圆角毛边锯齿。
pub unsafe fn paint_layered_card<F>(hwnd: HWND, w: i32, h: i32, card: &RECT, shadow: &RECT, paint: F)
where F: FnOnce(HDC) {
    if w <= 0 || h <= 0 { return; }
    let Some((cdc, cbmp, cbits, cold)) = make_dib(w, h) else { return; };
    paint(cdc);
    let Some((ldc, lbmp, lbits, lold)) = make_dib(w, h) else {
        let _ = SelectObject(cdc, cold);
        let _ = DeleteDC(cdc);
        let _ = DeleteObject(HGDIOBJ(cbmp.0));
        return;
    };
    let len = (w * h * 4) as usize;
    let src = std::slice::from_raw_parts(cbits, len);
    let dst = std::slice::from_raw_parts_mut(lbits, len);
    let mut idx = 0;
    for y in 0..h {
        for x in 0..w {
            let a = sdf_round_coverage(x, y, shadow, 22.0, 44)
                .max(sdf_round_coverage(x, y, card, 18.0, 255));
            let k = a as f32 / 255.0;
            dst[idx] = (src[idx] as f32 * k + 0.5) as u8;
            dst[idx + 1] = (src[idx + 1] as f32 * k + 0.5) as u8;
            dst[idx + 2] = (src[idx + 2] as f32 * k + 0.5) as u8;
            dst[idx + 3] = a;
            idx += 4;
        }
    }
    let screen = GetDC(None);
    // 显式传当前窗口位置与尺寸：新建分层窗口首次合成时 pptDst/psize 传 None
    // 会导致 UpdateLayeredWindow 失败并返回全透明（PIN 卡片完全不显示）
    let mut wr = RECT::default();
    if GetWindowRect(hwnd, &mut wr).is_err() {
        let _ = ReleaseDC(None, screen);
        let _ = SelectObject(ldc, lold);
        let _ = DeleteDC(ldc);
        let _ = DeleteObject(HGDIOBJ(lbmp.0));
        let _ = SelectObject(cdc, cold);
        let _ = DeleteDC(cdc);
        let _ = DeleteObject(HGDIOBJ(cbmp.0));
        return;
    }
    let pdst = POINT { x: wr.left, y: wr.top };
    let sz = SIZE { cx: wr.right - wr.left, cy: wr.bottom - wr.top };
    let psrc = POINT { x: 0, y: 0 };
    let bf = BLENDFUNCTION {
        BlendOp: 0, BlendFlags: 0, SourceConstantAlpha: 255, AlphaFormat: AC_SRC_ALPHA as u8,
    };
    let _ = UpdateLayeredWindow(
        hwnd, Some(HDC(screen.0)), Some(&pdst), Some(&sz),
        Some(ldc), Some(&psrc), COLORREF(0), Some(&bf), ULW_ALPHA,
    );
    let _ = ReleaseDC(None, screen);
    let _ = SelectObject(ldc, lold);
    let _ = DeleteDC(ldc);
    let _ = DeleteObject(HGDIOBJ(lbmp.0));
    let _ = SelectObject(cdc, cold);
    let _ = DeleteDC(cdc);
    let _ = DeleteObject(HGDIOBJ(cbmp.0));
}

/// 释放缓存的背景位图
pub unsafe fn clear_backdrop_cache() {
    CACHE.with(|c| {
        if let Some(old) = c.borrow_mut().take() {
            let _ = DeleteObject(HGDIOBJ(old.bmp.0));
        }
    });
    SCREEN_CACHE.with(|c| {
        for (_, bmp) in c.borrow_mut().drain() {
            let _ = DeleteObject(HGDIOBJ(bmp.0));
        }
    });
}
