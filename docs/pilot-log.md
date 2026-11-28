# Pilot: a nanocode Herdr space in place of an OpenCode one

One Herdr tab ran the interactive `nanocode` CLI for 12½ hours in a team's workspace, beside that workspace's OpenCode tabs. It used Opus 5.5 with high thinking on Bedrock, and a home that `scripts/from-opencode.py` made from the team's OpenCode setup. This page records what the pilot showed. Figures from the team's own work are left out, and comparisons with it are given as ratios. Delete this page when a longer pilot replaces it.

## Setup

- **Home:** `from-opencode.py --global` and `--project`, with `--link` and `--claude-hooks` set to the workflow's Claude Code settings snippet. That gave the user commands, the linked skills, two pre-tool hooks and one post-tool hook.
- **Environment:** the variables OpenCode sets for the workflow's commands, exported before the start.
- **Added by hand:**
  - a read-only guard: a pre-tool hook that refuses edits in the workspace, and Bash commands there that can change state (writes, git writes, the workflow's state-changing subcommands, `hc send`);
  - a command that runs the workspace's check script and reports what drifted.
- **Start:** `hc run --keep --label herdr.space=<id> --label herdr.tab=<id> -- nanocode --home <home> -m claude-opus-5-5 -t high`. Herdr showed the tab in the space as an agent with app `nanocode`. Only the app can name a tab (`tab.rename`), so it kept its number.

## What worked

- **At start:**
  - `/mcp` showed every server ready, both the built-in ones and those from config.
  - `/commands` listed every translated command, and `/skills` listed the skills.
- **A read-only survey task:** the model read the workspace's documents and its check script, and wrote a summary and a gap list to a file outside the workspace. It took 88 s, 17 tool calls and 9 model calls, and changed nothing in the workspace.
- **The check command:** run in a second, short-lived nanocode terminal so the pilot tab stayed untouched. It took 26 s and 8 tool calls. The model:
  - ran the script;
  - reported each drifted line with its stated and live values;
  - answered the three checks the script leaves to a person from the script's output.
  It changed nothing.
- **The guard:** asked to write a file in the workspace, the model was refused by the hook, the refusal reached it, and no file was written.
- **Usage records:** every model call reached Forge usage records, with harness `nanocode`, the session and the model. The check command's calls carried its name.
- **What the model knows about its setup:** in the survey, the model said nanocode had no commands or hooks set up, though the home had both. nanocode now tells the model its home, config files, hooks, servers, commands and skills (`64568c75f`). This was checked with `nanocode exec`. The pilot tab still runs the earlier build.

## Herdr states seen

- **Seen:** idle at start, working during the task, then done, which stayed until the next prompt.
- **Not seen:** no blocked state. The task asked nothing, no hook asked, and no login was needed. `blocked:permission` and `blocked:auth` were checked while the features were built, not in the pilot.

## Hook notices

- **Notices:** none in the transcript. The workflow's hooks ran on each edit and Bash call and passed without output. The guard refused only in the deliberate test.
- **Warnings:** no `WARN` or `ERROR` events in the otel traces of any of the four nanocode processes that ran with the pilot's home.

## Crashes and stalls

- **Crashes and stalls:** none.
- **After 12½ hours:** the process held 47 MB resident and had used 4 s of CPU in total.
- **Background work:** the only background model calls were cache refreshes, described under the next heading.

## Usage against OpenCode

Compared with OpenCode's root sessions on the same model, in the same workspace and over the same days:

- **First request:** about 1.6 times OpenCode's. nanocode's was 17.6K tokens; the median for OpenCode root sessions on Opus across all workspaces is 10.7K. nanocode sends Claude Code's system prompt and tool definitions, Code Mode's tools and the skill listing, and OpenCode's prompt is shorter.
- **Cost per root model call:** between the costs of the two OpenCode root sessions in the workspace. The work differs, one short task against long sessions, so this shows only that the two are of the same order.
- **Calls not in usage records:**
  - After the task, the Claude harness kept the Opus prompt cache warm. It sent 25 refreshes of the 53K-token cached prefix, about one every five minutes for two hours, until the model's refresh allowance ran out.
  - These calls did not reach Forge usage records then. On this session they add about 55% to the recorded cost.
  - OpenCode makes no such calls.

## Verdict

- **Interactive, read-mostly work in a Herdr space:** nanocode can replace OpenCode today. That covers asking, reading, running checks, and edits that hooks guard. The setup comes across with one script, the hooks and the guard hold, Herdr sees the states, and usage is recorded.
- **A space that runs the workflow's ship pipeline:** not yet. The pipeline's commands hand work to configured agents, and nanocode has none (gaps 1 and 2).
- **How strong the evidence is:** weak. In 12½ hours the tab got one task. It has not yet seen an hour of real operator use, a long context, compaction, or subagents working in parallel under load.

## Remaining gaps, ranked

1. **Configured agents:** an OpenCode agent has its own prompt, model and tools, like the workflow's planner, implementer, verifier and reviewer. nanocode has no such agents: a command's `agent` is only a subagent role. The ship command delegates to these agents, so it cannot run as written.
2. **A command's `model`:** nanocode runs a command that sets another model in a subagent. OpenCode runs it in the thread on that model. A translated ship command therefore runs as a subagent. `from-opencode.py` also still warns that nanocode ignores `model`, which has not been true since `407a46ee4`.
3. **Cache refreshes:** fixed since the pilot. Each refresh is now a usage record with `kind: "cache_refresh"`, and refreshing stops once a session has been idle for 10 minutes (`cache_refresh_idle`). The pilot's figures predate this.
4. **No permission rules:** keeping a session read-only needs a hook script that you write yourself. OpenCode has rules for this.
5. **Changes need a restart:** config is read only at start, and so is a new build. The pilot tab still runs the build from before the setup note.
6. **Larger first request:** about 1.6 times OpenCode's on each new session.
7. **The rest of "Not there yet":** the other gaps listed in [interactive.md](interactive.md#not-there-yet-against-opencode), such as MCP OAuth, commands missing from the `/` menu, no language servers or formatters, and no shared server.

**Next:** restart the tab on the current build and give it an operator's real queue for an hour, then run the checklist in [interactive.md](interactive.md#pilot-one-herdr-space-on-nanocode-for-an-hour) again.
