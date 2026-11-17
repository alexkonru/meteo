#!/usr/bin/env python3
"""Record live wake-word positives or background noise from the board.

Positives go to `audio/live_wake/wake_NNN.wav`, noise to
`audio/live_noise/noise_NNN.wav`. Each take asks for PCM mode, records the
requested duration plus one discarded transient second, and restores
recognition mode when the session ends.
"""
from __future__ import annotations

import argparse
import sys
from pathlib import Path

import serial

from pcm_capture import (
    BAUD,
    SAMPLE_RATE,
    CaptureError,
    PcmReader,
    candidate_ports,
    capture_seconds,
    drop_first_second,
    open_serial,
    play_wav,
    send_mode,
    signal_stats,
    transfer_rate,
    write_wav,
)

ROOT = Path(__file__).resolve().parent.parent
DEFAULT_POSITIVE_DIR = ROOT / "audio" / "live_wake"
DEFAULT_NOISE_DIR = ROOT / "audio" / "live_noise"


def next_index(directory: Path, prefix: str) -> int:
    indexes = []
    for path in directory.glob(f"{prefix}_*.wav"):
        try:
            indexes.append(int(path.stem.rsplit("_", 1)[1]))
        except (IndexError, ValueError):
            continue
    return max(indexes, default=-1) + 1


def record_one(ser: serial.Serial, reader: PcmReader, seconds: float) -> bytes:
    pcm = capture_seconds(ser, reader, seconds + 1.0)
    return drop_first_second(pcm)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", default=None)
    parser.add_argument("--baud", type=int, default=BAUD)
    parser.add_argument("--count", type=int, default=50)
    parser.add_argument("--seconds", type=float, default=2.0)
    parser.add_argument("--out-dir", type=Path, default=None)
    parser.add_argument("--prefix", default=None, help="filename prefix, e.g. cmd_01")
    parser.add_argument("--noise", action="store_true", help="record long background takes")
    parser.add_argument("--play", action="store_true", help="play every take")
    parser.add_argument(
        "--play-gain",
        type=float,
        default=4.0,
        help="playback gain only; WAV files stay unamplified",
    )
    parser.add_argument("--redo", action="store_true", help="allow re-recording the last take")
    args = parser.parse_args()

    output_dir = args.out_dir or (DEFAULT_NOISE_DIR if args.noise else DEFAULT_POSITIVE_DIR)
    prefix = args.prefix or ("noise" if args.noise else "wake")
    seconds = args.seconds * 6 if args.noise and args.seconds == 2.0 else args.seconds
    output_dir.mkdir(parents=True, exist_ok=True)

    ports = candidate_ports(args.port)
    if not ports:
        print("нет /dev/ttyACM* / /dev/ttyUSB*", file=sys.stderr)
        return 1

    last_error = "нет портов"
    for port in ports:
        ser = None
        try:
            ser = open_serial(port, args.baud)
            reader = PcmReader(ser)
            print(f"{port} @ {args.baud}: запрашиваю PCM-поток...")
            send_mode(ser, b"p")
            reader.wait_for_stream()
            break
        except (CaptureError, serial.SerialException, OSError) as error:
            last_error = f"{port}: {error}"
            print(last_error, file=sys.stderr)
            if ser is not None and ser.is_open:
                ser.close()
            ser = None
    if ser is None:
        print(f"PCMB не найден: {last_error}", file=sys.stderr)
        return 2

    index = next_index(output_dir, prefix)
    written = 0
    try:
        while written < args.count:
            prompt = (
                f"[{written + 1}/{args.count}] Enter — записать {seconds:.1f} с, "
                "q — выход: "
            )
            try:
                answer = input(prompt).strip().lower()
            except EOFError:
                break
            if answer == "q":
                break
            if not args.noise:
                print("  напоминание: меняйте дистанцию/громкость между дублями")

            while True:
                try:
                    pcm = record_one(ser, reader, seconds)
                except CaptureError as error:
                    print(f"  ошибка записи: {error}", file=sys.stderr)
                    break
                path = output_dir / f"{prefix}_{index:03d}.wav"
                write_wav(path, pcm)
                rate = transfer_rate(len(pcm), reader.packets, seconds)
                rms, clip_pct = signal_stats(pcm)
                print(
                    f"  записано: {path.name} "
                    f"({len(pcm) / 2 / SAMPLE_RATE:.2f} с, пакетов={reader.packets}, "
                    f"потеряно={reader.lost}, байт/с={rate:.0f}, "
                    f"rms={rms:.0f}, clip_pct={clip_pct:.2f})"
                )
                if args.play:
                    play_wav(path, args.play_gain)
                if not args.redo:
                    break
                try:
                    again = input("  Enter — оставить, r — перезаписать: ").strip().lower()
                except EOFError:
                    again = ""
                if again != "r":
                    break
            index += 1
            written += 1
            print(f"прогресс: записано {written} / {args.count}")
    except KeyboardInterrupt:
        print("\nостановлено пользователем")
    finally:
        try:
            send_mode(ser, b"r")
        finally:
            ser.close()

    print(f"итого: {written} файлов в {output_dir}")
    return 0 if written else 2


if __name__ == "__main__":
    raise SystemExit(main())
