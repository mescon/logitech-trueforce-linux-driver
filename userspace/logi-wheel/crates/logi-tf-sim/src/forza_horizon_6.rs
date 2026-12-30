// SPDX-License-Identifier: GPL-2.0-only
//! Forza Horizon 6 Data Out telemetry (324-byte, little-endian format).
//!
//! Offsets follow Forza Support's May 2026 Data Out specification. The
//! additional CarGroup/Smashable fields distinguish this packet from older
//! Forza formats, so we never guess based on a shorter packet.

use crate::telemetry::{ImpactEvent, LandingEvent, Telemetry, TyreTelemetry, VehicleTelemetry};

pub const DEFAULT_PORT: u16 = 20782;
pub const PACKET_LEN: usize = 324;
pub const ID: &str = "forza-horizon-6";

fn f32_at(packet: &[u8], offset: usize) -> f32 {
    f32::from_le_bytes(packet[offset..offset + 4].try_into().unwrap())
}

fn i32_at(packet: &[u8], offset: usize) -> i32 {
    i32::from_le_bytes(packet[offset..offset + 4].try_into().unwrap())
}

fn measurement(packet: &[u8], offset: usize, min: f32, max: f32) -> Option<f32> {
    let v = f32_at(packet, offset);
    (v.is_finite() && (min..=max).contains(&v)).then_some(v)
}

fn vector(packet: &[u8], offset: usize, bound: f32) -> Option<[f32; 3]> {
    Some([
        measurement(packet, offset, -bound, bound)?,
        measurement(packet, offset + 4, -bound, bound)?,
        measurement(packet, offset + 8, -bound, bound)?,
    ])
}

/// Evaluate each tyre independently. Taking the maximum of the three slip
/// measures avoids counting the same loss three times. RMS combines four
/// tyres without discarding a single locking or spinning wheel. FH6 defines
/// magnitudes above 1 as lost grip; the 1..3 haptic ramp is a tuning choice.
fn slip_level(tyres: &[TyreTelemetry; 4], speed: f32) -> f32 {
    (tyres.iter().map(|t| {
        let slip = t.slip_ratio.abs().max(t.slip_angle.abs()).max(t.combined_slip.abs());
        let moving = (speed.abs() / 2.0).max(t.rotation_speed.abs() / 8.0).clamp(0.0, 1.0);
        (((slip - 1.0) / 2.0).clamp(0.0, 1.0) * moving).powi(2)
    }).sum::<f32>() / 4.0).sqrt()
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
    let surface_roughness = [148, 152, 156, 160]
        .into_iter()
        .map(|offset| f32_at(packet, offset))
        .filter(|v| v.is_finite())
        .fold(0.0f32, f32::max)
        .clamp(0.0, 1.0);

    // Core tyre offsets match FH4/5. FH6 inserts 12 bytes after NumCylinders,
    // so later fields use the FH6 offsets, not an older Dash packet layout.
    let tyres = std::array::from_fn(|i| TyreTelemetry {
        slip_ratio: measurement(packet, 84 + i * 4, -100.0, 100.0).unwrap_or(0.0),
        slip_angle: measurement(packet, 164 + i * 4, -100.0, 100.0).unwrap_or(0.0),
        combined_slip: measurement(packet, 180 + i * 4, -100.0, 100.0).unwrap_or(0.0),
        rotation_speed: measurement(packet, 100 + i * 4, -10_000.0, 10_000.0).unwrap_or(0.0),
        suspension: measurement(packet, 68 + i * 4, 0.0, 1.0),
        travel_m: measurement(packet, 196 + i * 4, -5.0, 5.0),
        in_puddle: i32_at(packet, 132 + i * 4) == 1,
    });
    let cylinders = i32_at(packet, 228);
    let vehicle = VehicleTelemetry {
        timestamp_ms: u32::from_le_bytes(packet[4..8].try_into().unwrap()),
        car_id: i32_at(packet, 212),
        tyres,
        acceleration: vector(packet, 20, 2000.0),
        velocity: vector(packet, 32, 1000.0),
        cylinders: (1..=16).contains(&cylinders).then_some(cylinders as u8),
        power_w: measurement(packet, 260, -20_000_000.0, 20_000_000.0),
        torque_nm: measurement(packet, 264, -20_000.0, 20_000.0),
        boost_psi: measurement(packet, 284, -100.0, 200.0),
        smashable_delta_v: measurement(packet, 236, 0.0, 300.0).unwrap_or(0.0),
        smashable_mass: measurement(packet, 240, 0.0, 1_000_000.0).unwrap_or(0.0),
    };
    let water_level = tyres.iter().filter(|t| t.in_puddle).count() as f32 / 4.0
        * (speed.abs() / 15.0).clamp(0.0, 1.0);
    Some((ID, Telemetry {
        rpm,
        max_rpm,
        throttle: f32::from(packet[315]) / 255.0,
        speed,
        gear,
        brake: f32::from(packet[316]) / 255.0,
        clutch: f32::from(packet[317]) / 255.0,
        surface_roughness,
        wheel_slip: slip_level(&tyres, speed),
        water_level,
        vehicle: Some(vehicle),
        ..Default::default()
    }))
}

/// FH6's extra haptics need history, unlike its packet layout. Work on every
/// received packet before the daemon keeps only the newest: short suspension
/// and impact events retain a decaying envelope across that drain. Time comes
/// from the game timestamp, never packet arrival spacing or render block size.
#[derive(Default)]
pub struct Decoder {
    last: Option<VehicleTelemetry>,
    contact_seen: bool,
    airborne: bool,
    droop_ms: u32,
    contact_ms: u32,
    bump: f32,
    compressing: [bool; 4],
    suspension_event: u32,
    suspension_cooldown_ms: u32,
    landing_event: LandingEvent,
    landing_retention_ms: u32,
    impact: f32,
    impact_peak: f32,
    impact_event: u32,
    impact_cooldown_ms: u32,
}

impl Decoder {
    pub fn reset(&mut self) {
        *self = Self::default();
    }

    pub fn parse(&mut self, packet: &[u8]) -> Option<(&'static str, Telemetry)> {
        let Some((id, mut tel)) = parse(packet) else {
            self.reset();
            return None;
        };
        let v = tel.vehicle?;
        tel.suspension_event = Some(0);
        tel.landing_event = Some(LandingEvent::default());
        tel.impact_event = Some(ImpactEvent::default());
        let contact = v.tyres.iter().any(|t| t.suspension.is_some_and(|s| s > 0.05));
        let Some(prev) = self.last else {
            self.last = Some(v);
            self.contact_seen = contact;
            return Some((id, tel));
        };
        if v.car_id != prev.car_id {
            self.reset();
            self.last = Some(v);
            self.contact_seen = contact;
            return Some((id, tel));
        }
        let elapsed = v.timestamp_ms.wrapping_sub(prev.timestamp_ms);
        // Duplicate/out-of-order UDP cannot advance effects or replay events.
        if elapsed == 0 || elapsed >= (1 << 31) {
            return None;
        }
        if elapsed > 250 {
            self.reset();
            self.last = Some(v);
            self.contact_seen = contact;
            return Some((id, tel));
        }
        let dt = elapsed as f32 / 1000.0;
        self.contact_seen |= contact;
        let droop = v.tyres.iter().all(|t| t.suspension.is_some_and(|s| s <= 0.02));
        let flight_motion = v.velocity.is_some_and(|a| a[1].abs() > 0.5)
            || v.acceleration.is_some_and(|a| a[1] < -3.0);
        let candidate = self.contact_seen && droop && flight_motion && tel.speed.abs() > 3.0;
        self.droop_ms = if candidate { self.droop_ms.saturating_add(elapsed) } else { 0 };
        self.contact_ms = if contact { self.contact_ms.saturating_add(elapsed) } else { 0 };
        let landing = self.airborne && self.contact_ms >= 30;
        if self.droop_ms >= 80 {
            self.airborne = true;
        } else if self.contact_ms >= 30 || (!droop && !contact) {
            self.airborne = false;
        }
        // Invalid suspension is unknown, never evidence that all tyres lifted.
        if v.tyres.iter().any(|t| t.suspension.is_none()) {
            self.airborne = false;
        }
        tel.airborne = self.airborne;

        let mut compression_edge = false;
        let changes = v.tyres.iter().zip(prev.tyres).enumerate().map(|(i, (now, old))| {
            let signed_rate = match (now.travel_m, old.travel_m) {
                (Some(a), Some(b)) => (a - b) / dt,
                _ => match (now.suspension, old.suspension) {
                    (Some(a), Some(b)) => (a - b) * 0.05 / dt,
                    _ => 0.0,
                },
            };
            // Normalized travel defines compression direction. If it did
            // not change or is unavailable, use the signed metre travel.
            let compression_rate = match (now.suspension, old.suspension) {
                (Some(a), Some(b)) if (a - b).abs() > 0.0001 => {
                    signed_rate.abs().copysign(a - b)
                }
                _ => signed_rate,
            };
            let compressing = compression_rate > 0.03;
            compression_edge |= compressing && !self.compressing[i];
            self.compressing[i] = compressing;
            // Ignore settling noise; 1 m/s travel velocity is full-scale.
            ((signed_rate.abs() - 0.03) / 0.97).clamp(0.0, 1.0).powi(2)
        }).sum::<f32>();
        let moving = (tel.speed.abs() / 3.0).clamp(0.0, 1.0);
        let mut bump = (changes / 4.0).sqrt() * moving;
        if landing {
            let landing_g = v.acceleration.map_or(0.0, |a| a[1].max(0.0) / 9.80665);
            bump = bump.max((landing_g / 4.0).clamp(0.0, 1.0));
        }
        self.landing_retention_ms = self.landing_retention_ms.saturating_sub(elapsed);
        if self.landing_retention_ms == 0 {
            self.landing_event.amount = 0.0;
        }
        if landing && bump > 0.02 {
            self.landing_event.sequence = self.landing_event.sequence.wrapping_add(1);
            self.landing_event.amount = bump;
            self.landing_retention_ms = 120;
        }
        tel.landing_event = Some(self.landing_event);
        self.bump = (self.bump * (-dt / 0.08).exp()).max(bump);
        tel.suspension_bump = self.bump;
        self.suspension_cooldown_ms = self.suspension_cooldown_ms.saturating_sub(elapsed);
        if bump > 0.02 && (landing
            || (compression_edge && !self.airborne && self.suspension_cooldown_ms == 0))
        {
            self.suspension_event = self.suspension_event.wrapping_add(1);
            self.suspension_cooldown_ms = 80;
        }
        tel.suspension_event = Some(self.suspension_event);

        self.impact_cooldown_ms = self.impact_cooldown_ms.saturating_sub(elapsed);
        let horizontal_g = |v: VehicleTelemetry| v.acceleration
            .map_or(0.0, |a| a[0].hypot(a[2]) / 9.80665);
        let g = horizontal_g(v);
        let sharp_hit = g >= 2.5 && g - horizontal_g(prev) >= 1.0;
        let smash = v.smashable_delta_v >= 0.15 && v.smashable_mass > 0.0
            && (v.smashable_delta_v > prev.smashable_delta_v + 0.05
                || v.smashable_mass != prev.smashable_mass);
        let mut candidate = if sharp_hit { g } else { 0.0 };
        if smash {
            // A bounded haptic proxy, not an exact collision acceleration.
            // Recent smashable values can remain in packets: trigger edges.
            let weight = v.smashable_mass / (v.smashable_mass + 10.0);
            candidate = candidate.max(1.5 + v.smashable_delta_v / (0.1 * 9.80665) * weight);
        }
        candidate = candidate.min(12.0);
        // Debounce repeated contact without suppressing a more severe hit.
        // A light breakable followed by a wall can be less than 250 ms apart.
        // Compare against the accepted peak, not the decaying envelope: its
        // decay must not let weaker/noisy edges restart the same impact.
        let hit = if candidate > 0.0
            && (self.impact_cooldown_ms == 0 || candidate >= self.impact_peak + 1.0)
        {
            self.impact_peak = candidate;
            self.impact_event = self.impact_event.wrapping_add(1);
            self.impact_cooldown_ms = 250;
            candidate
        } else {
            0.0
        };
        self.impact = (self.impact * (-dt / 0.12).exp()).max(hit);
        tel.impact_g = self.impact;
        // A light smashable's decaying level falls below the generic 1.5 g
        // trigger after one packet. Keep its accepted peak and identity long
        // enough for latest-packet rendering, without replaying stale hits.
        tel.impact_event = Some(ImpactEvent {
            sequence: self.impact_event,
            magnitude_g: if self.impact_cooldown_ms >= 130 { self.impact_peak } else { 0.0 },
        });
        self.last = Some(v);
        Some((id, tel))
    }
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
