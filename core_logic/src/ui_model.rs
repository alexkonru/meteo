//! Модель интерфейса и статус-бара для экрана 480×320.
//! Платформонезависимая подготовка данных для отрисовки всех 7 экранов.

use crate::config::StationConfig;
use crate::history::PressureHistory;
use crate::report::{ReportInput, ReportOptions};
use crate::{ForecastFreshness, ForecastSnapshot, StationMode};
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
    pub indoor_temp_c: Option<f32>,
    pub indoor_humidity_pct: Option<f32>,
    pub indoor_apparent_temp_c: Option<f32>,
    pub indoor_dew_point_c: Option<f32>,
    pub pressure_hpa: Option<f32>,
    pub pressure_display_value: Option<String>,
    pub pressure_unit_text: &'static str,
    pub wind_speed_ms: Option<f32>,
    pub precip_prob_pct: Option<f32>,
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
                format!("{} кПа", (p / 10.0).round() as i64)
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
            indoor_temp_c: input.indoor.map(|r| r.temperature_c),
            indoor_humidity_pct: input.indoor.map(|r| r.relative_humidity_pct),
            indoor_apparent_temp_c: indoor_apparent,
            indoor_dew_point_c: indoor_dew,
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
            today_max_temp_c: today_day.and_then(|d| d.temperature_max_c),
            today_min_temp_c: today_day.and_then(|d| d.temperature_min_c),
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
}

/// Недельный экран (7 дней).
#[derive(Debug, Clone, Serialize)]
pub struct WeeklyScreenView {
    pub days: Vec<DailyItemView>,
}

impl WeeklyScreenView {
    pub fn from_input(input: &ReportInput<'_>, config: &StationConfig) -> Self {
        let now = input.now;
        let today = local_date_cached(now, config.utc_offset_seconds);
        let mut days: Vec<DailyItemView> = Vec::new();

        if let Some(forecast) = &input.forecast {
            for day in &forecast.daily {
                if day.date < today {
                    continue;
                }
                if days.len() >= 7 {
                    break;
                }
                days.push(DailyItemView {
                    date_label: format!("{}.{:02}", day.date.day(), day.date.month()),
                    weekday_short: weekday_short_label(day.date.weekday()),
                    weather_code: day.weather_code,
                    temp_min_c: day.temperature_min_c,
                    temp_max_c: day.temperature_max_c,
                    precip_sum_mm: day.precipitation_sum_mm,
                    precip_prob_pct: day.precipitation_probability_max_pct,
                });
            }
        }

        Self { days }
    }
}

/// Точка графика давления.
#[derive(Debug, Clone, Serialize)]
pub struct GraphsScreenView {
    pub pressure_points: Vec<(i64, f32)>,
    pub pressure_min: f32,
    pub pressure_max: f32,
    pub trend_label: &'static str,
}

impl GraphsScreenView {
    pub fn from_input(
        history: &PressureHistory,
        trend: Option<crate::history::BarometerTrend>,
    ) -> Self {
        let pressure_points: Vec<(i64, f32)> = history
            .samples()
            .iter()
            .map(|s| (s.at.timestamp(), s.pressure_hpa))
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

        Self {
            pressure_points,
            pressure_min,
            pressure_max,
            trend_label,
        }
    }
}

/// Карточка инсайта (умная аналитика).
#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct InsightCard {
    pub title: String,
    pub status: String,
    pub details: String,
}

/// Экран «Сезон» (праздники + умная сезонная аналитика).
#[derive(Debug, Clone, Serialize)]
pub struct InsightsScreenView {
    pub holidays_today: Vec<String>,
    pub sport_cards: Vec<InsightCard>,
    pub nature_cards: Vec<InsightCard>,
}

impl InsightsScreenView {
    pub fn from_input(input: &ReportInput<'_>, config: &StationConfig) -> Self {
        let now = input.now;
        let today = local_date_cached(now, config.utc_offset_seconds);

        // Праздники на сегодня: пустой список значит «праздника нет»,
        // на экране строка праздника не показывается.
        let holidays_today: Vec<String> = input.holidays.iter().map(|h| h.title.clone()).collect();

        // Доступные данные о погоде
        let current_hour = input.forecast.as_ref().and_then(|f| current_hour(f, now));
        let outdoor_temp = input.outdoor.map(|r| r.temperature_c);
        let snow_depth = current_hour.and_then(|h| h.snow_depth_cm).unwrap_or(0.0);
        let snowfall_24h = input
            .forecast
            .as_ref()
            .and_then(|f| {
                f.daily
                    .iter()
                    .find(|d| d.date == today)
                    .and_then(|d| d.snowfall_sum_cm)
            })
            .unwrap_or(0.0);
        let snowfall_48h = input
            .forecast
            .as_ref()
            .and_then(|f| {
                let yesterday = today - chrono::Duration::days(1);
                f.daily
                    .iter()
                    .find(|d| d.date == yesterday)
                    .and_then(|d| d.snowfall_sum_cm)
            })
            .unwrap_or(0.0);
        let soil_temp_c = current_hour.and_then(|h| h.soil_temperature_0cm_c);
        let soil_moisture = current_hour.and_then(|h| h.soil_moisture_0_1cm.map(|v| v * 100.0));
        let uv_index = input.forecast.as_ref().and_then(|f| {
            f.daily
                .iter()
                .find(|d| d.date == today)
                .and_then(|d| d.uv_index_max)
        });

        // Спортивные карточки
        let mut sport_cards: Vec<InsightCard> = Vec::new();

        if snow_depth >= 2.0 || outdoor_temp.unwrap_or(0.0) <= 0.0 {
            // Зимний режим
            let snow_desc = if snow_depth >= 10.0 {
                "высокий покров, отличное скольжение"
            } else if snow_depth >= 5.0 {
                "средний покров, комфортный бег"
            } else {
                "тонкий покров, осторожно"
            };
            let feels = input.outdoor.map(|r| {
                crate::report::compute_outdoor_apparent_temperature_c(
                    r.temperature_c,
                    current_hour.and_then(|h| h.wind_speed_kmh),
                    current_hour.and_then(|h| h.relative_humidity_pct),
                    input.indoor.map(|i| i.pressure_hpa),
                )
            });
            let temp_desc = match feels {
                Some(f) if f >= -5.0 => "мягкий мороз",
                Some(f) if f >= -15.0 => "интенсивная теплопотеря на ветру",
                Some(_) => "экстремальное выхолаживание",
                None => "нет данных",
            };
            sport_cards.push(InsightCard {
                title: "Беговые лыжи".to_owned(),
                status: format!("{} — {}", snow_depth.round() as i64, snow_desc),
                details: format!("Ощущается: {}", temp_desc),
            });
            sport_cards.push(InsightCard {
                title: "Прогулка и бег".to_owned(),
                status: format!(
                    "Ощущается: {}",
                    feels
                        .map(|f| format!("{:.0}°C", f))
                        .unwrap_or_else(|| "—".to_owned())
                ),
                details: "Ветер и влажность учтены".to_owned(),
            });
        }

        if snow_depth < 1.0 && outdoor_temp.unwrap_or(0.0) > 3.0 {
            // Тёплый сезон
            let rain_prob = current_hour
                .and_then(|h| h.precipitation_probability_pct)
                .unwrap_or(0.0);
            let wind_speed = current_hour.and_then(|h| h.wind_speed_kmh).unwrap_or(0.0) / 3.6;

            // Велопрогулка
            let bike_comfort = if outdoor_temp.unwrap_or(0.0) >= 15.0 && rain_prob < 30.0 {
                "отличные условия"
            } else if rain_prob >= 70.0 {
                "высокая вероятность осадков"
            } else {
                "допустимые условия"
            };
            sport_cards.push(InsightCard {
                title: "Велопрогулка".to_owned(),
                status: bike_comfort.to_owned(),
                details: format!("Ветер {:.0} м/с, осадки {:.0}%", wind_speed, rain_prob),
            });

            // Бег на воздухе
            let uv = uv_index.unwrap_or(0.0);
            let run_comfort = if uv >= 6.0 {
                "высокая УФ-нагрузка"
            } else if outdoor_temp.unwrap_or(0.0) > 25.0 {
                "высокие температуры"
            } else {
                "комфортная температура"
            };
            let outdoor_dew = input.outdoor.and_then(|r| {
                current_hour.map(|h| {
                    crate::report::compute_dew_point_c(
                        r.temperature_c,
                        h.relative_humidity_pct.unwrap_or(0.0),
                    )
                })
            });
            sport_cards.push(InsightCard {
                title: "Бег на воздухе".to_owned(),
                status: run_comfort.to_owned(),
                details: format!("Точка росы {:.0}°C, УФ {}", outdoor_dew.unwrap_or(0.0), uv),
            });

            // Открытая вода / Плавание
            if outdoor_temp.unwrap_or(0.0) >= 18.0 {
                sport_cards.push(InsightCard {
                    title: "Открытая вода / Плавание".to_owned(),
                    status: format!("Температура {:.0}°C", outdoor_temp.unwrap_or(0.0)),
                    details: if outdoor_temp.unwrap_or(0.0) >= 22.0 {
                        "комфортно для плавания".to_owned()
                    } else {
                        "прохладно, для закалённых".to_owned()
                    },
                });
            }
        }

        // Карточки природы
        let mut nature_cards: Vec<InsightCard> = Vec::new();

        if snow_depth >= 2.0 || snowfall_24h > 0.0 || snowfall_48h > 0.0 {
            // Снег и уборка
            let total_snow = snowfall_24h + snowfall_48h;
            if total_snow >= 5.0 {
                nature_cards.push(InsightCard {
                    title: "Сильный снегопад".to_owned(),
                    status: format!("Прирост {:.1} см за 48ч", total_snow),
                    details: "Расчистка снега".to_owned(),
                });
            }
            // Переход через 0
            let crossed_zero = input
                .forecast
                .as_ref()
                .map(|f| {
                    f.daily.iter().any(|d| {
                        (d.date == today || d.date == today - chrono::Duration::days(1))
                            && d.temperature_min_c.unwrap_or(0.0) < 0.0
                            && d.temperature_max_c.unwrap_or(0.0) > 0.0
                    })
                })
                .unwrap_or(false);
            if crossed_zero {
                nature_cards.push(InsightCard {
                    title: "Наледь и корка".to_owned(),
                    status: "Переход через ноль".to_owned(),
                    details: "Трасса станет скользкой".to_owned(),
                });
            }
            if outdoor_temp.unwrap_or(0.0) <= -20.0 {
                nature_cards.push(InsightCard {
                    title: "Сильный мороз".to_owned(),
                    status: format!("{}°C", outdoor_temp.unwrap_or(0.0).round() as i64),
                    details: "Экстремальное выхолаживание".to_owned(),
                });
            }
        } else {
            // Заморозки и почва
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
            if min_temp <= 0.0 {
                nature_cards.push(InsightCard {
                    title: "Ночные заморозки".to_owned(),
                    status: format!("{:.0}°C", min_temp),
                    details: "Ночные заморозки".to_owned(),
                });
            }
            if let Some(soil_t) = soil_temp_c {
                nature_cards.push(InsightCard {
                    title: "Температура почвы".to_owned(),
                    status: format!("{:.0}°C", soil_t),
                    details: if soil_t > 5.0 {
                        "Грунт прогрелся".to_owned()
                    } else {
                        "Грунт ещё холодный".to_owned()
                    },
                });
            }
            if let Some(soil_m) = soil_moisture {
                nature_cards.push(InsightCard {
                    title: "Влажность почвы".to_owned(),
                    status: format!("{:.0}%", soil_m),
                    details: "Влажность верхнего слоя".to_owned(),
                });
            }
        }

        Self {
            holidays_today,
            sport_cards,
            nature_cards,
        }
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
    pub enabled_screens: Vec<crate::voice_cmd::ScreenId>,
}

impl SettingsScreenView {
    pub fn from_input(config: &StationConfig, ip_or_host: &str, port: u16) -> Self {
        let voice_name = match config.voice_profile {
            crate::config::VoiceProfile::Eugene => "Евгений",
            crate::config::VoiceProfile::EugeneWarm => "Евгений (тёплый)",
            crate::config::VoiceProfile::Kseniya => "Ксения",
            crate::config::VoiceProfile::XeniaSoft => "Ксения (мягкая)",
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
    pub active_screen: crate::voice_cmd::ScreenId,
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
            mode: StationMode::Online,
            time_synced: true,
            forecast_stale: matches!(
                input.freshness,
                ForecastFreshness::Stale { .. } | ForecastFreshness::OutsideValidity { .. }
            ),
            local_time_hhmm: local_time(input.now, options.utc_offset_seconds)
                .map(|t| (t.hour(), t.minute())),
            active_alert: None,
        };

        let dashboard = DashboardView::from_input(input, options, config, &config.location_name);
        let hourly = HourlyScreenView::from_input(input, config);
        let weekly = WeeklyScreenView::from_input(input, config);
        let graphs = GraphsScreenView::from_input(history, baro_trend);
        let insights = InsightsScreenView::from_input(input, config);
        let slideshow = SlideshowScreenView::from_config(config);
        let settings = SettingsScreenView::from_input(config, ip_or_host, port);

        Self {
            active_screen: crate::voice_cmd::ScreenId::MainHybrid,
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
        let view = GraphsScreenView::from_input(&history, Some(BarometerTrend::Rising));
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
        assert!(!view.sport_cards.is_empty());
        assert!(!view.nature_cards.is_empty());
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
        assert_eq!(view.qr_portal_url, "http://192.168.1.50:8080/");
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
        assert_eq!(state.active_screen, crate::voice_cmd::ScreenId::MainHybrid);
        assert_eq!(state.status_bar.local_time_hhmm, Some((12, 30)));
        assert_eq!(state.settings.location_name, "Пермь");
    }
}
