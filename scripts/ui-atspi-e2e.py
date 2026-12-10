#!/usr/bin/env python3
"""Selenium-like driver for the ovvc egui window.

Selectors are accessible names (the same labels an AT-SPI client reads, which
egui publishes through AccessKit). Actions are real X11 pointer clicks sent by
`xdotool`, so the app receives the same pointer events a human mouse produces.
Checks are accessibility assertions plus PNG and pixel checks.

Audio is not used by these scenarios: the isolated app runs with
`--no-spawn-daemon`, so there is no call and no capture.

Isolated run (recommended; private D-Bus session + private Xvfb display):

    dbus-run-session -- python3 scripts/ui-atspi-e2e.py --isolated \
        --app /path/to/ovvc-gui \
        --scenario scripts/ui-e2e/load-details.json

Attach to a window already on your display:

    python3 scripts/ui-atspi-e2e.py --attach --dump

Manual poking:

    python3 scripts/ui-atspi-e2e.py --attach --click '[i] details'
    python3 scripts/ui-atspi-e2e.py --attach --type 'hello'

Requirements: python3-pyatspi, xdotool, ImageMagick (`import`, `convert`,
`compare`), and Xvfb for `--isolated`.
"""

from __future__ import annotations

import argparse
import json
import os
import re
import shutil
import subprocess
import sys
import tempfile
import time


def require(command: str) -> None:
    if not shutil.which(command):
        sys.exit(f"missing required command: {command}")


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
    def __init__(self, isolated: bool, base: str) -> None:
        self.procs: list[subprocess.Popen] = []
        self.owned: list[subprocess.Popen] = []
        self.display = os.environ.get("DISPLAY", ":0")
        if isolated:
            self.display = self._start_xvfb(base)
        self.env = dict(os.environ, DISPLAY=self.display)
        if isolated:
            # Keep the test window on Xvfb. winit prefers Wayland when
            # WAYLAND_DISPLAY is set, which would put the window on the real
            # desktop and make xdotool and screenshots target the wrong server.
            self.env.pop("WAYLAND_DISPLAY", None)
            self.env["WINIT_UNIX_BACKEND"] = "x11"
            self.env["XDG_SESSION_TYPE"] = "x11"
        self.env.setdefault(
            "VK_ICD_FILENAMES", "/usr/share/vulkan/icd.d/lvp_icd.json"
        )
        self.env.setdefault("WGPU_BACKEND", "vulkan")

    def _start_xvfb(self, base: str) -> str:
        number = int(base.lstrip(":") or 99)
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

    def launch(self, app: str, extra: list[str]) -> subprocess.Popen:
        self.tmp = tempfile.mkdtemp(prefix="ovvc-ui-e2e-")
        env = dict(
            self.env,
            OVVC_DATA_DIR=os.path.join(self.tmp, "data"),
            OVVC_SOCKET=os.path.join(self.tmp, "ovvc.sock"),
            OVVC_NET_ALLOW_LOCAL="1",
        )
        proc = subprocess.Popen(
            [app, *extra],
            env=env,
            stdout=subprocess.DEVNULL,
            stderr=subprocess.DEVNULL,
        )
        self.procs.append(proc)
        return proc

    def screenshot(self, path: str) -> None:
        found = subprocess.run(
            ["xdotool", "search", "--name", "ovvc"],
            env=self.env,
            capture_output=True,
            text=True,
        )
        ids = [line for line in found.stdout.split() if line.strip()]
        target = ids[0] if ids else "root"
        subprocess.run(
            ["import", "-window", target, path], env=self.env, check=True
        )

    def close(self) -> None:
        for proc in reversed(self.procs):
            proc.terminate()
        for proc in reversed(self.procs):
            try:
                proc.wait(timeout=3)
            except Exception:
                proc.kill()


def desktop_apps():
    import pyatspi

    desktop = pyatspi.Registry.getDesktop(0)
    return [desktop[i] for i in range(desktop.childCount)]


def walk(node, depth: int = 0, out=None, max_depth: int = 10):
    if out is None:
        out = []
    if depth > max_depth:
        return out
    out.append((depth, node))
    for index in range(node.childCount):
        walk(node.getChildAtIndex(index), depth + 1, out, max_depth)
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
    return " ".join(unique)


def find_app(name: str):
    for app in desktop_apps():
        if name.lower() in (app.name or "").lower():
            return app
    return None


def find_node(root, needle: str):
    needle = needle.lower()
    for _, node in walk(root):
        if needle in node_text(node).lower():
            return node
    return None


def node_rect(node):
    try:
        import pyatspi

        component = node.queryComponent()
        x, y, width, height = component.getExtents(pyatspi.DESKTOP_COORDS)
        return x, y, width, height
    except Exception:
        return None


def xdotool(display: str, *args: str) -> None:
    subprocess.run(
        ["xdotool", *args],
        env=dict(os.environ, DISPLAY=display),
        check=True,
        stdout=subprocess.DEVNULL,
    )


def click(node, display: str) -> None:
    rect = node_rect(node)
    if not rect:
        raise RuntimeError(f"no rectangle for {node_text(node)!r}")
    x, y, width, height = rect
    xdotool(
        display,
        "mousemove",
        "--sync",
        str(x + width // 2),
        str(y + height // 2),
        "click",
        "1",
    )


def focus_window(display: str) -> None:
    found = subprocess.run(
        ["xdotool", "search", "--name", "ovvc"],
        env=dict(os.environ, DISPLAY=display),
        capture_output=True,
        text=True,
    )
    ids = [line for line in found.stdout.split() if line.strip()]
    if ids:
        xdotool(display, "windowfocus", "--sync", ids[0])


def type_text(text: str, display: str) -> None:
    focus_window(display)
    subprocess.run(
        ["xdotool", "type", "--delay", "25", text],
        env=dict(os.environ, DISPLAY=display),
        check=True,
    )


def pixel(path: str, x: int, y: int) -> str | None:
    out = subprocess.run(
        ["convert", path, "-crop", f"1x1+{x}+{y}", "txt:-"],
        capture_output=True,
        text=True,
        check=True,
    ).stdout
    match = re.search(r"#([0-9A-Fa-f]{6})", out)
    return match.group(1).upper() if match else None


def changed_pixels(first: str, second: str) -> int:
    result = subprocess.run(
        ["compare", "-metric", "AE", first, second, "null:"],
        capture_output=True,
        text=True,
    )
    match = re.search(r"-?\d+(?:\.\d+)?", result.stderr)
    if not match:
        return -1
    return int(float(match.group()))


def image_size(path: str) -> str:
    return subprocess.run(
        ["identify", "-format", "%wx%h", path],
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
        abs(int(actual[i : i + 2], 16) - int(expected[i : i + 2], 16)) <= tolerance
        for i in (0, 2, 4)
    )


def run_scenario(args, app, display: Display) -> int:
    os.makedirs(args.out, exist_ok=True)
    with open(args.scenario, encoding="utf-8") as handle:
        steps = json.load(handle)
    shots: dict[str, str] = {}
    passed = 0
    for index, step in enumerate(steps):
        action = step.get("action")
        detail = step.get("label", step.get("name", step.get("text", "")))
        try:
            if action == "click":
                node = find_node(app, step["label"])
                assert node, f"not found: {step['label']!r}"
                click(node, display.display)
            elif action == "type":
                type_text(step["text"], display.display)
            elif action == "wait":
                time.sleep(float(step.get("seconds", 0.5)))
            elif action == "assert_visible":
                assert find_node(app, step["label"]), f"not visible: {step['label']!r}"
            elif action == "assert_absent":
                assert not find_node(app, step["label"]), f"still visible: {step['label']!r}"
            elif action == "screenshot":
                path = os.path.join(args.out, step["name"] + ".png")
                display.screenshot(path)
                shots[step["name"]] = path
            elif action == "assert_pixel":
                path = shots.get(step["image"]) or os.path.join(
                    args.out, step["image"] + ".png"
                )
                actual = pixel(path, int(step["x"]), int(step["y"]))
                tolerance = int(step.get("tolerance", 10))
                assert actual and pixel_matches(
                    actual, step["hex"], tolerance
                ), f"pixel {actual} != {step['hex']} +/- {tolerance}"
            elif action == "assert_changed":
                before = shots[step["from"]]
                after = shots[step["to"]]
                if image_size(before) != image_size(after):
                    amount = 10**9
                else:
                    amount = changed_pixels(before, after)
                assert amount >= int(step.get("min", 1)), f"only {amount} pixels changed"
            elif action == "assert_unchanged":
                before = shots[step["from"]]
                after = shots[step["to"]]
                assert image_size(before) == image_size(after), "the window size changed"
                amount = changed_pixels(before, after)
                assert 0 <= amount <= int(
                    step.get("max", 0)
                ), f"{amount} pixels changed, more than {step.get('max', 0)}"
            else:
                raise RuntimeError(f"unknown action {action!r}")
            passed += 1
            print(f"PASS {index:02d} {action} {detail}".rstrip())
        except Exception as error:
            print(f"FAIL {index:02d} {action} {detail} -> {error}")
            break
    print(f"{passed}/{len(steps)} steps passed; screenshots in {args.out}")
    return 0 if passed == len(steps) else 1


def main() -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--app",
        default=os.environ.get("OVVC_GUI_BIN", "target/debug/ovvc-gui"),
        help="path to the ovvc-gui binary",
    )
    parser.add_argument("--app-name", default="ovvc-gui")
    parser.add_argument("--scenario", help="JSON scenario to run")
    parser.add_argument("--dump", action="store_true", help="print the AT-SPI tree")
    parser.add_argument(
        "--inspect",
        help="print role, extents and actions for the first node containing this label",
    )
    parser.add_argument("--click", help="click the first node containing this label")
    parser.add_argument("--type", help="type this text into the focused window")
    parser.add_argument(
        "--isolated",
        action="store_true",
        help="start Xvfb + an isolated app with no daemon",
    )
    parser.add_argument("--display", default=":99")
    parser.add_argument("--out", default="target/ui-e2e")
    parser.add_argument("--timeout", type=float, default=20.0)
    args = parser.parse_args()

    if args.isolated:
        reexec_isolated()
    for command in ("xdotool", "import", "convert", "compare"):
        require(command)

    display = Display(args.isolated, args.display)
    try:
        if args.isolated:
            display.start_atspi()
            display.launch(args.app, ["--no-spawn-daemon"])

        deadline = time.time() + args.timeout
        app = None
        while time.time() < deadline:
            app = find_app(args.app_name)
            if app:
                break
            time.sleep(0.3)
        if not app:
            sys.exit(
                "AT-SPI did not expose the app. Is it running, and is this "
                "process on the same session bus?"
            )

        if args.dump:
            for depth, node in walk(app):
                text = node_text(node)
                if text:
                    print("  " * depth + f"{node.getRoleName()}: {text!r}")
        if args.inspect:
            node = find_node(app, args.inspect)
            if not node:
                sys.exit(f"no node matching {args.inspect!r}")
            print(f"role={node.getRoleName()} text={node_text(node)!r}")
            print(f"rect={node_rect(node)}")
            try:
                action = node.queryAction()
                names = [action.getName(i) for i in range(action.nActions)]
                print(f"actions={names}")
            except Exception:
                print("actions=none")
            for name, query in (
                ("text", node.queryText),
                ("value", node.queryValue),
                ("editable_text", node.queryEditableText),
            ):
                try:
                    query()
                    print(f"interface {name}=yes")
                except Exception:
                    pass
        if args.click:
            node = find_node(app, args.click)
            if not node:
                sys.exit(f"no node matching {args.click!r}")
            click(node, display.display)
            time.sleep(0.4)
        if args.type:
            type_text(args.type, display.display)
            time.sleep(0.4)
        if args.scenario:
            return run_scenario(args, app, display)
        return 0
    finally:
        display.close()


if __name__ == "__main__":
    raise SystemExit(main())
