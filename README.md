# BetterPalm
<img width="1792" height="896" alt="betterpalm" src="https://github.com/user-attachments/assets/44c28e99-1e28-4739-9c0a-18a2ec18f0a4" />

![Windows](https://img.shields.io/badge/Windows-0078D6?style=for-the-badge&logo=windows&logoColor=white)
![Rust](https://img.shields.io/badge/Rust-000000?style=for-the-badge&logo=rust&logoColor=white)


BetterPalm is a tiny, free and open-source palm rejection helper for Windows 11 touch + pen 2-in-1 devices (for example MPP 2.0 pens). When the pen comes near the screen, BetterPalm switches the **touch screen** off. When the pen leaves, the touch screen comes back after a short, adjustable delay.

It runs in the system tray, with a sleek dark settings window that only exists while you are using it.

## How it works

1. **Pen detection:** Windows Raw Input listens in the background for the HID Digitizer Pen (usage page `0x0D`, usage `0x02`) `In Range` signal (`0x32`). The cursor is never inspected.
2. **Touch screen detection (language independent):** BetterPalm enumerates HID device interfaces and picks the ones whose top-level collection is Digitizer / Touch Screen (usage page `0x0D`, usage `0x04`). This works on every Windows display language. The device name `HID-compliant touch screen` is only a secondary fallback.
3. **Switching:** only the touch screen device is disabled and re-enabled through SetupAPI. The pen digitizer and the parent I2C controller are never touched.
4. **Debounce:** once the pen leaves, touch returns after 50, 100, 250, 500, 1000 (default) or 1500 ms.

## Download and install

1. Download the latest BetterPalm release from the releases tab. Unzip it to get `BetterPalm.exe`.
2. Put `BetterPalm.exe` in a permanent folder and run it. Windows asks for administrator permission (required to switch a device off and on).

The exe is portable: no installer, no extra runtime. It uses the Microsoft Edge WebView2 runtime that ships with Windows 11 for the settings window.

## First run: Test Mode

BetterPalm starts with **Test Mode ON**. Nothing is disabled; you only see detection.

1. Bring the pen close to the screen. The Pen card should show **In Range**, and the tray icon turns red.
2. Check the detected device line shows your touch screen.
3. Turn **Test Mode** off. From now on the touch screen is switched off while the pen is in range.

## Settings window

- **Pen / Touch Screen** live status cards and the detected device line.
- **Test Mode**, **Paused**, **Launch at Startup** switches.
- **Debounce delay:** 50, 100, 250, 500, 1000 or 1500 ms.
- **Enable Touch Now:** emergency button that re-enables the touch screen immediately.
- **View Log** and **Quit BetterPalm** in the footer.

Closing the window with X **destroys** it, so the WebView2 processes exit and only the small tray process remains. Left-click the tray icon (or use **Open BetterPalm**) to open it again.

## Tray icon

| Color | Meaning |
|-------|---------|
| Green | Touch enabled, waiting for the pen |
| Red | Pen detected / touch disabled |
| Amber | Test mode (detection only) |
| Gray | Paused |

Right-click menu: Open BetterPalm, Test Mode, Pause / Resume, Debounce, Launch at Startup, Open Log, Enable Touch Now, Quit.

## Launch at Startup

Toggle **Launch at Startup** in the window or the tray menu. BetterPalm creates a scheduled task named `BetterPalm` (runs at sign-in with highest privileges, starts silently in the tray with `--tray`). No manual Task Scheduler setup is needed. The task is also configured to run on battery power. If you move the exe, switch the option off and on again.

## Safety

- **Ctrl + Alt + T** toggles the touch screen at any time, in every mode.
- The touch screen is re-enabled when BetterPalm quits, when the session ends, on a crash (panic), when the PC goes to sleep or wakes up, and at every start.
- If the touch screen is ever left off: start BetterPalm again, or open **Device Manager** (`Win + X`), expand **Human Interface Devices**, right-click the touch screen device and choose **Enable device**.

## Files

Everything is stored in `%APPDATA%\BetterPalm\`:

- `config.ini` - `test_mode`, `debounce_ms` and remembered touch device IDs (plain `key=value`).
- `BetterPalm.log` - detection and switching log (trimmed automatically).

## Warnings

- Use at your own risk. BetterPalm changes the state of a device driver.
- The touch screen is disabled persistently at the device level (it survives a reboot); that is why BetterPalm re-enables it on start.
- On some devices touch and pen share one HID device. In that case disabling touch may affect the pen too. Try Test Mode first.
- Some devices may not deliver the pen `In Range` signal through Raw Input. If the Pen card never shows **In Range**, attach `BetterPalm.log` to an issue.
- Unsigned programs can trigger SmartScreen or antivirus warnings. The source code is open so you can build it yourself.
- Built for x64 Windows. On ARM64 Windows it runs through emulation.

## Build

The workflow in `.github/workflows/build.yml` runs on `windows-latest`. It generates the app icons with Python Pillow, builds with `cargo build --release --manifest-path src-tauri/Cargo.toml` and uploads `src-tauri/target/release/BetterPalm.exe` as an artifact. The settings page (`ui/index.html`) is plain HTML/CSS/JS embedded into the exe by Tauri v2; there is no Node.js or npm step.

## License

MIT.

