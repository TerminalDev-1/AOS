"""Boot the AOS El Torito ISO without an ATA data disk."""

import hashlib
import os
import sys
import time
from pathlib import Path

from PIL import Image, ImageChops

from make_iso import build_iso
from run import OUT, ESP, find_qemu, prepare

from qemu import Machine


def digest(path):
    checksum = hashlib.sha256()
    with path.open("rb") as stream:
        for block in iter(lambda: stream.read(1024 * 1024), b""):
            checksum.update(block)
    return checksum.digest()


def neon_logo(image):
    """True for a wide, many-hued (not just red) logo with a spinner below it."""
    w, h = image.size
    small = image.resize((w // 4, h // 4))
    hues = set()
    red = 0
    points = []
    for index, (r, g, b) in enumerate(small.get_flattened_data()):
        top, low = max(r, g, b), min(r, g, b)
        if top < 150 or top - low < 110:
            continue
        x, y = index % small.width, index // small.width
        points.append((x, y))
        hue = colorsys_hue(r, g, b)
        hues.add(int(hue * 6) % 6)
        red += hue < 1 / 12 or hue > 11 / 12
    if len(points) < 200 or len(hues) < 5 or red > len(points) * .4:
        return False
    xs = [x for x, _ in points]
    ys = [y for _, y in points]
    if max(xs) - min(xs) < small.width * .45:
        return False
    # The spinner: bright dots centred under the logo (ignore the centre
    # column, where the spinner itself sits, when finding the logo's bottom).
    bottom = max(y for x, y in points if abs(x - small.width // 2) > 20) * 4
    below = image.crop((w // 2 - 60, bottom + 16, w // 2 + 60, min(h, bottom + 240)))
    return any(max(pixel) > 150 for pixel in below.get_flattened_data())


def colorsys_hue(r, g, b):
    import colorsys
    return colorsys.rgb_to_hsv(r / 255, g / 255, b / 255)[0]


def main():
    code, vars_image = prepare()
    iso = build_iso(ESP / "EFI" / "BOOT" / "BOOTX64.EFI",
                    OUT / "seed.img", OUT / "test-aos.iso")
    before = digest(iso)
    serial = OUT / "iso-serial.log"
    serial.unlink(missing_ok=True)
    os.environ["QEMU"] = find_qemu()
    extra = [
        "-machine", "pc,vmport=on",
        "-drive", f"if=pflash,unit=0,format=raw,readonly=on,file={code.as_posix()}",
        "-drive", f"if=pflash,unit=1,format=raw,file={vars_image.as_posix()}",
        "-cdrom", str(iso),
        "-serial", f"file:{serial.as_posix()}",
        "-usb", "-device", "usb-tablet",    # the pointer run.py gives AOS
    ]
    with Machine(None, mem=256, cpu="qemu64", boot="d",
                 snapshot=False, extra=extra) as machine:
        deadline = time.time() + 45
        boot_logo_seen = False
        while time.time() < deadline:
            if serial.exists() and b"Framebuffer painted by kernel" in serial.read_bytes():
                break
            machine.screenshot(str(OUT / "boot-candidate.png"))
            with Image.open(OUT / "boot-candidate.png") as candidate:
                if neon_logo(candidate.convert("RGB")):
                    candidate.save(OUT / "boot-preview.png")
                    boot_logo_seen = True
            time.sleep(.2)
        else:
            raise AssertionError("AOS ISO did not boot through UEFI")
        assert boot_logo_seen, "boot screen did not show the neon rainbow AOS logo and spinner"
        assert b"AOS using writable RAM disk from boot media" in serial.read_bytes(), \
            "ISO boot did not select RAM-backed data"
        assert b"AOS FAT12 volume found in RAM" in serial.read_bytes(), \
            "ISO boot did not mount its data image"
        deadline = time.time() + 3
        while b"QEMU absolute mouse enabled" not in serial.read_bytes() and time.time() < deadline:
            time.sleep(.05)
        assert b"QEMU absolute mouse enabled" in serial.read_bytes(), \
            "QEMU absolute pointer integration did not initialize"
        assert b"AOS USB tablet found" in serial.read_bytes(), "the USB tablet driver did not start"
        machine.screenshot(str(OUT / "iso-preview.png"))
        time.sleep(2)
        machine.screenshot(str(OUT / "iso-preview-stable.png"))
        with Image.open(OUT / "iso-preview.png") as first, \
             Image.open(OUT / "iso-preview-stable.png") as stable:
            width, height = first.size
            taskbar_box = (0, height - 56, width - 180, height)
            # The taskbar and Start menu are centred.
            start_x = (width - (56 + 16 + 5 * 56)) // 2
            apps_x = start_x + 56 + 16
            menu_x = (width - min(540, width)) // 2
            idle_taskbar = first.crop(taskbar_box).tobytes()
            ink = first.convert("RGB").crop((start_x + 8, height - 48, start_x + 48, height - 8)).tobytes()
            emblem = list(zip(ink[0::3], ink[1::3], ink[2::3]))
            assert any(max(pixel) < 50 for pixel in emblem), "Start emblem has no black A"
            assert any(b > 180 and b > r + 80 for r, g, b in emblem), \
                "Start emblem has no blue lightning"
            assert not any(r > 150 and g < 100 and b < 110 for r, g, b in emblem), \
                "Start still contains its red wordmark"
            top = first.convert("RGB").crop((0, 0, 220, 44)).tobytes()
            assert not any(r > 150 and g < 100 and b < 110
                           for r, g, b in zip(top[0::3], top[1::3], top[2::3])), \
                "top bar still shows a red AOS wordmark"
            assert idle_taskbar == stable.crop(taskbar_box).tobytes(), \
                "idle taskbar changed between frames"
        def move(x, y):
            machine.qmp("input-send-event", events=[{"type": "abs", "data": {
                "axis": axis, "value": (target * 32768 + size - 1) // size}}
                for axis, target, size in (("x", x, width), ("y", y, height))])

        def wait_log(message, count=1):
            deadline = time.time() + 5
            while serial.read_bytes().count(message) < count and time.time() < deadline:
                time.sleep(.1)
            assert serial.read_bytes().count(message) >= count, message.decode()

        move(width // 2 + 80, height // 2)
        time.sleep(.2)
        machine.screenshot(str(OUT / "iso-cursor-moved.png"))
        with Image.open(OUT / "iso-cursor-moved.png") as moved:
            background = moved.getpixel((width // 2 - 20, height // 2 + 40))
            old_cursor = moved.crop((width // 2, height // 2,
                                     width // 2 + 24, height // 2 + 30))
            assert old_cursor.tobytes() == bytes(background) * (24 * 30), \
                "moving the mouse left ghost pixels behind"
        machine.key("right")
        time.sleep(.8)
        machine.screenshot(str(OUT / "iso-taskbar-selected.png"))
        time.sleep(.5)
        machine.screenshot(str(OUT / "iso-taskbar-selected-stable.png"))
        with Image.open(OUT / "iso-taskbar-selected.png") as selected, \
             Image.open(OUT / "iso-taskbar-selected-stable.png") as settled:
            changed_taskbar = selected.crop(taskbar_box).tobytes()
            assert changed_taskbar != idle_taskbar, "taskbar did not show the selected app"
            assert changed_taskbar == settled.crop(taskbar_box).tobytes(), \
                "taskbar kept changing after selecting an app"
        machine.key("ret")
        time.sleep(.4)
        machine.screenshot(str(OUT / "iso-write-preview.png"))
        with Image.open(OUT / "iso-write-preview.png") as opened:
            assert opened.crop(taskbar_box).tobytes() != changed_taskbar, \
                "taskbar did not update its running application indicator"
        machine.type("iso note")
        machine.key("ctrl", "s")
        time.sleep(.5)
        assert b"AOS Write saved DOCUMENT.TXT" in serial.read_bytes(), \
            "ISO live session could not write to RAM disk"
        move(width - 1, height - 1)
        time.sleep(.1)
        machine.screenshot(str(OUT / "iso-pointer-baseline.png"))
        # Re-enter at arbitrary coordinates after crossing every screen edge.
        for x, y in ((0, 0), (width - 1, 0), (width - 1, height - 1),
                     (0, height - 1), (width - 30, 0), (0, height - 40),
                     (width // 2 + 80, height // 2)):
            move(x, y)
            time.sleep(.08)
            machine.screenshot(str(OUT / "iso-pointer-edge.png"))
            with Image.open(OUT / "iso-pointer-baseline.png") as baseline, \
                 Image.open(OUT / "iso-pointer-edge.png") as current:
                box = (x, y, min(x + 24, width), min(y + 30, height))
                # At the last pixel the arrow lies outside the framebuffer.
                if x + 4 < width and y + 8 < height:
                    assert ImageChops.difference(baseline.crop(box), current.crop(box)).getbbox(), \
                        "absolute cursor did not follow the pointer after crossing an edge"

        def click(x, y):
            move(x, y)
            time.sleep(.08)
            for down in (True, False):
                machine.qmp("input-send-event", events=[{"type": "btn", "data": {
                    "button": "left", "down": down}}])
                time.sleep(.1)
            time.sleep(.2)

        normal_width = min(width * 3 // 5, 780)
        normal_height = min(height * 3 // 5, 480)
        normal_x = (width - normal_width) // 2
        normal_y = (height - normal_height) // 2 - 12
        click(normal_x + normal_width - 77, normal_y + 24)
        wait_log(b"AOS window maximized")
        machine.screenshot(str(OUT / "window-maximized-preview.png"))
        click(width - 77, 68)
        wait_log(b"AOS window restored")
        click(normal_x + normal_width - 123, normal_y + 24)
        wait_log(b"AOS window minimized")
        machine.screenshot(str(OUT / "window-minimized-preview.png"))
        machine.key("ret")
        wait_log(b"AOS window reopened")
        machine.key("ctrl", "s")
        wait_log(b"AOS Write saved DOCUMENT.TXT", 2)
        click(normal_x + normal_width - 31, normal_y + 24)
        wait_log(b"AOS window closed")
        machine.key("ret")
        deadline = time.time() + 3
        while (serial.read_bytes().count(b"AOS window reopened") < 2
               and time.time() < deadline):
            time.sleep(.1)
        assert serial.read_bytes().count(b"AOS window reopened") >= 2, \
            "closed app could not reopen from its taskbar selection"
        machine.screenshot(str(OUT / "window-controls-preview.png"))

        # Drag the window by its title bar.
        move(normal_x + 120, normal_y + 24)
        time.sleep(.1)
        machine.qmp("input-send-event", events=[{"type": "btn", "data": {
            "button": "left", "down": True}}])
        for step in range(1, 11):
            move(normal_x + 120 - step * 15, normal_y + 24 + step * 6)
            time.sleep(.05)
        time.sleep(.2)
        machine.qmp("input-send-event", events=[{"type": "btn", "data": {
            "button": "left", "down": False}}])
        wait_log(b"AOS window moved")
        time.sleep(.3)
        machine.screenshot(str(OUT / "window-dragged-preview.png"))
        with Image.open(OUT / "window-dragged-preview.png") as dragged:
            dragged = dragged.convert("RGB")
            # The title bar is now 150 px left and 60 px down.
            assert dragged.getpixel((normal_x - 150 + 200, normal_y + 60 + 30)) == (235, 242, 252), \
                "the window title bar did not follow the drag"
        # Put it back where the remaining clicks expect it.
        move(normal_x - 30, normal_y + 84)
        time.sleep(.1)
        machine.qmp("input-send-event", events=[{"type": "btn", "data": {
            "button": "left", "down": True}}])
        for step in range(1, 11):
            move(normal_x - 30 + step * 15, normal_y + 84 - step * 6)
            time.sleep(.05)
        time.sleep(.2)
        machine.qmp("input-send-event", events=[{"type": "btn", "data": {
            "button": "left", "down": False}}])
        wait_log(b"AOS window moved", 2)

        machine.key("meta_l")
        wait_log(b"AOS Start menu opened")
        machine.screenshot(str(OUT / "start-menu-preview.png"))
        machine.type("write")
        time.sleep(.4)
        machine.screenshot(str(OUT / "start-search-preview.png"))
        for _ in range(5):
            machine.key("backspace")
        menu_box = (menu_x, height - 690, menu_x + 556, height - 56)
        deadline = time.time() + 6
        while True:
            time.sleep(.3)
            machine.screenshot(str(OUT / "start-restored-preview.png"))
            with Image.open(OUT / "start-menu-preview.png") as original, \
                 Image.open(OUT / "start-restored-preview.png") as restored:
                same = original.crop(menu_box).tobytes() == restored.crop(menu_box).tobytes()
            if same or time.time() > deadline:
                break
        assert same, "Start menu repaint accumulated shadows or left stale query pixels"
        machine.type("write")
        machine.key("ret")
        wait_log(b"AOS Start launched: Write")
        machine.type("aos write")
        machine.key("ctrl", "s")
        wait_log(b"AOS Write saved DOCUMENT.TXT", 3)
        machine.screenshot(str(OUT / "aos-desktop-preview.png"))
        click(start_x + 28, height - 28)
        wait_log(b"AOS Start menu opened", 2)
        menu_y = height - 56 - min(572, height - 72)
        click(menu_x + 470, menu_y + 198)
        wait_log(b"AOS Start launched: System Health")
        time.sleep(1.3)
        machine.screenshot(str(OUT / "system-health-preview.png"))
        click(start_x + 28, height - 28)
        wait_log(b"AOS Start menu opened", 3)
        click(menu_x + 455, height - 85)
        wait_log(b"AOS Start power menu opened")
        machine.screenshot(str(OUT / "start-power-preview.png"))
        machine.key("esc")
        machine.key("esc")
        click(start_x + 28, height - 28)
        wait_log(b"AOS Start menu opened", 4)
        click(width - 100, height - 150)
        wait_log(b"AOS Start menu dismissed")
        click(apps_x + 4 * 56 + 28, height - 28)
        wait_log(b"AOS taskbar minimized window")
        click(apps_x + 4 * 56 + 28, height - 28)
        wait_log(b"Mouse taskbar application: 0000000000000002")
        machine.key("ctrl", "esc")
        wait_log(b"AOS Start menu opened", 5)
        machine.key("esc")
        time.sleep(.4)
        machine.screenshot(str(OUT / "start-dismissed-preview.png"))
        # The third row of pinned tiles launches apps too.
        click(start_x + 28, height - 28)
        wait_log(b"AOS Start menu opened", 6)
        click(menu_x + 374, menu_y + 362 + 40)
        wait_log(b"AOS Start launched: Terminal")
        # Verify native Start -> Power -> Restart actually reboots cleanly back to desktop!
        click(start_x + 28, height - 28)
        wait_log(b"AOS Start menu opened", 7)
        click(menu_x + 455, height - 85)
        wait_log(b"AOS Start power menu opened", 2)
        click(menu_x + 430, height - 144)
        wait_log(b"AOS restart requested")
        deadline = time.time() + 30
        while serial.read_bytes().count(b"Framebuffer painted by kernel") < 2 and time.time() < deadline:
            time.sleep(.2)
        assert serial.read_bytes().count(b"Framebuffer painted by kernel") >= 2, \
            "Restart did not reboot cleanly back to the AOS desktop"
    assert digest(iso) == before, "running the live system modified its ISO"
    print(f"[PASS] AOS ISO boot, neon rainbow splash with spinner, Start search/pins/power, taskbar, windows, cursor and saves: {iso}")


if __name__ == "__main__":
    main()
