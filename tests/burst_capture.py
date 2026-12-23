import ctypes
import os
import sys
import time
from PIL import ImageGrab

out_dir = sys.argv[1] if len(sys.argv) > 1 else r"D:\tool\DoubaoAI\FireWithoutScreenShake-mod\tests\frames"
hold_s = float(sys.argv[2]) if len(sys.argv) > 2 else 1.4
os.makedirs(out_dir, exist_ok=True)
for old in os.listdir(out_dir):
    if old.lower().endswith(".png"):
        try:
            os.remove(os.path.join(out_dir, old))
        except OSError:
            pass

u = ctypes.windll.user32
u.keybd_event(0x12, 0, 0, 0)
time.sleep(0.05)
u.keybd_event(0x12, 0, 2, 0)
time.sleep(0.08)
u.mouse_event(0x0002, 0, 0, 0, 0)  # left down
t0 = time.time()
i = 0
while time.time() - t0 < hold_s:
    im = ImageGrab.grab(bbox=(0, 0, 2560, 1440))
    im.save(os.path.join(out_dir, f"f{i:03d}.png"))
    i += 1
u.mouse_event(0x0004, 0, 0, 0, 0)  # left up
time.sleep(0.4)
im = ImageGrab.grab(bbox=(0, 0, 2560, 1440))
im.save(os.path.join(out_dir, f"f{i:03d}.png"))
print("frames", i + 1, "elapsed", round(time.time() - t0, 2))