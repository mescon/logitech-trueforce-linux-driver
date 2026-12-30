// SPDX-License-Identifier: GPL-2.0-only
//! The normalized telemetry sample all parsers decode into.

/// Per-tyre FH6 measurements, ordered front-left, front-right, rear-left,
/// rear-right. Missing/invalid suspension readings cannot imply loss of contact.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct TyreTelemetry {
    pub slip_ratio: f32,
    pub slip_angle: f32,
    pub combined_slip: f32,
    /// Radians per second, signed for reverse rotation.
    pub rotation_speed: f32,
    /// 0 is full extension; 1 is full compression.
    pub suspension: Option<f32>,
    /// Signed travel in metres; FH6 captures include negative values.
    pub travel_m: Option<f32>,
    pub in_puddle: bool,
}

/// Extra vehicle measurements available from FH6. Other sources leave this
/// absent; the relay wire format is unchanged. These are measurements, not
/// ABS/TCS activation indicators or a steering-torque command.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct VehicleTelemetry {
    pub timestamp_ms: u32,
    pub car_id: i32,
    pub tyres: [TyreTelemetry; 4],
    /// Local axes: right, up, forward. Metres/second squared.
    pub acceleration: Option<[f32; 3]>,
    /// Local velocity, metres/second.
    pub velocity: Option<[f32; 3]>,
    pub cylinders: Option<u8>,
    pub power_w: Option<f32>,
    pub torque_nm: Option<f32>,
    pub boost_psi: Option<f32>,
    pub smashable_delta_v: f32,
    pub smashable_mass: f32,
}

/// A recent accepted impact. Its identity and original magnitude survive
/// packet draining; the source expires the magnitude after a bounded window.
/// This is local decoder state, not an addition to the relay wire format.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct ImpactEvent {
    pub sequence: u32,
    pub magnitude_g: f32,
}

/// A confirmed inferred touchdown, retained briefly across packet draining.
/// Separate identity keeps ordinary compression from replaying a landing.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct LandingEvent {
    pub sequence: u32,
    pub amount: f32,
}

/// One decoded telemetry sample, normalized across wire formats.
/// `Default` is the inert sample: engine stopped, nothing intervening,
/// nothing hit. Parsers build on it with `..Default::default()` so adding a
/// field cannot silently give an existing source a wrong value, only a
/// quiet one.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Telemetry {
    /// Engine speed in revolutions per minute.
    pub rpm: f32,
    /// Engine redline in revolutions per minute (> 0 for a valid sample).
    pub max_rpm: f32,
    /// Throttle position, 0.0 to 1.0.
    pub throttle: f32,
    /// Vehicle speed in meters per second.
    pub speed: f32,
    /// Whether the car's pit-limiter is engaged, where the wire format says
    /// so. Formats that carry no such field leave this false, which is the
    /// same thing as "not limiting" for every consumer of it.
    ///
    /// Only the rev lights use this: G Hub renders a pit limiter by
    /// flashing the whole strip rather than by any device-side effect (see
    /// `docs/PROTOCOL_SPECIFICATION.md` 12.4), so it is reproduced here
    /// rather than in the driver.
    pub pit_limiter: bool,

    // ---------------------------------------------------------------
    // Inputs for the effects in `crate::effects`.
    //
    // Every one defaults to the value that means "nothing happening", so a
    // format that does not carry a field leaves its effects silent rather
    // than wrong. That is the same contract `pit_limiter` already has: a
    // source that never reports a limiter is indistinguishable from a car
    // without one, and it is why an effect can ship before every format can
    // feed it.
    // ---------------------------------------------------------------
    /// Selected gear: negative reverse, 0 neutral, 1.. forward. Drives the
    /// gear-shift effect, which fires on a change rather than a value.
    pub gear: i8,
    /// Brake pedal, 0..1.
    pub brake: f32,
    /// Clutch pedal, 0..1.
    pub clutch: f32,
    /// ABS is actively modulating, not merely fitted.
    pub abs_active: bool,
    /// Traction or stability control is intervening.
    pub traction_control: bool,
    /// Tyre slip, 0 none .. 1 fully broken away. FH6 includes wheelspin,
    /// braking lock and sliding across all four tyres. Sources that only
    /// report a warning lamp set this to a nominal level instead.
    pub wheel_slip: f32,
    /// All wheels off the ground.
    pub airborne: bool,
    /// Surface roughness underneath, 0 smooth .. 1 coarse.
    pub surface_roughness: f32,
    /// Impact magnitude in g for this sample, 0 when nothing was hit.
    pub impact_g: f32,
    /// DRS (or any push-to-pass equivalent) is open.
    pub drs_active: bool,
    /// FH6 source measurements; absent for existing telemetry producers.
    pub vehicle: Option<VehicleTelemetry>,
    /// Inferred suspension/landing impulse, 0..1, with a bounded decay.
    pub suspension_bump: f32,
    /// FH6 suspension event sequence. New compression/landing events advance
    /// it even at equal strength. None keeps legacy level-based behaviour.
    pub suspension_event: Option<u32>,
    /// FH6 inferred touchdown identity/strength, retained for 120 ms.
    /// Local decoder state; absent from the relay wire format.
    pub landing_event: Option<LandingEvent>,
    /// Per-tyre puddle coverage scaled by speed, 0..1.
    pub water_level: f32,
    /// FH6 accepted impact identity/peak, retained for 120 ms. None keeps
    /// legacy level-based collision detection for existing sources.
    pub impact_event: Option<ImpactEvent>,
}
