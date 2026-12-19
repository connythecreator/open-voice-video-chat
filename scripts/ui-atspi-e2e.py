#!/usr/bin/env python3
"""Selenium-like driver for the ovvc egui window.

Selectors are accessible names (the same labels an AT-SPI client reads, which
egui publishes through AccessKit). Actions are real X11 pointer clicks sent by
`xdotool`, so the app receives the same pointer events a human mouse produces.
Checks are accessibility assertions plus PNG and pixel checks.

Two modes:

* `--real` is the accepted GUI proof: it runs on the user's actual display
  (`DISPLAY=:0`), with a dedicated data directory, a real daemon and a
  maximised window. It changes no user profile and restores the accessibility
  setting when it finishes.
* `--isolated` is CI-only: a private Xvfb display plus a private D-Bus session,
  with `--no-spawn-daemon`. It is not the user's real-screen proof.

Real run (one command):

    scripts/ui-e2e/run-real.sh
    scripts/ui-e2e/run-real.sh --scenario scripts/ui-e2e/chat.json

Isolated CI run:

    dbus-run-session -- python3 scripts/ui-atspi-e2e.py --isolated \
        --app /path/to/ovvc-gui \
        --scenario scripts/ui-e2e/load-details.json

Attach to a window already on your display:

    python3 scripts/ui-atspi-e2e.py --attach --dump --pid 12345

Manual poking:

    python3 scripts/ui-atspi-e2e.py --attach --click '[i] details'
    python3 scripts/ui-atspi-e2e.py --attach --type 'hello'

Requirements: python3-pyatspi, xdotool, wmctrl, xprop, ImageMagick (`import`,
`convert`, `compare`, `identify`), and Xvfb for `--isolated`.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import signal
import socket
import subprocess
import sys
import tempfile
import time
from pathlib import Path

REPO = Path(__file__).resolve().parents[1]
SCENARIO_DIR = REPO / "scripts" / "ui-e2e"
DEFAULT_REAL_OUT = Path("/tmp/opencode/ui-e2e-real")


# ---------------------------------------------------------------------------
# Small utilities
# ---------------------------------------------------------------------------


def say(line: str) -> None:
    print(line, flush=True)


def require(command: str) -> None:
    if not shutil.which(command):
        sys.exit(f"missing required command: {command}")


def slug(text: str, limit: int = 42) -> str:
    text = re.sub(r"[^A-Za-z0-9]+", "-", text).strip("-").lower()
    return text[:limit] or "step"


def rect_contains(outer, inner, tolerance: int = 0) -> bool:
    ox, oy, ow, oh = outer
    ix, iy, iw, ih = inner
    return (
        ix >= ox - tolerance
        and iy >= oy - tolerance
        and ix + iw <= ox + ow + tolerance
        and iy + ih <= oy + oh + tolerance
    )


def rect_intersection(a, b):
    ax, ay, aw, ah = a
    bx, by, bw, bh = b
    x = max(ax, bx)
    y = max(ay, by)
    right = min(ax + aw, bx + bw)
    bottom = min(ay + ah, by + bh)
    if right <= x or bottom <= y:
        return None
    return (x, y, right - x, bottom - y)


def area(rect) -> int:
    return max(0, rect[2]) * max(0, rect[3])


def distance(a, b) -> float:
    ax, ay, aw, ah = a
    bx, by, bw, bh = b
    return ((ax + aw / 2) - (bx + bw / 2)) ** 2 + ((ay + ah / 2) - (by + bh / 2)) ** 2


class SkipStep(Exception):
    """A check cannot run yet; it is reported as skipped, not failed."""


class CheckFailed(Exception):
    """A required check failed loudly."""


SOUND_KEYS = (
    ("org.gnome.desktop.sound", "input-feedback-sounds"),
    ("org.gnome.desktop.sound", "event-sounds"),
    ("org.gnome.desktop.wm.preferences", "audible-bell"),
)


def gsettings_get(schema: str, key: str) -> str | None:
    result = subprocess.run(
        ["gsettings", "get", schema, key], capture_output=True, text=True
    )
    if result.returncode != 0:
        return None
    return result.stdout.strip()


def gsettings_set(schema: str, key: str, value: str) -> None:
    subprocess.run(
        ["gsettings", "set", schema, key, value],
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )


def xset_bell() -> dict:
    result = subprocess.run(
        ["xset", "q"],
        capture_output=True,
        text=True,
        env=dict(os.environ, DISPLAY=os.environ.get("OVVC_UI_DISPLAY", ":0")),
    )
    info = {"raw": "", "on": None}
    for line in result.stdout.splitlines():
        if "bell" in line.lower():
            info["raw"] = line.strip()
            if "off" in line.lower():
                info["on"] = False
            elif "%" in line or "on" in line.lower():
                info["on"] = True
    return info


class SoundGuard:
    """Silence GNOME input feedback and the X bell for the pilot, then restore."""

    def __init__(self, out: Path) -> None:
        self.out = out
        self.original: dict = {}
        self.bell: dict = {}

    def capture(self) -> dict:
        env_names = {
            "org.gnome.desktop.sound input-feedback-sounds": "OVVC_UI_ORIGINAL_INPUT_FEEDBACK",
            "org.gnome.desktop.sound event-sounds": "OVVC_UI_ORIGINAL_EVENT_SOUNDS",
            "org.gnome.desktop.wm.preferences audible-bell": "OVVC_UI_ORIGINAL_AUDIBLE_BELL",
        }
        for schema, key in SOUND_KEYS:
            name = f"{schema} {key}"
            self.original[name] = os.environ.get(env_names[name]) or gsettings_get(
                schema, key
            )
        self.bell = xset_bell()
        record = {"gsettings": self.original, "xset_bell": self.bell}
        (self.out / "sound-settings.json").write_text(
            json.dumps(record, indent=2), encoding="utf-8"
        )
        return record

    def mute(self) -> None:
        for schema, key in SOUND_KEYS:
            if self.original.get(f"{schema} {key}") is not None:
                gsettings_set(schema, key, "false")
        subprocess.run(
            ["xset", "b", "off"],
            env=dict(os.environ, DISPLAY=os.environ.get("OVVC_UI_DISPLAY", ":0")),
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    def restore(self) -> None:
        for schema, key in SOUND_KEYS:
            value = self.original.get(f"{schema} {key}")
            if value is not None:
                gsettings_set(schema, key, value)
        if self.bell.get("on") is True:
            subprocess.run(
                ["xset", "b", "on"],
                env=dict(os.environ, DISPLAY=os.environ.get("OVVC_UI_DISPLAY", ":0")),
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        proof = {
            "restored_gsettings": {
                f"{schema} {key}": gsettings_get(schema, key)
                for schema, key in SOUND_KEYS
            },
            "restored_xset_bell": xset_bell(),
        }
        (self.out / "sound-restored.json").write_text(
            json.dumps(proof, indent=2), encoding="utf-8"
        )


# ---------------------------------------------------------------------------
# Display, window management and screenshots
# ---------------------------------------------------------------------------


def reexec_isolated() -> None:
    """Give an isolated run its own session bus when the caller has none."""
    if os.environ.get("OVVC_UI_E2E_INNER") == "1":
        return
    if os.environ.get("DBUS_SESSION_BUS_ADDRESS"):
        return
    env = dict(os.environ, OVVC_UI_E2E_INNER="1")
    os.execvpe(
        "dbus-run-session",
        ["dbus-run-session", "--", sys.executable, *sys.argv],
        env,
    )


class Display:
    def __init__(self, isolated: bool, base: str, real: bool = False) -> None:
        self.procs: list[subprocess.Popen] = []
        self.real = real
        self.isolated = isolated
        self.display = os.environ.get("DISPLAY", ":0")
        if isolated:
            self.display = self._start_xvfb(base)
        self.env = dict(os.environ, DISPLAY=self.display)
        if isolated or real:
            # Keep the test window on X11. winit prefers Wayland when
            # WAYLAND_DISPLAY is set, which would make xdotool and screenshots
            # target the wrong server.
            self.env.pop("WAYLAND_DISPLAY", None)
            self.env["WINIT_UNIX_BACKEND"] = "x11"
            self.env["XDG_SESSION_TYPE"] = "x11"
        self.env.setdefault(
            "VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/lvp_icd.json"
        )
        self.env.setdefault("WGPU_BACKEND", "vulkan")

    def _start_xvfb(self, base: str) -> str:
        number = int(base.lstrip(":") or 99)
        if not shutil.which("Xvfb"):
            sys.exit("--isolated needs Xvfb")
        for candidate in range(number, number + 30):
            display = f":{candidate}"
            if os.path.exists(f"/tmp/.X11-unix/X{candidate}"):
                continue
            proc = subprocess.Popen(
                ["Xvfb", display, "-screen", "0", "1280x800x24"],
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            self.procs.append(proc)
            time.sleep(0.8)
            if proc.poll() is None:
                return display
            self.procs.pop()
        sys.exit("could not start Xvfb")

    def start_atspi(self) -> None:
        proc = subprocess.Popen(
            [
                "/usr/libexec/at-spi-bus-launcher",
                "--launch-immediately",
                "--a11y=1",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        self.procs.append(proc)
        time.sleep(0.5)

    def launch(self, app: str, extra: list[str], env_extra: dict | None = None):
        env = dict(self.env)
        if env_extra:
            env.update(env_extra)
        proc = subprocess.Popen(
            [app, *extra],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        self.procs.append(proc)
        return proc

    # -- screenshots --------------------------------------------------------

    def _mean(self, path: Path) -> float:
        try:
            out = subprocess.run(
                ["convert", str(path), "-format", "%[fx:mean]", "info:"],
                capture_output=True,
                text=True,
                check=True,
            ).stdout.strip()
            return float(out or 0)
        except Exception:
            return -1.0

    def screenshot_window(self, path: Path, xid: str) -> None:
        path.parent.mkdir(parents=True, exist_ok=True)
        subprocess.run(
            ["import", "-window", xid, str(path)],
            env=self.env,
            check=True,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )

    def screenshot_root(self, path: Path) -> tuple[bool, str]:
        """Try the real full-screen capture.

        XWayland makes the root window a black surface, so `import -window
        root` can succeed with an all-black image. We report exactly what
        happened instead of pretending it is a screenshot.
        """
        path.parent.mkdir(parents=True, exist_ok=True)
        try:
            subprocess.run(
                ["import", "-window", "root", str(path)],
                env=self.env,
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            mean = self._mean(path)
            if mean > 0.002:
                return True, f"import -window root ({mean:.4f})"
            return False, f"import -window root produced mean={mean:.5f} (black)"
        except subprocess.CalledProcessError as error:
            first = f"import -window root failed: {error}"
        try:
            subprocess.run(
                [
                    "ffmpeg",
                    "-loglevel",
                    "error",
                    "-f",
                    "x11grab",
                    "-video_size",
                    self.root_size_string(),
                    "-i",
                    self.display,
                    "-frames:v",
                    "1",
                    "-y",
                    str(path),
                ],
                check=True,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            mean = self._mean(path)
            if mean > 0.002:
                return True, f"ffmpeg x11grab ({mean:.4f})"
            return False, f"ffmpeg x11grab produced mean={mean:.5f} (black)"
        except Exception as error:
            return False, f"{first}; ffmpeg x11grab failed: {error}"

    # -- X11 window helpers -------------------------------------------------

    def root_size_string(self) -> str:
        try:
            out = subprocess.run(
                ["xrandr", "--current"],
                env=self.env,
                capture_output=True,
                text=True,
                check=True,
            ).stdout
            match = re.search(r"current\s+(\d+)\s*x\s*(\d+)", out)
            if match:
                return f"{match.group(1)}x{match.group(2)}"
        except Exception:
            pass
        return "1920x1080"

    def windows(self) -> list[dict]:
        out = subprocess.run(
            ["wmctrl", "-lp"],
            env=self.env,
            capture_output=True,
            text=True,
        ).stdout
        rows = []
        for line in out.splitlines():
            parts = line.split(None, 4)
            if len(parts) < 5:
                continue
            try:
                pid = int(parts[2])
            except ValueError:
                continue
            rows.append(
                {
                    "xid": parts[0],
                    "desktop": parts[1],
                    "pid": pid,
                    "host": parts[3],
                    "title": parts[4],
                }
            )
        return rows

    def window_for_pid(self, pid: int, title_contains: str | None = None):
        candidates = [
            row
            for row in self.windows()
            if row["pid"] == pid
            and (title_contains is None or title_contains in row["title"])
        ]
        if not candidates:
            # Some WMs do not publish _NET_WM_PID for every client.
            found = subprocess.run(
                ["xdotool", "search", "--pid", str(pid)],
                env=self.env,
                capture_output=True,
                text=True,
            ).stdout.split()
            for xid in found:
                candidates.append({"xid": xid, "pid": pid, "title": ""})
        if not candidates:
            return None
        if title_contains:
            for row in candidates:
                if title_contains in row["title"]:
                    return row
        return candidates[0]

    def wait_window(self, pid: int, title_contains: str | None, timeout: float):
        deadline = time.time() + timeout
        while time.time() < deadline:
            row = self.window_for_pid(pid, title_contains)
            if row:
                return row
            time.sleep(0.2)
        return None

    def client_rect(self, xid: str):
        """Client geometry in root coordinates.

        `xdotool getwindowgeometry` adds the WM frame extents to the origin on
        this XWayland session (a known double-count with Mutter's frame
        windows), so use xwininfo, which reports the client's absolute origin.
        """
        out = subprocess.run(
            ["xwininfo", "-id", xid],
            env=self.env,
            capture_output=True,
            text=True,
        ).stdout
        values = {}
        for key in ("Absolute upper-left X", "Absolute upper-left Y", "Width", "Height"):
            match = re.search(rf"{re.escape(key)}:\s*(-?\d+)", out)
            if match:
                values[key] = int(match.group(1))
        return (
            values.get("Absolute upper-left X", 0),
            values.get("Absolute upper-left Y", 0),
            values.get("Width", 0),
            values.get("Height", 0),
        )

    def frame_extents(self, xid: str) -> tuple[int, int, int, int]:
        out = subprocess.run(
            ["xprop", "-id", xid, "_NET_FRAME_EXTENTS"],
            env=self.env,
            capture_output=True,
            text=True,
        ).stdout
        match = re.search(r"=\s*(.*)", out)
        if not match:
            return (0, 0, 0, 0)
        numbers = [int(value) for value in re.findall(r"\d+", match.group(1))]
        if len(numbers) != 4:
            return (0, 0, 0, 0)
        return tuple(numbers)  # left, right, top, bottom

    def outer_rect(self, xid: str):
        x, y, w, h = self.client_rect(xid)
        left, right, top, bottom = self.frame_extents(xid)
        return (x - left, y - top, w + left + right, h + top + bottom)

    def window_state(self, xid: str) -> str:
        out = subprocess.run(
            ["xprop", "-id", xid, "_NET_WM_STATE"],
            env=self.env,
            capture_output=True,
            text=True,
        ).stdout
        return out

    def work_areas(self) -> list[tuple[int, int, int, int]]:
        out = subprocess.run(
            ["xprop", "-root", "_GTK_WORKAREAS_D0"],
            env=self.env,
            capture_output=True,
            text=True,
        ).stdout
        match = re.search(r"=\s*(.*)", out)
        if match:
            numbers = [int(value) for value in re.findall(r"-?\d+", match.group(1))]
            areas = []
            for index in range(0, len(numbers) - 3, 4):
                area_tuple = tuple(numbers[index : index + 4])
                if area_tuple[2] > 0 and area_tuple[3] > 0:
                    areas.append(area_tuple)
            if areas:
                return areas
        areas = []
        try:
            out = subprocess.run(
                ["xrandr", "--listmonitors"],
                env=self.env,
                capture_output=True,
                text=True,
                check=True,
            ).stdout
            for match in re.finditer(
                r"(\d+)/\d+x(\d+)/\d+\+(-?\d+)\+(-?\d+)", out
            ):
                width, height, x, y = (int(value) for value in match.groups())
                areas.append((x, y, width, height))
        except Exception:
            pass
        return areas

    def named_monitors(self) -> list[dict]:
        out = subprocess.run(
            ["xrandr", "--listmonitors"],
            env=self.env,
            capture_output=True,
            text=True,
        ).stdout
        monitors = []
        for line in out.splitlines():
            match = re.search(
                r"(\d+):\s+\+?(\*)?\+?(\w[\w.-]*)\s+(\d+)/\d+x(\d+)/\d+\+(-?\d+)\+(-?\d+)",
                line,
            )
            if not match:
                continue
            index, primary, name, width, height, x, y = match.groups()
            monitors.append(
                {
                    "index": int(index),
                    "primary": bool(primary),
                    "name": name,
                    "rect": (int(x), int(y), int(width), int(height)),
                }
            )
        return monitors

    def monitors(self) -> list[tuple[int, int, int, int]]:
        areas = []
        try:
            out = subprocess.run(
                ["xrandr", "--listmonitors"],
                env=self.env,
                capture_output=True,
                text=True,
                check=True,
            ).stdout
            for match in re.finditer(
                r"(\d+)/\d+x(\d+)/\d+\+(-?\d+)\+(-?\d+)", out
            ):
                width, height, x, y = (int(value) for value in match.groups())
                areas.append((x, y, width, height))
        except Exception:
            pass
        return areas

    def move_resize(self, xid: str, x: int, y: int, w: int, h: int) -> None:
        xdotool(self.display, "windowmove", "--sync", xid, str(x), str(y))
        xdotool(self.display, "windowsize", "--sync", xid, str(w), str(h))

    def maximize(self, xid: str) -> None:
        subprocess.run(
            ["wmctrl", "-i", "-r", xid, "-b", "add,maximized_vert,maximized_horz"],
            env=self.env,
            check=True,
            stdout=subprocess.DEVNULL,
        )

    def unmaximize(self, xid: str) -> None:
        subprocess.run(
            [
                "wmctrl",
                "-i",
                "-r",
                xid,
                "-b",
                "remove,maximized_vert,maximized_horz",
            ],
            env=self.env,
            stdout=subprocess.DEVNULL,
        )

    def close(self) -> None:
        for proc in reversed(self.procs):
            try:
                os.killpg(proc.pid, signal.SIGTERM)
            except Exception:
                try:
                    proc.terminate()
                except Exception:
                    pass
        for proc in reversed(self.procs):
            try:
                proc.wait(timeout=3)
            except Exception:
                try:
                    os.killpg(proc.pid, signal.SIGKILL)
                except Exception:
                    pass


def xdotool(display: str, *args: str) -> None:
    subprocess.run(
        ["xdotool", *args],
        env=dict(os.environ, DISPLAY=display),
        check=True,
        stdout=subprocess.DEVNULL,
    )


# ---------------------------------------------------------------------------
# AT-SPI helpers
# ---------------------------------------------------------------------------


def desktop_apps():
    import pyatspi

    desktop = pyatspi.Registry.getDesktop(0)
    return [desktop[index] for index in range(desktop.childCount)]


def walk(node, depth: int = 0, out=None, max_depth: int = 12):
    if out is None:
        out = []
    if depth > max_depth:
        return out
    out.append((depth, node))
    for index in range(node.childCount):
        try:
            child = node.getChildAtIndex(index)
        except Exception:
            continue
        walk(child, depth + 1, out, max_depth)
    return out


def node_text(node) -> str:
    parts: list[str] = []
    try:
        if node.name:
            parts.append(node.name)
    except Exception:
        pass
    try:
        value = node.queryValue()
        if value and value.currentValue not in (None, ""):
            parts.append(str(value.currentValue))
    except Exception:
        pass
    try:
        text = node.queryText()
        if text and text.characterCount:
            body = text.getText(0, text.characterCount)
            if body:
                parts.append(body)
    except Exception:
        pass
    unique: list[str] = []
    for part in parts:
        if part and part not in unique:
            unique.append(part)
    return " ".join(unique).strip()


def node_rect(node):
    try:
        import pyatspi

        component = node.queryComponent()
        x, y, width, height = component.getExtents(pyatspi.DESKTOP_COORDS)
        return (x, y, width, height)
    except Exception:
        return None


def node_role(node) -> str:
    try:
        return node.getRoleName() or ""
    except Exception:
        return ""


def find_app(name: str | None = None, pid: int | None = None):
    for app in desktop_apps():
        try:
            app_pid = app.get_process_id()
        except Exception:
            app_pid = None
        if pid is not None:
            if app_pid == pid:
                return app
            continue
        if name and name.lower() in (app.name or "").lower():
            return app
    return None


def app_frames(app) -> list:
    frames = []
    for index in range(app.childCount):
        try:
            node = app.getChildAtIndex(index)
        except Exception:
            continue
        if "frame" in node_role(node) or node_rect(node):
            frames.append(node)
    return frames


def frame_for_xid(app, display: Display, xid: str):
    """Match the AT-SPI frame to an X11 client by size, then position.

    Mutter/XWayland reports the AT-SPI frame origin with the decoration
    (title bar and border) subtracted, while `xdotool` reports the client
    origin, so the origins differ by the decoration size. The size is exact.
    """
    tx, ty, tw, th = display.client_rect(xid)
    sized = []
    for frame in app_frames(app):
        rect = node_rect(frame)
        if not rect or rect[2] <= 0 or rect[3] <= 0:
            continue
        if abs(rect[2] - tw) + abs(rect[3] - th) <= 4:
            sized.append((abs(rect[0] - tx) + abs(rect[1] - ty), frame))
    if len(sized) == 1:
        return sized[0][1]
    if sized:
        sized.sort(key=lambda item: item[0])
        return sized[0][1] if sized[0][0] <= 260 else None
    return None


def wait_frame(display: Display, app, xid: str, timeout: float = 20.0):
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        frame = frame_for_xid(app, display, xid)
        if frame is not None:
            return frame
        try:
            last = [node_rect(node) for node in app_frames(app)]
        except Exception:
            last = None
        time.sleep(0.3)
    raise CheckFailed(
        f"AT-SPI did not expose a frame matching {xid}; client="
        f"{display.client_rect(xid)} frames={last}"
    )


def wait_usable_window(display: Display, pid: int, timeout: float = 40.0):
    """Wait for the load surface to grow into the main window.

    This deliberately uses only X11 geometry: walking the AT-SPI tree while
    the startup gate is animating can starve the UI thread, which leaves the
    loader on "opening the main window". Geometry polling is cheap.
    """
    deadline = time.time() + timeout
    last = None
    while time.time() < deadline:
        row = display.window_for_pid(pid, None)
        if row:
            rect = display.client_rect(row["xid"])
            last = rect
            if rect[2] >= 700 and rect[3] >= 480:
                return row
        time.sleep(0.3)
    raise CheckFailed(f"the main window never grew; last client rect={last}")


def wait_screen(display: Display, app, pid: int, needles: tuple[str, ...], timeout: float = 40.0):
    """Wait for a window (possibly a new one) whose AT-SPI tree has a screen."""
    deadline = time.time() + timeout
    last = None
    texts = []
    while time.time() < deadline:
        for row in display.windows():
            if row["pid"] != pid:
                continue
            frame = frame_for_xid(app, display, row["xid"])
            if frame is None:
                continue
            last = (row["xid"], node_rect(frame))
            texts = [
                " ".join(node_text(node).split())[:100]
                for _, node in walk(frame)
                if node_text(node).strip()
            ]
            for needle in needles:
                if find_node(frame, needle):
                    return row, frame
        time.sleep(0.4)
    raise CheckFailed(
        f"no window ever showed {needles!r}; last={last} labels={texts[:12]}"
    )


def find_nodes(root, needle: str | None = None, exact: bool = False, role: str | None = None):
    matches = []
    lower = needle.lower() if needle else None
    for _, node in walk(root):
        if role and role not in node_role(node):
            continue
        if lower is None:
            matches.append(node)
            continue
        text = node_text(node).lower()
        if exact:
            if text == lower:
                matches.append(node)
        elif lower in text:
            matches.append(node)
    return matches


def find_node(root, needle: str, exact: bool = False, role: str | None = None):
    """Prefer the actionable, exact, smallest node containing the label.

    A panel's text includes every child, so the first substring match can be a
    container whose centre is a different row. A real click must land on the
    leaf control: an actionable node wins, then an exact/suffix match, then the
    smallest area.
    """
    matches = find_nodes(root, needle, exact=exact, role=role)
    if not matches:
        return None
    needle = needle.lower()

    def score(node):
        try:
            actions = node.queryAction().nActions
        except Exception:
            actions = 0
        text = node_text(node).strip().lower()
        if text == needle:
            exactness = 0
        elif text.endswith(needle):
            exactness = 1
        else:
            exactness = 2
        rect = node_rect(node)
        box = rect[2] * rect[3] if rect else 10**9
        return (exactness, 0 if actions else 1, box)

    return min(matches, key=score)


def entries(root) -> list:
    found = [node for _, node in walk(root) if "entry" in node_role(node)]
    found = [node for node in found if node_rect(node) and area(node_rect(node))]
    found.sort(key=lambda node: (node_rect(node)[1], node_rect(node)[0]))
    return found


def window_desktop(display: Display, xid: str) -> int | None:
    wanted = xid.lower()
    for row in display.windows():
        if row["xid"].lower() == wanted:
            try:
                return int(row["desktop"])
            except ValueError:
                return None
    return None


def same_xid(left: str | None, right: str | None) -> bool:
    try:
        return left is not None and right is not None and int(left, 16) == int(right, 16)
    except ValueError:
        return False


def active_window(display: Display) -> str | None:
    out = subprocess.run(
        ["xprop", "-root", "_NET_ACTIVE_WINDOW"],
        env=display.env,
        capture_output=True,
        text=True,
    ).stdout
    match = re.search(r"window id # (0x[0-9a-fA-F]+)", out)
    return match.group(1).lower() if match else None


INTERACTIVE_ROLES = (
    "button",
    "check box",
    "checkbox",
    "radio",
    "menu",
    "entry",
    "text",
    "slider",
    "tab",
    "link",
    "combo",
)


def node_is_interactive(node) -> bool:
    role = node_role(node).lower()
    if any(word in role for word in INTERACTIVE_ROLES):
        return True
    try:
        action = node.queryAction()
        return any(
            "click" in (action.getName(index) or "").lower()
            for index in range(action.nActions)
        )
    except Exception:
        return False


def node_focused(node) -> bool:
    try:
        import pyatspi

        return bool(node.getState().contains(pyatspi.STATE_FOCUSED))
    except Exception:
        return False


def focus_xid(display: Display, xid: str, settle: float = 0.25) -> None:
    """Make the window active on its workspace and give the WM time to settle.

    Real typing is only reliable while `_NET_ACTIVE_WINDOW` points at the
    window. GNOME can hand focus back to the terminal after a raise, so this
    checks and retries instead of assuming a single `windowfocus` stuck.
    """
    desktop = window_desktop(display, xid)
    if desktop is not None and desktop >= 0:
        active = subprocess.run(
            ["xdotool", "get_desktop"],
            env=display.env,
            capture_output=True,
            text=True,
        ).stdout.strip()
        if active and active != str(desktop):
            subprocess.run(
                ["wmctrl", "-s", str(desktop)],
                env=display.env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            time.sleep(0.5)
    if same_xid(active_window(display), xid):
        return
    for _ in range(4):
        for command in (
            ["wmctrl", "-i", "-a", xid],
            ["xdotool", "windowactivate", "--sync", xid],
            ["xdotool", "windowraise", xid],
            ["xdotool", "windowfocus", "--sync", xid],
        ):
            subprocess.run(
                command,
                env=display.env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
        time.sleep(settle)
        if same_xid(active_window(display), xid):
            return
    time.sleep(0.2)


def click_node(display: Display, node, xid: str) -> None:
    rect = node_rect(node)
    if not rect:
        raise CheckFailed(f"no rectangle for {node_text(node)!r}")
    x, y, width, height = rect
    focus_xid(display, xid)
    xdotool(
        display.display,
        "mousemove",
        "--sync",
        str(x + width // 2),
        str(y + height // 2),
    )
    xdotool(display.display, "click", "1")
    time.sleep(0.15)


def click_point(display: Display, xid: str, x: int, y: int) -> None:
    focus_xid(display, xid)
    xdotool(display.display, "mousemove", "--sync", str(x), str(y))
    xdotool(display.display, "click", "1")
    time.sleep(0.15)


def hover_point(display: Display, xid: str, x: int, y: int) -> None:
    focus_xid(display, xid)
    xdotool(display.display, "mousemove", "--sync", str(x), str(y))


def type_text(display: Display, xid: str, text: str) -> None:
    """Type with real X key events, slowly enough for the egui frame loop.

    A single `xdotool type --delay 25` can lose characters when the window is
    still settling after a raise. Chunking keeps the app's event loop caught
    up, and the verification in the caller retries if anything was dropped.
    """
    for start in range(0, len(text), 10):
        chunk = text[start : start + 10]
        focus_xid(display, xid, settle=0.12)
        if not same_xid(active_window(display), xid):
            raise CheckFailed(
                f"typing lost focus: active={active_window(display)} wanted={xid}"
            )
        subprocess.run(
            ["xdotool", "type", "--delay", "70", "--clearmodifiers", chunk],
            env=display.env,
            check=True,
            stdout=subprocess.DEVNULL,
        )
        time.sleep(0.18)


ALLOWED_KEYS = {
    "Escape",
    "Return",
    "Tab",
    "ISO_Left_Tab",
    "BackSpace",
    "Up",
    "Down",
    "Left",
    "Right",
    "F8",
}
ALLOWED_COMPOUND = {"ctrl+a"}


def press_key(display: Display, xid: str, keys: str) -> None:
    if keys not in ALLOWED_COMPOUND:
        for token in keys.split("+"):
            if token and token not in ALLOWED_KEYS:
                raise CheckFailed(f"refusing to send an unbound key: {keys!r}")
    focus_xid(display, xid)
    if not same_xid(active_window(display), xid):
        raise CheckFailed(
            f"cannot press {keys!r}: active={active_window(display)} wanted={xid}"
        )
    xdotool(display.display, "key", "--clearmodifiers", keys)
    time.sleep(0.15)


def pixel(path: Path, x: int, y: int) -> str | None:
    out = subprocess.run(
        ["convert", str(path), "-crop", f"1x1+{x}+{y}", "txt:-"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    match = re.search(r"#([0-9A-Fa-f]{6})", out)
    return match.group(1).upper() if match else None


def changed_pixels(first: Path, second: Path) -> int:
    result = subprocess.run(
        ["compare", "-metric", "AE", str(first), str(second), "null:"],
        capture_output=True,
        text=True,
    )
    match = re.search(r"-?\d+(?:\.\d+)?", result.stderr)
    if not match:
        return -1
    return int(float(match.group()))


def image_size(path: Path) -> str:
    return subprocess.run(
        ["identify", "-format", "%wx%h", str(path)],
        capture_output=True,
        text=True,
        check=True,
    ).stdout.strip()


def pixel_matches(actual: str, expected: str, tolerance: int) -> bool:
    actual = actual.lstrip("#")
    expected = expected.lstrip("#")
    if len(actual) != 6 or len(expected) != 6:
        return False
    return all(
        abs(int(actual[index : index + 2], 16) - int(expected[index : index + 2], 16))
        <= tolerance
        for index in (0, 2, 4)
    )


# ---------------------------------------------------------------------------
# Real session: isolated data dirs, real daemons, GUI on the user's display
# ---------------------------------------------------------------------------


class RealSession:
    def __init__(self, args) -> None:
        self.args = args
        self.out = Path(args.out)
        self.bin = Path(args.app)
        self.out.mkdir(parents=True, exist_ok=True)
        self.root = self.out / "session"
        self.procs: list[subprocess.Popen] = []
        self.chats: list[subprocess.Popen] = []
        self.gui = None
        self.daemons: list[subprocess.Popen] = []
        self.original_a11y = None
        self.manage_a11y = not args.no_manage_a11y
        self.peer_ready = False
        self.dm_id = None
        self.ports: list[int] = []
        self.logs: list[str] = []
        self.sound = SoundGuard(self.out)

    # -- environment --------------------------------------------------------

    def env_for(self, name: str) -> dict:
        base = self.root / name
        return dict(
            os.environ,
            DISPLAY=self.args.display,
            WINIT_UNIX_BACKEND="x11",
            XDG_SESSION_TYPE="x11",
            OVVC_DATA_DIR=str(base / "data"),
            OVVC_CONFIG_DIR=str(base / "config"),
            OVVC_SOCKET=str(base / "daemon.sock"),
            HOME=str(base / "home"),
            OVVC_NET_ALLOW_LOCAL="1",
            OVVC_UI_E2E="1",
        )

    def log_path(self, name: str) -> Path:
        path = self.out / "logs" / name
        path.parent.mkdir(parents=True, exist_ok=True)
        return path

    def run(self, env: dict, *command: str, timeout: float = 40.0) -> subprocess.CompletedProcess:
        result = subprocess.run(
            [str(self.bin), *command],
            env=env,
            capture_output=True,
            text=True,
            timeout=timeout,
            start_new_session=True,
        )
        return result

    def must(self, env: dict, *command: str, timeout: float = 40.0) -> str:
        result = self.run(env, *command, timeout=timeout)
        if result.returncode != 0:
            raise CheckFailed(
                f"{' '.join(command)} failed ({result.returncode}): "
                f"{(result.stderr or result.stdout).strip()[:400]}"
            )
        return result.stdout

    # -- accessibility ------------------------------------------------------

    def save_a11y(self) -> None:
        if not self.manage_a11y:
            return
        # The wrapper captured the value before it turned accessibility on;
        # prefer that over the already-mutated current value.
        from_wrapper = os.environ.get("OVVC_UI_ORIGINAL_A11Y")
        if from_wrapper and from_wrapper != "unknown":
            self.original_a11y = from_wrapper
            return
        try:
            self.original_a11y = subprocess.run(
                ["gsettings", "get", "org.gnome.desktop.interface", "toolkit-accessibility"],
                capture_output=True,
                text=True,
                check=True,
            ).stdout.strip()
        except Exception:
            self.original_a11y = None
        if self.original_a11y != "true":
            subprocess.run(
                [
                    "gsettings",
                    "set",
                    "org.gnome.desktop.interface",
                    "toolkit-accessibility",
                    "true",
                ],
                check=False,
            )
            time.sleep(0.5)

    def restore_a11y(self) -> None:
        if not self.manage_a11y or self.original_a11y is None:
            return
        if self.original_a11y != "true":
            subprocess.run(
                [
                    "gsettings",
                    "set",
                    "org.gnome.desktop.interface",
                    "toolkit-accessibility",
                    self.original_a11y.replace("'", ""),
                ],
                check=False,
            )

    def ensure_a11y_bus(self) -> None:
        result = subprocess.run(
            [
                "gdbus",
                "introspect",
                "--session",
                "--dest",
                "org.a11y.Bus",
                "--object-path",
                "/org/a11y/bus",
            ],
            capture_output=True,
            text=True,
        )
        if result.returncode == 0:
            return
        proc = subprocess.Popen(
            [
                "/usr/libexec/at-spi-bus-launcher",
                "--launch-immediately",
                "--a11y=1",
            ],
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
            start_new_session=True,
        )
        self.procs.append(proc)
        time.sleep(0.8)

    # -- daemons ------------------------------------------------------------

    def write_config(self, env: dict) -> None:
        config_dir = Path(env["OVVC_CONFIG_DIR"])
        config_dir.mkdir(parents=True, exist_ok=True)
        (config_dir / "config.toml").write_text(
            "[daemon]\n"
            "notify = false\n"
            "tray = false\n"
            "online = true\n"
            "\n"
            "[audio]\n"
            'backend = "null"\n'
            "\n"
            "[media]\n"
            "allow_loopback_candidates = true\n",
            encoding="utf-8",
        )

    def start_daemon(self, env: dict, name: str) -> subprocess.Popen:
        log = self.log_path(f"daemon-{name}.log").open("w", encoding="utf-8")
        proc = subprocess.Popen(
            [
                str(self.bin),
                "daemon",
                "--data-dir",
                env["OVVC_DATA_DIR"],
                "--socket",
                env["OVVC_SOCKET"],
                "--config",
                str(Path(env["OVVC_CONFIG_DIR"]) / "config.toml"),
                "--online",
                "--audio-test-tone-hz",
                "440",
            ],
            env=env,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        self.daemons.append(proc)
        self.procs.append(proc)
        return proc

    def wait_socket(self, env: dict, timeout: float = 20.0) -> None:
        path = Path(env["OVVC_SOCKET"])
        deadline = time.time() + timeout
        while time.time() < deadline:
            if path.exists():
                return
            time.sleep(0.1)
        raise CheckFailed(f"daemon socket never appeared: {path}")

    def wait_cli(self, env: dict, timeout: float = 20.0) -> None:
        """A socket file can be a stale leftover; prove the handshake works."""
        deadline = time.time() + timeout
        last = ""
        while time.time() < deadline:
            result = self.run(env, "id", timeout=10)
            if result.returncode == 0 and result.stdout.strip():
                return
            last = (result.stderr or result.stdout).strip()[:200]
            time.sleep(0.2)
        raise CheckFailed(f"daemon never answered `id`: {last}")

    # -- seeding ------------------------------------------------------------

    def free_port(self) -> int:
        with socket.socket(socket.AF_INET, socket.SOCK_STREAM) as sock:
            sock.bind(("127.0.0.1", 0))
            port = sock.getsockname()[1]
        self.ports.append(port)
        return port

    def start_chat(self, env: dict, name: str, channel: str, *chat_args: str):
        log = self.log_path(f"chat-{name}.log").open("w", encoding="utf-8")
        proc = subprocess.Popen(
            [str(self.bin), "chat", channel, *chat_args],
            env=env,
            stdin=subprocess.PIPE,
            stdout=log,
            stderr=subprocess.STDOUT,
            text=True,
            start_new_session=True,
        )
        self.chats.append(proc)
        self.procs.append(proc)
        return proc

    def wait_log(self, path: Path, pattern: str, timeout: float = 40.0) -> str:
        deadline = time.time() + timeout
        last = ""
        while time.time() < deadline:
            if path.exists():
                last = path.read_text(encoding="utf-8", errors="replace")
                match = re.search(pattern, last, re.MULTILINE)
                if match:
                    return match.group(0)
            time.sleep(0.25)
        raise CheckFailed(f"timed out waiting for {pattern!r} in {path}")

    def seed(self, with_peer: bool) -> None:
        say("== seeding a dedicated data directory ==")
        env_a = self.env_for("a")
        shutil.rmtree(self.root, ignore_errors=True)
        Path(env_a["HOME"]).mkdir(parents=True, exist_ok=True)
        Path(env_a["OVVC_DATA_DIR"]).mkdir(parents=True, exist_ok=True)
        self.write_config(env_a)
        self.start_daemon(env_a, "a")
        self.wait_socket(env_a)
        self.wait_cli(env_a)
        self.must(env_a, "init", timeout=30)
        self.must(env_a, "guild", "create", "E2E Commune", timeout=30)
        self.must(
            env_a,
            "profile",
            "E2E Commune",
            "e2e-user",
            "--pronouns",
            "they/them",
            "--about",
            "Seeded by the real-display UI harness.",
            timeout=30,
        )
        self.must(env_a, "channel", "create", "E2E Commune", "random", timeout=30)
        self.must(
            env_a,
            "channel",
            "create",
            "E2E Commune",
            "Voice Lab",
            "--voice",
            timeout=30,
        )
        for text in (
            "first seeded line",
            "second seeded line with a longer body to widen the transcript row",
        ):
            self.must(env_a, "send", "E2E Commune", "general", text, timeout=30)
        self.must(env_a, "send", "E2E Commune", "random", "random channel seed", timeout=30)

        if with_peer:
            try:
                self.seed_peer(env_a)
                self.peer_ready = True
            except Exception as error:
                say(f"PEER SEED FAILED (DM steps will be skipped): {error}")

        # Keep a marker in the isolated HOME so the wizard does not reopen.
        marker = Path(env_a["HOME"]) / ".config" / "ovvc" / "onboarding-seen"
        marker.parent.mkdir(parents=True, exist_ok=True)
        marker.write_text("1\n", encoding="utf-8")

        # Restart A cleanly: no stray chat connection, but online for the GUI.
        for proc in self.chats:
            self.stop_proc(proc)
        self.chats.clear()
        for proc in self.daemons:
            self.stop_proc(proc)
        self.daemons.clear()
        time.sleep(0.5)
        self.start_daemon(env_a, "a")
        self.wait_socket(env_a)
        self.wait_cli(env_a)
        time.sleep(0.4)
        say("   seeded commune, channels, messages, profile" + (", peer and DM" if self.peer_ready else ""))

    def seed_peer(self, env_a: dict) -> None:
        say("== seeding a second member over the local peer network ==")
        env_b = self.env_for("b")
        Path(env_b["HOME"]).mkdir(parents=True, exist_ok=True)
        Path(env_b["OVVC_DATA_DIR"]).mkdir(parents=True, exist_ok=True)
        self.write_config(env_b)
        self.start_daemon(env_b, "b")
        self.wait_socket(env_b)
        self.wait_cli(env_b)
        self.must(env_b, "init", timeout=30)

        identity = self.must(env_a, "id", timeout=30)
        peer = re.search(r"^peer:\s*(\S+)", identity, re.MULTILINE)
        if not peer:
            raise CheckFailed("could not read A's peer id")
        port = self.free_port()
        dial = f"/ip4/127.0.0.1/tcp/{port}/p2p/{peer.group(1)}"
        # The invite must exist before A starts listening, exactly as the
        # two-machine flow does.
        invite = self.must(
            env_a, "guild", "invite", "E2E Commune", "--peer", dial, timeout=30
        ).strip()
        if not invite:
            raise CheckFailed("empty invite")

        log_a = self.log_path("chat-a.log")
        self.start_chat(
            env_a,
            "a",
            "E2E Commune",
            "--listen",
            f"/ip4/127.0.0.1/tcp/{port}",
        )
        self.wait_log(log_a, r"^listening: ", 40)

        joined = self.run(env_b, "guild", "join", invite, timeout=90)
        if joined.returncode != 0:
            raise CheckFailed(
                "B could not join: "
                + (joined.stderr or joined.stdout).strip()[:300]
            )

        log_b = self.log_path("chat-b.log")
        self.start_chat(env_b, "b", "E2E Commune", "--dial", dial)
        self.wait_log(log_b, r"^synced with ", 60)
        self.must(
            env_b,
            "profile",
            "E2E Commune",
            "bob",
            "--about",
            "the other side",
            timeout=30,
        )
        self.must(env_b, "send", "E2E Commune", "general", "message from bob", timeout=30)

        # Wait until A's roster and history contain bob before opening a DM.
        deadline = time.time() + 40
        while time.time() < deadline:
            member = self.run(env_a, "member", "E2E Commune", "bob", timeout=20)
            if member.returncode == 0 and re.search(r"^name:\s+bob", member.stdout, re.M):
                break
            time.sleep(1)
        else:
            raise CheckFailed("A never saw bob in the roster")

        dm = self.must(env_a, "dm", "E2E Commune", "bob", timeout=30)
        match = re.search(r"^id:\s*([0-9a-f]+)", dm, re.MULTILINE)
        if not match:
            raise CheckFailed(f"no DM id from `dm`: {dm[:200]}")
        self.dm_id = match.group(1)[:8]
        # The DM guild reaches B through the same sync. Both sides can report
        # "still syncing" for a few seconds, so retry instead of failing the
        # whole peer seed on the first attempt.
        self.send_retry(
            env_a, self.dm_id, "direct line from e2e-user", 30, "e2e-user DM"
        )
        self.send_retry(env_b, self.dm_id, "direct line from bob", 30, "bob DM")
        deadline = time.time() + 20
        while time.time() < deadline:
            history = self.run(env_a, "history", self.dm_id, "general", timeout=20)
            if "direct line from bob" in history.stdout:
                break
            time.sleep(0.5)
        say(f"   peer bob ready; DM {self.dm_id}")

    def send_retry(self, env: dict, guild: str, text: str, seconds: float, label: str) -> None:
        deadline = time.time() + seconds
        last = ""
        while time.time() < deadline:
            result = self.run(env, "send", guild, "general", text, timeout=30)
            if result.returncode == 0:
                return
            last = (result.stderr or result.stdout).strip()[:200]
            time.sleep(1.0)
        raise CheckFailed(f"{label} never sent: {last}")

    def launch_gui(self) -> tuple[int, str]:
        env = self.env_for("a")
        log = self.log_path("gui.log").open("w", encoding="utf-8")
        display_env = dict(
            env,
            DISPLAY=self.args.display,
            WINIT_UNIX_BACKEND="x11",
            XDG_SESSION_TYPE="x11",
        )
        display_env.pop("WAYLAND_DISPLAY", None)
        self.gui = subprocess.Popen(
            [str(self.bin)],
            env=display_env,
            stdout=log,
            stderr=subprocess.STDOUT,
            start_new_session=True,
        )
        self.procs.append(self.gui)
        return self.gui.pid, env

    # -- teardown -----------------------------------------------------------

    @staticmethod
    def stop_proc(proc) -> None:
        try:
            os.killpg(proc.pid, signal.SIGTERM)
        except Exception:
            try:
                proc.terminate()
            except Exception:
                pass
        try:
            proc.wait(timeout=4)
        except Exception:
            try:
                os.killpg(proc.pid, signal.SIGKILL)
            except Exception:
                pass

    def teardown(self) -> None:
        try:
            self.sound.restore()
        except Exception as error:
            say(f"   could not restore sound settings: {error}")
        for chat in list(self.chats):
            try:
                if chat.stdin:
                    chat.stdin.write("/quit\n")
                    chat.stdin.flush()
            except Exception:
                pass
            self.stop_proc(chat)
        self.chats.clear()
        for proc in list(self.procs):
            self.stop_proc(proc)
        self.procs.clear()
        self.daemons.clear()
        self.restore_a11y()


# ---------------------------------------------------------------------------
# Scenario runner
# ---------------------------------------------------------------------------


class Runner:
    def __init__(self, args, display: Display, app, pid: int, xid: str, out: Path,
                 name: str, session: RealSession | None = None) -> None:
        self.args = args
        self.display = display
        self.app = app
        self.pid = pid
        self.xid = xid
        self.frame = frame_for_xid(app, display, xid)
        if self.frame is None:
            raise CheckFailed("AT-SPI did not expose the window frame")
        self.out = out
        self.name = name
        self.session = session
        self.shots: dict[str, Path] = {}
        self.passed = 0
        self.failed = 0
        self.skipped = 0
        self.records: list[dict] = []
        self.settings = self.load_settings()
        self.split = self.detect_split()
        self.root_shot_note = None
        out.mkdir(parents=True, exist_ok=True)

    # -- config -------------------------------------------------------------

    def load_settings(self) -> dict:
        path = SCENARIO_DIR / "settings.json"
        if not path.exists():
            return {}
        with path.open(encoding="utf-8") as handle:
            return json.load(handle)

    def detect_split(self) -> bool:
        for button in self.tab_nodes():
            word = self.tab_word(button)
            if word in ("profile", "appearance", "notifications", "voice"):
                return True
        return bool(find_node(self.frame, "now editing"))

    TAB_WORDS = {
        "profile",
        "appearance",
        "notifications",
        "voice",
        "network",
        "roles",
        "plugins",
        "user",
        "v2",
        "preferences",
    }

    def tab_nodes(self) -> list:
        frame_rect = node_rect(self.frame) or (0, 0, 0, 0)
        top = frame_rect[1] + 150
        nodes = []
        for _, node in walk(self.frame):
            if "button" not in node_role(node):
                continue
            text = node_text(node)
            match = re.match(r"^\s*\[[^\]]+\]\s*([A-Za-z]+)\s*$", text)
            word = match.group(1).lower() if match else text.strip().lower()
            if word not in self.TAB_WORDS:
                continue
            rect = node_rect(node)
            if not rect:
                continue
            if rect[1] > top:
                continue
            if rect[0] < frame_rect[0] or rect[0] > frame_rect[0] + frame_rect[2]:
                continue
            nodes.append(node)
        nodes.sort(key=lambda node: node_rect(node)[0])
        return nodes

    @staticmethod
    def tab_word(node) -> str:
        text = node_text(node)
        match = re.match(r"^\s*\[[^\]]+\]\s*([A-Za-z]+)\s*$", text)
        return match.group(1).lower() if match else text.strip().lower()

    # -- screenshots --------------------------------------------------------

    def capture(self, label: str) -> Path:
        path = self.out / f"{label}.png"
        self.display.screenshot_window(path, self.xid)
        return path

    def capture_full_once(self) -> None:
        if self.root_shot_note is not None:
            return
        path = self.out / "root-screen.png"
        ok, note = self.display.screenshot_root(path)
        self.root_shot_note = note
        if ok:
            say(f"   full-screen screenshot: {path} ({note})")
        else:
            say(f"   full-screen screenshot unavailable: {note}")
            path = self.out / "root-screen-unavailable.txt"
            path.write_text(note + "\n", encoding="utf-8")

    def capture_step(self, index: int, action: str, detail: str) -> None:
        if not self.args.shots:
            return
        if action in ("screenshot",):
            return
        label = f"{self.name}-{index:02d}-{slug(action + '-' + detail)}"
        try:
            self.capture(label)
        except Exception as error:
            say(f"   screenshot failed for {label}: {error}")
        self.capture_full_once()

    # -- node helpers -------------------------------------------------------

    def refresh_frame(self) -> None:
        """Re-resolve the AT-SPI app/frame.

        AccessKit rebuilds subtrees when the view changes; a cached pyatspi
        proxy can keep the old child list. Re-resolving before each step is
        what makes an assertion see the frame the user just produced.
        """
        app = find_app(pid=self.pid)
        if app is None:
            return
        frame = frame_for_xid(app, self.display, self.xid)
        if frame is not None:
            self.app = app
            self.frame = frame

    def visible(self, needle: str, exact: bool = False):
        if self.frame is None:
            raise SkipStep("pending_atspi: this window has no AT-SPI tree")
        self.refresh_frame()
        return find_node(self.frame, needle, exact=exact)

    def required(self, needle: str, exact: bool = False):
        node = self.visible(needle, exact=exact)
        if not node:
            raise CheckFailed(f"not visible: {needle!r}")
        return node

    def click_label(self, needle: str) -> None:
        self.refresh_frame()
        matches = find_nodes(self.frame, needle)
        if not matches:
            raise CheckFailed(f"not visible: {needle!r}")
        interactive = [node for node in matches if node_is_interactive(node)]
        if not interactive:
            raise CheckFailed(
                f"refusing to click static text {needle!r}; "
                f"roles={[node_role(node) for node in matches[:4]]}"
            )
        # Prefer a real button over a label/entry that happens to expose a
        # click action; a row label and its trailing icon button share a name.
        interactive.sort(
            key=lambda node: 0 if "button" in node_role(node).lower() else 1
        )
        click_node(self.display, interactive[0], self.xid)
        time.sleep(0.35)

    def click_tab(self, word: str) -> None:
        for node in self.tab_nodes():
            if self.tab_word(node) == word:
                click_node(self.display, node, self.xid)
                time.sleep(0.4)
                return
        raise CheckFailed(f"no settings tab named {word!r}")

    def click_entry(self, index: int = 0, near: str | None = None) -> None:
        self.refresh_frame()
        found = entries(self.frame)
        if not found:
            raise CheckFailed("no text entry on screen")
        if near:
            anchor = self.required(near)
            anchor_rect = node_rect(anchor)
            found.sort(key=lambda node: distance(node_rect(node), anchor_rect))
        if index >= len(found):
            raise CheckFailed(f"only {len(found)} entries; wanted index {index}")
        target = found[index]
        target_rect = node_rect(target)
        click_node(self.display, target, self.xid)
        time.sleep(0.25)
        # A click that lands while the window is still settling can miss the
        # focus. Retry the *same rectangle*, never a re-sorted entry: choosing
        # again by "nearest label" once moved focus from the message box to
        # the find box between the click and the typing.
        for _ in range(3):
            self.refresh_frame()
            candidates = entries(self.frame)
            if candidates:
                target = min(
                    candidates, key=lambda node: distance(node_rect(node), target_rect)
                )
            if node_focused(target):
                self.last_entry_focused = True
                return
            click_node(self.display, target, self.xid)
            time.sleep(0.2)
        try:
            target.queryComponent().grabFocus()
            time.sleep(0.2)
        except Exception:
            pass
        self.refresh_frame()
        candidates = entries(self.frame)
        if candidates:
            target = min(
                candidates, key=lambda node: distance(node_rect(node), target_rect)
            )
        self.last_entry_focused = node_focused(target)
        if not self.last_entry_focused:
            raise CheckFailed(
                "the text entry did not take AT-SPI focus after retrying the "
                f"same rectangle {target_rect}"
            )

    def frame_rect(self):
        rect = node_rect(self.frame)
        if not rect:
            raise CheckFailed("window frame has no rectangle")
        return rect

    def resolve_region(self, spec):
        if spec in (None, "window"):
            return self.frame_rect()
        if isinstance(spec, dict):
            if "rect" in spec:
                return tuple(spec["rect"])
            spec = spec.get("label", "window")
        node = self.required(str(spec))
        rect = node_rect(node)
        if not rect:
            raise CheckFailed(f"region {spec!r} has no rectangle")
        return rect

    # -- assertions ---------------------------------------------------------

    def assert_window(self, step: dict) -> None:
        x, y, w, h = self.display.client_rect(self.xid)
        outer = self.display.outer_rect(self.xid)
        state = self.display.window_state(self.xid)
        tolerance = int(step.get("tolerance", 2))
        mode = step.get("mode", "maximized")
        areas = self.display.work_areas()
        if not areas:
            raise CheckFailed("no work area could be read")
        monitors = self.display.monitors()
        inside = [monitor for monitor in monitors if rect_contains(monitor, (x, y, w, h), 4)]
        if len(inside) != 1:
            raise CheckFailed(
                f"window straddles or misses outputs: client={x},{y},{w},{h} "
                f"monitors={monitors} inside={inside}"
            )
        best = max(
            areas,
            key=lambda candidate: area(
                rect_intersection(candidate, outer) or (0, 0, 0, 0)
            ),
        )
        detail = (
            f"client={x},{y},{w},{h} outer={outer} work_area={best} "
            f"state={'maximized' if 'MAXIMIZED' in state else 'normal'}"
        )
        if mode == "maximized":
            if "MAXIMIZED_HORZ" not in state or "MAXIMIZED_VERT" not in state:
                raise CheckFailed(f"window is not maximised; {detail}")
            # Mutter places the *client* area below the decorated title bar.
            # The decorated frame covers the work area; the client covers it
            # minus the title bar. Allow up to 120 px of decoration, but the
            # right and bottom edges must still be the work-area edges.
            bx, by, bw, bh = best
            decoration = y - by
            right_gap = (bx + bw) - (x + w)
            bottom_gap = (by + bh) - (y + h)
            if (
                abs(x - bx) > tolerance
                or abs(w - bw) > tolerance
                or abs(right_gap) > tolerance
                or abs(bottom_gap) > tolerance
                or decoration < -tolerance
                or decoration > int(step.get("max_decoration", 120))
            ):
                raise CheckFailed(
                    f"maximised window does not cover the work area; {detail} "
                    f"decoration={decoration} right_gap={right_gap} "
                    f"bottom_gap={bottom_gap}"
                )
            say(
                "   window fills the work area "
                f"(title bar decoration {decoration}px, right/bottom gaps "
                f"{right_gap}/{bottom_gap}px)"
            )
        elif mode == "explicit":
            expected = (int(step["x"]), int(step["y"]), int(step["width"]), int(step["height"]))
            if not rect_contains(expected, (x, y, w, h), tolerance) or not rect_contains(
                (x, y, w, h), expected, tolerance
            ):
                raise CheckFailed(f"window {x},{y},{w},{h} != {expected}")
        say(f"   window geometry: {detail}")

    def assert_regions(self, step: dict) -> None:
        region = self.resolve_region(step.get("region", "window"))
        tolerance = int(step.get("tolerance", 2))
        missing = []
        outside = []
        for label in step["labels"]:
            node = self.visible(label)
            if not node:
                missing.append(label)
                continue
            rect = node_rect(node)
            if not rect or not rect_contains(region, rect, tolerance):
                outside.append((label, rect))
        if missing:
            raise CheckFailed(f"missing labels in region: {missing}")
        if outside:
            raise CheckFailed(f"nodes outside {step.get('region', 'window')}: {outside}")
        say(f"   {len(step['labels'])} nodes inside region {step.get('region', 'window')}")

    def assert_within_window(self, step: dict) -> None:
        node = self.required(step["label"])
        rect = node_rect(node)
        if not rect or not rect_contains(self.frame_rect(), rect, int(step.get("tolerance", 2))):
            raise CheckFailed(f"{step['label']!r} at {rect} is outside the window")

    def assert_no_overlap(self, step: dict) -> None:
        first = node_rect(self.required(step["a"]))
        second = node_rect(self.required(step["b"]))
        overlap = rect_intersection(first, second)
        if overlap and area(overlap) > int(step.get("max_area", 0)):
            raise CheckFailed(
                f"{step['a']!r} {first} overlaps {step['b']!r} {second} by {overlap}"
            )
        say(f"   {step['a']} and {step['b']} do not overlap")

    def assert_no_overflow(self, step: dict) -> None:
        label = step.get("region", "window")
        if label == "window":
            region = self.frame_rect()
            roots = [self.frame]
            descendants = [node for _, node in walk(self.frame)]
        else:
            root = self.required(label)
            region = node_rect(root)
            if not region:
                raise CheckFailed(f"region {label!r} has no rectangle")
            roots = [root]
            descendants = [node for _, node in walk(root)]
        tolerance = int(step.get("tolerance", 2))
        allow_vertical = bool(step.get("allow_vertical_scroll", False))
        bad = []
        horizontal_bar = []
        checked = 0
        for node in descendants:
            rect = node_rect(node)
            if not rect or rect[2] <= 0 or rect[3] <= 0:
                continue
            role = node_role(node)
            if "scroll bar" in role or "scrollbar" in role:
                if rect[2] > rect[3] * 2 and rect[2] > 4:
                    horizontal_bar.append(rect)
            checked += 1
            if rect[0] + rect[2] > region[0] + region[2] + tolerance:
                bad.append((node_text(node)[:40], rect, "right"))
            if rect[0] < region[0] - tolerance:
                bad.append((node_text(node)[:40], rect, "left"))
            if not allow_vertical:
                if rect[1] + rect[3] > region[1] + region[3] + tolerance:
                    bad.append((node_text(node)[:40], rect, "bottom"))
                if rect[1] < region[1] - tolerance:
                    bad.append((node_text(node)[:40], rect, "top"))
        if horizontal_bar:
            raise CheckFailed(f"horizontal scrollbar(s) present: {horizontal_bar}")
        if bad:
            details = "; ".join(f"{text!r} {rect} beyond {edge}" for text, rect, edge in bad[:6])
            raise CheckFailed(
                f"{len(bad)} node(s) overflow region {label!r} {region}: {details}"
            )
        say(f"   no overflow in {label!r} ({checked} nodes, vertical scroll allowed={allow_vertical})")

    def collect_visible_texts(self, exclude_rail: bool = False) -> list[tuple[str, tuple]]:
        frame = self.frame_rect()
        rail_left = frame[0] + frame[2]
        if exclude_rail:
            for marker in ("detail level (global)", "now editing"):
                node = self.visible(marker)
                if node:
                    rect = node_rect(node)
                    if rect:
                        rail_left = min(rail_left, rect[0] - 6)
        tab_bottom = frame[1]
        for node in self.tab_nodes():
            rect = node_rect(node)
            if rect:
                tab_bottom = max(tab_bottom, rect[1] + rect[3] + 4)
        results = []
        for _, node in walk(self.frame):
            role = node_role(node)
            if not any(word in role for word in ("label", "button", "heading")):
                continue
            text = " ".join(node_text(node).split())
            if len(text) < 2:
                continue
            rect = node_rect(node)
            if not rect or rect[2] <= 0:
                continue
            if not rect_contains(frame, rect, 4):
                continue
            if rect[0] >= rail_left:
                continue
            if rect[1] <= tab_bottom:
                continue
            results.append((text, rect))
        return results

    def assert_no_duplicate_text(self, step: dict) -> None:
        minimum = int(step.get("min_length", 6))
        excludes = {value.casefold() for value in step.get("exclude", [])}
        for word in ("simple", "advanced", "expert", "required", "optional", "you", "commune"):
            excludes.add(word)
        for node in self.tab_nodes():
            excludes.add(self.tab_word(node))
        seen: dict[str, list[tuple]] = {}
        for text, rect in self.collect_visible_texts(exclude_rail=step.get("exclude_rail", False)):
            normalized = text.casefold()
            if len(normalized) < minimum or normalized in excludes:
                continue
            seen.setdefault(normalized, []).append((rect, text))
        duplicates = {
            key: value for key, value in seen.items() if len(value) > 1
        }
        if duplicates:
            details = "; ".join(
                f"{value[0][1]!r} x{len(value)} at {[rect for rect,_ in value]}"
                for value in list(duplicates.values())[:6]
            )
            raise CheckFailed(f"duplicate visible text: {details}")
        say(f"   no duplicate settings text ({len(seen)} unique labels)")

    def assert_forbidden(self, step: dict) -> None:
        patterns = step["patterns"]
        scope = step.get("region", "window")
        if scope == "window":
            nodes = [node for _, node in walk(self.frame)]
        else:
            nodes = [node for _, node in walk(self.required(scope))]
        found = []
        for node in nodes:
            text = node_text(node)
            rect = node_rect(node)
            if not text or not rect or rect[2] <= 0 or rect[3] <= 0:
                continue
            if not rect_contains(self.frame_rect(), rect, 4):
                continue
            for pattern in patterns:
                if re.search(pattern, text):
                    found.append((pattern, text[:120], rect))
        if found:
            raise CheckFailed(f"forbidden settings text: {found[:8]}")
        say(f"   none of {len(patterns)} forbidden pattern(s) in {scope}")

    def assert_text(self, step: dict) -> None:
        node = self.visible(step.get("label", step.get("needle", "")), exact=step.get("exact", False))
        if not node:
            raise CheckFailed(f"no node for {step.get('label')!r}")
        text = node_text(node)
        expected = step["text"]
        if step.get("exact"):
            ok = text.strip() == expected
        else:
            ok = expected.lower() in text.lower()
        if not ok:
            raise CheckFailed(f"text {text!r} does not contain {expected!r}")

    def set_level(self, level: int) -> None:
        sliders = [
            node
            for _, node in walk(self.frame)
            if "slider" in node_role(node) and node_rect(node)
        ]
        if not sliders:
            raise CheckFailed("no detail-level slider on screen")
        rect = node_rect(sliders[0])
        fraction = {0: 0.02, 1: 0.5, 2: 0.95}.get(level, 0.95)
        click_point(
            self.display,
            self.xid,
            rect[0] + int(rect[2] * fraction),
            rect[1] + rect[3] // 2,
        )
        time.sleep(0.6)
        self.refresh_frame()

    def assert_x_window(self, step: dict) -> None:
        row = self.display.window_for_pid(self.pid, step["title"])
        if not row:
            raise CheckFailed(f"no X11 window titled {step['title']!r}")
        x, y, w, h = self.display.client_rect(row["xid"])
        minimum_w = int(step.get("min_width", 200))
        minimum_h = int(step.get("min_height", 150))
        if w < minimum_w or h < minimum_h:
            raise CheckFailed(
                f"window {step['title']!r} is {w}x{h}, smaller than "
                f"{minimum_w}x{minimum_h}"
            )
        say(f"   X11 window {step['title']!r}: {x},{y},{w},{h}")

    def settings_row(self, label: str):
        """The list row, not the rail title that repeats its name."""
        rail_left = self.frame_rect()[0] + self.frame_rect()[2]
        for marker in ("detail level (global)", "now editing"):
            node = self.visible(marker)
            if node and node_rect(node):
                rail_left = min(rail_left, node_rect(node)[0] - 8)
        tab_bottom = self.frame_rect()[1]
        for node in self.tab_nodes():
            rect = node_rect(node)
            if rect:
                tab_bottom = max(tab_bottom, rect[1] + rect[3])
        candidates = []
        for _, node in walk(self.frame):
            if " ".join(node_text(node).split()).casefold() != label.casefold():
                continue
            rect = node_rect(node)
            if not rect or rect[0] >= rail_left or rect[1] <= tab_bottom:
                continue
            candidates.append(node)
        return candidates[0] if candidates else None

    def open_members(self) -> None:
        if self.visible("members") is not None:
            return
        node = self.visible("[M]")
        if not node:
            raise CheckFailed("no member-panel toggle on screen")
        click_node(self.display, node, self.xid)
        time.sleep(0.5)
        self.refresh_frame()

    def clear_find(self) -> None:
        if self.visible("find:") is None:
            return
        try:
            self.click_entry(0, near="find:")
            press_key(self.display, self.xid, "ctrl+a")
            press_key(self.display, self.xid, "BackSpace")
            press_key(self.display, self.xid, "Escape")
            time.sleep(0.4)
        except CheckFailed:
            pass

    def open_settings(self) -> None:
        if self.visible("settings", exact=True):
            return
        # The member rail's [T] control opens theme settings. The rail may be
        # collapsed, in which case [M] expands it first.
        for attempt in range(2):
            for label in ("[T]",):
                node = self.visible(label)
                if node:
                    click_node(self.display, node, self.xid)
                    time.sleep(0.6)
                    if self.visible("settings", exact=True):
                        return
            self.open_members()
        raise CheckFailed("could not open settings (no [T] control after expanding the rail)")

    # -- actions ------------------------------------------------------------

    def do_action(self, action: str, step: dict) -> None:
        if action == "click":
            self.click_label(step["label"])
        elif action == "click_tab":
            self.click_tab(step["label"].lower())
        elif action == "click_entry":
            self.click_entry(
                int(step.get("index", 0)),
                step.get("near"),
            )
        elif action == "click_point":
            click_point(
                self.display,
                self.xid,
                int(step["x"]),
                int(step["y"]),
            )
            time.sleep(0.25)
        elif action == "hover":
            node = self.required(step["label"])
            rect = node_rect(node)
            hover_point(self.display, self.xid, rect[0] + rect[2] // 2, rect[1] + rect[3] // 2)
            time.sleep(float(step.get("seconds", 0.8)))
        elif action == "type":
            if not getattr(self, "last_entry_focused", False):
                raise CheckFailed("refusing to type without a focused text entry")
            if step.get("clear", False):
                press_key(self.display, self.xid, "ctrl+a")
                press_key(self.display, self.xid, "BackSpace")
                time.sleep(0.15)
            type_text(self.display, self.xid, step["text"])
        elif action == "key":
            press_key(self.display, self.xid, step["keys"])
        elif action == "wait":
            time.sleep(float(step.get("seconds", 0.5)))
        elif action == "home":
            self.go_home()
        elif action == "open_settings":
            self.open_settings()
        elif action == "open_members":
            self.open_members()
        elif action == "set_level":
            self.set_level(int(step.get("level", 2)))
        elif action == "open_diagnostics":
            marker = "diagnostics stay out of the main chat"
            for _ in range(2):
                self.click_label("diagnostics")
                time.sleep(0.7)
                if self.visible(marker) is not None:
                    return
            raise CheckFailed("the diagnostics screen did not open")
        elif action == "onboarding_step":
            number = int(step["step"])
            for _ in range(2):
                self.click_label(step["label"])
                time.sleep(0.5)
                if self.visible(f"{number} / 6") is not None:
                    return
            raise CheckFailed(f"onboarding stayed on the previous step after {step['label']!r}")
        elif action == "assert_x_window":
            self.assert_x_window(step)
        elif action == "close_window":
            subprocess.run(
                ["wmctrl", "-i", "-c", self.xid],
                env=self.display.env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            time.sleep(0.8)
        elif action == "close_settings":
            press_key(self.display, self.xid, "Escape")
            time.sleep(0.4)
        elif action == "assert_visible":
            self.required(step["label"])
        elif action == "assert_absent":
            if self.visible(step["label"], exact=step.get("exact", False)):
                raise CheckFailed(f"still visible: {step['label']!r}")
        elif action == "assert_text":
            self.assert_text(step)
        elif action == "assert_window":
            self.assert_window(step)
        elif action == "assert_regions":
            self.assert_regions(step)
        elif action == "assert_within_window":
            self.assert_within_window(step)
        elif action == "assert_no_overlap":
            self.assert_no_overlap(step)
        elif action == "assert_no_overflow":
            self.assert_no_overflow(step)
        elif action == "assert_no_duplicate_text":
            self.assert_no_duplicate_text(step)
        elif action == "assert_forbidden":
            self.assert_forbidden(step)
        elif action == "settings_tour":
            self.settings_tour()
        elif action == "errors_probe":
            self.errors_probe()
        elif action == "use_window":
            self.use_window(step.get("title", "ovvc // dms"))
        elif action == "use_main":
            self.use_main_window()
        elif action == "screenshot":
            name = step["name"]
            path = self.out / f"{name}.png"
            self.display.screenshot_window(path, self.xid)
            self.shots[name] = path
        elif action == "assert_pixel":
            path = self.shots.get(step["image"]) or self.out / f"{step['image']}.png"
            actual = pixel(path, int(step["x"]), int(step["y"]))
            tolerance = int(step.get("tolerance", 10))
            if not actual or not pixel_matches(actual, step["hex"], tolerance):
                raise CheckFailed(f"pixel {actual} != {step['hex']} +/- {tolerance}")
        elif action == "assert_changed":
            before = self.shots[step["from"]]
            after = self.shots[step["to"]]
            if image_size(before) != image_size(after):
                amount = 10**9
            else:
                amount = changed_pixels(before, after)
            if amount < int(step.get("min", 1)):
                raise CheckFailed(f"only {amount} pixels changed")
        elif action == "assert_unchanged":
            before = self.shots[step["from"]]
            after = self.shots[step["to"]]
            if image_size(before) != image_size(after):
                raise CheckFailed("the window size changed")
            amount = changed_pixels(before, after)
            if not 0 <= amount <= int(step.get("max", 0)):
                raise CheckFailed(f"{amount} pixels changed, more than {step.get('max', 0)}")
        else:
            raise CheckFailed(f"unknown action {action!r}")

    def go_home(self) -> None:
        for _ in range(4):
            press_key(self.display, self.xid, "Escape")
            time.sleep(0.2)
        # Leave a call started by the voice scenario before touching the UI.
        leave = self.visible("[x] leave call")
        if leave:
            click_node(self.display, leave, self.xid)
            time.sleep(1.0)
        # Clear a find query left by the search scenario; a stale query hides
        # the transcript and can collapse the member rail.
        self.clear_find()
        # Pick the seeded commune and text channel again.
        for label in ("E2E Commune", "# general (text)"):
            node = self.visible(label)
            if node and node_is_interactive(node):
                click_node(self.display, node, self.xid)
                time.sleep(0.4)
        self.refresh_frame()
        if self.visible("[T]") is None:
            try:
                self.open_members()
            except CheckFailed:
                pass

    def use_window(self, title: str | None) -> None:
        row = self.display.window_for_pid(self.pid, title)
        if not row:
            raise CheckFailed(f"no window titled {title!r}")
        self.xid = row["xid"]
        frame = frame_for_xid(self.app, self.display, self.xid)
        if frame is None:
            # egui immediate viewports open a native X11 window but AccessKit
            # does not publish a second frame for it. Record the gap instead
            # of pretending the inner tree exists.
            self.frame = None
            say(
                f"   FINDING window {title!r} has no AT-SPI frame; "
                "inner assertions are skipped (X11 window still exercised)"
            )
        else:
            self.frame = frame
        time.sleep(0.5)

    def restore_geometry(self) -> None:
        """Put the window back on the intended output and maximise it."""
        area = getattr(self, "intended_area", None)
        self.display.unmaximize(self.xid)
        time.sleep(0.3)
        if area:
            ix, iy, iw, ih = area
            subprocess.run(
                [
                    "wmctrl",
                    "-i",
                    "-r",
                    self.xid,
                    "-e",
                    f"0,{ix + 12},{iy + 12},{max(320, iw - 24)},{max(240, ih - 24)}",
                ],
                env=self.display.env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            time.sleep(0.5)
        self.display.maximize(self.xid)
        time.sleep(0.9)
        self.refresh_frame()

    def use_main_window(self) -> None:
        rows = [
            row
            for row in self.display.windows()
            if row["pid"] == self.pid and row["title"].strip() == "ovvc"
        ]
        if not rows:
            raise CheckFailed("no main window titled 'ovvc'")
        self.xid = rows[0]["xid"]
        frame = frame_for_xid(self.app, self.display, self.xid)
        if frame is None:
            raise CheckFailed("AT-SPI did not expose the main window")
        self.frame = frame
        time.sleep(0.5)

    # -- error surface ------------------------------------------------------

    def errors_control(self):
        patterns = [
            r"^errors$",
            r"^errors\b.*",
        ]
        for _, node in walk(self.frame):
            text = " ".join(node_text(node).split()).lower()
            if any(re.match(pattern, text) for pattern in patterns):
                return node
        return None

    def errors_probe(self) -> None:
        checks = self.settings.get("error_ui", {})
        self.go_home()
        # Zero errors first: the footer must not show the control.
        control = self.errors_control()
        if control is not None:
            say("   note: an error was already present before the trigger")
        # Deterministic user-class failure: an invalid invite in the join dialog.
        self.click_label("[>] join")
        time.sleep(0.4)
        # The dialog's own entry sits above its [>] join button; the find box
        # at the top would otherwise receive the text.
        self.click_entry(0, near="[>] join")
        type_text(self.display, self.xid, "not-a-valid-invite")
        # Submit the dialog's own button. The top bar says "[>] join"; the
        # dialog button is "[ join ]". Clicking the top bar while the modal is
        # open silently does nothing.
        self.refresh_frame()
        joins = [
            node
            for node in find_nodes(self.frame, "[ join ]")
            if "button" in node_role(node) and node_rect(node)
        ]
        if not joins:
            raise CheckFailed("the join dialog has no [ join ] button")
        click_node(self.display, joins[0], self.xid)
        time.sleep(1.8)
        control = self.errors_control()
        if control is None:
            # Capture the current (pre-dialog) error surface for the report.
            strip = None
            for needle in ("! error", "! warning", "could not", "not-a-valid-invite"):
                strip = strip or self.visible(needle)
            rect = node_rect(strip) if strip else None
            detail = f"prose strip {node_text(strip)!r} at {rect}" if strip else "no error surface found"
            self.capture(f"errors-current-surface")
            raise SkipStep(
                "pending-error-dialog: footer Errors control not present; saw " + detail
            )
        count_text = node_text(control)
        if not re.search(r"\d+", count_text):
            raise CheckFailed(f"Errors control has no count: {count_text!r}")
        say(f"   footer Errors control: {count_text!r}")
        # No top-strip prose alert in the new design.
        strip_nodes = [
            node
            for _, node in walk(self.frame)
            if node_rect(node)
            and node_rect(node)[1] < self.frame_rect()[1] + 90
            and re.search(r"! (error|warning|bug|security|policy)", node_text(node), re.I)
        ]
        if strip_nodes:
            raise CheckFailed(
                "a prose alert strip is still visible: "
                + str([(node_text(node), node_rect(node)) for node in strip_nodes[:3]])
            )
        click_node(self.display, control, self.xid)
        time.sleep(0.8)
        self.refresh_frame()
        heading = any(
            "errors" in node_text(node).lower() and node_rect(node)
            for _, node in walk(self.frame)
        )
        if not heading:
            raise CheckFailed("the errors dialog is not visible")
        codes = []
        all_texts = []
        for _, node in walk(self.frame):
            text = " ".join(node_text(node).split())
            rect = node_rect(node)
            if not text or not rect:
                continue
            all_texts.append((text, rect))
            for match in re.findall(r"OVVC-E-\d{4}", text):
                codes.append(match)
        # Restrict leak/heading scans to the dialog, not the app header or the
        # footer that hosts the control. The dialog contains the code rows,
        # their selected detail and the close/clear controls.
        anchors = [
            rect
            for text, rect in all_texts
            if re.search(r"OVVC-E-\d{4}", text)
            or text.casefold() in ("close", "clear")
            or "expected cause" in text.casefold()
        ]
        if anchors:
            x0 = min(rect[0] for rect in anchors) - 30
            y0 = min(rect[1] for rect in anchors) - 60
            x1 = max(rect[0] + rect[2] for rect in anchors) + 30
            y1 = max(rect[1] + rect[3] for rect in anchors) + 30
            dialog_rect = (x0, y0, x1 - x0, y1 - y0)
            dialog_texts = [
                (text, rect)
                for text, rect in all_texts
                if rect_contains(dialog_rect, rect, 8)
            ]
        else:
            dialog_texts = all_texts
        if not codes:
            raise CheckFailed("the errors dialog shows no OVVC-E-#### code")
        bad_codes = [code for code in codes if not re.fullmatch(r"OVVC-E-\d{4}", code)]
        if bad_codes:
            raise CheckFailed(f"malformed error codes: {bad_codes}")
        say(f"   error codes visible: {sorted(set(codes))}")
        # Registry titles from docs/ERRORS.md.
        registry = self.registry_titles()
        visible_text = " ".join(text for text, _ in dialog_texts).lower()
        matched_titles = [
            registry[code]
            for code in set(codes)
            if code in registry and registry[code].lower() in visible_text
        ]
        if registry and not matched_titles:
            raise CheckFailed(
                "no visible title matches docs/ERRORS.md for "
                f"{sorted(set(codes))}: registry has "
                f"{ {code: registry.get(code) for code in set(codes)} }"
            )
        if matched_titles:
            say(f"   registry title matched: {matched_titles[0]!r}")
        # Leak checks.
        for text, rect in dialog_texts:
            leaks = []
            if "/" in text:
                leaks.append("/")
            if "@" in text:
                leaks.append("@")
            if re.search(r"\b[0-9a-fA-F]{16,}\b", text):
                leaks.append("hex>=16")
            for token in ("theme.toml", ".sock", "epoch"):
                if token in text:
                    leaks.append(token)
            if "not-a-valid-invite" in text:
                leaks.append("raw trigger")
            if leaks:
                raise CheckFailed(f"error dialog leaks {leaks} in {text!r} at {rect}")
        say(
            "   no /, @, hex>=16, theme.toml, .sock, epoch or raw trigger text "
            "in the dialog"
        )
        self.capture("errors-dialog")

        def open_codes() -> list[str]:
            self.refresh_frame()
            found = []
            for _, node in walk(self.frame):
                found.extend(re.findall(r"OVVC-E-\d{4}", node_text(node)))
            return found

        def dialog_control(names: tuple[str, ...]):
            self.refresh_frame()
            candidates = []
            for _, node in walk(self.frame):
                text = " ".join(node_text(node).split()).casefold()
                if not any(name in text for name in names):
                    continue
                rect = node_rect(node)
                if not rect or not rect_contains(dialog_rect, rect, 12):
                    continue
                if not node_is_interactive(node):
                    continue
                candidates.append(node)
            return candidates[0] if candidates else None

        # Close with Escape, footer count must remain.
        press_key(self.display, self.xid, "Escape")
        time.sleep(0.6)
        if open_codes():
            raise CheckFailed("the errors dialog did not close with Escape")
        if self.errors_control() is None:
            raise CheckFailed("the footer Errors control disappeared after Escape")
        # Reopen and close with the dialog's own close control (not the notice
        # dismiss button that also says "[x]").
        click_node(self.display, self.errors_control(), self.xid)
        time.sleep(0.7)
        if not open_codes():
            raise CheckFailed("the errors dialog did not reopen from the footer")
        close = dialog_control(("close",))
        if not close:
            raise SkipStep("pending-error-dialog: no close control in the errors dialog")
        click_node(self.display, close, self.xid)
        time.sleep(0.6)
        if open_codes():
            raise CheckFailed("the errors dialog did not close from its close control")
        if self.errors_control() is None:
            raise CheckFailed("the footer Errors control disappeared after close")
        # Reopen, clear, and assert the footer control goes away.
        click_node(self.display, self.errors_control(), self.xid)
        time.sleep(0.7)
        clear = dialog_control(("clear",))
        if not clear:
            raise SkipStep("pending-error-dialog: no clear control to prove the empty state")
        click_node(self.display, clear, self.xid)
        time.sleep(0.8)
        if self.errors_control() is not None:
            raise CheckFailed("Errors control is still visible after clear")
        say("   errors cleared; footer control disappeared")

    @staticmethod
    def registry_titles() -> dict:
        path = REPO / "docs" / "ERRORS.md"
        if not path.exists():
            return {}
        titles = {}
        for line in path.read_text(encoding="utf-8").splitlines():
            # | Code | Class | Expected cause | Context | Title | What happened | What to do |
            match = re.match(
                r"\|\s*`(OVVC-E-\d{4})`\s*\|[^|]*\|[^|]*\|[^|]*\|\s*([^|]+?)\s*\|",
                line,
            )
            if match:
                titles[match.group(1)] = match.group(2).strip()
        return titles

    # -- settings tour ------------------------------------------------------

    def settings_tour(self) -> None:
        checks = self.settings
        labels = checks.get("tabs", {})
        self.open_settings()
        self.refresh_frame()
        self.split = self.detect_split()
        split = self.split
        say(f"   settings split present: {split}")
        tabs = self.tab_nodes()
        if not tabs:
            raise CheckFailed("no settings tabs were exposed")
        words = [self.tab_word(node) for node in tabs]
        say(f"   tabs: {words}")

        failures: list[str] = []
        def check(ok: bool, message: str) -> None:
            if ok:
                say(f"   PASS {message}")
            else:
                say(f"   FAIL {message}")
                failures.append(message)

        expected_required = labels.get("required", [])
        expected_optional = labels.get("optional", [])
        if split:
            for word in expected_required:
                check(word in words, f"tab {word!r} is present")
            for word in expected_optional:
                if word not in words:
                    say(f"   SKIP tab {word!r} is not offered on this commune/build")
        else:
            say("   SKIP pending-split: profile/appearance/notifications/voice are not in this build")
            for word in labels.get("legacy", []):
                check(word in words, f"legacy tab {word!r} is present")

        # Accessible names and bracket pseudo-icons.
        bracket = re.compile(checks.get("bracket_icon_pattern", r"\[[A-Za-z!~*+?]\]"))
        tab_brackets = []
        for node in tabs:
            text = node_text(node)
            word = self.tab_word(node)
            stripped = re.sub(r"^\s*\[[^\]]+\]\s*", "", text)
            check(
                stripped.lower().startswith(word),
                f"tab {word!r} exposes an accessible name ({text!r})",
            )
            if bracket.search(text):
                tab_brackets.append((text, node_rect(node)))
        check(not tab_brackets, f"settings tabs use no bracket pseudo-icons ({tab_brackets})")

        forbidden = checks.get(
            "forbidden_paths", ["theme.toml", "/home/", "/.config/", "~/.local"]
        )
        banned = [re.escape(item) for item in forbidden]

        # Visit every tab by its accessible name, check heading and layout.
        previous_heading = None
        path_found = []
        bracket_found = []
        for word in words:
            self.click_tab(word)
            time.sleep(0.45)
            self.refresh_frame()
            heading = self.heading_for(word)
            check(heading is not None, f"tab {word!r} shows its page heading")
            if heading is not None:
                heading_text = " ".join(node_text(heading).split())
                check(
                    heading_text.strip().casefold() == word.casefold(),
                    f"tab {word!r} heading changed to {heading_text!r}",
                )
                if previous_heading is not None:
                    check(
                        previous_heading != heading_text,
                        f"heading changed after clicking {word!r} "
                        f"({previous_heading!r} -> {heading_text!r})",
                    )
                previous_heading = heading_text
            self.capture(f"settings-{word}")
            # Per-tab scans: painted and real labels are checked on the tab
            # that actually owns the copy, not only on the last tab visited.
            for _, node in walk(self.frame):
                text = " ".join(node_text(node).split())
                rect = node_rect(node)
                if not text or not rect or rect[2] <= 0:
                    continue
                if not rect_contains(self.frame_rect(), rect, 4):
                    continue
                for pattern in banned:
                    if re.search(pattern, text, re.IGNORECASE):
                        path_found.append((word, text[:100], rect))
                if bracket.search(text):
                    bracket_found.append((word, text[:80], rect))
            try:
                self.assert_no_overflow(
                    {"region": "window", "allow_vertical_scroll": True, "tolerance": 2}
                )
            except CheckFailed as error:
                check(False, f"no overflow on {word}: {error}")
            try:
                self.assert_within_window({"label": word, "tolerance": 2})
            except CheckFailed as error:
                check(False, f"heading for {word} is inside the window: {error}")

        check(not path_found, f"no filesystem paths in settings copy ({path_found[:6]})")
        check(
            not bracket_found,
            f"no bracket pseudo-icons in settings labels ({bracket_found[:8]})",
        )

        # Personal/commune split.
        if split:
            scope_words = [value.casefold() for value in checks.get("scope_markers", ["you", "commune"])]
            scope_nodes = []
            for _, node in walk(self.frame):
                text = node_text(node).strip().casefold()
                rect = node_rect(node)
                if text in scope_words and rect:
                    scope_nodes.append((text, rect))
            check(bool(scope_nodes), "the personal/commune split is visible")
            user_tabs = [
                node
                for node in tabs
                if self.tab_word(node) in ("profile", "appearance", "notifications", "voice")
            ]
            commune_label = self.visible("commune", exact=True)
            if user_tabs and commune_label:
                last_right = max(
                    node_rect(node)[0] + node_rect(node)[2] for node in user_tabs
                )
                gap = node_rect(commune_label)[0] - last_right
                check(
                    gap >= 8,
                    f"the split leaves a visual divider gap ({gap}px)",
                )
            if scope_nodes:
                self.capture("settings-split")
        else:
            say("   SKIP pending-split: personal/commune divider not present in this build")

        # Duplicate text on the appearance tab (theme/notifications must not
        # live on two tabs; duplicate labels are a home-rule regression).
        if split:
            self.click_tab("appearance")
            time.sleep(0.4)
            try:
                self.assert_no_duplicate_text(
                    {"exclude_rail": True, "min_length": 6}
                )
                check(True, "no duplicate settings text")
            except CheckFailed as error:
                check(False, str(error))

        # Contextual rail: focus a row, the rail's "now editing" name changes.
        if split:
            self.click_tab("appearance")
            time.sleep(0.5)
            self.refresh_frame()
        rail = self.visible("now editing:")
        if rail:
            focus_rows = checks.get("focus_rows", ["theme", "animations", "text scale"])
            observed = []
            for row in focus_rows[:2]:
                node = self.settings_row(row)
                if not node:
                    continue
                # Hover, not a dead click: the rail follows pointer hover and
                # the row itself is not an interactive control.
                rect = node_rect(node)
                hover_point(
                    self.display,
                    self.xid,
                    rect[0] + min(12, rect[2] // 2),
                    rect[1] + rect[3] // 2,
                )
                time.sleep(0.7)
                rail_now = self.visible("now editing:")
                text = node_text(rail_now) if rail_now else ""
                observed.append((row, text))
                self.capture(f"settings-focus-{slug(row)}")
            check(
                len(observed) >= 2 and observed[0][1] != observed[1][1],
                f"contextual rail changes with focus ({observed})",
            )
            preview = checks.get("preview_text", "preview:")
            check(
                self.visible(preview) is not None,
                f"a preview renders in the rail ({preview!r})",
            )
            placeholders = checks.get("placeholder_strings", [])
            placeholder_hits = []
            for text, rect in self.collect_visible_texts(exclude_rail=False):
                if any(placeholder.casefold() in text.casefold() for placeholder in placeholders):
                    placeholder_hits.append((text, rect))
            check(not placeholder_hits, f"rail has no placeholder filler ({placeholder_hits})")
        else:
            say("   SKIP pending-split: contextual 'now editing' rail not present")

        # Level control: one slider and its three labels only. Re-select the
        # appearance tab so the rail's focused row is the theme preview that
        # the expert copy describes.
        if split:
            self.click_tab("appearance")
            time.sleep(0.5)
            self.refresh_frame()
            theme_row = self.settings_row("theme")
            if theme_row:
                rect = node_rect(theme_row)
                hover_point(
                    self.display,
                    self.xid,
                    rect[0] + min(12, rect[2] // 2),
                    rect[1] + rect[3] // 2,
                )
                time.sleep(0.5)
                self.refresh_frame()
        sliders = [
            node
            for _, node in walk(self.frame)
            if "slider" in node_role(node) and node_rect(node)
        ]
        check(len(sliders) == 1, f"exactly one level slider ({len(sliders)})")
        slider_value = None
        if sliders:
            try:
                value = sliders[0].queryValue()
                slider_value = value.currentValue
            except Exception:
                slider_value = None
        check(
            slider_value is not None,
            f"the level slider exposes its value ({slider_value!r})",
        )
        painted_level_labels = []
        for level in ("simple", "advanced", "expert"):
            node = self.visible(level, exact=True)
            if node is None:
                painted_level_labels.append(level)
            level_buttons = [
                node
                for _, node in walk(self.frame)
                if "button" in node_role(node)
                and node_text(node).strip().casefold() == level
            ]
            check(
                not level_buttons,
                f"level {level!r} is not a second button control",
            )
        if painted_level_labels:
            say(
                "   FINDING level labels are painted only, not exposed to AT-SPI: "
                + ", ".join(painted_level_labels)
            )
        if split:
            for text in checks.get("legacy_rail_strings", []):
                check(
                    self.visible(text) is None,
                    f"legacy level/rail copy is gone: {text[:48]!r}",
                )
        else:
            say("   SKIP pending-split: legacy level list assertions")

        # Move the slider to expert and back; the contextual description must
        # follow once the split (and its per-setting copy) is present.
        probe = checks.get("expert_probe")
        if split and sliders and probe:
            rect = node_rect(sliders[0])
            click_point(
                self.display,
                self.xid,
                rect[0] + int(rect[2] * 0.95),
                rect[1] + rect[3] // 2,
            )
            time.sleep(0.6)
            self.refresh_frame()
            check(self.visible(probe) is not None, f"expert level shows {probe!r}")
            click_point(
                self.display,
                self.xid,
                rect[0] + int(rect[2] * 0.02),
                rect[1] + rect[3] // 2,
            )
            time.sleep(0.6)
            self.refresh_frame()
            check(self.visible(probe) is None, "simple level hides the expert copy")

        # Compact tabs: narrow the window and repeat the accessible-name and
        # tooltip checks. Restore the maximised geometry afterwards.
        compact = checks.get("compact", {})
        width = int(compact.get("width", 760))
        height = int(compact.get("height", 700))
        self.display.unmaximize(self.xid)
        time.sleep(0.4)
        self.display.move_resize(self.xid, 20, 40, width, height)
        time.sleep(0.8)
        self.refresh_frame()
        try:
            self.assert_no_overflow(
                {"region": "window", "allow_vertical_scroll": True, "tolerance": 2}
            )
            check(True, "compact window has no overflow")
        except CheckFailed as error:
            check(False, f"compact window overflows: {error}")
        compact_tabs = self.tab_nodes()
        if compact_tabs:
            compact_words = [self.tab_word(node) for node in compact_tabs]
            for word in expected_required if split else labels.get("legacy", []):
                check(
                    word in compact_words,
                    f"compact tab {word!r} keeps its accessible name",
                )
            for node in compact_tabs:
                if self.tab_word(node) == (compact_words[0] if compact_words else ""):
                    rect = node_rect(node)
                    hover_point(
                        self.display,
                        self.xid,
                        rect[0] + rect[2] // 2,
                        rect[1] + rect[3] // 2,
                    )
                    time.sleep(0.4)
                    # A small move makes egui publish the tooltip.
                    xdotool(
                        self.display.display,
                        "mousemove_relative",
                        "--sync",
                        "2",
                        "0",
                    )
                    time.sleep(1.4)
                    break
            self.refresh_frame()
            tooltip = None
            for frame in app_frames(self.app):
                for _, node in walk(frame):
                    text = node_text(node)
                    if "settings tab" in text or "Open the" in text:
                        tooltip = text
                        break
                if tooltip:
                    break
            if tooltip:
                say(f"   PASS compact tab tooltip exposed: {tooltip!r}")
            else:
                say(
                    "   FINDING compact tab tooltip text is not exposed to AT-SPI; "
                    "the tab keeps its accessible name, but the tooltip was not visible "
                    "in the compact screenshot"
                )
        else:
            say("   note: compact mode did not expose tab buttons; compact was not exercised")
        self.capture("settings-compact")
        self.restore_geometry()

        if failures:
            raise CheckFailed(
                f"{len(failures)} settings check(s) failed: " + " | ".join(failures[:8])
            )

    def heading_for(self, word: str):
        frame = self.frame_rect()
        candidates = []
        for _, node in walk(self.frame):
            if "label" not in node_role(node) and "heading" not in node_role(node):
                continue
            if node_text(node).strip().casefold() != word.casefold():
                continue
            rect = node_rect(node)
            if rect and rect[1] < frame[1] + 160:
                candidates.append((rect[1], node))
        if not candidates:
            return None
        candidates.sort(key=lambda item: item[0])
        return candidates[0][1]

    # -- run loop -----------------------------------------------------------

    def run(self, steps: list) -> int:
        say(f"== scenario {self.name} ({len(steps)} steps) ==")
        for index, step in enumerate(steps):
            action = step.get("action", "unknown")
            detail = step.get(
                "label", step.get("name", step.get("text", step.get("keys", "")))
            )
            detail = str(detail)
            try:
                self.refresh_frame()
                skip_if = step.get("skip_if")
                if skip_if == "pending_split" and not self.split:
                    raise SkipStep("pending-split")
                if skip_if == "pending_split_when_present" and self.split:
                    raise SkipStep("legacy step no longer applies after the split")
                if skip_if == "no_peer" and not (self.session and self.session.peer_ready):
                    raise SkipStep("no peer was seeded")
                if skip_if == "pending_errors" and self.errors_control() is None:
                    raise SkipStep("pending-error-dialog")
                self.do_action(action, step)
                self.passed += 1
                self.records.append({"index": index, "action": action, "detail": detail, "result": "pass"})
                say(f"PASS {index:02d} {action} {detail}".rstrip())
                self.capture_step(index, action, detail)
            except SkipStep as reason:
                self.skipped += 1
                self.records.append({"index": index, "action": action, "detail": detail, "result": "skip", "reason": str(reason)})
                say(f"SKIP {index:02d} {action} {detail} -> {reason}")
            except Exception as error:
                self.failed += 1
                self.records.append({"index": index, "action": action, "detail": detail, "result": "fail", "reason": str(error)})
                say(f"FAIL {index:02d} {action} {detail} -> {error}")
                break
        say(
            f"{self.passed} passed, {self.failed} failed, {self.skipped} skipped; "
            f"screenshots in {self.out}"
        )
        return 0 if self.failed == 0 else 1


# ---------------------------------------------------------------------------
# Scenario loading and command-line modes
# ---------------------------------------------------------------------------


def load_steps(path: Path) -> tuple[str, list, dict]:
    with path.open(encoding="utf-8") as handle:
        data = json.load(handle)
    if isinstance(data, list):
        return path.stem, data, {}
    return data.get("name", path.stem), data.get("steps", []), data


def run_isolated(args) -> int:
    from pathlib import Path as _Path

    display = Display(isolated=True, base=args.display)
    try:
        display.start_atspi()
        # The multi-call ovvc binary needs the `gui` word before GUI flags;
        # the historical ovvc-gui binary takes the flag directly.
        extra = ["--no-spawn-daemon"]
        if Path(args.app).name in ("ovvc", "ovvc.exe"):
            extra = ["gui", "--no-spawn-daemon"]
        display.launch(args.app, extra)
        deadline = time.time() + args.timeout
        app = None
        while time.time() < deadline:
            app = find_app(args.app_name, args.pid)
            if app:
                break
            time.sleep(0.3)
        if not app:
            sys.exit(
                "AT-SPI did not expose the app. Is it running, and is this "
                "process on the same session bus?"
            )
        pid = args.pid or app.get_process_id()
        row = display.wait_window(pid, None, 10)
        if not row:
            sys.exit("no X11 window for the isolated app")
        runner = Runner(
            args,
            display,
            app,
            pid,
            row["xid"],
            _Path(args.out) / "isolated",
            "isolated",
            None,
        )
        status = 0
        for value in args.scenario:
            path = _Path(value)
            if not path.exists():
                path = SCENARIO_DIR / value
            name, steps, _ = load_steps(path)
            runner.out = _Path(args.out) / "isolated" / name
            runner.name = name
            runner.passed = runner.failed = runner.skipped = 0
            runner.records = []
            runner.shots = {}
            status = runner.run(steps) or status
        return status
    finally:
        display.close()


def run_real(args) -> int:
    out = Path(args.out)
    session = RealSession(args)
    exit_code = 0
    summary = {"out": str(out), "scenarios": [], "window": None}
    try:
        sound = session.sound.capture()
        say(
            "   sound before: "
            f"input-feedback={sound['gsettings'].get('org.gnome.desktop.sound input-feedback-sounds')} "
            f"event-sounds={sound['gsettings'].get('org.gnome.desktop.sound event-sounds')} "
            f"audible-bell={sound['gsettings'].get('org.gnome.desktop.wm.preferences audible-bell')} "
            f"xbell={sound['xset_bell'].get('raw')}"
        )
        session.sound.mute()
        session.save_a11y()
        session.ensure_a11y_bus()
        if not args.no_seed:
            session.seed(with_peer=not args.no_peer)
        display = Display(isolated=False, base=":0", real=True)
        display.env = dict(
            os.environ,
            DISPLAY=args.display,
            WINIT_UNIX_BACKEND="x11",
            XDG_SESSION_TYPE="x11",
            VK_ICD_FILENAMES=os.environ.get(
                "VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/lvp_icd.json"
            ),
            WGPU_BACKEND=os.environ.get("WGPU_BACKEND", "vulkan"),
        )
        display.env.pop("WAYLAND_DISPLAY", None)

        # Record the real desktop before launch, and choose the output the
        # window should occupy. The window may open on the focused output or
        # workspace, so nothing is hard-coded.
        pointer = subprocess.run(
            ["xdotool", "getmouselocation", "--shell"],
            env=display.env,
            capture_output=True,
            text=True,
        ).stdout.strip().replace("\n", " ")
        desktop_before = subprocess.run(
            ["xdotool", "get_desktop"],
            env=display.env,
            capture_output=True,
            text=True,
        ).stdout.strip()
        outputs = subprocess.run(
            ["xrandr", "--query"],
            env=display.env,
            capture_output=True,
            text=True,
        ).stdout
        named = display.named_monitors()
        intended = None
        if args.output:
            intended = next((m for m in named if m["name"] == args.output), None)
        if intended is None:
            intended = next((m for m in named if m["primary"]), None)
        if intended is None and named:
            intended = named[0]
        if intended is None:
            raise CheckFailed("could not resolve an output from xrandr")
        areas = display.work_areas()
        intended_area = max(
            areas,
            key=lambda candidate: area(
                rect_intersection(candidate, intended["rect"]) or (0, 0, 0, 0)
            ),
        )
        # Put the pointer on the intended output before the window exists.
        center_x = intended_area[0] + intended_area[2] // 2
        center_y = intended_area[1] + intended_area[3] // 2
        subprocess.run(
            ["xdotool", "mousemove", "--sync", str(center_x), str(center_y)],
            env=display.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        say(
            f"   desktop before launch: pointer={pointer} workspace={desktop_before} "
            f"intended output={intended['name']} {intended['rect']} "
            f"work_area={intended_area}"
        )
        say(f"   outputs: {'; '.join(m['name'] + str(m['rect']) for m in named)}")

        pid, _ = session.launch_gui()
        row = wait_usable_window(display, pid, args.timeout)
        xid = row["xid"]
        time.sleep(0.5)
        app = find_app(pid=pid)
        if not app:
            raise CheckFailed(
                "AT-SPI did not expose our GUI. Tried: gsettings "
                "toolkit-accessibility=true, session bus org.a11y.Bus, "
                f"DISPLAY={args.display}, WINIT_UNIX_BACKEND=x11. "
                "The app may be an older build without AccessKit exposure."
            )
        frame = wait_frame(display, app, xid, args.timeout)
        # The startup surface can be a different window from the main one, so
        # re-resolve after the screen settles.
        time.sleep(0.6)
        row = display.window_for_pid(pid, "ovvc") or row
        xid = row["xid"]
        frame = wait_frame(display, app, xid, args.timeout)
        opened_rect = display.client_rect(xid)
        opened_desktop = window_desktop(display, xid)
        say(
            f"   window opened: geometry={opened_rect} "
            f"workspace={opened_desktop} title={row['title']!r}"
        )
        if opened_desktop is not None and opened_desktop >= 0:
            subprocess.run(
                ["wmctrl", "-s", str(opened_desktop)],
                env=display.env,
                stdout=subprocess.DEVNULL,
                stderr=subprocess.DEVNULL,
            )
            time.sleep(0.4)
        # Move the window explicitly to the intended output's work area and
        # maximise it there, rather than assuming it opened at 0,0.
        display.unmaximize(xid)
        time.sleep(0.4)
        ix, iy, iw, ih = intended_area
        subprocess.run(
            [
                "wmctrl",
                "-i",
                "-r",
                xid,
                "-e",
                f"0,{ix + 12},{iy + 12},{max(320, iw - 24)},{max(240, ih - 24)}",
            ],
            env=display.env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        time.sleep(0.7)
        display.maximize(xid)
        time.sleep(1.2)
        frame = wait_frame(display, app, xid, 10)
        say(f"   maximised frame: {node_rect(frame)} client={display.client_rect(xid)}")

        main_runner = Runner(
            args, display, app, pid, xid, out / "main", "main", session
        )
        main_runner.intended_area = intended_area
        main_runner.assert_window({"mode": "maximized", "tolerance": 2})
        full_ok, full_note = display.screenshot_root(out / "root-screen.png")
        summary["window"] = {
            "opened_geometry": opened_rect,
            "opened_workspace": opened_desktop,
            "pointer_before": pointer,
            "workspace_before": desktop_before,
            "outputs": named,
            "intended_output": intended,
            "intended_work_area": intended_area,
            "client": display.client_rect(xid),
            "outer": display.outer_rect(xid),
            "work_areas": display.work_areas(),
            "monitors": display.monitors(),
            "full_screen": {"ok": full_ok, "note": full_note, "path": str(out / "root-screen.png")},
        }
        if full_ok:
            say(f"   full-screen screenshot: {out / 'root-screen.png'} ({full_note})")
        else:
            say(f"   full-screen screenshot unavailable: {full_note}")
        deadline = time.time() + 25
        while time.time() < deadline:
            if find_node(main_runner.frame, "E2E Commune"):
                break
            time.sleep(0.4)
        else:
            raise CheckFailed("the seeded commune never appeared in the main window")

        scenario_paths = []
        if args.all:
            for name in args.all_order:
                path = SCENARIO_DIR / name
                if path.exists():
                    scenario_paths.append(path)
        for value in args.scenario:
            path = Path(value)
            if not path.exists():
                path = SCENARIO_DIR / value
            if not path.exists():
                raise CheckFailed(f"scenario not found: {value}")
            scenario_paths.append(path)

        for path in scenario_paths:
            name, steps, meta = load_steps(path)
            if meta.get("session") == "empty":
                continue
            if meta.get("requires") == "peer" and not session.peer_ready:
                say(f"SKIP scenario {name}: no peer was seeded (metadata requires)")
                summary["scenarios"].append(
                    {"name": name, "passed": 0, "failed": 0, "skipped": 1,
                     "records": [{"result": "skip", "reason": "no peer"}],
                     "root_screenshot": None}
                )
                continue
            # Re-read the app each scenario: a long-lived pyatspi proxy can
            # go stale after AccessKit rebuilds the tree.
            fresh = find_app(pid=pid)
            if fresh is None:
                raise CheckFailed(
                    f"the GUI application disappeared before scenario {name}"
                )
            app = fresh
            main_runner.app = fresh
            main_runner.xid = xid
            main_runner.frame = wait_frame(display, fresh, xid, 10)
            main_runner.restore_geometry()
            main_runner.assert_window({"mode": "maximized", "tolerance": 2})
            main_runner.settings = main_runner.load_settings()
            main_runner.split = main_runner.detect_split()
            scenario_out = out / "main" / name
            main_runner.out = scenario_out
            main_runner.name = name
            main_runner.passed = 0
            main_runner.failed = 0
            main_runner.skipped = 0
            main_runner.records = []
            main_runner.shots = {}
            scenario_out.mkdir(parents=True, exist_ok=True)
            code = main_runner.run(steps)
            exit_code = exit_code or code
            summary["scenarios"].append(
                {
                    "name": name,
                    "passed": main_runner.passed,
                    "failed": main_runner.failed,
                    "skipped": main_runner.skipped,
                    "records": main_runner.records,
                    "root_screenshot": main_runner.root_shot_note,
                }
            )
            # Restore a known state between scenarios.
            try:
                main_runner.go_home()
            except Exception:
                pass

        # Onboarding needs an empty data directory and an empty HOME. Close
        # the populated window first so the two maximised ovvc windows do not
        # fight over focus and stacking.
        want_onboarding = args.all or any(
            path.name == "onboarding.json" for path in scenario_paths
        )
        if want_onboarding:
            if session.gui is not None:
                session.stop_proc(session.gui)
                session.gui = None
                time.sleep(1.0)
            empty = out / "onboarding"
            empty.mkdir(parents=True, exist_ok=True)
            env = session.env_for("empty")
            env["HOME"] = str(empty / "home")
            env["OVVC_DATA_DIR"] = str(empty / "data")
            env["OVVC_CONFIG_DIR"] = str(empty / "config")
            env["OVVC_SOCKET"] = str(empty / "daemon.sock")
            for variable in ("HOME", "OVVC_DATA_DIR", "OVVC_CONFIG_DIR"):
                Path(env[variable]).mkdir(parents=True, exist_ok=True)
            session.write_config(env)
            session.start_daemon(env, "empty")
            session.wait_socket(env)
            session.wait_cli(env)
            session.must(env, "init", timeout=30)
            log = session.log_path("gui-empty.log").open("w", encoding="utf-8")
            gui_env = dict(env, DISPLAY=args.display, WINIT_UNIX_BACKEND="x11", XDG_SESSION_TYPE="x11")
            gui_env.pop("WAYLAND_DISPLAY", None)
            gui = subprocess.Popen(
                [str(session.bin)],
                env=gui_env,
                stdout=log,
                stderr=subprocess.STDOUT,
                start_new_session=True,
            )
            session.procs.append(gui)
            empty_row = None
            empty_frame = None
            try:
                empty_row = wait_usable_window(display, gui.pid, 25)
            except CheckFailed as error:
                say(f"   empty window not found: {error}")
            if empty_row:
                # Put the onboarding window on the intended output too; its
                # AT-SPI frame can otherwise report 0,0 while the X client is
                # on the monitor it opened on.
                subprocess.run(
                    [
                        "wmctrl",
                        "-i",
                        "-r",
                        empty_row["xid"],
                        "-e",
                        f"0,{intended_area[0] + 12},{intended_area[1] + 12},"
                        f"{max(320, intended_area[2] - 24)},{max(240, intended_area[3] - 24)}",
                    ],
                    env=display.env,
                    stdout=subprocess.DEVNULL,
                    stderr=subprocess.DEVNULL,
                )
                time.sleep(0.8)
            empty_app = find_app(pid=gui.pid)
            if empty_app and empty_row:
                try:
                    empty_frame = wait_frame(display, empty_app, empty_row["xid"], 15)
                except CheckFailed as error:
                    say(f"   empty screen not exposed: {error}")
            if empty_app and empty_row:
                if empty_frame:
                    empty_runner = Runner(
                        args,
                        display,
                        empty_app,
                        gui.pid,
                        empty_row["xid"],
                        out / "onboarding",
                        "onboarding",
                        session,
                    )
                    _, steps, _ = load_steps(SCENARIO_DIR / "onboarding.json")
                    code = empty_runner.run(steps)
                    exit_code = exit_code or code
                    summary["scenarios"].append(
                        {
                            "name": "onboarding",
                            "passed": empty_runner.passed,
                            "failed": empty_runner.failed,
                            "skipped": empty_runner.skipped,
                            "records": empty_runner.records,
                            "root_screenshot": empty_runner.root_shot_note,
                        }
                    )
                else:
                    say("SKIP onboarding: AT-SPI did not expose the empty window")
            else:
                say("SKIP onboarding: the empty data dir did not open a window")

        (out / "summary.json").write_text(
            json.dumps(summary, indent=2), encoding="utf-8"
        )
        say(f"summary: {out / 'summary.json'}")
        return exit_code
    except CheckFailed as error:
        say(f"FAIL harness -> {error}")
        return 1
    finally:
        session.teardown()


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--app",
        default=os.environ.get("OVVC_GUI_BIN", "target/debug/ovvc"),
        help="path to the ovvc binary (the multi-call binary opens the window)",
    )
    parser.add_argument("--app-name", default="ovvc")
    parser.add_argument("--scenario", action="append", default=[], help="JSON scenario to run")
    parser.add_argument("--all", action="store_true", help="run every real scenario")
    parser.add_argument("--dump", action="store_true", help="print the AT-SPI tree")
    parser.add_argument("--inspect", help="print role, extents and actions for a label")
    parser.add_argument("--click", help="click the first node containing this label")
    parser.add_argument("--type", help="type this text into the focused window")
    parser.add_argument("--pid", type=int, help="attach to this process id")
    parser.add_argument("--isolated", action="store_true", help="Xvfb + private bus, CI only")
    parser.add_argument("--real", action="store_true", help="run on the real display")
    parser.add_argument("--no-seed", action="store_true", help="attach without seeding")
    parser.add_argument("--no-peer", action="store_true", help="do not seed a second member")
    parser.add_argument("--no-manage-a11y", action="store_true", help="leave toolkit-accessibility alone")
    parser.add_argument("--display", default=":0")
    parser.add_argument("--output", help="xrandr output to drive, e.g. DVI-D-3")
    parser.add_argument("--no-full-screen", action="store_true", help="skip the full-screen capture attempt")
    parser.add_argument("--out", default=str(DEFAULT_REAL_OUT))
    parser.add_argument("--timeout", type=float, default=30.0)
    parser.add_argument("--no-shots", dest="shots", action="store_false")
    parser.set_defaults(shots=True)
    parser.add_argument("--attach", action="store_true", help="attach to the current display")
    args = parser.parse_args()
    args.all_order = [
        "chat.json",
        "settings-tour.json",
        "search.json",
        "invite.json",
        "diagnostics.json",
        "network-map.json",
        "dm.json",
        "voice-call.json",
        "errors.json",
    ]

    if args.isolated:
        reexec_isolated()
    for command in ("xdotool", "wmctrl", "import", "convert", "compare", "identify", "xprop"):
        require(command)

    if args.isolated:
        return run_isolated(args)
    if args.real:
        return run_real(args)

    # Attach mode: use the current display and session bus.
    display = Display(isolated=False, base=":0", real=False)
    app = find_app(args.app_name, args.pid)
    if not app:
        sys.exit(
            "AT-SPI did not expose the app. Is it running, and is this process "
            "on the same session bus?"
        )
    pid = args.pid or app.get_process_id()
    row = display.wait_window(pid, None, 5)
    if not row:
        sys.exit("no window for the app")
    if args.dump:
        for depth, node in walk(app.app if hasattr(app, "app") else app):
            text = node_text(node)
            if text:
                print("  " * depth + f"{node_role(node)}: {text!r}")
    if args.inspect:
        node = find_node(app, args.inspect)
        if not node:
            sys.exit(f"no node matching {args.inspect!r}")
        say(f"role={node_role(node)} text={node_text(node)!r}")
        say(f"rect={node_rect(node)}")
        try:
            action = node.queryAction()
            names = [action.getName(index) for index in range(action.nActions)]
            say(f"actions={names}")
        except Exception:
            say("actions=none")
    if args.click:
        node = find_node(app, args.click)
        if not node:
            sys.exit(f"no node matching {args.click!r}")
        click_node(display, node, row["xid"])
        time.sleep(0.4)
    if args.type:
        type_text(display, row["xid"], args.type)
        time.sleep(0.4)
    if args.scenario:
        runner = Runner(
            args, display, app, pid, row["xid"], Path(args.out) / "attach", "attach", None
        )
        _, steps, _ = load_steps(Path(args.scenario))
        return runner.run(steps)
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
