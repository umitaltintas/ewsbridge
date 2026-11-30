use crate::log;
use crate::{
    App,
    ews::{self, Appointment, esc},
    ics,
};
use anyhow::{Context, Result, bail};
use base64::{
    Engine,
    engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD},
};
use roxmltree::Document;
use std::{
    hash::{DefaultHasher, Hash, Hasher},
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::{Duration, SystemTime, UNIX_EPOCH},
};

const DAV: &str = "DAV:";
const CAL: &str = "urn:ietf:params:xml:ns:caldav";
const CS: &str = "http://calendarserver.org/ns/";
const BODY_LIMIT: u64 = 4 << 20;
const MAX_HREFS: usize = 1000;
const MAX_CONNECTIONS: usize = 16;
const DAY: i64 = 86400;
static ACTIVE: AtomicUsize = AtomicUsize::new(0);

struct Request {
    method: String,
    path: String,
    depth: String,
    auth: String,
    body: String,
}

struct Reply {
    code: u16,
    headers: Vec<(&'static str, String)>,
    body: String,
}

impl Reply {
    fn new(code: u16) -> Reply {
        Reply {
            code,
            headers: Vec::new(),
            body: String::new(),
        }
    }
    fn with(mut self, k: &'static str, v: impl Into<String>) -> Reply {
        self.headers.push((k, v.into()));
        self
    }
}

#[derive(Debug, PartialEq)]
enum Target {
    Root,
    Principal,
    Home,
    Calendar(String),
    Event(String, String),
}

fn target(path: &str) -> Option<Target> {
    let decode = |s: &str| String::from_utf8(URL_SAFE_NO_PAD.decode(s).ok()?).ok();
    let parts: Vec<&str> = path.split('/').filter(|p| !p.is_empty()).collect();
    match parts[..] {
        [] => Some(Target::Root),
        ["principal"] => Some(Target::Principal),
        ["calendars"] => Some(Target::Home),
        ["calendars", c] => Some(Target::Calendar(decode(c)?)),
        ["calendars", c, e] => Some(Target::Event(decode(c)?, decode(e.strip_suffix(".ics")?)?)),
        _ => None,
    }
}

fn calendar_href(id: &str) -> String {
    format!("/calendars/{}/", URL_SAFE_NO_PAD.encode(id))
}

fn event_href(calendar: &str, id: &str) -> String {
    format!("{}{}.ics", calendar_href(calendar), URL_SAFE_NO_PAD.encode(id))
}

fn etag(change_key: &str) -> String {
    let mut h = DefaultHasher::new();
    (env!("CARGO_PKG_VERSION"), change_key).hash(&mut h);
    format!("\"{:016x}\"", h.finish())
}

pub fn serve(app: Arc<App>, l: TcpListener) {
    for s in l.incoming().flatten() {
        let app = app.clone();
        if ACTIVE.fetch_add(1, Ordering::SeqCst) >= MAX_CONNECTIONS {
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
            continue;
        }
        std::thread::spawn(move || {
            if let Err(e) = session(&app, s) {
                log::warn("caldav", format_args!("session: {e:#}"))
            }
            ACTIVE.fetch_sub(1, Ordering::SeqCst);
        });
    }
}

fn session(app: &App, s: TcpStream) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(30)))?;
    s.set_write_timeout(Some(Duration::from_secs(30)))?;
    let local = s.local_addr()?;
    let mut w = s.try_clone()?;
    let mut r = BufReader::new(s);
    let (head, reply) = match read(app, &mut r, &mut w)? {
        None => return Ok(()),
        Some(Err(code)) => (false, Reply::new(code)),
        Some(Ok(q)) => {
            let reply = route(app, &q, &local.to_string()).unwrap_or_else(|e| {
                let code = if ews::is_net(&e) { 503 } else { 502 };
                log::warn("caldav", format_args!("{} {e:#}", q.method));
                Reply::new(code).with("Retry-After", "60")
            });
            (q.method == "HEAD", reply)
        }
    };
    let mut out = format!(
        "HTTP/1.1 {} {}\r\nConnection: close\r\nCache-Control: no-store\r\nContent-Length: {}\r\n",
        reply.code,
        reason(reply.code),
        reply.body.len()
    );
    if reply.code == 401 {
        out += "WWW-Authenticate: Basic realm=\"ewsbridge\"\r\n";
    }
    for (k, v) in &reply.headers {
        out += &format!("{k}: {v}\r\n");
    }
    out += "\r\n";
    w.write_all(out.as_bytes())?;
    if !head {
        w.write_all(reply.body.as_bytes())?;
    }
    w.shutdown(std::net::Shutdown::Write)?;
    let _ = std::io::copy(&mut r.take(BODY_LIMIT), &mut std::io::sink());
    Ok(())
}

fn reason(c: u16) -> &'static str {
    match c {
        200 => "OK",
        207 => "Multi-Status",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        411 => "Length Required",
        413 => "Content Too Large",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

type Parsed = std::result::Result<Request, u16>;

fn read(app: &App, r: &mut BufReader<TcpStream>, w: &mut TcpStream) -> Result<Option<Parsed>> {
    let mut head = r.by_ref().take(32768);
    let mut line = |first: bool| -> Result<Option<String>> {
        let mut b = Vec::new();
        if head.read_until(b'\n', &mut b)? == 0 && first {
            return Ok(None);
        }
        if !b.ends_with(b"\n") {
            bail!("request header too long or cut off")
        }
        Ok(Some(
            String::from_utf8_lossy(&b)
                .trim_end_matches(['\r', '\n'])
                .to_string(),
        ))
    };
    let Some(start) = line(true)? else { return Ok(None) };
    let mut p = start.split(' ');
    let (method, url) = (p.next().unwrap_or(""), p.next().unwrap_or(""));
    let mut q = Request {
        method: method.to_string(),
        path: url.split('?').next().unwrap_or("").to_string(),
        depth: "infinity".into(),
        auth: String::new(),
        body: String::new(),
    };
    let (mut length, mut chunked, mut expect) = (None, false, false);
    loop {
        let l = line(false)?.unwrap_or_default();
        if l.is_empty() {
            break;
        }
        let Some((k, v)) = l.split_once(':') else {
            return Ok(Some(Err(400)));
        };
        let v = v.trim();
        match k.to_ascii_lowercase().as_str() {
            "content-length" => match v.parse::<u64>() {
                Ok(n) if length.is_none() => length = Some(n),
                _ => return Ok(Some(Err(400))),
            },
            "transfer-encoding" => chunked = true,
            "authorization" => q.auth = v.into(),
            "depth" => q.depth = v.into(),
            "expect" => expect = true,
            _ => {}
        }
    }
    if !q.path.starts_with('/') {
        return Ok(Some(Err(400)));
    }
    if chunked {
        return Ok(Some(Err(411)));
    }
    let n = length.unwrap_or(0);
    if n > BODY_LIMIT {
        return Ok(Some(Err(413)));
    }
    if n > 0 && !authorized(app, &q) {
        return Ok(Some(Err(401)));
    }
    if expect {
        w.write_all(b"HTTP/1.1 100 Continue\r\n\r\n")?;
    }
    let mut b = Vec::new();
    r.take(n).read_to_end(&mut b)?;
    if b.len() as u64 != n {
        bail!("request body cut off")
    }
    Ok(Some(match String::from_utf8(b) {
        Ok(b) => {
            q.body = b;
            Ok(q)
        }
        Err(_) => Err(400),
    }))
}

fn authorized(app: &App, q: &Request) -> bool {
    let basic = |a: &str| -> Option<bool> {
        let (scheme, v) = a.split_once(' ')?;
        let d = String::from_utf8(STANDARD.decode(v.trim()).ok()?).ok()?;
        Some(scheme.eq_ignore_ascii_case("basic") && app.token_ok(d.split_once(':')?.1))
    };
    basic(&q.auth) == Some(true)
}

fn route(app: &App, q: &Request, local: &str) -> Result<Reply> {
    if q.path.trim_end_matches('/') == "/.well-known/caldav" {
        // Absolute, so that a client sent here by a name in the hosts file does not keep using that name.
        return Ok(Reply::new(302).with("Location", format!("http://{local}/")));
    }
    if !authorized(app, q) {
        return Ok(Reply::new(401));
    }
    let Some(t) = target(&q.path) else {
        return Ok(Reply::new(404));
    };
    match (q.method.as_str(), t) {
        ("OPTIONS", _) => Ok(Reply::new(200)
            .with("DAV", "1, calendar-access")
            .with("Allow", "OPTIONS, GET, HEAD, PROPFIND, REPORT")),
        ("PROPFIND", t) => propfind(app, q, t),
        ("REPORT", Target::Calendar(c)) => report(app, q, &c),
        ("GET" | "HEAD", Target::Event(_, id)) => Ok(match app.ews()?.appointments(&[id])?.pop() {
            Some(a) => {
                let mut r = Reply::new(200)
                    .with("Content-Type", "text/calendar; charset=utf-8")
                    .with("ETag", etag(&a.change_key));
                r.body = ics::event(&a);
                r
            }
            None => Reply::new(404),
        }),
        _ => Ok(Reply::new(403)),
    }
}

enum Props {
    All,
    Named(Vec<(String, String)>),
}

fn wanted(doc: &Document) -> Props {
    match doc
        .root_element()
        .children()
        .find(|n| n.has_tag_name((DAV, "prop")))
    {
        Some(p) => Props::Named(
            p.children()
                .filter(|n| n.is_element())
                .map(|n| {
                    (
                        n.tag_name().namespace().unwrap_or("").to_string(),
                        n.tag_name().name().to_string(),
                    )
                })
                .collect(),
        ),
        None => Props::All,
    }
}

type Known = Vec<(&'static str, &'static str, String)>;

fn response(out: &mut String, href: &str, known: &Known, want: &Props) {
    let (mut found, mut missing) = (String::new(), String::new());
    let mut put = |ns: &str, name: &str, v: Option<&str>| {
        let (o, v) = match v {
            Some(v) => (&mut found, v),
            None => (&mut missing, ""),
        };
        *o += &format!("<x:{name} xmlns:x=\"{}\">{v}</x:{name}>", esc(ns));
    };
    match want {
        Props::All => known.iter().for_each(|(ns, n, v)| put(ns, n, Some(v))),
        Props::Named(l) => {
            for (ns, n) in l {
                let v = known.iter().find(|k| k.0 == ns && k.1 == n);
                put(ns, n, v.map(|k| k.2.as_str()));
            }
        }
    }
    *out += &format!("<d:response><d:href>{}</d:href>", esc(href));
    for (p, s) in [(found, "200 OK"), (missing, "404 Not Found")] {
        if !p.is_empty() {
            *out +=
                &format!("<d:propstat><d:prop>{p}</d:prop><d:status>HTTP/1.1 {s}</d:status></d:propstat>");
        }
    }
    *out += "</d:response>";
}

fn multistatus(inner: &str) -> Reply {
    let mut r = Reply::new(207).with("Content-Type", "application/xml; charset=utf-8");
    r.body = format!(
        "<?xml version=\"1.0\" encoding=\"utf-8\"?><d:multistatus xmlns:d=\"{DAV}\" xmlns:c=\"{CAL}\">{inner}</d:multistatus>"
    );
    r
}

fn base(kind: &str) -> Known {
    vec![
        (DAV, "resourcetype", kind.into()),
        (
            DAV,
            "current-user-principal",
            "<d:href>/principal/</d:href>".into(),
        ),
        (DAV, "owner", "<d:href>/principal/</d:href>".into()),
        (
            DAV,
            "current-user-privilege-set",
            "<d:privilege><d:read/></d:privilege>".into(),
        ),
    ]
}

fn propfind(app: &App, q: &Request, t: Target) -> Result<Reply> {
    let doc = match q.body.is_empty() {
        true => None,
        false => match Document::parse(&q.body) {
            Ok(d) => Some(d),
            Err(_) => return Ok(Reply::new(400)),
        },
    };
    let want = doc.as_ref().map_or(Props::All, wanted);
    let mut out = String::new();
    let children = q.depth != "0";
    let calendar = |out: &mut String, c: &ews::Calendar| {
        let mut p = base("<d:collection/><c:calendar/>");
        // The week is included so that clients refresh occurrences as their date range moves.
        let ctag = etag(&format!("{} {}", c.version, now() / (7 * DAY)));
        p.push((DAV, "displayname", esc(&c.name)));
        p.push((CS, "getctag", esc(&ctag)));
        p.push((
            CAL,
            "supported-calendar-component-set",
            "<c:comp name=\"VEVENT\"/>".into(),
        ));
        response(out, &calendar_href(&c.id), &p, &want);
    };
    match t {
        Target::Root => response(&mut out, "/", &base("<d:collection/>"), &want),
        Target::Principal => {
            let mut p = base("<d:principal/>");
            let home = "<d:href>/calendars/</d:href>";
            p.push((CAL, "calendar-home-set", home.into()));
            p.push((DAV, "displayname", "Exchange".into()));
            response(&mut out, "/principal/", &p, &want)
        }
        Target::Home => {
            response(&mut out, "/calendars/", &base("<d:collection/>"), &want);
            if children {
                for c in app.ews()?.calendars()? {
                    calendar(&mut out, &c)
                }
            }
        }
        Target::Calendar(id) => {
            let mut e = app.ews()?;
            let Some(c) = e.calendars()?.into_iter().find(|c| c.id == id) else {
                return Ok(Reply::new(404));
            };
            calendar(&mut out, &c);
            if children {
                let (a, b) = default_range();
                list(&mut out, &mut e, &id, a, b, &want)?;
            }
        }
        Target::Event(c, id) => match app.ews()?.appointments(&[id])?.pop() {
            Some(a) => response(
                &mut out,
                &event_href(&c, &a.id),
                &event_props(&a.change_key),
                &want,
            ),
            None => return Ok(Reply::new(404)),
        },
    }
    Ok(multistatus(&out))
}

fn event_props(change_key: &str) -> Known {
    let mut p = base("");
    p.push((DAV, "getetag", esc(&etag(change_key))));
    p.push((DAV, "getcontenttype", "text/calendar; component=VEVENT".into()));
    p
}

fn now() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs() as i64)
}

fn default_range() -> (i64, i64) {
    (now() - 180 * DAY, now() + 365 * DAY)
}

fn range(doc: &Document) -> Result<(i64, i64)> {
    let Some(r) = doc.descendants().find(|n| n.has_tag_name((CAL, "time-range"))) else {
        return Ok(default_range());
    };
    let at = |k: &str| {
        r.attribute(k)
            .map(|v| ics::parse_utc(v).with_context(|| format!("invalid time-range {k}")))
            .transpose()
    };
    let (start, end) = (at("start")?, at("end")?);
    let (a, b) = default_range();
    let a = start.unwrap_or(end.map_or(a, |e| e.saturating_sub(365 * DAY).min(a)));
    let b = end.unwrap_or(b.max(a.saturating_add(365 * DAY)));
    Ok((a, b))
}

fn list(out: &mut String, e: &mut ews::Ews, cal: &str, a: i64, b: i64, want: &Props) -> Result<()> {
    for (id, key) in e.calendar_view(cal, a, b)? {
        response(out, &event_href(cal, &id), &event_props(&key), want);
    }
    Ok(())
}

fn report(app: &App, q: &Request, cal: &str) -> Result<Reply> {
    let Ok(doc) = Document::parse(&q.body) else {
        return Ok(Reply::new(400));
    };
    let want = wanted(&doc);
    let data = matches!(&want, Props::Named(l) if l.iter().any(|x| x.0 == CAL && x.1 == "calendar-data"));
    let kind = doc.root_element().tag_name();
    let mut out = String::new();
    if kind.namespace() != Some(CAL) {
        return Ok(unsupported());
    }
    match kind.name() {
        "calendar-query" => {
            let comps: Vec<_> = doc
                .descendants()
                .filter(|n| n.has_tag_name((CAL, "comp-filter")))
                .filter_map(|n| n.attribute("name"))
                .collect();
            if comps.iter().any(|c| !matches!(*c, "VCALENDAR" | "VEVENT")) {
                return Ok(multistatus(""));
            }
            let odd = |n: roxmltree::Node| {
                n.tag_name().namespace() == Some(CAL)
                    && matches!(n.tag_name().name(), "prop-filter" | "is-not-defined")
            };
            if doc.descendants().any(odd) {
                return Ok(unsupported());
            }
            let Ok((a, b)) = range(&doc) else {
                return Ok(Reply::new(400));
            };
            if a >= b || b - a > ews::MAX_VIEW_DAYS * DAY {
                return Ok(unsupported());
            }
            let mut e = app.ews()?;
            if data {
                let ids: Vec<_> = e.calendar_view(cal, a, b)?.into_iter().map(|x| x.0).collect();
                for chunk in ids.chunks(50) {
                    for x in e.appointments(chunk)? {
                        with_data(&mut out, cal, &x, &want)
                    }
                }
            } else {
                list(&mut out, &mut e, cal, a, b, &want)?
            }
        }
        "calendar-multiget" => {
            let hrefs: Vec<&str> = doc
                .descendants()
                .filter(|n| n.has_tag_name((DAV, "href")))
                .filter_map(|n| n.text())
                .map(str::trim)
                .collect();
            if hrefs.len() > MAX_HREFS {
                return Ok(Reply::new(413));
            }
            let mut e = app.ews()?;
            for chunk in hrefs.chunks(50) {
                let ids: Vec<_> = chunk
                    .iter()
                    .map(|h| match target(h) {
                        Some(Target::Event(c, id)) if c == cal => Some(id),
                        _ => None,
                    })
                    .collect();
                let known: Vec<String> = ids.iter().flatten().cloned().collect();
                let got = if known.is_empty() {
                    Vec::new()
                } else {
                    e.appointments(&known)?
                };
                for (h, id) in chunk.iter().zip(&ids) {
                    match got.iter().find(|a| Some(&a.id) == id.as_ref()) {
                        Some(a) => with_data(&mut out, cal, a, &want),
                        None => {
                            out += &format!(
                                "<d:response><d:href>{}</d:href><d:status>HTTP/1.1 404 Not Found</d:status></d:response>",
                                esc(h)
                            )
                        }
                    }
                }
            }
        }
        _ => return Ok(unsupported()),
    }
    Ok(multistatus(&out))
}

fn unsupported() -> Reply {
    let mut r = Reply::new(403).with("Content-Type", "application/xml; charset=utf-8");
    r.body = format!("<d:error xmlns:d=\"{DAV}\"><d:supported-report/></d:error>");
    r
}

fn with_data(out: &mut String, cal: &str, a: &Appointment, want: &Props) {
    let mut p = event_props(&a.change_key);
    p.push((CAL, "calendar-data", esc(&ics::event(a))));
    response(out, &event_href(cal, &a.id), &p, want);
}

#[cfg(fuzzing)]
pub fn fuzz(s: &str) {
    target(s);
    if let Ok(d) = Document::parse(s) {
        let _ = range(&d);
        wanted(&d);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hrefs_round_trip() {
        let (c, e) = ("AAMk+/c==", "AAMk/e+=");
        assert_eq!(target(&calendar_href(c)), Some(Target::Calendar(c.into())));
        assert_eq!(target(&event_href(c, e)), Some(Target::Event(c.into(), e.into())));
        assert_eq!(target("/"), Some(Target::Root));
        for bad in ["/x", "/calendars/!", "/calendars/YQ/YQ", "/calendars/YQ/../x"] {
            assert_eq!(target(bad), None, "{bad}");
        }
    }

    #[test]
    fn open_ranges_are_bounded() {
        let r = |attrs: &str| {
            let x = format!("<t xmlns='{CAL}'><time-range {attrs}/></t>");
            range(&Document::parse(&x).unwrap())
        };
        let d = |x: (i64, i64)| (x.1 - x.0) / DAY;
        assert_eq!(
            d(r("start='20260101T000000Z' end='20260111T000000Z'").unwrap()),
            10
        );
        assert!(d(r("start='20991231T000000Z'").unwrap()) > 300);
        assert!(d(r("end='20000101T000000Z'").unwrap()) >= 365);
        assert!(r("start='nonsense'").is_err());
    }
}
