#!/usr/bin/env python3
"""Live tests against a real mailbox. Destructive inside two test folders only.

Usage: EWSBRIDGE_URL=... EWSBRIDGE_USER=... run.py path/to/ewsbridge
"""

import email
import imaplib
import os
import re
import socket
import subprocess
import sys
import tempfile
import threading
import time
from urllib.parse import urlsplit

imaplib._MAXLINE = 10**8
A, B = "ewsbridge-test", "ewsbridge-test-2"
MINE = re.compile(rb"<ewsbridge-(\d+)@example\.invalid>")
TOKEN = subprocess.run(
    ["secret-tool", "lookup", "service", "ewsbridge", "account", "imap"], capture_output=True, text=True, check=True
).stdout
URL = urlsplit(os.environ["EWSBRIDGE_URL"])
PORT = URL.port or 443
failed = passed = 0


def check(name, good, detail=""):
    global failed, passed
    passed += bool(good)
    failed += not good
    print("ok  " if good else "FAIL", name, "" if good else detail, flush=True)


class Proxy:
    def __init__(self):
        self.listener = socket.create_server(("127.0.0.1", 0))
        self.port = self.listener.getsockname()[1]
        self.set("ok")
        threading.Thread(target=self.accept, daemon=True).start()

    def set(self, mode, turn=0):
        self.mode, self.turn, self.seen, self.last, self.drops = mode, turn, 0, "down", 0

    def lose(self, down):
        if self.mode == "nth":
            if not down and self.last == "down":
                self.seen += 1
            self.last = "down" if down else "up"
            return down and self.seen == self.turn and not self.drops
        return down and (self.mode == "gone" or (self.mode == "once" and not self.drops))

    def pump(self, src, dst, down):
        try:
            while data := src.recv(65536):
                if self.lose(down):
                    self.drops += 1
                    break
                dst.sendall(data)
        except OSError:
            pass
        for s in (src, dst):
            try:
                s.shutdown(socket.SHUT_RDWR)
            except OSError:
                pass

    def accept(self):
        while True:
            client, _ = self.listener.accept()
            if self.mode == "refuse" or (self.mode == "gone" and self.drops):
                client.close()
                continue
            try:
                server = socket.create_connection((URL.hostname, PORT), 10)
            except OSError:
                client.close()
                continue
            for args in ((client, server, False), (server, client, True)):
                threading.Thread(target=self.pump, args=args, daemon=True).start()


def connect(port):
    c = imaplib.IMAP4("127.0.0.1", port, timeout=150)
    c.login("x", TOKEN)
    return c


def message(i):
    return (
        f"From: Test <test@example.invalid>\r\nTo: Test <test@example.invalid>\r\nSubject: ewsbridge test {i}\r\n"
        f"Message-ID: <ewsbridge-{i}@example.invalid>\r\nDate: Mon, 01 Jan 2024 10:00:00 +0000\r\n"
        "MIME-Version: 1.0\r\nContent-Type: text/plain; charset=utf-8\r\n\r\nnaïve ğüş 日本\r\n"
    ).encode()


def run(f):
    try:
        return f()[0]
    except imaplib.IMAP4.abort:
        return "CLOSED"
    except imaplib.IMAP4.error:
        return "NO"
    except (OSError, EOFError):
        return "CLOSED"


def uids(c):
    return (c.uid("SEARCH", "ALL")[1][0] or b"").decode().split()


def flags(c, u):
    r = c.uid("FETCH", u, "(FLAGS)")[1]
    return r[0].decode() if r and r[0] else ""


def move(c, u, dst, cmd="MOVE"):
    c.untagged_responses.clear()
    return c._simple_command("UID", cmd, u, dst)


def clear(c, folder):
    if run(lambda: c.select(folder)) != "OK":
        check(f"create {folder}", c.create(folder)[0] == "OK")
        c.select(folder)
    c.noop()
    u = uids(c)
    if u:
        found = [x for x in c.uid("FETCH", "1:*", "(ENVELOPE)")[1] if x]
        if len(found) != len(u) or not all(MINE.search(x) for x in found):
            sys.exit(f"{folder} contains foreign messages, refusing to run")
        c.uid("STORE", ",".join(u), "+FLAGS.SILENT", "(\\Deleted)")
        c.uid("EXPUNGE", ",".join(u))
    check(f"{folder} is empty", not uids(c))


def main(binary):
    proxy = Proxy()
    tmp = tempfile.TemporaryDirectory(prefix="ewsbridge-live-")
    ports, procs = [], []
    for name in ("proxied", "direct"):
        with socket.create_server(("127.0.0.1", 0)) as s:
            ports.append(s.getsockname()[1])
        env = dict(os.environ, EWSBRIDGE_DATA=f"{tmp.name}/{name}", EWSBRIDGE_WRITE=f"{A},{B}")
        env["EWSBRIDGE_LISTEN"] = f"127.0.0.1:{ports[-1]}"
        if name == "proxied":
            env["EWSBRIDGE_CONNECT_TO"] = f"{URL.hostname}:{PORT}:127.0.0.1:{proxy.port}"
        log = open(f"{tmp.name}/{name}.log", "wb")
        procs.append(subprocess.Popen([binary, "serve"], env=env, stderr=log))
    try:
        time.sleep(3)
        tests(proxy, *ports)
        log = open(f"{tmp.name}/proxied.log", errors="replace").read()
        check("APPEND recovery path was exercised", "searching by Message-ID" in log)
    finally:
        for p in procs:
            p.terminate()
            p.wait()
        tmp.cleanup()
    print(f"{passed} passed, {failed} failed")
    return bool(failed)


def tests(proxy, port, direct):
    other = connect(direct)
    other.list()
    c = connect(port)
    c.list()

    def snapshot():
        other.select("INBOX", readonly=True)
        other.noop()
        r = [x for x in other.uid("FETCH", "1:*", "(FLAGS)")[1] or [] if x]
        return {re.search(rb"UID (\d+)", x)[1]: re.search(rb"FLAGS \((.*?)\)", x)[1] for x in r}

    def where(i):
        out, fl = {}, ""
        for f in (A, B):
            other.select(f, readonly=True)
            other.noop()
            for x in other.uid("FETCH", "1:*", "(FLAGS ENVELOPE)")[1] or []:
                if x and b"<ewsbridge-%d@" % i in x:
                    out[f] = out.get(f, 0) + 1
                    fl += re.search(rb"FLAGS \((.*?)\)", x)[1].decode()
        return out, fl

    def put(i, f=A):
        r = connect(port).append(f, None, None, message(i))
        return re.search(rb"APPENDUID \d+ (\d+)", r[1][0])[1].decode()

    def opened(f, p=port):
        x = connect(p)
        x.select(f)
        return x

    def fault(mode, f, turn=0):
        proxy.set(mode, turn)
        r = run(f)
        drops = proxy.drops
        proxy.set("ok")
        return r, drops

    def find(i, f):
        x = opened(f, direct)
        x.noop()
        for u in uids(x):
            if b"<ewsbridge-%d@" % i in x.uid("FETCH", u, "(ENVELOPE)")[1][0]:
                return x, u
        raise AssertionError(i)

    inbox = snapshot()
    for f in (A, B):
        clear(c, f)

    print("# flags, move, copy, delete")
    u = [put(i) for i in range(6)]
    c.select(A)
    for f in ("\\Seen", "\\Flagged", "\\Answered"):
        c.uid("STORE", u[1], "+FLAGS", f"({f})")
        check(f"set {f}", f in flags(c, u[1]) and f in where(1)[1])
        c.uid("STORE", u[1], "-FLAGS.SILENT", f"({f})")
        check(f"clear {f}", f not in flags(c, u[1]) and f not in where(1)[1])
    body = email.message_from_bytes(c.uid("FETCH", u[0], "(BODY.PEEK[])")[1][0][1])
    texts = [(p.get_payload(decode=True) or b"").decode(errors="replace") for p in body.walk()]
    check("body keeps non-ASCII text", any("naïve ğüş 日本" in t for t in texts), texts)
    check("reading does not set \\Seen", "Seen" not in flags(c, u[0]))
    check("move", move(c, f"{u[2]},{u[3]}", B)[0] == "OK" and where(2)[0] == {B: 1} == where(3)[0])
    check("other UIDs unchanged", uids(c) == [u[0], u[1], u[4], u[5]], uids(c))
    check("copy", move(c, u[4], B, "COPY")[0] == "OK" and where(4)[0] == {A: 1, B: 1})
    c.uid("STORE", u[4], "+FLAGS", "(\\Deleted)")
    check("\\Deleted alone deletes nothing", where(4)[0] == {A: 1, B: 1})
    c.uid("EXPUNGE", u[5])
    check("expunge spares unmarked messages", where(5)[0] == {A: 1})
    c.uid("EXPUNGE", u[4])
    check("expunge removes marked messages only", where(4)[0] == {B: 1} and where(5)[0] == {A: 1})

    print("# UID order when arrival order is reversed")
    for i in (10, 11):
        put(i)
        time.sleep(1.5)
    for i in (11, 10):
        c = opened(A)
        c.noop()
        m = [x for x in uids(c) if b"<ewsbridge-%d@" % i in c.uid("FETCH", x, "(ENVELOPE)")[1][0]]
        move(c, m[0], B)
    c = opened(B)
    src = [x for x in uids(c) if re.search(rb"<ewsbridge-1[01]@", c.uid("FETCH", x, "(ENVELOPE)")[1][0])]
    move(c, ",".join(src), A)
    code = re.search(rb"COPYUID \d+ [\d,]+ ([\d,]+)", b" ".join(c.untagged_responses["OK"]))
    dst = [int(x) for x in code[1].split(b",")] if code else []
    check("COPYUID ascends", len(dst) == 2 and dst == sorted(dst), dst)

    print("# allowlist")
    for name, f in {
        "move to INBOX": lambda: move(opened(A), u[5], "INBOX"),
        "copy to INBOX": lambda: move(opened(A), u[5], "INBOX", "COPY"),
        "append to INBOX": lambda: connect(port).append("INBOX", None, None, message(99)),
        "create another folder": lambda: connect(port).create("ewsbridge-forbidden"),
    }.items():
        check(f"refused: {name}", run(f) == "NO")
    ro = connect(port)
    ro.select(A, readonly=True)
    check("refused: store after EXAMINE", run(lambda: ro.uid("STORE", u[5], "+FLAGS", "(\\Seen)")) == "NO")
    check("refused: wrong local password", run(lambda: imaplib.IMAP4("127.0.0.1", port).login("x", "no")) == "NO")

    print("# lost responses")
    i = 20
    for mode in ("once", "gone"):
        n = put(i)
        c = opened(A)
        r, _ = fault(mode, lambda: move(c, n, B))
        w = where(i)[0]
        check(f"{mode}: move", w in ({A: 1}, {B: 1}) and (r == "CLOSED" or (r == "OK") == (w == {B: 1})), (r, w))
        n = put(i + 1)
        c = opened(A)
        r, _ = fault(mode, lambda: move(c, n, B, "COPY"))
        w = where(i + 1)[0]
        check(f"{mode}: copy is not duplicated", w.get(A) == 1 and w.get(B, 0) <= 1, (r, w))
        n = put(i + 2)
        c = opened(A)
        r, _ = fault(mode, lambda: c.uid("STORE", n, "+FLAGS", "(\\Seen)"))
        w = where(i + 2)
        check(f"{mode}: store", r == "CLOSED" or (r == "OK") == ("Seen" in w[1]), (r, w))
        n = put(i + 3)
        c = opened(A)
        c.uid("STORE", n, "+FLAGS", "(\\Deleted)")
        r, _ = fault(mode, lambda: c.uid("EXPUNGE", n))
        w = where(i + 3)[0]
        check(f"{mode}: expunge", r == "CLOSED" or (r == "OK") == (not w), (r, w))
        i += 4
    for turn in (1, 2, 3):
        c = opened(A)
        c.noop()
        r, drops = fault("nth", lambda: c.append(A, None, None, message(i)), turn)
        w = where(i)[0]
        good = w.get(A, 0) <= 1 and (r == "CLOSED" or (r == "OK") == (w == {A: 1}))
        check(f"append, response {turn} lost", drops == 1 and good, (r, drops, w))
        i += 1
    c = opened(A)
    proxy.set("gone")
    results = [run(c.noop)]
    proxy.set("refuse")
    results.append(run(c.noop))
    proxy.set("ok")
    check("an outage closes the session instead of answering NO", "NO" not in results and "CLOSED" in results, results)
    check("recovers afterwards", run(opened(A).noop) == "OK")

    print("# changes by another client")
    n = put(40)
    c = opened(A)
    x, m = find(40, A)
    move(x, m, B)
    r = run(lambda: move(c, n, B))
    check("message already moved", where(40)[0] == {B: 1} and n not in uids(c), r)
    n = put(41)
    c = opened(A)
    x, m = find(41, A)
    x.uid("STORE", m, "+FLAGS", "(\\Deleted)")
    x.uid("EXPUNGE", m)
    run(lambda: c.uid("STORE", n, "+FLAGS", "(\\Seen)"))
    check("message already deleted", where(41)[0] == {} and run(c.noop) == "OK")
    pair = [put(42), put(43)]
    c = opened(A)
    x, m = find(42, A)
    move(x, m, B)
    run(lambda: move(c, ",".join(pair), B))
    check("one of two already moved", where(42)[0] == {B: 1} == where(43)[0] and not set(pair) & set(uids(c)))

    print("# keywords, structure, notifications")
    n = put(50)
    c = opened(A)
    c.uid("STORE", n, "+FLAGS", "(ewsbridge-word Second)")
    c = opened(A)
    got = str(c.uid("FETCH", n, "(FLAGS)")[1])
    check("keywords reach the server", "ewsbridge-word" in got and "Second" in got, got)
    check("keyword search", n in c.uid("SEARCH", "KEYWORD ewsbridge-word")[1][0].decode().split())
    c.uid("STORE", n, "-FLAGS", "(ewsbridge-word Second)")
    c = opened(A)
    check("keywords are removed", "ewsbridge-word" not in str(c.uid("FETCH", n, "(FLAGS)")[1]))
    check("structure", c.uid("FETCH", n, "(BODYSTRUCTURE)") == c.uid("FETCH", n, "(BODYSTRUCTURE)"))
    c.send(b"x IDLE\r\n")
    c.readline()
    time.sleep(8)
    c.sock.settimeout(25)
    threading.Timer(1, lambda: put(51)).start()
    t = time.time()
    try:
        line = c.readline()
    except TimeoutError:
        line = b""
    check("new mail is announced within seconds", b"EXISTS" in line and time.time() - t < 15, (line, time.time() - t))
    print(f"     announced after {time.time() - t - 1:.1f} s")
    c.sock.settimeout(60)

    after = snapshot()
    check("INBOX is untouched", all(after.get(k) == v for k, v in inbox.items()))
    c = connect(port)
    for f in (A, B):
        clear(c, f)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1]))
