"""Parse a loopback pcap and measure RTMP video-frame relay delay.

Client-to-server direction only. Handshake on that stream is C0+C1+C2
(3073 bytes); what follows is the RTMP chunk stream. A frame's arrival
time is the capture timestamp of the TCP segment that completed it.
"""

import socket
import struct
from collections import defaultdict


def read_pcap(path):
    with open(path, "rb") as fh:
        gh = fh.read(24)
        if len(gh) < 24:
            raise RuntimeError(f"short pcap {path}")
        magic = gh[:4]
        table = {
            b"\xd4\xc3\xb2\xa1": ("<", False),
            b"\xa1\xb2\xc3\xd4": (">", False),
            b"\x4d\x3c\xb2\xa1": ("<", True),
            b"\xa1\xb2\x3c\x4d": (">", True),
        }
        if magic not in table:
            raise RuntimeError(f"unknown pcap magic {magic!r}")
        endian, nano = table[magic]
        linktype = struct.unpack(endian + "I", gh[20:24])[0]
        while True:
            hdr = fh.read(16)
            if len(hdr) < 16:
                break
            ts_sec, ts_sub, incl, _orig = struct.unpack(endian + "IIII", hdr)
            data = fh.read(incl)
            if len(data) < incl:
                break
            scale = 1e9 if nano else 1e6
            yield linktype, ts_sec + ts_sub / scale, data


def ipv4_tcp(frame, linktype):
    if linktype == 1:
        if len(frame) < 14:
            return None
        if struct.unpack("!H", frame[12:14])[0] != 0x0800:
            return None
        ip = frame[14:]
    elif linktype == 0:
        ip = frame[4:]
    elif linktype == 113:
        if len(frame) < 16 or struct.unpack("!H", frame[14:16])[0] != 0x0800:
            return None
        ip = frame[16:]
    elif linktype == 276:
        if len(frame) < 20 or struct.unpack("!H", frame[0:2])[0] != 0x0800:
            return None
        ip = frame[20:]
    else:
        return None
    if len(ip) < 20 or ip[0] >> 4 != 4 or ip[9] != 6:
        return None
    ihl = (ip[0] & 0x0F) * 4
    src = socket.inet_ntoa(ip[12:16])
    dst = socket.inet_ntoa(ip[16:20])
    tcp = ip[ihl:]
    if len(tcp) < 20:
        return None
    sport, dport, seq = struct.unpack("!HHI", tcp[:8])
    off = ((tcp[12] >> 4) & 0x0F) * 4
    flags = tcp[13]
    return src, sport, dst, dport, seq, flags, tcp[off:]


class Flow:
    def __init__(self):
        self.have = False
        self.next = 0
        self.pending = {}

    def add(self, seq, payload, flags):
        if flags & 0x02:
            self.next = (seq + 1) & 0xFFFFFFFF
            self.have = True
        if not payload:
            return []
        if not self.have:
            self.next = seq
            self.have = True
        if seq != self.next:
            delta = (seq - self.next) & 0xFFFFFFFF
            if delta > 0x80000000:
                overlap = (self.next - seq) & 0xFFFFFFFF
                if overlap >= len(payload):
                    return []
                payload = payload[overlap:]
                seq = self.next
            else:
                self.pending[seq] = payload
                return self._drain()
        self.pending[seq] = payload
        return self._drain()

    def _drain(self):
        out = []
        while self.next in self.pending:
            payload = self.pending.pop(self.next)
            out.append(payload)
            self.next = (self.next + len(payload)) & 0xFFFFFFFF
        return out


class RtmpClient:
    """Parse the RTMP client byte stream (the direction that carries media)."""

    def __init__(self):
        self.buf = bytearray()
        self.hs = 3073
        self.chunk_size = 128
        self.prev = {}
        self.asm = {}
        self.chunk_sizes = []
        self.video = []
        self.audio = 0
        self.messages = 0

    def feed(self, payload, wall):
        self.buf.extend(payload)
        if self.hs:
            if len(self.buf) < self.hs:
                return
            del self.buf[: self.hs]
            self.hs = 0
        while self._chunk(wall):
            pass

    def _chunk(self, wall):
        buf = self.buf
        if not buf:
            return False
        b0 = buf[0]
        fmt = b0 >> 6
        csid = b0 & 0x3F
        hdr = 1
        if csid == 0:
            if len(buf) < 2:
                return False
            csid = buf[1] + 64
            hdr = 2
        elif csid == 1:
            if len(buf) < 3:
                return False
            csid = buf[2] * 256 + buf[1] + 64
            hdr = 3
        mh = (11, 7, 3, 0)[fmt]
        if len(buf) < hdr + mh:
            return False
        off = hdr
        prev = self.prev.get(csid)
        if fmt != 3 and prev is None and fmt != 0:
            return False
        if fmt == 3 and prev is None:
            return False
        ts_field = 0
        if fmt == 0:
            ts_field = int.from_bytes(buf[off : off + 3], "big")
            off += 3
            length = int.from_bytes(buf[off : off + 3], "big")
            off += 3
            typ = buf[off]
            off += 1
            off += 4
        elif fmt == 1:
            ts_field = int.from_bytes(buf[off : off + 3], "big")
            off += 3
            length = int.from_bytes(buf[off : off + 3], "big")
            off += 3
            typ = buf[off]
            off += 1
        elif fmt == 2:
            ts_field = int.from_bytes(buf[off : off + 3], "big")
            off += 3
            length = prev["length"]
            typ = prev["type"]
        else:
            ts_field = prev["delta"]
            length = prev["length"]
            typ = prev["type"]
        has_ext = fmt != 3 and ts_field == 0xFFFFFF
        ext = 0
        if has_ext:
            if len(buf) < off + 4:
                return False
            ext = int.from_bytes(buf[off : off + 4], "big")
            off += 4
        already = len(self.asm.get(csid, b""))
        if already > length:
            return False
        want = min(self.chunk_size, length - already)
        if len(buf) < off + want:
            return False
        piece = bytes(buf[off : off + want])
        del buf[: off + want]
        if fmt == 0:
            timestamp = ext if has_ext else ts_field
            delta = timestamp if prev is None else (timestamp - prev["timestamp"]) & 0xFFFFFFFF
        elif fmt in (1, 2):
            delta = ext if has_ext else ts_field
            timestamp = (prev["timestamp"] + delta) & 0xFFFFFFFF
        elif already:
            timestamp = prev["timestamp"]
            delta = prev["delta"]
        else:
            delta = prev["delta"]
            timestamp = (prev["timestamp"] + delta) & 0xFFFFFFFF
        self.prev[csid] = {
            "timestamp": timestamp,
            "length": length,
            "type": typ,
            "delta": delta,
        }
        asm = self.asm.setdefault(csid, bytearray())
        asm.extend(piece)
        if len(asm) < length:
            return True
        body = bytes(asm)
        del self.asm[csid]
        self.messages += 1
        if typ == 1 and len(body) >= 4:
            size = int.from_bytes(body[:4], "big")
            if 1 <= size <= 0xFFFFFF:
                self.chunk_size = size
                self.chunk_sizes.append(size)
        elif typ == 8:
            self.audio += 1
        elif typ == 9 and len(body) >= 2 and body[1] == 1 and (body[0] & 0x0F) == 7:
            self.video.append(
                {
                    "ts": timestamp,
                    "wall": wall,
                    "length": length,
                    "key": (body[0] >> 4) == 1,
                }
            )
        return True


def _percentile(values, pct):
    if not values:
        return None
    ordered = sorted(values)
    if len(ordered) == 1:
        return ordered[0]
    rank = (len(ordered) - 1) * pct
    lo = int(rank)
    hi = min(lo + 1, len(ordered) - 1)
    frac = rank - lo
    return ordered[lo] * (1 - frac) + ordered[hi] * frac


def measure(path, ingest_port, sink_ports, warmup_s=2.0, window_s=8.0):
    flows = defaultdict(Flow)
    parsers = {}
    link_seen = set()
    for linktype, wall, frame in read_pcap(path):
        link_seen.add(linktype)
        parsed = ipv4_tcp(frame, linktype)
        if not parsed:
            continue
        _src, _sport, _dst, dport, seq, flags, payload = parsed
        if dport != ingest_port and dport not in sink_ports:
            continue
        key = dport
        for piece in flows[key].add(seq, payload, flags):
            parser = parsers.setdefault(key, RtmpClient())
            parser.feed(piece, wall)
    ingest = parsers.get(ingest_port)
    sinks = {}
    for port in sink_ports:
        parser = parsers.get(port)
        if parser is None or ingest is None:
            sinks[port] = {"matched": 0, "error": "missing flow"}
            continue
        by_ts = defaultdict(list)
        for frame in ingest.video:
            by_ts[frame["ts"]].append(frame)
        used = defaultdict(int)
        delays = []
        unmatched = 0
        t0 = ingest.video[0]["wall"] if ingest.video else None
        for frame in parser.video:
            group = by_ts.get(frame["ts"]) or []
            idx = used[frame["ts"]]
            if idx >= len(group):
                unmatched += 1
                continue
            src = group[idx]
            used[frame["ts"]] += 1
            if t0 is None:
                continue
            if not (t0 + warmup_s <= src["wall"] <= t0 + warmup_s + window_s):
                continue
            delays.append((frame["wall"] - src["wall"]) * 1000.0)
        lengths = [f["length"] for f in ingest.video]
        sinks[port] = {
            "matched": len(delays),
            "unmatched_video": unmatched,
            "sink_video": len(parser.video),
            "ingest_video": len(ingest.video),
            "median_ms": _percentile(delays, 0.50),
            "p95_ms": _percentile(delays, 0.95),
            "min_ms": min(delays) if delays else None,
            "max_ms": max(delays) if delays else None,
            "delays_ms": delays,
        }
    ingest_info = None
    if ingest is not None:
        lengths = [f["length"] for f in ingest.video]
        ingest_info = {
            "video": len(ingest.video),
            "audio": ingest.audio,
            "messages": ingest.messages,
            "chunk_sizes": ingest.chunk_sizes,
            "video_bytes_median": _percentile(lengths, 0.50),
            "keys": sum(1 for f in ingest.video if f["key"]),
        }
    return {"linktypes": sorted(link_seen), "ingest": ingest_info, "sinks": sinks}
