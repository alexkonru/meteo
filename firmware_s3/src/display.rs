use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;
use alloc::vec::Vec;

use crate::font_data::{
    Font, Glyph, FONT_13_BOLD, FONT_13_REG, FONT_15_REG, FONT_18_BOLD, FONT_44_BOLD, FONT_58_BOLD,
};
use chrono::{DateTime, Datelike, Timelike, Utc};
use core_logic::config::{AnimationMode, StationConfig, VoiceProfile, WindSpeedUnit};
use core_logic::report::{
    compute_dew_point_c, compute_indoor_apparent_temperature_c, resolve_outdoor_apparent_c,
    PressureUnit,
};
use core_logic::screen::ScreenId as Screen;
use core_logic::ui_model::indoor_climate_status;
use esp_hal::delay::Delay;
use esp_hal::gpio::{DriveMode, Level, Output, OutputConfig};
use esp_hal::ledc::channel::{self, ChannelIFace};
use esp_hal::ledc::timer::{self, TimerIFace};
use esp_hal::ledc::{LSGlobalClkSource, Ledc, LowSpeed};
use esp_hal::spi::master::{Config as SpiConfig, Spi};
use esp_hal::spi::Mode;
use esp_hal::time::Rate;
use esp_hal::Blocking;
use libm::roundf;
use qrcodegen_no_heap::{QrCode, QrCodeEcc, Version};
use serde::{Deserialize, Serialize};

pub const WIDTH: u16 = 480;
pub const HEIGHT: u16 = 320;
const TRANSFER_BYTES: usize = 8 * 1024;
const SPI_DISP_MHZ: u32 = 16;
const HOURLY_SLOTS: usize = 8;
const DAILY_SLOTS: usize = 7;
pub const GRAPH_POINTS: usize = 48;
const INSIGHT_SLOTS: usize = 6;

const CONTENT_X: u16 = 28;
const CONTENT_W: u16 = 424;
const CONTENT_Y: u16 = 34;
const CONTENT_BOTTOM: u16 = 312;
const GAP: u16 = 8;
const NAV_TOUCH_W: u16 = 60;
const SPEAKER_X: u16 = CONTENT_X + CONTENT_W - 28;
const SPEAKER_Y: u16 = 286;
const PRESSURE_LINE_X: u16 = 32;
const PRESSURE_LINE_MAX_W: u16 = 388;
const ANIM_PARTICLES: usize = 14;

const fn rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 & 0xF8) << 8) | ((g as u16 & 0xFC) << 3) | ((b as u16) >> 3)
}

pub const COL_BG: u16 = rgb565(6, 9, 14);
pub const COL_BORDER: u16 = rgb565(30, 41, 59);
pub const COL_CARD: u16 = rgb565(17, 24, 36);
pub const COL_PANEL_EDGE: u16 = rgb565(51, 65, 85);
pub const COL_TEXT: u16 = rgb565(248, 250, 252);
pub const COL_SUBTEXT: u16 = rgb565(203, 213, 225);
pub const COL_MUTED: u16 = rgb565(148, 163, 184);
pub const COL_ACCENT: u16 = rgb565(56, 189, 248);
pub const COL_AMBER: u16 = rgb565(245, 158, 11);
pub const COL_GREEN: u16 = rgb565(34, 197, 94);
pub const COL_RED: u16 = rgb565(244, 63, 94);
pub const COL_YELLOW: u16 = rgb565(251, 191, 36);
pub const COL_GRAPH_BG: u16 = rgb565(13, 19, 32);
const COL_WHITE: u16 = rgb565(255, 255, 255);
const COL_ANIM_RAIN: u16 = rgb565(72, 128, 178);
const COL_ANIM_SNOW: u16 = rgb565(145, 175, 205);
const COL_ANIM_CLOUD: u16 = rgb565(56, 76, 102);
const COL_ANIM_SOFT: u16 = rgb565(92, 114, 142);
const COL_QR_DARK: u16 = rgb565(0, 0, 0);

const CLOUD_SMALL: [(i32, i32); 7] = [(6, 6), (4, 11), (2, 15), (1, 18), (0, 20), (0, 20), (2, 16)];
const CLOUD_BIG: [(i32, i32); 10] = [
    (10, 6),
    (8, 10),
    (5, 16),
    (3, 21),
    (2, 24),
    (1, 26),
    (0, 28),
    (0, 28),
    (1, 26),
    (3, 22),
];

const SPEAKER_20X16: [&str; 16] = [
    "........##..........",
    ".......###..........",
    "......####.....##...",
    ".....#####......##..",
    ".#########..#....##.",
    ".#########...#....#.",
    ".#########...##...##",
    ".#########....#...##",
    ".#########....#...##",
    ".#########...##...##",
    ".#########...#....#.",
    ".#########..#....##.",
    ".....#####......##..",
    "......####.....##...",
    ".......###..........",
    "........##..........",
];

const SCREENS: [Screen; 11] = [
    Screen::MainHybrid,
    Screen::MainOutdoor,
    Screen::MainIndoor,
    Screen::Hourly,
    Screen::Weekly,
    Screen::GraphPressure,
    Screen::GraphOutdoorTemp,
    Screen::GraphIndoorTemp,
    Screen::Insights,
    Screen::Slideshow,
    Screen::Settings,
];

pub fn screen_title(screen: Screen) -> &'static str {
    match screen {
        Screen::MainHybrid => "Главный",
        Screen::MainOutdoor => "Погода на улице",
        Screen::MainIndoor => "Климат в доме",
        Screen::Hourly => "Почасовой прогноз",
        Screen::Weekly => "Неделя",
        Screen::GraphPressure => "Давление 24 ч",
        Screen::GraphOutdoorTemp => "Улица 24 ч",
        Screen::GraphIndoorTemp => "Дом 24 ч",
        Screen::Insights => "Сезонные советы",
        Screen::Slideshow => "Фото",
        Screen::Settings => "Настройки",
    }
}

#[derive(Debug, Clone, Copy, PartialEq)]
enum Align {
    Left,
    Center,
    Right,
}

#[derive(Debug, Clone, Copy)]
struct Rect {
    x: u16,
    y: u16,
    w: u16,
    h: u16,
    color: u16,
}

const fn rect(x: u16, y: u16, w: u16, h: u16, color: u16) -> Rect {
    Rect { x, y, w, h, color }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum AnimEffect {
    Off,
    Snow,
    Rain,
    Clouds,
    Stars,
}

#[derive(Debug, Clone, Copy)]
struct Particle {
    x: f32,
    y: f32,
    vx: f32,
    vy: f32,
    size: u8,
    prev_x: i16,
    prev_y: i16,
    prev_bg: u16,
    drawn: bool,
    phase: u8,
}

#[derive(Debug, Clone)]
pub struct UiState {
    pub screen: Screen,
    pub summary_on: bool,
    screens: Vec<Screen>,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            screen: Screen::MainHybrid,
            summary_on: false,
            screens: SCREENS.to_vec(),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchAction {
    None,
    ScreenChanged(Screen),
    SummaryToggled(bool),
    NextPhoto,
}

impl UiState {
    pub fn set_enabled_screens(&mut self, enabled: &[Screen]) {
        let mut screens: Vec<Screen> = enabled
            .iter()
            .copied()
            .filter(|screen| SCREENS.contains(screen))
            .collect();
        screens.dedup();
        if screens.is_empty() {
            screens.push(Screen::MainHybrid);
        }
        if !screens.contains(&self.screen) {
            self.screen = screens[0];
        }
        self.screens = screens;
    }

    fn index(&self) -> usize {
        self.screens
            .iter()
            .position(|screen| *screen == self.screen)
            .unwrap_or(0)
    }

    fn next_screen(&self) -> Screen {
        self.screens[(self.index() + 1) % self.screens.len()]
    }

    fn prev_screen(&self) -> Screen {
        self.screens[(self.index() + self.screens.len() - 1) % self.screens.len()]
    }

    pub fn handle_touch(&mut self, x: u16, y: u16) -> TouchAction {
        if self.screen == Screen::MainHybrid && x >= WIDTH - 84 && y >= HEIGHT - 68 {
            self.summary_on = !self.summary_on;
            return TouchAction::SummaryToggled(self.summary_on);
        }
        if y >= CONTENT_Y && x < NAV_TOUCH_W {
            self.screen = self.prev_screen();
            TouchAction::ScreenChanged(self.screen)
        } else if y >= CONTENT_Y && x >= WIDTH - NAV_TOUCH_W {
            self.screen = self.next_screen();
            TouchAction::ScreenChanged(self.screen)
        } else {
            if self.screen == Screen::Slideshow
                && y >= CONTENT_Y
                && (NAV_TOUCH_W..WIDTH - NAV_TOUCH_W).contains(&x)
            {
                return TouchAction::NextPhoto;
            }
            TouchAction::None
        }
    }

    pub fn swipe_next(&mut self) -> TouchAction {
        self.screen = self.next_screen();
        TouchAction::ScreenChanged(self.screen)
    }

    pub fn swipe_previous(&mut self) -> TouchAction {
        self.screen = self.prev_screen();
        TouchAction::ScreenChanged(self.screen)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct HourlyView {
    pub at_unix: u64,
    pub temperature_c: Option<f32>,
    pub precipitation_probability_pct: Option<f32>,
    pub precipitation_mm: Option<f32>,
    pub wind_ms: Option<f32>,
    pub weather_code: Option<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct DailyView {
    pub weekday: u8,
    pub day: u8,
    pub month: u8,
    pub temperature_min_c: Option<f32>,
    pub temperature_max_c: Option<f32>,
    pub precipitation_probability_pct: Option<f32>,
    pub precipitation_sum_mm: Option<f32>,
    pub weather_code: Option<u8>,
    pub wind_ms: Option<f32>,
    pub sunrise_minutes: Option<u16>,
    pub sunset_minutes: Option<u16>,
    pub uv_index_max: Option<f32>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct GraphPoint {
    pub at_unix: u64,
    pub value: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ForecastView {
    pub outdoor_current_temp_c: Option<f32>,
    pub outdoor_humidity_pct: Option<f32>,
    pub outdoor_wind_ms: Option<f32>,
    pub outdoor_gust_ms: Option<f32>,
    pub outdoor_precipitation_mm: Option<f32>,
    pub outdoor_precipitation_probability_pct: Option<f32>,
    pub outdoor_apparent_c: Option<f32>,
    pub outdoor_weather_code: Option<u8>,
    pub outdoor_uv_index: Option<f32>,
    pub outdoor_snow_depth_cm: Option<f32>,
    pub outdoor_visibility_km: Option<f32>,
    pub sunrise_minutes: Option<u16>,
    pub sunset_minutes: Option<u16>,
    pub yesterday_temperature_c: Option<f32>,
    pub hourly_len: u8,
    pub hourly: [HourlyView; HOURLY_SLOTS],
    pub daily_len: u8,
    pub daily: [DailyView; DAILY_SLOTS],
    pub outdoor_graph_len: u8,
    pub outdoor_graph: [GraphPoint; GRAPH_POINTS],
    pub pressure_history_len: u8,
    pub pressure_history: [GraphPoint; GRAPH_POINTS],
    pub pressure_msl_reference_hpa: Option<f32>,
    pub outdoor_aqi_eu: Option<u16>,
    pub precip_24h_sum_mm: f32,
    pub precip_24h_max_prob_pct: Option<f32>,
}

impl Default for ForecastView {
    fn default() -> Self {
        Self {
            outdoor_current_temp_c: None,
            outdoor_humidity_pct: None,
            outdoor_wind_ms: None,
            outdoor_gust_ms: None,
            outdoor_precipitation_mm: None,
            outdoor_precipitation_probability_pct: None,
            outdoor_apparent_c: None,
            outdoor_weather_code: None,
            outdoor_uv_index: None,
            outdoor_snow_depth_cm: None,
            outdoor_visibility_km: None,
            sunrise_minutes: None,
            sunset_minutes: None,
            yesterday_temperature_c: None,
            hourly_len: 0,
            hourly: [HourlyView::default(); HOURLY_SLOTS],
            daily_len: 0,
            daily: [DailyView::default(); DAILY_SLOTS],
            outdoor_graph_len: 0,
            outdoor_graph: [GraphPoint::default(); GRAPH_POINTS],
            pressure_history_len: 0,
            pressure_history: [GraphPoint::default(); GRAPH_POINTS],
            pressure_msl_reference_hpa: None,
            outdoor_aqi_eu: None,
            precip_24h_sum_mm: 0.0,
            precip_24h_max_prob_pct: None,
        }
    }
}

pub struct UiData<'a> {
    pub config: &'a StationConfig,
    pub config_revision: u32,
    pub current_brightness: u8,
    pub outdoor_c: Option<f32>,
    pub indoor_c: Option<f32>,
    pub indoor_humidity_pct: Option<f32>,
    pub pressure_hpa: Option<f32>,
    pub wifi_status: u8,
    pub unix_seconds: Option<u64>,
    pub pressure_history: &'a [GraphPoint],
    pub indoor_temp_history: &'a [GraphPoint],
    pub wifi_ip: Option<[u8; 4]>,
    pub forecast_loaded: bool,
    pub forecast: &'a ForecastView,
    pub active_photo_slot: Option<u8>,
    pub photo_revision: u32,
}

#[derive(Clone, PartialEq)]
struct Fields {
    outdoor_temp: String,
    outdoor_feels: String,
    outdoor_humidity: String,
    outdoor_wind: String,
    outdoor_precip: String,
    indoor_temp: String,
    indoor_feels: String,
    indoor_humidity: String,
    climate: String,
    dew_point: String,
    pressure_label: String,
    trend: String,
    date: String,
    time: String,
}

impl Fields {
    fn weather_changed(&self, other: &Self) -> bool {
        self.outdoor_temp != other.outdoor_temp
            || self.outdoor_feels != other.outdoor_feels
            || self.outdoor_humidity != other.outdoor_humidity
            || self.outdoor_wind != other.outdoor_wind
            || self.outdoor_precip != other.outdoor_precip
            || self.indoor_temp != other.indoor_temp
            || self.indoor_feels != other.indoor_feels
            || self.indoor_humidity != other.indoor_humidity
            || self.climate != other.climate
            || self.pressure_label != other.pressure_label
            || self.trend != other.trend
    }

    fn outdoor_sensor_changed(&self, other: &Self) -> bool {
        self.outdoor_temp != other.outdoor_temp
            || self.outdoor_feels != other.outdoor_feels
            || self.outdoor_humidity != other.outdoor_humidity
            || self.outdoor_precip != other.outdoor_precip
            || self.pressure_label != other.pressure_label
            || self.trend != other.trend
    }

    fn indoor_sensor_changed(&self, other: &Self) -> bool {
        self.indoor_temp != other.indoor_temp
            || self.indoor_feels != other.indoor_feels
            || self.indoor_humidity != other.indoor_humidity
            || self.climate != other.climate
            || self.dew_point != other.dew_point
            || self.pressure_label != other.pressure_label
            || self.trend != other.trend
    }
}

#[derive(Clone, PartialEq)]
struct RenderCache {
    fields: Fields,
    forecast: ForecastView,
    wifi_status: u8,
    wifi_ip: Option<[u8; 4]>,
    sync_pending: bool,
    current_brightness: u8,
    summary_on: bool,
    config_revision: u32,
    pressure_history_sig: HistorySignature,
    indoor_temp_history_sig: HistorySignature,
    active_photo_slot: Option<u8>,
    photo_revision: u32,
}

type HistorySignature = (usize, u64, u32);

fn history_signature(points: &[GraphPoint]) -> HistorySignature {
    let last = points.last();
    (
        points.len(),
        last.map(|point| point.at_unix).unwrap_or(0),
        last.map(|point| point.value.to_bits()).unwrap_or(0),
    )
}

#[derive(Clone, Copy)]
struct PressureLineLayout {
    label: &'static str,
    label_font: &'static Font,
    value_font: &'static Font,
    gap: u16,
    label_w: u16,
    value_w: u16,
    trend_w: u16,
    total: u16,
}

fn pressure_line_widths(
    label: &'static str,
    label_font: &'static Font,
    value: &str,
    trend: &str,
    bold_value: bool,
    gap: u16,
) -> PressureLineLayout {
    let value_font = if bold_value {
        &FONT_18_BOLD
    } else {
        &FONT_15_REG
    };
    let label_w = Display::text_width(label_font, label);
    let value_w = Display::text_width(value_font, value);
    let trend_w = if trend.is_empty() {
        0
    } else {
        Display::text_width(&FONT_13_BOLD, trend)
    };
    let trend_gap = if trend.is_empty() { 0 } else { gap };
    let total = label_w + gap + value_w + trend_gap + trend_w;
    PressureLineLayout {
        label,
        label_font,
        value_font,
        gap,
        label_w,
        value_w,
        trend_w,
        total,
    }
}

fn pressure_line_layout(value: &str, trend: &str) -> PressureLineLayout {
    let long = pressure_line_widths("Атмосферное давление:", &FONT_15_REG, value, trend, true, 8);
    if long.total <= PRESSURE_LINE_MAX_W {
        return long;
    }
    let medium = pressure_line_widths(
        "Атмосферное давление:",
        &FONT_13_REG,
        value,
        trend,
        true,
        12,
    );
    if medium.total <= PRESSURE_LINE_MAX_W {
        return medium;
    }
    let short = pressure_line_widths("Давление:", &FONT_15_REG, value, trend, true, 8);
    if short.total <= PRESSURE_LINE_MAX_W {
        return short;
    }
    let mut compact = pressure_line_widths("Давление:", &FONT_13_REG, value, trend, false, 12);
    if compact.total > PRESSURE_LINE_MAX_W {
        let trend_gap = if trend.is_empty() { 0 } else { compact.gap };
        let fixed = compact.label_w + compact.gap + trend_gap;
        let room = PRESSURE_LINE_MAX_W.saturating_sub(fixed);
        compact.trend_w = compact.trend_w.min(room / 2);
        compact.value_w = compact.value_w.min(room - compact.trend_w);
        compact.total = fixed + compact.value_w + compact.trend_w;
    }
    compact
}

fn fitted_text(text: &str, fonts: &[&Font], w: u16) -> (String, usize) {
    let Some(last) = fonts.len().checked_sub(1) else {
        return (String::new(), 0);
    };
    for (index, font) in fonts.iter().enumerate() {
        if Display::text_width(font, text) <= w {
            return (text.into(), index);
        }
    }
    let font = fonts[last];
    let ellipsis = "\u{2026}";
    let ellipsis_width = Display::text_width(font, ellipsis);
    if ellipsis_width > w {
        return (String::new(), last);
    }
    let body_limit = (w - ellipsis_width) as u32;
    let mut width = 0u32;
    let mut end = 0usize;
    for (index, ch) in text.char_indices() {
        let next = width + font.get(ch).advance as u32;
        if next > body_limit {
            break;
        }
        width = next;
        end = index + ch.len_utf8();
    }
    (format!("{}\u{2026}", &text[..end]), last)
}

fn animation_regions(screen: Screen) -> Option<(Rect, &'static [Rect])> {
    static MAIN_HYBRID_PROTECTED: [Rect; 3] = [
        rect(34, 42, 92, 22, 0),
        rect(46, 66, 172, 54, 0),
        rect(36, 120, 192, 22, 0),
    ];
    static OUTDOOR_PROTECTED: [Rect; 4] = [
        rect(28, 34, 154, 22, 0),
        rect(244, 34, 208, 22, 0),
        rect(28, 56, 182, 86, 0),
        rect(218, 56, 234, 90, 0),
    ];
    match screen {
        Screen::MainHybrid => Some((rect(32, 42, 200, 136, COL_CARD), &MAIN_HYBRID_PROTECTED)),
        Screen::MainOutdoor => Some((rect(28, 34, 424, 122, COL_BG), &OUTDOOR_PROTECTED)),
        _ => None,
    }
}

impl RenderCache {
    fn from(ui: &UiState, data: &UiData<'_>) -> Box<Self> {
        let wind_kmh = data.forecast.outdoor_wind_ms.map(|value| value * 3.6);
        let outdoor_feels = data.outdoor_c.map(|temp| {
            resolve_outdoor_apparent_c(
                temp,
                data.forecast.outdoor_current_temp_c,
                data.forecast.outdoor_apparent_c,
                wind_kmh,
                data.forecast.outdoor_humidity_pct,
                data.pressure_hpa,
            )
        });
        let indoor_feels = data
            .indoor_c
            .zip(data.indoor_humidity_pct)
            .map(|(temp, humidity)| {
                compute_indoor_apparent_temperature_c(temp, humidity, data.pressure_hpa)
            });
        let (trend, _) = pressure_trend(data.pressure_history);
        let (date, time) = format_local_datetime(
            data.unix_seconds,
            data.wifi_status,
            data.config.utc_offset_seconds,
        );
        let detailed = data.config.detailed_temp;
        let dew_point = data
            .indoor_c
            .zip(data.indoor_humidity_pct)
            .map(|(temp, humidity)| compute_dew_point_c(temp, humidity));
        Box::new(Self {
            fields: Fields {
                outdoor_temp: fmt_temp_pref(data.outdoor_c, detailed),
                outdoor_feels: format!("Ощущается как {}", fmt_temp_pref(outdoor_feels, detailed)),
                outdoor_humidity: fmt_humidity_int(data.forecast.outdoor_humidity_pct),
                outdoor_wind: fmt_wind_pref(
                    data.forecast.outdoor_wind_ms,
                    data.config.wind_speed_unit,
                ),
                outdoor_precip: fmt_precip(
                    data.forecast.outdoor_precipitation_probability_pct,
                    data.forecast.outdoor_precipitation_mm,
                ),
                indoor_temp: fmt_temp_pref(data.indoor_c, detailed),
                indoor_feels: format!("Ощущается как {}", fmt_temp_pref(indoor_feels, detailed)),
                indoor_humidity: fmt_humidity_int(data.indoor_humidity_pct),
                climate: indoor_climate_status(data.indoor_c, data.indoor_humidity_pct).into(),
                dew_point: fmt_temp_pref(dew_point, detailed),
                pressure_label: fmt_pressure_pref(data.pressure_hpa, data.config.pressure_unit),
                trend: trend.into(),
                date,
                time,
            },
            forecast: *data.forecast,
            wifi_status: data.wifi_status,
            wifi_ip: data.wifi_ip,
            sync_pending: data.wifi_status <= 1
                && (!data.forecast_loaded || data.unix_seconds.is_none()),
            current_brightness: data.current_brightness,
            summary_on: ui.summary_on,
            config_revision: data.config_revision,
            pressure_history_sig: history_signature(data.pressure_history),
            indoor_temp_history_sig: history_signature(data.indoor_temp_history),
            active_photo_slot: data.active_photo_slot,
            photo_revision: data.photo_revision,
        })
    }
}

struct InsightCardView {
    title: &'static str,
    grade: &'static str,
    text: String,
}

pub struct Backlight {
    channel: channel::Channel<'static, LowSpeed>,
}

impl Backlight {
    pub fn new(
        ledc: esp_hal::peripherals::LEDC<'static>,
        pin: esp_hal::peripherals::GPIO15<'static>,
    ) -> Self {
        let mut ledc = Ledc::new(ledc);
        ledc.set_global_slow_clock(LSGlobalClkSource::APBClk);

        let ledc: &'static Ledc<'static> = Box::leak(Box::new(ledc));
        let timer: &'static mut timer::Timer<'static, LowSpeed> =
            Box::leak(Box::new(ledc.timer::<LowSpeed>(timer::Number::Timer0)));
        let _ = timer.configure(timer::config::Config {
            duty: timer::config::Duty::Duty10Bit,
            clock_source: timer::LSClockSource::APBClk,
            frequency: Rate::from_khz(20),
        });

        let mut channel = ledc.channel::<LowSpeed>(channel::Number::Channel0, pin);
        let _ = channel.configure(channel::config::Config {
            timer: &*timer,
            duty_pct: 0,
            drive_mode: DriveMode::PushPull,
        });
        Self { channel }
    }

    pub fn set_brightness(&mut self, percent: u8) {
        let _ = self.channel.set_duty(percent.min(100));
    }
}

pub struct Display {
    spi: Spi<'static, Blocking>,
    cs: Output<'static>,
    dc: Output<'static>,
    _rst: Output<'static>,
    backlight: Backlight,
    transfer: Box<[u8; TRANSFER_BYTES]>,
    cache: Option<Box<RenderCache>>,
    current_screen: Option<Screen>,
    particles: [Particle; ANIM_PARTICLES],
    anim_effect: AnimEffect,
    anim_seed: u32,
}

impl Display {
    #[allow(clippy::too_many_arguments)]
    pub fn new(
        spi: esp_hal::peripherals::SPI2<'static>,
        sck: esp_hal::peripherals::GPIO12<'static>,
        mosi: esp_hal::peripherals::GPIO11<'static>,
        cs: esp_hal::peripherals::GPIO10<'static>,
        dc: esp_hal::peripherals::GPIO9<'static>,
        rst: esp_hal::peripherals::GPIO21<'static>,
        ledc: esp_hal::peripherals::LEDC<'static>,
        backlight_pin: esp_hal::peripherals::GPIO15<'static>,
    ) -> Self {
        let mut delay = Delay::new();
        let mut display = Self {
            spi: Spi::new(
                spi,
                SpiConfig::default()
                    .with_frequency(Rate::from_mhz(SPI_DISP_MHZ))
                    .with_mode(Mode::_0),
            )
            .unwrap()
            .with_sck(sck)
            .with_mosi(mosi),
            cs: Output::new(cs, Level::High, OutputConfig::default()),
            dc: Output::new(dc, Level::High, OutputConfig::default()),
            _rst: Output::new(rst, Level::High, OutputConfig::default()),
            backlight: Backlight::new(ledc, backlight_pin),
            transfer: Box::new([0u8; TRANSFER_BYTES]),
            cache: None,
            current_screen: None,
            particles: [Particle {
                x: 0.0,
                y: 0.0,
                vx: 0.0,
                vy: 0.0,
                size: 1,
                prev_x: 0,
                prev_y: 0,
                prev_bg: COL_BG,
                drawn: false,
                phase: 0,
            }; ANIM_PARTICLES],
            anim_effect: AnimEffect::Off,
            anim_seed: 0x1357_9BDF,
        };

        display.reset(&mut delay);
        display.init_sequence(&mut delay);
        display.fill_rect(0, 0, WIDTH, HEIGHT, COL_BG);
        display.set_brightness(15);
        display
    }

    pub fn set_brightness(&mut self, percent: u8) {
        self.backlight.set_brightness(percent);
    }

    fn reset(&mut self, delay: &mut Delay) {
        self._rst.set_high();
        delay.delay_millis(20);
        self._rst.set_low();
        delay.delay_millis(20);
        self._rst.set_high();
        delay.delay_millis(120);
    }

    fn init_sequence(&mut self, delay: &mut Delay) {
        self.write_cmd(0x01);
        delay.delay_millis(120);
        self.write_cmd(0x11);
        delay.delay_millis(120);
        self.write_cmd_data(0xF0, &[0xC3]);
        self.write_cmd_data(0xF0, &[0x96]);
        self.write_cmd_data(0x36, &[0x28]);
        self.write_cmd_data(0x3A, &[0x55]);
        self.write_cmd_data(0xB4, &[0x01]);
        self.write_cmd_data(0xB6, &[0x80, 0x02, 0x3B]);
        self.write_cmd_data(0xE8, &[0x40, 0x8A, 0x00, 0x00, 0x29, 0x19, 0xA5, 0x33]);
        self.write_cmd_data(0xC1, &[0x06]);
        self.write_cmd_data(0xC2, &[0xA7]);
        self.write_cmd_data(0xB1, &[0xA0, 0x11]);
        self.write_cmd_data(0xC5, &[0x1C]);
        self.write_cmd_data(
            0xE0,
            &[
                0xF0, 0x09, 0x0B, 0x06, 0x04, 0x15, 0x2F, 0x54, 0x42, 0x3C, 0x17, 0x14, 0x18, 0x1B,
            ],
        );
        self.write_cmd_data(
            0xE1,
            &[
                0xE0, 0x09, 0x0B, 0x06, 0x04, 0x03, 0x2B, 0x43, 0x42, 0x3B, 0x16, 0x14, 0x17, 0x1B,
            ],
        );
        self.write_cmd_data(0xF0, &[0x3C]);
        self.write_cmd_data(0xF0, &[0x69]);
        self.write_cmd(0x20);
        self.write_cmd(0x29);
        delay.delay_millis(50);
    }

    fn write_cmd(&mut self, cmd: u8) {
        self.dc.set_low();
        self.cs.set_low();
        let _ = self.spi.write(&[cmd]);
        self.cs.set_high();
    }

    fn write_cmd_data(&mut self, cmd: u8, data: &[u8]) {
        if data.is_empty() {
            return;
        }
        self.dc.set_low();
        self.cs.set_low();
        let _ = self.spi.write(&[cmd]);
        self.cs.set_high();
        self.dc.set_high();
        self.cs.set_low();
        let _ = self.spi.write(data);
        self.cs.set_high();
    }

    fn ensure_panel_state(&mut self) {
        self.write_cmd_data(0x36, &[0x28]);
        self.write_cmd_data(0x3A, &[0x55]);
        self.write_cmd(0x20);
        self.write_cmd(0x29);
    }

    fn set_window(&mut self, x: u16, y: u16, w: u16, h: u16) -> bool {
        if x >= WIDTH || y >= HEIGHT || w == 0 || h == 0 {
            return false;
        }
        let x1 = x.saturating_add(w).saturating_sub(1).min(WIDTH - 1);
        let y1 = y.saturating_add(h).saturating_sub(1).min(HEIGHT - 1);
        self.write_cmd_data(0x2A, &[(x >> 8) as u8, x as u8, (x1 >> 8) as u8, x1 as u8]);
        self.write_cmd_data(0x2B, &[(y >> 8) as u8, y as u8, (y1 >> 8) as u8, y1 as u8]);
        self.write_cmd(0x2C);
        true
    }

    fn fill_band(&mut self, width: u16, rows: u16, color: u16) {
        let row_bytes = width as usize * 2;
        let total = row_bytes * rows as usize;
        if row_bytes == 0 || rows == 0 {
            return;
        }
        let hi = (color >> 8) as u8;
        let lo = color as u8;
        let fill_len = total.min(self.transfer.len());
        for chunk in self.transfer[..fill_len].chunks_exact_mut(2) {
            chunk[0] = hi;
            chunk[1] = lo;
        }
        self.dc.set_high();
        self.cs.set_low();
        let mut remaining = total;
        while remaining > 0 {
            let count = remaining.min(self.transfer.len());
            let _ = self.spi.write(&self.transfer[..count]);
            remaining -= count;
        }
        self.cs.set_high();
    }

    pub fn fill_rect(&mut self, x: u16, y: u16, w: u16, h: u16, color: u16) {
        if x >= WIDTH || y >= HEIGHT || w == 0 || h == 0 {
            return;
        }
        let clipped_w = w.min(WIDTH - x);
        let clipped_h = h.min(HEIGHT - y);
        if !self.set_window(x, y, clipped_w, clipped_h) {
            return;
        }
        self.fill_band(clipped_w, clipped_h, color);
    }

    fn random_unit(&mut self) -> f32 {
        self.anim_seed = self
            .anim_seed
            .wrapping_mul(1_664_525)
            .wrapping_add(1_013_904_223);
        ((self.anim_seed >> 8) as f32) / 0x00FF_FFFF as f32
    }

    fn random_range(&mut self, min: f32, max: f32) -> f32 {
        min + self.random_unit() * (max - min)
    }

    fn reset_animation(&mut self) {
        for particle in &mut self.particles {
            particle.drawn = false;
            particle.prev_x = 0;
            particle.prev_y = 0;
            particle.prev_bg = COL_BG;
        }
        self.anim_effect = AnimEffect::Off;
    }

    fn choose_effect(
        config: &StationConfig,
        weather_code: Option<u8>,
        outdoor_c: Option<f32>,
    ) -> AnimEffect {
        if !config.live_weather_animations || config.animation_mode == AnimationMode::Off {
            return AnimEffect::Off;
        }
        match config.animation_mode {
            AnimationMode::Snow => AnimEffect::Snow,
            AnimationMode::Rain => AnimEffect::Rain,
            AnimationMode::Clouds => AnimEffect::Clouds,
            AnimationMode::Off => AnimEffect::Off,
            AnimationMode::Auto => {
                if matches!(weather_code, Some(71..=77 | 85 | 86))
                    || outdoor_c.is_some_and(|value| value < 0.0)
                {
                    AnimEffect::Snow
                } else if matches!(weather_code, Some(51..=67 | 80..=82 | 95..=99)) {
                    AnimEffect::Rain
                } else if matches!(weather_code, Some(1..=3)) {
                    AnimEffect::Clouds
                } else {
                    AnimEffect::Stars
                }
            }
        }
    }

    fn particle_extent(effect: AnimEffect, size: u8) -> (u16, u16) {
        match effect {
            AnimEffect::Clouds => {
                if size == 0 {
                    (20, 7)
                } else {
                    (28, 10)
                }
            }
            AnimEffect::Rain => (3, size as u16),
            AnimEffect::Snow => (size as u16, size as u16),
            AnimEffect::Off => (1, 1),
            _ => (size as u16, size as u16),
        }
    }

    fn pixel_allowed(px: i32, py: i32, zone: Rect, protected: &[Rect]) -> bool {
        if px < zone.x as i32
            || py < zone.y as i32
            || px >= zone.x as i32 + zone.w as i32
            || py >= zone.y as i32 + zone.h as i32
        {
            return false;
        }
        !protected.iter().any(|area| {
            px >= area.x as i32
                && px < area.x as i32 + area.w as i32
                && py >= area.y as i32
                && py < area.y as i32 + area.h as i32
        })
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_hspan_masked(
        &mut self,
        x_start: i32,
        y: i32,
        width: i32,
        color: u16,
        zone: Rect,
        protected: &[Rect],
    ) -> bool {
        if width <= 0 || y < zone.y as i32 || y >= zone.y as i32 + zone.h as i32 {
            return false;
        }
        let zx0 = zone.x as i32;
        let zx1 = zx0 + zone.w as i32;
        let sx0 = x_start.max(zx0);
        let sx1 = (x_start + width).min(zx1);
        if sx0 >= sx1 {
            return false;
        }
        let mut segs = [(0i32, 0i32); 8];
        segs[0] = (sx0, sx1);
        let mut seg_len = 1usize;

        for area in protected {
            let ay0 = area.y as i32;
            let ay1 = ay0 + area.h as i32;
            if y < ay0 || y >= ay1 {
                continue;
            }
            let ax0 = area.x as i32;
            let ax1 = ax0 + area.w as i32;
            let mut next = [(0i32, 0i32); 8];
            let mut next_len = 0usize;
            for &(a, b) in &segs[..seg_len] {
                if ax1 <= a || ax0 >= b {
                    if next_len < next.len() {
                        next[next_len] = (a, b);
                        next_len += 1;
                    }
                } else {
                    if a < ax0 && next_len < next.len() {
                        next[next_len] = (a, ax0);
                        next_len += 1;
                    }
                    if ax1 < b && next_len < next.len() {
                        next[next_len] = (ax1, b);
                        next_len += 1;
                    }
                }
            }
            segs = next;
            seg_len = next_len;
            if seg_len == 0 {
                return false;
            }
        }

        for &(a, b) in &segs[..seg_len] {
            self.fill_rect(a as u16, y as u16, (b - a) as u16, 1, color);
        }
        true
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_particle_masked(
        &mut self,
        effect: AnimEffect,
        x: i16,
        y: i16,
        size: u8,
        color: u16,
        zone: Rect,
        protected: &[Rect],
    ) -> bool {
        let mut drawn = false;
        match effect {
            AnimEffect::Rain => {
                for step in 0..size as u16 {
                    let px = x as i32 + 2 - (step / 3) as i32;
                    let py = y as i32 + step as i32;
                    if Self::pixel_allowed(px, py, zone, protected) {
                        self.fill_rect(px as u16, py as u16, 1, 1, color);
                        drawn = true;
                    }
                }
            }
            AnimEffect::Snow => {
                if size >= 3 {
                    for &(dx, dy) in &[(1, 0), (1, 1), (1, 2), (0, 1), (2, 1)] {
                        let px = x as i32 + dx;
                        let py = y as i32 + dy;
                        if Self::pixel_allowed(px, py, zone, protected) {
                            self.fill_rect(px as u16, py as u16, 1, 1, color);
                            drawn = true;
                        }
                    }
                } else {
                    for dy in 0..2 {
                        for dx in 0..2 {
                            let px = x as i32 + dx;
                            let py = y as i32 + dy;
                            if Self::pixel_allowed(px, py, zone, protected) {
                                self.fill_rect(px as u16, py as u16, 1, 1, color);
                                drawn = true;
                            }
                        }
                    }
                }
            }
            AnimEffect::Clouds => {
                let rows: &[(i32, i32)] = if size == 0 { &CLOUD_SMALL } else { &CLOUD_BIG };
                for (row, &(dx, w)) in rows.iter().enumerate() {
                    if self.draw_hspan_masked(
                        x as i32 + dx,
                        y as i32 + row as i32,
                        w,
                        color,
                        zone,
                        protected,
                    ) {
                        drawn = true;
                    }
                }
            }
            AnimEffect::Off => {}
            _ => {
                for dy in 0..size as u16 {
                    for dx in 0..size as u16 {
                        let px = x as i32 + dx as i32;
                        let py = y as i32 + dy as i32;
                        if Self::pixel_allowed(px, py, zone, protected) {
                            self.fill_rect(px as u16, py as u16, 1, 1, color);
                            drawn = true;
                        }
                    }
                }
            }
        }
        drawn
    }

    fn spawn_particle(&mut self, effect: AnimEffect, zone: Rect, initial: bool) -> Particle {
        let (size, vx, vy) = match effect {
            AnimEffect::Snow => (
                if self.random_unit() < 0.45 { 2 } else { 3 },
                self.random_range(-0.25, 0.25),
                self.random_range(0.45, 0.90),
            ),
            AnimEffect::Rain => (
                5 + (self.random_unit() * 3.0) as u8,
                self.random_range(-0.35, -0.15),
                self.random_range(1.4, 2.4),
            ),
            AnimEffect::Clouds => (
                if self.random_unit() < 0.5 { 0 } else { 1 },
                self.random_range(0.30, 0.55),
                0.0,
            ),
            AnimEffect::Stars => (if self.random_unit() < 0.7 { 1 } else { 2 }, 0.0, 0.0),
            AnimEffect::Off => (1, 0.0, 0.0),
        };
        let (extent_w, extent_h) = Self::particle_extent(effect, size);
        let min_x = zone.x as f32;
        let max_x = (zone.x + zone.w) as f32 - extent_w as f32;
        let min_y = zone.y as f32;
        let max_y = (zone.y + zone.h) as f32 - extent_h as f32;
        let (x, y) = match effect {
            AnimEffect::Clouds => {
                let cx = if initial {
                    self.random_range(min_x, max_x.max(min_x))
                } else {
                    zone.x as f32 - extent_w as f32 + 2.0
                };
                let band_y0 = (zone.y + zone.h)
                    .saturating_sub(extent_h + 22)
                    .max(zone.y + 2);
                let band_y1 = (zone.y + zone.h).saturating_sub(extent_h + 2).max(band_y0);
                let cy = if self.random_unit() < 0.3 {
                    self.random_range((zone.y + 2) as f32, (zone.y + 8) as f32)
                } else {
                    self.random_range(band_y0 as f32, band_y1 as f32)
                };
                (cx, cy)
            }
            AnimEffect::Stars => (
                self.random_range(min_x, max_x.max(min_x)),
                self.random_range(min_y, max_y.max(min_y)),
            ),
            AnimEffect::Snow | AnimEffect::Rain | AnimEffect::Off => (
                self.random_range(min_x, max_x.max(min_x)),
                if initial {
                    self.random_range(min_y, max_y.max(min_y))
                } else {
                    min_y
                },
            ),
        };
        Particle {
            x,
            y,
            vx,
            vy,
            size,
            prev_x: 0,
            prev_y: 0,
            prev_bg: zone.color,
            drawn: false,
            phase: (self.random_unit() * 255.0) as u8,
        }
    }

    fn erase_particles(&mut self, effect: AnimEffect, zone: Rect, protected: &[Rect]) {
        for index in 0..self.particles.len() {
            let mut particle = self.particles[index];
            if !particle.drawn {
                continue;
            }
            self.draw_particle_masked(
                effect,
                particle.prev_x,
                particle.prev_y,
                particle.size,
                particle.prev_bg,
                zone,
                protected,
            );
            particle.drawn = false;
            self.particles[index] = particle;
        }
    }

    pub fn step_animation(
        &mut self,
        screen: Screen,
        config: &StationConfig,
        weather_code: Option<u8>,
        outdoor_c: Option<f32>,
    ) {
        let Some((zone, protected)) = animation_regions(screen) else {
            self.reset_animation();
            return;
        };
        let effect = Self::choose_effect(config, weather_code, outdoor_c);
        if effect != self.anim_effect {
            self.erase_particles(self.anim_effect, zone, protected);
            self.anim_effect = effect;
            for index in 0..self.particles.len() {
                self.particles[index] = self.spawn_particle(effect, zone, true);
            }
        }
        if effect == AnimEffect::Off {
            return;
        }
        let speed = (config.animation_speed_pct as f32 / 60.0).max(0.1);
        let active_count = if effect == AnimEffect::Clouds {
            3.min(self.particles.len())
        } else {
            self.particles.len()
        };
        for index in 0..active_count {
            let mut particle = self.particles[index];
            let old_drawn = particle.drawn;
            let old_x = particle.prev_x;
            let old_y = particle.prev_y;
            let old_size = particle.size;
            let old_bg = particle.prev_bg;

            particle.phase = particle.phase.wrapping_add(1);
            match effect {
                AnimEffect::Snow => {
                    particle.x += particle.vx * speed;
                    particle.y += particle.vy * speed;
                    particle.x += libm::sinf(particle.phase as f32 * 0.17) * 0.15;
                }
                AnimEffect::Rain | AnimEffect::Clouds => {
                    particle.x += particle.vx * speed;
                    particle.y += particle.vy * speed;
                }
                AnimEffect::Stars | AnimEffect::Off => {}
            }

            let (extent_w, extent_h) = Self::particle_extent(effect, particle.size);
            let min_x = zone.x as f32;
            let max_x = (zone.x + zone.w) as f32 - extent_w as f32;
            let min_y = zone.y as f32;
            let max_y = (zone.y + zone.h) as f32 - extent_h as f32;
            if matches!(effect, AnimEffect::Snow | AnimEffect::Rain) {
                if particle.x < min_x {
                    particle.x = max_x;
                } else if particle.x > max_x {
                    particle.x = min_x;
                }
            }
            let out_of_bounds = match effect {
                AnimEffect::Clouds => particle.x > (zone.x + zone.w) as f32,
                AnimEffect::Snow | AnimEffect::Rain => particle.y < min_y || particle.y > max_y,
                AnimEffect::Stars | AnimEffect::Off => false,
            };

            if out_of_bounds {
                if old_drawn {
                    self.draw_particle_masked(
                        effect, old_x, old_y, old_size, old_bg, zone, protected,
                    );
                }
                particle = self.spawn_particle(effect, zone, false);
            } else {
                let next_px = libm::roundf(particle.x) as i16;
                let next_py = libm::roundf(particle.y) as i16;
                if old_drawn && next_px == old_x && next_py == old_y && effect != AnimEffect::Stars
                {
                    self.particles[index] = particle;
                    continue;
                }
                if old_drawn {
                    self.draw_particle_masked(
                        effect, old_x, old_y, old_size, old_bg, zone, protected,
                    );
                    particle.drawn = false;
                }
            }

            let px = libm::roundf(particle.x) as i16;
            let py = libm::roundf(particle.y) as i16;
            let color = match effect {
                AnimEffect::Rain => COL_ANIM_RAIN,
                AnimEffect::Snow => COL_ANIM_SNOW,
                AnimEffect::Clouds => COL_ANIM_CLOUD,
                AnimEffect::Stars => COL_ANIM_SOFT,
                AnimEffect::Off => COL_BG,
            };
            let visible = effect != AnimEffect::Stars || particle.phase % 12 < 7;
            if visible
                && self.draw_particle_masked(effect, px, py, particle.size, color, zone, protected)
            {
                particle.prev_x = px;
                particle.prev_y = py;
                particle.prev_bg = zone.color;
                particle.drawn = true;
            }
            self.particles[index] = particle;
        }
    }

    fn clear_viewport(&mut self) {
        self.fill_rect(0, 28, WIDTH, HEIGHT - 28, COL_BG);
    }

    fn prepare_screen(&mut self, screen: Screen) {
        self.ensure_panel_state();
        match screen {
            Screen::Insights | Screen::Slideshow | Screen::Settings => {
                self.clear_viewport();
                return;
            }
            _ => {}
        }
        self.fill_rect(0, 28, WIDTH, 8, COL_BG);
        self.fill_rect(0, 36, CONTENT_X, HEIGHT - 36, COL_BG);
        self.fill_rect(
            CONTENT_X + CONTENT_W,
            36,
            WIDTH - CONTENT_X - CONTENT_W,
            HEIGHT - 36,
            COL_BG,
        );
        self.fill_rect(0, 312, WIDTH, HEIGHT - 312, COL_BG);
        match screen {
            Screen::MainHybrid => {
                self.fill_rect(236, 36, GAP, 232, COL_BG);
                self.fill_rect(CONTENT_X, 268, CONTENT_W, 8, COL_BG);
            }
            Screen::MainOutdoor => {
                self.fill_rect(CONTENT_X, CONTENT_Y, CONTENT_W, 160 - CONTENT_Y, COL_BG);
                self.fill_rect(164, 160, GAP, 152, COL_BG);
                self.fill_rect(308, 160, GAP, 152, COL_BG);
                self.fill_rect(CONTENT_X, 232, CONTENT_W, GAP, COL_BG);
                self.fill_rect(CONTENT_X, 310, CONTENT_W, 2, COL_BG);
            }
            Screen::MainIndoor => {
                self.fill_rect(CONTENT_X, CONTENT_Y, CONTENT_W, 56 - CONTENT_Y, COL_BG);
                self.fill_rect(252, 56, GAP, 108, COL_BG);
                self.fill_rect(CONTENT_X, 164, CONTENT_W, GAP, COL_BG);
                self.fill_rect(164, 172, GAP, 138, COL_BG);
                self.fill_rect(308, 172, GAP, 138, COL_BG);
                self.fill_rect(CONTENT_X, 310, CONTENT_W, 2, COL_BG);
            }
            Screen::Hourly => {
                for x in [128, 236, 344] {
                    self.fill_rect(x, 36, GAP, 276, COL_BG);
                }
                self.fill_rect(CONTENT_X, 170, CONTENT_W, GAP, COL_BG);
            }
            Screen::Weekly => {
                self.fill_rect(CONTENT_X, CONTENT_Y, CONTENT_W, 204 - CONTENT_Y, COL_BG);
            }
            Screen::GraphPressure | Screen::GraphOutdoorTemp | Screen::GraphIndoorTemp => {
                self.fill_rect(CONTENT_X, CONTENT_Y, CONTENT_W, 58 - CONTENT_Y, COL_BG);
            }
            Screen::Insights | Screen::Slideshow | Screen::Settings => unreachable!(),
        }
    }

    fn text_width(font: &Font, text: &str) -> u16 {
        text.chars()
            .map(|ch| font.get(ch).advance as u32)
            .sum::<u32>()
            .min(WIDTH as u32) as u16
    }

    #[allow(clippy::too_many_arguments)]
    fn render_text(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        text: &str,
        font: &Font,
        fg: u16,
        bg: u16,
        align: Align,
    ) {
        self.render_text_fit(x, y, w, h, text, &[font], fg, bg, align);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_text_fit(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        text: &str,
        fonts: &[&Font],
        fg: u16,
        bg: u16,
        align: Align,
    ) {
        if fonts.is_empty() {
            return;
        }
        let (fitted, index) = fitted_text(text, fonts, w);
        self.render_text_raw(x, y, w, h, &fitted, fonts[index], fg, bg, align);
    }

    #[allow(clippy::too_many_arguments)]
    fn render_text_raw(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        text: &str,
        font: &Font,
        fg: u16,
        bg: u16,
        align: Align,
    ) {
        if x >= WIDTH || y >= HEIGHT || w == 0 || h == 0 {
            return;
        }
        let w = w.min(WIDTH - x);
        let h = h.min(HEIGHT - y);
        let text_width = Self::text_width(font, text);
        let start_x = match align {
            Align::Left => 0i32,
            Align::Center => (w as i32 - text_width as i32) / 2,
            Align::Right => w as i32 - text_width as i32,
        };

        const MAX_GLYPHS: usize = 96;
        let empty = font.get(' ');
        let mut positioned: [(i32, &Glyph); MAX_GLYPHS] = [(0, empty); MAX_GLYPHS];
        let mut count = 0usize;
        let mut pen_x = start_x;
        for ch in text.chars() {
            let glyph = font.get(ch);
            if count < MAX_GLYPHS {
                positioned[count] = (pen_x + glyph.x_offset as i32, glyph);
                count += 1;
            }
            pen_x += glyph.advance as i32;
        }

        if !self.set_window(x, y, w, h) {
            return;
        }
        let baseline = font.ascent as i32;
        let band_h = (TRANSFER_BYTES / 2 / w as usize).max(1).min(h as usize) as u16;
        self.dc.set_high();
        self.cs.set_low();
        let mut band_start = 0u16;
        while band_start < h {
            let rows = band_h.min(h - band_start);
            let pixels = w as usize * rows as usize;
            let bytes = pixels * 2;
            let hi = (bg >> 8) as u8;
            let lo = bg as u8;
            for chunk in self.transfer[..bytes].chunks_exact_mut(2) {
                chunk[0] = hi;
                chunk[1] = lo;
            }

            for &(glyph_x, glyph) in &positioned[..count] {
                let glyph_top = baseline + glyph.y_offset as i32;
                let glyph_bottom = glyph_top + glyph.height as i32;
                let row_from = glyph_top.max(band_start as i32);
                let row_to = glyph_bottom.min((band_start + rows) as i32);
                if row_from >= row_to {
                    continue;
                }
                let col_from = glyph_x.max(0);
                let col_to = (glyph_x + glyph.width as i32).min(w as i32);
                if col_from >= col_to {
                    continue;
                }
                for row in row_from..row_to {
                    let local_y = (row - glyph_top) as usize;
                    let row_base = (row - band_start as i32) as usize * w as usize * 2;
                    for col in col_from..col_to {
                        let local_x = (col - glyph_x) as usize;
                        let alpha = glyph_alpha(glyph.alpha, glyph.width, local_y, local_x);
                        if alpha == 0 {
                            continue;
                        }
                        let offset = row_base + col as usize * 2;
                        let current = ((self.transfer[offset] as u16) << 8)
                            | self.transfer[offset + 1] as u16;
                        let blended = blend_rgb565(fg, current, alpha);
                        self.transfer[offset] = (blended >> 8) as u8;
                        self.transfer[offset + 1] = blended as u8;
                    }
                }
            }

            let _ = self.spi.write(&self.transfer[..bytes]);
            band_start += rows;
        }
        self.cs.set_high();
    }

    fn hline(&mut self, x: u16, y: u16, w: u16, color: u16) {
        self.fill_rect(x, y, w, 1, color);
    }

    fn rounded_panel(&mut self, x: u16, y: u16, w: u16, h: u16, bg: u16, _border: u16) {
        self.fill_rect(x, y, w, h, bg);
    }

    fn draw_wifi_icon(&mut self, x: u16, y: u16, color: u16) {
        for (index, height) in [3u16, 5, 7, 9].into_iter().enumerate() {
            self.fill_rect(x + index as u16 * 3, y + 11 - height, 2, height, color);
        }
    }

    fn draw_sync_icon(&mut self, x: u16, y: u16, color: u16) {
        self.fill_rect(x, y, 12, 12, COL_BG);
        for (dx, dy) in [
            (3, 4),
            (3, 3),
            (4, 2),
            (5, 1),
            (6, 1),
            (7, 1),
            (8, 2),
            (9, 3),
            (9, 4),
        ] {
            self.fill_rect(x + dx, y + dy, 1, 1, color);
        }
        self.fill_rect(x + 8, y + 2, 3, 1, color);
        self.fill_rect(x + 9, y + 2, 1, 2, color);
        for (dx, dy) in [
            (9, 8),
            (9, 9),
            (8, 10),
            (7, 11),
            (6, 11),
            (5, 11),
            (4, 10),
            (3, 9),
            (3, 8),
        ] {
            self.fill_rect(x + dx, y + dy, 1, 1, color);
        }
        self.fill_rect(x + 1, y + 9, 3, 1, color);
        self.fill_rect(x + 2, y + 8, 1, 2, color);
    }

    fn draw_speaker_button(&mut self, summary_on: bool) {
        self.fill_rect(SPEAKER_X, SPEAKER_Y, 20, 16, COL_CARD);
        let color = if summary_on { COL_GREEN } else { COL_ACCENT };
        for (row, bits) in SPEAKER_20X16.iter().enumerate() {
            for (column, bit) in bits.as_bytes().iter().enumerate() {
                if *bit == b'#' {
                    self.fill_rect(
                        SPEAKER_X + column as u16,
                        SPEAKER_Y + row as u16,
                        1,
                        1,
                        color,
                    );
                }
            }
        }
    }

    fn draw_navigation(&mut self) {
        draw_chevron(self, 10, 160, true, COL_SUBTEXT);
        draw_chevron(self, 470, 160, false, COL_SUBTEXT);
    }

    fn draw_screen_decorations(&mut self, screen: Screen, summary_on: bool) {
        self.draw_navigation();
        if screen == Screen::MainHybrid {
            self.draw_speaker_button(summary_on);
        }
    }

    fn draw_header(
        &mut self,
        status: u8,
        location: &str,
        date: &str,
        time: &str,
        sync_pending: bool,
    ) {
        self.fill_rect(0, 0, WIDTH, 28, COL_BG);
        self.hline(0, 27, WIDTH, COL_BORDER);
        match status {
            1 => self.draw_wifi_icon(7, 9, COL_GREEN),
            2 => {
                self.draw_wifi_icon(7, 9, COL_RED);
                self.hline(7, 20, 12, COL_RED);
            }
            _ => self.draw_wifi_icon(7, 9, COL_AMBER),
        }
        if status == 2 {
            self.render_text(
                22,
                8,
                60,
                18,
                "Нет сети",
                &FONT_13_REG,
                COL_RED,
                COL_BG,
                Align::Left,
            );
            self.render_text_fit(
                84,
                8,
                62,
                18,
                location,
                &[&FONT_13_REG],
                COL_TEXT,
                COL_BG,
                Align::Left,
            );
        } else {
            self.render_text_fit(
                27,
                8,
                103,
                18,
                location,
                &[&FONT_13_REG],
                COL_TEXT,
                COL_BG,
                Align::Left,
            );
        }
        self.render_text(
            150,
            8,
            180,
            18,
            date,
            &FONT_13_REG,
            COL_SUBTEXT,
            COL_BG,
            Align::Center,
        );
        if sync_pending {
            self.draw_sync_icon(WIDTH - 106, 8, COL_AMBER);
        }
        self.render_text(
            WIDTH - 84,
            8,
            76,
            18,
            time,
            &FONT_13_REG,
            COL_TEXT,
            COL_BG,
            Align::Right,
        );
    }

    fn draw_main_static(&mut self) {
        self.rounded_panel(CONTENT_X, 36, 208, 232, COL_CARD, COL_PANEL_EDGE);
        self.fill_rect(CONTENT_X + 8, 36, 192, 2, COL_ACCENT);
        self.render_text_fit(
            CONTENT_X + 8,
            44,
            140,
            20,
            "НА УЛИЦЕ",
            &[&FONT_13_BOLD],
            COL_ACCENT,
            COL_CARD,
            Align::Left,
        );
        self.hline(CONTENT_X + 8, 182, 192, COL_PANEL_EDGE);

        let indoor_x = CONTENT_X + 208 + GAP;
        self.rounded_panel(indoor_x, 36, 208, 232, COL_CARD, COL_PANEL_EDGE);
        self.fill_rect(indoor_x + 8, 36, 192, 2, COL_AMBER);
        self.render_text_fit(
            indoor_x + 8,
            44,
            140,
            20,
            "В ДОМЕ",
            &[&FONT_13_BOLD],
            COL_AMBER,
            COL_CARD,
            Align::Left,
        );
        self.hline(indoor_x + 8, 182, 192, COL_PANEL_EDGE);

        for (y, label, w) in [
            (192, "Влажность:", 90),
            (216, "Ветер:", 62),
            (240, "Осадки:", 66),
        ] {
            self.render_text_fit(
                CONTENT_X + 8,
                y,
                w,
                18,
                label,
                &[&FONT_13_REG],
                COL_TEXT,
                COL_CARD,
                Align::Left,
            );
        }
        for (y, label, w) in [(202, "Влажность:", 90), (232, "Микроклимат:", 106)]
        {
            self.render_text_fit(
                indoor_x + 8,
                y,
                w,
                18,
                label,
                &[&FONT_13_REG],
                COL_TEXT,
                COL_CARD,
                Align::Left,
            );
        }

        self.rounded_panel(CONTENT_X, 276, CONTENT_W, 36, COL_CARD, COL_PANEL_EDGE);
    }

    fn draw_pressure_line(&mut self, value: &str, trend: &str, trend_color: u16) {
        const LINE_Y: u16 = 282;
        const LINE_H: u16 = 24;
        let layout = pressure_line_layout(value, trend);
        let x = PRESSURE_LINE_X + (PRESSURE_LINE_MAX_W - layout.total) / 2;
        let value_x = x + layout.label_w + layout.gap;
        let trend_x = value_x + layout.value_w + layout.gap;
        let right_edge = PRESSURE_LINE_X + PRESSURE_LINE_MAX_W;
        self.fill_rect(
            PRESSURE_LINE_X,
            LINE_Y,
            x - PRESSURE_LINE_X,
            LINE_H,
            COL_CARD,
        );
        self.fill_rect(x + layout.label_w, LINE_Y, layout.gap, LINE_H, COL_CARD);
        if !trend.is_empty() {
            self.fill_rect(
                value_x + layout.value_w,
                LINE_Y,
                layout.gap,
                LINE_H,
                COL_CARD,
            );
        }
        let right_start = if trend.is_empty() {
            value_x + layout.value_w
        } else {
            trend_x + layout.trend_w
        };
        self.fill_rect(
            right_start,
            LINE_Y,
            right_edge - right_start,
            LINE_H,
            COL_CARD,
        );
        self.render_text_fit(
            x,
            LINE_Y,
            layout.label_w,
            LINE_H,
            layout.label,
            &[layout.label_font],
            COL_SUBTEXT,
            COL_CARD,
            Align::Left,
        );
        self.render_text_fit(
            value_x,
            LINE_Y,
            layout.value_w,
            LINE_H,
            value,
            &[layout.value_font],
            COL_TEXT,
            COL_CARD,
            Align::Left,
        );
        if !trend.is_empty() {
            self.render_text_fit(
                trend_x,
                LINE_Y,
                layout.trend_w,
                LINE_H,
                trend,
                &[&FONT_13_BOLD],
                trend_color,
                COL_CARD,
                Align::Left,
            );
        }
    }

    fn draw_main(&mut self, fields: &Fields) {
        self.draw_main_static();
        let indoor_x = CONTENT_X + 208 + GAP;
        self.render_text_fit(
            CONTENT_X + 8,
            68,
            192,
            52,
            &fields.outdoor_temp,
            &[&FONT_44_BOLD, &FONT_18_BOLD],
            COL_TEXT,
            COL_CARD,
            Align::Center,
        );
        self.render_text_fit(
            CONTENT_X + 8,
            122,
            192,
            20,
            &fields.outdoor_feels,
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Center,
        );
        self.render_text_fit(
            indoor_x + 8,
            68,
            192,
            52,
            &fields.indoor_temp,
            &[&FONT_44_BOLD, &FONT_18_BOLD],
            COL_TEXT,
            COL_CARD,
            Align::Center,
        );
        self.render_text_fit(
            indoor_x + 8,
            122,
            192,
            20,
            &fields.indoor_feels,
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Center,
        );
        self.render_text_fit(
            CONTENT_X + 100,
            192,
            100,
            18,
            &fields.outdoor_humidity,
            &[&FONT_13_REG],
            COL_TEXT,
            COL_CARD,
            Align::Right,
        );
        self.render_text_fit(
            CONTENT_X + 74,
            216,
            126,
            18,
            &fields.outdoor_wind,
            &[&FONT_13_REG],
            COL_TEXT,
            COL_CARD,
            Align::Right,
        );
        self.render_text_fit(
            CONTENT_X + 78,
            240,
            122,
            18,
            &fields.outdoor_precip,
            &[&FONT_13_REG],
            COL_TEXT,
            COL_CARD,
            Align::Right,
        );
        self.render_text_fit(
            indoor_x + 120,
            202,
            80,
            18,
            &fields.indoor_humidity,
            &[&FONT_13_REG],
            COL_TEXT,
            COL_CARD,
            Align::Right,
        );
        let climate_color = climate_color(&fields.climate);
        self.render_text_fit(
            indoor_x + 120,
            232,
            80,
            18,
            &fields.climate,
            &[&FONT_13_BOLD],
            climate_color,
            COL_CARD,
            Align::Right,
        );
        let (_, trend_color) = pressure_trend_from_str(&fields.trend);
        self.draw_pressure_line(&fields.pressure_label, &fields.trend, trend_color);
    }

    fn update_main(&mut self, previous: &Fields, current: &Fields) {
        let indoor_x = CONTENT_X + 208 + GAP;
        if previous.outdoor_temp != current.outdoor_temp {
            self.render_text_fit(
                CONTENT_X + 8,
                68,
                192,
                52,
                &current.outdoor_temp,
                &[&FONT_44_BOLD, &FONT_18_BOLD],
                COL_TEXT,
                COL_CARD,
                Align::Center,
            );
        }
        if previous.outdoor_feels != current.outdoor_feels {
            self.render_text_fit(
                CONTENT_X + 8,
                122,
                192,
                20,
                &current.outdoor_feels,
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_CARD,
                Align::Center,
            );
        }
        if previous.indoor_temp != current.indoor_temp {
            self.render_text_fit(
                indoor_x + 8,
                68,
                192,
                52,
                &current.indoor_temp,
                &[&FONT_44_BOLD, &FONT_18_BOLD],
                COL_TEXT,
                COL_CARD,
                Align::Center,
            );
        }
        if previous.indoor_feels != current.indoor_feels {
            self.render_text_fit(
                indoor_x + 8,
                122,
                192,
                20,
                &current.indoor_feels,
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_CARD,
                Align::Center,
            );
        }
        if previous.outdoor_humidity != current.outdoor_humidity {
            self.render_text_fit(
                CONTENT_X + 100,
                192,
                100,
                18,
                &current.outdoor_humidity,
                &[&FONT_13_REG],
                COL_TEXT,
                COL_CARD,
                Align::Right,
            );
        }
        if previous.outdoor_wind != current.outdoor_wind {
            self.render_text_fit(
                CONTENT_X + 74,
                216,
                126,
                18,
                &current.outdoor_wind,
                &[&FONT_13_REG],
                COL_TEXT,
                COL_CARD,
                Align::Right,
            );
        }
        if previous.outdoor_precip != current.outdoor_precip {
            self.render_text_fit(
                CONTENT_X + 78,
                240,
                122,
                18,
                &current.outdoor_precip,
                &[&FONT_13_REG],
                COL_TEXT,
                COL_CARD,
                Align::Right,
            );
        }
        if previous.indoor_humidity != current.indoor_humidity {
            self.render_text_fit(
                indoor_x + 120,
                202,
                80,
                18,
                &current.indoor_humidity,
                &[&FONT_13_REG],
                COL_TEXT,
                COL_CARD,
                Align::Right,
            );
        }
        if previous.climate != current.climate {
            let color = climate_color(&current.climate);
            self.render_text_fit(
                indoor_x + 120,
                232,
                80,
                18,
                &current.climate,
                &[&FONT_13_BOLD],
                color,
                COL_CARD,
                Align::Right,
            );
        }
        if previous.pressure_label != current.pressure_label || previous.trend != current.trend {
            let (_, color) = pressure_trend_from_str(&current.trend);
            self.draw_pressure_line(&current.pressure_label, &current.trend, color);
        }
    }

    fn draw_weather_icon(&mut self, code: Option<u8>, x: u16, y: u16, color: u16) {
        let snow = matches!(code, Some(71..=77) | Some(85) | Some(86));
        let rain = matches!(code, Some(51..=67) | Some(80..=82) | Some(95..=99));
        let cloudy = rain || snow || matches!(code, Some(2..=3) | Some(45) | Some(48));
        if cloudy {
            self.fill_rect(x + 5, y + 10, 15, 7, color);
            self.fill_rect(x + 8, y + 7, 9, 5, color);
            if snow {
                for offset in [1u16, 5, 9] {
                    self.fill_rect(x + 7 + offset, y + 19, 2, 2, COL_TEXT);
                }
            } else if rain {
                for offset in [2u16, 8, 14] {
                    draw_line(self, x + offset, y + 18, x + offset - 1, y + 22, COL_ACCENT);
                }
            }
        } else {
            self.fill_rect(x + 9, y + 9, 7, 7, COL_AMBER);
            for offset in [1u16, 3, 5] {
                self.fill_rect(x + 12, y + offset, 1, 3, COL_AMBER);
                self.fill_rect(x + 12, y + 21 - offset, 1, 3, COL_AMBER);
                self.fill_rect(x + offset, y + 12, 3, 1, COL_AMBER);
                self.fill_rect(x + 22 - offset, y + 12, 3, 1, COL_AMBER);
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_metric_card(
        &mut self,
        x: u16,
        y: u16,
        w: u16,
        h: u16,
        label: &str,
        value: &str,
        sub: &str,
        color: u16,
        sub_color: u16,
    ) {
        self.rounded_panel(x, y, w, h, COL_GRAPH_BG, COL_BORDER);
        self.render_text_fit(
            x + 4,
            y + 5,
            w - 8,
            16,
            label,
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_GRAPH_BG,
            Align::Left,
        );
        self.render_text_fit(
            x + 4,
            y + 24,
            w - 8,
            24,
            value,
            &[&FONT_18_BOLD, &FONT_13_BOLD, &FONT_13_REG],
            color,
            COL_GRAPH_BG,
            Align::Left,
        );
        self.render_text_fit(
            x + 4,
            y + h - 19,
            w - 8,
            16,
            sub,
            &[&FONT_13_REG],
            sub_color,
            COL_GRAPH_BG,
            Align::Left,
        );
    }

    #[allow(clippy::too_many_arguments)]
    fn draw_graph<F>(
        &mut self,
        title: &str,
        points: &[GraphPoint],
        current: &str,
        color: u16,
        temperature_scale: bool,
        utc_offset_seconds: i32,
        formatter: F,
    ) where
        F: Fn(f32, bool) -> String,
    {
        self.render_text_fit(
            CONTENT_X,
            CONTENT_Y,
            290,
            20,
            title,
            &[&FONT_13_BOLD, &FONT_13_REG],
            COL_ACCENT,
            COL_BG,
            Align::Left,
        );
        self.render_text_fit(
            322,
            CONTENT_Y,
            130,
            20,
            current,
            &[&FONT_13_REG, &FONT_13_BOLD],
            COL_TEXT,
            COL_BG,
            Align::Right,
        );
        self.rounded_panel(CONTENT_X, 58, CONTENT_W, 254, COL_GRAPH_BG, COL_PANEL_EDGE);
        let mut clean: Vec<GraphPoint> = points
            .iter()
            .copied()
            .filter(|point| point.at_unix > 0 && point.value.is_finite())
            .collect();
        clean.sort_by_key(|point| point.at_unix);
        clean.dedup_by_key(|point| point.at_unix);
        if let Some(last) = clean.last() {
            let cutoff = last.at_unix.saturating_sub(24 * 3_600);
            clean.retain(|point| point.at_unix >= cutoff);
        }
        if clean.len() < 2 {
            self.render_text_fit(
                CONTENT_X + 12,
                150,
                CONTENT_W - 24,
                24,
                "Недостаточно данных для графика",
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
            return;
        }
        let points = clean.as_slice();

        let step = points.len().div_ceil(96).max(1);
        let mut sampled = [GraphPoint::default(); 96];
        let mut count = 0usize;
        for point in points.iter().step_by(step) {
            if count >= sampled.len() {
                break;
            }
            sampled[count] = *point;
            count += 1;
        }
        if count > 0 && count < sampled.len() {
            if let Some(last) = points.last() {
                if sampled[count - 1].at_unix != last.at_unix {
                    sampled[count] = *last;
                    count += 1;
                }
            }
        }
        let sampled = &sampled[..count];
        let mut low = sampled[0].value;
        let mut high = sampled[0].value;
        for point in sampled {
            low = low.min(point.value);
            high = high.max(point.value);
        }
        let min_span = if temperature_scale { 2.0 } else { 4.0 };
        let actual_span = (high - low).abs();
        let (lo, hi) = if actual_span < min_span {
            let mid = (low + high) * 0.5;
            (mid - min_span * 0.5, mid + min_span * 0.5)
        } else {
            let pad = (actual_span * 0.10).max(0.2);
            (low - pad, high + pad)
        };
        let range = (hi - lo).max(0.1);
        let fine = hi - lo < 5.0;

        const X0: u16 = 96;
        const X1: u16 = 432;
        const Y0: u16 = 74;
        const Y1: u16 = 282;
        for index in 0..5u16 {
            let y = Y0 + (Y1 - Y0) * index / 4;
            let value = hi - range * index as f32 / 4.0;
            self.hline(X0, y, X1 - X0, COL_BORDER);
            let label = formatter(value, fine);
            self.render_text_fit(
                36,
                y.saturating_sub(8),
                56,
                16,
                &label,
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Right,
            );
        }

        let first_unix = sampled[0].at_unix;
        let last_unix = sampled[count - 1].at_unix;
        let span = last_unix.saturating_sub(first_unix).max(1);
        for index in 0..5u16 {
            let x = X0 + (X1 - X0) * index / 4;
            self.fill_rect(x, Y0, 1, Y1 - Y0, COL_BORDER);
            let label = fmt_local_hhmm(first_unix + span * index as u64 / 4, utc_offset_seconds);
            self.render_text_fit(
                x.saturating_sub(22),
                Y1 + 6,
                44,
                16,
                &label,
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
        }

        let mut previous: Option<(u16, u16)> = None;
        for point in sampled {
            let fraction = point.at_unix.saturating_sub(first_unix) as f32 / span as f32;
            let x = X0 + ((X1 - X0) as f32 * fraction) as u16;
            let ratio = (point.value - lo) / range;
            let yf = Y1 as f32 - ratio * (Y1 - Y0) as f32;
            let y = if yf < Y0 as f32 {
                Y0
            } else if yf > Y1 as f32 {
                Y1
            } else {
                yf as u16
            };
            if let Some((px, py)) = previous {
                draw_line(self, px, py, x, y, color);
            }
            previous = Some((x, y));
        }
    }

    fn draw_weekly_chart(&mut self, forecast: &ForecastView) {
        self.fill_rect(CONTENT_X, 204, CONTENT_W, 106, COL_GRAPH_BG);
        let day_count = forecast.daily_len as usize;
        if day_count < 2 {
            self.render_text_fit(
                CONTENT_X,
                244,
                CONTENT_W,
                24,
                "Нет данных прогноза",
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
            return;
        }
        let mut low = f32::INFINITY;
        let mut high = f32::NEG_INFINITY;
        for day in forecast.daily.iter().take(day_count) {
            if let Some(value) = day.temperature_min_c {
                low = low.min(value);
            }
            if let Some(value) = day.temperature_max_c {
                high = high.max(value);
            }
        }
        if !low.is_finite() || !high.is_finite() {
            return;
        }
        let range = (high - low).max(1.0);
        const X0: u16 = 54;
        const X1: u16 = 426;
        const Y0: u16 = 224;
        const Y1: u16 = 290;
        let mut previous_max: Option<(u16, u16)> = None;
        let mut previous_min: Option<(u16, u16)> = None;
        for (index, day) in forecast.daily.iter().take(day_count).enumerate() {
            let x = X0 + ((X1 - X0) * index as u16 / (day_count - 1) as u16);
            if let Some(value) = day.temperature_max_c {
                let y = Y1 - ((value - low) / range * (Y1 - Y0) as f32) as u16;
                if let Some((px, py)) = previous_max {
                    draw_line(self, px, py, x, y, COL_AMBER);
                }
                self.fill_rect(x.saturating_sub(2), y.saturating_sub(2), 5, 5, COL_AMBER);
                self.render_text_fit(
                    x.saturating_sub(18),
                    y.saturating_sub(16),
                    36,
                    14,
                    &fmt_int_temp(Some(value)),
                    &[&FONT_13_REG],
                    COL_TEXT,
                    COL_GRAPH_BG,
                    Align::Center,
                );
                previous_max = Some((x, y));
            }
            if let Some(value) = day.temperature_min_c {
                let y = Y1 - ((value - low) / range * (Y1 - Y0) as f32) as u16;
                if let Some((px, py)) = previous_min {
                    draw_line(self, px, py, x, y, COL_ACCENT);
                }
                self.fill_rect(x.saturating_sub(2), y.saturating_sub(2), 5, 5, COL_ACCENT);
                self.render_text_fit(
                    x.saturating_sub(18),
                    (y + 6).min(CONTENT_BOTTOM - 14),
                    36,
                    14,
                    &fmt_int_temp(Some(value)),
                    &[&FONT_13_REG],
                    COL_SUBTEXT,
                    COL_GRAPH_BG,
                    Align::Center,
                );
                previous_min = Some((x, y));
            }
        }
    }

    fn draw_outdoor_screen(&mut self, fields: &Fields, data: &UiData<'_>) {
        let forecast = data.forecast;
        self.render_text_fit(
            CONTENT_X,
            CONTENT_Y,
            186,
            20,
            "ПОГОДА НА УЛИЦЕ",
            &[&FONT_13_BOLD],
            COL_ACCENT,
            COL_BG,
            Align::Left,
        );
        let sun = format!(
            "Восход {}   Закат {}",
            fmt_minutes(forecast.sunrise_minutes),
            fmt_minutes(forecast.sunset_minutes)
        );
        self.render_text_fit(
            220,
            CONTENT_Y,
            232,
            20,
            &sun,
            &[&FONT_13_REG],
            COL_TEXT,
            COL_BG,
            Align::Right,
        );
        self.render_text_fit(
            CONTENT_X,
            58,
            186,
            84,
            &fields.outdoor_temp,
            &[&FONT_58_BOLD, &FONT_44_BOLD, &FONT_18_BOLD],
            COL_TEXT,
            COL_BG,
            Align::Left,
        );
        let summary = weather_code_phrase(forecast.outdoor_weather_code);
        self.render_text_fit(
            220,
            58,
            232,
            20,
            summary,
            &[&FONT_13_BOLD, &FONT_13_REG],
            COL_TEXT,
            COL_BG,
            Align::Left,
        );
        self.render_text_fit(
            220,
            82,
            232,
            18,
            &fields.outdoor_feels,
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_BG,
            Align::Left,
        );
        let yesterday = forecast
            .yesterday_temperature_c
            .map(|value| {
                format!(
                    "Вчера в это время {}",
                    fmt_temp_pref(Some(value), data.config.detailed_temp)
                )
            })
            .unwrap_or_else(|| "Вчера в это время —".into());
        self.render_text_fit(
            220,
            104,
            232,
            18,
            &yesterday,
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_BG,
            Align::Left,
        );
        let today = forecast.daily.first();
        let range = format!(
            "Днём {}   Ночью {}",
            fmt_temp_pref(
                today.and_then(|day| day.temperature_max_c),
                data.config.detailed_temp
            ),
            fmt_temp_pref(
                today.and_then(|day| day.temperature_min_c),
                data.config.detailed_temp
            )
        );
        self.render_text_fit(
            220,
            126,
            232,
            18,
            &range,
            &[&FONT_13_REG],
            COL_TEXT,
            COL_BG,
            Align::Left,
        );

        let wind = fmt_wind_pref(forecast.outdoor_wind_ms, data.config.wind_speed_unit);
        let gust = forecast
            .outdoor_gust_ms
            .map(|value| {
                format!(
                    "порывы {}",
                    fmt_wind_pref(Some(value), data.config.wind_speed_unit)
                )
            })
            .unwrap_or_else(|| "порывы —".into());
        let pressure = fmt_pressure_pref(data.pressure_hpa, data.config.pressure_unit);
        let (trend, trend_color) = pressure_trend(data.pressure_history);
        let (uv_label, uv_value, uv_sub) = if forecast
            .outdoor_snow_depth_cm
            .is_some_and(|value| value >= 1.0)
        {
            (
                "Снежный покров",
                format!("{:.0} см", forecast.outdoor_snow_depth_cm.unwrap_or(0.0)),
                String::new(),
            )
        } else {
            (
                "УФ-индекс",
                forecast
                    .outdoor_uv_index
                    .map(|value| format!("{}", value as u16))
                    .unwrap_or_else(|| "—".into()),
                uv_phrase(forecast.outdoor_uv_index).into(),
            )
        };

        let (visibility_value, visibility_sub) = match forecast.outdoor_visibility_km {
            Some(value) if value.is_finite() && value > 0.0 => {
                if value < 1.0 {
                    (format!("{:.0} м", value * 1000.0), "очень низкая")
                } else if value < 5.0 {
                    (format!("{value:.1} км"), "низкая")
                } else if value < 10.0 {
                    (format!("{value:.0} км"), "умеренная")
                } else {
                    (format!("{value:.0} км"), "хорошая")
                }
            }
            _ => ("н/д".into(), "нет данных"),
        };
        let (aqi_value, aqi_color, aqi_sub) = match forecast.outdoor_aqi_eu {
            Some(value) if value <= 25 => (format!("{value}"), COL_GREEN, "хороший"),
            Some(value) if value <= 40 => (format!("{value}"), COL_ACCENT, "умеренный"),
            Some(value) if value <= 60 => (format!("{value}"), COL_YELLOW, "заметный"),
            Some(value) if value <= 80 => (format!("{value}"), COL_AMBER, "загрязнённый"),
            Some(value) => (format!("{value}"), COL_RED, "плохой"),
            None => ("н/д".into(), COL_SUBTEXT, "нет данных"),
        };

        let card_w = 136;
        self.draw_metric_card(
            CONTENT_X,
            160,
            card_w,
            72,
            "Ветер",
            &wind,
            &gust,
            COL_TEXT,
            COL_SUBTEXT,
        );
        self.draw_metric_card(
            CONTENT_X + card_w + GAP,
            160,
            card_w,
            72,
            "Влажность",
            &fields.outdoor_humidity,
            "",
            COL_TEXT,
            COL_SUBTEXT,
        );
        self.draw_metric_card(
            CONTENT_X + (card_w + GAP) * 2,
            160,
            card_w,
            72,
            "Давление",
            &pressure,
            trend,
            COL_TEXT,
            trend_color,
        );
        self.draw_metric_card(
            CONTENT_X,
            238,
            card_w,
            72,
            uv_label,
            &uv_value,
            &uv_sub,
            COL_TEXT,
            COL_SUBTEXT,
        );
        self.draw_metric_card(
            CONTENT_X + card_w + GAP,
            238,
            card_w,
            72,
            "Видимость",
            &visibility_value,
            visibility_sub,
            COL_TEXT,
            COL_SUBTEXT,
        );
        self.draw_metric_card(
            CONTENT_X + (card_w + GAP) * 2,
            238,
            card_w,
            72,
            "Воздух (AQI)",
            &aqi_value,
            aqi_sub,
            aqi_color,
            COL_SUBTEXT,
        );
    }

    fn draw_humidity_bar(&mut self, x: u16, y: u16, w: u16, h: u16, humidity: Option<f32>) {
        self.fill_rect(x, y, w, h, COL_GRAPH_BG);
        let norm_start = w * 40 / 100;
        let norm_end = w * 60 / 100;
        self.fill_rect(x + norm_start, y, norm_end - norm_start, h, COL_GREEN);
        if let Some(value) = humidity {
            let clamped = value.clamp(0.0, 100.0);
            let marker = ((clamped / 100.0) * (w - 3) as f32) as u16;
            self.fill_rect(x + marker, y, 3, h, COL_TEXT);
        }
    }

    fn draw_indoor_screen(&mut self, fields: &Fields, data: &UiData<'_>) {
        self.render_text_fit(
            CONTENT_X,
            CONTENT_Y,
            196,
            20,
            "КЛИМАТ В ДОМЕ",
            &[&FONT_13_BOLD],
            COL_AMBER,
            COL_BG,
            Align::Left,
        );

        self.fill_rect(CONTENT_X, 56, 224, 108, COL_CARD);
        self.render_text_fit(
            CONTENT_X + 8,
            64,
            208,
            64,
            &fields.indoor_temp,
            &[&FONT_58_BOLD, &FONT_44_BOLD],
            COL_TEXT,
            COL_CARD,
            Align::Left,
        );
        self.render_text_fit(
            CONTENT_X + 8,
            136,
            208,
            20,
            &fields.indoor_feels,
            &[&FONT_15_REG, &FONT_13_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Left,
        );

        let climate_x = 260;
        self.fill_rect(climate_x, 56, 192, 108, COL_CARD);
        self.render_text_fit(
            climate_x + 8,
            64,
            176,
            18,
            "Микроклимат",
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Left,
        );
        self.render_text_fit(
            climate_x + 8,
            82,
            176,
            24,
            &fields.climate,
            &[&FONT_18_BOLD],
            climate_color(&fields.climate),
            COL_CARD,
            Align::Left,
        );
        self.hline(272, 110, 168, COL_PANEL_EDGE);
        self.render_text_fit(
            climate_x + 8,
            118,
            176,
            18,
            "Точка росы",
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Left,
        );
        self.render_text_fit(
            climate_x + 8,
            136,
            176,
            24,
            &fields.dew_point,
            &[&FONT_18_BOLD],
            COL_TEXT,
            COL_CARD,
            Align::Left,
        );

        let card_w = 136;
        for x in [
            CONTENT_X,
            CONTENT_X + card_w + GAP,
            CONTENT_X + (card_w + GAP) * 2,
        ] {
            self.fill_rect(x, 172, card_w, 138, COL_CARD);
        }

        self.render_text_fit(
            CONTENT_X + 6,
            182,
            card_w - 12,
            18,
            "Влажность",
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Left,
        );
        self.render_text_fit(
            CONTENT_X + 6,
            208,
            card_w - 12,
            26,
            &fields.indoor_humidity,
            &[&FONT_18_BOLD, &FONT_15_REG],
            COL_TEXT,
            COL_CARD,
            Align::Left,
        );
        self.draw_humidity_bar(CONTENT_X + 12, 246, 112, 6, data.indoor_humidity_pct);
        self.render_text_fit(
            CONTENT_X + 6,
            280,
            card_w - 12,
            18,
            "Норма 40–60%",
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Left,
        );

        let pressure_x = CONTENT_X + card_w + GAP;
        self.render_text_fit(
            pressure_x + 6,
            182,
            card_w - 12,
            18,
            "Давление",
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Left,
        );
        self.render_text_fit(
            pressure_x + 6,
            216,
            card_w - 12,
            26,
            &fields.pressure_label,
            &[&FONT_18_BOLD, &FONT_15_REG],
            COL_TEXT,
            COL_CARD,
            Align::Left,
        );
        if !fields.trend.is_empty() {
            let (_, trend_color) = pressure_trend(data.pressure_history);
            self.render_text_fit(
                pressure_x + 6,
                280,
                card_w - 12,
                18,
                &fields.trend,
                &[&FONT_13_BOLD],
                trend_color,
                COL_CARD,
                Align::Left,
            );
        }

        let history_x = pressure_x + card_w + GAP;
        self.render_text_fit(
            history_x + 6,
            182,
            card_w - 12,
            18,
            "За 24 часа",
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Left,
        );
        let (min_temp, max_temp) = indoor_history_range(data.indoor_temp_history);
        let min_temp = min_temp.or(data.indoor_c);
        let max_temp = max_temp.or(data.indoor_c);
        for (y, label, value) in [
            (
                214,
                "Мин",
                fmt_temp_pref(min_temp, data.config.detailed_temp),
            ),
            (
                242,
                "Макс",
                fmt_temp_pref(max_temp, data.config.detailed_temp),
            ),
        ] {
            self.render_text_fit(
                history_x + 6,
                y,
                40,
                20,
                label,
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_CARD,
                Align::Left,
            );
            self.render_text_fit(
                history_x + 52,
                y,
                78,
                20,
                &value,
                &[&FONT_13_BOLD],
                COL_TEXT,
                COL_CARD,
                Align::Right,
            );
        }
        let average = indoor_history_average(data.indoor_temp_history, data.indoor_c);
        self.render_text_fit(
            history_x + 6,
            280,
            card_w - 12,
            18,
            &format!(
                "Средняя {}",
                fmt_temp_pref(average, data.config.detailed_temp)
            ),
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Left,
        );
    }

    fn update_outdoor(&mut self, previous: &Fields, current: &Fields, data: &UiData<'_>) {
        if previous.outdoor_temp != current.outdoor_temp {
            self.render_text_fit(
                CONTENT_X,
                58,
                186,
                84,
                &current.outdoor_temp,
                &[&FONT_58_BOLD, &FONT_44_BOLD, &FONT_18_BOLD],
                COL_TEXT,
                COL_BG,
                Align::Left,
            );
        }
        if previous.outdoor_feels != current.outdoor_feels {
            self.render_text_fit(
                220,
                82,
                232,
                18,
                &current.outdoor_feels,
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_BG,
                Align::Left,
            );
        }
        if previous.outdoor_humidity != current.outdoor_humidity {
            let x = CONTENT_X + 136 + GAP + 4;
            self.render_text_fit(
                x,
                184,
                128,
                24,
                &current.outdoor_humidity,
                &[&FONT_18_BOLD, &FONT_13_BOLD, &FONT_13_REG],
                COL_TEXT,
                COL_GRAPH_BG,
                Align::Left,
            );
        }
        if previous.outdoor_precip != current.outdoor_precip {
            let x = CONTENT_X + 136 + GAP + 4;
            self.render_text_fit(
                x,
                213,
                128,
                16,
                &current.outdoor_precip,
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Left,
            );
        }
        if previous.pressure_label != current.pressure_label || previous.trend != current.trend {
            let x = CONTENT_X + (136 + GAP) * 2 + 4;
            self.render_text_fit(
                x,
                184,
                128,
                24,
                &current.pressure_label,
                &[&FONT_18_BOLD, &FONT_13_BOLD, &FONT_13_REG],
                COL_TEXT,
                COL_GRAPH_BG,
                Align::Left,
            );
            let (_, trend_color) = pressure_trend(data.pressure_history);
            self.render_text_fit(
                x,
                213,
                128,
                16,
                &current.trend,
                &[&FONT_13_REG],
                trend_color,
                COL_GRAPH_BG,
                Align::Left,
            );
        }
    }

    fn update_indoor(
        &mut self,
        previous: &Fields,
        current: &Fields,
        data: &UiData<'_>,
        history_changed: bool,
    ) {
        if previous.indoor_temp != current.indoor_temp {
            self.render_text_fit(
                CONTENT_X + 8,
                64,
                208,
                64,
                &current.indoor_temp,
                &[&FONT_58_BOLD, &FONT_44_BOLD],
                COL_TEXT,
                COL_CARD,
                Align::Left,
            );
        }
        if previous.indoor_feels != current.indoor_feels {
            self.render_text_fit(
                CONTENT_X + 8,
                136,
                208,
                20,
                &current.indoor_feels,
                &[&FONT_15_REG, &FONT_13_REG],
                COL_SUBTEXT,
                COL_CARD,
                Align::Left,
            );
        }
        if previous.indoor_humidity != current.indoor_humidity {
            self.render_text_fit(
                CONTENT_X + 6,
                208,
                124,
                26,
                &current.indoor_humidity,
                &[&FONT_18_BOLD, &FONT_15_REG],
                COL_TEXT,
                COL_CARD,
                Align::Left,
            );
            self.draw_humidity_bar(CONTENT_X + 12, 246, 112, 6, data.indoor_humidity_pct);
        }
        if previous.climate != current.climate {
            self.render_text_fit(
                268,
                82,
                176,
                24,
                &current.climate,
                &[&FONT_18_BOLD],
                climate_color(&current.climate),
                COL_CARD,
                Align::Left,
            );
        }
        if previous.dew_point != current.dew_point {
            self.render_text_fit(
                268,
                136,
                176,
                24,
                &current.dew_point,
                &[&FONT_18_BOLD],
                COL_TEXT,
                COL_CARD,
                Align::Left,
            );
        }
        if previous.pressure_label != current.pressure_label {
            let x = CONTENT_X + 136 + GAP + 6;
            self.render_text_fit(
                x,
                216,
                124,
                26,
                &current.pressure_label,
                &[&FONT_18_BOLD, &FONT_15_REG],
                COL_TEXT,
                COL_CARD,
                Align::Left,
            );
        }
        if previous.trend != current.trend {
            let x = CONTENT_X + 136 + GAP + 6;
            let (_, trend_color) = pressure_trend(data.pressure_history);
            self.render_text_fit(
                x,
                280,
                124,
                18,
                &current.trend,
                &[&FONT_13_BOLD],
                trend_color,
                COL_CARD,
                Align::Left,
            );
        }
        if history_changed {
            let history_x = CONTENT_X + 136 + GAP + 136 + GAP;
            let (min_temp, max_temp) = indoor_history_range(data.indoor_temp_history);
            let min_temp = min_temp.or(data.indoor_c);
            let max_temp = max_temp.or(data.indoor_c);
            for (y, label, value) in [
                (
                    214,
                    "Мин",
                    fmt_temp_pref(min_temp, data.config.detailed_temp),
                ),
                (
                    242,
                    "Макс",
                    fmt_temp_pref(max_temp, data.config.detailed_temp),
                ),
            ] {
                self.render_text_fit(
                    history_x + 6,
                    y,
                    40,
                    20,
                    label,
                    &[&FONT_13_REG],
                    COL_SUBTEXT,
                    COL_CARD,
                    Align::Left,
                );
                self.render_text_fit(
                    history_x + 52,
                    y,
                    78,
                    20,
                    &value,
                    &[&FONT_13_BOLD],
                    COL_TEXT,
                    COL_CARD,
                    Align::Right,
                );
            }
            let average = indoor_history_average(data.indoor_temp_history, data.indoor_c);
            self.render_text_fit(
                history_x + 6,
                280,
                124,
                18,
                &format!(
                    "Средняя {}",
                    fmt_temp_pref(average, data.config.detailed_temp)
                ),
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_CARD,
                Align::Left,
            );
        }
    }

    fn draw_hourly_screen(&mut self, forecast: &ForecastView, config: &StationConfig) {
        for index in 0..HOURLY_SLOTS {
            let x = CONTENT_X + (index % 4) as u16 * (100 + GAP);
            let y = CONTENT_Y + 2 + (index / 4) as u16 * (134 + GAP);
            self.rounded_panel(x, y, 100, 134, COL_GRAPH_BG, COL_BORDER);
            if index >= forecast.hourly_len as usize {
                continue;
            }
            let hour = &forecast.hourly[index];
            let time = if hour.at_unix > 0 {
                fmt_local_hhmm(hour.at_unix, config.utc_offset_seconds)
            } else {
                format!("+{}ч", index)
            };
            self.render_text_fit(
                x + 4,
                y + 6,
                92,
                20,
                &time,
                &[&FONT_13_BOLD, &FONT_13_REG],
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
            self.draw_weather_icon(hour.weather_code, x + 38, y + 28, COL_TEXT);
            self.render_text_fit(
                x + 4,
                y + 56,
                92,
                28,
                &fmt_temp_pref(hour.temperature_c, config.detailed_temp),
                &[&FONT_18_BOLD, &FONT_15_REG, &FONT_13_REG],
                COL_TEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
            let prob = hour
                .precipitation_probability_pct
                .map(|v| v as u16)
                .unwrap_or(0);
            let precip_color = if prob == 0 { COL_MUTED } else { COL_ACCENT };
            self.render_text_fit(
                x + 4,
                y + 90,
                92,
                16,
                &format!("Осадки {}%", prob),
                &[&FONT_13_REG],
                precip_color,
                COL_GRAPH_BG,
                Align::Center,
            );
            self.render_text_fit(
                x + 4,
                y + 108,
                92,
                16,
                &fmt_wind_pref(hour.wind_ms, config.wind_speed_unit),
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
        }
    }

    fn draw_weekly_screen(&mut self, forecast: &ForecastView, config: &StationConfig) {
        for index in 0..DAILY_SLOTS {
            let x = CONTENT_X + index as u16 * (57 + 4);
            self.fill_rect(x, 34, 57, 164, COL_GRAPH_BG);
            if index >= forecast.daily_len as usize {
                continue;
            }
            let day = &forecast.daily[index];
            let weekend = day.weekday >= 5;
            self.render_text(
                x,
                38,
                57,
                18,
                weekday_short(day.weekday),
                &FONT_13_BOLD,
                if weekend { COL_ACCENT } else { COL_MUTED },
                COL_GRAPH_BG,
                Align::Center,
            );
            self.render_text(
                x,
                56,
                57,
                16,
                &format!("{:02}.{:02}", day.day, day.month),
                &FONT_13_REG,
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
            self.draw_weather_icon(day.weather_code, x + 18, 74, COL_TEXT);
            self.render_text(
                x,
                102,
                57,
                20,
                &fmt_temp_pref(day.temperature_max_c, config.detailed_temp),
                &FONT_13_BOLD,
                COL_TEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
            self.render_text(
                x,
                120,
                57,
                16,
                &fmt_temp_pref(day.temperature_min_c, config.detailed_temp),
                &FONT_13_REG,
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
            self.render_text(
                x,
                138,
                57,
                16,
                &fmt_percent(day.precipitation_probability_pct),
                &FONT_13_REG,
                COL_ACCENT,
                COL_GRAPH_BG,
                Align::Center,
            );
            let sum = day
                .precipitation_sum_mm
                .filter(|value| *value >= 0.1)
                .map(|value| format!("{:.1} мм", value))
                .unwrap_or_else(|| "сухо".into());
            self.render_text(
                x,
                154,
                57,
                16,
                &sum,
                &FONT_13_REG,
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
            self.render_text(
                x,
                170,
                57,
                14,
                &fmt_wind_pref(day.wind_ms, config.wind_speed_unit),
                &FONT_13_REG,
                COL_MUTED,
                COL_GRAPH_BG,
                Align::Center,
            );
        }
        self.draw_weekly_chart(forecast);
    }

    fn draw_insights_screen(&mut self, data: &UiData<'_>) {
        let cards = insight_cards(data);
        let row_h = 46u16;
        for (index, card) in cards.iter().enumerate() {
            let y = CONTENT_Y + index as u16 * row_h;
            self.hline(CONTENT_X, y + row_h - 2, CONTENT_W, COL_BORDER);
            self.render_text_fit(
                CONTENT_X,
                y + 6,
                104,
                20,
                card.title,
                &[&FONT_13_BOLD, &FONT_13_REG],
                COL_TEXT,
                COL_BG,
                Align::Left,
            );
            let color = grade_color(card.grade);
            self.fill_rect(136, y + 3, 102, row_h - 8, COL_GRAPH_BG);
            self.render_text_fit(
                140,
                y + 7,
                94,
                row_h - 16,
                card.grade,
                &[&FONT_13_BOLD, &FONT_13_REG],
                color,
                COL_GRAPH_BG,
                Align::Center,
            );
            self.render_text_fit(
                244,
                y + 6,
                208,
                row_h - 10,
                &card.text,
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_BG,
                Align::Left,
            );
        }
    }

    fn draw_qr_block(&mut self, url: &str, host_port: &str) {
        let version = Version::new(5);
        let mut tempbuffer = [0u8; Version::new(5).buffer_len()];
        let mut outbuffer = [0u8; Version::new(5).buffer_len()];
        let Ok(qr) = QrCode::encode_text(
            url,
            &mut tempbuffer,
            &mut outbuffer,
            QrCodeEcc::Medium,
            version,
            version,
            None,
            true,
        ) else {
            return;
        };
        let modules = qr.size() as u16;
        let side = modules + 4;
        let col_x = 276u16;
        let col_w = 176u16;
        let title_y = CONTENT_Y;
        let address_y = 276u16;
        let qr_top = 62u16;
        let qr_bottom = 266u16;
        let qr_area_h = qr_bottom - qr_top;
        let mut scale = 1u16;
        let mut best_distance = u16::MAX;
        for candidate in 1..=8u16 {
            let total = side * candidate;
            if total > col_w || total > qr_area_h {
                break;
            }
            let distance = if (140..=165).contains(&total) {
                0
            } else {
                total.abs_diff(152)
            };
            if distance < best_distance {
                best_distance = distance;
                scale = candidate;
            }
        }
        let total = side * scale;
        let quiet = 2 * scale;
        let qr_x = col_x + (col_w - total) / 2;
        let qr_y = qr_top + (qr_area_h - total) / 2;
        self.render_text_fit(
            col_x,
            title_y,
            col_w,
            20,
            "Настройка с телефона",
            &[&FONT_13_BOLD, &FONT_13_REG],
            COL_ACCENT,
            COL_BG,
            Align::Center,
        );
        self.fill_rect(qr_x, qr_y, total, total, COL_WHITE);
        for row in 0..modules {
            for column in 0..modules {
                if qr.get_module(column as i32, row as i32) {
                    self.fill_rect(
                        qr_x + quiet + column * scale,
                        qr_y + quiet + row * scale,
                        scale,
                        scale,
                        COL_QR_DARK,
                    );
                }
            }
        }
        self.render_text_fit(
            col_x,
            address_y,
            col_w,
            20,
            host_port,
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_BG,
            Align::Center,
        );
    }

    fn draw_wifi_setup_panel(&mut self) {
        self.rounded_panel(276, 92, 176, 156, COL_GRAPH_BG, COL_BORDER);
        self.render_text_fit(
            276,
            126,
            176,
            22,
            "Подключите Wi-Fi",
            &[&FONT_13_BOLD, &FONT_13_REG],
            COL_ACCENT,
            COL_GRAPH_BG,
            Align::Center,
        );
        self.render_text_fit(
            276,
            158,
            176,
            20,
            "для настройки",
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_GRAPH_BG,
            Align::Center,
        );
        self.render_text_fit(
            276,
            180,
            176,
            20,
            "с телефона",
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_GRAPH_BG,
            Align::Center,
        );
    }

    fn draw_settings_screen(&mut self, data: &UiData<'_>) {
        let (wifi, wifi_color) = match data.wifi_status {
            1 => ("Подключено", COL_GREEN),
            2 => ("Нет сети", COL_RED),
            _ => ("Подключение", COL_AMBER),
        };
        let ip = data
            .wifi_ip
            .map(|octets| format!("{}.{}.{}.{}", octets[0], octets[1], octets[2], octets[3]))
            .unwrap_or_else(|| "—".into());
        let config = data.config;
        let units = format!(
            "{}, {}",
            pressure_unit_label(config.pressure_unit),
            config.wind_speed_unit.label()
        );
        let rows: [(&str, String, u16); 7] = [
            ("Город", config.location_name.clone(), COL_TEXT),
            ("Сеть", wifi.into(), wifi_color),
            ("IP", ip, COL_TEXT),
            ("Яркость", format!("{}%", data.current_brightness), COL_TEXT),
            ("Звук", format!("{}%", config.volume_pct), COL_TEXT),
            ("Диктор", voice_label(config.voice_profile).into(), COL_TEXT),
            ("Единицы", units, COL_TEXT),
        ];
        self.render_text_fit(
            CONTENT_X,
            CONTENT_Y,
            236,
            20,
            "НАСТРОЙКИ",
            &[&FONT_13_BOLD],
            COL_ACCENT,
            COL_BG,
            Align::Left,
        );
        for (index, (label, value, color)) in rows.iter().enumerate() {
            let y = 66 + index as u16 * 34;
            self.hline(CONTENT_X, y + 28, 236, COL_BORDER);
            self.render_text_fit(
                CONTENT_X,
                y,
                84,
                20,
                label,
                &[&FONT_13_REG],
                COL_TEXT,
                COL_BG,
                Align::Left,
            );
            self.render_text_fit(
                112,
                y,
                152,
                20,
                value,
                &[&FONT_13_REG],
                *color,
                COL_BG,
                Align::Right,
            );
        }

        match data.wifi_ip {
            Some(_) => {
                self.draw_qr_block(&config_url(data.wifi_ip), &config_host_port(data.wifi_ip))
            }
            None => self.draw_wifi_setup_panel(),
        }
    }

    fn draw_slideshow_screen(&mut self, slot: Option<u8>) {
        if let Some(slot) = slot {
            const BAND_ROWS: u16 = 8;
            let total_rows = HEIGHT - 28;
            let mut row = 0u16;
            let mut ok = true;
            while row < total_rows {
                let rows = BAND_ROWS.min(total_rows - row);
                let bytes = WIDTH as usize * rows as usize * 2;
                let offset = row as usize * WIDTH as usize * 2;
                if crate::storage::read_photo_chunk(slot, offset, &mut self.transfer[..bytes])
                    .is_err()
                {
                    ok = false;
                    break;
                }
                if self.set_window(0, 28 + row, WIDTH, rows) {
                    self.dc.set_high();
                    self.cs.set_low();
                    let _ = self.spi.write(&self.transfer[..bytes]);
                    self.cs.set_high();
                }
                row += rows;
            }
            if ok {
                return;
            }
        }
        self.rounded_panel(CONTENT_X, 36, CONTENT_W, 264, COL_GRAPH_BG, COL_BORDER);
        self.render_text_fit(
            CONTENT_X,
            120,
            CONTENT_W,
            24,
            "Нет фотографий",
            &[&FONT_18_BOLD],
            COL_TEXT,
            COL_GRAPH_BG,
            Align::Center,
        );
        self.render_text_fit(
            CONTENT_X,
            154,
            CONTENT_W,
            22,
            "Загрузите их через настройки",
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_GRAPH_BG,
            Align::Center,
        );
    }

    fn draw_screen_static(&mut self, screen: Screen, fields: &Fields, data: &UiData<'_>) {
        self.reset_animation();
        match screen {
            Screen::MainHybrid => self.draw_main(fields),
            Screen::MainOutdoor => self.draw_outdoor_screen(fields, data),
            Screen::MainIndoor => self.draw_indoor_screen(fields, data),
            Screen::Hourly => self.draw_hourly_screen(data.forecast, data.config),
            Screen::Weekly => self.draw_weekly_screen(data.forecast, data.config),
            Screen::GraphPressure => {
                let current = fmt_pressure_pref(data.pressure_hpa, data.config.pressure_unit);
                self.draw_graph(
                    "АТМОСФЕРНОЕ ДАВЛЕНИЕ (24 Ч)",
                    data.pressure_history,
                    &current,
                    COL_ACCENT,
                    false,
                    data.config.utc_offset_seconds,
                    |value, _fine| fmt_pressure_value(value, data.config.pressure_unit),
                );
            }
            Screen::GraphOutdoorTemp => {
                let points =
                    &data.forecast.outdoor_graph[..data.forecast.outdoor_graph_len as usize];
                self.draw_graph(
                    "ТЕМПЕРАТУРА НА УЛИЦЕ (24 Ч)",
                    points,
                    &fmt_temp_pref(data.outdoor_c, data.config.detailed_temp),
                    COL_ACCENT,
                    true,
                    data.config.utc_offset_seconds,
                    |value, fine| {
                        if fine {
                            fmt_temp_pref(Some(value), data.config.detailed_temp)
                        } else {
                            fmt_int_temp(Some(value))
                        }
                    },
                );
            }
            Screen::GraphIndoorTemp => {
                let current = fmt_temp_pref(data.indoor_c, data.config.detailed_temp);
                self.draw_graph(
                    "ТЕМПЕРАТУРА В ДОМЕ (24 Ч)",
                    data.indoor_temp_history,
                    &current,
                    COL_AMBER,
                    true,
                    data.config.utc_offset_seconds,
                    |value, fine| {
                        if fine {
                            fmt_temp_pref(Some(value), data.config.detailed_temp)
                        } else {
                            fmt_int_temp(Some(value))
                        }
                    },
                );
            }
            Screen::Insights => self.draw_insights_screen(data),
            Screen::Slideshow => self.draw_slideshow_screen(data.active_photo_slot),
            Screen::Settings => self.draw_settings_screen(data),
        }
    }

    pub async fn render(&mut self, ui: &UiState, data: &UiData<'_>) {
        let cache = RenderCache::from(ui, data);
        let previous = self.cache.take();
        let previous_summary = previous.as_ref().map(|previous| previous.summary_on);
        let revision_changed = previous
            .as_ref()
            .is_some_and(|previous| previous.config_revision != cache.config_revision);
        let full = self.current_screen != Some(ui.screen) || previous.is_none() || revision_changed;
        let mut content_redrawn = full;
        if full {
            self.prepare_screen(ui.screen);
            self.reset_animation();
            self.draw_header(
                cache.wifi_status,
                &data.config.location_name,
                &cache.fields.date,
                &cache.fields.time,
                cache.sync_pending,
            );
            self.draw_screen_static(ui.screen, &cache.fields, data);
        } else {
            let previous = previous.as_ref().unwrap();
            if previous.wifi_status != cache.wifi_status
                || previous.sync_pending != cache.sync_pending
                || previous.fields.date != cache.fields.date
            {
                self.draw_header(
                    cache.wifi_status,
                    &data.config.location_name,
                    &cache.fields.date,
                    &cache.fields.time,
                    cache.sync_pending,
                );
            } else if previous.fields.time != cache.fields.time {
                self.render_text(
                    WIDTH - 84,
                    8,
                    76,
                    18,
                    &cache.fields.time,
                    &FONT_13_REG,
                    COL_TEXT,
                    COL_BG,
                    Align::Right,
                );
            }
            match ui.screen {
                Screen::MainHybrid => {
                    let weather_changed = previous.fields.weather_changed(&cache.fields);
                    let forecast_changed = previous.forecast != cache.forecast;
                    if weather_changed && !forecast_changed {
                        self.update_main(&previous.fields, &cache.fields);
                    } else if weather_changed || forecast_changed {
                        self.draw_screen_static(ui.screen, &cache.fields, data);
                        content_redrawn = true;
                    }
                }
                Screen::MainOutdoor => {
                    if previous.forecast != cache.forecast {
                        self.draw_screen_static(ui.screen, &cache.fields, data);
                        content_redrawn = true;
                    } else if previous.fields.outdoor_sensor_changed(&cache.fields) {
                        self.update_outdoor(&previous.fields, &cache.fields, data);
                    }
                }
                Screen::MainIndoor => {
                    if previous.fields.indoor_sensor_changed(&cache.fields)
                        || previous.indoor_temp_history_sig != cache.indoor_temp_history_sig
                    {
                        self.update_indoor(
                            &previous.fields,
                            &cache.fields,
                            data,
                            previous.indoor_temp_history_sig != cache.indoor_temp_history_sig,
                        );
                    }
                }
                Screen::Hourly | Screen::Weekly => {
                    if previous.forecast != cache.forecast {
                        self.draw_screen_static(ui.screen, &cache.fields, data);
                        content_redrawn = true;
                    }
                }
                Screen::GraphPressure => {
                    if previous.pressure_history_sig != cache.pressure_history_sig {
                        self.draw_screen_static(ui.screen, &cache.fields, data);
                        content_redrawn = true;
                    } else if previous.fields.pressure_label != cache.fields.pressure_label {
                        self.render_text_fit(
                            322,
                            CONTENT_Y,
                            130,
                            20,
                            &cache.fields.pressure_label,
                            &[&FONT_13_REG, &FONT_13_BOLD],
                            COL_TEXT,
                            COL_BG,
                            Align::Right,
                        );
                    }
                }
                Screen::GraphOutdoorTemp => {
                    if previous.forecast != cache.forecast {
                        self.draw_screen_static(ui.screen, &cache.fields, data);
                        content_redrawn = true;
                    } else if previous.fields.outdoor_temp != cache.fields.outdoor_temp {
                        self.render_text_fit(
                            322,
                            CONTENT_Y,
                            130,
                            20,
                            &cache.fields.outdoor_temp,
                            &[&FONT_13_REG, &FONT_13_BOLD],
                            COL_TEXT,
                            COL_BG,
                            Align::Right,
                        );
                    }
                }
                Screen::GraphIndoorTemp => {
                    if previous.indoor_temp_history_sig != cache.indoor_temp_history_sig {
                        self.draw_screen_static(ui.screen, &cache.fields, data);
                        content_redrawn = true;
                    } else if previous.fields.indoor_temp != cache.fields.indoor_temp {
                        self.render_text_fit(
                            322,
                            CONTENT_Y,
                            130,
                            20,
                            &cache.fields.indoor_temp,
                            &[&FONT_13_REG, &FONT_13_BOLD],
                            COL_TEXT,
                            COL_BG,
                            Align::Right,
                        );
                    }
                }
                Screen::Insights => {
                    if previous.forecast != cache.forecast
                        || previous.fields.outdoor_temp != cache.fields.outdoor_temp
                        || previous.fields.outdoor_feels != cache.fields.outdoor_feels
                    {
                        self.draw_screen_static(ui.screen, &cache.fields, data);
                        content_redrawn = true;
                    }
                }
                Screen::Slideshow => {
                    if previous.active_photo_slot != cache.active_photo_slot
                        || previous.photo_revision != cache.photo_revision
                    {
                        self.draw_screen_static(ui.screen, &cache.fields, data);
                        content_redrawn = true;
                    }
                }
                Screen::Settings => {
                    if previous.wifi_status != cache.wifi_status
                        || previous.wifi_ip != cache.wifi_ip
                        || previous.current_brightness != cache.current_brightness
                    {
                        self.draw_screen_static(ui.screen, &cache.fields, data);
                        content_redrawn = true;
                    }
                }
            }
        }
        if content_redrawn || previous_summary != Some(ui.summary_on) {
            self.draw_screen_decorations(ui.screen, ui.summary_on);
        }
        self.current_screen = Some(ui.screen);
        self.cache = Some(cache);
    }
}

fn weather_code_phrase(code: Option<u8>) -> &'static str {
    match code {
        Some(0) => "Ясно",
        Some(1) => "Преимущественно ясно",
        Some(2) => "Облачно с прояснениями",
        Some(3) => "Пасмурно",
        Some(45 | 48) => "Туман",
        Some(51..=57) => "Морось",
        Some(61..=65) => "Дождь",
        Some(66 | 67) => "Ледяной дождь",
        Some(71..=75 | 77) => "Снег",
        Some(76) => "Снежные зёрна",
        Some(80..=82) => "Ливневый дождь",
        Some(85 | 86) => "Снегопад",
        Some(95..=99) => "Гроза",
        _ => "Облачно",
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

fn config_url(ip: Option<[u8; 4]>) -> String {
    match ip {
        Some(octets) => format!(
            "http://{}.{}.{}.{}:8080/config",
            octets[0], octets[1], octets[2], octets[3]
        ),
        None => "http://192.168.4.1:8080/config".into(),
    }
}

fn config_host_port(ip: Option<[u8; 4]>) -> String {
    match ip {
        Some(octets) => format!(
            "{}.{}.{}.{}:8080",
            octets[0], octets[1], octets[2], octets[3]
        ),
        None => "192.168.4.1:8080".into(),
    }
}

fn fmt_local_hhmm(unix: u64, utc_offset_seconds: i32) -> String {
    let seconds = (unix as i64 + utc_offset_seconds as i64).rem_euclid(86_400);
    format!("{:02}:{:02}", seconds / 3_600, seconds % 3_600 / 60)
}

fn fmt_minutes(minutes: Option<u16>) -> String {
    match minutes {
        Some(value) => format!("{:02}:{:02}", value / 60, value % 60),
        None => "--:--".into(),
    }
}

fn fmt_int_temp(value: Option<f32>) -> String {
    match value {
        Some(v) => {
            let rounded = roundf(v) as i32;
            if rounded == 0 {
                "0\u{00B0}".into()
            } else if rounded > 0 {
                format!("+{rounded}\u{00B0}")
            } else {
                format!("{rounded}\u{00B0}")
            }
        }
        None => "\u{2014}".into(),
    }
}

fn grade_color(grade: &str) -> u16 {
    match grade {
        "Отлично" | "Спокойное" | "Спокойно" | "Сухо" => COL_GREEN,
        "Хорошо" | "Норма" | "Морозно" | "Идёт снег" | "Небольшие" => {
            COL_ACCENT
        }
        "Средне" | "Дождь" | "Возмущённое" | "Порывистый" | "Идёт дождь" | "Осадки" => {
            COL_YELLOW
        }
        "Плохо" | "Очень плохо" | "Сильный" | "Буря" => COL_RED,
        _ => COL_MUTED,
    }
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

fn wind_grade(wind: Option<f32>, gust: Option<f32>) -> &'static str {
    let wind = wind.unwrap_or(0.0);
    let gust = gust.unwrap_or(0.0);
    if wind >= 9.0 || gust >= 15.0 {
        "Сильный"
    } else if wind >= 5.0 || gust >= 10.0 {
        "Порывистый"
    } else if wind >= 2.0 {
        "Норма"
    } else {
        "Спокойно"
    }
}

fn insight_cards(data: &UiData<'_>) -> [InsightCardView; INSIGHT_SLOTS] {
    let forecast = &data.forecast;
    let temp = data.outdoor_c;
    let wind_kmh = forecast.outdoor_wind_ms.map(|value| value * 3.6);
    let feels = temp
        .map(|value| {
            resolve_outdoor_apparent_c(
                value,
                forecast.outdoor_current_temp_c,
                forecast.outdoor_apparent_c,
                wind_kmh,
                forecast.outdoor_humidity_pct,
                data.pressure_hpa,
            )
        })
        .or(forecast.outdoor_apparent_c)
        .or(temp);
    let wind = forecast.outdoor_wind_ms;
    let gust = forecast.outdoor_gust_ms;
    let prob = forecast
        .precip_24h_max_prob_pct
        .or(forecast.outdoor_precipitation_probability_pct)
        .unwrap_or(0.0);
    let precip_sum = forecast.precip_24h_sum_mm;
    let current_precip = forecast.outdoor_precipitation_mm.unwrap_or(0.0);
    let snow = forecast.outdoor_snow_depth_cm.unwrap_or(0.0);
    let uv = forecast.outdoor_uv_index.unwrap_or(0.0);

    let walk_grade = if prob >= 70.0 || wind.is_some_and(|value| value >= 9.0) {
        "Плохо"
    } else if prob >= 40.0 || feels.is_some_and(|value| value < 0.0) {
        "Средне"
    } else {
        temperature_grade(feels)
    };
    let run_grade = if prob >= 60.0 || wind.is_some_and(|value| value >= 7.0) || snow >= 5.0 {
        "Плохо"
    } else if feels.is_some_and(|value| !(-10.0..=28.0).contains(&value)) {
        "Средне"
    } else {
        "Хорошо"
    };
    let season = if snow >= 15.0 && temp.is_some_and(|value| value <= 0.0) {
        ("Беговые лыжи", "Отлично", format!("покров {:.0} см", snow))
    } else if snow >= 1.0 {
        ("Лыжи", "Средне", format!("покров {:.0} см", snow))
    } else {
        let bike_grade = if current_precip >= 0.1
            || prob >= 60.0
            || wind.is_some_and(|value| value >= 10.0)
            || gust.is_some_and(|value| value >= 12.0)
        {
            "Плохо"
        } else {
            temperature_grade(feels)
        };
        (
            "Велосипед",
            bike_grade,
            format!(
                "{}, {}",
                fmt_temp_pref(temp, data.config.detailed_temp),
                wind_phrase(wind, gust)
            ),
        )
    };
    let uv_grade = if uv < 3.0 {
        "Хорошо"
    } else if uv < 6.0 {
        "Средне"
    } else {
        "Плохо"
    };
    let (precip_grade, precip_text) = if current_precip >= 0.1 {
        let falling = match forecast.outdoor_weather_code {
            Some(71..=77 | 85 | 86) => "Идёт снег",
            Some(51..=67 | 80..=82 | 95..=99) => "Идёт дождь",
            _ => "Осадки",
        };
        (falling, format!("за 24 ч {precip_sum:.1} мм"))
    } else if precip_sum >= 2.0 {
        ("Осадки", format!("за 24 ч {precip_sum:.1} мм"))
    } else if precip_sum >= 0.1 {
        ("Небольшие", format!("за 24 ч {precip_sum:.1} мм"))
    } else {
        ("Сухо", "без осадков".into())
    };
    let wind_text = match gust {
        Some(value) => format!(
            "{}, порывы {}",
            fmt_wind_pref(wind, data.config.wind_speed_unit),
            fmt_wind_pref(Some(value), data.config.wind_speed_unit)
        ),
        None => fmt_wind_pref(wind, data.config.wind_speed_unit),
    };

    let card = |title: &'static str, grade: &'static str, text: String| InsightCardView {
        title,
        grade,
        text,
    };
    [
        card(
            "Прогулка",
            walk_grade,
            format!(
                "{}, {}",
                fmt_temp_pref(temp, data.config.detailed_temp),
                wind_phrase(wind, gust)
            ),
        ),
        card(
            "Бег на улице",
            run_grade,
            format!(
                "ощущ. {}, осадки {}%",
                fmt_temp_pref(feels, data.config.detailed_temp),
                prob as u16
            ),
        ),
        card(season.0, season.1, season.2),
        card(
            "УФ-индекс",
            uv_grade,
            format!("{} — {}", uv as u16, uv_phrase(Some(uv))),
        ),
        card("Осадки 24 ч", precip_grade, precip_text),
        card("Ветер", wind_grade(wind, gust), wind_text),
    ]
}

#[allow(clippy::manual_is_multiple_of)]
fn glyph_alpha(alpha: &[u8], width: u16, local_y: usize, local_x: usize) -> u8 {
    let pixel_idx = local_y * width as usize + local_x;
    let byte = alpha[pixel_idx / 2];
    if pixel_idx % 2 == 0 {
        byte >> 4
    } else {
        byte & 0x0F
    }
}

fn blend_rgb565(fg: u16, bg: u16, alpha: u8) -> u16 {
    if alpha == 0 {
        return bg;
    }
    if alpha >= 15 {
        return fg;
    }
    let a = alpha as u32;
    let inv = 15 - a;
    let r = (((fg >> 11) & 0x1F) as u32 * a + ((bg >> 11) & 0x1F) as u32 * inv + 7) / 15;
    let g = (((fg >> 5) & 0x3F) as u32 * a + ((bg >> 5) & 0x3F) as u32 * inv + 7) / 15;
    let b = ((fg & 0x1F) as u32 * a + (bg & 0x1F) as u32 * inv + 7) / 15;
    ((r << 11) | (g << 5) | b) as u16
}

fn draw_chevron(display: &mut Display, tip_x: u16, middle: u16, points_left: bool, color: u16) {
    let tail_x = if points_left { tip_x + 7 } else { tip_x - 7 };
    for offset in 0..2u16 {
        let tip = if points_left {
            tip_x + offset
        } else {
            tip_x - offset
        };
        draw_line(display, tail_x, middle - 8 + offset, tip, middle, color);
        draw_line(display, tip, middle, tail_x, middle + 8 - offset, color);
    }
}

fn draw_line(display: &mut Display, mut x0: u16, mut y0: u16, x1: u16, y1: u16, color: u16) {
    let dx = (x1 as i32 - x0 as i32).abs();
    let sx = if x0 < x1 { 1 } else { -1 };
    let dy = -(y1 as i32 - y0 as i32).abs();
    let sy = if y0 < y1 { 1 } else { -1 };
    let mut err = dx + dy;
    loop {
        display.fill_rect(x0.saturating_sub(1), y0.saturating_sub(1), 2, 2, color);
        if x0 == x1 && y0 == y1 {
            break;
        }
        let e2 = 2 * err;
        if e2 >= dy {
            err += dy;
            x0 = (x0 as i32 + sx) as u16;
        }
        if e2 <= dx {
            err += dx;
            y0 = (y0 as i32 + sy) as u16;
        }
    }
}

fn indoor_history_range(points: &[GraphPoint]) -> (Option<f32>, Option<f32>) {
    let Some((first, rest)) = points.split_first() else {
        return (None, None);
    };
    let mut low = first.value;
    let mut high = first.value;
    for point in rest {
        low = low.min(point.value);
        high = high.max(point.value);
    }
    (Some(low), Some(high))
}

fn indoor_history_average(points: &[GraphPoint], current: Option<f32>) -> Option<f32> {
    if points.len() < 2 {
        return current;
    }
    Some(points.iter().map(|point| point.value).sum::<f32>() / points.len() as f32)
}

fn fmt_temp(value: Option<f32>) -> String {
    match value {
        Some(v) => {
            let normalized = if v.abs() < 0.05 { 0.0 } else { v };
            if normalized == 0.0 {
                return "0.0\u{00B0}".into();
            }
            if normalized >= 0.0 {
                format!("+{normalized:.1}\u{00B0}")
            } else {
                format!("{normalized:.1}\u{00B0}")
            }
        }
        None => "\u{2014}".into(),
    }
}

fn fmt_humidity_int(value: Option<f32>) -> String {
    match value {
        Some(v) => format!("{}%", (v + 0.5) as u16),
        None => "--%".into(),
    }
}

fn fmt_temp_pref(value: Option<f32>, detailed: bool) -> String {
    if detailed {
        fmt_temp(value)
    } else {
        fmt_int_temp(value)
    }
}

fn pressure_unit_label(unit: PressureUnit) -> &'static str {
    match unit {
        PressureUnit::Pascal => "Па",
        PressureUnit::Hectopascal => "гПа",
        PressureUnit::Kilopascal => "кПа",
        PressureUnit::MillimetreOfMercury => "мм рт. ст.",
    }
}

fn fmt_pressure_value(value: f32, unit: PressureUnit) -> String {
    match unit {
        PressureUnit::Pascal => format!("{}", roundf(value * 100.0) as i32),
        PressureUnit::Hectopascal => format!("{}", roundf(value) as i32),
        PressureUnit::Kilopascal => format!("{:.1}", value / 10.0),
        PressureUnit::MillimetreOfMercury => {
            format!("{}", roundf(value * 0.750_061_6) as i32)
        }
    }
}

fn fmt_pressure_pref(value: Option<f32>, unit: PressureUnit) -> String {
    match value {
        Some(value) => format!(
            "{} {}",
            fmt_pressure_value(value, unit),
            pressure_unit_label(unit)
        ),
        None => format!("---- {}", pressure_unit_label(unit)),
    }
}

fn fmt_percent(value: Option<f32>) -> String {
    match value {
        Some(v) => format!("{}%", (v + 0.5) as u16),
        None => "--%".into(),
    }
}

fn fmt_wind_pref(value: Option<f32>, unit: WindSpeedUnit) -> String {
    match value {
        Some(v) => match unit {
            WindSpeedUnit::MetresPerSecond => format!("{v:.1} м/с"),
            WindSpeedUnit::KilometresPerHour => format!("{:.1} км/ч", v * 3.6),
        },
        None => format!("-- {}", unit.label()),
    }
}

fn voice_label(profile: VoiceProfile) -> &'static str {
    match profile {
        VoiceProfile::Eugene | VoiceProfile::EugeneWarm => "Евгений",
        VoiceProfile::Kseniya | VoiceProfile::XeniaSoft => "Ксения",
    }
}

fn fmt_precip(probability: Option<f32>, mm: Option<f32>) -> String {
    let probability = probability
        .map(|value| format!("{}%", (value + 0.5) as u16))
        .unwrap_or_else(|| "--%".into());
    match mm.filter(|value| *value > 0.0) {
        Some(value) => format!("{probability} ({value:.1} мм)"),
        None => probability,
    }
}

fn format_local_datetime(
    unix_seconds: Option<u64>,
    wifi_status: u8,
    utc_offset_seconds: i32,
) -> (String, String) {
    let Some(unix_seconds) = unix_seconds else {
        return if wifi_status <= 1 {
            ("Синхронизация".into(), "--:--".into())
        } else {
            ("—".into(), "--:--".into())
        };
    };
    let Some(datetime) =
        DateTime::<Utc>::from_timestamp(unix_seconds as i64 + utc_offset_seconds as i64, 0)
    else {
        return ("—".into(), "--:--".into());
    };
    (
        format!(
            "{}, {} {}",
            weekday_short(datetime.weekday().num_days_from_monday() as u8),
            datetime.day(),
            month_short(datetime.month())
        ),
        format!("{:02}:{:02}", datetime.hour(), datetime.minute()),
    )
}

fn weekday_short(weekday: u8) -> &'static str {
    match weekday {
        0 => "Пн",
        1 => "Вт",
        2 => "Ср",
        3 => "Чт",
        4 => "Пт",
        5 => "Сб",
        _ => "Вс",
    }
}

fn month_short(month: u32) -> &'static str {
    match month {
        1 => "янв",
        2 => "фев",
        3 => "мар",
        4 => "апр",
        5 => "май",
        6 => "июн",
        7 => "июл",
        8 => "авг",
        9 => "сен",
        10 => "окт",
        11 => "нояб",
        _ => "дек",
    }
}

fn climate_color(status: &str) -> u16 {
    match status {
        "Отлично" => COL_GREEN,
        "Тепло" => COL_AMBER,
        "Прохладно" => COL_ACCENT,
        "Жарко" => COL_RED,
        "Холодно" => COL_ACCENT,
        "Сухо" => COL_YELLOW,
        "Влажно" => COL_ACCENT,
        _ => COL_MUTED,
    }
}

fn pressure_trend(points: &[GraphPoint]) -> (&'static str, u16) {
    match (points.first(), points.last()) {
        (Some(first), Some(last)) if last.value - first.value > 0.5 => ("↑ растёт", COL_GREEN),
        (Some(first), Some(last)) if last.value - first.value < -0.5 => ("↓ падает", COL_RED),
        _ => ("", COL_SUBTEXT),
    }
}

fn pressure_trend_from_str(trend: &str) -> (&str, u16) {
    match trend {
        "↑ растёт" => (trend, COL_GREEN),
        "↓ падает" => (trend, COL_RED),
        _ => (trend, COL_SUBTEXT),
    }
}

#[cfg(test)]
mod tests {
    use super::{
        config_host_port, fitted_text, fmt_int_temp, fmt_temp, glyph_alpha, pressure_line_layout,
        Display, Font, FONT_13_BOLD, FONT_13_REG, FONT_15_REG, FONT_18_BOLD, PRESSURE_LINE_MAX_W,
        PRESSURE_LINE_X,
    };

    fn assert_fits(text: &str, fonts: &[&Font], width: u16) {
        let (fitted, _) = fitted_text(text, fonts, width);
        assert_eq!(fitted, text, "helper truncated {text:?} to {fitted:?}");
    }

    #[test]
    fn odd_width_row_uses_pixel_index_nibble() {
        let alpha = [0x12, 0x34, 0x56, 0x78, 0x9A, 0xBC];
        assert_eq!(glyph_alpha(&alpha, 9, 1, 0), 0x0A);
        assert_eq!(glyph_alpha(&alpha, 9, 1, 1), 0x0B);
    }

    #[test]
    fn temperature_formatting_is_stable() {
        assert_eq!(fmt_int_temp(Some(-38.9)), "-39\u{00B0}");
        assert_eq!(fmt_int_temp(Some(-0.2)), "0\u{00B0}");
        assert_eq!(fmt_int_temp(Some(0.4)), "0\u{00B0}");
        assert_eq!(fmt_int_temp(Some(0.5)), "+1\u{00B0}");
        assert_eq!(fmt_temp(Some(-0.04)), "0.0\u{00B0}");
        assert_eq!(fmt_temp(Some(0.04)), "0.0\u{00B0}");
    }

    #[test]
    fn fitted_text_never_exceeds_box() {
        let samples = [
            "-38.9\u{00B0}",
            "Ощущается как -44.8\u{00B0}",
            "100% (24.5 мм)",
            "порывы 35.2 м/с",
            "Мин: -35.5\u{00B0}",
            "Макс: +38.5\u{00B0}",
            "Точка росы: +22.4\u{00B0}",
            "Осадки 100%",
            "Дождь",
        ];
        for sample in samples {
            let (fitted, _) = fitted_text(sample, &[&FONT_13_REG], 92);
            assert!(Display::text_width(&FONT_13_REG, &fitted) <= 92, "{fitted}");
        }
        assert_fits("100% (24.5 мм)", &[&FONT_13_REG], 122);
        let (fitted, _) = fitted_text(
            "АТМОСФЕРНОЕ ДАВЛЕНИЕ (24 Ч)",
            &[&FONT_13_BOLD, &FONT_13_REG],
            290,
        );
        assert_eq!(fitted, "АТМОСФЕРНОЕ ДАВЛЕНИЕ (24 Ч)");
    }

    #[test]
    fn static_labels_fit_assigned_widths() {
        for (text, width) in [
            ("Влажность:", 90),
            ("Ветер:", 62),
            ("Осадки:", 66),
            ("Микроклимат:", 106),
            ("Микроклимат", 176),
            ("Точка росы", 176),
            ("Влажность", 124),
            ("Давление", 124),
            ("За 24 часа", 124),
            ("Норма 40–60%", 124),
            ("размах 0.2\u{00B0}", 124),
        ] {
            assert_fits(text, &[&FONT_13_REG], width);
        }
        assert_fits("КЛИМАТ В ДОМЕ", &[&FONT_13_BOLD], 196);
        assert_fits(
            "Ощущается как +25.2\u{00B0}",
            &[&FONT_15_REG, &FONT_13_REG],
            208,
        );
        assert_fits("+16.9\u{00B0}", &[&FONT_18_BOLD], 176);
        assert_fits("987 гПа", &[&FONT_18_BOLD], 124);
    }

    #[test]
    fn settings_labels_and_url_fit_without_ellipsis() {
        for label in [
            "Город",
            "Сеть",
            "IP",
            "Яркость",
            "Звук",
            "Диктор",
            "Единицы",
        ] {
            assert_fits(label, &[&FONT_13_REG], 84);
        }
        for value in [
            "Пермь",
            "Подключено",
            "Нет сети",
            "192.168.0.7",
            "80%",
            "Голос 1",
            "гПа, м/с",
            "—",
        ] {
            assert_fits(value, &[&FONT_13_REG], 152);
        }
        assert_eq!(config_host_port(Some([192, 168, 0, 7])), "192.168.0.7:8080");
        assert_eq!(config_host_port(None), "192.168.4.1:8080");
        assert_fits(
            &config_host_port(Some([192, 168, 0, 7])),
            &[&FONT_13_REG],
            176,
        );
        assert_fits(&config_host_port(None), &[&FONT_13_REG], 176);
    }

    #[test]
    fn pressure_full_label_with_falling_trend_fits() {
        let layout = pressure_line_layout("984 гПа", "↓ падает");
        assert_eq!(layout.label, "Атмосферное давление:");
        assert!(layout.total <= PRESSURE_LINE_MAX_W, "{:?}", layout.total);
        let right = PRESSURE_LINE_X + (PRESSURE_LINE_MAX_W - layout.total) / 2 + layout.total;
        assert!(right <= 420, "right edge {right}");
    }

    #[test]
    fn pressure_line_stays_away_from_speaker() {
        for (value, trend) in [
            ("104850 Па", "↑ растёт"),
            ("760 мм рт. ст.", "↓ падает"),
            ("1013 гПа", "→ стабильно"),
        ] {
            let layout = pressure_line_layout(value, trend);
            assert!(layout.total <= PRESSURE_LINE_MAX_W, "{value} {trend}");
            let right = PRESSURE_LINE_X + (PRESSURE_LINE_MAX_W - layout.total) / 2 + layout.total;
            assert!(right <= 414, "right edge {right} for {value} {trend}");
        }
    }
}
