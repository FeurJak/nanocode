use super::{
    CACHE_LIFETIME, HOUR_CACHE_LIFETIME, MessagesRequest, Result, State, WireScratch, add_usage,
    event, images, provider_error, spawn_task,
};
use crate::{FrozenWireProfile, KeptCache, Settled};
use nanocode_agent_core::{
    ClaudeModel, Origin,
    events::{AgentEventKind, WeakAgentEventPublisher},
};
use nanocode_platform::{Instant, sleep};
use nanocode_sync::Notify;
use nanocode_trace::Instrument as _;
use serde_json::json;
use std::{
    sync::{Arc, Weak, atomic::Ordering},
    time::Duration,
};

const REFRESH_SOURCE: &str = "cache_refresh";
const MAX_HEADLESS_BUSY_REFRESHES: u64 = 3;

pub(super) struct KeptRequest {
    pub(super) at: Instant,
    pub(super) events: WeakAgentEventPublisher,
    pub(super) request: Arc<MessagesRequest>,
    pub(super) sent: Arc<WireScratch>,
    pub(super) wire_profile: Option<FrozenWireProfile>,
    pub(super) origin: Option<Arc<str>>,
    pub(super) reach: Duration,
}

impl State {
    pub(super) fn spent_aside(&self) -> Option<crate::Usage> {
        let refreshed = self.refreshed.update(Option::take);
        let side = super::SPENT_ASIDE.update(|spent| spent.remove(self.session_id.as_str()));
        match (refreshed, side) {
            (Some(mut total), Some(side)) => {
                add_usage(&mut total, &side);
                Some(total)
            }
            (refreshed, side) => refreshed.or(side),
        }
    }

    pub(super) fn keep(&self, kept: KeptRequest) {
        if self.refresh_due(&kept).is_none() {
            self.kept.set(None);
            return;
        }
        self.kept.set(Some(Arc::new(kept)));
        self.refreshes.store(0, Ordering::SeqCst);
        self.kept_changed.notify_waiters();
        self.keep_watching();
    }

    fn kept_wait(&self) -> Option<Duration> {
        let kept = Option::clone(&self.kept.get())?;
        let wait = self.refresh_due(&kept);
        if wait.is_none() {
            self.kept.update(|current| {
                if current
                    .as_ref()
                    .is_some_and(|current| Arc::ptr_eq(current, &kept))
                {
                    *current = None;
                }
            });
        }
        wait
    }

    fn keep_watching(&self) {
        if self.keeping.swap(true, Ordering::SeqCst) {
            return;
        }
        match self.this.get() {
            Some(state) => spawn_task(Box::pin(keep_cache(
                Weak::clone(state),
                Arc::clone(&self.kept_changed),
            ))),
            None => self.keeping.store(false, Ordering::SeqCst),
        }
    }

    pub(super) fn refresh_due(&self, kept: &KeptRequest) -> Option<Duration> {
        let one_hour = kept.request.cache_control.as_ref()?.ttl == Some(crate::CacheTtl::OneHour);
        let continues = (!self.headless
            || crate::sim::mutated(crate::sim::Mutation::HeadlessKeepaliveContinues))
            && (self.lineage.depth == 0
                || matches!(self.lineage.origin, Origin::Fork | Origin::SideConversation));
        let mut allowed = kept
            .request
            .model
            .parse::<ClaudeModel>()
            .ok()?
            .cache_refreshes(one_hour, kept.request.speed == Some(crate::Speed::Fast))?;
        if !continues {
            allowed = allowed.min(MAX_HEADLESS_BUSY_REFRESHES);
        }
        KeptCache {
            lifetime: if one_hour {
                HOUR_CACHE_LIFETIME
            } else {
                CACHE_LIFETIME
            },
            since_request: nanocode_platform::elapsed(self.requested.read(|requested| *requested)?),
            reach: kept.reach,
            refreshes: self.refreshes.load(Ordering::SeqCst),
            allowed,
        }
        .refresh_wait(self.settled(kept, continues), self.refresh_idle)
    }

    fn settled(&self, kept: &KeptRequest, continues: bool) -> Settled {
        if self.conversation.busy() {
            return Settled::Working;
        }
        if !continues {
            return Settled::ChildDone;
        }
        let since_kept = nanocode_platform::elapsed(kept.at);
        Settled::Idle {
            idle_for: self.settled_at.read(|at| *at).map_or(since_kept, |at| {
                nanocode_platform::elapsed(at).min(since_kept)
            }),
        }
    }

    fn report_refresh(
        &self,
        kept: &KeptRequest,
        kind: AgentEventKind,
        payload: &serde_json::Value,
    ) {
        if crate::sim::mutated(crate::sim::Mutation::RefreshUnreported) {
            return;
        }
        match kept
            .events
            .upgrade()
            .filter(|events| !events.turn_is_terminal())
        {
            Some(events) => Self::publish(&events, kind, payload),
            None => Self::publish(&self.session_events, kind, payload),
        }
    }

    async fn refresh_kept(&self) {
        let Some(kept) = Option::clone(&self.kept.get()) else {
            return;
        };
        if self.refresh_due(&kept).is_none_or(|wait| !wait.is_zero()) {
            return;
        }
        let started = nanocode_platform::now();
        let span = nanocode_trace::info_span!(
            "claude.cache.refresh",
            session.id = self.session_id.as_str(),
            model = kept.request.model.as_str(),
            cached_input_tokens = nanocode_trace::field::Empty,
            cache_write_input_tokens = nanocode_trace::field::Empty,
            input_tokens = nanocode_trace::field::Empty,
        );
        let refreshed = self.refresh(&kept).instrument(span.clone()).await;
        let duration_ns =
            u64::try_from(nanocode_platform::elapsed(started).as_nanos()).unwrap_or(u64::MAX);
        match refreshed {
            Ok(mut usage) => {
                usage.estimated_cost = self.estimate_cost(Some(&kept.request), &usage);
                let input_tokens = usage
                    .input_tokens
                    .saturating_add(usage.cache_read_input_tokens)
                    .saturating_add(usage.cache_creation_input_tokens);
                self.report_refresh(
                    &kept,
                    AgentEventKind::ModelWarmupCompleted,
                    &json!({
                        "source": REFRESH_SOURCE,
                        "model": kept.request.model,
                        "refresh": self.refreshes.load(Ordering::SeqCst).saturating_add(1),
                        "duration_ns": duration_ns,
                        "usage": event::ModelCallUsage {
                            input_tokens,
                            input_tokens_details: event::InputTokensDetails {
                                cached_tokens: usage.cache_read_input_tokens,
                                cache_write_tokens: usage.cache_creation_input_tokens,
                            },
                            output_tokens: usage.output_tokens,
                            output_tokens_details: None,
                            total_tokens: input_tokens.saturating_add(usage.output_tokens),
                            estimated_cost_nano_usd: usage
                                .estimated_cost
                                .as_ref()
                                .map(|cost| cost.amount().nano_usd()),
                        },
                    }),
                );
                self.refreshed.update(|spent| match spent {
                    Some(spent) => add_usage(spent, &usage),
                    None => *spent = Some(usage.clone()),
                });
                span.record("cached_input_tokens", usage.cache_read_input_tokens);
                span.record(
                    "cache_write_input_tokens",
                    usage.cache_creation_input_tokens,
                );
                span.record("input_tokens", usage.input_tokens);
                if usage.cache_read_input_tokens == 0 || usage.cache_creation_input_tokens > 0 {
                    nanocode_trace::warn!(
                        session_id = %self.session_id,
                        read = usage.cache_read_input_tokens,
                        written = usage.cache_creation_input_tokens,
                        "a prompt cache refresh arrived after the cache lapsed; refreshing stops until the next request"
                    );
                    self.refreshes.store(u64::MAX, Ordering::SeqCst);
                    return;
                }
                self.requested.update(|requested| {
                    if requested.is_none_or(|at| at < started) {
                        *requested = Some(started);
                    }
                });
                self.requested_at
                    .store(nanocode_platform::unix_millis() / 1000, Ordering::SeqCst);
                self.refreshes.fetch_add(1, Ordering::SeqCst);
            }
            Err(error) => {
                self.report_refresh(
                    &kept,
                    AgentEventKind::ModelWarmupFailed,
                    &json!({
                        "source": REFRESH_SOURCE,
                        "model": kept.request.model,
                        "duration_ns": duration_ns,
                        "error": error.to_string(),
                    }),
                );
                nanocode_trace::warn!(
                    session_id = %self.session_id,
                    %error,
                    "a prompt cache refresh failed; refreshing stops until the next request"
                );
                self.refreshes.store(u64::MAX, Ordering::SeqCst);
            }
        }
    }

    async fn refresh(&self, kept: &KeptRequest) -> Result<crate::Usage> {
        let client = self.client.restore_wire_profile(kept.wire_profile.as_ref());
        let mut request = MessagesRequest::clone(&kept.request);
        request.max_tokens = 0;
        let inlined = images::inline_images(&self.images, &kept.sent).await?;
        let wire = client
            .prepare_cached_wire(
                &request,
                inlined.as_deref().unwrap_or(&kept.sent),
                false,
                Some(&self.wire_cache),
            )
            .map_err(provider_error)?;
        let origin = nanocode_http::layer::origin::Origin {
            context: kept.origin.clone(),
            session: Some(Arc::from(self.session_id.as_str())),
        };
        origin
            .scope(client.create_prepared(&wire))
            .await
            .map(|response| response.usage)
            .map_err(provider_error)
    }
}

async fn keep_cache(state: Weak<State>, changed: Arc<Notify>) {
    let _counted = crate::sim::KeepTask::started();
    loop {
        let notified = changed.notified();
        let mut notified = std::pin::pin!(notified);
        notified.as_mut().enable();
        let wait = match state.upgrade() {
            Some(state) if !state.life.stopped() => match state.kept_wait() {
                Some(wait) => wait,
                None => {
                    state.keeping.store(false, Ordering::SeqCst);
                    if state.kept_wait().is_some() && !state.keeping.swap(true, Ordering::SeqCst) {
                        continue;
                    }
                    return;
                }
            },
            _ => return,
        };
        nanocode_sync::select! {
            () = &mut notified => continue,
            () = sleep(wait) => {}
        }
        let Some(state) = state.upgrade() else {
            return;
        };
        if state.life.stopped() {
            return;
        }
        state.refresh_kept().await;
    }
}

impl Drop for State {
    /// Wakes a keep task waiting for the cache to come due, so it finds the agent gone and ends.
    /// Otherwise a dropped agent's task sleeps out the cache lifetime (up to an hour), holding
    /// its future, its wait on kept_changed and the agent's allocation through its weak handle.
    fn drop(&mut self) {
        self.kept_changed.notify_waiters();
    }
}
