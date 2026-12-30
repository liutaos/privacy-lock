#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use windows::core::*;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::{
    ClientToScreen, CombineRgn, CreateRectRgn, DeleteObject, GetStockObject, SetWindowRgn,
    BLACK_BRUSH, HBRUSH, HGDIOBJ, RGN_DIFF, RGN_ERROR,
};
use windows::Win32::System::ProcessStatus::*;
use windows::Win32::System::SystemInformation::GetTickCount;
use windows::Win32::System::Threading::*;
use windows::Win32::UI::Input::KeyboardAndMouse::*;
use windows::Win32::UI::WindowsAndMessaging::*;

use crate::config::Config;

pub const WM_CHECK_TRIGGERS: u32 = WM_APP + 3;
pub static MAIN_HWND: AtomicUsize = AtomicUsize::new(0);

pub fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

/// 关闭单个控件的输入法：中文 IME 开启时，字母区上方数字键会被组合窗口吞掉，
/// 不产生 WM_CHAR，导致 PIN 输不进去（小键盘因为绕过 IME 反而正常）。
pub unsafe fn disable_ime(hwnd: HWND) {
    use windows::Win32::UI::Input::Ime::{ImmAssociateContext, HIMC};
    let _ = ImmAssociateContext(hwnd, HIMC(std::ptr::null_mut()));
}

/// 把主键区 0-9 与小键盘 0-9 的虚拟键码统一映射为 ASCII 数字，避开键盘布局/IME 差异
pub fn digit_vk(vk: u16) -> Option<u16> {
    if (0x30..=0x39).contains(&vk) {
        Some(vk - 0x30 + b'0' as u16)
    } else if (0x60..=0x69).contains(&vk) {
        Some(vk - 0x60 + b'0' as u16)
    } else {
        None
    }
}

pub unsafe fn from_wide(ptr: *const u16, len: i32) -> String {
    if ptr.is_null() || len <= 0 {
        return String::new();
    }
    String::from_utf16_lossy(std::slice::from_raw_parts(ptr, len as usize))
}

pub unsafe fn window_text(hwnd: HWND) -> String {
    let len = GetWindowTextLengthW(hwnd);
    if len <= 0 {
        return String::new();
    }
    let mut buf = vec![0u16; len as usize + 1];
    let n = GetWindowTextW(hwnd, &mut buf);
    String::from_utf16_lossy(&buf[..n as usize])
}

pub type WndProc = unsafe extern "system" fn(HWND, u32, WPARAM, LPARAM) -> LRESULT;

/// 内嵌锁形 ICO（含 16/24/32/48 BMP DIB），单文件 exe 免外部资源
const TRAY_ICO: &[u8] = include_bytes!("../assets/tray.ico");

thread_local! {
    static APP_ICON: std::cell::Cell<isize> = const { std::cell::Cell::new(0) };
}

/// 解析 ICONDIR，取 32×32 项交给系统创建 HICON，进程内缓存复用
pub unsafe fn app_icon() -> HICON {
    let cached = APP_ICON.with(|c| c.get());
    if cached != 0 {
        return HICON(cached as *mut c_void);
    }
    let mut icon = HICON::default();
    if TRAY_ICO.len() >= 6 && u16::from_le_bytes([TRAY_ICO[2], TRAY_ICO[3]]) == 1 {
        let count = u16::from_le_bytes([TRAY_ICO[4], TRAY_ICO[5]]) as usize;
        for i in 0..count {
            let e = 6 + i * 16;
            if e + 16 > TRAY_ICO.len() { break; }
            let w = TRAY_ICO[e] as usize;
            let h = TRAY_ICO[e + 1] as usize;
            let size = u32::from_le_bytes(TRAY_ICO[e + 8..e + 12].try_into().unwrap()) as usize;
            let off = u32::from_le_bytes(TRAY_ICO[e + 12..e + 16].try_into().unwrap()) as usize;
            if w == 32 && h == 32 && off + size <= TRAY_ICO.len() {
                if let Ok(h) = CreateIconFromResourceEx(
                    &TRAY_ICO[off..off + size], true, 0x00030000, 32, 32, IMAGE_FLAGS(0),
                ) {
                    icon = h;
                    break;
                }
            }
        }
    }
    APP_ICON.with(|c| c.set(icon.0 as isize));
    icon
}

pub unsafe fn register_class(name: &str, proc: WndProc, hinstance: HINSTANCE, hbrush: HBRUSH) -> std::io::Result<()> {
    let class_name = to_wide(name);
    let wc = WNDCLASSW {
        style: WNDCLASS_STYLES(CS_HREDRAW.0 | CS_VREDRAW.0),
        lpfnWndProc: Some(proc),
        cbClsExtra: 0,
        cbWndExtra: 0,
        hInstance: hinstance,
        hIcon: app_icon(),
        hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
        hbrBackground: hbrush,
        lpszMenuName: PCWSTR::null(),
        lpszClassName: PCWSTR(class_name.as_ptr()),
    };
    if RegisterClassW(&wc) == 0 {
        let err = GetLastError();
        if err != ERROR_CLASS_ALREADY_EXISTS {
            return Err(std::io::Error::other(format!("RegisterClassW failed: {err:?}")));
        }
    }
    Ok(())
}

/// 返回当前无键鼠输入的毫秒数
pub unsafe fn idle_ms() -> u32 {
    let mut info = LASTINPUTINFO {
        cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
        dwTime: 0,
    };
    if GetLastInputInfo(&mut info).as_bool() {
        GetTickCount().wrapping_sub(info.dwTime)
    } else {
        0
    }
}

/// PIN 遮罩或设置界面等模态窗显示期间为 true；屏蔽 shield 定时器与主监视器，避免抢 Z 序、重复弹窗
/// 模态嵌套计数（设置窗内可能需要再弹 PIN 验证，引用计数避免内层退出提前解除模态屏蔽）
static MODAL_COUNT: AtomicUsize = AtomicUsize::new(0);
/// 设置窗口打开中：不弹 PIN 模态，但盾牌追踪继续运行
pub static SETTINGS_OPEN: AtomicBool = AtomicBool::new(false);

pub fn settings_open() -> bool {
    SETTINGS_OPEN.load(Ordering::SeqCst)
}

pub fn set_settings_open(active: bool) {
    SETTINGS_OPEN.store(active, Ordering::SeqCst);
}

/// 托盘菜单/进入设置流程中：允许继续维护遮挡，但暂缓把焦点抢到遮罩
static SETTING_FLOW: AtomicBool = AtomicBool::new(false);

pub fn set_setting_flow(active: bool) {
    SETTING_FLOW.store(active, Ordering::SeqCst);
}

/// 设置验证或设置流程期间，遮罩只遮挡不抢焦点
pub fn suppress_focus_steal() -> bool {
    SETTING_FLOW.load(Ordering::SeqCst) || settings_open() || pin_verify_open()
}

/// 设置验证 PIN 小窗打开中（可与 SETTINGS_OPEN 嵌套），盾牌追踪同样继续运行
static PIN_VERIFY_COUNT: AtomicUsize = AtomicUsize::new(0);

pub fn pin_verify_open() -> bool {
    PIN_VERIFY_COUNT.load(Ordering::SeqCst) > 0
}

pub struct PinVerifyGuard;
impl Drop for PinVerifyGuard {
    fn drop(&mut self) {
        let _ = PIN_VERIFY_COUNT.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| Some(n.saturating_sub(1)));
    }
}

/// RAII 标记设置验证小窗，避免与外层设置窗口状态互相覆盖
pub fn pin_verify_guard() -> PinVerifyGuard {
    PIN_VERIFY_COUNT.fetch_add(1, Ordering::SeqCst);
    PinVerifyGuard
}

pub fn modal_active() -> bool {
    MODAL_COUNT.load(Ordering::SeqCst) > 0
}

pub struct ModalGuard;
impl Drop for ModalGuard {
    fn drop(&mut self) {
        let _ = MODAL_COUNT.fetch_update(Ordering::SeqCst, Ordering::SeqCst, |n| Some(n.saturating_sub(1)));
    }
}

/// RAII 置位模态状态，模态消息循环退出时自动复位
pub fn modal_guard() -> ModalGuard {
    MODAL_COUNT.fetch_add(1, Ordering::SeqCst);
    ModalGuard
}

pub unsafe fn set_topmost(hwnd: HWND) {
    let _ = SetWindowPos(
        hwnd,
        Some(HWND_TOPMOST),
        0, 0, 0, 0,
        SWP_NOMOVE | SWP_NOSIZE | SWP_NOACTIVATE,
    );
}

/// 仅当尚未置顶时才设为 TOPMOST，避免定时器每 150~500ms 反复重排 Z 序引发闪烁
pub unsafe fn is_topmost(hwnd: HWND) -> bool {
    let ex = GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32;
    (ex & WS_EX_TOPMOST.0) != 0
}

pub unsafe fn ensure_topmost(hwnd: HWND) {
    if !is_topmost(hwnd) {
        set_topmost(hwnd);
    }
}

/// 该窗口是否属于本进程（用于忽略自身抢焦触发的 WinEvent 回环）
pub unsafe fn is_own_window(hwnd: HWND) -> bool {
    if hwnd.0.is_null() {
        return false;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    pid == GetCurrentProcessId()
}

/// 截图/录屏的全屏选区浮层是否处于前台。
/// 这类浮层本身是 TOPMOST 全屏窗：若程序继续每 150ms 把盾牌强推到 TOPMOST，
/// 会与截图浮层互相顶掉，表现为「截屏触发全屏锁定闪烁」。
/// 浮层存在期间冻结遮挡 Z 序与会话结束判定，浮层关闭后由前台事件自然恢复。
pub unsafe fn capture_overlay_active() -> bool {
    let fg = GetForegroundWindow();
    if fg.0.is_null() || is_own_window(fg) || tray_or_menu_foreground() {
        return false;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(fg, Some(&mut pid));
    let Some(proc) = process_name_of_pid(pid) else { return false };
    let p = proc.to_ascii_lowercase();
    let base = p.strip_suffix(".exe").unwrap_or(&p);
    const CAPTURE_TOOLS: &[&str] = &[
        "snippingtool", "screensketch", "snipaste", "pixpin", "picpick",
        "sharex", "greenshot", "lightshot", "flameshot", "xboxgamecapture",
        "gamebar", "gamebarft", "screenshot", "captura", "giphycapture",
    ];
    // 截图工具自身的小主窗口不算浮层：必须是 TOPMOST 且大面积覆盖屏幕的选区层。
    // 微信/QQ 自带截图（Alt+A）的选区浮层也属于受保护进程，故不按进程名排除，
    // 只排除本程序自己的盾牌/叠层（is_own_window）。
    if !is_topmost(fg) {
        return false;
    }
    // explorer.exe 的任务视图 / 多桌面切换 UI 不是截图选区浮层：
    // 误判会冻结 shield tick，导致 Win+Tab 期间新出现或刚恢复的受保护窗口漏锁
    if base == "explorer" {
        return false;
    }
    let mut cls = [0u16; 128];
    let n = GetClassNameW(fg, &mut cls);
    let class = from_wide(cls.as_ptr(), n);
    if matches!(class.as_str(), "Shell_TrayWnd" | "Progman" | "WorkerW" | "#32768") {
        return false;
    }
    let mut r = RECT::default();
    if GetWindowRect(fg, &mut r).is_err() {
        return false;
    }
    let w = (r.right - r.left).max(0) as i64;
    let h = (r.bottom - r.top).max(0) as i64;
    let (_, _, vw, vh) = virtual_screen_rect();
    let va = (vw.max(0) as i64) * (vh.max(0) as i64);
    let (sw, sh) = screen_size();
    let sa = (sw.max(0) as i64) * (sh.max(0) as i64);
    let area = w * h;
    if CAPTURE_TOOLS.contains(&base) {
        return area >= (va * 40 / 100).min(sa * 60 / 100);
    }
    // 通用兜底：TOPMOST 大范围覆盖窗（未知截图工具/全屏录屏/IM 自带截图选区）
    area >= (va * 60 / 100).min(sa * 85 / 100)
}

/// 主显示器尺寸（仅用于居中摆放对话框）
pub unsafe fn screen_size() -> (i32, i32) {
    (GetSystemMetrics(SM_CXSCREEN), GetSystemMetrics(SM_CYSCREEN))
}

/// 整个虚拟桌面矩形（含所有副屏）：(x, y, width, height)
pub unsafe fn virtual_screen_rect() -> (i32, i32, i32, i32) {
    (
        GetSystemMetrics(SM_XVIRTUALSCREEN),
        GetSystemMetrics(SM_YVIRTUALSCREEN),
        GetSystemMetrics(SM_CXVIRTUALSCREEN),
        GetSystemMetrics(SM_CYVIRTUALSCREEN),
    )
}

#[derive(Clone, Debug)]
pub struct ProtectedWindow {
    pub hwnd: HWND,
    pub pid: u32,
    pub process: String,
    pub title: String,
    pub rect: RECT,
}

pub unsafe fn process_name_of_pid(pid: u32) -> Option<String> {
    if pid == 0 {
        return None;
    }
    let hproc = OpenProcess(PROCESS_QUERY_LIMITED_INFORMATION, false, pid).ok()?;
    let mut len = 260u32;
    let mut buf = vec![0u16; len as usize];
    let ok = QueryFullProcessImageNameW(hproc, PROCESS_NAME_WIN32, PWSTR(buf.as_mut_ptr()), &mut len);
    let _ = CloseHandle(hproc);
    if ok.is_err() {
        return None;
    }
    let full = String::from_utf16_lossy(&buf[..len as usize]);
    Some(full.rsplit(['\\', '/']).next().unwrap_or(&full).to_string())
}

/// 前台窗口所属进程名（不含路径，保留原始大小写）
pub unsafe fn foreground_process_name() -> Option<String> {
    let hwnd = GetForegroundWindow();
    if hwnd.0.is_null() {
        return None;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(hwnd, Some(&mut pid));
    process_name_of_pid(pid)
}

std::thread_local! {
    static FOUND: std::cell::RefCell<Vec<ProtectedWindow>> = std::cell::RefCell::new(Vec::new());
}

/// 枚举所有显示器上可见、非最小化的受保护顶层窗口
pub unsafe fn find_protected_windows(cfg: &Config) -> Vec<ProtectedWindow> {
    FOUND.with(|f| f.borrow_mut().clear());
    unsafe extern "system" fn cb(hwnd: HWND, _lp: LPARAM) -> BOOL {
        if !IsWindowVisible(hwnd).as_bool() || IsIconic(hwnd).as_bool() {
            return BOOL(1);
        }
        let mut pid = 0u32;
        GetWindowThreadProcessId(hwnd, Some(&mut pid));
        let Some(process) = process_name_of_pid(pid) else {
            return BOOL(1);
        };
        let title = window_text(hwnd);
        let mut rect = RECT::default();
        if GetWindowRect(hwnd, &mut rect).is_err() {
            return BOOL(1);
        }
        let w = rect.right - rect.left;
        let h = rect.bottom - rect.top;
        // 过滤托盘/隐藏宿主/极小的辅助窗口
        if w < 200 || h < 200 || title.is_empty() {
            return BOOL(1);
        }
        FOUND.with(|f| {
            f.borrow_mut().push(ProtectedWindow {
                hwnd, pid, process, title, rect,
            });
        });
        BOOL(1)
    }
    let _ = EnumWindows(Some(cb), LPARAM(0));
    let all = FOUND.with(|f| f.borrow().clone());
    all.into_iter().filter(|w| cfg.is_protected(&w.process)).collect()
}

pub fn black_brush() -> HBRUSH {
    unsafe { HBRUSH(GetStockObject(BLACK_BRUSH).0) }
}

/// 任务栏托盘通知区矩形（虚拟桌面坐标）
pub unsafe fn tray_notify_rect() -> Option<RECT> {
    let tray = FindWindowW(PCWSTR(to_wide("Shell_TrayWnd").as_ptr()), PCWSTR::null()).ok()?;
    if tray.0.is_null() {
        return None;
    }
    let notify = FindWindowExW(Some(tray), None, PCWSTR(to_wide("TrayNotifyWnd").as_ptr()), PCWSTR::null()).ok()?;
    let target = if notify.0.is_null() { tray } else { notify };
    let mut r = RECT::default();
    if GetWindowRect(target, &mut r).is_err() {
        return None;
    }
    // 托盘区左右各扩一点，覆盖「显示隐藏图标」箭头和通知中心边界
    r.left -= 12;
    r.right += 12;
    Some(r)
}

/// 从窗口中挖掉托盘矩形，使托盘图标与展开面板始终可点
pub unsafe fn cutout_tray(hwnd: HWND) {
    let Some(tray) = tray_notify_rect() else { return };
    let mut wr = RECT::default();
    let mut cr = RECT::default();
    if GetWindowRect(hwnd, &mut wr).is_err() || GetClientRect(hwnd, &mut cr).is_err() {
        return;
    }
    let mut pt = POINT { x: 0, y: 0 };
    if !ClientToScreen(hwnd, &mut pt).as_bool() {
        return;
    }
    let cw = cr.right - cr.left;
    let ch = cr.bottom - cr.top;
    if cw <= 0 || ch <= 0 {
        return;
    }
    let full = CreateRectRgn(0, 0, cw, ch);
    let hole = CreateRectRgn(
        tray.left - pt.x, tray.top - pt.y, tray.right - pt.x, tray.bottom - pt.y,
    );
    let combined = CreateRectRgn(0, 0, 0, 0);
    if CombineRgn(Some(combined), Some(full), Some(hole), RGN_DIFF) == RGN_ERROR {
        let _ = DeleteObject(HGDIOBJ(full.0));
        let _ = DeleteObject(HGDIOBJ(hole.0));
        let _ = DeleteObject(HGDIOBJ(combined.0));
        return;
    }
    // SetWindowRgn 接管 combined 的所有权，成功后不可再 DeleteObject
    let _ = SetWindowRgn(hwnd, Some(combined), true);
    let _ = DeleteObject(HGDIOBJ(full.0));
    let _ = DeleteObject(HGDIOBJ(hole.0));
}

/// 前台是否为任务栏 / 托盘弹出菜单 / 通知面板（此时不能抢焦点或压到菜单上面）
pub unsafe fn tray_or_menu_foreground() -> bool {
    let fg = GetForegroundWindow();
    if fg.0.is_null() {
        return false;
    }
    let mut cls = [0u16; 128];
    let n = GetClassNameW(fg, &mut cls);
    let class = from_wide(cls.as_ptr(), n);
    if matches!(
        class.as_str(),
        "Shell_TrayWnd" | "TrayNotifyWnd" | "NotifyIconOverflowWindow" | "#32768"
    ) {
        return true;
    }
    let mut pid = 0u32;
    GetWindowThreadProcessId(fg, Some(&mut pid));
    let Some(proc) = process_name_of_pid(pid) else { return false };
    let p = proc.to_ascii_lowercase();
    if p == "explorer.exe" || p == "shellexperiencehost.exe" {
        let mut r = RECT::default();
        if GetWindowRect(fg, &mut r).is_ok() {
            let w = r.right - r.left;
            let h = r.bottom - r.top;
            if w < 900 && h < 900 {
                return true;
            }
        }
    }
    false
}
