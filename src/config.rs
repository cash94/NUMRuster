use crate::files::{Paths, atomic_write, optional_file};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, env, io::Write, path::Path};
use url::Url;

const HOST: &str = "http://rutor.info";
const PORT: &str = "38888";

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub host: String,
    pub port: String,
    pub useproxy: bool,
    pub proxy: String,
    pub tmdbtoken: String,
    pub aigkey: String,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: HOST.into(),
            port: PORT.into(),
            useproxy: false,
            proxy: String::new(),
            tmdbtoken: String::new(),
            aigkey: String::new(),
        }
    }
}

#[derive(Default, Clone)]
pub struct Overrides {
    pub port: Option<String>,
    pub proxy: Option<String>,
    pub useproxy: Option<bool>,
}

fn boolean(s: &str) -> Result<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" | "on" => Ok(true),
        "false" | "no" | "0" | "off" | "" => Ok(false),
        _ => bail!("useproxy must be true or false"),
    }
}

/// The Go configuration is a flat mapping of six single-line scalars.
fn scalar(raw: &str) -> Result<String> {
    let raw = raw.trim();
    if let Some(quote @ ('\'' | '"')) = raw.chars().next() {
        let mut chars = raw.char_indices().skip(1).peekable();
        while let Some((i, c)) = chars.next() {
            if quote == '"' && c == '\\' {
                chars.next();
            } else if c == quote {
                if quote == '\'' && chars.next_if(|(_, c)| *c == '\'').is_some() {
                    continue;
                }
                let tail = raw[i + 1..].trim_start();
                ensure!(
                    tail.is_empty() || tail.starts_with('#'),
                    "unexpected text after quoted value"
                );
                if quote == '"' {
                    return Ok(serde_json::from_str(&raw[..=i])?);
                }
                return Ok(raw[1..i].replace("''", "'"));
            }
        }
        bail!("missing closing quote")
    }
    let plain = raw.split_once(" #").map_or(raw, |(s, _)| s).trim();
    if plain.starts_with('#') || matches!(plain, "~" | "null") {
        return Ok(String::new());
    }
    ensure!(
        !plain.starts_with(['[', '{', '|', '>', '&', '*', '!']),
        "expected one scalar per line"
    );
    Ok(plain.to_owned())
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let text = text.trim_start_matches('\u{feff}').trim();
        if text.starts_with('{') {
            return Ok(serde_json::from_str(text)?);
        }
        let mut out = Self::default();
        let mut seen = HashSet::new();
        for (idx, line) in text.lines().enumerate() {
            let line = line.trim();
            if line.is_empty() || line.starts_with('#') || matches!(line, "---" | "...") {
                continue;
            }
            let num = idx + 1;
            let (key, raw) = line
                .split_once(':')
                .with_context(|| format!("expected key on line {num}"))?;
            let key = key.trim().trim_matches(['\'', '"']);
            ensure!(seen.insert(key), "duplicate key on line {num}");
            let value = scalar(raw).with_context(|| format!("invalid value on line {num}"))?;
            match key {
                "host" => out.host = value,
                "port" => out.port = value,
                "proxy" => out.proxy = value,
                "useproxy" => out.useproxy = boolean(&value)?,
                "tmdbtoken" => out.tmdbtoken = value,
                "aigkey" => out.aigkey = value,
                _ => continue,
            }
        }
        Ok(out)
    }

    pub fn read(path: &Path) -> Result<Self> {
        let mut cfg = Self::parse(&optional_file(path)?)?;
        cfg.apply_env(|name| env::var(name).ok())?;
        cfg.normalize();
        Ok(cfg)
    }

    fn apply_env(&mut self, get: impl Fn(&str) -> Option<String>) -> Result<()> {
        if let Some(v) = get("HOST_RUTOR") {
            self.host = v;
        }
        if let Some(v) = get("PORT_RUTOR") {
            self.port = v;
        }
        if let Some(v) = get("PROXY_RUTOR") {
            self.proxy = v;
        }
        if let Some(v) = get("USEPROXY_RUTOR") {
            self.useproxy = boolean(&v)?;
        }
        Ok(())
    }

    pub fn runtime(paths: &Paths, overrides: &Overrides) -> Result<Self> {
        let mut cfg = Self::read(&paths.config)?;
        if let Some(port) = &overrides.port {
            cfg.port.clone_from(port);
        }
        if let Some(proxy) = &overrides.proxy {
            cfg.proxy.clone_from(proxy);
        }
        if let Some(v) = overrides.useproxy {
            cfg.useproxy = v;
        }
        cfg.normalize();
        cfg.validate()?;
        cfg.require_keys(paths)?;
        Ok(cfg)
    }

    pub fn require_keys(&mut self, paths: &Paths) -> Result<()> {
        if self.aigkey.is_empty() {
            self.aigkey = optional_file(&paths.state.join("aig.key"))?
                .trim()
                .to_owned();
        }
        ensure!(
            !self.tmdbtoken.is_empty(),
            "tmdbtoken is required in config.yml"
        );
        ensure!(
            !self.aigkey.is_empty(),
            "aigkey is required in config.yml or aig.key"
        );
        for value in [&self.tmdbtoken, &self.aigkey] {
            ensure!(
                axum::http::HeaderValue::from_str(value).is_ok(),
                "invalid API key format"
            );
        }
        Ok(())
    }

    pub fn normalize(&mut self) {
        for field in [
            &mut self.host,
            &mut self.port,
            &mut self.proxy,
            &mut self.tmdbtoken,
            &mut self.aigkey,
        ] {
            *field = field.trim().to_owned();
        }
        if self.host.is_empty() {
            self.host = HOST.into();
        }
        if self.port.is_empty() {
            self.port = PORT.into();
        }
    }

    // The public API and both file formats include this base URL verbatim.
    // Validate it again after a live configuration edit.
    pub(crate) fn validate_host(&self) -> Result<()> {
        let url = Url::parse(&self.host)
            .ok()
            .filter(|u| {
                u.has_host()
                    && self.host.contains("://")
                    && !self.host.contains(['\r', '\n', '\t', '\\'])
            })
            .context("host must be a valid http or https URL")?;
        ensure!(
            matches!(url.scheme(), "http" | "https"),
            "host must use http or https"
        );
        ensure!(
            url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none(),
            "host is public and cannot contain credentials, a query or a fragment"
        );
        Ok(())
    }

    pub fn validate(&self) -> Result<()> {
        self.validate_host()?;
        ensure!(
            self.port.parse::<u16>().is_ok_and(|port| port != 0),
            "port must be a number from 1 to 65535"
        );
        if !self.proxy.is_empty() {
            validate_proxy(&self.proxy)?;
        }
        Ok(())
    }

    pub fn save(&self, path: &Path) -> Result<()> {
        self.validate()?;
        atomic_write(path, false, |out| {
            for (key, value) in [
                ("host", &self.host),
                ("port", &self.port),
                ("proxy", &self.proxy),
                ("tmdbtoken", &self.tmdbtoken),
                ("aigkey", &self.aigkey),
            ] {
                writeln!(out, "{key}: {}", serde_json::to_string(value)?)?;
            }
            writeln!(out, "useproxy: {}", self.useproxy)?;
            Ok(())
        })
    }
}

pub fn validate_proxy(raw: &str) -> Result<()> {
    let proxy = Url::parse(raw)
        .ok()
        .filter(|u| u.has_host() && raw.contains("://"))
        .context("proxy must be a valid URL")?;
    ensure!(
        matches!(
            proxy.scheme(),
            "http" | "https" | "socks4" | "socks4a" | "socks5" | "socks5h"
        ),
        "proxy scheme must be http, https, socks4, socks4a, socks5 or socks5h"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    #[test]
    fn reads_go_yaml_and_round_trips_secrets() {
        let mut cfg = Config::parse("host: https://example.test # base\nport: 3456\nproxy: 'socks5h://example.test:333'\nuseproxy: true\ntmdbtoken: 'Bearer it''s a # token'\naigkey: \" A#Z \"").unwrap();
        cfg.normalize();
        assert_eq!(cfg.tmdbtoken, "Bearer it's a # token");
        assert_eq!(cfg.aigkey, "A#Z");
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yml");
        cfg.save(&path).unwrap();
        let new = Config::parse(&fs::read_to_string(&path).unwrap()).unwrap();
        assert!(cfg == new);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
    }

    #[test]
    fn requires_keys_and_reads_key_file_without_copying_it_into_yaml() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path(), dir.path());
        let mut cfg = Config::default();
        assert!(cfg.require_keys(&paths).is_err());
        cfg.tmdbtoken = "Bearer example".into();
        assert!(cfg.require_keys(&paths).is_err());
        fs::write(dir.path().join("aig.key"), " example \n").unwrap();
        cfg.require_keys(&paths).unwrap();
        assert_eq!(cfg.aigkey, "example");
    }

    #[test]
    fn validates_port_urls_duplicates_and_environment() {
        let mut cfg = Config::parse("port: 1111").unwrap();
        cfg.apply_env(|name| (name == "PORT_RUTOR").then(|| "2222".into()))
            .unwrap();
        assert_eq!(cfg.port, "2222");
        for port in ["0", "65536", "-1", "a"] {
            cfg.port = port.into();
            assert!(cfg.validate().is_err());
        }
        assert!(Config::parse("port: 80\nport: 81").is_err());
        assert!(Config::parse("host: 'broken").is_err());
        assert!(validate_proxy("file:///example").is_err());
        assert!(validate_proxy("socks4a://localhost:1080").is_ok());
    }
}
