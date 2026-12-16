# Builds every logo file from the two ONVIA sources in brand/ (run from
# app/assets, needs Pillow): the mark (already transparent) and the full logo
# (on white; only its wordmark is used, its white turned to transparency).
# Writes remote.ico, icon64.rgba (window icon), logo128.rgba (mark, square),
# wordmark.rgba + wordmark.txt (header logo and its size), logo.png (preview).
from PIL import Image

mark_src = Image.open("brand/onvia-mark-source.webp").convert("RGBA")
mark = mark_src.crop(mark_src.getbbox())

full = Image.open("brand/onvia-full-source.webp").convert("RGB")

def white_to_alpha(im):
    """Colour-to-alpha against white: navy ink keeps its colour, white goes."""
    out = Image.new("RGBA", im.size)
    px, po = im.load(), out.load()
    for y in range(im.height):
        for x in range(im.width):
            r, g, b = px[x, y]
            a = max(255 - r, 255 - g, 255 - b)
            if a < 8:
                po[x, y] = (0, 0, 0, 0)
                continue
            f = 255 / a
            un = lambda c: max(0, min(255, round(255 - (255 - c) * f)))
            po[x, y] = (un(r), un(g), un(b), a)
    return out

# The wordmark is the right part of the full logo (right of the mark).
text = white_to_alpha(full.crop((505, 540, full.width, 720)))
text = text.crop(text.getbbox())

def square(im, size, pad):
    """`im` centred on a transparent square, `pad` (0..1) margin per side."""
    inner = round(size * (1 - 2 * pad))
    k = inner / max(im.size)
    big = im.resize((max(1, round(im.width * k)), max(1, round(im.height * k))), Image.LANCZOS)
    out = Image.new("RGBA", (size, size), (0, 0, 0, 0))
    out.paste(big, ((size - big.width) // 2, (size - big.height) // 2), big)
    return out

sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
icons = [square(mark, s, 0.02) for s in sizes]
icons[-1].save("remote.ico", sizes=[(s, s) for s in sizes], append_images=icons[:-1])
open("icon64.rgba", "wb").write(square(mark, 64, 0.02).tobytes())
open("logo128.rgba", "wb").write(square(mark, 128, 0.02).tobytes())

# Header logo: mark + wordmark on one line, 2x for sharpness (shown at 32 px tall).
h = 64
m = mark.resize((round(mark.width * h / mark.height), h), Image.LANCZOS)
th = round(h * 0.56)
t = text.resize((round(text.width * th / text.height), th), Image.LANCZOS)
gap = round(h * 0.28)
word = Image.new("RGBA", (m.width + gap + t.width, h), (0, 0, 0, 0))
word.paste(m, (0, 0), m)
word.paste(t, (m.width + gap, (h - th) // 2), t)
open("wordmark.rgba", "wb").write(word.tobytes())
open("wordmark.txt", "w").write(f"{word.width} {word.height}\n")

preview = Image.new("RGBA", (word.width + 40, 140), (244, 245, 247, 255))
preview.paste(word, (20, 10), word)
dark = Image.new("RGBA", (64, 64), (32, 32, 32, 255))
dark.paste(icons[6], (0, 0), icons[6])
preview.paste(dark, (20, 76))
for i, s in enumerate([16, 24, 32]):
    tile = Image.new("RGBA", (s, s), (32, 32, 32, 255))
    ic = square(mark, s, 0.02)
    tile.paste(ic, (0, 0), ic)
    preview.paste(tile, (100 + i * 44, 76))
preview.save("logo.png")
print("wordmark", word.size)
