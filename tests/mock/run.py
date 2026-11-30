#!/usr/bin/env python3
"""End-to-end tests against a fake Exchange server. Needs no mailbox and sends no mail.

Usage: run.py path/to/ewsbridge
"""

import base64
import email
import email.policy
import http.server
import imaplib
import os
import re
import smtplib
import socket
import ssl
import struct
import subprocess
import sys
import tempfile
import threading
import time
from email.message import EmailMessage
from xml.sax.saxutils import escape, unescape

TOKEN = "0" * 48
OK = 'ResponseClass="Success"><m:ResponseCode>NoError</m:ResponseCode>'
FOLDERS = {"inbox": "INBOX", "sentitems": "Sent", "drafts": "Drafts", "deleteditems": "Trash", "junkemail": "Junk"}
PROCS = []
passed = failed = 0


def check(name, good, detail=""):
    global passed, failed
    passed += bool(good)
    failed += not good
    print("ok  " if good else "FAIL", name, "" if good else detail, flush=True)


class Exchange:
    def __init__(self):
        self.lock = threading.Lock()
        self.reset()

    def reset(self):
        self.items, self.log, self.delivered, self.calls = {}, [], [], []
        self.fault = None
        self.extra = {}
        self.down = False
        self.logins = 0

    def add(self, folder, mime):
        i = f"item{len(self.items)}"
        self.items[i] = {"folder": folder, "mime": mime, "read": False}
        self.log.append((folder, i))
        return i

    def handle(self, body):
        op = re.search(r"<s:Body><m:(\w+)", body)[1]
        with self.lock:
            if self.down:
                raise ConnectionError
            self.calls.append(op)
            return getattr(self, op)(body)

    def GetFolder(self, body):
        ids = re.findall(r'DistinguishedFolderId Id="(\w+)"', body)
        return "".join(
            f'<m:GetFolderResponseMessage {OK}<t:FolderId Id="{i}"/></m:GetFolderResponseMessage>' for i in ids
        )

    def FindFolder(self, body):
        return "".join(
            f'<t:Folder><t:FolderId Id="{escape(i)}"/><t:ParentFolderId Id="root"/><t:FolderClass>IPF.Note'
            f"</t:FolderClass><t:DisplayName>{escape(n)}</t:DisplayName></t:Folder>"
            for i, n in {**FOLDERS, **self.extra}.items()
        )

    def CreateFolder(self, body):
        name = unescape(re.search(r"<t:DisplayName>(.*?)</t:DisplayName>", body)[1])
        self.extra[f"x{len(self.extra)}"] = name
        return f'<m:CreateFolderResponseMessage {OK}<t:FolderId Id="x"/></m:CreateFolderResponseMessage>'

    def SyncFolderItems(self, body):
        folder = re.search(r'<m:SyncFolderId><t:FolderId Id="(.*?)"', body)[1]
        state = re.search(r"<m:SyncState>(\d+)", body)
        start = int(state[1]) if state else 0
        if state and self.fault == "state":
            return (
                '<m:SyncFolderItemsResponseMessage ResponseClass="Error">'
                "<m:ResponseCode>ErrorInvalidSyncStateData</m:ResponseCode></m:SyncFolderItemsResponseMessage>"
            )
        changes = ""
        for f, i in self.log[start:]:
            if f == folder and not self.items[i].get("gone"):
                read = str(self.items[i]["read"]).lower()
                tag = "Update" if self.items[i].get("seen") else "Create"
                changes += (
                    f'<t:{tag}><t:Message><t:ItemId Id="{i}"/><t:Size>{len(self.items[i]["mime"])}</t:Size>'
                    f"<t:DateTimeReceived>{self.items[i].get('date', '2026-01-01T00:00:00Z')}</t:DateTimeReceived>"
                    f"<t:IsRead>{read}</t:IsRead></t:Message></t:{tag}>"
                )
        return (
            f"<m:SyncFolderItemsResponseMessage {OK}<m:SyncState>{len(self.log)}</m:SyncState>"
            "<m:IncludesLastItemInRange>true</m:IncludesLastItemInRange>"
            f"<m:Changes>{changes}</m:Changes></m:SyncFolderItemsResponseMessage>"
        )

    def GetItem(self, body):
        out = ""
        for i in re.findall(r'<t:ItemId Id="(\w+)"', body):
            mime = self.items[i]["mime"]
            if "IncludeMimeContent" in body:
                inner = f"<t:MimeContent>{base64.b64encode(mime).decode()}</t:MimeContent>"
            else:
                m = email.message_from_bytes(mime, policy=email.policy.default)
                head = re.split(rb"\r?\n\r?\n", mime, maxsplit=1)[0].decode("utf-8", "replace")
                inner = f"<t:Subject>{escape(str(m['Subject'] or ''))}</t:Subject>"
                inner += f"<t:InternetMessageId>{escape(str(m['Message-ID'] or ''))}</t:InternetMessageId>"
                inner += f"<t:ExtendedProperty><t:Value>{escape(head)}</t:Value></t:ExtendedProperty>"
            out += (
                f"<m:GetItemResponseMessage {OK}<m:Items><t:Message>"
                f'<t:ItemId Id="{i}"/>{inner}</t:Message></m:Items></m:GetItemResponseMessage>'
            )
        return out

    def FindItem(self, body):
        folder = re.search(r'<m:ParentFolderIds><t:FolderId Id="(.*?)"', body)[1]
        text = unescape(re.search(r'<t:Constant Value="(.*?)"', body)[1], {"&quot;": '"'}).lower()
        offset = int(re.search(r'Offset="(\d+)"', body)[1])
        hits = [i for i, x in self.items.items() if x["folder"] == folder and text in body_text(x["mime"]).lower()]
        page = hits[offset : offset + 2]
        last = str(offset + 2 >= len(hits)).lower()
        ids = "".join(f'<t:Message><t:ItemId Id="{i}"/></t:Message>' for i in page)
        return (
            f'<m:FindItemResponseMessage {OK}<m:RootFolder IncludesLastItemInRange="{last}">'
            f"<t:Items>{ids}</t:Items></m:RootFolder></m:FindItemResponseMessage>"
        )

    def UpdateItem(self, body):
        ids = re.findall(r'<t:ItemId Id="(\w+)"', body)
        for i in ids:
            self.items[i]["read"] = "<t:IsRead>true" in body
            self.log.append((self.items[i]["folder"], i))
        return "".join(
            f'<m:UpdateItemResponseMessage {OK}<t:ItemId Id="{i}"/></m:UpdateItemResponseMessage>' for i in ids
        )

    def CopyItem(self, body):
        dst = re.search(r'<m:ToFolderId><t:FolderId Id="(.*?)"', body)[1]
        ids = re.findall(r'<t:ItemId Id="(\w+)"', body)
        if self.fault == "lose-before":
            raise ConnectionError
        new = [self.add(dst, self.items[i]["mime"]) for i in (ids[:1] if self.fault == "partial" else ids)]
        self.down = self.fault == "die"
        if self.fault in ("lose-after", "die", "partial"):
            raise ConnectionError
        return "".join(
            f'<m:CopyItemResponseMessage {OK}<t:ItemId Id="{i}"/></m:CopyItemResponseMessage>' for i in new
        )

    def append(self, body):
        mime = base64.b64decode(re.search(r"<t:MimeContent.*?>(.*?)</t:MimeContent>", body, re.S)[1])
        dst = re.search(r'<m:SavedItemFolderId><t:FolderId Id="(.*?)"', body)[1]
        i = self.add(dst, mime)
        self.down = self.fault == "die"
        if self.fault in ("lose-after", "die"):
            raise ConnectionError
        return f'<m:CreateItemResponseMessage {OK}<t:ItemId Id="{i}"/></m:CreateItemResponseMessage>'

    def CreateItem(self, body):
        if 'MessageDisposition="SaveOnly"' in body:
            return self.append(body)
        assert 'MessageDisposition="SendAndSaveCopy"' in body
        if self.fault and self.fault.startswith("Error"):
            return (
                '<m:CreateItemResponseMessage ResponseClass="Error">'
                f"<m:ResponseCode>{self.fault}</m:ResponseCode></m:CreateItemResponseMessage>"
            )
        if self.fault == "lose-before":
            raise ConnectionError
        mime = base64.b64decode(re.search(r"<t:MimeContent.*?>(.*?)</t:MimeContent>", body, re.S)[1])
        m = email.message_from_bytes(mime, policy=email.policy.default)
        to = [a.addr_spec for h in ("To", "Cc", "Bcc") for v in m.get_all(h, []) for a in v.addresses]
        self.delivered.append((sorted(to), mime))
        if self.fault not in ("lose-unsaved", "unsaved"):
            self.add("sentitems", mime)
        if self.fault in ("lose-after", "lose-unsaved"):
            raise ConnectionError
        if self.fault == "garbage":
            return "<broken"
        return f"<m:CreateItemResponseMessage {OK}</m:CreateItemResponseMessage>"


def body_text(mime):
    m = email.message_from_bytes(mime, policy=email.policy.default)
    b = m.get_body(("plain", "html"))
    return b.get_content() if b else ""


EX = Exchange()
TARGET = "EXCH".encode("utf-16le")
CHALLENGE = base64.b64encode(
    b"NTLMSSP\0"
    + struct.pack("<IHHI", 2, len(TARGET), len(TARGET), 56)
    + struct.pack("<I", 0x00028233)
    + b"12345678"
    + b"\0" * 8
    + struct.pack("<HHI", 4, 4, 56 + len(TARGET))
    + b"\0" * 8
    + TARGET
    + b"\0" * 4
).decode()


class Handler(http.server.BaseHTTPRequestHandler):
    protocol_version = "HTTP/1.1"
    authed = False

    def log_message(self, *a):
        pass

    def reply(self, code, data=b"", headers=()):
        self.send_response(code)
        for k, v in headers:
            self.send_header(k, v)
        self.send_header("Content-Length", str(len(data)))
        self.end_headers()
        self.wfile.write(data)

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode()
        auth = self.headers.get("Authorization", "")
        kind = base64.b64decode(auth[5:])[8] if auth.startswith("NTLM ") else 0
        if kind == 3:
            EX.logins += 1
        if EX.fault == "401" and kind == 3:
            return self.reply(401, headers=[("WWW-Authenticate", "NTLM")])
        if kind == 3:
            self.authed = True
        if not self.authed:
            value = f"NTLM {CHALLENGE}" if kind == 1 else "NTLM"
            return self.reply(401, headers=[("WWW-Authenticate", value)])
        try:
            x = EX.handle(body)
        except ConnectionError:
            self.close_connection = True
            self.connection.shutdown(socket.SHUT_RDWR)
            return
        ns = "http://schemas.microsoft.com/exchange/services/2006"
        doc = f'<s:E xmlns:s="s" xmlns:m="{ns}/messages" xmlns:t="{ns}/types">{x}</s:E>'
        self.reply(200, doc.encode())


class Server(http.server.ThreadingHTTPServer):
    daemon_threads = True

    def handle_error(self, request, address):
        pass


class Bridge:
    def __init__(self, binary, tmp, port, smtp=True, write=""):
        self.binary, self.tmp = binary, tmp
        ports = []
        for _ in range(2):
            with socket.create_server(("127.0.0.1", 0)) as s:
                ports.append(s.getsockname()[1])
        self.imap_port, self.smtp_port = ports
        self.data = tempfile.mkdtemp(dir=tmp)
        self.env = dict(
            os.environ,
            PATH=f"{tmp}/bin:{os.environ['PATH']}",
            SSL_CERT_FILE=f"{tmp}/cert.pem",
            EWSBRIDGE_URL=f"https://localhost:{port}/EWS/Exchange.asmx",
            EWSBRIDGE_USER="EXCH\\user",
            EWSBRIDGE_DATA=self.data,
            EWSBRIDGE_WRITE=write,
            EWSBRIDGE_LISTEN=f"127.0.0.1:{ports[0]}",
        )
        self.env.pop("EWSBRIDGE_SMTP", None)
        if smtp:
            self.env["EWSBRIDGE_SMTP"] = f"127.0.0.1:{ports[1]}"
        self.start()

    def start(self):
        self.log = open(f"{self.data}/log", "ab")
        self.proc = subprocess.Popen([self.binary, "serve"], env=self.env, stdout=self.log, stderr=self.log)
        PROCS.append(self.proc)
        for _ in range(100):
            try:
                socket.create_connection(("127.0.0.1", self.imap_port), 1).close()
                return
            except OSError:
                time.sleep(0.05)
        raise SystemExit(open(f"{self.data}/log").read())

    def stop(self):
        self.proc.terminate()
        self.proc.wait()
        self.log.close()

    def imap(self):
        c = imaplib.IMAP4("127.0.0.1", self.imap_port, timeout=60)
        c.login("x", TOKEN)
        c.list()
        return c

    def smtp(self, password=TOKEN):
        c = smtplib.SMTP("127.0.0.1", self.smtp_port, timeout=90)
        if password:
            c.login("x", password)
        return c

    def send(self, msg, to):
        c = self.smtp()
        try:
            c.sendmail("me@example.invalid", to, msg)
            return 250
        except smtplib.SMTPDataError as e:
            return e.smtp_code
        finally:
            c.close()

    def logged(self):
        return open(f"{self.data}/log", errors="replace").read()


def mail(i, to="a@example.invalid", cc="", extra="", body="hello"):
    cc = f"Cc: {cc}\r\n" if cc else ""
    return (
        f"From: Me <me@example.invalid>\r\nTo: {to}\r\n{cc}{extra}Subject: test {i}\r\n"
        f"Message-ID: <{i}@example.invalid>\r\n\r\n{body}\r\n"
    ).encode()


A, B, C = "a@example.invalid", "b@example.invalid", "c@example.invalid"


def sending(b):
    print("# sending")
    for pw in (None, "wrong"):
        try:
            b.smtp(pw).sendmail("me@example.invalid", A, mail("x"))
            check(f"refused with password {pw}", False)
        except (smtplib.SMTPException, OSError):
            check(f"refused with password {pw}", not EX.delivered)

    def case(name, msg, to, code, delivered):
        EX.delivered.clear()
        got = b.send(msg, to)
        check(name, got == code and [d[0] for d in EX.delivered] == delivered, (got, EX.delivered))

    case("one recipient", mail(1), [A], 250, [[A]])
    case("To and Cc", mail(2, cc=B), [A, B], 250, [[A, B]])
    case("Bcc from the envelope", mail(3), [A, B, C], 250, [[A, B, C]])
    case("Bcc header without envelope entry is dropped", mail(4, extra=f"Bcc: {C}\r\n"), [A], 250, [[A]])
    case("per-recipient copies are refused", mail(5, to=f"{A}, {B}"), [A], 550, [])
    case("Resent headers are refused", mail(6, extra=f"Resent-To: {C}\r\n"), [A], 550, [])
    case("group syntax", mail(7, to="undisclosed-recipients:;"), [A], 250, [[A]])
    case("same message is not sent twice", mail(1), [A], 250, [])
    case("same message to someone else is", mail(1, to=B), [B], 250, [[B]])

    text = b"line\r\n.\r\n..dots\r\n.x\r\n" + "naïve 日本".encode()
    EX.delivered.clear()
    b.send(mail(8).replace(b"hello", text), [A])
    check("body arrives unchanged", EX.delivered and EX.delivered[0][1].endswith(b"\r\n\r\n" + text + b"\r\n"))
    big = mail(9, body="x" * 70 + "\r\n" + ("y" * 70 + "\r\n") * 100000)
    EX.delivered.clear()
    check("7 MB message", b.send(big, [A]) == 250 and len(EX.delivered[0][1]) >= len(big))

    s = socket.create_connection(("127.0.0.1", b.smtp_port))
    f = s.makefile("rwb")
    f.readline()
    cred = base64.b64encode(b"\0x\0" + TOKEN.encode()).decode()
    for line in (f"AUTH PLAIN {cred}", "MAIL FROM:<me@example.invalid>", f"RCPT TO:<{A}>", "DATA"):
        f.write(line.encode() + b"\r\n")
        f.flush()
        f.readline()
    EX.delivered.clear()
    f.write(mail(10) + b"\n.\n" + b"MAIL FROM:<x@example.invalid>\r\n")
    f.flush()
    s.shutdown(socket.SHUT_WR)
    f.read()
    check("bare LF dot does not end a message, and an unfinished one is not sent", not EX.delivered)

    print("# failures while sending")

    def fault(name, kind, i, code, delivered, again):
        EX.delivered.clear()
        EX.fault = kind
        got = b.send(mail(i), [A])
        EX.fault = None
        n = len(EX.delivered)
        check(f"{name}: first attempt", (got, n) == (code, delivered), (got, n))
        got = b.send(mail(i), [A])
        n = len(EX.delivered)
        check(f"{name}: retry", (got, n) == again, (got, n))

    fault("response lost after sending", "lose-after", 20, 250, 1, (250, 1))
    fault("unreadable response", "garbage", 21, 250, 1, (250, 1))
    fault("sent but not saved, so unverifiable", "lose-unsaved", 27, 554, 1, (250, 2))
    fault("rejected by Exchange", "ErrorSendAsDenied", 22, 554, 0, (250, 1))
    fault("timeout reported by Exchange", "ErrorTimeoutExpired", 23, 554, 0, (250, 1))
    fault("lost before processing", "lose-before", 24, 554, 0, (250, 1))
    fault("sent, copy gone from the sent folder", "unsaved", 28, 250, 1, (250, 1))
    check("the sent folder was consulted", "looking in the sent folder" in b.logged())
    EX.delivered.clear()
    EX.fault = "lose-after"
    b.send(mail(25), [A])
    EX.fault = None
    b.stop()
    b.start()
    check("not sent twice across a restart", b.send(mail(25), [A]) == 250 and len(EX.delivered) == 1)
    EX.delivered.clear()
    th = [threading.Thread(target=b.send, args=(mail(26), [A])) for _ in range(4)]
    [t.start() for t in th]
    [t.join() for t in th]
    check("four simultaneous submissions send once", len(EX.delivered) == 1, len(EX.delivered))


def outage(binary, tmp):
    print("# server unreachable")
    b = Bridge(binary, tmp, 1)
    check("temporary failure, not sent", b.send(mail(30), [A]) == 451)
    b.stop()
    with_login_rejected = Bridge(binary, tmp, PORT)
    EX.fault = "401"
    EX.calls.clear()
    codes = [with_login_rejected.send(mail(31 + i), [A]) for i in range(3)]
    EX.fault = None
    check("401 is never retried", all(c in (451, 554) for c in codes) and not EX.calls, (codes, EX.calls))
    check("login stays blocked", os.path.exists(f"{with_login_rejected.data}/login-blocked"))
    with_login_rejected.stop()


def disabled(binary, tmp):
    b = Bridge(binary, tmp, PORT, smtp=False)
    b.imap()
    check("SMTP is off by default", "IMAP" in b.logged() and "SMTP" not in b.logged())
    b.stop()
    env = dict(b.env, EWSBRIDGE_SMTP="0.0.0.0:0")
    r = subprocess.run([binary, "serve"], env=env, capture_output=True, timeout=10)
    check("SMTP refuses non-loopback addresses", r.returncode != 0 and b"non-loopback" in r.stderr)


def doctor(binary, tmp):
    print("# doctor and configuration file")
    b = Bridge(binary, tmp, PORT, smtp=False)
    b.stop()
    base = {k: v for k, v in b.env.items() if not k.startswith("EWSBRIDGE_")}
    url = b.env["EWSBRIDGE_URL"]
    conf = f"{b.data}/config.toml"
    good = f"url = '{url}'\nuser = 'EXCH\\user'\nlisten = '{b.env['EWSBRIDGE_LISTEN']}'\ndata = '{b.data}'\n"

    def run_doctor(text, **env):
        with open(conf, "w") as f:
            f.write(text)
        EX.calls.clear()
        e = dict(base, EWSBRIDGE_CONFIG=conf, **env)
        r = subprocess.run([binary, "doctor"], env=e, capture_output=True, text=True, timeout=60)
        return r.returncode, r.stdout + r.stderr

    code, out = run_doctor(good + "write = ['INBOX']")
    check("healthy setup", code == 0 and "login works" in out and "FAIL" not in out, out)
    check("it prints no secrets", TOKEN not in out and "= password" not in out)
    code, out = run_doctor(good + "write = ['Inbx']")
    check("misspelled folder", code == 1 and "Inbx does not exist" in out, out)
    code, out = run_doctor(good + "wirte = []")
    check("misspelled setting", code == 1 and "unknown setting wirte" in out and not EX.calls, out)
    code, out = run_doctor(good + "smtp = '0.0.0.0:2025'")
    check("non-loopback address, and no login then", code == 1 and "not loopback" in out and not EX.calls, out)
    code, out = run_doctor(good.replace(str(PORT), "1"))
    check("unreachable server", code == 1 and "cannot reach" in out, out)
    code, out = run_doctor(good, SSL_CERT_FILE="/dev/null")
    check("untrusted certificate", code == 1 and "cannot reach" in out and not EX.calls, out)
    EX.logins = 0
    EX.fault = "401"
    code, out = run_doctor(good)
    check("wrong password: exactly one attempt", code == 1 and EX.logins == 1 and "login failed" in out, (EX.logins, out))
    code, out = run_doctor(good)
    EX.fault = None
    check("then none at all", code == 1 and EX.logins == 1 and "login is blocked" in out, (EX.logins, out))
    os.remove(f"{b.data}/login-blocked")
    with open(conf, "w") as f:
        f.write(good)
    b.env = dict(base, EWSBRIDGE_CONFIG=conf)
    b.start()
    try:
        b.imap().select("INBOX")
        check("serve uses the file, and nothing is writable", False)
    except imaplib.IMAP4.readonly:
        check("serve uses the file, and nothing is writable", True)
    b.stop()


def leaves(m, prefix=""):
    if m.get_content_type() == "message/rfc822":
        yield prefix or "1", m
        inner = m.get_payload(0)
        if inner.is_multipart() and inner.get_content_maintype() == "multipart":
            yield from leaves(inner, prefix or "1")
        else:
            yield (prefix or "1") + ".1", inner
    elif m.get_content_maintype() == "multipart":
        for i, p in enumerate(m.get_payload(), 1):
            yield from leaves(p, f"{prefix}.{i}" if prefix else str(i))
    else:
        yield prefix or "1", m


def parse_list(s, i=0):
    out = []
    while i < len(s):
        c = s[i]
        if c == "(":
            x, i = parse_list(s, i + 1)
            out.append(x)
        elif c == ")":
            return out, i + 1
        elif c == '"':
            j = i + 1
            v = ""
            while s[j] != '"':
                j += s[j] == "\\"
                v += s[j]
                j += 1
            out.append(v)
            i = j + 1
        elif c == " ":
            i += 1
        else:
            j = i
            while j < len(s) and s[j] not in " ()":
                j += 1
            out.append(s[i:j])
            i = j
    return out, i


def types(s):
    if isinstance(s[0], list):
        n = next(i for i, x in enumerate(s) if not isinstance(x, list))
        return [t for k in s[:n] for t in types(k)]
    out = [f"{s[0]}/{s[1]}".lower()]
    if out[0] == "message/rfc822":
        out += types(s[8])
    return out


def structure(b):
    print("# structure and parts")
    m = EmailMessage()
    m["From"], m["To"], m["Subject"], m["Message-ID"] = "me@example.invalid", A, "naïve ş", "<s1@example.invalid>"
    m.set_content("plain naïve")
    m.add_alternative("<p>html</p>", subtype="html")
    m.add_attachment(os.urandom(5000), maintype="application", subtype="pdf", filename="naïve \"q\".pdf")
    inner = EmailMessage()
    inner["From"], inner["Subject"] = '"O, K" <x@example.invalid>', "inner"
    inner.set_content("inside")
    inner.add_attachment(b"zz", maintype="image", subtype="png", filename="i.png")
    m.add_attachment(inner)
    simple = EmailMessage()
    simple["Subject"] = "simple"
    simple.set_content("only text")
    single = EmailMessage()
    single["Subject"] = "single"
    single.set_content(b"\1\2", maintype="application", subtype="zip")
    msgs = [x.as_bytes(policy=email.policy.SMTP) for x in (m, simple, single)]
    ids = [EX.add("inbox", x) for x in msgs]
    c = b.imap()
    c.select("INBOX")
    uids = c.uid("SEARCH", "ALL")[1][0].split()[-3:]
    for u, raw in zip(uids, msgs):
        u = u.decode()
        r = c.uid("FETCH", u, "(BODYSTRUCTURE)")[1]
        text = b"".join(x if isinstance(x, bytes) else x[0] for x in r).decode()
        st = parse_list(text[text.index("BODYSTRUCTURE ") + 14 :])[0][0]
        want = list(leaves(email.message_from_bytes(raw, policy=email.policy.SMTP)))
        expected = []
        for spec, p in want:
            expected.append(p.get_content_type())
            got = c.uid("FETCH", u, f"(BODY.PEEK[{spec}])")[1][0][1]
            if p.get_content_type() != "message/rfc822":
                full = p.get_payload()
                check(f"part {spec}", got.decode().rstrip() == full.rstrip(), (got[:60], full[:60]))
                head = c.uid("FETCH", u, f"(BODY.PEEK[{spec}.MIME])")[1][0][1]
                check(f"part {spec} headers", got in raw and head in raw)
        check("BODYSTRUCTURE types", types(st) == expected, (types(st), expected))
        check("BODY equals BODYSTRUCTURE types", "BODY (" in str(c.uid("FETCH", u, "(BODY)")[1]))
    u = uids[0].decode()
    a = c.uid("FETCH", u, "(BODY.PEEK[2])")[1][0][1]
    check("partial fetch", c.uid("FETCH", u, "(BODY.PEEK[2]<10.20>)")[1][0][1] == a[10:30])
    check("missing part is NIL", b"NIL" in c.uid("FETCH", u, "(BODY.PEEK[9])")[1][0])
    check("inner header", b"Subject: inner" in c.uid("FETCH", u, "(BODY.PEEK[3.HEADER])")[1][0][1])
    check("PEEK leaves messages unread", not any(EX.items[i]["read"] for i in ids))
    c.uid("FETCH", u, "(BODY[1])")
    check("BODY[] marks as read in a writable folder", EX.items[ids[0]]["read"])
    c.select("INBOX", readonly=True)
    c.uid("FETCH", uids[1].decode(), "(BODY[])")
    check("but not in a read-only one", not EX.items[ids[1]]["read"])


def search(b):
    print("# search")
    EX.add("inbox", mail("s1", to=A, body="find the Needle here"))
    EX.add("inbox", mail("s2", to=B, body="needle").replace(b"Subject: test s2", "Subject: =?utf-8?b?w4dhxJ9yxLE=?=".encode()))
    EX.add("inbox", mail("s3", to=A, body="a third needle"))
    i = EX.add("inbox", mail("s4", to=A, body='quote "x" & <y>'))
    EX.items[i]["date"] = "2026-03-05T10:00:00Z"
    c = b.imap()
    c.select("INBOX", readonly=True)
    base = [int(x) for x in c.uid("SEARCH", "ALL")[1][0].split()][-4:]

    def q(*a):
        r = c.uid("SEARCH", *a)
        return [base.index(int(x)) + 1 for x in r[1][0].split() if int(x) in base]

    check("BODY, paged, case-insensitive", q("BODY", "needle") == [1, 2, 3], q("BODY", "needle"))
    check("encoded SUBJECT", q("CHARSET", "UTF-8", "SUBJECT", '"Çağrı"'.encode()) == [2])
    check("TO", q("TO", B) == [2])
    check("FROM by name", q("FROM", '"Me"') == [1, 2, 3, 4])
    check("HEADER", q("HEADER", "Message-ID", '"<s3@example.invalid>"') == [3])
    check("OR and NOT", q("OR", "TO", B, "(NOT", "BODY", "needle)") == [2, 4])
    check("implicit AND", q("BODY", "needle", "TO", A) == [1, 3])
    check("TEXT covers headers", q("TEXT", "s3@example") == [3])
    check("special characters", q("BODY", '"quote \\"x\\" & <y>"') == [4])
    check("SINCE, ON, BEFORE", [q(k, "5-Mar-2026") for k in ("SINCE", "ON", "BEFORE")] == [[4], [4], [1, 2, 3]])
    check("UID set", q("UID", f"{base[1]}:{base[2]}", "TO", A) == [3])
    check("unknown key is refused", c.uid("SEARCH", "XYZZY")[0] == "NO")
    c.literal = "Çağrı".encode()
    r = c._simple_command("UID", "SEARCH", "CHARSET", "UTF-8", "SUBJECT")
    check("literal argument", r[0] == "OK")


def run(f):
    try:
        return f()[0]
    except imaplib.IMAP4.abort:
        return "CLOSED"
    except imaplib.IMAP4.error:
        return "NO"
    except OSError:
        return "CLOSED"


def count(folder, i):
    return sum(x["folder"] == folder and f"<{i}@".encode() in x["mime"] for x in EX.items.values())


def recovery(b):
    print("# sync state recovery")
    old = [EX.add("drafts", mail(f"r{i}")) for i in range(3)]
    c = b.imap()
    c.select("Drafts", readonly=True)
    before = c.uid("SEARCH", "ALL")[1][0].split()
    EX.items[old[1]]["gone"] = True
    EX.add("drafts", mail("r9"))
    EX.fault = "state"
    r = c.noop()[0]
    EX.fault = None
    after = c.uid("SEARCH", "ALL")[1][0].split()
    want = [before[0], before[2], str(int(before[2]) + 1).encode()]
    check("invalid sync state: UIDs survive, changes are applied", r == "OK" and after == want, (r, before, after))
    c.select("Drafts", readonly=True)
    check("and stay stable afterwards", c.uid("SEARCH", "ALL")[1][0].split() == want)


def copies(b):
    print("# copy and append outcomes")

    def copy(name, fault, n, first, again, total):
        src = [f"c{name}{i}" for i in range(n)]
        for i in src:
            EX.add("inbox", mail(i))
        c = b.imap()
        c.select("INBOX")
        u = b",".join(c.uid("SEARCH", "ALL")[1][0].split()[-n:]).decode()
        EX.fault = fault
        r = run(lambda: c.uid("COPY", u, "Trash"))
        EX.fault, EX.down = None, False
        got = [r]
        if again:
            c = b.imap()
            c.select("INBOX")
            got.append(run(lambda: c.uid("COPY", u, "Trash")))
        counts = [count("deleteditems", i) for i in src]
        check(f"copy, {name}", got == [first] + again and counts == total, (got, counts))

    copy("normal", None, 2, "OK", [], [1, 1])
    copy("twice on purpose", None, 1, "OK", ["OK"], [2])
    copy("response lost", "lose-after", 2, "OK", [], [1, 1])
    copy("request lost", "lose-before", 1, "NO", ["OK"], [1])
    copy("server gone, client retries", "die", 2, "CLOSED", ["OK"], [1, 1])
    copy("partly done", "partial", 2, "NO", [], [1, 0])
    for kind, first in (("lose-after", "OK"), ("die", "CLOSED")):
        EX.fault = kind
        r = run(lambda: b.imap().append("Trash", None, None, mail("ap" + kind)))
        EX.fault, EX.down = None, False
        r2 = run(lambda: b.imap().append("Trash", None, None, mail("ap" + kind))) if first == "CLOSED" else "OK"
        check(f"append, {kind}", (r, r2) == (first, "OK") and count("deleteditems", "ap" + kind) == 1, (r, r2))
    for _ in range(2):
        b.imap().append("Trash", None, None, mail("apx"))
    check("append twice on purpose", count("deleteditems", "apx") == 2)
    b.imap().append("Trash", None, None, mail("apy").replace(b"Message-ID", b"X-Other"))
    check("append without Message-ID", any(b"X-Other: <apy@" in x["mime"] for x in EX.items.values()))


def folders(b):
    print("# folders")
    c = b.imap()
    check("non-ASCII folder", c.create("&ANw-n&AO8-")[0] == "OK" and "Ünï" in EX.extra.values(), EX.extra)
    check("it can be selected", c.select("&ANw-n&AO8-")[0] == "OK")
    before = dict(EX.extra)
    refused = c.create("&AOY-")[0] == "NO"
    check("allowlist applies to decoded names", refused and EX.extra == before)


def main(binary):
    global PORT
    binary = os.path.abspath(binary)
    with tempfile.TemporaryDirectory(prefix="ewsbridge-mock-") as tmp:
        os.mkdir(f"{tmp}/bin")
        with open(f"{tmp}/bin/secret-tool", "w") as f:
            f.write(f'#!/bin/sh\n[ "$5" = imap ] && printf {TOKEN} || printf password\n')
        os.chmod(f"{tmp}/bin/secret-tool", 0o755)
        subprocess.run(
            "openssl req -x509 -newkey rsa:2048 -nodes -days 2 -subj /CN=localhost"
            f" -addext subjectAltName=DNS:localhost -keyout {tmp}/key.pem -out {tmp}/cert.pem".split(),
            check=True,
            capture_output=True,
        )
        ctx = ssl.SSLContext(ssl.PROTOCOL_TLS_SERVER)
        ctx.load_cert_chain(f"{tmp}/cert.pem", f"{tmp}/key.pem")
        server = Server(("127.0.0.1", 0), Handler)
        server.socket = ctx.wrap_socket(server.socket, server_side=True)
        PORT = server.server_address[1]
        threading.Thread(target=server.serve_forever, daemon=True).start()
        b = Bridge(binary, tmp, PORT, write="INBOX,Trash,Ünï")
        try:
            try:
                b.imap()
            except Exception:
                print(b.logged())
                raise
            sending(b)
            structure(b)
            search(b)
            folders(b)
            recovery(b)
            copies(b)
            disabled(binary, tmp)
            outage(binary, tmp)
            doctor(binary, tmp)
            check("logs contain no password", TOKEN not in b.logged() and "hello" not in b.logged())
        finally:
            for p in PROCS:
                p.kill()
                p.wait()
    print(f"{passed} passed, {failed} failed")
    return bool(failed)


if __name__ == "__main__":
    if len(sys.argv) != 2:
        sys.exit(__doc__)
    sys.exit(main(sys.argv[1]))
