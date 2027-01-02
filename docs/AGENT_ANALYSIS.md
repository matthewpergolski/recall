# Agent Analysis

Recall can pass the clean `transcript.md` to a headless CLI agent and write one complete meeting record.

This is optional. Recording and local transcription still work without an agent.

What is sent to the agent: the transcript, and the text of the notes and markers you made during the session, each with its time. A picture pasted into a note is sent as its file name only; the picture itself is not sent. Nothing else in the session folder is sent. With no agent selected and auto-analyze off, nothing is sent at all.

Post-call chat (`C` in the TUI, or `recall chat`) opens the same selected agent interactively in the session folder. Meeting text may leave this machine when that agent's backend is remote, the same trust boundary as analysis.

## Supported Agents

Built-in profiles:

| Agent | Command Recall Runs | Expected Output |
| --- | --- | --- |
| Grok | `grok <tools off> -p <prompt> --output-format json` | JSON |
| Cline | `cline --json --auto-approve false <prompt>` | NDJSON |
| Codex | `codex exec <tools off> --json <prompt>` | JSON |
| Claude | `claude --bare <tools off> -p <prompt> --output-format json` | JSON |
| OpenCode | `opencode run --format json --pure --title Recall analysis <prompt>` | NDJSON events |
| Pi | `pi --mode json --no-session --no-tools <prompt>` | NDJSON events |

`<tools off>` stands for the settings in [Tools During Analysis](#tools-during-analysis). A configured `arg` list is inserted into the command above. See [Launch flags, wrapper, and environment](#launch-flags-wrapper-and-environment).

## Tools During Analysis

The prompt already holds the transcript, so analysis needs no tools. Someone on a call could say words that steer an agent. `recall analyze`, including auto-analysis from the TUI, therefore starts every agent so that it cannot run a command, read another file, or change a file:

| Agent | What Recall sets | Effect |
| --- | --- | --- |
| Grok | `--deny "*"`, and `--tools` and `--disallowed-tools` lists that leave nothing | No tool is offered, and every call is refused. |
| Cline | `--auto-approve false` | The model still sees Cline's tools, and each call is refused. |
| Codex | `--disable` for the shell, image, app, plugin, browser, and subagent tools; web search off; each MCP server off; a read-only sandbox that never asks | No tool can run a command or read a file. The patch tool stays, and the sandbox refuses its writes. |
| Claude | `--bare`, `--tools ""`, `--disallowedTools "*"`, `--strict-mcp-config` | No tool is offered, and a file named after an `@` is not added. |
| OpenCode | `OPENCODE_CONFIG_CONTENT`, for the run only | Every tool is denied. |
| Pi | `--no-tools` | No tool is offered. |

Permissions that you saved for these agents do not turn the tools back on. The model that you chose stays.

If an agent does not know one of these flags, it stops with an error and Recall does not try again without it. Update the agent then. Pi has to be 0.68.0 or newer. Recall asks it with `pi --version`, and stops before the transcript is sent when it is older or does not answer. Tried with Grok 1.0.122, Codex 0.180.0, Claude Code 2.1.358, OpenCode 1.19.6, Cline 3.0.77, and Pi 0.74.2 and 1.12.0.

What stays possible:

- Codex can still call a few tools of its own that touch no file of yours, such as a clock or a wait. A patch that it may not write can still tell the model whether a file holds text that the model guessed.
- Hooks that you saved for an agent still run, and can be given the prompt. A call cannot choose which hooks run.
- Settings managed by your organization can override all of this.

Your own `arg` lines can turn tools back on:

- Grok and Claude: none that we found.
- Codex: `--sandbox` with a mode that can write, and `--dangerously-bypass-approvals-and-sandbox`, let it change files. `--remote` and `--cloud` use a server that does not get Recall's settings. With `--ignore-user-config`, an MCP server that you add with `-c` stays on. With `--trust`, in a folder that Codex does not know yet, the MCP servers of that folder stay on for that run.
- Cline: `--yolo` (`-y`) or `--zen` (`-z`). Your `--auto-approve true` does not, because Recall's `false` comes after it.
- Pi: `--tools` (`-t`) turns on the tools it names.
- OpenCode: `--command` runs any ``!`...` `` shell line in the text it is given, whatever the rules say, so a transcript or note that holds one runs it. `--attach` uses a server that does not get Recall's setting, so that server's own rules apply. `--dir` points OpenCode at another folder, where Recall does not look for agents, so an allow rule on one of those agents applies.

An `arg` line that is only `--` stops the launch. Your `command` and `env` lines can change what runs: a wrapper has to pass Recall's arguments on unchanged.

**Codex.** Recall first asks for your MCP servers with `codex mcp list --json`, with your `-c` and `--profile` lines. It asks inside the folder that your last `--cd` (`-C`) line names, and stops with an error when that folder does not exist. A relative folder is read from the folder you started Recall in. A `command` wrapper has to pass that through and print nothing of its own. Codex adds the file of a saved skill when the text holds `$` and its name. Recall therefore puts an invisible character after each `$` in the prompt, and takes it out of the answer before it writes the notes.

**OpenCode.** It runs the agent it would have run anyway, so the model and the prompt that you saved on it still apply. Recall first reads your settings with `opencode debug config --pure`, then denies every tool on each agent in them, so your saved allow rules lose. A `command` wrapper has to pass that through and print nothing of its own. If `OPENCODE_CONFIG_CONTENT` is already set, by an `env.` line or by your shell, Recall keeps its other settings and replaces the `permission` entries. A value that is not a plain JSON object stops the launch with an error. OpenCode 2 does not accept `--pure`, so analysis with it stops with an error.

If one of those two questions fails, takes longer than 60 seconds, prints more than 16 MB, or prints anything besides the answer, analysis stops and the transcript is not sent. The error does not repeat what was printed.

**Long meetings.** The agent gets the whole transcript or nothing. Recall starts Grok with `--verbatim`, because Grok otherwise cuts the middle out of a prompt above about 100,000 characters. macOS lets a program start with about 1 MB of text, roughly 8,000 transcript lines. Above that, analysis stops with an error, nothing is sent, and `meeting.md` stays as it was.

Check what is available on your machine:

```sh
recall agents list
recall agents doctor
```

OpenCode and Pi are optional extra CLIs. Pi is not required unless you want `--agent pi`.

Install Pi:

```sh
npm install -g --ignore-scripts @earendil-works/pi-coding-agent
```

OpenCode is whatever `opencode` binary is already on your `PATH`. Authenticate it the same way you would for interactive use (`opencode auth login`). The prompt already contains the transcript. Recall does not pass `--file`: OpenCode 1.x reads that option as a list of paths and would take the prompt as a second path.

## Manual Analysis

Run analysis for the newest session:

```sh
recall analyze latest --agent grok
recall analyze latest --agent cline
recall analyze latest --agent claude --preset work
recall analyze latest --agent opencode
recall analyze latest --agent pi
```

Run analysis for a specific session:

```sh
recall analyze /path/to/session --agent codex
```

Preview the prompt without running the agent:

```sh
recall analyze latest --agent grok --dry-run
```

## TUI Auto-Analysis

Start Recall with an agent. TUI auto-analysis is on by default when an agent is selected:

```sh
recall --agent grok
```

Flow:

1. Start recording.
2. Press Enter to end.
3. Recall finalizes audio.
4. Recall transcribes locally.
5. Recall runs the selected agent.
6. Recall checks each time the agent cited against the lines of `transcript.md`.
7. Recall writes `meeting.md` with the TL;DR, summary, decisions, insights, actions, questions, follow-ups, notes, and markers.
8. The panels at the bottom of the screen show the result: the title, a count of decisions, actions, and insights, and the TL;DR on the left, and the first action items on the right with a pointer to `meeting.md` for the full list. Both read the same parsed result that `meeting.md` is written from. Recall also saves that result in `.recall/analysis/overview.json` with its take number. When you resume the session, the panels show it again if no newer take has ended. Recording a new take clears them until its analysis finishes.

If another recording starts before analysis finishes, the previous session keeps processing in the background. Agent results are written back to that session folder and do not retarget the active recording.

If you continue the same TUI session after ending a take, analysis is a do-over on the latest full `transcript.md`. It replaces `meeting.md` and does not merge two meeting documents. Notes and markers stay. After the first continue, the session folder name stays sticky so a later generated title does not rename the folder mid-meeting.

Disable auto-analysis for a run:

```sh
recall --agent grok --no-auto-analyze
```

Choose a prompt preset:

```sh
recall --agent claude --preset work
```

## Alias Setup

Personal convenience alias:

```sh
alias recall='command recall --consent provided --agent grok --auto-analyze'
```

This is supported. Recall parses leading TUI defaults before subcommands, so commands like these still work:

```sh
recall list
recall transcribe latest
recall analyze latest --dry-run
```

If you add the alias to `~/.zshrc`, reload your shell:

```sh
source ~/.zshrc
```

## Config Setup

Create:

```text
~/.config/recall/config.toml
```

Example:

```toml
consent_default = "provided"
storage_dir = "~/Documents/Recall/sessions"
timezone = "America/Chicago"
keep_audio = true

[analysis]
default_agent = "grok"
auto_analyze = true
preset = "general"

[transcription]
engine = "apple"      # default on Apple Silicon macOS 26+
ffmpeg_bin = "~/Documents/Recall/tools/ffmpeg/bin/ffmpeg"
whisper_bin = "~/Documents/Recall/tools/whisper/bin/whisper-cli"
model_path = "~/Documents/Recall/models/ggml-base.en.bin"
chunk_seconds = 600
```

With this config, plain `recall` starts with consent noted, writes sessions to the configured directory, uses explicit local transcription tools, and auto-analysis is enabled.

## Launch flags, wrapper, and environment

`default_agent` stays a bare built-in name. Flags, a wrapper, and environment variables for one built-in go under `[analysis.<id>]`. The id is `grok`, `cline`, `codex`, `claude`, `opencode`, or `pi`.

```toml
[analysis]
default_agent = "claude"

[analysis.claude]
command = "claude-bedrock"
arg = "--model"
arg = "us.anthropic.claude-sonnet-4-5"
env.CLAUDE_CODE_USE_BEDROCK = "1"
env.AWS_REGION = "$AWS_REGION"
env.AWS_BEARER_TOKEN_BEDROCK = "${AWS_BEARER_TOKEN_BEDROCK}"
```

`command` is optional. When it is set, Recall runs that program instead of the built-in name and still uses that agent's arguments and JSON parser. The value is one path or one name on `PATH`. It is not split on spaces. One `command` line covers analysis and chat. The last line wins.

Each `arg` line is one argument, in file order. Recall inserts those tokens after a leading `exec` or `run`, and before the rest of its own arguments otherwise. Analysis keeps its JSON flags and the [tools-off settings](#tools-during-analysis). Chat uses the same tokens. A token equal to `{prompt}` is not replaced. Put a secret in an `env.` line, not in `arg`.

`env.NAME` sets that variable on the child for analysis and for chat. `$$` is a literal `$`. `$NAME` and `${NAME}` expand from Recall's environment when the agent starts. An unset name fails the launch before the process starts. The error names the variable and does not print its value. A name set to an empty string is passed as empty. Recall does not clear the rest of the environment. `recall analyze --dry-run` does not expand these lines.

`#` starts a comment outside quotes, so quote a value that contains `#`. One `arg` line per token. An array or an inline table is refused.

A section named for anything other than the six built-ins is ignored. Recall prints one warning and does not register that name.

`recall agents doctor` and the chat missing-program check look up `command` when it is set, and the built-in name when it is not. A command that contains `/` is a filesystem path. The doctor line still shows the built-in id.

With no `[analysis.grok]` section, `default_agent = "grok"` launches the same commands as before.

CLI flags override config:

```sh
recall --agent cline --auto-analyze
recall --agent grok --no-auto-analyze
```

## Output Files

Analysis writes:

```text
meeting.md
.recall/analysis/
  prompt.md
  agent-raw-output.json or agent-raw-output.jsonl
  agent-result.json
  overview.json
```

Each decision, insight, action item, and question in `meeting.md` says where it came from:

- `(00:34, call)`: the cited time falls on that line of the transcript. If the agent also quoted words, they are in that line or the lines beside it. The time and speaker shown are the line's own.
- `(00:34, call; quote not found there)`: the time falls on a line, but the words the agent quoted are not there, and no single other line holds them.
- `(not found in transcript)`: the agent cited a time that no line holds, and its quote did not pick out exactly one line.
- `(note 12:10)`: no transcript line holds the quoted words, and a note of yours does. The time is the note's.
- `(no source given)`: the agent cited no time.

A quote found in exactly one other line moves the citation to that line. A follow-up may have no source; one that cites a time is checked the same way. The line under the title counts the result, for example "7 of 9 items cite a line of the transcript. 1 quote was not found where cited."

The mark says where to look. It does not say the item is right. Recall checks that a time is on a line and that quoted words were said; it cannot tell whether the agent read the line correctly. An open question carries no quote, so only its time is checked. Recall never drops an item and never invents a time. A transcript with no timed lines is not checked, and the notes say so.

What the agent is told about your notes:

- They are extra material beside the transcript. It uses a note when it helps, for example to get a name, an owner, or a date right, or to add a fact nobody said aloud, and ignores one that adds nothing.
- For a name, a spelling, an owner, or a date, a note wins over the transcript, because speech recognition mishears names. A disagreement about what was decided goes under open questions.
- The summary does not mention the notes or repeat them. They still appear under "Notes and Markers" in `meeting.md`, as before.
- A marker has no words; it flags a moment, and the lines near it may matter.
- A session with no notes and no markers gets the same prompt as before.

What the agent is told about doubtful lines:

- The list of mic lines left out for having no speech under them stays in `transcript.md` for a person to read. Recall cuts it from the copy the agent is sent, so a made-up line cannot become a decision or an action item.
- The prompt warns that the conversation itself can still hold lines nobody said, with examples: a short stray mic line during silence or while a call connects, a long rambling mic line that fits nothing around it, and a mic line that repeats the call line beside it with odd words. The agent is told not to base an item on such a line alone, and to use the call line when the mic echoes it.

`meeting.md` is the primary human-facing result. `transcript.md` is the clean source of truth and remains separate so long meetings do not make the meeting record unwieldy. Agents are instructed not to use `.recall/transcription/` unless explicitly asked.

## JSON Contract

Recall asks agents to return one JSON object:

```json
{
  "title": "Concise meeting title, no date.",
  "summary": "Concise meeting summary.",
  "tldr": "Two or three sentences, or at most three short bullets: the outcome and what is needed next.",
  "decisions": [],
  "insights": [],
  "action_items": [],
  "questions": [],
  "followups": []
}
```

`tldr` is shown above the summary and does not repeat it. Each `insights` entry is one claim: a pattern, a risk, or a disagreement the transcript supports. It has `insight`, `evidence`, and `timestamp`, and follows the same evidence bar as a decision: the evidence is copied from one transcript line, and an insight that only a note supports uses the note's time and words. Do not invent an assumption that nobody said and that no line or note can cite. The agent returns an empty array when nothing genuine stands out. `tldr` and `insights` may be left out; a result saved without them still parses, and `meeting.md` says no TL;DR or insights were returned.

Recall keeps control of file layout. It parses the agent response, saves raw and normalized output under `.recall/analysis/`, renames generic session folders such as `quick-capture` when the agent returns a useful title, updates session metadata/headings, and renders `meeting.md` from that normalized result.

## Current Limits

- Agent parsing is initial and should be validated against real Grok/Cline/Codex/Claude/OpenCode/Pi output.
- Headless agents may use network services depending on how those tools are configured.
- Bad transcripts produce bad summaries, so continue to review `transcript.md`.
