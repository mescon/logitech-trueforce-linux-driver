// SPDX-License-Identifier: GPL-2.0-only
//! Offline A/B comparison of FH6 surface decoding and the real RoadBumps
//! effect. Reads LOGITFCAP v1; writes CSV to stdout, a summary to stderr.
//! No sockets, device access, output streaming, or wall-clock waits.
use std::error::Error;
use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};

use logi_tf_sim::effects::{Effect, RoadBumps};
use logi_tf_sim::forza_horizon_6::{parse, PACKET_LEN};
use logi_tf_sim::synth::SAMPLE_RATE_HZ;
use logi_tf_sim::telemetry::Telemetry;

fn invalid(message: &str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, message)
}

fn header(input: &mut impl Read) -> io::Result<()> {
    let mut h = [0u8; 14];
    input.read_exact(&mut h)?;
    if &h[..9] != b"LOGITFCAP" || h[9] != 1 {
        return Err(invalid("expected LOGITFCAP version 1"));
    }
    let len = u16::from_le_bytes(h[12..14].try_into().unwrap()) as usize;
    let mut label = vec![0; len];
    input.read_exact(&mut label)
}

fn record(input: &mut impl Read) -> io::Result<Option<(u64, Vec<u8>)>> {
    let mut h = [0u8; 12];
    if input.read(&mut h[..1])? == 0 {
        return Ok(None);
    }
    input.read_exact(&mut h[1..])?;
    let timestamp = u64::from_le_bytes(h[..8].try_into().unwrap());
    let len = u32::from_le_bytes(h[8..].try_into().unwrap()) as usize;
    if len > 65535 {
        return Err(invalid("invalid UDP record length"));
    }
    let mut payload = vec![0; len];
    input.read_exact(&mut payload)?;
    Ok(Some((timestamp, payload)))
}

#[derive(Default)]
struct Energy {
    squares: f64,
    samples: u64,
    peak: f32,
}

impl Energy {
    fn add(&mut self, out: &[f32]) -> f64 {
        let mut squares = 0.0;
        for &v in out {
            squares += f64::from(v).powi(2);
            self.peak = self.peak.max(v.abs());
        }
        self.squares += squares;
        self.samples += out.len() as u64;
        if out.is_empty() { 0.0 } else { (squares / out.len() as f64).sqrt() }
    }

    fn rms(&self) -> f64 {
        if self.samples == 0 { 0.0 } else { (self.squares / self.samples as f64).sqrt() }
    }
}

fn main() -> Result<(), Box<dyn Error>> {
    let args: Vec<_> = std::env::args().collect();
    if args.len() != 2 {
        return Err("usage: fh6_surface_replay CAPTURE.bin > samples.csv".into());
    }
    let mut input = BufReader::new(File::open(&args[1])?);
    header(&mut input)?;
    let mut csv = BufWriter::new(io::stdout().lock());
    writeln!(csv, "start_us,end_us,speed_mps,strip,legacy_roughness,revised_roughness,legacy_rms,revised_rms")?;
    let (mut legacy, mut revised) = (RoadBumps::new(), RoadBumps::new());
    let (mut old_energy, mut new_energy) = (Energy::default(), Energy::default());
    let mut previous: Option<(u64, Option<(Telemetry, bool)>)> = None;
    let (mut packets, mut active, mut moving, mut suppressed) = (0, 0, 0, 0);
    let mut gaps = 0;
    while let Some((timestamp, payload)) = record(&mut input)? {
        // Render the previously observed sample until this packet's arrival.
        // Sub-ms fractions are retained by subtracting absolute sample indices.
        // Gaps >100 ms reset both effects instead of fabricating missing data.
        // This isolates the decoder/effect, not the daemon or USB timing path.
        if let Some((start, prior)) = previous {
            let elapsed = timestamp.checked_sub(start).ok_or_else(|| invalid("timestamps went backwards"))?;
            if elapsed > 100_000 {
                gaps += 1;
                legacy = RoadBumps::new();
                revised = RoadBumps::new();
            } else if let Some((tel, strip)) = prior {
                let rate = SAMPLE_RATE_HZ as u64;
                let n = ((u128::from(timestamp) * u128::from(rate) / 1_000_000)
                    - (u128::from(start) * u128::from(rate) / 1_000_000)) as usize;
                let mut old_tel = tel;
                if !strip { old_tel.surface_roughness = 0.0; }
                let mut old_out = vec![0.0; n];
                let mut new_out = vec![0.0; n];
                let ms = elapsed as f32 / 1000.0;
                legacy.update(&old_tel, ms);
                revised.update(&tel, ms);
                legacy.render(&mut old_out, 1.0);
                revised.render(&mut new_out, 1.0);
                let old_rms = old_energy.add(&old_out);
                let new_rms = new_energy.add(&new_out);
                writeln!(csv, "{start},{timestamp},{:.6},{},{:.6},{:.6},{old_rms:.9},{new_rms:.9}",
                    tel.speed, u8::from(strip), old_tel.surface_roughness, tel.surface_roughness)?;
            } else {
                legacy = RoadBumps::new();
                revised = RoadBumps::new();
            }
        }
        packets += 1;
        if payload.len() != PACKET_LEN {
            return Err(invalid("expected exclusively 324-byte FH6 packets").into());
        }
        let sample = parse(&payload).map(|(_, tel)| {
            active += 1;
            let strip = [116, 120, 124, 128].into_iter().any(|o|
                i32::from_le_bytes(payload[o..o + 4].try_into().unwrap()) == 1);
            if tel.speed.abs() > 1.0 {
                moving += 1;
                if !strip && tel.surface_roughness > 0.0 { suppressed += 1; }
            }
            (tel, strip)
        });
        previous = Some((timestamp, sample));
    }
    csv.flush()?;
    eprintln!("packets={packets} active={active} moving_above_1mps={moving} moving_suppressed_by_strip_gate={suppressed} gaps_over_100ms={gaps}");
    eprintln!("road_only_unit_gain: samples={} legacy_rms={:.9} revised_rms={:.9} legacy_peak={:.9} revised_peak={:.9}",
        new_energy.samples, old_energy.rms(), new_energy.rms(), old_energy.peak, new_energy.peak);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use logi_tf_sim::capture::{encode_header, encode_record};

    #[test]
    fn capture_reader_distinguishes_eof_from_truncated_records() {
        let mut bytes = encode_header(20782, "surface");
        bytes.extend(encode_record(5000, &[0; PACKET_LEN]));
        let mut input = bytes.as_slice();
        header(&mut input).unwrap();
        assert_eq!(record(&mut input).unwrap().unwrap(), (5000, vec![0; PACKET_LEN]));
        assert!(record(&mut input).unwrap().is_none());
        for len in [1, 11, 12, 12 + PACKET_LEN - 1] {
            let truncated = encode_record(5000, &[0; PACKET_LEN]);
            assert!(record(&mut &truncated[..len]).is_err());
        }
    }
}
