#![allow(non_snake_case)]

use std::collections::{HashMap, HashSet};
use std::ffi::c_void;
use std::sync::atomic::{AtomicUsize, Ordering};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::System::SystemServices::*;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::Config;
use crate::render::*;
use crate::win::*;

/// 点击遮罩时记录被点的目标窗口 hwnd（跨窗口过程通信）
static CLICKED_TARGET: AtomicUsize = AtomicUsize::new(0);

std::thread_local! {
    static SHIELD_CFG: std::cell::RefCell<Config> = std::cell::RefCell::new(Config::default());
}

/// 绘制锁屏遮罩内容：模糊背景 + 提示文字（顶层遮罩与子窗口共用）
unsafe fn paint_shield_content(hdc: HDC, target: HWND, wr: &RECT, clip: &RECT, cfg: &Config) {
    let _ = FillRect(hdc, clip, black_brush());
    if !paint_window_blur(hdc, target, wr, cfg) {
        paint_backdrop(hdc, clip, cfg);
    }
    let mut t1 = to_wide("隐私窗口已锁定");
    let mut t2 = to_wide("点击输入 PIN 解锁");
    let _ = SetTextColor(hdc, COLORREF(0x00E8E8E8));
    let _ = SetBkMode(hdc, TRANSPARENT);
    let font = {
        let face = to_wide("Microsoft YaHei UI");
        CreateFontW(
            -22, 0, 0, 0, FW_SEMIBOLD.0 as i32, 0, 0, 0,
            DEFAULT_CHARSET, OUT_DEFAULT_PRECIS, CLIP_DEFAULT_PRECIS,
            CLEARTYPE_QUALITY, DEFAULT_PITCH.0 as u32 | FF_SWISS.0 as u32,
            PCWSTR(face.as_ptr()),
        )
    };
    let old = SelectObject(hdc, HGDIOBJ(font.0));
    let cy = (clip.top + clip.bottom) / 2;
    let mut r1 = RECT { left: clip.left, top: cy - 34, right: clip.right, bottom: cy };
    let mut r2 = RECT { left: clip.left, top: cy, right: clip.right, bottom: cy + 34 };
    let _ = DrawTextW(hdc, &mut t1, &mut r1, DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0));
    let _ = DrawTextW(hdc, &mut t2, &mut r2, DRAW_TEXT_FORMAT(DT_CENTER.0 | DT_VCENTER.0 | DT_SINGLELINE.0));
    let _ = SelectObject(hdc, old);
    let _ = DeleteObject(HGDIOBJ(font.0));
}

/// 挂在受保护窗口内的子窗口：DWM 生成任务栏/Alt+Tab 缩略图时会连同子窗口一起绘制，
/// 因此缩略图看到的是遮罩而不是窗口真实内容。
unsafe extern "system" fn child_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let target = HWND(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut c_void);
            let mut wr = RECT::default();
            let _ = GetWindowRect(target, &mut wr);
            SHIELD_CFG.with(|c| paint_shield_content(hdc, target, &wr, &rc, &c.borrow()));
            EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if !modal_active() {
                let target = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as usize;
                CLICKED_TARGET.store(target, Ordering::SeqCst);
            }
            LRESULT(0)
        }
        WM_CLOSE | WM_SYSCOMMAND => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

unsafe extern "system" fn shield_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            let _ = SetTimer(Some(hwnd), 1, 500, None);
            cutout_tray(hwnd);
            LRESULT(0)
        }
        WM_PAINT => {
            let mut ps = PAINTSTRUCT::default();
            let hdc = BeginPaint(hwnd, &mut ps);
            let mut rc = RECT::default();
            let _ = GetClientRect(hwnd, &mut rc);
            let mut wr = RECT::default();
            let _ = GetWindowRect(hwnd, &mut wr);
            let target = HWND(GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut c_void);
            SHIELD_CFG.with(|c| paint_shield_content(hdc, target, &wr, &rc, &c.borrow()));
            EndPaint(hwnd, &ps);
            LRESULT(0)
        }
        WM_LBUTTONDOWN => {
            if modal_active() {
                return LRESULT(0);
            }
            let target = GetWindowLongPtrW(hwnd, GWLP_USERDATA) as usize;
            CLICKED_TARGET.store(target, Ordering::SeqCst);
            LRESULT(0)
        }
        WM_TIMER => {
            let keep_top = !tray_or_menu_foreground()
                && (!modal_active() || settings_open() || pin_verify_open());
            let frozen = capture_overlay_active();
            if keep_top && !frozen {
                ensure_topmost(hwnd);
            }
            LRESULT(0)
        }
        WM_CLOSE => LRESULT(0),
        WM_SYSCOMMAND => LRESULT(0),
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[derive(Default)]
pub struct ShieldState {
    /// 受保护窗口 -> 其顶层遮罩窗口（用 isize 作为键，HWND 未实现 Hash）
    shields: HashMap<isize, HWND>,
    /// 受保护窗口 -> 挂在其客户区内的子遮罩窗口（防 DWM 缩略图泄露）
    children: HashMap<isize, HWND>,
    /// 上次抓屏模糊的窗口矩形，用于检测移动/缩放
    last_rect: HashMap<isize, RECT>,
    /// 子窗口上次位置与尺寸（父客户区坐标，覆盖整个窗口含标题栏/边框）
    last_client: HashMap<isize, (i32, i32, i32, i32)>,
    /// 迟疑计时：受保护窗口失焦起点
    blur_since: HashMap<isize, u32>,
    /// PIN 解锁后临时放行，直到该窗口真正获得过前台又离开
    unlocked: HashSet<isize>,
    /// 解锁后确实上过前台的窗口
    was_foreground: HashSet<isize>,
    /// 已判定为需要锁定的窗口（最小化期间保留，恢复时立即重锁不等延迟）
    locked_keys: HashSet<isize>,
    /// 会话制：一次 PIN 通过后放行全部受保护窗口
    session_active: bool,
    /// 会话期间是否曾真正进入过受保护窗口
    session_engaged: bool,
    /// start_session 的时刻（等待目标窗口到前台的宽限期）
    session_since: u32,
    /// 手动「立即锁定」后持续维持遮挡，直到 PIN/快捷解锁；不受自动失焦锁定开关影响
    manual_lock_mode: bool,
}

impl ShieldState {
    unsafe fn remove_shield(&mut self, k: isize) {
        if let Some(ch) = self.children.remove(&k) {
            let _ = DestroyWindow(ch);
        }
        if let Some(s) = self.shields.remove(&k) {
            let _ = DestroyWindow(s);
        }
        self.last_client.remove(&k);
    }

    pub unsafe fn clear(&mut self) {
        for &s in self.shields.values() {
            let _ = DestroyWindow(s);
        }
        for &ch in self.children.values() {
            let _ = DestroyWindow(ch);
        }
        self.shields.clear();
        self.children.clear();
        self.last_rect.clear();
        self.last_client.clear();
        self.blur_since.clear();
        self.unlocked.clear();
        self.was_foreground.clear();
        self.locked_keys.clear();
        self.session_engaged = false;
        clear_backdrop_cache();
    }

    /// 开启解锁会话：清除所有遮罩，协同切换受保护窗口不再触发 PIN
    pub unsafe fn start_session(&mut self, now: u32) {
        self.clear();
        self.manual_lock_mode = false;
        self.session_active = true;
        self.session_since = now;
    }

    /// 结束解锁会话：清除所有遮罩并回到待锁状态
    pub unsafe fn end_session(&mut self) {
        self.clear();
        self.manual_lock_mode = true;
        self.session_active = false;
    }

    /// 手动只锁受保护窗口：立即结束放行会话、无视延迟重贴遮罩，不弹全屏 PIN
    pub unsafe fn lock_protected_now(&mut self, cfg: &Config, hinstance: HINSTANCE, now: u32) {
        self.manual_lock_mode = true;
        self.session_active = false;
        self.session_engaged = false;
        self.unlocked.clear();
        self.was_foreground.clear();
        let elapsed = cfg.blur_delay_sec.saturating_mul(1000).saturating_add(1000);
        for v in self.blur_since.values_mut() {
            *v = now.wrapping_sub(elapsed);
        }
        let _ = self.tick(cfg, hinstance, now);
    }

    pub unsafe fn bring_to_front(target: HWND) {
        let fg = GetForegroundWindow();
        let me = GetCurrentThreadId();
        let fg_tid = if fg.0.is_null() { 0 } else { GetWindowThreadProcessId(fg, None) };
        let tgt_tid = GetWindowThreadProcessId(target, None);
        if fg_tid != 0 && fg_tid != tgt_tid { let _ = AttachThreadInput(me, fg_tid, true); }
        if fg_tid != tgt_tid { let _ = AttachThreadInput(me, tgt_tid, true); }
        let _ = BringWindowToTop(target);
        let _ = SetForegroundWindow(target);
        if fg_tid != tgt_tid { let _ = AttachThreadInput(me, tgt_tid, false); }
        if fg_tid != 0 && fg_tid != tgt_tid { let _ = AttachThreadInput(me, fg_tid, false); }
    }

    pub unsafe fn mark_unlocked(&mut self, target: HWND) {
        let k = target.0 as isize;
        self.manual_lock_mode = false;
        self.unlocked.insert(k);
        self.was_foreground.remove(&k);
        self.blur_since.remove(&k);
        self.locked_keys.remove(&k);
        self.last_rect.remove(&k);
        self.remove_shield(k);
        clear_backdrop_cache();
        Self::bring_to_front(target);
    }

    /// 创建/同步挂在目标窗口内的子遮罩，覆盖整个窗口矩形（含标题栏与边框，
    /// 防止 Alt+Tab / 任务栏缩略图通过非客户区泄露标题）
    unsafe fn sync_child(&mut self, hinstance: HINSTANCE, target: HWND, k: isize) {
        let mut wr = RECT::default();
        let mut origin = POINT { x: 0, y: 0 };
        if GetWindowRect(target, &mut wr).is_err() || !ClientToScreen(target, &mut origin).as_bool() {
            return;
        }
        // 窗口矩形换算到父客户区坐标（通常为负偏移）
        let (ox, oy) = (wr.left - origin.x, wr.top - origin.y);
        let (cw, ch) = (wr.right - wr.left, wr.bottom - wr.top);
        if cw <= 0 || ch <= 0 {
            return;
        }
        if let Some(&ch_wnd) = self.children.get(&k) {
            let changed = self.last_client.get(&k) != Some(&(ox, oy, cw, ch));
            // 每次 tick 都提到子窗口最顶层：Chromium/CEF 窗口（如新版 QQ 的
            // Chrome_WidgetWin_1）自绘重绘时可能把自己提到子遮罩前面，导致
            // 任务视图/Alt+Tab 缩略图泄露真实内容
            let _ = SetWindowPos(ch_wnd, Some(HWND_TOP), ox, oy, cw, ch, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            if changed {
                let _ = InvalidateRect(Some(ch_wnd), None, false);
                self.last_client.insert(k, (ox, oy, cw, ch));
            }
            return;
        }
        let _ = register_class("PrivacyLockChild", child_proc, hinstance, black_brush());
        let cls = to_wide("PrivacyLockChild");
        if let Ok(ch_wnd) = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(cls.as_ptr()), PCWSTR::null(),
            WINDOW_STYLE(WS_CHILD.0 | WS_VISIBLE.0 | WS_CLIPSIBLINGS.0),
            ox, oy, cw, ch,
            Some(target), None, Some(hinstance), Some(k as *mut c_void),
        ) {
            let _ = SetWindowPos(ch_wnd, Some(HWND_TOP), ox, oy, cw, ch, SWP_NOACTIVATE | SWP_SHOWWINDOW);
            let _ = InvalidateRect(Some(ch_wnd), None, false);
            self.children.insert(k, ch_wnd);
            self.last_client.insert(k, (ox, oy, cw, ch));
        }
    }

    /// 返回本 tick 内用户点击请求解锁的目标窗口及其矩形
    pub unsafe fn tick(
        &mut self,
        cfg: &Config,
        hinstance: HINSTANCE,
        now: u32,
    ) -> Option<(HWND, RECT)> {
        if modal_active() && !settings_open() && !pin_verify_open() {
            return None;
        }
        register_class("PrivacyLockShield", shield_proc, hinstance, black_brush()).ok()?;

        // 设置界面/设置验证期间只维护遮挡，不接受点击解锁请求
        let clicked = CLICKED_TARGET.swap(0, Ordering::SeqCst) as isize;
        // 截图/全屏选区浮层期间冻结一切遮挡动作：不抢 TOPMOST、不重绘、不结束解锁会话
        if capture_overlay_active() {
            return None;
        }
        let clicked = if settings_open() || pin_verify_open() { 0 } else { clicked };
        let clicked = if clicked == 0 { None } else { Some(HWND(clicked as *mut c_void)) };

        SHIELD_CFG.with(|c| *c.borrow_mut() = cfg.clone());
        let fg = GetForegroundWindow();
        let protected = find_protected_windows(cfg);
        let live: HashSet<isize> = protected.iter().map(|w| w.hwnd.0 as isize).collect();

        // 会话制只在「协同操作受保护窗口」期间持续放行：
        // 解锁后进入过受保护窗口，一旦前台离开所有受保护窗口即结束会话，
        // 随后失焦按 blur_delay_sec 正常上锁（0 秒 = 立即）。
        if self.session_active {
            let fg_protected = live.contains(&(fg.0 as isize));
            if fg_protected {
                self.session_engaged = true;
            } else if session_should_end(self.session_engaged, self.session_since, now) {
                self.session_active = false;
                self.session_engaged = false;
            }
            if self.session_active {
                return None;
            }
        }

        if !cfg.lock_on_blur && !self.manual_lock_mode {
            self.clear();
            return clicked.and_then(|h| protected.iter().find(|w| w.hwnd == h).map(|w| (h, w.rect)));
        }

        // 未经 PIN 却成为前台的受保护窗口（如从任务栏恢复最小化）：记录并强制夺回遮挡
        let mut illegal_fg: Vec<(HWND, HWND)> = Vec::new();

        for w in &protected {
            let h = w.hwnd;
            let k = h.0 as isize;
            let is_fg = fg == h;
            if is_fg && self.unlocked.contains(&k) {
                // PIN 放行后的合法前台
                self.blur_since.remove(&k);
                self.locked_keys.remove(&k);
                self.was_foreground.insert(k);
                self.last_rect.remove(&k);
                self.remove_shield(k);
                continue;
            }
            if self.unlocked.contains(&k) {
                if self.was_foreground.contains(&k) {
                    // 上过前台且已离开 -> 重新上锁
                    self.unlocked.remove(&k);
                    self.was_foreground.remove(&k);
                } else {
                    // PIN 通过后还没来得及切到前台，继续放行
                    self.last_rect.remove(&k);
                    self.remove_shield(k);
                    continue;
                }
            }
            let since = *self.blur_since.entry(k).or_insert(now);
            // 已锁定的窗口最小化再恢复时不等延迟，立即重锁
            if !self.locked_keys.contains(&k)
                && now.wrapping_sub(since) < cfg.blur_delay_sec.saturating_mul(1000)
            {
                continue;
            }
            if let Some(&s) = self.shields.get(&k) {
                // 跟随窗口移动/缩放；托盘菜单打开时不动 Z 序
                let r = w.rect;
                let rect_changed = self.last_rect.get(&k) != Some(&r);
                let blur_refreshed = cache_window_blur(cfg, h, &r);
                if rect_changed || blur_refreshed {
                    self.last_rect.insert(k, r);
                    let _ = InvalidateRect(Some(s), None, false);
                }
                self.sync_child(hinstance, h, k);
                if rect_changed || blur_refreshed {
                    if let Some(&ch) = self.children.get(&k) {
                        let _ = InvalidateRect(Some(ch), None, false);
                    }
                }
                // 仅位置/模糊变化或窗口被隐藏时才重排 Z 序与托盘挖洞；
                // 每次 tick 无条件 SetWindowPos + SetWindowRgn 会强制盾牌重绘，是闪烁主因之一
                let hidden = !IsWindowVisible(s).as_bool();
                if rect_changed || blur_refreshed || hidden {
                    let (insert_after, zflag) = if tray_or_menu_foreground() {
                        (None, SWP_NOZORDER)
                    } else {
                        (Some(HWND_TOPMOST), SET_WINDOW_POS_FLAGS(0))
                    };
                    let _ = SetWindowPos(
                        s, insert_after,
                        r.left, r.top, r.right - r.left, r.bottom - r.top,
                        SWP_NOACTIVATE | SWP_SHOWWINDOW | zflag,
                    );
                    cutout_tray(s);
                } else if !tray_or_menu_foreground() {
                    ensure_topmost(s);
                }
            } else {
                let r = w.rect;
                // 遮罩出现之前抓目标窗口内容，避免抓到自身黑窗
                cache_window_blur(cfg, h, &r);
                self.last_rect.insert(k, r);
                self.sync_child(hinstance, h, k);
                let class = to_wide("PrivacyLockShield");
                let title = to_wide("隐私窗口已锁定");
                let shield = CreateWindowExW(
                    WINDOW_EX_STYLE(WS_EX_TOPMOST.0 | WS_EX_TOOLWINDOW.0),
                    PCWSTR(class.as_ptr()), PCWSTR(title.as_ptr()),
                    WINDOW_STYLE(WS_POPUP.0),
                    r.left, r.top, r.right - r.left, r.bottom - r.top,
                    None, None, Some(hinstance), Some(k as *mut c_void),
                );
                if let Ok(s) = shield {
                    set_topmost(s);
                    apply_acrylic(s, cfg);
                    // 进入设置流程时只显示遮挡、不激活，避免把焦点从当前窗口拽走
                    let flags = SWP_NOMOVE | SWP_NOSIZE | SWP_SHOWWINDOW
                        | if suppress_focus_steal() { SWP_NOACTIVATE } else { SET_WINDOW_POS_FLAGS(0) };
                    let _ = SetWindowPos(s, Some(HWND_TOPMOST), 0, 0, 0, 0, flags);
                    self.shields.insert(k, s);
                    self.locked_keys.insert(k);
                }
            }
            if is_fg {
                if let Some(&s) = self.shields.get(&k) {
                    illegal_fg.push((h, s));
                }
            }
        }

        // 清理已消失（最小化或关闭）的受保护窗口遮罩；
        // 锁定记忆保留到窗口真正销毁，避免最小化恢复时漏锁
        let gone: Vec<isize> = self.shields.keys().copied().filter(|k| !live.contains(k)).collect();
        for k in gone {
            self.remove_shield(k);
            self.last_rect.remove(&k);
        }
        let dead: Vec<isize> = self.locked_keys.iter().copied()
            .filter(|k| !IsWindow(Some(HWND(*k as *mut c_void))).as_bool())
            .collect();
        for k in dead {
            self.locked_keys.remove(&k);
            self.blur_since.remove(&k);
            self.unlocked.remove(&k);
            self.was_foreground.remove(&k);
        }

        // 未经 PIN 的前台窗口：压到底层并把前台抢到遮罩，禁止操作；
        // 设置流程期间只压层不抢焦，避免进设置的 PIN 弹窗时焦点乱跳
        let no_steal = suppress_focus_steal();
        for (h, s) in illegal_fg {
            let _ = SetWindowPos(
                h, Some(HWND_BOTTOM), 0, 0, 0, 0,
                SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
            );
            set_topmost(s);
            if !no_steal {
                Self::bring_to_front(s);
            }
        }

        clicked.and_then(|h| protected.iter().find(|w| w.hwnd == h).map(|w| (h, w.rect)))
    }
}

/// 会话结束条件：已真正进入过受保护窗口并离开，或解锁后 3 秒内始终未进入目标窗口
fn session_should_end(engaged: bool, since: u32, now: u32) -> bool {
    engaged || now.wrapping_sub(since) >= 3000
}

#[cfg(test)]
mod tests {
    use super::session_should_end;

    #[test]
    fn session_ends_on_leave_after_engaged() {
        assert!(session_should_end(true, 10_000, 10_500));
    }

    #[test]
    fn session_grace_before_engaged() {
        assert!(!session_should_end(false, 10_000, 12_000));
        assert!(session_should_end(false, 10_000, 13_000));
    }
}
