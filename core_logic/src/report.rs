//! Deterministic construction of spoken weather reports.
//!
//! Voice reports never announce network status or unrequested holidays. Network
//! status is a UI status-bar concern; holidays are spoken only through the
//! explicit `HolidayToday` intent.

use crate::history::BarometerTrend;
#[cfg(not(feature = "std"))]
use crate::math::FloatMath;
use crate::prelude::*;
use crate::speech::{self, Gender, Unit};
use crate::{
    ForecastFreshness, ForecastSnapshot, HolidayEvent, HourlyForecast, IndoorReading,
    OutdoorReading,
};
use chrono::{DateTime, Datelike, Duration, Timelike, Utc};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum ReportIntent {
    #[default]
    CurrentSummary,
    EveningForecast,
    TomorrowForecast,
    WeekendForecast,
    WeekSummary,
    WhenFrost,
    WhenStablePlus,
    SkiConditions,
    AstronomySun,
    HolidayToday,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, serde::Serialize, serde::Deserialize)]
pub enum PressureUnit {
    #[default]
    Pascal,
    Hectopascal,
    Kilopascal,
    MillimetreOfMercury,
}

#[derive(Debug, Clone, Copy)]
pub struct ReportOptions {
    pub utc_offset_seconds: i32,
    pub include_time: bool,
    pub max_holidays: usize,
    pub pressure_unit: PressureUnit,
    pub detailed: bool,
}

impl Default for ReportOptions {
    fn default() -> Self {
        Self {
            utc_offset_seconds: 0,
            include_time: true,
            max_holidays: 2,
            pressure_unit: PressureUnit::Pascal,
            detailed: false,
        }
    }
}

#[derive(Debug, Clone, Copy)]
pub struct ReportInput<'a> {
    pub now: DateTime<Utc>,
    pub connected: bool,
    pub outdoor: Option<&'a OutdoorReading>,
    pub indoor: Option<&'a IndoorReading>,
    pub forecast: Option<&'a ForecastSnapshot>,
    pub freshness: ForecastFreshness,
    pub holidays: &'a [HolidayEvent],
    pub baro_trend: Option<BarometerTrend>,
}

/// Builds the token sequence for the requested report intent.
///
/// Network status and holidays are never included unless the intent is
/// `HolidayToday`.
pub fn build_report(
    input: &ReportInput<'_>,
    options: &ReportOptions,
    intent: ReportIntent,
) -> Vec<String> {
    let mut tokens = Vec::new();
    match intent {
        ReportIntent::CurrentSummary => build_current_summary(input, options, &mut tokens),
        ReportIntent::EveningForecast => build_evening(input, options, &mut tokens),
        ReportIntent::TomorrowForecast => build_tomorrow(input, options, &mut tokens),
        ReportIntent::WeekendForecast => build_weekend(input, options, &mut tokens),
        ReportIntent::WeekSummary => build_week_summary(input, options, &mut tokens),
        ReportIntent::WhenFrost => build_when_frost(input, options, &mut tokens),
        ReportIntent::WhenStablePlus => build_when_stable_plus(input, options, &mut tokens),
        ReportIntent::SkiConditions => build_ski(input, options, &mut tokens),
        ReportIntent::AstronomySun => build_astronomy_sun(input, options, &mut tokens),
        ReportIntent::HolidayToday => build_holiday_today(input, options, &mut tokens),
    }
    tokens
}

/// Apparent temperature from the local outdoor sensor.
///
/// Wind chill applies when it is cold and windy; otherwise the Australian
/// Steadman apparent-temperature formula is used.
///
/// Kept for backward compatibility; delegates to
/// [`compute_outdoor_apparent_temperature_c`] with no pressure input.
pub fn compute_apparent_temperature_c(
    temp_c: f32,
    wind_speed_kmh: Option<f32>,
    relative_humidity_pct: Option<f32>,
) -> f32 {
    compute_outdoor_apparent_temperature_c(temp_c, wind_speed_kmh, relative_humidity_pct, None)
}

/// Computes the saturation vapour pressure over water using the Magnus
/// formula with the enhancement factor for moist air.
///
/// Returns the pressure in hPa.
pub fn actual_vapor_pressure_hpa(temp_c: f32, rh_pct: f32, pressure_hpa: Option<f32>) -> f32 {
    let rh = rh_pct.clamp(0.0, 100.0);
    let p = pressure_hpa.unwrap_or(1013.25);
    let enh = 1.0016 + 3.15e-6 * p - 0.074 / p;
    let es = 6.112 * enh * ((17.62 * temp_c) / (243.12 + temp_c)).exp();
    (rh / 100.0) * es
}

/// Computes the dew point temperature in °C using the Magnus inverse formula.
pub fn compute_dew_point_c(temp_c: f32, rh_pct: f32) -> f32 {
    let rh = rh_pct.clamp(1.0, 100.0);
    let gamma = (rh / 100.0).ln() + (17.62 * temp_c) / (243.12 + temp_c);
    (243.12 * gamma) / (17.62 - gamma)
}

/// Rothfusz Heat Index in °C for hot/humid conditions.
///
/// Implements the full NOAA regression with the low/humidity corrections.
fn compute_heat_index_c(temp_c: f32, rh_pct: f32) -> f32 {
    let t_f = temp_c * 9.0 / 5.0 + 32.0;
    let rh = rh_pct;

    // Simple heat index first
    let mut hi_f = -42.379 + 2.049_015 * t_f + 10.143_332 * rh
        - 0.224_755_4 * t_f * rh
        - 0.006_837_83 * t_f.powi(2)
        - 0.054_817_17 * rh.powi(2)
        + 0.001_228_74 * t_f.powi(2) * rh
        + 0.000_852_82 * t_f * rh.powi(2)
        - 0.000_001_99 * t_f.powi(2) * rh.powi(2);

    // NOAA corrections
    if rh < 13.0 && t_f >= 80.0 && (80.0..=112.0).contains(&t_f) {
        hi_f -= ((13.0 - rh) / 4.0).sqrt() * ((17.0 - t_f.abs()) / 17.0).abs();
    } else if rh > 85.0 && t_f >= 80.0 && (80.0..=87.0).contains(&t_f) {
        hi_f += ((rh - 85.0) / 10.0) * ((87.0 - t_f) / 5.0);
    }

    // Simple formula fallback when heat index is below 80°F
    if hi_f < 80.0 {
        hi_f = 0.5 * (t_f + 61.0 + ((t_f - 61.0) * 1.2) + (rh * 0.094));
    }

    (hi_f - 32.0) * 5.0 / 9.0
}

/// Apparent temperature indoors.
///
/// With negligible wind (~0.1 m/s), comfort is driven by the deviation of the
/// actual vapour pressure from the comfort reference of 12.3 hPa
/// (50% RH at +21 °C, per ASHRAE 55 / Humidex).
/// Above +26 °C and >=45% RH the Rothfusz Heat Index is used instead.
pub fn compute_indoor_apparent_temperature_c(
    temp_c: f32,
    rh_pct: f32,
    pressure_hpa: Option<f32>,
) -> f32 {
    if temp_c >= 26.0 && rh_pct >= 45.0 {
        return compute_heat_index_c(temp_c, rh_pct);
    }
    let e = actual_vapor_pressure_hpa(temp_c, rh_pct, pressure_hpa);
    temp_c + 0.24 * (e - 12.3)
}

/// Apparent temperature outdoors with full biometeorological zones.
///
/// - Cold zone (`temp_c <= 8.0`): JAG/TI Wind Chill with smooth interpolation
///   below 4.8 km/h and a humid-frost correction.
/// - Hot zone (`temp_c >= 26.0` and `rh >= 40.0`): NOAA Rothfusz Heat Index
///   minus wind cooling.
/// - Moderate zone (`temp_c > 12.0`): Steadman vapour balance with the
///   Magnus vapour pressure.
///
/// In the transition band `8.0 < temp_c <= 12.0` the Wind Chill and Steadman
/// results are linearly blended with weight `t = (temp_c - 8.0) / 4.0`, so the
/// physical-zone switch at +10 °C is invisible.
pub fn compute_outdoor_apparent_temperature_c(
    temp_c: f32,
    wind_speed_kmh: Option<f32>,
    rh_pct: Option<f32>,
    pressure_hpa: Option<f32>,
) -> f32 {
    let rh = rh_pct.unwrap_or(50.0);
    let v_kmh = wind_speed_kmh.unwrap_or(0.0);

    if temp_c <= 8.0 {
        return wind_chill_cold_zone(temp_c, v_kmh, rh);
    }

    let steadman = if temp_c >= 26.0 && rh >= 40.0 {
        let mut hi = compute_heat_index_c(temp_c, rh);
        hi -= 0.45 * (v_kmh / 3.6);
        hi
    } else {
        // Moderate zone: Steadman vapour balance with Magnus pressure
        let e = actual_vapor_pressure_hpa(temp_c, rh, pressure_hpa);
        temp_c + 0.33 * (e - 10.0) - 0.70 * (v_kmh / 3.6)
    };

    // Переходная зона 8..12 °C: линейная склейка Wind Chill и Стедмана,
    // чтобы на границе зон не было скачка.
    if temp_c <= 12.0 {
        let wind_chill = wind_chill_cold_zone(temp_c, v_kmh, rh);
        let t = (temp_c - 8.0) / 4.0;
        return wind_chill * (1.0 - t) + steadman * t;
    }
    steadman
}

/// Значение Wind Chill холодной зоны (JAG/TI) с плавной интерполяцией
/// ниже порога 4.8 км/ч и влажно-морозной поправкой при отрицательных
/// температурах.
fn wind_chill_cold_zone(temp_c: f32, v_kmh: f32, rh: f32) -> f32 {
    if v_kmh > 4.8 {
        let pv = v_kmh.powf(0.16);
        let mut wc = 13.12 + 0.6215 * temp_c - 11.37 * pv + 0.3965 * temp_c * pv;
        if temp_c < 0.0 && rh > 75.0 {
            wc -= 0.025 * (rh - 75.0);
        }
        return wc;
    }
    if v_kmh > 0.0 {
        let pv = 4.8f32.powf(0.16);
        let wc_48 = 13.12 + 0.6215 * temp_c - 11.37 * pv + 0.3965 * temp_c * pv;
        let interp = temp_c + (wc_48 - temp_c) * (v_kmh / 4.8);
        if temp_c < 0.0 && rh > 75.0 {
            return interp - 0.025 * (rh - 75.0);
        }
        return interp;
    }
    if temp_c < 0.0 && rh > 75.0 {
        return temp_c - 0.025 * (rh - 75.0);
    }
    temp_c
}

/// Hybrid outdoor apparent temperature combining the local sensor with the
/// API's apparent-temperature delta (which accounts for solar radiation).
///
/// When the local sensor and the forecast model agree within 4 °C, the result
/// is a 50/50 blend of `outdoor.temperature_c + api_delta` and the local
/// Steadman formula. Otherwise the local formula is used exclusively.
pub fn resolve_outdoor_apparent_c(
    outdoor_temp_c: f32,
    hour_temp_c: Option<f32>,
    hour_apparent_c: Option<f32>,
    wind_speed_kmh: Option<f32>,
    rh_pct: Option<f32>,
    pressure_hpa: Option<f32>,
) -> f32 {
    if let (Some(ht), Some(ha)) = (hour_temp_c, hour_apparent_c)
        && (outdoor_temp_c - ht).abs() <= 4.0
    {
        let api_delta = ha - ht;
        let local = compute_outdoor_apparent_temperature_c(
            outdoor_temp_c,
            wind_speed_kmh,
            rh_pct,
            pressure_hpa,
        );
        return 0.5 * (outdoor_temp_c + api_delta) + 0.5 * local;
    }
    compute_outdoor_apparent_temperature_c(outdoor_temp_c, wind_speed_kmh, rh_pct, pressure_hpa)
}

/// Converts station pressure (BMP280) to mean sea level pressure (QNH / MSL)
/// using the barometric formula with station altitude and temperature.
pub fn pressure_to_msl_hpa(
    station_pressure_hpa: f32,
    altitude_m: f32,
    outdoor_temp_c: Option<f32>,
) -> f32 {
    let t_k = outdoor_temp_c.unwrap_or(15.0) + 273.15;
    station_pressure_hpa * (1.0 - (0.0065 * altitude_m) / (t_k + 0.0065 * altitude_m)).powf(-5.257)
}

fn build_current_summary(
    input: &ReportInput<'_>,
    options: &ReportOptions,
    tokens: &mut Vec<String>,
) {
    if options.include_time
        && let Some(time) = local_time(input.now, options.utc_offset_seconds)
    {
        push_current_time(tokens, time.hour(), time.minute());
    }

    let current = input
        .forecast
        .and_then(|forecast| current_hour(forecast, input.now));

    let detailed_indoor_feels = options.detailed && input.indoor.is_some();

    if let Some(outdoor) = input.outdoor {
        push_temperature(tokens, "lead_temp_out", outdoor.temperature_c, options);
        let apparent = current.map_or_else(
            || {
                compute_outdoor_apparent_temperature_c(
                    outdoor.temperature_c,
                    None,
                    None,
                    input.indoor.map(|i| i.pressure_hpa),
                )
            },
            |hour| {
                resolve_outdoor_apparent_c(
                    outdoor.temperature_c,
                    hour.temperature_c,
                    hour.apparent_temperature_c,
                    hour.wind_speed_kmh,
                    hour.relative_humidity_pct,
                    input.indoor.map(|i| i.pressure_hpa),
                )
            },
        );
        if !detailed_indoor_feels {
            push_temperature(tokens, "lead_temp_feels", apparent, options);
        }
    } else if let Some(hour) = current
        && let Some(feels_like) = hour.apparent_temperature_c
        && !detailed_indoor_feels
    {
        push_temperature(tokens, "lead_temp_feels", feels_like, options);
    }

    if let Some(indoor) = input.indoor {
        push_temperature(tokens, "lead_temp_in", indoor.temperature_c, options);
        if options.detailed {
            let indoor_feels = compute_indoor_apparent_temperature_c(
                indoor.temperature_c,
                indoor.relative_humidity_pct,
                Some(indoor.pressure_hpa),
            );
            push_temperature(tokens, "lead_temp_in_feels", indoor_feels, options);
        }
        push_integer_with_unit(
            tokens,
            "lead_hum_in",
            indoor.relative_humidity_pct.round() as i64,
            Unit::Percent,
        );
        if options.detailed {
            tokens.push(
                match indoor.relative_humidity_pct {
                    h if h < 30.0 => "indoor_air_dry",
                    h if h <= 60.0 => "indoor_air_comfort",
                    _ => "indoor_air_humid",
                }
                .to_owned(),
            );
            let dew_point = compute_dew_point_c(indoor.temperature_c, indoor.relative_humidity_pct);
            push_temperature(tokens, "lead_dew_point", dew_point, options);
        }
        push_pressure(tokens, "lead_press_pa", indoor.pressure_hpa, options);
        if let Some(trend) = input.baro_trend {
            tokens.push(trend.token().to_owned());
        }
    }

    if let Some(hour) = current {
        if let Some(wind_speed) = hour.wind_speed_kmh {
            push_tenths_with_unit(
                tokens,
                "lead_wind_speed",
                to_tenths(wind_speed / 3.6),
                Unit::MetrePerSecond,
            );
        }
        if let Some(gusts) = hour.wind_gusts_kmh {
            push_tenths_with_unit(
                tokens,
                "lead_wind_gusts",
                to_tenths(gusts / 3.6),
                Unit::MetrePerSecond,
            );
        }
        if let Some(probability) = hour.precipitation_probability_pct {
            push_integer_with_unit(
                tokens,
                "lead_precip_prob",
                probability.round() as i64,
                Unit::Percent,
            );
        }
    }
}

fn build_evening(input: &ReportInput<'_>, options: &ReportOptions, tokens: &mut Vec<String>) {
    let today = local_date(input.now, options.utc_offset_seconds);
    let temp = evening_temperature(input.forecast, input.now, options.utc_offset_seconds)
        .unwrap_or_else(|| today_max_temp(input.forecast, today).unwrap_or(0.0));
    push_temperature(tokens, "lead_evening", temp, options);

    let evening_precip_mm =
        evening_precipitation(input.forecast, options.utc_offset_seconds, today);
    let has_precip = evening_precip_mm > 0.0;
    let is_snow = temp <= 0.0;
    if is_snow && has_precip {
        tokens.push("snow_evening_yes".to_owned());
        push_precipitation_mm(tokens, evening_precip_mm);
    } else if is_snow {
        tokens.push("snow_evening_no".to_owned());
    } else if has_precip {
        tokens.push("rain_evening_yes".to_owned());
        push_precipitation_mm(tokens, evening_precip_mm);
    } else {
        tokens.push("rain_evening_no".to_owned());
    }
}

fn build_tomorrow(input: &ReportInput<'_>, options: &ReportOptions, tokens: &mut Vec<String>) {
    let today = local_date(input.now, options.utc_offset_seconds);
    let tomorrow = today + Duration::days(1);
    let Some(day) = input
        .forecast
        .and_then(|f| f.daily.iter().find(|d| d.date == tomorrow))
    else {
        return;
    };

    tokens.push("lead_tomorrow_day".to_owned());
    push_temperature_value(tokens, day.temperature_max_c.unwrap_or(0.0), options);
    tokens.push("lead_tomorrow_night".to_owned());
    push_temperature_value(tokens, day.temperature_min_c.unwrap_or(0.0), options);

    if let Some(probability) = day.precipitation_probability_max_pct {
        push_integer_with_unit(
            tokens,
            "lead_precip_prob",
            probability.round() as i64,
            Unit::Percent,
        );
    }
}

fn build_weekend(input: &ReportInput<'_>, options: &ReportOptions, tokens: &mut Vec<String>) {
    let today = local_date(input.now, options.utc_offset_seconds);
    for (lead, weekday) in [("lead_saturday", 6u32), ("lead_sunday", 7u32)] {
        let Some(day) = input.forecast.and_then(|f| {
            f.daily
                .iter()
                .find(|d| d.date >= today && d.date.weekday().number_from_monday() == weekday)
        }) else {
            continue;
        };
        tokens.push(lead.to_owned());
        if let Some(max) = day.temperature_max_c {
            push_temperature_value(tokens, max, options);
        }
    }
}

fn build_week_summary(input: &ReportInput<'_>, options: &ReportOptions, tokens: &mut Vec<String>) {
    let Some(daily) = input.forecast.map(|f| &f.daily) else {
        return;
    };
    if daily.is_empty() {
        return;
    }
    let half = daily.len().div_ceil(2);
    let first: Vec<f32> = daily
        .iter()
        .take(half)
        .filter_map(|d| d.temperature_max_c)
        .collect();
    let second: Vec<f32> = daily
        .iter()
        .skip(half)
        .filter_map(|d| d.temperature_max_c)
        .collect();

    tokens.push("lead_week_summary".to_owned());
    if let Some(avg) = avg(&first) {
        push_temperature_value(tokens, avg, options);
    }
    tokens.push("lead_week_second_half".to_owned());
    if let Some(avg) = avg(&second) {
        push_temperature_value(tokens, avg, options);
    }

    let total: f32 = daily.iter().filter_map(|d| d.precipitation_sum_mm).sum();
    if total > 0.0 {
        tokens.push("week_precip_summary_wet".to_owned());
        push_integer(tokens, total.round() as i64, Gender::Masculine);
        tokens.push(speech::unit_token_for_integer(
            Unit::Millimetre,
            total.round() as i64,
        ));
    } else {
        tokens.push("week_precip_summary_dry".to_owned());
    }
}

fn build_when_frost(input: &ReportInput<'_>, options: &ReportOptions, tokens: &mut Vec<String>) {
    let today = local_date(input.now, options.utc_offset_seconds);
    let Some(daily) = input.forecast.map(|f| &f.daily) else {
        tokens.push("frost_not_in_forecast".to_owned());
        return;
    };
    let start = daily.iter().position(|d| d.date == today).unwrap_or(0);
    for (index, day) in daily.iter().enumerate().skip(start) {
        if let Some(min) = day.temperature_min_c
            && min < 0.0
        {
            if index == start {
                tokens.push("frost_already_now".to_owned());
            } else {
                tokens.push("frost_found_lead".to_owned());
                tokens.push(dow_acc_token(day.date.weekday()));
                push_temperature_value(tokens, min, options);
            }
            return;
        }
    }
    tokens.push("frost_not_in_forecast".to_owned());
}

fn build_when_stable_plus(
    input: &ReportInput<'_>,
    options: &ReportOptions,
    tokens: &mut Vec<String>,
) {
    let today = local_date(input.now, options.utc_offset_seconds);
    let Some(daily) = input.forecast.map(|f| &f.daily) else {
        tokens.push("stable_plus_not_yet".to_owned());
        return;
    };
    if daily.is_empty() {
        tokens.push("stable_plus_not_yet".to_owned());
        return;
    }
    let start = daily.iter().position(|d| d.date == today).unwrap_or(0);

    let found = (start..daily.len()).find(|&index| {
        daily
            .iter()
            .skip(index)
            .all(|d| d.temperature_min_c.unwrap_or(0.0) > 0.0)
    });

    match found {
        None => tokens.push("stable_plus_not_yet".to_owned()),
        Some(index) if index == start => tokens.push("stable_plus_already".to_owned()),
        Some(index) => {
            tokens.push("stable_plus_found_lead".to_owned());
            tokens.push(dow_acc_token(daily[index].date.weekday()));
            if let Some(temp) = daily[index].temperature_min_c {
                push_temperature_value(tokens, temp, options);
            }
        }
    }
}

fn build_ski(input: &ReportInput<'_>, options: &ReportOptions, tokens: &mut Vec<String>) {
    let today = local_date(input.now, options.utc_offset_seconds);
    let depth = input
        .forecast
        .and_then(|f| current_hour(f, input.now))
        .and_then(|hour| hour.snow_depth_cm)
        .unwrap_or(0.0);

    if depth <= 0.0 {
        tokens.push("snow_cover_zero".to_owned());
    } else {
        tokens.push("lead_snow_depth".to_owned());
        push_integer(tokens, depth.round() as i64, Gender::Masculine);
        tokens.push(speech::unit_token_for_integer(
            Unit::Centimetre,
            depth.round() as i64,
        ));
    }

    let temp = input
        .outdoor
        .map(|reading| reading.temperature_c)
        .or_else(|| {
            input
                .forecast
                .as_ref()
                .and_then(|f| current_hour(f, input.now))
                .and_then(|hour| hour.temperature_c)
        })
        .unwrap_or(0.0);

    let fresh_snow = input
        .forecast
        .and_then(|f| {
            f.daily
                .iter()
                .find(|d| d.date == today)
                .and_then(|d| d.snowfall_sum_cm)
        })
        .unwrap_or(0.0)
        > 0.0
        || input
            .forecast
            .as_ref()
            .and_then(|f| current_hour(f, input.now))
            .is_some_and(|hour| hour.snowfall_cm.unwrap_or(0.0) > 0.0);

    let crossed_zero = input
        .forecast
        .map(|f| {
            f.daily.iter().any(|d| {
                let today = local_date(input.now, options.utc_offset_seconds);
                (d.date == today || d.date == today - Duration::days(1))
                    && d.temperature_min_c.unwrap_or(0.0) < 0.0
                    && d.temperature_max_c.unwrap_or(0.0) > 0.0
            })
        })
        .unwrap_or(false);

    let status = if temp >= -1.0 {
        "ski_cond_wet_suction"
    } else if crossed_zero {
        "ski_cond_icy_crust"
    } else if fresh_snow {
        "ski_cond_fresh_slow"
    } else if temp <= -14.0 {
        "ski_cond_extreme_cold_dry"
    } else {
        "ski_cond_fast_transformed"
    };
    tokens.push(status.to_owned());
}

fn build_astronomy_sun(input: &ReportInput<'_>, options: &ReportOptions, tokens: &mut Vec<String>) {
    let today = local_date(input.now, options.utc_offset_seconds);
    let Some(day) = input
        .forecast
        .and_then(|f| f.daily.iter().find(|d| d.date == today))
    else {
        return;
    };

    if let Some(sunrise) = day.sunrise {
        let Some(local) = local_time(sunrise, options.utc_offset_seconds) else {
            return;
        };
        tokens.push("lead_sunrise".to_owned());
        push_clock_hm(tokens, local.hour(), local.minute());
    }
    if let Some(sunset) = day.sunset {
        let Some(local) = local_time(sunset, options.utc_offset_seconds) else {
            return;
        };
        tokens.push("lead_sunset".to_owned());
        push_clock_hm(tokens, local.hour(), local.minute());
    }
    if let (Some(sunrise), Some(sunset)) = (day.sunrise, day.sunset) {
        let minutes = (sunset - sunrise).num_minutes();
        let hours = minutes / 60;
        let mins = minutes % 60;
        tokens.push("lead_daylight_dur".to_owned());
        if hours > 0 {
            push_integer(tokens, hours, Gender::Masculine);
            tokens.push(speech::unit_token_for_integer(Unit::Hour, hours));
        }
        if mins > 0 {
            push_integer(tokens, mins, Gender::Feminine);
            tokens.push(speech::unit_token_for_integer(Unit::Minute, mins));
        }
    }
}

fn build_holiday_today(input: &ReportInput<'_>, options: &ReportOptions, tokens: &mut Vec<String>) {
    if input.holidays.is_empty() {
        tokens.push("holiday_none".to_owned());
    } else {
        tokens.push("lead_holiday_today".to_owned());
        for holiday in input.holidays.iter().take(options.max_holidays) {
            tokens.push(holiday.token.clone());
        }
    }
}

fn evening_temperature(
    forecast: Option<&ForecastSnapshot>,
    now: DateTime<Utc>,
    utc_offset_seconds: i32,
) -> Option<f32> {
    let forecast = forecast?;
    let local = local_time(now, utc_offset_seconds)?;
    let today = local.date_naive();

    let mut best: Option<f32> = None;
    for hour in &forecast.hourly {
        let hour_local = local_time(hour.at, utc_offset_seconds)?;
        if hour_local.date_naive() == today && (18..=21).contains(&hour_local.hour()) {
            best = hour.temperature_c;
        }
    }
    if best.is_some() {
        return best;
    }
    forecast
        .daily
        .iter()
        .find(|day| day.date == today)
        .and_then(|day| day.temperature_max_c)
}

fn today_max_temp(forecast: Option<&ForecastSnapshot>, today: chrono::NaiveDate) -> Option<f32> {
    forecast
        .and_then(|f| f.daily.iter().find(|d| d.date == today))
        .and_then(|d| d.temperature_max_c)
}

fn evening_precipitation(
    forecast: Option<&ForecastSnapshot>,
    utc_offset_seconds: i32,
    today: chrono::NaiveDate,
) -> f32 {
    let Some(forecast) = forecast else {
        return 0.0;
    };
    let mut sum = 0.0;
    let mut found_hourly = false;
    for hour in &forecast.hourly {
        let Some(hour_local) = local_time(hour.at, utc_offset_seconds) else {
            continue;
        };
        if hour_local.date_naive() == today && (18..=23).contains(&hour_local.hour()) {
            found_hourly = true;
            if let Some(p) = hour.precipitation_mm {
                sum += p;
            }
        }
    }
    if found_hourly {
        return sum;
    }
    forecast
        .daily
        .iter()
        .find(|day| day.date == today)
        .and_then(|day| day.precipitation_sum_mm)
        .unwrap_or(0.0)
}

fn push_precipitation_mm(tokens: &mut Vec<String>, mm: f32) {
    let tenths = to_tenths(mm);
    if tenths == 0 {
        return;
    }
    push_tenths(tokens, tenths);
    tokens.push(speech::unit_token_for_tenths(Unit::Millimetre, tenths));
}

fn local_time(
    now: DateTime<Utc>,
    utc_offset_seconds: i32,
) -> Option<DateTime<chrono::FixedOffset>> {
    let offset = chrono::FixedOffset::east_opt(utc_offset_seconds)?;
    Some(now.with_timezone(&offset))
}

fn local_date(now: DateTime<Utc>, utc_offset_seconds: i32) -> chrono::NaiveDate {
    local_time(now, utc_offset_seconds)
        .map(|time| time.date_naive())
        .unwrap_or_else(|| now.date_naive())
}

fn current_hour(forecast: &ForecastSnapshot, now: DateTime<Utc>) -> Option<&HourlyForecast> {
    forecast
        .hourly
        .iter()
        .find(|hour| hour.at <= now && now < hour.at + Duration::hours(1))
}

pub(crate) fn push_clock_hm(tokens: &mut Vec<String>, hour: u32, minute: u32) {
    push_integer(tokens, hour as i64, Gender::Masculine);
    tokens.push(speech::unit_token_for_integer(Unit::Hour, hour as i64));
    if minute > 0 {
        push_integer(tokens, minute as i64, Gender::Feminine);
        tokens.push(speech::unit_token_for_integer(Unit::Minute, minute as i64));
    }
}

fn push_current_time(tokens: &mut Vec<String>, hour: u32, minute: u32) {
    tokens.push("lead_time_now".to_owned());
    push_clock_hm(tokens, hour, minute);
}

fn push_temperature(
    tokens: &mut Vec<String>,
    lead: &'static str,
    celsius: f32,
    options: &ReportOptions,
) {
    tokens.push(lead.to_owned());
    push_temperature_value(tokens, celsius, options);
}

fn push_temperature_value(tokens: &mut Vec<String>, celsius: f32, options: &ReportOptions) {
    if options.detailed {
        let tenths = to_tenths(celsius);
        push_tenths(tokens, tenths);
        tokens.push(speech::unit_token_for_tenths(Unit::Degree, tenths));
    } else {
        let value = celsius.round() as i64;
        push_integer(tokens, value, Gender::Masculine);
        tokens.push(speech::unit_token_for_integer(Unit::Degree, value));
    }
}

pub(crate) fn push_pressure(
    tokens: &mut Vec<String>,
    lead: &'static str,
    pressure_hpa: f32,
    options: &ReportOptions,
) {
    tokens.push(lead.to_owned());
    match options.pressure_unit {
        PressureUnit::Pascal => {
            let value = (pressure_hpa * 100.0).round() as i64;
            push_integer(tokens, value, Gender::Masculine);
            tokens.push(speech::unit_token_for_integer(Unit::Pascal, value));
        }
        PressureUnit::Hectopascal => {
            let value = pressure_hpa.round() as i64;
            push_integer(tokens, value, Gender::Masculine);
            tokens.push(speech::unit_token_for_integer(Unit::Hectopascal, value));
        }
        PressureUnit::Kilopascal => {
            let tenths = to_tenths(pressure_hpa / 10.0);
            push_tenths(tokens, tenths);
            tokens.push(speech::unit_token_for_tenths(Unit::Kilopascal, tenths));
        }
        PressureUnit::MillimetreOfMercury => {
            let value = (pressure_hpa * 0.750_061_6).round() as i64;
            push_integer(tokens, value, Gender::Masculine);
            tokens.push(speech::unit_token_for_integer(
                Unit::MillimetreOfMercury,
                value,
            ));
        }
    }
}

fn push_integer_with_unit(tokens: &mut Vec<String>, lead: &'static str, value: i64, unit: Unit) {
    tokens.push(lead.to_owned());
    push_integer(tokens, value, Gender::Masculine);
    tokens.push(speech::unit_token_for_integer(unit, value));
}

fn push_integer(tokens: &mut Vec<String>, value: i64, gender: Gender) {
    if let Ok(parts) = speech::integer_tokens(value, gender) {
        tokens.extend(parts.into_iter().map(str::to_owned));
    }
}

fn push_tenths(tokens: &mut Vec<String>, tenths: i64) {
    if let Ok(parts) = speech::tenths_tokens(tenths, Gender::Masculine) {
        tokens.extend(parts.into_iter().map(str::to_owned));
    }
}

fn push_tenths_with_unit(tokens: &mut Vec<String>, lead: &'static str, tenths: i64, unit: Unit) {
    tokens.push(lead.to_owned());
    push_tenths(tokens, tenths);
    tokens.push(speech::unit_token_for_tenths(unit, tenths));
}

pub(crate) fn to_tenths(value: f32) -> i64 {
    (value * 10.0).round() as i64
}

fn dow_acc_token(weekday: chrono::Weekday) -> String {
    match weekday.number_from_monday() {
        1 => "dow_acc_1",
        2 => "dow_acc_2",
        3 => "dow_acc_3",
        4 => "dow_acc_4",
        5 => "dow_acc_5",
        6 => "dow_acc_6",
        7 => "dow_acc_7",
        _ => unreachable!("weekday is 1..=7"),
    }
    .to_owned()
}

fn avg(values: &[f32]) -> Option<f32> {
    if values.is_empty() {
        None
    } else {
        Some(values.iter().sum::<f32>() / values.len() as f32)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{DailyForecast, ForecastFreshness, HourlyForecast};
    use chrono::{NaiveDate, TimeZone};

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 5, 12, 30, 0).unwrap()
    }

    fn forecast() -> ForecastSnapshot {
        let at = Utc.with_ymd_and_hms(2026, 11, 5, 12, 0, 0).unwrap();
        ForecastSnapshot {
            kp_index: None,
            schema_version: 1,
            fetched_at: now(),
            valid_from: Utc.with_ymd_and_hms(2026, 11, 5, 0, 0, 0).unwrap(),
            valid_until: Utc.with_ymd_and_hms(2026, 11, 12, 0, 0, 0).unwrap(),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "open-meteo".to_owned(),
            hourly: vec![HourlyForecast {
                at,
                temperature_c: Some(-3.0),
                relative_humidity_pct: Some(80.0),
                apparent_temperature_c: Some(-8.4),
                precipitation_mm: Some(0.0),
                precipitation_probability_pct: Some(40.0),
                snowfall_cm: Some(0.0),
                weather_code: Some(0),
                wind_speed_kmh: Some(18.0),
                wind_gusts_kmh: Some(36.0),
                pressure_msl_hpa: Some(1013.0),
                soil_temperature_0cm_c: None,
                soil_moisture_0_1cm: None,
                snow_depth_cm: None,
                visibility_m: None,
                uv_index: None,
            }],
            daily: (0..7)
                .map(|offset| DailyForecast {
                    date: NaiveDate::from_ymd_opt(2026, 11, 5).unwrap() + Duration::days(offset),
                    weather_code: Some(0),
                    temperature_min_c: Some(-6.0 - offset as f32),
                    temperature_max_c: Some(-1.0 - offset as f32),
                    precipitation_sum_mm: if offset == 1 { Some(1.2) } else { Some(0.0) },
                    precipitation_probability_max_pct: Some(10.0),
                    snowfall_sum_cm: if offset == 2 { Some(3.0) } else { Some(0.0) },
                    sunrise: None,
                    sunset: None,
                    uv_index_max: None,
                })
                .collect(),
        }
    }

    #[test]
    fn apparent_temperature_wind_chill_when_cold_and_windy() {
        let apparent = compute_apparent_temperature_c(-10.0, Some(20.0), Some(70.0));
        // Wind chill dominates: colder than plain temperature.
        assert!(apparent < -10.0);
    }

    #[test]
    fn apparent_temperature_steadman_when_not_windy() {
        let apparent = compute_apparent_temperature_c(20.0, Some(5.0), Some(60.0));
        assert!((apparent - 20.0).abs() < 5.0);
    }

    #[test]
    fn apparent_temperature_steadman_fallback_below_wind_threshold() {
        let temp: f32 = 20.0;
        let rh: f32 = 60.0;
        let e = crate::report::actual_vapor_pressure_hpa(temp, rh, None);
        let expected = temp + 0.33 * (e - 10.0) - 0.70 * (4.0 / 3.6);
        assert!(
            (compute_apparent_temperature_c(temp, Some(4.0), Some(rh)) - expected).abs() < 0.001
        );
    }

    #[test]
    fn apparent_temperature_no_jump_in_transition_band() {
        // Шаг 0.05° вокруг границы зон: максимум скачка между соседними
        // точками не должен превышать вложенную погрешность шага.
        let step = 0.05f32;
        let mut prev = Some(compute_apparent_temperature_c(6.0, Some(15.0), Some(60.0)));
        let mut temp = 6.0;
        while temp < 14.0 {
            temp += step;
            let current = compute_apparent_temperature_c(temp, Some(15.0), Some(60.0));
            if let Some(previous) = prev {
                assert!(
                    (current - previous).abs() < step * 2.0,
                    "jump {} -> {} at {}",
                    previous,
                    current,
                    temp
                );
            }
            prev = Some(current);
        }
        // Внутри зоны склейки значение строго между WC и Стедманом.
        let wc = wind_chill_cold_zone(10.0, 15.0, 50.0);
        let stead_t = 10.0 + 0.33 * (6.146 - 10.0) - 0.70 * (15.0 / 3.6);
        let blended = compute_apparent_temperature_c(10.0, Some(15.0), Some(50.0));
        assert!((blended - 0.5 * (wc + stead_t)).abs() < 0.05);
    }

    #[test]
    fn current_summary_excludes_network_and_holidays() {
        let forecast = forecast();
        let outdoor = OutdoorReading {
            temperature_c: -4.0,
            sampled_at: now(),
        };
        let indoor = IndoorReading {
            temperature_c: 21.5,
            relative_humidity_pct: 45.0,
            pressure_hpa: 1013.2,
            sampled_at: now(),
        };
        let holidays = [HolidayEvent {
            title: "Праздник".to_owned(),
            token: "hol_test".to_owned(),
        }];
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: Some(&outdoor),
            indoor: Some(&indoor),
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Missing,
            holidays: &holidays,
            baro_trend: None,
        };

        let tokens = build_report(
            &input,
            &ReportOptions::default(),
            ReportIntent::CurrentSummary,
        );

        assert!(
            !tokens
                .iter()
                .any(|t| t == "status_online_ok" || t == "status_offline_mode")
        );
        assert!(
            !tokens
                .iter()
                .any(|t| t == "lead_holiday_today" || t == "holiday_none" || t == "hol_test")
        );
        assert!(tokens.contains(&"lead_temp_out".to_owned()));
        assert!(tokens.contains(&"lead_temp_feels".to_owned()));
        assert!(tokens.contains(&"lead_temp_in".to_owned()));
        assert!(tokens.contains(&"lead_press_pa".to_owned()));
    }

    #[test]
    fn holiday_today_intent_only() {
        let input = ReportInput {
            now: now(),
            connected: false,
            outdoor: None,
            indoor: None,
            forecast: None,
            freshness: ForecastFreshness::Missing,
            holidays: &[HolidayEvent {
                title: "Праздник".to_owned(),
                token: "hol_test".to_owned(),
            }],
            baro_trend: None,
        };

        let tokens = build_report(
            &input,
            &ReportOptions::default(),
            ReportIntent::HolidayToday,
        );
        assert_eq!(tokens.first().unwrap(), "lead_holiday_today");
        assert_eq!(tokens.last().unwrap(), "hol_test");

        let empty = ReportInput {
            holidays: &[],
            ..input
        };
        let tokens = build_report(
            &empty,
            &ReportOptions::default(),
            ReportIntent::HolidayToday,
        );
        assert_eq!(tokens, vec!["holiday_none".to_owned()]);

        // Current summary never mentions holidays.
        let tokens = build_report(
            &input,
            &ReportOptions::default(),
            ReportIntent::CurrentSummary,
        );
        assert!(
            !tokens
                .iter()
                .any(|t| t == "lead_holiday_today" || t == "hol_test" || t == "holiday_none")
        );
    }

    #[test]
    fn pressure_units_are_spoken_correctly() {
        let indoor = IndoorReading {
            temperature_c: 21.0,
            relative_humidity_pct: 45.0,
            pressure_hpa: 1013.2,
            sampled_at: now(),
        };
        let input = ReportInput {
            now: now(),
            connected: false,
            outdoor: None,
            indoor: Some(&indoor),
            forecast: None,
            freshness: ForecastFreshness::Missing,
            holidays: &[],
            baro_trend: None,
        };

        let pascal = build_report(
            &input,
            &ReportOptions {
                pressure_unit: PressureUnit::Pascal,
                ..ReportOptions::default()
            },
            ReportIntent::CurrentSummary,
        );
        assert!(pascal.iter().any(|t| t == "unit_pa_5_0")); // 101320 Pa -> many pascals
        assert!(!pascal.iter().any(|t| t.starts_with("unit_hpa")));

        let hpa = build_report(
            &input,
            &ReportOptions {
                pressure_unit: PressureUnit::Hectopascal,
                ..ReportOptions::default()
            },
            ReportIntent::CurrentSummary,
        );
        assert!(hpa.iter().any(|t| t.starts_with("unit_hpa")));

        let kpa = build_report(
            &input,
            &ReportOptions {
                pressure_unit: PressureUnit::Kilopascal,
                ..ReportOptions::default()
            },
            ReportIntent::CurrentSummary,
        );
        assert!(kpa.iter().any(|t| t.starts_with("unit_kpa")));

        let mmhg = build_report(
            &input,
            &ReportOptions {
                pressure_unit: PressureUnit::MillimetreOfMercury,
                ..ReportOptions::default()
            },
            ReportIntent::CurrentSummary,
        );
        assert!(mmhg.iter().any(|t| t.starts_with("unit_mmhg")));
    }

    #[test]
    fn when_frost_reports_nearest_freezing_day() {
        let forecast = forecast();
        let input = ReportInput {
            now: now(),
            connected: false,
            outdoor: None,
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Missing,
            holidays: &[],
            baro_trend: None,
        };
        // Nov 5 min -6 < 0 -> already now.
        let tokens = build_report(&input, &ReportOptions::default(), ReportIntent::WhenFrost);
        assert!(tokens.contains(&"frost_already_now".to_owned()));
    }

    #[test]
    fn when_stable_plus_reports_first_all_positive_day() {
        let mut forecast = forecast();
        // Make every day from Nov 7 onward above zero.
        for day in forecast.daily.iter_mut().skip(2) {
            day.temperature_min_c = Some(1.0);
        }
        let input = ReportInput {
            now: now(),
            connected: false,
            outdoor: None,
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Missing,
            holidays: &[],
            baro_trend: None,
        };
        let tokens = build_report(
            &input,
            &ReportOptions::default(),
            ReportIntent::WhenStablePlus,
        );
        assert!(tokens.contains(&"stable_plus_found_lead".to_owned()));
        assert!(tokens.iter().any(|t| t.starts_with("dow_acc_")));
    }

    #[test]
    fn ski_conditions_reports_snow_or_zero() {
        let mut forecast = forecast();
        forecast.hourly[0].snow_depth_cm = Some(12.0);
        let input = ReportInput {
            now: now(),
            connected: false,
            outdoor: None,
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Missing,
            holidays: &[],
            baro_trend: None,
        };
        let tokens = build_report(
            &input,
            &ReportOptions::default(),
            ReportIntent::SkiConditions,
        );
        assert!(tokens.contains(&"lead_snow_depth".to_owned()));
        assert!(tokens.iter().any(|t| t.starts_with("ski_cond_")));
    }

    #[test]
    fn astronomy_sun_reports_times() {
        let mut forecast = forecast();
        forecast.daily[0].sunrise = Some(Utc.with_ymd_and_hms(2026, 11, 5, 3, 30, 0).unwrap());
        forecast.daily[0].sunset = Some(Utc.with_ymd_and_hms(2026, 11, 5, 12, 10, 0).unwrap());
        let input = ReportInput {
            now: now(),
            connected: false,
            outdoor: None,
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Missing,
            holidays: &[],
            baro_trend: None,
        };
        let tokens = build_report(
            &input,
            &ReportOptions::default(),
            ReportIntent::AstronomySun,
        );
        assert!(tokens.contains(&"lead_sunrise".to_owned()));
        assert!(tokens.contains(&"lead_sunset".to_owned()));
        assert!(tokens.contains(&"lead_daylight_dur".to_owned()));
    }
}
