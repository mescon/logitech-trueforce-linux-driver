# FH6 surface-rumble validation

## Change under test

FH6's [Data Out specification](https://support.forza.net/hc/en-us/articles/51744149102611-Forza-Horizon-6-Data-Out-Documentation)
lists `SurfaceRumble` separately from `WheelOnRumbleStrip`. Decode the maximum
finite surface value across the four tyres, clamped to 0 to 1, regardless of strip
flags. Keep the existing speed scaling and smoothing in `RoadBumps`.

This changes simulated texture, not game-provided TrueForce or conventional
steering force. Do not infer a felt surface effect from engine vibration.

## Repeatable offline comparison

From `userspace/logi-wheel`:

```sh
cargo test -p logi-tf-sim --all-targets
cargo run -p logi-tf-sim --example fh6_surface_replay -- /path/to/capture.bin > /path/to/samples.csv
```

The example reads a `LOGITFCAP` v1 recording and runs the actual decoder and
`RoadBumps` effect twice with identical noise initialization: once with the old
strip gate applied to decoded roughness and once without it. It writes no
hardware output and opens no network sockets. Output is numeric CSV, not audio.
The summary counts active packets, moving packets (absolute speed >1 m/s), and
moving packets suppressed by the gate. Effect amplitudes use unit gain to isolate
the change; they are not predicted physical torque or the user's configured gain.

Rendering holds each packet until the next arrival at the effect's sample rate.
Intervals over 100 ms are omitted and both effect states reset. Invalid/menu
samples also reset both states. The final packet has no following duration and
is not rendered. This is a deterministic decoder/effect comparison, not a model
of the daemon's watchdog, batching, transport, or wheel latency. Repeat the
command and compare the CSV byte for byte; keep the source commit and capture
SHA-256 with the result.

Decoder tests cover all strip-flag combinations, every tyre, bounds, nonfinite
values, and propagation into the real road effect including settling at rest.

## Controlled surface recording

Use the existing working game/driver setup first. Capture passively if the daemon
already owns the telemetry port; do not start a second UDP listener on that port.
A standard `logi-tf-sim capture` recording is suitable when no daemon owns it.

1. Record the game, Proton, driver, simulator build, car and route. Keep the same
   car, assists and weather between runs. Name each recording by observed surface.
2. On a short, clear paved section, drive steadily at a modest speed for about
   10 seconds, then stop. Record speed and per-tyre surface/strip values.
3. Repeat on adjacent grass or dirt at approximately the same speed. Exclude
   collisions, wheelspin and airborne intervals from any surface comparison.
4. Repeat the paved section, then stop and pause. The return run checks whether
   the change follows surface rather than elapsed time or speed alone.
5. Run the offline example on each capture. Confirm whether differences correlate
   with the observed surfaces. Do not label a nonzero field as off-road texture
   without that observation. If values do not distinguish the surfaces, report
   that limitation rather than adding a guessed terrain classifier.

## Temporary hardware A/B check, before installation

Only after the controlled capture passes, arrange a supervised test of the
local build. Stop the existing simulator cleanly before starting a test process;
verify the wheel's streaming lease and ensure there is only one output writer.
Keep the known working driver force path and game bindings. Use a separate test
configuration and the established low intensity; silence engine and other
simulated layers to isolate `road_bumps`. Preserve conventional game FFB.

Compare the same short route with road texture disabled and enabled. Capture
telemetry and logs in both runs. Confirm that texture follows the surface, stops
promptly when stationary/paused, and creates no delayed output or uncontrolled
motion. Leave desktop control with the tester and stop immediately if unexpected
movement returns. Restore the original simulator/configuration after the test.
Do not install or claim hardware validation until the tester confirms the
isolated effect and the logs support the result.

## Submission evidence

A focused PR should include decoder regression results, offline A/B counts,
controlled surface observations, repeatability checks, build/hardware versions,
and the hardware A/B result with any limitations. A previous generic "feedback
worked" report does not meet this gate. Do not post intermediate troubleshooting
results to the unrelated gear-mapping discussion.

## Recorded validation: 2026-12-29

Decoder/effect code tested: `01be2e3` (`logi-tf-sim 0.43.8`, based on
`v0.43.8`). Logitech G923 Xbox (`046d:c26e`), driver v0.43.7 with
`g923_xbox_dd_engine=1`, Linux `7.3.11-zen1-2-zen`, Arch Linux. Game capture:
FH6 Steam build `26910878`, GE-Proton11-20, 2022 Miata RF (car ordinal 3823).

The original saved drive reproduces 292 moving packets with nonzero rumble and
no strip flags, out of 810 moving packets (>1 m/s). At unit effect gain, the
old gate yields zero road-only output; the revised decoder yields nonzero
output. Two offline runs produce byte-identical CSV.

A new passive recording used the same car on pavement, then mixed grass/dirt/
water, then pavement again. The tester reported the terrain variation, so the
middle run is **not** labelled as a pure grass test. In the common 8 to 14 m/s
speed band, selecting packets with no puddle indication and zero smashable
velocity loss gives:

| Recording | Selected packets | Maximum per-tyre surface rumble |
| --- | ---: | --- |
| Pavement A | 1,584 | 0 in every selected packet |
| Mixed off-road | 1,104 | 0.6 in 1,102 packets; 0.12 in 2 packets |
| Pavement B | 162 | 0 in every selected packet |

All three runs report zero strip flags. The comparison establishes ordinary
surface rumble without a strip; it does not identify the exact off-road material
or independently exclude every slip/airborne event. The first paved run also
has a brief nonzero low-speed start, outside the selected comparison band.

A supervised automated bench replay then fed the **same recorded packets** to
the temporary decoder build on a separate UDP port. Engine and other simulated
layers were muted for the road check. The harness kept a zero-torque evdev
session open, monitored the physical steering axis with a 20-degree abort
threshold, and terminated the simulator after a stationary tail. A separate
engine-only positive control was felt. USB monitoring confirmed valid sample
packets and successful OUT completions.

The isolated road effect was imperceptible at the tester's usual 9.9% effective
intensity, including with the road layer at 100%. At **30% master, 100% per-game,
100% road-layer gain**, the tester reported it was gently perceptible, similar
to the preceding engine control, and settled promptly. The final four-second
road replay followed by three seconds at rest completed with under 0.1 degrees
of observed steering movement, no USB completion errors, and zero-valued
sample windows during the stationary tail. The daemon entered standby, stopped
after its telemetry timeout, and exited cleanly.

This validates the decoded signal and isolated physical texture for this
hardware/configuration. The final bench check ran with FH6 closed; simultaneous
in-game steering FFB and subjective driving latency were not revalidated by
that replay. No defaults, synthesis gains, or installed simulator were changed
by this patch. The temporary test gains are **not** proposed defaults.

Capture SHA-256 values (raw recordings retained locally):

- Original drive: `de320c00752c67de645f020d9a28c43b705ef749d3be952f919283d0a08e5681`
- Pavement A: `089fd68cd1829d241b9698caa4ee0e2e1b57597e62646ada1418415c6ae641a6`
- Mixed off-road: `8259cb80577fc38cdf093e9bae0b287dde63f2979ae0c2986ac3d411257a4d10`
- Pavement B: `b3a46e076a9bfc51d1fcd7771930ffdd0f0f5688fa60357d07f9f6c705d0131e`
