#!/usr/bin/env python3
"""mic_check.py — проверка микрофона ESP32-S3: запись -> WAV -> воспроизведение.

Прошивка (PCM_SERIAL=true) шлёт пакеты:
    b"PCMB" + seq(u32 le) + len(u16 le) + PCM i16 le mono 16 кГц (len=640)

Запуск:
    python3 mic_check.py
    python3 mic_check.py --seconds 8 --out /tmp/mic.wav
"""
import argparse, glob, shutil, struct, subprocess, time, wave
from pathlib import Path
import serial

MAGIC, HDR, PAYLOAD, SR = b"PCMB", 10, 640, 16_000
SKIP_SEC = 1.0  # отбрасываем стартовый переходный процесс


def open_port(port, baud):
    ser = serial.Serial()
    ser.port, ser.baudrate, ser.timeout = port, baud, 0.2
    ser.dtr = False
    ser.rts = False
    ser.open()
    time.sleep(0.15)
    ser.reset_input_buffer()
    return ser


def find_stream(ser, seconds=3.0):
    buf = bytearray()
    t0 = time.time()
    while time.time() - t0 < seconds:
        chunk = ser.read(4096)
        if chunk:
            buf.extend(chunk)
            i = buf.find(MAGIC)
            if i != -1 and len(buf) >= i + HDR:
                _, length = struct.unpack_from("<IH", buf, i + 4)
                if length == PAYLOAD:
                    return bytes(buf[i:])
        if len(buf) > 1_000_000:
            del buf[:-65_536]
    return None


def record(ser, initial, seconds):
    buf = bytearray(initial)
    payloads, got, target = [], 0, int(seconds * SR * 2)
    last_seq, lost, packets = None, 0, 0
    last_data = time.time()
    try:
        while got < target:
            chunk = ser.read(4096)
            now = time.time()
            if chunk:
                last_data = now
                buf.extend(chunk)
            elif now - last_data > 3.0:
                print("\nпоток пропал, останавливаюсь")
                break
            while True:
                i = buf.find(MAGIC)
                if i == -1:
                    if len(buf) > 3:
                        del buf[:-3]
                    break
                if i > 0:
                    del buf[:i]
                if len(buf) < HDR:
                    break
                seq, length = struct.unpack_from("<IH", buf, 4)
                if length != PAYLOAD:
                    del buf[:4]
                    continue
                if len(buf) < HDR + length:
                    break
                payloads.append(bytes(buf[HDR:HDR + length]))
                del buf[:HDR + length]
                if last_seq is not None:
                    d = (seq - last_seq) & 0xFFFFFFFF
                    if d > 1:
                        lost += d - 1
                last_seq = seq
                packets += 1
                got += length
                print(f"\rзапись: {got / (SR * 2):4.1f} / {seconds:.0f} с", end="", flush=True)
    except KeyboardInterrupt:
        print("\nостановлено")
    print()
    return b"".join(payloads), packets, lost


def play(path):
    for player in ("paplay", "aplay", "ffplay"):
        exe = shutil.which(player)
        if exe:
            cmd = [exe, str(path)]
            if player == "ffplay":
                cmd = [exe, "-nodisp", "-autoexit", "-loglevel", "quiet", str(path)]
            subprocess.run(cmd)
            return
    print("нет плеера: установи pulseaudio-utils / alsa-utils / ffmpeg")


def main():
    ap = argparse.ArgumentParser()
    ap.add_argument("--port", default=None)
    ap.add_argument("--baud", type=int, default=921_600)
    ap.add_argument("--seconds", type=float, default=6.0)
    ap.add_argument("--out", default="/tmp/mic_check.wav")
    args = ap.parse_args()

    ports = [args.port] if args.port else sorted(
        glob.glob("/dev/ttyACM*") + glob.glob("/dev/ttyUSB*"))
    if not ports:
        print("нет /dev/ttyACM* / /dev/ttyUSB*")
        return 1

    for port in ports:
        try:
            ser = open_port(port, args.baud)
        except Exception as e:
            print(f"{port}: не открывается ({e})")
            continue
        try:
            print(f"{port} @ {args.baud}: ищу поток...")
            initial = find_stream(ser)
            if initial is None:
                print("  PCMB не найден (прошивка не в PCM-режиме?)")
                continue
            print(f"говорите в микрофон, запись {args.seconds:.0f} с")
            pcm, packets, lost = record(ser, initial, args.seconds)
        finally:
            ser.close()
        if not pcm:
            print("ничего не записано")
            return 2
        skip = int(SKIP_SEC * SR) * 2
        if len(pcm) > skip:
            pcm = pcm[skip:]
        out = Path(args.out)
        with wave.open(str(out), "wb") as w:
            w.setnchannels(1); w.setsampwidth(2); w.setframerate(SR)
            w.writeframes(pcm)
        print(f"сохранено: {out} ({len(pcm) / 2 / SR:.1f} с, пакетов {packets}, потеряно {lost})")
        print("воспроизвожу...")
        play(out)
        return 0
    print("ни на одном порту не найден PCM-поток")
    return 2


if __name__ == "__main__":
    raise SystemExit(main())
