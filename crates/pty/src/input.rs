/// Minimal key event parser for raw terminal stdin bytes.
///
/// Parses known sequences (arrows, PageUp/PageDown, Home/End, Tab, Enter, Escape,
/// Ctrl+Space, Ctrl+/, Ctrl+A through Ctrl+Z) and passes through everything else
/// as Raw bytes.
///
/// Each event is paired with the exact bytes that produced it ([`KeyInput`]),
/// so forwarding an unconsumed key never rewrites it: SS3 vs CSI arrows, Kitty
/// CSI-u modifier/release sequences, and unknown sequences all reach the PTY
/// byte-for-byte.
use std::time::{Duration, Instant};

use parser::{CprOwner, TerminalState};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeyEvent {
    Tab,
    Enter,
    Escape,
    ArrowUp,
    ArrowDown,
    ArrowLeft,
    ArrowRight,
    ArrowUpSs3,
    ArrowDownSs3,
    ArrowLeftSs3,
    ArrowRightSs3,
    PageUp,
    PageDown,
    Home,
    HomeCsiTilde,
    HomeCsi7Tilde,
    HomeSs3,
    End,
    EndCsiTilde,
    EndCsi8Tilde,
    EndSs3,
    CtrlSpace,
    CtrlSlash,
    Ctrl(char),
    Backspace,
    Printable(char),
    /// Cursor Position Report response (CSI row;col R) — 1-indexed.
    CursorPositionReport(u16, u16),
    /// Unknown bytes — forward verbatim to PTY.
    Raw(Vec<u8>),
}

/// One parsed key plus the exact input bytes it came from.
///
/// `raw` is the forwarding payload for pass-through paths: the handler returns
/// it verbatim when it does not consume the key. [`KeyInput::from_event`]
/// synthesizes the canonical legacy encoding for tests and internal callers
/// that only have an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct KeyInput {
    pub event: KeyEvent,
    pub raw: Vec<u8>,
}

impl KeyInput {
    /// Build an input whose raw bytes are the canonical encoding of `event`.
    pub fn from_event(event: KeyEvent) -> Self {
        let raw = key_event_to_bytes(&event);
        Self { event, raw }
    }
}

/// Canonical legacy byte encoding of a key event.
///
/// Only for *synthesized* bytes (accept fill, Enter, provider actions, tests).
/// Forwarding an unconsumed key must use [`KeyInput::raw`] instead, which
/// preserves the original sequence exactly.
pub fn key_event_to_bytes(key: &KeyEvent) -> Vec<u8> {
    match key {
        KeyEvent::Tab => vec![0x09],
        KeyEvent::Enter => vec![0x0D],
        KeyEvent::Escape => vec![0x1B],
        KeyEvent::ArrowUp => vec![0x1B, b'[', b'A'],
        KeyEvent::ArrowDown => vec![0x1B, b'[', b'B'],
        KeyEvent::ArrowRight => vec![0x1B, b'[', b'C'],
        KeyEvent::ArrowLeft => vec![0x1B, b'[', b'D'],
        KeyEvent::ArrowUpSs3 => vec![0x1B, b'O', b'A'],
        KeyEvent::ArrowDownSs3 => vec![0x1B, b'O', b'B'],
        KeyEvent::ArrowRightSs3 => vec![0x1B, b'O', b'C'],
        KeyEvent::ArrowLeftSs3 => vec![0x1B, b'O', b'D'],
        KeyEvent::PageUp => vec![0x1B, b'[', b'5', b'~'],
        KeyEvent::PageDown => vec![0x1B, b'[', b'6', b'~'],
        KeyEvent::Home => vec![0x1B, b'[', b'H'],
        KeyEvent::HomeCsiTilde => vec![0x1B, b'[', b'1', b'~'],
        KeyEvent::HomeCsi7Tilde => vec![0x1B, b'[', b'7', b'~'],
        KeyEvent::HomeSs3 => vec![0x1B, b'O', b'H'],
        KeyEvent::End => vec![0x1B, b'[', b'F'],
        KeyEvent::EndCsiTilde => vec![0x1B, b'[', b'4', b'~'],
        KeyEvent::EndCsi8Tilde => vec![0x1B, b'[', b'8', b'~'],
        KeyEvent::EndSs3 => vec![0x1B, b'O', b'F'],
        KeyEvent::CtrlSpace => vec![0x00],
        KeyEvent::CtrlSlash => vec![0x1F],
        KeyEvent::Backspace => vec![0x7F],
        KeyEvent::Ctrl(c) => {
            if !c.is_ascii_lowercase() {
                tracing::error!(char = ?c, "Ctrl(char) contains non-lowercase ASCII — skipping");
                return Vec::new();
            }
            vec![*c as u8 - 0x60]
        }
        KeyEvent::Printable(c) => {
            let mut buf = [0u8; 4];
            c.encode_utf8(&mut buf).as_bytes().to_vec()
        }
        KeyEvent::CursorPositionReport(_, _) => Vec::new(), // intercepted in proxy
        KeyEvent::Raw(bytes) => bytes.clone(),
    }
}

/// Parse a kitty keyboard protocol CSI u parameter string.
///
/// Format: `codepoint` or `codepoint;modifiers` where the modifier value
/// is `1 + shift(1) + alt(2) + ctrl(4) + super(8)`.
/// Returns `Some(KeyEvent)` for recognized combinations, `None` to fall
/// through to `Raw` passthrough.
fn parse_csi_u(params: &[u8]) -> Option<KeyEvent> {
    let s = std::str::from_utf8(params).ok()?;
    let mut parts = s.splitn(2, ';');
    // First field is the codepoint, optionally with alternate codepoints
    // (`codepoint:shifted:base`) — the unmodified one is what we map.
    let codepoint: u32 = parts.next()?.split(':').next()?.parse().ok()?;
    // Second field is `modifiers[:event-type]`. A present-but-unparseable
    // field must pass through, not silently become "no modifier".
    let (modifiers, event_type) = match parts.next() {
        Some(field) => {
            let mut sub = field.splitn(2, ':');
            let modifiers: u32 = sub.next()?.parse().ok()?;
            let event_type: u32 = match sub.next() {
                Some(t) => t.parse().ok()?,
                None => 1,
            };
            (modifiers, event_type)
        }
        None => (1, 1),
    };
    // Only press (1) and repeat (2) have legacy encodings; release (3) and
    // unknown types must reach the application unchanged.
    if !matches!(event_type, 1 | 2) {
        return None;
    }
    // Decode modifier bits (modifier value = 1 + bitfield).
    let mods = modifiers.checked_sub(1)?;
    // Super/hyper/meta/caps-lock have no legacy encoding.
    if mods & !(1 | 2 | 4) != 0 {
        return None;
    }
    let ctrl = mods & 4 != 0;
    let alt = mods & 2 != 0;
    // Alt combinations have no legacy encoding — forward as Raw.
    if alt {
        return None;
    }
    if ctrl {
        return match codepoint {
            32 => Some(KeyEvent::CtrlSpace),
            47 => Some(KeyEvent::CtrlSlash),
            c @ 97..=122 => Some(KeyEvent::Ctrl(c as u8 as char)),
            c @ 65..=90 => Some(KeyEvent::Ctrl((c as u8 + 32) as char)),
            _ => None,
        };
    }
    // Non-Ctrl keys: any modifier (shift included) is either already reflected
    // in the codepoint for printable keys or has no legacy encoding for
    // Enter/Tab/Backspace/Escape/arrows. Pass modified forms through unchanged.
    if modifiers != 1 {
        return None;
    }
    match codepoint {
        27 => Some(KeyEvent::Escape),
        9 => Some(KeyEvent::Tab),
        13 => Some(KeyEvent::Enter),
        127 => Some(KeyEvent::Backspace),
        cp => char::from_u32(cp)
            .filter(|c| !c.is_control())
            .map(KeyEvent::Printable),
    }
}
/// Parse a buffer of raw stdin bytes into key inputs.
///
/// One read() call can contain multiple keystrokes (e.g. fast typing or
/// paste). This returns them all in order, each carrying its exact source
/// bytes.
pub fn parse_key_inputs(buf: &[u8]) -> Vec<KeyInput> {
    let mut inputs = Vec::new();
    let mut i = 0;
    while i < buf.len() {
        let start = i;
        let event = parse_one(buf, &mut i);
        inputs.push(KeyInput {
            event,
            raw: buf[start..i].to_vec(),
        });
    }
    inputs
}

/// Parse a buffer of raw stdin bytes into key events.
///
/// Convenience wrapper over [`parse_key_inputs`] that drops the raw bytes.
pub fn parse_keys(buf: &[u8]) -> Vec<KeyEvent> {
    parse_key_inputs(buf).into_iter().map(|i| i.event).collect()
}

fn parse_one(buf: &[u8], i: &mut usize) -> KeyEvent {
    match buf[*i] {
        0x00 => {
            *i += 1;
            KeyEvent::CtrlSpace
        }
        0x1F => {
            *i += 1;
            KeyEvent::CtrlSlash
        }
        0x09 => {
            *i += 1;
            KeyEvent::Tab
        }
        0x0D => {
            *i += 1;
            KeyEvent::Enter
        }
        0x7F => {
            *i += 1;
            KeyEvent::Backspace
        }
        0x1B => parse_escape(buf, i),
        b if (0x01..=0x08).contains(&b)
            || (0x0A..=0x0C).contains(&b)
            || (0x0E..=0x1A).contains(&b) =>
        {
            *i += 1;
            KeyEvent::Ctrl((b + 0x60) as char)
        }
        b if (0x20..=0x7E).contains(&b) => {
            *i += 1;
            KeyEvent::Printable(b as char)
        }
        b => {
            *i += 1;
            KeyEvent::Raw(vec![b])
        }
    }
}

/// Parse an escape sequence starting at `*i` (which points at ESC).
///
/// Always advances `*i` past exactly the bytes the returned event covers, so
/// the caller can slice `buf[start..*i]` as the event's raw bytes. A control
/// byte inside a CSI/SS3 prefix is never absorbed: the prefix is emitted as
/// `Raw` and the control byte is parsed on the next iteration (so `ESC [` +
/// Ctrl-C cannot stall Ctrl-C).
fn parse_escape(buf: &[u8], i: &mut usize) -> KeyEvent {
    let start = *i;
    if start + 1 >= buf.len() {
        // Lone ESC at end of buffer.
        *i = buf.len();
        return KeyEvent::Escape;
    }
    match buf[start + 1] {
        b'[' => {
            // CSI: parameter/intermediate bytes 0x20..=0x3F, then one final
            // byte 0x40..=0x7E.
            let mut j = start + 2;
            while j < buf.len() && (0x20..=0x3F).contains(&buf[j]) {
                j += 1;
            }
            if j >= buf.len() {
                *i = buf.len();
                return KeyEvent::Raw(buf[start..].to_vec());
            }
            let final_byte = buf[j];
            if !(0x40..=0x7E).contains(&final_byte) {
                // Control/invalid byte after the prefix: emit the prefix only.
                *i = j;
                return KeyEvent::Raw(buf[start..j].to_vec());
            }
            let params = &buf[start + 2..j];
            j += 1;
            *i = j;
            // Bracketed paste: the body is opaque (Tab/Enter/ESC included)
            // until the end marker, so emit the whole span as one Raw.
            if final_byte == b'~' && params == b"200" {
                return match find_subslice(&buf[j..], b"\x1b[201~") {
                    Some(rel) => {
                        let end = j + rel + 6;
                        *i = end;
                        KeyEvent::Raw(buf[start..end].to_vec())
                    }
                    None => {
                        *i = buf.len();
                        KeyEvent::Raw(buf[start..].to_vec())
                    }
                };
            }
            match final_byte {
                b'A' if params.is_empty() => KeyEvent::ArrowUp,
                b'B' if params.is_empty() => KeyEvent::ArrowDown,
                b'C' if params.is_empty() => KeyEvent::ArrowRight,
                b'D' if params.is_empty() => KeyEvent::ArrowLeft,
                b'H' if params.is_empty() => KeyEvent::Home,
                b'F' if params.is_empty() => KeyEvent::End,
                b'~' => match params {
                    b"1" => KeyEvent::HomeCsiTilde,
                    b"4" => KeyEvent::EndCsiTilde,
                    b"5" => KeyEvent::PageUp,
                    b"6" => KeyEvent::PageDown,
                    b"7" => KeyEvent::HomeCsi7Tilde,
                    b"8" => KeyEvent::EndCsi8Tilde,
                    _ => KeyEvent::Raw(buf[start..j].to_vec()),
                },
                b'R' => match parse_cpr(params) {
                    Some((row, col)) => KeyEvent::CursorPositionReport(row, col),
                    None => KeyEvent::Raw(buf[start..j].to_vec()),
                },
                b'u' => match parse_csi_u(params) {
                    Some(key) => key,
                    None => KeyEvent::Raw(buf[start..j].to_vec()),
                },
                _ => KeyEvent::Raw(buf[start..j].to_vec()),
            }
        }
        b'O' => {
            if start + 2 >= buf.len() {
                *i = buf.len();
                return KeyEvent::Raw(buf[start..].to_vec());
            }
            let b = buf[start + 2];
            if !(0x20..=0x7E).contains(&b) {
                // Control byte after SS3: emit ESC O, leave the byte.
                *i = start + 2;
                return KeyEvent::Raw(buf[start..start + 2].to_vec());
            }
            *i = start + 3;
            match b {
                b'A' => KeyEvent::ArrowUpSs3,
                b'B' => KeyEvent::ArrowDownSs3,
                b'C' => KeyEvent::ArrowRightSs3,
                b'D' => KeyEvent::ArrowLeftSs3,
                b'H' => KeyEvent::HomeSs3,
                b'F' => KeyEvent::EndSs3,
                _ => KeyEvent::Raw(buf[start..start + 3].to_vec()),
            }
        }
        0x1B => {
            // ESC ESC: emit the first as Escape so the second can start a new
            // sequence (`ESC ESC [ A` -> Escape, ArrowUp).
            *i = start + 1;
            KeyEvent::Escape
        }
        _ => {
            // Alt+key: ESC followed by a normal byte.
            *i = start + 2;
            KeyEvent::Raw(buf[start..start + 2].to_vec())
        }
    }
}

fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

fn find_last_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack
        .windows(needle.len())
        .rposition(|window| window == needle)
}

/// Largest unterminated bracketed paste held before it is flushed as Raw.
const MAX_PENDING_PASTE: usize = 1024 * 1024;

#[derive(Debug, Default)]
pub struct KeyParser {
    pending: Vec<u8>,
    /// When `pending` first became non-empty, for [`KeyParser::flush_expired`].
    pending_since: Option<Instant>,
}

impl KeyParser {
    pub fn new() -> Self {
        Self::default()
    }

    /// Parse a chunk, holding any trailing incomplete escape sequence (or
    /// unterminated bracketed paste) until the next chunk arrives.
    pub fn parse_inputs(&mut self, buf: &[u8]) -> Vec<KeyInput> {
        let mut combined = Vec::with_capacity(self.pending.len() + buf.len());
        combined.extend_from_slice(&self.pending);
        combined.extend_from_slice(buf);
        self.pending.clear();

        // A paste that never terminates must not buffer forever.
        if combined.len() > MAX_PENDING_PASTE && paste_start_without_end(&combined) == Some(0) {
            self.pending_since = None;
            return vec![KeyInput {
                event: KeyEvent::Raw(combined.clone()),
                raw: combined,
            }];
        }

        let split = incomplete_sequence_start(&combined).unwrap_or(combined.len());
        let inputs = parse_key_inputs(&combined[..split]);
        if split < combined.len() {
            self.pending.extend_from_slice(&combined[split..]);
            self.pending_since.get_or_insert_with(Instant::now);
        } else {
            self.pending_since = None;
        }
        inputs
    }

    /// Parse a chunk into key events, dropping the raw bytes.
    pub fn parse(&mut self, buf: &[u8]) -> Vec<KeyEvent> {
        self.parse_inputs(buf)
            .into_iter()
            .map(|i| i.event)
            .collect()
    }

    /// Drain any buffered incomplete escape bytes without parsing.
    /// Used when switching to raw forwarding (alt screen) so stale
    /// partial sequences don't prepend the next parsed read.
    pub fn drain_pending(&mut self) -> Vec<u8> {
        self.pending_since = None;
        std::mem::take(&mut self.pending)
    }

    /// Whether an incomplete sequence is currently held.
    pub fn has_pending(&self) -> bool {
        !self.pending.is_empty()
    }

    /// Flush held bytes once they have waited `timeout`: a lone ESC becomes
    /// [`KeyEvent::Escape`], anything else becomes `Raw` with the exact bytes.
    /// Returns empty while the timeout has not elapsed.
    pub fn flush_expired(&mut self, timeout: Duration) -> Vec<KeyInput> {
        if self.pending.is_empty() {
            return Vec::new();
        }
        let Some(since) = self.pending_since else {
            return Vec::new();
        };
        if since.elapsed() < timeout {
            return Vec::new();
        }
        let raw = std::mem::take(&mut self.pending);
        self.pending_since = None;
        let event = if raw == [0x1B] {
            KeyEvent::Escape
        } else {
            KeyEvent::Raw(raw.clone())
        };
        vec![KeyInput { event, raw }]
    }
}

/// Start of a trailing incomplete sequence in `buf`, if any.
///
/// Holds a lone `ESC`, `ESC [` followed only by parameter/intermediate bytes,
/// `ESC O` awaiting its final byte, and an unterminated bracketed paste from
/// its start marker.
fn incomplete_sequence_start(buf: &[u8]) -> Option<usize> {
    if let Some(start) = paste_start_without_end(buf) {
        return Some(start);
    }
    let esc = buf.iter().rposition(|&b| b == 0x1B)?;
    match &buf[esc..] {
        [0x1B] => Some(esc),
        [0x1B, b'[', rest @ ..] if rest.iter().all(|b| (0x20..=0x3F).contains(b)) => Some(esc),
        [0x1B, b'O'] => Some(esc),
        _ => None,
    }
}

/// Start of the last `ESC[200~` that has no `ESC[201~` after it.
fn paste_start_without_end(buf: &[u8]) -> Option<usize> {
    let start = find_last_subslice(buf, b"\x1b[200~")?;
    find_subslice(&buf[start + 6..], b"\x1b[201~")
        .is_none()
        .then_some(start)
}

/// Streaming filter that keeps CPR (cursor position report) responses aligned
/// with their owners on the raw-forwarding path.
///
/// The parsed path dispatches [`KeyEvent::CursorPositionReport`] to the
/// proxy's ownership logic; raw forwarding bypasses the key parser entirely,
/// so this filter recognizes `CSI <row>;<col> R` in the byte stream and
/// consults the same queue: `Ours` responses are dropped, `Shell` (or an
/// empty queue) responses are forwarded unchanged.
///
/// Only a potential incomplete CPR prefix at a chunk boundary is buffered, and
/// only while the queue is non-empty — with nothing outstanding no response can
/// arrive, so ordinary input is never delayed.
#[derive(Debug, Default)]
pub struct CprResponseFilter {
    pending: Vec<u8>,
}

impl CprResponseFilter {
    pub fn filter(&mut self, state: &mut TerminalState, buf: &[u8]) -> Vec<u8> {
        let mut combined = Vec::with_capacity(self.pending.len() + buf.len());
        combined.extend_from_slice(&self.pending);
        combined.extend_from_slice(buf);
        self.pending.clear();

        let mut out = Vec::with_capacity(combined.len());
        let mut i = 0;
        while i < combined.len() {
            if combined[i] == 0x1B {
                match classify_cpr_prefix(&combined[i..]) {
                    CprPrefix::Complete(len) => {
                        match state.claim_next_cpr() {
                            Some(CprOwner::Ours) => {} // consume our own response
                            _ => out.extend_from_slice(&combined[i..i + len]),
                        }
                        i += len;
                        continue;
                    }
                    CprPrefix::Incomplete if state.cpr_queue_len() > 0 => {
                        self.pending.extend_from_slice(&combined[i..]);
                        break;
                    }
                    _ => {}
                }
            }
            out.push(combined[i]);
            i += 1;
        }
        out
    }

    /// Take any bytes held as a potential incomplete CPR prefix.
    ///
    /// Call when leaving the raw-forwarding path: the held bytes belong to
    /// the user's input stream and must be re-parsed in order, not emitted
    /// later in front of a future raw chunk.
    pub fn drain_pending(&mut self) -> Vec<u8> {
        std::mem::take(&mut self.pending)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CprPrefix {
    /// `ESC [ digits ; digits R` of this length.
    Complete(usize),
    /// The bytes so far could still become a CPR response.
    Incomplete,
    NotCpr,
}

fn classify_cpr_prefix(bytes: &[u8]) -> CprPrefix {
    debug_assert_eq!(bytes.first(), Some(&0x1B));
    if bytes.len() == 1 {
        return CprPrefix::Incomplete;
    }
    if bytes[1] != b'[' {
        return CprPrefix::NotCpr;
    }
    let mut j = 2;
    let mut row_digits = 0;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
        row_digits += 1;
    }
    if row_digits == 0 {
        return if j >= bytes.len() {
            CprPrefix::Incomplete
        } else {
            CprPrefix::NotCpr
        };
    }
    if j >= bytes.len() {
        return CprPrefix::Incomplete;
    }
    if bytes[j] != b';' {
        return CprPrefix::NotCpr;
    }
    j += 1;
    let mut col_digits = 0;
    while j < bytes.len() && bytes[j].is_ascii_digit() {
        j += 1;
        col_digits += 1;
    }
    if col_digits == 0 {
        return if j >= bytes.len() {
            CprPrefix::Incomplete
        } else {
            CprPrefix::NotCpr
        };
    }
    if j >= bytes.len() {
        return CprPrefix::Incomplete;
    }
    if bytes[j] != b'R' {
        return CprPrefix::NotCpr;
    }
    CprPrefix::Complete(j + 1)
}

/// Parse a CPR parameter slice like b"15;1" into (row, col).
/// Returns None if the format doesn't match.
fn parse_cpr(params: &[u8]) -> Option<(u16, u16)> {
    let s = std::str::from_utf8(params).ok()?;
    let (row_s, col_s) = s.split_once(';')?;
    let row = row_s.parse::<u16>().ok()?;
    let col = col_s.parse::<u16>().ok()?;
    Some((row, col))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_printable_chars() {
        let events = parse_keys(b"abc");
        assert_eq!(
            events,
            vec![
                KeyEvent::Printable('a'),
                KeyEvent::Printable('b'),
                KeyEvent::Printable('c'),
            ]
        );
    }

    #[test]
    fn test_tab() {
        let events = parse_keys(b"\x09");
        assert_eq!(events, vec![KeyEvent::Tab]);
    }

    #[test]
    fn test_enter() {
        let events = parse_keys(b"\x0D");
        assert_eq!(events, vec![KeyEvent::Enter]);
    }

    #[test]
    fn test_backspace() {
        let events = parse_keys(b"\x7F");
        assert_eq!(events, vec![KeyEvent::Backspace]);
    }

    #[test]
    fn test_ctrl_space() {
        let events = parse_keys(b"\x00");
        assert_eq!(events, vec![KeyEvent::CtrlSpace]);
    }

    #[test]
    fn test_arrow_keys_csi() {
        assert_eq!(parse_keys(b"\x1B[A"), vec![KeyEvent::ArrowUp]);
        assert_eq!(parse_keys(b"\x1B[B"), vec![KeyEvent::ArrowDown]);
        assert_eq!(parse_keys(b"\x1B[C"), vec![KeyEvent::ArrowRight]);
        assert_eq!(parse_keys(b"\x1B[D"), vec![KeyEvent::ArrowLeft]);
    }

    #[test]
    fn test_page_up_csi_tilde() {
        assert_eq!(parse_keys(b"\x1B[5~"), vec![KeyEvent::PageUp]);
    }

    #[test]
    fn test_page_down_csi_tilde() {
        assert_eq!(parse_keys(b"\x1B[6~"), vec![KeyEvent::PageDown]);
    }

    #[test]
    fn test_home_csi_letter() {
        assert_eq!(parse_keys(b"\x1B[H"), vec![KeyEvent::Home]);
    }

    #[test]
    fn test_end_csi_letter() {
        assert_eq!(parse_keys(b"\x1B[F"), vec![KeyEvent::End]);
    }

    #[test]
    fn test_home_csi_tilde_synonym() {
        assert_eq!(parse_keys(b"\x1B[1~"), vec![KeyEvent::HomeCsiTilde]);
        assert_eq!(parse_keys(b"\x1B[7~"), vec![KeyEvent::HomeCsi7Tilde]);
    }

    #[test]
    fn test_end_csi_tilde_synonym() {
        assert_eq!(parse_keys(b"\x1B[4~"), vec![KeyEvent::EndCsiTilde]);
        assert_eq!(parse_keys(b"\x1B[8~"), vec![KeyEvent::EndCsi8Tilde]);
    }

    #[test]
    fn test_arrow_keys_ss3() {
        assert_eq!(parse_keys(b"\x1BOA"), vec![KeyEvent::ArrowUpSs3]);
        assert_eq!(parse_keys(b"\x1BOB"), vec![KeyEvent::ArrowDownSs3]);
        assert_eq!(parse_keys(b"\x1BOC"), vec![KeyEvent::ArrowRightSs3]);
        assert_eq!(parse_keys(b"\x1BOD"), vec![KeyEvent::ArrowLeftSs3]);
    }

    #[test]
    fn arrow_keys_round_trip_byte_identical() {
        // Parser -> re-encode must preserve the exact on-wire bytes so SS3
        // sequences (application cursor-keys mode) are not rewritten to CSI.
        for (bytes, key) in [
            (b"\x1BOA".to_vec(), KeyEvent::ArrowUpSs3),
            (b"\x1BOB".to_vec(), KeyEvent::ArrowDownSs3),
            (b"\x1BOC".to_vec(), KeyEvent::ArrowRightSs3),
            (b"\x1BOD".to_vec(), KeyEvent::ArrowLeftSs3),
            (b"\x1B[A".to_vec(), KeyEvent::ArrowUp),
            (b"\x1B[B".to_vec(), KeyEvent::ArrowDown),
            (b"\x1B[C".to_vec(), KeyEvent::ArrowRight),
            (b"\x1B[D".to_vec(), KeyEvent::ArrowLeft),
        ] {
            assert_eq!(parse_keys(&bytes), vec![key.clone()]);
            assert_eq!(crate::handler::key_to_bytes(&key), bytes);
        }
    }

    #[test]
    fn test_home_ss3() {
        assert_eq!(parse_keys(b"\x1BOH"), vec![KeyEvent::HomeSs3]);
    }

    #[test]
    fn test_end_ss3() {
        assert_eq!(parse_keys(b"\x1BOF"), vec![KeyEvent::EndSs3]);
    }

    #[test]
    fn test_standalone_escape() {
        let events = parse_keys(b"\x1B");
        assert_eq!(events, vec![KeyEvent::Escape]);
    }

    #[test]
    fn test_unknown_csi_passthrough() {
        // e.g. ESC [ 1 ; 5 C (Ctrl+Right in some terminals)
        let raw = b"\x1B[1;5C";
        let events = parse_keys(raw);
        assert_eq!(events.len(), 1);
        match &events[0] {
            KeyEvent::Raw(bytes) => assert_eq!(bytes, raw),
            other => panic!("expected Raw, got {:?}", other),
        }
    }

    #[test]
    fn test_paged_then_typed() {
        assert_eq!(
            parse_keys(b"\x1B[5~a"),
            vec![KeyEvent::PageUp, KeyEvent::Printable('a')]
        );
    }

    #[test]
    fn test_stateful_parser_buffers_split_page_up() {
        let mut parser = KeyParser::new();

        assert!(parser.parse(b"\x1B[5").is_empty());
        assert_eq!(parser.parse(b"~"), vec![KeyEvent::PageUp]);
    }

    #[test]
    fn test_stateful_parser_buffers_split_ss3_home() {
        let mut parser = KeyParser::new();

        assert!(parser.parse(b"\x1BO").is_empty());
        assert_eq!(parser.parse(b"H"), vec![KeyEvent::HomeSs3]);
    }

    #[test]
    fn test_stateful_parser_keeps_complete_prefix_before_split_sequence() {
        let mut parser = KeyParser::new();

        assert_eq!(parser.parse(b"a\x1B[6"), vec![KeyEvent::Printable('a')]);
        assert_eq!(
            parser.parse(b"~b"),
            vec![KeyEvent::PageDown, KeyEvent::Printable('b')]
        );
    }

    #[test]
    fn test_mixed_input() {
        // "a" then ArrowUp then "b"
        let events = parse_keys(b"a\x1B[Ab");
        assert_eq!(
            events,
            vec![
                KeyEvent::Printable('a'),
                KeyEvent::ArrowUp,
                KeyEvent::Printable('b'),
            ]
        );
    }

    #[test]
    fn test_empty_input() {
        let events = parse_keys(b"");
        assert!(events.is_empty());
    }

    #[test]
    fn test_cpr_response_parsed() {
        // CSI 15;1 R — cursor at row 15, col 1
        let events = parse_keys(b"\x1b[15;1R");
        assert_eq!(events, vec![KeyEvent::CursorPositionReport(15, 1)]);
    }

    #[test]
    fn test_cpr_response_large_values() {
        let events = parse_keys(b"\x1b[100;200R");
        assert_eq!(events, vec![KeyEvent::CursorPositionReport(100, 200)]);
    }

    #[test]
    fn test_cpr_mixed_with_typing() {
        // User types 'a', then CPR arrives, then user types 'b'
        let events = parse_keys(b"a\x1b[5;10Rb");
        assert_eq!(
            events,
            vec![
                KeyEvent::Printable('a'),
                KeyEvent::CursorPositionReport(5, 10),
                KeyEvent::Printable('b'),
            ]
        );
    }

    #[test]
    fn test_ctrl_slash() {
        let events = parse_keys(b"\x1F");
        assert_eq!(events, vec![KeyEvent::CtrlSlash]);
    }

    #[test]
    fn test_alt_key_passthrough() {
        // Alt+a = ESC a — should be Raw
        let events = parse_keys(b"\x1Ba");
        assert_eq!(events.len(), 1);
        match &events[0] {
            KeyEvent::Raw(bytes) => assert_eq!(bytes, b"\x1Ba"),
            other => panic!("expected Raw, got {:?}", other),
        }
    }

    #[test]
    fn test_ctrl_letters() {
        assert_eq!(parse_keys(b"\x01"), vec![KeyEvent::Ctrl('a')]);
        assert_eq!(parse_keys(b"\x04"), vec![KeyEvent::Ctrl('d')]);
        assert_eq!(parse_keys(b"\x03"), vec![KeyEvent::Ctrl('c')]);
        assert_eq!(parse_keys(b"\x1A"), vec![KeyEvent::Ctrl('z')]);
    }

    #[test]
    fn test_ctrl_mixed_with_printable() {
        let events = parse_keys(b"a\x04b");
        assert_eq!(
            events,
            vec![
                KeyEvent::Printable('a'),
                KeyEvent::Ctrl('d'),
                KeyEvent::Printable('b'),
            ]
        );
    }

    #[test]
    fn test_kitty_csi_u_ctrl_slash() {
        // CSI 47;5 u = ctrl+/ (codepoint 47, modifier 5 = 1+ctrl)
        let events = parse_keys(b"\x1b[47;5u");
        assert_eq!(events, vec![KeyEvent::CtrlSlash]);
    }

    #[test]
    fn test_kitty_csi_u_ctrl_letter() {
        // CSI 111;5 u = ctrl+o (codepoint 111 = 'o', modifier 5 = 1+ctrl)
        let events = parse_keys(b"\x1b[111;5u");
        assert_eq!(events, vec![KeyEvent::Ctrl('o')]);
    }

    #[test]
    fn test_kitty_csi_u_plain_char() {
        // CSI 97 u = 'a' (codepoint 97, no modifier)
        let events = parse_keys(b"\x1b[97u");
        assert_eq!(events, vec![KeyEvent::Printable('a')]);
    }

    #[test]
    fn test_kitty_csi_u_ctrl_space() {
        // CSI 32;5 u = ctrl+space
        let events = parse_keys(b"\x1b[32;5u");
        assert_eq!(events, vec![KeyEvent::CtrlSpace]);
    }

    #[test]
    fn test_kitty_csi_u_alt_falls_through_to_raw() {
        // CSI 97;3 u = alt+a (modifier 3 = 1+alt) — no legacy encoding, Raw
        let events = parse_keys(b"\x1b[97;3u");
        assert_eq!(events, vec![KeyEvent::Raw(b"\x1b[97;3u".to_vec())]);
    }

    #[test]
    fn test_kitty_csi_u_mixed_with_legacy() {
        // ctrl+/ via Kitty CSI u followed by legacy ctrl+c
        let events = parse_keys(b"\x1b[47;5u\x03");
        assert_eq!(events, vec![KeyEvent::CtrlSlash, KeyEvent::Ctrl('c')]);
    }

    #[test]
    fn kitty_csi_u_press_with_event_type_parses() {
        assert_eq!(parse_keys(b"\x1b[99;5:1u"), vec![KeyEvent::Ctrl('c')]);
    }

    #[test]
    fn kitty_csi_u_release_passes_through() {
        let raw = b"\x1b[99;5:3u";
        assert_eq!(parse_keys(raw), vec![KeyEvent::Raw(raw.to_vec())]);
    }

    #[test]
    fn kitty_csi_u_unsupported_modifier_passes_through() {
        // Super (bit 8) has no legacy encoding.
        let raw = b"\x1b[99;9u";
        assert_eq!(parse_keys(raw), vec![KeyEvent::Raw(raw.to_vec())]);
        // An unparseable modifier field must not degrade to "no modifier".
        let raw = b"\x1b[99;:1u";
        assert_eq!(parse_keys(raw), vec![KeyEvent::Raw(raw.to_vec())]);
    }

    #[test]
    fn stateful_parser_joins_split_escape() {
        let mut parser = KeyParser::new();
        assert!(parser.parse(b"\x1b").is_empty());
        assert_eq!(parser.parse(b"[A"), vec![KeyEvent::ArrowUp]);
    }

    #[test]
    fn pending_csi_does_not_swallow_ctrl_c() {
        let mut parser = KeyParser::new();
        assert!(parser.parse(b"\x1b[").is_empty());
        let inputs = parser.parse_inputs(b"\x03");
        assert_eq!(
            inputs,
            vec![
                KeyInput {
                    event: KeyEvent::Raw(b"\x1b[".to_vec()),
                    raw: b"\x1b[".to_vec(),
                },
                KeyInput {
                    event: KeyEvent::Ctrl('c'),
                    raw: b"\x03".to_vec(),
                },
            ]
        );
    }

    #[test]
    fn double_escape_then_arrow() {
        assert_eq!(
            parse_keys(b"\x1b\x1b[A"),
            vec![KeyEvent::Escape, KeyEvent::ArrowUp]
        );
    }

    #[test]
    fn bracketed_paste_is_one_raw_input() {
        let raw = b"\x1b[200~a\tb\nc\x1b[201~";
        let inputs = parse_key_inputs(raw);
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].event, KeyEvent::Raw(raw.to_vec()));
        assert_eq!(inputs[0].raw, raw.to_vec());
    }

    #[test]
    fn split_bracketed_paste_is_held_until_end() {
        let mut parser = KeyParser::new();
        assert!(parser.parse_inputs(b"\x1b[200~a\tb").is_empty());
        let inputs = parser.parse_inputs(b"\x1b[201~");
        assert_eq!(inputs.len(), 1);
        assert_eq!(inputs[0].raw, b"\x1b[200~a\tb\x1b[201~".to_vec());
        assert_eq!(inputs[0].event, KeyEvent::Raw(inputs[0].raw.clone()));
    }

    #[test]
    fn escape_timeout_flushes_pending() {
        let mut parser = KeyParser::new();
        assert!(parser.parse(b"\x1b").is_empty());
        assert!(parser.has_pending());
        assert!(parser.flush_expired(Duration::from_secs(60)).is_empty());
        std::thread::sleep(Duration::from_millis(30));
        let flushed = parser.flush_expired(Duration::from_millis(25));
        assert_eq!(
            flushed,
            vec![KeyInput {
                event: KeyEvent::Escape,
                raw: vec![0x1B],
            }]
        );
        assert!(!parser.has_pending());
    }

    #[test]
    fn escape_timeout_flushes_partial_csi_as_raw() {
        let mut parser = KeyParser::new();
        assert!(parser.parse(b"\x1b[").is_empty());
        std::thread::sleep(Duration::from_millis(30));
        let flushed = parser.flush_expired(Duration::from_millis(25));
        assert_eq!(
            flushed,
            vec![KeyInput {
                event: KeyEvent::Raw(b"\x1b[".to_vec()),
                raw: b"\x1b[".to_vec(),
            }]
        );
    }

    #[test]
    fn cpr_filter_strips_ours_and_keeps_shell() {
        let mut state = TerminalState::new(24, 80);
        let mut filter = CprResponseFilter::default();
        state.enqueue_cpr(CprOwner::Ours);
        assert_eq!(filter.filter(&mut state, b"a\x1b[5;10Rb"), b"ab");
        state.enqueue_cpr(CprOwner::Shell);
        assert_eq!(filter.filter(&mut state, b"\x1b[7;8R"), b"\x1b[7;8R");
        // Empty queue: forwarded defensively.
        assert_eq!(filter.filter(&mut state, b"\x1b[9;1R"), b"\x1b[9;1R");
    }

    #[test]
    fn cpr_filter_buffers_split_prefix() {
        let mut state = TerminalState::new(24, 80);
        let mut filter = CprResponseFilter::default();
        state.enqueue_cpr(CprOwner::Ours);
        assert_eq!(filter.filter(&mut state, b"\x1b[5;"), b"");
        assert_eq!(filter.filter(&mut state, b"10R"), b"");
        assert_eq!(state.cpr_queue_len(), 0);
    }

    #[test]
    fn cpr_filter_never_buffers_without_outstanding_request() {
        let mut state = TerminalState::new(24, 80);
        let mut filter = CprResponseFilter::default();
        // A lone ESC with nothing outstanding must pass through immediately.
        assert_eq!(filter.filter(&mut state, b"\x1b"), b"\x1b");
    }
}
