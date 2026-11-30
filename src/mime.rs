use crate::{
    ews::{Addr, Meta},
    proto::{self, quote},
};
use mail_parser::{Address, MessageParser};
use std::ops::Range;

const MAX_DEPTH: usize = 20;
const MAX_PARTS: usize = 2000;

type Params = Vec<(String, String)>;

#[derive(Debug)]
pub struct Part {
    head: Range<usize>,
    body: Range<usize>,
    main: String,
    sub: String,
    params: Params,
    id: String,
    description: String,
    encoding: String,
    disposition: Option<(String, Params)>,
    kids: Vec<Part>,
}

fn header_end(b: &[u8]) -> (usize, usize) {
    let mut i = 0;
    while i < b.len() {
        let e = b[i..]
            .iter()
            .position(|c| *c == b'\n')
            .map_or(b.len(), |p| i + p + 1);
        if matches!(&b[i..e], b"\r\n" | b"\n") {
            return (e, e);
        }
        i = e;
    }
    (b.len(), b.len())
}

fn unfold(h: &[u8]) -> Vec<(String, String)> {
    let text = String::from_utf8_lossy(h);
    let mut v: Vec<(String, String)> = Vec::new();
    for l in text.lines() {
        if l.starts_with([' ', '\t']) {
            if let Some(last) = v.last_mut() {
                last.1.push(' ');
                last.1.push_str(l.trim());
            }
        } else if let Some((k, x)) = l.split_once(':') {
            v.push((k.trim().to_ascii_lowercase(), x.trim().to_string()));
        }
    }
    v
}

fn params(s: &str) -> (String, Params) {
    let (mut items, mut cur, mut q, mut esc) = (Vec::new(), String::new(), false, false);
    for c in s.chars() {
        if esc {
            cur.push(c);
            esc = false;
        } else if q && c == '\\' {
            esc = true;
        } else if c == '"' {
            q = !q;
        } else if c == ';' && !q {
            items.push(std::mem::take(&mut cur));
        } else {
            cur.push(c);
        }
    }
    items.push(cur);
    let mut it = items.into_iter();
    let value = it.next().unwrap_or_default().trim().to_string();
    let p = it
        .filter_map(|x| {
            x.split_once('=')
                .map(|(k, v)| (k.trim().to_ascii_uppercase(), v.trim().to_string()))
        })
        .filter(|p| !p.0.is_empty())
        .collect();
    (value, p)
}

fn split(b: &[u8], r: Range<usize>, boundary: &str) -> Vec<Range<usize>> {
    let delim = format!("--{boundary}").into_bytes();
    let (mut v, mut start, mut i) = (Vec::new(), None, r.start);
    while i < r.end {
        let e = b[i..r.end]
            .iter()
            .position(|c| *c == b'\n')
            .map_or(r.end, |p| i + p + 1);
        if let Some(rest) = b[i..e].strip_prefix(&delim[..]) {
            let close = rest.starts_with(b"--");
            let tail = if close { &rest[2..] } else { rest };
            if tail.iter().all(u8::is_ascii_whitespace) {
                if let Some(s) = start.take() {
                    let mut end = i;
                    if end > s && b[end - 1] == b'\n' {
                        end -= 1;
                        if end > s && b[end - 1] == b'\r' {
                            end -= 1;
                        }
                    }
                    v.push(s..end);
                }
                if close {
                    return v;
                }
                start = Some(e);
            }
        }
        i = e;
    }
    if let Some(s) = start {
        v.push(s..r.end);
    }
    v
}

impl Part {
    pub fn parse(b: &[u8]) -> Part {
        Self::node(b, 0..b.len(), 0, &mut 0, false)
    }

    fn node(b: &[u8], r: Range<usize>, depth: usize, count: &mut usize, digest: bool) -> Part {
        *count += 1;
        let (he, bs) = header_end(&b[r.clone()]);
        let (head, body) = (r.start..r.start + he, r.start + bs..r.end);
        let h = unfold(&b[head.clone()]);
        let get = |k: &str| {
            h.iter()
                .find(|x| x.0 == k)
                .map(|x| x.1.clone())
                .unwrap_or_default()
        };
        let (ct, mut params_) = params(&get("content-type"));
        let (main, sub) = match ct.split_once('/') {
            Some((m, s)) if !m.trim().is_empty() && !s.trim().is_empty() => {
                (m.trim().to_ascii_uppercase(), s.trim().to_ascii_uppercase())
            }
            _ if digest => ("MESSAGE".into(), "RFC822".into()),
            _ => {
                if params_.is_empty() {
                    params_.push(("CHARSET".into(), "us-ascii".into()));
                }
                ("TEXT".into(), "PLAIN".into())
            }
        };
        let disposition = Some(params(&get("content-disposition"))).filter(|d| !d.0.is_empty());
        let encoding = get("content-transfer-encoding");
        let encoding = if encoding.is_empty() {
            "7bit".into()
        } else {
            encoding
        };
        let mut p = Part {
            head,
            body,
            main,
            sub,
            params: params_,
            id: get("content-id"),
            description: get("content-description"),
            encoding,
            disposition,
            kids: Vec::new(),
        };
        if depth < MAX_DEPTH {
            if p.main == "MULTIPART" {
                if let Some((_, bd)) = p.params.iter().find(|x| x.0 == "BOUNDARY") {
                    for k in split(b, p.body.clone(), bd) {
                        if *count >= MAX_PARTS {
                            break;
                        }
                        p.kids.push(Self::node(b, k, depth + 1, count, p.sub == "DIGEST"));
                    }
                }
            } else if p.is_message() && *count < MAX_PARTS {
                p.kids
                    .push(Self::node(b, p.body.clone(), depth + 1, count, false));
            }
        }
        if p.main == "MULTIPART" && p.kids.is_empty() {
            (p.main, p.sub, p.params) = ("TEXT".into(), "PLAIN".into(), Vec::new());
        }
        if p.main == "MESSAGE" && p.sub == "RFC822" && p.kids.is_empty() {
            (p.main, p.sub) = ("APPLICATION".into(), "OCTET-STREAM".into());
        }
        p
    }

    fn is_message(&self) -> bool {
        self.main == "MESSAGE"
            && self.sub == "RFC822"
            && matches!(
                self.encoding.to_ascii_lowercase().as_str(),
                "7bit" | "8bit" | "binary"
            )
    }

    fn multi(&self) -> bool {
        self.main == "MULTIPART"
    }

    pub fn structure(&self, b: &[u8], ext: bool) -> String {
        let plist = |p: &Params| {
            if p.is_empty() {
                return "NIL".to_string();
            }
            let v: Vec<String> = p
                .iter()
                .map(|(k, v)| format!("{} {}", string(k), string(v)))
                .collect();
            format!("({})", v.join(" "))
        };
        let disp = match &self.disposition {
            Some((d, p)) => format!("({} {})", string(d), plist(p)),
            None => "NIL".into(),
        };
        if self.multi() {
            let kids: String = self.kids.iter().map(|k| k.structure(b, ext)).collect();
            let tail = if ext {
                format!(" {} {disp} NIL NIL", plist(&self.params))
            } else {
                String::new()
            };
            return format!("({kids} {}{tail})", string(&self.sub));
        }
        let body = &b[self.body.clone()];
        let lines = body.iter().filter(|c| **c == b'\n').count();
        let mut o = format!(
            "({} {} {} {} {} {} {}",
            string(&self.main),
            string(&self.sub),
            plist(&self.params),
            quote(&self.id),
            quote(&self.description),
            string(&self.encoding),
            body.len()
        );
        if let (true, Some(k)) = (self.is_message(), self.kids.first()) {
            let env = proto::envelope(&meta(&b[k.head.clone()]));
            o += &format!(" {env} {} {lines}", k.structure(b, ext));
        } else if self.main == "TEXT" {
            o += &format!(" {lines}");
        }
        if ext {
            o += &format!(" NIL {disp} NIL NIL");
        }
        o + ")"
    }

    pub fn section<'a>(&self, b: &'a [u8], spec: &str) -> Option<&'a [u8]> {
        let mut cur = self;
        let mut container = self;
        let mut it = spec.split('.').peekable();
        let mut first = true;
        while let Some(n) = it.peek().and_then(|x| x.parse::<usize>().ok()) {
            it.next();
            if !first {
                container = if cur.is_message() { cur.kids.first()? } else { cur };
            }
            cur = if container.multi() {
                container.kids.get(n.checked_sub(1)?)?
            } else if n == 1 && (first || cur.is_message()) {
                container
            } else {
                return None;
            };
            first = false;
        }
        let rest: Vec<&str> = it.collect();
        let msg = |c: &'_ Part| {
            if c.is_message() {
                c.kids.first().map(|k| (k.head.clone(), k.body.clone()))
            } else {
                None
            }
        };
        let r = match rest.as_slice() {
            [] if !first => cur.body.clone(),
            ["MIME"] if !first => cur.head.clone(),
            ["HEADER"] if first => self.head.clone(),
            ["TEXT"] if first => self.body.clone(),
            ["HEADER"] => msg(cur)?.0,
            ["TEXT"] => msg(cur)?.1,
            _ => return None,
        };
        Some(&b[r])
    }
}

fn string(s: &str) -> String {
    proto::qstr(&proto::word(s))
}

fn addrs(a: Option<&Address>) -> Vec<Addr> {
    a.map(|a| {
        a.iter()
            .filter_map(|x| {
                Some(Addr {
                    name: x.name().unwrap_or("").into(),
                    email: x.address()?.into(),
                })
            })
            .collect()
    })
    .unwrap_or_default()
}

pub fn meta(head: &[u8]) -> Meta {
    let Some(m) = MessageParser::default().parse_headers(head) else {
        return Meta::default();
    };
    let id = |h: &str| m.header_raw(h).unwrap_or("").trim().to_string();
    Meta {
        subject: m.subject().unwrap_or("").into(),
        sent: m.date().map(|d| d.to_rfc3339()).unwrap_or_default(),
        from: addrs(m.from()),
        sender: addrs(m.sender()),
        reply_to: addrs(m.reply_to()),
        to: addrs(m.to()),
        cc: addrs(m.cc()),
        message_id: id("Message-ID"),
        in_reply_to: id("In-Reply-To"),
        ..Default::default()
    }
}

pub struct Outgoing {
    pub mime: Vec<u8>,
    pub message_id: String,
    pub rcpt: Vec<String>,
    /// Identifies one composition when the client sends a copy of it per recipient.
    pub merged: Option<String>,
}

#[cfg(any(test, fuzzing))]
pub fn outgoing(raw: &[u8], rcpt: &[String]) -> Result<Outgoing, String> {
    prepare(raw, rcpt, false)
}

pub fn prepare(raw: &[u8], rcpt: &[String], merge: bool) -> Result<Outgoing, String> {
    let (he, bs) = header_end(raw);
    let mut head: Vec<u8> = Vec::new();
    let mut skip = false;
    for l in raw[..he].split_inclusive(|c| *c == b'\n') {
        if matches!(l, b"\r\n" | b"\n") {
            break;
        }
        if !l.starts_with(b" ") && !l.starts_with(b"\t") {
            let name = String::from_utf8_lossy(l.split(|c| *c == b':').next().unwrap_or(b""))
                .trim()
                .to_ascii_lowercase();
            if name.starts_with("resent-") {
                return Err("redirected (Resent-*) messages are not supported".into());
            }
            skip = matches!(name.as_str(), "bcc" | "return-path");
        }
        if !skip {
            head.extend_from_slice(l);
        }
    }
    if !head.ends_with(b"\n") {
        head.extend_from_slice(b"\r\n");
    }
    let fields = unfold(&head);
    for k in ["to", "cc", "from", "message-id"] {
        if fields.iter().filter(|n| n.0 == k).count() > 1 {
            return Err(format!("duplicate {k} header"));
        }
    }
    let m = MessageParser::default()
        .parse_headers(&head[..])
        .ok_or("unreadable headers")?;
    let mut listed = Vec::new();
    for a in [m.to(), m.cc()].into_iter().flatten() {
        for x in a.iter() {
            match x.address() {
                Some(e) if valid(e) => listed.push(e.to_ascii_lowercase()),
                _ => return Err("a To or Cc address cannot be read".into()),
            }
        }
    }
    let want: Vec<String> = rcpt.iter().map(|r| r.to_ascii_lowercase()).collect();
    let mut rcpt = rcpt.to_vec();
    let mut want = want;
    let mut merged = None;
    let partial = listed.iter().any(|l| !want.contains(l));
    if let (true, true, [one]) = (merge, partial, &want[..]) {
        let get = |k: &str| {
            let mut v = fields.iter().filter(|h| h.0 == k).map(|h| h.1.as_str());
            v.next().filter(|_| v.next().is_none()).unwrap_or("")
        };
        if get("x-mailer") == "Mailspring" && !get("message-id").is_empty() && !get("date").is_empty() {
            if !listed.contains(one) {
                return Err(
                    "Bcc cannot be combined with open/link tracking; nothing was sent to this recipient"
                        .into(),
                );
            }
            merged = Some(get("date").to_string());
            rcpt = listed.clone();
            rcpt.sort();
            rcpt.dedup();
            want = rcpt.clone();
        }
    }
    if listed.iter().any(|l| !want.contains(l)) {
        return Err("To and Cc list someone this message is not addressed to; turn off open/link tracking in the mail client".into());
    }
    if addrs(m.from()).len() != 1 {
        return Err("exactly one From address is required".into());
    }
    let mut bcc: Vec<String> = Vec::new();
    for (r, w) in rcpt.iter().zip(&want) {
        if !listed.contains(w) && !bcc.iter().any(|b| b.eq_ignore_ascii_case(r)) {
            bcc.push(r.clone());
        }
    }
    let mut message_id = proto::message_id(&head).unwrap_or_default();
    let mut mime = Vec::with_capacity(raw.len() + 256);
    if message_id.is_empty() {
        message_id = format!(
            "<{}@ewsbridge.invalid>",
            crate::random_hex().map_err(|e| e.to_string())?
        );
        mime.extend(format!("Message-ID: {message_id}\r\n").bytes());
    }
    if !bcc.is_empty() {
        mime.extend(format!("Bcc: {}\r\n", bcc.join(",\r\n ")).bytes());
    }
    drop(m);
    mime.extend_from_slice(&head);
    mime.extend_from_slice(b"\r\n");
    mime.extend_from_slice(&raw[bs..]);
    Ok(Outgoing {
        mime,
        message_id,
        rcpt,
        merged,
    })
}

pub fn valid(e: &str) -> bool {
    e.is_ascii()
        && e.len() < 255
        && e.split_once('@')
            .is_some_and(|(l, d)| !l.is_empty() && !d.is_empty() && !d.contains('@'))
        && !e.chars().any(|c| c.is_control() || " ,;:<>()\"[]\\".contains(c))
}

#[cfg(test)]
mod tests {
    use super::*;

    const M: &str = "From: a@x.example\r\nTo: B <b@x.example>, \"C, D\" <c@x.example>\r\nCc: d@x.example\r\nMessage-ID: <1@x>\r\nBcc: e@x.example,\r\n f@x.example\r\nSubject: s\r\n\r\nhi\r\n.\r\n";

    fn r(v: &[&str]) -> Vec<String> {
        v.iter().map(|x| x.to_string()).collect()
    }

    #[test]
    fn recipients_must_match() {
        let all = ["b@x.example", "C@x.example", "d@x.example"];
        let o = outgoing(M.as_bytes(), &r(&all)).unwrap();
        let t = String::from_utf8(o.mime).unwrap();
        assert!(!t.contains("Bcc") && !t.contains("f@x") && t.ends_with("\r\n\r\nhi\r\n.\r\n"));
        assert_eq!(o.message_id, "<1@x>");
        let o = outgoing(
            M.as_bytes(),
            &r(&["b@x.example", "c@x.example", "d@x.example", "e@x.example"]),
        )
        .unwrap();
        assert!(
            String::from_utf8(o.mime)
                .unwrap()
                .starts_with("Bcc: e@x.example\r\nFrom:")
        );
        for i in 0..3 {
            let mut v = all.to_vec();
            v.remove(i);
            assert!(outgoing(M.as_bytes(), &r(&v)).is_err());
        }
    }

    #[test]
    fn suspicious_headers_are_refused() {
        for h in [
            "To: b@x.example\r\nTo: z@x.example",
            "To: b@x.example\r\nResent-To: z@x.example",
            "To: b@x.example, nonsense",
            "To: b@x.example\r\nFrom: z@x.example",
        ] {
            let m = format!("From: a@x.example\r\n{h}\r\n\r\nx");
            assert!(outgoing(m.as_bytes(), &r(&["b@x.example"])).is_err(), "{h}");
        }
        let m = "From: a@x.example\r\nTo: undisclosed-recipients:;\r\n\r\nx";
        let o = outgoing(m.as_bytes(), &r(&["b@x.example"])).unwrap();
        assert!(
            String::from_utf8(o.mime)
                .unwrap()
                .contains("Bcc: b@x.example\r\n")
        );
        assert!(o.message_id.ends_with("@ewsbridge.invalid>"));
    }

    #[test]
    fn sections() {
        let m = b"Content-Type: multipart/mixed; boundary=\"b\"\r\n\r\npre\r\n--b\r\n\r\none\r\n--b\r\nContent-Type: message/rfc822\r\n\r\nSubject: in\r\nContent-Type: multipart/alternative; boundary=c\r\n\r\n--c\r\nContent-Type: text/html\r\n\r\n<p>\r\n--c--\r\n\r\n--b\r\nContent-Type: message/rfc822\r\n\r\nSubject: plain\r\n\r\nz\r\n--b--\r\npost";
        let p = Part::parse(m);
        let s = |x: &str| p.section(m, x).map(|b| String::from_utf8_lossy(b).to_string());
        assert_eq!(s("1").unwrap(), "one");
        assert_eq!(s("1.MIME").unwrap(), "\r\n");
        assert_eq!(s("2.1").unwrap(), "<p>");
        assert_eq!(s("2.1.MIME").unwrap(), "Content-Type: text/html\r\n\r\n");
        assert!(s("2.HEADER").unwrap().starts_with("Subject: in\r\n"));
        assert_eq!(s("3.1").unwrap(), "z");
        assert_eq!(s("3.TEXT").unwrap(), "z");
        for bad in ["0", "4", "1.1", "2.2", "1.HEADER", "MIME", "x", "3.1.1"] {
            assert!(s(bad).is_none(), "{bad}");
        }
        assert!(p.structure(m, false).contains("\"MESSAGE\" \"RFC822\""));
    }

    #[test]
    fn hostile_input_terminates() {
        let mut m = String::new();
        for i in 0..200 {
            m += &format!("Content-Type: multipart/mixed; boundary=b{i}\r\n\r\n--b{i}\r\n");
        }
        Part::parse(m.as_bytes()).structure(m.as_bytes(), true);
        for s in [
            "",
            "\n",
            "Content-Type:",
            "Content-Type: multipart/mixed; boundary=",
            "Content-Type: message/rfc822\r\n\r\n",
            ":\r\n",
        ] {
            Part::parse(s.as_bytes()).structure(s.as_bytes(), true);
        }
    }
}
