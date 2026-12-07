//! Read-only access to the session files zerostack writes.
//!
//! Layout (`src/session/storage.rs` in zerostack): `<data-dir>/sessions/<id>.json`,
//! where `<data-dir>` is `ZS_DATA_DIR`, else `dirs::data_dir()/zerostack`, else
//! `~/.local/share/zerostack`.
//!
//! The format is zerostack's internal one: this module parses it defensively
//! (unknown fields are kept in the `extra` maps, every known field has a
//! default) and never writes.

use std::ffi::OsStr;
use std::fmt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use serde_json::{Map, Value};

use crate::command::Command;
use crate::error::{Error, Result};

/// A conversation role stored in a session file.
///
/// Unknown roles are preserved verbatim so a newer zerostack does not make the
/// whole session unreadable.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum MessageRole {
    /// The user's prompt.
    User,
    /// The assistant's answer.
    Assistant,
    /// A system message.
    System,
    /// A tool call requested by the model.
    ToolCall,
    /// A tool result returned to the model.
    ToolResult,
    /// A tool call made by a subagent.
    SubagentToolCall,
    /// A role this SDK version does not know.
    Unknown(String),
}

impl MessageRole {
    /// The wire form used in session JSON.
    pub fn as_str(&self) -> &str {
        match self {
            MessageRole::User => "user",
            MessageRole::Assistant => "assistant",
            MessageRole::System => "system",
            MessageRole::ToolCall => "tool_call",
            MessageRole::ToolResult => "tool_result",
            MessageRole::SubagentToolCall => "subagent_tool_call",
            MessageRole::Unknown(role) => role,
        }
    }
}

impl Default for MessageRole {
    fn default() -> Self {
        Self::Unknown(String::new())
    }
}

impl fmt::Display for MessageRole {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for MessageRole {
    fn from(role: &str) -> Self {
        match role {
            "user" => MessageRole::User,
            "assistant" => MessageRole::Assistant,
            "system" => MessageRole::System,
            "tool_call" => MessageRole::ToolCall,
            "tool_result" => MessageRole::ToolResult,
            "subagent_tool_call" => MessageRole::SubagentToolCall,
            other => MessageRole::Unknown(other.to_string()),
        }
    }
}

impl From<String> for MessageRole {
    fn from(role: String) -> Self {
        MessageRole::from(role.as_str())
    }
}

impl PartialEq<&str> for MessageRole {
    fn eq(&self, other: &&str) -> bool {
        self.as_str() == *other
    }
}

impl Serialize for MessageRole {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for MessageRole {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Ok(MessageRole::from(String::deserialize(deserializer)?))
    }
}

/// The source of a loaded prompt file.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
#[non_exhaustive]
pub enum PromptSource {
    /// The prompt shipped with zerostack.
    #[default]
    BuiltIn,
    /// A prompt from a user file.
    UserFile,
    /// A source this SDK version does not know.
    Unknown(String),
}

impl PromptSource {
    /// The wire form used in session JSON.
    pub fn as_str(&self) -> &str {
        match self {
            PromptSource::BuiltIn => "built_in",
            PromptSource::UserFile => "user_file",
            PromptSource::Unknown(source) => source,
        }
    }
}

impl fmt::Display for PromptSource {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl From<&str> for PromptSource {
    fn from(source: &str) -> Self {
        match source {
            "built_in" => PromptSource::BuiltIn,
            "user_file" => PromptSource::UserFile,
            other => PromptSource::Unknown(other.to_string()),
        }
    }
}

impl From<String> for PromptSource {
    fn from(source: String) -> Self {
        PromptSource::from(source.as_str())
    }
}

impl Serialize for PromptSource {
    fn serialize<S: Serializer>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error> {
        serializer.serialize_str(self.as_str())
    }
}

impl<'de> Deserialize<'de> for PromptSource {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> std::result::Result<Self, D::Error> {
        Ok(PromptSource::from(String::deserialize(deserializer)?))
    }
}

/// One stored session, as far as the SDK understands it.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionRecord {
    /// Session id (also the file stem).
    #[serde(default)]
    pub id: String,
    /// `--name` value, empty when unnamed.
    #[serde(default)]
    pub name: String,
    /// Conversation messages.
    #[serde(default)]
    pub messages: Vec<SessionMessageRecord>,
    /// Context compactions.
    #[serde(default)]
    pub compactions: Vec<CompactionRecord>,
    /// Creation timestamp (RFC 3339).
    #[serde(default)]
    pub created_at: String,
    /// Last-update timestamp (RFC 3339).
    #[serde(default)]
    pub updated_at: String,
    /// Cumulative input tokens.
    #[serde(default)]
    pub total_input_tokens: u64,
    /// Cumulative output tokens.
    #[serde(default)]
    pub total_output_tokens: u64,
    /// Cumulative cached input tokens.
    #[serde(default)]
    pub total_cached_input_tokens: u64,
    /// Cumulative cache-creation input tokens.
    #[serde(default)]
    pub total_cache_creation_input_tokens: u64,
    /// Cumulative cost in USD.
    #[serde(default)]
    pub total_cost: f64,
    /// Estimated tokens for the whole conversation.
    #[serde(default)]
    pub total_estimated_tokens: u64,
    /// Calibrated token estimate.
    #[serde(default)]
    pub calibrated_tokens: u64,
    /// Messages covered by the calibration.
    #[serde(default)]
    pub calibrated_msg_count: usize,
    /// Input token price per unit.
    #[serde(default)]
    pub input_token_cost: f64,
    /// Output token price per unit.
    #[serde(default)]
    pub output_token_cost: f64,
    /// Model context window.
    #[serde(default)]
    pub context_window: u64,
    /// Model name.
    #[serde(default)]
    pub model: String,
    /// Provider name.
    #[serde(default)]
    pub provider: String,
    /// Working directory the session ran in.
    #[serde(default)]
    pub working_dir: String,
    /// Permission entries the user accepted permanently.
    #[serde(default)]
    pub permission_allowlist: Vec<PermissionAllowEntry>,
    /// Next tool-call id counter.
    #[serde(default)]
    pub next_tool_call_id: u64,
    /// Active prompt when the session was last saved.
    #[serde(default)]
    pub prompt: Option<PromptRef>,
    /// Fields this SDK version does not know about.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl SessionRecord {
    /// Last message, if any.
    pub fn last_message(&self) -> Option<&SessionMessageRecord> {
        self.messages.last()
    }

    /// Input plus output tokens.
    pub fn total_tokens(&self) -> u64 {
        self.total_input_tokens
            .saturating_add(self.total_output_tokens)
    }

    /// Every tool call recorded in the session.
    pub fn tool_calls(&self) -> impl Iterator<Item = &ToolRecord> {
        self.messages
            .iter()
            .filter_map(|message| message.tool.as_ref())
            .filter(|tool| tool.is_call())
    }

    /// Every tool result recorded in the session.
    pub fn tool_results(&self) -> impl Iterator<Item = &ToolRecord> {
        self.messages
            .iter()
            .filter_map(|message| message.tool.as_ref())
            .filter(|tool| tool.is_result())
    }

    /// Every subagent tool call recorded in the session.
    pub fn subagent_calls(&self) -> impl Iterator<Item = &ToolRecord> {
        self.messages
            .iter()
            .filter_map(|message| message.tool.as_ref())
            .filter(|tool| tool.is_subagent_call())
    }
}

/// One stored conversation message.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct SessionMessageRecord {
    /// `user` / `assistant` / whatever a later version adds.
    #[serde(default)]
    pub role: MessageRole,
    /// Message text.
    #[serde(default)]
    pub content: String,
    /// Rough token count.
    #[serde(default)]
    pub estimated_tokens: u64,
    /// Structured tool payload, when this message is a tool call or result.
    #[serde(default)]
    pub tool: Option<ToolRecord>,
    /// Fields this SDK version does not know about.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

impl SessionMessageRecord {
    /// Whether this message records a tool call.
    pub fn is_tool_call(&self) -> bool {
        self.tool.as_ref().is_some_and(ToolRecord::is_call)
    }

    /// Whether this message records a tool result.
    pub fn is_tool_result(&self) -> bool {
        self.tool.as_ref().is_some_and(ToolRecord::is_result)
    }
}

/// A structured tool record stored alongside a message.
///
/// The variants mirror zerostack's untagged `ToolRecord` JSON. Unknown shapes
/// are kept in [`ToolRecord::Unknown`] so a newer format still round-trips.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(untagged)]
#[non_exhaustive]
pub enum ToolRecord {
    /// A tool call requested by the model.
    Call {
        /// Call id.
        id: u64,
        /// Tool name.
        name: String,
        /// Complete argument JSON.
        args: Value,
    },
    /// A tool result returned to the model.
    Result {
        /// Id of the call this result belongs to.
        call_id: u64,
        /// Tool name.
        name: String,
        /// Whether the stored content is truncated.
        #[serde(default)]
        truncated: bool,
        /// Path to the full output when it was truncated.
        #[serde(default)]
        full_output_path: Option<String>,
    },
    /// A tool call made by a subagent.
    SubagentCall {
        /// Id of the enclosing `task` call.
        parent_call_id: u64,
        /// Tool name.
        name: String,
        /// Complete argument JSON.
        args: Value,
    },
    /// A tool record shape this SDK version does not know.
    Unknown(Value),
}

impl ToolRecord {
    /// Tool name, when the record has one.
    pub fn name(&self) -> Option<&str> {
        match self {
            ToolRecord::Call { name, .. }
            | ToolRecord::Result { name, .. }
            | ToolRecord::SubagentCall { name, .. } => Some(name),
            ToolRecord::Unknown(_) => None,
        }
    }

    /// Argument JSON for call records.
    pub fn args(&self) -> Option<&Value> {
        match self {
            ToolRecord::Call { args, .. } | ToolRecord::SubagentCall { args, .. } => Some(args),
            ToolRecord::Result { .. } | ToolRecord::Unknown(_) => None,
        }
    }

    /// Whether this is a model tool call.
    pub fn is_call(&self) -> bool {
        matches!(self, ToolRecord::Call { .. })
    }

    /// Whether this is a tool result.
    pub fn is_result(&self) -> bool {
        matches!(self, ToolRecord::Result { .. })
    }

    /// Whether this is a subagent tool call.
    pub fn is_subagent_call(&self) -> bool {
        matches!(self, ToolRecord::SubagentCall { .. })
    }
}

/// One context compaction.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct CompactionRecord {
    /// Summary text.
    #[serde(default)]
    pub summary: String,
    /// Index of the first message kept after compaction.
    #[serde(default)]
    pub first_kept_index: usize,
    /// Number of messages summarized away.
    #[serde(default)]
    pub summarized_count: usize,
    /// Tokens saved by the compaction.
    #[serde(default)]
    pub token_savings: u64,
    /// Creation timestamp.
    #[serde(default)]
    pub created_at: String,
    /// Fields this SDK version does not know about.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// One permanently accepted permission.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PermissionAllowEntry {
    /// Tool name.
    #[serde(default)]
    pub tool: String,
    /// Permission pattern.
    #[serde(default)]
    pub pattern: String,
    /// Fields this SDK version does not know about.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// The prompt active when a session was last saved.
#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
#[non_exhaustive]
pub struct PromptRef {
    /// Prompt name.
    #[serde(default)]
    pub name: String,
    /// Where the prompt content came from.
    #[serde(default)]
    pub source: PromptSource,
    /// Fields this SDK version does not know about.
    #[serde(flatten)]
    pub extra: Map<String, Value>,
}

/// A custom source of session records.
///
/// [`SessionStore`] uses `<data-dir>/sessions/*.json` by default. Implement
/// this trait to read sessions from a database, a remote store, or an
/// in-memory test fixture instead.
pub trait SessionSource: Send + Sync + std::fmt::Debug {
    /// Load one session by exact id.
    ///
    /// Return [`Error::Io`] with [`std::io::ErrorKind::NotFound`] for a session
    /// that does not exist yet, so [`SessionStore::wait_for_id`] can retry it.
    fn load(&self, id: &str) -> Result<SessionRecord>;
    /// Every readable session, newest first.
    fn list(&self) -> Result<Vec<SessionRecord>>;
    /// The newest session, if any.
    fn latest(&self) -> Result<Option<SessionRecord>> {
        Ok(self
            .list()?
            .into_iter()
            .max_by(|a, b| a.updated_at.cmp(&b.updated_at)))
    }
}

/// Read-only handle on a zerostack `sessions` directory.
#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct SessionStore {
    dir: PathBuf,
    #[serde(skip)]
    source: Option<Arc<dyn SessionSource>>,
}

impl std::fmt::Debug for SessionStore {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SessionStore")
            .field("dir", &self.dir)
            .field("custom_source", &self.source.is_some())
            .finish()
    }
}

impl PartialEq for SessionStore {
    fn eq(&self, other: &Self) -> bool {
        self.dir == other.dir
    }
}

impl Eq for SessionStore {}

impl std::hash::Hash for SessionStore {
    fn hash<H: std::hash::Hasher>(&self, state: &mut H) {
        self.dir.hash(state);
    }
}

impl SessionStore {
    /// Resolve the directory zerostack itself would use.
    pub fn discover() -> Self {
        Self {
            dir: data_dir().join("sessions"),
            source: None,
        }
    }

    /// Resolve the directory from a child [`Command`]'s environment.
    ///
    /// Mirroring the child's own lookup: the last `ZS_DATA_DIR` the child will
    /// see (an empty value means its working directory), then `XDG_DATA_HOME`
    /// when absolute, then (on Unix) its `HOME`, then
    /// [`SessionStore::discover`]. `~` and `$HOME` in `ZS_DATA_DIR` are
    /// expanded against the child's `HOME`, and any resulting relative path is
    /// resolved against the child's working directory.
    pub fn for_command(command: &Command) -> Self {
        Self {
            dir: data_dir_for_command(command).join("sessions"),
            source: None,
        }
    }

    /// Use `<data_dir>/sessions` explicitly (not `<data_dir>` itself).
    pub fn at(data_dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: data_dir.into().join("sessions"),
            source: None,
        }
    }

    /// Use a `sessions` directory verbatim.
    pub fn from_sessions_dir(dir: impl Into<PathBuf>) -> Self {
        Self {
            dir: dir.into(),
            source: None,
        }
    }

    /// Use `<data_dir>/sessions` with a custom source.
    pub fn with_source(data_dir: impl Into<PathBuf>, source: Arc<dyn SessionSource>) -> Self {
        Self {
            dir: data_dir.into().join("sessions"),
            source: Some(source),
        }
    }

    /// Use a `sessions` directory path with a custom source.
    ///
    /// The directory is still used for session-name locks and diagnostics.
    pub fn from_sessions_dir_with_source(
        dir: impl Into<PathBuf>,
        source: Arc<dyn SessionSource>,
    ) -> Self {
        Self {
            dir: dir.into(),
            source: Some(source),
        }
    }

    /// The directory scanned.
    pub fn dir(&self) -> &Path {
        &self.dir
    }

    /// The custom source, when one was configured.
    pub fn source(&self) -> Option<&Arc<dyn SessionSource>> {
        self.source.as_ref()
    }

    #[cfg_attr(not(feature = "async"), allow(dead_code))]
    pub(crate) fn has_custom_source(&self) -> bool {
        self.source.is_some()
    }

    pub(crate) fn session_path(&self, id: &str) -> Result<PathBuf> {
        if !crate::path::is_safe_component(id) {
            return Err(Error::InvalidArgs(format!("invalid session id {id:?}")));
        }
        Ok(self.dir.join(format!("{id}.json")))
    }

    /// Load one session by exact id.
    ///
    /// The id must be a single filename component; separators, `..`, and
    /// absolute paths are rejected.
    pub fn load(&self, id: &str) -> Result<SessionRecord> {
        let path = self.session_path(id)?;
        if let Some(source) = &self.source {
            return source.load(id);
        }
        let json = std::fs::read_to_string(&path)?;
        parse_session(&path, &json)
    }

    /// Load a session by exact id, or resolve an id prefix/name when no exact
    /// id exists.
    ///
    /// This is the convenience form for "continue from whatever the user
    /// named": [`SessionStore::load`] stays exact-id only, while this accepts
    /// the same values as `zerostack --session`.
    pub fn load_matching(&self, id_or_name: &str) -> Result<Option<SessionRecord>> {
        self.resolve(id_or_name)
    }

    /// The most recently modified readable session.
    ///
    /// Mirrors `zerostack --continue`: the newest file wins, and a corrupt
    /// newest file does not fall back to an older one.
    pub fn latest(&self) -> Result<Option<SessionRecord>> {
        if let Some(source) = &self.source {
            return source.latest();
        }
        let mut files = self.session_files()?;
        files.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
        let Some((_, path)) = files.into_iter().next() else {
            return Ok(None);
        };
        Ok(self.read_skipping_bad(&path))
    }

    /// Sessions ordered newest first by file mtime.
    pub fn list_recent(&self, limit: usize) -> Result<Vec<SessionRecord>> {
        if let Some(source) = &self.source {
            let mut sessions = source.list()?;
            sessions.truncate(limit);
            return Ok(sessions);
        }
        let mut files = self.session_files()?;
        files.sort_by_key(|(mtime, _)| std::cmp::Reverse(*mtime));
        let mut sessions = Vec::new();
        for (_, path) in files {
            if sessions.len() >= limit {
                break;
            }
            // Unreadable files must not consume a slot in the result.
            if let Some(session) = self.read_skipping_bad(&path) {
                sessions.push(session);
            }
        }
        Ok(sessions)
    }

    /// Sessions whose id starts with `prefix`, or whose name contains it
    /// (case-insensitive) — the same matching zerostack uses for `--session`.
    ///
    /// Both conditions are checked in one pass, so a name match is not hidden
    /// by an unrelated id-prefix match. This matters for
    /// [`SessionStore::resolve`], where the union decides whether a
    /// `--session` value is ambiguous.
    pub fn find_by_prefix(&self, prefix: &str) -> Result<Vec<SessionRecord>> {
        let needle = prefix.to_lowercase();
        if let Some(source) = &self.source {
            let mut found: Vec<SessionRecord> = source
                .list()?
                .into_iter()
                .filter(|session| {
                    session.id.starts_with(prefix) || session.name.to_lowercase().contains(&needle)
                })
                .collect();
            found.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            return Ok(dedup_by_id(found));
        }
        let mut found: Vec<SessionRecord> = self
            .session_files()?
            .into_iter()
            .filter_map(|(_, path)| {
                let id_matches = path
                    .file_stem()
                    .and_then(|s| s.to_str())
                    .is_some_and(|stem| stem.starts_with(prefix));
                let session = self.read_skipping_bad(&path)?;
                (id_matches || session.name.to_lowercase().contains(&needle)).then_some(session)
            })
            .collect();
        found.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(dedup_by_id(found))
    }

    /// Resolve exactly one session by id prefix or name.
    ///
    /// Returns [`Error::InvalidArgs`] when the input is ambiguous, mirroring
    /// what a caller can safely do with a `--session` value.
    pub fn resolve(&self, id_or_name: &str) -> Result<Option<SessionRecord>> {
        let mut found = self.find_by_prefix(id_or_name)?;
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.pop()),
            _ => {
                let ids: Vec<_> = found.iter().map(|session| session.id.as_str()).collect();
                Err(Error::InvalidArgs(format!(
                    "session {id_or_name:?} is ambiguous: matches {}",
                    ids.join(", ")
                )))
            }
        }
    }

    /// Every session whose `name` matches exactly, ignoring case, newest first.
    ///
    /// Duplicate names are possible (nothing enforces uniqueness).
    pub fn find_all_by_name(&self, name: &str) -> Result<Vec<SessionRecord>> {
        let needle = name.to_lowercase();
        if let Some(source) = &self.source {
            let mut matches: Vec<SessionRecord> = source
                .list()?
                .into_iter()
                .filter(|session| session.name.to_lowercase() == needle)
                .collect();
            matches.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            return Ok(matches);
        }
        let mut matches: Vec<SessionRecord> = self
            .session_files()?
            .into_iter()
            .filter_map(|(_, path)| self.read_skipping_bad(&path))
            .filter(|session| session.name.to_lowercase() == needle)
            .collect();
        matches.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(matches)
    }

    /// Session whose `name` matches exactly, ignoring case.
    ///
    /// Duplicate names are possible (nothing enforces uniqueness), so the most
    /// recently updated match wins. For correlating a new run, use
    /// [`SessionStore::wait_for_name_excluding`] so an older session with the
    /// same name is not returned.
    pub fn find_by_name(&self, name: &str) -> Result<Option<SessionRecord>> {
        Ok(self.find_all_by_name(name)?.into_iter().next())
    }

    /// Wait up to `timeout` for a session with this exact name to appear.
    pub fn wait_for_name(&self, name: &str, timeout: Duration) -> Result<Option<SessionRecord>> {
        self.wait_for_name_excluding(name, &[], timeout)
    }

    /// Wait up to `timeout` for a session with this exact name whose id is not
    /// in `exclude`.
    ///
    /// This is how a run started with an already-used `--name` finds *its* new
    /// session instead of returning an older one.
    pub fn wait_for_name_excluding(
        &self,
        name: &str,
        exclude: &[String],
        timeout: Duration,
    ) -> Result<Option<SessionRecord>> {
        let deadline = Instant::now() + timeout;
        loop {
            if let Some(session) = self
                .find_all_by_name(name)?
                .into_iter()
                .find(|session| !exclude.iter().any(|id| id == &session.id))
            {
                return Ok(Some(session));
            }
            if Instant::now() >= deadline {
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Wait up to `timeout` for a session with this exact id to appear.
    ///
    /// A missing or not-yet-readable file is retried, so a partial write is
    /// tolerated. An invalid id is reported immediately. A file that never
    /// becomes readable before the timeout returns `Ok(None)` with a warning.
    pub fn wait_for_id(&self, id: &str, timeout: Duration) -> Result<Option<SessionRecord>> {
        let deadline = Instant::now() + timeout;
        let mut last_protocol_error = None;
        loop {
            match self.load(id) {
                Ok(session) => return Ok(Some(session)),
                Err(Error::Io(e)) if e.kind() == std::io::ErrorKind::NotFound => {}
                Err(Error::Protocol(error)) => last_protocol_error = Some(error),
                Err(e) => return Err(e),
            }
            if Instant::now() >= deadline {
                if let Some(error) = last_protocol_error {
                    log::warn!("session {id} did not become readable before the timeout: {error}");
                }
                return Ok(None);
            }
            std::thread::sleep(Duration::from_millis(25));
        }
    }

    /// Every readable session, newest first.
    pub fn list(&self) -> Result<Vec<SessionRecord>> {
        if let Some(source) = &self.source {
            let mut sessions = source.list()?;
            sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
            return Ok(sessions);
        }
        let mut sessions: Vec<SessionRecord> = self
            .session_files()?
            .into_iter()
            .filter_map(|(_, path)| self.read_skipping_bad(&path))
            .collect();
        sessions.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(sessions)
    }

    /// The id of the most recently modified session file, if it is readable.
    ///
    /// This mirrors zerostack's `--continue` lookup, which takes the newest
    /// file and does not fall back to an older one when it cannot be parsed.
    pub(crate) fn newest_session_id(&self) -> Result<Option<String>> {
        Ok(self.latest()?.map(|session| session.id))
    }

    fn session_files(&self) -> Result<Vec<(std::time::SystemTime, PathBuf)>> {
        if !self.dir.exists() {
            return Ok(Vec::new());
        }
        let mut files = Vec::new();
        for entry in std::fs::read_dir(&self.dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.extension().is_some_and(|e| e == "json") {
                let mtime = entry
                    .metadata()
                    .and_then(|m| m.modified())
                    .unwrap_or(std::time::SystemTime::UNIX_EPOCH);
                files.push((mtime, path));
            }
        }
        Ok(files)
    }

    /// One corrupt session file must not break a listing.
    fn read_skipping_bad(&self, path: &Path) -> Option<SessionRecord> {
        let json = match std::fs::read_to_string(path) {
            Ok(json) => json,
            Err(e) => {
                log::warn!("skipping {}: {e}", path.display());
                return None;
            }
        };
        parse_session_lossy(path, &json)
    }
}

/// Keep the first (newest) record per id.
///
/// A source can return the same id twice, and those copies are not
/// necessarily adjacent after sorting by `updated_at`, so `Vec::dedup_by`
/// would miss them and make [`SessionStore::resolve`] report a false
/// ambiguity.
pub(crate) fn dedup_by_id(sessions: Vec<SessionRecord>) -> Vec<SessionRecord> {
    let mut seen = std::collections::HashSet::new();
    sessions
        .into_iter()
        .filter(|session| seen.insert(session.id.clone()))
        .collect()
}

pub(crate) fn parse_session(path: &Path, json: &str) -> Result<SessionRecord> {
    serde_json::from_str(json)
        .map_err(|e| Error::Protocol(format!("session {} is unreadable: {e}", path.display())))
}

pub(crate) fn parse_session_lossy(path: &Path, json: &str) -> Option<SessionRecord> {
    match serde_json::from_str(json) {
        Ok(record) => Some(record),
        Err(e) => {
            log::warn!("skipping {}: {e}", path.display());
            None
        }
    }
}

/// Resolve the data directory a child [`Command`] will use.
///
/// This is the parent of [`SessionStore::for_command`] and the root other
/// SDK-owned state (such as agent checkpoints) is stored under.
pub(crate) fn data_dir_for_command(command: &Command) -> PathBuf {
    let explicit = |name: &str| child_env(command, name).map(OsStr::to_os_string);
    let inherited = |name: &str| {
        if command.clears_env() {
            None
        } else {
            std::env::var_os(name)
        }
    };
    let effective = |name: &str| explicit(name).or_else(|| inherited(name));
    // Relative paths the child resolves against its working directory must be
    // resolved the same way here.
    let anchor = |path: PathBuf| -> PathBuf {
        match (command.working_dir(), path.is_relative()) {
            (Some(cwd), true) => cwd.join(path),
            _ => path,
        }
    };

    if let Some(value) = effective("ZS_DATA_DIR") {
        let home = effective("HOME")
            .filter(|home| !home.is_empty())
            .map(PathBuf::from)
            .or_else(dirs::home_dir);
        let data = expand_tilde_with_home(PathBuf::from(value), home);
        return anchor(data);
    }
    if let Some(xdg) = effective("XDG_DATA_HOME")
        && !xdg.is_empty()
    {
        // `dirs` only honours an absolute XDG_DATA_HOME; a relative one is
        // ignored and the HOME fallback below applies, exactly as it does
        // for the child.
        let xdg = PathBuf::from(xdg);
        if xdg.is_absolute() {
            return xdg.join("zerostack");
        }
    }
    #[cfg(unix)]
    if let Some(home) = effective("HOME").filter(|home| !home.is_empty()) {
        return anchor(data_dir_from_home(PathBuf::from(home)));
    }
    data_dir()
}

/// The data directory zerostack resolves, mirroring `session::storage::data_dir`.
pub(crate) fn data_dir() -> PathBuf {
    // zerostack treats any `ZS_DATA_DIR`, including an empty one, as the data
    // directory (an empty value means the current directory).
    if let Some(raw) = std::env::var_os("ZS_DATA_DIR") {
        return expand_tilde(PathBuf::from(raw));
    }
    let base = dirs::data_dir().unwrap_or_else(|| {
        std::env::var_os("HOME")
            .map(PathBuf::from)
            .unwrap_or_else(|| PathBuf::from("."))
    });
    base.join("zerostack")
}

#[cfg(unix)]
fn data_dir_from_home(home: PathBuf) -> PathBuf {
    #[cfg(target_os = "macos")]
    {
        home.join("Library/Application Support/zerostack")
    }
    #[cfg(not(target_os = "macos"))]
    {
        home.join(".local/share/zerostack")
    }
}

fn child_env<'a>(command: &'a Command, name: &str) -> Option<&'a OsStr> {
    command
        .extra_env()
        .iter()
        .rev()
        .find(|(key, _)| key.as_os_str() == OsStr::new(name))
        .map(|(_, value)| value.as_os_str())
}

fn expand_tilde(path: PathBuf) -> PathBuf {
    expand_tilde_with_home(path, dirs::home_dir())
}

fn expand_tilde_with_home(path: PathBuf, home: Option<PathBuf>) -> PathBuf {
    let Some(home) = home else {
        return path;
    };
    let Some(raw) = path.to_str() else {
        return path;
    };
    if raw == "~" || raw == "$HOME" {
        return home;
    }
    if let Some(rest) = raw.strip_prefix("~/") {
        return home.join(rest);
    }
    if let Some(rest) = raw.strip_prefix("$HOME/") {
        return home.join(rest);
    }
    path
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    static ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

    fn json_value() -> impl Strategy<Value = Value> {
        let leaf = prop_oneof![
            Just(Value::Null),
            any::<bool>().prop_map(Value::Bool),
            any::<i64>().prop_map(|value| Value::Number(value.into())),
            any::<String>().prop_map(Value::String),
        ];
        leaf.prop_recursive(4, 64, 8, |inner| {
            prop_oneof![
                prop::collection::vec(inner.clone(), 0..8).prop_map(Value::Array),
                prop::collection::btree_map(any::<String>(), inner, 0..8)
                    .prop_map(|entries| Value::Object(entries.into_iter().collect())),
            ]
        })
    }

    proptest! {
        #[test]
        fn arbitrary_text_never_panics(text in any::<String>()) {
            let path = Path::new("fuzz.json");
            if let Ok(record) = parse_session(path, &text) {
                let rendered = serde_json::to_string(&record).unwrap();
                parse_session(path, &rendered).expect("a parsed record must serialize and reparse");
            }
            let _ = parse_session_lossy(path, &text);
        }

        #[test]
        fn arbitrary_json_roundtrips_without_error(value in json_value()) {
            let json = serde_json::to_string(&value).unwrap();
            let path = Path::new("fuzz.json");
            if let Ok(record) = parse_session(path, &json) {
                let rendered = serde_json::to_string(&record).unwrap();
                parse_session(path, &rendered)
                    .expect("a parsed record must serialize and reparse");
            }
        }

        #[test]
        fn unknown_top_level_fields_survive(
            extras in proptest::collection::btree_map(
                proptest::string::string_regex("x_[a-z]{0,8}").unwrap(),
                json_value(),
                0..8,
            ),
        ) {
            let mut object = Map::new();
            object.insert("id".into(), Value::String("abc".into()));
            object.insert("name".into(), Value::String("sdk".into()));
            let mut message = Map::new();
            message.insert("role".into(), Value::String("user".into()));
            message.insert("content".into(), Value::String("hi".into()));
            object.insert("messages".into(), Value::Array(vec![Value::Object(message)]));
            for (key, value) in &extras {
                object.insert(key.clone(), value.clone());
            }

            let json = Value::Object(object).to_string();
            let record = parse_session(Path::new("fuzz.json"), &json).unwrap();
            for (key, value) in &extras {
                prop_assert_eq!(record.extra.get(key), Some(value));
            }

            let rendered = serde_json::to_string(&record).unwrap();
            let back = parse_session(Path::new("fuzz.json"), &rendered).unwrap();
            for (key, value) in &extras {
                prop_assert_eq!(back.extra.get(key), Some(value));
            }
        }
    }

    #[test]
    fn fuzz_mutated_sessions_never_panic() {
        const BASE: &str = r#"{
            "id": "abc",
            "name": "sdk",
            "messages": [
                {"role": "user", "content": "hi"},
                {"role": "tool_call", "content": "read", "tool": {"id": 1, "name": "read", "args": {"path": "x"}}}
            ],
            "total_cost": 0.25,
            "brand_new_top_level": {"x": true}
        }"#;
        const PALETTE: &[u8] = b"{}[]\",:0123456789abcdefghijklmnopqrstuvwxyz \n";
        let mut state = 0x9e37_79b9_7f4a_7c15_u64;
        let path = Path::new("fuzz.json");
        for _ in 0..4096 {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            let mut bytes = BASE.as_bytes().to_vec();
            for _ in 0..(state % 16) {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                if bytes.is_empty() {
                    break;
                }
                let index = (state as usize) % bytes.len();
                let replacement = PALETTE[(state >> 16) as usize % PALETTE.len()];
                match state % 3 {
                    0 => bytes[index] = replacement,
                    1 => bytes.insert(index, replacement),
                    _ => {
                        bytes.remove(index);
                    }
                }
            }
            if let Ok(text) = std::str::from_utf8(&bytes) {
                let _ = parse_session(path, text);
                let _ = parse_session_lossy(path, text);
            }
        }
    }

    struct DataDirEnv(Option<std::ffi::OsString>);

    impl DataDirEnv {
        fn set(value: &str) -> Self {
            let previous = std::env::var_os("ZS_DATA_DIR");
            unsafe { std::env::set_var("ZS_DATA_DIR", value) };
            Self(previous)
        }
    }

    impl Drop for DataDirEnv {
        fn drop(&mut self) {
            match self.0.take() {
                Some(value) => unsafe { std::env::set_var("ZS_DATA_DIR", value) },
                None => unsafe { std::env::remove_var("ZS_DATA_DIR") },
            }
        }
    }

    #[test]
    fn store_serde_roundtrips() {
        let store = SessionStore::from_sessions_dir("/tmp/sessions");
        let json = serde_json::to_string(&store).unwrap();
        let back: SessionStore = serde_json::from_str(&json).unwrap();
        assert_eq!(back, store);
    }

    #[test]
    fn empty_env_data_dir_is_the_current_directory() {
        let _guard = ENV_LOCK.lock().unwrap_or_else(|e| e.into_inner());
        let _env = DataDirEnv::set("");
        assert_eq!(SessionStore::discover().dir(), Path::new("sessions"));
    }

    #[test]
    fn newest_session_id_is_the_newest_file_not_the_newest_readable() {
        use std::time::{Duration, UNIX_EPOCH};

        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        std::fs::create_dir_all(&sessions).unwrap();
        let old = sessions.join("old.json");
        let corrupt = sessions.join("new.json");
        std::fs::write(&old, r#"{"id": "old", "name": "old"}"#).unwrap();
        std::fs::write(&corrupt, "{ not json").unwrap();
        for (path, seconds) in [(&old, 1_000), (&corrupt, 2_000)] {
            let file = std::fs::File::options().write(true).open(path).unwrap();
            file.set_times(
                std::fs::FileTimes::new().set_modified(UNIX_EPOCH + Duration::from_secs(seconds)),
            )
            .unwrap();
        }

        let store = SessionStore::from_sessions_dir(&sessions);
        assert_eq!(store.newest_session_id().unwrap(), None);
        std::fs::remove_file(&corrupt).unwrap();
        assert_eq!(store.newest_session_id().unwrap().as_deref(), Some("old"));
    }

    #[test]
    fn unknown_fields_survive() {
        let json = r#"{
            "id": "abc",
            "name": "sdk",
            "messages": [{"role": "user", "content": "hi", "future": 1}],
            "brand_new_top_level": {"x": true}
        }"#;
        let record: SessionRecord = serde_json::from_str(json).unwrap();
        assert_eq!(record.id, "abc");
        assert_eq!(record.name, "sdk");
        assert_eq!(record.messages.len(), 1);
        assert_eq!(record.messages[0].role, "user");
        assert!(record.extra.contains_key("brand_new_top_level"));
        assert!(record.messages[0].extra.contains_key("future"));
    }

    #[test]
    fn missing_fields_default() {
        let record: SessionRecord = serde_json::from_str("{}").unwrap();
        assert!(record.id.is_empty());
        assert_eq!(record.total_input_tokens, 0);
        assert!(record.messages.is_empty());
    }

    #[test]
    fn tool_records_are_typed_and_unknown_roles_survive() {
        let json = r#"{
            "id": "abc",
            "messages": [
                {"role": "tool_call", "content": "read", "tool": {"id": 1, "name": "read", "args": {"path": "x"}}},
                {"role": "tool_result", "content": "ok", "tool": {"call_id": 1, "name": "read", "truncated": true, "full_output_path": "/tmp/x"}},
                {"role": "future_role", "content": "?"}
            ]
        }"#;
        let record: SessionRecord = serde_json::from_str(json).unwrap();
        assert_eq!(record.messages[0].role, "tool_call");
        assert!(record.messages[0].is_tool_call());
        assert!(record.messages[1].is_tool_result());
        assert_eq!(record.messages[2].role, "future_role");
        assert_eq!(record.tool_calls().count(), 1);
        assert_eq!(record.tool_results().count(), 1);
    }

    #[test]
    fn tilde_expands() {
        assert_eq!(
            expand_tilde(PathBuf::from("~/x")),
            dirs::home_dir().unwrap().join("x")
        );
        assert_eq!(expand_tilde(PathBuf::from("/abs")), PathBuf::from("/abs"));
    }

    #[test]
    fn tilde_forms_match_zerostack() {
        let home = Some(PathBuf::from("/home/user"));
        for (input, expected) in [
            ("~", "/home/user"),
            ("~/x", "/home/user/x"),
            ("$HOME", "/home/user"),
            ("$HOME/x", "/home/user/x"),
        ] {
            assert_eq!(
                expand_tilde_with_home(PathBuf::from(input), home.clone()),
                PathBuf::from(expected),
                "{input}"
            );
        }
        // Other users' homes and unrelated variables are left alone.
        for input in ["~other/x", "$HOMELESS/x", "~x"] {
            assert_eq!(
                expand_tilde_with_home(PathBuf::from(input), home.clone()),
                PathBuf::from(input),
                "{input}"
            );
        }
        assert_eq!(
            expand_tilde_with_home(PathBuf::from("~/x"), None),
            PathBuf::from("~/x")
        );
    }

    #[test]
    fn token_totals_saturate() {
        let record = SessionRecord {
            total_input_tokens: u64::MAX,
            total_output_tokens: 10,
            ..SessionRecord::default()
        };
        assert_eq!(record.total_tokens(), u64::MAX);
    }

    #[test]
    fn roles_and_prompt_sources_preserve_unknown_wire_values() {
        let role: MessageRole = serde_json::from_str("\"future_role\"").unwrap();
        assert_eq!(role, MessageRole::Unknown("future_role".into()));
        assert_eq!(role, "future_role");
        assert_eq!(role.to_string(), "future_role");
        assert_eq!(
            serde_json::to_string(&role).unwrap(),
            "\"future_role\"".to_string()
        );

        let source: PromptSource = serde_json::from_str("\"project\"").unwrap();
        assert_eq!(source, PromptSource::Unknown("project".into()));
        assert_eq!(source.to_string(), "project");
        assert_eq!(
            serde_json::to_string(&source).unwrap(),
            "\"project\"".to_string()
        );
    }

    #[test]
    fn unknown_tool_records_are_opaque_and_roundtrip() {
        let json = r#"{"shape":"future","payload":{"nested":1}}"#;
        let tool: ToolRecord = serde_json::from_str(json).unwrap();
        assert!(matches!(tool, ToolRecord::Unknown(_)));
        assert_eq!(tool.name(), None);
        assert_eq!(tool.args(), None);
        assert!(!tool.is_call());
        assert!(!tool.is_result());
        assert!(!tool.is_subagent_call());

        let rendered = serde_json::to_string(&tool).unwrap();
        let back: ToolRecord = serde_json::from_str(&rendered).unwrap();
        assert_eq!(back, tool);
    }

    #[derive(Debug)]
    struct StaticSource(Vec<SessionRecord>);

    impl SessionSource for StaticSource {
        fn load(&self, id: &str) -> Result<SessionRecord> {
            self.0
                .iter()
                .find(|record| record.id == id)
                .cloned()
                .ok_or_else(|| Error::Io(std::io::Error::new(std::io::ErrorKind::NotFound, id)))
        }

        fn list(&self) -> Result<Vec<SessionRecord>> {
            Ok(self.0.clone())
        }
    }

    #[test]
    fn duplicate_ids_from_a_source_resolve_unambiguously() {
        // A source may return the same id twice, and the copies are not
        // necessarily adjacent after sorting by `updated_at`, so dedup must
        // not rely on adjacency.
        let older = SessionRecord {
            id: "same".into(),
            name: "target".into(),
            updated_at: "2024-01-01T00:00:00+00:00".into(),
            ..SessionRecord::default()
        };
        let newer = SessionRecord {
            updated_at: "2025-01-01T00:00:00+00:00".into(),
            ..older.clone()
        };
        // Interleave an unrelated record so the duplicates are not neighbours.
        let other = SessionRecord {
            id: "zzz".into(),
            name: "target".into(),
            updated_at: "2024-06-01T00:00:00+00:00".into(),
            ..SessionRecord::default()
        };
        let store = SessionStore::with_source(
            "/unused",
            Arc::new(StaticSource(vec![older, other, newer.clone()])),
        );

        let found = store.find_by_prefix("target").unwrap();
        assert_eq!(
            found
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            ["same", "zzz"],
            "a repeated id must be collapsed even when the copies are not adjacent"
        );
        assert_eq!(found[0].updated_at, newer.updated_at);
    }

    #[test]
    fn duplicate_ids_in_two_files_are_collapsed() {
        let dir = tempfile::tempdir().unwrap();
        let sessions = dir.path().join("sessions");
        write_session_file(&sessions, "aaa", "same", "2024-01-01T00:00:00Z");
        write_session_file(&sessions, "bbb", "same", "2025-01-01T00:00:00Z");
        // A different session that sorts between the two copies.
        write_session_file(&sessions, "ccc", "zzz", "2024-06-01T00:00:00Z");
        let store = SessionStore::from_sessions_dir(&sessions);

        let found = store.find_by_prefix("target").unwrap();
        assert_eq!(
            found
                .iter()
                .map(|session| session.id.as_str())
                .collect::<Vec<_>>(),
            ["same", "zzz"],
            "a repeated id must be collapsed even when the copies are not adjacent"
        );
        assert_eq!(
            found[0].updated_at, "2025-01-01T00:00:00Z",
            "the newest copy wins"
        );
    }

    fn write_session_file(dir: &Path, file: &str, id: &str, updated_at: &str) {
        std::fs::create_dir_all(dir).unwrap();
        std::fs::write(
            dir.join(format!("{file}.json")),
            format!(r#"{{"id":"{id}","name":"target","updated_at":"{updated_at}"}}"#),
        )
        .unwrap();
    }

    #[test]
    fn custom_sources_delegate_latest_and_listing() {
        let older = SessionRecord {
            id: "aaa".into(),
            updated_at: "2024-01-01T00:00:00+00:00".into(),
            ..SessionRecord::default()
        };
        let newer = SessionRecord {
            id: "bbb".into(),
            updated_at: "2025-01-01T00:00:00+00:00".into(),
            ..SessionRecord::default()
        };
        let store =
            SessionStore::with_source("/unused", Arc::new(StaticSource(vec![newer, older])));

        assert!(store.dir().ends_with("sessions"));
        assert_eq!(store.latest().unwrap().unwrap().id, "bbb");
        assert_eq!(store.list_recent(1).unwrap()[0].id, "bbb");
        assert_eq!(store.find_by_prefix("bb").unwrap()[0].id, "bbb");
        assert_eq!(store.load("aaa").unwrap().id, "aaa");
    }
}
