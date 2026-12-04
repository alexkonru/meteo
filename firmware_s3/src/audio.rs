use alloc::vec::Vec;
use core::sync::atomic::{AtomicBool, AtomicU32, Ordering};

use embassy_futures::select::{select, Either};
use embassy_sync::signal::Signal;
use esp_hal::i2s::master::asynch::I2sWriteDmaTransferAsync;
use esp_hal::i2s::master::I2sTx;
use esp_hal::Async;
use esp_sync::RawMutex as EspRawMutex;

use crate::storage::{self, StorageError, VOICE_PACK_MAX_BYTES};
use crate::{config_snapshot, uart_println};
use core_logic::config::VoiceProfile;
use core_logic::voice::{ClipId, SpeechItem, CLIP_COUNT};

pub const SAMPLE_RATE_HZ: u32 = 16_000;
pub const CHUNK_BYTES: usize = 4096;
pub const DMA_TX_BYTES: usize = 16 * 1024;

#[repr(align(4))]
struct DmaRing([u8; DMA_TX_BYTES]);

static mut RING_BUFFER: DmaRing = DmaRing([0; DMA_TX_BYTES]);
static SILENCE: [u8; DMA_TX_BYTES] = [0; DMA_TX_BYTES];

type AudioTransfer = I2sWriteDmaTransferAsync<'static, &'static mut [u8; DMA_TX_BYTES]>;

const CHUNK_FRAMES: usize = CHUNK_BYTES / 4;
const CLIP_FADE_SAMPLES: usize = 128;
const SUMMARY_EDGE_SILENCE_MS: u16 = 40;
const STOP_FADE_MS: u32 = 20;
const STOP_FADE_SAMPLES: usize = samples_for_ms(STOP_FADE_MS);
const DC_BLOCK_R: f32 = 0.995;
const FADE_MS: u32 = 10;
const EDGE_FADE_MS: u32 = 8;
const NOTE_1_MS: u32 = 110;
const NOTE_2_MS: u32 = 110;
const NOTE_3_MS: u32 = 180;
const TAIL_SILENCE_MS: u32 = 40;
const TOTAL_MS: u32 = NOTE_1_MS + NOTE_2_MS + NOTE_3_MS + TAIL_SILENCE_MS;
const FADE_SAMPLES: usize = samples_for_ms(FADE_MS);
const EDGE_FADE_SAMPLES: usize = samples_for_ms(EDGE_FADE_MS);
const NOTE_1_SAMPLES: usize = samples_for_ms(NOTE_1_MS);
const NOTE_2_SAMPLES: usize = samples_for_ms(NOTE_2_MS);
const NOTE_3_SAMPLES: usize = samples_for_ms(NOTE_3_MS);
const TOTAL_SAMPLES: usize = samples_for_ms(TOTAL_MS);
const CHIME_AMPLITUDE: f32 = 0.5;

const VOICE_HEADER_LEN: u32 = 16;
const VOICE_ENTRY_LEN: u32 = 8;
const VOICE_PACK_VERSION: u16 = 1;
const VOICE_PACK_VOICES: u8 = 2;
const ADPCM_READ_BYTES: usize = 512;
const FLASH_READ_BYTES: usize = ADPCM_READ_BYTES + 8;

const STEP_TABLE: [i32; 89] = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41, 45, 50, 55, 60, 66,
    73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190, 209, 230, 253, 279, 307, 337, 371, 408, 449,
    494, 544, 598, 658, 724, 796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132, 7845, 8630, 9493,
    10442, 11487, 12635, 13899, 15289, 16818, 18500, 20350, 22385, 24623, 27086, 29794, 32767,
];
const INDEX_TABLE: [i8; 16] = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8];

#[derive(Clone, Debug)]
pub enum AudioCommand {
    TestChime,
    PlaySummary(Vec<SpeechItem>),
    Stop,
}

enum PlayResult {
    Done,
    Stop,
    Chime,
    Restart(Vec<SpeechItem>),
}

#[derive(Clone, Copy)]
struct VoicePack {
    voice_index: u8,
    total_size: u32,
}

struct PcmChunk {
    bytes: [u8; CHUNK_BYTES],
    frames: usize,
}

impl PcmChunk {
    const fn new() -> Self {
        Self {
            bytes: [0u8; CHUNK_BYTES],
            frames: 0,
        }
    }

    fn clear(&mut self) {
        self.frames = 0;
    }

    fn push(&mut self, sample: i16, gain: f32) {
        if self.frames >= CHUNK_FRAMES {
            return;
        }
        let value = (sample as f32 * gain).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
        let bytes = value.to_le_bytes();
        let offset = self.frames * 4;
        self.bytes[offset..offset + 2].copy_from_slice(&bytes);
        self.bytes[offset + 2..offset + 4].copy_from_slice(&bytes);
        self.frames += 1;
    }

    fn push_silence(&mut self, frames: usize) {
        let count = frames.min(CHUNK_FRAMES - self.frames);
        let start = self.frames * 4;
        let end = (self.frames + count) * 4;
        self.bytes[start..end].fill(0);
        self.frames += count;
    }

    fn last_sample(&self) -> i16 {
        if self.frames == 0 {
            return 0;
        }
        let offset = (self.frames - 1) * 4;
        i16::from_le_bytes([self.bytes[offset], self.bytes[offset + 1]])
    }

    fn fade_out(&mut self, samples: usize) {
        let fade = samples.min(self.frames);
        if fade == 0 {
            return;
        }
        let start = self.frames - fade;
        for index in 0..fade {
            let factor = (fade - 1 - index) as f32 / fade as f32;
            let offset = (start + index) * 4;
            let value =
                i16::from_le_bytes([self.bytes[offset], self.bytes[offset + 1]]) as f32 * factor;
            let bytes = (value as i16).to_le_bytes();
            self.bytes[offset..offset + 2].copy_from_slice(&bytes);
            self.bytes[offset + 2..offset + 4].copy_from_slice(&bytes);
        }
    }
}

struct GainRamp {
    current: f32,
    target: f32,
    step: f32,
}

impl GainRamp {
    fn new(target: f32) -> Self {
        Self {
            current: 0.0,
            target,
            step: target / EDGE_FADE_SAMPLES as f32,
        }
    }

    fn next(&mut self) -> f32 {
        let value = self.current;
        if self.current < self.target {
            self.current = (self.current + self.step).min(self.target);
        }
        value
    }
}

pub static AUDIO_CMD: Signal<EspRawMutex, AudioCommand> = Signal::new();
pub static AUDIO_PLAYING: AtomicBool = AtomicBool::new(false);
pub static AUDIO_DONE_SEQ: AtomicU32 = AtomicU32::new(0);

pub fn request_test_chime() {
    AUDIO_CMD.signal(AudioCommand::TestChime);
}

pub fn request_summary(items: Vec<SpeechItem>) {
    AUDIO_CMD.signal(AudioCommand::PlaySummary(items));
}

pub fn request_stop() {
    AUDIO_CMD.signal(AudioCommand::Stop);
}

pub fn is_playing() -> bool {
    AUDIO_PLAYING.load(Ordering::Acquire)
}

pub fn done_seq() -> u32 {
    AUDIO_DONE_SEQ.load(Ordering::Acquire)
}

const fn samples_for_ms(ms: u32) -> usize {
    (SAMPLE_RATE_HZ as usize * ms as usize) / 1000
}

fn note_at(sample: usize) -> Option<(f32, usize, usize)> {
    if sample < NOTE_1_SAMPLES {
        Some((523.25, sample, NOTE_1_SAMPLES))
    } else if sample < NOTE_1_SAMPLES + NOTE_2_SAMPLES {
        Some((659.25, sample - NOTE_1_SAMPLES, NOTE_2_SAMPLES))
    } else if sample < NOTE_1_SAMPLES + NOTE_2_SAMPLES + NOTE_3_SAMPLES {
        Some((
            783.99,
            sample - NOTE_1_SAMPLES - NOTE_2_SAMPLES,
            NOTE_3_SAMPLES,
        ))
    } else {
        None
    }
}

fn envelope(local: usize, len: usize) -> f32 {
    let fade = FADE_SAMPLES.min(len / 2);
    if fade == 0 {
        return 1.0;
    }
    if local < fade {
        local as f32 / fade as f32
    } else if local + fade >= len {
        (len - 1 - local) as f32 / fade as f32
    } else {
        1.0
    }
}

fn chime_sample(sample: usize, gain: f32) -> i16 {
    let Some((frequency, local, note_len)) = note_at(sample) else {
        return 0;
    };
    let time = local as f32 / SAMPLE_RATE_HZ as f32;
    let phase = core::f32::consts::PI * 2.0 * frequency * time;
    let value =
        libm::sinf(phase) * envelope(local, note_len) * gain * CHIME_AMPLITUDE * i16::MAX as f32;
    value.clamp(i16::MIN as f32, i16::MAX as f32) as i16
}

fn gain_for(volume_pct: u8, cap_pct: u8) -> f32 {
    let volume = volume_pct.min(100) as f32 / 100.0;
    let cap = cap_pct.clamp(10, 90) as f32 / 100.0;
    volume * volume * cap
}

fn read_voice_range(offset: u32, out: &mut [u8]) -> Result<(), StorageError> {
    if out.is_empty() {
        return Ok(());
    }
    let aligned_offset = offset & !3;
    let lead = (offset - aligned_offset) as usize;
    let aligned_len = (lead + out.len() + 3) & !3;
    if aligned_len > FLASH_READ_BYTES {
        return Err(StorageError::TooLarge);
    }
    let mut scratch = [0u8; FLASH_READ_BYTES];
    storage::read_voice_bytes(aligned_offset, &mut scratch[..aligned_len])?;
    out.copy_from_slice(&scratch[lead..lead + out.len()]);
    Ok(())
}

async fn push_bytes(transfer: &mut AudioTransfer, mut data: &[u8]) -> Result<(), ()> {
    while !data.is_empty() {
        let written = transfer.push(data).await.map_err(|_| ())?;
        if written == 0 {
            return Err(());
        }
        data = &data[written..];
    }
    Ok(())
}

async fn flush_silence(transfer: &mut AudioTransfer) -> Result<(), ()> {
    push_bytes(transfer, &SILENCE).await
}

async fn keep_silence(transfer: &mut AudioTransfer) -> Result<(), ()> {
    push_bytes(transfer, &SILENCE[..CHUNK_BYTES]).await
}

fn take_play_result() -> Option<PlayResult> {
    match AUDIO_CMD.try_take() {
        Some(AudioCommand::Stop) => Some(PlayResult::Stop),
        Some(AudioCommand::TestChime) => Some(PlayResult::Chime),
        Some(AudioCommand::PlaySummary(items)) => Some(PlayResult::Restart(items)),
        None => None,
    }
}

fn fill_chime_chunk(chunk: &mut PcmChunk, position: &mut usize, gain: f32) {
    chunk.clear();
    while chunk.frames < CHUNK_FRAMES && *position < TOTAL_SAMPLES {
        chunk.push(chime_sample(*position, gain), 1.0);
        *position += 1;
    }
}

fn fill_stop_fade(chunk: &mut PcmChunk, start: i16) {
    chunk.clear();
    let fade = STOP_FADE_SAMPLES.min(CHUNK_FRAMES);
    if fade > 1 {
        for index in 0..fade {
            let factor = (fade - 1 - index) as f32 / (fade - 1) as f32;
            let value = (start as f32 * factor).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
            chunk.push(value, 1.0);
        }
    }
    chunk.push_silence(CHUNK_FRAMES - chunk.frames);
}

async fn push_stop_fade(transfer: &mut AudioTransfer, start: i16) -> Result<(), ()> {
    let mut fade = PcmChunk::new();
    fill_stop_fade(&mut fade, start);
    let bytes = fade.frames * 4;
    push_bytes(transfer, &fade.bytes[..bytes]).await?;
    flush_silence(transfer).await
}

async fn play_chime(transfer: &mut AudioTransfer, volume_pct: u8, cap_pct: u8) -> PlayResult {
    let gain = gain_for(volume_pct, cap_pct);
    let mut position = 0usize;
    let mut chunk = PcmChunk::new();
    let mut last_output = 0i16;

    loop {
        match AUDIO_CMD.try_take() {
            Some(AudioCommand::Stop) => {
                let _ = push_stop_fade(transfer, last_output).await;
                return PlayResult::Stop;
            }
            Some(AudioCommand::TestChime) => {
                let _ = push_stop_fade(transfer, last_output).await;
                return PlayResult::Chime;
            }
            Some(AudioCommand::PlaySummary(items)) => {
                let _ = push_stop_fade(transfer, last_output).await;
                return PlayResult::Restart(items);
            }
            None => {}
        }

        fill_chime_chunk(&mut chunk, &mut position, gain);
        if chunk.frames == 0 {
            break;
        }
        last_output = chunk.last_sample();
        let bytes = chunk.frames * 4;
        if push_bytes(transfer, &chunk.bytes[..bytes]).await.is_err() {
            return PlayResult::Done;
        }
    }

    let _ = flush_silence(transfer).await;
    PlayResult::Done
}

fn voice_index(profile: VoiceProfile) -> u8 {
    match profile {
        VoiceProfile::Eugene | VoiceProfile::EugeneWarm => 0,
        VoiceProfile::Kseniya | VoiceProfile::XeniaSoft => 1,
    }
}

fn open_voice_pack(profile: VoiceProfile) -> Option<VoicePack> {
    let mut header = [0u8; VOICE_HEADER_LEN as usize];
    if let Err(error) = read_voice_range(0, &mut header) {
        uart_println(format_args!("audio: voice pack flash read err={:?}", error));
        return None;
    }
    let version = u16::from_le_bytes([header[4], header[5]]);
    let voices = header[6];
    let clips = header[7];
    let sample_rate = u32::from_le_bytes([header[8], header[9], header[10], header[11]]);
    let total_size = u32::from_le_bytes([header[12], header[13], header[14], header[15]]);
    let index_len =
        VOICE_HEADER_LEN + VOICE_PACK_VOICES as u32 * CLIP_COUNT as u32 * VOICE_ENTRY_LEN;
    if &header[0..4] != b"MVP1"
        || version != VOICE_PACK_VERSION
        || voices != VOICE_PACK_VOICES
        || clips as usize != CLIP_COUNT
        || sample_rate != SAMPLE_RATE_HZ
        || total_size < index_len
        || total_size as usize > VOICE_PACK_MAX_BYTES
    {
        uart_println(format_args!(
            "audio: voice pack invalid magic={:02X?} ver={} voices={} clips={} sr={} size={} (expected clips={} max={})",
            &header[0..4],
            version,
            voices,
            clips,
            sample_rate,
            total_size,
            CLIP_COUNT,
            VOICE_PACK_MAX_BYTES
        ));
        return None;
    }
    uart_println(format_args!(
        "audio: voice pack ok magic={:02X?} ver={} voices={} clips={} sr={} size={} index_len={}",
        &header[0..4],
        version,
        voices,
        clips,
        sample_rate,
        total_size,
        index_len
    ));
    Some(VoicePack {
        voice_index: voice_index(profile),
        total_size,
    })
}

fn decode_nibble(nibble: u8, predictor: &mut i32, index: &mut usize) -> i16 {
    let step = STEP_TABLE[*index];
    let mut diff = step >> 3;
    if nibble & 1 != 0 {
        diff += step >> 2;
    }
    if nibble & 2 != 0 {
        diff += step >> 1;
    }
    if nibble & 4 != 0 {
        diff += step;
    }
    if nibble & 8 != 0 {
        *predictor -= diff;
    } else {
        *predictor += diff;
    }
    *predictor = (*predictor).clamp(i16::MIN as i32, i16::MAX as i32);
    let next = *index as i32 + INDEX_TABLE[nibble as usize] as i32;
    *index = next.clamp(0, STEP_TABLE.len() as i32 - 1) as usize;
    *predictor as i16
}

struct ClipDecoder {
    clip: ClipId,
    offset: u32,
    payload_len: u32,
    read_pos: u32,
    encoded: [u8; ADPCM_READ_BYTES],
    encoded_len: usize,
    encoded_pos: usize,
    pending_nibble: Option<u8>,
    predictor: i32,
    index: usize,
    decoded: u32,
    total_samples: u32,
    fade_samples: u32,
}

impl ClipDecoder {
    fn new(pack: VoicePack, clip: ClipId) -> Result<Self, ()> {
        let clip_index = clip as u32;
        if clip_index >= CLIP_COUNT as u32 {
            uart_println(format_args!(
                "audio: clip id={} name={} invalid index voice={} size={}",
                clip_index,
                clip.name(),
                pack.voice_index,
                pack.total_size
            ));
            return Err(());
        }
        let entry_offset = VOICE_HEADER_LEN
            + (pack.voice_index as u32 * CLIP_COUNT as u32 + clip_index) * VOICE_ENTRY_LEN;
        let mut raw = [0u8; VOICE_ENTRY_LEN as usize];
        if let Err(error) = read_voice_range(entry_offset, &mut raw) {
            uart_println(format_args!(
                "audio: clip id={} name={} index read err={:?} entry_off={} voice={}",
                clip_index,
                clip.name(),
                error,
                entry_offset,
                pack.voice_index
            ));
            return Err(());
        }
        let offset = u32::from_le_bytes([raw[0], raw[1], raw[2], raw[3]]);
        let length = u32::from_le_bytes([raw[4], raw[5], raw[6], raw[7]]);
        let valid = length >= 4
            && offset
                .checked_add(length)
                .is_some_and(|end| end <= pack.total_size);
        if !valid {
            uart_println(format_args!(
                "audio: clip id={} name={} invalid range off={} len={} voice={} size={}",
                clip_index,
                clip.name(),
                offset,
                length,
                pack.voice_index,
                pack.total_size
            ));
            return Err(());
        }

        let mut adpcm_header = [0u8; 4];
        if let Err(error) = read_voice_range(offset, &mut adpcm_header) {
            uart_println(format_args!(
                "audio: clip id={} name={} header read err={:?} off={} len={}",
                clip_index,
                clip.name(),
                error,
                offset,
                length
            ));
            return Err(());
        }
        let predictor = i16::from_le_bytes([adpcm_header[0], adpcm_header[1]]) as i32;
        let index = adpcm_header[2] as usize;
        if index >= STEP_TABLE.len() {
            uart_println(format_args!(
                "audio: clip id={} name={} adpcm index={} off={} len={} first={:02X?}",
                clip_index,
                clip.name(),
                index,
                offset,
                length,
                adpcm_header
            ));
            return Err(());
        }
        let payload_len = length - 4;
        let total_samples = 1u32.saturating_add(payload_len.saturating_mul(2));
        Ok(Self {
            clip,
            offset,
            payload_len,
            read_pos: 0,
            encoded: [0u8; ADPCM_READ_BYTES],
            encoded_len: 0,
            encoded_pos: 0,
            pending_nibble: None,
            predictor,
            index,
            decoded: 0,
            total_samples,
            fade_samples: (CLIP_FADE_SAMPLES as u32).min(total_samples / 2),
        })
    }

    fn next_nibble(&mut self) -> Result<Option<u8>, ()> {
        if let Some(nibble) = self.pending_nibble.take() {
            return Ok(Some(nibble));
        }
        if self.encoded_pos >= self.encoded_len {
            if self.read_pos >= self.payload_len {
                return Ok(None);
            }
            let chunk = (self.payload_len - self.read_pos).min(ADPCM_READ_BYTES as u32) as usize;
            if let Err(error) =
                read_voice_range(self.offset + 4 + self.read_pos, &mut self.encoded[..chunk])
            {
                uart_println(format_args!(
                    "audio: clip id={} name={} payload read err={:?} pos={} off={} payload={}",
                    self.clip as u32,
                    self.clip.name(),
                    error,
                    self.read_pos,
                    self.offset,
                    self.payload_len
                ));
                return Err(());
            }
            self.encoded_len = chunk;
            self.encoded_pos = 0;
            self.read_pos += chunk as u32;
        }
        let byte = self.encoded[self.encoded_pos];
        self.encoded_pos += 1;
        self.pending_nibble = Some((byte >> 4) & 0x0F);
        Ok(Some(byte & 0x0F))
    }

    fn next_sample(&mut self) -> Result<Option<i16>, ()> {
        if self.decoded == 0 {
            self.decoded = 1;
            return Ok(Some(self.predictor as i16));
        }
        if self.decoded >= self.total_samples {
            return Ok(None);
        }
        let Some(nibble) = self.next_nibble()? else {
            return Ok(None);
        };
        self.decoded += 1;
        Ok(Some(decode_nibble(
            nibble,
            &mut self.predictor,
            &mut self.index,
        )))
    }

    fn edge_fade(&self) -> f32 {
        let fade = self.fade_samples;
        if fade == 0 {
            return 1.0;
        }
        let index = self.decoded.saturating_sub(1);
        if index < fade {
            index as f32 / fade as f32
        } else if index + fade >= self.total_samples {
            (self.total_samples - 1 - index) as f32 / fade as f32
        } else {
            1.0
        }
    }
}

struct SummaryStream {
    items: Vec<SpeechItem>,
    pack: VoicePack,
    next_item: usize,
    clip: Option<ClipDecoder>,
    pause_remaining: usize,
    gain: GainRamp,
    dc_x1: f32,
    dc_y1: f32,
}

impl SummaryStream {
    fn new(mut items: Vec<SpeechItem>, pack: VoicePack, gain: f32) -> Self {
        if !matches!(items.first(), Some(SpeechItem::PauseMs(_))) {
            items.insert(0, SpeechItem::PauseMs(SUMMARY_EDGE_SILENCE_MS));
        }
        if !matches!(items.last(), Some(SpeechItem::PauseMs(_))) {
            items.push(SpeechItem::PauseMs(SUMMARY_EDGE_SILENCE_MS));
        }
        Self {
            items,
            pack,
            next_item: 0,
            clip: None,
            pause_remaining: 0,
            gain: GainRamp::new(gain),
            dc_x1: 0.0,
            dc_y1: 0.0,
        }
    }

    fn reset_dc(&mut self) {
        self.dc_x1 = 0.0;
        self.dc_y1 = 0.0;
    }

    fn dc_block(&mut self, sample: i16) -> i16 {
        let x = sample as f32;
        let y = x - self.dc_x1 + DC_BLOCK_R * self.dc_y1;
        self.dc_x1 = x;
        self.dc_y1 = y;
        y.clamp(i16::MIN as f32, i16::MAX as f32) as i16
    }

    fn is_finished(&self) -> bool {
        self.next_item >= self.items.len() && self.clip.is_none() && self.pause_remaining == 0
    }

    fn fill(&mut self, chunk: &mut PcmChunk) -> Result<(), ()> {
        chunk.clear();
        while chunk.frames < CHUNK_FRAMES && !self.is_finished() {
            if self.pause_remaining > 0 {
                let count = self.pause_remaining.min(CHUNK_FRAMES - chunk.frames);
                chunk.push_silence(count);
                self.pause_remaining -= count;
                continue;
            }
            if self.clip.is_some() {
                let (sample, fade) = {
                    let clip = self.clip.as_mut().unwrap();
                    let sample = clip.next_sample()?;
                    (sample, clip.edge_fade())
                };
                match sample {
                    Some(value) => {
                        let filtered = self.dc_block(value);
                        let faded =
                            (filtered as f32 * fade).clamp(i16::MIN as f32, i16::MAX as f32) as i16;
                        chunk.push(faded, self.gain.next());
                    }
                    None => self.clip = None,
                }
                continue;
            }
            if self.next_item >= self.items.len() {
                break;
            }
            let item = self.items[self.next_item];
            self.next_item += 1;
            match item {
                SpeechItem::Clip(clip) => {
                    self.clip = Some(ClipDecoder::new(self.pack, clip)?);
                    self.reset_dc();
                }
                SpeechItem::PauseMs(ms) => {
                    self.pause_remaining = samples_for_ms(ms as u32);
                    self.reset_dc();
                }
            }
        }
        if self.is_finished() && chunk.frames > 0 {
            chunk.fade_out(EDGE_FADE_SAMPLES);
        }
        Ok(())
    }
}

async fn play_summary_stream(
    transfer: &mut AudioTransfer,
    items: Vec<SpeechItem>,
    pack: VoicePack,
    gain: f32,
) -> Result<PlayResult, ()> {
    let mut stream = SummaryStream::new(items, pack, gain);
    let mut chunk = PcmChunk::new();
    let mut last_output = 0i16;

    loop {
        if let Some(result) = take_play_result() {
            push_stop_fade(transfer, last_output).await?;
            return Ok(result);
        }

        if stream.fill(&mut chunk).is_err() {
            uart_println(format_args!("audio: summary decode error"));
            return Err(());
        }
        if chunk.frames == 0 {
            break;
        }
        last_output = chunk.last_sample();
        let bytes = chunk.frames * 4;
        if push_bytes(transfer, &chunk.bytes[..bytes]).await.is_err() {
            uart_println(format_args!("audio: summary push error"));
            return Err(());
        }
    }

    flush_silence(transfer).await?;
    Ok(PlayResult::Done)
}

async fn play_summary(
    transfer: &mut AudioTransfer,
    items: Vec<SpeechItem>,
    volume_pct: u8,
    cap_pct: u8,
) -> PlayResult {
    let config = config_snapshot();
    let Some(pack) = open_voice_pack(config.voice_profile) else {
        uart_println(format_args!(
            "audio: voice pack not found in flash, playing fallback chime"
        ));
        return play_chime(transfer, volume_pct, cap_pct).await;
    };
    let gain = gain_for(volume_pct, cap_pct);
    match play_summary_stream(transfer, items, pack, gain).await {
        Ok(result) => result,
        Err(()) => {
            uart_println(format_args!(
                "audio: voice pack invalid, playing fallback chime"
            ));
            let _ = flush_silence(transfer).await;
            play_chime(transfer, volume_pct, cap_pct).await
        }
    }
}

#[embassy_executor::task]
pub async fn audio_task(i2s: I2sTx<'static, Async>) -> ! {
    let first_command = AUDIO_CMD.wait().await;
    let ring_buffer = unsafe { &mut (*core::ptr::addr_of_mut!(RING_BUFFER)).0 };
    let mut transfer = match i2s.write_dma_circular_async(ring_buffer) {
        Ok(transfer) => transfer,
        Err(error) => {
            uart_println(format_args!("audio: circular dma init failed: {:?}", error));
            loop {
                let _ = AUDIO_CMD.wait().await;
            }
        }
    };

    let mut pending = Some(first_command);
    loop {
        while let Some(command) = pending.take() {
            let config = config_snapshot();
            let volume = config.volume_pct;
            let cap = config.speaker_max_gain_cap_pct;
            match command {
                AudioCommand::Stop => {}
                AudioCommand::TestChime => {
                    AUDIO_PLAYING.store(true, Ordering::Release);
                    uart_println(format_args!(
                        "audio: chime start (vol={} cap={})",
                        volume, cap
                    ));
                    let result = if volume > 0 {
                        play_chime(&mut transfer, volume, cap).await
                    } else {
                        PlayResult::Done
                    };
                    match result {
                        PlayResult::Done | PlayResult::Stop => {
                            AUDIO_PLAYING.store(false, Ordering::Release);
                            AUDIO_DONE_SEQ.fetch_add(1, Ordering::AcqRel);
                            uart_println(format_args!("audio: chime done"));
                        }
                        PlayResult::Chime => pending = Some(AudioCommand::TestChime),
                        PlayResult::Restart(items) => {
                            pending = Some(AudioCommand::PlaySummary(items))
                        }
                    }
                }
                AudioCommand::PlaySummary(items) => {
                    AUDIO_PLAYING.store(true, Ordering::Release);
                    uart_println(format_args!(
                        "audio: summary start voice={} items={} vol={} cap={} chunk={}",
                        voice_name(config.voice_profile),
                        items.len(),
                        volume,
                        cap,
                        CHUNK_BYTES
                    ));
                    let result = if volume > 0 {
                        play_summary(&mut transfer, items, volume, cap).await
                    } else {
                        PlayResult::Done
                    };
                    match result {
                        PlayResult::Done | PlayResult::Stop => {
                            AUDIO_PLAYING.store(false, Ordering::Release);
                            AUDIO_DONE_SEQ.fetch_add(1, Ordering::AcqRel);
                            uart_println(format_args!("audio: summary done"));
                        }
                        PlayResult::Chime => pending = Some(AudioCommand::TestChime),
                        PlayResult::Restart(items) => {
                            pending = Some(AudioCommand::PlaySummary(items))
                        }
                    }
                }
            }
        }

        match select(AUDIO_CMD.wait(), keep_silence(&mut transfer)).await {
            Either::First(command) => pending = Some(command),
            Either::Second(Ok(())) => {}
            Either::Second(Err(())) => {
                uart_println(format_args!("audio: circular dma underrun"));
                loop {
                    let _ = AUDIO_CMD.wait().await;
                }
            }
        }
    }
}

fn voice_name(profile: VoiceProfile) -> &'static str {
    match profile {
        VoiceProfile::Eugene | VoiceProfile::EugeneWarm => "eugene",
        VoiceProfile::Kseniya | VoiceProfile::XeniaSoft => "kseniya",
    }
}
