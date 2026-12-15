use super::*;

#[inline(never)]
pub(super) fn exec(
    args: Box<SessionArgs>,
    clients: ModelClients,
) -> nanocode_sync::future::BoxFuture<'static, Result<ExitCode>> {
    Box::pin(async move {
        let name = crate::naming::chosen_title(&args)?;
        let piped = match clients.answering() {
            Some(_) => None,
            None => piped_prompt().await?,
        };
        let prompt = [
            args.prompt
                .clone()
                .filter(|prompt| !prompt.trim().is_empty()),
            piped.clone().filter(|piped| !piped.trim().is_empty()),
        ]
        .into_iter()
        .flatten()
        .reduce(|prompt, piped| format!("{prompt}\n{piped}"))
        .ok_or("exec requires a prompt, as an argument or on stdin")?;
        if let Some(count) = args.attempts {
            let piped = piped.filter(|piped| !piped.trim().is_empty());
            return attempts::run(&args, count, piped)
                .boxed()
                .await
                .map(|()| ExitCode::SUCCESS);
        }
        let prepared = prepare(
            &args,
            clients,
            &mut |message| {
                eprintln!("nanocode: {message}");
                Ok(())
            },
            true,
        )
        .boxed()
        .await?;
        let runtime = prepared.host.runtime.clone();
        let usage = prepared.host.config.usage.clone();
        let mut signals = Signals::listen()?;
        let result = nanocode_sync::select! {
            status = signals.recv() => Ok(status),
            result = run(args, prepared, name, prompt) => result.map(|()| ExitCode::SUCCESS),
        };
        let shutdown = runtime.shutdown().await;
        if let Some(usage) = &usage {
            usage.flush().await;
        }
        let status = result?;
        shutdown?;
        Ok(status)
    })
}

fn run(
    args: Box<SessionArgs>,
    prepared: Prepared,
    name: Option<String>,
    prompt: String,
) -> nanocode_sync::future::BoxFuture<'static, Result<()>> {
    Box::pin(async move {
        let mut runner_events = prepared.runner_events;
        nanocode_platform::spawn_task(async move {
            while let Some(event) = runner_events.recv().await {
                if let Some(failure) = runner_failure(&event) {
                    eprintln!("nanocode: {failure}");
                }
            }
        });
        let host = prepared.host;
        let (prompt, span) = match prompt
            .strip_prefix('/')
            .filter(|command| !command.starts_with('/'))
        {
            Some(command) => {
                let (name, arguments) = command
                    .split_once(char::is_whitespace)
                    .map_or((command.trim(), ""), |(name, rest)| (name, rest.trim()));
                let (home, workspace) = (prepared.home.clone(), host.config.workspace.clone());
                let (name, arguments) = (name.to_owned(), arguments.to_owned());
                let found = nanocode_platform::spawn_blocking({
                    let (name, arguments) = (name.clone(), arguments.clone());
                    move || {
                        crate::user_commands::find(&home, &workspace, &name).and_then(|command| {
                            command
                                .map(|command| command.invoke(&arguments, &workspace))
                                .transpose()
                        })
                    }
                })
                .await??;
                match found {
                    Some(invocation) => {
                        if invocation.subagent == Some(true)
                            || invocation.agent.is_some()
                            || invocation.model.is_some()
                        {
                            eprintln!(
                                "nanocode: exec runs /{name} in its own session; its model, agent and subagent settings apply in the TUI"
                            );
                        }
                        (invocation.prompt, Some((name, arguments)))
                    }
                    None => (prompt, None),
                }
            }
            None => (prompt, None),
        };
        let ledger = host.config.usage.clone();
        if let (Some(ledger), Some(mut updates)) =
            (ledger.clone(), host.runtime.take_subagent_updates())
        {
            nanocode_platform::spawn_task(async move {
                while let Some(update) = updates.recv().await {
                    ledger.update(&update);
                }
            });
        }
        let escalation = match (&args.escalate_model, args.escalate_after) {
            (Some(name), Some(after)) => Some((
                escalation_model(&host, name, prepared.route, &prepared.model).await?,
                after,
            )),
            _ => None,
        };
        let resume = match (&args.resume, args.continue_last) {
            (Some(wanted), _) if !wanted.is_empty() => {
                Some(resumed_session(&host, wanted).boxed().await?)
            }
            (_, true) => Some(latest_session(&host).boxed().await?),
            _ => None,
        };
        let (mut agent, events, pending) = match resume.clone() {
            Some(id) if host.config.gates.is_some() => {
                let (agent, events) = host
                    .reopen_gates(&id, &prepared.model, prepared.thinking, prepared.route)
                    .boxed()
                    .await?;
                app::apply_tier(&agent, &prepared.model, prepared.tier).await?;
                (agent, events, Vec::new())
            }
            Some(id) => {
                let ready = app::open_session(
                    &host,
                    &id,
                    args.thinking
                        .as_deref()
                        .map(host::parse_thinking)
                        .transpose()?,
                    args.tier.as_deref().map(host::parse_tier).transpose()?,
                )
                .boxed()
                .await?;
                let (asked, runs) = (
                    prepared.route.label(&prepared.model),
                    ready.route.label(&ready.model),
                );
                if args.model.is_some() && asked != runs {
                    drop(ready.agent.shutdown().await);
                    return Err(format!(
                        "session {id} runs {runs}, and a session keeps its model; resume it without --model {asked}, or start a new session"
                    )
                    .into());
                }
                (ready.agent, ready.events, ready.pending)
            }
            None => {
                let (agent, events) = host
                    .start(&prepared.model, prepared.thinking, prepared.route)
                    .boxed()
                    .await?;
                app::apply_tier(&agent, &prepared.model, prepared.tier).await?;
                (agent, events, Vec::new())
            }
        };
        if let Some(reason) = host.runtime.computer_use_unavailable() {
            eprintln!("nanocode: computer use unavailable, continuing without it: {reason}");
        }
        drop(events);
        if let Some(mut notices) = host.config.clients.notifying() {
            nanocode_platform::spawn_task(async move {
                while let Some(notice) = notices.next().await {
                    eprintln!("{notice}");
                }
            });
        }
        if let Some(answer) = host.config.clients.answering() {
            std::thread::spawn(move || {
                for line in std::io::stdin().lines().map_while(std::io::Result::ok) {
                    answer(&line);
                }
                answer("");
            });
        }
        let herdr = nanocode::herdr::Reporter::from_env(host.config.herdr);
        report(&herdr, nanocode::herdr::State::Working, &prompt);
        if let Some(ledger) = &ledger {
            ledger.command(agent.session_id(), span);
        }
        let outcome: Result<()> = async {
            if let Some(title) = name {
                agent
                    .set_title(nanocode::SessionTitle::Chosen(title))
                    .await?;
            }
            for pending in pending {
                eprintln!("nanocode: resuming interrupted turn {}", pending.id);
                let turn = agent
                    .prompt(nanocode::PromptRequest::new(pending.prompt).request_id(&pending.id))
                    .await?;
                if args.json {
                    stream_turn(
                        turn,
                        std::io::stdout(),
                        false,
                        None,
                        true,
                        ledger.as_deref().map(|ledger| (ledger, agent.session_id())),
                    )
                    .await?;
                } else {
                    stream_turn(
                        turn,
                        std::io::stderr(),
                        std::io::stderr().is_terminal(),
                        None,
                        false,
                        ledger.as_deref().map(|ledger| (ledger, agent.session_id())),
                    )
                    .await?;
                }
            }
            let terminal = std::io::stdout().is_terminal();
            let stalled = stream_turn(
                agent
                    .prompt(nanocode::PromptRequest::new(prompt.as_str()))
                    .await?,
                std::io::stdout(),
                terminal,
                escalation.as_ref().map(|(_, after)| *after),
                args.json,
                ledger.as_deref().map(|ledger| (ledger, agent.session_id())),
            )
            .await?;
            if let (true, Some((model, after))) = (stalled, &escalation) {
                let (next, _) = host
                    .runtime
                    .switch(&agent, model.clone(), Some(prepared.thinking))
                    .await?;
                app::apply_tier(&next, model, prepared.tier).await?;
                drop(agent.flush().await);
                drop(agent.shutdown().await);
                agent = next;
                eprintln!(
                    "nanocode: {after} tool calls in a row wrote no file; continuing on {}",
                    prepared.route.label(model)
                );
                stream_turn(
                    agent
                        .prompt(nanocode::PromptRequest::new(ESCALATION_PROMPT))
                        .await?,
                    std::io::stdout(),
                    terminal,
                    None,
                    args.json,
                    ledger.as_deref().map(|ledger| (ledger, agent.session_id())),
                )
                .await?;
            }
            Ok(())
        }
        .await;
        match &outcome {
            Ok(()) => report(
                &herdr,
                nanocode::herdr::State::Done,
                &format!("session {}", agent.session_id()),
            ),
            Err(error) => report(&herdr, nanocode::herdr::State::Error, &error.to_string()),
        }
        let mut stderr = std::io::stderr();
        if let Some(status) = host.config.clients.describe() {
            drop(writeln!(stderr, "{status}"));
        }
        if let Some(panel) = host.config.clients.render_panel() {
            drop(writeln!(stderr, "{}", panel.title));
            for row in panel.aligned() {
                drop(writeln!(stderr, "  {}", row.join("  ").trim_end()));
            }
        }
        let flushed = agent.flush().await;
        let unanswered = outcome.is_err()
            && resume.is_none()
            && unanswered(&host, agent.session_id()).boxed().await;
        if unanswered {
            drop(writeln!(
                stderr,
                "session {} has only the prompt: the turn failed before any reply",
                agent.session_id()
            ));
        } else {
            drop(writeln!(stderr, "session {}", agent.session_id()));
        }
        outcome?;
        flushed?;
        Ok(())
    })
}

fn report(herdr: &nanocode::herdr::Reporter, state: nanocode::herdr::State, message: &str) {
    let Some(sequence) = herdr.changed(state, message) else {
        return;
    };
    let written = match (
        std::io::stdout().is_terminal(),
        std::io::stderr().is_terminal(),
    ) {
        (true, _) => std::io::stdout()
            .write_all(sequence.as_bytes())
            .and_then(|()| std::io::stdout().flush()),
        (false, true) => std::io::stderr().write_all(sequence.as_bytes()),
        (false, false) => Ok(()),
    };
    if let Err(error) = written {
        nanocode_trace::debug!(%error, "the Herdr status was not written");
    }
}

struct Signals {
    #[cfg(unix)]
    terminate: nanocode_executor::signal::unix::Signal,
    #[cfg(unix)]
    interrupt: nanocode_executor::signal::unix::Signal,
    #[cfg(unix)]
    hangup: nanocode_executor::signal::unix::Signal,
}

impl Signals {
    fn listen() -> std::io::Result<Self> {
        #[cfg(unix)]
        use nanocode_executor::signal::unix::{SignalKind, signal};

        Ok(Self {
            #[cfg(unix)]
            terminate: signal(SignalKind::terminate())?,
            #[cfg(unix)]
            interrupt: signal(SignalKind::interrupt())?,
            #[cfg(unix)]
            hangup: signal(SignalKind::hangup())?,
        })
    }

    async fn recv(&mut self) -> ExitCode {
        #[cfg(unix)]
        {
            use nanocode_sys::libc::{SIGHUP, SIGINT, SIGTERM};

            nanocode_sync::select! {
                _ = self.terminate.recv() => ExitCode::from(128 + SIGTERM as u8),
                _ = self.interrupt.recv() => ExitCode::from(128 + SIGINT as u8),
                _ = self.hangup.recv() => ExitCode::from(128 + SIGHUP as u8),
            }
        }
        #[cfg(not(unix))]
        std::future::pending().await
    }
}
