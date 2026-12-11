"""End to end check of the Downhaul desktop window.

Starts a local file server and the Tauri app with the WebView2 DevTools port
open, then runs the same calls the buttons run and reads the DOM back.

Usage: python scripts/verify-desktop-ui.py
"""

import json
import os
import shutil
import subprocess
import sys
import tempfile
import time
import urllib.request
from pathlib import Path

import websocket

ROOT = Path(__file__).resolve().parent.parent
APP = ROOT / "src-tauri" / "target" / "debug" / "downhaul-app.exe"
HTTP_PORT = 8765
DEBUG_PORT = 9222


class Cdp:
    def __init__(self, url: str) -> None:
        self.ws = websocket.create_connection(url, timeout=30)
        self.next_id = 0

    def call(self, method: str, **params):
        self.next_id += 1
        self.ws.send(json.dumps({"id": self.next_id, "method": method, "params": params}))
        while True:
            message = json.loads(self.ws.recv())
            if message.get("id") == self.next_id:
                if "error" in message:
                    raise RuntimeError(message["error"])
                return message.get("result", {})

    def eval(self, expression: str):
        result = self.call(
            "Runtime.evaluate",
            expression=expression,
            awaitPromise=True,
            returnByValue=True,
        )
        if result.get("exceptionDetails"):
            raise RuntimeError(result["exceptionDetails"].get("text"))
        return result["result"].get("value")


def wait_target(deadline: float) -> str:
    while time.time() < deadline:
        try:
            with urllib.request.urlopen(f"http://127.0.0.1:{DEBUG_PORT}/json/list", timeout=2) as response:
                for target in json.load(response):
                    if target.get("type") == "page":
                        return target["webSocketDebuggerUrl"]
        except Exception:
            pass
        time.sleep(0.3)
    raise SystemExit("the window never opened its DevTools port")


def wait_until(cdp: Cdp, expression: str, label: str, seconds: float):
    deadline = time.time() + seconds
    while time.time() < deadline:
        value = cdp.eval(expression)
        if value:
            return value
        time.sleep(0.3)
    snapshot = cdp.eval(
        "JSON.stringify({"
        " rows: document.querySelectorAll('.item').length,"
        " ids: [...document.querySelectorAll('.item')].map(i => i.dataset.id),"
        " message: document.getElementById('message').textContent,"
        " summary: document.getElementById('summary').textContent,"
        " body: document.body.innerText.slice(0, 400)"
        "})"
    )
    raise SystemExit(f"timeout while waiting for {label}; page={snapshot}")


def main() -> int:
    if not APP.is_file():
        raise SystemExit(f"build the app first: {APP}")

    work = Path(tempfile.mkdtemp(prefix="downhaul-ui-"))
    payload = work / "payload.bin"
    payload.write_bytes(bytes(range(256)) * 8192)
    server = subprocess.Popen(
        [sys.executable, "-m", "http.server", str(HTTP_PORT), "--bind", "127.0.0.1"],
        cwd=work,
        stdout=subprocess.DEVNULL,
        stderr=subprocess.DEVNULL,
    )

    env = dict(os.environ)
    env["WEBVIEW2_ADDITIONAL_BROWSER_ARGUMENTS"] = f"--remote-debugging-port={DEBUG_PORT}"
    app = subprocess.Popen([str(APP)], env=env, stdout=subprocess.PIPE, stderr=subprocess.STDOUT)

    try:
        cdp = Cdp(wait_target(time.time() + 40))
        cdp.call("Runtime.enable")
        wait_until(cdp, "typeof window.__TAURI__ !== 'undefined'", "the Tauri API", 20)

        title = cdp.eval("document.querySelector('h1').textContent")
        print(f"window title: {title}")
        # Let the page script attach its listeners first.
        time.sleep(2)

        # Use the real path: type in the box and press the button.
        url = f"http://127.0.0.1:{HTTP_PORT}/payload.bin"
        cdp.eval(
            "(() => {"
            " const input = document.getElementById('url');"
            " input.value = %s;"
            " document.getElementById('add-form').dispatchEvent(new Event('submit', { cancelable: true }));"
            " return true;"
            "})()" % json.dumps(url)
        )
        time.sleep(1.5)
        task_id = cdp.eval(
            "window.__TAURI__.core.invoke('list_downloads')"
            ".then(items => items.filter(t => t.url === %s)[0].id)" % json.dumps(url)
        )
        print(f"task added: {task_id}")

        row = "document.querySelector('.item[data-id=\"%s\"]')" % task_id
        wait_until(cdp, f"{row} !== null", "the row of this download", 15)
        name = cdp.eval(f"{row}.querySelector('.name').textContent")
        print(f"row name: {name}")

        wait_until(
            cdp,
            f"{row}.querySelector('.badge').textContent === 'fatto'",
            "the finished state",
            60,
        )
        percent = cdp.eval(f"{row}.querySelector('.bar > span').style.width")
        summary = cdp.eval("document.getElementById('summary').textContent")
        print(f"percent bar: {percent}")
        print(f"summary: {summary}")

        state = cdp.eval(
            "window.__TAURI__.core.invoke('get_download', { id: %s }).then(t => t.state)" % json.dumps(task_id)
        )
        print(f"engine state: {state}")

        saved = Path(
            cdp.eval(
                "window.__TAURI__.core.invoke('get_download', { id: %s }).then(t => t.output_path)" % json.dumps(task_id)
            )
        )
        print(f"saved file: {saved} ({saved.stat().st_size if saved.is_file() else 'missing'} bytes)")

        ok = (
            title == "Downhaul"
            and name == "payload.bin"
            and state == "completed"
            and saved.is_file()
            and saved.stat().st_size == payload.stat().st_size
        )
        print("RESULT:", "ok" if ok else "failed")
        return 0 if ok else 1
    finally:
        app.terminate()
        try:
            app.wait(timeout=10)
        except subprocess.TimeoutExpired:
            app.kill()
        server.terminate()
        shutil.rmtree(work, ignore_errors=True)


if __name__ == "__main__":
    raise SystemExit(main())
