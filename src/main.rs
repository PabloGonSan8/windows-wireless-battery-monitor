#![windows_subsystem = "windows"]

use std::cell::{Cell, RefCell};
use std::time::{Duration, Instant};
use windows::core::{w, Interface, RuntimeType, HSTRING, IInspectable, PCWSTR, PWSTR};
use windows::Devices::Bluetooth::GenericAttributeProfile::{
    GattCharacteristicUuids, GattCommunicationStatus, GattServiceUuids,
};
use windows::Devices::Bluetooth::{BluetoothCacheMode, BluetoothConnectionStatus, BluetoothDevice, BluetoothLEDevice};
use windows::Devices::Enumeration::Pnp::{PnpObject, PnpObjectType};
use windows::Devices::Enumeration::DeviceInformation;
use windows_collections::IIterable;
use windows_future::{AsyncStatus, IAsyncOperation};
use windows::Foundation::{IPropertyValue, PropertyType};
use windows::Storage::Streams::DataReader;
use windows::Win32::Foundation::*;
use windows::Win32::Graphics::Gdi::*;
use windows::Win32::Globalization::GetUserDefaultUILanguage;
use windows::Win32::System::Com::CoIncrementMTAUsage;
use windows::Win32::System::Console::{AttachConsole, ATTACH_PARENT_PROCESS};
use windows::Win32::System::LibraryLoader::GetModuleHandleW;
use windows::Win32::System::Threading::CreateMutexW;
use windows::Win32::UI::Controls::*;
use windows::Win32::UI::HiDpi::GetDpiForWindow;
use windows::Win32::UI::Input::KeyboardAndMouse::{GetCapture, ReleaseCapture, SetCapture};
use windows::Win32::UI::Shell::*;
use windows::Win32::UI::WindowsAndMessaging::*;
use windows_registry::CURRENT_USER;

struct Battery {
    name: String,
    level: i32,
    glyph: char,
    classic: bool,
}

// ---------------------------------------------------------------- Bluetooth

// DEVPKEY_Bluetooth_Battery: set by Windows for classic BT headsets (Hands-Free profile).
const BATTERY_KEY: &str = "{104EA319-6EE2-4701-BD47-8DDBF425BBE5} 2";
const HEADPHONES: char = '\u{E7F6}';
const MOUSE: char = '\u{E962}';
const KEYBOARD: char = '\u{E765}';
const GAMEPAD: char = '\u{E7FC}';
const BLUETOOTH: char = '\u{E702}';

/// How long one refresh may take before it must report whatever it could read.
/// Polls happen every 30 s, so a slower refresh would pile up behind the `refreshing` guard.
const REFRESH_BUDGET: Duration = Duration::from_secs(20);

/// Waits for a WinRT async operation until `deadline`, then cancels it and gives up.
/// `join()` blocks forever when the operation never completes (e.g. a GATT read racing a
/// disconnection, or an enumeration while the Bluetooth stack is tearing a link down), which
/// used to leave `refreshing` set for good and freeze the overlay on the last percentage.
fn wait<T: RuntimeType>(op: windows::core::Result<IAsyncOperation<T>>, deadline: Instant) -> Option<T> {
    let op = op.ok()?;
    loop {
        match op.Status().ok()? {
            AsyncStatus::Completed => return op.GetResults().ok(),
            AsyncStatus::Started => {}
            _ => return None,
        }
        if Instant::now() >= deadline {
            let _ = op.Cancel();
            return None;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
}

/// Keeps a reading only if the device was connected both before and after it was taken.
/// Windows keeps the last battery value of a paired device that is off (PnP still reports it
/// once the link is gone), so a value read across a disconnection must not be shown.
fn if_still_connected<T>(
    before: Option<BluetoothConnectionStatus>,
    value: Option<T>,
    after: Option<BluetoothConnectionStatus>,
) -> Option<T> {
    let up = Some(BluetoothConnectionStatus::Connected);
    if before == up && after == up { value } else { None }
}

fn read_all(deadline: Instant) -> Vec<Battery> {
    let mut r = Vec::new();
    let _ = read_classic(&mut r, deadline);
    let _ = read_low_energy(&mut r, deadline);
    dedup(&mut r);
    r
}

/// Dual-mode devices show up twice (Classic + LE): keep the Classic entry (pushed first; stable sort keeps
/// insertion order for equal names). Identical devices on the same protocol (two controllers) both stay.
fn dedup(r: &mut Vec<Battery>) {
    r.sort_by(|a, b| a.name.cmp(&b.name));
    r.dedup_by(|a, b| a.name == b.name && a.classic != b.classic);
}

fn props(names: &[&str]) -> IIterable<HSTRING> {
    names.iter().map(|s| HSTRING::from(*s)).collect::<Vec<_>>().into()
}

fn num(v: &IInspectable) -> Option<i64> {
    let p: IPropertyValue = v.cast().ok()?;
    Some(match p.Type().ok()? {
        PropertyType::UInt8 => p.GetUInt8().ok()? as i64,
        PropertyType::Int16 => p.GetInt16().ok()? as i64,
        PropertyType::UInt16 => p.GetUInt16().ok()? as i64,
        PropertyType::Int32 => p.GetInt32().ok()? as i64,
        PropertyType::UInt32 => p.GetUInt32().ok()? as i64,
        _ => return None,
    })
}

fn read_classic(out: &mut Vec<Battery>, deadline: Instant) -> windows::core::Result<()> {
    const ADDR: &str = "System.Devices.Aep.DeviceAddress";
    let sel = BluetoothDevice::GetDeviceSelectorFromConnectionStatus(BluetoothConnectionStatus::Connected)?;
    let connected = DeviceInformation::FindAllAsyncAqsFilterAndAdditionalProperties(&sel, &props(&[ADDR]))?;
    // The "Connected" selector also matches devices whose AEP `IssueInquiry` flag is off, i.e.
    // paired devices that are not connected, so each candidate is confirmed below against its
    // live `ConnectionStatus` as well. No answer in time means we could not confirm anything.
    let Some(connected) = wait(Ok(connected), deadline) else { return Ok(()) };
    if connected.Size()? == 0 {
        return Ok(());
    }
    let key = HSTRING::from(BATTERY_KEY);
    let Some(nodes) = wait(PnpObject::FindAllAsync(PnpObjectType::Device, &props(&[BATTERY_KEY])), deadline)
    else { return Ok(()) };
    for dev in connected {
        let Ok(mac) = dev.Properties()?.Lookup(&HSTRING::from(ADDR)).and_then(|v| v.cast::<IPropertyValue>()?.GetString())
        else { continue };
        let mac = mac.to_string().replace(':', "").to_uppercase();
        if mac.is_empty() {
            continue;
        }
        // PnP keeps the last battery level of a paired device that is switched off; confirm the
        // link is up around the lookup so a disconnected headset stops being reported.
        let Ok(id) = dev.Id() else { continue };
        let Some(device) = wait(BluetoothDevice::FromIdAsync(&id), deadline) else { continue };
        let before = device.ConnectionStatus().ok();
        if before != Some(BluetoothConnectionStatus::Connected) {
            continue;
        }
        let level = (&nodes).into_iter().find_map(|n| {
            if !n.Id().ok()?.to_string().to_uppercase().contains(&mac) {
                return None;
            }
            num(&n.Properties().ok()?.Lookup(&key).ok()?)
        });
        let Some(level) = if_still_connected(before, level, device.ConnectionStatus().ok()) else { continue };
        let name = dev.Name()?.to_string();
        // Battery via Hands-Free profile => almost always audio.
        let glyph = glyph_from_name(&name).unwrap_or(HEADPHONES);
        out.push(Battery { name, level: level as i32, glyph, classic: true });
    }
    Ok(())
}

fn read_low_energy(out: &mut Vec<Battery>, deadline: Instant) -> windows::core::Result<()> {
    const CAT: &str = "System.Devices.Aep.Bluetooth.Le.Appearance.Category";
    const SUB: &str = "System.Devices.Aep.Bluetooth.Le.Appearance.Subcategory";
    let sel = BluetoothLEDevice::GetDeviceSelectorFromConnectionStatus(BluetoothConnectionStatus::Connected)?;
    let connected = DeviceInformation::FindAllAsyncAqsFilterAndAdditionalProperties(&sel, &props(&[CAT, SUB]))?;
    let Some(connected) = wait(Ok(connected), deadline) else { return Ok(()) };
    for info in connected {
        let Some(level) = read_le_level(&info.Id()?, deadline) else { continue };
        let name = info.Name()?.to_string();
        let appearance = || -> Option<char> {
            let p = info.Properties().ok()?;
            if num(&p.Lookup(&HSTRING::from(CAT)).ok()?)? != 0x0F {
                return None; // 0x0F = HID
            }
            match p.Lookup(&HSTRING::from(SUB)).ok().and_then(|v| num(&v)).unwrap_or(0) {
                1 => Some(KEYBOARD),
                2 => Some(MOUSE),
                4 => Some(GAMEPAD),
                _ => None,
            }
        };
        let glyph = glyph_from_name(&name).or_else(appearance).unwrap_or(BLUETOOTH);
        out.push(Battery { name, level, glyph, classic: false });
    }
    Ok(())
}

fn read_le_level(id: &HSTRING, deadline: Instant) -> Option<i32> {
    let dev = wait(BluetoothLEDevice::FromIdAsync(id), deadline)?;
    // The device can disconnect after the connected-device query in `read_low_energy`.
    // Opening a BluetoothLEDevice handle may also race with that transition, so do not
    // report a battery level unless the device is still connected around the GATT read.
    let before = dev.ConnectionStatus().ok();
    if before != Some(BluetoothConnectionStatus::Connected) {
        let _ = dev.Close();
        return None;
    }
    let level = (|| {
        let svcs = wait(
            dev.GetGattServicesForUuidWithCacheModeAsync(GattServiceUuids::Battery().ok()?, BluetoothCacheMode::Uncached),
            deadline,
        )?;
        if svcs.Status().ok()? != GattCommunicationStatus::Success {
            return None;
        }
        let mut level = None;
        for svc in svcs.Services().ok()? {
            if level.is_none() {
                level = (|| {
                    let chars = wait(
                        svc.GetCharacteristicsForUuidWithCacheModeAsync(
                            GattCharacteristicUuids::BatteryLevel().ok()?, BluetoothCacheMode::Uncached),
                        deadline,
                    )?;
                    if chars.Status().ok()? != GattCommunicationStatus::Success {
                        return None;
                    }
                    let c = chars.Characteristics().ok()?.GetAt(0).ok()?;
                    let read = wait(c.ReadValueWithCacheModeAsync(BluetoothCacheMode::Uncached), deadline)?;
                    if read.Status().ok()? != GattCommunicationStatus::Success {
                        return None;
                    }
                    let buf = read.Value().ok()?;
                    if buf.Length().ok()? == 0 {
                        return None;
                    }
                    Some(DataReader::FromBuffer(&buf).ok()?.ReadByte().ok()? as i32)
                })();
            }
            let _ = svc.Close();
        }
        level
    })();
    let level = if_still_connected(before, level, dev.ConnectionStatus().ok());
    let _ = dev.Close(); // release the BLE connection handle
    level
}

fn glyph_from_name(name: &str) -> Option<char> {
    let n = name.to_lowercase();
    let has = |k: &[&str]| k.iter().any(|k| n.contains(k));
    if has(&["mouse", "ratón", "raton", "mx master", "mx anywhere", "pebble"]) { return Some(MOUSE) }
    if has(&["keyboard", "teclado", "keys"]) { return Some(KEYBOARD) }
    if has(&["controller", "xbox", "gamepad", "dualsense", "dualshock", "joy-con"]) { return Some(GAMEPAD) }
    if has(&["bud", "pod", "phone", "wh-", "wf-", "head", "ear", "auricular"]) { return Some(HEADPHONES) }
    None
}

// ---------------------------------------------------------------- UI

const REG_PATH: &str = r"Software\WirelessBatteryMonitor";
const RUN_PATH: &str = r"Software\Microsoft\Windows\CurrentVersion\Run";
const APP_NAME: &str = "WirelessBatteryMonitor";
const LOW_BATTERY: i32 = 20; // default threshold
const THRESHOLDS: [i32; 5] = [10, 15, 20, 25, 30];
const WM_RESULTS: u32 = WM_APP + 1;
const WM_TRAY: u32 = WM_APP + 2;
const TIMER_POLL: usize = 1;
const TIMER_WATCHDOG: usize = 2;
const CMD_REFRESH: usize = 1;
const CMD_STARTUP: usize = 2;
const CMD_EXIT: usize = 3;
const CMD_NOTIFY: usize = 4;
const CMD_THRESHOLD: usize = 100; // + percent
const CMD_DEVICE: usize = 1000; // + index into menu_names()

struct App {
    host: HWND, // hidden top-level: timers, tray icon, menu owner
    overlay: HWND,
    tip: HWND,
    taskbar: HWND,
    mutex: HANDLE,
    height: i32,
    dpi: i32, // taskbar DPI at startup; fonts, height and gap are sized for it
    icon_font: HFONT,
    text_font: HFONT,
    fg: Cell<COLORREF>,
    bg: Cell<COLORREF>,
    gap: Cell<i32>, // px between overlay's right edge and tray's left edge; tray grows -> we follow
    drag_x: Cell<i32>,
    refreshing: Cell<Option<Instant>>, // when the in-flight refresh started
    items: RefCell<Vec<Battery>>,
    warned: RefCell<Vec<String>>, // devices already notified as low
    threshold: Cell<i32>,         // low-battery level, %
    notify: Cell<bool>,           // show low-battery notifications
    hidden: RefCell<Vec<String>>, // device names hidden from the overlay
}

fn shown(a: &App, b: &Battery) -> bool { !a.hidden.borrow().contains(&b.name) }

/// Devices listed in the menu: connected ones plus hidden ones (so a hidden, disconnected device can be unhidden).
fn menu_names(items: &[Battery], hidden: &[String]) -> Vec<String> {
    let mut n: Vec<String> = items.iter().map(|b| b.name.clone()).chain(hidden.iter().cloned()).collect();
    n.sort();
    n.dedup();
    n
}

fn save_settings(a: &App) {
    let Ok(k) = CURRENT_USER.create(REG_PATH) else { return };
    let _ = k.set_u32("Threshold", a.threshold.get() as u32);
    let _ = k.set_u32("Notify", a.notify.get() as u32);
    let hidden = a.hidden.borrow();
    let _ = if hidden.is_empty() { k.remove_value("Hidden") }
        else { k.set_multi_string("Hidden", &hidden.iter().map(String::as_str).collect::<Vec<_>>()) };
}

thread_local! { static APP: Cell<Option<&'static App>> = const { Cell::new(None) }; }
fn app() -> Option<&'static App> { APP.with(|a| a.get()) }

const fn rgb(r: u8, g: u8, b: u8) -> COLORREF { COLORREF(r as u32 | (g as u32) << 8 | (b as u32) << 16) }
fn wide(s: &str) -> Vec<u16> { s.encode_utf16().collect() }
/// Copies `s` into a fixed Win32 buffer, always leaving room for the terminating null.
fn copy_wide(dst: &mut [u16], s: &str) {
    let n = dst.len() - 1;
    for (d, s) in dst[..n].iter_mut().zip(s.encode_utf16()) { *d = s; }
}

// ponytail: two UI languages picked from the Windows display language. Move to a table when a third arrives.
fn tr(en: &'static str, es: &'static str) -> &'static str {
    if unsafe { GetUserDefaultUILanguage() } & 0x3FF == 0x0A { es } else { en } // 0x0A = LANG_SPANISH
}

/// (text color, background/color-key) for the current Windows theme.
fn theme() -> (COLORREF, COLORREF) {
    let light = CURRENT_USER
        .open(r"Software\Microsoft\Windows\CurrentVersion\Themes\Personalize")
        .and_then(|k| k.get_u32("SystemUsesLightTheme"))
        .is_ok_and(|v| v == 1);
    // ponytail: color-key transparency, text fringes blend toward this color. Per-pixel alpha (UpdateLayeredWindow) if it looks off.
    if light { (rgb(0, 0, 0), rgb(238, 238, 238)) } else { (rgb(255, 255, 255), rgb(32, 32, 32)) }
}

fn main() {
    // Keep the MTA alive for the whole process: worker threads join it implicitly, and windows-rs caches
    // WinRT factories that would dangle (crash on next refresh) if the MTA died with a worker thread.
    unsafe { let _ = CoIncrementMTAUsage(); }
    if std::env::args().any(|a| a == "--list") {
        // Debug: print what was detected. GUI-subsystem app, so borrow the parent console when there is one
        // (a pipe, as in `--list | more`, already has a handle and is left alone).
        unsafe { let _ = AttachConsole(ATTACH_PARENT_PROCESS); }
        println!();
        for b in read_all(Instant::now() + REFRESH_BUDGET) {
            println!("{}: {}%", b.name, b.level);
        }
        return;
    }
    unsafe { run() }
}

unsafe fn run() {
    let mutex = CreateMutexW(None, true, w!("WirelessBatteryMonitor")).unwrap_or_default();
    if GetLastError() == ERROR_ALREADY_EXISTS {
        return;
    }
    // Exe moved/renamed since "Start with Windows" was ticked -> Run entry points to nothing. Re-point it.
    if run_at_startup() {
        set_run_at_startup(true);
    }
    // ponytail: at logon the taskbar may not exist yet, just wait for it.
    let taskbar = loop {
        if let Ok(h) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) { break h }
        std::thread::sleep(std::time::Duration::from_secs(1));
    };
    let hinst: HINSTANCE = GetModuleHandleW(None).unwrap_or_default().into();
    let _ = InitCommonControlsEx(&INITCOMMONCONTROLSEX {
        dwSize: size_of::<INITCOMMONCONTROLSEX>() as u32,
        dwICC: ICC_WIN95_CLASSES,
    });

    let (fg, bg) = theme();

    let mut tb = RECT::default();
    let _ = GetWindowRect(taskbar, &mut tb);
    let height = tb.bottom - tb.top;
    // Anchored to the tray's left edge, so it moves when tray icons come and go. Drag to adjust; gap is saved.
    // "Gap" is saved at 96 DPI so it survives scale changes. Pre-1.1.2 saved an absolute "Right" (px); convert it once.
    let dpi = GetDpiForWindow(taskbar).max(96) as i32;
    let key = CURRENT_USER.open(REG_PATH);
    let gap = key.as_ref().ok().and_then(|k| k.get_u32("Gap").ok()).map(|v| v as i32 * dpi / 96)
        .or_else(|| key.as_ref().ok().and_then(|k| k.get_u32("Right").ok()).map(|v| tray_left(taskbar) - v as i32))
        .unwrap_or(4 * dpi / 96)
        .max(0); // negative gap = overlay covers tray icons (stale "Right" from a narrower tray)
    let k = key.as_ref().ok();
    let threshold = k.and_then(|k| k.get_u32("Threshold").ok()).map(|v| v as i32)
        .filter(|v| (1..=99).contains(v)).unwrap_or(LOW_BATTERY);
    let notify = k.and_then(|k| k.get_u32("Notify").ok()).is_none_or(|v| v != 0);
    let hidden = k.and_then(|k| k.get_multi_string("Hidden").ok()).unwrap_or_default();

    let mut icon_font = font("Segoe Fluent Icons", 110, dpi);
    if !font_exists(icon_font, "Segoe Fluent Icons") {
        let _ = DeleteObject(icon_font.into());
        icon_font = font("Segoe MDL2 Assets", 110, dpi);
    }
    let text_font = font("Segoe UI", 105, dpi);

    let class = |name: PCWSTR| {
        RegisterClassW(&WNDCLASSW {
            lpfnWndProc: Some(wndproc),
            hInstance: hinst,
            lpszClassName: name,
            hCursor: LoadCursorW(None, IDC_ARROW).unwrap_or_default(),
            ..Default::default()
        });
        name
    };
    let host = CreateWindowExW(
        WINDOW_EX_STYLE::default(), class(w!("BatteryMonitorHost")), w!("BatteryMonitor"), WS_POPUP,
        0, 0, 0, 0, None, None, Some(hinst), None,
    ).unwrap();
    // Win11 taskbar sits above every topmost window, so live inside it as a child window.
    // Created as a layered popup and reparented afterwards: a layered window created directly as a
    // child of another process's window never gets composited (stays invisible).
    let overlay = CreateWindowExW(
        WS_EX_TOOLWINDOW | WS_EX_NOACTIVATE | WS_EX_LAYERED, class(w!("BatteryMonitorOverlay")), w!(""),
        WS_POPUP, 0, 0, 1, height, None, None, Some(hinst), None,
    ).unwrap();
    let _ = SetLayeredWindowAttributes(overlay, bg, 0, LWA_COLORKEY);
    let _ = ShowWindow(overlay, SW_SHOWNOACTIVATE);
    SetWindowLongPtrW(overlay, GWL_STYLE, (WS_CHILD | WS_CLIPSIBLINGS | WS_VISIBLE).0 as isize);
    let _ = SetParent(overlay, Some(taskbar));

    let tip = CreateWindowExW(
        WS_EX_TOPMOST, TOOLTIPS_CLASSW, PCWSTR::null(), WINDOW_STYLE(TTS_ALWAYSTIP | TTS_NOPREFIX),
        0, 0, 0, 0, Some(host), None, Some(hinst), None,
    ).unwrap_or_default();
    let mut empty = [0u16];
    let mut ti = tool_info(overlay, PWSTR(empty.as_mut_ptr()));
    SendMessageW(tip, TTM_ADDTOOLW, None, Some(LPARAM(&mut ti as *mut _ as isize)));
    SendMessageW(tip, TTM_SETMAXTIPWIDTH, None, Some(LPARAM(600)));

    // Tray icon: reachable even when overlay is hidden (no devices connected).
    let mut nid = notify_data(host);
    nid.uFlags = NIF_ICON | NIF_MESSAGE | NIF_TIP;
    nid.uCallbackMessage = WM_TRAY;
    nid.hIcon = LoadImageW(Some(hinst), PCWSTR(1 as _), IMAGE_ICON,
        GetSystemMetrics(SM_CXSMICON), GetSystemMetrics(SM_CYSMICON), LR_DEFAULTCOLOR)
        .map(|h| HICON(h.0)).unwrap_or_default();
    copy_wide(&mut nid.szTip, tr("Bluetooth battery", "Batería Bluetooth"));
    let _ = Shell_NotifyIconW(NIM_ADD, &nid);

    let state: &'static App = Box::leak(Box::new(App {
        host, overlay, tip, taskbar, mutex, height, dpi, icon_font, text_font,
        fg: Cell::new(fg), bg: Cell::new(bg),
        gap: Cell::new(gap), drag_x: Cell::new(0), refreshing: Cell::new(None),
        items: RefCell::new(Vec::new()), warned: RefCell::new(Vec::new()),
        threshold: Cell::new(threshold), notify: Cell::new(notify), hidden: RefCell::new(hidden),
    }));
    APP.with(|a| a.set(Some(state)));

    SetTimer(Some(host), TIMER_POLL, 30_000, None);
    // ponytail: 1 s poll of tray width, SetWinEventHook(EVENT_OBJECT_LOCATIONCHANGE) if lag ever matters.
    SetTimer(Some(host), TIMER_WATCHDOG, 1_000, None);
    refresh(state);

    let mut msg = MSG::default();
    while GetMessageW(&mut msg, None, 0, 0).as_bool() {
        let _ = TranslateMessage(&msg);
        DispatchMessageW(&msg);
    }
}

unsafe fn font(face: &str, tenths_pt: i32, dpi: i32) -> HFONT {
    let mut lf = LOGFONTW { lfHeight: -(tenths_pt * dpi / 720), lfWeight: FW_NORMAL.0 as i32, ..Default::default() };
    for (d, s) in lf.lfFaceName.iter_mut().zip(wide(face)) { *d = s; }
    CreateFontIndirectW(&lf)
}

unsafe fn font_exists(f: HFONT, face: &str) -> bool {
    let dc = GetDC(None);
    let old = SelectObject(dc, f.into());
    let mut buf = [0u16; 64];
    let n = GetTextFaceW(dc, Some(&mut buf));
    SelectObject(dc, old);
    ReleaseDC(None, dc);
    n > 0 && String::from_utf16_lossy(&buf[..(n as usize).saturating_sub(1)]).eq_ignore_ascii_case(face)
}

fn tool_info(overlay: HWND, text: PWSTR) -> TTTOOLINFOW {
    TTTOOLINFOW {
        cbSize: size_of::<TTTOOLINFOW>() as u32,
        uFlags: TTF_IDISHWND | TTF_SUBCLASS,
        hwnd: overlay,
        uId: overlay.0 as usize,
        lpszText: text,
        ..Default::default()
    }
}

fn notify_data(host: HWND) -> NOTIFYICONDATAW {
    NOTIFYICONDATAW { cbSize: size_of::<NOTIFYICONDATAW>() as u32, hWnd: host, uID: 1, ..Default::default() }
}

/// Safety net: a refresh reports within `REFRESH_BUDGET`, so one still marked in flight after
/// this long belongs to a worker that is stuck somewhere unexpected. Allow a new refresh anyway
/// instead of skipping every poll forever (the overlay would stay frozen on its last values).
const REFRESH_ABANDON: Duration = Duration::from_secs(60);

fn refresh(a: &App) {
    if a.refreshing.get().is_some_and(|started| started.elapsed() < REFRESH_ABANDON) {
        return;
    }
    a.refreshing.set(Some(Instant::now()));
    let host = a.host.0 as isize; // HWND isn't Send
    std::thread::spawn(move || unsafe {
        let items = Box::into_raw(Box::new(read_all(Instant::now() + REFRESH_BUDGET)));
        if PostMessageW(Some(HWND(host as _)), WM_RESULTS, WPARAM(0), LPARAM(items as isize)).is_err() {
            drop(Box::from_raw(items));
        }
    });
}

/// Measures (and optionally draws) the items; returns total width.
unsafe fn layout(a: &App, dc: HDC, draw: bool) -> i32 {
    SetBkMode(dc, TRANSPARENT);
    let old = SelectObject(dc, a.text_font.into());
    let mut x = 6;
    for b in a.items.borrow().iter().filter(|b| shown(a, b)) {
        let color = if b.level <= a.threshold.get() { rgb(255, 99, 71) } else { a.fg.get() };
        SetTextColor(dc, color);
        for (f, s, gap) in [(a.icon_font, wide(&b.glyph.to_string()), 3), (a.text_font, wide(&format!("{}%", b.level)), 12)] {
            SelectObject(dc, f.into());
            let mut sz = SIZE::default();
            let _ = GetTextExtentPoint32W(dc, &s, &mut sz);
            if draw {
                let _ = TextOutW(dc, x, (a.height - sz.cy) / 2, &s);
            }
            x += sz.cx + gap;
        }
    }
    SelectObject(dc, old);
    x - 12 + 6
}

unsafe fn relayout(a: &App) {
    let n = a.items.borrow().iter().filter(|b| shown(a, b)).count();
    let dc = GetDC(Some(a.overlay));
    let w = layout(a, dc, false);
    ReleaseDC(Some(a.overlay), dc);
    let _ = SetWindowPos(a.overlay, None, tray_left(a.taskbar) - a.gap.get() - w, 0, w, a.height, SWP_NOZORDER | SWP_NOACTIVATE);
    let text = a.items.borrow().iter().filter(|b| shown(a, b)).map(|b| format!("{}: {}%", b.name, b.level)).collect::<Vec<_>>().join("\n");
    let mut buf: Vec<u16> = wide(&text).into_iter().chain([0]).collect();
    let ti = tool_info(a.overlay, PWSTR(buf.as_mut_ptr()));
    SendMessageW(a.tip, TTM_UPDATETIPTEXTW, None, Some(LPARAM(&ti as *const _ as isize)));
    let _ = ShowWindow(a.overlay, if n > 0 { SW_SHOWNOACTIVATE } else { SW_HIDE });
    let _ = InvalidateRect(Some(a.overlay), None, true);
}

/// Left edge of the notification area, in taskbar coordinates.
unsafe fn tray_left(taskbar: HWND) -> i32 {
    let (mut tb, mut tray) = (RECT::default(), RECT::default());
    let _ = GetWindowRect(taskbar, &mut tb);
    if let Ok(t) = FindWindowExW(Some(taskbar), None, w!("TrayNotifyWnd"), PCWSTR::null()) {
        let _ = GetWindowRect(t, &mut tray);
    }
    if tray.right > tray.left { tray.left - tb.left } else { tb.right - tb.left - 240 }
}

/// Overlay rect in taskbar coordinates.
unsafe fn overlay_rect(a: &App) -> RECT {
    let mut r = RECT::default();
    let _ = GetWindowRect(a.overlay, &mut r);
    let mut pts = [POINT { x: r.left, y: r.top }, POINT { x: r.right, y: r.bottom }];
    MapWindowPoints(None, Some(a.taskbar), &mut pts);
    RECT { left: pts[0].x, top: pts[0].y, right: pts[1].x, bottom: pts[1].y }
}

fn run_at_startup() -> bool {
    CURRENT_USER.open(RUN_PATH).and_then(|k| k.get_string(APP_NAME)).is_ok()
}

fn set_run_at_startup(on: bool) {
    let Ok(key) = CURRENT_USER.create(RUN_PATH) else { return };
    let exe = std::env::current_exe().unwrap_or_default();
    let _ = if on { key.set_string(APP_NAME, format!("\"{}\"", exe.display())) } else { key.remove_value(APP_NAME) };
}

unsafe fn show_menu(a: &App) {
    let Ok(menu) = CreatePopupMenu() else { return };
    let startup = run_at_startup();
    let label = |en, es| HSTRING::from(tr(en, es));
    let check = |on: bool| if on { MF_CHECKED } else { MF_UNCHECKED };
    let names = menu_names(&a.items.borrow(), &a.hidden.borrow());

    let devices = CreatePopupMenu().unwrap_or_default();
    for (i, n) in names.iter().enumerate() {
        let on = !a.hidden.borrow().contains(n);
        let _ = AppendMenuW(devices, MF_STRING | check(on), CMD_DEVICE + i, &HSTRING::from(n.as_str()));
    }
    if names.is_empty() {
        let _ = AppendMenuW(devices, MF_STRING | MF_GRAYED, 0, &label("No devices", "Sin dispositivos"));
    }
    let levels = CreatePopupMenu().unwrap_or_default();
    for t in THRESHOLDS {
        let _ = AppendMenuW(levels, MF_STRING | check(t == a.threshold.get()), CMD_THRESHOLD + t as usize,
            &HSTRING::from(format!("{t} %")));
    }

    let _ = AppendMenuW(menu, MF_STRING, CMD_REFRESH, &label("Refresh", "Actualizar"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_POPUP, devices.0 as usize, &label("Show devices", "Mostrar dispositivos"));
    let _ = AppendMenuW(menu, MF_POPUP, levels.0 as usize, &label("Low battery at", "Batería baja al"));
    let _ = AppendMenuW(menu, MF_STRING | check(a.notify.get()), CMD_NOTIFY,
        &label("Low battery notifications", "Avisos de batería baja"));
    let _ = AppendMenuW(menu, MF_SEPARATOR, 0, PCWSTR::null());
    let _ = AppendMenuW(menu, MF_STRING | check(startup), CMD_STARTUP,
        &label("Start with Windows", "Iniciar con Windows"));
    let _ = AppendMenuW(menu, MF_STRING, CMD_EXIT, &label("Exit", "Salir"));
    let mut pt = POINT::default();
    let _ = GetCursorPos(&mut pt);
    // Foreground + WM_NULL: standard dance so the menu closes when clicking elsewhere.
    let _ = SetForegroundWindow(a.host);
    let cmd = TrackPopupMenu(menu, TPM_RETURNCMD | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN, pt.x, pt.y, None, a.host, None);
    let _ = PostMessageW(Some(a.host), WM_NULL, WPARAM(0), LPARAM(0));
    let _ = DestroyMenu(menu); // also destroys the submenus
    match cmd.0 as usize {
        CMD_REFRESH => refresh(a),
        CMD_STARTUP => set_run_at_startup(!startup),
        CMD_EXIT => quit(a),
        CMD_NOTIFY => {
            a.notify.set(!a.notify.get());
            save_settings(a);
        }
        c if (CMD_THRESHOLD..CMD_DEVICE).contains(&c) => {
            a.threshold.set((c - CMD_THRESHOLD) as i32);
            a.warned.borrow_mut().clear(); // re-evaluate against the new level
            save_settings(a);
            relayout(a);
            warn_low(a);
        }
        c if c >= CMD_DEVICE => {
            let Some(n) = names.get(c - CMD_DEVICE) else { return };
            {
                let mut hidden = a.hidden.borrow_mut();
                match hidden.iter().position(|h| h == n) {
                    Some(i) => { hidden.remove(i); }
                    None => hidden.push(n.clone()),
                }
            }
            save_settings(a);
            relayout(a);
        }
        _ => {}
    }
}

/// Tray balloon (a toast on Windows 10/11) once per device each time it drops to the threshold.
unsafe fn warn_low(a: &App) {
    let items = a.items.borrow();
    let mut warned = a.warned.borrow_mut();
    let t = a.threshold.get();
    // Re-arm once charged a bit (5 % hysteresis avoids repeats when hovering at the threshold) or disconnected.
    warned.retain(|n| items.iter().any(|b| &b.name == n && b.level <= t + 5));
    if !a.notify.get() {
        return;
    }
    for b in items.iter().filter(|b| b.level <= t && shown(a, b)) {
        if warned.contains(&b.name) {
            continue;
        }
        warned.push(b.name.clone());
        let mut nid = notify_data(a.host);
        nid.uFlags = NIF_INFO;
        nid.dwInfoFlags = NIIF_WARNING;
        copy_wide(&mut nid.szInfoTitle, tr("Low battery", "Batería baja"));
        copy_wide(&mut nid.szInfo, &format!("{}: {}%", b.name, b.level));
        let _ = Shell_NotifyIconW(NIM_MODIFY, &nid);
    }
}

unsafe fn quit(a: &App) {
    let _ = Shell_NotifyIconW(NIM_DELETE, &notify_data(a.host)); // else ghost icon lingers in tray
    let _ = DestroyWindow(a.overlay); // detach from explorer's taskbar
    PostQuitMessage(0);
}

unsafe extern "system" fn wndproc(hwnd: HWND, msg: u32, wp: WPARAM, lp: LPARAM) -> LRESULT {
    let Some(a) = app() else { return DefWindowProcW(hwnd, msg, wp, lp) };
    let x = (lp.0 & 0xFFFF) as i16 as i32;
    match msg {
        WM_TIMER if wp.0 == TIMER_POLL => refresh(a),
        WM_TIMER if wp.0 == TIMER_WATCHDOG => {
            // ponytail: explorer.exe restart destroys the taskbar (and us with it) -> just restart the app.
            // Tray grew/shrank (update icon, new tray icon...) -> follow it. Not while dragging.
            let r = overlay_rect(a);
            let want = tray_left(a.taskbar) - a.gap.get();
            if r.right != want && GetCapture() != a.overlay {
                let _ = SetWindowPos(a.overlay, None, want - (r.right - r.left), r.top, 0, 0,
                    SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
            }
            // Also restart on scale/resolution/monitor/taskbar-size change: fonts and height are baked in at startup.
            if let Ok(tb) = FindWindowW(w!("Shell_TrayWnd"), PCWSTR::null()) {
                let mut r = RECT::default();
                let _ = GetWindowRect(tb, &mut r);
                if tb != a.taskbar || r.bottom - r.top != a.height || GetDpiForWindow(tb).max(96) as i32 != a.dpi {
                    let _ = CloseHandle(a.mutex);
                    if let Ok(exe) = std::env::current_exe() {
                        let _ = std::process::Command::new(exe).spawn();
                    }
                    quit(a);
                }
            }
        }
        WM_RESULTS => {
            *a.items.borrow_mut() = *Box::from_raw(lp.0 as *mut Vec<Battery>);
            a.refreshing.set(None);
            relayout(a);
            warn_low(a);
        }
        // Light/dark switch: recolor without a restart.
        WM_SETTINGCHANGE => {
            let (fg, bg) = theme();
            a.fg.set(fg);
            a.bg.set(bg);
            let _ = SetLayeredWindowAttributes(a.overlay, bg, 0, LWA_COLORKEY);
            let _ = InvalidateRect(Some(a.overlay), None, true);
        }
        WM_TRAY if matches!((lp.0 & 0xFFFF) as u32, WM_RBUTTONUP | WM_LBUTTONUP) => show_menu(a),
        WM_PAINT if hwnd == a.overlay => {
            let mut ps = PAINTSTRUCT::default();
            let dc = BeginPaint(hwnd, &mut ps);
            let brush = CreateSolidBrush(a.bg.get());
            FillRect(dc, &ps.rcPaint, brush);
            let _ = DeleteObject(brush.into());
            layout(a, dc, true);
            let _ = EndPaint(hwnd, &ps);
        }
        WM_MOUSEACTIVATE => return LRESULT(MA_NOACTIVATE as isize),
        // Horizontal drag only; saves position on release.
        WM_LBUTTONDOWN => {
            a.drag_x.set(x);
            SetCapture(hwnd);
        }
        WM_MOUSEMOVE if wp.0 & 0x0001 != 0 => {
            let r = overlay_rect(a);
            let _ = SetWindowPos(hwnd, None, r.left + x - a.drag_x.get(), r.top, 0, 0,
                SWP_NOSIZE | SWP_NOZORDER | SWP_NOACTIVATE);
        }
        WM_LBUTTONUP => {
            let _ = ReleaseCapture();
            // Dropped onto the tray -> snap back to its edge instead of covering icons.
            a.gap.set((tray_left(a.taskbar) - overlay_rect(a).right).max(0));
            relayout(a);
            if let Ok(k) = CURRENT_USER.create(REG_PATH) {
                let _ = k.set_u32("Gap", (a.gap.get() * 96 / a.dpi) as u32);
                let _ = k.remove_value("Right");
            }
        }
        // Show menu manually: WM_CONTEXTMENU doesn't arrive reliably inside explorer's taskbar.
        WM_RBUTTONUP if hwnd == a.overlay => show_menu(a),
        _ => return DefWindowProcW(hwnd, msg, wp, lp),
    }
    LRESULT(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn glyphs() {
        assert_eq!(glyph_from_name("MX Master 3S"), Some(MOUSE));
        assert_eq!(glyph_from_name("Ratón Logi"), Some(MOUSE));
        assert_eq!(glyph_from_name("Xbox Wireless Controller"), Some(GAMEPAD));
        assert_eq!(glyph_from_name("WH-1000XM4"), Some(HEADPHONES));
        assert_eq!(glyph_from_name("K380 Keyboard"), Some(KEYBOARD));
        assert_eq!(glyph_from_name("Thing"), None);
    }

    #[test]
    fn dedup_keeps_identical_devices_on_same_protocol() {
        let bat = |name: &str, classic| Battery { name: name.into(), level: 50, glyph: BLUETOOTH, classic };
        let mut r = vec![bat("Buds", true), bat("Pad", false), bat("Pad", false), bat("Buds", false)];
        dedup(&mut r);
        let got: Vec<_> = r.iter().map(|b| (b.name.as_str(), b.classic)).collect();
        assert_eq!(got, [("Buds", true), ("Pad", false), ("Pad", false)]);
    }

    #[test]
    fn stale_reading_is_dropped_when_link_drops() {
        let up = Some(BluetoothConnectionStatus::Connected);
        let down = Some(BluetoothConnectionStatus::Disconnected);
        assert_eq!(if_still_connected(up, Some(80), up), Some(80));
        assert_eq!(if_still_connected(up, Some(80), down), None);
        assert_eq!(if_still_connected(down, Some(80), down), None);
        assert_eq!(if_still_connected(up, Some(80), None), None);
    }

    #[test]
    fn menu_lists_connected_and_hidden_once() {
        let bat = |name: &str| Battery { name: name.into(), level: 50, glyph: BLUETOOTH, classic: true };
        let names = menu_names(&[bat("Mouse"), bat("Buds")], &["Buds".into(), "Old pad".into()]);
        assert_eq!(names, ["Buds", "Mouse", "Old pad"]);
    }
}
