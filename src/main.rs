//! mousebatt — tray battery monitor for Pulsar / VAXEE / Logitech wireless mice.
//! Zero-CPU design: blocked in GetMessage, woken by a coarse poll timer,
//! device-change broadcasts, or resume-from-sleep.
#![windows_subsystem = "windows"]
// False positive on x86_64-pc-windows-gnu: some clippy versions flag `thread_local!`
// initializers that are already `const`. Remove once a release has the fix for
// https://github.com/rust-lang/rust-clippy/issues/17566.
#![allow(clippy::missing_const_for_thread_local)]
#![warn(unsafe_op_in_unsafe_fn, clippy::undocumented_unsafe_blocks)]

#[cfg(not(test))]
mod hid;
// Tests swap the raw Win32 device access for a scripted fake.
#[cfg(test)]
#[path = "fake_hid.rs"]
mod hid;
mod icon;
mod protocol;
#[cfg(test)]
mod protocol_io_tests;

use std::cell::{Cell, RefCell};
use std::ffi::c_void;
use std::mem::{size_of, zeroed};
use std::ptr::{null, null_mut};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::Mutex;

use icon::{Hicon, IconStyle};
use protocol::{read_battery, set_polling, BatteryStatus, ReadResult, LAST_DEVICE};
use windows_sys::Win32::Foundation::{HWND, LPARAM, LRESULT, POINT, WPARAM};
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::Registry::{
    RegCloseKey, RegDeleteValueW, RegGetValueW, RegOpenKeyExW, RegSetKeyValueW, RegSetValueExW,
    HKEY, HKEY_CURRENT_USER, KEY_QUERY_VALUE, KEY_SET_VALUE, REG_DWORD, REG_SZ, RRF_RT_REG_DWORD,
    RRF_RT_REG_SZ,
};
use windows_sys::Win32::UI::HiDpi::{
    SetProcessDpiAwarenessContext, DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2,
};
use windows_sys::Win32::UI::Shell::{
    Shell_NotifyIconW, NIF_ICON, NIF_MESSAGE, NIF_TIP, NIM_ADD, NIM_DELETE, NIM_MODIFY,
    NOTIFYICONDATAW,
};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    AppendMenuW, CreatePopupMenu, CreateWindowExW, DefWindowProcW, DestroyMenu, DispatchMessageW,
    GetCursorPos, GetMessageW, KillTimer, MessageBoxW, PostMessageW, PostQuitMessage,
    RegisterClassW, RegisterWindowMessageW, SetForegroundWindow, SetTimer, TrackPopupMenu,
    TranslateMessage, CW_USEDEFAULT, MB_ICONINFORMATION, MB_OK, MB_SETFOREGROUND, MF_CHECKED,
    MF_GRAYED, MF_POPUP, MF_SEPARATOR, MF_STRING, MSG, TPM_NONOTIFY, TPM_RETURNCMD,
    TPM_RIGHTBUTTON, WM_APP, WM_CREATE, WM_DESTROY, WM_LBUTTONUP, WM_RBUTTONUP, WM_TIMER,
    WNDCLASSW, WS_OVERLAPPED,
};

const POLL_INTERVAL_MS: u32 = 4 * 60 * 1000; // user preference: every 3-5 minutes
const DEBOUNCE_MS: u32 = 2500; // one replug fires many WM_DEVICECHANGE broadcasts

const WMAPP_TRAY: u32 = WM_APP + 1;
const WMAPP_POLLDONE: u32 = WM_APP + 2;
const WMAPP_REDRAW: u32 = WM_APP + 3;
const TIMER_POLL: usize = 1;
const TIMER_DEBOUNCE: usize = 2;
const TIMER_THEME: usize = 3;
const MENU_REFRESH: usize = 1;
const MENU_AUTOSTART: usize = 2;
const MENU_EXIT: usize = 3;
const MENU_ABOUT: usize = 4;
/// Polling-rate items are `MENU_RATE_BASE + index into PollingInfo::rates`.
const MENU_RATE_BASE: usize = 100;
/// Icon-style items are `MENU_STYLE_BASE + index into IconStyle::ALL`.
const MENU_STYLE_BASE: usize = 200;

// Not re-exported cleanly by windows-sys; values are stable Win32 ABI.
const WM_DEVICECHANGE: u32 = 0x0219;
const DBT_DEVNODES_CHANGED: usize = 0x0007;
const WM_POWERBROADCAST: u32 = 0x0218;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;
const WM_SETTINGCHANGE: u32 = 0x001A;
const WM_DPICHANGED: u32 = 0x02E0;

static POLL_GATE: Mutex<PollGate> = Mutex::new(PollGate::new());
static TASKBAR_CREATED_MSG: AtomicU32 = AtomicU32::new(0);

// Main-thread UI state. `LAST_DEVICE` is the device behind `LAST_GOOD`.
thread_local! {
    /// Polling rate the user picked and the device whose menu it came from,
    /// applied by the next poll before it reads the battery. A poll already in
    /// flight may switch to another device, which must not get this rate.
    static REQUESTED_RATE: RefCell<Option<(u16, Option<Vec<u16>>)>> = const { RefCell::new(None) };
    static LAST_GOOD: RefCell<Option<BatteryStatus>> = const { RefCell::new(None) };
    static CUR_ICON: RefCell<Option<Hicon>> = const { RefCell::new(None) };
    /// What the icon last showed, to redraw it when a display setting changes.
    static LAST_VIEW: RefCell<Option<TrayView>> = const { RefCell::new(None) };
    /// The user's icon-style choice; loaded from the registry in `main`.
    static STYLE: Cell<IconStyle> = const { Cell::new(DEFAULT_STYLE) };
    /// Set while the About box is up. Its modal loop still dispatches tray
    /// clicks, so this keeps a second right-click from stacking another one.
    static ABOUT_OPEN: Cell<bool> = const { Cell::new(false) };
}

fn wide(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(std::iter::once(0)).collect()
}

fn main() {
    // DPI aware, so the icon is drawn at the tray's real pixel size rather than
    // at 96 DPI and blurred by Windows' upscaling on scaled displays.
    // SAFETY: no preconditions; called before any window exists.
    unsafe { SetProcessDpiAwarenessContext(DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2) };
    STYLE.with(|s| s.set(load_icon_style()));
    let class_name = wide("mousebatt_tray_wnd");
    // SAFETY: WNDCLASSW is plain data for which all-zero is valid; `class_name`
    // outlives the window (it lives until `main` returns), and the other
    // string temporaries live for the full statement that uses them.
    let hwnd = unsafe {
        let hinstance = GetModuleHandleW(null());
        let mut wc: WNDCLASSW = zeroed();
        wc.lpfnWndProc = Some(wndproc);
        wc.hInstance = hinstance;
        wc.lpszClassName = class_name.as_ptr();
        RegisterClassW(&wc);

        TASKBAR_CREATED_MSG.store(
            RegisterWindowMessageW(wide("TaskbarCreated").as_ptr()),
            Ordering::Relaxed,
        );

        // Hidden top-level window (message-only windows miss WM_DEVICECHANGE).
        CreateWindowExW(
            0,
            class_name.as_ptr(),
            wide("mousebatt").as_ptr(),
            WS_OVERLAPPED,
            CW_USEDEFAULT,
            CW_USEDEFAULT,
            0,
            0,
            null_mut(),
            null_mut(),
            hinstance,
            null(),
        )
    };
    if hwnd.is_null() {
        return;
    }

    // SAFETY: MSG is plain data for which all-zero is valid and `msg` outlives
    // every call that borrows it.
    unsafe {
        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, null_mut(), 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

/// Window procedure. Runs only on the main thread, invoked by DispatchMessageW.
unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_CREATE => {
            update_tray(
                hwnd,
                None,
                "…",
                icon::COLOR_STALE,
                "mousebatt — reading…",
                true,
            );
            // SAFETY: plain handle + id arguments; no callback pointer.
            unsafe { SetTimer(hwnd, TIMER_POLL, POLL_INTERVAL_MS, None) };
            start_poll(hwnd, IfBusy::Skip);
            0
        }
        WM_TIMER => {
            if wparam == TIMER_POLL {
                // Periodic heartbeat. This is what re-discovers a mouse that
                // slept (and woke) while the system stayed up: no
                // WM_DEVICECHANGE or power broadcast is sent for that, so
                // without this the tray would sit stale until a manual
                // refresh.
                start_poll(hwnd, IfBusy::Skip);
            } else if wparam == TIMER_DEBOUNCE {
                // SAFETY: plain handle + id arguments.
                unsafe { KillTimer(hwnd, TIMER_DEBOUNCE) };
                start_poll(hwnd, IfBusy::RunAgain);
            } else if wparam == TIMER_THEME {
                // SAFETY: plain handle + id arguments.
                unsafe { KillTimer(hwnd, TIMER_THEME) };
                redraw_worker(hwnd);
            }
            0
        }
        WM_DEVICECHANGE => {
            if wparam == DBT_DEVNODES_CHANGED {
                // SAFETY: plain handle + id arguments; no callback pointer.
                unsafe { SetTimer(hwnd, TIMER_DEBOUNCE, DEBOUNCE_MS, None) };
            }
            0
        }
        WM_POWERBROADCAST => {
            if wparam == PBT_APMRESUMEAUTOMATIC {
                // SAFETY: plain handle + id arguments; no callback pointer.
                unsafe { SetTimer(hwnd, TIMER_DEBOUNCE, 5000, None) };
            }
            0
        }
        WM_SETTINGCHANGE => {
            // Light/dark switch: re-read so the icon is redrawn in the matching palette.
            if lparam != 0 {
                let p = lparam as *const u16;
                // SAFETY: a non-null lparam of WM_SETTINGCHANGE is a
                // null-terminated wide string; `all` stops at the first
                // mismatch, so it never reads past the terminator.
                let theme = wide("ImmersiveColorSet")
                    .iter()
                    .enumerate()
                    .all(|(i, &c)| unsafe { *p.add(i) } == c);
                if theme {
                    // A fresh taskbar colour and a redraw of the last view are
                    // all a theme switch needs, so it gets its own path instead
                    // of a mouse poll (which would be dropped while one is in
                    // flight). This also stops every accent-colour broadcast
                    // from HID-polling the mouse.
                    // SAFETY: plain handle + id arguments; no callback pointer.
                    unsafe { SetTimer(hwnd, TIMER_THEME, 300, None) };
                }
            }
            0
        }
        WM_DPICHANGED => {
            // The tray's scale changed (a monitor's was, or the taskbar moved
            // to one with a different scale); render at the new size.
            redraw_worker(hwnd);
            0
        }
        WMAPP_POLLDONE => {
            // SAFETY: WMAPP_POLLDONE is only ever posted by `start_poll` with
            // `lparam` = a `Box<PollResult>` leaked via `Box::into_raw`; this is
            // the single place that reclaims it, so it is freed exactly once.
            let (result, device) = unsafe { *Box::from_raw(lparam as *mut PollResult) };
            on_poll_done(hwnd, result, device);
            0
        }
        WMAPP_REDRAW => {
            // Redrawn with the last reading, in the palette the worker just
            // read off the taskbar.
            redraw_tray(hwnd);
            0
        }
        WMAPP_TRAY => match (lparam & 0xffff) as u32 {
            WM_LBUTTONUP => {
                start_poll(hwnd, IfBusy::Skip);
                0
            }
            WM_RBUTTONUP => {
                show_menu(hwnd);
                0
            }
            _ => 0,
        },
        WM_DESTROY => {
            remove_tray(hwnd);
            // SAFETY: no preconditions.
            unsafe { PostQuitMessage(0) };
            0
        }
        _ => {
            if msg != 0 && msg == TASKBAR_CREATED_MSG.load(Ordering::Relaxed) {
                // Explorer restarted; re-add our icon.
                update_tray(
                    hwnd,
                    None,
                    "…",
                    icon::COLOR_STALE,
                    "mousebatt — reading…",
                    true,
                );
                start_poll(hwnd, IfBusy::Skip);
                return 0;
            }
            // SAFETY: forwarding the exact arguments we were called with.
            unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
        }
    }
}

/// What a poll thread posts back: the reading and its `LAST_DEVICE`.
type PollResult = (ReadResult, Option<Vec<u16>>);

fn start_poll(hwnd: HWND, if_busy: IfBusy) {
    if !POLL_GATE.lock().unwrap().request(if_busy) {
        return; // a poll is already in flight
    }
    let hwnd_addr = hwnd as usize;
    let requested = REQUESTED_RATE.take();
    let device = LAST_DEVICE.with_borrow(Clone::clone);
    std::thread::spawn(move || {
        if let Some((hz, target)) = requested {
            LAST_DEVICE.set(target);
            // Success shows up as the moved check mark after the re-read.
            set_polling(hz);
        }
        LAST_DEVICE.set(device);
        let result: PollResult = (read_battery(), LAST_DEVICE.take());
        let result = Box::into_raw(Box::new(result));
        // SAFETY: on success, ownership of `result` passes to the message queue
        // and `wndproc` reclaims it. PostMessageW only reads its arguments.
        let posted =
            unsafe { PostMessageW(hwnd_addr as HWND, WMAPP_POLLDONE, 0, result as LPARAM) };
        if posted == 0 {
            // SAFETY: the post failed (window gone), so nobody else has seen
            // the pointer; reclaiming it here frees it exactly once.
            drop(unsafe { Box::from_raw(result) });
            // `on_poll_done` will not run, so free the gate here or no later
            // poll could start.
            POLL_GATE.lock().unwrap().finish();
        }
        // The taskbar colour is refreshed only after the result is posted: a
        // screen read can stall (fullscreen transitions, the lock screen) and
        // must never gate the battery read, and a failed read can cost the
        // colour but not the poll. The icon just posted was drawn with the
        // previous colour, so redraw it if the colour moved.
        if icon::refresh_taskbar_color() {
            // SAFETY: WMAPP_REDRAW carries no payload and `wndproc` ignores
            // both parameters.
            unsafe { PostMessageW(hwnd_addr as HWND, WMAPP_REDRAW, 0, 0) };
        }
    });
}

/// Re-read the taskbar colour off-screen and redraw what the icon last
/// showed. `refresh_taskbar_color` goes through the screen DC, so it runs on
/// a worker, and the redraw is posted back to the UI thread.
fn redraw_worker(hwnd: HWND) {
    let hwnd_addr = hwnd as usize;
    std::thread::spawn(move || {
        icon::refresh_taskbar_color();
        // SAFETY: WMAPP_REDRAW carries no payload and `wndproc` ignores both
        // parameters.
        unsafe { PostMessageW(hwnd_addr as HWND, WMAPP_REDRAW, 0, 0) };
    });
}

fn on_poll_done(hwnd: HWND, result: ReadResult, device: Option<Vec<u16>>) {
    // Done here, not by the worker after its post: this could run first, and
    // the `start_poll` below would then be refused.
    let run_again = POLL_GATE.lock().unwrap().finish();
    let view = LAST_GOOD.with(|g| tray_view(&result, g.borrow().as_ref()));
    update_tray(hwnd, view.percent, &view.text, view.color, &view.tip, false);
    let listed = device.is_some();
    LAST_DEVICE.set(device);
    LAST_GOOD.with(|g| g.replace_with(|last| next_last_good(last.take(), result, listed)));
    // The mouse may have changed since this poll read it, or a rate picked
    // while it was in flight is still waiting.
    if run_again || REQUESTED_RATE.with_borrow(Option::is_some) {
        start_poll(hwnd, IfBusy::Skip);
    }
}

/// The reading to remember after a poll (pure; unit-tested). `listed` is whether
/// the device behind `last` still is; if not, a rate can't be written to it, so
/// the menu must stop offering its rates.
fn next_last_good(
    last: Option<BatteryStatus>,
    result: ReadResult,
    listed: bool,
) -> Option<BatteryStatus> {
    match result {
        ReadResult::Ok(s) => Some(s),
        // Forget the last reading so a different mouse plugged in later
        // can't be shown with this one's percentage.
        ReadResult::NoDevice => None,
        ReadResult::NoResponse(_) => last.map(|s| BatteryStatus {
            polling: s.polling.filter(|_| listed),
            ..s
        }),
    }
}

/// What to do with a poll request that arrives while a poll is in flight.
#[derive(Clone, Copy, PartialEq)]
enum IfBusy {
    /// Drop it: the result about to land is fresh enough.
    Skip,
    /// Poll once more afterwards: the poll in flight may have read the mouse
    /// before whatever prompted this request.
    RunAgain,
}

/// Allows one poll at a time (pure; unit-tested).
struct PollGate {
    in_flight: bool,
    run_again: bool,
}

impl PollGate {
    const fn new() -> Self {
        PollGate {
            in_flight: false,
            run_again: false,
        }
    }

    /// Returns whether the caller should start a poll now.
    fn request(&mut self, if_busy: IfBusy) -> bool {
        if self.in_flight {
            self.run_again |= if_busy == IfBusy::RunAgain;
            return false;
        }
        self.in_flight = true;
        true
    }

    /// The poll in flight is over. Returns whether to start another.
    fn finish(&mut self) -> bool {
        self.in_flight = false;
        std::mem::take(&mut self.run_again)
    }
}

/// What the tray should show for a poll result (pure; unit-tested).
#[derive(Clone)]
struct TrayView {
    /// The charge the icon's battery fill reflects; `None` for an empty
    /// battery (no reading yet, or no mouse).
    percent: Option<u8>,
    /// The digits drawn in the digit styles: the percentage, "…" while the
    /// first read is pending, or "?" with no reading. Not used by `GlyphOnly`.
    text: String,
    color: u32,
    tip: String,
}

fn tray_view(result: &ReadResult, last: Option<&BatteryStatus>) -> TrayView {
    match result {
        ReadResult::Ok(s) => {
            let color = if s.charging {
                icon::COLOR_CHARGING
            } else if s.percent <= 20 {
                icon::COLOR_LOW
            } else {
                icon::COLOR_NORMAL
            };
            let mut tip = format!("{} — {}%", s.product, s.percent);
            if s.charging {
                tip.push_str(" (charging)");
            }
            if let Some(mv) = s.voltage_mv {
                let cv = (u32::from(mv) + 5) / 10; // rounded to 0.01 V
                tip.push_str(&format!(" · {}.{:02} V", cv / 100, cv % 100));
            }
            if let Some(p) = s.polling {
                tip.push_str(&format!(" · {} Hz", p.hz));
            }
            TrayView {
                percent: Some(s.percent),
                text: s.percent.to_string(),
                color,
                tip,
            }
        }
        ReadResult::NoResponse(product) => match last {
            // Named after the device the percentage came from, which need not be
            // the one that was silent this time.
            Some(s) => TrayView {
                percent: Some(s.percent),
                text: s.percent.to_string(),
                color: icon::COLOR_STALE,
                tip: format!(
                    "{} — {}% (stale, mouse not responding)",
                    s.product, s.percent
                ),
            },
            None => TrayView {
                percent: None,
                text: "?".into(),
                color: icon::COLOR_STALE,
                tip: format!("{} — not responding (asleep?)", product),
            },
        },
        ReadResult::NoDevice => TrayView {
            percent: None,
            text: "?".into(),
            color: icon::COLOR_STALE,
            tip: "No supported mouse found".into(),
        },
    }
}

fn base_nid(hwnd: HWND) -> NOTIFYICONDATAW {
    // SAFETY: NOTIFYICONDATAW is plain data for which all-zero is valid.
    let mut nid: NOTIFYICONDATAW = unsafe { zeroed() };
    nid.cbSize = std::mem::size_of::<NOTIFYICONDATAW>() as u32;
    nid.hWnd = hwnd;
    nid.uID = 1;
    nid
}

fn update_tray(hwnd: HWND, percent: Option<u8>, text: &str, color: u32, tip: &str, add: bool) {
    let new_icon = icon::battery_icon(percent, text, color, STYLE.with(Cell::get));
    LAST_VIEW.with(|v| {
        *v.borrow_mut() = Some(TrayView {
            percent,
            text: text.into(),
            color,
            tip: tip.into(),
        })
    });
    let mut nid = base_nid(hwnd);
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WMAPP_TRAY;
    nid.hIcon = new_icon.raw();
    let wtip = wide(tip);
    let n = wtip.len().min(nid.szTip.len() - 1); // keep the trailing NUL
    nid.szTip[..n].copy_from_slice(&wtip[..n]);
    // If the icon was never successfully added (e.g. NIM_ADD failed while the
    // shell was busy at logon), NIM_MODIFY fails; fall back to NIM_ADD.
    // SAFETY: `nid` is fully initialised with cbSize set; the shell copies the
    // icon, so `new_icon` need only live for the call.
    unsafe {
        if add || Shell_NotifyIconW(NIM_MODIFY, &nid) == 0 {
            Shell_NotifyIconW(NIM_ADD, &nid);
        }
    }
    // Replacing drops (DestroyIcon) the previous icon.
    CUR_ICON.with(|c| *c.borrow_mut() = Some(new_icon));
}

/// Redraw the icon with what it last showed, e.g. after a display setting
/// changed, without waiting for the mouse.
fn redraw_tray(hwnd: HWND) {
    if let Some(v) = LAST_VIEW.with(|v| v.borrow().clone()) {
        update_tray(hwnd, v.percent, &v.text, v.color, &v.tip, false);
    }
}

fn remove_tray(hwnd: HWND) {
    let nid = base_nid(hwnd);
    // SAFETY: `nid` is fully initialised with cbSize set.
    unsafe { Shell_NotifyIconW(NIM_DELETE, &nid) };
}

fn show_menu(hwnd: HWND) {
    let autostart = autostart_enabled();
    let style = STYLE.with(Cell::get);
    let polling = LAST_GOOD.with(|g| g.borrow().as_ref().and_then(|s| s.polling));
    let device = LAST_DEVICE.with_borrow(Clone::clone);
    let about_open = ABOUT_OPEN.with(Cell::get);
    let mut pt = POINT { x: 0, y: 0 };
    // SAFETY: the menu (and the submenu it owns) is created and destroyed
    // within this block; every string temporary lives for the full statement
    // that passes it; `pt` is a valid out-pointer.
    let cmd = unsafe {
        let menu = CreatePopupMenu();
        AppendMenuW(menu, MF_STRING, MENU_REFRESH, wide("Refresh now").as_ptr());
        // Only shown once the mouse has reported a rate we can change; lists what
        // the current link (cable or dongle) can do.
        if let Some(p) = polling.filter(|p| !p.rates.is_empty()) {
            let sub = CreatePopupMenu();
            for (i, &hz) in p.rates.iter().enumerate() {
                if hz > p.max_hz {
                    break;
                }
                AppendMenuW(
                    sub,
                    MF_STRING | if hz == p.hz { MF_CHECKED } else { 0 },
                    MENU_RATE_BASE + i,
                    wide(&format!("{hz} Hz")).as_ptr(),
                );
            }
            // DestroyMenu(menu) below also destroys the attached submenu.
            AppendMenuW(menu, MF_POPUP, sub as usize, wide("Polling rate").as_ptr());
        }
        let icon_sub = CreatePopupMenu();
        for (i, s) in IconStyle::ALL.into_iter().enumerate() {
            AppendMenuW(
                icon_sub,
                MF_STRING | if s == style { MF_CHECKED } else { 0 },
                MENU_STYLE_BASE + i,
                wide(style_label(s)).as_ptr(),
            );
        }
        AppendMenuW(
            menu,
            MF_POPUP,
            icon_sub as usize,
            wide("Icon style").as_ptr(),
        );
        AppendMenuW(
            menu,
            MF_STRING | if autostart { MF_CHECKED } else { 0 },
            MENU_AUTOSTART,
            wide("Start with Windows").as_ptr(),
        );
        AppendMenuW(menu, MF_SEPARATOR, 0, null());
        AppendMenuW(
            menu,
            MF_STRING | if about_open { MF_GRAYED } else { 0 },
            MENU_ABOUT,
            wide("About mousebatt").as_ptr(),
        );
        AppendMenuW(menu, MF_STRING, MENU_EXIT, wide("Exit").as_ptr());

        GetCursorPos(&mut pt);
        SetForegroundWindow(hwnd); // required so the menu dismisses on outside click
        let cmd = TrackPopupMenu(
            menu,
            TPM_RIGHTBUTTON | TPM_RETURNCMD | TPM_NONOTIFY,
            pt.x,
            pt.y,
            0,
            hwnd,
            null(),
        );
        DestroyMenu(menu);
        cmd
    };
    match cmd as usize {
        MENU_REFRESH => start_poll(hwnd, IfBusy::Skip),
        MENU_AUTOSTART => set_autostart(!autostart),
        MENU_ABOUT => show_about(hwnd),
        MENU_EXIT => {
            remove_tray(hwnd);
            // SAFETY: no preconditions.
            unsafe { PostQuitMessage(0) };
        }
        id => {
            if let Some(&s) = id
                .checked_sub(MENU_STYLE_BASE)
                .and_then(|i| IconStyle::ALL.get(i))
            {
                STYLE.with(|c| c.set(s));
                save_icon_style(s);
                redraw_tray(hwnd);
            } else if let Some(&hz) = id
                .checked_sub(MENU_RATE_BASE)
                .and_then(|i| polling?.rates.get(i))
            {
                REQUESTED_RATE.set(Some((hz, device)));
                start_poll(hwnd, IfBusy::Skip);
            }
        }
    }
}

fn about_text() -> String {
    format!(
        "mousebatt {}\n{}\n\n{}\n\n{} License",
        env!("CARGO_PKG_VERSION"),
        env!("CARGO_PKG_DESCRIPTION"),
        env!("CARGO_PKG_REPOSITORY"),
        env!("CARGO_PKG_LICENSE"),
    )
}

fn show_about(hwnd: HWND) {
    if ABOUT_OPEN.with(|o| o.replace(true)) {
        return;
    }
    // SAFETY: both string temporaries live for the full call.
    unsafe {
        MessageBoxW(
            hwnd,
            wide(&about_text()).as_ptr(),
            wide("About mousebatt").as_ptr(),
            MB_OK | MB_ICONINFORMATION | MB_SETFOREGROUND,
        );
    }
    ABOUT_OPEN.with(|o| o.set(false));
}

fn style_label(s: IconStyle) -> &'static str {
    match s {
        IconStyle::Digits => "Digits",
        IconStyle::DigitsGlyphAbove => "Digits + battery above",
        IconStyle::DigitsGlyphBelow => "Digits + battery below",
        IconStyle::GlyphOnly => "Battery only",
    }
}

const SETTINGS_KEY: &str = "Software\\mousebatt";
const STYLE_VALUE: &str = "IconStyle";
/// Used until the user picks another from the menu: the plain number, as
/// before the glyph existed.
const DEFAULT_STYLE: IconStyle = IconStyle::Digits;

/// The REG_DWORD stored for an icon-style choice.
fn style_to_dword(s: IconStyle) -> u32 {
    match s {
        IconStyle::Digits => 0,
        IconStyle::DigitsGlyphAbove => 1,
        IconStyle::DigitsGlyphBelow => 2,
        IconStyle::GlyphOnly => 3,
    }
}

fn style_from_dword(value: u32) -> Option<IconStyle> {
    IconStyle::ALL
        .into_iter()
        .find(|&s| style_to_dword(s) == value)
}

/// Read a REG_DWORD value, `None` if absent or not a DWORD.
fn read_dword(value: &str) -> Option<u32> {
    let mut data: u32 = 0;
    let mut size = size_of::<u32>() as u32;
    // SAFETY: the name temporaries live for the full statement, and
    // `data`/`size` describe a writable 4-byte buffer for a REG_DWORD.
    let rc = unsafe {
        RegGetValueW(
            HKEY_CURRENT_USER,
            wide(SETTINGS_KEY).as_ptr(),
            wide(value).as_ptr(),
            RRF_RT_REG_DWORD,
            null_mut(),
            &mut data as *mut u32 as *mut c_void,
            &mut size,
        )
    };
    (rc == 0).then_some(data)
}

/// The saved icon-style choice, or the default if none (or an unknown one)
/// is stored.
fn load_icon_style() -> IconStyle {
    read_dword(STYLE_VALUE)
        .and_then(style_from_dword)
        .unwrap_or(DEFAULT_STYLE)
}

fn save_icon_style(s: IconStyle) {
    let data = style_to_dword(s);
    // SAFETY: the name temporaries live for the full statement, and `data` is
    // a 4-byte REG_DWORD that is copied. The key is created if missing.
    unsafe {
        RegSetKeyValueW(
            HKEY_CURRENT_USER,
            wide(SETTINGS_KEY).as_ptr(),
            wide(STYLE_VALUE).as_ptr(),
            REG_DWORD,
            &data as *const u32 as *const c_void,
            size_of::<u32>() as u32,
        );
    }
}

const RUN_KEY: &str = "Software\\Microsoft\\Windows\\CurrentVersion\\Run";
const RUN_VALUE: &str = "MouseBatt";

/// Open registry key, closed on drop.
struct RegKey(HKEY);

impl RegKey {
    fn open_run(access: u32) -> Option<RegKey> {
        let mut key = null_mut();
        // SAFETY: the path temporary lives for the full statement; `key` is a
        // valid out-pointer, and is only wrapped if the open succeeded.
        let rc = unsafe {
            RegOpenKeyExW(
                HKEY_CURRENT_USER,
                wide(RUN_KEY).as_ptr(),
                0,
                access,
                &mut key,
            )
        };
        (rc == 0).then_some(RegKey(key))
    }
}

impl Drop for RegKey {
    fn drop(&mut self) {
        // SAFETY: `self.0` came from a successful RegOpenKeyExW and is closed
        // exactly once.
        unsafe { RegCloseKey(self.0) };
    }
}

/// The Run-key command line that launches this exe.
fn autostart_command() -> Option<String> {
    std::env::current_exe()
        .ok()
        .map(|exe| format!("\"{}\"", exe.display()))
}

/// Whether a stored Run-key command launches `command`. Quotes are optional
/// and paths are case-insensitive on Windows.
fn is_same_command(stored: &str, command: &str) -> bool {
    let norm = |s: &str| s.trim().trim_matches('"').to_lowercase();
    norm(stored) == norm(command)
}

/// Ticked only when the Run value launches *this* exe. An entry left behind
/// by a copy elsewhere (moved or rebuilt in another folder) reads as off, so
/// one click rewrites it to the current path.
fn autostart_enabled() -> bool {
    let Some(command) = autostart_command() else {
        return false;
    };
    let Some(key) = RegKey::open_run(KEY_QUERY_VALUE) else {
        return false;
    };
    let mut buf = [0u16; 1024];
    let mut size = size_of_val(&buf) as u32;
    // SAFETY: the name temporary lives for the full statement, and
    // `buf`/`size` describe a writable buffer of `size` bytes. RRF_RT_REG_SZ
    // NUL-terminates the result; an over-long value fails rather than
    // truncating.
    let rc = unsafe {
        RegGetValueW(
            key.0,
            null(),
            wide(RUN_VALUE).as_ptr(),
            RRF_RT_REG_SZ,
            null_mut(),
            buf.as_mut_ptr() as *mut c_void,
            &mut size,
        )
    };
    if rc != 0 {
        return false;
    }
    let len = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    is_same_command(&String::from_utf16_lossy(&buf[..len]), &command)
}

fn set_autostart(enable: bool) {
    let Some(key) = RegKey::open_run(KEY_SET_VALUE) else {
        return;
    };
    if enable {
        if let Some(command) = autostart_command() {
            let value = wide(&command);
            // SAFETY: `value` is a NUL-terminated wide string and the byte
            // length passed (u16 count * 2) covers it including the terminator,
            // as REG_SZ requires.
            unsafe {
                RegSetValueExW(
                    key.0,
                    wide(RUN_VALUE).as_ptr(),
                    0,
                    REG_SZ,
                    value.as_ptr() as *const u8,
                    (value.len() * 2) as u32,
                );
            }
        }
    } else {
        // SAFETY: the name temporary lives for the full statement.
        unsafe { RegDeleteValueW(key.0, wide(RUN_VALUE).as_ptr()) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn about_text_has_version_and_repo() {
        let t = about_text();
        assert!(t.starts_with(&format!("mousebatt {}\n", env!("CARGO_PKG_VERSION"))));
        assert!(t.contains("https://github.com/ryanlewis/mousebatt"));
    }

    #[test]
    fn wide_is_nul_terminated_utf16() {
        assert_eq!(wide("a…"), [0x61, 0x2026, 0]);
    }

    fn reading(percent: u8, charging: bool, mv: Option<u16>) -> BatteryStatus {
        BatteryStatus {
            percent,
            charging,
            voltage_mv: mv,
            product: "X3".into(),
            polling: None,
        }
    }

    fn status(percent: u8, charging: bool, mv: Option<u16>) -> ReadResult {
        ReadResult::Ok(reading(percent, charging, mv))
    }

    #[test]
    fn ok_tip_includes_polling_rate() {
        let mut r = status(85, false, Some(3912));
        if let ReadResult::Ok(s) = &mut r {
            s.polling = Some(protocol::PollingInfo {
                hz: 4000,
                max_hz: 8000,
                rates: &protocol::PULSAR_RATES,
            });
        }
        assert_eq!(tray_view(&r, None).tip, "X3 — 85% · 3.91 V · 4000 Hz");
    }

    #[test]
    fn poll_gate_runs_one_poll_at_a_time() {
        let mut g = PollGate::new();
        assert!(g.request(IfBusy::Skip));
        assert!(!g.request(IfBusy::Skip));
        assert!(!g.finish(), "a skipped request is not re-run");
        assert!(g.request(IfBusy::RunAgain), "free again once finished");
        assert!(!g.finish(), "a request that started a poll is not re-run");
    }

    #[test]
    fn poll_gate_reruns_once_for_requests_made_during_a_poll() {
        let mut g = PollGate::new();
        assert!(g.request(IfBusy::Skip));
        assert!(!g.request(IfBusy::RunAgain));
        assert!(!g.request(IfBusy::RunAgain));
        assert!(!g.request(IfBusy::Skip), "must not cancel the re-run");
        assert!(g.finish());
        assert!(g.request(IfBusy::Skip));
        assert!(!g.finish(), "the re-run must not repeat itself");
    }

    #[test]
    fn autostart_matches_same_exe() {
        let cmd = r#""C:\dev\mousebatt\target\release\mousebatt.exe""#;
        assert!(is_same_command(cmd, cmd));
        assert!(is_same_command(
            r"c:\DEV\mousebatt\target\release\MOUSEBATT.exe",
            cmd
        ));
    }

    #[test]
    fn autostart_rejects_other_location() {
        assert!(!is_same_command(
            r#""D:\dev\mousebatt\target\release\mousebatt.exe""#,
            r#""C:\dev\mousebatt\target\release\mousebatt.exe""#
        ));
    }

    #[test]
    fn ok_normal_with_voltage() {
        let v = tray_view(&status(85, false, Some(3912)), None);
        assert_eq!(v.text, "85");
        assert_eq!(v.color, icon::COLOR_NORMAL);
        assert_eq!(v.tip, "X3 — 85% · 3.91 V");
    }

    #[test]
    fn voltage_is_rounded_to_two_decimals() {
        for mv in 0..=u16::MAX {
            // Halves always round up, which `{:.2}` on an f32 does not do.
            let near = u32::from(mv) + u32::from(mv % 10 == 5);
            let volts = format!("{:.2}", near as f32 / 1000.0);
            let tip = tray_view(&status(85, false, Some(mv)), None).tip;
            assert_eq!(tip, format!("X3 — 85% · {volts} V"), "{mv} mV");
        }
    }

    #[test]
    fn ok_low_threshold_is_inclusive() {
        assert_eq!(
            tray_view(&status(20, false, None), None).color,
            icon::COLOR_LOW
        );
        assert_eq!(
            tray_view(&status(21, false, None), None).color,
            icon::COLOR_NORMAL
        );
    }

    #[test]
    fn ok_charging_overrides_low() {
        let v = tray_view(&status(5, true, None), None);
        assert_eq!(v.color, icon::COLOR_CHARGING);
        assert_eq!(v.tip, "X3 — 5% (charging)");
    }

    #[test]
    fn no_response_shows_stale_last_value() {
        // Another device's name must not end up next to the X3's percentage.
        let silent = ReadResult::NoResponse("8K Dongle".into());
        let v = tray_view(&silent, Some(&reading(60, false, None)));
        assert_eq!(v.text, "60");
        assert_eq!(v.color, icon::COLOR_STALE);
        assert_eq!(v.tip, "X3 — 60% (stale, mouse not responding)");
    }

    #[test]
    fn silent_poll_keeps_the_percentage_and_the_rates_only_while_listed() {
        let last = || {
            let polling = Some(protocol::PollingInfo {
                hz: 1000,
                max_hz: 1000,
                rates: &protocol::PULSAR_RATES,
            });
            Some(BatteryStatus {
                polling,
                ..reading(60, false, None)
            })
        };
        let after = |result, listed| next_last_good(last(), result, listed);
        let silent = || ReadResult::NoResponse("8K Dongle".into());

        let kept = after(silent(), true).unwrap();
        assert_eq!((kept.percent, kept.polling.is_some()), (60, true));
        // Its rates could no longer be written to it.
        let gone = after(silent(), false).unwrap();
        assert_eq!((gone.percent, gone.polling), (60, None));

        assert_eq!(after(status(85, false, None), false).unwrap().percent, 85);
        assert!(after(ReadResult::NoDevice, false).is_none());
    }

    #[test]
    fn no_response_without_history() {
        let v = tray_view(&ReadResult::NoResponse("X3".into()), None);
        assert_eq!(v.text, "?");
        assert_eq!(v.tip, "X3 — not responding (asleep?)");
    }

    #[test]
    fn style_setting_round_trips_and_ignores_unknown_values() {
        for s in IconStyle::ALL {
            assert_eq!(style_from_dword(style_to_dword(s)), Some(s));
        }
        let stored: Vec<u32> = IconStyle::ALL.into_iter().map(style_to_dword).collect();
        assert_eq!(stored, [0, 1, 2, 3], "stored values must stay stable");
        assert_eq!(style_from_dword(4), None);
        assert_eq!(style_from_dword(0xFFFF_FFFF), None);
    }

    #[test]
    fn tray_view_percent_tracks_result() {
        assert_eq!(tray_view(&status(85, false, None), None).percent, Some(85));
        assert_eq!(
            tray_view(
                &ReadResult::NoResponse("X3".into()),
                Some(&reading(60, false, None))
            )
            .percent,
            Some(60)
        );
        assert_eq!(
            tray_view(&ReadResult::NoResponse("X3".into()), None).percent,
            None
        );
        assert_eq!(
            tray_view(&ReadResult::NoDevice, Some(&reading(60, false, None))).percent,
            None
        );
    }

    #[test]
    fn no_device() {
        let v = tray_view(&ReadResult::NoDevice, Some(&reading(60, false, None)));
        assert_eq!(v.text, "?");
        assert_eq!(v.color, icon::COLOR_STALE);
        assert_eq!(v.tip, "No supported mouse found");
    }
}
