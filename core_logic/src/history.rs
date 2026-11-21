//! Short in-memory sensor history used for trends and screen graphs.

use crate::prelude::*;
use chrono::{DateTime, Duration, Utc};

pub const BAROMETER_WINDOW_HOURS: i64 = 3;
pub const BAROMETER_THRESHOLD_HPA: f32 = 1.0;
const MAX_SAMPLES: usize = 288;

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PressureSample {
    pub at: DateTime<Utc>,
    pub pressure_hpa: f32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BarometerTrend {
    Rising,
    Falling,
    Steady,
}

impl BarometerTrend {
    pub fn token(self) -> &'static str {
        match self {
            Self::Rising => "baro_trend_rising",
            Self::Falling => "baro_trend_falling",
            Self::Steady => "baro_trend_steady",
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct PressureHistory {
    samples: Vec<PressureSample>,
}

impl PressureHistory {
    pub fn new() -> Self {
        Self::default()
    }

    /// Adds a sample and drops entries older than `retention`.
    pub fn push(&mut self, sample: PressureSample, retention: Duration) {
        if !sample.pressure_hpa.is_finite() {
            return;
        }
        let position = self.samples.partition_point(|entry| entry.at <= sample.at);
        self.samples.insert(position, sample);
        self.samples
            .retain(|entry| entry.at + retention >= sample.at);
        if self.samples.len() > MAX_SAMPLES {
            let excess = self.samples.len() - MAX_SAMPLES;
            self.samples.drain(0..excess);
        }
    }

    pub fn latest(&self) -> Option<PressureSample> {
        self.samples.last().copied()
    }

    pub fn len(&self) -> usize {
        self.samples.len()
    }

    pub fn is_empty(&self) -> bool {
        self.samples.is_empty()
    }

    /// Возвращает все образцы давления (отсортированные по времени).
    pub fn samples(&self) -> &[PressureSample] {
        &self.samples
    }

    /// Compares the latest reading with the oldest reading inside the window.
    ///
    /// Returns `None` until the window contains at least two samples.
    pub fn trend(
        &self,
        now: DateTime<Utc>,
        window: Duration,
        threshold_hpa: f32,
    ) -> Option<BarometerTrend> {
        let latest = self.samples.iter().rev().find(|sample| sample.at <= now)?;
        let earliest = self
            .samples
            .iter()
            .find(|sample| sample.at <= now && sample.at + window >= now)?;
        if earliest.at == latest.at {
            return None;
        }
        let delta = latest.pressure_hpa - earliest.pressure_hpa;
        if delta.abs() < threshold_hpa {
            Some(BarometerTrend::Steady)
        } else if delta > 0.0 {
            Some(BarometerTrend::Rising)
        } else {
            Some(BarometerTrend::Falling)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    fn at(hour: i64) -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 5, hour.rem_euclid(24) as u32, 0, 0)
            .unwrap()
            + Duration::days(hour.div_euclid(24))
    }

    fn sample(hour: i64, pressure_hpa: f32) -> PressureSample {
        PressureSample {
            at: at(hour),
            pressure_hpa,
        }
    }

    #[test]
    fn records_latest_value_and_prunes_old_samples() {
        let mut history = PressureHistory::new();
        history.push(sample(0, 1013.0), Duration::hours(6));
        history.push(sample(1, 1012.0), Duration::hours(6));
        assert_eq!(history.latest().unwrap().pressure_hpa, 1012.0);
        assert_eq!(history.len(), 2);

        history.push(sample(9, 1010.0), Duration::hours(6));
        assert_eq!(history.len(), 1);
        assert_eq!(history.latest().unwrap().pressure_hpa, 1010.0);
    }

    #[test]
    fn trend_needs_two_samples_inside_window() {
        let mut history = PressureHistory::new();
        history.push(sample(0, 1013.0), Duration::hours(6));
        let now = at(3);
        assert_eq!(
            history.trend(now, Duration::hours(3), BAROMETER_THRESHOLD_HPA),
            None
        );

        history.push(sample(2, 1014.0), Duration::hours(6));
        assert_eq!(
            history.trend(now, Duration::hours(3), BAROMETER_THRESHOLD_HPA),
            Some(BarometerTrend::Rising)
        );
    }

    #[test]
    fn trend_uses_oldest_sample_within_window() {
        let mut history = PressureHistory::new();
        history.push(sample(0, 1000.0), Duration::hours(12));
        history.push(sample(4, 1010.0), Duration::hours(12));
        history.push(sample(5, 1014.0), Duration::hours(12));

        assert_eq!(
            history.trend(at(5), Duration::hours(3), BAROMETER_THRESHOLD_HPA),
            Some(BarometerTrend::Rising)
        );
        assert_eq!(
            history.trend(at(5), Duration::hours(6), BAROMETER_THRESHOLD_HPA),
            Some(BarometerTrend::Rising)
        );
    }

    #[test]
    fn small_changes_are_reported_as_steady() {
        let mut history = PressureHistory::new();
        history.push(sample(2, 1013.0), Duration::hours(6));
        history.push(sample(5, 1013.4), Duration::hours(6));
        assert_eq!(
            history.trend(at(5), Duration::hours(3), BAROMETER_THRESHOLD_HPA),
            Some(BarometerTrend::Steady)
        );
    }

    #[test]
    fn falling_pressure_is_detected() {
        let mut history = PressureHistory::new();
        history.push(sample(2, 1013.0), Duration::hours(6));
        history.push(sample(5, 1010.0), Duration::hours(6));
        assert_eq!(
            history.trend(at(5), Duration::hours(3), BAROMETER_THRESHOLD_HPA),
            Some(BarometerTrend::Falling)
        );
    }

    #[test]
    fn non_finite_samples_are_ignored() {
        let mut history = PressureHistory::new();
        history.push(sample(0, f32::NAN), Duration::hours(6));
        assert!(history.is_empty());
    }
}
