"""Host-side bridge on COM2: the native app catalogue and AOS Update.

AOS has no network stack, so this bridge does the internet side. AOS Update
asks it for the latest release; the bridge downloads `updates/manifest.json`
and the files it lists from the AOS GitHub repository, checks their SHA-256,
and streams them to the guest in checksummed chunks.

Requests (one line each, answered as K <u16 length> <payload> <u16 sum>):
  L               Store catalogue
  G<NAME>         Store app binary
  V               release manifest: "<version>\\n<NAME.EXT> <size>\\n..."
  C<NAME.EXT>,<n> up to 32 KiB of a release file from byte offset n
"""

import hashlib
import json
import os
import re
import socket
import struct
import time
import urllib.request
from pathlib import Path

from apps import ais64_message_binary

PORT = 7799
CHUNK = 32768
UPDATE_SOURCE = os.environ.get(
    "AOS_UPDATE_SOURCE",
    "https://raw.githubusercontent.com/TerminalDev-1/AOS/main/updates/")
CATALOGUE = {
    "WELCOME": ("AOS welcome", ais64_message_binary(b"Welcome from the AOS Store!")),
}
FILE_NAME = re.compile(rb"[A-Z0-9_]{1,8}\.[A-Z0-9_]{1,3}")
REQUEST = re.compile(rb"L|V|G[A-Z0-9_]{1,8}|C[A-Z0-9_]{1,8}\.[A-Z0-9_]{1,3},[0-9]{1,8}")
PREFIX = re.compile(rb"[LV]|G[A-Z0-9_]{0,8}|C[A-Z0-9_.]{0,12}(,[0-9]{0,8})?")


class UpdateFeed:
    """The release published in the repository's updates/ folder."""

    def __init__(self, source=UPDATE_SOURCE):
        self.source = source
        self.manifest = None
        self.files = {}

    def _fetch(self, name):
        if re.match(r"https?://", self.source):
            url = self.source.rstrip("/") + "/" + name + f"?t={int(time.time())}"
            request = urllib.request.Request(url, headers={"User-Agent": "AOS-Update"})
            with urllib.request.urlopen(request, timeout=20) as response:
                return response.read()
        return (Path(self.source) / name).read_bytes()

    def load_manifest(self):
        manifest = json.loads(self._fetch("manifest.json"))
        version = str(manifest["version"])
        if not re.fullmatch(r"preview-\d{4,6}", version):
            raise ValueError("bad version in manifest")
        entries = {}
        for entry in manifest["files"]:
            name = str(entry["name"])
            if not FILE_NAME.fullmatch(name.encode()):
                raise ValueError(f"bad file name {name!r}")
            entries[name] = entry
        self.manifest = (version, entries)
        self.files.clear()
        return self.manifest

    def describe(self):
        version, entries = self.load_manifest()
        lines = [version] + [f"{name} {int(entry['size'])}" for name, entry in entries.items()]
        return ("\n".join(lines) + "\n").encode()

    def chunk(self, name, offset):
        if self.manifest is None:
            self.load_manifest()
        entry = self.manifest[1].get(name)
        if entry is None:
            raise KeyError(name)
        if name not in self.files:
            data = self._fetch(entry.get("path", name))
            if len(data) != int(entry["size"]) or \
               hashlib.sha256(data).hexdigest() != entry["sha256"]:
                raise ValueError(f"{name} does not match the manifest")
            self.files[name] = data
        return self.files[name][offset:offset + CHUNK]


def frame(payload):
    return b"K" + struct.pack("<H", len(payload)) + payload + \
        struct.pack("<H", sum(payload) & 0xffff)


def answer(request, feed=None):
    try:
        if request == b"L":
            payload = bytearray()
            for name, (description, binary) in CATALOGUE.items():
                payload += name.encode().ljust(9, b"\0")
                payload += struct.pack("<H", len(binary))
                payload += description.encode()[:30].ljust(31, b"\0")
            return frame(bytes(payload))
        if request.startswith(b"G"):
            item = CATALOGUE.get(request[1:].decode("ascii", "replace").upper())
            return frame(item[1]) if item else b"E"
        if feed is not None and request == b"V":
            return frame(feed.describe())
        if feed is not None and request.startswith(b"C"):
            name, offset = request[1:].decode("ascii").split(",")
            return frame(feed.chunk(name, int(offset)))
    except Exception as error:  # Network, manifest or integrity problem.
        print(f"[aos-bridge] {request[:24]!r} failed: {error}", flush=True)
    return b"E"


def serve(port=PORT, wait=30, feed=None):
    feed = feed or UpdateFeed()
    deadline = time.time() + wait
    while time.time() < deadline:
        try:
            connection = socket.create_connection(("127.0.0.1", port), 1)
            break
        except OSError:
            time.sleep(.1)
    else:
        return
    connection.settimeout(None)
    line = bytearray()
    with connection:
        while True:
            try:
                chunk = connection.recv(256)
            except OSError:
                return
            if not chunk:
                return
            for byte in chunk:
                if byte == 10:
                    if REQUEST.fullmatch(bytes(line)):
                        try:
                            connection.sendall(answer(bytes(line), feed))
                        except OSError:
                            return
                    line.clear()
                elif PREFIX.fullmatch(bytes(line + bytes([byte]))):
                    line.append(byte)
                elif byte in b"LGVC":
                    line[:] = bytes([byte])
                else:
                    line.clear()
