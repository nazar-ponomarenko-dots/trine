//! Thin FFI over `colo-core`'s C workspace API.
//!
//! The C core owns path policy, line rendering and limits; this crate only
//! converts strings and frees GLib allocations with `g_free`.

use std::ffi::{CStr, CString, c_char, c_int, c_uint, c_void};
use std::path::Path;

unsafe extern "C" {
    fn workspace_open_root(path: *const c_char) -> c_int;
    fn workspace_close_root(root: c_int);
    fn workspace_read(
        root: c_int,
        argument: *const c_char,
        kind: *mut *const c_char,
    ) -> *mut c_char;
    fn workspace_write(
        root: c_int,
        argument: *const c_char,
        body: *const c_char,
        kind: *mut *const c_char,
    ) -> *mut c_char;
    fn g_free(pointer: *mut c_void);
    fn trine_fs_read_text(path: *const c_char, out: *mut *mut c_char, out_len: *mut usize)
    -> c_int;
    fn trine_fs_write_text(path: *const c_char, content: *const c_char, len: usize) -> c_int;
    fn trine_line_hash(content: *const c_char, len: usize, line_number: usize) -> *mut c_char;
    fn trine_resolve_workspace_path(
        root: *const c_char,
        user_path: *const c_char,
        out: *mut *mut c_char,
    ) -> c_int;
    fn trine_free(pointer: *mut c_void);
}

/// Why a workspace path could not be resolved.
#[derive(Debug)]
pub enum ResolveError {
    /// The path escapes the workspace root.
    Escape,
    Io(std::io::Error),
}

/// Resolve a user path against a workspace root with the C core's policy
/// (lexical normalization, canonicalize the longest existing prefix, then a
/// component-wise root check).
pub fn resolve_workspace_path(
    root: &Path,
    user_path: &str,
) -> Result<std::path::PathBuf, ResolveError> {
    let root = path_cstring(root).map_err(ResolveError::Io)?;
    let user = CString::new(user_path.as_bytes()).map_err(|_| {
        ResolveError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "path contains NUL",
        ))
    })?;
    let mut out: *mut c_char = std::ptr::null_mut();
    let code = unsafe { trine_resolve_workspace_path(root.as_ptr(), user.as_ptr(), &mut out) };
    if code == 0 && !out.is_null() {
        let path = unsafe { CStr::from_ptr(out) }
            .to_string_lossy()
            .into_owned();
        unsafe { trine_free(out.cast::<c_void>()) };
        return Ok(std::path::PathBuf::from(path));
    }
    if code == -1 {
        return Err(ResolveError::Escape);
    }
    Err(ResolveError::Io(std::io::Error::from_raw_os_error(-code)))
}

fn path_cstring(path: &Path) -> Result<CString, std::io::Error> {
    CString::new(path.to_string_lossy().as_bytes())
        .map_err(|_| std::io::Error::new(std::io::ErrorKind::InvalidInput, "path contains NUL"))
}

/// Read a whole file as exact bytes (UTF-8 validated here).
pub fn read_text(path: &Path) -> std::io::Result<String> {
    let raw = path_cstring(path)?;
    let mut out: *mut c_char = std::ptr::null_mut();
    let mut len = 0usize;
    let code = unsafe { trine_fs_read_text(raw.as_ptr(), &mut out, &mut len) };
    if code != 0 {
        return Err(std::io::Error::from_raw_os_error(-code));
    }
    if out.is_null() {
        return Ok(String::new());
    }
    let bytes = unsafe { std::slice::from_raw_parts(out.cast::<u8>(), len) }.to_vec();
    unsafe { trine_free(out.cast::<c_void>()) };
    String::from_utf8(bytes)
        .map_err(|error| std::io::Error::new(std::io::ErrorKind::InvalidData, error))
}

/// Write exact bytes (no newline normalization).
pub fn write_text(path: &Path, content: &str) -> std::io::Result<()> {
    let raw = path_cstring(path)?;
    let code = unsafe {
        trine_fs_write_text(
            raw.as_ptr(),
            content.as_ptr().cast::<c_char>(),
            content.len(),
        )
    };
    if code == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(-code))
    }
}

/// trine's two-character hashline anchor hash.
pub fn line_hash(content: &str, line_number: usize) -> String {
    let pointer = unsafe {
        trine_line_hash(
            content.as_ptr().cast::<c_char>(),
            content.len(),
            line_number,
        )
    };
    if pointer.is_null() {
        return String::new();
    }
    let hash = unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .to_string();
    unsafe { trine_free(pointer.cast::<c_void>()) };
    hash
}

/// Options for the blocking C command runner.
#[derive(Debug, Clone)]
pub struct RawExecOptions {
    pub idle_timeout_ms: u32,
    pub hard_timeout_ms: u32,
    pub artifact_dir: Option<String>,
}

/// Result of one command run by the C core.
#[derive(Debug, Clone)]
pub struct RawExecOutput {
    pub command: String,
    pub exit_code: Option<i32>,
    pub timed_out: bool,
    pub duration_ms: u64,
    pub stdout: String,
    pub stderr: String,
    pub artifact_path: Option<String>,
}

#[repr(C)]
struct CExecOptions {
    idle_timeout_ms: u32,
    hard_timeout_ms: u32,
    artifact_dir: *const c_char,
}

#[repr(C)]
struct CExecOutput {
    command: *mut c_char,
    exit_code: c_int,
    has_exit_code: c_int,
    timed_out: c_int,
    duration_ms: std::ffi::c_ulonglong,
    stdout_text: *mut c_char,
    stderr_text: *mut c_char,
    artifact_path: *mut c_char,
}

unsafe extern "C" {
    fn trine_exec_run(
        command: *const c_char,
        options: *const CExecOptions,
        out: *mut CExecOutput,
    ) -> c_int;
    fn trine_exec_output_free(out: *mut CExecOutput);
    fn trine_strip_ansi(text: *mut c_char, len: usize) -> usize;
}

fn take_string(pointer: *mut c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned()
}

/// Run a shell command in the C core (isolated process group, timeouts,
/// spill-to-artifact). Blocking; use `spawn_blocking` on an async runtime.
pub fn exec_run(command: &str, options: &RawExecOptions) -> std::io::Result<RawExecOutput> {
    let command_c = CString::new(command.as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let artifact = options
        .artifact_dir
        .as_deref()
        .map(|dir| CString::new(dir.as_bytes()))
        .transpose()
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let raw_options = CExecOptions {
        idle_timeout_ms: options.idle_timeout_ms,
        hard_timeout_ms: options.hard_timeout_ms,
        artifact_dir: artifact
            .as_ref()
            .map(|dir| dir.as_ptr())
            .unwrap_or(std::ptr::null()),
    };
    let mut raw: CExecOutput = unsafe { std::mem::zeroed() };
    let code = unsafe { trine_exec_run(command_c.as_ptr(), &raw_options, &mut raw) };
    if code != 0 {
        return Err(std::io::Error::from_raw_os_error(-code));
    }
    let output = RawExecOutput {
        command: take_string(raw.command),
        exit_code: (raw.has_exit_code != 0).then_some(raw.exit_code),
        timed_out: raw.timed_out != 0,
        duration_ms: raw.duration_ms as u64,
        stdout: take_string(raw.stdout_text),
        stderr: take_string(raw.stderr_text),
        artifact_path: (!raw.artifact_path.is_null()).then(|| take_string(raw.artifact_path)),
    };
    unsafe { trine_exec_output_free(&mut raw) };
    Ok(output)
}

/// Remove ANSI CSI escapes (implemented in the C core).
pub fn strip_ansi(text: &str) -> String {
    let mut bytes = text.as_bytes().to_vec();
    bytes.push(0);
    let len = unsafe { trine_strip_ansi(bytes.as_mut_ptr().cast::<c_char>(), text.len()) };
    bytes.truncate(len);
    String::from_utf8_lossy(&bytes).into_owned()
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct TranscriptEntryRaw {
    pub ts: i64,
    pub role: *mut c_char,
    pub content: *mut c_char,
    pub has_usage: c_int,
    pub usage: [u64; 5],
}

#[repr(C)]
#[derive(Debug, Clone, Copy)]
pub struct ReplayMessageRaw {
    pub role: *mut c_char,
    pub content: *mut c_char,
}

unsafe extern "C" {
    fn trine_transcript_prepare(
        session_id: *const c_char,
        dir: *const c_char,
        path_out: *mut *mut c_char,
    ) -> c_int;
    fn trine_transcript_log(
        path: *const c_char,
        role: *const c_char,
        content: *const c_char,
        usage: *const u64,
    ) -> c_int;
    fn trine_transcript_read_entries(
        path: *const c_char,
        out: *mut *mut TranscriptEntryRaw,
        count: *mut usize,
    ) -> c_int;
    fn trine_transcript_entries_free(entries: *mut TranscriptEntryRaw, count: usize);
    fn trine_transcript_truncate_before_last_user(
        path: *const c_char,
        removed_out: *mut usize,
    ) -> c_int;
    fn trine_transcript_replay_history(
        path: *const c_char,
        max_chars: usize,
        out: *mut *mut ReplayMessageRaw,
        count: *mut usize,
    ) -> c_int;
    fn trine_replay_messages_free(messages: *mut ReplayMessageRaw, count: usize);
    fn trine_mcp_sync_config(
        workspace_root: *const c_char,
        servers_json: *const c_char,
        err: *mut c_char,
        err_size: usize,
    ) -> c_int;
    fn trine_mcp_status_json() -> *mut c_char;
    fn trine_mcp_tools_json(root: *const c_char, error_out: *mut *mut c_char) -> *mut c_char;
    fn trine_mcp_call_json(
        root: *const c_char,
        server: *const c_char,
        tool: *const c_char,
        args_json: *const c_char,
        is_error: *mut c_int,
    ) -> *mut c_char;
    fn trine_mcp_shutdown();
    fn models_db_context_window(model_id: *const c_char) -> c_int;
}

fn c_string(text: &str) -> std::io::Result<CString> {
    CString::new(text.as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))
}

fn take_owned(pointer: *mut c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned();
    unsafe { trine_free(pointer.cast::<c_void>()) };
    text
}

/// Create the session JSONL file and return its path.
pub fn transcript_prepare(session_id: &str, dir: &Path) -> std::io::Result<std::path::PathBuf> {
    let session = c_string(session_id)?;
    let dir = c_string(&dir.to_string_lossy())?;
    let mut path: *mut c_char = std::ptr::null_mut();
    let code = unsafe { trine_transcript_prepare(session.as_ptr(), dir.as_ptr(), &mut path) };
    if code != 0 {
        return Err(std::io::Error::from_raw_os_error(-code));
    }
    Ok(std::path::PathBuf::from(take_owned(path)))
}

pub fn transcript_log(
    path: &Path,
    role: &str,
    content: &str,
    usage: Option<[u64; 5]>,
) -> std::io::Result<()> {
    let path = c_string(&path.to_string_lossy())?;
    let role = c_string(role)?;
    let content = CString::new(content.as_bytes())
        .map_err(|_| std::io::Error::from(std::io::ErrorKind::InvalidInput))?;
    let code = unsafe {
        trine_transcript_log(
            path.as_ptr(),
            role.as_ptr(),
            content.as_ptr(),
            usage
                .as_ref()
                .map(|usage| usage.as_ptr())
                .unwrap_or(std::ptr::null()),
        )
    };
    if code == 0 {
        Ok(())
    } else {
        Err(std::io::Error::from_raw_os_error(-code))
    }
}

/// Read every valid entry from the JSONL file.
pub fn transcript_read_entries(
    path: &Path,
) -> std::io::Result<Vec<(i64, String, String, Option<[u64; 5]>)>> {
    let path = c_string(&path.to_string_lossy())?;
    let mut entries: *mut TranscriptEntryRaw = std::ptr::null_mut();
    let mut count = 0usize;
    let code = unsafe { trine_transcript_read_entries(path.as_ptr(), &mut entries, &mut count) };
    if code != 0 {
        return Err(std::io::Error::from_raw_os_error(-code));
    }
    let mut out = Vec::with_capacity(count);
    if !entries.is_null() {
        for index in 0..count {
            let entry = unsafe { *entries.add(index) };
            out.push((
                entry.ts,
                take_string(entry.role),
                take_string(entry.content),
                (entry.has_usage != 0).then_some(entry.usage),
            ));
        }
        unsafe { trine_transcript_entries_free(entries, count) };
    }
    Ok(out)
}

pub fn transcript_truncate_before_last_user(path: &Path) -> std::io::Result<usize> {
    let path = c_string(&path.to_string_lossy())?;
    let mut removed = 0usize;
    let code = unsafe { trine_transcript_truncate_before_last_user(path.as_ptr(), &mut removed) };
    if code == 0 {
        Ok(removed)
    } else {
        Err(std::io::Error::from_raw_os_error(-code))
    }
}

/// Recent user/assistant tail within `max_chars`, as (role, content) pairs.
pub fn transcript_replay_history(
    path: &Path,
    max_chars: usize,
) -> std::io::Result<Vec<(String, String)>> {
    let path = c_string(&path.to_string_lossy())?;
    let mut messages: *mut ReplayMessageRaw = std::ptr::null_mut();
    let mut count = 0usize;
    let code = unsafe {
        trine_transcript_replay_history(path.as_ptr(), max_chars, &mut messages, &mut count)
    };
    if code != 0 {
        return Err(std::io::Error::from_raw_os_error(-code));
    }
    let mut out = Vec::with_capacity(count);
    if !messages.is_null() {
        for index in 0..count {
            let message = unsafe { *messages.add(index) };
            out.push((take_string(message.role), take_string(message.content)));
        }
        unsafe { trine_replay_messages_free(messages, count) };
    }
    Ok(out)
}

/// Free a string allocated by the C core with GLib/malloc.
fn take_glib(pointer: *mut c_char) -> String {
    if pointer.is_null() {
        return String::new();
    }
    let text = unsafe { CStr::from_ptr(pointer) }
        .to_string_lossy()
        .into_owned();
    unsafe { g_free(pointer.cast::<c_void>()) };
    text
}

/// Write trine's MCP servers into the shared Colosseum config and reload.
pub fn mcp_sync_config(root: &Path, servers_json: &str) -> Result<(), String> {
    let root = path_cstring(root).map_err(|error| error.to_string())?;
    let servers =
        CString::new(servers_json.as_bytes()).map_err(|_| "MCP config contains NUL".to_string())?;
    let mut err = [0 as c_char; 512];
    let code = unsafe {
        trine_mcp_sync_config(root.as_ptr(), servers.as_ptr(), err.as_mut_ptr(), err.len())
    };
    if code == 0 {
        Ok(())
    } else {
        Err(unsafe { CStr::from_ptr(err.as_ptr()) }
            .to_string_lossy()
            .into_owned())
    }
}

pub fn mcp_status_json() -> String {
    take_glib(unsafe { trine_mcp_status_json() })
}

/// (tools_json, error). Errors from individual servers do not fail the list.
pub fn mcp_tools_json(root: &Path) -> (String, Option<String>) {
    let Ok(root) = path_cstring(root) else {
        return ("[]".to_string(), Some("invalid workspace path".to_string()));
    };
    let mut error: *mut c_char = std::ptr::null_mut();
    let tools = unsafe { trine_mcp_tools_json(root.as_ptr(), &mut error) };
    let tools = take_glib(tools);
    let error = (!error.is_null()).then(|| take_glib(error));
    (
        if tools.is_empty() {
            "[]".to_string()
        } else {
            tools
        },
        error,
    )
}

/// (text, is_error) for one MCP tool call.
pub fn mcp_call_json(root: &Path, server: &str, tool: &str, args_json: &str) -> (String, bool) {
    let Ok(root) = path_cstring(root) else {
        return ("invalid workspace path".to_string(), true);
    };
    let Ok(server) = CString::new(server.as_bytes()) else {
        return ("invalid server name".to_string(), true);
    };
    let Ok(tool) = CString::new(tool.as_bytes()) else {
        return ("invalid tool name".to_string(), true);
    };
    let Ok(args) = CString::new(args_json.as_bytes()) else {
        return ("invalid arguments".to_string(), true);
    };
    let mut is_error: c_int = 0;
    let pointer = unsafe {
        trine_mcp_call_json(
            root.as_ptr(),
            server.as_ptr(),
            tool.as_ptr(),
            args.as_ptr(),
            &mut is_error,
        )
    };
    (take_glib(pointer), is_error != 0)
}

pub fn mcp_shutdown() {
    unsafe { trine_mcp_shutdown() };
}

/// OpenAI-compatible streaming request for the C native tool-call client.
#[repr(C)]
pub struct LlmRequest {
    pub base_url: *const c_char,
    pub api_key: *const c_char,
    pub model: *const c_char,
    pub system_prompt: *const c_char,
    pub messages_json: *const c_char,
    pub tools_json: *const c_char,
    pub prompt_cache_key: *const c_char,
    pub max_tokens: c_int,
    pub has_temperature: c_int,
    pub temperature: f64,
    pub stream_options: c_int,
    pub idle_timeout_ms: u32,
    pub progress_timeout_ms: u32,
}

pub type LlmTextFn = unsafe extern "C" fn(*const c_char, usize, *mut c_void);
pub type LlmToolFn = unsafe extern "C" fn(
    c_uint,
    *const c_char,
    *const c_char,
    *const c_char,
    usize,
    *const c_char,
    *mut c_void,
);
pub type LlmUsageFn = unsafe extern "C" fn(u64, u64, u64, u64, u64, *mut c_void);
pub type LlmSignatureFn = unsafe extern "C" fn(*const c_char, *mut c_void);
pub type LlmFinishFn = unsafe extern "C" fn(*const c_char, *mut c_void);
pub type LlmErrorFn =
    unsafe extern "C" fn(c_int, c_int, c_int, c_int, c_int, *const c_char, *mut c_void);
pub type LlmCancelFn = unsafe extern "C" fn(*mut c_void) -> c_int;

#[repr(C)]
pub struct LlmCallbacks {
    pub on_text: Option<LlmTextFn>,
    pub on_reasoning: Option<LlmTextFn>,
    pub on_tool_call: Option<LlmToolFn>,
    pub on_usage: Option<LlmUsageFn>,
    pub on_signature: Option<LlmSignatureFn>,
    pub on_finish: Option<LlmFinishFn>,
    pub on_error: Option<LlmErrorFn>,
    pub should_cancel: Option<LlmCancelFn>,
    pub userdata: *mut c_void,
}

unsafe extern "C" {
    fn trine_llm_openai_stream(request: *const LlmRequest, callbacks: *const LlmCallbacks)
    -> c_int;
    fn trine_llm_anthropic_stream(
        request: *const AnthropicRequest,
        callbacks: *const LlmCallbacks,
    ) -> c_int;
}

/// Anthropic Messages API request: the caller supplies the complete JSON body.
#[repr(C)]
pub struct AnthropicRequest {
    pub base_url: *const c_char,
    pub api_key: *const c_char,
    pub body_json: *const c_char,
    pub beta: *const c_char,
    pub idle_timeout_ms: u32,
    pub progress_timeout_ms: u32,
}

/// Run the blocking C stream. Call on a blocking thread.
pub fn llm_openai_stream(request: &LlmRequest, callbacks: &LlmCallbacks) -> i32 {
    unsafe { trine_llm_openai_stream(request, callbacks) }
}

/// Run the blocking C Anthropic stream. Call on a blocking thread.
pub fn llm_anthropic_stream(request: &AnthropicRequest, callbacks: &LlmCallbacks) -> i32 {
    unsafe { trine_llm_anthropic_stream(request, callbacks) }
}

// ---- classic Colosseum agent loop ----

#[repr(C)]
pub struct AgentCallbacks {
    pub on_text: Option<AgentTextFn>,
    pub on_reasoning: Option<AgentTextFn>,
    pub on_status: Option<AgentTextFn>,
    pub on_tool_start: Option<AgentToolStartFn>,
    pub on_tool_result: Option<AgentToolResultFn>,
    pub on_step_done: Option<AgentStepFn>,
    pub userdata: *mut c_void,
}

pub type AgentTextFn = unsafe extern "C" fn(*const c_char, *mut c_void);
pub type AgentToolStartFn =
    unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, *mut c_void);
pub type AgentToolResultFn =
    unsafe extern "C" fn(*const c_char, *const c_char, *const c_char, *const c_char, *mut c_void);
pub type AgentStepFn = unsafe extern "C" fn(*mut c_void);

unsafe extern "C" {
    fn trine_agent_new(
        workspace: *const c_char,
        model: *const c_char,
        base_url: *const c_char,
        api_key: *const c_char,
    ) -> *mut c_void;
    fn trine_agent_run(
        agent: *mut c_void,
        prompt: *const c_char,
        callbacks: *const AgentCallbacks,
    ) -> c_int;
    fn trine_agent_last_error(agent: *mut c_void) -> *mut c_char;
    fn trine_agent_cancel(agent: *mut c_void);
    fn trine_agent_free(agent: *mut c_void);
}

pub const AGENT_DONE: i32 = 0;
pub const AGENT_WAITING_ASK: i32 = 1;
pub const AGENT_CANCELLED: i32 = 2;
pub const AGENT_ERROR: i32 = 3;

/// Owner of an embedded Colosseum agent loop.
pub struct ColoAgent {
    raw: *mut c_void,
}

// The handle is only used from one thread at a time; the C agent itself is
// internally locked.
unsafe impl Send for ColoAgent {}

impl Drop for ColoAgent {
    fn drop(&mut self) {
        unsafe { trine_agent_free(self.raw) };
    }
}

impl ColoAgent {
    pub fn new(
        workspace: &Path,
        model: &str,
        base_url: &str,
        api_key: Option<&str>,
    ) -> Option<Self> {
        let workspace = path_cstring(workspace).ok()?;
        let model = CString::new(model.as_bytes()).ok()?;
        let base_url = CString::new(base_url.as_bytes()).ok()?;
        let api_key = api_key.and_then(|key| CString::new(key.as_bytes()).ok());
        let raw = unsafe {
            trine_agent_new(
                workspace.as_ptr(),
                model.as_ptr(),
                base_url.as_ptr(),
                api_key
                    .as_ref()
                    .map(|key| key.as_ptr())
                    .unwrap_or(std::ptr::null()),
            )
        };
        (!raw.is_null()).then_some(Self { raw })
    }

    pub fn run(&self, prompt: &str, callbacks: &AgentCallbacks) -> i32 {
        let Ok(prompt) = CString::new(prompt.as_bytes()) else {
            return AGENT_ERROR;
        };
        unsafe { trine_agent_run(self.raw, prompt.as_ptr(), callbacks) }
    }

    pub fn last_error(&self) -> Option<String> {
        let pointer = unsafe { trine_agent_last_error(self.raw) };
        if pointer.is_null() {
            return None;
        }
        let message = unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .into_owned();
        unsafe { trine_free(pointer.cast::<c_void>()) };
        Some(message)
    }

    pub fn cancel(&self) {
        unsafe { trine_agent_cancel(self.raw) };
    }
}

/// Context window from the C core's embedded models.dev catalog
/// (`models_db.c`); 0 when the model is not in the catalog.
pub fn catalog_context_window(model: &str) -> i32 {
    let Ok(model) = CString::new(model.as_bytes()) else {
        return 0;
    };
    unsafe { models_db_context_window(model.as_ptr()) }
}

/// Open workspace root. The fd is closed on drop.
#[derive(Debug)]
pub struct ColoWorkspace {
    root: c_int,
}

impl ColoWorkspace {
    pub fn open(path: impl AsRef<Path>) -> Result<Self, String> {
        let raw = CString::new(path.as_ref().to_string_lossy().as_bytes())
            .map_err(|_| "workspace path contains NUL".to_string())?;
        let root = unsafe { workspace_open_root(raw.as_ptr()) };
        if root < 0 {
            return Err(std::io::Error::last_os_error().to_string());
        }
        Ok(Self { root })
    }

    pub fn read(&self, argument: &str) -> Result<String, String> {
        let argument = CString::new(argument).map_err(|_| "argument contains NUL".to_string())?;
        let mut kind: *const c_char = std::ptr::null();
        let pointer = unsafe { workspace_read(self.root, argument.as_ptr(), &mut kind) };
        self.take(pointer, kind)
    }

    pub fn write(&self, argument: &str, body: &str) -> Result<String, String> {
        let argument = CString::new(argument).map_err(|_| "argument contains NUL".to_string())?;
        let body = CString::new(body).map_err(|_| "body contains NUL".to_string())?;
        let mut kind: *const c_char = std::ptr::null();
        let pointer =
            unsafe { workspace_write(self.root, argument.as_ptr(), body.as_ptr(), &mut kind) };
        self.take(pointer, kind)
    }

    fn take(&self, pointer: *mut c_char, kind: *const c_char) -> Result<String, String> {
        if pointer.is_null() {
            return Err("colo-core returned no output".to_string());
        }
        let text = unsafe { CStr::from_ptr(pointer) }
            .to_string_lossy()
            .to_string();
        unsafe { g_free(pointer.cast::<c_void>()) };
        let kind = if kind.is_null() {
            String::new()
        } else {
            unsafe { CStr::from_ptr(kind) }
                .to_string_lossy()
                .to_string()
        };
        if kind == "err" { Err(text) } else { Ok(text) }
    }
}

impl Drop for ColoWorkspace {
    fn drop(&mut self) {
        unsafe { workspace_close_root(self.root) };
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scratch() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("colo-core-sys-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(dir.join("sub")).unwrap();
        std::fs::write(dir.join("alpha.txt"), "first\n&read\n§out\nlast\n").unwrap();
        dir
    }

    #[test]
    fn workspace_read_and_write_match_the_c_contract() {
        let dir = scratch();
        let workspace = ColoWorkspace::open(&dir).unwrap();
        let out = workspace.read("alpha.txt:2-3").unwrap();
        assert_eq!(out, "read alpha.txt lines=2-3/4\n2\t&read\n3\t§out");

        let written = workspace.write("sub/new.txt", "hello").unwrap();
        assert_eq!(written, "write sub/new.txt: created, 1 lines");
        assert_eq!(
            std::fs::read_to_string(dir.join("sub/new.txt")).unwrap(),
            "hello\n"
        );
        let denied = workspace.read(".env").unwrap_err();
        assert!(denied.contains("denied"), "{denied}");

        let listing = workspace.read(".").unwrap();
        assert!(listing.starts_with("read .: 2 entries"), "{listing}");
        drop(workspace);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
