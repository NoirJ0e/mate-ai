// TUI client (M3, first client). ratatui immediate-mode: we own the event
// loop, so the keyboard is read *while the agent works* — that is what makes
// /stop and message-pending possible at all (the REPL cannot: nobody reads
// stdin during the ReAct loop — bug-track.md #4).
//
// Stack (backlog M3): ratatui 0.30 + crossterm 0.29 (event-stream) +
// ratatui-textarea 0.9. crossterm's EventStream implements futures_core::Stream,
// so tokio_stream's StreamExt works without pulling in `futures`.
//
// Interrupt protocol (user decision 2026-08-08): the TUI does NOT rely on
// SIGINT (raw mode makes ctrl-c a key event, and in a pty/pipe there may be no
// signal delivery at all — bug-1). Ctrl-C = stop, Ctrl-D = quit. Input flows
// UI → Agent as UiCommand, output flows Agent → UI as AgentEvent. This channel
// pair is the pre-daemon shape: M3 swaps it for JSON-RPC over a socket and the
// enum variants translate 1:1.
//
// Rendering is deliberately dumb: every frame re-wraps the whole transcript.
// ponytail: O(history) per frame, fine at chat volume — switch to a cached
// wrap keyed on (width, len) if a long session ever feels sluggish.

use anyhow::Result;
use crossterm::event::{Event, KeyCode, KeyEventKind, KeyModifiers, MouseEventKind};
use ratatui::layout::{Constraint, Layout};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, Paragraph};
use ratatui::{DefaultTerminal, Frame};
use ratatui_textarea::{TextArea, WrapMode};
use std::time::{Duration, Instant};
use tokio::sync::mpsc;
use tokio_stream::StreamExt;
use unicode_width::UnicodeWidthChar;

/// Redraw cadence while the agent is working (spinner + elapsed clock). Idle
/// frames are event-driven, so this timer only runs during a turn.
const TICK: Duration = Duration::from_millis(120);
const SPINNER: [&str; 10] = ["⠋", "⠙", "⠹", "⠸", "⠼", "⠴", "⠦", "⠧", "⠇", "⠏"];
/// Max input box height in text rows before it stops growing and scrolls.
const INPUT_MAX_ROWS: usize = 8;
/// Chat lines per wheel notch (the usual terminal convention).
const WHEEL_LINES: isize = 3;
/// Rows kept from a collapsible entry (tool call / tool result) before the
/// rest is folded behind a "+N lines" marker. Rows rather than a character
/// count so the fold adapts to the pane width.
const COLLAPSE_ROWS: usize = 2;

/// One entry in the chat pane. Kinds drive colour and gutter marker; the
/// daemon protocol will later carry richer structure, keep the enum closed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ChatLineKind {
    User,
    Assistant,
    Thinking,
    Tool,
    /// What the tool printed back. Collapsed by default — a single `read_file`
    /// can be thousands of lines and would bury the conversation.
    ToolResult,
    System,
    Error,
}

impl ChatLineKind {
    /// Kinds that are folded to `COLLAPSE_ROWS` until the user expands them.
    fn collapsible(self) -> bool {
        matches!(self, Self::Tool | Self::ToolResult)
    }

    /// (gutter marker for the first line, style). Continuation lines are
    /// indented by the marker's width so wrapped text stays aligned.
    fn decor(self) -> (&'static str, Style) {
        match self {
            Self::User => (
                "› ",
                Style::default()
                    .fg(Color::Cyan)
                    .add_modifier(Modifier::BOLD),
            ),
            Self::Assistant => ("  ", Style::default()),
            Self::Thinking => (
                "  ",
                Style::default()
                    .fg(Color::DarkGray)
                    .add_modifier(Modifier::ITALIC),
            ),
            Self::Tool => ("  ", Style::default().fg(Color::Yellow)),
            Self::ToolResult => ("  ", Style::default().fg(Color::DarkGray)),
            Self::System => ("  ", Style::default().fg(Color::Blue)),
            Self::Error => (
                "! ",
                Style::default().fg(Color::Red).add_modifier(Modifier::BOLD),
            ),
        }
    }
}

/// User input / control, UI task → Agent task. Order is preserved by the
/// channel; Stop outranks Message by contract (see the agent loop in main.rs).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum UiCommand {
    Message(String),
    Stop,
    Quit,
}

/// Agent output, Agent task → UI task.
#[derive(Debug, Clone)]
pub enum AgentEvent {
    /// A complete line to append.
    Chat(ChatLineKind, String),
    /// Streaming fragment: appended to the open entry of this kind, or starts
    /// one. Kept separate from Chat so a half-streamed answer is never
    /// mistaken for a finished one.
    Delta(ChatLineKind, String),
    /// The open entry of this kind is complete.
    DeltaEnd(ChatLineKind),
    Tokens {
        turn: u64,
        session: u64,
    },
    /// A turn started / finished — drives the spinner and the elapsed clock.
    Busy(bool),
}

struct Msg {
    kind: ChatLineKind,
    text: String,
    /// still receiving deltas — the next Delta of this kind appends here
    open: bool,
}

pub struct Tui {
    messages: Vec<Msg>,
    input: TextArea<'static>,
    model: String,
    quit: bool,
    /// index of the first visible wrapped line
    scroll: usize,
    /// pinned to the bottom; any scroll-up unpins, returning to the bottom repins
    follow: bool,
    busy: Option<Instant>,
    /// tool calls/results shown in full. ponytail: one global toggle, not a
    /// per-entry one — that needs a selection cursor in the pane, which is
    /// worth building only if expanding everything turns out to be annoying.
    expanded: bool,
    turn_tokens: u64,
    session_tokens: u64,
    /// last frame's (total wrapped lines, viewport height) — the key handler
    /// needs them to clamp scrolling, and only the draw knows the width
    view: (usize, usize),
}

/// Terminal input modes `ratatui::init()` does not turn on:
///
/// * **Kitty keyboard protocol** — what makes Shift+Enter distinguishable from
///   plain Enter (a legacy terminal sends the same byte for both, so the
///   modifier never reaches us at all). DISAMBIGUATE_ESCAPE_CODES only;
///   REPORT_EVENT_TYPES would add key-release traffic we just drop.
/// * **Mouse capture** — required for wheel events. Note the cost: while
///   captured, drag-select belongs to us, so selecting text for the system
///   clipboard needs the terminal's override (Shift-drag in most).
///
/// Both are pushed unconditionally, on purpose: crossterm's
/// `supports_keyboard_enhancement` probe writes a query and *blocks up to 2s*
/// for a reply that a terminal without support never sends (measured: a bare
/// pty sat blank for the whole timeout). Terminals that don't know these CSI
/// sequences ignore them, so pushing blind costs nothing.
pub fn enable_input_extras() {
    use crossterm::event::{
        EnableMouseCapture, KeyboardEnhancementFlags, PushKeyboardEnhancementFlags,
    };
    let _ = crossterm::execute!(
        std::io::stdout(),
        PushKeyboardEnhancementFlags(KeyboardEnhancementFlags::DISAMBIGUATE_ESCAPE_CODES),
        EnableMouseCapture,
    );
}

/// Undo `enable_input_extras`. Must run before the process exits or a terminal
/// that *did* accept them leaks the modes into the shell.
pub fn disable_input_extras() {
    let _ = crossterm::execute!(
        std::io::stdout(),
        crossterm::event::DisableMouseCapture,
        crossterm::event::PopKeyboardEnhancementFlags,
    );
}

impl Tui {
    pub fn new(model: &str) -> Self {
        let mut input = TextArea::default();
        input.set_wrap_mode(WrapMode::WordOrGlyph);
        // hint the key that works everywhere; /help lists the rest
        input.set_placeholder_text("ask mate…  (Enter send · Alt+Enter newline · /help)");
        input.set_placeholder_style(Style::default().fg(Color::DarkGray));
        input.set_cursor_style(Style::default().add_modifier(Modifier::REVERSED));
        input.set_cursor_line_style(Style::default()); // default underlines the whole line
        input.set_block(dim_block().title(Span::styled(
            " input ",
            Style::default().fg(Color::DarkGray),
        )));
        Self {
            messages: Vec::new(),
            input,
            model: model.to_string(),
            quit: false,
            scroll: 0,
            follow: true,
            busy: None,
            expanded: false,
            turn_tokens: 0,
            session_tokens: 0,
            view: (0, 1),
        }
    }

    pub fn push(&mut self, kind: ChatLineKind, text: impl Into<String>) {
        self.close_open();
        self.messages.push(Msg {
            kind,
            text: text.into(),
            open: false,
        });
    }

    fn close_open(&mut self) {
        if let Some(m) = self.messages.last_mut() {
            m.open = false;
        }
    }

    fn apply(&mut self, ev: AgentEvent) {
        match ev {
            AgentEvent::Chat(kind, text) => self.push(kind, text),
            AgentEvent::Delta(kind, s) => match self.messages.last_mut() {
                Some(m) if m.open && m.kind == kind => m.text.push_str(&s),
                _ => {
                    self.close_open();
                    self.messages.push(Msg {
                        kind,
                        text: s,
                        open: true,
                    });
                }
            },
            AgentEvent::DeltaEnd(kind) => {
                if let Some(m) = self.messages.last_mut()
                    && m.kind == kind
                {
                    m.open = false;
                }
            }
            AgentEvent::Tokens { turn, session } => {
                self.turn_tokens = turn;
                self.session_tokens = session;
            }
            AgentEvent::Busy(b) => self.busy = b.then(Instant::now),
        }
    }

    /// Run the UI until Ctrl-D. Three wake-up sources: the keyboard, the agent
    /// channel, and (only while a turn runs) the spinner tick.
    pub async fn run(
        &mut self,
        terminal: &mut DefaultTerminal,
        to_agent: mpsc::Sender<UiCommand>,
        mut from_agent: mpsc::UnboundedReceiver<AgentEvent>,
    ) -> Result<()> {
        self.push(
            ChatLineKind::System,
            format!("mate v0.4 — {}", self.model.clone()),
        );
        let mut events = crossterm::event::EventStream::new();
        let mut tick = tokio::time::interval(TICK);
        tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
        terminal.draw(|frame| self.ui(frame))?;
        while !self.quit {
            // mouse capture delivers motion events too, and a redraw re-wraps
            // the whole transcript — so events that change nothing skip it
            let mut dirty = true;
            tokio::select! {
                event = events.next() => match event {
                    Some(Ok(event)) => dirty = self.handle(event, &to_agent).await?,
                    Some(Err(e)) => return Err(e.into()),
                    None => break, // stdin closed
                },
                ev = from_agent.recv() => match ev {
                    Some(ev) => {
                        self.apply(ev);
                        // deltas arrive per token: drain the queue and redraw
                        // once, instead of one full re-wrap per token
                        while let Ok(ev) = from_agent.try_recv() {
                            self.apply(ev);
                        }
                    }
                    None => break, // agent task gone
                },
                _ = tick.tick(), if self.busy.is_some() => {}
            }
            // draw AFTER handling so the event that just arrived is visible
            // instead of waiting for the next one; quit is checked at the top
            // of the loop so Ctrl-D still paints the final state.
            if dirty {
                terminal.draw(|frame| self.ui(frame))?;
            }
        }
        Ok(())
    }

    /// Returns whether the frame needs redrawing.
    async fn handle(&mut self, event: Event, to_agent: &mpsc::Sender<UiCommand>) -> Result<bool> {
        let key = match event {
            Event::Key(k) => k,
            Event::Resize(..) => return Ok(true), // re-layout at the new width
            Event::Mouse(m) => {
                match m.kind {
                    MouseEventKind::ScrollUp => self.scroll_by(-WHEEL_LINES),
                    MouseEventKind::ScrollDown => self.scroll_by(WHEEL_LINES),
                    _ => return Ok(false), // clicks and motion: nothing to repaint
                }
                return Ok(true);
            }
            _ => return Ok(false), // focus gained/lost, paste (not enabled)
        };
        // Kind::Press guard: some platforms also send Repeat/Release, and
        // without it every held key double-types.
        if key.kind != KeyEventKind::Press {
            return Ok(false);
        }
        let ctrl = key.modifiers.contains(KeyModifiers::CONTROL);
        let newline_mod = key
            .modifiers
            .intersects(KeyModifiers::SHIFT | KeyModifiers::ALT);
        match key.code {
            // Enter sends. Newline needs a modifier: Alt+Enter and Ctrl-J work
            // everywhere; Shift+Enter only exists on terminals that report it
            // (see key_enhancement()) — accepted here either way, so it "just
            // works" where available and costs nothing where it isn't.
            KeyCode::Enter if !newline_mod && !ctrl => self.submit(to_agent).await?,
            KeyCode::Enter | KeyCode::Char('j') if ctrl || newline_mod => {
                self.input.insert_newline()
            }
            KeyCode::Char('c') if ctrl => self.stop(to_agent).await?,
            KeyCode::Char('d') if ctrl => {
                // Ctrl-D = quit. Set the interrupt flag too (same as Ctrl-C):
                // a mid-turn agent is parked in run_turn's select and would
                // never look at the Quit command otherwise.
                crate::request_stop();
                let _ = to_agent.send(UiCommand::Quit).await;
                self.quit = true;
            }
            // fold/unfold every tool call and result at once
            KeyCode::Char('o') if ctrl => self.expanded = !self.expanded,
            KeyCode::PageUp => self.scroll_by(-(self.view.1 as isize / 2)),
            KeyCode::PageDown => self.scroll_by(self.view.1 as isize / 2),
            KeyCode::Up if ctrl => self.scroll_by(-1),
            KeyCode::Down if ctrl => self.scroll_by(1),
            _ => {
                self.input.input(key);
            }
        }
        Ok(true)
    }

    async fn submit(&mut self, to_agent: &mpsc::Sender<UiCommand>) -> Result<()> {
        let text = self.input.lines().join("\n").trim().to_string();
        if text.is_empty() {
            return Ok(());
        }
        // clear(), NOT `= TextArea::default()`: reassigning drops the block,
        // placeholder and cursor style set in new(), and the input box
        // visually disappears after the first message.
        self.input.clear();
        self.follow = true; // sending always jumps back to the live tail
        match text.as_str() {
            "/stop" => return self.stop(to_agent).await,
            "/help" => self.push(
                ChatLineKind::System,
                "Enter send · Alt+Enter or Ctrl-J newline (Shift+Enter too, on terminals that report it) · Ctrl-O fold/unfold tool calls and results · Ctrl-C stop · Ctrl-D quit · scroll with the wheel, PageUp/PageDown or Ctrl-↑/↓ (Shift+drag to select text — the wheel needs mouse capture) · /stop /help",
            ),
            t if t.starts_with('/') => {
                self.push(ChatLineKind::System, format!("unknown command: {t}"))
            }
            _ => {
                self.push(ChatLineKind::User, text.clone());
                to_agent.send(UiCommand::Message(text)).await?;
            }
        }
        Ok(())
    }

    async fn stop(&mut self, to_agent: &mpsc::Sender<UiCommand>) -> Result<()> {
        // The flag must be set NOW so the agent's safe points (bash poll loop,
        // API select) fire; the Stop command only carries the "also clear the
        // pending queue" intent and is consumed after the turn unwinds.
        crate::request_stop();
        self.push(ChatLineKind::System, "[interrupt] stopping…");
        to_agent.send(UiCommand::Stop).await?;
        Ok(())
    }

    fn scroll_by(&mut self, delta: isize) {
        let (total, h) = self.view;
        let max = total.saturating_sub(h);
        self.scroll = (self.scroll as isize + delta).clamp(0, max as isize) as usize;
        self.follow = self.scroll >= max; // back at the tail = live again
    }

    fn ui(&mut self, frame: &mut Frame) {
        // grow with the *soft-wrapped* height, not the logical line count —
        // one long pasted line still needs several rows
        let inner_w = frame.area().width.saturating_sub(2) as usize;
        let input_rows = self
            .input
            .lines()
            .iter()
            .map(|l| wrap(l, inner_w).len())
            .sum::<usize>()
            .clamp(1, INPUT_MAX_ROWS) as u16;
        let [chat, status, input] = Layout::vertical([
            Constraint::Min(3),
            Constraint::Length(1),
            Constraint::Length(input_rows + 2),
        ])
        .areas(frame.area());

        // -1 for each border, -2 for the gutter marker
        let text_w = chat.width.saturating_sub(2) as usize;
        let lines = self.render(text_w.saturating_sub(2).max(1));
        let view_h = chat.height.saturating_sub(2) as usize;
        let max = lines.len().saturating_sub(view_h);
        if self.follow {
            self.scroll = max;
        }
        self.scroll = self.scroll.min(max);
        self.view = (lines.len(), view_h);

        let mut block = dim_block().title(Span::styled(
            " mate ",
            Style::default()
                .fg(Color::Cyan)
                .add_modifier(Modifier::BOLD),
        ));
        if !self.follow {
            let behind = max - self.scroll;
            block = block.title_top(
                Line::from(Span::styled(
                    format!(" ↓ {behind} more "),
                    Style::default().fg(Color::Yellow),
                ))
                .right_aligned(),
            );
        }
        frame.render_widget(
            Paragraph::new(lines)
                .block(block)
                .scroll((self.scroll as u16, 0)),
            chat,
        );
        frame.render_widget(self.status_line(status.width as usize), status);
        frame.render_widget(&self.input, input);
    }

    /// The whole transcript, wrapped to `width` and styled, one Line per row.
    fn render(&self, width: usize) -> Vec<Line<'static>> {
        let mut out: Vec<Line> = Vec::new();
        let mut prev: Option<ChatLineKind> = None;
        for m in &self.messages {
            // a blank row between *different* kinds gives the pane air without
            // double-spacing a run of tool/status lines
            if prev.is_some_and(|p| p != m.kind) {
                out.push(Line::default());
            }
            prev = Some(m.kind);
            let (marker, style) = m.kind.decor();
            let mut rows = wrap(&m.text, width);
            let folded = (!self.expanded && m.kind.collapsible() && rows.len() > COLLAPSE_ROWS)
                .then(|| rows.len() - COLLAPSE_ROWS);
            if folded.is_some() {
                rows.truncate(COLLAPSE_ROWS);
            }
            for (i, l) in rows.into_iter().enumerate() {
                out.push(Line::from(vec![
                    Span::styled(if i == 0 { marker } else { "  " }, style),
                    Span::styled(l, style),
                ]));
            }
            if let Some(n) = folded {
                out.push(Line::from(Span::styled(
                    format!("  … +{n} lines · Ctrl-O to expand"),
                    Style::default()
                        .fg(Color::DarkGray)
                        .add_modifier(Modifier::ITALIC),
                )));
            }
        }
        out
    }

    fn status_line(&self, width: usize) -> Line<'static> {
        let (left, left_style) = match self.busy {
            Some(t) => {
                let secs = t.elapsed().as_secs_f64();
                let frame = (t.elapsed().as_millis() / 120) as usize % SPINNER.len();
                (
                    format!("{} working {secs:.1}s — Ctrl-C to stop", SPINNER[frame]),
                    Style::default().fg(Color::Yellow),
                )
            }
            None => ("ready".to_string(), Style::default().fg(Color::DarkGray)),
        };
        let right = format!(
            "{} · turn +{} · session {}",
            self.model, self.turn_tokens, self.session_tokens
        );
        let pad = width.saturating_sub(disp_width(&left) + disp_width(&right) + 2);
        Line::from(vec![
            Span::raw(" "),
            Span::styled(left, left_style),
            Span::raw(" ".repeat(pad)),
            Span::styled(right, Style::default().fg(Color::DarkGray)),
            Span::raw(" "),
        ])
    }
}

fn dim_block() -> Block<'static> {
    Block::bordered().border_style(Style::default().fg(Color::DarkGray))
}

fn disp_width(s: &str) -> usize {
    s.chars().map(|c| c.width().unwrap_or(0)).sum()
}

/// Wrap to `width` display columns: break at the last space when there is one,
/// otherwise mid-"word" — which is what CJK needs, since it has no spaces to
/// break at and a word-only wrapper would overflow every line.
/// ponytail: char widths, not grapheme clusters — flags and combining
/// sequences can measure a column wide; swap in unicode-segmentation if that
/// ever shows up in real output.
fn wrap(text: &str, width: usize) -> Vec<String> {
    let width = width.max(1);
    let mut out = Vec::new();
    for logical in text.split('\n') {
        let mut line = String::new();
        let mut w = 0usize;
        let mut brk: Option<usize> = None; // byte offset just past the last space
        for ch in logical.chars() {
            let cw = ch.width().unwrap_or(0);
            // a space is allowed to overflow the edge — breaking *on* it would
            // push the word that follows onto the next line one char early
            // ("hello world foo"/11 → "hello" + "world foo"); it gets trimmed
            // off the end at the next real break anyway
            if w + cw > width && !line.is_empty() && ch != ' ' {
                let cut = brk
                    .filter(|b| *b > 0 && *b < line.len())
                    .unwrap_or(line.len());
                let rest = line.split_off(cut);
                out.push(std::mem::replace(&mut line, rest).trim_end().to_string());
                w = disp_width(&line);
                brk = None;
            }
            line.push(ch);
            w += cw;
            if ch == ' ' {
                brk = Some(line.len());
            }
        }
        out.push(line);
    }
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wrap_breaks_on_words_and_cjk_width() {
        // ASCII: break at the space, not mid-word
        assert_eq!(wrap("hello world foo", 11), ["hello world", "foo"]);
        // CJK: 2 columns per char, so 3 chars fill a width-6 line
        assert_eq!(wrap("中文换行测试", 6), ["中文换", "行测试"]);
        // no break opportunity: split mid-word rather than overflow
        assert_eq!(wrap("aaaaaa", 4), ["aaaa", "aa"]);
        // explicit newlines are kept
        assert_eq!(wrap("a\nb", 10), ["a", "b"]);
        // a char wider than the whole width must not loop forever
        assert_eq!(wrap("中", 1), ["中"]);
    }

    #[test]
    fn submit_sends_and_keeps_the_input_box() {
        // The original bug: submit did `self.input = TextArea::default()`,
        // which dropped the block/placeholder/cursor style set in new() — so
        // after the first message the input box's border simply vanished.
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .unwrap();
        let (tx, mut rx) = mpsc::channel(4);
        let mut ui = Tui::new("m");
        ui.input.insert_str("hi there");
        rt.block_on(ui.submit(&tx)).unwrap();
        assert_eq!(
            rx.try_recv().unwrap(),
            UiCommand::Message("hi there".into())
        );
        assert!(ui.input.is_empty(), "input not cleared");
        assert!(ui.input.block().is_some(), "input lost its border");
        assert!(!ui.input.placeholder_text().is_empty(), "lost placeholder");
    }

    #[test]
    fn tool_output_folds_until_expanded() {
        let mut ui = Tui::new("m");
        ui.push(ChatLineKind::ToolResult, "a\nb\nc\nd\ne");
        ui.push(ChatLineKind::Assistant, "x\ny\nz\nw"); // prose never folds
        let text = |ui: &Tui| {
            ui.render(40)
                .iter()
                .map(|l| l.spans.iter().map(|s| s.content.as_ref()).collect())
                .collect::<Vec<String>>()
        };
        let folded = text(&ui);
        assert!(
            folded.contains(&"  a".to_string()) && folded.contains(&"  b".to_string()),
            "{folded:?}"
        );
        assert!(
            !folded.contains(&"  c".to_string()),
            "row 3 should be hidden"
        );
        assert!(
            folded.iter().any(|l| l.contains("+3 lines")),
            "missing fold marker: {folded:?}"
        );
        assert!(folded.contains(&"  w".to_string()), "assistant text folded");

        ui.expanded = true;
        let open = text(&ui);
        assert!(open.contains(&"  e".to_string()), "{open:?}");
        assert!(
            !open.iter().any(|l| l.contains("lines ·")),
            "marker left over"
        );
    }

    #[test]
    fn scrolling_unpins_follow_and_clamps() {
        let mut ui = Tui::new("m");
        ui.view = (100, 10); // 100 wrapped lines in a 10-row viewport
        ui.scroll = 90;
        ui.scroll_by(-5);
        assert_eq!(
            (ui.scroll, ui.follow),
            (85, false),
            "scrolling up must unpin"
        );
        ui.scroll_by(1000);
        assert_eq!(
            (ui.scroll, ui.follow),
            (90, true),
            "back at the tail repins"
        );
        ui.scroll_by(-1000);
        assert_eq!(ui.scroll, 0, "must not scroll past the top");
    }

    #[test]
    fn deltas_append_then_close() {
        let mut ui = Tui::new("m");
        ui.apply(AgentEvent::Delta(ChatLineKind::Assistant, "he".into()));
        ui.apply(AgentEvent::Delta(ChatLineKind::Assistant, "llo".into()));
        assert_eq!(ui.messages.last().unwrap().text, "hello");
        // a different kind mid-stream starts its own entry, never merges
        ui.apply(AgentEvent::Delta(ChatLineKind::Thinking, "hm".into()));
        assert_eq!(ui.messages.last().unwrap().text, "hm");
        ui.apply(AgentEvent::DeltaEnd(ChatLineKind::Thinking));
        // after close, a delta of the same kind starts a fresh entry
        ui.apply(AgentEvent::Delta(ChatLineKind::Thinking, "x".into()));
        assert_eq!(ui.messages.last().unwrap().text, "x");
        assert_eq!(ui.messages.len(), 3); // the greeting is pushed by run(), not new()
    }
}
