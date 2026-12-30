// SPDX-License-Identifier: GPL-2.0-only
#![no_main]
use libfuzzer_sys::fuzz_target;
// Forza Horizon 6 Data Out UDP telemetry.
fuzz_target!(|data: &[u8]| {
    let _ = logi_tf_sim::forza_horizon_6::parse(data);
    let mut decoder = logi_tf_sim::forza_horizon_6::Decoder::default();
    for packet in data.chunks(324) {
        let _ = decoder.parse(packet);
    }
});
