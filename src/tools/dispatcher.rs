use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::{Value, json};

use crate::core::types::{ContentBlock, ToolDefinition};
use crate::memory::MemoryStore;
use crate::oracle::{OracleBrief, OracleClient, OracleTaskKind};
use crate::tools::exec::{ExecOptions, run};
use crate::tools::fs::{FsTools, resolve_workspace_path};
use crate::tools::hashline::EditOp;
use crate::tools::snapshots::SnapshotStore;

const SNAPSHOTS_DISABLED: u32 = u32::MAX;

#[derive(Debug, Clone)]
pub struct FileDiffInfo {
    pub path: String,
    pub added: usize,
    pub removed: usize,
    pub patch: String,
}

#[derive(Debug, Clone)]
pub struct ToolOutcome {
    pub tool_call_id: String,
    pub name: String,
    pub content: String,
    pub is_error: bool,
    pub file_diff: Option<FileDiffInfo>,
}

pub(crate) fn emit_outcome_extras(
    sink: &dyn crate::core::events::EventSink,
    outcome: &ToolOutcome,
) {
    if let Some(diff) = &outcome.file_diff {
        sink.emit(crate::core::events::AgentEvent::FileChanged {
            path: diff.path.clone(),
            added: diff.added,
            removed: diff.removed,
            patch: diff.patch.clone(),
        });
    }
    if outcome.name == "todo"
        && !outcome.is_error
        && let Ok(value) = serde_json::from_str::<serde_json::Value>(&outcome.content)
        && let Some(items) = value.get("todos")
        && let Ok(list) = serde_json::from_value::<Vec<crate::core::types::TodoItem>>(items.clone())
    {
        sink.emit(crate::core::events::AgentEvent::TodosUpdated { items: list });
    }
}

impl ToolOutcome {
    pub fn to_block(&self) -> ContentBlock {
        ContentBlock::ToolResult {
            tool_call_id: self.tool_call_id.clone(),
            name: self.name.clone(),
            content: self.content.clone(),
            is_error: self.is_error,
        }
    }
}

fn err_content(msg: impl Into<String>) -> String {
    json!({ "error": msg.into() }).to_string()
}

/// Attach hook-provided context to a tool result without hiding the result.
fn append_hook_context(content: &mut String, context: &[String]) {
    if context.is_empty() {
        return;
    }
    content.push_str("\n\n[hook context]\n");
    content.push_str(&context.join("\n"));
}

fn edit_example(legacy: bool) -> &'static str {
    if legacy {
        "{\"path\":\"src/main.rs\",\"ops\":[{\"op\":\"replace\",\"start\":\"2#NY\",\"end\":\"2#NY\",\"content\":\"new line\"}]}"
    } else {
        "{\"path\":\"src/main.rs\",\"ops\":[{\"op\":\"replace\",\"start\":\"2\",\"content\":\"new line\"}]}"
    }
}

fn ok_content(v: Value) -> String {
    v.to_string()
}

fn edit_definition(legacy: bool) -> ToolDefinition {
    let (description, ops_description, example) = if legacy {
        (
            "Apply hashline edits (replace / insert_after / insert_before / delete). \
             Example ops: [{\"op\":\"replace\",\"start\":\"2#NY\",\"end\":\"2#NY\",\"content\":\"new line\"}] \
             (anchors must be strings like \"2#NY\" from read, never bare integers).",
            "Example ops: [{\"op\":\"replace\",\"start\":\"2#NY\",\"end\":\"2#NY\",\"content\":\"new line\"}] (anchors must be strings like \"2#NY\" from read, never bare integers). `end` may be omitted for single-line replace/delete.",
            json!([[
                {"op": "replace", "start": "2#NY", "end": "2#NY", "content": "new line"}
            ]]),
        )
    } else {
        (
            "Apply line edits (replace / insert_after / insert_before / delete). \
             Address a line by its line number from read, e.g. \"12\", or by an anchor \"12#NY\". \
             Every operation takes the line field `start` (`target` and `line` work too). \
             A replace inherits the original indentation when content is flush-left. \
             Example ops: [{\"op\":\"replace\",\"start\":\"12\",\"content\":\"new line\"}].",
            "Example ops: [{\"op\":\"replace\",\"start\":\"12\",\"content\":\"new line\"}, \
             {\"op\":\"insert_after\",\"start\":\"12\",\"content\":\"extra line\"}, \
             {\"op\":\"delete\",\"start\":\"14\"}]. `end` is optional for replace/delete.",
            json!([[
                {"op": "replace", "start": "12", "content": "new line"},
                {"op": "insert_after", "start": "12", "content": "extra line"}
            ]]),
        )
    };
    ToolDefinition {
        name: "edit".into(),
        description: description.into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "path": {"type": "string"},
                "ops": {
                    "type": "array",
                    "description": ops_description,
                    "items": {"type": "object"},
                    "examples": example
                }
            },
            "required": ["path", "ops"]
        }),
    }
}

const ANCHOR_FIELDS: [&str; 5] = ["start", "end", "target", "line", "end_line"];

fn stringify_anchor_fields(ops: Value) -> Value {
    let Value::Array(items) = ops else {
        return ops;
    };
    Value::Array(
        items
            .into_iter()
            .map(|item| {
                let Value::Object(mut object) = item else {
                    return item;
                };
                for field in ANCHOR_FIELDS {
                    if let Some(value) = object.get_mut(field)
                        && !value.is_string()
                        && let Some(n) = value.as_u64()
                    {
                        *value = Value::String(n.to_string());
                    }
                }
                Value::Object(object)
            })
            .collect(),
    )
}

fn normalize_ops(value: Value) -> Result<Value, serde_json::Error> {
    let value = match value {
        Value::String(raw) => serde_json::from_str::<Value>(&raw)?,
        other => other,
    };
    match value {
        Value::Object(object) => Ok(Value::Array(vec![Value::Object(object)])),
        other => Ok(other),
    }
}

/// What the main agent asks a subagent to do.
#[derive(Debug, Clone)]
pub struct SubagentSpec {
    pub prompt: String,
    pub mode: String,
    pub epoch_percent: Option<u8>,
    pub model: String,
    pub max_steps: Option<usize>,
}

/// Runs a nested agent loop for the `subagent` tool. Implemented outside the
/// dispatcher so tools stay independent from providers and modes.
#[async_trait::async_trait]
pub trait SubagentRunner: Send + Sync {
    async fn run_subagent(&self, spec: SubagentSpec) -> Result<String, String>;
}

pub struct ToolRegistry {
    workspace_root: PathBuf,
    approvals: std::sync::atomic::AtomicBool,
    plan_mode: std::sync::atomic::AtomicBool,
    fs: Arc<Mutex<FsTools>>,
    exec_opts: ExecOptions,
    defs: HashMap<String, ToolDefinition>,
    snapshots: Mutex<SnapshotStore>,
    snapshot_step: AtomicU32,
    goal: Mutex<String>,
    session: Mutex<String>,
    oracle: Option<Arc<OracleClient>>,
    subagent: Option<Arc<dyn SubagentRunner>>,
    skills: crate::skills::SkillCatalog,
    hooks: crate::hooks::HookRegistry,
    mcp: Option<Arc<crate::mcp::McpManager>>,
    /// Tools hidden from the prompt until `tool_search` reveals them.
    deferred: Mutex<std::collections::HashSet<String>>,
    revealed: Mutex<std::collections::HashSet<String>>,
    hashline_legacy: bool,
}

impl ToolRegistry {
    pub fn new(workspace_root: impl Into<PathBuf>) -> Self {
        let workspace_root = workspace_root.into();
        let skills = crate::skills::SkillCatalog::discover(&workspace_root);
        let defs = Self::build_definitions();
        let mut by_name = HashMap::new();
        for d in defs {
            by_name.insert(d.name.clone(), d);
        }
        if !skills.is_empty() {
            let def = skill_definition(&skills);
            by_name.insert(def.name.clone(), def);
        }
        Self {
            approvals: std::sync::atomic::AtomicBool::new(false),
            plan_mode: std::sync::atomic::AtomicBool::new(false),
            fs: Arc::new(Mutex::new(FsTools::new(workspace_root.clone()))),
            exec_opts: ExecOptions {
                artifact_dir: workspace_root.join(".trine/artifacts"),
                ..ExecOptions::default()
            },
            workspace_root,
            defs: by_name,
            snapshots: Mutex::new(SnapshotStore::new()),
            snapshot_step: AtomicU32::new(SNAPSHOTS_DISABLED),
            goal: Mutex::new(String::new()),
            session: Mutex::new(String::new()),
            oracle: None,
            subagent: None,
            skills,
            hooks: crate::hooks::HookRegistry::default(),
            mcp: None,
            deferred: Mutex::new(std::collections::HashSet::new()),
            revealed: Mutex::new(std::collections::HashSet::new()),
            hashline_legacy: false,
        }
    }

    /// Register the connected MCP servers. Their tools are deferred by
    /// default: the prompt only carries `tool_search` until the model asks
    /// for one by intent.
    pub fn set_mcp(&mut self, manager: Arc<crate::mcp::McpManager>) {
        let definitions = manager.cached_definitions();
        let names: Vec<String> = definitions
            .iter()
            .map(|definition| definition.name.clone())
            .collect();
        for definition in definitions {
            self.defs.insert(definition.name.clone(), definition);
        }
        self.mcp = Some(manager);
        if !names.is_empty() {
            self.defer_tools(names);
        }
    }

    pub fn mcp(&self) -> Option<&Arc<crate::mcp::McpManager>> {
        self.mcp.as_ref()
    }

    /// Hide tools behind `tool_search`.
    pub fn defer_tools(&mut self, names: impl IntoIterator<Item = String>) {
        let mut any = false;
        if let Ok(mut deferred) = self.deferred.lock() {
            for name in names {
                if self.defs.contains_key(&name) {
                    deferred.insert(name);
                    any = true;
                }
            }
        }
        if any && !self.defs.contains_key("tool_search") {
            let definition = tool_search_definition();
            self.defs.insert(definition.name.clone(), definition);
        }
    }

    pub fn deferred_tools(&self) -> Vec<String> {
        self.deferred
            .lock()
            .map(|deferred| {
                let mut names: Vec<String> = deferred.iter().cloned().collect();
                names.sort();
                names
            })
            .unwrap_or_default()
    }

    pub fn revealed_tools(&self) -> Vec<String> {
        self.revealed
            .lock()
            .map(|revealed| {
                let mut names: Vec<String> = revealed.iter().cloned().collect();
                names.sort();
                names
            })
            .unwrap_or_default()
    }

    /// Install lifecycle hooks (config-driven shell commands).
    pub fn set_hooks(&mut self, specs: Vec<crate::hooks::HookSpec>) {
        self.hooks = crate::hooks::HookRegistry::new(specs);
    }

    pub fn hooks(&self) -> &crate::hooks::HookRegistry {
        &self.hooks
    }

    /// Replace the discovered skill catalog (used by tests and embedders).
    pub fn set_skills(&mut self, skills: crate::skills::SkillCatalog) {
        self.skills = skills;
        if self.skills.is_empty() {
            self.defs.remove("skill");
        } else {
            let def = skill_definition(&self.skills);
            self.defs.insert(def.name.clone(), def);
        }
    }

    pub fn skills(&self) -> &crate::skills::SkillCatalog {
        &self.skills
    }

    pub fn set_hashline_legacy(&mut self, enable: bool) {
        self.hashline_legacy = enable;
        if let Ok(mut fs) = self.fs.lock() {
            fs.set_hashline_legacy(enable);
        }
        self.defs
            .insert("edit".to_string(), edit_definition(enable));
    }

    pub fn hashline_legacy(&self) -> bool {
        self.hashline_legacy
    }

    pub fn set_approvals(&self, enabled: bool) {
        self.approvals
            .store(enabled, std::sync::atomic::Ordering::SeqCst);
    }

    pub fn approvals_enabled(&self) -> bool {
        self.approvals.load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn with_oracle(mut self, client: Arc<OracleClient>) -> Self {
        self.oracle = Some(client);
        self
    }

    pub fn set_oracle(&mut self, client: Arc<OracleClient>) {
        self.oracle = Some(client);
        if let Some(def) = oracle_definition()
            && !self.defs.contains_key("ask_oracle")
        {
            self.defs.insert(def.name.clone(), def);
        }
    }

    pub fn oracle(&self) -> Option<&Arc<OracleClient>> {
        self.oracle.as_ref()
    }

    pub fn set_subagent(&mut self, runner: Arc<dyn SubagentRunner>) {
        self.subagent = Some(runner);
        if !self.defs.contains_key("subagent") {
            let def = subagent_definition();
            self.defs.insert(def.name.clone(), def);
        }
    }

    pub fn workspace_root(&self) -> &PathBuf {
        &self.workspace_root
    }

    pub fn set_step(&self, step_id: u32) {
        self.snapshot_step.store(step_id, Ordering::Relaxed);
    }

    pub fn set_plan_mode(&self, on: bool) {
        self.plan_mode.store(on, Ordering::Relaxed);
    }

    pub fn plan_enabled(&self) -> bool {
        self.plan_mode.load(Ordering::Relaxed)
    }

    pub fn set_goal(&self, goal: &str) {
        if let Ok(mut slot) = self.goal.lock() {
            *slot = goal.to_string();
        }
    }

    pub fn goal(&self) -> String {
        self.goal
            .lock()
            .map(|goal| goal.clone())
            .unwrap_or_default()
    }

    pub fn set_session(&self, session: &str) {
        if let Ok(mut slot) = self.session.lock() {
            *slot = session.to_string();
        }
    }

    fn session_key(&self) -> String {
        self.session
            .lock()
            .map(|session| session.clone())
            .unwrap_or_default()
    }

    pub fn current_step(&self) -> Option<u32> {
        match self.snapshot_step.load(Ordering::Relaxed) {
            SNAPSHOTS_DISABLED => None,
            step => Some(step),
        }
    }

    pub fn rollback_step(&self, step_id: u32) -> Result<Vec<String>, String> {
        let mut snapshots = self
            .snapshots
            .lock()
            .map_err(|_| "snapshot lock poisoned".to_string())?;
        snapshots
            .rollback_step(step_id, &self.workspace_root)
            .map_err(|e| e.to_string())
    }

    pub fn undo_last_step(&self) -> Result<Option<u32>, String> {
        let mut snapshots = self
            .snapshots
            .lock()
            .map_err(|_| "snapshot lock poisoned".to_string())?;
        snapshots
            .undo_last_step(&self.workspace_root)
            .map_err(|e| e.to_string())
    }

    fn capture_snapshot(&self, user_path: &str) -> Result<(), String> {
        let Some(step_id) = self.current_step() else {
            return Ok(());
        };
        let abs_path =
            resolve_workspace_path(&self.workspace_root, user_path).map_err(|e| e.to_string())?;
        let mut snapshots = self
            .snapshots
            .lock()
            .map_err(|_| "snapshot lock poisoned".to_string())?;
        snapshots
            .capture_before_write(step_id, user_path, &abs_path)
            .map_err(|e| e.to_string())
    }

    /// Rank the deferred tool catalog by intent and reveal the matches so
    /// they become callable by name.
    fn search_tools(&self, query: &str, limit: usize) -> Result<String, String> {
        let deferred = self.deferred_tools();
        let docs: Vec<crate::tools::tool_search::SearchDoc> = deferred
            .iter()
            .filter_map(|name| self.defs.get(name))
            .map(crate::tools::tool_search::SearchDoc::from_definition)
            .collect();
        let hits = crate::tools::tool_search::rank(query, &docs, limit);
        if hits.is_empty() {
            return Ok(ok_content(json!({
                "matches": [],
                "note": "no deferred tool matched; try different words"
            })));
        }
        let mut matches = Vec::with_capacity(hits.len());
        if let Ok(mut revealed) = self.revealed.lock() {
            for index in hits {
                let name = &docs[index].name;
                revealed.insert(name.clone());
                if let Some(definition) = self.defs.get(name) {
                    matches.push(definition.clone());
                }
            }
        }
        Ok(ok_content(json!({
            "matches": matches,
            "note": "these tools are now callable by name"
        })))
    }

    pub fn definitions(&self) -> Vec<ToolDefinition> {
        let deferred = self
            .deferred
            .lock()
            .map(|deferred| deferred.clone())
            .unwrap_or_default();
        let revealed = self
            .revealed
            .lock()
            .map(|revealed| revealed.clone())
            .unwrap_or_default();
        let mut v: Vec<ToolDefinition> = self
            .defs
            .values()
            .filter(|definition| {
                !deferred.contains(&definition.name) || revealed.contains(&definition.name)
            })
            .cloned()
            .collect();
        if !deferred.is_empty() && !v.iter().any(|definition| definition.name == "tool_search") {
            v.push(tool_search_definition());
        }
        if self.oracle.is_some()
            && let Some(def) = oracle_definition()
            && !v.iter().any(|existing| existing.name == def.name)
        {
            v.push(def);
        }
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    fn build_definitions() -> Vec<ToolDefinition> {
        vec![
            ToolDefinition {
                name: "read".into(),
                description: "Read file lines in LINE#HASH:content form. Long files (>250 lines) \
                              start with an outline (signatures + line numbers) and their first 30 \
                              lines; then call read(path, start_line, limit) for exact lines or \
                              raw=true to skip the outline."
                    .into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "start_line": {"type": "integer"},
                        "limit": {"type": "integer", "default": 300},
                        "raw": {"type": "boolean", "default": false}
                    },
                    "required": ["path"]
                }),
            },
            ToolDefinition {
                name: "write".into(),
                description: "Create a file; existing non-empty files need overwrite: true.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "path": {"type": "string"},
                        "content": {"type": "string"},
                        "overwrite": {"type": "boolean", "default": false}
                    },
                    "required": ["path", "content"]
                }),
            },
            edit_definition(false),
            ToolDefinition {
                name: "todo".into(),
                description: "Maintain the plan for the current task: replace the whole list                      with items {content, status: pending|in_progress|completed|cancelled}.                      The list persists in the workspace: while items are pending/in_progress it is                      injected into your context every turn, so keep it current. Mark an item                      in_progress before starting it and completed right after finishing.                      Call with an empty list to clear the plan."
                    .into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "todos": {
                            "type": "array",
                            "items": {
                                "type": "object",
                                "properties": {
                                    "content": {"type": "string"},
                                    "status": {"type": "string", "enum": ["pending", "in_progress", "completed", "cancelled"]}
                                },
                                "required": ["content", "status"]
                            }
                        }
                    },
                    "required": ["todos"]
                }),
            },
            ToolDefinition {
                name: "bash".into(),
                description: "Run a shell command in an isolated process group with timeouts."
                    .into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"command": {"type": "string"}},
                    "required": ["command"]
                }),
            },
            ToolDefinition {
                name: "glob".into(),
                description: "Find files by glob pattern, respecting .gitignore.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"pattern": {"type": "string"}},
                    "required": ["pattern"]
                }),
            },
            ToolDefinition {
                name: "grep".into(),
                description: "Regex search across the workspace with a result cap.".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {
                        "pattern": {"type": "string"},
                        "path": {"type": "string"}
                    },
                    "required": ["pattern"]
                }),
            },
        ]
    }

    fn run_sync(&self, name: &str, args: &Value) -> Result<String, String> {
        let mut fs = self
            .fs
            .lock()
            .map_err(|_| "workspace lock poisoned".to_string())?;
        match name {
            "read" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or("missing `path`")?;
                let start = args
                    .get("start_line")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let limit = args
                    .get("limit")
                    .and_then(Value::as_u64)
                    .map(|v| v as usize);
                let raw = args.get("raw").and_then(Value::as_bool).unwrap_or(false);
                let outline = if start.is_none() && !raw {
                    std::fs::read_to_string(
                        resolve_workspace_path(&self.workspace_root, path)
                            .map_err(|e| e.to_string())?,
                    )
                    .ok()
                    .filter(|text| text.lines().count() > crate::tools::fs::OUTLINE_MIN_LINES)
                    .and_then(|_| {
                        let rel = path.trim_start_matches("./");
                        MemoryStore::open(&self.workspace_root)
                            .ok()
                            .and_then(|mut store| {
                                let _ = store.sync_workspace();
                                store.ast_outline(rel)
                            })
                    })
                } else {
                    None
                };
                let goal = self.goal();
                let out = fs
                    .read_with_outline(path, start, limit, outline.as_ref(), &goal)
                    .map_err(|e| e.to_string())?;
                Ok(out.body)
            }
            "write" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or("missing `path`")?;
                let content = args
                    .get("content")
                    .and_then(Value::as_str)
                    .ok_or("missing `content`")?;
                let overwrite = args
                    .get("overwrite")
                    .and_then(Value::as_bool)
                    .unwrap_or(false);
                self.capture_snapshot(path)?;
                fs.write(path, content, overwrite)
                    .map_err(|e| e.to_string())
            }
            "edit" => {
                let path = args
                    .get("path")
                    .and_then(Value::as_str)
                    .ok_or("missing `path`")?;
                let example = edit_example(self.hashline_legacy);
                let ops_val = args
                    .get("ops")
                    .ok_or_else(|| format!("missing `ops`. Example: {example}"))?;
                let mut ops_val = normalize_ops(ops_val.clone())
                    .map_err(|e| format!("invalid `ops`: {e}. Example: {example}"))?;
                if !self.hashline_legacy {
                    ops_val = stringify_anchor_fields(ops_val);
                }
                let ops: Vec<EditOp> = serde_json::from_value(ops_val)
                    .map_err(|e| format!("invalid `ops`: {e}. Example: {example}"))?;
                self.capture_snapshot(path)?;
                let outcome = fs.edit(path, &ops).map_err(|e| e.to_string())?;
                Ok(ok_content(outcome.to_json()))
            }
            "glob" => {
                let pattern = args
                    .get("pattern")
                    .and_then(Value::as_str)
                    .ok_or("missing `pattern`")?;
                let hits = fs.glob(pattern).map_err(|e| e.to_string())?;
                Ok(ok_content(json!({ "count": hits.len(), "files": hits })))
            }
            "grep" => {
                let pattern = args
                    .get("pattern")
                    .and_then(Value::as_str)
                    .ok_or("missing `pattern`")?;
                let path = args.get("path").and_then(Value::as_str);
                let hits = fs.grep(pattern, path).map_err(|e| e.to_string())?;
                Ok(ok_content(json!({ "count": hits.len(), "hits": hits })))
            }
            other => Err(format!("unknown sync tool: {other}")),
        }
    }

    pub async fn call(&self, tool_call_id: &str, name: &str, args: &Value) -> ToolOutcome {
        // Hooks run before the harness permission check, as the policy layer
        // above it: a hook may deny, require approval, rewrite the arguments
        // or add context.
        let mut owned_args = args.clone();
        let mut hook_context: Vec<String> = Vec::new();
        if !self.hooks.is_empty() {
            let report = self.hooks.run_pre_tool(name, &owned_args).await;
            hook_context.extend(report.context.iter().cloned());
            if let Some(rewritten) = report.args_override.clone() {
                owned_args = rewritten;
            }
            if let Some(reason) = report.deny_reason() {
                return ToolOutcome {
                    tool_call_id: tool_call_id.to_string(),
                    name: name.to_string(),
                    content: err_content(format!("blocked by hook: {reason}")),
                    is_error: true,
                    file_diff: None,
                };
            }
            if let Some(reason) = report.ask_reason()
                && !self.approvals_enabled()
            {
                return ToolOutcome {
                    tool_call_id: tool_call_id.to_string(),
                    name: name.to_string(),
                    content: err_content(format!("hook requires approval: {reason}")),
                    is_error: true,
                    file_diff: None,
                };
            }
        }
        let args = &owned_args;
        if self.plan_enabled() && matches!(name, "edit" | "write") {
            return ToolOutcome {
                tool_call_id: tool_call_id.to_string(),
                name: name.to_string(),
                content: err_content(
                    "plan mode: file edits are blocked — finish presenting your plan; the user switches back to build mode to apply it",
                ),
                is_error: true,
                file_diff: None,
            };
        }
        let result = match name {
            "bash" => match args.get("command").and_then(Value::as_str) {
                None => Err("missing `command`".to_string()),
                Some(cmd) => match run(cmd, &self.exec_opts).await {
                    Ok(out) => Ok(ok_content(out.to_json())),
                    Err(e) => Err(e.to_string()),
                },
            },
            "read" | "write" | "edit" | "glob" | "grep" => self.run_sync(name, args),
            "todo" => {
                crate::tools::todo::set_todos(&self.workspace_root, &self.session_key(), args)
            }
            "subagent" => {
                let spec = args
                    .get("prompt")
                    .and_then(Value::as_str)
                    .filter(|prompt| !prompt.trim().is_empty())
                    .map(|prompt| SubagentSpec {
                        prompt: prompt.to_string(),
                        mode: args
                            .get("mode")
                            .and_then(Value::as_str)
                            .unwrap_or("stateless")
                            .to_string(),
                        epoch_percent: args
                            .get("epoch_percent")
                            .and_then(Value::as_u64)
                            .map(|percent| percent.clamp(1, 95) as u8),
                        model: args
                            .get("model")
                            .and_then(Value::as_str)
                            .unwrap_or("default")
                            .to_string(),
                        max_steps: args
                            .get("max_steps")
                            .and_then(Value::as_u64)
                            .map(|steps| steps as usize),
                    })
                    .ok_or_else(|| "missing `prompt`".to_string());
                match (spec, self.subagent.as_ref()) {
                    (Ok(spec), Some(runner)) => runner.run_subagent(spec).await,
                    (Ok(_), None) => Err("subagent is not configured".into()),
                    (Err(error), _) => Err(error),
                }
            }
            "ask_oracle" => match self.oracle.as_deref() {
                Some(client) => ask_oracle(client, args, self.workspace_root()).await,
                None => Err("ask_oracle is not configured (run with --oracle bridge|relay)".into()),
            },
            "skill" => match args.get("name").and_then(Value::as_str) {
                Some(name) => self.skills.load(name),
                None => Err("missing `name`".to_string()),
            },
            "tool_search" => match args.get("query").and_then(Value::as_str) {
                Some(query) => {
                    let limit = args
                        .get("limit")
                        .and_then(Value::as_u64)
                        .unwrap_or(8)
                        .clamp(1, 20) as usize;
                    self.search_tools(query, limit)
                }
                None => Err("missing `query`".to_string()),
            },
            other if other.starts_with("mcp__") => match &self.mcp {
                Some(manager) => manager.call(other, args).await,
                None => Err(format!(
                    "MCP tool `{other}` is not available: no MCP server connected"
                )),
            },
            other => {
                let definitions = self.definitions();
                let names: Vec<&str> = definitions
                    .iter()
                    .map(|definition| definition.name.as_str())
                    .collect();
                match crate::core::reliability::closest_name(other, &names) {
                    Some(suggestion) => Err(format!(
                        "unknown tool: {other} (did you mean `{suggestion}`?)"
                    )),
                    None => Err(format!("unknown tool: {other}")),
                }
            }
        };
        match result {
            Ok(content) => {
                let file_diff = if matches!(name, "write" | "edit") {
                    self.file_diff_for(name, args).ok().flatten()
                } else {
                    None
                };
                // bash already spills inside exec::run; every other bulky
                // tool result goes through the same artifact pointer path.
                let mut content = if name == "bash" {
                    content
                } else {
                    crate::tools::exec::spill_tool_result(content, &self.exec_opts, name)
                };
                let mut is_error = false;
                if !self.hooks.is_empty() {
                    let report = self.hooks.run_post_tool(name, args, &content, false).await;
                    hook_context.extend(report.context.iter().cloned());
                    if let Some(reason) = report.deny_reason() {
                        content = err_content(format!("result rejected by hook: {reason}"));
                        is_error = true;
                    }
                }
                append_hook_context(&mut content, &hook_context);
                ToolOutcome {
                    tool_call_id: tool_call_id.to_string(),
                    name: name.to_string(),
                    content,
                    is_error,
                    file_diff,
                }
            }
            Err(msg) => {
                let mut content = err_content(msg);
                if !self.hooks.is_empty() {
                    let report = self.hooks.run_post_tool(name, args, &content, true).await;
                    hook_context.extend(report.context.iter().cloned());
                }
                append_hook_context(&mut content, &hook_context);
                ToolOutcome {
                    tool_call_id: tool_call_id.to_string(),
                    name: name.to_string(),
                    content,
                    is_error: true,
                    file_diff: None,
                }
            }
        }
    }

    fn file_diff_for(&self, _name: &str, args: &Value) -> Result<Option<FileDiffInfo>, String> {
        let Some(path) = args.get("path").and_then(Value::as_str) else {
            return Ok(None);
        };
        let abs = resolve_workspace_path(&self.workspace_root, path).map_err(|e| e.to_string())?;
        let Ok(post) = std::fs::read_to_string(&abs) else {
            return Ok(None);
        };
        let step = self.current_step().unwrap_or(SNAPSHOTS_DISABLED);
        let pre = self
            .snapshots
            .lock()
            .map_err(|_| "snapshot lock poisoned".to_string())?
            .pre_image(step, path)
            .unwrap_or_default();
        let stats = crate::tools::diff::unified(&pre, &post, path);
        Ok(Some(FileDiffInfo {
            path: path.to_string(),
            added: stats.added,
            removed: stats.removed,
            patch: stats.patch,
        }))
    }
}

fn tool_search_definition() -> ToolDefinition {
    ToolDefinition {
        name: "tool_search".into(),
        description: "Search the deferred tool catalog by intent (for example \"send email\" \
                      or \"query postgres\"). Matching tool definitions are returned and become \
                      callable by name. Use it when you need a capability that is not in the \
                      current tool list."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "query": {"type": "string", "description": "What you want to do, in plain words"},
                "limit": {"type": "integer", "default": 8, "minimum": 1, "maximum": 20}
            },
            "required": ["query"]
        }),
    }
}

fn skill_definition(catalog: &crate::skills::SkillCatalog) -> ToolDefinition {
    let names = catalog.names().join(", ");
    ToolDefinition {
        name: "skill".into(),
        description: format!(
            "Load the full instructions of one installed skill by name. The catalog in your \
             system prompt lists what each skill does; only load one when the task matches it. \
             Available: {names}."
        ),
        parameters: json!({
            "type": "object",
            "properties": {
                "name": {"type": "string", "description": "Exact skill name from the catalog"}
            },
            "required": ["name"]
        }),
    }
}

fn subagent_definition() -> ToolDefinition {
    ToolDefinition {
        name: "subagent".into(),
        description: "Delegate a scoped, self-contained task to a fresh subagent with its own \
                      context and tools. It does NOT see this conversation: put everything it \
                      needs into `prompt` (goal, files, constraints, what to return). Choose its \
                      `mode` (basic / stateless / hybrid with epoch_percent) and `model` \
                      (default = the main model, oracle = the external oracle model). It returns \
                      a final report; use it for parallel-ish exploration, a second opinion, or \
                      to keep bulky work out of your context."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "prompt": {"type": "string", "description": "Complete task brief: goal, relevant paths, constraints, expected output"},
                "mode": {"type": "string", "enum": ["basic", "stateless", "hybrid"], "default": "stateless"},
                "epoch_percent": {"type": "integer", "minimum": 1, "maximum": 95, "description": "Hybrid epoch threshold (only for mode=hybrid)"},
                "model": {"type": "string", "default": "default", "description": "'default' for the main model, 'oracle' for a single external-oracle request (mode is ignored), or a model id"},
                "max_steps": {"type": "integer", "minimum": 1, "description": "Optional step cap for the subagent (default 12)"}
            },
            "required": ["prompt"]
        }),
    }
}

fn oracle_definition() -> Option<ToolDefinition> {
    Some(ToolDefinition {
        name: "ask_oracle".into(),
        description: "Escalate to an independent external senior model when you are stuck or a \
                      second opinion is worth it. It has no tools and cannot see this session: \
                      everything it knows is what you put in the brief. It answers with one \
                      concrete next action. Use it after a repeated failure, an ambiguous design \
                      choice, or when reviewing a diff; do not use it for routine steps. Always \
                      include the exact error, what you already tried, and only the relevant code."
            .into(),
        parameters: json!({
            "type": "object",
            "properties": {
                "mode": {
                    "type": "string",
                    "enum": ["plan", "debug", "diff_review"],
                    "default": "debug",
                    "description": "plan = choose an approach; debug = explain/fix a failure; diff_review = review the pending change"
                },
                "goal": {"type": "string", "description": "One concrete question or objective for the oracle"},
                "constraints": {"type": "array", "items": {"type": "string"}, "description": "Rules the answer must respect (no new deps, keep API, ...)"},
                "relevant_code": {"type": "string", "description": "Code or diff to attach inline"},
                "files": {"type": "array", "items": {"type": "string"}, "description": "Workspace-relative paths to attach instead of pasting them"},
                "include_diff": {"type": "boolean", "description": "Attach the current git diff of the workspace"},
                "exact_error": {"type": "string", "description": "Verbatim compiler/test/runtime error"},
                "already_tried": {"type": "array", "items": {"type": "string"}, "description": "Attempts that failed, so the oracle does not repeat them"}
            },
            "required": ["goal"]
        }),
    })
}

const ORACLE_MAX_FILE_CHARS: usize = 16_000;
const ORACLE_MAX_DIFF_CHARS: usize = 12_000;
const ORACLE_MAX_CODE_CHARS: usize = 48_000;

async fn ask_oracle(
    client: &OracleClient,
    args: &Value,
    workspace: &Path,
) -> Result<String, String> {
    let goal = args
        .get("goal")
        .and_then(Value::as_str)
        .filter(|goal| !goal.trim().is_empty())
        .ok_or("missing `goal`")?;
    let mode = args
        .get("mode")
        .and_then(Value::as_str)
        .and_then(OracleTaskKind::parse)
        .unwrap_or(OracleTaskKind::Debug);
    let strings = |key: &str| -> Vec<String> {
        args.get(key)
            .and_then(Value::as_array)
            .map(|items| {
                items
                    .iter()
                    .filter_map(Value::as_str)
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    };
    let code = oracle_code(args, workspace);
    let mut brief = OracleBrief::new(mode, goal)
        .with_constraints(strings("constraints"))
        .with_tried(strings("already_tried"))
        .with_code(code);
    if let Some(error) = args.get("exact_error").and_then(Value::as_str) {
        brief = brief.with_error(error);
    }
    let answer = client
        .ask_blocking(&brief)
        .await
        .map_err(|e| e.to_string())?;
    Ok(ok_content(json!({
        "oracle_mode": client.mode_str(),
        "oracle_model": client.model(),
        "answer": answer
    })))
}

/// Build the code/diff attachment for an oracle brief from inline code plus
/// `files` (workspace-relative, sandboxed) and `include_diff`.
fn oracle_code(args: &Value, workspace: &Path) -> String {
    let mut code = args
        .get("relevant_code")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .to_string();
    if let Some(files) = args.get("files").and_then(Value::as_array) {
        for file in files.iter().filter_map(Value::as_str) {
            if code.chars().count() >= ORACLE_MAX_CODE_CHARS {
                break;
            }
            let path = match resolve_workspace_path(workspace, file) {
                Ok(path) => path,
                Err(error) => {
                    code.push_str(&format!("\n--- {file} (unavailable: {error}) ---\n"));
                    continue;
                }
            };
            match std::fs::read_to_string(&path) {
                Ok(text) => {
                    let text: String = text.chars().take(ORACLE_MAX_FILE_CHARS).collect();
                    code.push_str(&format!("\n--- {file} ---\n{text}\n"));
                }
                Err(error) => {
                    code.push_str(&format!("\n--- {file} (unreadable: {error}) ---\n"));
                }
            }
        }
    }
    if args
        .get("include_diff")
        .and_then(Value::as_bool)
        .unwrap_or(false)
    {
        match std::process::Command::new("git")
            .arg("diff")
            .current_dir(workspace)
            .output()
        {
            Ok(out) if out.status.success() => {
                let diff = String::from_utf8_lossy(&out.stdout);
                let diff: String = diff.chars().take(ORACLE_MAX_DIFF_CHARS).collect();
                if !diff.trim().is_empty() {
                    code.push_str(&format!("\n--- git diff ---\n{diff}\n"));
                }
            }
            Ok(out) => code.push_str(&format!(
                "\n--- git diff failed (exit {}) ---\n",
                out.status.code().unwrap_or(-1)
            )),
            Err(error) => code.push_str(&format!("\n--- git diff unavailable: {error} ---\n")),
        }
    }
    code.chars().take(ORACLE_MAX_CODE_CHARS).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn skill_tool_lists_and_loads_installed_skills() {
        let dir = tempfile::tempdir().unwrap();
        let skill_dir = dir.path().join(".trine/skills/pdf");
        std::fs::create_dir_all(&skill_dir).unwrap();
        std::fs::write(
            skill_dir.join("SKILL.md"),
            "---\nname: pdf\ndescription: Work with PDF files\n---\nUse pdftotext first.\n",
        )
        .unwrap();
        let mut reg = ToolRegistry::new(dir.path());
        let catalog = crate::skills::SkillCatalog::discover_in(vec![(
            dir.path().join(".trine/skills"),
            crate::skills::SkillSource::Workspace,
        )]);
        reg.set_skills(catalog);
        let definitions = reg.definitions();
        assert!(
            definitions
                .iter()
                .any(|definition| definition.name == "skill"),
            "the skill tool is advertised when skills exist"
        );
        let out = reg.call("c1", "skill", &json!({"name": "pdf"})).await;
        assert!(!out.is_error, "{:?}", out.content);
        assert!(out.content.contains("Use pdftotext first."));
        let missing = reg.call("c2", "skill", &json!({"name": "nope"})).await;
        assert!(missing.is_error);
        assert!(missing.content.contains("unknown skill"));

        // Dropping the catalog also removes the tool.
        reg.set_skills(crate::skills::SkillCatalog::default());
        assert!(
            !reg.definitions()
                .iter()
                .any(|definition| definition.name == "skill")
        );
    }

    #[tokio::test]
    async fn deferred_tools_are_hidden_until_tool_search_reveals_them() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = ToolRegistry::new(dir.path());
        reg.defer_tools(["grep".to_string()]);
        let definitions = reg.definitions();
        assert!(
            !definitions
                .iter()
                .any(|definition| definition.name == "grep"),
            "deferred tool must not be in the prompt"
        );
        assert!(
            definitions
                .iter()
                .any(|definition| definition.name == "tool_search"),
            "tool_search is advertised while tools are deferred"
        );
        assert_eq!(reg.deferred_tools(), vec!["grep".to_string()]);
        let out = reg
            .call("c1", "tool_search", &json!({"query": "regex search files"}))
            .await;
        assert!(!out.is_error, "{:?}", out.content);
        let value: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(value["matches"][0]["name"], "grep");
        assert!(reg.revealed_tools().contains(&"grep".to_string()));
        assert!(
            reg.definitions()
                .iter()
                .any(|definition| definition.name == "grep"),
            "a revealed tool becomes callable"
        );
        let miss = reg
            .call("c2", "tool_search", &json!({"query": "send email"}))
            .await;
        let value: Value = serde_json::from_str(&miss.content).unwrap();
        assert_eq!(value["matches"], json!([]));
        let bad = reg.call("c3", "tool_search", &json!({})).await;
        assert!(bad.is_error);
    }

    #[tokio::test]
    async fn write_records_file_diff_and_plan_gate_blocks_edit() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("f.txt"), "one\n").unwrap();
        let reg = ToolRegistry::new(dir.path());
        reg.set_step(1);
        let out = reg
            .call(
                "c1",
                "write",
                &json!({"path": "f.txt", "content": "two\nthree\n", "overwrite": true}),
            )
            .await;
        assert!(!out.is_error);
        let diff = out.file_diff.expect("write records a diff");
        assert_eq!(diff.path, "f.txt");
        assert_eq!(diff.added, 2);
        assert_eq!(diff.removed, 1);
        assert!(diff.patch.contains("-one"));
        assert!(diff.patch.contains("+two"));

        reg.set_plan_mode(true);
        let blocked = reg
            .call("c2", "edit", &json!({"path": "f.txt", "ops": []}))
            .await;
        assert!(blocked.is_error);
        assert!(blocked.content.contains("plan mode"));
        let todo = reg
            .call(
                "c3",
                "todo",
                &json!({"todos": [{"content": "plan a fix", "status": "in_progress"}]}),
            )
            .await;
        assert!(!todo.is_error);
        assert!(todo.content.contains("todos"));
        let saved = std::fs::read_to_string(dir.path().join(".trine/todos.json")).unwrap();
        assert!(saved.contains("plan a fix"));

        reg.set_plan_mode(false);
        let fresh = reg
            .call("c4", "write", &json!({"path": "g.txt", "content": "hi\n"}))
            .await;
        let fresh_diff = fresh.file_diff.expect("diff for a new file");
        assert_eq!(fresh_diff.added, 1);
        assert_eq!(fresh_diff.removed, 0);
    }

    #[tokio::test]
    async fn hashline_lite_accepts_line_numbers_and_field_aliases() {
        let dir = tempfile::tempdir().unwrap();
        let reg = ToolRegistry::new(dir.path());
        assert!(!reg.hashline_legacy());
        assert!(
            reg.definitions()
                .iter()
                .find(|d| d.name == "edit")
                .unwrap()
                .description
                .contains("line number")
        );

        let w = reg
            .call(
                "c1",
                "write",
                &json!({"path": "a.txt", "content": "alpha\nbeta\n"}),
            )
            .await;
        assert!(!w.is_error, "{}", w.content);
        assert!(
            !reg.call("c2", "read", &json!({"path": "a.txt"}))
                .await
                .is_error
        );

        let e = reg
            .call(
                "c3",
                "edit",
                &json!({"path": "a.txt", "ops": [{"op": "replace", "line": "2", "content": "gamma"}]}),
            )
            .await;
        assert!(!e.is_error, "{}", e.content);
        let after = reg.call("c4", "read", &json!({"path": "a.txt"})).await;
        assert!(after.content.contains("gamma"));
    }

    #[tokio::test]
    async fn hashline_lite_accepts_numeric_anchor_fields() {
        let dir = tempfile::tempdir().unwrap();
        let reg = ToolRegistry::new(dir.path());
        assert!(
            !reg.call(
                "c1",
                "write",
                &json!({"path": "a.txt", "content": "alpha\nbeta\n"}),
            )
            .await
            .is_error
        );
        assert!(
            !reg.call("c2", "read", &json!({"path": "a.txt"}))
                .await
                .is_error
        );

        let e = reg
            .call(
                "c3",
                "edit",
                &json!({"path": "a.txt", "ops": [{"op": "replace", "start": 2, "content": "gamma"}]}),
            )
            .await;
        assert!(!e.is_error, "{}", e.content);
        let after = reg.call("c4", "read", &json!({"path": "a.txt"})).await;
        assert!(after.content.contains("gamma"));
    }

    #[tokio::test]
    async fn legacy_mode_keeps_hash_example_in_errors() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = ToolRegistry::new(dir.path());
        assert!(
            !reg.call(
                "c1",
                "write",
                &json!({"path": "a.txt", "content": "alpha\n"}),
            )
            .await
            .is_error
        );

        let lite = reg
            .call("c2", "edit", &json!({"path": "a.txt", "ops": "nope"}))
            .await;
        assert!(lite.is_error);
        assert!(!lite.content.contains("2#NY"), "{}", lite.content);
        assert!(
            lite.content.contains("\\\"start\\\":\\\"2\\\""),
            "{}",
            lite.content
        );

        reg.set_hashline_legacy(true);
        let legacy = reg
            .call("c3", "edit", &json!({"path": "a.txt", "ops": "nope"}))
            .await;
        assert!(legacy.is_error);
        assert!(legacy.content.contains("2#NY"), "{}", legacy.content);
    }

    #[tokio::test]
    async fn dispatcher_routes_read_write_edit() {
        let dir = tempfile::tempdir().unwrap();
        let reg = ToolRegistry::new(dir.path());
        let names: Vec<String> = reg
            .definitions()
            .into_iter()
            .map(|definition| definition.name)
            .collect();
        for core in ["read", "write", "edit", "todo", "bash", "glob", "grep"] {
            assert!(
                names.iter().any(|name| name == core),
                "missing {core}: {names:?}"
            );
        }

        let w = reg
            .call(
                "c1",
                "write",
                &json!({"path": "a.txt", "content": "alpha\nbeta\n"}),
            )
            .await;
        assert!(!w.is_error, "{}", w.content);

        let r = reg.call("c2", "read", &json!({"path": "a.txt"})).await;
        assert!(r.content.contains("1#"));

        let target = r
            .content
            .lines()
            .find(|l| l.ends_with("beta"))
            .unwrap()
            .split(':')
            .next()
            .unwrap()
            .to_string();
        let e = reg
            .call(
                "c3",
                "edit",
                &json!({"path": "a.txt", "ops": [{"op": "replace", "start": target, "end": target, "content": "gamma"}]}),
            )
            .await;
        assert!(!e.is_error, "{}", e.content);
        assert!(
            std::fs::read_to_string(dir.path().join("a.txt"))
                .unwrap()
                .contains("gamma")
        );
    }

    #[tokio::test]
    async fn dispatcher_edit_parse_error_has_example() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = ToolRegistry::new(dir.path());
        reg.set_hashline_legacy(true);
        let out = reg
            .call(
                "c1",
                "edit",
                &json!({"path": "a.txt", "ops": [{"op": "replace", "start": 2, "content": "x"}]}),
            )
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("invalid `ops`"), "{}", out.content);
        assert!(out.content.contains("Example:"), "{}", out.content);
        assert!(out.content.contains("2#NY"), "{}", out.content);
        assert!(!out.content.contains("missing field"), "{}", out.content);
    }

    #[tokio::test]
    async fn dispatcher_edit_accepts_single_object_ops() {
        let dir = tempfile::tempdir().unwrap();
        let reg = ToolRegistry::new(dir.path());
        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        let anchor = reg
            .call("c1", "read", &json!({"path": "a.txt"}))
            .await
            .content
            .lines()
            .find(|line| line.contains("alpha"))
            .unwrap()
            .split(':')
            .next()
            .unwrap()
            .to_string();

        let out = reg
            .call(
                "c2",
                "edit",
                &json!({
                    "path": "a.txt",
                    "ops": {"op": "replace", "start": anchor, "content": "beta"}
                }),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "beta\n"
        );
    }

    #[tokio::test]
    async fn dispatcher_edit_accepts_ops_as_json_string() {
        let dir = tempfile::tempdir().unwrap();
        let reg = ToolRegistry::new(dir.path());
        std::fs::write(dir.path().join("a.txt"), "alpha\n").unwrap();
        let anchor = reg
            .call("c1", "read", &json!({"path": "a.txt"}))
            .await
            .content
            .lines()
            .find(|line| line.contains("alpha"))
            .unwrap()
            .split(':')
            .next()
            .unwrap()
            .to_string();

        let op = json!({"op": "replace", "start": anchor, "content": "beta"}).to_string();
        let out = reg
            .call("c2", "edit", &json!({"path": "a.txt", "ops": op}))
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "beta\n"
        );
    }

    #[tokio::test]
    async fn snapshots_are_captured_only_after_set_step() {
        let dir = tempfile::tempdir().unwrap();
        let reg = ToolRegistry::new(dir.path());
        std::fs::write(dir.path().join("a.txt"), "original\n").unwrap();

        let w = reg
            .call(
                "c1",
                "write",
                &json!({"path": "a.txt", "content": "mutated\n", "overwrite": true}),
            )
            .await;
        assert!(!w.is_error, "{}", w.content);
        assert_eq!(reg.undo_last_step().unwrap(), None);

        reg.set_step(4);
        let w = reg
            .call(
                "c2",
                "write",
                &json!({"path": "a.txt", "content": "mutated twice\n", "overwrite": true}),
            )
            .await;
        assert!(!w.is_error, "{}", w.content);
        assert_eq!(reg.undo_last_step().unwrap(), Some(4));
        assert_eq!(
            std::fs::read_to_string(dir.path().join("a.txt")).unwrap(),
            "mutated\n"
        );
    }

    #[tokio::test]
    async fn dispatcher_rejects_path_escape() {
        let dir = tempfile::tempdir().unwrap();
        let reg = ToolRegistry::new(dir.path());
        let out = reg
            .call("c1", "read", &json!({"path": "../../etc/passwd"}))
            .await;
        assert!(out.is_error);
        assert!(out.content.contains("escapes workspace root"));
    }

    #[tokio::test]
    async fn large_file_read_is_outline_first_but_raw_reads_lines() {
        let dir = tempfile::tempdir().unwrap();
        let reg = ToolRegistry::new(dir.path());
        let body: String = (1..=400)
            .map(|line| format!("let v{line} = {line};\n"))
            .collect();
        std::fs::write(dir.path().join("big.rs"), &body).unwrap();

        let plain = reg.call("c1", "read", &json!({"path": "big.rs"})).await;
        assert!(!plain.is_error, "{}", plain.content);
        #[cfg(not(feature = "memory"))]
        assert!(plain.content.contains("300#"), "{}", plain.content);

        let raw = reg
            .call(
                "c2",
                "read",
                &json!({"path": "big.rs", "raw": true, "start_line": 1, "limit": 5}),
            )
            .await;
        assert!(raw.content.contains("v1 = 1"), "{}", raw.content);
        assert!(!raw.content.contains("[Outline mode"), "{}", raw.content);
    }

    #[cfg(feature = "memory")]
    #[tokio::test]
    async fn outline_first_kicks_in_for_long_files_with_memory() {
        let dir = tempfile::tempdir().unwrap();
        let reg = ToolRegistry::new(dir.path());
        let body: String = (0..400)
            .map(|line| {
                if line % 50 == 0 {
                    format!("pub fn f{line}() {{}}\n")
                } else {
                    format!("// filler {line}\n")
                }
            })
            .collect();
        std::fs::write(dir.path().join("big.rs"), &body).unwrap();

        let plain = reg.call("c1", "read", &json!({"path": "big.rs"})).await;
        assert!(!plain.is_error, "{}", plain.content);
        assert!(
            plain.content.contains("[Outline mode: 400 total lines"),
            "{}",
            plain.content
        );
        assert!(plain.content.contains("pub fn f0"), "{}", plain.content);
        assert!(!plain.content.contains("// filler 31"), "{}", plain.content);

        let exact = reg
            .call(
                "c2",
                "read",
                &json!({"path": "big.rs", "start_line": 31, "limit": 2}),
            )
            .await;
        assert!(
            !exact.content.contains("[Outline mode"),
            "{}",
            exact.content
        );
        assert!(exact.content.contains("// filler 30"), "{}", exact.content);
    }

    #[tokio::test]
    async fn ask_oracle_is_registered_only_when_configured() {
        let dir = tempfile::tempdir().unwrap();
        let reg = ToolRegistry::new(dir.path());
        assert!(!reg.definitions().iter().any(|def| def.name == "ask_oracle"));
        let out = reg.call("c1", "ask_oracle", &json!({"goal": "x"})).await;
        assert!(out.is_error);
        assert!(out.content.contains("not configured"));

        let client = Arc::new(OracleClient::new(crate::oracle::OracleBackend::Relay(
            crate::oracle::RelayConfig {
                dir: dir.path().join(".trine/oracle"),
                max_wait_sec: 1,
                poll_interval_ms: 20,
                enable_system_hooks: false,
            },
        )));
        let reg = ToolRegistry::new(dir.path()).with_oracle(client);
        let names: Vec<String> = reg.definitions().into_iter().map(|def| def.name).collect();
        assert!(names.contains(&"ask_oracle".to_string()), "{names:?}");
        let out = reg
            .call(
                "c2",
                "ask_oracle",
                &json!({"goal": "fix it", "mode": "plan"}),
            )
            .await;
        assert!(out.is_error, "relay without a reply must time out");
        assert!(out.content.contains("timed out"), "{}", out.content);
    }

    struct RecordingSubagent {
        seen: Mutex<Vec<SubagentSpec>>,
    }

    #[async_trait::async_trait]
    impl SubagentRunner for RecordingSubagent {
        async fn run_subagent(&self, spec: SubagentSpec) -> Result<String, String> {
            self.seen.lock().unwrap().push(spec);
            Ok("subagent report".to_string())
        }
    }

    #[tokio::test]
    async fn subagent_tool_is_registered_only_when_configured_and_forwards_spec() {
        let dir = tempfile::tempdir().unwrap();
        let mut reg = ToolRegistry::new(dir.path());
        assert!(!reg.definitions().iter().any(|def| def.name == "subagent"));
        let out = reg.call("c0", "subagent", &json!({"prompt": "x"})).await;
        assert!(out.is_error);

        let runner = Arc::new(RecordingSubagent {
            seen: Mutex::new(Vec::new()),
        });
        reg.set_subagent(runner.clone());
        assert!(reg.definitions().iter().any(|def| def.name == "subagent"));
        let out = reg
            .call(
                "c1",
                "subagent",
                &json!({
                    "prompt": "map the parser",
                    "mode": "hybrid",
                    "epoch_percent": 50,
                    "model": "oracle",
                    "max_steps": 3
                }),
            )
            .await;
        assert!(!out.is_error, "{}", out.content);
        assert_eq!(out.content, "subagent report");
        let seen = runner.seen.lock().unwrap();
        assert_eq!(seen[0].prompt, "map the parser");
        assert_eq!(seen[0].mode, "hybrid");
        assert_eq!(seen[0].epoch_percent, Some(50));
        assert_eq!(seen[0].model, "oracle");
        assert_eq!(seen[0].max_steps, Some(3));
    }

    #[test]
    fn oracle_code_attaches_workspace_files_and_rejects_escapes() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join("src")).unwrap();
        std::fs::write(dir.path().join("src/a.rs"), "fn a() {}\n").unwrap();
        let code = oracle_code(
            &json!({
                "relevant_code": "inline snippet",
                "files": ["src/a.rs", "../etc/passwd", "missing.rs"]
            }),
            dir.path(),
        );
        assert!(code.contains("inline snippet"));
        assert!(code.contains("--- src/a.rs ---"));
        assert!(code.contains("fn a() {}"));
        assert!(
            code.contains("../etc/passwd (unavailable"),
            "paths outside the workspace must be refused: {code}"
        );
        assert!(code.contains("missing.rs (unreadable"), "{code}");
    }

    #[tokio::test]
    async fn dispatcher_bash_returns_json_with_artifact() {
        let dir = tempfile::tempdir().unwrap();
        let reg = ToolRegistry::new(dir.path());
        let out = reg
            .call("c1", "bash", &json!({"command": "echo hi; seq 1 300"}))
            .await;
        assert!(!out.is_error, "{}", out.content);
        let v: Value = serde_json::from_str(&out.content).unwrap();
        assert_eq!(v["exit_code"], json!(0));
        assert_eq!(v["timed_out"], json!(false));
        assert!(v["stdout"].as_str().unwrap().contains("hi"));
        let artifact = v["artifact_path"].as_str().unwrap();
        assert!(std::path::Path::new(artifact).exists());
    }
}
