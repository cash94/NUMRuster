//! Certificates on disk: the user's own, from Let's Encrypt, or self-signed.
use super::{acme, hex, provider};
use crate::{config::Config, files::atomic_write};
use anyhow::{Context, Result, ensure};
use ring::digest::{SHA256, digest};
use rustls::{
    pki_types::{CertificateDer, PrivateKeyDer, pem::PemObject},
    server::{ClientHello, ResolvesServerCert},
    sign::CertifiedKey,
};
use std::{
    fs,
    io::Write,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, RwLock},
    time::{Duration, SystemTime, UNIX_EPOCH},
};
use tokio::time::Instant;
use x509_parser::prelude::{FromDer, X509Certificate};

const CHECK: Duration = Duration::from_secs(10);
/// Let's Encrypt allows only a few failed attempts per hour.
const RETRY: Duration = Duration::from_secs(6 * 60 * 60);

/// Files from `--ssl-cert` and `--ssl-key`. One file can hold both parts.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Own {
    pub cert: PathBuf,
    pub key: PathBuf,
}

#[derive(Debug)]
pub struct Certificates {
    pub(super) dir: PathBuf,
    config: PathBuf,
    own: Option<Own>,
    current: RwLock<Arc<CertifiedKey>>,
    /// The name and time of the next allowed attempt after a failure.
    retry: Mutex<Option<(String, Instant)>>,
}

impl ResolvesServerCert for Certificates {
    fn resolve(&self, hello: ClientHello<'_>) -> Option<Arc<CertifiedKey>> {
        if hello
            .alpn()
            .is_some_and(|mut names| names.any(|name| name == acme::ALPN))
        {
            // The file may come from a separate --ssl-certgen process.
            return load_challenge(&self.dir).ok().map(Arc::new);
        }
        Some(self.current.read().unwrap().clone())
    }
}

type Pair = (Vec<CertificateDer<'static>>, PrivateKeyDer<'static>);

fn parse(cert: &[u8], key: &[u8]) -> Result<Pair> {
    let chain = CertificateDer::pem_slice_iter(cert)
        .collect::<Result<Vec<_>, _>>()
        .ok()
        .filter(|chain| !chain.is_empty())
        .context("no valid PEM certificate")?;
    let key = PrivateKeyDer::from_pem_slice(key)
        .ok()
        .context("no valid PEM private key")?;
    Ok((chain, key))
}

fn load(cert: &[u8], key: &[u8]) -> Result<CertifiedKey> {
    let (chain, key) = parse(cert, key)?;
    CertifiedKey::from_der(chain, key, &provider()).context("certificate and key do not match")
}

/// `load` would reject the critical extension that the ACME check requires.
fn load_challenge(dir: &Path) -> Result<CertifiedKey> {
    let pem = fs::read(dir.join(acme::CHALLENGE))?;
    let (chain, key) = parse(&pem, &pem)?;
    let key = provider().key_provider.load_private_key(key)?;
    Ok(CertifiedKey::new(chain, key))
}

fn load_file(path: &Path) -> Result<CertifiedKey> {
    let pem = fs::read(path).with_context(|| format!("cannot read {}", path.display()))?;
    load(&pem, &pem).with_context(|| path.display().to_string())
}

/// One file with the key and the chain cannot be left half replaced.
pub(super) fn store(path: &Path, key: &str, chain: &str) -> Result<()> {
    atomic_write(path, false, |out| Ok(write!(out, "{key}{chain}")?))
}

/// The last good certificate must not be replaced by an unusable one.
pub(super) fn check(key: &str, chain: &str) -> Result<()> {
    load(chain.as_bytes(), key.as_bytes()).map(drop)
}

pub(super) fn acme_file(dir: &Path, name: &str) -> PathBuf {
    // An IPv6 address contains characters that Windows rejects.
    dir.join(format!("acme-{}.pem", name.replace(':', "_")))
}

/// Seconds of validity: in total and from now on.
fn validity(cert: &CertifiedKey) -> Result<(i64, i64)> {
    let (_, parsed) = X509Certificate::from_der(&cert.cert[0]).context("unreadable certificate")?;
    let (start, end) = (
        parsed.validity().not_before.timestamp(),
        parsed.validity().not_after.timestamp(),
    );
    let now = SystemTime::now().duration_since(UNIX_EPOCH)?.as_secs();
    Ok((end - start, end - i64::try_from(now)?))
}

/// A certificate is due when it is missing or in the last third of its life.
fn is_due(path: &Path) -> bool {
    load_file(path)
        .and_then(|cert| validity(&cert))
        .map_or(true, |(total, left)| left < total / 3)
}

impl Certificates {
    pub fn open(dir: PathBuf, config: PathBuf, own: Option<Own>) -> Result<Self> {
        let current = RwLock::new(Arc::new(Self::choose(&dir, &config, own.as_ref())?));
        Ok(Self {
            dir,
            config,
            own,
            current,
            retry: Mutex::default(),
        })
    }

    fn choose(dir: &Path, config: &Path, own: Option<&Own>) -> Result<CertifiedKey> {
        if let Some(own) = own {
            let read = |path: &Path| {
                fs::read(path).with_context(|| format!("cannot read {}", path.display()))
            };
            return load(&read(&own.cert)?, &read(&own.key)?).context("--ssl-cert");
        }
        if let Some(name) = Config::read(config)?.certificate_name()? {
            let path = acme_file(dir, &name);
            if path.exists() {
                return load_file(&path);
            }
        }
        let path = dir.join("self-signed.pem");
        if !path.exists() {
            let new = rcgen::generate_simple_self_signed(["localhost".to_owned()])?;
            store(&path, &new.signing_key.serialize_pem(), &new.cert.pem())?;
        }
        load_file(&path)
    }

    pub fn fingerprint(&self) -> String {
        let current = self.current.read().unwrap();
        hex(digest(&SHA256, &current.cert[0]).as_ref())
    }

    /// Pick up files that were replaced and a name that was changed in the settings.
    fn reload(&self) {
        match Self::choose(&self.dir, &self.config, self.own.as_ref()) {
            Ok(new) if new.cert != self.current.read().unwrap().cert => {
                *self.current.write().unwrap() = Arc::new(new);
                tracing::info!(sha256 = self.fingerprint(), "HTTPS certificate changed");
            }
            Ok(_) => {}
            Err(error) => tracing::debug!("keeping the previous HTTPS certificate: {error:#}"),
        }
    }

    /// The name that needs a certificate from Let's Encrypt now, if any.
    fn wanted(&self) -> Option<String> {
        if self.own.is_some() {
            return None;
        }
        let name = Config::read(&self.config).ok()?.certificate_name().ok()??;
        let waiting = self
            .retry
            .lock()
            .unwrap()
            .as_ref()
            .is_some_and(|(failed, until)| *failed == name && *until > Instant::now());
        (!waiting && is_due(&acme_file(&self.dir, &name))).then_some(name)
    }

    /// Runs next to the listener, which has to answer the validation request.
    pub async fn maintain(&self) {
        let mut tick = tokio::time::interval(CHECK);
        loop {
            tick.tick().await;
            self.reload();
            let Some(name) = self.wanted() else {
                continue;
            };
            tracing::info!(name, "requesting a Let's Encrypt certificate");
            match acme::obtain(&self.dir, &name).await {
                Ok(()) => self.reload(),
                Err(error) => {
                    tracing::warn!("no Let's Encrypt certificate, next try in 6 hours: {error:#}");
                    *self.retry.lock().unwrap() = Some((name, Instant::now() + RETRY));
                }
            }
        }
    }
}

pub(super) fn days_left(path: &Path) -> Result<i64> {
    let (_, left) = validity(&load_file(path)?)?;
    ensure!(left > 0, "the new certificate has already expired");
    Ok(left / (24 * 60 * 60))
}

#[cfg(test)]
mod tests {
    use super::*;
    use rcgen::{CertificateParams, KeyPair, date_time_ymd};

    fn pair(years: Option<(i32, i32)>) -> (String, String) {
        let key = KeyPair::generate().unwrap();
        let mut params = CertificateParams::new(["example.test".to_owned()]).unwrap();
        if let Some((from, to)) = years {
            params.not_before = date_time_ymd(from, 1, 1);
            params.not_after = date_time_ymd(to, 1, 1);
        }
        let cert = params.self_signed(&key).unwrap();
        (key.serialize_pem(), cert.pem())
    }

    fn setup(config: &str) -> (tempfile::TempDir, PathBuf, PathBuf) {
        let tmp = tempfile::tempdir().unwrap();
        let config_path = tmp.path().join("config.yml");
        fs::write(&config_path, config).unwrap();
        let dir = tmp.path().join("tls");
        (tmp, dir, config_path)
    }

    #[test]
    fn keeps_one_private_self_signed_certificate_without_a_domain() {
        let (_tmp, dir, config) = setup("");
        let open = || Certificates::open(dir.clone(), config.clone(), None).unwrap();
        let first = open();
        assert_eq!(open().fingerprint(), first.fingerprint());
        assert_eq!(first.wanted(), None);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let file = fs::metadata(dir.join("self-signed.pem")).unwrap();
            assert_eq!(file.permissions().mode() & 0o777, 0o600);
        }
    }

    #[test]
    fn serves_the_acme_challenge_certificate() {
        let tmp = tempfile::tempdir().unwrap();
        assert!(load_challenge(tmp.path()).is_err());
        acme::write_challenge(tmp.path(), "example.test", &[7; 32]).unwrap();
        let challenge = load_challenge(tmp.path()).unwrap();
        let (_, parsed) = X509Certificate::from_der(&challenge.cert[0]).unwrap();
        assert!(
            parsed
                .extensions()
                .iter()
                .any(|e| e.critical && e.value.ends_with(&[7; 32]))
        );
    }

    #[test]
    fn requests_a_certificate_when_it_is_missing_old_or_for_another_domain() {
        let (_tmp, dir, config) = setup("domain: a.example.test");
        let certificates = Certificates::open(dir.clone(), config.clone(), None).unwrap();
        let self_signed = certificates.fingerprint();
        assert_eq!(certificates.wanted().as_deref(), Some("a.example.test"));

        let (key, chain) = pair(Some((2020, 2090)));
        store(&acme_file(&dir, "a.example.test"), &key, &chain).unwrap();
        certificates.reload();
        assert_ne!(certificates.fingerprint(), self_signed);
        assert_eq!(certificates.wanted(), None);

        let (key, chain) = pair(Some((1980, 2030)));
        store(&acme_file(&dir, "a.example.test"), &key, &chain).unwrap();
        assert_eq!(certificates.wanted().as_deref(), Some("a.example.test"));

        *certificates.retry.lock().unwrap() =
            Some(("a.example.test".into(), Instant::now() + RETRY));
        assert_eq!(certificates.wanted(), None);
        fs::write(&config, "domain: b.example.test").unwrap();
        assert_eq!(certificates.wanted().as_deref(), Some("b.example.test"));
    }

    #[test]
    fn prefers_own_files_follows_renewals_and_survives_broken_ones() {
        let (tmp, dir, config) = setup("domain: a.example.test");
        let own = Own {
            cert: tmp.path().join("cert.pem"),
            key: tmp.path().join("key.pem"),
        };
        let open = |own: &Own| Certificates::open(dir.clone(), config.clone(), Some(own.clone()));
        assert!(open(&own).is_err());
        let (key, chain) = pair(None);
        fs::write(&own.cert, &chain).unwrap();
        fs::write(&own.key, &key).unwrap();
        let certificates = open(&own).unwrap();
        assert_eq!(certificates.wanted(), None);
        let first = certificates.fingerprint();

        let (key, chain) = pair(None);
        fs::write(&own.cert, &chain).unwrap();
        certificates.reload();
        assert_eq!(
            certificates.fingerprint(),
            first,
            "the key is not replaced yet"
        );
        assert!(open(&own).is_err());
        fs::write(&own.key, &key).unwrap();
        certificates.reload();
        assert_ne!(certificates.fingerprint(), first);

        let both = tmp.path().join("both.pem");
        fs::write(&both, format!("{chain}{key}")).unwrap();
        let single = Own {
            cert: both.clone(),
            key: both,
        };
        assert_eq!(
            open(&single).unwrap().fingerprint(),
            certificates.fingerprint()
        );
        assert!(!dir.exists());
    }
}
