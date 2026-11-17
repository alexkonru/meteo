#!/usr/bin/env python3
"""Shared PCM capture helpers for ESP32-S3 INMP441 recordings.

Firmware frame format (little endian):
    b"PCMB" + seq(u32) + length(u16) + mono i16 PCM (length == 640 bytes)
"""
from __future__ import annotations

import glob
import math
import struct
import subprocess
import shutil
import sys
import tempfile
import time
import wave
from pathlib import Path

import serial

MAGIC = b"PCMB"
HEADER = 10
PAYLOAD = 640
SAMPLE_RATE = 16_000
BAUD = 921_600


class CaptureError(RuntimeError):
    pass


def candidate_ports(explicit: str | None = None) -> list[str]:
    if explicit:
        return [explicit]
    return sorted(glob.glob("/dev/ttyACM*") + glob.glob("/dev/ttyUSB*"))


def open_serial(port: str, baud: int = BAUD) -> serial.Serial:
    ser = serial.Serial()
    ser.port = port
    ser.baudrate = baud
    ser.timeout = 0.2
    ser.dtr = False
    ser.rts = False
    ser.open()
    # The board may reboot when the port is opened; wait for the app to settle.
    time.sleep(2.0)
    ser.reset_input_buffer()
    return ser


def send_mode(ser: serial.Serial, mode: bytes) -> None:
    ser.write(mode)
    ser.flush()


def _diagnose(buf: bytes) -> str:
    if not buf:
        return "порт молчит: за 5 с не пришло ни одного байта"
    sample = buf[:512]
    printable = sum(32 <= byte < 127 or byte in (9, 10, 13) for byte in sample) / len(sample)
    if printable > 0.85:
        text = sample.decode("utf-8", errors="replace")
        return f"идут текстовые логи вместо PCMB:\n{text.rstrip()}"
    return f"бинарный мусор без PCMB (первые байты: {sample[:24].hex(' ')})"


class PcmReader:
    def __init__(self, ser: serial.Serial):
        self.ser = ser
        self.buffer = bytearray()
        self.last_seq: int | None = None
        self.packets = 0
        self.lost = 0

    def reset_counters(self) -> None:
        self.last_seq = None
        self.packets = 0
        self.lost = 0

    def _parse_available(self, sink: bytearray) -> None:
        while True:
            index = self.buffer.find(MAGIC)
            if index < 0:
                if len(self.buffer) > len(MAGIC) - 1:
                    del self.buffer[: -(len(MAGIC) - 1)]
                return
            if index:
                del self.buffer[:index]
            if len(self.buffer) < HEADER:
                return
            seq, length = struct.unpack_from("<IH", self.buffer, 4)
            if length != PAYLOAD:
                del self.buffer[0]
                continue
            if len(self.buffer) < HEADER + length:
                return
            sink.extend(self.buffer[HEADER : HEADER + length])
            del self.buffer[: HEADER + length]
            if self.last_seq is not None:
                delta = (seq - self.last_seq) & 0xFFFFFFFF
                if delta > 1:
                    self.lost += delta - 1
            self.last_seq = seq
            self.packets += 1

    def wait_for_stream(self, timeout: float = 5.0) -> None:
        """Wait until a complete PCMB frame is visible, keeping it for recording."""
        deadline = time.monotonic() + timeout
        seen = bytearray()
        while time.monotonic() < deadline:
            chunk = self.ser.read(4096)
            if chunk:
                self.buffer.extend(chunk)
                seen.extend(chunk)
                index = self.buffer.find(MAGIC)
                if index >= 0 and len(self.buffer) >= index + HEADER:
                    length = struct.unpack_from("<H", self.buffer, index + 8)[0]
                    if length == PAYLOAD:
                        del self.buffer[:index]
                        return
                if len(seen) > 1_000_000:
                    del seen[:-65_536]
        raise CaptureError(_diagnose(bytes(seen)))

    def read_seconds(self, seconds: float) -> bytes:
        target = int(seconds * SAMPLE_RATE * 2)
        pcm = bytearray()
        last_data = time.monotonic()
        while len(pcm) < target:
            chunk = self.ser.read(4096)
            if chunk:
                last_data = time.monotonic()
                self.buffer.extend(chunk)
                self._parse_available(pcm)
            elif time.monotonic() - last_data > 3.0:
                raise CaptureError("поток PCMB пропал во время записи")
        return bytes(pcm)


def signal_stats(pcm: bytes) -> tuple[float, float]:
    if len(pcm) < 2:
        return 0.0, 0.0
    samples = struct.unpack(f"<{len(pcm) // 2}h", pcm)
    rms = math.sqrt(sum(sample * sample for sample in samples) / len(samples))
    clipped = sum(sample >= 32_767 or sample <= -32_768 for sample in samples)
    return rms, clipped * 100.0 / len(samples)


def drop_first_second(pcm: bytes) -> bytes:
    skip = SAMPLE_RATE * 2
    return pcm[skip:] if len(pcm) > skip else b""


def write_wav(path: Path, pcm: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(path), "wb") as handle:
        handle.setnchannels(1)
        handle.setsampwidth(2)
        handle.setframerate(SAMPLE_RATE)
        handle.writeframes(pcm)


def play_wav(path: Path, gain: float = 1.0) -> None:
    play_path = path
    boosted: Path | None = None
    if gain > 1.0:
        with wave.open(str(path), "rb") as source:
            params = source.getparams()
            frames = source.readframes(source.getnframes())
        if params.sampwidth == 2 and params.nchannels == 1:
            samples = struct.unpack(f"<{len(frames) // 2}h", frames)
            amplified = [
                max(-32_768, min(32_767, int(round(sample * gain)))) for sample in samples
            ]
            boosted = Path(tempfile.mkstemp(prefix="mic_play_", suffix=".wav")[1])
            write_wav(boosted, struct.pack(f"<{len(amplified)}h", *amplified))
            play_path = boosted
    try:
        for player in ("paplay", "aplay", "ffplay"):
            executable = shutil.which(player)
            if not executable:
                continue
            if player == "ffplay":
                command = [
                    executable,
                    "-nodisp",
                    "-autoexit",
                    "-loglevel",
                    "quiet",
                    str(play_path),
                ]
            else:
                command = [executable, str(play_path)]
            subprocess.run(command, check=False)
            return
        print("нет плеера: установи pulseaudio-utils / alsa-utils / ffmpeg", file=sys.stderr)
    finally:
        if boosted is not None:
            boosted.unlink(missing_ok=True)


def transfer_rate(pcm_bytes: int, packets: int, seconds: float) -> float:
    # Include the 10-byte frame headers to match the wire rate (~32.5 kB/s).
    return (pcm_bytes + packets * HEADER) / seconds if seconds > 0 else 0.0


def capture_seconds(ser: serial.Serial, reader: PcmReader, seconds: float) -> bytes:
    # Ask for PCM mode before every take; harmless if already in it.
    send_mode(ser, b"p")
    reader.buffer.clear()
    reader.reset_counters()
    reader.wait_for_stream()
    return reader.read_seconds(seconds)
