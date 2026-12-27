//! Frequencies scanned by the band scanner, their channel names, and the scan
//! settings that the server and the pages' own scanning (with a local port)
//! both use (port of src/server/scan_frequencies.py).

use crate::util::BAND_CHANNEL_FREQUENCIES;
use serde_json::{json, Value};
use std::collections::BTreeMap;

pub const NODE_BANDS: &str = "FEABRL"; // bands scanned (with fill-in values) using a node, as by the ArduVidRx band scanner
pub const LABEL_BANDS: &str = "RFEABL"; // bands used for channel names, in order of preference
pub const NODE_EDGE_MHZ: i32 = 37; // scan (and the graph for a band) continues this far past the lowest and highest channels
pub const C5_MIN_MHZ: u16 = 5345; // range an ESP32-C5 can tune to
pub const C5_MAX_MHZ: u16 = 5945;
pub const C5_FILL_MIN_MHZ: u16 = 3; // minimum distance of a filled-in frequency from any other one
pub const C5_FILL_CHANNEL_MHZ: u16 = 5; // minimum distance of a filled-in frequency from a channel
pub const VIEW_BANDS: &str = "LR"; // bands that may be selected on the page (either or both)
pub const SINGLE_FREQ_VIEW: &str = "freq"; // selected instead of a band to show a single frequency
pub const FILL_PASS_INTERVAL: u32 = 3; // nodes (and seats) scan the values filled in between channels only on every third pass
// ESP32-C5 module running Widscan58 firmware, in its monitor mode
pub const C5_ROTATION_HZ: u16 = 300; // limit for measurements per second sent by the module
pub const C5_READINGS: usize = 3; // measurements averaged for each result
pub const C5_MAX_OFFSET_MHZ: u16 = 22; // farthest a channel can be from the receiver's tuning
pub const C5_BLOCK_MHZ: u16 = 13; // three of these are within the 40 MHz that can be measured with one receiver tuning
pub const C5_CHANNEL_NAMES: &str = "ABCDEFGH"; // names of the frequencies measured at a time
pub const C5_FRAME_LEVELS: u8 = 6; // frame type with channel levels
// ESP32-C5 module running FPVGate firmware, in its scanner mode
pub const GATE_READINGS: usize = 20; // measurements used for each result (the median)
pub const GATE_GROUP_SIZE: usize = 8; // frequencies measured at a time
// ESP32-C5 module scanning with all of its seats (in 'race' sample mode, or if
// it has no scanner mode that can be used)
pub const C5_SEAT_WAIT_MS: u64 = 85; // time before checking for readings
pub const C5_SEAT_MAX_WAIT_MS: u64 = 1000; // time after which a seat is taken to have no reading
pub const C5_SEAT_NO_RSSI: i32 = 1;

/// Returns the (lowest, highest) frequency accepted for a single-frequency view
/// of the given source type (for a node: as on the Settings page).
pub fn single_freq_range(type_name: &str) -> (i32, i32) {
    if type_name == "esp32" {
        (C5_MIN_MHZ as i32, C5_MAX_MHZ as i32)
    } else {
        (5000, 6001)
    }
}

/// Returns {frequency: channel name} for the given bands; the first band with a
/// channel on it gives the name.
pub fn channel_frequencies(bands: &str) -> BTreeMap<u16, String> {
    let mut channels: BTreeMap<u16, String> = BTreeMap::new();
    for band in bands.chars() {
        for (name, channel, freq) in BAND_CHANNEL_FREQUENCIES {
            if name.starts_with(band) {
                channels
                    .entry(*freq)
                    .or_insert_with(|| format!("{}{}", name, channel));
            }
        }
    }
    channels
}

/// Returns the frequencies to scan with a node: the channels, with values
/// filled in where they are far apart.
pub fn node_scan_frequencies() -> Vec<u16> {
    let freqs: Vec<i32> = channel_frequencies(NODE_BANDS)
        .keys()
        .map(|f| *f as i32)
        .collect();
    let mut all = vec![freqs[0] - NODE_EDGE_MHZ];
    all.extend(freqs.iter().copied());
    all.push(freqs[freqs.len() - 1] + NODE_EDGE_MHZ);
    let mut result: Vec<u16> = Vec::new();
    for pair in all.windows(2) {
        let (freq, next_freq) = (pair[0], pair[1]);
        let gap = next_freq - freq;
        let parts = if gap > 35 {
            4
        } else if gap > 22 {
            3
        } else if gap > 9 {
            2
        } else {
            1
        };
        for part in 0..parts {
            result.push((freq + gap * part / parts) as u16);
        }
    }
    result.push(all[all.len() - 1] as u16);
    result
}

/// Returns the frequencies to scan with an ESP32-C5: those for a node, with
/// more filled in to be spaced more evenly, but none of these near a channel.
pub fn c5_scan_frequencies() -> Vec<u16> {
    let channels = channel_frequencies(NODE_BANDS);
    let freqs = node_scan_frequencies();
    let mut added: Vec<u16> = Vec::new();
    for pair in freqs.windows(2) {
        let (freq, next_freq) = (pair[0] as i32, pair[1] as i32);
        let lo = freq + C5_FILL_MIN_MHZ as i32;
        let hi = next_freq - C5_FILL_MIN_MHZ as i32;
        let mut best: Option<(i32, i32)> = None;
        for value in lo..=hi {
            if channels
                .keys()
                .all(|c| (value - *c as i32).abs() >= C5_FILL_CHANNEL_MHZ as i32)
            {
                let score = (value * 2 - freq - next_freq).abs();
                if best.map_or(true, |(best_score, _)| score < best_score) {
                    best = Some((score, value));
                }
            }
        }
        if let Some((_, value)) = best {
            added.push(value as u16);
        }
    }
    let mut all: Vec<u16> = freqs.into_iter().chain(added).collect();
    all.sort_unstable();
    all.into_iter()
        .filter(|f| *f >= C5_MIN_MHZ && *f <= C5_MAX_MHZ)
        .collect()
}

/// Returns the (lowest, highest) frequency to show for the given band.
pub fn band_range(band: &str) -> (i32, i32) {
    let freqs = channel_frequencies(band);
    let low = *freqs.keys().next().expect("band has channels") as i32;
    let high = *freqs.keys().last().unwrap() as i32;
    (low - NODE_EDGE_MHZ, high + NODE_EDGE_MHZ)
}

/// Returns the bands (that may be selected on the page) whose range includes
/// the given frequency.
pub fn view_bands(freq: u16) -> String {
    let mut out = String::new();
    for band in VIEW_BANDS.chars() {
        let (low, high) = band_range(&band.to_string());
        let f = freq as i32;
        if low <= f && f <= high {
            out.push(band);
        }
    }
    out
}

/// Returns [[frequency, channel name or None, bands whose range includes it,
/// name of a second channel with the same frequency (such as F8 for R7) or
/// None], ...] for the page.
pub fn labeled_frequencies(freqs: &[u16]) -> Vec<Value> {
    let channels = channel_frequencies(LABEL_BANDS);
    let reversed: String = LABEL_BANDS.chars().rev().collect();
    let last_channels = channel_frequencies(&reversed);
    freqs
        .iter()
        .map(|freq| {
            let name = channels.get(freq);
            let last = last_channels.get(freq);
            let alt = if name != last { last } else { None };
            json!([freq, name, view_bands(*freq), alt])
        })
        .collect()
}

/// Returns the frequencies for the page to use when scanning by itself, with a
/// node on a local port.
pub fn local_scan_frequencies() -> Value {
    json!({
        "node": labeled_frequencies(&node_scan_frequencies()),
        "esp32": labeled_frequencies(&c5_scan_frequencies()),
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_frequencies_are_sorted_with_small_gaps_and_cover_the_channels() {
        let freqs = node_scan_frequencies();
        let gaps: Vec<i32> = freqs
            .windows(2)
            .map(|p| p[1] as i32 - p[0] as i32)
            .collect();
        assert!(gaps.iter().all(|g| *g > 0), "sorted, no duplicates");
        assert!(gaps.iter().all(|g| *g <= 13), "max gap <= 13: {:?}", gaps);
        let channels = channel_frequencies(NODE_BANDS);
        for freq in channels.keys() {
            assert!(freqs.contains(freq), "{} missing", freq);
        }
    }

    #[test]
    fn labels_come_from_the_preferred_band_with_the_second_channel_where_shared() {
        assert_eq!(
            labeled_frequencies(&[5880, 5658, 5885, 5875]),
            vec![
                json!([5880, "R7", "R", "F8"]),
                json!([5658, "R1", "LR", null]),
                json!([5885, "E5", "R", null]),
                json!([5875, null, "R", null]),
            ]
        );
        let pairs: Vec<u16> = labeled_frequencies(&node_scan_frequencies())
            .iter()
            .filter(|item| !item[3].is_null())
            .map(|item| item[0].as_u64().unwrap() as u16)
            .collect();
        assert_eq!(pairs, vec![5880]);
    }

    #[test]
    fn view_bands_matches_the_python_table() {
        let got: Vec<String> = [5362u16, 5621, 5640, 5658, 5917, 5982]
            .iter()
            .map(|f| view_bands(*f))
            .collect();
        assert_eq!(got, vec!["L", "LR", "LR", "LR", "R", ""]);
    }

    #[test]
    fn c5_frequencies_cover_the_node_frequencies_in_range_and_avoid_channels() {
        let freqs = c5_scan_frequencies();
        let node_freqs: Vec<u16> = node_scan_frequencies()
            .into_iter()
            .filter(|f| (C5_MIN_MHZ..=C5_MAX_MHZ).contains(f))
            .collect();
        let channels = channel_frequencies(NODE_BANDS);

        let mut sorted = freqs.clone();
        sorted.sort_unstable();
        sorted.dedup();
        assert_eq!(freqs, sorted, "sorted and unique");
        for f in &node_freqs {
            assert!(freqs.contains(f), "node frequency {} missing", f);
        }
        for f in channels.keys() {
            assert!(freqs.contains(f), "channel {} missing", f);
        }
        for f in &freqs {
            assert!((C5_MIN_MHZ..=C5_MAX_MHZ).contains(f));
            if !node_freqs.contains(f) {
                let nearest = channels
                    .keys()
                    .map(|c| (*c as i32 - *f as i32).abs())
                    .min()
                    .unwrap();
                assert!(nearest >= C5_FILL_CHANNEL_MHZ as i32, "{} too near a channel", f);
            }
        }
    }

    #[test]
    fn local_scan_frequencies_has_node_and_esp32_lists() {
        let local = local_scan_frequencies();
        assert_eq!(local["node"].as_array().unwrap().len(), node_scan_frequencies().len());
        assert_eq!(local["esp32"].as_array().unwrap().len(), c5_scan_frequencies().len());
        // entries are [freq, name, bands, alt]
        let first = &local["node"][0];
        assert_eq!(first.as_array().unwrap().len(), 4);
        assert_eq!(first[0].as_u64().unwrap(), node_scan_frequencies()[0] as u64);
    }
}
