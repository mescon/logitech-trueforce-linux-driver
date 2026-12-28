// SPDX-License-Identifier: GPL-2.0-only
//! Simulated TrueForce: engine haptics for games without native TrueForce.
//!
//! `logi-tf-sim` listens passively for game UDP telemetry (the Codemasters/EA
//! float array, modern F1, and EA Sports WRC all share port 20777; Project
//! CARS 2 / Automobilista 2 on port 5606; BeamNG OutGauge on port 4444;
//! Forza Horizon 6 Data Out on port 20782),
//! synthesizes an engine-note sample stream from rpm and throttle, and plays
//! it through the wheel's real TrueForce audio path via the in-repo
//! libtrueforce C library.
//!
//! Layering:
//! - [`codemasters`] / [`pcars`] / [`wrc`]: pure
//!   `&[u8] -> Option<(game id, Telemetry)>` packet parsers, fixture-tested.
//! - [`forza_horizon_6`]: strict parser for FH6's 324-byte Data Out packets.
//! - [`f1`] / [`beamng`]: decoders that are pure per packet but hold a
//!   running redline (`max_rpm`), which those formats do not transmit.
//! - [`synth`]: pure engine-note generator (1 kHz sample stream).
//! - [`config`]: `~/.config/logi-wheel/tf-sim.conf` key=value store.
//! - [`tf`]: safe wrapper over the libtrueforce FFI (stream lifecycle).
//! - [`g923`]: TrueForce for the Logitech G923, which libtrueforce does not
//!   recognize; discovery, packet building, and the FFB-mirror/idle state
//!   machine live here instead.
//! - [`lease`]: the per-wheel streaming lease, so two of our own streamers
//!   never take turns on the wheel's one-packet-per-millisecond endpoint.
//! - [`leds`]: the rev-display feeder (`wheel_rev_level` via sysfs).
//! - [`relay`]: the shared-memory telemetry relay wire format, for sims
//!   (iRacing, rF2/LMU, ...) that only publish telemetry through a
//!   Windows SDK the daemon cannot reach directly; see
//!   `dev/docs/shared-memory-telemetry-plan.md`.
//! - [`daemon`]: the UDP listen / synthesize / watchdog loop.
//! - [`sweep`]: the `--sweep` hardware-test mode (synthetic RPM sweep).
//! - [`capture`]: the `capture` subcommand, for recording an unsupported
//!   game's raw telemetry so its wire format can be added later.

pub mod beamng;
pub mod capture;
pub mod codemasters;
pub mod config;
pub mod daemon;
pub mod effects;
pub mod error;
pub mod f1;
pub mod ffb_keepalive;
pub mod forza_horizon_6;
pub mod g923;
/// The running game's own force-feedback strength, so the synthesized
/// haptics obey the same slider its forces do.
pub mod game_gain;
pub mod lease;
pub mod leds;
pub mod native_session;
pub mod pcars;
pub mod screen;
pub use logi_wheel_core::relay;
pub mod sweep;
pub mod synth;
pub use logi_wheel_core::telemetry;
pub mod tf;
pub mod wrc;

pub use error::{Error, Result};
