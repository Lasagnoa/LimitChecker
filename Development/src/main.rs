#![windows_subsystem = "windows"]

mod credentials;
mod poller;
mod settings;
mod storage;

use poller::UsageInfo;
use std::cell::Cell;
use std::io::Write;
use std::os::windows::ffi::OsStrExt;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{mpsc, Mutex, OnceLock};

use windows_sys::Win32::Foundation::*;
use windows_sys::Win32::Globalization::GetUserDefaultUILanguage;
use windows_sys::Win32::Graphics::Gdi::*;
use windows_sys::Win32::System::Console::{
    AttachConsole, GetStdHandle, ATTACH_PARENT_PROCESS, STD_ERROR_HANDLE,
};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::UI::Shell::*;
use windows_sys::Win32::UI::WindowsAndMessaging::*;

const WM_TRAYICON: u32 = WM_USER + 1;
const WM_POLL_DONE: u32 = WM_USER + 2;
const WM_STORAGE_ERROR: u32 = WM_USER + 3;
const TIMER_POLL: usize = 1;
const TIMER_COUNTDOWN: usize = 2;
const TIMER_HOVER_CHECK: usize = 3;
const IDM_REFRESH: u32 = 1001;
const IDM_LOGIN_CLAUDE: u32 = 1002;
const IDM_LOGIN_CODEX: u32 = 1004;
const IDM_EXIT: u32 = 1003;
const IDM_INTERVAL_1: u32 = 1010;
const IDM_INTERVAL_5: u32 = 1011;
const IDM_INTERVAL_15: u32 = 1012;
const IDM_INTERVAL_60: u32 = 1013;
const IDM_OPEN_CLAUDE: u32 = 1020;
const IDM_OPEN_CODEX: u32 = 1021;
// デバッグログ ON/OFF
const IDM_LOG_TOGGLE: u32 = 1060;
// status.json 書き出し ON/OFF
const IDM_STATUS_JSON_TOGGLE: u32 = 1061;

thread_local! {
    static POPUP_ANCHOR: Cell<Option<POINT>> = const { Cell::new(None) };
}

pub static LOG_ENABLED: AtomicBool = AtomicBool::new(false);
/// status.json をポーリングのたびに書き出すかどうか (右クリックメニューでトグル)
pub static STATUS_JSON_ENABLED: AtomicBool = AtomicBool::new(true);
static STORAGE_ERRORS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static ONCE_STORAGE_FAILED: AtomicBool = AtomicBool::new(false);
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);
// --- Color scheme (BGR format) ---
const COL_BG: u32 = 0x001C1C1C;
const COL_CLAUDE: u32 = 0x005777D9; // #D97757 Claude orange (BGR)
const COL_CODEX: u32 = 0x00CC9966; // #6699CC Codex blue (BGR)
const COL_TRACK: u32 = 0x00444444;
const COL_WHITE: u32 = 0x00FFFFFF;

// ===== Layout constants (user-specified) =====

// Window
const POPUP_W: i32 = 320;
const WIN_RADIUS: i32 = 4;
const PAD: i32 = 4; // all 4 sides

// Segment bar
const SEG_COUNT: i32 = 10;
const SEG_W: i32 = 20;
const SEG_H: i32 = 14;
const SEG_GAP: i32 = 2;
const SEG_RADIUS: i32 = 3;

// Bar row layout
const BAR_ROW_H: i32 = 20;
const LABEL_W: i32 = 34; // label area, text centered
const LABEL_BAR_GAP: i32 = 4;
const BAR_TOTAL_W: i32 = SEG_COUNT * SEG_W + (SEG_COUNT - 1) * SEG_GAP;
const BAR_PCT_GAP: i32 = 4;
const PCT_W: i32 = 40; // right-aligned

// Detail row (reset time)
const DETAIL_ROW_H: i32 = 10;
const DETAIL_X: i32 = PAD + LABEL_W + LABEL_BAR_GAP;
const TITLE_ROW_H: i32 = 15;
const TITLE_BAR_GAP: i32 = 2;

// Vertical gaps
const BAR_DETAIL_GAP: i32 = 2;
const BLOCK_GAP: i32 = 4;

// Font name
const FONT_NAME: &str = "BIZ UD\u{30B4}\u{30B7}\u{30C3}\u{30AF}"; // BIZ UDゴシック

struct AppState {
    usage: Mutex<UsageInfo>,
    refresh: mpsc::SyncSender<()>,
    hwnd: usize,
    popup_hwnd: usize,
    poll_interval_ms: AtomicU32,
}

static APP: OnceLock<AppState> = OnceLock::new();

fn app() -> &'static AppState {
    APP.get().expect("tray is initialized")
}

fn to_wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum UiLanguage {
    Japanese,
    English,
}

#[derive(Debug, Clone, Copy)]
enum TextId {
    RefreshNow,
    IntervalMenu,
    Interval1Min,
    Interval5Min,
    Interval15Min,
    Interval60Min,
    OpenClaude,
    OpenChatGpt,
    LoginClaude,
    LoginCodex,
    DebugLog,
    StatusJsonOutput,
    Exit,
    LoginRequired,
    Reset,
}

fn ui_language() -> UiLanguage {
    // LANGID lower 10 bits are the primary language ID. Japanese is 0x11.
    let lang_id = unsafe { GetUserDefaultUILanguage() };
    if (lang_id & 0x03ff) == 0x11 {
        UiLanguage::Japanese
    } else {
        UiLanguage::English
    }
}

fn tr(id: TextId) -> &'static str {
    match ui_language() {
        UiLanguage::Japanese => match id {
            TextId::RefreshNow => "今すぐ更新",
            TextId::IntervalMenu => "更新間隔",
            TextId::Interval1Min => "1分",
            TextId::Interval5Min => "5分",
            TextId::Interval15Min => "15分",
            TextId::Interval60Min => "60分",
            TextId::OpenClaude => "Claude.aiを開く",
            TextId::OpenChatGpt => "ChatGPTを開く",
            TextId::LoginClaude => "Claude再ログイン",
            TextId::LoginCodex => "Codex再ログイン",
            TextId::DebugLog => "ログ(デバッグ用)",
            TextId::StatusJsonOutput => "status.json を出力",
            TextId::Exit => "終了",
            TextId::LoginRequired => "ログインが必要です",
            TextId::Reset => "リセット",
        },
        UiLanguage::English => match id {
            TextId::RefreshNow => "Refresh now",
            TextId::IntervalMenu => "Update interval",
            TextId::Interval1Min => "1 min",
            TextId::Interval5Min => "5 min",
            TextId::Interval15Min => "15 min",
            TextId::Interval60Min => "60 min",
            TextId::OpenClaude => "Open Claude.ai",
            TextId::OpenChatGpt => "Open ChatGPT",
            TextId::LoginClaude => "Log in to Claude again",
            TextId::LoginCodex => "Log in to Codex again",
            TextId::DebugLog => "Log (debug)",
            TextId::StatusJsonOutput => "Write status.json",
            TextId::Exit => "Exit",
            TextId::LoginRequired => "Login required",
            TextId::Reset => "Reset",
        },
    }
}

/// --once モード: 親プロセスのコンソールにアタッチして1回だけポーリングし、JSONを標準出力に書く。
/// status.json への書き出しは設定 (status_json_enabled) に従う。標準出力は常に書く。
fn run_once_and_exit() {
    // windows subsystem ビルドでも、PowerShell/cmd から呼ばれた時に標準出力を見えるようにする。
    // 親にコンソールがない (例: ダブルクリック) 場合は失敗するが、その場合でも標準出力先がないだけ。
    unsafe {
        let _ = AttachConsole(ATTACH_PARENT_PROCESS);
    }
    if let Err(error) = poller::configure_custom_ca() {
        report_once_storage_error(&error);
        std::process::exit(1);
    }

    // --once でも常駐側と同じ設定を尊重する
    let s = load_settings(true);
    LOG_ENABLED.store(s.log_enabled, Ordering::SeqCst);
    STATUS_JSON_ENABLED.store(s.status_json_enabled, Ordering::SeqCst);

    let json = poller::poll_once(&mut UsageInfo::default());

    println!("{}", json);
    if ONCE_STORAGE_FAILED.load(Ordering::SeqCst) {
        std::process::exit(1);
    }
}

fn show_storage_error(hwnd: HWND, error: &str) {
    let title = match ui_language() {
        UiLanguage::Japanese => "LimitChecker のファイル操作に失敗しました",
        UiLanguage::English => "LimitChecker file operation failed",
    };
    unsafe {
        MessageBoxW(
            hwnd,
            to_wide(error).as_ptr(),
            to_wide(title).as_ptr(),
            MB_ICONERROR,
        );
    }
}

fn report_once_storage_error(error: &str) {
    ONCE_STORAGE_FAILED.store(true, Ordering::SeqCst);
    let stderr = unsafe { GetStdHandle(STD_ERROR_HANDLE) };
    if stderr.is_null()
        || stderr == INVALID_HANDLE_VALUE
        || writeln!(std::io::stderr(), "{error}").is_err()
    {
        show_storage_error(std::ptr::null_mut(), error);
    }
}

fn report_background_storage_error(error: String) {
    let Some(state) = APP.get() else {
        report_once_storage_error(&error);
        return;
    };
    let hwnd = state.hwnd as HWND;

    STORAGE_ERRORS.lock().unwrap().push(error);
    unsafe { PostMessageW(hwnd, WM_STORAGE_ERROR, 0, 0) };
}

fn load_settings(once: bool) -> settings::Settings {
    settings::load().unwrap_or_else(|error| {
        if once {
            report_once_storage_error(&error);
        } else {
            show_storage_error(std::ptr::null_mut(), &error);
        }
        settings::Settings {
            status_json_enabled: false,
            ..settings::Settings::default()
        }
    })
}

fn save_setting(change: impl FnOnce(&mut settings::Settings)) -> bool {
    let mut s = settings::Settings {
        poll_interval_ms: app().poll_interval_ms.load(Ordering::SeqCst),
        log_enabled: LOG_ENABLED.load(Ordering::SeqCst),
        status_json_enabled: STATUS_JSON_ENABLED.load(Ordering::SeqCst),
    };
    change(&mut s);
    if let Err(error) = settings::save(&s) {
        show_storage_error(app().hwnd as HWND, &error);
        return false;
    }
    true
}

fn main() {
    // --once: 1回だけ使用量を取得して JSON を標準出力に表示し終了する。
    // status.json も同時に更新する。常駐インスタンスと同居して動作可能。
    if std::env::args_os().skip(1).any(|a| a == "--once") {
        run_once_and_exit();
        return;
    }

    // ウィンドウ作成前の同時起動も防ぐ。--once は対象外。
    let _instance = match storage::NamedLock::acquire(r"Local\LimitChecker.Tray", 0) {
        Ok(lock) => lock,
        Err(error) if error.kind() == std::io::ErrorKind::TimedOut => return,
        Err(error) => {
            show_storage_error(std::ptr::null_mut(), &error.to_string());
            return;
        }
    };
    // 名前付きロックを持たない旧版との重複も防ぐ。
    unsafe {
        let class_name = to_wide("LimitCheckerClass");
        let existing = FindWindowW(class_name.as_ptr(), std::ptr::null());
        if !existing.is_null() {
            // 既に別のインスタンスが起動中のため終了
            return;
        }
    }

    if let Err(error) = poller::configure_custom_ca() {
        show_storage_error(std::ptr::null_mut(), &error);
        return;
    }

    // 設定ファイルのロード
    let s = load_settings(false);
    LOG_ENABLED.store(s.log_enabled, Ordering::SeqCst);
    STATUS_JSON_ENABLED.store(s.status_json_enabled, Ordering::SeqCst);

    unsafe {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let taskbar_created = RegisterWindowMessageW(to_wide("TaskbarCreated").as_ptr());
        TASKBAR_CREATED_MSG.store(taskbar_created, Ordering::SeqCst);

        let class_name = to_wide("LimitCheckerClass");
        let wc = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: LoadIconW(std::ptr::null_mut(), IDI_APPLICATION),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: class_name.as_ptr(),
        };
        RegisterClassW(&wc);

        let hwnd = CreateWindowExW(
            0,
            class_name.as_ptr(),
            to_wide("Limit Checker").as_ptr(),
            WS_OVERLAPPEDWINDOW,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            1,
            1,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );

        let popup_class = to_wide("LimitCheckerPopupClass");
        let wc_popup = WNDCLASSW {
            style: 0,
            lpfnWndProc: Some(popup_wnd_proc),
            cbClsExtra: 0,
            cbWndExtra: 0,
            hInstance: hinstance,
            hIcon: std::ptr::null_mut(),
            hCursor: LoadCursorW(std::ptr::null_mut(), IDC_ARROW),
            hbrBackground: std::ptr::null_mut(),
            lpszMenuName: std::ptr::null(),
            lpszClassName: popup_class.as_ptr(),
        };
        RegisterClassW(&wc_popup);

        let popup_hwnd = CreateWindowExW(
            WS_EX_TOPMOST | WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE,
            popup_class.as_ptr(),
            to_wide("").as_ptr(),
            WS_POPUP,
            0,
            0,
            10,
            10,
            std::ptr::null_mut(),
            std::ptr::null_mut(),
            hinstance,
            std::ptr::null(),
        );

        if hwnd.is_null() || popup_hwnd.is_null() {
            return;
        }
        // 通信は常に1件だけ実行し、連打された更新要求は次の1件にまとめる。
        let (refresh, requests) = mpsc::sync_channel(1);
        let state = APP.get_or_init(|| AppState {
            usage: Mutex::new(UsageInfo::default()),
            refresh,
            hwnd: hwnd as usize,
            popup_hwnd: popup_hwnd as usize,
            poll_interval_ms: AtomicU32::new(s.poll_interval_ms),
        });

        add_tray_icon(hwnd);
        SetTimer(hwnd, TIMER_POLL, s.poll_interval_ms, None);
        SetTimer(hwnd, TIMER_COUNTDOWN, 30_000, None);
        std::thread::spawn(move || {
            let mut info = UsageInfo::default();
            for () in requests {
                poller::poll_once(&mut info);
                *state.usage.lock().unwrap() = info.clone();
                PostMessageW(state.hwnd as HWND, WM_POLL_DONE, 0, 0);
            }
        });
        do_refresh();

        let mut msg: MSG = std::mem::zeroed();
        while GetMessageW(&mut msg, std::ptr::null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }

        remove_tray_icon(hwnd);
    }
}

unsafe fn add_tray_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid.uFlags = NIF_ICON | NIF_MESSAGE;
    nid.uCallbackMessage = WM_TRAYICON;

    let mut hicon: HICON = std::ptr::null_mut();
    if let Ok(dir) = storage::exe_dir() {
        let wide: Vec<u16> = dir
            .join("icon.ico")
            .as_os_str()
            .encode_wide()
            .chain([0])
            .collect();
        let h = LoadImageW(
            std::ptr::null_mut(),
            wide.as_ptr(),
            IMAGE_ICON,
            0,
            0,
            LR_LOADFROMFILE | LR_DEFAULTSIZE,
        );
        if !h.is_null() {
            hicon = h as HICON;
        }
    }
    let custom_icon = !hicon.is_null();
    if !custom_icon {
        let hinstance = GetModuleHandleW(std::ptr::null());
        let h = LoadIconW(hinstance, std::ptr::without_provenance(1));
        if !h.is_null() {
            hicon = h;
        } else {
            hicon = LoadIconW(std::ptr::null_mut(), IDI_APPLICATION);
        }
    }
    nid.hIcon = hicon;
    Shell_NotifyIconW(NIM_ADD, &nid);
    if custom_icon {
        DestroyIcon(hicon);
    }
}

unsafe fn remove_tray_icon(hwnd: HWND) {
    let mut nid: NOTIFYICONDATAW = std::mem::zeroed();
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    Shell_NotifyIconW(NIM_DELETE, &nid);
}

const WINDOW_ROW_H: i32 = BAR_ROW_H + BAR_DETAIL_GAP + DETAIL_ROW_H;

fn visible_providers(
    info: &UsageInfo,
) -> impl Iterator<Item = (&'static str, u32, &poller::ProviderUsage)> {
    [
        info.claude_configured
            .then_some(("Claude", COL_CLAUDE, &info.claude)),
        info.codex_configured
            .then_some(("Codex", COL_CODEX, &info.codex)),
    ]
    .into_iter()
    .flatten()
}

fn visible_windows(
    usage: &poller::ProviderUsage,
) -> impl Iterator<Item = (&'static str, f64, Option<chrono::DateTime<chrono::Utc>>)> {
    [
        usage
            .session_available
            .then_some(("5H", usage.session_pct, usage.session_resets_at)),
        usage
            .weekly_available
            .then_some(("7D", usage.weekly_pct, usage.weekly_resets_at)),
    ]
    .into_iter()
    .flatten()
}

fn calc_popup_height(info: &UsageInfo) -> i32 {
    let mut height = 0;
    for (_, _, provider) in visible_providers(info) {
        if height > 0 {
            height += BLOCK_GAP;
        }
        let count = visible_windows(provider).count() as i32;
        height +=
            TITLE_ROW_H + TITLE_BAR_GAP + count * WINDOW_ROW_H + (count - 1).max(0) * BLOCK_GAP;
    }
    PAD * 2 + height.max(BAR_ROW_H)
}

fn popup_position(pt: POINT, rc: RECT, height: i32) -> (i32, i32) {
    let x = pt.x - POPUP_W / 2;
    let y = if pt.y > rc.top + (rc.bottom - rc.top) / 2 {
        pt.y - height - 24
    } else {
        pt.y + 24
    };
    (
        x.min(rc.right - POPUP_W).max(rc.left),
        y.min(rc.bottom - height).max(rc.top),
    )
}

unsafe fn layout_popup(pt: POINT) {
    let popup = app().popup_hwnd as HWND;
    let height = calc_popup_height(&app().usage.lock().unwrap());
    let monitor = MonitorFromPoint(pt, MONITOR_DEFAULTTONEAREST);
    let mut info: MONITORINFO = std::mem::zeroed();
    info.cbSize = std::mem::size_of::<MONITORINFO>() as u32;
    if GetMonitorInfoW(monitor, &mut info) == 0 {
        SystemParametersInfoW(SPI_GETWORKAREA, 0, &mut info.rcWork as *mut _ as *mut _, 0);
    }
    let (x, y) = popup_position(pt, info.rcWork, height);
    SetWindowPos(popup, HWND_TOPMOST, x, y, POPUP_W, height, SWP_NOACTIVATE);
    let region = CreateRoundRectRgn(0, 0, POPUP_W, height, WIN_RADIUS, WIN_RADIUS);
    if !region.is_null() && SetWindowRgn(popup, region, 1) == 0 {
        DeleteObject(region);
    }
    InvalidateRect(popup, std::ptr::null(), 1);
}

unsafe fn show_popup() {
    let mut pt: POINT = std::mem::zeroed();
    if GetCursorPos(&mut pt) == 0 {
        return;
    }
    POPUP_ANCHOR.set(Some(pt));
    layout_popup(pt);
    ShowWindow(app().popup_hwnd as HWND, SW_SHOWNOACTIVATE);
    SetTimer(app().hwnd as HWND, TIMER_HOVER_CHECK, 100, None);
}

unsafe fn hide_popup() {
    if POPUP_ANCHOR.take().is_some() {
        ShowWindow(app().popup_hwnd as HWND, SW_HIDE);
        KillTimer(app().hwnd as HWND, TIMER_HOVER_CHECK);
    }
}

unsafe fn cursor_left_popup() -> bool {
    let Some(anchor) = POPUP_ANCHOR.get() else {
        return false;
    };
    let mut pt: POINT = std::mem::zeroed();
    if GetCursorPos(&mut pt) == 0
        || (pt.x.abs_diff(anchor.x) <= 10 && pt.y.abs_diff(anchor.y) <= 10)
    {
        return false;
    }
    let mut rc: RECT = std::mem::zeroed();
    GetWindowRect(app().popup_hwnd as HWND, &mut rc);
    pt.x < rc.left - 2 || pt.x > rc.right + 2 || pt.y < rc.top - 2 || pt.y > rc.bottom + 2
}

unsafe fn show_context_menu(hwnd: HWND) {
    let hmenu = CreatePopupMenu();
    let interval = app().poll_interval_ms.load(Ordering::SeqCst);

    // 今すぐ更新
    AppendMenuW(
        hmenu,
        MF_STRING,
        IDM_REFRESH as usize,
        to_wide(tr(TextId::RefreshNow)).as_ptr(),
    );
    AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());

    // 更新間隔サブメニュー
    let hsub = CreatePopupMenu();
    let check = |ms: u32| -> u32 {
        if interval == ms {
            MF_STRING | MF_CHECKED
        } else {
            MF_STRING
        }
    };
    AppendMenuW(
        hsub,
        check(60_000),
        IDM_INTERVAL_1 as usize,
        to_wide(tr(TextId::Interval1Min)).as_ptr(),
    );
    AppendMenuW(
        hsub,
        check(5 * 60_000),
        IDM_INTERVAL_5 as usize,
        to_wide(tr(TextId::Interval5Min)).as_ptr(),
    );
    AppendMenuW(
        hsub,
        check(15 * 60_000),
        IDM_INTERVAL_15 as usize,
        to_wide(tr(TextId::Interval15Min)).as_ptr(),
    );
    AppendMenuW(
        hsub,
        check(60 * 60_000),
        IDM_INTERVAL_60 as usize,
        to_wide(tr(TextId::Interval60Min)).as_ptr(),
    );
    AppendMenuW(
        hmenu,
        MF_POPUP,
        hsub as usize,
        to_wide(tr(TextId::IntervalMenu)).as_ptr(),
    );

    AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(
        hmenu,
        MF_STRING,
        IDM_OPEN_CLAUDE as usize,
        to_wide(tr(TextId::OpenClaude)).as_ptr(),
    );
    AppendMenuW(
        hmenu,
        MF_STRING,
        IDM_OPEN_CODEX as usize,
        to_wide(tr(TextId::OpenChatGpt)).as_ptr(),
    );
    AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(
        hmenu,
        MF_STRING,
        IDM_LOGIN_CLAUDE as usize,
        to_wide(tr(TextId::LoginClaude)).as_ptr(),
    );
    AppendMenuW(
        hmenu,
        MF_STRING,
        IDM_LOGIN_CODEX as usize,
        to_wide(tr(TextId::LoginCodex)).as_ptr(),
    );
    AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
    // デバッグログ ON/OFF (チェックマークで状態を表示)
    let log_flag = if LOG_ENABLED.load(Ordering::SeqCst) {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    AppendMenuW(
        hmenu,
        log_flag,
        IDM_LOG_TOGGLE as usize,
        to_wide(tr(TextId::DebugLog)).as_ptr(),
    );
    // status.json 書き出し ON/OFF
    let status_json_flag = if STATUS_JSON_ENABLED.load(Ordering::SeqCst) {
        MF_STRING | MF_CHECKED
    } else {
        MF_STRING
    };
    AppendMenuW(
        hmenu,
        status_json_flag,
        IDM_STATUS_JSON_TOGGLE as usize,
        to_wide(tr(TextId::StatusJsonOutput)).as_ptr(),
    );
    AppendMenuW(hmenu, MF_SEPARATOR, 0, std::ptr::null());
    AppendMenuW(
        hmenu,
        MF_STRING,
        IDM_EXIT as usize,
        to_wide(tr(TextId::Exit)).as_ptr(),
    );

    let mut pt: POINT = std::mem::zeroed();
    GetCursorPos(&mut pt);
    SetForegroundWindow(hwnd);
    TrackPopupMenu(
        hmenu,
        TPM_BOTTOMALIGN | TPM_LEFTALIGN,
        pt.x,
        pt.y,
        0,
        hwnd,
        std::ptr::null(),
    );
    PostMessageW(hwnd, WM_NULL, 0, 0);
    DestroyMenu(hmenu);
}

fn do_refresh() {
    let _ = app().refresh.try_send(());
}

unsafe fn set_poll_interval(ms: u32) {
    if !save_setting(|s| s.poll_interval_ms = ms) {
        return;
    }
    app().poll_interval_ms.store(ms, Ordering::SeqCst);
    let hwnd = app().hwnd as HWND;

    KillTimer(hwnd, TIMER_POLL);
    SetTimer(hwnd, TIMER_POLL, ms, None);
}

unsafe extern "system" fn wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    if APP.get().is_none() {
        return DefWindowProcW(hwnd, msg, wparam, lparam);
    }
    match msg {
        m if m != 0 && m == TASKBAR_CREATED_MSG.load(Ordering::SeqCst) => {
            add_tray_icon(hwnd);
            0
        }
        WM_TRAYICON => {
            let event = (lparam & 0xFFFF) as u32;
            match event {
                WM_LBUTTONUP => show_popup(),
                WM_RBUTTONUP => {
                    hide_popup();
                    show_context_menu(hwnd);
                }
                WM_MOUSEMOVE if POPUP_ANCHOR.get().is_none() => show_popup(),
                _ => {}
            }
            0
        }
        WM_COMMAND => {
            let cmd = (wparam & 0xFFFF) as u32;
            match cmd {
                IDM_REFRESH => do_refresh(),
                IDM_LOGIN_CLAUDE | IDM_LOGIN_CODEX => {
                    let (program, args): (_, &[_]) = if cmd == IDM_LOGIN_CLAUDE {
                        ("claude", &["auth", "login"])
                    } else {
                        ("codex", &["login"])
                    };
                    if let Err(error) = std::process::Command::new(program).args(args).spawn() {
                        let message = format!("{program}\n{error}");
                        MessageBoxW(
                            hwnd,
                            to_wide(&message).as_ptr(),
                            to_wide("LimitChecker").as_ptr(),
                            MB_ICONERROR,
                        );
                    }
                }
                IDM_EXIT => PostQuitMessage(0),
                IDM_INTERVAL_1 => set_poll_interval(60_000),
                IDM_INTERVAL_5 => set_poll_interval(5 * 60_000),
                IDM_INTERVAL_15 => set_poll_interval(15 * 60_000),
                IDM_INTERVAL_60 => set_poll_interval(60 * 60_000),
                IDM_OPEN_CLAUDE | IDM_OPEN_CODEX => {
                    let url = if cmd == IDM_OPEN_CLAUDE {
                        "https://claude.ai"
                    } else {
                        "https://chatgpt.com/"
                    };
                    ShellExecuteW(
                        hwnd,
                        std::ptr::null(),
                        to_wide(url).as_ptr(),
                        std::ptr::null(),
                        std::ptr::null(),
                        SW_SHOWNORMAL,
                    );
                }
                // デバッグログのON/OFFをトグル
                IDM_LOG_TOGGLE => {
                    let next = !LOG_ENABLED.load(Ordering::SeqCst);
                    if save_setting(|s| s.log_enabled = next) {
                        LOG_ENABLED.store(next, Ordering::SeqCst);
                    }
                }
                // status.json 書き出しのON/OFFをトグル
                // OFFに切り替えた時は既存のstatus.jsonを掃除する (古い値が残らないように)
                IDM_STATUS_JSON_TOGGLE => {
                    let next = !STATUS_JSON_ENABLED.load(Ordering::SeqCst);
                    if save_setting(|s| s.status_json_enabled = next) {
                        if let Err(error) = poller::set_status_output(next) {
                            show_storage_error(hwnd, &error);
                        }
                        if next {
                            do_refresh();
                        }
                    }
                }
                _ => {}
            }
            0
        }
        WM_TIMER => {
            match wparam {
                TIMER_POLL => do_refresh(),
                TIMER_COUNTDOWN if POPUP_ANCHOR.get().is_some() => {
                    InvalidateRect(app().popup_hwnd as HWND, std::ptr::null(), 1);
                }
                TIMER_HOVER_CHECK if cursor_left_popup() => hide_popup(),
                _ => {}
            }
            0
        }
        WM_POLL_DONE => {
            if let Some(anchor) = POPUP_ANCHOR.get() {
                layout_popup(anchor);
            }
            0
        }

        WM_STORAGE_ERROR => {
            let errors = std::mem::take(&mut *STORAGE_ERRORS.lock().unwrap());
            if !errors.is_empty() {
                show_storage_error(hwnd, &errors.join("\n\n"));
            }
            0
        }
        WM_DESTROY => {
            PostQuitMessage(0);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

// ========================== Popup rendering ==========================

unsafe fn draw_rounded_segment(hdc: HDC, x: i32, y: i32, w: i32, h: i32, color: u32) {
    let brush = CreateSolidBrush(color);
    let null_pen = GetStockObject(NULL_PEN);
    let old_brush = SelectObject(hdc, brush as _);
    let old_pen = SelectObject(hdc, null_pen);
    RoundRect(hdc, x, y, x + w + 1, y + h + 1, SEG_RADIUS, SEG_RADIUS);
    SelectObject(hdc, old_pen);
    SelectObject(hdc, old_brush);
    DeleteObject(brush as _);
}

unsafe fn draw_segmented_bar(hdc: HDC, x: i32, y: i32, pct: f64, color: u32) {
    let fill_count_f = (pct / 100.0) * SEG_COUNT as f64;

    for i in 0..SEG_COUNT {
        let sx = x + i * (SEG_W + SEG_GAP);
        let fi = i as f64;

        if fi + 1.0 <= fill_count_f {
            draw_rounded_segment(hdc, sx, y, SEG_W, SEG_H, color);
        } else if fi < fill_count_f {
            draw_rounded_segment(hdc, sx, y, SEG_W, SEG_H, COL_TRACK);
            let frac = fill_count_f - fi;
            let fill_w = ((SEG_W as f64) * frac).round() as i32;
            if fill_w > 0 {
                let clip_rgn = CreateRoundRectRgn(
                    sx,
                    y,
                    sx + fill_w + 1,
                    y + SEG_H + 1,
                    SEG_RADIUS,
                    SEG_RADIUS,
                );
                SelectClipRgn(hdc, clip_rgn);
                draw_rounded_segment(hdc, sx, y, SEG_W, SEG_H, color);
                SelectClipRgn(hdc, std::ptr::null_mut());
                DeleteObject(clip_rgn as _);
            }
        } else {
            draw_rounded_segment(hdc, sx, y, SEG_W, SEG_H, COL_TRACK);
        }
    }
}

/// Draw bar row: "5h [■■■□□□□□□□] 15%"
unsafe fn draw_bar_row(hdc: HDC, y: i32, label: &str, pct: f64, color: u32, bold_font: HFONT) {
    let bar_y = y + (BAR_ROW_H - SEG_H) / 2;

    // Label — centered in LABEL_W area
    SelectObject(hdc, bold_font as _);
    SetTextColor(hdc, COL_WHITE);
    let wide_label = to_wide(label);
    let mut label_rc = RECT {
        left: PAD,
        top: y,
        right: PAD + LABEL_W,
        bottom: y + BAR_ROW_H,
    };
    DrawTextW(
        hdc,
        wide_label.as_ptr(),
        -1,
        &mut label_rc,
        DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );

    // Bar
    let bar_x = PAD + LABEL_W + LABEL_BAR_GAP;
    draw_segmented_bar(hdc, bar_x, bar_y, pct, color);

    // Percentage — right-aligned in PCT_W area
    let pct_x = PAD + LABEL_W + LABEL_BAR_GAP + BAR_TOTAL_W + BAR_PCT_GAP;
    SetTextColor(hdc, COL_WHITE);
    let pct_text = format!("{:.0}%", pct);
    let wide_pct = to_wide(&pct_text);
    let mut pct_rc = RECT {
        left: pct_x,
        top: y,
        right: pct_x + PCT_W,
        bottom: y + BAR_ROW_H,
    };
    DrawTextW(
        hdc,
        wide_pct.as_ptr(),
        -1,
        &mut pct_rc,
        DT_RIGHT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
}

unsafe fn draw_title_row(hdc: HDC, y: i32, title: &str, color: u32, title_font: HFONT) {
    SelectObject(hdc, title_font as _);
    SetTextColor(hdc, color);
    let wide = to_wide(title);
    let mut rc = RECT {
        left: PAD,
        top: y,
        right: POPUP_W - PAD,
        bottom: y + TITLE_ROW_H,
    };
    DrawTextW(
        hdc,
        wide.as_ptr(),
        -1,
        &mut rc,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
}

/// Draw detail row: "4h 16m ( Reset : 03/17 16:00 (UTC+9) )"
unsafe fn draw_detail_row(
    hdc: HDC,
    y: i32,
    reset: &chrono::DateTime<chrono::Utc>,
    detail_font: HFONT,
) {
    SelectObject(hdc, detail_font as _);
    SetTextColor(hdc, COL_WHITE);
    let countdown = poller::format_reset_countdown(reset);
    let reset_local = poller::format_reset_local(reset);
    let detail_text = format!("{} ( {} : {} )", countdown, tr(TextId::Reset), reset_local);
    let wide = to_wide(&detail_text);
    let mut rc = RECT {
        left: DETAIL_X,
        top: y,
        right: POPUP_W - PAD,
        bottom: y + DETAIL_ROW_H,
    };
    DrawTextW(
        hdc,
        wide.as_ptr(),
        -1,
        &mut rc,
        DT_LEFT | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
    );
}

unsafe extern "system" fn popup_wnd_proc(
    hwnd: HWND,
    msg: u32,
    wparam: WPARAM,
    lparam: LPARAM,
) -> LRESULT {
    match msg {
        WM_PAINT => {
            let mut ps: PAINTSTRUCT = std::mem::zeroed();
            let hdc = BeginPaint(hwnd, &mut ps);

            let mut rc: RECT = std::mem::zeroed();
            GetClientRect(hwnd, &mut rc);

            // Background
            let bg_brush = CreateSolidBrush(COL_BG);
            FillRect(hdc, &rc, bg_brush);
            DeleteObject(bg_brush as _);

            SetBkMode(hdc, 1); // TRANSPARENT

            let font_name = to_wide(FONT_NAME);

            // Bold 20px — for labels and percentages
            let bold_font =
                CreateFontW(20, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, font_name.as_ptr());
            // Regular 10px — for detail rows
            let detail_font =
                CreateFontW(10, 0, 0, 0, 400, 0, 0, 0, 1, 0, 0, 5, 0, font_name.as_ptr());
            // Bold 15px - for provider titles
            let title_font =
                CreateFontW(15, 0, 0, 0, 700, 0, 0, 0, 1, 0, 0, 5, 0, font_name.as_ptr());
            let old_font = SelectObject(hdc, bold_font as _);

            let info = app().usage.lock().unwrap().clone();
            let mut cy = PAD;
            for (title, color, usage) in visible_providers(&info) {
                draw_title_row(hdc, cy, title, color, title_font);
                cy += TITLE_ROW_H + TITLE_BAR_GAP;
                for (label, pct, reset) in visible_windows(usage) {
                    draw_bar_row(hdc, cy, label, pct, color, bold_font);
                    if let Some(reset) = reset {
                        draw_detail_row(hdc, cy + BAR_ROW_H + BAR_DETAIL_GAP, &reset, detail_font);
                    }
                    cy += WINDOW_ROW_H + BLOCK_GAP;
                }
            }

            if !info.claude_configured && !info.codex_configured {
                SelectObject(hdc, bold_font as _);
                SetTextColor(hdc, COL_WHITE);
                let msg = to_wide(tr(TextId::LoginRequired));
                let mut msg_rc = RECT {
                    left: PAD,
                    top: PAD,
                    right: POPUP_W - PAD,
                    bottom: PAD + BAR_ROW_H,
                };
                DrawTextW(
                    hdc,
                    msg.as_ptr(),
                    -1,
                    &mut msg_rc,
                    DT_CENTER | DT_SINGLELINE | DT_VCENTER | DT_NOPREFIX,
                );
            }

            SelectObject(hdc, old_font);
            DeleteObject(bold_font as _);
            DeleteObject(detail_font as _);
            DeleteObject(title_font as _);
            EndPaint(hwnd, &ps);
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn popup_height_tracks_provider_and_window_changes() {
        let mut info = UsageInfo {
            claude_configured: false,
            ..UsageInfo::default()
        };
        let both = calc_popup_height(&info);
        info.codex.session_available = false;
        let weekly = calc_popup_height(&info);
        assert_eq!(both - weekly, WINDOW_ROW_H + BLOCK_GAP);
        assert_eq!(weekly, PAD * 2 + TITLE_ROW_H + TITLE_BAR_GAP + WINDOW_ROW_H);
        info.codex_configured = false;
        assert_eq!(calc_popup_height(&info), PAD * 2 + BAR_ROW_H);
    }

    #[test]
    fn popup_stays_on_offset_monitor() {
        let work = RECT {
            left: -1920,
            top: 1080,
            right: 0,
            bottom: 2120,
        };
        let (x, y) = popup_position(POINT { x: -10, y: 1081 }, work, 180);
        assert_eq!((x, y), (-POPUP_W, 1105));
        let (x, y) = popup_position(POINT { x: -1920, y: 2160 }, work, 180);
        assert_eq!((x, y), (work.left, work.bottom - 180));
    }
}
