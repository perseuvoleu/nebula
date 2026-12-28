//! View layer: draws the three panels + terminal pane + footer, and records
//! hit regions for mouse interaction.

use crate::app::{
    follow_window, App, ConnState, Focus, HitTarget, Overlay, PaletteTarget, PanelRow, ProjectRow,
    SessionRow, TermSelection, ViewTab,
};
use crate::git_diff::{classify_diff_line, DiffBase, DiffLineKind};
use crate::keymap::Action;
use crate::links::{FileLink, TermLink};
use crate::text_input::TextInput;
use crate::theme::Theme;
use nebula_core::{AgentStatus, SessionRef};
use ratatui::backend::{Backend, ClearType};
use ratatui::buffer::{Buffer, CellWidth};
use ratatui::layout::{Constraint, Layout, Rect};
use ratatui::style::{Color, Modifier, Style};
use ratatui::text::{Line, Span};
use ratatui::widgets::{Block, BorderType, Borders, Clear, Paragraph};
use ratatui::{Frame, Terminal};
use unicode_segmentation::UnicodeSegmentation;
use unicode_width::UnicodeWidthStr;

/// Display-only attach state.
fn draw_startup_preview(f: &mut Frame, term: &mut crate::app::AttachedTerm, area: Rect) -> bool {
    // Size synchronization runs after drawing; invalidate before this frame.
    if (term.cols, term.rows) != (area.width, area.height) {
        term.attach_preview = None;
    }
    term.note_content();
    if !term.has_content && !term.exited {
        let text = match &term.attach_preview {
            Some(text) => format!("Resuming {}…\n{text}", term.starting_label),
            None => format!("Starting {}…", term.starting_label),
        };
        f.render_widget(
            Paragraph::new(text).style(Style::default().add_modifier(Modifier::DIM)),
            area,
        );
        return true;
    }
    false
}

/// Draw the screen of a session, or what stands in for it while it starts.
fn draw_pane(f: &mut Frame, term: &mut crate::app::AttachedTerm, area: Rect) {
    if !draw_startup_preview(f, term, area) {
        term.engine.render(area, f.buffer_mut());
    }
}

/// Outer size of the editor modal, as (width, height) percent of the frame.
/// Shared with the event loop's pre-draw PTY size guess.
pub const VIM_MODAL_PCT: (u16, u16) = (94, 92);

/// Columns the tree-browser preview must keep for the file text itself
/// before a line-number gutter is worth drawing.
const MIN_PREVIEW_TEXT_W: usize = 16;
const GREP_PREVIEW_MIN_W: u16 = 100;

/// The terminal, and the last frame drawn on it.
pub struct Screen<B: Backend> {
    /// Its current buffer holds the frame on screen between draws, where
    /// `Terminal::draw` would leave a blank one: that is what lets
    /// [`Self::draw_pane`] change a few rows in place.
    terminal: Terminal<B>,
    /// The last write failed, so nobody knows what the terminal shows.
    lost: bool,
}

impl<B: Backend> Screen<B> {
    pub fn new(terminal: Terminal<B>) -> Self {
        Self {
            terminal,
            lost: false,
        }
    }

    pub fn backend_mut(&mut self) -> &mut B {
        self.terminal.backend_mut()
    }

    #[cfg(test)]
    pub fn shown(&mut self) -> &Buffer {
        self.terminal.current_buffer_mut()
    }

    /// Draw a whole frame, as `Terminal::draw` does.
    pub fn draw(&mut self, render: impl FnOnce(&mut Frame)) -> Result<(), B::Error> {
        if self.lost {
            // Drawing nothing puts back the colors the failed write left on.
            self.terminal.backend_mut().draw(std::iter::empty())?;
            self.wipe()?;
        }
        self.lost = true;
        self.terminal.swap_buffers();
        self.terminal.autoresize()?;
        render(&mut self.terminal.get_frame());
        self.terminal.flush()?;
        self.terminal.hide_cursor()?;
        self.terminal.backend_mut().flush()?;
        self.lost = false;
        Ok(())
    }

    /// Draw a frame in which only the output of the attached session is new.
    /// False when that takes a whole frame.
    pub fn draw_pane(&mut self, app: &mut App) -> Result<bool, B::Error> {
        if self.lost || app.bare_pane.is_none() {
            return Ok(false);
        }
        // Output can come after the terminal was resized and before its event.
        let size = self.terminal.size()?;
        if size != self.terminal.current_buffer_mut().area.as_size() {
            return Ok(false);
        }
        // Taken out so its cells can go to the backend, the terminal's too.
        let mut frame = std::mem::take(self.terminal.current_buffer_mut());
        let changed = draw_pane_output(&mut frame, app);
        let drawn = changed.is_some();
        let sent = match changed {
            Some(cells) if !cells.is_empty() => {
                let backend = self.terminal.backend_mut();
                let cells = cells.into_iter().map(|(x, y)| (x, y, &frame[(x, y)]));
                backend.draw(cells).and_then(|()| backend.flush())
            }
            _ => Ok(()),
        };
        *self.terminal.current_buffer_mut() = frame;
        self.lost = sent.is_err();
        sent.map(|()| drawn)
    }

    /// Wipe the screen and make the next frame paint every cell — what closing
    /// the diagram viewer needs, since its image sat on top of the UI. Not
    /// `Terminal::clear`: that asks the terminal for the cursor position first,
    /// and a reply lost to the input stream is a 2 s stall and a fatal error.
    pub fn wipe(&mut self) -> Result<(), B::Error> {
        self.terminal.backend_mut().clear_region(ClearType::All)?;
        self.terminal.current_buffer_mut().reset();
        Ok(())
    }
}

/// Bring the attached pane up to date in `buf`, the frame on screen, and
/// return where cells changed. None, with `buf` as it was, when the pane
/// can not be repainted alone.
#[cfg(feature = "ghostty")]
fn draw_pane_output(buf: &mut Buffer, app: &mut App) -> Option<Vec<(u16, u16)>> {
    let area = app.bare_pane?;
    let fill = pane_fill(app);
    // A program that leaves the alternate screen can bring back a view that
    // was scrolled back, which the header has to say.
    let term = app.term.as_mut().filter(|term| term.scroll() == 0)?;
    let gh = term.engine.by_row()?;
    gh.refresh(area, true)?;
    if gh.update_links(&mut term.links) {
        for &(row, ..) in link_segments(&app.term_links, &app.term_file_links)
            .chain(link_segments(&term.links.urls, &term.links.files))
        {
            gh.mark_stale(row);
        }
        app.term_links.clone_from(&term.links.urls);
        app.term_file_links.clone_from(&term.links.files);
    }
    // The diff steps over the cells a wide character covers, and sends them
    // again when it goes, also those past the end of its row. The rows below
    // are diffed one by one and would miss that, so it takes a whole frame.
    let stale = gh.stale_rows();
    for &row in &stale {
        let above = row.checked_sub(1).map(|above| pane_row(buf, area, above));
        let rows = above
            .into_iter()
            .chain([pane_row(buf, area, row), gh.row(row)]);
        if rows.into_iter().any(reaches_past_its_end) {
            return None;
        }
    }
    let mut changed = Vec::new();
    for row in stale {
        let line = Rect::new(area.x, area.y + row, area.width, 1);
        let start = buf.index_of(line.x, line.y);
        let shown = &mut buf.content[start..start + usize::from(line.width)];
        let was = Buffer {
            area: line,
            content: shown.iter_mut().map(std::mem::take).collect(),
        };
        let cells = gh.row(row);
        let cells = &cells[..cells.len().min(shown.len())];
        let rest = &was.content[cells.len()..];
        let mut next = Buffer {
            area: line,
            content: cells.iter().chain(rest).cloned().collect(),
        };
        gh.paint_cursor(row, area, &mut next);
        let segments = link_segments(&app.term_links, &app.term_file_links);
        underline_links(&mut next, segments.filter(|s| s.0 == row), area);
        if let Some(fill) = fill {
            fill_unpainted(&mut next, line, fill);
        }
        changed.extend(was.diff_iter(&next).map(|(x, y, _)| (x, y)));
        shown.swap_with_slice(&mut next.content);
    }
    Some(changed)
}

/// The cells of `row` of the pane at `area`.
#[cfg(feature = "ghostty")]
fn pane_row(buf: &Buffer, area: Rect, row: u16) -> &[ratatui::buffer::Cell] {
    let start = buf.index_of(area.x, area.y + row);
    &buf.content[start..start + usize::from(area.width)]
}

/// Ratatui may count a cell as wider than Ghostty does, so a row can end in
/// one that has no room there.
#[cfg(feature = "ghostty")]
fn reaches_past_its_end(row: &[ratatui::buffer::Cell]) -> bool {
    let mut ends = (1..).zip(row.iter().rev());
    // A character is no wider than it has bytes, and that is quick to ask.
    ends.any(|(room, cell)| cell.symbol().len() > room && usize::from(cell.cell_width()) > room)
}

#[cfg(not(feature = "ghostty"))]
fn draw_pane_output(_: &mut Buffer, _: &mut App) -> Option<Vec<(u16, u16)>> {
    None
}

/// The `(row, first column, last column)` stretches the links cover.
fn link_segments<'a>(
    urls: &'a [TermLink],
    files: &'a [FileLink],
) -> impl Iterator<Item = &'a (u16, u16, u16)> {
    let urls = urls.iter().flat_map(|l| &l.segments);
    urls.chain(files.iter().flat_map(|l| &l.segments))
}

/// Underline the links of the pane at `area`, so ⌥click has a visible
/// affordance.
fn underline_links<'a>(
    buf: &mut Buffer,
    segments: impl Iterator<Item = &'a (u16, u16, u16)>,
    area: Rect,
) {
    let underline = Style::default().add_modifier(Modifier::UNDERLINED);
    for &(row, c0, c1) in segments {
        let seg = Rect::new(area.x + c0, area.y + row, c1 - c0 + 1, 1).intersection(area);
        buf.set_style(seg, underline);
    }
}

/// Selection highlight: reverse the selected cells of the pane at `area`
/// (stream selection — full rows between the endpoints).
fn highlight_selection(buf: &mut Buffer, selection: Option<TermSelection>, area: Rect) {
    let Some(sel) = selection.filter(|s| s.active) else {
        return;
    };
    let ((start_col, start_row), (end_col, end_row)) = sel.bounds();
    let reversed = Style::default().add_modifier(Modifier::REVERSED);
    let last_col = area.width.saturating_sub(1);
    for row in start_row..=end_row {
        let from = if row == start_row { start_col } else { 0 };
        let to = if row == end_row { end_col } else { last_col };
        let width = to.saturating_sub(from) + 1;
        let line = Rect::new(area.x + from, area.y + row, width, 1).intersection(area);
        buf.set_style(line, reversed);
    }
}

pub fn draw(f: &mut Frame, app: &mut App) {
    app.hits.clear();
    app.bare_pane = None;

    // The bar gets a blank row above it so it breathes off the panel
    // borders, matching the terminal's own padding below the last row.
    let [body, footer] =
        Layout::vertical([Constraint::Min(3), Constraint::Length(2)]).areas(f.area());
    let asking = app.asking_sessions();
    // The row stays when nothing waits, so the panels never shift.
    let [bar, body] = Layout::vertical([Constraint::Length(1), Constraint::Min(2)]).areas(body);
    draw_asking_bar(f, app, &asking, bar);

    if app.collapsed {
        let [tabs, body] =
            Layout::vertical([Constraint::Length(1), Constraint::Min(2)]).areas(body);
        draw_view_tabs(f, app, tabs);
        if app.view_tab != ViewTab::Code {
            draw_project_view(f, app, body);
        } else {
            draw_terminal(f, app, body);
        }
        if let Some(fill) = pane_fill(app) {
            fill_unpainted(f.buffer_mut(), body, fill);
        }
        draw_footer(f, app, footer);
        if let Some([s1, ..]) = app.theme.surfaces {
            fill_unpainted(f.buffer_mut(), footer, s1);
        }
        draw_quick_terminal(f, app);
        draw_overlay(f, app);
        draw_vim(f, app);
        return;
    }

    // N summons the animated nebula splash as a dismissable preview; an
    // empty workspace opens straight on the panels instead, so a project
    // can be added right away.
    if app.splash_showing() {
        crate::splash::draw_splash(f, app, body);
        draw_footer(f, app, footer);
        draw_overlay(f, app);
        draw_vim(f, app);
        return;
    }

    app.body_area = body;
    app.normalize_panel_widths(body.width);
    let [projects_a, worktrees_a, term_a] = Layout::horizontal([
        Constraint::Length(app.panel_widths[0]),
        Constraint::Length(app.panel_widths[1]),
        Constraint::Min(20),
    ])
    .areas(body);

    // Splitter grab zones: the two touching border cells at each panel
    // boundary. Registered first so they win `hit_at`'s first-match scan.
    for i in 0..2 {
        let x = app.splitter_x(i);
        app.hits.push((
            Rect {
                x: x.saturating_sub(1),
                y: body.y,
                width: 2,
                height: body.height,
            },
            HitTarget::Splitter(i),
        ));
    }

    // The view tabs belong to the selected project, so they sit over
    // everything right of the PROJECTS column, which every view keeps, on
    // the panels' blank top-padding row so the header rules stay aligned.
    let right = Rect {
        x: worktrees_a.x,
        width: body.right().saturating_sub(worktrees_a.x),
        ..body
    };
    let [tabs, content] =
        Layout::vertical([Constraint::Length(1), Constraint::Min(2)]).areas(right);
    draw_projects(f, app, projects_a);
    if app.view_tab != ViewTab::Code {
        draw_view_tabs(f, app, tabs);
        draw_project_view(f, app, content);
        draw_footer(f, app, footer);
        if let Some([s1, _, s3]) = app.theme.surfaces {
            let buf = f.buffer_mut();
            fill_unpainted(buf, projects_a, s1);
            fill_unpainted(buf, right, s3);
            fill_unpainted(buf, footer, s1);
        }
        draw_overlay(f, app);
        draw_vim(f, app);
        return;
    }
    draw_worktrees(f, app, worktrees_a);
    draw_terminal(f, app, term_a);
    draw_view_tabs(f, app, tabs);
    draw_splitter_grips(f.buffer_mut(), app, body);
    if app.splitter_x(1) > term_a.x {
        // On a screen too narrow for the panels a grip sits on the pane.
        app.bare_pane = None;
    }
    // Focus cue (opt-in, `focus_tint` setting): the focused panel's whole
    // background picks up a faint accent tint. The sidebar columns stop
    // one cell short of their right rule so the tint stays inside the
    // panel.
    if app.focus_tint {
        let tinted = match app.focus {
            Focus::Projects => Some(shrink_r(projects_a)),
            Focus::Worktrees => Some(shrink_r(worktrees_a)),
            // `pane_fill` has the tint of the terminal pane.
            Focus::Sessions | Focus::Terminal => None,
        };
        if let Some(tinted) = tinted {
            draw_focus_tint(f.buffer_mut(), tinted, app.theme);
        }
    }
    if let Some(fill) = pane_fill(app) {
        fill_unpainted(f.buffer_mut(), term_a, fill);
    }
    draw_footer(f, app, footer);
    // Overlays come later and keep the terminal's own background.
    if let Some([s1, s2, _]) = app.theme.surfaces {
        let buf = f.buffer_mut();
        fill_unpainted(buf, projects_a, s1);
        fill_unpainted(buf, worktrees_a, s2);
        fill_unpainted(buf, footer, s1);
    }
    // The ⌘T floating terminal sits above the panels but below overlays
    // (a confirm or palette opened from inside it must stay visible) and
    // below the editor modal.
    draw_quick_terminal(f, app);
    draw_overlay(f, app);
    draw_vim(f, app);
}

/// The ASKING bar above everything: one chip per session waiting on the
/// user; it is only drawn while at least one waits.
fn draw_asking_bar(f: &mut Frame, app: &mut App, asking: &[nebula_core::Agent], area: Rect) {
    let th = app.theme;
    let head = format!(" ? {} ", asking.len());
    let head_style = if asking.is_empty() {
        Style::default().fg(th.dim)
    } else {
        Style::default()
            .fg(th.on_accent)
            .bg(th.err)
            .add_modifier(Modifier::BOLD)
    };
    let mut spans = vec![Span::styled(head.clone(), head_style)];
    let mut x = area.x + head.chars().count() as u16;
    // Every chip gets an equal share of the row, so all of them fit; a
    // name longer than its share is cut with an ellipsis.
    let share = (area.right().saturating_sub(x) as usize / asking.len().max(1)).max(4);
    for (i, agent) in asking.iter().enumerate() {
        let room = share.saturating_sub(3);
        let name: String = if agent.name.chars().count() > room {
            let cut: String = agent.name.chars().take(room.saturating_sub(1)).collect();
            format!("{cut}…")
        } else {
            agent.name.clone()
        };
        let label = format!(" ● {name}");
        let w = label.chars().count() as u16;
        if x >= area.right() {
            break;
        }
        app.hits.insert(
            0,
            (
                Rect {
                    x,
                    y: area.y,
                    width: w.min(area.right() - x),
                    height: 1,
                },
                HitTarget::AskingSession(i),
            ),
        );
        spans.push(Span::styled(label, Style::default().fg(th.err)));
        x += w;
    }
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The top view bar: one chip per [`ViewTab`], the active one filled.
fn draw_view_tabs(f: &mut Frame, app: &mut App, area: Rect) {
    let th = app.theme;
    let mut x = area.x + 1;
    let mut spans = vec![Span::raw(" ")];
    for tab in ViewTab::ALL {
        let label = format!(" {} ", tab.label());
        let w = label.chars().count() as u16;
        let style = if tab == app.view_tab {
            Style::default()
                .fg(th.on_accent)
                .bg(th.accent)
                .add_modifier(Modifier::BOLD)
        } else {
            Style::default().fg(th.muted)
        };
        // Drawn over the panels' top row, so the tab must win `hit_at`'s
        // first-match scan against their backgrounds.
        app.hits.insert(
            0,
            (
                Rect {
                    x,
                    y: area.y,
                    width: w.min(area.right().saturating_sub(x)),
                    height: 1,
                },
                HitTarget::ViewTab(tab),
            ),
        );
        spans.push(Span::styled(label, style));
        spans.push(Span::raw(" "));
        x += w + 1;
    }
    f.render_widget(Clear, area);
    f.render_widget(Paragraph::new(Line::from(spans)), area);
}

/// The selected project's view for every tab but CODE.
fn draw_project_view(f: &mut Frame, app: &mut App, area: Rect) {
    match app.view_tab {
        ViewTab::Code => {}
        ViewTab::Rag => draw_rag(f, app, area),
        ViewTab::Decisions => draw_decisions(f, app, area),
    }
}

/// RAG view: the project's notes, newest first, on the left; the selected
/// note's text on the right.
fn draw_rag(f: &mut Frame, app: &mut App, area: Rect) {
    use crate::rag_view::RagList;
    let th = app.theme;
    let area = Rect {
        x: area.x + 1,
        width: area.width.saturating_sub(2),
        ..area
    };
    let list = app
        .selected_project()
        .and_then(|p| app.rag.get(&p.id))
        .cloned();
    let notes = match list {
        Some(RagList::Loaded(notes)) if !notes.is_empty() => notes,
        other => {
            let text = match other {
                Some(RagList::Failed(e)) => format!("RAG unavailable: {e}"),
                Some(RagList::Loaded(_)) => "No RAG notes for this project yet".into(),
                _ => "Loading RAG notes…".into(),
            };
            f.render_widget(
                Paragraph::new(Span::styled(text, Style::default().fg(th.dim)))
                    .alignment(ratatui::layout::Alignment::Center),
                Rect {
                    y: area.y + area.height / 2,
                    height: 1,
                    ..area
                },
            );
            return;
        }
    };
    app.rag_sel = app.rag_sel.min(notes.len() - 1);
    let [list_a, _, body_a] = Layout::horizontal([
        Constraint::Percentage(40),
        Constraint::Length(2),
        Constraint::Min(10),
    ])
    .areas(area);
    let header = Line::from(Span::styled(
        format!("NOTES · {}", notes.len()),
        Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
    ));
    f.render_widget(
        Paragraph::new(header),
        Rect {
            height: 1,
            ..list_a
        },
    );
    let rows = Rect {
        y: list_a.y + 2,
        height: list_a.height.saturating_sub(2),
        ..list_a
    };
    let visible = rows.height as usize;
    let offset = (app.rag_sel + 1).saturating_sub(visible);
    let now_s = crate::app::now_ms() / 1000;
    for (i, note) in notes.iter().enumerate().skip(offset).take(visible) {
        let row = Rect {
            y: rows.y + (i - offset) as u16,
            height: 1,
            ..rows
        };
        app.hits.push((row, HitTarget::RagNote(i)));
        let age = crate::hosts::ago_label((now_s - note.created) * 1000);
        let budget = (row.width as usize).saturating_sub(age.chars().count() + 2);
        let selected = i == app.rag_sel;
        let style = if selected {
            Style::default().fg(th.text).bg(th.sel_bg)
        } else {
            Style::default().fg(th.text)
        };
        let title = truncate(note.title.lines().next().unwrap_or(""), budget);
        let pad = budget.saturating_sub(title.chars().count());
        f.render_widget(
            Paragraph::new(Line::from(vec![
                Span::styled(format!("{title}{}", " ".repeat(pad)), style),
                Span::styled(format!("  {age}"), style.fg(th.dim)),
            ])),
            row,
        );
    }
    let note = &notes[app.rag_sel];
    let meta = format!("{} · note:{}", note.ws, note.id);
    f.render_widget(
        Paragraph::new(vec![
            Line::from(Span::styled(meta, Style::default().fg(th.dim))),
            Line::from(""),
        ])
        .wrap(ratatui::widgets::Wrap { trim: false }),
        Rect {
            height: 2,
            ..body_a
        },
    );
    f.render_widget(
        Paragraph::new(note.body.as_str())
            .style(Style::default().fg(th.text))
            .wrap(ratatui::widgets::Wrap { trim: false }),
        Rect {
            y: body_a.y + 2,
            height: body_a.height.saturating_sub(2),
            ..body_a
        },
    );
}

/// DECISIONS view of the selected project: empty until agents can store
/// decisions.
fn draw_decisions(f: &mut Frame, app: &App, area: Rect) {
    let th = app.theme;
    let y = area.y + area.height / 2;
    let text = match app.selected_project() {
        Some(p) => format!("No decisions yet for {}", p.name),
        None => "No decisions yet".to_string(),
    };
    f.render_widget(
        Paragraph::new(Span::styled(text, Style::default().fg(th.dim)))
            .alignment(ratatui::layout::Alignment::Center),
        Rect {
            y,
            height: 1,
            ..area
        },
    );
}

/// The editor, above every overlay: a centered modal, or — spawned from the
/// tree browser — embedded in its preview pane (whose block the tree arm
/// already drew).
fn draw_vim(f: &mut Frame, app: &mut App) {
    let th = app.theme;
    let Some(vim) = &app.vim else {
        return;
    };
    if vim.embedded {
        if let Some(Overlay::Tree(view)) = &app.overlay {
            let inner = view.preview_area;
            if inner.width < 2 || inner.height < 2 {
                return; // pane not drawn yet
            }
            f.render_widget(
                tui_term::widget::PseudoTerminal::new(vim.parser.screen()),
                inner,
            );
            // Write-back: the post-draw sync resizes the PTY to the pane.
            if let Some(vim) = &mut app.vim {
                vim.area = inner;
            }
            return;
        }
        // Tree overlay gone under an embedded editor — fall through to the
        // modal so the session is never invisible.
    }
    let area = centered_rect_pct(f.area(), VIM_MODAL_PCT.0, VIM_MODAL_PCT.1);
    f.render_widget(Clear, area);
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(th.accent))
        .title(Span::styled(
            format!(" {} ", vim.title),
            Style::default()
                .fg(th.on_accent)
                .bg(th.accent)
                .add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Line::from(Span::styled(
            " Ctrl+Q: force close ",
            Style::default().fg(th.dim),
        )));
    let inner = block.inner(area);
    f.render_widget(block, area);
    f.render_widget(
        tui_term::widget::PseudoTerminal::new(vim.parser.screen()),
        inner,
    );
    // Write-back: the post-draw sync resizes the PTY to the drawn rect.
    if let Some(vim) = &mut app.vim {
        vim.area = inner;
    }
}

fn draw_overlay(f: &mut Frame, app: &mut App) {
    let th = app.theme;
    let Some(overlay) = app.overlay.clone() else {
        return;
    };
    match overlay {
        Overlay::Menu(menu) => {
            let title_width = menu
                .title
                .as_deref()
                .map(|t| t.chars().count() + 2)
                .unwrap_or(0);
            let label_w = menu
                .items
                .iter()
                .map(|i| i.label.chars().count())
                .max()
                .unwrap_or(8);
            // Rows that expand into a submenu get a right-aligned ▸ in an
            // extra column so the affordance is visible before hovering.
            let any_submenu = menu.items.iter().any(|i| i.action.submenu().is_some());
            // The workspace switcher carries its key verbs in the bottom
            // border as footer hints; the modal widens to fit.
            let hint = menu
                .is_workspace_picker()
                .then_some(" n: new  r: rename  d: delete ");
            // A filterable picker shows its live query in the bottom
            // border; the bare "/" doubles as the type-to-filter hint.
            let filter_line = menu.filter.as_ref().map(|fl| format!(" /{}▏ ", fl.query));
            let width = (label_w + 4 + if any_submenu { 2 } else { 0 })
                .max(title_width + 2)
                .max(hint.map_or(0, |h| h.chars().count() + 2))
                .max(filter_line.as_ref().map_or(0, |l| l.chars().count() + 2))
                .min(f.area().width as usize) as u16;
            // A filtered-to-nothing picker keeps one row for "no match".
            let rows = if menu.items.is_empty() && menu.filter.is_some() {
                1
            } else {
                menu.items.len()
            };
            let height = rows as u16 + 2;
            let area = match menu.at {
                Some((ax, ay)) => {
                    let x = ax.min(f.area().width.saturating_sub(width));
                    let y = if ay + height > f.area().height {
                        ay.saturating_sub(height)
                    } else {
                        ay
                    };
                    Rect {
                        x,
                        y,
                        width,
                        height: height.min(f.area().height),
                    }
                }
                None => centered_rect(f.area(), width, height),
            };
            f.render_widget(Clear, area);
            let mut block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(th.accent));
            if let Some(title) = &menu.title {
                block = block.title(Span::styled(
                    format!(" {title} "),
                    Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                ));
            }
            if let Some(hint) = hint {
                block =
                    block.title_bottom(Line::from(Span::styled(hint, Style::default().fg(th.dim))));
            }
            if let Some(filter_line) = &filter_line {
                let style = if menu.filter.as_ref().is_some_and(|fl| !fl.query.is_empty()) {
                    Style::default().fg(th.accent)
                } else {
                    Style::default().fg(th.dim)
                };
                block = block.title_bottom(Line::from(Span::styled(filter_line.clone(), style)));
            }
            let inner = block.inner(area);
            f.render_widget(block, area);
            if menu.items.is_empty() && menu.filter.is_some() {
                if let Some(row) = row_rect(inner, 0) {
                    f.render_widget(
                        Paragraph::new(Span::styled(" no match ", Style::default().fg(th.dim))),
                        row,
                    );
                }
            }
            // A menu with more items than the frame has rows (the branch
            // picker in a busy repo) slides its window to keep the hovered
            // row visible — the offset is derived from the hover, so the
            // mouse hit-test recomputes the same value.
            let offset = menu.scroll_offset(inner.height as usize);
            for (i, item) in menu.items.iter().enumerate().skip(offset) {
                let Some(row) = row_rect(inner, i - offset) else {
                    break;
                };
                let current_branch = match &item.action {
                    crate::app::MenuAction::CheckoutPrimary { project, branch } => app
                        .tree
                        .worktrees
                        .iter()
                        .any(|w| &w.project_id == project && w.is_main && &w.branch == branch),
                    _ => false,
                };
                let mut style = if item.destructive {
                    Style::default().fg(th.err)
                } else if current_branch {
                    Style::default().fg(CURRENT_BRANCH)
                } else {
                    Style::default()
                };
                if i == menu.hover {
                    style = style.bg(th.sel_bg).add_modifier(Modifier::BOLD);
                }
                let text = if item.action.submenu().is_some() {
                    format!(" {:<label_w$} ▸ ", item.label)
                } else if any_submenu {
                    format!(" {:<label_w$}   ", item.label)
                } else {
                    format!(" {} ", item.label)
                };
                f.render_widget(Paragraph::new(Span::styled(text, style)), row);
            }
            // Record the drawn area for click hit-testing.
            if let Some(Overlay::Menu(m)) = &mut app.overlay {
                m.area = area;
            }
        }
        Overlay::Confirm(confirm) => {
            // Bulk deletes itemize their casualties across several message
            // lines — size the dialog to fit them.
            let mut msg_lines: Vec<String> = confirm.message.lines().map(str::to_owned).collect();
            if let crate::app::PendingAction::StopBusyAndCheckout { sessions, .. } = &confirm.action
            {
                let room = (f.area().height as usize).saturating_sub(4 + msg_lines.len());
                let shown = match sessions.len() > room {
                    true => room.saturating_sub(1),
                    false => sessions.len(),
                };
                msg_lines.extend(sessions[..shown].iter().map(|s| format!("  {s}")));
                if shown < sessions.len() {
                    msg_lines.push(format!("… and {} more", sessions.len() - shown));
                }
            }
            let longest = msg_lines.iter().map(|l| l.chars().count()).max();
            let width = (longest.unwrap_or(0) as u16 + 4).max(52);
            let height = msg_lines.len() as u16 + 4;
            let area = centered_rect(f.area(), width, height);
            f.render_widget(Clear, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(th.err))
                .title(Span::styled(
                    format!(" {} ", confirm.title),
                    Style::default().fg(th.err),
                ));
            let inner = block.inner(area);
            f.render_widget(block, area);
            let mut lines: Vec<Line> = msg_lines.into_iter().map(Line::from).collect();
            lines.push(Line::from(""));
            lines.push(Line::from(vec![
                Span::styled("[Enter/y] confirm", Style::default().fg(th.err)),
                Span::raw("   "),
                Span::styled("[Esc/n] cancel", Style::default().fg(th.dim)),
            ]));
            f.render_widget(Paragraph::new(lines), inner);
        }
        Overlay::Prompt(prompt) => {
            // Path prompts get a wide dialog with the live directory
            // listing between the input and the hint; the dialog grows to
            // fit the listing (at least one row, for the empty message).
            let is_path = prompt.completes_paths();
            let width = if is_path { 72 } else { 56 };
            let list_h = if is_path {
                prompt.dirs.len().clamp(1, 8) as u16
            } else {
                0
            };
            let area = centered_rect(f.area(), width, 6 + list_h);
            f.render_widget(Clear, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(th.accent))
                .title(Span::styled(
                    format!(" {} ", prompt.title),
                    Style::default().fg(th.accent),
                ));
            let inner = block.inner(area);
            f.render_widget(block, area);

            // Row 0: the label, with the listing size tucked after it.
            if let Some(r) = row_rect(inner, 0) {
                let mut spans = vec![Span::styled(
                    prompt.label.clone(),
                    Style::default().fg(th.dim),
                )];
                if prompt.dirs.len() > list_h as usize {
                    spans.push(Span::styled(
                        format!("  ·  {} dirs", prompt.dirs.len()),
                        Style::default().fg(th.dim),
                    ));
                }
                f.render_widget(Paragraph::new(Line::from(spans)), r);
            }

            // Row 1: the input. Long paths scroll under it around the
            // caret; the caret dims while a listing row is highlighted
            // (Enter takes the highlight, not the text).
            if let Some(r) = row_rect(inner, 1) {
                let budget = inner.width.saturating_sub(2) as usize;
                let cursor = if prompt.hover.is_some() {
                    th.dim
                } else {
                    th.text
                };
                let mut spans = vec![Span::raw("> ")];
                spans.extend(input_spans(&prompt.input, budget, cursor, th));
                f.render_widget(Paragraph::new(Line::from(spans)), r);
            }

            // The listing: one raised-fill row per directory, a ● on git
            // repos, the typed partial lit like a fuzzy match. A stateless
            // follow-window keeps the highlighted row visible.
            let mut list_area = Rect::default();
            if is_path {
                list_area = Rect {
                    x: inner.x,
                    y: inner.y + 2,
                    width: inner.width,
                    height: list_h.min(inner.height.saturating_sub(2)),
                };
                if prompt.dirs.is_empty() {
                    if let Some(r) = row_rect(list_area, 0) {
                        f.render_widget(
                            Paragraph::new(Span::styled(
                                "  no matching directories",
                                Style::default().fg(th.dim),
                            )),
                            r,
                        );
                    }
                }
                let (_, partial) = crate::completion::split_input(&prompt.input);
                let start = prompt.window_start(list_area.height as usize);
                for (row, (i, entry)) in prompt.dirs.iter().enumerate().skip(start).enumerate() {
                    let Some(r) = row_rect(list_area, row) else {
                        break;
                    };
                    let marker = if entry.is_repo {
                        Span::styled("● ", Style::default().fg(th.ok))
                    } else {
                        Span::styled("· ", Style::default().fg(th.dim))
                    };
                    let budget = (inner.width as usize).saturating_sub(5);
                    let shown = truncate(&entry.name, budget);
                    // Where the (fuzzy) match actually landed — truncation
                    // can cut matched chars off, so re-derive on `shown`.
                    let positions = crate::completion::match_positions(&shown, partial);
                    let mut spans = vec![Span::raw(" "), marker];
                    spans.extend(fuzzy_highlight_spans(&shown, &positions, th));
                    spans.push(Span::styled("/", Style::default().fg(th.dim)));
                    render_row(f, r, spans, prompt.hover == Some(i), true, th);
                }
            }

            // Bottom row: the key hints.
            if let Some(r) = row_rect(inner, (3 + list_h) as usize) {
                let hint = if is_path {
                    "[Enter] add  [↓↑] pick  [→] open  [←] up  [Tab] complete  [Esc] cancel"
                } else {
                    "[Enter] ok  [⌥←→] word  [Ctrl+u] clear  [Esc] cancel"
                };
                f.render_widget(
                    Paragraph::new(Span::styled(hint, Style::default().fg(th.dim))),
                    r,
                );
            }
            // Record the listing rect for click hit-testing.
            if let Some(Overlay::Prompt(p)) = &mut app.overlay {
                p.list_area = list_area;
            }
        }
        Overlay::Help => {
            // Grouped keymap in two columns: reads by task instead of one
            // giant list, and at ~24 rows it fits a stock terminal window
            // (the old single list clipped its tail on short screens).
            // Key columns come from the live keymap, not hardcoded text:
            // every one of these is rebindable in Settings → Hotkeys, and
            // help that lies about that is worse than no help. Literals
            // are for keys that belong to an overlay rather than the
            // panels, which is why they aren't rebindable.
            use crate::keymap::Action::*;
            enum HelpKeys {
                Lit(&'static str),
                Act(&'static [crate::keymap::Action]),
            }
            use HelpKeys::{Act, Lit};
            type HelpSection = (&'static str, &'static [(HelpKeys, &'static str)]);
            const LEFT: &[HelpSection] = &[
                (
                    "NAVIGATE & SEARCH",
                    &[
                        (Act(&[FocusNext, FocusPrev]), "cycle focus between panels"),
                        (Act(&[FocusLeft, FocusRight]), "move focus left / right"),
                        (Act(&[MoveDown, MoveUp]), "move selection"),
                        (Act(&[Activate]), "drill in / attach session"),
                        (Act(&[Palette]), "fuzzy jump to anything"),
                        (Lit("^o / ^f"), "jump pick: open / focus row"),
                        (Act(&[FindFile]), "find file (^y copies path)"),
                        (Act(&[Grep]), "find in files (git grep)"),
                        (Act(&[TreeBrowser]), "file tree browser"),
                        (Act(&[ViewFile]), "view a file by path"),
                    ],
                ),
                (
                    "PROJECTS",
                    &[
                        (Act(&[New, AddProject]), "add project (2nd: from anywhere)"),
                        (Act(&[MoveProjectDown, MoveProjectUp]), "reorder project"),
                        (Act(&[ToggleDivider]), "divider below (Enter/r: label)"),
                        (Act(&[Delete]), "remove from list"),
                    ],
                ),
                (
                    "WORKTREES & BRANCHES",
                    &[
                        (Act(&[New]), "new worktree (⌘K b: new branch)"),
                        (
                            Act(&[GitDiff]),
                            "git diff (^g/⌘G: compare with a commit or branch, ^r: mark reviewed ✓)",
                        ),
                        (Act(&[OpenRepo]), "open the repo on GitHub"),
                        (Act(&[Pin]), "pin / unpin"),
                        (Act(&[Delete, DeleteAll]), "delete one / delete all"),
                    ],
                ),
                (
                    // Every typed field — names, filters, queries — is the
                    // same line editor (text_input.rs).
                    "TYPING IN A FIELD",
                    &[
                        (Lit("←→ / ⌥←→"), "move by character / by word"),
                        (Lit("^a^e ⌥⌫ ^u^k"), "ends · del word · kill line"),
                    ],
                ),
            ];
            const RIGHT: &[HelpSection] = &[
                (
                    "SESSIONS",
                    &[
                        (Act(&[New]), "new agent (pick CLI kind)"),
                        (Act(&[NewTerminal]), "new shell terminal"),
                        (Act(&[Activate]), "attach session / open link"),
                        (Act(&[Rename]), "rename agent"),
                        (Act(&[Pin]), "pin / unpin"),
                        (
                            Act(&[Archive, Unarchive, ToggleArchived]),
                            "archive / unarchive / show",
                        ),
                        (Act(&[ContextMenu]), "context menu (right-click)"),
                        (Act(&[Delete, DeleteAll]), "delete one / delete all"),
                    ],
                ),
                (
                    "TERMINAL & MOUSE",
                    &[
                        (Act(&[Activate]), "lock input"),
                        (
                            Act(&[ToggleTerminalFullscreen]),
                            "toggle full-screen terminal",
                        ),
                        (Act(&[UnlockTerminal]), "unlock, back to panels"),
                        (Lit("drag"), "select + copy (2×click: word)"),
                        (Lit("⌥click"), "open URL / file under cursor"),
                        (Lit("⇧drag"), "select via your terminal"),
                        (Lit("drag border"), "resize panels"),
                    ],
                ),
                (
                    "GENERAL",
                    &[
                        (Act(&[Workspaces]), "workspaces: switch (n/r/d manage)"),
                        (Act(&[Hosts]), "ssh hosts: connect (a: new, d: del)"),
                        (Act(&[Settings]), "settings (Hotkeys tab rebinds these)"),
                        (Act(&[Metrics]), "memory usage (nebula + agents)"),
                        (Act(&[Splash]), "nebula splash (any key returns)"),
                        (Act(&[Quit, Help]), "quit / toggle this help"),
                    ],
                ),
            ];
            // What to print in the key column: a literal, or every chord
            // each action currently answers to.
            let keys_of = |k: &HelpKeys| -> String {
                match k {
                    Lit(s) => (*s).to_string(),
                    Act(actions) => actions
                        .iter()
                        .map(|a| app.keymap.label(*a))
                        .collect::<Vec<_>>()
                        .join(" / "),
                }
            };
            // Rows a column needs: each section is a header plus its
            // entries, with a blank line between sections.
            let rows = |sections: &[HelpSection]| -> u16 {
                sections
                    .iter()
                    .map(|(_, entries)| entries.len() as u16 + 1)
                    .sum::<u16>()
                    + sections.len().saturating_sub(1) as u16
            };
            let height = rows(LEFT).max(rows(RIGHT)) + 2;
            let area = centered_rect(f.area(), 92, height);
            f.render_widget(Clear, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(th.accent))
                .title(" Help ");
            let inner = block.inner(area);
            f.render_widget(block, area);
            let [left_a, right_a] =
                Layout::horizontal([Constraint::Percentage(50), Constraint::Percentage(50)])
                    .areas(inner);
            let column = |sections: &[HelpSection], width: u16| -> Vec<Line> {
                let mut lines = Vec::new();
                for (i, (title, entries)) in sections.iter().enumerate() {
                    if i > 0 {
                        lines.push(Line::from(""));
                    }
                    lines.push(Line::from(Span::styled(
                        format!(" {title}"),
                        Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
                    )));
                    for (k, v) in *entries {
                        // Rebindable chords vary in width, so the key
                        // column is padded to a fixed 14 and clipped there
                        // — an exotic binding can't shove the descriptions
                        // out of alignment.
                        let keys = truncate(&keys_of(k), 14);
                        lines.push(Line::from(vec![
                            Span::styled(format!(" {keys:<14}"), Style::default().fg(th.accent)),
                            Span::styled(
                                truncate(v, (width as usize).saturating_sub(16)),
                                Style::default().fg(th.dim),
                            ),
                        ]));
                    }
                }
                lines
            };
            f.render_widget(Paragraph::new(column(LEFT, left_a.width)), left_a);
            f.render_widget(Paragraph::new(column(RIGHT, right_a.width)), right_a);
        }
        Overlay::Settings(view) => {
            // A tab strip over a scrolling list. Splitting the settings by
            // tab is what keeps the modal short enough for a stock 24-row
            // terminal now that the Hotkeys tab alone is forty rows.
            let cfg = crate::config::Config::load();
            let tab = view.tab;
            let rows = crate::config::settings_rows(tab);
            // Rows the modal spends on anything but settings: the tab
            // strip and its rule above the body, and a blank + hint +
            // keys + config path below it.
            const CHROME: u16 = 2 + 4;
            let want = rows.len() as u16 + CHROME + 2;
            let height = want.min(f.area().height.saturating_sub(2)).max(CHROME + 3);
            let area = centered_rect(f.area(), 84, height);
            f.render_widget(Clear, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(th.accent))
                .title(Span::styled(
                    " Settings ",
                    Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(area);
            f.render_widget(block, area);

            let dim = Style::default().fg(th.dim);
            let capturing = view.capturing();

            // ---- tab strip ----
            let mut strip: Vec<Span> = Vec::new();
            let mut hits: Vec<(u16, u16)> = Vec::new();
            let mut x = inner.x;
            for (i, t) in crate::config::SETTINGS_TABS.iter().enumerate() {
                strip.push(Span::raw(" "));
                x += 1;
                let label = format!(" {} ", t.title);
                let mut style = Style::default().fg(th.dim);
                if i == tab {
                    style = Style::default()
                        .fg(th.accent)
                        .bg(th.sel_bg)
                        .add_modifier(Modifier::BOLD);
                    // Cursor parked on the strip: brighten the active tab
                    // so ←/→ visibly belong to it.
                    if view.on_tabs {
                        style = style.add_modifier(Modifier::REVERSED);
                    }
                }
                let w = label.chars().count() as u16;
                hits.push((x, x + w));
                x += w;
                strip.push(Span::styled(label, style));
            }
            let mut lines: Vec<Line> = vec![
                Line::from(strip),
                Line::from(Span::styled(
                    "─".repeat(inner.width as usize),
                    Style::default().fg(th.muted),
                )),
            ];

            // ---- body ----
            let body_h = inner.height.saturating_sub(CHROME).max(1) as usize;
            // Same stateless follow-window the panels use, in row space:
            // the selected row stays on screen without any scroll state.
            let sel_row = rows
                .iter()
                .position(|r| r.index() == Some(view.selected))
                .unwrap_or(0);
            let first_row = (sel_row + 1).saturating_sub(body_h);
            for row in rows.iter().skip(first_row).take(body_h) {
                match row {
                    crate::config::SettingsRow::Blank => lines.push(Line::from("")),
                    crate::config::SettingsRow::Header(title) => {
                        lines.push(Line::from(Span::styled(
                            format!(" {title}"),
                            Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
                        )));
                    }
                    crate::config::SettingsRow::Setting(i) => {
                        let spec = crate::config::setting_at(tab, *i)
                            .expect("settings_rows indexes this tab's settings");
                        let value = cfg.value_label(spec.kind);
                        let selected = *i == view.selected && !view.on_tabs;
                        let mut label_style = Style::default();
                        let mut value_style = Style::default().fg(th.accent);
                        if selected {
                            label_style = label_style.bg(th.sel_bg).add_modifier(Modifier::BOLD);
                            value_style = value_style.bg(th.sel_bg).add_modifier(Modifier::BOLD);
                        }
                        lines.push(Line::from(vec![
                            Span::styled(format!("   {:<28}", spec.label), label_style),
                            Span::styled(format!("[{value}]"), value_style),
                        ]));
                    }
                    crate::config::SettingsRow::Hotkey(i) => {
                        let spec = crate::keymap::spec_at(*i)
                            .expect("settings_rows indexes the action table");
                        let selected = *i == view.selected && !view.on_tabs;
                        let value = if selected && capturing {
                            "press a key…".to_string()
                        } else {
                            app.keymap.display_at(*i)
                        };
                        let reach = app.keymap.reach_at(*i);
                        let ambiguous = app.keymap.is_ambiguous(*i);
                        let mut label_style = Style::default();
                        let mut value_style =
                            Style::default().fg(if reach.is_fine() && !ambiguous {
                                th.accent
                            } else {
                                th.warn
                            });
                        if selected {
                            label_style = label_style.bg(th.sel_bg).add_modifier(Modifier::BOLD);
                            value_style = value_style.bg(th.sel_bg).add_modifier(Modifier::BOLD);
                        }
                        // A row the host terminal probably can't deliver
                        // says so on the row, not only when you bind it.
                        let flag = match (ambiguous, reach) {
                            (true, _) | (_, crate::keymap::Reach::Blocked) => "✗",
                            (_, crate::keymap::Reach::Risky) => "⚠",
                            _ => " ",
                        };
                        // No brackets here, unlike the value tabs: `^]` is
                        // a bindable chord and `[^q ^]]` is unreadable.
                        lines.push(Line::from(vec![
                            Span::styled(format!("   {:<28}", spec.label), label_style),
                            Span::styled(format!("{value:<18}"), value_style),
                            Span::styled(flag.to_string(), Style::default().fg(th.warn)),
                        ]));
                    }
                }
            }
            for _ in lines.len()..(body_h + 2) {
                lines.push(Line::from(""));
            }

            // ---- footer: notice or hint, then the keys, then the file ----
            lines.push(Line::from(""));
            match &view.notice {
                Some((text, level)) => lines.push(Line::from(Span::styled(
                    truncate(&format!(" {text}"), inner.width as usize),
                    match level {
                        crate::app::NoticeLevel::Warn => Style::default().fg(th.warn),
                        crate::app::NoticeLevel::Info => Style::default().fg(th.muted),
                    },
                ))),
                None => {
                    // A row the config file has double-booked explains
                    // itself in place of its usual hint — that's the more
                    // urgent thing to say about it.
                    let shadowed = view
                        .is_hotkeys()
                        .then(|| app.keymap.shadowed_by(view.selected))
                        .filter(|names| !names.is_empty());
                    match shadowed {
                        Some(names) => lines.push(Line::from(Span::styled(
                            truncate(
                                &format!(
                                    " ✗ this key also belongs to {} — whichever is listed first wins",
                                    names.join(", ")
                                ),
                                inner.width as usize,
                            ),
                            Style::default().fg(th.warn),
                        ))),
                        None => {
                            let hint = crate::config::hint_at(tab, view.selected);
                            lines.push(Line::from(Span::styled(
                                truncate(&format!(" {hint}"), inner.width as usize),
                                dim,
                            )));
                        }
                    }
                }
            }
            lines.push(Line::from(Span::styled(
                truncate(
                    &format!(" {}", settings_keys_hint(&view)),
                    inner.width as usize,
                ),
                dim,
            )));
            let path = nebula_core::paths::config_path();
            lines.push(Line::from(Span::styled(
                truncate(&format!(" {}", path.display()), inner.width as usize),
                dim,
            )));
            f.render_widget(Paragraph::new(lines), inner);
            if let Some(Overlay::Settings(v)) = &mut app.overlay {
                v.area = area;
                v.tab_hits = hits;
                v.first_row = first_row;
                v.body_area = Rect {
                    x: inner.x,
                    y: inner.y + 2,
                    width: inner.width,
                    height: body_h as u16,
                };
            }
        }
        Overlay::Metrics(view) => {
            // One row per live session (biggest first), then nebula's own
            // two processes; above them, a rollup per agent kind so "how
            // much is claude using?" reads off in one line.
            struct Row {
                name: String,
                context: String,
                pid: u32,
                procs: u32,
                bytes: u64,
                /// None = one of nebula's own processes (not openable).
                sref: Option<SessionRef>,
            }
            let mut rows: Vec<Row> = Vec::new();
            // kind label → (session count, procs, bytes); BTreeMap for a
            // stable claude / codex / cursor / shells order.
            let mut kinds: std::collections::BTreeMap<&'static str, (u32, u32, u64)> =
                std::collections::BTreeMap::new();
            let mut sessions_total: u64 = 0;

            // `project/branch` home of a worktree, for the WHERE column.
            let wt_context = |wt_id: &nebula_core::WorktreeId| -> String {
                app.tree
                    .worktrees
                    .iter()
                    .find(|w| &w.id == wt_id)
                    .map(|w| {
                        let project = app
                            .tree
                            .projects
                            .iter()
                            .find(|p| p.id == w.project_id)
                            .map(|p| p.name.as_str())
                            .unwrap_or("?");
                        format!("{project}/{}", w.branch)
                    })
                    .unwrap_or_default()
            };

            if let Some(snap) = &view.snapshot {
                for m in &snap.sessions {
                    let (name, context, kind) = match &m.session {
                        SessionRef::Agent(id) => {
                            let agent = app.tree.agents.iter().find(|a| &a.id == id);
                            let name = agent
                                .map(|a| format!("{} ({})", a.name, a.kind.as_str()))
                                .unwrap_or_else(|| "(unknown agent)".into());
                            let context = agent
                                .map(|a| wt_context(&a.worktree_id))
                                .unwrap_or_default();
                            let kind = agent.map(|a| a.kind.as_str()).unwrap_or("agents");
                            (name, context, kind)
                        }
                        SessionRef::Terminal(id) => {
                            let term = app.tree.terminals.iter().find(|t| &t.id == id);
                            let name = term
                                .map(|t| t.name.clone())
                                .unwrap_or_else(|| "(unknown terminal)".into());
                            let context =
                                term.map(|t| wt_context(&t.worktree_id)).unwrap_or_default();
                            (name, context, "shells")
                        }
                    };
                    let entry = kinds.entry(kind).or_default();
                    entry.0 += 1;
                    entry.1 += m.procs;
                    entry.2 += m.rss_bytes;
                    sessions_total += m.rss_bytes;
                    rows.push(Row {
                        name,
                        context,
                        pid: m.pid,
                        procs: m.procs,
                        bytes: m.rss_bytes,
                        sref: Some(m.session.clone()),
                    });
                }
                rows.sort_by(|a, b| b.bytes.cmp(&a.bytes));
                rows.push(Row {
                    name: "nebula daemon".into(),
                    context: String::new(),
                    pid: snap.daemon_pid,
                    procs: 1,
                    bytes: snap.daemon_rss_bytes,
                    sref: None,
                });
                rows.push(Row {
                    name: "nebula ui (this window)".into(),
                    context: String::new(),
                    pid: std::process::id(),
                    procs: 1,
                    bytes: view.client_rss_bytes,
                    sref: None,
                });
            }

            // The cursor follows the session it was on across refresh
            // re-sorts (sizes move rows around); nebula's own rows sit at
            // fixed positions, so the index fallback covers them.
            let prev = view.rows.get(view.selected).cloned().flatten();
            let selected = prev
                .and_then(|sref| rows.iter().position(|r| r.sref.as_ref() == Some(&sref)))
                .unwrap_or(view.selected)
                .min(rows.len().saturating_sub(1));

            let dim = Style::default().fg(th.dim);
            let header = Style::default().fg(th.muted).add_modifier(Modifier::BOLD);
            let mem_style = Style::default().fg(th.accent);
            let plural = |n: u32| if n == 1 { "" } else { "s" };

            let mut lines: Vec<Line> = Vec::new();
            let mut scroll = 0usize;
            let mut shown = 0usize;
            let mut rows_start = 0usize;
            if let Some(snap) = &view.snapshot {
                // Rollup: one line per agent kind, then nebula, then total.
                for (kind, (n, procs, bytes)) in &kinds {
                    let unit = if *kind == "shells" {
                        "terminal"
                    } else {
                        "session"
                    };
                    let detail =
                        format!("{n} {unit}{} · {procs} proc{}", plural(*n), plural(*procs));
                    lines.push(Line::from(vec![
                        Span::styled(format!(" {kind:<8} "), header),
                        Span::styled(format!("{detail:<42}"), dim),
                        Span::styled(format!("{:>9}", fmt_mem(*bytes)), mem_style),
                    ]));
                }
                let nebula_bytes = snap.daemon_rss_bytes + view.client_rss_bytes;
                lines.push(Line::from(vec![
                    Span::styled(" nebula   ", header),
                    Span::styled(format!("{:<42}", "daemon + this ui"), dim),
                    Span::styled(format!("{:>9}", fmt_mem(nebula_bytes)), mem_style),
                ]));
                let total = sessions_total + nebula_bytes;
                let note = if snap.system_total_bytes > 0 {
                    format!(
                        "{:.1}% of {} installed",
                        100.0 * total as f64 / snap.system_total_bytes as f64,
                        fmt_mem(snap.system_total_bytes)
                    )
                } else {
                    String::new()
                };
                lines.push(Line::from(vec![
                    Span::styled(" total    ", Style::default().add_modifier(Modifier::BOLD)),
                    Span::styled(format!("{note:<42}"), dim),
                    Span::styled(
                        format!("{:>9}", fmt_mem(total)),
                        mem_style.add_modifier(Modifier::BOLD),
                    ),
                ]));
                lines.push(Line::from(""));
                lines.push(Line::from(Span::styled(
                    format!(
                        " {:<28} {:<15} {:>6} {:>5} {:>9}",
                        "SESSION", "WHERE", "PID", "PROCS", "MEM"
                    ),
                    header,
                )));
                // Scrolled window over the rows; everything above stays put.
                let space = f.area().height.saturating_sub(lines.len() as u16 + 4) as usize;
                shown = rows.len().min(16).min(space.max(3));
                scroll = view.scroll.min(rows.len().saturating_sub(shown));
                // Keep the cursor inside the window.
                if selected < scroll {
                    scroll = selected;
                } else if shown > 0 && selected >= scroll + shown {
                    scroll = selected + 1 - shown;
                }
                rows_start = lines.len();
                for (i, row) in rows.iter().enumerate().skip(scroll).take(shown) {
                    let name_style = if row.sref.is_none() {
                        dim
                    } else {
                        Style::default()
                    };
                    let sel = |s: Style| {
                        if i == selected {
                            s.bg(th.sel_bg).add_modifier(Modifier::BOLD)
                        } else {
                            s
                        }
                    };
                    lines.push(Line::from(vec![
                        Span::styled(
                            format!(" {:<28} ", truncate(&row.name, 28)),
                            sel(name_style),
                        ),
                        Span::styled(format!("{:<15} ", truncate(&row.context, 15)), sel(dim)),
                        Span::styled(format!("{:>6} {:>5} ", row.pid, row.procs), sel(dim)),
                        Span::styled(format!("{:>9}", fmt_mem(row.bytes)), sel(mem_style)),
                    ]));
                }
                if rows.len() > shown {
                    lines.push(Line::from(Span::styled(
                        format!(" {}-{} of {}", scroll + 1, scroll + shown, rows.len()),
                        dim,
                    )));
                }
            } else {
                lines.push(Line::from(Span::styled(" measuring…", dim)));
            }

            let height = (lines.len() as u16 + 2).min(f.area().height.saturating_sub(2));
            let area = centered_rect(f.area(), 74, height);
            f.render_widget(Clear, area);
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(th.accent))
                .title(Span::styled(
                    " Memory ",
                    Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(area);
            f.render_widget(block, area);
            f.render_widget(Paragraph::new(lines), inner);
            if let Some(Overlay::Metrics(v)) = &mut app.overlay {
                v.area = area;
                v.scroll = scroll;
                v.selected = selected;
                v.rows = rows.into_iter().map(|r| r.sref).collect();
                v.list_area = Rect {
                    x: inner.x,
                    y: inner.y + rows_start as u16,
                    width: inner.width,
                    height: (shown as u16).min(inner.height.saturating_sub(rows_start as u16)),
                };
            }
        }
        Overlay::Diff(view) => {
            let area = centered_rect_pct(f.area(), 92, 90);
            f.render_widget(Clear, area);
            let area = match review_status_line(&view, area.width, th) {
                Some(line) => {
                    let [status, rest] =
                        Layout::vertical([Constraint::Length(1), Constraint::Min(0)]).areas(area);
                    f.render_widget(Paragraph::new(line), status);
                    rest
                }
                None => area,
            };
            // Cap first, floor second: on a tiny screen the file list keeps
            // its minimum and Min(20) squeezes the diff pane instead.
            let files_w = view
                .files_width
                .min(area.width.saturating_sub(crate::app::MIN_DIFF_PANE_W))
                .max(crate::app::MIN_DIFF_FILES_W);
            let [files_a, diff_a] =
                Layout::horizontal([Constraint::Length(files_w), Constraint::Min(20)]).areas(area);

            // Left: changed-file list; a stateless follow-window keeps the
            // selected row visible.
            let mut files_title = if view.filter.is_empty() {
                format!("Files ({})", view.files.len())
            } else {
                format!("Files ({}/{})", view.matches.len(), view.files.len())
            };
            if !view.reviewed.is_empty() {
                files_title.push_str(&format!(" · {}✓", view.reviewed.len()));
            }
            let block = panel_block(&files_title, true, th);
            let files_inner = block.inner(files_a);
            f.render_widget(block, files_a);

            // First row: the always-on fuzzy filter input.
            if let Some(filter_area) = row_rect(files_inner, 0) {
                let line = search_line(&view.filter, "type to filter…", filter_area, th);
                f.render_widget(Paragraph::new(line), filter_area);
            }
            // Second row: what the list compares (▾ opens the ^g picker).
            let base_area = row_rect(files_inner, 1).unwrap_or_default();
            if base_area.height > 0 {
                let label = match &view.base {
                    DiffBase::WorkingTree => "Working tree".to_string(),
                    DiffBase::Upstream(name) | DiffBase::Branch(name) => format!("vs {name}"),
                    DiffBase::Commit(c) => format!("{} {}", c.short, c.subject),
                };
                let budget = (base_area.width as usize).saturating_sub(3);
                f.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled("▾ ", Style::default().fg(th.accent)),
                        Span::styled(
                            truncate(&label, budget),
                            Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                        ),
                    ])),
                    base_area,
                );
            }
            // Under it: a pinned "Current" row (the uncommitted changes,
            // when the source has a working tree) and the recent commits,
            // a short scrollable strip (⇥/⇧⇥ step through both); the file
            // list keeps at least one row.
            let strip_h =
                view.commits
                    .len()
                    .min(crate::app::DIFF_COMMIT_ROWS)
                    .min(files_inner.height.saturating_sub(4) as usize) as u16;
            let current_area = Rect {
                y: files_inner.y + 2,
                height: strip_h.min(u16::from(view.source.has_working_tree())),
                ..files_inner
            };
            if current_area.height > 0 {
                let on = view.base.is_working_tree();
                let style = if on {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(th.dim)
                };
                f.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled(if on { "● " } else { "  " }, Style::default().fg(th.ok)),
                        Span::styled("Current", style),
                        Span::styled("  uncommitted", Style::default().fg(th.dim)),
                    ])),
                    current_area,
                );
            }
            let commits_area = Rect {
                y: current_area.y + current_area.height,
                height: strip_h,
                ..files_inner
            };
            let commit_start = view.commit_window_start(strip_h as usize);
            for (row, c) in view.commits.iter().skip(commit_start).enumerate() {
                let Some(row_area) = row_rect(commits_area, row) else {
                    break;
                };
                let current = matches!(&view.base, DiffBase::Commit(b) if b == c);
                let subject_style = if current {
                    Style::default().add_modifier(Modifier::BOLD)
                } else {
                    Style::default().fg(th.dim)
                };
                let age = format!(" {}", c.age());
                let budget = (row_area.width as usize)
                    .saturating_sub(3 + c.short.chars().count() + age.chars().count());
                let subject = truncate(&c.subject, budget);
                let pad = budget.saturating_sub(subject.chars().count());
                f.render_widget(
                    Paragraph::new(Line::from(vec![
                        Span::styled(
                            if current { "● " } else { "  " },
                            Style::default().fg(th.ok),
                        ),
                        Span::styled(format!("{} ", c.short), Style::default().fg(th.accent)),
                        Span::styled(subject, subject_style),
                        Span::styled(format!("{:pad$}{age}", ""), Style::default().fg(th.dim)),
                    ])),
                    row_area,
                );
            }
            let list_inner = Rect {
                y: commits_area.y + strip_h,
                height: files_inner
                    .height
                    .saturating_sub(2 + current_area.height + strip_h),
                ..files_inner
            };
            let start = view.window_start(list_inner.height as usize);

            if view.matches.is_empty() {
                if let Some(row_area) = row_rect(list_inner, 0) {
                    f.render_widget(
                        Paragraph::new(Span::styled("no matches", Style::default().fg(th.dim))),
                        row_area,
                    );
                }
            }
            for (row, (i, m)) in view.matches.iter().enumerate().skip(start).enumerate() {
                let Some(row_area) = row_rect(list_inner, row) else {
                    break;
                };
                let file = &view.files[m.file];
                let status_color = match (file.xy[0], file.xy[1]) {
                    ('?', '?') | ('A', _) => th.ok,
                    ('D', _) | (_, 'D') => th.err,
                    ('R', _) | ('C', _) => th.accent,
                    _ => th.warn,
                };
                let budget = (list_inner.width as usize).saturating_sub(5);
                let mut spans = vec![
                    Span::styled(
                        format!("{} ", file.status_str()),
                        Style::default().fg(status_color),
                    ),
                    if view.reviewed.contains_key(&file.path) {
                        Span::styled("✓ ", Style::default().fg(th.ok))
                    } else {
                        Span::raw("  ")
                    },
                ];
                let shown = truncate(&file.path, budget);
                let used = shown.chars().count();
                spans.extend(fuzzy_highlight_spans(&shown, &m.positions, th));
                if let Some(orig) = &file.orig_path {
                    let rest = budget.saturating_sub(used);
                    if rest > 3 {
                        spans.push(Span::styled(
                            truncate(&format!(" ← {orig}"), rest),
                            Style::default().fg(th.dim),
                        ));
                    }
                }
                render_row(f, row_area, spans, i == view.selected, true, th);
            }

            // Right: the selected file's diff, scrolled.
            let sel_path = view.selected_file().map(|d| d.path.as_str()).unwrap_or("");
            let sel_reviewed = view.reviewed.contains_key(sel_path);
            let title = truncate(
                &format!(
                    "{}{}: {}{}",
                    view.branch,
                    view.base.title_suffix(),
                    sel_path,
                    if sel_reviewed { " ✓" } else { "" }
                ),
                (diff_a.width as usize).saturating_sub(4),
            );
            let hint = if view.mark_scope().is_some() {
                " ⇥/⇧⇥: commits  ^g/⌘G: compare with…  ^r: toggle reviewed "
            } else {
                " ⇥/⇧⇥: commits  ^g/⌘G: compare with… "
            };
            let mut block = panel_block(&title, true, th)
                .title_bottom(Line::from(Span::styled(hint, Style::default().fg(th.dim))));
            let diff_inner = block.inner(diff_a);
            let max_scroll = (view.diff_line_count as u16).saturating_sub(diff_inner.height.max(1));
            let scroll = view.scroll.min(max_scroll);
            if max_scroll > 0 {
                block = block.title_bottom(
                    Line::from(Span::styled(
                        format!(" {}/{} ", scroll + 1, view.diff_line_count),
                        Style::default().fg(th.dim),
                    ))
                    .right_aligned(),
                );
            }
            f.render_widget(block, diff_a);
            let lines: Vec<Line> = view
                .diff
                .lines()
                .map(|l| {
                    let style = match classify_diff_line(l) {
                        DiffLineKind::Add => Style::default().fg(th.ok),
                        DiffLineKind::Remove => Style::default().fg(th.err),
                        DiffLineKind::Hunk => Style::default().fg(th.accent),
                        DiffLineKind::Header => Style::default().fg(th.dim),
                        DiffLineKind::Context => Style::default(),
                    };
                    Line::from(Span::styled(l.to_string(), style))
                })
                .collect();
            if view.files.is_empty() {
                let what = match &view.base {
                    DiffBase::WorkingTree => "working tree clean".to_string(),
                    DiffBase::Upstream(name) | DiffBase::Branch(name) => {
                        format!("nothing differs from {name}")
                    }
                    DiffBase::Commit(c) => format!("{} touches no files", c.short),
                };
                f.render_widget(
                    Paragraph::new(Span::styled(
                        format!("{what} — ^g compares with a branch or a commit"),
                        Style::default().fg(th.dim),
                    )),
                    diff_inner,
                );
            } else {
                f.render_widget(Paragraph::new(lines).scroll((scroll, 0)), diff_inner);
            }

            // The ^g base picker: a centered popup over the modal listing
            // the working tree, the upstream and the recent commits — or,
            // in branch mode, the other branches.
            let picker_rects = view.picker.as_ref().map(|picker| {
                let rows = view.picker_rows();
                let width = (area.width.saturating_sub(8)).clamp(24, 96);
                let height = (rows.max(1) as u16 + 2).min(area.height.saturating_sub(4).max(3));
                let tab = |label: &'static str, on: bool| {
                    let style = if on {
                        Style::default().fg(th.accent).add_modifier(Modifier::BOLD)
                    } else {
                        Style::default().fg(th.dim)
                    };
                    Span::styled(label, style)
                };
                let popup = centered_rect(area, width, height);
                f.render_widget(Clear, popup);
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(th.accent))
                    .title(Line::from(vec![
                        Span::styled(" Compare with: ", Style::default().fg(th.accent)),
                        tab("Commits", !picker.branches),
                        Span::styled(" │ ", Style::default().fg(th.dim)),
                        tab("Branches ", picker.branches),
                    ]))
                    .title_bottom(Line::from(Span::styled(
                        " ↑↓ move  ⇥ commits/branches  ⏎ pick  esc ",
                        Style::default().fg(th.dim),
                    )));
                let inner = block.inner(popup);
                f.render_widget(block, popup);
                if rows == 0 {
                    if let Some(row_area) = row_rect(inner, 0) {
                        f.render_widget(
                            Paragraph::new(Span::styled(
                                "  no other branches",
                                Style::default().fg(th.dim),
                            )),
                            row_area,
                        );
                    }
                }
                let offset = picker.scroll_offset(inner.height as usize);
                let budget = (inner.width as usize).saturating_sub(2);
                for row in offset..rows {
                    let Some(row_area) = row_rect(inner, row - offset) else {
                        break;
                    };
                    let current = view.picker_base(row).as_ref() == Some(&view.base);
                    let marker = if current { "● " } else { "  " };
                    let spans = match view.picker_base(row) {
                        Some(DiffBase::WorkingTree) => vec![
                            Span::styled(marker, Style::default().fg(th.ok)),
                            Span::raw("Working tree"),
                            Span::styled(
                                "  uncommitted changes vs HEAD",
                                Style::default().fg(th.dim),
                            ),
                        ],
                        Some(DiffBase::Upstream(name)) => vec![
                            Span::styled(marker, Style::default().fg(th.ok)),
                            Span::raw(format!("Working tree vs {name}")),
                            Span::styled(
                                "  everything not on the upstream",
                                Style::default().fg(th.dim),
                            ),
                        ],
                        Some(DiffBase::Branch(name)) => vec![
                            Span::styled(marker, Style::default().fg(th.ok)),
                            Span::raw(truncate(name.label(), budget.saturating_sub(2))),
                        ],
                        Some(DiffBase::Commit(c)) => {
                            let head = format!("{} ", c.short);
                            let tail = format!("  {}", c.when);
                            let subject_w = budget
                                .saturating_sub(marker.chars().count() + head.chars().count())
                                .saturating_sub(tail.chars().count());
                            vec![
                                Span::styled(marker, Style::default().fg(th.ok)),
                                Span::styled(head, Style::default().fg(th.accent)),
                                Span::raw(truncate(&c.subject, subject_w)),
                                Span::styled(tail, Style::default().fg(th.dim)),
                            ]
                        }
                        None => Vec::new(),
                    };
                    render_row(f, row_area, spans, row == picker.hover, true, th);
                }
                (popup, inner)
            });

            let queue_rects = view.queue_picker.as_ref().map(|picker| {
                let entries = &view.queue_snapshot.entries;
                let width = (area.width.saturating_sub(8)).clamp(24, 96);
                let height = (entries.len() as u16 + 2).min(area.height.saturating_sub(4).max(3));
                let popup = centered_rect(area, width, height);
                f.render_widget(Clear, popup);
                let block = Block::default()
                    .borders(Borders::ALL)
                    .border_type(BorderType::Rounded)
                    .border_style(Style::default().fg(th.accent))
                    .title(Span::styled(" To review ", Style::default().fg(th.accent)))
                    .title_bottom(Line::from(Span::styled(
                        " ↑↓ move  ⏎ open  esc ",
                        Style::default().fg(th.dim),
                    )));
                let inner = block.inner(popup);
                f.render_widget(block, popup);
                let name_w = entries
                    .iter()
                    .map(|e| e.branch.chars().count())
                    .max()
                    .unwrap_or(0)
                    .min((inner.width as usize).saturating_sub(44));
                let offset = picker.scroll_offset(inner.height as usize);
                for (row, entry) in entries.iter().enumerate().skip(offset) {
                    let Some(row_area) = row_rect(inner, row - offset) else {
                        break;
                    };
                    let marker = if entry.fully_reviewed() {
                        "✓ "
                    } else if Some(&entry.worktree) == view.worktree.as_ref() {
                        "● "
                    } else {
                        "  "
                    };
                    let mut spans = vec![
                        Span::styled(marker, Style::default().fg(th.ok)),
                        Span::raw(format!("{:name_w$}", truncate(&entry.branch, name_w))),
                    ];
                    match &entry.changes {
                        Ok(_) if entry.fully_reviewed() => {
                            spans.push(Span::styled("   reviewed", Style::default().fg(th.dim)))
                        }
                        Ok(changes) => spans.extend([
                            Span::styled(
                                format!("   {:<14}", entry.agents.label()),
                                Style::default().fg(th.dim),
                            ),
                            Span::raw(format!("  {:>9}", changes.files_label())),
                            Span::styled(
                                format!("  {:>5}", format!("+{}", changes.added)),
                                Style::default().fg(th.ok),
                            ),
                            Span::styled(
                                format!(" −{}", changes.removed),
                                Style::default().fg(th.err),
                            ),
                        ]),
                        Err(error) => spans.push(Span::styled(
                            truncate(
                                &format!("   {error}"),
                                (inner.width as usize).saturating_sub(name_w + 2),
                            ),
                            Style::default().fg(th.err),
                        )),
                    }
                    render_row(f, row_area, spans, row == picker.hover, true, th);
                }
                (popup, inner)
            });

            // Write-back (draw works on a clone): page size for key paging,
            // scroll re-clamped so resizes never strand the view.
            if let Some(Overlay::Diff(v)) = &mut app.overlay {
                if let (Some(p), Some((popup, inner))) = (&mut v.queue_picker, queue_rects) {
                    p.area = popup;
                    p.list_area = inner;
                }
                v.view_height = diff_inner.height;
                v.scroll = scroll;
                v.list_area = list_inner;
                v.list_scroll = start;
                v.base_area = base_area;
                v.commits_area = commits_area;
                v.current_area = current_area;
                v.commit_scroll = commit_start;
                v.area = area;
                v.files_width = files_w;
                if let (Some(p), Some((popup, inner))) = (&mut v.picker, picker_rects) {
                    p.area = popup;
                    p.list_area = inner;
                }
            }
        }
        Overlay::Palette(palette) => {
            let area = command_palette_area(f.area());
            f.render_widget(Clear, area);
            let name = if palette.sessions_only {
                "Sessions"
            } else {
                "Jump to"
            };
            let title = if palette.query.is_empty() {
                format!(" {name} ")
            } else {
                format!(
                    " {name} ({}/{}) ",
                    palette.matches.len(),
                    palette.items.len()
                )
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(th.accent))
                .title(Span::styled(
                    title,
                    Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(area);
            f.render_widget(block, area);

            // First row: the always-on fuzzy query input.
            if let Some(query_area) = row_rect(inner, 0) {
                let line = search_line(&palette.query, "type to search…", query_area, th);
                f.render_widget(Paragraph::new(line), query_area);
            }
            let list_inner = Rect {
                y: inner.y + 1,
                height: inner.height.saturating_sub(1),
                ..inner
            };

            if palette.matches.is_empty() {
                if let Some(row_area) = row_rect(list_inner, 0) {
                    f.render_widget(
                        Paragraph::new(Span::styled("no matches", Style::default().fg(th.dim))),
                        row_area,
                    );
                }
            }
            let start = follow_window(palette.selected, list_inner.height as usize);
            for (row, (i, m)) in palette.matches.iter().enumerate().skip(start).enumerate() {
                let Some(row_area) = row_rect(list_inner, row) else {
                    break;
                };
                let item = &palette.items[m.item];
                // Kind lives in the glyph's shape; its color — and the
                // hollow variant standing in for the panels' `○` — come
                // from the same status the row carries in its panel, so a
                // running session reads as running here too. The row text
                // stays quiet (dim parent path, bright leaf) so the
                // cyan-bold match highlight is the loudest thing in the
                // list, and the leaf sweeps exactly like its panel row.
                let (solid, hollow) = match &item.target {
                    PaletteTarget::Project(_) => ("▪ ", "▫ "),
                    PaletteTarget::Worktree(_) => ("▸ ", "▹ "),
                    PaletteTarget::Session(_) => ("● ", "○ "),
                };
                // Archived rows stay quiet even if their last status was
                // live — the Sessions panel's `⊘` rule.
                let status = if item.archived { None } else { item.status };
                let (glyph, glyph_color) = if item.archived {
                    ("⊘ ", th.dim)
                } else {
                    match status {
                        Some(AgentStatus::Running) => (solid, th.warn),
                        Some(AgentStatus::Finished) => (solid, th.ok),
                        Some(AgentStatus::NeedsFeedback) => (solid, th.err),
                        Some(AgentStatus::Terminated) => (solid, th.special),
                        Some(AgentStatus::Fresh) => (solid, th.dim),
                        Some(AgentStatus::Disconnected) | None => (hollow, th.dim),
                    }
                };
                let budget = (list_inner.width as usize).saturating_sub(4);
                let shown = truncate(&item.text, budget);
                // Truncation puts `…` at the last char of `shown`; a match
                // landing on that index must not light the ellipsis.
                let shown_len = shown.chars().count();
                let positions = if shown_len < item.text.chars().count() {
                    let keep = m
                        .positions
                        .iter()
                        .take_while(|&&p| p + 1 < shown_len)
                        .count();
                    &m.positions[..keep]
                } else {
                    &m.positions[..]
                };
                let mut spans = vec![Span::styled(glyph, Style::default().fg(glyph_color))];
                spans.extend(path_highlight_spans(
                    &shown,
                    positions,
                    item.archived,
                    sweep_ramp(status, th, app.animations),
                    app.sweep_phase(),
                    th,
                ));
                render_row(f, row_area, spans, i == palette.selected, true, th);
            }

            // Write-back (draw works on a clone): rects for mouse
            // hit-testing.
            if let Some(Overlay::Palette(p)) = &mut app.overlay {
                p.area = area;
                p.list_area = list_inner;
            }
        }
        Overlay::Files(finder) => {
            let area = centered_rect(f.area(), 72, 20);
            f.render_widget(Clear, area);
            let title = if finder.query.is_empty() {
                format!(" Find file — {} ({}) ", finder.branch, finder.files.len())
            } else {
                format!(
                    " Find file — {} ({}/{}) ",
                    finder.branch,
                    finder.matches.len(),
                    finder.files.len()
                )
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(th.accent))
                .title(Span::styled(
                    title,
                    Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(area);
            f.render_widget(block, area);

            // First row: the always-on fuzzy query input.
            if let Some(query_area) = row_rect(inner, 0) {
                let line = search_line(&finder.query, "type to filter…", query_area, th);
                f.render_widget(Paragraph::new(line), query_area);
            }
            let list_inner = Rect {
                y: inner.y + 1,
                height: inner.height.saturating_sub(1),
                ..inner
            };

            if finder.matches.is_empty() {
                if let Some(row_area) = row_rect(list_inner, 0) {
                    f.render_widget(
                        Paragraph::new(Span::styled("no matches", Style::default().fg(th.dim))),
                        row_area,
                    );
                }
            }
            let start = follow_window(finder.selected, list_inner.height as usize);
            for (row, (i, m)) in finder.matches.iter().enumerate().skip(start).enumerate() {
                let Some(row_area) = row_rect(list_inner, row) else {
                    break;
                };
                let path = &finder.files[m.file];
                let budget = (list_inner.width as usize).saturating_sub(2);
                let shown = truncate(path, budget);
                // Truncation puts `…` at the last char of `shown`; a match
                // landing on that index must not light the ellipsis.
                let shown_len = shown.chars().count();
                let positions = if shown_len < path.chars().count() {
                    let keep = m
                        .positions
                        .iter()
                        .take_while(|&&p| p + 1 < shown_len)
                        .count();
                    &m.positions[..keep]
                } else {
                    &m.positions[..]
                };
                let mut spans = vec![Span::raw(" ")];
                spans.extend(fuzzy_highlight_spans(&shown, positions, th));
                render_row(f, row_area, spans, i == finder.selected, true, th);
            }

            // Write-back (draw works on a clone): rects for mouse
            // hit-testing.
            if let Some(Overlay::Files(fin)) = &mut app.overlay {
                fin.area = area;
                fin.list_area = list_inner;
            }
        }
        Overlay::Grep(view) => {
            let area = centered_rect_pct(f.area(), 88, 76);
            f.render_widget(Clear, area);
            let title = if view.query.chars().count() < crate::grep_search::MIN_QUERY_LEN {
                format!(" Find in files — {} ", view.branch)
            } else if view.truncated {
                format!(
                    " Find in files — {} ({}+ hits) ",
                    view.branch,
                    view.hits.len()
                )
            } else {
                format!(
                    " Find in files — {} ({} hits) ",
                    view.branch,
                    view.hits.len()
                )
            };
            let title = if view.parsed.paths.is_empty() {
                title
            } else {
                format!("{title}in {} ", view.parsed.paths.join(" "))
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(th.accent))
                .title(Span::styled(
                    title,
                    Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                ));
            let inner = block.inner(area);
            f.render_widget(block, area);

            // First row: the always-live grep query.
            if let Some(query_area) = row_rect(inner, 0) {
                let line = search_line(&view.query, "type to search…", query_area, th);
                f.render_widget(Paragraph::new(line), query_area);
            }
            let body = Rect {
                y: inner.y + 1,
                height: inner.height.saturating_sub(1),
                ..inner
            };
            let (list_inner, preview_outer) = if body.width >= GREP_PREVIEW_MIN_W {
                let [list, preview] =
                    Layout::horizontal([Constraint::Percentage(40), Constraint::Min(0)])
                        .areas(body);
                (list, Some(preview))
            } else {
                (body, None)
            };

            // Placeholder row: error, too-short query, or an empty result.
            let placeholder = if let Some(err) = &view.error {
                Some(Span::styled(err.clone(), Style::default().fg(th.err)))
            } else if view.query.chars().count() < crate::grep_search::MIN_QUERY_LEN {
                Some(Span::styled(
                    format!(
                        "type at least {} characters to search",
                        crate::grep_search::MIN_QUERY_LEN
                    ),
                    Style::default().fg(th.dim),
                ))
            } else if view.hits.is_empty() {
                Some(Span::styled("no matches", Style::default().fg(th.dim)))
            } else {
                None
            };
            if let (Some(span), Some(row_area)) = (placeholder, row_rect(list_inner, 0)) {
                f.render_widget(Paragraph::new(span), row_area);
            }

            let start = follow_window(view.selected, list_inner.height as usize);
            for (row, (i, hit)) in view.hits.iter().enumerate().skip(start).enumerate() {
                let Some(row_area) = row_rect(list_inner, row) else {
                    break;
                };
                let budget = (list_inner.width as usize).saturating_sub(2);
                let loc = format!("{}:{}", hit.path, hit.line);
                let loc_len = loc.chars().count();
                let mut spans = vec![Span::raw(" ")];
                if loc_len + 2 >= budget {
                    spans.push(Span::styled(
                        truncate(&loc, budget),
                        Style::default().fg(th.accent),
                    ));
                } else {
                    spans.push(Span::styled(loc, Style::default().fg(th.accent)));
                    spans.push(Span::raw("  "));
                    let shown = truncate(&hit.text, budget - loc_len - 2);
                    let shown_len = shown.chars().count();
                    let clipped = shown_len < hit.text.chars().count();
                    let positions: Vec<usize> = view
                        .parsed
                        .match_positions(&hit.text)
                        .into_iter()
                        .filter(|&p| !clipped || p + 1 < shown_len)
                        .collect();
                    spans.extend(fuzzy_highlight_spans(&shown, &positions, th));
                }
                render_row(f, row_area, spans, i == view.selected, true, th);
            }

            let mut preview_inner = Rect::default();
            if let Some(outer) = preview_outer {
                let block = Block::default()
                    .borders(Borders::LEFT)
                    .border_style(Style::default().fg(th.edge));
                preview_inner = block.inner(outer);
                f.render_widget(block, outer);
                let top = view.preview_top(preview_inner.height);
                let first = view.preview_first as usize;
                let hit_line = view.selected_hit().map(|h| h.line as usize);
                let num_w = (first + view.preview_lines.len()).to_string().len().max(2);
                let lit = Style::default().fg(th.accent).add_modifier(Modifier::BOLD);
                let lines: Vec<Line> = view
                    .preview_lines
                    .iter()
                    .enumerate()
                    .skip(top as usize)
                    .take(preview_inner.height as usize)
                    .map(|(i, runs)| {
                        let mut spans = Vec::with_capacity(runs.len() + 1);
                        if view.preview_is_file {
                            spans.push(Span::styled(
                                format!("{:>num_w$} ", first + i),
                                Style::default().fg(th.edge),
                            ));
                        }
                        let text: String = runs.iter().map(|(_, t)| t.as_str()).collect();
                        let positions = view.parsed.match_positions(&text);
                        let chars = runs
                            .iter()
                            .flat_map(|(kind, run)| run.chars().map(move |c| (*kind, c)));
                        let mut cur = (Style::default(), String::new());
                        for (at, (kind, c)) in chars.enumerate() {
                            let style = if positions.binary_search(&at).is_ok() {
                                lit
                            } else {
                                token_style(kind, th)
                            };
                            if style != cur.0 && !cur.1.is_empty() {
                                let (style, text) = std::mem::take(&mut cur);
                                spans.push(Span::styled(text, style));
                            }
                            cur.0 = style;
                            cur.1.push(c);
                        }
                        if !cur.1.is_empty() {
                            spans.push(Span::styled(cur.1, cur.0));
                        }
                        let line = Line::from(spans);
                        if view.preview_is_file && hit_line == Some(first + i) {
                            line.style(Style::default().bg(th.sel_bg_dim))
                        } else {
                            line
                        }
                    })
                    .collect();
                f.render_widget(Paragraph::new(lines), preview_inner);
            }

            // Write-back (draw works on a clone): rects for mouse
            // hit-testing.
            if let Some(Overlay::Grep(v)) = &mut app.overlay {
                v.area = area;
                v.list_area = list_inner;
                v.preview_area = preview_inner;
                v.view_height = preview_inner.height;
            }
        }
        Overlay::Hosts(view) => {
            let total = view.hosts.len();
            let selected = view.selected.min(total.saturating_sub(1));
            let adding = view.input.is_some();
            let list_rows = (total + adding as usize).max(1);
            let height = (list_rows as u16)
                .saturating_add(2)
                .clamp(5, f.area().height.max(5));
            let area = centered_rect(f.area(), 64, height);
            f.render_widget(Clear, area);
            let hint = if adding {
                " type user@host [dir]  Enter: connect  Esc: cancel "
            } else {
                " Enter: connect  a: new host  d: remove  Esc: close "
            };
            let block = Block::default()
                .borders(Borders::ALL)
                .border_type(BorderType::Rounded)
                .border_style(Style::default().fg(th.accent))
                .title(Span::styled(
                    " SSH Hosts ",
                    Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                ))
                .title_bottom(Line::from(Span::styled(hint, Style::default().fg(th.dim))));
            let inner = block.inner(area);
            f.render_widget(block, area);

            if total == 0 && !adding {
                if let Some(row_area) = row_rect(inner, 0) {
                    f.render_widget(
                        Paragraph::new(Span::styled(
                            "no hosts yet — a connects to a new one",
                            Style::default().fg(th.dim),
                        )),
                        row_area,
                    );
                }
            }
            // Follow-window keeps the cursor visible; while adding, pin the
            // window to the tail so the input row is always on screen.
            let start = if adding {
                list_rows.saturating_sub(inner.height as usize)
            } else {
                follow_window(view.selected, inner.height as usize)
            };
            let now = crate::hosts::now_ms();
            for (i, entry) in view.hosts.iter().enumerate().skip(start) {
                let Some(row_area) = row_rect(inner, i - start) else {
                    break;
                };
                let budget = (inner.width as usize).saturating_sub(2);
                // "host  dir" left, a dim "2h ago" pinned right.
                let ago = if entry.last_used_ms > 0 {
                    crate::hosts::ago_label(now - entry.last_used_ms)
                } else {
                    String::new()
                };
                let ago_w = ago.chars().count();
                let text_budget = budget.saturating_sub(if ago_w > 0 { ago_w + 2 } else { 0 });
                let host_txt = truncate(&entry.host, text_budget);
                let mut used = host_txt.chars().count();
                let mut spans = vec![Span::raw(host_txt)];
                if let Some(p) = &entry.path {
                    if used + 2 < text_budget {
                        let dir = truncate(&format!("  {p}"), text_budget - used);
                        used += dir.chars().count();
                        spans.push(Span::styled(dir, Style::default().fg(th.dim)));
                    }
                }
                if ago_w > 0 && used + ago_w < budget {
                    spans.push(Span::raw(" ".repeat(budget - used - ago_w)));
                    spans.push(Span::styled(ago, Style::default().fg(th.dim)));
                }
                render_row(f, row_area, spans, i == selected && !adding, true, th);
            }
            if let Some(input) = &view.input {
                if let Some(row_area) = row_rect(inner, total.saturating_sub(start)) {
                    let budget = (inner.width as usize).saturating_sub(2);
                    let mut spans = vec![Span::styled("+ ", Style::default().fg(th.accent))];
                    spans.extend(input_spans(input, budget, th.accent, th));
                    f.render_widget(Paragraph::new(Line::from(spans)), row_area);
                }
            }

            // Write-back (draw works on a clone): rects for mouse
            // hit-testing, plus the clamped cursor.
            if let Some(Overlay::Hosts(v)) = &mut app.overlay {
                v.area = area;
                v.list_area = inner;
                v.selected = selected;
            }
        }
        Overlay::FileView(view) => {
            use crate::file_view::FileViewMode;
            let area = centered_rect_pct(f.area(), 92, 90);
            f.render_widget(Clear, area);
            let title = format!("File — {}", view.branch);
            let mut block = panel_block(&title, true, th);
            let inner = block.inner(area);
            // Row 0: the path box. Row 1: blank rule. Rows 2..: content.
            let content_inner = Rect {
                y: inner.y + 2,
                height: inner.height.saturating_sub(2),
                ..inner
            };
            let total = view.line_count();
            let max_scroll = (total as u16).saturating_sub(content_inner.height.max(1));
            let scroll = view.scroll.min(max_scroll);
            if max_scroll > 0 {
                block = block.title_bottom(
                    Line::from(Span::styled(
                        format!(" {}/{} ", scroll + 1, total),
                        Style::default().fg(th.dim),
                    ))
                    .right_aligned(),
                );
            }
            f.render_widget(block, area);
            if let Some(path_area) = row_rect(inner, 0) {
                let line = search_line(
                    &view.path,
                    "fuzzy path… (or paste one: relative, absolute, ~/)",
                    path_area,
                    th,
                );
                f.render_widget(Paragraph::new(line), path_area);
            }
            if let Some(rule) = row_rect(inner, 1) {
                f.render_widget(
                    Paragraph::new(Span::styled(
                        "─".repeat(rule.width as usize),
                        Style::default().fg(th.edge),
                    )),
                    rule,
                );
            }
            match view.mode {
                FileViewMode::Candidates => {
                    for (row, (i, (file, positions))) in view
                        .candidates
                        .iter()
                        .enumerate()
                        .skip(scroll as usize)
                        .enumerate()
                    {
                        let Some(row_area) = row_rect(content_inner, row) else {
                            break;
                        };
                        let name = view.files.get(*file).map(String::as_str).unwrap_or("");
                        let shown = truncate(name, (row_area.width as usize).saturating_sub(2));
                        // Truncation puts `…` last; a match landing there
                        // must not light the ellipsis.
                        let shown_len = shown.chars().count();
                        let positions = if shown_len < name.chars().count() {
                            let keep = positions.iter().take_while(|&&p| p + 1 < shown_len).count();
                            &positions[..keep]
                        } else {
                            &positions[..]
                        };
                        let mut spans = vec![Span::raw(" ")];
                        spans.extend(fuzzy_highlight_spans(&shown, positions, th));
                        render_row(f, row_area, spans, i == view.selected, true, th);
                    }
                }
                FileViewMode::File | FileViewMode::Missing => {
                    let num_w = view.lines.len().to_string().len().max(2);
                    let gutter = view.mode == FileViewMode::File
                        && (content_inner.width as usize) > num_w + 1 + MIN_PREVIEW_TEXT_W;
                    let lines: Vec<Line> = view
                        .lines
                        .iter()
                        .enumerate()
                        .skip(scroll as usize)
                        .take(content_inner.height as usize)
                        .map(|(i, runs)| {
                            let mut spans = Vec::with_capacity(runs.len() + 1);
                            if gutter {
                                spans.push(Span::styled(
                                    format!("{:>num_w$} ", i + 1),
                                    Style::default().fg(th.edge),
                                ));
                            }
                            spans.extend(runs.iter().map(|(kind, text)| {
                                Span::styled(text.clone(), token_style(*kind, th))
                            }));
                            Line::from(spans)
                        })
                        .collect();
                    f.render_widget(Paragraph::new(lines), content_inner);
                }
            }
            if let Some(Overlay::FileView(v)) = &mut app.overlay {
                v.view_height = content_inner.height;
                v.scroll = scroll;
                v.area = area;
                v.content_area = content_inner;
            }
        }
        Overlay::Tree(view) => {
            let area = centered_rect_pct(f.area(), 92, 90);
            f.render_widget(Clear, area);
            // Cap first, floor second: on a tiny screen the tree keeps its
            // minimum and Min(20) squeezes the preview pane instead.
            let files_w = view
                .files_width
                .min(area.width.saturating_sub(crate::app::MIN_DIFF_PANE_W))
                .max(crate::app::MIN_DIFF_FILES_W);
            let [tree_a, preview_a] =
                Layout::horizontal([Constraint::Length(files_w), Constraint::Min(20)]).areas(area);

            // Left: the file tree; a stateless follow-window keeps the
            // selected row visible.
            let tree_title = if view.filter.is_empty() {
                format!("Tree — {} ({})", view.branch, view.file_count)
            } else {
                format!(
                    "Tree — {} ({}/{})",
                    view.branch, view.match_count, view.file_count
                )
            };
            let block = panel_block(&tree_title, true, th);
            let tree_inner = block.inner(tree_a);
            f.render_widget(block, tree_a);

            // First row: the always-on fuzzy filter input.
            if let Some(filter_area) = row_rect(tree_inner, 0) {
                let line = search_line(&view.filter, "type to filter…", filter_area, th);
                f.render_widget(Paragraph::new(line), filter_area);
            }
            let list_inner = Rect {
                y: tree_inner.y + 1,
                height: tree_inner.height.saturating_sub(1),
                ..tree_inner
            };

            if view.rows.is_empty() {
                if let Some(row_area) = row_rect(list_inner, 0) {
                    f.render_widget(
                        Paragraph::new(Span::styled("no matches", Style::default().fg(th.dim))),
                        row_area,
                    );
                }
            }
            let start = follow_window(view.selected, list_inner.height as usize);
            for (row, (i, r)) in view.rows.iter().enumerate().skip(start).enumerate() {
                let Some(row_area) = row_rect(list_inner, row) else {
                    break;
                };
                let node = &view.nodes[r.node];
                let indent = "  ".repeat(node.depth);
                // Directories fold; a live filter forces them all open.
                let marker = if !node.is_dir {
                    "  "
                } else if !view.filter.is_empty() || view.expanded[r.node] {
                    "▾ "
                } else {
                    "▸ "
                };
                let budget = (list_inner.width as usize).saturating_sub(indent.chars().count() + 3);
                let shown = truncate(&node.name, budget);
                // Truncation puts `…` at the last char of `shown`; a match
                // landing on that index must not light the ellipsis.
                let shown_len = shown.chars().count();
                let positions = if shown_len < node.name.chars().count() {
                    let keep = r
                        .positions
                        .iter()
                        .take_while(|&&p| p + 1 < shown_len)
                        .count();
                    &r.positions[..keep]
                } else {
                    &r.positions[..]
                };
                let mut spans = vec![
                    Span::raw(format!(" {indent}")),
                    Span::styled(marker, Style::default().fg(th.accent)),
                ];
                if node.is_dir {
                    spans.push(Span::styled(shown, Style::default().fg(th.accent)));
                } else {
                    spans.extend(fuzzy_highlight_spans(&shown, positions, th));
                }
                render_row(f, row_area, spans, i == view.selected, true, th);
            }

            // Right: the selected node's preview, syntax-highlighted and
            // scrolled — or the embedded editor, which draw_vim paints into
            // this pane after us.
            let editing = app.vim.as_ref().is_some_and(|v| v.embedded);
            let sel_path = view.selected_node().map(|n| n.path.as_str()).unwrap_or("");
            let title = if editing {
                format!(
                    "{} — editing",
                    truncate(sel_path, (preview_a.width as usize).saturating_sub(14))
                )
            } else {
                truncate(sel_path, (preview_a.width as usize).saturating_sub(4))
            };
            let mut block = panel_block(&title, true, th);
            let preview_inner = block.inner(preview_a);
            let max_scroll =
                (view.preview_line_count as u16).saturating_sub(preview_inner.height.max(1));
            let scroll = view.scroll.min(max_scroll);
            if !editing && max_scroll > 0 {
                block = block.title_bottom(
                    Line::from(Span::styled(
                        format!(" {}/{} ", scroll + 1, view.preview_line_count),
                        Style::default().fg(th.dim),
                    ))
                    .right_aligned(),
                );
            }
            f.render_widget(block, preview_a);
            if !editing {
                // Line-number gutter, for real file contents only —
                // directory listings and placeholders have no lines to
                // number. Dropped entirely when the pane is too narrow to
                // leave room for the code itself.
                let num_w = view.preview_line_count.to_string().len().max(2);
                let gutter = view.preview_is_file
                    && (preview_inner.width as usize) > num_w + 1 + MIN_PREVIEW_TEXT_W;
                let lines: Vec<Line> = view
                    .preview_lines
                    .iter()
                    .enumerate()
                    .skip(scroll as usize)
                    .take(preview_inner.height as usize)
                    .map(|(i, runs)| {
                        let mut spans = Vec::with_capacity(runs.len() + 1);
                        if gutter {
                            spans.push(Span::styled(
                                format!("{:>num_w$} ", i + 1),
                                Style::default().fg(th.edge),
                            ));
                        }
                        spans.extend(runs.iter().map(|(kind, text)| {
                            Span::styled(text.clone(), token_style(*kind, th))
                        }));
                        Line::from(spans)
                    })
                    .collect();
                f.render_widget(Paragraph::new(lines), preview_inner);
            }

            // Write-back (draw works on a clone): page size for key paging,
            // scroll re-clamped so resizes never strand the view, preview
            // rect for the embedded editor.
            if let Some(Overlay::Tree(v)) = &mut app.overlay {
                v.view_height = preview_inner.height;
                v.scroll = scroll;
                v.list_area = list_inner;
                v.preview_area = preview_inner;
                v.area = area;
                v.files_width = files_w;
            }
        }
    }
}

/// An action's primary chord, for a footer hint. Unbound reads as `—`,
/// which is the truth: that verb has no key right now.
fn key_hint(app: &App, action: crate::keymap::Action) -> String {
    app.keymap
        .first(action)
        .map(|c| c.display())
        .unwrap_or_else(|| "—".into())
}

/// The keys line at the bottom of the settings overlay. It changes with
/// what the cursor is on, because the three places it can be — the tab
/// strip, a value row, a hotkey row — take genuinely different keys, and a
/// single union of all of them would read as noise.
fn settings_keys_hint(view: &crate::app::SettingsView) -> &'static str {
    if view.capturing() {
        return "press the key you want   Esc: cancel";
    }
    if view.capture.is_some() {
        return "Enter: reassign it here   Esc: leave it where it is";
    }
    if view.on_tabs {
        return "←/→: tab   ↓: into the list   1-9: jump   Esc: close";
    }
    if view.is_hotkeys() {
        return "Enter: rebind  a: add a key  ⌫: default  x: unbind  Tab: next tab  ↑ at top: tabs";
    }
    "↑/↓: move  Enter/Space: toggle  ←/→: cycle  Tab: next tab  ↑ at top: tabs"
}

pub(crate) fn command_palette_area(frame: Rect) -> Rect {
    centered_rect(frame, 64, 18)
}

fn review_status_line(view: &crate::app::DiffView, width: u16, th: Theme) -> Option<Line<'static>> {
    let entries = &view.queue_snapshot.entries;
    let on_show = view.worktree.as_ref();
    if entries.iter().all(|entry| Some(&entry.worktree) == on_show) {
        return None;
    }
    let position = view.queue_snapshot.position(on_show);
    let place = position.map_or("–".to_string(), |index| (index + 1).to_string());
    let dim = Style::default().fg(th.dim);
    let keys = "^n next  ^p prev  ^l list ";
    let mut spans = vec![
        Span::styled(format!(" review {place}/{}   ‹ ", entries.len()), dim),
        Span::styled(
            view.branch.clone(),
            Style::default().add_modifier(Modifier::BOLD),
        ),
        Span::styled(" ›", dim),
    ];
    match position.map(|index| &entries[index].changes) {
        Some(Ok(changes)) => spans.extend([
            Span::styled(format!("   {}   ", changes.comparison()), dim),
            Span::raw(changes.files_label()),
            Span::styled(format!("  +{}", changes.added), Style::default().fg(th.ok)),
            Span::styled(
                format!(" −{}", changes.removed),
                Style::default().fg(th.err),
            ),
        ]),
        Some(Err(error)) => spans.push(Span::styled(
            format!("   {error}"),
            Style::default().fg(th.err),
        )),
        None => {}
    }
    let used: usize = spans.iter().map(|s| s.content.chars().count()).sum();
    let gap = (width as usize)
        .saturating_sub(used + keys.chars().count())
        .max(4);
    spans.push(Span::styled(format!("{:gap$}{keys}", ""), dim));
    Some(Line::from(spans))
}

fn centered_rect(frame: Rect, width: u16, height: u16) -> Rect {
    let width = width.min(frame.width);
    let height = height.min(frame.height);
    Rect {
        x: frame.x + (frame.width - width) / 2,
        y: frame.y + (frame.height - height) / 2,
        width,
        height,
    }
}

/// A centered rect sized as a percentage of the frame.
fn centered_rect_pct(frame: Rect, pct_w: u16, pct_h: u16) -> Rect {
    centered_rect(frame, frame.width * pct_w / 100, frame.height * pct_h / 100)
}

/// A sidebar column's rect minus its right rule column.
fn shrink_r(area: Rect) -> Rect {
    Rect {
        width: area.width.saturating_sub(1),
        ..area
    }
}

/// Subtle focus cue: fill the whole focused panel with the theme's
/// `focus_tint` — the accent at ~10% opacity, so the panel reads as a
/// faintly lit surface. Painted after content, and only onto cells whose
/// background is still untouched, so selection fills and PTY-drawn
/// colors sit on top of the tint instead of under it.
/// Drag affordance for the panel splitters: a short thick grip centered on
/// each column rule, one step brighter than the rule so the boundary reads
/// as grabbable without turning the chrome back up. Accent while that
/// splitter is hovered (terminals that report motion) or mid-drag.
fn draw_splitter_grips(buf: &mut ratatui::buffer::Buffer, app: &App, body: Rect) {
    if body.height < 7 {
        return; // no room for a grip plus breathing space
    }
    let th = app.theme;
    let mid = body.y + body.height / 2;
    for i in 0..2 {
        // The rule column: the left panel's `Borders::RIGHT` cell, one
        // short of the boundary where the next panel starts.
        let x = app.splitter_x(i).saturating_sub(1);
        let active = app.splitter_drag.map(|d| d.idx) == Some(i) || app.hover_splitter == Some(i);
        let fg = if active { th.accent } else { th.muted };
        for y in mid - 1..=mid + 1 {
            if let Some(cell) = buf.cell_mut((x, y)) {
                cell.set_symbol("┃");
                cell.set_style(Style::default().fg(fg));
            }
        }
    }
}

/// What fills the unpainted cells of the terminal panel, in a whole frame and
/// when its pane is repainted alone. The focus tint wins over the surface.
fn pane_fill(app: &App) -> Option<Color> {
    let focused = match app.focus {
        Focus::Terminal => true,
        // The session tabs live in the terminal header.
        Focus::Sessions => !app.collapsed,
        Focus::Projects | Focus::Worktrees => false,
    };
    if app.focus_tint && focused {
        return Some(app.theme.focus_tint);
    }
    app.theme.surfaces.map(|[.., pane]| pane)
}

fn draw_focus_tint(buf: &mut ratatui::buffer::Buffer, area: Rect, th: Theme) {
    fill_unpainted(buf, area, th.focus_tint);
}

/// Give every cell of `area` still on the terminal's default background
/// the color `bg`; cells something already painted keep their fill.
fn fill_unpainted(buf: &mut ratatui::buffer::Buffer, area: Rect, bg: Color) {
    for y in area.y..area.y + area.height {
        for x in area.x..area.x + area.width {
            if let Some(cell) = buf.cell_mut((x, y)) {
                if cell.bg == Color::Reset {
                    cell.bg = bg;
                }
            }
        }
    }
}

/// What `Paragraph::new(line).style(style)` draws in a left-aligned row,
/// without its list of every grapheme first.
fn draw_line<'a>(f: &mut Frame, area: Rect, line: impl Into<Line<'a>>, style: Style) {
    let buf = f.buffer_mut();
    let area = area.intersection(buf.area);
    if area.is_empty() {
        return;
    }
    buf.set_style(area, style);
    let line = line.into();
    let mut x = area.left();
    for grapheme in line.styled_graphemes(style) {
        let width = grapheme.symbol.cell_width();
        if width == 0 || width > area.width {
            continue;
        }
        if width > area.right() - x {
            break;
        }
        buf[(x, area.y)]
            .set_symbol(grapheme.symbol)
            .set_style(grapheme.style);
        x += width;
    }
}

/// A one-row selection with `ROUND_CAPS` at both ends: the caps take the
/// fill as foreground over the column's background, the cells between
/// carry `style` (whose background is the fill).
fn render_rounded_row(f: &mut Frame, area: Rect, spans: Vec<Span>, style: Style, fill: Color) {
    if area.width < 2 {
        return;
    }
    let cap = |sym: &'static str| Paragraph::new(Span::styled(sym, Style::default().fg(fill)));
    f.render_widget(cap(ROUND_CAPS.0), Rect { width: 1, ..area });
    f.render_widget(
        cap(ROUND_CAPS.1),
        Rect {
            x: area.x + area.width - 1,
            width: 1,
            ..area
        },
    );
    draw_line(
        f,
        Rect {
            x: area.x + 1,
            width: area.width - 2,
            ..area
        },
        spans,
        style,
    );
}

/// The focused panel's header: an accent chip with rounded caps under
/// `Theme::rounded`, otherwise plain `style` text.
fn header_spans(title: String, focused: bool, style: Style, th: Theme) -> Vec<Span<'static>> {
    if !(focused && th.rounded) {
        return vec![Span::styled(title, style)];
    }
    let cap = |sym: &'static str| Span::styled(sym, Style::default().fg(th.accent));
    vec![
        cap(ROUND_CAPS.0),
        Span::styled(
            title,
            Style::default()
                .fg(th.on_accent)
                .bg(th.accent)
                .add_modifier(Modifier::BOLD),
        ),
        cap(ROUND_CAPS.1),
    ]
}

/// Bordered panel frame: rounded corners everywhere for a softer, modern
/// look. Focus has to be unmissable, so the focused panel gets an accent
/// border plus a solid accent-background title chip, versus a thin dim
/// border and plain muted title.
fn panel_block(title: &str, focused: bool, th: Theme) -> Block<'_> {
    if focused {
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(th.accent))
            .title(Span::styled(
                format!(" {title} "),
                Style::default()
                    .fg(th.on_accent)
                    .bg(th.accent)
                    .add_modifier(Modifier::BOLD),
            ))
    } else {
        Block::default()
            .borders(Borders::ALL)
            .border_type(BorderType::Rounded)
            .border_style(Style::default().fg(th.dim))
            .title(Span::styled(
                format!(" {title} "),
                Style::default().fg(th.muted),
            ))
    }
}

/// Host identity on rows, tabs and breadcrumbs: explicit `@local` is blue,
/// remote hosts use the theme's pink. No badge when host identity is omitted.
fn remote_badge(host: Option<&str>, th: Theme) -> Option<Span<'static>> {
    host.map(|h| {
        Span::styled(
            format!(" @{h}"),
            Style::default()
                .fg(if h == "local" { th.info } else { th.remote })
                .add_modifier(Modifier::BOLD),
        )
    })
}

/// Sweep shades for a status that animates: running rows shimmer yellow,
/// needs-feedback rows red; every other status holds still. `enabled` is
/// the animations setting — off, nothing animates.
fn sweep_ramp(status: Option<AgentStatus>, th: Theme, enabled: bool) -> Option<[Color; 3]> {
    if !enabled {
        return None;
    }
    match status {
        Some(AgentStatus::Running) => Some(th.warn_sweep),
        Some(AgentStatus::NeedsFeedback) => Some(th.err_sweep),
        _ => None,
    }
}

/// Per-cell spans for `text` with a highlight band sweeping left to right:
/// the whole text sits on the ramp's tail shade while the band head (bright,
/// bold) crosses it with the mid shade trailing one cell behind. The band
/// wraps on a period a few cells longer than the text so each pass reads as
/// a wipe with a beat between; `phase` advances one cell per frame.
fn sweep_spans(text: &str, base: Style, ramp: [Color; 3], phase: usize) -> Vec<Span<'static>> {
    let chars: Vec<char> = text.chars().collect();
    if chars.is_empty() {
        return Vec::new();
    }
    let len = chars.len();
    chars
        .into_iter()
        .enumerate()
        .map(|(i, c)| Span::styled(c.to_string(), sweep_style(base, ramp, phase, i, len)))
        .collect()
}

/// Off-text cells appended to the sweep period: the pause between passes.
const SWEEP_GAP: usize = 4;

/// The shade cell `index` of a `len`-cell sweeping run takes at `phase`.
/// Split out of [`sweep_spans`] so the `/` palette can sweep a row's leaf
/// segment on the same band while the rest of the row keeps its own styling.
fn sweep_style(base: Style, ramp: [Color; 3], phase: usize, index: usize, len: usize) -> Style {
    let head = phase % (len + SWEEP_GAP);
    match head.checked_sub(index) {
        Some(0) => base.fg(ramp[2]).add_modifier(Modifier::BOLD),
        Some(1) => base.fg(ramp[1]),
        _ => base.fg(ramp[0]),
    }
}

/// The name spans for a status-bearing row: one plain span normally,
/// per-cell [`sweep_spans`] while the row's status animates.
fn status_name_spans(
    name: String,
    base: Style,
    ramp: Option<[Color; 3]>,
    phase: usize,
) -> Vec<Span<'static>> {
    match ramp {
        Some(ramp) => sweep_spans(&name, base, ramp, phase),
        None => vec![Span::styled(name, base)],
    }
}

/// The status dot with the unseen-finished override: blue when the session
/// finished while the user was attached elsewhere and hasn't been visited
/// since (cleared per-worktree on attach).
fn unseen_dot(unseen: bool, status: Option<AgentStatus>, th: Theme) -> Span<'static> {
    if unseen {
        Span::styled("● ", Style::default().fg(th.info))
    } else {
        status_dot(status, th)
    }
}

/// A row name's style with the same unseen-finished override as the dot.
fn unseen_or(unseen: bool, th: Theme, fallback: Style) -> Style {
    if unseen {
        Style::default().fg(th.info)
    } else {
        fallback
    }
}

fn status_dot(status: Option<AgentStatus>, th: Theme) -> Span<'static> {
    match status {
        Some(AgentStatus::Fresh) => Span::styled("● ", Style::default().fg(th.dim)),
        Some(AgentStatus::Running) => Span::styled("● ", Style::default().fg(th.warn)),
        Some(AgentStatus::Finished) => Span::styled("● ", Style::default().fg(th.ok)),
        Some(AgentStatus::NeedsFeedback) => Span::styled("● ", Style::default().fg(th.err)),
        Some(AgentStatus::Terminated) => Span::styled("● ", Style::default().fg(th.special)),
        Some(AgentStatus::Disconnected) => Span::styled("○ ", Style::default().fg(th.dim)),
        None => Span::styled("○ ", Style::default().fg(th.dim)),
    }
}

/// The `❯` glyph for a terminal row/tab, colored by what runs inside:
/// the hook-driven status of a hand-run agent CLI first (same palette as
/// the agent dots — the tab lights up like an agent), then the OSC 9;4
/// busy bit, then plain alive/dead.
fn terminal_glyph(t: &nebula_core::TerminalTab, th: Theme) -> Span<'static> {
    let color = match t.status {
        Some(AgentStatus::Running) => th.warn,
        Some(AgentStatus::Finished) => th.ok,
        Some(AgentStatus::NeedsFeedback) => th.err,
        Some(AgentStatus::Terminated) => th.special,
        Some(AgentStatus::Fresh | AgentStatus::Disconnected) | None => {
            if t.busy {
                th.warn
            } else if t.alive {
                th.ok
            } else {
                th.dim
            }
        }
    };
    Span::styled("❯ ", Style::default().fg(color))
}

/// Base style for a whole list row. Selection reads as a subtly raised
/// full-width surface (never a reverse-video slab), brighter in the
/// focused panel than in unfocused ones.
fn row_bar(selected: bool, focused: bool, th: Theme) -> Style {
    if selected && focused {
        Style::default().bg(th.sel_bg).add_modifier(Modifier::BOLD)
    } else if selected {
        Style::default().bg(th.sel_bg_dim)
    } else {
        Style::default()
    }
}

/// Render one list row as a full-width bar: an accent `▌` marker pins the
/// selection in the focused panel; every other row gets a plain 1-cell
/// gutter so text stays aligned. Dim spans (idle dots, archived names)
/// would sink into the selection fill, so they get lifted to muted there.
fn render_row(
    f: &mut Frame,
    area: Rect,
    spans: Vec<Span>,
    selected: bool,
    focused: bool,
    th: Theme,
) {
    render_button(f, area, spans, selected, focused, th, 0);
}

/// Render one list entry as a button `area.height` rows tall: the
/// selection fill covers the whole rect, the `▌` marker runs down its
/// left edge, and the text sits on `text_row` (0-based, inside the rect).
/// Dim spans (idle dots, archived names) would sink into the selection
/// fill, so they get lifted to muted there.
fn render_button(
    f: &mut Frame,
    area: Rect,
    mut spans: Vec<Span>,
    selected: bool,
    focused: bool,
    th: Theme,
    text_row: u16,
) {
    if selected {
        for s in &mut spans {
            if s.style.fg == Some(th.dim) {
                s.style.fg = Some(th.muted);
            }
        }
    }
    if selected && th.rounded && area.height == 1 {
        let fill = if focused { th.sel_bg } else { th.sel_bg_dim };
        render_rounded_row(f, area, spans, row_bar(selected, focused, th), fill);
        return;
    }
    let marker = || {
        if selected && focused {
            Span::styled("▌", Style::default().fg(th.accent))
        } else if selected {
            Span::styled("▌", Style::default().fg(th.dim))
        } else {
            Span::raw(" ")
        }
    };
    let mut text_spans = Some(spans);
    let mut lines: Vec<Line> = Vec::with_capacity(area.height as usize);
    for r in 0..area.height {
        if r == text_row {
            if let Some(mut spans) = text_spans.take() {
                spans.insert(0, marker());
                lines.push(Line::from(spans));
                continue;
            }
        }
        lines.push(Line::from(marker()));
    }
    f.render_widget(
        Paragraph::new(lines).style(row_bar(selected, focused, th)),
        area,
    );
}

/// Borderless sidebar column: a single dim rule on the right edge, an
/// uppercase header row, one blank spacer, then the list area (returned).
/// The header carries the focus signal — accent when focused, muted
/// otherwise — so the chrome itself can stay quiet.
fn draw_column(
    f: &mut Frame,
    area: Rect,
    title: &str,
    count: Option<usize>,
    focused: bool,
    th: Theme,
) -> Rect {
    let mut block = Block::default()
        .borders(Borders::RIGHT)
        .border_style(Style::default().fg(th.edge));
    if th.surfaces.is_some() {
        block = block.border_set(ratatui::symbols::border::EMPTY);
    }
    let inner = block.inner(area);
    f.render_widget(block, area);
    let header_style = if focused {
        Style::default().fg(th.accent).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(th.muted).add_modifier(Modifier::BOLD)
    };
    // Row 0 is a blank spacer so the title never sits flush against the
    // very top of the screen; row 1 carries it. `ROW_GUTTER` is the same
    // 3-column indent a list row gets from its 1-column selection marker
    // plus a 2-column status glyph, so the title's text lines up with
    // row text below it.
    if let Some(r) = row_rect(inner, 1) {
        // A long title keeps its text over its gutter: the indent shrinks
        // until the title fits (WORKTREES & BRANCHES at the default
        // 22-col width), and the count only shows when it fits too.
        let mut gutter = ROW_GUTTER;
        while !gutter.is_empty() && gutter.len() + title.len() > r.width as usize {
            gutter = &gutter[..gutter.len() - 1];
        }
        let mut spans = if focused && th.rounded && !gutter.is_empty() {
            let lead = Span::raw(gutter[1..].to_string());
            let mut chip = header_spans(title.to_string(), true, header_style, th);
            chip.insert(0, lead);
            chip
        } else {
            vec![Span::styled(format!("{gutter}{title}"), header_style)]
        };
        if let Some(n) = count {
            let label = format!(" · {n}");
            if gutter.len() + title.len() + label.chars().count() <= r.width as usize {
                spans.push(Span::styled(label, Style::default().fg(th.dim)));
            }
        }
        draw_line(f, r, spans, Style::default());
    }
    // The thin rule under the header — the terminal pane's `terminal_rule`
    // on the same screen row, so the three sections share one continuous
    // frame line and the focused one lights up in accent.
    if let Some(r) = row_rect(inner, 3).filter(|_| th.surfaces.is_none()) {
        let rule_style = if focused {
            Style::default().fg(th.accent)
        } else {
            Style::default().fg(th.edge)
        };
        draw_line(
            f,
            r,
            Span::styled("─".repeat(r.width as usize), rule_style),
            Style::default(),
        );
    }
    // One extra column of right padding so row text never touches the
    // column rule.
    Rect {
        y: inner.y + 4,
        height: inner.height.saturating_sub(4),
        width: inner.width.saturating_sub(1),
        ..inner
    }
}

/// Left gutter every list row gets from its 1-column selection marker
/// (`▌`/space) plus a 2-column status glyph (`● `/`○ `/`❯ `): headers and
/// empty-panel hints use the same string so their text lines up with row
/// text below them.
const ROW_GUTTER: &str = "   ";

/// Visual hierarchy of the sidebar lists, stepping down the tree.
/// Projects, worktrees, and sessions are all ~2-row pills (projects keep
/// their bold names): a 3-row cell with half-block pads so the
/// name stays vertically centered, stacked on a 2-row stride so pads
/// overlap and items don't pick up an extra gap (the step down reads
/// through text weight instead — bold, plain, muted).
const PILL_H: u16 = 2;
const PILL_HALF: (char, char) = ('▄', '▀');
/// Quadrant caps for the selection rail on the pad rows — the left half
/// of each `PILL_HALF` glyph — so the rail runs the pill's full visual
/// height instead of stopping at the text row.
const PILL_RAIL_CAPS: (char, char) = ('▖', '▘');
/// Nerd Font half-circle caps for `Theme::rounded`: drawn in the fill
/// color on the column's own background, they round off a selection row.
const ROUND_CAPS: (&str, &str) = ("\u{e0b6}", "\u{e0b4}");

/// First list entry to render so the selected one stays fully visible:
/// skip leading entries while the heights from the first rendered entry
/// through the selected one overflow `avail` rows. Derived from the
/// selection alone (the ContextMenu idiom) — no stored scroll state, and
/// draw/hits/clicks stay in lockstep because only rendered rows push hit
/// rects.
fn scroll_skip(heights: &[usize], selected: usize, avail: usize) -> usize {
    let Some(last) = heights.len().checked_sub(1) else {
        return 0;
    };
    let selected = selected.min(last);
    let mut skip = 0;
    while skip < selected && heights[skip..=selected].iter().sum::<usize>() > avail {
        skip += 1;
    }
    skip
}

/// Render one list entry into a 3-row cell starting at `top`: half-block
/// pad, text, half-block pad. The name sits on the middle row so it
/// stays vertically centered in the ~2-row pill. The pads run the full
/// width so the fill has no dark notch beside the status dot, except in
/// the rail column, where a quadrant cap extends the accent `▌` across
/// the pads so the rail spans the pill's full visual height (matching
/// the 3-row project bar; the cap costs the fill quarter beside it — a
/// cell can't hold a rail quadrant, a fill quarter, and bare background
/// at once — but the bright rail owns that corner anyway). Dim spans get
/// lifted to muted on the fill, same as `render_button`.
fn render_pill(
    f: &mut Frame,
    inner: Rect,
    top: isize,
    mut spans: Vec<Span>,
    selected: bool,
    focused: bool,
    th: Theme,
) {
    let Some(text_area) = row_rect_at(inner, top + 1) else {
        return;
    };
    if selected {
        for s in &mut spans {
            if s.style.fg == Some(th.dim) {
                s.style.fg = Some(th.muted);
            }
        }
        let fill = if focused { th.sel_bg } else { th.sel_bg_dim };
        if th.rounded {
            render_rounded_row(f, text_area, spans, row_bar(selected, focused, th), fill);
            return;
        }
        let rail = if focused { th.accent } else { th.dim };
        let mut pad = |glyph: char, cap: char, row: isize| {
            if let Some(r) = row_rect_at(inner, row) {
                draw_line(
                    f,
                    r,
                    Span::styled(
                        glyph.to_string().repeat(inner.width as usize),
                        Style::default().fg(fill),
                    ),
                    Style::default(),
                );
                draw_line(
                    f,
                    Rect { width: 1, ..r },
                    Span::styled(cap.to_string(), Style::default().fg(rail)),
                    Style::default(),
                );
            }
        };
        pad(PILL_HALF.0, PILL_RAIL_CAPS.0, top);
        pad(PILL_HALF.1, PILL_RAIL_CAPS.1, top + 2);
    }
    let marker = if selected && focused {
        Span::styled("▌", Style::default().fg(th.accent))
    } else if selected {
        Span::styled("▌", Style::default().fg(th.dim))
    } else {
        Span::raw(" ")
    };
    spans.insert(0, marker);
    draw_line(f, text_area, spans, row_bar(selected, focused, th));
}

/// `▾ n` at the right end of the PROJECTS header when the user has hidden
/// projects: a click opens the dropdown that lists them again. Nothing is
/// drawn while no project is hidden.
fn draw_hidden_projects_chip(f: &mut Frame, app: &mut App, inner: Rect) {
    let n = app.tree.hidden_listed_projects().len();
    if n == 0 || inner.y < 3 {
        return;
    }
    let label = format!("▾ {n}");
    let w = label.chars().count() as u16;
    if inner.width < w + 12 {
        return;
    }
    let r = Rect {
        x: inner.x + inner.width - w,
        y: inner.y - 3,
        width: w,
        height: 1,
    };
    draw_line(
        f,
        r,
        Span::styled(label, Style::default().fg(app.theme.dim)),
        Style::default(),
    );
    app.hits.push((r, HitTarget::HiddenProjects));
}

/// The local-model switch, on the PROJECTS header's blank row under the
/// title (no extra height), worded like a power button: `● Qwen3.8 ON`,
/// `○ Qwen3.8 OFF`, `◐ Qwen3.8 ON…` while loading, `◐ Qwen3.8 OFF…`
/// while stopping, `! Qwen3.8 ERR`; oMLX not running reads OFF (`◌`),
/// since ON starts it. The glyph sits in the rows' status column. A narrow
/// column drops the name, then the word. Nothing shows until oMLX answered
/// a first status read.
fn draw_local_model_chip(f: &mut Frame, app: &mut App, inner: Rect) {
    use crate::local_model::{Pick, Power};
    let th = app.theme;
    let Some(snap) = &app.local_model.snapshot else {
        return;
    };
    let (glyph, name, word, color) = match &snap.pick {
        Pick::None => return,
        Pick::Several(_) => ("○", "LLM".to_string(), "▾", th.dim),
        Pick::One(t) => {
            let (glyph, word, color) = match app.local_model.shown() {
                Some(Power::On) => ("●", "ON", th.ok),
                Some(Power::Loading) => ("◐", "ON…", th.warn),
                Some(Power::Unloading) => ("◐", "OFF…", th.warn),
                Some(Power::Failed(_)) => ("!", "ERR", th.err),
                Some(Power::Offline) => ("◌", "OFF", th.dim),
                _ => ("○", "OFF", th.dim),
            };
            (glyph, t.short().to_string(), word, color)
        }
    };
    if inner.y < 2 || inner.width < 2 {
        return;
    }
    let glyph_span = Span::styled(glyph, Style::default().fg(color));
    let word_span = Span::styled(format!(" {word}"), Style::default().fg(color));
    let tiers = [
        vec![
            glyph_span.clone(),
            Span::styled(format!(" {name}"), Style::default().fg(th.muted)),
            word_span.clone(),
        ],
        vec![glyph_span.clone(), word_span],
        vec![glyph_span],
    ];
    let width = |spans: &[Span]| {
        spans
            .iter()
            .map(|s| s.content.chars().count() as u16)
            .sum::<u16>()
    };
    let room = inner.width - 1;
    let Some(spans) = tiers.into_iter().find(|spans| width(spans) <= room) else {
        return;
    };
    let r = Rect {
        x: inner.x + 1,
        y: inner.y - 2,
        width: width(&spans),
        height: 1,
    };
    draw_line(f, r, spans, Style::default());
    app.hits.push((r, HitTarget::LocalModel));
}

fn draw_projects(f: &mut Frame, app: &mut App, area: Rect) {
    let th = app.theme;
    let focused = app.focus == Focus::Projects;
    let count = Some(app.tree.visible_project_count()).filter(|n| *n > 0);
    let inner = draw_column(f, area, "PROJECTS", count, focused, th);
    draw_hidden_projects_chip(f, app, inner);
    draw_local_model_chip(f, app, inner);

    if !app.tree.has_visible_projects() {
        f.render_widget(
            Paragraph::new(vec![
                Line::from(Span::styled(
                    format!("{ROW_GUTTER}no projects yet"),
                    Style::default().fg(th.dim),
                )),
                Line::from(vec![
                    Span::styled(format!("{ROW_GUTTER}n"), Style::default().fg(th.accent)),
                    Span::styled(" adds one", Style::default().fg(th.dim)),
                ]),
            ]),
            inner,
        );
        app.hits.push((inner, HitTarget::PanelBg(Focus::Projects)));
        return;
    }

    // Projects and their dividers are one selectable row list; the payload
    // pre-collects per-row display data to end the tree borrow.
    type Row = (
        ProjectRow,
        String,
        Option<AgentStatus>,
        crate::app::Activity,
    );
    let rows: Vec<Row> = app
        .project_rows()
        .into_iter()
        .map(|row| match row {
            ProjectRow::Project(i) => {
                let p = &app.tree.projects[i];
                (
                    row,
                    p.name.clone(),
                    app.project_rollup(&p.id),
                    app.project_activity(&p.id),
                )
            }
            ProjectRow::Divider { project, before } => {
                let p = &app.tree.projects[project];
                let label = if before {
                    p.divider_before_label.clone()
                } else {
                    p.divider_label.clone()
                }
                .unwrap_or_default();
                (row, label, None, Default::default())
            }
        })
        .collect();
    // The column splits at its vertical middle, like the WORKTREES /
    // WORKTREES column: projects on top, the all-projects SESSIONS
    // section below.
    let mid = (inner.height as usize / 2).max(PILL_H as usize + 1);
    // More projects than the half fits: scroll so the selected row stays
    // visible instead of clipping the tail.
    let heights: Vec<usize> = rows
        .iter()
        .map(|(row, ..)| match row {
            ProjectRow::Project(_) => PILL_H as usize,
            ProjectRow::Divider { .. } => 1,
        })
        .collect();
    let skip = scroll_skip(&heights, app.sel_project, mid);
    let mut screen_row = 0usize;
    for (row_idx, (row, text, roll, activity)) in rows.iter().enumerate().skip(skip) {
        match row {
            ProjectRow::Project(i) => {
                // Compact 2-row pill stride, same as the worktree rows —
                // the old 3-row buttons read as one blank row per project.
                if screen_row + PILL_H as usize > mid
                    || row_rect(inner, screen_row + PILL_H as usize - 1).is_none()
                {
                    break;
                }
                // Host presence is independent of activity: an absorbed remote
                // twin still earns a pink dot even with no sessions/worktrees.
                let family = app.tree.project_family(&app.tree.projects[*i].id);
                let mut hosts = Vec::new();
                for (remote, color) in [(false, th.info), (true, th.remote)] {
                    if app
                        .tree
                        .projects
                        .iter()
                        .any(|p| family.contains(&p.id) && p.host.is_some() == remote)
                    {
                        hosts.push(Span::styled(" ●", Style::default().fg(color)));
                    }
                }
                // Live sessions mid-turn, e.g. ` 2▶ 1?`: running, then waiting on you.
                let mut active = Vec::new();
                for (count, glyph, color) in [
                    (activity.running, '▶', th.warn),
                    (activity.waiting, '?', th.err),
                ] {
                    if count > 0 {
                        active.push(Span::styled(
                            format!(" {count}{glyph}"),
                            Style::default().fg(color),
                        ));
                    }
                }
                let badge_len = hosts.len() * 2
                    + active
                        .iter()
                        .map(|s| s.content.chars().count())
                        .sum::<usize>();
                // Bold name: the top of the tree reads "biggest".
                let mut spans = vec![status_dot(*roll, th)];
                spans.extend(status_name_spans(
                    truncate(text, (inner.width as usize).saturating_sub(3 + badge_len)),
                    Style::default().add_modifier(Modifier::BOLD),
                    sweep_ramp(*roll, th, app.animations),
                    app.sweep_phase(),
                ));
                spans.extend(active);
                spans.extend(hosts);
                render_pill(
                    f,
                    inner,
                    screen_row as isize,
                    spans,
                    row_idx == app.sel_project,
                    focused,
                    th,
                );
                if let Some(hit) = rows_rect(inner, screen_row, PILL_H) {
                    app.hits.push((hit, HitTarget::Project(row_idx)));
                }
                screen_row += PILL_H as usize;
            }
            ProjectRow::Divider { .. } => {
                if screen_row >= mid {
                    break;
                }
                let Some(row_area) = row_rect(inner, screen_row) else {
                    break;
                };
                let spans = divider_spans(text, inner.width, th);
                render_row(f, row_area, spans, row_idx == app.sel_project, focused, th);
                app.hits.push((row_area, HitTarget::Project(row_idx)));
                screen_row += 1;
            }
        }
    }

    // A selected separator quiets the section, like the other panels'
    // content (the terminal pane carries the hint).
    if !app.divider_focused() {
        draw_global_sessions(f, app, inner, mid);
    }
    app.hits.push((inner, HitTarget::PanelBg(Focus::Projects)));
}

/// The bottom half of the Projects column: every live session across every
/// project, statuses live, with `project · how long ago` under each row.
/// The rows are click-to-jump (the palette's session jump); the section
/// holds no keyboard focus of its own.
fn draw_global_sessions(f: &mut Frame, app: &mut App, inner: Rect, mid: usize) {
    let th = app.theme;
    let dim = Style::default().fg(th.dim);
    let sessions = app.global_sessions();
    let mut screen_row = mid;
    // Same boundary treatment as the sidebar columns: the
    // rule owns the `mid` row, the header sits one below, and the rows
    // after inherit the shift through `screen_row`.
    render_section_rule(f, inner, screen_row, th);
    screen_row += 1;
    if let Some(r) = row_rect(inner, screen_row) {
        let mut spans = vec![Span::styled(
            format!("{ROW_GUTTER}SESSIONS"),
            Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
        )];
        if !sessions.is_empty() {
            spans.push(Span::styled(format!(" · {}", sessions.len()), dim));
        }
        draw_line(f, r, spans, Style::default());
    }
    screen_row += 2;
    if sessions.is_empty() {
        if let Some(r) = row_rect(inner, screen_row) {
            draw_line(
                f,
                r,
                Span::styled(format!("{ROW_GUTTER}no sessions yet"), dim),
                Style::default(),
            );
        }
        return;
    }
    // Wheel-scrolled (the section has no cursor): clamp the stored offset
    // so a shrunk list or window never strands the view, and write the
    // clamped value back.
    let entry_h = PILL_H as usize + 1;
    let avail = (inner.height as usize).saturating_sub(screen_row);
    let fit = (avail / entry_h).max(1);
    let scroll = app
        .global_sessions_scroll
        .min(sessions.len().saturating_sub(fit));
    let total = sessions.len();
    // One past what fits: it turns into the "… more" line.
    let shown: Vec<nebula_core::Agent> = sessions[scroll..]
        .iter()
        .take(fit + 1)
        .map(|a| (*a).clone())
        .collect();
    app.global_sessions_scroll = scroll;
    if scroll > 0 {
        // The blank row between the header and the list carries the
        // "there's more above" hint while scrolled.
        if let Some(r) = row_rect(inner, screen_row - 1) {
            draw_line(
                f,
                r,
                Span::styled(format!("{ROW_GUTTER}… {scroll} above"), dim),
                Style::default(),
            );
        }
    }
    let now = crate::app::now_ms();
    let selected_id = app.selected_session().map(|a| a.id);
    for (i, a) in (scroll..).zip(&shown) {
        // Pill row + the project/ago sub-line under it.
        if row_rect(inner, screen_row + entry_h - 1).is_none() {
            // Say how many didn't fit instead of cutting silently.
            if let Some(r) = row_rect(inner, screen_row) {
                draw_line(
                    f,
                    r,
                    Span::styled(format!("{ROW_GUTTER}… {} more", total - i), dim),
                    Style::default(),
                );
            }
            break;
        }
        let roll = Some(a.status);
        let unseen = app.unseen_finished.contains(&a.id);
        let remote = remote_badge(app.worktree_host(&a.worktree_id), th);
        let remote_w = remote.as_ref().map_or(0, |s| s.content.chars().count());
        let mut spans = vec![unseen_dot(unseen, roll, th)];
        spans.extend(status_name_spans(
            truncate(&a.name, (inner.width as usize).saturating_sub(3 + remote_w)),
            unseen_or(unseen, th, Style::default().fg(th.muted)),
            sweep_ramp(roll, th, app.animations),
            app.sweep_phase(),
        ));
        spans.extend(remote);
        let selected = selected_id.as_ref() == Some(&a.id);
        render_pill(f, inner, screen_row as isize, spans, selected, false, th);
        // Sub-line: which project it belongs to, and how long since it
        // last did anything.
        let project = app
            .project_of_agent(a)
            .map(|p| p.name.clone())
            .unwrap_or_default();
        let silent = app
            .silent_minutes
            .get(&a.id)
            .filter(|_| a.status == AgentStatus::Running);
        let ago = if a.status_changed_at > 0 {
            crate::hosts::ago_label(now - a.status_changed_at)
        } else {
            String::new()
        };
        let sub = match (silent, project.is_empty(), ago.is_empty()) {
            // First, so a narrow column cuts the project instead.
            (Some(minutes), ..) => format!("silent {minutes}m · {project}"),
            (None, false, false) => format!("{project} · {ago}"),
            (None, false, true) => project,
            (None, true, false) => ago,
            (None, true, true) => String::new(),
        };
        if let Some(r) = row_rect(inner, screen_row + PILL_H as usize) {
            let style = if selected {
                Style::default().fg(th.muted).bg(th.sel_bg_dim)
            } else {
                dim
            };
            f.render_widget(
                Paragraph::new(format!(
                    "{ROW_GUTTER}{}",
                    truncate(
                        &sub,
                        (inner.width as usize).saturating_sub(ROW_GUTTER.len())
                    )
                ))
                .style(style),
                r,
            );
            if selected {
                draw_line(
                    f,
                    Rect { width: 1, ..r },
                    Span::styled("▌", dim),
                    Style::default(),
                );
            }
        }
        if let Some(hit) = rows_rect(inner, screen_row, entry_h as u16) {
            app.hits.push((hit, HitTarget::GlobalSession(i)));
        }
        screen_row += entry_h;
    }
    // The section's whole bottom half, after the rows so they win: the
    // wheel scrolls the list even between/past the rendered rows.
    let bottom = Rect {
        y: inner.y.saturating_add(mid as u16),
        height: (inner.height).saturating_sub(mid.min(u16::MAX as usize) as u16),
        ..inner
    };
    if bottom.height > 0 {
        app.hits.push((bottom, HitTarget::GlobalSessionsBg));
    }
}

/// Dim full-width rule on the boundary between two stacked sections of a
/// sidebar column, on its own row right above the lower section's header —
/// after the compact spacing pass the sections sat flush and the seam was
/// invisible. Callers advance their row cursor past it themselves so the
/// height accounting below stays theirs.
fn render_section_rule(f: &mut Frame, inner: Rect, screen_row: usize, th: Theme) {
    if let Some(r) = row_rect(inner, screen_row) {
        draw_line(
            f,
            r,
            Span::styled(
                "─".repeat(inner.width as usize),
                Style::default().fg(th.dim),
            ),
            Style::default(),
        );
    }
}

/// A divider line, with the group label woven in when present:
/// `─ label ────────`.
fn divider_spans(label: &str, width: u16, th: Theme) -> Vec<Span<'static>> {
    let w = width as usize;
    let dim = Style::default().fg(th.edge);
    if label.is_empty() {
        return vec![Span::styled("─".repeat(w), dim)];
    }
    let label = truncate(label, w.saturating_sub(4));
    let tail = w.saturating_sub(label.chars().count() + 3);
    vec![
        Span::styled("─ ".to_string(), dim),
        Span::styled(
            label,
            Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
        ),
        Span::styled(format!(" {}", "─".repeat(tail)), dim),
    ]
}

/// Whether a nest-guide line at `level` keeps running below row `i`: it
/// does while the next row at depth ≤ `level` is exactly at `level` (a
/// sibling still to come); any shallower row ends the line first. Derived
/// from the depth sequence `visible_worktrees_with_depth` already emits,
/// so guides can never disagree with the ordering.
fn nest_level_continues(depths: &[usize], i: usize, level: usize) -> bool {
    depths[i + 1..]
        .iter()
        .find(|&&d| d <= level)
        .is_some_and(|&d| d == level)
}

/// Row `i`'s tree guides: `│` continuations for ancestors that still have
/// siblings coming, then its own `├`/`└` connector, 2 cells per level.
fn nest_guides(depths: &[usize], i: usize, depth: usize) -> String {
    if depth == 0 {
        return String::new();
    }
    let mut guides = String::new();
    for l in 1..depth {
        guides.push_str(if nest_level_continues(depths, i, l) {
            "│ "
        } else {
            "  "
        });
    }
    guides.push_str(if nest_level_continues(depths, i, depth) {
        "├ "
    } else {
        "└ "
    });
    guides
}

/// Keep the controls outside the scrolling rows, including when both hosts
/// are hidden. Stack on narrow columns so neither checkbox becomes unreachable.
/// Dark green for the branch the primary checkout is on: the `⎇` control
/// and its row in the checkout picker.
const CURRENT_BRANCH: Color = Color::Rgb(0, 135, 0);

fn draw_host_filters(f: &mut Frame, app: &mut App, area: Rect) -> Rect {
    let controls = [
        ("Local", !app.hide_local, HitTarget::ToggleLocal),
        ("Remote", !app.hide_remote, HitTarget::ToggleRemote),
        ("All", !app.hide_empty, HitTarget::ToggleAll),
        ("Active", app.active_only, HitTarget::ToggleActive),
    ];
    // Move off the left splitter hit lane, using the column's reserved
    // right-padding cell instead (the border itself remains untouched).
    let controls_area = Rect {
        x: area.x + 1,
        ..area
    };
    let stacked = controls_area.width < 34;
    for (i, (label, checked, target)) in controls.into_iter().enumerate() {
        let x = controls_area.x + if stacked { 0 } else { [0, 9, 19, 26][i] };
        let y = area.y + if stacked { i as u16 } else { 0 };
        if y >= controls_area.bottom() || x >= controls_area.right() {
            continue;
        }
        let text = format!("{} {label}", if checked { "☑" } else { "☐" });
        let rect = Rect::new(
            x,
            y,
            (text.chars().count() as u16).min(controls_area.right() - x),
            1,
        );
        f.render_widget(
            Paragraph::new(text).style(Style::default().fg(if checked {
                app.theme.text
            } else {
                app.theme.dim
            })),
            rect,
        );
        app.hits.push((rect, target));
    }
    let mut used = if stacked { 5 } else { 2 };
    // The primary checkout's branch, as a dropdown: right-aligned beside the
    // checkboxes when it fits there, otherwise on a row of its own.
    let primary_branch = app
        .selected_project()
        .and_then(|p| {
            app.tree
                .worktrees
                .iter()
                .find(|w| w.project_id == p.id && w.is_main)
        })
        .map(|w| w.branch.clone());
    if let Some(branch) = primary_branch {
        const CHROME: usize = 4; // "⎇ " + " ▾"
        const CHECKBOXES_W: u16 = 36; // Four checkboxes plus a gap
        let inline = !stacked && controls_area.width >= CHECKBOXES_W + 8;
        let (x, y, room) = if inline {
            (
                controls_area.x + CHECKBOXES_W,
                area.y,
                controls_area.width - CHECKBOXES_W,
            )
        } else {
            used += 1;
            (controls_area.x, area.y + used - 2, controls_area.width)
        };
        let name = truncate(&branch, (room as usize).saturating_sub(CHROME + 1));
        let width = (name.chars().count() + CHROME) as u16;
        let x = if inline {
            controls_area.right().saturating_sub(width + 1).max(x)
        } else {
            x
        };
        if y < area.bottom() && width > CHROME as u16 {
            let rect = Rect::new(x, y, width.min(controls_area.right() - x), 1);
            let th = app.theme;
            draw_line(
                f,
                rect,
                vec![
                    Span::styled("⎇ ", Style::default().fg(th.warn)),
                    Span::styled(name, Style::default().fg(CURRENT_BRANCH)),
                    Span::styled(" ▾", Style::default().fg(th.dim)),
                ],
                Style::default(),
            );
            app.hits.push((rect, HitTarget::CheckoutBranch));
        }
    }
    let used = used.min(area.height);
    Rect {
        y: area.y + used,
        height: area.height - used,
        ..area
    }
}

fn draw_worktrees(f: &mut Frame, app: &mut App, area: Rect) {
    let th = app.theme;
    let worktrees_focused = app.focus == Focus::Worktrees;
    // Checkouts and checkout-less local branches share one lineage tree;
    // `sel_worktree` walks it as one list. Pure cache read — git never
    // runs on the draw path.
    let entries = app.panel_entries();
    let count_title = Some(entries.len()).filter(|n| *n > 0);
    let inner = draw_column(
        f,
        area,
        "WORKTREES & BRANCHES",
        count_title.filter(|_| !app.divider_focused()),
        worktrees_focused,
        th,
    );

    let inner = draw_host_filters(f, app, inner);

    let push_section_backgrounds = move |app: &mut App| {
        app.hits
            .push((shrink_r(area), HitTarget::PanelBg(Focus::Worktrees)));
    };

    // A selected separator has nothing underneath it: keep the panel, hide
    // the rows (the terminal pane carries the hint).
    if app.divider_focused() {
        push_section_backgrounds(app);
        return;
    }

    /// What a row is, for the label, tag and hit target it gets.
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RowKind {
        /// The primary checkout: `branch ⌂ primary`.
        Primary,
        /// A physical linked checkout always reads `(wt)`.
        Worktree,
        /// A local branch no checkout holds — dim `○ branch (branch)`,
        /// with the chats parked on it (if any) listed underneath.
        Branch,
    }
    struct Row {
        kind: RowKind,
        label: String,
        /// The `from <base>` sub-line: a row right under its base would
        /// restate it, so only the others print it — flat rows, and rows
        /// past the nest cap that line up under a sibling.
        sub: Option<String>,
        roll: Option<AgentStatus>,
        sessions: Vec<(SessionRow, usize)>,
        depth: usize,
        host: Option<String>,
        /// The row's hit target, minus the index.
        is_branch: bool,
    }
    let mut rows: Vec<Row> = entries
        .iter()
        .map(|entry| {
            let sub = entry.base.clone();
            match &entry.row {
                PanelRow::Worktree(id) => {
                    let w = app.tree.worktrees.iter().find(|w| &w.id == id);
                    let (label, kind) = match w {
                        Some(w) if w.is_main => (w.branch.clone(), RowKind::Primary),
                        Some(w) => (w.branch.clone(), RowKind::Worktree),
                        None => (String::new(), RowKind::Worktree),
                    };
                    Row {
                        kind,
                        label,
                        sub,
                        roll: app.worktree_rollup(id),
                        sessions: app.nested_sessions_for_panel_row(&entry.row),
                        depth: entry.depth,
                        host: app.worktree_host(id).map(str::to_owned).or_else(|| {
                            w.filter(|w| app.tree.project_family(&w.project_id).len() > 1)
                                .map(|_| "local".to_owned())
                        }),
                        is_branch: false,
                    }
                }
                PanelRow::Branch(name) => Row {
                    kind: RowKind::Branch,
                    label: name.clone(),
                    sub,
                    roll: app.branch_rollup(name),
                    sessions: app.nested_sessions_for_panel_row(&entry.row),
                    depth: entry.depth,
                    host: app.selected_project().and_then(|project| {
                        // Parked branch rows can still aggregate sessions from twins.
                        // Do not label a mixed or remote-only session row as local.
                        let foreign_session = app.sessions_for_panel_row(&entry.row).iter().any(|session| {
                            let home = match session {
                                SessionRow::Agent(agent) => app.tree.agent_home(agent),
                                SessionRow::Terminal(terminal) => app.tree.terminal_home(terminal),
                                SessionRow::Link(_) => return false,
                            };
                            matches!(home, crate::app::SessionHome::Branch(owner, _) if owner != project.id)
                        });
                        if foreign_session {
                            return None;
                        }
                        project.host.clone().or_else(|| {
                            (app.tree.project_family(&project.id).len() > 1)
                                .then(|| "local".to_owned())
                        })
                    }),
                    is_branch: true,
                },
            }
        })
        .collect();
    for i in 0..rows.len() {
        let parent = rows[..i]
            .iter()
            .rev()
            .find(|r| r.depth < rows[i].depth)
            .filter(|r| r.depth + 1 == rows[i].depth);
        if parent.is_some_and(|p| rows[i].sub.as_deref() == Some(p.label.as_str())) {
            rows[i].sub = None;
        }
    }
    if rows.is_empty() && (app.hide_local || app.hide_remote || app.hide_empty || app.active_only) {
        f.render_widget(
            Paragraph::new("No matching rows\nEnable Local / Remote / All or clear Active")
                .style(Style::default().fg(th.dim)),
            inner,
        );
        push_section_backgrounds(app);
        return;
    }
    if rows.is_empty() && !app.tree.has_visible_projects() {
        push_section_backgrounds(app);
        return;
    }

    // The primary checkout (the original clone, whatever branch it has
    // checked out) renders as `branch ⌂ primary` — the badge turns green
    // on the current row; it nests under its parent branch like any row.
    const ROOT_BADGE: &str = " ⌂ primary";
    // Row-kind tags: worktree checkouts vs plain local branches, each in
    // its own color so the two kinds read apart at a glance. The primary
    // checkout keeps its `⌂ primary` badge instead.
    const WT_TAG: &str = " (wt)";
    const BRANCH_TAG: &str = " (branch)";
    // Group headers only appear once something is pinned; otherwise the
    // list stays flat (same idiom as the sessions panel). The pinned group
    // holds checkouts only, so its length is the pinned checkout count.
    let (pinned_count, _) = app.worktree_group_counts();
    let grouped = pinned_count > 0;
    let primary_count = rows
        .iter()
        .take_while(|row| row.kind == RowKind::Primary)
        .count();
    let dim = Style::default().fg(th.dim);
    // Tree guide lines pick up the theme's warn orange so the lineage
    // structure reads at a glance; only the glyph color differs from the
    // plain dim indent.
    let guide = Style::default().fg(th.warn);
    let mut screen_row = 0usize;
    let header = |f: &mut Frame, text: String, screen_row: &mut usize| {
        if let Some(r) = row_rect(inner, *screen_row) {
            draw_line(
                f,
                r,
                Span::styled(format!(" {text}"), dim),
                Style::default(),
            );
            *screen_row += 1;
        }
    };
    if rows.is_empty() {
        if let Some(r) = row_rect(inner, screen_row) {
            draw_line(
                f,
                r,
                vec![
                    Span::styled(format!("{ROW_GUTTER}n"), Style::default().fg(th.accent)),
                    Span::styled(" starts a worktree", dim),
                ],
                Style::default(),
            );
        }
        push_section_backgrounds(app);
        return;
    }
    // More rows than the half fits: scroll so the selected row stays
    // visible. Group headers are folded into their entry's height, so
    // skipping an entry skips them with it.
    let heights: Vec<usize> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| {
            let mut h = PILL_H as usize + usize::from(row.sub.is_some()) + row.sessions.len();
            if grouped && (i == primary_count || i == primary_count + pinned_count) {
                h += 1;
            }
            h
        })
        .collect();
    let avail = (inner.height as usize).saturating_sub(screen_row);
    let skip = scroll_skip(&heights, app.sel_worktree, avail);
    // Nest-guide geometry: level `l` owns the 2-cell column pair starting
    // one cell right of the selection rail, so the `├`/`└` connector on a
    // child's pill lines up with the `│` continuations drawn on the rows
    // around it.
    let depths: Vec<usize> = rows.iter().map(|row| row.depth).collect();
    let guide_cell = |f: &mut Frame, row: usize, level: usize| {
        if let Some(r) = row_rect(inner, row) {
            let x = r.x + 1 + 2 * (level as u16 - 1);
            if x < r.x + r.width {
                draw_line(
                    f,
                    Rect { x, width: 1, ..r },
                    Span::styled("│", guide),
                    Style::default(),
                );
            }
        }
    };
    for (i, row) in rows.iter().enumerate().skip(skip) {
        let depth = row.depth;
        // 2 cells per lineage level, already depth-capped by the app side.
        let nest = 2 * depth;
        if grouped && i == primary_count {
            header(f, "PINNED".into(), &mut screen_row);
        }
        if grouped && i == primary_count + pinned_count {
            header(f, "UNPINNED".into(), &mut screen_row);
        }
        let row_height = PILL_H as usize + usize::from(row.sub.is_some());
        let entry_height = row_height + row.sessions.len();
        if row_rect(inner, screen_row + row_height - 1).is_none() {
            break;
        }
        let ramp = sweep_ramp(row.roll, th, app.animations);
        let mut spans = Vec::new();
        if depth > 0 {
            // Tree guides in the indent cells: `│` continuations for
            // ancestors that still have siblings coming, then this row's
            // own `├`/`└` connector. Same 2-cell-per-level width as the
            // plain indent, so truncation math is untouched.
            spans.push(Span::styled(nest_guides(&depths, i, depth), guide));
        }
        // Remote checkouts carry the pink host badge after their tag.
        let remote = remote_badge(row.host.as_deref(), th);
        let badge_len = remote.as_ref().map_or(0, |s| s.content.chars().count());
        // Name budget: the rail marker render_pill prepends (1) plus the
        // status dot and its space (2), the row's tag, and the host badge.
        const RAIL_AND_DOT: usize = 3;
        match row.kind {
            RowKind::Primary => {
                spans.push(status_dot(row.roll, th));
                // Host identity must survive a narrow column. Compact the
                // primary tag before sacrificing @local / @findl or the name.
                let root_badge = if row.host.is_some()
                    && (inner.width as usize)
                        < RAIL_AND_DOT + nest + ROOT_BADGE.chars().count() + badge_len + 4
                {
                    " ⌂"
                } else {
                    ROOT_BADGE
                };
                let max = (inner.width as usize)
                    .saturating_sub(RAIL_AND_DOT + nest + root_badge.chars().count() + badge_len);
                spans.extend(status_name_spans(
                    truncate(&row.label, max),
                    Style::default(),
                    ramp,
                    app.sweep_phase(),
                ));
                spans.push(Span::styled(
                    root_badge,
                    Style::default().fg(if i == app.sel_worktree { th.ok } else { th.dim }),
                ));
            }
            RowKind::Worktree => {
                spans.push(status_dot(row.roll, th));
                let (tag, tag_color) = (WT_TAG, th.info);
                spans.extend(status_name_spans(
                    truncate(
                        &row.label,
                        (inner.width as usize)
                            .saturating_sub(RAIL_AND_DOT + badge_len + nest + tag.chars().count()),
                    ),
                    Style::default(),
                    ramp,
                    app.sweep_phase(),
                ));
                spans.push(Span::styled(tag, Style::default().fg(tag_color)));
            }
            RowKind::Branch => {
                // A branch holding parked chats lights up like a checkout
                // row; an empty one stays the dim ○.
                if row.sessions.is_empty() {
                    spans.push(Span::styled("○ ", dim));
                } else {
                    spans.push(status_dot(row.roll, th));
                }
                spans.push(Span::styled(
                    truncate(
                        &row.label,
                        (inner.width as usize).saturating_sub(
                            RAIL_AND_DOT + badge_len + nest + BRANCH_TAG.chars().count(),
                        ),
                    ),
                    dim,
                ));
                spans.push(Span::styled(BRANCH_TAG, Style::default().fg(th.special)));
            }
        }
        spans.extend(remote);
        let selected = i == app.sel_worktree;
        render_pill(
            f,
            inner,
            screen_row as isize,
            spans,
            selected,
            worktrees_focused,
            th,
        );
        if depth > 0 {
            // The pill's top pad row: the line coming down from the parent
            // into this row's connector, plus any ancestor continuations —
            // drawn after the pill so a selected fill can't break the line.
            for l in 1..depth {
                if nest_level_continues(&depths, i, l) {
                    guide_cell(f, screen_row, l);
                }
            }
            guide_cell(f, screen_row, depth);
        }
        if let Some(base) = &row.sub {
            if let Some(r) = row_rect(inner, screen_row + PILL_H as usize) {
                let style = if selected {
                    Style::default().fg(th.muted).bg(if worktrees_focused {
                        th.sel_bg
                    } else {
                        th.sel_bg_dim
                    })
                } else {
                    Style::default().fg(th.dim)
                };
                f.render_widget(
                    Paragraph::new(format!(
                        "{ROW_GUTTER}{}{}",
                        "  ".repeat(depth),
                        truncate(
                            &format!("from {base}"),
                            (inner.width as usize).saturating_sub(ROW_GUTTER.len() + 2 * depth),
                        )
                    ))
                    .style(style),
                    r,
                );
                if selected {
                    draw_line(
                        f,
                        Rect { width: 1, ..r },
                        Span::styled(
                            "▌",
                            Style::default().fg(if worktrees_focused { th.accent } else { th.dim }),
                        ),
                        Style::default(),
                    );
                }
                // The guides run through the sub-line too: ancestor
                // continuations, and this row's own line down to a nested
                // child below.
                for l in 1..=depth + 1 {
                    if nest_level_continues(&depths, i, l) {
                        guide_cell(f, screen_row + PILL_H as usize, l);
                    }
                }
            }
        }
        if let Some(hit) = rows_rect(inner, screen_row, row_height as u16) {
            let target = if row.is_branch {
                HitTarget::WorktreeBranch(i)
            } else {
                HitTarget::Worktree(i)
            };
            app.hits.push((hit, target));
        }
        let session_depths: Vec<usize> = row.sessions.iter().map(|(_, d)| *d).collect();
        for (session_index, (session, spawn_depth)) in row.sessions.iter().enumerate() {
            let Some(r) = row_rect(inner, screen_row + row_height + session_index) else {
                break;
            };
            let unseen =
                matches!(session, SessionRow::Agent(a) if app.unseen_finished.contains(&a.id));
            let (glyph, detail, name) = match session {
                SessionRow::Agent(agent) => (
                    unseen_dot(unseen, Some(agent.status), th),
                    Some(agent.kind.as_str()),
                    agent.name.as_str().to_string(),
                ),
                SessionRow::Terminal(terminal) => {
                    (terminal_glyph(terminal, th), None, terminal.name.clone())
                }
                SessionRow::Link(link) => (
                    Span::styled("↗ ", Style::default().fg(th.dim)),
                    None,
                    link.label(),
                ),
            };
            // The session mounted in the terminal pane: a white frame
            // (side bars + bright name) marks where the attached session
            // lives in the tree, whatever panel has focus.
            let attached = app
                .term
                .as_ref()
                .is_some_and(|t| session.sref().as_ref() == Some(&t.sref));
            let rail = if attached {
                Span::styled("▌", Style::default().fg(th.text))
            } else if selected && session_index == 0 {
                Span::styled(
                    PILL_RAIL_CAPS.1.to_string(),
                    Style::default().fg(if worktrees_focused { th.accent } else { th.dim }),
                )
            } else {
                Span::raw(" ")
            };
            // Ancestor `│` continuations run through the sub-rows so the
            // guide stays unbroken down to the last child; the spacer cell
            // before the glyph doubles as the level-(depth+1) column for a
            // nested child still to come below these rows. Same prefix
            // width as before: 1 rail + 2·depth + 1 spacer.
            let mut guides = String::new();
            for l in 1..=depth + 1 {
                guides.push(if nest_level_continues(&depths, i, l) {
                    '│'
                } else {
                    ' '
                });
                if l <= depth {
                    guides.push(' ');
                }
            }
            let spawn_depth = *spawn_depth;
            guides.push_str(&nest_guides(&session_depths, session_index, spawn_depth));
            let detail = detail.map(|label| format!("{label} "));
            let remote = remote_badge(app.session_host(session), th);
            let name = match branch_mismatch(app, session) {
                Some(branch) => format!("⚠ expects {branch}: {name}"),
                None => name,
            };
            let room = (inner.width as usize).saturating_sub(
                4 + nest
                    + 2 * spawn_depth
                    + detail.as_ref().map_or(0, |label| label.chars().count())
                    + remote.as_ref().map_or(0, |s| s.content.chars().count())
                    + usize::from(attached),
            );
            let name = truncate_width(&name, room);
            let program_msg = match session {
                SessionRow::Agent(agent) => agent.program_msg.as_deref(),
                SessionRow::Terminal(terminal) => terminal.program_msg.as_deref(),
                SessionRow::Link(_) => None,
            };
            let msg_room = room.saturating_sub(name.width() + " · ".width());
            let program_msg = program_msg
                .filter(|msg| msg.trim().width() > 0)
                .map(|msg| truncate_width(msg, msg_room))
                .filter(|msg| msg != "…")
                .map(|msg| format!(" · {msg}"));
            let mut spans = vec![rail, Span::styled(guides, guide)];
            spans.push(glyph);
            if let Some(detail) = detail {
                spans.push(Span::styled(detail, dim));
            }
            spans.push(Span::styled(
                name,
                if attached {
                    Style::default().fg(th.text)
                } else {
                    unseen_or(unseen, th, dim)
                },
            ));
            if let Some(msg) = program_msg {
                spans.push(Span::styled(msg, dim));
            }
            spans.extend(remote);
            draw_line(f, r, spans, Style::default());
            if attached && r.width > 1 {
                // Right side of the frame, flush with the panel edge.
                draw_line(
                    f,
                    Rect {
                        x: r.x + r.width - 1,
                        width: 1,
                        ..r
                    },
                    Span::styled("▐", Style::default().fg(th.text)),
                    Style::default(),
                );
            }
            app.hits
                .push((r, HitTarget::WorktreeSession(i, session_index)));
        }
        screen_row += entry_height;
    }
    push_section_backgrounds(app);
}

/// Borderless terminal frame: a header row (`TERMINAL · session` plus a
/// right-aligned state tag), a thin rule, then the content area. The
/// header carries the focus signal like the sidebar columns do.
fn terminal_frame(
    f: &mut Frame,
    area: Rect,
    left: Vec<Span<'static>>,
    right: Option<Span<'static>>,
    focused: bool,
    th: Theme,
) -> Rect {
    let header_style = if focused {
        Style::default().fg(th.accent).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(th.muted).add_modifier(Modifier::BOLD)
    };
    // Row 0 is a blank spacer so the header sits on the same screen row
    // as the sidebar column titles (`draw_column` does the same).
    if let Some(r) = row_rect(area, 1) {
        let mut spans = if focused && th.rounded {
            let mut chip = header_spans("TERMINAL".into(), true, header_style, th);
            chip.insert(0, Span::raw(" "));
            chip
        } else {
            vec![Span::styled("  TERMINAL".to_string(), header_style)]
        };
        spans.extend(left);
        draw_line(f, r, spans, Style::default());
        if let Some(tag) = right {
            f.render_widget(
                Paragraph::new(Line::from(vec![tag, Span::raw(" ")]))
                    .alignment(ratatui::layout::Alignment::Right),
                r,
            );
        }
    }
    terminal_rule(f, area, focused, th);
    Rect {
        y: area.y + 4,
        height: area.height.saturating_sub(4),
        ..area
    }
}

/// The thin rule under the terminal header (row 3 of the pane — the tab
/// bar above it is two rows: name, then model).
fn terminal_rule(f: &mut Frame, area: Rect, focused: bool, th: Theme) {
    if let Some(r) = row_rect(area, 3) {
        let rule_style = if focused {
            Style::default().fg(th.accent)
        } else {
            Style::default().fg(th.edge)
        };
        draw_line(
            f,
            r,
            Span::styled("─".repeat(area.width as usize), rule_style),
            Style::default(),
        );
    }
}

/// How many columns a tab's name may take. The selected tab gets room to
/// breathe; the rest stay short so more of them fit.
const TAB_NAME_W: usize = 14;
const TAB_NAME_SEL_W: usize = 24;

/// One session tab, two rows tall: glyph + truncated name on top, the
/// model (dim) underneath, both padded one column each side. Returns the
/// two span rows and the tab's total width in columns.
/// One fixed color per harness so the tab sub-row identifies the agent
/// at a glance: claude orange-ish (warn), codex green (ok), cursor blue
/// (info), pi magenta (special), antigravity the theme accent; terminals
/// use muted.
fn kind_color(kind: nebula_core::AgentKind, th: Theme) -> ratatui::style::Color {
    use nebula_core::AgentKind;
    match kind {
        AgentKind::Claude => th.warn,
        AgentKind::Codex => th.ok,
        AgentKind::Cursor => th.info,
        AgentKind::Pi => th.special,
        AgentKind::Antigravity => th.accent,
    }
}

fn session_tab(
    app: &App,
    row: &SessionRow,
    selected: bool,
    th: Theme,
) -> (Vec<Span<'static>>, Vec<Span<'static>>, usize) {
    let name_max = if selected { TAB_NAME_SEL_W } else { TAB_NAME_W };
    let name_style = if selected {
        Style::default().fg(th.text).add_modifier(Modifier::BOLD)
    } else {
        Style::default().fg(th.muted)
    };
    let mut badge: Option<Span<'static>> = None;
    // The sub-row: the model (and effort) the agent runs with. "default"
    // when the CLI picks; blank for kinds with no model flag and links.
    let mut sub = String::new();
    // The harness kind, trailing the sub-row in its own color so every
    // tab says what runs it even when the title truncates.
    let mut kind_span: Option<Span<'static>> = None;
    let (glyph, name) = match row {
        SessionRow::Agent(a) => {
            if !crate::config::model_choices(a.kind).is_empty() {
                sub = match (a.model.as_deref(), a.effort.as_deref()) {
                    (Some(m), Some(e)) => format!("{m} · {e}"),
                    (Some(m), None) => m.to_string(),
                    (None, Some(e)) => format!("default · {e}"),
                    (None, None) => a.kind.default_model().unwrap_or("default").to_string(),
                };
            }
            let unseen = app.unseen_finished.contains(&a.id);
            let dot = if a.archived {
                Span::styled("⊘ ", Style::default().fg(th.dim))
            } else {
                unseen_dot(unseen, Some(a.status), th)
            };
            let style = if a.archived && !selected {
                Style::default().fg(th.dim)
            } else {
                // The selected tab keeps its bold text color — selection
                // previews (attaches), which clears the mark anyway.
                unseen_or(unseen && !selected, th, name_style)
            };
            kind_span = Some(Span::styled(
                a.kind.as_str(),
                Style::default().fg(kind_color(a.kind, th)),
            ));
            (dot, Span::styled(truncate(&a.name, name_max), style))
        }
        SessionRow::Terminal(t) => (terminal_glyph(t, th), {
            kind_span = Some(Span::styled("terminal", Style::default().fg(th.muted)));
            Span::styled(truncate(&t.name, name_max), name_style)
        }),
        SessionRow::Link(l) => {
            let unseen = l.unseen_comments(&app.pr_seen);
            let glyph_color = if unseen > 0 {
                th.warn
            } else if l.is_open() {
                th.accent
            } else {
                th.dim
            };
            let (text, color) = if unseen > 0 {
                (format!(" {unseen} new"), th.warn)
            } else {
                (format!(" {}", l.badge()), th.dim)
            };
            badge = Some(Span::styled(text, Style::default().fg(color)));
            (
                Span::styled("↗ ", Style::default().fg(glyph_color)),
                Span::styled(truncate(&l.label(), name_max), name_style),
            )
        }
    };
    // Remote sessions: the pink host badge in the same slot the PR badge
    // uses, so a tab says where it runs even when the title truncates.
    if badge.is_none() {
        badge = remote_badge(app.session_host(row), th);
    }
    let badge_w = badge.as_ref().map_or(0, |b| b.content.chars().count());
    let top_w = 2 + name.content.chars().count() + badge_w;
    // The kind trails the model with one space between (or stands alone
    // when the kind has no model flag).
    let kind_w = kind_span.as_ref().map_or(0, |k| k.content.chars().count());
    let gap = if !sub.is_empty() && kind_w > 0 { 1 } else { 0 };
    let sub_len = sub.chars().count() + gap + kind_w;
    // The wider row sets the tab width, so the model is never squeezed by
    // a short name. The sub-row indents 2 to sit under the name.
    let w = 1 + top_w.max(2 + sub_len) + 1;
    let mut top = vec![Span::raw(" "), glyph, name];
    top.extend(badge);
    top.push(Span::raw(" ".repeat(w - 1 - top_w)));
    // Dim sinks into the selection fill, so the selected tab's model gets
    // lifted to muted (same rule as `render_pill`).
    let sub_style = Style::default().fg(if selected { th.muted } else { th.dim });
    let mut bottom = vec![Span::raw("   "), Span::styled(sub, sub_style)];
    if let Some(k) = kind_span {
        if gap == 1 {
            bottom.push(Span::raw(" "));
        }
        bottom.push(k);
    }
    bottom.push(Span::raw(" ".repeat(w - 3 - sub_len)));
    if selected {
        let bg = match app.focus {
            Focus::Sessions | Focus::Terminal => th.sel_bg,
            _ => th.sel_bg_dim,
        };
        for s in top.iter_mut().chain(bottom.iter_mut()) {
            s.style = s.style.bg(bg);
        }
    }
    (top, bottom, w)
}

/// The session tab bar in the terminal header row: every visible session
/// of the selected worktree as a click-to-select tab (the selected one is
/// also the attached one — walking the list previews), an archived-count
/// chip that toggles the group like the old ARCHIVED header, and the
/// terminal state tag on the far right.
fn draw_session_tabs(f: &mut Frame, app: &mut App, area: Rect, right: Option<Span<'static>>) {
    let th = app.theme;
    let Some(r) = row_rect(area, 1) else {
        return;
    };
    let sub_r = row_rect(area, 2);
    let dim = Style::default().fg(th.dim);
    let rows = app.visible_session_rows();
    let (_, _, archived_count) = app.session_group_counts();

    // Right-aligned cluster: the archived chip, then the state tag.
    let mut cluster: Vec<Span> = Vec::new();
    let mut chip_hit_w = 0usize;
    if archived_count > 0 {
        let (text, style) = if app.show_archived {
            (
                format!("⊘ {archived_count} "),
                Style::default().fg(th.accent),
            )
        } else {
            (format!("⊘ {archived_count} "), dim)
        };
        chip_hit_w = text.chars().count();
        cluster.push(Span::styled(text, style));
    }
    if let Some(tag) = right {
        cluster.push(tag);
        cluster.push(Span::raw(" "));
    }
    let cluster_w: usize = cluster.iter().map(|s| s.content.chars().count()).sum();
    if !cluster.is_empty() {
        f.render_widget(
            Paragraph::new(Line::from(cluster)).alignment(ratatui::layout::Alignment::Right),
            r,
        );
        if chip_hit_w > 0 {
            let x = r.x + r.width.saturating_sub(cluster_w as u16);
            app.hits.push((
                Rect {
                    x,
                    width: chip_hit_w as u16,
                    height: 1,
                    ..r
                },
                HitTarget::ArchivedHeader,
            ));
        }
    }

    let avail = (r.width as usize).saturating_sub(cluster_w + 1);
    if rows.is_empty() {
        if app.selected_worktree().is_some() {
            draw_line(
                f,
                r,
                vec![
                    Span::styled("  n", Style::default().fg(th.accent)),
                    Span::styled(" agent · ", dim),
                    Span::styled("t", Style::default().fg(th.accent)),
                    Span::styled(" terminal", dim),
                ],
                Style::default(),
            );
        }
        app.hits
            .push((Rect { height: 2, ..r }, HitTarget::PanelBg(Focus::Sessions)));
        return;
    }

    let tabs: Vec<(Vec<Span>, Vec<Span>, usize)> = rows
        .iter()
        .enumerate()
        .map(|(i, row)| session_tab(app, row, i == app.sel_session, th))
        .collect();
    let sel = app.sel_session.min(tabs.len() - 1);
    // Trim tabs off the front until the selected one fits; a trimmed bar
    // leads with a dim ‹ so the cut is visible. `+1` per tab is its
    // trailing │ separator.
    let mut start = 0;
    while start < sel {
        let lead = if start > 0 { 2 } else { 0 };
        let need: usize = tabs[start..=sel].iter().map(|(_, _, w)| w + 1).sum();
        if lead + need <= avail {
            break;
        }
        start += 1;
    }
    let mut line1: Vec<Span> = Vec::new();
    let mut line2: Vec<Span> = Vec::new();
    let mut used = 0usize;
    let mut x = r.x;
    if start > 0 {
        line1.push(Span::styled("‹ ", dim));
        line2.push(Span::raw("  "));
        used += 2;
        x += 2;
    }
    let mut clipped = false;
    for (i, (top, bottom, w)) in tabs.iter().enumerate().skip(start) {
        if used + w + 1 > avail && i != start {
            clipped = true;
            break;
        }
        line1.extend(top.iter().cloned());
        line2.extend(bottom.iter().cloned());
        app.hits.push((
            Rect {
                x,
                width: (*w as u16).min(r.width.saturating_sub(x - r.x)),
                height: 2,
                ..r
            },
            HitTarget::Session(i),
        ));
        x += *w as u16;
        used += w;
        if i + 1 < tabs.len() {
            let sep = Span::styled("│", Style::default().fg(th.edge));
            line1.push(sep.clone());
            line2.push(sep);
            x += 1;
            used += 1;
        }
    }
    if clipped {
        line1.push(Span::styled(" ›", dim));
    }
    let bar = Rect {
        width: avail.min(r.width as usize) as u16,
        ..r
    };
    if let Some(sub_r) = sub_r {
        draw_line(f, Rect { y: sub_r.y, ..bar }, line2, Style::default());
    }
    draw_line(f, bar, line1, Style::default());
    // Bare header background focuses the tab strip, like the old panel bg.
    app.hits
        .push((Rect { height: 2, ..r }, HitTarget::PanelBg(Focus::Sessions)));
}

fn draw_terminal(f: &mut Frame, app: &mut App, area: Rect) {
    let th = app.theme;
    let focused = app.focus == Focus::Terminal;
    // A selected separator has no session behind it: keep the pane, swap
    // the content for a hint. The attachment itself stays live so walking
    // the list across a divider doesn't churn detach/attach.
    if app.divider_focused() {
        let inner = terminal_frame(f, area, Vec::new(), None, focused, th);
        app.term_area = inner;
        let msg = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                "you're focused on a separator",
                Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "select a project to see its worktrees and sessions",
                Style::default().fg(th.dim),
            )),
        ])
        .centered();
        f.render_widget(msg, inner);
        app.term_links = Vec::new();
        app.term_file_links = Vec::new();
        return;
    }
    // While the ⌘T floating terminal is up, the pane behind it must not
    // render the same screen at pane size (the PTY is sized to the window)
    // nor claim `term_area`/hits — the window owns both.
    if app.quick_term {
        let inner = terminal_frame(f, area, Vec::new(), None, focused, th);
        let msg = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                "quick terminal open",
                Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
            )),
            Line::from(""),
            Line::from(Span::styled(
                "⌘T or Ctrl+q closes it",
                Style::default().fg(th.dim),
            )),
        ])
        .centered();
        f.render_widget(msg, inner);
        app.term_links = Vec::new();
        app.term_file_links = Vec::new();
        return;
    }
    if let Some(branch) = app.parked_placeholder_branch() {
        let inner = terminal_frame(f, area, Vec::new(), None, focused, th);
        app.term_area = inner;
        let msg = Paragraph::new(vec![
            Line::from(""),
            Line::from(Span::styled(
                format!("parked on {branch} — Enter switches primary and resumes it"),
                Style::default().fg(th.muted).add_modifier(Modifier::BOLD),
            )),
        ])
        .centered();
        f.render_widget(msg, inner);
        app.term_links = Vec::new();
        app.term_file_links = Vec::new();
        return;
    }
    let right = match &app.term {
        Some(t) if t.exited => Some(Span::styled(
            "exited".to_string(),
            Style::default().fg(th.err).add_modifier(Modifier::BOLD),
        )),
        Some(t) if t.scroll() > 0 => Some(Span::styled(
            format!("scroll {}", t.scroll()),
            Style::default().fg(th.warn).add_modifier(Modifier::BOLD),
        )),
        Some(_) if app.term_locked => Some(Span::styled(
            "INPUT".to_string(),
            Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
        )),
        _ => None,
    };
    // The header row holds the session tabs (the sidebars carry no session
    // list anymore); the rule and content inset match `terminal_frame`.
    terminal_rule(f, area, focused, th);
    draw_session_tabs(f, app, area, right);
    let inner = Rect {
        y: area.y + 4,
        height: area.height.saturating_sub(4),
        ..area
    };
    // One cell of inset so PTY content doesn't hug the sidebar rule.
    let inner = Rect {
        x: inner.x + 1,
        width: inner.width.saturating_sub(1),
        ..inner
    };
    // ⌘D split: the pane divides into two half-width terminals — the
    // current attachment on the left, the fresh shell on the right, a
    // one-column rule between them. Each pane keeps its own rect so the
    // post-draw sync sizes each PTY independently.
    let split_inner = if app.split_term.is_some() && inner.width >= 3 {
        let lw = inner.width.saturating_sub(1) / 2;
        let left = Rect { width: lw, ..inner };
        let rule_x = inner.x + lw;
        let right = Rect {
            x: rule_x + 1,
            width: inner.width - lw - 1,
            ..inner
        };
        // The rule doubles as the focus cue: accent while the input lock
        // feeds the right-hand shell.
        let rule_style = if app.split_focused && app.term_locked {
            Style::default().fg(th.accent)
        } else {
            Style::default().fg(th.edge)
        };
        for y in inner.y..inner.y + inner.height {
            f.buffer_mut()[(rule_x, y)]
                .set_symbol("│")
                .set_style(rule_style);
        }
        Some((left, right))
    } else {
        None
    };
    let inner = split_inner.map(|(l, _)| l).unwrap_or(inner);
    app.term_area = inner;
    app.hits.push((inner, HitTarget::TerminalPane));
    if let Some((_, right)) = split_inner {
        app.split_term_area = right;
        app.hits.push((right, HitTarget::SplitTerminalPane));
        if let Some(split) = &mut app.split_term {
            draw_pane(f, split, right);
        }
    }

    let links = match &mut app.term {
        Some(term) => {
            draw_pane(f, term, inner);
            highlight_selection(f.buffer_mut(), app.term_selection, inner);
            term.links()
        }
        None => {
            // Empty-pane hero: vertically centered wordmark + a compact
            // key cheat-sheet, so the big blank pane earns its keep.
            let key = |k: &str, label: &str| {
                vec![
                    Span::styled(
                        k.to_string(),
                        Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
                    ),
                    Span::styled(format!(" {label}"), Style::default().fg(th.dim)),
                ]
            };
            let sep = || Span::styled("   ·   ", Style::default().fg(th.dim));
            let mut hint = Vec::new();
            hint.extend(key("Enter", "attach"));
            hint.push(sep());
            hint.extend(key("n", "new agent"));
            hint.push(sep());
            hint.extend(key("/", "jump"));
            hint.push(sep());
            hint.extend(key("?", "help"));
            let mut lines = vec![Line::from("")];
            let blank = inner.height.saturating_sub(6) / 2;
            for _ in 0..blank {
                lines.insert(0, Line::from(""));
            }
            lines.push(Line::from(vec![
                Span::styled("◆ ", Style::default().fg(th.accent)),
                Span::styled(
                    "nebula",
                    Style::default().fg(th.text).add_modifier(Modifier::BOLD),
                ),
            ]));
            lines.push(Line::from(Span::styled(
                "your agents keep running, even when you leave",
                Style::default().fg(th.dim),
            )));
            lines.push(Line::from(""));
            lines.push(Line::from(hint));
            let msg = Paragraph::new(lines).centered();
            f.render_widget(msg, inner);
            (Vec::new(), Vec::new())
        }
    };
    // Kept on the App for click-time hit-testing against the drawn frame.
    let (links, file_links) = links;
    underline_links(f.buffer_mut(), link_segments(&links, &file_links), inner);
    app.term_links = links;
    app.term_file_links = file_links;
    let starting = app
        .term
        .as_ref()
        .is_some_and(|t| !t.has_content && !t.exited);
    let covered = app.split_term.is_some()
        || app.term_selection.is_some_and(|s| s.active)
        || app.overlay.is_some()
        || app.vim.is_some();
    // The header says how far back the view is, which output changes.
    let at_tail = app.term.as_ref().is_some_and(|t| t.scroll() == 0);
    if at_tail && !starting && !covered && !inner.is_empty() {
        app.bare_pane = Some(inner);
    }
    for (term, rect) in [
        (app.term.as_ref(), inner),
        (app.split_term.as_ref(), app.split_term_area),
    ] {
        if let Some(notice) = term.and_then(|t| app.relay_pane_notice(t)) {
            f.render_widget(Clear, rect);
            f.render_widget(
                Paragraph::new(format!("\n{notice}"))
                    .style(Style::default().fg(th.warn))
                    .centered(),
                rect,
            );
            app.bare_pane = None;
        }
    }
}

/// The ⌘T quick terminal: a centered floating window (noticeably larger
/// than the command palette) holding the attached shell. `term_area` is
/// written back to its inner rect, so the post-draw `sync_pty_size` keeps
/// the PTY sized to the window, and its hit rect goes in FIRST so clicks
/// inside beat the panel rects underneath (`hit_at` is first-match).
fn draw_quick_terminal(f: &mut Frame, app: &mut App) {
    if !app.quick_term {
        return;
    }
    let th = app.theme;
    let area = centered_rect_pct(f.area(), 72, 72);
    if area.width < 4 || area.height < 4 {
        return;
    }
    f.render_widget(Clear, area);
    // Title: the branch the shell runs on, so the window says where you are.
    let branch = app.term.as_ref().and_then(|t| match &t.sref {
        SessionRef::Terminal(id) => app
            .tree
            .terminals
            .iter()
            .find(|term| &term.id == id)
            .and_then(|term| app.tree.worktrees.iter().find(|w| w.id == term.worktree_id))
            .map(|w| w.branch.clone()),
        SessionRef::Agent(_) => None,
    });
    let title = match branch {
        Some(b) => format!(" terminal · {} ", truncate(&b, 40)),
        None => " terminal ".to_string(),
    };
    let block = Block::default()
        .borders(Borders::ALL)
        .border_type(BorderType::Rounded)
        .border_style(Style::default().fg(th.accent))
        .title(Span::styled(
            title,
            Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
        ))
        .title_bottom(Line::from(Span::styled(
            " ⌘T / ^q: close ",
            Style::default().fg(th.dim),
        )));
    let inner = block.inner(area);
    f.render_widget(block, area);
    match &mut app.term {
        Some(term) => {
            draw_pane(f, term, inner);
            highlight_selection(f.buffer_mut(), app.term_selection, inner);
            let (links, file_links) = term.links();
            underline_links(f.buffer_mut(), link_segments(&links, &file_links), inner);
            app.term_links = links;
            app.term_file_links = file_links;
        }
        None => {
            // CreateTerminal still in flight.
            let msg = Paragraph::new(Line::from(Span::styled(
                "starting shell…",
                Style::default().fg(th.dim),
            )))
            .centered();
            let mid = Rect {
                y: inner.y + inner.height / 2,
                height: 1,
                ..inner
            };
            f.render_widget(msg, mid);
        }
    }
    app.term_area = inner;
    app.hits.insert(0, (inner, HitTarget::TerminalPane));
    if let Some(notice) = app.term.as_ref().and_then(|t| app.relay_pane_notice(t)) {
        f.render_widget(Clear, inner);
        f.render_widget(
            Paragraph::new(format!("\n{notice}"))
                .style(Style::default().fg(th.warn))
                .centered(),
            inner,
        );
        app.term_links.clear();
        app.term_file_links.clear();
    }
}

fn branch_mismatch<'a>(app: &App, session: &'a SessionRow) -> Option<&'a str> {
    let (id, recorded, home) = match session {
        SessionRow::Agent(a) => (&a.worktree_id, a.branch.as_deref(), app.tree.agent_home(a)),
        SessionRow::Terminal(t) => (
            &t.worktree_id,
            t.branch.as_deref(),
            app.tree.terminal_home(t),
        ),
        SessionRow::Link(_) => return None,
    };
    let listed_where_it_runs = home == crate::app::SessionHome::Worktree(id.clone());
    if !listed_where_it_runs {
        return None;
    }
    let current = app.tree.worktrees.iter().find(|w| &w.id == id)?;
    recorded.filter(|b| *b != current.branch)
}

/// `project ▸ branch ▸ session` breadcrumb of the current selection; the
/// segment matching the focused panel is highlighted. Sessions/Terminal
/// focus both highlight the session segment.
fn breadcrumb(app: &App) -> Vec<Span<'static>> {
    let th = app.theme;
    let seg = |name: &str, active: bool| {
        Span::styled(
            truncate(name, 20),
            if active {
                Style::default().fg(th.accent).add_modifier(Modifier::BOLD)
            } else {
                Style::default().fg(th.muted)
            },
        )
    };
    let sep = || Span::styled(" ▸ ", Style::default().fg(th.dim));

    let mut spans = Vec::new();
    // A focused separator has no worktree/session context to spell out —
    // the crumb is the separator itself.
    if let Some(ProjectRow::Divider { project, before }) = app.selected_project_row() {
        let p = &app.tree.projects[project];
        let label = if before {
            p.divider_before_label.as_deref()
        } else {
            p.divider_label.as_deref()
        };
        spans.push(seg(
            &format!("─ {} ─", label.unwrap_or("separator")),
            app.focus == Focus::Projects,
        ));
        return spans;
    }
    let Some(project) = app.selected_project() else {
        return spans;
    };
    spans.push(seg(&project.name, app.focus == Focus::Projects));
    spans.extend(remote_badge(project.host.as_deref(), th));
    if let Some(worktree) = app.selected_worktree() {
        spans.push(sep());
        spans.push(seg(&worktree.branch, app.focus == Focus::Worktrees));
        // A remote-only checkout under a local project: the host shows on
        // the worktree crumb, since the project crumb has none.
        if worktree.project_id != project.id {
            spans.extend(remote_badge(app.worktree_host(&worktree.id), th));
        }
        if let Some(session) = app.selected_session_row() {
            spans.push(sep());
            // A link's crumb is its display label, not the raw URL — the
            // crumb has 20 cells and "https://" would eat eight of them.
            let name = match session.as_link() {
                Some(link) => link.label(),
                None => session.name().to_string(),
            };
            spans.push(seg(
                &name,
                matches!(app.focus, Focus::Sessions | Focus::Terminal),
            ));
            if let Some(branch) = branch_mismatch(app, &session) {
                spans.push(Span::styled(
                    format!(" ⚠ expects {branch} — recovery required"),
                    Style::default().fg(th.special),
                ));
            }
        }
    }
    spans
}

/// Short display name for an editor command: the basename when it's a
/// path, so footer hints say "edit in nvim", not the full path.
fn editor_name(cmd: &str) -> &str {
    std::path::Path::new(cmd)
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or(cmd)
}

fn draw_footer(f: &mut Frame, app: &App, area: Rect) {
    // `area` includes the blank padding row; the bar itself is its last row.
    let area = Rect {
        y: area.y + area.height.saturating_sub(1),
        height: area.height.min(1),
        ..area
    };
    let th = app.theme;
    // The hint branches below build with `dim`; lift to muted at the end
    // so hints read as secondary, not disabled (flash/warn stays as-is).
    let conn = match app.conn {
        ConnState::Connected => Span::styled("⏻ connected", Style::default().fg(th.ok)),
        ConnState::Disconnected => Span::styled(
            match app.daemon_stays_down() {
                true => "✗ disconnected — still trying, Ctrl+C quits",
                false => "✗ disconnected — reconnecting…",
            },
            Style::default().fg(th.err),
        ),
    };
    let hints = if let Some(flash) = &app.flash {
        Span::styled(flash.clone(), Style::default().fg(th.warn))
    } else if app.vim.is_some() {
        Span::styled(
            ":wq / :q to finish  Ctrl+Q: force close",
            Style::default().fg(th.dim),
        )
    } else if let Some(Overlay::Grep(view)) = &app.overlay {
        Span::styled(
            format!(
                "word word  path  ↑/↓: move  ⇧↑/↓ Ctrl+d/u: preview  Enter: {}  Esc: clear/close",
                editor_name(&view.editor)
            ),
            Style::default().fg(th.dim),
        )
    } else if matches!(&app.overlay, Some(Overlay::Diff(_))) {
        Span::styled(
            "type: filter  ↑/↓: file  ⇧↑/↓: scroll  Ctrl+d/u: page  Ctrl+u: clear filter  Esc: clear/close",
            Style::default().fg(th.dim),
        )
    } else if matches!(&app.overlay, Some(Overlay::Tree(_))) {
        Span::styled(
            "type: filter  ↑/↓: move  ←/→: fold  Enter: open/edit  ⇧↑/↓: scroll  Ctrl+u: clear filter  Esc: clear/close",
            Style::default().fg(th.dim),
        )
    } else if matches!(&app.overlay, Some(Overlay::FileView(_))) {
        Span::styled(
            "type/paste: fuzzy path  Tab/Enter: open  ↑/↓: pick/scroll  Ctrl+d/u: page  Ctrl+y: copy path  Esc: clear/close",
            Style::default().fg(th.dim),
        )
    } else if let Some(Overlay::Files(view)) = &app.overlay {
        Span::styled(
            format!(
                "type: search  ↑/↓: move  Enter: edit in {}  Ctrl+y: copy path  Ctrl+u: clear  Esc: clear/close",
                editor_name(&view.editor)
            ),
            Style::default().fg(th.dim),
        )
    } else if matches!(&app.overlay, Some(Overlay::Palette(_))) {
        Span::styled(
            "type: search  ↑/↓: move  Enter: open  Ctrl+u: clear  Esc: clear/close",
            Style::default().fg(th.dim),
        )
    } else if matches!(&app.overlay, Some(Overlay::Settings(_))) {
        Span::styled(
            match &app.overlay {
                Some(Overlay::Settings(view)) => settings_keys_hint(view),
                _ => "",
            },
            Style::default().fg(th.dim),
        )
    } else if matches!(&app.overlay, Some(Overlay::Metrics(_))) {
        Span::styled(
            "↑/↓: select  Enter: open session  Esc: close  (refreshes every 2s)",
            Style::default().fg(th.dim),
        )
    } else if let Some(Overlay::Hosts(view)) = &app.overlay {
        Span::styled(
            if view.input.is_some() {
                "type user@host [dir]  Enter: connect (restarts nebula over ssh)  Esc: cancel"
            } else {
                "↑/↓: select  Enter: connect (restarts nebula over ssh)  a: new  d: remove  Esc: close"
            },
            Style::default().fg(th.dim),
        )
    } else if matches!(&app.overlay, Some(Overlay::Menu(m)) if m.is_workspace_picker()) {
        Span::styled(
            "Enter: open  n: new  r: rename  d: delete  Esc: close",
            Style::default().fg(th.dim),
        )
    } else if app.overlay.is_some() {
        Span::styled("Esc: close  Enter: confirm", Style::default().fg(th.dim))
    } else if app.splash_showing() || !app.tree.has_visible_projects() {
        // Splash preview, or an empty workspace: most panel hotkeys have
        // nothing to act on, so list the first-run guidance instead — and
        // in preview, the one thing that fires: the next key dismisses it
        // (q included).
        Span::styled(
            if app.splash_preview {
                "any key: back to panels".to_string()
            } else {
                let k = |a| key_hint(app, a);
                format!(
                    "{}/{}: add project  {}: workspaces  {}: ssh host  {}: settings  {}: help  {}: quit",
                    k(Action::New),
                    k(Action::AddProject),
                    k(Action::Workspaces),
                    k(Action::Hosts),
                    k(Action::Settings),
                    k(Action::Help),
                    k(Action::Quit),
                )
            },
            Style::default().fg(th.dim),
        )
    } else {
        // Spelled from the live keymap for the same reason the Help
        // overlay is: these are the first place a rebound key would start
        // lying.
        let k = |a| key_hint(app, a);
        let text = match app.focus {
            Focus::Terminal if app.term.as_ref().is_some_and(|t| t.exited) => {
                "session exited — Esc: back to sessions".to_string()
            }
            Focus::Terminal if app.term_locked && app.collapsed => format!(
                "{}/{}: panels  drag: select+copy  ⌥click: open link",
                k(Action::ToggleTerminalFullscreen),
                app.keymap
                    .first(Action::UnlockTerminal)
                    .map(|c| c.display())
                    .unwrap_or_else(|| "^q".into()),
            ),
            Focus::Terminal if app.term_locked => format!(
                "{}: full screen  {}: panels  drag: select+copy  ⌥click: open link",
                k(Action::ToggleTerminalFullscreen),
                app.keymap
                    .first(Action::UnlockTerminal)
                    .map(|c| c.display())
                    .unwrap_or_else(|| "^q".into()),
            ),
            Focus::Terminal if app.term.is_some() => format!(
                "{}: type into terminal  {}: sessions",
                k(Action::Activate),
                k(Action::FocusLeft)
            ),
            Focus::Terminal => "select a session and press Enter to attach".to_string(),
            Focus::Projects => match app.selected_project_row() {
                Some(ProjectRow::Divider { .. }) => format!(
                    "{}/{}: label  {}: delete divider  {}/{}: move  {}: menu  {}: help",
                    k(Action::Activate),
                    k(Action::Rename),
                    k(Action::Delete),
                    k(Action::MoveProjectDown),
                    k(Action::MoveProjectUp),
                    k(Action::ContextMenu),
                    k(Action::Help)
                ),
                // The divider verb lives in the m menu (and the divider
                // row's own footer).
                _ => format!(
                    "{}/{}: add  {}: remove  {}/{}: move  {}: search  {}: menu  {}: help",
                    k(Action::New),
                    k(Action::AddProject),
                    k(Action::Delete),
                    k(Action::MoveProjectDown),
                    k(Action::MoveProjectUp),
                    k(Action::Palette),
                    k(Action::ContextMenu),
                    k(Action::Help)
                ),
            },
            Focus::Worktrees => format!(
                "{}: new worktree  {}: terminal  {}: pin  {}: delete  {}: search  {}: menu  {}: help",
                k(Action::New),
                k(Action::NewTerminal),
                k(Action::Pin),
                k(Action::Delete),
                k(Action::Palette),
                k(Action::ContextMenu),
                k(Action::Help)
            ),
            // A link row answers to a different set of verbs than a
            // session does, so the hint follows the cursor into the group.
            Focus::Sessions if app.selected_link().is_some() => format!(
                "{}: open in browser  {}: menu  {}: help",
                k(Action::Activate),
                k(Action::ContextMenu),
                k(Action::Help)
            ),
            Focus::Sessions => format!(
                "{}: focus  {}: agent  {}: terminal  {}: rename  {}: archive  {}: del  {}: menu  {}: help",
                k(Action::Activate),
                k(Action::New),
                k(Action::NewTerminal),
                k(Action::Rename),
                k(Action::Archive),
                k(Action::Delete),
                k(Action::ContextMenu),
                k(Action::Help)
            ),
        };
        Span::styled(text, Style::default().fg(th.dim))
    };
    // Quiet footer: context on the left, live stats on the right. The
    // hostname only earns a slot when it's a remote session, and the
    // connection state only when something is wrong.
    let mut spans = vec![Span::raw(" ")];
    // The open workspace leads the bar — it scopes everything else shown.
    let workspace = Span::styled(
        format!("◇ {}", truncate(app.tree.active_workspace_name(), 20)),
        Style::default().fg(th.accent).add_modifier(Modifier::BOLD),
    );
    let left_min = 1 + workspace.width() as u16;
    spans.push(workspace);
    spans.push(Span::styled("  ·  ", Style::default().fg(th.dim)));
    if app.is_remote {
        spans.push(Span::styled(
            truncate(&app.hostname, 24),
            Style::default().fg(th.warn).add_modifier(Modifier::BOLD),
        ));
        spans.push(Span::styled("  ·  ", Style::default().fg(th.dim)));
    }
    if matches!(app.conn, ConnState::Disconnected) {
        spans.push(conn);
        spans.push(Span::styled("  ·  ", Style::default().fg(th.dim)));
    }
    let crumbs = breadcrumb(app);
    if !crumbs.is_empty() {
        spans.extend(crumbs);
        // The selected checkout's dirty-file count rides the breadcrumb —
        // it's context, not chrome.
        if !app.divider_focused() {
            if let Some(n) = app.selected_worktree_changes().filter(|n| *n > 0) {
                spans.push(Span::styled(
                    format!("  +{n} file{}", if n == 1 { "" } else { "s" }),
                    Style::default().fg(th.warn),
                ));
            }
        }
        spans.push(Span::styled("    ", Style::default()));
    }
    let mut hints = hints;
    if hints.style.fg == Some(th.dim) {
        hints.style.fg = Some(th.muted);
    }
    spans.push(hints);
    // Right edge: live session/process counts and nebula's total memory
    // footprint, fed by the footer metrics poll. The hints clip before the
    // readout does.
    let usage = footer_usage(app);
    let right_w = usage
        .as_ref()
        .map(|s| Span::raw(s.as_str()).width() as u16 + 2)
        .unwrap_or(0)
        .min(area.width);
    let heartbeat = footer_heartbeat(app)
        .map(|s| match usage {
            Some(_) => format!("  {s}  ·"),
            None => format!("  {s}"),
        })
        .map(Span::raw)
        .filter(|s| s.width() as u16 + right_w + left_min <= area.width);
    let heartbeat_w = heartbeat.as_ref().map_or(0, |s| s.width() as u16);
    let left = Rect {
        width: area.width.saturating_sub(right_w + heartbeat_w),
        ..area
    };
    draw_line(f, left, spans, Style::default());
    if let Some(heartbeat) = heartbeat {
        draw_line(
            f,
            Rect {
                x: area.x + left.width,
                width: heartbeat_w,
                ..area
            },
            heartbeat.style(Style::default().fg(th.dim)),
            Style::default(),
        );
    }
    if let Some(usage) = usage {
        let right = Rect {
            x: area.x + area.width.saturating_sub(right_w),
            width: right_w,
            ..area
        };
        f.render_widget(
            Paragraph::new(Line::from(Span::styled(usage, Style::default().fg(th.dim))))
                .alignment(ratatui::layout::Alignment::Right),
            right,
        );
    }
}

fn footer_heartbeat(app: &App) -> Option<String> {
    let hb = app.heartbeat.as_ref()?;
    let mut parts = vec![format!("hb {} open", hb.live_open)];
    if hb.need_you > 0 {
        parts.push(format!("{} need you", hb.need_you));
    }
    if hb.malformed > 0 {
        parts.push(format!("{} malformed", hb.malformed));
    }
    if let Some(at) = hb.last_pass_ms {
        parts.push(format!(
            "pass {}",
            crate::hosts::ago_label((crate::hosts::now_ms() - at as i64).max(0))
        ));
    }
    Some(parts.join(" · "))
}

/// The footer's right-edge readout: live sessions, their process count,
/// and nebula's total memory footprint (TUI + daemon + every session's
/// process subtree). None until the first metrics reply arrives.
fn footer_usage(app: &App) -> Option<String> {
    let m = app.last_metrics.as_ref()?;
    let agents = m
        .sessions
        .iter()
        .filter(|s| matches!(s.session, SessionRef::Agent(_)))
        .count();
    let terms = m.sessions.len() - agents;
    let total = m.daemon_rss_bytes
        + app.client_rss_bytes
        + m.sessions.iter().map(|s| s.rss_bytes).sum::<u64>();
    let plural = |n: usize| if n == 1 { "" } else { "s" };
    Some(format!(
        "{agents} agent{} · {terms} term{} · {}",
        plural(agents),
        plural(terms),
        fmt_mem(total)
    ))
}

/// Style for one syntax-highlight token kind of the tree-browser preview
/// (classification lives in syntax.rs, the `classify_diff_line` split).
fn token_style(kind: crate::syntax::TokenKind, th: Theme) -> Style {
    use crate::syntax::TokenKind;
    match kind {
        TokenKind::Keyword => Style::default().fg(th.special),
        TokenKind::String => Style::default().fg(th.ok),
        TokenKind::Comment => Style::default().fg(th.dim),
        TokenKind::Number => Style::default().fg(th.warn),
        TokenKind::Text => Style::default(),
    }
}

/// Palette row text: dim `parent/path/` prefix, normal leaf segment, with
/// fuzzy-match chars lit accent-bold on top. Archived rows stay dim all
/// the way through. With a `ramp`, the leaf segment — the entity's own
/// name, the very text that sweeps in its panel row — rides the same
/// left-to-right band; matched chars keep the accent highlight so the
/// sweep never buries what the query hit.
fn path_highlight_spans(
    shown: &str,
    positions: &[usize],
    archived: bool,
    ramp: Option<[Color; 3]>,
    phase: usize,
    th: Theme,
) -> Vec<Span<'static>> {
    let boundary = shown
        .rfind('/')
        .map(|b| shown[..=b].chars().count())
        .unwrap_or(0);
    let leaf_len = shown.chars().count() - boundary;
    let hl = Style::default().fg(th.accent).add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut run_style: Option<Style> = None;
    for (i, c) in shown.chars().enumerate() {
        let style = if positions.binary_search(&i).is_ok() {
            hl
        } else if archived || i < boundary {
            Style::default().fg(th.dim)
        } else if let Some(ramp) = ramp {
            sweep_style(Style::default(), ramp, phase, i - boundary, leaf_len)
        } else {
            Style::default().fg(th.text)
        };
        if run_style != Some(style) {
            if let Some(s) = run_style.take() {
                if !run.is_empty() {
                    spans.push(Span::styled(std::mem::take(&mut run), s));
                }
            }
            run_style = Some(style);
        }
        run.push(c);
    }
    if let (Some(s), false) = (run_style, run.is_empty()) {
        spans.push(Span::styled(run, s));
    }
    spans
}

/// Split a (possibly truncated) path into spans, lighting the chars the
/// fuzzy filter matched. `positions` are ascending char indices into the
/// untruncated path; anything cut off by truncation simply isn't lit.
fn fuzzy_highlight_spans(shown: &str, positions: &[usize], th: Theme) -> Vec<Span<'static>> {
    if positions.is_empty() {
        return vec![Span::raw(shown.to_string())];
    }
    let hl = Style::default().fg(th.accent).add_modifier(Modifier::BOLD);
    let mut spans = Vec::new();
    let mut run = String::new();
    let mut run_hl = false;
    let push = |text: String, lit: bool, spans: &mut Vec<Span<'static>>| {
        if !text.is_empty() {
            spans.push(if lit {
                Span::styled(text, hl)
            } else {
                Span::raw(text)
            });
        }
    };
    for (i, c) in shown.chars().enumerate() {
        let lit = positions.binary_search(&i).is_ok();
        if lit != run_hl {
            push(std::mem::take(&mut run), run_hl, &mut spans);
            run_hl = lit;
        }
        run.push(c);
    }
    push(run, run_hl, &mut spans);
    spans
}

/// Spans for a one-line text field: the value with a block cursor sitting
/// where the caret is. Long values scroll under the field — the window
/// keeps the caret near the middle, and a `…` marks each end that has text
/// scrolled off it.
///
/// `cursor` colors the caret block; pass `th.dim` to park it (the prompt
/// does that while a listing row, not the text, holds Enter).
fn input_spans(input: &TextInput, budget: usize, cursor: Color, th: Theme) -> Vec<Span<'static>> {
    let chars: Vec<char> = input.chars().collect();
    let caret = input.cursor_chars();
    let budget = budget.max(1);
    // A caret parked past the last character needs one extra cell to sit in.
    let total = chars.len() + usize::from(caret >= chars.len());
    let start = if total <= budget {
        0
    } else {
        caret.saturating_sub(budget / 2).min(total - budget)
    };
    let end = (start + budget).min(total);

    let mut cells: Vec<(char, bool)> = (start..end)
        .map(|i| (chars.get(i).copied().unwrap_or(' '), i == caret))
        .collect();
    // The window is centered on the caret, so an elided edge is never the
    // caret's own cell.
    if start > 0 {
        if let Some(first) = cells.first_mut() {
            first.0 = '…';
        }
    }
    if end < total {
        if let Some(last) = cells.last_mut() {
            last.0 = '…';
        }
    }

    let plain = Style::default().fg(th.text);
    let block = Style::default().fg(th.on_accent).bg(cursor);
    let mut spans: Vec<Span<'static>> = Vec::new();
    let mut run = String::new();
    let mut run_is_caret = false;
    for (c, is_caret) in cells {
        if is_caret != run_is_caret && !run.is_empty() {
            let style = if run_is_caret { block } else { plain };
            spans.push(Span::styled(std::mem::take(&mut run), style));
        }
        run_is_caret = is_caret;
        run.push(c);
    }
    if !run.is_empty() {
        let style = if run_is_caret { block } else { plain };
        spans.push(Span::styled(run, style));
    }
    spans
}

/// The always-live search row every fuzzy overlay shares: a dim placeholder
/// until something is typed, then the field itself.
fn search_line(input: &TextInput, placeholder: &str, area: Rect, th: Theme) -> Line<'static> {
    if input.is_empty() {
        return Line::from(Span::styled(
            placeholder.to_string(),
            Style::default().fg(th.dim),
        ));
    }
    Line::from(input_spans(input, area.width as usize, th.accent, th))
}

/// The i-th single-height row inside `inner`, or None when it overflows.
fn row_rect(inner: Rect, i: usize) -> Option<Rect> {
    rows_rect(inner, i, 1)
}

/// [`row_rect`] for a row that may have scrolled off the top of the
/// panel: negative indices land above it and draw nothing.
fn row_rect_at(inner: Rect, i: isize) -> Option<Rect> {
    rows_rect_at(inner, i, 1)
}

/// [`rows_rect`] for a scrolled rect: one straddling the panel top is
/// clipped to the rows still on screen, one entirely above it is None.
fn rows_rect_at(inner: Rect, i: isize, height: u16) -> Option<Rect> {
    let visible = height as isize + i.min(0);
    if visible <= 0 {
        return None;
    }
    rows_rect(inner, i.max(0) as usize, visible as u16)
}

/// A rect `height` rows tall starting at the i-th row inside `inner`:
/// None once the first row overflows, clamped when only the tail does.
fn rows_rect(inner: Rect, i: usize, height: u16) -> Option<Rect> {
    let y = inner.y + i as u16;
    if y >= inner.y + inner.height {
        return None;
    }
    Some(Rect {
        x: inner.x,
        y,
        width: inner.width,
        height: height.min(inner.y + inner.height - y),
    })
}

/// Human-readable byte count for the metrics modal.
fn fmt_mem(bytes: u64) -> String {
    const KB: f64 = 1024.0;
    const MB: f64 = KB * 1024.0;
    const GB: f64 = MB * 1024.0;
    let b = bytes as f64;
    if b >= 10.0 * GB {
        format!("{:.0} GB", b / GB)
    } else if b >= GB {
        format!("{:.1} GB", b / GB)
    } else if b >= MB {
        format!("{:.0} MB", b / MB)
    } else if b >= KB {
        format!("{:.0} KB", b / KB)
    } else {
        format!("{bytes} B")
    }
}

pub(crate) fn truncate(s: &str, max: usize) -> String {
    if s.chars().count() <= max {
        s.to_string()
    } else {
        let mut out: String = s.chars().take(max.saturating_sub(1)).collect();
        out.push('…');
        out
    }
}

/// Like [`truncate`], in terminal columns, cutting only between graphemes.
fn truncate_width(s: &str, max: usize) -> String {
    if s.width() <= max {
        return s.to_string();
    }
    let mut out = String::new();
    let mut used = 0;
    for grapheme in s.graphemes(true) {
        used += grapheme.width();
        if used >= max {
            break;
        }
        out.push_str(grapheme);
    }
    out.push('…');
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

    fn host_project_app(hosts: &[Option<&str>]) -> App {
        let mut app = App::new();
        app.animations = false;
        for (i, host) in hosts.iter().enumerate() {
            let workspace_id = app.tree.active_workspace.clone();
            app.tree.projects.push(nebula_core::Project {
                id: nebula_core::ProjectId(format!("host-project-{i}")),
                name: "sample-project".into(),
                workspace_id,
                repo_path: "/sample-project".into(),
                sort_order: i as i64,
                divider_after: false,
                divider_label: None,
                divider_before: false,
                divider_before_label: None,
                host: host.map(str::to_owned),
            });
        }
        app
    }

    fn rendered_project_hosts(app: &mut App, width: u16) -> Vec<Color> {
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 30)).unwrap();
        terminal.draw(|f| draw_projects(f, app, f.area())).unwrap();
        let buffer = terminal.backend().buffer();
        // The existing hollow activity dot remains independent of host presence.
        assert!(buffer.content().iter().any(|cell| cell.symbol() == "○"));
        buffer
            .content()
            .iter()
            .filter(|cell| {
                cell.symbol() == "●" && (cell.fg == app.theme.info || cell.fg == app.theme.remote)
            })
            .map(|cell| cell.fg)
            .collect()
    }

    #[test]
    fn a_drawn_line_is_the_paragraph_of_that_line() {
        let base = Style::default().bg(Color::Blue);
        let line = || {
            Line::from(vec![
                Span::styled("ab\t漢", Style::default().fg(Color::Red)),
                Span::raw("e\u{301}\u{200b}⚠\u{fe0f}"),
                Span::styled("字 tail", Style::default().add_modifier(Modifier::BOLD)),
            ])
            .style(Style::default().fg(Color::Green))
        };
        for width in 0..16 {
            for (height, x) in [(0, 1), (1, 1), (2, 1), (1, 9)] {
                let area = Rect::new(x, 0, width, height);
                let shown = |render: &dyn Fn(&mut Frame)| {
                    let mut terminal =
                        Terminal::new(ratatui::backend::TestBackend::new(14, 2)).unwrap();
                    let frame = terminal.draw(|f| {
                        f.render_widget(
                            Paragraph::new("################\n################"),
                            f.area(),
                        );
                        render(f);
                    });
                    frame.unwrap().buffer.clone()
                };
                assert_eq!(
                    shown(&|f| draw_line(f, area, line(), base)),
                    shown(&|f| f.render_widget(Paragraph::new(line()).style(base), area)),
                    "width {width}, height {height}, x {x}"
                );
            }
        }
    }

    #[test]
    fn project_host_dots_show_local_remote_and_absorbed_twins_without_sessions() {
        let cases = [
            (vec![None], vec![false]),
            (vec![Some("findl")], vec![true]),
            (vec![None, Some("findl")], vec![false, true]),
            (vec![Some("findl"), None], vec![false, true]),
        ];
        for (hosts, remote_flags) in cases {
            let mut app = host_project_app(&hosts);
            let expected: Vec<_> = remote_flags
                .iter()
                .map(|remote| {
                    if *remote {
                        app.theme.remote
                    } else {
                        app.theme.info
                    }
                })
                .collect();
            for focus in [Focus::Projects, Focus::Worktrees] {
                app.focus = focus;
                assert_eq!(rendered_project_hosts(&mut app, 40), expected, "{hosts:?}");
            }
        }
    }

    #[test]
    fn project_host_dots_ignore_same_name_in_another_workspace() {
        let mut app = host_project_app(&[None, Some("findl")]);
        app.tree.projects[1].workspace_id = nebula_core::WorkspaceId("other".into());
        let expected = vec![app.theme.info];
        assert_eq!(rendered_project_hosts(&mut app, 40), expected);
    }

    #[test]
    fn project_host_dots_survive_truncating_a_long_project_name() {
        let mut app = host_project_app(&[None, Some("findl")]);
        for p in &mut app.tree.projects {
            p.name = "a-project-name-that-is-much-wider-than-the-panel".into();
        }
        let expected = vec![app.theme.info, app.theme.remote];
        assert_eq!(rendered_project_hosts(&mut app, 22), expected);
    }

    /// Past the indent cap a row lines up as its parent's sibling, so it
    /// names its base; a row right under its base stays quiet.
    #[test]
    fn a_row_past_the_nest_cap_names_its_base() {
        let mut app = host_project_app(&[None]);
        let project_id = app.tree.projects[0].id.clone();
        for (i, (branch, base)) in [
            ("main", None),
            ("a", Some("main")),
            ("b", Some("a")),
            ("c", Some("b")),
            ("d", Some("c")),
            ("e", Some("d")),
        ]
        .into_iter()
        .enumerate()
        {
            app.tree.worktrees.push(nebula_core::Worktree {
                id: nebula_core::WorktreeId(branch.into()),
                project_id: project_id.clone(),
                path: format!("/sample-project/{branch}").into(),
                branch: branch.into(),
                is_main: i == 0,
                created_from: base.map(str::to_owned),
                pinned: false,
                for_branch: false,
                sort_order: i as i64,
            });
        }
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(40, 40)).unwrap();
        terminal
            .draw(|f| draw_worktrees(f, &mut app, f.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let screen: String = (0..40)
            .map(|y| (0..40).map(|x| buffer[(x, y)].symbol()).collect::<String>() + "\n")
            .collect();
        assert!(screen.contains("from d"), "e sits at d's indent: {screen}");
        assert!(!screen.contains("from c"), "d sits right under c: {screen}");
    }

    #[test]
    fn primary_badge_is_green_only_on_the_current_checkout() {
        let mut app = host_project_app(&[Some("findl")]);
        let project_id = app.tree.projects[0].id.clone();
        for (id, branch, is_main) in [("primary", "main", true), ("linked", "feature", false)] {
            app.tree.worktrees.push(nebula_core::Worktree {
                id: nebula_core::WorktreeId(id.into()),
                project_id: project_id.clone(),
                path: format!("/sample-project/{id}").into(),
                branch: branch.into(),
                is_main,
                created_from: None,
                pinned: false,
                for_branch: false,
                sort_order: 0,
            });
        }
        for (width, badge) in [(50, "⌂ primary"), (22, "⌂")] {
            for focus in [Focus::Worktrees, Focus::Sessions, Focus::Terminal] {
                app.focus = focus;
                for (id, expected) in [("primary", app.theme.ok), ("linked", app.theme.dim)] {
                    app.sel_worktree = app
                        .worktree_row_index(&nebula_core::WorktreeId(id.into()))
                        .unwrap();
                    let mut terminal =
                        ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, 30))
                            .unwrap();
                    terminal
                        .draw(|f| draw_worktrees(f, &mut app, f.area()))
                        .unwrap();
                    let buffer = terminal.backend().buffer();
                    let (x, y) = (0..30)
                        .flat_map(|y| (0..width).map(move |x| (x, y)))
                        .find(|&(x, y)| buffer[(x, y)].symbol() == "⌂")
                        .expect("primary badge is visible");
                    for (offset, ch) in badge.chars().enumerate() {
                        let cell = &buffer[(x + offset as u16, y)];
                        assert_eq!(cell.symbol(), ch.to_string());
                        assert_eq!(cell.fg, expected, "{id}, {focus:?}, width={width}");
                    }
                    if badge == "⌂" {
                        let text: String = (0..width).map(|x| buffer[(x, y)].symbol()).collect();
                        assert!(!text.contains("primary"), "compact badge: {text}");
                    }
                }
            }
        }
    }

    const RAMP: [Color; 3] = [Color::Yellow, Color::Indexed(220), Color::Indexed(230)];

    fn colors(spans: &[Span]) -> Vec<Color> {
        spans.iter().map(|s| s.style.fg.unwrap()).collect()
    }

    /// Render an input the way the widgets do, marking the caret cell with
    /// `[]` so placement is readable in an assertion.
    fn rendered(input: &TextInput, budget: usize) -> String {
        let th = Theme::default();
        input_spans(input, budget, th.accent, th)
            .iter()
            .map(|s| {
                if s.style.bg == Some(th.accent) {
                    format!("[{}]", s.content)
                } else {
                    s.content.to_string()
                }
            })
            .collect()
    }

    #[test]
    fn caret_sits_past_the_last_character_by_default() {
        let input = TextInput::with_text("note");
        assert_eq!(rendered(&input, 20), "note[ ]");
    }

    #[test]
    fn caret_renders_in_place_mid_string() {
        let mut input = TextInput::with_text("note");
        for _ in 0..2 {
            input.handle_key(&KeyEvent::new(KeyCode::Left, KeyModifiers::NONE));
        }
        assert_eq!(rendered(&input, 20), "no[t]e");
    }

    /// A value longer than the field scrolls under it, keeping the caret in
    /// view with a `…` on whichever end is clipped.
    #[test]
    fn long_values_scroll_around_the_caret() {
        let input = TextInput::with_text("abcdefghijklmnop");
        // Caret at the end: the tail is shown, the head elided.
        assert_eq!(rendered(&input, 8), "…klmnop[ ]");
        let mut input = input;
        input.handle_key(&KeyEvent::new(KeyCode::Home, KeyModifiers::NONE));
        // Caret at the start: the head is shown, the tail elided.
        assert_eq!(rendered(&input, 8), "[a]bcdefg…");
    }

    #[test]
    fn empty_search_fields_show_their_placeholder() {
        let th = Theme::default();
        let area = Rect::new(0, 0, 20, 1);
        let line = search_line(&TextInput::new(), "type to filter…", area, th);
        assert_eq!(line.spans[0].content.as_ref(), "type to filter…");
        let line = search_line(&TextInput::with_text("ab"), "type to filter…", area, th);
        let text: String = line.spans.iter().map(|s| s.content.as_ref()).collect();
        assert_eq!(text, "ab ");
    }

    /// The sweep must recolor cells without ever changing what they spell.
    #[test]
    fn sweep_spans_preserve_text() {
        for phase in 0..12 {
            let spans = sweep_spans("run", Style::default(), RAMP, phase);
            let text: String = spans.iter().map(|s| s.content.as_ref()).collect();
            assert_eq!(text, "run", "phase {phase}");
        }
    }

    #[test]
    fn sweep_band_marches_then_pauses() {
        // Phase 1 on "run": head on 'u' (bright + bold), mid trailing on
        // 'r', tail ahead on 'n'.
        let spans = sweep_spans("run", Style::default(), RAMP, 1);
        assert_eq!(colors(&spans), vec![RAMP[1], RAMP[2], RAMP[0]]);
        assert!(spans[1].style.add_modifier.contains(Modifier::BOLD));
        assert!(!spans[0].style.add_modifier.contains(Modifier::BOLD));
        // Off-text phases: the whole word rests on the tail shade.
        let spans = sweep_spans("run", Style::default(), RAMP, 5);
        assert_eq!(colors(&spans), vec![RAMP[0]; 3]);
        // The period is len + gap (3 + 4), so phase 7 restarts the pass.
        assert_eq!(
            colors(&sweep_spans("run", Style::default(), RAMP, 7)),
            colors(&sweep_spans("run", Style::default(), RAMP, 0)),
        );
    }

    /// Only yellow (running) and red (needs feedback) animate; every other
    /// status renders still text, and the animations setting kills even
    /// those two.
    #[test]
    fn sweep_ramp_gates_on_live_statuses_and_the_setting() {
        let th = Theme::default();
        assert_eq!(
            sweep_ramp(Some(AgentStatus::Running), th, true),
            Some(th.warn_sweep)
        );
        assert_eq!(
            sweep_ramp(Some(AgentStatus::NeedsFeedback), th, true),
            Some(th.err_sweep)
        );
        for status in [
            AgentStatus::Fresh,
            AgentStatus::Finished,
            AgentStatus::Terminated,
            AgentStatus::Disconnected,
        ] {
            assert_eq!(sweep_ramp(Some(status), th, true), None, "{status:?}");
        }
        assert_eq!(sweep_ramp(None, th, true), None);
        assert_eq!(sweep_ramp(Some(AgentStatus::Running), th, false), None);
        assert_eq!(
            sweep_ramp(Some(AgentStatus::NeedsFeedback), th, false),
            None
        );
    }

    /// The tint fills every untouched cell of the panel rect — and only
    /// those: a selection fill keeps its own, and cells outside the rect
    /// stay untinted.
    #[test]
    fn focus_tint_fills_panel_and_skips_painted_cells() {
        let th = Theme::default();
        let area = Rect::new(1, 1, 3, 4);
        let mut buf = ratatui::buffer::Buffer::empty(Rect::new(0, 0, 5, 6));
        buf.cell_mut((2, 2)).unwrap().bg = th.sel_bg;
        draw_focus_tint(&mut buf, area, th);
        let bg = |x, y| buf.cell((x, y)).unwrap().bg;
        for y in 1..5 {
            for x in 1..4 {
                if (x, y) == (2, 2) {
                    assert_eq!(bg(x, y), th.sel_bg, "painted cell must keep its fill");
                } else {
                    assert_eq!(bg(x, y), th.focus_tint, "({x},{y})");
                }
            }
        }
        assert_eq!(bg(0, 1), Color::Reset, "left of the panel");
        assert_eq!(bg(4, 1), Color::Reset, "right of the panel");
        assert_eq!(bg(1, 0), Color::Reset, "above the panel");
        assert_eq!(bg(1, 5), Color::Reset, "below the panel");
    }

    type Msgs<'a> = &'a [(&'a str, Option<&'a str>)];

    fn sidebar_with_program_msgs(
        width: u16,
        host: Option<&str>,
        terminals: Msgs,
        agents: Msgs,
        attached: Option<&str>,
    ) -> (Vec<String>, Vec<Vec<Color>>, Theme) {
        let height = 40;
        let mut app = host_project_app(&[host]);
        let project_id = app.tree.projects[0].id.clone();
        let wt = nebula_core::WorktreeId("main".into());
        app.tree.worktrees.push(nebula_core::Worktree {
            id: wt.clone(),
            project_id,
            path: "/sample-project".into(),
            branch: "main".into(),
            is_main: true,
            created_from: None,
            pinned: false,
            for_branch: false,
            sort_order: 0,
        });
        for (i, (name, msg)) in terminals.iter().enumerate() {
            app.tree.terminals.push(nebula_core::TerminalTab {
                id: nebula_core::TerminalId((*name).into()),
                worktree_id: wt.clone(),
                name: (*name).into(),
                sort_order: i as i64,
                alive: true,
                busy: false,
                status: None,
                status_changed_at: 0,
                branch: None,
                program_msg: msg.map(str::to_owned),
            });
        }
        for (i, (name, msg)) in agents.iter().enumerate() {
            app.tree.agents.push(nebula_core::Agent {
                id: nebula_core::AgentId((*name).into()),
                worktree_id: wt.clone(),
                name: (*name).into(),
                status: AgentStatus::Fresh,
                archived: false,
                archived_at: 0,
                pinned: false,
                status_changed_at: 0,
                kind: nebula_core::AgentKind::Claude,
                model: None,
                effort: None,
                session_id: None,
                sort_order: i as i64,
                alive: true,
                branch: None,
                spawned_by: None,
                writer: false,
                card_id: None,
                role: None,
                dispatch_id: None,
                program_msg: msg.map(str::to_owned),
                code_mode_off: false,
            });
        }
        app.term = attached.map(|name| {
            crate::app::AttachedTerm::new(
                SessionRef::Terminal(nebula_core::TerminalId(name.into())),
                40,
                10,
            )
        });
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(width, height)).unwrap();
        terminal
            .draw(|f| draw_worktrees(f, &mut app, f.area()))
            .unwrap();
        let buffer = terminal.backend().buffer();
        let mut lines = Vec::new();
        let mut colors = Vec::new();
        for y in 0..height {
            let (mut line, mut fg, mut x) = (String::new(), Vec::new(), 0);
            while x < width {
                let cell = &buffer[(x, y)];
                line.push_str(cell.symbol());
                fg.push(cell.fg);
                x += cell.symbol().width().max(1) as u16;
            }
            lines.push(line);
            colors.push(fg);
        }
        (lines, colors, app.theme)
    }

    fn shown_text(line: &str) -> &str {
        line.trim_end_matches([' ', '│', '▀', '▐'])
    }

    fn sidebar_row<'a>(lines: &'a [String], name: &str) -> (usize, &'a str) {
        lines
            .iter()
            .enumerate()
            .find(|(_, l)| l.split(|c: char| !c.is_alphanumeric()).any(|w| w == name))
            .map(|(y, l)| (y, l.as_str()))
            .unwrap_or_else(|| panic!("no row for {name}: {lines:#?}"))
    }

    #[test]
    fn sidebar_session_rows_show_their_program_msg_dim_after_the_name() {
        let long = "Compiling nebula-tui and a very long tail of other crates";
        let (lines, colors, th) = sidebar_with_program_msgs(
            44,
            None,
            &[
                ("shell", Some("Building")),
                ("longsh", Some(long)),
                ("plainsh", None),
            ],
            &[("agentmsg", Some("Reviewing")), ("agentplain", None)],
            Some("shell"),
        );
        for (name, msg) in [("shell", "Building"), ("agentmsg", "Reviewing")] {
            let (y, line) = sidebar_row(&lines, name);
            let shown = format!("{name} · {msg}");
            assert!(shown_text(line).ends_with(&shown), "{line:?}");
            let end = shown_text(line).chars().count();
            let msg_colors = &colors[y][end - msg.chars().count()..end];
            assert!(
                msg_colors.iter().all(|c| *c == th.dim),
                "{name}: {msg_colors:?}"
            );
        }
        let (y, line) = sidebar_row(&lines, "shell");
        let name_start = line.chars().position(|c| c == 's').unwrap();
        assert_ne!(th.text, th.dim);
        assert_eq!(
            colors[y][name_start], th.text,
            "the attached row's name is bright, its msg stays dim"
        );
        let (_, line) = sidebar_row(&lines, "longsh");
        assert!(line.contains("longsh · Compiling"), "{line:?}");
        assert!(
            shown_text(line).ends_with('…'),
            "long msg truncates at the edge: {line:?}"
        );
        for name in ["plainsh", "agentplain"] {
            let (_, line) = sidebar_row(&lines, name);
            assert!(
                shown_text(line).ends_with(name),
                "no msg, no suffix: {line:?}"
            );
        }
    }

    #[test]
    fn sidebar_program_msg_truncates_by_display_width_and_keeps_the_remote_badge() {
        use unicode_width::UnicodeWidthChar;
        let msgs = [
            ("cjk", "ビルド中テスト実行ビルド中テスト実行"),
            ("emoji", "⚠\u{fe0f} 🚀🚀🚀🚀 deploying 🚀🚀🚀🚀 everything"),
            ("nfd", "Cafe\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}e\u{301}"),
        ];
        let terminals: Vec<_> = msgs.iter().map(|(n, m)| (*n, Some(*m))).collect();
        let (lines, _, _) = sidebar_with_program_msgs(30, Some("findl"), &terminals, &[], None);
        for (name, msg) in msgs {
            let (_, line) = sidebar_row(&lines, name);
            assert!(
                shown_text(line).ends_with(" @findl"),
                "{name}: the msg fits its columns and leaves the badge: {line:?}"
            );
            let shown = shown_text(line)
                .split_once(&format!("{name} · "))
                .and_then(|(_, rest)| rest.split_once('…'))
                .map(|(kept, _)| kept)
                .unwrap_or_else(|| panic!("{name}: msg not truncated: {line:?}"));
            assert!(
                !shown.is_empty() && msg.starts_with(shown),
                "{name}: {shown:?}"
            );
            assert!(
                msg[shown.len()..]
                    .chars()
                    .next()
                    .is_none_or(|c| c.width() != Some(0)),
                "{name}: the cut keeps combining marks with their base: {shown:?}"
            );
        }
    }

    #[test]
    fn sidebar_hides_a_blank_program_msg() {
        let (lines, _, _) = sidebar_with_program_msgs(
            44,
            None,
            &[
                ("emptysh", Some("")),
                ("spacesh", Some("   ")),
                ("zwspsh", Some("\u{200b}")),
            ],
            &[("blankagent", Some(" "))],
            None,
        );
        for name in ["emptysh", "spacesh", "zwspsh", "blankagent"] {
            let (_, line) = sidebar_row(&lines, name);
            assert!(shown_text(line).ends_with(name), "{name}: {line:?}");
        }
    }

    #[test]
    fn sidebar_shows_a_program_msg_only_when_a_column_of_it_fits() {
        let names: Vec<String> = (25..=40).map(|n| "a".repeat(n)).collect();
        let terminals: Vec<_> = names
            .iter()
            .map(|n| (n.as_str(), Some("Building")))
            .collect();
        let (lines, _, _) = sidebar_with_program_msgs(44, None, &terminals, &[], None);
        assert!(
            lines.iter().all(|l| !l.contains(" · …")),
            "a bare separator and ellipsis: {lines:#?}"
        );
        assert!(
            lines.iter().any(|l| l.contains(" · B…")),
            "the narrowest msg keeps one column: {lines:#?}"
        );
    }

    /// A theme with surfaces separates the three panels by tone: no rule
    /// glyph between them, each panel on its own background, and the
    /// selected project row wrapped in rounded caps.
    #[test]
    fn surface_theme_paints_panels_and_rounds_the_selection() {
        let mut app = host_project_app(&[None]);
        app.theme = Theme::by_name("sumi");
        let [s1, s2, s3] = app.theme.surfaces.unwrap();
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 35)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        let (r1, r2) = (app.splitter_x(0) - 1, app.splitter_x(1) - 1);
        let row = 20;
        assert_eq!(buf.cell((1, row)).unwrap().bg, s1, "projects column");
        assert_eq!(buf.cell((r1 + 2, row)).unwrap().bg, s2, "worktrees column");
        assert_eq!(buf.cell((r2 + 3, row)).unwrap().bg, s3, "terminal pane");
        for x in [r1, r2] {
            assert_eq!(buf.cell((x, 5)).unwrap().symbol(), " ", "rule at x={x}");
        }
        let caps = (0..35)
            .find(|&y| buf.cell((0, y)).unwrap().symbol() == ROUND_CAPS.0)
            .expect("a left cap on the selected project row");
        let right = (1..r1)
            .map(|x| buf.cell((x, caps)).unwrap())
            .find(|c| c.symbol() == ROUND_CAPS.1)
            .expect("a right cap on the same row");
        assert_eq!(right.fg, app.theme.sel_bg, "focused panel fill");
        assert_eq!(right.bg, s1, "the cap's corner shows the column tone");
    }

    /// What a session leaves on the default background is the theme's to fill,
    /// and what it painted is not.
    #[test]
    fn a_session_pane_takes_the_fill_of_its_theme() {
        let surface = |theme: &Theme| theme.surfaces.unwrap()[2];
        for (theme, focus_tint, fill) in [
            ("default", false, Color::Reset),
            ("sumi", false, surface(&Theme::by_name("sumi"))),
            ("sumi", true, Theme::by_name("sumi").focus_tint),
            ("ocean", true, Theme::by_name("ocean").focus_tint),
        ] {
            for collapsed in [false, true] {
                let mut app = host_project_app(&[None]);
                app.theme = Theme::by_name(theme);
                app.focus_tint = focus_tint;
                app.focus = Focus::Terminal;
                app.collapsed = collapsed;
                let session = SessionRef::Agent(nebula_core::AgentId("a1".into()));
                let mut term = crate::app::AttachedTerm::new(session, 80, 24);
                term.feed(b"plain \x1b[41mred");
                app.term = Some(term);
                let mut terminal =
                    ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 35)).unwrap();
                terminal.draw(|f| draw(f, &mut app)).unwrap();
                let buf = terminal.backend().buffer();
                let (x, y) = (app.term_area.x, app.term_area.y);
                let when = format!("{theme}, tint {focus_tint}, collapsed {collapsed}");
                assert_eq!(buf[(x, y)].symbol(), "p", "{when}");
                assert_eq!(buf[(x, y)].fg, Color::Reset, "{when}");
                assert_eq!(buf[(x, y)].bg, fill, "{when}");
                assert_eq!(buf[(x, y + 1)].bg, fill, "{when}");
                assert_eq!(buf[(x + 6, y)].bg, Color::Indexed(1), "{when}");
            }
        }
    }

    #[test]
    fn a_split_pane_shows_its_own_screen_and_cursor() {
        let mut app = host_project_app(&[None]);
        let term = |id: &str, output: &[u8]| {
            let session = SessionRef::Agent(nebula_core::AgentId(id.into()));
            let mut term = crate::app::AttachedTerm::new(session, 30, 10);
            term.feed(output);
            Some(term)
        };
        app.term = term("a1", b"left\x1b[1;1H");
        app.split_term = term("a2", b"\x1b[32mright\x1b[1;2H");
        let mut terminal =
            ratatui::Terminal::new(ratatui::backend::TestBackend::new(120, 35)).unwrap();
        terminal.draw(|f| draw(f, &mut app)).unwrap();
        let buf = terminal.backend().buffer();
        for (area, text, color, cursor) in [
            (app.term_area, "left", Color::Reset, 0),
            (app.split_term_area, "right", Color::Indexed(2), 1),
        ] {
            let cells = (0u16..).zip(text.chars());
            for (x, letter) in cells {
                let cell = &buf[(area.x + x, area.y)];
                assert_eq!(cell.symbol(), letter.to_string(), "{text}");
                assert_eq!(cell.fg, color, "{text}");
                let reversed = cell.modifier.contains(Modifier::REVERSED);
                assert_eq!(reversed, x == cursor, "{text}, column {x}");
            }
        }
    }

    /// Each grip sits on its rule column (one left of the boundary), three
    /// cells centered vertically: muted at rest, accent under hover.
    #[test]
    fn splitter_grips_center_on_the_rules() {
        let th = Theme::default();
        let mut app = App::new();
        let body = Rect::new(0, 0, 120, 35);
        let mut buf = ratatui::buffer::Buffer::empty(body);
        draw_splitter_grips(&mut buf, &app, body);
        let mid = body.height / 2; // 17
        for i in 0..2 {
            let x = app.splitter_x(i) - 1;
            for y in mid - 1..=mid + 1 {
                let cell = buf.cell((x, y)).unwrap();
                assert_eq!(cell.symbol(), "┃", "splitter {i} y={y}");
                assert_eq!(cell.fg, th.muted, "splitter {i} rests muted");
            }
            assert_eq!(buf.cell((x, mid - 2)).unwrap().symbol(), " ");
            assert_eq!(buf.cell((x, mid + 2)).unwrap().symbol(), " ");
        }

        // Hover lights only that splitter's grip.
        app.hover_splitter = Some(1);
        draw_splitter_grips(&mut buf, &app, body);
        assert_eq!(
            buf.cell((app.splitter_x(1) - 1, mid)).unwrap().fg,
            th.accent
        );
        assert_eq!(buf.cell((app.splitter_x(0) - 1, mid)).unwrap().fg, th.muted);

        // A body too short for a grip plus breathing space draws nothing.
        let tiny = Rect::new(0, 0, 120, 6);
        let mut buf = ratatui::buffer::Buffer::empty(tiny);
        draw_splitter_grips(&mut buf, &app, tiny);
        assert!(buf.content().iter().all(|c| c.symbol() == " "));
    }
}
