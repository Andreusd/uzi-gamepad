#!/usr/bin/env python3
"""Generate crisp, minimalist 24x24 system tray icons for UziController.

Matches the shared UziDrive / UziLibrary / UziClaw tray aesthetic:
clean bright silhouette + minimal dark interior details + single bottom-right status dot.
"""

from __future__ import annotations

import math
from pathlib import Path

import cairo

ICONS_DIR = Path(__file__).resolve().parent


def draw_icon(
    out_path: Path,
    badge_rgba: tuple[float, float, float, float] | None = None,
) -> None:
    size = 24
    surf = cairo.ImageSurface(cairo.FORMAT_ARGB32, size, size)
    ctx = cairo.Context(surf)
    ctx.set_antialias(cairo.ANTIALIAS_BEST)
    ctx.set_line_cap(cairo.LINE_CAP_ROUND)
    ctx.set_line_join(cairo.LINE_JOIN_ROUND)

    # Clean, bold gamepad silhouette filling the 24x24 tray footprint
    ctx.move_to(7.0, 5.5)
    ctx.line_to(17.0, 5.5)
    # Right shoulder and grip
    ctx.curve_to(20.2, 5.5, 22.0, 8.2, 22.3, 12.6)
    ctx.curve_to(22.6, 16.4, 21.1, 19.0, 19.0, 19.0)
    ctx.curve_to(17.4, 19.0, 16.4, 17.4, 15.3, 15.4)
    # Center bridge
    ctx.line_to(8.7, 15.4)
    # Left grip and shoulder
    ctx.curve_to(7.6, 17.4, 6.6, 19.0, 5.0, 19.0)
    ctx.curve_to(2.9, 19.0, 1.4, 16.4, 1.7, 12.6)
    ctx.curve_to(2.0, 8.2, 3.8, 5.5, 7.0, 5.5)
    ctx.close_path()

    # Crisp bright body matching UziDrive's active chassis palette
    ctx.set_source_rgba(0.88, 0.91, 0.96, 0.96)
    ctx.fill_preserve()
    ctx.set_line_width(1.1)
    ctx.set_source_rgba(0.10, 0.11, 0.14, 0.85)
    ctx.stroke()

    # Simple dark D-pad on the left
    ctx.set_source_rgba(0.14, 0.16, 0.20, 0.92)
    ctx.set_line_width(1.8)
    ctx.move_to(7.2, 8.8)
    ctx.line_to(7.2, 12.6)
    ctx.move_to(5.3, 10.7)
    ctx.line_to(9.1, 10.7)
    ctx.stroke()

    # Two clean action buttons on the right (bold & readable at 24x24)
    ctx.set_source_rgba(0.14, 0.16, 0.20, 0.92)
    for bx, by in ((15.4, 11.4), (18.2, 9.6)):
        ctx.arc(bx, by, 1.35, 0, 2 * math.pi)
        ctx.fill()

    # Bottom-right status badge dot (exact match to UziDrive / UziLibrary / UziClaw)
    if badge_rgba is not None:
        ctx.arc(19.0, 19.0, 3.5, 0, 2 * math.pi)
        ctx.set_source_rgba(0.10, 0.10, 0.12, 0.95)
        ctx.fill()

        ctx.arc(19.0, 19.0, 2.6, 0, 2 * math.pi)
        ctx.set_source_rgba(*badge_rgba)
        ctx.fill()

        ctx.set_line_width(0.5)
        ctx.set_source_rgba(0.05, 0.05, 0.05, 0.65)
        ctx.stroke()

    surf.write_to_png(str(out_path))
    print(f"Generated {out_path.name}")


def generate_all() -> None:
    ICONS_DIR.mkdir(parents=True, exist_ok=True)
    # Clean up any legacy multi-badge icons
    for old in ICONS_DIR.glob("uzicontroller-*-2.png"):
        old.unlink(missing_ok=True)

    draw_icon(ICONS_DIR / "uzicontroller-ok.png", badge_rgba=(0.20, 0.85, 0.35, 1.0))
    draw_icon(ICONS_DIR / "uzicontroller-low.png", badge_rgba=(0.95, 0.72, 0.15, 1.0))
    draw_icon(ICONS_DIR / "uzicontroller-critical.png", badge_rgba=(0.92, 0.25, 0.22, 1.0))
    draw_icon(ICONS_DIR / "uzicontroller-charging.png", badge_rgba=(0.22, 0.65, 1.00, 1.0))


if __name__ == "__main__":
    generate_all()
