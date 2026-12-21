//! Platform-independent domain logic for the weather station.
//!
//! This crate deliberately does not perform network, filesystem, sensor, clock,
//! or audio-device I/O. Adapters provide inputs and persist returned data.

#![cfg_attr(not(feature = "std"), no_std)]

extern crate alloc;

use crate::prelude::*;
use alloc::collections::BTreeMap;
use chrono::{DateTime, Datelike, Duration, NaiveDate, Utc};
use serde::{Deserialize, Serialize};

pub(crate) mod prelude {
    pub(crate) use alloc::borrow::ToOwned;
    pub(crate) use alloc::format;
    pub(crate) use alloc::string::{String, ToString};
    pub(crate) use alloc::vec;
    pub(crate) use alloc::vec::Vec;
}

mod math;

pub mod config;
pub mod flash_format;
pub mod geocoding;
pub mod history;
mod holiday_data;
pub mod holidays;
pub mod insights;
pub mod noaa_swpc;
pub mod open_meteo;
pub mod report;
pub mod screen;
pub mod speech;
pub mod ui_model;
pub mod voice;

pub const FORECAST_DAYS: usize = 7;
/// После этого возраста прогноз помечается устаревшим (amber-индикатор).
pub const FORECAST_STALE_AFTER_SECS: i64 = 4 * 60 * 60;
/// После этого возраста прогноз скрывается со всех экранов.
pub const FORECAST_EXPIRE_AFTER_SECS: i64 = 12 * 60 * 60;
pub const HOLIDAY_FIRST_YEAR: i32 = 2026;
pub const HOLIDAY_LAST_YEAR: i32 = 2099;

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct OutdoorReading {
    pub temperature_c: f32,
    pub sampled_at: DateTime<Utc>,
}

/// Current outdoor temperature taken from the active hourly forecast slot.
///
/// Used when the wired DS18B20 probe is still indoors
/// (`StationConfig::outdoor_sensor_installed == false`).
pub fn outdoor_from_forecast(
    forecast: Option<&ForecastSnapshot>,
    now: DateTime<Utc>,
) -> Option<OutdoorReading> {
    let hour = forecast?.current_hour(now)?;
    let temperature_c = hour.temperature_c?;
    if !temperature_c.is_finite() || !(-55.0..=125.0).contains(&temperature_c) {
        return None;
    }
    Some(OutdoorReading {
        temperature_c,
        sampled_at: hour.at,
    })
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct IndoorReading {
    pub temperature_c: f32,
    pub relative_humidity_pct: f32,
    pub pressure_hpa: f32,
    pub sampled_at: DateTime<Utc>,
}

impl OutdoorReading {
    pub fn validate(&self) -> Result<(), ValidationError> {
        finite_in_range("outdoor temperature", self.temperature_c, -55.0, 125.0)
    }
}

impl IndoorReading {
    pub fn validate(&self) -> Result<(), ValidationError> {
        finite_in_range("indoor temperature", self.temperature_c, -40.0, 85.0)?;
        finite_in_range("indoor humidity", self.relative_humidity_pct, 0.0, 100.0)?;
        // BMP280 operating range is approximately 300–1100 hPa.
        finite_in_range("indoor pressure", self.pressure_hpa, 300.0, 1100.0)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HourlyForecast {
    pub at: DateTime<Utc>,
    pub temperature_c: Option<f32>,
    pub relative_humidity_pct: Option<f32>,
    pub apparent_temperature_c: Option<f32>,
    pub precipitation_mm: Option<f32>,
    pub precipitation_probability_pct: Option<f32>,
    pub snowfall_cm: Option<f32>,
    pub weather_code: Option<u8>,
    pub wind_speed_kmh: Option<f32>,
    pub wind_gusts_kmh: Option<f32>,
    pub pressure_msl_hpa: Option<f32>,
    pub soil_temperature_0cm_c: Option<f32>,
    pub soil_moisture_0_1cm: Option<f32>,
    pub snow_depth_cm: Option<f32>,
    pub visibility_m: Option<f32>,
    pub uv_index: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DailyForecast {
    pub date: NaiveDate,
    pub weather_code: Option<u8>,
    pub temperature_min_c: Option<f32>,
    pub temperature_max_c: Option<f32>,
    pub precipitation_sum_mm: Option<f32>,
    pub precipitation_probability_max_pct: Option<f32>,
    pub snowfall_sum_cm: Option<f32>,
    pub sunrise: Option<DateTime<Utc>>,
    pub sunset: Option<DateTime<Utc>>,
    pub uv_index_max: Option<f32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ForecastSnapshot {
    pub schema_version: u16,
    pub fetched_at: DateTime<Utc>,
    pub valid_from: DateTime<Utc>,
    pub valid_until: DateTime<Utc>,
    pub latitude: f64,
    pub longitude: f64,
    pub timezone: String,
    pub source: String,
    /// Latest planetary K-index from NOAA SWPC, when available.
    #[serde(default)]
    pub kp_index: Option<f32>,
    pub hourly: Vec<HourlyForecast>,
    pub daily: Vec<DailyForecast>,
}

impl ForecastSnapshot {
    pub fn validate(&self) -> Result<(), ValidationError> {
        if self.schema_version != 1 {
            return Err(ValidationError::UnsupportedSchema(self.schema_version));
        }
        finite_in_range("latitude", self.latitude as f32, -90.0, 90.0)?;
        finite_in_range("longitude", self.longitude as f32, -180.0, 180.0)?;
        if self.timezone.trim().is_empty() || self.source.trim().is_empty() {
            return Err(ValidationError::MissingMetadata);
        }
        if self.valid_until <= self.valid_from {
            return Err(ValidationError::InvalidForecastInterval);
        }
        validate_optional("kp index", self.kp_index, 0.0, 9.0)?;
        if self.daily.is_empty() || self.daily.len() > FORECAST_DAYS {
            return Err(ValidationError::InvalidDailyForecastLength(
                self.daily.len(),
            ));
        }
        if self.hourly.is_empty() {
            return Err(ValidationError::MissingHourlyForecast);
        }
        if self
            .hourly
            .iter()
            .any(|hour| hour.at < self.valid_from || hour.at >= self.valid_until)
        {
            return Err(ValidationError::HourlyOutsideForecastInterval);
        }
        for hour in &self.hourly {
            validate_optional("forecast temperature", hour.temperature_c, -100.0, 70.0)?;
            validate_optional("forecast humidity", hour.relative_humidity_pct, 0.0, 100.0)?;
            validate_optional(
                "apparent temperature",
                hour.apparent_temperature_c,
                -120.0,
                100.0,
            )?;
            validate_optional("precipitation", hour.precipitation_mm, 0.0, 2000.0)?;
            validate_optional(
                "precipitation probability",
                hour.precipitation_probability_pct,
                0.0,
                100.0,
            )?;
            validate_optional("snowfall", hour.snowfall_cm, 0.0, 1000.0)?;
            validate_optional("wind speed", hour.wind_speed_kmh, 0.0, 500.0)?;
            validate_optional("wind gusts", hour.wind_gusts_kmh, 0.0, 500.0)?;
            validate_optional("sea-level pressure", hour.pressure_msl_hpa, 800.0, 1200.0)?;
            validate_optional(
                "soil temperature",
                hour.soil_temperature_0cm_c,
                -100.0,
                100.0,
            )?;
            validate_optional("soil moisture", hour.soil_moisture_0_1cm, 0.0, 1.0)?;
            validate_optional("snow depth", hour.snow_depth_cm, 0.0, 1000.0)?;
            validate_optional("visibility", hour.visibility_m, 0.0, 100_000.0)?;
            validate_optional("uv index", hour.uv_index, 0.0, 25.0)?;
        }
        Ok(())
    }

    /// Активный часовой слот: строго `at <= now < at + 1 час`.
    pub fn current_hour(&self, now: DateTime<Utc>) -> Option<&HourlyForecast> {
        self.hourly
            .iter()
            .find(|hour| hour.at <= now && now < hour.at + Duration::hours(1))
    }

    pub fn freshness(&self, now: DateTime<Utc>, max_age: Duration) -> ForecastFreshness {
        self.freshness_with_expiry(now, max_age, Duration::seconds(FORECAST_EXPIRE_AFTER_SECS))
    }

    pub fn freshness_with_expiry(
        &self,
        now: DateTime<Utc>,
        max_age: Duration,
        expire_after: Duration,
    ) -> ForecastFreshness {
        if self.fetched_at > now {
            return ForecastFreshness::ClockSkew;
        }
        let age = now - self.fetched_at;
        if age > expire_after {
            ForecastFreshness::Expired { age }
        } else if now < self.valid_from || now >= self.valid_until {
            ForecastFreshness::OutsideValidity { age }
        } else if age <= max_age {
            ForecastFreshness::Fresh { age }
        } else {
            ForecastFreshness::Stale { age }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub enum ForecastFreshness {
    Fresh { age: Duration },
    Stale { age: Duration },
    OutsideValidity { age: Duration },
    Expired { age: Duration },
    ClockSkew,
    Missing,
}

impl ForecastFreshness {
    pub fn usable_offline(self) -> bool {
        matches!(self, Self::Fresh { .. } | Self::Stale { .. })
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct HolidayEvent {
    pub title: String,
    pub token: String,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct HolidayCalendar {
    pub fixed: BTreeMap<String, Vec<HolidayEvent>>,
    pub floating_by_year: BTreeMap<String, BTreeMap<String, Vec<HolidayEvent>>>,
}

impl HolidayCalendar {
    pub fn events_on_date(&self, date: NaiveDate) -> Vec<&HolidayEvent> {
        let key = date.format("%m-%d").to_string();
        let mut events = Vec::new();
        if let Some(fixed) = self.fixed.get(&key) {
            events.extend(fixed.iter());
        }
        if let Some(floating) = self
            .floating_by_year
            .get(&date.year().to_string())
            .and_then(|days| days.get(&key))
        {
            events.extend(floating.iter());
        }
        events
    }

    pub fn validate(&self) -> Result<(), ValidationError> {
        for (date, events) in &self.fixed {
            validate_calendar_key(date)?;
            validate_events(events)?;
        }
        for (year, days) in &self.floating_by_year {
            let year_num = year
                .parse::<i32>()
                .map_err(|_| ValidationError::InvalidCalendarYear(year.clone()))?;
            if !(HOLIDAY_FIRST_YEAR..=HOLIDAY_LAST_YEAR).contains(&year_num) {
                return Err(ValidationError::CalendarYearOutOfRange(year_num));
            }
            for (date, events) in days {
                validate_calendar_key(date)?;
                validate_events(events)?;
            }
        }
        Ok(())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub enum StationMode {
    Online,
    Offline,
    OfflineNoForecast,
}

pub fn station_mode(connected: bool, freshness: ForecastFreshness) -> StationMode {
    if connected {
        StationMode::Online
    } else if freshness.usable_offline() {
        StationMode::Offline
    } else {
        StationMode::OfflineNoForecast
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ValidationError {
    OutOfRange { field: &'static str },
    UnsupportedSchema(u16),
    MissingMetadata,
    InvalidForecastInterval,
    InvalidDailyForecastLength(usize),
    MissingHourlyForecast,
    HourlyOutsideForecastInterval,
    InvalidCalendarDate(String),
    InvalidCalendarYear(String),
    CalendarYearOutOfRange(i32),
    EmptyHolidayTitle,
    EmptyHolidayToken,
}

impl core::fmt::Display for ValidationError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::OutOfRange { field } => write!(f, "{field} is outside the accepted range"),
            Self::UnsupportedSchema(version) => {
                write!(f, "unsupported forecast schema version {version}")
            }
            Self::MissingMetadata => f.write_str("forecast metadata is missing"),
            Self::InvalidForecastInterval => f.write_str("forecast validity interval is invalid"),
            Self::InvalidDailyForecastLength(length) => {
                write!(f, "daily forecast has {length} days")
            }
            Self::MissingHourlyForecast => f.write_str("hourly forecast is empty"),
            Self::HourlyOutsideForecastInterval => {
                f.write_str("hourly forecast falls outside the validity interval")
            }
            Self::InvalidCalendarDate(date) => write!(f, "invalid calendar date {date}"),
            Self::InvalidCalendarYear(year) => write!(f, "invalid calendar year {year}"),
            Self::CalendarYearOutOfRange(year) => {
                write!(f, "calendar year {year} is outside the generated range")
            }
            Self::EmptyHolidayTitle => f.write_str("holiday title is empty"),
            Self::EmptyHolidayToken => f.write_str("holiday token is empty"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ValidationError {}

fn finite_in_range(
    field: &'static str,
    value: f32,
    min: f32,
    max: f32,
) -> Result<(), ValidationError> {
    if value.is_finite() && (min..=max).contains(&value) {
        Ok(())
    } else {
        Err(ValidationError::OutOfRange { field })
    }
}

fn validate_optional(
    field: &'static str,
    value: Option<f32>,
    min: f32,
    max: f32,
) -> Result<(), ValidationError> {
    if let Some(value) = value {
        finite_in_range(field, value, min, max)?;
    }
    Ok(())
}

fn validate_calendar_key(key: &str) -> Result<(), ValidationError> {
    let parsed = NaiveDate::parse_from_str(&format!("2000-{key}"), "%Y-%m-%d")
        .map_err(|_| ValidationError::InvalidCalendarDate(key.to_owned()))?;
    if parsed.format("%m-%d").to_string() != key {
        return Err(ValidationError::InvalidCalendarDate(key.to_owned()));
    }
    Ok(())
}

fn validate_events(events: &[HolidayEvent]) -> Result<(), ValidationError> {
    for event in events {
        if event.title.trim().is_empty() {
            return Err(ValidationError::EmptyHolidayTitle);
        }
        if event.token.trim().is_empty() {
            return Err(ValidationError::EmptyHolidayToken);
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn outdoor_from_forecast_uses_only_the_active_hour() {
        let now = "2026-01-01T10:40:00Z".parse().unwrap();
        let mut forecast = sample_forecast(now);
        assert!(outdoor_from_forecast(Some(&forecast), now).is_none());
        let active = now - Duration::minutes(40);
        forecast.hourly[0].at = active;
        let reading = outdoor_from_forecast(Some(&forecast), now).unwrap();
        assert_eq!(reading.sampled_at, active);
        assert_eq!(reading.temperature_c, -10.0);
    }

    #[test]
    fn forecast_expires_after_twelve_hours() {
        let fetched = "2026-01-01T00:00:00Z".parse().unwrap();
        let forecast = sample_forecast(fetched);
        let stale = forecast.freshness(fetched + Duration::hours(8), Duration::hours(4));
        assert!(matches!(stale, ForecastFreshness::Stale { .. }));
        assert!(stale.usable_offline());
        let expired = forecast.freshness(fetched + Duration::hours(13), Duration::hours(4));
        assert!(matches!(expired, ForecastFreshness::Expired { .. }));
        assert!(!expired.usable_offline());
    }

    #[test]
    fn outdoor_from_forecast_returns_none_without_data() {
        assert!(outdoor_from_forecast(None, Utc::now()).is_none());
    }

    fn sample_forecast(fetched_at: DateTime<Utc>) -> ForecastSnapshot {
        let valid_from = "2026-01-01T00:00:00Z".parse().unwrap();
        ForecastSnapshot {
            kp_index: None,
            schema_version: 1,
            fetched_at,
            valid_from,
            valid_until: valid_from + Duration::days(3),
            latitude: 58.0105,
            longitude: 56.2502,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "open-meteo".to_owned(),
            hourly: vec![HourlyForecast {
                at: valid_from,
                temperature_c: Some(-10.0),
                relative_humidity_pct: Some(80.0),
                apparent_temperature_c: None,
                precipitation_mm: Some(0.0),
                precipitation_probability_pct: Some(0.0),
                snowfall_cm: Some(0.0),
                weather_code: Some(0),
                wind_speed_kmh: Some(5.0),
                wind_gusts_kmh: Some(9.0),
                pressure_msl_hpa: Some(1013.0),
                soil_temperature_0cm_c: None,
                soil_moisture_0_1cm: None,
                snow_depth_cm: None,
                visibility_m: None,
                uv_index: None,
            }],
            daily: (0..3)
                .map(|offset| DailyForecast {
                    date: NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + Duration::days(offset),
                    weather_code: Some(0),
                    temperature_min_c: Some(-12.0),
                    temperature_max_c: Some(-5.0),
                    precipitation_sum_mm: Some(0.0),
                    precipitation_probability_max_pct: Some(10.0),
                    snowfall_sum_cm: Some(0.0),
                    sunrise: None,
                    sunset: None,
                    uv_index_max: None,
                })
                .collect(),
        }
    }

    #[test]
    fn valid_three_day_forecast_passes_validation() {
        let now = "2026-01-01T00:00:00Z".parse().unwrap();
        let forecast = sample_forecast(now);
        assert_eq!(forecast.validate(), Ok(()));
        assert!(forecast.daily.len() <= FORECAST_DAYS);
    }

    #[test]
    fn invalid_sensor_values_are_rejected() {
        let now = "2026-01-01T00:00:00Z".parse().unwrap();
        let indoor = IndoorReading {
            temperature_c: 21.0,
            relative_humidity_pct: 101.0,
            pressure_hpa: 1000.0,
            sampled_at: now,
        };
        assert_eq!(
            indoor.validate(),
            Err(ValidationError::OutOfRange {
                field: "indoor humidity"
            })
        );
    }

    #[test]
    fn station_mode_all_combinations() {
        // Online whenever connected, regardless of freshness.
        let fresh = ForecastFreshness::Fresh {
            age: Duration::minutes(5),
        };
        assert_eq!(
            station_mode(true, fresh),
            StationMode::Online,
            "connected + fresh => Online"
        );
        assert_eq!(
            station_mode(
                true,
                ForecastFreshness::Stale {
                    age: Duration::hours(4),
                }
            ),
            StationMode::Online,
            "connected + stale => Online (connectivity matters, not freshness)"
        );
        assert_eq!(
            station_mode(
                true,
                ForecastFreshness::OutsideValidity {
                    age: Duration::hours(24),
                }
            ),
            StationMode::Online,
            "connected + outside validity => Online"
        );
        assert_eq!(
            station_mode(false, fresh),
            StationMode::Offline,
            "not connected + fresh => Offline"
        );

        // Stale/OutsideValidity with cached data => Offline when not connected.
        let stale = ForecastFreshness::Stale {
            age: Duration::hours(4),
        };
        assert_eq!(
            station_mode(false, stale),
            StationMode::Offline,
            "not connected + stale => Offline"
        );

        // Нет прогноза, но связь есть → Online.
        assert_eq!(
            station_mode(true, ForecastFreshness::Missing),
            StationMode::Online,
            "connected + missing => Online (связь есть)"
        );
        // Нет связи и нет прогноза → OfflineNoForecast.
        assert_eq!(
            station_mode(false, ForecastFreshness::Missing),
            StationMode::OfflineNoForecast,
            "not connected + missing => OfflineNoForecast"
        );
    }

    #[test]
    fn forecast_past_max_age_is_retained_but_marked_stale() {
        let fetched = "2026-01-01T00:00:00Z".parse().unwrap();
        let forecast = sample_forecast(fetched);
        let freshness = forecast.freshness(fetched + Duration::hours(8), Duration::hours(6));
        assert!(matches!(freshness, ForecastFreshness::Stale { .. }));
        assert!(freshness.usable_offline());
    }

    #[test]
    fn holiday_lookup_combines_fixed_and_year_specific_events() {
        let date = NaiveDate::from_ymd_opt(2028, 1, 1).unwrap();
        let calendar = HolidayCalendar {
            fixed: BTreeMap::from([(
                "01-01".to_owned(),
                vec![HolidayEvent {
                    title: "Новый год".to_owned(),
                    token: "hol_new_year".to_owned(),
                }],
            )]),
            floating_by_year: BTreeMap::from([(
                "2028".to_owned(),
                BTreeMap::from([(
                    "01-01".to_owned(),
                    vec![HolidayEvent {
                        title: "Событие".to_owned(),
                        token: "hol_event".to_owned(),
                    }],
                )]),
            )]),
        };
        assert_eq!(calendar.events_on_date(date).len(), 2);
        assert_eq!(calendar.validate(), Ok(()));
    }

    #[test]
    fn holiday_calendar_rejects_years_outside_generated_range() {
        let calendar = HolidayCalendar {
            floating_by_year: BTreeMap::from([("2100".to_owned(), BTreeMap::new())]),
            ..HolidayCalendar::default()
        };
        assert_eq!(
            calendar.validate(),
            Err(ValidationError::CalendarYearOutOfRange(2100))
        );
    }

    #[test]
    fn cache_serialization_round_trips() {
        let fetched = "2026-01-01T00:00:00Z".parse().unwrap();
        let forecast = sample_forecast(fetched);
        let encoded = serde_json::to_string(&forecast).unwrap();
        let decoded: ForecastSnapshot = serde_json::from_str(&encoded).unwrap();
        assert_eq!(decoded, forecast);
        decoded.validate().unwrap();
    }
}
