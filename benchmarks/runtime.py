"""Run one isolated release server per workload. Requires Python 3.9+, macOS/Linux."""
import argparse
import concurrent.futures
import ctypes
import http.client
import http.server
import json
import os
import socket
import statistics
import subprocess
import sys
import tempfile
import threading
import time

HOST = "127.0.0.1"


def cpu_ms(pid):
    """Cumulative user + kernel CPU of the server, excluding client/fixture."""
    if sys.platform == "darwin":
        # rusage_info_v0 begins with a 16-byte UUID, then two Mach times.
        class Usage(ctypes.Structure):
            _fields_ = [("uuid", ctypes.c_ubyte * 16), ("user", ctypes.c_uint64),
                        ("system", ctypes.c_uint64), ("rest", ctypes.c_uint64 * 32)]
        info = Usage()
        scale = (ctypes.c_uint32 * 2)()
        lib = ctypes.CDLL("/usr/lib/libproc.dylib")
        if lib.proc_pid_rusage(pid, 0, ctypes.byref(info)) or lib.mach_timebase_info(scale):
            raise RuntimeError("Unable to read Mach CPU counters")
        return (info.user + info.system) * scale[0] / scale[1] / 1e6
    with open(f"/proc/{pid}/stat") as stat:
        fields = stat.read().rsplit(")", 1)[1].split()
    return (int(fields[11]) + int(fields[12])) * 1000 / os.sysconf("SC_CLK_TCK")


class Probe(http.server.BaseHTTPRequestHandler):
    def do_HEAD(self):
        with self.server.lock:
            self.server.count += 1
        self.send_response(503 if self.server.down and self.path.endswith("/0") else 200)
        self.end_headers()

    def log_message(self, *args):
        pass


class Fixture(http.server.ThreadingHTTPServer):
    request_queue_size = 128
    count = 0
    down = False
    lock = threading.Lock()


def run(binary, mode, args):
    with Fixture((HOST, 0), Probe) as fixture, tempfile.TemporaryDirectory() as tmp:
        threading.Thread(target=fixture.serve_forever, daemon=True).start()
        sites = [dict(id=f"s{i}", name=f"Service {i}", category="Test", tags=["local"],
                      url=f"http://{HOST}:{fixture.server_port}/{i}", disabled=False,
                      monitor_interval_secs=11) for i in range(args.sites)]
        path = os.path.join(tmp, "config.json5")
        with open(path, "w") as file:
            json.dump(dict(site_name="Benchmark", clock="None", sites=sites), file)
        with socket.socket() as sock:
            sock.bind((HOST, 0))
            port = sock.getsockname()[1]
        pages, sockets = [], []
        if mode == "browser":
            from playwright.sync_api import sync_playwright
            driver = sync_playwright().start()
            browser = driver.chromium.launch()
            for _ in range(args.clients):
                page = browser.new_page()
                page.route("https://**/*", lambda route: route.abort())
                page.on("pageerror", lambda error: print(error, file=sys.stderr))
                page.on("websocket", lambda ws: sockets.append(ws))
                pages.append(page)
        start = time.monotonic()
        server = subprocess.Popen([binary, str(port), path], stdout=subprocess.DEVNULL,
                                  env=dict(PATH=os.environ["PATH"], RUST_LOG="warn", FRONTEND_DIST_DIR="target/bench-dist"))
        pool = concurrent.futures.ThreadPoolExecutor(args.clients)
        samples, sizes, streams = [], [], []

        def request():
            conn = http.client.HTTPConnection(HOST, port, timeout=5)
            before = time.perf_counter()
            conn.request("GET", "/")
            response = conn.getresponse()
            body = response.read()
            elapsed = time.perf_counter() - before
            conn.close()
            if response.status != 200 or b"Service 0" not in body:
                raise RuntimeError("Invalid dashboard")
            return elapsed * 1000, len(body)

        def receive():
            conn = http.client.HTTPConnection(HOST, port, timeout=30)
            conn.request("GET", "/uptime")
            response = conn.getresponse()
            if response.status != 200:
                raise RuntimeError("SSE unavailable")
            events = 0
            try:
                for line in response:
                    if line.startswith(b"event: delta"):
                        events += 1
            except (http.client.IncompleteRead, ConnectionResetError):
                pass
            finally:
                conn.close()
            return events

        try:
            while fixture.count < args.sites:
                if time.monotonic() - start > 5:
                    raise RuntimeError("Initial monitoring round failed")
                time.sleep(.02)
            time.sleep(.15)
            if pages:
                for page in pages:
                    page.goto(f"http://{HOST}:{port}/", wait_until="domcontentloaded")
                    page.locator('[data-site-id="s0"] .history-bar.up').first.wait_for(timeout=3000)
            if time.monotonic() - start > 10:
                raise RuntimeError("Setup missed second probe round")
            fixture.down = True
            if mode == "render":
                for _ in range(args.requests):
                    elapsed, size = request()
                    samples.append(elapsed)
                    sizes.append(size)
            elif mode == "sse":
                list(pool.map(lambda _: request(), range(args.clients)))
                streams = [pool.submit(receive) for _ in range(args.clients)]
            if mode != "render":
                time.sleep(max(0, start + 4 - time.monotonic()))
                steady_start = time.monotonic()
                initial_cpu = cpu_ms(server.pid)
            rss = []
            deadline = start + args.seconds
            while True:
                rss.append(int(subprocess.check_output(
                    ["ps", "-o", "rss=", "-p", str(server.pid)])) / 1024)
                if mode == "render" or time.monotonic() >= deadline:
                    break
                time.sleep(.25)
            for page in pages:
                page.locator('[data-site-id="s0"][data-status="down"] .history-bar.down').first.wait_for(timeout=2000)
            duration = time.monotonic() - start
            live_cpu = cpu_ms(server.pid)
        finally:
            server.kill()
            _, _, usage = os.wait4(server.pid, 0)
            server.returncode = -9
            pool.shutdown()
            fixture.shutdown()
            if pages:
                browser.close()
                driver.stop()
        cpu = (usage.ru_utime + usage.ru_stime) * 1000
        result = dict(binary=binary, mode=mode, wall_s=round(duration, 3),
                      cpu_ms=round(cpu, 2), rss_mib=round(statistics.median(rss), 2),
                      probes=fixture.count)
        if pages:
            result.update(tabs=len(pages), websockets=len(sockets))
        if samples:
            result.update(p95_ms=round(statistics.quantiles(samples, n=100)[94], 3),
                          mean_bytes=round(statistics.mean(sizes)))
        else:
            if fixture.count < 2 * args.sites:
                raise RuntimeError("Missing second probe round")
            steady_ms = live_cpu - initial_cpu
            steady_wall = start + duration - steady_start
            result.update(core_pct=round(cpu / duration / 10, 3),
                          steady_ms=round(steady_ms, 2),
                          steady_core_pct=round(steady_ms / steady_wall / 10, 3))
            if abs(live_cpu - cpu) > max(5, cpu * .15):
                raise RuntimeError(f"CPU counters differ {live_cpu} vs {cpu}")
        if streams:
            result["min_deltas"] = min(f.result() for f in streams)
            if not result["min_deltas"]:
                raise RuntimeError("No updates delivered")
        print(json.dumps(result), flush=True)


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("binaries", nargs="+")
    parser.add_argument("--sites", type=int, default=24)
    parser.add_argument("--clients", type=int, default=10)
    parser.add_argument("--requests", type=int, default=2000)
    parser.add_argument("--seconds", type=int, default=14)
    parser.add_argument("--rounds", type=int, default=3)
    parser.add_argument("--modes", nargs="+", default=["browser", "idle", "render"],
                        choices=["render", "idle", "sse", "browser"])
    options = parser.parse_args()
    if min(options.rounds, options.clients, options.sites) < 1 or options.requests < 2:
        parser.error("Need at least one round, client and site and at least two requests")
    if options.seconds < 14:
        parser.error("Use at least 14 seconds for two probe rounds")
    for index in range(options.rounds):
        for workload in options.modes:
            for executable in options.binaries[::(-1 if index % 2 else 1)]:
                run(executable, workload, options)
