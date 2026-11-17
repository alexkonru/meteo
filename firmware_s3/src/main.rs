#![no_std]
#![no_main]

extern crate alloc;

use alloc::boxed::Box;
use alloc::string::String;
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};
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
use esp_hal::i2s::master::{Channels, Config as I2sConfig, DataFormat, I2s, I2sRx};
use esp_hal::interrupt::software::SoftwareInterruptControl;
use esp_hal::rmt::{Channel, PulseCode, Rmt, Tx, TxChannelConfig, TxChannelCreator};
use esp_hal::system::Stack as CoreStack;
use esp_hal::time::Rate;
use esp_hal::timer::timg::TimerGroup;
use esp_hal::uart::{Config as UartConfig, Uart, UartRx, UartTx};
use esp_hal::{clock::CpuClock, init, ram, Blocking, Config as HalConfig};
use esp_radio::wifi::scan::ScanConfig;
use esp_radio::wifi::sta::StationConfig as WifiStationConfig;
use esp_radio::wifi::{AuthenticationMethod, Config as WifiConfig, Interface, WifiController};
use esp_rtos::embassy::Executor;
use esp_sync::RawMutex as EspRawMutex;
use static_cell::StaticCell;

#[panic_handler]
fn panic(_info: &core::panic::PanicInfo) -> ! {
    loop {}
}

static CORE1_EXECUTOR: StaticCell<Executor> = StaticCell::new();
static CORE1_STACK: StaticCell<CoreStack<{ 32 * 1024 }>> = StaticCell::new();

static LAST_AHT_TEMP: BlockingMutex<EspRawMutex, Cell<f32>> = BlockingMutex::new(Cell::new(0.0));
static LAST_BMP_TEMP: BlockingMutex<EspRawMutex, Cell<f32>> = BlockingMutex::new(Cell::new(0.0));

fn uart_write_bytes(data: &[u8]) {
    UART.lock(|uart| {
        if let Some(tx) = uart.borrow_mut().as_mut() {
            let mut rest = data;
            while !rest.is_empty() {
                match tx.write(rest) {
                    Ok(0) | Err(_) => break,
                    Ok(written) => rest = &rest[written..],
                }
            }
        }
    });
}

fn uart_println(args: fmt::Arguments) {
    if MIC_MODE.load(Ordering::Relaxed) == MIC_MODE_PCM_DUMP {
        return;
    }
    UART.lock(|uart| {
        if let Some(tx) = uart.borrow_mut().as_mut() {
            let _ = tx.write_fmt(args);
            let _ = tx.write_str("\n");
        }
    });
}

fn mic_error_log(args: fmt::Arguments) {
    let now = Instant::now().as_millis() as u32;
    let last = MIC_LAST_ERROR_LOG_MS.load(Ordering::Relaxed);
    if now.wrapping_sub(last) >= 2_000 {
        MIC_LAST_ERROR_LOG_MS.store(now, Ordering::Relaxed);
        uart_println(args);
    }
}

fn wake_probe_log(raw: f32, rms: f32, vad: bool) {
    let now = Instant::now().as_millis() as u32;
    let last = MIC_LAST_WAKE_LOG_MS.load(Ordering::Relaxed);
    if now.wrapping_sub(last) >= 200 {
        MIC_LAST_WAKE_LOG_MS.store(now, Ordering::Relaxed);
        uart_println(format_args!(
            "wake: raw={:.2} rms={:.0} vad={}",
            raw, rms, vad
        ));
    }
}

/// Serial console command handler: `r` — recognition, `p` — PCM dump,
/// `l` — verbose logs. Polled outside the audio hot path.
#[embassy_executor::task]
async fn mode_task(mut rx: UartRx<'static, Blocking>) {
    let mut buffer = [0u8; 1];
    loop {
        if rx.read_ready() {
            if let Ok(1) = rx.read(&mut buffer) {
                let mode = match buffer[0] {
                    b'r' | b'R' => MIC_MODE_RECOGNITION,
                    b'p' | b'P' => MIC_MODE_PCM_DUMP,
                    b'l' | b'L' => MIC_MODE_LOG_VERBOSE,
                    _ => {
                        Timer::after(EmbassyDuration::from_millis(20)).await;
                        continue;
                    }
                };
                MIC_MODE.store(mode, Ordering::Relaxed);
                if mode == MIC_MODE_PCM_DUMP {
                    PCM_SEQ.store(0, Ordering::Relaxed);
                }
                let confirmation: &[u8] = match mode {
                    MIC_MODE_RECOGNITION => b"mic: mode=0\n",
                    MIC_MODE_PCM_DUMP => b"mic: mode=1\n",
                    _ => b"mic: mode=2\n",
                };
                uart_write_bytes(confirmation);
            }
        }
        Timer::after(EmbassyDuration::from_millis(20)).await;
    }
}

/// Continuous I2S capture and DSP/neural pipeline.
///
/// I2S BCLK/WS never stop: the circular DMA is drained on `Core 1`, the INMP441
/// DC bias is removed by a one-pole high-pass filter, and every 20 ms block is
/// fed directly to the wake/command pipeline. `Core 0` keeps UART, sensors and
/// Wi-Fi/network work so audio processing cannot delay them.
#[embassy_executor::task]
async fn mic_task(
    mut mic_rx: I2sRx<'static, Blocking>,
    rx_buffer: &'static mut [u8; MIC_RX_BYTES],
) {
    let mut pipeline = Box::new(kws::VoicePipeline::new(MIC_GAIN_DB));
    pipeline.set_wake_stride(3);
    let mut pop_buffer = alloc::vec![0u8; MIC_POP_CHUNK];
    let mut pending = alloc::vec![0u8; MIC_POP_CHUNK + 8];
    let mut pending_len = 0usize;
    let mut mono = [0i16; 320];
    let mut capture = [0i16; 320];
    let mut filled = 0usize;
    let mut dc = 0.0f32;
    let mut dc_initialized = false;
    let mut last_block_start: Option<Instant> = None;

    loop {
        let mut transfer = match mic_rx.read_dma_circular(&mut *rx_buffer) {
            Ok(transfer) => transfer,
            Err(error) => {
                pending_len = 0;
                filled = 0;
                dc_initialized = false;
                MIC_DMA_ERR.fetch_add(1, Ordering::Relaxed);
                mic_error_log(format_args!("mic: dma start error: {:?}", error));
                Timer::after(EmbassyDuration::from_millis(100)).await;
                continue;
            }
        };

        loop {
            let available = match transfer.available() {
                Ok(0) => {
                    Timer::after(EmbassyDuration::from_micros(500)).await;
                    continue;
                }
                Ok(available) => available,
                Err(error) => {
                    pending_len = 0;
                    filled = 0;
                    dc_initialized = false;
                    MIC_DMA_ERR.fetch_add(1, Ordering::Relaxed);
                    mic_error_log(format_args!("mic: dma available error: {:?}", error));
                    break;
                }
            };
            if available + 1_024 >= MIC_RX_BYTES {
                MIC_DMA_NEAR_FULL.fetch_add(1, Ordering::Relaxed);
                mic_error_log(format_args!(
                    "mic: dma near full available={} / {}",
                    available, MIC_RX_BYTES
                ));
            }
            let want = available.min(MIC_POP_CHUNK);
            let count = match transfer.pop(&mut pop_buffer[..want]) {
                Ok(count) => count,
                Err(error) => {
                    pending_len = 0;
                    filled = 0;
                    dc_initialized = false;
                    MIC_DMA_ERR.fetch_add(1, Ordering::Relaxed);
                    mic_error_log(format_args!("mic: dma pop error: {:?}", error));
                    break;
                }
            };
            MIC_POPS.fetch_add(1, Ordering::Relaxed);

            if pending_len + count > pending.len() {
                uart_println(format_args!(
                    "mic: pending overflow ({} + {} > {})",
                    pending_len,
                    count,
                    pending.len()
                ));
                pending_len = 0;
                continue;
            }
            pending[pending_len..pending_len + count].copy_from_slice(&pop_buffer[..count]);
            pending_len += count;
            let complete = pending_len & !7;
            for frame in pending[..complete].chunks_exact(8) {
                let left =
                    i32::from_le_bytes([frame[0], frame[1], frame[2], frame[3]]) >> MIC_SHIFT;
                let right =
                    i32::from_le_bytes([frame[4], frame[5], frame[6], frame[7]]) >> MIC_SHIFT;
                let _ = right;
                let raw = left as f32;
                if dc_initialized {
                    dc += (raw - dc) * MIC_DC_ALPHA;
                } else {
                    dc = raw;
                    dc_initialized = true;
                }
                let centered = raw - dc;
                if !(-32_768.0..=32_767.0).contains(&centered) {
                    MIC_CLIP_SAMPLES.fetch_add(1, Ordering::Relaxed);
                }
                MIC_PEAK_BITS.fetch_max(centered.abs().to_bits(), Ordering::Relaxed);
                mono[filled] = centered.clamp(-32_768.0, 32_767.0) as i16;
                capture[filled] = mono[filled];
                filled += 1;
                if filled == mono.len() {
                    MIC_DC_BITS.store(dc.to_bits(), Ordering::Relaxed);
                    let block_start = Instant::now();
                    if let Some(previous) = last_block_start {
                        let gap = block_start.duration_since(previous).as_micros() as u32;
                        VOICE_BLOCK_GAP_US_MAX.fetch_max(gap, Ordering::Relaxed);
                    }
                    last_block_start = Some(block_start);
                    let mut sum = 0i64;
                    for &sample in &mono {
                        sum += sample as i64;
                    }
                    let mean = (sum / mono.len() as i64) as i32;
                    let mut sum_squared = 0i64;
                    for &sample in &mono {
                        let deviation = sample as i32 - mean;
                        sum_squared += (deviation * deviation) as i64;
                    }
                    let rms = libm::sqrtf(sum_squared as f32 / mono.len() as f32);
                    MIC_RMS_BITS.store(rms.to_bits(), Ordering::Relaxed);

                    if MIC_MODE.load(Ordering::Relaxed) == MIC_MODE_PCM_DUMP {
                        let sequence = PCM_SEQ.fetch_add(1, Ordering::Relaxed);
                        let mut packet = [0u8; 10 + 640];
                        packet[..4].copy_from_slice(b"PCMB");
                        packet[4..8].copy_from_slice(&sequence.to_le_bytes());
                        packet[8..10].copy_from_slice(&(640u16).to_le_bytes());
                        for (index, sample) in capture.iter().enumerate() {
                            let offset = 10 + index * 2;
                            packet[offset..offset + 2].copy_from_slice(&sample.to_le_bytes());
                        }
                        uart_write_bytes(&packet);
                    }

                    let process_start = Instant::now();
                    let events = if MIC_MODE.load(Ordering::Relaxed) == MIC_MODE_PCM_DUMP {
                        Default::default()
                    } else {
                        pipeline.process(&mono)
                    };
                    let process_us = process_start.elapsed().as_micros() as u32;
                    VOICE_PROC_US_SUM.fetch_add(process_us, Ordering::Relaxed);
                    VOICE_PROC_US_MAX.fetch_max(process_us, Ordering::Relaxed);
                    let score = pipeline.last_score();
                    let raw = pipeline.last_raw_score();
                    let vad = pipeline.vad_active();
                    VOICE_MAX_SCORE_BITS.fetch_max(score.to_bits(), Ordering::Relaxed);
                    VOICE_MAX_RAW_BITS.fetch_max(raw.to_bits(), Ordering::Relaxed);
                    VOICE_VAD.store(vad, Ordering::Relaxed);
                    VOICE_BLOCKS.fetch_add(1, Ordering::Relaxed);
                    if !events.wake_word
                        && pipeline.state() == kws::VoicePipelineState::ListeningWakeWord
                        && raw >= 0.25
                    {
                        wake_probe_log(raw, rms, vad);
                    }
                    if events.wake_word {
                        uart_println(format_args!("WAKE_WORD detected! score={:.2}", score));
                        let payload = String::from("VOICE_EVENT:{\"event\":\"wake_word\"}");
                        uart_println(format_args!("{}", payload));
                        let _ = SENSOR_CHANNEL.try_send(payload);
                    }
                    if events.command_ready {
                        let frames = pipeline.command_len();
                        let speech = pipeline.command_speech_frames();
                        let gate = if speech == 0 {
                            Some(kws::CommandVerdict::NoSpeech)
                        } else if speech < CMD_MIN_SPEECH_FRAMES || frames < CMD_MIN_WINDOW_FRAMES {
                            Some(kws::CommandVerdict::TooShort)
                        } else {
                            None
                        };
                        let classify_start = Instant::now();
                        let decision = match gate {
                            Some(verdict) => kws::CommandDecision::rejected(verdict),
                            None => pipeline.classify_command_decision(),
                        };
                        let classify_us = classify_start.elapsed().as_micros() as u32;
                        if gate.is_none() {
                            VOICE_CLASSIFY_US_MAX.fetch_max(classify_us, Ordering::Relaxed);
                        }
                        uart_println(format_args!(
                            "cmd: len={} speech={} top1='{}' p={:.3} top2='{}' p={:.3} margin={:.3} verdict={}",
                            frames,
                            speech,
                            decision.top1_label,
                            decision.top1,
                            decision.top2_label,
                            decision.top2,
                            decision.margin,
                            decision.verdict.as_str()
                        ));
                        let mut payload = String::new();
                        if let Some((query, confidence)) = decision.accepted() {
                            uart_println(format_args!(
                                "VOICE_CMD classified: query='{}' conf={:.2}",
                                query, confidence
                            ));
                            let _ = write!(
                                payload,
                                "VOICE_EVENT:{{\"event\":\"command\",\"query\":\"{}\",\"confidence\":{:.3}}}",
                                query, confidence
                            );
                        } else if gate.is_some() {
                            uart_println(format_args!(
                                "VOICE_CMD not heard, reason={}",
                                decision.verdict.as_str()
                            ));
                            payload.push_str("VOICE_EVENT:{\"event\":\"not_heard\"}");
                        } else {
                            uart_println(format_args!(
                                "VOICE_CMD not understood, reason={}",
                                decision.verdict.as_str()
                            ));
                            payload.push_str("VOICE_EVENT:{\"event\":\"not_understood\"}");
                        }
                        uart_println(format_args!("{}", payload));
                        let _ = SENSOR_CHANNEL.try_send(payload);
                        pipeline.reset_to_listening();
                    }
                    filled = 0;
                }
            }

            if complete > 0 {
                let remaining = pending_len - complete;
                pending.copy_within(complete..pending_len, 0);
                pending_len = remaining;
            }

            Timer::after(EmbassyDuration::from_micros(100)).await;
        }

        Timer::after(EmbassyDuration::from_millis(10)).await;
    }
}

/// Сдвиг 24-битного сэмпла INMP441 в i16.
/// >>12 давал потолок −24 dBFS и клиппинг близкой речи.
/// >>14 → потолок −12 dBFS (запас 4×).
const MIC_SHIFT: u32 = 14;
/// Ring: 8 × 4092 = 256 ms of headroom for a ~114 ms CommandNet call.
const MIC_RX_BYTES: usize = 32_736;
/// Pop at most 2 × 4092 = 64 ms per iteration.
const MIC_POP_CHUNK: usize = 8_184;
const MIC_DC_ALPHA: f32 = 0.001;
const MIC_MODE_RECOGNITION: u8 = 0;
const MIC_MODE_PCM_DUMP: u8 = 1;
const MIC_MODE_LOG_VERBOSE: u8 = 2;
/// Dual-core is kept compile-checked; Core0 is the safe default.
const MIC_ON_CORE1: bool = false;
const UART_BAUD: u32 = 921_600;

const AHT20_ADDR: u8 = 0x38;
const BMP280_ADDR: u8 = 0x77;
const UDP_PORT: u16 = 4210;

include!(concat!(env!("OUT_DIR"), "/wifi_networks.rs"));

mod kws;

static WIFI_STATUS: AtomicU8 = AtomicU8::new(0);
static SENSOR_CHANNEL: SyncChannel<EspRawMutex, String, 4> = SyncChannel::new();
static VOICE_BLOCKS: AtomicU32 = AtomicU32::new(0);
static VOICE_MAX_SCORE_BITS: AtomicU32 = AtomicU32::new(0);
static VOICE_MAX_RAW_BITS: AtomicU32 = AtomicU32::new(0);
static VOICE_VAD: AtomicBool = AtomicBool::new(false);
static MIC_RMS_BITS: AtomicU32 = AtomicU32::new(0);
static MIC_CLIP_SAMPLES: AtomicU32 = AtomicU32::new(0);
static MIC_PEAK_BITS: AtomicU32 = AtomicU32::new(0);
static MIC_DC_BITS: AtomicU32 = AtomicU32::new(0);
static MIC_POPS: AtomicU32 = AtomicU32::new(0);
static MIC_DMA_NEAR_FULL: AtomicU32 = AtomicU32::new(0);
static MIC_DMA_ERR: AtomicU32 = AtomicU32::new(0);
static MIC_LAST_ERROR_LOG_MS: AtomicU32 = AtomicU32::new(0);
static MIC_LAST_WAKE_LOG_MS: AtomicU32 = AtomicU32::new(0);
static ONEWIRE_ATTEMPTS: AtomicU32 = AtomicU32::new(0);
static ONEWIRE_FAILURES: AtomicU32 = AtomicU32::new(0);
static PCM_SEQ: AtomicU32 = AtomicU32::new(0);
static MIC_MODE: AtomicU8 = AtomicU8::new(MIC_MODE_RECOGNITION);
static VOICE_PROC_US_SUM: AtomicU32 = AtomicU32::new(0);
static VOICE_PROC_US_MAX: AtomicU32 = AtomicU32::new(0);
static VOICE_CLASSIFY_US_MAX: AtomicU32 = AtomicU32::new(0);
static VOICE_BLOCK_GAP_US_MAX: AtomicU32 = AtomicU32::new(0);
const CMD_MIN_SPEECH_FRAMES: usize = kws::CMD_MIN_SPEECH_FRAMES;
const CMD_MIN_WINDOW_FRAMES: usize = kws::CMD_MIN_WINDOW_FRAMES;
/// `esp-sync 0.2.1` enables `multi_core` for ESP32-S3; its `RawMutex`
/// disables interrupts on the current core and tracks the core id atomically,
/// so this UART mutex is safe if `MIC_ON_CORE1` is ever re-enabled.
static UART: BlockingMutex<EspRawMutex, RefCell<Option<UartTx<'static, Blocking>>>> =
    BlockingMutex::new(RefCell::new(None));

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

    ONEWIRE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
    if !presence {
        ONEWIRE_FAILURES.fetch_add(1, Ordering::Relaxed);
    }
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
    let peripherals = init(HalConfig::default().with_cpu_clock(CpuClock::max()));
    let mut delay = Delay::new();

    let uart = Uart::new(
        peripherals.UART0,
        UartConfig::default().with_baudrate(UART_BAUD),
    )
    .unwrap()
    .with_rx(peripherals.GPIO3)
    .with_tx(peripherals.GPIO1);
    let (uart_rx, uart_tx) = uart.split();
    UART.lock(|slot| *slot.borrow_mut() = Some(uart_tx));

    uart_println(format_args!("meteo_firmware_s3: start"));

    let timg0 = TimerGroup::new(peripherals.TIMG0);
    let software_interrupt = SoftwareInterruptControl::new(peripherals.SW_INTERRUPT);
    esp_rtos::start(timg0.timer0, software_interrupt.software_interrupt0);
    spawner.spawn(mode_task(uart_rx).unwrap());
    let (mic_buffer, mic_descriptors, _, _) = dma_buffers!(MIC_RX_BYTES, 0);
    let i2s = I2s::new(
        peripherals.I2S0,
        peripherals.DMA_CH0,
        I2sConfig::new_tdm_philips()
            .with_sample_rate(Rate::from_hz(16_000))
            .with_data_format(DataFormat::Data32Channel32)
            .with_channels(Channels::STEREO),
    )
    .unwrap();
    let mic_rx = i2s
        .i2s_rx
        .with_bclk(peripherals.GPIO41)
        .with_ws(peripherals.GPIO42)
        .with_din(peripherals.GPIO2)
        .build(mic_descriptors);
    if MIC_ON_CORE1 {
        esp_rtos::start_second_core(
            peripherals.CPU_CTRL,
            software_interrupt.software_interrupt1,
            CORE1_STACK.init(CoreStack::new()),
            move || {
                let executor = CORE1_EXECUTOR.init(Executor::new());
                executor.run(|spawner| match mic_task(mic_rx, mic_buffer) {
                    Ok(token) => spawner.spawn(token),
                    Err(error) => uart_println(format_args!(
                        "mic: SPAWN FAILED — task arena too small (heap 100 KiB): {:?}",
                        error
                    )),
                });
            },
        );
    } else {
        match mic_task(mic_rx, mic_buffer) {
            Ok(token) => spawner.spawn(token),
            Err(error) => uart_println(format_args!(
                "mic: SPAWN FAILED — task arena too small (heap 100 KiB): {:?}",
                error
            )),
        }
    }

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

            match last_outdoor {
                Some(outdoor_temp) => uart_println(format_args!(
                    "outdoor={:.1} C indoor={:.1} C humidity={:.1}% pressure={:.1} hPa",
                    outdoor_temp, indoor_temp, indoor_humidity, pressure_hpa
                )),
                None => uart_println(format_args!(
                    "outdoor=— C indoor={:.1} C humidity={:.1}% pressure={:.1} hPa",
                    indoor_temp, indoor_humidity, pressure_hpa
                )),
            }

            let valid = last_indoor_temp.is_some_and(|t| (-40.0..=85.0).contains(&t))
                && last_indoor_hum.is_some_and(|h| (1.0..=100.0).contains(&h))
                && last_pressure.is_some_and(|p| (850.0..=1100.0).contains(&p));
            if valid {
                let mut payload = String::new();
                if let Some(outdoor_temp) = last_outdoor {
                    let _ = write!(
                        payload,
                        r#"SENSOR_JSON:{{"outdoor":{{"temperature_c":{:.1}}},"indoor":{{"temperature_c":{:.1},"relative_humidity_pct":{:.1},"pressure_hpa":{:.1}}}}}"#,
                        outdoor_temp,
                        last_indoor_temp.unwrap_or(0.0),
                        last_indoor_hum.unwrap_or(0.0),
                        last_pressure.unwrap_or(0.0)
                    );
                } else {
                    let _ = write!(
                        payload,
                        r#"SENSOR_JSON:{{"outdoor":null,"indoor":{{"temperature_c":{:.1},"relative_humidity_pct":{:.1},"pressure_hpa":{:.1}}}}}"#,
                        last_indoor_temp.unwrap_or(0.0),
                        last_indoor_hum.unwrap_or(0.0),
                        last_pressure.unwrap_or(0.0)
                    );
                }
                uart_println(format_args!("{}", payload));
                let _ = SENSOR_CHANNEL.try_send(payload);
            }

            let blocks = VOICE_BLOCKS.swap(0, Ordering::Relaxed);
            let process_sum = VOICE_PROC_US_SUM.swap(0, Ordering::Relaxed);
            let process_max = VOICE_PROC_US_MAX.swap(0, Ordering::Relaxed);
            let gap_max = VOICE_BLOCK_GAP_US_MAX.swap(0, Ordering::Relaxed);
            let max_score = f32::from_bits(VOICE_MAX_SCORE_BITS.swap(0, Ordering::Relaxed));
            let max_raw = f32::from_bits(VOICE_MAX_RAW_BITS.swap(0, Ordering::Relaxed));
            let vad = VOICE_VAD.load(Ordering::Relaxed);
            let rms = f32::from_bits(MIC_RMS_BITS.load(Ordering::Relaxed));
            let peak = f32::from_bits(MIC_PEAK_BITS.swap(0, Ordering::Relaxed));
            let dc = f32::from_bits(MIC_DC_BITS.load(Ordering::Relaxed));
            let clip_samples = MIC_CLIP_SAMPLES.swap(0, Ordering::Relaxed);
            let clip_pct = if blocks > 0 {
                clip_samples as f32 * 100.0 / (blocks as f32 * 320.0)
            } else {
                0.0
            };
            let pops = MIC_POPS.swap(0, Ordering::Relaxed);
            let near_full = MIC_DMA_NEAR_FULL.swap(0, Ordering::Relaxed);
            let dma_err = MIC_DMA_ERR.swap(0, Ordering::Relaxed);
            let classify_us = VOICE_CLASSIFY_US_MAX.swap(0, Ordering::Relaxed);
            let process_avg = process_sum.checked_div(blocks).unwrap_or(0);
            uart_println(format_args!(
                "mic: blocks={} avg_us={} max_us={} gap_max_us={} pops={} near_full={} dma_err={} rms={:.0} clip_pct={:.2} peak={:.0} dc={:.1} max_score={:.2} max_raw={:.2} classify_us={} vad={}",
                blocks,
                process_avg,
                process_max,
                gap_max,
                pops,
                near_full,
                dma_err,
                rms,
                clip_pct,
                peak,
                dc,
                max_score,
                max_raw,
                classify_us,
                vad
            ));
        }

        // DS18B20, фаза А: запуск фонового преобразования (~2 мс).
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

        // Yield so the microphone DMA task can drain the circular buffer.
        Timer::after(EmbassyDuration::from_millis(1)).await;
    }
}
