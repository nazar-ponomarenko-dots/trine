//! Empirical size check: how big do requests get in stateless vs auto when
//! both run the same long tool sequence? Prints a table (run with
//! `--nocapture`) and asserts only the invariants that must hold.

use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering};

use trine::core::events::{AgentEvent, EventSink};
use trine::core::transcript::JsonlTranscript;
use trine::core::types::{ContentBlock, Message, ProviderError, Role, StopReason, ToolCall};
use trine::modes::hybrid::{HybridConfig, run_hybrid_loop};
use trine::modes::stateless::{StatelessConfig, run_stateless_loop};
use trine::providers::{
    LlmProvider, ProviderCapabilities, ProviderRequest, ProviderStream, StreamEvent,
};
use trine::tools::dispatcher::ToolRegistry;

const STEPS: usize = 24;
const WINDOW_TOKENS: usize = 4_000;
const FILE_LINES: usize = 120;

struct SizeProvider {
    step: AtomicUsize,
    requests: Mutex<Vec<ProviderRequest>>,
    caps: ProviderCapabilities,
}

impl SizeProvider {
    fn new() -> Self {
        Self {
            step: AtomicUsize::new(0),
            requests: Mutex::new(Vec::new()),
            caps: ProviderCapabilities {
                max_context_tokens: WINDOW_TOKENS,
                ..ProviderCapabilities::default()
            },
        }
    }

    fn sizes(&self) -> Vec<usize> {
        self.requests
            .lock()
            .unwrap()
            .iter()
            .map(request_chars)
            .collect()
    }
}

fn block_chars(block: &ContentBlock) -> usize {
    match block {
        ContentBlock::Text { text } | ContentBlock::Thinking { text, .. } => text.len(),
        ContentBlock::ToolCall {
            name, arguments, ..
        } => name.len() + arguments.to_string().len(),
        ContentBlock::ToolResult { content, .. } => content.len(),
    }
}

fn request_chars(request: &ProviderRequest) -> usize {
    let messages: usize = request
        .messages
        .iter()
        .map(|message| {
            message.content.iter().map(block_chars).sum::<usize>()
                + message
                    .tool_calls
                    .iter()
                    .flatten()
                    .map(|call| call.name.len() + call.arguments.to_string().len())
                    .sum::<usize>()
        })
        .sum();
    let tools = serde_json::to_string(&request.tools)
        .map(|json| json.len())
        .unwrap_or(0);
    request.system_prompt.len() + messages + tools
}

#[async_trait::async_trait]
impl LlmProvider for SizeProvider {
    fn id(&self) -> &str {
        "size-mock"
    }

    fn capabilities(&self) -> &ProviderCapabilities {
        &self.caps
    }

    async fn stream(&self, request: ProviderRequest) -> Result<ProviderStream, ProviderError> {
        self.requests.lock().unwrap().push(request);
        let step = self.step.fetch_add(1, Ordering::SeqCst);
        let (stop_reason, message) = if step < STEPS {
            let call = ToolCall {
                id: format!("call-{step}"),
                name: "read".to_string(),
                arguments: serde_json::json!({ "path": format!("f{step}.txt") }),
                raw_arguments: None,
                thought_signature: None,
            };
            (
                StopReason::ToolCalls,
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: format!("reading f{step}"),
                    }],
                    tool_calls: Some(vec![call]),
                },
            )
        } else {
            (
                StopReason::EndTurn,
                Message {
                    role: Role::Assistant,
                    content: vec![ContentBlock::Text {
                        text: "<summary>finished</summary> done".to_string(),
                    }],
                    tool_calls: None,
                },
            )
        };
        Ok(Box::pin(futures_util::stream::iter(vec![
            StreamEvent::Done {
                stop_reason,
                message,
            },
        ])))
    }
}

#[derive(Default)]
struct CountingSink {
    compactions: AtomicUsize,
}

impl EventSink for CountingSink {
    fn emit(&self, event: AgentEvent) {
        if let AgentEvent::EpochCompacted { .. } = event {
            self.compactions.fetch_add(1, Ordering::Relaxed);
        }
    }
}

fn workspace() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    for step in 0..STEPS {
        let body: String = (1..=FILE_LINES)
            .map(|line| format!("line {line}: some ordinary source text\n"))
            .collect();
        std::fs::write(dir.path().join(format!("f{step}.txt")), body).unwrap();
    }
    dir
}

fn summarize(label: &str, sizes: &[usize], compactions: usize) {
    let total: usize = sizes.iter().sum();
    let max = sizes.iter().copied().max().unwrap_or(0);
    let avg = total / sizes.len().max(1);
    println!(
        "{label:10} requests={:3} total={total:8} avg={avg:7} max={max:7} compactions={compactions}",
        sizes.len()
    );
}

#[tokio::test]
async fn stateless_and_auto_request_sizes_on_the_same_tool_sequence() {
    let dir = workspace();
    let registry = ToolRegistry::new(dir.path());
    let sessions = dir.path().join(".trine/sessions");

    // stateless
    let stateless_provider = SizeProvider::new();
    let stateless_sink = CountingSink::default();
    let mut transcript = JsonlTranscript::new("stateless-size", &sessions).unwrap();
    let mut stateless_config = StatelessConfig::new("mock", dir.path());
    stateless_config.max_steps = STEPS + 1;
    let stateless_outcome = run_stateless_loop(
        &stateless_provider,
        &registry,
        &stateless_sink,
        &mut transcript,
        &stateless_config,
        "walk the files",
    )
    .await
    .expect("stateless completes");

    // auto at several epoch thresholds
    let mut auto_runs = Vec::new();
    for percent in [50u8, 65, 80] {
        let auto_provider = SizeProvider::new();
        let auto_sink = CountingSink::default();
        let mut transcript =
            JsonlTranscript::new(&format!("auto-size-{percent}"), &sessions).unwrap();
        let auto_config = HybridConfig::new("mock", dir.path())
            .with_auto(true)
            .with_max_context_tokens(WINDOW_TOKENS)
            .with_epoch_percent(percent)
            .with_max_steps(STEPS + 1);
        let mut ledger = None;
        let auto_outcome = run_hybrid_loop(
            &auto_provider,
            &registry,
            &auto_sink,
            &mut transcript,
            &auto_config,
            "walk the files",
            &mut ledger,
        )
        .await
        .expect("auto completes");
        assert_eq!(auto_outcome, trine::modes::RunOutcome::Completed);
        auto_runs.push((
            percent,
            auto_provider.sizes(),
            auto_sink.compactions.load(Ordering::Relaxed),
        ));
    }

    let stateless_sizes = stateless_provider.sizes();
    summarize("stateless", &stateless_sizes, 0);
    for (percent, sizes, compactions) in &auto_runs {
        summarize(&format!("auto@{percent}%"), sizes, *compactions);
    }

    assert_eq!(stateless_outcome, trine::modes::RunOutcome::Completed);
    for (percent, sizes, compactions) in &auto_runs {
        assert!(
            *compactions > 0,
            "auto@{percent}% must compact at least once"
        );
        // 4k tokens is roughly 16k chars; allow a wide margin but catch
        // unbounded epoch growth.
        assert!(
            sizes.iter().copied().max().unwrap_or(0) < WINDOW_TOKENS * 12,
            "auto@{percent}% requests must stay bounded"
        );
        assert!(
            *compactions <= STEPS / 2 + 1,
            "auto@{percent}% must not compact on almost every step: {compactions} compactions"
        );
    }
    assert!(
        stateless_sizes.iter().copied().max().unwrap_or(0) < WINDOW_TOKENS * 12,
        "stateless packets must stay bounded"
    );
}
