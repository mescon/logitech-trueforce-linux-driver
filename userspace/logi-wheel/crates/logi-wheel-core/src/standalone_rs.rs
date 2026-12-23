// SPDX-License-Identifier: GPL-2.0-only
//! Settings on an RS Shifter & Handbrake plugged straight into the PC.
//! Its HID++ interface is separate from the wheel's sysfs controls.

use crate::error::Error;
use crate::hidpp::{self, HidppIo, RealHidppIo};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Mutex;

const BAND_FEATURE: u16 = 0x80b1;
const MODE_FEATURE: u16 = 0x1b30;
const CURVE_FEATURE: u16 = 0x80a4;
const SHIFT_SCALE: i64 = 52_428;
const HANDBRAKE_SCALE: i64 = 94_464;

pub const MODE_ATTR: &str = "rs_accessory_mode";
pub const SHIFT_ATTR: &str = "rs_shift_actuation";
pub const HANDBRAKE_ATTR: &str = "rs_handbrake_actuation";
pub const SENSITIVITY_ATTR: &str = "rs_handbrake_sensitivity";
pub const SAVE_ATTR: &str = "rs_save_actuation";
// 0x80A4 reports the number of loaded points, but cannot read the slider
// value back. G HUB's factory setting is 50. This is only a session hint.
static LAST_SENSITIVITY: AtomicU8 = AtomicU8::new(50);
// The test monitor polls the physical mode while the settings worker reads
// and writes other features. HID++ replies on separate opens of this same
// hidraw interface can otherwise be consumed by the wrong request.
static DEVICE_IO_LOCK: Mutex<()> = Mutex::new(());

pub fn is_attr(attr: &str) -> bool {
    matches!(
        attr,
        MODE_ATTR | SHIFT_ATTR | HANDBRAKE_ATTR | SENSITIVITY_ATTR | SAVE_ATTR
    )
}

/// The vendor interface is interface 1 on the standalone c278. Check its
/// descriptor too, since the interface-0 joystick node has the same PID.
pub fn find_node_at(class_hidraw: &Path) -> Option<PathBuf> {
    let mut entries: Vec<_> = std::fs::read_dir(class_hidraw).ok()?.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for entry in entries {
        let dir = entry.path().join("device");
        let Ok(real) = std::fs::canonicalize(&dir) else {
            continue;
        };
        let Some(name) = real.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.contains(":046D:C278.") {
            continue;
        }
        let Ok(desc) = std::fs::read(dir.join("report_descriptor")) else {
            continue;
        };
        if hidpp::looks_like_hidpp(&desc) {
            if let Some(node) = hidpp::hidraw_node(&dir) {
                return Some(node);
            }
        }
    }
    None
}

pub fn find_node() -> Option<PathBuf> {
    find_node_at(Path::new("/sys/class/hidraw"))
}

fn req<T: HidppIo>(
    io: &mut T,
    feature: u16,
    function: u8,
    params: &[u8],
) -> Result<Vec<u8>, Error> {
    let feature_bytes = feature.to_be_bytes();
    let root = hidpp::request(io, 0xff, 0, 0, &feature_bytes).ok_or_else(|| {
        Error::Io(format!("RS Shifter HID++ root request failed (feature {feature:04x})"))
    })?;
    let index = match root.first().copied() {
        Some(0) => return Err(Error::Unsupported),
        Some(index) => index,
        None => return Err(Error::Parse("short HID++ root reply".into())),
    };
    hidpp::request(io, 0xff, index, function, params).ok_or_else(|| {
        Error::Io(format!(
            "RS Shifter HID++ request failed (feature {feature:04x}, function {function:02x})"
        ))
    })
}

fn band<T: HidppIo>(io: &mut T, group: u8, direction: u8) -> Result<i32, Error> {
    let p = req(io, BAND_FEATURE, 0x20, &[group, direction])?;
    let bytes: [u8; 4] = p
        .get(2..6)
        .ok_or_else(|| Error::Parse("short band reply".into()))?
        .try_into()
        .map_err(|_| Error::Parse("short band reply".into()))?;
    Ok(i32::from_le_bytes(bytes))
}

/// BANDED_AXIS fn0 reports [group_count][save_to_NVM_supported]. G HUB
/// checks this capability before showing its Save To Device control.
pub fn save_supported_with<T: HidppIo>(io: &mut T) -> Result<bool, Error> {
    let info = req(io, BAND_FEATURE, 0x00, &[])?;
    Ok(info.get(1).is_some_and(|flag| flag & 1 != 0))
}

/// G HUB's Feature80B1BandedAxis::saveToNVS issues function 10 with a
/// one-byte group index; its matching reloadFromNVS issues function 11.
/// Save both actuation groups, leaving the analog response curve untouched.
pub fn save_actuation_with<T: HidppIo>(io: &mut T) -> Result<(), Error> {
    if !save_supported_with(io)? {
        return Err(Error::Unsupported);
    }
    req(io, BAND_FEATURE, 0xa0, &[0])?;
    req(io, BAND_FEATURE, 0xa0, &[1])?;
    Ok(())
}

fn put_band<T: HidppIo>(io: &mut T, group: u8, direction: u8, value: i32) -> Result<(), Error> {
    let mut params = vec![group, direction];
    params.extend_from_slice(&value.to_le_bytes());
    req(io, BAND_FEATURE, 0x30, &params)?;
    Ok(())
}

fn percent(value: i32, scale: i64) -> u8 {
    ((i64::from(value).abs() * 100 + scale / 2) / scale).clamp(0, 100) as u8
}

/// The exact 64-point curve uploaded for the slider value. The GUI uses it
/// for a predicted response preview; the evdev node reports only one axis,
/// so the preview does not claim to measure the firmware's internal input.
pub fn sensitivity_curve(sensitivity: u8) -> [u16; 64] {
    let sensitivity = sensitivity.clamp(1, 100);
    let px = u64::from(100 - sensitivity) * 65535 / 100;
    let py = u64::from(sensitivity) * 65535 / 100;
    let mut points = Vec::with_capacity(64);
    for i in 0..64u64 {
        let w1 = 3 * i * (63 - i) * (63 - i);
        let w2 = 3 * i * i * (63 - i);
        let w3 = i * i * i;
        let x = ((w1 * px + w2 * py + w3 * 65535 + 125023) / 250047) as u16;
        let y = ((w1 * py + w2 * px + w3 * 65535 + 125023) / 250047) as u16;
        if points.last().is_some_and(|&(previous, _)| x <= previous) {
            continue;
        }
        points.push((x, y));
    }
    let mut curve = [0u16; 64];
    let mut seg = 0;
    for (i, output) in curve.iter_mut().enumerate() {
        let x = (i as u32 * 65535 / 63) as u16;
        while seg < points.len() - 2 && points[seg + 1].0 < x {
            seg += 1;
        }
        let (x0, y0) = points[seg];
        let (x1, y1) = points[seg + 1];
        *output = y0 + (u32::from(y1 - y0) * u32::from(x - x0) / u32::from(x1 - x0)) as u16;
    }
    curve
}

/// Interpolate the uploaded curve at a 0..65535 live axis reading.
pub fn preview_output(sensitivity: u8, input: u16) -> u16 {
    let curve = sensitivity_curve(sensitivity);
    let position = u32::from(input) * 63;
    let index = (position / 65535) as usize;
    if index >= 63 {
        return curve[63];
    }
    let fraction = position % 65535;
    let lo = u32::from(curve[index]);
    let hi = u32::from(curve[index + 1]);
    (lo + (hi - lo) * fraction / 65535) as u16
}

fn sensitivity_hint(info: &[u8], last: u8) -> Result<u8, Error> {
    // 0x80A4 fn1 returns the loaded point count at bytes 7..9. The
    // standalone RS loses its custom curve when USB power is removed.
    // After a reconnect, do not keep displaying a value the device has
    // already reverted to its built-in linear response.
    let count = info.get(7..9).ok_or_else(|| Error::Parse("short curve info reply".into()))?;
    if count == [0, 0] { Ok(50) } else { Ok(last) }
}

fn put_sensitivity<T: HidppIo>(io: &mut T, sensitivity: u8) -> Result<(), Error> {
    if sensitivity == 50 {
        req(io, CURVE_FEATURE, 0x60, &[0])?;
        return Ok(());
    }
    let curve = sensitivity_curve(sensitivity);
    req(io, CURVE_FEATURE, 0x30, &[0])?;
    let result = (|| {
        for start in (0..64).step_by(3) {
            let count = (64 - start).min(3);
            let mut params = Vec::with_capacity(1 + count * 4);
            params.push(count as u8);
            for (offset, output) in curve[start..start + count].iter().enumerate() {
                let input = ((start + offset) as u32 * 65535 / 63) as u16;
                params.extend_from_slice(&input.to_be_bytes());
                params.extend_from_slice(&output.to_be_bytes());
            }
            req(io, CURVE_FEATURE, 0x40, &params)?;
        }
        req(io, CURVE_FEATURE, 0x50, &[])?;
        Ok(())
    })();
    if result.is_err() {
        let _ = req(io, CURVE_FEATURE, 0x60, &[0]);
    }
    result
}

pub fn read_with<T: HidppIo>(io: &mut T, attr: &str) -> Result<String, Error> {
    match attr {
        MODE_ATTR => {
            let p = req(io, MODE_FEATURE, 0x20, &[])?;
            match p.first() {
                Some(0) => Ok("shifter".into()),
                Some(1) => Ok("analog-handbrake".into()),
                Some(2) => Ok("digital-handbrake".into()),
                _ => Err(Error::Unsupported),
            }
        }
        SHIFT_ATTR => Ok(percent(band(io, 0, 1)?, SHIFT_SCALE).to_string()),
        HANDBRAKE_ATTR => Ok(percent(band(io, 1, 0)?, HANDBRAKE_SCALE).to_string()),
        SENSITIVITY_ATTR => {
            let p = req(io, CURVE_FEATURE, 0x10, &[0])?;
            let value = sensitivity_hint(&p, LAST_SENSITIVITY.load(Ordering::Relaxed))?;
            LAST_SENSITIVITY.store(value, Ordering::Relaxed);
            Ok(value.to_string())
        }
        _ => Err(Error::Invalid),
    }
}

pub fn write_with<T: HidppIo>(io: &mut T, attr: &str, pct: u8) -> Result<(), Error> {
    if !(1..=100).contains(&pct) {
        return Err(Error::OutOfRange);
    }
    match attr {
        SHIFT_ATTR => {
            let value = (i64::from(pct) * SHIFT_SCALE / 100) as i32;
            put_band(io, 0, 0, value)?;
            put_band(io, 0, 1, -value)
        }
        HANDBRAKE_ATTR => {
            let value = -(i64::from(pct) * HANDBRAKE_SCALE / 100) as i32;
            put_band(io, 1, 0, value)
        }
        SENSITIVITY_ATTR => {
            put_sensitivity(io, pct)?;
            LAST_SENSITIVITY.store(pct, Ordering::Relaxed);
            Ok(())
        }
        _ => Err(Error::Invalid),
    }
}

pub fn read(attr: &str) -> Result<String, Error> {
    let _guard = DEVICE_IO_LOCK.lock().map_err(|e| Error::Io(e.to_string()))?;
    let node = find_node().ok_or(Error::Unsupported)?;
    let mut io = RealHidppIo::open(&node).map_err(|e| Error::Io(e.to_string()))?;
    read_with(&mut io, attr)
}

pub fn write(attr: &str, pct: u8) -> Result<(), Error> {
    let _guard = DEVICE_IO_LOCK.lock().map_err(|e| Error::Io(e.to_string()))?;
    let node = find_node().ok_or(Error::Unsupported)?;
    let mut io = RealHidppIo::open(&node).map_err(|e| Error::Io(e.to_string()))?;
    write_with(&mut io, attr, pct)
}

pub fn save_supported() -> Result<bool, Error> {
    let _guard = DEVICE_IO_LOCK.lock().map_err(|e| Error::Io(e.to_string()))?;
    let node = find_node().ok_or(Error::Unsupported)?;
    let mut io = RealHidppIo::open(&node).map_err(|e| Error::Io(e.to_string()))?;
    save_supported_with(&mut io)
}

pub fn save_actuation() -> Result<(), Error> {
    // A saved actuation pair survived USB reconnect, but after a full reboot
    // this unit stopped emitting every sequential/digital button event. G HUB
    // restored input on the next Windows boot. Keep the protocol helper for
    // investigation, but do not expose an unverified persistent write.
    Err(Error::Unsupported)
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::collections::VecDeque;
    use std::io;
    use std::time::Duration;

    #[derive(Default)]
    struct Mock {
        replies: VecDeque<Vec<u8>>,
        writes: Vec<Vec<u8>>,
    }

    impl HidppIo for Mock {
        fn write_report(&mut self, report: &[u8]) -> io::Result<()> {
            self.writes.push(report.to_vec());
            Ok(())
        }
        fn read_report(&mut self, _: Duration) -> io::Result<Vec<u8>> {
            self.replies
                .pop_front()
                .ok_or_else(|| io::Error::from(io::ErrorKind::TimedOut))
        }
    }

    fn response(index: u8, function: u8, params: &[u8]) -> Vec<u8> {
        let mut out = vec![0x11, 0xff, index, function | 0x0a];
        out.extend_from_slice(params);
        out.resize(20, 0);
        out
    }

    #[test]
    fn reads_mode_and_actuation_from_discovered_features() {
        let mut io = Mock::default();
        io.replies.push_back(response(0, 0, &[0x0b]));
        io.replies.push_back(response(0x0b, 0x20, &[2]));
        assert_eq!(read_with(&mut io, MODE_ATTR).unwrap(), "digital-handbrake");
        io.replies.push_back(response(0, 0, &[0x11]));
        let mut band_reply = vec![0, 1];
        band_reply.extend_from_slice(&(-26_214i32).to_le_bytes());
        io.replies.push_back(response(0x11, 0x20, &band_reply));
        assert_eq!(read_with(&mut io, SHIFT_ATTR).unwrap(), "50");
        assert_eq!(io.writes[0], vec![0x10, 0xff, 0, 0x0a, 0x1b, 0x30, 0]);
        assert_eq!(io.writes[2], vec![0x10, 0xff, 0, 0x0a, 0x80, 0xb1, 0]);
    }

    #[test]
    fn root_timeout_is_a_communication_error_not_unsupported() {
        let mut io = Mock::default();
        assert!(matches!(read_with(&mut io, MODE_ATTR), Err(Error::Io(_))));
        io.replies.push_back(response(0, 0, &[0]));
        assert!(matches!(read_with(&mut io, MODE_ATTR), Err(Error::Unsupported)));
    }

    #[test]
    fn shift_write_uses_long_reports_and_both_directions() {
        let mut io = Mock::default();
        for _ in 0..2 {
            io.replies.push_back(response(0, 0, &[0x11]));
            io.replies.push_back(response(0x11, 0x30, &[]));
        }
        write_with(&mut io, SHIFT_ATTR, 50).unwrap();
        assert_eq!(io.writes[1][..6], [0x11, 0xff, 0x11, 0x3a, 0, 0]);
        assert_eq!(
            i32::from_le_bytes(io.writes[1][6..10].try_into().unwrap()),
            26_214
        );
        assert_eq!(io.writes[3][..6], [0x11, 0xff, 0x11, 0x3a, 0, 1]);
        assert_eq!(
            i32::from_le_bytes(io.writes[3][6..10].try_into().unwrap()),
            -26_214
        );
        assert_eq!(write_with(&mut io, SHIFT_ATTR, 0), Err(Error::OutOfRange));
    }

    #[test]
    fn sensitivity_uploads_curve_and_50_restores_builtin() {
        let mut io = Mock::default();
        for i in 0..24 {
            io.replies.push_back(response(0, 0, &[0x10]));
            io.replies.push_back(response(
                0x10,
                if i == 0 {
                    0x30
                } else if i == 23 {
                    0x50
                } else {
                    0x40
                },
                &[],
            ));
        }
        // The first request opens the upload; 22 chunks carry 64 points;
        // the last request commits it.
        write_with(&mut io, SENSITIVITY_ATTR, 75).unwrap();
        assert_eq!(io.writes.len(), 48);
        assert_eq!(&io.writes[1][..5], &[0x10, 0xff, 0x10, 0x3a, 0]);
        assert_eq!(&io.writes[3][..5], &[0x11, 0xff, 0x10, 0x4a, 3]);
        assert_eq!(&io.writes[3][5..9], &[0, 0, 0, 0]);
        assert_eq!(&io.writes[47][..4], &[0x10, 0xff, 0x10, 0x5a]);

        io.replies.push_back(response(0, 0, &[0x10]));
        io.replies.push_back(response(0x10, 0x60, &[]));
        write_with(&mut io, SENSITIVITY_ATTR, 50).unwrap();
        assert_eq!(&io.writes[49][..5], &[0x10, 0xff, 0x10, 0x6a, 0]);
    }

    #[test]
    fn save_actuation_requires_nvm_capability_and_saves_both_groups() {
        let mut unsupported = Mock::default();
        unsupported.replies.push_back(response(0, 0, &[0x11]));
        unsupported.replies.push_back(response(0x11, 0, &[2, 0]));
        assert_eq!(save_actuation_with(&mut unsupported), Err(Error::Unsupported));
        assert_eq!(unsupported.writes.len(), 2);

        let mut io = Mock::default();
        for function in [0, 0xa0, 0xa0] {
            io.replies.push_back(response(0, 0, &[0x11]));
            io.replies.push_back(response(0x11, function, &[2, 1]));
        }
        save_actuation_with(&mut io).unwrap();
        assert_eq!(&io.writes[3][..5], &[0x10, 0xff, 0x11, 0xaa, 0]);
        assert_eq!(&io.writes[5][..5], &[0x10, 0xff, 0x11, 0xaa, 1]);
    }

    #[test]
    fn preview_uses_the_same_curve_as_upload() {
        for input in [0, 16_384, 32_768, 49_152, 65_535] {
            assert!((i32::from(preview_output(50, input)) - i32::from(input)).abs() <= 1);
        }
        assert!(preview_output(75, 16_384) > preview_output(50, 16_384));
        assert!(preview_output(25, 16_384) < preview_output(50, 16_384));
    }

    #[test]
    fn no_loaded_points_reset_the_sensitivity_hint_after_reconnect() {
        let mut info = [0u8; 16];
        info[7..9].copy_from_slice(&64u16.to_be_bytes());
        assert_eq!(sensitivity_hint(&info, 75).unwrap(), 75);
        info[7..9].copy_from_slice(&0u16.to_be_bytes());
        assert_eq!(sensitivity_hint(&info, 75).unwrap(), 50);
    }
}
