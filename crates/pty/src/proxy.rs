use std::ffi::{OsStr, OsString};
use std::os::fd::{AsRawFd, RawFd};

use std::io::{Read, Write};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use parser::{CprOwner, TerminalParser};
use tokio::signal::unix::{signal, SignalKind};
use tokio::sync::{mpsc, Notify};

use config::TermcmpConfig;

use overlay::{parse_style, PopupTheme};

use crate::config_watch::spawn_config_watcher;
use crate::handler::{
    compute_trigger, InputHandler, Keybindings, OverlayWriteTicket, ShellKind, TriggerPrepared,
};
use crate::input::{CprResponseFilter, KeyParser};
use crate::resize::get_terminal_size;

use crate::spawn::{open_pty_pair, spawn_shell_with_pty, PtyMaster};

/// Upper bound on how long a queued CPR entry may sit before we prune it.
/// A misbehaving terminal that silently drops `CSI 6n` would otherwise leak
/// queue entries forever. A late response after prune lands as
/// `CprAction::DropEmpty` and is forwarded defensively, which is why the
/// threshold is generous.
const CPR_STALE_THRESHOLD: Duration = Duration::from_secs(30);

/// Drop guard that ensures raw mode is always restored, even on panic.
struct RawModeGuard;

impl RawModeGuard {
    fn enable() -> Result<Self> {
        crossterm::terminal::enable_raw_mode().context("failed to enable raw mode")?;
        Ok(Self)
    }
}

impl Drop for RawModeGuard {
    fn drop(&mut self) {
        let _ = crossterm::terminal::disable_raw_mode();
    }
}

fn detect_shell_kind(shell: &OsStr) -> ShellKind {
    let name = std::path::Path::new(shell)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("");
    // Strip the leading '-' that login(1) prepends to the shell's argv[0]
    // (e.g. "-zsh"); `file_name()` preserves it, which would misidentify the
    // shell as Other and disable OSC 7772 buffer reporting.
    let name = name.strip_prefix('-').unwrap_or(name);
    match name {
        n if n == "zsh" || n.ends_with("/zsh") => ShellKind::Zsh,
        n if n == "fish" || n.ends_with("/fish") => ShellKind::Fish,
        n if n == "bash" || n.ends_with("/bash") => ShellKind::Bash,
        _ => ShellKind::Other,
    }
}
/// Reports whether the inner PTY is in secure input (password prompt).
/// Password readers (`sudo`, `su`, `passwd`, SSH passphrases, `read -s`,
/// `stty -echo` + reader) disable `ECHO` while keeping `ICANON` on: the
/// reader needs line-buffered canonical input, just without echoing it.
/// Interactive line editors (readline/ZLE) instead take the slave fully out
/// of canonical mode (`ECHO` off *and* `ICANON` off) at every prompt for
/// their own redisplay, so kernel `ECHO` alone cannot be the password
/// signal — it is persistently off at bash/zsh prompts and would pin
/// secure-input true forever. Polling the master's termios detects the
/// `!ECHO && ICANON` combination uniformly without process-name or
/// prompt-text heuristics. Fails closed (`false`) on any `tcgetattr` error
/// so a transient failure preserves current popup behavior.
fn inner_secure_input(fd: std::os::fd::RawFd) -> bool {
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(fd, &mut termios) } != 0 {
        return false;
    }
    (termios.c_lflag & libc::ECHO) == 0 && (termios.c_lflag & libc::ICANON) != 0
}

/// Whether the shell (not a foreground job) owns the tty.
///
/// Under isolation the inner PTY master's fg pgrp is the running command;
/// under the opt-in mirror topology the outer tty's fg pgrp is mirrored onto
/// inner jobs. `fg <= 0` means unknown (sessionless slave returns ENOTTY) —
/// report `true` so the caller keeps the parsed path instead of forcing raw
/// forwarding on every keystroke.
fn shell_owns_foreground(
    inner_master_fd: RawFd,
    outer_fd: RawFd,
    shell_pgid: libc::pid_t,
    isolated: bool,
) -> bool {
    let fd = if isolated { inner_master_fd } else { outer_fd };
    let fg = unsafe { libc::tcgetpgrp(fd) };
    fg <= 0 || fg == shell_pgid
}

/// Termios of the inner tty when the proxy must synthesize ISIG signals,
/// i.e. in the mirror topology with `ISIG` enabled. `None` under isolation
/// (the kernel delivers INTR/QUIT/SUSP to the inner foreground pgrp) or when
/// the tty cannot be read.
fn isig_termios(inner_master_fd: RawFd, isolated: bool) -> Option<libc::termios> {
    if isolated {
        return None;
    }
    let mut termios: libc::termios = unsafe { std::mem::zeroed() };
    if unsafe { libc::tcgetattr(inner_master_fd, &mut termios) } == 0
        && (termios.c_lflag & libc::ISIG) != 0
    {
        Some(termios)
    } else {
        None
    }
}

/// Intercept INTR/QUIT/SUSP bytes and deliver the matching signal to the outer
/// tty's foreground pgrp, forwarding everything else unchanged.
///
/// Only for the mirror topology, where the inner slave is not a controlling
/// terminal and the kernel cannot signal the job. Never signals our own group:
/// a stale foreground pgrp must not kill the proxy.
fn filter_isig(bytes: &[u8], termios: &libc::termios, outer_fd: RawFd) -> Vec<u8> {
    let proxy_pgrp = unsafe { libc::getpgrp() };
    let signal_fg = |signal: libc::c_int| {
        let fg_pgrp = unsafe { libc::tcgetpgrp(outer_fd) };
        if fg_pgrp > 0 && fg_pgrp != proxy_pgrp {
            unsafe { libc::kill(-fg_pgrp, signal) };
        }
    };
    let mut filtered = Vec::with_capacity(bytes.len());
    for &byte in bytes {
        if byte == termios.c_cc[libc::VINTR] {
            signal_fg(libc::SIGINT);
        } else if byte == termios.c_cc[libc::VQUIT] {
            signal_fg(libc::SIGQUIT);
        } else if byte == termios.c_cc[libc::VSUSP] {
            signal_fg(libc::SIGTSTP);
        } else {
            filtered.push(byte);
        }
    }
    filtered
}

/// Run the PTY proxy event loop. This is the main entry point for the proxy.
///
/// Spawns the given shell, enters raw mode, and forwards all I/O between
/// stdin/stdout and the PTY until the shell exits. Keystrokes are routed
/// through the InputHandler for suggestion popup interception.
///
/// Returns the shell's exit code.
pub async fn run_proxy(
    shell: &OsStr,
    args: &[OsString],
    config: &TermcmpConfig,
    reader_stream: std::os::unix::net::UnixStream,
    reader_pid: Option<u32>,
) -> Result<i32> {
    // Detect terminal capabilities
    let terminal_profile = terminal::TerminalProfile::detect();
    if matches!(terminal_profile.terminal(), terminal::Terminal::Unknown(_)) {
        tracing::warn!(
            terminal = %terminal_profile.terminal(),
            "running on unsupported terminal — cursor save/restore may not work correctly"
        );
        eprintln!(
            "termcmp: {} is not a tested terminal — using the safe rendering profile \
             (single-write frames + shell-integration prompt markers). Suggestions work; \
             report issues at https://github.com/emretuna/termcmp/issues",
            terminal_profile.terminal()
        );
    } else {
        tracing::info!(
            terminal = %terminal_profile.terminal(),
            render = %terminal_profile.render_strategy(),
            prompt = %terminal_profile.prompt_detection(),
            "terminal profile detected"
        );
    }

    // Log tmux detection and propagate recursion guard to future panes
    if std::env::var("TMUX").is_ok() {
        tracing::info!("tmux session detected — running inside tmux pane");
        if let Ok(output) = std::process::Command::new("tmux").arg("-V").output() {
            let version = String::from_utf8_lossy(&output.stdout);
            tracing::info!("tmux version: {}", version.trim());
        }
        // Propagate TERMCMP_ACTIVE into the tmux session env so future
        // panes inherit it. init.zsh uses PPID + TERMCMP_PANE for its
        // recursion check (not this variable), but session-level propagation
        // covers edge cases (respawn-pane, programmatic pane creation) and
        // lets script generators detect the proxy context.
        match std::process::Command::new("tmux")
            .args(["setenv", "TERMCMP_ACTIVE", "1"])
            .output()
        {
            Ok(output) if !output.status.success() => {
                let stderr = String::from_utf8_lossy(&output.stderr);
                tracing::warn!(
                    "tmux setenv failed (exit {}): {}",
                    output.status,
                    stderr.trim()
                );
            }
            Err(e) => tracing::warn!("failed to run tmux setenv: {}", e),
            _ => {}
        }
    }

    // Open inner PTY pair manually (no portable_pty spawn_command)
    let (master_fd, slave_fd) = open_pty_pair().context("failed to open PTY pair")?;
    let outer_fd = std::os::fd::AsRawFd::as_raw_fd(&std::io::stdin());
    // Topology is fixed at spawn (see `spawn_shell_with_pty`) and everything
    // below that depends on it reads this. Read once — the flag requires a
    // restart, so the config watcher must not change it mid-run.
    let isolated = effective_isolation(&config.experimental);
    // fish 4.x hard-exits without a controlling terminal ("No TTY for
    // interactive shell"). The macOS ttyshim interposes tcgetpgrp, but no
    // Linux equivalent exists. Never break the shell: keep isolation and
    // warn that tracking is unavailable for this session.
    let isolated = if !isolated
        && detect_shell_kind(shell) == ShellKind::Fish
        && cfg!(target_os = "linux")
    {
        tracing::warn!("agent_tracking is unsupported for fish on Linux (no controlling terminal) — keeping session isolation");
        eprintln!("termcmp: agent_tracking is unsupported for fish on Linux — keeping session isolation (password prompts and job control stay functional)");
        true
    } else {
        isolated
    };
    if !isolated {
        tracing::warn!(
            "agent_tracking mirror topology active: /dev/tty prompts share the outer tty; \
             set agent_tracking = false for password prompts"
        );
    }
    // Foreground pgrp that owned the outer tty before we started (the user's
    // shell). We mirror child pgrps while running and MUST restore this on
    // exit — otherwise our termios restore happens as a background pgrp and
    // the kernel SIGTTOU-stops us mid-teardown. Mirroring is opt-in
    // (`agent_tracking = true`, or the legacy `session_isolation = false`):
    // under the default isolated topology the inner shell has its own
    // session, so the outer tty's fg pgrp is never ours to move (and
    // `TIOCSPGRP` onto an inner pgrp fails EINVAL) — no mirror, no restore,
    // and nothing to restore to.
    let initial_outer_fg = if isolated {
        None
    } else {
        crate::topology::ForegroundMirror::initial_fg(outer_fd)
    };

    // Copy the outer terminal size onto the inner PTY BEFORE the shell starts,
    // so the shell never initializes on a 0x0 tty (openpty leaves it unset).
    // The 100ms tick still reconciles later change; this removes the startup
    // race where a resize issued before the first tick had nothing to copy.
    if let Ok(size) = get_terminal_size() {
        let ws = libc::winsize {
            ws_row: size.rows,
            ws_col: size.cols,
            ws_xpixel: 0,
            ws_ypixel: 0,
        };
        unsafe {
            libc::ioctl(master_fd.as_raw_fd(), libc::TIOCSWINSZ as _, &ws);
        }
    }
    // Spawn shell with dup2 to inner slave (own session under isolation)
    let mut child = spawn_shell_with_pty(shell, args, slave_fd.as_raw_fd(), isolated)?;
    let shell_pid = child.id() as libc::pid_t;
    // Shell pgrp: the prompt's owner under both topologies (setsid/setpgid
    // both make the shell a group leader). Used by the popup gate and Task A.
    let shell_pgid = shell_pid;

    drop(slave_fd); // Parent must not hold slave

    // Wrap master_fd for I/O
    let inner_master_fd = std::os::fd::AsRawFd::as_raw_fd(&master_fd);
    let master = PtyMaster::new(master_fd);
    let mut reader = master.try_clone_reader()?;
    let writer = master.take_writer()?;

    // Enter raw mode with a drop guard so it's ALWAYS restored

    // Enter raw mode with a drop guard so it's ALWAYS restored
    let _raw_guard = RawModeGuard::enable()?;

    // Initialize terminal parser with current screen dimensions
    let (cols, rows) = crossterm::terminal::size().unwrap_or((80, 24));
    let parser = Arc::new(Mutex::new(TerminalParser::new(rows, cols)));

    // TUI detection is 100% signal-based (DECSET 1049 alt screen + OSC 133 prompt markers).
    // No multiplexer process-tree heuristic — the parser tracks alt screen directly.

    // Resolve keybindings from config (fail fast on invalid key names)
    let keybindings = Keybindings::from_config(&config.keybindings)?;

    // Resolve theme from config (fail fast on invalid preset or style strings)
    let resolved_theme = config
        .theme
        .resolve(config::config_dir().as_deref())
        .context("invalid theme preset")?;
    let theme = PopupTheme {
        selected_on: parse_style(&resolved_theme.selected)
            .context("invalid theme.selected style")?,
        description_on: parse_style(&resolved_theme.description)
            .context("invalid theme.description style")?,
        feedback_loading_on: parse_style(&resolved_theme.feedback_loading)
            .context("invalid theme.feedback_loading style")?,
        feedback_empty_on: parse_style(&resolved_theme.feedback_empty)
            .context("invalid theme.feedback_empty style")?,
        feedback_error_on: parse_style(&resolved_theme.feedback_error)
            .context("invalid theme.feedback_error style")?,
        match_highlight_on: parse_style(&resolved_theme.match_highlight)
            .context("invalid theme.match_highlight style")?,
        item_text_on: parse_style(&resolved_theme.item_text)
            .context("invalid theme.item_text style")?,
        scrollbar_on: parse_style(&resolved_theme.scrollbar)
            .context("invalid theme.scrollbar style")?,
        border_on: parse_style(&resolved_theme.border).context("invalid theme.border style")?,
        borders: config.popup.borders,
        border_radius: config.popup.border_radius,
        spinner: config.popup.spinner,
        show_provider_errors: config.popup.show_provider_errors,
        background_on: parse_style(&resolved_theme.background)
            .context("invalid theme.background style")?,
        description_box_background_on: parse_style(&resolved_theme.description_box_background)
            .context("invalid theme.description_box_background style")?,
        kind_icon_on: parse_style(&resolved_theme.kind_icon)
            .context("invalid theme.kind_icon style")?,
        index_hints_on: parse_style(&resolved_theme.index_hints)
            .context("invalid theme.index_hints style")?,
        key_hints_on: parse_style(&resolved_theme.key_hints)
            .context("invalid theme.key_hints style")?,
        index_hints: config.popup.index_hints,
        key_hints: config.popup.key_hints,
        nerd_icons: config.popup.nerd_icons,
    };

    // Detect shell kind for shell-native completion providers
    let shell_kind = detect_shell_kind(shell);

    // Initialize suggestion handler with config
    let handler = {
        let mut h = InputHandler::new(terminal_profile, shell_kind)
            .context("failed to init suggestion handler — cannot start proxy")?
            .with_keybindings(keybindings)
            .with_theme(theme)
            .with_popup_config(config.popup.max_visible)
            .with_small_terminal_threshold(config.popup.small_terminal_threshold)
            .with_small_terminal_max_visible(config.popup.small_terminal_max_visible)
            .with_compact_mode(config.popup.compact_mode)
            .with_popup_widths(config.popup.min_width, config.popup.max_width)
            .with_description_box(
                config.popup.description_box,
                config.popup.description_box_max_width,
                config.popup.description_box_lines,
                config.popup.description_box_debounce_ms,
            )
            .with_feedback_dismiss_ms(config.popup.feedback_dismiss_ms)
            .with_auto_trigger(config.trigger.auto_trigger)
            .with_render_block_ms(config.popup.render_block_ms as u64)
            .with_tab_accepts_top(config.popup.tab_accepts_top)
            .with_tui_process_blocklist(config.popup.tui_process_blocklist.clone())
            .with_suggest_config(
                config.suggest.max_results,
                config.suggest.providers.commands,
                config.suggest.max_history_results,
                config.suggest.providers.filesystem,
            )
            .with_match_mode(config.suggest.match_mode)
            .with_source_order(suggest::SourceOrder::from_names(&config.suggest.order))
            .with_delay_ms(config.trigger.delay_ms)
            // The blocklist needs the tty whose fg pgrp is the running
            // command. Under isolation that is the inner master; fd 0's fg
            // pgrp is the proxy itself.
            .with_inner_tty_fd(inner_master_fd)
            // Popup-gate foreground pgrp: the inner master under isolation;
            // fd 0 (outer tty) under the opt-in mirror, where ForegroundMirror
            // points it at inner jobs.
            .with_foreground_tty_fd(isolated.then_some(inner_master_fd), Some(shell_pgid));

        let (async_providers, ask_ai) = build_providers(config, shell_kind);
        for provider in async_providers {
            h = h.with_async_provider(provider);
        }
        h = h.with_ask_ai_provider(ask_ai);
        h = h.with_providers(config::load_enabled_providers(
            config::config_dir().as_deref(),
            &config.providers.enabled,
        ));

        Arc::new(Mutex::new(h))
    };

    // Single writer thread for all overlay bytes: rendering tasks enqueue and
    // move on, so a slow terminal write never holds the handler mutex or the
    // input path.
    let overlay_writer = OverlayWriter::start(Arc::clone(&handler));
    let overlay_sender = overlay_writer.sender();

    // Config hot-reload: watch config.toml for changes
    let config_watcher_handle = if let Some(config_dir) = config::config_dir() {
        let config_path = config_dir.join("config.toml");
        match spawn_config_watcher(
            config_path,
            Arc::clone(&handler),
            Arc::clone(&parser),
            overlay_sender.clone(),
        ) {
            Ok(handle) => Some(handle),
            Err(e) => {
                tracing::warn!("failed to start config watcher: {e}");
                None
            }
        }
    } else {
        None
    };

    // Debounce task: fires suggestions after a typing pause
    let debounce_notify = Arc::new(Notify::new());
    // Wakes the debounce loop immediately (manual trigger, CWD/env change,
    // resolved pending trigger) instead of waiting out the typing pause.
    let immediate_trigger_notify = Arc::new(Notify::new());
    let delay_ms = config.trigger.delay_ms;

    // Always spawn the debounce loop: with `delay_ms = 0` it fires on the
    // next tick, and it is now the single place trigger work happens (Task B
    // and Task A only notify it).
    let debounce_handle = {
        let notify = Arc::clone(&debounce_notify);
        let handler_d = Arc::clone(&handler);
        let parser_d = Arc::clone(&parser);
        let delay_atomic = handler
            .lock()
            .map(|h| h.delay_ms_atomic())
            .unwrap_or_else(|_| Arc::new(std::sync::atomic::AtomicU64::new(delay_ms)));
        let overlay_for_debounce = overlay_sender.clone();
        let immediate_for_debounce = Arc::clone(&immediate_trigger_notify);
        Some(tokio::spawn(async move {
            debounce_loop(
                notify,
                handler_d,
                parser_d,
                delay_atomic,
                overlay_for_debounce,
                immediate_for_debounce,
            )
            .await;
        }))
    };

    // Task E: dynamic merge loop — renders script generator results when shell is idle.
    let dynamic_notify = {
        // This lock runs during startup before the handler `Arc` is shared
        // with any other task, so poison is extremely unlikely. We still
        // use the match-with-warn pattern for consistency with every other
        // lock site in this file.
        let h = match handler.lock() {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("handler mutex poisoned during setup: {e}");
                anyhow::bail!("handler mutex poisoned during setup — cannot start proxy");
            }
        };
        h.dynamic_notify()
    };
    let handler_for_merge = Arc::clone(&handler);
    let parser_for_merge = Arc::clone(&parser);
    let overlay_for_merge = overlay_sender.clone();
    let merge_handle = tokio::spawn(async move {
        dynamic_merge_loop(
            dynamic_notify,
            handler_for_merge,
            parser_for_merge,
            overlay_for_merge,
        )
        .await;
    });

    let feedback_notify = {
        let h = match handler.lock() {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("handler mutex poisoned during feedback setup: {e}");
                anyhow::bail!("handler mutex poisoned during feedback setup — cannot start proxy");
            }
        };
        h.feedback_tick_notify()
    };
    let handler_for_feedback = Arc::clone(&handler);
    let overlay_for_feedback = overlay_sender.clone();
    let feedback_handle = tokio::spawn(async move {
        feedback_tick_loop(feedback_notify, handler_for_feedback, overlay_for_feedback).await;
    });

    // Detail-box debounce loop: re-renders the popup after the
    // description-box debounce window expires so the box catches up to a
    // settled selection.
    let detail_notify = {
        let h = match handler.lock() {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("handler mutex poisoned during detail-redraw setup: {e}");
                anyhow::bail!(
                    "handler mutex poisoned during detail-redraw setup — cannot start proxy"
                );
            }
        };
        h.detail_redraw_notify()
    };
    let handler_for_detail = Arc::clone(&handler);
    let parser_for_detail = Arc::clone(&parser);
    let overlay_for_detail = overlay_sender.clone();
    let detail_handle = tokio::spawn(async move {
        detail_redraw_loop(
            detail_notify,
            handler_for_detail,
            parser_for_detail,
            overlay_for_detail,
        )
        .await;
    });

    // Match-mode flash timer: when a toggle arms a footer flash, this task
    // sleeps to the deadline and triggers a re-render so the footer reverts
    // to the normal key hint.
    let flash_notify = {
        let h = handler
            .lock()
            .map_err(|e| anyhow::anyhow!("handler lock poisoned: {e}"))?;
        h.mode_flash_notify()
    };
    let handler_for_flash = Arc::clone(&handler);
    let parser_for_flash = Arc::clone(&parser);
    let overlay_for_flash = overlay_sender.clone();
    let flash_handle = tokio::spawn(async move {
        mode_flash_loop(
            flash_notify,
            handler_for_flash,
            parser_for_flash,
            overlay_for_flash,
        )
        .await;
    });

    // Channel to signal that one of the I/O tasks has finished
    let (shutdown_tx, mut shutdown_rx) = mpsc::channel::<()>(1);

    // Task A: reader_stream → PTY (user keystrokes to shell, with popup interception)
    let stdin_shutdown = shutdown_tx.clone();
    let pty_writer: Arc<Mutex<Box<dyn Write + Send>>> = Arc::new(Mutex::new(Box::new(writer)));

    let parser_for_stdin = Arc::clone(&parser);
    let handler_for_stdin = Arc::clone(&handler);
    let inner_fd_stdin = inner_master_fd;
    let escape_timeout = Duration::from_millis(config.input.escape_timeout_ms);
    let immediate_for_stdin = Arc::clone(&immediate_trigger_notify);
    let overlay_for_stdin = overlay_sender.clone();
    let stdin_handle = tokio::task::spawn_blocking(move || {
        let mut reader_stream = reader_stream;
        let mut buf = [0u8; 4096];
        let mut key_parser = KeyParser::new();
        let mut cpr_filter = CprResponseFilter::default();
        // Whether the previous batch took the raw-forwarding path, so the
        // parsed→raw transition can retire stale Shell CPR entries once.
        let mut was_raw = false;
        'stdin: loop {
            // Each outer iteration handles one batch: a read chunk, or held
            // bytes flushed by the escape timeout.
            let keys = loop {
                let n = match reader_stream.read(&mut buf) {
                    Ok(0) => break 'stdin,
                    Ok(n) => n,
                    Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                    Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                        std::thread::sleep(std::time::Duration::from_millis(10));
                        // A held lone ESC / partial CSI must not stall the next
                        // keystroke forever: flush it once the timeout elapses.
                        let expired = key_parser.flush_expired(escape_timeout);
                        if expired.is_empty() {
                            continue;
                        }
                        break expired;
                    }
                    Err(_) => break 'stdin,
                };
                // Forward stdin verbatim whenever the shell prompt is not the
                // thing reading it: a TUI owns the alt screen (nvim, btop), the
                // inner PTY is in secure input (password prompt: sudo/su/passwd/
                // SSH passphrase/`read -s`/`stty -echo` + reader), the parser is
                // not at a prompt, or a foreground job owns the tty. No parsing,
                // no interception: Kitty CSI u sequences, control chars, and
                // `/dev/tty` reads must reach the app unmodified. Secure input and
                // foreground pgrp are polled directly (not via the parser flag
                // Task B publishes) so keystrokes in the race window between
                // echo-off/pgrp-switch onset and Task B's flag update are still
                // forwarded byte-for-byte.
                let (in_alt, in_prompt) = match parser_for_stdin.lock() {
                    Ok(p) => (p.state().in_alt_screen(), p.state().in_prompt()),
                    Err(_) => (false, false),
                };
                // Fail closed: a transient `tcgetattr` error keeps the parsed path.
                let in_secure = inner_secure_input(inner_fd_stdin);
                let raw_input = in_alt
                    || in_secure
                    || !in_prompt
                    || !shell_owns_foreground(inner_master_fd, outer_fd, shell_pgid, isolated);
                if raw_input {
                    let mut raw = key_parser.drain_pending();
                    raw.extend_from_slice(&buf[..n]);
                    // Keep CPR ownership aligned while bypassing the key
                    // parser: strip responses we requested, keep the shell's.
                    // Entering raw mode retires stale Shell entries left by
                    // the app that owned the tty before.
                    let filtered = match parser_for_stdin.lock() {
                        Ok(mut p) => {
                            let state = p.state_mut();
                            if !was_raw {
                                state.clear_shell_cprs();
                            }
                            cpr_filter.filter(state, &raw)
                        }
                        Err(_) => raw,
                    };
                    // Mirror topology: the kernel cannot deliver INTR/QUIT/
                    // SUSP to the job (the inner slave is not its controlling
                    // terminal), so synthesize them from the raw bytes too.
                    let filtered = match isig_termios(inner_master_fd, isolated) {
                        Some(termios) => filter_isig(&filtered, &termios, outer_fd),
                        None => filtered,
                    };
                    was_raw = true;
                    if !filtered.is_empty() {
                        match pty_writer.lock() {
                            Ok(mut w) => {
                                if write_pty_or_shutdown(
                                    w.as_mut(),
                                    &filtered,
                                    "forward raw input outside the shell prompt",
                                )
                                .is_err()
                                {
                                    break 'stdin;
                                }
                            }
                            Err(e) => {
                                tracing::warn!("pty_writer mutex poisoned in stdin task: {e}");
                                break 'stdin;
                            }
                        }
                    }
                    continue;
                }
                was_raw = false;
                // A raw chunk may have left a partial sequence in the CPR
                // filter; re-parse it in order with this chunk instead of
                // letting it prepend a future raw read.
                let mut combined = cpr_filter.drain_pending();
                combined.extend_from_slice(&buf[..n]);
                break key_parser.parse_inputs(&combined);
            };
            for key in &keys {
                // CPR (Cursor Position Report) responses arrive here
                // from the real terminal. If we sent the request, consume

                // it for cursor sync. Otherwise forward it through the
                // PTY so programs like atuin/crossterm receive it.
                if let crate::input::KeyEvent::CursorPositionReport(row, col) = &key.event {
                    let action = {
                        let mut p = match parser_for_stdin.lock() {
                            Ok(p) => p,
                            Err(e) => {
                                tracing::warn!("parser mutex poisoned in stdin task: {e}");
                                break 'stdin;
                            }
                        };
                        dispatch_cpr_response(p.state_mut(), *row, *col)
                    };
                    match action {
                        CprAction::SyncOurs(r, c) => {
                            // Deliberate re-acquire after the claim-only
                            // lock above. Narrowing the hold keeps parser
                            // contention off the dispatch decision; the
                            // sync below is the only path that needs the
                            // lock again.
                            let mut p = match parser_for_stdin.lock() {
                                Ok(p) => p,
                                Err(e) => {
                                    tracing::warn!("parser mutex poisoned in stdin task: {e}");
                                    break 'stdin;
                                }
                            };
                            let state = p.state_mut();
                            if state.validate_cpr_coordinates(r, c) {
                                tracing::debug!(
                                    row = r,
                                    col = c,
                                    "CPR response — syncing cursor position (ours)"
                                );
                                state.set_cursor_from_report(r, c);
                            } else {
                                // Cached screen dimensions are stale (e.g. a
                                // SIGWINCH was missed or the proxy was
                                // launched into a tty whose size later
                                // changed without a kernel notification).
                                // Re-query the real terminal size and update
                                // the parser, then re-validate. If the new
                                // size accommodates the report, accept it
                                // and let the deficit reset on the next
                                // trigger. Otherwise drop the stale deficit
                                // anyway — accumulating it under a wrong
                                // size makes the popup drift further with
                                // every render.
                                let (old_rows, old_cols) = state.screen_dimensions();
                                let recovered = match get_terminal_size() {
                                    Ok(size) if (size.rows, size.cols) != (old_rows, old_cols) => {
                                        state.update_dimensions(size.rows, size.cols);
                                        // Only the parser dimensions are
                                        // updated here — `master` lives in
                                        // the outer task and the PTY-resize
                                        // path is owned by the SIGWINCH
                                        // handler. Updating the parser is
                                        // sufficient to unblock CPR
                                        // validation and stop the popup
                                        // from drifting; the shell-side
                                        // PTY size will reconcile on the
                                        // next real SIGWINCH. The next
                                        // popup render that uses the new
                                        // dimensions only writes through
                                        // the terminal (not the PTY), so
                                        // there is no hard correctness
                                        // dependency on the PTY size for
                                        // this branch.
                                        tracing::warn!(
                                            old_rows,
                                            old_cols,
                                            new_rows = size.rows,
                                            new_cols = size.cols,
                                            "CPR row/col exceeded cached screen — re-queried \
                                             terminal size and updated parser dimensions"
                                        );
                                        if state.validate_cpr_coordinates(r, c) {
                                            state.set_cursor_from_report(r, c);
                                            true
                                        } else {
                                            false
                                        }
                                    }
                                    Ok(_) => false,
                                    Err(e) => {
                                        tracing::warn!(
                                            "failed to re-query terminal size on CPR mismatch: {e}"
                                        );
                                        false
                                    }
                                };
                                if !recovered {
                                    let (screen_rows, screen_cols) = state.screen_dimensions();
                                    tracing::warn!(
                                        row = r,
                                        col = c,
                                        screen_rows,
                                        screen_cols,
                                        "CPR coordinates out of screen bounds — dropping \
                                         stale overlay scroll deficit defensively"
                                    );
                                    drop(p);
                                    if let Ok(mut h) = handler_for_stdin.lock() {
                                        h.invalidate_overlay_scroll_deficit();
                                    }
                                }
                            }
                        }
                        CprAction::ForwardToPty(r, c) => {
                            tracing::debug!(
                                row = r,
                                col = c,
                                "CPR response — forwarding to PTY (shell)"
                            );
                            let cpr = format!("\x1b[{r};{c}R");
                            match pty_writer.lock() {
                                Ok(mut w) => {
                                    if write_pty_or_shutdown(
                                        w.as_mut(),
                                        cpr.as_bytes(),
                                        "forward shell CPR response",
                                    )
                                    .is_err()
                                    {
                                        break 'stdin;
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("pty_writer mutex poisoned in stdin task: {e}");
                                    break 'stdin;
                                }
                            }
                        }
                        CprAction::DropEmpty(r, c) => {
                            tracing::warn!(
                                row = r,
                                col = c,
                                "CPR response with empty queue — forwarding defensively"
                            );
                            // Forward the original bytes, not a re-encoding.
                            match pty_writer.lock() {
                                Ok(mut w) => {
                                    if write_pty_or_shutdown(
                                        w.as_mut(),
                                        &key.raw,
                                        "forward defensive CPR response",
                                    )
                                    .is_err()
                                    {
                                        break 'stdin;
                                    }
                                }
                                Err(e) => {
                                    tracing::warn!("pty_writer mutex poisoned in stdin task: {e}");
                                    break 'stdin;
                                }
                            }
                        }
                    }
                    continue;
                }

                // Handler writes popup rendering into a buffer instead of
                // locking stdout for the entire loop (which would deadlock
                // with Task B's stdout writes).
                let mut render_buf = Vec::new();
                let (outcome, render_ticket) = {
                    let mut h = match handler_for_stdin.lock() {
                        Ok(h) => h,
                        Err(e) => {
                            tracing::warn!("handler mutex poisoned in stdin task: {e}");
                            break 'stdin;
                        }
                    };
                    let outcome = h.process_key_input(key, &parser_for_stdin, &mut render_buf);
                    (outcome, h.overlay_write_ticket())
                };
                overlay_for_stdin.enqueue(render_ticket, render_buf);
                match outcome {
                    crate::handler::KeyOutcome::ProviderAction { command, execute } => {
                        spawn_provider_action(
                            &handler_for_stdin,
                            &parser_for_stdin,
                            Arc::clone(&pty_writer),
                            command,
                            execute,
                        );
                    }
                    crate::handler::KeyOutcome::AskAiAccept => {
                        spawn_ask_ai(
                            &handler_for_stdin,
                            &parser_for_stdin,
                            Arc::clone(&pty_writer),
                        );
                    }
                    crate::handler::KeyOutcome::TriggerRequested => {
                        immediate_for_stdin.notify_one();
                    }
                    crate::handler::KeyOutcome::Forward(forward) => {
                        if !forward.is_empty() {
                            // ISIG synthesis: check if we should intercept signal chars.
                            //
                            // Only in the legacy topology. Under isolation the
                            // inner slave IS the shell's controlling terminal,
                            // so the kernel's own line discipline synthesises
                            // INTR/QUIT/SUSP for the inner foreground pgrp and
                            // the bytes must be forwarded verbatim. Doing it
                            // here instead would send the signal to
                            // `tcgetpgrp(outer_fd)` — which under isolation is
                            // the proxy's *own* group (a self-signal) — and
                            // would corrupt the byte stream for the reader.
                            let inner_master_fd = inner_master_fd;

                            let mut termios: libc::termios = unsafe { std::mem::zeroed() };
                            let has_isig = !isolated
                                && unsafe { libc::tcgetattr(inner_master_fd, &mut termios) } == 0
                                && (termios.c_lflag & libc::ISIG) != 0;

                            if has_isig {
                                // Signal chars go to the foreground pgrp; the
                                // rest is forwarded byte-for-byte.
                                let filtered = filter_isig(&forward, &termios, outer_fd);

                                // Forward non-signal bytes
                                if !filtered.is_empty() {
                                    match pty_writer.lock() {
                                        Ok(mut w) => {
                                            if write_pty_or_shutdown(
                                                w.as_mut(),
                                                &filtered,
                                                "forward terminal input",
                                            )
                                            .is_err()
                                            {
                                                break 'stdin;
                                            }
                                        }
                                        Err(e) => {
                                            tracing::warn!(
                                                "pty_writer mutex poisoned in stdin task: {e}"
                                            );
                                            break 'stdin;
                                        }
                                    }
                                }
                            } else {
                                // No ISIG, forward everything
                                match pty_writer.lock() {
                                    Ok(mut w) => {
                                        if write_pty_or_shutdown(
                                            w.as_mut(),
                                            &forward,
                                            "forward terminal input",
                                        )
                                        .is_err()
                                        {
                                            break 'stdin;
                                        }
                                    }
                                    Err(e) => {
                                        tracing::warn!(
                                            "pty_writer mutex poisoned in stdin task: {e}"
                                        );
                                        break 'stdin;
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
        let _ = stdin_shutdown.try_send(());
    });

    // Task B: PTY → stdout (shell output to terminal)
    let pty_shutdown = shutdown_tx.clone();
    let parser_for_stdout = Arc::clone(&parser);
    let handler_for_stdout = Arc::clone(&handler);
    let debounce_notify_b = Arc::clone(&debounce_notify);
    let immediate_trigger_notify_b = Arc::clone(&immediate_trigger_notify);
    let inner_fd_stdout = inner_master_fd;
    let overlay_for_stdout = overlay_sender.clone();
    let stdout_handle = tokio::task::spawn_blocking(move || {
        let mut buf = [0u8; 8192];
        let mut pending_trigger = PendingTrigger::new();
        let mut private_osc_filter = PrivateOscFilter::default();
        loop {
            let n = match reader.read(&mut buf) {
                Ok(0) => break, // PTY closed
                Ok(n) => n,
                Err(ref e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(_) => {
                    break;
                }
            };

            // Feed bytes through the VT parser to track terminal state
            let (needs_cpr, display_dirty, viewport_scrolls) = {
                let mut p = match parser_for_stdout.lock() {
                    Ok(p) => p,
                    Err(_) => {
                        break;
                    }
                };

                p.process_bytes(&buf[..n]);
                let state = p.state_mut();
                (
                    state.take_cursor_sync_requested(),
                    state.take_display_dirty(),
                    state.take_viewport_scroll_count(),
                )
            };
            // Publish kernel secure-input state: password readers disable ECHO
            // while keeping ICANON on. Poll once per iteration (one cheap
            // `tcgetattr`, same order as the per-keystroke ISIG check in
            // Task A) and publish into parser state; the secure-input drain
            // below dismisses popups on entry. Fail closed: a transient error
            // reports not-secure, preserving current popup behavior.
            {
                let in_secure = inner_secure_input(inner_fd_stdout);
                match parser_for_stdout.lock() {
                    Ok(mut p) => {
                        let state = p.state_mut();
                        if state.in_secure_input() != in_secure {
                            state.set_secure_input(in_secure);
                        }
                    }
                    Err(e) => {
                        tracing::warn!("parser mutex poisoned in stdout task (secure_input): {e}");
                        break;
                    }
                }
            }

            // Lock ordering: take the parser lock to enqueue Ours, drop
            // it BEFORE acquiring stdout. Task A holds parser briefly to
            // pop the queue head; nesting (stdout → parser) here would
            // deadlock the moment Task A tried to acquire parser while
            // Task B held stdout.
            let cpr_token = if needs_cpr {
                match parser_for_stdout.lock() {
                    Ok(mut p) => Some(p.state_mut().enqueue_cpr(CprOwner::Ours)),
                    Err(e) => {
                        tracing::warn!(
                            "parser mutex poisoned before CPR enqueue: {e} \
                             — skipping CPR"
                        );
                        None
                    }
                }
            } else {
                None
            };
            // If we couldn't enqueue (poisoned mutex), don't emit the
            // CSI 6n — sending without a queue entry would make Task A
            // forward our response to the PTY.
            let send_cpr = cpr_token.is_some();

            let mut cleanup = Vec::new();
            if display_dirty || viewport_scrolls > 0 {
                match handler_for_stdout.lock() {
                    Ok(mut h) => {
                        h.handle_terminal_output(&mut cleanup, display_dirty, viewport_scrolls);
                    }
                    Err(e) => {
                        tracing::warn!(
                            "handler mutex poisoned before terminal output cleanup: {e}"
                        );
                        break;
                    }
                }
            }

            let write_result: std::io::Result<()> = {
                let filtered = private_osc_filter.filter(&buf[..n]);
                let mut stdout = std::io::stdout().lock();
                stdout
                    .write_all(&cleanup)
                    .and_then(|()| stdout.write_all(&filtered))
                    .and_then(|()| {
                        if send_cpr {
                            tracing::debug!("sending CPR request (CSI 6n)");
                            stdout.write_all(b"\x1b[6n").and_then(|()| stdout.flush())
                        } else {
                            stdout.flush()
                        }
                    })
            };

            if let Err(e) = write_result {
                // Rollback: the CSI 6n didn't reach the terminal (or we
                // can't prove it did), so no response will arrive. Remove
                // the orphan entry before it shifts dispatch alignment
                // for every subsequent CPR.
                if let Some(token) = cpr_token {
                    match parser_for_stdout.lock() {
                        Ok(mut p) => {
                            if !p.state_mut().rollback_cpr(token) {
                                // Benign race: write reported failure but the
                                // bytes already reached the terminal, which
                                // responded; Task A claimed the entry before
                                // we got here. No orphan, no action needed.
                                tracing::debug!(
                                    "CPR rollback no-op — entry already claimed by Task A"
                                );
                            }
                        }
                        Err(poison_err) => {
                            tracing::error!(
                                "parser mutex poisoned during CPR rollback: {poison_err} \
                                 — orphan entry leaked, exiting Task B"
                            );
                            break;
                        }
                    }
                }
                tracing::debug!("Task B stdout write/flush failed: {e}");
                break;
            }

            {
                let dropped = match parser_for_stdout.lock() {
                    Ok(mut p) => p.state_mut().prune_stale_cpr(CPR_STALE_THRESHOLD),
                    Err(e) => {
                        tracing::warn!("parser mutex poisoned during CPR prune: {e}");
                        0
                    }
                };
                if dropped > 0 {
                    tracing::warn!(dropped, "pruned stale CPR queue entries");
                }
            }

            // Drain the prompt_seen flag: if a prompt boundary was observed,
            // reset the keystroke buffer model for non-zsh shells so stale
            // text (e.g. after Ctrl+C) is cleared before any trigger fires.
            {
                let reset_model = match parser_for_stdout.lock() {
                    Ok(mut p) => {
                        let state = p.state_mut();
                        state.take_prompt_seen()
                    }
                    Err(e) => {
                        tracing::warn!("parser mutex poisoned in stdout task (prompt_seen): {e}");
                        break;
                    }
                };
                if reset_model {
                    match handler_for_stdout.lock() {
                        Ok(mut h) => {
                            if h.shell_kind() != ShellKind::Zsh {
                                h.reset_input_model();
                            }
                        }
                        Err(e) => {
                            tracing::warn!(
                                "handler mutex poisoned in stdout task (prompt_seen): {e}"
                            );
                            break;
                        }
                    }
                }
            }

            // Drain alt_screen_changed: if a TUI app just entered or exited
            // the alternate screen, dismiss any visible popup. Subsequent
            // trigger() calls are gated by state.in_alt_screen() inside
            // trigger()/prepare_trigger_with_block() (see handler.rs).
            {
                let alt_changed = match parser_for_stdout.lock() {
                    Ok(mut p) => p.state_mut().take_alt_screen_changed(),
                    Err(e) => {
                        tracing::warn!("parser mutex poisoned in stdout task (alt_screen): {e}");
                        break;
                    }
                };
                if alt_changed {
                    let mut cleanup = Vec::new();
                    let cleanup_ticket = {
                        let mut h = match handler_for_stdout.lock() {
                            Ok(h) => h,
                            Err(e) => {
                                tracing::warn!(
                                    "handler mutex poisoned in stdout task (alt_screen): {e}"
                                );
                                break;
                            }
                        };
                        // dismiss() no-ops when no popup is visible, so it is
                        // safe on both enter and exit transitions.
                        h.dismiss(&mut cleanup);
                        h.overlay_write_ticket()
                    };
                    overlay_for_stdout.enqueue(cleanup_ticket, cleanup);
                }
            }
            // Drain secure_input_changed: if a password reader just entered
            // the echo-off + canonical state on the inner slave, dismiss any
            // visible popup, invalidate in-flight async generations, reset the
            // keystroke input model, and clear the parser command buffer so no
            // password bytes linger in buffer models. Subsequent trigger()
            // calls are gated by state.in_secure_input() inside trigger()
            // (see handler.rs). On exit (echo restored) only the state update
            // matters; the next prompt marker resyncs normally.
            {
                let (secure_changed, in_secure) = match parser_for_stdout.lock() {
                    Ok(mut p) => {
                        let state = p.state_mut();
                        let changed = state.take_secure_input_changed();
                        (changed, state.in_secure_input())
                    }
                    Err(e) => {
                        tracing::warn!("parser mutex poisoned in stdout task (secure_input): {e}");
                        break;
                    }
                };
                if secure_changed
                    && in_secure
                    && !dismiss_for_secure_input(
                        &parser_for_stdout,
                        &handler_for_stdout,
                        &overlay_for_stdout,
                    )
                {
                    break;
                }
            }

            // Drain prompt_changed: if the shell transitioned between prompt
            // and command execution (OSC 133;A/C or 7771;A/C), dismiss any
            // visible popup. This catches TUI apps that don't use the alternate
            // screen (e.g., Bun apps like omp). Subsequent trigger() calls are
            // gated by state.in_prompt() inside trigger() (see handler.rs).
            {
                let prompt_changed = match parser_for_stdout.lock() {
                    Ok(mut p) => p.state_mut().take_prompt_changed(),
                    Err(e) => {
                        tracing::warn!("parser mutex poisoned in stdout task (prompt): {e}");
                        break;
                    }
                };
                if prompt_changed {
                    let mut cleanup = Vec::new();
                    let cleanup_ticket = {
                        let mut h = match handler_for_stdout.lock() {
                            Ok(h) => h,
                            Err(e) => {
                                tracing::warn!(
                                    "handler mutex poisoned in stdout task (prompt): {e}"
                                );
                                break;
                            }
                        };
                        // dismiss() no-ops when no popup is visible, so it is
                        // safe on both prompt→command and command→prompt transitions.
                        // dismiss() no-ops when no popup is visible, so it is
                        // safe on both prompt→command and command→prompt transitions.
                        h.dismiss(&mut cleanup);
                        // Invalidate in-flight async generations so results spawned
                        // before the transition cannot render after it completes.
                        // This prevents a late async result from rendering over
                        // command output or stale prompt content.
                        h.invalidate_inflight_generations();
                        h.overlay_write_ticket()
                    };
                    overlay_for_stdout.enqueue(cleanup_ticket, cleanup);
                }
            }

            let (buffer_dirty, buffer_pending_display) = {
                match parser_for_stdout.lock() {
                    Ok(mut p) => {
                        let state = p.state_mut();
                        let dirty = state.take_buffer_dirty();
                        let pending = state.buffer_pending_display();
                        (dirty, pending)
                    }
                    Err(e) => {
                        tracing::warn!("parser mutex poisoned in stdout task: {e}");
                        break;
                    }
                }
            };

            if buffer_dirty {
                let render_buf = Vec::new();
                let render_ticket = {
                    let mut h = match handler_for_stdout.lock() {
                        Ok(h) => h,
                        Err(e) => {
                            tracing::warn!("handler mutex poisoned in stdout task: {e}");
                            break;
                        }
                    };
                    let had_pending_trigger = h.has_pending_trigger();
                    let auto_enabled = h.auto_trigger_enabled();
                    let debounce_suppressed = h.is_debounce_suppressed();
                    let action = buffer_dirty_action(
                        had_pending_trigger,
                        delay_ms,
                        auto_enabled,
                        debounce_suppressed,
                        buffer_pending_display,
                    );
                    if had_pending_trigger {
                        h.clear_trigger_request();
                    }
                    match action {
                        BufferDirtyAction::Immediate(Action::Trigger) => {
                            pending_trigger.clear_for_supersede("immediate Trigger");
                            immediate_trigger_notify_b.notify_one();
                        }
                        BufferDirtyAction::Immediate(Action::Debounce) => {
                            pending_trigger.clear_for_supersede("immediate Debounce");
                            debounce_notify_b.notify_one();
                        }
                        BufferDirtyAction::Defer(action) => {
                            pending_trigger.stash(action);
                        }
                        BufferDirtyAction::Ignore => {
                            pending_trigger.clear_for_supersede("Ignore");
                        }
                    }
                    h.overlay_write_ticket()
                };
                overlay_for_stdout.enqueue(render_ticket, render_buf);
            }

            if pending_trigger.is_pending() && !buffer_pending_display {
                let render_buf = Vec::new();
                let render_ticket = {
                    let mut h = match handler_for_stdout.lock() {
                        Ok(h) => h,
                        Err(e) => {
                            tracing::warn!("handler mutex poisoned in stdout task: {e}");
                            break;
                        }
                    };
                    let manual = h.take_manual_trigger_stashed();
                    let resolved = pending_trigger.resolve(
                        h.auto_trigger_enabled() || manual,
                        h.is_debounce_suppressed(),
                    );
                    match resolved {
                        Some(Action::Trigger) => {
                            immediate_trigger_notify_b.notify_one();
                        }
                        Some(Action::Debounce) => {
                            debounce_notify_b.notify_one();
                        }
                        None => {}
                    }
                    h.overlay_write_ticket()
                };
                overlay_for_stdout.enqueue(render_ticket, render_buf);
            }

            // CD/env chaining: trigger suggestions on CWD or exported env changes,
            // gated by auto_trigger.
            let (cwd_dirty, shell_env_dirty, new_cwd) = {
                match parser_for_stdout.lock() {
                    Ok(mut p) => {
                        let state = p.state_mut();
                        let cwd_dirty = state.take_cwd_dirty();
                        let new_cwd = if cwd_dirty {
                            state.cwd().cloned()
                        } else {
                            None
                        };
                        (cwd_dirty, state.take_shell_env_dirty(), new_cwd)
                    }
                    Err(e) => {
                        tracing::warn!("parser mutex poisoned in stdout task: {e}");
                        break;
                    }
                }
            };

            // Mirror the inner shell's CWD onto the proxy's own process
            // directory. Multiplexers like herdr (`new_cwd = "follow"`)
            // derive a new split's CWD from the pane's direct child process;
            // under termcmp that child is the proxy, so without this every
            // split inherits the directory where termcmp launched instead of
            // the shell's current one. The inner shell keeps its own cwd on
            // its PTY — this only changes what the outside world observes.
            if let Some(dir) = new_cwd {
                if let Err(e) = std::env::set_current_dir(&dir) {
                    tracing::debug!("failed to sync proxy cwd to {dir:?}: {e}");
                }
            }

            if cwd_dirty || shell_env_dirty {
                let auto = match handler_for_stdout.lock() {
                    Ok(h) => h.auto_trigger_enabled(),
                    Err(e) => {
                        tracing::warn!("handler mutex poisoned in stdout task: {e}");
                        break;
                    }
                };
                if auto {
                    immediate_trigger_notify_b.notify_one();
                }
            }

            // Poll for dynamic (script generator) results — non-blocking.
            {
                let mut render_buf = Vec::new();
                let render_ticket = {
                    let mut h = match handler_for_stdout.lock() {
                        Ok(h) => h,
                        Err(e) => {
                            tracing::warn!("handler mutex poisoned in stdout task: {e}");
                            break;
                        }
                    };
                    h.try_merge_dynamic(&parser_for_stdout, &mut render_buf);
                    h.overlay_write_ticket()
                };
                overlay_for_stdout.enqueue(render_ticket, render_buf);
            }
        }
        let _ = pty_shutdown.try_send(());
    });

    // Drop the sender we cloned from — we only need the ones in the tasks
    drop(shutdown_tx);
    // Foreground mirror: mirrors the shell's fg pgrp onto the outer tty.
    // Mirror topology only — by default that means inside a multiplexer
    // (unset `agent_tracking`), and `agent_tracking = true` (or the legacy
    // `session_isolation = false` alias) forces it on a direct terminal too.
    // Under isolation the shell owns its own session, so the outer tty's fg
    // pgrp cannot be pointed at inner jobs (TIOCSPGRP on an inner pgrp returns
    // EINVAL) and there is nothing to mirror. Isolation keeps /dev/tty
    // password prompts and job control working.
    // shell_pgid resolved above (the shell's pgrp never changes).
    let mut mirror =
        (!isolated).then(|| crate::topology::ForegroundMirror::new(outer_fd, shell_pgid));
    if let Some(m) = &mut mirror {
        // Initial mirror: point outer tty at shell's pgrp.
        // The ForegroundMirror points the outer tty's fg pgrp at inner jobs,
        // which makes THIS process background relative to its own controlling
        // terminal. xnu rejects tty-modifying ioctls (TIOCSPGRP et al.) from
        // background callers unless SIGTTOU is ignored or blocked
        // (bsd/kern/tty.c ttioctl): without this, every mirror update after
        // the initial one fails with EIO, freezing the outer fg pgrp on the
        // inner shell and breaking multiplexer agent detection
        // (herdr/tuios/rex/tmux/workmux) and SIGWINCH routing. Under isolation we never
        // move the outer fg pgrp, so the default disposition stays.
        unsafe {
            libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        }
        m.mirror(Some(shell_pgid));
    }

    // Task C: Signal handling

    let mut sigwinch =
        signal(SignalKind::window_change()).context("failed to register SIGWINCH handler")?;
    let mut sigterm =
        signal(SignalKind::terminate()).context("failed to register SIGTERM handler")?;
    let mut sigint =
        signal(SignalKind::interrupt()).context("failed to register SIGINT handler")?;
    let mut sighup = signal(SignalKind::hangup()).context("failed to register SIGHUP handler")?;
    // In raw mode Ctrl+C arrives as a 0x03 byte on stdin (forwarded to the
    // PTY by Task A), so these handlers only fire for out-of-band signals.
    // All three route through the same graceful shutdown so RawModeGuard
    // restores the terminal.
    let mut sigchld = signal(SignalKind::child()).context("failed to register SIGCHLD handler")?;
    let mut mirror_tick = tokio::time::interval(Duration::from_millis(100));

    // Wait for either an I/O task to finish or a signal
    let mut signal_shutdown = false;
    // Set once the shell child has been reaped; stops mirror updates so the
    // outer tty is never pointed at a dead pgrp between shell exit and our
    // own teardown.
    let mut shell_dead = false;
    // Raw `waitpid` status of the shell, captured by the SIGCHLD arm when it
    // reaps the shell before teardown's `child.wait()` runs. Without this,
    // the later `wait()` hits ECHILD and a clean exit becomes exit 1.
    let mut shell_status: Option<libc::c_int> = None;
    loop {
        tokio::select! {
            _ = shutdown_rx.recv() => {
                tracing::debug!("I/O task finished, shutting down");
                break;
            }
            _ = sigint.recv() => {
                tracing::info!("received SIGINT, shutting down");
                signal_shutdown = true;
                break;
            }
            _ = sigterm.recv() => {
                tracing::info!("received SIGTERM, shutting down");
                signal_shutdown = true;
                break;
            }
            _ = sighup.recv() => {
                tracing::info!("received SIGHUP, shutting down");
                signal_shutdown = true;
                break;
            }
            _ = sigchld.recv() => {
                // Reap only our direct children: the shell and the tty reader.
                // Shell-completion/zoxide helpers are reaped by their own
                // Child handles, and `waitpid(-1)` would steal their status.
                unsafe {
                    let mut status: libc::c_int = 0;
                    if libc::waitpid(shell_pid, &mut status, libc::WNOHANG) == shell_pid {
                        shell_dead = true;
                        shell_status = Some(status);
                    }
                    if let Some(pid) = reader_pid {
                        let mut reader_status: libc::c_int = 0;
                        libc::waitpid(pid as libc::pid_t, &mut reader_status, libc::WNOHANG);
                    }
                }
                // Update foreground mirror — but never after the shell died:
                // resolving then returns the shell's own (dead) pgrp and we'd
                // point the outer tty at nothing. Child events are rare, so a
                // full table walk here is acceptable.
                if !shell_dead {
                    if let Some(m) = &mut mirror {
                        if let Some(target) = m.resolve_fg_target(inner_master_fd) {
                            m.mirror(Some(target));
                        }
                    }
                }
            }
            _ = mirror_tick.tick() => {
                // Periodic mirror update (same dead-shell guard). SIGCHLD
                // only fires for the proxy's direct child (the shell), never
                // for the shell's jobs — so the tick must poll. macOS:
                // tcgetpgrp on the inner master is authoritative and O(1).
                // Linux (sessionless slave, ENOTTY): skip the table walk only
                // while following a live non-shell job.
                if !shell_dead {
                    if let Some(m) = &mut mirror {
                        m.tick(inner_master_fd);
                    }
                }
                // Secure-input transition: poll the kernel directly (the
                // published flag only updates on stdout reads, and an echo-off
                // reader produces none). A popup rendered while ECHO was on
                // must be dismissed within a tick of `stty -echo` — otherwise
                // it floats over the sudo/ssh/pinentry password prompt until
                // the reader finally emits output. Publish the flag so
                // trigger()/feedback gates see it, then run the shared cleanup.
                if !shell_dead {
                    let in_secure = inner_secure_input(inner_master_fd);
                    let changed = match parser.lock() {
                        Ok(mut p) => {
                            let state = p.state_mut();
                            let was = state.in_secure_input();
                            if was != in_secure {
                                state.set_secure_input(in_secure);
                            }
                            was != in_secure
                        }
                        Err(e) => {
                            tracing::warn!("parser mutex poisoned in tick (secure_input): {e}");
                            false
                        }
                    };
                    if changed && in_secure && !dismiss_for_secure_input(&parser, &handler, &overlay_sender) {
                        break;
                    }
                }
                // Reconcile inner PTY size with the outer tty. SIGWINCH is
                // generated by the terminal and delivered to the outer tty's
                // fg pgrp — an inner process, not us — so we cannot rely on
                // receiving it; polling here is the only reliable path.
                match (get_terminal_size(), master.winsize()) {
                    (Ok(outer), Ok(inner)) if (outer.rows, outer.cols) != (inner.rows, inner.cols) => {
                        // Setting the inner master's winsize makes the kernel
                        // deliver SIGWINCH to the inner fg pgrp automatically.
                        if let Err(e) = master.resize(outer.rows, outer.cols) {
                            tracing::debug!("inner PTY size reconciliation failed: {e}");
                        }
                        // Apps that already handled the early outer-tty
                        // SIGWINCH (sent by the terminal before we updated the
                        // inner winsize) must re-read the new geometry: send
                        // another one to the foreground job after the resize.
                        if let Some(m) = &mirror {
                            if let Some(fg) = m.current_fg() {
                                if fg > 0 {
                                    unsafe { libc::kill(-fg, libc::SIGWINCH) };
                                }
                            }
                        }
                        // Update parser screen dimensions and dismiss a visible popup so a
                        // size change detected by polling (SIGWINCH is delivered to the inner
                        // fg pgrp, not us, under tmux/wrapped topologies) still re-anchors
                        // compact-mode geometry on the next trigger instead of rendering at a
                        // stale large size.
                        match parser.lock() {
                            Ok(mut p) => {
                                p.state_mut().update_dimensions(outer.rows, outer.cols);
                            }
                            Err(e) => {
                                tracing::warn!("parser mutex poisoned on mirror resize: {e}");
                            }
                        }
                        let mut render_buf = Vec::new();
                        let render_ticket = match handler.lock() {
                            Ok(mut h) => {
                                h.handle_resize(&parser, &mut render_buf);
                                Some(h.overlay_write_ticket())
                            }
                            Err(e) => {
                                tracing::warn!("handler mutex poisoned on mirror resize: {e}");
                                None
                            }
                        };
                        if let Some(render_ticket) = render_ticket {
                            overlay_sender.enqueue(render_ticket, render_buf);
                        }
                    }
                    (Err(e), _) | (_, Err(e)) => {
                        tracing::debug!("size read for reconciliation failed: {e}");
                    }
                    _ => {}
                }
            }
            _ = sigwinch.recv() => {
                match get_terminal_size() {
                    Ok(size) => {
                        if let Err(e) = master.resize(size.rows, size.cols) {
                            tracing::warn!("failed to resize PTY: {}", e);
                        }
                        // Also forward SIGWINCH to the foreground pgrp on outer tty.
                        // Opt-in mirror topology only: under isolation
                        // `master.resize()` already makes the kernel signal the
                        // inner tty's foreground pgrp, and `mirror` is None
                        // there anyway.
                        if let Some(m) = &mut mirror {
                            if let Some(fg) = m.current_fg() {
                                if fg > 0 {
                                    unsafe { libc::kill(-fg, libc::SIGWINCH) };
                                }
                            }
                        }
                        // Update parser's screen dimensions
                        match parser.lock() {
                            Ok(mut p) => {
                                p.state_mut().update_dimensions(size.rows, size.cols);
                            }
                            Err(e) => {
                                tracing::warn!("parser mutex poisoned on SIGWINCH: {e}");
                            }
                        }
                        // Dismiss popup if visible, then write cleanup through
                        // the epoch gate so stale resize cleanup cannot land
                        // after newer shell output invalidated popup ownership.
                        let mut render_buf = Vec::new();
                        let render_ticket = match handler.lock() {
                            Ok(mut h) => {
                                h.handle_resize(&parser, &mut render_buf);
                                Some(h.overlay_write_ticket())
                            }
                            Err(e) => {
                                tracing::warn!("handler mutex poisoned on SIGWINCH: {e}");
                                None
                            }
                        };
                        if let Some(render_ticket) = render_ticket {
                            overlay_sender.enqueue(render_ticket, render_buf);
                        }
                    }
                    Err(e) => {
                        tracing::warn!("failed to get terminal size for resize: {}", e);
                    }
                }
            }
        }
    }

    // Clean up: abort I/O tasks (they'll be blocked on reads)
    stdin_handle.abort();
    stdout_handle.abort();
    merge_handle.abort();
    feedback_handle.abort();
    detail_handle.abort();
    flash_handle.abort();
    if let Some(h) = debounce_handle {
        h.abort();
    }
    // Signal the fork_reader child: it otherwise exits only on tty EOF or
    // EPIPE-on-write, so without this it outlives proxy shutdown (EIO-looping
    // forever on a dead tty). Best-effort — it may already be gone (ESRCH).
    // It ignores the catchable signals a mirrored foreground group can
    // receive, so SIGKILL is the only reliable teardown.
    if let Some(pid) = reader_pid {
        unsafe {
            libc::kill(pid as libc::pid_t, libc::SIGKILL);
        }
    }
    if let Some(h) = config_watcher_handle {
        h.shutdown();
    }

    // Flush queued overlay bytes and join the writer before the terminal is
    // restored, so popup cleanup lands while raw mode is still active.
    overlay_writer.shutdown();

    // Note: we do NOT clean up `tmux setenv TERMCMP_ACTIVE` on exit.
    // Multiple panes share the session env, so the first pane to exit would
    // remove it for all others. Leaving it set is harmless — init.zsh's tmux
    // branch uses PPID + TERMCMP_PANE, not this variable.

    // Abort any in-flight dynamic generator task.
    match handler.lock() {
        Ok(mut h) => {
            h.abort_dynamic_task();
        }
        Err(e) => {
            tracing::warn!("handler mutex poisoned at shutdown: {e}")
        }
    }

    // Restore the pre-termcmp fg pgrp BEFORE termios teardown. Between inner
    // shell death and this point, a mirror tick may have pointed the outer
    // tty at a dead pgrp, making US background — then any termios call
    // raises SIGTTOU whose default action stops us mid-shutdown. Ignore
    // SIGTTOU/SIGTTIN for the duration of teardown (the POSIX-sanctioned
    // pattern), join the original pgrp, and hand the tty back.
    unsafe {
        libc::signal(libc::SIGTTOU, libc::SIG_IGN);
        libc::signal(libc::SIGTTIN, libc::SIG_IGN);
    }

    if let Some(orig) = initial_outer_fg {
        unsafe {
            libc::setpgid(0, orig); // best-effort; ignore failure
        }
        crate::topology::ForegroundMirror::restore_fg(outer_fd, orig);
    }

    // Drop the raw-mode guard eagerly on signal shutdown so the terminal is
    // returned to cooked mode *before* the bounded `try_wait` loop. Holding
    // the guard across the 2 s deadline leaves the user staring at a broken
    // prompt while we wait for the shell to exit. On the normal path the
    // guard falls out of scope at function return, which is fine — `child.
    // wait()` there blocks until the shell actually closes the PTY.
    if signal_shutdown {
        drop(_raw_guard);
    }

    // Wait for child and get exit status.
    //
    // On signal-driven shutdown, the shell may be blocked on a read of the
    // inherited master PTY fd. A plain `wait()` would hang forever. Poll
    // `try_wait` with a bounded deadline, then escalate to `kill()` if the
    // shell hasn't exited on its own. The same hang exists on the EOF-driven
    // path: the reader can exit (EIO budget on a dead outer tty, stream EOF)
    // while the inner shell still holds its pty open, so it never exits on
    // its own either.
    // The SIGCHLD arm above reaps with `waitpid(-1)` (it must also collect
    // one-shot helpers like the alias harvest), so when it wins the reap
    // race for the shell, `child.wait()` below would fail with ECHILD and
    // turn a clean shell exit into an exit-1 teardown error. Prefer the
    // stashed raw status; fall back to `wait()` only if the arm never ran.
    let exit_code = if signal_shutdown || !shell_dead {
        match shell_status {
            Some(raw) => decode_wait_status(raw),
            None => wait_with_timeout(&mut child, Duration::from_secs(2)),
        }
    } else {
        match shell_status {
            Some(raw) => decode_wait_status(raw),
            None => match child.wait() {
                Ok(status) => status.code().unwrap_or(1),
                Err(e) if e.raw_os_error() == Some(libc::ECHILD) => {
                    tracing::warn!("shell reaped without stashed status: {e}");
                    1
                }
                Err(e) => return Err(e).context("failed to wait for shell process"),
            },
        }
    };

    Ok(exit_code)
}

/// Decode a raw `waitpid` status into a process exit code.
///
/// Consumes the status stashed by the SIGCHLD arm when it reaps the shell
/// before teardown runs. Normal exits propagate; signal deaths map to 1,
/// matching the `status.code().unwrap_or(1)` convention on the `wait()` path.
fn decode_wait_status(raw: libc::c_int) -> i32 {
    if libc::WIFEXITED(raw) {
        libc::WEXITSTATUS(raw)
    } else {
        1
    }
}

/// Poll `try_wait` until `deadline`, then `kill()` and re-poll with a bounded
/// reap deadline. Returns the shell's exit code, or a signal-style
/// `128 + SIGTERM = 143` if we had to kill it (or if the child is still alive
/// after the reap deadline).
///
/// Every wait path is bounded — no plain blocking `wait()` on the signal path,
/// because the shell can be stuck on an inherited PTY fd and hang forever.
fn wait_with_timeout(child: &mut std::process::Child, deadline: Duration) -> i32 {
    let poll_interval = Duration::from_millis(50);
    let reap_deadline = Duration::from_millis(500);
    let pid = child.id();

    if let Some(code) = poll_until(child, deadline, poll_interval) {
        return code;
    }

    if let Err(e) = child.kill() {
        tracing::warn!("failed to kill shell on signal shutdown: {e}");
    }

    if let Some(code) = poll_until(child, reap_deadline, poll_interval) {
        return code;
    }

    tracing::error!(
        "shell pid={} survived kill and {}ms reap deadline; proxy exiting with 143, process may be orphaned",
        pid,
        reap_deadline.as_millis()
    );
    143
}

fn poll_until(
    child: &mut std::process::Child,
    deadline: Duration,
    poll_interval: Duration,
) -> Option<i32> {
    let start = std::time::Instant::now();
    loop {
        match child.try_wait() {
            Ok(Some(status)) => return Some(status.code().unwrap_or(1)),
            Ok(None) => {
                if start.elapsed() >= deadline {
                    return None;
                }
                std::thread::sleep(poll_interval);
            }
            Err(e) => {
                tracing::warn!("try_wait failed: {e}");
                return None;
            }
        }
    }
}

#[derive(Debug, Default)]
struct PrivateOscFilter {
    state: PrivateOscFilterState,
}

#[derive(Debug, Default)]
enum PrivateOscFilterState {
    #[default]
    Normal,
    Esc,
    CodeAcc {
        acc: Vec<u8>,
    },
    Strip,
    StripEsc,
}

impl PrivateOscFilter {
    /// OSC codes considered Ghost-Complete-private. These are produced by
    /// `shell/termcmp.zsh` for the proxy's consumption only and MUST
    /// NOT reach the terminal. The proxy's `parser` dispatches these
    /// frames for state updates before this filter runs; the bytes themselves
    /// remain in the stream until this filter strips them so the terminal
    /// never sees them.
    ///
    /// 7770 is stripped defensively — the parser no longer consumes it,
    /// but stale shell integrations may still emit it. 7772 is the
    /// percent-encoded buffer report. 7771 is the prompt-boundary fallback (defined inline in
    /// `parser`'s performer and emitted by `shell/termcmp.zsh`; see
    /// `docs/ARCHITECTURE.md`). 7773 is the env snapshot (see
    /// `docs/ARCHITECTURE.md`). 7774 is the runtime diagnostic frame.
    const PRIVATE_CODES: &'static [&'static [u8]] = &[b"7770", b"7771", b"7772", b"7773", b"7774"];

    fn filter(&mut self, input: &[u8]) -> Vec<u8> {
        let mut out = Vec::with_capacity(input.len());

        for &byte in input {
            match self.state {
                PrivateOscFilterState::Normal => {
                    if byte == 0x1b {
                        self.state = PrivateOscFilterState::Esc;
                    } else {
                        out.push(byte);
                    }
                }
                PrivateOscFilterState::Esc => {
                    if byte == b']' {
                        self.state = PrivateOscFilterState::CodeAcc { acc: Vec::new() };
                    } else {
                        out.push(0x1b);
                        out.push(byte);
                        self.state = PrivateOscFilterState::Normal;
                    }
                }
                PrivateOscFilterState::CodeAcc { ref mut acc } => {
                    if byte.is_ascii_digit() {
                        if acc.len() >= 5 {
                            // Too long to be one of our codes; flush as non-private.
                            out.extend_from_slice(b"\x1b]");
                            out.extend_from_slice(acc);
                            out.push(byte);
                            self.state = PrivateOscFilterState::Normal;
                        } else {
                            acc.push(byte);
                        }
                    } else if byte == b';' || byte == 0x07 {
                        let is_private = Self::PRIVATE_CODES.contains(&acc.as_slice());
                        if is_private {
                            self.state = if byte == 0x07 {
                                PrivateOscFilterState::Normal
                            } else {
                                PrivateOscFilterState::Strip
                            };
                        } else {
                            // Non-private OSC: flush prefix and byte unchanged.
                            out.extend_from_slice(b"\x1b]");
                            out.extend_from_slice(acc);
                            out.push(byte);
                            self.state = PrivateOscFilterState::Normal;
                        }
                    } else if byte == 0x1b {
                        // ESC inside an OSC. If `acc` is a private code, this
                        // ESC begins an ST terminator (`ESC \`) for a private
                        // frame with no `;` payload (e.g. `\x1b]7773\x1b\\`):
                        // drop everything and let StripEsc consume the `\`.
                        // Otherwise it's a bare ESC in a non-private OSC —
                        // flush the prefix and re-enter Esc for the next byte.
                        if Self::PRIVATE_CODES.contains(&acc.as_slice()) {
                            self.state = PrivateOscFilterState::StripEsc;
                        } else {
                            out.extend_from_slice(b"\x1b]");
                            out.extend_from_slice(acc);
                            self.state = PrivateOscFilterState::Esc;
                        }
                    } else {
                        // Anything else: not a GC-private OSC.
                        out.extend_from_slice(b"\x1b]");
                        out.extend_from_slice(acc);
                        out.push(byte);
                        self.state = PrivateOscFilterState::Normal;
                    }
                }
                PrivateOscFilterState::Strip => {
                    if byte == 0x07 {
                        self.state = PrivateOscFilterState::Normal;
                    } else if byte == 0x1b {
                        self.state = PrivateOscFilterState::StripEsc;
                    }
                }
                PrivateOscFilterState::StripEsc => {
                    if byte == b'\\' {
                        self.state = PrivateOscFilterState::Normal;
                    } else if byte != 0x1b {
                        self.state = PrivateOscFilterState::Strip;
                    }
                }
            }
        }

        out
    }
}

/// What the dispatcher should do with a single suggestion-relevant action,
/// independent of timing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Action {
    /// Fire suggestions synchronously. Bypasses `debounce_suppressed` because
    /// the variant is only produced by paths that already cleared that gate —
    /// `has_pending_trigger=true` (returns Trigger before the suppression
    /// check) or `delay_ms == 0` (only reached when the suppression check
    /// returned false).
    Trigger,
    /// Notify the debounce loop; the loop re-checks suppression at fire time.
    Debounce,
}

/// Outcome of `buffer_dirty_action` — three-way split over the action axis.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BufferDirtyAction {
    /// Apply the action immediately; the display has caught up to the buffer report.
    Immediate(Action),
    /// Stash the action until the parser observes a display-changing byte;
    /// ensures popup geometry is computed against a current cursor.
    Defer(Action),
    /// Drop the buffer event (auto-trigger disabled, or debounce suppressed
    /// with no pending user-trigger to bypass it).
    Ignore,
}

fn buffer_dirty_action(
    has_pending_trigger: bool,
    delay_ms: u64,
    auto_trigger_enabled: bool,
    debounce_suppressed: bool,
    buffer_pending_display: bool,
) -> BufferDirtyAction {
    // Manual trigger (has_pending_trigger) takes precedence over the
    // auto_trigger gate. When auto_trigger is disabled, trigger_requested
    // can only be set by the explicit trigger key press in
    // process_key_hidden — the auto-trigger char path is gated there.
    if has_pending_trigger {
        return if buffer_pending_display {
            BufferDirtyAction::Defer(Action::Trigger)
        } else {
            BufferDirtyAction::Immediate(Action::Trigger)
        };
    }
    if !auto_trigger_enabled {
        return BufferDirtyAction::Ignore;
    }
    if debounce_suppressed {
        return BufferDirtyAction::Ignore;
    }
    if delay_ms == 0 {
        if buffer_pending_display {
            BufferDirtyAction::Defer(Action::Trigger)
        } else {
            BufferDirtyAction::Immediate(Action::Trigger)
        }
    } else if buffer_pending_display {
        BufferDirtyAction::Defer(Action::Debounce)
    } else {
        BufferDirtyAction::Immediate(Action::Debounce)
    }
}

/// Single-slot stash for a deferred `Action`. Encapsulates the three
/// invariants that the stdout task relies on:
///
/// 1. `stash` unconditionally overwrites — a newer buffer event always
///    reflects newer cursor geometry, so merging or keeping the old entry
///    would let stale geometry win.
/// 2. `resolve` always drains the slot when present, even when gating drops
///    the action — leaving an entry behind would let it fire on a later
///    redraw cycle that no longer matches the user's intent.
/// 3. The asymmetry between Trigger and Debounce on debounce-suppression is
///    documented on `resolve` — Trigger came from a code path that already
///    bypassed the suppression check, so re-checking here would lose the
///    invariant.
#[derive(Debug, Default)]
struct PendingTrigger(Option<Action>);

impl PendingTrigger {
    fn new() -> Self {
        Self(None)
    }

    /// Stash a deferred action. Logs at trace when an existing stash is
    /// overwritten so a developer can correlate "the popup didn't fire"
    /// with a defer-overwrites-defer race.
    fn stash(&mut self, action: Action) {
        if let Some(prior) = self.0 {
            tracing::trace!(?prior, new = ?action, "PendingTrigger: overwriting prior stash");
        } else {
            tracing::trace!(new = ?action, "PendingTrigger: stashing");
        }
        self.0 = Some(action);
    }

    fn is_pending(&self) -> bool {
        self.0.is_some()
    }

    /// Clear the slot if a fresher non-Defer action superseded it. Logs at
    /// trace so a Defer(Trigger)→Debounce/Ignore demotion is visible at
    /// `RUST_LOG=trace`.
    fn clear_for_supersede(&mut self, reason: &'static str) {
        if let Some(prior) = self.0.take() {
            tracing::trace!(?prior, reason, "PendingTrigger: clearing on supersede");
        }
    }

    /// Drain the slot if non-empty. Returns None when auto_trigger is
    /// disabled. Returns None for a stashed Debounce when debounce is
    /// suppressed; a stashed Trigger always survives (it originated from
    /// a path — `has_pending_trigger` or `delay_ms == 0` — that already
    /// bypasses `debounce_suppressed`, so re-checking would lose the
    /// user-explicit-trigger-bypasses-debounce invariant).
    fn resolve(&mut self, auto_trigger_enabled: bool, debounce_suppressed: bool) -> Option<Action> {
        let action = self.0.take()?;
        if !auto_trigger_enabled {
            tracing::trace!(?action, "PendingTrigger: dropped (auto_trigger disabled)");
            return None;
        }
        match action {
            Action::Trigger => {
                tracing::trace!("PendingTrigger: fired Trigger");
                Some(Action::Trigger)
            }
            Action::Debounce => {
                if debounce_suppressed {
                    tracing::trace!("PendingTrigger: dropped Debounce (suppressed)");
                    None
                } else {
                    tracing::trace!("PendingTrigger: fired Debounce");
                    Some(Action::Debounce)
                }
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum OverlayWriteOutcome {
    Empty,
    Written,
    Stale,
}

fn write_pty_or_shutdown(
    pty_writer: &mut dyn Write,
    bytes: &[u8],
    operation: &'static str,
) -> std::io::Result<()> {
    pty_writer
        .write_all(bytes)
        .and_then(|()| pty_writer.flush())
        .map_err(|e| {
            tracing::debug!(operation, "PTY write/flush failed: {e}");
            e
        })
}

/// Test-only helper: write overlay bytes straight to stdout through the
/// ownership gate. Production paths enqueue on [`OverlayWriter`] instead.
#[cfg(test)]
pub(crate) fn write_overlay_if_current(
    handler: &Arc<Mutex<InputHandler>>,
    ticket: OverlayWriteTicket,
    render_buf: &[u8],
) -> std::io::Result<OverlayWriteOutcome> {
    write_overlay_if_current_using(handler, ticket, render_buf, |buf| {
        let mut stdout = std::io::stdout().lock();
        stdout.write_all(buf).and_then(|()| stdout.flush())
    })
}

/// Secure-input transition cleanup: clear the parser command buffer so no
/// password bytes linger in buffer models, dismiss any visible popup,
/// invalidate in-flight async generations, and reset the keystroke input
/// model. Shared by Task B's stdout-read drain and the 100ms main-loop tick.
/// The tick path is load-bearing: a popup rendered while ECHO was on must be
/// cleared within a tick of `stty -echo` even though the echo-off reader
/// produces no stdout reads to drive Task B's drain (sudo/ssh/pinentry).
/// `dismiss()` no-ops when no popup is visible, so this is safe even when
/// echo was toggled without a popup. Returns false only on mutex poison or
/// overlay write failure (caller breaks its loop).
fn dismiss_for_secure_input(
    parser: &Arc<Mutex<TerminalParser>>,
    handler: &Arc<Mutex<InputHandler>>,
    overlay: &OverlaySender,
) -> bool {
    match parser.lock() {
        Ok(mut p) => p.state_mut().clear_command_buffer(),
        Err(e) => {
            tracing::warn!("parser mutex poisoned in secure_input clear: {e}");
            return false;
        }
    }
    let mut cleanup = Vec::new();
    let cleanup_ticket = {
        let mut h = match handler.lock() {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("handler mutex poisoned in secure_input: {e}");
                return false;
            }
        };
        h.dismiss(&mut cleanup);
        h.invalidate_inflight_generations();
        h.reset_input_model();
        h.overlay_write_ticket()
    };
    overlay.enqueue(cleanup_ticket, cleanup);
    true
}

fn write_overlay_if_current_using(
    handler: &Arc<Mutex<InputHandler>>,
    ticket: OverlayWriteTicket,
    render_buf: &[u8],
    write_render_buf: impl FnOnce(&[u8]) -> std::io::Result<()>,
) -> std::io::Result<OverlayWriteOutcome> {
    if render_buf.is_empty() {
        return Ok(OverlayWriteOutcome::Empty);
    }

    {
        let mut h = match handler.lock() {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("overlay write skipped (handler lock poisoned): {e}");
                return Err(std::io::Error::other(format!(
                    "handler lock poisoned during overlay write: {e}"
                )));
            }
        };
        if h.output_epoch() != ticket.epoch {
            tracing::trace!(
                render_epoch = ticket.epoch,
                current_epoch = h.output_epoch(),
                "dropping stale overlay render"
            );
            h.discard_overlay_ownership_after_stale_write(ticket);
            return Ok(OverlayWriteOutcome::Stale);
        }
        // Commit before the write: this keeps the invariant "pending render
        // implies not yet written", so any render that runs while the write is
        // blocked clears the in-flight layout instead of leaving stale pixels.
        // The write queue is FIFO, so those clear bytes always execute after
        // this write.
        h.commit_overlay_write(ticket);
        // Deliberately drop the guard before touching stdout: a blocked
        // terminal write must never hold the input handler hostage.
    }

    match write_render_buf(render_buf) {
        Ok(()) => Ok(OverlayWriteOutcome::Written),
        Err(e) => {
            tracing::debug!("overlay stdout write/flush failed: {e}");
            Err(e)
        }
    }
}

/// Bound on queued overlay writes. Cleanup bytes are small; a deep queue only
/// happens when the terminal stops draining.
const OVERLAY_QUEUE_CAP: usize = 256;

#[derive(Default)]
struct OverlayQueue {
    entries: std::collections::VecDeque<(OverlayWriteTicket, Vec<u8>)>,
    closed: bool,
}

/// Cloneable producer side of [`OverlayWriter`].
#[derive(Clone)]
pub(crate) struct OverlaySender {
    queue: Arc<(Mutex<OverlayQueue>, std::sync::Condvar)>,
}

impl OverlaySender {
    /// Enqueue bytes for the writer thread. Never blocks on I/O.
    ///
    /// When the queue is full the oldest *render* entry is evicted; cleanup
    /// entries are never dropped because losing them leaves stale popup
    /// pixels on screen. If only cleanup entries remain, the new entry is
    /// dropped.
    fn enqueue(&self, ticket: OverlayWriteTicket, buf: Vec<u8>) {
        if buf.is_empty() {
            return;
        }
        let (lock, cvar) = &*self.queue;
        let mut q = match lock.lock() {
            Ok(q) => q,
            Err(e) => {
                tracing::warn!("overlay queue mutex poisoned: {e}");
                return;
            }
        };
        if q.closed {
            return;
        }
        if q.entries.len() >= OVERLAY_QUEUE_CAP {
            if let Some(pos) = q
                .entries
                .iter()
                .position(|(ticket, _)| ticket.render_token.is_some())
            {
                q.entries.remove(pos);
            }
        }
        if q.entries.len() >= OVERLAY_QUEUE_CAP {
            tracing::debug!("overlay write queue full of cleanup bytes — dropping render");
            return;
        }
        q.entries.push_back((ticket, buf));
        cvar.notify_one();
    }

    /// Same result shape as [`write_overlay_if_current_using`] so existing
    /// call sites keep their error plumbing: the write happens on the writer
    /// thread, so this never returns an I/O error.
    pub(crate) fn enqueue_outcome(
        &self,
        ticket: OverlayWriteTicket,
        buf: Vec<u8>,
    ) -> std::io::Result<OverlayWriteOutcome> {
        self.enqueue(ticket, buf);
        Ok(OverlayWriteOutcome::Written)
    }

    /// Sender with no writer thread, for tests that only exercise enqueueing.
    #[cfg(test)]
    pub(crate) fn detached_for_test() -> Self {
        Self {
            queue: Arc::new((
                Mutex::new(OverlayQueue::default()),
                std::sync::Condvar::new(),
            )),
        }
    }
}

/// Owns the single thread that performs blocking overlay writes.
///
/// Producers hold [`OverlaySender`] clones and the thread owns the stdout
/// path, so a slow terminal write can neither hold the handler mutex nor stall
/// the input path.
struct OverlayWriter {
    sender: OverlaySender,
    handle: Option<std::thread::JoinHandle<()>>,
}

impl OverlayWriter {
    fn start(handler: Arc<Mutex<InputHandler>>) -> Self {
        let queue = Arc::new((
            Mutex::new(OverlayQueue::default()),
            std::sync::Condvar::new(),
        ));
        let sender = OverlaySender {
            queue: Arc::clone(&queue),
        };
        let handle = std::thread::Builder::new()
            .name("termcmp-overlay".into())
            .spawn(move || overlay_writer_loop(queue, handler))
            .expect("failed to spawn overlay writer thread");
        Self {
            sender,
            handle: Some(handle),
        }
    }

    fn sender(&self) -> OverlaySender {
        self.sender.clone()
    }

    /// Flush queued bytes and join the writer thread. Later enqueues are
    /// dropped; call after the rendering tasks have been stopped.
    fn shutdown(mut self) {
        {
            let (lock, cvar) = &*self.sender.queue;
            if let Ok(mut q) = lock.lock() {
                q.closed = true;
                cvar.notify_all();
            }
        }
        if let Some(handle) = self.handle.take() {
            if handle.join().is_err() {
                tracing::warn!("overlay writer thread panicked");
            }
        }
    }
}

fn overlay_writer_loop(
    queue: Arc<(Mutex<OverlayQueue>, std::sync::Condvar)>,
    handler: Arc<Mutex<InputHandler>>,
) {
    loop {
        let entry = {
            let (lock, cvar) = &*queue;
            let mut q = match lock.lock() {
                Ok(q) => q,
                Err(e) => {
                    tracing::warn!("overlay queue mutex poisoned; writer exiting: {e}");
                    return;
                }
            };
            loop {
                if let Some(entry) = q.entries.pop_front() {
                    break Some(entry);
                }
                if q.closed {
                    break None;
                }
                q = match cvar.wait(q) {
                    Ok(q) => q,
                    Err(e) => {
                        tracing::warn!("overlay queue condvar poisoned; writer exiting: {e}");
                        return;
                    }
                };
            }
        };
        let Some((ticket, buf)) = entry else { return };
        if let Err(e) = write_overlay_if_current_using(&handler, ticket, &buf, |bytes| {
            let mut stdout = std::io::stdout().lock();
            stdout.write_all(bytes).and_then(|()| stdout.flush())
        }) {
            tracing::debug!("overlay writer stdout write failed: {e}");
        }
    }
}

/// Resolve one AI feature (completion or ask) into an `LlmProvider`, or
/// `None` when disabled or misconfigured. `system_prompt` is only meaningful
/// for completion; ask ignores it (uses its own fixed prompt).
fn resolve_feature(
    providers: &std::collections::HashMap<String, config::AiProviderConfig>,
    feat: &dyn config::AiFeatureConfig,
    feature_name: &str,
    system_prompt: String,
    redact_secrets: bool,
) -> Option<std::sync::Arc<llm::LlmProvider>> {
    if !feat.enabled() {
        return None;
    }
    let pc = providers.get(feat.provider());
    let usable = pc.map(|p| !p.base_url.is_empty()).unwrap_or(false);
    if !usable {
        tracing::warn!(
            "ai.{feature_name}: provider '{}' missing/empty base_url — disabled",
            feat.provider()
        );
        return None;
    }
    let pc = pc.expect("provider config validated non-empty above");
    let model_cfg = pc.models.iter().find(|m| m.id == feat.model());
    let max_tokens = model_cfg
        .and_then(|m| m.max_tokens)
        .unwrap_or(feat.max_tokens());
    let api_format = match pc.api.as_str() {
        "openai-responses" => llm::ApiFormat::OpenAiResponses,
        _ => llm::ApiFormat::OpenAiChat,
    };
    let timeout = std::time::Duration::from_millis(feat.timeout_ms());
    let thinking_budget = (pc.thinking_budget != 0).then_some(pc.thinking_budget);
    let thinking = match feat.thinking() {
        config::AiThinking::On => llm::Thinking::On,
        config::AiThinking::Off => llm::Thinking::Off,
        config::AiThinking::Auto => llm::Thinking::Auto,
    };
    // Server-specific request fields (e.g. llama.cpp chat_template_kwargs).
    // toml::Value round-trips through serde into the wire JSON value.
    let extra_body: Option<serde_json::Value> = pc
        .extra_body
        .as_ref()
        .and_then(|v| serde_json::to_value(v).ok());
    match llm::LlmProvider::new(
        pc.base_url.clone(),
        pc.api_key.clone(),
        api_format,
        feat.model().to_string(),
        feat.provider().to_string(),
        timeout,
        feat.max_results(),
        max_tokens,
        thinking_budget,
        thinking,
        system_prompt,
        extra_body,
        redact_secrets,
    ) {
        Ok(provider) => Some(std::sync::Arc::new(provider)),
        Err(e) => {
            tracing::warn!("ai.{feature_name}: failed to build provider, disabling: {e}");
            None
        }
    }
}

/// Provider set built by [`build_providers`]: async providers (LLM +
/// shell-native) and the on-demand Ask AI provider.
type BuiltProviders = (
    Vec<std::sync::Arc<dyn suggest::AsyncProvider>>,
    Option<std::sync::Arc<llm::LlmProvider>>,
);

/// Build the provider set for a given config and shell: the inline LLM
/// completion providers plus the on-demand "Ask AI" provider, and the
/// shell-native completion providers. Shared by startup and the config
/// hot-reload path so a change to `[ai]` or `suggest.providers.shell_completions`
/// reconstructs the exact same providers. The two AI features are configured
/// independently via `[ai.completion]` and `[ai.ask]`.
pub(crate) fn build_providers(
    config: &config::TermcmpConfig,
    shell_kind: ShellKind,
) -> BuiltProviders {
    let mut providers: Vec<std::sync::Arc<dyn suggest::AsyncProvider>> = Vec::new();

    // Inline completion system prompt: user override from prompt.md, else built-in.
    let system_prompt = config::config_dir()
        .map(|d| d.join("prompt.md"))
        .filter(|p| p.is_file())
        .and_then(|p| std::fs::read_to_string(&p).ok())
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty())
        .unwrap_or_else(|| llm::default_system_prompt(config.ai.completion.max_results));

    if let Some(p) = resolve_feature(
        &config.ai.providers,
        &config.ai.completion,
        "completion",
        system_prompt,
        config.ai.redact_secrets,
    ) {
        providers.push(p);
    }
    // On-demand Ask AI provider (uses its own fixed prompt; system_prompt arg is ignored).
    let ask_ai_provider = resolve_feature(
        &config.ai.providers,
        &config.ai.ask,
        "ask",
        String::new(),
        config.ai.redact_secrets,
    );

    // Shell-native completion providers (pure live, no cache).
    if config.suggest.providers.shell_completions {
        match shell_kind {
            ShellKind::Fish => providers.push(std::sync::Arc::new(
                crate::shell_completion::FishCompletionProvider::new(config.suggest.max_results),
            )),
            ShellKind::Zsh => providers.push(std::sync::Arc::new(
                crate::shell_completion::ZshCompletionProvider::new(config.suggest.max_results),
            )),
            ShellKind::Bash => providers.push(std::sync::Arc::new(
                crate::shell_completion::BashCompletionProvider::new(config.suggest.max_results),
            )),
            _ => {}
        }
    }

    (providers, ask_ai_provider)
}
/// Run the on-demand "Ask AI" request off the stdin thread and inject the
/// response into the terminal prompt. Never auto-executes: the user reviews
/// the filled buffer and presses Enter themselves.
fn spawn_ask_ai(
    handler: &Arc<Mutex<InputHandler>>,
    parser: &Arc<Mutex<TerminalParser>>,
    pty_writer: Arc<Mutex<Box<dyn Write + Send>>>,
) {
    // Snapshot provider + question under the locks, then release before await.
    let (provider, question, cwd) = {
        let provider = match handler.lock() {
            Ok(h) => h.ask_ai_provider(),
            Err(_) => None,
        };
        let (question, cwd) = match parser.lock() {
            Ok(p) => {
                let st = p.state();
                (
                    st.command_buffer().unwrap_or("").to_string(),
                    st.cwd()
                        .cloned()
                        .unwrap_or_else(|| std::path::PathBuf::from(".")),
                )
            }
            Err(_) => (String::new(), std::path::PathBuf::from(".")),
        };
        (provider, question, cwd)
    };
    let Some(provider) = provider else { return };
    // Show the loading spinner in the popup's indicator row.
    if let Ok(mut h) = handler.lock() {
        h.begin_ask_ai_loading();
    }

    let handler = Arc::clone(handler);
    let parser = Arc::clone(parser);
    tokio::spawn(async move {
        let response = provider.ask_ai(&question, &cwd).await;
        let mut stdout_buf = Vec::new();
        let forward = {
            let mut h = match handler.lock() {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("ask_ai: handler poisoned: {e}");
                    return;
                }
            };
            h.finish_ask_ai(&mut stdout_buf); // dismiss popup -> cleanup bytes
            h.ask_ai_forward_bytes(&parser, &response)
        };
        // 1) clear the popup, 2) replace the buffer (no trailing 0x0D — never auto-run).
        // Both writes go through spawn_blocking so the stdout/pty locks are
        // taken on the blocking pool, not this async worker.
        if !stdout_buf.is_empty() {
            let res = tokio::task::spawn_blocking(move || {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(&stdout_buf).and_then(|()| stdout.flush())
            })
            .await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::debug!("ask-ai stdout cleanup write failed: {e}"),
                Err(e) => tracing::debug!("ask-ai stdout cleanup task failed: {e}"),
            }
        }
        if !forward.is_empty() {
            let res = tokio::task::spawn_blocking(move || {
                let mut w = match pty_writer.lock() {
                    Ok(w) => w,
                    Err(e) => {
                        tracing::warn!("pty_writer mutex poisoned in ask-ai: {e}");
                        return;
                    }
                };
                if let Err(e) = w.write_all(&forward).and_then(|()| w.flush()) {
                    tracing::warn!("ask-ai PTY write failed: {e}");
                }
            })
            .await;
            if let Err(e) = res {
                tracing::warn!("ask-ai PTY write task failed: {e}");
            }
        }
    });
}
/// Inject a provider action command into the terminal prompt, replacing the
/// typed prefix. Synchronous (no LLM to await) but writes on `spawn_blocking`
/// to keep the locks off the async worker.
fn spawn_provider_action(
    handler: &Arc<Mutex<InputHandler>>,
    parser: &Arc<Mutex<TerminalParser>>,
    pty_writer: Arc<Mutex<Box<dyn Write + Send>>>,
    command: String,
    execute: bool,
) {
    // 1. Dismiss popup + collect overlay-cleanup bytes.
    let mut stdout_buf = Vec::new();
    if let Ok(mut h) = handler.lock() {
        h.dismiss(&mut stdout_buf);
    }
    // 2. Compute forward bytes (buffer replace + command + optional \r).
    let forward = match handler.lock() {
        Ok(h) => h.provider_action_forward_bytes(parser, &command, execute),
        Err(_) => Vec::new(),
    };
    tokio::spawn(async move {
        if !stdout_buf.is_empty() {
            let res = tokio::task::spawn_blocking(move || {
                let mut stdout = std::io::stdout().lock();
                stdout.write_all(&stdout_buf).and_then(|()| stdout.flush())
            })
            .await;
            match res {
                Ok(Ok(())) => {}
                Ok(Err(e)) => tracing::debug!("provider action stdout cleanup write failed: {e}"),
                Err(e) => tracing::debug!("provider action stdout cleanup task failed: {e}"),
            }
        }
        if !forward.is_empty() {
            let res = tokio::task::spawn_blocking(move || {
                let mut w = match pty_writer.lock() {
                    Ok(w) => w,
                    Err(e) => {
                        tracing::warn!("pty_writer mutex poisoned in provider action: {e}");
                        return;
                    }
                };
                if let Err(e) = w.write_all(&forward).and_then(|()| w.flush()) {
                    tracing::warn!("provider action PTY write failed: {e}");
                }
            })
            .await;
            if let Err(e) = res {
                tracing::warn!("provider action PTY write task failed: {e}");
            }
        }
    });
}

/// Debounce loop: waits for buffer-change notifications, resets a timer on each
/// new notification, and fires suggestions once the timer expires (typing pause).
async fn debounce_loop(
    notify: Arc<Notify>,
    handler: Arc<Mutex<InputHandler>>,
    parser: Arc<Mutex<TerminalParser>>,
    delay_ms: Arc<std::sync::atomic::AtomicU64>,
    overlay: OverlaySender,
    immediate: Arc<Notify>,
) {
    loop {
        // Re-read the debounce window each cycle so a config change to
        // `trigger.delay_ms` takes effect without restarting this task.
        let delay =
            std::time::Duration::from_millis(delay_ms.load(std::sync::atomic::Ordering::Relaxed));
        // Wait for the first buffer change, but never park past an immediate
        // request: a manual trigger on an unchanged buffer or a CWD/env change
        // may arrive with no buffer change to wake us.
        let mut immediate_fired = false;
        tokio::select! {
            _ = notify.notified() => {}
            _ = immediate.notified() => {
                immediate_fired = true;
            }
        }

        // Debounce: reset timer on every new notification. An immediate
        // request (manual trigger, CWD/env change) skips the remaining wait.
        if !immediate_fired {
            loop {
                tokio::select! {
                    _ = notify.notified() => {
                        continue;
                    }
                    _ = immediate.notified() => {
                        immediate_fired = true;
                        break;
                    }
                    _ = tokio::time::sleep(delay) => break,
                }
            }
        }

        // Phase 1: snapshot under the handler lock, compute off-lock, apply
        // under the lock again. No suggestion work ever runs while holding it.
        let (begin, render_ticket) = {
            let mut h = match handler.lock() {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("debounce skipped (handler lock poisoned): {e}");
                    continue;
                }
            };
            if h.is_debounce_suppressed() && !immediate_fired {
                continue;
            }
            let manual = h.take_manual_trigger_stashed();
            if !h.auto_trigger_enabled() && !manual {
                continue;
            }
            let begin = h.begin_trigger(&parser);
            (begin, h.overlay_write_ticket())
        };
        overlay.enqueue(render_ticket, begin.render);
        let Some(job) = begin.job else {
            continue;
        };

        // Sync suggestion work (shell queries, filesystem scans, context
        // assembly) runs on the blocking pool with no locks held.
        let job_for_apply = job.clone();
        let computed = match tokio::task::spawn_blocking(move || compute_trigger(&job)).await {
            Ok(computed) => computed,
            Err(e) => {
                tracing::warn!("trigger compute task failed: {e}");
                continue;
            }
        };

        let mut render_buf = Vec::new();
        let (prepared, render_ticket) = {
            let mut h = match handler.lock() {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("debounce apply skipped (handler lock poisoned): {e}");
                    continue;
                }
            };
            let prepared =
                h.finish_trigger(&parser, &job_for_apply, computed, &mut render_buf, true);
            (prepared, h.overlay_write_ticket())
        };
        overlay.enqueue(render_ticket, render_buf);

        // Phase 2 (only when blocking): await the generator outside the lock,
        // then re-acquire the lock to merge and repaint.
        if let TriggerPrepared::NeedsBlock {
            mut rx,
            sync_suggestions,
            block_ms,
            cursor_row,
            cursor_col,
            screen_rows,
            screen_cols,
            fingerprint,
            current_word,
        } = prepared
        {
            let timeout_dur = Duration::from_millis(block_ms);
            // Three-way race:
            // 1. Generator completes within the block window → merge + single paint.
            // 2. Timeout fires → restore rx, paint sync-only, dynamic_merge_loop
            //    delivers result when generator finishes later.
            // 3. New keystroke arrives (debounce notify) → abort the wait entirely.
            //    The outer debounce loop will re-fire trigger for the new buffer
            //    and overwrite `dynamic_rx` anyway, so we simply drop rx here.
            let (maybe_async, rx_after_recv, rx_on_timeout) = tokio::select! {
                maybe_result = rx.recv() => {
                    // Generator completed within the window (or sent empty).
                    (maybe_result, Some(rx), None)
                }
                _ = tokio::time::sleep(timeout_dur) => {
                    // Timeout: restore rx so dynamic_merge_loop can merge later.
                    (None, None, Some(rx))
                }
                _ = notify.notified() => {
                    // Keystroke supersedes. Abort the orphaned generator
                    // task (its results would land in a None rx and be
                    // silently discarded), then re-arm the notify so the
                    // outer loop re-fires immediately against the fresh
                    // buffer instead of waiting for the next keystroke.
                    drop(rx);
                    match handler.lock() {
                        Ok(mut h) => h.abort_dynamic_task_and_clear_ctx(),
                        Err(e) => tracing::warn!(
                            "handler mutex poisoned during keystroke-cancel cleanup: {e}"
                        ),
                    }
                    notify.notify_one();
                    continue;
                }
            };

            let mut render_buf2 = Vec::new();
            let render_ticket2 = {
                let mut h = match handler.lock() {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!(
                            "debounce apply_block_result skipped (handler lock poisoned): {e}"
                        );
                        continue;
                    }
                };
                h.apply_block_result(
                    &parser,
                    &mut render_buf2,
                    maybe_async,
                    rx_after_recv,
                    rx_on_timeout,
                    sync_suggestions,
                    cursor_row,
                    cursor_col,
                    screen_rows,
                    screen_cols,
                    fingerprint,
                    &current_word,
                );
                h.overlay_write_ticket()
            };
            overlay.enqueue(render_ticket2, render_buf2);
        }
    }
}

/// Dynamic merge loop: awaits notification from script generator tasks and
/// merges results into the popup. This ensures dynamic results render even
/// when the shell is idle (no PTY output flowing through Task B).
async fn dynamic_merge_loop(
    notify: Arc<Notify>,
    handler: Arc<Mutex<InputHandler>>,
    parser: Arc<Mutex<TerminalParser>>,
    overlay: OverlaySender,
) {
    loop {
        notify.notified().await;
        let mut render_buf = Vec::new();
        let render_ticket = {
            let mut h = match handler.lock() {
                Ok(h) => h,
                Err(e) => {
                    tracing::warn!("dynamic merge skipped (handler lock poisoned): {e}");
                    continue;
                }
            };
            h.try_merge_dynamic(&parser, &mut render_buf);
            h.overlay_write_ticket()
        };
        overlay.enqueue(render_ticket, render_buf);
    }
}

/// Background loop that wakes when the detail-box debounce window expires
/// and re-renders the popup so the box catches up to the settled selection.
///
/// Mirrors `dynamic_merge_loop`/`feedback_tick_loop`: notify-driven, locks
/// the handler briefly to render into a buffer, then writes through the
/// overlay-ownership ticket so a stale render is dropped instead of
/// overwriting fresh output.
async fn detail_redraw_loop(
    notify: Arc<Notify>,
    handler: Arc<Mutex<InputHandler>>,
    parser: Arc<Mutex<TerminalParser>>,
    overlay: OverlaySender,
) {
    loop {
        notify.notified().await;
        let handler = Arc::clone(&handler);
        let parser = Arc::clone(&parser);
        let res =
            tokio::task::spawn_blocking(move || detail_redraw_render(&handler, &parser)).await;
        match res {
            Ok(Some((ticket, buf))) => overlay.enqueue(ticket, buf),
            Ok(None) => {}
            Err(e) => {
                tracing::debug!("detail redraw task failed: {e}");
                break;
            }
        }
    }
}

/// Wait for match-mode flash arming, sleep to the deadline, then re-render
/// so the key-hint footer reverts from the mode label to the normal hint.
async fn mode_flash_loop(
    notify: Arc<Notify>,
    handler: Arc<Mutex<InputHandler>>,
    parser: Arc<Mutex<TerminalParser>>,
    overlay: OverlaySender,
) {
    loop {
        notify.notified().await;
        let deadline = {
            let Ok(h) = handler.lock() else { return };
            h.mode_flash_deadline()
        };
        if let Some(deadline) = deadline {
            let now = Instant::now();
            if deadline > now {
                tokio::time::sleep(deadline - now).await;
            }
            let expired = {
                let Ok(mut h) = handler.lock() else { return };
                if h.mode_flash_deadline().is_some_and(|d| Instant::now() >= d) {
                    h.clear_mode_flash();
                    true
                } else {
                    false
                }
            };
            if expired {
                let handler = Arc::clone(&handler);
                let parser = Arc::clone(&parser);
                let res =
                    tokio::task::spawn_blocking(move || flash_expiry_render(&handler, &parser))
                        .await;
                match res {
                    Ok(Some((ticket, buf))) => overlay.enqueue(ticket, buf),
                    Ok(None) => {}
                    Err(e) => tracing::warn!("mode flash task failed: {e}"),
                }
            }
        }
    }
}

/// Render the detail-box redraw under the handler lock, returning the overlay
/// ticket and bytes for the writer thread (or `None` when nothing rendered).
fn detail_redraw_render(
    handler: &Arc<Mutex<InputHandler>>,
    parser: &Arc<Mutex<TerminalParser>>,
) -> Option<(OverlayWriteTicket, Vec<u8>)> {
    let mut buf: Vec<u8> = Vec::new();
    let render_ticket = {
        let mut h = match handler.lock() {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("detail redraw skipped (handler lock poisoned): {e}");
                return None;
            }
        };
        h.clear_detail_debounce_pending();
        // Only re-render when a popup is actually visible. The notify could
        // fire for a debounce timer that started on a now-dismissed popup;
        // render_for_detail_redraw is a no-op in that case.
        h.render_for_detail_redraw(parser, &mut buf);
        h.overlay_write_ticket()
    };
    (!buf.is_empty()).then_some((render_ticket, buf))
}

/// Render the flash-expiry repaint (footer revert) under the handler lock.
fn flash_expiry_render(
    handler: &Arc<Mutex<InputHandler>>,
    parser: &Arc<Mutex<TerminalParser>>,
) -> Option<(OverlayWriteTicket, Vec<u8>)> {
    let mut buf: Vec<u8> = Vec::new();
    let render_ticket = {
        let mut h = match handler.lock() {
            Ok(h) => h,
            Err(e) => {
                tracing::warn!("flash expiry redraw skipped (handler lock poisoned): {e}");
                return None;
            }
        };
        h.render_for_flash_expiry(parser, &mut buf);
        h.overlay_write_ticket()
    };
    (!buf.is_empty()).then_some((render_ticket, buf))
}

#[cfg(test)]
fn detail_redraw_iteration_to_writer(
    handler: &Arc<Mutex<InputHandler>>,
    parser: &Arc<Mutex<TerminalParser>>,
    writer: &mut dyn Write,
) -> std::io::Result<OverlayWriteOutcome> {
    match detail_redraw_render(handler, parser) {
        Some((ticket, buf)) => write_overlay_if_current_using(handler, ticket, &buf, |bytes| {
            writer.write_all(bytes).and_then(|()| writer.flush())
        }),
        None => Ok(OverlayWriteOutcome::Empty),
    }
}

async fn feedback_tick_loop(
    notify: Arc<Notify>,
    handler: Arc<Mutex<InputHandler>>,
    overlay: OverlaySender,
) {
    loop {
        notify.notified().await;
        let mut next_ms: u64 = 0;
        loop {
            if next_ms > 0 {
                tokio::time::sleep(Duration::from_millis(next_ms)).await;
            }
            let mut render_buf: Vec<u8> = Vec::new();
            let (keep_running, render_ticket) = {
                let mut h = match handler.lock() {
                    Ok(h) => h,
                    Err(e) => {
                        tracing::warn!("feedback tick skipped (handler lock poisoned): {e}");
                        break;
                    }
                };
                // Never paint feedback over a password prompt. The published
                // parser flag is stale while ECHO is off (Task B only updates
                // it on stdout reads, and a secure reader produces none), so
                // poll the kernel directly. Bash's async completion lane reaches
                // Empty/Loading feedback even for a `stty -echo; read` line.
                if h.inner_secure_input() {
                    break;
                }
                let keep_running = if h.feedback_kind().is_loading() {
                    h.render_indicator_only(&mut render_buf);
                    next_ms = 80;
                    true
                } else if h.clear_expired_feedback(&mut render_buf) {
                    next_ms = 200;
                    false
                } else {
                    next_ms = 200;
                    h.feedback_kind().since().is_some()
                };
                (keep_running, h.overlay_write_ticket())
            };
            overlay.enqueue(render_ticket, render_buf);
            if !keep_running {
                break;
            }
        }
    }
}

/// Resolve the spawn topology for this session.
///
/// Isolated is the default everywhere: the inner shell gets its own session +
/// controlling terminal, so `/dev/tty` readers (sudo/ssh/git/pinentry) use the
/// inner PTY and the proxy stays the only reader of the outer tty.
///
/// An explicit `agent_tracking` wins in every terminal: `true` mirrors the
/// foreground pgrp onto the outer tty (multiplexer agent discovery sees the
/// foreground agent, at the cost of `/dev/tty` readers contending with the
/// proxy); `false` isolates. The legacy inverted `session_isolation` alias
/// applies when `agent_tracking` is unset. With both unset the default is
/// isolation everywhere, including tmux/herdr/tuios/rex/workmux.
fn effective_isolation(exp: &config::ExperimentalConfig) -> bool {
    if let (Some(tracking), Some(isolation)) = (exp.agent_tracking, exp.session_isolation) {
        if tracking == isolation {
            tracing::warn!(
                "experimental: agent_tracking = {tracking} conflicts with session_isolation = {isolation} — agent_tracking wins ({} topology)",
                if tracking { "mirror" } else { "isolated" }
            );
        }
    }
    let tracking = match (exp.agent_tracking, exp.session_isolation) {
        (Some(tracking), _) => tracking,
        (None, Some(isolation)) => !isolation,
        (None, None) => false,
    };
    !tracking
}

/// Outcome of dispatching a CPR response back through the proxy. Pure
/// transformation over `TerminalState` — extracted from Task A so the
/// FIFO ordering invariant can be unit-tested without spawning the
/// full proxy. Both `ForwardToPty` and `DropEmpty` carry the
/// coordinates so the caller can re-encode and write to the PTY; the
/// only difference is whether the empty-queue case warrants a warn.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CprAction {
    SyncOurs(u16, u16),
    ForwardToPty(u16, u16),
    DropEmpty(u16, u16),
}

fn dispatch_cpr_response(state: &mut parser::TerminalState, row: u16, col: u16) -> CprAction {
    match state.claim_next_cpr() {
        Some(CprOwner::Ours) => CprAction::SyncOurs(row, col),
        Some(CprOwner::Shell) => CprAction::ForwardToPty(row, col),
        None => CprAction::DropEmpty(row, col),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::input::KeyEvent;
    use config::{DescriptionBoxMode, ExperimentalConfig};
    use suggest::{Suggestion, SuggestionKind, SuggestionSource};

    #[test]
    fn test_isolation_defaults_to_isolated() {
        let default = ExperimentalConfig::default();
        // Unset isolates everywhere, multiplexers included: /dev/tty readers
        // need the inner controlling terminal, and agent tracking is opt-in.
        assert!(effective_isolation(&default));

        // Explicit agent_tracking wins over the default.
        let tracking = ExperimentalConfig {
            agent_tracking: Some(true),
            ..Default::default()
        };
        assert!(!effective_isolation(&tracking));
        let isolating = ExperimentalConfig {
            agent_tracking: Some(false),
            ..Default::default()
        };
        assert!(effective_isolation(&isolating));

        // Legacy alias is inverted: false == tracking true, true == isolate.
        let alias_tracking = ExperimentalConfig {
            session_isolation: Some(false),
            ..Default::default()
        };
        assert!(!effective_isolation(&alias_tracking));
        let alias_isolating = ExperimentalConfig {
            session_isolation: Some(true),
            ..Default::default()
        };
        assert!(effective_isolation(&alias_isolating));

        // Conflict: agent_tracking wins (with a logged warning).
        let conflict = ExperimentalConfig {
            agent_tracking: Some(true),
            session_isolation: Some(true),
            ..Default::default()
        };
        assert!(!effective_isolation(&conflict));
    }

    #[test]
    fn shell_owns_foreground_tracks_tty_pgrp() {
        let (master, slave) = open_pty_pair().expect("open pty");
        let mut child = spawn_shell_with_pty(OsStr::new("/bin/sh"), &[], slave.as_raw_fd(), true)
            .expect("spawn shell on pty");
        drop(slave);
        let fd = master.as_raw_fd();
        let pgid = child.id() as libc::pid_t;
        assert!(
            shell_owns_foreground(fd, fd, pgid, true),
            "the shell's own pgrp must count as owning the tty"
        );
        assert!(
            !shell_owns_foreground(fd, fd, pgid + 1, true),
            "a different foreground pgrp means a job owns the tty"
        );
        let _ = child.kill();
        let _ = child.wait();
    }

    #[test]
    fn raw_transition_clears_shell_cprs_and_keeps_ours() {
        // The parsed→raw transition retires Shell entries from the previous
        // foreground app but keeps in-flight Ours requests: their responses
        // still belong to the proxy and must be consumed, not forwarded.
        let mut state = parser::TerminalState::new(24, 80);
        state.enqueue_cpr(CprOwner::Shell);
        state.enqueue_cpr(CprOwner::Ours);
        state.clear_shell_cprs();
        assert_eq!(state.cpr_queue_len(), 1);
        assert_eq!(state.claim_next_cpr(), Some(CprOwner::Ours));
    }

    #[test]
    fn overlay_write_releases_handler_lock_before_io() {
        let handler = Arc::new(Mutex::new(
            InputHandler::new(terminal::TerminalProfile::for_ghostty(), ShellKind::Other)
                .expect("handler"),
        ));
        let ticket = handler.lock().expect("handler").overlay_write_ticket();
        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let handler_for_write = Arc::clone(&handler);
        let writer = std::thread::spawn(move || {
            write_overlay_if_current_using(&handler_for_write, ticket, b"overlay", |_| {
                started_tx.send(()).expect("signal started");
                release_rx.recv().expect("wait for release");
                Ok(())
            })
        });
        started_rx.recv().expect("write started");
        // A blocked stdout write must not hold the handler lock.
        let guard = handler
            .lock()
            .expect("handler lock must be free during the overlay write");
        drop(guard);
        release_tx.send(()).expect("release write");
        let outcome = writer.join().expect("writer thread");
        assert!(
            matches!(outcome, Ok(OverlayWriteOutcome::Written)),
            "expected a committed write, got {outcome:?}"
        );
    }

    #[test]
    fn overlay_write_commits_layout_before_io() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();
        let handler = Arc::new(Mutex::new(
            InputHandler::new(terminal::TerminalProfile::for_ghostty(), ShellKind::Other)
                .expect("handler"),
        ));
        let parser = parser_with_buffer("git ");
        let (ticket, render_buf) = {
            let mut h = handler.lock().expect("handler");
            let mut render_buf = Vec::new();
            h.trigger(&parser, &mut render_buf);
            assert!(
                !render_buf.is_empty(),
                "setup: trigger should render a popup"
            );
            let ticket = h.overlay_write_ticket();
            assert!(
                ticket.render_token.is_some(),
                "setup: the rendered popup must leave a pending render token"
            );
            (ticket, render_buf)
        };

        let (started_tx, started_rx) = std::sync::mpsc::channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel();
        let handler_for_write = Arc::clone(&handler);
        let writer = std::thread::spawn(move || {
            write_overlay_if_current_using(&handler_for_write, ticket, &render_buf, |_| {
                started_tx.send(()).expect("signal started");
                release_rx.recv().expect("wait for release");
                Ok(())
            })
        });
        started_rx.recv().expect("write started");
        // The layout must be committed before the (blocked) I/O runs, so a
        // render racing the write finds no pending render to leave stale.
        assert!(
            handler
                .lock()
                .expect("handler")
                .overlay_write_ticket()
                .render_token
                .is_none(),
            "layout must be committed before the overlay bytes are written"
        );
        release_tx.send(()).expect("release write");
        let outcome = writer.join().expect("writer thread");
        assert!(
            matches!(outcome, Ok(OverlayWriteOutcome::Written)),
            "expected a committed write, got {outcome:?}"
        );
    }

    #[test]
    fn private_osc_filter_strips_shell_env_frames() {
        let mut filter = PrivateOscFilter::default();

        let out = filter.filter(b"before\x1b]7773;AWS_PROFILE%3Ddev%00SECRET%3Dx\x07after");

        assert_eq!(out, b"beforeafter");
    }

    #[test]
    fn private_osc_filter_preserves_other_osc_frames() {
        let mut filter = PrivateOscFilter::default();

        // OSC 7 (CWD) is non-private and must pass through unchanged.
        let input = b"before\x1b]7;file:///tmp/work\x07after";
        let out = filter.filter(input);

        assert_eq!(out, input);
    }

    #[test]
    fn private_osc_filter_strips_shell_env_frames_across_chunks() {
        let mut filter = PrivateOscFilter::default();

        let first = filter.filter(b"before\x1b]777");
        let second = filter.filter(b"3;AWS_PROFILE%3Ddev");
        let third = filter.filter(b"%00SECRET%3Dx\x07after");

        assert_eq!(first, b"before");
        assert!(second.is_empty());
        assert_eq!(third, b"after");
    }

    #[test]
    fn private_osc_filter_strips_osc_7770() {
        // Defense-in-depth: the parser no longer consumes 7770; the filter
        // still strips stray frames from stale integrations.
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7770;git checkout\x07hello";
        assert_eq!(f.filter(input), b"hello");
    }

    #[test]
    fn private_osc_filter_strips_osc_7771() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7771;A\x07prompt";
        assert_eq!(f.filter(input), b"prompt");
    }

    #[test]
    fn private_osc_filter_strips_osc_7772() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7772;0;buffer\x07tail";
        assert_eq!(f.filter(input), b"tail");
    }

    #[test]
    fn private_osc_filter_still_strips_osc_7773() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7773;PATH%3D%2Fbin%00\x07rest";
        assert_eq!(f.filter(input), b"rest");
    }

    #[test]
    fn private_osc_filter_strips_osc_7774_env_truncated() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7774;env_truncated;65536\x07tail";
        assert_eq!(f.filter(input), b"tail");
    }

    #[test]
    fn private_osc_filter_strips_osc_7774_zle_hook_disabled() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7774;zle_hook_disabled;completion%3Afoo\x07tail";
        assert_eq!(f.filter(input), b"tail");
    }

    #[test]
    fn private_osc_filter_preserves_osc_7_cwd() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7;file:///tmp\x07tail";
        // Non-GC-private OSC must pass through.
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_preserves_osc_133() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]133;A\x07tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_preserves_osc_633_vscode() {
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]633;A\x07tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_strips_st_terminated_private_frame_without_semicolon() {
        // Regression: vte parses `\x1b]7773\x1b\\` as a complete OSC 7773
        // terminated by ST with no `;`. The filter must strip it entirely
        // rather than leaking the `\x1b]7773` prefix to the terminal.
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]7773\x1b\\rest";
        assert_eq!(f.filter(input), b"rest");
    }

    #[test]
    fn private_osc_filter_strips_st_terminated_private_frame_across_chunks() {
        let mut f = PrivateOscFilter::default();
        let first = f.filter(b"\x1b]7773;da");
        let second = f.filter(b"ta\x1b\\rest");
        assert!(first.is_empty());
        assert_eq!(second, b"rest");
    }

    #[test]
    fn private_osc_filter_preserves_osc8_hyperlink_with_multiple_semicolons() {
        // OSC 8 hyperlinks carry multiple `;` in the payload; a non-private
        // code must pass through unchanged regardless of payload structure.
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]8;;https://example.com\x07tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_preserves_osc_code_that_is_prefix_of_private_code() {
        // `777` is a prefix of `7770`-`7774` but is not itself private.
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]777;x\x07tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_preserves_st_terminated_non_private_frame() {
        // Regression: the `byte == 0x1b` branch in `CodeAcc` must flush the
        // prefix and re-enter `Esc` (not `StripEsc`) when `acc` is not a
        // private code. A regression that always entered `StripEsc` here
        // would silently swallow legitimate OSC 133 ST-terminated frames.
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]133\x1b\\tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn private_osc_filter_passes_long_six_digit_osc_through_unchanged() {
        // Pin that long OSC codes pass through unchanged so a 6+ digit input
        // is never silently consumed — the filter must only intercept the
        // known private 4-digit `777x` band.
        let mut f = PrivateOscFilter::default();
        let input = b"\x1b]123456;x\x07tail";
        assert_eq!(f.filter(input), &input[..]);
    }

    #[test]
    fn buffer_dirty_action_triggers_immediately_when_delay_zero_and_display_caught_up() {
        // OSC + redraw landed in same batch → buffer_pending_display=false
        assert_eq!(
            buffer_dirty_action(false, 0, true, false, false),
            BufferDirtyAction::Immediate(Action::Trigger)
        );
    }

    #[test]
    fn buffer_dirty_action_defers_when_delay_zero_and_display_pending() {
        // OSC arrived alone, redraw hasn't been processed yet
        assert_eq!(
            buffer_dirty_action(false, 0, true, false, true),
            BufferDirtyAction::Defer(Action::Trigger)
        );
    }

    #[test]
    fn buffer_dirty_action_ignores_when_auto_trigger_disabled_no_pending() {
        // Without a pending manual trigger, auto_disabled must dominate every
        // combination — guards against a future refactor that hoists the
        // auto-disabled check below the debounce/delay branches.
        for pending in [false, true] {
            for delay_ms in [0u64, 150] {
                for suppressed in [false, true] {
                    assert_eq!(
                        buffer_dirty_action(false, delay_ms, false, suppressed, pending),
                        BufferDirtyAction::Ignore,
                        "auto-disabled must dominate (delay_ms={delay_ms}, \
                         suppressed={suppressed}, pending_display={pending})"
                    );
                }
            }
        }
    }

    #[test]
    fn buffer_dirty_action_manual_trigger_bypasses_auto_disabled() {
        // A pending manual trigger (has_pending_trigger=true) must fire even
        // when auto_trigger is disabled. This is the fish manual-trigger path:
        // the trigger key sets trigger_requested, the buffer is pending
        // display, so the action defers; the stdout task then resolves it via
        // take_manual_trigger_stashed. Regression: previously the auto_disabled
        // check ran first and returned Ignore, dropping the manual trigger.
        for pending in [false, true] {
            for delay_ms in [0u64, 150] {
                for suppressed in [false, true] {
                    let expected = if pending {
                        BufferDirtyAction::Defer(Action::Trigger)
                    } else {
                        BufferDirtyAction::Immediate(Action::Trigger)
                    };
                    assert_eq!(
                        buffer_dirty_action(true, delay_ms, false, suppressed, pending),
                        expected,
                        "manual trigger must bypass auto-disabled \
                         (delay_ms={delay_ms}, suppressed={suppressed}, \
                         pending_display={pending})"
                    );
                }
            }
        }
    }

    #[test]
    fn buffer_dirty_action_ignores_when_debounce_suppressed_and_no_pending_trigger() {
        // Exhaustive over delay_ms × buffer_pending_display. The early
        // `if debounce_suppressed { return Ignore }` returns regardless of
        // delay_ms; iterating both cells guards against a future refactor that
        // hoists the delay_ms != 0 branch above the suppression check and
        // silently flips delay_ms=150 to Defer/Immediate(Debounce).
        for delay_ms in [0u64, 150] {
            for pending in [false, true] {
                assert_eq!(
                    buffer_dirty_action(false, delay_ms, true, true, pending),
                    BufferDirtyAction::Ignore,
                    "suppressed must dominate (delay_ms={delay_ms}, pending_display={pending})"
                );
            }
        }
    }

    #[test]
    fn buffer_dirty_action_debounces_when_delay_positive_and_display_caught_up() {
        assert_eq!(
            buffer_dirty_action(false, 150, true, false, false),
            BufferDirtyAction::Immediate(Action::Debounce)
        );
    }

    #[test]
    fn buffer_dirty_action_defers_to_debounce_when_delay_positive_and_display_pending() {
        assert_eq!(
            buffer_dirty_action(false, 150, true, false, true),
            BufferDirtyAction::Defer(Action::Debounce)
        );
    }

    #[test]
    fn buffer_dirty_action_prefers_pending_trigger_when_display_caught_up() {
        // Pending trigger from input handler bypasses debounce_suppressed
        assert_eq!(
            buffer_dirty_action(true, 150, true, true, false),
            BufferDirtyAction::Immediate(Action::Trigger)
        );
    }

    #[test]
    fn buffer_dirty_action_defers_pending_trigger_when_display_pending() {
        // Pending trigger but redraw hasn't applied yet — must defer to avoid stale cursor.
        assert_eq!(
            buffer_dirty_action(true, 150, true, true, true),
            BufferDirtyAction::Defer(Action::Trigger)
        );
    }

    #[test]
    fn pending_trigger_resolve_returns_none_when_empty() {
        let mut pending = PendingTrigger::new();
        assert_eq!(pending.resolve(true, false), None);
        assert!(!pending.is_pending());
    }

    #[test]
    fn pending_trigger_resolve_clears_slot_on_resolution() {
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Trigger);
        let resolved = pending.resolve(true, false);
        assert_eq!(resolved, Some(Action::Trigger));
        assert!(
            !pending.is_pending(),
            "slot must be cleared so a stale entry cannot fire later"
        );
    }

    #[test]
    fn pending_trigger_resolve_drops_when_auto_trigger_disabled() {
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Trigger);
        assert_eq!(pending.resolve(false, false), None);
        assert!(
            !pending.is_pending(),
            "disabled auto-trigger must drain the slot, not leave it for a later batch"
        );
    }

    #[test]
    fn pending_trigger_resolve_drops_debounce_when_auto_trigger_disabled() {
        // Pins that the auto_trigger check gates Debounce too — guards against
        // a refactor that moves the auto_trigger_enabled check inside the
        // match arms and silently lets stashed Debounce fire.
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Debounce);
        assert_eq!(pending.resolve(false, false), None);
        assert!(!pending.is_pending());
    }

    #[test]
    fn pending_trigger_resolve_skips_debounce_when_suppressed() {
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Debounce);
        assert_eq!(pending.resolve(true, true), None);
        assert!(!pending.is_pending());
    }

    #[test]
    fn pending_trigger_resolve_keeps_immediate_trigger_under_debounce_suppression() {
        // Action::Trigger was stashed by has_pending_trigger or delay_ms=0.
        // Both bypass debounce_suppressed, so the resolve path must too.
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Trigger);
        assert_eq!(pending.resolve(true, true), Some(Action::Trigger));
        assert!(!pending.is_pending());
    }

    #[test]
    fn pending_trigger_stash_supersedes_prior_entry() {
        // A stale defer must never out-survive a fresh one — the second buffer
        // event reflects newer cursor geometry.
        let mut pending = PendingTrigger::new();
        pending.stash(Action::Trigger);
        assert!(pending.is_pending());
        pending.stash(Action::Debounce);
        assert_eq!(
            pending.resolve(true, false),
            Some(Action::Debounce),
            "newer Defer must overwrite the prior stash, not merge or be discarded"
        );
    }

    /// Exercise the dispatcher's `pending_trigger` reset wiring: the stdout
    /// task clears the slot on every non-Defer arm so a stashed entry from a
    /// prior iteration cannot survive a newer Trigger/Debounce/Ignore and
    /// fire spuriously when display catches up later.
    fn apply_buffer_dirty_action(slot: &mut PendingTrigger, action: BufferDirtyAction) {
        match action {
            BufferDirtyAction::Immediate(_) => slot.clear_for_supersede("immediate"),
            BufferDirtyAction::Defer(a) => slot.stash(a),
            BufferDirtyAction::Ignore => slot.clear_for_supersede("ignore"),
        }
    }

    #[test]
    fn pending_trigger_cleared_by_immediate_trigger() {
        let mut slot = PendingTrigger::new();
        slot.stash(Action::Trigger);
        apply_buffer_dirty_action(&mut slot, BufferDirtyAction::Immediate(Action::Trigger));
        assert!(
            !slot.is_pending(),
            "immediate Trigger must drain prior stash"
        );
    }

    #[test]
    fn pending_trigger_cleared_by_immediate_debounce() {
        let mut slot = PendingTrigger::new();
        slot.stash(Action::Trigger);
        apply_buffer_dirty_action(&mut slot, BufferDirtyAction::Immediate(Action::Debounce));
        assert!(
            !slot.is_pending(),
            "immediate Debounce must drain prior Trigger stash even though it demotes the user intent"
        );
    }

    #[test]
    fn pending_trigger_cleared_by_ignore() {
        let mut slot = PendingTrigger::new();
        slot.stash(Action::Trigger);
        apply_buffer_dirty_action(&mut slot, BufferDirtyAction::Ignore);
        assert!(!slot.is_pending(), "Ignore must drain prior stash");
    }

    #[test]
    fn pending_trigger_overwritten_by_defer() {
        let mut slot = PendingTrigger::new();
        slot.stash(Action::Trigger);
        apply_buffer_dirty_action(&mut slot, BufferDirtyAction::Defer(Action::Debounce));
        assert!(
            slot.is_pending(),
            "Defer must keep slot populated (with overwritten action)"
        );
        assert_eq!(slot.resolve(true, false), Some(Action::Debounce));
    }

    #[test]
    fn resolved_defer_debounce_drives_notify_one() {
        // Mirrors the stdout-task wiring: PendingTrigger::resolve →
        // Some(Debounce) → debounce_notify.notify_one(). A waiter parked on
        // .notified() must complete after that single notify_one.
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .expect("current-thread runtime");
        rt.block_on(async {
            let notify = Arc::new(Notify::new());
            let mut pending = PendingTrigger::new();
            pending.stash(Action::Debounce);
            let resolved = pending.resolve(true, false);
            assert_eq!(resolved, Some(Action::Debounce));
            if let Some(Action::Debounce) = resolved {
                notify.notify_one();
            }
            tokio::time::timeout(std::time::Duration::from_millis(100), notify.notified())
                .await
                .expect("notify_one must wake a parked waiter");
        });
    }

    use parser::TerminalParser;

    fn make_state(rows: u16, cols: u16) -> TerminalParser {
        TerminalParser::new(rows, cols)
    }

    fn parser_with_buffer(buffer: &str) -> Arc<Mutex<TerminalParser>> {
        parser_with_buffer_and_size(buffer, 24, 80)
    }

    fn parser_with_buffer_and_size(
        buffer: &str,
        rows: u16,
        cols: u16,
    ) -> Arc<Mutex<TerminalParser>> {
        let parser = Arc::new(Mutex::new(TerminalParser::new(rows, cols)));
        // Emit OSC 133;A to set in_prompt = true so trigger() passes the prompt gate
        parser.lock().unwrap().process_bytes(b"\x1b]133;A\x07");
        let cursor = buffer.chars().count();
        let osc = parser::test_utils::build_osc7772_envelope(buffer, cursor);
        parser.lock().unwrap().process_bytes(&osc);
        parser
    }

    fn detail_suggestion(text: &str, description: &str) -> Suggestion {
        Suggestion {
            text: text.to_string(),
            description: Some(description.to_string()),
            kind: SuggestionKind::Command,
            source: SuggestionSource::Commands,
            ..Default::default()
        }
    }

    #[test]
    fn dispatch_with_ours_at_head_syncs() {
        let mut p = make_state(24, 80);
        p.state_mut().enqueue_cpr(CprOwner::Ours);
        let action = dispatch_cpr_response(p.state_mut(), 5, 10);
        assert_eq!(action, CprAction::SyncOurs(5, 10));
    }

    #[test]
    fn dispatch_with_shell_at_head_forwards() {
        let mut p = make_state(24, 80);
        p.state_mut().enqueue_cpr(CprOwner::Shell);
        let action = dispatch_cpr_response(p.state_mut(), 3, 7);
        assert_eq!(action, CprAction::ForwardToPty(3, 7));
    }

    #[test]
    fn dispatch_with_empty_queue_returns_drop() {
        let mut p = make_state(24, 80);
        let action = dispatch_cpr_response(p.state_mut(), 1, 1);
        assert_eq!(action, CprAction::DropEmpty(1, 1));
    }

    #[test]
    fn deferred_sync_reschedules_when_shell_cpr_in_flight() {
        // Push Shell first (e.g., the shell sent CSI 6n), then Ours (proxy
        // queued its own request next). Responses must dispatch in that
        // same send-order — never the reverse. This is the bug class the
        // FIFO ordering fixes.
        let mut p = make_state(24, 80);
        p.state_mut().enqueue_cpr(CprOwner::Shell);
        p.state_mut().enqueue_cpr(CprOwner::Ours);
        assert_eq!(
            dispatch_cpr_response(p.state_mut(), 1, 1),
            CprAction::ForwardToPty(1, 1)
        );
        assert_eq!(
            dispatch_cpr_response(p.state_mut(), 2, 2),
            CprAction::SyncOurs(2, 2)
        );
    }

    #[test]
    fn shell_cpr_arrives_while_our_cpr_pending() {
        // Reverse order: proxy queued Ours first, then a shell program
        // sent CSI 6n. Responses must dispatch in that same order.
        let mut p = make_state(24, 80);
        p.state_mut().enqueue_cpr(CprOwner::Ours);
        p.state_mut().enqueue_cpr(CprOwner::Shell);
        assert_eq!(
            dispatch_cpr_response(p.state_mut(), 4, 4),
            CprAction::SyncOurs(4, 4)
        );
        assert_eq!(
            dispatch_cpr_response(p.state_mut(), 5, 5),
            CprAction::ForwardToPty(5, 5)
        );
    }

    #[test]
    fn rollback_ours_after_shell_preserves_shell_dispatch() {
        // Task B enqueues Ours on top of an already-pending Shell entry,
        // then the stdout write fails before `CSI 6n` reached the terminal.
        // Rolling back the Ours token must leave the queue with just the
        // Shell entry, and the next CPR response must still dispatch to
        // ForwardToPty with no Ours residue.
        let mut p = make_state(24, 80);
        p.state_mut().enqueue_cpr(CprOwner::Shell);
        let ours = p.state_mut().enqueue_cpr(CprOwner::Ours);
        assert!(p.state_mut().rollback_cpr(ours));
        assert_eq!(p.state().cpr_queue_len(), 1);
        assert_eq!(
            dispatch_cpr_response(p.state_mut(), 7, 3),
            CprAction::ForwardToPty(7, 3)
        );
        assert_eq!(p.state().cpr_queue_len(), 0);
    }

    #[test]
    fn write_overlay_if_current_drops_stale_overlay_after_epoch_bump() {
        let handler = Arc::new(Mutex::new(
            InputHandler::new(terminal::TerminalProfile::for_ghostty(), ShellKind::Other)
                .expect("handler"),
        ));
        let stale_ticket = handler.lock().expect("handler").overlay_write_ticket();

        {
            let mut h = handler.lock().expect("handler");
            h.handle_terminal_output(&mut Vec::new(), false, 1);
            assert_ne!(h.output_epoch(), stale_ticket.epoch);
        }

        let outcome = write_overlay_if_current(&handler, stale_ticket, b"stale overlay bytes")
            .expect("stale overlay should not be an I/O error");

        assert_eq!(outcome, OverlayWriteOutcome::Stale);
    }

    // The trigger() / handle_terminal_output() paths spawn a tokio task
    // for async provider dispatch when the engine has registered async
    // providers. These tests need a runtime in scope to host the spawn.
    // With no async providers registered, dispatch never fires and a
    // runtime is unnecessary.
    #[test]
    fn write_overlay_if_current_discards_owned_state_on_stale_write() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();
        let handler = Arc::new(Mutex::new(
            InputHandler::new(terminal::TerminalProfile::for_ghostty(), ShellKind::Other)
                .expect("handler"),
        ));
        let parser = parser_with_buffer("git ");
        let (stale_ticket, stale_buf) = {
            let mut h = handler.lock().expect("handler");
            let mut render_buf = Vec::new();
            h.trigger(&parser, &mut render_buf);
            assert!(!render_buf.is_empty(), "setup: trigger should render popup");
            (h.overlay_write_ticket(), render_buf)
        };

        {
            let mut h = handler.lock().expect("handler");
            h.handle_terminal_output(&mut Vec::new(), false, 1);
            assert_ne!(h.output_epoch(), stale_ticket.epoch);
        }

        let outcome = write_overlay_if_current(&handler, stale_ticket, &stale_buf)
            .expect("stale overlay should not be an I/O error");

        assert_eq!(outcome, OverlayWriteOutcome::Stale);
        assert!(
            !handler.lock().expect("handler").has_overlay_ownership(),
            "handler must not keep ownership for overlay bytes that never reached stdout"
        );
    }

    #[test]
    fn write_overlay_if_current_preserves_newer_overlay_after_stale_render_race() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();
        let handler = Arc::new(Mutex::new(
            InputHandler::new(terminal::TerminalProfile::for_ghostty(), ShellKind::Other)
                .expect("handler"),
        ));
        let parser = parser_with_buffer("git ");
        let (stale_ticket, stale_buf) = {
            let mut h = handler.lock().expect("handler");
            let mut render_buf = Vec::new();
            h.trigger(&parser, &mut render_buf);
            assert!(
                !render_buf.is_empty(),
                "setup: first render should produce bytes"
            );
            (h.overlay_write_ticket(), render_buf)
        };

        {
            let mut h = handler.lock().expect("handler");
            let mut newer_buf = Vec::new();
            h.process_key(&KeyEvent::ArrowDown, &parser, &mut newer_buf);
            assert!(
                !newer_buf.is_empty(),
                "setup: newer repaint should produce bytes"
            );
            assert_ne!(h.output_epoch(), stale_ticket.epoch);
            assert!(
                h.has_overlay_ownership(),
                "setup: newer overlay ownership should still be current"
            );
        }

        let outcome = write_overlay_if_current(&handler, stale_ticket, &stale_buf)
            .expect("stale overlay should not be an I/O error");

        assert_eq!(outcome, OverlayWriteOutcome::Stale);
        assert!(
            handler.lock().expect("handler").has_overlay_ownership(),
            "dropping an older stale render must not clear newer overlay ownership"
        );
    }

    #[test]
    fn write_overlay_if_current_lets_shell_cleanup_supersede_stale_teardown_cleanup() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let _enter = runtime.enter();
        let handler = Arc::new(Mutex::new(
            InputHandler::new(terminal::TerminalProfile::for_ghostty(), ShellKind::Other)
                .expect("handler"),
        ));
        let parser = parser_with_buffer("git ");

        {
            let mut h = handler.lock().expect("handler");
            let mut initial_buf = Vec::new();
            h.trigger(&parser, &mut initial_buf);
            assert!(
                !initial_buf.is_empty(),
                "setup: trigger should render popup"
            );
            let initial_ticket = h.overlay_write_ticket();
            h.commit_overlay_write(initial_ticket);
            assert!(
                h.has_overlay_ownership(),
                "setup: committed popup should own a layout"
            );
        }

        let (cleanup_ticket, cleanup_buf) = {
            let mut h = handler.lock().expect("handler");
            let mut cleanup_buf = Vec::new();
            let forward = h.process_key(&KeyEvent::Escape, &parser, &mut cleanup_buf);
            assert!(
                forward.forward_bytes().is_empty(),
                "Escape dismiss forwards no bytes to the shell"
            );
            assert!(
                !cleanup_buf.is_empty(),
                "setup: dismissing a visible popup should stage cleanup bytes"
            );
            assert!(
                h.has_overlay_ownership(),
                "staged teardown cleanup must keep layout ownership until the cleanup is written"
            );
            (h.overlay_write_ticket(), cleanup_buf)
        };

        {
            let mut h = handler.lock().expect("handler");
            let mut shell_cleanup = Vec::new();
            // Simulate the repaint grace period having expired so shell
            // output is treated as genuine and tears down the owned layout.
            h.set_last_repaint_at_for_test(None);
            h.handle_terminal_output(&mut shell_cleanup, true, 0);
            assert!(
                !shell_cleanup.is_empty(),
                "shell output racing the pending teardown must clear the still-owned layout"
            );
            assert_ne!(h.output_epoch(), cleanup_ticket.epoch);
        }

        let outcome = write_overlay_if_current(&handler, cleanup_ticket, &cleanup_buf)
            .expect("stale cleanup should not be an I/O error");

        assert_eq!(outcome, OverlayWriteOutcome::Stale);
        assert!(
            !handler.lock().expect("handler").has_overlay_ownership(),
            "shell-output cleanup should have superseded the stale teardown cleanup"
        );
    }

    #[tokio::test]
    async fn detail_redraw_iteration_clears_pending_and_commits_settled_detail() {
        let handler = InputHandler::new(terminal::TerminalProfile::for_ghostty(), ShellKind::Other)
            .expect("handler")
            .with_popup_widths(20, 40)
            .with_description_box(DescriptionBoxMode::On, 60, 5, 5)
            .test_with_visible_suggestions(
                vec![
                    detail_suggestion(
                        "alpha",
                        "ALPHADETAIL alpha beta gamma delta epsilon zeta eta theta iota ALPHADONE",
                    ),
                    detail_suggestion(
                        "bravo",
                        "BRAVODETAIL alpha beta gamma delta epsilon zeta eta theta iota BRAVODONE",
                    ),
                ],
                0,
            );
        let handler = Arc::new(Mutex::new(handler));
        let parser = parser_with_buffer_and_size("detail-redraw-test ", 24, 120);

        {
            let mut h = handler.lock().expect("handler");
            let mut first = Vec::new();
            h.render_for_detail_redraw(&parser, &mut first);
            let first_output = String::from_utf8_lossy(&first);
            assert!(
                first_output.contains("ALPHADETAIL"),
                "setup should render the initial detail: {first_output:?}"
            );
            let ticket = h.overlay_write_ticket();
            h.commit_overlay_write(ticket);
            assert_eq!(h.displayed_detail_idx_for_test(), Some(0));
        }

        let notify = handler.lock().expect("handler").detail_redraw_notify();
        let notified = notify.notified();
        {
            let mut h = handler.lock().expect("handler");
            let mut immediate = Vec::new();
            let forward = h.process_key(&KeyEvent::ArrowDown, &parser, &mut immediate);
            assert!(forward.forward_bytes().is_empty());
            let immediate_output = String::from_utf8_lossy(&immediate);
            assert!(
                immediate_output.contains("ALPHADETAIL"),
                "in-window render should keep showing the previous detail: {immediate_output:?}"
            );
            assert!(
                !immediate_output.contains("BRAVODONE"),
                "in-window render must not show the settled detail yet: {immediate_output:?}"
            );
            assert!(h.detail_debounce_pending_for_test());
            let ticket = h.overlay_write_ticket();
            h.commit_overlay_write(ticket);
        }

        tokio::time::timeout(std::time::Duration::from_millis(200), notified)
            .await
            .expect("detail debounce timer should notify the proxy loop");

        let mut written = Vec::new();
        let outcome = detail_redraw_iteration_to_writer(&handler, &parser, &mut written)
            .expect("detail redraw write should succeed");
        let written_output = String::from_utf8_lossy(&written);
        assert_eq!(outcome, OverlayWriteOutcome::Written);
        assert!(
            written_output.contains("BRAVODONE"),
            "proxy redraw iteration should write the settled detail: {written_output:?}"
        );

        let h = handler.lock().expect("handler");
        assert!(!h.detail_debounce_pending_for_test());
        assert_eq!(h.displayed_detail_idx_for_test(), Some(1));
        assert!(
            h.overlay_write_ticket().render_token.is_none(),
            "overlay render token should be committed by the redraw write"
        );
    }

    /// Spurious-notify path: a detail-debounce timer fires for a popup that
    /// was dismissed before the wakeup arrived. `clear_detail_debounce_pending()`
    /// MUST be called before `render_for_detail_redraw()` — otherwise the
    /// pending flag would stay stuck `true` and silently break ALL future
    /// debounce wakeups for the rest of the session. Verifies the call
    /// order by exercising the dismissed-popup branch end-to-end.
    #[tokio::test]
    async fn detail_redraw_iteration_clears_pending_and_returns_empty_when_popup_dismissed() {
        let handler = InputHandler::new(terminal::TerminalProfile::for_ghostty(), ShellKind::Other)
            .expect("handler")
            .with_popup_widths(20, 40)
            .with_description_box(DescriptionBoxMode::On, 60, 5, 0)
            .test_with_visible_suggestions(
                vec![detail_suggestion(
                "alpha",
                "ALPHADETAIL alpha beta gamma delta epsilon zeta eta theta iota kappa lambda mu",
            )],
                0,
            );
        let handler = Arc::new(Mutex::new(handler));
        let parser = parser_with_buffer_and_size("dismiss-test ", 24, 120);

        // Simulate: a debounce timer was scheduled, then the popup was
        // dismissed (e.g. user pressed Escape) before the wakeup fired.
        {
            let mut h = handler.lock().expect("handler");
            h.set_detail_debounce_pending_for_test(true);
            h.set_visible(false);
            assert!(h.detail_debounce_pending_for_test());
        }

        let mut written = Vec::new();
        let outcome = detail_redraw_iteration_to_writer(&handler, &parser, &mut written)
            .expect("detail redraw write should succeed even when popup was dismissed");

        assert_eq!(
            outcome,
            OverlayWriteOutcome::Empty,
            "render_for_detail_redraw must produce no bytes when popup is dismissed"
        );
        assert!(
            written.is_empty(),
            "no overlay bytes should reach the writer for a dismissed popup, got {written:?}"
        );
        let h = handler.lock().expect("handler");
        assert!(
            !h.detail_debounce_pending_for_test(),
            "clear_detail_debounce_pending must run unconditionally so the next \
             debounce wakeup can re-arm — pending flag stuck true after a dismiss \
             would freeze ALL subsequent debounce timers"
        );
    }

    struct SpawnedTestChild {
        child: std::process::Child,
    }

    fn spawn_child(argv: &[&str]) -> SpawnedTestChild {
        let child = std::process::Command::new(argv[0])
            .args(&argv[1..])
            .spawn()
            .expect("spawn");
        SpawnedTestChild { child }
    }

    #[test]
    fn wait_with_timeout_returns_before_deadline_for_live_child() {
        let mut spawned = spawn_child(&["sleep", "30"]);
        let pid_before = spawned.child.id();

        let start = std::time::Instant::now();
        let code = wait_with_timeout(&mut spawned.child, Duration::from_millis(200));

        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(1500),
            "wait_with_timeout must return promptly, took {elapsed:?}"
        );
        assert!(
            matches!(spawned.child.try_wait(), Ok(Some(_))),
            "child must be reaped (pid was {pid_before:?})"
        );
        // portable-pty maps signal-killed children to exit code 1 (since
        // `std::process::ExitStatus::code()` is `None` for signalled
        // termination). The bounded kill-then-reap path must not return 143.
        assert_ne!(
            code, 143,
            "live child must be reaped within bound, not reported as orphan"
        );
    }

    #[test]
    fn wait_with_timeout_kills_child_that_ignores_sigterm() {
        let mut spawned = spawn_child(&["sh", "-c", "trap \"\" TERM; sleep 30"]);
        let start = std::time::Instant::now();
        let code = wait_with_timeout(&mut spawned.child, Duration::from_millis(200));

        let elapsed = start.elapsed();
        assert!(
            elapsed < Duration::from_millis(2000),
            "SIGTERM-ignoring child must still be reaped within bound, took {elapsed:?}"
        );
        assert!(
            matches!(spawned.child.try_wait(), Ok(Some(_))),
            "SIGTERM-ignoring child must have been SIGKILLed and reaped"
        );
        assert_ne!(
            code, 143,
            "SIGKILL path must reap the child, not leave it orphaned"
        );
    }

    #[test]
    fn wait_with_timeout_returns_exit_code_of_already_exited_child() {
        let mut spawned = spawn_child(&["sh", "-c", "exit 7"]);
        // Give the shell enough time to exit cleanly.
        std::thread::sleep(Duration::from_millis(200));
        let code = wait_with_timeout(&mut spawned.child, Duration::from_millis(500));

        assert_eq!(
            code, 7,
            "already-exited child must return its real exit code"
        );
    }
    /// Reap `child` exactly like the SIGCHLD arm does (`waitpid` on the raw
    /// pid, discarding via the arm's path) and return the raw status word.
    /// The `Child` handle is consumed-but-never-waited afterwards, mirroring
    /// the ECHILD state teardown must tolerate — so this helper takes it by
    /// value and forgets it after reaping.
    fn reap_raw(child: std::process::Child) -> libc::c_int {
        let pid = child.id() as libc::pid_t;
        std::mem::forget(child);
        let mut status: libc::c_int = 0;
        // `sleep 30` fixtures need SIGTERM first; callers kill before this.
        let start = std::time::Instant::now();
        loop {
            let r = unsafe { libc::waitpid(pid, &mut status, libc::WNOHANG) };
            if r == pid {
                return status;
            }
            assert!(
                start.elapsed() < Duration::from_secs(10),
                "reap_raw timed out waiting for pid {pid}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    #[test]
    fn decode_wait_status_propagates_exit_code() {
        let child = std::process::Command::new("sh")
            .args(["-c", "exit 7"])
            .spawn()
            .expect("spawn sh");
        let raw = reap_raw(child);
        assert_eq!(
            decode_wait_status(raw),
            7,
            "stashed exit status must decode to the shell's real code"
        );
    }

    #[test]
    fn decode_wait_status_maps_signal_death_to_one() {
        let child = std::process::Command::new("sleep")
            .arg("30")
            .spawn()
            .expect("spawn sleep");
        let pid = child.id() as libc::pid_t;
        assert_eq!(unsafe { libc::kill(pid, libc::SIGTERM) }, 0);
        let raw = reap_raw(child);
        assert!(
            libc::WIFSIGNALED(raw),
            "fixture must die by signal to exercise the mapping"
        );
        assert_eq!(
            decode_wait_status(raw),
            1,
            "signalled shell must map to 1 like status.code().unwrap_or(1)"
        );
    }

    fn ai_test_provider_config() -> config::AiProviderConfig {
        config::AiProviderConfig {
            base_url: "http://127.0.0.1:9/v1".into(),
            api: "openai-chat".into(),
            ..Default::default()
        }
    }

    #[test]
    fn build_providers_returns_bash_native_when_ai_disabled() {
        // Default config: ai.completion.enabled = false, ai.ask.enabled = false.
        // ShellKind::Bash still contributes its native completion provider.
        let config = config::TermcmpConfig::default();
        let (providers, ask_ai) = build_providers(&config, ShellKind::Bash);
        assert!(ask_ai.is_none());
        assert_eq!(
            providers.len(),
            1,
            "bash native completion provider must be built"
        );
        assert_eq!(providers[0].name(), "bash");
    }

    #[test]
    fn build_providers_adds_llm_when_completion_enabled() {
        let mut config = config::TermcmpConfig::default();
        config.ai.completion.enabled = true;
        config.ai.completion.provider = "test".into();
        config.ai.completion.model = "m".into();
        config.ai.providers =
            std::collections::HashMap::from([("test".to_string(), ai_test_provider_config())]);
        let (providers, ask_ai) = build_providers(&config, ShellKind::Bash);
        assert!(ask_ai.is_none(), "ask feature stays disabled");
        assert_eq!(
            providers.len(),
            2,
            "bash native + LLM completion providers must be built"
        );
    }

    #[test]
    fn build_providers_adds_ask_ai_when_ask_enabled() {
        let mut config = config::TermcmpConfig::default();
        config.ai.ask.enabled = true;
        config.ai.ask.provider = "test".into();
        config.ai.ask.model = "m".into();
        config.ai.providers =
            std::collections::HashMap::from([("test".to_string(), ai_test_provider_config())]);
        let (providers, ask_ai) = build_providers(&config, ShellKind::Bash);
        assert!(ask_ai.is_some(), "ask provider must be built");
        assert_eq!(
            providers.len(),
            1,
            "completion stays disabled; only the bash native provider is built"
        );
        assert_eq!(providers[0].name(), "bash");
    }
}
