"""Draws the app icon: a crescent moon with one lit window in its curve. Run it from this folder."""
from PIL import Image, ImageDraw

N = 1024


def tile(margin: int, radius: int) -> Image.Image:
    image = Image.new("RGBA", (N, N), (0, 0, 0, 0))
    draw = ImageDraw.Draw(image)
    draw.rounded_rectangle((margin, margin, N - margin, N - margin), radius, fill="#1a1d25")
    moon = Image.new("L", (N, N), 0)
    mask = ImageDraw.Draw(moon)
    mask.ellipse((190, 200, 850, 860), fill=255)
    mask.ellipse((400, 90, 980, 670), fill=0)
    image.paste(Image.new("RGBA", (N, N), "#f4bc55"), (0, 0), moon)
    draw.rounded_rectangle((640, 300, 820, 480), 40, fill="#93a9ff")
    return image


full = tile(24, 210)
sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
images = [full.resize((s, s), Image.LANCZOS) for s in sizes]
images[-1].save("icon.ico", append_images=images[:-1], sizes=[(s, s) for s in sizes])
full.resize((256, 256), Image.LANCZOS).save("icon.png")
