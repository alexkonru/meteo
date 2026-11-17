import calendar
from datetime import date, timedelta
import hashlib
import json
import multiprocessing as mp
import os
import re
import subprocess
import time
from pathlib import Path

from silero import silero_tts
import soundfile as sf
import torch

# --- Профили голосов (строго без изменений) ------------------------------
VOICES = {
    "voice_1_eugene": {
        "speaker": "eugene",
        "gender": "m",
        "ssml_rate": None,
        "ssml_pitch": None,
        "warm_dsp": False,
    },
    "voice_2_eugene_warm": {
        "speaker": "eugene",
        "gender": "m",
        "ssml_rate": "medium",
        "ssml_pitch": "low",
        "warm_dsp": True,
    },
    "voice_3_kseniya": {
        "speaker": "kseniya",
        "gender": "f",
        "ssml_rate": None,
        "ssml_pitch": None,
        "warm_dsp": False,
    },
    "voice_4_xenia_soft": {
        "speaker": "xenia",
        "gender": "f",
        "ssml_rate": "medium",
        "ssml_pitch": "low",
        "warm_dsp": True,
    },
}

ROOT = Path(__file__).resolve().parent.parent
OUT_DIR = ROOT / "sdcard_voices"
AUDIO_DIR = ROOT / "audio"

NUM_WORKERS = 4
THREADS_PER_WORKER = 2
CALENDAR_YEARS = range(2026, 2100)


# --- 1. Праздники: парсинг файла + точные правила переходящих дат --------

HOLIDAYS_FILE = AUDIO_DIR / "праздники 2026.txt"
HOLIDAYS_FULL = ROOT / "holidays_full.txt"
HOLIDAYS_SIGNIFICANT = ROOT / "holidays_significant.txt"
VOICE_ALL_HOLIDAYS = False

SIGNIFICANT_HOLIDAY_PATTERNS = [
    # --- Государственные праздники РФ ---
    r"^Новый [Гг]од$",
    r"^Новогодние каникулы$",
    r"^Канун Нового года$",
    r"^Рождество Христово$",
    r"^Старый Новый год$",
    r"^День защитника Отечества$",
    r"^Международный женский день$",
    r"^8 Марта",
    r"^Праздник Весны и Труда",
    r"^1 мая",
    r"^День Победы$",
    r"^День России$",
    r"^День народного единства$",
    r"^День Конституции Российской Федерации$",
    r"^День Государственного флага Российской Федерации$",
    r"^День Государственного герба Российской Федерации$",
    # --- Церковные и народные ---
    r"^Рождественский сочельник$",
    r"^Крещенский сочельник$",
    r"^Крещение Господне$",
    r"^Сретение Господне$",
    r"^Благовещение",
    r"^Вербное воскресенье$",
    r"^Чистый четверг$",
    r"^Пасха$",
    r"^Католическая Пасха$",
    r"^Красная горка$",
    r"^Радоница",
    r"^Масленица$",
    r"^Прощеное воскресенье$",
    r"^Троица$",
    r"^Вознесение Господне$",
    r"^Духов день",
    r"^Преображение Господне$",
    r"^Успение Пресвятой Богородицы$",
    r"^Медовый Спас$",
    r"^Яблочный Спас$",
    r"^Ореховый Спас$",
    r"^Покров Пресвятой Богородицы$",
    r"^Воздвижение Креста Господня$",
    r"^Введение во храм Пресвятой Богородицы$",
    r"^Рождество Пресвятой Богородицы",
    r"^Рождество Иоанна Предтечи$",
    r"^Рождество Христово католическое$",
    r"^Иван Купала$",
    r"^Ильин день$",
    # --- Памятные, спортивные и региональные даты России ---
    r"^День космонавтики$",
    r"^День славянской письменности и культуры$",
    r"^День знаний",
    r"^День русского языка$",
    r"^Пушкинский день$",
    r"^День российской науки$",
    r"^День российской печати$",
    r"^День российского кино$",
    r"^День Неизвестного солдата$",
    r"^День юриста$",
    r"^День памяти и скорби",
    r"^День снятия блокады г\. Ленинграда$",
    r"^День окончания Второй мировой войны$",
    r"^День финансиста$",
    r"^День программиста$",
    r"^День солидарности в борьбе с терроризмом$",
    r"^День молодежи$",
    r"^День российского предпринимательства$",
    r"^День рождения Пермского края$",
    r"^День физкультурника$",
    r"^День зимних видов спорта в России$",
    r"^Всемирный день снега$",
    r"^День дачника в России$",
    # --- Семейные ---
    r"^День семьи, любви и верности$",
    r"^День Петра и Февронии$",
    r"^День матери$",
    r"^День отца$",
    r"^День Бабушек и Дедушек$",
    r"^(?:Международный )?день пожилых людей$",
    r"^Татьянин день",
    r"^День студента$",
    r"^День российского студенчества$",
    # --- Профессиональные ---
    r"^День радио$",
    r"^День системного администратора$",
    r"^День информатики в России$",
    r"^День интернета в России$",
    r"^День рождения Рунета$",
    r"^День учителя$",
    r"^День преподавателя высшей школы$",
    r"^День воспитателя и всех дошкольных работников$",
    r"^День медицинского работника$",
    r"^День строителя$",
    r"^День шахтера$",
    r"^День железнодорожника$",
    r"^День энергетика$",
    r"^День автомобилиста$",
    r"^День работника транспорта$",
    r"^День работника гражданской авиации$",
    r"^День работников морского и речного флота$",
    r"^День военно-морского флота$",
    r"^День воздушно-десантных войск$",
    r"^День пограничника$",
    r"^День сотрудника органов внутренних дел Российской Федерации$",
    r"^День ГАИ",
    r"^День спасателя Российской Федерации$",
    r"^День пожарной охраны$",
    r"^День работника прокуратуры Российской Федерации$",
    r"^День Воздушного Флота$",
    r"^День танкиста$",
    r"^День ракетных войск и артиллерии$",
    r"^День работника сельского хозяйства",
    r"^День работников дорожного хозяйства$",
    r"^День работников нефтяной и газовой промышленности$",
    r"^День работника атомной промышленности$",
    r"^День металлурга$",
    r"^День работников леса",
    r"^День машиностроителя$",
    r"^День работников гидрометеорологической службы РФ$",
    r"^Всемирный день метеорологии$",
    r"^День геолога$",
    r"^День химика$",
    r"^День эколога$",
    r"^День экономиста$",
    r"^День бухгалтера в России$",
    # --- Ключевые международные ---
    r"^Всемирный день здоровья$",
    r"^Всемирный день (?:охраны )?окружающей среды$",
    r"^Всемирный день борьбы со СПИДом$",
    r"^Всемирный день без табака$",
    r"^Международный день защиты детей$",
    r"^Международный день мира$",
    r"^Международный день студентов$",
    r"^День прав человека$",
    r"^Всемирный день прав человека$",
    r"^Международный день памяти жертв Холокоста$",
    r"^Международный день родного языка$",
    r"^Международный день грамотности$",
    r"^Всемирный день туризма$",
]

# Праздники с фиксированной или плавающей датой, которые могли быть пропущены в исходном txt
EXTRA_GUARANTEED_HOLIDAYS = {
    "День Военно-Морского Флота": None,  # Плавающий (последнее вс июля)
    "День Воздушно-десантных войск": ["08-02"],  # Фиксированный (2 августа)
    "День ракетных войск и артиллерии": ["11-19"],  # Фиксированный (19 ноября)
}

_MONTHS_HEADERS = {
    "Январь",
    "Февраль",
    "Март",
    "Апрель",
    "Май",
    "Июнь",
    "Июль",
    "Август",
    "Сентябрь",
    "Октябрь",
    "Ноябрь",
    "Декабрь",
}
_MONTH_GEN_TO_NUM = {
    "января": 1,
    "февраля": 2,
    "марта": 3,
    "апреля": 4,
    "мая": 5,
    "июня": 6,
    "июля": 7,
    "августа": 8,
    "сентября": 9,
    "октября": 10,
    "ноября": 11,
    "декабря": 12,
}
_DATE_LINE_RE = re.compile(
    r"^(\d{1,2})\s+(января|февраля|марта|апреля|мая|июня|июля|августа|сентября|октября|ноября|декабря)\s*(?:Пн|Вт|Ср|Чт|Пт|Сб|Вс)$"
)
# Отсекаем чужие страновые пометки ("– Беларусь", "– Казахстан", "– США" и т.д.)
_FOREIGN_SUFFIX_RE = re.compile(
    r"\s+[–-]\s+(?:Беларусь|Казахстан|Казахкстан|США|Великобритания|Канада|Япония|Индия|Китай|Франция|Германия|Италия|Испания|Польша|Азербайджан|Армения|Грузия|Таджикистан|Перу|Индонезия|Таиланд|Финляндия|Швеция|Норвегия|Австрия|Черногория|Болгария|Иран|ЮАР|Новая Зеландия|Израиль|Тайвань|Пуэрто-Рико|Ямайка|Нидерланды|Шотландия|Англия|Ватикан|Египет|Южная Корея).*$",
    re.IGNORECASE,
)
_NUMBERED_DAY_RE = re.compile(r"\s+\d+\s+день$")
_CARRY_RE = re.compile(
    r"\s+(?:перенесенн?ый|перенесённый)\s+выходной\s+день$", re.IGNORECASE
)
_ZAMENA_RE = re.compile(r"\s*\(замена\)$", re.IGNORECASE)


def _orthodox_easter(year: int) -> date:
  """Вычисляет дату Православной Пасхи по алгоритму Мёуса."""
  a = year % 4
  b = year % 7
  c = year % 19
  d = (19 * c + 15) % 30
  e = (2 * a + 4 * b - d + 34) % 7
  month = (d + e + 114) // 31
  day = ((d + e + 114) % 31) + 1
  return date(year, month, day) + timedelta(days=13)


def _western_easter(year: int) -> date:
  """Вычисляет дату Католической Пасхи по григорианскому алгоритму."""
  a = year % 19
  b = year // 100
  c = year % 100
  d = b // 4
  e = b % 4
  f = (b + 8) // 25
  g = (b - f + 1) // 3
  h = (19 * a + b - d - g + 15) % 30
  i = c // 4
  k = c % 4
  l = (32 + 2 * e + 2 * i - h - k) % 7
  m = (a + 11 * h + 22 * l) // 451
  month = (h + l - 7 * m + 114) // 31
  day = ((h + l - 7 * m + 114) % 31) + 1
  return date(year, month, day)


def _nth_weekday(year: int, month: int, weekday: int, nth: int) -> date:
  """Возвращает дату N-го дня недели в месяце (weekday: 0=Пн..5=Сб, 6=Вс; nth=-1 — последний)."""
  cal = calendar.monthcalendar(year, month)
  days = [week[weekday] for week in cal if week[weekday] != 0]
  idx = nth - 1 if nth > 0 else len(days) + nth
  return date(year, month, days[idx])


def _get_floating_holiday_dates(name: str, year: int) -> list[str] | None:
  """Если праздник переходящий (меняет дату каждый год), возвращает список дат ['MM-DD'] для указанного года.

  Если праздник фиксированный — возвращает None.
  """
  orth = _orthodox_easter(year)
  key = name.casefold()

  # 1. Пасхальный цикл
  if key == "пасха":
    return [orth.strftime("%m-%d")]
  if key == "католическая пасха":
    return [_western_easter(year).strftime("%m-%d")]
  if key == "масленица":
    return [
        (orth - timedelta(days=offset)).strftime("%m-%d")
        for offset in range(55, 48, -1)
    ]
  if key == "прощеное воскресенье":
    return [(orth - timedelta(days=49)).strftime("%m-%d")]
  if key == "вербное воскресенье":
    return [(orth - timedelta(days=7)).strftime("%m-%d")]
  if key == "чистый четверг":
    return [(orth - timedelta(days=3)).strftime("%m-%d")]
  if key == "красная горка":
    return [(orth + timedelta(days=7)).strftime("%m-%d")]
  if key.startswith("радоница"):
    return [(orth + timedelta(days=9)).strftime("%m-%d")]
  if key == "вознесение господне":
    return [(orth + timedelta(days=39)).strftime("%m-%d")]
  if key == "троица":
    return [(orth + timedelta(days=49)).strftime("%m-%d")]
  if key.startswith("духов день"):
    return [(orth + timedelta(days=50)).strftime("%m-%d")]

  # 2. Переходящие профессиональные и семейные праздники (по дню недели / дню года)
  nth_rules = {
      "день геолога": (4, 6, 1),  # 1-е вс апреля
      "день химика": (5, 6, -1),  # последнее вс мая
      "день медицинского работника": (6, 6, 3),  # 3-е вс июня
      "день молодежи": (6, 5, -1),  # последняя сб июня
      "день рыбака": (7, 6, 2),  # 2-е вс июля
      "день металлурга": (7, 6, 3),  # 3-е вс июля
      "день военно-морского флота": (7, 6, -1),  # последнее вс июля
      "день железнодорожника": (8, 6, 1),  # 1-е вс августа
      "день физкультурника": (8, 5, 2),  # 2-я сб августа
      "день строителя": (8, 6, 2),  # 2-е вс августа
      "день воздушного флота": (8, 6, 3),  # 3-е вс августа
      "день шахтера": (8, 6, -1),  # последнее вс августа
      "день работников нефтяной и газовой промышленности": (
          9,
          6,
          1,
      ),  # 1-е вс сентября
      "день танкиста": (9, 6, 2),  # 2-е вс сентября
      "день работников леса и лесоперерабатывающей промышленности": (
          9,
          6,
          3,
      ),  # 3-е вс сентября
      "день машиностроителя": (9, 6, -1),  # последнее вс сентября
      "день работника сельского хозяйства и перерабатывающей промышленности": (
          10,
          6,
          2,
      ),  # 2-е вс октября
      "день работников дорожного хозяйства": (10, 6, 3),  # 3-е вс октября
      "день отца": (10, 6, 3),  # 3-е вс октября (Указ Президента РФ)
      "день автомобилиста": (10, 6, -1),  # последнее вс октября
      "день матери": (11, 6, -1),  # последнее вс ноября
  }
  if key in nth_rules:
    m, wd, nth = nth_rules[key]
    return [_nth_weekday(year, m, wd, nth).strftime("%m-%d")]

  if key == "день программиста":
    d = date(year, 1, 1) + timedelta(days=255)  # 256-й день года
    return [d.strftime("%m-%d")]

  return None


def _normalize_holiday_name(name: str) -> str:
  name = _NUMBERED_DAY_RE.sub("", name)
  name = _CARRY_RE.sub("", name)
  name = _ZAMENA_RE.sub("", name)
  return name.strip().rstrip(".").strip()


def _prepare_holiday_speech(norm_name: str) -> str:
  """Готовит текст для красивого чтения в Silero TTS (расшифровывает ВОВ, 1 мая, 8 Марта)."""
  s = norm_name
  s = s.replace("8 Марта", "Восьмое марта")
  s = s.replace("(1 мая)", "— первое мая")
  s = s.replace("1 апреля", "Первое апреля")
  s = s.replace("ВОВ", "Великой Отечественной войны")
  s = s.replace("г. Ленинграда", "города Ленинграда")
  s = s.replace("ГАИ (ГИБДД МВД РФ)", "Госавтоинспекции")
  s = s.replace("РФ", "Российской Федерации")
  s = re.sub(r"\s*\(([^)]+)\)", r", \1", s)
  return f"{s.strip().rstrip('.')}."


def parse_holidays_file(path: str) -> tuple[list[str], dict[str, list[str]]]:
  """Читает файл праздников, возвращает (уникальные_названия, {название: [даты_MM_DD_из_файла]})."""
  if not os.path.exists(path):
    print(f"  [!] Файл праздников не найден: {path}")
    return [], {}

  raw_count = 0
  current_mm_dd: str | None = None
  name_to_dates: dict[str, list[str]] = {}
  seen_casefold: dict[str, str] = {}

  with open(path, encoding="utf-8") as f:
    for line in f:
      line = line.strip()
      if not line or line in _MONTHS_HEADERS:
        continue

      m = _DATE_LINE_RE.match(line)
      if m:
        day_num = int(m.group(1))
        month_num = _MONTH_GEN_TO_NUM[m.group(2)]
        current_mm_dd = f"{month_num:02d}-{day_num:02d}"
        continue

      raw_count += 1
      # Игнорируем праздники других стран ("– Беларусь", "– США" и т.д.)
      if _FOREIGN_SUFFIX_RE.search(line):
        continue

      norm = _normalize_holiday_name(line)
      if not norm:
        continue

      key = norm.casefold()
      canonical = seen_casefold.setdefault(key, norm)
      name_to_dates.setdefault(canonical, [])
      if current_mm_dd and current_mm_dd not in name_to_dates[canonical]:
        name_to_dates[canonical].append(current_mm_dd)

  # Добавляем гарантированные праздники (ВДВ, ВМФ, РВиА), если их не было в txt
  for extra_name, fixed_dates in EXTRA_GUARANTEED_HOLIDAYS.items():
    key = extra_name.casefold()
    if key not in seen_casefold:
      seen_casefold[key] = extra_name
      name_to_dates[extra_name] = fixed_dates or []

  cleaned = sorted(seen_casefold.values())
  print(f"  Строк-праздников в файле: {raw_count}")
  print(f"  Уникальных после очистки: {len(cleaned)}")
  return cleaned, name_to_dates


def filter_significant_holidays(names: list[str]) -> list[str]:
  patterns = [re.compile(p, re.IGNORECASE) for p in SIGNIFICANT_HOLIDAY_PATTERNS]
  result = [n for n in names if any(p.match(n) for p in patterns)]
  print(f"  Значимых (для озвучки): {len(result)}")
  return result


def build_holiday_tokens_and_calendar(
    holidays: list[str], name_to_dates: dict[str, list[str]]
) -> tuple[dict, dict, dict]:
  """Строит:

  1) tokens_for_tts: {token_id: [speech_str]}
  2) name_to_token_map: {title: token_id}
  3) calendar_data: {"fixed": {"MM-DD": [...]}, "floating_by_year": {"2026":
  {"MM-DD": [...]}}}
  """
  tokens_for_tts: dict[str, list[str]] = {}
  name_to_token_map: dict[str, str] = {}
  fixed_calendar: dict[str, list[dict[str, str]]] = {}
  floating_calendar: dict[str, dict[str, list[dict[str, str]]]] = {
      str(y): {} for y in CALENDAR_YEARS
  }

  for name in holidays:
    norm = name.strip().rstrip(".")
    if not norm:
      continue
    token_id = f"hol_{hashlib.md5(norm.encode('utf-8')).hexdigest()[:8]}"
    tokens_for_tts[token_id] = [_prepare_holiday_speech(norm)]
    name_to_token_map[norm] = token_id
    entry = {"title": norm, "token": token_id}

    # Проверяем, является ли праздник плавающим (переходящим)
    if _get_floating_holiday_dates(norm, 2026) is not None:
      for y in CALENDAR_YEARS:
        for mm_dd in _get_floating_holiday_dates(norm, y) or []:
          day_list = floating_calendar[str(y)].setdefault(mm_dd, [])
          if entry not in day_list:
            day_list.append(entry)
    else:
      # Фиксированный праздник — берём его даты напрямую из распарсенного файла
      for mm_dd in name_to_dates.get(norm, []):
        day_list = fixed_calendar.setdefault(mm_dd, [])
        if entry not in day_list:
          day_list.append(entry)

  calendar_data = {
      "fixed": dict(sorted(fixed_calendar.items())),
      "floating_by_year": {
          y: dict(sorted(days.items())) for y, days in floating_calendar.items()
      },
  }
  return tokens_for_tts, name_to_token_map, calendar_data


# --- 2. Базовые числительные, единицы измерения и календарь ---------------


def build_numeric_and_calendar_tokens() -> dict:
  return {
      "sign_minus": ["минус"],
      "sign_plus": ["плюс"],
      "num_0": ["ноль"],
      "num_1_m": ["один"],
      "num_1_f": ["одна"],
      "num_2_m": ["два"],
      "num_2_f": ["две"],
      "num_3": ["три"],
      "num_4": ["четыре"],
      "num_5": ["пять"],
      "num_6": ["шесть"],
      "num_7": ["семь"],
      "num_8": ["восемь"],
      "num_9": ["девять"],
      "num_10": ["десять"],
      "num_11": ["одиннадцать"],
      "num_12": ["двенадцать"],
      "num_13": ["тринадцать"],
      "num_14": ["четырнадцать"],
      "num_15": ["пятнадцать"],
      "num_16": ["шестнадцать"],
      "num_17": ["семнадцать"],
      "num_18": ["восемнадцать"],
      "num_19": ["девятнадцать"],
      "num_20": ["двадцать"],
      "num_30": ["тридцать"],
      "num_40": ["сорок"],
      "num_50": ["пятьдесят"],
      "num_60": ["шестьдесят"],
      "num_70": ["семьдесят"],
      "num_80": ["восемьдесят"],
      "num_90": ["девяносто"],
      "num_100": ["сто"],
      "num_200": ["двести"],
      "num_300": ["триста"],
      "num_400": ["четыреста"],
      "num_500": ["пятьсот"],
      "num_600": ["шестьсот"],
      "num_700": ["семьсот"],
      "num_800": ["восемьсот"],
      "num_900": ["девятьсот"],
      "thou_1": ["тысяча"],
      "thou_2_4": ["тысячи"],
      "thou_5_0": ["тысяч"],
      "frac_whole_1": ["целая"],
      "frac_whole_many": ["целых"],
      "frac_tenth_1": ["десятая"],
      "frac_tenth_many": ["десятых"],
      "unit_pa_1": ["паскаль."],
      "unit_pa_2_4": ["паскаля."],
      "unit_pa_5_0": ["паскалей."],
      "unit_hpa_1": ["гектопаскаль."],
      "unit_hpa_2_4": ["гектопаскаля."],
      "unit_hpa_5_0": ["гектопаскалей."],
      "unit_kpa_1": ["килопаскаль."],
      "unit_kpa_2_4": ["килопаскаля."],
      "unit_kpa_5_0": ["килопаскалей."],
      "unit_mmhg_1": ["миллиметр ртутного столба."],
      "unit_mmhg_2_4": ["миллиметра ртутного столба."],
      "unit_mmhg_5_0": ["миллиметров ртутного столба."],
      "unit_deg_1": ["градус."],
      "unit_deg_2_4": ["градуса."],
      "unit_deg_5_0": ["градусов."],
      "unit_pct_1": ["процент."],
      "unit_pct_2_4": ["процента."],
      "unit_pct_5_0": ["процентов."],
      "unit_mm_1": ["миллиметр."],
      "unit_mm_2_4": ["миллиметра."],
      "unit_mm_5_0": ["миллиметров."],
      "unit_cm_1": ["сантиметр."],
      "unit_cm_2_4": ["сантиметра."],
      "unit_cm_5_0": ["сантиметров."],
      "unit_m_1": ["метр."],
      "unit_m_2_4": ["метра."],
      "unit_m_5_0": ["метров."],
      "unit_km_1": ["километр."],
      "unit_km_2_4": ["километра."],
      "unit_km_5_0": ["километров."],
      "unit_ms_1": ["метр в секунду."],
      "unit_ms_2_4": ["метра в секунду."],
      "unit_ms_5_0": ["метров в секунду."],
      "unit_hr_1": ["час"],
      "unit_hr_2_4": ["часа"],
      "unit_hr_5_0": ["часов"],
      "unit_min_1": ["минута."],
      "unit_min_2_4": ["минуты."],
      "unit_min_5_0": ["минут."],
      "unit_pt_1": ["балл."],
      "unit_pt_2_4": ["балла."],
      "unit_pt_5_0": ["баллов."],
      "dow_nom_1": ["понедельник"],
      "dow_nom_2": ["вторник"],
      "dow_nom_3": ["среда"],
      "dow_nom_4": ["четверг"],
      "dow_nom_5": ["пятница"],
      "dow_nom_6": ["суббота"],
      "dow_nom_7": ["воскресенье"],
      "dow_acc_1": ["в понедельник"],
      "dow_acc_2": ["во вторник"],
      "dow_acc_3": ["в среду"],
      "dow_acc_4": ["в четверг"],
      "dow_acc_5": ["в пятницу"],
      "dow_acc_6": ["в субботу"],
      "dow_acc_7": ["в воскресенье"],
      "day_ord_1": ["первое"],
      "day_ord_2": ["второе"],
      "day_ord_3": ["третье"],
      "day_ord_4": ["четвёртое"],
      "day_ord_5": ["пятое"],
      "day_ord_6": ["шестое"],
      "day_ord_7": ["седьмое"],
      "day_ord_8": ["восьмое"],
      "day_ord_9": ["девятое"],
      "day_ord_10": ["десятое"],
      "day_ord_11": ["одиннадцатое"],
      "day_ord_12": ["двенадцатое"],
      "day_ord_13": ["тринадцатое"],
      "day_ord_14": ["четырнадцатое"],
      "day_ord_15": ["пятнадцатое"],
      "day_ord_16": ["шестнадцатое"],
      "day_ord_17": ["семнадцатое"],
      "day_ord_18": ["восемнадцатое"],
      "day_ord_19": ["девятнадцатое"],
      "day_ord_20": ["двадцатое"],
      "day_ord_21": ["двадцать первое"],
      "day_ord_22": ["двадцать второе"],
      "day_ord_23": ["двадцать третье"],
      "day_ord_24": ["двадцать четвёртое"],
      "day_ord_25": ["двадцать пятое"],
      "day_ord_26": ["двадцать шестое"],
      "day_ord_27": ["двадцать седьмое"],
      "day_ord_28": ["двадцать восьмое"],
      "day_ord_29": ["двадцать девятое"],
      "day_ord_30": ["тридцатое"],
      "day_ord_31": ["тридцать первое"],
      "day_gen_1": ["первого"],
      "day_gen_2": ["второго"],
      "day_gen_3": ["третьего"],
      "day_gen_4": ["четвёртого"],
      "day_gen_5": ["пятого"],
      "day_gen_6": ["шестого"],
      "day_gen_7": ["седьмого"],
      "day_gen_8": ["восьмого"],
      "day_gen_9": ["девятого"],
      "day_gen_10": ["десятого"],
      "day_gen_11": ["одиннадцатого"],
      "day_gen_12": ["двенадцатого"],
      "day_gen_13": ["тринадцатого"],
      "day_gen_14": ["четырнадцатого"],
      "day_gen_15": ["пятнадцатого"],
      "day_gen_16": ["шестнадцатого"],
      "day_gen_17": ["семнадцатого"],
      "day_gen_18": ["восемнадцатого"],
      "day_gen_19": ["девятнадцатого"],
      "day_gen_20": ["двадцатого"],
      "day_gen_21": ["двадцать первого"],
      "day_gen_22": ["двадцать второго"],
      "day_gen_23": ["двадцать третьего"],
      "day_gen_24": ["двадцать четвёртого"],
      "day_gen_25": ["двадцать пятого"],
      "day_gen_26": ["двадцать шестого"],
      "day_gen_27": ["двадцать седьмого"],
      "day_gen_28": ["двадцать восьмого"],
      "day_gen_29": ["двадцать девятого"],
      "day_gen_30": ["тридцатого"],
      "day_gen_31": ["тридцать первого"],
      "month_gen_1": ["января."],
      "month_gen_2": ["февраля."],
      "month_gen_3": ["марта."],
      "month_gen_4": ["апреля."],
      "month_gen_5": ["мая."],
      "month_gen_6": ["июня."],
      "month_gen_7": ["июля."],
      "month_gen_8": ["августа."],
      "month_gen_9": ["сентября."],
      "month_gen_10": ["октября."],
      "month_gen_11": ["ноября."],
      "month_gen_12": ["декабря."],
  }


# --- 3. Синтез и постобработка -------------------------------------------


def clean_text_for_tts(text: str) -> str:
  return text.replace("—", "-").replace("–", "-").strip()


def _build_ssml(text: str, rate, pitch) -> str | None:
  attrs = []
  if rate:
    attrs.append(f'rate="{rate}"')
  if pitch:
    attrs.append(f'pitch="{pitch}"')
  if not attrs:
    return None
  return f"<speak><prosody {' '.join(attrs)}>{text}</prosody></speak>"


def _postprocess_wav(raw_wav: str, out_wav: str, warm_dsp: bool = False):
  filters = []
  if warm_dsp:
    filters.append("asetrate=48000*0.95,aresample=48000,atempo=1/0.95")
    filters.append("equalizer=f=160:width_type=o:width=1.5:g=3.5")
  filters.extend([
      "silenceremove=start_periods=1:start_silence=0.015:start_threshold=-48dB",
      "areverse",
      "silenceremove=start_periods=1:start_silence=0.025:start_threshold=-48dB",
      "areverse",
  ])
  cmd = [
      "ffmpeg",
      "-y",
      "-loglevel",
      "error",
      "-i",
      raw_wav,
      "-af",
      ",".join(filters),
      "-ar",
      "24000",
      "-ac",
      "1",
      "-sample_fmt",
      "s16",
      out_wav,
  ]
  subprocess.run(cmd, check=True)


def _synth_one(text: str, cfg: dict, model, out_wav: str):
  clean_txt = clean_text_for_tts(text)
  ssml_str = _build_ssml(clean_txt, cfg.get("ssml_rate"), cfg.get("ssml_pitch"))
  if ssml_str is not None:
    audio = model.apply_tts(
        ssml_text=ssml_str,
        speaker=cfg["speaker"],
        sample_rate=48000,
        put_accent=True,
        put_yo=True,
    )
  else:
    audio = model.apply_tts(
        text=clean_txt,
        speaker=cfg["speaker"],
        sample_rate=48000,
        put_accent=True,
        put_yo=True,
    )
  if isinstance(audio, list):
    audio = torch.cat(audio)
  audio_np = audio.squeeze().numpy()
  raw_wav = out_wav + ".raw.wav"
  sf.write(raw_wav, audio_np, samplerate=48000, subtype="PCM_16")
  try:
    _postprocess_wav(raw_wav, out_wav, warm_dsp=cfg.get("warm_dsp", False))
  finally:
    if os.path.exists(raw_wav):
      os.remove(raw_wav)


# --- 4. Пул воркеров ------------------------------------------------------

_worker_model = None


def _init_worker():
  global _worker_model
  torch.set_num_threads(THREADS_PER_WORKER)
  model, _ = silero_tts(language="ru", speaker="v5_5_ru")
  model.to(torch.device("cpu"))
  _worker_model = model


def _worker_synth(task):
  voice_id, fname, text, cfg, out_path = task
  try:
    _synth_one(text, cfg, _worker_model, out_path)
    return (True, voice_id, fname, text, None)
  except Exception as e:
    return (False, voice_id, fname, text, str(e))


def collect_tasks(full_bank: dict) -> list:
  tasks = []
  for voice_id, cfg in VOICES.items():
    out_dir = str(OUT_DIR / voice_id)
    os.makedirs(out_dir, exist_ok=True)

    for token, variants in full_bank.items():
      if (
          token.endswith("_m")
          and not token.startswith("num_")
          and cfg["gender"] != "m"
      ):
        continue
      if (
          token.endswith("_f")
          and not token.startswith("num_")
          and cfg["gender"] != "f"
      ):
        continue

      for idx, text in enumerate(variants):
        fname = f"{token}_{idx}.wav" if len(variants) > 1 else f"{token}.wav"
        out_path = os.path.join(out_dir, fname)
        if not os.path.exists(out_path):
          tasks.append((voice_id, fname, text, cfg, out_path))
  return tasks


# --- 5. Точка входа -------------------------------------------------------


def main():
  with open(AUDIO_DIR / "phrases_manifest.json", "r", encoding="utf-8") as f:
    manifest = json.load(f)

  print(f"Читаю праздники из файла: {HOLIDAYS_FILE}")
  all_holidays, name_to_dates = parse_holidays_file(HOLIDAYS_FILE)

  if VOICE_ALL_HOLIDAYS:
    holidays = all_holidays
    print(
        "  [!] VOICE_ALL_HOLIDAYS = True — будет озвучено"
        f" {len(holidays)} праздников."
    )
  else:
    holidays = filter_significant_holidays(all_holidays)
    print("  (VOICE_ALL_HOLIDAYS = False → только значимые.)")

  OUT_DIR.mkdir(parents=True, exist_ok=True)

  with open(HOLIDAYS_FULL, "w", encoding="utf-8") as f:
    f.write("\n".join(all_holidays))
  with open(HOLIDAYS_SIGNIFICANT, "w", encoding="utf-8") as f:
    f.write("\n".join(holidays))
  print(f"  Списки сохранены: {HOLIDAYS_FULL.name}, {HOLIDAYS_SIGNIFICANT.name}")

  holiday_tokens, name_to_token_map, calendar_data = (
      build_holiday_tokens_and_calendar(holidays, name_to_dates)
  )

  map_path = OUT_DIR / "holidays_map.json"
  with open(map_path, "w", encoding="utf-8") as f:
    json.dump(name_to_token_map, f, ensure_ascii=False, indent=2)

  cal_path = OUT_DIR / "holidays_calendar.json"
  with open(cal_path, "w", encoding="utf-8") as f:
    json.dump(calendar_data, f, ensure_ascii=False, indent=2)
  print(f"  Карта и календарь (2026–2040) сохранены: {map_path}, {cal_path}")

  full_bank = {
      **manifest,
      **build_numeric_and_calendar_tokens(),
      **holiday_tokens,
  }

  print("Проверяю/скачиваю модель Silero TTS v5_5_ru...")
  _ = silero_tts(language="ru", speaker="v5_5_ru")
  del _

  tasks = collect_tasks(full_bank)
  total = len(tasks)
  print(f"Всего задач: {total}. Воркеров: {NUM_WORKERS}.")
  if total == 0:
    print("Нечего генерировать — все файлы уже на месте.")
    return

  t0 = time.time()
  ok_count = err_count = 0

  with mp.Pool(processes=NUM_WORKERS, initializer=_init_worker) as pool:
    for i, (ok, voice_id, fname, _, err) in enumerate(
        pool.imap_unordered(_worker_synth, tasks), 1
    ):
      if ok:
        ok_count += 1
        if i % 25 == 0 or i == total:
          print(f"  [{i}/{total}] [OK] [{voice_id}] {fname}")
      else:
        err_count += 1
        print(f"  [{i}/{total}] [ОШИБКА] [{voice_id}] {fname}: {err}")

  print(
      f"\nГотово за {time.time() - t0:.1f} с. "
      f"Успешно: {ok_count}, ошибок: {err_count}."
  )


if __name__ == "__main__":
  main()
