# SPDX-License-Identifier: MIT
"""Verify a native VcXsrv package on a Windows runner of the target architecture."""

import argparse
import json
import os
from pathlib import Path
import secrets
import socket
import struct
import subprocess
import tempfile
import time
import zipfile
from x11_probe import XClient, receive

PROTOCOL = b"MIT-MAGIC-COOKIE-1"
MACHINES = {"x64": 0x8664, "arm64": 0xAA64}


def require(condition, message):
    if not condition:
        raise RuntimeError(message)


def connect(port, cookie):
    stream = socket.create_connection(("127.0.0.1", port), timeout=10)
    try:
        protocol = PROTOCOL if cookie else b""
        stream.sendall(struct.pack("<BBHHHHH", ord("l"), 0, 11, 0, len(protocol), len(cookie), 0)
                       + protocol + bytes(-len(protocol) % 4) + cookie)
        header = receive(stream, 8)
        if header[0] == 0:
            stream.close()
            return None
        require(header[0] == 1 and header[2:4] == b"\x0b\0", "Invalid X11 setup")
        setup = receive(stream, int.from_bytes(header[6:8], "little") * 4)
        return XClient(stream, setup)
    except Exception:
        stream.close()
        raise


def check_fonts(client, directory):
    widths = {"fixed": 6, "6x13": 6, "cursor": 17, "10x20": 10}
    for name, width in (("6x13", 6), ("7x13", 7), ("8x13", 8), ("9x15", 9)):
        widths.update({name: width, name + "bold": width, name + "B": width})
    rows = (directory / "fonts.dir").read_text("ascii").splitlines()
    require(int(rows[0]) == len(rows) - 1 == 16, "Incomplete font catalog")
    for row in rows[1:]:
        filename, xlfd = row.split()
        face = filename.split(".")[0].split("-")[0]
        widths[xlfd] = widths[face]
    for name, expected in widths.items():
        matches = client.list_fonts(name)
        require(name.lower() in [match.lower() for match in matches], f"Missing font: {name}")
        require(client.font_width(name) == expected, f"Incorrect character width: {name}")
    print("Verified built-ins, aliases and Latin-1/Unicode core fonts by name and width")


def check_server(executable, private, glx):
    # Display selection does not depend on the bootstrap cookie.
    for _ in range(8):
        display = 100 + secrets.randbelow(48000)
        port = 6000 + display
        with socket.socket() as probe:
            try:
                probe.bind(("127.0.0.1", port))
                break
            except OSError:
                continue
    else:
        raise RuntimeError("No available X11 display")
    # Exercise both EOF and newline translation in Windows text-mode file I/O.
    cookie = b"\x1a\r\n" + secrets.token_bytes(13)
    authority = private / "authority"
    with authority.open("xb") as output:
        output.write(b"\xff\xff")
        for field in (b"", str(display).encode(), PROTOCOL, cookie):
            output.write(struct.pack(">H", len(field)))
            output.write(field)

    # Deliberately omit -nolisten inet6 here. The patch itself must prevent
    # wildcard and IPv6 listeners even if a caller forgets the runtime flag.
    command = [str(executable), f":{display}", "-multiwindow", "-noreset", "-noclipboard",
               "-listen", "tcp", "-auth", str(authority), "-logfile", str(private / "server.log"),
               "-silent-dup-error"]
    env = dict(os.environ, HOME=str(private), XAUTHORITY=str(authority))
    env.pop("DISPLAY", None)
    child = subprocess.Popen(command, cwd=private, env=env, creationflags=subprocess.CREATE_NO_WINDOW,
                             stdin=subprocess.DEVNULL, stdout=subprocess.DEVNULL, stderr=subprocess.DEVNULL)
    try:
        deadline = time.monotonic() + 12
        while True:
            require(child.poll() is None and time.monotonic() < deadline, "X server did not start")
            try:
                trusted = connect(port, cookie)
                break
            except ConnectionRefusedError:
                time.sleep(0.1)
        require(trusted is not None, "X server rejected its bootstrap authorization")
        with trusted.stream:
            # Only inspect sockets belonging to this test child.
            table = subprocess.check_output(
                [str(Path(os.environ["SystemRoot"]) / "System32/netstat.exe"), "-ano"],
                creationflags=subprocess.CREATE_NO_WINDOW,
            ).decode("ascii", errors="replace")
            listeners = [row[1] for line in table.splitlines() if len(row := line.split()) == 5
                         and row[0] == "TCP" and row[4] == str(child.pid)
                         and row[2] in ("0.0.0.0:0", "[::]:0")]
            require(listeners == [f"127.0.0.1:{port}"], "Expected a single IPv4 loopback listener")
            require(connect(port, secrets.token_bytes(16)) is None, "Invalid authorization accepted")
            authority.unlink()
            require(connect(port, b"") is None, "Anonymous client accepted after bootstrap")
            opcode = trusted.extension(b"SECURITY")
            require(opcode is not None, "Missing X11 SECURITY")
            trusted.query(opcode, 0, struct.pack("<HH", 1, 0))
            result = trusted.query(opcode, 1, struct.pack("<HHI", len(PROTOCOL), 0, 3)
                                   + PROTOCOL + b"\0\0" + struct.pack("<II", 60, 1))
            require(result[12:14] == b"\x10\0" and len(result) == 48, "No untrusted authorization")
            restricted = result[32:]
            require(restricted != cookie, "Server reused the bootstrap authorization")
            client = connect(port, restricted)
            require(client is not None, "Generated authorization was rejected")
            with client.stream:
                require(client.extension(b"GLX") is None, "Unexpected GLX access for untrusted client")
            # Return, Escape, Space and BackSpace should survive layout changes.
            require({0xff0d, 0xff1b, 0x20, 0xff08} <= trusted.keysyms(), "Incomplete XKB keymap")
            check_fonts(trusted, executable.parent / "fonts/misc")
            if glx:
                trusted.draw_glx()
    finally:
        child.kill()
        child.wait(timeout=5)


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("arch", choices=MACHINES)
    parser.add_argument("package", type=Path)
    parser.add_argument("--glx", action="store_true")
    args = parser.parse_args()
    # Exercise argument boundaries in both the compiler and XKB data paths.
    with tempfile.TemporaryDirectory(prefix="X11 & XKB ") as temporary, zipfile.ZipFile(args.package) as archive:
        root = Path(temporary)
        manifest = json.loads(archive.read("plugin.json"))
        require(manifest["runtime"] == {"kind": "helper", "entry": "bin/vcxsrv.exe"},
                "Incorrect X11 helper entry")
        for name in archive.namelist():
            if name.lower().endswith((".exe", ".dll")):
                data = archive.read(name)
                offset = int.from_bytes(data[60:64], "little")
                require(data[:2] == b"MZ" and data[offset:offset + 4] == b"PE\0\0"
                        and int.from_bytes(data[offset + 4:offset + 6], "little") == MACHINES[args.arch],
                        f"Wrong CPU target for {name}")
        archive.extractall(root)
        private = root / "session"
        private.mkdir()
        check_server(root / manifest["runtime"]["entry"], private, args.glx)
    print("Verified native binaries, IPv4 loopback isolation, authentication, X11 SECURITY and XKB")


if __name__ == "__main__":
    main()
