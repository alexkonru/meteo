use chrono::{DateTime, Duration, Timelike, Utc};
use core_logic::config::StationConfig;
use core_logic::geocoding::parse_geocoding;
use core_logic::history::{PressureHistory, PressureSample};
use core_logic::open_meteo::parse_forecast;
use core_logic::report::{
    PressureUnit, ReportInput, ReportIntent, ReportOptions, pressure_to_msl_hpa,
};
use core_logic::ui_model::StationUiState;
use core_logic::voice_cmd::{ParseOutcome, parse_voice_query};
use core_logic::{
    DailyForecast, ForecastFreshness, ForecastSnapshot, HolidayCalendar, HolidayEvent,
    HourlyForecast, IndoorReading, OutdoorReading,
};
use qrcode::render::svg as svg_render;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{BufReader, Read, Write};
use std::net::{TcpListener, TcpStream};
use std::ops::Neg;
use std::path::{Path, PathBuf};
use std::rc::Rc;
use std::time::Duration as StdDuration;

const DEFAULT_LATITUDE: f64 = 58.0105;
const DEFAULT_LONGITUDE: f64 = 56.2502;
const DEFAULT_ALTITUDE_M: f32 = 120.0;
const DEFAULT_UTC_OFFSET_SECONDS: i32 = 18_000;
const FORECAST_MAX_AGE_HOURS: i64 = 3;

fn main() {
    if let Err(error) = run() {
        eprintln!("error: {error}");
        std::process::exit(1);
    }
}

fn run() -> Result<(), Box<dyn Error>> {
    let mut config = Config::parse(env::args().skip(1))?;
    if config.show_help {
        print_help();
        return Ok(());
    }

    let now = Utc::now();
    let local_date = local_date(now, config.utc_offset_seconds);

    let calendar = load_calendar(&config)?;
    let holidays = holidays_for(&calendar, local_date);

    let mut station_config = load_station_config(&config)?;
    if config.save_config {
        save_station_config(&config, &station_config)?;
    }

    if let Some(city) = &config.search_city {
        let locations = search_city(city)?;
        for loc in &locations {
            println!(
                "{} — {}, {}: {:.4}°, {:.4}°, elev={:?} m, pop={:?}, feature={}",
                loc.name,
                loc.admin1,
                loc.country,
                loc.latitude,
                loc.longitude,
                loc.elevation_m,
                loc.population,
                loc.feature_code
            );
        }
        if let Some(loc) = locations.first() {
            config.latitude = loc.latitude;
            config.longitude = loc.longitude;
            config.altitude_m = loc.elevation_m.unwrap_or(config.altitude_m);
            station_config.apply_geo_location(loc);
            println!(
                "selected: {} ({:.4}°, {:.4}°, elev={:?} m)",
                loc.name, loc.latitude, loc.longitude, loc.elevation_m
            );
        }
    }

    let mut forecast = load_cached_forecast(&config)?;
    if config.fetch {
        match fetch_forecast(&config) {
            Ok(fetched) => {
                save_forecast(&config.cache_path, &fetched)?;
                forecast = Some(fetched);
                println!("forecast: downloaded and cached");
            }
            Err(error) => {
                eprintln!("warning: download failed ({error}); using cached forecast");
            }
        }
    }

    let freshness = match &forecast {
        Some(forecast) => forecast.freshness(now, Duration::hours(FORECAST_MAX_AGE_HOURS)),
        None => ForecastFreshness::Missing,
    };
    let sensors = load_sensors(&config, now)?;
    let raw_outdoor = sensors.outdoor;
    let raw_indoor = sensors.indoor;

    let connected = config.fetch && freshness.usable_offline();

    // ---- mutable server state -------------------------------------------
    let station_config = Rc::new(RefCell::new(station_config));
    let history = Rc::new(RefCell::new(PressureHistory::new()));
    let photos: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

    // Seed history with the latest raw sensor reading (calibration applied
    // dynamically inside build_ui_state).
    {
        let mut h = history.borrow_mut();
        let pressure = raw_indoor
            .as_ref()
            .map(|i| i.pressure_hpa)
            .unwrap_or(1013.2);
        h.push(
            PressureSample {
                at: now,
                pressure_hpa: pressure,
            },
            Duration::hours(24),
        );
    }

    // When there is no real forecast, fall back to the demo forecast and
    // prefill the pressure history with a smooth 24-hour sinusoid (1008..1016 hPa)
    // so that /api/state always returns live numbers for every screen.
    if forecast.is_none() {
        let demo = build_demo_forecast(now, config.utc_offset_seconds);
        forecast = Some(demo);
        let mut h = history.borrow_mut();
        for i in 0..24 {
            let at = now - Duration::hours(23 - i);
            let phase = 2.0 * std::f32::consts::PI * (i as f32) / 24.0;
            let pressure = 1012.0 + 4.0 * phase.sin();
            h.push(
                PressureSample {
                    at,
                    pressure_hpa: pressure,
                },
                Duration::hours(24),
            );
        }
        // Put the actual latest reading on top.
        let pressure = raw_indoor
            .as_ref()
            .map(|i| i.pressure_hpa)
            .unwrap_or(1013.2);
        h.push(
            PressureSample {
                at: now,
                pressure_hpa: pressure,
            },
            Duration::hours(24),
        );
    }

    let port = config.serve_port.unwrap_or(8080);
    let initial_ui = build_ui_state(
        &station_config.borrow(),
        &history.borrow(),
        now,
        connected,
        &raw_outdoor,
        &raw_indoor,
        forecast.as_ref(),
        freshness,
        &holidays,
        port,
    );

    let play_flag = config.play;

    let state = Rc::new(RefCell::new(ServerState {
        config,
        station_config,
        ui_state: Rc::new(RefCell::new(initial_ui)),
        forecast: Rc::new(RefCell::new(forecast)),
        history,
        raw_outdoor,
        raw_indoor,
        holidays,
        now,
        connected,
        freshness,
        play: play_flag,
        photos,
    }));

    // Временный Ref здесь нельзя держать в условии if-let: в edition 2021
    // он живёт до конца всего блока и RefCell остаётся borrowed на всё
    // время работы сервера, ломая borrow_mut() в обработчиках POST.
    let serve_port = state.borrow().config.serve_port;
    if let Some(serve_port) = serve_port {
        run_web_server(serve_port, Rc::clone(&state))?;
    } else {
        // CLI mode (no --serve): resolve tokens for --query / --intent and
        // optionally play them via rodio.
        let (
            query_val,
            intent_val,
            play_flag,
            data_dir_val,
            utc_offset_val,
            now_val,
            connected_val,
            freshness_val,
            holidays_val,
            raw_outdoor_val,
            raw_indoor_val,
            forecast_clone,
            baro_trend_val,
            sc_val,
        ) = {
            let st = state.borrow();
            let sc = st.station_config.borrow();
            let forecast_clone = st.forecast.borrow().clone();
            let baro_trend = st.history.borrow().trend(st.now, Duration::hours(3), 1.0);
            (
                st.config.query.clone(),
                st.config.intent,
                st.play,
                st.config.data_dir.clone(),
                sc.utc_offset_seconds,
                st.now,
                st.connected,
                st.freshness,
                st.holidays.clone(),
                st.raw_outdoor,
                st.raw_indoor,
                forecast_clone,
                baro_trend,
                sc.clone(),
            )
        };

        let options = ReportOptions {
            utc_offset_seconds: sc_val.utc_offset_seconds,
            include_time: true,
            max_holidays: 2,
            pressure_unit: sc_val.pressure_unit,
            detailed: sc_val.detailed_temp,
        };
        let (outdoor_cal, indoor_cal) =
            calibrate_readings(&sc_val, raw_outdoor_val, raw_indoor_val);
        let input = ReportInput {
            now: now_val,
            connected: connected_val,
            outdoor: outdoor_cal.as_ref(),
            indoor: indoor_cal.as_ref(),
            forecast: forecast_clone.as_ref(),
            freshness: freshness_val,
            holidays: &holidays_val,
            baro_trend: baro_trend_val,
        };

        let tokens = if let Some(query) = &query_val {
            match parse_voice_query(query, sc_val.voice_profile.gender()) {
                ParseOutcome::Command(cmd) => cmd.response_tokens(&input, &options),
                ParseOutcome::HeardNothing(t) => vec![t.to_owned()],
                ParseOutcome::NotUnderstood => vec!["err_not_understood".to_owned()],
            }
        } else {
            core_logic::report::build_report(&input, &options, intent_val)
        };

        println!("tokens: {:?}", tokens);

        if play_flag {
            let local_hour = now_val
                .with_timezone(&chrono::FixedOffset::east_opt(utc_offset_val).unwrap())
                .hour();
            let gain = sc_val.effective_audio_gain(Some(local_hour));
            let paths =
                resolve_tokens_to_paths(&data_dir_val, sc_val.voice_profile.dir_name(), &tokens);
            if !paths.is_empty()
                && let Err(e) = play_audio(&paths, gain)
            {
                eprintln!("play error: {e}");
            }
        }
    }

    Ok(())
}

/// Единое изменяемое состояние веб-сервера. Все поля, которые могут
/// меняться в runtime (конфигурация, состояние UI, прогноз, история),
/// находятся внутри Rc<RefCell<...>>.
struct ServerState {
    config: Config,
    station_config: Rc<RefCell<StationConfig>>,
    ui_state: Rc<RefCell<StationUiState>>,
    forecast: Rc<RefCell<Option<ForecastSnapshot>>>,
    history: Rc<RefCell<PressureHistory>>,
    raw_outdoor: Option<OutdoorReading>,
    raw_indoor: Option<IndoorReading>,
    holidays: Vec<HolidayEvent>,
    now: DateTime<Utc>,
    connected: bool,
    freshness: ForecastFreshness,
    play: bool,
    photos: Rc<RefCell<Vec<String>>>,
}

/// Единая функция калибровки датчиков: применяет офсеты из StationConfig и,
/// при включённом QNH, один раз приводит давление к уровню моря. Результат
/// идёт и на экран, и в голосовые ответы, чтобы значения всегда совпадали.
fn calibrate_readings(
    sc: &StationConfig,
    raw_out: Option<OutdoorReading>,
    raw_in: Option<IndoorReading>,
) -> (Option<OutdoorReading>, Option<IndoorReading>) {
    let outdoor = raw_out.map(|r| OutdoorReading {
        temperature_c: sc.calibrated_outdoor_temp(r.temperature_c),
        sampled_at: r.sampled_at,
    });
    let mut indoor = raw_in.map(|r| IndoorReading {
        temperature_c: sc.calibrated_indoor_temp(r.temperature_c),
        relative_humidity_pct: sc.calibrated_indoor_humidity(r.relative_humidity_pct),
        pressure_hpa: sc.calibrated_pressure(r.pressure_hpa),
        sampled_at: r.sampled_at,
    });
    if sc.pressure_sea_level
        && let Some(indoor_reading) = &mut indoor
    {
        let outdoor_temp = outdoor.as_ref().map(|o| o.temperature_c);
        indoor_reading.pressure_hpa =
            pressure_to_msl_hpa(indoor_reading.pressure_hpa, sc.altitude_m, outdoor_temp);
    }
    (outdoor, indoor)
}

/// Пересобирает StationUiState из текущих данных. Вызывается при каждом
/// запросе к /api/state и после обновления конфигурации, чтобы клиент
/// всегда получал актуальные числа (единицы давления, офсеты, анимация).
#[allow(clippy::too_many_arguments)]
fn build_ui_state(
    station_config: &StationConfig,
    history: &PressureHistory,
    now: DateTime<Utc>,
    connected: bool,
    raw_outdoor: &Option<OutdoorReading>,
    raw_indoor: &Option<IndoorReading>,
    forecast: Option<&ForecastSnapshot>,
    freshness: ForecastFreshness,
    holidays: &[HolidayEvent],
    port: u16,
) -> StationUiState {
    let (outdoor, indoor) = calibrate_readings(station_config, *raw_outdoor, *raw_indoor);

    let options = ReportOptions {
        utc_offset_seconds: station_config.utc_offset_seconds,
        include_time: true,
        max_holidays: 2,
        pressure_unit: station_config.pressure_unit,
        detailed: station_config.detailed_temp,
    };
    let baro_trend = history.trend(now, Duration::hours(3), 1.0);
    let input = ReportInput {
        now,
        connected,
        outdoor: outdoor.as_ref(),
        indoor: indoor.as_ref(),
        forecast,
        freshness,
        holidays,
        baro_trend,
    };
    StationUiState::build(
        &input,
        &options,
        station_config,
        history,
        baro_trend,
        "0.0.0.0",
        port,
    )
}

fn run_web_server(port: u16, state: Rc<RefCell<ServerState>>) -> Result<(), Box<dyn Error>> {
    let listener = TcpListener::bind(("0.0.0.0", port))?;
    println!("Веб-портал настроек запущен на http://0.0.0.0:{}", port);

    for stream in listener.incoming() {
        match stream {
            Ok(mut stream) => {
                let response = match handle_request(&mut stream, &state, port) {
                    Ok(r) => r,
                    Err(e) => {
                        eprintln!("request error: {e}");
                        http_response(500, "text/plain", "Internal Server Error")
                    }
                };
                let _ = stream.write_all(response.as_bytes());
                let _ = stream.flush();
            }
            Err(e) => {
                eprintln!("Web server connection error: {e}");
            }
        }
    }
    Ok(())
}

fn qr_matrix_svg(url: &str) -> Result<String, Box<dyn Error>> {
    let code = qrcode::QrCode::new(url.as_bytes())
        .map_err(|e| Box::<dyn Error>::from(format!("qr encode error: {e}")))?;
    let svg = code
        .render::<svg_render::Color>()
        .module_dimensions(4, 4)
        .build();
    let start = svg
        .find("<svg")
        .ok_or_else(|| "qr svg: missing <svg element".to_string())?;
    Ok(svg[start..].to_owned())
}

fn handle_request(
    stream: &mut TcpStream,
    state: &Rc<RefCell<ServerState>>,
    port: u16,
) -> Result<String, Box<dyn Error>> {
    // Полное чтение HTTP-запроса: сначала заголовки (до \r\n\r\n), затем
    // дочитываем тело до Content-Length. Это нужно, например, для загрузки
    // фото в POST /api/photos: JSON с base64-снимком заметно больше 8 КБ.
    const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
    let mut request_bytes: Vec<u8> = Vec::new();
    {
        let mut chunk = [0u8; 8192];
        loop {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            request_bytes.extend_from_slice(&chunk[..n]);
            if request_bytes.windows(4).any(|w| w == b"\r\n\r\n") {
                break;
            }
        }
    }
    if request_bytes.is_empty() {
        return Ok(String::new());
    }

    let header_end = request_bytes
        .windows(4)
        .position(|w| w == b"\r\n\r\n")
        .map_or(request_bytes.len(), |pos| pos + 4);
    let head = String::from_utf8_lossy(&request_bytes[..header_end]);
    let content_length = head
        .lines()
        .filter_map(|line| {
            let (name, value) = line.split_once(':')?;
            if name.trim().eq_ignore_ascii_case("content-length") {
                value.trim().parse::<usize>().ok()
            } else {
                None
            }
        })
        .next()
        .unwrap_or(0);

    let total_needed = header_end.saturating_add(content_length);
    if total_needed > MAX_BODY_BYTES {
        return Ok(http_response(413, "text/plain", "Payload Too Large"));
    }
    {
        let mut chunk = [0u8; 8192];
        while request_bytes.len() < total_needed {
            let n = stream.read(&mut chunk)?;
            if n == 0 {
                break;
            }
            request_bytes.extend_from_slice(&chunk[..n]);
        }
    }

    let request = String::from_utf8_lossy(&request_bytes);
    let first_line = request.lines().next().unwrap_or("");
    let parts: Vec<&str> = first_line.split_whitespace().collect();
    if parts.len() < 2 {
        return Ok(http_response(400, "text/plain", "Bad Request"));
    }
    let method = parts[0];
    let path = parts[1];

    // Тело строго по Content-Length: если клиент прислал больше данных
    // (или дочитать не удалось), обрезаем ровно до объявленной длины.
    let end = total_needed.min(request_bytes.len());
    let body = String::from_utf8_lossy(&request_bytes[header_end.min(end)..end]).into_owned();

    match (method, path) {
        ("GET", "/") => {
            let qr = qr_matrix_svg(&format!("http://127.0.0.1:{}/config", port))?;
            let html = HTML_SIMULATOR.replace("__QR_SETTINGS__", &qr);
            Ok(http_response(200, "text/html; charset=utf-8", &html))
        }
        ("GET", "/config") => {
            let qr = qr_matrix_svg(&format!("http://127.0.0.1:{}/config", port))?;
            let html = HTML_CONFIG.replace("__QR_CONFIG__", &qr);
            Ok(http_response(200, "text/html; charset=utf-8", &html))
        }
        ("GET", "/api/state") => {
            let st = state.borrow();
            let updated = build_ui_state(
                &st.station_config.borrow(),
                &st.history.borrow(),
                st.now,
                st.connected,
                &st.raw_outdoor,
                &st.raw_indoor,
                st.forecast.borrow().as_ref(),
                st.freshness,
                &st.holidays,
                port,
            );
            *st.ui_state.borrow_mut() = updated;
            drop(st);
            let json = serde_json::to_string(&*state.borrow().ui_state.borrow())?;
            Ok(http_response(200, "application/json", &json))
        }
        ("GET", "/api/config") => {
            let st = state.borrow();
            let json = serde_json::to_string(&*st.station_config.borrow())?;
            Ok(http_response(200, "application/json", &json))
        }
        ("GET", "/api/photos") => {
            let st = state.borrow();
            let json = serde_json::to_string(&*st.photos.borrow())?;
            Ok(http_response(200, "application/json", &json))
        }
        ("POST", "/api/photos") => {
            let photo: serde_json::Value = serde_json::from_str(&body)?;
            let data_url = photo
                .get("dataUrl")
                .and_then(|v| v.as_str())
                .ok_or_else(|| "missing dataUrl".to_string())?;
            {
                let st = state.borrow_mut();
                st.photos.borrow_mut().push(data_url.to_owned());
            }
            let json = serde_json::to_string(&serde_json::json!({"ok": true}))?;
            Ok(http_response(200, "application/json", &json))
        }
        ("POST", "/api/config") => {
            let new_config: StationConfig = serde_json::from_str(&body)?;
            new_config.validate()?;
            {
                let st = state.borrow_mut();
                *st.station_config.borrow_mut() = new_config.clone();
                let updated = build_ui_state(
                    &st.station_config.borrow(),
                    &st.history.borrow(),
                    st.now,
                    st.connected,
                    &st.raw_outdoor,
                    &st.raw_indoor,
                    st.forecast.borrow().as_ref(),
                    st.freshness,
                    &st.holidays,
                    port,
                );
                *st.ui_state.borrow_mut() = updated;
            }
            // Сохраняем обновлённую конфигурацию на диск.
            let st_ref = state.borrow();
            let sc = st_ref.station_config.borrow();
            let mut cfg_for_save = st_ref.config.clone();
            cfg_for_save.latitude = sc.latitude;
            cfg_for_save.longitude = sc.longitude;
            cfg_for_save.altitude_m = sc.altitude_m;
            cfg_for_save.utc_offset_seconds = sc.utc_offset_seconds;
            cfg_for_save.pressure_unit = sc.pressure_unit;
            cfg_for_save.serve_port = Some(port);
            save_station_config(&cfg_for_save, &sc)?;
            let json = serde_json::to_string(&*st_ref.ui_state.borrow())?;
            Ok(http_response(200, "application/json", &json))
        }
        ("POST", "/api/voice") => {
            let req: VoiceRequest = serde_json::from_str(&body)?;
            let (
                now_val,
                connected_val,
                freshness_val,
                holidays_val,
                data_dir_val,
                play_flag,
                forecast_clone,
                sc_val,
            ) = {
                let st = state.borrow();
                let sc = st.station_config.borrow();
                (
                    st.now,
                    st.connected,
                    st.freshness,
                    st.holidays.clone(),
                    st.config.data_dir.clone(),
                    st.play,
                    st.forecast.borrow().clone(),
                    sc.clone(),
                )
            };
            let options = ReportOptions {
                utc_offset_seconds: sc_val.utc_offset_seconds,
                include_time: true,
                max_holidays: 2,
                pressure_unit: sc_val.pressure_unit,
                detailed: sc_val.detailed_temp,
            };
            let (raw_outdoor_val, raw_indoor_val) = {
                let st = state.borrow();
                (st.raw_outdoor, st.raw_indoor)
            };
            let (outdoor_cal, indoor_cal) =
                calibrate_readings(&sc_val, raw_outdoor_val, raw_indoor_val);
            let input = ReportInput {
                now: now_val,
                connected: connected_val,
                outdoor: outdoor_cal.as_ref(),
                indoor: indoor_cal.as_ref(),
                forecast: forecast_clone.as_ref(),
                freshness: freshness_val,
                holidays: &holidays_val,
                baro_trend: {
                    let st = state.borrow();
                    st.history.borrow().trend(now_val, Duration::hours(3), 1.0)
                },
            };
            let (tokens, navigate_to) =
                match parse_voice_query(&req.query, sc_val.voice_profile.gender()) {
                    ParseOutcome::Command(cmd) => {
                        let tokens = cmd.response_tokens(&input, &options);
                        let navigate = match &cmd {
                            // В JSON идёт web-ключ экрана (main, hourly, ...),
                            // а в WAV-токенах — реальный nav_token из аудиобанка.
                            core_logic::voice_cmd::VoiceCommand::Navigate(screen) => {
                                Some(screen.web_key().to_owned())
                            }
                            _ => None,
                        };
                        (tokens, navigate)
                    }
                    ParseOutcome::HeardNothing(t) => (vec![t.to_owned()], None),
                    ParseOutcome::NotUnderstood => (vec!["err_not_understood".to_owned()], None),
                };

            // Real WAV playback when --play is set.
            if play_flag {
                let local_hour = now_val
                    .with_timezone(
                        &chrono::FixedOffset::east_opt(sc_val.utc_offset_seconds).unwrap(),
                    )
                    .hour();
                let gain = sc_val.effective_audio_gain(Some(local_hour));
                let paths = resolve_tokens_to_paths(
                    &data_dir_val,
                    sc_val.voice_profile.dir_name(),
                    &tokens,
                );
                if !paths.is_empty()
                    && let Err(e) = play_audio(&paths, gain)
                {
                    eprintln!("play error: {e}");
                }
            }

            let mut json = serde_json::json!({
                "tokens": tokens,
                "query": req.query
            });
            if let Some(nav) = navigate_to {
                json.as_object_mut()
                    .unwrap()
                    .insert("navigate_to".to_owned(), serde_json::Value::String(nav));
            }
            Ok(http_response(
                200,
                "application/json",
                &serde_json::to_string(&json)?,
            ))
        }
        _ => Ok(http_response(404, "text/plain", "Not Found")),
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct VoiceRequest {
    query: String,
}

fn http_response(status: u16, content_type: &str, body: &str) -> String {
    let status_text = match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        413 => "Payload Too Large",
        _ => "Unknown",
    };
    format!(
        "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{}",
        status,
        status_text,
        content_type,
        body.len(),
        body
    )
}

const HTML_SIMULATOR: &str = r##"<!DOCTYPE html>
<html lang="ru">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no">
<title>Метеостанция 480×320</title>
<style>
* { box-sizing: border-box; margin: 0; padding: 0; }
html, body { height: 100%; margin: 0; background: #05070B; color: #E2E8F0; font-family: 'Segoe UI', Tahoma, Geneva, Verdana, sans-serif; overflow: hidden; }
body { display: flex; align-items: center; justify-content: center; }
.sim-wrap { width: 100vw; height: 100vh; display: flex; align-items: center; justify-content: center; }
.screen { width: 480px; height: 320px; background: #070A10; border: 1px solid #1E293B; border-radius: 12px; position: relative; overflow: hidden; box-shadow: 0 25px 80px rgba(0,0,0,0.7); display: flex; flex-direction: column; }
.status-bar { height: 28px; flex-shrink: 0; background: #070A10; border-bottom: 1px solid #1E293B; display: flex; align-items: center; justify-content: space-between; padding: 0 7px; z-index: 10; }
.status-left { display: flex; align-items: center; gap: 6px; }
.status-center { position: absolute; left: 50%; transform: translateX(-50%); }
.status-right { display: flex; align-items: center; gap: 6px; }
.status-left .city { color: #E2E8F0; font-size: 13px; font-weight: 600; }
.status-center .date { color: #94A3B8; font-size: 13px; white-space: nowrap; }
.status-right .time { color: #F8FAFC; font-size: 14px; font-weight: 700; font-variant-numeric: tabular-nums; }
.status-bar svg { display: block; }
.wifi { width: 15px; height: 15px; }
.speaker { width: 14px; height: 14px; }
.viewport { flex: 1; position: relative; overflow: hidden; }
#weather-canvas { position: absolute; inset: 0; pointer-events: none; z-index: 1; width: 100%; height: 100%; }
.screen-content { position: absolute; top: 0; left: 0; right: 0; bottom: 0; display: none; overflow: hidden; z-index: 2; }
.screen-content.active { display: block; }

.nav-arrow { position: absolute; top: 50%; transform: translateY(-50%); width: 22px; height: 44px; background: transparent; border: none; box-shadow: none; color: rgba(148, 163, 184, 0.55); z-index: 20; cursor: pointer; display: flex; align-items: center; justify-content: center; user-select: none; }
.nav-arrow:hover { background: transparent; color: #F8FAFC; }
.nav-prev { left: 2px; }
.nav-next { right: 2px; }
.nav-arrow svg { width: 18px; height: 18px; fill: none; stroke: currentColor; stroke-width: 2.5; stroke-linecap: round; stroke-linejoin: round; }

.mic-btn { position: absolute; bottom: 6px; right: 6px; width: 28px; height: 28px; background: transparent; border: none; box-shadow: none; z-index: 25; cursor: pointer; display: flex; align-items: center; justify-content: center; color: #38BDF8; }
.mic-btn:hover { background: transparent; color: #F8FAFC; }
.mic-btn svg { width: 18px; height: 18px; fill: none; stroke: currentColor; stroke-width: 2; stroke-linecap: round; stroke-linejoin: round; }

.modal { position: absolute; top: 0; left: 0; right: 0; bottom: 28px; background: rgba(15,23,42,0.96); z-index: 30; display: none; flex-direction: column; gap: 8px; padding: 10px; }
.modal.active { display: flex; }
.modal h3 { color: #38BDF8; font-size: 11px; font-weight: 700; text-transform: uppercase; letter-spacing: 0.08em; margin: 0; }
.modal input[type=text] { width: 100%; padding: 6px 8px; background: #16213E; border: 1px solid #334155; border-radius: 6px; color: #E0E0E0; font-size: 13px; outline: none; }
.modal input[type=text]:focus { border-color: #2563EB; }
.chip-row { display: grid; grid-template-columns: 1fr 1fr; gap: 6px; flex: 1; }
.chip { background: #16213E; border: 1px solid #334155; border-radius: 6px; padding: 7px 8px; color: #E0E0E0; font-size: 12px; text-align: left; cursor: pointer; }
.chip:hover { background: #1F3A5F; }
.modal-actions { display: flex; gap: 6px; margin-top: 6px; }
.btn { flex: 1; background: #2563EB; border: none; border-radius: 6px; padding: 7px; color: #fff; font-size: 12px; font-weight: 700; cursor: pointer; }
.btn.secondary { background: #1E293B; color: #E2E8F0; }
.btn:hover { filter: brightness(1.15); }

.main-grid { display: grid; grid-template-columns: 1fr 1fr; grid-template-rows: 1fr 36px; gap: 8px; height: 100%; padding: 8px 36px 8px 36px; }
.card { background: rgba(30,41,59,0.55); border: 1px solid #334155; border-radius: 10px; height: 100%; display: flex; flex-direction: column; overflow: hidden; padding: 8px 12px; }
.card.outdoor { border-top: 2px solid #38BDF8; }
.card.indoor { border-top: 2px solid #F59E0B; }
.card-title { font-size: 13px; font-weight: 700; text-transform: uppercase; letter-spacing: 0.1em; margin-bottom: 6px; }
.card-body { flex: 1; min-height: 0; display: flex; flex-direction: column; align-items: center; justify-content: center; }
.big-temp { font-size: 50px; font-weight: 700; color: #F8FAFC; line-height: 1; font-variant-numeric: tabular-nums; }
.feels { font-size: 14px; color: #94A3B8; margin-top: 6px; }
.card-footer { border-top: 1px solid rgba(71,85,105,0.4); padding-top: 6px; }
.detail-row { font-size: 13px; color: #CBD5E1; margin-top: 4px; white-space: nowrap; display: flex; justify-content: space-between; }
.detail-row b { color: #64748B; font-weight: 600; }
.pressure-strip { grid-column: 1 / 3; height: 36px; display: flex; align-items: center; justify-content: center; gap: 12px; background: rgba(30,41,59,0.55); border: 1px solid #334155; border-radius: 8px; }
.pressure-strip .ps-label { font-size: 12px; color: #8892B0; }
.pressure-strip .ps-value { font-size: 16px; font-weight: 700; color: #38BDF8; font-variant-numeric: tabular-nums; }
.pressure-strip .ps-trend { font-size: 13px; color: #10B981; font-weight: 700; }

.big-screen { height: 100%; display: flex; flex-direction: column; padding: 8px 36px 12px 36px; }
.big-title { font-size: 14px; font-weight: 700; text-transform: uppercase; letter-spacing: 0.12em; margin-bottom: 4px; }
.big-row { flex: 1; display: flex; min-height: 0; }
.big-left { flex: 0 0 56%; display: flex; flex-direction: column; justify-content: center; padding-right: 12px; }
.big-right { flex: 1; display: grid; grid-template-columns: 1fr 1fr; grid-template-rows: 1fr 1fr; gap: 8px; padding-left: 12px; border-left: 1px solid #334155; }
.big-temp { font-size: 68px; font-weight: 700; color: #F8FAFC; line-height: 1; font-variant-numeric: tabular-nums; }
.big-sub { font-size: 17px; color: #CBD5E1; margin-top: 6px; }
.big-note { font-size: 13px; color: #94A3B8; margin-top: 4px; }
.plaque { background: rgba(30,41,59,0.55); border: 1px solid #334155; border-radius: 8px; padding: 4px 10px; display: flex; flex-direction: column; justify-content: center; gap: 2px; overflow: hidden; }
.plaque .p-label { font-size: 10px; color: #64748B; text-transform: uppercase; letter-spacing: 0.06em; white-space: nowrap; }
.plaque .p-value { font-size: 14px; font-weight: 700; color: #F8FAFC; font-variant-numeric: tabular-nums; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.plaque .p-sub { font-size: 10px; color: #94A3B8; white-space: nowrap; }
.plaque .p-value.trend-up { color: #10B981; }
.plaque .p-value.trend-down { color: #F97316; }
.outdoor-title { color: #38BDF8; }
.indoor-title { color: #F59E0B; }

.hourly-list { flex: 1; display: grid; grid-template-columns: repeat(4, 1fr); grid-template-rows: repeat(2, 1fr); gap: 6px; padding: 8px 26px; height: 100%; overflow: hidden; }
.hourly-card { background: rgba(30,41,59,0.55); border: 1px solid #334155; border-radius: 10px; padding: 4px; text-align: center; display: flex; flex-direction: column; align-items: center; justify-content: center; overflow: hidden; min-width: 0; }
.hourly-card .h-time { font-size: 12px; color: #94A3B8; }
.hourly-card .h-icon { margin: 2px 0; }
.hourly-card .h-icon svg { width: 24px; height: 24px; }
.hourly-card .h-temp { font-size: 20px; font-weight: 700; color: #F8FAFC; font-variant-numeric: tabular-nums; }
.hourly-card .h-bottom { display: flex; align-items: center; justify-content: center; gap: 5px; font-size: 10px; white-space: nowrap; }
.hourly-card .h-precip { color: #38BDF8; font-weight: 700; }
.hourly-card .h-wind { color: #94A3B8; }

.weekly-list { flex: 1; display: grid; grid-template-columns: repeat(7, minmax(0, 1fr)); grid-template-rows: 1fr; gap: 4px; padding: 8px 24px; height: 100%; overflow: hidden; }
.weekly-day { background: rgba(30,41,59,0.55); border: 1px solid #334155; border-radius: 10px; padding: 6px 2px; text-align: center; display: flex; flex-direction: column; align-items: center; overflow: hidden; min-width: 0; }
.weekly-day .d-name { font-size: 12px; font-weight: 700; color: #94A3B8; }
.weekly-day .d-name.weekend { color: #38BDF8; }
.weekly-day .d-date { font-size: 10px; color: #64748B; margin-bottom: 4px; }
.weekly-day .d-icon { margin-bottom: 4px; }
.weekly-day .d-icon svg { width: 24px; height: 24px; }
.weekly-day .d-max { font-size: 17px; font-weight: 700; color: #F8FAFC; font-variant-numeric: tabular-nums; white-space: nowrap; }
.weekly-day .d-min { font-size: 14px; color: #94A3B8; font-variant-numeric: tabular-nums; white-space: nowrap; }
.weekly-day .d-precip { font-size: 11px; color: #38BDF8; font-weight: 700; margin-top: 2px; }
.weekly-day .d-sum { font-size: 10px; color: #64748B; white-space: nowrap; }
.weekly-day .d-sum.wet { color: #94A3B8; }

.graphs-wrap { height: 100%; padding: 6px 24px 12px 24px; display: flex; flex-direction: column; overflow: hidden; }
.graph-header { display: flex; justify-content: space-between; align-items: center; margin-bottom: 6px; }
.graph-header .gh-title { font-size: 12px; font-weight: 700; color: #38BDF8; text-transform: uppercase; letter-spacing: 0.06em; white-space: nowrap; }
.graph-header .gh-now { font-size: 12px; color: #CBD5E1; white-space: nowrap; }
.graph-header .gh-now b { color: #F8FAFC; font-variant-numeric: tabular-nums; }
.graph-area { flex: 1; min-height: 0; background: #0F172A; border: 1px solid #334155; border-radius: 10px; overflow: hidden; }
.graph-area svg { display: block; width: 100%; height: 100%; }

.insights-list { height: 100%; padding: 12px 26px; display: flex; flex-direction: column; gap: 8px; overflow: hidden; }
.insight-row { display: flex; align-items: baseline; gap: 8px; font-size: 13px; line-height: 1.35; color: #CBD5E1; }
.insight-row .bullet { color: #38BDF8; font-weight: 700; flex-shrink: 0; }
.insight-row .ir-title { color: #F8FAFC; font-weight: 700; white-space: nowrap; }
.insight-row .ir-text { color: #CBD5E1; overflow: hidden; text-overflow: ellipsis; }
.insight-row.holiday .ir-title, .insight-row.holiday .ir-text { color: #60A5FA; }

.slideshow-wrap { height: 100%; display: flex; align-items: center; justify-content: center; }
  .slideshow-viewport { width: 100%; height: 100%; background: #0F172A; display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 10px; color: #64748B; font-size: 13px; text-align: center; overflow: hidden; position: relative; }
.slideshow-viewport img { width: 100%; height: 100%; object-fit: cover; display: none; }
.slideshow-viewport img.ready { display: block; }
.slideshow-placeholder { display: flex; flex-direction: column; align-items: center; gap: 10px; }
.slideshow-placeholder .sp-icon { width: 64px; height: 64px; color: #334155; fill: none; stroke: currentColor; stroke-width: 2; stroke-linecap: round; stroke-linejoin: round; }
.slideshow-caption { font-size: 12px; color: #94A3B8; }

.settings-list { height: 100%; padding: 6px 56px 8px 56px; display: flex; flex-direction: column; gap: 1px; overflow: hidden; }
.set-row { display: flex; align-items: center; justify-content: space-between; padding: 4px 10px; border-radius: 8px; cursor: pointer; user-select: none; }
.set-row:hover { background: rgba(56,189,248,0.08); }
.set-row .sr-label { font-size: 12px; color: #8892B0; }
.set-row .sr-value { font-size: 12px; font-weight: 700; color: #38BDF8; font-variant-numeric: tabular-nums; white-space: nowrap; }
.set-row .sr-btns { display: flex; align-items: center; gap: 10px; }
.set-row.static { cursor: default; }
.set-row.static:hover { background: transparent; }
.sr-btn { background: rgba(30,41,59,0.8); border: 1px solid #334155; border-radius: 6px; color: #CBD5E1; font-size: 12px; font-weight: 700; width: 26px; height: 22px; cursor: pointer; padding: 0; line-height: 1; }
.sr-btn:hover { color: #F8FAFC; border-color: #38BDF8; }
.set-row.phone-row { margin-top: 3px; border-top: 1px solid rgba(71,85,105,0.4); padding-top: 8px; }
.set-row.phone-row .sr-value { color: #F59E0B; }
.qr-overlay { position: absolute; top: 0; left: 0; right: 0; bottom: 0; background: rgba(7,10,16,0.97); z-index: 40; display: none; flex-direction: column; align-items: center; justify-content: center; gap: 8px; }
.qr-overlay.active { display: flex; }
.qr-overlay .qo-title { font-size: 13px; font-weight: 700; color: #38BDF8; text-transform: uppercase; letter-spacing: 0.1em; }
.qr-overlay .qr-matrix { background: #fff; padding: 8px; border-radius: 8px; }
.qr-overlay .qr-matrix svg { width: 170px; height: 170px; display: block; }
.qr-overlay .qo-url { font-size: 11px; color: #94A3B8; word-break: break-all; }
.qr-overlay .qo-hint { font-size: 11px; color: #64748B; text-align: center; }
.qo-close { background: #1E293B; border: 1px solid #334155; border-radius: 8px; padding: 6px 22px; color: #E2E8F0; font-size: 13px; font-weight: 700; cursor: pointer; }
.qo-close:hover { border-color: #38BDF8; color: #fff; }
.qr-url { margin-top: 6px; font-size: 10px; color: #94A3B8; text-align: center; word-break: break-all; }
</style>
</head>
<body>
<div class="sim-wrap">
<div class="screen">
<div class="status-bar">
<div class="status-left"><span id="status-wifi"></span><span class="city" id="city">Пермь</span></div>
<div class="status-center"><span class="date" id="date">Чт, 5 ноября</span></div>
<div class="status-right"><span id="status-speaker"></span><span class="time" id="time">12:30</span></div>
</div>

<div class="viewport">
<canvas id="weather-canvas" width="480" height="292"></canvas>
<div class="screen-content active" id="sc-main">
<div class="main-grid">
<div class="card outdoor">
<div class="card-title" style="color:#38BDF8">НА УЛИЦЕ</div>
<div class="card-body">
<div class="big-temp" id="d-outdoor">—°</div>
<div class="feels" id="d-feels">—</div>
</div>
<div class="card-footer">
<div class="detail-row"><b>Ветер:</b> <span id="d-wind">—</span></div>
<div class="detail-row"><b>Осадки:</b> <span id="d-precip">—</span></div>
</div>
</div>
<div class="card indoor">
<div class="card-title" style="color:#F59E0B">В ДОМЕ</div>
<div class="card-body">
<div class="big-temp" id="d-indoor">—°</div>
<div class="feels" id="d-indoor-feels">—</div>
</div>
<div class="card-footer">
<div class="detail-row"><b>Влажность:</b> <span id="d-humidity">—</span></div>
<div class="detail-row"><b>Точка росы:</b> <span id="d-dew">—</span></div>
</div>
</div>
<div class="pressure-strip">
<span class="ps-label">Атмосферное давление:</span>
<span class="ps-value" id="d-pressure">—</span>
<span class="ps-trend" id="d-trend">—</span>
</div>
</div>
</div>

<div class="screen-content" id="sc-outdoor">
<div class="big-screen">
<div class="big-title outdoor-title">ПОГОДА НА УЛИЦЕ</div>
<div class="big-row">
<div class="big-left">
<div class="big-temp" id="o-temp">—°</div>
<div class="big-sub" id="o-feels">—</div>
<div class="big-note" id="o-range">—</div>
<div class="big-note" id="o-icon-line">—</div>
</div>
<div class="big-right">
<div class="plaque"><span class="p-label">Ветер / порывы</span><span class="p-value" id="o-wind">—</span></div>
<div class="plaque"><span class="p-label">Осадки</span><span class="p-value" id="o-precip">—</span><span class="p-sub" id="o-precip-sub">—</span></div>
<div class="plaque"><span class="p-label">Атм. давление</span><span class="p-value" id="o-pressure">—</span><span class="p-sub" id="o-pressure-trend">—</span></div>
<div class="plaque"><span class="p-label">Видимость</span><span class="p-value" id="o-vis">—</span><span class="p-sub" id="o-sun">—</span></div>
</div>
</div>
</div>
</div>

<div class="screen-content" id="sc-indoor">
<div class="big-screen">
<div class="big-title indoor-title">КЛИМАТ В ДОМЕ</div>
<div class="big-row">
<div class="big-left">
<div class="big-temp" id="i-temp">—°</div>
<div class="big-sub" id="i-feels">—</div>
<div class="big-note">Оптимальный микроклимат: 20–23°C</div>
</div>
<div class="big-right">
<div class="plaque"><span class="p-label">Влажность</span><span class="p-value" id="i-humidity">—</span></div>
<div class="plaque"><span class="p-label">Точка росы</span><span class="p-value" id="i-dew">—</span></div>
<div class="plaque"><span class="p-label">Атм. давление</span><span class="p-value" id="i-pressure">—</span><span class="p-sub" id="i-trend">—</span></div>
<div class="plaque"><span class="p-label">Комфорт</span><span class="p-value" id="i-apparent">—</span></div>
</div>
</div>
</div>
</div>

<div class="screen-content" id="sc-hourly">
<div class="hourly-list" id="hourly-list"></div>
</div>

<div class="screen-content" id="sc-weekly">
<div class="weekly-list" id="weekly-list"></div>
</div>

<div class="screen-content" id="sc-graphs">
<div class="graphs-wrap">
<div class="graph-header">
<div class="gh-title" id="graph-title">ГРАФИК ДАВЛЕНИЯ (24 Ч)</div>
<div class="gh-now" id="graph-now">Сейчас: —</div>
</div>
<div class="graph-area" id="graph-area"></div>
</div>
</div>

<div class="screen-content" id="sc-insights">
<div class="insights-list" id="insights-list"></div>
</div>

<div class="screen-content" id="sc-slideshow">
<div class="slideshow-wrap">
<div class="slideshow-viewport" id="slideshow-viewport">
<div class="slideshow-placeholder">
<svg class="sp-icon" viewBox="0 0 24 24"><rect x="3" y="3" width="18" height="18" rx="2" ry="2"/><circle cx="8.5" cy="8.5" r="1.5"/><polyline points="21 15 16 10 5 21"/></svg>
<div class="slideshow-caption">Фотографии загружаются через настройки на телефоне</div>
</div>
</div>
</div>
</div>

<div class="screen-content" id="sc-settings">
<div class="settings-list">
<div class="set-row" onclick="cycleVoice()"><span class="sr-label">Голос диктора:</span><span class="sr-value" id="sv-voice">—</span></div>
<div class="set-row" onclick="cyclePressureUnit()"><span class="sr-label">Единицы давления:</span><span class="sr-value" id="sv-pressure">—</span></div>
<div class="set-row" onclick="toggleQnh()"><span class="sr-label">Давление на уровне моря (QNH):</span><span class="sr-value" id="sv-qnh">—</span></div>
<div class="set-row" onclick="toggleWindUnit()"><span class="sr-label">Единицы ветра:</span><span class="sr-value" id="sv-wind">—</span></div>
<div class="set-row" onclick="toggleDetail()"><span class="sr-label">Точность температуры:</span><span class="sr-value" id="sv-detail">—</span></div>
<div class="set-row" onclick="cycleAnimation()"><span class="sr-label">Анимация погоды:</span><span class="sr-value" id="sv-anim">—</span></div>
<div class="set-row static"><span class="sr-label">Громкость звука:</span><span class="sr-btns"><button class="sr-btn" onclick="adjustVolume(-5)">−</button><span class="sr-value" id="sv-volume">—</span><button class="sr-btn" onclick="adjustVolume(5)">+</button></span></div>
<div class="set-row phone-row" onclick="openQrOverlay()"><span class="sr-label">Настройка через телефон</span><span class="sr-value">QR-код и фото →</span></div>
</div>
</div>

<div class="qr-overlay" id="qr-overlay">
<div class="qo-title">Настройка через телефон</div>
<div class="qr-matrix" id="settings-qr">__QR_SETTINGS__</div>
<div class="qo-url" id="settings-qr-url">http://127.0.0.1:8080/config</div>
<div class="qo-hint">Wi-Fi • координаты • офсеты датчиков • фото слайд-шоу</div>
<button class="qo-close" onclick="closeQrOverlay()">Закрыть</button>
</div>

<div class="nav-arrow nav-prev" id="nav-prev"><svg viewBox="0 0 24 24"><polyline points="15 18 9 12 15 6"/></svg></div>
<div class="nav-arrow nav-next" id="nav-next"><svg viewBox="0 0 24 24"><polyline points="9 18 15 12 9 6"/></svg></div>

<button class="mic-btn" id="mic-btn">
<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="2" width="6" height="11" rx="3"/><path d="M19 10v2a7 7 0 0 1-14 0v-2"/><line x1="12" y1="19" x2="12" y2="22"/></svg>
</button>

<div class="modal" id="voice-modal">
<h3>Голосовой запрос</h3>
<input type="text" id="voice-query" placeholder="Голосовая фраза..." />
<div class="chip-row">
<button class="chip" onclick="sendVoiceCommand('погода сейчас')">Погода сейчас</button>
<button class="chip" onclick="sendVoiceCommand('на завтра')">На завтра</button>
<button class="chip" onclick="sendVoiceCommand('на неделю')">На неделю</button>
<button class="chip" onclick="sendVoiceCommand('что для лыж?')">Что для лыж?</button>
<button class="chip" onclick="sendVoiceCommand('какой праздник?')">Какой праздник?</button>
</div>
<div class="modal-actions">
<button class="btn" onclick="sendVoiceInput()">Отправить</button>
<button class="btn secondary" onclick="closeVoiceModal()">Закрыть</button>
</div>
</div>
</div>
</div>

<script>
const SCREENS_ALL = ['main','outdoor','indoor','hourly','weekly','graphs','insights','slideshow','settings'];
const SCREEN_ID_TO_KEY = {'MainHybrid':'main','MainOutdoor':'outdoor','MainIndoor':'indoor','Hourly':'hourly','Weekly':'weekly','Graphs':'graphs','Insights':'insights','Slideshow':'slideshow','Settings':'settings'};
const LABELS = {'main':'Главный','outdoor':'Улица','indoor':'Дом','hourly':'Почасовой','weekly':'Неделя','graphs':'Графики','insights':'Сезон','slideshow':'Слайд-шоу','settings':'Настройки'};
let SCREENS = [...SCREENS_ALL];
let current = 0;
let state = null;
let rawConfig = null;

function showScreen(i){
  if (SCREENS.length === 0) return;
  current = ((i % SCREENS.length) + SCREENS.length) % SCREENS.length;
  document.querySelectorAll('.screen-content').forEach(el=>el.classList.remove('active'));
  document.getElementById('sc-'+SCREENS[current]).classList.add('active');
  if(SCREENS[current]==='slideshow'){
    refreshSlideshow().then(()=>{ if(slideshowNeedsRender){ renderSlideshow((state&&state.slideshow)||{}); slideshowNeedsRender=false; } });
  }
}
function prev(){ showScreen(current-1); }
function next(){ showScreen(current+1); }

async function loadState(){
  try{
    const r = await fetch('/api/state');
    state = await r.json();
    if (state.settings && state.settings.enabled_screens){
      SCREENS = state.settings.enabled_screens.map(id=>SCREEN_ID_TO_KEY[id]).filter(Boolean);
      if (SCREENS.length===0) SCREENS = [...SCREENS_ALL];
      current = Math.min(current, SCREENS.length-1);
    }
    try{ rawConfig = await fetch('/api/config').then(rc=>rc.json()); }catch(e){}
    renderAll(state);
    updateClock();
  }catch(e){ console.error('loadState', e); }
}

function updateClock(){
  const now = new Date();
  document.getElementById('time').textContent = now.toLocaleTimeString('ru-RU',{hour:'2-digit',minute:'2-digit'});
  document.getElementById('date').textContent = now.toLocaleDateString('ru-RU',{weekday:'short',day:'numeric',month:'long'});
}

function wifiSVG(online){
  const c = online?'#10B981':'#64748B';
  let svg = '<svg class="wifi" viewBox="0 0 24 24" fill="none" stroke="'+c+'" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12.55a11 11 0 0 1 14.08 0"/><path d="M1.42 9a16 16 0 0 1 21.16 0"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><path d="M12 20h.01"/></svg>';
  if(!online){
    svg += '<line x1="5" y1="12" x2="19" y2="12" stroke="#64748B" stroke-width="2" stroke-linecap="round"/>';
  }
  return svg;
}
function speakerSVG(){
  return '<svg class="speaker" viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><polygon points="11 5 6 9 2 9 2 15 6 15 11 19 11 5"/><path d="M12 19v2M12 15v2M12 11v2M12 7v2M12 3v2"/></svg>';
}
function micSVG(){
  return '<svg viewBox="0 0 24 24" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><rect x="9" y="2" width="6" height="11" rx="3"/><path d="M19 10v2a7 7 0 0 1-14 0v-2"/><line x1="12" y1="19" x2="12" y2="22"/></svg>';
}
function weatherIconInner(code){
  const n = typeof code==='number'?code:(parseInt(code,10)||0);
  if(n===0){ return '<circle cx="12" cy="12" r="4"/><path d="M12 2v2M12 20v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M1 12h2M20 12h2M4.93 19.07l1.41-1.41M17.66 6.93l1.41-1.41"/>'; }
  if(n===1||n===2){ return '<circle cx="12" cy="12" r="4"/><path d="M12 2v2M4.93 4.93l1.41 1.41M1 12h2M4.93 19.07l1.41-1.41"/><path d="M16 11h4a4 4 0 0 1 0 8h-4a4 4 0 0 1 0-8z"/>'; }
  if(n===3){ return '<path d="M16 11h4a4 4 0 0 1 0 8h-4a4 4 0 0 1 0-8z"/>'; }
  if(n===45||n===46||n===48){ return '<path d="M5 12h14M5 16h10M5 8h12"/>'; }
  if(n>=51&&n<=67){ return '<path d="M12 2.69l5.66 5.66a8 8 0 1 1-11.31 0z"/>'; }
  if(n>=71&&n<=77){ return '<path d="M12 2v2M12 18v2M4.93 4.93l1.41 1.41M17.66 17.66l1.41 1.41M1 12h2M20 12h2M4.93 19.07l1.41-1.41M17.66 6.93l1.41-1.41M8.49 8.49l1.41 1.41M15.51 15.51l1.41 1.41M8.49 15.51l1.41-1.41M15.51 8.49l1.41-1.41"/>'; }
  if(n>=80&&n<=82){ return '<path d="M12 2.69l5.66 5.66a8 8 0 1 1-11.31 0z"/>'; }
  return '<path d="M16 11h4a4 4 0 0 1 0 8h-4a4 4 0 0 1 0-8z"/><path d="M12 4l2 6h-4l2 6"/>';
}
function weatherIcon(code, size){
  return '<svg viewBox="0 0 24 24" width="'+size+'" height="'+size+'" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round">'+weatherIconInner(code)+'</svg>';
}
function fmtTemp(t){
  if(t==null) return '—°';
  const detailed = state && state.settings && state.settings.detailed_temp;
  const value = detailed ? t.toFixed(1) : String(Math.round(t));
  return (t>=0?'+':'')+value+'°';
}
function fmtSign(t){
  if(t==null) return '—';
  const detailed = state && state.settings && state.settings.detailed_temp;
  const value = detailed ? t.toFixed(1) : String(Math.round(t));
  return (t>0?'+':'')+value;
}
function fmtIntSign(t){
  if(t==null) return '—';
  const v = Math.round(t);
  return (v>0?'+':'')+v;
}
function fmtIntDeg(t){
  if(t==null) return '—°';
  return Math.round(t)+'°';
}
function trendLabel(trend){ if(trend==='растёт') return '↑ растёт'; if(trend==='падает') return '↓ падает'; if(trend==='ровный') return '→ ровный'; return '—'; }

function renderDashboard(d){
  const wifiOn = (state && state.status_bar && state.status_bar.mode)==='Online';
  document.getElementById('city').textContent = d.location_name||'Пермь';
  document.getElementById('status-wifi').innerHTML = wifiSVG(wifiOn);
  document.getElementById('status-speaker').innerHTML = speakerSVG();
  const windUnit = (state && state.settings && state.settings.wind_unit_text) || 'м/с';
  const rangeText = (d.today_min_temp_c!=null&&d.today_max_temp_c!=null)? fmtIntSign(d.today_min_temp_c)+'..'+fmtIntSign(d.today_max_temp_c)+'°' : null;
  // Экран 1 — гибрид: симметричные карточки улица/дом + общее давление
  document.getElementById('d-outdoor').textContent = fmtTemp(d.outdoor_temp_c);
  document.getElementById('d-feels').textContent = 'Ощущается '+(d.outdoor_apparent_temp_c!=null?fmtSign(d.outdoor_apparent_temp_c)+'°C':'—');
  document.getElementById('d-wind').textContent = d.wind_speed_ms!=null? d.wind_speed_ms.toFixed(1)+' '+windUnit:'—';
  document.getElementById('d-precip').textContent = (d.precip_prob_pct!=null?d.precip_prob_pct.toFixed(0):'—')+'%'+(rangeText?'  •  '+rangeText:'');
  document.getElementById('d-indoor').textContent = fmtTemp(d.indoor_temp_c);
  document.getElementById('d-indoor-feels').textContent = 'Ощущается '+(d.indoor_apparent_temp_c!=null?fmtSign(d.indoor_apparent_temp_c)+'°C':'—');
  document.getElementById('d-humidity').textContent = d.indoor_humidity_pct!=null? d.indoor_humidity_pct.toFixed(0)+'%':'—';
  document.getElementById('d-dew').textContent = d.indoor_dew_point_c!=null? fmtSign(d.indoor_dew_point_c)+'°C':'—';
  document.getElementById('d-pressure').textContent = d.pressure_display_value||'—';
  document.getElementById('d-trend').textContent = trendLabel(d.baro_trend);
  // Экран 2 — улица крупно
  document.getElementById('o-temp').textContent = fmtTemp(d.outdoor_temp_c);
  document.getElementById('o-feels').textContent = 'Ощущается как '+(d.outdoor_apparent_temp_c!=null?fmtSign(d.outdoor_apparent_temp_c)+'°C':'—');
  document.getElementById('o-range').textContent = rangeText? 'Мин '+fmtIntSign(d.today_min_temp_c)+' / Макс '+fmtIntSign(d.today_max_temp_c) : 'Мин/макс: нет данных';
  document.getElementById('o-icon-line').innerHTML =
    '<svg viewBox="0 0 24 24" width="18" height="18" fill="none" stroke="#38BDF8" stroke-width="2" stroke-linecap="round" stroke-linejoin="round" style="vertical-align:-3px">'+(d.outdoor_weather_code?weatherIconInner(d.outdoor_weather_code):weatherIconInner(0))+'</svg> '+
    'Восход '+ (d.today_sunrise||'—') +' / закат '+ (d.today_sunset||'—');
  document.getElementById('o-wind').textContent = (d.wind_speed_ms!=null?d.wind_speed_ms.toFixed(1)+' '+windUnit:'—')+(d.outdoor_wind_gusts_ms!=null&&d.wind_speed_ms!=null?' / '+d.outdoor_wind_gusts_ms.toFixed(1):'');
  document.getElementById('o-precip').textContent = (d.precip_prob_pct!=null?d.precip_prob_pct.toFixed(0)+'%':'—');
  document.getElementById('o-precip-sub').textContent = rangeText? 'день '+rangeText.replace('  •  ','') : '';
  document.getElementById('o-pressure').textContent = d.pressure_display_value||'—';
  document.getElementById('o-pressure-trend').textContent = trendLabel(d.baro_trend);
  document.getElementById('o-vis').textContent = d.outdoor_visibility_km!=null? d.outdoor_visibility_km.toFixed(0)+' км':'—';
  // Экран 3 — дом крупно
  document.getElementById('i-temp').textContent = fmtTemp(d.indoor_temp_c);
  document.getElementById('i-feels').textContent = 'Ощущается '+(d.indoor_apparent_temp_c!=null?fmtSign(d.indoor_apparent_temp_c)+'°C':'—');
  document.getElementById('i-humidity').textContent = d.indoor_humidity_pct!=null? d.indoor_humidity_pct.toFixed(0)+'%':'—';
  document.getElementById('i-dew').textContent = d.indoor_dew_point_c!=null? fmtSign(d.indoor_dew_point_c)+'°C':'—';
  document.getElementById('i-pressure').textContent = d.pressure_display_value||'—';
  document.getElementById('i-trend').textContent = trendLabel(d.baro_trend);
  document.getElementById('i-apparent').textContent = d.indoor_apparent_temp_c!=null? fmtSign(d.indoor_apparent_temp_c)+'°C':'—';
}
function renderHourly(h){
  const box = document.getElementById('hourly-list'); box.innerHTML='';
  const items = h.items||[];
  const windUnit = h.wind_unit_label || ((state&&state.settings&&state.settings.wind_unit_text)||'м/с');
  for(let idx=0; idx<8; idx++){
    const item = items[idx] || {};
    const time = (item.hour_hh!=null)
      ? String(item.hour_hh).padStart(2,'0')+':00'
      : '+'+idx+'ч';
    const temp = item.temp_c!=null ? (Math.round(item.temp_c)>0?'+':'')+Math.round(item.temp_c)+'°' : '—°';
    let precip = '';
    const prob = (item.precip_prob_pct!=null && item.precip_prob_pct>0) ? Math.round(item.precip_prob_pct)+'%' : '';
    const mm = (item.precip_mm!=null && item.precip_mm>0) ? item.precip_mm.toFixed(1)+' мм' : '';
    if(prob || mm){ precip = mm ? (prob? prob+' • '+mm : mm) : prob; }
    const wind = item.wind_speed!=null ? Math.round(item.wind_speed)+' '+windUnit : '—';
    const card = document.createElement('div');
    card.className='hourly-card';
    card.innerHTML = '<div class="h-time">'+time+'</div>'+
      '<div class="h-icon">'+weatherIcon(item.weather_code,24)+'</div>'+
      '<div class="h-temp">'+temp+'</div>'+
      '<div class="h-bottom">'+(precip?'<span class="h-precip">'+precip+'</span>':'')+'<span class="h-wind">'+wind+'</span></div>';
    box.appendChild(card);
  }
}
function renderWeekly(w){
  const box = document.getElementById('weekly-list'); box.innerHTML='';
  const weekend = new Set(['Сб','Вс']);
  (w.days||[]).forEach(day=>{
    const isWeekend = weekend.has(day.weekday_short||'');
    const prob = day.precip_prob_pct!=null ? Math.round(day.precip_prob_pct)+'%' : '—';
    const sum = (day.precip_sum_mm!=null && day.precip_sum_mm>0) ? day.precip_sum_mm.toFixed(1)+' мм' : 'сухо';
    const card = document.createElement('div');
    card.className='weekly-day';
    card.innerHTML = '<div class="d-name'+(isWeekend?' weekend':'')+'">'+(day.weekday_short||'')+'</div>'+
      '<div class="d-date">'+(day.date_label||'')+'</div>'+
      '<div class="d-icon">'+weatherIcon(day.weather_code,24)+'</div>'+
      '<div class="d-max">'+fmtIntDeg(day.temp_max_c)+'</div>'+
      '<div class="d-min">'+fmtIntDeg(day.temp_min_c)+'</div>'+
      '<div class="d-precip">'+prob+'</div>'+
      '<div class="d-sum'+(sum==='сухо'?'':' wet')+'">'+sum+'</div>';
    box.appendChild(card);
  });
}
function pressureUnitInfo(){
  const u = (state && state.settings && state.settings.pressure_unit_text) || 'гПа';
  if(u==='Па') return {unit:'Па', factor:100, fmt:v=>fmtThousands(v)};
  if(u==='кПа') return {unit:'кПа', factor:0.1, fmt:v=>v.toFixed(2)};
  if(u.indexOf('мм')===0) return {unit:'мм рт.ст.', factor:0.750062, fmt:v=>String(Math.round(v))};
  return {unit:'гПа', factor:1, fmt:v=>String(Math.round(v))};
}
function fmtThousands(v){ return String(Math.round(v)).replace(/\B(?=(\d{3})+(?!\d))/g,' '); }

function renderGraphs(g){
  const area = document.getElementById('graph-area');
  const title = document.getElementById('graph-title');
  const nowEl = document.getElementById('graph-now');
  const info = pressureUnitInfo();
  title.textContent = 'ГРАФИК ДАВЛЕНИЯ (24 Ч) • Ед. изм.: '+info.unit;
  const dash = (state && state.dashboard) || {};
  nowEl.innerHTML = 'Сейчас: <b>'+(dash.pressure_display_value||'—')+'</b>'+(dash.baro_trend?' ('+trendLabel(dash.baro_trend)+')':'');
  const points = g.pressure_points||[];
  if(points.length<2){
    area.innerHTML='<div style="padding:10px;color:#94A3B8;font-size:12px;">Недостаточно данных истории давления</div>';
    return;
  }
  const factor = info.factor;
  const vals = points.map(p=>p[1]*factor);
  let mn = Math.min(...vals), mx = Math.max(...vals);
  const pad = ((mx-mn) || Math.abs(mx)*0.02 || 1) * 0.08;
  const lo = mn-pad, hi = mx+pad;
  const range = hi-lo || 1;

  const X0=48, X1=412, Y0=12, Y1=205;
  const H=Y1-Y0, W=X1-X0;

  let grid='';
  for(let i=0;i<5;i++){
    const y = Y0+H*i/4;
    const v = hi-range*i/4;
    grid+='<line x1="'+X0+'" y1="'+y.toFixed(1)+'" x2="'+X1+'" y2="'+y.toFixed(1)+'" stroke="#1E293B" stroke-width="1"/>'+
      '<text x="'+(X0-6)+'" y="'+(y+3.5).toFixed(1)+'" text-anchor="end" font-size="10" fill="#94A3B8">'+info.fmt(v)+'</text>';
  }

  const n = points.length;
  const pts = [];
  for(let i=0;i<n;i++){
    const x = X0+W*i/(n-1);
    const y = Y0+H*(1-(vals[i]-lo)/range);
    pts.push(x.toFixed(1)+','+y.toFixed(1));
  }

  let xlabels='';
  for(let k=0;k<=4;k++){
    const x = X0+W*k/4;
    const anchor = k===0?'start':(k===4?'end':'middle');
    const label = k===4?'Сейчас':'-'+(24-6*k)+'ч';
    xlabels+='<text x="'+x.toFixed(0)+'" y="218" text-anchor="'+anchor+'" font-size="10" fill="#64748B">'+label+'</text>';
  }

  area.innerHTML = '<svg viewBox="0 0 420 220" preserveAspectRatio="xMidYMid meet">'+
    '<defs><linearGradient id="grad" x1="0" y1="0" x2="0" y2="1">'+
    '<stop offset="0%" stop-color="#38BDF8" stop-opacity="0.35"/>'+
    '<stop offset="100%" stop-color="#38BDF8" stop-opacity="0"/>'+
    '</linearGradient></defs>'+
    grid+
    '<line x1="'+X0+'" y1="'+Y1+'" x2="'+X1+'" y2="'+Y1+'" stroke="#334155" stroke-width="1"/>'+
    xlabels+
    '<polygon points="'+pts.join(' ')+' '+X1+','+Y1+' '+X0+','+Y1+'" fill="url(#grad)"/>'+
    '<polyline points="'+pts.join(' ')+'" fill="none" stroke="#38BDF8" stroke-width="2"/>'+
  '</svg>';
}
function renderInsights(i){
  const list = document.getElementById('insights-list'); list.innerHTML='';
  const addRow = (cls, title, text)=>{
    const row = document.createElement('div');
    row.className = 'insight-row'+(cls?' '+cls:'');
    row.innerHTML = '<span class="bullet">•</span>'+
      (title?'<span class="ir-title">'+title+': </span>':'')+
      '<span class="ir-text">'+text+'</span>';
    list.appendChild(row);
  };
  if(i.holidays_today && i.holidays_today.length>0){
    addRow('holiday','Праздник сегодня', i.holidays_today.join(', '));
  }
  [...(i.sport_cards||[]), ...(i.nature_cards||[])].forEach(card=>{
    let text = card.status||'';
    if(card.details){ text += text? ' ('+card.details+')' : card.details; }
    addRow('', card.title||'', text);
  });
  if(!list.children.length){
    list.innerHTML = '<div class="insight-row"><span class="ir-text" style="color:#94A3B8">Нет данных о сезоне</span></div>';
  }
}
let slideshowTimer = null;
let cachedPhotos = [];
let photoIdx = 0;
let slideshowNeedsRender = true;

function stopSlideshow(){
  if (slideshowTimer) { clearInterval(slideshowTimer); slideshowTimer = null; }
}

async function refreshSlideshow(){
  let photos = [];
  try{
    const j = await fetch('/api/photos').then(r=>r.json());
    if(Array.isArray(j)) photos = j;
  }catch(e){}
  const changed = JSON.stringify(photos) !== JSON.stringify(cachedPhotos);
  cachedPhotos = photos;
  if(changed) slideshowNeedsRender = true;
  return changed;
}

function renderSlideshow(s){
  const vp = document.getElementById('slideshow-viewport');
  stopSlideshow();
  photoIdx = 0;
  if(cachedPhotos.length>0){
    const show = ()=>{ vp.innerHTML = '<img src="'+cachedPhotos[photoIdx]+'" class="ready">'; };
    show();
    if(cachedPhotos.length>1){
      const sec = ((s && s.interval_sec) || 15) * 1000;
      slideshowTimer = setInterval(()=>{
        if(document.getElementById('sc-slideshow').classList.contains('active')){
          photoIdx = (photoIdx+1) % cachedPhotos.length;
          show();
        }
      }, sec);
    }
    return;
  }
  vp.innerHTML = '<div class="slideshow-placeholder">'+
    '<svg class="sp-icon" viewBox="0 0 24 24"><rect x="3" y="3" width="18" height="18" rx="2" ry="2"/><circle cx="8.5" cy="8.5" r="1.5"/><polyline points="21 15 16 10 5 21"/></svg>'+
    '<div class="slideshow-caption">Фотографии загружаются через настройки на телефоне</div>'+
    '</div>';
}
function animLabel(cfg){
  if(!cfg.live_weather_animations) return 'Выкл';
  return {'Auto':'Авто','Off':'Выкл','Snow':'Снег','Rain':'Дождь','Clouds':'Облака'}[cfg.animation_mode]||cfg.animation_mode;
}
function renderSettings(s){
  document.getElementById('sv-voice').textContent = s.voice_name||'—';
  document.getElementById('sv-pressure').textContent = s.pressure_unit_text||'—';
  document.getElementById('sv-wind').textContent = s.wind_unit_text||'м/с';
  document.getElementById('sv-volume').textContent = s.volume_pct!=null? s.volume_pct+'%':'—';
  document.getElementById('settings-qr-url').textContent = s.qr_portal_url||'—';
  document.getElementById('sv-qnh').textContent = rawConfig && rawConfig.pressure_sea_level ? 'Вкл (к морю)' : 'Выкл (станционное)';
  document.getElementById('sv-detail').textContent = rawConfig && rawConfig.detailed_temp ? 'Десятые (0.1°)' : 'Целые (1°)';
  document.getElementById('sv-anim').textContent = rawConfig ? animLabel(rawConfig) : '—';
}

// Настройки прямо на экране станции: клик по строке переключает значение
// по кругу и сохраняет конфигурацию через POST /api/config.
async function postConfig(mutate){
  try{
    const cfg = await fetch('/api/config').then(r=>r.json());
    mutate(cfg);
    const r = await fetch('/api/config',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(cfg)});
    if(r.ok){ await loadState(); }
    else{ console.error('config post', r.status); }
  }catch(e){ console.error(e); }
}
function nextIn(list, current){
  const idx = list.indexOf(current);
  return list[(idx+1+list.length)%list.length];
}
const VOICES = ['Eugene','EugeneWarm','Kseniya','XeniaSoft'];
const PRESSURE_UNITS = ['Pascal','Hectopascal','Kilopascal','MillimetreOfMercury'];
const WIND_UNITS = ['MetresPerSecond','KilometresPerHour'];
const ANIM_MODES = ['Auto','Off','Snow','Rain','Clouds'];
function cycleVoice(){ postConfig(cfg=>{ cfg.voice_profile = nextIn(VOICES, cfg.voice_profile); }); }
function cyclePressureUnit(){ postConfig(cfg=>{ cfg.pressure_unit = nextIn(PRESSURE_UNITS, cfg.pressure_unit); }); }
function toggleQnh(){ postConfig(cfg=>{ cfg.pressure_sea_level = !cfg.pressure_sea_level; }); }
function toggleWindUnit(){ postConfig(cfg=>{ cfg.wind_speed_unit = nextIn(WIND_UNITS, cfg.wind_speed_unit); }); }
function toggleDetail(){ postConfig(cfg=>{ cfg.detailed_temp = !cfg.detailed_temp; }); }
function cycleAnimation(){
  postConfig(cfg=>{
    cfg.animation_mode = nextIn(ANIM_MODES, cfg.animation_mode);
    cfg.live_weather_animations = cfg.animation_mode!=='Off';
  });
}
function adjustVolume(delta){
  postConfig(cfg=>{ cfg.volume_pct = Math.max(0, Math.min(100, (cfg.volume_pct||0)+delta)); });
}
function openQrOverlay(){ document.getElementById('qr-overlay').classList.add('active'); }
function closeQrOverlay(){ document.getElementById('qr-overlay').classList.remove('active'); }
function renderAll(st){
  renderDashboard(st.dashboard||{});
  renderHourly(st.hourly||{});
  renderWeekly(st.weekly||{});
  renderGraphs(st.graphs||{});
  renderInsights(st.insights||{});
  if(slideshowNeedsRender){
    renderSlideshow(st.slideshow||{});
    slideshowNeedsRender = false;
  }
  renderSettings(st.settings||{});
}

async function sendVoiceCommand(text){
  try{
    const r = await fetch('/api/voice',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({query:text})});
    const d = await r.json();
    closeVoiceModal();
    if(d.navigate_to){
      if(SCREENS.includes(d.navigate_to)){
        showScreen(SCREENS.indexOf(d.navigate_to));
      }
    }
  }catch(e){ console.error('voice', e); closeVoiceModal(); }
}
async function sendVoiceInput(){
  const inp = document.getElementById('voice-query');
  const text = inp.value;
  if(!text.trim()) return;
  await sendVoiceCommand(text);
  inp.value='';
}
function openVoiceModal(){ document.getElementById('voice-modal').classList.add('active'); }
function closeVoiceModal(){ document.getElementById('voice-modal').classList.remove('active'); }

function initWeatherCanvas(){
  const canvas = document.getElementById('weather-canvas');
  if(!canvas) return;
  const ctx = canvas.getContext('2d');
  let width = 480, height = 292;
  canvas.width = width; canvas.height = height;

  let mode = 'off';
  let speed = 1;
  let particles = [];

  function getMode(){
    if(!state || !state.settings) return 'off';
    if(!state.settings.live_weather_animations || state.settings.animation_mode==='Off') return 'off';
    if(state.settings.animation_mode!=='Auto') return state.settings.animation_mode.toLowerCase();
    const code = state.dashboard && state.dashboard.outdoor_weather_code != null ? state.dashboard.outdoor_weather_code : 0;
    const temp = state.dashboard && state.dashboard.outdoor_temp_c != null ? state.dashboard.outdoor_temp_c : 0;
    if(code>=71&&code<=77||code>=85&&code<=86||temp<0) return 'snow';
    if(code>=51&&code<=67||code>=80&&code<=82) return 'rain';
    if(code>=1&&code<=3) return 'clouds';
    return 'stars';
  }

  function resize(){
    width = canvas.parentElement ? canvas.parentElement.clientWidth : 480;
    height = canvas.parentElement ? canvas.parentElement.clientHeight : 292;
    canvas.width = width; canvas.height = height;
    particles = [];
  }
  window.addEventListener('resize', resize);

  class Particle{
    constructor(type){
      this.type = type;
      this.reset();
    }
    reset(){
      this.x = Math.random()*width;
      this.y = this.type==='clouds' ? Math.random()*height*0.3 : -10;
      this.vx = (Math.random()-0.5)*0.5*speed;
      this.vy = (1+Math.random()*2)*speed;
      this.size = 1+Math.random()*3;
      this.opacity = 0.3+Math.random()*0.5;
      this.angle = Math.random()*Math.PI*2;
    }
    update(){
      this.x += this.vx;
      this.y += this.vy;
      if(this.type==='clouds'){ this.angle += 0.01*speed; this.x += Math.sin(this.angle)*0.5; }
      if(this.y > height+10 || this.x < -20 || this.x > width+20) this.reset();
    }
    draw(){
      ctx.globalAlpha = this.opacity;
      if(this.type==='snow'){
        ctx.fillStyle = '#e2e8f0';
        ctx.beginPath(); ctx.arc(this.x,this.y,this.size,0,Math.PI*2); ctx.fill();
      } else if(this.type==='rain'){
        ctx.strokeStyle = '#38bdf8';
        ctx.lineWidth = 1;
        ctx.beginPath(); ctx.moveTo(this.x,this.y); ctx.lineTo(this.x-2,this.y+8); ctx.stroke();
      } else if(this.type==='clouds'){
        ctx.fillStyle = '#94a3b8';
        ctx.beginPath(); ctx.arc(this.x,this.y,this.size*3,0,Math.PI*2); ctx.fill();
      } else if(this.type==='stars'){
        ctx.fillStyle = '#f8fafc';
        ctx.beginPath(); ctx.arc(this.x,this.y,this.size,0,Math.PI*2); ctx.fill();
      }
    }
  }

  function animate(){
    const m = getMode();
    const s = state && state.settings ? state.settings.animation_speed_pct/100 : 0.6;
    speed = Math.max(0.1, s);
    if(m==='off'){
      ctx.clearRect(0,0,width,height);
      particles = [];
    } else {
      if(mode!==m){ particles = []; mode = m; }
      while(particles.length < (m==='clouds'?8:m==='stars'?25:20)){
        particles.push(new Particle(m));
      }
      ctx.clearRect(0,0,width,height);
      particles.forEach(p=>{ p.update(); p.draw(); });
    }
    requestAnimationFrame(animate);
  }
  resize();
  animate();
}

document.addEventListener('DOMContentLoaded',async()=>{

  await refreshSlideshow();
  await loadState();
  showScreen(0);
  initWeatherCanvas();
  setInterval(updateClock,1000);
  setInterval(loadState,5000);
  document.addEventListener('keydown',(e)=>{
    if(document.getElementById('voice-modal').classList.contains('active')) return;
    if(document.getElementById('qr-overlay').classList.contains('active')){
      if(e.key==='Escape'||e.key==='Enter'){ e.preventDefault(); closeQrOverlay(); }
      return;
    }
    if(e.key==='ArrowLeft'){ e.preventDefault(); prev(); }
    if(e.key==='ArrowRight'){ e.preventDefault(); next(); }
    if(e.key==='Enter'){ e.preventDefault(); openVoiceModal(); }
  });
  document.getElementById('nav-prev').addEventListener('click',prev);
  document.getElementById('nav-next').addEventListener('click',next);
  document.getElementById('mic-btn').addEventListener('click',openVoiceModal);
  document.getElementById('voice-query').addEventListener('keypress',(e)=>{ if(e.key==='Enter') sendVoiceInput(); });
});
</script>
</body>
</html>"##;

const HTML_CONFIG: &str = r##"<!DOCTYPE html>
<html lang="ru">
<head>
<meta charset="UTF-8">
<meta name="viewport" content="width=device-width, initial-scale=1.0, maximum-scale=1.0, user-scalable=no">
<title>Настройки метеостанции</title>
<style>
* { box-sizing: border-box; margin: 0; padding: 0; }
body { background: #0F172A; color: #E2E8F0; font-family: 'Segoe UI', Tahoma, Geneva, Verdana, sans-serif; padding: 8px; }
.wrap { max-width: 520px; margin: 0 auto; }
header { display: flex; align-items: center; gap: 10px; padding: 10px 0 4px; }
header .back { color: #38BDF8; text-decoration: none; font-size: 12px; font-weight: 700; }
header h1 { font-size: 1.15rem; color: #E2E8F0; margin: 0; flex: 1; }
.qr-box { border: 1px solid #334155; border-radius: 10px; background: #fff; padding: 8px; margin: 0 0 10px; text-align: center; }
.qr-box .qr-title { font-size: 11px; font-weight: 700; color: #38BDF8; text-transform: uppercase; letter-spacing: 0.08em; margin-bottom: 4px; }
.qr-url { font-size: 10px; color: #64748B; margin-top: 4px; word-break: break-all; }
form { display: grid; gap: 8px; }
.group { background: #16213E; border: 1px solid #334155; border-radius: 8px; padding: 8px; }
.group label { display: block; font-size: 11px; color: #94A3B8; font-weight: 600; margin-bottom: 4px; }
.group input, .group select { width: 100%; padding: 6px 8px; background: #0F172A; border: 1px solid #334155; border-radius: 6px; color: #E2E8F0; font-size: 13px; }
.group input:focus, .group select:focus { border-color: #38BDF8; outline: none; }
.row2 { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; }
.gps { margin-top: 6px; text-align: center; }
.btn-gps { background: #1E293B; color: #E2E8F0; border: 1px solid #334155; border-radius: 6px; padding: 6px 10px; font-size: 12px; cursor: pointer; }
.btn-gps:hover { background: #334155; }
.save-bar { margin-top: 12px; display: grid; gap: 8px; }
.btn { width: 100%; padding: 9px; border: none; border-radius: 8px; font-size: 13px; font-weight: 700; cursor: pointer; }
.btn.save { background: #2563EB; color: #fff; }
.btn.save:hover { background: #3B82F6; }
.btn.back { background: #1E293B; color: #E2E8F0; }
.btn.back:hover { background: #334155; }
.note { font-size: 11px; color: #94A3B8; margin-top: 8px; line-height: 1.45; }
.ok { color: #10B981; font-size: 12px; margin-top: 6px; display: none; }
</style>
</head>
<body>
<div class="wrap">
<header>
<a class="back" href="/">← На экран</a>
<h1>Настройки метеостанции</h1>
</header>

<div class="qr-box">
<div class="qr-title">QR → /config</div>
<div id="qr-matrix">__QR_CONFIG__</div>
<div class="qr-url" id="qr-url">http://127.0.0.1:8080/config</div>
</div>

<div class="ok" id="ok">Настройки сохранены</div>

<form id="cfg">
<div class="group row2">
<div>
<label>Город</label>
<input type="text" id="f-name" placeholder="Пермь" required>
</div>
<div>
<label>Часовой пояс (UTC, сек)</label>
<input type="number" id="f-utc" value="18000" min="-43200" max="43200">
</div>
</div>

<div class="group row2">
<div>
<label>Высота, м</label>
<input type="number" id="f-alt" value="120" min="-500" max="9000">
</div>
</div>

<div class="group row2">
<div>
<label>Широта</label>
<input type="number" id="f-lat" step="any" value="58.0105" required>
</div>
<div>
<label>Долгота</label>
<input type="number" id="f-lon" step="any" value="56.2502" required>
</div>
</div>

<div class="gps">
<button type="button" class="btn-gps" id="btn-gps"><svg class="gps-icon" viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 10c0 7-9 13-9 13s-9-6-9-13a9 9 0 0 1 18 0"/><circle cx="12" cy="10" r="3"/></svg> GPS со смартфона</button>
</div>

<div class="group">
<label>Поиск города (Open-Meteo)</label>
<div style="display:grid;gap:4px;">
<input type="text" id="f-search" placeholder="Введите город…">
<button type="button" class="btn-gps" id="btn-search">Найти</button>
</div>
</div>

<div class="group row2">
<div>
<label>Единицы давления</label>
<select id="f-pressure">
<option value="Pascal">Паскали (Па)</option>
<option value="Hectopascal">Гектопаскали (гПа)</option>
<option value="Kilopascal">Килопаскали (кПа)</option>
<option value="MillimetreOfMercury">Мм рт. ст.</option>
</select>
</div>
<div>
<label>Давление к морю (QNH)</label>
<select id="f-qnh">
<option value="false">Нет (QFE)</option>
<option value="true">Да (QNH)</option>
</select>
</div>
</div>

<div class="group row2">
<div>
<label>Единицы ветра</label>
<select id="f-wind">
<option value="MetresPerSecond">м/с</option>
<option value="KilometresPerHour">км/ч</option>
</select>
</div>
<div>
<label>Точность температуры</label>
<select id="f-detail">
<option value="false">Целые градусы</option>
<option value="true">С десятыми</option>
</select>
</div>
</div>

<div class="group row2">
<div>
<label>Голосовой профиль</label>
<select id="f-voice">
<option value="Eugene">Евгений</option>
<option value="EugeneWarm">Евгений (тёплый)</option>
<option value="Kseniya">Ксения</option>
<option value="XeniaSoft">Ксения (мягкая)</option>
</select>
</div>
<div>
<label>Громкость, %</label>
<input type="range" id="f-volume" min="0" max="100" value="80">
</div>
</div>

<div class="group row2">
<div>
<label>Защита динамика, %</label>
<input type="range" id="f-cap" min="10" max="90" value="75">
</div>
<div>
<label>Тихие часы</label>
<select id="f-quiet">
<option value="false">Выключены</option>
<option value="true">Включены</option>
</select>
</div>
</div>

<div class="group row2">
<div>
<label>Начало (час)</label>
<input type="number" id="f-quiet-start" min="0" max="23" value="23">
</div>
<div>
<label>Конец (час)</label>
<input type="number" id="f-quiet-end" min="0" max="23" value="7">
</div>
</div>

<div class="group row2">
<div>
<label>Яркость день, %</label>
<input type="range" id="f-bright-day" min="10" max="100" value="90">
</div>
<div>
<label>Яркость ночь, %</label>
<input type="range" id="f-bright-night" min="1" max="100" value="25">
</div>
</div>

<div class="group row2">
<div>
<label>Живые анимации</label>
<select id="f-anim">
<option value="true">Включены</option>
<option value="false">Выключены</option>
</select>
</div>
<div>
<label>Режим анимации</label>
<select id="f-amode">
<option value="Auto">Авто по погоде</option>
<option value="Off">Выкл</option>
<option value="Snow">Снег</option>
<option value="Rain">Дождь</option>
<option value="Clouds">Облака</option>
</select>
</div>
</div>

<div class="group row2">
<div>
<label>Скорость анимации, %</label>
<input type="range" id="f-aspeed" min="10" max="100" value="60">
</div>
<div>
<label>Интервал слайд-шоу, сек</label>
<input type="number" id="f-slideshow" min="3" max="3600" value="15">
</div>
</div>

<div class="group row2">
<div>
<label>Офсет внешней t, °C</label>
<input type="number" id="f-off-out" min="-10" max="10" step="0.1" value="0">
</div>
<div>
<label>Офсет внутренней t, °C</label>
<input type="number" id="f-off-in" min="-10" max="10" step="0.1" value="0">
</div>
</div>

<div class="group row2">
<div>
<label>Офсет влажности, %</label>
<input type="number" id="f-off-hum" min="-25" max="25" step="0.1" value="0">
</div>
<div>
<label>Офсет давления, гПа</label>
<input type="number" id="f-off-pres" min="-50" max="50" step="0.1" value="0">
</div>
</div>

<div class="save-bar">
<button type="submit" class="btn save" id="save-btn">Сохранить настройки</button>
<button type="button" class="btn back" onclick="window.location.href='/'">Назад на экран</button>
</div>

<div class="group">
<label>Активные экраны</label>
<div style="display:flex;flex-wrap:wrap;gap:8px;margin-top:6px;">
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-main" value="MainHybrid"> Главный</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-outdoor" value="MainOutdoor"> Улица</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-indoor" value="MainIndoor"> Дом</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-hourly" value="Hourly"> Почасовой</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-weekly" value="Weekly"> Неделя</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-graphs" value="Graphs"> Графики</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-insights" value="Insights"> Сезон</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-slideshow" value="Slideshow"> Слайд-шоу</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-settings" value="Settings"> Настройки</label>
</div>
</div>

<div class="group">
<label>Фотографии для слайд-шоу</label>
<input type="file" id="f-photos" accept="image/*" multiple style="margin-top:6px;font-size:12px;">
<div id="photos-list" style="margin-top:6px;font-size:11px;color:#94A3B8;"></div>
</div>

</form>

<p class="note">После сохранения станция перечитает конфигурацию (единицы давления, офсеты датчиков, настройки анимации). QR-код ведёт на этот же портал /config.</p>
</div>

<script>
async function loadConfig(){
  try{
    const r = await fetch('/api/config');
    const c = await r.json();
    document.getElementById('f-name').value = c.location_name||'Пермь';
    document.getElementById('f-lat').value = c.latitude||58.0105;
    document.getElementById('f-lon').value = c.longitude||56.2502;
    document.getElementById('f-alt').value = c.altitude_m||120;
    document.getElementById('f-utc').value = c.utc_offset_seconds||18000;
    document.getElementById('f-pressure').value = c.pressure_unit||'Pascal';
    document.getElementById('f-qnh').value = c.pressure_sea_level?'true':'false';
    document.getElementById('f-wind').value = c.wind_speed_unit||'MetresPerSecond';
    document.getElementById('f-detail').value = c.detailed_temp?'true':'false';
    document.getElementById('f-voice').value = c.voice_profile||'Eugene';
    document.getElementById('f-volume').value = c.volume_pct||80;
    document.getElementById('f-cap').value = c.speaker_max_gain_cap_pct||75;
    document.getElementById('f-quiet').value = c.quiet_hours_enabled?'true':'false';
    document.getElementById('f-quiet-start').value = c.quiet_start_hour||23;
    document.getElementById('f-quiet-end').value = c.quiet_end_hour||7;
    document.getElementById('f-bright-day').value = c.brightness_day_pct||90;
    document.getElementById('f-bright-night').value = c.brightness_night_pct||25;
    document.getElementById('f-anim').value = c.live_weather_animations?'true':'false';
    document.getElementById('f-amode').value = c.animation_mode||'Auto';
    document.getElementById('f-aspeed').value = c.animation_speed_pct||60;
    document.getElementById('f-slideshow').value = c.slideshow_interval_sec||15;
    document.getElementById('f-off-out').value = c.outdoor_temp_offset_c||0;
    document.getElementById('f-off-in').value = c.indoor_temp_offset_c||0;
    document.getElementById('f-off-hum').value = c.indoor_humidity_offset_pct||0;
    document.getElementById('f-off-pres').value = c.pressure_offset_hpa||0;
    // enabled screens checkboxes
    const enabled = c.enabled_screens||[];
    ['main','outdoor','indoor','hourly','weekly','graphs','insights','slideshow','settings'].forEach((key,idx)=>{
      const el = document.getElementById('scr-'+key);
      if(el) el.checked = enabled.includes(['MainHybrid','MainOutdoor','MainIndoor','Hourly','Weekly','Graphs','Insights','Slideshow','Settings'][idx]);
    });
    // photos
    const photos = await fetch('/api/photos').then(r=>r.json()).then(j=>j||[]);
    const pl = document.getElementById('photos-list');
    if(pl) pl.textContent = 'Загружено фото: '+photos.length;
  }catch(e){ console.error('loadConfig', e); }
}
loadConfig();

document.getElementById('btn-gps').addEventListener('click', async ()=>{
  try{
    const pos = await new Promise((res,rej)=>navigator.geolocation.getCurrentPosition(res,rej));
    document.getElementById('f-lat').value = pos.coords.latitude.toFixed(4);
    document.getElementById('f-lon').value = pos.coords.longitude.toFixed(4);
    if(pos.coords.altitude != null) document.getElementById('f-alt').value = Math.round(pos.coords.altitude);
  }catch(e){ alert('GPS недоступен: '+e.message); }
});
document.getElementById('btn-search').addEventListener('click', async ()=>{
  const name = document.getElementById('f-search').value.trim();
  if(!name) return;
  try{
    const r = await fetch('https://geocoding-api.open-meteo.com/v1/search?name='+encodeURIComponent(name)+'&count=1&language=ru&format=json');
    const j = await r.json();
    const loc = (j.results||[])[0];
    if(!loc){ alert('Город не найден'); return; }
    document.getElementById('f-name').value = loc.name;
    document.getElementById('f-lat').value = loc.latitude.toFixed(4);
    document.getElementById('f-lon').value = loc.longitude.toFixed(4);
    if(loc.elevation != null) document.getElementById('f-alt').value = Math.round(loc.elevation);
  }catch(e){ alert('Ошибка поиска: '+e.message); }
});
document.getElementById('cfg').addEventListener('submit', async (e)=>{
  e.preventDefault();
  const num = (id, def)=>{ const v = parseFloat(document.getElementById(id).value); return Number.isFinite(v)? v: def; };
  const int = (id, def)=>{ const v = parseInt(document.getElementById(id).value, 10); return Number.isFinite(v)? v: def; };
  const cfg = {
    location_name: document.getElementById('f-name').value || 'Пермь',
    latitude: num('f-lat', 58.0105),
    longitude: num('f-lon', 56.2502),
    altitude_m: num('f-alt', 120),
    utc_offset_seconds: int('f-utc', 18000),
    pressure_unit: document.getElementById('f-pressure').value,
    pressure_sea_level: document.getElementById('f-qnh').value === 'true',
    wind_speed_unit: document.getElementById('f-wind').value,
    detailed_temp: document.getElementById('f-detail').value === 'true',
    voice_profile: document.getElementById('f-voice').value,
    volume_pct: int('f-volume', 80),
    speaker_max_gain_cap_pct: int('f-cap', 75),
    quiet_hours_enabled: document.getElementById('f-quiet').value === 'true',
    quiet_start_hour: int('f-quiet-start', 23),
    quiet_end_hour: int('f-quiet-end', 7),
    brightness_day_pct: int('f-bright-day', 90),
    brightness_night_pct: int('f-bright-night', 25),
    live_weather_animations: document.getElementById('f-anim').value === 'true',
    animation_mode: document.getElementById('f-amode').value,
    animation_speed_pct: int('f-aspeed', 60),
    slideshow_interval_sec: int('f-slideshow', 15),
    outdoor_temp_offset_c: num('f-off-out', 0),
    indoor_temp_offset_c: num('f-off-in', 0),
    indoor_humidity_offset_pct: num('f-off-hum', 0),
    pressure_offset_hpa: num('f-off-pres', 0),
    enabled_screens: ['MainHybrid','MainOutdoor','MainIndoor','Hourly','Weekly','Graphs','Insights','Slideshow','Settings'].filter((_,i)=>document.getElementById('scr-'+['main','outdoor','indoor','hourly','weekly','graphs','insights','slideshow','settings'][i]).checked),
  };
  try{
    const r = await fetch('/api/config', {method:'POST', headers:{'Content-Type':'application/json'}, body: JSON.stringify(cfg)});
    const ok = document.getElementById('ok');
    if(r.ok){
      ok.style.display = 'block';
      setTimeout(()=>{ window.location.href='/'; }, 700);
    } else {
      alert('Ошибка сохранения (HTTP '+r.status+')');
    }
  }catch(err){ alert('Ошибка: '+err.message); }
});

document.getElementById('f-photos').addEventListener('change', async (e)=>{
  const files = e.target.files;
  if(!files || files.length===0) return;
  for(const file of files){
    const img = new Image();
    img.src = URL.createObjectURL(file);
    await new Promise(res=>img.onload=res);
    const cvs = document.createElement('canvas');
    cvs.width = 480; cvs.height = 292;
    const cx = cvs.getContext('2d');
    cx.drawImage(img, 0, 0, 480, 292);
    const dataUrl = cvs.toDataURL('image/jpeg', 0.7);
    try{
      const r = await fetch('/api/photos',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({dataUrl})});
      if(r.ok){
        URL.revokeObjectURL(img.src);
      }
    }catch(err){ console.error('photo upload', err); }
  }
  const photos = await fetch('/api/photos').then(r=>r.json()).then(j=>j||[]);
  document.getElementById('photos-list').textContent = 'Загружено фото: '+photos.length;
});
</script>
</body>
</html>"##;

fn print_help() {
    println!(
        "sim_desktop — desktop simulator for the weather station\n\
         \n\
         Options:\n\
           --data-dir PATH      audio root (default: audio/sdcard_voices)\n\
           --voice NAME         voice directory (default: voice_1_eugene)\n\
           --cache PATH         forecast cache (default: cache/forecast.json)\n\
           --sensors PATH       sensor fixture JSON (optional)\n\
           --fetch              download a fresh forecast before reporting\n\
           --play               play resolved WAV files\n\
           --lat DEGREES        latitude (default: {DEFAULT_LATITUDE})\n\
           --lon DEGREES        longitude (default: {DEFAULT_LONGITUDE})\
           --utc-offset SECONDS timezone offset (default: {DEFAULT_UTC_OFFSET_SECONDS})\n\
           --pressure-unit UNIT pressure unit: pa, hpa, kpa, mmhg (default: pa)\n\
           --altitude METERS    altitude above sea level in meters (default: {DEFAULT_ALTITUDE_M})\n\
           --intent INTENT      report intent: current, evening, tomorrow, weekend,\n\
                                week, frost, plus, ski, sun, holiday (default: current)\n\
           --query TEXT         voice query to parse and speak\n\
           --search-city NAME   search city via Open-Meteo Geocoding API\n\
           --config PATH        station config JSON (default: cache/station_config.json)\n\
           --save-config        save station config to JSON\n\
           --serve PORT         start web settings portal on PORT\n\
           --help               show this help"
    );
}

#[derive(Debug, Clone)]
struct Config {
    data_dir: PathBuf,
    voice: String,
    cache_path: PathBuf,
    sensors_path: Option<PathBuf>,
    fetch: bool,
    play: bool,
    serve_port: Option<u16>,
    latitude: f64,
    longitude: f64,
    altitude_m: f32,
    utc_offset_seconds: i32,
    pressure_unit: PressureUnit,
    intent: ReportIntent,
    query: Option<String>,
    search_city: Option<String>,
    config_path: PathBuf,
    save_config: bool,
    show_help: bool,
}

impl Config {
    fn parse(args: impl Iterator<Item = String>) -> Result<Self, Box<dyn Error>> {
        let mut config = Self {
            data_dir: PathBuf::from("audio/sdcard_voices"),
            voice: "voice_1_eugene".to_owned(),
            cache_path: PathBuf::from("cache/forecast.json"),
            sensors_path: None,
            fetch: false,
            play: false,
            latitude: DEFAULT_LATITUDE,
            longitude: DEFAULT_LONGITUDE,
            altitude_m: DEFAULT_ALTITUDE_M,
            utc_offset_seconds: DEFAULT_UTC_OFFSET_SECONDS,
            pressure_unit: PressureUnit::Pascal,
            intent: ReportIntent::CurrentSummary,
            query: None,
            search_city: None,
            config_path: PathBuf::from("cache/station_config.json"),
            save_config: false,
            serve_port: None,
            show_help: false,
        };

        let mut args = args.peekable();
        while let Some(argument) = args.next() {
            match argument.as_str() {
                "--data-dir" => {
                    config.data_dir = PathBuf::from(next_value(&mut args, "--data-dir")?)
                }
                "--voice" => config.voice = next_value(&mut args, "--voice")?,
                "--cache" => config.cache_path = PathBuf::from(next_value(&mut args, "--cache")?),
                "--sensors" => {
                    config.sensors_path = Some(PathBuf::from(next_value(&mut args, "--sensors")?));
                }
                "--fetch" => config.fetch = true,
                "--play" => config.play = true,
                "--lat" => config.latitude = next_value(&mut args, "--lat")?.parse()?,
                "--lon" => config.longitude = next_value(&mut args, "--lon")?.parse()?,
                "--utc-offset" => {
                    config.utc_offset_seconds = next_value(&mut args, "--utc-offset")?.parse()?
                }
                "--pressure-unit" => {
                    config.pressure_unit =
                        parse_pressure_unit(&next_value(&mut args, "--pressure-unit")?)?;
                }
                "--intent" => {
                    config.intent = parse_intent(&next_value(&mut args, "--intent")?)?;
                }
                "--query" => {
                    config.query = Some(next_value(&mut args, "--query")?);
                }
                "--altitude" => {
                    config.altitude_m = next_value(&mut args, "--altitude")?.parse()?;
                }
                "--search-city" => {
                    config.search_city = Some(next_value(&mut args, "--search-city")?);
                }
                "--config" => {
                    config.config_path = PathBuf::from(next_value(&mut args, "--config")?);
                }
                "--save-config" => {
                    config.save_config = true;
                }
                "--serve" => {
                    config.serve_port = Some(next_value(&mut args, "--serve")?.parse()?);
                }
                "--help" | "-h" => config.show_help = true,
                other => return Err(format!("unknown argument: {other}").into()),
            }
        }
        Ok(config)
    }
}

fn next_value(
    args: &mut impl Iterator<Item = String>,
    flag: &str,
) -> Result<String, Box<dyn Error>> {
    args.next()
        .ok_or_else(|| format!("missing value for {flag}").into())
}

fn search_city(name: &str) -> Result<Vec<core_logic::geocoding::GeoLocation>, Box<dyn Error>> {
    let url = format!(
        "https://geocoding-api.open-meteo.com/v1/search?name={}&count=5&language=ru&format=json",
        urlencoding::encode(name)
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(StdDuration::from_secs(15))
        .build()?;
    let response = client.get(url).send()?.error_for_status()?;
    let payload = response.bytes()?;
    let locations = parse_geocoding(&payload)?;
    Ok(locations)
}

fn parse_pressure_unit(value: &str) -> Result<PressureUnit, Box<dyn Error>> {
    match value {
        "pa" => Ok(PressureUnit::Pascal),
        "hpa" => Ok(PressureUnit::Hectopascal),
        "kpa" => Ok(PressureUnit::Kilopascal),
        "mmhg" => Ok(PressureUnit::MillimetreOfMercury),
        other => Err(format!("unknown pressure unit: {other}").into()),
    }
}

fn parse_intent(value: &str) -> Result<ReportIntent, Box<dyn Error>> {
    match value {
        "current" => Ok(ReportIntent::CurrentSummary),
        "evening" => Ok(ReportIntent::EveningForecast),
        "tomorrow" => Ok(ReportIntent::TomorrowForecast),
        "weekend" => Ok(ReportIntent::WeekendForecast),
        "week" => Ok(ReportIntent::WeekSummary),
        "frost" => Ok(ReportIntent::WhenFrost),
        "plus" => Ok(ReportIntent::WhenStablePlus),
        "ski" => Ok(ReportIntent::SkiConditions),
        "sun" => Ok(ReportIntent::AstronomySun),
        "holiday" => Ok(ReportIntent::HolidayToday),
        other => Err(format!("unknown intent: {other}").into()),
    }
}

fn local_date(now: DateTime<Utc>, offset_seconds: i32) -> chrono::NaiveDate {
    match chrono::FixedOffset::east_opt(offset_seconds) {
        Some(offset) => now.with_timezone(&offset).date_naive(),
        None => now.date_naive(),
    }
}

fn load_calendar(config: &Config) -> Result<HolidayCalendar, Box<dyn Error>> {
    let path = config.data_dir.join("holidays_calendar.json");
    let file = File::open(&path)?;
    let calendar: HolidayCalendar = serde_json::from_reader(BufReader::new(file))?;
    calendar.validate()?;
    println!("calendar: {} fixed dates loaded", calendar.fixed.len());
    Ok(calendar)
}

fn holidays_for(calendar: &HolidayCalendar, date: chrono::NaiveDate) -> Vec<HolidayEvent> {
    calendar.events_on_date(date).into_iter().cloned().collect()
}

fn load_station_config(config: &Config) -> Result<StationConfig, Box<dyn Error>> {
    if !config.config_path.exists() {
        return Ok(StationConfig::default());
    }
    let file = File::open(&config.config_path)?;
    let mut config_data: StationConfig = serde_json::from_reader(BufReader::new(file))?;
    // Старый конфиг (7 экранов, без MainOutdoor/MainIndoor) дополняем
    // до полного списка из 9 экранов.
    if config_data.enabled_screens.len() == 7 {
        config_data.enabled_screens = StationConfig::default().enabled_screens;
    }
    Ok(config_data)
}

fn save_station_config(
    config: &Config,
    station_config: &StationConfig,
) -> Result<(), Box<dyn Error>> {
    let parent = config
        .config_path
        .parent()
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temporary = config.config_path.with_extension("json.tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(station_config)?)?;
    fs::rename(&temporary, &config.config_path)?;
    Ok(())
}

fn load_cached_forecast(config: &Config) -> Result<Option<ForecastSnapshot>, Box<dyn Error>> {
    if !config.cache_path.exists() {
        return Ok(None);
    }
    let file = File::open(&config.cache_path)?;
    let forecast: ForecastSnapshot = match serde_json::from_reader(BufReader::new(file)) {
        Ok(forecast) => forecast,
        Err(error) => {
            eprintln!("warning: ignoring unreadable forecast cache: {error}");
            return Ok(None);
        }
    };
    if let Err(error) = forecast.validate() {
        eprintln!("warning: ignoring invalid forecast cache: {error:?}");
        return Ok(None);
    }
    println!("forecast: loaded cache {}", config.cache_path.display());
    Ok(Some(forecast))
}

fn fetch_forecast(config: &Config) -> Result<ForecastSnapshot, Box<dyn Error>> {
    let url = format!(
        "https://api.open-meteo.com/v1/forecast\
         ?latitude={latitude}\
         &longitude={longitude}\
         &elevation={altitude}\
         &models=best_match\
         &hourly=temperature_2m,relative_humidity_2m,apparent_temperature,precipitation,\
         precipitation_probability,snowfall,weather_code,wind_speed_10m,wind_gusts_10m,\
         pressure_msl,soil_temperature_0cm,soil_moisture_0_to_1cm,snow_depth,visibility,\
         uv_index\
         &daily=weather_code,temperature_2m_min,temperature_2m_max,precipitation_sum,\
         precipitation_probability_max,snowfall_sum,sunrise,sunset,uv_index_max\
         &forecast_days=7&timezone=auto&timeformat=unixtime&wind_speed_unit=kmh",
        latitude = config.latitude,
        longitude = config.longitude,
        altitude = config.altitude_m,
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(StdDuration::from_secs(15))
        .build()?;
    let response = client.get(url).send()?.error_for_status()?;
    let payload = response.bytes()?;
    Ok(parse_forecast(&payload, Utc::now(), "open-meteo")?)
}

fn build_demo_forecast(now: DateTime<Utc>, utc_offset_seconds: i32) -> ForecastSnapshot {
    let local_now = now + chrono::Duration::seconds(utc_offset_seconds as i64);
    let today = local_now.date_naive();
    let base = today
        .and_time(chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap())
        .and_utc();

    let mut hourly = Vec::new();
    for i in 0..72 {
        let hour_time = base + chrono::Duration::hours(i);
        let hour_of_day = hour_time.hour() as f32;
        let temp = -5.0 + 10.0 * ((hour_of_day - 14.0).powi(2) / 49.0).exp().neg().exp();
        hourly.push(crate::HourlyForecast {
            at: hour_time,
            temperature_c: Some(temp),
            relative_humidity_pct: Some(70.0 + 20.0 * (hour_of_day / 24.0).sin()),
            apparent_temperature_c: Some(temp - 2.0),
            precipitation_mm: Some(0.0),
            precipitation_probability_pct: Some(10.0),
            snowfall_cm: Some(0.0),
            weather_code: Some(1),
            wind_speed_kmh: Some(15.0),
            wind_gusts_kmh: Some(25.0),
            pressure_msl_hpa: Some(1013.0),
            soil_temperature_0cm_c: Some(2.0),
            soil_moisture_0_1cm: Some(0.35),
            snow_depth_cm: Some(5.0),
            visibility_m: Some(8000.0),
            uv_index: Some(3.0),
        });
    }

    let mut daily = Vec::new();
    for i in 0..7 {
        let day = today + chrono::Duration::days(i);
        daily.push(crate::DailyForecast {
            date: day,
            weather_code: Some((i % 4) as u8),
            temperature_min_c: Some(-8.0 + i as f32 * 2.0),
            temperature_max_c: Some(-2.0 + i as f32 * 2.0),
            precipitation_sum_mm: if i == 2 { Some(2.5) } else { Some(0.0) },
            precipitation_probability_max_pct: Some((i * 15) as f32),
            snowfall_sum_cm: if i == 3 { Some(4.0) } else { Some(0.0) },
            sunrise: Some(base + chrono::Duration::hours(8) + chrono::Duration::days(i)),
            sunset: Some(base + chrono::Duration::hours(17) + chrono::Duration::days(i)),
            uv_index_max: Some((i % 5) as f32 * 2.0),
        });
    }

    ForecastSnapshot {
        schema_version: 1,
        fetched_at: now,
        valid_from: base,
        valid_until: base + chrono::Duration::days(7),
        latitude: 58.0105,
        longitude: 56.2502,
        timezone: "Asia/Yekaterinburg".to_owned(),
        source: "demo".to_owned(),
        hourly,
        daily,
    }
}

fn save_forecast(path: &Path, forecast: &ForecastSnapshot) -> Result<(), Box<dyn Error>> {
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let temporary = path.with_extension("json.tmp");
    fs::write(&temporary, serde_json::to_vec_pretty(forecast)?)?;
    fs::rename(&temporary, path)?;
    Ok(())
}

#[derive(Debug, Default, Deserialize)]
struct SensorFixture {
    outdoor: Option<FixtureOutdoor>,
    indoor: Option<FixtureIndoor>,
}

#[derive(Debug, Deserialize)]
struct FixtureOutdoor {
    temperature_c: f32,
}

#[derive(Debug, Deserialize)]
struct FixtureIndoor {
    temperature_c: f32,
    relative_humidity_pct: f32,
    pressure_hpa: f32,
}

struct Sensors {
    outdoor: Option<OutdoorReading>,
    indoor: Option<IndoorReading>,
}

fn load_sensors(config: &Config, now: DateTime<Utc>) -> Result<Sensors, Box<dyn Error>> {
    let fixture = if let Some(path) = &config.sensors_path {
        let file = File::open(path)?;
        serde_json::from_reader(BufReader::new(file))?
    } else {
        SensorFixture {
            outdoor: Some(FixtureOutdoor {
                temperature_c: -4.2,
            }),
            indoor: Some(FixtureIndoor {
                temperature_c: 21.4,
                relative_humidity_pct: 46.0,
                pressure_hpa: 1013.2,
            }),
        }
    };

    let outdoor = fixture.outdoor.map(|outdoor| OutdoorReading {
        temperature_c: outdoor.temperature_c,
        sampled_at: now,
    });
    let indoor = fixture.indoor.map(|indoor| IndoorReading {
        temperature_c: indoor.temperature_c,
        relative_humidity_pct: indoor.relative_humidity_pct,
        pressure_hpa: indoor.pressure_hpa,
        sampled_at: now,
    });
    if let Some(outdoor) = &outdoor {
        outdoor.validate()?;
    }
    if let Some(indoor) = &indoor {
        indoor.validate()?;
    }
    Ok(Sensors { outdoor, indoor })
}

fn resolve_audio(data_dir: &Path, voice_dir: &str, token: &str) -> Option<PathBuf> {
    let directory = data_dir.join(voice_dir);
    let direct = directory.join(format!("{token}.wav"));
    if direct.exists() {
        return Some(direct);
    }

    let mut variants = Vec::new();
    for index in 0..32 {
        let path = directory.join(format!("{token}_{index}.wav"));
        if path.exists() {
            variants.push(path);
        }
    }
    if variants.is_empty() {
        None
    } else {
        let mut rng = rand::thread_rng();
        variants.choose(&mut rng).cloned()
    }
}

fn resolve_tokens_to_paths(data_dir: &Path, voice_dir: &str, tokens: &[String]) -> Vec<PathBuf> {
    tokens
        .iter()
        .filter_map(|token| resolve_audio(data_dir, voice_dir, token))
        .collect()
}

fn play_audio(paths: &[PathBuf], gain: f32) -> Result<(), Box<dyn Error>> {
    // Тихие часы/нулевая громкость: не открываем аудиопоток вообще.
    if gain <= 0.0 {
        return Ok(());
    }
    let (_stream, handle) = rodio::OutputStream::try_default()?;
    let sink = rodio::Sink::try_new(&handle)?;
    sink.set_volume(gain);
    for path in paths {
        let file = File::open(path)?;
        let source = rodio::Decoder::new(BufReader::new(file))?;
        sink.append(source);
    }
    sink.sleep_until_end();
    Ok(())
}
