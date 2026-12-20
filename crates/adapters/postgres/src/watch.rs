//! [`WatchStore`]: the works the update watcher looks after, and what each look saw
//! (`page_looks`).

use async_trait::async_trait;
use fanfold_app::{
    error::RepoError,
    ports::{WatchStore, Watched},
};
use fanfold_domain::{
    Timestamp,
    site::SiteRef,
    source::Source,
    timestamp::to_millis,
    watch::{PageState, Watch},
    work::WorkId,
};
use sqlx::{Row, postgres::PgRow};

use crate::{PgStore, backend, ts};

fn corrupt(what: &str) -> RepoError {
    RepoError::Backend(format!("corrupt page look: {what}"))
}

fn watched_from(row: &PgRow) -> Result<Watched, RepoError> {
    let get_err = |e: sqlx::Error| backend(&e);
    let work: i64 = row.try_get("work_id").map_err(get_err)?;
    let site: String = row.try_get("site").map_err(get_err)?;
    let id: String = row.try_get("site_id").map_err(get_err)?;
    let looked_at: Option<i64> = row.try_get("looked_at_ms").map_err(get_err)?;
    let chapters: Option<i32> = row.try_get("chapters").map_err(get_err)?;
    let last_published: Option<i64> = row.try_get("last_published_ms").map_err(get_err)?;
    let complete: Option<bool> = row.try_get("complete").map_err(get_err)?;
    let seen = match (chapters, complete) {
        (Some(chapters), Some(complete)) => Some(PageState {
            chapters: u32::try_from(chapters).map_err(|_| corrupt("chapters"))?,
            last_published: last_published.map(ts).transpose()?,
            complete,
        }),
        (None, None) => None,
        _ => return Err(corrupt("chapters and complete")),
    };
    Ok(Watched {
        work: WorkId::from_i64(work).ok_or_else(|| corrupt("work_id"))?,
        source: Source::from_parts(&site, &id).ok_or_else(|| corrupt("site"))?,
        watch: Watch {
            seen,
            looked_at: looked_at.map(ts).transpose()?,
        },
    })
}

#[async_trait]
impl WatchStore for PgStore {
    async fn watched(&self, sites: &[SiteRef]) -> Result<Vec<Watched>, RepoError> {
        let keys: Vec<&str> = sites.iter().map(|s| s.key()).collect();
        // The download source: the chosen one, else the first link (as `claim_next_except`).
        let rows = sqlx::query(
            "SELECT b.work_id, src.site, src.site_id,
                    p.looked_at_ms, p.chapters, p.last_published_ms, p.complete
             FROM books b
             CROSS JOIN LATERAL (
                 SELECT site, site_id FROM (
                     SELECT s.site, s.site_id, 0 AS rank, 0::bigint AS added_at_ms
                     FROM work_sources s WHERE s.work_id = b.work_id
                     UNION ALL
                     SELECT l.site, l.site_id, 1, l.added_at_ms
                     FROM work_links l WHERE l.work_id = b.work_id
                 ) candidates
                 ORDER BY rank, added_at_ms, site, site_id
                 LIMIT 1
             ) src
             LEFT JOIN page_looks p ON p.site = src.site AND p.site_id = src.site_id
             WHERE src.site = ANY($1::text[])
             ORDER BY b.work_id",
        )
        .bind(&keys)
        .fetch_all(&self.pool)
        .await
        .map_err(|e| backend(&e))?;
        rows.iter().map(watched_from).collect()
    }

    async fn record_look(
        &self,
        source: &Source,
        seen: Option<PageState>,
        at: Timestamp,
    ) -> Result<(), RepoError> {
        let chapters = seen.map(|s| i32::try_from(s.chapters).unwrap_or(i32::MAX));
        sqlx::query(
            "INSERT INTO page_looks
                 (site, site_id, looked_at_ms, chapters, last_published_ms, complete)
             VALUES ($1, $2, $3, $4, $5, $6)
             ON CONFLICT (site, site_id) DO UPDATE SET
                 looked_at_ms = EXCLUDED.looked_at_ms,
                 chapters = CASE WHEN EXCLUDED.complete IS NULL
                     THEN page_looks.chapters ELSE EXCLUDED.chapters END,
                 last_published_ms = CASE WHEN EXCLUDED.complete IS NULL
                     THEN page_looks.last_published_ms ELSE EXCLUDED.last_published_ms END,
                 complete = COALESCE(EXCLUDED.complete, page_looks.complete)",
        )
        .bind(source.site().key())
        .bind(source.site_id())
        .bind(to_millis(at))
        .bind(chapters)
        .bind(seen.and_then(|s| s.last_published).map(to_millis))
        .bind(seen.map(|s| s.complete))
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|e| match &e {
            // The foreign key: not a work's page.
            sqlx::Error::Database(db) if db.code().as_deref() == Some("23503") => {
                RepoError::Conflict(format!("{source} is no work's page"))
            }
            _ => backend(&e),
        })
    }
}
