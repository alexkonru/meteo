//! Parsing of Open-Meteo forecast responses into the internal snapshot model.
//!
//! Requests are expected to use `timeformat=unixtime`; the payload is parsed
//! without performing any network I/O.

use crate::prelude::*;
use crate::{DailyForecast, ForecastSnapshot, HourlyForecast, ValidationError};
use chrono::{DateTime, Duration, Utc};
use core::fmt;
use serde::Deserialize;

const SECONDS_PER_HOUR: i64 = 3_600;

#[derive(Debug)]
pub enum ForecastParseError {
    Json(serde_json::Error),
    InvalidTimestamp(i64),
    LengthMismatch {
        field: &'static str,
        expected: usize,
        actual: usize,
    },
    WeatherCodeOutOfRange(i64),
    Validation(ValidationError),
}

impl fmt::Display for ForecastParseError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Json(error) => write!(f, "invalid forecast JSON: {error}"),
            Self::InvalidTimestamp(value) => write!(f, "invalid unix timestamp {value}"),
            Self::LengthMismatch {
                field,
                expected,
                actual,
            } => {
                write!(f, "{field} has {actual} values, expected {expected}")
            }
            Self::WeatherCodeOutOfRange(value) => write!(f, "weather code {value} is out of range"),
            Self::Validation(error) => write!(f, "forecast failed validation: {error:?}"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ForecastParseError {}

impl From<serde_json::Error> for ForecastParseError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

impl From<ValidationError> for ForecastParseError {
    fn from(value: ValidationError) -> Self {
        Self::Validation(value)
    }
}

#[derive(Debug, Deserialize)]
struct RawResponse {
    latitude: f64,
    longitude: f64,
    #[serde(default)]
    utc_offset_seconds: i64,
    #[serde(default)]
    timezone: String,
    hourly: RawHourly,
    daily: RawDaily,
}

#[derive(Debug, Deserialize)]
struct RawHourly {
    time: Vec<i64>,
    #[serde(default)]
    temperature_2m: Vec<Option<f32>>,
    #[serde(default)]
    relative_humidity_2m: Vec<Option<f32>>,
    #[serde(default)]
    apparent_temperature: Vec<Option<f32>>,
    #[serde(default)]
    precipitation: Vec<Option<f32>>,
    #[serde(default)]
    precipitation_probability: Vec<Option<f32>>,
    #[serde(default)]
    snowfall: Vec<Option<f32>>,
    #[serde(default)]
    weather_code: Vec<Option<i64>>,
    #[serde(default)]
    wind_speed_10m: Vec<Option<f32>>,
    #[serde(default)]
    wind_gusts_10m: Vec<Option<f32>>,
    #[serde(default)]
    pressure_msl: Vec<Option<f32>>,
    #[serde(default)]
    soil_temperature_0cm: Vec<Option<f32>>,
    #[serde(default)]
    soil_moisture_0_to_1cm: Vec<Option<f32>>,
    #[serde(default)]
    snow_depth: Vec<Option<f32>>,
    #[serde(default)]
    visibility: Vec<Option<f32>>,
    #[serde(default)]
    uv_index: Vec<Option<f32>>,
}

#[derive(Debug, Deserialize)]
struct RawDaily {
    time: Vec<i64>,
    #[serde(default)]
    weather_code: Vec<Option<i64>>,
    #[serde(default)]
    temperature_2m_min: Vec<Option<f32>>,
    #[serde(default)]
    temperature_2m_max: Vec<Option<f32>>,
    #[serde(default)]
    precipitation_sum: Vec<Option<f32>>,
    #[serde(default)]
    precipitation_probability_max: Vec<Option<f32>>,
    #[serde(default)]
    snowfall_sum: Vec<Option<f32>>,
    #[serde(default)]
    sunrise: Vec<Option<i64>>,
    #[serde(default)]
    sunset: Vec<Option<i64>>,
    #[serde(default)]
    uv_index_max: Vec<Option<f32>>,
}

/// Parses a `timeformat=unixtime` Open-Meteo response.
pub fn parse_forecast(
    payload: &[u8],
    fetched_at: DateTime<Utc>,
    source: impl Into<String>,
) -> Result<ForecastSnapshot, ForecastParseError> {
    let raw: RawResponse = serde_json::from_slice(payload)?;
    let hourly = convert_hourly(&raw.hourly)?;
    let mut daily = convert_daily(&raw.daily, raw.utc_offset_seconds)?;
    if daily.len() > crate::FORECAST_DAYS {
        daily.drain(0..daily.len() - crate::FORECAST_DAYS); // прошедшие сутки идут первыми — отрезаем спереди
    }

    let valid_from =
        hourly
            .first()
            .map(|hour| hour.at)
            .ok_or(ForecastParseError::LengthMismatch {
                field: "hourly.time",
                expected: 1,
                actual: 0,
            })?;
    let last_hour = hourly
        .last()
        .map(|hour| hour.at)
        .expect("hourly is not empty");
    let valid_until = last_hour + Duration::seconds(SECONDS_PER_HOUR);

    let snapshot = ForecastSnapshot {
        kp_index: None,
        schema_version: 1,
        fetched_at,
        valid_from,
        valid_until,
        latitude: raw.latitude,
        longitude: raw.longitude,
        timezone: raw.timezone,
        source: source.into(),
        hourly,
        daily,
    };
    snapshot.validate()?;
    Ok(snapshot)
}

#[derive(Debug, Deserialize)]
struct RawAirQuality {
    #[serde(default)]
    current: Option<RawAirQualityCurrent>,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum EuropeanAqiNumber {
    Integer(u16),
    Float(f64),
}

#[derive(Debug, Deserialize)]
struct RawAirQualityCurrent {
    #[serde(default)]
    european_aqi: Option<EuropeanAqiNumber>,
}

pub fn parse_european_aqi(payload: &[u8]) -> Option<u16> {
    let raw: RawAirQuality = serde_json::from_slice(payload).ok()?;
    let value = match raw.current?.european_aqi? {
        EuropeanAqiNumber::Integer(value) => value,
        EuropeanAqiNumber::Float(value)
            if value.is_finite() && (0.0..=u16::MAX as f64).contains(&value) =>
        {
            value as u16
        }
        EuropeanAqiNumber::Float(_) => return None,
    };
    Some(value)
}

fn convert_hourly(raw: &RawHourly) -> Result<Vec<HourlyForecast>, ForecastParseError> {
    let expected = raw.time.len();
    check_len("hourly.temperature_2m", expected, raw.temperature_2m.len())?;
    check_len(
        "hourly.relative_humidity_2m",
        expected,
        raw.relative_humidity_2m.len(),
    )?;
    check_len(
        "hourly.apparent_temperature",
        expected,
        raw.apparent_temperature.len(),
    )?;
    check_len("hourly.precipitation", expected, raw.precipitation.len())?;
    check_len(
        "hourly.precipitation_probability",
        expected,
        raw.precipitation_probability.len(),
    )?;
    check_len("hourly.snowfall", expected, raw.snowfall.len())?;
    check_len("hourly.weather_code", expected, raw.weather_code.len())?;
    check_len("hourly.wind_speed_10m", expected, raw.wind_speed_10m.len())?;
    check_len("hourly.wind_gusts_10m", expected, raw.wind_gusts_10m.len())?;
    check_len("hourly.pressure_msl", expected, raw.pressure_msl.len())?;
    check_len(
        "hourly.soil_temperature_0cm",
        expected,
        raw.soil_temperature_0cm.len(),
    )?;
    check_len(
        "hourly.soil_moisture_0_to_1cm",
        expected,
        raw.soil_moisture_0_to_1cm.len(),
    )?;
    check_len("hourly.snow_depth", expected, raw.snow_depth.len())?;
    check_len("hourly.visibility", expected, raw.visibility.len())?;
    check_len("hourly.uv_index", expected, raw.uv_index.len())?;

    let mut hours = Vec::with_capacity(expected);
    for (index, timestamp) in raw.time.iter().copied().enumerate() {
        let weather_code = optional_weather_code(&raw.weather_code, index)?;
        hours.push(HourlyForecast {
            at: timestamp_to_utc(timestamp)?,
            temperature_c: optional_at(&raw.temperature_2m, index),
            relative_humidity_pct: optional_at(&raw.relative_humidity_2m, index),
            apparent_temperature_c: optional_at(&raw.apparent_temperature, index),
            precipitation_mm: optional_at(&raw.precipitation, index),
            precipitation_probability_pct: optional_at(&raw.precipitation_probability, index),
            snowfall_cm: optional_at(&raw.snowfall, index),
            weather_code,
            wind_speed_kmh: optional_at(&raw.wind_speed_10m, index),
            wind_gusts_kmh: optional_at(&raw.wind_gusts_10m, index),
            pressure_msl_hpa: optional_at(&raw.pressure_msl, index),
            soil_temperature_0cm_c: optional_at(&raw.soil_temperature_0cm, index),
            soil_moisture_0_1cm: optional_at(&raw.soil_moisture_0_to_1cm, index),
            snow_depth_cm: optional_at(&raw.snow_depth, index).map(|value| value * 100.0),
            visibility_m: optional_at(&raw.visibility, index),
            uv_index: optional_at(&raw.uv_index, index),
        });
    }
    Ok(hours)
}

fn convert_daily(
    raw: &RawDaily,
    utc_offset_seconds: i64,
) -> Result<Vec<DailyForecast>, ForecastParseError> {
    let expected = raw.time.len();
    check_len("daily.weather_code", expected, raw.weather_code.len())?;
    check_len(
        "daily.temperature_2m_min",
        expected,
        raw.temperature_2m_min.len(),
    )?;
    check_len(
        "daily.temperature_2m_max",
        expected,
        raw.temperature_2m_max.len(),
    )?;
    check_len(
        "daily.precipitation_sum",
        expected,
        raw.precipitation_sum.len(),
    )?;
    check_len(
        "daily.precipitation_probability_max",
        expected,
        raw.precipitation_probability_max.len(),
    )?;
    check_len("daily.snowfall_sum", expected, raw.snowfall_sum.len())?;
    check_len("daily.sunrise", expected, raw.sunrise.len())?;
    check_len("daily.sunset", expected, raw.sunset.len())?;
    check_len("daily.uv_index_max", expected, raw.uv_index_max.len())?;

    let offset = Duration::seconds(utc_offset_seconds);
    let mut days = Vec::with_capacity(expected);
    for (index, timestamp) in raw.time.iter().copied().enumerate() {
        let local_midnight = timestamp_to_utc(timestamp)?;
        let weather_code = optional_weather_code(&raw.weather_code, index)?;
        days.push(DailyForecast {
            date: (local_midnight + offset).date_naive(),
            weather_code,
            temperature_min_c: optional_at(&raw.temperature_2m_min, index),
            temperature_max_c: optional_at(&raw.temperature_2m_max, index),
            precipitation_sum_mm: optional_at(&raw.precipitation_sum, index),
            precipitation_probability_max_pct: optional_at(
                &raw.precipitation_probability_max,
                index,
            ),
            snowfall_sum_cm: optional_at(&raw.snowfall_sum, index),
            sunrise: optional_timestamp(&raw.sunrise, index)?,
            sunset: optional_timestamp(&raw.sunset, index)?,
            uv_index_max: optional_at(&raw.uv_index_max, index),
        });
    }
    Ok(days)
}

fn check_len(
    field: &'static str,
    expected: usize,
    actual: usize,
) -> Result<(), ForecastParseError> {
    if actual == 0 || actual == expected {
        Ok(())
    } else {
        Err(ForecastParseError::LengthMismatch {
            field,
            expected,
            actual,
        })
    }
}

fn optional_at<T: Copy>(values: &[Option<T>], index: usize) -> Option<T> {
    values.get(index).copied().flatten()
}

fn optional_weather_code(
    values: &[Option<i64>],
    index: usize,
) -> Result<Option<u8>, ForecastParseError> {
    match values.get(index).copied().flatten() {
        Some(value) => u8::try_from(value)
            .map(Some)
            .map_err(|_| ForecastParseError::WeatherCodeOutOfRange(value)),
        None => Ok(None),
    }
}

fn optional_timestamp(
    values: &[Option<i64>],
    index: usize,
) -> Result<Option<DateTime<Utc>>, ForecastParseError> {
    match values.get(index).copied().flatten() {
        Some(value) => timestamp_to_utc(value).map(Some),
        None => Ok(None),
    }
}

fn timestamp_to_utc(value: i64) -> Result<DateTime<Utc>, ForecastParseError> {
    DateTime::from_timestamp(value, 0).ok_or(ForecastParseError::InvalidTimestamp(value))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ForecastFreshness;

    const SAMPLE: &str = r#"
    {
      "latitude": 58.0,
      "longitude": 56.25,
      "utc_offset_seconds": 18000,
      "timezone": "Asia/Yekaterinburg",
      "hourly": {
        "time": [1767225600, 1767229200, 1767232800],
        "temperature_2m": [-10.5, null, -12.0],
        "relative_humidity_2m": [80.0, 81.0, 82.0],
        "apparent_temperature": [-15.0, -16.0, -17.0],
        "precipitation": [0.0, 0.2, 0.0],
        "precipitation_probability": [0.0, 35.0, 10.0],
        "snowfall": [0.0, 0.1, 0.0],
        "weather_code": [0, 71, 0],
        "wind_speed_10m": [5.0, 6.0, 7.0],
        "wind_gusts_10m": [9.0, 10.0, 11.0],
        "pressure_msl": [1013.0, 1012.5, 1012.0],
        "soil_temperature_0cm": [-1.0, -1.5, -2.0],
        "soil_moisture_0_to_1cm": [0.3, 0.31, 0.32],
        "snow_depth": [0.0, 0.15, 0.0],
        "visibility": [10000.0, 4000.0, 8000.0],
        "uv_index": [0.0, 1.0, 2.0]
      },
      "daily": {
        "time": [1767225600],
        "weather_code": [71],
        "temperature_2m_min": [-15.0],
        "temperature_2m_max": [-8.0],
        "precipitation_sum": [0.2],
        "precipitation_probability_max": [35.0],
        "snowfall_sum": [0.1],
        "sunrise": [1767247200],
        "sunset": [1767272400],
        "uv_index_max": [0.0]
      }
    }
    "#;

    #[test]
    fn parses_hourly_and_daily_forecast() {
        let fetched = "2026-01-01T00:00:00Z".parse().unwrap();
        let forecast = parse_forecast(SAMPLE.as_bytes(), fetched, "open-meteo").unwrap();

        assert_eq!(forecast.hourly.len(), 3);
        assert_eq!(forecast.daily.len(), 1);
        assert_eq!(forecast.hourly[1].temperature_c, None);
        assert_eq!(forecast.hourly[1].weather_code, Some(71));
        assert!((forecast.hourly[1].snow_depth_cm.unwrap() - 15.0).abs() < 0.001);
        assert_eq!(forecast.hourly[1].visibility_m, Some(4000.0));
        assert_eq!(forecast.hourly[1].uv_index, Some(1.0));
        assert_eq!(forecast.daily[0].uv_index_max, Some(0.0));
        assert_eq!(
            forecast.daily[0].date,
            chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap()
        );
        assert_eq!(
            forecast.daily[0].sunrise,
            Some(DateTime::from_timestamp(1767247200, 0).unwrap())
        );
        assert_eq!(
            forecast.valid_until,
            forecast.hourly[2].at + Duration::hours(1)
        );
    }

    #[test]
    fn missing_optional_arrays_are_accepted() {
        let payload = r#"
        {
          "latitude": 58.0,
          "longitude": 56.25,
          "timezone": "Asia/Yekaterinburg",
          "hourly": { "time": [1767225600] },
          "daily": { "time": [1767225600] }
        }
        "#;
        let fetched = "2026-01-01T00:00:00Z".parse().unwrap();
        let forecast = parse_forecast(payload.as_bytes(), fetched, "open-meteo").unwrap();
        assert_eq!(forecast.hourly[0].temperature_c, None);
        assert_eq!(forecast.hourly[0].snow_depth_cm, None);
        assert_eq!(forecast.daily[0].temperature_max_c, None);
        assert_eq!(forecast.daily[0].uv_index_max, None);
    }

    #[test]
    fn mismatched_array_length_is_rejected() {
        let payload = r#"
        {
          "latitude": 58.0,
          "longitude": 56.25,
          "timezone": "Asia/Yekaterinburg",
          "hourly": { "time": [1767225600, 1767229200], "temperature_2m": [-10.0] },
          "daily": { "time": [1767225600] }
        }
        "#;
        let fetched = "2026-01-01T00:00:00Z".parse().unwrap();
        assert!(matches!(
            parse_forecast(payload.as_bytes(), fetched, "open-meteo"),
            Err(ForecastParseError::LengthMismatch {
                field: "hourly.temperature_2m",
                ..
            })
        ));
    }

    #[test]
    fn invalid_weather_code_is_rejected() {
        let payload = r#"
        {
          "latitude": 58.0,
          "longitude": 56.25,
          "timezone": "Asia/Yekaterinburg",
          "hourly": { "time": [1767225600], "weather_code": [999] },
          "daily": { "time": [1767225600] }
        }
        "#;
        let fetched = "2026-01-01T00:00:00Z".parse().unwrap();
        assert!(matches!(
            parse_forecast(payload.as_bytes(), fetched, "open-meteo"),
            Err(ForecastParseError::WeatherCodeOutOfRange(999))
        ));
    }

    #[test]
    fn empty_hourly_forecast_is_rejected() {
        let payload = r#"
        {
          "latitude": 58.0,
          "longitude": 56.25,
          "timezone": "Asia/Yekaterinburg",
          "hourly": { "time": [] },
          "daily": { "time": [1767225600] }
        }
        "#;
        let fetched = "2026-01-01T00:00:00Z".parse().unwrap();
        assert!(matches!(
            parse_forecast(payload.as_bytes(), fetched, "open-meteo"),
            Err(ForecastParseError::LengthMismatch {
                field: "hourly.time",
                ..
            })
        ));
    }

    #[test]
    fn eight_daily_forecasts_are_trimmed_to_seven() {
        let fetched = "2026-01-01T00:00:00Z".parse().unwrap();
        // 8 daily records: 1 прошедший день + 7 дней прогноза.
        let mut daily_times = Vec::new();
        let mut daily_weather = Vec::new();
        let mut daily_tmin = Vec::new();
        let mut daily_tmax = Vec::new();
        let mut daily_precip = Vec::new();
        let mut daily_prob = Vec::new();
        let mut daily_snow = Vec::new();
        let mut daily_sunrise = Vec::new();
        let mut daily_sunset = Vec::new();
        let mut daily_uv = Vec::new();
        for offset in 0..8i64 {
            daily_times.push(1767225600 + offset * 86400);
            daily_weather.push(Some(0));
            daily_tmin.push(Some(-10.0));
            daily_tmax.push(Some(-2.0));
            daily_precip.push(Some(0.0));
            daily_prob.push(Some(10.0));
            daily_snow.push(Some(0.0));
            daily_sunrise.push(Some(1767247200 + offset * 86400));
            daily_sunset.push(Some(1767272400 + offset * 86400));
            daily_uv.push(Some(0.0));
        }
        let payload = format!(
            r#"{{
              "latitude": 58.0,
              "longitude": 56.25,
              "utc_offset_seconds": 18000,
              "timezone": "Asia/Yekaterinburg",
              "hourly": {{
                "time": [1767225600, 1767229200, 1767232800],
                "temperature_2m": [-10.5, null, -12.0],
                "relative_humidity_2m": [80.0, 81.0, 82.0],
                "apparent_temperature": [-15.0, -16.0, -17.0],
                "precipitation": [0.0, 0.2, 0.0],
                "precipitation_probability": [0.0, 35.0, 10.0],
                "snowfall": [0.0, 0.1, 0.0],
                "weather_code": [0, 71, 0],
                "wind_speed_10m": [5.0, 6.0, 7.0],
                "wind_gusts_10m": [9.0, 10.0, 11.0],
                "pressure_msl": [1013.0, 1012.5, 1012.0],
                "soil_temperature_0cm": [-1.0, -1.5, -2.0],
                "soil_moisture_0_to_1cm": [0.3, 0.31, 0.32],
                "snow_depth": [0.0, 0.15, 0.0],
                "visibility": [10000.0, 4000.0, 8000.0],
                "uv_index": [0.0, 1.0, 2.0]
              }},
              "daily": {{
                "time": [{time}],
                "weather_code": [{weather}],
                "temperature_2m_min": [{tmin}],
                "temperature_2m_max": [{tmax}],
                "precipitation_sum": [{precip}],
                "precipitation_probability_max": [{prob}],
                "snowfall_sum": [{snow}],
                "sunrise": [{sunrise}],
                "sunset": [{sunset}],
                "uv_index_max": [{uv}]
              }}
            }}"#,
            time = daily_times
                .iter()
                .map(|t| t.to_string())
                .collect::<Vec<_>>()
                .join(", "),
            weather = daily_weather
                .iter()
                .map(|t| t
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".to_string()))
                .collect::<Vec<_>>()
                .join(", "),
            tmin = daily_tmin
                .iter()
                .map(|t| t
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".to_string()))
                .collect::<Vec<_>>()
                .join(", "),
            tmax = daily_tmax
                .iter()
                .map(|t| t
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".to_string()))
                .collect::<Vec<_>>()
                .join(", "),
            precip = daily_precip
                .iter()
                .map(|t| t
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".to_string()))
                .collect::<Vec<_>>()
                .join(", "),
            prob = daily_prob
                .iter()
                .map(|t| t
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".to_string()))
                .collect::<Vec<_>>()
                .join(", "),
            snow = daily_snow
                .iter()
                .map(|t| t
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".to_string()))
                .collect::<Vec<_>>()
                .join(", "),
            sunrise = daily_sunrise
                .iter()
                .map(|t| t
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".to_string()))
                .collect::<Vec<_>>()
                .join(", "),
            sunset = daily_sunset
                .iter()
                .map(|t| t
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".to_string()))
                .collect::<Vec<_>>()
                .join(", "),
            uv = daily_uv
                .iter()
                .map(|t| t
                    .map(|v| v.to_string())
                    .unwrap_or_else(|| "null".to_string()))
                .collect::<Vec<_>>()
                .join(", "),
        );
        let forecast = parse_forecast(payload.as_bytes(), fetched, "open-meteo").unwrap();
        assert_eq!(forecast.daily.len(), 7);
        // Первый день в payload — прошедшие сутки, отрезается. daily[0] — второй день.
        assert_eq!(
            forecast.daily[0].date,
            chrono::DateTime::from_timestamp(1767225600 + 86400, 0)
                .unwrap()
                .date_naive()
        );
    }

    #[test]
    fn seven_daily_forecasts_are_allowed() {
        let fetched = "2026-01-01T00:00:00Z".parse().unwrap();
        let valid_from = "2026-01-01T00:00:00Z".parse().unwrap();
        let mut daily = Vec::new();
        for offset in 0..7 {
            daily.push(crate::DailyForecast {
                date: chrono::NaiveDate::from_ymd_opt(2026, 1, 1).unwrap() + Duration::days(offset),
                weather_code: Some(0),
                temperature_min_c: Some(-12.0),
                temperature_max_c: Some(-5.0),
                precipitation_sum_mm: Some(0.0),
                precipitation_probability_max_pct: Some(10.0),
                snowfall_sum_cm: Some(0.0),
                sunrise: None,
                sunset: None,
                uv_index_max: None,
            });
        }
        let snapshot = ForecastSnapshot {
            kp_index: None,
            schema_version: 1,
            fetched_at: fetched,
            valid_from,
            valid_until: valid_from + Duration::days(7),
            latitude: 58.0,
            longitude: 56.25,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "open-meteo".to_owned(),
            hourly: vec![crate::HourlyForecast {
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
            daily,
        };
        assert_eq!(snapshot.validate(), Ok(()));
        assert_eq!(
            snapshot.freshness(fetched, Duration::hours(3)),
            ForecastFreshness::Fresh {
                age: Duration::zero()
            }
        );
    }

    #[test]
    fn parses_european_aqi() {
        assert_eq!(
            parse_european_aqi(br#"{"current":{"european_aqi":42}}"#),
            Some(42)
        );
        assert_eq!(
            parse_european_aqi(br#"{"current":{"european_aqi":42.7}}"#),
            Some(42)
        );
        assert_eq!(
            parse_european_aqi(br#"{"current":{"european_aqi":22}}"#),
            Some(22)
        );
        assert_eq!(
            parse_european_aqi(br#"{"current":{"european_aqi":22.0}}"#),
            Some(22)
        );
        assert_eq!(parse_european_aqi(br#"{"current":null}"#), None);
        assert_eq!(
            parse_european_aqi(br#"{"current":{"european_aqi":70000}}"#),
            None
        );
    }
}
