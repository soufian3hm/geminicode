use anyhow::Result;
use chrono::Utc;
use rusqlite::{params, Connection};
use serde::{Deserialize, Serialize};
use std::path::Path;
use std::sync::{Arc, Mutex};
use uuid::Uuid;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct GmailAccount {
    pub id: String,
    pub label: String,
    pub email: Option<String>,
    pub plan_tier: Option<String>,
    pub profile_dir: String,
    pub cdp_port: u16,
    pub authuser_index: u32,
    pub active_model_id: String,
    pub thinking_level: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub id: String,
    pub name: String,
    pub slug: String,
    pub folder_path: String,
    pub last_chat_id: Option<String>,
    pub stack: Option<String>,
    pub last_preview_url: Option<String>,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatSession {
    pub id: String,
    pub account_id: String,
    pub title: String,
    pub gemini_url: Option<String>,
    pub model_id: String,
    pub thinking_level: String,
    pub agent_mode: bool,
    pub workspace_dir: String,
    pub compacted_summary: Option<String>,
    pub compacted_up_to_rowid: i64,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ChatMessage {
    pub id: String,
    pub chat_id: String,
    pub role: String, // "user" | "assistant" | "tool" | "system"
    pub content: String,
    pub model_used: Option<String>,
    pub tool_meta_json: Option<String>,
    pub attachments_json: Option<String>,
    pub thinking_text: Option<String>,
    pub created_at: String,
}

#[derive(Clone)]
pub struct Database {
    conn: Arc<Mutex<Connection>>,
}

impl Database {
    pub fn open(path: &Path) -> Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = Connection::open(path)?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_schema()?;
        Ok(db)
    }

    pub fn open_in_memory() -> Result<Self> {
        let conn = Connection::open_in_memory()?;
        let db = Self {
            conn: Arc::new(Mutex::new(conn)),
        };
        db.init_schema()?;
        Ok(db)
    }

    fn init_schema(&self) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute_batch(
            "
            PRAGMA journal_mode = WAL;
            PRAGMA foreign_keys = ON;

            CREATE TABLE IF NOT EXISTS accounts (
                id TEXT PRIMARY KEY,
                label TEXT NOT NULL,
                email TEXT,
                profile_dir TEXT NOT NULL,
                cdp_port INTEGER NOT NULL UNIQUE,
                authuser_index INTEGER NOT NULL DEFAULT 0,
                active_model_id TEXT NOT NULL DEFAULT 'auto',
                thinking_level TEXT NOT NULL DEFAULT 'low',
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS app_settings (
                key TEXT PRIMARY KEY,
                value TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS chats (
                id TEXT PRIMARY KEY,
                account_id TEXT NOT NULL DEFAULT 'default',
                title TEXT NOT NULL,
                gemini_url TEXT,
                model_id TEXT NOT NULL,
                thinking_level TEXT NOT NULL,
                agent_mode INTEGER NOT NULL DEFAULT 1,
                workspace_dir TEXT NOT NULL,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS messages (
                id TEXT PRIMARY KEY,
                chat_id TEXT NOT NULL,
                role TEXT NOT NULL,
                content TEXT NOT NULL,
                model_used TEXT,
                tool_meta_json TEXT,
                created_at TEXT NOT NULL,
                FOREIGN KEY(chat_id) REFERENCES chats(id) ON DELETE CASCADE
            );

            CREATE TABLE IF NOT EXISTS healed_selectors (
                component TEXT PRIMARY KEY,
                selector TEXT NOT NULL,
                success_count INTEGER NOT NULL DEFAULT 1,
                updated_at TEXT NOT NULL
            );

            CREATE TABLE IF NOT EXISTS projects (
                id TEXT PRIMARY KEY,
                name TEXT NOT NULL,
                slug TEXT NOT NULL,
                folder_path TEXT NOT NULL UNIQUE,
                last_chat_id TEXT,
                stack TEXT,
                last_preview_url TEXT,
                created_at TEXT NOT NULL,
                updated_at TEXT NOT NULL
            );
            ",
        )?;

        // Safe migrations for existing databases
        let ensure_col = |table: &str, col: &str, decl: &str| -> Result<()> {
            let has_col: bool = {
                let mut stmt = conn.prepare(&format!("PRAGMA table_info({table})"))?;
                let cols = stmt.query_map([], |row| row.get::<_, String>(1))?;
                let found = cols.filter_map(|c| c.ok()).any(|name| name == col);
                found
            };
            if !has_col {
                conn.execute(&format!("ALTER TABLE {table} ADD COLUMN {col} {decl}"), [])?;
            }
            Ok(())
        };
        ensure_col("chats", "account_id", "TEXT NOT NULL DEFAULT 'default'")?;
        ensure_col("chats", "compacted_summary", "TEXT")?;
        ensure_col("chats", "compacted_up_to_rowid", "INTEGER NOT NULL DEFAULT 0")?;
        ensure_col("accounts", "plan_tier", "TEXT")?;
        ensure_col("messages", "attachments_json", "TEXT")?;
        ensure_col("messages", "thinking_text", "TEXT")?;

        // Seed default Gmail account if none exists yet
        let acct_count: i64 =
            conn.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0))?;
        if acct_count == 0 {
            let now = Utc::now().to_rfc3339();
            let default_port: i64 = std::env::var("GEMINICODE_CDP_PORT")
                .ok()
                .and_then(|p| p.parse().ok())
                .unwrap_or(9229);
            conn.execute(
                "INSERT INTO accounts (id, label, email, plan_tier, profile_dir, cdp_port, authuser_index, active_model_id, thinking_level, created_at, updated_at)
                 VALUES (?1, ?2, NULL, NULL, ?3, ?4, 0, 'auto', 'low', ?5, ?6)",
                params![
                    "default",
                    "Primary Gmail",
                    "chrome-trusted-profile",
                    default_port,
                    now,
                    now,
                ],
            )?;
        }

        Ok(())
    }

    pub fn list_accounts(&self) -> Result<Vec<GmailAccount>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, label, email, plan_tier, profile_dir, cdp_port, authuser_index, active_model_id, thinking_level, created_at, updated_at
             FROM accounts ORDER BY authuser_index ASC, created_at ASC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(GmailAccount {
                id: row.get(0)?,
                label: row.get(1)?,
                email: row.get(2)?,
                plan_tier: row.get(3)?,
                profile_dir: row.get(4)?,
                cdp_port: row.get::<_, i64>(5)? as u16,
                authuser_index: row.get::<_, i64>(6)? as u32,
                active_model_id: row.get(7)?,
                thinking_level: row.get(8)?,
                created_at: row.get(9)?,
                updated_at: row.get(10)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn get_account(&self, account_id: &str) -> Result<Option<GmailAccount>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, label, email, plan_tier, profile_dir, cdp_port, authuser_index, active_model_id, thinking_level, created_at, updated_at
             FROM accounts WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![account_id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(GmailAccount {
                id: row.get(0)?,
                label: row.get(1)?,
                email: row.get(2)?,
                plan_tier: row.get(3)?,
                profile_dir: row.get(4)?,
                cdp_port: row.get::<_, i64>(5)? as u16,
                authuser_index: row.get::<_, i64>(6)? as u32,
                active_model_id: row.get(7)?,
                thinking_level: row.get(8)?,
                created_at: row.get(9)?,
                updated_at: row.get(10)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn create_account(
        &self,
        label: Option<&str>,
        email: Option<&str>,
    ) -> Result<GmailAccount> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let max_port: Option<i64> =
            conn.query_row("SELECT MAX(cdp_port) FROM accounts", [], |r| r.get(0))?;
        let max_idx: Option<i64> = conn.query_row(
            "SELECT MAX(authuser_index) FROM accounts",
            [],
            |r| r.get(0),
        )?;
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0))?;

        let cdp_port = max_port.map(|p| p + 1).unwrap_or(9229).max(9230) as u16;
        let authuser_index = max_idx.map(|i| i + 1).unwrap_or(0) as u32;

        let short_id = Uuid::new_v4().simple().to_string()[..10].to_string();
        let id = format!("acct_{short_id}");
        let clean_email = email
            .map(|e| e.trim().to_string())
            .filter(|e| !e.is_empty());
        let clean_label = label
            .map(|l| l.trim().to_string())
            .filter(|l| !l.is_empty())
            .or_else(|| clean_email.clone())
            .unwrap_or_else(|| format!("Gmail Account {}", count + 1));
        let profile_dir = format!("chrome-profiles/{id}");
        let now = Utc::now().to_rfc3339();

        let acct = GmailAccount {
            id: id.clone(),
            label: clean_label,
            email: clean_email,
            plan_tier: None,
            profile_dir,
            cdp_port,
            authuser_index,
            active_model_id: "auto".to_string(),
            thinking_level: "low".to_string(),
            created_at: now.clone(),
            updated_at: now.clone(),
        };

        conn.execute(
            "INSERT INTO accounts (id, label, email, plan_tier, profile_dir, cdp_port, authuser_index, active_model_id, thinking_level, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
            params![
                acct.id,
                acct.label,
                acct.email,
                acct.plan_tier,
                acct.profile_dir,
                acct.cdp_port as i64,
                acct.authuser_index as i64,
                acct.active_model_id,
                acct.thinking_level,
                acct.created_at,
                acct.updated_at,
            ],
        )?;
        Ok(acct)
    }

    pub fn update_account_tier(&self, account_id: &str, plan_tier: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE accounts SET plan_tier = ?1, updated_at = ?2 WHERE id = ?3",
            params![plan_tier, now, account_id],
        )?;
        Ok(())
    }

    pub fn update_account_identity(
        &self,
        account_id: &str,
        email: Option<&str>,
        label: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        if let Some(em) = email {
            let trimmed = em.trim();
            if !trimmed.is_empty() {
                conn.execute(
                    "UPDATE accounts SET email = ?1, updated_at = ?2 WHERE id = ?3",
                    params![trimmed, now, account_id],
                )?;
                // Upgrade default placeholder label automatically when real email is detected
                conn.execute(
                    "UPDATE accounts SET label = ?1, updated_at = ?2
                     WHERE id = ?3 AND (label = 'Primary Gmail' OR label LIKE 'Gmail Account %')",
                    params![trimmed, now, account_id],
                )?;
            }
        }
        if let Some(lbl) = label {
            let trimmed = lbl.trim();
            if !trimmed.is_empty() {
                conn.execute(
                    "UPDATE accounts SET label = ?1, updated_at = ?2 WHERE id = ?3",
                    params![trimmed, now, account_id],
                )?;
            }
        }
        Ok(())
    }

    pub fn update_account_preferences(
        &self,
        account_id: &str,
        active_model_id: Option<&str>,
        thinking_level: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        if let Some(m) = active_model_id {
            conn.execute(
                "UPDATE accounts SET active_model_id = ?1, updated_at = ?2 WHERE id = ?3",
                params![m, now, account_id],
            )?;
        }
        if let Some(t) = thinking_level {
            conn.execute(
                "UPDATE accounts SET thinking_level = ?1, updated_at = ?2 WHERE id = ?3",
                params![t, now, account_id],
            )?;
        }
        Ok(())
    }

    pub fn delete_account(&self, account_id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let count: i64 = conn.query_row("SELECT COUNT(*) FROM accounts", [], |r| r.get(0))?;
        if count <= 1 {
            anyhow::bail!("Cannot delete the last remaining Gmail account");
        }
        conn.execute("DELETE FROM chats WHERE account_id = ?1", params![account_id])?;
        conn.execute("DELETE FROM accounts WHERE id = ?1", params![account_id])?;
        Ok(())
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<String>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare("SELECT value FROM app_settings WHERE key = ?1")?;
        let mut rows = stmt.query(params![key])?;
        if let Some(row) = rows.next()? {
            Ok(Some(row.get(0)?))
        } else {
            Ok(None)
        }
    }

    pub fn set_setting(&self, key: &str, value: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO app_settings (key, value) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![key, value],
        )?;
        Ok(())
    }

    pub fn create_chat(
        &self,
        title: &str,
        model_id: &str,
        thinking_level: &str,
        agent_mode: bool,
        workspace_dir: &str,
    ) -> Result<ChatSession> {
        self.create_chat_for_account(
            "default",
            title,
            model_id,
            thinking_level,
            agent_mode,
            workspace_dir,
        )
    }

    pub fn upsert_project(
        &self,
        name: &str,
        slug: &str,
        folder_path: &str,
        last_chat_id: Option<&str>,
        stack: Option<&str>,
        last_preview_url: Option<&str>,
    ) -> Result<ProjectRecord> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        let existing_id: Option<String> = conn
            .query_row(
                "SELECT id FROM projects WHERE folder_path = ?1",
                params![folder_path],
                |r| r.get(0),
            )
            .ok();
        let id = existing_id.unwrap_or_else(|| format!("proj_{}", &Uuid::new_v4().simple().to_string()[..10]));
        conn.execute(
            "INSERT INTO projects (id, name, slug, folder_path, last_chat_id, stack, last_preview_url, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
             ON CONFLICT(folder_path) DO UPDATE SET
               name = COALESCE(?2, projects.name),
               last_chat_id = COALESCE(?5, projects.last_chat_id),
               stack = COALESCE(?6, projects.stack),
               last_preview_url = COALESCE(?7, projects.last_preview_url),
               updated_at = ?9",
            params![id, name, slug, folder_path, last_chat_id, stack, last_preview_url, now, now],
        )?;
        let rec = conn.query_row(
            "SELECT id, name, slug, folder_path, last_chat_id, stack, last_preview_url, created_at, updated_at
             FROM projects WHERE folder_path = ?1",
            params![folder_path],
            |r| {
                Ok(ProjectRecord {
                    id: r.get(0)?,
                    name: r.get(1)?,
                    slug: r.get(2)?,
                    folder_path: r.get(3)?,
                    last_chat_id: r.get(4)?,
                    stack: r.get(5)?,
                    last_preview_url: r.get(6)?,
                    created_at: r.get(7)?,
                    updated_at: r.get(8)?,
                })
            },
        )?;
        Ok(rec)
    }

    pub fn list_projects(&self) -> Result<Vec<ProjectRecord>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, name, slug, folder_path, last_chat_id, stack, last_preview_url, created_at, updated_at
             FROM projects ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |r| {
            Ok(ProjectRecord {
                id: r.get(0)?,
                name: r.get(1)?,
                slug: r.get(2)?,
                folder_path: r.get(3)?,
                last_chat_id: r.get(4)?,
                stack: r.get(5)?,
                last_preview_url: r.get(6)?,
                created_at: r.get(7)?,
                updated_at: r.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn create_chat_for_account(
        &self,
        account_id: &str,
        title: &str,
        model_id: &str,
        thinking_level: &str,
        agent_mode: bool,
        workspace_dir: &str,
    ) -> Result<ChatSession> {
        let id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let session = ChatSession {
            id: id.clone(),
            account_id: account_id.to_string(),
            title: title.to_string(),
            gemini_url: None,
            model_id: model_id.to_string(),
            thinking_level: thinking_level.to_string(),
            agent_mode,
            workspace_dir: workspace_dir.to_string(),
            compacted_summary: None,
            compacted_up_to_rowid: 0,
            created_at: now.clone(),
            updated_at: now.clone(),
        };

        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO chats (id, account_id, title, gemini_url, model_id, thinking_level, agent_mode, workspace_dir, compacted_summary, compacted_up_to_rowid, created_at, updated_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, NULL, 0, ?9, ?10)",
            params![
                session.id,
                session.account_id,
                session.title,
                session.gemini_url,
                session.model_id,
                session.thinking_level,
                if session.agent_mode { 1 } else { 0 },
                session.workspace_dir,
                session.created_at,
                session.updated_at,
            ],
        )?;
        Ok(session)
    }

    pub fn list_chats(&self) -> Result<Vec<ChatSession>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, account_id, title, gemini_url, model_id, thinking_level, agent_mode, workspace_dir, compacted_summary, compacted_up_to_rowid, created_at, updated_at
             FROM chats ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map([], |row| {
            Ok(ChatSession {
                id: row.get(0)?,
                account_id: row.get(1)?,
                title: row.get(2)?,
                gemini_url: row.get(3)?,
                model_id: row.get(4)?,
                thinking_level: row.get(5)?,
                agent_mode: row.get::<_, i64>(6)? != 0,
                workspace_dir: row.get(7)?,
                compacted_summary: row.get(8)?,
                compacted_up_to_rowid: row.get::<_, Option<i64>>(9)?.unwrap_or(0),
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
            })
        })?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn list_chats_for_account(&self, account_id: &str) -> Result<Vec<ChatSession>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, account_id, title, gemini_url, model_id, thinking_level, agent_mode, workspace_dir, compacted_summary, compacted_up_to_rowid, created_at, updated_at
             FROM chats WHERE account_id = ?1 ORDER BY updated_at DESC",
        )?;
        let rows = stmt.query_map(params![account_id], |row| {
            Ok(ChatSession {
                id: row.get(0)?,
                account_id: row.get(1)?,
                title: row.get(2)?,
                gemini_url: row.get(3)?,
                model_id: row.get(4)?,
                thinking_level: row.get(5)?,
                agent_mode: row.get::<_, i64>(6)? != 0,
                workspace_dir: row.get(7)?,
                compacted_summary: row.get(8)?,
                compacted_up_to_rowid: row.get::<_, Option<i64>>(9)?.unwrap_or(0),
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
            })
        })?;

        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn find_latest_chat_for_workspace(
        &self,
        account_id: &str,
        workspace_dir: &str,
    ) -> Result<Option<ChatSession>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, account_id, title, gemini_url, model_id, thinking_level, agent_mode, workspace_dir, compacted_summary, compacted_up_to_rowid, created_at, updated_at
             FROM chats WHERE account_id = ?1 AND workspace_dir = ?2 ORDER BY updated_at DESC LIMIT 1",
        )?;
        let mut rows = stmt.query(params![account_id, workspace_dir])?;
        if let Some(row) = rows.next()? {
            Ok(Some(ChatSession {
                id: row.get(0)?,
                account_id: row.get(1)?,
                title: row.get(2)?,
                gemini_url: row.get(3)?,
                model_id: row.get(4)?,
                thinking_level: row.get(5)?,
                agent_mode: row.get::<_, i64>(6)? != 0,
                workspace_dir: row.get(7)?,
                compacted_summary: row.get(8)?,
                compacted_up_to_rowid: row.get::<_, Option<i64>>(9)?.unwrap_or(0),
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn get_chat(&self, chat_id: &str) -> Result<Option<ChatSession>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, account_id, title, gemini_url, model_id, thinking_level, agent_mode, workspace_dir, compacted_summary, compacted_up_to_rowid, created_at, updated_at
             FROM chats WHERE id = ?1",
        )?;
        let mut rows = stmt.query(params![chat_id])?;
        if let Some(row) = rows.next()? {
            Ok(Some(ChatSession {
                id: row.get(0)?,
                account_id: row.get(1)?,
                title: row.get(2)?,
                gemini_url: row.get(3)?,
                model_id: row.get(4)?,
                thinking_level: row.get(5)?,
                agent_mode: row.get::<_, i64>(6)? != 0,
                workspace_dir: row.get(7)?,
                compacted_summary: row.get(8)?,
                compacted_up_to_rowid: row.get::<_, Option<i64>>(9)?.unwrap_or(0),
                created_at: row.get(10)?,
                updated_at: row.get(11)?,
            }))
        } else {
            Ok(None)
        }
    }

    pub fn update_chat_workspace(&self, chat_id: &str, workspace_dir: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE chats SET workspace_dir = ?1, updated_at = ?2 WHERE id = ?3",
            params![workspace_dir, now, chat_id],
        )?;
        Ok(())
    }

    /// Saves a structured compaction summary for the chat and clears `gemini_url` so the next turn
    /// starts a crisp, fast Gemini thread seeded with the compacted state — while keeping the SAME `chat_id`!
    pub fn save_chat_compaction(&self, chat_id: &str, summary: &str) -> Result<i64> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        let max_rowid: i64 = conn
            .query_row(
                "SELECT COALESCE(MAX(rowid), 0) FROM messages WHERE chat_id = ?1",
                params![chat_id],
                |r| r.get(0),
            )
            .unwrap_or(0);
        conn.execute(
            "UPDATE chats SET compacted_summary = ?1, compacted_up_to_rowid = ?2, gemini_url = NULL, updated_at = ?3 WHERE id = ?4",
            params![summary, max_rowid, now, chat_id],
        )?;
        Ok(max_rowid)
    }

    pub fn list_messages_after_rowid(&self, chat_id: &str, after_rowid: i64) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, role, content, model_used, tool_meta_json, attachments_json, thinking_text, created_at
             FROM messages WHERE chat_id = ?1 AND rowid > ?2 ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map(params![chat_id, after_rowid], |row| {
            Ok(ChatMessage {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                role: row.get(2)?,
                content: row.get(3)?,
                model_used: row.get(4)?,
                tool_meta_json: row.get(5)?,
                attachments_json: row.get(6)?,
                thinking_text: row.get(7)?,
                created_at: row.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    pub fn update_chat_meta(
        &self,
        chat_id: &str,
        title: Option<&str>,
        gemini_url: Option<&str>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        if let Some(t) = title {
            conn.execute(
                "UPDATE chats SET title = ?1, updated_at = ?2 WHERE id = ?3",
                params![t, now, chat_id],
            )?;
        }
        if let Some(url) = gemini_url {
            conn.execute(
                "UPDATE chats SET gemini_url = ?1, updated_at = ?2 WHERE id = ?3",
                params![url, now, chat_id],
            )?;
        }
        Ok(())
    }

    pub fn update_chat_account_and_url(
        &self,
        chat_id: &str,
        account_id: Option<&str>,
        gemini_url: Option<Option<&str>>,
    ) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        if let Some(acct) = account_id {
            conn.execute(
                "UPDATE chats SET account_id = ?1, updated_at = ?2 WHERE id = ?3",
                params![acct, now, chat_id],
            )?;
        }
        if let Some(url_opt) = gemini_url {
            conn.execute(
                "UPDATE chats SET gemini_url = ?1, updated_at = ?2 WHERE id = ?3",
                params![url_opt, now, chat_id],
            )?;
        }
        Ok(())
    }

    pub fn delete_chat(&self, chat_id: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute("DELETE FROM chats WHERE id = ?1", params![chat_id])?;
        Ok(())
    }

    pub fn add_message(
        &self,
        chat_id: &str,
        role: &str,
        content: &str,
        model_used: Option<&str>,
        tool_meta_json: Option<&str>,
    ) -> Result<ChatMessage> {
        self.add_message_full(chat_id, role, content, model_used, tool_meta_json, None, None)
    }

    pub fn add_message_full(
        &self,
        chat_id: &str,
        role: &str,
        content: &str,
        model_used: Option<&str>,
        tool_meta_json: Option<&str>,
        attachments_json: Option<&str>,
        thinking_text: Option<&str>,
    ) -> Result<ChatMessage> {
        let id = Uuid::new_v4().to_string();
        let now = Utc::now().to_rfc3339();
        let msg = ChatMessage {
            id: id.clone(),
            chat_id: chat_id.to_string(),
            role: role.to_string(),
            content: content.to_string(),
            model_used: model_used.map(|s| s.to_string()),
            tool_meta_json: tool_meta_json.map(|s| s.to_string()),
            attachments_json: attachments_json.map(|s| s.to_string()),
            thinking_text: thinking_text.map(|s| s.to_string()),
            created_at: now.clone(),
        };

        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO messages (id, chat_id, role, content, model_used, tool_meta_json, attachments_json, thinking_text, created_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            params![
                msg.id,
                msg.chat_id,
                msg.role,
                msg.content,
                msg.model_used,
                msg.tool_meta_json,
                msg.attachments_json,
                msg.thinking_text,
                msg.created_at,
            ],
        )?;
        conn.execute(
            "UPDATE chats SET updated_at = ?1 WHERE id = ?2",
            params![now, chat_id],
        )?;
        Ok(msg)
    }

    pub fn list_messages(&self, chat_id: &str) -> Result<Vec<ChatMessage>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt = conn.prepare(
            "SELECT id, chat_id, role, content, model_used, tool_meta_json, attachments_json, thinking_text, created_at
             FROM messages WHERE chat_id = ?1 ORDER BY rowid ASC",
        )?;
        let rows = stmt.query_map(params![chat_id], |row| {
            Ok(ChatMessage {
                id: row.get(0)?,
                chat_id: row.get(1)?,
                role: row.get(2)?,
                content: row.get(3)?,
                model_used: row.get(4)?,
                tool_meta_json: row.get(5)?,
                attachments_json: row.get(6)?,
                thinking_text: row.get(7)?,
                created_at: row.get(8)?,
            })
        })?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }

    /// Deletes the specified message and every message added after it in the chat (by rowid order).
    pub fn delete_messages_from_id(&self, chat_id: &str, from_message_id: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let target_rowid: Option<i64> = conn
            .query_row(
                "SELECT rowid FROM messages WHERE id = ?1 AND chat_id = ?2",
                params![from_message_id, chat_id],
                |r| r.get(0),
            )
            .ok();
        let Some(rid) = target_rowid else {
            return Ok(0);
        };
        let deleted = conn.execute(
            "DELETE FROM messages WHERE chat_id = ?1 AND rowid >= ?2",
            params![chat_id, rid],
        )?;
        Ok(deleted)
    }

    /// Deletes all messages strictly AFTER the specified message (keeping the target message intact).
    pub fn delete_messages_after_id(&self, chat_id: &str, after_message_id: &str) -> Result<usize> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let target_rowid: Option<i64> = conn
            .query_row(
                "SELECT rowid FROM messages WHERE id = ?1 AND chat_id = ?2",
                params![after_message_id, chat_id],
                |r| r.get(0),
            )
            .ok();
        let Some(rid) = target_rowid else {
            return Ok(0);
        };
        let deleted = conn.execute(
            "DELETE FROM messages WHERE chat_id = ?1 AND rowid > ?2",
            params![chat_id, rid],
        )?;
        Ok(deleted)
    }

    pub fn update_message_content(&self, message_id: &str, content: &str) -> Result<()> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "UPDATE messages SET content = ?1 WHERE id = ?2",
            params![content, message_id],
        )?;
        Ok(())
    }

    pub fn save_healed_selector(&self, component: &str, selector: &str) -> Result<()> {
        let now = Utc::now().to_rfc3339();
        let conn = self.conn.lock().expect("db mutex poisoned");
        conn.execute(
            "INSERT INTO healed_selectors (component, selector, success_count, updated_at)
             VALUES (?1, ?2, 1, ?3)
             ON CONFLICT(component) DO UPDATE SET
               selector = excluded.selector,
               success_count = healed_selectors.success_count + 1,
               updated_at = excluded.updated_at",
            params![component, selector, now],
        )?;
        Ok(())
    }

    pub fn load_healed_selectors(&self) -> Result<Vec<(String, String)>> {
        let conn = self.conn.lock().expect("db mutex poisoned");
        let mut stmt =
            conn.prepare("SELECT component, selector FROM healed_selectors")?;
        let rows = stmt.query_map([], |r| Ok((r.get(0)?, r.get(1)?)))?;
        let mut out = Vec::new();
        for r in rows {
            out.push(r?);
        }
        Ok(out)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_chat_and_message_lifecycle() {
        let db = Database::open_in_memory().unwrap();
        let chat = db
            .create_chat("Refactor Rust parser", "4-neon", "High", true, "/tmp/proj")
            .unwrap();
        assert_eq!(chat.title, "Refactor Rust parser");

        db.add_message(&chat.id, "user", "Fix main.rs", None, None)
            .unwrap();
        db.add_message(
            &chat.id,
            "assistant",
            "Done!",
            Some("4-neon"),
            None,
        )
        .unwrap();

        let msgs = db.list_messages(&chat.id).unwrap();
        assert_eq!(msgs.len(), 2);
        assert_eq!(msgs[0].role, "user");
        assert_eq!(msgs[1].model_used.as_deref(), Some("4-neon"));

        db.save_healed_selector("composer_input", "rich-textarea .ql-editor")
            .unwrap();
        let healed = db.load_healed_selectors().unwrap();
        assert_eq!(healed.len(), 1);
        assert_eq!(healed[0].1, "rich-textarea .ql-editor");
    }

    #[test]
    fn test_multi_gmail_accounts_and_scoped_chats() {
        let db = Database::open_in_memory().unwrap();
        let initial = db.list_accounts().unwrap();
        assert_eq!(initial.len(), 1);
        assert_eq!(initial[0].id, "default");

        // Cannot delete last account
        assert!(db.delete_account("default").is_err());

        // Add second Gmail account
        let acct2 = db
            .create_account(Some("Work"), Some("work@gmail.com"))
            .unwrap();
        assert_ne!(acct2.cdp_port, initial[0].cdp_port);
        assert_eq!(acct2.authuser_index, 1);
        assert_eq!(acct2.email.as_deref(), Some("work@gmail.com"));

        // Auto-upgrade default account label when email is detected
        db.update_account_identity("default", Some("personal@gmail.com"), None)
            .unwrap();
        let updated_default = db.get_account("default").unwrap().unwrap();
        assert_eq!(updated_default.label, "personal@gmail.com");

        // Chats stay scoped per Gmail account
        db.create_chat_for_account("default", "Personal chat", "auto", "Low", true, "/tmp")
            .unwrap();
        db.create_chat_for_account(&acct2.id, "Work chat", "4-neon", "High", true, "/tmp")
            .unwrap();

        assert_eq!(db.list_chats_for_account("default").unwrap().len(), 1);
        assert_eq!(db.list_chats_for_account(&acct2.id).unwrap().len(), 1);

        // Deleting second account succeeds and removes its chats
        db.delete_account(&acct2.id).unwrap();
        assert_eq!(db.list_accounts().unwrap().len(), 1);
        assert_eq!(db.list_chats_for_account(&acct2.id).unwrap().len(), 0);
    }
}
