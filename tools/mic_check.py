#!/usr/bin/env python3
"""Record a short WAV from the ESP32-S3 INMP441 PCM stream.

The firmware starts in recognition mode, so the script sends `p` to switch to
PCM dump, captures `b"PCMB" + seq(u32le) + len(u16le) + i16le` frames, drops
the first second and restores recognition mode with `r` on exit.

    python3 tools/mic_check.py --seconds 8 --out /tmp/mic_check.wav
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
    transfer_rate,
    write_wav,
)


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--port", default=None, help="serial port (auto-detect by default)")
    parser.add_argument("--baud", type=int, default=BAUD)
    parser.add_argument("--seconds", type=float, default=6.0, help="capture duration")
    parser.add_argument("--out", type=Path, default=Path("/tmp/mic_check.wav"))
    parser.add_argument(
        "--play-gain",
        type=float,
        default=4.0,
        help="playback gain only; the WAV file stays unamplified",
    )
    args = parser.parse_args()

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
            pcm = capture_seconds(ser, reader, args.seconds)
        except (CaptureError, serial.SerialException, OSError) as error:
            last_error = f"{port}: {error}"
            print(last_error, file=sys.stderr)
            continue
        finally:
            if ser is not None and ser.is_open:
                try:
                    send_mode(ser, b"r")
                finally:
                    ser.close()

        payload = drop_first_second(pcm)
        if not payload:
            print(f"{port}: записано слишком мало данных", file=sys.stderr)
            return 2
        write_wav(args.out, payload)
        duration = len(payload) / 2 / SAMPLE_RATE
        rate = transfer_rate(len(pcm), reader.packets, args.seconds)
        print(
            f"пакетов={reader.packets} потеряно={reader.lost} "
            f"длительность={duration:.2f}с байт/с={rate:.0f}"
        )
        print(f"сохранено: {args.out}")
        print("воспроизвожу...")
        play_wav(args.out, args.play_gain)
        return 0

    print(f"PCMB не найден: {last_error}", file=sys.stderr)
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
