use crate::log;
use crate::{
    App,
    ews::{SendError, SendGrant},
    mime, proto,
};
use anyhow::{Result, bail};
use base64::{Engine, engine::general_purpose::STANDARD};
use std::{
    io::{BufRead, BufReader, Read, Write},
    net::{TcpListener, TcpStream},
    sync::{Arc, Mutex},
    time::Duration,
};

const LIMIT: usize = 40 << 20;
static SENDING: Mutex<()> = Mutex::new(());

pub fn bind(addr: &str) -> Result<TcpListener> {
    let l = TcpListener::bind(addr)?;
    if !l.local_addr()?.ip().is_loopback() {
        bail!("refusing to listen on a non-loopback address")
    }
    Ok(l)
}

pub fn serve(app: Arc<App>, l: TcpListener) {
    for s in l.incoming().flatten() {
        let app = app.clone();
        std::thread::spawn(move || {
            if let Err(e) = session(&app, s) {
                log::warn("smtp", format_args!("session: {e:#}"))
            }
        });
    }
}

fn line(r: &mut BufReader<TcpStream>) -> Result<Option<String>> {
    let mut b = Vec::new();
    if r.take(8192).read_until(b'\n', &mut b)? == 0 {
        return Ok(None);
    }
    if !b.ends_with(b"\n") {
        bail!("line too long")
    }
    Ok(Some(
        String::from_utf8_lossy(&b)
            .trim_end_matches(['\r', '\n'])
            .to_string(),
    ))
}

fn data(r: &mut BufReader<TcpStream>) -> Result<Option<Vec<u8>>> {
    let (mut out, mut over) = (Vec::new(), false);
    let mut start = true;
    loop {
        let mut b = Vec::new();
        if (&mut *r).take(1 << 20).read_until(b'\n', &mut b)? == 0 {
            bail!("connection closed inside DATA")
        }
        if start && b == b".\r\n" {
            return Ok((!over).then_some(out));
        }
        let t: &[u8] = if start && b.starts_with(b".") { &b[1..] } else { &b };
        if out.len() + t.len() > LIMIT {
            over = true;
            out.clear();
        }
        if !over {
            out.extend_from_slice(t);
        }
        start = b.ends_with(b"\r\n");
    }
}

fn address(arg: &str, key: &str) -> Option<String> {
    let rest = arg
        .get(..key.len())
        .filter(|k| k.eq_ignore_ascii_case(key))
        .map(|_| arg[key.len()..].trim_start())?;
    let a = rest.strip_prefix('<')?.split_once('>')?.0;
    mime::valid(a).then(|| a.to_string())
}

fn plain(b: &str) -> Option<String> {
    let d = STANDARD.decode(b.trim()).ok()?;
    String::from_utf8(d.split(|c| *c == 0).nth(2)?.to_vec()).ok()
}

fn session(app: &App, s: TcpStream) -> Result<()> {
    s.set_read_timeout(Some(Duration::from_secs(300)))?;
    let mut w = s.try_clone()?;
    let mut r = BufReader::new(s);
    let (mut auth, mut from, mut rcpt, mut bad) = (false, None::<String>, Vec::<String>::new(), 0);
    w.write_all(b"220 ewsbridge ESMTP\r\n")?;
    while let Some(l) = line(&mut r)? {
        let (c, arg) = l.split_once(' ').unwrap_or((&l, ""));
        let reply: String = match c.to_ascii_uppercase().as_str() {
            "EHLO" => {
                (from, rcpt) = (None, Vec::new());
                format!("250-ewsbridge\r\n250-8BITMIME\r\n250-SIZE {LIMIT}\r\n250 AUTH PLAIN LOGIN")
            }
            "HELO" => "250 ewsbridge".into(),
            "NOOP" => "250 ok".into(),
            "RSET" => {
                (from, rcpt) = (None, Vec::new());
                "250 ok".into()
            }
            "QUIT" => {
                w.write_all(b"221 bye\r\n")?;
                break;
            }
            "AUTH" => {
                let mut ask = |p: &str| -> Result<String> {
                    w.write_all(format!("334 {p}\r\n").as_bytes())?;
                    Ok(line(&mut r)?.unwrap_or_default())
                };
                let (kind, init) = arg.split_once(' ').unwrap_or((arg, ""));
                let pass = match kind.to_ascii_uppercase().as_str() {
                    "PLAIN" => {
                        let x = if init.is_empty() {
                            ask("")?
                        } else {
                            init.to_string()
                        };
                        plain(&x)
                    }
                    "LOGIN" => {
                        if init.is_empty() {
                            ask("VXNlcm5hbWU6")?;
                        }
                        let p = ask("UGFzc3dvcmQ6")?;
                        STANDARD
                            .decode(p.trim())
                            .ok()
                            .and_then(|d| String::from_utf8(d).ok())
                    }
                    _ => None,
                };
                auth = pass.is_some_and(|p| app.token_ok(&p));
                if auth {
                    "235 ok".into()
                } else {
                    std::thread::sleep(Duration::from_secs(1));
                    bad += 1;
                    if bad > 3 {
                        w.write_all(b"421 too many failures\r\n")?;
                        break;
                    }
                    "535 wrong local password".into()
                }
            }
            _ if !auth => "530 authentication required".into(),
            "MAIL" => match address(arg, "FROM:") {
                Some(a) => {
                    (from, rcpt) = (Some(a), Vec::new());
                    "250 ok".into()
                }
                None => "553 unsupported address".into(),
            },
            "RCPT" if from.is_none() => "503 MAIL first".into(),
            "RCPT" if rcpt.len() >= 500 => "452 too many recipients".into(),
            "RCPT" => match address(arg, "TO:") {
                Some(a) => {
                    rcpt.push(a);
                    "250 ok".into()
                }
                None => "553 unsupported address".into(),
            },
            "DATA" if rcpt.is_empty() => "503 RCPT first".into(),
            "DATA" => {
                w.write_all(b"354 end with .\r\n")?;
                let d = data(&mut r)?;
                let list = std::mem::take(&mut rcpt);
                from = None;
                match d {
                    Some(d) => submit(app, &d, &list),
                    None => "552 message too large".into(),
                }
            }
            _ => "502 not implemented".into(),
        };
        w.write_all(reply.as_bytes())?;
        w.write_all(b"\r\n")?;
    }
    Ok(())
}

fn submit(app: &App, raw: &[u8], rcpt: &[String]) -> String {
    let clean = |e: String| -> String {
        e.chars()
            .map(|c| if c.is_ascii_graphic() || c == ' ' { c } else { '?' })
            .take(400)
            .collect()
    };
    let o = match mime::prepare(raw, rcpt, app.merge_copies) {
        Ok(o) => o,
        Err(e) => return format!("550 {}", clean(e)),
    };
    let _g = SENDING.lock().unwrap_or_else(|e| e.into_inner());
    match deliver(app, &o) {
        Ok(true) => {
            if o.merged.is_some() {
                log::info(
                    "smtp",
                    format_args!("per-recipient copies merged into one message"),
                );
            }
            "250 sent".into()
        }
        Ok(false) => {
            log::info(
                "smtp",
                format_args!("identical message was already sent, not sending again"),
            );
            "250 already sent".into()
        }
        Err(SendError::NotSent(e)) => {
            log::warn("smtp", format_args!("not sent: {e:#}"));
            "451 server unreachable, not sent, try again later".into()
        }
        Err(SendError::Rejected(e)) => {
            log::warn("smtp", format_args!("rejected: {e:#}"));
            format!("554 {}", clean(format!("not sent: {e:#}")))
        }
        Err(SendError::Unknown(e)) => {
            log::warn("smtp", format_args!("outcome unknown: {e:#}"));
            "554 outcome unknown, check the sent folder before sending again".into()
        }
    }
}

fn deliver(app: &App, o: &mime::Outgoing) -> Result<bool, SendError> {
    use SendError::*;
    let g = SendGrant::check(app.smtp.is_some()).map_err(Rejected)?;
    let (mut ews, mut st) = (app.ews().map_err(NotSent)?, app.store().map_err(NotSent)?);
    let (key, sent, pending) = match &o.merged {
        // Copies differ in their tracking links, so the body cannot identify the message.
        Some(date) => (
            format!("merged {}", proto::fingerprint(&o.message_id, &o.rcpt, b"")),
            format!("sent {date}"),
            format!("pending {date}"),
        ),
        None => (
            proto::fingerprint(&o.message_id, &o.rcpt, &o.mime),
            "sent".into(),
            "pending".into(),
        ),
    };
    let (n, id) = match st.sent_folder().map_err(NotSent)? {
        Some(f) => f,
        None => {
            let f = ews.folders().map_err(NotSent)?;
            st.set_folders(&f).map_err(NotSent)?;
            st.sent_folder()
                .map_err(NotSent)?
                .ok_or_else(|| NotSent(anyhow::anyhow!("no sent folder")))?
        }
    };
    let prior = st.outbox(&key).map_err(NotSent)?;
    if prior.as_deref() == Some(sent.as_str()) {
        return Ok(false);
    }
    if prior.as_deref().is_some_and(|p| p.starts_with("sent")) {
        return Err(Rejected(anyhow::anyhow!(
            "this message already went to everyone in To and Cc; write a new one to send it again"
        )));
    }
    st.sync(&mut ews, n, &id, |_| Ok(())).map_err(NotSent)?;
    if prior.is_some() && find(&mut ews, &mut st, n, 0, &o.message_id).map_err(NotSent)? {
        let _ = st.set_outbox(&key, &sent);
        return Ok(false);
    }
    let before = st.uidnext(n).map_err(NotSent)?;
    st.set_outbox(&key, &pending).map_err(NotSent)?;
    match ews.send(&g, &o.mime) {
        Ok(()) => {}
        Err(Unknown(e)) => {
            log::warn(
                "smtp",
                format_args!("response lost, looking in the sent folder: {e:#}"),
            );
            let mut seen = false;
            for wait in [0, 2, 4, 8] {
                std::thread::sleep(Duration::from_secs(wait));
                let r = st
                    .sync(&mut ews, n, &id, |_| Ok(()))
                    .and_then(|_| find(&mut ews, &mut st, n, before, &o.message_id));
                if let Ok(true) = r {
                    seen = true;
                    break;
                }
            }
            if !seen {
                return Err(Unknown(e));
            }
        }
        Err(e) => {
            let _ = st.clear_outbox(&key);
            return Err(e);
        }
    }
    if let Err(e) = st.set_outbox(&key, &sent) {
        log::warn("smtp", format_args!("sent, but recording it failed: {e:#}"))
    }
    Ok(true)
}

fn find(
    ews: &mut crate::ews::Ews,
    st: &mut crate::store::Store,
    n: i64,
    from: u32,
    mid: &str,
) -> Result<bool> {
    let mut rows = st.rows(n)?;
    rows.retain(|r| r.uid >= from);
    let rows = rows.split_off(rows.len().saturating_sub(200));
    let end = format!(" {})", proto::quote(mid));
    Ok(st
        .metas(ews, n, &rows)?
        .values()
        .any(|c| c.envelope.ends_with(&end)))
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn addresses() {
        assert_eq!(address("FROM:<a@b.c> SIZE=1", "FROM:").unwrap(), "a@b.c");
        assert_eq!(address("to: <a@b.c>", "TO:").unwrap(), "a@b.c");
        for bad in [
            "FROM:<>",
            "FROM:a@b.c",
            "FROM:<a>",
            "FROM:<a@b,c@d>",
            "FROM:<a@b\r\nX>",
            "é",
            "",
        ] {
            assert!(address(bad, "FROM:").is_none(), "{bad}");
        }
        assert_eq!(plain("AHUAcA==").unwrap(), "p");
        assert!(plain("####").is_none() && plain("dQ==").is_none());
    }
}
