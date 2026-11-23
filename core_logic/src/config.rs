//! Конфигурация станции: местоположение, голосовой профиль, единицы давления,
//! сеть Wi-Fi, экран, тихие часы, калибровка датчиков и генерация QR-кодов.

#[cfg(not(feature = "std"))]
use crate::math::FloatMath;
use crate::prelude::*;
use crate::report::PressureUnit;
use crate::screen::ScreenId;
use serde::{Deserialize, Serialize};

/// Голосовой профиль, соответствующий каталогу на SD-карте.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum VoiceProfile {
    #[default]
    Eugene,
    EugeneWarm,
    Kseniya,
    XeniaSoft,
}

impl VoiceProfile {
    /// Имя каталога на SD-карте, например `voice_1_eugene`.
    pub fn dir_name(self) -> &'static str {
        match self {
            Self::Eugene => "voice_1_eugene",
            Self::EugeneWarm => "voice_2_eugene_warm",
            Self::Kseniya => "voice_3_kseniya",
            Self::XeniaSoft => "voice_4_xenia_soft",
        }
    }
}

/// Единица измерения скорости ветра.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum WindSpeedUnit {
    #[default]
    MetresPerSecond,
    KilometresPerHour,
}

impl WindSpeedUnit {
    pub fn label(self) -> &'static str {
        match self {
            Self::MetresPerSecond => "м/с",
            Self::KilometresPerHour => "км/ч",
        }
    }
}

/// Режим живой анимации на экране 480×320.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum AnimationMode {
    #[default]
    Auto,
    Off,
    Snow,
    Rain,
    Clouds,
}

impl AnimationMode {
    pub fn label(self) -> &'static str {
        match self {
            Self::Auto => "Авто по погоде",
            Self::Off => "Выкл",
            Self::Snow => "Снег",
            Self::Rain => "Дождь",
            Self::Clouds => "Облака",
        }
    }
}

/// Учётные данные сети Wi-Fi станции.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct WifiCredential {
    pub ssid: String,
    pub password: String,
}

/// Конфигурация станции.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct StationConfig {
    /// Сеть Wi-Fi (устаревшее поле, оставлено для совместимости)
    #[serde(default)]
    pub wifi_ssid: String,
    #[serde(default)]
    pub wifi_password: String,
    /// Список сетей Wi-Fi 2.4 ГГц в порядке предпочтения
    #[serde(default)]
    pub wifi_networks: Vec<WifiCredential>,
    #[serde(default = "default_true")]
    pub ap_fallback_enabled: bool,

    /// Местоположение и высота
    pub latitude: f64,
    pub longitude: f64,
    pub location_name: String,
    #[serde(default = "default_utc_offset_seconds")]
    pub utc_offset_seconds: i32,
    pub altitude_m: f32,

    /// Единицы измерения и формат
    #[serde(default)]
    pub pressure_unit: PressureUnit,
    #[serde(default = "default_false")]
    pub pressure_sea_level: bool,
    #[serde(default)]
    pub wind_speed_unit: WindSpeedUnit,
    #[serde(default = "default_false")]
    pub detailed_temp: bool,

    /// Голос, аудио и тихие часы
    #[serde(default)]
    pub voice_profile: VoiceProfile,
    #[serde(default = "default_volume")]
    pub volume_pct: u8,
    #[serde(default = "default_false")]
    pub quiet_hours_enabled: bool,
    #[serde(default = "default_quiet_start")]
    pub quiet_start_hour: u8,
    #[serde(default = "default_quiet_end")]
    pub quiet_end_hour: u8,
    /// `true` — проводной DS18B20 стоит на улице; `false` — зонд в помещении,
    /// и уличная температура берётся из ближайшего часа прогноза.
    #[serde(default = "default_true")]
    pub outdoor_sensor_installed: bool,

    /// Экран и слайд-шоу
    #[serde(default = "default_brightness_day")]
    pub brightness_day_pct: u8,
    #[serde(default = "default_brightness_night")]
    pub brightness_night_pct: u8,
    #[serde(default = "default_true")]
    pub live_weather_animations: bool,
    #[serde(default = "default_slideshow_interval")]
    pub slideshow_interval_sec: u16,

    /// Калибровочные поправки датчиков (офсеты)
    #[serde(default)]
    pub outdoor_temp_offset_c: f32,
    #[serde(default)]
    pub indoor_temp_offset_c: f32,
    #[serde(default)]
    pub indoor_humidity_offset_pct: f32,
    #[serde(default)]
    pub pressure_offset_hpa: f32,

    /// Защита динамика (< 4 Ом): линейный множитель амплитуды PCM в процентах
    #[serde(default = "default_speaker_gain_cap")]
    pub speaker_max_gain_cap_pct: u8,

    /// Анимация на экране
    #[serde(default)]
    pub animation_mode: AnimationMode,
    #[serde(default = "default_animation_speed")]
    pub animation_speed_pct: u8,

    /// Активные экраны и их порядок для переключения
    #[serde(default = "default_enabled_screens")]
    pub enabled_screens: Vec<ScreenId>,

    #[serde(default)]
    pub narodmon_enabled: bool,
    #[serde(default = "default_narodmon_device_name")]
    pub narodmon_device_name: String,
    #[serde(default = "default_narodmon_interval_sec")]
    pub narodmon_interval_sec: u16,
}

fn default_true() -> bool {
    true
}

fn default_false() -> bool {
    false
}

fn default_volume() -> u8 {
    80
}

fn default_utc_offset_seconds() -> i32 {
    18_000
}

fn default_quiet_start() -> u8 {
    23
}

fn default_quiet_end() -> u8 {
    7
}

fn default_brightness_day() -> u8 {
    90
}

fn default_brightness_night() -> u8 {
    25
}

fn default_slideshow_interval() -> u16 {
    15
}

fn default_speaker_gain_cap() -> u8 {
    75
}

fn default_animation_speed() -> u8 {
    60
}

fn default_narodmon_device_name() -> String {
    "MeteoS3".into()
}

fn default_narodmon_interval_sec() -> u16 {
    305
}

fn default_enabled_screens() -> Vec<ScreenId> {
    vec![
        ScreenId::MainHybrid,
        ScreenId::MainOutdoor,
        ScreenId::MainIndoor,
        ScreenId::Hourly,
        ScreenId::Weekly,
        ScreenId::GraphPressure,
        ScreenId::GraphOutdoorTemp,
        ScreenId::GraphIndoorTemp,
        ScreenId::Insights,
        ScreenId::Slideshow,
        ScreenId::Settings,
    ]
}

impl Default for StationConfig {
    fn default() -> Self {
        Self {
            wifi_ssid: String::new(),
            wifi_password: String::new(),
            // Сети и пароли задаются в `cache/station_config.json` (gitignored)
            // или через веб-портал; в репозитории секретов нет.
            wifi_networks: Vec::new(),
            ap_fallback_enabled: true,
            latitude: 58.0105,
            longitude: 56.2502,
            location_name: "Пермь".to_owned(),
            utc_offset_seconds: 18_000,
            altitude_m: 120.0,
            pressure_unit: PressureUnit::default(),
            pressure_sea_level: false,
            wind_speed_unit: WindSpeedUnit::default(),
            detailed_temp: false,
            voice_profile: VoiceProfile::default(),
            volume_pct: 80,
            quiet_hours_enabled: false,
            quiet_start_hour: 23,
            quiet_end_hour: 7,
            outdoor_sensor_installed: true,
            brightness_day_pct: 90,
            brightness_night_pct: 25,
            live_weather_animations: true,
            slideshow_interval_sec: 15,
            outdoor_temp_offset_c: 0.0,
            indoor_temp_offset_c: 0.0,
            indoor_humidity_offset_pct: 0.0,
            pressure_offset_hpa: 0.0,
            speaker_max_gain_cap_pct: 75,
            animation_mode: AnimationMode::default(),
            animation_speed_pct: 60,
            enabled_screens: default_enabled_screens(),
            narodmon_enabled: false,
            narodmon_device_name: default_narodmon_device_name(),
            narodmon_interval_sec: default_narodmon_interval_sec(),
        }
    }
}

impl StationConfig {
    pub fn validate(&self) -> Result<(), ConfigError> {
        if !self.latitude.is_finite()
            || !self.longitude.is_finite()
            || !(-90.0..=90.0).contains(&self.latitude)
            || !(-180.0..=180.0).contains(&self.longitude)
        {
            return Err(ConfigError::InvalidCoordinates);
        }
        if self.location_name.trim().is_empty() {
            return Err(ConfigError::EmptyLocationName);
        }
        if !(-43200..=43200).contains(&self.utc_offset_seconds) {
            return Err(ConfigError::InvalidUtcOffset);
        }
        if !self.altitude_m.is_finite() || self.altitude_m < -500.0 || self.altitude_m > 9000.0 {
            return Err(ConfigError::InvalidAltitude);
        }
        if self.volume_pct > 100 {
            return Err(ConfigError::InvalidVolume);
        }
        if self.quiet_start_hour > 23 {
            return Err(ConfigError::InvalidQuietHour);
        }
        if self.quiet_end_hour > 23 {
            return Err(ConfigError::InvalidQuietHour);
        }
        if self.brightness_day_pct < 10 || self.brightness_day_pct > 100 {
            return Err(ConfigError::InvalidBrightness);
        }
        if self.brightness_night_pct < 1 || self.brightness_night_pct > 100 {
            return Err(ConfigError::InvalidBrightness);
        }
        if self.slideshow_interval_sec < 3 || self.slideshow_interval_sec > 3600 {
            return Err(ConfigError::InvalidSlideshowInterval);
        }
        if !(-10.0..=10.0).contains(&self.outdoor_temp_offset_c) {
            return Err(ConfigError::InvalidOffset);
        }
        if !(-10.0..=10.0).contains(&self.indoor_temp_offset_c) {
            return Err(ConfigError::InvalidOffset);
        }
        if !(-40.0..=40.0).contains(&self.indoor_humidity_offset_pct) {
            return Err(ConfigError::InvalidOffset);
        }
        if !(-50.0..=50.0).contains(&self.pressure_offset_hpa) {
            return Err(ConfigError::InvalidOffset);
        }
        if self.speaker_max_gain_cap_pct < 10 || self.speaker_max_gain_cap_pct > 90 {
            return Err(ConfigError::InvalidSpeakerGainCap);
        }
        if self.animation_speed_pct < 10 || self.animation_speed_pct > 100 {
            return Err(ConfigError::InvalidAnimationSpeed);
        }
        Ok(())
    }

    pub fn apply_geo_location(&mut self, loc: &crate::geocoding::GeoLocation) {
        self.latitude = loc.latitude;
        self.longitude = loc.longitude;
        self.location_name = loc.name.clone();
        if let Some(elev) = loc.elevation_m {
            self.altitude_m = elev;
        }
    }

    /// Стандартная строка для QR-кода подключения к Wi-Fi (формат WIFI:T:).
    pub fn qr_wifi_ap_payload(ap_ssid: &str, ap_pass: Option<&str>) -> String {
        match ap_pass {
            Some(pass) if !pass.is_empty() => {
                format!("WIFI:S:{};T:WPA;P:{};;", ap_ssid, pass)
            }
            _ => format!("WIFI:S:{};T:nopass;;", ap_ssid),
        }
    }

    /// Ссылка на локальный веб-портал настроек для QR-кода.
    pub fn qr_web_portal_url(ip_or_host: &str, port: u16) -> String {
        if port == 80 {
            format!("http://{}/config", ip_or_host)
        } else {
            format!("http://{}:{}/config", ip_or_host, port)
        }
    }

    /// Проверяет, попадает ли переданный час в ночной беззвучный интервал.
    pub fn is_quiet_hour(&self, local_hour: u32) -> bool {
        if !self.quiet_hours_enabled {
            return false;
        }
        let start = self.quiet_start_hour as u32;
        let end = self.quiet_end_hour as u32;
        if start < end {
            local_hour >= start && local_hour < end
        } else if start > end {
            local_hour >= start || local_hour < end
        } else {
            // start == end: интервал сутки (всегда тихо, если включено)
            true
        }
    }

    /// Применяет калибровочный офсет к наружной температуре.
    pub fn calibrated_outdoor_temp(&self, raw_c: f32) -> f32 {
        (raw_c + self.outdoor_temp_offset_c).clamp(-100.0, 100.0)
    }

    /// Применяет калибровочный офсет к внутренней температуре.
    pub fn calibrated_indoor_temp(&self, raw_c: f32) -> f32 {
        (raw_c + self.indoor_temp_offset_c).clamp(-100.0, 100.0)
    }

    /// Применяет калибровочный офсет к влажности.
    pub fn calibrated_indoor_humidity(&self, raw_pct: f32) -> f32 {
        (raw_pct + self.indoor_humidity_offset_pct).clamp(0.0, 100.0)
    }

    /// Применяет калибровочный офсет к давлению.
    pub fn calibrated_pressure(&self, raw_hpa: f32) -> f32 {
        raw_hpa + self.pressure_offset_hpa
    }

    /// Эффективный множитель амплитуды PCM (0.0 ..= 0.90) с учётом тихих часов
    /// и программного ограниченияgain динамика (< 4 Ом).
    pub fn effective_audio_gain(&self, local_hour: Option<u32>) -> f32 {
        if local_hour.is_some_and(|h| self.is_quiet_hour(h)) {
            return 0.0;
        }
        let user = (self.volume_pct.min(100) as f32) / 100.0;
        let cap = (self.speaker_max_gain_cap_pct.clamp(10, 90) as f32) / 100.0;
        (user.powf(1.5) * cap).clamp(0.0, 0.90)
    }

    /// Масштабирует 16-битный PCM-сэмпл с защитой от клиппинга.
    pub fn scale_pcm_sample(&self, sample: i16, local_hour: Option<u32>) -> i16 {
        let gain = self.effective_audio_gain(local_hour);
        (sample as f32 * gain)
            .clamp(i16::MIN as f32, i16::MAX as f32)
            .round() as i16
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ConfigError {
    InvalidCoordinates,
    EmptyLocationName,
    InvalidUtcOffset,
    InvalidAltitude,
    InvalidVolume,
    InvalidQuietHour,
    InvalidBrightness,
    InvalidSlideshowInterval,
    InvalidOffset,
    InvalidSpeakerGainCap,
    InvalidAnimationSpeed,
}

impl core::fmt::Display for ConfigError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            Self::InvalidCoordinates => f.write_str("invalid coordinates"),
            Self::EmptyLocationName => f.write_str("location name is empty"),
            Self::InvalidUtcOffset => f.write_str("invalid UTC offset"),
            Self::InvalidAltitude => f.write_str("invalid altitude"),
            Self::InvalidVolume => f.write_str("volume must be 0..=100"),
            Self::InvalidQuietHour => f.write_str("quiet hour must be 0..=23"),
            Self::InvalidBrightness => f.write_str("brightness must be in range"),
            Self::InvalidSlideshowInterval => f.write_str("slideshow interval must be 3..=3600"),
            Self::InvalidOffset => f.write_str("sensor offset out of range"),
            Self::InvalidSpeakerGainCap => f.write_str("speaker gain cap must be 10..=90"),
            Self::InvalidAnimationSpeed => f.write_str("animation speed must be 10..=100"),
        }
    }
}

#[cfg(feature = "std")]
impl std::error::Error for ConfigError {}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_config_is_valid() {
        assert_eq!(StationConfig::default().validate(), Ok(()));
    }

    #[test]
    fn humidity_offset_accepts_calibration_range() {
        for value in [-40.0, 40.0] {
            let config = StationConfig {
                indoor_humidity_offset_pct: value,
                ..Default::default()
            };
            assert_eq!(config.validate(), Ok(()));
        }
        let config = StationConfig {
            indoor_humidity_offset_pct: 40.1,
            ..Default::default()
        };
        assert_eq!(config.validate(), Err(ConfigError::InvalidOffset));
    }

    #[test]
    fn outdoor_sensor_flag_defaults_to_true() {
        assert!(StationConfig::default().outdoor_sensor_installed);
        let parsed: StationConfig = serde_json::from_str(
            r#"{"latitude":58.0,"longitude":56.0,"location_name":"Пермь","altitude_m":120.0}"#,
        )
        .unwrap();
        assert!(parsed.outdoor_sensor_installed);
    }

    #[test]
    fn outdoor_sensor_flag_roundtrips_false() {
        let config = StationConfig {
            outdoor_sensor_installed: false,
            ..Default::default()
        };
        let text = serde_json::to_string(&config).unwrap();
        let parsed: StationConfig = serde_json::from_str(&text).unwrap();
        assert!(!parsed.outdoor_sensor_installed);
    }

    #[test]
    fn invalid_latitude_is_rejected() {
        let config = StationConfig {
            latitude: 91.0,
            ..Default::default()
        };
        assert_eq!(config.validate(), Err(ConfigError::InvalidCoordinates));
    }

    #[test]
    fn invalid_longitude_is_rejected() {
        let config = StationConfig {
            longitude: 181.0,
            ..Default::default()
        };
        assert_eq!(config.validate(), Err(ConfigError::InvalidCoordinates));
    }

    #[test]
    fn empty_location_name_is_rejected() {
        let config = StationConfig {
            location_name: "   ".to_owned(),
            ..Default::default()
        };
        assert_eq!(config.validate(), Err(ConfigError::EmptyLocationName));
    }

    #[test]
    fn invalid_utc_offset_is_rejected() {
        let config = StationConfig {
            utc_offset_seconds: 50_000,
            ..Default::default()
        };
        assert_eq!(config.validate(), Err(ConfigError::InvalidUtcOffset));
    }

    #[test]
    fn invalid_altitude_is_rejected() {
        let config = StationConfig {
            altitude_m: 10_000.0,
            ..Default::default()
        };
        assert_eq!(config.validate(), Err(ConfigError::InvalidAltitude));
    }

    #[test]
    fn volume_over_100_is_rejected() {
        let config = StationConfig {
            volume_pct: 101,
            ..Default::default()
        };
        assert_eq!(config.validate(), Err(ConfigError::InvalidVolume));
    }

    #[test]
    fn voice_profile_dir_names() {
        assert_eq!(VoiceProfile::Eugene.dir_name(), "voice_1_eugene");
        assert_eq!(VoiceProfile::EugeneWarm.dir_name(), "voice_2_eugene_warm");
        assert_eq!(VoiceProfile::Kseniya.dir_name(), "voice_3_kseniya");
        assert_eq!(VoiceProfile::XeniaSoft.dir_name(), "voice_4_xenia_soft");
    }

    #[test]
    fn qr_wifi_ap_payload_no_password() {
        let payload = StationConfig::qr_wifi_ap_payload("Meteo-Setup", None);
        assert_eq!(payload, "WIFI:S:Meteo-Setup;T:nopass;;");
    }

    #[test]
    fn qr_wifi_ap_payload_with_password() {
        let payload = StationConfig::qr_wifi_ap_payload("Meteo-Setup", Some("pass123"));
        assert_eq!(payload, "WIFI:S:Meteo-Setup;T:WPA;P:pass123;;");
    }

    #[test]
    fn qr_web_portal_url_default_port() {
        let url = StationConfig::qr_web_portal_url("192.168.1.50", 80);
        assert_eq!(url, "http://192.168.1.50/config");
    }

    #[test]
    fn qr_web_portal_url_custom_port() {
        let url = StationConfig::qr_web_portal_url("192.168.1.50", 8080);
        assert_eq!(url, "http://192.168.1.50:8080/config");
    }

    #[test]
    fn is_quiet_hour_enabled_range() {
        let config = StationConfig {
            quiet_hours_enabled: true,
            quiet_start_hour: 23,
            quiet_end_hour: 7,
            ..Default::default()
        };
        assert!(config.is_quiet_hour(0));
        assert!(config.is_quiet_hour(6));
        assert!(config.is_quiet_hour(23));
        assert!(!config.is_quiet_hour(8));
        assert!(!config.is_quiet_hour(12));
    }

    #[test]
    fn is_quiet_hour_disabled() {
        let config = StationConfig {
            quiet_hours_enabled: false,
            quiet_start_hour: 23,
            quiet_end_hour: 7,
            ..Default::default()
        };
        assert!(!config.is_quiet_hour(3));
    }

    #[test]
    fn apply_geo_location_updates_fields() {
        let loc = crate::geocoding::GeoLocation {
            name: "Москва".to_owned(),
            country: "Россия".to_owned(),
            admin1: "Москва".to_owned(),
            latitude: 55.7558,
            longitude: 37.6173,
            timezone: "Europe/Moscow".to_owned(),
            elevation_m: Some(156.0),
            feature_code: "PPL".to_owned(),
            population: Some(12500000),
        };
        let mut config = StationConfig::default();
        config.apply_geo_location(&loc);
        assert!((config.latitude - 55.7558).abs() < 1e-6);
        assert!((config.longitude - 37.6173).abs() < 1e-6);
        assert_eq!(config.location_name, "Москва");
        assert_eq!(config.altitude_m, 156.0);
    }

    #[test]
    fn speaker_gain_cap_invalid_bounds() {
        let config = StationConfig {
            speaker_max_gain_cap_pct: 5,
            ..Default::default()
        };
        assert_eq!(config.validate(), Err(ConfigError::InvalidSpeakerGainCap));
        let config = StationConfig {
            speaker_max_gain_cap_pct: 95,
            ..Default::default()
        };
        assert_eq!(config.validate(), Err(ConfigError::InvalidSpeakerGainCap));
    }

    #[test]
    fn effective_audio_gain_quiet_hour_is_zero() {
        let config = StationConfig {
            quiet_hours_enabled: true,
            quiet_start_hour: 23,
            quiet_end_hour: 7,
            ..Default::default()
        };
        assert_eq!(config.effective_audio_gain(Some(0)), 0.0);
        assert_eq!(config.effective_audio_gain(Some(23)), 0.0);
    }

    #[test]
    fn effective_audio_gain_normal_range() {
        let config = StationConfig {
            volume_pct: 80,
            speaker_max_gain_cap_pct: 75,
            ..Default::default()
        };
        let gain = config.effective_audio_gain(Some(12));
        assert!(gain > 0.0);
        assert!(gain <= 0.90);
    }

    #[test]
    fn scale_pcm_sample_clipping() {
        let config = StationConfig {
            volume_pct: 100,
            speaker_max_gain_cap_pct: 90,
            ..Default::default()
        };
        // 100% volume * 90% cap = 0.9 gain
        assert_eq!(config.scale_pcm_sample(i16::MAX, Some(12)), 29490);
        assert_eq!(config.scale_pcm_sample(i16::MIN, Some(12)), -29491);
    }
}
