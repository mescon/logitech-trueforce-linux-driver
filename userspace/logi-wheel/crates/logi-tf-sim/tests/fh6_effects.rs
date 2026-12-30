// SPDX-License-Identifier: GPL-2.0-only
//! Packet-to-effect tests. No sockets, device access or force output.
use logi_tf_sim::effects::{EffectGains, EffectId, Mixer};
use logi_tf_sim::forza_horizon_6::{parse, Decoder, PACKET_LEN};

fn float(p: &mut [u8], at: usize, v: f32) { p[at..at + 4].copy_from_slice(&v.to_le_bytes()); }
fn int(p: &mut [u8], at: usize, v: i32) { p[at..at + 4].copy_from_slice(&v.to_le_bytes()); }
fn time(p: &mut [u8], ms: u32) { p[4..8].copy_from_slice(&ms.to_le_bytes()); }
fn packet(ms: u32) -> Vec<u8> {
    let mut p = vec![0; PACKET_LEN];
    int(&mut p, 0, 1);
    time(&mut p, ms);
    float(&mut p, 8, 8000.0);
    float(&mut p, 16, 3000.0);
    float(&mut p, 40, 20.0);
    float(&mut p, 256, 20.0);
    int(&mut p, 212, 3823);
    int(&mut p, 228, 4);
    for i in 0..4 {
        float(&mut p, 68 + i * 4, 0.4);
        float(&mut p, 100 + i * 4, 40.0);
    }
    p[319] = 1;
    p
}

#[test]
fn every_tyre_and_slip_channel_contributes_without_assist_flags() {
    for base in [84, 164, 180] {
        for tyre in 0..4 {
            for sign in [-1.0, 1.0] {
                let mut p = packet(0);
                float(&mut p, base + tyre * 4, 3.0 * sign);
                let t = parse(&p).unwrap().1;
                assert_eq!(t.wheel_slip, 0.5, "offset {}", base + tyre * 4);
                assert!(!t.abs_active && !t.traction_control);
            }
        }
    }
    let mut p = packet(0);
    for base in [84, 164, 180] { float(&mut p, base, 3.0); }
    assert_eq!(parse(&p).unwrap().1.wheel_slip, 0.5, "same tyre counted three times");
    for tyre in 1..4 { float(&mut p, 180 + tyre * 4, 3.0); }
    assert_eq!(parse(&p).unwrap().1.wheel_slip, 1.0);
}

#[test]
fn slip_handles_locking_reverse_and_stationary_wheelspin_without_idle_noise() {
    let mut p = packet(0);
    float(&mut p, 84, -3.0);
    float(&mut p, 100, 0.0); // locked tyre on moving car
    assert!(parse(&p).unwrap().1.wheel_slip > 0.0);
    float(&mut p, 256, -20.0);
    assert!(parse(&p).unwrap().1.wheel_slip > 0.0);
    float(&mut p, 256, 0.0);
    assert_eq!(parse(&p).unwrap().1.wheel_slip, 0.0);
    float(&mut p, 100, -50.0);
    assert!(parse(&p).unwrap().1.wheel_slip > 0.0);
    float(&mut p, 84, 0.8);
    assert_eq!(parse(&p).unwrap().1.wheel_slip, 0.0, "normal grip is not loss");
}

#[test]
fn puddles_combine_each_tyre_and_stop_at_rest() {
    let mut p = packet(0);
    for tyre in 0..4 {
        int(&mut p, 132 + tyre * 4, 1);
        assert_eq!(parse(&p).unwrap().1.water_level, (tyre + 1) as f32 / 4.0);
    }
    float(&mut p, 256, 0.0);
    assert_eq!(parse(&p).unwrap().1.water_level, 0.0);
    float(&mut p, 256, 20.0);
    for tyre in 0..4 { int(&mut p, 132 + tyre * 4, 2); }
    assert_eq!(parse(&p).unwrap().1.water_level, 0.0, "invalid flags are not true");
}

#[test]
fn extra_measurements_use_fh6_offsets_and_keep_signed_travel() {
    let mut p = packet(123);
    float(&mut p, 236, 2.0);
    float(&mut p, 240, 100.0);
    float(&mut p, 260, 150_000.0);
    float(&mut p, 264, 250.0);
    float(&mut p, 284, 9.0);
    for i in 0..4 { float(&mut p, 196 + i * 4, -0.01 * (i + 1) as f32); }
    let v = parse(&p).unwrap().1.vehicle.unwrap();
    assert_eq!(v.timestamp_ms, 123);
    assert_eq!(v.car_id, 3823);
    assert_eq!(v.cylinders, Some(4));
    assert_eq!(v.power_w, Some(150_000.0));
    assert_eq!(v.torque_nm, Some(250.0));
    assert_eq!(v.boost_psi, Some(9.0));
    assert_eq!((v.smashable_delta_v, v.smashable_mass), (2.0, 100.0));
    for (i, tyre) in v.tyres.iter().enumerate() {
        assert_eq!(tyre.travel_m, Some(-0.01 * (i + 1) as f32));
    }
}

#[test]
fn invalid_optional_values_are_unknown_or_inert_not_flight_or_full_strength() {
    let mut p = packet(0);
    for offset in (20..=208).step_by(4).chain([236, 240, 260, 264, 284]) {
        float(&mut p, offset, f32::NAN);
    }
    int(&mut p, 228, -1);
    let t = parse(&p).unwrap().1;
    let v = t.vehicle.unwrap();
    assert!(v.acceleration.is_none() && v.velocity.is_none() && v.cylinders.is_none());
    assert!(v.power_w.is_none() && v.torque_nm.is_none() && v.boost_psi.is_none());
    assert_eq!((t.wheel_slip, t.water_level, t.surface_roughness), (0.0, 0.0, 0.0));
    let mut decoder = Decoder::default();
    decoder.parse(&p).unwrap();
    for ms in [20, 40, 80, 160] {
        time(&mut p, ms);
        let t = decoder.parse(&p).unwrap().1;
        assert!(!t.airborne);
        assert_eq!((t.suspension_bump, t.impact_g), (0.0, 0.0));
    }
}

#[test]
fn suspension_uses_each_tyre_retains_short_events_and_settles() {
    for tyre in 0..4 {
        let mut decoder = Decoder::default();
        let mut p = packet(0);
        assert_eq!(decoder.parse(&p).unwrap().1.suspension_bump, 0.0);
        time(&mut p, 16);
        float(&mut p, 196 + tyre * 4, 0.02);
        let bump = decoder.parse(&p).unwrap().1.suspension_bump;
        assert!(bump > 0.1);
        time(&mut p, 32);
        let tail = decoder.parse(&p).unwrap().1.suspension_bump;
        assert!(tail > 0.0 && tail < bump, "UDP drain lost a short event");
        for ms in (48..=1008).step_by(16) { time(&mut p, ms); decoder.parse(&p).unwrap(); }
        time(&mut p, 1024);
        assert!(decoder.parse(&p).unwrap().1.suspension_bump < 0.00001);
    }
}

#[test]
fn repeated_equal_strength_bumps_retrigger_without_replaying_held_samples() {
    let mut gains = EffectGains::default();
    for id in EffectId::ALL { gains.set(id, if id == EffectId::Suspension { 100 } else { 0 }); }
    let mut mixer = Mixer::new(4, 0.35, gains);
    let mut decoder = Decoder::default();
    let mut p = packet(0);
    let mut out = Vec::new();
    let mut latest = decoder.parse(&p).unwrap().1;
    mixer.render(&latest, 1.0, 400, &mut out);
    for stroke in 1..=9 {
        time(&mut p, stroke * 100);
        let compressing = stroke % 2 == 1;
        for tyre in 0..4 {
            float(&mut p, 196 + tyre * 4, if compressing { 0.02 } else { 0.0 });
            float(&mut p, 68 + tyre * 4, if compressing { 0.6 } else { 0.4 });
        }
        latest = decoder.parse(&p).unwrap().1;
        mixer.render(&latest, 1.0, 400, &mut out);
        if compressing {
            assert!(out.iter().any(|v| v.abs() > 0.01), "lost repeated bump {stroke}");
        }
    }
    // Re-rendering the final packet cannot create more events. Let its
    // burst finish, then require silence on the held state.
    mixer.render(&latest, 1.0, 800, &mut out);
    mixer.render(&latest, 1.0, 800, &mut out);
    assert!(out.iter().all(|v| *v == 0.0), "held packet retriggered a jolt");
}

#[test]
fn sustained_compression_and_packet_draining_do_not_duplicate_suspension_events() {
    let mut decoder = Decoder::default();
    let mut p = packet(0);
    assert_eq!(decoder.parse(&p).unwrap().1.suspension_event, Some(0));
    for step in 1..=20 {
        time(&mut p, step * 16);
        float(&mut p, 196, step as f32 * 0.004);
        float(&mut p, 68, 0.4 + step as f32 * 0.01);
        // One continuous compression stroke is one event even though
        // its level keeps refreshing and its cooldown has elapsed.
        assert_eq!(decoder.parse(&p).unwrap().1.suspension_event, Some(1));
    }
    time(&mut p, 336);
    float(&mut p, 196, 0.0);
    float(&mut p, 68, 0.4);
    let rebound = decoder.parse(&p).unwrap().1;
    assert_eq!(rebound.suspension_event, Some(1));
    time(&mut p, 352);
    float(&mut p, 196, 0.02);
    float(&mut p, 68, 0.6);
    let new_compression = decoder.parse(&p).unwrap().1;
    assert_eq!(new_compression.suspension_event, Some(2));
    time(&mut p, 368);
    let newest = decoder.parse(&p).unwrap().1;
    assert_eq!(newest.suspension_event, Some(2), "draining lost the event identity");
    assert!(newest.suspension_bump > 0.0);
}

fn fly(p: &mut [u8]) {
    for i in 0..4 { float(p, 68 + i * 4, 0.0); }
    float(p, 36, 3.0);
    float(p, 24, -9.8);
}

#[test]
fn flight_requires_all_tyres_motion_and_dwell_then_landing_produces_a_jolt() {
    let mut decoder = Decoder::default();
    let mut p = packet(0);
    decoder.parse(&p).unwrap();
    fly(&mut p);
    for ms in [16, 32, 48, 64] {
        time(&mut p, ms);
        assert!(!decoder.parse(&p).unwrap().1.airborne, "short extension is not flight");
    }
    time(&mut p, 80);
    assert!(decoder.parse(&p).unwrap().1.airborne);
    for i in 0..4 { float(&mut p, 68 + i * 4, 0.5); }
    float(&mut p, 24, 35.0);
    time(&mut p, 96);
    let first_contact = decoder.parse(&p).unwrap().1;
    assert!(first_contact.airborne, "contact needs confirmation");
    assert_eq!(first_contact.suspension_event, Some(0), "unconfirmed contact double-fired a landing");
    time(&mut p, 112);
    let landed = decoder.parse(&p).unwrap().1;
    assert!(!landed.airborne);
    assert!(landed.suspension_bump > 0.5, "landing was lost");
    assert_eq!(landed.suspension_event, Some(1), "confirmed landing needs one event");
    assert_eq!(landed.impact_g, 0.0, "vertical landing was called a crash");
    let touchdown = landed.landing_event.unwrap();
    assert_eq!(touchdown.sequence, 1);
    assert!(touchdown.amount > 0.5);
    // A renderer can miss the transition while the UDP socket is drained.
    time(&mut p, 176);
    let drained = decoder.parse(&p).unwrap().1;
    assert_eq!(drained.landing_event, Some(touchdown));
    time(&mut p, 240);
    let expired = decoder.parse(&p).unwrap().1.landing_event.unwrap();
    assert_eq!(expired.sequence, 1);
    assert_eq!(expired.amount, 0.0);
    int(&mut p, 0, 0);
    assert!(decoder.parse(&p).is_none());
    int(&mut p, 0, 1);
    time(&mut p, 256);
    assert_eq!(decoder.parse(&p).unwrap().1.landing_event.unwrap().sequence, 0);
}

#[test]
fn one_contact_tyre_or_no_motion_cannot_infer_flight() {
    for variant in 0..3 {
        let mut decoder = Decoder::default();
        let mut p = packet(0);
        decoder.parse(&p).unwrap();
        fly(&mut p);
        match variant {
            0 => float(&mut p, 68, 0.4),
            1 => { float(&mut p, 36, 0.0); float(&mut p, 24, 0.0); }
            _ => float(&mut p, 256, 0.0),
        }
        for ms in (16..=320).step_by(16) {
            time(&mut p, ms);
            assert!(!decoder.parse(&p).unwrap().1.airborne);
        }
    }
}

#[test]
fn impacts_use_sharp_horizontal_events_or_new_smashables_not_normal_braking() {
    let mut decoder = Decoder::default();
    let mut p = packet(0);
    decoder.parse(&p).unwrap();
    time(&mut p, 16);
    float(&mut p, 28, -15.0);
    assert_eq!(decoder.parse(&p).unwrap().1.impact_g, 0.0);
    time(&mut p, 32);
    float(&mut p, 28, -50.0);
    let hit = decoder.parse(&p).unwrap().1.impact_g;
    assert!(hit > 2.5);
    for ms in (48..=400).step_by(16) {
        time(&mut p, ms);
        assert!(decoder.parse(&p).unwrap().1.impact_g < hit, "sustained contact retriggered");
    }
    time(&mut p, 416);
    float(&mut p, 28, 0.0);
    float(&mut p, 236, 4.0);
    float(&mut p, 240, 100.0);
    let smash = decoder.parse(&p).unwrap().1.impact_g;
    assert!(smash > 1.5);
    for ms in (432..=1008).step_by(16) {
        time(&mut p, ms);
        assert!(decoder.parse(&p).unwrap().1.impact_g < smash, "recent smashable retriggered");
    }
}

#[test]
fn light_breakable_survives_packet_draining_without_replaying_held_state() {
    let mut gains = EffectGains::default();
    for id in EffectId::ALL { gains.set(id, if id == EffectId::Collision { 100 } else { 0 }); }
    let mut mixer = Mixer::new(4, 0.35, gains);
    let mut decoder = Decoder::default();
    let mut p = packet(0);
    let mut out = Vec::new();
    mixer.render(&decoder.parse(&p).unwrap().1, 0.3, 40, &mut out);
    time(&mut p, 8);
    // Real FH6 light-object measurements. Their proxy exceeds the generic
    // collision threshold for only the first packet, not the next one.
    float(&mut p, 236, 0.261);
    float(&mut p, 240, 0.25);
    decoder.parse(&p).unwrap();
    for ms in [16, 24, 32] {
        time(&mut p, ms);
        decoder.parse(&p).unwrap();
    }
    time(&mut p, 40);
    let latest = decoder.parse(&p).unwrap().1;
    assert!(latest.impact_g < 1.5);
    // Like the daemon, render only the newest of several received packets.
    mixer.render(&latest, 0.3, 400, &mut out);
    assert!(out.iter().any(|v| v.abs() > 0.01), "UDP drain lost the breakable impact");
    mixer.render(&latest, 0.3, 1600, &mut out);
    mixer.render(&latest, 0.3, 1600, &mut out);
    assert!(out.iter().all(|v| *v == 0.0), "held impact replayed");
    // A new renderer must not play an event long after its retention window.
    time(&mut p, 200);
    let stale = decoder.parse(&p).unwrap().1;
    let mut fresh = Mixer::new(4, 0.35, gains);
    fresh.render(&stale, 0.3, 400, &mut out);
    assert!(out.iter().all(|v| *v == 0.0), "expired impact replayed");
}

#[test]
fn light_breakable_cannot_mask_a_stronger_wall_hit_during_cooldown() {
    let mut decoder = Decoder::default();
    let mut p = packet(0);
    decoder.parse(&p).unwrap();
    time(&mut p, 16);
    // Recorded sequence: a 0.2 kg breakable, then a wall ~170 ms later.
    float(&mut p, 236, 0.51);
    float(&mut p, 240, 0.2);
    let barrier = decoder.parse(&p).unwrap().1.impact_g;
    assert!(barrier > 1.5 && barrier < 2.0);
    time(&mut p, 176);
    float(&mut p, 236, 0.0);
    float(&mut p, 240, 0.0);
    decoder.parse(&p).unwrap();
    time(&mut p, 186);
    float(&mut p, 28, -7.0 * 9.80665);
    let wall = decoder.parse(&p).unwrap().1.impact_g;
    assert!(wall >= 6.9, "breakable cooldown masked the wall: {wall}");
    time(&mut p, 196);
    float(&mut p, 28, -11.0 * 9.80665);
    assert!(decoder.parse(&p).unwrap().1.impact_g >= 10.9, "rising impact peak was lost");
    time(&mut p, 206);
    float(&mut p, 28, -13.0 * 9.80665);
    assert_eq!(decoder.parse(&p).unwrap().1.impact_g, 12.0, "peak must remain bounded");
    // Decay must not make weaker edges qualify as another escalation.
    for (ms, g) in [(246, 0.0), (266, 8.0), (286, 0.0), (306, 9.0), (326, 0.0), (346, 8.5)] {
        time(&mut p, ms);
        float(&mut p, 28, -g * 9.80665);
        let t = decoder.parse(&p).unwrap().1;
        let expected = 12.0 * (-(ms as f32 - 206.0) / 120.0).exp();
        assert!((t.impact_g - expected).abs() < 0.001, "weaker/noisy contact retriggered at {ms}");
    }
}

#[test]
fn accepted_impact_identity_tracks_contacts_not_persistent_smashable_values() {
    let mut decoder = Decoder::default();
    let mut p = packet(0);
    assert_eq!(decoder.parse(&p).unwrap().1.impact_event.unwrap().sequence, 0);
    time(&mut p, 8);
    float(&mut p, 236, 0.26);
    float(&mut p, 240, 0.25);
    let first = decoder.parse(&p).unwrap().1.impact_event.unwrap();
    assert_eq!(first.sequence, 1);
    assert!(first.magnitude_g >= 1.5);
    for ms in [16, 40, 80, 120] {
        time(&mut p, ms);
        assert_eq!(decoder.parse(&p).unwrap().1.impact_event.unwrap(), first);
    }
    time(&mut p, 136);
    let expired = decoder.parse(&p).unwrap().1.impact_event.unwrap();
    assert_eq!(expired.sequence, first.sequence);
    assert_eq!(expired.magnitude_g, 0.0);
    // A stronger wall accepted inside the cooldown advances the identity.
    time(&mut p, 144);
    float(&mut p, 28, -8.0 * 9.80665);
    let wall = decoder.parse(&p).unwrap().1.impact_event.unwrap();
    assert_eq!(wall.sequence, 2);
    assert!(wall.magnitude_g > 7.9);
    // Persistent recent-object fields do not keep creating impacts.
    for ms in (160..=800).step_by(16) {
        time(&mut p, ms);
        assert_eq!(decoder.parse(&p).unwrap().1.impact_event.unwrap().sequence, 2);
    }
    time(&mut p, 816);
    int(&mut p, 212, 123);
    let reset = decoder.parse(&p).unwrap().1.impact_event.unwrap();
    assert_eq!((reset.sequence, reset.magnitude_g), (0, 0.0));
}

#[test]
fn fh6_breakable_and_wall_pulses_have_distinct_energy_and_finish_in_silence() {
    use logi_tf_sim::telemetry::{ImpactEvent, Telemetry};
    let mut gains = EffectGains::default();
    for id in EffectId::ALL { gains.set(id, if id == EffectId::Collision { 100 } else { 0 }); }
    let mut energies = Vec::new();
    for magnitude_g in [1.51, 12.0] {
        let mut mixer = Mixer::new(4, 0.35, gains);
        let tel = Telemetry {
            rpm: 3000.0, max_rpm: 8000.0,
            impact_event: Some(ImpactEvent { sequence: 1, magnitude_g }),
            ..Default::default()
        };
        let mut out = Vec::new();
        mixer.render(&tel, 0.3, 1600, &mut out);
        assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 0.3));
        energies.push(out.iter().map(|v| v * v).sum::<f32>());
        mixer.render(&tel, 0.3, 1600, &mut out);
        assert!(out.iter().all(|v| *v == 0.0));
    }
    assert!(energies[0] > 0.1, "breakable pulse is silent");
    assert!(energies[1] > energies[0] * 3.0, "wall lacks a distinct stronger pulse");
}

#[test]
fn resets_clock_wrap_duplicates_reordering_and_car_changes_are_safe() {
    let mut decoder = Decoder::default();
    let mut p = packet(u32::MAX - 15);
    decoder.parse(&p).unwrap();
    time(&mut p, 0);
    float(&mut p, 196, 0.02);
    assert!(decoder.parse(&p).unwrap().1.suspension_bump > 0.0, "wrap is not a gap");
    assert!(decoder.parse(&p).is_none(), "duplicate accepted");
    time(&mut p, u32::MAX);
    assert!(decoder.parse(&p).is_none(), "out-of-order packet accepted");
    time(&mut p, 400);
    let gap = decoder.parse(&p).unwrap().1;
    assert_eq!((gap.suspension_bump, gap.impact_g), (0.0, 0.0));
    time(&mut p, 416);
    int(&mut p, 212, 123);
    float(&mut p, 196, 0.3);
    assert_eq!(decoder.parse(&p).unwrap().1.suspension_bump, 0.0);
    int(&mut p, 0, 0);
    assert!(decoder.parse(&p).is_none());
    int(&mut p, 0, 1);
    time(&mut p, 432);
    assert_eq!(decoder.parse(&p).unwrap().1.suspension_bump, 0.0);
    decoder.reset();
    time(&mut p, 448);
    assert_eq!(decoder.parse(&p).unwrap().1.suspension_bump, 0.0);
    // A replacement car may start a new game clock; do not mistake it for
    // an out-of-order packet from the previous car.
    int(&mut p, 212, 999);
    time(&mut p, 1);
    assert_eq!(decoder.parse(&p).unwrap().1.suspension_bump, 0.0);
}

#[test]
fn every_new_layer_renders_finite_bounded_samples_and_respects_zero_gain() {
    for id in [EffectId::TractionLoss, EffectId::Suspension, EffectId::Water, EffectId::Collision] {
        let mut gains = EffectGains::default();
        for other in EffectId::ALL { gains.set(other, if other == id { 100 } else { 0 }); }
        let mut mixer = Mixer::new(4, 0.35, gains);
        let mut decoder = Decoder::default();
        let mut p = packet(0);
        let mut out = Vec::new();
        mixer.render(&decoder.parse(&p).unwrap().1, 0.3, 200, &mut out);
        time(&mut p, 16);
        float(&mut p, 84, 3.0);
        float(&mut p, 196, 0.02);
        float(&mut p, 236, 3.0);
        float(&mut p, 240, 100.0);
        int(&mut p, 132, 1);
        let t = decoder.parse(&p).unwrap().1;
        mixer.render(&t, 0.3, 800, &mut out);
        assert!(out.iter().all(|v| v.is_finite() && v.abs() <= 0.3));
        assert!(out.iter().any(|v| v.abs() > 0.00001), "silent layer {id:?}");
        mixer.render(&t, 0.0, 800, &mut out);
        assert!(out.iter().all(|v| *v == 0.0));
        gains.set(id, 0);
        let mut muted = Mixer::new(4, 0.35, gains);
        muted.render(&t, 1.0, 800, &mut out);
        assert!(out.iter().all(|v| *v == 0.0));
    }
}
