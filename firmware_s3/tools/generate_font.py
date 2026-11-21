from pathlib import Path

from PIL import Image, ImageDraw, ImageFont

ASCII = [chr(codepoint) for codepoint in range(0x20, 0x7F)]
CYRILLIC = [chr(codepoint) for codepoint in range(0x0410, 0x0430)] + [
    chr(codepoint) for codepoint in range(0x0430, 0x0450)
]
SPECIAL = "Ёё°—–−↑↓•…×"
CHARS = sorted(set(ASCII + CYRILLIC + list(SPECIAL)))

REQUIRED_UI_TEXT = (
    "АБВГДЕЁЖЗИЙКЛМНОПРСТУФХЦЧШЩЪЫЬЭЮЯ"
    "абвгдеёжзийклмнопрстуфхцчшщъыьэюя"
    "0123456789 .,:+-%°—–−↑↓•…×"
    "На улице В доме Влажность Ветер Осадки Микроклимат "
    "Ощущается как Отлично Влажно Тепло Прохладно Жарко Холодно Сухо "
    "Атмосферное давление растёт падает не меняется "
    "Погода на улице Климат в доме Почасовой прогноз Неделя "
    "Давление 24 ч Улица Дом Сезонные советы Фото Настройки "
    "Нет сети Пермь Сб, 21 нояб"
)

FONTS = [
    ("FONT_13_REG", "/usr/share/fonts/TTF/DejaVuSans.ttf", 14),
    ("FONT_15_REG", "/usr/share/fonts/TTF/DejaVuSans.ttf", 16),
    ("FONT_13_BOLD", "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf", 14),
    ("FONT_18_BOLD", "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf", 18),
    ("FONT_44_BOLD", "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf", 44),
    ("FONT_58_BOLD", "/usr/share/fonts/TTF/DejaVuSans-Bold.ttf", 58),
]

FONT_HEADER = """#[derive(Debug, Clone, Copy)]
pub struct Glyph {
    pub codepoint: u32,
    pub width: u16,
    pub height: u16,
    pub x_offset: i16,
    pub y_offset: i16,
    pub advance: u16,
    pub alpha: &'static [u8],
}

#[derive(Debug, Clone, Copy)]
pub struct Font {
    pub ascent: i16,
    pub glyphs: &'static [Glyph],
}

impl Font {
    pub fn get(&self, ch: char) -> &'static Glyph {
        let wanted = ch as u32;
        if let Ok(index) = self
            .glyphs
            .binary_search_by_key(&wanted, |glyph| glyph.codepoint)
        {
            return &self.glyphs[index];
        }
        let fallback = '?' as u32;
        let index = self
            .glyphs
            .binary_search_by_key(&fallback, |glyph| glyph.codepoint)
            .unwrap_or(0);
        &self.glyphs[index]
    }
}
"""


def validate_charset() -> None:
    if CHARS != sorted(set(CHARS)):
        raise AssertionError("CHARS must be sorted and unique for binary search")
    missing = sorted(set(REQUIRED_UI_TEXT) - set(CHARS))
    if missing:
        raise AssertionError(f"missing UI characters in CHARS: {missing!r}")


def packed_alpha(image: Image.Image, width: int, height: int) -> list[int]:
    values: list[int] = []
    for y in range(height):
        for x in range(width):
            pixel = image.getpixel((x, y))
            values.append(pixel >> 4)
    if len(values) % 2:
        values.append(0)
    return [(values[i] << 4) | values[i + 1] for i in range(0, len(values), 2)]


def rust_bytes(data: list[int], indent: str) -> str:
    lines = []
    for start in range(0, len(data), 14):
        chunk = data[start : start + 14]
        lines.append(indent + ", ".join(f"0x{b:02X}" for b in chunk) + ",")
    return "\n".join(lines)


def build_font(name: str, path: str, size: int) -> str:
    font = ImageFont.truetype(path, size)
    ascent, _descent = font.getmetrics()
    glyphs = []
    for ch in CHARS:
        bbox = font.getbbox(ch, anchor="ls")
        if bbox is None:
            bbox = (0, 0, 0, 0)
        left, top, right, bottom = bbox
        advance = max(1, round(font.getlength(ch)))
        if right <= left or bottom <= top:
            if ch != " ":
                raise AssertionError(f"{name}: empty glyph for U+{ord(ch):04X} {ch!r}")
            glyphs.append((ord(ch), 0, 0, 0, 0, advance, []))
            continue
        width = right - left
        height = bottom - top
        image = Image.new("L", (width, height), 0)
        draw = ImageDraw.Draw(image)
        draw.text((-left, -top), ch, font=font, fill=255, anchor="ls")
        alpha = packed_alpha(image, width, height)
        if not alpha:
            raise AssertionError(f"{name}: empty alpha for U+{ord(ch):04X} {ch!r}")
        glyphs.append((ord(ch), width, height, left, top, advance, alpha))

    ascent = max([ascent] + [-glyph[4] for glyph in glyphs])
    out = [
        f"pub static {name}: Font = Font {{",
        f"    ascent: {ascent},",
        "    glyphs: &[",
    ]
    for codepoint, width, height, x_offset, y_offset, advance, alpha in glyphs:
        out.append("        Glyph {")
        out.append(f"            codepoint: {codepoint},")
        out.append(f"            width: {width},")
        out.append(f"            height: {height},")
        out.append(f"            x_offset: {x_offset},")
        out.append(f"            y_offset: {y_offset},")
        out.append(f"            advance: {advance},")
        if alpha and len(alpha) <= 10:
            values = ", ".join(f"0x{byte:02X}" for byte in alpha)
            out.append(f"            alpha: &[{values}],")
        elif alpha:
            out.append("            alpha: &[")
            out.append(rust_bytes(alpha, "                "))
            out.append("            ],")
        else:
            out.append("            alpha: &[],")
        out.append("        },")
    out.append("    ],")
    out.append("};")
    return "\n".join(out)


def main() -> None:
    validate_charset()
    target = Path(__file__).resolve().parents[1] / "src" / "font_data.rs"
    body = "\n\n".join([FONT_HEADER.rstrip()] + [build_font(*spec) for spec in FONTS]) + "\n"
    target.write_text(body, encoding="utf-8")
    print(f"wrote {target} ({len(body)} bytes)")


if __name__ == "__main__":
    main()
