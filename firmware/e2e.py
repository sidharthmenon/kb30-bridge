#!/usr/bin/env python3
"""Bench test for one board, without a KB30 or a real camera. Takes about a minute.

This computer plays both: it sends joystick packets to the board and answers as the camera.
First set the board's Camera IP to THIS_COMPUTER:8080 on its settings page (dry run off,
KB30 IP empty). Then:

    python3 e2e.py 192.168.0.201
"""

import argparse
import socket
import statistics
import sys
import threading
import time
from http.server import BaseHTTPRequestHandler, ThreadingHTTPServer
from urllib.parse import unquote

STOP = bytes([0x81, 0x01, 0x06, 0x01, 12, 10, 3, 3, 0xFF])


def right(speed):
    return bytes([0x81, 0x01, 0x06, 0x01, speed, 10, 2, 3, 0xFF])


class FakeCamera:
    def __init__(self, port):
        self.seen = []  # (arrival time, command)
        self.lose = 0  # how many pan/tilt stops to leave unanswered
        self.changed = threading.Condition()
        camera = self

        class Handler(BaseHTTPRequestHandler):
            def do_GET(self):
                command = unquote(self.path.split("cmd=")[-1].split("&")[0])
                with camera.changed:
                    camera.seen.append((time.monotonic(), command))
                    lost = command == "#PTS5050" and camera.lose > 0
                    camera.lose -= lost
                    camera.changed.notify_all()
                if lost:
                    self.close_connection = True
                    return
                body = command.lstrip("#").encode()
                self.send_response(200)
                self.send_header("Content-Length", str(len(body)))
                self.end_headers()
                self.wfile.write(body)

            def log_message(self, *_):
                pass

        server = ThreadingHTTPServer(("", port), Handler)
        threading.Thread(target=server.serve_forever, daemon=True).start()

    def mark(self):
        return len(self.seen)

    def movements(self, since):
        """Pan/tilt commands only: zoom and focus stops may arrive whenever the board starts up."""
        return [command for _, command in self.seen[since:] if command.startswith("#PTS")]

    def wait(self, command, since, timeout=5.0):
        """Arrival time of `command` after position `since`, or None."""
        deadline = time.monotonic() + timeout
        with self.changed:
            while True:
                for at, seen in self.seen[since:]:
                    if seen == command:
                        return at
                left = deadline - time.monotonic()
                if left <= 0 or not self.changed.wait(left):
                    return None


class Controller:
    def __init__(self, board, port):
        self.socket = socket.socket(socket.AF_INET, socket.SOCK_DGRAM)
        self.target = (board, port)
        self.sequence = 0

    def send(self, message):
        self.sequence += 1
        header = b"\x01\x00" + len(message).to_bytes(2, "big") + self.sequence.to_bytes(4, "big")
        self.socket.sendto(header + message, self.target)
        return self.sequence

    def replies(self, sequence, count=2, timeout=1.0):
        """Payloads answering packet `sequence`; older replies are skipped."""
        found, deadline = [], time.monotonic() + timeout
        while len(found) < count and (left := deadline - time.monotonic()) > 0:
            self.socket.settimeout(left)
            try:
                data = self.socket.recv(64)
            except (TimeoutError, ConnectionError):
                break
            if data[4:8] == sequence.to_bytes(4, "big"):
                found.append(data[8:])
        return found


failures = 0


def check(name, ok, detail=""):
    global failures
    failures += not ok
    print(f"{'ok  ' if ok else 'FAIL'}  {name}" + (f"  ({detail})" if detail and not ok else ""), flush=True)
    return ok


def spread(samples):
    ms = sorted(s * 1000 for s in samples)
    p99 = ms[min(len(ms) - 1, int(len(ms) * 0.99))]
    return f"typical {statistics.median(ms):.0f} ms, 99th percentile {p99:.0f} ms, worst {ms[-1]:.0f} ms"


def main():
    parser = argparse.ArgumentParser(description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter)
    parser.add_argument("board", help="IP address of the board")
    parser.add_argument("--port", type=int, default=52381, help="VISCA port of the board")
    parser.add_argument("--camera-port", type=int, default=8080, help="port to answer on as the camera")
    parser.add_argument("--seconds", type=int, default=30, help="length of the delay measurement")
    args = parser.parse_args()
    camera, kb30 = FakeCamera(args.camera_port), Controller(args.board, args.port)

    replies = kb30.replies(kb30.send(right(12)))
    if not check("joystick packet gets ACK and completion", replies == [b"\x90\x41\xff", b"\x90\x51\xff"], replies):
        sys.exit("No proper answer from the board: check its IP and that it is on this network.")
    if not check("camera receives the movement", camera.wait("#PTS7550", 0) is not None, camera.movements(0)):
        sys.exit(f"Camera IP on the board must be this computer's address with :{args.camera_port}; "
                 "also check this computer's firewall.")

    # All at once, as WiFi delivers a backlog after a stall. A full queue on the board loses the stop.
    bursts = []
    for _ in range(5):
        since = camera.mark()
        for n in range(50):
            kb30.send(right(n % 24 + 1))
        kb30.send(STOP)
        camera.wait("#PTS5050", since, timeout=3)
        time.sleep(0.5)  # nothing may follow the stop
        bursts.append(camera.movements(since))
    ends = [got[-1:] for got in bursts]
    check("fast stick movement ends on stop", ends == [["#PTS5050"]] * 5, ends)
    check("fast stick movement is thinned out", max(map(len, bursts)) < 20, f"{max(map(len, bursts))} requests")

    since = camera.mark()
    camera.lose = 1
    kb30.send(right(12))
    camera.wait("#PTS7550", since)
    kb30.send(STOP)
    time.sleep(3)
    got = camera.movements(since)
    check("lost stop is sent again", got == ["#PTS7550", "#PTS5050", "#PTS5050"], got)

    print(f"measuring delay for {args.seconds} s ...", flush=True)
    to_reply, to_camera, sent = [], [], 0
    end = time.monotonic() + args.seconds
    while time.monotonic() < end:
        began, since = time.monotonic(), camera.mark()
        # Alternate between two speeds so that each arrival belongs to one packet.
        speed, command = ((12, "#PTS7550"), (24, "#PTS9950"))[sent % 2]
        sequence = kb30.send(right(speed))
        sent += 1
        if kb30.replies(sequence):
            to_reply.append(time.monotonic() - began)
        if (at := camera.wait(command, since, timeout=2)) is not None:
            to_camera.append(at - began)
        time.sleep(max(0, 0.2 - (time.monotonic() - began)))  # slower than the command interval
    kb30.send(STOP)
    check("no packet went unanswered", len(to_reply) == sent, f"{sent - len(to_reply)} of {sent} lost")
    check("every movement reached the camera", len(to_camera) == sent, f"{sent - len(to_camera)} of {sent} lost")
    if to_reply and to_camera:
        print(f"board reply:     {spread(to_reply)}")
        print(f"stick to camera: {spread(to_camera)}")
        print("Regularly above 150 ms: use the wired W5500 module instead of WiFi.")
    sys.exit(1 if failures else 0)


if __name__ == "__main__":
    main()
