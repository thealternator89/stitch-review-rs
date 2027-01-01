use std::collections::{HashMap, HashSet};
use std::ffi::{CStr, CString};
use std::path::{Path, PathBuf};
use std::ptr;
use std::sync::Mutex;

use anyhow::Context as _;
use chrono::{DateTime, TimeZone, Utc};
use libsqlite3_sys::{
    SQLITE_DONE, SQLITE_OK, SQLITE_OPEN_CREATE, SQLITE_OPEN_FULLMUTEX, SQLITE_OPEN_READWRITE,
    SQLITE_ROW, SQLITE_TRANSIENT, sqlite3, sqlite3_bind_double, sqlite3_bind_int64,
    sqlite3_bind_null, sqlite3_bind_text, sqlite3_changes, sqlite3_close, sqlite3_column_double,
    sqlite3_column_int64, sqlite3_column_text, sqlite3_column_type, sqlite3_errmsg, sqlite3_exec,
    sqlite3_finalize, sqlite3_last_insert_rowid, sqlite3_open_v2, sqlite3_prepare_v2, sqlite3_step,
    sqlite3_stmt, SQLITE_NULL,
};

use crate::domain::{
    CommentLocationOverride, CopilotUsage, DiffLineSide, ManualCommentKind, ManualDraftComment,
    PersistedPrReview, PhaseProgress, PrDiffFile, PrFileReviewState, PrFlag, PrHostType, PrKey,
    PrMetadata, PrWorkspaceState, ReviewComment, ReviewCommentType, UsageTelemetrySummary,
};
use crate::infrastructure::settings::default_data_local_dir;

const THIRTY_DAYS_MS: i64 = 30 * 24 * 60 * 60 * 1000;

pub fn default_database_path() -> PathBuf {
    default_data_local_dir().join("stitch-review.db")
}

struct SqliteConn(*mut sqlite3);

unsafe impl Send for SqliteConn {}

impl Drop for SqliteConn {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                sqlite3_close(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

struct PreparedStmt(*mut sqlite3_stmt);

impl Drop for PreparedStmt {
    fn drop(&mut self) {
        if !self.0.is_null() {
            unsafe {
                sqlite3_finalize(self.0);
            }
            self.0 = ptr::null_mut();
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrReviewSummary {
    pub key: PrKey,
    pub commit_sha: String,
    pub reviewed_at: DateTime<Utc>,
    pub viewed_at: Option<DateTime<Utc>>,
    pub finished_at: Option<DateTime<Utc>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrWorkspaceSummary {
    pub key: PrKey,
    pub manual_draft_count: usize,
    pub agent_context_count: usize,
    pub flag_count: usize,
    pub finished_file_count: usize,
    pub manual_finished_at: Option<DateTime<Utc>>,
    pub finished_commit_sha: Option<String>,
    pub metadata: Option<PrMetadata>,
}

pub struct Database {
    conn: Mutex<SqliteConn>,
}

impl Database {
    pub fn open(path: &Path) -> anyhow::Result<Self> {
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            std::fs::create_dir_all(parent).with_context(|| {
                format!("failed to create database directory {}", parent.display())
            })?;
        }
        let path_str = path.to_string_lossy();
        Self::open_uri_or_path(&path_str)
    }

    pub fn open_default() -> anyhow::Result<Self> {
        Self::open(&default_database_path())
    }

    #[allow(dead_code)]
    pub fn open_in_memory() -> anyhow::Result<Self> {
        Self::open_uri_or_path(":memory:")
    }

    fn open_uri_or_path(path_or_uri: &str) -> anyhow::Result<Self> {
        let c_path = CString::new(path_or_uri)
            .context("database path contains interior NUL byte")?;
        let mut raw_conn: *mut sqlite3 = ptr::null_mut();
        let flags = SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX;
        let rc = unsafe { sqlite3_open_v2(c_path.as_ptr(), &mut raw_conn, flags, ptr::null()) };
        if rc != SQLITE_OK {
            let msg = if raw_conn.is_null() {
                format!("sqlite3_open_v2 failed with code {rc}")
            } else {
                let err = unsafe { last_sqlite_error(raw_conn) };
                unsafe {
                    sqlite3_close(raw_conn);
                }
                err
            };
            anyhow::bail!("failed to open SQLite database '{path_or_uri}': {msg}");
        }

        let db = Self {
            conn: Mutex::new(SqliteConn(raw_conn)),
        };

        {
            let guard = db.conn.lock().expect("database mutex poisoned");
            exec_sql(guard.0, "PRAGMA busy_timeout = 5000;")?;
            exec_sql(guard.0, "PRAGMA journal_mode = WAL;")?;
            exec_sql(guard.0, "PRAGMA foreign_keys = ON;")?;
            init_schema(guard.0)?;
        }

        let _ = db.prune_expired_sessions(Utc::now().timestamp_millis());
        Ok(db)
    }

    #[allow(dead_code)]
    pub fn save_pr_review(&self, review: &PersistedPrReview) -> anyhow::Result<()> {
        let key = PrKey::new(
            review.key.host_type,
            &review.key.repository_name,
            &review.key.pr_id,
        );
        let host_str = encode_host_type(key.host_type);
        let metadata_json = serde_json::to_string(&review.metadata)?;
        let diff_files_json = serde_json::to_string(&review.diff_files)?;
        let phase_progress_json = serde_json::to_string(&review.phase_progress)?;
        let raw_comments_json = serde_json::to_string(&review.raw_comments)?;
        let critiqued_comments_json = serde_json::to_string(&review.critiqued_comments)?;
        let dismissed_ids_json = serde_json::to_string(&review.dismissed_ids)?;
        let usage_json = serde_json::to_string(&review.usage)?;
        let critic_ran = i64::from(review.critic_ran);
        let reviewed_at = review.reviewed_at.timestamp_millis();
        let viewed_at = review.viewed_at.map(|dt| dt.timestamp_millis());
        let finished_at = review.finished_at.map(|dt| dt.timestamp_millis());

        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "INSERT OR REPLACE INTO pr_reviews (
                host_type, repository_name, pr_id, pr_metadata_json, commit_sha,
                diff_files_json, phase_progress_json, raw_comments_json,
                critiqued_comments_json, dismissed_ids_json, usage_json,
                usage_session_id, critic_ran, reviewed_at, viewed_at, finished_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16)",
        )?;

        bind_text(guard.0, stmt.0, 1, host_str)?;
        bind_text(guard.0, stmt.0, 2, &key.repository_name)?;
        bind_text(guard.0, stmt.0, 3, &key.pr_id)?;
        bind_text(guard.0, stmt.0, 4, &metadata_json)?;
        bind_text(guard.0, stmt.0, 5, &review.commit_sha)?;
        bind_text(guard.0, stmt.0, 6, &diff_files_json)?;
        bind_text(guard.0, stmt.0, 7, &phase_progress_json)?;
        bind_text(guard.0, stmt.0, 8, &raw_comments_json)?;
        bind_text(guard.0, stmt.0, 9, &critiqued_comments_json)?;
        bind_text(guard.0, stmt.0, 10, &dismissed_ids_json)?;
        bind_text(guard.0, stmt.0, 11, &usage_json)?;
        bind_opt_i64(guard.0, stmt.0, 12, review.usage_session_id)?;
        bind_i64(guard.0, stmt.0, 13, critic_ran)?;
        bind_i64(guard.0, stmt.0, 14, reviewed_at)?;
        bind_opt_i64(guard.0, stmt.0, 15, viewed_at)?;
        bind_opt_i64(guard.0, stmt.0, 16, finished_at)?;

        step_done(guard.0, stmt.0)?;
        Ok(())
    }

    pub fn get_pr_review(&self, key: &PrKey) -> anyhow::Result<Option<PersistedPrReview>> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        get_pr_review_locked(guard.0, key)
    }

    pub fn list_pr_reviews(&self) -> anyhow::Result<Vec<PersistedPrReview>> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "SELECT host_type, repository_name, pr_id, pr_metadata_json, commit_sha,
                    diff_files_json, phase_progress_json, raw_comments_json,
                    critiqued_comments_json, dismissed_ids_json, usage_json,
                    usage_session_id, critic_ran, reviewed_at, viewed_at, finished_at
             FROM pr_reviews
             ORDER BY reviewed_at DESC",
        )?;

        let mut results = Vec::new();
        loop {
            let rc = unsafe { sqlite3_step(stmt.0) };
            match rc {
                SQLITE_ROW => results.push(read_pr_review_row(stmt.0)?),
                SQLITE_DONE => break,
                _ => anyhow::bail!("SQLite query failed: {}", unsafe {
                    last_sqlite_error(guard.0)
                }),
            }
        }
        Ok(results)
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn count_pr_reviews(&self) -> anyhow::Result<usize> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(guard.0, "SELECT COUNT(*) FROM pr_reviews")?;
        let rc = unsafe { sqlite3_step(stmt.0) };
        if rc != SQLITE_ROW {
            anyhow::bail!("SQLite count query failed: {}", unsafe {
                last_sqlite_error(guard.0)
            });
        }
        Ok(col_i64(stmt.0, 0).max(0) as usize)
    }

    pub fn mark_pr_review_viewed(
        &self,
        key: &PrKey,
        viewed_at: DateTime<Utc>,
    ) -> anyhow::Result<bool> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "UPDATE pr_reviews
             SET viewed_at = ?1
             WHERE host_type = ?2 AND repository_name = ?3 AND pr_id = ?4
               AND viewed_at IS NULL",
        )?;
        bind_i64(guard.0, stmt.0, 1, viewed_at.timestamp_millis())?;
        bind_text(guard.0, stmt.0, 2, encode_host_type(norm.host_type))?;
        bind_text(guard.0, stmt.0, 3, &norm.repository_name)?;
        bind_text(guard.0, stmt.0, 4, &norm.pr_id)?;
        step_done(guard.0, stmt.0)?;
        let changed = unsafe { sqlite3_changes(guard.0) };
        Ok(changed > 0)
    }

    #[allow(dead_code)]
    pub fn set_pr_review_finished(
        &self,
        key: &PrKey,
        finished: bool,
        now: DateTime<Utc>,
    ) -> anyhow::Result<PersistedPrReview> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let guard = self.conn.lock().expect("database mutex poisoned");
        exec_sql(guard.0, "BEGIN IMMEDIATE TRANSACTION;")?;
        let result = (|| {
            if finished {
                let stmt = prepare(
                    guard.0,
                    "UPDATE pr_reviews
                     SET finished_at = ?1, viewed_at = COALESCE(viewed_at, ?1)
                     WHERE host_type = ?2 AND repository_name = ?3 AND pr_id = ?4",
                )?;
                bind_i64(guard.0, stmt.0, 1, now.timestamp_millis())?;
                bind_text(guard.0, stmt.0, 2, encode_host_type(norm.host_type))?;
                bind_text(guard.0, stmt.0, 3, &norm.repository_name)?;
                bind_text(guard.0, stmt.0, 4, &norm.pr_id)?;
                step_done(guard.0, stmt.0)?;
            } else {
                let stmt = prepare(
                    guard.0,
                    "UPDATE pr_reviews
                     SET finished_at = NULL
                     WHERE host_type = ?1 AND repository_name = ?2 AND pr_id = ?3",
                )?;
                bind_text(guard.0, stmt.0, 1, encode_host_type(norm.host_type))?;
                bind_text(guard.0, stmt.0, 2, &norm.repository_name)?;
                bind_text(guard.0, stmt.0, 3, &norm.pr_id)?;
                step_done(guard.0, stmt.0)?;
            }

            get_pr_review_locked(guard.0, &norm)?
                .ok_or_else(|| anyhow::anyhow!("No persisted review found for PR #{}", norm.pr_id))
        })();

        match result {
            Ok(rev) => {
                exec_sql(guard.0, "COMMIT;")?;
                Ok(rev)
            }
            Err(err) => {
                let _ = exec_sql(guard.0, "ROLLBACK;");
                Err(err)
            }
        }
    }

    #[cfg_attr(not(test), allow(dead_code))]
    pub fn list_unviewed_pr_review_keys(&self) -> anyhow::Result<Vec<PrKey>> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "SELECT host_type, repository_name, pr_id
             FROM pr_reviews
             WHERE viewed_at IS NULL",
        )?;
        let mut keys = Vec::new();
        loop {
            let rc = unsafe { sqlite3_step(stmt.0) };
            match rc {
                SQLITE_ROW => {
                    let host = decode_host_type(&col_text(stmt.0, 0));
                    let repo = col_text(stmt.0, 1);
                    let pr_id = col_text(stmt.0, 2);
                    keys.push(PrKey::new(host, repo, pr_id));
                }
                SQLITE_DONE => break,
                _ => anyhow::bail!("SQLite query failed: {}", unsafe {
                    last_sqlite_error(guard.0)
                }),
            }
        }
        Ok(keys)
    }

    pub fn list_pr_review_summaries(&self) -> anyhow::Result<Vec<PrReviewSummary>> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "SELECT host_type, repository_name, pr_id, commit_sha, reviewed_at, viewed_at, finished_at
             FROM pr_reviews",
        )?;
        let mut summaries = Vec::new();
        loop {
            let rc = unsafe { sqlite3_step(stmt.0) };
            match rc {
                SQLITE_ROW => {
                    let host = decode_host_type(&col_text(stmt.0, 0));
                    let repo = col_text(stmt.0, 1);
                    let pr_id = col_text(stmt.0, 2);
                    let commit_sha = col_text(stmt.0, 3);
                    let reviewed_at_ms = col_i64(stmt.0, 4);
                    let reviewed_at = Utc
                        .timestamp_millis_opt(reviewed_at_ms)
                        .single()
                        .unwrap_or_else(Utc::now);
                    let viewed_at = col_opt_i64(stmt.0, 5)
                        .and_then(|ms| Utc.timestamp_millis_opt(ms).single());
                    let finished_at = col_opt_i64(stmt.0, 6)
                        .and_then(|ms| Utc.timestamp_millis_opt(ms).single());
                    summaries.push(PrReviewSummary {
                        key: PrKey::new(host, repo, pr_id),
                        commit_sha,
                        reviewed_at,
                        viewed_at,
                        finished_at,
                    });
                }
                SQLITE_DONE => break,
                _ => anyhow::bail!("SQLite query failed: {}", unsafe {
                    last_sqlite_error(guard.0)
                }),
            }
        }
        Ok(summaries)
    }

    #[allow(dead_code)]
    pub fn mark_comment_posted(
        &self,
        key: &PrKey,
        comment_id: &str,
        edited_text: Option<&str>,
        location_override: Option<&CommentLocationOverride>,
    ) -> anyhow::Result<PersistedPrReview> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        exec_sql(guard.0, "BEGIN IMMEDIATE TRANSACTION;")?;
        let result = (|| {
            let mut review = get_pr_review_locked(guard.0, key)?
                .ok_or_else(|| anyhow::anyhow!("No persisted review found for PR #{}", key.pr_id))?;

            let mut target_sig: Option<(String, Option<String>, Option<usize>)> = None;
            for c in review
                .critiqued_comments
                .iter_mut()
                .chain(review.raw_comments.iter_mut())
            {
                if c.id == comment_id {
                    target_sig = Some((c.comment.clone(), c.file.clone(), c.line));
                    apply_posted_mutation(c, edited_text, location_override);
                }
            }

            if let Some((orig_text, file, line)) = target_sig {
                for c in review
                    .critiqued_comments
                    .iter_mut()
                    .chain(review.raw_comments.iter_mut())
                {
                    if !c.posted && c.comment == orig_text && c.file == file && c.line == line {
                        apply_posted_mutation(c, edited_text, location_override);
                    }
                }
            }

            let raw_json = serde_json::to_string(&review.raw_comments)?;
            let critiqued_json = serde_json::to_string(&review.critiqued_comments)?;
            let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
            let stmt = prepare(
                guard.0,
                "UPDATE pr_reviews
                 SET raw_comments_json = ?1, critiqued_comments_json = ?2
                 WHERE host_type = ?3 AND repository_name = ?4 AND pr_id = ?5",
            )?;
            bind_text(guard.0, stmt.0, 1, &raw_json)?;
            bind_text(guard.0, stmt.0, 2, &critiqued_json)?;
            bind_text(guard.0, stmt.0, 3, encode_host_type(norm.host_type))?;
            bind_text(guard.0, stmt.0, 4, &norm.repository_name)?;
            bind_text(guard.0, stmt.0, 5, &norm.pr_id)?;
            step_done(guard.0, stmt.0)?;

            if let Some(session_id) = review.usage_session_id {
                let _ = increment_pushed_comment_count_locked(guard.0, session_id);
            }

            Ok(review)
        })();

        match result {
            Ok(rev) => {
                exec_sql(guard.0, "COMMIT;")?;
                Ok(rev)
            }
            Err(err) => {
                let _ = exec_sql(guard.0, "ROLLBACK;");
                Err(err)
            }
        }
    }

    pub fn set_comment_dismissed(
        &self,
        key: &PrKey,
        comment_id: &str,
        dismissed: bool,
    ) -> anyhow::Result<PersistedPrReview> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        let mut review = get_pr_review_locked(guard.0, key)?
            .ok_or_else(|| anyhow::anyhow!("No persisted review found for PR #{}", key.pr_id))?;

        if dismissed {
            review.dismissed_ids.insert(comment_id.to_string());
        } else {
            review.dismissed_ids.remove(comment_id);
        }

        let dismissed_json = serde_json::to_string(&review.dismissed_ids)?;
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let stmt = prepare(
            guard.0,
            "UPDATE pr_reviews
             SET dismissed_ids_json = ?1
             WHERE host_type = ?2 AND repository_name = ?3 AND pr_id = ?4",
        )?;
        bind_text(guard.0, stmt.0, 1, &dismissed_json)?;
        bind_text(guard.0, stmt.0, 2, encode_host_type(norm.host_type))?;
        bind_text(guard.0, stmt.0, 3, &norm.repository_name)?;
        bind_text(guard.0, stmt.0, 4, &norm.pr_id)?;
        step_done(guard.0, stmt.0)?;

        Ok(review)
    }

    #[allow(dead_code)]
    pub fn log_review_usage(
        &self,
        pr_id: &str,
        comment_count: usize,
        usage: &CopilotUsage,
        timestamp_ms: i64,
    ) -> anyhow::Result<i64> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        exec_sql(guard.0, "BEGIN IMMEDIATE TRANSACTION;")?;
        let res = (|| {
            let context_ref = format!("PR - {pr_id}");
            let ai_output = format!("{comment_count} comment(s)");
            let sess_stmt = prepare(
                guard.0,
                "INSERT INTO usage_sessions (tool_name, context_reference, timestamp, ai_output, pushed)
                 VALUES (?1, ?2, ?3, ?4, NULL)",
            )?;
            bind_text(guard.0, sess_stmt.0, 1, "PR Reviewer")?;
            bind_text(guard.0, sess_stmt.0, 2, &context_ref)?;
            bind_i64(guard.0, sess_stmt.0, 3, timestamp_ms)?;
            bind_text(guard.0, sess_stmt.0, 4, &ai_output)?;
            step_done(guard.0, sess_stmt.0)?;

            let session_id = unsafe { sqlite3_last_insert_rowid(guard.0) };

            if let Some(ref phases) = usage.phases
                && !phases.is_empty()
            {
                for phase in phases {
                    let row_stmt = prepare(
                        guard.0,
                        "INSERT INTO llm_usages (
                            session_id, label, model, input_tokens, output_tokens,
                            cache_read_tokens, cost, multiplier
                         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                    )?;
                    bind_i64(guard.0, row_stmt.0, 1, session_id)?;
                    bind_text(guard.0, row_stmt.0, 2, &phase.phase_title)?;
                    bind_text(guard.0, row_stmt.0, 3, &phase.model)?;
                    bind_i64(guard.0, row_stmt.0, 4, phase.input_tokens as i64)?;
                    bind_i64(guard.0, row_stmt.0, 5, phase.output_tokens as i64)?;
                    bind_i64(guard.0, row_stmt.0, 6, phase.cache_read_tokens as i64)?;
                    bind_f64(guard.0, row_stmt.0, 7, phase.cost)?;
                    bind_opt_f64(guard.0, row_stmt.0, 8, Some(phase.multiplier))?;
                    step_done(guard.0, row_stmt.0)?;
                }
            } else {
                let model = usage.model.as_deref().unwrap_or("auto");
                let row_stmt = prepare(
                    guard.0,
                    "INSERT INTO llm_usages (
                        session_id, label, model, input_tokens, output_tokens,
                        cache_read_tokens, cost, multiplier
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                )?;
                bind_i64(guard.0, row_stmt.0, 1, session_id)?;
                bind_text(guard.0, row_stmt.0, 2, "PR Review")?;
                bind_text(guard.0, row_stmt.0, 3, model)?;
                bind_i64(guard.0, row_stmt.0, 4, usage.input_tokens as i64)?;
                bind_i64(guard.0, row_stmt.0, 5, usage.output_tokens as i64)?;
                bind_i64(guard.0, row_stmt.0, 6, usage.cache_read_tokens as i64)?;
                bind_f64(guard.0, row_stmt.0, 7, usage.cost)?;
                bind_opt_f64(guard.0, row_stmt.0, 8, usage.multiplier)?;
                step_done(guard.0, row_stmt.0)?;
            }

            Ok(session_id)
        })();

        match res {
            Ok(id) => {
                exec_sql(guard.0, "COMMIT;")?;
                Ok(id)
            }
            Err(err) => {
                let _ = exec_sql(guard.0, "ROLLBACK;");
                Err(err)
            }
        }
    }

    #[allow(dead_code)]
    pub fn increment_pushed_comment_count(&self, session_id: i64) -> anyhow::Result<usize> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        increment_pushed_comment_count_locked(guard.0, session_id)
    }

    pub fn prune_expired_sessions(&self, now_ms: i64) -> anyhow::Result<usize> {
        let cutoff = now_ms - THIRTY_DAYS_MS;
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(guard.0, "DELETE FROM usage_sessions WHERE timestamp < ?1")?;
        bind_i64(guard.0, stmt.0, 1, cutoff)?;
        step_done(guard.0, stmt.0)?;
        let deleted = unsafe { sqlite3_changes(guard.0) };
        Ok(deleted.max(0) as usize)
    }

    pub fn set_pr_hidden(&self, key: &PrKey, hidden: bool) -> anyhow::Result<bool> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let guard = self.conn.lock().expect("database mutex poisoned");
        if hidden {
            let stmt = prepare(
                guard.0,
                "INSERT OR IGNORE INTO hidden_prs (host_type, repository_name, pr_id, hidden_at)
                 VALUES (?1, ?2, ?3, ?4)",
            )?;
            bind_text(guard.0, stmt.0, 1, encode_host_type(norm.host_type))?;
            bind_text(guard.0, stmt.0, 2, &norm.repository_name)?;
            bind_text(guard.0, stmt.0, 3, &norm.pr_id)?;
            bind_i64(guard.0, stmt.0, 4, Utc::now().timestamp_millis())?;
            step_done(guard.0, stmt.0)?;
        } else {
            let stmt = prepare(
                guard.0,
                "DELETE FROM hidden_prs
                 WHERE host_type = ?1 AND repository_name = ?2 AND pr_id = ?3",
            )?;
            bind_text(guard.0, stmt.0, 1, encode_host_type(norm.host_type))?;
            bind_text(guard.0, stmt.0, 2, &norm.repository_name)?;
            bind_text(guard.0, stmt.0, 3, &norm.pr_id)?;
            step_done(guard.0, stmt.0)?;
        }
        let changed = unsafe { sqlite3_changes(guard.0) };
        Ok(changed > 0)
    }

    pub fn list_hidden_pr_keys(&self) -> anyhow::Result<HashSet<PrKey>> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "SELECT host_type, repository_name, pr_id FROM hidden_prs",
        )?;
        let mut keys = HashSet::new();
        loop {
            let rc = unsafe { sqlite3_step(stmt.0) };
            match rc {
                SQLITE_ROW => {
                    let host = decode_host_type(&col_text(stmt.0, 0));
                    let repo = col_text(stmt.0, 1);
                    let pr_id = col_text(stmt.0, 2);
                    keys.insert(PrKey::new(host, repo, pr_id));
                }
                SQLITE_DONE => break,
                _ => anyhow::bail!("SQLite query failed: {}", unsafe {
                    last_sqlite_error(guard.0)
                }),
            }
        }
        Ok(keys)
    }

    pub fn get_pr_workspace(&self, key: &PrKey) -> anyhow::Result<PrWorkspaceState> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        get_pr_workspace_locked(guard.0, key)
    }

    pub fn list_pr_workspace_summaries(&self) -> anyhow::Result<HashMap<PrKey, PrWorkspaceSummary>> {
        let guard = self.conn.lock().expect("database mutex poisoned");
        let mut map: HashMap<PrKey, PrWorkspaceSummary> = HashMap::new();

        {
            let stmt = prepare(
                guard.0,
                "SELECT host_type, repository_name, pr_id, pr_metadata_json,
                        manual_finished_at, finished_commit_sha
                 FROM pr_workspaces",
            )?;
            loop {
                let rc = unsafe { sqlite3_step(stmt.0) };
                match rc {
                    SQLITE_ROW => {
                        let key = PrKey::new(
                            decode_host_type(&col_text(stmt.0, 0)),
                            col_text(stmt.0, 1),
                            col_text(stmt.0, 2),
                        );
                        let metadata = col_opt_text(stmt.0, 3)
                            .and_then(|s| serde_json::from_str::<PrMetadata>(&s).ok());
                        let manual_finished_at = col_opt_i64(stmt.0, 4)
                            .and_then(|ms| Utc.timestamp_millis_opt(ms).single());
                        let finished_commit_sha = col_opt_text(stmt.0, 5);
                        map.insert(
                            key.clone(),
                            PrWorkspaceSummary {
                                key,
                                manual_draft_count: 0,
                                agent_context_count: 0,
                                flag_count: 0,
                                finished_file_count: 0,
                                manual_finished_at,
                                finished_commit_sha,
                                metadata,
                            },
                        );
                    }
                    SQLITE_DONE => break,
                    _ => anyhow::bail!("SQLite query failed: {}", unsafe {
                        last_sqlite_error(guard.0)
                    }),
                }
            }
        }

        {
            let stmt = prepare(
                guard.0,
                "SELECT host_type, repository_name, pr_id, COUNT(*)
                 FROM pr_manual_drafts
                 WHERE posted = 0 AND comment_kind = 'pr_comment'
                 GROUP BY host_type, repository_name, pr_id",
            )?;
            loop {
                let rc = unsafe { sqlite3_step(stmt.0) };
                match rc {
                    SQLITE_ROW => {
                        let key = PrKey::new(
                            decode_host_type(&col_text(stmt.0, 0)),
                            col_text(stmt.0, 1),
                            col_text(stmt.0, 2),
                        );
                        let count = col_i64(stmt.0, 3).max(0) as usize;
                        map.entry(key.clone())
                            .or_insert_with(|| PrWorkspaceSummary {
                                key,
                                manual_draft_count: 0,
                                agent_context_count: 0,
                                flag_count: 0,
                                finished_file_count: 0,
                                manual_finished_at: None,
                                finished_commit_sha: None,
                                metadata: None,
                            })
                            .manual_draft_count = count;
                    }
                    SQLITE_DONE => break,
                    _ => anyhow::bail!("SQLite query failed: {}", unsafe {
                        last_sqlite_error(guard.0)
                    }),
                }
            }
        }

        {
            let stmt = prepare(
                guard.0,
                "SELECT host_type, repository_name, pr_id, COUNT(*)
                 FROM pr_manual_drafts
                 WHERE comment_kind = 'agent_context'
                 GROUP BY host_type, repository_name, pr_id",
            )?;
            loop {
                let rc = unsafe { sqlite3_step(stmt.0) };
                match rc {
                    SQLITE_ROW => {
                        let key = PrKey::new(
                            decode_host_type(&col_text(stmt.0, 0)),
                            col_text(stmt.0, 1),
                            col_text(stmt.0, 2),
                        );
                        let count = col_i64(stmt.0, 3).max(0) as usize;
                        map.entry(key.clone())
                            .or_insert_with(|| PrWorkspaceSummary {
                                key,
                                manual_draft_count: 0,
                                agent_context_count: 0,
                                flag_count: 0,
                                finished_file_count: 0,
                                manual_finished_at: None,
                                finished_commit_sha: None,
                                metadata: None,
                            })
                            .agent_context_count = count;
                    }
                    SQLITE_DONE => break,
                    _ => anyhow::bail!("SQLite query failed: {}", unsafe {
                        last_sqlite_error(guard.0)
                    }),
                }
            }
        }

        {
            let stmt = prepare(
                guard.0,
                "SELECT host_type, repository_name, pr_id, COUNT(*)
                 FROM pr_flags
                 GROUP BY host_type, repository_name, pr_id",
            )?;
            loop {
                let rc = unsafe { sqlite3_step(stmt.0) };
                match rc {
                    SQLITE_ROW => {
                        let key = PrKey::new(
                            decode_host_type(&col_text(stmt.0, 0)),
                            col_text(stmt.0, 1),
                            col_text(stmt.0, 2),
                        );
                        let count = col_i64(stmt.0, 3).max(0) as usize;
                        map.entry(key.clone())
                            .or_insert_with(|| PrWorkspaceSummary {
                                key,
                                manual_draft_count: 0,
                                agent_context_count: 0,
                                flag_count: 0,
                                finished_file_count: 0,
                                manual_finished_at: None,
                                finished_commit_sha: None,
                                metadata: None,
                            })
                            .flag_count = count;
                    }
                    SQLITE_DONE => break,
                    _ => anyhow::bail!("SQLite query failed: {}", unsafe {
                        last_sqlite_error(guard.0)
                    }),
                }
            }
        }

        {
            let stmt = prepare(
                guard.0,
                "SELECT host_type, repository_name, pr_id, COUNT(*)
                 FROM pr_file_reviews
                 GROUP BY host_type, repository_name, pr_id",
            )?;
            loop {
                let rc = unsafe { sqlite3_step(stmt.0) };
                match rc {
                    SQLITE_ROW => {
                        let key = PrKey::new(
                            decode_host_type(&col_text(stmt.0, 0)),
                            col_text(stmt.0, 1),
                            col_text(stmt.0, 2),
                        );
                        let count = col_i64(stmt.0, 3).max(0) as usize;
                        map.entry(key.clone())
                            .or_insert_with(|| PrWorkspaceSummary {
                                key,
                                manual_draft_count: 0,
                                agent_context_count: 0,
                                flag_count: 0,
                                finished_file_count: 0,
                                manual_finished_at: None,
                                finished_commit_sha: None,
                                metadata: None,
                            })
                            .finished_file_count = count;
                    }
                    SQLITE_DONE => break,
                    _ => anyhow::bail!("SQLite query failed: {}", unsafe {
                        last_sqlite_error(guard.0)
                    }),
                }
            }
        }

        Ok(map)
    }

    pub fn upsert_pr_workspace_metadata(
        &self,
        key: &PrKey,
        metadata: &PrMetadata,
    ) -> anyhow::Result<()> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let metadata_json = serde_json::to_string(metadata)?;
        let now_ms = Utc::now().timestamp_millis();
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "INSERT INTO pr_workspaces (
                host_type, repository_name, pr_id, pr_metadata_json, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5)
             ON CONFLICT(host_type, repository_name, pr_id) DO UPDATE SET
                pr_metadata_json = excluded.pr_metadata_json,
                updated_at = excluded.updated_at",
        )?;
        bind_text(guard.0, stmt.0, 1, encode_host_type(norm.host_type))?;
        bind_text(guard.0, stmt.0, 2, &norm.repository_name)?;
        bind_text(guard.0, stmt.0, 3, &norm.pr_id)?;
        bind_text(guard.0, stmt.0, 4, &metadata_json)?;
        bind_i64(guard.0, stmt.0, 5, now_ms)?;
        step_done(guard.0, stmt.0)?;
        Ok(())
    }

    pub fn clear_pr_manual_finished(&self, key: &PrKey) -> anyhow::Result<()> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let now_ms = Utc::now().timestamp_millis();
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "UPDATE pr_workspaces
             SET manual_finished_at = NULL,
                 finished_commit_sha = NULL,
                 updated_at = ?1
             WHERE host_type = ?2 AND repository_name = ?3 AND pr_id = ?4",
        )?;
        bind_i64(guard.0, stmt.0, 1, now_ms)?;
        bind_text(guard.0, stmt.0, 2, encode_host_type(norm.host_type))?;
        bind_text(guard.0, stmt.0, 3, &norm.repository_name)?;
        bind_text(guard.0, stmt.0, 4, &norm.pr_id)?;
        step_done(guard.0, stmt.0)?;
        Ok(())
    }

    pub fn set_pr_finished(
        &self,
        key: &PrKey,
        metadata: Option<&PrMetadata>,
        commit_sha: Option<&str>,
        finished: bool,
        now: DateTime<Utc>,
    ) -> anyhow::Result<Option<PersistedPrReview>> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let now_ms = now.timestamp_millis();
        let finished_ms = finished.then_some(now_ms);
        let metadata_json = match metadata {
            Some(m) => Some(serde_json::to_string(m)?),
            None => None,
        };
        let clean_sha = commit_sha
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .filter(|_| finished);

        let guard = self.conn.lock().expect("database mutex poisoned");
        exec_sql(guard.0, "BEGIN IMMEDIATE TRANSACTION;")?;
        let res = (|| {
            // Update pr_reviews if present
            if finished {
                let stmt = prepare(
                    guard.0,
                    "UPDATE pr_reviews
                     SET finished_at = ?1,
                         viewed_at = COALESCE(viewed_at, ?1)
                     WHERE host_type = ?2 AND repository_name = ?3 AND pr_id = ?4",
                )?;
                bind_i64(guard.0, stmt.0, 1, now_ms)?;
                bind_text(guard.0, stmt.0, 2, encode_host_type(norm.host_type))?;
                bind_text(guard.0, stmt.0, 3, &norm.repository_name)?;
                bind_text(guard.0, stmt.0, 4, &norm.pr_id)?;
                step_done(guard.0, stmt.0)?;
            } else {
                let stmt = prepare(
                    guard.0,
                    "UPDATE pr_reviews
                     SET finished_at = NULL
                     WHERE host_type = ?1 AND repository_name = ?2 AND pr_id = ?3",
                )?;
                bind_text(guard.0, stmt.0, 1, encode_host_type(norm.host_type))?;
                bind_text(guard.0, stmt.0, 2, &norm.repository_name)?;
                bind_text(guard.0, stmt.0, 3, &norm.pr_id)?;
                step_done(guard.0, stmt.0)?;
            }

            // Upsert pr_workspaces manual finish state so unreviewed PRs behave identically
            let stmt = prepare(
                guard.0,
                "INSERT INTO pr_workspaces (
                    host_type, repository_name, pr_id, pr_metadata_json,
                    manual_finished_at, finished_commit_sha, updated_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(host_type, repository_name, pr_id) DO UPDATE SET
                    pr_metadata_json = COALESCE(excluded.pr_metadata_json, pr_workspaces.pr_metadata_json),
                    manual_finished_at = excluded.manual_finished_at,
                    finished_commit_sha = excluded.finished_commit_sha,
                    updated_at = excluded.updated_at",
            )?;
            bind_text(guard.0, stmt.0, 1, encode_host_type(norm.host_type))?;
            bind_text(guard.0, stmt.0, 2, &norm.repository_name)?;
            bind_text(guard.0, stmt.0, 3, &norm.pr_id)?;
            bind_opt_text(guard.0, stmt.0, 4, metadata_json.as_deref())?;
            bind_opt_i64(guard.0, stmt.0, 5, finished_ms)?;
            bind_opt_text(guard.0, stmt.0, 6, clean_sha)?;
            bind_i64(guard.0, stmt.0, 7, now_ms)?;
            step_done(guard.0, stmt.0)?;

            get_pr_review_locked(guard.0, &norm)
        })();

        match res {
            Ok(review) => {
                exec_sql(guard.0, "COMMIT;")?;
                Ok(review)
            }
            Err(err) => {
                let _ = exec_sql(guard.0, "ROLLBACK;");
                Err(err)
            }
        }
    }

    pub fn save_manual_draft(
        &self,
        key: &PrKey,
        draft: &ManualDraftComment,
    ) -> anyhow::Result<PrWorkspaceState> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let posted = if draft.is_agent_context() {
            0
        } else {
            i64::from(draft.posted)
        };
        let target_phase_id = normalize_target_phase_id(draft.target_phase_id.as_deref());
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "INSERT INTO pr_manual_drafts (
                id, host_type, repository_name, pr_id, comment_type, file_path,
                side, start_line, end_line, body, posted, comment_kind,
                target_phase_id, created_at, updated_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15)
             ON CONFLICT(id) DO UPDATE SET
                comment_type = excluded.comment_type,
                file_path = excluded.file_path,
                side = excluded.side,
                start_line = excluded.start_line,
                end_line = excluded.end_line,
                body = excluded.body,
                posted = excluded.posted,
                comment_kind = excluded.comment_kind,
                target_phase_id = excluded.target_phase_id,
                updated_at = excluded.updated_at",
        )?;
        bind_text(guard.0, stmt.0, 1, &draft.id)?;
        bind_text(guard.0, stmt.0, 2, encode_host_type(norm.host_type))?;
        bind_text(guard.0, stmt.0, 3, &norm.repository_name)?;
        bind_text(guard.0, stmt.0, 4, &norm.pr_id)?;
        bind_text(guard.0, stmt.0, 5, encode_comment_type(draft.comment_type))?;
        bind_opt_text(guard.0, stmt.0, 6, draft.file.as_deref())?;
        bind_text(guard.0, stmt.0, 7, encode_diff_side(draft.side))?;
        bind_opt_i64(guard.0, stmt.0, 8, draft.start_line.map(|n| n as i64))?;
        bind_opt_i64(guard.0, stmt.0, 9, draft.end_line.map(|n| n as i64))?;
        bind_text(guard.0, stmt.0, 10, &draft.body)?;
        bind_i64(guard.0, stmt.0, 11, posted)?;
        bind_text(guard.0, stmt.0, 12, encode_manual_comment_kind(draft.kind))?;
        bind_opt_text(guard.0, stmt.0, 13, target_phase_id.as_deref())?;
        bind_i64(guard.0, stmt.0, 14, draft.created_at.timestamp_millis())?;
        bind_i64(guard.0, stmt.0, 15, draft.updated_at.timestamp_millis())?;
        step_done(guard.0, stmt.0)?;
        get_pr_workspace_locked(guard.0, &norm)
    }

    #[allow(dead_code)]
    pub fn mark_manual_draft_posted(
        &self,
        key: &PrKey,
        draft_id: &str,
    ) -> anyhow::Result<PrWorkspaceState> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let now_ms = Utc::now().timestamp_millis();
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "UPDATE pr_manual_drafts
             SET posted = 1, updated_at = ?1
             WHERE id = ?2 AND host_type = ?3 AND repository_name = ?4 AND pr_id = ?5",
        )?;
        bind_i64(guard.0, stmt.0, 1, now_ms)?;
        bind_text(guard.0, stmt.0, 2, draft_id)?;
        bind_text(guard.0, stmt.0, 3, encode_host_type(norm.host_type))?;
        bind_text(guard.0, stmt.0, 4, &norm.repository_name)?;
        bind_text(guard.0, stmt.0, 5, &norm.pr_id)?;
        step_done(guard.0, stmt.0)?;
        get_pr_workspace_locked(guard.0, &norm)
    }

    pub fn delete_manual_draft(
        &self,
        key: &PrKey,
        draft_id: &str,
    ) -> anyhow::Result<PrWorkspaceState> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "DELETE FROM pr_manual_drafts
             WHERE id = ?1 AND host_type = ?2 AND repository_name = ?3 AND pr_id = ?4",
        )?;
        bind_text(guard.0, stmt.0, 1, draft_id)?;
        bind_text(guard.0, stmt.0, 2, encode_host_type(norm.host_type))?;
        bind_text(guard.0, stmt.0, 3, &norm.repository_name)?;
        bind_text(guard.0, stmt.0, 4, &norm.pr_id)?;
        step_done(guard.0, stmt.0)?;
        get_pr_workspace_locked(guard.0, &norm)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn toggle_pr_flag(
        &self,
        key: &PrKey,
        file_path: &str,
        side: Option<DiffLineSide>,
        line: Option<usize>,
        commit_sha: Option<&str>,
        target_phase_id: Option<&str>,
        now: DateTime<Utc>,
    ) -> anyhow::Result<PrWorkspaceState> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let norm_file = file_path.trim().replace('\\', "/");
        let side_str = side.map(encode_diff_side);
        let line_i64 = line.map(|n| n as i64);
        let norm_phase = normalize_target_phase_id(target_phase_id);
        let guard = self.conn.lock().expect("database mutex poisoned");
        exec_sql(guard.0, "BEGIN IMMEDIATE TRANSACTION;")?;
        let res = (|| {
            let del = prepare(
                guard.0,
                "DELETE FROM pr_flags
                 WHERE host_type = ?1 AND repository_name = ?2 AND pr_id = ?3
                   AND file_path = ?4
                   AND side IS ?5
                   AND line IS ?6",
            )?;
            bind_text(guard.0, del.0, 1, encode_host_type(norm.host_type))?;
            bind_text(guard.0, del.0, 2, &norm.repository_name)?;
            bind_text(guard.0, del.0, 3, &norm.pr_id)?;
            bind_text(guard.0, del.0, 4, &norm_file)?;
            bind_opt_text(guard.0, del.0, 5, side_str)?;
            bind_opt_i64(guard.0, del.0, 6, line_i64)?;
            step_done(guard.0, del.0)?;
            let deleted = unsafe { sqlite3_changes(guard.0) };

            if deleted == 0 {
                let id = format!(
                    "flag-{}-{}-{}-{}",
                    norm.pr_id,
                    now.timestamp_nanos_opt().unwrap_or_else(|| now.timestamp_millis()),
                    side_str.unwrap_or("file"),
                    line.unwrap_or(0)
                );
                let ins = prepare(
                    guard.0,
                    "INSERT INTO pr_flags (
                        id, host_type, repository_name, pr_id, file_path,
                        side, line, commit_sha, target_phase_id, created_at
                     ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                )?;
                bind_text(guard.0, ins.0, 1, &id)?;
                bind_text(guard.0, ins.0, 2, encode_host_type(norm.host_type))?;
                bind_text(guard.0, ins.0, 3, &norm.repository_name)?;
                bind_text(guard.0, ins.0, 4, &norm.pr_id)?;
                bind_text(guard.0, ins.0, 5, &norm_file)?;
                bind_opt_text(guard.0, ins.0, 6, side_str)?;
                bind_opt_i64(guard.0, ins.0, 7, line_i64)?;
                bind_opt_text(guard.0, ins.0, 8, commit_sha.map(str::trim).filter(|s| !s.is_empty()))?;
                bind_opt_text(guard.0, ins.0, 9, norm_phase.as_deref())?;
                bind_i64(guard.0, ins.0, 10, now.timestamp_millis())?;
                step_done(guard.0, ins.0)?;
            }
            get_pr_workspace_locked(guard.0, &norm)
        })();

        match res {
            Ok(ws) => {
                exec_sql(guard.0, "COMMIT;")?;
                Ok(ws)
            }
            Err(err) => {
                let _ = exec_sql(guard.0, "ROLLBACK;");
                Err(err)
            }
        }
    }

    pub fn set_pr_flag_phase(
        &self,
        key: &PrKey,
        flag_id: &str,
        target_phase_id: Option<&str>,
    ) -> anyhow::Result<PrWorkspaceState> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let norm_phase = normalize_target_phase_id(target_phase_id);
        let guard = self.conn.lock().expect("database mutex poisoned");
        let stmt = prepare(
            guard.0,
            "UPDATE pr_flags
             SET target_phase_id = ?1
             WHERE id = ?2 AND host_type = ?3 AND repository_name = ?4 AND pr_id = ?5",
        )?;
        bind_opt_text(guard.0, stmt.0, 1, norm_phase.as_deref())?;
        bind_text(guard.0, stmt.0, 2, flag_id)?;
        bind_text(guard.0, stmt.0, 3, encode_host_type(norm.host_type))?;
        bind_text(guard.0, stmt.0, 4, &norm.repository_name)?;
        bind_text(guard.0, stmt.0, 5, &norm.pr_id)?;
        step_done(guard.0, stmt.0)?;
        get_pr_workspace_locked(guard.0, &norm)
    }

    pub fn clear_pr_agent_inputs(
        &self,
        key: &PrKey,
        flag_ids: &[String],
        context_draft_ids: &[String],
    ) -> anyhow::Result<bool> {
        if flag_ids.is_empty() && context_draft_ids.is_empty() {
            return Ok(false);
        }
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let guard = self.conn.lock().expect("database mutex poisoned");
        exec_sql(guard.0, "BEGIN IMMEDIATE TRANSACTION;")?;
        let res = (|| {
            let mut total_deleted: i64 = 0;
            for fid in flag_ids {
                let stmt = prepare(
                    guard.0,
                    "DELETE FROM pr_flags
                     WHERE id = ?1 AND host_type = ?2 AND repository_name = ?3 AND pr_id = ?4",
                )?;
                bind_text(guard.0, stmt.0, 1, fid)?;
                bind_text(guard.0, stmt.0, 2, encode_host_type(norm.host_type))?;
                bind_text(guard.0, stmt.0, 3, &norm.repository_name)?;
                bind_text(guard.0, stmt.0, 4, &norm.pr_id)?;
                step_done(guard.0, stmt.0)?;
                total_deleted += i64::from(unsafe { sqlite3_changes(guard.0) });
            }
            for cid in context_draft_ids {
                let stmt = prepare(
                    guard.0,
                    "DELETE FROM pr_manual_drafts
                     WHERE id = ?1 AND host_type = ?2 AND repository_name = ?3 AND pr_id = ?4
                       AND comment_kind = 'agent_context'",
                )?;
                bind_text(guard.0, stmt.0, 1, cid)?;
                bind_text(guard.0, stmt.0, 2, encode_host_type(norm.host_type))?;
                bind_text(guard.0, stmt.0, 3, &norm.repository_name)?;
                bind_text(guard.0, stmt.0, 4, &norm.pr_id)?;
                step_done(guard.0, stmt.0)?;
                total_deleted += i64::from(unsafe { sqlite3_changes(guard.0) });
            }
            Ok::<bool, anyhow::Error>(total_deleted > 0)
        })();

        match res {
            Ok(changed) => {
                exec_sql(guard.0, "COMMIT;")?;
                Ok(changed)
            }
            Err(err) => {
                let _ = exec_sql(guard.0, "ROLLBACK;");
                Err(err)
            }
        }
    }

    pub fn set_file_finished(
        &self,
        key: &PrKey,
        file_path: &str,
        fingerprint: Option<&str>,
        commit_sha: Option<&str>,
        finished: bool,
        now: DateTime<Utc>,
    ) -> anyhow::Result<PrWorkspaceState> {
        let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
        let norm_file = file_path.trim().replace('\\', "/");
        let guard = self.conn.lock().expect("database mutex poisoned");
        if finished {
            let stmt = prepare(
                guard.0,
                "INSERT INTO pr_file_reviews (
                    host_type, repository_name, pr_id, file_path,
                    finished_at, file_fingerprint, commit_sha
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
                 ON CONFLICT(host_type, repository_name, pr_id, file_path) DO UPDATE SET
                    finished_at = excluded.finished_at,
                    file_fingerprint = excluded.file_fingerprint,
                    commit_sha = excluded.commit_sha",
            )?;
            bind_text(guard.0, stmt.0, 1, encode_host_type(norm.host_type))?;
            bind_text(guard.0, stmt.0, 2, &norm.repository_name)?;
            bind_text(guard.0, stmt.0, 3, &norm.pr_id)?;
            bind_text(guard.0, stmt.0, 4, &norm_file)?;
            bind_i64(guard.0, stmt.0, 5, now.timestamp_millis())?;
            bind_opt_text(guard.0, stmt.0, 6, fingerprint.map(str::trim).filter(|s| !s.is_empty()))?;
            bind_opt_text(guard.0, stmt.0, 7, commit_sha.map(str::trim).filter(|s| !s.is_empty()))?;
            step_done(guard.0, stmt.0)?;
        } else {
            let stmt = prepare(
                guard.0,
                "DELETE FROM pr_file_reviews
                 WHERE host_type = ?1 AND repository_name = ?2 AND pr_id = ?3
                   AND file_path = ?4",
            )?;
            bind_text(guard.0, stmt.0, 1, encode_host_type(norm.host_type))?;
            bind_text(guard.0, stmt.0, 2, &norm.repository_name)?;
            bind_text(guard.0, stmt.0, 3, &norm.pr_id)?;
            bind_text(guard.0, stmt.0, 4, &norm_file)?;
            step_done(guard.0, stmt.0)?;
        }
        get_pr_workspace_locked(guard.0, &norm)
    }

    pub fn get_usage_summary(&self) -> anyhow::Result<UsageTelemetrySummary> {
        let guard = self.conn.lock().expect("database mutex poisoned");

        let reviewed_pr_count = {
            let stmt = prepare(guard.0, "SELECT COUNT(*) FROM pr_reviews")?;
            let rc = unsafe { sqlite3_step(stmt.0) };
            if rc != SQLITE_ROW {
                anyhow::bail!("SQLite pr_reviews count failed: {}", unsafe {
                    last_sqlite_error(guard.0)
                });
            }
            col_i64(stmt.0, 0).max(0) as usize
        };

        let session_count = {
            let stmt = prepare(guard.0, "SELECT COUNT(*) FROM usage_sessions")?;
            let rc = unsafe { sqlite3_step(stmt.0) };
            if rc != SQLITE_ROW {
                anyhow::bail!("SQLite usage_sessions count failed: {}", unsafe {
                    last_sqlite_error(guard.0)
                });
            }
            col_i64(stmt.0, 0).max(0) as usize
        };

        let (total_input_tokens, total_output_tokens, total_cache_read_tokens, total_cost) = {
            let stmt = prepare(
                guard.0,
                "SELECT COALESCE(SUM(input_tokens), 0),
                        COALESCE(SUM(output_tokens), 0),
                        COALESCE(SUM(cache_read_tokens), 0),
                        COALESCE(SUM(cost), 0.0)
                 FROM llm_usages",
            )?;
            let rc = unsafe { sqlite3_step(stmt.0) };
            if rc != SQLITE_ROW {
                anyhow::bail!("SQLite llm_usages sum failed: {}", unsafe {
                    last_sqlite_error(guard.0)
                });
            }
            (
                col_i64(stmt.0, 0).max(0) as u64,
                col_i64(stmt.0, 1).max(0) as u64,
                col_i64(stmt.0, 2).max(0) as u64,
                col_f64(stmt.0, 3),
            )
        };

        Ok(UsageTelemetrySummary {
            session_count,
            reviewed_pr_count,
            total_input_tokens,
            total_output_tokens,
            total_cache_read_tokens,
            total_cost,
        })
    }
}

fn apply_posted_mutation(
    c: &mut ReviewComment,
    edited_text: Option<&str>,
    location_override: Option<&CommentLocationOverride>,
) {
    if let Some(text) = edited_text {
        c.comment = text.to_string();
    }
    match location_override {
        Some(CommentLocationOverride::MoveLine { line, code_lines }) => {
            c.line = Some(*line);
            c.code_lines = code_lines.clone();
        }
        Some(CommentLocationOverride::DetachToGeneral) => {
            c.comment_type = ReviewCommentType::General;
            c.file = None;
            c.line = None;
            c.context = None;
            c.code_lines = None;
        }
        None => {}
    }
    c.posted = true;
}

fn init_schema(db: *mut sqlite3) -> anyhow::Result<()> {
    exec_sql(
        db,
        "CREATE TABLE IF NOT EXISTS pr_reviews (
            host_type TEXT NOT NULL,
            repository_name TEXT NOT NULL,
            pr_id TEXT NOT NULL,
            pr_metadata_json TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            diff_files_json TEXT NOT NULL,
            phase_progress_json TEXT NOT NULL,
            raw_comments_json TEXT NOT NULL,
            critiqued_comments_json TEXT NOT NULL,
            dismissed_ids_json TEXT NOT NULL,
            usage_json TEXT NOT NULL,
            usage_session_id INTEGER,
            critic_ran INTEGER NOT NULL,
            reviewed_at INTEGER NOT NULL,
            viewed_at INTEGER,
            finished_at INTEGER,
            PRIMARY KEY (host_type, repository_name, pr_id)
        );
        CREATE INDEX IF NOT EXISTS idx_pr_reviews_reviewed_at ON pr_reviews(reviewed_at DESC);

        CREATE TABLE IF NOT EXISTS usage_sessions (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            tool_name TEXT NOT NULL,
            context_reference TEXT,
            timestamp INTEGER NOT NULL,
            ai_output TEXT,
            pushed TEXT
        );
        CREATE INDEX IF NOT EXISTS idx_usage_sessions_timestamp ON usage_sessions(timestamp DESC);

        CREATE TABLE IF NOT EXISTS llm_usages (
            id INTEGER PRIMARY KEY AUTOINCREMENT,
            session_id INTEGER NOT NULL,
            label TEXT NOT NULL,
            model TEXT NOT NULL,
            input_tokens INTEGER NOT NULL,
            output_tokens INTEGER NOT NULL,
            cache_read_tokens INTEGER NOT NULL,
            cost REAL NOT NULL,
            multiplier REAL,
            FOREIGN KEY(session_id) REFERENCES usage_sessions(id) ON DELETE CASCADE
        );
        CREATE INDEX IF NOT EXISTS idx_llm_usages_session_id ON llm_usages(session_id);

        CREATE TABLE IF NOT EXISTS hidden_prs (
            host_type TEXT NOT NULL,
            repository_name TEXT NOT NULL,
            pr_id TEXT NOT NULL,
            hidden_at INTEGER NOT NULL,
            PRIMARY KEY (host_type, repository_name, pr_id)
        );

        CREATE TABLE IF NOT EXISTS pr_workspaces (
            host_type TEXT NOT NULL,
            repository_name TEXT NOT NULL,
            pr_id TEXT NOT NULL,
            pr_metadata_json TEXT,
            manual_finished_at INTEGER,
            finished_commit_sha TEXT,
            updated_at INTEGER NOT NULL DEFAULT 0,
            PRIMARY KEY (host_type, repository_name, pr_id)
        );

        CREATE TABLE IF NOT EXISTS pr_manual_drafts (
            id TEXT PRIMARY KEY,
            host_type TEXT NOT NULL,
            repository_name TEXT NOT NULL,
            pr_id TEXT NOT NULL,
            comment_type TEXT NOT NULL,
            file_path TEXT,
            side TEXT NOT NULL DEFAULT 'modified',
            start_line INTEGER,
            end_line INTEGER,
            body TEXT NOT NULL,
            posted INTEGER NOT NULL DEFAULT 0,
            comment_kind TEXT NOT NULL DEFAULT 'pr_comment',
            target_phase_id TEXT,
            created_at INTEGER NOT NULL,
            updated_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_pr_manual_drafts_pr ON pr_manual_drafts(host_type, repository_name, pr_id);

        CREATE TABLE IF NOT EXISTS pr_flags (
            id TEXT PRIMARY KEY,
            host_type TEXT NOT NULL,
            repository_name TEXT NOT NULL,
            pr_id TEXT NOT NULL,
            file_path TEXT NOT NULL,
            side TEXT,
            line INTEGER,
            commit_sha TEXT,
            target_phase_id TEXT,
            created_at INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS idx_pr_flags_pr ON pr_flags(host_type, repository_name, pr_id);

        CREATE TABLE IF NOT EXISTS pr_file_reviews (
            host_type TEXT NOT NULL,
            repository_name TEXT NOT NULL,
            pr_id TEXT NOT NULL,
            file_path TEXT NOT NULL,
            finished_at INTEGER NOT NULL,
            file_fingerprint TEXT,
            commit_sha TEXT,
            PRIMARY KEY (host_type, repository_name, pr_id, file_path)
        );",
    )?;
    ensure_pr_reviews_columns(db)?;
    ensure_pr_workspace_columns(db)
}

fn ensure_pr_workspace_columns(db: *mut sqlite3) -> anyhow::Result<()> {
    {
        let stmt = prepare(db, "PRAGMA table_info(pr_manual_drafts);")?;
        let mut has_comment_kind = false;
        let mut has_target_phase_id = false;
        loop {
            let rc = unsafe { sqlite3_step(stmt.0) };
            match rc {
                SQLITE_ROW => {
                    let col_name = col_text(stmt.0, 1);
                    if col_name == "comment_kind" {
                        has_comment_kind = true;
                    } else if col_name == "target_phase_id" {
                        has_target_phase_id = true;
                    }
                }
                SQLITE_DONE => break,
                _ => anyhow::bail!("SQLite PRAGMA table_info failed: {}", unsafe {
                    last_sqlite_error(db)
                }),
            }
        }
        if !has_comment_kind {
            exec_sql(
                db,
                "ALTER TABLE pr_manual_drafts ADD COLUMN comment_kind TEXT NOT NULL DEFAULT 'pr_comment';",
            )?;
        }
        if !has_target_phase_id {
            exec_sql(
                db,
                "ALTER TABLE pr_manual_drafts ADD COLUMN target_phase_id TEXT;",
            )?;
        }
    }

    {
        let stmt = prepare(db, "PRAGMA table_info(pr_flags);")?;
        let mut has_target_phase_id = false;
        loop {
            let rc = unsafe { sqlite3_step(stmt.0) };
            match rc {
                SQLITE_ROW => {
                    if col_text(stmt.0, 1) == "target_phase_id" {
                        has_target_phase_id = true;
                    }
                }
                SQLITE_DONE => break,
                _ => anyhow::bail!("SQLite PRAGMA table_info failed: {}", unsafe {
                    last_sqlite_error(db)
                }),
            }
        }
        if !has_target_phase_id {
            exec_sql(db, "ALTER TABLE pr_flags ADD COLUMN target_phase_id TEXT;")?;
        }
    }

    Ok(())
}

fn ensure_pr_reviews_columns(db: *mut sqlite3) -> anyhow::Result<()> {
    let stmt = prepare(db, "PRAGMA table_info(pr_reviews);")?;
    let mut has_viewed_at = false;
    let mut has_finished_at = false;
    loop {
        let rc = unsafe { sqlite3_step(stmt.0) };
        match rc {
            SQLITE_ROW => {
                let col_name = col_text(stmt.0, 1);
                if col_name == "viewed_at" {
                    has_viewed_at = true;
                } else if col_name == "finished_at" {
                    has_finished_at = true;
                }
            }
            SQLITE_DONE => break,
            _ => anyhow::bail!("SQLite PRAGMA table_info failed: {}", unsafe {
                last_sqlite_error(db)
            }),
        }
    }
    if !has_viewed_at {
        exec_sql(
            db,
            "ALTER TABLE pr_reviews ADD COLUMN viewed_at INTEGER;
             UPDATE pr_reviews SET viewed_at = reviewed_at WHERE viewed_at IS NULL;",
        )?;
    }
    if !has_finished_at {
        exec_sql(db, "ALTER TABLE pr_reviews ADD COLUMN finished_at INTEGER;")?;
    }
    Ok(())
}

fn get_pr_review_locked(db: *mut sqlite3, key: &PrKey) -> anyhow::Result<Option<PersistedPrReview>> {
    let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
    let stmt = prepare(
        db,
        "SELECT host_type, repository_name, pr_id, pr_metadata_json, commit_sha,
                diff_files_json, phase_progress_json, raw_comments_json,
                critiqued_comments_json, dismissed_ids_json, usage_json,
                usage_session_id, critic_ran, reviewed_at, viewed_at, finished_at
         FROM pr_reviews
         WHERE host_type = ?1 AND repository_name = ?2 AND pr_id = ?3",
    )?;
    bind_text(db, stmt.0, 1, encode_host_type(norm.host_type))?;
    bind_text(db, stmt.0, 2, &norm.repository_name)?;
    bind_text(db, stmt.0, 3, &norm.pr_id)?;

    let rc = unsafe { sqlite3_step(stmt.0) };
    match rc {
        SQLITE_ROW => Ok(Some(read_pr_review_row(stmt.0)?)),
        SQLITE_DONE => Ok(None),
        _ => anyhow::bail!("SQLite query failed: {}", unsafe { last_sqlite_error(db) }),
    }
}

fn read_pr_review_row(stmt: *mut sqlite3_stmt) -> anyhow::Result<PersistedPrReview> {
    let host_str = col_text(stmt, 0);
    let repo_name = col_text(stmt, 1);
    let pr_id = col_text(stmt, 2);
    let metadata_json = col_text(stmt, 3);
    let commit_sha = col_text(stmt, 4);
    let diff_files_json = col_text(stmt, 5);
    let phase_progress_json = col_text(stmt, 6);
    let raw_comments_json = col_text(stmt, 7);
    let critiqued_comments_json = col_text(stmt, 8);
    let dismissed_ids_json = col_text(stmt, 9);
    let usage_json = col_text(stmt, 10);
    let usage_session_id = col_opt_i64(stmt, 11);
    let critic_ran = col_i64(stmt, 12) != 0;
    let reviewed_at_ms = col_i64(stmt, 13);
    let viewed_at = col_opt_i64(stmt, 14).and_then(|ms| Utc.timestamp_millis_opt(ms).single());
    let finished_at = col_opt_i64(stmt, 15).and_then(|ms| Utc.timestamp_millis_opt(ms).single());

    let host_type = decode_host_type(&host_str);
    let metadata: PrMetadata = serde_json::from_str(&metadata_json)?;
    let diff_files: Vec<PrDiffFile> = serde_json::from_str(&diff_files_json)?;
    let phase_progress: Vec<PhaseProgress> = serde_json::from_str(&phase_progress_json)?;
    let raw_comments: Vec<ReviewComment> = serde_json::from_str(&raw_comments_json)?;
    let critiqued_comments: Vec<ReviewComment> = serde_json::from_str(&critiqued_comments_json)?;
    let dismissed_ids: HashSet<String> = serde_json::from_str(&dismissed_ids_json)?;
    let usage: CopilotUsage = serde_json::from_str(&usage_json)?;
    let reviewed_at: DateTime<Utc> = Utc
        .timestamp_millis_opt(reviewed_at_ms)
        .single()
        .unwrap_or_else(Utc::now);

    Ok(PersistedPrReview {
        key: PrKey::new(host_type, repo_name, pr_id),
        metadata,
        commit_sha,
        diff_files,
        phase_progress,
        raw_comments,
        critiqued_comments,
        dismissed_ids,
        usage,
        usage_session_id,
        critic_ran,
        reviewed_at,
        viewed_at,
        finished_at,
    })
}

fn increment_pushed_comment_count_locked(db: *mut sqlite3, session_id: i64) -> anyhow::Result<usize> {
    let current_pushed = {
        let stmt = prepare(db, "SELECT pushed FROM usage_sessions WHERE id = ?1")?;
        bind_i64(db, stmt.0, 1, session_id)?;
        let rc = unsafe { sqlite3_step(stmt.0) };
        match rc {
            SQLITE_ROW => col_opt_text(stmt.0, 0),
            SQLITE_DONE => anyhow::bail!("usage_session {session_id} not found"),
            _ => anyhow::bail!("SQLite query failed: {}", unsafe { last_sqlite_error(db) }),
        }
    };

    let current_count = current_pushed
        .as_deref()
        .and_then(parse_pushed_pr_comment_count)
        .unwrap_or(0);
    let next = current_count + 1;
    let next_str = format!("{next} PR comment(s)");

    let upd = prepare(db, "UPDATE usage_sessions SET pushed = ?1 WHERE id = ?2")?;
    bind_text(db, upd.0, 1, &next_str)?;
    bind_i64(db, upd.0, 2, session_id)?;
    step_done(db, upd.0)?;
    Ok(next)
}

fn parse_pushed_pr_comment_count(raw: &str) -> Option<usize> {
    let trimmed = raw.trim_start();
    let digits_end = trimmed.find(|c: char| !c.is_ascii_digit())?;
    if digits_end == 0 {
        return None;
    }
    let count = trimmed[..digits_end].parse::<usize>().ok()?;
    let rest = trimmed[digits_end..].trim_start();
    let after_pr = rest.strip_prefix("PR")?.trim_start();
    if after_pr.starts_with("comment") {
        Some(count)
    } else {
        None
    }
}

fn get_pr_workspace_locked(db: *mut sqlite3, key: &PrKey) -> anyhow::Result<PrWorkspaceState> {
    let norm = PrKey::new(key.host_type, &key.repository_name, &key.pr_id);
    let mut state = PrWorkspaceState::default();

    {
        let stmt = prepare(
            db,
            "SELECT manual_finished_at, finished_commit_sha
             FROM pr_workspaces
             WHERE host_type = ?1 AND repository_name = ?2 AND pr_id = ?3",
        )?;
        bind_text(db, stmt.0, 1, encode_host_type(norm.host_type))?;
        bind_text(db, stmt.0, 2, &norm.repository_name)?;
        bind_text(db, stmt.0, 3, &norm.pr_id)?;
        if unsafe { sqlite3_step(stmt.0) } == SQLITE_ROW {
            state.manual_finished_at =
                col_opt_i64(stmt.0, 0).and_then(|ms| Utc.timestamp_millis_opt(ms).single());
            state.finished_commit_sha = col_opt_text(stmt.0, 1);
        }
    }

    {
        let stmt = prepare(
            db,
            "SELECT id, comment_type, file_path, side, start_line, end_line,
                    body, posted, comment_kind, target_phase_id, created_at, updated_at
             FROM pr_manual_drafts
             WHERE host_type = ?1 AND repository_name = ?2 AND pr_id = ?3
             ORDER BY created_at ASC",
        )?;
        bind_text(db, stmt.0, 1, encode_host_type(norm.host_type))?;
        bind_text(db, stmt.0, 2, &norm.repository_name)?;
        bind_text(db, stmt.0, 3, &norm.pr_id)?;
        loop {
            let rc = unsafe { sqlite3_step(stmt.0) };
            match rc {
                SQLITE_ROW => {
                    let kind = decode_manual_comment_kind(&col_text(stmt.0, 8));
                    let created_at = Utc
                        .timestamp_millis_opt(col_i64(stmt.0, 10))
                        .single()
                        .unwrap_or_else(Utc::now);
                    let updated_at = Utc
                        .timestamp_millis_opt(col_i64(stmt.0, 11))
                        .single()
                        .unwrap_or(created_at);
                    state.drafts.push(ManualDraftComment {
                        id: col_text(stmt.0, 0),
                        comment_type: decode_comment_type(&col_text(stmt.0, 1)),
                        file: col_opt_text(stmt.0, 2),
                        side: decode_diff_side(&col_text(stmt.0, 3)),
                        start_line: col_opt_i64(stmt.0, 4).map(|n| n.max(1) as usize),
                        end_line: col_opt_i64(stmt.0, 5).map(|n| n.max(1) as usize),
                        body: col_text(stmt.0, 6),
                        posted: kind != ManualCommentKind::AgentContext && col_i64(stmt.0, 7) != 0,
                        kind,
                        target_phase_id: col_opt_text(stmt.0, 9),
                        created_at,
                        updated_at,
                    });
                }
                SQLITE_DONE => break,
                _ => anyhow::bail!("SQLite query failed: {}", unsafe { last_sqlite_error(db) }),
            }
        }
    }

    {
        let stmt = prepare(
            db,
            "SELECT id, file_path, side, line, commit_sha, target_phase_id, created_at
             FROM pr_flags
             WHERE host_type = ?1 AND repository_name = ?2 AND pr_id = ?3
             ORDER BY created_at ASC",
        )?;
        bind_text(db, stmt.0, 1, encode_host_type(norm.host_type))?;
        bind_text(db, stmt.0, 2, &norm.repository_name)?;
        bind_text(db, stmt.0, 3, &norm.pr_id)?;
        loop {
            let rc = unsafe { sqlite3_step(stmt.0) };
            match rc {
                SQLITE_ROW => {
                    let created_at = Utc
                        .timestamp_millis_opt(col_i64(stmt.0, 6))
                        .single()
                        .unwrap_or_else(Utc::now);
                    state.flags.push(PrFlag {
                        id: col_text(stmt.0, 0),
                        file_path: col_text(stmt.0, 1),
                        side: col_opt_text(stmt.0, 2).as_deref().map(decode_diff_side),
                        line: col_opt_i64(stmt.0, 3).map(|n| n.max(1) as usize),
                        commit_sha: col_opt_text(stmt.0, 4),
                        target_phase_id: col_opt_text(stmt.0, 5),
                        created_at,
                    });
                }
                SQLITE_DONE => break,
                _ => anyhow::bail!("SQLite query failed: {}", unsafe { last_sqlite_error(db) }),
            }
        }
    }

    {
        let stmt = prepare(
            db,
            "SELECT file_path, finished_at, file_fingerprint, commit_sha
             FROM pr_file_reviews
             WHERE host_type = ?1 AND repository_name = ?2 AND pr_id = ?3",
        )?;
        bind_text(db, stmt.0, 1, encode_host_type(norm.host_type))?;
        bind_text(db, stmt.0, 2, &norm.repository_name)?;
        bind_text(db, stmt.0, 3, &norm.pr_id)?;
        loop {
            let rc = unsafe { sqlite3_step(stmt.0) };
            match rc {
                SQLITE_ROW => {
                    let file_path = col_text(stmt.0, 0);
                    let finished_at = Utc
                        .timestamp_millis_opt(col_i64(stmt.0, 1))
                        .single()
                        .unwrap_or_else(Utc::now);
                    state.file_reviews.insert(
                        file_path.clone(),
                        PrFileReviewState {
                            file_path,
                            finished_at,
                            file_fingerprint: col_opt_text(stmt.0, 2),
                            commit_sha: col_opt_text(stmt.0, 3),
                        },
                    );
                }
                SQLITE_DONE => break,
                _ => anyhow::bail!("SQLite query failed: {}", unsafe { last_sqlite_error(db) }),
            }
        }
    }

    Ok(state)
}

fn encode_manual_comment_kind(kind: ManualCommentKind) -> &'static str {
    match kind {
        ManualCommentKind::PrComment => "pr_comment",
        ManualCommentKind::AgentContext => "agent_context",
    }
}

fn decode_manual_comment_kind(raw: &str) -> ManualCommentKind {
    if raw.eq_ignore_ascii_case("agent_context") {
        ManualCommentKind::AgentContext
    } else {
        ManualCommentKind::PrComment
    }
}

fn normalize_target_phase_id(raw: Option<&str>) -> Option<String> {
    raw.map(str::trim)
        .filter(|s| !s.is_empty())
        .map(ToString::to_string)
}

fn encode_comment_type(ct: ReviewCommentType) -> &'static str {
    match ct {
        ReviewCommentType::General => "general",
        ReviewCommentType::File => "file",
        ReviewCommentType::Line => "line",
    }
}

fn decode_comment_type(raw: &str) -> ReviewCommentType {
    match raw.to_ascii_lowercase().as_str() {
        "file" => ReviewCommentType::File,
        "line" => ReviewCommentType::Line,
        _ => ReviewCommentType::General,
    }
}

fn encode_diff_side(side: DiffLineSide) -> &'static str {
    match side {
        DiffLineSide::Original => "original",
        DiffLineSide::Modified => "modified",
    }
}

fn decode_diff_side(raw: &str) -> DiffLineSide {
    if raw.eq_ignore_ascii_case("original") {
        DiffLineSide::Original
    } else {
        DiffLineSide::Modified
    }
}

fn encode_host_type(host: PrHostType) -> &'static str {
    match host {
        PrHostType::Azure => "azure",
        PrHostType::GitHub => "github",
    }
}

fn decode_host_type(raw: &str) -> PrHostType {
    if raw.eq_ignore_ascii_case("github") {
        PrHostType::GitHub
    } else {
        PrHostType::Azure
    }
}

unsafe fn last_sqlite_error(db: *mut sqlite3) -> String {
    if db.is_null() {
        return "null sqlite3 pointer".to_string();
    }
    let ptr = unsafe { sqlite3_errmsg(db) };
    if ptr.is_null() {
        "unknown SQLite error".to_string()
    } else {
        unsafe { CStr::from_ptr(ptr) }
            .to_string_lossy()
            .into_owned()
    }
}

fn exec_sql(db: *mut sqlite3, sql: &str) -> anyhow::Result<()> {
    let c_sql = CString::new(sql).context("SQL contains interior NUL byte")?;
    let mut err_msg: *mut std::os::raw::c_char = ptr::null_mut();
    let rc = unsafe { sqlite3_exec(db, c_sql.as_ptr(), None, ptr::null_mut(), &mut err_msg) };
    if rc != SQLITE_OK {
        let msg = if !err_msg.is_null() {
            let s = unsafe { CStr::from_ptr(err_msg) }
                .to_string_lossy()
                .into_owned();
            unsafe {
                libsqlite3_sys::sqlite3_free(err_msg.cast());
            }
            s
        } else {
            unsafe { last_sqlite_error(db) }
        };
        anyhow::bail!("SQLite exec error ({rc}): {msg}");
    }
    Ok(())
}

fn prepare(db: *mut sqlite3, sql: &str) -> anyhow::Result<PreparedStmt> {
    let c_sql = CString::new(sql).context("SQL contains interior NUL byte")?;
    let mut stmt: *mut sqlite3_stmt = ptr::null_mut();
    let rc = unsafe { sqlite3_prepare_v2(db, c_sql.as_ptr(), -1, &mut stmt, ptr::null_mut()) };
    if rc != SQLITE_OK {
        anyhow::bail!("SQLite prepare failed ({rc}): {}", unsafe {
            last_sqlite_error(db)
        });
    }
    Ok(PreparedStmt(stmt))
}

fn bind_text(db: *mut sqlite3, stmt: *mut sqlite3_stmt, idx: i32, val: &str) -> anyhow::Result<()> {
    let bytes = val.as_bytes();
    let rc = unsafe {
        sqlite3_bind_text(
            stmt,
            idx,
            bytes.as_ptr().cast(),
            bytes.len() as i32,
            SQLITE_TRANSIENT(),
        )
    };
    if rc != SQLITE_OK {
        anyhow::bail!("SQLite bind_text failed ({rc}): {}", unsafe {
            last_sqlite_error(db)
        });
    }
    Ok(())
}

fn bind_opt_text(
    db: *mut sqlite3,
    stmt: *mut sqlite3_stmt,
    idx: i32,
    val: Option<&str>,
) -> anyhow::Result<()> {
    match val {
        Some(v) => bind_text(db, stmt, idx, v),
        None => {
            let rc = unsafe { sqlite3_bind_null(stmt, idx) };
            if rc != SQLITE_OK {
                anyhow::bail!("SQLite bind_null failed ({rc}): {}", unsafe {
                    last_sqlite_error(db)
                });
            }
            Ok(())
        }
    }
}

fn bind_i64(db: *mut sqlite3, stmt: *mut sqlite3_stmt, idx: i32, val: i64) -> anyhow::Result<()> {
    let rc = unsafe { sqlite3_bind_int64(stmt, idx, val) };
    if rc != SQLITE_OK {
        anyhow::bail!("SQLite bind_int64 failed ({rc}): {}", unsafe {
            last_sqlite_error(db)
        });
    }
    Ok(())
}

#[allow(dead_code)]
fn bind_opt_i64(
    db: *mut sqlite3,
    stmt: *mut sqlite3_stmt,
    idx: i32,
    val: Option<i64>,
) -> anyhow::Result<()> {
    match val {
        Some(v) => bind_i64(db, stmt, idx, v),
        None => {
            let rc = unsafe { sqlite3_bind_null(stmt, idx) };
            if rc != SQLITE_OK {
                anyhow::bail!("SQLite bind_null failed ({rc}): {}", unsafe {
                    last_sqlite_error(db)
                });
            }
            Ok(())
        }
    }
}

fn bind_f64(db: *mut sqlite3, stmt: *mut sqlite3_stmt, idx: i32, val: f64) -> anyhow::Result<()> {
    let rc = unsafe { sqlite3_bind_double(stmt, idx, val) };
    if rc != SQLITE_OK {
        anyhow::bail!("SQLite bind_double failed ({rc}): {}", unsafe {
            last_sqlite_error(db)
        });
    }
    Ok(())
}

fn bind_opt_f64(
    db: *mut sqlite3,
    stmt: *mut sqlite3_stmt,
    idx: i32,
    val: Option<f64>,
) -> anyhow::Result<()> {
    match val {
        Some(v) => bind_f64(db, stmt, idx, v),
        None => {
            let rc = unsafe { sqlite3_bind_null(stmt, idx) };
            if rc != SQLITE_OK {
                anyhow::bail!("SQLite bind_null failed ({rc}): {}", unsafe {
                    last_sqlite_error(db)
                });
            }
            Ok(())
        }
    }
}

fn step_done(db: *mut sqlite3, stmt: *mut sqlite3_stmt) -> anyhow::Result<()> {
    let rc = unsafe { sqlite3_step(stmt) };
    if rc != SQLITE_DONE {
        anyhow::bail!("SQLite step failed ({rc}): {}", unsafe {
            last_sqlite_error(db)
        });
    }
    Ok(())
}

fn col_text(stmt: *mut sqlite3_stmt, col: i32) -> String {
    col_opt_text(stmt, col).unwrap_or_default()
}

fn col_opt_text(stmt: *mut sqlite3_stmt, col: i32) -> Option<String> {
    if unsafe { sqlite3_column_type(stmt, col) } == SQLITE_NULL {
        return None;
    }
    let ptr = unsafe { sqlite3_column_text(stmt, col) };
    if ptr.is_null() {
        return None;
    }
    Some(
        unsafe { CStr::from_ptr(ptr.cast()) }
            .to_string_lossy()
            .into_owned(),
    )
}

fn col_i64(stmt: *mut sqlite3_stmt, col: i32) -> i64 {
    unsafe { sqlite3_column_int64(stmt, col) }
}

fn col_opt_i64(stmt: *mut sqlite3_stmt, col: i32) -> Option<i64> {
    if unsafe { sqlite3_column_type(stmt, col) } == SQLITE_NULL {
        None
    } else {
        Some(unsafe { sqlite3_column_int64(stmt, col) })
    }
}

fn col_f64(stmt: *mut sqlite3_stmt, col: i32) -> f64 {
    unsafe { sqlite3_column_double(stmt, col) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{
        CodeContextLine, PhaseRunStatus, PhaseUsage, PrDiffStatus, ReviewCommentStatus,
        ReviewCommentType,
    };

    fn sample_review(pr_id: &str, session_id: Option<i64>, reviewed_at_ms: i64) -> PersistedPrReview {
        let key = PrKey::new(PrHostType::Azure, "my-repo", pr_id);
        let comment = ReviewComment {
            id: "c1".into(),
            comment_type: ReviewCommentType::Line,
            file: Some("src/lib.rs".into()),
            line: Some(12),
            context: Some(1),
            comment: "Check UTF-16 offset".into(),
            phase: Some("Security".into()),
            phase_id: Some("010-security.md".into()),
            code_lines: Some(vec![
                CodeContextLine {
                    line: 11,
                    text: "fn test() {".into(),
                    is_target: false,
                },
                CodeContextLine {
                    line: 12,
                    text: "    let ok = true; // 🚀".into(),
                    is_target: true,
                },
            ]),
            posted: false,
            status: Some(ReviewCommentStatus::Approved),
            reason: None,
            thread_id: None,
            merged_from_indices: None,
        };

        PersistedPrReview {
            key,
            metadata: PrMetadata {
                id: pr_id.into(),
                title: format!("PR #{pr_id}"),
                description: "Desc".into(),
                source_branch: "feat".into(),
                target_branch: "main".into(),
                author: "Alice".into(),
                author_unique_name: "alice@example.com".into(),
                repository_name: "my-repo".into(),
                repository_id: None,
                host_type: PrHostType::Azure,
                url: None,
                head_commit_sha: None,
                merge_commit_sha: None,
            },
            commit_sha: "abc1234".into(),
            diff_files: vec![PrDiffFile {
                path: "src/lib.rs".into(),
                status: PrDiffStatus::Modified,
            }],
            phase_progress: vec![PhaseProgress {
                id: "010-security.md".into(),
                title: "Security".into(),
                group: "Security".into(),
                status: PhaseRunStatus::Completed,
                status_text: None,
                reason: None,
                comment_count: 1,
            }],
            raw_comments: vec![comment.clone()],
            critiqued_comments: vec![comment],
            dismissed_ids: HashSet::new(),
            usage: CopilotUsage {
                input_tokens: 100,
                output_tokens: 40,
                cache_read_tokens: 10,
                cost: 0.02,
                multiplier: Some(1.0),
                model: Some("gpt-4.1".into()),
                phases: None,
            },
            usage_session_id: session_id,
            critic_ran: true,
            reviewed_at: Utc.timestamp_millis_opt(reviewed_at_ms).unwrap(),
            viewed_at: None,
            finished_at: None,
        }
    }

    #[test]
    fn sqlite_roundtrip_preserves_code_lines_and_target_line_length() {
        let db = Database::open_in_memory().unwrap();
        let rev = sample_review("101", None, 1_700_000_000_000);
        let expected_len = rev.critiqued_comments[0].target_line_length();
        assert_eq!(expected_len, Some(24));

        db.save_pr_review(&rev).unwrap();
        let loaded = db.get_pr_review(&rev.key).unwrap().unwrap();
        assert_eq!(loaded.critiqued_comments[0].code_lines, rev.critiqued_comments[0].code_lines);
        assert_eq!(loaded.critiqued_comments[0].target_line_length(), expected_len);
        assert_eq!(loaded.raw_comments[0].target_line_length(), expected_len);
    }

    #[test]
    fn posted_and_dismissed_flags_persist_and_rereview_overwrites() {
        let db = Database::open_in_memory().unwrap();
        let usage = CopilotUsage {
            input_tokens: 500,
            output_tokens: 120,
            cache_read_tokens: 50,
            cost: 0.05,
            multiplier: Some(1.0),
            model: Some("claude-sonnet-4".into()),
            phases: Some(vec![PhaseUsage {
                phase_title: "Security".into(),
                model: "claude-sonnet-4".into(),
                input_tokens: 500,
                output_tokens: 120,
                cache_read_tokens: 50,
                cost: 0.05,
                multiplier: 1.0,
            }]),
        };
        let now_ms = Utc::now().timestamp_millis();
        let sid = db.log_review_usage("102", 1, &usage, now_ms).unwrap();

        let rev = sample_review("102", Some(sid), now_ms);
        db.save_pr_review(&rev).unwrap();

        let dismissed = db.set_comment_dismissed(&rev.key, "c1", true).unwrap();
        assert!(dismissed.dismissed_ids.contains("c1"));
        assert!(
            db.get_pr_review(&rev.key)
                .unwrap()
                .unwrap()
                .dismissed_ids
                .contains("c1")
        );

        let posted = db
            .mark_comment_posted(&rev.key, "c1", Some("Edited text"), None)
            .unwrap();
        assert!(posted.critiqued_comments[0].posted);
        assert_eq!(posted.critiqued_comments[0].comment, "Edited text");

        let reloaded = db.get_pr_review(&rev.key).unwrap().unwrap();
        assert!(reloaded.critiqued_comments[0].posted);
        assert!(reloaded.raw_comments[0].posted);
        assert_eq!(reloaded.raw_comments[0].comment, "Edited text");

        // Second increment on pushed count
        let next_pushed = db.increment_pushed_comment_count(sid).unwrap();
        assert_eq!(next_pushed, 2);

        // Re-review overwrites without creating duplicate rows
        let mut rev2 = sample_review("102", Some(sid), now_ms + 5000);
        rev2.commit_sha = "def5678".into();
        db.save_pr_review(&rev2).unwrap();
        assert_eq!(db.count_pr_reviews().unwrap(), 1);
        assert_eq!(db.get_pr_review(&rev.key).unwrap().unwrap().commit_sha, "def5678");
    }

    #[test]
    fn mark_comment_posted_persists_line_move_and_detach_across_counterparts() {
        let db = Database::open_in_memory().unwrap();
        let now_ms = 1_700_000_000_000i64;

        // 1. Line move preserves file, updates line/code_lines/target_line_length on both counterparts.
        let rev_move = sample_review("301", None, now_ms);
        db.save_pr_review(&rev_move).unwrap();
        let moved_lines = vec![
            CodeContextLine {
                line: 24,
                text: "let before = 1;".into(),
                is_target: false,
            },
            CodeContextLine {
                line: 25,
                text: "let target = \"🚀\";".into(),
                is_target: true,
            },
        ];
        let move_override = CommentLocationOverride::MoveLine {
            line: 25,
            code_lines: Some(moved_lines.clone()),
        };
        let after_move = db
            .mark_comment_posted(&rev_move.key, "c1", None, Some(&move_override))
            .unwrap();
        for c in [&after_move.critiqued_comments[0], &after_move.raw_comments[0]] {
            assert!(c.posted);
            assert_eq!(c.comment, "Check UTF-16 offset");
            assert_eq!(c.comment_type, ReviewCommentType::Line);
            assert_eq!(c.file.as_deref(), Some("src/lib.rs"));
            assert_eq!(c.line, Some(25));
            assert_eq!(c.code_lines.as_ref(), Some(&moved_lines));
            assert_eq!(c.target_line_length(), Some(18));
        }

        // 2. Detach to general clears file/line/context/code_lines on both counterparts.
        let rev_detach = sample_review("302", None, now_ms);
        db.save_pr_review(&rev_detach).unwrap();
        let after_detach = db
            .mark_comment_posted(
                &rev_detach.key,
                "c1",
                None,
                Some(&CommentLocationOverride::DetachToGeneral),
            )
            .unwrap();
        let reloaded = db.get_pr_review(&rev_detach.key).unwrap().unwrap();
        for c in [
            &after_detach.critiqued_comments[0],
            &after_detach.raw_comments[0],
            &reloaded.critiqued_comments[0],
            &reloaded.raw_comments[0],
        ] {
            assert!(c.posted);
            assert_eq!(c.comment, "Check UTF-16 offset");
            assert_eq!(c.comment_type, ReviewCommentType::General);
            assert_eq!(c.file, None);
            assert_eq!(c.line, None);
            assert_eq!(c.context, None);
            assert_eq!(c.code_lines, None);
            assert_eq!(c.target_line_length(), None);
        }
    }

    #[test]
    fn prune_expired_sessions_cascades_but_preserves_pr_reviews() {
        let db = Database::open_in_memory().unwrap();
        let now_ms = 2_000_000_000_000i64;
        let old_ms = now_ms - THIRTY_DAYS_MS - 1_000;
        let recent_ms = now_ms - 10_000;

        let usage = CopilotUsage {
            input_tokens: 200,
            output_tokens: 50,
            cache_read_tokens: 0,
            cost: 0.01,
            multiplier: Some(1.0),
            model: Some("gpt-4.1".into()),
            phases: None,
        };
        db.log_review_usage("200", 1, &usage, old_ms).unwrap();
        db.log_review_usage("201", 2, &usage, recent_ms).unwrap();

        let rev_old = sample_review("200", None, old_ms);
        db.save_pr_review(&rev_old).unwrap();

        let pruned = db.prune_expired_sessions(now_ms).unwrap();
        assert_eq!(pruned, 1);

        let summary = db.get_usage_summary().unwrap();
        assert_eq!(summary.session_count, 1);
        assert_eq!(summary.total_input_tokens, 200);
        // Reviewed PR stays Reviewed forever
        assert_eq!(summary.reviewed_pr_count, 1);
        assert!(db.get_pr_review(&rev_old.key).unwrap().is_some());
    }

    #[test]
    fn viewed_at_roundtrip_mark_viewed_and_rereview_reset() {
        let db = Database::open_in_memory().unwrap();
        let rev = sample_review("301", None, 1_700_000_000_000);
        db.save_pr_review(&rev).unwrap();

        assert_eq!(db.list_unviewed_pr_review_keys().unwrap(), vec![rev.key.clone()]);
        assert_eq!(db.get_pr_review(&rev.key).unwrap().unwrap().viewed_at, None);

        let viewed_at = Utc.timestamp_millis_opt(1_700_000_500_000).unwrap();
        assert!(db.mark_pr_review_viewed(&rev.key, viewed_at).unwrap());
        assert!(!db.mark_pr_review_viewed(&rev.key, viewed_at).unwrap());
        assert!(db.list_unviewed_pr_review_keys().unwrap().is_empty());
        assert_eq!(
            db.get_pr_review(&rev.key).unwrap().unwrap().viewed_at,
            Some(viewed_at)
        );

        // Re-review saves with viewed_at = None again
        let rev2 = sample_review("301", None, 1_700_001_000_000);
        db.save_pr_review(&rev2).unwrap();
        assert_eq!(db.list_unviewed_pr_review_keys().unwrap(), vec![rev.key.clone()]);
        assert_eq!(db.get_pr_review(&rev.key).unwrap().unwrap().viewed_at, None);
    }

    #[test]
    fn migrates_legacy_pr_reviews_table_and_backfills_viewed_at() {
        let dir = std::env::temp_dir().join(format!(
            "stitch_review_db_mig_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("legacy.db");

        // Create legacy 14-column table without viewed_at and insert one historical row.
        {
            let c_path = CString::new(db_path.to_string_lossy().as_ref()).unwrap();
            let mut raw_conn: *mut sqlite3 = ptr::null_mut();
            let rc = unsafe {
                sqlite3_open_v2(
                    c_path.as_ptr(),
                    &mut raw_conn,
                    SQLITE_OPEN_READWRITE | SQLITE_OPEN_CREATE | SQLITE_OPEN_FULLMUTEX,
                    ptr::null(),
                )
            };
            assert_eq!(rc, SQLITE_OK);
            let conn = SqliteConn(raw_conn);
            exec_sql(
                conn.0,
                "CREATE TABLE pr_reviews (
                    host_type TEXT NOT NULL,
                    repository_name TEXT NOT NULL,
                    pr_id TEXT NOT NULL,
                    pr_metadata_json TEXT NOT NULL,
                    commit_sha TEXT NOT NULL,
                    diff_files_json TEXT NOT NULL,
                    phase_progress_json TEXT NOT NULL,
                    raw_comments_json TEXT NOT NULL,
                    critiqued_comments_json TEXT NOT NULL,
                    dismissed_ids_json TEXT NOT NULL,
                    usage_json TEXT NOT NULL,
                    usage_session_id INTEGER,
                    critic_ran INTEGER NOT NULL,
                    reviewed_at INTEGER NOT NULL,
                    PRIMARY KEY (host_type, repository_name, pr_id)
                );",
            )
            .unwrap();

            let rev = sample_review("401", None, 1_700_000_123_000);
            let stmt = prepare(
                conn.0,
                "INSERT INTO pr_reviews (
                    host_type, repository_name, pr_id, pr_metadata_json, commit_sha,
                    diff_files_json, phase_progress_json, raw_comments_json,
                    critiqued_comments_json, dismissed_ids_json, usage_json,
                    usage_session_id, critic_ran, reviewed_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14)",
            )
            .unwrap();
            bind_text(conn.0, stmt.0, 1, "azure").unwrap();
            bind_text(conn.0, stmt.0, 2, "my-repo").unwrap();
            bind_text(conn.0, stmt.0, 3, "401").unwrap();
            bind_text(conn.0, stmt.0, 4, &serde_json::to_string(&rev.metadata).unwrap()).unwrap();
            bind_text(conn.0, stmt.0, 5, &rev.commit_sha).unwrap();
            bind_text(conn.0, stmt.0, 6, &serde_json::to_string(&rev.diff_files).unwrap()).unwrap();
            bind_text(
                conn.0,
                stmt.0,
                7,
                &serde_json::to_string(&rev.phase_progress).unwrap(),
            )
            .unwrap();
            bind_text(
                conn.0,
                stmt.0,
                8,
                &serde_json::to_string(&rev.raw_comments).unwrap(),
            )
            .unwrap();
            bind_text(
                conn.0,
                stmt.0,
                9,
                &serde_json::to_string(&rev.critiqued_comments).unwrap(),
            )
            .unwrap();
            bind_text(
                conn.0,
                stmt.0,
                10,
                &serde_json::to_string(&rev.dismissed_ids).unwrap(),
            )
            .unwrap();
            bind_text(conn.0, stmt.0, 11, &serde_json::to_string(&rev.usage).unwrap()).unwrap();
            bind_opt_i64(conn.0, stmt.0, 12, rev.usage_session_id).unwrap();
            bind_i64(conn.0, stmt.0, 13, 1).unwrap();
            bind_i64(conn.0, stmt.0, 14, rev.reviewed_at.timestamp_millis()).unwrap();
            step_done(conn.0, stmt.0).unwrap();
        }

        let db = Database::open(&db_path).unwrap();
        let key = PrKey::new(PrHostType::Azure, "my-repo", "401");
        let loaded = db.get_pr_review(&key).unwrap().unwrap();
        assert_eq!(loaded.viewed_at, Some(loaded.reviewed_at));
        assert_eq!(loaded.finished_at, None);
        assert!(db.list_unviewed_pr_review_keys().unwrap().is_empty());

        let finished_ts = Utc.timestamp_millis_opt(1_700_000_999_000).unwrap();
        let after_finish = db.set_pr_review_finished(&key, true, finished_ts).unwrap();
        assert_eq!(after_finish.finished_at, Some(finished_ts));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn finished_at_roundtrip_sets_viewed_toggles_and_resets_on_rereview() {
        let db = Database::open_in_memory().unwrap();
        let rev = sample_review("305", None, 1_700_000_000_000);
        db.save_pr_review(&rev).unwrap();

        let ts = Utc.timestamp_millis_opt(1_700_000_500_000).unwrap();
        let finished = db.set_pr_review_finished(&rev.key, true, ts).unwrap();
        assert_eq!(finished.finished_at, Some(ts));
        assert_eq!(finished.viewed_at, Some(ts));

        let unfinished = db.set_pr_review_finished(&rev.key, false, ts).unwrap();
        assert_eq!(unfinished.finished_at, None);
        assert_eq!(unfinished.viewed_at, Some(ts));

        let ts2 = Utc.timestamp_millis_opt(1_700_000_700_000).unwrap();
        db.set_pr_review_finished(&rev.key, true, ts2).unwrap();
        assert_eq!(
            db.get_pr_review(&rev.key).unwrap().unwrap().finished_at,
            Some(ts2)
        );

        // Re-review saves with finished_at = None again
        let rev2 = sample_review("305", None, 1_700_001_000_000);
        db.save_pr_review(&rev2).unwrap();
        assert_eq!(db.get_pr_review(&rev.key).unwrap().unwrap().finished_at, None);
    }

    #[test]
    fn list_pr_review_summaries_returns_viewed_and_unviewed_metadata() {
        let db = Database::open_in_memory().unwrap();
        let now_ms = Utc::now().timestamp_millis();
        let mut unviewed = sample_review("301", None, now_ms);
        unviewed.commit_sha = "sha-301".into();
        unviewed.viewed_at = None;
        db.save_pr_review(&unviewed).unwrap();

        let mut viewed = sample_review("302", None, now_ms - 10_000);
        viewed.key = PrKey::new(PrHostType::GitHub, "other-repo", "302");
        viewed.metadata.host_type = PrHostType::GitHub;
        viewed.metadata.repository_name = "other-repo".into();
        viewed.commit_sha = "sha-302".into();
        let viewed_ts = Utc::now();
        let finished_ts = viewed_ts + chrono::Duration::seconds(30);
        viewed.viewed_at = Some(viewed_ts);
        viewed.finished_at = Some(finished_ts);
        db.save_pr_review(&viewed).unwrap();

        let summaries = db.list_pr_review_summaries().unwrap();
        assert_eq!(summaries.len(), 2);

        let s1 = summaries.iter().find(|s| s.key == unviewed.key).unwrap();
        assert_eq!(s1.commit_sha, "sha-301");
        assert_eq!(
            s1.reviewed_at.timestamp_millis(),
            unviewed.reviewed_at.timestamp_millis()
        );
        assert_eq!(s1.viewed_at, None);
        assert_eq!(s1.finished_at, None);

        let s2 = summaries.iter().find(|s| s.key == viewed.key).unwrap();
        assert_eq!(s2.commit_sha, "sha-302");
        assert_eq!(
            s2.reviewed_at.timestamp_millis(),
            viewed.reviewed_at.timestamp_millis()
        );
        assert_eq!(
            s2.viewed_at.map(|dt| dt.timestamp_millis()),
            Some(viewed_ts.timestamp_millis())
        );
        assert_eq!(
            s2.finished_at.map(|dt| dt.timestamp_millis()),
            Some(finished_ts.timestamp_millis())
        );
    }

    #[test]
    fn hidden_prs_roundtrip_idempotency_normalization_and_persistence() {
        let dir = std::env::temp_dir().join(format!(
            "stitch_review_hidden_prs_{}_{}",
            std::process::id(),
            Utc::now().timestamp_nanos_opt().unwrap_or(0)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        let db_path = dir.join("hidden.db");

        let azure_mixed = PrKey::new(PrHostType::Azure, " My-Repo ", " 101 ");
        let azure_norm = PrKey::new(PrHostType::Azure, "my-repo", "101");
        let github_key = PrKey::new(PrHostType::GitHub, "Octo/Hello-World", "42");

        {
            let db = Database::open(&db_path).unwrap();
            assert!(db.list_hidden_pr_keys().unwrap().is_empty());

            // Hide Azure PR with mixed case/whitespace
            assert!(db.set_pr_hidden(&azure_mixed, true).unwrap());
            // Idempotent re-hide returns false
            assert!(!db.set_pr_hidden(&azure_norm, true).unwrap());

            // Hide GitHub PR
            assert!(db.set_pr_hidden(&github_key, true).unwrap());

            let keys = db.list_hidden_pr_keys().unwrap();
            assert_eq!(keys.len(), 2);
            assert!(keys.contains(&azure_norm));
            assert!(keys.contains(&github_key));
        }

        // Reopen DB file to verify persistence
        {
            let db = Database::open(&db_path).unwrap();
            let keys = db.list_hidden_pr_keys().unwrap();
            assert_eq!(keys.len(), 2);
            assert!(keys.contains(&azure_norm));
            assert!(keys.contains(&github_key));

            // Unhide Azure PR
            assert!(db.set_pr_hidden(&azure_norm, false).unwrap());
            // Idempotent re-unhide returns false
            assert!(!db.set_pr_hidden(&azure_mixed, false).unwrap());

            let remaining = db.list_hidden_pr_keys().unwrap();
            assert_eq!(remaining.len(), 1);
            assert!(remaining.contains(&github_key));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn workspace_drafts_flags_file_reviews_and_unreviewed_finish_roundtrip() {
        let db = Database::open_in_memory().unwrap();
        let key = PrKey::new(PrHostType::GitHub, "octo/hello", "77");
        let now = Utc::now();

        // Finish unreviewed PR
        let meta = PrMetadata {
            id: "77".into(),
            title: "Manual review PR".into(),
            repository_name: "octo/hello".into(),
            host_type: PrHostType::GitHub,
            head_commit_sha: Some("sha-1".into()),
            ..Default::default()
        };
        assert!(
            db.set_pr_finished(&key, Some(&meta), Some("sha-1"), true, now)
                .unwrap()
                .is_none()
        );
        let ws = db.get_pr_workspace(&key).unwrap();
        assert!(ws.manual_finished_at.is_some());
        assert_eq!(ws.finished_commit_sha.as_deref(), Some("sha-1"));

        // Save, post, and delete manual drafts
        let draft = ManualDraftComment {
            id: "d1".into(),
            comment_type: ReviewCommentType::Line,
            file: Some("src/main.rs".into()),
            side: DiffLineSide::Modified,
            start_line: Some(10),
            end_line: Some(12),
            body: "Check error handling".into(),
            posted: false,
            kind: ManualCommentKind::PrComment,
            target_phase_id: None,
            created_at: now,
            updated_at: now,
        };
        let ws = db.save_manual_draft(&key, &draft).unwrap();
        assert_eq!(ws.drafts.len(), 1);
        assert_eq!(ws.pending_manual_draft_count_for_file("src/main.rs"), 1);

        let ws = db.mark_manual_draft_posted(&key, "d1").unwrap();
        assert!(ws.drafts[0].posted);
        assert_eq!(ws.pending_manual_draft_count_for_file("src/main.rs"), 0);

        let ws = db.delete_manual_draft(&key, "d1").unwrap();
        assert!(ws.drafts.is_empty());

        // Toggle line & file flags
        let ws = db
            .toggle_pr_flag(
                &key,
                "src/main.rs",
                Some(DiffLineSide::Original),
                Some(5),
                Some("sha-1"),
                None,
                now,
            )
            .unwrap();
        assert!(ws.has_line_flag("src/main.rs", DiffLineSide::Original, 5));
        let ws = db
            .toggle_pr_flag(
                &key,
                "src/main.rs",
                None,
                None,
                Some("sha-1"),
                Some("020-security.md"),
                now,
            )
            .unwrap();
        assert!(ws.has_file_flag("src/main.rs"));
        assert_eq!(ws.flag_count_for_file("src/main.rs"), 2);
        assert_eq!(
            ws.file_flag("src/main.rs")
                .and_then(|f| f.target_phase_id.as_deref()),
            Some("020-security.md")
        );

        // Toggle off line flag
        let ws = db
            .toggle_pr_flag(
                &key,
                "src/main.rs",
                Some(DiffLineSide::Original),
                Some(5),
                Some("sha-1"),
                None,
                now,
            )
            .unwrap();
        assert!(!ws.has_line_flag("src/main.rs", DiffLineSide::Original, 5));
        assert!(ws.has_file_flag("src/main.rs"));

        // File finished + fingerprint staleness
        let ws = db
            .set_file_finished(
                &key,
                "src/main.rs",
                Some("fp-v1"),
                Some("sha-1"),
                true,
                now,
            )
            .unwrap();
        assert_eq!(
            ws.file_status("src/main.rs", Some("fp-v1")),
            crate::domain::FileReviewStatus::Finished
        );
        assert_eq!(
            ws.file_status("src/main.rs", Some("fp-v2")),
            crate::domain::FileReviewStatus::Stale
        );

        let summaries = db.list_pr_workspace_summaries().unwrap();
        let summary = summaries.get(&key).unwrap();
        assert_eq!(summary.flag_count, 1);
        assert_eq!(summary.finished_file_count, 1);
        assert!(summary.manual_finished_at.is_some());

        // Clear manual finished
        db.clear_pr_manual_finished(&key).unwrap();
        let ws = db.get_pr_workspace(&key).unwrap();
        assert!(ws.manual_finished_at.is_none());
        assert_eq!(ws.flags.len(), 1);
        assert_eq!(ws.file_reviews.len(), 1);
    }

    #[test]
    fn agent_context_flag_phases_migration_and_selective_clear() {
        let db = Database::open_in_memory().unwrap();
        let key = PrKey::new(PrHostType::Azure, "acme/core", "55");
        let now = Utc::now();

        // Simulate legacy tables lacking comment_kind and target_phase_id columns
        {
            let guard = db.conn.lock().unwrap();
            exec_sql(
                guard.0,
                "DROP TABLE pr_manual_drafts;
                 DROP TABLE pr_flags;
                 CREATE TABLE pr_manual_drafts (
                     id TEXT PRIMARY KEY,
                     host_type TEXT NOT NULL,
                     repository_name TEXT NOT NULL,
                     pr_id TEXT NOT NULL,
                     comment_type TEXT NOT NULL,
                     file_path TEXT,
                     side TEXT NOT NULL DEFAULT 'modified',
                     start_line INTEGER,
                     end_line INTEGER,
                     body TEXT NOT NULL,
                     posted INTEGER NOT NULL DEFAULT 0,
                     created_at INTEGER NOT NULL,
                     updated_at INTEGER NOT NULL
                 );
                 CREATE TABLE pr_flags (
                     id TEXT PRIMARY KEY,
                     host_type TEXT NOT NULL,
                     repository_name TEXT NOT NULL,
                     pr_id TEXT NOT NULL,
                     file_path TEXT NOT NULL,
                     side TEXT,
                     line INTEGER,
                     commit_sha TEXT,
                     created_at INTEGER NOT NULL
                 );",
            )
            .unwrap();
            init_schema(guard.0).unwrap();
        }

        // Save regular PR comment draft
        let pr_draft = ManualDraftComment {
            id: "pr-draft-1".into(),
            comment_type: ReviewCommentType::Line,
            file: Some("src/auth.rs".into()),
            side: DiffLineSide::Modified,
            start_line: Some(12),
            end_line: Some(12),
            body: "Regular PR comment".into(),
            posted: false,
            kind: ManualCommentKind::PrComment,
            target_phase_id: None,
            created_at: now,
            updated_at: now,
        };
        db.save_manual_draft(&key, &pr_draft).unwrap();

        // Save AgentContext drafts (posted=true must be forced to false)
        let ctx_1 = ManualDraftComment {
            id: "ctx-1".into(),
            comment_type: ReviewCommentType::Line,
            file: Some("src/auth.rs".into()),
            side: DiffLineSide::Modified,
            start_line: Some(20),
            end_line: Some(24),
            body: "Check nonce reuse".into(),
            posted: true,
            kind: ManualCommentKind::AgentContext,
            target_phase_id: Some(" 020-security.md ".into()),
            created_at: now,
            updated_at: now,
        };
        let ws = db.save_manual_draft(&key, &ctx_1).unwrap();
        let saved_ctx = ws.drafts.iter().find(|d| d.id == "ctx-1").unwrap();
        assert!(saved_ctx.is_agent_context());
        assert!(!saved_ctx.posted);
        assert_eq!(saved_ctx.target_phase_id.as_deref(), Some("020-security.md"));

        // Save a flag and update its phase target in place
        let ws = db
            .toggle_pr_flag(
                &key,
                "src/auth.rs",
                Some(DiffLineSide::Modified),
                Some(30),
                Some("sha-1"),
                None,
                now,
            )
            .unwrap();
        let flag_1_id = ws.flags[0].id.clone();
        assert_eq!(ws.flags[0].target_phase_id, None);

        let ws = db
            .set_pr_flag_phase(&key, &flag_1_id, Some("020-security.md"))
            .unwrap();
        assert_eq!(
            ws.flags[0].target_phase_id.as_deref(),
            Some("020-security.md")
        );

        let summaries = db.list_pr_workspace_summaries().unwrap();
        let summary = summaries.get(&key).unwrap();
        assert_eq!(summary.manual_draft_count, 1);
        assert_eq!(summary.agent_context_count, 1);
        assert_eq!(summary.flag_count, 1);

        // Add mid-review flag and context note AFTER snapshot
        let ctx_mid = ManualDraftComment {
            id: "ctx-mid".into(),
            comment_type: ReviewCommentType::General,
            file: None,
            side: DiffLineSide::Modified,
            start_line: None,
            end_line: None,
            body: "Added mid-review".into(),
            posted: false,
            kind: ManualCommentKind::AgentContext,
            target_phase_id: None,
            created_at: now,
            updated_at: now,
        };
        db.save_manual_draft(&key, &ctx_mid).unwrap();
        let ws = db
            .toggle_pr_flag(
                &key,
                "src/lib.rs",
                None,
                None,
                Some("sha-1"),
                None,
                now,
            )
            .unwrap();
        let flag_mid_id = ws
            .flags
            .iter()
            .find(|f| f.file_path == "src/lib.rs")
            .unwrap()
            .id
            .clone();

        // Clear only snapshotted IDs (also pass pr-draft-1 to confirm comment_kind guard)
        let changed = db
            .clear_pr_agent_inputs(
                &key,
                &[flag_1_id],
                &["ctx-1".to_string(), "pr-draft-1".to_string()],
            )
            .unwrap();
        assert!(changed);

        let ws = db.get_pr_workspace(&key).unwrap();
        assert_eq!(ws.flags.len(), 1);
        assert_eq!(ws.flags[0].id, flag_mid_id);
        assert_eq!(ws.drafts.len(), 2);
        assert!(ws.drafts.iter().any(|d| d.id == "pr-draft-1"));
        assert!(ws.drafts.iter().any(|d| d.id == "ctx-mid"));
        assert!(!ws.drafts.iter().any(|d| d.id == "ctx-1"));
    }
}
