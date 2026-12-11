mod keys;

use slint::{ComponentHandle, ModelRc};
use std::{cell::RefCell, rc::Rc};
use tokio::sync::mpsc::{self, error::TryRecvError};

use crate::{
    services::{
        clipboard,
        docker::tty::{self, Attach, Session, Size},
    },
    state::logs::{
        ansi::{Color, Style},
        styled::DARK,
    },
    ui::{AppWindow, TerminalRun, TerminalState},
};

struct Terminal {
    parser: vt100::Parser,
    session: Option<Session>,
    selection: Option<(u32, u32)>,
}

fn color(value: vt100::Color) -> Option<Color> {
    match value {
        vt100::Color::Default => None,
        vt100::Color::Idx(i) => Some(Color::Indexed(i)),
        vt100::Color::Rgb(r, g, b) => Some(Color::Rgb(r, g, b)),
    }
}

impl Terminal {
    fn new(size: Size, session: Session) -> Self {
        Self {
            parser: vt100::Parser::new(size.rows, size.cols, 1000),
            session: Some(session),
            selection: None,
        }
    }

    fn selected(&self) -> String {
        let screen = self.parser.screen();
        let Some((a, b)) = self.selection else {
            return screen.contents();
        };
        let width = u32::from(screen.size().1.get());
        let (start, end) = (a.min(b), a.max(b));
        screen.contents_between(
            (start / width) as u16,
            (start % width) as u16,
            (end / width) as u16,
            (end % width) as u16 + 1,
        )
    }

    fn render(&self, app: &AppWindow) {
        let state = app.global::<TerminalState>();
        let screen = self.parser.screen();
        let (rows, cols) = screen.size();
        let cursor = screen.cursor_position();
        let mut runs = Vec::<TerminalRun>::new();
        for row in 0..rows.get() {
            let mut last_wide = false;
            for col in 0..cols.get() {
                let Some(cell) = screen.cell(row, col) else {
                    continue;
                };
                if cell.is_wide_continuation() {
                    continue;
                }
                let index = u32::from(row) * u32::from(cols.get()) + u32::from(col);
                let selected = self
                    .selection
                    .is_some_and(|(a, b)| (a.min(b)..=a.max(b)).contains(&index));
                let cursor_here = self.session.is_some()
                    && (row, col) == cursor
                    && !screen.hide_cursor()
                    && screen.scrollback() == 0;
                let style = Style {
                    fg: color(cell.fgcolor()),
                    bg: color(cell.bgcolor()),
                    bold: cell.bold(),
                    inverse: cell.inverse() ^ (cursor_here || selected),
                };
                let (fg, bg) = DARK.resolve(&style);
                let fg = fg.unwrap_or(DARK.fg).slint();
                let bg = bg.unwrap_or(DARK.bg).slint();
                let text = if cell.contents().is_empty() {
                    " "
                } else {
                    cell.contents()
                };
                if let Some(run) = runs.last_mut()
                    && run.row == i32::from(row)
                    && !last_wide
                    && !cell.is_wide()
                    && run.fg == fg
                    && run.bg == bg
                    && run.bold == cell.bold()
                {
                    run.width += 1;
                    run.text.push_str(text);
                } else {
                    runs.push(TerminalRun {
                        row: i32::from(row),
                        col: i32::from(col),
                        width: if cell.is_wide() { 2 } else { 1 },
                        fg,
                        bg,
                        bold: style.bold,
                        text: text.into(),
                    });
                }
                last_wide = cell.is_wide();
            }
        }
        state.set_runs(ModelRc::from(runs.as_slice()));
        state.set_position(screen.scrollback() as i32);
        state.set_cursor_line(
            screen
                .rows(0, cols.get())
                .nth(usize::from(cursor.0))
                .unwrap_or_default()
                .into(),
        );
    }

    fn poll(&mut self, app: &AppWindow) {
        let Some(session) = self.session.as_mut() else {
            return;
        };
        let mut changed = false;
        for _ in 0..32 {
            match session.output.try_recv() {
                Ok(Ok(bytes)) => {
                    self.parser.process(&bytes);
                    changed = true;
                }
                Err(TryRecvError::Empty) => break,
                other => {
                    let message = match other {
                        Ok(Err(message)) => message,
                        _ => "Shell exited.".to_owned(),
                    };
                    self.session = None;
                    let state = app.global::<TerminalState>();
                    state.set_status(message.into());
                    state.set_active(false);
                    changed = true;
                    break;
                }
            }
        }
        if changed {
            self.render(app);
        }
    }

    fn send(&mut self, app: &AppWindow, bytes: Vec<u8>) {
        if bytes.is_empty() {
            return;
        }
        if let Some(session) = &self.session
            && session.input.try_send(bytes).is_err()
        {
            app.global::<TerminalState>()
                .set_status("Terminal input busy. Retry.".into());
            return;
        }
        if self.selection.take().is_some() || self.parser.screen().scrollback() != 0 {
            self.parser.screen_mut().set_scrollback(0);
            self.render(app);
        }
    }

    fn resize(&mut self, app: &AppWindow, size: Size) {
        if let Some(session) = &self.session
            && self.parser.screen().size() != (size.rows, size.cols)
        {
            self.selection = None;
            self.parser.set_size(size.rows, size.cols);
            session.size.send_replace(size);
            self.render(app);
        }
    }
}

pub(crate) fn bind(app: &AppWindow) -> mpsc::Receiver<Attach> {
    let (sender, receiver) = mpsc::channel(1);
    let terminal = Rc::new(RefCell::new(None::<Terminal>));
    let state = app.global::<TerminalState>();
    let (weak, slot) = (app.as_weak(), terminal.clone());
    state.on_connect(move |shell, rows, cols| {
        let Some(app) = weak.upgrade() else { return };
        let detail = app.get_container_detail();
        let state = app.global::<TerminalState>();
        if !detail.open || !detail.can_exec || state.get_active() {
            return;
        }
        let size = Size::new(rows, cols);
        let Some((session, request)) = tty::connect(detail.id.to_string(), &shell, size) else {
            return;
        };
        if sender.try_send(request).is_err() {
            state.set_status("Terminal service unavailable.".into());
            return;
        }
        *slot.borrow_mut() = Some(Terminal::new(size, session));
        state.set_runs(ModelRc::default());
        state.set_status("".into());
        state.set_position(0);
        state.set_active(true);
    });
    let (weak, slot) = (app.as_weak(), terminal.clone());
    state.on_disconnect(move || {
        slot.borrow_mut().take();
        if let Some(app) = weak.upgrade() {
            let state = app.global::<TerminalState>();
            state.set_runs(ModelRc::default());
            state.set_active(false);
            state.set_status("".into());
            state.set_cursor_line("".into());
            state.set_position(0);
        }
    });

    macro_rules! bind_action {
        ($name:ident, |$term:ident,$app:ident $(,$arg:ident)*| $body:block) => {{
            let (weak,slot)=(app.as_weak(),terminal.clone());
            state.$name(move |$($arg),*| {
                if let Some($app)=weak.upgrade() && let Some($term)=slot.borrow_mut().as_mut() $body
            });
        }};
    }
    bind_action!(on_tick, |term, app| {
        term.poll(&app);
    });
    bind_action!(on_resize, |term, app, rows, cols| {
        term.resize(&app, Size::new(rows, cols));
    });
    bind_action!(on_key, |term, app, text, ctrl, alt| {
        let bytes = keys::key(&text, ctrl, alt, term.parser.screen().application_cursor());
        term.send(&app, bytes);
    });
    bind_action!(on_scroll, |term, app, delta| {
        let screen = term.parser.screen_mut();
        screen.set_scrollback(screen.scrollback().saturating_add_signed(delta as isize));
        term.selection = None;
        term.render(&app);
    });
    bind_action!(on_select, |term, app, row, col, start| {
        let (rows, cols) = term.parser.screen().size();
        let row = row.clamp(0, i32::from(rows.get()) - 1);
        let col = col.clamp(0, i32::from(cols.get()) - 1);
        let index = (row * i32::from(cols.get()) + col) as u32;
        let anchor = if start {
            index
        } else {
            term.selection.map_or(index, |(a, _)| a)
        };
        term.selection = Some((anchor, index));
        term.render(&app);
    });
    bind_action!(on_copy, |term, app| {
        if let Err(e) = clipboard::copy(term.selected()) {
            app.global::<TerminalState>()
                .set_status(e.to_string().into());
        }
    });
    bind_action!(on_paste, |term, app| {
        match arboard::Clipboard::new().and_then(|mut c| c.get_text()) {
            Ok(text) if text.len() <= 65536 => term.send(
                &app,
                keys::paste(&text, term.parser.screen().bracketed_paste()),
            ),
            Ok(_) => app
                .global::<TerminalState>()
                .set_status("Paste up to 64 KiB at a time.".into()),
            Err(e) => app
                .global::<TerminalState>()
                .set_status(e.to_string().into()),
        }
    });
    receiver
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_utf8_color_selection_and_alternate_screen() {
        let size = Size::new(24, 80);
        let (session, _request) = tty::connect("id".into(), "sh", size).unwrap();
        let mut term = Terminal::new(size, session);
        for b in "\x1b[31m界xy".as_bytes() {
            term.parser.process(&[*b]);
        }
        let cell = term.parser.screen().cell(0, 0).unwrap();
        assert_eq!(color(cell.fgcolor()), Some(Color::Indexed(1)));
        assert!(cell.is_wide());
        term.selection = Some((3, 2));
        assert_eq!(term.selected(), "xy");
        term.selection = None;
        term.parser.process(b"\x1b[?1049h\x1b[Hvim\x1b[?1049l");
        assert_eq!(term.selected(), "界xy");
    }
}
