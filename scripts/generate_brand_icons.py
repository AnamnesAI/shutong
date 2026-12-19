#!/usr/bin/env python3
"""Generate Shutong brand assets from docs/logo/mark.svg.

Requires Python Pillow and Node.js sharp (resolved normally or via NODE_PATH).
Run from any directory: python3 scripts/generate_brand_icons.py
"""

from io import BytesIO
from pathlib import Path
import argparse
import subprocess
import shutil
import tempfile

from PIL import Image, ImageCms, ImageDraw


ROOT = Path(__file__).resolve().parents[1]
LOGO = ROOT / "docs/logo"
ICONS = ROOT / "desktop/src-tauri/icons"
PUBLIC = ROOT / "desktop/ui/public"
BACKGROUND = "#F7F8FC"
PROFILE = ImageCms.ImageCmsProfile(ImageCms.createProfile("sRGB")).tobytes()
RENDER = """
const sharp = require('sharp');
const fs = require('node:fs');
sharp(fs.readFileSync(0), {density: 288}).resize(Number(process.argv[1]))
  .png().toBuffer().then(b => process.stdout.write(b)).catch(e => {
    console.error(e); process.exit(1);
  });
"""


def render(svg: str, size: int) -> Image.Image:
    png = subprocess.run(
        ["node", "-e", RENDER, str(size)], input=svg.encode(),
        stdout=subprocess.PIPE, check=True,
    ).stdout
    return Image.open(BytesIO(png)).convert("RGBA")


def save_png(image: Image.Image, path: Path, size: int) -> None:
    image.resize((size, size), Image.Resampling.LANCZOS).save(
        path, icc_profile=PROFILE, optimize=True,
    )


def generate_tray(mark: str) -> None:
    # tray-icon displays an 18pt image on macOS; 36px supplies Retina pixels.
    # Template rendering uses alpha only. Never flatten onto the App background.
    template = mark.replace('viewBox="0 0 1024 1024"', 'viewBox="140 140 744 744"')
    template = template.replace("#345CFF", "#000000").replace("#DFFF63", "#000000")
    save_png(render(template, 144), ICONS / "tray-template.png", 36)


def generate_macos(mark: str) -> None:
    # Traditional ICNS on macOS 15 needs its own rounded silhouette and padding.
    # Keep the shared mark unchanged, scaled inside an 824px continuous-corner tile.
    artwork = mark[mark.index("  <path"):mark.index("</svg>")]
    macos_svg = (
        '<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 1024 1024" fill="none">\n'
        '  <title>Shutong macOS app icon</title>\n'
        f'  <path fill="{BACKGROUND}" d="M350 100H674C840 100 924 184 924 350V674'
        'C924 840 840 924 674 924H350C184 924 100 840 100 674V350'
        'C100 184 184 100 350 100Z"/>\n'
        '  <g transform="translate(92.16 92.16) scale(.82)">\n'
        + artwork + '  </g>\n</svg>\n'
    )
    (LOGO / "icon-macos.svg").write_text(macos_svg)
    master = render(macos_svg, 4096)
    save_png(master, LOGO / "icon-macos.png", 1024)
    if shutil.which("iconutil"):
        with tempfile.TemporaryDirectory(prefix="shutong-brand-") as temp:
            iconset = Path(temp) / "Shutong.iconset"
            iconset.mkdir()
            for logical in (16, 32, 128, 256, 512):
                for scale in (1, 2):
                    suffix = "@2x" if scale == 2 else ""
                    save_png(master, iconset / f"icon_{logical}x{logical}{suffix}.png", logical * scale)
            subprocess.run(["iconutil", "-c", "icns", str(iconset), "-o", str(ICONS / "icon.icns")], check=True)
    else:
        master.resize((1024, 1024), Image.Resampling.LANCZOS).save(ICONS / "icon.icns", icc_profile=PROFILE)

    preview = Image.new("RGB", (960, 440), "#E1E5ED")
    draw = ImageDraw.Draw(preview)
    for x, bg, ink, label in [(0, "#E1E5ED", "#263249", "macOS / LIGHT"), (480, "#222936", "#EFF3FF", "macOS / DARK")]:
        draw.rectangle((x, 0, x + 479, 439), fill=bg)
        draw.text((x + 30, 22), label, fill=ink, font_size=19)
        for dx, y, size in [(15, 75, 300), (340, 105, 96), (355, 240, 64)]:
            icon = master.resize((size, size), Image.Resampling.LANCZOS)
            preview.paste(icon, (x + dx, y), icon)
    preview.save(LOGO / "macos-icon-preview.png", icc_profile=PROFILE)


def main() -> None:
    parser = argparse.ArgumentParser(description=__doc__)
    scope = parser.add_mutually_exclusive_group()
    scope.add_argument("--tray-only", action="store_true", help="Only regenerate the transparent macOS template")
    scope.add_argument("--macos-only", action="store_true", help="Only regenerate the rounded macOS app icon")
    args = parser.parse_args()
    mark = (LOGO / "mark.svg").read_text()
    if args.macos_only:
        generate_macos(mark)
        print("Generated rounded macOS icon.icns and macOS master/preview assets.")
        return
    generate_tray(mark)
    if args.tray_only:
        print("Generated transparent 36px tray-template.png (18pt @2x).")
        return
    # Compact transparent framing for the browser tab and inline brand image.
    favicon = mark.replace('viewBox="0 0 1024 1024"', 'viewBox="140 140 744 744"')
    (PUBLIC / "favicon.svg").write_text(favicon)
    # Shared full-bleed master; macOS ICNS gets its own rounded, padded canvas below.
    master_svg = mark.replace(
        "</title>",
        f'</title>\n  <path fill="{BACKGROUND}" d="M0 0h1024v1024H0z"/>',
    )
    (LOGO / "icon-master.svg").write_text(master_svg)
    master = render(master_svg, 4096)
    save_png(master, LOGO / "icon-master.png", 1024)
    pngs = {
        "icon.png": 512, "32x32.png": 32, "128x128.png": 128,
        "128x128@2x.png": 256, "StoreLogo.png": 50,
        **{f"Square{n}x{n}Logo.png": n for n in (30, 44, 71, 89, 107, 142, 150, 284, 310)},
    }
    for name, size in pngs.items():
        save_png(master, ICONS / name, size)
    icon = master.resize((1024, 1024), Image.Resampling.LANCZOS)
    generate_macos(mark)
    icon.save(ICONS / "icon.ico", sizes=[(n, n) for n in (16, 24, 32, 48, 64, 128, 256)])

    # Actual-size small-icon checks plus light/dark inline-brand previews.
    preview = Image.new("RGB", (1120, 700), BACKGROUND)
    draw = ImageDraw.Draw(preview)
    draw.text((40, 25), "SHUTONG / MEMORY SPARK", fill="#263249", font_size=22)
    app = icon.resize((440, 440), Image.Resampling.LANCZOS)
    preview.paste(app, (20, 90), app)
    for y, bg, ink in [(95, "#FFFFFF", "#263249"), (255, "#171D28", "#EFF3FF")]:
        draw.rounded_rectangle((505, y, 1080, y + 130), radius=16, fill=bg)
        small = render(favicon, 38)
        preview.paste(small, (535, y + 42), small)
        draw.text((590, y + 37), "Shutong", fill=ink, font_size=23)
        draw.text((590, y + 71), "AI MEMORY SYSTEM", fill=ink, font_size=12)
    draw.text((520, 435), "FAVICON / NATIVE PIXEL SIZES", fill="#263249", font_size=16)
    x = 520
    for size in (16, 24, 28, 32, 38, 64):
        small = render(favicon, size * 4).resize((size, size), Image.Resampling.LANCZOS)
        preview.paste(small, (x, 480), small)
        draw.text((x, 558), str(size), fill="#586174", font_size=13)
        x += size + 36
    draw.text((45, 625), "COBALT #345CFF    /    LIME #DFFF63    /    PAPER #F7F8FC", fill="#263249", font_size=19)
    preview.save(LOGO / "brand-preview.png", icc_profile=PROFILE)
    print(f"Generated {len(pngs) + 2} platform icons, tray-template.png, favicon.svg and master/preview assets.")


if __name__ == "__main__":
    main()
