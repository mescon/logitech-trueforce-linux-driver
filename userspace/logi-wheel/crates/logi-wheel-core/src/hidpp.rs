// SPDX-License-Identifier: GPL-2.0-only
//! Minimal HID++ 2.0 short-report query: just enough to read a classic
//! (G923) wheel's main-application firmware string off its vendor HID++
//! interface, the way Solaar/G HUB do. The direct-drive wheels never need
//! this: their kernel driver already runs the same exchange and exposes
//! the result as the `wheel_firmware` sysfs attribute. This module exists
//! purely to fill that identity gap for the classic engine, which has no
//! such attribute (see `device::Device::classic_firmware`).
//!
//! Protocol constants and the report layout mirror
//! `mainline/hid-logitech-hidpp.c`'s own DeviceInformation (feature 0x0003)
//! query (`hidpp_dd_query_device_identity`, `hidpp_root_get_feature`,
//! `hidpp_dd_format_fw_entity`), and were verified byte-for-byte against a
//! live G923 (PID c266) on 2026-07-26: `Root.getFeature(0x0003)` resolved
//! to feature index 2 on that unit (never hardcoded here - a firmware
//! update could renumber it), and its three DeviceInfo entities were
//! bootloader / main application / hardware, in that order (`fwType` byte
//! 1 / 0 / 2) - which is why entities are scanned for `fwType == 0` rather
//! than assumed to sit at a fixed index.

use std::io::{self, Read, Write};
#[cfg(unix)]
use std::os::fd::AsRawFd;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// How long a single HID++ request waits for its reply before giving up.
/// The wheel answers in well under this on a live bus; a node that never
/// answers (unplugged mid-query, wrong interface) times out instead of
/// hanging the caller forever.
const REPORT_TIMEOUT: Duration = Duration::from_millis(500);

/// HID++ 2.0 constants this module needs; see
/// `mainline/hid-logitech-hidpp.c` for the authoritative definitions
/// (`LINUX_KERNEL_SW_ID`, the `HIDPP_DD_HIDPP_FN_*` function bytes, and
/// `0xff` as the device index for a directly-connected wheel base).
const REPORT_ID_SHORT: u8 = 0x10;
const REPORT_ID_LONG: u8 = 0x11;
const REPORT_ID_VERY_LONG: u8 = 0x12;
const DEVICE_INDEX_BASE: u8 = 0xff;
const SW_ID: u8 = 0x0a;
const ROOT_FEATURE_INDEX: u8 = 0x00;
const FN_GET_INFO: u8 = 0x00; // function 0: getInfo / Root.getFeature
const FN_GET: u8 = 0x10; // function 1: getFwInfo
const FEATURE_DEVICE_INFORMATION: u16 = 0x0003;
/// getFwInfo's `fwType` byte for the main application firmware, as
/// opposed to the bootloader or hardware-revision entities the same
/// feature also reports.
const FW_TYPE_MAIN_APP: u8 = 0x00;
/// Entities beyond this are not worth scanning: no HID++ 2.0 device this
/// project has seen reports more than a handful, and a device that somehow
/// claimed an implausible count would otherwise turn one bad reply into a
/// long stall.
const MAX_ENTITIES: u8 = 8;

/// A HID++ transport: one report out, one report back. Abstracts the real
/// hidraw node so the protocol logic below can be exercised against an
/// in-memory mock instead of hardware.
pub trait HidppIo {
    fn write_report(&mut self, report: &[u8]) -> io::Result<()>;
    /// Whether requests must go out as LONG (`0x11`) reports because this
    /// interface declares no SHORT (`0x10`) one.
    ///
    /// The G923 Xbox edition is the case: it carries HID++ on its Joystick
    /// interface using vendor page `0xFF43` with report ids `0x11` and
    /// `0x12` only. A short request there is refused by the kernel before
    /// it reaches the wheel, so every HID++ query this project ever made to
    /// that wheel failed, and the failure looked like a wheel that does not
    /// answer rather than one we were not addressing properly. Confirmed
    /// 2026-08-09: with long requests the same wheel answers, and reports
    /// `0x807A` at index `0x12` (issue #27).
    fn long_requests_only(&self) -> bool {
        false
    }
    /// Block for at most `timeout` waiting for the next report;
    /// `ErrorKind::TimedOut` when nothing arrived in time.
    fn read_report(&mut self, timeout: Duration) -> io::Result<Vec<u8>>;
}

/// The real transport: a hidraw character device node opened read/write.
pub struct RealHidppIo {
    file: std::fs::File,
    long_only: bool,
}

impl RealHidppIo {
    pub fn open(path: &Path) -> io::Result<Self> {
        let file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
        // Which report sizes this node declares decides how requests must
        // be framed. Read from the node's own descriptor rather than
        // assumed from the wheel's model: the two layouts we have seen do
        // not correlate with anything else about the wheel.
        let long_only = match descriptor_of_node(path) {
            Some(d) => !has_report_id(&d, REPORT_ID_SHORT) && has_report_id(&d, REPORT_ID_LONG),
            None => false,
        };
        Ok(Self { file, long_only })
    }
}

/// The report descriptor behind a `/dev/hidrawN`, via its sysfs entry.
fn descriptor_of_node(node: &Path) -> Option<Vec<u8>> {
    let name = node.file_name()?.to_str()?;
    std::fs::read(Path::new("/sys/class/hidraw").join(name).join("device/report_descriptor")).ok()
}

impl HidppIo for RealHidppIo {
    fn long_requests_only(&self) -> bool {
        self.long_only
    }

    fn write_report(&mut self, report: &[u8]) -> io::Result<()> {
        self.file.write_all(report)
    }

    /// Poll the hidraw fd before reading. A timed-out scratch read on a
    /// cloned fd can consume the next request's reply later, which made
    /// subsequent RS Shifter requests fail in a cascade.
    #[cfg(unix)]
    fn read_report(&mut self, timeout: Duration) -> io::Result<Vec<u8>> {
        let deadline = Instant::now() + timeout;
        loop {
            let remaining = deadline.saturating_duration_since(Instant::now());
            let mut fd = libc::pollfd {
                fd: self.file.as_raw_fd(),
                events: libc::POLLIN,
                revents: 0,
            };
            // SAFETY: `fd` points to one valid pollfd and the file remains
            // open for this entire call.
            let ready = unsafe { libc::poll(&mut fd, 1, remaining.as_millis().min(i32::MAX as u128) as i32) };
            if ready > 0 {
                if fd.revents & libc::POLLIN != 0 {
                    let mut buf = [0u8; 64];
                    return self.file.read(&mut buf).map(|n| buf[..n].to_vec());
                }
                return Err(io::Error::new(io::ErrorKind::BrokenPipe, "HID++ device disconnected"));
            }
            if ready == 0 || Instant::now() >= deadline {
                return Err(io::Error::new(io::ErrorKind::TimedOut, "HID++ report timed out"));
            }
            let err = io::Error::last_os_error();
            if err.kind() != io::ErrorKind::Interrupted {
                return Err(err);
            }
        }
    }

    /// This crate is also built for Windows, as a dependency of the
    /// relay, where there is no hidraw node and no `poll`. Nothing opens a
    /// `RealHidppIo` there; this only has to compile.
    #[cfg(not(unix))]
    fn read_report(&mut self, _timeout: Duration) -> io::Result<Vec<u8>> {
        let mut buf = [0u8; 64];
        self.file.read(&mut buf).map(|n| buf[..n].to_vec())
    }
}

/// Build one 7-byte HID++ short report: report id, device index, feature
/// index, function nibble OR'd with the software id, then up to 3 param
/// bytes.
fn short_report(device_index: u8, feature_index: u8, function: u8, params: &[u8]) -> [u8; 7] {
    let mut r = [0u8; 7];
    r[0] = REPORT_ID_SHORT;
    r[1] = device_index;
    r[2] = feature_index;
    r[3] = function | SW_ID;
    for (i, p) in params.iter().take(3).enumerate() {
        r[4 + i] = *p;
    }
    r
}

/// The same request as a 20-byte HID++ long report, for an interface that
/// declares no short one.
fn long_request(device_index: u8, feature_index: u8, function: u8, params: &[u8]) -> [u8; 20] {
    let mut r = [0u8; 20];
    r[0] = REPORT_ID_LONG;
    r[1] = device_index;
    r[2] = feature_index;
    r[3] = function | SW_ID;
    for (i, p) in params.iter().take(16).enumerate() {
        r[4 + i] = *p;
    }
    r
}

/// Send one HID++ request and return its response params (everything
/// past the 4-byte header - 3 bytes for a short reply, 16 for the long
/// reply this wheel always answers with in practice; either way the
/// params start at offset 4). `None` on any I/O failure, a timeout, or a
/// reply that does not echo this request's device/feature/function (a
/// stale or unsolicited report caught on the wire). Such reports can arrive
/// just after a command's acknowledgement, so keep reading until the
/// matching reply arrives or the request deadline expires.
pub(crate) fn request<T: HidppIo>(
    io: &mut T,
    device_index: u8,
    feature_index: u8,
    function: u8,
    params: &[u8],
) -> Option<Vec<u8>> {
    // Long when the interface has no short report, short otherwise. The
    // payload is identical either way; only the frame differs.
    let long;
    let short;
    let report: &[u8] = if io.long_requests_only() || params.len() > 3 {
        long = long_request(device_index, feature_index, function, params);
        &long
    } else {
        short = short_report(device_index, feature_index, function, params);
        &short
    };
    io.write_report(report).ok()?;
    let deadline = Instant::now() + REPORT_TIMEOUT;
    loop {
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return None;
        }
        let resp = io.read_report(remaining).ok()?;
        if resp.len() >= 4
            && resp[1] == device_index
            && resp[2] == feature_index
            && resp[3] == (function | SW_ID)
        {
            return Some(resp[4..].to_vec());
        }
        // The device's own "no" to this request (HID++ 2.0 error 0xff, or
        // the 1.0 form 0x8f): final, so do not sit out the timeout.
        if resp.len() >= 5
            && resp[1] == device_index
            && matches!(resp[2], 0xff | 0x8f)
            && resp[3] == feature_index
            && resp[4] == (function | SW_ID)
        {
            return None;
        }
    }
}

/// `Root.getFeature(feature_id)`: the feature's index on this device, or
/// `None` when unsupported (the device replies with index 0) or the
/// request otherwise failed. Always resolved fresh, never hardcoded: a
/// firmware revision can renumber a feature's index.
pub fn resolve_feature_index<T: HidppIo>(io: &mut T, feature_id: u16) -> Option<u8> {
    let params = [(feature_id >> 8) as u8, (feature_id & 0xff) as u8];
    let resp = request(io, DEVICE_INDEX_BASE, ROOT_FEATURE_INDEX, FN_GET_INFO, &params)?;
    match resp.first().copied() {
        Some(0) | None => None,
        Some(idx) => Some(idx),
    }
}

/// DeviceInformation's `getInfo` (function 0): the number of firmware
/// entities this device reports.
fn entity_count<T: HidppIo>(io: &mut T, feature_index: u8) -> Option<u8> {
    let resp = request(io, DEVICE_INDEX_BASE, feature_index, FN_GET_INFO, &[])?;
    resp.first().copied()
}

/// One `getFwInfo` entity: `fw_type` (0 = main application firmware), the
/// prefix, and the raw version/build bytes, exactly as
/// `mainline/hid-logitech-hidpp.c`'s `hidpp_dd_format_fw_entity` reads
/// them (see that function's doc comment for the on-wire layout this
/// mirrors).
struct FwEntity {
    fw_type: u8,
    prefix: String,
    major: u8,
    minor: u8,
    build: u16,
}

impl FwEntity {
    /// `resp` is `getFwInfo`'s params (offset 4 of the raw report): byte 0
    /// `fwType`, bytes 1-3 a 3-character ASCII prefix, byte 4 the major
    /// version, byte 5 the minor version, bytes 6-7 the build number
    /// (big-endian). Non-printable prefix bytes are dropped (the kernel's
    /// own `hidpp_dd_format_fw_entity` does the same, for pad NULs), and
    /// the result is trimmed: the live G923 capture's prefix field is
    /// itself space-padded ("U1 ", not NUL-padded), which the kernel's
    /// filter alone lets through and its format string then joins with
    /// ANOTHER space ("U1  38.00.B0038", double space); trimming here
    /// avoids reproducing that cosmetic wart in a user-facing row.
    fn parse(resp: &[u8]) -> Option<Self> {
        if resp.len() < 8 {
            return None;
        }
        let prefix: String = resp[1..4]
            .iter()
            .copied()
            .filter(|&b| (0x20..0x7f).contains(&b))
            .map(|b| b as char)
            .collect::<String>()
            .trim()
            .to_string();
        Some(Self {
            fw_type: resp[0],
            prefix,
            major: resp[4],
            minor: resp[5],
            build: u16::from_be_bytes([resp[6], resp[7]]),
        })
    }

    /// `"{prefix} {major:02x}.{minor:02x}.B{build:04X}"`, matching the
    /// kernel driver's own
    /// `scnprintf(out, len, "%s %02x.%02x.B%02x%02x", name, p[4], p[5],
    /// p[6], p[7])` exactly, so a G923's Firmware row reads in the same
    /// style as an RS50's `wheel_firmware`.
    fn format(&self) -> String {
        format!("{} {:02x}.{:02x}.B{:04X}", self.prefix, self.major, self.minor, self.build)
    }
}

fn fw_entity<T: HidppIo>(io: &mut T, feature_index: u8, entity: u8) -> Option<FwEntity> {
    let resp = request(io, DEVICE_INDEX_BASE, feature_index, FN_GET, &[entity])?;
    FwEntity::parse(&resp)
}

/// `Root.getFeature(0x0003)` then a scan of its entities for the main
/// application firmware, formatted the same way the kernel driver's own
/// DeviceInfo query does. `None` on any failure along the way (feature
/// unsupported, a request timed out, no main-app entity turned up): the
/// caller shows "unavailable" rather than block or panic on it.
pub fn query_main_firmware<T: HidppIo>(io: &mut T) -> Option<String> {
    let feature_index = resolve_feature_index(io, FEATURE_DEVICE_INFORMATION)?;
    let count = entity_count(io, feature_index)?.min(MAX_ENTITIES);
    (0..count)
        .filter_map(|entity| fw_entity(io, feature_index, entity))
        .find(|fw| fw.fw_type == FW_TYPE_MAIN_APP)
        .map(|fw| fw.format())
}

/// Whether `descriptor` (a HID device's raw `report_descriptor` sysfs
/// bytes) belongs to a Logitech HID++ 2.0 vendor interface: both the
/// short (Report ID 0x10) and long (Report ID 0x11) HID++ report
/// collections declared side by side. Verified live on a G923's
/// interface-1 hidraw node 2026-07-26 (usage page 0xFF00, six 8-bit short
/// fields, then nineteen 8-bit long fields). A joystick interface's own
/// descriptor can mention usage page 0xFF00 too (an appended vendor byte
/// tacked onto the same report), but never declares BOTH report IDs, so
/// the pair is what distinguishes the HID++ interface from every other one
/// this wheel exposes.
pub(crate) fn looks_like_hidpp(descriptor: &[u8]) -> bool {
    // Two layouts exist. The usual one declares short and long (0x10,
    // 0x11) on its own vendor interface. The G923 Xbox edition instead
    // carries HID++ on its Joystick interface with long and very-long
    // (0x11, 0x12) and no short at all, so requiring 0x10 made that wheel
    // invisible to every HID++ feature in this project.
    has_report_id(descriptor, REPORT_ID_LONG)
        && (has_report_id(descriptor, REPORT_ID_SHORT)
            || has_report_id(descriptor, REPORT_ID_VERY_LONG))
}

/// Whether `descriptor` declares a Report ID item (`0x85`) for `id`. A
/// byte-pair scan rather than a full HID item parser: good enough to tell
/// report-ID collections apart, which is all this module needs.
fn has_report_id(descriptor: &[u8], id: u8) -> bool {
    descriptor.windows(2).any(|w| w == [0x85, id])
}

/// The `/dev/hidrawN` path for a HID device directory's `hidraw/hidrawN`
/// child, or `None` if it has none (defensive; not seen in practice).
pub(crate) fn hidraw_node(hid_dir: &Path) -> Option<PathBuf> {
    let entry = std::fs::read_dir(hid_dir.join("hidraw")).ok()?.filter_map(|e| e.ok()).next()?;
    Some(Path::new("/dev").join(entry.file_name()))
}

/// Find the sibling HID device (same USB device, a different interface)
/// whose descriptor is the HID++ vendor interface, and return its hidraw
/// node path. `if0_dir` is the interface-0 HID device directory
/// `Device::discover` already resolved (the one carrying
/// `range`/`gain`/`autocenter`); its grandparent in sysfs is the shared
/// USB device directory (e.g. `.../1-9`), with each interface's own HID
/// device living under `.../1-9/1-9:1.N/<bus:vid:pid.seq>`.
pub fn find_hidpp_sibling(if0_dir: &Path) -> Option<PathBuf> {
    let if0_real = std::fs::canonicalize(if0_dir).ok()?;
    let usb_device_dir = if0_real.parent()?.parent()?;
    let Ok(iface_entries) = std::fs::read_dir(usb_device_dir) else {
        return None;
    };
    for iface_entry in iface_entries.filter_map(|e| e.ok()) {
        let Ok(hid_entries) = std::fs::read_dir(iface_entry.path()) else {
            continue;
        };
        for hid_entry in hid_entries.filter_map(|e| e.ok()) {
            let hid_dir = hid_entry.path();
            let Ok(descriptor) = std::fs::read(hid_dir.join("report_descriptor")) else {
                continue;
            };
            if !looks_like_hidpp(&descriptor) {
                continue;
            }
            if let Some(node) = hidraw_node(&hid_dir) {
                return Some(node);
            }
        }
    }
    None
}

/// Every HID interface of the wheel's USB device, as
/// `(hid device directory, /dev/hidrawN)` pairs, sorted by node name.
///
/// The rev-light probe needs this because which interface carries what
/// differs per wheel: a PlayStation G923 has Joystick + `0xFF00` + `0xFFFD`,
/// while the Xbox edition has only Joystick + `0xFFFD` and no `0xFF00` at
/// all. Guessing the right one from a model name has cost issue #27 months,
/// so the probe stopped guessing and now tries every interface.
pub fn all_wheel_nodes(if0_dir: &Path) -> Vec<(PathBuf, PathBuf)> {
    let Ok(if0_real) = std::fs::canonicalize(if0_dir) else {
        return Vec::new();
    };
    let Some(usb_device_dir) = if0_real.parent().and_then(Path::parent) else {
        return Vec::new();
    };
    let Ok(iface_entries) = std::fs::read_dir(usb_device_dir) else {
        return Vec::new();
    };
    let mut found = Vec::new();
    for iface in iface_entries.filter_map(|e| e.ok()) {
        let Ok(hid_entries) = std::fs::read_dir(iface.path()) else {
            continue;
        };
        for hid in hid_entries.filter_map(|e| e.ok()) {
            let hid_dir = hid.path();
            if !hid_dir.join("report_descriptor").is_file() {
                continue;
            }
            if let Some(node) = hidraw_node(&hid_dir) {
                found.push((hid_dir, node));
            }
        }
    }
    // Sorted so the numbering a remote tester reports back means the same
    // thing on the next run.
    found.sort_by(|a, b| a.1.cmp(&b.1));
    found.dedup_by(|a, b| a.1 == b.1);
    found
}

/// The full G923 firmware query: resolve the HID++ sibling node from the
/// classic wheel's interface-0 directory, open it, and run
/// `query_main_firmware`. `None` at any step (no sibling found, the node
/// could not be opened - permissions, unplugged - or the query itself
/// failed/timed out) rather than an error: the Info page shows
/// "unavailable" either way. This is a real, if small, round trip over
/// USB; call it once per Info-page load/refresh, never per frame.
pub fn query_g923_firmware(if0_dir: &Path) -> Option<String> {
    let node = find_hidpp_sibling(if0_dir)?;
    let mut io = RealHidppIo::open(&node).ok()?;
    query_main_firmware(&mut io)
}

/// Ask the wheel to list EVERY feature it implements, as
/// `(index, feature id)` pairs.
///
/// [`probe_features`] can only report features this project already knows
/// to ask about, which is fine for checking a wheel has what we expect and
/// useless for finding what we did not expect. A wheel carrying an LED
/// feature nobody here has heard of looks identical to one carrying
/// nothing.
///
/// That is not hypothetical. The driver's own probe log on an RS50 lists
/// `8120`, `8127`, `8130` and `8132`, none of which are in
/// [`KNOWN_FEATURES`], so `--hidpp-features` was silently omitting four
/// features the kernel had already found. On the G923 Xbox edition, where
/// no known LED dialect lights the strip (issue #27), what it implements
/// that we have never tried is the whole question.
///
/// Uses `FeatureSet` (`0x0001`): `getCount` then `getFeatureId` per index.
pub fn enumerate_features<T: HidppIo>(io: &mut T) -> Option<Vec<(u8, u16)>> {
    const FEATURE_SET: u16 = 0x0001;
    let set_index = resolve_feature_index(io, FEATURE_SET)?;
    let count = *request(io, DEVICE_INDEX_BASE, set_index, FN_GET_INFO, &[])?.first()?;
    let mut out = Vec::new();
    for i in 1..=count {
        // A gap or an unreadable entry is not fatal: report what answered
        // rather than abandoning the whole enumeration.
        if let Some(resp) = request(io, DEVICE_INDEX_BASE, set_index, FN_GET, &[i]) {
            if resp.len() >= 2 {
                let id = u16::from_be_bytes([resp[0], resp[1]]);
                if id != 0 {
                    out.push((i, id));
                }
            }
        }
    }
    Some(out)
}

/// The name this project knows a feature id by, or `None` when it is one we
/// have never documented. The unnamed ones are the interesting ones.
pub fn feature_name(id: u16) -> Option<&'static str> {
    KNOWN_FEATURES.iter().find(|(k, _)| *k == id).map(|(_, what)| *what)
}

/// HID++ feature pages worth asking a wheel about, with what each one is
/// for. Mirrors the `HIDPP_DD_PAGE_*` constants in the kernel driver.
///
/// The list exists because a wheel's capabilities are otherwise discovered
/// one bug report at a time. The G923 Xbox edition takes the G920 code path,
/// which never runs the direct-drive feature discovery, so nothing in this
/// project has ever asked that wheel what it supports. See issue #27.
pub const KNOWN_FEATURES: &[(u16, &str)] = &[
    (0x8040, "Brightness control"),
    (0x807A, "RPM indicator (the rev display)"),
    (0x807B, "RPM LED pattern"),
    (0x80A4, "Axis response curve"),
    (0x80D0, "Combined pedals (also broadcasts profile changes)"),
    (0x8123, "Force feedback (G920 family)"),
    (0x8133, "Global damping"),
    (0x8134, "Brake force threshold"),
    (0x8136, "Torque limit"),
    (0x8137, "Configuration profiles"),
    (0x8138, "Operating range"),
    (0x8139, "TrueForce"),
    (0x8140, "FFB filter"),
    (0x1BC0, "Sync/prepare"),
];

/// Ask a wheel which of [`KNOWN_FEATURES`] it implements.
///
/// Returns one row per feature: its id, its description, and the index the
/// device assigned it, or `None` when the device does not implement it.
/// `if0_dir` is the interface-0 HID device directory, the same input
/// [`query_g923_firmware`] takes.
///
/// This is the only way to find out what a wheel supports without owning
/// one. Every query is a `Root.getFeature` read, the same transaction the
/// firmware query already performs on this wheel family, so it changes
/// nothing on the device.
pub fn probe_features(if0_dir: &Path) -> Option<Vec<(u16, &'static str, Option<u8>)>> {
    let node = find_hidpp_sibling(if0_dir)?;
    let mut io = RealHidppIo::open(&node).ok()?;
    Some(
        KNOWN_FEATURES
            .iter()
            .map(|(id, what)| (*id, *what, resolve_feature_index(&mut io, *id)))
            .collect(),
    )
}

// ---------------------------------------------------------------------
// Rev-light probing
//
// Which command lights a wheel's rev strip is not something the feature map
// answers. The PlayStation G923 implements 0x807A and yet its strip is
// driven by the classic lg4ff command instead, so at least two dialects
// exist on wheels that both "have LIGHTSYNC". The only reliable way to find
// out which one a given wheel obeys is to send each and watch the rim.
//
// See issue #27: the Xbox G923 takes the G920 code path, which never runs
// feature discovery, so nothing here had ever asked that wheel anything.
// ---------------------------------------------------------------------

/// G HUB's software id, kept verbatim from the captures the driver's
/// rev-light code was written from.
const REV_SW_ID: u8 = 0x0d;

/// One long 0x807A send in the level-based dialect.
///
/// Takes `function` as a plain function NUMBER and shifts it, exactly like
/// [`rev_send`], because those two are the pair this dialect is written in
/// and a helper that silently disagreed with its sibling produced a
/// malformed command: fn6 was sent as `6 | 0x0d` = `0x0f` instead of
/// `(6 << 4) | 0x0d` = `0x6d`, so the level command never reached the wheel
/// and `--led-probe` reported "sent" while the strip stayed dark. The
/// kernel's own constants are pre-shifted for the same reason
/// (`HIDPP_DD_LIGHTSYNC_FN_SET_CONFIG` is `0x60`).
fn rev_long(device_index: u8, feature_index: u8, function: u8, params: &[u8]) -> [u8; 20] {
    let mut r = [0u8; 20];
    r[0] = REPORT_ID_LONG;
    r[1] = device_index;
    r[2] = feature_index;
    r[3] = (function << 4) | REV_SW_ID;
    for (i, p) in params.iter().take(16).enumerate() {
        r[4 + i] = *p;
    }
    r
}

/// The `fn2` state meaning "nothing is being displayed", and the `fn3`
/// effect that starts the rev display.
///
/// Measured on hardware 2026-08-11, reading the wheels' own replies:
///
/// | wheel | `fn2` state | `fn6` set-level |
/// |---|---|---|
/// | RS50 (`c276`) | `02` | accepted |
/// | G923 PS (`c266`) | `00` | **ERROR LogitechInternal(5)** |
/// | G923 Xbox (`c26e`), ours | `00` | **ERROR LogitechInternal(5)** |
/// | G923 Xbox, driven by Windows | `02` | accepted, 437 times |
///
/// Sending `fn3` with effect 2 moves a G923 from state 0 to state 2, after
/// which the same level command is accepted instead of refused. That is the
/// whole of issue #27's rev-light failure.
const REV_STATE_OFF: u8 = 0x00;
const REV_EFFECT_DISPLAY: u8 = 0x02;

/// Start the rev display, but ONLY on a wheel that is displaying nothing.
///
/// The exact condition is the point, and getting it slightly wrong
/// reintroduces the bug that had `fn3` removed in the first place. `fn2`
/// does not report a boolean: it reports the **live LIGHTSYNC effect**,
/// where 1-4 are the built-in sweeps and 6-9 are the owner's custom slots
/// (`hidpp_dd_lightsync_read_state` in the driver). So "not 2" is true of an
/// RS50 sitting on a custom slot, and switching that wheel to effect 2 would
/// throw away the colours its owner chose. That is the original regression
/// wearing a different hat.
///
/// Zero is the only value that means nothing is being shown, and it is what
/// both G923 editions report while refusing every level. So zero is the only
/// value acted on. An RS50 reports 2, a custom slot reports 6-9, and all of
/// them are left completely alone.
///
/// Best-effort by design: a wheel that will not answer the state query is
/// left as it is rather than switched on a guess, and the caller still sends
/// its level. Failing to enable is not a reason to send nothing.
fn ensure_rev_display_mode<T: HidppIo>(io: &mut T, idx: u8) {
    let Some(state) = rev_state(io, idx) else { return };
    if state != REV_STATE_OFF {
        return;
    }
    let _ = rev_send(io, idx, 3, REV_EFFECT_DISPLAY);
    std::thread::sleep(std::time::Duration::from_millis(4));
}

/// The wheel's current rev-display state via `fn2`, or `None` if it does not
/// answer.
fn rev_state<T: HidppIo>(io: &mut T, idx: u8) -> Option<u8> {
    if io.long_requests_only() {
        io.write_report(&rev_long(0xff, idx, 2, &[0x00])).ok()?;
    } else {
        rev_send(io, idx, 2, 0).ok()?;
    }
    // Its own reply, not somebody else's: the joystick interface streams
    // axis reports continuously, and on a wheel that carries HID++ there
    // too they arrive interleaved with this answer.
    let deadline = std::time::Instant::now() + REPORT_TIMEOUT;
    while std::time::Instant::now() < deadline {
        let resp = io.read_report(REPORT_TIMEOUT).ok()?;
        if resp.len() < 5 || !matches!(resp[0], REPORT_ID_SHORT | REPORT_ID_LONG | REPORT_ID_VERY_LONG) {
            continue;
        }
        // An error reply carries 0xFF where a normal one echoes the feature.
        if resp[2] == 0xFF {
            return None;
        }
        if resp[2] == idx && (resp[3] >> 4) == 2 {
            return Some(resp[4]);
        }
    }
    None
}

/// One parameterless 0x807A send in the level-based dialect: `fn` in the
/// high nibble, G HUB's software id in the low one.
///
/// Framed SHORT or LONG according to what the interface declares, the same
/// rule [`request`] follows. It has to be asked rather than assumed: the
/// Xbox G923 declares report ids `0x11` and `0x12` and **no `0x10` at
/// all**, so a hardcoded short report is a report id that wheel never
/// agreed to receive.
///
/// Nothing reports that as an error. hidraw hands the write to the device
/// and returns success, the wheel drops it, and the caller sees "sent".
/// That is how five undeliverable writes sat in front of a correct level
/// command for months of issue #27: the bytes after them were right, the
/// wheel had simply never been told to apply them. A Windows capture of
/// the same wheel sends every one of these as a LONG request.
fn rev_send<T: HidppIo>(io: &mut T, idx: u8, function: u8, p0: u8) -> io::Result<()> {
    if io.long_requests_only() {
        let r = rev_long(0xff, idx, function, &[p0]);
        return io.write_report(&r);
    }
    let mut r = [0u8; 7];
    r[0] = REPORT_ID_SHORT;
    r[1] = 0xff;
    r[2] = idx;
    r[3] = (function << 4) | REV_SW_ID;
    r[4] = p0;
    io.write_report(&r)
}

/// Drive the rev strip through the **level-based 0x807A dialect**, the one
/// a real G PRO rim speaks.
///
/// The arm burst (fn0, fn1, fn2, fn0, a few ms apart) is what makes the
/// wheel accept levels at all; the level itself is a short fn2 followed by
/// a long fn6 carrying `00 01 00 0a 00 LL`. Both sequences are taken from
/// the kernel driver's `hidpp_dd_rev_send_level`, which was written from
/// G HUB captures.
pub fn rev_level_via_lightsync<T: HidppIo>(
    io: &mut T,
    idx: u8,
    level: u8,
    leds: u8,
) -> io::Result<()> {
    for (function, p0) in [(0u8, 0u8), (1, 0), (2, 0), (0, 0)] {
        rev_send(io, idx, function, p0)?;
        std::thread::sleep(std::time::Duration::from_millis(4));
    }
    ensure_rev_display_mode(io, idx);
    rev_send(io, idx, 2, 0)?;
    let long = rev_long(0xff, idx, 6, &[0x00, 0x01, 0x00, leds, 0x00, level.min(leds)]);
    io.write_report(&long)
}

/// How many LEDs a wheel's rev strip has, which the level command has to
/// state. Not cosmetic: a Windows capture of a G923 Xbox edition driving
/// its lights from AMS2 sends `05` here where the direct-drive wheels send
/// `0a`, and every level command this project sent that wheel said `0a`.
/// Telling a five-LED strip it has ten is why none of them lit (issue #27).
pub const LEDS_DIRECT_DRIVE: u8 = 10;
pub const LEDS_G923: u8 = 5;

/// Drive the rev strip through the **classic lg4ff command**, the one the
/// PlayStation G923 obeys.
///
/// `mask` is a bitmask of the five LED pairs, so `0x1f` is all of them.
/// This is not a HID++ transaction at all: it is a plain 7-byte output
/// report, and it goes to the wheel's joystick interface rather than its
/// HID++ one.
pub fn rev_mask_via_lg4ff<T: HidppIo>(io: &mut T, mask: u8) -> io::Result<()> {
    io.write_report(&[0xf8, 0x12, mask & 0x1f, 0x00, 0x00, 0x00, 0x00])
}

/// Open the wheel's joystick-interface hidraw node, where the classic
/// lg4ff command is sent. That is the interface carrying the gamepad
/// descriptor, not the HID++ one [`find_hidpp_sibling`] returns.
pub fn open_joystick_node(if0_dir: &Path) -> Option<RealHidppIo> {
    RealHidppIo::open(&joystick_node(if0_dir)?).ok()
}

/// The path [`open_joystick_node`] would open, so a diagnostic can say
/// where it wrote rather than only that it wrote.
///
/// Worth reporting because a write to the wrong interface does not
/// necessarily fail: on a G923, the classic LED command sent to the
/// `0xFFFD` vendor node is accepted by the kernel and does nothing, while
/// the same write to the `0xFF00` HID++ node fails with `EPIPE`. A test
/// that only prints "sent" therefore cannot distinguish "the wheel ignored
/// this dialect" from "this never reached the wheel's joystick interface",
/// and that difference has cost a remote tester months.
pub fn joystick_node(if0_dir: &Path) -> Option<PathBuf> {
    hidraw_node(if0_dir)
}

/// The first bytes of a HID device's report descriptor, as a short label.
/// `05 01 09 04` is Generic Desktop / Joystick, which is the interface the
/// classic LED command has to land on.
pub fn descriptor_kind(hid_dir: &Path) -> String {
    let Ok(bytes) = std::fs::read(hid_dir.join("report_descriptor")) else {
        return "unreadable".to_string();
    };
    match bytes.get(..4) {
        Some([0x05, 0x01, 0x09, 0x04]) => "Joystick".to_string(),
        Some([0x05, 0x01, 0x09, 0x05]) => "Gamepad".to_string(),
        Some([0x06, 0x00, 0xff, ..]) => "vendor 0xFF00 (HID++)".to_string(),
        Some([0x06, 0xfd, 0xff, ..]) => "vendor 0xFFFD (TrueForce)".to_string(),
        // The RS50's HID++ page, and the Xbox G923's: printing it as
        // "unrecognised" made the one interface that matters look like the
        // odd one out in the probe's own output.
        Some([0x06, 0x43, 0xff, ..]) => "vendor 0xFF43 (HID++)".to_string(),
        Some(b) => format!("unrecognised ({:02x} {:02x} {:02x} {:02x})", b[0], b[1], b[2], b[3]),
        None => "empty".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;

    /// An in-memory `HidppIo` a test can pre-load with canned responses (or
    /// leave a request unanswered, to exercise the timeout path) and
    /// inspect every request the code under test sent.
    #[derive(Default)]
    struct MockIo {
        responses: VecDeque<Option<Vec<u8>>>,
        sent: Vec<Vec<u8>>,
    }

    impl MockIo {
        fn push(&mut self, resp: Vec<u8>) {
            self.responses.push_back(Some(resp));
        }
        fn push_timeout(&mut self) {
            self.responses.push_back(None);
        }
    }

    impl HidppIo for MockIo {
        fn write_report(&mut self, report: &[u8]) -> io::Result<()> {
            self.sent.push(report.to_vec());
            Ok(())
        }
        fn read_report(&mut self, _timeout: Duration) -> io::Result<Vec<u8>> {
            match self.responses.pop_front() {
                Some(Some(resp)) => Ok(resp),
                Some(None) | None => Err(io::Error::new(io::ErrorKind::TimedOut, "mock timeout")),
            }
        }
    }

    /// A 20-byte long-report reply: header (id, device index, feature
    /// index, funcindex_clientid) then `params` zero-padded to 16 bytes,
    /// matching what the real wheel sends back regardless of request
    /// report type (verified live: it always answers 0x11 long).
    fn long_reply(device_index: u8, feature_index: u8, funcindex_clientid: u8, params: &[u8]) -> Vec<u8> {
        let mut r = vec![REPORT_ID_LONG, device_index, feature_index, funcindex_clientid];
        r.extend_from_slice(params);
        r.resize(20, 0);
        r
    }

    #[test]
    fn request_stops_at_an_error_reply_for_itself() {
        let mut io = MockIo::default();
        // The error form of a reply to feature index 0x11, function 0x20:
        // 0xff where the index goes, then the index, fn|sw, and the code.
        io.push(long_reply(0xff, 0xff, 0x11, &[0x20 | SW_ID, 0x02]));
        // A later, valid-looking reply must not be consumed.
        io.push(long_reply(0xff, 0x11, 0x20 | SW_ID, &[1]));
        assert!(request(&mut io, 0xff, 0x11, 0x20, &[9, 9]).is_none());
        assert_eq!(io.responses.len(), 1);
    }

    #[test]
    fn request_skips_unsolicited_report_before_matching_reply() {
        let mut io = MockIo::default();
        io.push(long_reply(0xff, 0x11, 0x10, &[]));
        io.push(long_reply(0xff, 0, 0x0a, &[0x11]));
        assert_eq!(request(&mut io, 0xff, 0, 0, &[0x80, 0xb1]).unwrap()[0], 0x11);
        assert_eq!(io.sent.len(), 1);
    }

    #[test]
    fn the_rev_dialect_shifts_its_function_into_the_high_nibble() {
        // The kernel sends fn6 as HIDPP_DD_LIGHTSYNC_FN_SET_CONFIG (0x60)
        // or'd with the software id: byte 3 is 0x6d, not 0x0f. It was 0x0f
        // for a while, because this borrowed a helper whose `function`
        // argument was already shifted, and the level command silently
        // never reached the wheel: --led-probe reported "sent" and the
        // strip stayed dark, which is the exact false negative the probe
        // exists to rule out (issue #27).
        let r = rev_long(0xff, 0x11, 6, &[0x00, 0x01, 0x00, 0x0a, 0x00, 5]);
        assert_eq!(r[0], REPORT_ID_LONG);
        assert_eq!(r[1], 0xff);
        assert_eq!(r[2], 0x11);
        assert_eq!(r[3], 0x6d, "fn6 in the high nibble, sw id 0x0d in the low");
        assert_eq!(&r[4..10], &[0x00, 0x01, 0x00, 0x0a, 0x00, 5]);
        // And the short helper it must agree with.
        let mut io = MockIo::default();
        rev_send(&mut io, 0x11, 2, 0).unwrap();
        assert_eq!(io.sent[0][3], 0x2d, "fn2 encodes the same way");
    }

    /// On a wheel whose interface declares no SHORT report, every part of
    /// the level sequence has to go out LONG.
    ///
    /// Taken from a Windows capture of a G923 Xbox edition (`c26e`)
    /// lighting its strip from Automobilista 2, issue #27: G HUB sends the
    /// whole exchange as `0x11` reports, including the fn2 that applies the
    /// level. Ours sent the fn2 and the arm burst as `0x10`, a report id
    /// that wheel does not declare, so the wheel dropped them while hidraw
    /// returned success and `--led-probe` printed "sent".
    #[test]
    fn a_long_only_wheel_gets_the_whole_level_sequence_as_long_reports() {
        #[derive(Default)]
        struct LongOnly(Vec<Vec<u8>>);
        impl HidppIo for LongOnly {
            fn write_report(&mut self, r: &[u8]) -> std::io::Result<()> {
                self.0.push(r.to_vec());
                Ok(())
            }
            fn read_report(&mut self, _t: Duration) -> std::io::Result<Vec<u8>> {
                Err(std::io::Error::new(std::io::ErrorKind::TimedOut, "no reply"))
            }
            fn long_requests_only(&self) -> bool {
                true
            }
        }

        let mut io = LongOnly::default();
        rev_level_via_lightsync(&mut io, 0x12, 5, LEDS_G923).unwrap();

        assert!(!io.0.is_empty(), "nothing was sent at all");
        for (n, r) in io.0.iter().enumerate() {
            assert_eq!(
                r[0], REPORT_ID_LONG,
                "report {n} went out as 0x{:02x}; this wheel declares no short report",
                r[0]
            );
            assert_eq!(r.len(), 20, "report {n} is {} bytes, not a long report", r.len());
        }

        // And the payload still says five LEDs, matching the capture's
        // `11 ff 12 6a 00 01 00 05 00 05`.
        let level = io.0.last().expect("a level command");
        assert_eq!(level[3], 0x6d, "fn6");
        assert_eq!(&level[4..10], &[0x00, 0x01, 0x00, 0x05, 0x00, 0x05]);
    }

    /// A `fn2` state reply, framed the way a wheel answers it.
    fn state_reply(idx: u8, state: u8) -> Vec<u8> {
        let mut r = vec![REPORT_ID_LONG, 0xff, idx, (2 << 4) | REV_SW_ID, state];
        r.resize(20, 0);
        r
    }

    /// Was `fn3` sent, and with what effect?
    fn fn3_effect(sent: &[Vec<u8>], idx: u8) -> Option<u8> {
        sent.iter()
            .find(|r| r.len() > 4 && r[2] == idx && r[3] == (3 << 4) | REV_SW_ID)
            .map(|r| r[4])
    }

    /// A wheel sitting in state 0 refuses every level with an internal
    /// error until `fn3` puts its display into effect 2. Hardware-measured
    /// on a G923 (`c266`) 2026-08-11, and the same state a G923 Xbox is in
    /// when Windows is not driving it (issue #27).
    #[test]
    fn a_wheel_that_is_not_displaying_gets_switched_on() {
        let mut io = MockIo::default();
        io.push(state_reply(0x11, 0x00));
        rev_level_via_lightsync(&mut io, 0x11, 5, LEDS_G923).unwrap();
        assert_eq!(
            fn3_effect(&io.sent, 0x11),
            Some(REV_EFFECT_DISPLAY),
            "a wheel in state 0 must be switched to the rev display, or every level is refused"
        );
    }

    /// And the regression that got `fn3` removed in the first place must
    /// not come back, in either of its forms.
    ///
    /// `fn2` reports the LIVE LIGHTSYNC EFFECT, not a boolean: 1-4 are the
    /// built-in sweeps and 6-9 are the owner's custom slots. So a condition
    /// of "not 2" would fire on an RS50 sitting on a custom slot and throw
    /// away the colours that owner chose, which is the same regression in a
    /// different hat. Only zero, meaning nothing is displayed, is acted on.
    #[test]
    fn a_wheel_showing_anything_at_all_is_left_alone() {
        // 2 is what an RS50 reports; 1 and 3-4 are its other built-in
        // sweeps; 6-9 are custom slots someone picked on purpose.
        for state in [1u8, 2, 3, 4, 5, 6, 7, 8, 9] {
            let mut io = MockIo::default();
            io.push(state_reply(0x0b, state));
            rev_level_via_lightsync(&mut io, 0x0b, 5, LEDS_DIRECT_DRIVE).unwrap();
            assert_eq!(
                fn3_effect(&io.sent, 0x0b),
                None,
                "state {state} means something IS displayed; sending fn3 there \
                 overrides the owner's LIGHTSYNC choice"
            );
        }
    }

    /// A wheel that will not answer the state query is left as it is rather
    /// than switched on a guess, and the level still goes out: failing to
    /// enable is not a reason to send nothing.
    #[test]
    fn a_silent_wheel_is_not_switched_on_a_guess_and_still_gets_its_level() {
        let mut io = MockIo::default();
        io.push_timeout();
        rev_level_via_lightsync(&mut io, 0x11, 5, LEDS_G923).unwrap();
        assert_eq!(fn3_effect(&io.sent, 0x11), None, "no answer is not a licence to switch modes");
        let level = io.sent.last().expect("a level command");
        assert_eq!(level[3], 0x6d, "the level command still goes out");
        assert_eq!(level[9], 5, "carrying the level");
    }

    #[test]
    fn short_report_layout_matches_the_kernels_wire_format() {
        let r = short_report(0xff, 0x02, FN_GET, &[0x00]);
        assert_eq!(r, [0x10, 0xff, 0x02, 0x1a, 0x00, 0x00, 0x00]);
    }

    #[test]
    fn resolve_feature_index_reads_the_returned_index() {
        let mut io = MockIo::default();
        // Root.getFeature(0x0003) -> feature index 2, matching the live
        // G923 capture (params[0] = 2).
        io.push(long_reply(0xff, 0x00, FN_GET_INFO | SW_ID, &[0x02, 0x00, 0x02]));
        let idx = resolve_feature_index(&mut io, 0x0003).unwrap();
        assert_eq!(idx, 2);
        assert_eq!(io.sent[0], [0x10, 0xff, 0x00, FN_GET_INFO | SW_ID, 0x00, 0x03, 0x00]);
    }

    #[test]
    fn resolve_feature_index_is_none_when_unsupported() {
        let mut io = MockIo::default();
        io.push(long_reply(0xff, 0x00, FN_GET_INFO | SW_ID, &[0x00]));
        assert!(resolve_feature_index(&mut io, 0x0003).is_none());
    }

    #[test]
    fn resolve_feature_index_is_none_on_timeout() {
        let mut io = MockIo::default();
        io.push_timeout();
        assert!(resolve_feature_index(&mut io, 0x0003).is_none());
    }

    #[test]
    fn resolve_feature_index_is_none_on_a_mismatched_reply() {
        // A reply that does not echo the request's feature index (0x00,
        // the root) must not be trusted as an answer to this request.
        let mut io = MockIo::default();
        io.push(long_reply(0xff, 0x05, FN_GET_INFO | SW_ID, &[0x02]));
        assert!(resolve_feature_index(&mut io, 0x0003).is_none());
    }

    #[test]
    fn fw_entity_parses_the_live_captured_layout() {
        // Entity 1 off the real wheel: main app, prefix "U1 ", major
        // 0x38, minor 0x00, build 0x0034.
        let params = [0x00, 0x55, 0x31, 0x20, 0x38, 0x00, 0x00, 0x34];
        let fw = FwEntity::parse(&params).unwrap();
        assert_eq!(fw.fw_type, 0);
        assert_eq!(fw.prefix, "U1");
        assert_eq!(fw.format(), "U1 38.00.B0034");
    }

    #[test]
    fn fw_entity_drops_non_printable_prefix_padding() {
        // A short name padded with NULs (0x00 is outside 0x20..0x7f).
        let params = [0x01, 0x42, 0x4f, 0x00, 0x01, 0x08, 0x00, 0x00];
        let fw = FwEntity::parse(&params).unwrap();
        assert_eq!(fw.prefix, "BO");
    }

    #[test]
    fn fw_entity_is_none_for_a_short_response() {
        assert!(FwEntity::parse(&[0x00, 0x55, 0x31]).is_none());
    }

    #[test]
    fn query_main_firmware_scans_past_the_bootloader_entity() {
        // Reproduces the live capture shape: entity 0 is the bootloader
        // (fw_type 1), entity 1 is the main app (fw_type 0) - the query
        // must not stop at entity 0 and must not assume entity 0 is main.
        let mut io = MockIo::default();
        let feature_index = 0x02;
        io.push(long_reply(0xff, 0x00, FN_GET_INFO | SW_ID, &[feature_index])); // getFeature
        io.push(long_reply(0xff, feature_index, FN_GET_INFO | SW_ID, &[3])); // 3 entities
        io.push(long_reply(
            0xff,
            feature_index,
            FN_GET | SW_ID,
            &[0x01, 0x42, 0x4f, 0x54, 0x94, 0x00, 0x00, 0x34],
        )); // entity 0: bootloader
        io.push(long_reply(
            0xff,
            feature_index,
            FN_GET | SW_ID,
            &[0x00, 0x55, 0x31, 0x20, 0x38, 0x00, 0x00, 0x34],
        )); // entity 1: main app
        let fw = query_main_firmware(&mut io).unwrap();
        assert_eq!(fw, "U1 38.00.B0034");
    }

    #[test]
    fn query_main_firmware_is_none_when_the_feature_is_unsupported() {
        let mut io = MockIo::default();
        io.push(long_reply(0xff, 0x00, FN_GET_INFO | SW_ID, &[0x00]));
        assert!(query_main_firmware(&mut io).is_none());
    }

    #[test]
    fn query_main_firmware_is_none_when_no_entity_is_the_main_app() {
        let mut io = MockIo::default();
        let feature_index = 0x02;
        io.push(long_reply(0xff, 0x00, FN_GET_INFO | SW_ID, &[feature_index]));
        io.push(long_reply(0xff, feature_index, FN_GET_INFO | SW_ID, &[1]));
        io.push(long_reply(
            0xff,
            feature_index,
            FN_GET | SW_ID,
            &[0x01, 0x42, 0x4f, 0x54, 0x94, 0x00, 0x00, 0x34],
        )); // only entity: bootloader
        assert!(query_main_firmware(&mut io).is_none());
    }

    // --- report-descriptor sniffing + sibling discovery ---

    /// The G923 Xbox edition's Joystick interface: vendor page 0xFF43 with
    /// long and very-long reports and no short one. Bytes taken from
    /// simonr2k4's own dump on issue #27, 2026-08-09. Requiring a short
    /// report made this interface invisible, so nothing this project does
    /// over HID++ ever reached that wheel.
    /// The enumeration walk: resolve FeatureSet, read the count, then read
    /// each id. Built as a mock because the point is the sequence, and a
    /// wheel that answers three features must produce three pairs.
    #[test]
    fn enumerate_features_walks_the_feature_set() {
        let mut io = MockIo::default();
        // Root.getFeature(0x0001) -> index 0x01
        io.responses.push_back(Some(vec![0x11, 0xff, 0x00, SW_ID, 0x01, 0, 0]));
        // FeatureSet.getCount -> 3
        io.responses.push_back(Some(vec![0x11, 0xff, 0x01, FN_GET_INFO | SW_ID, 0x03, 0, 0]));
        // getFeatureId(1..3)
        for id in [0x0001u16, 0x807A, 0x9999] {
            let hi = (id >> 8) as u8;
            let lo = (id & 0xff) as u8;
            io.responses.push_back(Some(vec![0x11, 0xff, 0x01, FN_GET | SW_ID, hi, lo, 0]));
        }
        let found = enumerate_features(&mut io).expect("enumeration");
        assert_eq!(found, vec![(1, 0x0001), (2, 0x807A), (3, 0x9999)]);
        // The unknown one is exactly what this exists to surface.
        assert!(feature_name(0x807A).is_some());
        assert!(feature_name(0x9999).is_none(), "an undocumented feature must not be named");
    }

    #[test]
    fn a_long_only_interface_is_recognised_as_hidpp() {
        let xbox_g923: &[u8] = &[
            0x06, 0x43, 0xff, 0x0a, 0x02, 0x06, 0xa1, 0x01, 0x85, 0x11, 0x75, 0x08, 0x95, 0x13,
            0x15, 0x00, 0x26, 0xff, 0x00, 0x09, 0x02, 0x81, 0x00, 0x09, 0x02, 0x91, 0x00, 0xc0,
            0x06, 0x43, 0xff, 0x0a, 0x04, 0x06, 0xa1, 0x01, 0x85, 0x12, 0x75, 0x08, 0x95, 0x3f,
            0x15, 0x00, 0x26, 0xff, 0x00, 0x09, 0x04, 0x81, 0x00, 0x09, 0x04, 0x91, 0x00, 0xc0,
        ];
        assert!(has_report_id(xbox_g923, REPORT_ID_LONG));
        assert!(!has_report_id(xbox_g923, REPORT_ID_SHORT));
        assert!(looks_like_hidpp(xbox_g923), "the Xbox G923's HID++ interface must be found");
    }

    /// An interface with neither a short nor a very-long report is not
    /// HID++, whatever else it declares. Keeps the looser matcher from
    /// claiming an unrelated vendor collection that happens to use 0x11.
    #[test]
    fn a_lone_long_report_is_not_enough() {
        let not_hidpp: &[u8] = &[0x06, 0x00, 0xff, 0xa1, 0x01, 0x85, 0x11, 0x75, 0x08, 0xc0];
        assert!(!looks_like_hidpp(not_hidpp));
    }

    /// A long-only interface must frame its requests as long reports: the
    /// payload is the same, the frame is not, and a short one is refused
    /// before it reaches the wheel.
    #[test]
    fn a_long_only_transport_sends_long_requests() {
        struct LongOnly(MockIo);
        impl HidppIo for LongOnly {
            fn write_report(&mut self, r: &[u8]) -> std::io::Result<()> {
                self.0.write_report(r)
            }
            fn read_report(&mut self, t: Duration) -> std::io::Result<Vec<u8>> {
                self.0.read_report(t)
            }
            fn long_requests_only(&self) -> bool {
                true
            }
        }
        let mut inner = MockIo::default();
        // Root.getFeature answering with index 0x12, as his wheel does.
        inner.responses.push_back(Some(vec![0x11, 0xff, 0x00, SW_ID, 0x12, 0, 0]));
        let mut io = LongOnly(inner);
        assert_eq!(resolve_feature_index(&mut io, 0x807A), Some(0x12));
        let sent = &io.0.sent[0];
        assert_eq!(sent[0], REPORT_ID_LONG, "must go out as a long report");
        assert_eq!(sent.len(), 20, "a long report is 20 bytes");
        assert_eq!(&sent[4..6], &[0x80, 0x7A], "the feature id still rides in the params");
    }

    #[test]
    fn looks_like_hidpp_requires_both_report_ids() {
        // The real G923 interface-1 descriptor bytes (short 0x10 + long
        // 0x11 collections), captured 2026-07-26.
        let hidpp_descriptor: &[u8] = &[
            0x06, 0x00, 0xff, 0x09, 0x01, 0xa1, 0x01, 0x85, 0x10, 0x75, 0x08, 0x95, 0x06, 0x15,
            0x00, 0x26, 0xff, 0x00, 0x09, 0x01, 0x81, 0x00, 0x09, 0x01, 0x91, 0x00, 0xc0, 0x06,
            0x00, 0xff, 0x09, 0x02, 0xa1, 0x01, 0x85, 0x11, 0x75, 0x08, 0x95, 0x13, 0x15, 0x00,
            0x26, 0xff, 0x00, 0x09, 0x02, 0x81, 0x00, 0x09, 0x02, 0x91, 0x00, 0xc0,
        ];
        assert!(looks_like_hidpp(hidpp_descriptor));

        // The joystick interface's descriptor mentions usage page 0xFF00
        // too (an appended vendor byte), but declares no report IDs at
        // all: must not be mistaken for the HID++ interface.
        let joystick_descriptor: &[u8] =
            &[0x06, 0x00, 0xff, 0x09, 0x00, 0x09, 0x01, 0x95, 0x02, 0x81, 0x02];
        assert!(!looks_like_hidpp(joystick_descriptor));

        // A third interface with only the short report ID present.
        let short_only: &[u8] = &[0x06, 0x00, 0xff, 0x85, 0x10, 0x95, 0x06];
        assert!(!looks_like_hidpp(short_only));
    }

    /// Build a fake sysfs tree mirroring the real layout `find_hidpp_sibling`
    /// walks: `<base>/usb/1-9/1-9:1.N/<hid_dir>[/hidraw/hidrawN]`, and
    /// return `(if0_dir, base)` so the test can point `find_hidpp_sibling`
    /// at `if0_dir` and clean up `base` afterwards.
    fn fake_usb_tree(base: &Path, interfaces: &[(&str, &[u8], Option<&str>)]) -> PathBuf {
        let usb_dir = base.join("1-9");
        let mut if0_dir = None;
        for (n, (hid_name, descriptor, hidraw_name)) in interfaces.iter().enumerate() {
            let iface_dir = usb_dir.join(format!("1-9:1.{n}"));
            let hid_dir = iface_dir.join(hid_name);
            std::fs::create_dir_all(&hid_dir).unwrap();
            std::fs::write(hid_dir.join("report_descriptor"), descriptor).unwrap();
            if let Some(node_name) = hidraw_name {
                std::fs::create_dir_all(hid_dir.join("hidraw").join(node_name)).unwrap();
            }
            if n == 0 {
                if0_dir = Some(hid_dir);
            }
        }
        if0_dir.unwrap()
    }

    #[test]
    fn find_hidpp_sibling_locates_the_matching_interface() {
        let base = std::env::temp_dir()
            .join(format!("logi-wheel-hidpp-test-{}-{}", std::process::id(), line!()));
        let joystick_descriptor: &[u8] = &[0x06, 0x00, 0xff, 0x09, 0x00];
        let hidpp_descriptor: &[u8] =
            &[0x06, 0x00, 0xff, 0x85, 0x10, 0x00, 0x06, 0x00, 0xff, 0x85, 0x11, 0x00];
        let if0_dir = fake_usb_tree(
            &base,
            &[
                ("0003:046D:C266.0004", joystick_descriptor, Some("hidraw3")),
                ("0003:046D:C266.0005", hidpp_descriptor, Some("hidraw4")),
            ],
        );
        let sibling = find_hidpp_sibling(&if0_dir).expect("sibling found");
        assert_eq!(sibling, PathBuf::from("/dev/hidraw4"));
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn find_hidpp_sibling_is_none_without_a_matching_interface() {
        let base = std::env::temp_dir()
            .join(format!("logi-wheel-hidpp-test-{}-{}", std::process::id(), line!()));
        let joystick_descriptor: &[u8] = &[0x06, 0x00, 0xff, 0x09, 0x00];
        let if0_dir = fake_usb_tree(
            &base,
            &[("0003:046D:C266.0004", joystick_descriptor, Some("hidraw3"))],
        );
        assert!(find_hidpp_sibling(&if0_dir).is_none());
        std::fs::remove_dir_all(&base).unwrap();
    }

    #[test]
    fn query_g923_firmware_is_none_for_a_dev_override_directory() {
        // A `LOGI_WHEEL_SYSFS_DIR` fixture is a plain temp dir with no USB
        // parent structure at all; the sibling walk must fail cleanly
        // rather than panic on the missing `parent()`s.
        let dir = std::env::temp_dir()
            .join(format!("logi-wheel-hidpp-test-plain-{}-{}", std::process::id(), line!()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(query_g923_firmware(&dir).is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
