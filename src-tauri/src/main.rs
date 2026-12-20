// BetterPalm - pen-aware palm rejection for Windows touch + pen 2-in-1 devices.
//
// Architecture
//  * Engine thread: a hidden window that owns Raw Input (pen "In Range"), the
//    Ctrl+Alt+T hotkey, power (sleep/resume) events and the debounce timers.
//    It keeps running when the settings window is destroyed.
//  * Main thread: Tauri v2 (tray icon, lazily created WebView2 settings window).
//  * Touch screen detection: HID usage page 0x0D / usage 0x04 (language
//    independent). The "HID-compliant touch screen" name is only a fallback.
//  * The pen digitizer (usage 0x02) and the parent I2C controller are never touched.

#![windows_subsystem = "windows"]

use core::ffi::c_void;
use core::mem::{size_of, zeroed};
use core::ptr::{null, null_mut};
use std::cell::RefCell;
use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::Write;
use std::os::windows::process::CommandExt;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::path::PathBuf;
use std::process::{Command, Stdio};
use std::sync::atomic::Ordering::SeqCst;
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize};
use std::sync::{Mutex, MutexGuard, OnceLock, TryLockError};

use serde::Serialize;
use tauri::menu::{CheckMenuItem, Menu, MenuBuilder, MenuItem, SubmenuBuilder};
use tauri::tray::{MouseButton, MouseButtonState, TrayIconBuilder, TrayIconEvent};
use tauri::{AppHandle, Emitter, Manager, RunEvent, WebviewUrl, WebviewWindowBuilder, Wry};

use windows_sys::core::GUID;
use windows_sys::Win32::Devices::DeviceAndDriverInstallation::{
    CM_Get_DevNode_Status, SetupDiCallClassInstaller, SetupDiDestroyDeviceInfoList,
    SetupDiEnumDeviceInfo, SetupDiEnumDeviceInterfaces, SetupDiGetClassDevsW,
    SetupDiGetDeviceInstanceIdW, SetupDiGetDeviceInterfaceDetailW,
    SetupDiGetDeviceRegistryPropertyW, SetupDiSetClassInstallParamsW, HDEVINFO,
    SP_CLASSINSTALL_HEADER, SP_DEVICE_INTERFACE_DATA, SP_DEVINFO_DATA, SP_PROPCHANGE_PARAMS,
};
use windows_sys::Win32::Devices::HumanInterfaceDevice::{
    HidD_FreePreparsedData, HidD_GetPreparsedData, HidP_GetCaps, HidP_GetUsages, HIDP_CAPS,
    PHIDP_PREPARSED_DATA,
};
use windows_sys::Win32::Foundation::{
    CloseHandle, GetLastError, HWND, INVALID_HANDLE_VALUE, LPARAM, LRESULT, SYSTEMTIME, WPARAM,
};
use windows_sys::Win32::Storage::FileSystem::CreateFileW;
use windows_sys::Win32::System::LibraryLoader::GetModuleHandleW;
use windows_sys::Win32::System::SystemInformation::GetLocalTime;
use windows_sys::Win32::UI::Input::KeyboardAndMouse::RegisterHotKey;
use windows_sys::Win32::UI::Input::{
    GetRawInputData, GetRawInputDeviceInfoW, RegisterRawInputDevices, RAWINPUTDEVICE,
    RAWINPUTHEADER,
};
use windows_sys::Win32::UI::Shell::{IsUserAnAdmin, ShellExecuteW};
use windows_sys::Win32::UI::WindowsAndMessaging::{
    CreateWindowExW, DefWindowProcW, DispatchMessageW, GetMessageW, KillTimer, MessageBoxW,
    PostMessageW, RegisterClassExW, SetTimer, TranslateMessage, MSG, WNDCLASSEXW,
};

// ---------------------------------------------------------------------------
// Constants
// ---------------------------------------------------------------------------
const APP_NAME: &str = "BetterPalm";
const LOG_NAME: &str = "BetterPalm.log";
const CONFIG_NAME: &str = "config.ini";
const TASK_NAME: &str = "BetterPalm";
const DEBOUNCE_CHOICES: [u32; 6] = [50, 100, 250, 500, 1000, 1500];
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

const WM_INPUT: u32 = 0x00FF;
const WM_TIMER: u32 = 0x0113;
const WM_HOTKEY: u32 = 0x0312;
const WM_QUERYENDSESSION: u32 = 0x0011;
const WM_ENDSESSION: u32 = 0x0016;
const WM_POWERBROADCAST: u32 = 0x0218;
const WM_APP: u32 = 0x8000;
const WM_RECONCILE: u32 = WM_APP + 1;
const WM_FORCE_ENABLE: u32 = WM_APP + 2;

const PBT_APMSUSPEND: usize = 0x0004;
const PBT_APMRESUMESUSPEND: usize = 0x0007;
const PBT_APMRESUMEAUTOMATIC: usize = 0x0012;

const MB_OK: u32 = 0;
const MB_ICONWARNING: u32 = 0x30;
const MB_SETFOREGROUND: u32 = 0x10000;
const MB_TOPMOST: u32 = 0x40000;

const MOD_ALT: u32 = 0x1;
const MOD_CONTROL: u32 = 0x2;
const MOD_NOREPEAT: u32 = 0x4000;
const VK_T: u32 = 0x54;
const HOTKEY_ID: i32 = 1;
const TIMER_DEBOUNCE: usize = 1;
const TIMER_RESUME: usize = 2;

// Raw Input
const RID_INPUT: u32 = 0x1000_0003;
const RIDI_PREPARSEDDATA: u32 = 0x2000_0005;
const RIDI_DEVICENAME: u32 = 0x2000_0007;
const RIDEV_INPUTSINK: u32 = 0x0000_0100;
const RIM_TYPEHID: u32 = 2;

// HID
const HID_USAGE_PAGE_DIGITIZER: u16 = 0x0D;
const HID_USAGE_PEN: u16 = 0x02;
const HID_USAGE_TOUCH_SCREEN: u16 = 0x04;
const HID_USAGE_IN_RANGE: u16 = 0x32;
const HIDP_STATUS_SUCCESS: i32 = 0x0011_0000;

// SetupAPI / CfgMgr / file
const DIGCF_PRESENT: u32 = 0x2;
const DIGCF_DEVICEINTERFACE: u32 = 0x10;
const SPDRP_DEVICEDESC: u32 = 0x0;
const SPDRP_FRIENDLYNAME: u32 = 0xC;
const DIF_PROPERTYCHANGE: u32 = 0x12;
const DICS_ENABLE: u32 = 1;
const DICS_DISABLE: u32 = 2;
const DICS_FLAG_GLOBAL: u32 = 1;
const DN_HAS_PROBLEM: u32 = 0x400;
const CM_PROB_DISABLED: u32 = 22;
const FILE_SHARE_READ: u32 = 1;
const FILE_SHARE_WRITE: u32 = 2;
const OPEN_EXISTING: u32 = 3;

// GUID_DEVINTERFACE_HID {4D1E55B2-F16F-11CF-88CB-001111000030}
const GUID_DEVINTERFACE_HID: GUID = GUID {
    data1: 0x4D1E55B2,
    data2: 0xF16F,
    data3: 0x11CF,
    data4: [0x88, 0xCB, 0x00, 0x11, 0x11, 0x00, 0x00, 0x30],
};

// HIDClass device setup class {745a17a0-74d3-11d0-b6fe-00a0c90f57da}
const HID_CLASS: GUID = GUID {
    data1: 0x745a17a0,
    data2: 0x74d3,
    data3: 0x11d0,
    data4: [0xb6, 0xfe, 0x00, 0xa0, 0xc9, 0x0f, 0x57, 0xda],
};

const NULL_HWND: HWND = 0 as HWND;

// ---------------------------------------------------------------------------
// Shared state
// ---------------------------------------------------------------------------
static TEST_MODE: AtomicBool = AtomicBool::new(true); // ON by default on first run
static PAUSED: AtomicBool = AtomicBool::new(false);
static DEBOUNCE_MS: AtomicU32 = AtomicU32::new(1000);
static PEN_IN_RANGE: AtomicBool = AtomicBool::new(false);
static TOUCH_OFF: AtomicBool = AtomicBool::new(false); // BetterPalm disabled the touch screen
static MANUAL_LOCK: AtomicBool = AtomicBool::new(false); // disabled by the Ctrl+Alt+T hotkey
static IS_ADMIN: AtomicBool = AtomicBool::new(false);
static HOTKEY_OK: AtomicBool = AtomicBool::new(true);
static RAW_OK: AtomicBool = AtomicBool::new(true);
static AUTOSTART: AtomicBool = AtomicBool::new(false);
static DEVICES_FOUND: AtomicBool = AtomicBool::new(false);
static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
static ENGINE_HWND: AtomicUsize = AtomicUsize::new(0);
static MENU_SIG: AtomicU32 = AtomicU32::new(u32::MAX);
static DIAG_COUNT: AtomicU32 = AtomicU32::new(0);
static REPORT_LOGS: AtomicU32 = AtomicU32::new(0);

static APP: OnceLock<AppHandle> = OnceLock::new();
static CONFIG_DIR: OnceLock<PathBuf> = OnceLock::new();
static TOUCH_LOCK: Mutex<()> = Mutex::new(());
static TOUCH_IDS: Mutex<Vec<String>> = Mutex::new(Vec::new());
static DEVICE_SUMMARY: Mutex<String> = Mutex::new(String::new());

thread_local! {
    // Engine thread only: cached HID preparsed data per pen device handle.
    static PPD_CACHE: RefCell<Vec<(usize, Vec<u64>)>> = RefCell::new(Vec::new());
}

// ---------------------------------------------------------------------------
// Small helpers
// ---------------------------------------------------------------------------
fn w(s: &str) -> Vec<u16> {
    s.encode_utf16().chain(Some(0)).collect()
}

fn from_w(buf: &[u16]) -> String {
    let end = buf.iter().position(|&c| c == 0).unwrap_or(buf.len());
    String::from_utf16_lossy(&buf[..end])
}

fn lock<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|e| e.into_inner())
}

fn engine_hwnd() -> HWND {
    ENGINE_HWND.load(SeqCst) as HWND
}

fn msgbox(text: &str, flags: u32) {
    unsafe {
        MessageBoxW(
            NULL_HWND,
            w(text).as_ptr(),
            w(APP_NAME).as_ptr(),
            flags | MB_SETFOREGROUND | MB_TOPMOST,
        );
    }
}

fn config_dir() -> PathBuf {
    CONFIG_DIR
        .get_or_init(|| {
            let base = std::env::var_os("APPDATA")
                .map(PathBuf::from)
                .unwrap_or_else(std::env::temp_dir);
            let dir = base.join(APP_NAME);
            let _ = std::fs::create_dir_all(&dir);
            dir
        })
        .clone()
}

fn log(msg: &str) {
    let path = config_dir().join(LOG_NAME);
    if let Ok(m) = std::fs::metadata(&path) {
        if m.len() > 512 * 1024 {
            let _ = std::fs::remove_file(&path);
        }
    }
    if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
        let st = unsafe {
            let mut st: SYSTEMTIME = zeroed();
            GetLocalTime(&mut st);
            st
        };
        let _ = writeln!(
            f,
            "[{:04}-{:02}-{:02} {:02}:{:02}:{:02}.{:03}] {}",
            st.wYear, st.wMonth, st.wDay, st.wHour, st.wMinute, st.wSecond, st.wMilliseconds, msg
        );
    }
}

// ---------------------------------------------------------------------------
// Config (%APPDATA%\BetterPalm\config.ini, plain key=value)
// ---------------------------------------------------------------------------
fn load_config() -> bool {
    let path = config_dir().join(CONFIG_NAME);
    let text = match std::fs::read_to_string(&path) {
        Ok(t) => t,
        Err(_) => return false,
    };
    for line in text.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') || line.starts_with(';') {
            continue;
        }
        if let Some((k, v)) = line.split_once('=') {
            let (k, v) = (k.trim(), v.trim());
            match k {
                "test_mode" => {
                    TEST_MODE.store(v != "0" && !v.eq_ignore_ascii_case("false"), SeqCst);
                }
                "debounce_ms" => {
                    if let Ok(n) = v.parse::<u32>() {
                        if DEBOUNCE_CHOICES.contains(&n) {
                            DEBOUNCE_MS.store(n, SeqCst);
                        }
                    }
                }
                "touch_ids" => {
                    let ids: Vec<String> = v
                        .split(';')
                        .map(|s| s.trim().to_uppercase())
                        .filter(|s| !s.is_empty())
                        .collect();
                    *lock(&TOUCH_IDS) = ids;
                }
                _ => {}
            }
        }
    }
    true
}

fn save_config() {
    let ids = lock(&TOUCH_IDS).join(";");
    let text = format!(
        "# BetterPalm settings\n\
         # test_mode: 1 = detect only (touch is never disabled), 0 = active\n\
         test_mode={}\n\
         # debounce_ms: 50, 100, 250, 500, 1000 or 1500\n\
         debounce_ms={}\n\
         # touch_ids: remembered touch screen device IDs (managed automatically)\n\
         touch_ids={}\n",
        if TEST_MODE.load(SeqCst) { 1 } else { 0 },
        DEBOUNCE_MS.load(SeqCst),
        ids
    );
    let _ = std::fs::write(config_dir().join(CONFIG_NAME), text);
}

// ---------------------------------------------------------------------------
// Touch screen devices (SetupAPI + HID)
// ---------------------------------------------------------------------------
fn invalid_set(set: HDEVINFO) -> bool {
    (set as isize) == -1 || (set as isize) == 0
}

// Enumerates all present devnodes of the HIDClass setup class (includes disabled ones).
unsafe fn enum_class<F: FnMut(HDEVINFO, &mut SP_DEVINFO_DATA)>(mut f: F) {
    let set = SetupDiGetClassDevsW(&HID_CLASS, null(), NULL_HWND, DIGCF_PRESENT);
    if invalid_set(set) {
        return;
    }
    let mut i: u32 = 0;
    loop {
        let mut data: SP_DEVINFO_DATA = zeroed();
        data.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
        if SetupDiEnumDeviceInfo(set, i, &mut data) == 0 {
            break;
        }
        i += 1;
        f(set, &mut data);
    }
    SetupDiDestroyDeviceInfoList(set);
}

unsafe fn reg_prop(set: HDEVINFO, data: &mut SP_DEVINFO_DATA, prop: u32) -> String {
    let mut buf = [0u16; 256];
    let mut ty: u32 = 0;
    let mut need: u32 = 0;
    let ok = SetupDiGetDeviceRegistryPropertyW(
        set,
        data,
        prop,
        &mut ty,
        buf.as_mut_ptr() as *mut u8,
        (buf.len() * 2) as u32,
        &mut need,
    );
    if ok == 0 {
        return String::new();
    }
    from_w(&buf)
}

// (display name, text used for the name fallback)
unsafe fn dev_names(set: HDEVINFO, data: &mut SP_DEVINFO_DATA) -> (String, String) {
    let friendly = reg_prop(set, data, SPDRP_FRIENDLYNAME);
    let desc = reg_prop(set, data, SPDRP_DEVICEDESC);
    let display = if !desc.is_empty() { desc.clone() } else { friendly.clone() };
    (display, format!("{}|{}", friendly, desc))
}

unsafe fn dev_instance_id(set: HDEVINFO, data: &mut SP_DEVINFO_DATA) -> String {
    let mut buf = [0u16; 512];
    let mut need: u32 = 0;
    if SetupDiGetDeviceInstanceIdW(set, data, buf.as_mut_ptr(), buf.len() as u32, &mut need) == 0 {
        return String::new();
    }
    from_w(&buf)
}

unsafe fn is_disabled(devinst: u32) -> bool {
    let mut status: u32 = 0;
    let mut problem: u32 = 0;
    if CM_Get_DevNode_Status(&mut status, &mut problem, devinst, 0) != 0 {
        return false;
    }
    (status & DN_HAS_PROBLEM) != 0 && problem == CM_PROB_DISABLED
}

// PRIMARY detection: opens every HID interface (access 0) and keeps the devices whose
// top-level collection is Digitizer / Touch Screen (usage page 0x0D, usage 0x04).
// Works on every Windows display language. Pens (usage 0x02) never match.
unsafe fn probe_touch_ids() -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    let set = SetupDiGetClassDevsW(
        &GUID_DEVINTERFACE_HID,
        null(),
        NULL_HWND,
        DIGCF_PRESENT | DIGCF_DEVICEINTERFACE,
    );
    if invalid_set(set) {
        return out;
    }
    let mut idx: u32 = 0;
    loop {
        let mut ifd: SP_DEVICE_INTERFACE_DATA = zeroed();
        ifd.cbSize = size_of::<SP_DEVICE_INTERFACE_DATA>() as u32;
        if SetupDiEnumDeviceInterfaces(set, null_mut(), &GUID_DEVINTERFACE_HID, idx, &mut ifd) == 0 {
            break;
        }
        idx += 1;

        // First call: ask for the required buffer size.
        let mut need: u32 = 0;
        SetupDiGetDeviceInterfaceDetailW(set, &ifd, null_mut(), 0, &mut need, null_mut());
        if need < 8 {
            continue;
        }
        let mut buf = vec![0u32; need as usize / 4 + 2];
        // cbSize of SP_DEVICE_INTERFACE_DETAIL_DATA_W: 8 on 64-bit, 6 on 32-bit.
        buf[0] = if cfg!(target_pointer_width = "64") { 8 } else { 6 };
        let mut devinfo: SP_DEVINFO_DATA = zeroed();
        devinfo.cbSize = size_of::<SP_DEVINFO_DATA>() as u32;
        if SetupDiGetDeviceInterfaceDetailW(
            set,
            &ifd,
            buf.as_mut_ptr() as *mut _,
            need,
            null_mut(),
            &mut devinfo,
        ) == 0
        {
            continue;
        }
        // The device path starts right after the 4-byte cbSize field.
        let path = (buf.as_ptr() as *const u8).add(4) as *const u16;
        let h = CreateFileW(
            path,
            0,
            FILE_SHARE_READ | FILE_SHARE_WRITE,
            null_mut(),
            OPEN_EXISTING,
            0,
            0 as _,
        );
        if h == INVALID_HANDLE_VALUE {
            continue;
        }
        let mut ppd: PHIDP_PREPARSED_DATA = 0 as _;
        if HidD_GetPreparsedData(h, &mut ppd) != 0 {
            let mut caps: HIDP_CAPS = zeroed();
            if HidP_GetCaps(ppd, &mut caps) == HIDP_STATUS_SUCCESS
                && caps.UsagePage == HID_USAGE_PAGE_DIGITIZER
                && caps.Usage == HID_USAGE_TOUCH_SCREEN
            {
                let id = dev_instance_id(set, &mut devinfo).to_uppercase();
                if !id.is_empty() {
                    out.push(id);
                }
            }
            HidD_FreePreparsedData(ppd);
        }
        CloseHandle(h);
    }
    SetupDiDestroyDeviceInfoList(set);
    out
}

// SECONDARY fallback (only used when no touch screen has been identified by usage).
fn name_matches_touch(text: &str) -> bool {
    text.to_lowercase().contains("hid-compliant touch screen")
}

fn is_target(known: &[String], use_name: bool, id: &str, names: &str) -> bool {
    if use_name {
        name_matches_touch(names)
    } else {
        known.iter().any(|k| k == id)
    }
}

fn known_ids(use_lock: bool) -> Vec<String> {
    if use_lock {
        return lock(&TOUCH_IDS).clone();
    }
    match TOUCH_IDS.try_lock() {
        Ok(g) => g.clone(),
        Err(TryLockError::Poisoned(e)) => e.into_inner().clone(),
        Err(TryLockError::WouldBlock) => Vec::new(),
    }
}

fn remember_ids(found: Vec<String>) {
    if found.is_empty() {
        return;
    }
    let mut changed = false;
    {
        let mut ids = lock(&TOUCH_IDS);
        for id in found {
            if !ids.contains(&id) {
                ids.push(id);
                changed = true;
            }
        }
    }
    if changed {
        save_config();
    }
}

struct TouchNode {
    name: String,
}

struct Scan {
    nodes: Vec<TouchNode>,
    via_name: bool,
}

// Read-only scan used by the UI. Takes TOUCH_LOCK itself.
unsafe fn scan_touch(probe: bool) -> Scan {
    let _g = lock(&TOUCH_LOCK);
    if probe {
        remember_ids(probe_touch_ids());
    }
    let known = known_ids(true);
    let use_name = known.is_empty();
    let mut nodes: Vec<TouchNode> = Vec::new();
    let mut seen: Vec<String> = Vec::new();
    enum_class(|set, data| {
        let id = dev_instance_id(set, data).to_uppercase();
        let (name, m) = dev_names(set, data);
        if is_target(&known, use_name, &id, &m) {
            if use_name && !id.is_empty() {
                seen.push(id);
            }
            nodes.push(TouchNode { name });
        }
    });
    if use_name {
        remember_ids(seen);
    }
    Scan { nodes, via_name: use_name }
}

unsafe fn change_state(set: HDEVINFO, data: &mut SP_DEVINFO_DATA, enable: bool) -> Result<(), u32> {
    let mut p: SP_PROPCHANGE_PARAMS = zeroed();
    p.ClassInstallHeader.cbSize = size_of::<SP_CLASSINSTALL_HEADER>() as u32;
    p.ClassInstallHeader.InstallFunction = DIF_PROPERTYCHANGE;
    p.StateChange = if enable { DICS_ENABLE } else { DICS_DISABLE };
    p.Scope = DICS_FLAG_GLOBAL;
    p.HwProfile = 0;
    if SetupDiSetClassInstallParamsW(
        set,
        data,
        &mut p.ClassInstallHeader,
        size_of::<SP_PROPCHANGE_PARAMS>() as u32,
    ) == 0
    {
        return Err(GetLastError());
    }
    let ok = SetupDiCallClassInstaller(DIF_PROPERTYCHANGE, set, data);
    let err = if ok == 0 { GetLastError() } else { 0 };
    SetupDiSetClassInstallParamsW(set, data, null_mut(), 0);
    if ok == 0 {
        Err(err)
    } else {
        Ok(())
    }
}

// Enables or disables ONLY the touch screen device(s). Returns (matched, succeeded).
unsafe fn set_touch(enable: bool, use_lock: bool) -> (u32, u32) {
    let _guard = if use_lock { Some(lock(&TOUCH_LOCK)) } else { None };
    let mut known = known_ids(use_lock);
    if !enable && use_lock && known.is_empty() {
        remember_ids(probe_touch_ids());
        known = known_ids(use_lock);
    }
    let use_name = known.is_empty();
    let mut matched = 0u32;
    let mut ok = 0u32;
    let mut seen: Vec<String> = Vec::new();
    enum_class(|set, data| {
        let id = dev_instance_id(set, data).to_uppercase();
        let (name, m) = dev_names(set, data);
        if !is_target(&known, use_name, &id, &m) {
            return;
        }
        matched += 1;
        if use_name && !id.is_empty() {
            seen.push(id);
        }
        let disabled = is_disabled(data.DevInst);
        if enable != disabled {
            ok += 1; // already in the requested state
            return;
        }
        match change_state(set, data, enable) {
            Ok(()) => ok += 1,
            Err(code) => log(&format!(
                "ERROR: could not {} '{}' (Win32 error {})",
                if enable { "enable" } else { "disable" },
                name,
                code
            )),
        }
    });
    if use_lock && use_name {
        remember_ids(seen);
    }
    (matched, ok)
}

fn touch_disable(why: &str) -> bool {
    if !IS_ADMIN.load(SeqCst) {
        log("No administrator rights: cannot disable the touch screen");
        return false;
    }
    TOUCH_OFF.store(true, SeqCst); // mark first so the crash handlers know
    let (m, ok) = unsafe { set_touch(false, true) };
    if m == 0 {
        TOUCH_OFF.store(false, SeqCst);
        log("No touch screen device found (see the HID inventory above in this log)");
        return false;
    }
    if ok == 0 {
        TOUCH_OFF.store(false, SeqCst);
        return false;
    }
    log(&format!("Touch DISABLED ({}) [{}/{}]", why, ok, m));
    publish_state();
    true
}

fn touch_enable_impl(why: &str, use_lock: bool) -> bool {
    let (m, ok) = unsafe { set_touch(true, use_lock) };
    if ok == m {
        if TOUCH_OFF.swap(false, SeqCst) {
            log(&format!("Touch ENABLED ({})", why));
            publish_state();
        }
        true
    } else {
        log(&format!("WARNING: touch screen could not be fully re-enabled ({}) [{}/{}]", why, ok, m));
        false
    }
}

fn touch_enable(why: &str) -> bool {
    touch_enable_impl(why, true)
}

// Re-enables the touch screen on normal exit and when unwinding from a panic.
struct SafetyGuard;
impl Drop for SafetyGuard {
    fn drop(&mut self) {
        touch_enable_impl("exit / safety guard", false);
    }
}

unsafe fn log_hid_inventory() {
    enum_class(|set, data| {
        let (name, _) = dev_names(set, data);
        let id = dev_instance_id(set, data);
        log(&format!("HID device: {} | {}", name, id));
    });
}

fn refresh_devices() {
    let probe = !TOUCH_OFF.load(SeqCst);
    let scan = unsafe { scan_touch(probe) };
    let (summary, found) = if scan.nodes.is_empty() {
        ("No touch screen detected".to_string(), false)
    } else {
        let names: Vec<String> = scan
            .nodes
            .iter()
            .map(|n| if n.name.is_empty() { "Touch screen".to_string() } else { n.name.clone() })
            .collect();
        let how = if scan.via_name {
            "matched by device name"
        } else {
            "detected via HID usage 0x0D/0x04"
        };
        (format!("{} ({})", names.join(", "), how), true)
    };
    log(&format!("Device scan: {}", summary));
    DEVICES_FOUND.store(found, SeqCst);
    *lock(&DEVICE_SUMMARY) = summary;
}

// ---------------------------------------------------------------------------
// State logic (runs on the engine thread)
// ---------------------------------------------------------------------------
fn arm_timer(id: usize, ms: u32) {
    unsafe {
        SetTimer(engine_hwnd(), id, ms, None);
    }
}

fn kill_timer(id: usize) {
    unsafe {
        KillTimer(engine_hwnd(), id);
    }
}

// Applies test / pause / pen / manual-lock state to the touch screen.
fn reconcile() {
    let active = !PAUSED.load(SeqCst) && !TEST_MODE.load(SeqCst);
    if !MANUAL_LOCK.load(SeqCst) {
        let off = TOUCH_OFF.load(SeqCst);
        let pen = PEN_IN_RANGE.load(SeqCst);
        if !active {
            if off {
                kill_timer(TIMER_DEBOUNCE);
                touch_enable("paused / test mode");
            }
        } else if pen {
            kill_timer(TIMER_DEBOUNCE);
            if !off {
                touch_disable("pen in range");
            }
        } else if off {
            arm_timer(TIMER_DEBOUNCE, DEBOUNCE_MS.load(SeqCst));
        }
    }
    publish_state();
}

fn on_pen_state(in_range: bool) {
    if PEN_IN_RANGE.swap(in_range, SeqCst) == in_range {
        return;
    }
    log(if in_range {
        "Pen IN RANGE (In Range = 1)"
    } else {
        "Pen OUT OF RANGE (In Range = 0)"
    });
    reconcile();
}

// Ctrl+Alt+T emergency toggle. Works in every mode.
fn manual_toggle() {
    kill_timer(TIMER_DEBOUNCE);
    if TOUCH_OFF.load(SeqCst) {
        MANUAL_LOCK.store(false, SeqCst);
        touch_enable("Ctrl+Alt+T");
    } else {
        MANUAL_LOCK.store(true, SeqCst);
        if !touch_disable("Ctrl+Alt+T") {
            MANUAL_LOCK.store(false, SeqCst);
        }
    }
    publish_state();
}

fn request_reconcile() {
    let h = engine_hwnd();
    if (h as usize) != 0 {
        unsafe {
            PostMessageW(h, WM_RECONCILE, 0, 0);
        }
    }
    publish_state();
}

fn request_force_enable() {
    let h = engine_hwnd();
    if (h as usize) != 0 {
        unsafe {
            PostMessageW(h, WM_FORCE_ENABLE, 0, 0);
        }
    } else {
        MANUAL_LOCK.store(false, SeqCst);
        touch_enable("user request");
    }
}

fn apply_test_mode(v: bool) {
    TEST_MODE.store(v, SeqCst);
    MANUAL_LOCK.store(false, SeqCst);
    log(if v { "Test mode ON" } else { "Test mode OFF (touch will be disabled when the pen is in range)" });
    save_config();
    request_reconcile();
}

fn apply_paused(v: bool) {
    PAUSED.store(v, SeqCst);
    MANUAL_LOCK.store(false, SeqCst);
    log(if v { "Paused" } else { "Resumed" });
    request_reconcile();
}

fn apply_debounce(ms: u32) {
    if !DEBOUNCE_CHOICES.contains(&ms) {
        return;
    }
    DEBOUNCE_MS.store(ms, SeqCst);
    log(&format!("Debounce set to {} ms", ms));
    save_config();
    publish_state();
}

// ---------------------------------------------------------------------------
// Launch at startup (schtasks.exe, no console window)
// ---------------------------------------------------------------------------
fn run_schtasks<I, S>(args: I) -> bool
where
    I: IntoIterator<Item = S>,
    S: AsRef<OsStr>,
{
    Command::new("schtasks.exe")
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .creation_flags(CREATE_NO_WINDOW)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

fn query_autostart() -> bool {
    run_schtasks(["/Query", "/TN", TASK_NAME])
}

fn refresh_autostart() {
    AUTOSTART.store(query_autostart(), SeqCst);
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
}

// Re-registers the task from XML so it also starts on battery power (the plain
// schtasks command defaults to "AC power only", which would break tablets).
// If this step fails, the task created by the plain command stays in place.
fn refine_task(exe: &str) {
    let user = match (std::env::var("USERDOMAIN"), std::env::var("USERNAME")) {
        (Ok(d), Ok(u)) => Some(format!("{}\\{}", d, u)),
        _ => None,
    };
    let user_xml = user
        .as_ref()
        .map(|u| format!("<UserId>{}</UserId>", xml_escape(u)))
        .unwrap_or_default();
    let xml = format!(
        "<?xml version=\"1.0\" encoding=\"UTF-16\"?>\n\
<Task version=\"1.2\" xmlns=\"http://schemas.microsoft.com/windows/2004/02/mit/task\">\n\
  <RegistrationInfo><Description>BetterPalm palm rejection (starts in the system tray)</Description></RegistrationInfo>\n\
  <Triggers><LogonTrigger><Enabled>true</Enabled>{user}</LogonTrigger></Triggers>\n\
  <Principals><Principal id=\"Author\">{user}<LogonType>InteractiveToken</LogonType><RunLevel>HighestAvailable</RunLevel></Principal></Principals>\n\
  <Settings>\n\
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>\n\
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>\n\
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>\n\
    <AllowHardTerminate>true</AllowHardTerminate>\n\
    <StartWhenAvailable>false</StartWhenAvailable>\n\
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>\n\
    <AllowStartOnDemand>true</AllowStartOnDemand>\n\
    <Enabled>true</Enabled>\n\
    <Hidden>false</Hidden>\n\
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>\n\
    <Priority>7</Priority>\n\
  </Settings>\n\
  <Actions Context=\"Author\"><Exec><Command>\"{exe}\"</Command><Arguments>--tray</Arguments></Exec></Actions>\n\
</Task>\n",
        user = user_xml,
        exe = xml_escape(exe)
    );
    let mut bytes: Vec<u8> = vec![0xFF, 0xFE]; // UTF-16 LE byte order mark
    for u in xml.encode_utf16() {
        bytes.extend_from_slice(&u.to_le_bytes());
    }
    let path = std::env::temp_dir().join("BetterPalm_task.xml");
    if std::fs::write(&path, bytes).is_err() {
        return;
    }
    let path_s = path.to_string_lossy().to_string();
    let ok = run_schtasks(["/Create", "/TN", TASK_NAME, "/XML", path_s.as_str(), "/F"]);
    let _ = std::fs::remove_file(&path);
    if !ok {
        log("Note: battery-friendly task settings could not be applied; using the basic startup task");
    }
}

fn apply_autostart(enable: bool) -> Result<(), String> {
    if enable {
        let exe = std::env::current_exe()
            .map_err(|e| format!("Cannot determine the executable path: {}", e))?;
        let exe_s = exe.to_string_lossy().to_string();
        let tr = format!("\"{}\" --tray", exe_s);
        let ok = run_schtasks([
            "/Create", "/TN", TASK_NAME, "/SC", "ONLOGON", "/RL", "HIGHEST", "/TR", tr.as_str(), "/F",
        ]);
        if !ok {
            refresh_autostart();
            return Err("Could not create the startup task.".to_string());
        }
        refine_task(&exe_s);
    } else {
        let _ = run_schtasks(["/Delete", "/TN", TASK_NAME, "/F"]);
    }
    refresh_autostart();
    if AUTOSTART.load(SeqCst) != enable {
        return Err(if enable {
            "The startup task could not be created.".to_string()
        } else {
            "The startup task could not be removed.".to_string()
        });
    }
    log(if enable { "Launch at startup ENABLED" } else { "Launch at startup DISABLED" });
    Ok(())
}

// ---------------------------------------------------------------------------
// UI state, tray and settings window (main thread)
// ---------------------------------------------------------------------------
#[derive(Clone, Serialize)]
#[serde(rename_all = "camelCase")]
struct StateDto {
    pen_in_range: bool,
    touch_disabled: bool,
    test_mode: bool,
    paused: bool,
    manual_lock: bool,
    debounce_ms: u32,
    autostart: bool,
    hotkey_ok: bool,
    raw_input_ok: bool,
    devices_found: bool,
    device_summary: String,
}

fn snapshot() -> StateDto {
    StateDto {
        pen_in_range: PEN_IN_RANGE.load(SeqCst),
        touch_disabled: TOUCH_OFF.load(SeqCst),
        test_mode: TEST_MODE.load(SeqCst),
        paused: PAUSED.load(SeqCst),
        manual_lock: MANUAL_LOCK.load(SeqCst),
        debounce_ms: DEBOUNCE_MS.load(SeqCst),
        autostart: AUTOSTART.load(SeqCst),
        hotkey_ok: HOTKEY_OK.load(SeqCst),
        raw_input_ok: RAW_OK.load(SeqCst),
        devices_found: DEVICES_FOUND.load(SeqCst),
        device_summary: lock(&DEVICE_SUMMARY).clone(),
    }
}

// (icon colour index, tooltip): 0 green, 1 red, 2 amber, 3 gray
fn current_look() -> (usize, String) {
    let (idx, text) = if TOUCH_OFF.load(SeqCst) {
        if MANUAL_LOCK.load(SeqCst) {
            (1, "Touch disabled manually (Ctrl+Alt+T to enable)")
        } else {
            (1, "Pen active - touch disabled")
        }
    } else if PAUSED.load(SeqCst) {
        (3, "Paused")
    } else if TEST_MODE.load(SeqCst) {
        if PEN_IN_RANGE.load(SeqCst) {
            (1, "Test mode - pen detected (touch stays on)")
        } else {
            (2, "Test mode - detection only")
        }
    } else {
        (0, "Touch enabled - waiting for pen")
    };
    (idx, format!("{} - {}", APP_NAME, text))
}

fn tray_image(idx: usize) -> tauri::image::Image<'static> {
    let (r, g, b): (u8, u8, u8) = match idx {
        0 => (52, 211, 153),
        1 => (248, 113, 113),
        2 => (251, 191, 36),
        _ => (107, 114, 128),
    };
    let size: u32 = 32;
    let s = size as usize;
    let mut px = vec![0u8; s * s * 4];
    let c = s as f32 / 2.0;
    let rad = c - 1.5;
    let ring_w = 3.0f32;
    for y in 0..s {
        for x in 0..s {
            let dx = x as f32 + 0.5 - c;
            let dy = y as f32 + 0.5 - c;
            let d = (dx * dx + dy * dy).sqrt();
            let cov = (rad + 0.5 - d).clamp(0.0, 1.0);
            if cov <= 0.0 {
                continue;
            }
            let (cr, cg, cb) = if d > rad - ring_w + 0.5 {
                ((r as u16 * 55 / 100) as u8, (g as u16 * 55 / 100) as u8, (b as u16 * 55 / 100) as u8)
            } else {
                (r, g, b)
            };
            let i = (y * s + x) * 4;
            px[i] = cr;
            px[i + 1] = cg;
            px[i + 2] = cb;
            px[i + 3] = (cov * 255.0) as u8;
        }
    }
    tauri::image::Image::new_owned(px, size, size)
}

fn menu_signature() -> u32 {
    let deb_idx = DEBOUNCE_CHOICES
        .iter()
        .position(|&d| d == DEBOUNCE_MS.load(SeqCst))
        .unwrap_or(0) as u32;
    (TEST_MODE.load(SeqCst) as u32)
        | ((PAUSED.load(SeqCst) as u32) << 1)
        | ((AUTOSTART.load(SeqCst) as u32) << 2)
        | (deb_idx << 3)
}

fn build_menu(app: &AppHandle) -> tauri::Result<Menu<Wry>> {
    let open = MenuItem::with_id(app, "open", "Open BetterPalm", true, None::<&str>)?;
    let test = CheckMenuItem::with_id(app, "test", "Test Mode", true, TEST_MODE.load(SeqCst), None::<&str>)?;
    let pause = MenuItem::with_id(
        app,
        "pause",
        if PAUSED.load(SeqCst) { "Resume" } else { "Pause" },
        true,
        None::<&str>,
    )?;
    let mut sub = SubmenuBuilder::new(app, "Debounce");
    for ms in DEBOUNCE_CHOICES {
        let item = CheckMenuItem::with_id(
            app,
            format!("deb_{}", ms),
            format!("{} ms", ms),
            true,
            DEBOUNCE_MS.load(SeqCst) == ms,
            None::<&str>,
        )?;
        sub = sub.item(&item);
    }
    let deb_sub = sub.build()?;
    let autostart = CheckMenuItem::with_id(
        app,
        "autostart",
        "Launch at Startup",
        true,
        AUTOSTART.load(SeqCst),
        None::<&str>,
    )?;
    let log_item = MenuItem::with_id(app, "log", "Open Log", true, None::<&str>)?;
    let enable = MenuItem::with_id(app, "enable_now", "Enable Touch Now", true, None::<&str>)?;
    let quit = MenuItem::with_id(app, "quit", "Quit", true, None::<&str>)?;
    MenuBuilder::new(app)
        .item(&open)
        .separator()
        .item(&test)
        .item(&pause)
        .item(&deb_sub)
        .item(&autostart)
        .separator()
        .item(&log_item)
        .item(&enable)
        .separator()
        .item(&quit)
        .build()
}

fn update_tray(app: &AppHandle) {
    if let Some(tray) = app.tray_by_id("main") {
        let (idx, tip) = current_look();
        let _ = tray.set_icon(Some(tray_image(idx)));
        let _ = tray.set_tooltip(Some(tip));
        let sig = menu_signature();
        if MENU_SIG.swap(sig, SeqCst) != sig {
            if let Ok(menu) = build_menu(app) {
                let _ = tray.set_menu(Some(menu));
            }
        }
    }
}

// Safe to call from any thread: the work is moved to the main thread.
fn publish_state() {
    if SHUTTING_DOWN.load(SeqCst) {
        return;
    }
    if let Some(app) = APP.get() {
        let a = app.clone();
        let _ = app.run_on_main_thread(move || {
            update_tray(&a);
            if a.get_webview_window("main").is_some() {
                let _ = a.emit("state", snapshot());
            }
        });
    }
}

// Creates the settings window on demand. Must run on the main thread.
fn open_settings(app: &AppHandle) {
    if let Some(win) = app.get_webview_window("main") {
        let _ = win.unminimize();
        let _ = win.show();
        let _ = win.set_focus();
        return;
    }
    let built = WebviewWindowBuilder::new(app, "main", WebviewUrl::App("index.html".into()))
        .title(APP_NAME)
        .inner_size(420.0, 560.0)
        .resizable(false)
        .maximizable(false)
        .decorations(false)
        .center()
        .focused(true)
        .theme(Some(tauri::Theme::Dark))
        .build();
    if let Err(e) = built {
        log(&format!("Could not open the settings window: {}", e));
    }
    std::thread::spawn(|| {
        refresh_autostart();
        refresh_devices();
        publish_state();
    });
}

fn open_settings_from_any_thread(app: &AppHandle) {
    let a = app.clone();
    let _ = app.run_on_main_thread(move || open_settings(&a));
}

fn open_log() {
    let path = config_dir().join(LOG_NAME);
    let _ = OpenOptions::new().create(true).append(true).open(&path);
    let _ = Command::new("notepad.exe").arg(&path).spawn();
}

fn on_tray_menu(app: &AppHandle, id: &str) {
    match id {
        "open" => open_settings(app),
        "test" => apply_test_mode(!TEST_MODE.load(SeqCst)),
        "pause" => apply_paused(!PAUSED.load(SeqCst)),
        "autostart" => {
            let want = !AUTOSTART.load(SeqCst);
            std::thread::spawn(move || {
                if let Err(e) = apply_autostart(want) {
                    log(&e);
                }
                publish_state();
            });
        }
        "log" => open_log(),
        "enable_now" => request_force_enable(),
        "quit" => app.exit(0),
        other => {
            if let Some(ms) = other.strip_prefix("deb_").and_then(|s| s.parse::<u32>().ok()) {
                apply_debounce(ms);
            }
        }
    }
}

fn build_tray(app: &tauri::App) -> tauri::Result<()> {
    let handle = app.handle().clone();
    let (idx, tip) = current_look();
    let menu = build_menu(&handle)?;
    MENU_SIG.store(menu_signature(), SeqCst);
    #[allow(deprecated)]
    let tray = TrayIconBuilder::with_id("main")
        .icon(tray_image(idx))
        .tooltip(&tip)
        .menu(&menu)
        .menu_on_left_click(false)
        .on_menu_event(|app, event| {
            let id: &str = event.id().as_ref();
            on_tray_menu(app, id);
        })
        .on_tray_icon_event(|tray, event| {
            if let TrayIconEvent::Click {
                button: MouseButton::Left,
                button_state: MouseButtonState::Up,
                ..
            } = event
            {
                open_settings(tray.app_handle());
            }
        })
        .build(&handle)?;
    let _ = tray;
    Ok(())
}

// ---------------------------------------------------------------------------
// Tauri commands (called from ui/index.html)
// ---------------------------------------------------------------------------
#[tauri::command]
fn get_state() -> StateDto {
    snapshot()
}

#[tauri::command]
async fn set_test_mode(enabled: bool) -> StateDto {
    apply_test_mode(enabled);
    snapshot()
}

#[tauri::command]
async fn set_paused(paused: bool) -> StateDto {
    apply_paused(paused);
    snapshot()
}

#[tauri::command]
async fn set_debounce(ms: u32) -> StateDto {
    apply_debounce(ms);
    snapshot()
}

#[tauri::command]
async fn set_autostart(enabled: bool) -> Result<StateDto, String> {
    let r = apply_autostart(enabled);
    publish_state();
    r?;
    Ok(snapshot())
}

#[tauri::command]
async fn enable_touch_now() -> StateDto {
    request_force_enable();
    snapshot()
}

#[tauri::command]
fn open_log_file() {
    open_log();
}

#[tauri::command]
fn quit_app(app: AppHandle) {
    app.exit(0);
}

#[tauri::command]
fn window_minimize(window: tauri::WebviewWindow) {
    let _ = window.minimize();
}

// Destroys (not hides) the window so the WebView2 processes exit and RAM drops.
#[tauri::command]
fn window_close(window: tauri::WebviewWindow) {
    let _ = window.destroy();
}

// ---------------------------------------------------------------------------
// Engine thread: Raw Input pen "In Range", hotkey, power events, timers
// ---------------------------------------------------------------------------
unsafe fn raw_dev_name(hdev: usize) -> String {
    let mut n: u32 = 0;
    if GetRawInputDeviceInfoW(hdev as _, RIDI_DEVICENAME, null_mut(), &mut n) == u32::MAX || n == 0 {
        return String::new();
    }
    let mut buf = vec![0u16; n as usize + 1];
    let r = GetRawInputDeviceInfoW(hdev as _, RIDI_DEVICENAME, buf.as_mut_ptr() as *mut c_void, &mut n);
    if r == u32::MAX {
        String::new()
    } else {
        from_w(&buf)
    }
}

unsafe fn fetch_ppd(hdev: usize) -> Vec<u64> {
    let mut sz: u32 = 0;
    if GetRawInputDeviceInfoW(hdev as _, RIDI_PREPARSEDDATA, null_mut(), &mut sz) == u32::MAX || sz == 0 {
        return Vec::new();
    }
    let mut v = vec![0u64; (sz as usize + 7) / 8];
    let r = GetRawInputDeviceInfoW(hdev as _, RIDI_PREPARSEDDATA, v.as_mut_ptr() as *mut c_void, &mut sz);
    if r == u32::MAX {
        Vec::new()
    } else {
        v
    }
}

// Cached preparsed-data pointer for a pen device (null when unavailable).
unsafe fn ppd_for(hdev: usize) -> *mut u64 {
    let existing = PPD_CACHE.with(|c| {
        c.borrow_mut().iter_mut().find(|e| e.0 == hdev).map(|e| {
            if e.1.is_empty() {
                null_mut()
            } else {
                e.1.as_mut_ptr()
            }
        })
    });
    if let Some(p) = existing {
        return p;
    }
    let name = raw_dev_name(hdev);
    log(&format!("New pen device seen: {}", name));
    let v = fetch_ppd(hdev);
    if v.is_empty() {
        log("WARNING: could not read HID preparsed data for this pen device");
    }
    PPD_CACHE.with(|c| {
        let mut c = c.borrow_mut();
        if c.len() >= 16 {
            c.clear();
        }
        c.push((hdev, v));
        c.last_mut()
            .map(|e| if e.1.is_empty() { null_mut() } else { e.1.as_mut_ptr() })
            .unwrap_or(null_mut())
    })
}

unsafe fn handle_raw_input(lparam: LPARAM) {
    let hdr_sz = size_of::<RAWINPUTHEADER>() as u32;
    let mut size: u32 = 0;
    if GetRawInputData(lparam as _, RID_INPUT, null_mut(), &mut size, hdr_sz) == u32::MAX || size == 0 {
        return;
    }
    let mut buf = vec![0u64; (size as usize + 7) / 8]; // 8-byte aligned
    let got = GetRawInputData(lparam as _, RID_INPUT, buf.as_mut_ptr() as *mut c_void, &mut size, hdr_sz);
    if got == u32::MAX || got as usize > buf.len() * 8 {
        return;
    }
    let base = buf.as_ptr() as *const u8;
    let header = &*(base as *const RAWINPUTHEADER);
    if header.dwType != RIM_TYPEHID || (got as usize) < hdr_sz as usize + 8 {
        return;
    }
    let hdev = header.hDevice as usize;
    let hid = base.add(hdr_sz as usize);
    let size_hid = (hid as *const u32).read_unaligned() as usize;
    let count = (hid.add(4) as *const u32).read_unaligned() as usize;
    if size_hid == 0 || count == 0 || hdr_sz as usize + 8 + size_hid * count > got as usize {
        return;
    }
    let ppd = ppd_for(hdev);
    if ppd.is_null() {
        return;
    }
    let data = hid.add(8);
    for i in 0..count {
        let rep = data.add(i * size_hid);
        if REPORT_LOGS.fetch_add(1, SeqCst) < 6 {
            let n = size_hid.min(24);
            let bytes = core::slice::from_raw_parts(rep, n);
            let hex: Vec<String> = bytes.iter().map(|b| format!("{:02X}", b)).collect();
            log(&format!("Raw pen report ({} bytes): {}", size_hid, hex.join(" ")));
        }
        let mut usages = [0u16; 32];
        let mut ulen: u32 = usages.len() as u32;
        let st = HidP_GetUsages(
            0, // HidP_Input
            HID_USAGE_PAGE_DIGITIZER,
            0,
            usages.as_mut_ptr(),
            &mut ulen,
            ppd as _,
            rep as *mut u8 as _,
            size_hid as u32,
        );
        if st == HIDP_STATUS_SUCCESS {
            let n = (ulen as usize).min(usages.len());
            on_pen_state(usages[..n].contains(&HID_USAGE_IN_RANGE));
        } else if DIAG_COUNT.fetch_add(1, SeqCst) < 10 {
            log(&format!("HidP_GetUsages status: 0x{:08X}", st as u32));
        }
    }
}

// Sleep/resume fail-safe: never leave the touch screen stuck disabled after wake.
fn on_power(suspending: bool) {
    PEN_IN_RANGE.store(false, SeqCst);
    MANUAL_LOCK.store(false, SeqCst);
    kill_timer(TIMER_DEBOUNCE);
    touch_enable(if suspending { "system suspend" } else { "system resume" });
    if !suspending {
        // Devices re-initialize a moment after wake: check again shortly.
        arm_timer(TIMER_RESUME, 3000);
    }
    publish_state();
}

unsafe extern "system" fn engine_proc(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match catch_unwind(AssertUnwindSafe(|| unsafe { engine_proc_inner(hwnd, msg, wparam, lparam) })) {
        Ok(v) => v,
        Err(_) => 0, // the panic hook already re-enabled the touch screen
    }
}

unsafe fn engine_proc_inner(hwnd: HWND, msg: u32, wparam: WPARAM, lparam: LPARAM) -> LRESULT {
    match msg {
        WM_INPUT => {
            handle_raw_input(lparam);
            DefWindowProcW(hwnd, msg, wparam, lparam)
        }
        WM_RECONCILE => {
            reconcile();
            0
        }
        WM_FORCE_ENABLE => {
            kill_timer(TIMER_DEBOUNCE);
            MANUAL_LOCK.store(false, SeqCst);
            touch_enable("user request");
            publish_state();
            0
        }
        WM_HOTKEY => {
            if wparam == HOTKEY_ID as usize {
                manual_toggle();
            }
            0
        }
        WM_TIMER => {
            if wparam == TIMER_DEBOUNCE {
                kill_timer(TIMER_DEBOUNCE);
                if !PEN_IN_RANGE.load(SeqCst) && !MANUAL_LOCK.load(SeqCst) && TOUCH_OFF.load(SeqCst) {
                    touch_enable("pen left range, debounce elapsed");
                }
                publish_state();
            } else if wparam == TIMER_RESUME {
                kill_timer(TIMER_RESUME);
                touch_enable("post-resume re-check");
                std::thread::spawn(|| {
                    refresh_devices();
                    publish_state();
                });
            }
            0
        }
        WM_POWERBROADCAST => {
            match wparam {
                PBT_APMSUSPEND => on_power(true),
                PBT_APMRESUMEAUTOMATIC | PBT_APMRESUMESUSPEND => on_power(false),
                _ => {}
            }
            1
        }
        WM_QUERYENDSESSION => 1,
        WM_ENDSESSION => {
            if wparam != 0 {
                touch_enable("session ending");
            }
            0
        }
        _ => DefWindowProcW(hwnd, msg, wparam, lparam),
    }
}

fn engine_main() {
    unsafe {
        let hinst = GetModuleHandleW(null());
        let class = w("BetterPalmEngineWindow");
        let mut wc: WNDCLASSEXW = zeroed();
        wc.cbSize = size_of::<WNDCLASSEXW>() as u32;
        wc.lpfnWndProc = Some(engine_proc);
        wc.hInstance = hinst as _;
        wc.lpszClassName = class.as_ptr();
        if RegisterClassExW(&wc) == 0 {
            log("ERROR: could not register the engine window class");
            RAW_OK.store(false, SeqCst);
            HOTKEY_OK.store(false, SeqCst);
            publish_state();
            return;
        }
        // Hidden, never-shown top-level window. (Message-only windows do not receive
        // broadcast messages such as WM_POWERBROADCAST, so a normal hidden window is used.)
        let hwnd = CreateWindowExW(
            0,
            class.as_ptr(),
            w(APP_NAME).as_ptr(),
            0,
            0,
            0,
            0,
            0,
            NULL_HWND,
            0 as _,
            hinst as _,
            null(),
        );
        if (hwnd as usize) == 0 {
            log("ERROR: could not create the engine window");
            RAW_OK.store(false, SeqCst);
            HOTKEY_OK.store(false, SeqCst);
            publish_state();
            return;
        }
        ENGINE_HWND.store(hwnd as usize, SeqCst);

        let rid = RAWINPUTDEVICE {
            usUsagePage: HID_USAGE_PAGE_DIGITIZER,
            usUsage: HID_USAGE_PEN,
            dwFlags: RIDEV_INPUTSINK,
            hwndTarget: hwnd,
        };
        let raw_ok = RegisterRawInputDevices(&rid, 1, size_of::<RAWINPUTDEVICE>() as u32) != 0;
        RAW_OK.store(raw_ok, SeqCst);
        if !raw_ok {
            log("ERROR: Raw Input registration failed (pen signals cannot be read)");
        }

        let hk_ok = RegisterHotKey(hwnd, HOTKEY_ID, MOD_CONTROL | MOD_ALT | MOD_NOREPEAT, VK_T) != 0;
        HOTKEY_OK.store(hk_ok, SeqCst);
        if !hk_ok {
            log("WARNING: the Ctrl+Alt+T hotkey could not be registered (used by another app?)");
        }
        publish_state();

        let mut msg: MSG = zeroed();
        while GetMessageW(&mut msg, NULL_HWND, 0, 0) > 0 {
            TranslateMessage(&msg);
            DispatchMessageW(&msg);
        }
    }
}

// ---------------------------------------------------------------------------
// Elevation and entry point
// ---------------------------------------------------------------------------
fn quote_arg(a: &str) -> String {
    if !a.is_empty() && !a.contains(|c: char| c == ' ' || c == '\t' || c == '"') {
        return a.to_string();
    }
    format!("\"{}\"", a.replace('"', "\\\""))
}

// Re-launches this exe elevated ("runas"), forwarding the command-line arguments.
fn relaunch_elevated() -> bool {
    let exe = match std::env::current_exe() {
        Ok(p) => p,
        Err(_) => return false,
    };
    let params: Vec<String> = std::env::args().skip(1).map(|a| quote_arg(&a)).collect();
    let r = unsafe {
        ShellExecuteW(
            NULL_HWND,
            w("runas").as_ptr(),
            w(&exe.to_string_lossy()).as_ptr(),
            w(&params.join(" ")).as_ptr(),
            null(),
            1,
        )
    };
    (r as isize) > 32
}

fn main() {
    let admin = unsafe { IsUserAnAdmin() } != 0;
    if !admin {
        if !relaunch_elevated() {
            msgbox(
                "BetterPalm needs administrator rights to switch the touch screen on and off.\n\nPlease run it again and accept the Windows prompt.",
                MB_OK | MB_ICONWARNING,
            );
        }
        return;
    }
    IS_ADMIN.store(true, SeqCst);

    // Normal exit / unwinding: the touch screen is re-enabled by Drop.
    let _guard = SafetyGuard;

    // Unexpected error: re-enable the touch screen from the panic hook.
    std::panic::set_hook(Box::new(|info| {
        log(&format!("PANIC: {}", info));
        touch_enable_impl("panic", false);
    }));

    let first_run = !load_config();
    if first_run {
        save_config();
    }
    let tray_mode = std::env::args().any(|a| a == "--tray");

    let result = tauri::Builder::default()
        // Must be the first plugin. A second copy hands over to this one and exits.
        .plugin(tauri_plugin_single_instance::init(|app, args, _cwd| {
            if !args.iter().any(|a| a == "--tray") {
                open_settings_from_any_thread(app);
            }
        }))
        .invoke_handler(tauri::generate_handler![
            get_state,
            set_test_mode,
            set_paused,
            set_debounce,
            set_autostart,
            enable_touch_now,
            open_log_file,
            quit_app,
            window_minimize,
            window_close
        ])
        .setup(move |app| {
            let handle = app.handle().clone();
            let _ = APP.set(handle.clone());
            build_tray(app)?;
            std::thread::Builder::new()
                .name("betterpalm-engine".into())
                .spawn(engine_main)?;
            log(&format!(
                "=== BetterPalm started | test_mode={} | debounce={} ms ===",
                TEST_MODE.load(SeqCst),
                DEBOUNCE_MS.load(SeqCst)
            ));
            std::thread::spawn(|| {
                // If a previous session ended with the touch screen disabled, undo it.
                touch_enable("startup safety");
                if TEST_MODE.load(SeqCst) {
                    unsafe { log_hid_inventory() };
                }
                refresh_autostart();
                refresh_devices();
                publish_state();
            });
            if !tray_mode {
                open_settings(&handle);
            }
            Ok(())
        })
        .build(tauri::generate_context!());

    match result {
        Ok(app) => {
            app.run(|_app, event| match event {
                RunEvent::ExitRequested { code, api, .. } => {
                    // Closing the last window must not quit: BetterPalm lives in the tray.
                    if code.is_none() {
                        api.prevent_exit();
                    }
                }
                RunEvent::Exit => {
                    SHUTTING_DOWN.store(true, SeqCst);
                    touch_enable("application exit");
                }
                _ => {}
            });
        }
        Err(e) => {
            log(&format!("Failed to start the application: {}", e));
            msgbox(
                "BetterPalm could not start. Details were written to BetterPalm.log (in %APPDATA%\\BetterPalm).",
                MB_OK | MB_ICONWARNING,
            );
        }
    }
}
