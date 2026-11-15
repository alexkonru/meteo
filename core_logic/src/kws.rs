// Streaming acoustic frontend and wake-word pipeline.
//
// The module is `no_std` friendly: it performs no heap allocation and relies on
// `libm` for the few transcendental functions it needs. The exact same source
// file is compiled into the ESP32-S3 firmware (via a build-script copy) and into
// the host-side `core_logic` crate, so it must not reference `std` or `alloc`.

pub const SAMPLE_RATE: usize = 16_000;
/// 30 ms analysis window.
pub const FRAME_LEN: usize = 480;
/// 20 ms hop (50 frames per second).
pub const FRAME_STEP: usize = 320;
pub const FFT_SIZE: usize = 512;
pub const NUM_MELS: usize = 40;
/// ~1.0 s sliding window that is expected to contain the wake word.
pub const WAKE_WINDOW_FRAMES: usize = 49;
/// ~2.2 s command window captured after activation.
pub const CMD_MAX_FRAMES: usize = 110;
/// 350 ms of silence after speech terminates the command early.
pub const CMD_SILENCE_FRAMES: usize = 18;

pub const MEL_LOW_HZ: f32 = 125.0;
pub const MEL_HIGH_HZ: f32 = 7_500.0;
pub const PREEMPHASIS: f32 = 0.97;

/// PCEN smoothing factor for the per-band background estimate.
pub const PCEN_SMOOTHING: f32 = 0.35;
/// PCEN log-compression gain.
pub const PCEN_ALPHA: f32 = 1.0;
/// Scale from the compressed value to the signed 8-bit feature range.
pub const PCEN_SCALE: f32 = 40.0;
/// Energy kept as a guard so a silent band does not produce a constant value.
pub const PCEN_EPSILON: f32 = 1.0e-12;

/// Model score above which the pipeline leaves `ListeningWakeWord`.
pub const WAKE_DECISION_THRESHOLD: f32 = 0.62;
/// Mel bands above ~3.5 kHz used for the `С-` fricative onset.
pub const FRICATIVE_BAND_START: usize = 24;
/// Voiced vowel bands (`-НО-`, `-И-`) used for syllable tracking.
pub const SYLLABLE_BAND_START: usize = 4;
pub const SYLLABLE_BAND_END: usize = 22;

/// A single analysed frame: quantised PCEN mel features plus raw energy for VAD.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct FeatureFrame {
    pub mel: [i8; NUM_MELS],
    pub energy: f32,
}

impl FeatureFrame {
    pub const fn silent() -> Self {
        Self {
            mel: [0; NUM_MELS],
            energy: 0.0,
        }
    }
}

/// Streaming feature extractor: pre-emphasis, Hann window, radix-2 FFT,
/// 40 triangular mel filters and scale-invariant PCEN quantisation.
pub struct FeatureExtractor {
    buffer: [f32; FRAME_LEN],
    filled: usize,
    previous_sample: f32,
    gain: f32,
    mel_bins: [f32; NUM_MELS + 2],
    pcen_state: [f32; NUM_MELS],
    pcen_initialized: bool,
}

impl FeatureExtractor {
    pub fn new(gain_db: f32) -> Self {
        let mut mel_bins = [0.0f32; NUM_MELS + 2];
        let mel_low = hz_to_mel(MEL_LOW_HZ);
        let mel_high = hz_to_mel(MEL_HIGH_HZ);
        let steps = (NUM_MELS + 1) as f32;
        for (index, slot) in mel_bins.iter_mut().enumerate() {
            let mel = mel_low + (mel_high - mel_low) * index as f32 / steps;
            let hz = mel_to_hz(mel);
            *slot = hz * FFT_SIZE as f32 / SAMPLE_RATE as f32;
        }
        Self {
            buffer: [0.0; FRAME_LEN],
            filled: 0,
            previous_sample: 0.0,
            gain: gain_from_db(gain_db),
            mel_bins,
            pcen_state: [0.0; NUM_MELS],
            pcen_initialized: false,
        }
    }

    pub fn reset(&mut self) {
        self.buffer = [0.0; FRAME_LEN];
        self.filled = 0;
        self.previous_sample = 0.0;
        self.pcen_state = [0.0; NUM_MELS];
        self.pcen_initialized = false;
    }

    pub fn set_gain_db(&mut self, gain_db: f32) {
        self.gain = gain_from_db(gain_db);
    }

    pub fn gain(&self) -> f32 {
        self.gain
    }

    /// Push interleaved-free mono `i16` samples and emit every completed frame.
    ///
    /// Returns the number of frames written to `out`. Callers should provide an
    /// output slice large enough for `(samples.len() + FRAME_STEP) / FRAME_STEP`
    /// frames; extra frames beyond `out.len()` are dropped.
    pub fn push_samples(&mut self, samples: &[i16], out: &mut [FeatureFrame]) -> usize {
        let mut written = 0usize;
        for &sample in samples {
            let x = (sample as f32 / 32_768.0) * self.gain;
            let y = x - PREEMPHASIS * self.previous_sample;
            self.previous_sample = x;

            if self.filled < FRAME_LEN {
                self.buffer[self.filled] = y;
                self.filled += 1;
            }
            if self.filled == FRAME_LEN {
                if written < out.len() {
                    out[written] = self.analyse();
                    written += 1;
                }
                let keep = FRAME_LEN - FRAME_STEP;
                self.buffer.copy_within(FRAME_STEP.., 0);
                self.filled = keep;
            }
        }
        written
    }

    fn analyse(&mut self) -> FeatureFrame {
        let mut energy = 0.0f32;
        for value in &self.buffer {
            energy += value * value;
        }
        energy /= FRAME_LEN as f32;

        let mut re = [0.0f32; FFT_SIZE];
        let mut im = [0.0f32; FFT_SIZE];
        let denominator = (FRAME_LEN - 1) as f32;
        for (index, slot) in re.iter_mut().take(FRAME_LEN).enumerate() {
            let angle = 2.0 * core::f32::consts::PI * index as f32 / denominator;
            let hann = 0.5 - 0.5 * libm::cosf(angle);
            *slot = self.buffer[index] * hann;
        }
        fft_radix2(&mut re, &mut im);

        let mut power = [0.0f32; FFT_SIZE / 2 + 1];
        for (bin, slot) in power.iter_mut().enumerate() {
            *slot = re[bin] * re[bin] + im[bin] * im[bin];
        }

        let mut mel = [0i8; NUM_MELS];
        for (band, slot) in mel.iter_mut().enumerate() {
            let left = self.mel_bins[band];
            let center = self.mel_bins[band + 1];
            let right = self.mel_bins[band + 2];
            let mut start = left as usize;
            if start < 1 {
                start = 1;
            }
            let mut end = right as usize + 1;
            if end > FFT_SIZE / 2 {
                end = FFT_SIZE / 2;
            }
            let mut band_energy = 0.0f32;
            for (bin, value) in power.iter().enumerate().take(end + 1).skip(start) {
                let position = bin as f32;
                let weight = if position <= center {
                    (position - left) / (center - left)
                } else {
                    (right - position) / (right - center)
                };
                if weight > 0.0 {
                    band_energy += value * weight;
                }
            }

            if !self.pcen_initialized {
                // Bootstrap from the first frame: starting at zero would turn
                // the first second into a huge transient and pollute the
                // wake-word buffer right after boot/reset.
                self.pcen_state[band] = band_energy;
                *slot = quantize(libm::logf(2.0));
                continue;
            }
            let previous = self.pcen_state[band];
            let background = (1.0 - PCEN_SMOOTHING) * previous + PCEN_SMOOTHING * band_energy;
            self.pcen_state[band] = background;

            let ratio = if background > PCEN_EPSILON {
                band_energy / background
            } else {
                0.0
            };
            let compressed = libm::logf(1.0 + PCEN_ALPHA * ratio);
            *slot = quantize(compressed);
        }
        self.pcen_initialized = true;

        FeatureFrame { mel, energy }
    }
}

fn gain_from_db(gain_db: f32) -> f32 {
    if !(-0.01..=0.01).contains(&gain_db) {
        libm::powf(10.0, gain_db / 20.0)
    } else {
        1.0
    }
}

fn quantize(compressed: f32) -> i8 {
    let scaled = compressed * PCEN_SCALE;
    if scaled > 127.0 {
        127
    } else if scaled < -128.0 {
        -128
    } else {
        scaled as i8
    }
}

fn hz_to_mel(hz: f32) -> f32 {
    2_595.0 * libm::log10f(1.0 + hz / 700.0)
}

fn mel_to_hz(mel: f32) -> f32 {
    700.0 * (libm::powf(10.0, mel / 2_595.0) - 1.0)
}

/// In-place iterative radix-2 Cooley-Tukey FFT.
fn fft_radix2(re: &mut [f32; FFT_SIZE], im: &mut [f32; FFT_SIZE]) {
    let mut j = 0usize;
    for i in 1..FFT_SIZE {
        let mut bit = FFT_SIZE >> 1;
        while j & bit != 0 {
            j ^= bit;
            bit >>= 1;
        }
        j ^= bit;
        if i < j {
            re.swap(i, j);
            im.swap(i, j);
        }
    }

    let mut length = 2usize;
    while length <= FFT_SIZE {
        let angle = -2.0 * core::f32::consts::PI / length as f32;
        let step_re = libm::cosf(angle);
        let step_im = libm::sinf(angle);
        let half = length / 2;
        let mut block = 0usize;
        while block < FFT_SIZE {
            let mut w_re = 1.0f32;
            let mut w_im = 0.0f32;
            for offset in 0..half {
                let even = block + offset;
                let odd = even + half;
                let v_re = re[odd] * w_re - im[odd] * w_im;
                let v_im = re[odd] * w_im + im[odd] * w_re;
                re[odd] = re[even] - v_re;
                im[odd] = im[even] - v_im;
                re[even] += v_re;
                im[even] += v_im;
                let next_re = w_re * step_re - w_im * step_im;
                w_im = w_re * step_im + w_im * step_re;
                w_re = next_re;
            }
            block += length;
        }
        length <<= 1;
    }
}

/// Ring buffer of the last `WAKE_WINDOW_FRAMES` mel frames.
pub struct WakeBuffer {
    frames: [[i8; NUM_MELS]; WAKE_WINDOW_FRAMES],
    len: usize,
}

impl Default for WakeBuffer {
    fn default() -> Self {
        Self::new()
    }
}

impl WakeBuffer {
    pub const fn new() -> Self {
        Self {
            frames: [[0; NUM_MELS]; WAKE_WINDOW_FRAMES],
            len: 0,
        }
    }

    pub fn clear(&mut self) {
        self.len = 0;
    }

    pub fn is_full(&self) -> bool {
        self.len >= WAKE_WINDOW_FRAMES
    }

    pub fn push(&mut self, frame: &[i8; NUM_MELS]) {
        if self.len < WAKE_WINDOW_FRAMES {
            self.frames[self.len] = *frame;
            self.len += 1;
        } else {
            self.frames.copy_within(1.., 0);
            self.frames[WAKE_WINDOW_FRAMES - 1] = *frame;
        }
    }

    pub fn frames(&self) -> &[[i8; NUM_MELS]; WAKE_WINDOW_FRAMES] {
        &self.frames
    }
}

/// Interface for the future quantised TC-ResNet8 wake-word model.
pub trait WakeModelTrait {
    fn score(&self, features: &[[i8; NUM_MELS]; WAKE_WINDOW_FRAMES]) -> f32;
}

/// Lightweight phonetic detector for «си-но́п-тик».
///
/// The word is modelled as a high-frequency fricative `С-` followed by three
/// voiced bursts (`-И-`, `-О́-`, `-И-`) separated by short closures. A bank of
/// triangular templates is correlated with the smoothed low-band envelope; the
/// best match is combined with the prominence of the fricative onset. The score
/// is scale-invariant because it operates on PCEN-normalised mel features.
#[derive(Clone, Copy, Debug, Default)]
pub struct SyllabicWakeModel;

impl WakeModelTrait for SyllabicWakeModel {
    fn score(&self, features: &[[i8; NUM_MELS]; WAKE_WINDOW_FRAMES]) -> f32 {
        let mut low_raw = [0.0f32; WAKE_WINDOW_FRAMES];
        let mut high_raw = [0.0f32; WAKE_WINDOW_FRAMES];
        for frame in 0..WAKE_WINDOW_FRAMES {
            low_raw[frame] = band_mean(features, frame, SYLLABLE_BAND_START, SYLLABLE_BAND_END);
            high_raw[frame] = band_mean(features, frame, FRICATIVE_BAND_START, NUM_MELS);
        }

        // 3-tap smoothing suppresses single-frame noise spikes.
        let mut low = [0.0f32; WAKE_WINDOW_FRAMES];
        let mut high = [0.0f32; WAKE_WINDOW_FRAMES];
        for frame in 0..WAKE_WINDOW_FRAMES {
            let previous = frame.saturating_sub(1);
            let next = if frame + 1 < WAKE_WINDOW_FRAMES {
                frame + 1
            } else {
                frame
            };
            low[frame] = (low_raw[previous] + low_raw[frame] + low_raw[next]) / 3.0;
            high[frame] = (high_raw[previous] + high_raw[frame] + high_raw[next]) / 3.0;
        }

        let mut low_sum = 0.0f32;
        let mut high_sum = 0.0f32;
        let mut low_min = low[0];
        let mut low_max = low[0];
        for frame in 0..WAKE_WINDOW_FRAMES {
            low_sum += low[frame];
            high_sum += high[frame];
            low_min = low_min.min(low[frame]);
            low_max = low_max.max(low[frame]);
        }
        let low_mean = low_sum / WAKE_WINDOW_FRAMES as f32;
        let high_mean = high_sum / WAKE_WINDOW_FRAMES as f32;
        let contrast = low_max - low_min;
        if contrast < 18.0 {
            return 0.0;
        }

        let mut centered = [0.0f32; WAKE_WINDOW_FRAMES];
        for frame in 0..WAKE_WINDOW_FRAMES {
            centered[frame] = low[frame] - low_mean;
        }

        let mut best_score = 0.0f32;
        // «си-ноп-тик» длится 450–850 мс, т.е. 22–42 кадра при шаге 20 мс.
        for length in 22..=42usize {
            let denominator = (length - 1) as f32;
            let mut template = [0.0f32; 42];
            let mut template_mean = 0.0f32;
            for (offset, slot) in template.iter_mut().take(length).enumerate() {
                let x = offset as f32 / denominator;
                *slot =
                    hump(x, 0.18, 0.12) + 0.95 * hump(x, 0.50, 0.16) + 0.85 * hump(x, 0.82, 0.12);
                template_mean += *slot;
            }
            template_mean /= length as f32;
            let mut template_norm = 0.0f32;
            for slot in template.iter_mut().take(length) {
                *slot -= template_mean;
                template_norm += *slot * *slot;
            }
            let template_norm = libm::sqrtf(template_norm);
            if template_norm <= 1.0e-6 {
                continue;
            }

            for start in 0..=(WAKE_WINDOW_FRAMES - length) {
                // Fricative `С-` must precede the first voiced burst.
                let onset_from = start.saturating_sub(3);
                let onset_to = (start + 10).min(WAKE_WINDOW_FRAMES);
                let mut high_peak = f32::NEG_INFINITY;
                let mut high_at = onset_from;
                for (offset, value) in high[onset_from..onset_to].iter().enumerate() {
                    if *value > high_peak {
                        high_peak = *value;
                        high_at = onset_from + offset;
                    }
                }
                let onset_prominence = high_peak - high_mean;
                if onset_prominence < 2.0 || high_peak - low[high_at] < 1.0 {
                    continue;
                }

                let mut segment_mean = 0.0f32;
                for offset in 0..length {
                    segment_mean += centered[start + offset];
                }
                segment_mean /= length as f32;

                let mut dot = 0.0f32;
                let mut segment_norm = 0.0f32;
                let mut segment_low_sum = 0.0f32;
                for offset in 0..length {
                    segment_low_sum += low[start + offset];
                    let value = centered[start + offset] - segment_mean;
                    dot += value * template[offset];
                    segment_norm += value * value;
                }
                segment_norm = libm::sqrtf(segment_norm);
                if segment_norm <= 1.0e-6 {
                    continue;
                }
                let correlation = dot / (segment_norm * template_norm);
                if correlation <= 0.0 {
                    continue;
                }

                // The wake word is normally surrounded by silence. Reject a
                // matching three-syllable fragment buried in continuous speech.
                if length < WAKE_WINDOW_FRAMES {
                    let outside_count = (WAKE_WINDOW_FRAMES - length) as f32;
                    let outside_mean = (low_sum - segment_low_sum) / outside_count;
                    if outside_mean > low_min + 0.45 * contrast {
                        continue;
                    }
                }

                let onset_score = ((onset_prominence - 2.0) / 10.0).clamp(0.0, 1.0);
                let score = 0.68 * correlation.min(1.0) + 0.32 * onset_score;
                if score > best_score {
                    best_score = score;
                }
            }
        }

        if best_score < 0.35 {
            return 0.0;
        }
        best_score
    }
}

fn band_mean(
    features: &[[i8; NUM_MELS]; WAKE_WINDOW_FRAMES],
    frame: usize,
    start: usize,
    end: usize,
) -> f32 {
    let mut sum = 0.0f32;
    let mut count = 0usize;
    for value in &features[frame][start..end] {
        sum += *value as f32 + 128.0;
        count += 1;
    }
    if count == 0 {
        return 0.0;
    }
    sum / count as f32
}

/// Triangular bump used to build the syllable template.
fn hump(x: f32, center: f32, half_width: f32) -> f32 {
    let distance = libm::fabsf(x - center);
    if distance >= half_width {
        0.0
    } else {
        1.0 - distance / half_width
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum VoicePipelineState {
    ListeningWakeWord,
    CapturingCommand,
    CommandReady,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct PipelineEvents {
    pub wake_word: bool,
    pub command_ready: bool,
}

/// End-to-end streaming pipeline: wake-word listening, command capture and VAD.
pub struct VoicePipeline<M: WakeModelTrait = SyllabicWakeModel> {
    extractor: FeatureExtractor,
    model: M,
    state: VoicePipelineState,
    wake_buffer: WakeBuffer,
    command: [[i8; NUM_MELS]; CMD_MAX_FRAMES],
    command_len: usize,
    speech_started: bool,
    silence_frames: usize,
    energy_floor: f32,
    last_score: f32,
    speech_active: bool,
    scratch: [FeatureFrame; 8],
}

impl VoicePipeline<SyllabicWakeModel> {
    pub fn new(gain_db: f32) -> Self {
        Self::with_model(gain_db, SyllabicWakeModel)
    }
}

impl<M: WakeModelTrait> VoicePipeline<M> {
    pub fn with_model(gain_db: f32, model: M) -> Self {
        Self {
            extractor: FeatureExtractor::new(gain_db),
            model,
            state: VoicePipelineState::ListeningWakeWord,
            wake_buffer: WakeBuffer::new(),
            command: [[0; NUM_MELS]; CMD_MAX_FRAMES],
            command_len: 0,
            speech_started: false,
            silence_frames: 0,
            energy_floor: 1.0e-5,
            last_score: 0.0,
            speech_active: false,
            scratch: [FeatureFrame::silent(); 8],
        }
    }

    pub fn state(&self) -> VoicePipelineState {
        self.state
    }

    /// Last wake-model score (useful for diagnostics and threshold tuning).
    pub fn last_score(&self) -> f32 {
        self.last_score
    }

    /// Whether the current frame is above the adaptive VAD threshold.
    pub fn vad_active(&self) -> bool {
        self.speech_active
    }

    pub fn extractor_mut(&mut self) -> &mut FeatureExtractor {
        &mut self.extractor
    }

    /// Feed mono `i16` samples and return the events produced by this block.
    pub fn process(&mut self, samples: &[i16]) -> PipelineEvents {
        let mut events = PipelineEvents::default();
        let chunk = FRAME_STEP * 4;
        for block in samples.chunks(chunk) {
            let count = self.extractor.push_samples(block, &mut self.scratch);
            let frames = self.scratch;
            for frame in &frames[..count] {
                self.consume(frame, &mut events);
            }
        }
        events
    }

    /// External microphone-button trigger.
    pub fn force_activate(&mut self) -> PipelineEvents {
        if self.state != VoicePipelineState::ListeningWakeWord {
            return PipelineEvents::default();
        }
        self.begin_capture();
        PipelineEvents {
            wake_word: true,
            command_ready: false,
        }
    }

    /// Number of frames captured for the pending command.
    pub fn command_len(&self) -> usize {
        self.command_len
    }

    pub fn command_frames(&self) -> &[[i8; NUM_MELS]] {
        &self.command[..self.command_len]
    }

    /// Drop the captured command and return to wake-word listening.
    pub fn reset_to_listening(&mut self) {
        self.state = VoicePipelineState::ListeningWakeWord;
        self.wake_buffer.clear();
        self.command_len = 0;
        self.speech_started = false;
        self.silence_frames = 0;
    }

    fn begin_capture(&mut self) {
        self.state = VoicePipelineState::CapturingCommand;
        self.command_len = 0;
        self.speech_started = false;
        self.silence_frames = 0;
        self.wake_buffer.clear();
    }

    fn consume(&mut self, frame: &FeatureFrame, events: &mut PipelineEvents) {
        let threshold = self.energy_floor * 4.0 + 1.0e-4;
        let speech = frame.energy > threshold;
        self.speech_active = speech;
        if !speech {
            self.energy_floor = 0.95 * self.energy_floor + 0.05 * frame.energy;
        }

        match self.state {
            VoicePipelineState::ListeningWakeWord => {
                self.wake_buffer.push(&frame.mel);
                if self.wake_buffer.is_full() {
                    let score = self.model.score(self.wake_buffer.frames());
                    self.last_score = score;
                    if score >= WAKE_DECISION_THRESHOLD {
                        self.begin_capture();
                        events.wake_word = true;
                    }
                }
            }
            VoicePipelineState::CapturingCommand => {
                if self.command_len < CMD_MAX_FRAMES {
                    self.command[self.command_len] = frame.mel;
                    self.command_len += 1;
                }
                if speech {
                    self.speech_started = true;
                    self.silence_frames = 0;
                } else if self.speech_started {
                    self.silence_frames += 1;
                }

                if self.command_len >= CMD_MAX_FRAMES
                    || (self.speech_started && self.silence_frames >= CMD_SILENCE_FRAMES)
                {
                    self.state = VoicePipelineState::CommandReady;
                    events.command_ready = true;
                }
            }
            VoicePipelineState::CommandReady => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct AlwaysWake;

    impl WakeModelTrait for AlwaysWake {
        fn score(&self, _features: &[[i8; NUM_MELS]; WAKE_WINDOW_FRAMES]) -> f32 {
            1.0
        }
    }

    fn fill_tone(samples: &mut [i16], frequency: f32, amplitude: f32) {
        for (index, sample) in samples.iter_mut().enumerate() {
            let value = libm::sinf(
                2.0 * core::f32::consts::PI * frequency * index as f32 / SAMPLE_RATE as f32,
            );
            *sample = (value * amplitude) as i16;
        }
    }

    #[test]
    fn speech_constants_match_specification() {
        assert_eq!(SAMPLE_RATE, 16_000);
        assert_eq!(FRAME_LEN, 480);
        assert_eq!(FRAME_STEP, 320);
        assert_eq!(FFT_SIZE, 512);
        assert_eq!(NUM_MELS, 40);
        assert_eq!(WAKE_WINDOW_FRAMES, 49);
        assert_eq!(CMD_MAX_FRAMES, 110);
        assert_eq!(CMD_SILENCE_FRAMES, 18);
    }

    #[test]
    fn mel_filterbank_is_monotonic_and_bounded() {
        let extractor = FeatureExtractor::new(0.0);
        assert!(extractor.mel_bins[0] < extractor.mel_bins[1]);
        assert!(extractor.mel_bins[NUM_MELS] > extractor.mel_bins[NUM_MELS - 1]);
        assert!(extractor.mel_bins[0] >= 1.0);
        assert!(extractor.mel_bins[NUM_MELS + 1] <= (FFT_SIZE / 2) as f32);
    }

    #[test]
    fn frame_emits_forty_mel_bins() {
        let mut samples = [0i16; FRAME_LEN];
        fill_tone(&mut samples, 1_000.0, 8_000.0);
        let mut extractor = FeatureExtractor::new(0.0);
        let mut out = [FeatureFrame::silent(); 4];
        let count = extractor.push_samples(&samples, &mut out);
        assert_eq!(count, 1);
        assert_eq!(out[0].mel.len(), NUM_MELS);
        assert!(out[0].energy > 0.0);
        assert!(out[0].mel.iter().any(|value| *value != 0));
    }

    #[test]
    fn pcen_is_invariant_to_signal_scale() {
        // The same input samples are fed at 0 dB and +6 dB (2x) microphone gain.
        // Linear gain scales every mel energy (and its background estimate) by
        // the same factor, so the normalised PCEN output must not change.
        let mut samples = [0i16; 16_000];
        fill_tone(&mut samples, 1_200.0, 3_000.0);

        let mut quiet_extractor = FeatureExtractor::new(0.0);
        let mut loud_extractor = FeatureExtractor::new(6.0206);
        let mut quiet_frames = [FeatureFrame::silent(); 64];
        let mut loud_frames = [FeatureFrame::silent(); 64];
        let quiet_count = quiet_extractor.push_samples(&samples, &mut quiet_frames);
        let loud_count = loud_extractor.push_samples(&samples, &mut loud_frames);
        assert_eq!(quiet_count, loud_count);
        assert!(quiet_count > 40);

        let mut total_difference = 0i32;
        let mut compared = 0i32;
        for index in 10..quiet_count {
            for band in 0..NUM_MELS {
                let difference =
                    quiet_frames[index].mel[band] as i32 - loud_frames[index].mel[band] as i32;
                total_difference += if difference < 0 {
                    -difference
                } else {
                    difference
                };
                compared += 1;
            }
        }
        let mean_difference = total_difference as f32 / compared as f32;
        assert!(
            mean_difference <= 0.5,
            "PCEN should not depend on amplitude, mean abs difference {mean_difference}"
        );
    }

    #[test]
    fn syllabic_model_reacts_to_three_syllable_pattern() {
        let mut features = [[0i8; NUM_MELS]; WAKE_WINDOW_FRAMES];
        for value in &mut features[1][FRICATIVE_BAND_START..] {
            *value = 40;
        }
        for frame in [8usize, 20, 32] {
            for offset in 0..4 {
                for value in &mut features[frame + offset][SYLLABLE_BAND_START..SYLLABLE_BAND_END] {
                    *value = 35;
                }
            }
        }
        assert!(SyllabicWakeModel.score(&features) >= WAKE_DECISION_THRESHOLD);

        let silence = [[0i8; NUM_MELS]; WAKE_WINDOW_FRAMES];
        assert!(SyllabicWakeModel.score(&silence) < WAKE_DECISION_THRESHOLD);

        // Uniform low-level noise must not look like a three-syllable word.
        let mut noise = [[0i8; NUM_MELS]; WAKE_WINDOW_FRAMES];
        let mut state = 0x1234_5678u32;
        for frame in &mut noise {
            for value in frame {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *value = ((state >> 24) % 13) as i8 - 6;
            }
        }
        assert!(SyllabicWakeModel.score(&noise) < WAKE_DECISION_THRESHOLD);
    }

    #[test]
    fn pipeline_walks_through_states_and_vad_finishes_capture() {
        let mut pipeline = VoicePipeline::with_model(0.0, AlwaysWake);
        assert_eq!(pipeline.state(), VoicePipelineState::ListeningWakeWord);

        // ~1.1 s of tone fills the 49-frame wake window.
        let mut wake = [0i16; 17_000];
        fill_tone(&mut wake, 700.0, 8_000.0);
        let events = pipeline.process(&wake);
        assert!(events.wake_word);
        assert_eq!(pipeline.state(), VoicePipelineState::CapturingCommand);

        // Continue speaking for ~100 ms, then stay silent long enough for VAD.
        let mut speech = [0i16; 1_600];
        fill_tone(&mut speech, 700.0, 8_000.0);
        let events = pipeline.process(&speech);
        assert!(!events.command_ready);

        let silence = [0i16; 8_000];
        let mut ready = false;
        for _ in 0..4 {
            let events = pipeline.process(&silence);
            if events.command_ready {
                ready = true;
                break;
            }
        }
        assert!(ready, "VAD should end the command after ~350 ms of silence");
        assert_eq!(pipeline.state(), VoicePipelineState::CommandReady);
        assert!(pipeline.command_len() > 0);
        assert!(pipeline.command_len() <= CMD_MAX_FRAMES);

        pipeline.reset_to_listening();
        assert_eq!(pipeline.state(), VoicePipelineState::ListeningWakeWord);
        assert_eq!(pipeline.command_len(), 0);
    }

    #[test]
    fn force_activate_enters_capture_and_ignores_repeat() {
        let mut pipeline = VoicePipeline::with_model(0.0, AlwaysWake);
        let events = pipeline.force_activate();
        assert!(events.wake_word);
        assert_eq!(pipeline.state(), VoicePipelineState::CapturingCommand);
        assert!(!pipeline.force_activate().wake_word);
    }
}
