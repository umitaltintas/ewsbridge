use crate::proto;
use anyhow::{Result, anyhow, bail};

pub enum Field {
    Subject,
    From,
    To,
    Cc,
    Bcc,
    Header(String),
}

pub enum Key {
    All,
    Flag(&'static str, bool),
    Uid(String),
    Seq(String),
    Date(std::cmp::Ordering, bool, String),
    Size(std::cmp::Ordering, u64),
    Text(Field, String),
    Body(String),
    FullText(String),
    Never,
    Not(Box<Key>),
    Or(Box<Key>, Box<Key>),
    And(Vec<Key>),
}

impl Key {
    pub fn parse(s: &str) -> Result<Key> {
        Self::list(s, 0)
    }

    fn list(s: &str, depth: usize) -> Result<Key> {
        if depth > 20 {
            bail!("search is nested too deeply")
        }
        let t = proto::tokens(s);
        let mut it = t.into_iter();
        let mut v = Vec::new();
        while let Some(x) = it.next() {
            if x.eq_ignore_ascii_case("CHARSET") && v.is_empty() && depth == 0 {
                let c = it.next().unwrap_or_default();
                if !c.eq_ignore_ascii_case("UTF-8") && !c.eq_ignore_ascii_case("US-ASCII") {
                    bail!("[BADCHARSET (UTF-8 US-ASCII)] unsupported charset")
                }
                continue;
            }
            v.push(Self::one(x, &mut it, depth)?);
        }
        if v.is_empty() {
            bail!("empty search")
        }
        Ok(Key::And(v))
    }

    fn one(x: String, it: &mut impl Iterator<Item = String>, depth: usize) -> Result<Key> {
        use std::cmp::Ordering::*;
        if depth > 20 {
            bail!("search is nested too deeply")
        }
        if let Some(inner) = x.strip_prefix('(').and_then(|x| x.strip_suffix(')')) {
            return Self::list(inner, depth + 1);
        }
        let k = x.to_ascii_uppercase();
        let mut arg = || it.next().ok_or_else(|| anyhow!("incomplete search"));
        Ok(match k.as_str() {
            "ALL" | "OLD" | "UNDRAFT" | "UNKEYWORD" => {
                if k == "UNKEYWORD" {
                    arg()?;
                }
                Key::All
            }
            "NEW" | "RECENT" | "DRAFT" | "KEYWORD" => {
                if k == "KEYWORD" {
                    arg()?;
                }
                Key::Never
            }
            "SEEN" | "UNSEEN" => Key::Flag("\\Seen", k == "SEEN"),
            "FLAGGED" | "UNFLAGGED" => Key::Flag("\\Flagged", k == "FLAGGED"),
            "ANSWERED" | "UNANSWERED" => Key::Flag("\\Answered", k == "ANSWERED"),
            "DELETED" | "UNDELETED" => Key::Flag("\\Deleted", k == "DELETED"),
            "UID" => Key::Uid(arg()?),
            "BEFORE" | "SENTBEFORE" => Key::Date(Less, k.starts_with("SENT"), day(&arg()?)?),
            "ON" | "SENTON" => Key::Date(Equal, k.starts_with("SENT"), day(&arg()?)?),
            "SINCE" | "SENTSINCE" => Key::Date(Greater, k.starts_with("SENT"), day(&arg()?)?),
            "LARGER" => Key::Size(Greater, arg()?.parse()?),
            "SMALLER" => Key::Size(Less, arg()?.parse()?),
            "SUBJECT" => Key::Text(Field::Subject, arg()?.to_lowercase()),
            "FROM" => Key::Text(Field::From, arg()?.to_lowercase()),
            "TO" => Key::Text(Field::To, arg()?.to_lowercase()),
            "CC" => Key::Text(Field::Cc, arg()?.to_lowercase()),
            "BCC" => Key::Text(Field::Bcc, arg()?.to_lowercase()),
            "HEADER" => {
                let h = arg()?;
                Key::Text(Field::Header(h), arg()?.to_lowercase())
            }
            "BODY" => Key::Body(arg()?),
            "TEXT" => Key::FullText(arg()?),
            "NOT" => {
                let n = arg()?;
                Key::Not(Box::new(Self::one(n, it, depth + 1)?))
            }
            "OR" => {
                let a = arg()?;
                let a = Self::one(a, it, depth + 1)?;
                let b = it.next().ok_or_else(|| anyhow!("incomplete search"))?;
                Key::Or(Box::new(a), Box::new(Self::one(b, it, depth + 1)?))
            }
            _ if k.starts_with(|c: char| c.is_ascii_digit() || c == '*') => Key::Seq(x),
            _ => bail!("SEARCH {k} is not supported"),
        })
    }

    pub fn walk<'a>(&'a self, f: &mut impl FnMut(&'a Key)) {
        f(self);
        match self {
            Key::Not(a) => a.walk(f),
            Key::Or(a, b) => {
                a.walk(f);
                b.walk(f)
            }
            Key::And(v) => v.iter().for_each(|k| k.walk(f)),
            _ => {}
        }
    }

    pub fn needs_headers(&self) -> bool {
        let mut n = false;
        self.walk(&mut |k| n |= matches!(k, Key::Text(..) | Key::FullText(_) | Key::Date(_, true, _)));
        n
    }
}

fn day(s: &str) -> Result<String> {
    let mut p = s.splitn(3, '-');
    let mut next = || p.next().unwrap_or("").trim().to_string();
    let (d, m, y) = (next(), next(), next());
    let m = proto::MONTHS.iter().position(|x| x.eq_ignore_ascii_case(&m));
    match (d.parse::<u32>(), m, y.parse::<u32>()) {
        (Ok(d), Some(m), Ok(y)) if (1..=31).contains(&d) && (1..=9999).contains(&y) => {
            Ok(format!("{y:04}-{:02}-{d:02}", m + 1))
        }
        _ => bail!("invalid date"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn parses() {
        for ok in [
            "ALL",
            "UNSEEN SINCE 1-Feb-2026",
            "OR FROM a (SUBJECT \"b c\" NOT SEEN)",
            "CHARSET UTF-8 TEXT \"é\"",
            "1:3,9:*",
            "HEADER Message-ID <x@y>",
            "NOT (OR SEEN (FLAGGED))",
        ] {
            assert!(Key::parse(ok).is_ok(), "{ok}");
        }
        for bad in [
            "",
            "OR SEEN",
            "NOT",
            "SUBJECT",
            "SINCE 1-Foo-2026",
            "SINCE x",
            "XYZZY",
            "CHARSET KOI8-R ALL",
            "LARGER x",
        ] {
            assert!(Key::parse(bad).is_err(), "{bad}");
        }
        assert!(Key::parse(&format!("{}SEEN", "NOT ".repeat(5000))).is_err());
        assert!(Key::parse(&format!("{}SEEN{}", "(".repeat(500), ")".repeat(500))).is_err());
        assert!(Key::parse("OR SEEN SUBJECT x").unwrap().needs_headers());
        assert!(!Key::parse("UNSEEN SINCE 1-Feb-2026").unwrap().needs_headers());
    }
}
