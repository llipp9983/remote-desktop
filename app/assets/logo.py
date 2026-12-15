# Draws the logo: run from app/assets (needs Pillow). Writes logo.png, remote.ico,
# logo128.rgba and icon64.rgba.
import sys
from PIL import Image, ImageDraw
S = 1024
NAVY = (0x26, 0x43, 0x8C, 255)
WHITE = (255, 255, 255, 255)

def mark(size):
    k = 4  # supersample
    n = size * k
    im = Image.new("RGBA", (n, n), (0, 0, 0, 0))
    d = ImageDraw.Draw(im)
    u = n / 64.0
    d.rounded_rectangle([1*u, 1*u, 63*u, 63*u], radius=14*u, fill=NAVY)
    # screen outline
    d.rounded_rectangle([12*u, 15*u, 50*u, 41*u], radius=4*u, outline=WHITE, width=round(3.6*u))
    # stand
    d.rectangle([29*u, 41*u, 33*u, 47*u], fill=WHITE)
    d.rounded_rectangle([22*u, 46*u, 40*u, 50*u], radius=2*u, fill=WHITE)
    # pointer: classic cursor, tip inside the screen; a navy edge keeps it apart from the outline
    shape = [(0,0),(0,17),(4.3,13.2),(7.3,20.2),(10.4,18.9),(7.5,12),(13,12)]
    sc, ox, oy = 1.45, 36.0, 27.0
    pts = [((ox + x*sc)*u, (oy + y*sc)*u) for x, y in shape]
    d.line(pts + [pts[0]], fill=NAVY, width=round(4.4*u), joint="curve")
    d.polygon(pts, fill=NAVY)
    d.polygon(pts, fill=WHITE)
    return im.resize((size, size), Image.LANCZOS)

big = mark(1024)
big.save("logo.png")
ico_sizes = [16, 20, 24, 32, 40, 48, 64, 128, 256]
imgs = [mark(s) for s in ico_sizes]
imgs[-1].save("remote.ico", sizes=[(s, s) for s in ico_sizes], append_images=imgs[:-1])
m = mark(128)
open("logo128.rgba", "wb").write(m.tobytes())
m64 = mark(64)
open("icon64.rgba", "wb").write(m64.tobytes())
print("ok")
