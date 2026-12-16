"""Process CPU samples from /proc. One core = 100%."""

import os
import time

CLK = os.sysconf(os.sysconf_names["SC_CLK_TCK"])


def _stat_fields(stat_text):
    end = stat_text.rfind(")")
    rest = stat_text[end + 2 :].split()
    # rest[0] is field 3 (state). utime is field 14 -> index 11. stime field 15 -> 12.
    return int(rest[11]), int(rest[12])


def proc_ticks(pid):
    with open(f"/proc/{pid}/stat", encoding="utf-8") as fh:
        utime, stime = _stat_fields(fh.read())
    return utime + stime


def _sched_ns(task_dir):
    with open(f"{task_dir}/schedstat", encoding="ascii") as fh:
        return int(fh.read().split()[0])


def proc_cpu_ns(pid):
    """Sum of per-thread on-CPU time, in nanoseconds."""
    base = f"/proc/{pid}/task"
    total = 0
    for tid in os.listdir(base):
        try:
            total += _sched_ns(f"{base}/{tid}")
        except (FileNotFoundError, ProcessLookupError, ValueError, IndexError):
            continue
    return total


def thread_cpu_ns(pid):
    """Return {tid: (comm, ns)} for live threads."""
    out = {}
    base = f"/proc/{pid}/task"
    try:
        tids = os.listdir(base)
    except FileNotFoundError:
        return out
    for tid in tids:
        try:
            with open(f"{base}/{tid}/comm", encoding="utf-8") as fh:
                comm = fh.read().strip()
            ns = _sched_ns(f"{base}/{tid}")
        except (FileNotFoundError, ProcessLookupError, ValueError, IndexError):
            continue
        out[int(tid)] = (comm, ns)
    return out


def rss_kib(pid):
    rss = None
    with open(f"/proc/{pid}/status", encoding="utf-8") as fh:
        for line in fh:
            if line.startswith("VmRSS:"):
                rss = int(line.split()[1])
                break
    return rss


class ProcSample:
    def __init__(self, pid):
        self.pid = pid
        self.t0 = time.perf_counter()
        self.ns0 = proc_cpu_ns(pid)
        self.threads0 = thread_cpu_ns(pid)

    def finish(self):
        elapsed = time.perf_counter() - self.t0
        ns1 = proc_cpu_ns(self.pid)
        threads1 = thread_cpu_ns(self.pid)
        cpu = (ns1 - self.ns0) / 1e9 / elapsed * 100.0
        hottest = ("", 0.0)
        for tid, (comm, ns) in threads1.items():
            prev = self.threads0.get(tid, (comm, ns))[1]
            pct = (ns - prev) / 1e9 / elapsed * 100.0
            if pct > hottest[1]:
                hottest = (comm, pct)
        return {
            "elapsed_sec": round(elapsed, 3),
            "cpu_pct_one_core": round(cpu, 3),
            "hottest_thread": hottest[0],
            "hottest_thread_cpu_pct": round(hottest[1], 3),
            "rss_kib": rss_kib(self.pid),
            "n_threads": len(threads1),
        }


def chrome_pids():
    """Every chrome process: {pid, type} from /proc cmdline."""
    found = []
    for name in os.listdir("/proc"):
        if not name.isdigit():
            continue
        path = f"/proc/{name}/cmdline"
        try:
            raw = open(path, "rb").read().replace(b"\x00", b" ")
        except OSError:
            continue
        cmd = raw.decode("utf-8", "replace")
        if "chrome" not in cmd and "chromium" not in cmd:
            continue
        kind = "browser"
        for flag in ("renderer", "gpu-process", "utility", "broker"):
            if f"--type={flag}" in cmd or f"--type={flag.replace('-process', '')}" in cmd:
                kind = flag
                break
        if "--type=gpu-process" in cmd:
            kind = "gpu"
        elif "--type=renderer" in cmd:
            kind = "renderer"
        elif "--type=" in cmd and kind == "browser":
            kind = "other"
        found.append({"pid": int(name), "type": kind})
    return found


class ChromeSample:
    def __init__(self):
        self.t0 = time.perf_counter()
        self.rows = []
        for row in chrome_pids():
            try:
                row["ns"] = proc_cpu_ns(row["pid"])
            except OSError:
                continue
            self.rows.append(row)

    def finish(self):
        elapsed = time.perf_counter() - self.t0
        by_type = {}
        for row in self.rows:
            try:
                ns = proc_cpu_ns(row["pid"])
            except OSError:
                continue
            pct = (ns - row["ns"]) / 1e9 / elapsed * 100.0
            by_type[row["type"]] = by_type.get(row["type"], 0.0) + pct
        return {
            "elapsed_sec": round(elapsed, 3),
            "cpu_pct_by_type": {k: round(v, 2) for k, v in sorted(by_type.items())},
            "renderer_cpu_pct": round(by_type.get("renderer", 0.0), 2),
            "gpu_cpu_pct": round(by_type.get("gpu", 0.0), 2),
        }
