#!/usr/bin/env python3
"""生成 qs-todo 的应用图标（Dock / .app）与菜单栏彩色图标（NSStatusItem），可重复执行、输出确定。

风格源（设计稿，唯一口径，改图先改这一份）：
  crates/qs-app/assets/icon-src/app-icon.svg        1024 网格：squircle 蓝底 + 白勾，18pt 勾形网格

本脚本不渲染 SVG（不引入 svg 库），只用 Pillow 按同一组常量重画；产物与设计稿的对应关系如下，
脚本启动时会逐项校验（改稿漏改常量直接报错退出，避免位图与 SVG 风格漂移）：

  常量                    SVG 里的写法                 说明
  TRAY_CANVAS_PT          viewBox="0 0 18 18"          勾形所在的 18pt 设计网格
  STROKE_PT               stroke-width="1.5"           全图唯一线宽（@2x 3px）
  GRAPHIC_PT              frame 外沿 2 → 16            勾形占 14×14pt，四周 2pt 留白
  CHECK_PTS               path id="check" d="…"         勾的三个端点，与 SVG 逐字一致
  APP_CANVAS / APP_MARGIN 宽高 1024 / 内容方 100..924     Apple 图标网格（四边各留 100）
  APP_SQUIRCLE_N          squircle path 的采样公式       |x|^4.5+|y|^4.5=1，实测拟合系统图标
  BLUE_TOP / BLUE_BOTTOM  linearGradient 两端的 stop    品牌蓝，左上 → 右下
  GLOSS_ALPHA             radialGradient 中心的不透明度 顶部柔光，压住大面积纯色
  勾的映射                  glyph 的 transform           18pt 网格的勾整体缩放到 824：见 _glyph_px

产物（提交进 git，构建不依赖 python）：
  crates/qs-app/assets/app-icon.png            1024×1024 主图标（Dock / .app / icns 512@2x）
  crates/qs-app/assets/app-icon-{16..512}.png  各尺寸位图（icns 与 Linux/Windows 图标）
  crates/qs-app/assets/tray-icon.png           36×36 彩色品牌图（18pt @2x，菜单栏保持品牌色）

用法：python3 scripts/gen-app-icon.py
依赖：Pillow（macOS 自带 python3 已装）。
"""

import math
import re
from pathlib import Path

from PIL import Image, ImageDraw, ImageFilter

ASSETS = Path(__file__).resolve().parent.parent / "crates" / "qs-app" / "assets"
ICON_SRC = ASSETS / "icon-src"

# ---- 18pt 设计网格（勾形坐标，对应 app-icon.svg 的 glyph 映射）----
TRAY_CANVAS_PT = 18.0  # 菜单栏图标画布（pt，勾形设计网格）
TRAY_PX = 36  # @2x 导出尺寸
STROKE_PT = 1.5  # 唯一线宽
GRAPHIC_PT = 14.0  # 图形外沿占 14×14pt，四周留白 2pt
# 勾的三个端点（18pt 网格，含圆头端点）
CHECK_PTS = ((5.5, 8.9), (8.05, 11.45), (12.55, 6.55))

# ---- 1024 图标网格（= app-icon.svg）----
APP_CANVAS = 1024  # 主图标边长
APP_MARGIN = 100  # 内容方 824×824 居中（Apple 图标网格）
APP_SQUIRCLE_N = 4.5  # 超椭圆指数：45° 方向外扩 1.21×半宽（实测系统图标拟合值）
APP_SIZES = (16, 32, 64, 128, 256, 512)  # 除 1024 主图外的导出尺寸
BLUE_TOP = (0x0A, 0x6C, 0xFF)
BLUE_BOTTOM = (0x00, 0x53, 0xCC)
GLOSS_ALPHA = 0.12  # 顶部柔光中心强度（0..1）
WHITE = (255, 255, 255)


def _grid_check() -> None:
    """校验常量与设计稿 app-icon.svg 一致：改稿漏改常量时直接失败，而不是悄悄产出走样的位图。"""
    app_svg = (ICON_SRC / "app-icon.svg").read_text()

    found = re.search(r'id="check"\s+d="([^"]+)"', app_svg)
    if found is None:
        raise SystemExit("error: 找不到 app-icon.svg 的 id=\"check\" 勾形")
    points = [float(v) for v in re.findall(r"-?\d+(?:\.\d+)?", found.group(1).strip())]
    if len(points) % 2:
        raise SystemExit(f"error: 勾形 d 坐标个数为奇数：{found.group(1)}")
    for got, want in zip(zip(points[0::2], points[1::2]), CHECK_PTS):
        if abs(got[0] - want[0]) > 1e-9 or abs(got[1] - want[1]) > 1e-9:
            raise SystemExit(f"error: 勾形 {got} 与 CHECK_PTS {want} 不一致：改图请同步脚本常量")

    stroke = float(re.search(r'stroke-width="([\d.]+)"', app_svg).group(1))
    if stroke != STROKE_PT:
        raise SystemExit(f"error: app-icon.svg 线宽 {stroke} != STROKE_PT {STROKE_PT}")

    # 内容方：app-icon.svg 的 squircle 外接框应正好是 APP_MARGIN..APP_CANVAS-APP_MARGIN。
    squircle = re.search(r'id="squircle-clip".*?<path d="([^"]+)"', app_svg, re.S)
    brand = re.search(r'<linearGradient id="brand".*?</linearGradient>', app_svg, re.S)
    stops = re.findall(r'stop-color="#([0-9A-Fa-f]{6})"', brand.group(0)) if brand else []
    if squircle is None or len(stops) != 2:
        raise SystemExit("error: app-icon.svg 缺少 squircle path 或品牌渐变的两个 stop")
    coords = [float(v) for v in re.findall(r"-?\d+(?:\.\d+)?", squircle.group(1))]
    xs, ys = coords[0::2], coords[1::2]
    expect = (APP_MARGIN, APP_CANVAS - APP_MARGIN)
    if (round(min(xs), 2), round(max(xs), 2)) != expect or (round(min(ys), 2), round(max(ys), 2)) != expect:
        raise SystemExit(
            f"error: app-icon.svg squircle 外接框 {min(xs):.2f}..{max(xs):.2f} "
            f"!= 内容方 {expect[0]}..{expect[1]}（同步 APP_MARGIN/APP_CANVAS）"
        )
    want_stops = tuple(f"{r:02X}{g:02X}{b:02X}" for r, g, b in (BLUE_TOP, BLUE_BOTTOM))
    if tuple(stop.upper() for stop in stops) != want_stops:
        raise SystemExit(f"error: app-icon.svg 渐变 {stops} != BLUE_TOP/BLUE_BOTTOM {want_stops}")


def _supersample(target_px: int) -> int:
    """超采样倍数：先把画布抬到 ≥768px 再落回，小尺寸边缘才不含糊（且每档独立成图）。"""
    return max(3, min(32, round(768 / target_px)))


def _glyph_px(size_px: float, margin: float) -> tuple[list[tuple[float, float]], int]:
    """把 18pt 网格里的勾映射到当前画布：图形外沿（2..16pt）↔ 内容方（margin..size-margin）。

    这就是 app-icon.svg 里 `translate(100,100) scale(824/14) translate(-2,-2)` 的等价写法，
    所以菜单栏图标和 Dock 图标用的是同一比例、同一条勾。
    """
    inset = (TRAY_CANVAS_PT - GRAPHIC_PT) / 2
    scale = (size_px - 2 * margin) / GRAPHIC_PT
    pts = [((x - inset) * scale + margin, (y - inset) * scale + margin) for x, y in CHECK_PTS]
    return pts, round(STROKE_PT * scale)


def _stroke_check(canvas: Image.Image, pts: list[tuple[float, float]], width: int, ink) -> None:
    """圆头圆角的粗勾：Pillow 的 line 只负责线段和圆角转折，端点圆头自己补。"""
    draw = ImageDraw.Draw(canvas)
    draw.line(pts, fill=ink, width=width, joint="curve")
    radius = width / 2
    for x, y in (pts[0], pts[-1]):
        draw.ellipse([x - radius, y - radius, x + radius, y + radius], fill=ink)


def _brand_gradient(size_px: int, margin: float) -> Image.Image:
    """内容方内的品牌蓝斜向渐变。

    内容方之外沿用边缘色（不是透明），这样缩小后边缘像素不会和透明区混色发黑。
    """
    low = 128
    image = Image.new("RGB", (low, low))
    pixels = image.load()
    span = size_px - 2 * margin
    for y in range(low):
        for x in range(low):
            tx = (x / (low - 1) * size_px - margin) / span
            ty = (y / (low - 1) * size_px - margin) / span
            t = min(1.0, max(0.0, (tx + ty) / 2))
            pixels[x, y] = tuple(
                round(a + (b - a) * t) for a, b in zip(BLUE_TOP, BLUE_BOTTOM)
            )
    return image.resize((size_px, size_px), Image.BICUBIC)


def _apply_gloss(rgb: Image.Image, size_px: int) -> Image.Image:
    """顶部柔光：白色椭圆 + 高斯模糊，按 GLOSS_ALPHA 混进 RGB（alpha 不动，边缘不受影响）。"""
    gloss = Image.new("L", (size_px, size_px), 0)
    cx, cy, rx, ry = 0.30 * size_px, 0.22 * size_px, 0.62 * size_px, 0.42 * size_px
    ImageDraw.Draw(gloss).ellipse([cx - rx, cy - ry, cx + rx, cy + ry], fill=round(255 * GLOSS_ALPHA))
    gloss = gloss.filter(ImageFilter.GaussianBlur(0.06 * size_px))
    return Image.composite(Image.new("RGB", (size_px, size_px), WHITE), rgb, gloss)


def _squircle_mask(size_px: int, margin: float) -> Image.Image:
    """squircle：|x|^n + |y|^n = 1（n=4.5）的超椭圆，内容方 824 居中；比圆角矩形转角更饱满。"""
    half = (size_px - 2 * margin) / 2
    center = size_px / 2
    steps = 1440
    pts = []
    for i in range(steps):
        angle = 2 * math.pi * i / steps
        cos, sin = math.cos(angle), math.sin(angle)
        pts.append(
            (
                center + half * math.copysign(abs(cos) ** (2.0 / APP_SQUIRCLE_N), cos),
                center + half * math.copysign(abs(sin) ** (2.0 / APP_SQUIRCLE_N), sin),
            )
        )
    mask = Image.new("L", (size_px, size_px), 0)
    ImageDraw.Draw(mask).polygon(pts, fill=255)
    return mask


def draw_app_icon(target_px: int) -> Image.Image:
    """按目标尺寸重新「矢量化」绘制（每档独立超采样），而不是放大缩小主图。"""
    ss = _supersample(target_px)
    size = target_px * ss
    margin = APP_MARGIN * size / APP_CANVAS

    rgb = _apply_gloss(_brand_gradient(size, margin), size)
    pts, width = _glyph_px(size, margin)
    _stroke_check(rgb, pts, width, WHITE)

    # RGB / alpha 分开缩放：颜色在透明区外也有定义，缩小后圆角边缘不会出现暗边。
    # alpha 用 BOX（面积平均）：LANCZOS/BICUBIC 的负瓣会在硬边外甩出 1~3px 的浅灰光环。
    alpha = _squircle_mask(size, margin).resize((target_px, target_px), Image.Resampling.BOX)
    icon = rgb.resize((target_px, target_px), Image.LANCZOS)
    icon.putalpha(alpha)
    return icon


def draw_tray_icon() -> Image.Image:
    """36×36 彩色品牌图：与 Dock 同款蓝底白勾（18pt @2x），菜单栏保持品牌色。"""
    return draw_app_icon(TRAY_PX)


def _verify() -> None:
    """产物体检：尺寸、四角透明、中心不透明、菜单栏图标确实是彩色品牌图。"""
    tray = Image.open(ASSETS / "tray-icon.png").convert("RGBA")
    assert tray.size == (TRAY_PX, TRAY_PX), f"tray-icon.png 尺寸 {tray.size}"
    tray_alpha = tray.getchannel("A")
    assert tray_alpha.getextrema()[1] == 255, "tray-icon.png 没有不透明区域（图形未画出）"
    for corner in ((0, 0), (TRAY_PX - 1, 0), (0, TRAY_PX - 1), (TRAY_PX - 1, TRAY_PX - 1)):
        assert tray_alpha.getpixel(corner) == 0, f"tray-icon.png 角 {corner} 不透明（有背景）"
    colored = sum(
        1
        for r, g, b, a in tray.getdata()
        if a > 0 and (abs(r - g) > 6 or abs(g - b) > 6 or abs(r - b) > 6)
    )
    assert colored > 0, "tray-icon.png 是单色图（菜单栏需要彩色品牌图）"

    for target in (APP_CANVAS,) + APP_SIZES:
        path = ASSETS / ("app-icon.png" if target == APP_CANVAS else f"app-icon-{target}.png")
        icon = Image.open(path).convert("RGBA")
        assert icon.size == (target, target), f"{path.name} 尺寸 {icon.size}"
        alpha = icon.getchannel("A")
        assert alpha.getextrema() == (0, 255), f"{path.name} alpha 不是镂空圆角"
        for corner in ((0, 0), (target - 1, 0), (0, target - 1), (target - 1, target - 1)):
            assert alpha.getpixel(corner) == 0, f"{path.name} 角 {corner} 不透明"
        assert alpha.getpixel((target // 2, target // 2)) == 255, f"{path.name} 中心不透明"


def main() -> None:
    _grid_check()
    ASSETS.mkdir(parents=True, exist_ok=True)

    master = draw_app_icon(APP_CANVAS)
    master.save(ASSETS / "app-icon.png", optimize=True)
    for px in APP_SIZES:
        draw_app_icon(px).save(ASSETS / f"app-icon-{px}.png", optimize=True)

    draw_tray_icon().save(ASSETS / "tray-icon.png", optimize=True)

    _verify()

    for path in sorted(ASSETS.glob("*.png")):
        with Image.open(path) as image:
            print(f"{path.relative_to(ASSETS.parent.parent.parent)}  {image.size[0]}×{image.size[1]}  {path.stat().st_size} B")


if __name__ == "__main__":
    main()
