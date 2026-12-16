//! Parsing of NOAA SWPC planetary K-index feeds.
//!
//! The compact `noaa-planetary-k-index.json` product is a small JSON document
//! (a few kilobytes). It has historically been published as an array of arrays
//! with a header row (`["time_tag","Kp",...]`); the current endpoint may also
//! return an array of objects (`{"Kp": 2.33, ...}`). Both layouts are accepted,
//! and the latest row is used.

use crate::prelude::*;
use serde::Deserialize;

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Cell {
    Text(String),
    Number(f64),
}

#[derive(Debug, Deserialize)]
struct ObjectRow {
    #[serde(rename = "Kp", default)]
    kp: Option<Cell>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum Feed {
    Rows(Vec<Vec<Option<Cell>>>),
    Objects(Vec<ObjectRow>),
}

/// Parses the latest planetary Kp value from a NOAA SWPC JSON response.
///
/// Returns `None` for empty, malformed or out-of-range payloads.
pub fn parse_planetary_k_index(payload: &[u8]) -> Option<f32> {
    let feed: Feed = serde_json::from_slice(payload).ok()?;
    match feed {
        Feed::Rows(rows) => {
            if rows.len() < 2 {
                return None;
            }
            let header = rows.first()?;
            let kp_col =
                header
                    .iter()
                    .enumerate()
                    .find_map(|(index, cell)| match cell.as_ref()? {
                        Cell::Text(name) if name.trim().eq_ignore_ascii_case("Kp") => Some(index),
                        _ => None,
                    })?;
            let latest = rows.last()?;
            parse_kp_cell(latest.get(kp_col).and_then(Option::as_ref)?)
        }
        Feed::Objects(rows) => {
            let latest = rows.last()?;
            parse_kp_cell(latest.kp.as_ref()?)
        }
    }
}

/// Alias with a shorter name for callers that already know the NOAA product.
pub fn parse_noaa_kp(payload: &[u8]) -> Option<f32> {
    parse_planetary_k_index(payload)
}

fn parse_kp_cell(cell: &Cell) -> Option<f32> {
    let value = match cell {
        Cell::Number(value) => *value as f32,
        Cell::Text(text) => text.trim().parse::<f32>().ok()?,
    };
    normalize_kp(value)
}

fn normalize_kp(value: f32) -> Option<f32> {
    (value.is_finite() && (0.0..=9.0).contains(&value)).then_some(value)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_array_of_arrays_with_header() {
        let payload = br#"[
            ["time_tag","Kp","a_running","station_count"],
            ["2026-12-16 09:00:00.000","2.67","12","8"],
            ["2026-12-16 12:00:00.000","2.33","9","8"]
        ]"#;
        assert_eq!(parse_planetary_k_index(payload), Some(2.33));
    }

    #[test]
    fn parses_current_object_feed() {
        let payload = br#"[
            {"time_tag":"2026-12-16T06:00:00","Kp":2.00,"a_running":7,"station_count":8},
            {"time_tag":"2026-12-16T09:00:00","Kp":2.33,"a_running":9,"station_count":8}
        ]"#;
        assert_eq!(parse_noaa_kp(payload), Some(2.33));
    }

    #[test]
    fn rejects_empty_and_invalid_payloads() {
        assert_eq!(parse_planetary_k_index(b"[]"), None);
        assert_eq!(
            parse_planetary_k_index(br#"[["time_tag","Kp","a_running","station_count"]]"#),
            None
        );
        assert_eq!(parse_planetary_k_index(b"not json"), None);
        assert_eq!(
            parse_planetary_k_index(
                br#"[
                    ["time_tag","Kp","a_running","station_count"],
                    ["2026-12-16 12:00:00.000","bad","9","8"]
                ]"#
            ),
            None
        );
        assert_eq!(
            parse_planetary_k_index(
                br#"[
                    ["time_tag","Kp","a_running","station_count"],
                    ["2026-12-16 12:00:00.000","12.0","9","8"]
                ]"#
            ),
            None
        );
        assert_eq!(
            parse_planetary_k_index(br#"[{"time_tag":"x","Kp":null}]"#),
            None
        );
    }
}
