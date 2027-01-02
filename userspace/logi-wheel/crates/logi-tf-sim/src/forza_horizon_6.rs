// SPDX-License-Identifier: GPL-2.0-only
//! Forza Horizon 6 Data Out telemetry (324-byte, little-endian format).
//!
//! Offsets follow Forza Support's May 2026 Data Out specification. The
//! additional CarGroup/Smashable fields distinguish this packet from older
//! Forza formats, so we never guess based on a shorter packet.

use crate::telemetry::Telemetry;

pub const DEFAULT_PORT: u16 = 20782;
pub const PACKET_LEN: usize = 324;
pub const ID: &str = "forza-horizon-6";

fn f32_at(packet: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes(packet[offset..offset + 4].try_into().unwrap())
}

fn i32_at(packet: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes(packet[offset..offset + 4].try_into().unwrap())
}

/// Decode only active driving samples. A menu packet carries a timestamp
/// but zero vehicle data; passing it to the synthesizer would start or keep
/// a stream open for a game that is not driving.
pub fn parse(packet: &[u8]) -> Option<(&'static str, Telemetry)> {
    if packet.len() != PACKET_LEN || i32_at(packet, 0) != 1 {
        return None;
    }
    let max_rpm = f32_at(packet, 8);
    let rpm = f32_at(packet, 16);
    let speed = f32_at(packet, 256);
    if !max_rpm.is_finite() || !(500.0..=30_000.0).contains(&max_rpm)
        || !rpm.is_finite() || !(0.0..=max_rpm * 2.0).contains(&rpm)
        || !speed.is_finite() || speed.abs() > 300.0
    {
        return None;
    }

    // FH6 follows FH4/5: 0=reverse, 1..=10=forward, 11=neutral.
    // HUD/capture checks verified first and neutral in #185. Normalize
    // to the simulator's convention: negative reverse, 0 neutral, 1.. forward.
    let gear = match packet[319] {
        0 => -1,
        forward @ 1..=10 => forward as i8,
        11 => 0,
        _ => return None,
    };
    // SurfaceRumble is independent of WheelOnRumbleStrip in Data Out.
    // Ordinary surfaces also supply it; requiring a strip flag discards
    // those samples. RoadBumps already scales this by vehicle speed.
    let surface_roughness = [148, 152, 156, 160]
        .into_iter()
        .map(|offset| f32_at(packet, offset))
        .filter(|v| v.is_finite())
        .fold(0.0f32, f32::max)
        .clamp(0.0, 1.0);

    Some((ID, Telemetry {
        rpm,
        max_rpm,
        throttle: f32::from(packet[315]) / 255.0,
        speed,
        gear,
        brake: f32::from(packet[316]) / 255.0,
        clutch: f32::from(packet[317]) / 255.0,
        surface_roughness,
        ..Default::default()
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn packet() -> Vec<u8> {
        let mut p = vec![0; PACKET_LEN];
        p[0..4].copy_from_slice(&1i32.to_le_bytes());
        p[8..12].copy_from_slice(&8000f32.to_le_bytes());
        p[16..20].copy_from_slice(&4000f32.to_le_bytes());
        p[256..260].copy_from_slice(&25f32.to_le_bytes());
        p[315] = 128;
        p[316] = 64;
        p[317] = 32;
        p[319] = 3;
        p
    }

    #[test]
    fn decodes_driving_values_at_documented_offsets() {
        let (_, t) = parse(&packet()).unwrap();
        assert_eq!(t.rpm, 4000.0);
        assert_eq!(t.max_rpm, 8000.0);
        assert_eq!(t.speed, 25.0);
        assert_eq!(t.gear, 3);
        assert_eq!(t.throttle, 128.0 / 255.0);
        assert_eq!(t.brake, 64.0 / 255.0);
        assert_eq!(t.clutch, 32.0 / 255.0);
    }

    #[test]
    fn decodes_reverse_forward_gears_and_neutral() {
        // #185: the HUD/capture check verified raw 1 as first and 11 as N.
        // The remaining values follow the FH4/5 convention noted there.
        let expected = [-1, 1, 2, 3, 4, 5, 6, 7, 8, 9, 10, 0];
        for (raw, gear) in expected.into_iter().enumerate() {
            let mut p = packet();
            p[319] = raw as u8;
            assert_eq!(parse(&p).unwrap().1.gear, gear, "raw gear {raw}");
        }
    }

    #[test]
    fn undocumented_gear_values_are_rejected() {
        for raw in 12..=u8::MAX {
            let mut p = packet();
            p[319] = raw;
            assert!(parse(&p).is_none(), "accepted raw gear {raw}");
        }
    }

    #[test]
    fn decoded_first_second_and_neutral_drive_the_correct_shift_thumps() {
        use crate::effects::{Effect, GearShift};
        let mut effect = GearShift::new();
        let mut peak_for = |raw| {
            let mut p = packet();
            p[319] = raw;
            effect.update(&parse(&p).unwrap().1, 1.0);
            // Render past the burst's end so no previous shift remains.
            let mut out = vec![0.0; crate::synth::SAMPLE_RATE_HZ as usize / 5];
            effect.render(&mut out, 1.0);
            out.into_iter().map(f32::abs).fold(0.0f32, f32::max)
        };
        assert_eq!(peak_for(1), 0.0, "initial gear must not thump");
        assert_eq!(peak_for(1), 0.0, "holding a gear must not thump");
        let first_to_second = peak_for(2);
        let into_neutral = peak_for(11);
        assert!(into_neutral > 0.0, "entering neutral must produce a thump");
        assert!(first_to_second > into_neutral, "first-to-second must be stronger than neutral");
        assert_eq!(peak_for(11), 0.0, "holding neutral must not thump");
        assert_eq!(peak_for(1), into_neutral, "leaving neutral must use the gentler thump");
    }

    #[test]
    fn menu_and_wrong_format_do_not_start_haptics() {
        let mut p = packet();
        p[0..4].copy_from_slice(&0i32.to_le_bytes());
        assert!(parse(&p).is_none());
        p[0..4].copy_from_slice(&1i32.to_le_bytes());
        p.truncate(PACKET_LEN - 1);
        assert!(parse(&p).is_none());
    }

    #[test]
    fn road_roughness_is_independent_of_strip_flags_for_each_wheel() {
        for offset in [148, 152, 156, 160] {
            for strip_mask in 0..16 {
                let mut p = packet();
                p[offset..offset + 4].copy_from_slice(&0.12f32.to_le_bytes());
                for wheel in 0..4 {
                    let flag = i32::from(strip_mask & (1 << wheel) != 0);
                    p[116 + wheel * 4..120 + wheel * 4].copy_from_slice(&flag.to_le_bytes());
                }
                assert_eq!(parse(&p).unwrap().1.surface_roughness, 0.12);
            }
        }
    }

    #[test]
    fn road_roughness_ignores_nonfinite_values_and_bounds_the_maximum() {
        for (values, expected) in [
            ([f32::NAN, f32::INFINITY, f32::NEG_INFINITY, -1.0], 0.0),
            ([f32::NAN, 0.12, 0.4, -1.0], 0.4),
            ([0.1, 2.0, 0.3, 0.4], 1.0),
        ] {
            let mut p = packet();
            for (offset, value) in [148, 152, 156, 160].into_iter().zip(values) {
                p[offset..offset + 4].copy_from_slice(&value.to_le_bytes());
            }
            assert_eq!(parse(&p).unwrap().1.surface_roughness, expected);
        }
        let mut p = packet();
        p[116..120].copy_from_slice(&1i32.to_le_bytes());
        assert_eq!(parse(&p).unwrap().1.surface_roughness, 0.0);
    }

    #[test]
    fn decoded_surface_drives_road_effect_and_settles_after_stopping() {
        use crate::effects::{Effect, RoadBumps};
        // Both returning to a smooth surface and stopping must settle.
        for quiet_offset in [148, 256] {
            let mut p = packet();
            // Captured FH6 value on a surface with all four strip flags zero.
            p[148..152].copy_from_slice(&0.12f32.to_le_bytes());
            let mut effect = RoadBumps::new();
            let mut out = vec![0.0; crate::synth::SAMPLE_RATE_HZ as usize];
            effect.update(&parse(&p).unwrap().1, 1000.0);
            effect.render(&mut out, 1.0);
            assert!(out.iter().all(|s| s.is_finite() && s.abs() <= 0.12));
            assert!(out.iter().any(|s| s.abs() > 0.001));
            p[quiet_offset..quiet_offset + 4].copy_from_slice(&0f32.to_le_bytes());
            out.fill(0.0);
            effect.update(&parse(&p).unwrap().1, 1000.0);
            effect.render(&mut out, 1.0);
            assert!(out[out.len() / 2..].iter().all(|s| s.abs() < 0.00001));
            p[0..4].copy_from_slice(&0i32.to_le_bytes());
            assert!(parse(&p).is_none());
        }
    }

    #[test]
    fn invalid_vehicle_values_are_rejected() {
        let mut p = packet();
        p[16..20].copy_from_slice(&f32::NAN.to_le_bytes());
        assert!(parse(&p).is_none());
    }
}
