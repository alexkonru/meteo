use alloc::boxed::Box;
use alloc::format;
use alloc::string::String;

use crate::font_data::{
    Font, Glyph, FONT_13_BOLD, FONT_13_REG, FONT_15_REG, FONT_18_BOLD, FONT_44_BOLD, FONT_58_BOLD,
};
use chrono::{DateTime, Datelike, Timelike, Utc};
use core_logic::report::{
    compute_dew_point_c, compute_indoor_apparent_temperature_c, resolve_outdoor_apparent_c,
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

pub const WIDTH: u16 = 480;
pub const HEIGHT: u16 = 320;
const TRANSFER_BYTES: usize = 8 * 1024;
const SPI_DISP_MHZ: u32 = 40;
const UTC_OFFSET_SECONDS: i64 = 18_000;
const HOURLY_SLOTS: usize = 8;
const DAILY_SLOTS: usize = 7;
pub const GRAPH_POINTS: usize = 48;
const INSIGHT_SLOTS: usize = 6;

const CONTENT_X: u16 = 28;
const CONTENT_W: u16 = 424;
const CONTENT_Y: u16 = 34;
const CONTENT_BOTTOM: u16 = 312;
const GAP: u16 = 8;
const NAV_ARROW_W: u16 = 28;
const SPEAKER_X: u16 = CONTENT_X + CONTENT_W - 28;
const SPEAKER_Y: u16 = 286;
const QR_X: u16 = 292;
const QR_Y: u16 = 56;
const QR_BOX: u16 = 144;

const fn rgb565(r: u8, g: u8, b: u8) -> u16 {
    ((r as u16 & 0xF8) << 8) | ((g as u16 & 0xFC) << 3) | ((b as u16) >> 3)
}

pub const COL_BG: u16 = rgb565(7, 10, 16);
pub const COL_BORDER: u16 = rgb565(30, 41, 59);
pub const COL_CARD: u16 = rgb565(19, 27, 40);
pub const COL_PANEL_EDGE: u16 = rgb565(51, 65, 85);
pub const COL_TEXT: u16 = rgb565(248, 250, 252);
pub const COL_SUBTEXT: u16 = rgb565(203, 213, 225);
pub const COL_MUTED: u16 = rgb565(148, 163, 184);
pub const COL_ACCENT: u16 = rgb565(56, 189, 248);
pub const COL_AMBER: u16 = rgb565(245, 158, 11);
pub const COL_GREEN: u16 = rgb565(34, 197, 94);
pub const COL_RED: u16 = rgb565(244, 63, 94);
pub const COL_YELLOW: u16 = rgb565(251, 191, 36);
pub const COL_GRAPH_BG: u16 = rgb565(15, 23, 42);
const COL_WHITE: u16 = rgb565(255, 255, 255);
const COL_QR_DARK: u16 = rgb565(0, 0, 0);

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

#[derive(Debug, Clone, Copy, PartialEq)]
enum Align {
    Left,
    Center,
    Right,
}

pub fn screen_index(screen: Screen) -> usize {
    SCREENS.iter().position(|s| *s == screen).unwrap_or(0)
}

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

fn next_screen(screen: Screen) -> Screen {
    SCREENS[(screen_index(screen) + 1) % SCREENS.len()]
}

fn prev_screen(screen: Screen) -> Screen {
    SCREENS[(screen_index(screen) + SCREENS.len() - 1) % SCREENS.len()]
}

#[derive(Debug, Clone)]
pub struct UiState {
    pub screen: Screen,
    pub summary_on: bool,
}

impl Default for UiState {
    fn default() -> Self {
        Self {
            screen: Screen::MainHybrid,
            summary_on: false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TouchAction {
    None,
    ScreenChanged(Screen),
    SummaryToggled(bool),
}

impl UiState {
    pub fn handle_touch(&mut self, x: u16, y: u16) -> TouchAction {
        if self.screen == Screen::MainHybrid && x >= WIDTH - 84 && y >= HEIGHT - 68 {
            self.summary_on = !self.summary_on;
            return TouchAction::SummaryToggled(self.summary_on);
        }
        if y >= CONTENT_Y && x < NAV_ARROW_W {
            self.screen = prev_screen(self.screen);
            TouchAction::ScreenChanged(self.screen)
        } else if y >= CONTENT_Y && x >= WIDTH - NAV_ARROW_W {
            self.screen = next_screen(self.screen);
            TouchAction::ScreenChanged(self.screen)
        } else {
            TouchAction::None
        }
    }

    pub fn swipe_next(&mut self) -> TouchAction {
        self.screen = next_screen(self.screen);
        TouchAction::ScreenChanged(self.screen)
    }

    pub fn swipe_previous(&mut self) -> TouchAction {
        self.screen = prev_screen(self.screen);
        TouchAction::ScreenChanged(self.screen)
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct HourlyView {
    pub at_unix: u64,
    pub temperature_c: Option<f32>,
    pub precipitation_probability_pct: Option<f32>,
    pub precipitation_mm: Option<f32>,
    pub wind_ms: Option<f32>,
    pub weather_code: Option<u8>,
}

#[derive(Debug, Clone, Copy, Default, PartialEq)]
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

#[derive(Debug, Clone, Copy, Default, PartialEq)]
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
    pub forecast: ForecastView,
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
    pressure_label: String,
    trend: String,
    date: String,
    time: String,
}

#[derive(Clone, PartialEq)]
struct RenderCache {
    fields: Fields,
    forecast: ForecastView,
    wifi_status: u8,
    wifi_ip: Option<[u8; 4]>,
    sync_pending: bool,
    pressure_history_sig: HistorySignature,
    indoor_temp_history_sig: HistorySignature,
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

impl RenderCache {
    fn from(_ui: &UiState, data: &UiData<'_>) -> Self {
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
        let (date, time) = format_local_datetime(data.unix_seconds, data.wifi_status);
        Self {
            fields: Fields {
                outdoor_temp: fmt_temp(data.outdoor_c),
                outdoor_feels: format!("Ощущается как {}", fmt_temp(outdoor_feels)),
                outdoor_humidity: fmt_humidity_int(data.forecast.outdoor_humidity_pct),
                outdoor_wind: fmt_wind(data.forecast.outdoor_wind_ms),
                outdoor_precip: fmt_precip(
                    data.forecast.outdoor_precipitation_probability_pct,
                    data.forecast.outdoor_precipitation_mm,
                ),
                indoor_temp: fmt_temp(data.indoor_c),
                indoor_feels: format!("Ощущается как {}", fmt_temp(indoor_feels)),
                indoor_humidity: fmt_humidity_int(data.indoor_humidity_pct),
                climate: indoor_climate_status(data.indoor_c, data.indoor_humidity_pct).into(),
                pressure_label: format!("{} гПа", fmt_pressure(data.pressure_hpa)),
                trend: trend.into(),
                date,
                time,
            },
            forecast: data.forecast,
            wifi_status: data.wifi_status,
            wifi_ip: data.wifi_ip,
            sync_pending: data.wifi_status <= 1
                && (!data.forecast_loaded || data.unix_seconds.is_none()),
            pressure_history_sig: history_signature(data.pressure_history),
            indoor_temp_history_sig: history_signature(data.indoor_temp_history),
        }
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
            frequency: Rate::from_khz(5),
        });

        let mut channel = ledc.channel::<LowSpeed>(channel::Number::Channel0, pin);
        let _ = channel.configure(channel::config::Config {
            timer: &*timer,
            duty_pct: 15,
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
    cache: Option<RenderCache>,
    current_screen: Option<Screen>,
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
        };

        display.reset(&mut delay);
        display.init_sequence(&mut delay);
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
        self.write_cmd_data(0xC5, &[0x18]);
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

    fn clear_viewport(&mut self) {
        self.fill_rect(0, 28, WIDTH, HEIGHT - 28, COL_BG);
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

    fn draw_header(&mut self, status: u8, date: &str, time: &str, sync_pending: bool) {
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
                20,
                8,
                70,
                18,
                "- Нет сети",
                &FONT_13_REG,
                COL_RED,
                COL_BG,
                Align::Left,
            );
            self.render_text(
                92,
                8,
                54,
                18,
                "Пермь",
                &FONT_13_REG,
                COL_TEXT,
                COL_BG,
                Align::Left,
            );
        } else {
            self.render_text(
                27,
                8,
                64,
                18,
                "Пермь",
                &FONT_13_REG,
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
        const LABEL: &str = "Атмосферное давление:";
        let label_w = Display::text_width(&FONT_15_REG, LABEL);
        let value_w = Display::text_width(&FONT_18_BOLD, value);
        let trend_w = if trend.is_empty() {
            0
        } else {
            Display::text_width(&FONT_13_BOLD, trend) + 16
        };
        let total = label_w + 8 + value_w + trend_w;
        let available = 382u16;
        let mut x = CONTENT_X + 6 + available.saturating_sub(total) / 2;
        self.fill_rect(CONTENT_X, 276, CONTENT_W, 36, COL_CARD);
        self.render_text_fit(
            x,
            284,
            label_w,
            24,
            LABEL,
            &[&FONT_15_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Left,
        );
        x += label_w + 8;
        self.render_text_fit(
            x,
            284,
            value_w,
            24,
            value,
            &[&FONT_18_BOLD],
            COL_TEXT,
            COL_CARD,
            Align::Left,
        );
        if !trend.is_empty() {
            self.render_text_fit(
                x + value_w + 16,
                284,
                trend_w - 16,
                24,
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
            CONTENT_X + 112,
            192,
            88,
            18,
            &fields.outdoor_humidity,
            &[&FONT_13_REG],
            COL_TEXT,
            COL_CARD,
            Align::Right,
        );
        self.render_text_fit(
            CONTENT_X + 112,
            216,
            88,
            18,
            &fields.outdoor_wind,
            &[&FONT_13_REG],
            COL_TEXT,
            COL_CARD,
            Align::Right,
        );
        self.render_text_fit(
            CONTENT_X + 112,
            240,
            88,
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
                CONTENT_X + 112,
                192,
                88,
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
                CONTENT_X + 112,
                216,
                88,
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
                CONTENT_X + 112,
                240,
                88,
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

    fn draw_graph<F>(
        &mut self,
        title: &str,
        points: &[GraphPoint],
        current: &str,
        color: u16,
        temperature_scale: bool,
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
        if points.len() < 2 {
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
        let min_range = if temperature_scale { 2.0 } else { 0.0 };
        let pad = (((high - low).abs() * 0.08).max(min_range / 2.0)).max(0.1);
        let lo = low - pad;
        let hi = high + pad;
        let range = hi - lo;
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
            let label = fmt_local_hhmm(first_unix + span * index as u64 / 4);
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
        let forecast = &data.forecast;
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
            .map(|value| format!("Вчера в это время {}", fmt_temp(Some(value))))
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
            fmt_temp(today.and_then(|day| day.temperature_max_c)),
            fmt_temp(today.and_then(|day| day.temperature_min_c))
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

        let wind = fmt_wind(forecast.outdoor_wind_ms);
        let gust = forecast
            .outdoor_gust_ms
            .map(|value| format!("порывы {}", fmt_wind(Some(value))))
            .unwrap_or_else(|| "порывы —".into());
        let pressure = format!("{} гПа", fmt_pressure(data.pressure_hpa));
        let (trend, trend_color) = pressure_trend(data.pressure_history);
        let (uv_label, uv_value, uv_sub) = if forecast
            .outdoor_snow_depth_cm
            .is_some_and(|value| value >= 1.0)
        {
            (
                "Снежный покров",
                format!("{:.0} см", forecast.outdoor_snow_depth_cm.unwrap_or(0.0)),
                forecast
                    .outdoor_visibility_km
                    .map(|value| format!("видимость {:.0} км", value))
                    .unwrap_or_else(|| "свежий покров".into()),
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
            Some(value) if value >= 10.0 => (format!("{value:.0} км"), "хорошая"),
            Some(value) if value >= 5.0 => (format!("{value:.0} км"), "умеренная"),
            Some(value) => (format!("{value:.0} км"), "туман"),
            None => ("н/д".into(), "нет данных"),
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
            &fields.outdoor_precip,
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
        let dew_point = data
            .indoor_c
            .zip(data.indoor_humidity_pct)
            .map(|(temp, humidity)| compute_dew_point_c(temp, humidity));
        self.render_text_fit(
            climate_x + 8,
            136,
            176,
            24,
            &fmt_temp(dew_point),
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
            (214, "Мин", fmt_temp(min_temp)),
            (242, "Макс", fmt_temp(max_temp)),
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
        let spread = match (min_temp, max_temp) {
            (Some(low), Some(high)) => high - low,
            _ => 0.0,
        };
        self.render_text_fit(
            history_x + 6,
            280,
            card_w - 12,
            18,
            &format!("размах {spread:.1}\u{00B0}"),
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_CARD,
            Align::Left,
        );
    }

    fn draw_hourly_screen(&mut self, forecast: &ForecastView) {
        for index in 0..HOURLY_SLOTS {
            let x = CONTENT_X + (index % 4) as u16 * (100 + GAP);
            let y = CONTENT_Y + 2 + (index / 4) as u16 * (134 + GAP);
            self.rounded_panel(x, y, 100, 134, COL_GRAPH_BG, COL_BORDER);
            if index >= forecast.hourly_len as usize {
                continue;
            }
            let hour = &forecast.hourly[index];
            let time = if hour.at_unix > 0 {
                fmt_local_hhmm(hour.at_unix)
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
                &fmt_int_temp(hour.temperature_c),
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
                &fmt_wind(hour.wind_ms),
                &[&FONT_13_REG],
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
        }
    }

    fn draw_weekly_screen(&mut self, forecast: &ForecastView) {
        for index in 0..DAILY_SLOTS {
            let x = CONTENT_X + index as u16 * (57 + 4);
            self.fill_rect(x, 34, 57, 164, COL_GRAPH_BG);
            if index >= forecast.daily_len as usize {
                continue;
            }
            let day = &forecast.daily[index];
            let weekend = day.weekday >= 5;
            self.render_text(
                x + 2,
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
                x + 2,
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
                x + 2,
                102,
                57,
                20,
                &fmt_int_temp(day.temperature_max_c),
                &FONT_13_BOLD,
                COL_TEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
            self.render_text(
                x + 2,
                120,
                57,
                16,
                &fmt_int_temp(day.temperature_min_c),
                &FONT_13_REG,
                COL_SUBTEXT,
                COL_GRAPH_BG,
                Align::Center,
            );
            self.render_text(
                x + 2,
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
                x + 2,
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
                x + 2,
                170,
                57,
                14,
                &fmt_wind(day.wind_ms),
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
                136,
                y + 7,
                102,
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

    fn draw_qr(&mut self, url: &str) {
        let mut tempbuffer = [0u8; Version::MAX.buffer_len()];
        let mut outbuffer = [0u8; Version::MAX.buffer_len()];
        let Ok(qr) = QrCode::encode_text(
            url,
            &mut tempbuffer,
            &mut outbuffer,
            QrCodeEcc::Medium,
            Version::MIN,
            Version::MAX,
            None,
            true,
        ) else {
            return;
        };
        let modules = qr.size() as u16;
        let side = modules + 8;
        let scale = (QR_BOX / side).max(2);
        let total = side * scale;
        let quiet = 4 * scale;
        self.fill_rect(QR_X, QR_Y, total, total, COL_WHITE);
        for row in 0..modules {
            for column in 0..modules {
                if qr.get_module(column as i32, row as i32) {
                    self.fill_rect(
                        QR_X + quiet + column * scale,
                        QR_Y + quiet + row * scale,
                        scale,
                        scale,
                        COL_QR_DARK,
                    );
                }
            }
        }
    }

    fn draw_settings_screen(&mut self, data: &UiData<'_>) {
        let url = config_url(data.wifi_ip);
        let host_port = config_host_port(data.wifi_ip);
        let (wifi, wifi_color) = match data.wifi_status {
            1 => ("Подключено", COL_GREEN),
            2 => ("Нет сети", COL_RED),
            _ => ("Подключение", COL_AMBER),
        };
        let ip = data
            .wifi_ip
            .map(|octets| format!("{}.{}.{}.{}", octets[0], octets[1], octets[2], octets[3]))
            .unwrap_or_else(|| "—".into());
        let rows: [(&str, String, u16); 7] = [
            ("Город", "Пермь".into(), COL_TEXT),
            ("Сеть", wifi.into(), wifi_color),
            ("IP", ip, COL_TEXT),
            ("Яркость", "80%".into(), COL_TEXT),
            ("Звук", "80%".into(), COL_TEXT),
            ("Диктор", "Евгений".into(), COL_TEXT),
            ("Единицы", "гПа, м/с".into(), COL_TEXT),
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

        self.render_text_fit(
            276,
            CONTENT_Y,
            176,
            20,
            "Настройка с телефона",
            &[&FONT_13_BOLD, &FONT_13_REG],
            COL_ACCENT,
            COL_BG,
            Align::Center,
        );
        self.draw_qr(&url);
        self.render_text_fit(
            276,
            212,
            176,
            20,
            &host_port,
            &[&FONT_13_REG],
            COL_SUBTEXT,
            COL_BG,
            Align::Center,
        );
    }

    fn draw_slideshow_screen(&mut self) {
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
        match screen {
            Screen::MainHybrid => self.draw_main(fields),
            Screen::MainOutdoor => self.draw_outdoor_screen(fields, data),
            Screen::MainIndoor => self.draw_indoor_screen(fields, data),
            Screen::Hourly => self.draw_hourly_screen(&data.forecast),
            Screen::Weekly => self.draw_weekly_screen(&data.forecast),
            Screen::GraphPressure => {
                let current = format!("{} гПа", fmt_pressure(data.pressure_hpa));
                self.draw_graph(
                    "АТМОСФЕРНОЕ ДАВЛЕНИЕ (24 Ч)",
                    data.pressure_history,
                    &current,
                    COL_ACCENT,
                    false,
                    |value, fine| {
                        if fine {
                            format!("{value:.1}")
                        } else {
                            fmt_pressure(Some(value))
                        }
                    },
                );
            }
            Screen::GraphOutdoorTemp => {
                let points =
                    &data.forecast.outdoor_graph[..data.forecast.outdoor_graph_len as usize];
                self.draw_graph(
                    "ТЕМПЕРАТУРА НА УЛИЦЕ (24 Ч)",
                    points,
                    &fmt_temp(data.outdoor_c),
                    COL_ACCENT,
                    true,
                    |value, fine| {
                        if fine {
                            fmt_temp(Some(value))
                        } else {
                            fmt_int_temp(Some(value))
                        }
                    },
                );
            }
            Screen::GraphIndoorTemp => {
                let (low, high) = indoor_history_range(data.indoor_temp_history);
                let current = match (low, high) {
                    (Some(low), Some(high)) if low != high => {
                        format!("{} / {}", fmt_temp(Some(low)), fmt_temp(Some(high)))
                    }
                    _ => fmt_temp(data.indoor_c),
                };
                self.draw_graph(
                    "ТЕМПЕРАТУРА В ДОМЕ (24 Ч)",
                    data.indoor_temp_history,
                    &current,
                    COL_AMBER,
                    true,
                    |value, fine| {
                        if fine {
                            fmt_temp(Some(value))
                        } else {
                            fmt_int_temp(Some(value))
                        }
                    },
                );
            }
            Screen::Insights => self.draw_insights_screen(data),
            Screen::Slideshow => self.draw_slideshow_screen(),
            Screen::Settings => self.draw_settings_screen(data),
        }
    }

    pub async fn render(&mut self, ui: &UiState, data: &UiData<'_>) {
        let cache = RenderCache::from(ui, data);
        let full = self.current_screen != Some(ui.screen) || self.cache.is_none();
        if full {
            self.clear_viewport();
            self.draw_header(
                cache.wifi_status,
                &cache.fields.date,
                &cache.fields.time,
                cache.sync_pending,
            );
            self.draw_screen_static(ui.screen, &cache.fields, data);
        } else {
            let previous = self.cache.clone().unwrap();
            if previous.wifi_status != cache.wifi_status
                || previous.sync_pending != cache.sync_pending
                || previous.fields.date != cache.fields.date
                || previous.fields.time != cache.fields.time
            {
                self.draw_header(
                    cache.wifi_status,
                    &cache.fields.date,
                    &cache.fields.time,
                    cache.sync_pending,
                );
            }
            match ui.screen {
                Screen::MainHybrid => {
                    if previous.fields != cache.fields {
                        self.update_main(&previous.fields, &cache.fields);
                    }
                }
                _ => {
                    if previous.fields != cache.fields
                        || previous.forecast != cache.forecast
                        || previous.wifi_ip != cache.wifi_ip
                        || previous.pressure_history_sig != cache.pressure_history_sig
                        || previous.indoor_temp_history_sig != cache.indoor_temp_history_sig
                    {
                        self.draw_screen_static(ui.screen, &cache.fields, data);
                    }
                }
            }
        }
        self.draw_screen_decorations(ui.screen, ui.summary_on);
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

fn wind_phrase(wind: Option<f32>) -> &'static str {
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

fn fmt_local_hhmm(unix: u64) -> String {
    let seconds = (unix as i64 + UTC_OFFSET_SECONDS).rem_euclid(86_400);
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
        "Отлично" | "Спокойное" | "Сухо" => COL_GREEN,
        "Хорошо" | "Норма" | "Морозно" | "Идёт снег" | "Небольшие" => {
            COL_ACCENT
        }
        "Средне" | "Дождь" | "Возмущённое" | "Идёт дождь" | "Осадки" => {
            COL_YELLOW
        }
        "Плохо" | "Очень плохо" | "Буря" => COL_RED,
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

fn wind_grade(wind: Option<f32>) -> &'static str {
    match wind {
        Some(value) if value < 2.0 => "Спокойное",
        Some(value) if value < 5.0 => "Норма",
        Some(value) if value < 9.0 => "Возмущённое",
        Some(_) => "Буря",
        None => "Нет данных",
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
        (
            "Велосипед",
            temperature_grade(feels),
            format!("{}, {}", fmt_temp(feels), wind_phrase(wind)),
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
        Some(value) => format!("{}, порывы {}", fmt_wind(wind), fmt_wind(Some(value))),
        None => fmt_wind(wind),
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
            format!("{}, {}", fmt_temp(feels), wind_phrase(wind)),
        ),
        card(
            "Бег на улице",
            run_grade,
            format!("{}, осадки {}%", fmt_temp(feels), prob as u16),
        ),
        card(season.0, season.1, season.2),
        card(
            "УФ-индекс",
            uv_grade,
            format!("{} — {}", uv as u16, uv_phrase(Some(uv))),
        ),
        card("Осадки 24 ч", precip_grade, precip_text),
        card("Ветер", wind_grade(wind), wind_text),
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

fn fmt_pressure(value: Option<f32>) -> String {
    match value {
        Some(v) => format!("{}", (v + 0.5) as u16),
        None => "----".into(),
    }
}

fn fmt_percent(value: Option<f32>) -> String {
    match value {
        Some(v) => format!("{}%", (v + 0.5) as u16),
        None => "--%".into(),
    }
}

fn fmt_wind(value: Option<f32>) -> String {
    match value {
        Some(v) => format!("{v:.1} м/с"),
        None => "-- м/с".into(),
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

fn format_local_datetime(unix_seconds: Option<u64>, wifi_status: u8) -> (String, String) {
    let Some(unix_seconds) = unix_seconds else {
        return if wifi_status <= 1 {
            ("Синхронизация".into(), "--:--".into())
        } else {
            ("—".into(), "--:--".into())
        };
    };
    let Some(datetime) =
        DateTime::<Utc>::from_timestamp(unix_seconds as i64 + UTC_OFFSET_SECONDS, 0)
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
        config_host_port, fitted_text, fmt_int_temp, fmt_temp, glyph_alpha, Display, Font,
        FONT_13_BOLD, FONT_13_REG, FONT_15_REG, FONT_18_BOLD,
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
            "Евгений",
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
}
