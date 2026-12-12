"""Run a portal binary on a private bus with no capture services.

Optionally supply an isolated test compositor's absolute Wayland socket path
to also exercise capture attachment and PipeWire loss/recovery.
"""
import argparse
import os
from pathlib import Path
import subprocess
import sys
import tempfile
import time

NAME = "org.freedesktop.impl.portal.desktop.knave"
TARGET = ["--session", "--dest", NAME, "--object-path", "/org/freedesktop/portal/desktop"]


def bus(*args):
    return subprocess.check_output(["gdbus", *args], text=True, timeout=3)


def owner():
    return bus("call", "--session", "--dest", "org.freedesktop.DBus",
               "--object-path", "/org/freedesktop/DBus",
               "--method", "org.freedesktop.DBus.GetNameOwner", NAME)


def verify(expected_owner, capture, stage):
    deadline = time.monotonic() + 18
    while True:
        assert owner() == expected_owner, "D-Bus owner changed"
        xml = bus("introspect", *TARGET, "--xml")
        for name in ("Settings", "Email", "GlobalShortcuts", "Background"):
            assert f'interface name="org.freedesktop.impl.portal.{name}"' in xml, name
        value = bus("call", *TARGET, "--method", "org.freedesktop.impl.portal.Settings.Read",
                    "org.freedesktop.appearance", "color-scheme")
        assert "uint32" in value, value
        if all((f'interface name="org.freedesktop.impl.portal.{name}"' in xml) == capture
               for name in ("ScreenCast", "Screenshot")):
            print(f"PASS  {stage}", flush=True)
            return
        if time.monotonic() >= deadline:
            raise RuntimeError(f"capture availability did not reach {capture} during {stage}")
        time.sleep(0.25)


def stop(process):
    if process.poll() is None:
        process.terminate()
        try:
            process.wait(timeout=5)
        except subprocess.TimeoutExpired:
            process.kill()
            process.wait()
            raise


def exercise(args):
    portal = subprocess.Popen([args.binary])
    try:
        subprocess.run(["gdbus", "wait", "--session", "--timeout", "5", NAME], check=True)
        initial = owner()
        verify(initial, False, "early D-Bus activation")
        if args.wayland:
            (Path(os.environ["XDG_RUNTIME_DIR"]) / "test-wayland").symlink_to(args.wayland)
            time.sleep(1)
            verify(initial, False, "Wayland without PipeWire")
            for cycle in range(2):
                pw = subprocess.Popen(["pipewire"])
                try:
                    verify(initial, True, f"capture attached, cycle {cycle + 1}")
                finally:
                    stop(pw)
                verify(initial, False, "PipeWire stopped")
    finally:
        stop(portal)
    assert portal.returncode == 0, portal.returncode


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binary", type=Path)
    parser.add_argument("--wayland", type=Path)
    parser.add_argument("--private-bus", action="store_true", help=argparse.SUPPRESS)
    args = parser.parse_args()
    if args.private_bus:
        exercise(args)
        return
    if args.wayland and not (args.wayland.is_absolute() and args.wayland.is_socket()):
        parser.error("expected absolute path to a test compositor socket")
    with tempfile.TemporaryDirectory() as runtime:
        env = dict(os.environ, XDG_RUNTIME_DIR=runtime, XDG_CONFIG_HOME=runtime,
                   XDG_DATA_HOME=runtime, PIPEWIRE_RUNTIME_DIR=runtime,
                   WAYLAND_DISPLAY="test-wayland", KNAVE_SOCKET=f"{runtime}/desktop.sock")
        for key in ("WAYLAND_SOCKET", "PIPEWIRE_REMOTE", "KNAVE_CONFIG", "XDP_KNAVE_ENABLED"):
            env.pop(key, None)
        subprocess.run(["dbus-run-session", "--", sys.executable, __file__,
                        "--private-bus", *sys.argv[1:]], env=env, check=True)


if __name__ == "__main__":
    main()
