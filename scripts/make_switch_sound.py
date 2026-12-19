#!/usr/bin/env python3
"""Генератор дефолтного звука переключения (задача T2.6).

Запуск: ``python3 -I scripts/make_switch_sound.py`` (из корня репозитория
или с явным --output).

Звук -- короткий (по умолчанию 50 мс) мягкий клик: синус базовой частоты
с приглушёнными 2-й и 3-й гармониками и экспоненциальным затуханием.
Короткая атака (1 мс) и монотонное затухание убирают щелчок на фронтах.
Выход -- 16-битный PCM mono RIFF/WAVE, читаемый paplay/pw-play/aplay.
Скрипт только читает/пишет указанные файлы, стандартная библиотека
(argparse, math, struct, wave).
"""

import argparse
import math
import struct
import sys
import wave
from pathlib import Path

SAMPLE_RATE = 44100
BYTES_PER_SAMPLE = 2


def generate_samples(
    duration_ms: int,
    freq_hz: float,
    decay_tau_ms: float,
    attack_ms: float,
) -> list[float]:
    """Мягкий клик: гармоники 1.0/0.35/0.15 с экспоненциальным затуханием."""
    total = round(SAMPLE_RATE * duration_ms / 1000)
    samples = []
    for i in range(total):
        t = i / SAMPLE_RATE
        attack = min(1.0, t / (attack_ms / 1000))
        envelope = attack * math.exp(-t / (decay_tau_ms / 1000))
        value = (
            math.sin(2 * math.pi * freq_hz * t)
            + 0.35 * math.sin(2 * math.pi * 2 * freq_hz * t)
            + 0.15 * math.sin(2 * math.pi * 3 * freq_hz * t)
        )
        samples.append(value * envelope)
    return samples


def normalize_to_pcm16(samples: list[float], peak: float) -> bytes:
    """Масштабирует сэмплы к заданному пику (0..1) и упаковывает в i16 LE."""
    loudest = max((abs(value) for value in samples), default=0.0) or 1.0
    scale = peak / loudest
    frames = bytearray()
    for value in samples:
        clamped = max(-1.0, min(1.0, value * scale))
        frames += struct.pack("<h", round(clamped * 32767))
    return bytes(frames)


def write_wav(path: Path, pcm: bytes) -> None:
    path.parent.mkdir(parents=True, exist_ok=True)
    with wave.open(str(path), "wb") as handle:
        handle.setnchannels(1)
        handle.setsampwidth(BYTES_PER_SAMPLE)
        handle.setframerate(SAMPLE_RATE)
        handle.writeframes(pcm)


def verify(path: Path, duration_ms: int) -> int:
    """Проверяет записанный файл: RIFF/WAVE, mono i16, число сэмплов."""
    with path.open("rb") as handle:
        header = handle.read(12)
    if header[0:4] != b"RIFF" or header[8:12] != b"WAVE":
        raise SystemExit(f"ПРОВЕРКА ПРОВАЛЕНА: {path} не является RIFF/WAVE")
    with wave.open(str(path), "rb") as handle:
        if handle.getnchannels() != 1 or handle.getsampwidth() != BYTES_PER_SAMPLE:
            raise SystemExit(f"ПРОВЕРКА ПРОВАЛЕНА: {path} должен быть mono i16")
        if handle.getframerate() != SAMPLE_RATE:
            raise SystemExit(f"ПРОВЕРКА ПРОВАЛЕНА: {path} должен быть {SAMPLE_RATE} Гц")
        frames = handle.getnframes()
    expected = round(SAMPLE_RATE * duration_ms / 1000)
    if frames != expected:
        raise SystemExit(f"ПРОВЕРКА ПРОВАЛЕНА: кадров {frames}, ожидалось {expected}")
    return frames


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(
        description="Генерация дефолтного звука переключения switch.wav (T2.6)"
    )
    parser.add_argument(
        "--output",
        type=Path,
        default=root / "assets" / "sounds" / "switch.wav",
        help="путь к выходному wav (по умолчанию assets/sounds/switch.wav)",
    )
    parser.add_argument("--duration-ms", type=int, default=50,
                        help="длительность клика в мс (по умолчанию 50)")
    parser.add_argument("--freq", type=float, default=1800.0,
                        help="базовая частота, Гц (по умолчанию 1800)")
    parser.add_argument("--peak", type=float, default=0.7,
                        help="пиковая амплитуда 0..1 (по умолчанию 0.7)")
    args = parser.parse_args()

    if not 0.0 < args.peak <= 1.0:
        raise SystemExit("--peak должен быть в (0, 1]")
    if args.duration_ms <= 0:
        raise SystemExit("--duration-ms должен быть положительным")

    samples = generate_samples(
        duration_ms=args.duration_ms,
        freq_hz=args.freq,
        decay_tau_ms=args.duration_ms / 4.0,
        attack_ms=1.0,
    )
    pcm = normalize_to_pcm16(samples, peak=args.peak)
    write_wav(args.output, pcm)
    frames = verify(args.output, args.duration_ms)

    size = args.output.stat().st_size
    print(f"источник: синтез {args.freq:.0f} Гц, затухание tau="
          f"{args.duration_ms / 4.0:.1f} мс, пик {args.peak:.2f}")
    print(f"итог: {args.output} ({size} байт, {frames} кадров @ {SAMPLE_RATE} Гц, "
          f"{frames * 1000 / SAMPLE_RATE:.1f} мс, mono i16)")
    print("приёмка: RIFF/WAVE mono i16 -- выполнена")
    return 0


if __name__ == "__main__":
    sys.exit(main())
