# SPDX-License-Identifier: MIT
"""Small X11 client for testing the server in the actual Windows package."""

import struct


def receive(stream, size):
    data = bytearray()
    while len(data) < size:
        block = stream.recv(size - len(data))
        if not block:
            raise RuntimeError("Unexpected end of X11 response")
        data.extend(block)
    return data


def word(data, offset):
    return struct.unpack_from("<I", data, offset)[0]


class XClient:
    def __init__(self, stream, setup):
        self.stream = stream
        self.resource = word(setup, 4)
        self.first_keycode, self.last_keycode = setup[26:28]
        vendor_length = struct.unpack_from("<H", setup, 16)[0]
        screen = 32 + ((vendor_length + 3) & ~3) + setup[21] * 8
        self.root = word(setup, screen)
        self.visual = word(setup, screen + 32)
        self.depth = setup[screen + 38]

    def send(self, opcode, minor, body=b""):
        padded = body + bytes(-len(body) % 4)
        self.stream.sendall(struct.pack("<BBH", opcode, minor, 1 + len(padded) // 4) + padded)

    def query(self, opcode, minor, body=b""):
        self.send(opcode, minor, body)
        while True:
            header = receive(self.stream, 32)
            if header[0] == 0:
                raise RuntimeError(f"X error {header[1]} on opcode {header[10]}.{header[8]}")
            if header[0] == 1:
                size = word(header, 4) * 4
                if size > 4 * 1024 * 1024:
                    raise RuntimeError("Oversized X11 reply")
                return header + receive(self.stream, size)

    def extension(self, name):
        reply = self.query(98, 0, struct.pack("<HH", len(name), 0) + name)
        return reply[9] if reply[8] else None

    def keysyms(self):
        count = self.last_keycode - self.first_keycode + 1
        reply = self.query(101, 0, struct.pack("<BBxx", self.first_keycode, count))
        return set(struct.unpack(f"<{count * reply[1]}I", reply[32:]))

    def list_fonts(self, name):
        pattern = name.encode("ascii")
        reply = self.query(49, 0, struct.pack("<HH", 64, len(pattern)) + pattern)
        names = []
        pos = 32
        for _ in range(struct.unpack_from("<H", reply, 8)[0]):
            size = reply[pos]
            names.append(bytes(reply[pos + 1:pos + 1 + size]).decode("ascii"))
            pos += 1 + size
        return names

    def font_width(self, name):
        encoded = name.encode("ascii")
        font = self.resource + 1
        self.send(45, 0, struct.pack("<IHH", font, len(encoded), 0) + encoded)
        reply = self.query(47, 0, struct.pack("<I", font))
        self.send(46, 0, struct.pack("<I", font))
        return struct.unpack_from("<h", reply, 28)[0]

    def draw_glx(self):
        glx = self.extension(b"GLX")
        if glx is None:
            raise RuntimeError("GLX unavailable to the trusted client")
        version = self.query(glx, 7, struct.pack("<II", 1, 4))
        print(f"GLX {word(version, 8)}.{word(version, 12)}")
        configs = self.query(glx, 14, struct.pack("<I", 0))
        count, props = struct.unpack_from("<II", configs, 8)
        visuals = [struct.unpack_from(f"<{props}I", configs, 32 + i * props * 4)
                   for i in range(count)]
        visual = next((v[0] for v in visuals if v[2] and v[0] == self.visual), None)
        if visual is None:
            raise RuntimeError("No RGBA GLX visual for the default screen visual")
        colormap, window, context = (self.resource + i for i in (2, 3, 4))
        self.send(78, 0, struct.pack("<III", colormap, self.root, visual))
        # The small off-screen drawable belongs only to this test client.
        self.send(1, self.depth, struct.pack("<IIhhHHHHIIIII", window, self.root, -100, -100,
                                           8, 8, 0, 1, visual, 0x2200 | 8, 0, 1, colormap))
        self.send(8, 0, struct.pack("<I", window))
        self.send(glx, 3, struct.pack("<IIIII", context, visual, 0, 0, 0))
        current = self.query(glx, 5, struct.pack("<III", window, context, 0))
        tag = word(current, 8)
        if not tag:
            raise RuntimeError("GLX context was not made current")
        for label, token in (("vendor", 0x1f00), ("renderer", 0x1f01), ("OpenGL", 0x1f02)):
            reply = self.query(glx, 129, struct.pack("<II", tag, token))
            print(label, reply[32:].rstrip(b"\0").decode("ascii", errors="replace")[:120])
        for rgb in [(255, 0, 0), (0, 255, 0)]:
            # glClearColor, glClear(GL_COLOR_BUFFER_BIT), glReadPixels(GL_RGBA).
            clear = struct.pack("<HHffffHHI", 20, 130, *(c / 255 for c in rgb), 1, 8, 127, 0x4000)
            self.send(glx, 1, struct.pack("<I", tag) + clear)
            pixel = self.query(glx, 111, struct.pack("<IIIIIIII", tag, 0, 0, 1, 1, 0x1908, 0x1401, 0))
            if tuple(pixel[32:35]) != rgb:
                raise RuntimeError(f"GLX readback mismatch: {tuple(pixel[32:35])}")
        self.query(glx, 5, struct.pack("<III", 0, 0, tag))
        self.send(glx, 4, struct.pack("<I", context))
        self.send(4, 0, struct.pack("<I", window))
        self.send(79, 0, struct.pack("<I", colormap))
        print("Verified GLX draw and readback")
