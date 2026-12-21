use crate::config::StationConfig;
#[cfg(not(feature = "std"))]
use crate::math::FloatMath;
use crate::prelude::*;
use crate::report::{ReportInput, resolve_outdoor_apparent_c};
use crate::{ForecastSnapshot, HourlyForecast};
use chrono::{DateTime, Utc};
use serde::Serialize;

const TEXT_LIMIT: usize = 26;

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
    pub visibility_km: Option<f32>,
    pub uv_index: Option<f32>,
    pub road_min_temp_c: Option<f32>,
    pub road_max_temp_c: Option<f32>,
    pub road_precipitation_mm: Option<f32>,
    pub kp_index: Option<f32>,
    pub is_night: Option<bool>,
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
        let is_night = match (
            today_day.and_then(|d| d.sunrise),
            today_day.and_then(|d| d.sunset),
        ) {
            (Some(sunrise), Some(sunset)) => Some(now < sunrise || now >= sunset),
            _ => None,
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
            visibility_km: current.and_then(|h| h.visibility_m.map(|v| v / 1000.0)),
            uv_index: current.and_then(|h| h.uv_index),
            road_min_temp_c: today_day.and_then(|d| d.temperature_min_c),
            road_max_temp_c: today_day.and_then(|d| d.temperature_max_c),
            road_precipitation_mm: today_day.and_then(|d| d.precipitation_sum_mm),
            kp_index: input.forecast.and_then(|forecast| forecast.kp_index),
            is_night,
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
    let walk = evaluate_walk(input);
    let run = evaluate_run(input);
    let season = evaluate_season(input);
    let roads = evaluate_roads(input);
    let magnet = evaluate_kp(input);

    let (last_kind, last_title, last_grade, last_text) = if let Some(text) = input.holiday_text {
        (
            InsightKind::Holiday,
            "Праздник",
            None,
            truncate_chars(text, TEXT_LIMIT),
        )
    } else {
        let (grade, text) = evaluate_uv(input);
        (InsightKind::Uv, "УФ-индекс", Some(grade), text)
    };

    [
        InsightCard {
            kind: InsightKind::Walk,
            title: "Прогулка".to_owned(),
            grade: Some(walk.grade.to_owned()),
            text: clean_text(walk.text),
        },
        InsightCard {
            kind: InsightKind::Run,
            title: "Бег".to_owned(),
            grade: Some(run.grade.to_owned()),
            text: clean_text(run.text),
        },
        InsightCard {
            kind: season.kind,
            title: season.title.to_owned(),
            grade: Some(season.grade.to_owned()),
            text: clean_text(season.text),
        },
        InsightCard {
            kind: InsightKind::Roads,
            title: "Дороги".to_owned(),
            grade: Some(roads.grade.to_owned()),
            text: clean_text(roads.text),
        },
        InsightCard {
            kind: InsightKind::Magnet,
            title: "Маг. поле".to_owned(),
            grade: Some(magnet.grade.to_owned()),
            text: clean_text(magnet.text),
        },
        InsightCard {
            kind: last_kind,
            title: last_title.to_owned(),
            grade: last_grade.map(ToOwned::to_owned),
            text: last_text,
        },
    ]
}

struct SeasonResult {
    kind: InsightKind,
    title: &'static str,
    grade: &'static str,
    text: String,
}

struct Evaluation {
    grade: &'static str,
    text: String,
}

fn evaluate_walk(input: &InsightInput<'_>) -> Evaluation {
    let Some(feels) = effective_temp(input) else {
        return Evaluation {
            grade: "Нет данных",
            text: "нет данных".to_owned(),
        };
    };
    let wind = finite(input.wind_ms).unwrap_or(0.0);
    let gust = finite(input.gust_ms).unwrap_or(0.0);
    let precip = finite(input.current_precipitation_mm).unwrap_or(0.0);
    let prob = finite(input.precipitation_probability_pct).unwrap_or(0.0);
    let visibility = finite(input.visibility_km);

    let grade = if feels <= -25.0
        || feels >= 36.0
        || wind >= 12.0
        || gust >= 18.0
        || precip >= 5.0
        || visibility.is_some_and(|v| v < 0.2)
    {
        "Опасно"
    } else if feels <= -15.0
        || feels >= 32.0
        || wind >= 9.0
        || gust >= 14.0
        || precip >= 1.0
        || prob >= 70.0
        || visibility.is_some_and(|v| v < 1.0)
        || finite(input.snow_depth_cm).is_some_and(|s| s >= 20.0)
    {
        "Плохо"
    } else if feels <= -5.0
        || feels >= 28.0
        || wind >= 6.0
        || gust >= 10.0
        || precip >= 0.2
        || prob >= 40.0
        || visibility.is_some_and(|v| v < 3.0)
    {
        "Средне"
    } else if (18.0..=26.0).contains(&feels)
        && wind < 4.0
        && gust < 8.0
        && precip < 0.1
        && prob < 20.0
        && visibility.is_none_or(|v| v >= 5.0)
    {
        "Отлично"
    } else if (10.0..=28.0).contains(&feels) {
        "Хорошо"
    } else {
        "Средне"
    };

    Evaluation {
        grade,
        text: walk_text(input, feels, visibility, wind, gust, precip, prob),
    }
}

fn evaluate_run(input: &InsightInput<'_>) -> Evaluation {
    let Some(feels) = effective_temp(input) else {
        return Evaluation {
            grade: "Нет данных",
            text: "нет данных".to_owned(),
        };
    };
    let wind = finite(input.wind_ms).unwrap_or(0.0);
    let gust = finite(input.gust_ms).unwrap_or(0.0);
    let precip = finite(input.current_precipitation_mm).unwrap_or(0.0);
    let prob = finite(input.precipitation_probability_pct).unwrap_or(0.0);
    let visibility = finite(input.visibility_km);
    let snow = finite(input.snow_depth_cm).unwrap_or(0.0);

    let grade = if feels <= -20.0
        || feels >= 35.0
        || wind >= 12.0
        || gust >= 18.0
        || precip >= 3.0
        || visibility.is_some_and(|v| v < 0.2)
    {
        "Опасно"
    } else if feels <= -10.0
        || feels >= 30.0
        || wind >= 9.0
        || gust >= 14.0
        || precip >= 1.0
        || prob >= 65.0
        || snow >= 10.0
        || visibility.is_some_and(|v| v < 1.0)
    {
        "Плохо"
    } else if feels <= 0.0
        || feels >= 28.0
        || wind >= 6.0
        || gust >= 10.0
        || precip >= 0.2
        || prob >= 40.0
        || snow >= 3.0
        || visibility.is_some_and(|v| v < 3.0)
    {
        "Средне"
    } else if (12.0..=20.0).contains(&feels)
        && wind < 4.0
        && gust < 8.0
        && precip < 0.1
        && prob < 20.0
        && snow < 1.0
        && visibility.is_none_or(|v| v >= 5.0)
    {
        "Отлично"
    } else if (8.0..=24.0).contains(&feels) {
        "Хорошо"
    } else {
        "Средне"
    };

    Evaluation {
        grade,
        text: sport_text(input, feels, visibility, wind, gust, precip, prob, false),
    }
}

fn evaluate_season(input: &InsightInput<'_>) -> SeasonResult {
    let snow = finite(input.snow_depth_cm);
    match snow {
        Some(depth) if depth >= 1.0 => evaluate_ski(input, depth),
        _ => evaluate_bike(input),
    }
}

fn evaluate_ski(input: &InsightInput<'_>, snow: f32) -> SeasonResult {
    let Some(feels) = effective_temp(input) else {
        return SeasonResult {
            kind: InsightKind::Ski,
            title: "Лыжи",
            grade: "Нет данных",
            text: "покров —".to_owned(),
        };
    };
    let temp = finite(input.temperature_c).or(Some(feels));
    let wind = finite(input.wind_ms).unwrap_or(0.0);
    let gust = finite(input.gust_ms).unwrap_or(0.0);
    let fresh = finite(input.fresh_snow_cm).unwrap_or(0.0).max(0.0);
    let visibility = finite(input.visibility_km);
    let cold = temp.is_some_and(|t| t <= 0.0);

    let strong_wind = wind >= 6.0 || gust >= 10.0;
    let dangerous_wind = wind >= 12.0 || gust >= 18.0;

    let (grade, text) = if dangerous_wind {
        ("Опасно", "метель, сильный ветер".to_owned())
    } else if feels <= -25.0 || visibility.is_some_and(|v| v < 0.2) {
        (
            "Опасно",
            if feels <= -25.0 {
                temp_cause(input, Some("мороз"))
            } else {
                "туман, видимость <0.2 км".to_owned()
            },
        )
    } else if feels <= -20.0 {
        ("Плохо", temp_cause(input, Some("мороз")))
    } else if temp.is_some_and(|t| t > 1.0) {
        ("Плохо", "мокрый снег".to_owned())
    } else if strong_wind {
        ("Плохо", wind_cause(input))
    } else if visibility.is_some_and(|v| v < 1.0) {
        ("Плохо", "туман, видимость <1 км".to_owned())
    } else if temp.is_some_and(|t| t > 0.0) {
        ("Средне", "снег подтаивает".to_owned())
    } else if visibility.is_some_and(|v| v < 3.0) {
        ("Средне", "дымка, видимость <3 км".to_owned())
    } else if cold && snow >= 15.0 && fresh >= 3.0 && wind < 6.0 && gust < 10.0 {
        (
            "Отлично",
            format!("снег {} см, свеж. {} см", fmt_num(snow), fmt_num(fresh)),
        )
    } else if cold && snow >= 15.0 && wind < 6.0 && gust < 10.0 {
        ("Хорошо", format!("снег {} см, плотный", fmt_num(snow)))
    } else if cold && snow >= 5.0 && fresh >= 3.0 && wind < 6.0 && gust < 10.0 {
        (
            "Хорошо",
            format!("снег {} см, свеж. {} см", fmt_num(snow), fmt_num(fresh)),
        )
    } else if cold && snow >= 5.0 && wind >= 6.0 {
        ("Средне", wind_cause(input))
    } else if cold {
        ("Средне", format!("покров {} см", fmt_num(snow)))
    } else {
        ("Средне", "снег влажный".to_owned())
    };

    SeasonResult {
        kind: InsightKind::Ski,
        title: "Лыжи",
        grade,
        text,
    }
}

fn evaluate_bike(input: &InsightInput<'_>) -> SeasonResult {
    let Some(feels) = effective_temp(input) else {
        return SeasonResult {
            kind: InsightKind::Bike,
            title: "Велосипед",
            grade: "Нет данных",
            text: "нет данных".to_owned(),
        };
    };
    let wind = finite(input.wind_ms).unwrap_or(0.0);
    let gust = finite(input.gust_ms).unwrap_or(0.0);
    let precip = finite(input.current_precipitation_mm).unwrap_or(0.0);
    let prob = finite(input.precipitation_probability_pct).unwrap_or(0.0);
    let visibility = finite(input.visibility_km);

    let grade = if feels <= -15.0
        || feels >= 38.0
        || wind >= 14.0
        || gust >= 20.0
        || precip >= 3.0
        || visibility.is_some_and(|v| v < 0.2)
    {
        "Опасно"
    } else if feels <= 0.0
        || feels >= 34.0
        || wind >= 10.0
        || gust >= 12.0
        || precip >= 0.5
        || prob >= 60.0
        || visibility.is_some_and(|v| v < 1.0)
    {
        "Плохо"
    } else if feels < 8.0
        || feels > 30.0
        || wind >= 6.0
        || gust >= 10.0
        || precip >= 0.1
        || prob >= 30.0
        || visibility.is_some_and(|v| v < 3.0)
    {
        "Средне"
    } else if (15.0..=25.0).contains(&feels)
        && wind < 4.0
        && gust < 8.0
        && precip < 0.1
        && prob < 20.0
        && visibility.is_none_or(|v| v >= 5.0)
    {
        "Отлично"
    } else if (10.0..=28.0).contains(&feels) {
        "Хорошо"
    } else {
        "Средне"
    };

    let text = if feels <= 0.0 {
        temp_cause(input, Some("мороз"))
    } else if visibility.is_some_and(|v| v < 1.0) {
        "туман, видимость <1 км".to_owned()
    } else if feels < 8.0 {
        temp_cause(input, Some("холодно"))
    } else if precip >= 0.1 {
        precip_cause(input, feels)
    } else if wind >= 6.0 || gust >= 10.0 {
        wind_cause(input)
    } else if prob >= 30.0 {
        prob_cause(input, feels)
    } else if feels > 30.0 {
        temp_cause(input, Some("жара"))
    } else {
        format!("сухо, {}", temp_description(input))
    };

    SeasonResult {
        kind: InsightKind::Bike,
        title: "Велосипед",
        grade,
        text,
    }
}

fn evaluate_roads(input: &InsightInput<'_>) -> Evaluation {
    let (Some(min), Some(max)) = (finite(input.road_min_temp_c), finite(input.road_max_temp_c))
    else {
        return Evaluation {
            grade: "Нет данных",
            text: "нет данных о погоде".to_owned(),
        };
    };
    let precip = finite(input.road_precipitation_mm).unwrap_or(0.0);
    let fresh = finite(input.fresh_snow_cm).unwrap_or(0.0);
    let snow = finite(input.snow_depth_cm).unwrap_or(0.0);
    let wind = finite(input.wind_ms).unwrap_or(0.0);
    let gust = finite(input.gust_ms).unwrap_or(0.0);
    let visibility = finite(input.visibility_km);
    let temp = finite(input.temperature_c);

    let (grade, text) = if visibility.is_some_and(|v| v < 0.2) {
        ("Туман", "видимость <0.5 км".to_owned())
    } else if fresh >= 10.0 || (wind >= 9.0 || gust >= 14.0) && (fresh >= 3.0 || snow >= 5.0) {
        if wind >= 9.0 || gust >= 14.0 {
            ("Замёты", "метель, заносы".to_owned())
        } else {
            ("Снегопад", format!("свежий снег {} см", fmt_num(fresh)))
        }
    } else if fresh >= 3.0 && min <= 0.0 {
        ("Снег", format!("свежий снег {} см", fmt_num(fresh)))
    } else if min < 0.0 && max > 0.0 && (precip >= 0.5 || fresh >= 1.0) {
        ("Гололедица", "переход 0°, гололёд".to_owned())
    } else if min < -1.0 && precip >= 0.5 {
        ("Гололедица", "лёд на дорогах".to_owned())
    } else if temp.is_some_and(|t| t > 0.0) && snow >= 1.0 && fresh < 3.0 {
        ("Слякоть", "мокрый снег".to_owned())
    } else if precip >= 0.5 && min > 0.0 {
        ("Влажно", "мокро, без гололёда".to_owned())
    } else if min <= -5.0 {
        ("Норма", "сухо, холодный асфальт".to_owned())
    } else if min < 0.0 {
        ("Норма", "сухо, подморозило".to_owned())
    } else if visibility.is_some_and(|v| v < 1.0) {
        ("Туман", "видимость <1 км".to_owned())
    } else {
        ("Норма", "сухо, чисто".to_owned())
    };

    Evaluation { grade, text }
}

fn evaluate_kp(input: &InsightInput<'_>) -> Evaluation {
    let Some(kp) = finite(input.kp_index) else {
        return Evaluation {
            grade: "Нет данных",
            text: "Kp —".to_owned(),
        };
    };
    let grade = if kp < 3.0 {
        "Спокойное"
    } else if kp < 5.0 {
        "Повыш."
    } else if kp < 6.0 {
        "G1"
    } else if kp < 7.0 {
        "G2"
    } else if kp < 8.0 {
        "G3"
    } else if kp < 9.0 {
        "G4"
    } else {
        "G5"
    };
    Evaluation {
        grade,
        text: format!("Kp {kp:.1}"),
    }
}

fn evaluate_uv(input: &InsightInput<'_>) -> (&'static str, String) {
    let Some(uv) = finite(input.uv_index) else {
        return ("Нет данных", "нет данных".to_owned());
    };
    let grade = if uv < 3.0 {
        "Низкий"
    } else if uv < 6.0 {
        "Умеренный"
    } else if uv < 8.0 {
        "Высокий"
    } else if uv < 11.0 {
        "Оч. высокий"
    } else {
        "Экстрем."
    };
    let text = if input.is_night == Some(true) {
        format!("{} — ночь", fmt_uv(uv))
    } else {
        format!("{} — {}", fmt_uv(uv), uv_phrase(uv))
    };
    (grade, text)
}

fn walk_text(
    input: &InsightInput<'_>,
    feels: f32,
    visibility: Option<f32>,
    wind: f32,
    gust: f32,
    precip: f32,
    prob: f32,
) -> String {
    if feels <= -10.0 {
        temp_cause(input, Some("мороз"))
    } else if visibility.is_some_and(|v| v < 1.0) {
        "туман, видимость <1 км".to_owned()
    } else if precip >= 0.2 {
        precip_cause(input, feels)
    } else if wind >= 6.0 || gust >= 10.0 {
        wind_cause(input)
    } else if feels >= 32.0 {
        temp_cause(input, Some("жара"))
    } else if prob >= 40.0 {
        prob_cause(input, feels)
    } else if feels < 0.0 {
        temp_cause(input, Some("холодно"))
    } else if feels > 28.0 {
        temp_cause(input, Some("жарко"))
    } else {
        format!("сухо, {}", temp_description(input))
    }
}

#[allow(clippy::too_many_arguments)]
fn sport_text(
    input: &InsightInput<'_>,
    feels: f32,
    visibility: Option<f32>,
    wind: f32,
    gust: f32,
    precip: f32,
    prob: f32,
    snow: bool,
) -> String {
    if feels <= -10.0 || feels >= 30.0 {
        if feels >= 30.0 {
            temp_cause(input, Some("жара"))
        } else {
            temp_cause(input, Some("мороз"))
        }
    } else if visibility.is_some_and(|v| v < 1.0) {
        "туман, видимость <1 км".to_owned()
    } else if precip >= 0.2 {
        precip_cause(input, feels)
    } else if wind >= 6.0 || gust >= 10.0 {
        wind_cause(input)
    } else if prob >= 40.0 {
        prob_cause(input, feels)
    } else if snow {
        "снег на дистанции".to_owned()
    } else if feels < 0.0 {
        temp_cause(input, Some("холодно"))
    } else {
        temp_description(input)
    }
}

fn effective_temp(input: &InsightInput<'_>) -> Option<f32> {
    finite(input.feels_like_c).or_else(|| finite(input.temperature_c))
}

fn finite(value: Option<f32>) -> Option<f32> {
    value.filter(|v| v.is_finite())
}

fn temp_description(input: &InsightInput<'_>) -> String {
    let air = finite(input.temperature_c).map(|v| fmt_temp_pref(Some(v), input.detailed_temp));
    let feels = finite(input.feels_like_c).map(|v| fmt_temp_pref(Some(v), input.detailed_temp));
    match (air, feels) {
        (Some(air), Some(feels)) if air != feels => format!("{air}, ощ. {feels}"),
        (Some(air), _) => air,
        (None, Some(feels)) => format!("ощ. {feels}"),
        (None, None) => "—".to_owned(),
    }
}

fn temp_cause(input: &InsightInput<'_>, prefix: Option<&str>) -> String {
    let description = temp_description(input);
    match prefix.filter(|p| !p.is_empty()) {
        Some(prefix) => format!("{prefix}, {description}"),
        None => description,
    }
}

fn wind_cause(input: &InsightInput<'_>) -> String {
    if let Some(gust) = finite(input.gust_ms).filter(|g| *g >= 10.0) {
        format!("порывы {} м/с", fmt_num(gust))
    } else if let Some(wind) = finite(input.wind_ms) {
        format!("ветер {} м/с", fmt_num(wind))
    } else {
        "ветер —".to_owned()
    }
}

fn precip_cause(input: &InsightInput<'_>, feels: f32) -> String {
    let amount = finite(input.current_precipitation_mm).unwrap_or(0.0);
    if feels <= 0.0 {
        format!("снег {} мм", fmt_num(amount))
    } else {
        format!("дождь {} мм", fmt_num(amount))
    }
}

fn prob_cause(input: &InsightInput<'_>, feels: f32) -> String {
    let prob = finite(input.precipitation_probability_pct)
        .unwrap_or(0.0)
        .round() as i32;
    if feels <= 0.0 {
        format!("снег {prob}%")
    } else {
        format!("дождь {prob}%")
    }
}

fn clean_text(text: String) -> String {
    truncate_chars(&text, TEXT_LIMIT)
}

fn truncate_chars(text: &str, limit: usize) -> String {
    if text.chars().count() <= limit {
        return text.to_owned();
    }
    let mut out = String::new();
    for ch in text.chars().take(limit) {
        out.push(ch);
    }
    out
}

fn current_hour(forecast: &ForecastSnapshot, now: DateTime<Utc>) -> Option<&HourlyForecast> {
    forecast.current_hour(now)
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

fn fmt_num(value: f32) -> String {
    let value = value.max(0.0);
    if (value - value.round()).abs() < 0.05 {
        format!("{}", value.round() as i32)
    } else {
        format!("{value:.1}")
    }
}

fn fmt_uv(value: f32) -> String {
    fmt_num(value)
}

fn uv_phrase(uv: f32) -> &'static str {
    if uv < 3.0 {
        "низкий"
    } else if uv < 6.0 {
        "умеренный"
    } else if uv < 8.0 {
        "высокий"
    } else if uv < 11.0 {
        "очень высокий"
    } else {
        "экстремальный"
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

    fn assert_invariants(cards: &[InsightCard; 6]) {
        for card in cards {
            assert!(
                card.text.chars().count() <= TEXT_LIMIT,
                "{}: {:?} ({} chars)",
                card.title,
                card.text,
                card.text.chars().count()
            );
            assert!(!card.text.contains('…'), "ellipsis in {:?}", card.text);
            if let Some(grade) = &card.grade {
                assert!(grade.chars().count() <= 11, "badge too long: {grade:?}");
            }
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
    fn real_winter_case_has_unified_cause_and_correct_limits() {
        let cards = build_insight_cards(&InsightInput {
            detailed_temp: true,
            temperature_c: Some(-20.7),
            feels_like_c: Some(-23.8),
            wind_ms: Some(0.2),
            gust_ms: Some(0.5),
            precipitation_probability_pct: Some(0.0),
            current_precipitation_mm: Some(0.0),
            snow_depth_cm: Some(27.0),
            fresh_snow_cm: Some(0.0),
            visibility_km: Some(10.0),
            uv_index: Some(0.0),
            road_min_temp_c: Some(-25.0),
            road_max_temp_c: Some(-15.0),
            road_precipitation_mm: Some(0.0),
            kp_index: Some(0.7),
            is_night: Some(true),
            holiday_text: None,
        });
        assert_invariants(&cards);
        assert_eq!(cards[0].grade.as_deref(), Some("Плохо"));
        assert_eq!(cards[0].text, "мороз, -20.7°, ощ. -23.8°");
        assert_eq!(cards[1].grade.as_deref(), Some("Опасно"));
        assert_eq!(cards[1].text, "мороз, -20.7°, ощ. -23.8°");
        assert_eq!(cards[2].title, "Лыжи");
        assert_eq!(cards[2].grade.as_deref(), Some("Плохо"));
        assert_ne!(cards[2].grade.as_deref(), Some("Отлично"));
        assert_eq!(cards[3].grade.as_deref(), Some("Норма"));
        assert_eq!(cards[3].text, "сухо, холодный асфальт");
        assert_eq!(cards[4].grade.as_deref(), Some("Спокойное"));
        assert_eq!(cards[4].text, "Kp 0.7");
        assert_eq!(cards[5].grade.as_deref(), Some("Низкий"));
        assert_eq!(cards[5].text, "0 — ночь");
    }

    #[test]
    fn ideal_ski_requires_deep_fresh_snow_and_calm_cold() {
        let cards = build_insight_cards(&InsightInput {
            temperature_c: Some(-6.0),
            feels_like_c: Some(-9.0),
            wind_ms: Some(1.5),
            gust_ms: Some(3.0),
            snow_depth_cm: Some(20.0),
            fresh_snow_cm: Some(5.0),
            road_min_temp_c: Some(-10.0),
            road_max_temp_c: Some(-4.0),
            road_precipitation_mm: Some(5.0),
            kp_index: Some(1.0),
            uv_index: Some(0.3),
            is_night: Some(false),
            ..InsightInput::default()
        });
        assert_invariants(&cards);
        assert_eq!(cards[2].grade.as_deref(), Some("Отлично"));
        assert_eq!(cards[2].text, "снег 20 см, свеж. 5 см");

        let windy = build_insight_cards(&InsightInput {
            temperature_c: Some(-6.0),
            feels_like_c: Some(-12.0),
            wind_ms: Some(7.0),
            snow_depth_cm: Some(20.0),
            fresh_snow_cm: Some(5.0),
            ..InsightInput::default()
        });
        assert_eq!(windy[2].grade.as_deref(), Some("Плохо"));
        assert_eq!(windy[2].text, "ветер 7 м/с");
    }

    #[test]
    fn slush_ice_snowdrift_and_fog_are_limited() {
        let slush = build_insight_cards(&InsightInput {
            temperature_c: Some(2.5),
            feels_like_c: Some(1.0),
            wind_ms: Some(2.0),
            snow_depth_cm: Some(10.0),
            fresh_snow_cm: Some(0.0),
            road_min_temp_c: Some(-1.0),
            road_max_temp_c: Some(3.0),
            road_precipitation_mm: Some(0.0),
            ..InsightInput::default()
        });
        assert_invariants(&slush);
        assert_eq!(slush[2].grade.as_deref(), Some("Плохо"));
        assert_eq!(slush[2].text, "мокрый снег");
        assert_eq!(slush[3].grade.as_deref(), Some("Слякоть"));

        let ice = build_insight_cards(&InsightInput {
            temperature_c: Some(-1.0),
            feels_like_c: Some(-4.0),
            road_min_temp_c: Some(-2.0),
            road_max_temp_c: Some(2.0),
            road_precipitation_mm: Some(1.2),
            ..InsightInput::default()
        });
        assert_eq!(ice[3].grade.as_deref(), Some("Гололедица"));
        assert_eq!(ice[3].text, "переход 0°, гололёд");

        let snowdrift = build_insight_cards(&InsightInput {
            temperature_c: Some(-8.0),
            feels_like_c: Some(-12.0),
            wind_ms: Some(10.0),
            gust_ms: Some(16.0),
            snow_depth_cm: Some(20.0),
            fresh_snow_cm: Some(2.0),
            road_min_temp_c: Some(-12.0),
            road_max_temp_c: Some(-6.0),
            road_precipitation_mm: Some(3.0),
            ..InsightInput::default()
        });
        assert_invariants(&snowdrift);
        assert_eq!(snowdrift[2].grade.as_deref(), Some("Плохо"));
        assert_eq!(snowdrift[2].text, "порывы 16 м/с");
        assert_eq!(snowdrift[3].grade.as_deref(), Some("Замёты"));
        assert_eq!(snowdrift[3].text, "метель, заносы");

        let fog = build_insight_cards(&InsightInput {
            temperature_c: Some(8.0),
            feels_like_c: Some(6.0),
            visibility_km: Some(0.4),
            snow_depth_cm: Some(0.0),
            road_min_temp_c: Some(5.0),
            road_max_temp_c: Some(10.0),
            road_precipitation_mm: Some(0.0),
            ..InsightInput::default()
        });
        assert_invariants(&fog);
        assert_eq!(fog[0].grade.as_deref(), Some("Плохо"));
        assert_eq!(fog[0].text, "туман, видимость <1 км");
        assert_eq!(fog[2].title, "Велосипед");
        assert_eq!(fog[2].grade.as_deref(), Some("Плохо"));
        assert_eq!(fog[3].grade.as_deref(), Some("Туман"));
    }

    #[test]
    fn kp_scales_and_uv_thresholds_match_noaa_and_who() {
        let kp_cases = [
            (2.9, "Спокойное"),
            (3.0, "Повыш."),
            (4.9, "Повыш."),
            (5.0, "G1"),
            (5.4, "G1"),
            (6.0, "G2"),
            (7.0, "G3"),
            (8.0, "G4"),
            (9.0, "G5"),
        ];
        for (kp, expected) in kp_cases {
            let cards = build_insight_cards(&InsightInput {
                kp_index: Some(kp),
                ..InsightInput::default()
            });
            assert_eq!(cards[4].grade.as_deref(), Some(expected));
            assert_eq!(cards[4].text, format!("Kp {kp:.1}"));
        }

        let uv_cases = [
            (0.0, "Низкий"),
            (2.9, "Низкий"),
            (3.0, "Умеренный"),
            (5.9, "Умеренный"),
            (6.0, "Высокий"),
            (7.0, "Высокий"),
            (8.0, "Оч. высокий"),
            (10.9, "Оч. высокий"),
            (11.0, "Экстрем."),
        ];
        for (uv, expected) in uv_cases {
            let cards = build_insight_cards(&InsightInput {
                uv_index: Some(uv),
                is_night: Some(false),
                ..InsightInput::default()
            });
            assert_eq!(cards[5].grade.as_deref(), Some(expected));
        }
    }

    #[test]
    fn bike_avoids_useless_zero_precipitation_text() {
        let cards = build_insight_cards(&InsightInput {
            temperature_c: Some(22.0),
            feels_like_c: Some(22.0),
            wind_ms: Some(2.0),
            gust_ms: Some(4.0),
            precipitation_probability_pct: Some(0.0),
            current_precipitation_mm: Some(0.0),
            snow_depth_cm: Some(0.0),
            visibility_km: Some(10.0),
            ..InsightInput::default()
        });
        assert_invariants(&cards);
        assert_eq!(cards[2].grade.as_deref(), Some("Отлично"));
        assert_eq!(cards[2].text, "сухо, +22°");
        assert!(!cards[0].text.contains("0%"));
        assert!(!cards[1].text.contains("осадки 0%"));
    }

    #[test]
    fn magnet_card_reports_missing_data() {
        let cards = build_insight_cards(&InsightInput::default());
        assert_eq!(cards[4].grade.as_deref(), Some("Нет данных"));
        assert_eq!(cards[4].text, "Kp —");
    }
}
