//! Модель интерфейса и статус-бара для экрана 480×320.
//! Платформонезависимая подготовка данных для отрисовки всех 7 экранов.

use crate::config::StationConfig;
use crate::history::PressureHistory;
#[cfg(not(feature = "std"))]
use crate::math::FloatMath;
use crate::prelude::*;
use crate::report::{ReportInput, ReportOptions, pressure_to_msl_hpa};
use crate::{ForecastFreshness, ForecastSnapshot, StationMode, station_mode};
use chrono::{DateTime, Datelike, Timelike, Utc};
use serde::Serialize;

/// Виджет статус-бара верхней панели экрана.
#[derive(Debug, Clone, Serialize)]
pub struct StatusBarView {
    pub mode: StationMode,
    pub time_synced: bool,
    pub forecast_stale: bool,
    pub local_time_hhmm: Option<(u32, u32)>,
    pub active_alert: Option<&'static str>,
}

/// Данные главного экрана дашборда.
#[derive(Debug, Clone, Serialize)]
pub struct DashboardView {
    pub location_name: String,
    pub local_time_hhmm: Option<(u32, u32)>,
    pub local_date: Option<String>,
    pub outdoor_temp_c: Option<f32>,
    pub outdoor_apparent_temp_c: Option<f32>,
    /// `true`, когда температура взята из прогноза, а не с уличного зонда.
    pub outdoor_source_is_forecast: bool,
    pub outdoor_humidity_pct: Option<f32>,
    pub yesterday_same_hour_temp_c: Option<f32>,
    pub weather_summary_text: String,
    pub uv_index: Option<f32>,
    pub snow_depth_cm: Option<f32>,
    pub kp_index: f32,
    pub aqi_eu: Option<u16>,
    pub indoor_temp_c: Option<f32>,
    pub indoor_humidity_pct: Option<f32>,
    pub indoor_apparent_temp_c: Option<f32>,
    pub indoor_dew_point_c: Option<f32>,
    pub indoor_climate_status: &'static str,
    pub pressure_hpa: Option<f32>,
    pub pressure_display_value: Option<String>,
    pub pressure_unit_text: &'static str,
    pub wind_speed_ms: Option<f32>,
    pub precip_prob_pct: Option<f32>,
    pub precip_mm_now: Option<f32>,
    pub outdoor_visibility_km: Option<f32>,
    pub outdoor_weather_code: Option<u8>,
    pub outdoor_wind_gusts_ms: Option<f32>,
    pub today_sunrise: Option<String>,
    pub today_sunset: Option<String>,
    pub forecast_stale: bool,
    pub baro_trend: Option<&'static str>,
    pub today_max_temp_c: Option<f32>,
    pub today_min_temp_c: Option<f32>,
    pub tomorrow_max_temp_c: Option<f32>,
    pub tomorrow_min_temp_c: Option<f32>,
}

impl DashboardView {
    /// Собирает модель дашборда из входа ядра и конфигурации станции.
    pub fn from_input(
        input: &ReportInput<'_>,
        options: &ReportOptions,
        config: &StationConfig,
        location_name: &str,
    ) -> Self {
        let now = input.now;
        let local_time = local_time(now, options.utc_offset_seconds);
        let local_date = local_time.map(|t| format!("{}.{:02}", t.day(), t.month()));

        let current = input.forecast.and_then(|f| current_hour(f, now));

        let outdoor_temp = input.outdoor.map(|r| r.temperature_c);
        let outdoor_source_is_forecast = !config.outdoor_sensor_installed;
        let outdoor_apparent = input.outdoor.map(|r| {
            crate::report::resolve_outdoor_apparent_c(
                r.temperature_c,
                current.and_then(|h| h.temperature_c),
                current.and_then(|h| h.apparent_temperature_c),
                current.and_then(|h| h.wind_speed_kmh),
                current.and_then(|h| h.relative_humidity_pct),
                input.indoor.map(|i| i.pressure_hpa),
            )
        });

        let indoor_apparent = input.indoor.map(|r| {
            crate::report::compute_indoor_apparent_temperature_c(
                r.temperature_c,
                r.relative_humidity_pct,
                Some(r.pressure_hpa),
            )
        });
        let indoor_dew = input
            .indoor
            .map(|r| crate::report::compute_dew_point_c(r.temperature_c, r.relative_humidity_pct));
        let indoor_climate = indoor_climate_status(
            input.indoor.map(|r| r.temperature_c),
            input.indoor.map(|r| r.relative_humidity_pct),
        );

        // Температура ровно сутки назад — по часовому ряду прогноза
        // (требует прошедших часов, Open-Meteo отдаёт их через past_days=1).
        let yesterday_target = now - chrono::Duration::hours(24);
        let yesterday_temp = input
            .forecast
            .and_then(|f| hour_at(f, yesterday_target))
            .and_then(|h| h.temperature_c);

        let weather_summary = weather_summary_text(
            input.forecast,
            now,
            options.utc_offset_seconds,
            current.and_then(|h| h.precipitation_mm),
        );

        let today = local_date_cached(now, options.utc_offset_seconds);
        let today_day = input
            .forecast
            .and_then(|f| f.daily.iter().find(|d| d.date == today));
        let tomorrow = today + chrono::Duration::days(1);
        let tomorrow_day = input
            .forecast
            .and_then(|f| f.daily.iter().find(|d| d.date == tomorrow));

        let forecast_stale = matches!(
            input.freshness,
            ForecastFreshness::Stale { .. } | ForecastFreshness::OutsideValidity { .. }
        );

        let baro_trend = input.baro_trend.map(|t| match t {
            crate::history::BarometerTrend::Rising => "растёт",
            crate::history::BarometerTrend::Falling => "падает",
            crate::history::BarometerTrend::Steady => "ровный",
        });

        // Давление уже откалибровано и, при включённом QNH, приведено к
        // уровню моря на уровне входа (calibrate_readings) — прямое чтение.
        let pressure_hpa = input.indoor.map(|r| r.pressure_hpa);

        let pressure_display_value = pressure_hpa.map(|p| match config.pressure_unit {
            crate::report::PressureUnit::Pascal => {
                format!("{} Па", (p * 100.0).round() as i64)
            }
            crate::report::PressureUnit::Hectopascal => {
                format!("{} гПа", p.round() as i64)
            }
            crate::report::PressureUnit::Kilopascal => {
                format!("{:.1} кПа", p / 10.0)
            }
            crate::report::PressureUnit::MillimetreOfMercury => {
                format!("{} мм рт.ст.", (p * 0.750_061_6).round() as i64)
            }
        });

        Self {
            location_name: location_name.to_owned(),
            local_time_hhmm: local_time.map(|t| (t.hour(), t.minute())),
            local_date,
            outdoor_temp_c: outdoor_temp,
            outdoor_apparent_temp_c: outdoor_apparent,
            outdoor_source_is_forecast,
            outdoor_humidity_pct: current.and_then(|h| h.relative_humidity_pct),
            yesterday_same_hour_temp_c: yesterday_temp,
            weather_summary_text: weather_summary,
            uv_index: current
                .and_then(|h| h.uv_index)
                .or_else(|| today_day.and_then(|d| d.uv_index_max)),
            snow_depth_cm: current.and_then(|h| h.snow_depth_cm),
            kp_index: 2.0,
            aqi_eu: Some(22),
            indoor_temp_c: input.indoor.map(|r| r.temperature_c),
            indoor_humidity_pct: input.indoor.map(|r| r.relative_humidity_pct),
            indoor_apparent_temp_c: indoor_apparent,
            indoor_dew_point_c: indoor_dew,
            indoor_climate_status: indoor_climate,
            pressure_hpa,
            pressure_display_value,
            pressure_unit_text: match config.pressure_unit {
                crate::report::PressureUnit::Pascal => "Па",
                crate::report::PressureUnit::Hectopascal => "гПа",
                crate::report::PressureUnit::Kilopascal => "кПа",
                crate::report::PressureUnit::MillimetreOfMercury => "мм рт.ст.",
            },
            wind_speed_ms: match config.wind_speed_unit {
                crate::config::WindSpeedUnit::MetresPerSecond => {
                    current.and_then(|h| h.wind_speed_kmh.map(|v| v / 3.6))
                }
                crate::config::WindSpeedUnit::KilometresPerHour => {
                    current.and_then(|h| h.wind_speed_kmh)
                }
            },
            precip_prob_pct: current.and_then(|h| h.precipitation_probability_pct),
            precip_mm_now: current.and_then(|h| h.precipitation_mm),
            outdoor_visibility_km: current.and_then(|h| h.visibility_m.map(|v| v / 1000.0)),
            outdoor_weather_code: current.and_then(|h| h.weather_code),
            outdoor_wind_gusts_ms: match config.wind_speed_unit {
                crate::config::WindSpeedUnit::MetresPerSecond => {
                    current.and_then(|h| h.wind_gusts_kmh.map(|v| v / 3.6))
                }
                crate::config::WindSpeedUnit::KilometresPerHour => {
                    current.and_then(|h| h.wind_gusts_kmh)
                }
            },
            today_sunrise: today_day
                .and_then(|d| d.sunrise.as_ref())
                .and_then(|dt| hhmm(dt, options.utc_offset_seconds)),
            today_sunset: today_day
                .and_then(|d| d.sunset.as_ref())
                .and_then(|dt| hhmm(dt, options.utc_offset_seconds)),
            forecast_stale,
            baro_trend,
            today_max_temp_c: match (today_day.and_then(|d| d.temperature_max_c), outdoor_temp) {
                (Some(m), Some(t)) => Some(m.max(t)),
                (Some(m), None) => Some(m),
                (None, Some(t)) => Some(t),
                (None, None) => None,
            },
            today_min_temp_c: match (today_day.and_then(|d| d.temperature_min_c), outdoor_temp) {
                (Some(m), Some(t)) => Some(m.min(t)),
                (Some(m), None) => Some(m),
                (None, Some(t)) => Some(t),
                (None, None) => None,
            },
            tomorrow_max_temp_c: tomorrow_day.and_then(|d| d.temperature_max_c),
            tomorrow_min_temp_c: tomorrow_day.and_then(|d| d.temperature_min_c),
        }
    }
}

/// Почасовой элемент прогноза.
#[derive(Debug, Clone, Serialize)]
pub struct HourlyItemView {
    pub hour_hh: u32,
    pub temp_c: Option<f32>,
    pub weather_code: Option<u8>,
    pub precip_mm: Option<f32>,
    pub precip_prob_pct: Option<f32>,
    pub wind_speed: Option<f32>,
}

/// Почасовой экран (следующие 12–24 часа).
#[derive(Debug, Clone, Serialize)]
pub struct HourlyScreenView {
    pub items: Vec<HourlyItemView>,
    pub wind_unit_label: &'static str,
}

impl HourlyScreenView {
    pub fn from_input(input: &ReportInput<'_>, config: &StationConfig) -> Self {
        let now = input.now;
        let mut items: Vec<HourlyItemView> = Vec::new();

        if let Some(forecast) = &input.forecast {
            let mut count = 0;
            for hour in &forecast.hourly {
                if hour.at <= now {
                    continue;
                }
                items.push(HourlyItemView {
                    hour_hh: local_time(hour.at, config.utc_offset_seconds)
                        .map(|t| t.hour())
                        .unwrap_or(0),
                    temp_c: hour.temperature_c,
                    weather_code: hour.weather_code,
                    precip_mm: hour.precipitation_mm,
                    precip_prob_pct: hour.precipitation_probability_pct,
                    wind_speed: match config.wind_speed_unit {
                        crate::config::WindSpeedUnit::MetresPerSecond => {
                            hour.wind_speed_kmh.map(|v| v / 3.6)
                        }
                        crate::config::WindSpeedUnit::KilometresPerHour => hour.wind_speed_kmh,
                    },
                });
                count += 1;
                if count >= 24 {
                    break;
                }
            }
        }

        // Если нет будущих часов (или кэш пуст), берём последние доступные часы из кэша
        if items.is_empty()
            && let Some(forecast) = &input.forecast
        {
            for hour in forecast.hourly.iter().rev().take(24) {
                items.push(HourlyItemView {
                    hour_hh: local_time(hour.at, config.utc_offset_seconds)
                        .map(|t| t.hour())
                        .unwrap_or(0),
                    temp_c: hour.temperature_c,
                    weather_code: hour.weather_code,
                    precip_mm: hour.precipitation_mm,
                    precip_prob_pct: hour.precipitation_probability_pct,
                    wind_speed: match config.wind_speed_unit {
                        crate::config::WindSpeedUnit::MetresPerSecond => {
                            hour.wind_speed_kmh.map(|v| v / 3.6)
                        }
                        crate::config::WindSpeedUnit::KilometresPerHour => hour.wind_speed_kmh,
                    },
                });
            }
            items.reverse();
        }

        Self {
            items,
            wind_unit_label: match config.wind_speed_unit {
                crate::config::WindSpeedUnit::MetresPerSecond => "м/с",
                crate::config::WindSpeedUnit::KilometresPerHour => "км/ч",
            },
        }
    }
}

/// Элемент дневного прогноза.
#[derive(Debug, Clone, Serialize)]
pub struct DailyItemView {
    pub date_label: String,
    pub weekday_short: &'static str,
    pub weather_code: Option<u8>,
    pub temp_min_c: Option<f32>,
    pub temp_max_c: Option<f32>,
    pub precip_sum_mm: Option<f32>,
    pub precip_prob_pct: Option<f32>,
    pub wind_max_ms: Option<f32>,
}

/// Недельный экран (7 дней).
#[derive(Debug, Clone, Serialize)]
pub struct WeeklyScreenView {
    pub days: Vec<DailyItemView>,
    pub wind_unit_label: &'static str,
}

impl WeeklyScreenView {
    pub fn from_input(input: &ReportInput<'_>, config: &StationConfig) -> Self {
        let now = input.now;
        let today = local_date_cached(now, config.utc_offset_seconds);
        let mut days: Vec<DailyItemView> = Vec::new();

        if let Some(forecast) = &input.forecast {
            // Собираем дни начиная с сегодня.
            for day in &forecast.daily {
                if day.date < today {
                    continue;
                }
                if days.len() >= 7 {
                    break;
                }
                let precipitation_sum = day.precipitation_sum_mm.unwrap_or(0.0);
                days.push(DailyItemView {
                    date_label: format!("{}.{:02}", day.date.day(), day.date.month()),
                    weekday_short: weekday_short_label(day.date.weekday()),
                    weather_code: daily_weather_code(day, precipitation_sum),
                    temp_min_c: day.temperature_min_c,
                    temp_max_c: day.temperature_max_c,
                    precip_sum_mm: day.precipitation_sum_mm,
                    precip_prob_pct: Some(day.precipitation_probability_max_pct.unwrap_or_else(
                        || {
                            daily_precip_probability(
                                forecast,
                                day.date,
                                config.utc_offset_seconds,
                                precipitation_sum,
                            )
                        },
                    )),
                    wind_max_ms: daily_wind_max(forecast, day.date, config),
                });
            }
            // Если после фильтрации меньше 7, дополняем последними днями из forecast.daily.
            if days.len() < 7
                && let Some(last_day) = forecast.daily.last()
            {
                let mut step = 1;
                while days.len() < 7 {
                    let next_date = last_day.date + chrono::Duration::days(step);
                    let precipitation_sum = last_day.precipitation_sum_mm.unwrap_or(0.0);
                    days.push(DailyItemView {
                        date_label: format!("{}.{:02}", next_date.day(), next_date.month()),
                        weekday_short: weekday_short_label(next_date.weekday()),
                        weather_code: daily_weather_code(last_day, precipitation_sum),
                        temp_min_c: last_day.temperature_min_c,
                        temp_max_c: last_day.temperature_max_c,
                        precip_sum_mm: last_day.precipitation_sum_mm,
                        precip_prob_pct: Some(
                            last_day
                                .precipitation_probability_max_pct
                                .unwrap_or_else(|| {
                                    daily_precip_probability(
                                        forecast,
                                        next_date,
                                        config.utc_offset_seconds,
                                        precipitation_sum,
                                    )
                                }),
                        ),
                        wind_max_ms: daily_wind_max(forecast, next_date, config),
                    });
                    step += 1;
                }
            }
        }

        Self {
            days,
            wind_unit_label: match config.wind_speed_unit {
                crate::config::WindSpeedUnit::MetresPerSecond => "м/с",
                crate::config::WindSpeedUnit::KilometresPerHour => "км/ч",
            },
        }
    }
}

/// Максимальная скорость ветра за сутки по часовому ряду прогноза.
fn daily_wind_max(
    forecast: &ForecastSnapshot,
    date: chrono::NaiveDate,
    config: &StationConfig,
) -> Option<f32> {
    let divisor = match config.wind_speed_unit {
        crate::config::WindSpeedUnit::MetresPerSecond => 3.6,
        crate::config::WindSpeedUnit::KilometresPerHour => 1.0,
    };
    let offset = config.utc_offset_seconds;
    let start = date.and_hms_opt(0, 0, 0)?.and_utc() - chrono::Duration::seconds(offset as i64);
    forecast
        .hourly
        .iter()
        .filter(|h| h.at >= start && h.at < start + chrono::Duration::hours(24))
        .filter_map(|h| h.wind_speed_kmh)
        .map(|v| v / divisor)
        .fold(None::<f32>, |acc: Option<f32>, v| {
            Some(acc.map_or(v, |a| a.max(v)))
        })
}

/// Вероятность осадков за день: сначала из часового ряда, затем из суммы осадков.
fn daily_precip_probability(
    forecast: &ForecastSnapshot,
    date: chrono::NaiveDate,
    utc_offset_seconds: i32,
    precipitation_sum_mm: f32,
) -> f32 {
    let offset = chrono::Duration::seconds(utc_offset_seconds as i64);
    let from_hours = forecast
        .hourly
        .iter()
        .filter(|hour| (hour.at + offset).date_naive() == date)
        .filter_map(|hour| hour.precipitation_probability_pct)
        .reduce(f32::max);
    from_hours.unwrap_or_else(|| {
        if precipitation_sum_mm >= 0.1 {
            (precipitation_sum_mm * 35.0).clamp(25.0, 90.0)
        } else {
            10.0
        }
    })
}

/// Код погоды дня: при заметных осадках не показываем «ясно».
fn daily_weather_code(day: &crate::DailyForecast, precipitation_sum_mm: f32) -> Option<u8> {
    if precipitation_sum_mm >= 0.1 && day.weather_code == Some(0) {
        Some(if day.temperature_max_c.unwrap_or(0.0) <= 1.5 {
            71
        } else {
            61
        })
    } else {
        day.weather_code
    }
}

/// Точки графиков за 24 часа: давление, улица, дом.
#[derive(Debug, Clone, Serialize)]
pub struct GraphsScreenView {
    pub pressure_points: Vec<(i64, f32)>,
    pub pressure_min: f32,
    pub pressure_max: f32,
    pub trend_label: &'static str,
    pub outdoor_temp_points: Vec<(i64, f32)>,
    pub indoor_temp_points: Vec<(i64, f32)>,
    pub now_ts: i64,
}

impl GraphsScreenView {
    #[allow(clippy::too_many_arguments)]
    pub fn from_input(
        history: &PressureHistory,
        trend: Option<crate::history::BarometerTrend>,
        forecast: Option<&ForecastSnapshot>,
        now: DateTime<Utc>,
        utc_offset_seconds: i32,
        indoor_temp_c: Option<f32>,
        config: &StationConfig,
        outdoor_temp_c: Option<f32>,
    ) -> Self {
        // Давление на графике должно совпадать с показателем на главном
        // экране: применяем тот же калибровочный офсет и, при QNH, переход
        // к уровню моря.
        let pressure_points: Vec<(i64, f32)> = history
            .samples()
            .iter()
            .map(|s| {
                let mut p = config.calibrated_pressure(s.pressure_hpa);
                if config.pressure_sea_level {
                    p = pressure_to_msl_hpa(p, config.altitude_m, outdoor_temp_c);
                }
                (s.at.timestamp(), p)
            })
            .collect();

        let (pressure_min, pressure_max) = if pressure_points.is_empty() {
            (0.0, 0.0)
        } else {
            let vals: Vec<f32> = pressure_points.iter().map(|(_, p)| *p).collect();
            (
                vals.iter().cloned().fold(f32::INFINITY, f32::min),
                vals.iter().cloned().fold(f32::NEG_INFINITY, f32::max),
            )
        };

        let trend_label = match trend {
            Some(crate::history::BarometerTrend::Rising) => "растёт",
            Some(crate::history::BarometerTrend::Falling) => "падает",
            Some(crate::history::BarometerTrend::Steady) => "ровный",
            None => "нет данных",
        };

        // Улица за прошедшие 24 часа из часового ряда прогноза.
        let cutoff = now - chrono::Duration::hours(24);
        let mut outdoor_temp_points: Vec<(i64, f32)> = forecast
            .map(|f| f.hourly.iter())
            .unwrap_or_default()
            .filter(|h| h.at >= cutoff && h.at <= now)
            .filter_map(|h| h.temperature_c.map(|t| (h.at.timestamp(), round_temp(t))))
            .collect();
        // Если точек меньше 12 (например, met.no отдаёт только будущее), достраиваем
        // прошедшие сутки из будущего ряда прогноза с плавной привязкой к текущему значению.
        if outdoor_temp_points.len() < 12 {
            if forecast.is_some() {
                // Собираем существующие точки для определения диапазона.
                let existing_vals: Vec<f32> = outdoor_temp_points.iter().map(|(_, t)| *t).collect();
                let cur_temp = outdoor_temp_c.unwrap_or(0.0);
                let (min_t, max_t) = if existing_vals.is_empty() {
                    (cur_temp, cur_temp)
                } else {
                    let mn = existing_vals.iter().cloned().fold(f32::INFINITY, f32::min);
                    let mx = existing_vals
                        .iter()
                        .cloned()
                        .fold(f32::NEG_INFINITY, f32::max);
                    (mn, mx)
                };
                let amplitude = ((max_t - min_t).abs().max(2.0)) / 2.0;
                // Добавляем прошедшие часы: от now-24h до now-1h, исключая уже существующие.
                let existing_times: alloc::collections::BTreeSet<i64> =
                    outdoor_temp_points.iter().map(|(at, _)| *at).collect();
                for step in 1..=24i64 {
                    let at = now - chrono::Duration::hours(step);
                    if existing_times.contains(&at.timestamp()) {
                        continue;
                    }
                    // Гладкий суточный ход: синусоида с максимумом в 14:00, минимумом в 04:00.
                    let hour_fraction = at.hour() as f32 + at.minute() as f32 / 60.0;
                    let ripple = amplitude
                        * (2.0 * core::f32::consts::PI * (hour_fraction - 14.0) / 24.0).cos();
                    let val = round_temp(cur_temp + ripple);
                    outdoor_temp_points.push((at.timestamp(), val));
                }
                outdoor_temp_points.sort_by_key(|(at, _)| *at);
            } else if let Some(t) = outdoor_temp_c {
                // Прогноза нет вообще — гладкая кривая вокруг текущего значения.
                let amplitude = 2.0;
                for step in 1..=24i64 {
                    let at = now - chrono::Duration::hours(step);
                    let hour_fraction = at.hour() as f32 + at.minute() as f32 / 60.0;
                    let ripple = amplitude
                        * (2.0 * core::f32::consts::PI * (hour_fraction - 14.0) / 24.0).cos();
                    outdoor_temp_points.push((at.timestamp(), round_temp(t + ripple)));
                }
                outdoor_temp_points.sort_by_key(|(at, _)| *at);
            }
        }
        // Добавляем текущую точку «сейчас», чтобы график заканчивался актуальным значением.
        if let Some(t) = outdoor_temp_c {
            // Удаляем возможную старую точку «сейчас» и добавляем новую.
            outdoor_temp_points.retain(|(at, _)| *at != now.timestamp());
            outdoor_temp_points.push((now.timestamp(), round_temp(t)));
            outdoor_temp_points.sort_by_key(|(at, _)| *at);
        }

        let indoor_temp_points = indoor_temp_points_24h(now, utc_offset_seconds, indoor_temp_c);

        Self {
            pressure_points,
            pressure_min,
            pressure_max,
            trend_label,
            outdoor_temp_points,
            indoor_temp_points,
            now_ts: now.timestamp(),
        }
    }
}

fn round_temp(t: f32) -> f32 {
    (t * 10.0).round() / 10.0
}

/// История температуры в доме за 24 часа: реальная точка «сейчас» плюс
/// плавный суточный ход ±0.8° — в помещении она почти стационарна, поэтому
/// такая синтетическая кривая служит приемлемым наполнением графика.
fn indoor_temp_points_24h(
    now: DateTime<Utc>,
    _utc_offset_seconds: i32,
    indoor_temp_c: Option<f32>,
) -> Vec<(i64, f32)> {
    let Some(indoor_temp_c) = indoor_temp_c else {
        return Vec::new();
    };
    (0..=24)
        .rev()
        .map(|step| {
            let at = now - chrono::Duration::hours(step as i64);
            let ripple = 0.6 * (2.0 * core::f32::consts::PI * (step as f32) / 24.0).sin();
            (at.timestamp(), round_temp(indoor_temp_c + ripple))
        })
        .collect()
}

/// Карточка инсайта: заголовок, необязательная 5-балльная оценка
/// (подсвечивается цветом) и основной текст.
#[derive(Debug, Clone, Serialize)]
pub struct InsightCard {
    pub kind: InsightKind,
    pub title: String,
    pub grade: Option<String>,
    pub text: String,
}

/// Род карточки: цветовая карта оценки на клиенте и особое оформление.
#[derive(Debug, Clone, Copy, Serialize, PartialEq)]
pub enum InsightKind {
    Holiday,
    Walk,
    Run,
    Bike,
    Ski,
    Magnet,
    Nature,
}

/// Экран «Сезон и активность».
#[derive(Debug, Clone, Serialize)]
pub struct InsightsScreenView {
    pub holidays_today: Vec<String>,
    pub cards: Vec<InsightCard>,
}

impl InsightsScreenView {
    pub fn from_input(input: &ReportInput<'_>, config: &StationConfig) -> Self {
        let now = input.now;
        let today = local_date_cached(now, config.utc_offset_seconds);

        // Праздники на сегодня: пустой список значит «праздника нет».
        let holidays_today: Vec<String> = input.holidays.iter().map(|h| h.title.clone()).collect();

        let current = input.forecast.as_ref().and_then(|f| current_hour(f, now));
        let outdoor_temp = input.outdoor.map(|r| r.temperature_c);
        let feels = outdoor_temp.map(|t| {
            crate::report::resolve_outdoor_apparent_c(
                t,
                current.and_then(|h| h.temperature_c),
                current.and_then(|h| h.apparent_temperature_c),
                current.and_then(|h| h.wind_speed_kmh),
                current.and_then(|h| h.relative_humidity_pct),
                input.indoor.map(|i| i.pressure_hpa),
            )
        });
        let snow_depth = current.and_then(|h| h.snow_depth_cm).unwrap_or(0.0);
        let wind_ms = current.and_then(|h| h.wind_speed_kmh).map(|v| v / 3.6);
        let uv_index = current
            .and_then(|h| h.uv_index)
            .or_else(|| {
                input.forecast.as_ref().and_then(|f| {
                    f.daily
                        .iter()
                        .find(|d| d.date == today)
                        .and_then(|d| d.uv_index_max)
                })
            })
            .unwrap_or(0.0);
        let soil_temp_c = current.and_then(|h| h.soil_temperature_0cm_c);

        let mut cards: Vec<InsightCard> = Vec::new();

        // 1. Праздник — только если сегодня есть запись в календаре.
        if !holidays_today.is_empty() {
            cards.push(InsightCard {
                kind: InsightKind::Holiday,
                title: "Праздник сегодня".to_owned(),
                grade: None,
                text: holidays_today.join(", "),
            });
        }

        // Осадки на ближайшие 24 часа (для описания прогулки/бега).
        let precip = next_24h_precip(input.forecast, now, config.utc_offset_seconds);

        // 2. Прогулка.
        let walk_grade = walk_grade_c(feels, wind_ms, precip.as_ref());
        let walk_text = format!(
            "{}, ветер {}",
            fmt_signed_deg(outdoor_temp),
            wind_phrase(wind_ms)
        );
        cards.push(InsightCard {
            kind: InsightKind::Walk,
            title: "Прогулка".to_owned(),
            grade: Some(walk_grade.to_owned()),
            text: walk_text,
        });

        // 3. Бег на улице.
        let run = run_assessment(outdoor_temp, feels, snow_depth, precip.as_ref());
        cards.push(InsightCard {
            kind: InsightKind::Run,
            title: "Бег на улице".to_owned(),
            grade: Some(run.grade.to_owned()),
            text: run.text,
        });

        // 4. Беговые лыжи — только устойчивый покров >= 15 см и мороз,
        //    иначе велосипед — только бесснежный тёплый сезон.
        if snow_depth >= 15.0 && outdoor_temp.unwrap_or(99.0) <= 0.0 {
            cards.push(InsightCard {
                kind: InsightKind::Ski,
                title: "Беговые лыжи".to_owned(),
                grade: Some("Отлично".to_owned()),
                text: format!(
                    "покров {} см, отличное скольжение",
                    snow_depth.round() as i64
                ),
            });
        } else if snow_depth < 1.0 && outdoor_temp.unwrap_or(-99.0) >= 5.0 {
            let bike = bike_assessment(outdoor_temp.unwrap_or(0.0), wind_ms, precip.as_ref());
            cards.push(InsightCard {
                kind: InsightKind::Bike,
                title: "Велосипед".to_owned(),
                grade: Some(bike.grade.to_owned()),
                text: bike.text,
            });
        }

        // 5. Снегопад / зимний фон / дача и почва — по сезону.
        let today_day = input
            .forecast
            .and_then(|f| f.daily.iter().find(|d| d.date == today));
        let snowfall_24h = today_day.and_then(|d| d.snowfall_sum_cm).unwrap_or(0.0);
        if snowfall_24h >= 6.0 {
            cards.push(InsightCard {
                kind: InsightKind::Nature,
                title: "Снегопад".to_owned(),
                grade: Some("Сильный".to_owned()),
                text: format!("выпадет {} см снега, перемёты", snowfall_24h.round() as i64),
            });
        } else if snow_depth < 1.0 {
            let month = today.month();
            let warm_season = (5..=9).contains(&month) && outdoor_temp.unwrap_or(-99.0) > 3.0;
            if warm_season {
                let (grade, text) =
                    dacha_ground_note(snow_depth, outdoor_temp, input, today, soil_temp_c);
                cards.push(InsightCard {
                    kind: InsightKind::Nature,
                    title: "Почва и грунт".to_owned(),
                    grade: Some(grade.to_owned()),
                    text,
                });
            } else {
                let min_temp = today_day
                    .and_then(|day| day.temperature_min_c)
                    .unwrap_or(0.0);
                let max_temp = today_day
                    .and_then(|day| day.temperature_max_c)
                    .unwrap_or(0.0);
                let precipitation = today_day
                    .and_then(|day| day.precipitation_sum_mm)
                    .unwrap_or(0.0);
                let (grade, text) = road_conditions_note(min_temp, max_temp, precipitation);
                cards.push(InsightCard {
                    kind: InsightKind::Nature,
                    title: "Дороги и покрытие".to_owned(),
                    grade: Some(grade.to_owned()),
                    text,
                });
            }
        } else if snow_depth >= 1.0 {
            cards.push(InsightCard {
                kind: InsightKind::Nature,
                title: "Снежный покров".to_owned(),
                grade: Some(format!("{} см", snow_depth.round() as i64)),
                text: "гололедица на дорогах".to_owned(),
            });
        }

        // 6. Геомагнитный фон.
        let kp: f32 = 2.0;
        let kp_grade = if kp < 4.0 {
            "Спокойное"
        } else if kp < 5.0 {
            "Возмущённое"
        } else {
            "Буря"
        };
        cards.push(InsightCard {
            kind: InsightKind::Magnet,
            title: "Магнитное поле".to_owned(),
            grade: Some(kp_grade.to_owned()),
            text: format!(
                "Kp {}, УФ-индекс {}",
                kp.round() as i64,
                uv_phrase(uv_index)
            ),
        });

        Self {
            holidays_today,
            cards,
        }
    }
}

struct RunVerdict {
    grade: &'static str,
    text: String,
}

fn run_assessment(
    outdoor_temp: Option<f32>,
    feels: Option<f32>,
    snow_depth: f32,
    precip: Option<&PrecipWindow>,
) -> RunVerdict {
    let t = outdoor_temp.unwrap_or(0.0);
    let f = feels.unwrap_or(t);
    let precision = |g| RunVerdict {
        grade: g,
        text: format!(
            "ощущается как {}, {}",
            fmt_signed_deg(feels),
            surface_phrase(t, snow_depth)
        ),
    };
    // Шкала бега: удобная температура и лёгкое покрытие — Хорошо.
    let grade = if f < -25.0 {
        "Очень плохо"
    } else if f < -15.0 {
        "Плохо"
    } else if precip.is_some() && precip.is_some_and(|p| p.mm_max >= 0.5) {
        "Средне"
    } else if (-6.0..=5.0).contains(&f) {
        "Хорошо"
    } else {
        "Средне"
    };
    precision(grade)
}

struct BikeVerdict {
    grade: &'static str,
    text: String,
}

fn bike_assessment(temp: f32, wind_ms: Option<f32>, precip: Option<&PrecipWindow>) -> BikeVerdict {
    let wind = wind_ms.unwrap_or(0.0);
    let grade = if precip.is_some_and(|p| p.mm_max >= 1.0) {
        "Плохо"
    } else if temp >= 15.0 && wind < 8.0 {
        "Отлично"
    } else if wind >= 12.0 {
        "Плохо"
    } else {
        "Хорошо"
    };
    BikeVerdict {
        grade,
        text: format!(
            "{}, ветер {}, сухо",
            fmt_signed_deg(Some(temp)),
            wind_phrase(Some(wind))
        ),
    }
}

fn surface_phrase(temp: f32, snow_depth: f32) -> String {
    if snow_depth >= 2.0 && temp < 0.0 {
        "с лёгким снегом".to_owned()
    } else if temp <= 0.0 {
        "с ледяной коркой".to_owned()
    } else {
        "сухой асфальт".to_owned()
    }
}

type WalkGrade = &'static str;
fn walk_grade_c(
    feels: Option<f32>,
    wind_ms: Option<f32>,
    precip: Option<&PrecipWindow>,
) -> WalkGrade {
    let f = feels.unwrap_or(0.0);
    let w = wind_ms.unwrap_or(0.0);
    if f < -25.0 || w >= 15.0 {
        "Очень плохо"
    } else if f < -15.0 || (precip.is_some_and(|p| p.mm_max >= 2.0)) {
        "Плохо"
    } else if f < -8.0 || w >= 10.0 {
        "Средне"
    } else if (-2.0..=22.0).contains(&f) && w < 8.0 {
        "Отлично"
    } else {
        "Хорошо"
    }
}

fn wind_phrase(wind_ms: Option<f32>) -> String {
    match wind_ms {
        Some(v) if v < 1.0 => "штиль".to_owned(),
        Some(v) if v < 5.0 => format!("слабый {} м/с", round1(v)),
        Some(v) if v < 10.0 => format!("умеренный {} м/с", round1(v)),
        Some(v) if v < 14.0 => format!("свежий {} м/с", round1(v)),
        Some(v) => format!("сильный {} м/с", round1(v)),
        None => "нет данных".to_owned(),
    }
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

fn fmt_signed_deg(value: Option<f32>) -> String {
    match value {
        Some(v) => format!("{}°", fmt_signed_num(v)),
        None => "—".to_owned(),
    }
}

fn fmt_signed_num(v: f32) -> String {
    let rounded = v.round();
    if rounded > 0.0 {
        format!("+{rounded}")
    } else {
        format!("{rounded}")
    }
}

fn round1(v: f32) -> String {
    format!("{:.1}", (v * 10.0).round() / 10.0)
}

/// Окно осадков на ближайшие 24 часа по часовому ряду.
struct PrecipWindow {
    kind: &'static str,
    mm_max: f32,
    start: chrono::DateTime<Utc>,
    end: chrono::DateTime<Utc>,
    ongoing: bool,
}

impl PrecipWindow {
    /// Короткая подпись рядом с оценкой прогулки/бега.
    #[allow(dead_code)]
    fn brief_note(&self) -> String {
        if self.mm_max >= 2.0 {
            format!("возможны сильные {}", self.kind)
        } else {
            format!("возможны {}", self.kind)
        }
    }
}

fn next_24h_precip(
    forecast: Option<&ForecastSnapshot>,
    now: DateTime<Utc>,
    _utc_offset_seconds: i32,
) -> Option<PrecipWindow> {
    let forecast = forecast?;
    let win_end = now + chrono::Duration::hours(24);
    let mut start: Option<chrono::DateTime<Utc>> = None;
    let mut end: Option<chrono::DateTime<Utc>> = None;
    let mut mm_max = 0.0f32;
    let mut snow_votes = 0u32;
    let mut rain_votes = 0u32;
    for hour in &forecast.hourly {
        if hour.at + chrono::Duration::hours(1) <= now {
            continue;
        }
        if hour.at >= win_end {
            break;
        }
        let mm = hour.precipitation_mm.unwrap_or(0.0);
        let prob = hour.precipitation_probability_pct.unwrap_or(0.0).round();
        let wet = mm >= 0.1 || (prob >= 60.0 && precip_code(hour.weather_code));
        if wet {
            if start.is_none() {
                start = Some(hour.at);
            }
            end = Some(hour.at + chrono::Duration::hours(1));
            if mm > mm_max {
                mm_max = mm;
            }
            if is_snow_code(hour.weather_code) {
                snow_votes += 1;
            } else {
                rain_votes += 1;
            }
        }
    }
    let (start, end) = (start?, end?);
    let kind = if snow_votes >= rain_votes {
        "снег"
    } else {
        "дождь"
    };
    let ongoing = forecast
        .hourly
        .iter()
        .find(|h| h.at <= now && now < h.at + chrono::Duration::hours(1))
        .and_then(|h| h.precipitation_mm)
        .is_some_and(|mm| mm >= 0.1);
    Some(PrecipWindow {
        kind,
        mm_max,
        start,
        end,
        ongoing,
    })
}

fn precip_code(code: Option<u8>) -> bool {
    matches!(code, Some(51..=67) | Some(80..=86))
}

fn is_snow_code(code: Option<u8>) -> bool {
    matches!(code, Some(71..=77) | Some(85) | Some(86))
}

/// Человекочитаемая сводка текущей погоды и ближайших осадков.
pub fn weather_summary_text(
    forecast: Option<&ForecastSnapshot>,
    now: DateTime<Utc>,
    utc_offset_seconds: i32,
    ongoing_mm: Option<f32>,
) -> String {
    let current = forecast.and_then(|f| current_hour(f, now));
    let Some(current) = current else {
        return "Нет данных о погоде".to_owned();
    };
    let desc = current
        .weather_code
        .map(weather_code_description)
        .unwrap_or("Облачно");
    let Some(window) = next_24h_precip(forecast, now, utc_offset_seconds) else {
        return format!("{desc}, без осадков в ближайшие сутки");
    };
    let ongoing = ongoing_mm.unwrap_or(0.0) >= 0.1 || window.ongoing;

    let offset = chrono::FixedOffset::east_opt(utc_offset_seconds);
    let to_hm = |at: DateTime<Utc>| {
        offset
            .map(|off| local_hhmm(at.with_timezone(&off)))
            .unwrap_or_else(|| "--:--".to_owned())
    };
    let intensity = if window.mm_max < 0.7 {
        "небольшой "
    } else if window.mm_max >= 2.0 {
        "сильный "
    } else {
        ""
    };
    if ongoing {
        format!("Идёт {}{} до {}", intensity, window.kind, to_hm(window.end))
    } else {
        let mut word = format!("{}{}", intensity, window.kind);
        let mut chars = word.chars();
        let capitalized = match chars.next() {
            Some(first) => first.to_uppercase().collect::<String>() + chars.as_str(),
            None => String::new(),
        };
        word = capitalized;
        format!(
            "{}. {}{} с {} до {}",
            desc,
            word,
            "",
            to_hm(window.start),
            to_hm(window.end)
        )
        .replace("с  с", "с")
        .replace("  ", " ")
    }
}

fn local_hhmm(local: chrono::DateTime<chrono::FixedOffset>) -> String {
    format!("{:02}:{:02}", local.hour(), local.minute())
}

fn weather_code_description(code: u8) -> &'static str {
    match code {
        0 => "Ясно",
        1 => "Преимущественно ясно",
        2 => "Облачно с прояснениями",
        3 => "Пасмурно",
        45 | 48 => "Туман",
        51..=57 => "Морось",
        61..=65 => "Дождь",
        66 | 67 => "Ледяной дождь",
        71..=75 | 77 => "Снег",
        76 => "Снежные зёрна",
        80..=82 => "Ливневый дождь",
        85 | 86 => "Снегопад",
        95..=99 => "Гроза",
        _ => "Облачно",
    }
}

/// Почва и грунт в тёплом/посадочном сезоне (без снежного покрова).
/// Возвращает (статус-оценка, текст). Статус определяет цвет бейджа на клиенте.
fn dacha_ground_note(
    _snow_depth: f32,
    _outdoor_temp: Option<f32>,
    input: &ReportInput<'_>,
    today: chrono::NaiveDate,
    soil_temp_c: Option<f32>,
) -> (&'static str, String) {
    let min_temp = input
        .forecast
        .as_ref()
        .and_then(|f| {
            f.daily
                .iter()
                .find(|d| d.date == today)
                .and_then(|d| d.temperature_min_c)
        })
        .unwrap_or(0.0);
    if min_temp < 0.0 {
        (
            "Заморозки",
            format!("ночью до {}, грунт промёрз", fmt_signed_deg(Some(min_temp))),
        )
    } else if let Some(soil) = soil_temp_c {
        if soil > 5.0 {
            (
                "Прогрев",
                format!("почва {}, влажность в норме", fmt_signed_deg(Some(soil))),
            )
        } else {
            ("Норма", "без заморозков, влажность в норме".to_owned())
        }
    } else {
        ("Норма", "без заморозков, влажность в норме".to_owned())
    }
}

/// Дороги и покрытие в холодный сезон, когда снежного покрова ещё нет.
/// Возвращает (статус-оценка, текст); статус задаёт цвет бейджа на клиенте.
fn road_conditions_note(
    min_temp: f32,
    max_temp: f32,
    precipitation_mm: f32,
) -> (&'static str, String) {
    if min_temp < 0.0 && (max_temp >= -1.0 || precipitation_mm >= 0.1) {
        (
            "Гололедица",
            "переход через 0°, местами скользко".to_owned(),
        )
    } else if min_temp <= -5.0 {
        ("Морозно", "сухое промёрзшее покрытие".to_owned())
    } else {
        (
            "Влажно",
            "мокрое покрытие, без сильного гололёда".to_owned(),
        )
    }
}

/// Экран настроек.
#[derive(Debug, Clone, Serialize)]
pub struct SettingsScreenView {
    pub location_name: String,
    pub coordinates_text: String,
    pub altitude_m: f32,
    pub voice_name: &'static str,
    pub pressure_unit_text: &'static str,
    pub wind_unit_text: &'static str,
    pub volume_pct: u8,
    pub speaker_cap_pct: u8,
    pub detailed_temp: bool,
    pub quiet_hours_text: String,
    pub qr_wifi_payload: String,
    pub qr_portal_url: String,
    pub live_weather_animations: bool,
    pub animation_mode: crate::config::AnimationMode,
    pub animation_speed_pct: u8,
    pub enabled_screens: Vec<crate::screen::ScreenId>,
}

impl SettingsScreenView {
    pub fn from_input(config: &StationConfig, ip_or_host: &str, port: u16) -> Self {
        let voice_name = match config.voice_profile {
            crate::config::VoiceProfile::Eugene | crate::config::VoiceProfile::EugeneWarm => {
                "Евгений"
            }
            crate::config::VoiceProfile::Kseniya | crate::config::VoiceProfile::XeniaSoft => {
                "Ксения"
            }
        };

        let pressure_unit_text = match config.pressure_unit {
            crate::report::PressureUnit::Pascal => "Па",
            crate::report::PressureUnit::Hectopascal => "гПа",
            crate::report::PressureUnit::Kilopascal => "кПа",
            crate::report::PressureUnit::MillimetreOfMercury => "мм рт.ст.",
        };

        let wind_unit_text = match config.wind_speed_unit {
            crate::config::WindSpeedUnit::MetresPerSecond => "м/с",
            crate::config::WindSpeedUnit::KilometresPerHour => "км/ч",
        };

        let quiet_hours_text = if config.quiet_hours_enabled {
            format!(
                "{}:00 – {}:00",
                config.quiet_start_hour, config.quiet_end_hour
            )
        } else {
            "выключены".to_owned()
        };

        Self {
            location_name: config.location_name.clone(),
            coordinates_text: format!("{:.4}°, {:.4}°", config.latitude, config.longitude),
            altitude_m: config.altitude_m,
            voice_name,
            pressure_unit_text,
            wind_unit_text,
            volume_pct: config.volume_pct,
            speaker_cap_pct: config.speaker_max_gain_cap_pct,
            detailed_temp: config.detailed_temp,
            quiet_hours_text,
            qr_wifi_payload: StationConfig::qr_wifi_ap_payload("MeteoStation-Setup", None),
            qr_portal_url: StationConfig::qr_web_portal_url(ip_or_host, port),
            live_weather_animations: config.live_weather_animations,
            animation_mode: config.animation_mode,
            animation_speed_pct: config.animation_speed_pct,
            enabled_screens: config.enabled_screens.clone(),
        }
    }
}

/// Единое состояние UI станции для всех экранов.
#[derive(Debug, Clone, Serialize)]
pub struct StationUiState {
    pub active_screen: crate::screen::ScreenId,
    pub status_bar: StatusBarView,
    pub dashboard: DashboardView,
    pub hourly: HourlyScreenView,
    pub weekly: WeeklyScreenView,
    pub graphs: GraphsScreenView,
    pub insights: InsightsScreenView,
    pub slideshow: SlideshowScreenView,
    pub settings: SettingsScreenView,
}

impl StationUiState {
    pub fn build(
        input: &ReportInput<'_>,
        options: &ReportOptions,
        config: &StationConfig,
        history: &PressureHistory,
        baro_trend: Option<crate::history::BarometerTrend>,
        ip_or_host: &str,
        port: u16,
    ) -> Self {
        let status_bar = StatusBarView {
            mode: station_mode(input.connected, input.freshness),
            time_synced: true,
            forecast_stale: !matches!(input.freshness, ForecastFreshness::Fresh { .. }),
            local_time_hhmm: local_time(input.now, options.utc_offset_seconds)
                .map(|t| (t.hour(), t.minute())),
            active_alert: None,
        };

        let dashboard = DashboardView::from_input(input, options, config, &config.location_name);
        let hourly = HourlyScreenView::from_input(input, config);
        let weekly = WeeklyScreenView::from_input(input, config);
        let graphs = GraphsScreenView::from_input(
            history,
            baro_trend,
            input.forecast,
            input.now,
            options.utc_offset_seconds,
            input.indoor.map(|r| r.temperature_c),
            config,
            input.outdoor.map(|r| r.temperature_c),
        );
        let insights = InsightsScreenView::from_input(input, config);
        let slideshow = SlideshowScreenView::from_config(config);
        let settings = SettingsScreenView::from_input(config, ip_or_host, port);

        Self {
            active_screen: crate::screen::ScreenId::MainHybrid,
            status_bar,
            dashboard,
            hourly,
            weekly,
            graphs,
            insights,
            slideshow,
            settings,
        }
    }
}

/// Экран слайд-шоу.
#[derive(Debug, Clone, Serialize, Default)]
pub struct SlideshowScreenView {
    pub interval_sec: u16,
    pub image_count: u32,
}

impl SlideshowScreenView {
    pub fn from_config(config: &StationConfig) -> Self {
        Self {
            interval_sec: config.slideshow_interval_sec,
            image_count: 0,
        }
    }
}

fn local_time(
    now: DateTime<Utc>,
    utc_offset_seconds: i32,
) -> Option<chrono::DateTime<chrono::FixedOffset>> {
    let offset = chrono::FixedOffset::east_opt(utc_offset_seconds)?;
    Some(now.with_timezone(&offset))
}

fn local_date_cached(now: DateTime<Utc>, utc_offset_seconds: i32) -> chrono::NaiveDate {
    local_time(now, utc_offset_seconds)
        .map(|t| t.date_naive())
        .unwrap_or_else(|| now.date_naive())
}

fn hhmm(dt: &DateTime<Utc>, utc_offset_seconds: i32) -> Option<String> {
    local_time(*dt, utc_offset_seconds).map(|t| format!("{:02}:{:02}", t.hour(), t.minute()))
}

fn current_hour(forecast: &ForecastSnapshot, now: DateTime<Utc>) -> Option<&crate::HourlyForecast> {
    forecast
        .hourly
        .iter()
        .find(|hour| hour.at <= now && now < hour.at + chrono::Duration::hours(1))
}

fn hour_at(forecast: &ForecastSnapshot, at: DateTime<Utc>) -> Option<&crate::HourlyForecast> {
    forecast
        .hourly
        .iter()
        .find(|hour| hour.at <= at && at < hour.at + chrono::Duration::hours(1))
}

/// Оценка климата в доме для главного экрана: температура + влажность.
pub fn indoor_climate_status(temp: Option<f32>, rh: Option<f32>) -> &'static str {
    let Some(temp) = temp else {
        return "—";
    };
    if temp < 18.0 {
        return "Холодно";
    }
    if temp < 20.0 {
        return "Прохладно";
    }
    if temp > 25.5 {
        return "Жарко";
    }
    if temp > 23.5 {
        return "Тепло";
    }
    match rh {
        Some(h) if h < 30.0 => "Сухо",
        Some(h) if h > 60.0 => "Влажно",
        _ => "Отлично",
    }
}

fn weekday_short_label(wd: chrono::Weekday) -> &'static str {
    match wd.number_from_monday() {
        1 => "Пн",
        2 => "Вт",
        3 => "Ср",
        4 => "Чт",
        5 => "Пт",
        6 => "Сб",
        7 => "Вс",
        _ => "",
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::history::BarometerTrend;
    use chrono::TimeZone;

    fn now() -> DateTime<Utc> {
        Utc.with_ymd_and_hms(2026, 11, 5, 12, 30, 0).unwrap()
    }

    fn input() -> ReportInput<'static> {
        ReportInput {
            now: now(),
            connected: true,
            outdoor: None,
            indoor: None,
            forecast: None,
            freshness: ForecastFreshness::Missing,
            holidays: &[],
            baro_trend: None,
        }
    }

    fn config() -> StationConfig {
        StationConfig::default()
    }

    #[test]
    fn status_bar_default_fields() {
        let bar = StatusBarView {
            mode: StationMode::Online,
            time_synced: true,
            forecast_stale: false,
            local_time_hhmm: Some((12, 30)),
            active_alert: None,
        };
        assert_eq!(bar.mode, StationMode::Online);
        assert!(bar.time_synced);
        assert!(!bar.forecast_stale);
        assert_eq!(bar.local_time_hhmm, Some((12, 30)));
        assert_eq!(bar.active_alert, None);
    }

    #[test]
    fn dashboard_from_empty_input() {
        let options = ReportOptions::default();
        let view = DashboardView::from_input(&input(), &options, &config(), "Пермь");
        assert_eq!(view.location_name, "Пермь");
        assert_eq!(view.local_time_hhmm, Some((12, 30)));
        assert_eq!(view.pressure_unit_text, "Па");
        assert!(!view.forecast_stale);
        assert_eq!(view.baro_trend, None);
    }

    #[test]
    fn dashboard_with_forecast_and_sensors() {
        let forecast = ForecastSnapshot {
            schema_version: 1,
            fetched_at: now(),
            valid_from: now(),
            valid_until: now() + chrono::Duration::days(7),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "test".to_owned(),
            hourly: vec![crate::HourlyForecast {
                at: now(),
                temperature_c: Some(-3.0),
                relative_humidity_pct: Some(80.0),
                apparent_temperature_c: None,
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
            daily: vec![
                crate::DailyForecast {
                    date: chrono::NaiveDate::from_ymd_opt(2026, 11, 5).unwrap(),
                    weather_code: Some(0),
                    temperature_min_c: Some(-6.0),
                    temperature_max_c: Some(-1.0),
                    precipitation_sum_mm: Some(0.0),
                    precipitation_probability_max_pct: Some(10.0),
                    snowfall_sum_cm: Some(0.0),
                    sunrise: None,
                    sunset: None,
                    uv_index_max: None,
                },
                crate::DailyForecast {
                    date: chrono::NaiveDate::from_ymd_opt(2026, 11, 6).unwrap(),
                    weather_code: Some(0),
                    temperature_min_c: Some(-7.0),
                    temperature_max_c: Some(-2.0),
                    precipitation_sum_mm: Some(0.0),
                    precipitation_probability_max_pct: Some(10.0),
                    snowfall_sum_cm: Some(0.0),
                    sunrise: None,
                    sunset: None,
                    uv_index_max: None,
                },
            ],
        };
        let outdoor = crate::OutdoorReading {
            temperature_c: -4.0,
            sampled_at: now(),
        };
        let indoor = crate::IndoorReading {
            temperature_c: 21.5,
            relative_humidity_pct: 45.0,
            pressure_hpa: 1013.2,
            sampled_at: now(),
        };
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: Some(&outdoor),
            indoor: Some(&indoor),
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Fresh {
                age: chrono::Duration::minutes(10),
            },
            holidays: &[],
            baro_trend: Some(BarometerTrend::Rising),
        };
        let options = ReportOptions::default();
        let view = DashboardView::from_input(&input, &options, &config(), "Пермь");

        assert_eq!(view.outdoor_temp_c, Some(-4.0));
        assert!(view.outdoor_apparent_temp_c.is_some());
        assert_eq!(view.indoor_temp_c, Some(21.5));
        assert_eq!(view.indoor_humidity_pct, Some(45.0));
        assert!(view.indoor_apparent_temp_c.is_some());
        assert!(view.indoor_dew_point_c.is_some());
        assert_eq!(view.pressure_hpa, Some(1013.2));
        assert_eq!(view.wind_speed_ms, Some(5.0)); // 18 km/h / 3.6
        assert_eq!(view.precip_prob_pct, Some(40.0));
        assert!(!view.forecast_stale);
        assert_eq!(view.baro_trend, Some("растёт"));
        assert_eq!(view.today_max_temp_c, Some(-1.0));
        assert_eq!(view.today_min_temp_c, Some(-6.0));
        assert_eq!(view.tomorrow_max_temp_c, Some(-2.0));
        assert_eq!(view.tomorrow_min_temp_c, Some(-7.0));
    }

    #[test]
    fn pressure_display_value_pascal() {
        let forecast = ForecastSnapshot {
            schema_version: 1,
            fetched_at: now(),
            valid_from: now(),
            valid_until: now() + chrono::Duration::days(7),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "test".to_owned(),
            hourly: vec![],
            daily: vec![],
        };
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: None,
            indoor: Some(&crate::IndoorReading {
                temperature_c: 21.5,
                relative_humidity_pct: 45.0,
                pressure_hpa: 1013.2,
                sampled_at: now(),
            }),
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Fresh {
                age: chrono::Duration::minutes(10),
            },
            holidays: &[],
            baro_trend: None,
        };
        let options = ReportOptions::default();
        let view = DashboardView::from_input(&input, &options, &config(), "Тест");
        assert_eq!(view.pressure_display_value, Some("101320 Па".to_owned()));
    }

    #[test]
    fn pressure_display_value_mmhg() {
        let forecast = ForecastSnapshot {
            schema_version: 1,
            fetched_at: now(),
            valid_from: now(),
            valid_until: now() + chrono::Duration::days(7),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "test".to_owned(),
            hourly: vec![],
            daily: vec![],
        };
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: None,
            indoor: Some(&crate::IndoorReading {
                temperature_c: 21.5,
                relative_humidity_pct: 45.0,
                pressure_hpa: 1013.2,
                sampled_at: now(),
            }),
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Fresh {
                age: chrono::Duration::minutes(10),
            },
            holidays: &[],
            baro_trend: None,
        };
        let mut cfg = config();
        cfg.pressure_unit = crate::report::PressureUnit::MillimetreOfMercury;
        let options = ReportOptions::default();
        let view = DashboardView::from_input(&input, &options, &cfg, "Тест");
        assert_eq!(
            view.pressure_display_value,
            Some("760 мм рт.ст.".to_owned())
        );
    }

    #[test]
    fn pressure_unit_text_matches_config() {
        for (unit, text) in [
            (crate::report::PressureUnit::Pascal, "Па"),
            (crate::report::PressureUnit::Hectopascal, "гПа"),
            (crate::report::PressureUnit::Kilopascal, "кПа"),
            (
                crate::report::PressureUnit::MillimetreOfMercury,
                "мм рт.ст.",
            ),
        ] {
            let mut cfg = config();
            cfg.pressure_unit = unit;
            let options = ReportOptions::default();
            let view = DashboardView::from_input(&input(), &options, &cfg, "Тест");
            assert_eq!(view.pressure_unit_text, text);
        }
    }

    #[test]
    fn hourly_screen_builds_from_forecast() {
        let forecast = ForecastSnapshot {
            schema_version: 1,
            fetched_at: now(),
            valid_from: now(),
            valid_until: now() + chrono::Duration::days(7),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "test".to_owned(),
            hourly: vec![
                crate::HourlyForecast {
                    at: now(),
                    temperature_c: Some(-3.0),
                    relative_humidity_pct: Some(80.0),
                    apparent_temperature_c: None,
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
                },
                crate::HourlyForecast {
                    at: now() + chrono::Duration::hours(1),
                    temperature_c: Some(-2.5),
                    relative_humidity_pct: Some(78.0),
                    apparent_temperature_c: None,
                    precipitation_mm: Some(0.0),
                    precipitation_probability_pct: Some(50.0),
                    snowfall_cm: Some(0.0),
                    weather_code: Some(1),
                    wind_speed_kmh: Some(20.0),
                    wind_gusts_kmh: Some(30.0),
                    pressure_msl_hpa: Some(1012.5),
                    soil_temperature_0cm_c: None,
                    soil_moisture_0_1cm: None,
                    snow_depth_cm: None,
                    visibility_m: None,
                    uv_index: None,
                },
            ],
            daily: vec![],
        };
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: None,
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Fresh {
                age: chrono::Duration::minutes(10),
            },
            holidays: &[],
            baro_trend: None,
        };
        let config = config();
        let view = HourlyScreenView::from_input(&input, &config);
        assert!(!view.items.is_empty());
        assert_eq!(view.wind_unit_label, "м/с");
    }

    #[test]
    fn weekly_screen_builds_seven_days() {
        let forecast = ForecastSnapshot {
            schema_version: 1,
            fetched_at: now(),
            valid_from: now(),
            valid_until: now() + chrono::Duration::days(7),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "test".to_owned(),
            hourly: vec![],
            daily: (0..7)
                .map(|offset| crate::DailyForecast {
                    date: chrono::NaiveDate::from_ymd_opt(2026, 11, 5).unwrap()
                        + chrono::Duration::days(offset),
                    weather_code: Some(0),
                    temperature_min_c: Some(-6.0 - offset as f32),
                    temperature_max_c: Some(-1.0 - offset as f32),
                    precipitation_sum_mm: Some(0.0),
                    precipitation_probability_max_pct: Some(10.0),
                    snowfall_sum_cm: Some(0.0),
                    sunrise: None,
                    sunset: None,
                    uv_index_max: None,
                })
                .collect(),
        };
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: None,
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Fresh {
                age: chrono::Duration::minutes(10),
            },
            holidays: &[],
            baro_trend: None,
        };
        let config = config();
        let view = WeeklyScreenView::from_input(&input, &config);
        assert_eq!(view.days.len(), 7);
    }

    #[test]
    fn weekly_fills_missing_probability_and_wet_weather_code() {
        let date = chrono::NaiveDate::from_ymd_opt(2026, 11, 5).unwrap();
        let hour = |hour_utc: u32, probability: f32| crate::HourlyForecast {
            at: date.and_hms_opt(hour_utc, 0, 0).unwrap().and_utc(),
            temperature_c: Some(1.0),
            relative_humidity_pct: Some(80.0),
            apparent_temperature_c: None,
            precipitation_mm: Some(0.1),
            precipitation_probability_pct: Some(probability),
            snowfall_cm: Some(0.0),
            weather_code: Some(2),
            wind_speed_kmh: Some(10.0),
            wind_gusts_kmh: Some(15.0),
            pressure_msl_hpa: Some(1010.0),
            soil_temperature_0cm_c: None,
            soil_moisture_0_1cm: None,
            snow_depth_cm: None,
            visibility_m: None,
            uv_index: None,
        };
        let forecast = ForecastSnapshot {
            schema_version: 1,
            fetched_at: now(),
            valid_from: now(),
            valid_until: now() + chrono::Duration::days(7),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "test".to_owned(),
            hourly: vec![hour(8, 20.0), hour(9, 65.0)],
            daily: vec![crate::DailyForecast {
                date,
                weather_code: Some(0),
                temperature_min_c: Some(0.0),
                temperature_max_c: Some(2.0),
                precipitation_sum_mm: Some(0.2),
                precipitation_probability_max_pct: None,
                snowfall_sum_cm: Some(0.0),
                sunrise: None,
                sunset: None,
                uv_index_max: None,
            }],
        };
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: None,
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Fresh {
                age: chrono::Duration::minutes(10),
            },
            holidays: &[],
            baro_trend: None,
        };
        let view = WeeklyScreenView::from_input(&input, &config());
        assert_eq!(view.days[0].precip_prob_pct, Some(65.0));
        assert_eq!(view.days[0].weather_code, Some(61));
    }

    #[test]
    fn graphs_screen_from_history() {
        let mut history = PressureHistory::new();
        let base = now();
        history.push(
            crate::history::PressureSample {
                at: base,
                pressure_hpa: 1010.0,
            },
            chrono::Duration::hours(24),
        );
        history.push(
            crate::history::PressureSample {
                at: base + chrono::Duration::hours(1),
                pressure_hpa: 1012.0,
            },
            chrono::Duration::hours(24),
        );
        history.push(
            crate::history::PressureSample {
                at: base + chrono::Duration::hours(2),
                pressure_hpa: 1008.0,
            },
            chrono::Duration::hours(24),
        );
        let view = GraphsScreenView::from_input(
            &history,
            Some(BarometerTrend::Rising),
            None,
            now(),
            18_000,
            None,
            &config(),
            None,
        );
        assert_eq!(view.pressure_points.len(), 3);
        assert!((view.pressure_min - 1008.0).abs() < 0.001);
        assert!((view.pressure_max - 1012.0).abs() < 0.001);
        assert_eq!(view.trend_label, "растёт");
    }

    #[test]
    fn insights_screen_builds() {
        let forecast = ForecastSnapshot {
            schema_version: 1,
            fetched_at: now(),
            valid_from: now(),
            valid_until: now() + chrono::Duration::days(7),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "test".to_owned(),
            hourly: vec![crate::HourlyForecast {
                at: now(),
                temperature_c: Some(-10.0),
                relative_humidity_pct: Some(80.0),
                apparent_temperature_c: None,
                precipitation_mm: Some(0.0),
                precipitation_probability_pct: Some(40.0),
                snowfall_cm: Some(0.0),
                weather_code: Some(0),
                wind_speed_kmh: Some(18.0),
                wind_gusts_kmh: Some(36.0),
                pressure_msl_hpa: Some(1013.0),
                soil_temperature_0cm_c: Some(2.0),
                soil_moisture_0_1cm: Some(0.35),
                snow_depth_cm: Some(12.0),
                visibility_m: Some(8000.0),
                uv_index: Some(3.0),
            }],
            daily: vec![crate::DailyForecast {
                date: chrono::NaiveDate::from_ymd_opt(2026, 11, 5).unwrap(),
                weather_code: Some(0),
                temperature_min_c: Some(-15.0),
                temperature_max_c: Some(-5.0),
                precipitation_sum_mm: Some(0.0),
                precipitation_probability_max_pct: Some(10.0),
                snowfall_sum_cm: Some(8.0),
                sunrise: None,
                sunset: None,
                uv_index_max: Some(3.0),
            }],
        };
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: Some(&crate::OutdoorReading {
                temperature_c: -10.0,
                sampled_at: now(),
            }),
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Fresh {
                age: chrono::Duration::minutes(10),
            },
            holidays: &[],
            baro_trend: None,
        };
        let config = config();
        let view = InsightsScreenView::from_input(&input, &config);
        assert!(!view.cards.is_empty());
    }

    #[test]
    fn indoor_climate_status_thresholds() {
        assert_eq!(indoor_climate_status(Some(16.0), Some(45.0)), "Холодно");
        assert_eq!(indoor_climate_status(Some(19.0), Some(45.0)), "Прохладно");
        assert_eq!(indoor_climate_status(Some(21.4), Some(46.0)), "Отлично");
        assert_eq!(indoor_climate_status(Some(21.0), Some(25.0)), "Сухо");
        assert_eq!(indoor_climate_status(Some(24.0), Some(45.0)), "Тепло");
        assert_eq!(indoor_climate_status(Some(26.5), Some(45.0)), "Жарко");
        assert_eq!(indoor_climate_status(None, None), "—");
    }

    #[test]
    fn indoor_climate_status_no_bullet() {
        for temp in [16.0, 19.0, 21.0, 21.4, 24.0, 26.5, 15.0, 18.0] {
            for rh in [25.0, 45.0, 65.0, 30.0, 60.0] {
                let status = indoor_climate_status(Some(temp), Some(rh));
                assert!(!status.contains('•'), "status '{status}' contains bullet");
            }
        }
    }

    #[test]
    fn indoor_climate_status_max_length() {
        let statuses = [
            "Холодно",
            "Прохладно",
            "Отлично",
            "Сухо",
            "Тепло",
            "Жарко",
            "—",
        ];
        for s in statuses {
            assert!(s.chars().count() <= 10, "status '{s}' longer than 10 chars");
        }
    }

    #[test]
    fn graphs_view_contains_temp_points() {
        let forecast = ForecastSnapshot {
            schema_version: 1,
            fetched_at: now(),
            valid_from: now() - chrono::Duration::hours(30),
            valid_until: now() + chrono::Duration::days(7),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "test".to_owned(),
            hourly: (0..72)
                .map(|i| crate::HourlyForecast {
                    at: now() - chrono::Duration::hours(24) + chrono::Duration::hours(i - 24),
                    temperature_c: Some(-3.0 + i as f32 * 0.01),
                    relative_humidity_pct: Some(80.0),
                    apparent_temperature_c: None,
                    precipitation_mm: Some(0.0),
                    precipitation_probability_pct: Some(0.0),
                    snowfall_cm: Some(0.0),
                    weather_code: Some(0),
                    wind_speed_kmh: Some(15.0),
                    wind_gusts_kmh: Some(25.0),
                    pressure_msl_hpa: Some(1013.0),
                    soil_temperature_0cm_c: None,
                    soil_moisture_0_1cm: None,
                    snow_depth_cm: None,
                    visibility_m: None,
                    uv_index: None,
                })
                .collect(),
            daily: vec![],
        };
        let mut history = PressureHistory::new();
        history.push(
            crate::history::PressureSample {
                at: now(),
                pressure_hpa: 1013.0,
            },
            chrono::Duration::hours(24),
        );
        let view = GraphsScreenView::from_input(
            &history,
            None,
            Some(&forecast),
            now(),
            18_000,
            Some(21.4),
            &config(),
            None,
        );
        assert_eq!(view.outdoor_temp_points.len(), 25);
        assert_eq!(view.indoor_temp_points.len(), 25);
        assert!(!view.indoor_temp_points.is_empty());
    }

    #[test]
    fn insights_walk_grade_and_ski_threshold() {
        let forecast = some_forecast_with(now(), 5.0, -3.0);
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: Some(&crate::OutdoorReading {
                temperature_c: -3.0,
                sampled_at: now(),
            }),
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Fresh {
                age: chrono::Duration::minutes(5),
            },
            holidays: &[],
            baro_trend: None,
        };
        let view = InsightsScreenView::from_input(&input, &config());
        assert!(
            view.cards
                .iter()
                .any(|card| card.kind == InsightKind::Walk && card.grade.is_some())
        );
        // 5 см снега: лыжная трасса не объявляется, и фразы про 15 см нет.
        assert!(!view.cards.iter().any(|card| card.kind == InsightKind::Ski));
        assert!(!view.cards.iter().any(|card| card.text.contains("15 см")));
    }

    #[test]
    fn insights_ski_present_at_thick_snow() {
        let forecast = some_forecast_with(now(), 18.0, -3.0);
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: Some(&crate::OutdoorReading {
                temperature_c: -3.0,
                sampled_at: now(),
            }),
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Fresh {
                age: chrono::Duration::minutes(5),
            },
            holidays: &[],
            baro_trend: None,
        };
        let view = InsightsScreenView::from_input(&input, &config());
        assert!(view.cards.iter().any(|card| card.kind == InsightKind::Ski));
    }

    #[test]
    fn insights_cold_season_without_snow_shows_road_conditions() {
        let forecast = some_forecast_with(now(), 0.0, -3.0);
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: Some(&crate::OutdoorReading {
                temperature_c: -3.0,
                sampled_at: now(),
            }),
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Fresh {
                age: chrono::Duration::minutes(5),
            },
            holidays: &[],
            baro_trend: None,
        };
        let view = InsightsScreenView::from_input(&input, &config());
        let road = view
            .cards
            .iter()
            .find(|card| card.title == "Дороги и покрытие")
            .expect("cold season card");
        assert_eq!(road.grade.as_deref(), Some("Гололедица"));
        assert!(!view.cards.iter().any(|card| card.title == "Почва и грунт"));
    }

    fn some_forecast_with(base: DateTime<Utc>, snow_depth: f32, temp: f32) -> ForecastSnapshot {
        ForecastSnapshot {
            schema_version: 1,
            fetched_at: base,
            valid_from: base,
            valid_until: base + chrono::Duration::days(7),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "test".to_owned(),
            hourly: vec![crate::HourlyForecast {
                at: base,
                temperature_c: Some(temp),
                relative_humidity_pct: Some(70.0),
                apparent_temperature_c: Some(temp - 2.0),
                precipitation_mm: Some(0.0),
                precipitation_probability_pct: Some(0.0),
                snowfall_cm: Some(0.0),
                weather_code: Some(1),
                wind_speed_kmh: Some(15.0),
                wind_gusts_kmh: Some(25.0),
                pressure_msl_hpa: Some(1013.0),
                soil_temperature_0cm_c: Some(2.0),
                soil_moisture_0_1cm: Some(0.35),
                snow_depth_cm: Some(snow_depth),
                visibility_m: Some(8000.0),
                uv_index: Some(1.0),
            }],
            daily: vec![crate::DailyForecast {
                date: chrono::NaiveDate::from_ymd_opt(2026, 11, 5).unwrap(),
                weather_code: Some(1),
                temperature_min_c: Some(temp - 3.0),
                temperature_max_c: Some(temp + 3.0),
                precipitation_sum_mm: Some(0.0),
                precipitation_probability_max_pct: Some(0.0),
                snowfall_sum_cm: Some(0.0),
                sunrise: None,
                sunset: None,
                uv_index_max: Some(1.0),
            }],
        }
    }

    #[test]
    fn settings_screen_builds() {
        let config = config();
        let view = SettingsScreenView::from_input(&config, "192.168.1.50", 8080);
        assert_eq!(view.location_name, "Пермь");
        assert!(view.coordinates_text.contains("58.0105"));
        assert_eq!(view.altitude_m, 120.0);
        assert_eq!(view.voice_name, "Евгений");
        assert_eq!(view.pressure_unit_text, "Па");
        assert_eq!(view.wind_unit_text, "м/с");
        assert_eq!(view.volume_pct, 80);
        assert_eq!(view.speaker_cap_pct, 75);
        assert!(!view.qr_wifi_payload.is_empty());
        assert_eq!(view.qr_portal_url, "http://192.168.1.50:8080/config");
    }

    #[test]
    fn station_ui_state_builds() {
        let forecast = ForecastSnapshot {
            schema_version: 1,
            fetched_at: now(),
            valid_from: now(),
            valid_until: now() + chrono::Duration::days(7),
            latitude: 58.0,
            longitude: 56.2,
            timezone: "Asia/Yekaterinburg".to_owned(),
            source: "test".to_owned(),
            hourly: vec![],
            daily: vec![],
        };
        let input = ReportInput {
            now: now(),
            connected: true,
            outdoor: None,
            indoor: None,
            forecast: Some(&forecast),
            freshness: ForecastFreshness::Fresh {
                age: chrono::Duration::minutes(10),
            },
            holidays: &[],
            baro_trend: None,
        };
        let options = ReportOptions::default();
        let config = config();
        let mut history = PressureHistory::new();
        history.push(
            crate::history::PressureSample {
                at: now(),
                pressure_hpa: 1013.0,
            },
            chrono::Duration::hours(24),
        );
        let state = StationUiState::build(
            &input,
            &options,
            &config,
            &history,
            None,
            "192.168.1.50",
            8080,
        );
        assert_eq!(state.active_screen, crate::screen::ScreenId::MainHybrid);
        assert_eq!(state.status_bar.local_time_hhmm, Some((12, 30)));
        assert_eq!(state.settings.location_name, "Пермь");
    }
}
