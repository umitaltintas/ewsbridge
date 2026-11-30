use crate::{
    App, cache,
    ews::{Ews, Flag, Grant},
    proto,
    store::{Row, Store, lock},
};
use anyhow::{Result, anyhow, bail};
use std::{
    fs::File,
    io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write},
    net::{TcpListener, TcpStream},
    os::unix::fs::OpenOptionsExt,
    sync::Arc,
    time::{Duration, Instant},
};

const CAPS: &str = "IMAP4rev1 IDLE UIDPLUS MOVE SPECIAL-USE NAMESPACE UNSELECT";
const POLL: Duration = Duration::from_secs(30);

struct Sel {
    n: i64,
    id: String,
    rows: Vec<Row>,
    validity: u32,
    path: String,
    ro: bool,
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
}

pub fn serve(app: Arc<App>, addr: &str) -> Result<()> {
    let l = TcpListener::bind(addr)?;
    if !l.local_addr()?.ip().is_loopback() {
        bail!("refusing to listen on a non-loopback address")
    }
    eprintln!("IMAP {addr} (writable folders: {:?})", app.write);
    for s in l.incoming() {
        let (app, s) = (app.clone(), s?);
        std::thread::spawn(move || {
            if let Err(e) = session(app, s) {
                eprintln!("session: {e:#}")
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
            eprintln!("{} {:?}", rest.chars().take(220).collect::<String>(), t.elapsed())
        }
        match r {
            Ok(s) => {
                x.line(&format!("{tag} {}", if s == "OK" { "OK done" } else { &s }))?;
            }
            Err(e) if e.downcast_ref::<std::io::Error>().is_some() => return Err(e),
            Err(e) if crate::ews::is_net(&e) => {
                // Clients treat NO as permanent; dropping the connection tells them to retry later.
                eprintln!("{name}: network: {e:#}");
                x.line("* BYE server unreachable")?;
                x.w.flush()?;
                break;
            }
            Err(e) => {
                eprintln!("{name}: {e:#}");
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
            u => vec![u.to_string()],
        })
        .collect()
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
                let ok = t.len() == 2
                    && t[1].len() == self.app.token.len()
                    && t[1]
                        .bytes()
                        .zip(self.app.token.bytes())
                        .fold(0, |a, (x, y)| a | (x ^ y))
                        == 0;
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
                    eprintln!("NOOP: {e:#}");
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
            "STORE" | "COPY" | "MOVE" | "DELETE" | "RENAME" => bail!("[NOPERM] read-only"),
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
        self.line("* FLAGS (\\Seen \\Flagged \\Answered \\Deleted \\Draft)")?;
        self.line(if ro {
            "* OK [PERMANENTFLAGS ()] read-only"
        } else {
            "* OK [PERMANENTFLAGS (\\Seen \\Flagged \\Answered \\Deleted)] writable"
        })?;
        self.line(&format!("* {} EXISTS", rows.len()))?;
        self.line("* 0 RECENT")?;
        self.line(&format!("* OK [UIDVALIDITY {validity}] v"))?;
        self.line(&format!("* OK [UIDNEXT {next}] n"))?;
        self.sel = Some(Sel {
            n,
            id,
            rows,
            validity,
            path,
            ro,
        });
        Ok(if ro {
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
        let mut res = Ok(());
        for (name, f) in [
            ("\\Seen", Some(Flag::Seen)),
            ("\\Flagged", Some(Flag::Flagged)),
            ("\\Answered", Some(Flag::Answered)),
            ("\\Deleted", None),
        ] {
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
                    ["\\Seen", "\\Flagged", "\\Answered", "\\Deleted"]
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
                    eprintln!("write succeeded, refresh failed: {e:#}")
                }
                Ok("OK".into())
            }
            (Err(_), Err(s)) => Err(s),
            (Err(e), Ok(())) => {
                if self.sel.as_ref().is_some_and(|s| done(&s.rows)) {
                    eprintln!("request failed but the desired state exists: {e:#}");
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
        let (g, n, rows) = self.target(&t[0])?;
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
        let new = self.ews.transfer(&g, &dg, &ids, &did, mv);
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
                    let j = |x: &[u32]| x.iter().map(u32::to_string).collect::<Vec<_>>().join(",");
                    code = format!(
                        "[COPYUID {dval} {} {}] ",
                        j(&uids),
                        j(&d.into_iter().flatten().collect::<Vec<_>>())
                    );
                }
                Ok(_) => {}
                Err(e) => eprintln!("transfer succeeded, destination sync failed: {e:#}"),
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
        let before = self.st.uidnext(n)?;
        let item = match self.ews.save(&g, &id, &m, seen) {
            Ok(i) => i,
            Err(e) if crate::ews::is_net(&e) => {
                eprintln!("APPEND response lost, searching by Message-ID: {e:#}");
                self.st.sync(&mut self.ews, n, &id, |_| Ok(()))?;
                let new: Vec<Row> = self.st.rows(n)?.into_iter().filter(|r| r.uid >= before).collect();
                let metas = self.st.metas(&mut self.ews, n, &new)?;
                let hit = proto::message_id(&m).and_then(|k| {
                    new.iter().find(|r| {
                        metas
                            .get(&r.uid)
                            .is_some_and(|c| c.envelope.ends_with(&format!("{})", proto::quote(&k))))
                    })
                });
                match hit {
                    Some(r) => return Ok(format!("OK [APPENDUID {val} {}] done", r.uid)),
                    None => bail!("not saved: {e:#}"),
                }
            }
            Err(e) => return Err(e),
        };
        if let Err(e) = self.st.sync(&mut self.ews, n, &id, |_| Ok(())) {
            eprintln!("append succeeded, sync failed: {e:#}")
        }
        Ok(match self.st.uid_of(n, &item) {
            Ok(Some(u)) => format!("OK [APPENDUID {val} {u}] done"),
            _ => "OK".into(),
        })
    }

    fn create(&mut self, arg: &str) -> Result<String> {
        let name = proto::tokens(arg).into_iter().next().unwrap_or_default();
        if !name.is_ascii() || name.contains('&') || name.is_empty() {
            bail!("only ASCII folder names are supported")
        }
        let g = Grant::check(&self.app.write, &name)?;
        let (parent, leaf) = match name.rsplit_once('/') {
            Some((p, l)) => (Some(self.find(p)?.1), l),
            None => (None, name.as_str()),
        };
        self.ews.create_folder(&g, parent.as_deref(), leaf)?;
        let f = self.ews.folders()?;
        self.st.set_folders(&f)?;
        Ok("OK".into())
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
        self.r.get_ref().set_read_timeout(Some(POLL))?;
        let mut b = Vec::new();
        let r = loop {
            match self.r.read_until(b'\n', &mut b) {
                Ok(0) => break Err(std::io::Error::from(ErrorKind::UnexpectedEof).into()),
                Ok(_) => break Ok("OK".to_string()),
                Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {
                    if let Err(e) = self.refresh() {
                        if crate::ews::is_net(&e) {
                            break Err(e);
                        }
                        eprintln!("idle: {e:#}")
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
        let mut hits = self.pick("1:*", uid)?;
        let t = proto::tokens(arg);
        let mut i = 0;
        while i < t.len() {
            let rows = &self.sel.as_ref().unwrap().rows;
            match t[i].to_ascii_uppercase().as_str() {
                "ALL" | "UNDELETED" => {}
                "CHARSET" => i += 1,
                "SEEN" => hits.retain(|k| rows[*k].flags.contains("\\Seen")),
                "UNSEEN" => hits.retain(|k| !rows[*k].flags.contains("\\Seen")),
                "FLAGGED" => hits.retain(|k| rows[*k].flags.contains("\\Flagged")),
                "UID" => {
                    i += 1;
                    let p = self.pick(t.get(i).map(String::as_str).unwrap_or(""), true)?;
                    hits.retain(|k| p.binary_search(k).is_ok())
                }
                x if x.starts_with(|c: char| c.is_ascii_digit()) => {
                    let p = self.pick(x, false)?;
                    hits.retain(|k| p.binary_search(k).is_ok())
                }
                x => bail!("SEARCH {x} is not supported"),
            }
            i += 1;
        }
        let rows = &self.sel.as_ref().unwrap().rows;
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
            eprintln!("cache: {e}")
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
                || base.starts_with("BODY.PEEK[HEADER.FIELDS");
            if !ok {
                bail!("FETCH {a} is not supported")
            }
        }
        let meta = attrs.iter().any(|a| a == "ENVELOPE" || a.contains("HEADER"));
        let full = attrs
            .iter()
            .any(|a| a.contains("[]") || a.contains("TEXT") || a == "RFC822");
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
                let mut body = if full { Some(self.mime(n, val, &r)?) } else { None };
                let blen = match &body {
                    Some(f) => f.metadata()?.len(),
                    None => 0,
                };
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
                            let data: Vec<u8> = if base.contains("HEADER.FIELDS") {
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
        Ok("OK".into())
    }
}
