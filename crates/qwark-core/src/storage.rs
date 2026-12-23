use std::{
    env, fs,
    path::{Path, PathBuf},
    sync::{Arc, Mutex},
};

use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use thiserror::Error;
use uuid::Uuid;

use crate::{
    file_security::{restrict_directory_permissions, restrict_file_permissions},
    resource_manager::ResourceVector,
};

const SCHEMA_VERSION: i64 = 4;

#[derive(Debug, Error)]
pub enum StorageError {
    #[error("storage I/O failed: {0}")]
    Io(#[from] std::io::Error),
    #[error("SQLite operation failed: {0}")]
    Database(#[from] rusqlite::Error),
    #[error(
        "unsupported database schema version {found}; maximum supported version is {supported}"
    )]
    UnsupportedSchema { found: i64, supported: i64 },
    #[error("storage connection lock is poisoned")]
    LockPoisoned,
    #[error("invalid storage input: {0}")]
    InvalidInput(&'static str),
    #[error("no supported per-user data directory could be resolved")]
    DataDirectoryUnavailable,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AppPaths {
    pub root: PathBuf,
    pub database: PathBuf,
    pub models: PathBuf,
    pub logs: PathBuf,
    pub cache: PathBuf,
}

impl AppPaths {
    /// Resolve a stable per-user data directory without depending on the
    /// process working directory.
    pub fn resolve() -> Result<Self, StorageError> {
        let base = if cfg!(target_os = "windows") {
            env::var_os("LOCALAPPDATA").map(PathBuf::from)
        } else if cfg!(target_os = "macos") {
            env::var_os("HOME").map(|home| {
                PathBuf::from(home)
                    .join("Library")
                    .join("Application Support")
            })
        } else {
            env::var_os("XDG_DATA_HOME").map(PathBuf::from).or_else(|| {
                env::var_os("HOME").map(|home| PathBuf::from(home).join(".local").join("share"))
            })
        }
        .ok_or(StorageError::DataDirectoryUnavailable)?;
        if !base.is_absolute() {
            return Err(StorageError::DataDirectoryUnavailable);
        }

        Self::under(base.join("local-ai-platform"))
    }

    /// Build the application directory layout under an explicit root.
    /// This is useful for tests and portable deployments.
    pub fn under(root: impl Into<PathBuf>) -> Result<Self, StorageError> {
        let root = root.into();
        if !root.is_absolute() {
            return Err(StorageError::InvalidInput(
                "application data root must be an absolute path",
            ));
        }
        fs::create_dir_all(&root)?;
        if fs::symlink_metadata(&root)?.file_type().is_symlink() {
            return Err(StorageError::InvalidInput(
                "application data root must not be a symlink",
            ));
        }
        let root = fs::canonicalize(root)?;
        restrict_directory_permissions(&root)?;

        let paths = Self {
            database: root.join("state.sqlite3"),
            models: root.join("models"),
            logs: root.join("logs"),
            cache: root.join("cache"),
            root,
        };
        for directory in [&paths.models, &paths.logs, &paths.cache] {
            fs::create_dir_all(directory)?;
            let metadata = fs::symlink_metadata(directory)?;
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(StorageError::InvalidInput(
                    "application data subdirectories must be real directories",
                ));
            }
            let canonical = fs::canonicalize(directory)?;
            if !canonical.starts_with(&paths.root) {
                return Err(StorageError::InvalidInput(
                    "application data subdirectory escaped the data root",
                ));
            }
            restrict_directory_permissions(directory)?;
        }
        Ok(paths)
    }
}

#[derive(Clone)]
pub struct AppStorage {
    connection: Arc<Mutex<Connection>>,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ManagedContainerRecord {
    pub container_id: String,
    pub component_id: String,
    pub model_id: Option<String>,
    pub resources: ResourceVector,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct PendingContainerCreation {
    pub approval_id: String,
    pub component_id: String,
    pub model_id: Option<String>,
    pub resources: ResourceVector,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct ModelRecord {
    pub id: String,
    pub name: String,
    pub format: String,
    /// Relative to the managed models directory, never an arbitrary host path.
    pub relative_path: String,
    pub size_bytes: u64,
    pub sha256: Option<String>,
    pub license: Option<String>,
    pub created_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Conversation {
    pub id: String,
    pub title: String,
    pub created_at: String,
    pub updated_at: String,
}

#[derive(Clone, Debug, Serialize, Deserialize, PartialEq, Eq)]
pub struct Message {
    pub id: String,
    pub conversation_id: String,
    pub sequence: u64,
    pub role: String,
    pub content: String,
    pub created_at: String,
}

impl AppStorage {
    pub fn open(paths: &AppPaths) -> Result<Self, StorageError> {
        // The application directory is private on Unix. Reject a pre-existing
        // database symlink before SQLite opens it; model-file operations will
        // apply stricter canonical-root checks when that subsystem is added.
        if let Ok(metadata) = fs::symlink_metadata(&paths.database)
            && (metadata.file_type().is_symlink() || !metadata.is_file())
        {
            return Err(StorageError::InvalidInput(
                "database path must be a regular file, not a symlink or special file",
            ));
        }

        let connection = Connection::open(&paths.database)?;
        restrict_file_permissions(&paths.database)?;
        connection.busy_timeout(std::time::Duration::from_secs(5))?;
        connection.execute_batch(
            "PRAGMA foreign_keys = ON;
             PRAGMA journal_mode = WAL;
             PRAGMA synchronous = FULL;",
        )?;
        migrate(&connection)?;

        Ok(Self {
            connection: Arc::new(Mutex::new(connection)),
        })
    }

    pub fn create_conversation(&self, title: &str) -> Result<Conversation, StorageError> {
        let title = validate_text(title, 256, "conversation title")?;
        let id = Uuid::new_v4().to_string();
        let connection = self.lock()?;
        connection.execute(
            "INSERT INTO conversations (id, title) VALUES (?1, ?2)",
            params![id, title],
        )?;
        get_conversation(&connection, &id)?.ok_or(StorageError::InvalidInput(
            "created conversation could not be read back",
        ))
    }

    /// Creates a conversation owned by `username`.
    pub fn create_conversation_owned_by(
        &self,
        username: &str,
        title: &str,
    ) -> Result<Conversation, StorageError> {
        let title = validate_text(title, 256, "conversation title")?;
        let id = Uuid::new_v4().to_string();
        let connection = self.lock()?;
        connection.execute(
            "INSERT INTO conversations (id, title, owner) VALUES (?1, ?2, ?3)",
            params![id, title, username],
        )?;
        get_conversation(&connection, &id)?.ok_or(StorageError::InvalidInput(
            "created conversation could not be read back",
        ))
    }

    /// Removes every conversation owned by a deleted member account.
    pub fn delete_conversations_owned_by(&self, username: &str) -> Result<usize, StorageError> {
        let connection = self.lock()?;
        Ok(connection.execute("DELETE FROM conversations WHERE owner = ?1", [username])?)
    }

    /// Lists conversations visible to a user. The owner account also sees
    /// conversations created before multi-user support (NULL owner).
    pub fn list_conversations_visible_to(
        &self,
        username: &str,
        is_owner: bool,
    ) -> Result<Vec<Conversation>, StorageError> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT id, title, created_at, updated_at
             FROM conversations
             WHERE owner = ?1 OR (?2 AND owner IS NULL)
             ORDER BY updated_at DESC, id ASC",
        )?;
        let rows = statement.query_map(params![username, is_owner], map_conversation)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    /// True when the conversation exists and belongs to the user (or is a
    /// legacy conversation and the user is the owner account).
    pub fn conversation_visible_to(
        &self,
        id: &str,
        username: &str,
        is_owner: bool,
    ) -> Result<bool, StorageError> {
        let connection = self.lock()?;
        let visible: bool = connection.query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations
             WHERE id = ?1 AND (owner = ?2 OR (?3 AND owner IS NULL)))",
            params![id, username, is_owner],
            |row| row.get(0),
        )?;
        Ok(visible)
    }

    pub fn list_conversations(&self) -> Result<Vec<Conversation>, StorageError> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT id, title, created_at, updated_at
             FROM conversations ORDER BY updated_at DESC, id ASC",
        )?;
        let rows = statement.query_map([], map_conversation)?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn get_conversation_metadata(
        &self,
        id: &str,
    ) -> Result<Option<Conversation>, StorageError> {
        let connection = self.lock()?;
        Ok(get_conversation(&connection, id)?)
    }

    pub fn get_recent_messages(
        &self,
        conversation_id: &str,
        max_messages: usize,
        max_bytes: usize,
    ) -> Result<Vec<Message>, StorageError> {
        if max_messages == 0 || max_bytes == 0 {
            return Ok(Vec::new());
        }
        let limit = i64::try_from(max_messages).unwrap_or(i64::MAX);
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT id, conversation_id, sequence, role, content, created_at
             FROM messages
             WHERE conversation_id = ?1
             ORDER BY sequence DESC
             LIMIT ?2",
        )?;
        let mut rows = statement.query(params![conversation_id, limit])?;
        let mut messages = Vec::with_capacity(max_messages.min(64));
        let mut bytes = 0usize;
        while let Some(row) = rows.next()? {
            let message = map_message(row)?;
            let next_bytes = bytes.saturating_add(message.content.len());
            if next_bytes > max_bytes {
                break;
            }
            bytes = next_bytes;
            messages.push(message);
        }
        messages.reverse();
        Ok(messages)
    }

    pub fn get_model(&self, id: &str) -> Result<Option<ModelRecord>, StorageError> {
        let connection = self.lock()?;
        connection
            .query_row(
                "SELECT id, name, format, relative_path, size_bytes, sha256, license, created_at
                 FROM models WHERE id = ?1",
                [id],
                |row| {
                    let size: i64 = row.get(4)?;
                    Ok(ModelRecord {
                        id: row.get(0)?,
                        name: row.get(1)?,
                        format: row.get(2)?,
                        relative_path: row.get(3)?,
                        size_bytes: u64::try_from(size).unwrap_or_default(),
                        sha256: row.get(5)?,
                        license: row.get(6)?,
                        created_at: row.get(7)?,
                    })
                },
            )
            .optional()
            .map_err(Into::into)
    }

    pub fn get_conversation(
        &self,
        id: &str,
    ) -> Result<Option<(Conversation, Vec<Message>)>, StorageError> {
        let connection = self.lock()?;
        let Some(conversation) = get_conversation(&connection, id)? else {
            return Ok(None);
        };
        let mut statement = connection.prepare(
            "SELECT id, conversation_id, sequence, role, content, created_at
             FROM messages WHERE conversation_id = ?1 ORDER BY sequence ASC",
        )?;
        let rows = statement.query_map([id], map_message)?;
        let messages = rows.collect::<Result<Vec<_>, _>>()?;
        Ok(Some((conversation, messages)))
    }

    pub fn rename_conversation(&self, id: &str, title: &str) -> Result<bool, StorageError> {
        let title = validate_text(title, 256, "conversation title")?;
        let connection = self.lock()?;
        let changed = connection.execute(
            "UPDATE conversations
             SET title = ?2, updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = ?1",
            params![id, title],
        )?;
        Ok(changed == 1)
    }

    pub fn delete_conversation(&self, id: &str) -> Result<bool, StorageError> {
        let connection = self.lock()?;
        let changed = connection.execute("DELETE FROM conversations WHERE id = ?1", [id])?;
        Ok(changed == 1)
    }

    pub fn append_message(
        &self,
        conversation_id: &str,
        role: &str,
        content: &str,
    ) -> Result<Message, StorageError> {
        if !matches!(role, "system" | "user" | "assistant") {
            return Err(StorageError::InvalidInput("unsupported message role"));
        }
        let content = validate_content(content, 1_000_000)?;
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        let exists: bool = transaction.query_row(
            "SELECT EXISTS(SELECT 1 FROM conversations WHERE id = ?1)",
            [conversation_id],
            |row| row.get(0),
        )?;
        if !exists {
            return Err(StorageError::InvalidInput("conversation does not exist"));
        }
        let sequence: i64 = transaction.query_row(
            "SELECT COALESCE(MAX(sequence), 0) + 1
             FROM messages WHERE conversation_id = ?1",
            [conversation_id],
            |row| row.get(0),
        )?;
        let id = Uuid::new_v4().to_string();
        transaction.execute(
            "INSERT INTO messages (id, conversation_id, sequence, role, content)
             VALUES (?1, ?2, ?3, ?4, ?5)",
            params![id, conversation_id, sequence, role, content],
        )?;
        transaction.execute(
            "UPDATE conversations
             SET updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')
             WHERE id = ?1",
            [conversation_id],
        )?;
        let message = transaction.query_row(
            "SELECT id, conversation_id, sequence, role, content, created_at
             FROM messages WHERE id = ?1",
            [&id],
            map_message,
        )?;
        transaction.commit()?;
        Ok(message)
    }

    pub fn upsert_model(&self, model: &ModelRecord) -> Result<(), StorageError> {
        validate_text(&model.id, 128, "model id")?;
        validate_text(&model.name, 256, "model name")?;
        validate_text(&model.format, 32, "model format")?;
        validate_relative_model_path(&model.relative_path)?;
        let size = i64::try_from(model.size_bytes)
            .map_err(|_| StorageError::InvalidInput("model size exceeds SQLite integer range"))?;
        let connection = self.lock()?;
        connection.execute(
            "INSERT INTO models
                (id, name, format, relative_path, size_bytes, sha256, license)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
             ON CONFLICT(id) DO UPDATE SET
                name = excluded.name,
                format = excluded.format,
                relative_path = excluded.relative_path,
                size_bytes = excluded.size_bytes,
                sha256 = excluded.sha256,
                license = excluded.license",
            params![
                model.id,
                model.name,
                model.format,
                model.relative_path,
                size,
                model.sha256,
                model.license
            ],
        )?;
        Ok(())
    }

    pub fn list_models(&self) -> Result<Vec<ModelRecord>, StorageError> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT id, name, format, relative_path, size_bytes, sha256, license, created_at
             FROM models ORDER BY name COLLATE NOCASE ASC, id ASC",
        )?;
        let rows = statement.query_map([], |row| {
            let size: i64 = row.get(4)?;
            Ok(ModelRecord {
                id: row.get(0)?,
                name: row.get(1)?,
                format: row.get(2)?,
                relative_path: row.get(3)?,
                size_bytes: u64::try_from(size).unwrap_or_default(),
                sha256: row.get(5)?,
                license: row.get(6)?,
                created_at: row.get(7)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn delete_model(&self, id: &str) -> Result<bool, StorageError> {
        let connection = self.lock()?;
        let changed = connection.execute("DELETE FROM models WHERE id = ?1", [id])?;
        Ok(changed == 1)
    }

    pub fn get_setting(&self, key: &str) -> Result<Option<serde_json::Value>, StorageError> {
        let connection = self.lock()?;
        let value: Option<String> = connection
            .query_row(
                "SELECT value_json FROM settings WHERE key = ?1",
                [key],
                |row| row.get(0),
            )
            .optional()?;
        value
            .map(|json| {
                serde_json::from_str(&json)
                    .map_err(|_| StorageError::InvalidInput("stored setting contains invalid JSON"))
            })
            .transpose()
    }

    pub fn set_setting(&self, key: &str, value: &serde_json::Value) -> Result<(), StorageError> {
        validate_text(key, 128, "setting key")?;
        let json = serde_json::to_string(value)
            .map_err(|_| StorageError::InvalidInput("setting value cannot be serialized"))?;
        if json.len() > 64 * 1024 {
            return Err(StorageError::InvalidInput("setting value exceeds 64 KiB"));
        }
        let connection = self.lock()?;
        connection.execute(
            "INSERT INTO settings (key, value_json) VALUES (?1, ?2)
             ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                updated_at = strftime('%Y-%m-%dT%H:%M:%fZ', 'now')",
            params![key, json],
        )?;
        Ok(())
    }

    /// Persist the ownership and resource reservation associated with a managed container.
    pub fn upsert_managed_container(
        &self,
        record: &ManagedContainerRecord,
    ) -> Result<(), StorageError> {
        validate_container_id(&record.container_id)?;
        validate_text(&record.component_id, 128, "component ID")?;
        if let Some(model_id) = &record.model_id {
            validate_text(model_id, 128, "model ID")?;
        }
        if !record.resources.is_valid_request() {
            return Err(StorageError::InvalidInput(
                "container resources are outside the supported limits",
            ));
        }
        let resources_json = serde_json::to_string(&record.resources)
            .map_err(|_| StorageError::InvalidInput("container resources cannot be serialized"))?;
        let connection = self.lock()?;
        connection.execute(
            "INSERT INTO managed_containers
                (container_id, component_id, model_id, resources_json, created_at)
             VALUES (?1, ?2, ?3, ?4, COALESCE(NULLIF(?5, ''), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')))
             ON CONFLICT(container_id) DO UPDATE SET
                component_id = excluded.component_id,
                model_id = excluded.model_id,
                resources_json = excluded.resources_json",
            params![record.container_id, record.component_id, record.model_id, resources_json, record.created_at],
        )?;
        Ok(())
    }

    /// Persist the intent before asking Docker to create a container. The
    /// approval label lets startup reconciliation recover a container if the
    /// Core exits after Docker succeeds but before its container ID is stored.
    pub fn upsert_pending_container_creation(
        &self,
        pending: &PendingContainerCreation,
    ) -> Result<(), StorageError> {
        validate_approval_id(&pending.approval_id)?;
        validate_text(&pending.component_id, 128, "component ID")?;
        if let Some(model_id) = &pending.model_id {
            validate_text(model_id, 128, "model ID")?;
        }
        if !pending.resources.is_valid_request() {
            return Err(StorageError::InvalidInput(
                "container resources are outside the supported limits",
            ));
        }
        let resources_json = serde_json::to_string(&pending.resources)
            .map_err(|_| StorageError::InvalidInput("container resources cannot be serialized"))?;
        let connection = self.lock()?;
        connection.execute(
            "INSERT INTO pending_container_creations
                (approval_id, component_id, model_id, resources_json)
             VALUES (?1, ?2, ?3, ?4)
             ON CONFLICT(approval_id) DO UPDATE SET
                component_id = excluded.component_id,
                model_id = excluded.model_id,
                resources_json = excluded.resources_json",
            params![
                pending.approval_id,
                pending.component_id,
                pending.model_id,
                resources_json
            ],
        )?;
        Ok(())
    }

    pub fn list_pending_container_creations(
        &self,
    ) -> Result<Vec<PendingContainerCreation>, StorageError> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT approval_id, component_id, model_id, resources_json
             FROM pending_container_creations ORDER BY created_at ASC, approval_id ASC",
        )?;
        let rows = statement.query_map([], |row| {
            let resources_json: String = row.get(3)?;
            let resources = serde_json::from_str(&resources_json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    resources_json.len(),
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            Ok(PendingContainerCreation {
                approval_id: row.get(0)?,
                component_id: row.get(1)?,
                model_id: row.get(2)?,
                resources,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn delete_pending_container_creation(
        &self,
        approval_id: &str,
    ) -> Result<bool, StorageError> {
        validate_approval_id(approval_id)?;
        let connection = self.lock()?;
        Ok(connection.execute(
            "DELETE FROM pending_container_creations WHERE approval_id = ?1",
            [approval_id],
        )? > 0)
    }

    /// Atomically replace a pending create intent with the durable container
    /// record. A crash can therefore leave either the intent or the record,
    /// never a gap between the two.
    pub fn complete_pending_container_creation(
        &self,
        approval_id: &str,
        record: &ManagedContainerRecord,
    ) -> Result<(), StorageError> {
        validate_approval_id(approval_id)?;
        validate_container_id(&record.container_id)?;
        validate_text(&record.component_id, 128, "component ID")?;
        if let Some(model_id) = &record.model_id {
            validate_text(model_id, 128, "model ID")?;
        }
        if !record.resources.is_valid_request() {
            return Err(StorageError::InvalidInput(
                "container resources are outside the supported limits",
            ));
        }
        let resources_json = serde_json::to_string(&record.resources)
            .map_err(|_| StorageError::InvalidInput("container resources cannot be serialized"))?;
        let mut connection = self.lock()?;
        let transaction = connection.transaction()?;
        transaction.execute(
            "INSERT INTO managed_containers
                (container_id, component_id, model_id, resources_json, created_at)
             VALUES (?1, ?2, ?3, ?4, COALESCE(NULLIF(?5, ''), strftime('%Y-%m-%dT%H:%M:%fZ', 'now')))
             ON CONFLICT(container_id) DO UPDATE SET
                component_id = excluded.component_id,
                model_id = excluded.model_id,
                resources_json = excluded.resources_json",
            params![record.container_id, record.component_id, record.model_id, resources_json, record.created_at],
        )?;
        transaction.execute(
            "DELETE FROM pending_container_creations WHERE approval_id = ?1",
            [approval_id],
        )?;
        transaction.commit()?;
        Ok(())
    }

    pub fn list_managed_containers(&self) -> Result<Vec<ManagedContainerRecord>, StorageError> {
        let connection = self.lock()?;
        let mut statement = connection.prepare(
            "SELECT container_id, component_id, model_id, resources_json, created_at
             FROM managed_containers ORDER BY created_at ASC, container_id ASC",
        )?;
        let rows = statement.query_map([], |row| {
            let resources_json: String = row.get(3)?;
            let resources = serde_json::from_str(&resources_json).map_err(|error| {
                rusqlite::Error::FromSqlConversionFailure(
                    resources_json.len(),
                    rusqlite::types::Type::Text,
                    Box::new(error),
                )
            })?;
            Ok(ManagedContainerRecord {
                container_id: row.get(0)?,
                component_id: row.get(1)?,
                model_id: row.get(2)?,
                resources,
                created_at: row.get(4)?,
            })
        })?;
        rows.collect::<Result<Vec<_>, _>>().map_err(Into::into)
    }

    pub fn delete_managed_container(&self, container_id: &str) -> Result<bool, StorageError> {
        validate_container_id(container_id)?;
        let connection = self.lock()?;
        Ok(connection.execute(
            "DELETE FROM managed_containers WHERE container_id = ?1",
            [container_id],
        )? > 0)
    }

    fn lock(&self) -> Result<std::sync::MutexGuard<'_, Connection>, StorageError> {
        self.connection
            .lock()
            .map_err(|_| StorageError::LockPoisoned)
    }
}

fn migrate(connection: &Connection) -> Result<(), StorageError> {
    let current: i64 = connection.query_row("PRAGMA user_version", [], |row| row.get(0))?;
    if current > SCHEMA_VERSION {
        return Err(StorageError::UnsupportedSchema {
            found: current,
            supported: SCHEMA_VERSION,
        });
    }
    if current == 0 {
        let transaction = connection.unchecked_transaction()?;
        transaction.execute_batch(
            "CREATE TABLE models (
                id TEXT PRIMARY KEY NOT NULL,
                name TEXT NOT NULL,
                format TEXT NOT NULL,
                relative_path TEXT NOT NULL,
                size_bytes INTEGER NOT NULL CHECK(size_bytes >= 0),
                sha256 TEXT,
                license TEXT,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
            );
            CREATE TABLE conversations (
                id TEXT PRIMARY KEY NOT NULL,
                title TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
            );
            CREATE TABLE messages (
                id TEXT PRIMARY KEY NOT NULL,
                conversation_id TEXT NOT NULL REFERENCES conversations(id) ON DELETE CASCADE,
                sequence INTEGER NOT NULL CHECK(sequence > 0),
                role TEXT NOT NULL CHECK(role IN ('system', 'user', 'assistant')),
                content TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now')),
                UNIQUE(conversation_id, sequence)
            );
            CREATE INDEX messages_conversation_sequence
                ON messages(conversation_id, sequence);
            CREATE TABLE settings (
                key TEXT PRIMARY KEY NOT NULL,
                value_json TEXT NOT NULL,
                updated_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
            );",
        )?;
        transaction.pragma_update(None, "user_version", 1)?;
        transaction.commit()?;
    }
    if current <= 1 {
        let transaction = connection.unchecked_transaction()?;
        transaction.execute_batch(
            "CREATE TABLE managed_containers (
                container_id TEXT PRIMARY KEY NOT NULL,
                component_id TEXT NOT NULL,
                model_id TEXT,
                resources_json TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
            );
            CREATE INDEX managed_containers_component
                ON managed_containers(component_id);",
        )?;
        transaction.pragma_update(None, "user_version", 2)?;
        transaction.commit()?;
    }
    if current <= 2 {
        let transaction = connection.unchecked_transaction()?;
        transaction.execute_batch(
            "CREATE TABLE pending_container_creations (
                approval_id TEXT PRIMARY KEY NOT NULL,
                component_id TEXT NOT NULL,
                model_id TEXT,
                resources_json TEXT NOT NULL,
                created_at TEXT NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%fZ', 'now'))
            );
            CREATE INDEX pending_container_creations_component
                ON pending_container_creations(component_id);",
        )?;
        transaction.pragma_update(None, "user_version", 3)?;
        transaction.commit()?;
    }
    if current <= 3 {
        // Per-user conversation ownership. NULL marks conversations created
        // before multi-user support; they belong to the owner account.
        let transaction = connection.unchecked_transaction()?;
        transaction.execute_batch(
            "ALTER TABLE conversations ADD COLUMN owner TEXT;
             CREATE INDEX conversations_owner ON conversations(owner);",
        )?;
        transaction.pragma_update(None, "user_version", SCHEMA_VERSION)?;
        transaction.commit()?;
    }
    Ok(())
}

fn validate_approval_id(id: &str) -> Result<(), StorageError> {
    if id.strip_prefix("ap-").is_some_and(|value| {
        value.len() == 32 && value.bytes().all(|byte| byte.is_ascii_hexdigit())
    }) {
        Ok(())
    } else {
        Err(StorageError::InvalidInput("approval ID"))
    }
}

fn validate_container_id(id: &str) -> Result<(), StorageError> {
    if id.len() != 64 || !id.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(StorageError::InvalidInput("container ID"));
    }
    Ok(())
}

fn validate_text<'a>(
    value: &'a str,
    max_bytes: usize,
    field: &'static str,
) -> Result<&'a str, StorageError> {
    let trimmed = value.trim();
    if trimmed.is_empty() || trimmed.len() > max_bytes || trimmed.chars().any(char::is_control) {
        return Err(StorageError::InvalidInput(field));
    }
    Ok(trimmed)
}

fn validate_content(value: &str, max_bytes: usize) -> Result<&str, StorageError> {
    if value.trim().is_empty()
        || value.len() > max_bytes
        || value
            .chars()
            .any(|character| character.is_control() && !matches!(character, '\n' | '\r' | '\t'))
    {
        return Err(StorageError::InvalidInput("message content"));
    }
    Ok(value)
}

fn validate_relative_model_path(path: &str) -> Result<(), StorageError> {
    let candidate = Path::new(path);
    if candidate.as_os_str().is_empty()
        || candidate.is_absolute()
        || candidate
            .components()
            .any(|component| !matches!(component, std::path::Component::Normal(_)))
        || path.contains('\\')
    {
        return Err(StorageError::InvalidInput(
            "model path must be a normalized relative path under the managed model directory",
        ));
    }
    Ok(())
}

fn map_conversation(row: &rusqlite::Row<'_>) -> rusqlite::Result<Conversation> {
    Ok(Conversation {
        id: row.get(0)?,
        title: row.get(1)?,
        created_at: row.get(2)?,
        updated_at: row.get(3)?,
    })
}

fn get_conversation(
    connection: &Connection,
    id: &str,
) -> Result<Option<Conversation>, rusqlite::Error> {
    connection
        .query_row(
            "SELECT id, title, created_at, updated_at FROM conversations WHERE id = ?1",
            [id],
            map_conversation,
        )
        .optional()
}

fn map_message(row: &rusqlite::Row<'_>) -> rusqlite::Result<Message> {
    Ok(Message {
        id: row.get(0)?,
        conversation_id: row.get(1)?,
        sequence: row.get::<_, i64>(2)? as u64,
        role: row.get(3)?,
        content: row.get(4)?,
        created_at: row.get(5)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::{SystemTime, UNIX_EPOCH};

    fn test_paths() -> AppPaths {
        let unique = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        AppPaths::under(
            env::temp_dir().join(format!("local-ai-storage-{}-{unique}", std::process::id())),
        )
        .unwrap()
    }

    #[test]
    fn rejects_relative_application_data_roots() {
        assert!(AppPaths::under("relative-data-root").is_err());
    }

    #[test]
    fn creates_private_application_layout_and_database() {
        let paths = test_paths();
        assert!(paths.models.is_dir());
        assert!(paths.logs.is_dir());
        assert!(paths.cache.is_dir());
        let storage = AppStorage::open(&paths).unwrap();
        assert!(storage.list_models().unwrap().is_empty());
        assert!(paths.database.is_file());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&paths.root).unwrap().permissions().mode() & 0o777,
                0o700
            );
            assert_eq!(
                fs::metadata(&paths.database).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }
        drop(storage);
        fs::remove_dir_all(paths.root).unwrap();
    }

    #[test]
    fn pending_container_creations_survive_reopen_and_finalize_atomically() {
        let paths = test_paths();
        let approval_id = "ap-0123456789abcdef0123456789abcdef";
        let resources = ResourceVector {
            cpu_millis: 1_000,
            memory_bytes: 512 * 1024 * 1024,
            storage_bytes: 0,
            pids: 128,
            gpu_memory_bytes: 0,
        };
        {
            let storage = AppStorage::open(&paths).unwrap();
            storage
                .upsert_pending_container_creation(&PendingContainerCreation {
                    approval_id: approval_id.into(),
                    component_id: "inference".into(),
                    model_id: Some("model-1".into()),
                    resources,
                })
                .unwrap();
        }
        {
            let storage = AppStorage::open(&paths).unwrap();
            let pending = storage.list_pending_container_creations().unwrap();
            assert_eq!(pending.len(), 1);
            assert_eq!(pending[0].approval_id, approval_id);
            assert_eq!(pending[0].model_id.as_deref(), Some("model-1"));

            storage
                .complete_pending_container_creation(
                    approval_id,
                    &ManagedContainerRecord {
                        container_id: "a".repeat(64),
                        component_id: "inference".into(),
                        model_id: Some("model-1".into()),
                        resources,
                        created_at: String::new(),
                    },
                )
                .unwrap();
            assert!(
                storage
                    .list_pending_container_creations()
                    .unwrap()
                    .is_empty()
            );
            let managed = storage.list_managed_containers().unwrap();
            assert_eq!(managed.len(), 1);
            assert_eq!(managed[0].container_id, "a".repeat(64));
        }
        fs::remove_dir_all(paths.root).unwrap();
    }

    #[test]
    fn persists_conversations_and_messages_across_reopen() {
        let paths = test_paths();
        let conversation_id;
        {
            let storage = AppStorage::open(&paths).unwrap();
            let conversation = storage.create_conversation("First chat").unwrap();
            conversation_id = conversation.id.clone();
            let first = storage
                .append_message(&conversation_id, "user", "Hello\nsecond line")
                .unwrap();
            let second = storage
                .append_message(&conversation_id, "assistant", "Hi there")
                .unwrap();
            assert_eq!(first.sequence, 1);
            assert_eq!(second.sequence, 2);
        }
        {
            let storage = AppStorage::open(&paths).unwrap();
            let (conversation, messages) =
                storage.get_conversation(&conversation_id).unwrap().unwrap();
            assert_eq!(conversation.title, "First chat");
            assert_eq!(messages.len(), 2);
            assert_eq!(messages[0].content, "Hello\nsecond line");
            assert_eq!(messages[1].role, "assistant");
        }
        fs::remove_dir_all(paths.root).unwrap();
    }

    #[test]
    fn recent_message_query_is_bounded_by_count_and_bytes() {
        let paths = test_paths();
        let storage = AppStorage::open(&paths).unwrap();
        let conversation = storage.create_conversation("Bounded history").unwrap();
        storage
            .append_message(&conversation.id, "user", "first")
            .unwrap();
        storage
            .append_message(&conversation.id, "assistant", "second")
            .unwrap();
        storage
            .append_message(&conversation.id, "user", "third")
            .unwrap();

        let recent = storage
            .get_recent_messages(&conversation.id, 2, 11)
            .unwrap();
        assert_eq!(recent.len(), 2);
        assert_eq!(recent[0].sequence, 2);
        assert_eq!(recent[1].sequence, 3);

        let metadata = storage
            .get_conversation_metadata(&conversation.id)
            .unwrap()
            .unwrap();
        assert_eq!(metadata.title, "Bounded history");

        let model = ModelRecord {
            id: "single-model".into(),
            name: "Single model".into(),
            format: "gguf".into(),
            relative_path: "single-model.gguf".into(),
            size_bytes: 64,
            sha256: None,
            license: None,
            created_at: String::new(),
        };
        storage.upsert_model(&model).unwrap();
        let stored_model = storage.get_model("single-model").unwrap().unwrap();
        assert_eq!(stored_model.id, model.id);
        assert_eq!(stored_model.name, model.name);
        assert_eq!(stored_model.relative_path, model.relative_path);

        drop(storage);
        fs::remove_dir_all(paths.root).unwrap();
    }

    #[test]
    fn deleting_conversation_cascades_to_messages() {
        let paths = test_paths();
        let storage = AppStorage::open(&paths).unwrap();
        let conversation = storage.create_conversation("Temporary").unwrap();
        storage
            .append_message(&conversation.id, "user", "Remove me")
            .unwrap();
        assert!(storage.delete_conversation(&conversation.id).unwrap());
        assert!(
            storage
                .get_conversation(&conversation.id)
                .unwrap()
                .is_none()
        );
        drop(storage);
        fs::remove_dir_all(paths.root).unwrap();
    }

    #[test]
    fn validates_message_roles_and_model_paths() {
        let paths = test_paths();
        let storage = AppStorage::open(&paths).unwrap();
        let conversation = storage.create_conversation("Validation").unwrap();
        assert!(
            storage
                .append_message(&conversation.id, "tool", "not allowed")
                .is_err()
        );
        let model = ModelRecord {
            id: "model-1".into(),
            name: "Test model".into(),
            format: "gguf".into(),
            relative_path: "../outside.gguf".into(),
            size_bytes: 10,
            sha256: None,
            license: None,
            created_at: String::new(),
        };
        assert!(storage.upsert_model(&model).is_err());
        drop(storage);
        fs::remove_dir_all(paths.root).unwrap();
    }

    #[test]
    fn managed_container_records_survive_reopen_and_validate_ids() {
        let paths = test_paths();
        let container_id = "a".repeat(64);
        let record = ManagedContainerRecord {
            container_id: container_id.clone(),
            component_id: "component-test".into(),
            model_id: Some("model-test".into()),
            resources: ResourceVector {
                cpu_millis: 1500,
                memory_bytes: 1024 * 1024 * 1024,
                storage_bytes: 0,
                pids: 128,
                gpu_memory_bytes: 0,
            },
            created_at: String::new(),
        };
        {
            let storage = AppStorage::open(&paths).unwrap();
            storage.upsert_managed_container(&record).unwrap();
            assert_eq!(storage.list_managed_containers().unwrap().len(), 1);
            assert!(
                storage
                    .upsert_managed_container(&ManagedContainerRecord {
                        container_id: "../not-a-container".into(),
                        ..record.clone()
                    })
                    .is_err()
            );
            assert!(
                storage
                    .upsert_managed_container(&ManagedContainerRecord {
                        resources: ResourceVector::default(),
                        ..record.clone()
                    })
                    .is_err(),
                "invalid resource reservations must never enter the durable registry"
            );
        }
        {
            let storage = AppStorage::open(&paths).unwrap();
            let restored = storage.list_managed_containers().unwrap();
            assert_eq!(restored.len(), 1);
            assert_eq!(restored[0].container_id, container_id);
            assert_eq!(restored[0].component_id, "component-test");
            assert_eq!(restored[0].model_id.as_deref(), Some("model-test"));
            assert_eq!(restored[0].resources.cpu_millis, 1500);
            assert!(storage.delete_managed_container(&container_id).unwrap());
            assert!(!storage.delete_managed_container(&container_id).unwrap());
        }
        fs::remove_dir_all(paths.root).unwrap();
    }

    #[test]
    fn settings_round_trip_as_json() {
        let paths = test_paths();
        let storage = AppStorage::open(&paths).unwrap();
        let value = serde_json::json!({"theme": "dark", "temperature": 0.7});
        storage.set_setting("ui", &value).unwrap();
        assert_eq!(storage.get_setting("ui").unwrap(), Some(value));
        drop(storage);
        fs::remove_dir_all(paths.root).unwrap();
    }

    #[test]
    fn upgrades_a_version_three_database_and_keeps_conversations_with_the_owner() {
        let root = std::env::temp_dir().join(format!("qwark-migrate-{}", uuid::Uuid::new_v4()));
        let paths = AppPaths::under(root.join("app")).unwrap();
        let legacy_id = {
            let storage = AppStorage::open(&paths).unwrap();
            let conversation = storage.create_conversation("legacy").unwrap();
            conversation.id
        };
        // Rewind the database to the pre-multi-user schema.
        {
            let connection = Connection::open(&paths.database).unwrap();
            connection
                .execute_batch(
                    "DROP INDEX conversations_owner;
                     ALTER TABLE conversations DROP COLUMN owner;
                     PRAGMA user_version = 3;",
                )
                .unwrap();
        }
        let storage = AppStorage::open(&paths).unwrap();
        let version: i64 = Connection::open(&paths.database)
            .unwrap()
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .unwrap();
        assert_eq!(version, SCHEMA_VERSION);
        assert!(
            storage
                .conversation_visible_to(&legacy_id, "owner", true)
                .unwrap()
        );
        assert!(
            !storage
                .conversation_visible_to(&legacy_id, "member", false)
                .unwrap()
        );
        assert_eq!(
            storage
                .list_conversations_visible_to("owner", true)
                .unwrap()
                .len(),
            1
        );
        assert!(
            storage
                .list_conversations_visible_to("member", false)
                .unwrap()
                .is_empty()
        );
        let _ = fs::remove_dir_all(root);
    }
}
