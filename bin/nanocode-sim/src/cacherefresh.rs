use std::{
    sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    },
    time::Duration,
};

use nanocode::{
    ClaudeClient, Nanocode, PromptRequest, Thinking, Tools,
    claude::{
        CACHE_LIFETIME, KeptCache, Settled,
        transport::{HttpError, HttpFuture, HttpRequest, HttpResponse, HttpTransport},
    },
};
use nanocode_agent_core::events::AgentEventKind;
use nanocode_durability_core::KeyValueStore;
use nanocode_sync::Atom;
use serde_json::{Value, json};

use crate::{
    executor::{Clock, Ended, Executor, Task},
    faults::{Durability, Profile},
    rng::{Rng, fnv},
    steercarry::event_stream,
    store::{Mutation as StoreMutation, SimKv},
};

const SESSION: &str = "0190f5a2-7c1e-7000-8000-0000cace0001";
const TOOL: &str = "hold";
const CLAUDE_MODEL: &str = "claude-haiku-5-5";
const BASE_URL: &str = "http://model.sim/v1";
const CACHED_TOKENS: u64 = 4_096;
const POLICY_CASES: u64 = 64;
const SOURCE: &str = "cache_refresh";
const REACH: Duration = Duration::from_secs(1);

#[derive(Default)]
struct Wire {
    calls: AtomicU64,
    refreshes: Atom<Vec<(u64, u64)>>,
    clock: Atom<Option<Arc<Clock>>>,
}

struct Hold(Duration);

impl nanocode::FunctionHandler for Hold {
    fn call<'a>(
        &'a self,
        _name: &'a str,
        _input: Value,
        _context: nanocode::tools::ToolContext<'a>,
    ) -> nanocode::HostFuture<'a, Result<Value, String>> {
        Box::pin(async move {
            nanocode_platform::sleep(self.0).await;
            Ok(Value::String("held".to_owned()))
        })
    }
}

struct ClaudeWire(Arc<Wire>);

fn json_headers() -> nanocode_http::types::HeaderMap {
    let mut headers = event_stream();
    headers.insert(
        nanocode_http::types::header::CONTENT_TYPE,
        nanocode_http::types::HeaderValue::from_static("application/json"),
    );
    headers
}

impl HttpTransport for ClaudeWire {
    fn post(&self, request: HttpRequest) -> HttpFuture<'_, Result<HttpResponse, HttpError>> {
        Box::pin(async move {
            let body: Value = serde_json::from_str(&request.body).unwrap_or(Value::Null);
            drop(request);
            nanocode_platform::sleep(REACH).await;
            if body["max_tokens"].as_u64() == Some(0) {
                let at = self
                    .0
                    .clock
                    .read(|clock| clock.as_ref().map_or(0, |clock| clock.now_ns()));
                let number = {
                    let mut number = 0;
                    self.0.refreshes.update(|refreshes| {
                        refreshes.push((at, CACHED_TOKENS + refreshes.len() as u64));
                        number = refreshes.len() as u64;
                    });
                    number
                };
                let reply = json!({"id": format!("msg_refresh{number}"), "type": "message", "role": "assistant", "model": CLAUDE_MODEL, "content": [], "stop_reason": "max_tokens", "stop_sequence": null, "usage": {"input_tokens": 2, "cache_read_input_tokens": CACHED_TOKENS + number - 1, "cache_creation_input_tokens": 0, "output_tokens": 0}});
                return Ok(HttpResponse::new(
                    nanocode_http::types::StatusCode::OK,
                    json_headers(),
                    Box::pin(nanocode_sync::stream::once(async move {
                        Ok(reply.to_string().into_bytes())
                    })),
                ));
            }
            let number = self.0.calls.fetch_add(1, Ordering::AcqRel) + 1;
            let sse = if number == 1 {
                crate::server::events(
                    CLAUDE_MODEL,
                    "refresh-tool",
                    &json!({"type": "tool_use", "id": "toolu_refresh1", "name": TOOL, "input": {}}),
                    Some(json!({"type": "input_json_delta", "partial_json": "{}"})),
                    "tool_use",
                )
            } else {
                crate::server::events(
                    CLAUDE_MODEL,
                    &format!("refresh{number}"),
                    &json!({"type": "text", "text": ""}),
                    Some(json!({"type": "text_delta", "text": "done"})),
                    "end_turn",
                )
            };
            Ok(HttpResponse::new(
                nanocode_http::types::StatusCode::OK,
                event_stream(),
                Box::pin(nanocode_sync::stream::once(
                    async move { Ok(sse.into_bytes()) },
                )),
            ))
        })
    }
}

fn runtime(
    wire: &Arc<Wire>,
    kv: SimKv,
    hold: Duration,
    idle: Duration,
) -> Result<Nanocode, String> {
    let tools = Tools::builder()
        .without_defaults()
        .tool(nanocode::FunctionTool::new(
            TOOL,
            "Wait for a while",
            json!({"type": "object", "properties": {}}),
            Arc::new(Hold(hold)),
        ))
        .build()
        .map_err(|error| format!("tools: {error}"))?;
    let client = ClaudeClient::messages_api(
        BASE_URL,
        "sk-sim",
        Duration::from_secs(10),
        Duration::from_secs(600),
    )
    .map_err(|error| format!("claude client: {error}"))?
    .with_transport(ClaudeWire(Arc::clone(wire)));
    let store = nanocode::session_store(KeyValueStore::new(kv))
        .map_err(|error| format!("session store: {error}"))?;
    Nanocode::builder()
        .tools(tools)
        .durability(store)
        .runner_management(false)
        .thinking(Thinking::Low)
        .workspace(std::env::temp_dir())
        .claude(
            nanocode::ClaudeHarness::new(client)
                .direct_tools_for(|_| true)
                .configure(move |builder| Ok(builder.cache_refresh_idle(idle))),
        )
        .build()
        .map_err(|error| format!("runtime build: {error}"))
}

struct Seen {
    turn_ended_ns: u64,
    refreshed: Vec<Value>,
}

async fn session(
    wire: &Arc<Wire>,
    kv: SimKv,
    clock: &Arc<Clock>,
    hold: Duration,
    idle: Duration,
    after: Duration,
) -> Result<Seen, String> {
    let runtime = runtime(wire, kv, hold, idle)?;
    let (agent, mut events) = runtime
        .spawn()
        .session_id(SESSION)
        .backend::<nanocode::Claude>()
        .model(nanocode::ClaudeModel::Haiku55)
        .build()
        .await
        .map_err(|error| format!("open: {error}"))?;
    agent
        .prompt(PromptRequest::new("hold, then finish").request_id("refresh-turn"))
        .await
        .map_err(|error| format!("turn: {error}"))?
        .result()
        .await
        .map_err(|error| format!("turn result: {error}"))?;
    let turn_ended_ns = clock.now_ns();
    nanocode_platform::sleep(after).await;
    let mut refreshed = Vec::new();
    while let Some(event) = events.try_recv() {
        if event.kind == AgentEventKind::ModelWarmupCompleted {
            refreshed.push(serde_json::from_str(event.payload.get()).unwrap_or(Value::Null));
        }
    }
    drop(agent);
    drop(runtime.shutdown().await);
    Ok(Seen {
        turn_ended_ns,
        refreshed,
    })
}

fn run<T>(seed: u64, clock: &Arc<Clock>, work: impl Future<Output = T>) -> (Ended, Option<T>) {
    let result = std::cell::RefCell::new(None);
    let mut executor = Executor::new(Arc::clone(clock), Rng::derive(seed, "cache_refresh"));
    let task: Task<'_> = Box::pin(async {
        result.replace(Some(work.await));
    });
    let ended = executor.run(vec![task], None);
    drop(executor);
    while !crate::host::spawned().is_empty() {}
    (ended, result.into_inner())
}

fn nanos(duration: Duration) -> u64 {
    u64::try_from(duration.as_nanos()).unwrap_or(u64::MAX)
}

fn agent(seed: u64, rng: &mut Rng) -> Result<(u64, u64), String> {
    let lifetime = CACHE_LIFETIME.as_secs();
    let hold = Duration::from_secs(rng.below(3 * lifetime));
    let idle = Duration::from_secs(rng.below(3 * lifetime));
    let after = idle + CACHE_LIFETIME * 2;
    let label = format!(
        "cache_refresh hold={}s idle_limit={}s",
        hold.as_secs(),
        idle.as_secs()
    );
    let clock = Clock::new();
    crate::host::enter(seed, &clock);
    let wire = Arc::new(Wire::default());
    wire.clock.set(Some(Arc::clone(&clock)));
    let mut profile = Profile::of(seed);
    profile.before_ppm = 0;
    profile.after_ppm = 0;
    profile.torn_ppm = 0;
    profile.read_ppm = 0;
    profile.durability = Durability::OnAck;
    let kv = SimKv::new(
        seed,
        profile,
        StoreMutation::None,
        false,
        Arc::clone(&clock),
    );
    let (ended, result) = run(seed, &clock, session(&wire, kv, &clock, hold, idle, after));
    let seen = match (ended, result) {
        (Ended::Finished, Some(Ok(seen))) => seen,
        (_, Some(Err(error))) => return Err(format!("{label}: {error}")),
        (ended, _) => return Err(format!("{label}: ended {ended:?} without a result")),
    };
    let sent = wire.refreshes.get();
    let mut wrong = Vec::new();
    let reported: Vec<u64> = seen
        .refreshed
        .iter()
        .filter(|payload| payload["source"].as_str() == Some(SOURCE))
        .map(|payload| {
            payload["usage"]["input_tokens_details"]["cached_tokens"]
                .as_u64()
                .unwrap_or(0)
        })
        .collect();
    let read: Vec<u64> = sent.iter().map(|(_, cached)| *cached).collect();
    if reported != read {
        wrong.push(format!(
            "{} refreshes reached the model (cached tokens {read:?}) but {} were reported (cached tokens {reported:?})",
            read.len(),
            reported.len()
        ));
    }
    if let Some(payload) = seen.refreshed.iter().find(|payload| {
        payload["usage"]["estimated_cost_nano_usd"]
            .as_u64()
            .is_none()
    }) {
        wrong.push(format!(
            "a refresh was reported without its cost: {payload}"
        ));
    }
    for (at, _) in sent.iter().filter(|(at, _)| *at >= seen.turn_ended_ns) {
        let idle_for = at - seen.turn_ended_ns;
        if idle_for >= nanos(idle) {
            wrong.push(format!(
                "a refresh was sent {}s after the turn ended, past the idle limit",
                idle_for / 1_000_000_000
            ));
        }
    }
    let idle_refreshes = sent
        .iter()
        .filter(|(at, _)| *at >= seen.turn_ended_ns)
        .count() as u64;
    match wrong.is_empty() {
        true => Ok((sent.len() as u64, idle_refreshes)),
        false => Err(format!("{label}: {}", wrong.join("; "))),
    }
}

fn policy(rng: &mut Rng) -> Result<u64, String> {
    let lifetime = CACHE_LIFETIME.as_secs();
    let mut digest = 0;
    for _ in 0..POLICY_CASES {
        let kept = KeptCache {
            lifetime: CACHE_LIFETIME,
            since_request: Duration::from_secs(rng.below(lifetime + 2)),
            reach: Duration::from_secs(rng.below(lifetime / 4)),
            refreshes: rng.below(4),
            allowed: rng.below(4),
        };
        let limit = Duration::from_secs(rng.below(3 * lifetime));
        let settled = match rng.below(3) {
            0 => Settled::Working,
            1 => Settled::ChildDone,
            _ => Settled::Idle {
                idle_for: Duration::from_secs(rng.below(3 * lifetime)),
            },
        };
        let wait = kept.refresh_wait(settled, limit);
        let open = kept.refreshes < kept.allowed && kept.since_request < kept.lifetime;
        let due = kept
            .lifetime
            .saturating_sub(kept.reach * 2)
            .saturating_sub(kept.since_request);
        let expected = match settled {
            Settled::ChildDone => None,
            Settled::Working => open.then_some(due),
            Settled::Idle { idle_for } => (open && idle_for + due < limit).then_some(due),
        };
        if wait != expected {
            return Err(format!(
                "cache_refresh policy: {kept:?} {settled:?} idle limit {}s gave {wait:?}, not {expected:?}",
                limit.as_secs()
            ));
        }
        digest = fnv(digest, format!("{wait:?}").as_bytes());
    }
    Ok(digest)
}

pub fn check(seed: u64, digest: u64) -> Result<(u64, u64, u64), String> {
    let mut rng = Rng::derive(seed, "cache_refresh");
    let (refreshes, idle) = agent(seed, &mut rng)?;
    let policy = policy(&mut rng)?;
    Ok((
        fnv(fnv(digest, &policy.to_le_bytes()), &refreshes.to_le_bytes()),
        refreshes,
        idle,
    ))
}
