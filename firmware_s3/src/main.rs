#![no_std]
#![no_main]

extern crate alloc;

use alloc::string::String;
use alloc::vec::Vec;
use core::cell::Cell;
use core::fmt;
use core::fmt::Write as _;
use core::sync::atomic::{AtomicBool, AtomicU32, AtomicU8, Ordering};

use embassy_executor::Spawner;
use embassy_futures::select::{select, Either};
use embassy_net::udp::{PacketMetadata, UdpSocket};
use embassy_net::{Ipv4Address, Runner, Stack, StackResources};
use embassy_sync::blocking_mutex::Mutex as BlockingMutex;
use embassy_sync::channel::Channel as SyncChannel;
use embassy_time::{Duration as EmbassyDuration, Instant, Timer};
use esp_hal::delay::Delay;
use esp_hal::dma_buffers;
use esp_hal::gpio::{DriveMode, DriveStrength, Flex, InputConfig, Level, OutputConfig, Pull};
use esp_hal::i2c::master::{Config as I2cConfig, Error as I2cError, I2c};
use esp_hal::i2s::master::{Channels, Config as I2sConfig, DataFormat, I2s};
use esp_hal::interrupt::software::SoftwareInterruptControl;
use esp_hal::rmt::{Channel, PulseCode, Rmt, Tx, TxChannelConfig, TxChannelCreator};
use esp_hal::system::Stack as CoreStack;
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::uart::{Config as UartConfig, Uart};
use esp_hal::{init, ram, Blocking, Config as HalConfig};
use esp_radio::wifi::scan::ScanConfig;
use esp_radio::wifi::sta::StationConfig as WifiStationConfig;
use esp_radio::wifi::{AuthenticationMethod, Config as WifiConfig, Interface, WifiController};
use esp_sync::RawMutex as EspRawMutex;
use static_cell::StaticCell;

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

static mut UART_TX: Option<Uart<'static, Blocking>> = None;

static LAST_AHT_TEMP: BlockingMutex<EspRawMutex, Cell<f32>> = BlockingMutex::new(Cell::new(0.0));
static LAST_BMP_TEMP: BlockingMutex<EspRawMutex, Cell<f32>> = BlockingMutex::new(Cell::new(0.0));

#[allow(clippy::deref_addrof)]
fn uart_println(args: fmt::Arguments) {
    UART_LOCK.lock(|_| unsafe {
        if let Some(tx) = &mut *(&raw mut UART_TX) {
            let _ = tx.write_fmt(args);
            let _ = tx.write_str("\n");
        }
    });
}

/// DSP-тракт работает на `Core 1`: получает готовые моно-блоки по 20 мс,
/// считает признаки/скоры и отправляет события обратно через общий канал.
fn voice_core_task() {
    let mut pipeline = kws::VoicePipeline::new(MIC_GAIN_DB);
    let delay = Delay::new();
    loop {
        match VOICE_CHANNEL.try_receive() {
            Ok(block) => {
                let events = pipeline.process(&block);
                let score = pipeline.last_score();
                VOICE_MAX_SCORE_BITS.fetch_max(score.to_bits(), Ordering::Relaxed);
                VOICE_VAD.store(pipeline.vad_active(), Ordering::Relaxed);
                VOICE_BLOCKS.fetch_add(1, Ordering::Relaxed);
                if events.wake_word {
                    uart_println(format_args!("WAKE_WORD detected! score={:.2}", score));
                    let _ = SENSOR_CHANNEL
                        .try_send(String::from("VOICE_EVENT:{\"event\":\"wake_word\"}"));
                }
                if events.command_ready {
                    uart_println(format_args!(
                        "voice: command ready, frames={}",
                        pipeline.command_len()
                    ));
                    pipeline.reset_to_listening();
                }
            }
            Err(_) => delay.delay_micros(200),
        }
    }
}

const AHT20_ADDR: u8 = 0x38;
const BMP280_ADDR: u8 = 0x77;
const UDP_PORT: u16 = 4210;

include!(concat!(env!("OUT_DIR"), "/wifi_networks.rs"));

#[allow(dead_code)]
mod kws;

static WIFI_STATUS: AtomicU8 = AtomicU8::new(0);
static SENSOR_CHANNEL: SyncChannel<EspRawMutex, String, 4> = SyncChannel::new();
static VOICE_CHANNEL: SyncChannel<EspRawMutex, [i16; 320], 8> = SyncChannel::new();
static VOICE_BLOCKS: AtomicU32 = AtomicU32::new(0);
static VOICE_MAX_SCORE_BITS: AtomicU32 = AtomicU32::new(0);
static VOICE_VAD: AtomicBool = AtomicBool::new(false);
static UART_LOCK: BlockingMutex<EspRawMutex, Cell<()>> = BlockingMutex::new(Cell::new(()));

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
    let idle = wire.is_high();

    wire.set_low();
    ow_delay_us(delay, 480);

    wire.set_high();
    ow_delay_us(delay, 70);
    let presence = wire.is_low();
    ow_delay_us(delay, 410);

    uart_println(format_args!("1wire: idle={} presence={}", idle, presence));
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
    uart_println(format_args!("1wire: scratchpad={:02X?}", scratchpad));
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
    uart_println(format_args!("aht20 raw: {:02X?}", buf));
    if (buf[0] & 0x80) != 0 {
        return Err(SensorError::Status);
    }
    let raw_hum = ((buf[1] as u32) << 12) | ((buf[2] as u32) << 4) | ((buf[3] as u32) >> 4);
    let humidity_pct = (raw_hum as f32) * 100.0 / 1_048_576.0;
    let raw_temp = (((buf[3] & 0x0F) as u32) << 16) | ((buf[4] as u32) << 8) | (buf[5] as u32);
    let temp_c = (raw_temp as f32) * 200.0 / 1_048_576.0 - 50.0;
    LAST_AHT_TEMP.lock(|t| t.set(temp_c));
    uart_println(format_args!(
        "aht20 temp={:.1}C humidity={:.1}% | bmp280 temp={:.1}C",
        temp_c,
        humidity_pct,
        LAST_BMP_TEMP.lock(|t| t.get())
    ));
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
    uart_println(format_args!("bmp280 raw: {:02X?}", raw));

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
    uart_println(format_args!(
        "bmp280 temp={:.1}C pressure={:.1}hPa adc_t={:.0} adc_p={:.0}",
        bmp_temp_c, pressure_hpa, adc_t, adc_p
    ));
    LAST_BMP_TEMP.lock(|t| t.set(bmp_temp_c as f32));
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

#[allow(dead_code)]
fn compute_mic_stats(buf: &[u8]) -> (f64, u32, f64) {
    let mut sum: f64 = 0.0;
    let mut count: u32 = 0;

    // 1-й проход: выбираем левый канал (первые 4 байта каждого 8-байтного стерео-фрейма),
    // сдвигаем значащие 24 бита INMP441 (>> 8) и ищем постоянную составляющую (DC offset)
    for frame in buf.chunks_exact(8) {
        let left_raw = i32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) >> 8;
        sum += left_raw as f64;
        count += 1;
    }
    if count == 0 {
        return (0.0, 0, -120.0);
    }
    let dc = sum / (count as f64);

    // 2-й проход: убираем DC offset, считаем пик и сумму квадратов
    let mut peak: u32 = 0;
    let mut sum_sq: f64 = 0.0;
    for frame in buf.chunks_exact(8) {
        let left_raw = i32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) >> 8;
        let centered = (left_raw as f64) - dc;
        let abs_val = if centered < 0.0 { -centered } else { centered };
        let abs_u32 = abs_val as u32;
        if abs_u32 > peak {
            peak = abs_u32;
        }
        sum_sq += centered * centered;
    }

    let rms = libm::sqrt(sum_sq / (count as f64));
    let db = if rms > 1.0 {
        20.0 * libm::log10(rms / 8_388_608.0)
    } else {
        -120.0
    };
    (rms, peak, db)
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

async fn try_network(
    wifi: &mut WifiController<'_>,
    stack: Stack<'_>,
    ssid: &str,
    password: &str,
) -> bool {
    uart_println(format_args!("wifi: trying SSID '{}'", ssid));
    let config = WifiConfig::Station(
        WifiStationConfig::default()
            .with_ssid(ssid)
            .with_password(password.into())
            .with_auth_method(AuthenticationMethod::WpaWpa2Personal),
    );
    if let Err(error) = wifi.set_config(&config) {
        uart_println(format_args!("wifi: set_config failed: {:?}", error));
        return false;
    }

    match with_timeout(EmbassyDuration::from_secs(12), wifi.connect_async()).await {
        Some(Ok(_)) => {}
        Some(Err(error)) => {
            uart_println(format_args!(
                "wifi: connect to '{}' failed: {:?}",
                ssid, error
            ));
            return false;
        }
        None => {
            uart_println(format_args!("wifi: connect to '{}' timed out", ssid));
            return false;
        }
    }

    match with_timeout(EmbassyDuration::from_secs(20), stack.wait_config_up()).await {
        Some(()) => {
            uart_println(format_args!(
                "wifi: connected to '{}', ip={:?}",
                ssid,
                stack.config_v4()
            ));
            true
        }
        None => {
            uart_println(format_args!("wifi: '{}' connected, but no IP", ssid));
            false
        }
    }
}

async fn connect_candidates(wifi: &mut WifiController<'_>, stack: Stack<'_>) -> bool {
    uart_println(format_args!("wifi: scanning"));
    let mut found: Vec<(&'static str, &'static str, i8)> = Vec::new();
    match with_timeout(
        EmbassyDuration::from_secs(8),
        wifi.scan_async(&ScanConfig::default()),
    )
    .await
    {
        Some(Ok(access_points)) => {
            for ap in access_points {
                for &(ssid, password) in WIFI_NETWORKS {
                    if valid_network(ssid) && ap.ssid.as_str() == ssid {
                        uart_println(format_args!(
                            "wifi: ap '{}' rssi={} auth={:?}",
                            ssid, ap.signal_strength, ap.auth_method
                        ));
                        found.push((ssid, password, ap.signal_strength));
                    }
                }
            }
        }
        Some(Err(error)) => uart_println(format_args!("wifi: scan failed: {:?}", error)),
        None => uart_println(format_args!("wifi: scan timed out")),
    }

    found.sort_by_key(|entry| core::cmp::Reverse(entry.2));

    let mut candidates: Vec<(&'static str, &'static str)> = found
        .into_iter()
        .map(|(ssid, password, _)| (ssid, password))
        .collect();
    for &(ssid, password) in WIFI_NETWORKS {
        if valid_network(ssid) && !candidates.iter().any(|c| c.0 == ssid) {
            candidates.push((ssid, password));
        }
    }

    for (ssid, password) in candidates {
        if try_network(wifi, stack, ssid, password).await {
            return true;
        }
    }
    false
}

fn make_udp_socket(stack: Stack<'static>) -> UdpSocket<'static> {
    static RX_META: StaticCell<[PacketMetadata; 4]> = StaticCell::new();
    static RX_BUF: StaticCell<[u8; 1024]> = StaticCell::new();
    static TX_META: StaticCell<[PacketMetadata; 4]> = StaticCell::new();
    static TX_BUF: StaticCell<[u8; 1024]> = StaticCell::new();

    let mut socket = UdpSocket::new(
        stack,
        RX_META.init([PacketMetadata::EMPTY; 4]),
        RX_BUF.init([0; 1024]),
        TX_META.init([PacketMetadata::EMPTY; 4]),
        TX_BUF.init([0; 1024]),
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
    let connected = connect_candidates(&mut wifi, stack).await;
    WIFI_STATUS.store(if connected { 1 } else { 2 }, Ordering::Relaxed);

    let socket = make_udp_socket(stack);
    let mut next_reconnect = Instant::now() + EmbassyDuration::from_secs(15);

    loop {
        if !wifi.is_connected() || !stack.is_config_up() {
            if Instant::now() >= next_reconnect {
                uart_println(format_args!("wifi: disconnected, reconnecting"));
                let connected = connect_candidates(&mut wifi, stack).await;
                WIFI_STATUS.store(if connected { 1 } else { 2 }, Ordering::Relaxed);
                next_reconnect = Instant::now() + EmbassyDuration::from_secs(15);
            } else {
                match select(
                    SENSOR_CHANNEL.receive(),
                    Timer::after(EmbassyDuration::from_millis(500)),
                )
                .await
                {
                    Either::First(_) | Either::Second(()) => {}
                }
                continue;
            }
        }

        match select(
            SENSOR_CHANNEL.receive(),
            Timer::after(EmbassyDuration::from_secs(2)),
        )
        .await
        {
            Either::First(payload) => {
                if stack.is_config_up() {
                    match socket
                        .send_to(payload.as_bytes(), (Ipv4Address::BROADCAST, UDP_PORT))
                        .await
                    {
                        Ok(()) => uart_println(format_args!(
                            "wifi: udp broadcast sent ({} bytes)",
                            payload.len()
                        )),
                        Err(error) => uart_println(format_args!("wifi: udp error: {:?}", error)),
                    }
                }
            }
            Either::Second(()) => {}
        }
    }
}

#[esp_rtos::main]
async fn main(spawner: Spawner) -> ! {
    esp_bootloader_esp_idf::esp_app_desc!();
    esp_alloc::heap_allocator!(#[ram(reclaimed)] size: 64 * 1024);
    esp_alloc::heap_allocator!(size: 36 * 1024);
    let peripherals = init(HalConfig::default());
    let mut delay = Delay::new();

    let tx: Uart<'static, Blocking> = Uart::new(peripherals.UART0, UartConfig::default())
        .unwrap()
        .with_rx(peripherals.GPIO3)
        .with_tx(peripherals.GPIO1);
    unsafe {
        UART_TX = Some(tx);
    }

    uart_println(format_args!("meteo_firmware_s3: start"));

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let software_interrupt = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, software_interrupt.software_interrupt0);
    static CORE1_STACK: StaticCell<CoreStack<40960>> = StaticCell::new();
    esp_rtos::start_second_core(
        peripherals.CPU_CTRL,
        software_interrupt.software_interrupt1,
        CORE1_STACK.init(CoreStack::new()),
        voice_core_task,
    );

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
        Timer::after(EmbassyDuration::from_secs(3)).await;
    } else {
        led_blink(&mut led48, &mut led38, (30, 20, 0), 300, 300, 3000).await;
    }
    led_set(&mut led48, &mut led38, (0, 0, 0));
    uart_println(format_args!("led: stage1 done"));

    uart_println(format_args!("wifi: init radio"));
    let mut wifi = WifiController::new(peripherals.WIFI, Default::default()).unwrap();
    if let Err(error) = wifi.set_max_tx_power(8) {
        uart_println(format_args!("wifi: set_max_tx_power failed: {:?}", error));
    }
    uart_println(format_args!("wifi: radio ready"));
    let interface = Interface::station();
    static NET_RESOURCES: StaticCell<StackResources<4>> = StaticCell::new();
    let (stack, runner) = embassy_net::new(
        interface,
        embassy_net::Config::dhcpv4(Default::default()),
        NET_RESOURCES.init(StackResources::new()),
        0x1234_5678_9abc_def0,
    );
    spawner.spawn(net_task(runner).unwrap());
    spawner.spawn(wifi_task(wifi, stack).unwrap());

    let blue_start = Instant::now();
    let mut blue_on = true;
    loop {
        led_set(
            &mut led48,
            &mut led38,
            if blue_on { (0, 0, 30) } else { (0, 0, 0) },
        );
        Timer::after(EmbassyDuration::from_millis(400)).await;
        blue_on = !blue_on;
        if WIFI_STATUS.load(Ordering::Relaxed) != 0
            && blue_start.elapsed() >= EmbassyDuration::from_secs(4)
        {
            break;
        }
    }

    let wifi_ok = WIFI_STATUS.load(Ordering::Relaxed) == 1;
    led_set(
        &mut led48,
        &mut led38,
        if wifi_ok { (0, 30, 0) } else { (30, 0, 0) },
    );
    Timer::after(EmbassyDuration::from_secs(10)).await;

    led_set(&mut led48, &mut led38, (0, 0, 0));
    Timer::after(EmbassyDuration::from_millis(1)).await;
    led_set(&mut led48, &mut led38, (0, 0, 0));

    // Вместо 6400 ставим 4092 байта (ровно 1 DMA-дескриптор без разрыва цепочки)
    let (_, mic_descriptors, _, _) = dma_buffers!(8184, 0);
    let i2s = I2s::new(
        peripherals.I2S0,
        peripherals.DMA_CH0,
        I2sConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(16_000))
            .with_data_format(DataFormat::Data32Channel32)
            .with_channels(Channels::STEREO),
    )
    .unwrap();
    let mut mic_rx = i2s
        .i2s_rx
        .with_bclk(peripherals.GPIO41)
        .with_ws(peripherals.GPIO42)
        .with_din(peripherals.GPIO2)
        .build(mic_descriptors);

    let mut mic_words = [0i32; 640];
    let mut mic_mono = [0i16; 320];
    // Два прогревочных блока I2S отбрасываем.
    let _ = mic_rx.read_words(&mut mic_words);
    let _ = mic_rx.read_words(&mut mic_words);

    let mut last_outdoor: Option<f32> = startup_ds.ok();
    let mut last_indoor_temp: Option<f32> = startup_aht_values.map(|(t, _)| t);
    let mut last_indoor_hum: Option<f32> = startup_aht_values.map(|(_, h)| h);
    let mut last_pressure: Option<f32> = startup_bmp
        .as_ref()
        .and_then(|res| res.as_ref().ok())
        .map(|(p, _)| *p);

    let mut next_sensor_report = Instant::now();
    let mut ds_next_conversion = Instant::now();
    let mut ds_conversion_started: Option<Instant> = None;

    loop {
        let now = Instant::now();

        // Датчики микроклимата и телеметрия ровно раз в 2 секунды.
        if now >= next_sensor_report {
            next_sensor_report = now + EmbassyDuration::from_secs(2);

            let (pressure_hpa, _bmp_temp) = match &bmp_cal {
                Some(cal) => match read_bmp280(&mut i2c, BMP280_ADDR, cal).await {
                    Ok((pressure, temp)) if (850.0..=1100.0).contains(&pressure) => {
                        last_pressure = Some(pressure);
                        (pressure, temp)
                    }
                    Ok((pressure, temp)) => {
                        uart_println(format_args!(
                            "bmp280 out of range pressure={:.1}, last={:?}",
                            pressure, last_pressure
                        ));
                        (last_pressure.unwrap_or(0.0), temp)
                    }
                    Err(e) => {
                        uart_println(format_args!("bmp280 error: {:?}", e));
                        (last_pressure.unwrap_or(0.0), 0.0)
                    }
                },
                None => (last_pressure.unwrap_or(0.0), 0.0),
            };

            Timer::after(EmbassyDuration::from_millis(20)).await;

            let (indoor_temp, indoor_humidity) = match read_aht20(&mut i2c).await {
                Ok((temp, hum))
                    if (-40.0..=85.0).contains(&temp) && (1.0..=100.0).contains(&hum) =>
                {
                    last_indoor_temp = Some(temp);
                    last_indoor_hum = Some(hum);
                    (temp, hum)
                }
                Err(e) => {
                    uart_println(format_args!("aht20 error: {:?}", e));
                    (
                        last_indoor_temp.unwrap_or(0.0),
                        last_indoor_hum.unwrap_or(0.0),
                    )
                }
                _ => (
                    last_indoor_temp.unwrap_or(0.0),
                    last_indoor_hum.unwrap_or(0.0),
                ),
            };

            let outdoor_temp = last_outdoor.unwrap_or(0.0);
            uart_println(format_args!(
                "outdoor={:.1} C indoor={:.1} C humidity={:.1}% pressure={:.1} hPa",
                outdoor_temp, indoor_temp, indoor_humidity, pressure_hpa
            ));

            let valid = last_indoor_temp.is_some_and(|t| (-40.0..=85.0).contains(&t))
                && last_indoor_hum.is_some_and(|h| (1.0..=100.0).contains(&h))
                && last_pressure.is_some_and(|p| (850.0..=1100.0).contains(&p));
            if valid {
                let mut payload = String::new();
                let _ = write!(
                    payload,
                    r#"SENSOR_JSON:{{"outdoor":{{"temperature_c":{:.1}}},"indoor":{{"temperature_c":{:.1},"relative_humidity_pct":{:.1},"pressure_hpa":{:.1}}}}}"#,
                    outdoor_temp,
                    last_indoor_temp.unwrap_or(0.0),
                    last_indoor_hum.unwrap_or(0.0),
                    last_pressure.unwrap_or(0.0)
                );
                uart_println(format_args!("{}", payload));
                let _ = SENSOR_CHANNEL.try_send(payload);

                let blocks = VOICE_BLOCKS.load(Ordering::Relaxed);
                let max_score = f32::from_bits(VOICE_MAX_SCORE_BITS.swap(0, Ordering::Relaxed));
                let vad = VOICE_VAD.load(Ordering::Relaxed);
                uart_println(format_args!(
                    "mic: blocks={} max_score={:.2} vad={}",
                    blocks, max_score, vad
                ));
            }
        }

        // DS18B20, фаза А: запуск фонового преобразования (~2 мс).
        if ds_conversion_started.is_none() && now >= ds_next_conversion {
            match ds18b20_start_conversion(&mut wire, &mut delay) {
                Ok(()) => ds_conversion_started = Some(Instant::now()),
                Err(error) => uart_println(format_args!("ds18b20 start error: {:?}", error)),
            }
            ds_next_conversion = now + EmbassyDuration::from_secs(2);
        }

        // Микрофон: блок ~20 мс (320 моно-сэмплов) непрерывно прогоняется через DSP-тракт.
        match mic_rx.read_words(&mut mic_words) {
            Ok(()) => {
                for (slot, pair) in mic_mono.iter_mut().zip(mic_words.chunks_exact(2)) {
                    *slot = (pair[0] >> 16) as i16;
                }
                let _ = VOICE_CHANNEL.try_send(mic_mono);
            }
            Err(error) => {
                uart_println(format_args!("mic error: {:?}", error));
                Timer::after(EmbassyDuration::from_millis(10)).await;
            }
        }

        // DS18B20, фаза Б: чтение результата через >= 800 мс (~5 мс).
        let now = Instant::now();
        if let Some(started) = ds_conversion_started {
            if now - started >= EmbassyDuration::from_millis(800) {
                let mut result = ds18b20_read_temperature(&mut wire, &mut delay);
                if result.is_err() {
                    delay.delay_micros(200);
                    result = ds18b20_read_temperature(&mut wire, &mut delay);
                }
                match result {
                    Ok(temp) if temp != 85.0 => last_outdoor = Some(temp),
                    Ok(_) => {}
                    Err(error) => uart_println(format_args!("ds18b20 error: {:?}", error)),
                }
                ds_conversion_started = None;
            }
        }
    }
}
