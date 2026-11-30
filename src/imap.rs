use crate::log;
use crate::{
    App, cache,
    ews::{Ews, Flag, Grant},
    mime, proto,
    search::{Field, Key},
    store::{Row, Store, lock},
};
use anyhow::{Result, anyhow, bail};
use std::{
    collections::{HashMap, HashSet},
    fs::File,
    io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::OpenOptionsExt,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::{Duration, Instant},
};

const CAPS: &str = "IMAP4rev1 IDLE UIDPLUS MOVE SPECIAL-USE NAMESPACE UNSELECT";
const POLL: Duration = Duration::from_secs(30);
const POLL_STREAMING: Duration = Duration::from_secs(300);

#[derive(Default)]
struct Signals {
    stop: AtomicBool,
    live: AtomicBool,
    changed: AtomicBool,
}

struct Watch {
    folder: String,
    signals: Arc<Signals>,
}

impl Drop for Watch {
    fn drop(&mut self) {
        self.signals.stop.store(true, Ordering::SeqCst)
    }
}

fn watch(app: Arc<App>, folder: String) -> Watch {
    let signals = Arc::new(Signals::default());
    let (s, id) = (signals.clone(), folder.clone());
    std::thread::spawn(move || {
        let stop = || s.stop.load(Ordering::SeqCst);
        let mut failures = 0;
        while !stop() && failures < 5 {
            let t = Instant::now();
            let r = app.ews().and_then(|mut e| {
                let sub = e.subscribe(&id)?;
                // Changes between the last poll and the subscription would otherwise go unnoticed.
                s.changed.store(true, Ordering::SeqCst);
                s.live.store(true, Ordering::SeqCst);
                e.stream(&sub, stop, || s.changed.store(true, Ordering::SeqCst))
            });
            s.live.store(false, Ordering::SeqCst);
            if stop() {
                break;
            }
            if let Err(e) = r {
                log::warn("imap", format_args!("notifications: {e:#}"));
            }
            failures = if t.elapsed() > POLL { 0 } else { failures + 1 };
            for _ in 0..(5u32 << failures) {
                if stop() {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        }
    });
    Watch { folder, signals }
}

struct Sel {
    n: i64,
    id: String,
    rows: Vec<Row>,
    validity: u32,
    path: String,
    ro: bool,
    examine: bool,
}
struct Sess {
    app: Arc<App>,
    r: BufReader<TcpStream>,
    w: std::io::BufWriter<TcpStream>,
    ews: Ews,
    st: Store,
    auth: bool,
    sel: Option<Sel>,
    lit: Vec<u8>,
    watch: Option<Watch>,
}

pub fn serve(app: Arc<App>, addr: &str) -> Result<()> {
    let l = TcpListener::bind(addr)?;
    if !l.local_addr()?.ip().is_loopback() {
        bail!("refusing to listen on a non-loopback address")
    }
    log::info(
        "imap",
        format_args!("IMAP {addr} ({} writable folders)", app.write.len()),
    );
    for s in l.incoming() {
        let (app, s) = (app.clone(), s?);
        std::thread::spawn(move || {
            if let Err(e) = session(app, s) {
                log::warn("imap", format_args!("session: {e:#}"))
            }
        });
    }
    Ok(())
}

fn session(app: Arc<App>, s: TcpStream) -> Result<()> {
    s.set_nodelay(true)?;
    let (ews, st) = (app.ews()?, app.store()?);
    let mut x = Sess {
        r: BufReader::new(s.try_clone()?),
        w: std::io::BufWriter::with_capacity(1 << 16, s),
        app,
        ews,
        st,
        auth: false,
        sel: None,
        lit: Vec::new(),
        watch: None,
    };
    x.line(&format!("* OK [CAPABILITY {CAPS}] ewsbridge"))?;
    x.w.flush()?;
    while let Some(l) = x.read()? {
        let (tag, rest) = l.split_once(' ').unwrap_or((&l, ""));
        let tag = tag.to_string();
        let t = Instant::now();
        let mut name = rest.split(' ').next().unwrap_or("").to_ascii_uppercase();
        let r = x.run(&tag, rest);
        if name == "UID" {
            name = rest.split(' ').take(2).collect::<Vec<_>>().join(" ")
        }
        // Never log message content or credentials; only command names and FETCH attributes.
        if name.ends_with("FETCH") {
            log::info(
                "imap",
                format_args!("{} {:?}", rest.chars().take(220).collect::<String>(), t.elapsed()),
            )
        }
        match r {
            Ok(s) => {
                x.line(&format!("{tag} {}", if s == "OK" { "OK done" } else { &s }))?;
            }
            Err(e) if e.downcast_ref::<std::io::Error>().is_some() => return Err(e),
            Err(e) if crate::ews::is_net(&e) => {
                // Clients treat NO as permanent; dropping the connection tells them to retry later.
                log::warn("imap", format_args!("{name}: network: {e:#}"));
                x.line("* BYE server unreachable")?;
                x.w.flush()?;
                break;
            }
            Err(e) => {
                log::warn("imap", format_args!("{name}: {e:#}"));
                let m: String = format!("{e:#}")
                    .chars()
                    .map(|c| if c.is_ascii_graphic() || c == ' ' { c } else { '?' })
                    .collect();
                x.line(&format!("{tag} NO {m}"))?;
            }
        }
        x.w.flush()?;
        if name == "LOGOUT" {
            break;
        }
    }
    Ok(())
}

fn join(x: &[u32]) -> String {
    x.iter().map(u32::to_string).collect::<Vec<_>>().join(",")
}

fn numbered(base: &str) -> Option<&str> {
    let s = base
        .strip_prefix("BODY.PEEK[")
        .or_else(|| base.strip_prefix("BODY["))?
        .strip_suffix(']')?;
    s.starts_with(|c: char| c.is_ascii_digit()).then_some(s)
}

fn needs_tree(a: &str) -> bool {
    let base = a.split('<').next().unwrap_or(a);
    matches!(base, "BODY" | "BODYSTRUCTURE") || numbered(base).is_some()
}

fn is_structure(a: &str) -> bool {
    matches!(a, "BODY" | "BODYSTRUCTURE")
}

fn sets_seen(a: &str) -> bool {
    (a.starts_with("BODY[") && !a.starts_with("BODY[HEADER")) || a == "RFC822" || a == "RFC822.TEXT"
}

fn upper_list(s: &str) -> Vec<String> {
    let s = s.trim();
    let s = s.strip_prefix('(').and_then(|x| x.strip_suffix(')')).unwrap_or(s);
    proto::tokens(s)
        .into_iter()
        .flat_map(|t| match t.to_ascii_uppercase().as_str() {
            "FAST" => vec!["FLAGS".into(), "INTERNALDATE".into(), "RFC822.SIZE".into()],
            "ALL" => vec![
                "FLAGS".into(),
                "INTERNALDATE".into(),
                "RFC822.SIZE".into(),
                "ENVELOPE".into(),
            ],
            "FULL" => vec![
                "FLAGS".into(),
                "INTERNALDATE".into(),
                "RFC822.SIZE".into(),
                "ENVELOPE".into(),
                "BODY".into(),
            ],
            u => vec![u.to_string()],
        })
        .collect()
}

#[derive(Default)]
struct Decoded {
    m: crate::ews::Meta,
    raw: String,
}

impl Decoded {
    fn new(h: &str) -> Self {
        Decoded {
            m: mime::meta(h.as_bytes()),
            raw: h.to_string(),
        }
    }
    fn header(&self, name: &str) -> Option<String> {
        let h = proto::fields(&self.raw, &[name.to_string()], false);
        let v: Vec<&str> = h
            .lines()
            .filter(|l| !l.is_empty())
            .map(|l| {
                if l.starts_with([' ', '\t']) {
                    l
                } else {
                    l.split_once(':').map_or("", |x| x.1)
                }
            })
            .map(str::trim)
            .collect();
        (!v.is_empty()).then(|| v.join(" "))
    }
}

struct Cx<'a> {
    i: usize,
    r: &'a Row,
    d: &'a Decoded,
    bodies: &'a HashMap<String, HashSet<String>>,
    picked: &'a HashMap<(String, bool), HashSet<usize>>,
}

impl Cx<'_> {
    fn text(&self, f: &Field, t: &str) -> bool {
        let list = |a: &[crate::ews::Addr]| {
            a.iter()
                .map(|x| format!("{} <{}>", x.name, x.email))
                .collect::<Vec<_>>()
                .join(", ")
        };
        let m = &self.d.m;
        let v = match f {
            Field::Subject => m.subject.clone(),
            Field::From => list(&m.from),
            Field::To => list(&m.to),
            Field::Cc => list(&m.cc),
            Field::Bcc => self.d.header("bcc").unwrap_or_default(),
            Field::Header(h) if h.eq_ignore_ascii_case("subject") => m.subject.clone(),
            Field::Header(h) => match self.d.header(h) {
                Some(v) => v,
                None => return false,
            },
        };
        v.to_lowercase().contains(t)
    }

    fn hit(&self, k: &Key) -> bool {
        match k {
            Key::All => true,
            Key::Never => false,
            Key::Flag(f, on) => self.r.flags.contains(f) == *on,
            Key::Keyword(w, on) => self.r.flags.split(' ').any(|f| f.eq_ignore_ascii_case(w)) == *on,
            Key::Uid(s) => self
                .picked
                .get(&(s.clone(), true))
                .is_some_and(|p| p.contains(&self.i)),
            Key::Seq(s) => self
                .picked
                .get(&(s.clone(), false))
                .is_some_and(|p| p.contains(&self.i)),
            Key::Date(o, sent, d) => {
                let x = if *sent { &self.d.m.sent } else { &self.r.received };
                match x.get(..10) {
                    Some(x) => {
                        let c = x.cmp(d.as_str());
                        c == *o || (*o == std::cmp::Ordering::Greater && c.is_eq())
                    }
                    None => false,
                }
            }
            Key::Size(o, n) => self.r.size.cmp(n) == *o,
            Key::Text(f, t) => self.text(f, t),
            Key::Body(t) => self.bodies.get(t).is_some_and(|b| b.contains(&self.r.item)),
            Key::FullText(t) => {
                let l = t.to_lowercase();
                self.bodies.get(t).is_some_and(|b| b.contains(&self.r.item))
                    || [Field::Subject, Field::From, Field::To, Field::Cc]
                        .iter()
                        .any(|f| self.text(f, &l))
                    || self.d.raw.to_lowercase().contains(&l)
            }
            Key::Not(a) => !self.hit(a),
            Key::Or(a, b) => self.hit(a) || self.hit(b),
            Key::And(v) => v.iter().all(|k| self.hit(k)),
        }
    }
}

impl Sess {
    fn line(&mut self, s: &str) -> Result<()> {
        self.w.write_all(s.as_bytes())?;
        self.w.write_all(b"\r\n")?;
        Ok(())
    }

    fn read(&mut self) -> Result<Option<String>> {
        let mut out = String::new();
        loop {
            let mut b = Vec::new();
            if (&mut self.r).take(65536).read_until(b'\n', &mut b)? == 0 {
                return Ok(None);
            }
            let l = String::from_utf8_lossy(&b)
                .trim_end_matches(['\r', '\n'])
                .to_string();
            let lit = l
                .strip_suffix('}')
                .and_then(|x| x.rsplit_once('{'))
                .and_then(|(h, n)| {
                    n.trim_end_matches('+')
                        .parse::<usize>()
                        .ok()
                        .map(|k| (h.to_string(), k, n.ends_with('+')))
                });
            let Some((h, k, plus)) = lit else {
                return Ok(Some(out + &l));
            };
            let app = self.auth
                && format!("{out}{h}")
                    .split(' ')
                    .nth(1)
                    .is_some_and(|c| c.eq_ignore_ascii_case("APPEND"));
            if k > if app { 40 << 20 } else { 65536 } {
                bail!("literal too large")
            }
            if !plus {
                self.line("+ ok")?;
                self.w.flush()?
            }
            let mut d = vec![0; k];
            self.r.read_exact(&mut d)?;
            out += &h;
            if app && !h.to_ascii_uppercase().ends_with("APPEND ") {
                self.lit = d;
                continue;
            }
            out += &proto::qstr(&String::from_utf8_lossy(&d));
        }
    }

    fn run(&mut self, tag: &str, rest: &str) -> Result<String> {
        let (cmd, arg) = rest.split_once(' ').unwrap_or((rest, ""));
        let cmd = cmd.to_ascii_uppercase();
        match cmd.as_str() {
            "CAPABILITY" => {
                self.line(&format!("* CAPABILITY {CAPS}"))?;
                return Ok("OK".into());
            }
            "LOGOUT" => {
                self.line("* BYE")?;
                return Ok("OK".into());
            }
            "ID" => {
                self.line("* ID (\"name\" \"ewsbridge\")")?;
                return Ok("OK".into());
            }
            "LOGIN" => {
                let t = proto::tokens(arg);
                let ok = t.len() == 2 && self.app.token_ok(&t[1]);
                if !ok {
                    std::thread::sleep(Duration::from_secs(1));
                    bail!("[AUTHENTICATIONFAILED] wrong local password")
                }
                self.auth = true;
                return Ok(format!("OK [CAPABILITY {CAPS}] logged in"));
            }
            "NOOP" if self.sel.is_none() => return Ok("OK".into()),
            _ if !self.auth => bail!("login required"),
            _ => {}
        }
        match cmd.as_str() {
            "NAMESPACE" => {
                self.line("* NAMESPACE ((\"\" \"/\")) NIL NIL")?;
                Ok("OK".into())
            }
            "LIST" | "LSUB" => self.list(&cmd, arg),
            "STATUS" => self.status(arg),
            "SELECT" | "EXAMINE" => self.select(arg, cmd == "EXAMINE"),
            "CLOSE" | "UNSELECT" => {
                self.sel = None;
                Ok("OK".into())
            }
            "SUBSCRIBE" | "UNSUBSCRIBE" => Ok("OK".into()),
            "NOOP" | "CHECK" => match self.refresh() {
                Err(e) if !crate::ews::is_net(&e) && e.downcast_ref::<std::io::Error>().is_none() => {
                    log::warn("imap", format_args!("NOOP: {e:#}"));
                    Ok("OK".into())
                }
                r => r.map(|_| "OK".into()),
            },
            "IDLE" => self.idle(),
            "FETCH" => self.fetch(arg, false),
            "SEARCH" => self.search(arg, false),
            "UID" => {
                let (c, a) = arg.split_once(' ').unwrap_or((arg, ""));
                match c.to_ascii_uppercase().as_str() {
                    "FETCH" => self.fetch(a, true),
                    "SEARCH" => self.search(a, true),
                    "STORE" => self.store(a),
                    "MOVE" => self.transfer(a, true),
                    "COPY" => self.transfer(a, false),
                    "EXPUNGE" => self.expunge(Some(a)),
                    _ => bail!("[NOPERM] read-only"),
                }
            }
            "EXPUNGE" => self.expunge(None),
            "APPEND" => self.append(arg),
            "CREATE" => self.create(arg),
            "RENAME" => self.rename(arg),
            "DELETE" => self.delete_folder(arg),
            "STORE" | "COPY" | "MOVE" => bail!("[NOPERM] read-only"),
            _ => {
                let _ = tag;
                Ok("BAD unknown command".into())
            }
        }
    }

    fn list(&mut self, cmd: &str, arg: &str) -> Result<String> {
        let t = proto::tokens(arg);
        let pat = t
            .iter()
            .rfind(|s| !s.starts_with('(') && *s != "RETURN")
            .cloned()
            .unwrap_or_default();
        if pat.is_empty() {
            self.line(&format!("* {cmd} (\\Noselect) \"/\" \"\""))?;
            return Ok("OK".into());
        }
        if self.st.folders()?.is_empty() || pat == "*" {
            let f = self.ews.folders()?;
            self.st.set_folders(&f)?
        }
        for (p, role) in self.st.folders()? {
            let enc = proto::utf7(&p);
            let hit = match pat.as_str() {
                "*" => true,
                "%" => !p.contains('/'),
                x => match x.strip_suffix(['*', '%']) {
                    Some(pre) => enc.starts_with(pre),
                    None => x == enc,
                },
            };
            if !hit {
                continue;
            }
            let f = role.filter(|r| r.starts_with('\\')).unwrap_or_default();
            self.line(&format!("* {cmd} ({f}) \"/\" {}", proto::qstr(&enc)))?;
        }
        Ok("OK".into())
    }

    fn find(&mut self, name: &str) -> Result<(i64, String, u32)> {
        for (p, _) in self.st.folders()? {
            if proto::utf7(&p) == name || (p == "INBOX" && name.eq_ignore_ascii_case("inbox")) {
                return self.st.find(&p)?.ok_or_else(|| anyhow!("no such folder"));
            }
        }
        bail!("[NONEXISTENT] no such folder")
    }

    fn sync(&mut self, n: i64, id: &str) -> Result<Vec<Row>> {
        let w = &mut self.w;
        self.st.sync(&mut self.ews, n, id, |k| {
            write!(w, "* OK syncing {k}\r\n")?;
            w.flush()?;
            Ok(())
        })?;
        self.st.rows(n)
    }

    fn status(&mut self, arg: &str) -> Result<String> {
        let t = proto::tokens(arg);
        let name = t.first().cloned().unwrap_or_default();
        let (n, id, val) = self.find(&name)?;
        let rows = self.sync(n, &id)?;
        let next = self.st.uidnext(n)?;
        let mut o = Vec::new();
        for k in upper_list(t.get(1).map(String::as_str).unwrap_or("")) {
            let v = match k.as_str() {
                "MESSAGES" => rows.len() as u32,
                "UIDNEXT" => next,
                "UIDVALIDITY" => val,
                "RECENT" => 0,
                "UNSEEN" => rows.iter().filter(|r| !r.flags.contains("\\Seen")).count() as u32,
                _ => continue,
            };
            o.push(format!("{k} {v}"));
        }
        self.line(&format!("* STATUS {} ({})", proto::qstr(&name), o.join(" ")))?;
        Ok("OK".into())
    }

    fn select(&mut self, arg: &str, examine: bool) -> Result<String> {
        self.sel = None;
        let name = proto::tokens(arg).into_iter().next().unwrap_or_default();
        let (n, id, validity) = self.find(&name)?;
        let rows = self.sync(n, &id)?;
        let next = self.st.uidnext(n)?;
        let path = self.path(n)?;
        let ro = examine || Grant::check(&self.app.write, &path).is_err();
        let mut words: Vec<&str> = rows
            .iter()
            .flat_map(|r| r.flags.split(' '))
            .filter(|f| !f.is_empty() && !f.starts_with(['\\', '$']))
            .collect();
        words.sort_unstable();
        words.dedup();
        let words: String = words.iter().map(|w| format!(" {w}")).collect();
        self.line(&format!(
            "* FLAGS (\\Seen \\Flagged \\Answered \\Deleted \\Draft $Forwarded{words})"
        ))?;
        self.line(&if ro {
            "* OK [PERMANENTFLAGS ()] read-only".to_string()
        } else {
            format!("* OK [PERMANENTFLAGS (\\Seen \\Flagged \\Answered \\Deleted{words} \\*)] writable")
        })?;
        self.line(&format!("* {} EXISTS", rows.len()))?;
        self.line("* 0 RECENT")?;
        self.line(&format!("* OK [UIDVALIDITY {validity}] v"))?;
        self.line(&format!("* OK [UIDNEXT {next}] n"))?;
        let moves = self.app.move_from.contains(&path);
        self.sel = Some(Sel {
            n,
            id,
            rows,
            validity,
            path,
            ro,
            examine,
        });
        Ok(if ro && (examine || !moves) {
            "OK [READ-ONLY] selected"
        } else {
            "OK [READ-WRITE] selected"
        }
        .into())
    }

    fn path(&self, n: i64) -> Result<String> {
        for (p, _) in self.st.folders()? {
            if self.st.find(&p)?.is_some_and(|f| f.0 == n) {
                return Ok(p);
            }
        }
        bail!("no such folder")
    }

    fn target(&self, set: &str) -> Result<(Grant, i64, Vec<Row>)> {
        let idx = self.pick(set, true)?;
        let s = self.sel.as_ref().unwrap();
        if s.ro {
            bail!("[NOPERM] read-only")
        }
        Ok((
            Grant::check(&self.app.write, &s.path)?,
            s.n,
            idx.into_iter().map(|i| s.rows[i].clone()).collect(),
        ))
    }

    fn movable_rows(&self, set: &str) -> Result<(Grant, i64, Vec<Row>)> {
        let s = self.sel.as_ref().ok_or_else(|| anyhow!("no folder selected"))?;
        if s.examine
            || !self.app.move_from.contains(&s.path)
            || Grant::check(&self.app.write, &s.path).is_ok()
        {
            return self.target(set);
        }
        let g = Grant::check(&self.app.move_from, &s.path)?;
        let rows: Vec<Row> = self
            .pick(set, true)?
            .into_iter()
            .map(|i| s.rows[i].clone())
            .collect();
        // Clients that tidy up after sending would otherwise move the only sent copy away.
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)?
            .as_secs() as i64;
        if rows
            .iter()
            .any(|r| crate::ics::parse_utc(&r.received).is_none_or(|t| now - t < 3600))
        {
            bail!("[NOPERM] messages from the last hour cannot be moved out of this folder")
        }
        Ok((g, s.n, rows))
    }

    fn store(&mut self, arg: &str) -> Result<String> {
        let t = proto::tokens(arg);
        if t.len() < 3 {
            bail!("incomplete STORE")
        }
        let (g, n, rows) = self.target(&t[0])?;
        let op = t[1].to_ascii_uppercase();
        let want = upper_list(&t[2..].join(" "));
        let (add, replace) = match op.trim_end_matches(".SILENT") {
            "+FLAGS" => (true, false),
            "-FLAGS" => (false, false),
            "FLAGS" => (true, true),
            _ => bail!("invalid STORE mode"),
        };
        let list = t[2..].join(" ");
        let list = list.trim();
        let list = list
            .strip_prefix('(')
            .and_then(|x| x.strip_suffix(')'))
            .unwrap_or(list);
        let words: Vec<String> = proto::tokens(list)
            .into_iter()
            .filter(|w| proto::is_keyword(w))
            .collect();
        let eq = |a: &str, b: &str| a.eq_ignore_ascii_case(b);
        let has = |r: &Row, w: &str| r.flags.split(' ').any(|f| eq(f, w));
        let settled = |r: &Row| {
            words.iter().all(|w| has(r, w) == add)
                && (!replace
                    || r.flags
                        .split(' ')
                        .filter(|f| proto::is_keyword(f))
                        .all(|f| words.iter().any(|w| eq(w, f))))
        };
        let mut res = Ok(());
        let todo: Vec<String> = rows
            .iter()
            .filter(|r| !settled(r))
            .map(|r| r.item.clone())
            .collect();
        if !todo.is_empty() {
            res = self.ews.edit_keywords(&g, &todo, |mut c| {
                if replace {
                    c.retain(|x| !proto::is_keyword(x) || words.iter().any(|w| eq(w, x)))
                }
                if add {
                    for w in &words {
                        if !c.iter().any(|x| eq(x, w)) {
                            c.push(w.clone())
                        }
                    }
                } else {
                    c.retain(|x| !words.iter().any(|w| eq(w, x)))
                }
                c
            });
        }
        for (name, f) in [
            ("\\Seen", Some(Flag::Seen)),
            ("\\Flagged", Some(Flag::Flagged)),
            ("\\Answered", Some(Flag::Answered)),
            ("\\Deleted", None),
        ] {
            if res.is_err() {
                break;
            }
            let has = want.iter().any(|w| w.eq_ignore_ascii_case(name));
            if !has && !replace {
                continue;
            }
            let on = if replace { has } else { add };
            let ch: Vec<&Row> = rows.iter().filter(|r| r.flags.contains(name) != on).collect();
            if ch.is_empty() {
                continue;
            }
            res = match f {
                Some(f) => {
                    self.ews
                        .set_flag(&g, &ch.iter().map(|r| r.item.clone()).collect::<Vec<_>>(), f, on)
                }
                None => ch.iter().try_for_each(|r| self.st.set_deleted(n, r.uid, on)),
            };
            if res.is_err() {
                break;
            }
        }
        let uids: Vec<u32> = rows.iter().map(|r| r.uid).collect();
        self.settle(res, |now| {
            now.iter()
                .filter(|r| uids.binary_search(&r.uid).is_ok())
                .all(|r| {
                    settled(r)
                        && ["\\Seen", "\\Flagged", "\\Answered", "\\Deleted"]
                            .iter()
                            .all(|f| {
                                let has = want.iter().any(|w| w.eq_ignore_ascii_case(f));
                                if !has && !replace {
                                    true
                                } else {
                                    r.flags.contains(f) == if replace { has } else { add }
                                }
                            })
                })
        })
    }

    fn settle(&mut self, res: Result<()>, done: impl Fn(&[Row]) -> bool) -> Result<String> {
        let seen = self.refresh();
        match (res, seen) {
            (Ok(()), s) => {
                if let Err(e) = s {
                    log::warn("imap", format_args!("write succeeded, refresh failed: {e:#}"))
                }
                Ok("OK".into())
            }
            (Err(_), Err(s)) => Err(s),
            (Err(e), Ok(())) => {
                if self.sel.as_ref().is_some_and(|s| done(&s.rows)) {
                    log::warn(
                        "imap",
                        format_args!("request failed but the desired state exists: {e:#}"),
                    );
                    return Ok("OK".into());
                }
                if crate::ews::is_net(&e) {
                    bail!("outcome could not be verified: {e:#}")
                }
                Err(e)
            }
        }
    }

    fn transfer(&mut self, arg: &str, mv: bool) -> Result<String> {
        let t = proto::tokens(arg);
        if t.len() != 2 {
            bail!("incomplete command")
        }
        let (g, n, rows) = if mv {
            self.movable_rows(&t[0])?
        } else {
            self.target(&t[0])?
        };
        let (dn, did, dval) = self.find(&t[1]).map_err(|e| anyhow!("[TRYCREATE] {e}"))?;
        let dg = Grant::check(&self.app.write, &self.path(dn)?)?;
        if dn == n && mv {
            bail!("source and destination are the same")
        }
        if rows.is_empty() {
            return Ok("OK".into());
        }
        let ids: Vec<String> = rows.iter().map(|r| r.item.clone()).collect();
        let uids: Vec<u32> = rows.iter().map(|r| r.uid).collect();
        // The lock stops other sessions from assigning UIDs between the move and the sync.
        let l = lock();
        let mut key = None;
        let mut wanted = Vec::new();
        let mut before = 0;
        if !mv {
            wanted = self.message_ids(n, &rows)?;
            let k = format!("copy {n} {dn} {}", ids.join(","));
            self.st
                .sync_locked(&l, &mut self.ews, dn, &did, &[], |_| Ok(()))?;
            if let Some(b) = self.st.intent(&k)?
                && let Some(d) = self.copied(dn, b, &wanted)?
            {
                log::info(
                    "imap",
                    format_args!("COPY was already completed by an earlier attempt"),
                );
                self.st.clear_intent(&k);
                return Ok(format!("OK [COPYUID {dval} {} {}] done", join(&uids), join(&d)));
            }
            before = self.st.uidnext(dn)?;
            self.st.set_intent(&k, before)?;
            key = Some(k);
        }
        let new = self.ews.transfer(&g, &dg, &ids, &did, mv);
        if let (Some(k), Err(e)) = (&key, &new)
            && crate::ews::is_net(e)
        {
            log::warn(
                "imap",
                format_args!("COPY response lost, looking in the destination: {e:#}"),
            );
            let mut found = None;
            for wait in [0, 1, 3] {
                std::thread::sleep(Duration::from_secs(wait));
                self.st
                    .sync_locked(&l, &mut self.ews, dn, &did, &[], |_| Ok(()))?;
                found = self.copied(dn, before, &wanted)?;
                if found.is_some() {
                    break;
                }
            }
            if let Some(d) = found {
                self.st.clear_intent(k);
                return Ok(format!("OK [COPYUID {dval} {} {}] done", join(&uids), join(&d)));
            }
        }
        if let Some(k) = &key {
            self.st.clear_intent(k)
        }
        let mut code = String::new();
        if let Ok(v) = &new {
            match self
                .st
                .sync_locked(&l, &mut self.ews, dn, &did, v, |_| Ok(()))
                .and_then(|_| {
                    v.iter()
                        .map(|i| self.st.uid_of(dn, i))
                        .collect::<Result<Vec<_>>>()
                }) {
                Ok(d) if d.iter().all(Option::is_some) => {
                    code = format!(
                        "[COPYUID {dval} {} {}] ",
                        join(&uids),
                        join(&d.into_iter().flatten().collect::<Vec<_>>())
                    );
                }
                Ok(_) => {}
                Err(e) => log::warn(
                    "imap",
                    format_args!("transfer succeeded, destination sync failed: {e:#}"),
                ),
            }
        }
        drop(l);
        if mv && !code.is_empty() {
            self.line(&format!("* OK {code}moved"))?;
            code.clear()
        }
        self.settle(new.map(|_| ()), |now| {
            mv && !now.iter().any(|r| uids.binary_search(&r.uid).is_ok())
        })?;
        Ok(format!("OK {code}done"))
    }

    fn message_ids(&mut self, n: i64, rows: &[Row]) -> Result<Vec<Option<String>>> {
        let m = self.st.metas(&mut self.ews, n, rows)?;
        Ok(rows
            .iter()
            .map(|r| m.get(&r.uid).and_then(|c| proto::envelope_id(&c.envelope)))
            .collect())
    }

    fn copied(&mut self, n: i64, from: u32, wanted: &[Option<String>]) -> Result<Option<Vec<u32>>> {
        let new: Vec<Row> = self.st.rows(n)?.into_iter().filter(|r| r.uid >= from).collect();
        let have = self.message_ids(n, &new)?;
        let mut used = vec![false; new.len()];
        let mut out = Vec::new();
        for w in wanted {
            let hit = (0..new.len()).find(|i| !used[*i] && w.is_some() && have[*i] == *w);
            let Some(i) = hit else { return Ok(None) };
            used[i] = true;
            out.push(new[i].uid);
        }
        Ok(Some(out))
    }

    fn expunge(&mut self, set: Option<&str>) -> Result<String> {
        let (g, _, mut rows) = self.target(set.unwrap_or("1:*"))?;
        rows.retain(|r| r.flags.contains("\\Deleted"));
        let ids: Vec<String> = rows.iter().map(|r| r.item.clone()).collect();
        let res = self.ews.delete(&g, &ids);
        self.settle(res, |now| {
            !now.iter().any(|r| rows.iter().any(|x| x.uid == r.uid))
        })
    }

    fn append(&mut self, arg: &str) -> Result<String> {
        let m = std::mem::take(&mut self.lit);
        let t = proto::tokens(arg);
        let (n, id, val) = self
            .find(t.first().map(String::as_str).unwrap_or(""))
            .map_err(|e| anyhow!("[TRYCREATE] {e}"))?;
        let g = Grant::check(&self.app.write, &self.path(n)?)?;
        if m.is_empty() {
            bail!("empty message")
        }
        let seen = t
            .get(1)
            .is_some_and(|f| f.to_ascii_uppercase().contains("\\SEEN"));
        self.st.sync(&mut self.ews, n, &id, |_| Ok(()))?;
        let want = [proto::message_id(&m).map(|k| proto::quote(&k))];
        let key = format!(
            "append {n} {}",
            proto::fingerprint(want[0].as_deref().unwrap_or(""), &[], &m)
        );
        if let Some(b) = self.st.intent(&key)?
            && let Some(u) = self.copied(n, b, &want)?
        {
            log::info(
                "imap",
                format_args!("APPEND was already completed by an earlier attempt"),
            );
            self.st.clear_intent(&key);
            return Ok(format!("OK [APPENDUID {val} {}] done", join(&u)));
        }
        let before = self.st.uidnext(n)?;
        self.st.set_intent(&key, before)?;
        let item = match self.ews.save(&g, &id, &m, seen) {
            Ok(i) => i,
            Err(e) if crate::ews::is_net(&e) => {
                log::warn(
                    "imap",
                    format_args!("APPEND response lost, searching by Message-ID: {e:#}"),
                );
                let mut found = None;
                for wait in [0, 1, 3] {
                    std::thread::sleep(Duration::from_secs(wait));
                    self.st.sync(&mut self.ews, n, &id, |_| Ok(()))?;
                    found = self.copied(n, before, &want)?;
                    if found.is_some() {
                        break;
                    }
                }
                self.st.clear_intent(&key);
                match found {
                    Some(u) => return Ok(format!("OK [APPENDUID {val} {}] done", join(&u))),
                    None => bail!("not saved: {e:#}"),
                }
            }
            Err(e) => {
                self.st.clear_intent(&key);
                return Err(e);
            }
        };
        self.st.clear_intent(&key);
        if let Err(e) = self.st.sync(&mut self.ews, n, &id, |_| Ok(())) {
            log::warn("imap", format_args!("append succeeded, sync failed: {e:#}"))
        }
        Ok(match self.st.uid_of(n, &item) {
            Ok(Some(u)) => format!("OK [APPENDUID {val} {u}] done"),
            _ => "OK".into(),
        })
    }

    fn create(&mut self, arg: &str) -> Result<String> {
        let name = proto::tokens(arg).into_iter().next().unwrap_or_default();
        let name = proto::from_utf7(&name)
            .filter(|n| !n.is_empty())
            .ok_or_else(|| anyhow!("invalid folder name"))?;
        let g = Grant::check(&self.app.write, &name)?;
        let (parent, leaf) = match name.rsplit_once('/') {
            Some((p, l)) => (Some(self.find(&proto::utf7(p))?.1), l),
            None => (None, name.as_str()),
        };
        self.ews.create_folder(&g, parent.as_deref(), leaf)?;
        let f = self.ews.folders()?;
        self.st.set_folders(&f)?;
        Ok("OK".into())
    }

    fn movable(&mut self, name: &str) -> Result<(Grant, String, String)> {
        let f = self.ews.folders()?;
        self.st.set_folders(&f)?;
        let (n, id, _) = self.find(name)?;
        let path = self.path(n)?;
        let g = Grant::check(&self.app.write, &path)?;
        let folder = f.iter().find(|x| x.id == id);
        if folder.is_none_or(|x| x.role.is_some()) {
            bail!("[NOPERM] this folder cannot be renamed or deleted")
        }
        if f.iter().any(|x| x.parent == id) {
            bail!("[NOPERM] the folder has subfolders")
        }
        Ok((g, id, path))
    }

    fn placed(&mut self, res: Result<()>, id: &str, path: &str) -> Result<String> {
        let f = self.ews.folders()?;
        self.st.set_folders(&f)?;
        let there = self.st.find(path)?.is_some_and(|x| x.1 == id);
        match res {
            Err(e) if !there => {
                if crate::ews::is_net(&e) {
                    bail!("outcome could not be verified: {e:#}")
                }
                Err(e)
            }
            r => {
                if let Err(e) = r {
                    log::warn(
                        "imap",
                        format_args!("request failed but the desired state exists: {e:#}"),
                    )
                }
                Ok("OK".into())
            }
        }
    }

    fn rename(&mut self, arg: &str) -> Result<String> {
        let t = proto::tokens(arg);
        if t.len() != 2 {
            bail!("incomplete command")
        }
        let to = proto::from_utf7(&t[1])
            .filter(|n| !n.is_empty())
            .ok_or_else(|| anyhow!("invalid folder name"))?;
        let (g, id, from) = self.movable(&t[0])?;
        let new = Grant::check(&self.app.write, &to)?;
        if self.find(&t[1]).is_ok() {
            bail!("[ALREADYEXISTS] folder exists")
        }
        let cut = |p: &str| match p.rsplit_once('/') {
            Some((a, b)) => (Some(a.to_string()), b.to_string()),
            None => (None, p.to_string()),
        };
        let ((old_parent, old_leaf), (parent, leaf)) = (cut(&from), cut(&to));
        if leaf.is_empty() {
            bail!("invalid folder name")
        }
        let res = match (parent == old_parent, leaf == old_leaf, &parent) {
            (true, _, _) => self.ews.rename_folder(&g, &new, &id, &leaf),
            (_, true, Some(p)) => {
                let to = self
                    .st
                    .find(p)?
                    .ok_or_else(|| anyhow!("[NONEXISTENT] no such parent"))?;
                self.ews.move_folder(&g, &new, &id, &to.1)
            }
            _ => bail!("[CANNOT] a folder can be renamed or moved into another, not both at once"),
        };
        self.placed(res, &id, &to)
    }

    fn delete_folder(&mut self, arg: &str) -> Result<String> {
        let name = proto::tokens(arg).into_iter().next().unwrap_or_default();
        let (g, id, path) = self.movable(&name)?;
        let trash = self
            .st
            .folders()?
            .into_iter()
            .find(|f| f.1.as_deref() == Some("\\Trash"))
            .ok_or_else(|| anyhow!("no trash folder"))?
            .0;
        if path.starts_with(&format!("{trash}/")) {
            bail!("[NOPERM] folders in the trash are not deleted permanently")
        }
        let tg = Grant::check(&self.app.write, &trash)?;
        let to = self.st.find(&trash)?.ok_or_else(|| anyhow!("no trash folder"))?;
        let leaf = path.rsplit('/').next().unwrap_or(&path);
        let target = format!("{trash}/{leaf}");
        if self.st.find(&target)?.is_some() {
            bail!("[ALREADYEXISTS] the trash has a folder with this name")
        }
        let res = self.ews.move_folder(&g, &tg, &id, &to.1);
        self.placed(res, &id, &target)
    }

    fn refresh(&mut self) -> Result<()> {
        let Some(sel) = self.sel.take() else { return Ok(()) };
        let res = self.diff(&sel);
        let rows = match &res {
            Ok(r) => r.clone(),
            Err(_) => sel.rows.clone(),
        };
        self.sel = Some(Sel { rows, ..sel });
        res.map(|_| ())
    }

    fn diff(&mut self, sel: &Sel) -> Result<Vec<Row>> {
        self.st.sync(&mut self.ews, sel.n, &sel.id, |_| Ok(()))?;
        let new = self.st.rows(sel.n)?;
        let mut kept = sel.rows.clone();
        for i in (0..kept.len()).rev() {
            if new.binary_search_by_key(&kept[i].uid, |r| r.uid).is_err() {
                kept.remove(i);
                self.line(&format!("* {} EXPUNGE", i + 1))?;
            }
        }
        if new.len() != kept.len() {
            self.line(&format!("* {} EXISTS", new.len()))?
        }
        for (i, (a, b)) in kept.iter().zip(&new).enumerate() {
            if a.flags != b.flags {
                self.line(&format!("* {} FETCH (UID {} FLAGS ({}))", i + 1, b.uid, b.flags))?
            }
        }
        self.w.flush()?;
        Ok(new)
    }

    fn idle(&mut self) -> Result<String> {
        self.line("+ idling")?;
        self.w.flush()?;
        let signals = match &self.sel {
            Some(s) => {
                if self.watch.as_ref().is_none_or(|w| w.folder != s.id) {
                    self.watch = Some(watch(self.app.clone(), s.id.clone()));
                }
                self.watch.as_ref().map(|w| w.signals.clone()).unwrap_or_default()
            }
            None => Default::default(),
        };
        self.r
            .get_ref()
            .set_read_timeout(Some(Duration::from_millis(500)))?;
        let mut b = Vec::new();
        let mut last = Instant::now();
        let r = loop {
            match self.r.read_until(b'\n', &mut b) {
                Ok(0) => break Err(std::io::Error::from(ErrorKind::UnexpectedEof).into()),
                Ok(_) => break Ok("OK".to_string()),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    let live = signals.live.load(Ordering::SeqCst);
                    let wait = if live { POLL_STREAMING } else { POLL };
                    if !signals.changed.swap(false, Ordering::SeqCst) && last.elapsed() < wait {
                        continue;
                    }
                    last = Instant::now();
                    if let Err(e) = self.refresh() {
                        if crate::ews::is_net(&e) {
                            break Err(e);
                        }
                        log::warn("imap", format_args!("idle: {e:#}"))
                    }
                }
                Err(e) => break Err(e.into()),
            }
        };
        self.r.get_ref().set_read_timeout(None)?;
        r
    }

    fn pick(&self, set: &str, uid: bool) -> Result<Vec<usize>> {
        let s = self.sel.as_ref().ok_or_else(|| anyhow!("no folder selected"))?;
        let max = if uid {
            s.rows.last().map_or(0, |r| r.uid)
        } else {
            s.rows.len() as u32
        };
        let rs = proto::set(set, max).ok_or_else(|| anyhow!("invalid sequence set"))?;
        Ok((0..s.rows.len())
            .filter(|i| {
                let k = if uid { s.rows[*i].uid } else { *i as u32 + 1 };
                rs.iter().any(|(a, b)| *a <= k && k <= *b)
            })
            .collect())
    }

    fn search(&mut self, arg: &str, uid: bool) -> Result<String> {
        let key = Key::parse(arg)?;
        let (n, id, rows) = {
            let s = self.sel.as_ref().ok_or_else(|| anyhow!("no folder selected"))?;
            (s.n, s.id.clone(), s.rows.clone())
        };
        let mut texts = Vec::new();
        let mut sets = Vec::new();
        key.walk(&mut |k| match k {
            Key::Body(t) | Key::FullText(t) if !texts.contains(t) => texts.push(t.clone()),
            Key::Uid(s) => sets.push((s.clone(), true)),
            Key::Seq(s) => sets.push((s.clone(), false)),
            _ => {}
        });
        let mut bodies = HashMap::new();
        for t in texts {
            let ids: HashSet<String> = self.ews.find_body(&id, &t)?.into_iter().collect();
            bodies.insert(t, ids);
        }
        let mut picked = HashMap::new();
        for (s, u) in sets {
            let p: HashSet<usize> = self.pick(&s, u)?.into_iter().collect();
            picked.insert((s, u), p);
        }
        let metas = if key.needs_headers() {
            self.st.metas(&mut self.ews, n, &rows)?
        } else {
            Default::default()
        };
        let none = Decoded::default();
        let mut hits = Vec::new();
        for (i, r) in rows.iter().enumerate() {
            let d = metas.get(&r.uid).map(|c| Decoded::new(&c.headers));
            let cx = Cx {
                i,
                r,
                d: d.as_ref().unwrap_or(&none),
                bodies: &bodies,
                picked: &picked,
            };
            if cx.hit(&key) {
                hits.push(i)
            }
        }
        let o: String = hits
            .iter()
            .map(|k| format!(" {}", if uid { rows[*k].uid } else { *k as u32 + 1 }))
            .collect();
        self.line(&format!("* SEARCH{o}"))?;
        Ok("OK".into())
    }

    fn mime(&mut self, n: i64, val: u32, r: &Row) -> Result<File> {
        let p = self
            .app
            .data
            .join("cache")
            .join(format!("{n}-{val}-{}.eml", r.uid));
        if let Ok(f) = cache::open(&p) {
            return Ok(f);
        }
        let tmp = p.with_extension(format!("tmp{:?}", std::thread::current().id()));
        let mut w = std::io::BufWriter::new(
            std::fs::OpenOptions::new()
                .write(true)
                .create(true)
                .truncate(true)
                .mode(0o600)
                .open(&tmp)?,
        );
        if let Err(e) = self.ews.mime(&r.item, &mut w).and_then(|_| Ok(w.flush()?)) {
            let _ = std::fs::remove_file(&tmp);
            return Err(e);
        }
        let f = File::open(&tmp)?; // stays readable even if pruning deletes the file
        std::fs::rename(&tmp, &p)?;
        if let Err(e) = cache::prune(&self.app.data.join("cache"), self.app.cache_limit) {
            log::warn("imap", format_args!("cleanup: {e}"))
        }
        Ok(f)
    }

    fn fetch(&mut self, arg: &str, uid: bool) -> Result<String> {
        let (set, what) = arg.split_once(' ').ok_or_else(|| anyhow!("incomplete command"))?;
        let mut attrs = upper_list(what);
        if uid && !attrs.iter().any(|a| a == "UID") {
            attrs.insert(0, "UID".into())
        }
        for a in &attrs {
            let base = a.split('<').next().unwrap();
            let ok = matches!(
                base,
                "UID"
                    | "FLAGS"
                    | "INTERNALDATE"
                    | "RFC822.SIZE"
                    | "ENVELOPE"
                    | "RFC822"
                    | "RFC822.HEADER"
                    | "RFC822.TEXT"
                    | "BODY[]"
                    | "BODY.PEEK[]"
                    | "BODY[HEADER]"
                    | "BODY.PEEK[HEADER]"
                    | "BODY[TEXT]"
                    | "BODY.PEEK[TEXT]"
            ) || base.starts_with("BODY[HEADER.FIELDS")
                || base.starts_with("BODY.PEEK[HEADER.FIELDS")
                || matches!(base, "BODY" | "BODYSTRUCTURE")
                || numbered(base).is_some();
            if !ok {
                bail!("FETCH {a} is not supported")
            }
        }
        let meta = attrs
            .iter()
            .any(|a| a == "ENVELOPE" || (a.contains("HEADER") && !needs_tree(a)));
        let full = attrs.iter().any(|a| {
            a.contains("[]") || a.contains("TEXT") || a == "RFC822" || needs_tree(a) && !is_structure(a)
        });
        let tree = attrs.iter().any(|a| needs_tree(a) && !is_structure(a));
        let structure = attrs.iter().any(|a| is_structure(a));
        let mark: Vec<u32> = match &self.sel {
            Some(s) if uid && !s.ro && attrs.iter().any(|a| sets_seen(a)) => self
                .pick(set, uid)?
                .into_iter()
                .filter(|i| !s.rows[*i].flags.contains("\\Seen"))
                .map(|i| s.rows[i].uid)
                .collect(),
            _ => Vec::new(),
        };
        let idx = self.pick(set, uid)?;
        let (n, val) = self.sel.as_ref().map(|s| (s.n, s.validity)).unwrap();
        for ch in idx.rchunks(100) {
            let rows: Vec<(usize, Row)> = {
                let s = self.sel.as_ref().unwrap();
                ch.iter().map(|i| (*i, s.rows[*i].clone())).collect()
            };
            let only: Vec<Row> = rows.iter().map(|r| r.1.clone()).collect();
            let metas = if meta {
                self.st.metas(&mut self.ews, n, &only)?
            } else {
                Default::default()
            };
            for (i, r) in rows {
                let m = metas.get(&r.uid);
                if meta && m.is_none() {
                    continue;
                }
                let mut known = match structure {
                    true => self.st.structure(n, r.uid)?,
                    false => None,
                };
                let missing = structure && known.is_none();
                let mut body = if full || missing {
                    Some(self.mime(n, val, &r)?)
                } else {
                    None
                };
                let blen = match &body {
                    Some(f) => f.metadata()?.len(),
                    None => 0,
                };
                let parsed = match &mut body {
                    Some(f) if tree || missing => {
                        let mut b = Vec::new();
                        f.read_to_end(&mut b)?;
                        let p = mime::Part::parse(&b);
                        Some((b, p))
                    }
                    _ => None,
                };
                if let (true, Some((b, p))) = (missing, &parsed) {
                    let s = (p.structure(b, false), p.structure(b, true));
                    self.st.set_structure(n, r.uid, &s)?;
                    known = Some(s);
                }
                let mut o: Vec<u8> = format!("* {} FETCH (", i + 1).into();
                for (k, a) in attrs.iter().enumerate() {
                    if k > 0 {
                        o.push(b' ')
                    }
                    match a.as_str() {
                        "UID" => o.extend(format!("UID {}", r.uid).bytes()),
                        "FLAGS" => o.extend(format!("FLAGS ({})", r.flags).bytes()),
                        "INTERNALDATE" => {
                            o.extend(format!("INTERNALDATE \"{}\"", proto::internal(&r.received)).bytes())
                        }
                        "RFC822.SIZE" => {
                            o.extend(format!("RFC822.SIZE {}", if full { blen } else { r.size }).bytes())
                        }
                        "ENVELOPE" => o.extend(format!("ENVELOPE {}", m.unwrap().envelope).bytes()),
                        "BODY" | "BODYSTRUCTURE" => {
                            let s = known.as_ref().unwrap();
                            o.extend(format!("{a} {}", if a == "BODY" { &s.0 } else { &s.1 }).bytes())
                        }
                        _ => {
                            let (base, part) = a.split_once('<').map_or((a.as_str(), None), |(b, p)| {
                                (b, p.trim_end_matches('>').split_once('.'))
                            });
                            let name = base.replace(".PEEK", "");
                            if part.is_none() && (base.ends_with("[]") || base == "RFC822") {
                                let f = body.as_mut().unwrap();
                                f.seek(SeekFrom::Start(0))?;
                                o.extend(format!("{name} {{{blen}}}\r\n").bytes());
                                self.w.write_all(&o)?;
                                o.clear();
                                if std::io::copy(&mut f.take(blen), &mut self.w)? != blen {
                                    return Err(std::io::Error::from(ErrorKind::UnexpectedEof).into());
                                }
                                continue;
                            }
                            let data: Vec<u8> = if let Some(spec) = numbered(base) {
                                let (b, p) = parsed.as_ref().unwrap();
                                match p.section(b, spec) {
                                    Some(d) => d.to_vec(),
                                    None => {
                                        o.extend(format!("{name} NIL").bytes());
                                        continue;
                                    }
                                }
                            } else if base.contains("HEADER.FIELDS") {
                                let l = base
                                    .split_once('(')
                                    .and_then(|x| x.1.split_once(')'))
                                    .map_or("", |x| x.0);
                                let w: Vec<String> = proto::tokens(l)
                                    .iter()
                                    .map(|s| s.trim_matches('"').to_string())
                                    .collect();
                                proto::fields(&m.unwrap().headers, &w, base.contains("FIELDS.NOT")).into()
                            } else if base.contains("HEADER") {
                                format!("{}\r\n", m.unwrap().headers).into()
                            } else {
                                let f = body.as_mut().unwrap();
                                f.seek(SeekFrom::Start(0))?;
                                let mut b = Vec::new();
                                f.read_to_end(&mut b)?;
                                if base.contains("TEXT") {
                                    let s = b
                                        .windows(4)
                                        .position(|w| w == b"\r\n\r\n")
                                        .map_or(b.len(), |p| p + 4);
                                    b.drain(..s);
                                }
                                b
                            };
                            let (d, suf) = match part
                                .and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)))
                            {
                                Some((a, l)) => {
                                    let s = a.min(data.len());
                                    (&data[s..s.saturating_add(l).min(data.len())], format!("<{a}>"))
                                }
                                None => (&data[..], String::new()),
                            };
                            o.extend(format!("{name}{suf} {{{}}}\r\n", d.len()).bytes());
                            o.extend_from_slice(d);
                        }
                    }
                }
                o.extend_from_slice(b")\r\n");
                self.w.write_all(&o)?;
            }
            self.w.flush()?;
        }
        if !mark.is_empty() {
            let u: Vec<String> = mark.iter().map(u32::to_string).collect();
            if let Err(e) = self.store(&format!("{} +FLAGS.SILENT (\\Seen)", u.join(","))) {
                log::warn("imap", format_args!("marking as read failed: {e:#}"))
            }
        }
        Ok("OK".into())
    }
}
