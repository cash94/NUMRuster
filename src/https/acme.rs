//! Free certificates through ACME. The tls-alpn-01 check uses the HTTPS port itself.
use super::certificate::{acme_file, check, days_left, store};
use crate::files::atomic_write;
use anyhow::{Context, Result, bail, ensure};
use instant_acme::{
    Account, AccountCredentials, AuthorizationStatus, BodyWrapper, BytesResponse, ChallengeType,
    HttpClient, Identifier, LetsEncrypt, NewAccount, NewOrder, OrderStatus, RetryPolicy,
};
use rcgen::{CertificateParams, CustomExtension, DistinguishedName, KeyPair};
use std::{
    env,
    fs::{self, File, TryLockError},
    net::IpAddr,
    path::Path,
    pin::Pin,
    time::Duration,
};

pub(super) const ALPN: &[u8] = b"acme-tls/1";
pub(super) const CHALLENGE: &str = "challenge.pem";
const LIMIT: Duration = Duration::from_secs(5 * 60);

struct Client(reqwest::Client);

impl Client {
    fn new() -> Result<Self> {
        let mut builder = reqwest::Client::builder()
            .no_proxy()
            .https_only(true)
            .redirect(reqwest::redirect::Policy::none())
            .timeout(Duration::from_secs(30));
        // For a private ACME server or a local test server.
        if let Ok(path) = env::var("ACME_CA_FILE") {
            let pem = fs::read(path).context("cannot read ACME_CA_FILE")?;
            builder = builder.add_root_certificate(reqwest::Certificate::from_pem(&pem)?);
        }
        Ok(Self(builder.build()?))
    }
}

impl HttpClient for Client {
    fn request(
        &self,
        request: axum::http::Request<BodyWrapper<axum::body::Bytes>>,
    ) -> Pin<Box<dyn Future<Output = Result<BytesResponse, instant_acme::Error>> + Send>> {
        let client = self.0.clone();
        Box::pin(async move {
            let other = |error: reqwest::Error| instant_acme::Error::Other(Box::new(error));
            let (parts, body) = request.into_parts();
            let request = axum::http::Request::from_parts(parts, reqwest::Body::wrap(body));
            let request = reqwest::Request::try_from(request).map_err(other)?;
            let response = client.execute(request).await.map_err(other)?;
            Ok(axum::http::Response::<reqwest::Body>::from(response).into())
        })
    }
}

async fn account(dir: &Path) -> Result<Account> {
    let url = env::var("ACME_DIRECTORY").unwrap_or_else(|_| LetsEncrypt::Production.url().into());
    // Accounts belong to one server, so a test server gets its own file.
    let path = dir.join(format!("account-{}.json", &super::hash(&url)[..8]));
    let builder = Account::builder_with_http(Box::new(Client::new()?));
    if path.exists() {
        let saved: AccountCredentials = serde_json::from_slice(&fs::read(&path)?)
            .with_context(|| format!("invalid {}", path.display()))?;
        return Ok(builder.from_credentials(saved).await?);
    }
    let new = NewAccount {
        contact: &[],
        terms_of_service_agreed: true,
        only_return_existing: false,
    };
    let (account, credentials) = builder.create(&new, url, None).await?;
    atomic_write(&path, false, |out| {
        Ok(serde_json::to_writer(out, &credentials)?)
    })?;
    Ok(account)
}

pub(super) fn write_challenge(dir: &Path, name: &str, digest: &[u8]) -> Result<()> {
    let key = KeyPair::generate()?;
    let mut params = CertificateParams::new([name.to_owned()])?;
    params.custom_extensions = vec![CustomExtension::new_acme_identifier(digest)];
    let cert = params.self_signed(&key)?;
    store(&dir.join(CHALLENGE), &key.serialize_pem(), &cert.pem())
}

/// Get a new certificate and store it. Something must be serving
/// [`super::Server`] on the HTTPS port meanwhile.
pub(super) async fn obtain(dir: &Path, name: &str) -> Result<()> {
    fs::create_dir_all(dir)?;
    let lock = File::create(dir.join("acme.lock"))?;
    if let Err(TryLockError::WouldBlock) = lock.try_lock() {
        bail!("another certificate request is already running");
    }
    let result = tokio::time::timeout(LIMIT, order(dir, name))
        .await
        .context("the certificate request took too long")
        .flatten();
    let _ = fs::remove_file(dir.join(CHALLENGE));
    result?;
    let days = days_left(&acme_file(dir, name))?;
    tracing::info!(name, days, "Let's Encrypt certificate received");
    Ok(())
}

async fn order(dir: &Path, name: &str) -> Result<()> {
    let account = account(dir).await.context("ACME account")?;
    let ip = name.parse::<IpAddr>().ok();
    let identifiers = [ip.map_or_else(|| Identifier::Dns(name.into()), Identifier::Ip)];
    let mut request = NewOrder::new(&identifiers);
    // Let's Encrypt issues certificates for IP addresses only with this profile.
    if ip.is_some() && account.profiles().any(|p| p.name == "shortlived") {
        request = request.profile("shortlived");
    }
    let mut order = account.new_order(&request).await?;
    let mut authorizations = order.authorizations();
    while let Some(authorization) = authorizations.next().await {
        let mut authorization = authorization?;
        if authorization.status == AuthorizationStatus::Valid {
            continue;
        }
        let mut challenge = authorization
            .challenge(ChallengeType::TlsAlpn01)
            .context("the server does not offer tls-alpn-01")?;
        write_challenge(dir, name, challenge.key_authorization().digest().as_ref())?;
        challenge.set_ready().await?;
    }
    let policy = RetryPolicy::new().timeout(Duration::from_secs(120));
    let status = order
        .poll_ready(&policy)
        .await
        .context("not confirmed, external port 443 must lead to the HTTPS port")?;
    ensure!(status == OrderStatus::Ready, "order status {status:?}");
    let key = KeyPair::generate()?;
    let mut params = CertificateParams::new([name.to_owned()])?;
    params.distinguished_name = DistinguishedName::new();
    order
        .finalize_csr(params.serialize_request(&key)?.der())
        .await?;
    let chain = order.poll_certificate(&policy).await?;
    let key = key.serialize_pem();
    check(&key, &chain)?;
    store(&acme_file(dir, name), &key, &chain)
}
