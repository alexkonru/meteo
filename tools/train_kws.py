#!/usr/bin/env python3
"""Train compact int8 CNNs for the «Синоптик» wake word and station commands.

The script mirrors the Rust `Mel + PCEN -> i8` frontend exactly, augments
espeak-ng / Silero TTS audio, trains two small 1D CNNs and exports quantised
weights into `core_logic/src/kws_weights.rs`.
"""
from __future__ import annotations

import argparse
import math
import os
import random
import re
import subprocess
import wave
from pathlib import Path

import numpy as np
import torch
import torch.nn as nn
import torch.nn.functional as F
from scipy.signal import butter, resample_poly, sosfiltfilt

SAMPLE_RATE = 16_000
FRAME_LEN = 480
FRAME_STEP = 320
FFT_SIZE = 512
NUM_MELS = 40
MEL_LOW_HZ = 125.0
MEL_HIGH_HZ = 7_500.0
PREEMPHASIS = 0.97
PCEN_SMOOTHING = 0.35
PCEN_ALPHA = 1.0
PCEN_SCALE = 40.0
PCEN_EPSILON = 1.0e-12

DATASET_VERSION = 6
WAKE_LEN = 49
COMMAND_LEN = 110
COMMAND_LABELS = [
    "погода на улице",
    "погода дома",
    "какое давление",
    "прогноз на вечер",
    "прогноз на завтра",
    "прогноз на неделю",
    "какой праздник сегодня",
    "следующий экран",
    "главный экран",
    "покажи графики",
    "громче",
    "тише",
]
UNKNOWN_INDEX = len(COMMAND_LABELS)

ROOT = Path(__file__).resolve().parent.parent
AUDIO_DIR = ROOT / "sdcard_voices"
LIVE_WAKE_DIR = ROOT / "audio" / "live_wake"
LIVE_NOISE_DIR = ROOT / "audio" / "live_noise"
LIVE_COMMANDS_DIR = ROOT / "audio" / "live_commands"
LIVE_NEGATIVE_DIR = ROOT / "audio" / "live_negative"
WORK_DIR = Path("/tmp/kws_train")
ESPEAK = "espeak-ng"


def hz_to_mel(hz: float) -> float:
    return 2595.0 * math.log10(1.0 + hz / 700.0)


def mel_to_hz(mel: float) -> float:
    return 700.0 * (10.0 ** (mel / 2595.0) - 1.0)


MEL_BINS = np.array(
    [
        mel_to_hz(
            hz_to_mel(MEL_LOW_HZ)
            + (hz_to_mel(MEL_HIGH_HZ) - hz_to_mel(MEL_LOW_HZ)) * index / (NUM_MELS + 1)
        )
        * FFT_SIZE
        / SAMPLE_RATE
        for index in range(NUM_MELS + 2)
    ],
    dtype=np.float64,
)
HANN = 0.5 - 0.5 * np.cos(2.0 * np.pi * np.arange(FRAME_LEN) / (FRAME_LEN - 1))


def read_wav(path: Path) -> np.ndarray:
    with wave.open(str(path), "rb") as handle:
        channels = handle.getnchannels()
        rate = handle.getframerate()
        width = handle.getsampwidth()
        raw = handle.readframes(handle.getnframes())
    if width != 2:
        raise ValueError(f"{path}: expected 16-bit PCM, got {width * 8} bit")
    data = np.frombuffer(raw, dtype="<i2").astype(np.float32) / 32768.0
    if channels > 1:
        data = data.reshape(-1, channels).mean(axis=1)
    if rate != SAMPLE_RATE:
        gcd = math.gcd(SAMPLE_RATE, rate)
        data = resample_poly(data, SAMPLE_RATE // gcd, rate // gcd).astype(np.float32)
    return data


def write_wav(path: Path, samples: np.ndarray) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    pcm = np.clip(samples * 32768.0, -32768, 32767).astype("<i2")
    with wave.open(str(path), "wb") as handle:
        handle.setnchannels(1)
        handle.setsampwidth(2)
        handle.setframerate(SAMPLE_RATE)
        handle.writeframes(pcm.tobytes())


def espeak(text: str, path: Path, speed: int, pitch: int, amplitude: int, voice: str) -> bool:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".tmp.wav")
    result = subprocess.run(
        [ESPEAK, "-v", voice, "-s", str(speed), "-p", str(pitch), "-a", str(amplitude), "-w", str(tmp), text],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )
    if result.returncode != 0 or not tmp.exists():
        return False
    write_wav(path, read_wav(tmp))
    tmp.unlink(missing_ok=True)
    return True


SILERO_FALLBACK_SPEAKERS = [
    "aidar",
    "baya",
    "kseniya",
    "xenia",
    "eugene",
    "irina",
    "ruslan",
    "natasha",
]
_SILERO_STATE: tuple[object, list[str]] | None | bool = False


def load_silero() -> tuple[object, list[str]] | None:
    """Load Silero ru TTS once; return None when offline/unavailable."""
    global _SILERO_STATE
    if _SILERO_STATE is not False:
        return _SILERO_STATE  # type: ignore[return-value]
    if os.environ.get("KWS_DISABLE_SILERO"):
        _SILERO_STATE = None
        return None
    try:
        model, _ = torch.hub.load(
            "snakers4/silero-models",
            "silero_tts",
            language="ru",
            speaker="v4_ru",
            trust_repo=True,
            skip_validation=True,
        )
        speakers = [str(item) for item in getattr(model, "speakers", [])]
        _SILERO_STATE = (model, speakers or SILERO_FALLBACK_SPEAKERS)
        print(f"silero: loaded ru voices: {', '.join(_SILERO_STATE[1])}")
    except Exception as error:  # noqa: BLE001 - any backend failure means fallback
        print(f"silero: unavailable ({error}); using espeak-ng positives")
        _SILERO_STATE = None
    return _SILERO_STATE


def apply_random_voice(rng: random.Random, speakers: list[str]) -> str:
    return speakers[rng.randrange(len(speakers))]


def silero_tts(
    text: str,
    path: Path,
    rng: random.Random,
    model: object,
    speakers: list[str],
    tempo: float,
    speaker: str | None = None,
) -> bool:
    path.parent.mkdir(parents=True, exist_ok=True)
    tmp = path.with_suffix(".silero.wav")
    speaker = speaker or apply_random_voice(rng, speakers)
    try:
        model.save_wav(  # type: ignore[attr-defined]
            text=text,
            speaker=speaker,
            sample_rate=48_000,
            audio_path=str(tmp),
        )
        samples = read_wav(tmp)
        if abs(tempo - 1.0) > 0.01:
            samples = resample_poly(samples, int(round(1000 * tempo)), 1000).astype(np.float32)
        write_wav(path, samples)
    except Exception as error:  # noqa: BLE001
        print(f"silero: synthesis failed ({error}); skipping {text!r}")
        return False
    finally:
        tmp.unlink(missing_ok=True)
    return True


def trim(samples: np.ndarray, threshold: float = 0.004) -> np.ndarray:
    if samples.size == 0:
        return samples
    envelope = np.convolve(np.abs(samples), np.ones(160) / 160, mode="same")
    active = np.where(envelope > threshold)[0]
    if active.size == 0:
        return samples
    start = max(0, int(active[0]) - 800)
    end = min(samples.size, int(active[-1]) + 1600)
    return samples[start:end]


def pitch_shift(samples: np.ndarray, factor: float) -> np.ndarray:
    """Cheap pitch/formant shift preserving the original duration."""
    if abs(factor - 1.0) < 0.01 or samples.size < 128:
        return samples
    shorter = resample_poly(samples, 1000, int(round(1000 * factor))).astype(np.float32)
    return resample_poly(shorter, samples.size, shorter.size).astype(np.float32)[: samples.size]


def add_noise(samples: np.ndarray, rng: random.Random, snr_db: float, pink: bool) -> np.ndarray:
    power = float(np.mean(samples * samples)) + 1e-9
    noise = np.array([rng.uniform(-1.0, 1.0) for _ in range(samples.size)], dtype=np.float32)
    if pink:
        spectrum = np.fft.rfft(noise)
        freqs = np.fft.rfftfreq(noise.size, 1.0 / SAMPLE_RATE)
        spectrum /= np.sqrt(np.maximum(freqs, 20.0))
        noise = np.fft.irfft(spectrum, n=noise.size).astype(np.float32)
    noise_power = float(np.mean(noise * noise)) + 1e-9
    gain = math.sqrt(power / noise_power / (10.0 ** (snr_db / 10.0)))
    return samples + noise * gain


def add_echo(samples: np.ndarray, delay_ms: int, gain: float) -> np.ndarray:
    delay = int(SAMPLE_RATE * delay_ms / 1000)
    if delay <= 0 or delay >= samples.size:
        return samples
    out = samples.copy()
    out[delay:] += samples[:-delay] * gain
    return out


_HP_SOS = butter(4, 120.0 / (SAMPLE_RATE / 2.0), btype="highpass", output="sos")
_LP_SOS = butter(6, 6_800.0 / (SAMPLE_RATE / 2.0), btype="lowpass", output="sos")
_NOISE_BANK: list[np.ndarray] | None = None


def noise_bank() -> list[np.ndarray]:
    global _NOISE_BANK
    if _NOISE_BANK is None:
        _NOISE_BANK = []
        for path in sorted(LIVE_NOISE_DIR.glob("*.wav")):
            try:
                samples = read_wav(path)
            except Exception:
                continue
            if samples.size >= SAMPLE_RATE // 2:
                _NOISE_BANK.append(samples)
    return _NOISE_BANK


def mic_profile(
    samples: np.ndarray, rng: random.Random, apply_filters: bool = True
) -> np.ndarray:
    """Apply the INMP441/room transfer profile to TTS or clean speech.

    Live board recordings already contain the microphone/room response; they
    should only receive echo/noise augmentation, not a second band-pass.
    """
    if samples.size < 256:
        return samples
    if apply_filters:
        filtered = sosfiltfilt(_HP_SOS, samples).astype(np.float32)
        filtered = sosfiltfilt(_LP_SOS, filtered).astype(np.float32)
    else:
        filtered = samples.astype(np.float32)
    filtered = add_echo(filtered, rng.randint(12, 35), rng.uniform(0.04, 0.16))
    filtered = add_echo(filtered, rng.randint(45, 110), rng.uniform(0.02, 0.12))
    bank = noise_bank()
    if bank:
        noise = bank[rng.randrange(len(bank))]
        offset = rng.randrange(max(1, noise.size))
        repeats = filtered.size // max(1, noise.size) + 2
        noise = np.tile(noise, repeats)[offset : offset + filtered.size]
        if noise.size < filtered.size:
            noise = np.pad(noise, (0, filtered.size - noise.size))
        signal_power = float(np.mean(filtered * filtered)) + 1e-9
        noise_power = float(np.mean(noise * noise)) + 1e-9
        snr_db = rng.uniform(8.0, 20.0)
        gain = math.sqrt(signal_power / noise_power / (10.0 ** (snr_db / 10.0)))
        filtered = (filtered + noise * gain).astype(np.float32)
    peak = float(np.max(np.abs(filtered))) or 1.0
    if peak > 0.98:
        filtered = filtered * (0.98 / peak)
    return filtered.astype(np.float32)


def augment(samples: np.ndarray, rng: random.Random, strength: int = 3) -> list[np.ndarray]:
    variants = [samples]
    for _ in range(strength):
        variant = samples.copy()
        if rng.random() < 0.30:
            variant = pitch_shift(variant, rng.uniform(0.80, 1.35))
        if rng.random() < 0.45:
            factor = rng.uniform(0.85, 1.18)
            variant = resample_poly(variant, 1000, int(round(1000 * factor))).astype(np.float32)
        if rng.random() < 0.6:
            variant = variant * rng.uniform(0.35, 1.5)
        if rng.random() < 0.7:
            variant = add_noise(variant, rng, rng.uniform(6.0, 26.0), rng.random() < 0.4)
        if rng.random() < 0.35:
            variant = add_echo(variant, rng.randint(30, 120), rng.uniform(0.08, 0.3))
        peak = float(np.max(np.abs(variant))) or 1.0
        if peak > 0.98:
            variant = variant * (0.98 / peak)
        variants.append(variant.astype(np.float32))
    return variants


def features(samples: np.ndarray) -> np.ndarray:
    """Return `[frames, 40]` int8 PCEN features, matching core_logic/src/kws.rs."""
    x = samples.astype(np.float64)
    pre = np.empty_like(x)
    if x.size > 0:
        pre[0] = x[0]
        pre[1:] = x[1:] - PREEMPHASIS * x[:-1]

    usable = pre.size
    frame_count = 0 if usable < FRAME_LEN else 1 + (usable - FRAME_LEN) // FRAME_STEP
    out = np.zeros((frame_count, NUM_MELS), dtype=np.int8)
    state = np.zeros(NUM_MELS, dtype=np.float64)
    initialized = False
    for frame_index in range(frame_count):
        offset = frame_index * FRAME_STEP
        buffer = pre[offset : offset + FRAME_LEN]
        spectrum = np.fft.rfft(buffer * HANN, n=FFT_SIZE)
        power = spectrum.real**2 + spectrum.imag**2

        for band in range(NUM_MELS):
            left, center, right = MEL_BINS[band], MEL_BINS[band + 1], MEL_BINS[band + 2]
            start = max(1, int(left))
            end = min(FFT_SIZE // 2, int(right) + 1)
            if end <= start:
                band_energy = 0.0
            else:
                positions = np.arange(start, end + 1, dtype=np.float64)
                weights = np.where(
                    positions <= center,
                    (positions - left) / (center - left),
                    (right - positions) / (right - center),
                )
                weights = np.maximum(weights, 0.0)
                band_energy = float(np.sum(power[start : end + 1] * weights))

            if not initialized:
                state[band] = band_energy
                compressed = math.log(2.0)
            else:
                background = (1.0 - PCEN_SMOOTHING) * state[band] + PCEN_SMOOTHING * band_energy
                state[band] = background
                ratio = band_energy / background if background > PCEN_EPSILON else 0.0
                compressed = math.log(1.0 + PCEN_ALPHA * ratio)
            scaled = compressed * PCEN_SCALE
            out[frame_index, band] = int(np.clip(np.trunc(scaled), -128, 127))
        initialized = True
    return out


def silence(rng: random.Random, seconds: float, noise_level: float = 0.0) -> np.ndarray:
    length = int(SAMPLE_RATE * seconds)
    samples = np.zeros(length, dtype=np.float32)
    if noise_level > 0:
        samples += np.array([rng.gauss(0.0, noise_level) for _ in range(length)], dtype=np.float32)
    return samples


def pad_to(frames: np.ndarray, length: int, left: int = 0) -> np.ndarray:
    out = np.zeros((length, NUM_MELS), dtype=np.int8)
    if frames.shape[0] == 0:
        return out
    left = max(0, min(left, length - 1))
    take = min(frames.shape[0], length - left)
    out[left : left + take] = frames[:take]
    return out


def active_frames(frames: np.ndarray, threshold_db: float = -25.0) -> tuple[int, int]:
    """Return the first/last frame whose PCEN energy is within `threshold_db` of the peak."""
    if frames.shape[0] == 0:
        return 0, 0
    energy = np.mean(frames.astype(np.float32) ** 2, axis=1)
    peak = float(energy.max())
    if peak <= 0.0:
        return 0, frames.shape[0]
    threshold = peak * (10.0 ** (threshold_db / 10.0))
    active = np.where(energy > threshold)[0]
    if active.size == 0:
        return 0, frames.shape[0]
    return int(active[0]), int(active[-1]) + 1


HARD_NEGATIVES = [
    "синоптики",
    "тише",
    "громче",
    "метеостанция",
    "прогноз погоды",
    "свет",
    "выключи",
    "включи",
    "температура",
    "влажность",
    "давление",
    "ветер",
    "дождь",
    "снег",
    "облачно",
    "ясно",
    "завтра",
    "сегодня",
    "привет",
    "спасибо",
    "пожалуйста",
    "станция",
    "система",
    "сигнал",
    "сеть",
    "внимание",
    "готов",
    "стоп",
    "отмена",
    "да",
    "нет",
]


def with_preroll(samples: np.ndarray, rng: random.Random, seconds: float = 0.4) -> np.ndarray:
    """Keep room tone before speech so PCEN starts like it does on the board."""
    n = int(SAMPLE_RATE * seconds)
    bank = noise_bank()
    if bank:
        src = bank[rng.randrange(len(bank))]
        start = rng.randrange(max(1, src.size - n))
        pre = src[start : start + n]
        if pre.size < n:
            pre = np.pad(pre, (0, n - pre.size))
        pre = pre * rng.uniform(0.3, 1.0)
    else:
        pre = silence(rng, seconds, rng.uniform(0.0005, 0.005))
    return np.concatenate([pre, samples]).astype(np.float32)


def build_wake_set(rng: random.Random) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    x_list, y_list, g_list = [], [], []
    group = 0
    source_counts = {"espeak": 0, "silero": 0, "live_wake": 0}
    words = ["синоптик", "Синоптик!", "синоптик,", "эй синоптик"]
    voices = ["ru", "ru-cl", "ru-lv"]
    for voice in voices:
        for speed in [95, 115, 140, 165, 190]:
            for pitch in [25, 40, 55, 70]:
                for word in words:
                    group += 1
                    tmp = WORK_DIR / "wake" / f"wake_{len(x_list)}.wav"
                    if not espeak(word, tmp, speed, pitch, 170, voice):
                        continue
                    base = with_preroll(mic_profile(trim(read_wav(tmp)), rng), rng)
                    if base.size < FRAME_LEN + FRAME_STEP:
                        continue
                    for variant in augment(base, rng, strength=3):
                        frames = features(variant)
                        if frames.shape[0] < 12:
                            continue
                        start, _ = active_frames(frames, threshold_db=-25.0)
                        for lead in [2, 8, 14, 20, 26, 32]:
                            window_start = max(0, start - lead)
                            window = pad_to(frames[window_start:], WAKE_LEN)
                            x_list.append(window)
                            y_list.append(1)
                            g_list.append(group)
                            source_counts["espeak"] += 1

    silero = load_silero()
    if silero is not None:
        silero_model, silero_speakers = silero
        silero_groups: dict[tuple[str, str, float], int] = {}
        silero_index = 0
        for word in words:
            for tempo in [0.88, 0.94, 1.0, 1.06, 1.14]:
                for _take in range(16):
                    speaker = apply_random_voice(rng, silero_speakers)
                    key = (speaker, word, tempo)
                    if key not in silero_groups:
                        group += 1
                        silero_groups[key] = group
                    group_id = silero_groups[key]
                    silero_index += 1
                    tmp = WORK_DIR / "wake_silero" / f"silero_{silero_index}.wav"
                    if not silero_tts(
                        word,
                        tmp,
                        rng,
                        silero_model,
                        silero_speakers,
                        tempo,
                        speaker=speaker,
                    ):
                        continue
                    base = with_preroll(mic_profile(trim(read_wav(tmp)), rng), rng)
                    if base.size < FRAME_LEN + FRAME_STEP:
                        continue
                    for variant in augment(base, rng, strength=3):
                        frames = features(variant)
                        if frames.shape[0] < 12:
                            continue
                        start, _ = active_frames(frames, threshold_db=-25.0)
                        for lead in [2, 8, 14, 20, 26, 32]:
                            window_start = max(0, start - lead)
                            x_list.append(pad_to(frames[window_start:], WAKE_LEN))
                            y_list.append(1)
                            g_list.append(group_id)
                            source_counts["silero"] += 1

    # Real INMP441 recordings from the board: speaker-independent positive anchor.
    for path in sorted(LIVE_WAKE_DIR.glob("*.wav")):
        group += 1
        try:
            samples = read_wav(path)
        except Exception:
            continue
        if samples.size < int(0.55 * SAMPLE_RATE):
            continue
        base = with_preroll(mic_profile(trim(samples), rng, apply_filters=False), rng)
        for variant in augment(base, rng, strength=5):
            frames = features(variant)
            if frames.shape[0] < 12:
                continue
            start, _ = active_frames(frames, threshold_db=-25.0)
            for lead in [2, 6, 10, 14, 20, 26, 32, 38]:
                window_start = max(0, start - lead)
                window = pad_to(frames[window_start:], WAKE_LEN)
                x_list.append(window)
                y_list.append(1)
                g_list.append(group)
                source_counts["live_wake"] += 1

    # Phonetically close phrases that must not wake the station.
    for word in ["синоптики", "синоптика", "синоптику", "прогноз", "погода", "температура"]:
        for voice in ["ru", "ru-cl", "ru-lv"]:
            for speed in [105, 140, 175]:
                for pitch in [35, 65]:
                    group += 1
                    tmp = WORK_DIR / "wake_neg" / f"neg_{len(x_list)}.wav"
                    if not espeak(word, tmp, speed, pitch, 165, voice):
                        continue
                    base = mic_profile(trim(read_wav(tmp)), rng)
                    if base.size < FRAME_LEN:
                        continue
                    for variant in augment(base, rng, strength=2):
                        padded = np.concatenate(
                            [
                                silence(rng, rng.uniform(0.25, 0.6)),
                                variant,
                                silence(rng, rng.uniform(0.5, 1.0)),
                            ]
                        )
                        frames = features(padded)
                        if frames.shape[0] <= WAKE_LEN:
                            continue
                        for _ in range(2):
                            start = rng.randint(0, frames.shape[0] - WAKE_LEN)
                            x_list.append(frames[start : start + WAKE_LEN])
                            y_list.append(0)
                            g_list.append(group)

    # Negatives: random windows from real speech and from noise/silence.
    speech_files = sorted(AUDIO_DIR.glob("voice_*/*.wav"))
    rng.shuffle(speech_files)
    for path in speech_files[:800]:
        group += 1
        try:
            samples = read_wav(path)
        except Exception:
            continue
        if samples.size < SAMPLE_RATE // 2:
            continue
        trimmed = mic_profile(trim(samples), rng)
        padded = np.concatenate(
            [
                silence(rng, rng.uniform(0.25, 0.7), rng.uniform(0.0, 0.003)),
                trimmed,
                silence(rng, rng.uniform(0.5, 1.2), rng.uniform(0.0, 0.003)),
            ]
        )
        frames = features(padded)
        if frames.shape[0] <= WAKE_LEN:
            continue
        for _ in range(2):
            start = rng.randint(0, frames.shape[0] - WAKE_LEN)
            x_list.append(frames[start : start + WAKE_LEN])
            y_list.append(0)
            g_list.append(group)

    for path in sorted((WORK_DIR / "commands").glob("*.wav")):
        group += 1
        try:
            samples = trim(read_wav(path))
        except Exception:
            continue
        if samples.size < FRAME_LEN:
            continue
        padded = np.concatenate(
            [
                silence(rng, rng.uniform(0.25, 0.7), rng.uniform(0.0, 0.003)),
                samples,
                silence(rng, rng.uniform(0.5, 1.2), rng.uniform(0.0, 0.003)),
            ]
        )
        frames = features(padded)
        if frames.shape[0] <= WAKE_LEN:
            continue
        for _ in range(2):
            start = rng.randint(0, frames.shape[0] - WAKE_LEN)
            x_list.append(frames[start : start + WAKE_LEN])
            y_list.append(0)
            g_list.append(group)

    for phrase_index, text in enumerate(HARD_NEGATIVES):
        for voice in ["ru", "ru-cl", "ru-lv"]:
            for speed in [105, 150, 195]:
                for pitch in [35, 60]:
                    group += 1
                    tmp = WORK_DIR / "wake_negatives" / f"neg_{phrase_index}_{len(x_list)}.wav"
                    if not espeak(text, tmp, speed, pitch, 175, voice):
                        continue
                    base = mic_profile(trim(read_wav(tmp)), rng)
                    if base.size < FRAME_LEN:
                        continue
                    for variant in augment(base, rng, strength=2):
                        frames = features(variant)
                        if frames.shape[0] == 0:
                            continue
                        for _ in range(3):
                            if frames.shape[0] <= WAKE_LEN:
                                x_list.append(pad_to(frames, WAKE_LEN))
                            else:
                                start = rng.randint(0, frames.shape[0] - WAKE_LEN)
                                x_list.append(frames[start : start + WAKE_LEN])
                            y_list.append(0)
                            g_list.append(group)

    for path in sorted(LIVE_NOISE_DIR.glob("*.wav")):
        group += 1
        try:
            samples = read_wav(path)
        except Exception:
            continue
        frames = features(samples)
        if frames.shape[0] <= WAKE_LEN:
            if frames.shape[0] > 0:
                x_list.append(pad_to(frames, WAKE_LEN))
                y_list.append(0)
                g_list.append(group)
            continue
        for _ in range(32):
            start = rng.randint(0, frames.shape[0] - WAKE_LEN)
            x_list.append(frames[start : start + WAKE_LEN])
            y_list.append(0)
            g_list.append(group)

    for index in range(900):
        group += 1
        seconds = rng.uniform(0.8, 2.5)
        level = 0.0 if index % 3 == 0 else rng.uniform(0.0005, 0.025)
        frames = features(silence(rng, seconds, level))
        if frames.shape[0] < WAKE_LEN:
            x_list.append(pad_to(frames, WAKE_LEN))
        else:
            start = rng.randint(0, frames.shape[0] - WAKE_LEN)
            x_list.append(frames[start : start + WAKE_LEN])
        y_list.append(0)
        g_list.append(group)

    print(
        "wake positive windows by source: "
        + ", ".join(f"{name}={count}" for name, count in source_counts.items())
    )
    return (
        np.stack(x_list).astype(np.int8),
        np.array(y_list, dtype=np.int64),
        np.array(g_list, dtype=np.int64),
    )


def command_label_index(path: Path) -> int | None:
    match = re.search(r"cmd[_-]?(\d{1,2})", path.stem)
    if match is None:
        match = re.search(r"cmd[_-]?(\d{1,2})", path.parent.name)
    if match is None:
        return None
    index = int(match.group(1)) - 1
    return index if 0 <= index < len(COMMAND_LABELS) else None


def add_unknown_windows(
    x_list: list[np.ndarray],
    y_list: list[int],
    g_list: list[int],
    frames: np.ndarray,
    group: int,
    rng: random.Random,
    count: int,
    starts: list[int] | None = None,
) -> int:
    if frames.shape[0] == 0:
        return 0
    added = 0
    for index in range(count):
        if frames.shape[0] >= COMMAND_LEN:
            if starts is not None and index < len(starts):
                start = max(0, min(starts[index], frames.shape[0] - COMMAND_LEN))
            else:
                start = rng.randint(0, frames.shape[0] - COMMAND_LEN)
            window = frames[start : start + COMMAND_LEN]
        else:
            left = rng.randint(0, COMMAND_LEN - frames.shape[0])
            window = pad_to(frames, COMMAND_LEN, left)
        x_list.append(window)
        y_list.append(UNKNOWN_INDEX)
        g_list.append(group)
        added += 1
    return added


def build_command_set(rng: random.Random) -> tuple[np.ndarray, np.ndarray, np.ndarray]:
    x_list, y_list, g_list = [], [], []
    group = 0
    source_counts = {
        "espeak": 0,
        "live_commands": 0,
        "base_unknown": 0,
        "silence": 0,
        "live_noise": 0,
        "wake_tail": 0,
        "live_negative": 0,
        "shifted_command": 0,
    }
    for label_index, text in enumerate(COMMAND_LABELS):
        for voice in ["ru", "ru-cl", "ru-lv"]:
            for speed in [95, 115, 135, 155, 175]:
                for pitch in [30, 50, 70]:
                    group += 1
                    tmp = WORK_DIR / "commands" / f"cmd_{label_index}_{len(x_list)}.wav"
                    if not espeak(text, tmp, speed, pitch, 175, voice):
                        continue
                    base = with_preroll(mic_profile(trim(read_wav(tmp)), rng), rng)
                    if base.size < FRAME_LEN:
                        continue
                    for variant in augment(base, rng, strength=3):
                        frames = features(variant)
                        if frames.shape[0] == 0:
                            continue
                        start, _ = active_frames(frames, threshold_db=-25.0)
                        for lead in [4, 12, 20, 28, 36]:
                            lead_frames = max(0, lead + rng.randint(-3, 3))
                            window_start = max(0, start - lead_frames)
                            window = pad_to(frames[window_start:], COMMAND_LEN)
                            x_list.append(window)
                            y_list.append(label_index)
                            g_list.append(group)
                            source_counts["espeak"] += 1

    # Live command positives and deliberately shifted windows for `unknown`.
    for path in sorted(LIVE_COMMANDS_DIR.glob("*.wav")):
        label_index = command_label_index(path)
        if label_index is None:
            print(f"live command skipped (no cmd_NN prefix): {path}")
            continue
        group += 1
        try:
            samples = read_wav(path)
        except Exception:
            continue
        if samples.size < int(0.55 * SAMPLE_RATE):
            continue
        base = with_preroll(mic_profile(trim(samples), rng, apply_filters=False), rng)
        for variant in augment(base, rng, strength=5):
            frames = features(variant)
            if frames.shape[0] < 12:
                continue
            start, end = active_frames(frames, threshold_db=-25.0)
            for lead in [4, 8, 12, 18, 24, 32, 38]:
                window_start = max(0, start - lead)
                x_list.append(pad_to(frames[window_start:], COMMAND_LEN))
                y_list.append(label_index)
                g_list.append(group)
                source_counts["live_commands"] += 1
            shifted = [start + int((end - start) * fraction) for fraction in (0.5, 0.75, 0.95)]
            source_counts["shifted_command"] += add_unknown_windows(
                x_list, y_list, g_list, frames, group, rng, len(shifted), shifted
            )

    speech_files = sorted(AUDIO_DIR.glob("voice_*/*.wav"))
    rng.shuffle(speech_files)
    for path in speech_files[:400]:
        group += 1
        try:
            samples = trim(read_wav(path))
        except Exception:
            continue
        if samples.size < FRAME_LEN:
            continue
        padded = np.concatenate(
            [
                silence(rng, rng.uniform(0.25, 0.7), rng.uniform(0.0, 0.003)),
                samples,
                silence(rng, rng.uniform(0.5, 1.2), rng.uniform(0.0, 0.003)),
            ]
        )
        frames = features(padded)
        if frames.shape[0] < 20:
            continue
        for _ in range(3):
            if frames.shape[0] >= COMMAND_LEN:
                start = rng.randint(0, frames.shape[0] - COMMAND_LEN)
                x_list.append(frames[start : start + COMMAND_LEN])
            else:
                x_list.append(pad_to(frames, COMMAND_LEN, rng.randint(0, COMMAND_LEN - frames.shape[0])))
            y_list.append(UNKNOWN_INDEX)
            g_list.append(group)
            source_counts["base_unknown"] += 1

    for path in sorted(LIVE_NOISE_DIR.glob("*.wav")):
        group += 1
        try:
            samples = read_wav(path)
        except Exception:
            continue
        frames = features(samples)
        count = min(24, max(1, frames.shape[0] // COMMAND_LEN))
        source_counts["live_noise"] += add_unknown_windows(
            x_list, y_list, g_list, frames, group, rng, count
        )

    for path in sorted(LIVE_WAKE_DIR.glob("*.wav")):
        group += 1
        try:
            samples = read_wav(path)
        except Exception:
            continue
        frames = features(samples)
        if frames.shape[0] < 12:
            continue
        start, end = active_frames(frames, threshold_db=-25.0)
        if end <= start:
            continue
        starts = [
            start + int((end - start) * fraction) for fraction in (0.35, 0.55, 0.75, 0.95)
        ]
        source_counts["wake_tail"] += add_unknown_windows(
            x_list, y_list, g_list, frames, group, rng, len(starts), starts
        )

    for path in sorted(LIVE_NEGATIVE_DIR.glob("*.wav")):
        group += 1
        try:
            samples = read_wav(path)
        except Exception:
            continue
        frames = features(samples)
        source_counts["live_negative"] += add_unknown_windows(
            x_list, y_list, g_list, frames, group, rng, 4
        )

    for index in range(420):
        group += 1
        seconds = rng.uniform(1.0, 3.0)
        level = 0.0 if index % 3 == 0 else rng.uniform(0.0005, 0.03)
        frames = features(silence(rng, seconds, level))
        if frames.shape[0] >= COMMAND_LEN:
            start = rng.randint(0, frames.shape[0] - COMMAND_LEN)
            x_list.append(frames[start : start + COMMAND_LEN])
        else:
            x_list.append(pad_to(frames, COMMAND_LEN))
        y_list.append(UNKNOWN_INDEX)
        g_list.append(group)
        source_counts["silence"] += 1

    print(
        "command windows by source: "
        + ", ".join(f"{name}={count}" for name, count in source_counts.items())
    )
    return (
        np.stack(x_list).astype(np.int8),
        np.array(y_list, dtype=np.int64),
        np.array(g_list, dtype=np.int64),
    )


class CompactNet(nn.Module):
    def __init__(self, channels: list[int], classes: int):
        super().__init__()
        self.channels = channels
        self.conv1 = nn.Conv1d(NUM_MELS, channels[1], 3, padding=1, bias=True)
        self.conv2 = nn.Conv1d(channels[1], channels[2], 3, padding=1, stride=2, bias=True)
        self.conv3 = nn.Conv1d(channels[2], channels[3], 3, padding=1, stride=2, bias=True)
        self.conv4 = nn.Conv1d(channels[3], channels[4], 3, padding=1, stride=2, bias=True)
        self.fc = nn.Linear(channels[4] * 2, classes)
        self.dropout = nn.Dropout(0.15)

    def forward(self, x: torch.Tensor) -> torch.Tensor:
        x = F.relu(self.conv1(x))
        x = F.relu(self.conv2(x))
        x = F.relu(self.conv3(x))
        x = self.dropout(F.relu(self.conv4(x)))
        pooled = torch.cat([x.mean(dim=2), x.max(dim=2).values], dim=1)
        return self.fc(pooled)


def train_net(
    x: np.ndarray,
    y: np.ndarray,
    groups: np.ndarray,
    channels: list[int],
    classes: int,
    epochs: int,
    seed: int,
) -> CompactNet:
    torch.manual_seed(seed)
    rng = np.random.default_rng(seed)

    # Split by source utterance, not by individual augmented window: windows
    # generated from the same recording must not appear in both train and val.
    unique_groups = np.unique(groups)
    rng.shuffle(unique_groups)
    val_group_count = max(1, int(len(unique_groups) * 0.15))
    val_groups = np.isin(groups, unique_groups[:val_group_count])
    train_indices = np.flatnonzero(~val_groups)
    val_indices = np.flatnonzero(val_groups)
    rng.shuffle(train_indices)
    rng.shuffle(val_indices)

    train_x = torch.from_numpy(x[train_indices].astype(np.float32) / 127.0)
    train_y = torch.from_numpy(y[train_indices])
    val_x = torch.from_numpy(x[val_indices].astype(np.float32) / 127.0)
    val_y = torch.from_numpy(y[val_indices])

    net = CompactNet(channels, classes)
    counts = np.bincount(y[train_indices], minlength=classes).astype(np.float32)
    weights = torch.tensor((counts.sum() / (counts + 1e-6)) ** 0.5, dtype=torch.float32)
    criterion = nn.CrossEntropyLoss(weight=weights / weights.mean())
    optimizer = torch.optim.AdamW(net.parameters(), lr=2e-3, weight_decay=1e-4)
    best_state = None
    best_acc = 0.0
    for epoch in range(epochs):
        net.train()
        indices = torch.randperm(len(train_x))
        total = 0.0
        for start in range(0, len(indices), 64):
            batch = indices[start : start + 64]
            inputs = train_x[batch].permute(0, 2, 1).clone()
            if rng.random() < 0.7:
                inputs_np = inputs.numpy()
                for sample in inputs_np:
                    for _ in range(2):
                        start = rng.integers(0, 38)
                        width = rng.integers(2, 5)
                        sample[start : start + width, :] = 0.0
                    for _ in range(2):
                        start = rng.integers(0, max(1, inputs_np.shape[2] - 4))
                        width = rng.integers(2, 9)
                        sample[:, start : start + width] = 0.0
                inputs = torch.from_numpy(inputs_np)
            targets = train_y[batch]
            optimizer.zero_grad()
            loss = criterion(net(inputs), targets)
            loss.backward()
            optimizer.step()
            total += float(loss.item()) * len(batch)
        net.eval()
        with torch.no_grad():
            logits = net(val_x.permute(0, 2, 1))
            acc = float((logits.argmax(dim=1) == val_y).float().mean())
        print(f"  epoch {epoch + 1:02d}/{epochs}: loss={total / len(train_x):.4f} val_acc={acc:.3f}")
        if acc >= best_acc:
            best_acc = acc
            best_state = {k: v.detach().clone() for k, v in net.state_dict().items()}
    net.load_state_dict(best_state)
    print(f"  best val_acc={best_acc:.3f}")
    return net


@torch.no_grad()
def calibrate(net: CompactNet, samples: np.ndarray) -> dict[str, float]:
    net.eval()
    convs = [net.conv1, net.conv2, net.conv3, net.conv4]
    inputs_max = [0.0] * len(convs)
    outputs_max = [0.0] * len(convs)
    hooks = []
    for index, conv in enumerate(convs):
        def pre_hook(_module, args, index=index):
            inputs_max[index] = max(inputs_max[index], float(args[0].abs().max()))

        def post_hook(_module, _args, output, index=index):
            # The Rust graph applies ReLU before requantising to int8, so the
            # calibration range must be measured on non-negative activations.
            outputs_max[index] = max(
                outputs_max[index], float(output.clamp(min=0.0).abs().max())
            )

        hooks.append(conv.register_forward_pre_hook(pre_hook))
        hooks.append(conv.register_forward_hook(post_hook))
    # Stride across the whole set so every class contributes to the ranges.
    count = min(len(samples), 600)
    if count == 0:
        raise RuntimeError("calibration set is empty")
    indices = np.linspace(0, len(samples) - 1, count).round().astype(np.int64)
    for start in range(0, count, 24):
        batch = samples[indices[start : start + 24]]
        net(torch.from_numpy(batch.astype(np.float32) / 127.0).permute(0, 2, 1))
    for hook in hooks:
        hook.remove()
    # First layer input is the raw PCEN range. Every following layer consumes
    # the previous layer's quantised output, so its input scale must equal the
    # previous output scale rather than a separately measured activation range.
    input_scales = [1.0 / 127.0]
    output_scales = [max(value, 1e-4) / 127.0 for value in outputs_max]
    input_scales.extend(output_scales[:-1])
    return {"inputs": input_scales, "outputs": output_scales}


def rust_f32(value: float) -> str:
    text = np.format_float_positional(np.float32(value), unique=True, trim="-")
    return text if "." in text or "e" in text.lower() else text + ".0"


def rust_i8(values: np.ndarray) -> str:
    flat = values.reshape(-1).astype(np.int64)
    return "&[" + ",".join(str(int(v)) for v in flat) + "]"


def rust_i32(values: np.ndarray) -> str:
    return "&[" + ",".join(str(int(v)) for v in values.reshape(-1)) + "]"


def quantize_net(net: CompactNet, calibration: dict[str, float]) -> dict:
    convs = [net.conv1, net.conv2, net.conv3, net.conv4]
    layers = []
    for index, conv in enumerate(convs):
        weight = conv.weight.detach().numpy()
        bias = conv.bias.detach().numpy()
        in_scale = calibration["inputs"][index]
        out_scale = calibration["outputs"][index]
        w_scale = float(np.max(np.abs(weight))) / 127.0 or 1e-8
        w_q = np.clip(np.round(weight / w_scale), -127, 127).astype(np.int8)
        bias_q = np.round(bias / (in_scale * w_scale)).astype(np.int32)
        layers.append(
            {
                "weights": w_q,
                "bias": bias_q,
                "in_scale": in_scale,
                "w_scale": w_scale,
                "out_scale": out_scale,
            }
        )
    fc_w = net.fc.weight.detach().numpy().astype(np.float32)
    fc_b = net.fc.bias.detach().numpy().astype(np.float32)
    return {"layers": layers, "fc_w": fc_w, "fc_b": fc_b}


def export(name: str, net: CompactNet, quant: dict, labels: list[str]) -> str:
    prefix = name.upper()
    channels = net.channels
    lines = [f"pub const {prefix}_CHANNELS: [usize; 5] = [{channels[0]},{channels[1]},{channels[2]},{channels[3]},{channels[4]}];"]
    lines.append(f"pub const {prefix}_KERNELS: [usize; 4] = [3,3,3,3];")
    lines.append(f"pub const {prefix}_STRIDES: [usize; 4] = [1,2,2,2];")
    lines.append(f"pub const {prefix}_WEIGHTS: [&[i8]; 4] = [")
    for layer in quant["layers"]:
        lines.append(f"    {rust_i8(layer['weights'])},")
    lines.append("];")
    lines.append(f"pub const {prefix}_BIASES: [&[i32]; 4] = [")
    for layer in quant["layers"]:
        lines.append(f"    {rust_i32(layer['bias'])},")
    lines.append("];")
    lines.append(
        f"pub const {prefix}_IN_SCALES: [f32; 4] = ["
        + ",".join(rust_f32(layer['in_scale']) for layer in quant["layers"])
        + "];"
    )
    lines.append(
        f"pub const {prefix}_W_SCALES: [f32; 4] = ["
        + ",".join(rust_f32(layer['w_scale']) for layer in quant["layers"])
        + "];"
    )
    lines.append(
        f"pub const {prefix}_OUT_SCALES: [f32; 4] = ["
        + ",".join(rust_f32(layer['out_scale']) for layer in quant["layers"])
        + "];"
    )
    lines.append(
        f"pub const {prefix}_FC_WEIGHTS: [f32; {quant['fc_w'].size}] = ["
        + ",".join(rust_f32(value) for value in quant["fc_w"].reshape(-1))
        + "];"
    )
    lines.append(
        f"pub const {prefix}_FC_BIAS: [f32; {quant['fc_b'].size}] = ["
        + ",".join(rust_f32(value) for value in quant["fc_b"].reshape(-1))
        + "];"
    )
    if prefix == "WAKE":
        lines.append("#[allow(dead_code)]")
    lines.append(f"pub const {prefix}_LABELS: [&str; {len(labels)}] = [")
    for label in labels:
        lines.append(f'    "{label}",')
    lines.append("];")
    return "\n".join(lines)


def main() -> None:
    parser = argparse.ArgumentParser()
    parser.add_argument("--epochs", type=int, default=18)
    parser.add_argument("--seed", type=int, default=20261115)
    parser.add_argument("--out", type=Path, default=ROOT / "core_logic" / "src" / "kws_weights.rs")
    parser.add_argument("--reuse", action="store_true", help="reuse cached feature arrays")
    args = parser.parse_args()

    global WORK_DIR
    WORK_DIR = Path("/tmp/kws_train")
    WORK_DIR.mkdir(parents=True, exist_ok=True)
    rng = random.Random(args.seed)

    wake_cache = WORK_DIR / "wake_dataset_v2.npz"
    command_cache = WORK_DIR / "command_dataset.npz"
    reuse = args.reuse and wake_cache.exists() and command_cache.exists()
    if reuse:
        wake_data = np.load(wake_cache)
        command_data = np.load(command_cache)
        reuse = (
            int(wake_data.get("version", -1)) == DATASET_VERSION
            and int(command_data.get("version", -1)) == DATASET_VERSION
            and int(wake_data.get("seed", -1)) == args.seed
            and int(command_data.get("seed", -1)) == args.seed
            and "groups" in wake_data
            and "groups" in command_data
        )
    if reuse:
        wake_x, wake_y = wake_data["x"], wake_data["y"]
        wake_groups = wake_data["groups"]
        command_x, command_y = command_data["x"], command_data["y"]
        command_groups = command_data["groups"]
    else:
        if wake_cache.exists() or command_cache.exists():
            try:
                wake_data.close()
                command_data.close()
            except NameError:
                pass
        print("building command dataset ...")
        command_x, command_y, command_groups = build_command_set(rng)
        np.savez_compressed(
            command_cache,
            x=command_x,
            y=command_y,
            groups=command_groups,
            version=DATASET_VERSION,
            seed=args.seed,
        )
        print("building wake-word dataset ...")
        wake_x, wake_y, wake_groups = build_wake_set(rng)
        np.savez_compressed(
            wake_cache,
            x=wake_x,
            y=wake_y,
            groups=wake_groups,
            version=DATASET_VERSION,
            seed=args.seed,
        )

    print(f"wake samples: {wake_x.shape}, positives: {int(wake_y.sum())}")
    print(f"command samples: {command_x.shape}, classes: {len(COMMAND_LABELS) + 1}")

    print("training WakeNet ...")
    wake_net = train_net(
        wake_x, wake_y, wake_groups, [40, 16, 24, 32, 32], 2, args.epochs, args.seed
    )
    print("training CommandNet ...")
    command_net = train_net(
        command_x,
        command_y,
        command_groups,
        [40, 28, 40, 56, 64],
        len(COMMAND_LABELS) + 1,
        args.epochs,
        args.seed + 1,
    )

    wake_cal = calibrate(wake_net, wake_x)
    command_cal = calibrate(command_net, command_x)
    torch.save(wake_net.state_dict(), WORK_DIR / "wake_net.pt")
    torch.save(command_net.state_dict(), WORK_DIR / "command_net.pt")
    wake_quant = quantize_net(wake_net, wake_cal)
    command_quant = quantize_net(command_net, command_cal)
    for name, quant in (("WAKE", wake_quant), ("COMMAND", command_quant)):
        layers = quant["layers"]
        chain_ok = all(
            abs(layers[index]["in_scale"] - layers[index - 1]["out_scale"]) < 1.0e-6
            for index in range(1, len(layers))
        )
        print(f"{name} scale chain: in[i]==out[i-1] -> {chain_ok}")
        if not chain_ok:
            raise RuntimeError(f"{name} scale chain is inconsistent")
    np.savez(
        WORK_DIR / "command_quant.npz",
        **{f"w{index}": layer["weights"] for index, layer in enumerate(command_quant["layers"])},
        fc_w=command_quant["fc_w"],
        fc_b=command_quant["fc_b"],
    )
    header = (
        "// Auto-generated by tools/train_kws.py. Do not edit by hand.\n"
        "// Quantised int8 weights for the «Синоптик» wake word and station commands.\n\n"
    )
    body = export("WAKE", wake_net, wake_quant, ["background", "wake_word"]) + "\n\n"
    body += export("COMMAND", command_net, command_quant, COMMAND_LABELS + ["unknown"])
    args.out.write_text(header + body + "\n", encoding="utf-8")
    print(f"wrote {args.out} ({args.out.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
