#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use alloc::{format, vec};

use chrono::{DateTime, Datelike, Utc};
use core::cell::{Cell, RefCell};
use core::fmt;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};

use embassy_executor::Spawner;
use embassy_futures::select::{select, Either};
use embassy_net::dns::DnsQueryType;
use embassy_net::tcp::TcpSocket;
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{IpEndpoint, Ipv4Address, Runner, Stack, StackResources};
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::channel::Channel as SyncChannel;
use embassy_sync::signal::Signal;
use embassy_time::{Duration as EmbassyDuration, Instant, Timer};
use esp_hal::delay::Delay;
use esp_hal::gpio::{DriveMode, DriveStrength, Flex, InputConfig, Level, OutputConfig, Pull};
use esp_hal::i2c::master::{Config as I2cConfig, Error as I2cError, I2c};
use esp_hal::i2s::master::{Channels, Config as I2sConfig, DataFormat, I2s};
use esp_hal::interrupt::software::SoftwareInterruptControl;
use esp_hal::rmt::{Channel, PulseCode, Rmt, Tx, TxChannelConfig, TxChannelCreator};
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::uart::{Config as UartConfig, Uart};
use esp_hal::{clock::CpuClock, init, ram, Blocking, Config as HalConfig};
use esp_radio::wifi::scan::ScanConfig;
use esp_radio::wifi::sta::StationConfig as WifiStationConfig;
use esp_radio::wifi::{
    AuthenticationMethod, Config as WifiConfig, Interface, PowerSaveMode, WifiController,
};
use esp_sync::RawMutex as EspRawMutex;
use static_cell::StaticCell;

mod audio;
mod display;
mod font_data;
mod storage;
mod touch;
mod web;

use core_logic::config::{ConfigError, StationConfig, WifiCredential};
use core_logic::noaa_swpc::parse_planetary_k_index;
use core_logic::open_meteo::{parse_european_aqi, parse_forecast};
use core_logic::report::{pressure_to_msl_hpa, resolve_outdoor_apparent_c, PressureUnit};
use core_logic::voice::{build_weather_summary, WeatherSpeechInput};
use core_logic::{ForecastSnapshot, FORECAST_EXPIRE_AFTER_SECS};
use display::{
    screen_title, DailyView, Display, ForecastView, GraphPoint, HourlyView, TouchAction, UiData,
    UiState, GRAPH_POINTS,
};
use embedded_tls::{Aes128GcmSha256, TlsConfig, TlsConnection, TlsContext, UnsecureProvider};
use rand_core::{CryptoRng, RngCore};
use touch::{Touch, TouchEvent};

#[panic_handler]
fn panic(info: &core::panic::PanicInfo) -> ! {
    let mut line = LogBuffer::new();
    let _ = fmt::write(&mut line, format_args!("PANIC: {}", info));
    if line.len < line.bytes.len() - 1 {
        line.bytes[line.len] = b'\n';
        line.len += 1;
    }
    line.bytes[line.len] = 0;
    unsafe {
        esp_rom_printf(c"%s".as_ptr(), line.bytes.as_ptr());
    }
    loop {}
}

static LAST_AHT_TEMP: BlockingMutex<EspRawMutex, Cell<Option<f32>>> =
    BlockingMutex::new(Cell::new(None));
static LAST_AHT_HUMIDITY: BlockingMutex<EspRawMutex, Cell<Option<f32>>> =
    BlockingMutex::new(Cell::new(None));
static LAST_BMP_TEMP: BlockingMutex<EspRawMutex, Cell<Option<f32>>> =
    BlockingMutex::new(Cell::new(None));
static LAST_OUTDOOR_TEMP: BlockingMutex<EspRawMutex, Cell<Option<f32>>> =
    BlockingMutex::new(Cell::new(None));
static LAST_PRESSURE_HPA: BlockingMutex<EspRawMutex, Cell<Option<f32>>> =
    BlockingMutex::new(Cell::new(None));

struct LogBuffer {
    bytes: [u8; 512],
    len: usize,
}

impl LogBuffer {
    fn new() -> Self {
        Self {
            bytes: [0; 512],
            len: 0,
        }
    }
}

impl fmt::Write for LogBuffer {
    fn write_str(&mut self, text: &str) -> fmt::Result {
        let room = self.bytes.len() - 2 - self.len;
        let count = text.len().min(room);
        self.bytes[self.len..self.len + count].copy_from_slice(&text.as_bytes()[..count]);
        self.len += count;
        if count == text.len() {
            Ok(())
        } else {
            Err(fmt::Error)
        }
    }
}

extern "C" {
    fn esp_rom_printf(format: *const u8, ...) -> i32;
}

pub(crate) fn uart_println(args: fmt::Arguments) {
    let mut line = LogBuffer::new();
    let _ = fmt::write(&mut line, args);
    if line.len < line.bytes.len() - 1 {
        line.bytes[line.len] = b'\n';
        line.len += 1;
    }
    line.bytes[line.len] = 0;
    unsafe {
        esp_rom_printf(c"%s".as_ptr(), line.bytes.as_ptr());
    }
}

const UART_BAUD: u32 = 115_200;

const AHT20_ADDR: u8 = 0x38;
const BMP280_ADDR: u8 = 0x77;
const UDP_PORT: u16 = 4210;
/// esp-radio uses 0.25 dBm units: 78 × 0.25 = 19.5 dBm.
const WIFI_MAX_TX_POWER: i8 = 68;

include!(concat!(env!("OUT_DIR"), "/wifi_networks.rs"));

static WIFI_STATUS: AtomicU8 = AtomicU8::new(0);
static SENSOR_CHANNEL: SyncChannel<EspRawMutex, String, 4> = SyncChannel::new();
static ONEWIRE_ATTEMPTS: AtomicU32 = AtomicU32::new(0);
static ONEWIRE_FAILURES: AtomicU32 = AtomicU32::new(0);
static REPORT_COUNTER: AtomicU32 = AtomicU32::new(0);

#[derive(Clone, Copy)]
struct TimeSync {
    unix_seconds: u64,
    synced_at: Instant,
}

static TIME_SYNC: BlockingMutex<EspRawMutex, Cell<Option<TimeSync>>> =
    BlockingMutex::new(Cell::new(None));
static FORECAST_VIEW: BlockingMutex<EspRawMutex, Cell<Option<ForecastView>>> =
    BlockingMutex::new(Cell::new(None));
static STATION_CONFIG: BlockingMutex<EspRawMutex, RefCell<Option<StationConfig>>> =
    BlockingMutex::new(RefCell::new(None));
static CONFIG_REVISION: AtomicU32 = AtomicU32::new(0);
static PHOTO_REVISION: AtomicU32 = AtomicU32::new(0);
static WEATHER_WAKE: Signal<EspRawMutex, ()> = Signal::new();
static WEATHER_REFRESHING: AtomicBool = AtomicBool::new(false);
static WIFI_WAKE: Signal<EspRawMutex, ()> = Signal::new();
static NARODMON_WAKE: Signal<EspRawMutex, ()> = Signal::new();
static NARODMON_STATUS: BlockingMutex<EspRawMutex, RefCell<String>> =
    BlockingMutex::new(RefCell::new(String::new()));

fn now_unix() -> Option<u64> {
    TIME_SYNC.lock(|cell| {
        cell.get().map(|sync| {
            sync.unix_seconds
                .saturating_add(sync.synced_at.elapsed().as_secs())
        })
    })
}

fn set_narodmon_status(status: &str) {
    let clean: String = status
        .chars()
        .map(|c| match c {
            '"' | '\\' | '\r' | '\n' => ' ',
            _ => c,
        })
        .take(64)
        .collect();
    NARODMON_STATUS.lock(|cell| *cell.borrow_mut() = clean);
}

fn narodmon_status() -> String {
    NARODMON_STATUS.lock(|cell| {
        let s = cell.borrow();
        if s.is_empty() {
            String::from("выкл")
        } else {
            s.clone()
        }
    })
}

pub(crate) fn station_mac_hex(stack: Stack<'_>) -> String {
    let raw = format!("{}", stack.hardware_address());
    let mut out = String::with_capacity(12);
    for ch in raw.chars() {
        if ch.is_ascii_hexdigit() {
            out.push(ch.to_ascii_uppercase());
        }
    }
    if out.len() == 12 {
        out
    } else {
        String::from("000000000000")
    }
}

fn default_firmware_config() -> StationConfig {
    StationConfig {
        detailed_temp: true,
        pressure_unit: PressureUnit::Hectopascal,
        ..StationConfig::default()
    }
}

fn config_error_reason(error: ConfigError) -> &'static str {
    match error {
        ConfigError::InvalidCoordinates => "invalid coordinates",
        ConfigError::EmptyLocationName => "location name is empty",
        ConfigError::InvalidUtcOffset => "invalid UTC offset",
        ConfigError::InvalidAltitude => "invalid altitude",
        ConfigError::InvalidVolume => "volume must be 0..=100",
        ConfigError::InvalidQuietHour => "quiet hour must be 0..=23",
        ConfigError::InvalidBrightness => "brightness must be in range",
        ConfigError::InvalidSlideshowInterval => "slideshow interval must be 3..=3600",
        ConfigError::InvalidOffset => "sensor offset out of range",
        ConfigError::InvalidSpeakerGainCap => "speaker gain cap must be 10..=90",
        ConfigError::InvalidAnimationSpeed => "animation speed must be 10..=100",
    }
}

pub(crate) fn config_snapshot() -> StationConfig {
    STATION_CONFIG
        .lock(|cell| cell.borrow().clone())
        .unwrap_or_else(default_firmware_config)
}

fn config_revision() -> u32 {
    CONFIG_REVISION.load(Ordering::Relaxed)
}

#[allow(dead_code)]
pub(crate) fn notify_photos_changed() {
    PHOTO_REVISION.fetch_add(1, Ordering::Relaxed);
}

fn photo_revision() -> u32 {
    PHOTO_REVISION.load(Ordering::Relaxed)
}

fn set_ram_config(config: StationConfig) {
    STATION_CONFIG.lock(|cell| *cell.borrow_mut() = Some(config));
}

fn effective_wifi_networks(config: &StationConfig) -> Vec<(String, String)> {
    if config.wifi_networks.is_empty() {
        WIFI_NETWORKS
            .iter()
            .map(|&(ssid, password)| (String::from(ssid), String::from(password)))
            .collect()
    } else {
        config
            .wifi_networks
            .iter()
            .map(|network| (network.ssid.clone(), network.password.clone()))
            .collect()
    }
}

pub(crate) fn web_save_config(mut config: StationConfig) -> Result<u32, &'static str> {
    if let Some(network) = config.wifi_networks.first() {
        config.wifi_ssid = network.ssid.clone();
        config.wifi_password = network.password.clone();
    } else {
        config.wifi_ssid.clear();
        config.wifi_password.clear();
    }
    config.narodmon_interval_sec = config.narodmon_interval_sec.clamp(300, 3600);
    let trimmed_name = String::from(config.narodmon_device_name.trim());
    config.narodmon_device_name = if trimmed_name.is_empty() {
        String::from("MeteoS3")
    } else {
        trimmed_name.chars().take(24).collect()
    };
    config.validate().map_err(|error| {
        let reason = config_error_reason(error);
        uart_println(format_args!("web: config validation failed: {reason}"));
        reason
    })?;
    if config.enabled_screens.is_empty() {
        return Err("at least one screen is required");
    }
    let previous = config_snapshot();
    let narodmon_changed = previous.narodmon_enabled != config.narodmon_enabled
        || previous.narodmon_device_name != config.narodmon_device_name
        || previous.narodmon_interval_sec != config.narodmon_interval_sec;
    let generation = storage::save_config(&config).map_err(|error| {
        uart_println(format_args!(
            "storage: config save failed: {}",
            error.as_str()
        ));
        "flash save failed"
    })?;
    let weather_changed = (previous.latitude - config.latitude).abs() > 1e-6
        || (previous.longitude - config.longitude).abs() > 1e-6
        || (previous.altitude_m - config.altitude_m).abs() > 0.01;
    let wifi_changed = previous.wifi_networks != config.wifi_networks
        || previous.wifi_ssid != config.wifi_ssid
        || previous.wifi_password != config.wifi_password;
    let outdoor_source_changed =
        previous.outdoor_sensor_installed != config.outdoor_sensor_installed;
    set_ram_config(config);
    if narodmon_changed {
        NARODMON_WAKE.signal(());
    }
    CONFIG_REVISION.fetch_add(1, Ordering::Relaxed);
    if weather_changed || outdoor_source_changed {
        WEATHER_WAKE.signal(());
    }
    if wifi_changed {
        WIFI_WAKE.signal(());
    }
    if outdoor_source_changed {
        let source = if config_snapshot().outdoor_sensor_installed {
            "ds18b20"
        } else {
            "forecast"
        };
        uart_println(format_args!("sensors: outdoor source={source}"));
    }
    uart_println(format_args!(
        "storage: config saved generation={generation}"
    ));
    Ok(generation)
}

fn calibrated_outdoor(config: &StationConfig, raw: Option<f32>) -> Option<f32> {
    raw.map(|value| config.calibrated_outdoor_temp(value))
}

fn calibrated_indoor(config: &StationConfig, raw: Option<f32>) -> Option<f32> {
    raw.map(|value| config.calibrated_indoor_temp(value))
}

fn calibrated_humidity(config: &StationConfig, raw: Option<f32>) -> Option<f32> {
    raw.map(|value| config.calibrated_indoor_humidity(value))
}

fn calibrated_pressure(
    config: &StationConfig,
    raw_hpa: Option<f32>,
    outdoor_c: Option<f32>,
) -> Option<f32> {
    raw_hpa.map(|raw| {
        let station = config.calibrated_pressure(raw);
        if config.pressure_sea_level {
            pressure_to_msl_hpa(station, config.altitude_m, outdoor_c)
        } else {
            station
        }
    })
}

fn forecast_view_age_secs(forecast: &ForecastView, unix: Option<u64>) -> Option<u64> {
    if forecast.fetched_at_unix == 0 {
        return None;
    }
    let now = unix?;
    Some(now.saturating_sub(forecast.fetched_at_unix))
}

fn forecast_view_expired(forecast: &ForecastView, unix: Option<u64>) -> bool {
    forecast_view_age_secs(forecast, unix)
        .is_some_and(|age| age > FORECAST_EXPIRE_AFTER_SECS as u64)
}

fn forecast_cache_age_secs() -> Option<u64> {
    let unix = now_unix()?;
    let view = FORECAST_VIEW.lock(|cell| cell.get())?;
    forecast_view_age_secs(&view, Some(unix))
}

fn effective_outdoor_c(
    config: &StationConfig,
    raw: Option<f32>,
    forecast: &ForecastView,
) -> Option<f32> {
    if config.outdoor_sensor_installed {
        raw
    } else if forecast_view_expired(forecast, now_unix()) {
        None
    } else {
        forecast.outdoor_current_temp_c
    }
}

fn pressure_trend_code(points: &[GraphPoint]) -> i8 {
    let (Some(first), Some(last)) = (points.first(), points.last()) else {
        return 0;
    };
    let delta = last.value - first.value;
    if delta > 0.5 {
        1
    } else if delta < -0.5 {
        -1
    } else {
        0
    }
}

fn local_date_tuple(config: &StationConfig, unix: Option<u64>) -> Option<(i32, u8, u8)> {
    let date = local_date(unix? as i64, config.utc_offset_seconds)?;
    Some((date.year(), date.month() as u8, date.day() as u8))
}

fn build_summary_input(
    config: &StationConfig,
    forecast: &ForecastView,
    pressure_history: &[GraphPoint],
) -> WeatherSpeechInput {
    let empty_forecast = ForecastView::default();
    let forecast = if forecast_view_expired(forecast, now_unix()) {
        &empty_forecast
    } else {
        forecast
    };
    let outdoor = LAST_OUTDOOR_TEMP.lock(|cell| cell.get());
    let outdoor_c = effective_outdoor_c(config, outdoor, forecast);
    let pressure_hpa = LAST_PRESSURE_HPA.lock(|cell| cell.get());
    let outdoor_feels_c = outdoor_c.map(|temperature| {
        resolve_outdoor_apparent_c(
            temperature,
            forecast.outdoor_current_temp_c,
            forecast.outdoor_apparent_c,
            forecast.outdoor_wind_ms.map(|value| value * 3.6),
            forecast.outdoor_humidity_pct,
            pressure_hpa,
        )
    });
    WeatherSpeechInput {
        outdoor_c,
        outdoor_feels_c,
        weather_code: forecast.outdoor_weather_code,
        wind_ms: forecast.outdoor_wind_ms,
        indoor_c: LAST_AHT_TEMP.lock(|cell| cell.get()),
        indoor_humidity_pct: LAST_AHT_HUMIDITY.lock(|cell| cell.get()),
        pressure_hpa,
        pressure_trend: pressure_trend_code(pressure_history),
        local_date: local_date_tuple(config, now_unix()),
        detailed_temp: config.detailed_temp,
        wind_unit: config.wind_speed_unit,
        pressure_unit: config.pressure_unit,
    }
}

fn pressure_reference_temp(config: &StationConfig) -> Option<f32> {
    if config.outdoor_sensor_installed {
        LAST_OUTDOOR_TEMP.lock(|cell| cell.get())
    } else {
        let view = FORECAST_VIEW.lock(|cell| cell.get())?;
        if forecast_view_expired(&view, now_unix()) {
            None
        } else {
            view.outdoor_current_temp_c
        }
    }
}

fn local_hour(config: &StationConfig, unix: Option<u64>) -> Option<u32> {
    let unix = unix?;
    let seconds = (unix as i64 + config.utc_offset_seconds as i64).rem_euclid(86_400);
    Some((seconds / 3_600) as u32)
}

fn brightness_for_config(config: &StationConfig, unix: Option<u64>) -> u8 {
    let night = local_hour(config, unix).is_some_and(|hour| config.is_quiet_hour(hour));
    if night {
        config.brightness_night_pct
    } else {
        config.brightness_day_pct
    }
}

pub(crate) fn station_ip(stack: Stack<'_>) -> Option<[u8; 4]> {
    Some(stack.config_v4()?.address.address().octets())
}

pub(crate) fn web_status_json(stack: Stack<'_>) -> String {
    let ip = station_ip(stack)
        .map(|octets| format!("{}.{}.{}.{}", octets[0], octets[1], octets[2], octets[3]))
        .unwrap_or_default();
    let mac = station_mac_hex(stack);
    let nm_status = narodmon_status();
    let forecast = FORECAST_VIEW.lock(|cell| cell.get());
    let (hours, days, aqi) = forecast
        .map(|view| {
            (
                view.hourly_len,
                view.daily_len,
                view.outdoor_aqi_eu.unwrap_or(u16::MAX),
            )
        })
        .unwrap_or((0, 0, u16::MAX));
    format!(
        "{{\"wifi_status\":{},\"ip\":\"{}\",\"mac\":\"{}\",\"heap_free\":{},\"forecast_loaded\":{},\"hours\":{},\"days\":{},\"aqi\":{},\"narodmon_status\":\"{}\",\"unix\":{}}}",
        WIFI_STATUS.load(Ordering::Relaxed),
        ip,
        mac,
        esp_alloc::HEAP.free(),
        forecast.is_some(),
        hours,
        days,
        aqi,
        nm_status,
        now_unix().unwrap_or(0)
    )
}

#[derive(Debug)]
#[allow(dead_code)]
enum SensorError {
    I2c(I2cError),
    Status,
    Crc,
}

impl From<I2cError> for SensorError {
    fn from(e: I2cError) -> Self {
        SensorError::I2c(e)
    }
}

fn ow_delay_us(delay: &mut Delay, us: u32) {
    delay.delay_micros(us);
}

fn onewire_reset(wire: &mut Flex, delay: &mut Delay) -> bool {
    wire.set_high();
    ow_delay_us(delay, 100);
    let _idle = wire.is_high();

    wire.set_low();
    ow_delay_us(delay, 480);

    wire.set_high();
    ow_delay_us(delay, 70);
    let presence = wire.is_low();
    ow_delay_us(delay, 410);

    ONEWIRE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
    if !presence {
        ONEWIRE_FAILURES.fetch_add(1, Ordering::Relaxed);
    }
    presence
}

fn write_bit(wire: &mut Flex, delay: &mut Delay, bit: bool) {
    wire.set_low();
    if bit {
        ow_delay_us(delay, 6);
    } else {
        ow_delay_us(delay, 60);
    }
    wire.set_high();
    if bit {
        ow_delay_us(delay, 64);
    } else {
        ow_delay_us(delay, 10);
    }
}

fn write_byte(wire: &mut Flex, delay: &mut Delay, byte: u8) {
    for bit_index in 0..8 {
        write_bit(wire, delay, (byte >> bit_index) & 1 == 1);
    }
}

fn read_bit(wire: &mut Flex, delay: &mut Delay) -> bool {
    wire.set_low();
    ow_delay_us(delay, 3);
    wire.set_high();
    ow_delay_us(delay, 10);
    let bit = wire.is_high();
    ow_delay_us(delay, 53);
    bit
}

fn read_byte(wire: &mut Flex, delay: &mut Delay) -> u8 {
    let mut byte = 0u8;
    for bit_index in 0..8 {
        if read_bit(wire, delay) {
            byte |= 1 << bit_index;
        }
    }
    byte
}

fn crc8_dallas(data: &[u8]) -> u8 {
    let mut crc = 0u8;
    for byte in data {
        crc ^= byte;
        for _ in 0..8 {
            if crc & 1 == 1 {
                crc = (crc >> 1) ^ 0x8C;
            } else {
                crc >>= 1;
            }
        }
    }
    crc
}

fn onewire_failure_pct() -> (u32, u32, f32) {
    let total = ONEWIRE_ATTEMPTS.load(Ordering::Relaxed);
    let failures = ONEWIRE_FAILURES.load(Ordering::Relaxed);
    let pct = if total > 0 {
        failures as f32 * 100.0 / total as f32
    } else {
        0.0
    };
    (failures, total, pct)
}

fn ds18b20_start_conversion(wire: &mut Flex<'_>, delay: &mut Delay) -> Result<(), &'static str> {
    if !onewire_reset(wire, delay) {
        return Err("ds18b20 no presence");
    }
    write_byte(wire, delay, 0xCC);
    write_byte(wire, delay, 0x44);
    wire.set_high();
    Ok(())
}

fn ds18b20_read_temperature(wire: &mut Flex<'_>, delay: &mut Delay) -> Result<f32, &'static str> {
    if !onewire_reset(wire, delay) {
        return Err("ds18b20 no presence after conversion");
    }
    write_byte(wire, delay, 0xCC);
    write_byte(wire, delay, 0xBE);
    let mut scratchpad = [0u8; 9];
    for byte in scratchpad.iter_mut() {
        *byte = read_byte(wire, delay);
    }
    if scratchpad == [0u8; 9] || scratchpad == [0xFFu8; 9] {
        return Err("ds18b20 invalid scratchpad");
    }
    if crc8_dallas(&scratchpad[..8]) != scratchpad[8] {
        return Err("ds18b20 crc mismatch");
    }
    let raw = i16::from_le_bytes([scratchpad[0], scratchpad[1]]);
    let temp_c = raw as f32 / 16.0;
    if temp_c == 85.0 {
        return Err("ds18b20 conversion not done");
    }
    Ok(temp_c)
}

async fn read_ds18b20(wire: &mut Flex<'_>, delay: &mut Delay) -> Result<f32, &'static str> {
    ds18b20_start_conversion(wire, delay)?;
    Timer::after(EmbassyDuration::from_millis(800)).await;
    ds18b20_read_temperature(wire, delay)
}

async fn aht20_init(i2c: &mut I2c<'_, esp_hal::Blocking>) {
    Timer::after(EmbassyDuration::from_millis(100)).await;
    let mut status = [0u8; 1];
    if i2c.read(AHT20_ADDR, &mut status).is_ok() {
        uart_println(format_args!("aht20 status before init=0x{:02X}", status[0]));
        if (status[0] & 0x08) == 0 {
            let _ = i2c.write(AHT20_ADDR, &[0xBE, 0x08, 0x00]);
            Timer::after(EmbassyDuration::from_millis(20)).await;
            uart_println(format_args!("aht20 calibrated"));
        }
    }
}

async fn read_aht20(i2c: &mut I2c<'_, esp_hal::Blocking>) -> Result<(f32, f32), SensorError> {
    i2c.write(AHT20_ADDR, &[0xAC, 0x33, 0x00])?;
    Timer::after(EmbassyDuration::from_millis(100)).await;
    let mut buf = [0u8; 6];
    i2c.read(AHT20_ADDR, &mut buf)?;
    if (buf[0] & 0x80) != 0 {
        Timer::after(EmbassyDuration::from_millis(50)).await;
        i2c.read(AHT20_ADDR, &mut buf)?;
    }
    if (buf[0] & 0x80) != 0 {
        return Err(SensorError::Status);
    }
    let raw_hum = ((buf[1] as u32) << 12) | ((buf[2] as u32) << 4) | ((buf[3] as u32) >> 4);
    let humidity_pct = (raw_hum as f32) * 100.0 / 1_048_576.0;
    let raw_temp = (((buf[3] & 0x0F) as u32) << 16) | ((buf[4] as u32) << 8) | (buf[5] as u32);
    let temp_c = (raw_temp as f32) * 200.0 / 1_048_576.0 - 50.0;
    LAST_AHT_TEMP.lock(|t| t.set(Some(temp_c)));
    LAST_AHT_HUMIDITY.lock(|h| h.set(Some(humidity_pct)));
    Ok((temp_c, humidity_pct))
}

struct Bmp280Cal {
    dig_t1: f64,
    dig_t2: f64,
    dig_t3: f64,
    dig_p1: f64,
    dig_p2: f64,
    dig_p3: f64,
    dig_p4: f64,
    dig_p5: f64,
    dig_p6: f64,
    dig_p7: f64,
    dig_p8: f64,
    dig_p9: f64,
}

fn i2c_bus_recovery(i2c: &mut I2c<'_, esp_hal::Blocking>) {
    let cfg = I2cConfig::default().with_frequency(Rate::from_khz(10));
    let _ = i2c.apply_config(&cfg);
    uart_println(format_args!("i2c: bus recovery (retry)"));
}

async fn read_bmp280(
    i2c: &mut I2c<'_, esp_hal::Blocking>,
    addr: u8,
    cal: &Bmp280Cal,
) -> Result<(f32, f32), SensorError> {
    if let Err(e) = i2c.write(addr, &[0xF4, 0x25]) {
        match e {
            I2cError::AcknowledgeCheckFailed(_) => {
                i2c_bus_recovery(i2c);
                i2c.write(addr, &[0xF4, 0x25])?;
            }
            _ => return Err(e.into()),
        }
    }

    Timer::after(EmbassyDuration::from_millis(20)).await;

    let mut raw = [0u8; 6];
    if let Err(e) = i2c.write_read(addr, &[0xF7], &mut raw) {
        match e {
            I2cError::AcknowledgeCheckFailed(_) => {
                i2c_bus_recovery(i2c);
                i2c.write_read(addr, &[0xF7], &mut raw)?;
            }
            _ => return Err(e.into()),
        }
    }

    let adc_p = ((raw[0] as u32) << 12) | ((raw[1] as u32) << 4) | ((raw[2] as u32) >> 4);
    let adc_t = ((raw[3] as u32) << 12) | ((raw[4] as u32) << 4) | ((raw[5] as u32) >> 4);

    let adc_t = adc_t as f64;
    let adc_p = adc_p as f64;

    let var1 = (adc_t / 16384.0 - cal.dig_t1 / 1024.0) * cal.dig_t2;
    let var2 = ((adc_t / 131072.0 - cal.dig_t1 / 8192.0)
        * (adc_t / 131072.0 - cal.dig_t1 / 8192.0))
        * cal.dig_t3;
    let t_fine = var1 + var2;
    let bmp_temp_c = t_fine / 5120.0;

    let mut var1 = t_fine / 2.0 - 64000.0;
    let mut var2 = var1 * var1 * cal.dig_p6 / 32768.0;
    var2 += var1 * cal.dig_p5 * 2.0;
    var2 = var2 / 4.0 + cal.dig_p4 * 65536.0;
    var1 = (cal.dig_p3 * var1 * var1 / 524288.0 + cal.dig_p2 * var1) / 524288.0;
    var1 = (1.0 + var1 / 32768.0) * cal.dig_p1;
    let pressure_hpa = if var1.abs() > 1e-6 {
        let mut p = 1048576.0 - adc_p;
        p = (p - var2 / 4096.0) * 6250.0 / var1;
        var1 = cal.dig_p9 * p * p / 2147483648.0;
        var2 = p * cal.dig_p8 / 32768.0;
        p += (var1 + var2 + cal.dig_p7) / 16.0;
        p / 100.0
    } else {
        0.0
    };
    LAST_BMP_TEMP.lock(|t| t.set(Some(bmp_temp_c as f32)));
    Ok((pressure_hpa as f32, bmp_temp_c as f32))
}

fn read_bmp280_calibration(
    i2c: &mut I2c<'_, esp_hal::Blocking>,
    addr: u8,
) -> Result<Bmp280Cal, SensorError> {
    let mut cal = [0u8; 24];
    i2c.write_read(addr, &[0x88], &mut cal)?;

    let dig_t1 = u16::from_le_bytes([cal[0], cal[1]]);
    let dig_t2 = i16::from_le_bytes([cal[2], cal[3]]);
    let dig_t3 = i16::from_le_bytes([cal[4], cal[5]]);
    let dig_p1 = u16::from_le_bytes([cal[6], cal[7]]);
    let dig_p2 = i16::from_le_bytes([cal[8], cal[9]]);
    let dig_p3 = i16::from_le_bytes([cal[10], cal[11]]);
    let dig_p4 = i16::from_le_bytes([cal[12], cal[13]]);
    let dig_p5 = i16::from_le_bytes([cal[14], cal[15]]);
    let dig_p6 = i16::from_le_bytes([cal[16], cal[17]]);
    let dig_p7 = i16::from_le_bytes([cal[18], cal[19]]);
    let dig_p8 = i16::from_le_bytes([cal[20], cal[21]]);
    let dig_p9 = i16::from_le_bytes([cal[22], cal[23]]);

    uart_println(format_args!(
        "bmp280 cal: T1={} T2={} T3={} P1={}",
        dig_t1, dig_t2, dig_t3, dig_p1
    ));

    if dig_t1 == 0 || dig_t1 == 0xFFFF || dig_p1 == 0 || dig_p1 == 0xFFFF {
        uart_println(format_args!("bmp280 cal invalid"));
        return Err(SensorError::Status);
    }

    Ok(Bmp280Cal {
        dig_t1: dig_t1 as f64,
        dig_t2: dig_t2 as f64,
        dig_t3: dig_t3 as f64,
        dig_p1: dig_p1 as f64,
        dig_p2: dig_p2 as f64,
        dig_p3: dig_p3 as f64,
        dig_p4: dig_p4 as f64,
        dig_p5: dig_p5 as f64,
        dig_p6: dig_p6 as f64,
        dig_p7: dig_p7 as f64,
        dig_p8: dig_p8 as f64,
        dig_p9: dig_p9 as f64,
    })
}

type LedChannel<'a> = Channel<'a, Blocking, Tx>;

fn led_send(channel: &mut Option<LedChannel<'_>>, r: u8, g: u8, b: u8) {
    let mut data = [PulseCode::new(Level::Low, 0, Level::Low, 0); 26];
    let mut idx = 0;
    for byte in [g, r, b] {
        for bit in (0..8).rev() {
            data[idx] = if (byte >> bit) & 1 == 1 {
                PulseCode::new(Level::High, 64, Level::Low, 32)
            } else {
                PulseCode::new(Level::High, 32, Level::Low, 64)
            };
            idx += 1;
        }
    }
    data[24] = PulseCode::new(Level::Low, 4000, Level::Low, 0);
    data[25] = PulseCode::end_marker();

    if let Some(ch) = channel.take() {
        match ch.transmit(&data) {
            Ok(tx) => match tx.wait() {
                Ok(ch) => *channel = Some(ch),
                Err((error, ch)) => {
                    uart_println(format_args!("led: transmit wait error: {:?}", error));
                    *channel = Some(ch);
                }
            },
            Err((error, ch)) => {
                uart_println(format_args!("led: transmit error: {:?}", error));
                *channel = Some(ch);
            }
        }
    }
}

fn led_set(
    led48: &mut Option<LedChannel<'_>>,
    led38: &mut Option<LedChannel<'_>>,
    color: (u8, u8, u8),
) {
    led_send(led48, color.0, color.1, color.2);
    led_send(led38, color.0, color.1, color.2);
}

async fn led_blink(
    led48: &mut Option<LedChannel<'_>>,
    led38: &mut Option<LedChannel<'_>>,
    color: (u8, u8, u8),
    on_ms: u64,
    off_ms: u64,
    total_ms: u64,
) {
    let start = Instant::now();
    while start.elapsed() < EmbassyDuration::from_millis(total_ms) {
        led_set(led48, led38, color);
        Timer::after(EmbassyDuration::from_millis(on_ms)).await;
        led_set(led48, led38, (0, 0, 0));
        Timer::after(EmbassyDuration::from_millis(off_ms)).await;
    }
}

async fn with_timeout<F: core::future::Future>(
    duration: EmbassyDuration,
    future: F,
) -> Option<F::Output> {
    let mut future = core::pin::pin!(future);
    match select(future.as_mut(), Timer::after(duration)).await {
        Either::First(value) => Some(value),
        Either::Second(()) => None,
    }
}

fn valid_network(ssid: &str) -> bool {
    !ssid.is_empty() && !ssid.starts_with("ИМЯ_СЕТИ_")
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum TryResult {
    Connected,
    ApPresentFailed,
    ApNotFound,
}

async fn try_network(
    wifi: &mut WifiController<'_>,
    stack: Stack<'_>,
    ssid: &str,
    password: &str,
    auth_method: AuthenticationMethod,
    tx_power: i8,
    attempts: u8,
) -> TryResult {
    let mut ap_seen = false;
    for attempt in 1..=attempts {
        let current_auth = if attempt == 2 && auth_method == AuthenticationMethod::WpaWpa2Personal {
            AuthenticationMethod::Wpa2Personal
        } else {
            auth_method
        };
        uart_println(format_args!(
            "wifi: trying SSID '{}' auth={:?} tx={} attempt={}/{}",
            ssid, current_auth, tx_power, attempt, attempts
        ));
        if attempt > 1 {
            let _ = with_timeout(EmbassyDuration::from_secs(2), async {
                let _ = wifi.disconnect_async().await;
                Timer::after(EmbassyDuration::from_millis(150)).await;
            })
            .await;
        }

        let config = WifiConfig::Station(
            WifiStationConfig::default()
                .with_ssid(ssid)
                .with_password(password.into())
                .with_auth_method(current_auth),
        );
        if let Err(error) = wifi.set_config(&config) {
            uart_println(format_args!(
                "wifi: set_config failed auth={:?} attempt={}/{}: {:?}",
                current_auth, attempt, attempts, error
            ));
            return TryResult::ApPresentFailed;
        }
        if let Err(error) = wifi.set_max_tx_power(tx_power) {
            uart_println(format_args!(
                "wifi: set_max_tx_power({tx_power}) failed: {:?}",
                error
            ));
        }

        match with_timeout(EmbassyDuration::from_secs(10), wifi.connect_async()).await {
            Some(Ok(_)) => {
                ap_seen = true;
                match with_timeout(EmbassyDuration::from_secs(15), stack.wait_config_up()).await {
                    Some(()) => {
                        uart_println(format_args!(
                            "wifi: connected to '{}' auth={:?} tx={} attempt={}/{} ip={:?}",
                            ssid,
                            current_auth,
                            tx_power,
                            attempt,
                            attempts,
                            stack.config_v4()
                        ));
                        return TryResult::Connected;
                    }
                    None => {
                        uart_println(format_args!(
                            "wifi: '{}' connected, but no IP auth={:?} attempt={}/{}",
                            ssid, current_auth, attempt, attempts
                        ));
                    }
                }
            }
            Some(Err(error)) => {
                let detail = format!("{:?}", error);
                uart_println(format_args!(
                    "wifi: connect to '{}' failed auth={:?} attempt={}/{}: {}",
                    ssid, current_auth, attempt, attempts, detail
                ));
                if detail.contains("NoAccessPointFound") {
                    return TryResult::ApNotFound;
                }
                ap_seen = true;
            }
            None => {
                uart_println(format_args!(
                    "wifi: connect to '{}' timed out auth={:?} attempt={}/{}",
                    ssid, current_auth, attempt, attempts
                ));
                ap_seen = true;
            }
        }
        if attempt < attempts {
            Timer::after(EmbassyDuration::from_millis(1500)).await;
        }
    }
    if ap_seen {
        TryResult::ApPresentFailed
    } else {
        TryResult::ApNotFound
    }
}

async fn connect_candidates(
    wifi: &mut WifiController<'_>,
    stack: Stack<'_>,
    tx_power: i8,
    last_present_ssid: &mut Option<String>,
) -> bool {
    let config = config_snapshot();
    let networks = effective_wifi_networks(&config);

    if let Some(known_ssid) = last_present_ssid.clone() {
        if let Some((_, password)) = networks
            .iter()
            .find(|(ssid, _)| *ssid == known_ssid && valid_network(ssid))
        {
            match try_network(
                wifi,
                stack,
                &known_ssid,
                password,
                AuthenticationMethod::WpaWpa2Personal,
                tx_power,
                2,
            )
            .await
            {
                TryResult::Connected => return true,
                TryResult::ApPresentFailed => return false,
                TryResult::ApNotFound => {
                    uart_println(format_args!(
                        "wifi: '{}' no longer in range, scanning",
                        known_ssid
                    ));
                    *last_present_ssid = None;
                }
            }
        } else {
            *last_present_ssid = None;
        }
    }

    let _ = wifi.set_max_tx_power(tx_power);
    uart_println(format_args!("wifi: scanning (tx={tx_power})"));
    let scan_cfg = ScanConfig::default().with_max(20);
    let mut found: Vec<(String, String, i8, AuthenticationMethod)> = Vec::new();
    match with_timeout(EmbassyDuration::from_secs(8), wifi.scan_async(&scan_cfg)).await {
        Some(Ok(access_points)) => {
            let mut scanned = 0usize;
            for ap in access_points {
                scanned += 1;
                let scanned_ssid = ap.ssid.as_str();
                uart_println(format_args!(
                    "wifi: ap '{}' rssi={} auth={:?}",
                    scanned_ssid, ap.signal_strength, ap.auth_method
                ));
                for (ssid, password) in &networks {
                    if valid_network(ssid)
                        && scanned_ssid == ssid
                        && !found.iter().any(|entry| entry.0 == *ssid)
                    {
                        found.push((
                            ssid.clone(),
                            password.clone(),
                            ap.signal_strength,
                            ap.auth_method
                                .unwrap_or(AuthenticationMethod::WpaWpa2Personal),
                        ));
                    }
                }
            }
            uart_println(format_args!(
                "wifi: scan found {} AP(s), matched {}",
                scanned,
                found.len()
            ));
        }
        Some(Err(error)) => uart_println(format_args!("wifi: scan failed: {:?}", error)),
        None => uart_println(format_args!("wifi: scan timed out")),
    }
    Timer::after(EmbassyDuration::from_millis(150)).await;

    found.sort_by_key(|entry| core::cmp::Reverse(entry.2));
    for (ssid, password, _, auth_method) in &found {
        match try_network(wifi, stack, ssid, password, *auth_method, tx_power, 2).await {
            TryResult::Connected => {
                *last_present_ssid = Some(ssid.clone());
                return true;
            }
            TryResult::ApPresentFailed => {
                *last_present_ssid = Some(ssid.clone());
                return false;
            }
            TryResult::ApNotFound => {}
        }
    }

    if found.is_empty() {
        for (ssid, password) in &networks {
            if !valid_network(ssid) {
                continue;
            }
            match try_network(
                wifi,
                stack,
                ssid,
                password,
                AuthenticationMethod::WpaWpa2Personal,
                tx_power,
                2,
            )
            .await
            {
                TryResult::Connected => {
                    *last_present_ssid = Some(ssid.clone());
                    return true;
                }
                TryResult::ApPresentFailed => {
                    *last_present_ssid = Some(ssid.clone());
                    return false;
                }
                TryResult::ApNotFound => {}
            }
        }
    }
    false
}

fn make_udp_socket(stack: Stack<'static>) -> UdpSocket<'static> {
    static RX_META: StaticCell<[PacketMetadata; 4]> = StaticCell::new();
    static RX_BUF: StaticCell<[u8; 1024]> = StaticCell::new();
    static TX_META: StaticCell<[PacketMetadata; 4]> = StaticCell::new();
    static TX_BUF: StaticCell<[u8; 4096]> = StaticCell::new();

    let mut socket = UdpSocket::new(
        stack,
        RX_META.init([PacketMetadata::EMPTY; 4]),
        RX_BUF.init([0; 1024]),
        TX_META.init([PacketMetadata::EMPTY; 4]),
        TX_BUF.init([0; 4096]),
    );
    let _ = socket.bind(UDP_PORT);
    socket
}

#[embassy_executor::task]
async fn net_task(mut runner: Runner<'static, Interface>) {
    runner.run().await
}

#[embassy_executor::task]
async fn wifi_task(mut wifi: WifiController<'static>, stack: Stack<'static>) -> ! {
    const TX_LEVELS: [i8; 3] = [68, 64, 72];
    let mut tx_idx: usize = 0;
    let mut last_present_ssid: Option<String> = None;

    let connected =
        connect_candidates(&mut wifi, stack, TX_LEVELS[tx_idx], &mut last_present_ssid).await;
    WIFI_STATUS.store(if connected { 1 } else { 2 }, Ordering::Relaxed);

    let socket = make_udp_socket(stack);
    let mut reconnect_delay = 2u64;
    let mut next_reconnect = Instant::now() + EmbassyDuration::from_secs(reconnect_delay);
    if !connected {
        reconnect_delay = (reconnect_delay * 2).min(15);
    }

    loop {
        if (!wifi.is_connected() || !stack.is_config_up()) && Instant::now() >= next_reconnect {
            tx_idx = (tx_idx + 1) % TX_LEVELS.len();
            let connected =
                connect_candidates(&mut wifi, stack, TX_LEVELS[tx_idx], &mut last_present_ssid)
                    .await;
            WIFI_STATUS.store(if connected { 1 } else { 2 }, Ordering::Relaxed);
            if connected {
                reconnect_delay = 2;
            }
            next_reconnect = Instant::now() + EmbassyDuration::from_secs(reconnect_delay);
            if !connected {
                reconnect_delay = (reconnect_delay * 2).min(15);
            }
        }

        let wait = if !wifi.is_connected() || !stack.is_config_up() {
            EmbassyDuration::from_millis(500)
        } else {
            EmbassyDuration::from_secs(2)
        };
        match select(
            WIFI_WAKE.wait(),
            select(SENSOR_CHANNEL.receive(), Timer::after(wait)),
        )
        .await
        {
            Either::First(()) => {
                uart_println(format_args!("wifi: config changed, reconnecting"));
                let _ = wifi.disconnect_async().await;
                WIFI_STATUS.store(2, Ordering::Relaxed);
                last_present_ssid = None;
                tx_idx = 0;
                reconnect_delay = 2;
                next_reconnect = Instant::now();
            }
            Either::Second(Either::First(payload)) => {
                if stack.is_config_up() {
                    match socket
                        .send_to(payload.as_bytes(), (Ipv4Address::BROADCAST, UDP_PORT))
                        .await
                    {
                        Ok(()) => {
                            if !audio::is_playing() {
                                uart_println(format_args!(
                                    "wifi: udp broadcast sent ({} bytes)",
                                    payload.len()
                                ));
                            }
                        }
                        Err(error) => uart_println(format_args!("wifi: udp error: {:?}", error)),
                    }
                }
            }
            Either::Second(Either::Second(())) => {}
        }
    }
}

fn publish_sensor_payload() {
    let outdoor = LAST_OUTDOOR_TEMP.lock(|cell| cell.get());
    let indoor_temp = LAST_AHT_TEMP.lock(|cell| cell.get()).unwrap_or(0.0);
    let indoor_humidity = LAST_AHT_HUMIDITY.lock(|cell| cell.get()).unwrap_or(0.0);
    let pressure = LAST_PRESSURE_HPA.lock(|cell| cell.get()).unwrap_or(0.0);

    let valid = (-40.0..=85.0).contains(&indoor_temp)
        && (1.0..=100.0).contains(&indoor_humidity)
        && (850.0..=1100.0).contains(&pressure);
    if !valid {
        return;
    }

    let reset_code = esp_hal::system::reset_reason()
        .map(|reason| reason as u8)
        .unwrap_or(0);
    let mut payload = String::new();
    let written = if let Some(outdoor) = outdoor {
        write!(
            payload,
            r#"SENSOR_JSON:{{"outdoor":{{"temperature_c":{:.1}}},"indoor":{{"temperature_c":{:.1},"relative_humidity_pct":{:.1},"pressure_hpa":{:.1}}},"reset":{}}}"#,
            outdoor, indoor_temp, indoor_humidity, pressure, reset_code
        )
    } else {
        write!(
            payload,
            r#"SENSOR_JSON:{{"outdoor":null,"indoor":{{"temperature_c":{:.1},"relative_humidity_pct":{:.1},"pressure_hpa":{:.1}}},"reset":{}}}"#,
            indoor_temp, indoor_humidity, pressure, reset_code
        )
    };
    if written.is_ok() {
        let report_count = REPORT_COUNTER
            .fetch_add(1, Ordering::Relaxed)
            .wrapping_add(1);
        if report_count.is_multiple_of(5) {
            uart_println(format_args!("{}", payload));
        }
        let _ = SENSOR_CHANNEL.try_send(payload);
    }
}

#[embassy_executor::task]
async fn sensor_task(
    mut i2c: I2c<'static, esp_hal::Blocking>,
    mut wire: Flex<'static>,
    mut delay: Delay,
    bmp_cal: Option<Bmp280Cal>,
) -> ! {
    let mut next_sensor_report = Instant::now();
    let mut ds_next_conversion = Instant::now();
    let mut ds_conversion_started: Option<Instant> = None;

    loop {
        let now = Instant::now();

        if now >= next_sensor_report {
            let config = config_snapshot();
            if let Some(cal) = bmp_cal.as_ref() {
                match read_bmp280(&mut i2c, BMP280_ADDR, cal).await {
                    Ok((pressure, temp)) if (850.0..=1100.0).contains(&pressure) => {
                        LAST_BMP_TEMP.lock(|t| t.set(Some(config.calibrated_indoor_temp(temp))));
                        let road_temp = pressure_reference_temp(&config);
                        let value = calibrated_pressure(&config, Some(pressure), road_temp)
                            .unwrap_or(pressure);
                        LAST_PRESSURE_HPA.lock(|p| p.set(Some(value)));
                    }
                    Ok((pressure, temp)) => {
                        uart_println(format_args!("bmp280 out of range pressure={:.1}", pressure));
                        LAST_BMP_TEMP.lock(|t| t.set(Some(config.calibrated_indoor_temp(temp))));
                    }
                    Err(error) => uart_println(format_args!("bmp280 error: {:?}", error)),
                }
            }

            Timer::after(EmbassyDuration::from_millis(20)).await;

            match read_aht20(&mut i2c).await {
                Ok((temp, humidity)) => {
                    if (-40.0..=85.0).contains(&temp) && (1.0..=100.0).contains(&humidity) {
                        LAST_AHT_TEMP.lock(|t| t.set(Some(config.calibrated_indoor_temp(temp))));
                        LAST_AHT_HUMIDITY
                            .lock(|h| h.set(Some(config.calibrated_indoor_humidity(humidity))));
                    }
                }
                Err(error) => uart_println(format_args!("aht20 error: {:?}", error)),
            }

            publish_sensor_payload();
            next_sensor_report = now + EmbassyDuration::from_secs(2);
        }

        if ds_conversion_started.is_none() && now >= ds_next_conversion {
            match ds18b20_start_conversion(&mut wire, &mut delay) {
                Ok(()) => ds_conversion_started = Some(Instant::now()),
                Err(error) => {
                    let (failures, total, pct) = onewire_failure_pct();
                    uart_println(format_args!(
                        "ds18b20 start error: {:?} (1wire fails={}/{} {:.2}%)",
                        error, failures, total, pct
                    ));
                }
            }
            ds_next_conversion = now + EmbassyDuration::from_secs(2);
        }

        if let Some(started) = ds_conversion_started {
            if started.elapsed() >= EmbassyDuration::from_millis(800) {
                let mut result = ds18b20_read_temperature(&mut wire, &mut delay);
                if result.is_err() {
                    delay.delay_micros(200);
                    result = ds18b20_read_temperature(&mut wire, &mut delay);
                }
                match result {
                    Ok(temp) if temp != 85.0 => LAST_OUTDOOR_TEMP
                        .lock(|t| t.set(Some(config_snapshot().calibrated_outdoor_temp(temp)))),
                    Ok(_) => {}
                    Err(error) => {
                        let (failures, total, pct) = onewire_failure_pct();
                        uart_println(format_args!(
                            "ds18b20 error: {:?} (1wire fails={}/{} {:.2}%)",
                            error, failures, total, pct
                        ));
                    }
                }
                ds_conversion_started = None;
            }
        }

        Timer::after(EmbassyDuration::from_millis(10)).await;
    }
}

#[embassy_executor::task]
async fn time_weather_task(stack: Stack<'static>) -> ! {
    let retry_delays = [10u64, 20, 30, 60];
    let mut retry_index = 0usize;
    let mut reason = "boot";

    loop {
        while !stack.is_config_up() {
            Timer::after(EmbassyDuration::from_secs(1)).await;
        }

        if now_unix().is_none() {
            if let Some(unix) = sntp_sync(&stack).await {
                TIME_SYNC.lock(|cell| {
                    cell.set(Some(TimeSync {
                        unix_seconds: unix,
                        synced_at: Instant::now(),
                    }))
                });
            }
        }

        let config = config_snapshot();
        if let Some(age) = forecast_cache_age_secs() {
            uart_println(format_args!("weather: cache age={age}s"));
        }
        uart_println(format_args!("weather: fetch start reason={reason}"));
        WEATHER_REFRESHING.store(true, Ordering::Relaxed);

        let fetched = fetch_forecast(stack, now_unix().unwrap_or(0), &config).await;
        let snapshot = match fetched {
            Ok(snapshot) => snapshot,
            Err(error) => {
                WEATHER_REFRESHING.store(false, Ordering::Relaxed);
                let retry = retry_delays[retry_index.min(retry_delays.len() - 1)];
                retry_index += 1;
                uart_println(format_args!(
                    "weather: fetch err error={error:?} retry_in={retry}s"
                ));
                select(
                    Timer::after(EmbassyDuration::from_secs(retry)),
                    WEATHER_WAKE.wait(),
                )
                .await;
                reason = "retry";
                continue;
            }
        };

        let effective_unix = now_unix().unwrap_or(0);
        let fetched_at = DateTime::<Utc>::from_timestamp(effective_unix as i64, 0)
            .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
        let previous_meta = FORECAST_VIEW
            .lock(|cell| cell.get())
            .map(|view| (view.outdoor_aqi_eu, view.outdoor_kp_index))
            .unwrap_or((None, None));
        let raw_outdoor = LAST_OUTDOOR_TEMP.lock(|cell| cell.get());
        let outdoor_c = if config.outdoor_sensor_installed {
            raw_outdoor
        } else {
            snapshot
                .current_hour(fetched_at)
                .and_then(|hour| hour.temperature_c)
        };
        let mut view = fill_forecast_view(
            &snapshot,
            fetched_at,
            outdoor_c,
            config.utc_offset_seconds,
            config.outdoor_sensor_installed,
        );
        drop(snapshot);

        // Свежий прогноз применяется сразу, не дожидаясь AQI и NOAA Kp.
        FORECAST_VIEW.lock(|cell| cell.set(Some(view)));
        persist_forecast_cache(&view, effective_unix, &config);
        uart_println(format_args!(
            "weather: fetch ok hours={} days={}",
            view.hourly_len, view.daily_len
        ));

        match fetch_european_aqi_with_retry(stack, &config).await {
            Ok(aqi) => {
                view.outdoor_aqi_eu = Some(aqi);
                uart_println(format_args!("weather: AQI european={aqi}"));
            }
            Err(error) => {
                view.outdoor_aqi_eu = previous_meta.0;
                uart_println(format_args!("weather: AQI unavailable error={:?}", error));
            }
        }
        match fetch_noaa_kp_with_retry(stack).await {
            Ok(kp) => {
                view.outdoor_kp_index = Some(kp);
                uart_println(format_args!("weather: Kp index={kp:.2}"));
            }
            Err(error) => {
                view.outdoor_kp_index = previous_meta.1;
                uart_println(format_args!("weather: Kp unavailable error={:?}", error));
            }
        }
        FORECAST_VIEW.lock(|cell| cell.set(Some(view)));
        persist_forecast_cache(&view, effective_unix, &config);
        uart_println(format_args!(
            "weather: forecast updated hours={} days={} aqi={} kp={:?}",
            view.hourly_len,
            view.daily_len,
            view.outdoor_aqi_eu
                .map(|value| value as u32)
                .unwrap_or(u32::MAX),
            view.outdoor_kp_index,
        ));
        WEATHER_REFRESHING.store(false, Ordering::Relaxed);
        retry_index = 0;
        select(
            Timer::after(EmbassyDuration::from_secs(3_600)),
            WEATHER_WAKE.wait(),
        )
        .await;
        reason = "timer";
    }
}

async fn sntp_sync(stack: &Stack<'static>) -> Option<u64> {
    for hostname in [
        "ntp.msk-ix.ru",
        "ru.pool.ntp.org",
        "pool.ntp.org",
        "time.google.com",
    ] {
        let Ok(addresses) = stack.dns_query(hostname, DnsQueryType::A).await else {
            continue;
        };
        let Some(ip) = addresses.first().copied() else {
            continue;
        };

        let mut rx_meta = [PacketMetadata::EMPTY; 2];
        let mut rx_buf = [0u8; 64];
        let mut recv_buf = [0u8; 64];
        let mut tx_meta = [PacketMetadata::EMPTY; 2];
        let mut tx_buf = [0u8; 64];
        let mut socket =
            UdpSocket::new(*stack, &mut rx_meta, &mut rx_buf, &mut tx_meta, &mut tx_buf);
        if socket.bind(0).is_err() {
            continue;
        }

        let mut request = [0u8; 48];
        request[0] = 0x1B;
        if socket
            .send_to(&request, IpEndpoint::new(ip, 123))
            .await
            .is_err()
        {
            continue;
        }

        match select(
            socket.recv_from(&mut recv_buf),
            Timer::after(EmbassyDuration::from_secs(4)),
        )
        .await
        {
            Either::First(Ok((n, _endpoint))) if n >= 48 => {
                let seconds =
                    u32::from_be_bytes([recv_buf[40], recv_buf[41], recv_buf[42], recv_buf[43]]);
                return Some(seconds.saturating_sub(2_208_988_800).into());
            }
            _ => continue,
        }
    }
    None
}

async fn tcp_write_all(socket: &mut TcpSocket<'_>, mut data: &[u8]) -> Result<(), &'static str> {
    while !data.is_empty() {
        let written = socket.write(data).await.map_err(|_| "tcp write error")?;
        if written == 0 {
            return Err("tcp write zero");
        }
        data = &data[written..];
    }
    Ok(())
}

fn build_narodmon_payload(
    mac: &str,
    device_name: &str,
    indoor_c: Option<f32>,
    outdoor_c: Option<f32>,
    humidity_pct: Option<f32>,
    pressure_hpa: Option<f32>,
) -> Option<String> {
    let safe_name: String = device_name
        .chars()
        .filter(|&c| c != '#' && c != '\r' && c != '\n')
        .take(24)
        .collect();
    let name = if safe_name.is_empty() {
        "MeteoS3"
    } else {
        safe_name.as_str()
    };

    let mut payload = format!("#{mac}#{name}\n");
    let mut sensors = 0u8;

    if let Some(t) = indoor_c.filter(|v| (-40.0..=85.0).contains(v)) {
        let _ = writeln!(payload, "#T1#{t:.1}#Дом");
        sensors += 1;
    }
    if let Some(t) = outdoor_c.filter(|v| (-60.0..=85.0).contains(v)) {
        let _ = writeln!(payload, "#T2#{t:.1}#Улица");
        sensors += 1;
    }
    if let Some(h) = humidity_pct.filter(|v| (1.0..=100.0).contains(v)) {
        let _ = writeln!(payload, "#H1#{h:.1}#Влажность");
        sensors += 1;
    }
    if let Some(p) = pressure_hpa.filter(|v| (850.0..=1100.0).contains(v)) {
        let _ = writeln!(payload, "#P1#{p:.1}#Давление");
        sensors += 1;
    }

    if sensors == 0 {
        return None;
    }
    payload.push_str("##\n");
    Some(payload)
}

async fn send_narodmon(stack: Stack<'static>, payload: &str) -> Result<String, &'static str> {
    let addresses = with_timeout(
        EmbassyDuration::from_secs(6),
        stack.dns_query("narodmon.ru", DnsQueryType::A),
    )
    .await
    .ok_or("DNS timeout")?
    .map_err(|_| "DNS error")?;
    let ip = *addresses.first().ok_or("no DNS addr")?;

    let mut rx_buf = vec![0u8; 256];
    let mut tx_buf = vec![0u8; 512];
    let mut socket = TcpSocket::new(stack, &mut rx_buf, &mut tx_buf);
    socket.set_timeout(Some(EmbassyDuration::from_secs(8)));
    with_timeout(
        EmbassyDuration::from_secs(8),
        socket.connect(IpEndpoint::new(ip, 8283)),
    )
    .await
    .ok_or("connect timeout")?
    .map_err(|_| "connect error")?;

    tcp_write_all(&mut socket, payload.as_bytes()).await?;
    socket.flush().await.map_err(|_| "flush error")?;

    let mut reply = [0u8; 128];
    let reply_text =
        match with_timeout(EmbassyDuration::from_secs(5), socket.read(&mut reply)).await {
            Some(Ok(n)) if n > 0 => core::str::from_utf8(&reply[..n])
                .unwrap_or("OK")
                .trim()
                .into(),
            _ => String::from("OK"),
        };
    socket.abort();
    Ok(reply_text)
}

#[embassy_executor::task]
async fn narodmon_task(stack: Stack<'static>) -> ! {
    let mut last_ok_at: Option<Instant> = None;

    loop {
        let config = config_snapshot();
        if !config.narodmon_enabled {
            set_narodmon_status("выкл");
            NARODMON_WAKE.wait().await;
            continue;
        }

        if !stack.is_config_up() {
            set_narodmon_status("нет сети");
            select(
                Timer::after(EmbassyDuration::from_secs(5)),
                NARODMON_WAKE.wait(),
            )
            .await;
            continue;
        }

        let interval = config.narodmon_interval_sec.clamp(300, 3600) as u64;
        if let Some(prev) = last_ok_at {
            let elapsed = prev.elapsed().as_secs();
            if elapsed < interval {
                let wait_secs = interval - elapsed;
                select(
                    Timer::after(EmbassyDuration::from_secs(wait_secs)),
                    NARODMON_WAKE.wait(),
                )
                .await;
                continue;
            }
        }

        let mac = station_mac_hex(stack);
        let indoor_c = LAST_AHT_TEMP.lock(|cell| cell.get());
        let outdoor_c = LAST_OUTDOOR_TEMP.lock(|cell| cell.get());
        let humidity_pct = LAST_AHT_HUMIDITY.lock(|cell| cell.get());
        let pressure_hpa = LAST_PRESSURE_HPA.lock(|cell| cell.get());

        if let Some(payload) = build_narodmon_payload(
            &mac,
            &config.narodmon_device_name,
            indoor_c,
            outdoor_c,
            humidity_pct,
            pressure_hpa,
        ) {
            match send_narodmon(stack, &payload).await {
                Ok(reply) => {
                    last_ok_at = Some(Instant::now());
                    set_narodmon_status(&reply);
                    uart_println(format_args!("narodmon: sent mac={mac} reply='{reply}'"));
                }
                Err(error) => {
                    set_narodmon_status(error);
                    uart_println(format_args!("narodmon: send failed: {error}"));
                    select(
                        Timer::after(EmbassyDuration::from_secs(60)),
                        NARODMON_WAKE.wait(),
                    )
                    .await;
                    continue;
                }
            }
        } else {
            set_narodmon_status("нет данных датчиков");
            select(
                Timer::after(EmbassyDuration::from_secs(15)),
                NARODMON_WAKE.wait(),
            )
            .await;
            continue;
        }

        select(
            Timer::after(EmbassyDuration::from_secs(interval)),
            NARODMON_WAKE.wait(),
        )
        .await;
    }
}

fn is_chunked(headers: &[u8]) -> bool {
    headers.split(|byte| *byte == b'\n').any(|line| {
        let lower: Vec<u8> = line
            .iter()
            .copied()
            .map(|byte| {
                if byte.is_ascii_uppercase() {
                    byte + 32
                } else {
                    byte
                }
            })
            .collect();
        lower.starts_with(b"transfer-encoding:")
            && lower.windows(7).any(|window| window == b"chunked")
    })
}

fn content_length(headers: &[u8]) -> Option<usize> {
    for line in headers.split(|byte| *byte == b'\n') {
        let lower: Vec<u8> = line
            .iter()
            .copied()
            .map(|byte| byte.to_ascii_lowercase())
            .collect();
        if let Some(colon) = lower.iter().position(|byte| *byte == b':') {
            if &lower[..colon] == b"content-length" {
                let text = core::str::from_utf8(&line[colon + 1..]).ok()?;
                return text.trim().parse().ok();
            }
        }
    }
    None
}

fn parse_http_date_unix(headers: &[u8]) -> Option<u64> {
    for line in headers.split(|byte| *byte == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        let Some(colon) = line.iter().position(|byte| *byte == b':') else {
            continue;
        };
        if !line[..colon].eq_ignore_ascii_case(b"date") {
            continue;
        }
        let value = core::str::from_utf8(&line[colon + 1..]).ok()?.trim();
        let mut parts = value.split_whitespace();
        let _weekday = parts.next()?;
        let day: u32 = parts.next()?.parse().ok()?;
        let month = match parts.next()? {
            "Jan" => 1,
            "Feb" => 2,
            "Mar" => 3,
            "Apr" => 4,
            "May" => 5,
            "Jun" => 6,
            "Jul" => 7,
            "Aug" => 8,
            "Sep" => 9,
            "Oct" => 10,
            "Nov" => 11,
            "Dec" => 12,
            _ => return None,
        };
        let year: i32 = parts.next()?.parse().ok()?;
        let mut hms = parts.next()?.split(':');
        let hour: u32 = hms.next()?.parse().ok()?;
        let minute: u32 = hms.next()?.parse().ok()?;
        let second: u32 = hms.next()?.parse().ok()?;
        let dt = chrono::NaiveDate::from_ymd_opt(year, month, day)?
            .and_hms_opt(hour, minute, second)?
            .and_utc();
        return u64::try_from(dt.timestamp()).ok();
    }
    None
}

fn response_complete(response: &[u8]) -> bool {
    let Some(body_start) = response.windows(4).position(|window| window == b"\r\n\r\n") else {
        return false;
    };
    let headers = &response[..body_start];
    let body = &response[body_start + 4..];
    if is_chunked(headers) {
        body.windows(5).any(|window| window == b"0\r\n\r\n") || body.starts_with(b"0\r\n\r\n")
    } else if let Some(length) = content_length(headers) {
        body.len() >= length
    } else {
        false
    }
}

fn decode_chunked_in_place(buf: &mut Vec<u8>, body_start: usize) -> bool {
    let mut pos = body_start;
    let mut out_pos = 0usize;
    while pos < buf.len() {
        let mut line_end = pos;
        while line_end < buf.len() && buf[line_end] != b'\r' {
            line_end += 1;
        }
        if line_end == buf.len() {
            return false;
        }
        let size_str = match core::str::from_utf8(&buf[pos..line_end]) {
            Ok(size_str) => size_str,
            Err(_) => return false,
        };
        let size = match usize::from_str_radix(size_str.trim(), 16) {
            Ok(size) => size,
            Err(_) => return false,
        };
        pos = line_end + 2;
        if size == 0 {
            break;
        }
        if size > buf.len().saturating_sub(pos) {
            return false;
        }
        buf.copy_within(pos..pos + size, out_pos);
        out_pos += size;
        pos += size + 2;
    }
    buf.truncate(out_pos);
    true
}

fn finalize_http_response(mut response: Vec<u8>) -> Result<Vec<u8>, &'static str> {
    let body_start = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .ok_or("no http headers")?;
    if now_unix().is_none() {
        if let Some(unix) = parse_http_date_unix(&response[..body_start]) {
            TIME_SYNC.lock(|cell| {
                cell.set(Some(TimeSync {
                    unix_seconds: unix,
                    synced_at: Instant::now(),
                }))
            });
            uart_println(format_args!("time: synced from HTTP Date unix={unix}"));
        }
    }
    if is_chunked(&response[..body_start]) {
        if !decode_chunked_in_place(&mut response, body_start + 4) {
            return Err("chunk decode failed");
        }
    } else {
        let body_start = body_start + 4;
        let body_len = response.len() - body_start;
        response.copy_within(body_start.., 0);
        response.truncate(body_len);
    }
    response.shrink_to_fit();
    Ok(response)
}

struct EspRng;

impl RngCore for EspRng {
    fn next_u32(&mut self) -> u32 {
        let mut bytes = [0u8; 4];
        self.fill_bytes(&mut bytes);
        u32::from_le_bytes(bytes)
    }

    fn next_u64(&mut self) -> u64 {
        let mut bytes = [0u8; 8];
        self.fill_bytes(&mut bytes);
        u64::from_le_bytes(bytes)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        esp_hal::rng::Rng::new().read(dest);
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}

impl CryptoRng for EspRng {}

async fn fetch_https_body(
    stack: Stack<'static>,
    host: &str,
    path: &str,
    timeout_secs: u64,
    initial_capacity: usize,
    max_response_bytes: usize,
) -> Result<Vec<u8>, &'static str> {
    let addresses = stack
        .dns_query(host, DnsQueryType::A)
        .await
        .map_err(|_| "dns query failed")?;
    let ip = *addresses.first().ok_or("no dns address")?;

    let mut rx_buf = vec![0u8; 4096];
    let mut tx_buf = vec![0u8; 1024];
    let mut socket = TcpSocket::new(stack, &mut rx_buf, &mut tx_buf);
    socket.set_timeout(Some(EmbassyDuration::from_secs(timeout_secs)));
    socket
        .connect(IpEndpoint::new(ip, 443))
        .await
        .map_err(|_| "tcp connect failed")?;

    let mut read_record = vec![0u8; 16_640];
    let mut write_record = vec![0u8; 2048];
    let config = TlsConfig::new()
        .with_server_name(host)
        .enable_rsa_signatures();
    let mut tls = TlsConnection::new(socket, &mut read_record, &mut write_record);
    let request = format!(
        "GET {path} HTTP/1.1\r\nHost: {host}\r\nUser-Agent: MeteoStation/1.0\r\nAccept: application/json\r\nConnection: close\r\n\r\n"
    );
    let mut response = Vec::with_capacity(initial_capacity);
    let outcome = with_timeout(EmbassyDuration::from_secs(timeout_secs), async {
        tls.open(TlsContext::new(
            &config,
            UnsecureProvider::new::<Aes128GcmSha256>(EspRng),
        ))
        .await
        .map_err(|_| "tls handshake failed")?;
        let mut offset = 0usize;
        while offset < request.len() {
            let written = tls
                .write(&request.as_bytes()[offset..])
                .await
                .map_err(|_| "tls write failed")?;
            if written == 0 {
                return Err("tls write zero");
            }
            offset += written;
        }
        tls.flush().await.map_err(|_| "tls flush failed")?;
        let mut chunk = [0u8; 1024];
        loop {
            match tls.read(&mut chunk).await {
                Ok(0) => break,
                Ok(n) => {
                    response.extend_from_slice(&chunk[..n]);
                    if response.len() > max_response_bytes || response_complete(&response) {
                        break;
                    }
                }
                Err(_) => return Err("tls read failed"),
            }
        }
        Ok(())
    })
    .await;
    drop(tls);
    drop(read_record);
    drop(write_record);
    drop(rx_buf);
    drop(tx_buf);
    match outcome {
        None => return Err("tls timeout"),
        Some(Err(error)) => return Err(error),
        Some(Ok(())) => {}
    }
    if response.len() > max_response_bytes {
        return Err("https response too large");
    }
    finalize_http_response(response)
}

const NOAA_KP_HOST: &str = "services.swpc.noaa.gov";
const NOAA_KP_PATH: &str = "/products/noaa-planetary-k-index.json";
const NOAA_KP_MAX_RESPONSE_BYTES: usize = 8 * 1024;

async fn fetch_noaa_kp_with_retry(stack: Stack<'static>) -> Result<f32, &'static str> {
    let mut last_error = "NOAA Kp unavailable";
    for attempt in 1..=2u8 {
        match fetch_noaa_kp(stack).await {
            Ok(kp) => return Ok(kp),
            Err(error) => {
                last_error = error;
                uart_println(format_args!(
                    "weather: NOAA Kp attempt={attempt} error={error:?}"
                ));
                if attempt < 2 {
                    Timer::after(EmbassyDuration::from_secs(1)).await;
                }
            }
        }
    }
    Err(last_error)
}

async fn fetch_noaa_kp(stack: Stack<'static>) -> Result<f32, &'static str> {
    let body = fetch_https_body(
        stack,
        NOAA_KP_HOST,
        NOAA_KP_PATH,
        8,
        4096,
        NOAA_KP_MAX_RESPONSE_BYTES,
    )
    .await?;
    let kp = parse_planetary_k_index(&body).ok_or("NOAA Kp parse failed")?;
    uart_println(format_args!(
        "weather: NOAA Kp={:.2} response_len={}",
        kp,
        body.len()
    ));
    drop(body);
    Ok(kp)
}

async fn fetch_forecast(
    stack: Stack<'static>,
    unix_seconds: u64,
    config: &StationConfig,
) -> Result<ForecastSnapshot, &'static str> {
    let url = format!(
        "/v1/forecast?latitude={:.6}&longitude={:.6}&elevation={:.1}\
        &past_days=1&forecast_days=7&timeformat=unixtime&timezone=auto\
        &hourly=temperature_2m,relative_humidity_2m,apparent_temperature,precipitation,\
        precipitation_probability,snowfall,weather_code,wind_speed_10m,wind_gusts_10m,\
        pressure_msl,snow_depth,visibility,uv_index\
        &daily=weather_code,temperature_2m_min,temperature_2m_max,precipitation_sum,\
        precipitation_probability_max,snowfall_sum,sunrise,sunset,uv_index_max",
        config.latitude, config.longitude, config.altitude_m
    );
    let body =
        fetch_https_body(stack, "api.open-meteo.com", &url, 15, 16 * 1024, 48 * 1024).await?;
    let fetched_at = DateTime::<Utc>::from_timestamp(now_unix().unwrap_or(unix_seconds) as i64, 0)
        .unwrap_or(DateTime::<Utc>::UNIX_EPOCH);
    let parsed = parse_forecast(&body, fetched_at, "Open-Meteo");
    drop(body);
    parsed.map_err(|_| "forecast parse failed")
}

async fn fetch_european_aqi_with_retry(
    stack: Stack<'static>,
    config: &StationConfig,
) -> Result<u16, &'static str> {
    let mut last_error = "AQI unavailable";
    for attempt in 1..=3u8 {
        match fetch_european_aqi(stack, config).await {
            Ok(aqi) => return Ok(aqi),
            Err(error) => {
                last_error = error;
                uart_println(format_args!(
                    "weather: AQI attempt={attempt} error={error:?}"
                ));
                if attempt < 3 {
                    Timer::after(EmbassyDuration::from_secs(1)).await;
                }
            }
        }
    }
    Err(last_error)
}

async fn fetch_european_aqi(
    stack: Stack<'static>,
    config: &StationConfig,
) -> Result<u16, &'static str> {
    let path = format!(
        "/v1/air-quality?latitude={:.6}&longitude={:.6}&current=european_aqi",
        config.latitude, config.longitude
    );
    let body = fetch_https_body(
        stack,
        "air-quality-api.open-meteo.com",
        &path,
        8,
        1024,
        8 * 1024,
    )
    .await?;
    let parsed = match parse_european_aqi(&body) {
        Some(aqi) => Ok(aqi),
        None => {
            let preview = body.get(..120).unwrap_or(&body);
            uart_println(format_args!(
                "weather: AQI parse failed len={} body={:?}",
                body.len(),
                preview
            ));
            Err("AQI parse failed")
        }
    };
    drop(body);
    parsed
}

fn local_minutes(at: DateTime<Utc>, utc_offset_seconds: i32) -> Option<u16> {
    let seconds = (at.timestamp() + utc_offset_seconds as i64).rem_euclid(86_400);
    Some((seconds / 60) as u16)
}

fn local_date(unix_seconds: i64, utc_offset_seconds: i32) -> Option<chrono::NaiveDate> {
    DateTime::<Utc>::from_timestamp(unix_seconds + utc_offset_seconds as i64, 0)
        .map(|value| value.date_naive())
}

fn fill_forecast_view(
    snapshot: &ForecastSnapshot,
    now: DateTime<Utc>,
    outdoor_c: Option<f32>,
    utc_offset_seconds: i32,
    outdoor_sensor_installed: bool,
) -> ForecastView {
    let mut view = ForecastView::default();
    let now_ts = now.timestamp();
    view.fetched_at_unix = now_ts.max(0) as u64;

    if let Some(current) = snapshot
        .hourly
        .iter()
        .find(|hour| hour.at <= now && now < hour.at + chrono::Duration::hours(1))
    {
        view.outdoor_current_temp_c = current.temperature_c;
        view.outdoor_humidity_pct = current.relative_humidity_pct;
        view.outdoor_wind_ms = current.wind_speed_kmh.map(|value| value / 3.6);
        view.outdoor_gust_ms = current.wind_gusts_kmh.map(|value| value / 3.6);
        view.outdoor_precipitation_mm = current.precipitation_mm;
        view.outdoor_precipitation_probability_pct = current.precipitation_probability_pct;
        view.outdoor_apparent_c = current.apparent_temperature_c;
        view.outdoor_weather_code = current.weather_code;
        view.pressure_msl_reference_hpa =
            current.pressure_msl_hpa.filter(|value| value.is_finite());
        view.outdoor_uv_index = current.uv_index;
        view.outdoor_snow_depth_cm = current.snow_depth_cm;
        view.outdoor_visibility_km = current.visibility_m.map(|value| value / 1000.0);
    }

    let yesterday = now - chrono::Duration::hours(24);
    if let Some(hour) = snapshot
        .hourly
        .iter()
        .min_by_key(|hour| (hour.at.timestamp() - yesterday.timestamp()).unsigned_abs())
    {
        view.yesterday_temperature_c = hour.temperature_c;
    }

    let precip_end = now_ts + 24 * 3_600;
    let mut precip_sum = 0.0f32;
    let mut precip_max_prob = None;
    for hour in snapshot.hourly.iter().filter(|hour| {
        let at = hour.at.timestamp();
        at > now_ts && at <= precip_end
    }) {
        if let Some(value) = hour.precipitation_mm.filter(|value| value.is_finite()) {
            precip_sum += value;
        }
        if let Some(value) = hour
            .precipitation_probability_pct
            .filter(|value| value.is_finite())
        {
            precip_max_prob = Some(precip_max_prob.map_or(value, |max: f32| max.max(value)));
        }
    }
    view.precip_24h_sum_mm = precip_sum;
    view.precip_24h_max_prob_pct = precip_max_prob;
    view.outdoor_kp_index = snapshot.kp_index;

    let mut count = 0usize;
    for hour in snapshot.hourly.iter().filter(|hour| hour.at >= now).take(8) {
        view.hourly[count] = HourlyView {
            at_unix: hour.at.timestamp() as u64,
            temperature_c: hour.temperature_c,
            precipitation_probability_pct: hour.precipitation_probability_pct,
            precipitation_mm: hour.precipitation_mm,
            wind_ms: hour.wind_speed_kmh.map(|value| value / 3.6),
            weather_code: hour.weather_code,
        };
        count += 1;
    }
    view.hourly_len = count as u8;

    let today = local_date(now_ts, utc_offset_seconds);
    let today_day = snapshot.daily.iter().find(|day| Some(day.date) == today);
    if let Some(day) = today_day {
        view.sunrise_minutes = day
            .sunrise
            .and_then(|at| local_minutes(at, utc_offset_seconds));
        view.sunset_minutes = day
            .sunset
            .and_then(|at| local_minutes(at, utc_offset_seconds));
    }
    let current_snowfall = snapshot
        .hourly
        .iter()
        .find(|hour| hour.at <= now && now < hour.at + chrono::Duration::hours(1))
        .and_then(|hour| hour.snowfall_cm);
    view.outdoor_fresh_snow_cm = match (
        today_day.and_then(|day| day.snowfall_sum_cm.filter(|v| v.is_finite())),
        current_snowfall.filter(|v| v.is_finite()),
    ) {
        (Some(day), Some(hour)) => Some(day.max(hour)),
        (Some(day), None) => Some(day),
        (None, Some(hour)) => Some(hour),
        (None, None) => None,
    };

    count = 0;
    for day in snapshot.daily.iter().take(7) {
        let wind_ms = snapshot
            .hourly
            .iter()
            .filter(|hour| local_date(hour.at.timestamp(), utc_offset_seconds) == Some(day.date))
            .filter_map(|hour| hour.wind_speed_kmh)
            .fold(0.0f32, f32::max);
        view.daily[count] = DailyView {
            weekday: day.date.weekday().num_days_from_monday() as u8,
            day: day.date.day() as u8,
            month: day.date.month() as u8,
            temperature_min_c: day.temperature_min_c,
            temperature_max_c: day.temperature_max_c,
            precipitation_probability_pct: day.precipitation_probability_max_pct,
            precipitation_sum_mm: day.precipitation_sum_mm,
            weather_code: day.weather_code,
            wind_ms: if wind_ms > 0.0 {
                Some(wind_ms / 3.6)
            } else {
                None
            },
            sunrise_minutes: day
                .sunrise
                .and_then(|at| local_minutes(at, utc_offset_seconds)),
            sunset_minutes: day
                .sunset
                .and_then(|at| local_minutes(at, utc_offset_seconds)),
            uv_index_max: day.uv_index_max,
        };
        count += 1;
    }
    view.daily_len = count as u8;

    let graph_start = now_ts - 24 * 3_600;
    count = 0;
    let mut hours: Vec<_> = snapshot
        .hourly
        .iter()
        .filter(|hour| {
            let at = hour.at.timestamp();
            at >= graph_start && at <= now_ts
        })
        .collect();
    hours.sort_by_key(|hour| hour.at.timestamp());
    hours.dedup_by_key(|hour| hour.at.timestamp());
    for hour in hours {
        if count >= GRAPH_POINTS {
            break;
        }
        if let Some(value) = hour.temperature_c.filter(|value| value.is_finite()) {
            view.outdoor_graph[count] = GraphPoint {
                at_unix: hour.at.timestamp() as u64,
                value,
            };
            count += 1;
        }
    }
    if count < GRAPH_POINTS {
        let last_unix = if count == 0 {
            i64::MIN
        } else {
            view.outdoor_graph[count - 1].at_unix as i64
        };
        if now_ts.saturating_sub(last_unix) > 600 {
            let current = if outdoor_sensor_installed {
                outdoor_c
            } else {
                view.outdoor_current_temp_c
            };
            if let Some(value) = current.filter(|value| value.is_finite()) {
                view.outdoor_graph[count] = GraphPoint {
                    at_unix: now_ts as u64,
                    value,
                };
                count += 1;
            }
        }
    }
    view.outdoor_graph_len = count as u8;

    count = 0;
    for hour in snapshot
        .hourly
        .iter()
        .filter(|hour| hour.at.timestamp() >= graph_start && hour.at.timestamp() <= now_ts)
    {
        if count >= GRAPH_POINTS {
            break;
        }
        if let Some(value) = hour.pressure_msl_hpa.filter(|value| value.is_finite()) {
            view.pressure_history[count] = GraphPoint {
                at_unix: hour.at.timestamp() as u64,
                value,
            };
            count += 1;
        }
    }
    view.pressure_history_len = count as u8;

    view
}

fn persist_forecast_cache(view: &ForecastView, fetched_at_unix: u64, config: &StationConfig) {
    let pressure_points = view.pressure_history[..view.pressure_history_len as usize].to_vec();
    let cache = storage::CachedForecast::from_view(
        fetched_at_unix,
        config.latitude,
        config.longitude,
        *view,
        pressure_points,
    );
    match storage::save_forecast_cache(&cache) {
        Ok(()) => uart_println(format_args!(
            "storage: forecast cache saved at={}",
            cache.fetched_at_unix
        )),
        Err(error) => uart_println(format_args!(
            "storage: forecast cache save failed: {}",
            error.as_str()
        )),
    }
}

fn seed_pressure_history(
    history: &mut Vec<GraphPoint>,
    forecast: &ForecastView,
    station_hpa: Option<f32>,
) {
    if history.len() >= 24 || forecast.pressure_history_len == 0 {
        return;
    }
    let offset = station_hpa
        .zip(forecast.pressure_msl_reference_hpa)
        .map(|(station, msl)| station - msl)
        .filter(|delta| delta.is_finite());
    let len = forecast.pressure_history_len as usize;
    history.clear();
    for point in &forecast.pressure_history[..len] {
        history.push(GraphPoint {
            at_unix: point.at_unix,
            value: offset.map_or(point.value, |delta| point.value + delta),
        });
    }
    history.sort_by_key(|point| point.at_unix);
    history.dedup_by_key(|point| point.at_unix);
}

fn normalize_history(points: &mut Vec<GraphPoint>) {
    points.retain(|point| point.at_unix > 0 && point.value.is_finite());
    points.sort_by_key(|point| point.at_unix);
    points.dedup_by_key(|point| point.at_unix);
}

fn downsample_history(points: &[GraphPoint], max_points: usize) -> Vec<GraphPoint> {
    if max_points == 0 {
        return Vec::new();
    }
    let points: Vec<GraphPoint> = points
        .iter()
        .copied()
        .filter(|point| point.at_unix > 0)
        .collect();
    if points.len() <= max_points {
        return points;
    }
    let step = points.len().div_ceil(max_points);
    let mut sampled: Vec<GraphPoint> = points.iter().step_by(step).copied().collect();
    if sampled.len() > max_points {
        sampled.truncate(max_points);
    }
    if let Some(last) = points.last() {
        if sampled.last() != Some(last) {
            let index = sampled.len().min(max_points) - 1;
            sampled[index] = *last;
        }
    }
    sampled
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_bootloader_esp_idf::esp_app_desc!();
    esp_alloc::heap_allocator!(#[ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 144 * 1024);
    let peripherals = init(HalConfig::default().with_cpu_clock(CpuClock::_160MHz));
    let mut delay = Delay::new();

    let _uart = Uart::new(
        peripherals.UART0,
        UartConfig::default().with_baudrate(UART_BAUD),
    )
    .unwrap()
    .with_rx(peripherals.GPIO44)
    .with_tx(peripherals.GPIO43);

    uart_println(format_args!(
        "meteo_firmware_s3: start reset={:?}",
        esp_hal::system::reset_reason()
    ));
    uart_println(format_args!(
        "heap: free={} bytes (start)",
        esp_alloc::HEAP.free()
    ));

    storage::init(peripherals.FLASH);
    let (mut config, config_generation) = match storage::load_config() {
        Some((config, generation)) => {
            uart_println(format_args!(
                "storage: config loaded generation={generation} location={}",
                config.location_name
            ));
            (config, Some(generation))
        }
        None => {
            uart_println(format_args!("storage: config default (no valid record)"));
            (default_firmware_config(), None)
        }
    };
    if config.wifi_networks.is_empty() {
        config.wifi_networks = WIFI_NETWORKS
            .iter()
            .filter(|&&(ssid, _)| valid_network(ssid))
            .map(|&(ssid, password)| WifiCredential {
                ssid: String::from(ssid),
                password: String::from(password),
            })
            .collect();
        uart_println(format_args!(
            "storage: wifi networks from build ({} entries)",
            config.wifi_networks.len()
        ));
    }
    for (idx, net) in config.wifi_networks.iter().enumerate() {
        uart_println(format_args!("storage: wifi[{}] ssid='{}'", idx, net.ssid));
    }
    uart_println(format_args!(
        "storage: config generation={:?} screens={} wifi_networks={}",
        config_generation,
        config.enabled_screens.len(),
        config.wifi_networks.len()
    ));
    set_ram_config(config.clone());
    uart_println(format_args!(
        "sensors: outdoor source={}",
        if config.outdoor_sensor_installed {
            "ds18b20"
        } else {
            "forecast"
        }
    ));

    let mut cached_pressure_history = Vec::new();
    if let Some(cache) = storage::load_forecast_cache() {
        if storage::cache_has_same_location(&cache, &config) {
            let fetched_at = cache.fetched_at_unix;
            let (view, pressure) = cache.into_parts();
            FORECAST_VIEW.lock(|cell| cell.set(Some(view)));
            cached_pressure_history = pressure;
            normalize_history(&mut cached_pressure_history);
            uart_println(format_args!(
                "storage: forecast cache loaded fetched_at={} pressure_points={}",
                fetched_at,
                cached_pressure_history.len()
            ));
        } else {
            uart_println(format_args!(
                "storage: forecast cache ignored (location changed)"
            ));
        }
    } else {
        uart_println(format_args!("storage: forecast cache empty"));
    }

    let mut cached_indoor_history = Vec::new();
    if let Some(history) = storage::load_history() {
        let saved_at = history.saved_at_unix;
        if !history.pressure.is_empty() {
            cached_pressure_history = history.pressure;
        }
        normalize_history(&mut cached_pressure_history);
        cached_indoor_history = history.indoor_temp;
        normalize_history(&mut cached_indoor_history);
        uart_println(format_args!(
            "storage: history loaded pressure={} indoor={} saved_at={}",
            cached_pressure_history.len(),
            cached_indoor_history.len(),
            saved_at
        ));
    }

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let software_interrupt = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, software_interrupt.software_interrupt0);

    let mut display = Display::new(
        peripherals.SPI2,
        peripherals.GPIO12,
        peripherals.GPIO11,
        peripherals.GPIO10,
        peripherals.GPIO9,
        peripherals.GPIO21,
        peripherals.LEDC,
        peripherals.GPIO15,
    );
    uart_println(format_args!(
        "heap: free={} bytes (display)",
        esp_alloc::HEAP.free()
    ));
    let mut touch = Touch::new(
        peripherals.SPI3,
        peripherals.GPIO7,
        peripherals.GPIO8,
        peripherals.GPIO13,
        peripherals.GPIO16,
        peripherals.GPIO17,
    );
    let (irq_low, z1, z2, raw_x, raw_y) = touch.probe();
    uart_println(format_args!(
        "touch: probe irq_low={} raw=({}, {}) z1={} z2={}",
        irq_low, raw_x, raw_y, z1, z2
    ));
    let mut ui = UiState::default();
    ui.set_enabled_screens(&config.enabled_screens);
    let touch_cal = touch.calibration();
    uart_println(format_args!(
        "touch: calibration raw_x={}..{} raw_y={}..{} swap={} inv_x={} inv_y={}",
        touch_cal.raw_min_x,
        touch_cal.raw_max_x,
        touch_cal.raw_min_y,
        touch_cal.raw_max_y,
        touch_cal.swap_xy,
        touch_cal.invert_x,
        touch_cal.invert_y
    ));
    uart_println(format_args!("display: ST7796S + XPT2046 ready"));

    let (_, tx_descriptors) =
        esp_hal::dma_circular_descriptors_chunk_size!(0, audio::DMA_TX_BYTES, 2048);
    let i2s = I2s::new(
        peripherals.I2S0,
        peripherals.DMA_CH0,
        I2sConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(audio::SAMPLE_RATE_HZ))
            .with_data_format(DataFormat::Data16Channel16)
            .with_channels(Channels::STEREO),
    )
    .expect("i2s init");
    let i2s = i2s.into_async();
    let i2s_tx = i2s
        .i2s_tx
        .with_bclk(peripherals.GPIO41)
        .with_ws(peripherals.GPIO40)
        .with_dout(peripherals.GPIO42)
        .build(tx_descriptors);
    spawner.spawn(audio::audio_task(i2s_tx).expect("audio task spawn"));
    uart_println(format_args!(
        "audio: I2S0 ready ws=40 bclk=41 dout=42 dma={} chunk={}",
        audio::DMA_TX_BYTES,
        audio::CHUNK_BYTES
    ));

    let mut sda = Flex::new(peripherals.GPIO4);
    let mut scl = Flex::new(peripherals.GPIO5);
    let od_cfg = OutputConfig::default()
        .with_drive_mode(DriveMode::OpenDrain)
        .with_drive_strength(DriveStrength::_40mA)
        .with_pull(Pull::Up);
    let in_cfg = InputConfig::default().with_pull(Pull::Up);
    for pin in [&mut sda, &mut scl] {
        pin.apply_output_config(&od_cfg);
        pin.apply_input_config(&in_cfg);
        pin.set_input_enable(true);
        pin.set_output_enable(true);
        pin.set_high();
    }
    delay.delay_micros(50);
    for _ in 0..9 {
        scl.set_low();
        delay.delay_micros(50);
        scl.set_high();
        delay.delay_micros(50);
    }
    scl.set_low();
    delay.delay_micros(50);
    sda.set_low();
    delay.delay_micros(50);
    scl.set_high();
    delay.delay_micros(50);
    sda.set_high();
    delay.delay_micros(50);
    uart_println(format_args!("i2c: bus recovery done"));

    let mut i2c = I2c::new(
        peripherals.I2C0,
        I2cConfig::default().with_frequency(Rate::from_khz(50)),
    )
    .unwrap()
    .with_sda(sda)
    .with_scl(scl);

    aht20_init(&mut i2c).await;

    let mut chip_id = [0u8; 1];
    if let Err(e) = i2c.write_read(BMP280_ADDR, &[0xD0], &mut chip_id) {
        uart_println(format_args!("bmp280 chip id error: {:?}", e));
    } else {
        uart_println(format_args!("bmp280 chip id: 0x{:02X}", chip_id[0]));
    }

    let bmp_cal = match read_bmp280_calibration(&mut i2c, BMP280_ADDR) {
        Ok(cal) => Some(cal),
        Err(error) => {
            uart_println(format_args!("bmp280 calibration error: {:?}", error));
            None
        }
    };

    if let Err(error) = i2c.write(BMP280_ADDR, &[0xF5, 0xA0]) {
        uart_println(format_args!("bmp280 config error: {:?}", error));
    }
    Timer::after(EmbassyDuration::from_millis(10)).await;
    if let Err(error) = i2c.write(BMP280_ADDR, &[0xF4, 0x27]) {
        uart_println(format_args!("bmp280 ctrl_meas error: {:?}", error));
    }
    Timer::after(EmbassyDuration::from_millis(100)).await;

    let mut wire = Flex::new(peripherals.GPIO6);
    wire.apply_input_config(&InputConfig::default().with_pull(Pull::Up));
    wire.set_input_enable(true);
    wire.apply_output_config(&OutputConfig::default().with_drive_mode(DriveMode::OpenDrain));
    wire.set_output_enable(true);
    wire.set_high();
    delay.delay_micros(100);

    let rmt = Rmt::new(peripherals.RMT, Rate::from_mhz(80)).unwrap();
    let tx_config = TxChannelConfig::default()
        .with_clk_divider(1)
        .with_idle_output_level(Level::Low)
        .with_idle_output(true);
    let mut led48 = Some(
        rmt.channel0
            .configure_tx(&tx_config)
            .unwrap()
            .with_pin(peripherals.GPIO48),
    );
    let mut led38 = Some(
        rmt.channel1
            .configure_tx(&tx_config)
            .unwrap()
            .with_pin(peripherals.GPIO38),
    );
    led_set(&mut led48, &mut led38, (0, 0, 0));

    Timer::after(EmbassyDuration::from_millis(250)).await;

    let startup_ds = read_ds18b20(&mut wire, &mut delay).await;
    let startup_bmp = if let Some(cal) = bmp_cal.as_ref() {
        Some(read_bmp280(&mut i2c, BMP280_ADDR, cal).await)
    } else {
        None
    };
    Timer::after(EmbassyDuration::from_millis(20)).await;
    let startup_aht = read_aht20(&mut i2c).await;
    let startup_aht_values = startup_aht.as_ref().ok().copied();
    let startup_outdoor = calibrated_outdoor(&config, startup_ds.ok());
    let startup_indoor_temp = calibrated_indoor(
        &config,
        startup_aht_values.map(|(temperature, _)| temperature),
    );
    let startup_indoor_humidity =
        calibrated_humidity(&config, startup_aht_values.map(|(_, humidity)| humidity));
    let startup_pressure_raw = startup_bmp
        .as_ref()
        .and_then(|result| result.as_ref().ok())
        .map(|(pressure, _)| *pressure);
    let startup_unix = now_unix();
    let startup_stored_forecast = FORECAST_VIEW.lock(|cell| cell.get());
    let startup_raw_forecast = startup_stored_forecast.unwrap_or_default();
    let startup_expired = forecast_view_expired(&startup_raw_forecast, startup_unix);
    let startup_pressure_ref = if config.outdoor_sensor_installed {
        startup_outdoor
    } else if startup_expired {
        None
    } else {
        startup_raw_forecast.outdoor_current_temp_c
    };
    let startup_pressure = calibrated_pressure(&config, startup_pressure_raw, startup_pressure_ref);

    if let Some(temp) = startup_outdoor {
        LAST_OUTDOOR_TEMP.lock(|cell| cell.set(Some(temp)));
    }
    if let Some(temp) = startup_indoor_temp {
        LAST_AHT_TEMP.lock(|cell| cell.set(Some(temp)));
    }
    if let Some(humidity) = startup_indoor_humidity {
        LAST_AHT_HUMIDITY.lock(|cell| cell.set(Some(humidity)));
    }
    if let Some(pressure) = startup_pressure {
        LAST_PRESSURE_HPA.lock(|cell| cell.set(Some(pressure)));
    }

    let boot_render_start = Instant::now();
    uart_println(format_args!(
        "ui: switch boot -> {} start",
        screen_title(ui.screen)
    ));
    let stored_forecast = FORECAST_VIEW.lock(|cell| cell.get());
    let forecast_expired =
        forecast_view_expired(&stored_forecast.unwrap_or_default(), startup_unix);
    let forecast_loaded = stored_forecast.is_some() && !forecast_expired;
    let forecast = if forecast_expired {
        ForecastView::default()
    } else {
        stored_forecast.unwrap_or_default()
    };
    let startup_display_outdoor = effective_outdoor_c(&config, startup_outdoor, &forecast);
    display
        .render(
            &ui,
            &UiData {
                config: &config,
                config_revision: config_revision(),
                current_brightness: 15,
                outdoor_c: startup_display_outdoor,
                indoor_c: startup_indoor_temp,
                indoor_humidity_pct: startup_indoor_humidity,
                pressure_hpa: startup_pressure,
                wifi_status: 0,
                unix_seconds: now_unix(),
                pressure_history: &cached_pressure_history,
                indoor_temp_history: &cached_indoor_history,
                wifi_ip: None,
                forecast_loaded,
                weather_refreshing: WEATHER_REFRESHING.load(Ordering::Relaxed),
                forecast: &forecast,
                active_photo_slot: None,
                photo_revision: 0,
            },
        )
        .await;
    uart_println(format_args!(
        "ui: switch boot -> {} done ({} ms)",
        screen_title(ui.screen),
        boot_render_start.elapsed().as_millis()
    ));

    let outdoor_ok = startup_ds.is_ok();
    let indoor_ok = startup_aht_values
        .map(|(t, h)| (-40.0..=85.0).contains(&t) && (1.0..=100.0).contains(&h))
        .unwrap_or(false);
    let pressure_ok = startup_bmp
        .as_ref()
        .and_then(|res| res.as_ref().ok())
        .map(|(p, _)| *p >= 850.0 && *p <= 1100.0)
        .unwrap_or(false);

    uart_println(format_args!(
        "led: stage1 outdoor={} indoor={} pressure={}",
        outdoor_ok, indoor_ok, pressure_ok
    ));
    if outdoor_ok && indoor_ok && pressure_ok {
        led_set(&mut led48, &mut led38, (0, 24, 24));
        Timer::after(EmbassyDuration::from_millis(300)).await;
    } else {
        led_blink(&mut led48, &mut led38, (30, 20, 0), 300, 300, 3000).await;
    }
    led_set(&mut led48, &mut led38, (0, 0, 0));
    uart_println(format_args!("led: stage1 done"));

    uart_println(format_args!("wifi: init radio"));
    let mut wifi = WifiController::new(peripherals.WIFI, Default::default()).unwrap();
    match wifi.set_power_saving(PowerSaveMode::None) {
        Ok(()) => uart_println(format_args!("wifi: power_saving=off")),
        Err(error) => uart_println(format_args!(
            "wifi: set_power_saving(None) failed: {:?}",
            error
        )),
    }
    uart_println(format_args!(
        "heap: free={} bytes (wifi radio)",
        esp_alloc::HEAP.free()
    ));
    if let Err(error) = wifi.set_max_tx_power(WIFI_MAX_TX_POWER) {
        uart_println(format_args!("wifi: set_max_tx_power failed: {:?}", error));
    }
    Timer::after(EmbassyDuration::from_millis(250)).await;
    uart_println(format_args!("wifi: radio ready"));
    let interface = Interface::station();
    static NET_RESOURCES: StaticCell<StackResources<24>> = StaticCell::new();
    let (stack, runner) = embassy_net::new(
        interface,
        embassy_net::Config::dhcpv4(Default::default()),
        NET_RESOURCES.init(StackResources::new()),
        0x1234_5678_9abc_def0,
    );
    spawner.spawn(net_task(runner).unwrap());
    spawner.spawn(wifi_task(wifi, stack).unwrap());
    spawner.spawn(time_weather_task(stack).unwrap());
    let wifi_wait_start = Instant::now();
    let mut blue_on = true;
    while WIFI_STATUS.load(Ordering::Relaxed) == 0
        && wifi_wait_start.elapsed() < EmbassyDuration::from_secs(25)
    {
        led_set(
            &mut led48,
            &mut led38,
            if blue_on { (0, 0, 30) } else { (0, 0, 0) },
        );
        Timer::after(EmbassyDuration::from_millis(200)).await;
        blue_on = !blue_on;
    }
    uart_println(format_args!(
        "heap: free={} bytes (wifi first result status={})",
        esp_alloc::HEAP.free(),
        WIFI_STATUS.load(Ordering::Relaxed)
    ));
    spawner.spawn(sensor_task(i2c, wire, delay, bmp_cal).expect("sensor task spawn"));
    spawner.spawn(web::web_server_task(stack).expect("web worker 1 spawn"));
    spawner.spawn(web::web_server_task(stack).expect("web worker 2 spawn"));
    spawner.spawn(web::web_server_task(stack).expect("web worker 3 spawn"));
    spawner.spawn(narodmon_task(stack).expect("narodmon task spawn"));
    uart_println(format_args!(
        "sensor: task started after first wifi attempt; web workers=3"
    ));

    let wifi_ok = WIFI_STATUS.load(Ordering::Relaxed) == 1;
    led_set(
        &mut led48,
        &mut led38,
        if wifi_ok { (0, 30, 0) } else { (30, 0, 0) },
    );
    let mut status_led_until = Some(Instant::now() + EmbassyDuration::from_secs(2));
    let initial_brightness = brightness_for_config(&config_snapshot(), now_unix());
    let start_brightness = 15i16;
    let target_brightness = initial_brightness as i16;
    for step in 0..=10i16 {
        let percent = start_brightness + (target_brightness - start_brightness) * step / 10;
        display.set_brightness(percent.clamp(0, 100) as u8);
        Timer::after(EmbassyDuration::from_millis(20)).await;
    }
    let mut last_brightness = initial_brightness;
    let mut last_config_revision = config_revision();
    let mut last_local_hour = local_hour(&config_snapshot(), now_unix());
    uart_println(format_args!(
        "display: backlight {}% after first wifi attempt",
        initial_brightness
    ));

    let mut photo_slots: Vec<u8> = storage::list_photos()
        .into_iter()
        .map(|meta| meta.slot)
        .collect();
    let mut last_photo_revision = photo_revision();
    let mut active_photo_idx: usize = 0;
    let mut next_slide = Instant::now()
        + EmbassyDuration::from_secs(config_snapshot().slideshow_interval_sec.max(3) as u64);
    uart_println(format_args!(
        "storage: photos loaded count={}",
        photo_slots.len()
    ));

    let mut next_render = Instant::now();
    let mut next_animation = Instant::now();
    let mut next_pressure_history = Instant::now();
    let mut next_history_save = Instant::now() + EmbassyDuration::from_secs(900);
    let mut pressure_history: Vec<GraphPoint> = cached_pressure_history;
    let mut indoor_temp_history: Vec<GraphPoint> = cached_indoor_history;
    let mut summary_until: Option<Instant> = None;
    let mut summary_audio_base_seq = audio::done_seq();
    let mut pending_switch: Option<(&'static str, &'static str)> = None;

    loop {
        let now = Instant::now();

        if status_led_until.is_some_and(|deadline| now >= deadline) {
            led_set(&mut led48, &mut led38, (0, 0, 0));
            status_led_until = None;
        }

        if let Some(event) = touch.poll() {
            match event {
                TouchEvent::Tap(point) => {
                    uart_println(format_args!(
                        "touch: tap raw=({}, {}) px=({}, {}) z1={} z2={}",
                        point.raw_x, point.raw_y, point.x, point.y, point.z1, point.z2
                    ));
                    let previous = ui.screen;
                    match ui.handle_touch(point.x, point.y) {
                        TouchAction::ScreenChanged(to) => {
                            let from = screen_title(previous);
                            let to = screen_title(to);
                            uart_println(format_args!("touch: action=screen {} -> {}", from, to));
                            uart_println(format_args!("ui: switch {} -> {} start", from, to));
                            pending_switch = Some((from, to));
                            next_render = now;
                            if ui.screen == core_logic::screen::ScreenId::Slideshow {
                                next_slide = now
                                    + EmbassyDuration::from_secs(
                                        config_snapshot().slideshow_interval_sec.max(3) as u64,
                                    );
                            }
                        }
                        TouchAction::SummaryToggled(on) => {
                            uart_println(format_args!(
                                "touch: action=summary {}",
                                if on { "on" } else { "off" }
                            ));
                            if on {
                                let config = config_snapshot();
                                let forecast =
                                    FORECAST_VIEW.lock(|cell| cell.get()).unwrap_or_default();
                                let speech = build_weather_summary(&build_summary_input(
                                    &config,
                                    &forecast,
                                    &pressure_history,
                                ));
                                uart_println(format_args!(
                                    "voice: summary started items={}",
                                    speech.len()
                                ));
                                summary_audio_base_seq = audio::done_seq();
                                if speech.is_empty() {
                                    audio::request_test_chime();
                                } else {
                                    audio::request_summary(speech);
                                }
                                summary_until = Some(now + EmbassyDuration::from_secs(60));
                            } else {
                                audio::request_stop();
                                summary_until = None;
                            }
                            next_render = now;
                        }
                        TouchAction::NextPhoto => {
                            uart_println(format_args!("touch: action=next_photo"));
                            if photo_slots.len() > 1 {
                                active_photo_idx = (active_photo_idx + 1) % photo_slots.len();
                                next_slide = now
                                    + EmbassyDuration::from_secs(
                                        config_snapshot().slideshow_interval_sec.max(3) as u64,
                                    );
                                next_render = now;
                            }
                        }
                        TouchAction::None => {
                            uart_println(format_args!("touch: action=none"));
                        }
                    }
                }
                TouchEvent::SwipeLeft => {
                    let previous = ui.screen;
                    ui.swipe_next();
                    let from = screen_title(previous);
                    let to = screen_title(ui.screen);
                    uart_println(format_args!("touch: action=swipe_left {} -> {}", from, to));
                    uart_println(format_args!("ui: switch {} -> {} start", from, to));
                    pending_switch = Some((from, to));
                    next_render = now;
                    if ui.screen == core_logic::screen::ScreenId::Slideshow {
                        next_slide = now
                            + EmbassyDuration::from_secs(
                                config_snapshot().slideshow_interval_sec.max(3) as u64,
                            );
                    }
                }
                TouchEvent::SwipeRight => {
                    let previous = ui.screen;
                    ui.swipe_previous();
                    let from = screen_title(previous);
                    let to = screen_title(ui.screen);
                    uart_println(format_args!("touch: action=swipe_right {} -> {}", from, to));
                    uart_println(format_args!("ui: switch {} -> {} start", from, to));
                    pending_switch = Some((from, to));
                    next_render = now;
                    if ui.screen == core_logic::screen::ScreenId::Slideshow {
                        next_slide = now
                            + EmbassyDuration::from_secs(
                                config_snapshot().slideshow_interval_sec.max(3) as u64,
                            );
                    }
                }
            }
        }

        if summary_until.is_some_and(|deadline| now >= deadline) && ui.summary_on {
            audio::request_stop();
            ui.summary_on = false;
            summary_until = None;
            uart_println(format_args!("voice: summary timeout"));
            next_render = now;
        }

        if ui.summary_on && !audio::is_playing() && audio::done_seq() != summary_audio_base_seq {
            ui.summary_on = false;
            summary_until = None;
            summary_audio_base_seq = audio::done_seq();
            uart_println(format_args!("voice: summary audio done"));
            next_render = now;
        }

        let live_config = config_snapshot();
        let revision = config_revision();
        let unix = now_unix();
        let hour = local_hour(&live_config, unix);
        if revision != last_config_revision || hour != last_local_hour {
            ui.set_enabled_screens(&live_config.enabled_screens);
            let target = brightness_for_config(&live_config, unix);
            if target != last_brightness {
                display.set_brightness(target);
                last_brightness = target;
                uart_println(format_args!(
                    "display: brightness {}% revision={} hour={:?}",
                    target, revision, hour
                ));
            }
            if revision != last_config_revision {
                uart_println(format_args!(
                    "config: applied revision={} location={} screens={}",
                    revision,
                    live_config.location_name,
                    live_config.enabled_screens.len()
                ));
            }
            last_config_revision = revision;
            last_local_hour = hour;
            next_render = now;
        }

        if photo_revision() != last_photo_revision {
            last_photo_revision = photo_revision();
            photo_slots = storage::list_photos()
                .into_iter()
                .map(|meta| meta.slot)
                .collect();
            if active_photo_idx >= photo_slots.len() {
                active_photo_idx = 0;
            }
            next_slide =
                now + EmbassyDuration::from_secs(live_config.slideshow_interval_sec.max(3) as u64);
            next_render = now;
        }

        if ui.screen == core_logic::screen::ScreenId::Slideshow
            && photo_slots.len() > 1
            && now >= next_slide
        {
            active_photo_idx = (active_photo_idx + 1) % photo_slots.len();
            next_slide =
                now + EmbassyDuration::from_secs(live_config.slideshow_interval_sec.max(3) as u64);
            next_render = now;
        }

        if now >= next_render && !audio::is_playing() {
            next_render = now + EmbassyDuration::from_secs(1);
            let started = Instant::now();
            let debug_render = pending_switch.is_some();
            if debug_render {
                uart_println(format_args!("display: render begin"));
            }
            let stored_forecast = FORECAST_VIEW.lock(|cell| cell.get());
            let forecast_expired =
                forecast_view_expired(&stored_forecast.unwrap_or_default(), unix);
            let forecast_loaded = stored_forecast.is_some() && !forecast_expired;
            let forecast = if forecast_expired {
                ForecastView::default()
            } else {
                stored_forecast.unwrap_or_default()
            };
            let station_hpa = LAST_PRESSURE_HPA.lock(|cell| cell.get());
            seed_pressure_history(&mut pressure_history, &forecast, station_hpa);
            let raw_outdoor = LAST_OUTDOOR_TEMP.lock(|cell| cell.get());
            let display_outdoor = effective_outdoor_c(&live_config, raw_outdoor, &forecast);
            display
                .render(
                    &ui,
                    &UiData {
                        config: &live_config,
                        config_revision: last_config_revision,
                        current_brightness: last_brightness,
                        outdoor_c: display_outdoor,
                        indoor_c: LAST_AHT_TEMP.lock(|cell| cell.get()),
                        indoor_humidity_pct: LAST_AHT_HUMIDITY.lock(|cell| cell.get()),
                        pressure_hpa: LAST_PRESSURE_HPA.lock(|cell| cell.get()),
                        wifi_status: WIFI_STATUS.load(Ordering::Relaxed),
                        unix_seconds: unix,
                        pressure_history: &pressure_history,
                        indoor_temp_history: &indoor_temp_history,
                        wifi_ip: station_ip(stack),
                        forecast_loaded,
                        weather_refreshing: WEATHER_REFRESHING.load(Ordering::Relaxed),
                        forecast: &forecast,
                        active_photo_slot: photo_slots.get(active_photo_idx).copied(),
                        photo_revision: last_photo_revision,
                    },
                )
                .await;
            let elapsed_ms = started.elapsed().as_millis();
            if debug_render {
                uart_println(format_args!("display: render end ({elapsed_ms} ms)"));
            }
            if let Some((from, to)) = pending_switch.take() {
                uart_println(format_args!(
                    "ui: switch {} -> {} done ({} ms)",
                    from, to, elapsed_ms
                ));
            }
        }

        if now >= next_animation {
            next_animation = now + EmbassyDuration::from_millis(70);
            if !audio::is_playing() {
                let stored_animation_forecast =
                    FORECAST_VIEW.lock(|cell| cell.get()).unwrap_or_default();
                let animation_forecast =
                    if forecast_view_expired(&stored_animation_forecast, now_unix()) {
                        ForecastView::default()
                    } else {
                        stored_animation_forecast
                    };
                let animation_outdoor = effective_outdoor_c(
                    &live_config,
                    LAST_OUTDOOR_TEMP.lock(|cell| cell.get()),
                    &animation_forecast,
                );
                display.step_animation(
                    ui.screen,
                    &live_config,
                    animation_forecast.outdoor_weather_code,
                    animation_outdoor,
                );
            }
        }

        if now >= next_pressure_history {
            next_pressure_history = now + EmbassyDuration::from_secs(60);
            if let Some(sample_unix) = now_unix() {
                let cutoff = sample_unix.saturating_sub(24 * 3_600);
                if let Some(pressure) = LAST_PRESSURE_HPA.lock(|cell| cell.get()) {
                    pressure_history.retain(|p| p.at_unix >= cutoff && p.at_unix <= sample_unix);
                    if pressure_history
                        .last()
                        .is_none_or(|p| p.at_unix < sample_unix)
                    {
                        pressure_history.push(GraphPoint {
                            at_unix: sample_unix,
                            value: pressure,
                        });
                    }
                }
                if let Some(indoor_temp) = LAST_AHT_TEMP.lock(|cell| cell.get()) {
                    indoor_temp_history.retain(|p| p.at_unix >= cutoff && p.at_unix <= sample_unix);
                    if indoor_temp_history
                        .last()
                        .is_none_or(|p| p.at_unix < sample_unix)
                    {
                        indoor_temp_history.push(GraphPoint {
                            at_unix: sample_unix,
                            value: indoor_temp,
                        });
                    }
                }
            }
        }

        if now >= next_history_save {
            next_history_save = now + EmbassyDuration::from_secs(900);
            if let Some(saved_at_unix) = now_unix() {
                if !pressure_history.is_empty() || !indoor_temp_history.is_empty() {
                    let snapshot = storage::CachedHistory {
                        saved_at_unix,
                        pressure: downsample_history(&pressure_history, 96),
                        indoor_temp: downsample_history(&indoor_temp_history, 96),
                    };
                    let pressure_len = snapshot.pressure.len();
                    let indoor_len = snapshot.indoor_temp.len();
                    match storage::save_history(&snapshot) {
                        Ok(()) => uart_println(format_args!(
                            "storage: history saved pressure={} indoor={}",
                            pressure_len, indoor_len
                        )),
                        Err(error) => uart_println(format_args!(
                            "storage: history save failed {}",
                            error.as_str()
                        )),
                    }
                }
            }
        }

        Timer::after(EmbassyDuration::from_millis(8)).await;
    }
}
