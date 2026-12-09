#!/usr/bin/env python3
"""生成 qs-todo 的应用图标与菜单栏模板图标（可重复执行，输出确定）。

产物（提交进 git，构建不依赖 python）：
  crates/qs-app/assets/app-icon.png          1024×1024 主图标（Dock / .app）
  crates/qs-app/assets/app-icon-{16..512}.png 各尺寸位图（Linux/Windows 图标、icns 素材）
  crates/qs-app/assets/tray-icon.png         36×36 纯黑 alpha 模板图（macOS 菜单栏 NSStatusItem）

设计：圆角方形底 + #0A6CFF→#0053CC 斜向渐变 + 白色粗勾与圆点。
用法：python3 scripts/gen-app-icon.py
依赖：Pillow（macOS 自带 python3 已装）。
"""

from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

ASSETS = Path(__file__).resolve().parent.parent / "crates" / "qs-app" / "assets"

MASTER = 1024
SS = 2  # 超采样倍数：按 2048 绘制再缩回 1024，边缘更干净

BLUE_TOP = (0x0A, 0x6C, 0xFF)
BLUE_BOTTOM = (0x00, 0x53, 0xCC)
WHITE = (255, 255, 255, 255)


def diagonal_gradient(size: int) -> Image.Image:
    """#0A6CFF → #0053CC 的左上到右下斜向渐变（低分辨率逐像素生成后放大，足够平滑）。"""
    low = 256
    image = Image.new("RGB", (low, low))
    pixels = image.load()
    for y in range(low):
        for x in range(low):
            t = (x + y) / (2 * (low - 1))
            pixels[x, y] = tuple(round(a + (b - a) * t) for a, b in zip(BLUE_TOP, BLUE_BOTTOM))
    return image.resize((size, size), Image.BICUBIC)


def draw_app_icon() -> Image.Image:
    size = MASTER * SS
    inset = 100 * SS  # 苹果图标网格：内容 824×824
    radius = 185 * SS

    canvas = Image.new("RGBA", (size, size), (0, 0, 0, 0))

    # 底部柔和投影：让图标在浅色 Dock 上也有层次。
    shadow = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    ImageDraw.Draw(shadow).rounded_rectangle(
        [inset, inset + 10 * SS, size - inset, size - inset + 10 * SS],
        radius=radius,
        fill=(0, 0, 0, 90),
    )
    canvas.alpha_composite(shadow.filter(ImageFilter.GaussianBlur(18 * SS)))

    # 把渐变裁进圆角方形。
    mask = Image.new("L", (size, size), 0)
    ImageDraw.Draw(mask).rounded_rectangle(
        [inset, inset, size - inset, size - inset], radius=radius, fill=255
    )
    body = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    body.paste(diagonal_gradient(size), (0, 0))
    body.putalpha(mask)
    canvas.alpha_composite(body)

    # 左上角高光，避免大面积纯色显得发闷。
    gloss = Image.new("L", (size, size), 0)
    ImageDraw.Draw(gloss).ellipse(
        [inset - 120 * SS, inset - 260 * SS, inset + 700 * SS, inset + 420 * SS], fill=46
    )
    gloss = Image.composite(
        gloss.filter(ImageFilter.GaussianBlur(70 * SS)), Image.new("L", (size, size), 0), mask
    )
    highlight = Image.new("RGBA", (size, size), WHITE)
    highlight.putalpha(gloss)
    canvas.alpha_composite(highlight)

    # 白色粗勾（圆头圆角）＋ 右下角圆点：勾表示「已完成」，圆点作为 todo 的标点。
    draw = ImageDraw.Draw(canvas)
    check = [(280 * SS, 530 * SS), (430 * SS, 670 * SS), (745 * SS, 350 * SS)]
    stroke = 100 * SS
    draw.line(check, fill=WHITE, width=stroke, joint="curve")
    cap = stroke / 2
    for x, y in (check[0], check[-1]):
        draw.ellipse([x - cap, y - cap, x + cap, y + cap], fill=WHITE)
    dot_r = 42 * SS
    dot = (792 * SS, 604 * SS)
    draw.ellipse(
        [dot[0] - dot_r, dot[1] - dot_r, dot[0] + dot_r, dot[1] + dot_r], fill=WHITE
    )

    return canvas.resize((MASTER, MASTER), Image.LANCZOS)


def draw_tray_icon() -> Image.Image:
    """36×36 纯黑 + alpha 的模板图：勾选框轮廓 + 勾（菜单栏自动反色）。"""
    scale = 8
    size = 36 * scale
    canvas = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    draw = ImageDraw.Draw(canvas)
    ink = (0, 0, 0, 255)
    # 勾选框：留 2pt 边距，圆角半径 5pt，描边 2.4pt。
    pad = 4 * scale
    stroke = round(2.4 * scale)
    draw.rounded_rectangle(
        [pad, pad, size - pad, size - pad], radius=5 * scale, outline=ink, width=stroke
    )
    check = [(11 * scale, 18 * scale), (16 * scale, 23 * scale), (26 * scale, 12 * scale)]
    width = round(3.2 * scale)
    draw.line(check, fill=ink, width=width, joint="curve")
    cap = width / 2
    for x, y in (check[0], check[-1]):
        draw.ellipse([x - cap, y - cap, x + cap, y + cap], fill=ink)
    return canvas.resize((36, 36), Image.LANCZOS)


def main() -> None:
    ASSETS.mkdir(parents=True, exist_ok=True)

    icon = draw_app_icon()
    icon.save(ASSETS / "app-icon.png", optimize=True)
    for px in (16, 32, 64, 128, 256, 512):
        icon.resize((px, px), Image.LANCZOS).save(ASSETS / f"app-icon-{px}.png", optimize=True)

    draw_tray_icon().save(ASSETS / "tray-icon.png", optimize=True)

    for path in sorted(ASSETS.glob("*.png")):
        print(f"{path.relative_to(ASSETS.parent.parent.parent)}  {path.stat().st_size} B")


if __name__ == "__main__":
    main()
