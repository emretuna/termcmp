# Architecture

Termcmp is a terminal-native autocomplete engine that works as a PTY proxy — it sits between your terminal emulator and your shell, intercepting the data stream to render suggestion popups using native ANSI escape sequences. No Accessibility API, no IME hacks.

## How It Works

```
┌──────────────────────────────────────────────────────────┐
│                  Terminal Emulator                        │
│       (Ghostty, Kitty, WezTerm, Alacritty, ...)         │
│       Receives: shell output + overlay sequences         │
└──────────────────────┬───────────────────────────────────┘
                       │ stdin / stdout (raw bytes)
                       ▼
              ┌─────────────────┐
              │  Termcmp  │
              │  (PTY Proxy)     │
              │                  │
              │  ┌────────────┐  │
              │  │ VT Parser  │◄─┼── parses shell output, tracks cursor
              │  └─────┬──────┘  │   position, screen dims, prompt bounds
              │        │         │
              │        ▼         │
              │  ┌────────────┐  │
              │  │ Buffer     │  │
              │  │ Tracker    │──┼── reconstructs current command line,
              │  └─────┬──────┘  │   detects command context
              │        │         │
              │        ▼         │
              │  ┌────────────┐  │
              │  │ Suggestion │  │
              │  │ Engine     │──┼── fuzzy matching against completions
              │  └─────┬──────┘  │   (commands, filesystem, history)
              │        │         │
              │        ▼         │
              │  ┌────────────┐  │
              │  │ Overlay    │  │
              │  │ Renderer   │──┼── renders popup using ANSI sequences
              │  └────────────┘  │   with synchronized output
              │                  │
              └────────┬─────────┘
                       │ PTY master ↔ slave
                       ▼
              ┌──────────────────┐
              │  Shell Process   │
              │  (zsh/bash/fish) │
              └──────────────────┘
```

## Data Flow

1. User types a keystroke in the terminal emulator
2. `pty` receives it on stdin — if the popup is visible, intercept navigation keys (Tab, arrows, Escape, Enter); otherwise forward to the shell PTY
3. Shell produces output, which flows through `parser` (VT state tracking) then to terminal stdout
4. `parser` tracks cursor position, screen dimensions, prompt boundaries, CWD, and the shell's exported env snapshot using shell-emitted OSC markers
5. On trigger conditions (space after command, `/`, `-`, `--`, Ctrl+/, or delay timeout), `suggest` computes ranked suggestions
6. Static suggestions (subcommands, options, templates) render immediately via `overlay`
7. Async providers (shell completions, AI) execute in background; results merge into the popup progressively without resetting cursor position

## Crate Map

The workspace contains 9 crates under `crates/`:

| Crate | Purpose | Key Dependencies |
|-------|---------|------------------|
| [`termcmp`](../crates/termcmp/) | Binary entry point, CLI (`clap`), install/uninstall, `config`, `doctor` | pty, config, suggest, terminal, overlay + clap/tokio/anyhow/dirs/tracing/toml/libc/toml_edit/tempfile |
| [`pty`](../crates/pty/) | PTY proxy event loop — spawns shell, multiplexes stdin/stdout with `tokio::select!`, handles SIGWINCH, async provider merge | crossterm/serde/serde_json/dirs/tempfile/parser/buffer/suggest/overlay/config/terminal/llm/notify/libc + portable-pty/tokio |
| [`parser`](../crates/parser/) | VT escape sequence parsing — cursor position, screen dimensions, prompt boundaries (OSC 133 + OSC 7771), CWD (OSC 7), exported env (OSC 7773) | unicode-width/anyhow/tracing + vte |
| [`buffer`](../crates/buffer/) | Command line reconstruction — current command, argument position, pipes, redirects, quotes | |
| [`suggest`](../crates/suggest/) | Suggestion engine — dispatches to providers, fuzzy-ranks with frizbee | buffer/config/tokio/anyhow/serde/tracing/dirs/regex/shlex/tempfile + frizbee/serde_json |
| [`overlay`](../crates/overlay/) | ANSI popup rendering — cursor save/restore, synchronized output, scroll-to-make-room, scrollbar, fuzzy match highlighting | config/suggest/terminal/anyhow/unicode-width |
| [`config`](../crates/config/) | TOML config, keybindings, themes (presets + custom styles), suggestion timeouts | dirs/anyhow/tracing + serde/toml |
| [`terminal`](../crates/terminal/) | Terminal detection and capability profiling — `TerminalProfile` with `RenderStrategy` and `PromptDetection` enums | |
| [`llm`](../crates/llm/) | OpenAI-compatible chat-completions client powering the AI suggestion and Ask-AI providers | suggest/anyhow/tracing/rustls/regex + reqwest/serde_json (buffer is a normal-dep used only in `#[cfg(test)]` — candidate to scope as dev-dep) |

### Dependency Graph

```
termcmp ──► pty ──► parser
                     │    ──► buffer
                     │    ──► config
                     │    ──► terminal
                     │    ──► suggest ──► buffer
                     │                  └─► config
                     │    ──► overlay ──► suggest
                     │                  └─► terminal
                     │                  └─► config
                     │    ──► llm ──► suggest (+ buffer test-only)
```

`parser`, `buffer`, `config`, and `terminal` are leaf crates with no internal dependencies. `suggest` depends on `buffer` and `config`. `overlay` depends on `suggest`, `terminal`, and `config`. `llm` depends on `suggest` (+ `buffer` test-only). `pty` depends on every other crate and ties them all together.

## Key Design Decisions

### PTY Proxy over Shell Plugin

Termcmp runs as a PTY proxy rather than a zsh/fish plugin. The proxy sits between the terminal and the shell, seeing all bytes in both directions. This means:

- **No zle widget conflicts** — doesn't hook into shell internals
- **No plugin manager dependencies** — one binary, works after install
- **No RPROMPT corruption** — popup rendering is independent of shell prompt
- **Shell-agnostic core** — the same proxy works with zsh, bash, and fish

The tradeoff is complexity: we have to maintain our own VT parser to track cursor position, rather than asking the shell where it is.

### Parser-Only VT Tracking (vte)

We use the `vte` crate — a parser-only VT state machine that fires callbacks per escape sequence. We do NOT maintain a full screen buffer (like `alacritty_terminal` or `vt100`). We only track:

- Cursor position (row, column)
- Screen dimensions
- Prompt boundaries (via OSC 133 / OSC 7771)
- Current working directory (via OSC 7)
- Exported shell environment snapshot (via OSC 7773)

This keeps memory usage minimal and parsing fast. The tradeoff: cursor position can drift from reality over time (complex escape sequences we don't fully model). We correct for this using CPR sync — periodically requesting the terminal's actual cursor position via `CSI 6n` and reconciling.

### Frizbee for Fuzzy Matching

`frizbee` is the sole fuzzy matching engine. It supports two match modes — `Fuzzy` (subsequence: `gco` matches `git checkout`) and `Substring` (contiguous: `cl` matches `clone` but not `calendar`) — with smart case sensitivity. The matcher is constructed per query via `frizbee::Matcher::new(query, &config)` and applied via `matcher.match_iter_indices(haystacks.iter())` inside `suggest/src/fuzzy.rs:60/64` (`rank_with_mode`), called per lane by `rank_candidates_with_order:125-175` (Filesystem/Zoxide/Env/SshConfig token-local on `current_word`; Commands/History/Provider/Llm full-line on `buffer`), merged sort by `(SourceOrder rank, priority::effective desc, score desc, text)` + `truncate(max_results)`. For an autocomplete tool running on every keystroke, this keeps ranking well under 1ms for 10,000 candidates.

### Synchronized Output (DECSET 2026)

Modern terminals support DECSET 2026 — the terminal buffers all output between begin/end markers and renders it atomically. This eliminates flicker during popup rendering. Ghostty, Kitty, WezTerm, Alacritty, and Rio all support this.

For terminals that don't (iTerm2, Terminal.app), we fall back to a pre-render buffer strategy: build the entire frame into a byte buffer and emit it in a single `write()` syscall, relying on kernel write atomicity.

### Terminal Capability Profiling

The `terminal` crate detects the terminal at startup and assigns capabilities via a `TerminalProfile`:

- **RenderStrategy** — `Synchronized` (DECSET 2026) or `PreRenderBuffer` (single write)
- **PromptDetection** — `Osc133` (native) or `ShellIntegration` (OSC 7771 markers)

Detection uses `TERM_PROGRAM` plus terminal-specific env vars (`KITTY_WINDOW_ID`, `WEZTERM_UNIX_SOCKET`, `ALACRITTY_SOCKET`, `ZED_TERM`, `VSCODE_IPC_HOOK_CLI`). Inside tmux — and inside herdr (where `TERM_PROGRAM=herdr`, `HERDR_ENV=1`, and no `TMUX` is set) or tuios (where `TUIOS_ENV=1` marks the pane alongside herdr-compat `HERDR_ENV=1`, and no `TMUX` is set; tuios wins over herdr) — these env vars leak through from the outer terminal, allowing detection of the host terminal.

`terminal_from_termname` covers only `xterm-kitty|kitty`, `xterm-ghostty|ghostty`, `wezterm`, and `alacritty` inside tmux; Rio/Zed/VSCode/Otty/iTerm2/Terminal.app inside tmux rely on leaked env or the `TERM_PROGRAM` fallback, and `Unknown` falls back to `(PreRenderBuffer, ShellIntegration)` — safe (no Synchronized even if supported).

The overlay and parser crates are strategy-driven — they query the profile for capabilities rather than checking terminal names. Adding a new terminal means adding one enum variant and one match arm in `terminal`; no other crate needs changes.

## Proxy Task Architecture

The PTY proxy runs seven concurrent worker tasks plus a main coordination loop:

| Task | Spawn type | Role |
|------|-----------|------|
| **Task A** (stdin reader) | `spawn_blocking` | Reads user keystrokes, intercepts popup navigation when visible, forwards to shell PTY |
| **Task B** (PTY reader) | `spawn_blocking` | Reads shell output, runs VT parser, detects triggers, renders popup, forwards to stdout |
| **Task C** (debounce timer) | `tokio::spawn` (only when `delay_ms > 0`) | Waits for typing pauses, fires delayed suggestion triggers |
| **Task D** (merge loop) | `tokio::spawn` | Drains async provider results from an `mpsc` channel and merges them into the visible popup |
| **Task E** (feedback tick) | `tokio::spawn` | Drives spinner animation for Loading feedback |
| **Task F** (detail redraw) | `tokio::spawn` | Debounced redraw of the description/detail box on selection change |
| **Task G** (mode flash) | `tokio::spawn` | Brief flash notification when match mode toggles (Ctrl+R) |
| **Config watcher** | `spawn_blocking` | Watches `config.toml` for changes and hot-reloads applied settings |
| **Main loop** | `tokio::select!` | Waits on `SIGWINCH`, `SIGTERM`, `SIGHUP`, child exit, and the shutdown channel |

Task B notifies Task C via `tokio::sync::Notify` when the buffer is dirty but no immediate trigger fired. Task C resets its timer on each notification and fires a trigger after `delay_ms` (default 150ms) of inactivity. Task D consumes results posted by per-provider tasks so async output can land in an idle shell without waiting for the next keystroke.

**Session topology.** Resolution is per topology. With `[experimental] agent_tracking` unset (the default), the proxy mirrors inside tmux/herdr/tuios/workmux — `ForegroundMirror` points the outer tty's foreground pgrp at inner jobs so tmux `pane_current_command` / herdr and tuios `foreground_process_group_id` track the running agent — and isolates on a direct terminal (own session + controlling terminal via `setsid`/`TIOCSCTTY`), so `/dev/tty` password prompts and job control work there. Explicit `agent_tracking = true` mirrors everywhere and `false` isolates everywhere, accepting `/dev/tty` prompt contention while mirroring; the legacy alias `session_isolation` is the inverted form, and `agent_tracking` wins when both are set. Under mirroring, the 100ms `mirror_tick` follows kernel truth first — `tcgetpgrp` on the inner master (the shell's own `tcsetpgrp` choice) is O(1) on macOS; SIGCHLD never fires for grandchildren, so polling is required. On Linux the sessionless slave returns ENOTTY and the tick falls back to the process table, skipping the walk only while following a live non-shell job. A live foreground target is never stolen by a newer background child.

## Popup Rendering

The popup is rendered entirely via ANSI escape sequences — no alternate screen buffer, no TUI framework. The rendering flow:

1. Calculate viewport deficit (does the popup fit below the cursor?)
2. If not, scroll the viewport by emitting newlines at the bottom
3. Save cursor (DECSC)
4. For each visible suggestion: position cursor (CUP), apply styling (SGR), write text
5. Restore cursor (DECRC)

All of this is wrapped in DECSET 2026 begin/end markers (or pre-rendered into a single buffer for terminals without synchronized output).

**Scrollback protection**: The popup area is cleared by overwriting with spaces, never by using ED (Erase Display) or EL (Erase Line) — those would push popup text into scrollback history.

**Secure-input suppression**: While the inner PTY has echo disabled with canonical mode on (`stty -echo` + reader — sudo/ssh/git/pinentry/`read -s`), no popup or feedback overlay may render, and any popup already visible must be dismissed. Render paths (`popup_eligible`, the feedback tick) kernel-poll `tcgetattr` on the inner master rather than trusting the parser's published flag, which only updates on stdout reads and goes stale exactly when an echo-off reader produces no output. The 100ms main-loop tick also polls the kernel and, on the echo-off transition, runs the shared secure cleanup (clear command buffer, dismiss popup, invalidate in-flight generations, reset the keystroke model) — so a popup rendered just before `stty -echo` is cleared within a tick instead of floating over the password prompt until the reader emits output.

## Performance

| Metric | Target | Achieved |
|--------|--------|----------|
| Keystroke to suggestion | <50ms | <20ms typical |
| PTY forwarding overhead | <1ms | <1ms |
| Fuzzy match (10k candidates) | <1ms | <1ms (frizbee) |
| Memory (idle) | <10MB | ~8MB |
| Startup | <100ms | <50ms |

Benchmarks use Criterion and live in `parser` and `overlay`. Run with `cargo bench`.

## Shell Integration

Shell integration scripts in `shell/` emit semantic prompt markers:

- **OSC 133** — standard semantic prompt protocol (supported by Ghostty, Kitty, WezTerm, Rio)
- **OSC 7771** — Termcmp's own marker (used as fallback on Alacritty, iTerm2, Terminal.app)
- **OSC 7773** — Termcmp's exported environment snapshot (zsh, fish, and bash all emit it), consumed by the proxy and stripped before terminal output
- **OSC 7774** — diagnostic feedback (env_truncated, zle_hook_disabled, Unknown)

Prompt markers are emitted simultaneously by the integration scripts, so the parser can use whichever the terminal supports. Native-OSC133 sets are asymmetric: zsh covers Ghostty/`GHOSTTY_RESOURCES_DIR`/Otty/`KITTY_WINDOW_ID`/`WEZTERM_UNIX_SOCKET`/WezTerm/Rio/`ZED_TERM`/`VSCODE_INJECTION`, while fish+bash cover only Ghostty/Otty/`ZED_TERM`/`VSCODE_INJECTION`. The redundant 7771 on Kitty/WezTerm/Rio under fish/bash is harmless: the parser accepts both, `PrivateOscFilter PRIVATE_CODES 7770..7774 (7770 stripped defensively; parser consumes 7771..7774)` strips 7771 and preserves 133/633.

Without shell integration, features are limited — prompt boundary detection falls back to heuristics, and manual trigger (Ctrl+/) is the only way to invoke completions. Bash has full parity: `shell/init.bash` auto-execs the proxy (interactive tty sessions only), `shell/termcmp.bash` emits OSC 133/7771 prompt markers, OSC 7 cwd, OSC 7773 env snapshots, OSC 7774 truncation diagnostics, and manual Ctrl+/ OSC 7772 buffer reports. Per-keystroke buffer feed is predicted by `pty/src/predict.rs` (Ctrl+K and bracketed paste are modeled; history recall/tab/unmodeled keys reset the model). Bash-native completions run via `BashCompletionProvider` (compspec -F invocation with COMP_* variables). Requires bash 4.4+.

### Additional Features

**Popup feedback system.** The popup displays transient feedback messages for loading, empty, and error states. Loading feedback includes an animated spinner (when `popup.spinner = true`). Empty feedback appears when no suggestions match. Error feedback shows provider failures (when `popup.show_provider_errors = true`). All feedback auto-dismisses after `popup.feedback_dismiss_ms` (default 1200ms).

**Description/detail box.** When `popup.description_box = "on"`, a wrapped multi-line box renders beside the main popup showing the full description of the selected suggestion. Updates are debounced by `popup.description_box_debounce_ms` (default 80ms) to avoid flicker during rapid navigation. The box falls back to stacked-below or inline-truncated modes when horizontal space is insufficient.

**Match-mode toggle.** Ctrl+R toggles between fuzzy (subsequence) and substring (contiguous) matching at runtime. The active mode flashes briefly in the popup footer. The toggle is bound to `keybindings.toggle_match_mode`.

**Config hot-reload.** A background config watcher (`spawn_blocking`) monitors `~/.config/termcmp/config.toml` for changes. Most settings (theme, keybindings, trigger, popup, suggest, ai) apply immediately without restarting the shell. See [CONFIGURATION.md](CONFIGURATION.md) for the hot-reload table.

**Buffer prediction.** Fish/bash report buffer only on manual Ctrl+/ via OSC 7772; per-keystroke feed is still predicted by replaying keystrokes through a lightweight state machine (`pty/src/predict.rs`). Bash prediction now models Ctrl+K and bracketed paste. Prediction is less accurate than shell-reported buffers but enables basic completion functionality.

**Shell-native completion probes.** The zsh/fish/bash async providers query the shell's own completion system in a subprocess. The zsh probe (`pty/src/shell_completion.rs`) spawns an interactive `zsh -i` inside a `zpty` so the user's rc is sourced — `fpath+=`/`compdef` completions installed by brew zsh-completions, oh-my-zsh, kubectl/docker etc. stay visible. It runs `compinit` only when compsys is not already initialized (`(( ! $+_comps ))`); re-running compinit would clear the user's `_comps` registrations. Readiness is marker/quiescence polling (2s per-stage bound, 5s outer hard bound) rather than fixed sleeps, so a typical query lands in well under a second. The bash probe sources the system bash-completion and invokes the command's compspec `-F` function with `COMP_*` variables; it needs no tty.

### Buffer Reporting (OSC 7772)

The shell integration reports the live edit buffer to the proxy after every
ZLE redraw via OSC 7772:

```
\e]7772;<cursor>;<percent-encoded-utf8-buffer>\a
```

- **`<cursor>`** is a decimal codepoint count (zsh `$CURSOR`).
- **`<percent-encoded-utf8-buffer>`** uses a deliberately small allow-list:
  bytes in `[A-Za-z0-9._~/-]` and the literal space pass through; every
  other byte (including `;`, `\a` (BEL), `\x1b` (ESC), `\\`, `%`, all
  `<0x20` controls, `0x7F`, and `0x80`–`0xFF`) is encoded as `%XX`.
  UTF-8 multibyte sequences are encoded byte-by-byte.

The narrow alphabet is non-negotiable: any unencoded `;` would split the
OSC parameter list and silently truncate the buffer at the parser; any
unencoded BEL would terminate the envelope mid-payload; an unencoded ESC
could smuggle a nested escape sequence into the parser's state machine.
(Narrow alphabet prevents `;`/BEL/ESC splitting OSC params.)

OSC 7770 (the prior raw framing) was removed. The parser accepts only OSC 7772.
`PrivateOscFilter` still strips stray 7770 frames so a stale shell integration
cannot leak them to the terminal; `termcmp doctor` warns on installed scripts
that still emit 7770. zsh, fish, and bash emit OSC 7772
(`shell/termcmp.zsh:_tc_report_buffer`, `shell/termcmp.fish:_termcmp_report_buffer`,
`shell/termcmp.bash:_tc_report_buffer`).

### Environment Reporting (OSC 7773)

The zsh integration reports exported scalar parameters at each prompt via
OSC 7773. The payload is a single percent-encoded field containing
NUL-separated `KEY=value` entries:

```
\e]7773;<percent-encoded-env-snapshot>\a
```

The PTY proxy consumes the frame, stores the snapshot on parser state, and
filters the frame out of the byte stream before writing shell output to the
terminal. Providers use this live snapshot instead of the proxy process's
startup environment, so `export
AWS_PROFILE=...` or other session-level env changes affect completions on
the next prompt.
