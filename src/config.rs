use crate::files::{Paths, atomic_write, optional_file};
use anyhow::{Context, Result, bail, ensure};
use serde::{Deserialize, Serialize};
use std::{collections::HashSet, env, io::Write, net::IpAddr, path::Path};
use url::{Host, Url};

const HOST: &str = "http://rutor.info";
const PORT: &str = "38888";
const HTTPS_PORT: &str = "8443";
const MIN_PASSWORD: usize = 16;

#[derive(Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(default)]
pub struct Config {
    pub host: String,
    pub port: String,
    pub httpsport: String,
    /// Public name or IP address for a certificate from Let's Encrypt.
    pub domain: String,
    /// Never leaves the server: the settings API neither returns nor accepts it.
    #[serde(skip_serializing)]
    pub httpspassword: String,
    pub useproxy: bool,
    pub proxy: String,
    pub tmdbtoken: String,
    pub aigkey: String,
    pub kptoken: String,
    /// Build film collections with Gemini. Without them its key is not needed.
    pub collections: bool,
}

impl Default for Config {
    fn default() -> Self {
        Self {
            host: HOST.into(),
            port: PORT.into(),
            httpsport: HTTPS_PORT.into(),
            domain: String::new(),
            httpspassword: String::new(),
            useproxy: false,
            proxy: String::new(),
            tmdbtoken: String::new(),
            aigkey: String::new(),
            kptoken: String::new(),
            collections: true,
        }
    }
}

/// The ports in use since startup. A change needs a restart.
#[derive(Clone, PartialEq, Eq)]
pub struct Ports {
    pub http: String,
    pub https: String,
}

#[derive(Default, Clone)]
pub struct Overrides {
    pub port: Option<String>,
    pub https_port: Option<String>,
    pub proxy: Option<String>,
    pub useproxy: Option<bool>,
}

fn boolean(s: &str) -> Result<bool> {
    match s.to_ascii_lowercase().as_str() {
        "true" | "yes" | "1" | "on" => Ok(true),
        "false" | "no" | "0" | "off" | "" => Ok(false),
        _ => bail!("expected true or false"),
    }
}

/// The configuration is a flat mapping of single-line scalars, as in the Go version.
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
                "httpsport" => out.httpsport = value,
                "domain" => out.domain = value,
                "httpspassword" => out.httpspassword = value,
                "proxy" => out.proxy = value,
                "useproxy" => out.useproxy = boolean(&value)?,
                "tmdbtoken" => out.tmdbtoken = value,
                "aigkey" => out.aigkey = value,
                "kptoken" => out.kptoken = value,
                "collections" => out.collections = boolean(&value)?,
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
        if let Some(v) = get("HTTPS_PORT_RUTOR") {
            self.httpsport = v;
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
        if let Some(port) = &overrides.https_port {
            cfg.httpsport.clone_from(port);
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
            !self.collections || !self.aigkey.is_empty(),
            "aigkey is required in config.yml or aig.key"
        );
        for value in [&self.tmdbtoken, &self.aigkey, &self.kptoken] {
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
            &mut self.httpsport,
            &mut self.domain,
            &mut self.httpspassword,
            &mut self.proxy,
            &mut self.tmdbtoken,
            &mut self.aigkey,
            &mut self.kptoken,
        ] {
            *field = field.trim().to_owned();
        }
        if self.host.is_empty() {
            self.host = HOST.into();
        }
        if self.port.is_empty() {
            self.port = PORT.into();
        }
        if self.httpsport.is_empty() {
            self.httpsport = HTTPS_PORT.into();
        }
    }

    /// The domain in the form that certificates use, or a public IP address.
    pub fn certificate_name(&self) -> Result<Option<String>> {
        if self.domain.is_empty() {
            return Ok(None);
        }
        if let Ok(ip) = self.domain.parse::<IpAddr>() {
            ensure!(!is_lan_ip(ip), "domain must not be a local IP address");
            return Ok(Some(ip.to_string()));
        }
        match Host::parse(&self.domain) {
            Ok(Host::Domain(name))
                if name.contains('.')
                    && name.split('.').all(|part| {
                        !part.is_empty() && !part.starts_with('-') && !part.ends_with('-')
                    })
                    && name
                        .bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.')) =>
            {
                Ok(Some(name))
            }
            _ => bail!("domain must be a name such as media.example.com or a public IP address"),
        }
    }

    pub fn ports(&self) -> Ports {
        Ports {
            http: self.port.clone(),
            https: self.httpsport.clone(),
        }
    }

    /// The HTTPS password, unless it is missing or too short to resist guessing.
    pub fn strong_password(&self) -> Option<&str> {
        Some(self.httpspassword.as_str()).filter(|p| p.chars().count() >= MIN_PASSWORD)
    }

    /// Change only the password, keeping comments and the other lines as they are.
    pub fn store_password(path: &Path, password: &str) -> Result<()> {
        let text = optional_file(path)?;
        let mut cfg = Self::parse(&text)?;
        if text.trim_start_matches('\u{feff}').trim().starts_with('{') {
            cfg.httpspassword = password.into();
            return cfg.save(path);
        }
        let own = |line: &str| {
            line.split_once(':')
                .is_some_and(|(key, _)| key.trim().trim_matches(['\'', '"']) == "httpspassword")
        };
        atomic_write(path, false, |out| {
            for line in text.lines().filter(|line| !own(line)) {
                writeln!(out, "{line}")?;
            }
            Ok(writeln!(
                out,
                "httpspassword: {}",
                serde_json::to_string(password)?
            )?)
        })
    }

    /// Replace keys and proxy credentials before settings leave the local network.
    pub fn hide_secrets(&mut self) {
        const HIDDEN: &str = "********";
        for key in [&mut self.tmdbtoken, &mut self.aigkey, &mut self.kptoken] {
            if !key.is_empty() {
                *key = HIDDEN.into();
            }
        }
        if self.proxy.contains('@') {
            self.proxy = Url::parse(&self.proxy)
                .ok()
                .and_then(|mut url| {
                    url.set_username(HIDDEN).ok()?;
                    url.set_password(None).ok()?;
                    Some(url.into())
                })
                .unwrap_or_else(|| HIDDEN.into());
        }
    }

    /// Fields that a remote form returned unchanged keep their stored values.
    pub fn restore_secrets(&mut self, current: &Self) {
        let mut hidden = current.clone();
        hidden.hide_secrets();
        for (field, hidden, stored) in [
            (&mut self.proxy, hidden.proxy, &current.proxy),
            (&mut self.tmdbtoken, hidden.tmdbtoken, &current.tmdbtoken),
            (&mut self.aigkey, hidden.aigkey, &current.aigkey),
            (&mut self.kptoken, hidden.kptoken, &current.kptoken),
        ] {
            if *field == hidden {
                field.clone_from(stored);
            }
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
        for (name, port) in [("port", &self.port), ("httpsport", &self.httpsport)] {
            ensure!(
                port.parse::<u16>().is_ok_and(|port| port != 0),
                "{name} must be a number from 1 to 65535"
            );
        }
        ensure!(
            self.port.parse::<u16>()? != self.httpsport.parse::<u16>()?,
            "port and httpsport must differ"
        );
        self.certificate_name()?;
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
                ("httpsport", &self.httpsport),
                ("domain", &self.domain),
                ("httpspassword", &self.httpspassword),
                ("proxy", &self.proxy),
                ("tmdbtoken", &self.tmdbtoken),
                ("aigkey", &self.aigkey),
                ("kptoken", &self.kptoken),
            ] {
                writeln!(out, "{key}: {}", serde_json::to_string(value)?)?;
            }
            writeln!(out, "useproxy: {}", self.useproxy)?;
            writeln!(out, "collections: {}", self.collections)?;
            Ok(())
        })
    }
}

pub(crate) fn is_lan_ip(ip: IpAddr) -> bool {
    match ip.to_canonical() {
        IpAddr::V4(ip) => ip.is_loopback() || ip.is_private() || ip.is_link_local(),
        IpAddr::V6(ip) => ip.is_loopback() || ip.is_unique_local() || ip.is_unicast_link_local(),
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
        let mut cfg = Config::parse("host: https://example.test # base\nport: 3456\nproxy: 'socks5h://example.test:333'\nuseproxy: true\ntmdbtoken: 'Bearer it''s a # token'\naigkey: \" A#Z \"\nkptoken: kp # key\ncollections: false").unwrap();
        cfg.normalize();
        assert_eq!(cfg.tmdbtoken, "Bearer it's a # token");
        assert_eq!(cfg.aigkey, "A#Z");
        assert_eq!((&*cfg.kptoken, cfg.collections), ("kp", false));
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
        fs::remove_file(dir.path().join("aig.key")).unwrap();
        cfg.aigkey.clear();
        assert!(cfg.require_keys(&paths).is_err());
        cfg.collections = false;
        cfg.require_keys(&paths).unwrap();
    }

    #[test]
    fn stores_the_password_without_touching_other_lines() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.yml");
        let first = "# my comment\nport: 1234 # web\nhttpspassword: old\ntmdbtoken: 'a'\n";
        fs::write(&path, first).unwrap();
        Config::store_password(&path, "new-password-123456").unwrap();
        assert_eq!(
            fs::read_to_string(&path).unwrap(),
            "# my comment\nport: 1234 # web\ntmdbtoken: 'a'\nhttpspassword: \"new-password-123456\"\n"
        );
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = fs::metadata(&path).unwrap().permissions().mode();
            assert_eq!(mode & 0o777, 0o600);
        }
        fs::write(&path, r#"{"port":"1234"}"#).unwrap();
        Config::store_password(&path, "new-password-123456").unwrap();
        let cfg = Config::read(&path).unwrap();
        assert_eq!(cfg.strong_password(), Some("new-password-123456"));
        assert_eq!(cfg.port, "1234");
        assert!(!serde_json::to_string(&cfg).unwrap().contains("password"));
        fs::write(&path, "httpspassword: short").unwrap();
        assert_eq!(Config::read(&path).unwrap().strong_password(), None);
        fs::write(&path, "port: 'broken").unwrap();
        assert!(Config::store_password(&path, "new-password-123456").is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "port: 'broken");
    }

    #[test]
    fn https_port_prefers_the_command_line_and_defaults_to_8443() {
        let dir = tempfile::tempdir().unwrap();
        let paths = Paths::new(dir.path(), dir.path());
        let mut overrides = Overrides::default();
        fs::write(&paths.config, "tmdbtoken: a\naigkey: b\n").unwrap();
        let port = |o: &Overrides| Config::runtime(&paths, o).map(|c| c.httpsport);
        assert_eq!(port(&overrides).unwrap(), "8443");
        fs::write(&paths.config, "tmdbtoken: a\naigkey: b\nhttpsport: 9443\n").unwrap();
        assert_eq!(port(&overrides).unwrap(), "9443");
        overrides.https_port = Some("10443".into());
        assert_eq!(port(&overrides).unwrap(), "10443");
        for bad in ["0", "x", "38888"] {
            overrides.https_port = Some(bad.into());
            assert!(port(&overrides).is_err());
        }
    }

    #[test]
    fn accepts_only_public_names_for_certificates() {
        let name = |domain: &str| {
            Config {
                domain: domain.into(),
                ..Config::default()
            }
            .certificate_name()
        };
        for (domain, expected) in [
            ("Media.Example.com", "media.example.com"),
            ("пример.рф", "xn--e1afmkfd.xn--p1ai"),
            ("203.0.113.7", "203.0.113.7"),
            ("2001:DB8::7", "2001:db8::7"),
        ] {
            assert_eq!(name(domain).unwrap().as_deref(), Some(expected));
        }
        assert_eq!(name("").unwrap(), None);
        for bad in [
            "media",
            "https://example.com",
            "example.com:443",
            "example.com/../x",
            "*.example.com",
            "-a.example.com",
            "example..com",
            "192.168.1.2",
            "::1",
        ] {
            assert!(name(bad).is_err(), "{bad}");
        }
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
