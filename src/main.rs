use std::collections::HashMap;
use std::io::Read;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use clap::{Args, Parser, Subcommand, ValueEnum};
use trine::core::config::{Config, ProviderConfig};
use trine::core::context::BudgetProfile;
use trine::core::events::{CliEventSink, EventSink};
use trine::core::git::ensure_trine_ignored;
use trine::core::preferences::{PreferenceMode, Preferences};
use trine::core::transcript::JsonlTranscript;
use trine::core::types::ProviderKind;
use trine::modes::hybrid::{HybridConfig, run_hybrid_loop};
use trine::modes::loop_basic::{BasicLoopConfig, default_system_prompt_with, run_basic_loop};
use trine::modes::outcome::RunOutcome;
use trine::modes::stateless::{StatelessConfig, run_stateless_loop};
use trine::oracle::{BridgeFormat, OracleBackend, OracleClient, default_relay_config};
use trine::providers::{
    FallbackPool, LlmProvider, build_provider, build_provider_with_key,
    openai::DEFAULT_IDLE_TIMEOUT,
};
use trine::tools::dispatcher::ToolRegistry;

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum ModeArg {
    /// Internal engine (bench/subagent), not offered in the UI.
    #[value(hide = true)]
    Basic,
    /// Internal engine behind `auto`, not offered in the UI.
    #[value(hide = true)]
    Hybrid,
    Stateless,
    Auto,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum OracleArg {
    Bridge,
    Relay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
enum BudgetArg {
    #[value(name = "tight-tpm")]
    TightTpm,
    Balanced,
    #[value(name = "tight-rpm")]
    TightRpm,
}

impl From<BudgetArg> for BudgetProfile {
    fn from(value: BudgetArg) -> Self {
        match value {
            BudgetArg::TightTpm => BudgetProfile::TightTpm,
            BudgetArg::Balanced => BudgetProfile::Balanced,
            BudgetArg::TightRpm => BudgetProfile::TightRpm,
        }
    }
}

#[derive(Debug, Parser)]
#[command(
    name = "trine",
    version,
    about = "Compact Rust AI coding harness (Hybrid, Stateless + structured pipeline)",
    propagate_version = true
)]
struct Cli {
    #[command(subcommand)]
    command: Commands,
}

#[derive(Debug, Subcommand)]
enum Commands {
    Run(Box<RunArgs>),
    /// Classic line-oriented terminal UI: no full-screen drawing, no mouse.
    Cli(Box<TuiArgs>),
    Tui(Box<TuiArgs>),
    Drive(Box<TuiArgs>),
    Web(Box<WebArgs>),
    Oracle(Box<OracleArgs>),
    Bench(Box<BenchArgs>),
}

#[derive(Debug, Args)]
struct WebArgs {
    /// Serve the TUI for this workspace.
    #[arg(long)]
    workspace: Option<PathBuf>,

    /// Interface to bind: 127.0.0.1, 0.0.0.0, a LAN IP, or aliases `lan`,
    /// `public`, `all` (all mean 0.0.0.0; `trine web` prints shareable URLs).
    #[arg(long, default_value = "127.0.0.1")]
    bind: String,

    /// HTTP/WebSocket port.
    #[arg(long, default_value_t = 8088)]
    port: u16,

    /// Shared-secret token required in the URL. Generated when omitted.
    #[arg(long)]
    token: Option<String>,

    /// Fixed terminal height handed to the browser session.
    #[arg(long, default_value_t = 34)]
    rows: u32,

    /// Fixed terminal width handed to the browser session.
    #[arg(long, default_value_t = 120)]
    cols: u32,
}

#[derive(Debug, Args)]
struct TuiArgs {
    #[arg(long)]
    provider: Option<String>,

    #[arg(long)]
    model: Option<String>,

    #[arg(long = "base-url")]
    base_url: Option<String>,

    #[arg(long = "api-key-env")]
    api_key_env: Option<String>,

    #[arg(long, value_delimiter = ',')]
    fallback: Vec<String>,

    #[arg(long)]
    workspace: Option<PathBuf>,

    #[arg(long, value_enum)]
    mode: Option<ModeArg>,

    #[arg(long)]
    structured: bool,

    #[arg(long)]
    schemaless: bool,

    #[arg(long = "auto-approve")]
    auto_approve: bool,

    #[arg(long)]
    turbo: bool,

    #[arg(long = "epoch-percent", value_parser = clap::value_parser!(u8).range(1..=95))]
    epoch_percent: Option<u8>,

    #[arg(long = "hashline-legacy")]
    hashline_legacy: bool,

    /// Optional hard cap on agent steps. Unlimited by default.
    #[arg(long = "max-steps")]
    max_steps: Option<usize>,

    /// Hide `<summary>` blocks in the classic CLI (shown by default).
    #[arg(long = "no-summary")]
    no_summary: bool,
}

#[derive(Debug, Args)]
struct OracleArgs {
    #[command(subcommand)]
    command: OracleCommand,
}

#[derive(Debug, Args)]
struct BenchArgs {
    #[command(subcommand)]
    command: BenchCommand,
}

#[derive(Debug, Subcommand)]
enum BenchCommand {
    Run(Box<BenchRunArgs>),
    Report {
        #[arg(long, default_value_t = 50)]
        limit: usize,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
struct BenchRunArgs {
    #[arg(long, default_value = "builtin")]
    tasks: String,

    #[arg(long, value_delimiter = ',', default_values_t = vec!["basic".to_string(), "stateless".to_string()])]
    modes: Vec<String>,

    #[arg(long, value_delimiter = ',')]
    models: Vec<String>,

    #[arg(long, value_delimiter = ',')]
    fallback: Vec<String>,

    #[arg(long, default_value_t = 0.0)]
    chaos: f64,

    #[arg(long)]
    out: Option<PathBuf>,

    #[arg(long)]
    workspace: Option<PathBuf>,

    #[arg(long = "bench-max-context", default_value_t = 128_000)]
    bench_max_context: usize,

    #[arg(long = "num-ctx")]
    num_ctx: Option<u32>,

    #[arg(long, default_value_t = 0.0)]
    temperature: f32,
}

#[derive(Debug, Subcommand)]
enum OracleCommand {
    Reply {
        job_id: String,
        #[arg(long)]
        text: Option<String>,
        #[arg(long)]
        workspace: Option<PathBuf>,
    },
}

#[derive(Debug, Args)]
struct RunArgs {
    prompt: String,

    #[arg(long)]
    provider: Option<String>,

    #[arg(long)]
    model: Option<String>,

    #[arg(long = "base-url")]
    base_url: Option<String>,

    #[arg(long = "api-key-env")]
    api_key_env: Option<String>,

    #[arg(long, value_delimiter = ',')]
    fallback: Vec<String>,

    /// Optional hard cap on agent steps. Unlimited by default.
    #[arg(long = "max-steps")]
    max_steps: Option<usize>,

    #[arg(long)]
    workspace: Option<PathBuf>,

    #[arg(long = "auto-approve")]
    auto_approve: bool,

    #[arg(long, value_enum)]
    mode: Option<ModeArg>,

    #[arg(long)]
    schemaless: bool,

    #[arg(long, value_enum)]
    budget: Option<BudgetArg>,

    #[arg(long = "hashline-legacy")]
    hashline_legacy: bool,

    #[arg(long)]
    structured: bool,

    #[arg(long = "verify-cmd")]
    verify_cmd: Option<String>,

    #[arg(long = "max-verify-repairs", default_value_t = 3)]
    max_verify_repairs: usize,

    #[arg(long = "epoch-percent", value_parser = clap::value_parser!(u8).range(1..=95))]
    epoch_percent: Option<u8>,

    #[arg(long, value_enum)]
    oracle: Option<OracleArg>,

    #[arg(long = "oracle-url")]
    oracle_url: Option<String>,

    #[arg(long = "oracle-format", default_value = "anthropic")]
    oracle_format: String,

    #[arg(long = "oracle-model")]
    oracle_model: Option<String>,

    #[arg(long = "oracle-api-key-env")]
    oracle_api_key_env: Option<String>,
}

struct Settings {
    provider_name: String,
    kind: ProviderKind,
    base_url: String,
    model: String,
    api_key: Option<String>,
    api_key_env: String,
    idle_timeout: Duration,
    rpm_limit: Option<u32>,
    tpm_limit: Option<u32>,
    anthropic_beta: Option<String>,
    models: Vec<String>,
    max_context_tokens: Option<usize>,
    model_context_tokens: HashMap<String, usize>,
}

impl Settings {
    fn as_provider_config(&self) -> ProviderConfig {
        ProviderConfig {
            kind: self.kind,
            base_url: Some(self.base_url.clone()),
            api_key: self.api_key.clone(),
            api_key_env: self.api_key_env.clone(),
            default_model: self.model.clone(),
            timeout_idle_secs: self.idle_timeout.as_secs(),
            rpm_limit: self.rpm_limit,
            tpm_limit: self.tpm_limit,
            anthropic_beta: self.anthropic_beta.clone(),
            model: Some(self.model.clone()),
            models: self.models.clone(),
            max_context_tokens: self.max_context_tokens,
            model_context_tokens: self.model_context_tokens.clone(),
        }
    }
}

struct Resolved {
    settings: Settings,
    fallbacks: Vec<Arc<dyn LlmProvider>>,
}

#[tokio::main]
async fn main() {
    let cli = Cli::parse();
    let code = match cli.command {
        Commands::Run(args) => match run(*args).await {
            Ok(outcome) => {
                if let Some(message) = outcome.message() {
                    eprintln!("error: {message}");
                }
                outcome.exit_code()
            }
            Err(message) => {
                eprintln!("error: {message}");
                1
            }
        },
        Commands::Cli(args) => match run_cli_command(*args).await {
            Ok(()) => 0,
            Err(message) => {
                eprintln!("error: {message}");
                1
            }
        },
        Commands::Tui(args) => match run_tui_command(*args).await {
            Ok(()) => 0,
            Err(message) => {
                eprintln!("error: {message}");
                1
            }
        },
        Commands::Drive(args) => match run_drive_command(*args).await {
            Ok(()) => 0,
            Err(message) => {
                eprintln!("error: {message}");
                1
            }
        },
        Commands::Web(args) => match run_web_command(*args).await {
            Ok(()) => 0,
            Err(message) => {
                eprintln!("error: {message}");
                1
            }
        },
        Commands::Oracle(args) => match oracle_reply(*args) {
            Ok(path) => {
                println!("oracle reply saved: {}", path.display());
                0
            }
            Err(message) => {
                eprintln!("error: {message}");
                1
            }
        },
        Commands::Bench(args) => match run_bench_command(*args).await {
            Ok(()) => 0,
            Err(message) => {
                eprintln!("error: {message}");
                1
            }
        },
    };
    if code != 0 {
        std::process::exit(code);
    }
}

type EngineParts = (
    trine::drive::DriveOptions,
    Arc<dyn LlmProvider>,
    Vec<Arc<dyn LlmProvider>>,
);

fn effective_mode(
    explicit: Option<ModeArg>,
    saved: Option<PreferenceMode>,
    implies_stateless: bool,
    fallback: ModeArg,
) -> ModeArg {
    if let Some(mode) = explicit {
        return mode;
    }
    if implies_stateless {
        return ModeArg::Stateless;
    }
    saved
        .and_then(|mode| ModeArg::from_str(mode.as_str(), true).ok())
        .unwrap_or(fallback)
}

fn build_tui_engine(mut args: TuiArgs) -> Result<EngineParts, String> {
    let workspace = args
        .workspace
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    let _ = ensure_trine_ignored(&workspace);
    let preferences = Preferences::load(&workspace);
    let mode = effective_mode(
        args.mode,
        preferences.mode,
        args.structured || args.schemaless,
        ModeArg::Stateless,
    );
    let cfg = Config::load();
    let (provider, model) =
        preferences.recall(args.provider.as_deref(), args.model.as_deref(), |name| {
            cfg.provider(name).is_some()
        });
    if provider.is_some() {
        args.provider = provider;
    }
    if model.is_some() {
        args.model = model;
    }
    let turbo =
        args.turbo || (!args.auto_approve && preferences.approvals.is_some_and(|a| a.turbo()));
    if args.structured && mode != ModeArg::Stateless {
        return Err("--structured is only supported with --mode stateless".to_string());
    }
    if args.schemaless && mode != ModeArg::Stateless {
        return Err("--schemaless is only supported with --mode stateless".to_string());
    }
    let run_args = RunArgs {
        prompt: String::new(),
        provider: args.provider,
        model: args.model,
        base_url: args.base_url,
        api_key_env: args.api_key_env,
        fallback: args.fallback,
        max_steps: args.max_steps,
        workspace: args.workspace,
        auto_approve: args.auto_approve || turbo,
        mode: Some(mode),
        schemaless: args.schemaless,
        budget: None,
        structured: args.structured,
        verify_cmd: None,
        max_verify_repairs: 3,
        epoch_percent: args.epoch_percent,
        hashline_legacy: args.hashline_legacy,
        oracle: None,
        oracle_url: None,
        oracle_format: "anthropic".to_string(),
        oracle_model: None,
        oracle_api_key_env: None,
    };
    if let Some(message) = run_args.workspace.as_ref().and_then(|workspace| {
        (!workspace.is_dir())
            .then(|| format!("workspace is not a directory: {}", workspace.display()))
    }) {
        return Err(message);
    }
    let (resolved, _cfg) = resolve(&run_args)?;
    let workspace = match run_args.workspace.clone() {
        Some(path) => path,
        None => std::env::current_dir().map_err(|e| format!("cannot read current dir: {e}"))?,
    };
    let oracle = resolve_oracle(&run_args, &cfg, &workspace)?;
    let settings = resolved.settings;
    let mut primary_provider = build_provider_with_key(
        "primary",
        &settings.as_provider_config(),
        settings.api_key.clone(),
    )?;
    if cfg.modes.stateless.auto_model_switch
        && settings.models.len() > 1
        && mode == ModeArg::Stateless
    {
        primary_provider = Arc::new(trine::providers::ModelPool::new(
            primary_provider,
            settings.models.clone(),
        ));
    }
    let mut providers = vec![primary_provider];
    providers.extend(resolved.fallbacks);
    let fallbacks = providers.split_off(1);
    let primary = providers.pop().expect("primary provider");
    let options = trine::drive::DriveOptions {
        mode: match mode {
            ModeArg::Basic => trine::drive::DriveMode::Basic,
            ModeArg::Hybrid => trine::drive::DriveMode::Hybrid,
            ModeArg::Stateless => trine::drive::DriveMode::Stateless,
            ModeArg::Auto => trine::drive::DriveMode::Auto,
        },
        structured: run_args.structured,
        schemaless: run_args.schemaless,
        turbo,
        epoch_percent: args.epoch_percent,
        hashline_legacy: args.hashline_legacy,
        provider: settings.provider_name.clone(),
        model: settings.model.clone(),
        workspace,
        max_steps: step_limit(run_args.max_steps),
        provider_config: settings.as_provider_config(),
        oracle,
    };
    Ok((options, primary, fallbacks))
}

fn opentui_available() -> bool {
    let entry = std::env::var("TRINE_TUI_DIR")
        .map(std::path::PathBuf::from)
        .unwrap_or_else(|_| std::path::PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tui"))
        .join("index.ts");
    entry.is_file()
        && std::process::Command::new("bun")
            .arg("--version")
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .status()
            .is_ok_and(|s| s.success())
}

async fn run_cli_command(args: TuiArgs) -> Result<(), String> {
    let show_summary = !args.no_summary;
    let (options, primary, fallbacks) = build_tui_engine(args)?;
    trine::cli::run_classic_cli(options, primary, fallbacks, show_summary).await
}

async fn run_tui_command(args: TuiArgs) -> Result<(), String> {
    let (options, primary, fallbacks) = build_tui_engine(args)?;
    if !opentui_available() {
        return Err(
            "no frontend available: install bun (https://bun.sh) and run `bun install` in tui/"
                .to_string(),
        );
    }
    trine::drive::run_tui_opentui(options, primary, fallbacks).await
}

async fn run_drive_command(args: TuiArgs) -> Result<(), String> {
    let (options, primary, fallbacks) = build_tui_engine(args)?;
    trine::drive::run_stdio(options, primary, fallbacks).await
}

/// `trine web` — serve the TUI 1:1 in a browser for remote machines.
/// The bun server runs the actual terminal frontend in a PTY per client and
/// streams it over WebSocket (xterm.js), so the web copy is literally the TUI.
async fn run_web_command(args: WebArgs) -> Result<(), String> {
    if !opentui_available() {
        return Err(
            "web UI needs bun: install bun (https://bun.sh) and run `bun install` in tui/"
                .to_string(),
        );
    }
    let app_dir = std::env::var("TRINE_TUI_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tui"));
    let entry = app_dir.join("web-server.ts");
    if !entry.is_file() {
        return Err(format!("web server script not found: {}", entry.display()));
    }
    let exe = std::env::current_exe().map_err(|e| format!("cannot resolve trine binary: {e}"))?;
    let workspace = args
        .workspace
        .clone()
        .unwrap_or_else(|| std::env::current_dir().unwrap_or_else(|_| PathBuf::from(".")));
    if !workspace.is_dir() {
        return Err(format!(
            "workspace is not a directory: {}",
            workspace.display()
        ));
    }
    let _ = ensure_trine_ignored(&workspace);
    let mut command = tokio::process::Command::new("bun");
    command
        .arg(&entry)
        .env("TRINE_WEB_PORT", args.port.to_string())
        .env("TRINE_WEB_BIND", &args.bind)
        .env("TRINE_WEB_BIN", &exe)
        .env("TRINE_WEB_WORKSPACE", &workspace)
        .env("TRINE_WEB_ROWS", args.rows.to_string())
        .env("TRINE_WEB_COLS", args.cols.to_string());
    if let Some(token) = &args.token {
        command.env("TRINE_WEB_TOKEN", token);
    }
    let status = command
        .status()
        .await
        .map_err(|e| format!("cannot start bun web server ({e}); install bun (https://bun.sh)"))?;
    if !status.success() {
        return Err(format!("web server exited with {status}"));
    }
    Ok(())
}

fn oracle_reply(args: OracleArgs) -> Result<PathBuf, String> {
    match args.command {
        OracleCommand::Reply {
            job_id,
            text,
            workspace,
        } => {
            let workspace = match workspace {
                Some(path) => path,
                None => {
                    std::env::current_dir().map_err(|e| format!("cannot read current dir: {e}"))?
                }
            };
            let _ = ensure_trine_ignored(&workspace);
            let answer = match text {
                Some(text) => text,
                None => {
                    let mut buffer = String::new();
                    std::io::stdin()
                        .read_to_string(&mut buffer)
                        .map_err(|e| format!("cannot read stdin: {e}"))?;
                    buffer
                }
            };
            if answer.trim().is_empty() {
                return Err("oracle reply is empty".to_string());
            }
            trine::oracle::write_reply(&workspace, &job_id, &answer).map_err(|e| e.to_string())
        }
    }
}

fn resolve_oracle(
    args: &RunArgs,
    cfg: &Config,
    workspace: &std::path::Path,
) -> Result<Option<Arc<OracleClient>>, String> {
    let cli_format = if args.oracle_format == "anthropic" {
        None
    } else {
        Some(
            BridgeFormat::parse(&args.oracle_format)
                .ok_or_else(|| format!("unknown --oracle-format `{}`", args.oracle_format))?,
        )
    };
    let backend = match args.oracle {
        Some(OracleArg::Bridge) => OracleBackend::Bridge(trine::oracle::BridgeConfig {
            url: args
                .oracle_url
                .clone()
                .or_else(|| cfg.oracle.bridge_url.clone())
                .unwrap_or_else(|| "http://127.0.0.1:8001/v1/messages".to_string()),
            model: args
                .oracle_model
                .clone()
                .or_else(|| cfg.oracle.bridge_model.clone()),
            api_key_env: args
                .oracle_api_key_env
                .clone()
                .or_else(|| cfg.oracle.bridge_api_key_env.clone()),
            format: cli_format
                .or_else(|| {
                    cfg.oracle
                        .bridge_format
                        .as_deref()
                        .and_then(BridgeFormat::parse)
                })
                .unwrap_or_default(),
        }),
        Some(OracleArg::Relay) => {
            let mut relay = default_relay_config(workspace);
            relay.dir = cfg
                .oracle
                .relay_dir
                .clone()
                .unwrap_or_else(|| trine::core::config::data_dir().join("oracle"));
            relay.max_wait_sec = cfg.oracle.max_wait_sec;
            relay.poll_interval_ms = cfg.oracle.poll_interval_ms;
            OracleBackend::Relay(relay)
        }
        None => match cfg.oracle.backend(workspace) {
            Some(backend) => backend,
            None => return Ok(None),
        },
    };
    Ok(Some(Arc::new(OracleClient::new(backend))))
}

async fn run(mut args: RunArgs) -> Result<RunOutcome, String> {
    let workspace = args.workspace.clone().unwrap_or_else(|| {
        std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."))
    });
    let _ = ensure_trine_ignored(&workspace);
    let mut preferences = Preferences::load(&workspace);
    let mode = effective_mode(
        args.mode,
        preferences.mode,
        args.structured || args.schemaless,
        ModeArg::Basic,
    );
    let cfg0 = Config::load();
    let (provider_flag, model_flag) =
        preferences.recall(args.provider.as_deref(), args.model.as_deref(), |name| {
            cfg0.provider(name).is_some()
        });
    if provider_flag.is_some() {
        args.provider = provider_flag;
    }
    if model_flag.is_some() {
        args.model = model_flag;
    }
    args.mode = Some(mode);
    args.workspace = Some(workspace.clone());

    if args.structured && mode != ModeArg::Stateless {
        return Err("--structured is only supported with --mode stateless".to_string());
    }
    if args.verify_cmd.is_some()
        && !(args.structured || matches!(mode, ModeArg::Hybrid | ModeArg::Auto))
    {
        return Err(
            "--verify-cmd requires --mode stateless --structured, --mode hybrid or --mode auto"
                .to_string(),
        );
    }
    if args.epoch_percent.is_some() && !matches!(mode, ModeArg::Hybrid | ModeArg::Auto) {
        return Err("--epoch-percent is only supported with --mode hybrid or auto".to_string());
    }

    let (resolved, cfg) = resolve(&args)?;
    let pref_mode = match mode {
        ModeArg::Basic => PreferenceMode::Basic,
        ModeArg::Stateless => PreferenceMode::Stateless,
        ModeArg::Hybrid => PreferenceMode::Hybrid,
        ModeArg::Auto => PreferenceMode::Auto,
    };
    preferences.set_mode(pref_mode);
    preferences.set_model(args.provider.as_deref(), &resolved.settings.model);
    let _ = preferences.save_workspace(&workspace);
    let settings = resolved.settings;

    let workspace = match args.workspace.clone() {
        Some(path) => path,
        None => std::env::current_dir().map_err(|e| format!("cannot read current dir: {e}"))?,
    };
    if !workspace.is_dir() {
        return Err(format!(
            "workspace is not a directory: {}",
            workspace.display()
        ));
    }
    let sessions_dir = trine::core::config::data_dir().join("sessions");
    std::fs::create_dir_all(&sessions_dir)
        .map_err(|e| format!("cannot create {}: {e}", sessions_dir.display()))?;

    let sink: Arc<dyn EventSink> = Arc::new(CliEventSink::new(args.auto_approve));

    let mut primary = build_provider_with_key(
        "primary",
        &settings.as_provider_config(),
        settings.api_key.clone(),
    )?;
    if cfg.modes.stateless.auto_model_switch
        && settings.models.len() > 1
        && mode == ModeArg::Stateless
    {
        let pool = trine::providers::ModelPool::new(primary, settings.models.clone());
        pool.attach_sink(sink.clone());
        primary = Arc::new(pool);
    }
    let provider: Arc<dyn LlmProvider> = if resolved.fallbacks.is_empty() {
        primary
    } else {
        let mut providers: Vec<Arc<dyn LlmProvider>> = vec![primary];
        providers.extend(resolved.fallbacks);
        let pool = fallback_pool(providers, sink.clone());
        Arc::new(pool)
    };

    let oracle = resolve_oracle(&args, &cfg, &workspace)?;
    let mut registry = ToolRegistry::new(&workspace);
    registry.set_hashline_legacy(args.hashline_legacy);
    registry.set_hooks(cfg.hooks.clone());
    if !cfg.mcp.is_empty() {
        let mcp = trine::mcp::McpManager::connect_all(cfg.mcp.clone()).await;
        for status in mcp.statuses().await {
            eprintln!(
                "[mcp {}] {} tools={} resources={} prompts={}{}",
                status.name,
                status.status,
                status.tools,
                status.resources,
                status.prompts,
                status
                    .error
                    .map(|error| format!(" ({error})"))
                    .unwrap_or_default()
            );
        }
        registry.set_mcp(std::sync::Arc::new(mcp));
    }
    if let Some(client) = oracle.clone() {
        registry.set_oracle(client);
    }
    let legacy_prompt = args
        .hashline_legacy
        .then(|| default_system_prompt_with(&workspace, true));
    let session_id = format!("sess-{}", now_millis());
    registry.set_session(&session_id);
    registry.set_subagent(Arc::new(trine::modes::subagent::SubagentExecutor::new(
        provider.clone(),
        oracle.clone(),
        workspace.clone(),
        sink.clone(),
        settings.model.clone(),
        session_id.clone(),
        false,
        false,
    )));
    let mut transcript = JsonlTranscript::new(&session_id, &sessions_dir)
        .map_err(|e| format!("cannot open transcript: {e}"))?;
    let model_class = preferences.model_class(&settings.model);

    match mode {
        ModeArg::Basic => {
            if args.schemaless {
                return Err("--schemaless is only supported with --mode stateless".to_string());
            }
            let config = BasicLoopConfig {
                model: settings.model,
                workspace_root: workspace,
                max_steps: step_limit(args.max_steps),
                system_prompt: legacy_prompt.clone(),
                temperature: None,
                num_ctx: None,
            };
            run_basic_loop(
                provider.as_ref(),
                &registry,
                sink.as_ref(),
                &mut transcript,
                &config,
                &args.prompt,
            )
            .await
            .map_err(|e| e.to_string())
        }
        ModeArg::Stateless => {
            let budget = args.budget.map(BudgetProfile::from).unwrap_or_default();
            let structured = cfg.modes.structured.clone();
            let verify_cmd = args.verify_cmd.clone().or_else(|| {
                if args.structured {
                    structured.verify_cmd.clone()
                } else {
                    None
                }
            });
            let config = StatelessConfig {
                model: settings.model,
                workspace_root: workspace,
                max_steps: step_limit(args.max_steps),
                budget,
                schemaless: args.schemaless,
                max_step_retries: cfg.modes.stateless.max_step_retries,
                system_prompt: legacy_prompt.clone().map(|base| {
                    trine::modes::stateless::stateless_header_from_with(base, args.schemaless, true)
                }),
                budget_locked: args.budget.is_some(),
                structured: args.structured,
                verify_cmd,
                max_verify_repairs: args.max_verify_repairs,
                oracle,
                temperature: None,
                num_ctx: None,
                max_packet_tokens: cfg.modes.stateless.max_packet_tokens,
                reserve_output_tokens: cfg.modes.stateless.reserve_output_tokens,
                model_profiles: cfg.model_profiles.clone(),
                model_class,
                prune_tool_results: cfg.modes.stateless.prune_tool_results,
            };
            run_stateless_loop(
                provider.as_ref(),
                &registry,
                sink.as_ref(),
                &mut transcript,
                &config,
                &args.prompt,
            )
            .await
            .map_err(|e| e.to_string())
        }
        ModeArg::Hybrid | ModeArg::Auto => {
            let auto = mode == ModeArg::Auto;
            let hybrid = cfg.modes.hybrid.clone();
            let mut config = HybridConfig::new(settings.model, workspace)
                .with_epoch_percent(args.epoch_percent.unwrap_or(if auto {
                    50
                } else {
                    hybrid.epoch_percent
                }))
                .with_max_context_tokens(hybrid.max_context_tokens)
                .with_auto(auto);
            config.max_steps = step_limit(args.max_steps);
            config.verify_cmd = args.verify_cmd.clone();
            config.model_profiles = cfg.model_profiles.clone();
            config.model_class = model_class;
            config.prune_tool_results = hybrid.prune_tool_results;
            config.checkpoint_compaction = hybrid.checkpoint_compaction;
            config.native_compaction = hybrid.native_compaction;
            config.system_prompt =
                legacy_prompt.map(|base| format!("{base}{}", trine::modes::hybrid::HYBRID_SUFFIX));
            run_hybrid_loop(
                provider.as_ref(),
                &registry,
                sink.as_ref(),
                &mut transcript,
                &config,
                &args.prompt,
                &mut None,
            )
            .await
            .map_err(|e| e.to_string())
        }
    }
}

/// `--max-steps` is opt-in: absent (or 0) means the agent runs until it
/// finishes, the verify gate settles, an error aborts, or the user cancels.
fn step_limit(max_steps: Option<usize>) -> usize {
    match max_steps {
        None | Some(0) => trine::modes::UNLIMITED_STEPS,
        Some(steps) => steps,
    }
}

fn resolve(args: &RunArgs) -> Result<(Resolved, Config), String> {
    let cfg = Config::load();
    let mut kind = ProviderKind::OpenAiCompat;
    let mut base_url = args.base_url.clone();
    let mut model = args.model.clone();
    let mut api_key_env = args.api_key_env.clone();
    let mut config_api_key: Option<String> = None;
    let mut idle_timeout = DEFAULT_IDLE_TIMEOUT;
    let mut rpm_limit = None;
    let mut tpm_limit = None;
    let mut anthropic_beta = None;
    let mut models = Vec::new();
    let mut max_context_tokens = None;
    let mut model_context_tokens = HashMap::new();

    let provider_name = args.provider.clone().or_else(|| {
        if cfg.default_provider.is_empty() {
            None
        } else {
            Some(cfg.default_provider.clone())
        }
    });
    if let Some(name) = provider_name.as_deref() {
        match cfg.provider(name) {
            Some(provider) => {
                kind = provider.kind;
                config_api_key = provider.api_key.clone();
                if base_url.is_none() {
                    base_url = provider.base_url.clone();
                }
                if model.is_none() && !provider.default_model.is_empty() {
                    model = Some(provider.default_model.clone());
                }
                if api_key_env.is_none() {
                    api_key_env = Some(provider.api_key_env.clone());
                }
                idle_timeout = Duration::from_secs(provider.timeout_idle_secs.max(1));
                rpm_limit = provider.rpm_limit;
                tpm_limit = provider.tpm_limit;
                anthropic_beta = provider.anthropic_beta.clone();
                models = provider.models.clone();
                max_context_tokens = provider.max_context_tokens;
                model_context_tokens = provider.model_context_tokens.clone();
            }
            None if args.provider.is_some() => {
                return Err(format!("provider `{name}` is not configured"));
            }
            None => {}
        }
    }

    let base_url = base_url
        .or_else(|| env_non_empty("OPENAI_BASE_URL"))
        .or_else(|| env_non_empty("TRINE_BASE_URL"))
        .unwrap_or_else(|| kind.default_base_url().to_string());
    let model = model
        .or_else(|| env_non_empty("TRINE_MODEL"))
        .or_else(|| env_non_empty("OPENAI_MODEL"))
        .unwrap_or_else(|| "gpt-4o-mini".to_string());
    let api_key_env = api_key_env.unwrap_or_else(|| "OPENAI_API_KEY".to_string());
    let api_key = config_api_key
        .filter(|key| !key.trim().is_empty())
        .or_else(|| env_non_empty(&api_key_env))
        .or_else(|| env_non_empty("TRINE_API_KEY"));

    let mut fallbacks = Vec::new();
    for name in &args.fallback {
        let provider = cfg
            .provider(name)
            .ok_or_else(|| format!("fallback provider `{name}` is not configured"))?;
        fallbacks.push(build_provider(name, provider)?);
    }

    let settings = Settings {
        provider_name: provider_name.unwrap_or_else(|| "primary".to_string()),
        kind,
        base_url,
        model,
        api_key,
        api_key_env,
        idle_timeout,
        rpm_limit,
        tpm_limit,
        anthropic_beta,
        models,
        max_context_tokens,
        model_context_tokens,
    };
    Ok((
        Resolved {
            settings,
            fallbacks,
        },
        cfg,
    ))
}

fn fallback_pool(providers: Vec<Arc<dyn LlmProvider>>, sink: Arc<dyn EventSink>) -> FallbackPool {
    let pool = FallbackPool::new(providers);
    pool.attach_sink(sink);
    pool
}

fn env_non_empty(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|value| !value.is_empty())
}

fn now_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0)
}

async fn run_bench_command(args: BenchArgs) -> Result<(), String> {
    match args.command {
        BenchCommand::Report { limit, workspace } => {
            let ws = match workspace {
                Some(p) => p,
                None => std::env::current_dir().map_err(|e| format!("current dir: {e}"))?,
            };
            let store = trine::memory::MemoryStore::open(&ws).map_err(|e| e.to_string())?;
            let rows = store.list_bench_runs(limit).map_err(|e| e.to_string())?;
            let results: Vec<trine::bench::BenchResult> = rows.iter().map(Into::into).collect();
            print!("{}", trine::bench::render_markdown(&results));
            Ok(())
        }
        BenchCommand::Run(run_args) => {
            if !(0.0..=0.5).contains(&run_args.chaos) {
                return Err("--chaos must be within 0.0..=0.5".to_string());
            }
            let tasks = if run_args.tasks == "builtin" {
                trine::bench::builtin_tasks()
            } else {
                trine::bench::load_tasks_from_path(&PathBuf::from(&run_args.tasks))?
            };
            let modes = run_args
                .modes
                .iter()
                .map(|m| trine::bench::BenchMode::parse(m))
                .collect::<Result<Vec<_>, _>>()?;

            let cfg = Config::load();
            let mut fallbacks: Vec<Arc<dyn LlmProvider>> = Vec::new();
            for spec in &run_args.fallback {
                let (pname, _) = spec.split_once('/').unwrap_or((spec.as_str(), ""));
                let pcfg = cfg
                    .provider(pname)
                    .ok_or_else(|| format!("fallback provider `{pname}` is not configured"))?;
                fallbacks.push(build_provider(pname, pcfg)?);
            }

            let model_specs_raw = if run_args.models.is_empty() {
                let default_name = if cfg.default_provider.is_empty() {
                    "default".to_string()
                } else {
                    cfg.default_provider.clone()
                };
                vec![default_name]
            } else {
                run_args.models.clone()
            };

            let mut models = Vec::new();
            for spec in model_specs_raw {
                let (pname, model_override) = match spec.split_once('/') {
                    Some((p, m)) => (p, Some(m.to_string())),
                    None => (spec.as_str(), None),
                };
                let (provider, model_id) = if let Some(pcfg) = cfg.provider(pname) {
                    let m = model_override.unwrap_or_else(|| {
                        pcfg.model
                            .clone()
                            .unwrap_or_else(|| pcfg.default_model.clone())
                    });
                    (build_provider(pname, pcfg)?, m)
                } else {
                    let fallback_args = RunArgs {
                        prompt: String::new(),
                        provider: None,
                        model: model_override.or_else(|| Some(pname.to_string())),
                        base_url: None,
                        api_key_env: None,
                        fallback: Vec::new(),
                        max_steps: None,
                        workspace: None,
                        auto_approve: true,
                        mode: Some(ModeArg::Basic),
                        schemaless: false,
                        budget: None,
                        structured: false,
                        verify_cmd: None,
                        max_verify_repairs: 3,
                        epoch_percent: None,
                        hashline_legacy: false,
                        oracle: None,
                        oracle_url: None,
                        oracle_format: "anthropic".to_string(),
                        oracle_model: None,
                        oracle_api_key_env: None,
                    };
                    let (resolved, _) = resolve(&fallback_args)?;
                    let p = build_provider_with_key(
                        pname,
                        &resolved.settings.as_provider_config(),
                        resolved.settings.api_key,
                    )?;
                    (p, resolved.settings.model)
                };

                let wrapped: Arc<dyn LlmProvider> = if run_args.chaos > 0.0 {
                    Arc::new(trine::bench::ChaosProvider::new(
                        ArcProvider(provider),
                        run_args.chaos,
                        0x5eed,
                    ))
                } else {
                    provider
                };
                let effective_provider: Arc<dyn LlmProvider> = if fallbacks.is_empty() {
                    wrapped
                } else {
                    let mut all = vec![wrapped];
                    all.extend(fallbacks.clone());
                    Arc::new(FallbackPool::new(all))
                };
                let pricing = cfg
                    .pricing
                    .get(&spec)
                    .or_else(|| cfg.pricing.get(&model_id))
                    .map(|price| trine::bench::ModelPricing {
                        input_per_1m: price.input,
                        cached_per_1m: price.cached,
                        output_per_1m: price.output,
                    })
                    .or_else(|| trine::bench::ModelPricing::builtin_for_model(&model_id))
                    .or_else(|| trine::bench::ModelPricing::builtin_for_model(&spec))
                    .unwrap_or_default();
                models.push(trine::bench::BenchModelSpec {
                    preset_name: spec,
                    model: model_id,
                    provider: effective_provider,
                    pricing,
                    max_context_tokens: run_args.bench_max_context,
                    temperature: run_args.temperature,
                    num_ctx: run_args.num_ctx,
                });
            }

            let ws = match run_args.workspace {
                Some(p) => Some(p),
                None => std::env::current_dir().ok(),
            };
            let bench_cfg = trine::bench::BenchConfig {
                tasks,
                modes,
                models,
                db_workspace: ws,
            };
            let results = trine::bench::run_benchmark(&bench_cfg).await;
            print!("{}", trine::bench::render_markdown(&results));
            if let Some(out) = &run_args.out {
                trine::bench::write_report(out, &results)?;
            }
            Ok(())
        }
    }
}

struct ArcProvider(Arc<dyn LlmProvider>);

#[async_trait::async_trait]
impl LlmProvider for ArcProvider {
    fn id(&self) -> &str {
        self.0.id()
    }
    fn active_id(&self) -> String {
        self.0.active_id()
    }
    fn capabilities(&self) -> &trine::providers::ProviderCapabilities {
        self.0.capabilities()
    }
    fn budget_hint(&self) -> Option<BudgetProfile> {
        self.0.budget_hint()
    }
    async fn stream(
        &self,
        req: trine::providers::ProviderRequest,
    ) -> Result<trine::providers::ProviderStream, trine::core::types::ProviderError> {
        self.0.stream(req).await
    }
}
