use crate::ews::{Addr, Meta};
use base64::{Engine, engine::general_purpose::STANDARD};

pub fn word(s: &str) -> String {
    let s: String = s.chars().map(|c| if c.is_control() { ' ' } else { c }).collect();
    if s.is_ascii() {
        return s;
    }
    let mut v = Vec::new();
    let mut cur = String::new();
    for c in s.chars() {
        if cur.len() + c.len_utf8() > 42 {
            v.push(std::mem::take(&mut cur))
        }
        cur.push(c);
    }
    if !cur.is_empty() {
        v.push(cur)
    }
    v.iter()
        .map(|p| format!("=?UTF-8?B?{}?=", STANDARD.encode(p)))
        .collect::<Vec<_>>()
        .join(" ")
}

pub fn quote(s: &str) -> String {
    let w = word(s);
    if w.is_empty() {
        "NIL".into()
    } else {
        format!("\"{}\"", w.replace('\\', "\\\\").replace('"', "\\\""))
    }
}

pub fn qstr(s: &str) -> String {
    format!("\"{}\"", s.replace('\\', "\\\\").replace('"', "\\\""))
}

fn addrs(a: &[Addr]) -> String {
    if a.is_empty() {
        return "NIL".into();
    }
    let v: String = a
        .iter()
        .map(|x| {
            let (m, h) = x.email.split_once('@').unwrap_or((x.name.as_str(), "invalid"));
            format!("({} NIL {} {})", quote(&x.name), quote(m), quote(h))
        })
        .collect();
    format!("({v})")
}

struct Date<'a> {
    year: u32,
    month: usize,
    day: u32,
    time: &'a str,
    zone: String,
}

pub const MONTHS: [&str; 12] = [
    "Jan", "Feb", "Mar", "Apr", "May", "Jun", "Jul", "Aug", "Sep", "Oct", "Nov", "Dec",
];

fn date(iso: &str) -> Option<Date<'_>> {
    let num = |a: usize, b: usize| {
        let x = iso.get(a..b)?;
        x.bytes()
            .all(|c| c.is_ascii_digit())
            .then(|| x.parse::<u32>().ok())?
    };
    let sep = |i: usize, c: u8| iso.as_bytes().get(i) == Some(&c);
    if !(sep(4, b'-') && sep(7, b'-') && sep(10, b'T') && sep(13, b':') && sep(16, b':')) {
        return None;
    }
    let (year, month, day) = (num(0, 4)?, num(5, 7)? as usize, num(8, 10)?);
    let leap = year % 4 == 0 && (year % 100 != 0 || year % 400 == 0);
    let days = [
        31,
        if leap { 29 } else { 28 },
        31,
        30,
        31,
        30,
        31,
        31,
        30,
        31,
        30,
        31,
    ];
    let days = *days.get(month.checked_sub(1)?)?;
    if day == 0 || day > days || num(11, 13)? > 23 || num(14, 16)? > 59 || num(17, 19)? > 60 {
        return None;
    }
    let mut rest = iso.get(19..)?;
    if let Some(f) = rest.strip_prefix('.') {
        rest = f.trim_start_matches(|c: char| c.is_ascii_digit());
    }
    let zone = match rest.as_bytes() {
        b"Z" => "+0000".to_string(),
        [b'+' | b'-', a, b, b':', c, d] if [a, b, c, d].iter().all(|x| x.is_ascii_digit()) => {
            rest.replace(':', "")
        }
        _ => return None,
    };
    Some(Date {
        year,
        month,
        day,
        time: iso.get(11..19)?,
        zone,
    })
}

impl Date<'_> {
    fn weekday(&self) -> &'static str {
        const T: [u32; 12] = [0, 3, 2, 5, 0, 3, 5, 1, 4, 6, 2, 4];
        let y = if self.month < 3 {
            self.year.saturating_sub(1)
        } else {
            self.year
        };
        let d = (y + y / 4 - y / 100 + y / 400 + T[self.month - 1] + self.day) % 7;
        ["Sun", "Mon", "Tue", "Wed", "Thu", "Fri", "Sat"][d as usize]
    }
}

pub fn rfc2822(iso: &str) -> String {
    date(iso)
        .map(|d| {
            let m = MONTHS[d.month - 1];
            format!(
                "{}, {} {m} {:04} {} {}",
                d.weekday(),
                d.day,
                d.year,
                d.time,
                d.zone
            )
        })
        .unwrap_or_default()
}

pub fn internal(iso: &str) -> String {
    date(iso)
        .map(|d| {
            format!(
                "{:02}-{}-{:04} {} {}",
                d.day,
                MONTHS[d.month - 1],
                d.year,
                d.time,
                d.zone
            )
        })
        .unwrap_or_else(|| "01-Jan-1970 00:00:00 +0000".into())
}

pub fn envelope(m: &Meta) -> String {
    let or = |a: &[Addr]| addrs(if a.is_empty() { &m.from } else { a });
    format!(
        "({} {} {} {} {} {} {} NIL {} {})",
        quote(&rfc2822(&m.sent)),
        quote(&m.subject),
        addrs(&m.from),
        or(&m.sender),
        or(&m.reply_to),
        addrs(&m.to),
        addrs(&m.cc),
        quote(&m.in_reply_to),
        quote(&m.message_id)
    )
}

pub fn headers(m: &Meta) -> String {
    if m.headers.contains(':') {
        return m
            .headers
            .lines()
            .filter(|l| !l.trim().is_empty())
            .map(|l| format!("{l}\r\n"))
            .collect();
    }
    let list = |a: &[Addr]| {
        a.iter()
            .map(|x| format!("{} <{}>", qs(&x.name), x.email))
            .collect::<Vec<_>>()
            .join(",\r\n ")
    };
    let mut o = String::new();
    for (k, v) in [
        ("Date", rfc2822(&m.sent)),
        ("Subject", word(&m.subject)),
        ("From", list(&m.from)),
        ("To", list(&m.to)),
        ("Cc", list(&m.cc)),
        ("Message-ID", word(&m.message_id)),
        ("In-Reply-To", word(&m.in_reply_to)),
        ("References", word(&m.references)),
    ] {
        if !v.is_empty() {
            o += &format!("{k}: {v}\r\n")
        }
    }
    o
}
fn qs(s: &str) -> String {
    let w = word(s);
    if s.is_ascii() { qstr(&w) } else { w }
}

pub fn fields(h: &str, want: &[String], not: bool) -> String {
    let (mut o, mut on) = (String::new(), false);
    for l in h.split_inclusive("\r\n") {
        if !l.starts_with([' ', '\t']) {
            let k = l.split(':').next().unwrap_or("");
            on = want.iter().any(|w| w.eq_ignore_ascii_case(k)) != not;
        }
        if on {
            o += l
        }
    }
    o + "\r\n"
}

pub fn set(s: &str, max: u32) -> Option<Vec<(u32, u32)>> {
    let n = |x: &str| {
        if x == "*" {
            Some(max)
        } else {
            x.parse().ok().filter(|v| *v > 0)
        }
    };
    s.split(',')
        .map(|p| match p.split_once(':') {
            Some((a, b)) => {
                let (a, b) = (n(a)?, n(b)?);
                Some((a.min(b), a.max(b)))
            }
            None => n(p).map(|v| (v, v)),
        })
        .collect()
}

pub fn utf7(s: &str) -> String {
    let (mut o, mut b) = (String::new(), Vec::<u16>::new());
    let flush = |o: &mut String, b: &mut Vec<u16>| {
        if !b.is_empty() {
            let raw: Vec<u8> = b.iter().flat_map(|u| u.to_be_bytes()).collect();
            *o += &format!(
                "&{}-",
                STANDARD.encode(raw).trim_end_matches('=').replace('/', ",")
            );
            b.clear();
        }
    };
    for c in s.chars() {
        if (' '..='~').contains(&c) {
            flush(&mut o, &mut b);
            if c == '&' { o += "&-" } else { o.push(c) }
        } else {
            b.extend_from_slice(c.encode_utf16(&mut [0; 2]))
        }
    }
    flush(&mut o, &mut b);
    o
}

/// Keywords that mail clients set by themselves must not become visible Exchange categories.
pub fn is_keyword(s: &str) -> bool {
    !s.is_empty()
        && s.len() < 256
        && s.bytes()
            .all(|c| c.is_ascii_graphic() && !b"(){%*\"\\]$".contains(&c))
        && !["junk", "nonjunk", "notjunk"].contains(&s.to_ascii_lowercase().as_str())
}

pub fn tokens(s: &str) -> Vec<String> {
    let (mut v, mut cur, mut depth, mut q, mut had) = (Vec::new(), String::new(), 0i32, false, false);
    let mut it = s.chars();
    while let Some(c) = it.next() {
        if q {
            match c {
                '\\' => {
                    if let Some(n) = it.next() {
                        if depth > 0 {
                            cur.push('\\')
                        }
                        cur.push(n)
                    }
                }
                '"' => {
                    q = false;
                    if depth > 0 {
                        cur.push('"')
                    }
                }
                _ => cur.push(c),
            }
            continue;
        }
        match c {
            '"' => {
                q = true;
                had = true;
                if depth > 0 {
                    cur.push('"')
                }
            }
            ' ' if depth == 0 => {
                if !cur.is_empty() || had {
                    v.push(std::mem::take(&mut cur));
                    had = false
                }
            }
            _ => {
                if matches!(c, '(' | '[') {
                    depth += 1
                }
                if matches!(c, ')' | ']') {
                    depth -= 1
                }
                cur.push(c);
            }
        }
    }
    if !cur.is_empty() || had {
        v.push(cur)
    }
    v
}

pub fn envelope_id(envelope: &str) -> Option<String> {
    let last = envelope.strip_suffix(')')?.rsplit_once(' ')?.1;
    (last != "NIL").then(|| last.to_string())
}

pub fn fingerprint(id: &str, rcpt: &[String], mime: &[u8]) -> String {
    let mut r: Vec<String> = rcpt.iter().map(|x| x.to_ascii_lowercase()).collect();
    r.sort();
    let h = mime.iter().fold(0xcbf29ce484222325u64, |h, b| {
        (h ^ u64::from(*b)).wrapping_mul(0x100000001b3)
    });
    format!("{id} {} {h:016x} {}", mime.len(), r.join(","))
}

pub fn from_utf7(s: &str) -> Option<String> {
    let mut o = String::new();
    let mut rest = s;
    while let Some(i) = rest.find('&') {
        o.push_str(&rest[..i]);
        let end = rest[i..].find('-')? + i;
        let x = &rest[i + 1..end];
        if x.is_empty() {
            o.push('&')
        } else {
            let mut b = x.replace(',', "/");
            while !b.len().is_multiple_of(4) {
                b.push('=')
            }
            let d = base64::engine::GeneralPurpose::new(
                &base64::alphabet::STANDARD,
                base64::engine::general_purpose::PAD.with_decode_allow_trailing_bits(true),
            )
            .decode(b)
            .ok()?;
            if d.len() % 2 != 0 {
                return None;
            }
            let u: Vec<u16> = d.chunks(2).map(|c| u16::from_be_bytes([c[0], c[1]])).collect();
            o.push_str(&String::from_utf16(&u).ok()?)
        }
        rest = &rest[end + 1..];
    }
    o.push_str(rest);
    (s.is_ascii() && !o.chars().any(char::is_control)).then_some(o)
}

pub fn message_id(m: &[u8]) -> Option<String> {
    let end = m.windows(4).position(|w| w == b"\r\n\r\n").unwrap_or(m.len());
    let h = String::from_utf8_lossy(&m[..end])
        .replace("\r\n ", " ")
        .replace("\r\n\t", " ");
    h.lines()
        .find_map(|l| {
            l.split_once(':')
                .filter(|(k, _)| k.eq_ignore_ascii_case("message-id"))
                .map(|(_, v)| v.trim().to_string())
        })
        .filter(|s| !s.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn utf7_round_trip() {
        for x in ["INBOX", "a & b", "Ünï", "日本/語", "😀", "&"] {
            assert_eq!(from_utf7(&utf7(x)).unwrap(), x);
        }
        for bad in ["&AV8", "&!!-", "&AA-", "é"] {
            assert!(from_utf7(bad).is_none(), "{bad}");
        }
    }
    #[test]
    fn nested_quotes() {
        assert_eq!(tokens(r#"(SUBJECT "a \"b\" c)")"#), [r#"(SUBJECT "a \"b\" c)")"#]);
        assert_eq!(tokens(r#"SUBJECT "a \"b\" c)""#), ["SUBJECT", r#"a "b" c)"#]);
    }
    #[test]
    fn dates() {
        for (iso, rfc, int) in [
            (
                "2026-11-30T07:30:05Z",
                "Mon, 30 Nov 2026 07:30:05 +0000",
                "30-Nov-2026 07:30:05 +0000",
            ),
            (
                "2024-02-29T23:59:59.123Z",
                "Thu, 29 Feb 2024 23:59:59 +0000",
                "29-Feb-2024 23:59:59 +0000",
            ),
            (
                "2000-01-01T00:00:00+03:00",
                "Sat, 1 Jan 2000 00:00:00 +0300",
                "01-Jan-2000 00:00:00 +0300",
            ),
        ] {
            assert_eq!(rfc2822(iso), rfc);
            assert_eq!(internal(iso), int);
        }
        for bad in [
            "",
            "x",
            "2023-02-29T00:00:00Z",
            "2023-13-01T00:00:00Z",
            "2023-00-01T00:00:00Z",
            "2023-01-01T24:00:00Z",
            "2023-01-01T00:00:00",
            "2023-01-01T00:00:00Zx",
            "2023-01-01T00:00:00+0é00",
            "+023-01-01T00:00:00Z",
        ] {
            assert_eq!(rfc2822(bad), "", "{bad}");
        }
    }
    #[test]
    fn mid() {
        assert_eq!(
            message_id(b"A: b\r\nMessage-Id:\r\n <x@y>\r\n\r\nMessage-ID: <z>"),
            Some("<x@y>".into())
        );
        assert_eq!(message_id(b"A: b\r\n\r\nMessage-ID: <z>"), None);
    }
    #[test]
    fn utf7_ok() {
        assert_eq!(utf7("Arşiv & x"), "Ar&AV8-iv &- x");
    }
    #[test]
    fn word_ok() {
        assert_eq!(word("düz"), "=?UTF-8?B?ZMO8eg==?=");
        assert_eq!(word("a\r\nb"), "a  b");
    }
    #[test]
    fn set_ok() {
        assert_eq!(set("1:3,7,9:*", 12), Some(vec![(1, 3), (7, 7), (9, 12)]));
        assert_eq!(set("x", 1), None);
    }
    #[test]
    fn fields_ok() {
        assert_eq!(
            fields("A: 1\r\nRefs: x\r\n y\r\nB: 2\r\n", &["refs".into()], false),
            "Refs: x\r\n y\r\n\r\n"
        );
    }
    #[test]
    fn tok() {
        assert_eq!(tokens(r#"LOGIN "a\\b" "" c"#), ["LOGIN", "a\\b", "", "c"]);
        assert_eq!(
            tokens("1:* (FLAGS BODY.PEEK[HEADER.FIELDS (A B)])"),
            ["1:*", "(FLAGS BODY.PEEK[HEADER.FIELDS (A B)])"]
        );
    }
    #[test]
    fn env() {
        let m = Meta {
            subject: "a\"b".into(),
            from: vec![Addr {
                name: "X".into(),
                email: "x@y.z".into(),
            }],
            ..Default::default()
        };
        assert_eq!(
            envelope(&m),
            r#"(NIL "a\"b" (("X" NIL "x" "y.z")) (("X" NIL "x" "y.z")) (("X" NIL "x" "y.z")) NIL NIL NIL NIL NIL)"#
        );
    }
}
