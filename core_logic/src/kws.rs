// Streaming acoustic frontend and wake-word pipeline.
//
// The module is `no_std` friendly: it performs no heap allocation and relies on
// `libm` for the few transcendental functions it needs. The exact same source
// file is compiled into the ESP32-S3 firmware (via a build-script copy) and into
// the host-side `core_logic` crate, so it must not reference `std` or `alloc`.

#[path = "kws_weights.rs"]
mod kws_weights;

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

/// Raw model score above which the pipeline may leave `ListeningWakeWord`.
pub const WAKE_DECISION_THRESHOLD: f32 = 0.62;
/// Secondary raw threshold: two of the last three checks must exceed it.
pub const WAKE_MEDIUM_THRESHOLD: f32 = 0.45;
/// Alternative trigger: mean of the last two raw scores.
pub const WAKE_AVERAGE_THRESHOLD: f32 = 0.55;
/// Minimum softmax confidence for a captured command.
pub const COMMAND_DECISION_THRESHOLD: f32 = 0.75;
/// Minimum gap between the best and second-best command class.
pub const COMMAND_MARGIN_THRESHOLD: f32 = 0.30;
/// Minimum number of speech frames in a command window (12 = 240 ms).
pub const CMD_MIN_SPEECH_FRAMES: usize = 12;
/// Minimum captured window length before classification (20 = 400 ms).
pub const CMD_MIN_WINDOW_FRAMES: usize = 20;
/// Frames skipped after activation so the acknowledgement does not become
/// part of the command (30 frames = 600 ms).
pub const CMD_WAKE_ACK_DELAY_FRAMES: usize = 30;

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
    hann: [f32; FRAME_LEN],
    twiddle_re: [f32; FFT_SIZE / 2],
    twiddle_im: [f32; FFT_SIZE / 2],
}

#[allow(dead_code)]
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
        let mut hann = [0.0f32; FRAME_LEN];
        let denominator = (FRAME_LEN - 1) as f32;
        for (index, slot) in hann.iter_mut().enumerate() {
            let angle = 2.0 * core::f32::consts::PI * index as f32 / denominator;
            *slot = 0.5 - 0.5 * libm::cosf(angle);
        }
        let mut twiddle_re = [0.0f32; FFT_SIZE / 2];
        let mut twiddle_im = [0.0f32; FFT_SIZE / 2];
        for (index, (re, im)) in twiddle_re.iter_mut().zip(twiddle_im.iter_mut()).enumerate() {
            let angle = -2.0 * core::f32::consts::PI * index as f32 / FFT_SIZE as f32;
            *re = libm::cosf(angle);
            *im = libm::sinf(angle);
        }
        Self {
            buffer: [0.0; FRAME_LEN],
            filled: 0,
            previous_sample: 0.0,
            gain: gain_from_db(gain_db),
            mel_bins,
            pcen_state: [0.0; NUM_MELS],
            pcen_initialized: false,
            hann,
            twiddle_re,
            twiddle_im,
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
        for (index, slot) in re.iter_mut().take(FRAME_LEN).enumerate() {
            *slot = self.buffer[index] * self.hann[index];
        }
        fft_radix2(&mut re, &mut im, &self.twiddle_re, &self.twiddle_im);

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
fn fft_radix2(
    re: &mut [f32; FFT_SIZE],
    im: &mut [f32; FFT_SIZE],
    twiddle_re: &[f32; FFT_SIZE / 2],
    twiddle_im: &[f32; FFT_SIZE / 2],
) {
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
        let half = length / 2;
        let table_stride = FFT_SIZE / length;
        let mut block = 0usize;
        while block < FFT_SIZE {
            for offset in 0..half {
                let even = block + offset;
                let odd = even + half;
                let table = offset * table_stride;
                let w_re = twiddle_re[table];
                let w_im = twiddle_im[table];
                let v_re = re[odd] * w_re - im[odd] * w_im;
                let v_im = re[odd] * w_im + im[odd] * w_re;
                re[odd] = re[even] - v_re;
                im[odd] = im[even] - v_im;
                re[even] += v_re;
                im[even] += v_im;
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

/// Interface for the quantised wake-word model.
pub trait WakeModelTrait {
    /// Posterior probability that the sliding window contains the wake word.
    fn score(
        &mut self,
        features: &[[i8; NUM_MELS]; WAKE_WINDOW_FRAMES],
        scratch: &mut NetScratch,
    ) -> f32;

    /// Raw (pre-smoothing) posterior from the most recent evaluation.
    fn raw_score(&self) -> f32 {
        0.0
    }

    /// Clears temporal smoothing state when the pipeline returns to listening.
    fn reset(&mut self) {}
}

const MAX_ACTIVATIONS: usize = CMD_MAX_FRAMES * 28;

/// Reusable int8 activation buffers shared by every network evaluation.
pub struct NetScratch {
    first: [i8; MAX_ACTIVATIONS],
    second: [i8; MAX_ACTIVATIONS],
}

impl NetScratch {
    const fn new() -> Self {
        Self {
            first: [0; MAX_ACTIVATIONS],
            second: [0; MAX_ACTIVATIONS],
        }
    }
}

impl Default for NetScratch {
    fn default() -> Self {
        Self::new()
    }
}

struct NetSpec {
    channels: [usize; 5],
    kernels: [usize; 4],
    strides: [usize; 4],
    weights: [&'static [i8]; 4],
    biases: [&'static [i32]; 4],
    in_scales: [f32; 4],
    w_scales: [f32; 4],
    out_scales: [f32; 4],
}

fn wake_spec() -> NetSpec {
    NetSpec {
        channels: kws_weights::WAKE_CHANNELS,
        kernels: kws_weights::WAKE_KERNELS,
        strides: kws_weights::WAKE_STRIDES,
        weights: kws_weights::WAKE_WEIGHTS,
        biases: kws_weights::WAKE_BIASES,
        in_scales: kws_weights::WAKE_IN_SCALES,
        w_scales: kws_weights::WAKE_W_SCALES,
        out_scales: kws_weights::WAKE_OUT_SCALES,
    }
}

fn command_spec() -> NetSpec {
    NetSpec {
        channels: kws_weights::COMMAND_CHANNELS,
        kernels: kws_weights::COMMAND_KERNELS,
        strides: kws_weights::COMMAND_STRIDES,
        weights: kws_weights::COMMAND_WEIGHTS,
        biases: kws_weights::COMMAND_BIASES,
        in_scales: kws_weights::COMMAND_IN_SCALES,
        w_scales: kws_weights::COMMAND_W_SCALES,
        out_scales: kws_weights::COMMAND_OUT_SCALES,
    }
}

fn conv_out_len(input_len: usize, kernel: usize, stride: usize) -> usize {
    let padding = kernel / 2;
    (input_len + 2 * padding - kernel) / stride + 1
}

#[allow(clippy::too_many_arguments)]
fn conv1d_relu(
    input: &[i8],
    in_channels: usize,
    in_len: usize,
    weights: &[i8],
    biases: &[i32],
    out_channels: usize,
    kernel: usize,
    stride: usize,
    in_scale: f32,
    weight_scale: f32,
    out_scale: f32,
    out: &mut [i8],
) -> usize {
    let out_len = conv_out_len(in_len, kernel, stride);
    debug_assert!(out.len() >= out_len * out_channels);
    let padding = kernel / 2;
    let requantize = in_scale * weight_scale / out_scale;
    for time in 0..out_len {
        let base = time * stride;
        let tap_start = padding.saturating_sub(base);
        let tap_end = (in_len + padding).saturating_sub(base).min(kernel);
        for channel in 0..out_channels {
            let mut accumulator = biases[channel];
            if tap_start < tap_end {
                for input_channel in 0..in_channels {
                    let weight_base = (channel * in_channels + input_channel) * kernel;
                    for tap in tap_start..tap_end {
                        let source = base + tap - padding;
                        accumulator += input[source * in_channels + input_channel] as i32
                            * weights[weight_base + tap] as i32;
                    }
                }
            }
            let scaled = accumulator as f32 * requantize;
            out[time * out_channels + channel] = if scaled >= 127.0 {
                127
            } else if scaled <= 0.0 {
                0
            } else {
                (scaled + 0.5) as i8
            };
        }
    }
    out_len
}

/// Runs the four quantised convolutions and average+max global pooling.
///
/// Returns the `2 * channels` pooled feature vector in `pooled`, dequantised to
/// the last layer's real-valued scale.
fn forward(
    spec: &NetSpec,
    input: &[i8],
    in_len: usize,
    pooled: &mut [f32; 128],
    scratch: &mut NetScratch,
) -> usize {
    let NetScratch { first, second } = scratch;

    let len0 = conv1d_relu(
        input,
        spec.channels[0],
        in_len,
        spec.weights[0],
        spec.biases[0],
        spec.channels[1],
        spec.kernels[0],
        spec.strides[0],
        spec.in_scales[0],
        spec.w_scales[0],
        spec.out_scales[0],
        first,
    );
    let len1 = conv1d_relu(
        first,
        spec.channels[1],
        len0,
        spec.weights[1],
        spec.biases[1],
        spec.channels[2],
        spec.kernels[1],
        spec.strides[1],
        spec.out_scales[0],
        spec.w_scales[1],
        spec.out_scales[1],
        second,
    );
    let len2 = conv1d_relu(
        second,
        spec.channels[2],
        len1,
        spec.weights[2],
        spec.biases[2],
        spec.channels[3],
        spec.kernels[2],
        spec.strides[2],
        spec.out_scales[1],
        spec.w_scales[2],
        spec.out_scales[2],
        first,
    );
    let len3 = conv1d_relu(
        first,
        spec.channels[3],
        len2,
        spec.weights[3],
        spec.biases[3],
        spec.channels[4],
        spec.kernels[3],
        spec.strides[3],
        spec.out_scales[2],
        spec.w_scales[3],
        spec.out_scales[3],
        second,
    );

    let channels = spec.channels[4];
    let scale = spec.out_scales[3];
    for channel in 0..channels {
        let mut sum = 0.0f32;
        let mut peak = 0.0f32;
        for time in 0..len3 {
            let value = second[time * channels + channel] as f32;
            sum += value;
            peak = peak.max(value);
        }
        pooled[channel] = sum / len3 as f32 * scale;
        pooled[channels + channel] = peak * scale;
    }
    len3
}

/// TC-ResNet-style int8 wake-word model with three-window posterior smoothing.
#[derive(Clone, Copy, Debug, Default)]
pub struct WakeNetModel {
    history: [f32; 3],
    history_len: usize,
    last_raw: f32,
}

impl WakeNetModel {
    pub fn probability(
        features: &[[i8; NUM_MELS]; WAKE_WINDOW_FRAMES],
        scratch: &mut NetScratch,
    ) -> f32 {
        let mut flat = [0i8; WAKE_WINDOW_FRAMES * NUM_MELS];
        for (frame, values) in features.iter().enumerate() {
            flat[frame * NUM_MELS..(frame + 1) * NUM_MELS].copy_from_slice(values);
        }
        let mut pooled = [0.0f32; 128];
        forward(
            &wake_spec(),
            &flat,
            WAKE_WINDOW_FRAMES,
            &mut pooled,
            scratch,
        );
        let feature_len = kws_weights::WAKE_CHANNELS[4] * 2;
        let mut logits = [0.0f32; 2];
        for (class, logit) in logits.iter_mut().enumerate() {
            let mut value = kws_weights::WAKE_FC_BIAS[class];
            for (channel, feature) in pooled.iter().take(feature_len).enumerate() {
                value += feature * kws_weights::WAKE_FC_WEIGHTS[class * feature_len + channel];
            }
            *logit = value;
        }
        let difference = logits[1] - logits[0];
        1.0 / (1.0 + libm::expf(-difference))
    }
}

impl WakeModelTrait for WakeNetModel {
    fn score(
        &mut self,
        features: &[[i8; NUM_MELS]; WAKE_WINDOW_FRAMES],
        scratch: &mut NetScratch,
    ) -> f32 {
        let probability = Self::probability(features, scratch);
        self.last_raw = probability;
        if self.history_len < self.history.len() {
            self.history[self.history_len] = probability;
            self.history_len += 1;
        } else {
            self.history.copy_within(1.., 0);
            self.history[self.history.len() - 1] = probability;
        }
        let mut sum = 0.0f32;
        for value in self.history.iter().take(self.history_len) {
            sum += *value;
        }
        sum / self.history_len as f32
    }

    fn raw_score(&self) -> f32 {
        self.last_raw
    }

    fn reset(&mut self) {
        self.history = [0.0; 3];
        self.history_len = 0;
        self.last_raw = 0.0;
    }
}

/// Why a captured command window was accepted or rejected.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CommandVerdict {
    Accepted,
    LowConf,
    LowMargin,
    Unknown,
    TooShort,
    NoSpeech,
}

impl CommandVerdict {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Accepted => "accepted",
            Self::LowConf => "low_conf",
            Self::LowMargin => "low_margin",
            Self::Unknown => "unknown",
            Self::TooShort => "too_short",
            Self::NoSpeech => "no_speech",
        }
    }
}

/// Full command decision, including the rejected candidates for diagnostics.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct CommandDecision {
    pub label: &'static str,
    pub top1_label: &'static str,
    pub top1: f32,
    pub top2_label: &'static str,
    pub top2: f32,
    pub margin: f32,
    pub verdict: CommandVerdict,
}

impl CommandDecision {
    pub const fn rejected(verdict: CommandVerdict) -> Self {
        Self {
            label: "",
            top1_label: "",
            top1: 0.0,
            top2_label: "",
            top2: 0.0,
            margin: 0.0,
            verdict,
        }
    }

    pub fn accepted(&self) -> Option<(&'static str, f32)> {
        if self.verdict == CommandVerdict::Accepted {
            Some((self.label, self.top1))
        } else {
            None
        }
    }
}

/// Gate that must pass before running the command network.
#[allow(dead_code)]
pub fn command_gate_verdict(speech_frames: usize, command_len: usize) -> Option<CommandVerdict> {
    if speech_frames == 0 {
        Some(CommandVerdict::NoSpeech)
    } else if speech_frames < CMD_MIN_SPEECH_FRAMES || command_len < CMD_MIN_WINDOW_FRAMES {
        Some(CommandVerdict::TooShort)
    } else {
        None
    }
}

fn command_verdict(class: usize, best: f32, second: f32) -> CommandVerdict {
    let unknown = kws_weights::COMMAND_LABELS.len() - 1;
    if class == unknown {
        CommandVerdict::Unknown
    } else if best - second < COMMAND_MARGIN_THRESHOLD {
        CommandVerdict::LowMargin
    } else if best < COMMAND_DECISION_THRESHOLD {
        CommandVerdict::LowConf
    } else {
        CommandVerdict::Accepted
    }
}

/// Int8 command classifier over the captured `CMD_MAX_FRAMES × NUM_MELS` window.
pub struct CommandClassifier;

impl CommandClassifier {
    pub fn classify_decision(
        frames: &[[i8; NUM_MELS]],
        valid_len: usize,
        scratch: &mut NetScratch,
    ) -> CommandDecision {
        if valid_len == 0 || frames.is_empty() {
            return CommandDecision::rejected(CommandVerdict::NoSpeech);
        }
        let mut flat = [0i8; CMD_MAX_FRAMES * NUM_MELS];
        let take = valid_len.min(CMD_MAX_FRAMES).min(frames.len());
        for (frame, values) in frames.iter().take(take).enumerate() {
            flat[frame * NUM_MELS..(frame + 1) * NUM_MELS].copy_from_slice(values);
        }
        let mut pooled = [0.0f32; 128];
        forward(&command_spec(), &flat, CMD_MAX_FRAMES, &mut pooled, scratch);

        let feature_len = kws_weights::COMMAND_CHANNELS[4] * 2;
        let classes = kws_weights::COMMAND_LABELS.len();
        let mut logits = [0.0f32; 16];
        let mut best = 0usize;
        for class in 0..classes {
            let mut value = kws_weights::COMMAND_FC_BIAS[class];
            for (channel, feature) in pooled.iter().take(feature_len).enumerate() {
                value += feature * kws_weights::COMMAND_FC_WEIGHTS[class * feature_len + channel];
            }
            logits[class] = value;
            if value > logits[best] {
                best = class;
            }
        }
        let second = if best == 0 { 1 } else { 0 };
        let mut second_index = second;
        for class in 0..classes {
            if class != best && logits[class] > logits[second_index] {
                second_index = class;
            }
        }
        let mut sum = 0.0f32;
        for logit in logits.iter().take(classes) {
            sum += libm::expf(logit - logits[best]);
        }
        let top1 = 1.0 / sum;
        let top2 = libm::expf(logits[second_index] - logits[best]) / sum;
        let margin = top1 - top2;
        let labels = kws_weights::COMMAND_LABELS;
        CommandDecision {
            label: labels[best],
            top1_label: labels[best],
            top1,
            top2_label: labels[second_index],
            top2,
            margin,
            verdict: command_verdict(best, top1, top2),
        }
    }

    #[allow(dead_code)]
    pub fn classify(
        frames: &[[i8; NUM_MELS]],
        valid_len: usize,
        scratch: &mut NetScratch,
    ) -> Option<(&'static str, f32)> {
        Self::classify_decision(frames, valid_len, scratch).accepted()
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
pub struct VoicePipeline<M: WakeModelTrait = WakeNetModel> {
    extractor: FeatureExtractor,
    model: M,
    state: VoicePipelineState,
    wake_buffer: WakeBuffer,
    command: [[i8; NUM_MELS]; CMD_MAX_FRAMES],
    command_len: usize,
    speech_frames: usize,
    skip_frames: usize,
    speech_started: bool,
    silence_frames: usize,
    energy_floor: f32,
    last_score: f32,
    last_raw: f32,
    raw_history: [f32; 3],
    speech_active: bool,
    scratch: [FeatureFrame; 8],
    net_scratch: NetScratch,
    wake_stride: usize,
    wake_counter: usize,
}

impl VoicePipeline<WakeNetModel> {
    pub fn new(gain_db: f32) -> Self {
        Self::with_model(gain_db, WakeNetModel::default())
    }

    pub fn set_wake_stride(&mut self, stride: usize) {
        self.wake_stride = stride.max(1);
        self.wake_counter = 0;
    }
}

#[allow(dead_code)]
impl<M: WakeModelTrait> VoicePipeline<M> {
    pub fn with_model(gain_db: f32, model: M) -> Self {
        Self {
            extractor: FeatureExtractor::new(gain_db),
            model,
            state: VoicePipelineState::ListeningWakeWord,
            wake_buffer: WakeBuffer::new(),
            command: [[0; NUM_MELS]; CMD_MAX_FRAMES],
            command_len: 0,
            speech_frames: 0,
            skip_frames: 0,
            speech_started: false,
            silence_frames: 0,
            energy_floor: 1.0e-5,
            last_score: 0.0,
            last_raw: 0.0,
            raw_history: [0.0; 3],
            speech_active: false,
            scratch: [FeatureFrame::silent(); 8],
            net_scratch: NetScratch::new(),
            wake_stride: 1,
            wake_counter: 0,
        }
    }

    pub fn state(&self) -> VoicePipelineState {
        self.state
    }

    /// Last wake-model score (useful for diagnostics and threshold tuning).
    pub fn last_score(&self) -> f32 {
        self.last_score
    }

    pub fn last_raw_score(&self) -> f32 {
        self.last_raw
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

    /// Whether any speech was detected while the command window was captured.
    pub fn command_had_speech(&self) -> bool {
        self.speech_started
    }

    /// Number of speech-positive frames inside the captured command window.
    pub fn command_speech_frames(&self) -> usize {
        self.speech_frames
    }

    pub fn command_frames(&self) -> &[[i8; NUM_MELS]] {
        &self.command[..self.command_len]
    }

    /// Classify the captured command. Returns `None` for background/unknown
    /// audio, a weak class margin or a confidence below the decision threshold.
    pub fn classify_command_detailed(&mut self) -> Option<(&'static str, f32, f32)> {
        let decision = CommandClassifier::classify_decision(
            &self.command,
            self.command_len,
            &mut self.net_scratch,
        );
        decision
            .accepted()
            .map(|(label, confidence)| (label, confidence, decision.margin))
    }

    /// Full decision including top-1/top-2 and rejection reason.
    pub fn classify_command_decision(&mut self) -> CommandDecision {
        CommandClassifier::classify_decision(&self.command, self.command_len, &mut self.net_scratch)
    }

    /// Backwards-compatible accepted-only wrapper.
    pub fn classify_command(&mut self) -> Option<(&'static str, f32)> {
        self.classify_command_detailed()
            .map(|(label, confidence, _margin)| (label, confidence))
    }

    /// Drop the captured command and return to wake-word listening.
    pub fn reset_to_listening(&mut self) {
        self.state = VoicePipelineState::ListeningWakeWord;
        self.wake_buffer.clear();
        self.command_len = 0;
        self.speech_frames = 0;
        self.skip_frames = 0;
        self.speech_started = false;
        self.silence_frames = 0;
        self.model.reset();
        self.last_score = 0.0;
        self.last_raw = 0.0;
        self.raw_history = [0.0; 3];
        self.wake_counter = 0;
    }

    fn begin_capture(&mut self) {
        self.state = VoicePipelineState::CapturingCommand;
        self.command_len = 0;
        self.speech_frames = 0;
        self.skip_frames = CMD_WAKE_ACK_DELAY_FRAMES;
        self.speech_started = false;
        self.silence_frames = 0;
        self.wake_buffer.clear();
    }

    fn consume(&mut self, frame: &FeatureFrame, events: &mut PipelineEvents) {
        // One i16 LSB contributes ~2e-9 to the mean frame energy. The absolute
        // term only prevents a zero threshold; 1e-4 would sit above quiet speech
        // once the microphone shift is reduced to MIC_SHIFT=14.
        let threshold = self.energy_floor * 4.0 + 1.0e-7;
        let speech = frame.energy > threshold;
        self.speech_active = speech;
        if !speech {
            self.energy_floor = 0.95 * self.energy_floor + 0.05 * frame.energy;
        }

        match self.state {
            VoicePipelineState::ListeningWakeWord => {
                self.wake_buffer.push(&frame.mel);
                if self.wake_buffer.is_full() {
                    self.wake_counter += 1;
                    if self.wake_counter >= self.wake_stride {
                        self.wake_counter = 0;
                        let score = self
                            .model
                            .score(self.wake_buffer.frames(), &mut self.net_scratch);
                        self.last_score = score;
                        self.last_raw = self.model.raw_score();
                        self.raw_history.copy_within(1.., 0);
                        self.raw_history[2] = self.last_raw;
                        let medium = self
                            .raw_history
                            .iter()
                            .filter(|value| **value >= WAKE_MEDIUM_THRESHOLD)
                            .count();
                        let average_two = (self.raw_history[1] + self.raw_history[2]) * 0.5;
                        if (self.last_raw >= WAKE_DECISION_THRESHOLD && medium >= 2)
                            || average_two >= WAKE_AVERAGE_THRESHOLD
                        {
                            self.begin_capture();
                            events.wake_word = true;
                        }
                    }
                }
            }
            VoicePipelineState::CapturingCommand => {
                if self.skip_frames > 0 {
                    self.skip_frames -= 1;
                    return;
                }
                if self.command_len < CMD_MAX_FRAMES {
                    self.command[self.command_len] = frame.mel;
                    self.command_len += 1;
                }
                if speech {
                    self.speech_started = true;
                    self.speech_frames += 1;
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
        fn score(
            &mut self,
            _features: &[[i8; NUM_MELS]; WAKE_WINDOW_FRAMES],
            _scratch: &mut NetScratch,
        ) -> f32 {
            1.0
        }

        fn raw_score(&self) -> f32 {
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
    fn wake_net_rejects_silence_and_ambient_noise() {
        let silence = [[0i8; NUM_MELS]; WAKE_WINDOW_FRAMES];
        let mut model = WakeNetModel::default();
        let mut scratch = NetScratch::default();
        let score = model.score(&silence, &mut scratch);
        assert!(
            score < WAKE_DECISION_THRESHOLD,
            "silence scored {score}, expected below {WAKE_DECISION_THRESHOLD}"
        );

        let mut noise = [[0i8; NUM_MELS]; WAKE_WINDOW_FRAMES];
        let mut state = 0x1234_5678u32;
        for frame in &mut noise {
            for value in frame {
                state = state.wrapping_mul(1_664_525).wrapping_add(1_013_904_223);
                *value = 24 + ((state >> 24) % 7) as i8;
            }
        }
        let score = model.score(&noise, &mut scratch);
        assert!(
            score < WAKE_DECISION_THRESHOLD,
            "ambient noise scored {score}, expected below {WAKE_DECISION_THRESHOLD}"
        );
    }

    #[test]
    fn command_gate_rejects_silence_and_short_windows() {
        assert_eq!(
            command_gate_verdict(0, CMD_MAX_FRAMES),
            Some(CommandVerdict::NoSpeech)
        );
        assert_eq!(
            command_gate_verdict(1, CMD_MAX_FRAMES),
            Some(CommandVerdict::TooShort)
        );
        assert_eq!(
            command_gate_verdict(CMD_MIN_SPEECH_FRAMES, CMD_MIN_WINDOW_FRAMES - 1),
            Some(CommandVerdict::TooShort)
        );
        assert_eq!(
            command_gate_verdict(CMD_MIN_SPEECH_FRAMES, CMD_MIN_WINDOW_FRAMES),
            None
        );
    }

    #[test]
    fn command_margin_rejects_close_second_class() {
        assert_eq!(command_verdict(0, 0.60, 0.50), CommandVerdict::LowMargin);
        assert_eq!(command_verdict(0, 0.60, 0.05), CommandVerdict::LowConf);
        assert_eq!(
            command_verdict(kws_weights::COMMAND_LABELS.len() - 1, 0.99, 0.0),
            CommandVerdict::Unknown
        );
        assert_eq!(command_verdict(0, 0.90, 0.40), CommandVerdict::Accepted);
    }

    #[test]
    fn command_classifier_rejects_empty_and_silent_windows() {
        let mut scratch = NetScratch::default();
        assert!(CommandClassifier::classify(&[], 0, &mut scratch).is_none());
        let silence = [[0i8; NUM_MELS]; CMD_MAX_FRAMES];
        assert!(CommandClassifier::classify(&silence, CMD_MAX_FRAMES, &mut scratch).is_none());
    }

    #[test]
    fn wake_model_reset_clears_smoothing_history() {
        let features = [[24i8; NUM_MELS]; WAKE_WINDOW_FRAMES];
        let mut model = WakeNetModel::default();
        let mut scratch = NetScratch::default();
        let first = model.score(&features, &mut scratch);
        model.reset();
        let second = model.score(&features, &mut scratch);
        assert!((first - second).abs() < 1.0e-6);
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

        // Speak through the 600 ms acknowledgement guard and then stay silent
        // long enough for VAD to finish the command.
        let mut speech = [0i16; 14_000];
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
        assert!(pipeline.command_speech_frames() > 0);

        pipeline.reset_to_listening();
        assert_eq!(pipeline.state(), VoicePipelineState::ListeningWakeWord);
        assert_eq!(pipeline.command_len(), 0);
        assert_eq!(pipeline.command_speech_frames(), 0);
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
