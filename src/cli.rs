use crate::{
    config::Overrides,
    files::Paths,
    https::Own,
    jobs::{ALL, Job},
};
use anyhow::{Context, Result, bail, ensure};
use std::{
    env,
    net::{IpAddr, Ipv4Addr},
    path::PathBuf,
};

const HELP: &str = "NUMRuster — сервер поиска и генератор каталогов

Запуск: numruster [ПАРАМЕТРЫ]

  -p, --port PORT       Порт HTTP, по умолчанию 38888
      --bind IP         Адрес HTTP и HTTPS, по умолчанию 0.0.0.0
      --https-port PORT Порт HTTPS с входом по паролю, по умолчанию 8443
      --new-password    Создать новый пароль HTTPS, записать в config.yml и показать
      --ssl-certgen     Получить новый сертификат Let's Encrypt для domain и выйти
      --ssl-cert FILE   Свой сертификат PEM вместо Let's Encrypt
      --ssl-key FILE    Ключ к нему, если он не в том же файле
      --migrate FILE    Перенести данные из базы NUMParser (numparser.db) и выйти
      --proxy URL       Прокси HTTP(S) или SOCKS
      --useproxy        Читать адреса из proxy.list по очереди
      --data-dir PATH   Общий каталог конфигурации, базы и релизов
      --config PATH     Другой путь к config.yml
      --profile         Диагностика на 127.0.0.1:6060/debug/metrics
      --serve-only      Только веб-сервер, без заданий и расхода квот
      --once            Выполнить все задачи один раз без HTTP-сервера
      --job JOB         Разово выполнить releases, years или collections
      --check-config    Проверить настройки и наличие ключей без запуска
  -h, --help            Показать эту справку
  -V, --version         Показать версию";

#[derive(PartialEq, Eq, Debug)]
pub enum Mode {
    Server,
    ServeOnly,
    Check,
    NewPassword,
    NewCertificate,
    Migrate(PathBuf),
    Once(Vec<Job>),
}

pub struct Options {
    pub paths: Paths,
    pub bind: IpAddr,
    pub own: Option<Own>,
    pub overrides: Overrides,
    pub mode: Mode,
    pub profile: bool,
}

pub fn parse(args: impl IntoIterator<Item = String>) -> Result<Option<Options>> {
    let mut args = args.into_iter();
    let mut bind = IpAddr::V4(Ipv4Addr::UNSPECIFIED);
    let mut overrides = Overrides::default();
    let mut config = None;
    let mut cert: Option<PathBuf> = None;
    let mut key: Option<PathBuf> = None;
    let mut data: Option<PathBuf> = None;
    let mut profile = false;
    let mut mode = Mode::Server;
    while let Some(arg) = args.next() {
        let (flag, inline) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        let mut value = || {
            inline
                .map(str::to_owned)
                .or_else(|| args.next())
                .filter(|s| !s.is_empty())
                .with_context(|| format!("missing value for {flag}"))
        };
        let mut set_mode = |new| {
            ensure!(mode == Mode::Server, "choose only one run mode");
            mode = new;
            Ok::<_, anyhow::Error>(())
        };
        match flag {
            "--version" | "-V" => {
                println!("NUMRuster {}", env!("CARGO_PKG_VERSION"));
                return Ok(None);
            }
            "--help" | "-h" => {
                println!("{HELP}");
                return Ok(None);
            }
            "--port" | "-p" => overrides.port = Some(value()?),
            "--https-port" => overrides.https_port = Some(value()?),
            "--new-password" if inline.is_none() => set_mode(Mode::NewPassword)?,
            "--ssl-certgen" if inline.is_none() => set_mode(Mode::NewCertificate)?,
            "--migrate" => {
                let file = PathBuf::from(value()?);
                set_mode(Mode::Migrate(file))?;
            }
            "--ssl-cert" => cert = Some(value()?.into()),
            "--ssl-key" => key = Some(value()?.into()),
            "-proxy" | "--proxy" => overrides.proxy = Some(value()?),
            "--useproxy" => overrides.useproxy = Some(inline.unwrap_or("true").parse()?),
            "--bind" => bind = value()?.parse().context("invalid bind IP")?,
            "--data-dir" => data = Some(value()?.into()),
            "--config" => config = Some(PathBuf::from(value()?)),
            "--profile" if inline.is_none() => profile = true,
            "--serve-only" if inline.is_none() => set_mode(Mode::ServeOnly)?,
            "--check-config" if inline.is_none() => set_mode(Mode::Check)?,
            "--once" if inline.is_none() => set_mode(Mode::Once(ALL.to_vec()))?,
            "--job" => {
                let job = match value()?.as_str() {
                    "releases" => Job::Releases,
                    "years" => Job::Years,
                    "collections" => Job::Collections,
                    _ => bail!("--job accepts releases, years or collections"),
                };
                set_mode(Mode::Once(vec![job]))?;
            }
            _ => bail!("unknown option {flag}, see --help"),
        }
    }
    ensure!(
        key.is_none() || cert.is_some(),
        "--ssl-key needs --ssl-cert"
    );
    ensure!(
        cert.is_none() || mode != Mode::NewCertificate,
        "choose either --ssl-certgen or --ssl-cert"
    );
    let own = cert.map(|cert| Own {
        key: key.unwrap_or_else(|| cert.clone()),
        cert,
    });
    let mut paths = if let Some(dir) = data {
        let root = env::current_dir()?.join(dir);
        Paths::new(&root, &root)
    } else {
        let exe = env::current_exe()?;
        Paths::new(
            &env::current_dir()?,
            exe.parent().context("no executable directory")?,
        )
    };
    if let Some(path) = config {
        paths.config = path;
    }
    Ok(Some(Options {
        paths,
        bind,
        own,
        overrides,
        mode,
        profile,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_go_flags_and_rejects_ambiguous_modes() -> Result<()> {
        let args = [
            "-p",
            "1234",
            "--proxy=http://localhost:80",
            "--useproxy",
            "--profile",
            "--job",
            "years",
        ];
        let options = parse(args.map(str::to_owned))?.unwrap();
        assert_eq!(options.overrides.port.as_deref(), Some("1234"));
        assert_eq!(options.overrides.useproxy, Some(true));
        assert_eq!(options.mode, Mode::Once(vec![Job::Years]));
        assert!(options.profile);
        let options = parse(["--ssl-cert", "a.pem"].map(str::to_owned))?.unwrap();
        assert_eq!(options.own.unwrap().key, PathBuf::from("a.pem"));
        assert!(parse(["--ssl-key", "a.pem"].map(str::to_owned)).is_err());
        assert!(parse(["--ssl-certgen", "--ssl-cert=a.pem"].map(str::to_owned)).is_err());
        let options = parse(["--migrate", "old.db"].map(str::to_owned))?.unwrap();
        assert_eq!(options.mode, Mode::Migrate("old.db".into()));
        assert!(parse(["--migrate"].map(str::to_owned)).is_err());
        assert!(parse(["--migrate=old.db", "--once"].map(str::to_owned)).is_err());
        assert!(parse(["--once", "--serve-only"].map(str::to_owned)).is_err());
        let options = parse(["--https-port", "8443"].map(str::to_owned))?.unwrap();
        assert_eq!(options.overrides.https_port.as_deref(), Some("8443"));
        assert!(parse(["--proxy"].map(str::to_owned)).is_err());
        Ok(())
    }
}
