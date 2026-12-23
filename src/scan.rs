use crate::{
    http::Http,
    parser::{self, CATEGORIES},
    search::Catalog,
    store::Store,
};
use anyhow::{Result, ensure};
use futures_util::{StreamExt, stream};
use std::{collections::HashSet, sync::Arc};

/// The tracker permanently serves some pages without rows in the middle of a
/// category. A longer run of them looks like an outage.
const MAX_EMPTY_PAGES: u32 = 3;

#[derive(Default, Debug)]
pub struct ScanReport {
    pub pages: usize,
    pub rows: usize,
    pub failed: usize,
}

/// Categories run concurrently, pages within one category remain sequential.
/// Stop at a page made entirely of hashes present before this scan.
pub async fn scan(http: &Http, store: &Arc<Store>, previous: &Catalog) -> Result<ScanReport> {
    let known: HashSet<_> = previous.rows.iter().map(|row| row.hash.as_str()).collect();
    let mut tasks = stream::iter(CATEGORIES)
        .map(|cat| {
            let known = &known;
            async move {
                let mut report = ScanReport::default();
                if let Err(error) = category(http, store, known, cat, &mut report).await {
                    tracing::warn!(cat, %error, "category incomplete");
                    report.failed = 1;
                }
                report
            }
        })
        .buffer_unordered(CATEGORIES.len());
    let mut report = ScanReport::default();
    while let Some(part) = tasks.next().await {
        report.pages += part.pages;
        report.rows += part.rows;
        report.failed += part.failed;
    }
    tracing::info!(?report, "tracker scan finished");
    ensure!(report.pages > 0, "no tracker pages processed");
    Ok(report)
}

async fn category(
    http: &Http,
    store: &Arc<Store>,
    known: &HashSet<&str>,
    cat: &'static str,
    report: &mut ScanReport,
) -> Result<()> {
    let resume = store.resume_at(cat)?;
    let mut last = 0;
    let mut page = 0;
    let mut empty = 0;
    while page <= last {
        let body = http.tracker(&format!("/browse/{page}/{cat}/0/0")).await?;
        let parsed = tokio::task::spawn_blocking(move || parser::page(&body, cat)).await??;
        if page == 0 {
            last = parsed.last_page;
        }
        let count = parsed.items.len();
        if count == 0 && page < last {
            empty += 1;
            ensure!(
                page > 0 && empty <= MAX_EMPTY_PAGES,
                "empty page {page} before last page {last}"
            );
            // Leave the cursor alone. Only a later page with rows may move it
            // past the gap, so an outage resumes at the first empty page.
            tracing::warn!(cat, page, last, "skipping empty tracker page");
            report.pages += 1;
            page += 1;
            continue;
        }
        empty = 0;
        let all_known = parsed.items.iter().all(|t| known.contains(t.hash.as_str()));
        // Revisit the newest page, even on recovery. A previously committed
        // prefix is not evidence that the rest of the catalogue was scanned.
        let done = page == last || (all_known && page >= resume);
        let next = if done {
            0
        } else if all_known {
            resume.min(last)
        } else {
            page + 1
        };
        let cursor = if done { 0 } else { next.max(resume) };
        let store = store.clone();
        tokio::task::spawn_blocking(move || store.save_page(&parsed.items, Some((cat, cursor))))
            .await??;
        report.pages += 1;
        report.rows += count;
        if done {
            break;
        }
        page = next;
    }
    Ok(())
}
