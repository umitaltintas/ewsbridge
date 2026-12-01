use anyhow::{Context, Result, bail};
use std::path::{Path, PathBuf};

#[derive(Debug, PartialEq)]
pub struct Config {
    pub url: String,
    pub user: String,
    pub listen: String,
    pub smtp: Option<String>,
    pub caldav: Option<String>,
    pub merge_copies: bool,
    pub move_from: Vec<String>,
    pub write: Vec<String>,
    pub data: PathBuf,
    pub cache_mb: u32,
}

const KEYS: [&str; 10] = [
    "merge_copies",
    "move_from",
    "url",
    "user",
    "listen",
    "smtp",
    "caldav",
    "write",
    "data",
    "cache_mb",
];

type Env<'a> = &'a dyn Fn(&str) -> Option<String>;

pub fn path(env: Env) -> Option<PathBuf> {
    let set = |k: &str| env(k).filter(|v| !v.is_empty()).map(PathBuf::from);
    set("EWSBRIDGE_CONFIG").or_else(|| {
        let base = set("XDG_CONFIG_HOME").or_else(|| set("HOME").map(|h| h.join(".config")))?;
        Some(base.join("ewsbridge/config.toml"))
    })
}

pub fn load() -> Result<Config> {
    read(&|k| std::env::var(k).ok())
}

fn read(env: Env) -> Result<Config> {
    let text = match path(env) {
        Some(p) => match std::fs::read_to_string(&p) {
            Ok(t) => Some((p, t)),
            Err(e)
                if e.kind() == std::io::ErrorKind::NotFound
                    && env("EWSBRIDGE_CONFIG").is_none_or(|v| v.is_empty()) =>
            {
                None
            }
            Err(e) => return Err(e).with_context(|| format!("cannot read {}", p.display())),
        },
        None => None,
    };
    let table = match &text {
        Some((p, t)) => parse(t, p)?,
        None => toml::Table::new(),
    };
    build(&table, env)
}

fn parse(text: &str, p: &Path) -> Result<toml::Table> {
    let t: toml::Table = text
        .parse()
        .with_context(|| format!("{} is not valid TOML", p.display()))?;
    for k in t.keys() {
        if ["password", "token", "secret"].iter().any(|s| k.contains(s)) {
            bail!("{k}: secrets belong in the keyring, not in {}", p.display())
        }
        if !KEYS.contains(&k.as_str()) {
            bail!(
                "unknown setting {k} in {}; known: {}",
                p.display(),
                KEYS.join(", ")
            )
        }
    }
    Ok(t)
}

fn build(t: &toml::Table, env: Env) -> Result<Config> {
    let var = |k: &str| env(&format!("EWSBRIDGE_{}", k.to_uppercase()));
    let text = |k: &str| -> Result<Option<String>> {
        if let Some(v) = var(k) {
            return Ok(Some(v).filter(|v| !v.is_empty()));
        }
        match t.get(k) {
            None => Ok(None),
            Some(v) => Ok(Some(
                v.as_str()
                    .with_context(|| format!("{k} must be a string"))?
                    .to_string(),
            )
            .filter(|v| !v.is_empty())),
        }
    };
    let url = text("url")?.context("url (EWSBRIDGE_URL) is not set")?;
    if !url.starts_with("https://") {
        bail!("url (EWSBRIDGE_URL) must use https")
    }
    let list = |k: &str| -> Result<Vec<String>> {
        Ok(match (var(k), t.get(k)) {
            (Some(v), _) => v
                .split(',')
                .map(|x| x.trim().to_string())
                .filter(|x| !x.is_empty())
                .collect(),
            (None, Some(v)) => v
                .as_array()
                .and_then(|a| a.iter().map(|x| x.as_str().map(String::from)).collect())
                .with_context(|| format!("{k} must be a list of folder names"))?,
            (None, None) => Vec::new(),
        })
    };
    let (write, move_from) = (list("write")?, list("move_from")?);
    if move_from.iter().any(|x| x == "*") {
        bail!("move_from must name its folders")
    }
    let merge_copies = match (var("merge_copies"), t.get("merge_copies")) {
        (Some(v), _) => match v.as_str() {
            "true" | "1" => Some(true),
            "false" | "0" | "" => Some(false),
            _ => None,
        },
        (None, Some(v)) => v.as_bool(),
        (None, None) => Some(false),
    }
    .context("merge_copies must be true or false")?;
    let cache_mb = match (var("cache_mb"), t.get("cache_mb")) {
        (Some(v), _) => v.parse().ok(),
        (None, Some(v)) => v.as_integer().and_then(|i| i.try_into().ok()),
        (None, None) => Some(200),
    }
    .context("cache_mb must be a whole number")?;
    let data = match text("data")? {
        Some(d) => match d.strip_prefix("~/") {
            Some(r) => PathBuf::from(env("HOME").context("HOME is not set")?).join(r),
            None => d.into(),
        },
        None => PathBuf::from(env("HOME").context("HOME is not set")?).join(".local/share/ewsbridge"),
    };
    Ok(Config {
        url,
        user: text("user")?.context("user (EWSBRIDGE_USER) is not set")?,
        listen: text("listen")?.unwrap_or_else(|| "127.0.0.1:2143".into()),
        smtp: text("smtp")?,
        caldav: text("caldav")?,
        merge_copies,
        move_from,
        write,
        data,
        cache_mb,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(toml: &str, env: &[(&str, &str)]) -> Result<Config> {
        let get = |k: &str| {
            if k == "HOME" {
                return Some("/h".to_string());
            }
            env.iter().find(|x| x.0 == k).map(|x| x.1.to_string())
        };
        build(&parse(toml, Path::new("c"))?, &get)
    }
    const MIN: &str = "url = 'https://x/y'\nuser = 'D\\u'\n";

    #[test]
    fn defaults_are_safe() {
        let c = cfg(MIN, &[]).unwrap();
        assert_eq!(c.user, "D\\u");
        assert!(!c.merge_copies && c.move_from.is_empty());
        assert!(c.write.is_empty() && c.smtp.is_none() && c.caldav.is_none());
        assert_eq!(
            (c.listen.as_str(), c.cache_mb, c.data),
            ("127.0.0.1:2143", 200, "/h/.local/share/ewsbridge".into())
        );
    }

    #[test]
    fn file_and_environment() {
        let f = format!("{MIN}write = ['INBOX', 'a, b']\nsmtp = '127.0.0.1:1'\ncache_mb = 5\ndata = '~/d'");
        let c = cfg(&f, &[]).unwrap();
        assert_eq!(c.write, ["INBOX", "a, b"]);
        assert_eq!(
            (c.smtp.as_deref(), c.cache_mb, c.data),
            (Some("127.0.0.1:1"), 5, "/h/d".into())
        );
        let e = [
            ("EWSBRIDGE_WRITE", ""),
            ("EWSBRIDGE_SMTP", ""),
            ("EWSBRIDGE_CACHE_MB", "9"),
        ];
        let c = cfg(&f, &e).unwrap();
        assert!(c.write.is_empty() && c.smtp.is_none() && c.caldav.is_none() && c.cache_mb == 9);
        assert_eq!(
            cfg(MIN, &[("EWSBRIDGE_WRITE", "a, b,")]).unwrap().write,
            ["a", "b"]
        );
    }

    #[test]
    fn missing_file() {
        let d = std::env::temp_dir().join(format!("ewsbridge-none-{}", std::process::id()));
        let d = d.to_str().unwrap().to_string();
        let get = |over: &str| {
            read(&|k| match k {
                "HOME" => Some(d.clone()),
                "EWSBRIDGE_CONFIG" => Some(over.to_string()),
                "EWSBRIDGE_URL" => Some("https://x".into()),
                "EWSBRIDGE_USER" => Some("u".into()),
                _ => None,
            })
        };
        assert!(get("").is_ok());
        assert!(get(&format!("{d}/nope.toml")).is_err());
    }

    #[test]
    fn mistakes_are_errors() {
        for bad in [
            "user = 'u'",
            "url = 'http://x'\nuser = 'u'",
            "url = 'https://x'",
            "url = 1\nuser = 'u'",
            "not toml",
        ] {
            assert!(cfg(bad, &[]).is_err(), "{bad}");
        }
        for bad in [
            "wirte = ['x']",
            "write = 'INBOX'",
            "write = [1]",
            "cache_mb = -1",
            "cache_mb = '5'",
            "password = 'x'",
            "smtp = true",
        ] {
            assert!(cfg(&format!("{MIN}{bad}"), &[]).is_err(), "{bad}");
        }
        assert!(cfg(MIN, &[("EWSBRIDGE_CACHE_MB", "x")]).is_err());
    }
}
