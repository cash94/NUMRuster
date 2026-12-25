use crate::{
    collections,
    config::{Config, Overrides, Ports},
    files::Paths,
    http::Http,
    releases::{Publisher, export},
    scan,
    search::Catalog,
    store::Store,
    tmdb::Tmdb,
    web::App,
};
use anyhow::{Context, Result, ensure};
use jiff::{ZonedDateTime, civil::Weekday, tz::TimeZone};
use std::{process::Stdio, sync::Arc, time::Duration};
use tokio::{
    process::Command,
    time::{sleep, timeout},
};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Job {
    Releases,
    Years,
    Collections,
}

pub const ALL: [Job; 3] = [Job::Releases, Job::Years, Job::Collections];

/// Gemini resets daily quotas at midnight Pacific time. Allow a small margin.
fn after_quota_reset(now: &ZonedDateTime) -> Result<ZonedDateTime> {
    let pacific = TimeZone::posix("PST8PDT,M3.2.0,M11.1.0")?;
    let mut date = now.with_time_zone(pacific.clone()).date();
    loop {
        let reset = date.at(0, 5, 0, 0).to_zoned_datetime(pacific.clone())?;
        if reset.timestamp() > now.timestamp() {
            return Ok(reset.with_time_zone(now.time_zone().clone()));
        }
        date = date.tomorrow()?;
    }
}

impl Job {
    /// Collections are weekly. An unfinished release continues every day, as
    /// soon as the Gemini quota is available again.
    fn next(self, now: &ZonedDateTime, unfinished: bool) -> Result<ZonedDateTime> {
        if self == Self::Collections && unfinished {
            return after_quota_reset(now);
        }
        let times: &[(i8, i8)] = match self {
            Self::Releases => &[
                (2, 0),
                (5, 0),
                (8, 0),
                (11, 0),
                (14, 0),
                (17, 0),
                (20, 0),
                (23, 0),
            ],
            Self::Years => &[(2, 30)],
            Self::Collections => &[(0, 0)],
        };
        let mut date = now.date();
        loop {
            if self != Self::Collections || date.weekday() == Weekday::Friday {
                for &(hour, minute) in times {
                    let candidate = date
                        .at(hour, minute, 0, 0)
                        .to_zoned_datetime(now.time_zone().clone())?;
                    if candidate.timestamp() > now.timestamp() {
                        return Ok(candidate);
                    }
                }
            }
            date = date.tomorrow()?;
        }
    }
}

pub struct Jobs {
    pub app: App,
    pub store: Arc<Store>,
    pub overrides: Overrides,
}

#[cfg(target_os = "android")]
const SHELL: &str = "/system/bin/sh";
#[cfg(not(target_os = "android"))]
const SHELL: &str = "/bin/sh";

async fn hook(paths: &Paths, script: &'static str) -> Result<()> {
    let path = paths.state.join(script);
    if !path.try_exists()? {
        return Ok(());
    }
    ensure!(path.is_file(), "{script} must be a regular file");
    let status = timeout(
        Duration::from_secs(300),
        Command::new(SHELL)
            .arg(path.canonicalize()?)
            .current_dir(&paths.state)
            .stdin(Stdio::null())
            .kill_on_drop(true)
            .status(),
    )
    .await
    .context("hook timeout")??;
    ensure!(status.success(), "{script} failed with {status}");
    Ok(())
}

impl Jobs {
    pub fn open(paths: Paths, overrides: Overrides, ports: Ports) -> Result<Self> {
        let store = Arc::new(Store::open(&paths.db())?);
        let catalog = Arc::new(Catalog::new(store.load()?));
        tracing::info!(rows = catalog.rows.len(), "catalog ready");
        Ok(Self {
            app: App::new(paths, catalog, ports),
            store,
            overrides,
        })
    }

    fn snapshot(&self) -> Arc<Catalog> {
        self.app.catalog.borrow().clone()
    }

    async fn refresh(&self) -> Result<bool> {
        let store = self.store.clone();
        let current = self.snapshot();
        let new = tokio::task::spawn_blocking(move || {
            let changed = store.take_changes()?;
            Ok::<_, anyhow::Error>(
                (!changed.is_empty()).then(|| Arc::new(current.updated(changed))),
            )
        })
        .await??;
        if let Some(catalog) = new {
            tracing::info!(rows = catalog.rows.len(), "refreshed search catalog");
            self.app.catalog.send_replace(catalog);
            return Ok(true);
        }
        Ok(false)
    }

    async fn run(&self, job: Job) -> Result<()> {
        let cfg = Config::runtime(&self.app.paths, &self.overrides)?;
        if job == Job::Collections && !cfg.collections {
            tracing::info!("collections are off");
            return Ok(());
        }
        if cfg.useproxy {
            hook(&self.app.paths, "proxy.sh").await?;
        }
        let http = Http::new(&cfg, &self.app.paths)?;
        self.process(job, http).await?;
        hook(&self.app.paths, "copy.sh").await
    }

    pub async fn process(&self, job: Job, http: Http) -> Result<()> {
        let mut incomplete = 0;
        if job == Job::Releases {
            let report = scan::scan(&http, &self.store, &self.snapshot()).await?;
            incomplete = report.failed;
            self.refresh().await?;
        }
        let year = i32::from(ZonedDateTime::now().year());
        let paths = self.app.paths.clone();
        let host = http.host.clone();
        let publisher = Publisher {
            paths: paths.clone(),
            catalog: self.snapshot(),
            tmdb: Tmdb {
                http,
                store: self.store.clone(),
            },
        };
        let result = match job {
            Job::Releases => publisher.recent(year).await,
            Job::Years => {
                let legends = publisher.legends().await;
                let kinopoisk = publisher.kinopoisk().await;
                let years = publisher.years(year).await;
                legends.and(kinopoisk).and(years)
            }
            Job::Collections => publisher.collections().await,
        };
        drop(publisher);
        let changed = self.refresh().await?;
        if changed || job == Job::Releases {
            let catalog = self.snapshot();
            tokio::task::spawn_blocking(move || export::save_catalog(&paths, &catalog, &host))
                .await??;
        }
        result?;
        ensure!(incomplete == 0, "{incomplete} tracker categories failed");
        Ok(())
    }

    pub async fn run_all(&self, jobs: &[Job]) -> Result<()> {
        let mut failures = 0;
        for &job in jobs {
            tracing::info!(?job, "starting job");
            if let Err(err) = self.run(job).await {
                tracing::error!(?job, error = %format!("{err:#}"), "job failed");
                failures += 1;
            }
        }
        ensure!(failures == 0, "{failures} jobs failed");
        Ok(())
    }

    fn next_run(&self, job: Job) -> Result<ZonedDateTime> {
        let unfinished = job == Job::Collections && collections::unfinished(&self.app.paths);
        job.next(&ZonedDateTime::now(), unfinished)
    }

    pub async fn schedule(&self) -> Result<()> {
        let _ = self.run_all(&ALL).await;
        let mut schedule: Vec<_> = ALL
            .into_iter()
            .map(|job| Ok((job, self.next_run(job)?)))
            .collect::<Result<_>>()?;
        loop {
            let now = ZonedDateTime::now();
            let (job, next) = schedule
                .iter_mut()
                .min_by_key(|(_, t)| t.timestamp())
                .unwrap();
            if next.timestamp() <= now.timestamp() {
                let _ = self.run_all(&[*job]).await;
                *next = self.next_run(*job)?;
            } else {
                // Recheck wall time regularly to handle clock adjustments.
                let secs = next.timestamp().duration_since(now.timestamp()).as_secs();
                sleep(Duration::from_secs(secs.clamp(1, 60) as u64)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn schedules_all_eight_slots_and_rolls_over_to_tomorrow() -> Result<()> {
        let mut now: ZonedDateTime = "2026-12-23T01:00+00:00[UTC]".parse()?;
        for hour in [2, 5, 8, 11, 14, 17, 20, 23, 2] {
            now = Job::Releases.next(&now, false)?;
            assert_eq!(now.hour(), hour);
        }
        assert_eq!(now.date().to_string(), "2026-12-24");
        let years = Job::Years.next(&now, false)?;
        assert_eq!((years.hour(), years.minute()), (2, 30));
        let friday = Job::Collections.next(&now, false)?;
        assert_eq!(friday.date().to_string(), "2026-12-25");
        let mut retry = now.clone();
        for expected in ["2026-12-24T08:05:00Z", "2026-12-25T08:05:00Z"] {
            retry = Job::Collections.next(&retry, true)?;
            assert_eq!(retry.timestamp().to_string(), expected);
        }
        let summer: ZonedDateTime = "2026-07-01T12:00+03:00[Asia/Jerusalem]".parse()?;
        let retry = Job::Collections.next(&summer, true)?;
        assert_eq!(
            retry.to_string(),
            "2026-07-02T10:05:00+03:00[Asia/Jerusalem]"
        );
        assert_eq!(
            Job::Collections.next(&friday, false)?.date().to_string(),
            "2027-01-01"
        );
        Ok(())
    }

    #[tokio::test]
    async fn runs_optional_scripts_in_state_directory() -> Result<()> {
        let tmp = tempfile::tempdir()?;
        let paths = Paths::new(tmp.path(), tmp.path());
        hook(&paths, "copy.sh").await?;
        std::fs::write(
            paths.state.join("proxy.sh"),
            "printf 'test:80' > proxy.list",
        )?;
        hook(&paths, "proxy.sh").await?;
        assert_eq!(
            std::fs::read_to_string(paths.state.join("proxy.list"))?,
            "test:80"
        );
        Ok(())
    }
}
