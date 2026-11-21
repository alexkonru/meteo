//! Парсер ответа Open-Meteo Geocoding API.

use crate::prelude::*;
use serde::Deserialize;

/// Результат геокодирования: найденный населённый пункт.
#[derive(Debug, Clone, PartialEq)]
pub struct GeoLocation {
    pub name: String,
    pub country: String,
    pub admin1: String,
    pub latitude: f64,
    pub longitude: f64,
    pub timezone: String,
    pub elevation_m: Option<f32>,
    pub feature_code: String,
    pub population: Option<u64>,
}

#[derive(Debug, Deserialize)]
struct GeoResponse {
    #[serde(default)]
    results: Vec<GeoResult>,
}

#[derive(Debug, Deserialize)]
struct GeoResult {
    name: String,
    country: String,
    #[serde(default)]
    admin1: String,
    latitude: f64,
    longitude: f64,
    timezone: String,
    #[serde(default)]
    elevation: Option<f32>,
    #[serde(default)]
    feature_code: String,
    #[serde(default)]
    population: Option<u64>,
}

/// Ошибка парсинга геокодинга.
#[derive(Debug)]
pub enum GeocodingError {
    Json(serde_json::Error),
    NoResults,
}

impl PartialEq for GeocodingError {
    fn eq(&self, other: &Self) -> bool {
        matches!(
            (self, other),
            (Self::NoResults, Self::NoResults) | (Self::Json(_), Self::Json(_))
        )
    }
}

impl Eq for GeocodingError {}

impl core::fmt::Display for GeocodingError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::Json(error) => write!(f, "invalid geocoding JSON: {error}"),
            Self::NoResults => f.write_str("no geocoding results found"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for GeocodingError {}

impl From<serde_json::Error> for GeocodingError {
    fn from(value: serde_json::Error) -> Self {
        Self::Json(value)
    }
}

/// Парсит ответ Geocoding API в список найденных локаций.
pub fn parse_geocoding(payload: &[u8]) -> Result<Vec<GeoLocation>, GeocodingError> {
    let response: GeoResponse = serde_json::from_slice(payload)?;
    if response.results.is_empty() {
        return Err(GeocodingError::NoResults);
    }
    Ok(response
        .results
        .into_iter()
        .map(|r| GeoLocation {
            name: r.name,
            country: r.country,
            admin1: r.admin1,
            latitude: r.latitude,
            longitude: r.longitude,
            timezone: r.timezone,
            elevation_m: r.elevation,
            feature_code: r.feature_code,
            population: r.population,
        })
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const PAYLOAD: &str = r#"
    {
      "results": [
        {
          "name": "Пермь",
          "country": "Российская Федерация",
          "admin1": "Пермский край",
          "latitude": 58.01,
          "longitude": 56.31,
          "timezone": "Asia/Yekaterinburg",
          "elevation": 120.0,
          "feature_code": "PPL",
          "population": 1000000
        },
        {
          "name": "Пермь",
          "country": "Соединённые Штаты",
          "admin1": "Миннесота",
          "latitude": 46.68,
          "longitude": -94.52,
          "timezone": "America/Chicago"
        }
      ]
    }
    "#;

    #[test]
    fn parses_geocoding_results() {
        let locations = parse_geocoding(PAYLOAD.as_bytes()).unwrap();
        assert_eq!(locations.len(), 2);
        assert_eq!(locations[0].name, "Пермь");
        assert_eq!(locations[0].country, "Российская Федерация");
        assert_eq!(locations[0].admin1, "Пермский край");
        assert!((locations[0].latitude - 58.01).abs() < 0.001);
        assert!((locations[0].longitude - 56.31).abs() < 0.001);
        assert_eq!(locations[0].timezone, "Asia/Yekaterinburg");
        assert_eq!(locations[0].elevation_m, Some(120.0));
        assert_eq!(locations[0].feature_code, "PPL");
        assert_eq!(locations[0].population, Some(1000000));
        assert_eq!(locations[1].country, "Соединённые Штаты");
        assert_eq!(locations[1].elevation_m, None);
        assert_eq!(locations[1].feature_code, "");
        assert_eq!(locations[1].population, None);
    }

    #[test]
    fn empty_results_is_error() {
        let payload = r#"{ "results": [] }"#;
        assert_eq!(
            parse_geocoding(payload.as_bytes()),
            Err(GeocodingError::NoResults)
        );
    }

    #[test]
    fn invalid_json_is_error() {
        assert!(matches!(
            parse_geocoding(b"{ not json"),
            Err(GeocodingError::Json(_))
        ));
    }
}
