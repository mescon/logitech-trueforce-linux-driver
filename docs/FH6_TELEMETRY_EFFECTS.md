# FH6 telemetry effects

Extends the FH6 Data Out decoder and simulator with six effect areas.
These are telemetry-derived textures alongside conventional steering FFB;
they are not native game-provided TrueForce or reconstructed steering torque.

## Decoding and effect behavior

The [FH6 Data Out specification](https://support.forza.net/hc/en-us/articles/51744149102611-Forza-Horizon-6-Data-Out-Documentation)
defines the 324-byte packet. Early tyre fields share the FH4/5 offsets;
FH6 inserts twelve bytes after `NumCylinders`, so later offsets differ.
Invalid optional measurements become unknown/inert.

| Effect | Input and behavior |
| --- | --- |
| Tyre slip | Per tyre, take the largest magnitude of ratio, angle and combined slip; combine tyres by RMS. A provisional 1–3 slip ramp, vehicle speed and wheel rotation suppress stationary noise while retaining wheelspin. This does not infer ABS/TCS activation. |
| Suspension | Differentiate signed travel by game timestamp; normalized travel is a fallback with an assumed 5 cm scale. Compression edges have an 80 ms refractory period and retained event identities. Ordinary bumps use the existing small pulse. |
| Landing | Confirm inferred flight-to-contact transitions, using travel/positive vertical acceleration for strength. Retain touchdown identity/strength for 120 ms across UDP draining. Emit a distinct 180–300 ms pulse, 80–55 Hz, scaled by strength; small subsequent compression cannot truncate it. |
| Airborne quieting | Require prior contact, all four valid suspension values near extension, motion and speed, with 80 ms dwell. Renewed contact requires 30 ms. Quiet road/slip/water while retaining engine and transient cues. There is no explicit airborne flag. |
| Impacts | Sharp horizontal acceleration changes or new smashable mass/velocity-loss edges produce bounded proxies. Retain accepted event/peak for 120 ms. Stronger hits can escalate during cooldown, so a breakable cannot mask a following wall hit. Held values cannot repeatedly fire. |
| Water | Fraction of tyres reporting a puddle, scaled by speed and smoothed on entry/exit. Adds texture, not aquaplaning torque. |
| Engine | Use reported cylinder count with configured fallback. Blend throttle with bounded, smoothed torque/power load and modest positive boost emphasis. Signed overrun is retained. Other sources preserve their prior behavior. |

The stateful decoder processes every datagram before the daemon retains its
latest sample. Game timestamps govern derivatives/dwell; duplicates and
out-of-order packets do not replay events. Car changes, long gaps, invalid
or menu packets and stream teardown clear event history. The mixer resets
vehicle-specific state as well. Captured game-provided TrueForce retains
priority, and the existing output lease, transport and driver are unchanged.

Suspension and water appear in the existing GUI/TUI effect controls, each
with a conservative 25% default. Existing gains stay unchanged. Master × game
× layer still governs amplitude; airborne gain controls attenuation depth.

## Local validation

Hardware: Logitech G923 Xbox (`046d:c26e`), driver 0.43.8 with
`g923_xbox_dd_engine=Y`, Linux 7.3.11-zen1-2-zen; FH6 build 26910878 under
GE-Proton11-20. The live car reported ordinal 3823 and four cylinders.

- Workspace/all-target tests: 1,360 passed; Clippy with warnings denied and
  release helper/example builds passed before PR packaging. Regressions cover
  every tyre/channel, invalid values, event retention/expiry, held states,
  equal-strength bumps, landing priority, gaps/car changes/timestamp wrap,
  bounded output, muting, settling and frontend configuration compatibility.
- Supervised generated-packet comparisons isolated slip, water, suspension,
  impact, airborne and engine load/cylinder changes. The tester felt each
  effect, the airborne quieting/return, and the engine character changes.
  These checks establish rendering/perception, not live classification.
- Mixed FH6 drives and relaunch preserved steering FFB and textures, with
  prompt settling on pause. Dirt/grass transitions were felt promptly and
  returning to pavement felt smooth. Wet telemetry was recorded.
- Labelled breakable and wall contacts exposed missed/weak pulses. Retained
  identity, stronger-hit escalation and revised pulses passed recorded replay
  and the final full-mixture drive: multiple breakables then wall were
  responsive and stopped promptly. A clean braking control produced no thump.
- Repeated Festival Leap comparisons exposed a weak shared suspension pulse.
  A separate touchdown cue, followed by a 25% touchdown-only amplitude increase,
  was accepted in the full mixture: “Much better; settled as expected.” The
  engine at 33% was reported good and ground textures quieter in flight.
  The final run recorded one confirmed touchdown identity; USB observation
  counted 33,008 sample-window packets with zero transfer errors and no
  captured kernel queue warnings. Normal helper/config were restored.

Tested local mixture (not new defaults): master 30%, FH6 100%, engine 33%,
road 100%, slip 25%, suspension 100%, water 25%, impact 100%, airborne depth
85%, gear shift 60%; other optional layers muted. Ordinary suspension bumps
remain small; a confirmed landing has a separate stronger waveform.

Flight/collision classification remains heuristic. Tests do not establish
exact contact timing, every-object attribution, physical crash torque,
instrumented latency or calibration for other wheels/cars. Matched assist
comparisons and a new physical reconnect test were not performed.

## Offline inspection

`fh6_effects_replay` reads LOGITFCAP records and writes per-layer RMS and
landing identity/strength. It opens no socket or device:

```sh
cd userspace/logi-wheel
cargo run --release -p logi-tf-sim --example fh6_effects_replay -- capture.bin 85 > effects.csv
```

The optional final argument is airborne quieting depth (0–100, default85).
Run identical recorded packets at 0 and85 to compare contact-layer attenuation.
RMS is isolated at unit gain; it is not measured physical wheel force.
