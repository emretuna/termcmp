use std::fmt;

/// Supported terminal emulators.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Terminal {
    Ghostty,
    /// Otty — a Ghostty fork (bundle id `io.appmakes.otty`). Inherits
    /// Ghostty's rendering pipeline, so it has the same capability profile
    /// (Synchronized + native OSC 133). Detected via `TERM_PROGRAM=otty`;
    /// unlike Ghostty proper it does NOT set `GHOSTTY_RESOURCES_DIR`, so it
    /// gets no env-var-based tmux detection (best-effort via TERM_PROGRAM,
    /// same as Rio).
    Otty,
    Kitty,
    WezTerm,
    Alacritty,
    Rio,
    ITerm2,
    TerminalApp,
    /// Zed's integrated terminal. Same capability profile as Ghostty/Kitty
    /// (Synchronized + native OSC 133), detected via ZED_TERM.
    Zed,
    /// VSCode's integrated terminal. Covers all VSCode forks (VSCodium,
    /// Cursor, Windsurf, Positron, Trae, …) — they share the xterm.js
    /// frontend, shell-integration model, and env-var surface, so there
    /// is no capability-level difference to justify per-fork variants.
    VSCode,
    /// Rex multiplexer client (`TERM_PROGRAM=rex`). Rex renders through its
    /// own embedded terminal core (libghostty), so it is the renderer even
    /// when outer-terminal env vars leaked into the server. Kept on the safe
    /// rendering profile until Synchronized/OSC 133 are verified live.
    Rex,
    Unknown(String),
}

impl Terminal {
    /// Whether this is a known/supported terminal (not `Unknown`).
    pub fn is_known(&self) -> bool {
        !matches!(self, Terminal::Unknown(_))
    }

    /// Display names of all supported terminals (for diagnostics).
    pub fn supported_terminals() -> &'static [&'static str] {
        &[
            "Ghostty",
            "Otty",
            "Kitty",
            "WezTerm",
            "Alacritty",
            "Rio",
            "iTerm2",
            "Terminal.app",
            "Zed",
            "VSCode",
            "Rex",
        ]
    }
}

impl fmt::Display for Terminal {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Terminal::Ghostty => write!(f, "Ghostty"),
            Terminal::Otty => write!(f, "Otty"),
            Terminal::Kitty => write!(f, "Kitty"),
            Terminal::WezTerm => write!(f, "WezTerm"),
            Terminal::Alacritty => write!(f, "Alacritty"),
            Terminal::Rio => write!(f, "Rio"),
            Terminal::ITerm2 => write!(f, "iTerm2"),
            Terminal::TerminalApp => write!(f, "Terminal.app"),
            Terminal::Zed => write!(f, "Zed"),
            Terminal::VSCode => write!(f, "VSCode"),
            Terminal::Rex => write!(f, "Rex"),
            Terminal::Unknown(name) => write!(f, "{name}"),
        }
    }
}

/// How popup rendering achieves flicker-free output.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RenderStrategy {
    /// DECSET 2026 synchronized output — terminal buffers until end marker.
    Synchronized,
    /// Build entire frame into buffer, emit in single write() call.
    PreRenderBuffer,
}

impl fmt::Display for RenderStrategy {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            RenderStrategy::Synchronized => write!(f, "Synchronized (DECSET 2026)"),
            RenderStrategy::PreRenderBuffer => write!(f, "PreRenderBuffer (single write)"),
        }
    }
}

/// How prompt boundaries are detected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PromptDetection {
    /// Native OSC 133 semantic prompt markers (terminal forwards them).
    Osc133,
    /// Custom OSC 7771 emitted by shell integration (terminal-agnostic).
    ShellIntegration,
}

impl fmt::Display for PromptDetection {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            PromptDetection::Osc133 => write!(f, "OSC 133 (native)"),
            PromptDetection::ShellIntegration => write!(f, "OSC 7771 (shell integration)"),
        }
    }
}

/// Which terminal multiplexer (if any) termcmp is running inside.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Multiplexer {
    None,
    Tmux,
    Herdr,
    Tuios,
    Rex,
}

/// Terminal capabilities detected at startup.
///
/// Fields are private to enforce the invariant that `render_strategy` and
/// `prompt_detection` are always derived from the `Terminal` variant.
/// Use `detect()` or the `for_*()` constructors (tests only).
#[derive(Debug, Clone)]
pub struct TerminalProfile {
    terminal: Terminal,
    render_strategy: RenderStrategy,
    prompt_detection: PromptDetection,
    multiplexer: Multiplexer,
}

impl TerminalProfile {
    pub fn terminal(&self) -> &Terminal {
        &self.terminal
    }
    pub fn render_strategy(&self) -> RenderStrategy {
        self.render_strategy
    }
    pub fn prompt_detection(&self) -> PromptDetection {
        self.prompt_detection
    }
    pub fn multiplexer(&self) -> Multiplexer {
        self.multiplexer
    }
    /// True inside tmux, herdr, tuios, or rex (any multiplexer). Used to
    /// auto-disable session isolation, which cannot coexist with foreground
    /// pgrp mirroring.
    pub fn is_multiplexer(&self) -> bool {
        !matches!(self.multiplexer, Multiplexer::None)
    }

    /// Human-readable display name, e.g. "Ghostty" or "iTerm2 (via tmux)".
    pub fn display_name(&self) -> String {
        let base = self.terminal.to_string();
        match self.multiplexer {
            Multiplexer::None => base,
            Multiplexer::Tmux => format!("{base} (via tmux)"),
            Multiplexer::Herdr => format!("{base} (via herdr)"),
            Multiplexer::Tuios => format!("{base} (via tuios)"),
            Multiplexer::Rex => {
                if matches!(self.terminal, Terminal::Rex) {
                    base
                } else {
                    format!("{base} (via rex)")
                }
            }
        }
    }

    /// Detect the current terminal and build a capability profile.
    ///
    /// Checks terminal-specific env vars and `TERM_PROGRAM` to identify
    /// the terminal and set appropriate strategies.
    ///
    /// herdr: `TERM_PROGRAM=herdr`, `HERDR_ENV=1`, no `TMUX`, outer-terminal
    /// env leaked (`GHOSTTY_RESOURCES_DIR`/`KITTY_WINDOW_ID`/etc.). Resolved
    /// like tmux, without a `herdr` termname query (herdr sets `TERM=dumb` in
    /// panes).
    ///
    /// tuios: `TUIOS_ENV=1` plus herdr-compat vars (`HERDR_ENV=1`, …), no
    /// `TMUX`, leaked outer-terminal env. Resolved like herdr.
    pub fn detect() -> Self {
        let term_program = std::env::var("TERM_PROGRAM").unwrap_or_default();
        let env_is_set = |key: &str| std::env::var(key).map(|v| !v.is_empty()).unwrap_or(false);
        let env_is_existing_path = |key: &str| {
            std::env::var(key)
                .map(|v| {
                    if v.is_empty() {
                        return false;
                    }
                    let path = std::path::Path::new(&v);
                    // Require the path to exist and NOT be a directory.
                    // WezTerm/Alacritty sockets are Unix domain sockets —
                    // a stale env var pointing at a directory (e.g., /tmp)
                    // should not trigger terminal detection.
                    path.exists() && !path.is_dir()
                })
                .unwrap_or(false)
        };
        // Ghostty sets GHOSTTY_RESOURCES_DIR to a directory, so we can't reuse
        // env_is_existing_path (which rejects directories for socket parity).
        // Require the path to exist and be a directory — a stale env var from a
        // previous Ghostty install pointing at a removed path should not
        // trigger detection.
        let env_is_existing_dir = |key: &str| {
            std::env::var(key)
                .map(|v| {
                    if v.is_empty() {
                        return false;
                    }
                    std::path::Path::new(&v).is_dir()
                })
                .unwrap_or(false)
        };

        let in_tmux = env_is_set("TMUX");
        // herdr exports HERDR_ENV=1 in every pane shell (see herdr
        // "add-herdr-support" docs). It rewrites TERM_PROGRAM=herdr, sets no
        // TMUX, but leaks the outer terminal's env vars
        // (GHOSTTY_RESOURCES_DIR, KITTY_WINDOW_ID, …), so it must be resolved
        // via the same leaked-env branch as tmux.
        let in_herdr = std::env::var("HERDR_ENV")
            .map(|v| v == "1")
            .unwrap_or(false);
        // tuios exports TUIOS_ENV=1 in every daemon-managed pane, alongside
        // herdr-compat vars (HERDR_ENV=1, HERDR_PANE_ID, …) and the outer
        // terminal's leaked env. It must win over in_herdr below. A hosted
        // pane (TUIOS_PANE_HOSTED=1, no TUIOS_ENV) runs on another machine
        // and is deliberately not detected here.
        let in_tuios = std::env::var("TUIOS_ENV")
            .map(|v| v == "1")
            .unwrap_or(false);
        // rex exports REX_SESSION (plus REX_BLOCK) in every block it opens. It
        // renders via its own embedded core, so unlike herdr there is no outer
        // terminal whose leaked env identifies the renderer.
        let in_rex = env_is_set("REX_SESSION");
        let has_ghostty_res = env_is_existing_dir("GHOSTTY_RESOURCES_DIR");
        let has_iterm_session = env_is_set("ITERM_SESSION_ID");
        let has_kitty_window_id = env_is_set("KITTY_WINDOW_ID");
        let has_wezterm_socket = env_is_existing_path("WEZTERM_UNIX_SOCKET");
        let has_alacritty_socket = env_is_existing_path("ALACRITTY_SOCKET");
        // Zed sets ZED_TERM=true in its integrated terminal. Accept any
        // non-empty value — mirrors the KITTY_WINDOW_ID policy.
        let has_zed_term = env_is_set("ZED_TERM");
        // VSCode (and forks: VSCodium, Cursor, Windsurf, Positron, Trae)
        // set VSCODE_IPC_HOOK_CLI to a Unix socket path. The existing-path
        // check rejects stale env vars pointing at a removed socket path.
        // A leftover socket file from an abruptly-terminated editor still
        // passes; connect-time validation is out of scope.
        let has_vscode_ipc = env_is_existing_path("VSCODE_IPC_HOOK_CLI");

        // Inside tmux, session env vars reflect the client that *created* the
        // session (stale once a different terminal re-attaches). Resolve the
        // current client's actual TERM instead; fall back to the leaked-env
        // order in `detect_from_env` only when tmux is unresolvable or the
        // TERM isn't distinctive enough to map to a known emulator.
        if in_tmux {
            if let Some(terminal) = tmux_client_termname().and_then(|t| terminal_from_termname(&t))
            {
                return Self::new(terminal, Multiplexer::Tmux);
            }
        }

        // Precedence: tuios panes also export HERDR_ENV=1 (herdr compat), so
        // tuios must be tested before herdr; tuios never sets TMUX, and
        // TUIOS_ENV never leaks into real tmux/herdr panes, so tmux stays
        // first.
        let multiplexer = if in_tmux {
            Multiplexer::Tmux
        } else if in_tuios {
            Multiplexer::Tuios
        } else if in_herdr {
            Multiplexer::Herdr
        } else if in_rex {
            Multiplexer::Rex
        } else {
            Multiplexer::None
        };
        Self::detect_from_env(
            &term_program,
            multiplexer,
            has_ghostty_res,
            has_iterm_session,
            has_kitty_window_id,
            has_wezterm_socket,
            has_alacritty_socket,
            has_zed_term,
            has_vscode_ipc,
        )
    }

    /// Testable detection logic — takes env values as parameters.
    #[allow(clippy::too_many_arguments)]
    fn detect_from_env(
        term_program: &str,
        multiplexer: Multiplexer,
        has_ghostty_res: bool,
        has_iterm_session: bool,
        has_kitty_window_id: bool,
        has_wezterm_socket: bool,
        has_alacritty_socket: bool,
        has_zed_term: bool,
        has_vscode_ipc: bool,
    ) -> Self {
        // Direct terminal detection (not inside a multiplexer).
        if matches!(multiplexer, Multiplexer::None) {
            // Kitty reports TERM_PROGRAM=xterm-kitty, so use KITTY_WINDOW_ID instead.
            if has_kitty_window_id {
                return Self::new(Terminal::Kitty, Multiplexer::None);
            }
            if has_wezterm_socket {
                return Self::new(Terminal::WezTerm, Multiplexer::None);
            }
            // Alacritty doesn't set TERM_PROGRAM — detect via ALACRITTY_SOCKET.
            if has_alacritty_socket {
                return Self::new(Terminal::Alacritty, Multiplexer::None);
            }
            if has_zed_term {
                return Self::new(Terminal::Zed, Multiplexer::None);
            }
            if has_vscode_ipc {
                return Self::new(Terminal::VSCode, Multiplexer::None);
            }
            return Self::from_term_program(term_program, Multiplexer::None);
        }

        // Rex renders with its own embedded terminal core (libghostty): leaked
        // outer-terminal env describes where the rex server was started from,
        // not the renderer. Resolve directly.
        if matches!(multiplexer, Multiplexer::Rex) {
            return Self::new(Terminal::Rex, multiplexer);
        }

        // Inside a multiplexer (tmux, herdr, or tuios): terminal info comes
        // from the outer terminal's env vars that leak through. Check
        // terminal-specific env vars before falling back to TERM_PROGRAM.
        if has_ghostty_res {
            return Self::new(Terminal::Ghostty, multiplexer);
        }
        if has_kitty_window_id {
            return Self::new(Terminal::Kitty, multiplexer);
        }
        if has_wezterm_socket {
            return Self::new(Terminal::WezTerm, multiplexer);
        }
        if has_alacritty_socket {
            return Self::new(Terminal::Alacritty, multiplexer);
        }
        if has_zed_term {
            return Self::new(Terminal::Zed, multiplexer);
        }
        if has_vscode_ipc {
            return Self::new(Terminal::VSCode, multiplexer);
        }
        if has_iterm_session {
            return Self::new(Terminal::ITerm2, multiplexer);
        }

        // Fallback: try TERM_PROGRAM (some terminals set it even in a multiplexer)
        Self::from_term_program(term_program, multiplexer)
    }

    fn from_term_program(term_program: &str, multiplexer: Multiplexer) -> Self {
        let terminal = match term_program {
            "ghostty" => Terminal::Ghostty,
            "otty" => Terminal::Otty,
            "iTerm.app" => Terminal::ITerm2,
            "Apple_Terminal" => Terminal::TerminalApp,
            "WezTerm" => Terminal::WezTerm,
            "alacritty" => Terminal::Alacritty,
            "rio" => Terminal::Rio,
            "zed" => Terminal::Zed,
            "vscode" => Terminal::VSCode,
            "rex" => Terminal::Rex,
            "" => Terminal::Unknown("unknown".into()),
            other => {
                let sanitized: String = other
                    .chars()
                    .filter(|c| c.is_ascii_graphic() || *c == ' ')
                    .collect();
                Terminal::Unknown(sanitized)
            }
        };
        Self::new(terminal, multiplexer)
    }

    fn new(terminal: Terminal, multiplexer: Multiplexer) -> Self {
        let (render_strategy, prompt_detection) = match &terminal {
            // Full native support: synchronized output + OSC 133 prompt markers.
            // Otty is a Ghostty fork, so it shares Ghostty's profile exactly.
            Terminal::Ghostty
            | Terminal::Otty
            | Terminal::Kitty
            | Terminal::WezTerm
            | Terminal::Rio
            | Terminal::Zed
            | Terminal::VSCode => (RenderStrategy::Synchronized, PromptDetection::Osc133),
            // Synchronized output but no native OSC 133 (Alacritty issue open since 2022)
            Terminal::Alacritty => (
                RenderStrategy::Synchronized,
                PromptDetection::ShellIntegration,
            ),
            // Rex embeds libghostty, so Synchronized + OSC 133 are plausible, but
            // this change must not alter popup rendering: keep the exact profile
            // Unknown("rex") gets today.
            Terminal::Rex => (
                RenderStrategy::PreRenderBuffer,
                PromptDetection::ShellIntegration,
            ),
            // Legacy: no DECSET 2026, use pre-render buffer + shell integration
            Terminal::ITerm2 | Terminal::TerminalApp | Terminal::Unknown(_) => (
                RenderStrategy::PreRenderBuffer,
                PromptDetection::ShellIntegration,
            ),
        };

        Self {
            terminal,
            render_strategy,
            prompt_detection,
            multiplexer,
        }
    }

    /// Test constructor: Ghostty profile (Synchronized, OSC 133).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_ghostty() -> Self {
        Self::new(Terminal::Ghostty, Multiplexer::None)
    }

    /// Test constructor: Otty profile (Synchronized, OSC 133) — Ghostty fork.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_otty() -> Self {
        Self::new(Terminal::Otty, Multiplexer::None)
    }

    /// Test constructor: iTerm2 profile (PreRenderBuffer, ShellIntegration).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_iterm2() -> Self {
        Self::new(Terminal::ITerm2, Multiplexer::None)
    }

    /// Test constructor: Terminal.app profile (PreRenderBuffer, ShellIntegration).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_terminal_app() -> Self {
        Self::new(Terminal::TerminalApp, Multiplexer::None)
    }

    /// Test constructor: Kitty profile (Synchronized, OSC 133).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_kitty() -> Self {
        Self::new(Terminal::Kitty, Multiplexer::None)
    }

    /// Test constructor: WezTerm profile (Synchronized, OSC 133).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_wezterm() -> Self {
        Self::new(Terminal::WezTerm, Multiplexer::None)
    }

    /// Test constructor: Alacritty profile (Synchronized, ShellIntegration).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_alacritty() -> Self {
        Self::new(Terminal::Alacritty, Multiplexer::None)
    }

    /// Test constructor: Rio profile (Synchronized, OSC 133).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_rio() -> Self {
        Self::new(Terminal::Rio, Multiplexer::None)
    }

    /// Test constructor: Zed profile (Synchronized, OSC 133).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_zed() -> Self {
        Self::new(Terminal::Zed, Multiplexer::None)
    }

    /// Test constructor: VSCode profile (Synchronized, OSC 133). Covers
    /// all VSCode forks (VSCodium, Cursor, Windsurf, Positron, Trae) since
    /// they share the xterm.js frontend and shell-integration model.
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_vscode() -> Self {
        Self::new(Terminal::VSCode, Multiplexer::None)
    }

    /// Test constructor: Unknown terminal profile (PreRenderBuffer, ShellIntegration).
    #[cfg(any(test, feature = "test-utils"))]
    pub fn for_unknown(name: &str) -> Self {
        Self::new(Terminal::Unknown(name.into()), Multiplexer::None)
    }
}

/// Map a terminal's `$TERM` to a known emulator. Only terminals with a
/// distinctive terminfo name are covered; the rest (`xterm-256color` and
/// friends, shared by iTerm2/Terminal.app/VSCode/Zed) fall through to the
/// leaked-session-env order.
fn terminal_from_termname(termname: &str) -> Option<Terminal> {
    match termname {
        "xterm-kitty" | "kitty" => Some(Terminal::Kitty),
        "xterm-ghostty" | "ghostty" => Some(Terminal::Ghostty),
        "wezterm" => Some(Terminal::WezTerm),
        "alacritty" => Some(Terminal::Alacritty),
        _ => None,
    }
}

/// Ask the active tmux server for the *current* client's TERM. Returns None
/// when tmux isn't queryable (not in a session, tmux not on PATH, or the
/// query fails), leaving the caller to fall back to session env vars.
fn tmux_client_termname() -> Option<String> {
    let output = std::process::Command::new("tmux")
        .args(["display-message", "-p", "#{client_termname}"])
        .output()
        .ok()?;
    if !output.status.success() {
        return None;
    }
    let term = String::from_utf8_lossy(&output.stdout).trim().to_string();
    if term.is_empty() {
        None
    } else {
        Some(term)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    // -- Terminal methods --

    #[test]
    fn test_terminal_is_known() {
        assert!(Terminal::Ghostty.is_known());
        assert!(Terminal::Otty.is_known());
        assert!(Terminal::Kitty.is_known());
        assert!(Terminal::WezTerm.is_known());
        assert!(Terminal::Alacritty.is_known());
        assert!(Terminal::Rio.is_known());
        assert!(Terminal::ITerm2.is_known());
        assert!(Terminal::TerminalApp.is_known());
        assert!(Terminal::Zed.is_known());
        assert!(Terminal::VSCode.is_known());
        assert!(Terminal::Rex.is_known());
        assert!(!Terminal::Unknown("foot".into()).is_known());
        assert!(!Terminal::Unknown("unknown".into()).is_known());
    }

    #[test]
    fn test_supported_terminals_count() {
        // 11 supported terminals: Ghostty, Otty, Kitty, WezTerm, Alacritty, Rio, iTerm2, Terminal.app, Zed, VSCode, Rex
        assert_eq!(Terminal::supported_terminals().len(), 11);
    }
    #[test]
    fn test_terminal_from_termname() {
        assert_eq!(terminal_from_termname("xterm-kitty"), Some(Terminal::Kitty));
        assert_eq!(
            terminal_from_termname("xterm-ghostty"),
            Some(Terminal::Ghostty)
        );
        assert_eq!(terminal_from_termname("wezterm"), Some(Terminal::WezTerm));
        assert_eq!(
            terminal_from_termname("alacritty"),
            Some(Terminal::Alacritty)
        );
        assert_eq!(terminal_from_termname("xterm-256color"), None);
        assert_eq!(terminal_from_termname("screen-256color"), None);
    }

    #[test]
    fn test_supported_terminals_list_matches_variants() {
        assert_eq!(
            Terminal::supported_terminals(),
            &[
                "Ghostty",
                "Otty",
                "Kitty",
                "WezTerm",
                "Alacritty",
                "Rio",
                "iTerm2",
                "Terminal.app",
                "Zed",
                "VSCode",
                "Rex",
            ]
        );
    }

    // -- Profile from TERM_PROGRAM --

    #[test]
    fn test_ghostty_profile() {
        let profile = TerminalProfile::from_term_program("ghostty", Multiplexer::None);
        assert_eq!(*profile.terminal(), Terminal::Ghostty);
        assert_eq!(profile.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(profile.prompt_detection(), PromptDetection::Osc133);
        assert_eq!(profile.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_otty_profile() {
        // Otty is a Ghostty fork — same capability profile as Ghostty.
        let profile = TerminalProfile::from_term_program("otty", Multiplexer::None);
        assert_eq!(*profile.terminal(), Terminal::Otty);
        assert_eq!(profile.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(profile.prompt_detection(), PromptDetection::Osc133);
        assert_eq!(profile.multiplexer(), Multiplexer::None);
        assert_eq!(profile.display_name(), "Otty");
    }

    #[test]
    fn test_iterm2_profile() {
        let profile = TerminalProfile::from_term_program("iTerm.app", Multiplexer::None);
        assert_eq!(*profile.terminal(), Terminal::ITerm2);
        assert_eq!(profile.render_strategy(), RenderStrategy::PreRenderBuffer);
        assert_eq!(
            profile.prompt_detection(),
            PromptDetection::ShellIntegration
        );
    }

    #[test]
    fn test_terminal_app_profile() {
        let profile = TerminalProfile::from_term_program("Apple_Terminal", Multiplexer::None);
        assert_eq!(*profile.terminal(), Terminal::TerminalApp);
        assert_eq!(profile.render_strategy(), RenderStrategy::PreRenderBuffer);
        assert_eq!(
            profile.prompt_detection(),
            PromptDetection::ShellIntegration
        );
    }

    #[test]
    fn test_wezterm_profile() {
        let profile = TerminalProfile::from_term_program("WezTerm", Multiplexer::None);
        assert_eq!(*profile.terminal(), Terminal::WezTerm);
        assert_eq!(profile.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(profile.prompt_detection(), PromptDetection::Osc133);
    }

    #[test]
    fn test_alacritty_profile() {
        let profile = TerminalProfile::from_term_program("alacritty", Multiplexer::None);
        assert_eq!(*profile.terminal(), Terminal::Alacritty);
        assert_eq!(profile.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(
            profile.prompt_detection(),
            PromptDetection::ShellIntegration
        );
    }

    #[test]
    fn test_rio_profile() {
        let profile = TerminalProfile::from_term_program("rio", Multiplexer::None);
        assert_eq!(*profile.terminal(), Terminal::Rio);
        assert_eq!(profile.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(profile.prompt_detection(), PromptDetection::Osc133);
    }

    #[test]
    fn test_zed_profile_from_term_program() {
        let profile = TerminalProfile::from_term_program("zed", Multiplexer::None);
        assert_eq!(*profile.terminal(), Terminal::Zed);
        assert_eq!(profile.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(profile.prompt_detection(), PromptDetection::Osc133);
    }

    #[test]
    fn test_vscode_profile_from_term_program() {
        let profile = TerminalProfile::from_term_program("vscode", Multiplexer::None);
        assert_eq!(*profile.terminal(), Terminal::VSCode);
        assert_eq!(profile.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(profile.prompt_detection(), PromptDetection::Osc133);
    }

    #[test]
    fn test_capitalized_vscode_is_unknown() {
        // Match the existing strict-casing policy for other terminals.
        let profile = TerminalProfile::from_term_program("VSCode", Multiplexer::None);
        assert!(matches!(profile.terminal(), Terminal::Unknown(_)));
    }

    #[test]
    fn test_capitalized_zed_is_unknown() {
        // Match the existing strict-casing policy for other terminals.
        let profile = TerminalProfile::from_term_program("Zed", Multiplexer::None);
        assert!(matches!(profile.terminal(), Terminal::Unknown(_)));
    }

    #[test]
    fn test_unknown_terminal_profile() {
        let profile = TerminalProfile::from_term_program("foot", Multiplexer::None);
        assert!(matches!(profile.terminal(), Terminal::Unknown(_)));
        assert_eq!(profile.render_strategy(), RenderStrategy::PreRenderBuffer);
        assert_eq!(
            profile.prompt_detection(),
            PromptDetection::ShellIntegration
        );
    }

    #[test]
    fn test_empty_term_program() {
        let profile = TerminalProfile::from_term_program("", Multiplexer::None);
        assert!(matches!(profile.terminal(), Terminal::Unknown(_)));
        assert_eq!(profile.display_name(), "unknown");
    }

    // -- Display --

    #[test]
    fn test_terminal_display() {
        assert_eq!(Terminal::Ghostty.to_string(), "Ghostty");
        assert_eq!(Terminal::Otty.to_string(), "Otty");
        assert_eq!(Terminal::Kitty.to_string(), "Kitty");
        assert_eq!(Terminal::WezTerm.to_string(), "WezTerm");
        assert_eq!(Terminal::Alacritty.to_string(), "Alacritty");
        assert_eq!(Terminal::Rio.to_string(), "Rio");
        assert_eq!(Terminal::ITerm2.to_string(), "iTerm2");
        assert_eq!(Terminal::TerminalApp.to_string(), "Terminal.app");
        assert_eq!(Terminal::Zed.to_string(), "Zed");
        assert_eq!(Terminal::VSCode.to_string(), "VSCode");
        assert_eq!(Terminal::Rex.to_string(), "Rex");
        assert_eq!(Terminal::Unknown("foo".into()).to_string(), "foo");
    }

    #[test]
    fn test_render_strategy_display() {
        assert!(RenderStrategy::Synchronized
            .to_string()
            .contains("DECSET 2026"));
        assert!(RenderStrategy::PreRenderBuffer
            .to_string()
            .contains("single write"));
    }

    #[test]
    fn test_display_name_with_multiplexer() {
        let profile = TerminalProfile::new(Terminal::Ghostty, Multiplexer::Tmux);
        assert_eq!(profile.display_name(), "Ghostty (via tmux)");
        let profile = TerminalProfile::new(Terminal::Ghostty, Multiplexer::Herdr);
        assert_eq!(profile.display_name(), "Ghostty (via herdr)");
        let profile = TerminalProfile::new(Terminal::Ghostty, Multiplexer::Tuios);
        assert_eq!(profile.display_name(), "Ghostty (via tuios)");
        let profile = TerminalProfile::new(Terminal::ITerm2, Multiplexer::None);
        assert_eq!(profile.display_name(), "iTerm2");
    }

    // -- detect_from_env (direct + multiplexer paths) --

    // Helper: call detect_from_env with only the specified flags set.
    #[allow(clippy::too_many_arguments)]
    fn detect(
        term_program: &str,
        multiplexer: Multiplexer,
        ghostty_res: bool,
        iterm_session: bool,
        kitty_wid: bool,
        wezterm_sock: bool,
        alacritty_sock: bool,
        zed_term: bool,
        vscode_ipc: bool,
    ) -> TerminalProfile {
        TerminalProfile::detect_from_env(
            term_program,
            multiplexer,
            ghostty_res,
            iterm_session,
            kitty_wid,
            wezterm_sock,
            alacritty_sock,
            zed_term,
            vscode_ipc,
        )
    }

    #[test]
    fn test_detect_ghostty_direct() {
        let p = detect(
            "ghostty",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Ghostty);
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_detect_otty_direct() {
        // Otty sets TERM_PROGRAM=otty and no dedicated env var — detected via
        // the TERM_PROGRAM path. It notably does NOT set GHOSTTY_RESOURCES_DIR,
        // so ghostty_res stays false here.
        let p = detect(
            "otty",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Otty);
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_detect_otty_via_tmux_term_program_fallback() {
        // Otty has no dedicated env var for tmux detection (it does not set
        // GHOSTTY_RESOURCES_DIR) — falls back to TERM_PROGRAM, same as Rio.
        let p = detect(
            "otty",
            Multiplexer::Tmux,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Otty);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
        assert_eq!(p.display_name(), "Otty (via tmux)");
    }

    #[test]
    fn test_detect_kitty_direct() {
        // Kitty reports TERM_PROGRAM=xterm-kitty, so detect via KITTY_WINDOW_ID.
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            true,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Kitty);
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_detect_wezterm_direct_via_term_program() {
        let p = detect(
            "WezTerm",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::WezTerm);
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_detect_wezterm_direct_via_socket() {
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            false,
            true,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::WezTerm);
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_detect_alacritty_direct() {
        // Alacritty doesn't set TERM_PROGRAM — detected via ALACRITTY_SOCKET
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            true,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Alacritty);
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_detect_rio_direct() {
        let p = detect(
            "rio",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Rio);
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_detect_zed_direct_via_zed_term() {
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            true,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Zed);
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_detect_zed_via_tmux() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            false,
            false,
            false,
            false,
            true,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Zed);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
        assert_eq!(p.display_name(), "Zed (via tmux)");
    }

    #[test]
    fn test_detect_ghostty_takes_priority_over_zed_via_tmux() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            true,
            false,
            false,
            false,
            false,
            true,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Ghostty);
    }

    #[test]
    fn test_detect_vscode_direct_via_ipc_hook() {
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            false,
            true,
        );
        assert_eq!(*p.terminal(), Terminal::VSCode);
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_detect_vscode_via_tmux() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            false,
            false,
            false,
            false,
            false,
            true,
        );
        assert_eq!(*p.terminal(), Terminal::VSCode);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
        assert_eq!(p.display_name(), "VSCode (via tmux)");
    }

    #[test]
    fn test_detect_kitty_takes_priority_over_vscode() {
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            true,
            false,
            false,
            false,
            true,
        );
        assert_eq!(*p.terminal(), Terminal::Kitty);
    }

    #[test]
    fn test_detect_zed_takes_priority_over_vscode() {
        // ZED_TERM checked before VSCODE_IPC_HOOK_CLI in detect_from_env.
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            true,
            true,
        );
        assert_eq!(*p.terminal(), Terminal::Zed);
    }

    #[test]
    fn test_detect_zed_direct_with_both_zed_term_and_term_program() {
        // Direct path: both ZED_TERM and TERM_PROGRAM=zed set. ZED_TERM is
        // the reliable signal and is checked before the TERM_PROGRAM fallback.
        let p = detect(
            "zed",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            true,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Zed);
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_detect_zed_via_tmux_with_term_program_overwritten() {
        // Inside tmux, TERM_PROGRAM is typically mangled to "tmux-256color".
        // Only ZED_TERM is set — it's the reliable signal inside tmux.
        let p = detect(
            "tmux-256color",
            Multiplexer::Tmux,
            false,
            false,
            false,
            false,
            false,
            true,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Zed);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
    }

    #[test]
    fn test_detect_zed_takes_priority_over_iterm_via_tmux() {
        // ZED_TERM checked before ITERM_SESSION_ID in the tmux branch.
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            true,
            false,
            false,
            false,
            true,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Zed);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
    }

    #[test]
    fn test_detect_tmux_kitty_takes_priority_over_zed() {
        // KITTY_WINDOW_ID checked before ZED_TERM in the tmux branch.
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            false,
            true,
            false,
            false,
            true,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Kitty);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
    }

    #[test]
    fn test_detect_tmux_kitty_takes_priority_over_vscode() {
        // KITTY_WINDOW_ID checked before VSCODE_IPC_HOOK_CLI in the tmux branch.
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            false,
            true,
            false,
            false,
            false,
            true,
        );
        assert_eq!(*p.terminal(), Terminal::Kitty);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
    }

    #[test]
    fn test_detect_vscode_takes_priority_over_iterm_via_tmux() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            true,
            false,
            false,
            false,
            false,
            true,
        );
        assert_eq!(*p.terminal(), Terminal::VSCode);
    }

    #[test]
    fn test_detect_vscode_via_term_program_fallback() {
        // IPC hook missing (rare); TERM_PROGRAM=vscode still triggers detection.
        let p = detect(
            "vscode",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::VSCode);
    }

    #[test]
    fn test_detect_ghostty_via_tmux() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Ghostty);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
        assert_eq!(p.display_name(), "Ghostty (via tmux)");
    }

    #[test]
    fn test_detect_kitty_via_tmux() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            false,
            true,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Kitty);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
        assert_eq!(p.display_name(), "Kitty (via tmux)");
    }

    #[test]
    fn test_detect_wezterm_via_tmux() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            false,
            false,
            true,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::WezTerm);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
        assert_eq!(p.display_name(), "WezTerm (via tmux)");
    }

    #[test]
    fn test_detect_alacritty_via_tmux() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            false,
            false,
            false,
            true,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Alacritty);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
        assert_eq!(p.display_name(), "Alacritty (via tmux)");
    }

    #[test]
    fn test_detect_rio_via_tmux_term_program_fallback() {
        // Rio has no dedicated env var for tmux detection — falls back to TERM_PROGRAM.
        // This documents the expected behavior; if Rio-specific env detection is added
        // later, this test captures the current path.
        let p = detect(
            "rio",
            Multiplexer::Tmux,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Rio);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
    }

    #[test]
    fn test_detect_iterm2_via_tmux() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            true,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::ITerm2);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
        assert_eq!(p.display_name(), "iTerm2 (via tmux)");
    }

    #[test]
    fn test_detect_tmux_ghostty_takes_priority_over_iterm() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            true,
            true,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Ghostty);
    }

    #[test]
    fn test_detect_tmux_ghostty_takes_priority_over_kitty() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            true,
            false,
            true,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Ghostty);
    }

    #[test]
    fn test_detect_tmux_kitty_takes_priority_over_wezterm() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            false,
            true,
            true,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Kitty);
    }

    #[test]
    fn test_detect_direct_kitty_takes_priority_over_wezterm() {
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            true,
            true,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Kitty);
    }

    #[test]
    fn test_detect_direct_wezterm_takes_priority_over_alacritty() {
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            false,
            true,
            true,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::WezTerm);
    }

    #[test]
    fn test_detect_tmux_wezterm_takes_priority_over_alacritty() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            false,
            false,
            true,
            true,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::WezTerm);
    }

    #[test]
    fn test_detect_tmux_alacritty_takes_priority_over_iterm() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            true,
            false,
            false,
            true,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Alacritty);
    }

    #[test]
    fn test_detect_tmux_falls_back_to_term_program() {
        let p = detect(
            "Apple_Terminal",
            Multiplexer::Tmux,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::TerminalApp);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
    }

    #[test]
    fn test_detect_tmux_unknown_terminal() {
        let p = detect(
            "",
            Multiplexer::Tmux,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(matches!(p.terminal(), Terminal::Unknown(_)));
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
    }

    #[test]
    fn test_detect_ghostty_via_herdr() {
        let p = detect(
            "herdr",
            Multiplexer::Herdr,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Ghostty);
        assert_eq!(p.multiplexer(), Multiplexer::Herdr);
        assert_eq!(p.display_name(), "Ghostty (via herdr)");
    }

    #[test]
    fn test_detect_kitty_via_herdr() {
        let p = detect(
            "herdr",
            Multiplexer::Herdr,
            false,
            false,
            true,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Kitty);
        assert_eq!(p.multiplexer(), Multiplexer::Herdr);
    }

    #[test]
    fn test_detect_herdr_without_leaked_env_is_unknown() {
        let p = detect(
            "herdr",
            Multiplexer::Herdr,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Unknown("herdr".into()));
    }

    #[test]
    fn test_detect_ghostty_via_tuios() {
        // tuios leaks the outer terminal's env unchanged, so TERM_PROGRAM and
        // GHOSTTY_RESOURCES_DIR identify the renderer exactly like under herdr.
        let p = detect(
            "ghostty",
            Multiplexer::Tuios,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Ghostty);
        assert_eq!(p.multiplexer(), Multiplexer::Tuios);
        assert_eq!(p.display_name(), "Ghostty (via tuios)");
    }

    #[test]
    fn test_detect_kitty_via_tuios() {
        let p = detect(
            "ghostty",
            Multiplexer::Tuios,
            false,
            false,
            true,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Kitty);
        assert_eq!(p.multiplexer(), Multiplexer::Tuios);
    }

    #[test]
    fn test_detect_tuios_without_leaked_env_is_unknown() {
        let p = detect(
            "tuios",
            Multiplexer::Tuios,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Unknown("tuios".into()));
    }

    #[test]
    fn test_detect_rex_block() {
        // A rex block resolves to Terminal::Rex directly: rex renders with
        // its own embedded core, so there is no outer terminal to infer.
        let p = detect(
            "rex",
            Multiplexer::Rex,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Rex);
        assert_eq!(p.multiplexer(), Multiplexer::Rex);
        assert!(p.is_multiplexer());
        assert_eq!(p.render_strategy(), RenderStrategy::PreRenderBuffer);
        assert_eq!(p.prompt_detection(), PromptDetection::ShellIntegration);
        assert_eq!(p.display_name(), "Rex");
    }

    #[test]
    fn test_detect_rex_ignores_leaked_env() {
        // Leaked GHOSTTY_RESOURCES_DIR describes the terminal the rex server
        // was started from, not the renderer — it must not win.
        let p = detect(
            "rex",
            Multiplexer::Rex,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Rex);
        assert_eq!(p.multiplexer(), Multiplexer::Rex);
    }

    #[test]
    fn test_detect_tmux_inside_rex() {
        // tmux server started from a rex block: tmux keeps precedence, and
        // TERM_PROGRAM=rex (leaked from the block) identifies the renderer.
        let p = detect(
            "rex",
            Multiplexer::Tmux,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Rex);
        assert_eq!(p.multiplexer(), Multiplexer::Tmux);
        assert_eq!(p.display_name(), "Rex (via tmux)");
    }

    #[test]
    fn test_is_multiplexer() {
        assert!(!TerminalProfile::for_ghostty().is_multiplexer());
        let herdr = detect(
            "herdr",
            Multiplexer::Herdr,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(herdr.is_multiplexer());
        let tuios = detect(
            "ghostty",
            Multiplexer::Tuios,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(tuios.is_multiplexer());
        let tmux = detect(
            "",
            Multiplexer::Tmux,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(tmux.is_multiplexer());
        let rex = detect(
            "rex",
            Multiplexer::Rex,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(rex.is_multiplexer());
    }

    // -- Test constructors --

    #[test]
    fn test_for_ghostty() {
        let p = TerminalProfile::for_ghostty();
        assert_eq!(*p.terminal(), Terminal::Ghostty);
        assert_eq!(p.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(p.prompt_detection(), PromptDetection::Osc133);
    }

    #[test]
    fn test_for_otty() {
        let p = TerminalProfile::for_otty();
        assert_eq!(*p.terminal(), Terminal::Otty);
        assert_eq!(p.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(p.prompt_detection(), PromptDetection::Osc133);
    }

    #[test]
    fn test_for_kitty() {
        let p = TerminalProfile::for_kitty();
        assert_eq!(*p.terminal(), Terminal::Kitty);
        assert_eq!(p.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(p.prompt_detection(), PromptDetection::Osc133);
    }

    #[test]
    fn test_for_wezterm() {
        let p = TerminalProfile::for_wezterm();
        assert_eq!(*p.terminal(), Terminal::WezTerm);
        assert_eq!(p.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(p.prompt_detection(), PromptDetection::Osc133);
    }

    #[test]
    fn test_for_alacritty() {
        let p = TerminalProfile::for_alacritty();
        assert_eq!(*p.terminal(), Terminal::Alacritty);
        assert_eq!(p.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(p.prompt_detection(), PromptDetection::ShellIntegration);
    }

    #[test]
    fn test_for_rio() {
        let p = TerminalProfile::for_rio();
        assert_eq!(*p.terminal(), Terminal::Rio);
        assert_eq!(p.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(p.prompt_detection(), PromptDetection::Osc133);
    }

    #[test]
    fn test_for_zed() {
        let p = TerminalProfile::for_zed();
        assert_eq!(*p.terminal(), Terminal::Zed);
        assert_eq!(p.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(p.prompt_detection(), PromptDetection::Osc133);
    }

    #[test]
    fn test_for_vscode() {
        let p = TerminalProfile::for_vscode();
        assert_eq!(*p.terminal(), Terminal::VSCode);
        assert_eq!(p.render_strategy(), RenderStrategy::Synchronized);
        assert_eq!(p.prompt_detection(), PromptDetection::Osc133);
    }

    #[test]
    fn test_for_iterm2() {
        let p = TerminalProfile::for_iterm2();
        assert_eq!(*p.terminal(), Terminal::ITerm2);
        assert_eq!(p.render_strategy(), RenderStrategy::PreRenderBuffer);
    }

    #[test]
    fn test_for_terminal_app() {
        let p = TerminalProfile::for_terminal_app();
        assert_eq!(*p.terminal(), Terminal::TerminalApp);
        assert_eq!(p.render_strategy(), RenderStrategy::PreRenderBuffer);
    }

    #[test]
    fn test_for_unknown() {
        let p = TerminalProfile::for_unknown("foot");
        assert!(matches!(p.terminal(), Terminal::Unknown(s) if s == "foot"));
        assert_eq!(p.render_strategy(), RenderStrategy::PreRenderBuffer);
    }

    // -- Case sensitivity: TERM_PROGRAM matching is exact --

    #[test]
    fn test_capitalized_ghostty_is_unknown() {
        let profile = TerminalProfile::from_term_program("Ghostty", Multiplexer::None);
        assert!(matches!(profile.terminal(), Terminal::Unknown(_)));
    }

    #[test]
    fn test_capitalized_otty_is_unknown() {
        // Otty reports TERM_PROGRAM=otty (lowercase); match the strict-casing
        // policy applied to every other terminal.
        let profile = TerminalProfile::from_term_program("Otty", Multiplexer::None);
        assert!(matches!(profile.terminal(), Terminal::Unknown(_)));
    }

    #[test]
    fn test_lowercase_iterm_is_unknown() {
        let profile = TerminalProfile::from_term_program("iterm.app", Multiplexer::None);
        assert!(matches!(profile.terminal(), Terminal::Unknown(_)));
    }

    #[test]
    fn test_lowercase_apple_terminal_is_unknown() {
        let profile = TerminalProfile::from_term_program("apple_terminal", Multiplexer::None);
        assert!(matches!(profile.terminal(), Terminal::Unknown(_)));
    }

    #[test]
    fn test_lowercase_wezterm_is_unknown() {
        let profile = TerminalProfile::from_term_program("wezterm", Multiplexer::None);
        assert!(matches!(profile.terminal(), Terminal::Unknown(_)));
    }

    #[test]
    fn test_capitalized_alacritty_is_unknown() {
        let profile = TerminalProfile::from_term_program("Alacritty", Multiplexer::None);
        assert!(matches!(profile.terminal(), Terminal::Unknown(_)));
    }

    // -- Empty env var / stale socket / sanitization hardening --

    #[test]
    fn test_empty_env_vars_do_not_trigger_detection() {
        // All flags false simulates empty env vars (the real detect() now
        // treats empty strings as absent).
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(matches!(p.terminal(), Terminal::Unknown(_)));
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_empty_tmux_does_not_trigger_tmux_branch() {
        // Even with ghostty_res true, multiplexer=None should use the direct path.
        let p = detect(
            "ghostty",
            Multiplexer::None,
            true,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert_eq!(*p.terminal(), Terminal::Ghostty);
        assert_eq!(p.multiplexer(), Multiplexer::None);
    }

    #[test]
    fn test_stale_socket_does_not_trigger_wezterm() {
        // has_wezterm_socket=false simulates a non-existent socket path
        // (the real detect() now checks Path::exists()).
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(matches!(p.terminal(), Terminal::Unknown(_)));
    }

    #[test]
    fn test_stale_socket_does_not_trigger_alacritty() {
        // has_alacritty_socket=false simulates a non-existent socket path.
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(matches!(p.terminal(), Terminal::Unknown(_)));
    }

    #[test]
    fn test_stale_ghostty_resources_dir_does_not_trigger_ghostty() {
        // Mirror of test_stale_socket_does_not_trigger_wezterm for
        // GHOSTTY_RESOURCES_DIR: a stale env var pointing at a non-existent
        // path (e.g., from an uninstalled Ghostty) must not be treated as
        // Ghostty. The real detect() resolves has_ghostty_res by checking
        // that the directory exists; simulate that rejection by passing
        // ghostty_res=false. With no other terminal-specific env vars and
        // no TERM_PROGRAM, detection should fall through to Unknown.
        //
        // Deterministic: we drive detect_from_env with explicit flags and
        // never touch the process environment.
        let stale = "/tmp/nonexistent-ghostty-xyz123";
        assert!(
            !std::path::Path::new(stale).exists(),
            "test precondition: {stale} must not exist"
        );
        let p = detect(
            "",
            Multiplexer::None,
            false,
            false,
            false,
            false,
            false,
            false,
            false,
        );
        assert!(
            !matches!(p.terminal(), Terminal::Ghostty),
            "stale GHOSTTY_RESOURCES_DIR should not trigger Ghostty detection"
        );
        assert!(matches!(p.terminal(), Terminal::Unknown(_)));
    }

    #[test]
    fn test_malicious_term_program_sanitized() {
        // ESC sequences should be stripped from Unknown terminal name.
        let malicious = "evil\x1b[31mterm\x1b[0m";
        let profile = TerminalProfile::from_term_program(malicious, Multiplexer::None);
        match profile.terminal() {
            Terminal::Unknown(name) => {
                assert!(!name.contains('\x1b'), "ESC not stripped: {name:?}");
                assert_eq!(name, "evil[31mterm[0m");
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn test_term_program_with_control_chars_sanitized() {
        let nasty = "foo\x07bar\x00baz";
        let profile = TerminalProfile::from_term_program(nasty, Multiplexer::None);
        match profile.terminal() {
            Terminal::Unknown(name) => {
                assert_eq!(name, "foobarbaz");
            }
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    #[test]
    fn test_clean_unknown_term_program_unchanged() {
        let profile = TerminalProfile::from_term_program("foot", Multiplexer::None);
        match profile.terminal() {
            Terminal::Unknown(name) => assert_eq!(name, "foot"),
            other => panic!("expected Unknown, got {other:?}"),
        }
    }

    // -- PromptDetection display --

    #[test]
    fn test_prompt_detection_display() {
        assert!(PromptDetection::Osc133.to_string().contains("133"));
        assert!(PromptDetection::ShellIntegration
            .to_string()
            .contains("7771"));
    }

    #[test]
    fn test_detection_does_not_read_vscode_injection_env_var() {
        // Guard rail: the shell-integration suppression env var is NOT a
        // detection signal. If this file starts reading it, someone is
        // conflating suppression with detection — the two must stay
        // independent so VSCode users without shell integration still
        // get correct detection + OSC 7771 emission.
        //
        // We scan only the production code (above `mod tests`) so that the
        // literal in this test body doesn't trip its own assertion.
        let source = include_str!("lib.rs");
        let prod_src = source
            .split_once("#[cfg(test)]")
            .map(|(before, _)| before)
            .unwrap_or(source);
        let forbidden = concat!("VSCODE_", "INJECTION");
        assert!(
            !prod_src.contains(forbidden),
            "terminal detection must not read the shell-integration suppression env var"
        );
    }
}
