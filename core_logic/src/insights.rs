use crate::config::StationConfig;
#[cfg(not(feature = "std"))]
use crate::math::FloatMath;
use crate::prelude::*;
use crate::report::{ReportInput, resolve_outdoor_apparent_c};
use crate::{ForecastSnapshot, HourlyForecast};
use chrono::{DateTime, Utc};
use serde::Serialize;

#[derive(Debug, Clone, Serialize)]
pub struct InsightCard {
    pub kind: InsightKind,
    pub title: String,
    pub grade: Option<String>,
    pub text: String,
}

#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub enum InsightKind {
    Holiday,
    Walk,
    Run,
    Bike,
    Ski,
    Roads,
    Magnet,
    Uv,
}

#[derive(Debug, Clone, Serialize)]
pub struct InsightsScreenView {
    pub holidays_today: Vec<String>,
    pub cards: Vec<InsightCard>,
}

#[derive(Debug, Clone, Copy, Default)]
pub struct InsightInput<'a> {
    pub detailed_temp: bool,
    pub temperature_c: Option<f32>,
    pub feels_like_c: Option<f32>,
    pub wind_ms: Option<f32>,
    pub gust_ms: Option<f32>,
    pub precipitation_probability_pct: Option<f32>,
    pub current_precipitation_mm: Option<f32>,
    pub snow_depth_cm: Option<f32>,
    pub fresh_snow_cm: Option<f32>,
    pub uv_index: Option<f32>,
    pub road_min_temp_c: Option<f32>,
    pub road_max_temp_c: Option<f32>,
    pub road_precipitation_mm: Option<f32>,
    pub kp_index: Option<f32>,
    pub holiday_text: Option<&'a str>,
}

impl InsightsScreenView {
    pub fn from_input(input: &ReportInput<'_>, config: &StationConfig) -> Self {
        let now = input.now;
        let today = local_date(now, config.utc_offset_seconds);
        let holidays_today: Vec<String> = input.holidays.iter().map(|h| h.title.clone()).collect();
        let holiday_text = if holidays_today.is_empty() {
            None
        } else {
            Some(holidays_today.join(", "))
        };

        let current = input.forecast.and_then(|f| current_hour(f, now));
        let temperature_c = if config.outdoor_sensor_installed {
            input.outdoor.map(|r| r.temperature_c)
        } else {
            current.and_then(|h| h.temperature_c)
        };
        let wind_ms = current.and_then(|h| h.wind_speed_kmh).map(|v| v / 3.6);
        let gust_ms = current.and_then(|h| h.wind_gusts_kmh).map(|v| v / 3.6);
        let feels_like_c = temperature_c
            .map(|t| {
                resolve_outdoor_apparent_c(
                    t,
                    current.and_then(|h| h.temperature_c),
                    current.and_then(|h| h.apparent_temperature_c),
                    current.and_then(|h| h.wind_speed_kmh),
                    current.and_then(|h| h.relative_humidity_pct),
                    input.indoor.map(|i| i.pressure_hpa),
                )
            })
            .or_else(|| current.and_then(|h| h.apparent_temperature_c))
            .or(temperature_c);

        let (_, precip_24h_prob) = next_24h_stats(input.forecast, now);
        let precipitation_probability_pct =
            precip_24h_prob.or_else(|| current.and_then(|h| h.precipitation_probability_pct));
        let today_day = input
            .forecast
            .and_then(|f| f.daily.iter().find(|d| d.date == today));
        let fresh_snow_cm = match (
            today_day.and_then(|d| d.snowfall_sum_cm.filter(|v| v.is_finite())),
            current.and_then(|h| h.snowfall_cm.filter(|v| v.is_finite())),
        ) {
            (Some(day), Some(hour)) => Some(day.max(hour)),
            (Some(day), None) => Some(day),
            (None, Some(hour)) => Some(hour),
            (None, None) => None,
        };

        let insight_input = InsightInput {
            detailed_temp: config.detailed_temp,
            temperature_c,
            feels_like_c,
            wind_ms,
            gust_ms,
            precipitation_probability_pct,
            current_precipitation_mm: current.and_then(|h| h.precipitation_mm),
            snow_depth_cm: current.and_then(|h| h.snow_depth_cm),
            fresh_snow_cm,
            uv_index: current.and_then(|h| h.uv_index),
            road_min_temp_c: today_day.and_then(|d| d.temperature_min_c),
            road_max_temp_c: today_day.and_then(|d| d.temperature_max_c),
            road_precipitation_mm: today_day.and_then(|d| d.precipitation_sum_mm),
            kp_index: input.forecast.and_then(|forecast| forecast.kp_index),
            holiday_text: holiday_text.as_deref(),
        };
        let cards = build_insight_cards(&insight_input);

        Self {
            holidays_today,
            cards: cards.to_vec(),
        }
    }
}

pub fn build_insight_cards(input: &InsightInput<'_>) -> [InsightCard; 6] {
    let temp_text = fmt_temp_pref(input.temperature_c, input.detailed_temp);
    let wind_text = wind_phrase(input.wind_ms, input.gust_ms);

    let walk_grade = match input.feels_like_c {
        None => "Нет данных",
        Some(feels) => {
            if input
                .precipitation_probability_pct
                .is_some_and(|p| p >= 70.0)
                || input.wind_ms.is_some_and(|w| w >= 9.0)
            {
                "Плохо"
            } else if input
                .precipitation_probability_pct
                .is_some_and(|p| p >= 40.0)
                || feels < 0.0
            {
                "Средне"
            } else {
                temperature_grade(Some(feels))
            }
        }
    };

    let run_grade = match input.feels_like_c {
        None => "Нет данных",
        Some(feels) => {
            if input
                .precipitation_probability_pct
                .is_some_and(|p| p >= 60.0)
                || input.wind_ms.is_some_and(|w| w >= 7.0)
                || input.snow_depth_cm.is_some_and(|s| s >= 5.0)
            {
                "Плохо"
            } else if !(-10.0..=28.0).contains(&feels) {
                "Средне"
            } else {
                "Хорошо"
            }
        }
    };
    let prob_text = match input.precipitation_probability_pct {
        Some(prob) => format!("{}%", prob.round() as i32),
        None => "—".to_owned(),
    };
    let run_text = format!(
        "{}, осадки {}",
        fmt_temp_pref(input.feels_like_c, input.detailed_temp),
        prob_text
    );

    let (season_kind, season_title, season_grade, season_text) = match input.snow_depth_cm {
        None => (
            InsightKind::Ski,
            "Лыжи",
            "Нет данных",
            "покров —".to_owned(),
        ),
        Some(snow) if snow >= 1.0 => {
            let cold = input.temperature_c.is_some_and(|t| t <= 0.0);
            let fresh = input
                .fresh_snow_cm
                .filter(|v| v.is_finite())
                .unwrap_or(0.0)
                .max(0.0);
            let wind_ms = input.wind_ms.filter(|v| v.is_finite());
            let gust_ms = input.gust_ms.filter(|v| v.is_finite());
            let windy = wind_ms.is_some_and(|w| w >= 6.0) || gust_ms.is_some_and(|g| g >= 10.0);
            let strong_wind =
                wind_ms.is_some_and(|w| w >= 9.0) || gust_ms.is_some_and(|g| g >= 14.0);
            let fresh_bonus = cold && fresh >= 3.0;

            let grade = if strong_wind {
                if cold && snow >= 10.0 {
                    "Средне"
                } else {
                    "Плохо"
                }
            } else if cold && snow >= 15.0 {
                if windy && !fresh_bonus {
                    "Хорошо"
                } else {
                    "Отлично"
                }
            } else if cold && snow >= 5.0 && fresh_bonus && !windy {
                "Хорошо"
            } else {
                "Средне"
            };

            let mut text = format!("покров {} см", fmt_cm(snow));
            if fresh >= 0.1 {
                text.push_str(&format!(", свеж. {} см", fmt_cm(fresh)));
            }
            if windy {
                let wind = wind_ms.or(gust_ms).unwrap_or(0.0);
                text.push_str(&format!(", ветер {} м/с", fmt_cm(wind)));
            }
            (InsightKind::Ski, "Лыжи", grade, text)
        }
        Some(_) => match input.temperature_c {
            Some(temp) if temp < 5.0 => (
                InsightKind::Bike,
                "Велосипед",
                "Плохо",
                "холодно, снега нет".to_owned(),
            ),
            None => (
                InsightKind::Bike,
                "Велосипед",
                "Нет данных",
                "нет данных".to_owned(),
            ),
            Some(_) => {
                let bike_grade = if input.current_precipitation_mm.is_some_and(|p| p >= 0.1)
                    || input
                        .precipitation_probability_pct
                        .is_some_and(|p| p >= 60.0)
                    || input.wind_ms.is_some_and(|w| w >= 10.0)
                    || input.gust_ms.is_some_and(|g| g >= 12.0)
                {
                    "Плохо"
                } else {
                    temperature_grade(input.feels_like_c)
                };
                (
                    InsightKind::Bike,
                    "Велосипед",
                    bike_grade,
                    format!("{}, {}", temp_text, wind_text),
                )
            }
        },
    };

    let (road_grade, road_text) = match (input.road_min_temp_c, input.road_max_temp_c) {
        (Some(min), Some(max)) => {
            if min < 0.0 && (max >= -1.0 || input.road_precipitation_mm.is_some_and(|p| p >= 0.1)) {
                ("Гололедица", "переход 0°, скользко")
            } else if min <= -5.0 {
                ("Морозно", "сухое промёрзшее")
            } else {
                ("Влажно", "мокрое, без гололёда")
            }
        }
        _ => ("Нет данных", "нет данных о погоде"),
    };

    let (magnet_grade, magnet_text) = match input.kp_index {
        None => ("Нет данных", "Kp —".to_owned()),
        Some(kp) => {
            let grade = if kp < 4.0 {
                "Спокойное"
            } else if kp < 5.0 {
                "Неспокойно"
            } else {
                "Буря"
            };
            (grade, format!("Kp {kp:.1}"))
        }
    };

    let (last_kind, last_title, last_grade, last_text) = if let Some(text) = input.holiday_text {
        (InsightKind::Holiday, "Праздник", None, text.to_owned())
    } else {
        let grade = match input.uv_index {
            None => "Нет данных",
            Some(uv) if uv < 3.0 => "Хорошо",
            Some(uv) if uv < 6.0 => "Средне",
            Some(_) => "Плохо",
        };
        let text = match input.uv_index {
            None => "нет данных".to_owned(),
            Some(uv) => format!("{} — {}", fmt_uv(uv), uv_phrase(Some(uv))),
        };
        (InsightKind::Uv, "УФ-индекс", Some(grade), text)
    };

    [
        card(
            InsightKind::Walk,
            "Прогулка",
            Some(walk_grade),
            format!("{}, {}", temp_text, wind_text),
        ),
        card(InsightKind::Run, "Бег", Some(run_grade), run_text),
        InsightCard {
            kind: season_kind,
            title: season_title.to_owned(),
            grade: Some(season_grade.to_owned()),
            text: season_text,
        },
        card(
            InsightKind::Roads,
            "Дороги",
            Some(road_grade),
            road_text.to_owned(),
        ),
        card(
            InsightKind::Magnet,
            "Маг. поле",
            Some(magnet_grade),
            magnet_text,
        ),
        InsightCard {
            kind: last_kind,
            title: last_title.to_owned(),
            grade: last_grade.map(ToOwned::to_owned),
            text: last_text,
        },
    ]
}

fn card(
    kind: InsightKind,
    title: &'static str,
    grade: Option<&'static str>,
    text: String,
) -> InsightCard {
    InsightCard {
        kind,
        title: title.to_owned(),
        grade: grade.map(ToOwned::to_owned),
        text,
    }
}

fn current_hour(forecast: &ForecastSnapshot, now: DateTime<Utc>) -> Option<&HourlyForecast> {
    forecast
        .hourly
        .iter()
        .find(|hour| hour.at <= now && now < hour.at + chrono::Duration::hours(1))
}

fn next_24h_stats(
    forecast: Option<&ForecastSnapshot>,
    now: DateTime<Utc>,
) -> (Option<f32>, Option<f32>) {
    let Some(forecast) = forecast else {
        return (None, None);
    };
    let end = now + chrono::Duration::hours(24);
    let mut sum = None;
    let mut max_prob = None;
    for hour in &forecast.hourly {
        if hour.at <= now || hour.at > end {
            continue;
        }
        if let Some(value) = hour.precipitation_mm.filter(|v| v.is_finite()) {
            sum = Some(sum.unwrap_or(0.0) + value);
        }
        if let Some(value) = hour.precipitation_probability_pct.filter(|v| v.is_finite()) {
            max_prob = Some(max_prob.map_or(value, |current: f32| current.max(value)));
        }
    }
    (sum, max_prob)
}

fn local_date(now: DateTime<Utc>, utc_offset_seconds: i32) -> chrono::NaiveDate {
    chrono::FixedOffset::east_opt(utc_offset_seconds)
        .map(|offset| now.with_timezone(&offset).date_naive())
        .unwrap_or_else(|| now.date_naive())
}

fn temperature_grade(temp: Option<f32>) -> &'static str {
    match temp {
        Some(value) if (18.0..=26.0).contains(&value) => "Отлично",
        Some(value) if (10.0..18.0).contains(&value) => "Хорошо",
        Some(value) if (0.0..10.0).contains(&value) => "Средне",
        Some(_) => "Плохо",
        None => "Нет данных",
    }
}

fn fmt_temp_pref(value: Option<f32>, detailed: bool) -> String {
    let Some(value) = value else {
        return "—".to_owned();
    };
    if detailed {
        let normalized = if value.abs() < 0.05 { 0.0 } else { value };
        if normalized == 0.0 {
            "0.0°".to_owned()
        } else if normalized >= 0.0 {
            format!("+{normalized:.1}°")
        } else {
            format!("{normalized:.1}°")
        }
    } else {
        let rounded = value.round() as i32;
        if rounded == 0 {
            "0°".to_owned()
        } else if rounded > 0 {
            format!("+{rounded}°")
        } else {
            format!("{rounded}°")
        }
    }
}

fn wind_phrase(wind: Option<f32>, gust: Option<f32>) -> &'static str {
    if gust.is_some_and(|value| value >= 10.0) {
        return "порывистый ветер";
    }
    match wind {
        Some(value) if value < 2.0 => "штиль",
        Some(value) if value < 5.0 => "слабый ветер",
        Some(value) if value < 9.0 => "умеренный ветер",
        Some(_) => "сильный ветер",
        None => "ветер —",
    }
}

fn uv_phrase(uv: Option<f32>) -> &'static str {
    match uv {
        Some(value) if value < 3.0 => "низкий",
        Some(value) if value < 6.0 => "умеренный",
        Some(value) if value < 8.0 => "высокий",
        Some(_) => "очень высокий",
        None => "нет данных",
    }
}

fn fmt_uv(value: f32) -> String {
    if (value - value.round()).abs() < 0.05 {
        format!("{}", value.round() as i32)
    } else {
        format!("{value:.1}")
    }
}

fn fmt_cm(value: f32) -> String {
    let value = value.max(0.0);
    if (value - value.round()).abs() < 0.05 {
        format!("{}", value.round() as i32)
    } else {
        format!("{value:.1}")
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::HourlyForecast;
    use chrono::{TimeZone, Timelike};

    fn hour(at: DateTime<Utc>, precipitation_mm: f32, probability: f32) -> HourlyForecast {
        HourlyForecast {
            at,
            temperature_c: Some(10.0),
            relative_humidity_pct: Some(60.0),
            apparent_temperature_c: Some(9.0),
            precipitation_mm: Some(precipitation_mm),
            precipitation_probability_pct: Some(probability),
            snowfall_cm: Some(0.0),
            weather_code: Some(1),
            wind_speed_kmh: Some(10.0),
            wind_gusts_kmh: Some(15.0),
            pressure_msl_hpa: Some(1013.0),
            soil_temperature_0cm_c: None,
            soil_moisture_0_1cm: None,
            snow_depth_cm: Some(0.0),
            visibility_m: Some(10_000.0),
            uv_index: Some(2.0),
        }
    }

    #[test]
    fn current_hour_matches_only_the_active_hour() {
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 12, 30, 0).unwrap();
        let start = Utc.with_ymd_and_hms(2026, 1, 1, 10, 0, 0).unwrap();
        let forecast = ForecastSnapshot {
            kp_index: None,
            schema_version: 1,
            fetched_at: now,
            valid_from: start,
            valid_until: now + chrono::Duration::days(2),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "UTC".to_owned(),
            source: "test".to_owned(),
            hourly: (0..6)
                .map(|offset| hour(start + chrono::Duration::hours(offset), 0.0, 0.0))
                .collect(),
            daily: vec![],
        };
        assert_eq!(
            current_hour(&forecast, now).map(|value| value.at.hour()),
            Some(12)
        );
    }

    #[test]
    fn next_24h_stats_use_exactly_twenty_four_future_slots() {
        let now = Utc.with_ymd_and_hms(2026, 1, 1, 12, 30, 0).unwrap();
        let start = Utc.with_ymd_and_hms(2026, 1, 1, 12, 0, 0).unwrap();
        let forecast = ForecastSnapshot {
            kp_index: None,
            schema_version: 1,
            fetched_at: now,
            valid_from: start,
            valid_until: now + chrono::Duration::days(3),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "UTC".to_owned(),
            source: "test".to_owned(),
            hourly: (0..27)
                .map(|offset| {
                    let at = start + chrono::Duration::hours(offset);
                    if offset == 0 {
                        hour(at, 9.0, 100.0)
                    } else if offset <= 24 {
                        hour(at, 1.0, 50.0)
                    } else {
                        hour(at, 99.0, 90.0)
                    }
                })
                .collect(),
            daily: vec![],
        };
        let (sum, max_prob) = next_24h_stats(Some(&forecast), now);
        assert_eq!(sum, Some(24.0));
        assert_eq!(max_prob, Some(50.0));
    }

    #[test]
    fn ski_considers_fresh_snow_and_wind() {
        let deep_clear = build_insight_cards(&InsightInput {
            temperature_c: Some(-5.0),
            snow_depth_cm: Some(20.0),
            wind_ms: Some(2.0),
            ..InsightInput::default()
        });
        assert_eq!(deep_clear[2].title, "Лыжи");
        assert_eq!(deep_clear[2].grade.as_deref(), Some("Отлично"));

        let fresh_on_shallow = build_insight_cards(&InsightInput {
            temperature_c: Some(-3.0),
            snow_depth_cm: Some(6.0),
            fresh_snow_cm: Some(4.0),
            wind_ms: Some(2.0),
            ..InsightInput::default()
        });
        assert_eq!(fresh_on_shallow[2].grade.as_deref(), Some("Хорошо"));
        assert!(fresh_on_shallow[2].text.contains("свеж. 4 см"));

        let windy_deep = build_insight_cards(&InsightInput {
            temperature_c: Some(-5.0),
            snow_depth_cm: Some(20.0),
            wind_ms: Some(7.0),
            ..InsightInput::default()
        });
        assert_eq!(windy_deep[2].grade.as_deref(), Some("Хорошо"));
        assert!(windy_deep[2].text.contains("ветер 7 м/с"));

        let windy_deep_fresh = build_insight_cards(&InsightInput {
            temperature_c: Some(-5.0),
            snow_depth_cm: Some(20.0),
            fresh_snow_cm: Some(4.0),
            wind_ms: Some(7.0),
            ..InsightInput::default()
        });
        assert_eq!(windy_deep_fresh[2].grade.as_deref(), Some("Отлично"));

        let strong_wind = build_insight_cards(&InsightInput {
            temperature_c: Some(-5.0),
            snow_depth_cm: Some(20.0),
            wind_ms: Some(10.0),
            ..InsightInput::default()
        });
        assert_eq!(strong_wind[2].grade.as_deref(), Some("Средне"));

        let shallow_fresh = build_insight_cards(&InsightInput {
            temperature_c: Some(-3.0),
            snow_depth_cm: Some(3.0),
            fresh_snow_cm: Some(5.0),
            wind_ms: Some(2.0),
            ..InsightInput::default()
        });
        assert_eq!(shallow_fresh[2].grade.as_deref(), Some("Средне"));
    }

    #[test]
    fn magnet_card_uses_latest_kp_with_one_decimal() {
        let cards = build_insight_cards(&InsightInput {
            kp_index: Some(5.33),
            ..InsightInput::default()
        });
        assert_eq!(cards[4].title, "Маг. поле");
        assert_eq!(cards[4].grade.as_deref(), Some("Буря"));
        assert_eq!(cards[4].text, "Kp 5.3");

        let cards = build_insight_cards(&InsightInput::default());
        assert_eq!(cards[4].grade.as_deref(), Some("Нет данных"));
        assert_eq!(cards[4].text, "Kp —");
    }
}
