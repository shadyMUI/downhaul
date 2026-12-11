"""Save screenshots of the Downhaul window in the light and the dark theme.

Starts the app with a DevTools port, adds two downloads (one slow, one quick),
clicks the theme buttons and writes PNG files to the temp folder.

Usage: python scripts/screenshot-ui.py [--out DIR]
"""

import argparse
import base64
import json
import os
import shutil
import subprocess
import sys
import tempfile
import threading
import time
import urllib.request
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from pathlib import Path

import websocket

APP = Path("src-tauri/target/debug/downhaul-app.exe")
PORT = 9222
HTTP_PORT = 8791
SLOW_BYTES = 60 * 1024 * 1024


class Handler(BaseHTTPRequestHandler):
    def do_GET(self):
        if self.path.endswith("big.bin"):
            size, delay = SLOW_BYTES, 0.05
        else:
            size, delay = 900_000, 0.0
        self.send_response(200)
        self.send_header("Content-Type", "application/octet-stream")
        self.send_header("Content-Length", str(size))
        self.end_headers()
        chunk = b"\0" * (256 * 1024)
        sent = 0
        try:
            while sent < size:
                self.wfile.write(chunk[: min(len(chunk), size - sent)])
                sent += len(chunk)
                if delay:
                    time.sleep(delay)
        except (BrokenPipeError, ConnectionResetError):
            pass

    def log_message(self, *args):
        pass


class Cdp:
    def __init__(self, url):
        self.ws = websocket.create_connection(url, timeout=30)
        self.last = 0

    def call(self, method, params=None):
        self.last += 1
        self.ws.send(json.dumps({"id": self.last, "method": method, "params": params or {}}))
        while True:
            message = json.loads(self.ws.recv())
            if message.get("id") == self.last:
                return message.get("result", {})

    def eval(self, expression):
        result = self.call(
            "Runtime.evaluate",
            {"expression": expression, "awaitPromise": True, "returnByValue": True},
        )
        if "exceptionDetails" in result:
            raise RuntimeError(result["exceptionDetails"].get("text"))
        return result.get("result", {}).get("value")

    def shot(self, path):
        data = self.call("Page.captureScreenshot", {"format": "png"})["data"]
        Path(path).write_bytes(base64.b64decode(data))
        print(f"saved {path}")


def wait_for_port(seconds=40):
    deadline = time.time() + seconds
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{PORT}/json/list", timeout=2) as answer:
                for target in json.load(answer):
                    if target.get("type") == "page":
                        return target["webSocketDebuggerUrl"]
        except Exception:
            pass
        time.sleep(0.3)
    raise SystemExit("the window did not open a DevTools port")


def main():
    parser = argparse.ArgumentParser()
    parser.add_argument("--out", default=os.path.join(tempfile.gettempdir(), "downhaul-shots"))
    out = Path(parser.parse_args().out)
    out.mkdir(parents=True, exist_ok=True)

    server = ThreadingHTTPServer(("127.0.0.1", HTTP_PORT), Handler)
    threading.Thread(target=server.serve_forever, daemon=True).start()

    env = dict(os.environ)
    env["WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"] = f"--remote-debugging-port={PORT}"
    app = subprocess.Popen([str(APP)], env=env)
    try:
        cdp = Cdp(wait_for_port())
        cdp.call("Page.enable")
        time.sleep(2)

        cdp.eval(
            "window.__TAURI__.core.invoke('list_downloads')"
            ".then(items => Promise.all(items.map(t => window.__TAURI__.core.invoke('delete_download', { id: t.id, deleteFile: true }))))"
            ".then(() => true)"
        )
        print("queue after cleanup:", cdp.eval("window.__TAURI__.core.invoke('list_downloads').then(l => l.length)"))
        for name in ["big.bin", "photo-set.zip"]:
            cdp.eval(
                "(() => { const i = document.getElementById('url');"
                f" i.value = 'http://127.0.0.1:{HTTP_PORT}/{name}';"
                " document.getElementById('add-form').dispatchEvent(new Event('submit', {cancelable: true}));"
                " return true })()"
            )
            time.sleep(2)

        time.sleep(3)
        cdp.eval("document.querySelector('[data-theme-choice=\"light\"]').click()")
        time.sleep(0.6)
        cdp.shot(out / "light.png")
        cdp.eval("document.querySelector('[data-theme-choice=\"dark\"]').click()")
        time.sleep(0.6)
        cdp.shot(out / "dark.png")
        print("theme stored:", cdp.eval("localStorage.getItem('downhaul.theme')"))
        print("background:", cdp.eval("getComputedStyle(document.body).backgroundColor"))

        # Leave no test task and no test file behind.
        cdp.eval(
            "window.__TAURI__.core.invoke('list_downloads')"
            ".then(items => Promise.all(items.map(t => window.__TAURI__.core.invoke('delete_download', { id: t.id, deleteFile: true }))))"
            ".then(() => true)"
        )
    finally:
        app.terminate()
        server.shutdown()
        time.sleep(0.5)


if __name__ == "__main__":
    main()
