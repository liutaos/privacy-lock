#![allow(non_snake_case)]
#![windows_subsystem = "windows"]

mod config;
mod lock;
mod render;
mod settings;
mod shield;
mod win;

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Accessibility::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::{parse_hotkey, Config};
use crate::lock::{run_lock, LockMode};
use crate::settings::show_settings;
use crate::shield::ShieldState;
use crate::win::*;

const WM_TRAY: u32 = WM_APP + 1;
const WM_OPEN_SETTINGS: u32 = WM_APP + 2;

static EVENT_HOOK: AtomicUsize = AtomicUsize::new(0);
static LAST_EVENT_POST: AtomicU32 = AtomicU32::new(0);
/// 仅托盘「退出（需 PIN）」验证通过后才允许主窗口销毁
static ALLOW_EXIT: AtomicBool = AtomicBool::new(false);
const IDM_LOCK: isize = 1;
const IDM_SETTINGS: isize = 2;
const IDM_EXIT: isize = 3;

const HOTKEY_LOCK: i32 = 1;
const HOTKEY_SETTINGS: i32 = 2;
const HOTKEY_UNLOCK: i32 = 3;
const TIMER_WATCH: usize = 1;

struct MainCtx {
    cfg: Config,
    hinstance: HINSTANCE,
    shields: ShieldState,
    locked: bool,
}

unsafe fn ctx_from(hwnd: HWND) -> Option<&'static mut MainCtx> {
    (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *mut MainCtx).as_mut()
}

unsafe fn tray_add(hwnd: HWND, tip: &str) {
    let mut nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: app_icon(),
        ..Default::default()
    };
    let t = to_wide(tip);
    for (i, &c) in t.iter().take(128).enumerate() {
        nid.szTip[i] = c;
    }
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);
}

unsafe fn tray_remove(hwnd: HWND) {
    let nid = NOTIFYICONDATAW {
        cbSize: std::mem::size_of::<NOTIFYICONDATAW>() as u32,
        hWnd: hwnd,
        uID: 1,
        uFlags: NIF_ICON | NIF_MESSAGE | NIF_TIP,
        uCallbackMessage: WM_TRAY,
        hIcon: app_icon(),
        ..Default::default()
    };
    let _ = Shell_NotifyIconW(NIM_DELETE, &nid);
}

/// 注册全局热键，返回注册失败的热键名（如被其他程序占用）
unsafe fn apply_hotkeys(hwnd: HWND, cfg: &Config) -> Vec<String> {
    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_LOCK);
    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_SETTINGS);
    let _ = UnregisterHotKey(Some(hwnd), HOTKEY_UNLOCK);
    let mut failed = Vec::new();
    if let Some((mods, vk)) = parse_hotkey(&cfg.hotkey_lock) {
        if RegisterHotKey(Some(hwnd), HOTKEY_LOCK, HOT_KEY_MODIFIERS(MOD_NOREPEAT.0 | mods), vk).is_err() {
            failed.push(cfg.hotkey_lock.clone());
        }
    }
    if let Some((mods, vk)) = parse_hotkey(&cfg.hotkey_settings) {
        if RegisterHotKey(Some(hwnd), HOTKEY_SETTINGS, HOT_KEY_MODIFIERS(MOD_NOREPEAT.0 | mods), vk).is_err() {
            failed.push(cfg.hotkey_settings.clone());
        }
    }
    if let Some((mods, vk)) = parse_hotkey(&cfg.hotkey_unlock) {
        if RegisterHotKey(Some(hwnd), HOTKEY_UNLOCK, HOT_KEY_MODIFIERS(MOD_NOREPEAT.0 | mods), vk).is_err() {
            failed.push(cfg.hotkey_unlock.clone());
        }
    }
    failed
}

unsafe fn warn_hotkeys(failed: &[String]) {
    if failed.is_empty() {
        return;
    }
    let msg = to_wide(&format!("以下全局热键被其他程序占用，未能生效：{}\n请到设置中改绑或关闭占用程序。", failed.join("、")));
    let title = to_wide("隐私锁 · 热键冲突");
    let _ = MessageBoxW(None, PCWSTR(msg.as_ptr()), PCWSTR(title.as_ptr()), MESSAGEBOX_STYLE(MB_OK.0 | MB_ICONWARNING.0));
}

unsafe fn open_settings(hwnd: HWND, ctx: &mut MainCtx) {
    // 已开设置窗时不重复弹 PIN 验证
    let cls = to_wide("PrivacyLockSettings");
    if let Ok(st) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) {
        if !st.0.is_null() {
            let _ = SetForegroundWindow(st);
            return;
        }
    }
    // 已有 PIN 时打开设置必须通过 PIN 验证；仅首次设置 PIN 时放行
    if !ctx.cfg.pin_hash.is_empty()
        && !run_lock(&mut ctx.cfg, ctx.hinstance, LockMode::VerifySettings, None)
    {
        return;
    }
    set_settings_open(true);
    let saved = show_settings(&mut ctx.cfg, &mut ctx.shields, ctx.hinstance);
    set_settings_open(false);
    if saved {
        warn_hotkeys(&apply_hotkeys(hwnd, &ctx.cfg));
        // 外观参数可能变了，清掉旧遮罩让其按新模糊/暗化重新抓屏
        ctx.shields.clear();
    }
}

/// 手动锁定：只把受保护窗口重新贴遮罩，不弹全屏 PIN
unsafe fn lock_protected_only(ctx: &mut MainCtx) {
    if ctx.locked || modal_active() {
        return;
    }
    ctx.shields.lock_protected_now(&ctx.cfg, ctx.hinstance, GetTickCount());
}

/// 快捷解锁：热键直接放行受保护窗口，无需输 PIN（仅热键可用，托盘不提供）
unsafe fn quick_unlock(ctx: &mut MainCtx) {
    if ctx.locked || modal_active() || settings_open() || pin_verify_open() {
        return;
    }
    let now = GetTickCount();
    let protected = find_protected_windows(&ctx.cfg);
    let fg = GetForegroundWindow();
    let Some(w) = protected.iter().find(|w| w.hwnd == fg).or_else(|| protected.first()) else {
        return;
    };
    if ctx.cfg.session_unlock {
        ctx.shields.start_session(now);
        ShieldState::bring_to_front(w.hwnd);
    } else {
        ctx.shields.mark_unlocked(w.hwnd);
    }
}

unsafe fn check_triggers(ctx: &mut MainCtx) {
    // 截图/全屏选区浮层期间完全冻结触发器：
    // 不结束解锁会话、不贴遮罩、不因空闲计时闪锁，浮层关闭后由前台事件恢复
    if capture_overlay_active() {
        return;
    }
    // 设置窗打开期间不再弹 PIN 模态（避免叠在设置窗上），但盾牌追踪仍由 tick 维护
    if ctx.locked || modal_active() || settings_open() {
        // 设置验证小窗期间只维护遮挡（tick 内部屏蔽点击解锁），不弹新的 PIN 模态
        if pin_verify_open() {
            let _ = ctx.shields.tick(&ctx.cfg, ctx.hinstance, GetTickCount());
        }
        return;
    }
    let now = GetTickCount();

    // 空闲锁定：长时间无操作，只重贴受保护窗口遮罩（不弹全屏 PIN）
    if ctx.cfg.lock_on_idle {
        let threshold = ctx.cfg.idle_minutes.saturating_mul(60_000);
        if threshold > 0 && idle_ms() >= threshold {
            lock_protected_only(ctx);
            return;
        }
    }

    // 窗口级锁定：定位所有显示器上的受保护窗口，失焦即贴遮罩
    if let Some((target, rect)) = ctx.shields.tick(&ctx.cfg, ctx.hinstance, now) {
        let passed = run_lock(&mut ctx.cfg, ctx.hinstance, LockMode::UnlockWindow, Some(rect));
        if passed {
            if ctx.cfg.session_unlock {
                ctx.shields.start_session(now);
                ShieldState::bring_to_front(target);
            } else {
                ctx.shields.mark_unlocked(target);
            }
        }
    }
}

unsafe fn show_tray_menu(hwnd: HWND) {
    let Some(ctx) = ctx_from(hwnd) else { return };
    set_setting_flow(true);
    let menu = match CreatePopupMenu() {
        Ok(m) => m,
        Err(_) => { set_setting_flow(false); return; }
    };
    let lock_label = if parse_hotkey(&ctx.cfg.hotkey_lock).is_some() {
        format!("立即锁定 ({})", ctx.cfg.hotkey_lock)
    } else {
        "立即锁定".into()
    };
    let a = to_wide(&lock_label);
    let b = to_wide("设置...");
    let c = to_wide("退出（需 PIN）");
    let _ = AppendMenuW(menu, MENU_ITEM_FLAGS(MF_STRING.0), IDM_LOCK as usize, PCWSTR(a.as_ptr()));
    let _ = AppendMenuW(menu, MENU_ITEM_FLAGS(MF_STRING.0), IDM_SETTINGS as usize, PCWSTR(b.as_ptr()));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MENU_ITEM_FLAGS(MF_STRING.0), IDM_EXIT as usize, PCWSTR(c.as_ptr()));

    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    let _ = SetForegroundWindow(hwnd);
    let cmd = TrackPopupMenu(
        menu,
        TRACK_POPUP_MENU_FLAGS(TPM_RIGHTBUTTON.0 | TPM_NONOTIFY.0 | TPM_RETURNCMD.0),
        pt.x, pt.y, None, hwnd, None,
    ).0 as isize;
    let _ = DestroyMenu(menu);
    let _ = PostMessageW(Some(hwnd), WM_APP, WPARAM(0), LPARAM(0));
    set_setting_flow(false);

    match cmd {
        IDM_LOCK => lock_protected_only(ctx),
        IDM_SETTINGS => open_settings(hwnd, ctx),
        IDM_EXIT => {
            if run_lock(&mut ctx.cfg, ctx.hinstance, LockMode::VerifyExit, None) {
                ALLOW_EXIT.store(true, Ordering::SeqCst);
                let _ = DestroyWindow(hwnd);
            }
        }
        _ => {}
    }
}

/// 前台切换 / 最小化恢复时立刻触发检查，不等定时器，避免窗口短暂露出
unsafe extern "system" fn win_event_proc(
    _hook: HWINEVENTHOOK,
    event: u32,
    hwnd: HWND,
    _id_object: i32,
    _id_child: i32,
    _tid: u32,
    _time: u32,
) {
    if event != EVENT_SYSTEM_FOREGROUND && event != EVENT_SYSTEM_MINIMIZEEND {
        return;
    }
    // 忽略本程序自身盾牌/叠层抢焦造成的事件，避免「事件→贴盾→抢焦→事件」自激循环
    if is_own_window(hwnd) {
        return;
    }
    let now = GetTickCount();
    let last = LAST_EVENT_POST.load(Ordering::SeqCst);
    if now.wrapping_sub(last) < 60 {
        return;
    }
    LAST_EVENT_POST.store(now, Ordering::SeqCst);
    let main = MAIN_HWND.load(Ordering::SeqCst) as isize;
    if main != 0 {
        let _ = PostMessageW(Some(HWND(main as *mut c_void)), WM_CHECK_TRIGGERS, WPARAM(0), LPARAM(0));
    }
}

unsafe extern "system" fn main_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            let cs = &*(lparam.0 as *const CREATESTRUCTW);
            SetWindowLongPtrW(hwnd, GWLP_USERDATA, cs.lpCreateParams as isize);
            if let Some(c) = ctx_from(hwnd) {
                warn_hotkeys(&apply_hotkeys(hwnd, &c.cfg));
            }
            MAIN_HWND.store(hwnd.0 as isize as usize, Ordering::SeqCst);
            let _ = SetTimer(Some(hwnd), TIMER_WATCH, 150, None);
            let hook = SetWinEventHook(
                EVENT_SYSTEM_FOREGROUND, EVENT_SYSTEM_MINIMIZEEND,
                None, Some(win_event_proc), 0, 0, WINEVENT_OUTOFCONTEXT,
            );
            EVENT_HOOK.store(hook.0 as usize, Ordering::SeqCst);
            tray_add(hwnd, "隐私锁 · 已开启");
            LRESULT(0)
        }
        WM_HOTKEY => {
            if let Some(c) = ctx_from(hwnd) {
                if wparam.0 == HOTKEY_LOCK as usize {
                    lock_protected_only(c);
                } else if wparam.0 == HOTKEY_SETTINGS as usize && !c.locked {
                    set_setting_flow(true);
                    open_settings(hwnd, c);
                    set_setting_flow(false);
                } else if wparam.0 == HOTKEY_UNLOCK as usize {
                    quick_unlock(c);
                }
            }
            LRESULT(0)
        }
        WM_TIMER => {
            if wparam.0 == TIMER_WATCH {
                if let Some(c) = ctx_from(hwnd) {
                    check_triggers(c);
                }
            }
            LRESULT(0)
        }
        WM_CHECK_TRIGGERS => {
            if let Some(c) = ctx_from(hwnd) {
                check_triggers(c);
            }
            LRESULT(0)
        }
        WM_OPEN_SETTINGS => {
            if let Some(c) = ctx_from(hwnd) {
                open_settings(hwnd, c);
            }
            LRESULT(0)
        }
        WM_TRAY => {
            let ev = lparam.0 as u32;
            if ev == WM_RBUTTONUP || ev == WM_CONTEXTMENU {
                show_tray_menu(hwnd);
            } else if ev == WM_LBUTTONDBLCLK {
                if let Some(c) = ctx_from(hwnd) {
                    lock_protected_only(c);
                }
            }
            LRESULT(0)
        }
        // 退出只能经托盘「退出（需 PIN）」；拦截外部 PostMessage(WM_CLOSE) / 系统菜单关闭
        WM_CLOSE => LRESULT(0),
        WM_SYSCOMMAND if (wparam.0 & 0xfff0) == SC_CLOSE as usize => LRESULT(0),
        WM_DESTROY => {
            let hook = EVENT_HOOK.swap(0, Ordering::SeqCst) as isize;
            if hook != 0 {
                let _ = UnhookWinEvent(HWINEVENTHOOK(hook as *mut c_void));
            }
            MAIN_HWND.store(0, Ordering::SeqCst);
            let _ = KillTimer(Some(hwnd), TIMER_WATCH);
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_LOCK);
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_SETTINGS);
            let _ = UnregisterHotKey(Some(hwnd), HOTKEY_UNLOCK);
            tray_remove(hwnd);
            PostQuitMessage(0);
            LRESULT(0)
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn main() {
    unsafe {
        // 高 DPI 感知，避免多屏缩放下窗口/抓屏/模糊坐标错位
        let _ = SetProcessDPIAware();
        let open_settings = std::env::args().any(|a| a == "--settings");
        // 单实例以真实主窗口为准：不再使用固定名称互斥体，防止被其他进程抢占导致拒绝启动
        let cls = to_wide("PrivacyLockMain");
        if let Ok(existing) = FindWindowW(PCWSTR(cls.as_ptr()), PCWSTR::null()) {
            if !existing.0.is_null() {
                if open_settings {
                    let _ = PostMessageW(Some(existing), WM_OPEN_SETTINGS, WPARAM(0), LPARAM(0));
                } else {
                    let msg = to_wide("隐私锁已在运行，请查看右下角托盘图标。");
                    let title = to_wide("隐私锁");
                    let _ = MessageBoxW(None, PCWSTR(msg.as_ptr()), PCWSTR(title.as_ptr()), MESSAGEBOX_STYLE(MB_OK.0 | MB_ICONINFORMATION.0));
                }
                return;
            }
        }
        let hinstance = HINSTANCE(GetModuleHandleW(PCWSTR::null()).unwrap().0 as *mut c_void);
        register_class("PrivacyLockMain", main_proc, hinstance, black_brush())
            .expect("register main class");

        let mut ctx = MainCtx {
            cfg: Config::load(),
            hinstance,
            shields: ShieldState::default(),
            locked: false,
        };

        let class_name = to_wide("PrivacyLockMain");
        let title = to_wide("隐私锁");
        let hwnd = CreateWindowExW(
            WINDOW_EX_STYLE(0),
            PCWSTR(class_name.as_ptr()), PCWSTR(title.as_ptr()),
            WINDOW_STYLE(WS_POPUP.0),
            0, 0, 0, 0,
            None, None, Some(hinstance),
            Some(&mut ctx as *mut _ as *const c_void),
        )
        .expect("create main window");

        if open_settings {
            set_settings_open(true);
            show_settings(&mut ctx.cfg, &mut ctx.shields, ctx.hinstance);
            set_settings_open(false);
        }

        let mut msg = MSG::default();
        while GetMessageW(&mut msg, None, 0, 0).as_bool() && msg.message != WM_QUIT {
            let _ = TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
        let _ = hwnd;
    }
}
