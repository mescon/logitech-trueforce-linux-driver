# FH6 surface-rumble validation

## Change under test

FH6's [Data Out specification](https://support.forza.net/hc/en-us/articles/51744149102611-Forza-Horizon-6-Data-Out-Documentation)
lists `SurfaceRumble` separately from `WheelOnRumbleStrip`. Decode the maximum
finite surface value across the four tyres, clamped to 0–1, regardless of strip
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
