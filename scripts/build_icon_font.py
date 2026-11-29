#!/usr/bin/env python3
"""Build WaybarUsageIcons.ttf from official brand SVGs in assets/icons/.

Run with:
    uv run --with fonttools --with lxml --with skia-pathops scripts/build_icon_font.py
"""
from __future__ import annotations

from pathlib import Path
import xml.etree.ElementTree as ET

import pathops
from fontTools.fontBuilder import FontBuilder
from fontTools.pens.boundsPen import BoundsPen
from fontTools.pens.cu2quPen import Cu2QuPen
from fontTools.pens.recordingPen import RecordingPen
from fontTools.pens.transformPen import TransformPen
from fontTools.pens.ttGlyphPen import TTGlyphPen
from fontTools.svgLib.path import SVGPath

ROOT = Path(__file__).resolve().parent.parent
ICONS_DIR = ROOT / "assets" / "icons"
OUT_FONT = ROOT / "assets" / "fonts" / "WaybarUsageIcons.ttf"

FONT_FAMILY = "WaybarUsageIcons"
UPM = 1000
ASCENT = 880
DESCENT = -120
ADVANCE = 1080
TARGET_SIZE = 960.0
CENTER_X = 540.0
CENTER_Y = 380.0  # Optical center aligned with JetBrainsMono digits/cap-height

GLYPHS = [
    (0xE900, "claude", "claude.svg", 960.0),
    (0xE901, "codex", "codex.svg", 960.0),
    (0xE902, "agy", "agy.svg", 950.0),
    (0xE903, "grok", "grok.svg", 990.0),
    (0xE904, "muse", "muse.svg", 1020.0),
]


def load_svg_as_tt_glyph(svg_path: Path, target_size: float = TARGET_SIZE):
    tree = ET.parse(svg_path)
    root = tree.getroot()
    fill_rule = root.attrib.get("fill-rule", "nonzero")
    for elem in root.iter():
        if "fill-rule" in elem.attrib:
            fill_rule = elem.attrib["fill-rule"]

    # Parse raw SVG coordinates (Y increases downward)
    raw_rec = RecordingPen()
    SVGPath(str(svg_path)).draw(raw_rec)

    # Normalize winding via Skia PathOps (handles evenodd -> nonzero cleanly!)
    sk_path = pathops.Path()
    raw_rec.replay(sk_path.getPen())
    if fill_rule == "evenodd":
        sk_path.fillType = pathops.FillType.EVEN_ODD
    else:
        sk_path.fillType = pathops.FillType.WINDING
    # Simplify converts even-odd into non-overlapping nonzero contours
    simplified = pathops.simplify(sk_path, fix_winding=True, keep_starting_points=False)

    # Compute bounds in SVG space
    bpen = BoundsPen(None)
    simplified.draw(bpen)
    if not bpen.bounds:
        raise ValueError(f"Empty SVG bounds for {svg_path}")
    xmin, ymin, xmax, ymax = bpen.bounds
    bw = xmax - xmin
    bh = ymax - ymin
    scale = target_size / max(bw, bh)
    cx = (xmin + xmax) / 2.0
    cy = (ymin + ymax) / 2.0

    # Flip Y (SVG Y-down -> Font Y-up) and center at (CENTER_X, CENTER_Y)
    # Note: flipping Y reverses winding, so we also reverse direction via PathOps clockwise
    tx = CENTER_X - cx * scale
    ty = CENTER_Y + cy * scale
    matrix = (scale, 0.0, 0.0, -scale, tx, ty)

    flipped = pathops.Path()
    tpen = TransformPen(flipped.getPen(), matrix)
    simplified.draw(tpen)
    # TrueType glyf requires clockwise outer contours, counter-clockwise holes
    final_path = pathops.simplify(flipped, clockwise=True)

    tt_pen = TTGlyphPen(None)
    cu2qu = Cu2QuPen(tt_pen, max_err=1.0, reverse_direction=False)
    final_path.draw(cu2qu)
    return tt_pen.glyph()


def main() -> None:
    OUT_FONT.parent.mkdir(parents=True, exist_ok=True)

    glyph_order = [".notdef"] + [name for _, name, _, _ in GLYPHS]
    cmap = {cp: name for cp, name, _, _ in GLYPHS}

    empty_pen = TTGlyphPen(None)
    glyf_table = {".notdef": empty_pen.glyph()}
    hmtx = {".notdef": (500, 0)}

    for cp, name, filename, target_size in GLYPHS:
        svg_file = ICONS_DIR / filename
        glyph = load_svg_as_tt_glyph(svg_file, target_size)
        glyph.recalcBounds(None)
        glyf_table[name] = glyph
        lsb = glyph.xMin if glyph.numberOfContours > 0 else 0
        hmtx[name] = (ADVANCE, lsb)
        print(f"Built U+{cp:04X} {name:8s} from {filename} (contours={glyph.numberOfContours}, bounds=({glyph.xMin},{glyph.yMin})..({glyph.xMax},{glyph.yMax}))")

    fb = FontBuilder(UPM, isTTF=True)
    fb.setupGlyphOrder(glyph_order)
    fb.setupCharacterMap(cmap)
    fb.setupGlyf(glyf_table)
    fb.setupHorizontalMetrics(hmtx)
    fb.setupHorizontalHeader(ascent=ASCENT, descent=DESCENT)
    fb.setupNameTable(
        {
            "familyName": FONT_FAMILY,
            "styleName": "Regular",
            "uniqueFontIdentifier": f"{FONT_FAMILY}-Regular-1.0",
            "fullName": f"{FONT_FAMILY} Regular",
            "version": "Version 1.000",
            "psName": f"{FONT_FAMILY}-Regular",
        }
    )
    fb.setupOS2(
        sTypoAscender=ASCENT,
        sTypoDescender=DESCENT,
        usWinAscent=ASCENT,
        usWinDescent=-DESCENT,
    )
    fb.setupPost()

    fb.save(str(OUT_FONT))
    print(f"Saved {OUT_FONT} ({OUT_FONT.stat().st_size} bytes)")


if __name__ == "__main__":
    main()
