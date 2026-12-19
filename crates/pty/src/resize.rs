use anyhow::Result;

#[derive(Debug, Clone, Copy)]
pub struct TerminalSize {
    pub rows: u16,
    pub cols: u16,
}

pub fn get_terminal_size() -> Result<TerminalSize> {
    let (cols, rows) = crossterm::terminal::size()?;
    // A 0-row/0-col report (detached tty, mid-resize race) would poison
    // TIOCSWINSZ and the parser's screen geometry; every consumer assumes at
    // least one row and column.
    Ok(TerminalSize {
        rows: rows.max(1),
        cols: cols.max(1),
    })
}
