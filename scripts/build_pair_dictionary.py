#!/usr/bin/env python3
"""Генератор парного словаря ru<->en (задача T2.1, ядро паритета Caramba).

Запуск: ``python3 -I scripts/build_pair_dictionary.py`` (из корня репозитория
или с указанием путей через аргументы).

Алгоритм (уточнение Start Plan) -- ДВА направления БЕЗ обязательного
членства в противоположном словаре:

  (A) для каждого ru-слова длиной >= min_len строится латинское переложение
      таблицей йцукен (та же раскладка, что в
      crates/myswitcher-core/src/keyboard.rs): пара {ru: привет, en: ghbdtn};
  (B) для каждого en-слова длиной >= min_len строится кириллическое
      переложение: пара {ru: руддщ, en: hello}.

Гигиена алфавита (C31 из docs/audit-2026-11-13.md): слова-источники обязаны
целиком состоять из символов СВОЕЙ стороны таблицы йцукен (ru -- [а-яё],
en -- 33 символа клавиатурного ряда). render() неизвестные символы оставляет
как есть, поэтому ключ с латиницей/гомоглифами («тесc», «pаз») или en-слово
с диакритикой/моджибейком («ángel», «yöu», «öèëid») давали пары со
смешанным скриптом (ntcc->«тесc», áтпуд<->ángel) -- такие ключи и пары
отбрасываются до переложения, плюс чистота render проверяется отдельно как
страховка.

Порог веса применяется к весу слова-источника (для пересекающихся пар из
обоих направлений берётся максимальный вес). Порог 4.0 (ориентир исходного
плана) сегодня не отфильтровывает ничего (min веса ru=4.28, en=4.0), поэтому
по умолчанию поднят до 6.0 -- отсекает нижний квартиль мусорных слов.

Про en-guard: у пар направления (A) en-ключ -- намеренно НЕ словарное
английское слово (qwerty-мусор «ghbdtn»), у направления (B) ru-ключ --
намеренно не словарное русское. Движок (engine.rs::pair_dictionary_hit)
пропускает замену только для токенов, у которых НЕТ веса в словаре
собственной раскладки; реальное английское слово в en-поле пары замены не
получает. Поэтому требование «en-ключ обязан быть в en_dict» для направления
(A) невыполнимо по построению (оно отключило бы половину паритета:
ghbdtn->привет и т.д.). Опасные пары -- те, у которых МУСОРНЫЙ
слово-источник (латиница/гомоглифы/моджибейк) -- отсекаются фильтрами
алфавита выше; у выживших пар слово-источник всегда подтверждён корпусом
(ru-ключ из ru_dict для (A), en-ключ из en_dict для (B)).

Выход: компактный бинарник
    u32 LE count,
    затем записи [u8 len_ru][ru UTF-8][u8 len_en][en UTF-8][u16 LE вес],
    вес хранится с точностью до 0.01 (weight * 100).
Формат читает crates/myswitcher-core/src/pair_dictionary.rs.
"""

import argparse
import json
import sys
from pathlib import Path

# Таблица йцукен: (en, ru) -- как EN_TO_RU в crates/myswitcher-core/src/keyboard.rs.
EN_TO_RU = [
    ("`", "ё"),
    ("q", "й"),
    ("w", "ц"),
    ("e", "у"),
    ("r", "к"),
    ("t", "е"),
    ("y", "н"),
    ("u", "г"),
    ("i", "ш"),
    ("o", "щ"),
    ("p", "з"),
    ("[", "х"),
    ("]", "ъ"),
    ("a", "ф"),
    ("s", "ы"),
    ("d", "в"),
    ("f", "а"),
    ("g", "п"),
    ("h", "р"),
    ("j", "о"),
    ("k", "л"),
    ("l", "д"),
    (";", "ж"),
    ("'", "э"),
    ("z", "я"),
    ("x", "ч"),
    ("c", "с"),
    ("v", "м"),
    ("b", "и"),
    ("n", "т"),
    ("m", "ь"),
    (",", "б"),
    (".", "ю"),
]
RU_TO_EN = {ru: en for en, ru in EN_TO_RU}
EN_TO_RU_MAP = {en: ru for en, ru in EN_TO_RU}

# Алфавиты сторон таблицы йцукен. Слово-источник обязано целиком состоять из
# символов своей стороны: только тогда переложение целиком попадает в
# алфавит противоположной стороны и пара не содержит смешанного скрипта.
RU_ALPHABET = frozenset(RU_TO_EN)  # 33 строчные буквы [а-яё]
EN_ALPHABET = frozenset(EN_TO_RU_MAP)  # ` qwertyuiop[]asdfghjkl;'zxcvbnm,.

WEIGHT_SCALE = 100  # u16-вес = round(weight * 100)
MAX_RECORD_BYTES = 255  # длины полей u8


def normalize(word: str) -> str:
    """Нормализация ключа: нижний регистр + ё->е (как в загрузчике Rust)."""
    return word.lower().replace("ё", "е")


def render(word: str, table: dict) -> str:
    """Переложение посимвольно; неизвестные символы остаются как есть."""
    return "".join(table.get(ch, ch) for ch in word)


def load_words(path: Path) -> dict:
    with path.open(encoding="utf-8") as handle:
        payload = json.load(handle)
    words = payload.get("words", {})
    if not isinstance(words, dict) or not words:
        raise SystemExit(f"{path}: словарь пуст или не содержит секции 'words'")
    return words


def build_pairs(ru_words: dict, en_words: dict, min_len: int, min_weight: float):
    """Возвращает список (ru, en, вес) после порога, дедупликации и сортировки."""
    candidates = {}
    stats = {
        "ru_total": len(ru_words),
        "en_total": len(en_words),
        "ru_below_min_len": 0,
        "en_below_min_len": 0,
        "ru_below_weight": 0,
        "en_below_weight": 0,
        "ru_not_in_table": 0,
        "en_not_in_table": 0,
        "render_mixed_a": 0,
        "render_mixed_b": 0,
        "direction_a": 0,
        "direction_b": 0,
        "merged": 0,
        "identity_dropped": 0,
    }

    def put(ru: str, en: str, weight: float) -> None:
        key = (normalize(ru), normalize(en))
        if key[0] == key[1]:
            stats["identity_dropped"] += 1
            return
        existing = candidates.get(key)
        if existing is None or weight > existing[2]:
            candidates[key] = (ru, en, weight)

    for word, weight in ru_words.items():
        if len(word) < min_len:
            stats["ru_below_min_len"] += 1
            continue
        if weight < min_weight:
            stats["ru_below_weight"] += 1
            continue
        if not all(ch in RU_ALPHABET for ch in word):
            stats["ru_not_in_table"] += 1
            continue
        rendered = render(word, RU_TO_EN)
        if not all(ch in EN_ALPHABET for ch in rendered):
            stats["render_mixed_a"] += 1
            continue
        put(word, rendered, weight)
        stats["direction_a"] += 1

    for word, weight in en_words.items():
        if len(word) < min_len:
            stats["en_below_min_len"] += 1
            continue
        if weight < min_weight:
            stats["en_below_weight"] += 1
            continue
        if not all(ch in EN_ALPHABET for ch in word):
            stats["en_not_in_table"] += 1
            continue
        rendered = render(word, EN_TO_RU_MAP)
        if not all(ch in RU_ALPHABET for ch in rendered):
            stats["render_mixed_b"] += 1
            continue
        put(rendered, word, weight)
        stats["direction_b"] += 1

    stats["merged"] = len(candidates)
    pairs = sorted(candidates.values(), key=lambda item: (normalize(item[0]), normalize(item[1])))
    return pairs, stats


def serialize(pairs) -> bytes:
    chunks = [len(pairs).to_bytes(4, "little")]
    for ru, en, weight in pairs:
        ru_bytes = ru.encode("utf-8")
        en_bytes = en.encode("utf-8")
        if not ru_bytes or not en_bytes:
            raise SystemExit(f"пустое поле в паре ({ru!r}, {en!r})")
        if len(ru_bytes) > MAX_RECORD_BYTES or len(en_bytes) > MAX_RECORD_BYTES:
            raise SystemExit(f"слишком длинное слово в паре ({ru!r}, {en!r})")
        weight_raw = round(weight * WEIGHT_SCALE)
        if not 0 <= weight_raw <= 0xFFFF:
            raise SystemExit(f"вес {weight} пары ({ru!r}, {en!r}) не помещается в u16")
        record = bytes((len(ru_bytes),)) + ru_bytes + bytes((len(en_bytes),)) + en_bytes
        record += weight_raw.to_bytes(2, "little")
        chunks.append(record)
    return b"".join(chunks)


def main() -> int:
    root = Path(__file__).resolve().parent.parent
    parser = argparse.ArgumentParser(description="Сборка парного словаря ru<->en (T2.1)")
    parser.add_argument("--en-dict", type=Path, default=root / "dictionaries" / "en_dict.json")
    parser.add_argument("--ru-dict", type=Path, default=root / "dictionaries" / "ru_dict.json")
    parser.add_argument("--output", type=Path, default=root / "dictionaries" / "pairs_ru_en.bin")
    parser.add_argument("--min-weight", type=float, default=6.0,
                        help="порог веса слова-источника (по умолчанию 6.0)")
    parser.add_argument("--min-len", type=int, default=2,
                        help="минимальная длина слова-источника (по умолчанию 2)")
    parser.add_argument("--include-generated", action="store_true",
                        help="включить в ru-сторону и сгенерированные словоформы D3 "
                             "(по умолчанию при наличии ru_dict.lemma-snapshot.json "
                             "пары строятся только по леммам + ru_lemmas_extra.json: "
                             "словоформы конвертируются через lexicon, а загрузка "
                             "остаётся быстрой)")
    args = parser.parse_args()

    ru_words = load_words(args.ru_dict)
    if not args.include_generated:
        snapshot_path = args.ru_dict.parent / "ru_dict.lemma-snapshot.json"
        extra_path = args.ru_dict.parent / "ru_lemmas_extra.json"
        if snapshot_path.is_file():
            ru_words = load_words(snapshot_path)
            if extra_path.is_file():
                extra = load_words(extra_path)
                for word, weight in extra.items():
                    ru_words[word] = max(ru_words.get(word, 0.0), weight)
            print(f"ru-сторона: lemma-only из {snapshot_path} (+ {extra_path.name if extra_path.is_file() else 'нет extra'}), "
                  f"{len(ru_words)} слов; сгенерированные словоформы в пары не входят "
                  f"(--include-generated чтобы включить)")
    en_words = load_words(args.en_dict)
    pairs, stats = build_pairs(ru_words, en_words, args.min_len, args.min_weight)
    payload = serialize(pairs)

    args.output.parent.mkdir(parents=True, exist_ok=True)
    args.output.write_bytes(payload)

    non_az = sum(
        1
        for _, en, _ in pairs
        if not (en.isascii() and en.isalpha() and en.islower())
    )
    weights = [weight for _, _, weight in pairs]

    print(f"источники: ru={args.ru_dict} ({stats['ru_total']} слов), "
          f"en={args.en_dict} ({stats['en_total']} слов)")
    print(f"порог веса источника: {args.min_weight}, минимальная длина: {args.min_len}")
    print(f"направление A (ru->latin): {stats['direction_a']} пар "
          f"(пропущено: длина<{args.min_len} -- {stats['ru_below_min_len']}, "
          f"вес<{args.min_weight} -- {stats['ru_below_weight']}, "
          f"ключ вне [а-яё] -- {stats['ru_not_in_table']}, "
          f"смешанный render -- {stats['render_mixed_a']})")
    print(f"направление B (en->кириллица): {stats['direction_b']} пар "
          f"(пропущено: длина<{args.min_len} -- {stats['en_below_min_len']}, "
          f"вес<{args.min_weight} -- {stats['en_below_weight']}, "
          f"ключ вне алфавита таблицы -- {stats['en_not_in_table']}, "
          f"смешанный render -- {stats['render_mixed_b']})")
    print(f"после дедупликации по нормализованным ключам: {stats['merged']} "
          f"(тождественных пар отброшено: {stats['identity_dropped']})")
    print(f"итого пар: {len(pairs)}; вес: min={min(weights):.2f}, max={max(weights):.2f}")
    print(f"пар с en-полем вне [a-z] (ё->`, х->[, ж->; и т.п.): {non_az}")
    print(f"вывод: {args.output} ({len(payload)} байт, {len(payload) / 1024 / 1024:.2f} МиБ)")

    if len(pairs) < 30000:
        print("ПРОВЕРКА ПРОВАЛЕНА: требуется >= 30000 пар", file=sys.stderr)
        return 1
    print("приёмка: >= 30000 пар -- выполнена")
    return 0


if __name__ == "__main__":
    sys.exit(main())
