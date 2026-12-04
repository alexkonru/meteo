#!/usr/bin/env python3
"""Build the two-voice IMA ADPCM voice pack for the S3 weather station.

The synthesis half is intentionally lazy: `--pack-only` works on a machine
without Silero/torch as long as `cache_16k/` already contains the WAV files.
"""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import shutil
import struct
import subprocess
import sys
import wave
from pathlib import Path

ROOT = Path(__file__).resolve().parent
CACHE_DIR = ROOT / "cache_16k"
PACK_PATH = ROOT / "voice_pack.bin"
SAMPLE_RATE = 16_000
CLIP_COUNT = 139
VOICE_COUNT = 2
MAX_PACK_BYTES = 4_587_520
CACHE_VERSION = "mvp1-16k-ima-v2"
EDGE_FADE_SECONDS = 0.006

VOICES = {
    "voice_1_eugene": {
        "speaker": "eugene",
        "index": 0,
    },
    "voice_3_kseniya": {
        "speaker": "kseniya",
        "index": 1,
    },
}

CLIPS = [
    (0, "LeadOutdoor", "Температура на улице"),
    (1, "LeadFeels", "По ощущениям"),
    (2, "LeadWind", "Ветер"),
    (3, "WindCalm", "Ветер стих"),
    (4, "LeadIndoor", "Температура в помещении"),
    (5, "LeadHumidity", "Влажность в помещении"),
    (6, "LeadPressure", "Атмосферное давление"),
    (7, "LeadHoliday", "Сегодня отмечается"),
    (8, "WeatherClear", "Ясно"),
    (9, "WeatherMostlyClear", "Преимущественно ясно"),
    (10, "WeatherPartlyCloudy", "Облачно с прояснениями"),
    (11, "WeatherOvercast", "Пасмурно"),
    (12, "WeatherFog", "Туман"),
    (13, "WeatherDrizzle", "Морось"),
    (14, "WeatherRain", "Дождь"),
    (15, "WeatherFreezingRain", "Ледяной дождь"),
    (16, "WeatherSnow", "Снег"),
    (17, "WeatherSnowGrains", "Снежные зёрна"),
    (18, "WeatherRainShowers", "Ливневый дождь"),
    (19, "WeatherSnowShowers", "Снегопад"),
    (20, "WeatherThunderstorm", "Гроза"),
    (21, "ClimateDry", "Воздух сухой"),
    (22, "ClimateComfort", "Влажность комфортная"),
    (23, "ClimateHumid", "Воздух влажный"),
    (24, "TrendRising", "Давление растёт"),
    (25, "TrendFalling", "Давление падает"),
    (26, "TrendSteady", "Давление стабильно"),
    (27, "SignPlus", "плюс"),
    (28, "SignMinus", "минус"),
    (29, "Num0", "ноль"),
    (30, "Num1M", "один"),
    (31, "Num1F", "одна"),
    (32, "Num2M", "два"),
    (33, "Num2F", "две"),
    (34, "Num3", "три"),
    (35, "Num4", "четыре"),
    (36, "Num5", "пять"),
    (37, "Num6", "шесть"),
    (38, "Num7", "семь"),
    (39, "Num8", "восемь"),
    (40, "Num9", "девять"),
    (41, "Num10", "десять"),
    (42, "Num11", "одиннадцать"),
    (43, "Num12", "двенадцать"),
    (44, "Num13", "тринадцать"),
    (45, "Num14", "четырнадцать"),
    (46, "Num15", "пятнадцать"),
    (47, "Num16", "шестнадцать"),
    (48, "Num17", "семнадцать"),
    (49, "Num18", "восемнадцать"),
    (50, "Num19", "девятнадцать"),
    (51, "Num20", "двадцать"),
    (52, "Num30", "тридцать"),
    (53, "Num40", "сорок"),
    (54, "Num50", "пятьдесят"),
    (55, "Num60", "шестьдесят"),
    (56, "Num70", "семьдесят"),
    (57, "Num80", "восемьдесят"),
    (58, "Num90", "девяносто"),
    (59, "Num100", "сто"),
    (60, "Num200", "двести"),
    (61, "Num300", "триста"),
    (62, "Num400", "четыреста"),
    (63, "Num500", "пятьсот"),
    (64, "Num600", "шестьсот"),
    (65, "Num700", "семьсот"),
    (66, "Num800", "восемьсот"),
    (67, "Num900", "девятьсот"),
    (68, "Thou1", "тысяча"),
    (69, "Thou2_4", "тысячи"),
    (70, "Thou5_0", "тысяч"),
    (71, "FracWhole1", "целая"),
    (72, "FracWholeMany", "целых"),
    (73, "FracTenth1", "десятая"),
    (74, "FracTenthMany", "десятых"),
    (75, "UnitDeg1", "градус"),
    (76, "UnitDeg2_4", "градуса"),
    (77, "UnitDeg5_0", "градусов"),
    (78, "UnitPct1", "процент"),
    (79, "UnitPct2_4", "процента"),
    (80, "UnitPct5_0", "процентов"),
    (81, "UnitMs1", "метр в секунду"),
    (82, "UnitMs2_4", "метра в секунду"),
    (83, "UnitMs5_0", "метров в секунду"),
    (84, "UnitKmh1", "километр в час"),
    (85, "UnitKmh2_4", "километра в час"),
    (86, "UnitKmh5_0", "километров в час"),
    (87, "UnitPa1", "паскаль"),
    (88, "UnitPa2_4", "паскаля"),
    (89, "UnitPa5_0", "паскалей"),
    (90, "UnitHpa1", "гектопаскаль"),
    (91, "UnitHpa2_4", "гектопаскаля"),
    (92, "UnitHpa5_0", "гектопаскалей"),
    (93, "UnitKpa1", "килопаскаль"),
    (94, "UnitKpa2_4", "килопаскаля"),
    (95, "UnitKpa5_0", "килопаскалей"),
    (96, "UnitMmhg1", "миллиметр ртутного столба"),
    (97, "UnitMmhg2_4", "миллиметра ртутного столба"),
    (98, "UnitMmhg5_0", "миллиметров ртутного столба"),
    (99, "HolNewYear", "Новый год"),
    (100, "HolChristmas", "Рождество Христово"),
    (101, "HolOldNewYear", "Старый Новый год"),
    (102, "HolEpiphany", "Крещение Господне"),
    (103, "HolStudentsDay", "День российского студенчества"),
    (104, "HolWinterSports", "День зимних видов спорта"),
    (105, "HolDefenderDay", "День защитника Отечества"),
    (106, "HolWomensDay", "Международный женский день"),
    (107, "HolCosmonautics", "День космонавтики"),
    (108, "HolLabourDay", "Праздник Весны и Труда"),
    (109, "HolRadioDay", "День радио"),
    (110, "HolVictoryDay", "День Победы"),
    (111, "HolRussiaDay", "День России"),
    (112, "HolRemembranceDay", "День памяти и скорби"),
    (113, "HolIvanKupala", "День Ивана Купалы"),
    (114, "HolFamilyDay", "День семьи, любви и верности"),
    (115, "HolDachaDay", "День дачника"),
    (116, "HolAirborneDay", "День Воздушно-десантных войск"),
    (117, "HolFlagDay", "День Государственного флага Российской Федерации"),
    (118, "HolKnowledgeDay", "День знаний"),
    (119, "HolElderlyDay", "День пожилых людей"),
    (120, "HolTeachersDay", "День учителя"),
    (121, "HolUnityDay", "День народного единства"),
    (122, "HolMissileForces", "День ракетных войск и артиллерии"),
    (123, "HolPermKraiDay", "День рождения Пермского края"),
    (124, "HolConstitutionDay", "День Конституции Российской Федерации"),
    (125, "HolPowerEngineerDay", "День энергетика"),
    (126, "HolWorldSnowDay", "Всемирный день снега"),
    (127, "HolMaslenitsa", "Масленица"),
    (128, "HolForgivenessSunday", "Прощёное воскресенье"),
    (129, "HolPalmSunday", "Вербное воскресенье"),
    (130, "HolEaster", "Пасха"),
    (131, "HolRadonitsa", "Радоница"),
    (132, "HolTrinity", "Троица"),
    (133, "HolNavyDay", "День Военно-Морского Флота"),
    (134, "HolSportsDay", "День физкультурника"),
    (135, "HolBuildersDay", "День строителя"),
    (136, "HolProgrammersDay", "День программиста"),
    (137, "HolFathersDay", "День отца"),
    (138, "HolMothersDay", "День матери"),
]

assert len(CLIPS) == CLIP_COUNT
assert [clip_id for clip_id, _, _ in CLIPS] == list(range(CLIP_COUNT))

STEP_TABLE = [
    7, 8, 9, 10, 11, 12, 13, 14, 16, 17, 19, 21, 23, 25, 28, 31, 34, 37, 41,
    45, 50, 55, 60, 66, 73, 80, 88, 97, 107, 118, 130, 143, 157, 173, 190,
    209, 230, 253, 279, 307, 337, 371, 408, 449, 494, 544, 598, 658, 724,
    796, 876, 963, 1060, 1166, 1282, 1411, 1552, 1707, 1878, 2066, 2272,
    2499, 2749, 3024, 3327, 3660, 4026, 4428, 4871, 5358, 5894, 6484, 7132,
    7845, 8630, 9493, 10442, 11487, 12635, 13899, 15289, 16818, 18500,
    20350, 22385, 24623, 27086, 29794, 32767,
]
INDEX_TABLE = [-1, -1, -1, -1, 2, 4, 6, 8, -1, -1, -1, -1, 2, 4, 6, 8]


def snake(name: str) -> str:
    return re.sub(r"(?<!^)(?=[A-Z])", "_", name).lower()


def clip_filename(clip_id: int, name: str) -> str:
    return f"{clip_id:03d}_{snake(name)}.wav"


def cache_key(text: str, cfg: dict) -> str:
    raw = json.dumps(
        {
            "version": CACHE_VERSION,
            "text": " ".join(text.replace("—", "-").replace("–", "-").split()),
            "speaker": cfg["speaker"],
        },
        ensure_ascii=False,
        sort_keys=True,
    )
    return hashlib.sha256(raw.encode("utf-8")).hexdigest()


def load_cache(voice_dir: Path) -> dict[str, str]:
    path = voice_dir / "cache.json"
    if not path.exists():
        return {}
    try:
        return json.loads(path.read_text(encoding="utf-8"))
    except (OSError, json.JSONDecodeError):
        return {}


def save_cache(voice_dir: Path, cache: dict[str, str]) -> None:
    path = voice_dir / "cache.json"
    path.write_text(
        json.dumps(cache, ensure_ascii=False, indent=2, sort_keys=True),
        encoding="utf-8",
    )


def _postprocess(raw_wav: Path, out_wav: Path) -> None:
    fade = f"{EDGE_FADE_SECONDS:.3f}"
    filters = [
        "silenceremove=start_periods=1:start_silence=0.015:start_threshold=-46dB",
        "areverse",
        "silenceremove=start_periods=1:start_silence=0.02:start_threshold=-46dB",
        "areverse",
        "dynaudnorm=f=150:g=5:p=0.7:m=6.0",
        f"afade=t=in:st=0:d={fade}",
        "areverse",
        f"afade=t=in:st=0:d={fade}",
        "areverse",
    ]
    subprocess.run(
        [
            "ffmpeg",
            "-y",
            "-loglevel",
            "error",
            "-i",
            str(raw_wav),
            "-af",
            ",".join(filters),
            "-ar",
            str(SAMPLE_RATE),
            "-ac",
            "1",
            "-sample_fmt",
            "s16",
            str(out_wav),
        ],
        check=True,
    )


def _synth_one(text: str, cfg: dict, model, out_wav: Path) -> None:
    import soundfile as sf
    import torch

    clean = text.replace("—", "-").replace("–", "-").strip()
    audio = model.apply_tts(
        text=clean,
        speaker=cfg["speaker"],
        sample_rate=48_000,
        put_accent=True,
        put_yo=True,
    )
    if isinstance(audio, list):
        audio = torch.cat(audio)
    raw_wav = out_wav.with_suffix(".raw.wav")
    sf.write(raw_wav, audio.squeeze().numpy(), samplerate=48_000, subtype="PCM_16")
    try:
        _postprocess(raw_wav, out_wav)
    finally:
        raw_wav.unlink(missing_ok=True)


def reprocess_cached() -> None:
    """Re-apply leveling and edge fades to an existing cache without Silero."""
    for voice_id in VOICES:
        voice_dir = CACHE_DIR / voice_id
        if not voice_dir.is_dir():
            continue
        print(f"[{voice_id}] reprocess")
        for clip_id, name, _ in CLIPS:
            path = voice_dir / clip_filename(clip_id, name)
            if not path.exists():
                continue
            tmp = path.with_suffix(".reprocess.wav")
            try:
                _postprocess(path, tmp)
                tmp.replace(path)
            finally:
                tmp.unlink(missing_ok=True)


def synthesize(force: bool) -> None:
    try:
        from silero import silero_tts
        import torch
    except ImportError as error:
        raise SystemExit(
            "Silero/torch не установлены; используйте --pack-only с готовым кэшем"
        ) from error

    torch.set_num_threads(2)
    print("Загружаю Silero TTS v5_5_ru...")
    model, _ = silero_tts(language="ru", speaker="v5_5_ru")
    model.to(torch.device("cpu"))

    for voice_id, cfg in VOICES.items():
        voice_dir = CACHE_DIR / voice_id
        voice_dir.mkdir(parents=True, exist_ok=True)
        cache = load_cache(voice_dir)
        print(f"[{voice_id}]")
        for clip_id, name, text in CLIPS:
            filename = clip_filename(clip_id, name)
            path = voice_dir / filename
            key = cache_key(text, cfg)
            if not force and path.exists() and cache.get(filename) == key:
                continue
            print(f"  {filename}")
            _synth_one(text, cfg, model, path)
            cache[filename] = key
            save_cache(voice_dir, cache)


def read_pcm(path: Path) -> list[int]:
    with wave.open(str(path), "rb") as wav:
        if wav.getnchannels() != 1:
            raise ValueError(f"{path}: expected mono, got {wav.getnchannels()} channels")
        if wav.getsampwidth() != 2:
            raise ValueError(f"{path}: expected 16-bit PCM")
        if wav.getframerate() != SAMPLE_RATE:
            raise ValueError(
                f"{path}: expected {SAMPLE_RATE} Hz, got {wav.getframerate()} Hz"
            )
        raw = wav.readframes(wav.getnframes())
    if len(raw) % 2:
        raise ValueError(f"{path}: truncated sample")
    return list(struct.unpack(f"<{len(raw) // 2}h", raw))


def encode_ima(samples: list[int]) -> bytes:
    if not samples:
        return struct.pack("<hBB", 0, 0, 0)
    if len(samples) % 2:
        samples = samples + [0]

    predictor = int(samples[0])
    index = 0
    nibbles: list[int] = []
    for sample in samples[1:]:
        step = STEP_TABLE[index]
        diff = sample - predictor
        nibble = 8 if diff < 0 else 0
        if diff < 0:
            diff = -diff
        delta = step >> 3
        if diff >= step:
            nibble |= 4
            diff -= step
            delta += step
        if diff >= step >> 1:
            nibble |= 2
            diff -= step >> 1
            delta += step >> 1
        if diff >= step >> 2:
            nibble |= 1
            delta += step >> 2
        predictor = predictor - delta if nibble & 8 else predictor + delta
        predictor = max(-32_768, min(32_767, predictor))
        index = max(0, min(88, index + INDEX_TABLE[nibble]))
        nibbles.append(nibble)

    out = bytearray(struct.pack("<hBB", int(samples[0]), 0, 0))
    for i in range(0, len(nibbles), 2):
        low = nibbles[i]
        high = nibbles[i + 1] if i + 1 < len(nibbles) else 0
        out.append(low | (high << 4))
    return bytes(out)


def pack() -> None:
    voice_audio: dict[int, list[bytes]] = {}
    for voice_id, cfg in VOICES.items():
        voice_dir = CACHE_DIR / voice_id
        encoded: list[bytes] = []
        missing: list[str] = []
        for clip_id, name, _ in CLIPS:
            path = voice_dir / clip_filename(clip_id, name)
            if not path.exists():
                missing.append(str(path))
                continue
            encoded.append(encode_ima(read_pcm(path)))
        if missing:
            preview = "\n  ".join(missing[:8])
            raise SystemExit(
                f"{voice_id}: не хватает {len(missing)} WAV-файлов:\n  {preview}"
            )
        voice_audio[cfg["index"]] = encoded

    header_len = 16
    index_len = VOICE_COUNT * CLIP_COUNT * 8
    offset = header_len + index_len
    index = bytearray()
    payload = bytearray()
    for voice_index in range(VOICE_COUNT):
        for clip in voice_audio[voice_index]:
            index.extend(struct.pack("<II", offset, len(clip)))
            payload.extend(clip)
            offset += len(clip)

    total_size = header_len + index_len + len(payload)
    if total_size > MAX_PACK_BYTES:
        raise SystemExit(
            f"voice_pack.bin: {total_size} B > {MAX_PACK_BYTES} B limit"
        )

    header = struct.pack(
        "<4sHBBII",
        b"MVP1",
        1,
        VOICE_COUNT,
        CLIP_COUNT,
        SAMPLE_RATE,
        total_size,
    )
    assert len(header) == header_len
    PACK_PATH.write_bytes(header + index + payload)
    print(f"Готово: {PACK_PATH} ({total_size} B, {total_size / 1024:.1f} KiB)")


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--pack-only",
        action="store_true",
        help="не синтезировать, только упаковать готовый cache_16k",
    )
    parser.add_argument(
        "--force",
        action="store_true",
        help="перегенерировать все WAV независимо от кэша",
    )
    parser.add_argument(
        "--reprocess",
        action="store_true",
        help="заново применить громкость и fade к готовым WAV из cache_16k",
    )
    args = parser.parse_args()

    for tool in ("ffmpeg",):
        if (not args.pack_only or args.reprocess) and shutil.which(tool) is None:
            raise SystemExit(f"не найден {tool}")

    if args.reprocess:
        reprocess_cached()
    if not args.pack_only:
        synthesize(args.force)
    pack()


if __name__ == "__main__":
    main()
