// SPDX-License-Identifier: GPL-2.0-only
//! The Test page's device I/O: the evdev reader thread and the two
//! guarded force-feedback simulations.
//!
//! All the pure logic (event decoding, degree conversion, button naming)
//! lives in `logi_wheel_core::evtest`; this module owns the file handles,
//! the read loop's ~30 Hz throttling, and the `EVIOCSFF`/`EVIOCRMFF`
//! ioctls the simulations need (kept here, not in core, so the core
//! crate stays dependency-free). The `ff_effect` layout mirrors the
//! ffb-proxy crate's `sink` module: the kernel struct's trailing union
//! is a plain 8-byte-aligned byte array written via explicit offsets,
//! which is what makes `size_of` (baked into the ioctl request number)
//! match the kernel's 48 bytes.

use std::io::{Read, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::os::unix::io::AsRawFd;
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use logi_wheel_core::evtest::{self, TestEvent, EVENT_SIZE};
use logi_wheel_core::WheelModel;

/// One UI push worth of live wheel state. `buttons` is parallel to
/// whichever code list `Reader::start` was given (see
/// `evtest::button_codes_for_model`, model-dependent: the RS50/G PRO
/// diagram's `WHEEL_BUTTONS` codes, or the G923's own captured
/// `G923_BUTTONS` codes); `axes` holds throttle/brake/clutch/handbrake raw
/// values in that order.
#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    pub steering_raw: i32,
    pub buttons: Vec<bool>,
    pub hat: (i32, i32),
    pub axes: [i32; 4],
    pub gear: i32,
    pub adapter_gear: i32,
    pub shifter_connected: bool,
    pub shifter_mode: String,
    /// Physical mode of the RS Shifter & Handbrake, independent of its connection path.
    pub rs_mode: String,
    pub seq_shift_up: bool,
    pub seq_shift_down: bool,
    pub digital_handbrake: bool,
    pub handbrake_connected: bool,
    pub base_handbrake_connected: bool,
    pub adapter_connected: bool,
    pub base_adapter_connected: bool,
}

/// How often the reader pushes a fresh [`Snapshot`] at most.
const PUSH_INTERVAL: Duration = Duration::from_millis(33);
/// The idle sleep between non-blocking read sweeps.
const POLL_SLEEP: Duration = Duration::from_millis(5);
/// How often the reader re-checks USB and wheel-base accessory hotplug state.
const HOTPLUG_INTERVAL: Duration = Duration::from_secs(1);

/// The Test page's reader thread: owns the wheel's evdev node opened
/// read-only and non-blocking, decodes events, and pushes throttled
/// snapshots through `on_snapshot` (called on the reader thread; the
/// caller hops to the UI thread itself). `on_gone` fires once if the
/// device disappears mid-session.
pub struct Reader {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

fn open_standalone_shifter(wheel_path: &str) -> Option<std::fs::File> {
    let s = evtest::discover_shifter_input()?;
    if s.event_path == wheel_path {
        return None;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&s.event_path)
        .ok()
}

fn open_standalone_handbrake(wheel_path: &str) -> Option<std::fs::File> {
    let s = evtest::discover_handbrake_input()?;
    if s.event_path == wheel_path {
        return None;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&s.event_path)
        .ok()
}

fn open_standalone_adapter(wheel_path: &str) -> Option<std::fs::File> {
    let s = evtest::discover_racing_adapter_input()?;
    if s.event_path == wheel_path {
        return None;
    }
    std::fs::OpenOptions::new()
        .read(true)
        .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
        .open(&s.event_path)
        .ok()
}

fn probe_base_accessories(sysfs_dir: Option<&Path>) -> (bool, bool, bool) {
    let Some(dir) = sysfs_dir else {
        return (false, false, false);
    };
    let acc_path = dir.join("wheel_accessory");
    let Ok(name) = std::fs::read_to_string(acc_path) else {
        return (false, false, false);
    };
    let base_hb = name.contains("Handbrake");
    let base_hs = name.contains("RS H-Shifter");
    let base_ad = name.contains("Racing Adapter");
    (base_hb, base_hs, base_ad)
}

fn read_rs_mode(standalone: bool, base: bool, sysfs_dir: Option<&Path>) -> Option<String> {
    if standalone {
        return logi_wheel_core::standalone_rs::read(
            logi_wheel_core::standalone_rs::MODE_ATTR,
        )
        .ok();
    }
    if base {
        return sysfs_dir
            .and_then(|dir| std::fs::read_to_string(dir.join("wheel_accessory_mode")).ok())
            .map(|mode| mode.trim().to_string());
    }
    Some(String::new())
}

/// Sample current evdev state as well as transitions. A test page opened
/// while the handbrake is already pulled would otherwise show it at rest
/// until the next movement.
fn current_handbrake_input(file: &std::fs::File) -> Option<(i32, bool, bool, bool)> {
    let mut axis = [0i32; 6]; // struct input_absinfo
    let axis_req = (2u64 << 30) | (std::mem::size_of_val(&axis) as u64) << 16
        | (u64::from(b'E') << 8) | u64::from(0x40 + evtest::ABS_Z);
    // SAFETY: axis points to a writable input_absinfo-sized buffer and the fd
    // stays open for the ioctl. Linux writes the current ABS_Z state into it.
    if unsafe { libc::ioctl(file.as_raw_fd(), axis_req as libc::c_ulong, axis.as_mut_ptr()) } < 0 {
        return None;
    }

    let mut keys = [0u8; 40]; // includes BTN_TRIGGER through BTN_THUMB2
    let key_req = (2u64 << 30) | (keys.len() as u64) << 16 | (u64::from(b'E') << 8) | 0x18;
    // SAFETY: keys is writable for its declared size and file remains open.
    if unsafe { libc::ioctl(file.as_raw_fd(), key_req as libc::c_ulong, keys.as_mut_ptr()) } < 0 {
        return None;
    }
    let pressed = |code: usize| keys[code / 8] & (1 << (code % 8)) != 0;
    Some((axis[0].clamp(0, 1023), pressed(0x120), pressed(0x121), pressed(0x122)))
}

fn read_nonblocking(file: &mut impl Read, buf: &mut [u8]) -> Result<usize, ()> {
    match file.read(buf) {
        Ok(0) => Err(()),
        Ok(n) => Ok(n),
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(0),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(0),
        Err(_) => Err(()),
    }
}

fn scale_rs_handbrake(value: i32) -> i32 {
    // The 10-bit sensor can rest a few counts above zero (the evdev node
    // advertises fuzz=3). Keep the model and bar at rest for that noise.
    if value <= 3 {
        0
    } else if value >= 1020 {
        65535
    } else {
        value * 65535 / 1023
    }
}

/// Read standalone accessories (shifter, handbrake, adapter) and fold into `snapshot`.
fn poll_standalone_devices(
    shifter: &mut Option<std::fs::File>,
    handbrake: &mut Option<std::fs::File>,
    adapter: &mut Option<std::fs::File>,
    snapshot: &mut Snapshot,
    right_paddle_idx: Option<usize>,
    left_paddle_idx: Option<usize>,
) -> bool {
    let mut changed = false;
    if let Some(ref mut s_file) = shifter {
        match poll_standalone_shifter(s_file, snapshot) {
            Ok(true) => changed = true,
            Ok(false) => {}
            Err(()) => *shifter = None,
        }
    }
    if let Some(ref mut hb_file) = handbrake {
        match poll_standalone_handbrake(hb_file, snapshot, right_paddle_idx, left_paddle_idx) {
            Ok(true) => changed = true,
            Ok(false) => {}
            Err(()) => *handbrake = None,
        }
    }
    if let Some(ref mut ad_file) = adapter {
        match poll_standalone_adapter(ad_file, snapshot) {
            Ok(true) => changed = true,
            Ok(false) => {}
            Err(()) => *adapter = None,
        }
    }
    changed
}

fn refresh_accessories(
    wheel_path: &str,
    sysfs_dir: Option<&Path>,
    shifter: &mut Option<std::fs::File>,
    handbrake: &mut Option<std::fs::File>,
    adapter: &mut Option<std::fs::File>,
    snapshot: &mut Snapshot,
) -> bool {
    if shifter.is_none() {
        *shifter = open_standalone_shifter(wheel_path);
    }
    if handbrake.is_none() {
        *handbrake = open_standalone_handbrake(wheel_path);
    }
    if adapter.is_none() {
        *adapter = open_standalone_adapter(wheel_path);
    }
    let (base_hb, base_hs, base_ad) = probe_base_accessories(sysfs_dir);
    let s_usb = shifter.is_some();
    let hb_usb = handbrake.is_some();
    let ad_usb = adapter.is_some();

    let new_handbrake = hb_usb || base_hb;
    let new_rs_mode = read_rs_mode(hb_usb, base_hb, sysfs_dir)
        .unwrap_or_else(|| snapshot.rs_mode.clone());
    let current_input = handbrake.as_ref().and_then(current_handbrake_input);
    let current_axis = current_input.map(|(value, _, _, _)| scale_rs_handbrake(value));
    let new_base_adapter = base_ad && !base_hs;
    let new_shifter = s_usb || base_hs || (snapshot.shifter_connected && !snapshot.base_adapter_connected);
    let new_adapter = ad_usb || new_base_adapter || (snapshot.adapter_connected && snapshot.base_adapter_connected);

    let new_mode = if s_usb || hb_usb {
        "Direct USB".to_string()
    } else if base_hs || base_hb || base_ad || snapshot.shifter_connected || snapshot.adapter_connected {
        if !snapshot.shifter_mode.is_empty() {
            snapshot.shifter_mode.clone()
        } else {
            "Wheel base".to_string()
        }
    } else if ad_usb {
        "Logitech Racing Adapter".to_string()
    } else {
        String::new()
    };

    let changed = snapshot.handbrake_connected != new_handbrake
        || snapshot.base_handbrake_connected != base_hb
        || snapshot.rs_mode != new_rs_mode
        || current_axis.is_some_and(|value| snapshot.axes[3] != value)
        || current_input.is_some_and(|(_, up, down, digital)| {
            snapshot.seq_shift_up != up
                || snapshot.seq_shift_down != down
                || snapshot.digital_handbrake != digital
        })
        || snapshot.shifter_connected != new_shifter
        || snapshot.adapter_connected != new_adapter
        || snapshot.base_adapter_connected != new_base_adapter
        || snapshot.shifter_mode != new_mode;
    snapshot.handbrake_connected = new_handbrake;
    snapshot.base_handbrake_connected = base_hb;
    snapshot.rs_mode = new_rs_mode;
    if let Some((_, up, down, digital)) = current_input {
        snapshot.seq_shift_up = up;
        snapshot.seq_shift_down = down;
        snapshot.digital_handbrake = digital;
    }
    if let Some(value) = current_axis {
        snapshot.axes[3] = value;
    }
    snapshot.shifter_connected = new_shifter;
    snapshot.adapter_connected = new_adapter;
    snapshot.base_adapter_connected = new_base_adapter;
    snapshot.shifter_mode = new_mode;
    if !new_handbrake {
        snapshot.seq_shift_up = false;
        snapshot.seq_shift_down = false;
        snapshot.digital_handbrake = false;
        snapshot.axes[3] = 0;
    }
    if !new_shifter {
        snapshot.gear = 0;
    }
    if !new_adapter {
        snapshot.adapter_gear = 0;
    }
    changed
}

/// Read and fold wheel events from `file` into `snapshot`.
/// Returns `Ok(true)` if anything changed, `Ok(false)` if no visible change or would block,
/// or `Err(())` if the device was disconnected (EOF or fatal error).
fn poll_wheel_events(
    file: &mut std::fs::File,
    buf: &mut [u8; EVENT_SIZE * 64],
    snapshot: &mut Snapshot,
    codes: &[u16],
    axes: evtest::PedalAxes,
    model: WheelModel,
) -> Result<bool, ()> {
    match file.read(buf) {
        Ok(0) => Err(()), // A closed/unplugged evdev node reads EOF.
        Ok(n) => {
            let mut changed = false;
            let (events, _partial) = buf[..n].as_chunks::<EVENT_SIZE>();
            for chunk in events {
                if apply_event(snapshot, chunk, codes, axes, model) {
                    changed = true;
                }
            }
            Ok(changed)
        }
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => Ok(false),
        Err(e) if e.kind() == std::io::ErrorKind::Interrupted => Ok(false),
        Err(_) => Err(()),
    }
}

fn initial_snapshot(
    num_buttons: usize,
    standalone_shifter: bool,
    standalone_handbrake: bool,
    standalone_adapter: bool,
    base_handbrake: bool,
    base_h_shifter: bool,
    base_adapter: bool,
) -> Snapshot {
    let shifter_connected = standalone_shifter || base_h_shifter;
    let handbrake_connected = standalone_handbrake || base_handbrake;
    let base_adapter_connected = base_adapter && !base_h_shifter;
    let adapter_connected = standalone_adapter || base_adapter_connected;
    let shifter_mode = if standalone_shifter || standalone_handbrake {
        "Direct USB".to_string()
    } else if base_h_shifter || base_handbrake || base_adapter {
        "Wheel base".to_string()
    } else if standalone_adapter {
        "Logitech Racing Adapter".to_string()
    } else {
        String::new()
    };
    Snapshot {
        // A wheel at rest sends no reports at all, so seed the
        // steering at center rather than showing full left lock
        // until the first real event arrives.
        steering_raw: evtest::AXIS_MAX / 2,
        buttons: vec![false; num_buttons],
        shifter_connected,
        shifter_mode,
        handbrake_connected,
        base_handbrake_connected: base_handbrake,
        adapter_connected,
        base_adapter_connected,
        ..Snapshot::default()
    }
}

impl Reader {
    /// Open `path` and start the read loop, tracking `codes` (see
    /// `evtest::button_codes_for_model`; `snapshot.buttons` stays parallel
    /// to this exact list for the reader's whole lifetime). Fails fast
    /// (EACCES, ENOENT) so permission problems surface inline instead of
    /// in a dead page.
    pub fn start(
        path: &str,
        model: WheelModel,
        sysfs_dir: Option<std::path::PathBuf>,
        codes: Vec<u16>,
        axes: evtest::PedalAxes,
        on_snapshot: impl Fn(Snapshot) + Send + 'static,
        on_gone: impl FnOnce() + Send + 'static,
    ) -> std::io::Result<Reader> {
        let mut file = std::fs::OpenOptions::new()
            .read(true)
            .custom_flags(libc::O_NONBLOCK | libc::O_CLOEXEC)
            .open(path)?;
        let wheel_path = path.to_string();
        let mut standalone_shifter = open_standalone_shifter(&wheel_path);
        let mut standalone_handbrake = open_standalone_handbrake(&wheel_path);
        let mut standalone_adapter = open_standalone_adapter(&wheel_path);
        let (base_handbrake, base_h_shifter, base_adapter) =
            probe_base_accessories(sysfs_dir.as_deref());
        let standalone_detected = standalone_shifter.is_some();
        let handbrake_detected = standalone_handbrake.is_some();
        let adapter_detected = standalone_adapter.is_some();
        let right_paddle_idx = codes.iter().position(|c| *c == 0x124);
        let left_paddle_idx = codes.iter().position(|c| *c == 0x125);
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut snapshot = initial_snapshot(
                codes.len(),
                standalone_detected,
                handbrake_detected,
                adapter_detected,
                base_handbrake,
                base_h_shifter,
                base_adapter,
            );
            let mut buf = [0u8; EVENT_SIZE * 64];
            let mut dirty = true; // push the initial all-idle state once
            let mut last_push = Instant::now() - PUSH_INTERVAL;
            let mut last_hotplug = Instant::now() - HOTPLUG_INTERVAL;
            loop {
                if thread_stop.load(Ordering::Relaxed) {
                    return;
                }
                if last_hotplug.elapsed() >= HOTPLUG_INTERVAL {
                    if refresh_accessories(
                        &wheel_path,
                        sysfs_dir.as_deref(),
                        &mut standalone_shifter,
                        &mut standalone_handbrake,
                        &mut standalone_adapter,
                        &mut snapshot,
                    ) {
                        dirty = true;
                    }
                    last_hotplug = Instant::now();
                }
                if poll_standalone_devices(
                    &mut standalone_shifter,
                    &mut standalone_handbrake,
                    &mut standalone_adapter,
                    &mut snapshot,
                    right_paddle_idx,
                    left_paddle_idx,
                ) {
                    dirty = true;
                }
                match poll_wheel_events(&mut file, &mut buf, &mut snapshot, &codes, axes, model) {
                    Ok(changed) => {
                        if changed {
                            dirty = true;
                        }
                    }
                    Err(()) => {
                        on_gone();
                        return;
                    }
                }
                if dirty && last_push.elapsed() >= PUSH_INTERVAL {
                    on_snapshot(snapshot.clone());
                    dirty = false;
                    last_push = Instant::now();
                }
                std::thread::sleep(POLL_SLEEP);
            }
        });
        Ok(Reader { stop, handle: Some(handle) })
    }

    /// Signal the thread and wait for it (bounded by `POLL_SLEEP`).
    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Standalone RS input monitor for the accessory page. It deliberately has
/// no wheel argument: the c278 works with another wheel or with no wheel.
pub struct AccessoryReader {
    stop: Arc<AtomicBool>,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl AccessoryReader {
    pub fn start(on_snapshot: impl Fn(Snapshot) + Send + 'static) -> Self {
        let stop = Arc::new(AtomicBool::new(false));
        let thread_stop = stop.clone();
        let handle = std::thread::spawn(move || {
            let mut file: Option<std::fs::File> = None;
            let mut snapshot = Snapshot::default();
            let mut last_hotplug = Instant::now() - HOTPLUG_INTERVAL;
            let mut last_push = Instant::now() - PUSH_INTERVAL;
            let mut pending = false;
            while !thread_stop.load(Ordering::Relaxed) {
                let mut changed = false;
                if last_hotplug.elapsed() >= HOTPLUG_INTERVAL {
                    last_hotplug = Instant::now();
                    if file.is_none() {
                        file = open_standalone_handbrake("");
                    }
                    let connected = file.is_some();
                    if connected != snapshot.handbrake_connected {
                        snapshot = Snapshot::default();
                        snapshot.handbrake_connected = connected;
                        changed = true;
                    }
                    if connected {
                        if let Some(mode) = read_rs_mode(true, false, None) {
                            if mode != snapshot.rs_mode {
                                snapshot.rs_mode = mode;
                                changed = true;
                            }
                        }
                        if let Some((axis, up, down, digital)) =
                            file.as_ref().and_then(current_handbrake_input)
                        {
                            let axis = scale_rs_handbrake(axis);
                            if snapshot.axes[3] != axis || snapshot.seq_shift_up != up
                                || snapshot.seq_shift_down != down
                                || snapshot.digital_handbrake != digital
                            {
                                snapshot.axes[3] = axis;
                                snapshot.seq_shift_up = up;
                                snapshot.seq_shift_down = down;
                                snapshot.digital_handbrake = digital;
                                changed = true;
                            }
                        }
                    }
                }
                if let Some(ref mut input) = file {
                    match poll_standalone_handbrake(input, &mut snapshot, None, None) {
                        Ok(event_changed) => changed |= event_changed,
                        Err(()) => {
                            file = None;
                            snapshot = Snapshot::default();
                            changed = true;
                        }
                    }
                }
                pending |= changed;
                if pending && last_push.elapsed() >= PUSH_INTERVAL {
                    on_snapshot(snapshot.clone());
                    last_push = Instant::now();
                    pending = false;
                }
                std::thread::sleep(POLL_SLEEP);
            }
        });
        Self { stop, handle: Some(handle) }
    }

    pub fn stop(mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

impl Drop for AccessoryReader {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
        if let Some(handle) = self.handle.take() {
            let _ = handle.join();
        }
    }
}

/// Poll standalone USB RS H-Shifter events, updating gear and connection status.
fn poll_standalone_shifter(s_file: &mut std::fs::File, snapshot: &mut Snapshot) -> Result<bool, ()> {
    let mut s_buf = [0u8; EVENT_SIZE * 32];
    let n = read_nonblocking(s_file, &mut s_buf)?;
    if n == 0 {
        return Ok(false);
    }

    let mut changed = false;
    let (events, _partial) = s_buf[..n].as_chunks::<EVENT_SIZE>();
    for chunk in events {
        let (code, pressed) = match evtest::parse_event(chunk) {
            Some(TestEvent::Button { code, pressed }) => (code, pressed),
            _ => continue,
        };

        let gear = match evtest::gear_from_standalone_code(code) {
            Some(g) => g as i32,
            None => continue,
        };

        if pressed {
            snapshot.gear = gear;
            snapshot.shifter_connected = true;
            snapshot.shifter_mode = "Direct USB".to_string();
            changed = true;
        } else if snapshot.gear == gear {
            snapshot.gear = 0;
            changed = true;
        }
    }
    Ok(changed)
}

/// Poll standalone RS Handbrake / Sequential Shifter events.
fn poll_standalone_handbrake(
    hb_file: &mut impl Read,
    snapshot: &mut Snapshot,
    right_paddle_idx: Option<usize>,
    left_paddle_idx: Option<usize>,
) -> Result<bool, ()> {
    let mut hb_buf = [0u8; EVENT_SIZE * 32];
    let n = read_nonblocking(hb_file, &mut hb_buf)?;
    if n == 0 {
        return Ok(false);
    }

    let mut changed = false;
    let (events, _partial) = hb_buf[..n].as_chunks::<EVENT_SIZE>();
    for chunk in events {
        let event = match evtest::parse_event(chunk) {
            Some(e) => e,
            None => continue,
        };

        match event {
            TestEvent::Axis { code: evtest::ABS_Z, value } => {
                // Scale 10-bit analog handbrake (0..1023) to wheel pedal scale (0..65535)
                snapshot.axes[3] = scale_rs_handbrake(value);
                changed = true;
            }
            TestEvent::Button { code: 0x120, pressed } => { // BTN_TRIGGER / 288 (Shift Up)
                snapshot.seq_shift_up = pressed;
                if let Some(idx) = right_paddle_idx {
                    if idx < snapshot.buttons.len() {
                        snapshot.buttons[idx] = pressed;
                    }
                }
                changed = true;
            }
            TestEvent::Button { code: 0x121, pressed } => { // BTN_THUMB / 289 (Shift Down)
                snapshot.seq_shift_down = pressed;
                if let Some(idx) = left_paddle_idx {
                    if idx < snapshot.buttons.len() {
                        snapshot.buttons[idx] = pressed;
                    }
                }
                changed = true;
            }
            TestEvent::Button { code: 0x122, pressed } => { // BTN_THUMB2 / digital handbrake
                snapshot.digital_handbrake = pressed;
                changed = true;
            }
            _ => {}
        }
    }
    Ok(changed)
}

/// Poll standalone Logitech Racing Adapter events, updating pedal axes and legacy shifter gates.
fn poll_standalone_adapter(ad_file: &mut std::fs::File, snapshot: &mut Snapshot) -> Result<bool, ()> {
    let mut ad_buf = [0u8; EVENT_SIZE * 32];
    let n = read_nonblocking(ad_file, &mut ad_buf)?;
    if n == 0 {
        return Ok(false);
    }

    let mut changed = false;
    let (events, _partial) = ad_buf[..n].as_chunks::<EVENT_SIZE>();
    for chunk in events {
        let event = match evtest::parse_event(chunk) {
            Some(e) => e,
            None => continue,
        };

        match event {
            TestEvent::Axis { code, value } => {
                // Scale 12-bit pedal axes (0..4095) to wheel pedal scale (0..65535)
                let scaled = ((value as i64 * 65535) / 4095) as i32;
                match code {
                    evtest::ABS_Y => {
                        snapshot.axes[0] = scaled; // Throttle
                        changed = true;
                    }
                    evtest::ABS_Z => {
                        snapshot.axes[1] = scaled; // Brake
                        changed = true;
                    }
                    evtest::ABS_RX => {
                        snapshot.axes[2] = scaled; // Clutch
                        changed = true;
                    }
                    _ => {}
                }
            }
            TestEvent::Button { code, pressed } => {
                let gear = match evtest::gear_from_adapter_code(code) {
                    Some(g) => g as i32,
                    None => continue,
                };

                if pressed {
                    snapshot.adapter_gear = gear;
                    snapshot.adapter_connected = true;
                    if snapshot.shifter_mode.is_empty() {
                        snapshot.shifter_mode = "Logitech Racing Adapter".to_string();
                    }
                    changed = true;
                } else if snapshot.adapter_gear == gear {
                    snapshot.adapter_gear = 0;
                    changed = true;
                }
            }
            _ => {}
        }
    }
    Ok(changed)
}

fn update_base_sequential(snapshot: &mut Snapshot, code: u16, pressed: bool) -> bool {
    // The wheel's paddle codes are also used by a base-attached RS shifter.
    // A standalone USB accessory has its own button events; a G923 paddle
    // must not animate that accessory's lever.
    if !snapshot.base_handbrake_connected || snapshot.rs_mode != "shifter" {
        return false;
    }
    match code {
        0x124 => {
            snapshot.seq_shift_up = pressed;
            true
        }
        0x125 => {
            snapshot.seq_shift_down = pressed;
            true
        }
        _ => false,
    }
}

/// Fold one raw event into `snapshot`; true if anything shown changed.
/// `codes` is the same list `snapshot.buttons` is parallel to (see
/// `Reader::start`).
fn apply_event(
    snapshot: &mut Snapshot,
    chunk: &[u8],
    codes: &[u16],
    axes: evtest::PedalAxes,
    model: WheelModel,
) -> bool {
    match evtest::parse_event(chunk) {
        Some(TestEvent::Steering(raw)) => {
            snapshot.steering_raw = raw;
            true
        }
        Some(TestEvent::Button { code, pressed }) => {
            let mut changed = false;
            if code == 0x122
                && snapshot.base_handbrake_connected
                && snapshot.rs_mode == "digital-handbrake"
            {
                snapshot.digital_handbrake = pressed;
                changed = true;
            }
            if let Some(i) = codes.iter().position(|c| *c == code) {
                snapshot.buttons[i] = pressed;
                changed = true;
            }
            if update_base_sequential(snapshot, code, pressed) {
                changed = true;
            }
            if let Some(gear) = evtest::gear_from_wheel_code(model, code) {
                if snapshot.base_adapter_connected {
                    let ad_gear = gear as i32;
                    if pressed {
                        snapshot.adapter_gear = ad_gear;
                        snapshot.adapter_connected = true;
                        if snapshot.shifter_mode.is_empty() {
                            snapshot.shifter_mode = "Wheel base".to_string();
                        }
                        changed = true;
                    } else if snapshot.adapter_gear == ad_gear {
                        snapshot.adapter_gear = 0;
                        changed = true;
                    }
                } else if pressed {
                    snapshot.gear = gear as i32;
                    snapshot.shifter_connected = true;
                    if snapshot.shifter_mode.is_empty() {
                        snapshot.shifter_mode = "Wheel base".to_string();
                    }
                    changed = true;
                } else if snapshot.gear == gear as i32 {
                    snapshot.gear = 0;
                    changed = true;
                }
            }
            changed
        }
        Some(TestEvent::Axis { code, value }) => match code {
            evtest::ABS_HAT0X => {
                snapshot.hat.0 = value;
                true
            }
            evtest::ABS_HAT0Y => {
                snapshot.hat.1 = value;
                true
            }
            // By wheel, not by position: the two G923 editions put their
            // pedals on different axes from each other and from the
            // direct-drive wheels, so a fixed list showed a G923's brake
            // as a handbrake and dropped its throttle (issue #68).
            c if c == axes.throttle => {
                snapshot.axes[0] = value;
                true
            }
            c if c == axes.brake => {
                snapshot.axes[1] = value;
                true
            }
            c if c == axes.clutch => {
                snapshot.axes[2] = value;
                true
            }
            c if Some(c) == axes.handbrake => {
                snapshot.axes[3] = value;
                true
            }
            _ => false,
        },
        None => false,
    }
}

// ---------------------------------------------------------------------------
// Force-feedback test sequences: the evdev file handle and ioctls that
// back `logi_wheel_core::fftest`'s `FfDevice` trait. The step tables and
// the `ff_effect` byte layout live in core (shared with the TUI's
// `wheel_test`); only this device plumbing is per-front-end.
// ---------------------------------------------------------------------------

pub use logi_wheel_core::fftest::SimKind;
use logi_wheel_core::fftest::{self, DeviceError, FfDevice, FfEffect, SequenceEvent};

const EVIOCGBIT_FF_NR: u8 = 0x20 + fftest::EV_FF as u8;

/// `_IOW('E', nr, T)`: write-direction ioctl request number, as
/// `linux/ioctl.h` encodes it on x86_64 (dir 1 in the top 2 bits, size
/// in bits 16..30, magic 'E' in bits 8..16, nr in the low byte).
const fn iow(nr: u8, size: usize) -> libc::c_ulong {
    (1 << 30) | ((size as libc::c_ulong) << 16) | (('E' as libc::c_ulong) << 8) | nr as libc::c_ulong
}

/// `_IOR('E', nr, T)`, same encoding with the read-direction bits set.
const fn ior(nr: u8, size: usize) -> libc::c_ulong {
    (2 << 30) | ((size as libc::c_ulong) << 16) | (('E' as libc::c_ulong) << 8) | nr as libc::c_ulong
}

/// `EVIOCSFF` (`_IOW('E', 0x80, struct ff_effect)`).
const EVIOCSFF: libc::c_ulong = iow(0x80, std::mem::size_of::<FfEffect>());
/// `EVIOCRMFF` (`_IOW('E', 0x81, int)`).
const EVIOCRMFF: libc::c_ulong = iow(0x81, std::mem::size_of::<libc::c_int>());
/// `EVIOCGBIT(EV_FF, len)` (`_IOR('E', 0x20 + EV_FF, char[len])`).
const EVIOCGBIT_FF: libc::c_ulong = ior(EVIOCGBIT_FF_NR, fftest::FF_BITS_LEN);

/// Write one `EV_FF` event (play/stop/gain) to the device.
fn write_event(file: &mut std::fs::File, code: u16, value: i32) -> std::io::Result<()> {
    file.write_all(&fftest::encode_ff_event(code, value))
}

/// True for the errno that means the wheel is not there: `ENODEV` (a
/// previously-open fd whose device vanished mid-sequence) or `ENOENT`
/// (the node was already gone by the time we tried to open it, e.g. the
/// countdown outlived an unplug). Either way the caller ends quietly
/// instead of reporting an error.
fn device_gone(e: &std::io::Error) -> bool {
    matches!(e.raw_os_error(), Some(libc::ENODEV) | Some(libc::ENOENT))
}

fn map_err(e: std::io::Error, what: &str) -> DeviceError {
    if device_gone(&e) {
        DeviceError::Gone
    } else {
        DeviceError::Other(format!("{what}: {e}"))
    }
}

/// The open evdev node a sequence plays against, implementing
/// `fftest::FfDevice` over `EVIOCSFF`/`EVIOCRMFF`/`EVIOCGBIT` and `EV_FF`
/// writes.
struct EvdevFf {
    file: std::fs::File,
}

impl FfDevice for EvdevFf {
    fn set_gain(&mut self, value: i32) -> Result<(), DeviceError> {
        write_event(&mut self.file, fftest::FF_GAIN, value).map_err(|e| map_err(e, "set gain"))
    }

    fn set_autocenter(&mut self, value: i32) -> Result<(), DeviceError> {
        write_event(&mut self.file, fftest::FF_AUTOCENTER, value).map_err(|e| map_err(e, "set autocenter"))
    }

    fn upload(&mut self, effect: &FfEffect) -> Result<i16, DeviceError> {
        let mut effect = *effect;
        let fd = self.file.as_raw_fd();
        // SAFETY: fd is a valid open evdev fd; `effect` is a repr(C)
        // mirror of the kernel struct (layout unit-tested in
        // `logi_wheel_core::fftest`) and stays alive across the call.
        // The kernel writes the assigned id back through the same
        // pointer, which is why `effect` is a local mutable copy.
        let rc = unsafe { libc::ioctl(fd, EVIOCSFF, &mut effect as *mut FfEffect) };
        if rc < 0 {
            return Err(map_err(std::io::Error::last_os_error(), "upload effect"));
        }
        Ok(effect.id)
    }

    fn play(&mut self, id: i16, value: i32) -> Result<(), DeviceError> {
        write_event(&mut self.file, id as u16, value).map_err(|e| map_err(e, "play effect"))
    }

    fn erase(&mut self, id: i16) {
        // SAFETY: same fd; EVIOCRMFF takes the effect id by value.
        // Best-effort: run_sequence calls this as unconditional cleanup,
        // including after an error, so there is nothing left to do with
        // a failure here.
        let _ = unsafe { libc::ioctl(self.file.as_raw_fd(), EVIOCRMFF, id as libc::c_ulong) };
    }

    fn ff_bits(&mut self) -> [u8; fftest::FF_BITS_LEN] {
        let mut bits = [0u8; fftest::FF_BITS_LEN];
        // SAFETY: same fd; the buffer is exactly FF_BITS_LEN bytes, what
        // the request number bakes in. A failed query (e.g. a device
        // that does not support EVIOCGBIT at all) just leaves every bit
        // clear, which run_sequence reads as "supports nothing" and
        // skips every step - a safe fallback, not a panic.
        let _ = unsafe { libc::ioctl(self.file.as_raw_fd(), EVIOCGBIT_FF, bits.as_mut_ptr()) };
        bits
    }
}

/// Open `path` and run `steps` against it end to end (see
/// `fftest::run_sequence`, each step counting down for its own
/// `SimStep::countdown` before it plays), reporting progress through
/// `on_event` as it goes. `model` resolves each step's logical direction
/// to the raw value its engine expects (see `fftest::resolve_direction`).
/// Blocking; callers run it on its own thread and cancel by setting the
/// shared flag. An open failure is folded into the same `SequenceOutcome`
/// shape a mid-run failure would produce, so callers have one path to
/// handle either.
pub fn run_test_sequence(
    path: &str,
    steps: &'static [fftest::SimStep],
    model: logi_wheel_core::WheelModel,
    cancel: &AtomicBool,
    on_event: impl FnMut(SequenceEvent),
) -> fftest::SequenceOutcome {
    let file = match std::fs::OpenOptions::new().read(true).write(true).custom_flags(libc::O_CLOEXEC).open(path) {
        Ok(f) => f,
        Err(e) => {
            let end = if device_gone(&e) {
                fftest::SequenceEnd::DeviceGone
            } else {
                fftest::SequenceEnd::Failed(format!("open {path}: {e}"))
            };
            return fftest::SequenceOutcome { end, ran: 0, skipped: Vec::new() };
        }
    };
    let mut device = EvdevFf { file };
    fftest::run_sequence(&mut device, steps, model, cancel, on_event)
}

#[cfg(test)]
mod tests {
    use super::*;
    use logi_wheel_core::device::WheelModel;

    fn input_event(type_: u16, code: u16, value: i32) -> [u8; EVENT_SIZE] {
        let mut b = [0u8; EVENT_SIZE];
        b[16..18].copy_from_slice(&type_.to_le_bytes());
        b[18..20].copy_from_slice(&code.to_le_bytes());
        b[20..24].copy_from_slice(&value.to_le_bytes());
        b
    }

    #[test]
    fn standalone_digital_handbrake_press_and_release_reach_the_test_snapshot() {
        let mut s = Snapshot::default();
        let mut press = std::io::Cursor::new(input_event(evtest::EV_KEY, 0x122, 1));
        assert_eq!(poll_standalone_handbrake(&mut press, &mut s, None, None), Ok(true));
        assert!(s.digital_handbrake);
        let mut release = std::io::Cursor::new(input_event(evtest::EV_KEY, 0x122, 0));
        assert_eq!(poll_standalone_handbrake(&mut release, &mut s, None, None), Ok(true));
        assert!(!s.digital_handbrake);
    }

    #[test]
    fn direct_usb_handbrake_does_not_turn_the_g923_b_button_into_a_handbrake() {
        let codes = evtest::button_codes_for_model(WheelModel::G923);
        let mut s = Snapshot {
            buttons: vec![false; codes.len()],
            handbrake_connected: true,
            rs_mode: "digital-handbrake".into(),
            ..Default::default()
        };
        assert!(apply_event_for(
            WheelModel::G923, &mut s, &input_event(evtest::EV_KEY, 0x122, 1), &codes
        ));
        assert!(!s.digital_handbrake);
        s.base_handbrake_connected = true;
        assert!(apply_event_for(
            WheelModel::G923, &mut s, &input_event(evtest::EV_KEY, 0x122, 1), &codes
        ));
        assert!(s.digital_handbrake);
    }

    #[test]
    fn wheel_paddles_only_drive_a_base_attached_rs_shifter() {
        let codes = evtest::button_codes_for_model(WheelModel::G923);
        let mut s = Snapshot {
            buttons: vec![false; codes.len()],
            handbrake_connected: true,
            rs_mode: "shifter".into(),
            ..Default::default()
        };
        assert!(apply_event_for(
            WheelModel::G923, &mut s, &input_event(evtest::EV_KEY, 0x124, 1), &codes
        ));
        assert!(!s.seq_shift_up);

        s.base_handbrake_connected = true;
        assert!(apply_event_for(
            WheelModel::G923, &mut s, &input_event(evtest::EV_KEY, 0x124, 1), &codes
        ));
        assert!(s.seq_shift_up);
    }

    #[test]
    fn rs_analog_rest_noise_does_not_move_the_model() {
        assert_eq!(scale_rs_handbrake(1), 0);
        assert_eq!(scale_rs_handbrake(3), 0);
        assert!(scale_rs_handbrake(512) > 30000);
        assert_eq!(scale_rs_handbrake(1023), 65535);
    }

    /// Helper for tests against a specific wheel model layout.
    fn apply_event_for(
        model: WheelModel,
        snapshot: &mut Snapshot,
        chunk: &[u8],
        codes: &[u16],
    ) -> bool {
        apply_event(snapshot, chunk, codes, evtest::pedal_axes(model, None), model)
    }

    /// The direct-drive layout, which these tests were written against.
    fn apply_event_dd(snapshot: &mut Snapshot, chunk: &[u8], codes: &[u16]) -> bool {
        apply_event_for(WheelModel::Rs50, snapshot, chunk, codes)
    }

    /// A G923's brake reaches the brake bar rather than the handbrake one.
    #[test]
    fn a_g923_pedal_lands_in_the_right_bar() {
        fn ev(type_: u16, code: u16, value: i32) -> [u8; EVENT_SIZE] {
            let mut b = [0u8; EVENT_SIZE];
            b[16..18].copy_from_slice(&type_.to_le_bytes());
            b[18..20].copy_from_slice(&code.to_le_bytes());
            b[20..24].copy_from_slice(&value.to_le_bytes());
            b
        }
        let codes = evtest::button_codes_for_model(WheelModel::G923);
        let mut s = Snapshot { buttons: vec![false; codes.len()], ..Default::default() };
        let xbox = evtest::pedal_axes(WheelModel::G923, Some(0xc26e));
        assert!(apply_event(&mut s, &ev(3, evtest::ABS_Z, 200), &codes, xbox, WheelModel::G923), "brake moved");
        assert_eq!(s.axes[1], 200, "ABS_Z is the brake on this wheel, not the handbrake");
        assert_eq!(s.axes[3], 0, "and nothing should reach the handbrake bar");
    }

    #[test]
    fn ioctl_request_numbers_match_linux_headers() {
        // Precomputed from <linux/input.h>: _IOW('E', 0x80, struct
        // ff_effect), _IOW('E', 0x81, int) and _IOR('E', 0x35, char[32])
        // (0x35 = 0x20 + EV_FF).
        assert_eq!(EVIOCSFF, 0x4030_4580);
        assert_eq!(EVIOCRMFF, 0x4004_4581);
        assert_eq!(EVIOCGBIT_FF, 0x8020_4535);
    }

    #[test]
    fn run_test_sequence_against_a_missing_node_ends_quietly_as_device_gone() {
        let cancel = AtomicBool::new(false);
        let outcome =
            run_test_sequence(
                "/nonexistent/event99",
                fftest::FORCE_SEQUENCE,
                logi_wheel_core::WheelModel::Rs50,
                &cancel,
                |_| {},
            );
        assert_eq!(outcome.end, fftest::SequenceEnd::DeviceGone);
        assert_eq!(outcome.ran, 0);
    }

    #[test]
    fn apply_event_tracks_buttons_axes_and_hat() {
        fn ev(type_: u16, code: u16, value: i32) -> [u8; EVENT_SIZE] {
            let mut b = [0u8; EVENT_SIZE];
            b[16..18].copy_from_slice(&type_.to_le_bytes());
            b[18..20].copy_from_slice(&code.to_le_bytes());
            b[20..24].copy_from_slice(&value.to_le_bytes());
            b
        }
        let codes: Vec<u16> =
            logi_wheel_core::evtest::button_codes_for_model(logi_wheel_core::WheelModel::Rs50);
        let mut s = Snapshot { buttons: vec![false; codes.len()], ..Snapshot::default() };
        assert!(apply_event_dd(&mut s, &ev(1, 0x120, 1), &codes), "button A press");
        assert!(s.buttons[0]);
        assert!(apply_event_dd(&mut s, &ev(3, 0, 50000), &codes), "steering");
        assert_eq!(s.steering_raw, 50000);
        assert!(apply_event_dd(&mut s, &ev(3, evtest::ABS_RY, 12345), &codes), "brake");
        assert_eq!(s.axes[1], 12345);
        assert!(apply_event_dd(&mut s, &ev(3, evtest::ABS_HAT0Y, -1), &codes), "hat up");
        assert_eq!(s.hat, (0, -1));
        assert!(!apply_event_dd(&mut s, &ev(0, 0, 0), &codes), "SYN is not shown state");
        assert!(!apply_event_dd(&mut s, &ev(1, 0x1ff, 1), &codes), "unknown button ignored (RS50)");
        assert!(apply_event_dd(&mut s, &ev(1, 0x12c, 1), &codes), "shifter gear 1 tracked (RS50)");
        assert_eq!(s.gear, 1);
        assert!(s.shifter_connected);
    }

    #[test]
    fn apply_event_tracks_g923_only_codes_the_rs50_table_would_drop() {
        // 0x2c3 and 0x2c4 (the G923's Plus/Minus buttons, live-captured
        // 2026-07-27) are not in WHEEL_BUTTONS at all - the RS50 has no
        // such buttons - but they are real G923 buttons; with the G923
        // code list they must track, not be silently ignored.
        fn ev(type_: u16, code: u16, value: i32) -> [u8; EVENT_SIZE] {
            let mut b = [0u8; EVENT_SIZE];
            b[16..18].copy_from_slice(&type_.to_le_bytes());
            b[18..20].copy_from_slice(&code.to_le_bytes());
            b[20..24].copy_from_slice(&value.to_le_bytes());
            b
        }
        let codes: Vec<u16> =
            logi_wheel_core::evtest::button_codes_for_model(logi_wheel_core::WheelModel::G923);
        let mut s = Snapshot { buttons: vec![false; codes.len()], ..Snapshot::default() };
        assert!(apply_event_for(WheelModel::G923, &mut s, &ev(1, 0x2c3, 1), &codes), "tracked on a G923");
        assert_eq!(s.gear, 0, "G923 Plus must not be decoded as shifter gear");
        assert!(!s.shifter_connected, "shifter must not be marked connected on G923");
        assert!(apply_event_for(WheelModel::G923, &mut s, &ev(1, 0x2c4, 1), &codes), "tracked on a G923");
        assert_eq!(s.gear, 0, "G923 Minus must not be decoded as shifter gear");
        // A descriptor-gap code the live G923 never actually sends is now
        // correctly absent from its own code list, so it is ignored - the
        // same as any code neither the wheel nor the code list knows.
        assert!(!apply_event_for(WheelModel::G923, &mut s, &ev(1, 0x12c, 1), &codes), "gap code not tracked");
    }
}
