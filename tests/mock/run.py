#!/usr/bin/env python3
"""End-to-end tests against a fake Exchange server. Needs no mailbox and sends no mail.

Usage: run.py path/to/ewsbridge
"""

import base64
import email
import email.policy
import http.client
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
import xml.etree.ElementTree as ET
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
        self.parents = {}
        self.streams = 0
        self.push = threading.Event()
        self.down = False
        self.logins = 0
        self.events, self.limit, self.version = {}, 1000, 1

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
        if "0x670A" in body:

            def folder(tag, i, parent):
                return (
                    f'<t:{tag}><t:FolderId Id="{i}"/><t:ParentFolderId Id="{parent}"/><t:DisplayName>{i} &amp; co'
                    "</t:DisplayName><t:TotalCount>1</t:TotalCount><t:ExtendedProperty><t:Value>"
                    f"2026-01-01T00:00:{self.version:02}Z</t:Value></t:ExtendedProperty></t:{tag}>"
                )

            return (
                f"<m:FindFolderResponseMessage {OK}"
                + folder("CalendarFolder", "cal+/1", "root")
                + folder("Folder", "deleteditems", "root")
                + folder("Folder", "sub", "deleteditems")
                + folder("CalendarFolder", "old", "sub")
                + "</m:FindFolderResponseMessage>"
            )
        return "".join(
            f'<t:Folder><t:FolderId Id="{escape(i)}"/><t:ParentFolderId Id="{self.parents.get(i, "root")}"/><t:FolderClass>IPF.Note'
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
                    f"<t:IsRead>{read}</t:IsRead>{self.marks(self.items[i])}</t:Message></t:{tag}>"
                )
        return (
            f"<m:SyncFolderItemsResponseMessage {OK}<m:SyncState>{len(self.log)}</m:SyncState>"
            "<m:IncludesLastItemInRange>true</m:IncludesLastItemInRange>"
            f"<m:Changes>{changes}</m:Changes></m:SyncFolderItemsResponseMessage>"
        )

    def marks(self, x):
        c = "".join(f"<t:String>{escape(c)}</t:String>" for c in x.get("cats", []))
        out = f"<t:Categories>{c}</t:Categories>" if c else ""
        out += "<t:IsDraft>true</t:IsDraft>" if x.get("draft") else ""
        if "verb" in x:
            out += f'<t:ExtendedProperty><t:ExtendedFieldURI PropertyTag="0x1081"/><t:Value>{x["verb"]}</t:Value></t:ExtendedProperty>'
        return out

    def Subscribe(self, body):
        if self.fault == "nostream":
            return '<m:SubscribeResponseMessage ResponseClass="Error"><m:ResponseCode>ErrorX</m:ResponseCode></m:SubscribeResponseMessage>'
        return f"<m:SubscribeResponseMessage {OK}<m:SubscriptionId>s1</m:SubscriptionId></m:SubscribeResponseMessage>"

    def UpdateFolder(self, body):
        self.extra[re.search(r'<t:FolderId Id="(.*?)"', body)[1]] = unescape(re.search(r"<t:DisplayName>(.*?)<", body)[1])
        if self.fault == "lose-after":
            raise ConnectionError
        return f'<m:UpdateFolderResponseMessage {OK}<t:FolderId Id="x"/></m:UpdateFolderResponseMessage>'

    def MoveFolder(self, body):
        to, i = re.findall(r'<t:FolderId Id="(.*?)"', body)
        if self.fault == "lose-before":
            raise ConnectionError
        self.parents[i] = to
        return f'<m:MoveFolderResponseMessage {OK}<t:FolderId Id="{i}"/></m:MoveFolderResponseMessage>'

    def view(self, body):
        start, end = re.search(r'StartDate="(.*?)" EndDate="(.*?)"', body).groups()
        if self.fault == "view" and len([c for c in self.calls if c == "FindItem"]) > 1:
            return (
                '<m:FindItemResponseMessage ResponseClass="Error">'
                "<m:ResponseCode>ErrorServerBusy</m:ResponseCode></m:FindItemResponseMessage>"
            )
        hits = [i for i, e in self.events.items() if e["Start"] < end and e["End"] > start]
        last = str(len(hits) <= self.limit).lower()
        ids = "".join(
            f'<t:CalendarItem><t:ItemId Id="{i}" ChangeKey="{self.events[i]["key"]}"/></t:CalendarItem>'
            for i in hits[: self.limit]
        )
        return (
            f'<m:FindItemResponseMessage {OK}<m:RootFolder IncludesLastItemInRange="{last}">'
            f"<t:Items>{ids}</t:Items></m:RootFolder></m:FindItemResponseMessage>"
        )

    def event(self, i):
        e = self.events.get(i)
        if not e:
            c = "ErrorItemNotFound"
            return f'<m:GetItemResponseMessage ResponseClass="Error"><m:ResponseCode>{c}</m:ResponseCode></m:GetItemResponseMessage>'
        fields = "".join(f"<t:{k}>{escape(v)}</t:{k}>" for k, v in e.items() if k != "key")
        return (
            f'<m:GetItemResponseMessage {OK}<m:Items><t:CalendarItem><t:ItemId Id="{i}" ChangeKey="{e["key"]}"/>'
            f"{fields}</t:CalendarItem></m:Items></m:GetItemResponseMessage>"
        )

    def GetItem(self, body):
        if "calendar:UID" in body:
            return "".join(
                self.GetItem(f'<t:ItemId Id="{i}"/>') if i in self.items else self.event(i)
                for i in re.findall(r'<t:ItemId Id="(.*?)"', body)
            )
        out = ""
        for i in re.findall(r'<t:ItemId Id="(\w+)"', body):
            mime = self.items[i]["mime"]
            if "item:Categories" in body:
                out += (
                    f'<m:GetItemResponseMessage {OK}<m:Items><t:Message><t:ItemId Id="{i}"/>'
                    f"{self.marks(self.items[i])}</t:Message></m:Items></m:GetItemResponseMessage>"
                )
                continue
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
        if "<m:CalendarView" in body:
            return self.view(body)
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
        if "item:Categories" in body:
            for part in body.split("<t:ItemChange>")[1:]:
                i = re.search(r'<t:ItemId Id="(\w+)"', part)[1]
                self.items[i]["cats"] = [unescape(c) for c in re.findall(r"<t:String>(.*?)<", part)]
                self.log.append((self.items[i]["folder"], i))
            if self.fault == "lose-after":
                raise ConnectionError
            return "".join(
                f'<m:UpdateItemResponseMessage {OK}<t:ItemId Id="{i}"/></m:UpdateItemResponseMessage>' for i in ids
            )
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

    def MoveItem(self, body):
        dst = re.search(r'<m:ToFolderId><t:FolderId Id="(.*?)"', body)[1]
        ids = re.findall(r'<t:ItemId Id="(\w+)"', body)
        new = [self.add(dst, self.items[i]["mime"]) for i in ids]
        for i in ids:
            self.items[i]["gone"] = True
            self.log.append((self.items[i]["folder"], i))
        return "".join(
            f'<m:MoveItemResponseMessage {OK}<t:ItemId Id="{i}"/></m:MoveItemResponseMessage>' for i in new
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

    def stream(self):
        self.send_response(200)
        self.send_header("Transfer-Encoding", "chunked")
        self.end_headers()
        EX.streams += 1
        try:
            while True:
                hit = EX.push.wait(0.2)
                EX.push.clear()
                for x in ("<t:NewMailEvent><t:TimeS", "tamp>x</t:TimeStamp>") if hit else ("<m:OK/>",):
                    self.wfile.write(f"{len(x):x}\r\n{x}\r\n".encode())
                    self.wfile.flush()
        except OSError:
            self.close_connection = True
        finally:
            EX.streams -= 1

    def do_POST(self):
        body = self.rfile.read(int(self.headers.get("Content-Length") or 0)).decode()
        auth = self.headers.get("Authorization", "")
        kind = base64.b64decode(auth[5:])[8] if auth.startswith("NTLM ") else 0
        if kind == 3:
            EX.logins += 1
        if EX.fault == "unchallenged":
            return self.reply(401, headers=[("WWW-Authenticate", "NTLM")])
        if EX.fault == "401" and kind == 3:
            return self.reply(401, headers=[("WWW-Authenticate", "NTLM")])
        if kind == 3:
            self.authed = True
        if not self.authed:
            value = f"NTLM {CHALLENGE}" if kind == 1 else "NTLM"
            return self.reply(401, headers=[("WWW-Authenticate", value)])
        if "<m:GetStreamingEvents>" in body:
            return self.stream()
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
        for _ in range(3):
            with socket.create_server(("127.0.0.1", 0)) as s:
                ports.append(s.getsockname()[1])
        self.imap_port, self.smtp_port, self.dav_port = ports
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
            EWSBRIDGE_CALDAV=f"127.0.0.1:{ports[2]}",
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

    def dav(self, method, path, body=None, password=TOKEN, **headers):
        c = http.client.HTTPConnection("127.0.0.1", self.dav_port, timeout=60)
        if password:
            headers["Authorization"] = "Basic " + base64.b64encode(f"x:{password}".encode()).decode()
        c.request(method, path, body, headers)
        r = c.getresponse()
        data = r.read().decode()
        c.close()
        return r.status, r.headers, data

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
    case("per-recipient copies are refused", mail(5, to=f"{A}, {B}", extra="X-Mailer: Mailspring\r\nDate: x\r\n"), [A], 550, [])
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


def login_recovery(binary, tmp):
    print("# login recovery")
    notes = f"{tmp}/notes"

    def said():
        return open(notes).read() if os.path.exists(notes) else ""

    def until(f, seconds=10):
        end = time.time() + seconds
        while time.time() < end and not f():
            time.sleep(0.05)
        return f()

    def fresh(retry):
        open(notes, "w").close()
        EX.fault = None
        b = Bridge(binary, tmp, PORT, write="INBOX")
        b.stop()
        b.env["EWSBRIDGE_TEST_LOGIN_RETRY"] = retry
        b.start()
        return b, f"{b.data}/login-blocked"

    def reject(b):
        EX.fault, EX.logins = "401", 0
        EX.calls.clear()
        b.send(mail(900), [A])

    b, block = fresh("3,3")
    b.imap().logout()
    reject(b)
    first = EX.logins
    th = [threading.Thread(target=b.send, args=(mail(901 + i), [A])) for i in range(5)]
    [t.start() for t in th]
    [t.join() for t in th]
    check("one rejection, and clients cannot add another", first == 1 and EX.logins == 1, EX.logins)
    check("pause is notified", until(lambda: "normal ewsbridge Exchange rejected" in said()), said())
    check("second attempt", until(lambda: EX.logins == 2), EX.logins)
    check("still blocked", os.path.exists(block) and not EX.calls, EX.calls)
    EX.fault = None
    check("last attempt unblocks", until(lambda: not os.path.exists(block)) and EX.logins == 3, EX.logins)
    check("recovery sends a single read", EX.calls == ["GetFolder"], EX.calls)
    check("and is notified", until(lambda: "no longer blocked" in said()), said())
    EX.delivered.clear()
    check("sending works again", b.send(mail(910), [A]) == 250 and len(EX.delivered) == 1)
    b.stop()

    b, block = fresh("1,1")
    b.imap().logout()
    reject(b)
    check("gives up after two more attempts", until(lambda: "critical" in said()) and EX.logins == 3, EX.logins)
    time.sleep(3)
    check("and stays blocked", EX.logins == 3 and os.path.exists(block), EX.logins)
    os.remove(block)
    until(lambda: "no longer blocked" in said())
    EX.logins = 0
    b.send(mail(911), [A])
    time.sleep(4)
    check("no recovery when it failed ever since", EX.logins == 1 and os.path.exists(block), EX.logins)
    b.stop()
    EX.fault, EX.logins = None, 0
    b.start()
    time.sleep(4)
    check("no recovery for a block from before startup", EX.logins == 0 and os.path.exists(block), EX.logins)
    b.stop()

    b, block = fresh("1,1")
    EX.fault, EX.logins = "unchallenged", 0
    EX.delivered.clear()
    code = b.send(mail(920), [A])
    check("401 without a challenge is temporary", code == 451 and EX.logins == 0, (code, EX.logins))
    check("and does not block", not os.path.exists(block) and "challenge=false" in b.logged(), b.logged())
    EX.fault = None
    check("then it is sent once", b.send(mail(920), [A]) == 250 and len(EX.delivered) == 1, EX.delivered)
    c = b.imap()
    c.select("INBOX")
    EX.fault = "unchallenged"
    try:
        c.list()
        check("IMAP closes the connection", False)
    except imaplib.IMAP4.abort:
        check("IMAP closes the connection", not os.path.exists(block))
    EX.fault = None
    check("and the next one works", b.imap().noop()[0] == "OK")
    reject(b)
    check("a rejected password still blocks", os.path.exists(block) and "challenge=true" in b.logged(), b.logged())
    EX.fault, EX.logins = "unchallenged", 0
    time.sleep(5)
    check("attempts without a login are not counted", os.path.exists(block) and EX.logins == 0 and "critical" not in said(), said())
    EX.fault = None
    check("so recovery still works", until(lambda: not os.path.exists(block)) and EX.logins == 1, EX.logins)
    b.stop()

    b, block = fresh("1,1")
    reject(b)
    time.sleep(4)
    check("a password that never worked is tried once", EX.logins == 1 and os.path.exists(block), EX.logins)
    check("and that is notified", "critical" in said(), said())
    EX.fault = None
    b.stop()


def merging(binary, tmp):
    print("# merged copies")
    EX.reset()
    b = Bridge(binary, tmp, PORT)
    b.stop()
    b.env["EWSBRIDGE_MERGE_COPIES"] = "true"
    b.start()
    mailer = "X-Mailer: Mailspring\r\nDate: Mon, 30 Nov 2026 10:00:00 +0000\r\n"

    def copy(i, rcpt, to=f"{A}, {B}", cc=C, extra=mailer):
        return b.send(mail(i, to=to, cc=cc, extra=extra, body=f"for {rcpt}"), rcpt if isinstance(rcpt, list) else [rcpt])

    def sent():
        return [d[0] for d in EX.delivered]

    codes = [copy(60, r) for r in (B, A, C)]
    check("copies become one message to everyone", codes == [250] * 3 and sent() == [[A, B, C]], (codes, sent()))
    check("with the first body and unchanged headers", b"for " + B.encode() in EX.delivered[0][1] and b"Bcc" not in EX.delivered[0][1])
    EX.delivered.clear()
    later = mailer.replace("10:00", "10:05")
    check("a later attempt is refused, not swallowed", copy(60, A, extra=later) == 554 and not sent())
    check("Bcc copies are refused", copy(61, "d@example.invalid") == 550 and not sent())
    check("other clients are still refused", copy(62, A, extra=later.replace("Mailspring", "Other")) == 550 and not sent())
    check("without a date too", copy(63, A, extra="X-Mailer: Mailspring\r\n") == 550 and not sent())
    check("several recipients are not a copy", copy(64, [A, B]) == 550 and not sent())
    twice = mailer + "X-Mailer: Mailspring\r\n"
    check("ambiguous headers are refused", copy(65, A, extra=twice) == 550 and not sent())
    check("a complete message is not affected", copy(66, [A, B, C]) == 250 and sent() == [[A, B, C]])
    EX.delivered.clear()
    EX.fault = "ErrorX"
    check("a rejected copy is reported", copy(67, A) == 554 and not sent())
    EX.fault = None
    check("and can be sent again", copy(67, A, extra=later) == 250 and sent() == [[A, B, C]], sent())
    EX.delivered.clear()
    EX.fault = "lose-after"
    codes = [copy(68, A), copy(68, B)]
    EX.fault = None
    check("response lost: still one message", codes == [250, 250] and sent() == [[A, B, C]], (codes, sent()))
    EX.delivered.clear()
    b.stop()
    b.start()
    check("merging survives a restart", copy(68, C) == 250 and not sent())
    check("addresses compare without case", copy(69, A.upper()) == 250 and sent() == [[A, B, C]], sent())
    b.stop()
    EX.reset()


def move_only(binary, tmp):
    print("# move-only folder")
    EX.reset()
    b = Bridge(binary, tmp, PORT, write="Trash")
    b.stop()
    b.env["EWSBRIDGE_MOVE_FROM"] = "Sent"
    b.start()
    ids = [EX.add("sentitems", mail(f"m{i}")) for i in range(3)]
    EX.items[ids[2]]["date"] = time.strftime("%Y-%m-%dT%H:%M:%SZ", time.gmtime(time.time() - 3000))
    other = EX.add("inbox", mail("m9"))
    c = b.imap()
    c.select("Sent")
    u = [x.decode() for x in c.uid("SEARCH", "ALL")[1][0].split()]
    writes = [op for op in EX.calls if op not in ("GetFolder", "FindFolder", "SyncFolderItems", "GetItem")]
    check("nothing was written yet", not writes, writes)
    EX.calls.clear()
    check("flags are refused", c.uid("STORE", u[0], "+FLAGS", "(\\Deleted)")[0] == "NO")
    check("keywords are refused", c.uid("STORE", u[0], "+FLAGS", "(Word)")[0] == "NO")
    check("expunge is refused", c.expunge()[0] == "NO" and c.uid("EXPUNGE", u[0])[0] == "NO")
    check("copying is refused", c.uid("COPY", u[0], "Trash")[0] == "NO")
    check("appending is refused", c.append("Sent", None, None, mail("m8"))[0] == "NO")
    check("recent messages stay", c.uid("MOVE", u[2], "Trash")[0] == "NO")
    check("also together with older ones", c.uid("MOVE", ",".join(u), "Trash")[0] == "NO")
    check("the destination must be writable", c.uid("MOVE", u[0], "INBOX")[0] == "NO")
    check("renaming and deleting are refused", c.rename("Sent", "x")[0] == "NO" and c.delete("Sent")[0] == "NO")
    read_only = ("GetFolder", "FindFolder", "SyncFolderItems", "GetItem", "Subscribe")
    check("none of these reached Exchange", all(x in read_only for x in EX.calls), EX.calls)
    check("an older message can be moved", c.uid("MOVE", u[0], "Trash")[0] == "OK" and EX.items[ids[0]].get("gone"))
    c.select("Sent", readonly=True)
    check("but not after EXAMINE", c.uid("MOVE", u[1], "Trash")[0] == "NO" and not EX.items[ids[1]].get("gone"))
    c.select("INBOX", readonly=True)
    n = c.uid("SEARCH", "ALL")[1][0].split()[-1].decode()
    check("other folders stay read-only", c.uid("MOVE", n, "Trash")[0] == "NO" and not EX.items[other].get("gone"))
    b.stop()
    EX.reset()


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


DAV, CAL = "{DAV:}", "{urn:ietf:params:xml:ns:caldav}"


def calendar(b):
    print("# calendar")
    EX.reset()
    EX.events = {
        "e+1": dict(key="k1", UID="uid-1", Subject="A, <b>", Start="2026-03-01T09:00:00Z", End="2026-03-01T10:00:00Z"),
        "e/2": dict(key="k2", UID="uid-2", Subject="day", IsAllDayEvent="true", Start="2026-06-01T00:00:00Z", End="2026-06-02T00:00:00Z"),
        "o1": dict(key="k3", UID="s", CalendarItemType="Occurrence", Start="2026-03-02T09:00:00Z", End="2026-03-02T10:00:00Z"),
        "o2": dict(key="k3", UID="s", CalendarItemType="Exception", OriginalStart="2026-03-09T09:00:00Z", Start="2026-03-10T09:00:00Z", End="2026-03-10T10:00:00Z"),
    }

    EX.events["r1"] = dict(
        key="k4", UID="s", RecurrenceId="2026-03-16T09:00:00Z", Start="2026-03-16T09:00:00Z", End="2026-03-16T10:00:00Z"
    )

    def hrefs(x):
        return {r.find(DAV + "href").text: r for r in ET.fromstring(x).findall(DAV + "response")}

    code, head, _ = b.dav("GET", "/.well-known/caldav", password=None)
    where = head["Location"]
    check("discovery without a password stays on loopback", (code, where) == (302, f"http://127.0.0.1:{b.dav_port}/"))
    calls = len(EX.calls)
    for name, pw in (("no", None), ("a wrong", "1" * 48), ("an empty", ":")):
        code, head, _ = b.dav("PROPFIND", "/calendars/", "<x/>", pw, Depth="1")
        check(f"{name} password is refused", code == 401 and "Basic" in head["WWW-Authenticate"], code)
    for m, path in (("OPTIONS", "/"), ("PROPFIND", "/calendars/"), ("GET", "/calendars/eA/eA.ics"), ("GET", "/x")):
        check(f"{m} {path} without a body needs the password too", b.dav(m, path, password=None)[0] == 401)
    check("and Exchange is not contacted", len(EX.calls) == calls)

    ask = '<d:propfind xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop>{}</d:prop></d:propfind>'
    x = b.dav("PROPFIND", "/", ask.format("<d:current-user-principal/>"), Depth="0")[2]
    check("principal", ET.fromstring(x).find(f".//{DAV}current-user-principal/{DAV}href").text == "/principal/", x)
    x = b.dav("PROPFIND", "/principal/", ask.format("<c:calendar-home-set/>"), Depth="0")[2]
    check("home", ET.fromstring(x).find(f".//{CAL}calendar-home-set/{DAV}href").text == "/calendars/", x)

    props = "<d:resourcetype/><d:displayname/><c:supported-calendar-component-set/><d:current-user-privilege-set/>"
    props += '<s:getctag xmlns:s="http://calendarserver.org/ns/"/><d:nonsense/>'

    def home():
        x = b.dav("PROPFIND", "/calendars/", ask.format(props), Depth="1")[2]
        return {k: v for k, v in hrefs(x).items() if v.find(f".//{CAL}calendar") is not None}

    cals = home()
    check("calendars in the trash are hidden", len(cals) == 1, list(cals))
    cal, r = cals.popitem()
    check("display name", r.find(f".//{DAV}displayname").text == "cal+/1 & co")
    rights = [p.tag for p in r.iter(DAV + "privilege") for p in p]
    check("read is the only privilege", rights == [DAV + "read"], rights)
    status = {p.find(DAV + "status").text[9:12]: [x.tag for x in p.find(DAV + "prop")] for p in r.findall(DAV + "propstat")}
    check("unknown properties are 404", status.get("404") == [DAV + "nonsense"], status)
    ctag = "{http://calendarserver.org/ns/}getctag"
    before = r.find(f".//{ctag}").text
    same = home()[cal].find(f".//{ctag}").text
    EX.version += 1
    check("ctag follows changes", before == same != home()[cal].find(f".//{ctag}").text)

    def query(start, end, data="", comp="VEVENT", extra=""):
        return b.dav(
            "REPORT",
            cal,
            '<c:calendar-query xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav">'
            f'<d:prop><d:getetag/>{data}</d:prop><c:filter><c:comp-filter name="VCALENDAR">'
            f'<c:comp-filter name="{comp}"><c:time-range start="{start}" end="{end}"/>{extra}</c:comp-filter>'
            "</c:comp-filter></c:filter></c:calendar-query>",
            Depth="1",
        )

    year = ("20260101T000000Z", "20270101T000000Z")
    listed = hrefs(query(*year)[2])
    check("query lists every occurrence once", len(listed) == 5, list(listed))
    check("query honors the range", len(hrefs(query("20260301T000000Z", "20260303T000000Z")[2])) == 2)
    EX.limit = 2
    check("a truncated view is split", set(hrefs(query(*year)[2])) == set(listed))
    EX.limit = 1000
    EX.calls.clear()
    EX.fault = "view"
    code, _, x = query(*year)
    check("a partial failure is an error, not a short list", code == 502 and not x, (code, x))
    EX.fault = None
    EX.down = True
    code, head, _ = query(*year)
    check("an outage is 503", code == 503 and head["Retry-After"])
    EX.down = False
    check("other components are empty", not hrefs(query(*year, comp="VTODO")[2]))
    check("unsupported filters are refused", query(*year, extra="<c:prop-filter name='X'/>")[0] == 403)
    check("huge ranges are refused", query("19700101T000000Z", "20700101T000000Z")[0] == 403)
    check("bad ranges are refused", query("x", "y")[0] == 400 and query(*year[::-1])[0] == 403)

    def multiget(*paths):
        x = b.dav(
            "REPORT",
            cal,
            '<c:calendar-multiget xmlns:d="DAV:" xmlns:c="urn:ietf:params:xml:ns:caldav"><d:prop><d:getetag/>'
            f"<c:calendar-data/></d:prop>{''.join(f'<d:href>{p}</d:href>' for p in paths)}</c:calendar-multiget>",
        )[2]
        return hrefs(x)

    EX.add("INBOX", mail(1))
    secret = base64.urlsafe_b64encode(b"item0").decode().rstrip("=")
    first = list(listed)[0].rsplit("/")[-1]
    got = multiget(*listed, cal + "eHg.ics", cal + secret + ".ics", "/calendars/eA/" + first, "/nonsense")
    data = [r.findtext(f".//{CAL}calendar-data") for r in got.values()]
    found = [x for x in data if x]
    check("multiget answers every href", len(got) == 9 and len(found) == 5, list(got))
    check("a mail item is not served", "hello" not in str(data) and got[cal + secret + ".ics"].findtext(DAV + "status"))
    etags = all(got[h].findtext(f".//{DAV}getetag") == r.findtext(f".//{DAV}getetag") for h, r in listed.items())
    check("etags agree", etags)
    uids = sorted(re.search(r"UID:(.*)", x.replace("\r", ""))[1] for x in found)
    check("UIDs", uids == ["s-20260302T090000Z", "s-20260309T090000Z", "s-20260316T090000Z", "uid-1", "uid-2"], uids)
    text = "".join(found)
    check("text is escaped", "SUMMARY:A\\, <b>" in text, text)
    check("all-day event", "DTSTART;VALUE=DATE:20260601" in text and "DTEND;VALUE=DATE:20260602" in text, text)
    check("query can return data", query(*year, data="<c:calendar-data/>")[2].count("BEGIN:VEVENT") == 5)
    path = next(h for h, r in got.items() if "uid-1" in (r.findtext(f".//{CAL}calendar-data") or ""))
    code, head, x = b.dav("GET", path)
    etag = listed[path].findtext(f".//{DAV}getetag")
    check("GET", code == 200 and "BEGIN:VEVENT" in x and head["ETag"] == etag, code)
    EX.events["e+1"]["key"] = "changed"
    check("etag follows changes", b.dav("GET", path)[1]["ETag"] != etag)

    EX.calls.clear()
    for m in ("PUT", "DELETE", "POST", "PROPPATCH", "MKCALENDAR", "MOVE", "COPY", "LOCK"):
        check(f"{m} is refused", b.dav(m, path, "x")[0] == 403 and b.dav(m, cal, "x")[0] == 403)
    check("writes never reach Exchange", EX.calls == [], EX.calls)
    sync = '<d:sync-collection xmlns:d="DAV:"><d:sync-token/><d:prop/></d:sync-collection>'
    check("sync-collection is refused", b.dav("REPORT", cal, sync)[0] == 403)
    check("broken XML is refused", b.dav("PROPFIND", cal, "<d:x")[0] == 400)

    def raw(x):
        with socket.create_connection(("127.0.0.1", b.dav_port), 10) as s:
            try:
                s.sendall(x)
                s.shutdown(socket.SHUT_WR)
            except OSError:
                return b""
            try:
                return b"".join(iter(lambda: s.recv(4096), b"")).split(b"\r\n")[0][9:12]
            except ConnectionResetError:
                return b""

    check("a large body is refused", raw(b"PUT / HTTP/1.1\r\nContent-Length: 99999999\r\n\r\n") == b"413")
    check("no body is read before the password", raw(b"PUT / HTTP/1.1\r\nContent-Length: 10\r\n\r\n") == b"401")
    check("chunked is refused", raw(b"PUT / HTTP/1.1\r\nTransfer-Encoding: chunked\r\n\r\n") == b"411")
    twice = b"GET / HTTP/1.1\r\nContent-Length: 1\r\nContent-Length: 2\r\n\r\n"
    check("ambiguous lengths are refused", raw(twice) == b"400")
    check("an endless header is dropped", raw(b"GET / HTTP/1.1\r\nX: " + b"a" * 70000) == b"")
    check("still alive", b.dav("OPTIONS", "/")[0] == 200)
    check("no event text in the log", "SUMMARY" not in b.logged() and "uid-1" not in b.logged())
    EX.reset()


def flags(b):
    print("# keywords and structure cache")
    EX.fault = None
    i = EX.add("inbox", mail("k1"))
    EX.items[i].update(cats=["Work", "Two words", "Junk"], draft=False, verb=104)
    d = EX.add("inbox", mail("k2"))
    EX.items[d]["draft"] = True
    c = b.imap()
    c.select("INBOX")
    uids = [u.decode() for u in c.uid("SEARCH", "ALL")[1][0].split()[-2:]]

    def got(u):
        return set(re.search(rb"FLAGS \((.*?)\)", c.uid("FETCH", u, "(FLAGS)")[1][0])[1].decode().split())

    check("categories, forwarded and draft are shown", (got(uids[0]), got(uids[1])) == ({"Work", "$Forwarded"}, {"\\Draft"}), (got(uids[0]), got(uids[1])))
    c.uid("STORE", uids[0], "+FLAGS", "(Later NonJunk $label1 work)")
    check("a keyword is added, client markers and duplicates are not", EX.items[i]["cats"] == ["Work", "Two words", "Junk", "Later"], EX.items[i]["cats"])
    c.uid("STORE", uids[0], "-FLAGS", "(WORK)")
    check("a keyword is removed", EX.items[i]["cats"] == ["Two words", "Junk", "Later"], EX.items[i]["cats"])
    EX.items[i]["cats"].append("Elsewhere")
    c.uid("STORE", uids[0], "+FLAGS", "(More)")
    check("concurrent changes survive", EX.items[i]["cats"] == ["Two words", "Junk", "Later", "Elsewhere", "More"])
    EX.fault = "lose-after"
    r = c.uid("STORE", uids[0], "FLAGS", "(Only)")[0]
    EX.fault = None
    check("replacing keeps what IMAP cannot show", r == "OK" and EX.items[i]["cats"] == ["Two words", "Junk", "Only"], (r, EX.items[i]["cats"]))
    check("search by keyword", c.uid("SEARCH", "KEYWORD only")[1][0].decode() == uids[0])
    check("search is exact", not c.uid("SEARCH", "KEYWORD Onl")[1][0])
    check("search drafts", uids[1] in c.uid("SEARCH", "DRAFT")[1][0].decode().split())
    EX.calls.clear()
    c.uid("STORE", uids[0], "+FLAGS", "(Only)")
    check("an unchanged keyword writes nothing", "UpdateItem" not in EX.calls, EX.calls)
    c.select("Drafts", readonly=True)
    c.select("INBOX")
    first = c.uid("FETCH", uids[0], "(BODYSTRUCTURE)")[1]
    for f in os.listdir(f"{b.data}/cache"):
        os.remove(f"{b.data}/cache/{f}")
    EX.calls.clear()
    again = c.uid("FETCH", uids[0], "(BODYSTRUCTURE)")[1]
    check("BODYSTRUCTURE is kept without the body", first == again and "GetItem" not in EX.calls, EX.calls)
    both = c.uid("FETCH", uids[0], "(BODY BODYSTRUCTURE BODY.PEEK[1])")[1]
    check("and combines with parts", b"hello" in both[0][1] and b"BODYSTRUCTURE" in both[0][0], both)


def push(b):
    print("# notifications")
    c = b.imap()
    c.select("INBOX")

    def idle(act, limit):
        c.send(b"x IDLE\r\n")
        c.readline()
        act()
        c.sock.settimeout(limit)
        t = time.time()
        line = b""
        try:
            line = c.readline()
        except TimeoutError:
            pass
        c.sock.settimeout(60)
        return line, time.time() - t

    def arrive():
        end = time.time() + 10
        while not EX.streams and time.time() < end:
            time.sleep(0.05)
        time.sleep(1.5)
        EX.add("inbox", mail("push"))
        EX.push.set()

    line, t = idle(arrive, 10)
    check("new mail arrives at once", b"EXISTS" in line and t < 5, (line, t, EX.streams))
    c.sock.shutdown(socket.SHUT_RDWR)
    end = time.time() + 10
    while EX.streams and time.time() < end:
        time.sleep(0.1)
    check("the stream ends with the session", EX.streams == 0)


def moves(b):
    print("# renaming and deleting folders")
    c = b.imap()
    c.create("one")
    check("rename needs both names allowed", c.rename("one", "other")[0] == "NO" and "other" not in EX.extra.values())
    EX.fault = "lose-after"
    r = c.rename("one", "two")[0]
    EX.fault = None
    check("rename, response lost", r == "OK" and "two" in EX.extra.values() and "one" not in EX.extra.values(), r)
    check("special folders are refused", c.delete("INBOX")[0] == "NO" and c.rename("Trash", "two")[0] == "NO")
    i = next(k for k, v in EX.extra.items() if v == "two")
    EX.fault = "lose-before"
    try:
        r = c.delete("two")[0]
    except imaplib.IMAP4.abort:
        r = "abort"
    EX.fault = None
    check("a failed delete is not reported as done", r != "OK" and i not in EX.parents, r)
    c = b.imap()
    r = c.delete("two")
    check("delete moves to the trash", r[0] == "OK" and EX.parents.get(i) == "deleteditems", r)
    check("but never out of it", c.delete("Trash/two")[0] == "NO" and "DeleteFolder" not in EX.calls)
    EX.extra["kid"] = "kid"
    c.create("one")
    EX.parents["kid"] = next(k for k, v in EX.extra.items() if v == "one")
    check("a folder with subfolders is refused", c.delete("one")[0] == "NO")


def main(binary):
    global PORT
    binary = os.path.abspath(binary)
    with tempfile.TemporaryDirectory(prefix="ewsbridge-mock-") as tmp:
        os.mkdir(f"{tmp}/bin")
        with open(f"{tmp}/bin/secret-tool", "w") as f:
            f.write(f'#!/bin/sh\n[ "$5" = imap ] && printf {TOKEN} || printf password\n')
        os.chmod(f"{tmp}/bin/secret-tool", 0o755)
        with open(f"{tmp}/bin/security", "w") as f:
            f.write(f'#!/bin/sh\n[ "$5" = imap ] && printf {TOKEN} | base64 || printf password | base64\n')
        os.chmod(f"{tmp}/bin/security", 0o755)
        with open(f"{tmp}/bin/osascript", "w") as f:
            f.write(f'#!/bin/sh\nfor x; do :; done\ncase $x in *stopped*) u=critical;; *) u=normal;; esac\necho "$u ewsbridge $x" >> {tmp}/notes\n')
        os.chmod(f"{tmp}/bin/osascript", 0o755)
        with open(f"{tmp}/bin/notify-send", "w") as f:
            f.write(f'#!/bin/sh\nshift 2\necho "$@" >> {tmp}/notes\n')
        os.chmod(f"{tmp}/bin/notify-send", 0o755)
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
        b = Bridge(binary, tmp, PORT, write="INBOX,Trash,Ünï,one,two,Trash/two")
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
            flags(b)
            push(b)
            moves(b)
            calendar(b)
            merging(binary, tmp)
            move_only(binary, tmp)
            disabled(binary, tmp)
            outage(binary, tmp)
            login_recovery(binary, tmp)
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
