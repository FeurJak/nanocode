#[cfg(unix)]
type Result<T> = std::result::Result<T, Box<dyn std::error::Error + Send + Sync>>;

#[cfg(unix)]
mod embed {
    use nanocode::subagents::{SpawnPolicy, SpawnRoute, SpawnRouter};
    use nanocode::tools::hold::{
        Answer, HoldCall, HoldLedger, HoldPolicy, Holds, Judgment, LedgerError, Resumption, Running,
    };
    use nanocode::{HostFuture, Thinking};
    use serde_json::value::RawValue;
    use std::sync::Arc;

    pub struct Guard;

    impl HoldPolicy for Guard {
        fn judge<'a>(&'a self, call: HoldCall<'a>) -> HostFuture<'a, Judgment> {
            Box::pin(async move {
                eprintln!(
                    "hold policy: session {} tool {} in {}",
                    call.session_id,
                    call.tool,
                    call.directory.unwrap_or("-")
                );
                match call.tool == "Bash" && call.input.get().contains("rm -rf") {
                    true => Judgment::Refuse {
                        message: "this host refuses recursive deletes".to_owned(),
                    },
                    false => Judgment::Run,
                }
            })
        }
    }

    pub struct NoHolds;

    impl HoldLedger for NoHolds {
        fn hold<'a>(
            &'a self,
            key: &'a str,
            _call: HoldCall<'a>,
            _card: &'a RawValue,
        ) -> HostFuture<'a, Result<(), LedgerError>> {
            Box::pin(async move {
                Err(LedgerError::Journal(format!(
                    "this host keeps no holds ({key})"
                )))
            })
        }

        fn resolve<'a>(
            &'a self,
            key: &'a str,
            _answer: Answer,
        ) -> HostFuture<'a, Result<Resumption, LedgerError>> {
            Box::pin(async move {
                Err(LedgerError::Journal(format!(
                    "this host keeps no holds ({key})"
                )))
            })
        }

        fn running<'a>(&'a self, _call_id: &'a str) -> HostFuture<'a, Option<Running>> {
            Box::pin(async { None })
        }

        fn claim<'a>(&'a self, _key: &'a str) -> HostFuture<'a, bool> {
            Box::pin(async { false })
        }

        fn release<'a>(&'a self, _key: &'a str) -> HostFuture<'a, Result<(), LedgerError>> {
            Box::pin(async { Ok(()) })
        }
    }

    pub struct ByRole {
        pub workspace: std::path::PathBuf,
        pub spawned: std::sync::atomic::AtomicU32,
    }

    impl SpawnRouter for ByRole {
        fn resolve<'life0, 'life1, 'life2, 'life3, 'life4, 'async_trait>(
            &'life0 self,
            _parent_session_id: &'life1 str,
            role: &'life2 str,
            _task: &'life3 str,
            options: nanocode::agent::SpawnOptions,
            _host_context: Option<&'life4 str>,
        ) -> nanocode::subagents::RouteFuture<'async_trait, std::io::Result<SpawnRoute>>
        where
            'life0: 'async_trait,
            'life1: 'async_trait,
            'life2: 'async_trait,
            'life3: 'async_trait,
            'life4: 'async_trait,
            Self: 'async_trait,
        {
            let model = match role {
                "explore" => nanocode::ModelSelection::Claude(nanocode::ClaudeModel::Haiku55),
                "codex" => nanocode::ModelSelection::Codex(nanocode::Model::Luna),
                _ => nanocode::ModelSelection::Claude(nanocode::ClaudeModel::Sonnet55),
            };
            let reference = format!("role {role}");
            let options = options.harness_model(model).thinking(Thinking::Low);
            let workdir = matches!(role, "implement" | "codex").then(|| {
                let count = self
                    .spawned
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                self.workspace
                    .join("children")
                    .join(format!("{role}-{count}"))
            });
            Box::pin(async move {
                let options = match workdir {
                    Some(workdir) => {
                        std::fs::create_dir_all(&workdir)?;
                        options.workdir(workdir)
                    }
                    None => options,
                };
                Ok(SpawnRoute { options, reference })
            })
        }

        fn bind(
            &self,
            parent_session_id: &str,
            child_session_id: &str,
            reference: &str,
            _host_context: Option<&str>,
        ) -> std::io::Result<()> {
            eprintln!("spawn router: {parent_session_id} -> {child_session_id} ({reference})");
            Ok(())
        }
    }

    pub fn holds() -> Holds {
        Holds::new(Arc::new(Guard), Arc::new(NoHolds))
    }

    pub fn policy() -> SpawnPolicy {
        SpawnPolicy {
            budgets: true,
            ..SpawnPolicy::default()
        }
    }
}

#[cfg(unix)]
async fn run() -> Result<()> {
    use nanocode::claude::bedrock::Bedrock;
    use nanocode::{ClaudeClient, ClaudeHarness, Nanocode, PromptRequest, gates};
    use std::sync::Arc;

    let args: Vec<String> = std::env::args().skip(1).collect();
    if args.len() < 3 || args.first().is_some_and(|arg| arg == "--help") {
        return Err("usage: bedrock_embed STORE_DIR WORKSPACE [--resume SESSION] PROMPT...\nClaude on Amazon Bedrock with CLAUDE_CODE_USE_BEDROCK's variables (AWS_PROFILE, AWS_REGION, ...): a hold policy on every agent's tool calls, a spawn router by role (implement and codex children get their own directory), budgets on. NANOCODE_EXAMPLE_OPENAI_BASE points the Codex harness, used by codex children, at a Responses endpoint.".into());
    }
    let client = ClaudeClient::bedrock(ClaudeClient::http_client(), Bedrock::from_env()?);
    let (store, logs) = gates::gate_sessions(
        gates::home_gates(std::path::Path::new(&args[0])).await?,
        Arc::new(gates::ClaudeExtract::new(Vec::new())),
    );
    let store = nanocode::session_store(store)?;
    let runtime = Nanocode::builder()
        .claude(ClaudeHarness::new(client))
        .openai(match std::env::var("NANOCODE_EXAMPLE_OPENAI_BASE") {
            Ok(base) => nanocode::OpenAi::builder(nanocode::codex::OpenAiAuth::api_key(
                std::env::var("OPENAI_API_KEY").unwrap_or_default(),
            ))
            .api_base_url(base)
            .transport(nanocode::codex::transport::ResponsesTransport::Https)
            .websocket_warmup(false)
            .build()?,
            Err(_) => nanocode::OpenAi::default(),
        })
        .durability(store)
        .gate_turns(Arc::clone(logs.facts()))
        .workspace(&args[1])
        .holds(embed::holds())
        .spawn_router(Arc::new(embed::ByRole {
            workspace: std::path::PathBuf::from(&args[1]),
            spawned: std::sync::atomic::AtomicU32::new(0),
        }))
        .spawn_policy(embed::policy())
        .without_cua()
        .runner_management(false)
        .build_async()
        .await?;
    let outcome: Result<()> = async {
        let (resume, prompt) = match args.get(2).map(String::as_str) {
            Some("--resume") if args.len() > 4 => (Some(&args[3]), &args[4..]),
            _ => (None, &args[2..]),
        };
        let (agent, _events) = match resume {
            Some(session) => runtime.open_session(session).await?,
            None => {
                runtime
                    .spawn()
                    .backend::<nanocode::Claude>()
                    .model(nanocode::ClaudeModel::Opus55)
                    .build()
                    .await?
            }
        };
        eprintln!("session {}", agent.session_id());
        let result = agent
            .prompt(PromptRequest::new(prompt.join(" ")))
            .await?
            .result()
            .await?;
        println!("{}", result.final_message());
        eprintln!(
            "root turn usd {:?}",
            result
                .usage()
                .and_then(|usage| usage.estimated_cost())
                .map(|cost| cost.amount().decimal())
        );
        if let Some(control) = runtime.subagents() {
            let cost = control.tree_cost(agent.session_id()).await?;
            for entry in cost.agents() {
                eprintln!(
                    "child {} role {} usd {:?} budget {:?} status {:?}",
                    entry.agent_id,
                    entry.role,
                    entry.usage.cost_usd.map(|usd| usd.decimal()),
                    entry.budget_usd.map(|usd| usd.decimal()),
                    entry.status
                );
            }
            for (role, usage) in cost.by_role() {
                eprintln!(
                    "role {role}: {} turns, usd {:?}",
                    usage.completed_turns,
                    usage.cost_usd.map(|usd| usd.decimal())
                );
            }
            eprintln!(
                "children total usd {:?}",
                cost.total().cost_usd.map(|usd| usd.decimal())
            );
        }
        agent.flush().await?;
        Ok(())
    }
    .await;
    let shutdown = runtime.shutdown().await;
    outcome?;
    shutdown?;
    Ok(())
}

#[cfg(unix)]
fn main() -> std::process::ExitCode {
    if let Some(code) = nanocode::shell::serve_if_requested() {
        return code;
    }
    if let Err(error) = nanocode::shell::install() {
        eprintln!("{error}");
        return std::process::ExitCode::FAILURE;
    }
    let outcome = nanocode_executor::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(Into::into)
        .and_then(|runtime| runtime.block_on(run()));
    match outcome {
        Ok(()) => std::process::ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("{error}");
            std::process::ExitCode::FAILURE
        }
    }
}

#[cfg(not(unix))]
fn main() {}
