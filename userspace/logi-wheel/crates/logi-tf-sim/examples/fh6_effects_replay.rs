// SPDX-License-Identifier: GPL-2.0-only
//! Offline FH6 packet/effect inspection. CSV only: no sockets or wheel output.
use std::error::Error;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use logi_tf_sim::effects::{EffectGains, EffectId, Mixer};
use logi_tf_sim::forza_horizon_6::{Decoder, PACKET_LEN};
use logi_tf_sim::synth::SAMPLE_RATE_HZ;
use logi_tf_sim::telemetry::Telemetry;

fn invalid(s: &str) -> io::Error { io::Error::new(io::ErrorKind::InvalidData, s) }
fn header(input: &mut impl Read) -> io::Result<()> {
    let mut h = [0; 14];
    input.read_exact(&mut h)?;
    if &h[..9] != b"LOGITFCAP" || h[9] != 1 { return Err(invalid("expected LOGITFCAP v1")); }
    let mut label = vec![0; u16::from_le_bytes(h[12..14].try_into().unwrap()) as usize];
    input.read_exact(&mut label)
}
fn record(input: &mut impl Read) -> io::Result<Option<(u64, Vec<u8>)>> {
    let mut h = [0; 12];
    if input.read(&mut h[..1])? == 0 { return Ok(None); }
    input.read_exact(&mut h[1..])?;
    let n = u32::from_le_bytes(h[8..].try_into().unwrap()) as usize;
    if n != PACKET_LEN { return Err(invalid("expected FH6's 324-byte packet")); }
    let mut p = vec![0; n];
    input.read_exact(&mut p)?;
    Ok(Some((u64::from_le_bytes(h[..8].try_into().unwrap()), p)))
}
const LAYERS: [EffectId; 7] = [
    EffectId::Engine, EffectId::GearShift, EffectId::TractionLoss,
    EffectId::RoadBumps, EffectId::Suspension, EffectId::Water, EffectId::Collision,
];
fn mixers(airborne_depth: u8) -> Vec<Mixer> {
    LAYERS.iter().map(|id| {
        let mut gains = EffectGains::default();
        for other in EffectId::ALL { gains.set(other, if other == *id { 100 } else { 0 }); }
        // Include the normal airborne contact attenuation in each isolated layer.
        gains.set(EffectId::Airborne, airborne_depth);
        Mixer::new(4, 0.35, gains)
    }).collect()
}
fn main() -> Result<(), Box<dyn Error>> {
    let usage = "usage: fh6_effects_replay CAPTURE.bin [AIRBORNE_DEPTH_PERCENT:0..100] > measurements.csv";
    let mut args = std::env::args().skip(1);
    let file = args.next().ok_or(usage)?;
    let airborne_depth = args.next().map(|s| s.parse::<u8>()).transpose()?.unwrap_or(85);
    if airborne_depth > 100 || args.next().is_some() { return Err(usage.into()); }
    let mut input = BufReader::new(File::open(file)?);
    header(&mut input)?;
    let mut csv = BufWriter::new(io::stdout().lock());
    write!(csv, "start_us,end_us,speed,slip,suspension,suspension_event,water,impact_g,airborne,cylinders,torque_nm,power_w,boost_psi,landing_sequence,landing_amount")?;
    for id in LAYERS { write!(csv, ",{}_rms", id.key())?; }
    writeln!(csv)?;
    let mut decoder = Decoder::default();
    let mut layers = mixers(airborne_depth);
    let mut prior: Option<(u64, Option<Telemetry>)> = None;
    let (mut packets, mut active, mut flight, mut impacts, mut wet) = (0u64, 0u64, 0u64, 0u64, 0u64);
    let mut out = Vec::new();
    while let Some((now, p)) = record(&mut input)? {
        packets += 1;
        if let Some((start, sample)) = prior {
            let elapsed = now.checked_sub(start).ok_or_else(|| invalid("timestamps went backwards"))?;
            if elapsed > 100_000 {
                decoder.reset();
                layers = mixers(airborne_depth);
            } else if let Some(t) = sample {
                let n = ((u128::from(now) * SAMPLE_RATE_HZ as u128 / 1_000_000)
                    - (u128::from(start) * SAMPLE_RATE_HZ as u128 / 1_000_000)) as usize;
                let v = t.vehicle.unwrap();
                write!(csv, "{start},{now},{:.6},{:.6},{:.6},{},{:.6},{:.6},{},{},{:.6},{:.6},{:.6}",
                    t.speed, t.wheel_slip, t.suspension_bump, t.suspension_event.unwrap_or(0), t.water_level, t.impact_g,
                    u8::from(t.airborne), v.cylinders.unwrap_or(0),
                    v.torque_nm.unwrap_or(0.0), v.power_w.unwrap_or(0.0), v.boost_psi.unwrap_or(0.0))?;
                let landing = t.landing_event.unwrap_or_default();
                write!(csv, ",{},{:.6}", landing.sequence, landing.amount)?;
                for mixer in &mut layers {
                    mixer.render(&t, 1.0, n, &mut out);
                    if out.iter().any(|v| !v.is_finite() || v.abs() > 1.0) {
                        return Err(invalid("nonfinite or unbounded effect output").into());
                    }
                    let rms = if n == 0 { 0.0 } else {
                        (out.iter().map(|v| f64::from(*v).powi(2)).sum::<f64>() / n as f64).sqrt()
                    };
                    write!(csv, ",{rms:.9}")?;
                }
                writeln!(csv)?;
            } else {
                layers = mixers(airborne_depth);
            }
        }
        let sample = decoder.parse(&p).map(|(_, t)| {
            active += 1;
            flight += u64::from(t.airborne);
            impacts += u64::from(t.impact_g >= 1.5);
            wet += u64::from(t.water_level > 0.0);
            t
        });
        prior = Some((now, sample));
    }
    csv.flush()?;
    eprintln!("packets={packets} active={active} inferred_flight_packets={flight} impact_envelope_packets={impacts} wet_moving_packets={wet}");
    eprintln!("RMS uses isolated unit gains, not predicted wheel force or the installed configuration. No hardware output.");
    eprintln!("Airborne ground-texture quieting depth: {airborne_depth}%.");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use logi_tf_sim::capture::{encode_header, encode_record};
    #[test]
    fn reader_rejects_truncation_bad_sizes_and_non_capture_files() {
        assert!(header(&mut &b"not a capture........"[..]).is_err());
        let h = encode_header(20782, "FH6");
        header(&mut h.as_slice()).unwrap();
        for size in [0, PACKET_LEN - 1, PACKET_LEN + 1] {
            assert!(record(&mut encode_record(0, &vec![0; size]).as_slice()).is_err());
        }
        let full = encode_record(0, &[0; PACKET_LEN]);
        for n in [1, 11, 12, full.len() - 1] { assert!(record(&mut &full[..n]).is_err()); }
        assert_eq!(record(&mut full.as_slice()).unwrap().unwrap().1.len(), PACKET_LEN);
        assert!(record(&mut &b""[..]).unwrap().is_none());
    }
}
