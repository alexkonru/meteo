use chrono::Datelike;
use chrono::{DateTime, Duration, Timelike, Utc};
use core_logic::config::StationConfig;
use core_logic::geocoding::parse_geocoding;
use core_logic::history::{PressureHistory, PressureSample};
use core_logic::open_meteo::parse_forecast;
use core_logic::report::{
    PressureUnit, ReportInput, ReportIntent, ReportOptions, compute_outdoor_apparent_temperature_c,
    pressure_to_msl_hpa,
};
use core_logic::ui_model::StationUiState;
use core_logic::voice_cmd::{ParseOutcome, ScreenId, parse_voice_query};
use core_logic::{
    DailyForecast, ForecastFreshness, ForecastSnapshot, HolidayCalendar, HolidayEvent,
    HourlyForecast, IndoorReading, OutdoorReading,
};
use qrcode::render::svg as svg_render;
use rand::seq::SliceRandom;
use serde::{Deserialize, Serialize};
use std::cell::RefCell;
use std::collections::{HashMap, HashSet, VecDeque};
use std::env;
use std::error::Error;
use std::fs::{self, File};
use std::io::{BufRead, BufReader, Read, Write};
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::ops::Neg;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::rc::Rc;
use std::sync::{Arc, LazyLock, Mutex, MutexGuard};
use std::time::{Duration as StdDuration, SystemTime};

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

    // При запуске с --serve без явного --serial автоматически подхватываем
    // плату ESP32-S3, если она подключена как /dev/ttyACM0.
    if config.serial_path.is_none() && config.serve_port.is_some() {
        let default_port = PathBuf::from("/dev/ttyACM0");
        if default_port.exists() {
            config.serial_path = Some(default_port);
        }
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
    let need_fetch = config.fetch
        || (config.serve_port.is_some()
            && forecast.as_ref().is_none_or(|f| {
                !matches!(
                    f.freshness(now, Duration::hours(FORECAST_MAX_AGE_HOURS)),
                    ForecastFreshness::Fresh { .. }
                )
            }));
    let mut fetch_ok = false;
    if need_fetch {
        let prev_hourly = forecast.as_ref().map(|f| f.hourly.as_slice());
        match fetch_forecast(&config, prev_hourly) {
            Ok(fetched) => {
                save_forecast(&config.cache_path, &fetched)?;
                forecast = Some(fetched);
                fetch_ok = true;
                println!("forecast: downloaded and cached");
            }
            Err(error) => {
                if forecast.is_some() {
                    eprintln!("warning: download failed ({error}); using cached forecast");
                } else {
                    eprintln!(
                        "warning: download failed ({error}); no cache available; using demo forecast"
                    );
                }
            }
        }
    }

    let freshness = match &forecast {
        Some(f) if f.source != "demo" => f.freshness(now, Duration::hours(FORECAST_MAX_AGE_HOURS)),
        _ => ForecastFreshness::Missing,
    };
    let sensors = load_sensors(&config, now, forecast.as_ref())?;
    let raw_outdoor = sensors.outdoor;
    let raw_indoor = sensors.indoor;

    let connected = if fetch_ok {
        true
    } else {
        check_internet_reachable()
    };

    // ---- mutable server state -------------------------------------------
    let station_config = Rc::new(RefCell::new(station_config));
    let photos: Rc<RefCell<Vec<String>>> = Rc::new(RefCell::new(Vec::new()));

    let pressure = raw_indoor
        .as_ref()
        .map(|i| i.pressure_hpa)
        .unwrap_or(1013.2);

    // История давления и «сырые» показания датчиков живут в общем
    // потокобезопасном состоянии: их обновляет фоновый serial-поток.
    let mut live_sensors = LiveSensors {
        outdoor: raw_outdoor,
        indoor: raw_indoor,
        history: PressureHistory::new(),
        sensor_samples: Vec::new(),
        serial_active: false,
    };

    // Заполняем историю давления минимум 24–25 точками, чтобы график всегда рисовался.
    {
        let h = &mut live_sensors.history;
        let cutoff = now - Duration::hours(25);
        if let Some(f) = forecast.as_ref() {
            let mut points: Vec<(DateTime<Utc>, f32)> = f
                .hourly
                .iter()
                .filter(|hour| hour.at >= cutoff && hour.at <= now)
                .filter_map(|hour| hour.pressure_msl_hpa.map(|p| (hour.at, p)))
                .collect();
            points.sort_by_key(|(at, _)| *at);
            // Если точек за 25ч меньше 2, дозаполняем плавной кривой к текущему давлению.
            if points.len() < 2 {
                points.clear();
                for i in 0..=24 {
                    let at = now - Duration::hours(24 - i);
                    let phase = 2.0 * std::f32::consts::PI * ((i as f32 - 24.0) / 24.0);
                    let p = pressure + 2.5 * phase.sin();
                    points.push((at, p));
                }
            }
            for (at, p) in points {
                h.push(
                    PressureSample {
                        at,
                        pressure_hpa: p,
                    },
                    Duration::hours(24),
                );
            }
        } else {
            // Нет прогноза вообще — используем демо-прогноз и плавную кривую к текущему давлению.
            let demo = build_demo_forecast(now, config.utc_offset_seconds);
            forecast = Some(demo);
            eprintln!("warning: no forecast available; using demo forecast");
            for i in 0..=24 {
                let at = now - Duration::hours(24 - i);
                let phase = 2.0 * std::f32::consts::PI * ((i as f32 - 24.0) / 24.0);
                let p = pressure + 2.5 * phase.sin();
                h.push(
                    PressureSample {
                        at,
                        pressure_hpa: p,
                    },
                    Duration::hours(24),
                );
            }
        }
        // Всегда добавляем текущую точку «сейчас» с давлением датчика, чтобы правый край графика
        // заканчивался ровно в now.
        h.push(
            PressureSample {
                at: now,
                pressure_hpa: pressure,
            },
            Duration::hours(24),
        );
    }

    let live = Arc::new(Mutex::new(live_sensors));
    let pending_voice: Arc<Mutex<VecDeque<VoiceEvent>>> = Arc::new(Mutex::new(VecDeque::new()));
    if let Some(serial_path) = config.serial_path.clone() {
        spawn_serial_reader(
            serial_path,
            config.serial_baud,
            Arc::clone(&live),
            Arc::clone(&pending_voice),
        );
    }
    if config.serve_port.is_some() {
        spawn_udp_listener(Arc::clone(&live), Arc::clone(&pending_voice));
    }

    let port = config.serve_port.unwrap_or(8080);
    let local_ip = local_ipv4();
    let initial_ui = {
        let live = lock_live(&live);
        build_ui_state(
            &station_config.borrow(),
            &live.history,
            now,
            connected,
            &live.outdoor,
            &live.indoor,
            forecast.as_ref(),
            freshness,
            &holidays,
            port,
            &local_ip,
        )
    };

    let play_flag = config.play;
    let weather = Arc::new(WeatherBackground::default());

    let state = Rc::new(RefCell::new(ServerState {
        config,
        station_config,
        ui_state: Rc::new(RefCell::new(initial_ui)),
        forecast: Rc::new(RefCell::new(forecast)),
        live,
        holidays,
        now,
        connected,
        last_api_ok: fetch_ok,
        freshness,
        play: play_flag,
        photos,
        local_ip,
        last_network_check: None,
        pending_voice,
        weather,
    }));

    // Временный Ref здесь нельзя держать в условии if-let: в edition 2021
    // он живёт до конца всего блока и RefCell остаётся borrowed на всё
    // время работы сервера, ломая borrow_mut() в обработчиках POST.
    let serve_port = state.borrow().config.serve_port;
    if let Some(serve_port) = serve_port {
        spawn_weather_worker(Arc::clone(&state.borrow().weather));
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
            let live = lock_live(&st.live);
            let baro_trend = live.history.trend(st.now, Duration::hours(3), 1.0);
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
                live.outdoor,
                live.indoor,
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
        let (outdoor_cal, indoor_cal) = calibrate_readings(
            &sc_val,
            raw_outdoor_val,
            raw_indoor_val,
            forecast_clone.as_ref(),
            now_val,
        );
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

/// Живые показания датчиков и история давления. Обновляется фоновым
/// serial-потоком и читается веб-сервером через Arc<Mutex<...>>.
struct LiveSensors {
    outdoor: Option<OutdoorReading>,
    indoor: Option<IndoorReading>,
    history: PressureHistory,
    /// Образцы, полученные от реального датчика. Переживают пересборку
    /// истории из прогноза на каждом запросе /api/state.
    sensor_samples: Vec<PressureSample>,
    /// true, как только от платы пришла хотя бы одна валидная строка.
    serial_active: bool,
}

fn lock_live(live: &Arc<Mutex<LiveSensors>>) -> MutexGuard<'_, LiveSensors> {
    live.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Пересобирает историю давления из прогноза, сохраняя реальные сэмплы,
/// которые успел накопить serial-поток.
fn rebuild_history(
    live: &mut LiveSensors,
    forecast: Option<&ForecastSnapshot>,
    now: DateTime<Utc>,
) {
    let pressure = live.indoor.as_ref().map_or(1013.2, |i| i.pressure_hpa);
    let sensor_samples = live.sensor_samples.clone();
    let mut history = PressureHistory::new();
    let cutoff = now - Duration::hours(25);
    if let Some(f) = forecast {
        let mut points: Vec<(DateTime<Utc>, f32)> = f
            .hourly
            .iter()
            .filter(|hour| hour.at >= cutoff && hour.at <= now)
            .filter_map(|hour| hour.pressure_msl_hpa.map(|p| (hour.at, p)))
            .collect();
        points.sort_by_key(|(at, _)| *at);
        if points.len() < 2 {
            points.clear();
            for i in 0..=24 {
                let at = now - Duration::hours(24 - i);
                let phase = 2.0 * std::f32::consts::PI * ((i as f32 - 24.0) / 24.0);
                let p = pressure + 2.5 * phase.sin();
                points.push((at, p));
            }
        }
        for (at, p) in points {
            history.push(
                PressureSample {
                    at,
                    pressure_hpa: p,
                },
                Duration::hours(24),
            );
        }
    }
    for sample in sensor_samples {
        history.push(sample, Duration::hours(24));
    }
    history.push(
        PressureSample {
            at: now,
            pressure_hpa: pressure,
        },
        Duration::hours(24),
    );
    live.history = history;
}

struct WeatherRequest {
    config: Config,
    prev_hourly: Vec<HourlyForecast>,
    need_forecast: bool,
}

struct WeatherUpdate {
    connected: bool,
    attempted: bool,
    fetched: Option<ForecastSnapshot>,
}

#[derive(Default)]
struct WeatherBackground {
    request: Mutex<Option<WeatherRequest>>,
    results: Mutex<VecDeque<WeatherUpdate>>,
}

/// Единое изменяемое состояние веб-сервера. Все поля, которые могут
/// меняться в runtime (конфигурация, состояние UI, прогноз, история),
/// находятся внутри Rc<RefCell<...>>.
struct ServerState {
    config: Config,
    station_config: Rc<RefCell<StationConfig>>,
    ui_state: Rc<RefCell<StationUiState>>,
    forecast: Rc<RefCell<Option<ForecastSnapshot>>>,
    live: Arc<Mutex<LiveSensors>>,
    holidays: Vec<HolidayEvent>,
    now: DateTime<Utc>,
    connected: bool,
    last_api_ok: bool,
    freshness: ForecastFreshness,
    play: bool,
    photos: Rc<RefCell<Vec<String>>>,
    local_ip: String,
    last_network_check: Option<DateTime<Utc>>,
    pending_voice: Arc<Mutex<VecDeque<VoiceEvent>>>,
    weather: Arc<WeatherBackground>,
}

/// Единая функция калибровки датчиков: применяет офсеты из StationConfig и,
/// при включённом QNH, один раз приводит давление к уровню моря. Результат
/// идёт и на экран, и в голосовые ответы, чтобы значения всегда совпадали.
fn calibrate_readings(
    sc: &StationConfig,
    raw_out: Option<OutdoorReading>,
    raw_in: Option<IndoorReading>,
    forecast: Option<&ForecastSnapshot>,
    now: DateTime<Utc>,
) -> (Option<OutdoorReading>, Option<IndoorReading>) {
    let outdoor = if sc.outdoor_sensor_installed {
        raw_out.map(|r| OutdoorReading {
            temperature_c: sc.calibrated_outdoor_temp(r.temperature_c),
            sampled_at: r.sampled_at,
        })
    } else {
        core_logic::outdoor_from_forecast(forecast, now)
    };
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
    ip_or_host: &str,
) -> StationUiState {
    let (outdoor, indoor) =
        calibrate_readings(station_config, *raw_outdoor, *raw_indoor, forecast, now);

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
        ip_or_host,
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

fn spawn_weather_worker(background: Arc<WeatherBackground>) {
    std::thread::spawn(move || {
        loop {
            let request = background
                .request
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();
            if let Some(request) = request {
                let connected = check_internet_reachable();
                let mut fetched = None;
                if request.need_forecast
                    && connected
                    && let Ok(forecast) =
                        fetch_forecast(&request.config, Some(&request.prev_hourly))
                {
                    fetched = Some(forecast);
                }
                background
                    .results
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .push_back(WeatherUpdate {
                        connected: connected || fetched.is_some(),
                        attempted: request.need_forecast,
                        fetched,
                    });
            }
            std::thread::sleep(StdDuration::from_millis(200));
        }
    });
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
            let search_from = request_bytes.len().saturating_sub(3);
            request_bytes.extend_from_slice(&chunk[..n]);
            if request_bytes[search_from..]
                .windows(4)
                .any(|w| w == b"\r\n\r\n")
            {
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
            let qr = qr_matrix_svg(&format!(
                "http://{}:{}/config",
                state.borrow().local_ip,
                port
            ))?;
            let html = HTML_SIMULATOR.replace("__QR_SETTINGS__", &qr);
            Ok(http_response(200, "text/html; charset=utf-8", &html))
        }
        ("GET", "/config") => {
            let qr = qr_matrix_svg(&format!(
                "http://{}:{}/config",
                state.borrow().local_ip,
                port
            ))?;
            let html = HTML_CONFIG.replace("__QR_CONFIG__", &qr);
            Ok(http_response(200, "text/html; charset=utf-8", &html))
        }
        ("GET", "/api/state") => {
            let navigate_to = drain_voice_events(state);
            let now = Utc::now();
            let mut st = state.borrow_mut();

            // Применяем результаты фонового воркера: сеть и прогноз
            // никогда не блокируют отрисовку /api/state.
            loop {
                let update = st
                    .weather
                    .results
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .pop_front();
                let Some(update) = update else {
                    break;
                };
                st.connected = update.connected;
                if let Some(fetched) = update.fetched {
                    let _ = save_forecast(&st.config.cache_path, &fetched);
                    let freshness = fetched.freshness(now, Duration::hours(FORECAST_MAX_AGE_HOURS));
                    *st.forecast.borrow_mut() = Some(fetched.clone());
                    st.freshness = freshness;
                    st.last_api_ok = true;
                    let mut live = lock_live(&st.live);
                    if !live.serial_active
                        && let Ok(sens) = load_sensors(&st.config, now, Some(&fetched))
                    {
                        live.outdoor = sens.outdoor;
                        live.indoor = sens.indoor;
                    }
                } else if update.attempted {
                    st.last_api_ok = false;
                }
            }

            // Пересчитываем свежесть для текущего now (если прогноз реальный, не демо).
            let forecast_clone = st.forecast.borrow().clone();
            st.freshness = match forecast_clone.as_ref() {
                Some(f) if f.source != "demo" => {
                    f.freshness(now, Duration::hours(FORECAST_MAX_AGE_HOURS))
                }
                _ => ForecastFreshness::Missing,
            };

            // Проверка сети не чаще одного раза в 30 секунд. Работа выполняется
            // в фоновом потоке; здесь только постановка задачи.
            let time_to_check = st
                .last_network_check
                .is_none_or(|t| now - t >= Duration::seconds(30));
            if time_to_check {
                st.last_network_check = Some(now);
                let need_forecast = !matches!(st.freshness, ForecastFreshness::Fresh { .. });
                if need_forecast || st.weather.request.lock().unwrap().is_none() {
                    let sc = st.station_config.borrow();
                    let forecast_config = Config {
                        latitude: sc.latitude,
                        longitude: sc.longitude,
                        altitude_m: sc.altitude_m,
                        ..st.config.clone()
                    };
                    drop(sc);
                    let request = WeatherRequest {
                        config: forecast_config,
                        prev_hourly: forecast_clone
                            .as_ref()
                            .map(|f| f.hourly.clone())
                            .unwrap_or_default(),
                        need_forecast,
                    };
                    *st.weather
                        .request
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(request);
                }
            }

            let connected = st.connected;
            // Всегда обновляем историю давления из актуального прогноза,
            // чтобы правый край графика заканчивался в now. Реальные сэмплы
            // serial-потока при этом сохраняются.
            {
                let mut live = lock_live(&st.live);
                rebuild_history(&mut live, (*st.forecast.borrow()).as_ref(), now);
                let updated = build_ui_state(
                    &st.station_config.borrow(),
                    &live.history,
                    now,
                    connected,
                    &live.outdoor,
                    &live.indoor,
                    st.forecast.borrow().as_ref(),
                    st.freshness,
                    &st.holidays,
                    port,
                    &st.local_ip,
                );
                *st.ui_state.borrow_mut() = updated;
            }
            drop(st);
            let mut json_value = serde_json::to_value(&*state.borrow().ui_state.borrow())?;
            if let Some(navigate_to) = navigate_to {
                json_value.as_object_mut().unwrap().insert(
                    "navigate_to".to_owned(),
                    serde_json::Value::String(navigate_to),
                );
            }
            let json = serde_json::to_string(&json_value)?;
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
        ("POST", "/api/sensors") => {
            let live = state.borrow().live.clone();
            handle_sensor_text(&body, &live, "http");
            let json = serde_json::to_string(&serde_json::json!({"ok": true}))?;
            Ok(http_response(200, "application/json", &json))
        }
        ("POST", "/api/config") => {
            let new_config: StationConfig = serde_json::from_str(&body)?;
            new_config.validate()?;
            {
                let st = state.borrow_mut();
                *st.station_config.borrow_mut() = new_config.clone();
                let live = lock_live(&st.live);
                let updated = build_ui_state(
                    &st.station_config.borrow(),
                    &live.history,
                    Utc::now(),
                    st.connected,
                    &live.outdoor,
                    &live.indoor,
                    st.forecast.borrow().as_ref(),
                    st.freshness,
                    &st.holidays,
                    port,
                    &st.local_ip,
                );
                *st.ui_state.borrow_mut() = updated;
            }
            // Сохраняем обновлённую конфигурацию на диск.
            let (cfg_for_save, old_lat, old_lon, sc_for_save) = {
                let st_ref = state.borrow();
                let sc = st_ref.station_config.borrow();
                let mut cfg_for_save = st_ref.config.clone();
                cfg_for_save.latitude = sc.latitude;
                cfg_for_save.longitude = sc.longitude;
                cfg_for_save.altitude_m = sc.altitude_m;
                cfg_for_save.utc_offset_seconds = sc.utc_offset_seconds;
                cfg_for_save.pressure_unit = sc.pressure_unit;
                cfg_for_save.serve_port = Some(port);
                (
                    cfg_for_save,
                    st_ref.config.latitude,
                    st_ref.config.longitude,
                    sc.clone(),
                )
            };
            save_station_config(&cfg_for_save, &sc_for_save)?;
            // Если изменились координаты, перекачаем прогноз для нового места.
            if (old_lat - sc_for_save.latitude).abs() > 1e-6
                || (old_lon - sc_for_save.longitude).abs() > 1e-6
            {
                let forecast_config = Config {
                    latitude: sc_for_save.latitude,
                    longitude: sc_for_save.longitude,
                    altitude_m: sc_for_save.altitude_m,
                    ..cfg_for_save.clone()
                };
                let prev_forecast = {
                    let st_ref = state.borrow();
                    st_ref.forecast.borrow().clone()
                };
                let prev_hourly = prev_forecast.as_ref().map(|f| f.hourly.as_slice());
                match fetch_forecast(&forecast_config, prev_hourly) {
                    Ok(fetched) => {
                        let _ = save_forecast(&cfg_for_save.cache_path, &fetched);
                        let fresh =
                            fetched.freshness(Utc::now(), Duration::hours(FORECAST_MAX_AGE_HOURS));
                        let mut st_mut = state.borrow_mut();
                        *st_mut.forecast.borrow_mut() = Some(fetched);
                        st_mut.last_api_ok = true;
                        st_mut.connected = true;
                        st_mut.freshness = fresh;
                        st_mut.last_network_check = Some(Utc::now());
                        // Обновляем сенсоры под новый прогноз только если
                        // serial-поток ещё не дал реальных показаний.
                        let forecast_data = (*st_mut.forecast.borrow()).clone();
                        let mut live = lock_live(&st_mut.live);
                        if !live.serial_active
                            && let Ok(sens) =
                                load_sensors(&st_mut.config, Utc::now(), forecast_data.as_ref())
                        {
                            live.outdoor = sens.outdoor;
                            live.indoor = sens.indoor;
                        }
                        rebuild_history(&mut live, st_mut.forecast.borrow().as_ref(), Utc::now());
                        let updated = build_ui_state(
                            &st_mut.station_config.borrow(),
                            &live.history,
                            Utc::now(),
                            st_mut.connected,
                            &live.outdoor,
                            &live.indoor,
                            st_mut.forecast.borrow().as_ref(),
                            st_mut.freshness,
                            &st_mut.holidays,
                            port,
                            &st_mut.local_ip,
                        );
                        *st_mut.ui_state.borrow_mut() = updated;
                    }
                    Err(_) => {
                        let mut st_mut = state.borrow_mut();
                        st_mut.last_api_ok = false;
                        st_mut.connected = check_internet_reachable();
                    }
                }
            }
            let json = {
                let st_ref = state.borrow();
                serde_json::to_string(&*st_ref.ui_state.borrow())?
            };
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
                    Utc::now(),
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
            let (raw_outdoor_val, raw_indoor_val, baro_trend_val) = {
                let st = state.borrow();
                let live = lock_live(&st.live);
                (
                    live.outdoor,
                    live.indoor,
                    live.history.trend(now_val, Duration::hours(3), 1.0),
                )
            };
            let (outdoor_cal, indoor_cal) = calibrate_readings(
                &sc_val,
                raw_outdoor_val,
                raw_indoor_val,
                forecast_clone.as_ref(),
                now_val,
            );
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
        ("POST", "/api/voice-preview") => {
            let req: VoicePreviewRequest = serde_json::from_str(&body)?;
            let (now_val, sc_val, data_dir_val) = {
                let st = state.borrow();
                let sc = st.station_config.borrow();
                (Utc::now(), sc.clone(), st.config.data_dir.clone())
            };
            let voice_profile = req.voice_profile.unwrap_or(sc_val.voice_profile);
            let paths = resolve_tokens_to_paths(
                &data_dir_val,
                voice_profile.dir_name(),
                &["ack_ready".to_owned()],
            );
            let local_hour = now_val
                .with_timezone(&chrono::FixedOffset::east_opt(sc_val.utc_offset_seconds).unwrap())
                .hour();
            let gain = sc_val.effective_audio_gain(Some(local_hour));
            if !paths.is_empty() {
                let _ = play_audio(&paths, gain);
            }
            Ok(http_response(
                200,
                "application/json",
                &serde_json::to_string(&serde_json::json!({"ok": true}))?,
            ))
        }
        ("GET", path) if path.starts_with("/api/geocode?name=") => {
            let encoded = path
                .trim_start_matches("/api/geocode?name=")
                .split('&')
                .next()
                .unwrap_or("");
            let name = urlencoding::decode(encoded)
                .map(|value| value.into_owned())
                .unwrap_or_else(|_| encoded.to_owned());
            match search_city(&name) {
                Ok(locations) => {
                    let results: Vec<serde_json::Value> = locations
                        .into_iter()
                        .map(|loc| {
                            serde_json::json!({
                                "name": loc.name,
                                "country": loc.country,
                                "admin1": loc.admin1,
                                "latitude": loc.latitude,
                                "longitude": loc.longitude,
                                "timezone": loc.timezone,
                                "elevation": loc.elevation_m,
                                "feature_code": loc.feature_code,
                                "population": loc.population,
                            })
                        })
                        .collect();
                    let json = serde_json::to_string(&serde_json::json!({"results": results}))?;
                    Ok(http_response(200, "application/json", &json))
                }
                Err(error) => {
                    eprintln!("geocode error: {error}");
                    Ok(http_response(200, "application/json", "{\"results\":[]}"))
                }
            }
        }
        _ => Ok(http_response(404, "text/plain", "Not Found")),
    }
}

#[derive(Debug, Serialize, Deserialize)]
struct VoiceRequest {
    query: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VoiceEventKind {
    WakeWord,
    Command,
    NotUnderstood,
    NotHeard,
}

#[derive(Debug, Clone)]
struct VoiceEvent {
    kind: VoiceEventKind,
    query: String,
    confidence: f32,
}

#[derive(Debug, Deserialize)]
struct VoicePreviewRequest {
    voice_profile: Option<core_logic::config::VoiceProfile>,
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
.status-bar { height: 28px; flex-shrink: 0; background: #070A10; border-bottom: 1px solid #1E293B; display: flex; align-items: center; justify-content: space-between; padding: 0 7px; z-index: 10; position: relative; overflow: hidden; flex-wrap: nowrap; }
.status-left { display: flex; align-items: center; gap: 8px; white-space: nowrap; min-width: 0; flex: 1 1 0; }
#status-wifi { display: flex; align-items: center; gap: 4px; white-space: nowrap; flex: 0 0 auto; }
#status-wifi .offline-note { color: #F43F5E; font-size: 12px; margin-left: 2px; white-space: nowrap; }
.status-left .city { color: #E2E8F0; font-size: 13px; font-weight: 600; min-width: 0; overflow: hidden; text-overflow: ellipsis; max-width: 110px; }
.status-center { position: absolute; left: 50%; top: 50%; transform: translate(-50%, -50%); white-space: nowrap; }
.status-center .date { color: #CBD5E1; font-size: 13px; white-space: nowrap; }
.status-right { display: flex; align-items: center; gap: 6px; white-space: nowrap; flex: 0 0 auto; }
.status-bar svg { display: block; }
.wifi { width: 15px; height: 15px; }
.speaker { width: 14px; height: 14px; }
.viewport { flex: 1; position: relative; overflow: hidden; }
#weather-canvas { position: absolute; inset: 0; pointer-events: none; z-index: 1; width: 100%; height: 100%; }
.screen-content { position: absolute; top: 0; left: 0; right: 0; bottom: 0; display: none; overflow: hidden; z-index: 2; }
.screen-content.active { display: block; }

.nav-arrow { position: absolute; top: 50%; transform: translateY(-50%); width: 22px; height: 44px; background: transparent; border: none; box-shadow: none; color: #CBD5E1; z-index: 20; cursor: pointer; display: flex; align-items: center; justify-content: center; user-select: none; }
.nav-arrow:hover { background: transparent; color: #F8FAFC; }
.nav-prev { left: 2px; }
.nav-next { right: 2px; }
.nav-arrow svg { width: 18px; height: 18px; fill: none; stroke: currentColor; stroke-width: 2.5; stroke-linecap: round; stroke-linejoin: round; }

.mic-btn { position: absolute; bottom: 2px; right: 2px; width: 24px; height: 24px; background: transparent; border: none; box-shadow: none; z-index: 25; cursor: pointer; display: flex; align-items: center; justify-content: center; color: #38BDF8; }
.mic-btn:hover { background: transparent; color: #F8FAFC; }
.mic-btn svg { width: 16px; height: 16px; fill: none; stroke: currentColor; stroke-width: 2; stroke-linecap: round; stroke-linejoin: round; }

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

.main-grid { display: grid; grid-template-columns: 1fr 1fr; grid-template-rows: 1fr 36px; gap: 8px; height: 100%; padding: 8px 24px 8px 24px; }
.card { background: rgba(30,41,59,0.55); border: 1px solid #334155; border-radius: 10px; height: 100%; display: flex; flex-direction: column; overflow: hidden; padding: 8px 12px; }
.card.outdoor { border-top: 2px solid #38BDF8; }
.card.indoor { border-top: 2px solid #F59E0B; }
.card-title { font-size: 13px; font-weight: 700; text-transform: uppercase; letter-spacing: 0.1em; margin-bottom: 6px; }
.card-body { flex: 1; min-height: 0; display: flex; flex-direction: column; align-items: center; justify-content: center; }
.big-temp { font-size: 44px; font-weight: 700; color: #F8FAFC; line-height: 1; font-variant-numeric: tabular-nums; letter-spacing: -1px; }
.feels { font-size: 15px; color: #CBD5E1; margin-top: 6px; }
.card-footer { height: 66px; border-top: 1px solid rgba(71,85,105,0.4); padding-top: 4px; display: flex; flex-direction: column; justify-content: space-evenly; }
.detail-row { font-size: 14px; color: #CBD5E1; margin-top: 0; display: flex; gap: 8px; align-items: center; }
.detail-row > *:first-child { flex: 0 0 auto; }
.detail-row > *:last-child { flex: 1 1 auto; min-width: 0; text-align: right; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.detail-row b { color: #E2E8F0; font-weight: 600; }
#d-indoor-climate.excellent { color: #22C55E; font-weight: 700; }
#d-indoor-climate.good { color: #38BDF8; font-weight: 700; }
#d-indoor-climate.cool { color: #F59E0B; font-weight: 700; }
#d-indoor-climate.hot { color: #F43F5E; font-weight: 700; }
#d-indoor-climate.cold { color: #38BDF8; font-weight: 700; }
#d-indoor-climate.dry { color: #FBBF24; font-weight: 700; }
#d-indoor-climate.wet { color: #38BDF8; font-weight: 700; }
.pressure-strip { grid-column: 1 / 3; height: 36px; display: flex; align-items: center; justify-content: center; gap: 12px; background: rgba(30,41,59,0.55); border: 1px solid #334155; border-radius: 8px; }
.pressure-strip .ps-label { font-size: 14px; color: #F8FAFC; }
.pressure-strip .ps-value { font-size: 16px; font-weight: 700; color: #F8FAFC; font-variant-numeric: tabular-nums; }
.pressure-strip .ps-trend { font-size: 13px; font-weight: 700; }
.ps-trend.trend-up { color: #22C55E; font-weight: 700; }
.ps-trend.trend-down { color: #F43F5E; font-weight: 700; }
.ps-trend.trend-steady { color: #CBD5E1; font-weight: 600; }

.big-screen { height: 100%; display: flex; flex-direction: column; padding: 8px 24px 12px 24px; }
.big-title { font-size: 14px; font-weight: 700; text-transform: uppercase; letter-spacing: 0.12em; margin-bottom: 4px; }
.big-row { flex: 1; display: flex; min-height: 0; }
.big-left { flex: 0 0 56%; display: flex; flex-direction: column; justify-content: center; padding-right: 12px; }
.big-right { flex: 1; display: grid; grid-template-columns: 1fr 1fr; grid-template-rows: 1fr 1fr; gap: 8px; padding-left: 12px; border-left: 1px solid #334155; }
.hero-temp { font-size: 58px; font-weight: 700; color: #F8FAFC; line-height: 1; font-variant-numeric: tabular-nums; }
.temp-source { font-size: 11px; line-height: 1.1; color: #94A3B8; min-height: 12px; }
.big-sub { font-size: 15px; color: #CBD5E1; margin-top: 6px; }
.big-note { font-size: 13px; color: #CBD5E1; margin-top: 4px; }
.plaque { background: rgba(30,41,59,0.55); border: 1px solid #334155; border-radius: 8px; padding: 4px 10px; display: flex; flex-direction: column; justify-content: center; gap: 2px; overflow: hidden; }
.plaque .p-label { font-size: 11px; color: #CBD5E1; text-transform: uppercase; letter-spacing: 0.06em; white-space: nowrap; }
.plaque .p-value { font-size: 14px; font-weight: 700; color: #F8FAFC; font-variant-numeric: tabular-nums; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.plaque .p-sub { font-size: 10px; color: #CBD5E1; white-space: nowrap; }
.plaque .p-value.trend-up { color: #10B981; }
.plaque .p-value.trend-down { color: #F97316; }
.outdoor-title { color: #38BDF8; }
.indoor-title { color: #F59E0B; }

.hourly-list { flex: 1; display: grid; grid-template-columns: repeat(4, 1fr); grid-template-rows: repeat(2, 1fr); gap: 6px; padding: 8px 26px; height: 100%; overflow: hidden; }
.hourly-card { background: rgba(30,41,59,0.55); border: 1px solid #334155; border-radius: 10px; padding: 4px; text-align: center; display: flex; flex-direction: column; align-items: center; justify-content: center; overflow: hidden; min-width: 0; }
.hourly-card .h-time { font-size: 16px; font-weight: 700; color: #CBD5E1; }
.hourly-card .h-icon { margin: 2px 0; }
.hourly-card .h-icon svg { width: 28px; height: 28px; }
.hourly-card .h-temp { font-size: 26px; font-weight: 800; color: #F8FAFC; font-variant-numeric: tabular-nums; }
.hourly-card .h-bottom { display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 2px; font-size: 12px; white-space: nowrap; }
.hourly-card .h-precip { font-size: 12px; font-weight: 700; color: #38BDF8; }
.hourly-card .h-precip.none { color: #94A3B8; }
.hourly-card .h-wind { font-size: 12px; color: #E2E8F0; }

.weekly-list { display: grid; grid-template-columns: repeat(auto-fit, minmax(0, 1fr)); grid-template-rows: 1fr; gap: 4px; padding: 0; height: 168px; overflow: hidden; }
.weekly-chart-wrap { flex: 1; background: transparent; border: none; padding: 0; overflow: visible; }
.weekly-day { background: rgba(30,41,59,0.55); border: 1px solid #334155; border-radius: 10px; padding: 4px 2px; text-align: center; display: flex; flex-direction: column; justify-content: space-between; align-items: center; overflow: hidden; min-width: 0; }
.weekly-day .d-name { font-size: 16px; font-weight: 800; color: #94A3B8; }
.weekly-day .d-name.weekend { color: #38BDF8; }
.weekly-day .d-date { font-size: 12px; font-weight: 600; color: #CBD5E1; margin-bottom: 4px; }
.weekly-day .d-icon { margin-bottom: 4px; }
.weekly-day .d-icon svg { width: 24px; height: 24px; }
.weekly-day .d-max { font-size: 17px; font-weight: 800; color: #F8FAFC; font-variant-numeric: tabular-nums; white-space: nowrap; }
.weekly-day .d-min { font-size: 14px; font-weight: 600; color: #CBD5E1; font-variant-numeric: tabular-nums; white-space: nowrap; }
.weekly-day .d-precip { font-size: 12px; font-weight: 700; color: #38BDF8; margin-top: 0; }
.weekly-day .d-sum { font-size: 11px; color: #CBD5E1; white-space: nowrap; }
.weekly-day .d-sum.wet { color: #CBD5E1; }
.weekly-day .d-wind { font-size: 11px; color: #CBD5E1; margin-top: 0; }
.out-head { display: flex; justify-content: space-between; align-items: center; margin-bottom: 8px; }
.out-sun { font-size: 14px; color: #F8FAFC; white-space: nowrap; }
.out-hero { display: flex; gap: 16px; align-items: flex-start; margin-bottom: 6px; }
.out-text { flex: 1; min-width: 0; display: flex; flex-direction: column; gap: 4px; }
.ot-l1 { font-size: 15px; font-weight: 700; color: #F8FAFC; white-space: normal; line-height: 1.2; }
.ot-l2 { font-size: 15px; color: #E2E8F0; white-space: nowrap; }
#o-yesterday { font-size: 14px; color: #CBD5E1; }
#o-range { font-size: 15px; font-weight: 600; color: #F8FAFC; }
.out-grid { display: grid; grid-template-columns: repeat(3, 1fr); gap: 6px; flex: 1; min-height: 0; }
.o-cell { border: 1px solid #26334D; border-radius: 8px; padding: 4px 8px; gap: 1px; display: flex; flex-direction: column; justify-content: center; overflow: hidden; }
.o-label { font-size: 13px; font-weight: 600; color: #CBD5E1; line-height: 1.1; white-space: nowrap; }
.o-value { font-size: 18px; font-weight: 800; color: #F8FAFC; line-height: 1.15; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.o-sub { font-size: 13px; color: #E2E8F0; line-height: 1.15; white-space: nowrap; overflow: hidden; text-overflow: ellipsis; }
.indoor-hero { display: flex; align-items: center; gap: 18px; margin-bottom: 8px; }
.climate-badge { font-size: 15px; font-weight: 700; padding: 2px 10px; border-radius: 6px; border: 1px solid; white-space: nowrap; }
.climate-badge.excellent { color: #22C55E; border-color: #22C55E; }
.climate-badge.good { color: #38BDF8; border-color: #38BDF8; }
.climate-badge.cool { color: #F59E0B; border-color: #F59E0B; }
.climate-badge.hot { color: #F43F5E; border-color: #F43F5E; }
.climate-badge.cold { color: #38BDF8; border-color: #38BDF8; }
.climate-badge.dry { color: #FBBF24; border-color: #FBBF24; }
.climate-badge.wet { color: #38BDF8; border-color: #38BDF8; }
.indoor-feels { font-size: 15px; color: #CBD5E1; margin-bottom: 8px; }
.indoor-plaques { display: flex; gap: 8px; height: 100%; overflow: hidden; }
.indoor-plaque { flex: 1; background: transparent; border: 1px solid #26334D; border-radius: 8px; padding: 10px 14px; display: flex; flex-direction: column; justify-content: space-between; gap: 4px; overflow: hidden; }
.indoor-plaque .pl-label { font-size: 14px; font-weight: 600; color: #CBD5E1; white-space: nowrap; }
.indoor-plaque .pl-value { font-size: 20px; font-weight: 800; color: #F8FAFC; white-space: nowrap; }
.indoor-plaque .pl-sub { font-size: 13px; color: #E2E8F0; white-space: nowrap; }
#i-range { font-size: 17px; font-weight: 700; line-height: 1.35; white-space: normal; }

.graphs-wrap { height: 100%; padding: 6px 24px 12px 24px; display: flex; flex-direction: column; overflow: hidden; }
.graph-header { display: flex; justify-content: space-between; align-items: center; margin-bottom: 6px; flex-wrap: nowrap; white-space: nowrap; gap: 6px; }
.graph-header .gh-title { font-size: 13px; font-weight: 700; color: #38BDF8; text-transform: uppercase; letter-spacing: 0.06em; white-space: nowrap; }
.graph-header .gh-now { font-size: 13px; color: #F8FAFC; white-space: nowrap; }
.graph-header .gh-now b { color: #F8FAFC; font-variant-numeric: tabular-nums; }
.graph-area { flex: 1; min-height: 0; background: #0F172A; border: 1px solid #334155; border-radius: 10px; overflow: hidden; position: relative; }
.graph-area svg { display: block; width: 100%; height: 100%; }

.insights-list { height: 100%; padding: 10px 26px; display: grid; grid-template-columns: max-content max-content 1fr; grid-auto-rows: 1fr; align-items: stretch; column-gap: 12px; overflow: hidden; }
.insight-row { display: contents; }
.insight-row .ir-title { font-weight: 700; color: #F8FAFC; white-space: nowrap; font-size: var(--title-size, 13px); display: flex; align-items: center; border-bottom: 1px solid rgba(51,65,85,0.45); padding: 4px 0; }
.insight-row .ir-grade { border-bottom: 1px solid rgba(51,65,85,0.4); padding: 6px 0; }
.insight-row .ir-grade { text-align: center; font-weight: 700; font-size: var(--badge-size, 12px); padding: var(--badge-pad, 2px 6px); border-radius: 4px; border: 1px solid; white-space: nowrap; }
.insight-row .ir-grade-cell { display: flex; align-items: center; justify-content: center; border-bottom: 1px solid rgba(51,65,85,0.45); padding: 4px 0; }
.insight-row .ir-grade.g-excellent { color: #22C55E; border-color: #22C55E; }
.insight-row .ir-grade.g-good { color: #38BDF8; border-color: #38BDF8; }
.insight-row .ir-grade.g-ok { color: #FBBF24; border-color: #FBBF24; }
.insight-row .ir-grade.g-bad, .insight-row .ir-grade.g-terrible { color: #F43F5E; border-color: #F43F5E; }
.insight-row .ir-text { color: #CBD5E1; white-space: normal; line-height: 1.2; font-size: var(--text-size, 13px); display: flex; align-items: center; border-bottom: 1px solid rgba(51,65,85,0.45); padding: 4px 0; }
.insight-row.holiday .ir-title, .insight-row.holiday .ir-text { color: #60A5FA; }

.slideshow-wrap { height: 100%; display: flex; align-items: center; justify-content: center; }
.slideshow-viewport { width: 100%; height: 100%; background: #0F172A; display: flex; flex-direction: column; align-items: center; justify-content: center; gap: 10px; color: #CBD5E1; font-size: 15px; text-align: center; overflow: hidden; position: relative; }
.slideshow-viewport img { width: 100%; height: 100%; object-fit: cover; display: none; }
.slideshow-viewport img.ready { display: block; }
.slideshow-placeholder { display: flex; flex-direction: column; align-items: center; gap: 10px; }
.slideshow-placeholder .sp-icon { width: 64px; height: 64px; color: #334155; fill: none; stroke: currentColor; stroke-width: 2; stroke-linecap: round; stroke-linejoin: round; }
.slideshow-caption { font-size: 15px; color: #CBD5E1; }

.settings-list { height: 100%; padding: 8px 26px; display: flex; flex-direction: column; justify-content: center; gap: 3px; overflow: hidden; }
.set-row { display: flex; align-items: center; justify-content: space-between; padding: 3px 8px; border-radius: 8px; cursor: pointer; user-select: none; width: 100%; min-width: 0; }
.set-row:hover { background: rgba(56,189,248,0.08); }
.set-row .sr-label { font-size: 15px; color: #E2E8F0; }
.set-row .sr-value { font-size: 16px; font-weight: 700; color: #38BDF8; font-variant-numeric: tabular-nums; white-space: nowrap; }
.set-row .sr-btns { display: flex; align-items: center; gap: 10px; }
.set-row.static { cursor: default; }
.set-row.static:hover { background: transparent; }
.sr-btn { background: rgba(30,41,59,0.8); border: 1px solid #334155; border-radius: 6px; color: #CBD5E1; font-size: 12px; font-weight: 700; width: 26px; height: 22px; cursor: pointer; padding: 0; line-height: 1; }
.sr-btn:hover { color: #F8FAFC; border-color: #38BDF8; }
.set-row.phone-row { margin-top: 4px; border-top: 1px solid rgba(71,85,105,0.4); padding-top: 6px; justify-content: flex-start; }
.set-row.phone-row .sr-label { font-weight: 700; color: #38BDF8; font-size: 15px; }
.qr-overlay { position: absolute; top: 0; left: 0; right: 0; bottom: 0; background: rgba(7,10,16,0.97); z-index: 40; display: none; align-items: center; justify-content: center; }
.qr-overlay.active { display: flex; }
.qr-card { width: 280px; height: 270px; padding: 12px 16px; gap: 6px; background: #0F172A; border: 1px solid #26334D; border-radius: 12px; display: flex; flex-direction: column; align-items: center; justify-content: space-between; box-sizing: border-box; }
.qr-card .qo-title { font-size: 13px; font-weight: 700; color: #38BDF8; text-transform: uppercase; letter-spacing: 0.1em; text-align: center; white-space: nowrap; margin-bottom: 2px; }
.qr-card .qr-matrix { background: #fff; padding: 8px; border-radius: 8px; flex-shrink: 0; }
.qr-card .qr-matrix svg { width: 128px; height: 128px; display: block; }
.qr-card .qo-url { font-size: 15px; color: #E2E8F0; word-break: break-all; text-align: center; line-height: 1.3; flex-shrink: 0; }
.qr-card .qo-close { background: #1E293B; border: 1px solid #334155; border-radius: 8px; padding: 6px 22px; color: #E2E8F0; font-size: 15px; font-weight: 700; cursor: pointer; flex-shrink: 0; }
.qo-close:hover { border-color: #38BDF8; color: #fff; }
.qo-url { font-size: 15px; color: #E2E8F0; word-break: break-all; text-align: center; }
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
<div class="temp-source" id="d-outdoor-source"></div>
<div class="feels" id="d-feels">—</div>
</div>
<div class="card-footer">
<div class="detail-row"><span style="color:#E2E8F0;font-weight:700">Влажность:</span> <span id="d-humidity" style="color:#F8FAFC">—%</span></div>
<div class="detail-row"><span style="color:#E2E8F0;font-weight:700">Ветер:</span> <span id="d-wind" style="color:#F8FAFC">—</span></div>
<div class="detail-row"><span style="color:#E2E8F0;font-weight:700">Осадки:</span> <span id="d-precip" style="color:#F8FAFC">—</span></div>
</div>
</div>
<div class="card indoor">
<div class="card-title" style="color:#F59E0B">В ДОМЕ</div>
<div class="card-body">
<div class="big-temp" id="d-indoor">—°</div>
<div class="feels" id="d-indoor-feels">—</div>
</div>
<div class="card-footer">
<div class="detail-row"><span style="color:#E2E8F0;font-weight:700">Влажность:</span> <span id="d-indoor-humidity" style="color:#F8FAFC">—%</span></div>
<div class="detail-row"><span style="color:#E2E8F0;font-weight:700">Микроклимат:</span> <b id="d-indoor-climate">Отлично</b></div>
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
<div class="out-head">
<div class="big-title outdoor-title">ПОГОДА НА УЛИЦЕ</div>
<div class="out-sun" id="o-sun">Восход 08:35   Закат 17:10</div>
</div>
<div class="out-hero">
<div class="hero-temp" id="o-temp">—°</div>
<div class="ot-l2" id="o-temp-source"></div>
<div class="out-text">
<div class="ot-l1" id="o-summary">—</div>
<div class="ot-l2" id="o-feels">—</div>
<div class="ot-l2" id="o-yesterday">—</div>
<div class="ot-l2" id="o-range">—</div>
</div>
</div>
<div class="out-grid">
<div class="o-cell"><div class="o-label">Ветер</div><div class="o-value" id="o-wind">—</div><div class="o-sub" id="o-gust">—</div></div>
<div class="o-cell"><div class="o-label">Влажность</div><div class="o-value" id="o-humidity">—%</div><div class="o-sub" id="o-precip">Осадки: —%</div></div>
<div class="o-cell"><div class="o-label">Давление</div><div class="o-value" id="o-pressure">—</div><div class="o-sub" id="o-pressure-trend">—</div></div>
<div class="o-cell"><div class="o-label" id="o-uv-label">УФ-индекс</div><div class="o-value" id="o-uv">—</div><div class="o-sub" id="o-uv-sub">—</div></div>
<div class="o-cell"><div class="o-label">Магнитное поле</div><div class="o-value" id="o-kp">—</div><div class="o-sub" id="o-kp-sub">—</div></div>
<div class="o-cell"><div class="o-label">Воздух (AQI)</div><div class="o-value" id="o-aqi">—</div><div class="o-sub" id="o-aqi-sub">—</div></div>
</div>
</div>
</div>

<div class="screen-content" id="sc-indoor">
<div class="big-screen">
<div class="big-title indoor-title">КЛИМАТ В ДОМЕ</div>
<div class="indoor-hero">
<div class="big-temp" id="i-temp" style="font-size:68px">—°</div>
<div class="climate-badge" id="i-climate-badge">—</div>
</div>
<div class="indoor-feels" id="i-feels">—</div>
<div class="indoor-plaques">
<div class="indoor-plaque"><div class="pl-label">Влажность</div><div class="pl-value" id="i-humidity">—%</div><div class="pl-sub" id="i-humidity-sub">Норма: 40–60%</div></div>
<div class="indoor-plaque"><div class="pl-label">Давление</div><div class="pl-value" id="i-pressure">—</div><div class="pl-sub" id="i-trend">—</div></div>
<div class="indoor-plaque"><div class="pl-label">За 24 часа</div><div class="pl-value" id="i-range"><div>Мин: <b id="i-range-min">—°</b></div><div>Макс: <b id="i-range-max">—°</b></div></div><div class="pl-sub" id="i-range-sub">Точка росы: —°</div></div>
</div>
</div>
</div>

<div class="screen-content" id="sc-hourly">
<div class="hourly-list" id="hourly-list"></div>
</div>

<div class="screen-content" id="sc-weekly">
<div style="display: flex; flex-direction: column; height: 100%; padding: 6px 24px 8px 24px; gap: 6px;">
<div class="weekly-list" id="weekly-list"></div>
<div class="weekly-chart-wrap" id="weekly-chart-wrap">
<svg id="weekly-chart" viewBox="0 0 432 96" width="100%" height="100%"></svg>
</div>
</div>
</div>

<div class="screen-content" id="sc-graphs">
<div class="graphs-wrap">
<div class="graph-header">
<div class="gh-title">АТМОСФЕРНОЕ ДАВЛЕНИЕ (24 Ч)</div>
<div class="gh-now" id="graph-now">—</div>
</div>
<div class="graph-area" id="graph-area"></div>
</div>
</div>

<div class="screen-content" id="sc-graphs-outdoor">
<div class="graphs-wrap">
<div class="graph-header">
<div class="gh-title">ТЕМПЕРАТУРА НА УЛИЦЕ</div>
<div class="gh-now" id="graph-now-outdoor">—</div>
</div>
<div class="graph-area" id="graph-area-outdoor"></div>
</div>
</div>

<div class="screen-content" id="sc-graphs-indoor">
<div class="graphs-wrap">
<div class="graph-header">
<div class="gh-title">ТЕМПЕРАТУРА В ДОМЕ</div>
<div class="gh-now" id="graph-now-indoor">—</div>
</div>
<div class="graph-area" id="graph-area-indoor"></div>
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
<div class="slideshow-caption">Фотографий нет — загрузите их через настройки</div>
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
<div class="set-row phone-row" onclick="openQrOverlay()"><span class="sr-label" style="font-weight:700; color:#38BDF8; font-size:15px;">Настройка через телефон</span></div>
</div>
</div>

<div class="qr-overlay" id="qr-overlay">
<div class="qr-card">
<div class="qo-title">Настройка через телефон</div>
<div class="qr-matrix" id="settings-qr">__QR_SETTINGS__</div>
<div class="qo-url" id="settings-qr-url">http://127.0.0.1:8080/config</div>
<button class="qo-close" onclick="closeQrOverlay()">Закрыть</button>
</div>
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
const SCREENS_ALL = ['main','outdoor','indoor','hourly','weekly','graphs','graphs-outdoor','graphs-indoor','insights','slideshow','settings'];
const SCREEN_ID_TO_KEY = {'MainHybrid':'main','MainOutdoor':'outdoor','MainIndoor':'indoor','Hourly':'hourly','Weekly':'weekly','GraphPressure':'graphs','GraphOutdoorTemp':'graphs-outdoor','GraphIndoorTemp':'graphs-indoor','Insights':'insights','Slideshow':'slideshow','Settings':'settings'};
const LABELS = {'main':'Главный','outdoor':'Улица','indoor':'Дом','hourly':'Почасовой','weekly':'Неделя','graphs':'Давление','graphs-outdoor':'Улица, 24 ч','graphs-indoor':'Дом, 24 ч','insights':'Сезон','slideshow':'Слайд-шоу','settings':'Настройки'};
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
    if(state.navigate_to){
      if(state.navigate_to==='__next') next();
      else if(state.navigate_to==='__prev') prev();
      else if(SCREENS.includes(state.navigate_to)) showScreen(SCREENS.indexOf(state.navigate_to));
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

function wifiSVG(mode, forecastStale){
  if(mode==='Online' && !forecastStale){
    return '<svg class="wifi" viewBox="0 0 24 24" fill="none" stroke="#10B981" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12.55a11 11 0 0 1 14.08 0"/><path d="M1.42 9a16 16 0 0 1 21.16 0"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><path d="M12 20h.01"/></svg>';
  }
  if(mode==='Online' && forecastStale){
    return '<svg class="wifi" viewBox="0 0 24 24" fill="none" stroke="#F59E0B" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M5 12.55a11 11 0 0 1 14.08 0"/><path d="M1.42 9a16 16 0 0 1 21.16 0"/><path d="M8.53 16.11a6 6 0 0 1 6.95 0"/><path d="M12 20h.01"/></svg><span style="color:#F59E0B;font-size:11px;margin-left:3px;white-space:nowrap">• Кэш</span>';
  }
  // Offline / OfflineNoForecast: crossed-out red circle + text on the same line
  return '<svg class="wifi" viewBox="0 0 24 24" fill="none" stroke="#F43F5E" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><circle cx="12" cy="12" r="9"/><line x1="9" y1="9" x2="15" y2="15" stroke="#F43F5E" stroke-width="2" stroke-linecap="round"/></svg><span class="offline-note">- Нет сети</span>';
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
  if(n===3){ return '<path d="M17.5 19H7a5 5 0 0 1-.5-9.97A6 6 0 0 1 18 10.5a3.5 3.5 0 0 1-.5 8.5z"/>'; }
  if(n===45||n===46||n===48){ return '<path d="M5 12h14M5 16h10M5 8h12"/>'; }
  if((n>=51&&n<=67)||(n>=80&&n<=82)){ return '<path d="M17.5 15H7a4 4 0 0 1-.4-7.98A5 5 0 0 1 16.5 8a3 3 0 0 1 1 7z"/><line x1="8" y1="18" x2="7" y2="21"/><line x1="12" y1="18" x2="11" y2="21"/><line x1="16" y1="18" x2="15" y2="21"/>'; }
  if((n>=71&&n<=77)||n===85||n===86){ return '<path d="M17.5 15H7a4 4 0 0 1-.4-7.98A5 5 0 0 1 16.5 8a3 3 0 0 1 1 7z"/><circle cx="8" cy="19" r="1" fill="currentColor"/><circle cx="12" cy="20" r="1" fill="currentColor"/><circle cx="16" cy="19" r="1" fill="currentColor"/>'; }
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
function uvLabel(uv){ if(uv==null) return '—'; if(uv<3) return 'низкий'; if(uv<6) return 'умеренный'; if(uv<8) return 'высокий'; if(uv<11) return 'очень высокий'; return 'экстремальный'; }
function kpPhrase(k){ if(k<2) return 'очень спокойное'; if(k<4) return 'спокойное'; if(k<5) return 'возмущённое'; return 'буря'; }
function kpColor(k){ if(k==null) return '#CBD5E1'; if(k<2) return '#22C55E'; if(k<4) return '#38BDF8'; if(k<5) return '#FBBF24'; return '#F43F5E'; }
function aqiPhrase(a){ if(a<=25) return 'хороший'; if(a<=40) return 'умеренный'; if(a<=60) return 'заметный'; if(a<=80) return 'загрязнённый'; return 'плохой'; }
function aqiColor(a){ if(a==null) return '#CBD5E1'; if(a<=25) return '#22C55E'; if(a<=40) return '#38BDF8'; if(a<=60) return '#FBBF24'; if(a<=80) return '#F59E0B'; return '#F43F5E'; }

function trendHtml(trend){
  const t = trend||'';
  if(t==='растёт') return '<span class="ps-trend trend-up">↑ растёт</span>';
  if(t==='падает') return '<span class="ps-trend trend-down">↓ падает</span>';
  if(t==='ровный') return '<span class="ps-trend trend-steady">не меняется</span>';
  return '<span style="color:#CBD5E1">—</span>';
}

function renderDashboard(d){
  const wifiMode = (state && state.status_bar && state.status_bar.mode)||'OfflineNoForecast';
  const forecastStale = (state && state.status_bar && state.status_bar.forecast_stale)||false;
  document.getElementById('city').textContent = (d.location_name||'Пермь').trim();
  document.getElementById('status-wifi').innerHTML = wifiSVG(wifiMode, forecastStale);
  document.getElementById('status-speaker').innerHTML = speakerSVG();
  const windUnit = (state && state.settings && state.settings.wind_unit_text) || 'м/с';
  const rangeText = (d.today_min_temp_c!=null&&d.today_max_temp_c!=null)? 'Днём '+fmtSign(d.today_max_temp_c)+'°   Ночью '+fmtSign(d.today_min_temp_c)+'°' : null;
  // Экран 1 — гибрид: симметричные карточки улица/дом + общее давление
  document.getElementById('d-outdoor').textContent = fmtTemp(d.outdoor_temp_c);
  const outdoorSource = d.outdoor_source_is_forecast ? '(по прогнозу)' : '';
  document.getElementById('d-outdoor-source').textContent = outdoorSource;
  document.getElementById('o-temp-source').textContent = outdoorSource;
  document.getElementById('d-feels').textContent = 'Ощущается как '+(d.outdoor_apparent_temp_c!=null?fmtSign(d.outdoor_apparent_temp_c):'—')+'°';
  document.getElementById('d-humidity').textContent = d.outdoor_humidity_pct!=null? d.outdoor_humidity_pct.toFixed(0)+'%':'—';
  document.getElementById('d-wind').textContent = d.wind_speed_ms!=null? d.wind_speed_ms.toFixed(1)+' '+windUnit:'—';
  const precipProb = d.precip_prob_pct!=null? Math.round(d.precip_prob_pct):null;
  document.getElementById('d-precip').textContent = precipProb!=null
    ? (d.precip_mm_now!=null&&d.precip_mm_now>0? precipProb+'% ('+d.precip_mm_now.toFixed(1)+' мм)':precipProb+'%')
    : '—';
  document.getElementById('d-indoor').textContent = fmtTemp(d.indoor_temp_c);
  document.getElementById('d-indoor-feels').textContent = 'Ощущается как '+(d.indoor_apparent_temp_c!=null?fmtSign(d.indoor_apparent_temp_c):'—')+'°';
  const climate = d.indoor_climate_status||'—';
  const elClimate = document.getElementById('d-indoor-climate');
  elClimate.textContent = climate;
  elClimate.className = '';
  if(climate==='Отлично') elClimate.classList.add('excellent');
  else if(climate==='Прохладно') elClimate.classList.add('good');
  else if(climate==='Тепло') elClimate.classList.add('cool');
  else if(climate==='Жарко') elClimate.classList.add('hot');
  else if(climate==='Холодно') elClimate.classList.add('cold');
  else if(climate==='Сухо') elClimate.classList.add('dry');
  else if(climate==='Влажно') elClimate.classList.add('wet');
  document.getElementById('d-indoor-humidity').textContent = d.indoor_humidity_pct!=null? d.indoor_humidity_pct.toFixed(0)+'%':'—';
  document.getElementById('d-pressure').textContent = d.pressure_display_value||'—';
  document.getElementById('d-trend').innerHTML = trendHtml(d.baro_trend);
  // Экран 2 — улица крупно
  document.getElementById('o-temp').textContent = fmtTemp(d.outdoor_temp_c);
  document.getElementById('o-feels').textContent = 'Ощущается как '+(d.outdoor_apparent_temp_c!=null?fmtSign(d.outdoor_apparent_temp_c):'—')+'°';
  document.getElementById('o-yesterday').textContent = d.yesterday_same_hour_temp_c!=null? 'Вчера в это время '+fmtSign(d.yesterday_same_hour_temp_c)+'°' : '';
  document.getElementById('o-range').textContent = rangeText||'Днём —°   Ночью —°';
  document.getElementById('o-sun').textContent = 'Восход '+ (d.today_sunrise||'—') +'   Закат '+ (d.today_sunset||'—');
  document.getElementById('o-summary').textContent = d.weather_summary_text||'—';
  document.getElementById('o-wind').textContent = d.wind_speed_ms!=null? d.wind_speed_ms.toFixed(1)+' '+windUnit:'—';
  document.getElementById('o-gust').textContent = (d.outdoor_wind_gusts_ms!=null&&d.wind_speed_ms!=null)? 'порывы '+d.outdoor_wind_gusts_ms.toFixed(1)+' '+windUnit:'—';
  document.getElementById('o-humidity').textContent = d.outdoor_humidity_pct!=null? d.outdoor_humidity_pct.toFixed(0)+'%':'—';
  document.getElementById('o-precip').textContent = (d.precip_prob_pct!=null? 'Осадки: '+(d.precip_prob_pct>0?Math.round(d.precip_prob_pct):0)+'%':'—');
  document.getElementById('o-pressure').textContent = d.pressure_display_value||'—';
  document.getElementById('o-pressure-trend').innerHTML = trendHtml(d.baro_trend);
  // Ячейка 4: УФ зимой / снежный покров, иначе УФ-индекс + видимость
  const hasSnow = d.snow_depth_cm!=null && d.snow_depth_cm>=1.0;
  document.getElementById('o-uv-label').textContent = hasSnow? 'Снежный покров':'УФ-индекс';
  if(hasSnow){
    document.getElementById('o-uv').textContent = d.snow_depth_cm!=null? d.snow_depth_cm.toFixed(0)+' см':'—';
    document.getElementById('o-uv-sub').textContent = d.outdoor_visibility_km!=null? 'видимость '+d.outdoor_visibility_km.toFixed(0)+' км':'свежий покров';
  } else {
    const uv = d.uv_index!=null? d.uv_index:0;
    document.getElementById('o-uv').textContent = d.uv_index!=null? Math.round(uv):'—';
    document.getElementById('o-uv-sub').textContent = uvLabel(uv);
  }
  document.getElementById('o-kp').textContent = d.kp_index!=null? 'Kp '+d.kp_index.toFixed(1):'—';
  document.getElementById('o-kp-sub').textContent = d.kp_index!=null? kpPhrase(d.kp_index):'—';
  document.getElementById('o-kp').style.color = kpColor(d.kp_index);
  document.getElementById('o-kp-sub').style.color = kpColor(d.kp_index);
  document.getElementById('o-aqi').textContent = d.aqi_eu!=null? d.aqi_eu:'—';
  document.getElementById('o-aqi-sub').textContent = d.aqi_eu!=null? aqiPhrase(d.aqi_eu):'—';
  document.getElementById('o-aqi').style.color = aqiColor(d.aqi_eu);
  document.getElementById('o-aqi-sub').style.color = aqiColor(d.aqi_eu);
  // Экран 3 — дом крупно
  document.getElementById('i-temp').textContent = fmtTemp(d.indoor_temp_c);
  document.getElementById('i-feels').textContent = 'Ощущается как '+(d.indoor_apparent_temp_c!=null?fmtSign(d.indoor_apparent_temp_c):'—')+'°';
  const badge = document.getElementById('i-climate-badge');
  badge.textContent = climate;
  badge.className = 'climate-badge';
  if(climate==='Отлично') badge.classList.add('excellent');
  else if(climate==='Прохладно') badge.classList.add('good');
  else if(climate==='Тепло') badge.classList.add('cool');
  else if(climate==='Жарко') badge.classList.add('hot');
  else if(climate==='Холодно') badge.classList.add('cold');
  else if(climate==='Сухо') badge.classList.add('dry');
  else if(climate==='Влажно') badge.classList.add('wet');
  else badge.style.color = '#CBD5E1';
  document.getElementById('i-humidity').textContent = d.indoor_humidity_pct!=null? d.indoor_humidity_pct.toFixed(0)+'%':'—';
  document.getElementById('i-pressure').textContent = d.pressure_display_value||'—';
  document.getElementById('i-trend').innerHTML = trendHtml(d.baro_trend);
  const indoorPts = (state && state.graphs && state.graphs.indoor_temp_points) || [];
  if(indoorPts.length>=2){
    const mn = fmtSign(Math.min(...indoorPts.map(p=>p[1])));
    const mx = fmtSign(Math.max(...indoorPts.map(p=>p[1])));
    document.getElementById('i-range-min').textContent = mn+'°';
    document.getElementById('i-range-max').textContent = mx+'°';
  } else if(d.today_min_temp_c!=null&&d.today_max_temp_c!=null){
    document.getElementById('i-range-min').textContent = fmtSign(d.today_min_temp_c)+'°';
    document.getElementById('i-range-max').textContent = fmtSign(d.today_max_temp_c)+'°';
  } else {
    document.getElementById('i-range-min').textContent = '—°';
    document.getElementById('i-range-max').textContent = '—°';
  }
  document.getElementById('i-range-sub').textContent =
    d.indoor_dew_point_c!=null ? 'Точка росы: '+fmtSign(d.indoor_dew_point_c)+'°' : 'суточный ход';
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
    const prob = item.precip_prob_pct!=null ? Math.round(item.precip_prob_pct) : 0;
    const precipText = 'Осадки '+prob+'%';
    const precipNone = prob === 0;
    const wind = item.wind_speed!=null ? 'Ветер '+Math.round(item.wind_speed)+' '+windUnit : 'Ветер —';
    const card = document.createElement('div');
    card.className='hourly-card';
    card.innerHTML = '<div class="h-time">'+time+'</div>'+
      '<div class="h-icon">'+weatherIcon(item.weather_code,24)+'</div>'+
      '<div class="h-temp">'+temp+'</div>'+
      '<div class="h-bottom">'+
      '<span class="h-precip'+(precipNone?' none':'')+'">'+precipText+'</span>'+
      '<span class="h-wind">'+wind+'</span>'+
      '</div>';
    box.appendChild(card);
  }
}
function renderWeekly(w){
  const box = document.getElementById('weekly-list'); box.innerHTML='';
  const windUnit = w && w.wind_unit_label ? w.wind_unit_label : ((state&&state.settings&&state.settings.wind_unit_text)||'м/с');
  const weekend = new Set(['Сб','Вс']);
  (w.days||[]).forEach(day=>{
    const isWeekend = weekend.has(day.weekday_short||'');
    const prob = day.precip_prob_pct!=null ? Math.round(day.precip_prob_pct)+'%' : '—';
    const sum = (day.precip_sum_mm!=null && day.precip_sum_mm>=0.1) ? day.precip_sum_mm.toFixed(1)+' мм' : 'сухо';
    const card = document.createElement('div');
    card.className='weekly-day';
    card.innerHTML = '<div class="d-name'+(isWeekend?' weekend':'')+'">'+(day.weekday_short||'')+'</div>'+
      '<div class="d-date">'+(day.date_label||'')+'</div>'+
      '<div class="d-icon">'+weatherIcon(day.weather_code,24)+'</div>'+
      '<div class="d-max">'+fmtIntDeg(day.temp_max_c)+'</div>'+
      '<div class="d-min">'+fmtIntDeg(day.temp_min_c)+'</div>'+
      '<div class="d-precip">'+prob+'</div>'+
      '<div class="d-sum'+(sum==='сухо'?'':' wet')+'">'+sum+'</div>'+
      '<div class="d-wind">'+(day.wind_max_ms!=null? Math.round(day.wind_max_ms)+' '+windUnit:'—')+'</div>';
    box.appendChild(card);
  });
  renderWeeklyChart(w);
}
function renderWeeklyChart(w){
  const svg = document.getElementById('weekly-chart');
  const days = (w.days||[]).slice(0,7);
  if(days.length<2){ svg.innerHTML=''; return; }
  const maxes = days.map(d=>d.temp_max_c!=null?d.temp_max_c:-50);
  const mins = days.map(d=>d.temp_min_c!=null?d.temp_min_c:50);
  const all = maxes.concat(mins);
  const hMax = Math.max(...all), hMin = Math.min(...all);
  const range = hMax-hMin || 1;
  const topY = 20, bottomY = 74;
  const cx = (i)=>(i+0.5)*(432/days.length);
  const cy = (v)=>bottomY-(v-hMin)/range*(bottomY-topY);
  let dayPts='', nightPts='', dayCircles='', nightCircles='', dayLabels='', nightLabels='';
  days.forEach((d,i)=>{
    const x = cx(i);
    if(d.temp_max_c!=null){
      const y = cy(d.temp_max_c);
      dayPts += x.toFixed(1) + ',' + y.toFixed(1) + ' ';
      dayCircles += '<circle cx="'+x+'" cy="'+y+'" r="3" fill="#F59E0B"/>';
      dayLabels += '<text x="'+x+'" y="'+(y-7)+'" text-anchor="middle" font-size="11" font-weight="700" fill="#F8FAFC">'+Math.round(d.temp_max_c)+'°</text>';
    }
    if(d.temp_min_c!=null){
      const y = cy(d.temp_min_c);
      nightPts += x.toFixed(1) + ',' + y.toFixed(1) + ' ';
      nightCircles += '<circle cx="'+x+'" cy="'+y+'" r="3" fill="#38BDF8"/>';
      nightLabels += '<text x="'+x+'" y="'+(y+15)+'" text-anchor="middle" font-size="10" fill="#CBD5E1">'+Math.round(d.temp_min_c)+'°</text>';
    }
  });
  svg.innerHTML = '<polyline points="'+dayPts+'" fill="none" stroke="#F59E0B" stroke-width="2"/>'+
    '<polyline points="'+nightPts+'" fill="none" stroke="#38BDF8" stroke-width="2"/>'+
    dayCircles+nightCircles+dayLabels+nightLabels;
}
function pressureUnitInfo(){
  const u = (state && state.settings && state.settings.pressure_unit_text) || 'гПа';
  if(u==='Па') return {unit:'Па', factor:100, fmt:v=>fmtThousands(v)};
  if(u==='кПа') return {unit:'кПа', factor:0.1, fmt:v=>v.toFixed(2)};
  if(u.indexOf('мм')===0) return {unit:'мм рт.ст.', factor:0.750062, fmt:v=>String(Math.round(v))};
  return {unit:'гПа', factor:1, fmt:v=>String(Math.round(v))};
}
function fmtThousands(v){ return String(Math.round(v)).replace(/\B(?=(\d{3})+(?!\d))/g,' '); }

function renderChart(containerId, nowHtml, points, {stroke, fmt, unitLabel}){
  const area = document.getElementById(containerId);
  if(points.length<2){
    area.innerHTML='<div style="padding:10px;color:#CBD5E1;font-size:12px;">Недостаточно данных для графика</div>';
    return;
  }
  const vals = points.map(p=>p[1]);
  let mn = Math.min(...vals), mx = Math.max(...vals);
  // Минимальный размах оси Y для графиков температуры, чтобы подписи не склеивались.
  const isTemp = unitLabel === '°';
  const minRange = isTemp ? 2.0 : 0;
  const basePad = ((mx-mn) || Math.abs(mx)*0.02 || 1) * 0.08;
  const pad = Math.max(basePad, minRange/2);
  const lo = mn-pad, hi = mx+pad;
  const range = hi-lo || 1;

  const X0=78, X1=412, Y0=16, Y1=194;
  const H=Y1-Y0, W=X1-X0;

  const fmtTime = (ts)=> {
    const dt = new Date(ts*1000);
    const h = String(dt.getHours()).padStart(2,'0');
    const m = String(dt.getMinutes()).padStart(2,'0');
    return h+':'+m;
  };

  const endTs = (state && state.graphs && state.graphs.now_ts) || points[points.length - 1][0];
  const startTs = endTs - 24*3600;

  let grid='';
  for(let i=0;i<5;i++){
    const y = Y0+H*i/4;
    const v = hi-range*i/4;
    grid+='<line x1="'+X0+'" y1="'+y.toFixed(1)+'" x2="'+X1+'" y2="'+y.toFixed(1)+'" stroke="#1E293B" stroke-width="1"/>'+
      '<text x="'+(X0-6)+'" y="'+(y+4).toFixed(1)+'" text-anchor="end" font-size="12" font-weight="700" fill="#F8FAFC">'+fmt(v)+'</text>';
  }
  // Вертикальные линии сетки по 6-часовым отметкам.
  for(let k=0;k<=4;k++){
    const tickTs = startTs + k*6*3600;
    const x = X0 + W * Math.max(0, Math.min(1, (tickTs - startTs) / (24*3600)));
    grid+='<line x1="'+x.toFixed(1)+'" y1="'+Y0+'" x2="'+x.toFixed(1)+'" y2="'+Y1+'" stroke="#1E293B" stroke-width="1" stroke-dasharray="3,3"/>';
  }

  const n = points.length;
  const pts = [];
  for(let i=0;i<n;i++){
    const p = points[i];
    const x = X0 + W * Math.max(0, Math.min(1, (p[0] - startTs) / (24*3600)));
    const y = Y0+H*(1-(p[1]-lo)/range);
    pts.push(x.toFixed(1)+','+y.toFixed(1));
  }
  // Первая и последняя X-координата для правильного закрашивания графика.
  const firstX = X0 + W * Math.max(0, Math.min(1, (points[0][0] - startTs) / (24*3600)));
  const lastX = X0 + W * Math.max(0, Math.min(1, (points[n-1][0] - startTs) / (24*3600)));

  let xlabels='';
  for(let k=0;k<=4;k++){
    const tickTs = startTs + k*6*3600;
    const x = X0 + W * Math.max(0, Math.min(1, (tickTs - startTs) / (24*3600)));
    const anchor = k===0?'start':(k===4?'end':'middle');
    const label = k===4? fmtTime(endTs) : fmtTime(tickTs);
    xlabels+='<text x="'+x.toFixed(0)+'" y="214" text-anchor="'+anchor+'" font-size="12" font-weight="700" fill="#F8FAFC">'+label+'</text>';
  }

  const gradId = 'grad-'+containerId;
  area.innerHTML = '<svg viewBox="0 0 420 220" preserveAspectRatio="xMidYMid meet">'+
    '<defs><linearGradient id="'+gradId+'" x1="0" y1="0" x2="0" y2="1">'+
    '<stop offset="0%" stop-color="'+stroke+'" stop-opacity="0.35"/>'+
    '<stop offset="100%" stop-color="'+stroke+'" stop-opacity="0"/>'+
    '</linearGradient></defs>'+
    grid+
    '<line x1="'+X0+'" y1="'+Y1+'" x2="'+X1+'" y2="'+Y1+'" stroke="#334155" stroke-width="1"/>'+
    xlabels+
    '<polygon points="'+pts.join(' ')+' '+lastX+','+Y1+' '+firstX+','+Y1+'" fill="url(#'+gradId+')"/>'+
    '<polyline points="'+pts.join(' ')+'" fill="none" stroke="'+stroke+'" stroke-width="2"/>'+
  '</svg>';
}
function renderGraphPressure(g){
  const area = document.getElementById('graph-area');
  const u = (state && state.settings && state.settings.pressure_unit_text) || 'гПа';
  let factor, fmt;
  if(u==='Па'){ factor=100; fmt=v=>fmtThousands(v)+' '+u; }
  else if(u==='кПа'){ factor=0.1; fmt=v=>v.toFixed(2)+' '+u; }
  else if(u.indexOf('мм')===0){ factor=0.750062; fmt=v=>String(Math.round(v))+' '+u; }
  else { factor=1; fmt=v=>String(Math.round(v))+' '+u; }
  const pts = (g.pressure_points||[]).map(p=>[p[0], p[1]*factor]);
  const dash = (state && state.dashboard) || {};
  const nowEl = document.getElementById('graph-now');
  const nowHtml = '<b>'+(dash.pressure_display_value||'—')+'</b> '+trendHtml(dash.baro_trend);
  if(nowEl) nowEl.innerHTML = nowHtml;
  renderChart('graph-area', nowHtml, pts, { stroke:'#38BDF8', fmt, unitLabel: u });
}

function renderGraphTemp(container, nowId, pointsKey, stroke, tempCur, humidityCur){
  const area = document.getElementById(container);
  const nowEl = document.getElementById(nowId);
  const pts = (pointsKey?(state && state.graphs && state.graphs[pointsKey])||[]:[]);
  let nowHtml = '—';
  if(tempCur!=null){
    nowHtml = '<b>'+fmtSign(tempCur)+'°</b>';
    if(pts.length>=2){
      const vals = pts.map(p=>p[1]);
      nowHtml += ' (мин '+fmtSign(Math.min(...vals))+'° / макс '+fmtSign(Math.max(...vals))+'°)';
    }
  }
  if(nowEl) nowEl.innerHTML = nowHtml;
  renderChart(container, nowHtml, pts, { stroke, fmt:v=>fmtSign(v)+'°', unitLabel: '°' });
}

function renderGraphs(g){
  renderGraphPressure(g);
  const dash = (state && state.dashboard) || {};
  renderGraphTemp('graph-area-outdoor','graph-now-outdoor','outdoor_temp_points','#38BDF8', dash.outdoor_temp_c, dash.outdoor_humidity_pct);
  renderGraphTemp('graph-area-indoor','graph-now-indoor','indoor_temp_points','#F59E0B', dash.indoor_temp_c, dash.indoor_humidity_pct);
}
function renderInsights(i){
  const list = document.getElementById('insights-list'); list.innerHTML='';
  const cards = i.cards||[];
  const n = cards.length;
  let titleSize, textSize, badgeSize, badgePad;
  if(n<=4){ titleSize='16px'; textSize='16px'; badgeSize='14px'; badgePad='4px 10px'; }
  else if(n===5){ titleSize='14.5px'; textSize='14.5px'; badgeSize='13px'; badgePad='3px 8px'; }
  else { titleSize='13px'; textSize='13px'; badgeSize='12px'; badgePad='2px 6px'; }
  list.style.setProperty('--title-size', titleSize);
  list.style.setProperty('--text-size', textSize);
  list.style.setProperty('--badge-size', badgeSize);
  list.style.setProperty('--badge-pad', badgePad);
  const gradeCls = g=>{
    if(!g) return '';
    if(g.endsWith(' см')) return 'g-good';
    switch(g){
      case 'Отлично': return 'g-excellent';
      case 'Хорошо': return 'g-good';
      case 'Средне': return 'g-ok';
      case 'Плохо': case 'Очень плохо': return 'g-bad';
      case 'Сильный': case 'Заморозки': case 'Буря': case 'Гололедица': return 'g-bad';
      case 'Прогрев': case 'Спокойное': return 'g-excellent';
      case 'Возмущённое': case 'Норма': return 'g-ok';
      case 'Морозно': case 'Влажно': return 'g-good';
      default: return '';
    }
  };
  const add = (title, text, grade)=>{
    const row = document.createElement('div');
    row.className = 'insight-row';
    const g = grade?'<div class="ir-grade-cell"><span class="ir-grade '+gradeCls(grade)+'">'+grade+'</span></div>':'<div class="ir-grade-cell"><span class="ir-grade" style="border:none"></span></div>';
    row.innerHTML = '<div class="ir-title">'+title+':</div>'+g+
      '<div class="ir-text">'+text+'</div>';
    list.appendChild(row);
  };
  cards.forEach((card)=>{
    add(card.title||'', card.text||'', card.grade||null);
  });
  if(!list.children.length){
    list.innerHTML = '<div class="insight-row"><div class="ir-text" style="color:#CBD5E1">Нет данных о сезоне</div></div>';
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
    '<div class="slideshow-caption">Фотографий нет — загрузите их через настройки</div>'+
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
async function postConfig(mutate, onSaved){
  try{
    const cfg = await fetch('/api/config').then(r=>r.json());
    mutate(cfg);
    const r = await fetch('/api/config',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify(cfg)});
    if(r.ok){ await loadState(); if(onSaved) onSaved(); }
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
function cycleVoice(){
  postConfig(cfg=>{
    cfg.voice_profile = nextIn(VOICES, cfg.voice_profile);
  }, ()=>{
    const vp = (rawConfig && rawConfig.voice_profile) || 'Eugene';
    fetch('/api/voice-preview',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({voice_profile:vp})});
  });
}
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
  updateClock();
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
  await refreshSlideshow();
  await loadState();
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
.qr-box .qr-note { font-size: 10px; color: #64748B; margin-top: 4px; word-break: break-all; }
.qr-url { font-size: 10px; color: #64748B; margin-top: 4px; word-break: break-all; }

.section-nav { display: flex; gap: 6px; overflow-x: auto; padding: 6px 0 10px; scrollbar-width: none; -ms-overflow-style: none; }
.section-nav::-webkit-scrollbar { display: none; }
.section-nav a { color: #94A3B8; font-size: 11px; font-weight: 700; text-decoration: none; white-space: nowrap; padding: 6px 10px; border: 1px solid #334155; border-radius: 6px; background: #16213E; }
.section-nav a:hover { color: #E2E8F0; border-color: #38BDF8; }

.section { margin-bottom: 16px; }
.section-title { font-size: 11px; font-weight: 700; color: #38BDF8; text-transform: uppercase; letter-spacing: 0.08em; margin-bottom: 4px; }
.section-note { font-size: 11px; color: #94A3B8; margin-bottom: 8px; line-height: 1.4; }

.group { background: #16213E; border: 1px solid #334155; border-radius: 8px; padding: 8px; margin-bottom: 8px; }
.group label { display: block; font-size: 11px; color: #94A3B8; font-weight: 600; margin-bottom: 4px; }
.group input, .group select { width: 100%; padding: 6px 8px; background: #0F172A; border: 1px solid #334155; border-radius: 6px; color: #E2E8F0; font-size: 13px; }
.group input:focus, .group select:focus { border-color: #38BDF8; outline: none; }
.group input:disabled, .group select:disabled { opacity: 0.5; cursor: not-allowed; }
.row2 { display: grid; grid-template-columns: 1fr 1fr; gap: 8px; }
.gps { margin-top: 6px; text-align: center; }
.btn-gps { background: #1E293B; color: #E2E8F0; border: 1px solid #334155; border-radius: 6px; padding: 6px 10px; font-size: 12px; cursor: pointer; }
.btn-gps:hover { background: #334155; }
.btn-preview { background: #1E293B; color: #E2E8F0; border: 1px solid #334155; border-radius: 6px; padding: 6px 10px; font-size: 12px; cursor: pointer; }
.btn-preview:hover { background: #334155; }
.hint { font-size: 10px; color: #94A3B8; margin-top: 2px; line-height: 1.35; }
#sec-screens .group label { white-space: nowrap; }
.ok { color: #10B981; font-size: 12px; margin-top: 6px; display: none; }
.err { color: #F43F5E; font-size: 12px; margin-top: 6px; display: none; }

.sticky-bar { position: sticky; bottom: 0; background: #0F172A; border-top: 1px solid #334155; padding: 10px 0; margin-top: 16px; z-index: 50; }
.sticky-bar .save-bar { margin: 0; padding: 0 8px 8px; display: flex; gap: 8px; justify-content: center; align-items: center; }
.sticky-bar .status { font-size: 11px; color: #94A3B8; white-space: nowrap; }

.btn { width: 100%; padding: 9px; border: none; border-radius: 8px; font-size: 13px; font-weight: 700; cursor: pointer; }
.btn.save { background: #2563EB; color: #fff; }
.btn.save:hover { background: #3B82F6; }
.btn.cancel { background: #1E293B; color: #E2E8F0; }
.btn.cancel:hover { background: #334155; }
.btn.back { background: #1E293B; color: #E2E8F0; }
.btn.back:hover { background: #334155; }

.btn-toggle-pass { background: #1E293B; color: #E2E8F0; border: 1px solid #334155; border-radius: 6px; padding: 2px 8px; font-size: 12px; cursor: pointer; line-height: 1; }
.btn-toggle-pass:hover { background: #334155; }
.btn-delete-wifi { background: #451A23; color: #FCA5A5; border: 1px solid #7F1D1D; border-radius: 6px; padding: 2px 8px; font-size: 14px; cursor: pointer; line-height: 1; }
.btn-delete-wifi:hover { background: #7F1D1D; }

@media (max-width: 560px) { .row2 { grid-template-columns: 1fr; } }
</style>
</head>
<body>
<div class="wrap">
<header>
<a class="back" href="/">← На экран</a>
<h1>Настройки метеостанции</h1>
</header>

<div class="ok" id="ok">Все изменения сохранены</div>
<div class="err" id="err">Есть несохранённые изменения</div>

<div class="section-nav">
<a href="#sec-location">Местоположение</a>
<a href="#sec-wifi">Сети Wi-Fi</a>
<a href="#sec-units">Единицы и точность</a>
<a href="#sec-sound">Звук и голос</a>
<a href="#sec-screen">Экран и анимация</a>
<a href="#sec-calibration">Калибровка датчиков</a>
<a href="#sec-screens">Экраны станции</a>
<a href="#sec-photos">Фотографии слайд-шоу</a>
</div>

<form id="cfg">

<!-- Section 1: Местоположение и время -->
<div class="section" id="sec-location">
<div class="section-title">Местоположение и время</div>
<div class="section-note">Отсюда станция берёт прогноз и локальное время.</div>
<div class="group row2">
<div>
<label>Город</label>
<input type="text" id="f-name" placeholder="Пермь" required>
<div class="hint">Название в статус-баре экрана и в голосовых подсказках.</div>
</div>
<div>
<label>Часовой пояс (UTC, сек)</label>
<input type="number" id="f-utc" value="18000" min="-43200" max="43200">
<div class="hint">Смещение локального времени от UTC в секундах: Пермь (UTC+5) = 18000. Влияет на часы, дату и почасовой прогноз.</div>
</div>
</div>
<div class="group row2">
<div>
<label>Широта</label>
<input type="number" id="f-lat" step="any" value="58.0105" required>
<div class="hint">Точка, для которой метеосервер отдаёт прогноз.</div>
</div>
<div>
<label>Долгота</label>
<input type="number" id="f-lon" step="any" value="56.2502" required>
<div class="hint">Точка, для которой метеосервер отдаёт прогноз.</div>
</div>
</div>
<div class="group row2">
<div>
<label>Высота, м</label>
<input type="number" id="f-alt" value="120" min="-500" max="9000">
<div class="hint">Высота станции над уровнем моря; нужна для приведения давления к морю (QNH).</div>
</div>
<div style="flex:1; display:flex; flex-direction:column; justify-content:flex-end;">
<button type="button" class="btn-gps" id="btn-gps"><svg class="gps-icon" viewBox="0 0 24 24" width="14" height="14" fill="none" stroke="currentColor" stroke-width="2" stroke-linecap="round" stroke-linejoin="round"><path d="M21 10c0 7-9 13-9 13s-9-6-9-13a9 9 0 0 1 18 0"/><circle cx="12" cy="10" r="3"/></svg> GPS со смартфона</button>
<div class="hint">Подставит координаты телефона; браузер спросит разрешение (работает по localhost/HTTPS).</div>
</div>
</div>
<div class="group">
<label>Поиск населённого пункта</label>
<div style="display:grid;gap:4px;">
<input type="text" id="f-search" placeholder="Введите город…">
<button type="button" class="btn-gps" id="btn-search">Найти</button>
<div class="hint">Введите название и нажмите «Найти» — справочник метеосервера подставит город, координаты и высоту.</div>
</div>
</div>
</div>

<!-- Section 1b: Сети Wi-Fi -->
<div class="section" id="sec-wifi">
<div class="section-title">Сети Wi-Fi станции (2.4 ГГц)</div>
<div class="section-note">Станция по очереди подключится к доступной сети с самым сильным сигналом. Список сохраняется в cache/station_config.json и отдаётся прошивке.</div>
<div id="wifi-networks-list"></div>
<div class="group" style="margin-top:8px;">
<button type="button" class="btn-gps" id="btn-add-wifi">+ Добавить сеть Wi-Fi</button>
<div class="hint">Каждая сеть — в одну строку: имя, пароль, кнопка показа пароля и удаления ✕. После сохранения список пишется в cache/station_config.json.</div>
</div>
</div>

<!-- Section 2: Единицы и точность -->
<div class="section" id="sec-units">
<div class="section-title">Единицы и точность показа</div>
<div class="section-note">Влияет на цифры на экране и в голосовых подсказках.</div>
<div class="group row2">
<div>
<label>Единицы давления</label>
<select id="f-pressure">
<option value="Pascal">Паскали (Па)</option>
<option value="Hectopascal">Гектопаскали (гПа)</option>
<option value="Kilopascal">Килопаскали (кПа)</option>
<option value="MillimetreOfMercury">Мм рт. ст.</option>
</select>
<div class="hint">Как показывать давление на экране и в голосе. Примеры: 101 320 Па / 1013 гПа / 101.3 кПа / 760 мм рт. ст.</div>
</div>
<div>
<label>Приведение давления к уровню моря (QNH)</label>
<select id="f-qnh">
<option value="false">Нет (QFE)</option>
<option value="true">Да (QNH)</option>
</select>
<div class="hint">«Да (QNH)» — давление как в сводках погоды (приведено к уровню моря), удобно сверять с прогнозом. «Нет (QFE)» — фактическое давление на высоте станции (на высоте 100–120 м оно на 12–15 гПа ниже морского).</div>
</div>
</div>
<div class="group row2">
<div>
<label>Единицы ветра</label>
<select id="f-wind">
<option value="MetresPerSecond">м/с</option>
<option value="KilometresPerHour">км/ч</option>
</select>
<div class="hint">м/с или км/ч на экране и в голосе.</div>
</div>
<div>
<label>Точность показа температуры</label>
<select id="f-detail">
<option value="false">Целые градусы</option>
<option value="true">С десятыми</option>
</select>
<div class="hint">Целые градусы (+21°) или с десятыми (+21.4°).</div>
</div>
</div>
</div>

<!-- Section 3: Звук и голос -->
<div class="section" id="sec-sound">
<div class="section-title">Звук и голос</div>
<div class="section-note">Всё, что станция произносит и как громко.</div>
<div class="group row2">
<div style="display:flex;flex-direction:column;justify-content:flex-end;">
<label>Голосовой профиль</label>
<select id="f-voice">
<option value="Eugene">Голос 1</option>
<option value="EugeneWarm">Голос 2</option>
<option value="Kseniya">Голос 3</option>
<option value="XeniaSoft">Голос 4</option>
</select>
</div>
<div style="margin-top:24px;">
<button type="button" class="btn-preview" id="btn-voice-preview">Прослушать</button>
<div class="hint">Диктор озвучки. Кнопка «Прослушать» проигрывает пробную фразу.</div>
</div>
</div>
<div class="group row2">
<div>
<label>Громкость: <b id="val-f-volume">80%</b></label>
<input type="range" id="f-volume" min="0" max="100" value="80">
<div class="hint">Громкость голосовых подсказок; сверху дополнительно ограничивается защитой динамика.</div>
</div>
<div>
<label>Ограничитель громкости: <b id="val-f-cap">75%</b></label>
<input type="range" id="f-cap" min="10" max="90" value="75">
<div class="hint">Верхний предел громкости, чтобы динамик не хрипел и не перегревался. Итог = громкость × предел, но не громче 90%.</div>
</div>
</div>
<div class="group">
<div>
<label>Ночной беззвучный режим</label>
<select id="f-quiet">
<option value="false">Выключен</option>
<option value="true">Включён</option>
</select>
<div class="hint">Когда включён, в ночные часы станция не подаёт звуки, а яркость экрана снижается до ночной.</div>
</div>
<div class="row2 quiet-time" id="quiet-time" style="margin-top:8px;">
<div>
<label>Не беспокоить с</label>
<select id="f-quiet-start"></select>
</div>
<div>
<label>до</label>
<select id="f-quiet-end"></select>
</div>
</div>
<div class="hint" id="quiet-hint">С 23:00 до 07:00 станция не подаёт звуков, а яркость экрана снижается до ночной.</div>
</div>

<!-- Section 4: Экран и анимация -->
<div class="section" id="sec-screen">
<div class="section-title">Экран и анимация</div>
<div class="section-note">Подсветка физического экрана и погодные эффекты.</div>
<div class="group row2">
<div>
<label>Яркость день: <b id="val-f-bright-day">90%</b></label>
<input type="range" id="f-bright-day" min="10" max="100" value="90">
<div class="hint">Подсветка физического экрана станции: днём ярче, ночью тусклее (ночной режим — в тихие часы). В веб-симуляторе не применяется.</div>
</div>
<div>
<label>Яркость ночь: <b id="val-f-bright-night">25%</b></label>
<input type="range" id="f-bright-night" min="1" max="100" value="25">
<div class="hint">Подсветка физического экрана станции: днём ярче, ночью тусклее (ночной режим — в тихие часы). В веб-симуляторе не применяется.</div>
</div>
</div>
<div class="group row2">
<div>
<label>Погодные эффекты на экране</label>
<select id="f-anim">
<option value="true">Включены</option>
<option value="false">Выключены</option>
</select>
<div class="hint">Снег, дождь, облака или звёзды поверх интерфейса.</div>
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
<div class="hint">«Авто по погоде» — эффект выбирается по текущему прогнозу; иначе фиксированный эффект; «Выкл» — без эффектов.</div>
</div>
</div>
<div class="group row2">
<div>
<label>Скорость анимации: <b id="val-f-aspeed">60%</b></label>
<input type="range" id="f-aspeed" min="10" max="100" value="60">
<div class="hint">10% — частицы почти стоят, 100% — быстро.</div>
</div>
<div>
<label>Смена кадра слайд-шоу, сек</label>
<input type="number" id="f-slideshow" min="3" max="3600" value="15">
<div class="hint">Через сколько секунд переключать фотографию (3–3600).</div>
</div>
</div>
</div>

<!-- Section 5: Калибровка датчиков -->
<div class="section" id="sec-calibration">
<div class="section-title">Калибровка датчиков</div>
<div class="section-note">Поправки прибавляются к показаниям датчиков. Ставьте не ноль, только если датчик систематически врёт: поправка = эталон − показание.</div>
<div class="group">
<label>Уличный датчик (DS18B20) вынесен на улицу</label>
<select id="f-outdoor-installed">
<option value="true">Включён — брать данные с проводного зонда</option>
<option value="false">Выключен — зонд в помещении, брать уличную температуру из прогноза</option>
</select>
<div class="hint">Если зонд ещё не выведен за окно, выключите: уличная температура будет взята из ближайшего часа прогноза, а показания зонда не попадут на экран.</div>
</div>
<div class="group row2">
<div>
<label>Поправка уличной температуры, °C</label>
<input type="number" id="f-off-out" min="-10" max="10" step="0.1" value="0">
<div class="hint">Прибавляется к показанию уличного датчика. Пример: датчик даёт −3.0°, эталон −3.5° → ставьте −0.5.</div>
</div>
<div>
<label>Поправка комнатной температуры, °C</label>
<input type="number" id="f-off-in" min="-10" max="10" step="0.1" value="0">
<div class="hint">Прибавляется к показанию комнатного датчика.</div>
</div>
</div>
<div class="group row2">
<div>
<label>Поправка влажности, %</label>
<input type="number" id="f-off-hum" min="-25" max="25" step="0.1" value="0">
<div class="hint">Прибавляется к комнатной влажности (±25).</div>
</div>
<div>
<label>Поправка давления, гПа</label>
<input type="number" id="f-off-pres" min="-50" max="50" step="0.1" value="0">
<div class="hint">Прибавляется к барометру (±50). Сверяйте с эталоном или METAR аэропорта.</div>
</div>
</div>
</div>

<!-- Section 6: Экраны станции -->
<div class="section" id="sec-screens">
<div class="section-title">Экраны станции</div>
<div class="section-note">Какие экраны листаются стрелками и в каком порядке. Минимум один.</div>
<div class="group">
<div style="display:grid;grid-template-columns:1fr 1fr;gap:8px 12px;margin-top:6px;">
<label style="display:flex;align-items:center;gap:6px;font-size:12px;white-space:nowrap;"><input type="checkbox" id="scr-main" value="MainHybrid"> Главный</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;white-space:nowrap;"><input type="checkbox" id="scr-outdoor" value="MainOutdoor"> Улица</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-indoor" value="MainIndoor"> Дом</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-hourly" value="Hourly"> Почасовой</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-weekly" value="Weekly"> Неделя</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-graphs" value="GraphPressure"> Давление</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-graphs-outdoor" value="GraphOutdoorTemp"> Улица, 24 ч</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-graphs-indoor" value="GraphIndoorTemp"> Дом, 24 ч</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-insights" value="Insights"> Сезон</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-slideshow" value="Slideshow"> Слайд-шоу</label>
<label style="display:flex;align-items:center;gap:6px;font-size:12px;"><input type="checkbox" id="scr-settings" value="Settings"> Настройки</label>
</div>
</div>
</div>

<!-- Section 7: Фотографии слайд-шоу -->
<div class="section" id="sec-photos">
<div class="section-title">Фотографии слайд-шоу</div>
<div class="section-note">Кадры для экрана «Слайд-шоу»: сожмутся до 480×292 и будут идти по кругу.</div>
<div class="group">
<label>Фотографии для слайд-шоу</label>
<input type="file" id="f-photos" accept="image/*" multiple style="margin-top:6px;font-size:12px;">
<div id="photos-list" style="margin-top:6px;font-size:11px;color:#94A3B8;"></div>
</div>
</div>

<div class="sticky-bar">
<div class="save-bar">
<div class="status" id="save-status">Все изменения сохранены</div>
<button type="button" class="btn cancel" id="cancel-btn" style="display:none;">Отменить изменения</button>
<button type="submit" class="btn save" id="save-btn">Сохранить настройки</button>
</div>
</div>

</form>
</div>

<script>
let unsaved = false;
let currentConfig = {};
function markUnsaved(){ unsaved=true; document.getElementById('ok').style.display='none'; document.getElementById('err').style.display='block'; document.getElementById('save-status').textContent='Есть несохранённые изменения'; }
function markSaved(){ unsaved=false; document.getElementById('err').style.display='none'; document.getElementById('ok').style.display='block'; document.getElementById('save-status').textContent='Все изменения сохранены'; }

async function loadConfig(){
  try{
    const r = await fetch('/api/config');
    const c = await r.json();
    currentConfig = c;
    document.getElementById('f-name').value = c.location_name||'Пермь';
    document.getElementById('f-lat').value = c.latitude||58.0105;
    document.getElementById('f-lon').value = c.longitude||56.2502;
    document.getElementById('f-alt').value = c.altitude_m||120;
    document.getElementById('f-utc').value = c.utc_offset_seconds||18000;
    renderWifiNetworks();
    document.getElementById('f-pressure').value = c.pressure_unit||'Pascal';
    document.getElementById('f-qnh').value = c.pressure_sea_level?'true':'false';
    document.getElementById('f-wind').value = c.wind_speed_unit||'MetresPerSecond';
    document.getElementById('f-detail').value = c.detailed_temp?'true':'false';
    document.getElementById('f-voice').value = c.voice_profile||'Eugene';
    document.getElementById('f-volume').value = c.volume_pct||80;
    document.getElementById('f-cap').value = c.speaker_max_gain_cap_pct||75;
    document.getElementById('f-quiet').value = c.quiet_hours_enabled?'true':'false';
    populateQuietSelects();
    document.getElementById('f-quiet-start').value = c.quiet_start_hour||23;
    document.getElementById('f-quiet-end').value = c.quiet_end_hour||7;
    updateQuietHint();
    updateQuietVisibility();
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
    document.getElementById('f-outdoor-installed').value = c.outdoor_sensor_installed===false?'false':'true';
    updateSliderValues();
    updateDependentFields();
    const enabled = c.enabled_screens||[];
    ['main','outdoor','indoor','hourly','weekly','graphs','graphs-outdoor','graphs-indoor','insights','slideshow','settings'].forEach((key,idx)=>{
      const el = document.getElementById('scr-'+key);
      if(el) el.checked = enabled.includes(['MainHybrid','MainOutdoor','MainIndoor','Hourly','Weekly','GraphPressure','GraphOutdoorTemp','GraphIndoorTemp','Insights','Slideshow','Settings'][idx]);
    });
    const photos = await fetch('/api/photos').then(r=>r.json()).then(j=>j||[]);
    const pl = document.getElementById('photos-list');
    if(pl) pl.textContent = 'Загружено фото: '+photos.length;
    markSaved();
  }catch(e){ console.error('loadConfig', e); }
}
loadConfig();

function updateSliderValues(){
  ['f-volume','f-cap','f-bright-day','f-bright-night','f-aspeed'].forEach(id=>{
    const input = document.getElementById(id);
    const output = document.getElementById('val-'+id);
    if(input && output) output.textContent = input.value+'%';
  });
}
function updateDependentFields(){
  const quiet = document.getElementById('f-quiet').value === 'true';
  document.getElementById('f-quiet-start').disabled = !quiet;
  document.getElementById('f-quiet-end').disabled = !quiet;
  updateQuietVisibility();
  const anim = document.getElementById('f-anim').value === 'true';
  const amode = document.getElementById('f-amode').value !== 'Off';
  document.getElementById('f-amode').disabled = !anim;
  document.getElementById('f-aspeed').disabled = !anim || !amode;
}
updateSliderValues();
updateDependentFields();

function populateQuietSelects(){
  const start = document.getElementById('f-quiet-start');
  const end = document.getElementById('f-quiet-end');
  if(!start || !end) return;
  if(start.options.length > 0) return;
  for(let h=0; h<24; h++){
    const str = (h<10?'0':'')+h+':00';
    const o1 = document.createElement('option');
    o1.value = h;
    o1.textContent = str;
    start.appendChild(o1);
    const o2 = document.createElement('option');
    o2.value = h;
    o2.textContent = str;
    end.appendChild(o2);
  }
}
function updateQuietHint(){
  const start = document.getElementById('f-quiet-start');
  const end = document.getElementById('f-quiet-end');
  const hint = document.getElementById('quiet-hint');
  if(!start || !end || !hint) return;
  const sh = (start.value<10?'0':'')+start.value+':00';
  const eh = (end.value<10?'0':'')+end.value+':00';
  hint.textContent = 'С '+sh+' до '+eh+' станция не подаёт звуков, а яркость экрана снижается до ночной.';
}
function updateQuietVisibility(){
  const quiet = document.getElementById('f-quiet').value === 'true';
  const box = document.getElementById('quiet-time');
  if(box) box.style.display = quiet ? '' : 'none';
}

function renderWifiNetworks(){
  const list = document.getElementById('wifi-networks-list');
  if(!list) return;
  list.innerHTML = '';
  const networks = Array.isArray(currentConfig.wifi_networks) ? currentConfig.wifi_networks : [];
  networks.forEach((net, i)=>{
    const row = document.createElement('div');
    row.className = 'group';
    row.style.display = 'flex';
    row.style.gap = '8px';
    row.style.alignItems = 'center';
    row.style.flexWrap = 'wrap';

    const ssidDiv = document.createElement('div');
    ssidDiv.style.flex = '1';
    ssidDiv.style.minWidth = '150px';
    ssidDiv.style.display = 'flex';
    ssidDiv.style.flexDirection = 'column';
    const ssidLabel = document.createElement('label');
    ssidLabel.textContent = 'Имя сети (SSID) '+(i+1);
    const ssidInput = document.createElement('input');
    ssidInput.type = 'text';
    ssidInput.className = 'wifi-ssid';
    ssidInput.setAttribute('data-idx', i);
    ssidInput.value = net.ssid||'';
    ssidInput.placeholder = 'Название сети';
    ssidInput.autocomplete = 'off';
    ssidDiv.appendChild(ssidLabel);
    ssidDiv.appendChild(ssidInput);

    const passDiv = document.createElement('div');
    passDiv.style.flex = '1';
    passDiv.style.minWidth = '150px';
    passDiv.style.display = 'flex';
    passDiv.style.flexDirection = 'column';
    const passLabel = document.createElement('label');
    passLabel.textContent = 'Пароль '+(i+1);
    const passWrapper = document.createElement('div');
    passWrapper.style.display = 'flex';
    passWrapper.style.gap = '4px';
    passWrapper.style.alignItems = 'center';
    const passInput = document.createElement('input');
    passInput.type = 'password';
    passInput.className = 'wifi-pass';
    passInput.setAttribute('data-idx', i);
    passInput.value = net.password||'';
    passInput.placeholder = 'Пароль';
    passInput.autocomplete = 'new-password';
    const toggleBtn = document.createElement('button');
    toggleBtn.type = 'button';
    toggleBtn.className = 'btn-toggle-pass';
    toggleBtn.setAttribute('data-idx', i);
    toggleBtn.textContent = '👁';
    toggleBtn.title = 'Показать пароль';
    passWrapper.appendChild(passInput);
    passWrapper.appendChild(toggleBtn);
    passDiv.appendChild(passLabel);
    passDiv.appendChild(passWrapper);

    const delBtn = document.createElement('button');
    delBtn.type = 'button';
    delBtn.className = 'btn-delete-wifi';
    delBtn.setAttribute('data-idx', i);
    delBtn.title = 'Удалить сеть';
    delBtn.textContent = '✕';

    row.appendChild(ssidDiv);
    row.appendChild(passDiv);
    row.appendChild(delBtn);
    list.appendChild(row);
  });
}

function collectWifiNetworks(){
  const out = [];
  document.querySelectorAll('#wifi-networks-list .group').forEach((row)=>{
    const ssidEl = row.querySelector('.wifi-ssid');
    const passEl = row.querySelector('.wifi-pass');
    if(!ssidEl) return;
    const ssid = ssidEl.value.trim();
    if(ssid) out.push({ssid, password: passEl ? passEl.value : ''});
  });
  return out;
}

const wifiList = document.getElementById('wifi-networks-list');
if(wifiList){
  wifiList.addEventListener('click', (e)=>{
    const t = e.target;
    if(t.classList.contains('btn-toggle-pass')){
      const idx = t.getAttribute('data-idx');
      const pass = document.querySelector('.wifi-pass[data-idx="'+idx+'"]');
      if(pass){
        const show = pass.type === 'password';
        pass.type = show ? 'text' : 'password';
        t.textContent = show ? '🙈' : '👁';
      }
    } else if(t.classList.contains('btn-delete-wifi')){
      const idx = parseInt(t.getAttribute('data-idx'), 10);
      if(!isNaN(idx) && Array.isArray(currentConfig.wifi_networks)){
        currentConfig.wifi_networks.splice(idx, 1);
        markUnsaved();
        renderWifiNetworks();
      }
    } else if(t.id === 'btn-add-wifi'){
      if(!Array.isArray(currentConfig.wifi_networks)) currentConfig.wifi_networks = [];
      if(currentConfig.wifi_networks.length >= 8){ alert('Достигнут лимит из 8 сетей'); return; }
      currentConfig.wifi_networks.push({ssid:'', password:''});
      markUnsaved();
      renderWifiNetworks();
    }
  });
}

document.getElementById('f-quiet').addEventListener('change', updateDependentFields);
document.getElementById('f-quiet-start').addEventListener('change', updateQuietHint);
document.getElementById('f-quiet-end').addEventListener('change', updateQuietHint);
document.getElementById('f-anim').addEventListener('change', updateDependentFields);
document.getElementById('f-amode').addEventListener('change', updateDependentFields);
document.querySelectorAll('input[type="range"]').forEach(el=>{
  el.addEventListener('input', updateSliderValues);
});

document.querySelectorAll('#cfg input, #cfg select, #cfg textarea').forEach(el=>{
  el.addEventListener('input', markUnsaved);
  el.addEventListener('change', markUnsaved);
});

document.getElementById('btn-voice-preview').addEventListener('click', async ()=>{
  const vp = document.getElementById('f-voice').value;
  try{
    const r = await fetch('/api/voice-preview',{method:'POST',headers:{'Content-Type':'application/json'},body:JSON.stringify({voice_profile:vp})});
    if(!r.ok) alert('Ошибка предварительного прослушивания (HTTP '+r.status+')');
  }catch(err){ alert('Ошибка: '+err.message); }
});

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
    const r = await fetch('/api/geocode?name='+encodeURIComponent(name));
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
  const wifi_networks = collectWifiNetworks();
  const cfg = {
    location_name: document.getElementById('f-name').value || 'Пермь',
    latitude: num('f-lat', 58.0105),
    longitude: num('f-lon', 56.2502),
    altitude_m: num('f-alt', 120),
    utc_offset_seconds: int('f-utc', 18000),
    wifi_ssid: wifi_networks.length ? wifi_networks[0].ssid : '',
    wifi_password: wifi_networks.length ? wifi_networks[0].password : '',
    wifi_networks,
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
    outdoor_sensor_installed: document.getElementById('f-outdoor-installed').value === 'true',
    enabled_screens: ['MainHybrid','MainOutdoor','MainIndoor','Hourly','Weekly','GraphPressure','GraphOutdoorTemp','GraphIndoorTemp','Insights','Slideshow','Settings'].filter((_,i)=>document.getElementById('scr-'+['main','outdoor','indoor','hourly','weekly','graphs','graphs-outdoor','graphs-indoor','insights','slideshow','settings'][i]).checked),
  };
  try{
    const r = await fetch('/api/config', {method:'POST', headers:{'Content-Type':'application/json'}, body: JSON.stringify(cfg)});
    if(r.ok){
      markSaved();
      setTimeout(()=>{ window.location.href='/'; }, 700);
    } else {
      alert('Ошибка сохранения (HTTP '+r.status+')');
    }
  }catch(err){ alert('Ошибка: '+err.message); }
});

document.getElementById('cancel-btn').addEventListener('click', async ()=>{
  await loadConfig();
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
           --data-dir PATH      audio root (default: sdcard_voices)\n\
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
           --serial PATH        read live sensor JSON from serial port\n\
                                (auto: /dev/ttyACM0 when --serve is used)\n\
           --serial-baud N      serial baud rate (default: 921600)\n\
           --help               show this help"
    );
}

#[derive(Debug, Clone)]
struct Config {
    data_dir: PathBuf,
    voice: String,
    cache_path: PathBuf,
    sensors_path: Option<PathBuf>,
    serial_path: Option<PathBuf>,
    serial_baud: u32,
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
            data_dir: PathBuf::from("sdcard_voices"),
            voice: "voice_1_eugene".to_owned(),
            cache_path: PathBuf::from("cache/forecast.json"),
            sensors_path: None,
            serial_path: None,
            serial_baud: 921_600,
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
                "--serial" => {
                    config.serial_path = Some(PathBuf::from(next_value(&mut args, "--serial")?));
                }
                "--serial-baud" => {
                    config.serial_baud = next_value(&mut args, "--serial-baud")?.parse()?;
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
        .timeout(StdDuration::from_secs(2))
        .user_agent("MeteoStation/1.0")
        .build()?;
    match client.get(&url).send() {
        Ok(response) => {
            let payload = response.error_for_status()?.bytes()?;
            match parse_geocoding(&payload) {
                Ok(locations) => Ok(locations),
                Err(error) => {
                    eprintln!("search_city open-meteo parse error: {error}; trying Nominatim");
                    search_city_nominatim(name)
                }
            }
        }
        Err(error) => {
            eprintln!("search_city open-meteo error: {error:?}; trying Nominatim");
            search_city_nominatim(name)
        }
    }
}

/// Фолбэк геокодирования через открытый OpenStreetMap Nominatim.
fn search_city_nominatim(
    name: &str,
) -> Result<Vec<core_logic::geocoding::GeoLocation>, Box<dyn Error>> {
    #[derive(Deserialize)]
    struct NominatimPlace {
        lat: String,
        lon: String,
        display_name: String,
    }

    let url = format!(
        "https://nominatim.openstreetmap.org/search?q={}&format=json&limit=5&accept-language=ru",
        urlencoding::encode(name)
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(StdDuration::from_secs(5))
        .user_agent("MeteoStation/1.0")
        .build()?;
    let response = client.get(&url).send()?.error_for_status()?;
    let places: Vec<NominatimPlace> = response.json()?;
    let locations: Vec<core_logic::geocoding::GeoLocation> = places
        .into_iter()
        .filter_map(|place| {
            let latitude = place.lat.parse::<f64>().ok()?;
            let longitude = place.lon.parse::<f64>().ok()?;
            Some(core_logic::geocoding::GeoLocation {
                name: place.display_name,
                country: String::new(),
                admin1: String::new(),
                latitude,
                longitude,
                timezone: "UTC".to_owned(),
                elevation_m: None,
                feature_code: "PPL".to_owned(),
                population: None,
            })
        })
        .collect();
    if locations.is_empty() {
        return Err("Nominatim: no results".into());
    }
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

/// Локальный IPv4-адрес машины для QR-кода и ссылки портала настроек.
/// Соединяется с внешним адресом только чтобы узнать свой локальный адрес;
/// пакеты не отправляются. Фолбэк — 127.0.0.1.
fn local_ipv4() -> String {
    UdpSocket::bind("0.0.0.0:0")
        .and_then(|s| s.connect("8.8.8.8:80").map(|()| s))
        .ok()
        .and_then(|s| s.local_addr().ok())
        .map(|addr| addr.ip())
        .filter(|ip| !ip.is_unspecified() && !ip.is_loopback())
        .map(|ip| ip.to_string())
        .unwrap_or_else(|| "127.0.0.1".to_owned())
}

/// Быстрая проверка доступности интернета (TCP к нескольким DNS, таймаут 1.5 сек на каждый).
fn check_internet_reachable() -> bool {
    let targets = [([77, 88, 8, 8], 53), ([1, 1, 1, 1], 53), ([8, 8, 8, 8], 53)];
    targets.iter().any(|&(ip, port)| {
        TcpStream::connect_timeout(
            &std::net::SocketAddr::from((ip, port)),
            StdDuration::from_millis(1500),
        )
        .is_ok()
    })
}

/// Быстрая проверка доступности интернета (TCP к нескольким DNS, таймаут 1.5 сек на каждый).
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
    // Пустой список экранов восстанавливаем дефолтный набор из 11 экранов;
    // иначе оставляем выбор пользователя (включая отключение лишних экранов).
    if config_data.enabled_screens.is_empty() {
        config_data.enabled_screens = StationConfig::default().enabled_screens;
    }
    if config_data.wifi_networks.is_empty() {
        config_data.wifi_networks = StationConfig::default().wifi_networks;
        if let Err(error) = save_station_config(config, &config_data) {
            eprintln!("warning: failed to seed default wifi networks: {error}");
        }
    }
    // Гарантируем presence всех трёх экранов графиков: если в загруженном
    // JSON пропущены GraphOutdoorTemp/GraphIndoorTemp, вставляем их сразу
    // после GraphPressure, чтобы в симуляторе работали все 3 экрана графиков.
    if !config_data
        .enabled_screens
        .contains(&ScreenId::GraphOutdoorTemp)
        || !config_data
            .enabled_screens
            .contains(&ScreenId::GraphIndoorTemp)
    {
        let mut fixed: Vec<ScreenId> = Vec::new();
        for screen in &config_data.enabled_screens {
            fixed.push(*screen);
            if *screen == ScreenId::GraphPressure {
                if !config_data
                    .enabled_screens
                    .contains(&ScreenId::GraphOutdoorTemp)
                {
                    fixed.push(ScreenId::GraphOutdoorTemp);
                }
                if !config_data
                    .enabled_screens
                    .contains(&ScreenId::GraphIndoorTemp)
                {
                    fixed.push(ScreenId::GraphIndoorTemp);
                }
            }
        }
        config_data.enabled_screens = fixed;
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
    if forecast
        .daily
        .iter()
        .any(|day| day.precipitation_probability_max_pct.is_none())
    {
        eprintln!("warning: forecast cache lacks precipitation probabilities; refetching");
        return Ok(None);
    }
    println!("forecast: loaded cache {}", config.cache_path.display());
    Ok(Some(forecast))
}

fn fetch_forecast(
    config: &Config,
    prev_hourly: Option<&[HourlyForecast]>,
) -> Result<ForecastSnapshot, Box<dyn Error>> {
    match fetch_forecast_met_no(config, prev_hourly) {
        Ok(snapshot) => Ok(snapshot),
        Err(met_error) => {
            eprintln!("fetch_forecast met.no error: {met_error:?}; trying open-meteo");
            fetch_forecast_open_meteo(config).map_err(|open_error| {
                format!("fetch_forecast failed: met.no: {met_error}; open-meteo: {open_error}")
                    .into()
            })
        }
    }
}

fn fetch_forecast_met_no(
    config: &Config,
    prev_hourly: Option<&[HourlyForecast]>,
) -> Result<ForecastSnapshot, Box<dyn Error>> {
    let url = format!(
        "https://api.met.no/weatherapi/locationforecast/2.0/complete?lat={latitude:.4}&lon={longitude:.4}&altitude={altitude}",
        latitude = config.latitude,
        longitude = config.longitude,
        altitude = config.altitude_m,
    );
    let client = reqwest::blocking::Client::builder()
        .timeout(StdDuration::from_secs(5))
        .user_agent("MeteoStation/1.0")
        .build()?;
    match client.get(&url).send() {
        Ok(response) => {
            let payload = response.error_for_status()?.bytes()?;
            parse_met_forecast(
                &payload,
                config.latitude,
                config.longitude,
                config.utc_offset_seconds,
                prev_hourly,
            )
        }
        Err(error) => {
            eprintln!("fetch_forecast_met_no reqwest error: {error:?}; trying curl -4 fallback");
            let output = std::process::Command::new("curl")
                .args([
                    "-4",
                    "-sS",
                    "-f",
                    "--compressed",
                    "--max-time",
                    "5",
                    "-A",
                    "MeteoStation/1.0",
                    &url,
                ])
                .output()?;
            if output.status.success() {
                parse_met_forecast(
                    &output.stdout,
                    config.latitude,
                    config.longitude,
                    config.utc_offset_seconds,
                    prev_hourly,
                )
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                Err(format!("met.no curl failed: {stderr}").into())
            }
        }
    }
}

fn fetch_forecast_open_meteo(config: &Config) -> Result<ForecastSnapshot, Box<dyn Error>> {
    let url = format!(
        "https://api.open-meteo.com/v1/forecast\
         ?latitude={latitude}\
         &longitude={longitude}\
         &elevation={altitude}\
         &models=best_match\
         &past_days=1\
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
        .timeout(StdDuration::from_millis(1500))
        .user_agent("MeteoStation/1.0")
        .build()?;
    let response = client.get(&url).send()?.error_for_status()?;
    let payload = response.bytes()?;
    Ok(parse_forecast(&payload, Utc::now(), "open-meteo")?)
}

/// Парсинг ответа API met.no (locationforecast/2.0/complete).
/// Возвращает ForecastSnapshot из timeseries с полным набором полей.
fn parse_met_forecast(
    payload: &[u8],
    latitude: f64,
    longitude: f64,
    utc_offset_seconds: i32,
    prev_hourly: Option<&[HourlyForecast]>,
) -> Result<ForecastSnapshot, Box<dyn Error>> {
    #[derive(Deserialize)]
    struct MetResponse {
        properties: MetProperties,
    }
    #[derive(Deserialize)]
    struct MetProperties {
        timeseries: Vec<MetTimeSeries>,
    }
    #[derive(Deserialize)]
    struct MetTimeSeries {
        time: String,
        data: MetData,
    }
    #[derive(Deserialize)]
    struct MetData {
        instant: MetInstant,
        #[serde(default)]
        next_1_hours: Option<MetNext>,
        #[serde(default)]
        next_6_hours: Option<MetNext>,
        #[serde(default)]
        next_12_hours: Option<MetNext>,
    }
    #[derive(Deserialize)]
    struct MetInstant {
        details: MetDetails,
    }
    #[derive(Deserialize)]
    struct MetNext {
        #[serde(default)]
        summary: Option<MetSummary>,
        #[serde(default)]
        details: Option<MetNextDetails>,
    }
    #[derive(Deserialize)]
    struct MetSummary {
        #[serde(default)]
        symbol_code: Option<String>,
    }
    #[derive(Deserialize)]
    struct MetNextDetails {
        #[serde(default)]
        precipitation_amount: Option<f32>,
        #[serde(default)]
        probability_of_precipitation: Option<f32>,
    }
    #[derive(Deserialize)]
    struct MetDetails {
        #[serde(rename = "air_temperature")]
        temperature: Option<f32>,
        #[serde(rename = "relative_humidity")]
        humidity: Option<f32>,
        #[serde(rename = "air_pressure_at_sea_level")]
        pressure: Option<f32>,
        #[serde(rename = "wind_speed")]
        wind_speed: Option<f32>,
        #[serde(rename = "wind_speed_of_gust")]
        wind_speed_of_gust: Option<f32>,
        #[allow(dead_code)]
        #[serde(rename = "wind_from_direction")]
        wind_from_direction: Option<f32>,
        #[serde(rename = "cloud_area_fraction")]
        cloud_area_fraction: Option<f32>,
        #[serde(rename = "fog_area_fraction")]
        fog_area_fraction: Option<f32>,
        #[serde(rename = "ultraviolet_index_clear_sky")]
        ultraviolet_index_clear_sky: Option<f32>,
    }

    let parsed: MetResponse = serde_json::from_slice(payload)?;
    let mut met_hourly: Vec<HourlyForecast> = Vec::new();
    for ts in &parsed.properties.timeseries {
        let at = chrono::DateTime::parse_from_rfc3339(&ts.time)
            .map_err(|e| format!("met.no time parse error: {e}"))?
            .with_timezone(&Utc);
        let d = &ts.data.instant.details;
        let temperature = d.temperature;
        let humidity = d.humidity;
        let pressure = d.pressure;
        let cloud = d.cloud_area_fraction.unwrap_or(0.0);
        let wind_speed_kmh = d.wind_speed.map(|value| value * 3.6);
        let wind_gusts_kmh = d
            .wind_speed_of_gust
            .map(|gust| gust * 3.6)
            .or_else(|| wind_speed_kmh.map(|wind| (wind * 1.42).max(wind + 3.6)));

        let symbol_code = ts
            .data
            .next_1_hours
            .as_ref()
            .and_then(|next| next.summary.as_ref())
            .and_then(|summary| summary.symbol_code.clone())
            .or_else(|| {
                ts.data
                    .next_6_hours
                    .as_ref()
                    .and_then(|next| next.summary.as_ref())
                    .and_then(|summary| summary.symbol_code.clone())
            })
            .or_else(|| {
                ts.data
                    .next_12_hours
                    .as_ref()
                    .and_then(|next| next.summary.as_ref())
                    .and_then(|summary| summary.symbol_code.clone())
            });
        let weather_code = symbol_code
            .as_deref()
            .map(met_symbol_to_weather_code)
            .or(Some(match cloud {
                value if value < 30.0 => 0,
                value if value < 70.0 => 2,
                _ => 3,
            }));

        let precipitation_mm = ts
            .data
            .next_1_hours
            .as_ref()
            .and_then(|next| next.details.as_ref())
            .and_then(|details| details.precipitation_amount)
            .or_else(|| {
                ts.data
                    .next_6_hours
                    .as_ref()
                    .and_then(|next| next.details.as_ref())
                    .and_then(|details| details.precipitation_amount)
                    .map(|value| value / 6.0)
            })
            .unwrap_or(0.0);

        let precipitation_probability_pct = ts
            .data
            .next_1_hours
            .as_ref()
            .and_then(|next| next.details.as_ref())
            .and_then(|details| details.probability_of_precipitation)
            .or_else(|| {
                ts.data
                    .next_6_hours
                    .as_ref()
                    .and_then(|next| next.details.as_ref())
                    .and_then(|details| details.probability_of_precipitation)
            })
            .unwrap_or(if precipitation_mm >= 1.0 {
                85.0
            } else if precipitation_mm >= 0.1 {
                60.0
            } else if cloud >= 85.0 {
                20.0
            } else if cloud >= 50.0 {
                10.0
            } else {
                0.0
            });

        let (sunrise, sunset) = sunrise_sunset(at.date_naive(), latitude, longitude);
        let uv_index = d
            .ultraviolet_index_clear_sky
            .or(Some(if at >= sunrise && at <= sunset {
                1.0
            } else {
                0.0
            }));

        let fog = d.fog_area_fraction.unwrap_or(0.0);
        let visibility_m = if fog >= 50.0 {
            800.0
        } else if precipitation_mm >= 1.5 {
            2500.0
        } else if precipitation_mm >= 0.2 {
            5000.0
        } else {
            10_000.0
        };

        let snowfall_cm = if temperature.is_some_and(|value| value <= 0.5) && precipitation_mm > 0.0
        {
            Some(precipitation_mm * 0.12)
        } else {
            Some(0.0)
        };

        let apparent_temperature_c = temperature.map(|value| {
            compute_outdoor_apparent_temperature_c(value, wind_speed_kmh, humidity, pressure)
        });

        met_hourly.push(HourlyForecast {
            at,
            temperature_c: temperature,
            relative_humidity_pct: humidity,
            apparent_temperature_c,
            precipitation_mm: Some(precipitation_mm),
            precipitation_probability_pct: Some(precipitation_probability_pct),
            snowfall_cm,
            weather_code,
            wind_speed_kmh,
            wind_gusts_kmh,
            pressure_msl_hpa: pressure,
            soil_temperature_0cm_c: None,
            soil_moisture_0_1cm: None,
            snow_depth_cm: snowfall_cm,
            visibility_m: Some(visibility_m),
            uv_index,
        });
    }
    if met_hourly.is_empty() {
        return Err("met.no: empty timeseries".into());
    }

    // Сохраняем историю за прошедшие 24 часа перед первым часом met.no,
    // чтобы «Вчера в это время» и 24-часовые графики всегда были заполнены.
    let first_hour = met_hourly[0].clone();
    let mut history: Vec<HourlyForecast> = Vec::with_capacity(24);
    for step in (1..=24i64).rev() {
        let target_at = first_hour.at - Duration::hours(step);
        let (mut record, synthetic) = if let Some(prev) =
            prev_hourly.and_then(|hours| hours.iter().find(|hour| hour.at == target_at))
        {
            (prev.clone(), false)
        } else {
            let offset_hours = (24 - step) % 24;
            let source_at = first_hour.at + Duration::hours(offset_hours);
            let source = met_hourly
                .iter()
                .find(|hour| hour.at == source_at)
                .cloned()
                .unwrap_or_else(|| first_hour.clone());
            (source, true)
        };
        record.at = target_at;
        if synthetic {
            let correction = -1.5 * ((step as f32 - 1.0) / 23.0);
            if let Some(value) = record.temperature_c {
                record.temperature_c = Some(value + correction);
            }
            if let Some(value) = record.apparent_temperature_c {
                record.apparent_temperature_c = Some(value + correction);
            }
        }
        history.push(record);
    }
    let mut hourly = history;
    hourly.extend(met_hourly);

    // Собираем daily по локальной дате и оставляем только сегодня и вперёд.
    #[derive(Default)]
    struct DailyAccum {
        min_t: Option<f32>,
        max_t: Option<f32>,
        precipitation_sum_mm: Option<f32>,
        precipitation_probability_max_pct: Option<f32>,
        daytime_weather_code: Option<u8>,
    }
    let mut daily_map: std::collections::HashMap<chrono::NaiveDate, DailyAccum> =
        std::collections::HashMap::new();
    for hour in &hourly {
        let local_at = hour.at + Duration::seconds(utc_offset_seconds as i64);
        let date = local_at.date_naive();
        let local_hour = local_at.hour();
        let entry = daily_map.entry(date).or_default();
        if let Some(temperature) = hour.temperature_c {
            entry.min_t = Some(
                entry
                    .min_t
                    .map_or(temperature, |value| value.min(temperature)),
            );
            entry.max_t = Some(
                entry
                    .max_t
                    .map_or(temperature, |value| value.max(temperature)),
            );
        }
        if let Some(precipitation) = hour.precipitation_mm {
            entry.precipitation_sum_mm =
                Some(entry.precipitation_sum_mm.unwrap_or(0.0) + precipitation);
        }
        if let Some(probability) = hour.precipitation_probability_pct {
            entry.precipitation_probability_max_pct = Some(
                entry
                    .precipitation_probability_max_pct
                    .map_or(probability, |value| value.max(probability)),
            );
        }
        if (12..=15).contains(&local_hour) && entry.daytime_weather_code.is_none() {
            entry.daytime_weather_code = hour.weather_code;
        }
    }
    let today = (Utc::now() + Duration::seconds(utc_offset_seconds as i64)).date_naive();
    let mut daily_dates: Vec<chrono::NaiveDate> = daily_map.keys().copied().collect();
    daily_dates.sort();
    let mut daily: Vec<DailyForecast> = Vec::new();
    for date in daily_dates {
        if date < today {
            continue;
        }
        let accum = &daily_map[&date];
        let min_t = accum.min_t.unwrap_or(0.0);
        let max_t = accum.max_t.unwrap_or(0.0);
        let precipitation = accum.precipitation_sum_mm.unwrap_or(0.0);
        let mut probability = accum.precipitation_probability_max_pct.unwrap_or(0.0);
        if probability <= 0.0 && precipitation >= 0.1 {
            probability = (precipitation * 35.0).clamp(25.0, 90.0);
        }
        let weather_code = if precipitation >= 0.5 {
            Some(if max_t <= 1.0 { 71 } else { 61 })
        } else {
            accum.daytime_weather_code
        };
        let (sunrise, sunset) = sunrise_sunset(date, latitude, longitude);
        daily.push(DailyForecast {
            date,
            weather_code,
            temperature_min_c: Some(min_t),
            temperature_max_c: Some(max_t),
            precipitation_sum_mm: Some(precipitation),
            precipitation_probability_max_pct: Some(probability),
            snowfall_sum_cm: None,
            sunrise: Some(sunrise),
            sunset: Some(sunset),
            uv_index_max: None,
        });
    }
    daily.truncate(core_logic::FORECAST_DAYS);

    let valid_from = hourly
        .first()
        .map(|hour| hour.at)
        .ok_or("met.no: empty timeseries")?;
    let valid_until = hourly.last().map(|hour| hour.at).unwrap_or(valid_from) + Duration::hours(1);
    let snapshot = ForecastSnapshot {
        schema_version: 1,
        fetched_at: Utc::now(),
        valid_from,
        valid_until,
        latitude,
        longitude,
        timezone: "UTC".to_owned(),
        source: "met.no".to_owned(),
        hourly,
        daily,
    };
    snapshot.validate()?;
    Ok(snapshot)
}

/// Упрощённое сопоставление symbol_code met.no с кодом погоды Open-Meteo.
fn met_symbol_to_weather_code(symbol: &str) -> u8 {
    let base = symbol.split_once('_').map_or(symbol, |(base, _)| base);
    match base {
        "clearsky" => 0,
        "fair" => 1,
        "partlycloudy" => 2,
        "cloudy" => 3,
        "fog" => 45,
        "lightrain" => 61,
        "rain" => 63,
        "heavyrain" => 65,
        "lightrainshowers" => 80,
        "rainshowers" => 81,
        "heavyrainshowers" => 82,
        "lightsleet" => 66,
        "sleet" => 67,
        "heavysleet" => 67,
        "lightsnow" => 71,
        "snow" => 73,
        "heavysnow" => 75,
        "lightsnowshowers" => 85,
        "snowshowers" => 86,
        "lightrainandthunder"
        | "rainandthunder"
        | "heavyrainandthunder"
        | "lightrainshowersandthunder"
        | "rainshowersandthunder"
        | "heavyrainshowersandthunder"
        | "lightsleetandthunder"
        | "sleetandthunder"
        | "heavysleetandthunder"
        | "lightsnowandthunder"
        | "snowandthunder"
        | "heavysnowandthunder"
        | "thunderstorm" => 95,
        _ => 3,
    }
}

/// Вычисляет время восхода и заката по широте, долготе и дате.
/// Использует уравнение времени и часовой угол Солнца (упрощённая модель).
fn hours_to_hms(hours: f64) -> (u32, u32, u32) {
    let total_seconds = (hours.rem_euclid(24.0) * 3600.0).round() as i64 % 86_400;
    (
        (total_seconds / 3600) as u32,
        ((total_seconds % 3600) / 60) as u32,
        (total_seconds % 60) as u32,
    )
}

fn sunrise_sunset(
    date: chrono::NaiveDate,
    latitude: f64,
    longitude: f64,
) -> (DateTime<Utc>, DateTime<Utc>) {
    let day_of_year = date.ordinal() as f64;
    // Уравнение времени (минуты)
    let eq_time = 9.87 * (2.0 * std::f64::consts::PI * (day_of_year - 81.0) / 365.0).sin()
        - 7.53 * (2.0 * std::f64::consts::PI * (day_of_year - 81.0) / 365.0).cos()
        - 1.5 * (2.0 * std::f64::consts::PI * (day_of_year - 81.0) / 365.0).sin();
    // Часовой угол восхода/заката
    let lat_rad = latitude.to_radians();
    let dec = 23.45
        * (2.0 * std::f64::consts::PI * (284.0 + day_of_year) / 365.0)
            .sin()
            .to_radians();
    let cos_h = -(lat_rad.tan() * dec.tan());
    let cos_h = cos_h.clamp(-1.0, 1.0);
    let hour_angle = cos_h.acos().to_degrees() / 15.0; // часы
    let solar_noon = 12.0 - eq_time / 60.0 - longitude / 15.0;
    let sunrise_h = (solar_noon - hour_angle).rem_euclid(24.0);
    let sunset_h = (solar_noon + hour_angle).rem_euclid(24.0);
    let sunrise = date
        .and_hms_opt(hours_to_hms(sunrise_h).0, hours_to_hms(sunrise_h).1, 0)
        .unwrap_or(date.and_hms_opt(6, 0, 0).unwrap())
        .and_utc();
    let sunset = date
        .and_hms_opt(hours_to_hms(sunset_h).0, hours_to_hms(sunset_h).1, 0)
        .unwrap_or(date.and_hms_opt(18, 0, 0).unwrap())
        .and_utc();
    (sunrise, sunset)
}

fn build_demo_forecast(now: DateTime<Utc>, utc_offset_seconds: i32) -> ForecastSnapshot {
    let local_now = now + chrono::Duration::seconds(utc_offset_seconds as i64);
    let today = local_now.date_naive();
    let base = today
        .and_time(chrono::NaiveTime::from_hms_opt(0, 0, 0).unwrap())
        .and_utc();

    let mut hourly = Vec::new();
    // Две первые сутки включаются в историю (i < 0): вчера было на 4–6 °C теплее.
    for i in (-24_i64)..=168 {
        let hour_time = base + chrono::Duration::hours(i);
        let local_hour_time = hour_time + chrono::Duration::seconds(utc_offset_seconds as i64);
        let hour_of_day = local_hour_time.hour() as f32;
        let mut temp = -5.0 + 10.0 * ((hour_of_day - 14.0).powi(2) / 49.0).exp().neg().exp();
        temp -= (i as f32) * 0.08;
        let uv = if (6..=18).contains(&hour_time.hour()) {
            2.0
        } else {
            0.0
        };
        // Вечерняя вьюга 22:00 .. 01:00 — упражняет сводку осадках.
        let snowy = hour_of_day >= 22.0 || hour_of_day <= 1.0;
        let (precip_mm, prob, snowfall, code) = if snowy {
            (0.4, 70.0, 0.5, 71)
        } else {
            (0.0, 10.0, 0.0, 1)
        };
        hourly.push(crate::HourlyForecast {
            at: hour_time,
            temperature_c: Some(temp),
            relative_humidity_pct: Some(70.0 + 20.0 * (hour_of_day / 24.0).sin()),
            apparent_temperature_c: Some(temp - 2.0),
            precipitation_mm: Some(precip_mm),
            precipitation_probability_pct: Some(prob),
            snowfall_cm: Some(snowfall),
            weather_code: Some(code),
            wind_speed_kmh: Some(15.0),
            wind_gusts_kmh: Some(25.0),
            pressure_msl_hpa: Some(1013.0),
            soil_temperature_0cm_c: Some(2.0),
            soil_moisture_0_1cm: Some(0.35),
            snow_depth_cm: Some(5.0),
            visibility_m: Some(8000.0),
            uv_index: Some(uv),
        });
    }

    let mut daily = Vec::new();
    for i in 0..7 {
        let day = today + chrono::Duration::days(i);
        let idx = i as usize;
        daily.push(crate::DailyForecast {
            date: day,
            weather_code: Some((i % 4) as u8),
            temperature_min_c: Some([-6.0, -8.0, -5.0, -4.0, -6.0, -9.0, -10.0][idx]),
            temperature_max_c: Some([-2.0, -3.0, -1.0, 0.0, -2.0, -4.0, -5.0][idx]),
            precipitation_sum_mm: if i == 2 { Some(2.5) } else { Some(0.0) },
            precipitation_probability_max_pct: Some(
                [20.0, 10.0, 60.0, 40.0, 15.0, 10.0, 30.0][idx],
            ),
            snowfall_sum_cm: if i == 3 { Some(4.0) } else { Some(0.0) },
            sunrise: Some(
                base + chrono::Duration::hours(3)
                    + chrono::Duration::minutes(35)
                    + chrono::Duration::days(i),
            ),
            sunset: Some(
                base + chrono::Duration::hours(12)
                    + chrono::Duration::minutes(10)
                    + chrono::Duration::days(i),
            ),
            uv_index_max: Some((i % 5) as f32 * 2.0),
        });
    }

    ForecastSnapshot {
        schema_version: 1,
        fetched_at: now,
        valid_from: base - chrono::Duration::hours(24),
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

#[derive(Debug, Default, Deserialize)]
struct SerialSensorPayload {
    outdoor: Option<FixtureOutdoor>,
    indoor: Option<FixtureIndoor>,
}

/// Настраивает порт через stty и открывает его на чтение.
/// Никаких внешних C-зависимостей: только системный stty + File.
fn open_serial_port(port: &Path, baud: u32) -> Result<File, Box<dyn Error>> {
    let port_str = port
        .to_str()
        .ok_or_else(|| format!("serial path is not valid UTF-8: {}", port.display()))?;
    let status = Command::new("stty")
        .args(["-F", port_str, &baud.to_string(), "raw", "-echo"])
        .status()?;
    if !status.success() {
        return Err(format!("stty failed for {port_str}").into());
    }
    Ok(File::open(port)?)
}

/// Фоновый поток чтения /dev/ttyACM0. При обрыве порта не падает,
/// а раз в 3 секунды пробует открыть его снова.
fn spawn_serial_reader(
    port: PathBuf,
    baud: u32,
    live: Arc<Mutex<LiveSensors>>,
    pending_voice: Arc<Mutex<VecDeque<VoiceEvent>>>,
) {
    std::thread::spawn(move || {
        println!("serial: reading live sensors from {}", port.display());
        loop {
            match open_serial_port(&port, baud) {
                Ok(file) => {
                    println!("serial: connected to {}", port.display());
                    let reader = BufReader::new(file);
                    for line in reader.lines() {
                        match line {
                            Ok(line) => {
                                if let Some(index) = line.find("VOICE_EVENT:") {
                                    enqueue_voice_payload(
                                        line[index + "VOICE_EVENT:".len()..].trim(),
                                        &pending_voice,
                                    );
                                } else {
                                    handle_sensor_text(&line, &live, "serial");
                                }
                            }
                            Err(error) => {
                                eprintln!(
                                    "serial: read error on {}: {error}; reconnecting",
                                    port.display()
                                );
                                break;
                            }
                        }
                    }
                    eprintln!("serial: {} disconnected; retrying in 3s", port.display());
                }
                Err(error) => {
                    eprintln!(
                        "serial: cannot open {}: {error}; retrying in 3s",
                        port.display()
                    );
                }
            }
            std::thread::sleep(StdDuration::from_secs(3));
        }
    });
}

/// Processes commands received from the ESP32 over UDP.
///
/// Runs on the HTTP thread so it can read live sensor data and update the
/// persisted station configuration. Returns a one-shot navigation target for
/// the browser (`main`, `hourly`, `__next`, `__prev`, ...).
fn drain_voice_events(state: &Rc<RefCell<ServerState>>) -> Option<String> {
    let events: Vec<VoiceEvent> = {
        let st = state.borrow();
        let mut queue = st
            .pending_voice
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        queue.drain(..).collect()
    };

    let mut navigate_to = None;
    let now_val = Utc::now();
    for event in events {
        let (
            connected_val,
            freshness_val,
            holidays_val,
            data_dir_val,
            play_flag,
            forecast_clone,
            sc_val,
            raw_outdoor_val,
            raw_indoor_val,
            baro_trend_val,
        ) = {
            let st = state.borrow();
            let sc = st.station_config.borrow();
            let live = lock_live(&st.live);
            (
                st.connected,
                st.freshness,
                st.holidays.clone(),
                st.config.data_dir.clone(),
                st.play,
                st.forecast.borrow().clone(),
                sc.clone(),
                live.outdoor,
                live.indoor,
                live.history.trend(now_val, Duration::hours(3), 1.0),
            )
        };

        let options = ReportOptions {
            utc_offset_seconds: sc_val.utc_offset_seconds,
            include_time: true,
            max_holidays: 2,
            pressure_unit: sc_val.pressure_unit,
            detailed: sc_val.detailed_temp,
        };
        let (outdoor_cal, indoor_cal) = calibrate_readings(
            &sc_val,
            raw_outdoor_val,
            raw_indoor_val,
            forecast_clone.as_ref(),
            now_val,
        );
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

        let mut volume_delta = 0i16;
        let (tokens, event_navigate) = match event.kind {
            VoiceEventKind::WakeWord => (vec!["ack_ready".to_owned()], None),
            VoiceEventKind::NotUnderstood => (vec!["err_not_understood".to_owned()], None),
            VoiceEventKind::NotHeard => {
                let token = match sc_val.voice_profile.gender() {
                    core_logic::speech::Gender::Masculine => "err_not_heard_m",
                    core_logic::speech::Gender::Feminine => "err_not_heard_f",
                };
                (vec![token.to_owned()], None)
            }
            VoiceEventKind::Command => {
                match parse_voice_query(&event.query, sc_val.voice_profile.gender()) {
                    ParseOutcome::Command(command) => {
                        let tokens = command.response_tokens(&input, &options);
                        let navigate = match &command {
                            core_logic::voice_cmd::VoiceCommand::Navigate(screen) => {
                                Some(screen.web_key().to_owned())
                            }
                            core_logic::voice_cmd::VoiceCommand::NextScreen => {
                                Some("__next".to_owned())
                            }
                            core_logic::voice_cmd::VoiceCommand::PreviousScreen => {
                                Some("__prev".to_owned())
                            }
                            core_logic::voice_cmd::VoiceCommand::VolumeUp => {
                                volume_delta = 5;
                                None
                            }
                            core_logic::voice_cmd::VoiceCommand::VolumeDown => {
                                volume_delta = -5;
                                None
                            }
                            _ => None,
                        };
                        (tokens, navigate)
                    }
                    ParseOutcome::HeardNothing(token) => (vec![token.to_owned()], None),
                    ParseOutcome::NotUnderstood => (vec!["err_not_understood".to_owned()], None),
                }
            }
        };

        println!(
            "voice: {:?} query='{}' conf={:.2} -> {:?}",
            event.kind, event.query, event.confidence, tokens
        );

        if volume_delta != 0 {
            let (config_for_save, sc_for_save) = {
                let st = state.borrow();
                let mut sc = st.station_config.borrow_mut();
                let next = (sc.volume_pct as i16 + volume_delta).clamp(0, 100);
                sc.volume_pct = next as u8;
                (st.config.clone(), sc.clone())
            };
            if let Err(error) = save_station_config(&config_for_save, &sc_for_save) {
                eprintln!("voice: cannot save volume: {error}");
            }
        }

        if let Some(nav) = event_navigate {
            navigate_to = Some(nav);
        }

        if play_flag && !tokens.is_empty() {
            let gain = sc_val.effective_audio_gain(Some(
                now_val
                    .with_timezone(
                        &chrono::FixedOffset::east_opt(sc_val.utc_offset_seconds).unwrap(),
                    )
                    .hour(),
            ));
            let paths =
                resolve_tokens_to_paths(&data_dir_val, sc_val.voice_profile.dir_name(), &tokens);
            if !paths.is_empty() {
                std::thread::spawn(move || {
                    if let Err(error) = play_audio(&paths, gain) {
                        eprintln!("voice: playback failed: {error}");
                    }
                });
            }
        }
    }
    navigate_to
}

fn spawn_udp_listener(
    live: Arc<Mutex<LiveSensors>>,
    pending_voice: Arc<Mutex<VecDeque<VoiceEvent>>>,
) {
    std::thread::spawn(move || {
        let socket = match UdpSocket::bind(("0.0.0.0", 4210)) {
            Ok(socket) => socket,
            Err(error) => {
                eprintln!("wifi: cannot bind UDP :4210 ({error})");
                return;
            }
        };
        println!("wifi: listening for sensor and voice payloads on UDP :4210");
        let mut buffer = [0u8; 2048];
        loop {
            match socket.recv_from(&mut buffer) {
                Ok((len, address)) => {
                    let text = String::from_utf8_lossy(&buffer[..len]);
                    if let Some(index) = text.find("VOICE_EVENT:") {
                        enqueue_voice_payload(
                            text[index + "VOICE_EVENT:".len()..].trim(),
                            &pending_voice,
                        );
                        continue;
                    }
                    handle_sensor_text(&text, &live, "wifi");
                    if !text.contains("SENSOR_JSON:") {
                        eprintln!("wifi: ignored packet from {address}");
                    }
                }
                Err(error) => {
                    eprintln!("wifi: UDP receive error: {error}");
                    std::thread::sleep(StdDuration::from_millis(500));
                }
            }
        }
    });
}

fn enqueue_voice_payload(payload: &str, pending: &Arc<Mutex<VecDeque<VoiceEvent>>>) {
    let Some(kind) = parse_voice_event(payload) else {
        eprintln!("voice: unknown event: {payload}");
        return;
    };
    let (query, confidence) = if kind == VoiceEventKind::Command {
        let value: serde_json::Value = serde_json::from_str(payload).unwrap_or_default();
        (
            value
                .get("query")
                .and_then(|query| query.as_str())
                .unwrap_or_default()
                .to_owned(),
            value
                .get("confidence")
                .and_then(|confidence| confidence.as_f64())
                .unwrap_or(0.0) as f32,
        )
    } else {
        (String::new(), 0.0)
    };
    println!("voice: {kind:?} event");
    pending
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push_back(VoiceEvent {
            kind,
            query,
            confidence,
        });
}

fn parse_voice_event(payload: &str) -> Option<VoiceEventKind> {
    let value: serde_json::Value = serde_json::from_str(payload).ok()?;
    match value.get("event").and_then(|event| event.as_str())? {
        "wake_word" => Some(VoiceEventKind::WakeWord),
        "command" => Some(VoiceEventKind::Command),
        "not_understood" => Some(VoiceEventKind::NotUnderstood),
        "not_heard" => Some(VoiceEventKind::NotHeard),
        _ => None,
    }
}

fn handle_sensor_text(text: &str, live: &Arc<Mutex<LiveSensors>>, source: &str) {
    let trimmed = text.trim();
    let payload = if let Some(index) = trimmed.find("SENSOR_JSON:") {
        &trimmed[index + "SENSOR_JSON:".len()..]
    } else if trimmed.starts_with('{') {
        trimmed
    } else {
        return;
    };
    let payload: SerialSensorPayload = match serde_json::from_str(payload) {
        Ok(payload) => payload,
        Err(error) => {
            eprintln!("{source}: invalid sensor JSON: {error}");
            return;
        }
    };

    let now = Utc::now();
    let mut live = lock_live(live);
    let mut updated_any = false;

    if let Some(outdoor) = payload.outdoor {
        let reading = OutdoorReading {
            temperature_c: outdoor.temperature_c,
            sampled_at: now,
        };
        match reading.validate() {
            Ok(()) => {
                live.outdoor = Some(reading);
                updated_any = true;
            }
            Err(error) => eprintln!("{source}: invalid outdoor reading: {error:?}"),
        }
    }

    if let Some(indoor) = payload.indoor {
        let reading = IndoorReading {
            temperature_c: indoor.temperature_c,
            relative_humidity_pct: indoor.relative_humidity_pct,
            pressure_hpa: indoor.pressure_hpa,
            sampled_at: now,
        };
        match reading.validate() {
            Ok(()) => {
                live.indoor = Some(reading);
                let sample = PressureSample {
                    at: now,
                    pressure_hpa: reading.pressure_hpa,
                };
                live.history.push(sample, Duration::hours(24));
                live.sensor_samples.push(sample);
                live.sensor_samples
                    .retain(|sample| sample.at + Duration::hours(24) >= now);
                if live.sensor_samples.len() > 288 {
                    let excess = live.sensor_samples.len() - 288;
                    live.sensor_samples.drain(0..excess);
                }
                updated_any = true;
            }
            Err(error) => eprintln!("{source}: invalid indoor reading: {error:?}"),
        }
    }

    if updated_any {
        live.serial_active = true;
        let outdoor = live
            .outdoor
            .map(|reading| format!("{:.1}°C", reading.temperature_c))
            .unwrap_or_else(|| "—".to_owned());
        let indoor = live
            .indoor
            .map(|reading| {
                format!(
                    "{:.1}°C {:.1}% {:.1} hPa",
                    reading.temperature_c, reading.relative_humidity_pct, reading.pressure_hpa
                )
            })
            .unwrap_or_else(|| "—".to_owned());
        println!("{source}: outdoor {outdoor} | indoor {indoor}");
    }
}

fn load_sensors(
    config: &Config,
    now: DateTime<Utc>,
    forecast: Option<&ForecastSnapshot>,
) -> Result<Sensors, Box<dyn Error>> {
    let fixture = if let Some(path) = &config.sensors_path {
        let file = File::open(path)?;
        serde_json::from_reader(BufReader::new(file))?
    } else {
        // Если задан реальный прогноз, берём уличную температуру и давление из текущего часа,
        // чтобы на графике не было вертикального обрыва от зашитой фикстуры.
        let current_hour = forecast.and_then(|f| {
            f.hourly
                .iter()
                .find(|hour| hour.at <= now && now < hour.at + Duration::hours(1))
        });
        let default_temp = current_hour.and_then(|h| h.temperature_c).unwrap_or(-4.2);
        let default_pressure = current_hour
            .and_then(|h| h.pressure_msl_hpa)
            .unwrap_or(1013.2);
        SensorFixture {
            outdoor: Some(FixtureOutdoor {
                temperature_c: default_temp,
            }),
            indoor: Some(FixtureIndoor {
                temperature_c: 21.4,
                relative_humidity_pct: 46.0,
                pressure_hpa: default_pressure,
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

struct AudioDirCache {
    modified: Option<SystemTime>,
    files: HashSet<String>,
    variants: HashMap<String, Vec<String>>,
}

static AUDIO_DIR_CACHE: LazyLock<Mutex<HashMap<PathBuf, AudioDirCache>>> =
    LazyLock::new(|| Mutex::new(HashMap::new()));

fn resolve_audio(data_dir: &Path, voice_dir: &str, token: &str) -> Option<PathBuf> {
    let directory = data_dir.join(voice_dir);
    let modified = fs::metadata(&directory)
        .ok()
        .and_then(|metadata| metadata.modified().ok());

    let mut cache = AUDIO_DIR_CACHE
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    let entry = cache
        .entry(directory.clone())
        .or_insert_with(|| AudioDirCache {
            modified: None,
            files: HashSet::new(),
            variants: HashMap::new(),
        });
    if entry.modified != modified {
        entry.modified = modified;
        entry.files.clear();
        entry.variants.clear();
        if let Ok(read_dir) = fs::read_dir(&directory) {
            for file in read_dir.flatten() {
                let path = file.path();
                if path.extension().and_then(|extension| extension.to_str()) != Some("wav") {
                    continue;
                }
                let Some(stem) = path.file_stem().and_then(|stem| stem.to_str()) else {
                    continue;
                };
                entry.files.insert(format!("{stem}.wav"));
                if let Some((base, suffix)) = stem.rsplit_once('_')
                    && !base.is_empty()
                    && !suffix.is_empty()
                    && suffix.bytes().all(|byte| byte.is_ascii_digit())
                {
                    entry
                        .variants
                        .entry(base.to_owned())
                        .or_default()
                        .push(format!("{stem}.wav"));
                }
            }
        }
    }

    let direct = format!("{token}.wav");
    if entry.files.contains(&direct) {
        return Some(directory.join(direct));
    }
    let variants = entry.variants.get(token)?;
    let mut rng = rand::thread_rng();
    variants.choose(&mut rng).map(|file| directory.join(file))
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

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn indoor_probe_falls_back_to_forecast_temperature() {
        let now: DateTime<Utc> = "2026-01-01T10:40:00Z".parse().unwrap();
        let mut forecast = build_demo_forecast(now, 0);
        for hour in &mut forecast.hourly {
            hour.temperature_c = Some(-3.0);
        }
        let config = StationConfig {
            outdoor_sensor_installed: false,
            outdoor_temp_offset_c: 0.5,
            ..Default::default()
        };
        let raw = OutdoorReading {
            temperature_c: 22.0,
            sampled_at: now,
        };
        let (outdoor, _) = calibrate_readings(&config, Some(raw), None, Some(&forecast), now);
        assert_eq!(outdoor.unwrap().temperature_c, -3.0);
        assert!(!config.outdoor_sensor_installed);
    }

    #[test]
    fn installed_probe_uses_sensor_reading() {
        let now: DateTime<Utc> = "2026-01-01T10:40:00Z".parse().unwrap();
        let forecast = build_demo_forecast(now, 0);
        let config = StationConfig::default();
        let raw = OutdoorReading {
            temperature_c: 22.0,
            sampled_at: now,
        };
        let (outdoor, _) = calibrate_readings(&config, Some(raw), None, Some(&forecast), now);
        assert_eq!(outdoor.unwrap().temperature_c, 22.0);
    }

    #[test]
    fn voice_event_parser_detects_commands() {
        assert_eq!(
            parse_voice_event(r#"{"event":"command","query":"громче","confidence":0.9}"#),
            Some(VoiceEventKind::Command)
        );
        assert_eq!(
            parse_voice_event(r#"{"event":"not_understood"}"#),
            Some(VoiceEventKind::NotUnderstood)
        );
        assert_eq!(
            parse_voice_event(r#"{"event":"not_heard"}"#),
            Some(VoiceEventKind::NotHeard)
        );
        assert_eq!(
            parse_voice_event(r#"{"event":"wake_word"}"#),
            Some(VoiceEventKind::WakeWord)
        );
    }

    fn met_payload(days: usize) -> Vec<u8> {
        let now = Utc::now();
        let start = now
            .with_minute(0)
            .unwrap()
            .with_second(0)
            .unwrap()
            .with_nanosecond(0)
            .unwrap()
            - Duration::hours(now.hour() as i64);
        let timeseries: Vec<serde_json::Value> = (0..(days * 24))
            .map(|index| {
                let at = start + Duration::hours(index as i64);
                json!({
                    "time": at.to_rfc3339_opts(chrono::SecondsFormat::Secs, true),
                    "data": {
                        "instant": {
                            "details": {
                                "air_temperature": 5.0,
                                "relative_humidity": 70.0,
                                "air_pressure_at_sea_level": 1012.0,
                                "wind_speed": 4.0,
                                "wind_speed_of_gust": 7.0,
                                "cloud_area_fraction": 60.0,
                                "fog_area_fraction": 0.0,
                                "ultraviolet_index_clear_sky": 0.5
                            }
                        },
                        "next_1_hours": {
                            "summary": {"symbol_code": "partlycloudy_day"},
                            "details": {
                                "precipitation_amount": 0.2,
                                "probability_of_precipitation": 30.0
                            }
                        },
                        "next_6_hours": {
                            "summary": {"symbol_code": "cloudy"},
                            "details": {"precipitation_amount": 1.2}
                        },
                        "next_12_hours": {"summary": {"symbol_code": "rain"}}
                    }
                })
            })
            .collect();
        serde_json::to_vec(&json!({"properties": {"timeseries": timeseries}})).unwrap()
    }

    #[test]
    fn met_forecast_truncates_daily_to_seven_days() {
        let payload = met_payload(11);
        let snapshot = parse_met_forecast(&payload, 58.0105, 56.2502, 0, None).unwrap();
        assert_eq!(snapshot.daily.len(), core_logic::FORECAST_DAYS);
        assert!(snapshot.validate().is_ok());
        assert!(snapshot.hourly.len() >= 24);
        assert!(snapshot.hourly.iter().all(|hour| hour.uv_index.is_some()));
        assert!(
            snapshot
                .hourly
                .iter()
                .all(|hour| hour.visibility_m.is_some())
        );
        assert!(
            snapshot
                .hourly
                .iter()
                .all(|hour| hour.wind_gusts_kmh.is_some())
        );
        assert!(
            snapshot
                .daily
                .iter()
                .all(|day| day.precipitation_probability_max_pct.is_some())
        );
        assert!(
            snapshot
                .daily
                .iter()
                .all(|day| day.weather_code == Some(61))
        );
    }
}
