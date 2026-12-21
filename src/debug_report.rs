//! Local debug reports for crashes and freezes.
//!
//! The app keeps a short activity log in memory. When it crashes, panics on the
//! UI thread or stops responding while someone is using it, a zip is written to
//! the Downloads folder with a text report and a Windows minidump. Nothing is
//! uploaded; the user decides whether to send the file.
use crate::Result;
use std::{
    collections::VecDeque,
    io::Write,
    path::{Path, PathBuf},
    sync::{
        Mutex, OnceLock,
        atomic::{AtomicBool, AtomicIsize, AtomicU64, Ordering},
    },
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

const ACTIVITY_LINES: usize = 400;
/// How long the UI may go without a frame, while someone uses the computer,
/// before the app counts as frozen.
pub const FREEZE_LIMIT: Duration = Duration::from_secs(30);

static ACTIVITY: Mutex<VecDeque<String>> = Mutex::new(VecDeque::new());
static START: OnceLock<Instant> = OnceLock::new();
static APP: OnceLock<String> = OnceLock::new();
static LAST_PANIC: Mutex<Option<String>> = Mutex::new(None);
/// Set once a fatal report is being written, so a panic followed by the
/// unhandled-exception filter produces one report, not two.
static FATAL: AtomicBool = AtomicBool::new(false);
static LAST_FRAME_MS: AtomicU64 = AtomicU64::new(0);
static FRAMES: AtomicU64 = AtomicU64::new(0);
static MAIN_WINDOW: AtomicIsize = AtomicIsize::new(0);

fn uptime() -> Duration {
    START.get_or_init(Instant::now).elapsed()
}

/// Adds one line to the activity log included in debug reports.
pub fn note(text: impl AsRef<str>) {
    let line = format!("[{:>9.3}s] {}", uptime().as_secs_f64(), text.as_ref());
    let mut log = ACTIVITY.lock().unwrap_or_else(|e| e.into_inner());
    if log.len() == ACTIVITY_LINES {
        log.pop_front();
    }
    log.push_back(line);
}

/// The activity log, oldest first. Never blocks for long: a report written while
/// another thread is stuck must still finish.
pub fn activity() -> Vec<String> {
    for _ in 0..50 {
        match ACTIVITY.try_lock() {
            Ok(log) => return log.iter().cloned().collect(),
            Err(std::sync::TryLockError::Poisoned(e)) => {
                return e.into_inner().iter().cloned().collect();
            }
            Err(std::sync::TryLockError::WouldBlock) => {
                std::thread::sleep(Duration::from_millis(10))
            }
        }
    }
    vec!["(activity log was busy)".into()]
}

/// The most recent panic, including ones a background task recovered from.
pub fn last_panic() -> Option<String> {
    LAST_PANIC.lock().unwrap_or_else(|e| e.into_inner()).clone()
}

/// Called once per UI frame. The watchdog uses it to detect freezes.
pub fn frame() {
    LAST_FRAME_MS.store(uptime().as_millis() as u64, Ordering::Relaxed);
    FRAMES.fetch_add(1, Ordering::Relaxed);
}

/// The main window handle (HWND on Windows), used for minimized checks and the
/// window list in reports.
pub fn set_main_window(handle: isize) {
    MAIN_WINDOW.store(handle, Ordering::Relaxed);
}

/// Installs the panic hook and, on Windows, the unhandled-exception filter.
pub fn install(app: &str) {
    let _ = APP.set(app.to_owned());
    uptime();
    note(format!("Started {app}"));
    let previous = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let thread = std::thread::current();
        let name = thread.name().unwrap_or("unnamed").to_owned();
        let message = info
            .payload()
            .downcast_ref::<&str>()
            .map(|s| s.to_string())
            .or_else(|| info.payload().downcast_ref::<String>().cloned())
            .unwrap_or_else(|| "unknown panic".into());
        let location = info
            .location()
            .map(|l| format!("{}:{}", l.file(), l.line()))
            .unwrap_or_default();
        let details = format!(
            "Panic on thread '{name}' at {location}: {message}\n\nBacktrace:\n{}",
            std::backtrace::Backtrace::force_capture()
        );
        note(format!("Panic on thread '{name}' at {location}: {message}"));
        *LAST_PANIC.lock().unwrap_or_else(|e| e.into_inner()) = Some(details.clone());
        // Background tasks catch their panics and report an error instead; only a
        // panic on the UI thread ends the app.
        if name == "main" && !FATAL.swap(true, Ordering::SeqCst) {
            let reason = format!("Duck Workshop closed after an internal error: {message}");
            let saved = write("crash", &reason, &details, Dump::Here);
            announce_crash(&reason, saved);
        }
        previous(info);
    }));
    #[cfg(windows)]
    unsafe {
        windows_sys::Win32::System::Diagnostics::Debug::SetUnhandledExceptionFilter(Some(
            win::unhandled,
        ));
    }
}

/// Which thread state a minidump should describe.
pub enum Dump {
    None,
    /// The calling thread and every other thread as they are now.
    Here,
    #[cfg(windows)]
    Exception(*const windows_sys::Win32::System::Diagnostics::Debug::EXCEPTION_POINTERS),
}

/// Writes a debug report zip to the Downloads folder and returns its path.
pub fn write(kind: &str, reason: &str, details: &str, dump: Dump) -> Result<PathBuf> {
    let folder = downloads_folder();
    std::fs::create_dir_all(&folder).map_err(|e| e.to_string())?;
    let stamp = timestamp(SystemTime::now())
        .replace([':', ' '], "")
        .replace('-', "");
    let mut path = folder.join(format!("DuckWorkshop-debug-{stamp}.zip"));
    for n in 2.. {
        if !path.exists() {
            break;
        }
        path = folder.join(format!("DuckWorkshop-debug-{stamp}-{n}.zip"));
    }
    let report = text_report(kind, reason, details);
    let mut dump_bytes = None;
    let mut dump_error = None;
    match minidump(dump) {
        Ok(bytes) => dump_bytes = bytes,
        Err(e) => dump_error = Some(e),
    }
    let file = std::fs::File::create(&path).map_err(|e| e.to_string())?;
    let mut zip = zip::ZipWriter::new(file);
    let options = zip::write::SimpleFileOptions::default()
        .compression_method(zip::CompressionMethod::Deflated);
    zip.start_file("report.txt", options)
        .map_err(|e| e.to_string())?;
    zip.write_all(report.as_bytes())
        .map_err(|e| e.to_string())?;
    if let Some(e) = dump_error {
        zip.write_all(format!("\nMinidump failed: {e}\n").as_bytes())
            .map_err(|e| e.to_string())?;
    }
    if let Some(bytes) = dump_bytes {
        zip.start_file("duck-workshop.dmp", options)
            .map_err(|e| e.to_string())?;
        zip.write_all(&bytes).map_err(|e| e.to_string())?;
    }
    zip.finish().map_err(|e| e.to_string())?;
    note(format!("Debug report saved to {}", path.display()));
    Ok(path)
}

/// The plain-text part of a report. Public for tests.
pub fn text_report(kind: &str, reason: &str, details: &str) -> String {
    let mut out = String::new();
    let mut line = |s: String| {
        out.push_str(&s);
        out.push('\n');
    };
    line("Duck Workshop debug report".into());
    line("Send this zip to Rubber Ducks Development with a short description of what you were doing. It contains file paths from this computer, but no models or textures.".into());
    line(String::new());
    line(format!("Kind: {kind}"));
    line(format!("Reason: {reason}"));
    line(format!(
        "App: {}",
        APP.get().map(String::as_str).unwrap_or("Duck Workshop")
    ));
    line(format!(
        "Executable: {}",
        std::env::current_exe()
            .map(|p| p.display().to_string())
            .unwrap_or_default()
    ));
    line(format!("Created (UTC): {}", timestamp(SystemTime::now())));
    line(format!("Uptime: {:.1} s", uptime().as_secs_f64()));
    let since_frame =
        (uptime().as_millis() as u64).saturating_sub(LAST_FRAME_MS.load(Ordering::Relaxed));
    line(format!(
        "UI frames drawn: {}; last frame {:.1} s ago",
        FRAMES.load(Ordering::Relaxed),
        since_frame as f64 / 1000.
    ));
    line(format!(
        "CPU threads: {}",
        std::thread::available_parallelism()
            .map(|n| n.get())
            .unwrap_or(0)
    ));
    #[cfg(windows)]
    for s in win::system_lines() {
        line(s);
    }
    #[cfg(windows)]
    {
        line(String::new());
        line("Windows of this process (top of the screen first):".into());
        for s in win::window_lines() {
            line(format!("  {s}"));
        }
    }
    if !details.is_empty() {
        line(String::new());
        line("Details:".into());
        line(details.into());
    }
    if let Some(panic) = last_panic().filter(|p| !details.contains(p.as_str())) {
        line(String::new());
        line("Last recovered panic:".into());
        line(panic);
    }
    line(String::new());
    line("Recent activity (oldest first):".into());
    for s in activity() {
        line(s);
    }
    out
}

/// `YYYY-MM-DD HH:MM:SS` in UTC.
pub fn timestamp(time: SystemTime) -> String {
    let secs = time.duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
    let (days, rem) = (secs / 86_400, secs % 86_400);
    // Civil date from days since 1970-01-01 (Howard Hinnant's algorithm).
    let z = days as i64 + 719_468;
    let era = z.div_euclid(146_097);
    let doe = z - era * 146_097;
    let yoe = (doe - doe / 1460 + doe / 36_524 - doe / 146_096) / 365;
    let doy = doe - (365 * yoe + yoe / 4 - yoe / 100);
    let mp = (5 * doy + 2) / 153;
    let day = doy - (153 * mp + 2) / 5 + 1;
    let month = if mp < 10 { mp + 3 } else { mp - 9 };
    let year = yoe + era * 400 + i64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02} {:02}:{:02}:{:02}",
        rem / 3600,
        rem / 60 % 60,
        rem % 60
    )
}

fn downloads_folder() -> PathBuf {
    if let Some(folder) = std::env::var_os("DUCK_WORKSHOP_REPORT_DIR") {
        return folder.into();
    }
    #[cfg(windows)]
    if let Some(path) = win::downloads() {
        return path;
    }
    std::env::var_os(if cfg!(windows) { "USERPROFILE" } else { "HOME" })
        .map(|home| PathBuf::from(home).join("Downloads"))
        .filter(|p| p.is_dir())
        .unwrap_or_else(std::env::temp_dir)
}

fn minidump(dump: Dump) -> Result<Option<Vec<u8>>> {
    #[cfg(windows)]
    {
        win::minidump(dump)
    }
    #[cfg(not(windows))]
    {
        let _ = dump;
        Ok(None)
    }
}

/// Opens the file manager with the report selected.
pub fn reveal(path: &Path) {
    #[cfg(windows)]
    let _ = std::process::Command::new("explorer.exe")
        .arg(format!("/select,{}", path.display()))
        .spawn();
    #[cfg(not(windows))]
    let _ = path;
}

fn announce_crash(reason: &str, saved: Result<PathBuf>) {
    let body = match &saved {
        Ok(path) => format!(
            "{reason}\n\nA debug report was saved to:\n{}\n\nPlease send that file to Rubber Ducks Development.",
            path.display()
        ),
        Err(e) => format!("{reason}\n\nThe debug report could not be saved: {e}"),
    };
    ask(&body, false);
    if let Ok(path) = saved {
        reveal(&path);
    }
}

/// Shows a top-most system message box. With `yes_no`, returns true for Yes.
fn ask(body: &str, yes_no: bool) -> bool {
    #[cfg(windows)]
    {
        win::message_box("Duck Workshop", body, yes_no)
    }
    #[cfg(not(windows))]
    {
        eprintln!("{body}");
        let _ = yes_no;
        true
    }
}

/// Starts the freeze watchdog. `wake` asks the UI for a frame (egui's
/// `request_repaint`); if no frame arrives within [`FREEZE_LIMIT`] while the
/// user keeps using the computer, a report is written and the user may close
/// the app. A dialog thread that stops pumping messages counts as frozen too.
pub fn start_watchdog(wake: impl Fn() + Send + 'static) {
    // Waking the UI can block on a lock a frozen UI thread holds, so it runs on
    // its own thread and the watchdog never waits for it.
    let _ = std::thread::Builder::new()
        .name("freeze-watchdog-wake".into())
        .spawn(move || {
            while !FATAL.load(Ordering::SeqCst) {
                std::thread::sleep(Duration::from_secs(1));
                if FRAMES.load(Ordering::Relaxed) > 0 {
                    wake();
                }
            }
        });
    let _ = std::thread::Builder::new()
        .name("freeze-watchdog".into())
        .spawn(move || {
            let mut frozen_since: Option<(Duration, u32)> = None;
            let mut reported = false;
            let mut noted = false;
            loop {
                std::thread::sleep(Duration::from_secs(1));
                if FATAL.load(Ordering::SeqCst) {
                    return;
                }
                if FRAMES.load(Ordering::Relaxed) == 0 {
                    continue;
                }
                let now = uptime();
                let since_frame = now.saturating_sub(Duration::from_millis(
                    LAST_FRAME_MS.load(Ordering::Relaxed),
                ));
                let stalled_ui = since_frame > Duration::from_secs(3) && !main_window_minimized();
                let hung_window = hung_window();
                if !stalled_ui && hung_window.is_none() {
                    if frozen_since.take().is_some() && noted {
                        note("UI responding again");
                    }
                    reported = false;
                    noted = false;
                    continue;
                }
                let (start, input_at_start) =
                    *frozen_since.get_or_insert((now, last_input_tick()));
                let frozen_for = now - start;
                if !noted && frozen_for >= Duration::from_secs(10) {
                    noted = true;
                    note(match &hung_window {
                        Some(title) => format!("Window '{title}' stopped responding"),
                        None => format!(
                            "UI has not drawn a frame for {:.0} s",
                            since_frame.as_secs_f64()
                        ),
                    });
                }
                // Only act when someone is trying to use the app, so a locked or
                // idle computer never produces a false report.
                let user_active = last_input_tick() != input_at_start;
                if reported || frozen_for < FREEZE_LIMIT || !user_active {
                    continue;
                }
                reported = true;
                let reason = match &hung_window {
                    Some(title) => format!(
                        "The window '{title}' stopped responding for {:.0} seconds.",
                        frozen_for.as_secs_f64()
                    ),
                    None => format!(
                        "Duck Workshop stopped responding for {:.0} seconds.",
                        frozen_for.as_secs_f64()
                    ),
                };
                let saved = write("freeze", &reason, "", Dump::Here);
                let body = match &saved {
                    Ok(path) => format!(
                        "{reason}\n\nA debug report was saved to:\n{}\n\nPlease send that file to Rubber Ducks Development.\n\nClose Duck Workshop now? Unsaved changes will be lost. Choose No to keep waiting.",
                        path.display()
                    ),
                    Err(e) => format!(
                        "{reason}\n\nThe debug report could not be saved: {e}\n\nClose Duck Workshop now? Unsaved changes will be lost. Choose No to keep waiting."
                    ),
                };
                if let Ok(path) = &saved {
                    reveal(path);
                }
                if ask(&body, true) {
                    note("User closed the app after a freeze");
                    FATAL.store(true, Ordering::SeqCst);
                    terminate();
                }
                note("User chose to keep waiting after a freeze");
            }
        });
}

fn main_window_minimized() -> bool {
    #[cfg(windows)]
    {
        win::minimized(MAIN_WINDOW.load(Ordering::Relaxed))
    }
    #[cfg(not(windows))]
    false
}

fn hung_window() -> Option<String> {
    #[cfg(windows)]
    {
        win::hung_window()
    }
    #[cfg(not(windows))]
    None
}

fn last_input_tick() -> u32 {
    #[cfg(windows)]
    {
        win::last_input_tick()
    }
    #[cfg(not(windows))]
    0
}

fn terminate() -> ! {
    #[cfg(windows)]
    unsafe {
        use windows_sys::Win32::System::Threading::{GetCurrentProcess, TerminateProcess};
        TerminateProcess(GetCurrentProcess(), 1);
    }
    std::process::exit(1)
}

#[cfg(windows)]
mod win {
    use super::*;
    use std::os::windows::{ffi::OsStringExt, io::AsRawHandle};
    use windows_sys::Win32::{
        Foundation::{HWND, LPARAM, RECT},
        System::{
            Diagnostics::Debug::{
                EXCEPTION_POINTERS, MINIDUMP_EXCEPTION_INFORMATION,
                MiniDumpWithIndirectlyReferencedMemory, MiniDumpWithProcessThreadData,
                MiniDumpWithThreadInfo, MiniDumpWithUnloadedModules, MiniDumpWriteDump,
            },
            ProcessStatus::{K32GetProcessMemoryInfo, PROCESS_MEMORY_COUNTERS},
            SystemInformation::{GlobalMemoryStatusEx, MEMORYSTATUSEX, OSVERSIONINFOW},
            Threading::{GetCurrentProcess, GetCurrentProcessId, GetCurrentThreadId},
        },
        UI::{
            Input::KeyboardAndMouse::{GetLastInputInfo, IsWindowEnabled, LASTINPUTINFO},
            Shell::{FOLDERID_Downloads, KF_FLAG_DEFAULT, SHGetKnownFolderPath},
            WindowsAndMessaging::{
                EnumWindows, GW_OWNER, GWL_EXSTYLE, GetClassNameW, GetForegroundWindow, GetWindow,
                GetWindowLongPtrW, GetWindowRect, GetWindowThreadProcessId, IDYES,
                InternalGetWindowText, IsHungAppWindow, IsIconic, IsWindowVisible, MB_ICONERROR,
                MB_OK, MB_SETFOREGROUND, MB_TOPMOST, MB_YESNO, MessageBoxW, WS_EX_TOPMOST,
            },
        },
    };

    #[link(name = "ntdll")]
    unsafe extern "system" {
        fn RtlGetVersion(info: *mut OSVERSIONINFOW) -> i32;
    }

    fn wide(s: &str) -> Vec<u16> {
        s.encode_utf16().chain(std::iter::once(0)).collect()
    }

    pub(super) fn message_box(title: &str, body: &str, yes_no: bool) -> bool {
        let flags =
            MB_ICONERROR | MB_TOPMOST | MB_SETFOREGROUND | if yes_no { MB_YESNO } else { MB_OK };
        let (title, body) = (wide(title), wide(body));
        unsafe { MessageBoxW(std::ptr::null_mut(), body.as_ptr(), title.as_ptr(), flags) == IDYES }
    }

    pub(super) fn downloads() -> Option<PathBuf> {
        unsafe {
            let mut raw = std::ptr::null_mut();
            let hr = SHGetKnownFolderPath(
                &FOLDERID_Downloads,
                KF_FLAG_DEFAULT as _,
                std::ptr::null_mut(),
                &mut raw,
            );
            if raw.is_null() {
                return None;
            }
            let len = (0..).take_while(|&i| *raw.add(i) != 0).count();
            let path = std::ffi::OsString::from_wide(std::slice::from_raw_parts(raw, len));
            windows_sys::Win32::System::Com::CoTaskMemFree(raw as _);
            (hr >= 0)
                .then(|| PathBuf::from(path))
                .filter(|p| p.is_dir())
        }
    }

    pub(super) fn minidump(dump: Dump) -> Result<Option<Vec<u8>>> {
        let exception = match dump {
            Dump::None => return Ok(None),
            Dump::Here => None,
            Dump::Exception(pointers) => Some(pointers),
        };
        // Writing a dump of this process from the thread being described gives a
        // poor stack for that thread, so use a helper thread for live dumps.
        let file = tempfile::tempfile().map_err(|e| e.to_string())?;
        let handle = file.as_raw_handle() as usize;
        let calling_thread = unsafe { GetCurrentThreadId() };
        let write = move |pointers: Option<*const EXCEPTION_POINTERS>| -> bool {
            let info = pointers.map(|p| MINIDUMP_EXCEPTION_INFORMATION {
                ThreadId: calling_thread,
                ExceptionPointers: p as *mut _,
                ClientPointers: 0,
            });
            unsafe {
                MiniDumpWriteDump(
                    GetCurrentProcess(),
                    GetCurrentProcessId(),
                    handle as _,
                    MiniDumpWithThreadInfo
                        | MiniDumpWithUnloadedModules
                        | MiniDumpWithProcessThreadData
                        | MiniDumpWithIndirectlyReferencedMemory,
                    info.as_ref().map_or(std::ptr::null(), |i| i as *const _),
                    std::ptr::null(),
                    std::ptr::null(),
                ) != 0
            }
        };
        let ok = match exception {
            // The faulting thread already has its exception record; dump in place.
            Some(pointers) => write(Some(pointers)),
            None => std::thread::spawn(move || write(None))
                .join()
                .unwrap_or(false),
        };
        if !ok {
            return Err(std::io::Error::last_os_error().to_string());
        }
        use std::io::{Read, Seek};
        let mut file = file;
        let mut bytes = vec![];
        file.seek(std::io::SeekFrom::Start(0))
            .and_then(|_| file.read_to_end(&mut bytes))
            .map_err(|e| e.to_string())?;
        Ok(Some(bytes))
    }

    pub(super) unsafe extern "system" fn unhandled(info: *const EXCEPTION_POINTERS) -> i32 {
        if !FATAL.swap(true, Ordering::SeqCst) {
            let (code, address) = unsafe {
                let record = &*(*info).ExceptionRecord;
                (record.ExceptionCode as u32, record.ExceptionAddress)
            };
            let module = unsafe {
                windows_sys::Win32::System::LibraryLoader::GetModuleHandleW(std::ptr::null())
            };
            let reason = format!("Duck Workshop crashed (exception 0x{code:08X}).");
            let details = format!(
                "Exception 0x{code:08X} at {address:p}; Duck-Workshop.exe loaded at {module:p}"
            );
            note(&details);
            let saved = write("crash", &reason, &details, Dump::Exception(info));
            announce_crash(&reason, saved);
        }
        0 // EXCEPTION_CONTINUE_SEARCH: let Windows end the process as usual.
    }

    pub(super) fn minimized(hwnd: isize) -> bool {
        hwnd != 0 && unsafe { IsIconic(hwnd as HWND) != 0 }
    }

    pub(super) fn last_input_tick() -> u32 {
        let mut info = LASTINPUTINFO {
            cbSize: std::mem::size_of::<LASTINPUTINFO>() as u32,
            dwTime: 0,
        };
        unsafe { GetLastInputInfo(&mut info) };
        info.dwTime
    }

    struct Window {
        hwnd: HWND,
        title: String,
        class: String,
        visible: bool,
        enabled: bool,
        minimized: bool,
        hung: bool,
        topmost: bool,
        owner: HWND,
        rect: RECT,
    }

    fn windows() -> Vec<Window> {
        unsafe extern "system" fn each(hwnd: HWND, list: LPARAM) -> i32 {
            let list = unsafe { &mut *(list as *mut Vec<HWND>) };
            let mut pid = 0;
            unsafe { GetWindowThreadProcessId(hwnd, &mut pid) };
            if pid == unsafe { GetCurrentProcessId() } {
                list.push(hwnd);
            }
            1
        }
        let mut handles: Vec<HWND> = vec![];
        unsafe { EnumWindows(Some(each), &mut handles as *mut _ as LPARAM) };
        handles
            .into_iter()
            .map(|hwnd| unsafe {
                let mut title = [0u16; 256];
                let mut class = [0u16; 128];
                // GetWindowTextW would message our own (possibly frozen) threads.
                let t = InternalGetWindowText(hwnd, title.as_mut_ptr(), 256).max(0) as usize;
                let c = GetClassNameW(hwnd, class.as_mut_ptr(), 128).max(0) as usize;
                let mut rect = RECT {
                    left: 0,
                    top: 0,
                    right: 0,
                    bottom: 0,
                };
                GetWindowRect(hwnd, &mut rect);
                Window {
                    hwnd,
                    title: String::from_utf16_lossy(&title[..t]),
                    class: String::from_utf16_lossy(&class[..c]),
                    visible: IsWindowVisible(hwnd) != 0,
                    enabled: IsWindowEnabled(hwnd) != 0,
                    minimized: IsIconic(hwnd) != 0,
                    hung: IsHungAppWindow(hwnd) != 0,
                    topmost: GetWindowLongPtrW(hwnd, GWL_EXSTYLE) as u32 & WS_EX_TOPMOST != 0,
                    owner: GetWindow(hwnd, GW_OWNER),
                    rect,
                }
            })
            .collect()
    }

    /// Title of a visible window of this process that has stopped pumping
    /// messages (Windows' "Not Responding" test).
    pub(super) fn hung_window() -> Option<String> {
        windows()
            .into_iter()
            .find(|w| w.visible && w.hung)
            .map(|w| if w.title.is_empty() { w.class } else { w.title })
    }

    pub(super) fn window_lines() -> Vec<String> {
        let foreground = unsafe { GetForegroundWindow() };
        let main = MAIN_WINDOW.load(Ordering::Relaxed) as HWND;
        // EnumWindows lists top-level windows in z-order, top first.
        windows()
            .into_iter()
            .filter(|w| w.visible || !w.title.is_empty())
            .map(|w| {
                let mut flags = vec![];
                if w.hwnd == main {
                    flags.push("main");
                }
                if w.hwnd == foreground {
                    flags.push("foreground");
                }
                if !w.visible {
                    flags.push("hidden");
                }
                if !w.enabled {
                    flags.push("DISABLED");
                }
                if w.minimized {
                    flags.push("minimized");
                }
                if w.hung {
                    flags.push("NOT RESPONDING");
                }
                if w.topmost {
                    flags.push("always-on-top");
                }
                format!(
                    "{:?} '{}' class={} owner={:?} rect=({}, {}, {}, {}) {}",
                    w.hwnd,
                    w.title,
                    w.class,
                    w.owner,
                    w.rect.left,
                    w.rect.top,
                    w.rect.right,
                    w.rect.bottom,
                    flags.join(" ")
                )
            })
            .collect()
    }

    pub(super) fn system_lines() -> Vec<String> {
        let mut lines = vec![];
        unsafe {
            let mut version: OSVERSIONINFOW = std::mem::zeroed();
            version.dwOSVersionInfoSize = std::mem::size_of::<OSVERSIONINFOW>() as u32;
            if RtlGetVersion(&mut version) == 0 {
                lines.push(format!(
                    "Windows: {}.{}.{}",
                    version.dwMajorVersion, version.dwMinorVersion, version.dwBuildNumber
                ));
            }
            let mut memory: MEMORYSTATUSEX = std::mem::zeroed();
            memory.dwLength = std::mem::size_of::<MEMORYSTATUSEX>() as u32;
            if GlobalMemoryStatusEx(&mut memory) != 0 {
                lines.push(format!(
                    "Memory: {} MB available of {} MB",
                    memory.ullAvailPhys / 1_048_576,
                    memory.ullTotalPhys / 1_048_576
                ));
            }
            let mut counters: PROCESS_MEMORY_COUNTERS = std::mem::zeroed();
            counters.cb = std::mem::size_of::<PROCESS_MEMORY_COUNTERS>() as u32;
            if K32GetProcessMemoryInfo(GetCurrentProcess(), &mut counters, counters.cb) != 0 {
                lines.push(format!(
                    "App memory: {} MB in use, {} MB peak",
                    counters.WorkingSetSize / 1_048_576,
                    counters.PeakWorkingSetSize / 1_048_576
                ));
            }
        }
        lines
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The activity log is global; tests that fill or read it take turns.
    pub(super) static LOG_TESTS: Mutex<()> = Mutex::new(());

    #[test]
    fn timestamps_are_utc_calendar_dates() {
        assert_eq!(timestamp(UNIX_EPOCH), "1970-01-01 00:00:00");
        let leap = UNIX_EPOCH + Duration::from_secs(951_782_400 + 3_723);
        assert_eq!(timestamp(leap), "2000-02-29 01:02:03");
        let late = UNIX_EPOCH + Duration::from_secs(1_798_761_599);
        assert_eq!(timestamp(late), "2026-12-31 23:59:59");
    }

    #[test]
    fn activity_log_is_bounded_and_ordered() {
        let _turn = LOG_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        for i in 0..ACTIVITY_LINES + 25 {
            note(format!("bounded-test {i}"));
        }
        let log = activity();
        assert!(log.len() <= ACTIVITY_LINES);
        let ours: Vec<_> = log.iter().filter(|l| l.contains("bounded-test")).collect();
        assert!(
            ours.last()
                .unwrap()
                .ends_with(&format!("bounded-test {}", ACTIVITY_LINES + 24))
        );
    }

    #[test]
    fn report_lists_reason_details_and_activity() {
        let _turn = LOG_TESTS.lock().unwrap_or_else(|e| e.into_inner());
        note("report-test marker");
        let text = text_report("manual", "Testing", "detail line");
        assert!(text.contains("Kind: manual"));
        assert!(text.contains("Reason: Testing"));
        assert!(text.contains("detail line"));
        assert!(text.contains("report-test marker"));
    }
}

#[cfg(test)]
mod zip_tests {
    use super::*;
    use std::io::Read;

    #[test]
    fn report_zip_is_written_to_the_override_folder() {
        let folder = tempfile::tempdir().unwrap();
        // SAFETY: only this test reads the variable.
        unsafe { std::env::set_var("DUCK_WORKSHOP_REPORT_DIR", folder.path()) };
        let path = write("manual", "Zip test", "zip detail", Dump::Here).unwrap();
        unsafe { std::env::remove_var("DUCK_WORKSHOP_REPORT_DIR") };
        assert_eq!(path.parent().unwrap(), folder.path());
        let mut zip = zip::ZipArchive::new(std::fs::File::open(&path).unwrap()).unwrap();
        let mut report = String::new();
        zip.by_name("report.txt")
            .unwrap()
            .read_to_string(&mut report)
            .unwrap();
        assert!(report.contains("Reason: Zip test"));
        #[cfg(windows)]
        {
            let mut dump = vec![];
            zip.by_name("duck-workshop.dmp")
                .unwrap()
                .read_to_end(&mut dump)
                .unwrap();
            assert_eq!(&dump[..4], b"MDMP");
        }
    }
}
