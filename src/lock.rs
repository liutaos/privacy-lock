#![allow(non_snake_case)]

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::sync::atomic::Ordering;
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::SystemServices::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{Config, MIN_PIN_LEN};
use crate::render::*;
use crate::win::*;

const ID_PIN1: i32 = 101;
const ID_PIN2: i32 = 102;

const TIMER_TOPMOST: usize = 1;

// 与设置界面一致的深色配色（COLORREF = 0x00BBGGRR）
const C_CARD: COLORREF = COLORREF(0x211814);
const C_INPUT: COLORREF = COLORREF(0x2B201B);
const C_BORDER: COLORREF = COLORREF(0x3B2D26);
const C_TEXT: COLORREF = COLORREF(0xF4ECE8);
const C_MUTED: COLORREF = COLORREF(0xD8CCC2);
const C_ACCENT: COLORREF = COLORREF(0xFF8B5E);
const C_ACCENT_HOVER: COLORREF = COLORREF(0xFF9E79);
const C_ACCENT_PRESS: COLORREF = COLORREF(0xE0784C);
const C_ERR: COLORREF = COLORREF(0x7A8CFF);
const C_WHITE: COLORREF = COLORREF(0x00FFFFFF);

const PANEL_W: i32 = 460;
const CARD_INSET: i32 = 8;
const CONTENT_W: i32 = 380;

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum LockMode {
    /// 全虚拟桌面防窥遮罩，需 PIN 解锁
    Privacy,
    /// 退出前验证 PIN
    VerifyExit,
    /// 打开设置 / 修改 PIN 前验证 PIN
    VerifySettings,
    /// 解锁单个受保护窗口
    UnlockWindow,
}

struct LockCtx<'a> {
    cfg: &'a mut Config,
    mode: LockMode,
    done: bool,
    passed: bool,
    first_time: bool,
    anchor: RECT,
    last_focus: HWND,
    /// 弹出解锁框瞬间的前台窗口，用于检测用户是否切去了别的窗口
    initial_fg: HWND,
    /// 用户是否已点击卡片开始输入（armed 后持续失焦才取消解锁）
    armed: bool,
    /// 前台离开叠层的起始时刻，用于失焦防抖，避免输入法/激活抖动直接锁回去
    lost_focus_at: u32,
    /// 连续输错次数与冷却截止时刻（防暴力破解）
    fail_count: u32,
    lock_until: u32,
    err: String,
}

impl<'a> LockCtx<'a> {
    fn title(&self) -> &str {
        match self.mode {
            LockMode::Privacy => "隐私已锁定",
            LockMode::VerifyExit => "退出验证",
            LockMode::VerifySettings => "设置验证",
            LockMode::UnlockWindow => "解锁窗口",
        }
    }

    fn panel_h(&self) -> i32 {
        if self.first_time { 356 } else { 300 }
    }
}


unsafe fn ctx_from(hwnd: HWND) -> Option<&'static mut LockCtx<'static>> {
    let ptr = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut LockCtx<'static>;
    ptr.as_mut()
}

struct Gdi {
    f_title: HFONT,
    f_hint: HFONT,
    f_pin: HFONT,
    f_star: HFONT,
    f_btn: HFONT,
    f_err: HFONT,
    b_card: HBRUSH,
    b_input: HBRUSH,
    b_accent: HBRUSH,
    b_hover: HBRUSH,
    b_press: HBRUSH,
    p_border: HPEN,
    p_accent2: HPEN,
    p_null: HPEN,
}

impl Drop for Gdi {
    fn drop(&mut self) {
        unsafe {
            for f in [self.f_title, self.f_hint, self.f_pin, self.f_btn, self.f_err] {
                let _ = DeleteObject(HGDIOBJ(f.0));
            }
            for b in [self.b_card, self.b_input, self.b_accent, self.b_hover, self.b_press] {
                let _ = DeleteObject(HGDIOBJ(b.0));
            }
            for p in [self.p_border, self.p_accent2, self.p_null] {
                let _ = DeleteObject(HGDIOBJ(p.0));
            }
        }
    }
}

thread_local! {
    static GDI_OWNER: RefCell<Option<Box<Gdi>>> = RefCell::new(None);
    static GDI_PTR: Cell<*const Gdi> = const { Cell::new(std::ptr::null()) };
    static BTN_HOVER: Cell<bool> = const { Cell::new(false) };
    static BTN_PRESS: Cell<bool> = const { Cell::new(false) };
    static CARD_ORIGIN: Cell<(i32, i32)> = const { Cell::new((0, 0)) };
    /// WM_KEYDOWN 已主动插入数字时，跳过 TranslateMessage 随后生成的 WM_CHAR，避免双输
    static CHAR_FROM_KEYDOWN: Cell<bool> = const { Cell::new(false) };
}

unsafe fn font(size: i32, bold: bool) -> HFONT {
    let face = to_wide("Microsoft YaHei UI");
    CreateFontW(
        -size, 0, 0, 0,
        if bold { FW_SEMIBOLD.0 as i32 } else { FW_NORMAL.0 as i32 },
        0, 0, 0,
        DEFAULT_CHARSET,
        OUT_DEFAULT_PRECIS,
        CLIP_DEFAULT_PRECIS,
        CLEARTYPE_QUALITY,
        DEFAULT_PITCH.0 as u32 | FF_SWISS.0 as u32,
        PCWSTR(face.as_ptr()),
    )
}

unsafe fn gdi() -> &'static Gdi {
    let ptr = GDI_PTR.with(|p| p.get());
    if !ptr.is_null() {
        return &*ptr;
    }
    GDI_OWNER.with(|cell| {
        let mut b = cell.borrow_mut();
        if b.is_none() {
            let boxed = Box::new(Gdi {
                f_title: font(27, true),
                f_hint: font(13, false),
                f_pin: font(22, false),
                f_star: font(26, true),
                f_btn: font(15, true),
                f_err: font(13, false),
                b_card: CreateSolidBrush(C_CARD),
                b_input: CreateSolidBrush(C_INPUT),
                b_accent: CreateSolidBrush(C_ACCENT),
                b_hover: CreateSolidBrush(C_ACCENT_HOVER),
                b_press: CreateSolidBrush(C_ACCENT_PRESS),
                p_border: CreatePen(PS_SOLID, 1, C_BORDER),
                p_accent2: CreatePen(PS_SOLID, 2, C_ACCENT),
                p_null: CreatePen(PS_NULL, 0, COLORREF(0)),
            });
            let p = &*boxed as *const Gdi;
            *b = Some(boxed);
            GDI_PTR.with(|c| c.set(p));
        }
    });
    &*GDI_PTR.with(|p| p.get())
}

unsafe fn fill_round(hdc: HDC, r: &RECT, radius: i32, fill: HBRUSH, border: HPEN) {
    let ob = SelectObject(hdc, HGDIOBJ(fill.0));
    let op = SelectObject(hdc, HGDIOBJ(border.0));
    let _ = RoundRect(hdc, r.left, r.top, r.right, r.bottom, radius, radius);
    let _ = SelectObject(hdc, ob);
    let _ = SelectObject(hdc, op);
}

unsafe fn draw_text(hdc: HDC, r: &RECT, s: &str, f: HFONT, color: COLORREF, align: DRAW_TEXT_FORMAT) {
    let of = SelectObject(hdc, HGDIOBJ(f.0));
    let _ = SetTextColor(hdc, color);
    let _ = SetBkMode(hdc, TRANSPARENT);
    let mut t = to_wide(s);
    let _ = DrawTextW(hdc, &mut t, r as *const RECT as *mut RECT, align);
    let _ = SelectObject(hdc, of);
}

fn rect(x: i32, y: i32, w: i32, h: i32) -> RECT {
    RECT { left: x, top: y, right: x + w, bottom: y + h }
}

fn card_rect() -> RECT {
    let (x, y) = CARD_ORIGIN.with(|c| c.get());
    rect(x + CARD_INSET, y + CARD_INSET, PANEL_W - CARD_INSET * 2, 0)
}

/// 卡片内输入控件几何：外框 + 内嵌无边框 EDIT
fn input_geometry(y_off: i32) -> (RECT, RECT) {
    let card = card_rect();
    let frame = rect(card.left + 32, card.top + y_off, CONTENT_W, 46);
    // 单行 EDIT 的密码圆点相对字体行高偏上，下移并收紧控件高度使圆点与光标落在玻璃框正中
    let edit = rect(frame.left + 10, frame.top + 9, frame.right - frame.left - 20, frame.bottom - frame.top - 9);
    (frame, edit)
}

fn button_rect(first_time: bool) -> RECT {
    let card = card_rect();
    rect(card.left + 32, card.top + if first_time { 232 } else { 176 }, CONTENT_W, 44)
}

fn err_rect(first_time: bool) -> RECT {
    let card = card_rect();
    rect(card.left, card.top + if first_time { 288 } else { 232 }, card.right - card.left, 24)
}

unsafe fn add_edit(parent: HWND, id: i32, r: RECT, f: HFONT) -> HWND {
    let cname = to_wide("EDIT");
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(WS_EX_TRANSPARENT.0),
        PCWSTR(cname.as_ptr()),
        PCWSTR(to_wide("").as_ptr()),
        WINDOW_STYLE((ES_PASSWORD | ES_CENTER) as u32 | WS_CHILD.0 | WS_VISIBLE.0),
        r.left, r.top, r.right - r.left, r.bottom - r.top,
        Some(parent),
        Some(HMENU(id as *mut c_void)),
        Some(HINSTANCE(GetWindowLongPtrW(parent, GWLP_HINSTANCE) as *mut c_void)),
        None,
    )
    .unwrap_or_default();
    if !hwnd.0.is_null() {
        let _ = SendMessageW(hwnd, WM_SETFONT, Some(WPARAM(f.0 as usize)), Some(LPARAM(1)));
        // 密码字符设为不可见的全角空格：EDIT 只负责光标步进，星号由父窗自绘以精确控制间距
        let _ = SendMessageW(hwnd, EM_SETPASSWORDCHAR, Some(WPARAM('\u{3000}' as usize)), None);
        disable_ime(hwnd);
    }
    hwnd
}

/// PIN 掩码自绘：每格宽度等于 EDIT 的全角空格步进，星号居中于格内，字符间留出舒展间距
unsafe fn paint_pin_stars(hdc: HDC, frame: &RECT, edit: HWND) {
    if edit.0.is_null() { return; }
    let mut buf = [0u16; 64];
    let n = GetWindowTextW(edit, &mut buf) as usize;
    if n == 0 { return; }
    let step = {
        let edc = GetDC(Some(edit));
        let mut sz = SIZE::default();
        let of = SelectObject(edc, HGDIOBJ(gdi().f_pin.0));
        let ws = to_wide("\u{3000}");
        let _ = GetTextExtentPoint32W(edc, &ws, &mut sz);
        let _ = SelectObject(edc, of);
        let _ = ReleaseDC(Some(edit), edc);
        sz.cx.max(22)
    };
    let total = step * n as i32;
    let start = frame.left + (frame.right - frame.left - total) / 2;
    let h = frame.bottom - frame.top;
    for i in 0..n {
        let cell = rect(start + (i as i32) * step, frame.top + 2, step, h - 2);
        draw_text(hdc, &cell, "✱", gdi().f_star, C_TEXT, DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }
}

unsafe fn focus_pin(hwnd: HWND, preferred: HWND) {
    let pin = GetDlgItem(Some(hwnd), ID_PIN1).unwrap_or_default();
    let target = if !preferred.0.is_null() && IsWindow(Some(preferred)).as_bool() && IsChild(hwnd, preferred).as_bool() {
        preferred
    } else {
        pin
    };
    if !target.0.is_null() {
        let _ = SetFocus(Some(target));
    }
}

/// 强制 PIN 叠层压在所有 TOPMOST 遮罩之上，并把焦点兜底拉回 PIN 输入框
unsafe fn raise_overlay(hwnd: HWND) {
    set_topmost(hwnd);
    // 托盘菜单/通知面板打开时绝不抢焦点，否则菜单会被立刻关掉
    if tray_or_menu_foreground() {
        return;
    }
    let fg = GetForegroundWindow();
    let need_fg = fg != hwnd;
    if need_fg {
        let me = GetCurrentThreadId();
        let fg_tid = if fg.0.is_null() { 0 } else { GetWindowThreadProcessId(fg, None) };
        let my_tid = GetWindowThreadProcessId(hwnd, None);
        if fg_tid != 0 && fg_tid != my_tid { let _ = AttachThreadInput(me, fg_tid, true); }
        if fg_tid != my_tid { let _ = AttachThreadInput(me, my_tid, true); }
        let _ = BringWindowToTop(hwnd);
        let _ = SetForegroundWindow(hwnd);
        if fg_tid != my_tid { let _ = AttachThreadInput(me, my_tid, false); }
        if fg_tid != 0 && fg_tid != my_tid { let _ = AttachThreadInput(me, fg_tid, false); }
    }
    let f = GetFocus();
    if !IsChild(hwnd, f).as_bool() {
        let preferred = ctx_from(hwnd).map(|c| c.last_focus).unwrap_or_default();
        focus_pin(hwnd, preferred);
    }
}

/// 只置顶、不抢前台焦点（单窗解锁用）
unsafe fn raise_overlay_noactivate(hwnd: HWND) {
    // 已置顶且可见就不重复 SetWindowPos，避免 150ms 定时器不断挤掉截图浮层 Z 序并触发重绘
    if is_topmost(hwnd) && IsWindowVisible(hwnd).as_bool() {
        return;
    }
    let _ = SetWindowPos(
        hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE | SWP_SHOWWINDOW,
    );
}

/// 放弃解锁：关闭 PIN 框并让受保护窗口回到锁定遮罩状态
unsafe fn cancel_overlay(hwnd: HWND) {
    if let Some(c) = ctx_from(hwnd) {
        c.armed = false;
        c.done = true;
        c.passed = false;
    }
    let _ = DestroyWindow(hwnd);
}

unsafe fn set_error(hwnd: HWND, text: &str) {
    if let Some(c) = ctx_from(hwnd) {
        c.err = text.to_string();
    }
    let w = to_wide("");
    for id in [ID_PIN1, ID_PIN2] {
        let pin = GetDlgItem(Some(hwnd), id).unwrap_or_default();
        if !pin.0.is_null() {
            let _ = SetWindowTextW(pin, PCWSTR(w.as_ptr()));
        }
    }
    repaint_overlay(hwnd);
    let pin = GetDlgItem(Some(hwnd), ID_PIN1).unwrap_or_default();
    if !pin.0.is_null() {
        let _ = SetFocus(Some(pin));
    }
}

unsafe fn try_unlock(hwnd: HWND) {
    let ctx = match ctx_from(hwnd) {
        Some(c) => c,
        None => return,
    };
    let now = GetTickCount();
    // 连续输错触发指数退避，阻断在线暴力破解
    if now < ctx.lock_until {
        set_error(hwnd, "尝试过于频繁，请稍后再试");
        return;
    }
    let pin1_hwnd = GetDlgItem(Some(hwnd), ID_PIN1).unwrap_or_default();
    let mut buf = [0u16; 128];
    let n = GetWindowTextW(pin1_hwnd, &mut buf);
    let pin1 = String::from_utf16_lossy(&buf[..n as usize]);
    let first_time = ctx.first_time;

    if first_time {
        let pin2_hwnd = GetDlgItem(Some(hwnd), ID_PIN2).unwrap_or_default();
        let mut buf2 = [0u16; 128];
        let n2 = GetWindowTextW(pin2_hwnd, &mut buf2);
        let pin2 = String::from_utf16_lossy(&buf2[..n2 as usize]);
        if pin1.len() < MIN_PIN_LEN {
            set_error(hwnd, &format!("PIN 至少 {} 位数字", MIN_PIN_LEN));
            return;
        }
        if !pin1.bytes().all(|b| b.is_ascii_digit()) {
            set_error(hwnd, "PIN 只能包含数字");
            return;
        }
        if pin1 != pin2 {
            set_error(hwnd, "两次输入不一致");
            return;
        }
        ctx.cfg.set_pin(&pin1);
        let _ = ctx.cfg.save();
        ctx.passed = true;
        ctx.done = true;
        let _ = DestroyWindow(hwnd);
        return;
    }

    if ctx.cfg.verify_pin(&pin1) {
        ctx.passed = true;
        ctx.done = true;
        let _ = DestroyWindow(hwnd);
    } else {
        ctx.fail_count += 1;
        if ctx.fail_count >= 3 {
            let wait = 2000u32.saturating_mul(1u32 << (ctx.fail_count - 3).min(5)).min(60_000);
            ctx.lock_until = now.saturating_add(wait);
        }
        set_error(hwnd, "PIN 错误，请重试");
    }
}

type RawWndProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

unsafe fn call_orig(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let orig = GetWindowLongPtrW(hwnd, GWLP_USERDATA);
    if orig != 0 {
        CallWindowProcW(Some(std::mem::transmute::<isize, RawWndProc>(orig)), hwnd, msg, wparam, lparam)
    } else {
        DefWindowProcW(hwnd, msg, wparam, lparam)
    }
}

unsafe fn subclass(hwnd: HWND, proc: RawWndProc) {
    if hwnd.0.is_null() { return; }
    let orig = SetWindowLongPtrW(hwnd, GWLP_WNDPROC, proc as *const () as usize as isize);
    if orig != 0 {
        let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, orig);
    }
}

/// 输入框聚焦边框变化时，重绘整个外框（含圆角两端，避免残留旧描边形成蓝色弧线）
unsafe fn invalidate_input_frame(hwnd: HWND) {
    let parent = GetParent(hwnd).unwrap_or_default();
    if parent.0.is_null() { return; }
    let mut r = RECT::default();
    if GetWindowRect(hwnd, &mut r).is_err() { return; }
    let mut p = POINT { x: r.left - 14, y: r.top - 6 };
    let _ = ScreenToClient(parent, &mut p);
    repaint_overlay(parent);
}

/// 子类化 PIN EDIT：回车直接提交、只允许数字、Tab 在两次输入间切换
unsafe extern "system" fn pin_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    let parent = GetParent(hwnd).unwrap_or_default();
    match msg {
        WM_KEYDOWN => {
            // 任何新按键先清掉上一轮遗留的去重标记
            CHAR_FROM_KEYDOWN.set(false);
            let vk = wparam.0 as u16;
            if vk == VK_RETURN.0 as u16 {
                try_unlock(parent);
                return LRESULT(0);
            }
            if vk == VK_TAB.0 as u16 {
                let other_id = if GetDlgCtrlID(hwnd) == ID_PIN1 { ID_PIN2 } else { ID_PIN1 };
                let other = GetDlgItem(Some(parent), other_id).unwrap_or_default();
                if !other.0.is_null() {
                    let _ = SetFocus(Some(other));
                    return LRESULT(0);
                }
            }
            if vk == VK_ESCAPE.0 as u16 || vk == VK_MENU.0 as u16 || vk == VK_LWIN.0 as u16 || vk == VK_RWIN.0 as u16 {
                return LRESULT(0);
            }
            // 主键区/小键盘数字直接按 VK 落字：即使输入法仍拦截 WM_CHAR 也能输入
            if let Some(d) = digit_vk(vk) {
                CHAR_FROM_KEYDOWN.set(true);
                let r = call_orig(hwnd, WM_CHAR, WPARAM(d as usize), LPARAM(1));
                invalidate_input_frame(hwnd);
                return r;
            }
        }
        WM_CHAR => {
            if CHAR_FROM_KEYDOWN.replace(false) {
                return LRESULT(0);
            }
            let ch = wparam.0 as u16;
            if !(ch == 8 || ch == 13 || (ch >= 48 && ch <= 57)) {
                return LRESULT(0);
            }
        }
        WM_IME_CHAR | WM_IME_STARTCOMPOSITION | WM_PASTE => return LRESULT(0),
        WM_KEYUP => CHAR_FROM_KEYDOWN.set(false),
        WM_SETFOCUS | WM_KILLFOCUS => {
            CHAR_FROM_KEYDOWN.set(false);
            invalidate_input_frame(hwnd);
        }
        _ => {}
    }
    let r = call_orig(hwnd, msg, wparam, lparam);
    if matches!(msg, WM_CHAR | WM_KEYDOWN | WM_SETTEXT | WM_CLEAR | WM_CUT) {
        invalidate_input_frame(hwnd);
    }
    r
}

unsafe fn pt_in(x: i32, y: i32, r: &RECT) -> bool {
    x >= r.left && x < r.right && y >= r.top && y < r.bottom
}

fn client_point(lparam: LPARAM) -> (i32, i32) {
    let p = POINT { x: (lparam.0 & 0xffff) as i16 as i32, y: ((lparam.0 >> 16) & 0xffff) as i16 as i32 };
    (p.x, p.y)
}

unsafe fn invalidate_btn(hwnd: HWND, _first_time: bool) {
    repaint_overlay(hwnd);
}

unsafe fn paint_input_frame(hdc: HDC, f: &RECT, focused: bool) {
    // 单层透镜式输入框：不画外扩光晕，避免与内高光框形成双轮廓错位；
    // 聚焦仅提高玻璃通透度与内高光强度
    glass_round(
        hdc, f, 11, (218, 232, 255),
        if focused { 34 } else { 14 },
        if focused { 235 } else { 125 },
    );
}

unsafe extern "system" fn overlay_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            let ctx = cs.lpCreateParams as *mut LockCtx<'_>;
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, ctx as isize);
            let c = &*ctx;
            let g = gdi();

            let (_, e1) = input_geometry(114);
            let pin1 = add_edit(hwnd, ID_PIN1, e1, g.f_pin);
            subclass(pin1, pin_proc);
            if c.first_time {
                let (_, e2) = input_geometry(172);
                let pin2 = add_edit(hwnd, ID_PIN2, e2, g.f_pin);
                subclass(pin2, pin_proc);
            }

            let interval = if matches!(c.mode, LockMode::UnlockWindow | LockMode::VerifySettings) { 150 } else { 500 };
            let _ = SetTimer(Some(hwnd), TIMER_TOPMOST, interval, None);
            if !matches!(c.mode, LockMode::UnlockWindow | LockMode::VerifySettings) {
                // 卡片式小窗已用圆角区域裁掉多余矩形，不覆盖任务栏，无需托盘挖洞
                cutout_tray(hwnd);
            }
            if matches!(c.mode, LockMode::UnlockWindow | LockMode::VerifySettings) {
                // 单窗解锁与设置验证只置顶，绝不主动抢前台焦点；用户点击卡片后再聚焦输入
                raise_overlay_noactivate(hwnd);
            } else {
                let _ = SetFocus(Some(pin1));
                raise_overlay(hwnd);
            }
            // 叠层本身不再叠加 Acrylic：子控件（EDIT）会被 DWM 材质混合冲淡成灰白
            LRESULT(0)
        }
        WM_KEYDOWN => {
            CHAR_FROM_KEYDOWN.set(false);
            let vk = wparam.0 as u16;
            if vk == VK_RETURN.0 as u16 {
                try_unlock(hwnd);
                LRESULT(0)
            } else if vk == VK_ESCAPE.0 as u16 || vk == VK_MENU.0 as u16 || vk == VK_LWIN.0 as u16 || vk == VK_RWIN.0 as u16 {
                LRESULT(0)
            } else {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            }
        }
        WM_CHAR => {
            let ch = wparam.0 as u16;
            if ch == 8 || ch == 13 || (ch >= 48 && ch <= 57) {
                DefWindowProcW(hwnd, msg, wparam, lparam)
            } else {
                LRESULT(0)
            }
        }
        WM_IME_CHAR | WM_IME_STARTCOMPOSITION => LRESULT(0),
        WM_KEYUP => {
            CHAR_FROM_KEYDOWN.set(false);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_MOUSEMOVE => {
            let (x, y) = client_point(lparam);
            if let Some(c) = ctx_from(hwnd) {
                let over = pt_in(x, y, &button_rect(c.first_time));
                if BTN_HOVER.with(|h| h.replace(over)) != over {
                    invalidate_btn(hwnd, c.first_time);
                }
                if over {
                    let mut tme = TRACKMOUSEEVENT {
                        cbSize: std::mem::size_of::<TRACKMOUSEEVENT>() as u32,
                        dwFlags: TME_LEAVE,
                        hwndTrack: hwnd,
                        dwHoverTime: 0,
                    };
                    let _ = TrackMouseEvent(&mut tme);
                }
            }
            LRESULT(0)
        }
        WM_MOUSELEAVE => {
            BTN_HOVER.with(|h| h.set(false));
            BTN_PRESS.with(|p| p.set(false));
            if let Some(c) = ctx_from(hwnd) {
                invalidate_btn(hwnd, c.first_time);
            }
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            let (x, y) = client_point(lparam);
            if let Some(c) = ctx_from(hwnd) {
                if c.mode == LockMode::UnlockWindow {
                    if tray_or_menu_foreground() {
                        return LRESULT(0);
                    }
                    let card = card_rect();
                    let cr = rect(card.left, card.top, card.right - card.left, c.panel_h() - CARD_INSET * 2);
                    if !pt_in(x, y, &cr) {
                        // 点卡片外视为放弃解锁，恢复为锁定遮罩
                        cancel_overlay(hwnd);
                        return LRESULT(0);
                    }
                }
            }
            if ctx_from(hwnd).map(|c| matches!(c.mode, LockMode::UnlockWindow | LockMode::VerifySettings)).unwrap_or(false) {
                raise_overlay_noactivate(hwnd);
            } else {
                raise_overlay(hwnd);
            }
            if let Some(c) = ctx_from(hwnd) {
                if pt_in(x, y, &button_rect(c.first_time)) {
                    // 点击解锁按钮本身不算「开始交互」，否则成功销毁叠层时会被失焦看门狗误撤销
                    BTN_PRESS.with(|p| p.set(true));
                    invalidate_btn(hwnd, c.first_time);
                    return LRESULT(0);
                }
                if c.mode == LockMode::UnlockWindow {
                    c.armed = true;
                }
                let (f1, _) = input_geometry(114);
                if c.first_time {
                    let (f2, _) = input_geometry(172);
                    if pt_in(x, y, &f2) {
                        let pin2 = GetDlgItem(Some(hwnd), ID_PIN2).unwrap_or_default();
                        let _ = SetFocus(Some(pin2));
                        return LRESULT(0);
                    }
                }
                if pt_in(x, y, &f1) {
                    let pin1 = GetDlgItem(Some(hwnd), ID_PIN1).unwrap_or_default();
                    let _ = SetFocus(Some(pin1));
                    return LRESULT(0);
                }
            }
            let target = ctx_from(hwnd).map(|c| c.last_focus).unwrap_or_default();
            focus_pin(hwnd, target);
            LRESULT(0)
        }
        WM_LBUTTONUP => {
            let (x, y) = client_point(lparam);
            let was_pressed = BTN_PRESS.with(|p| p.replace(false));
            if let Some(c) = ctx_from(hwnd) {
                let in_btn = pt_in(x, y, &button_rect(c.first_time));
                invalidate_btn(hwnd, c.first_time);
                if was_pressed && in_btn {
                    try_unlock(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_TOPMOST {
                // 嵌套模态循环中 WM_TIMER 优先级最低，主动投递普通消息驱动盾牌持续跟随
                if ctx_from(hwnd).map(|c| c.mode == LockMode::VerifySettings).unwrap_or(false) {
                    let main = MAIN_HWND.load(Ordering::SeqCst) as isize;
                    if main != 0 {
                        let _ = PostMessageW(Some(HWND(main as *mut c_void)), WM_CHECK_TRIGGERS, WPARAM(0), LPARAM(0));
                    }
                    // 只维持 Z 序，绝不抢走用户当前窗口焦点
                    raise_overlay_noactivate(hwnd);
                    return LRESULT(0);
                }
                let single = ctx_from(hwnd).map(|c| c.mode == LockMode::UnlockWindow).unwrap_or(false);
                if single {
                    if let Some(c) = ctx_from(hwnd) {
                        if !c.passed && !tray_or_menu_foreground() {
                            let fg = GetForegroundWindow();
                            let on_overlay = fg == hwnd || IsChild(hwnd, fg).as_bool();
                            if on_overlay || (!c.armed && fg == c.initial_fg) {
                                // 焦点在叠层上（含输入法候选窗瞬时抢焦后回落到叠层）：清零失焦计时
                                c.lost_focus_at = 0;
                            } else if c.lost_focus_at == 0 {
                                c.lost_focus_at = GetTickCount();
                            } else if GetTickCount().saturating_sub(c.lost_focus_at) >= 1200 {
                                // 持续离开超过 1.2 秒才认定用户主动放弃解锁，恢复锁定
                                cancel_overlay(hwnd);
                                return LRESULT(0);
                            }
                        }
                    }
                    // 只维持 Z 序，绝不抢焦点
                    raise_overlay_noactivate(hwnd);
                } else if !capture_overlay_active() {
                    // 持续保证叠层压在所有 shield 之上；截图浮层期间不与之争 Z 序
                    raise_overlay(hwnd);
                }
            }
            LRESULT(0)
        }
        WM_ACTIVATE => {
            if let Some(c) = ctx_from(hwnd) {
                if wparam.0 == WA_INACTIVE as usize {
                    // 不在 WA_INACTIVE 里立即取消：输入法候选窗、按钮激活切换等瞬时失焦
                    // 会让 PIN 框一闪就没。统一交给 TIMER 的 1.2s 持续失焦判定。
                    let f = GetFocus();
                    if !f.0.is_null() && IsChild(hwnd, f).as_bool() {
                        c.last_focus = f;
                    }
                } else if !matches!(c.mode, LockMode::UnlockWindow | LockMode::VerifySettings) {
                    raise_overlay(hwnd);
                    if !tray_or_menu_foreground() {
                        focus_pin(hwnd, c.last_focus);
                    }
                }
            }
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_CLOSE => LRESULT(0),
        WM_SYSCOMMAND if (wparam.0 & 0xfff0) == SC_CLOSE as usize => LRESULT(0),
        WM_DESTROY => {
            let _ = KillTimer(Some(hwnd), TIMER_TOPMOST);
            if let Some(c) = ctx_from(hwnd) {
                c.done = true;
            }
            LRESULT(0)
        }
        WM_CTLCOLOREDIT => {
            let hdc = HDC(wparam.0 as *mut c_void);
            let _ = SetTextColor(hdc, C_TEXT);
            let _ = SetBkMode(hdc, TRANSPARENT);
            // 透明 EDIT：玻璃底由父窗统一绘制，杜绝双层叠加发闷与圆角错位
            LRESULT(GetStockObject(HOLLOW_BRUSH).0 as isize)
        }
        WM_ERASEBKGND => LRESULT(1),
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let _ = BeginPaint(hwnd, &mut ps);
            let _ = EndPaint(hwnd, &ps);
            if let Some(c) = ctx_from(hwnd) {
                if matches!(c.mode, LockMode::UnlockWindow | LockMode::VerifySettings) {
                    paint_overlay_card(hwnd, c);
                }
            }
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

/// 把卡片内容画到离屏 DC（分层窗口与普通窗口共用）
unsafe fn draw_overlay_content(hdc: HDC, hwnd: HWND, c: &LockCtx) {
    let g = gdi();
    let mut client = RECT::default();
    let _ = GetClientRect(hwnd, &mut client);
    // 优先复用遮罩缓存的目标窗口模糊底；未锁定时抓背后真实屏幕区域做模糊
    let mut painted = paint_locked_blur(hdc, client.right, client.bottom, c.cfg)
        || paint_backdrop(hdc, &client, c.cfg);
    if !painted && matches!(c.mode, LockMode::VerifySettings | LockMode::UnlockWindow) {
        let mut p = POINT { x: 0, y: 0 };
        let _ = ClientToScreen(hwnd, &mut p);
        painted = paint_screen_blur(hdc, p.x, p.y, client.right, client.bottom, c.cfg);
    }
    if !painted {
        let bg = CreateSolidBrush(parse_color(&c.cfg.background_color));
        let _ = FillRect(hdc, &client, bg);
        let _ = DeleteObject(HGDIOBJ(bg.0));
    }
    let mut card = card_rect();
    card.bottom = card.top + c.panel_h() - CARD_INSET * 2;
    let cw = card.right - card.left;

    // 柔和投影让玻璃浮起，再铺通透雾面卡片（无实色边框）
    let shadow = rect(card.left - 6, card.top - 4, cw + 12, card.bottom - card.top + 12);
    glass_round(hdc, &shadow, 22, (0, 0, 0), 44, 0);
    glass_round(hdc, &card, 18, (186, 206, 238), 30, 155);

    // 顶部蓝色短横线
    let accent_bar = rect(card.left + cw / 2 - 18, card.top + 20, 36, 3);
    fill_round(hdc, &accent_bar, 2, g.b_accent, g.p_null);

    draw_text(hdc, &rect(card.left, card.top + 34, cw, 40), c.title(), g.f_title, C_TEXT,
        DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    let hint = match c.mode {
        LockMode::VerifySettings if !c.first_time => "请输入 PIN 以打开设置".to_string(),
        _ if c.first_time => format!("首次使用，请设置解锁 PIN（至少 {} 位数字）", MIN_PIN_LEN),
        _ => "请输入 PIN 解锁".to_string(),
    };
    draw_text(hdc, &rect(card.left, card.top + 78, cw, 24),
        &hint, g.f_hint, C_MUTED, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

    let focus = GetFocus();
    let (f1, _) = input_geometry(114);
    let pin1 = GetDlgItem(Some(hwnd), ID_PIN1).unwrap_or_default();
    paint_input_frame(hdc, &f1, focus == pin1);
    paint_pin_stars(hdc, &f1, pin1);
    if c.first_time {
        let (f2, _) = input_geometry(172);
        let pin2 = GetDlgItem(Some(hwnd), ID_PIN2).unwrap_or_default();
        paint_input_frame(hdc, &f2, focus == pin2);
        paint_pin_stars(hdc, &f2, pin2);
    }

    // 自绘玻璃解锁按钮：蓝色半透明 + 高光描边
    let btn = button_rect(c.first_time);
    let hover = BTN_HOVER.with(|h| h.get());
    let press = BTN_PRESS.with(|p| p.get());
    let btn_alpha = if press { 168 } else if hover { 132 } else { 98 };
    glass_round(hdc, &btn, 11, (96, 144, 255), btn_alpha, 195);
    let btn_text = match c.mode {
        LockMode::VerifySettings if !c.first_time => "验证并进入",
        _ if c.first_time => "设置并解锁",
        _ => "解锁",
    };
    draw_text(hdc, &btn, btn_text,
        g.f_btn, C_WHITE, DT_CENTER | DT_VCENTER | DT_SINGLELINE);

    if !c.err.is_empty() {
        draw_text(hdc, &err_rect(c.first_time), &c.err, g.f_err, C_ERR,
            DT_CENTER | DT_VCENTER | DT_SINGLELINE);
    }
}

/// 分层窗口抗锯齿重绘：圆角区域外 alpha=0，透出真实壁纸
unsafe fn paint_overlay_card(hwnd: HWND, c: &LockCtx) {
    let mut client = RECT::default();
    if GetClientRect(hwnd, &mut client).is_err() { return; }
    let w = client.right - client.left;
    let h = client.bottom - client.top;
    let mut card = card_rect();
    card.bottom = card.top + c.panel_h() - CARD_INSET * 2;
    let cw = card.right - card.left;
    let shadow = rect(card.left - 6, card.top - 4, cw + 12, card.bottom - card.top + 12);
    paint_layered_card(hwnd, w, h, &card, &shadow, |hdc| draw_overlay_content(hdc, hwnd, c));
}

/// 统一刷新：分层小窗走 UpdateLayeredWindow，全屏叠层走 InvalidateRect
unsafe fn repaint_overlay(hwnd: HWND) {
    if let Some(c) = ctx_from(hwnd) {
        if matches!(c.mode, LockMode::UnlockWindow | LockMode::VerifySettings) {
            paint_overlay_card(hwnd, c);
            return;
        }
    }
    let _ = InvalidateRect(Some(hwnd), None, false);
}

/// 关闭可能残留的旧遮罩/解锁小窗，避免多重弹窗叠加
unsafe fn close_existing_overlays() {
    unsafe extern "system" fn cb(hwnd: HWND, _lp: LPARAM) -> BOOL {
        let mut c = [0u16; 128];
        let n = GetClassNameW(hwnd, &mut c);
        if from_wide(c.as_ptr(), n) == "PrivacyLockOverlay" {
            let _ = DestroyWindow(hwnd);
        }
        BOOL(1)
    }
    let _ = EnumWindows(Some(cb), LPARAM(0));
}

/// 运行锁定遮罩，返回是否通过 PIN 验证；anchor 用于单窗解锁时定位面板
pub unsafe fn run_lock(cfg: &mut Config, hinstance: HINSTANCE, mode: LockMode, anchor: Option<RECT>) -> bool {
    let _guard = modal_guard();
    let _pin_guard = if mode == LockMode::VerifySettings { Some(pin_verify_guard()) } else { None };
    close_existing_overlays();
    let initial_fg = if mode == LockMode::UnlockWindow { GetForegroundWindow() } else { HWND::default() };
    let mut ctx = LockCtx {
        first_time: cfg.pin_hash.is_empty(),
        cfg,
        mode,
        done: false,
        passed: false,
        anchor: anchor.unwrap_or_default(),
        last_focus: HWND::default(),
        initial_fg,
        armed: false,
        lost_focus_at: 0,
        fail_count: 0,
        lock_until: 0,
        err: String::new(),
    };
    register_class("PrivacyLockOverlay", overlay_proc, hinstance, black_brush())
        .expect("register overlay class");

    let ph = ctx.panel_h();
    let (vx, vy, vw, vh) = virtual_screen_rect();
    // 全屏锁/退出验证覆盖整个虚拟桌面；单窗解锁只覆盖目标窗口局部，
    // 不再把其他屏幕和不相关程序一起遮黑。
    let (x, y, w, h) = match mode {
        // 设置验证不铺全屏：主屏居中紧凑对话框，盾牌继续维护受保护窗口遮挡
        LockMode::VerifySettings => {
            let w = PANEL_W + 96;
            let h = ph + 96;
            let (sw, sh) = screen_size();
            ((sw - w) / 2, (sh - h) / 2, w, h)
        }
        LockMode::Privacy | LockMode::VerifyExit => (vx, vy, vw, vh),
        LockMode::UnlockWindow => {
            let a = ctx.anchor;
            let aw = (a.right - a.left).max(1);
            let ah = (a.bottom - a.top).max(1);
            let min_w = PANEL_W + 32;
            let min_h = ph + 32;
            let w = aw.max(min_w).min(vw);
            let h = ah.max(min_h).min(vh);
            let x = (a.left + (aw - w) / 2).max(vx).min(vx + vw - w);
            let y = (a.top + (ah - h) / 2).max(vy).min(vy + vh - h);
            (x, y, w, h)
        }
    };
    let (cx, cy) = match mode {
        LockMode::VerifySettings => (48, 48),
        LockMode::Privacy | LockMode::VerifyExit => {
            let (sw, sh) = screen_size();
            ((sw - PANEL_W) / 2, (sh - ph) / 2)
        }
        LockMode::UnlockWindow => {
            let a = ctx.anchor;
            ((a.left + a.right - PANEL_W) / 2, (a.top + a.bottom - ph) / 2)
        }
    };
    // 卡片限制在本叠层内，并换算为叠层客户区坐标（客户区原点 = 叠层左上角）
    let cx = cx.max(x + 16).min(x + w - PANEL_W - 16);
    let cy = cy.max(y + 16).min(y + h - ph - 16);
    CARD_ORIGIN.with(|c| c.set((cx - x, cy - y)));
    let class_name = to_wide("PrivacyLockOverlay");
    let title = to_wide("隐私锁定");
    // 卡片式小窗用 WS_EX_LAYERED + UpdateLayeredWindow 做像素级抗锯齿圆角，
    // 不用 SetWindowRgn 的二值硬裁剪（会产生圆角毛边锯齿）
    let no_activate = matches!(mode, LockMode::UnlockWindow | LockMode::VerifySettings);
    let ex = WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0 | if no_activate { WS_EX_LAYERED.0 } else { 0 };
    let hwnd = CreateWindowExW(
        WINDOW_EX_STYLE(ex),
        PCWSTR(class_name.as_ptr()),
        PCWSTR(title.as_ptr()),
        // 不加 WS_CLIPCHILDREN：父窗需完整绘制 EDIT 区域的模糊底与玻璃层，
        // 否则透明 EDIT 会穿透露出下层 shield 的「隐私窗口已锁定」文字
        WINDOW_STYLE(WS_POPUP.0),
        x, y, w, h,
        None, None, Some(hinstance),
        Some(&mut ctx as *mut _ as *const c_void),
    )
    .expect("create overlay window");

    if no_activate {
        // 显示之前抓背后真实屏幕并缓存：窗口一旦显示，屏幕 DC 就会读到自身像素导致背景发白
        precache_screen_blur(hwnd, ctx.cfg);
    }
    // 不通过 WS_VISIBLE 创建，避免窗口一出现就隐式激活抢走前台焦点
    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW
        | if no_activate { SWP_NOACTIVATE } else { SET_WINDOW_POS_FLAGS(0) };
    let _ = SetWindowPos(hwnd, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
    if no_activate {
        // 分层窗口不收 WM_PAINT，显示后主动合成一次
        paint_overlay_card(hwnd, &ctx);
        // 单窗解锁与设置验证：置顶但不抢焦点，用户点击卡片后再聚焦
        raise_overlay_noactivate(hwnd);
    } else {
        // 全屏锁定/退出验证：置顶叠层并抢回焦点
        raise_overlay(hwnd);
    }

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() && msg.message != WM_QUIT && !ctx.done {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
    if IsWindow(Some(hwnd)).as_bool() {
        let _ = DestroyWindow(hwnd);
    }

    ctx.passed
}
