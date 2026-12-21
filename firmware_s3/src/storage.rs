//! Internal flash storage for station configuration and the last forecast.
//!
//! The three slots live in the free tail after the application partition. Each
//! save goes to the next 4 KiB sector so interrupted or repeated writes wear
//! level the slot and keep at least one complete previous record.

use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::RefCell;

use core_logic::config::StationConfig;
use core_logic::flash_format::{
    decode_record_compatible, encode_record, select_latest, RecordMeta, DEFAULT_MAX_PAYLOAD,
};
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embedded_storage::nor_flash::{NorFlash, ReadNorFlash};
use esp_storage::FlashStorage;
use esp_sync::RawMutex as EspRawMutex;
use serde::{Deserialize, Serialize};

use crate::display::{DailyView, ForecastView, GraphPoint, HourlyView};

const SECTOR_SIZE: u32 = 4 * 1024;
const CONFIG_START: u32 = 0x00FB_0000;
const CONFIG_SECTORS: u16 = 16;
const FORECAST_START: u32 = 0x00FC_0000;
const FORECAST_SECTORS: u16 = 32;
const HISTORY_START: u32 = 0x00FE_0000;
const HISTORY_SECTORS: u16 = 32;

pub const VOICE_PACK_START: u32 = 0x00B5_0000;
pub const VOICE_PACK_MAX_BYTES: usize = 0x0046_0000;

#[derive(Debug, Clone, Copy)]
struct Slot {
    start: u32,
    sectors: u16,
    accept_legacy_version: bool,
}

const CONFIG_SLOT: Slot = Slot {
    start: CONFIG_START,
    sectors: CONFIG_SECTORS,
    accept_legacy_version: true,
};

const FORECAST_SLOT: Slot = Slot {
    start: FORECAST_START,
    sectors: FORECAST_SECTORS,
    accept_legacy_version: false,
};

const HISTORY_SLOT: Slot = Slot {
    start: HISTORY_START,
    sectors: HISTORY_SECTORS,
    accept_legacy_version: true,
};

pub struct Storage {
    flash: FlashStorage<'static>,
}

static STORAGE: BlockingMutex<EspRawMutex, RefCell<Option<Storage>>> =
    BlockingMutex::new(RefCell::new(None));

pub fn init(flash: esp_hal::peripherals::FLASH<'static>) -> bool {
    let storage = Storage {
        flash: FlashStorage::new(flash).multicore_auto_park(),
    };
    STORAGE.lock(|cell| *cell.borrow_mut() = Some(storage));
    true
}

fn with_storage<R>(f: impl FnOnce(&mut Storage) -> R) -> Option<R> {
    STORAGE.lock(|cell| cell.borrow_mut().as_mut().map(f))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StorageError {
    Unavailable,
    Io,
    TooLarge,
    Encode,
}

impl StorageError {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unavailable => "storage unavailable",
            Self::Io => "flash io error",
            Self::TooLarge => "record too large",
            Self::Encode => "record encode error",
        }
    }
}

impl Slot {
    fn offset(self, sector: u16) -> u32 {
        self.start + sector as u32 * SECTOR_SIZE
    }
}

fn load_slot(storage: &mut Storage, slot: Slot) -> Result<Option<(Vec<u8>, u32)>, StorageError> {
    let mut sector = vec![0u8; SECTOR_SIZE as usize];
    let mut best: Option<(RecordMeta, Vec<u8>)> = None;

    for index in 0..slot.sectors {
        let offset = slot.offset(index);
        let raw = sector.as_mut_slice();
        storage
            .flash
            .read(offset, &mut raw[..])
            .map_err(|_| StorageError::Io)?;
        let Some((header, payload)) =
            decode_record_compatible(raw, DEFAULT_MAX_PAYLOAD, slot.accept_legacy_version)
        else {
            continue;
        };
        let meta = RecordMeta {
            sector: index,
            generation: header.generation,
            payload_len: header.payload_len,
        };
        let replace = best
            .as_ref()
            .is_none_or(|(best_meta, _)| meta.generation > best_meta.generation);
        if replace {
            best = Some((meta, payload.to_vec()));
        }
    }

    Ok(best.map(|(meta, payload)| (payload, meta.generation)))
}

fn save_slot(storage: &mut Storage, slot: Slot, payload: &[u8]) -> Result<u32, StorageError> {
    if payload.len() > DEFAULT_MAX_PAYLOAD {
        return Err(StorageError::TooLarge);
    }

    let mut sector = vec![0u8; SECTOR_SIZE as usize];
    let mut records = Vec::new();
    for index in 0..slot.sectors {
        let offset = slot.offset(index);
        storage
            .flash
            .read(offset, &mut sector)
            .map_err(|_| StorageError::Io)?;
        if let Some((header, _)) =
            decode_record_compatible(&sector, DEFAULT_MAX_PAYLOAD, slot.accept_legacy_version)
        {
            records.push(RecordMeta {
                sector: index,
                generation: header.generation,
                payload_len: header.payload_len,
            });
        }
    }

    let latest = select_latest(&records);
    let (sector, generation) = match latest {
        Some(meta) => (
            (meta.sector + 1) % slot.sectors,
            meta.generation.wrapping_add(1),
        ),
        None => (0, 1),
    };

    let mut record = encode_record(generation, payload).ok_or(StorageError::Encode)?;
    while record.len() % 4 != 0 {
        record.push(0);
    }
    if record.len() > SECTOR_SIZE as usize {
        return Err(StorageError::TooLarge);
    }

    let offset = slot.offset(sector);
    storage
        .flash
        .erase(offset, offset + SECTOR_SIZE)
        .map_err(|_| StorageError::Io)?;
    storage
        .flash
        .write(offset, &record)
        .map_err(|_| StorageError::Io)?;
    Ok(generation)
}

pub fn load_config() -> Option<(StationConfig, u32)> {
    with_storage(|storage| {
        let (payload, generation) = load_slot(storage, CONFIG_SLOT).ok().flatten()?;
        let config: StationConfig = serde_json::from_slice(&payload).ok()?;
        config.validate().ok()?;
        Some((config, generation))
    })
    .flatten()
}

pub fn save_config(config: &StationConfig) -> Result<u32, StorageError> {
    let payload = serde_json::to_vec(config).map_err(|_| StorageError::Encode)?;
    with_storage(|storage| save_slot(storage, CONFIG_SLOT, &payload))
        .unwrap_or(Err(StorageError::Unavailable))
}

pub fn load_forecast_cache() -> Option<CachedForecast> {
    with_storage(|storage| {
        let (payload, _) = load_slot(storage, FORECAST_SLOT).ok().flatten()?;
        if let Ok(cache) = postcard::from_bytes(&payload) {
            return Some(cache);
        }
        let mut legacy_payload = payload;
        legacy_payload.push(0);
        postcard::from_bytes(&legacy_payload).ok()
    })
    .flatten()
}

pub fn save_forecast_cache(cache: &CachedForecast) -> Result<(), StorageError> {
    let payload = postcard::to_allocvec(cache).map_err(|_| StorageError::Encode)?;
    if payload.len() > DEFAULT_MAX_PAYLOAD {
        return Err(StorageError::TooLarge);
    }
    with_storage(|storage| save_slot(storage, FORECAST_SLOT, &payload))
        .unwrap_or(Err(StorageError::Unavailable))
        .map(|_| ())
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct CachedHistory {
    pub saved_at_unix: u64,
    pub pressure: Vec<GraphPoint>,
    pub indoor_temp: Vec<GraphPoint>,
}

pub fn load_history() -> Option<CachedHistory> {
    with_storage(|storage| {
        let (payload, _) = load_slot(storage, HISTORY_SLOT).ok().flatten()?;
        postcard::from_bytes(&payload).ok()
    })
    .flatten()
}

pub fn save_history(history: &CachedHistory) -> Result<(), StorageError> {
    let payload = postcard::to_allocvec(history).map_err(|_| StorageError::Encode)?;
    if payload.len() > DEFAULT_MAX_PAYLOAD {
        return Err(StorageError::TooLarge);
    }
    with_storage(|storage| save_slot(storage, HISTORY_SLOT, &payload))
        .unwrap_or(Err(StorageError::Unavailable))
        .map(|_| ())
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedForecast {
    pub fetched_at_unix: u64,
    pub latitude: f64,
    pub longitude: f64,
    pub view: CachedView,
    pub pressure_24h: Vec<GraphPoint>,
    pub fresh_snow_cm: Option<f32>,
}

impl CachedForecast {
    pub fn from_view(
        fetched_at_unix: u64,
        latitude: f64,
        longitude: f64,
        view: ForecastView,
        pressure_24h: Vec<GraphPoint>,
    ) -> Self {
        Self {
            fetched_at_unix,
            latitude,
            longitude,
            view: CachedView::from(view),
            pressure_24h,
            fresh_snow_cm: view.outdoor_fresh_snow_cm,
        }
    }

    pub fn into_parts(self) -> (ForecastView, Vec<GraphPoint>) {
        let mut view = self.view.into_view();
        view.fetched_at_unix = self.fetched_at_unix;
        view.outdoor_fresh_snow_cm = self.fresh_snow_cm;
        (view, self.pressure_24h)
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct CachedView {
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
    pub hourly: Vec<HourlyView>,
    pub daily: Vec<DailyView>,
    pub outdoor_graph: Vec<GraphPoint>,
    pub pressure_history: Vec<GraphPoint>,
    pub pressure_msl_reference_hpa: Option<f32>,
    pub outdoor_aqi_eu: Option<u16>,
    pub outdoor_kp_index: Option<f32>,
    pub precip_24h_sum_mm: f32,
    pub precip_24h_max_prob_pct: Option<f32>,
}

impl From<ForecastView> for CachedView {
    fn from(view: ForecastView) -> Self {
        Self {
            outdoor_current_temp_c: view.outdoor_current_temp_c,
            outdoor_humidity_pct: view.outdoor_humidity_pct,
            outdoor_wind_ms: view.outdoor_wind_ms,
            outdoor_gust_ms: view.outdoor_gust_ms,
            outdoor_precipitation_mm: view.outdoor_precipitation_mm,
            outdoor_precipitation_probability_pct: view.outdoor_precipitation_probability_pct,
            outdoor_apparent_c: view.outdoor_apparent_c,
            outdoor_weather_code: view.outdoor_weather_code,
            outdoor_uv_index: view.outdoor_uv_index,
            outdoor_snow_depth_cm: view.outdoor_snow_depth_cm,
            outdoor_visibility_km: view.outdoor_visibility_km,
            sunrise_minutes: view.sunrise_minutes,
            sunset_minutes: view.sunset_minutes,
            yesterday_temperature_c: view.yesterday_temperature_c,
            hourly: view.hourly[..view.hourly_len as usize].to_vec(),
            daily: view.daily[..view.daily_len as usize].to_vec(),
            outdoor_graph: view.outdoor_graph[..view.outdoor_graph_len as usize].to_vec(),
            pressure_history: view.pressure_history[..view.pressure_history_len as usize].to_vec(),
            pressure_msl_reference_hpa: view.pressure_msl_reference_hpa,
            outdoor_aqi_eu: view.outdoor_aqi_eu,
            outdoor_kp_index: view.outdoor_kp_index,
            precip_24h_sum_mm: view.precip_24h_sum_mm,
            precip_24h_max_prob_pct: view.precip_24h_max_prob_pct,
        }
    }
}

impl CachedView {
    fn into_view(self) -> ForecastView {
        let mut view = ForecastView {
            outdoor_current_temp_c: self.outdoor_current_temp_c,
            outdoor_humidity_pct: self.outdoor_humidity_pct,
            outdoor_wind_ms: self.outdoor_wind_ms,
            outdoor_gust_ms: self.outdoor_gust_ms,
            outdoor_precipitation_mm: self.outdoor_precipitation_mm,
            outdoor_precipitation_probability_pct: self.outdoor_precipitation_probability_pct,
            outdoor_apparent_c: self.outdoor_apparent_c,
            outdoor_weather_code: self.outdoor_weather_code,
            outdoor_uv_index: self.outdoor_uv_index,
            outdoor_snow_depth_cm: self.outdoor_snow_depth_cm,
            outdoor_visibility_km: self.outdoor_visibility_km,
            sunrise_minutes: self.sunrise_minutes,
            sunset_minutes: self.sunset_minutes,
            yesterday_temperature_c: self.yesterday_temperature_c,
            ..Default::default()
        };

        let hourly_len = self.hourly.len().min(view.hourly.len());
        view.hourly[..hourly_len].copy_from_slice(&self.hourly[..hourly_len]);
        view.hourly_len = hourly_len as u8;

        let daily_len = self.daily.len().min(view.daily.len());
        view.daily[..daily_len].copy_from_slice(&self.daily[..daily_len]);
        view.daily_len = daily_len as u8;

        let graph_len = self.outdoor_graph.len().min(view.outdoor_graph.len());
        view.outdoor_graph[..graph_len].copy_from_slice(&self.outdoor_graph[..graph_len]);
        view.outdoor_graph_len = graph_len as u8;

        let pressure_len = self.pressure_history.len().min(view.pressure_history.len());
        view.pressure_history[..pressure_len]
            .copy_from_slice(&self.pressure_history[..pressure_len]);
        view.pressure_history_len = pressure_len as u8;

        view.pressure_msl_reference_hpa = self.pressure_msl_reference_hpa;
        view.outdoor_aqi_eu = self.outdoor_aqi_eu;
        view.outdoor_kp_index = self.outdoor_kp_index;
        view.precip_24h_sum_mm = self.precip_24h_sum_mm;
        view.precip_24h_max_prob_pct = self.precip_24h_max_prob_pct;
        view
    }
}

pub fn cache_has_same_location(cache: &CachedForecast, config: &StationConfig) -> bool {
    (cache.latitude - config.latitude).abs() < 1e-6
        && (cache.longitude - config.longitude).abs() < 1e-6
}

pub fn read_voice_bytes(byte_offset: u32, out: &mut [u8]) -> Result<(), StorageError> {
    if (byte_offset as u64 + out.len() as u64) > VOICE_PACK_MAX_BYTES as u64 {
        return Err(StorageError::TooLarge);
    }
    let offset = VOICE_PACK_START + byte_offset;
    with_storage(|storage| {
        storage
            .flash
            .read(offset, out)
            .map_err(|_| StorageError::Io)
    })
    .unwrap_or(Err(StorageError::Unavailable))
}

pub const PHOTO_WIDTH: u16 = 480;
pub const PHOTO_HEIGHT: u16 = 292;
pub const PHOTO_DATA_BYTES: usize = PHOTO_WIDTH as usize * PHOTO_HEIGHT as usize * 2;
pub const PHOTO_MAX_SLOTS: u8 = 12;

const PHOTO_MAGIC: [u8; 4] = *b"MPH1";
const PHOTO_START: u32 = 0x0080_0000;
const PHOTO_DATA_SECTORS: u32 = 69;
const PHOTO_SLOT_SECTORS: u32 = 1 + PHOTO_DATA_SECTORS;
const PHOTO_HEADER_LEN: usize = 64;

#[derive(Debug, Clone)]
pub struct PhotoMeta {
    pub slot: u8,
    #[allow(dead_code)]
    pub name: String,
}

fn photo_slot_offset(slot: u8) -> Option<u32> {
    if slot < PHOTO_MAX_SLOTS {
        Some(PHOTO_START + slot as u32 * PHOTO_SLOT_SECTORS * SECTOR_SIZE)
    } else {
        None
    }
}

#[allow(dead_code)]
pub fn crc32_update(mut crc: u32, data: &[u8]) -> u32 {
    for &byte in data {
        crc ^= byte as u32;
        for _ in 0..8 {
            let mask = (crc & 1).wrapping_neg();
            crc = (crc >> 1) ^ (0xEDB8_8320 & mask);
        }
    }
    crc
}

fn decode_photo_header(raw: &[u8; PHOTO_HEADER_LEN]) -> Option<String> {
    if raw[0..4] != PHOTO_MAGIC {
        return None;
    }
    let data_len = u32::from_le_bytes([raw[8], raw[9], raw[10], raw[11]]) as usize;
    let width = u16::from_le_bytes([raw[12], raw[13]]);
    let height = u16::from_le_bytes([raw[14], raw[15]]);
    let name_len = raw[16] as usize;
    if data_len != PHOTO_DATA_BYTES
        || width != PHOTO_WIDTH
        || height != PHOTO_HEIGHT
        || name_len > 47
    {
        return None;
    }
    let name = core::str::from_utf8(&raw[17..17 + name_len])
        .unwrap_or("photo")
        .into();
    Some(name)
}

pub fn list_photos() -> Vec<PhotoMeta> {
    with_storage(|storage| {
        let mut out = Vec::new();
        let mut header = [0u8; PHOTO_HEADER_LEN];
        for slot in 0..PHOTO_MAX_SLOTS {
            let Some(offset) = photo_slot_offset(slot) else {
                continue;
            };
            if storage.flash.read(offset, &mut header).is_ok() {
                if let Some(name) = decode_photo_header(&header) {
                    out.push(PhotoMeta { slot, name });
                }
            }
        }
        out
    })
    .unwrap_or_default()
}

#[allow(dead_code)]
pub fn find_free_photo_slot() -> Option<u8> {
    let used = list_photos();
    (0..PHOTO_MAX_SLOTS).find(|slot| !used.iter().any(|meta| meta.slot == *slot))
}

#[allow(dead_code)]
pub fn begin_photo_upload(slot: u8) -> Result<(), StorageError> {
    let offset = photo_slot_offset(slot).ok_or(StorageError::TooLarge)?;
    with_storage(|storage| {
        storage
            .flash
            .erase(offset, offset + SECTOR_SIZE)
            .map_err(|_| StorageError::Io)
    })
    .unwrap_or(Err(StorageError::Unavailable))
}

#[allow(dead_code)]
pub fn write_photo_data_sector(slot: u8, sector_idx: u16, data: &[u8]) -> Result<(), StorageError> {
    if (sector_idx as u32) >= PHOTO_DATA_SECTORS || data.len() > SECTOR_SIZE as usize {
        return Err(StorageError::TooLarge);
    }
    let base = photo_slot_offset(slot).ok_or(StorageError::TooLarge)?;
    let offset = base + (1 + sector_idx as u32) * SECTOR_SIZE;
    let mut page = vec![0xFFu8; SECTOR_SIZE as usize];
    page[..data.len()].copy_from_slice(data);
    with_storage(|storage| {
        storage
            .flash
            .erase(offset, offset + SECTOR_SIZE)
            .map_err(|_| StorageError::Io)?;
        storage
            .flash
            .write(offset, &page)
            .map_err(|_| StorageError::Io)
    })
    .unwrap_or(Err(StorageError::Unavailable))
}

#[allow(dead_code)]
pub fn commit_photo_upload(slot: u8, crc32: u32, name: &str) -> Result<(), StorageError> {
    let offset = photo_slot_offset(slot).ok_or(StorageError::TooLarge)?;
    let mut header = [0u8; PHOTO_HEADER_LEN];
    header[0..4].copy_from_slice(&PHOTO_MAGIC);
    header[4..8].copy_from_slice(&crc32.to_le_bytes());
    header[8..12].copy_from_slice(&(PHOTO_DATA_BYTES as u32).to_le_bytes());
    header[12..14].copy_from_slice(&PHOTO_WIDTH.to_le_bytes());
    header[14..16].copy_from_slice(&PHOTO_HEIGHT.to_le_bytes());
    let mut trimmed_len = 0usize;
    for ch in name.chars() {
        let len = ch.len_utf8();
        if trimmed_len + len > 47 {
            break;
        }
        trimmed_len += len;
    }
    header[16] = trimmed_len as u8;
    header[17..17 + trimmed_len].copy_from_slice(&name.as_bytes()[..trimmed_len]);
    with_storage(|storage| {
        storage
            .flash
            .write(offset, &header)
            .map_err(|_| StorageError::Io)
    })
    .unwrap_or(Err(StorageError::Unavailable))
}

#[allow(dead_code)]
pub fn delete_photo(slot: u8) -> Result<(), StorageError> {
    let offset = photo_slot_offset(slot).ok_or(StorageError::TooLarge)?;
    with_storage(|storage| {
        storage
            .flash
            .erase(offset, offset + SECTOR_SIZE)
            .map_err(|_| StorageError::Io)
    })
    .unwrap_or(Err(StorageError::Unavailable))
}

#[allow(dead_code)]
pub fn delete_all_photos() -> Result<(), StorageError> {
    for meta in list_photos() {
        delete_photo(meta.slot)?;
    }
    Ok(())
}

pub fn read_photo_chunk(slot: u8, byte_offset: usize, out: &mut [u8]) -> Result<(), StorageError> {
    if byte_offset.saturating_add(out.len()) > PHOTO_DATA_BYTES {
        return Err(StorageError::TooLarge);
    }
    let base = photo_slot_offset(slot).ok_or(StorageError::TooLarge)?;
    let offset = base + SECTOR_SIZE + byte_offset as u32;
    with_storage(|storage| {
        storage
            .flash
            .read(offset, out)
            .map_err(|_| StorageError::Io)
    })
    .unwrap_or(Err(StorageError::Unavailable))
}
