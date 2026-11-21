import re
import sys
import unittest
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parent))
from generate_font import CHARS, REQUIRED_UI_TEXT, validate_charset


def parse_fonts(text: str) -> dict:
    fonts = {}
    for part in re.split(r"(?=pub static FONT_)", text)[1:]:
        name = re.match(r"pub static (FONT_[A-Z0-9_]+)", part).group(1)
        ascent = int(re.search(r"ascent: (-?\d+)", part).group(1))
        glyphs = {}
        for block in re.findall(r"Glyph \{(.*?)\}", part, re.S):
            codepoint = int(re.search(r"codepoint: (\d+)", block).group(1))
            width = int(re.search(r"width: (\d+)", block).group(1))
            height = int(re.search(r"height: (\d+)", block).group(1))
            y_offset = int(re.search(r"y_offset: (-?\d+)", block).group(1))
            alpha_match = re.search(r"alpha: &\[(.*?)\]", block, re.S)
            alpha = b""
            if alpha_match:
                alpha = bytes(
                    int(value, 16)
                    for value in re.findall(r"0x([0-9A-Fa-f]{2})", alpha_match.group(1))
                )
            glyphs[codepoint] = {
                "width": width,
                "height": height,
                "y_offset": y_offset,
                "alpha": alpha,
            }
        fonts[name] = {"ascent": ascent, "glyphs": glyphs}
    return fonts


def visible_pixels(font: dict, glyph: dict, baseline: int, window_h: int) -> int:
    top = baseline + glyph["y_offset"]
    bottom = top + glyph["height"]
    count = 0
    for row in range(max(top, 0), min(bottom, window_h)):
        for column in range(glyph["width"]):
            index = (row - top) * glyph["width"] + column
            if index // 2 >= len(glyph["alpha"]):
                continue
            shift = 4 if column % 2 == 0 else 0
            if (glyph["alpha"][index // 2] >> shift) & 0x0F:
                count += 1
    return count


class FontCoverageTest(unittest.TestCase):
    def test_charset_is_sorted_unique_and_covers_ui(self) -> None:
        validate_charset()
        self.assertEqual(CHARS, sorted(set(CHARS)))
        self.assertFalse(set(REQUIRED_UI_TEXT) - set(CHARS))

    def test_generated_fonts_have_visible_glyphs(self) -> None:
        source = Path(__file__).resolve().parents[1] / "src" / "font_data.rs"
        self.assertTrue(source.exists(), "run tools/generate_font.py first")
        text = source.read_text(encoding="utf-8")
        required = set(REQUIRED_UI_TEXT) - {" "}
        for font_name in re.findall(r"pub static (FONT_[A-Z0-9_]+): Font", text):
            start = text.index(f"pub static {font_name}: Font")
            end = text.find("pub static FONT_", start + 1)
            block = text[start:] if end < 0 else text[start:end]
            glyphs = {
                int(codepoint): (int(width), int(height))
                for codepoint, width, height in re.findall(
                    r"codepoint: (\d+),\s+width: (\d+),\s+height: (\d+)", block
                )
            }
            missing = sorted(ord(ch) for ch in required if ord(ch) not in glyphs)
            empty = sorted(
                ord(ch)
                for ch in required
                if ord(ch) in glyphs and (glyphs[ord(ch)][0] == 0 or glyphs[ord(ch)][1] == 0)
            )
            self.assertFalse(missing, f"{font_name}: missing {missing!r}")
            self.assertFalse(empty, f"{font_name}: empty {empty!r}")

    def test_glyphs_fit_render_windows(self) -> None:
        source = Path(__file__).resolve().parents[1] / "src" / "font_data.rs"
        fonts = parse_fonts(source.read_text(encoding="utf-8"))
        windows = {
            "FONT_13_REG": (18, 20),
            "FONT_15_REG": (20, 24, 26, 27),
            "FONT_13_BOLD": (18, 20),
            "FONT_18_BOLD": (24,),
            "FONT_44_BOLD": (52,),
            "FONT_58_BOLD": (84,),
        }
        required = set(REQUIRED_UI_TEXT) - {" "}
        for font_name, heights in windows.items():
            font = fonts[font_name]
            baseline = font["ascent"]
            for codepoint in sorted(ord(ch) for ch in required):
                glyph = font["glyphs"][codepoint]
                if glyph["width"] == 0 or glyph["height"] == 0:
                    continue
                top = baseline + glyph["y_offset"]
                bottom = top + glyph["height"]
                for height in heights:
                    self.assertGreaterEqual(top, 0, f"{font_name} U+{codepoint:04X} top")
                    self.assertLessEqual(bottom, height, f"{font_name} U+{codepoint:04X} bottom")

    def test_render_baseline_is_local_for_y68_and_y287(self) -> None:
        source = Path(__file__).resolve().parents[1] / "src" / "font_data.rs"
        fonts = parse_fonts(source.read_text(encoding="utf-8"))
        cases = (
            ("FONT_44_BOLD", "68", 52),
            ("FONT_15_REG", "Атмосферное давление:", 20),
        )
        for font_name, text, height in cases:
            font = fonts[font_name]
            baseline = font["ascent"]
            pixels = sum(
                visible_pixels(font, font["glyphs"][ord(ch)], baseline, height)
                for ch in text
                if ch != " "
            )
            self.assertGreater(pixels, 0, f"{font_name}: {text!r} at baseline {baseline}")

    def test_small_fonts_have_soft_antialiasing(self) -> None:
        source = Path(__file__).resolve().parents[1] / "src" / "font_data.rs"
        fonts = parse_fonts(source.read_text(encoding="utf-8"))
        for font_name in ("FONT_13_REG", "FONT_13_BOLD", "FONT_15_REG"):
            soft = 0
            for glyph in fonts[font_name]["glyphs"].values():
                for byte in glyph["alpha"]:
                    for nibble in (byte >> 4, byte & 0x0F):
                        if 0 < nibble < 15:
                            soft += 1
            self.assertGreater(soft, 0, f"{font_name}: no soft antialiasing")


if __name__ == "__main__":
    unittest.main()
