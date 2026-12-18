//! [`WorkLinks`]: which pages are which work (`work_links`), and the one each work is
//! downloaded from (`work_sources`).

use async_trait::async_trait;
use fanfold_app::{error::RepoError, ports::WorkLinks};
use fanfold_domain::{
    Timestamp,
    source::{Source, SourceRecord},
    timestamp::to_millis,
    work::WorkId,
};
use sqlx::{PgConnection, Row};

use crate::{PgStore, backend, ts};

fn corrupt(what: &str) -> RepoError {
    RepoError::Backend(format!("corrupt work link: {what}"))
}

fn work_from(id: i64) -> Result<WorkId, RepoError> {
    WorkId::from_i64(id).ok_or_else(|| corrupt("work_id"))
}

fn source_from(site: &str, id: &str) -> Result<Source, RepoError> {
    Source::from_parts(site, id).ok_or_else(|| corrupt("site"))
}

/// The work `source` belongs to.
async fn owner(conn: &mut PgConnection, source: &Source) -> Result<Option<WorkId>, RepoError> {
    let id: Option<i64> =
        sqlx::query_scalar("SELECT work_id FROM work_links WHERE site = $1 AND site_id = $2")
            .bind(source.site().key())
            .bind(source.site_id())
            .fetch_optional(conn)
            .await
            .map_err(|e| backend(&e))?;
    id.map(work_from).transpose()
}

/// Link `source` to `work` unless it is already someone's; returns its owner afterwards.
async fn insert(
    conn: &mut PgConnection,
    source: &Source,
    work: WorkId,
    now: Timestamp,
) -> Result<WorkId, RepoError> {
    sqlx::query(
        "INSERT INTO work_links (site, site_id, work_id, added_at_ms) VALUES ($1, $2, $3, $4)
         ON CONFLICT (site, site_id) DO NOTHING",
    )
    .bind(source.site().key())
    .bind(source.site_id())
    .bind(work.to_i64())
    .bind(to_millis(now))
    .execute(&mut *conn)
    .await
    .map_err(|e| backend(&e))?;
    owner(conn, source)
        .await?
        .ok_or_else(|| corrupt("a link just written is missing"))
}

#[async_trait]
impl WorkLinks for PgStore {
    async fn work_for(&self, source: &Source) -> Result<Option<WorkId>, RepoError> {
        let mut conn = self.pool.acquire().await.map_err(|e| backend(&e))?;
        owner(&mut conn, source).await
    }

    async fn work_for_or_create(
        &self,
        source: &Source,
        now: Timestamp,
    ) -> Result<WorkId, RepoError> {
        let mut conn = self.pool.acquire().await.map_err(|e| backend(&e))?;
        if let Some(work) = owner(&mut conn, source).await? {
            return Ok(work);
        }
        let work = if let Some(work) = source.ao3().and_then(WorkId::numbered_after) {
            work
        } else {
            let id: i64 = sqlx::query_scalar("SELECT nextval('work_ids')")
                .fetch_one(&mut *conn)
                .await
                .map_err(|e| backend(&e))?;
            work_from(id)?
        };
        // A concurrent caller may have created it meanwhile: its work wins (an allocated id
        // is then simply never used).
        insert(&mut conn, source, work, now).await
    }

    async fn link(&self, work: WorkId, source: &Source, now: Timestamp) -> Result<(), RepoError> {
        let mut conn = self.pool.acquire().await.map_err(|e| backend(&e))?;
        let owner = insert(&mut conn, source, work, now).await?;
        if owner == work {
            Ok(())
        } else {
            Err(RepoError::Conflict(format!(
                "{source} belongs to work {owner}"
            )))
        }
    }

    async fn sources(&self, work: WorkId) -> Result<Vec<Source>, RepoError> {
        let rows = sqlx::query(
            "SELECT site, site_id FROM work_links WHERE work_id = $1
             ORDER BY added_at_ms, site, site_id",
        )
        .bind(work.to_i64())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| backend(&e))?;
        rows.iter()
            .map(|row| {
                let site: String = row.try_get("site").map_err(|e| backend(&e))?;
                let id: String = row.try_get("site_id").map_err(|e| backend(&e))?;
                source_from(&site, &id)
            })
            .collect()
    }

    async fn preferred(&self, work: WorkId) -> Result<Option<SourceRecord>, RepoError> {
        let row =
            sqlx::query("SELECT site, site_id, changed_at_ms FROM work_sources WHERE work_id = $1")
                .bind(work.to_i64())
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| backend(&e))?;
        row.map(|row| {
            let site: String = row.try_get("site").map_err(|e| backend(&e))?;
            let id: String = row.try_get("site_id").map_err(|e| backend(&e))?;
            Ok(SourceRecord {
                source: source_from(&site, &id)?,
                changed_at: ts(row.try_get("changed_at_ms").map_err(|e| backend(&e))?)?,
            })
        })
        .transpose()
    }

    async fn set_preferred(&self, work: WorkId, record: &SourceRecord) -> Result<(), RepoError> {
        sqlx::query(
            "INSERT INTO work_sources (work_id, site, site_id, changed_at_ms) VALUES ($1, $2, $3, $4)
             ON CONFLICT (work_id) DO UPDATE
             SET site = EXCLUDED.site, site_id = EXCLUDED.site_id, changed_at_ms = EXCLUDED.changed_at_ms",
        )
        .bind(work.to_i64())
        .bind(record.source.site().key())
        .bind(record.source.site_id())
        .bind(to_millis(record.changed_at))
        .execute(&self.pool)
        .await
        .map(|_| ())
        .map_err(|e| match &e {
            // The foreign key: not one of the work's own links.
            sqlx::Error::Database(db) if db.code().as_deref() == Some("23503") => {
                RepoError::Conflict(format!("{} is not a source of work {work}", record.source))
            }
            _ => backend(&e),
        })
    }
}
