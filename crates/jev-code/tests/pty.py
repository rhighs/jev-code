import fcntl
import http.server
import json
import os
import re
import selectors
import signal
import struct
import subprocess
import sys
import tempfile
import termios
import threading
import time


class Provider(http.server.BaseHTTPRequestHandler):
    def do_POST(self):
        request = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
        label = "complete" if request["state"].get("completionCheck") else "finish"
        answers = {
            key: {
                "type": "choice",
                "choice": label,
                "confidence": 0.9,
                "probabilities": {
                    criterion: float(criterion == label)
                    for criterion in question["criteria"]
                },
            }
            for key, question in request["questions"].items()
        }
        body = json.dumps({
            "model": "jev-test",
            "answers": answers,
            "usage": {"input_tokens": 1, "output_tokens": 1},
        }).encode()
        self.send_response(200)
        self.send_header("Content-Type", "application/json")
        self.send_header("Content-Length", str(len(body)))
        self.end_headers()
        self.wfile.write(body)

    def log_message(self, *_):
        pass


def visible_text(data):
    text = re.sub(rb"\x1b\[[0-9;]*m", b"", data)
    text = re.sub(rb"\x1b\[[0-9;?]*[ -/]*[@-~]", b" ", text)
    return re.sub(rb"\s+", b" ", text)


def run(binary, root, address, mode):
    inline = mode in ("inline", "timeout")
    redirected = mode in ("redirected", "timeout")
    master, slave = os.openpty()
    fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 30, 100, 0, 0))
    before = termios.tcgetattr(master)
    env = dict(os.environ)
    env.update(
        HOME=root,
        XDG_CONFIG_HOME=os.path.join(root, "config"),
        TYPESAFE_API_KEY="local-test-key",
        TYPESAFE_BASE_URL=address,
        TYPESAFE_DEFAULT_MODEL="jev-test",
        TERM="xterm-256color",
        NO_COLOR="1",
        PYTHONDONTWRITEBYTECODE="1",
    )

    def attach():
        fcntl.ioctl(0, termios.TIOCSCTTY, 0)

    args = [binary, "--interactive", "--no-journal"]
    if inline:
        args.append("--inline")
    if redirected:
        args.append("--json")
    args.append("finish the task")
    child = subprocess.Popen(
        args,
        stdin=slave,
        stderr=slave,
        stdout=subprocess.PIPE if redirected else slave,
        cwd=root,
        env=env,
        start_new_session=True,
        preexec_fn=attach,
    )
    selector = selectors.DefaultSelector()
    selector.register(master, selectors.EVENT_READ, "terminal")
    if redirected:
        selector.register(child.stdout, selectors.EVENT_READ, "stdout")
    terminal = bytearray()
    stdout = bytearray()
    sent_status = False
    sent_resize = False
    sent_exit = False
    queries = 0
    query_tail = b""
    started = time.monotonic()
    deadline = started + 20
    try:
        while True:
            if time.monotonic() >= deadline:
                raise AssertionError(f"PTY timed out: {terminal!r}; stdout={stdout!r}")
            ready = selector.select(0.1)
            for key, _ in ready:
                data = os.read(key.fd, 65536)
                if not data:
                    selector.unregister(key.fileobj)
                    continue
                if key.data == "stdout":
                    stdout.extend(data)
                else:
                    terminal.extend(data)
                    joined = query_tail + data
                    count = joined.count(b"\x1b[6n")
                    queries += count
                    query_tail = joined[-3:]
                    if count and mode != "timeout":
                        os.write(master, b"\x1b[25;4R")
            plain = visible_text(terminal)
            completed = (
                b'"type":"end"' in stdout
                if redirected
                else b"completed" in plain.lower()
            )
            if mode != "timeout" and not sent_status and completed:
                os.write(master, b"/status\r")
                sent_status = True
            if sent_status and not sent_resize and b"Workspace:" in plain:
                fcntl.ioctl(slave, termios.TIOCSWINSZ, struct.pack("HHHH", 20, 72, 0, 0))
                os.kill(child.pid, signal.SIGWINCH)
                draft = b"\n".join(f"line-{i}".encode() for i in range(1, 11))
                os.write(master, b"\x1b[200~" + draft + b"\x1b[201~")
                sent_resize = time.monotonic()
            if sent_resize and not sent_exit and (
                b"line-10" in plain or time.monotonic() - sent_resize > 2.0
            ):
                os.write(master, b"\x03/exit\r")
                sent_exit = True
            if child.poll() is not None and not ready:
                break
        if inline:
            assert queries == 1, (queries, terminal)
            assert b"\x1b[?1049h" not in terminal, terminal
        else:
            assert queries == 0, (queries, terminal)
            assert b"\x1b[?1049h" in terminal, terminal
            assert b"\x1b[?1049l" in terminal, terminal
            assert terminal.rfind(b"\x1b[?1049l") > terminal.rfind(b"\x1b[?1049h"), terminal
        assert b"\x1b[?2004h" in terminal, terminal
        assert b"\x1b[?2004l" in terminal, terminal
        assert terminal.rfind(b"\x1b[?25h") > terminal.rfind(b"\x1b[?25l"), terminal
        assert termios.tcgetattr(master) == before, "Terminal settings were not restored"
        if mode == "timeout":
            assert child.returncode == 1, (child.returncode, terminal)
            assert b"cursor position could not be read" in terminal, terminal
            for line in stdout.splitlines():
                json.loads(line)
            assert b"\x1b" not in stdout, stdout
            assert time.monotonic() - started < 5
            print("PTY: cursor query times out cleanly and restores terminal settings")
            return
        plain = visible_text(terminal)
        assert child.returncode == 0, (child.returncode, terminal)
        assert sent_exit, terminal
        assert b"line-10" in plain, f"Expanded composer did not draw its tenth line: {plain!r}"
        assert b"jev-code" in plain.lower(), plain
        assert b"completed" in plain.lower(), plain
        assert b"Workspace:" in plain, plain
        if redirected:
            events = [json.loads(line) for line in stdout.splitlines()]
            assert events[0]["type"] == "start", events
            assert events[-1]["type"] == "end", events
            assert events[-1]["data"]["status"] == "completed", events
            assert any(event["type"] == "decision" for event in events), events
            assert b"\x1b" not in stdout, stdout
            print(f"PTY: {len(events)} JSON-only stdout events; TUI on stderr; resize and restore pass")
        elif inline:
            print("PTY: inline terminal draws TUI, completes task, resizes and restores")
        else:
            print("PTY: fullscreen terminal draws TUI, completes task, resizes and restores")
    finally:
        if child.poll() is None:
            child.kill()
            child.wait()
        selector.close()
        if child.stdout is not None:
            child.stdout.close()
        os.close(master)
        os.close(slave)


with http.server.ThreadingHTTPServer(("127.0.0.1", 0), Provider) as server:
    thread = threading.Thread(target=server.serve_forever, daemon=True)
    thread.start()
    try:
        with tempfile.TemporaryDirectory() as root:
            run(sys.argv[1], root, f"http://127.0.0.1:{server.server_port}", sys.argv[2])
    finally:
        server.shutdown()
        thread.join()
