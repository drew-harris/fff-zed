use std::{
    cmp::min,
    collections::HashMap,
    io::{self, Stdout, Write},
    path::{Path, PathBuf},
    process::Command,
    sync::mpsc::{self, Receiver, Sender},
    time::{Duration, Instant},
};

use ansi_to_tui::IntoText as _;
use anyhow::{Context, Result, anyhow};
use crossterm::{
    event::{self, Event, KeyCode, KeyEvent, KeyEventKind, KeyModifiers},
    execute,
    terminal::{EnterAlternateScreen, LeaveAlternateScreen, disable_raw_mode, enable_raw_mode},
};
use fff_search::{
    FFFMode, FilePicker, FilePickerOptions, FileSearchConfig, FrecencyTracker, FuzzySearchOptions,
    GrepConfig, GrepMode, GrepSearchOptions, Location, PaginationArgs, QueryParser, QueryTracker,
    SharedFilePicker, SharedFrecency, SharedQueryTracker,
};
use ratatui::{
    Frame, Terminal,
    backend::CrosstermBackend,
    layout::{Constraint, Direction, Layout, Rect},
    style::{Color, Modifier, Style},
    text::{Line, Span, Text},
    widgets::{Block, Borders, List, ListItem, Paragraph, Wrap},
};

const PAGE_SIZE: usize = 200;
const PREVIEW_LINES: usize = 500;
const SIDE_PREVIEW_MIN_WIDTH: u16 = 120;

fn main() -> Result<()> {
    let mut app = App::new()?;
    app.search();
    app.request_preview();

    let mut terminal = setup_terminal()?;
    let outcome = app.run(&mut terminal);
    restore_terminal(&mut terminal)?;

    let target = outcome?;
    if let Some(target) = target {
        app.track_open(&target);
        open_in_zed(&target)?;
    }

    Ok(())
}

struct App {
    root: PathBuf,
    picker: SharedFilePicker,
    frecency: SharedFrecency,
    query_tracker: SharedQueryTracker,
    parser: QueryParser<FileSearchConfig>,
    grep_parser: QueryParser<GrepConfig>,
    mode: SearchMode,
    query: String,
    results: Vec<ResultItem>,
    lineup_cache_path: PathBuf,
    showing_cached_lineup: bool,
    jj_colors: HashMap<String, FileColor>,
    jj_rx: Receiver<HashMap<String, FileColor>>,
    selected: usize,
    total_matched: usize,
    total_files: usize,
    scan: ScanStatus,
    preview: Preview,
    preview_tx: Sender<PreviewRequest>,
    preview_rx: Receiver<PreviewResponse>,
    next_preview_id: u64,
    last_auto_refresh: Instant,
}

#[derive(Clone)]
struct ResultItem {
    relative_path: String,
    absolute_path: PathBuf,
    color: FileColor,
    location: Option<Location>,
    line_number: Option<u64>,
    line_content: Option<String>,
    line_match_ranges: Vec<(usize, usize)>,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SearchMode {
    Files,
    Grep,
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum FileColor {
    Normal,
    Blue,
    Green,
    Yellow,
}

#[derive(Default)]
struct ScanStatus {
    scanned_files: usize,
    is_scanning: bool,
}

struct Preview {
    request_id: u64,
    path: Option<PathBuf>,
    text: Text<'static>,
    loading: bool,
}

struct PreviewRequest {
    id: u64,
    path: PathBuf,
}

struct PreviewResponse {
    id: u64,
    path: PathBuf,
    text: Text<'static>,
}

struct OpenTarget {
    query: String,
    path: PathBuf,
    location: Option<Location>,
}

impl App {
    fn new() -> Result<Self> {
        let root = std::env::current_dir().context("failed to read current directory")?;
        let cache_paths = cache_paths(&root)?;

        let frecency = SharedFrecency::default();
        frecency
            .init(FrecencyTracker::open(&cache_paths.frecency)?)
            .context("failed to initialize frecency db")?;

        let query_tracker = SharedQueryTracker::default();
        query_tracker
            .init(QueryTracker::open(&cache_paths.history)?)
            .context("failed to initialize query history db")?;

        let picker = SharedFilePicker::default();
        FilePicker::new_with_shared_state(
            picker.clone(),
            frecency.clone(),
            FilePickerOptions {
                base_path: root.to_string_lossy().into_owned(),
                enable_mmap_cache: false,
                enable_content_indexing: false,
                mode: FFFMode::Ai,
                cache_budget: None,
                watch: true,
            },
        )
        .context("failed to initialize file picker")?;

        let (preview_tx, preview_rx) = spawn_preview_worker();
        let jj_rx = spawn_jj_status_worker(root.clone());

        let cached_lineup = load_lineup_cache(&root, &cache_paths.lineup)?;
        let showing_cached_lineup = !cached_lineup.is_empty();

        let cached_count = cached_lineup.len();

        Ok(Self {
            root,
            picker,
            frecency,
            query_tracker,
            parser: QueryParser::default(),
            grep_parser: QueryParser::new(GrepConfig),
            mode: SearchMode::Files,
            query: String::new(),
            results: cached_lineup,
            lineup_cache_path: cache_paths.lineup,
            showing_cached_lineup,
            jj_colors: HashMap::new(),
            jj_rx,
            selected: 0,
            total_matched: cached_count,
            total_files: cached_count,
            scan: ScanStatus::default(),
            preview: Preview {
                request_id: 0,
                path: None,
                text: Text::default(),
                loading: false,
            },
            preview_tx,
            preview_rx,
            next_preview_id: 1,
            last_auto_refresh: Instant::now(),
        })
    }

    fn run(
        &mut self,
        terminal: &mut Terminal<CrosstermBackend<Stdout>>,
    ) -> Result<Option<OpenTarget>> {
        loop {
            self.receive_jj_colors();
            self.receive_preview();
            self.refresh_during_scan();
            terminal.draw(|frame| self.render(frame))?;

            if !event::poll(Duration::from_millis(16))? {
                continue;
            }

            let Event::Key(key) = event::read()? else {
                continue;
            };
            if key.kind != KeyEventKind::Press {
                continue;
            }

            match self.handle_key(key) {
                KeyAction::Continue => {}
                KeyAction::Quit => return Ok(None),
                KeyAction::Open => return Ok(self.open_target()),
            }
        }
    }

    fn handle_key(&mut self, key: KeyEvent) -> KeyAction {
        match (key.code, key.modifiers) {
            (KeyCode::Esc, _) | (KeyCode::Char('c'), KeyModifiers::CONTROL) => KeyAction::Quit,
            (KeyCode::Enter, _) => KeyAction::Open,
            (KeyCode::Char('g'), KeyModifiers::CONTROL) => {
                self.mode = match self.mode {
                    SearchMode::Files => SearchMode::Grep,
                    SearchMode::Grep => SearchMode::Files,
                };
                self.selected = 0;
                self.search();
                self.request_preview();
                KeyAction::Continue
            }
            (KeyCode::Up, _)
            | (KeyCode::Char('k'), KeyModifiers::CONTROL)
            | (KeyCode::Char('p'), KeyModifiers::CONTROL) => {
                self.move_selection_up();
                KeyAction::Continue
            }
            (KeyCode::Down, _)
            | (KeyCode::Char('j'), KeyModifiers::CONTROL)
            | (KeyCode::Char('n'), KeyModifiers::CONTROL) => {
                self.move_selection_down();
                KeyAction::Continue
            }
            (KeyCode::Char('u'), KeyModifiers::CONTROL) => {
                self.query.clear();
                self.selected = 0;
                self.search();
                self.request_preview();
                KeyAction::Continue
            }
            (KeyCode::Backspace, _) => {
                self.query.pop();
                self.selected = 0;
                self.search();
                self.request_preview();
                KeyAction::Continue
            }
            (KeyCode::Char(ch), modifiers)
                if modifiers.is_empty() || modifiers == KeyModifiers::SHIFT =>
            {
                self.query.push(ch);
                self.selected = 0;
                self.search();
                self.request_preview();
                KeyAction::Continue
            }
            _ => KeyAction::Continue,
        }
    }

    fn search(&mut self) {
        match self.mode {
            SearchMode::Files => self.search_files(),
            SearchMode::Grep => self.search_grep(),
        }
    }

    fn search_files(&mut self) {
        let Ok(picker_guard) = self.picker.read() else {
            return;
        };
        let Some(picker) = picker_guard.as_ref() else {
            return;
        };

        let progress = picker.get_scan_progress();
        self.scan.scanned_files = progress.scanned_files_count;
        self.scan.is_scanning = progress.is_scanning;

        if self.query.is_empty() && self.scan.is_scanning && self.showing_cached_lineup {
            return;
        }

        let query = self.parser.parse(&self.query);
        let Ok(query_guard) = self.query_tracker.read() else {
            return;
        };
        let results = picker.fuzzy_search(
            &query,
            query_guard.as_ref(),
            FuzzySearchOptions {
                max_threads: 0,
                current_file: None,
                project_path: Some(picker.base_path()),
                combo_boost_score_multiplier: 100,
                min_combo_count: 3,
                pagination: PaginationArgs {
                    offset: 0,
                    limit: PAGE_SIZE,
                },
            },
        );

        self.total_matched = results.total_matched;
        self.total_files = results.total_files;
        let location = results.location;
        self.results = results
            .items
            .iter()
            .map(|item| {
                let relative_path = item.relative_path(picker);
                ResultItem {
                    color: self.color_for_path(&relative_path),
                    absolute_path: item.absolute_path(picker, picker.base_path()),
                    relative_path,
                    location,
                    line_number: None,
                    line_content: None,
                    line_match_ranges: Vec::new(),
                }
            })
            .collect();
        self.showing_cached_lineup = false;

        if self.selected >= self.results.len() {
            self.selected = self.results.len().saturating_sub(1);
        }

        if self.query.is_empty() && !self.scan.is_scanning {
            let _ = save_lineup_cache(&self.root, &self.lineup_cache_path, &self.results);
        }
    }

    fn search_grep(&mut self) {
        let Ok(picker_guard) = self.picker.read() else {
            return;
        };
        let Some(picker) = picker_guard.as_ref() else {
            return;
        };

        let progress = picker.get_scan_progress();
        self.scan.scanned_files = progress.scanned_files_count;
        self.scan.is_scanning = progress.is_scanning;
        self.showing_cached_lineup = false;

        if self.query.trim().is_empty() {
            self.results.clear();
            self.total_matched = 0;
            self.total_files = picker.live_file_count();
            self.selected = 0;
            return;
        }

        let parsed = self.grep_parser.parse(&self.query);
        let results = picker.grep(
            &parsed,
            &GrepSearchOptions {
                max_file_size: 10 * 1024 * 1024,
                max_matches_per_file: 20,
                smart_case: true,
                file_offset: 0,
                page_limit: PAGE_SIZE,
                mode: GrepMode::PlainText,
                time_budget_ms: 50,
                before_context: 0,
                after_context: 0,
                classify_definitions: false,
                trim_whitespace: false,
                abort_signal: None,
            },
        );

        self.total_matched = results.matches.len();
        self.total_files = results.total_files;
        self.results = results
            .matches
            .iter()
            .filter_map(|matched| {
                let file = *results.files.get(matched.file_index)?;
                let relative_path = file.relative_path(picker);
                let col = i32::try_from(matched.col.saturating_add(1)).unwrap_or(i32::MAX);
                let line = i32::try_from(matched.line_number).unwrap_or(i32::MAX);
                Some(ResultItem {
                    color: self.color_for_path(&relative_path),
                    absolute_path: file.absolute_path(picker, picker.base_path()),
                    relative_path,
                    location: Some(Location::Position { line, col }),
                    line_number: Some(matched.line_number),
                    line_content: Some(matched.line_content.clone()),
                    line_match_ranges: matched
                        .match_byte_offsets
                        .iter()
                        .map(|range| (range.0 as usize, range.1 as usize))
                        .collect(),
                })
            })
            .collect();

        if self.selected >= self.results.len() {
            self.selected = self.results.len().saturating_sub(1);
        }
    }

    fn refresh_during_scan(&mut self) {
        if !self.scan.is_scanning || self.last_auto_refresh.elapsed() < Duration::from_millis(250) {
            return;
        }
        let old_path = self.selected_item().map(|item| item.absolute_path.clone());
        self.search();
        self.last_auto_refresh = Instant::now();
        if old_path != self.selected_item().map(|item| item.absolute_path.clone()) {
            self.request_preview();
        }
    }

    fn receive_jj_colors(&mut self) {
        let Ok(colors) = self.jj_rx.try_recv() else {
            return;
        };

        self.jj_colors = colors;
        for idx in 0..self.results.len() {
            let color = self.color_for_path(&self.results[idx].relative_path);
            self.results[idx].color = color;
        }
    }

    fn color_for_path(&self, relative_path: &str) -> FileColor {
        self.jj_colors
            .get(relative_path)
            .copied()
            .unwrap_or(FileColor::Normal)
    }

    fn selected_item(&self) -> Option<&ResultItem> {
        self.results.get(self.selected)
    }

    fn move_selection_up(&mut self) {
        if self.selected > 0 {
            self.selected -= 1;
            self.request_preview();
        }
    }

    fn move_selection_down(&mut self) {
        if self.selected + 1 < self.results.len() {
            self.selected += 1;
            self.request_preview();
        }
    }

    fn request_preview(&mut self) {
        let Some(path) = self.selected_item().map(|item| item.absolute_path.clone()) else {
            if self.preview.path.is_none() {
                return;
            }
            self.preview.path = None;
            self.preview.text = Text::default();
            self.preview.loading = false;
            return;
        };

        if self.preview.path.as_ref() == Some(&path) {
            return;
        }

        let id = self.next_preview_id;
        self.next_preview_id += 1;
        self.preview.request_id = id;
        self.preview.path = Some(path.clone());
        self.preview.text = Text::default();
        self.preview.loading = true;
        let _ = self.preview_tx.send(PreviewRequest { id, path });
    }

    fn receive_preview(&mut self) {
        while let Ok(response) = self.preview_rx.try_recv() {
            if response.id != self.preview.request_id
                || Some(&response.path) != self.preview.path.as_ref()
            {
                continue;
            }
            self.preview.text = response.text;
            self.preview.loading = false;
        }
    }

    fn open_target(&self) -> Option<OpenTarget> {
        self.selected_item().map(|item| OpenTarget {
            query: self.query.clone(),
            path: item.absolute_path.clone(),
            location: item.location,
        })
    }

    fn track_open(&self, target: &OpenTarget) {
        if let Ok(guard) = self.frecency.read()
            && let Some(tracker) = guard.as_ref()
        {
            let _ = tracker.track_access(&target.path);
        }

        if let Ok(mut guard) = self.query_tracker.write()
            && let Some(tracker) = guard.as_mut()
        {
            let _ = tracker.track_query_completion(&target.query, &self.root, &target.path);
        }
    }

    fn render(&self, frame: &mut Frame) {
        let area = frame.area();
        if area.width < SIDE_PREVIEW_MIN_WIDTH {
            self.render_stacked(frame, area);
        } else {
            self.render_side_by_side(frame, area);
        }
    }

    fn render_side_by_side(&self, frame: &mut Frame, area: Rect) {
        let body = Layout::default()
            .direction(Direction::Horizontal)
            .constraints([Constraint::Percentage(48), Constraint::Percentage(52)])
            .split(area);
        let left = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Min(1),
                Constraint::Length(1),
            ])
            .split(body[0]);

        self.render_query(frame, left[0]);
        self.render_results(frame, left[1]);
        self.render_status(frame, left[2]);
        self.render_preview(frame, body[1]);
    }

    fn render_stacked(&self, frame: &mut Frame, area: Rect) {
        let vertical = Layout::default()
            .direction(Direction::Vertical)
            .constraints([
                Constraint::Length(1),
                Constraint::Percentage(46),
                Constraint::Length(1),
                Constraint::Min(8),
            ])
            .split(area);

        self.render_query(frame, vertical[0]);
        self.render_results(frame, vertical[1]);
        self.render_status(frame, vertical[2]);
        self.render_preview(frame, vertical[3]);
    }

    fn render_query(&self, frame: &mut Frame, area: Rect) {
        let text = Line::from(vec![
            Span::styled("> ", Style::default().fg(Color::Cyan)),
            Span::raw(&self.query),
            Span::styled("│", Style::default().fg(Color::Cyan)),
        ]);
        frame.render_widget(Paragraph::new(text), area);
    }

    fn render_results(&self, frame: &mut Frame, area: Rect) {
        let visible_height = area.height as usize;
        let start = self.selected.saturating_sub(visible_height / 2);
        let end = min(start + visible_height.max(1), self.results.len());

        let items: Vec<ListItem> = self.results[start..end]
            .iter()
            .enumerate()
            .map(|(idx, item)| {
                let absolute_idx = start + idx;
                let selected = absolute_idx == self.selected;
                let style = file_style(item.color, selected);
                let prefix = if selected { "▌ " } else { "  " };
                let indicator_style = if selected {
                    Style::default()
                        .fg(Color::Rgb(239, 143, 98))
                        .bg(Color::Rgb(54, 54, 54))
                } else {
                    Style::default()
                };
                let mut spans = vec![Span::styled(prefix, indicator_style)];
                match self.mode {
                    SearchMode::Files => {
                        spans.extend(path_spans(item, &self.query, style, selected))
                    }
                    SearchMode::Grep => spans.extend(grep_spans(item, style, selected)),
                }
                ListItem::new(Line::from(spans))
            })
            .collect();

        frame.render_widget(List::new(items), area);
    }

    fn render_preview(&self, frame: &mut Frame, area: Rect) {
        let title = self
            .selected_item()
            .map(|item| item.relative_path.as_str())
            .unwrap_or("preview");
        let text = if self.preview.loading {
            Text::default()
        } else if self.preview.text.lines.is_empty() {
            Text::from("no preview")
        } else {
            self.preview.text.clone()
        };

        frame.render_widget(
            Paragraph::new(text)
                .block(
                    Block::default()
                        .borders(Borders::ALL)
                        .title(title)
                        .border_style(Style::default().fg(Color::DarkGray))
                        .title_style(Style::default().fg(Color::DarkGray)),
                )
                .wrap(Wrap { trim: false }),
            area,
        );
    }

    fn render_status(&self, frame: &mut Frame, area: Rect) {
        let scan = if self.scan.is_scanning {
            format!("scanning {}", self.scan.scanned_files)
        } else {
            format!("{} files", self.total_files)
        };
        let mode = match self.mode {
            SearchMode::Files => "files",
            SearchMode::Grep => "grep",
        };
        let status = format!(
            "{} | {} | {} shown | {} matched | Ctrl-g: toggle grep | Enter: zed --add | Esc/Ctrl-c: quit",
            mode,
            scan,
            self.results.len(),
            self.total_matched
        );
        frame.render_widget(
            Paragraph::new(status).style(Style::default().fg(Color::DarkGray)),
            area,
        );
    }
}

enum KeyAction {
    Continue,
    Quit,
    Open,
}

fn file_style(color: FileColor, selected: bool) -> Style {
    let fg = match color {
        FileColor::Normal => Color::White,
        FileColor::Blue => Color::Blue,
        FileColor::Green => Color::Green,
        FileColor::Yellow => Color::Yellow,
    };

    let style = Style::default().fg(fg);
    if selected {
        style
            .bg(Color::Rgb(54, 54, 54))
            .add_modifier(Modifier::BOLD)
    } else {
        style
    }
}

fn path_spans<'a>(
    item: &'a ResultItem,
    query: &str,
    file_style: Style,
    selected: bool,
) -> Vec<Span<'a>> {
    let (dir, file) = split_relative_path(&item.relative_path);
    let dir_style = if selected {
        Style::default()
            .fg(Color::Rgb(172, 170, 178))
            .bg(Color::Rgb(54, 54, 54))
    } else {
        Style::default().fg(Color::Rgb(132, 130, 138))
    };

    let mut spans = highlighted_spans(file, query, file_style);
    if !dir.is_empty() {
        spans.push(Span::raw("  "));
        spans.extend(highlighted_spans(dir, query, dir_style));
    }
    spans
}

fn grep_spans<'a>(item: &'a ResultItem, file_style: Style, selected: bool) -> Vec<Span<'a>> {
    let (dir, file) = split_relative_path(&item.relative_path);
    let row_bg = selected.then_some(Color::Rgb(54, 54, 54));
    let dir_style = style_with_optional_bg(
        Style::default()
            .fg(Color::DarkGray)
            .add_modifier(Modifier::ITALIC),
        row_bg,
    );
    let meta_style = style_with_optional_bg(Style::default().fg(Color::DarkGray), row_bg);
    let content_style =
        style_with_optional_bg(Style::default().fg(Color::Rgb(190, 190, 190)), row_bg);

    let mut spans = Vec::new();
    spans.push(Span::styled(file, file_style));
    if !dir.is_empty() {
        spans.push(Span::raw("  "));
        spans.push(Span::styled(dir, dir_style));
    }
    if let Some(line_number) = item.line_number {
        spans.push(Span::styled(format!("  {line_number}: "), meta_style));
    } else {
        spans.push(Span::raw("  "));
    }

    if let Some(line) = item.line_content.as_deref() {
        spans.extend(byte_highlighted_spans(
            line,
            &item.line_match_ranges,
            content_style,
            row_bg,
        ));
    }
    spans
}

fn byte_highlighted_spans<'a>(
    text: &'a str,
    ranges: &[(usize, usize)],
    base_style: Style,
    row_bg: Option<Color>,
) -> Vec<Span<'a>> {
    if ranges.is_empty() {
        return vec![Span::styled(text, base_style)];
    }

    let highlight_style = style_with_optional_bg(
        Style::default()
            .fg(Color::White)
            .bg(Color::Rgb(92, 72, 80))
            .add_modifier(Modifier::BOLD),
        row_bg.or(Some(Color::Rgb(92, 72, 80))),
    );
    let mut spans = Vec::with_capacity(ranges.len() * 2 + 1);
    let mut cursor = 0;

    for &(start, end) in ranges {
        if start >= end || start >= text.len() || end > text.len() {
            continue;
        }
        if !text.is_char_boundary(start) || !text.is_char_boundary(end) {
            continue;
        }
        if cursor < start {
            spans.push(Span::styled(&text[cursor..start], base_style));
        }
        spans.push(Span::styled(&text[start..end], highlight_style));
        cursor = end;
    }

    if cursor < text.len() {
        spans.push(Span::styled(&text[cursor..], base_style));
    }
    spans
}

fn style_with_optional_bg(style: Style, bg: Option<Color>) -> Style {
    match bg {
        Some(bg) => style.bg(bg),
        None => style,
    }
}

fn split_relative_path(path: &str) -> (&str, &str) {
    match path.rsplit_once('/') {
        Some((dir, file)) => (dir, file),
        None => ("", path),
    }
}

fn highlighted_spans<'a>(text: &'a str, query: &str, base_style: Style) -> Vec<Span<'a>> {
    let ranges = highlight_ranges(text, query);
    if ranges.is_empty() {
        return vec![Span::styled(text, base_style)];
    }

    let highlight_style = base_style
        .fg(Color::White)
        .bg(Color::Rgb(92, 72, 80))
        .add_modifier(Modifier::BOLD);
    let mut spans = Vec::with_capacity(ranges.len() * 2 + 1);
    let mut cursor = 0;

    for (start, end) in ranges {
        if cursor < start {
            spans.push(Span::styled(&text[cursor..start], base_style));
        }
        spans.push(Span::styled(&text[start..end], highlight_style));
        cursor = end;
    }

    if cursor < text.len() {
        spans.push(Span::styled(&text[cursor..], base_style));
    }

    spans
}

fn highlight_ranges(text: &str, query: &str) -> Vec<(usize, usize)> {
    if query.trim().is_empty() {
        return Vec::new();
    }

    let lower_text = text.to_lowercase();
    let mut ranges = Vec::new();
    for needle in query.split_whitespace().map(str::to_lowercase) {
        if needle.is_empty() || needle.contains(':') || needle.contains('*') {
            continue;
        }

        let mut offset = 0;
        while let Some(found) = lower_text[offset..].find(&needle) {
            let start = offset + found;
            let end = start + needle.len();
            if text.is_char_boundary(start) && text.is_char_boundary(end) {
                ranges.push((start, end));
            }
            offset = end;
        }
    }

    ranges.sort_unstable();
    let mut merged: Vec<(usize, usize)> = Vec::with_capacity(ranges.len());
    for (start, end) in ranges {
        if let Some((_, last_end)) = merged.last_mut()
            && start <= *last_end
        {
            *last_end = (*last_end).max(end);
            continue;
        }
        merged.push((start, end));
    }
    merged
}

fn setup_terminal() -> Result<Terminal<CrosstermBackend<Stdout>>> {
    enable_raw_mode()?;
    let mut stdout = io::stdout();
    if let Err(error) = execute!(stdout, EnterAlternateScreen) {
        let _ = disable_raw_mode();
        return Err(error.into());
    }
    Terminal::new(CrosstermBackend::new(stdout)).map_err(|error| {
        let _ = disable_raw_mode();
        error.into()
    })
}

fn restore_terminal(terminal: &mut Terminal<CrosstermBackend<Stdout>>) -> Result<()> {
    disable_raw_mode()?;
    execute!(terminal.backend_mut(), LeaveAlternateScreen)?;
    terminal.show_cursor()?;
    Ok(())
}

struct CachePaths {
    frecency: PathBuf,
    history: PathBuf,
    lineup: PathBuf,
}

fn cache_paths(root: &Path) -> Result<CachePaths> {
    let cache_dir = dirs::cache_dir()
        .ok_or_else(|| anyhow!("failed to determine cache directory"))?
        .join("fff-zed");
    std::fs::create_dir_all(&cache_dir).context("failed to create cache directory")?;

    let project_key = blake3_hash_path(root);
    Ok(CachePaths {
        frecency: cache_dir.join(format!("{project_key}-frecency")),
        history: cache_dir.join(format!("{project_key}-history")),
        lineup: cache_dir.join(format!("{project_key}-lineup")),
    })
}

fn load_lineup_cache(root: &Path, path: &Path) -> Result<Vec<ResultItem>> {
    let Ok(contents) = std::fs::read_to_string(path) else {
        return Ok(Vec::new());
    };

    let items = contents
        .lines()
        .filter(|line| !line.is_empty())
        .take(PAGE_SIZE)
        .map(|line| ResultItem {
            relative_path: line.to_owned(),
            absolute_path: root.join(line),
            color: FileColor::Normal,
            location: None,
            line_number: None,
            line_content: None,
            line_match_ranges: Vec::new(),
        })
        .collect();

    Ok(items)
}

fn save_lineup_cache(root: &Path, path: &Path, items: &[ResultItem]) -> Result<()> {
    let mut file = std::fs::File::create(path).context("failed to create lineup cache")?;
    for item in items.iter().take(PAGE_SIZE) {
        let relative = item
            .absolute_path
            .strip_prefix(root)
            .unwrap_or(&item.absolute_path);
        let relative = relative.to_string_lossy();
        if relative.contains('\n') {
            continue;
        }
        writeln!(file, "{relative}").context("failed to write lineup cache")?;
    }
    Ok(())
}

fn blake3_hash_path(path: &Path) -> String {
    let hash = blake3::hash(path.to_string_lossy().as_bytes());
    hash.to_hex()[..16].to_string()
}

fn spawn_preview_worker() -> (Sender<PreviewRequest>, Receiver<PreviewResponse>) {
    let (request_tx, request_rx) = mpsc::channel::<PreviewRequest>();
    let (response_tx, response_rx) = mpsc::channel::<PreviewResponse>();

    std::thread::spawn(move || {
        while let Ok(request) = request_rx.recv() {
            let mut request = request;
            while let Ok(newer) = request_rx.try_recv() {
                request = newer;
            }
            let text = load_preview(&request.path);
            let _ = response_tx.send(PreviewResponse {
                id: request.id,
                path: request.path,
                text,
            });
        }
    });

    (request_tx, response_rx)
}

fn spawn_jj_status_worker(root: PathBuf) -> Receiver<HashMap<String, FileColor>> {
    let (tx, rx) = mpsc::channel();
    std::thread::spawn(move || {
        let colors = load_jj_colors(&root);
        let _ = tx.send(colors);
    });
    rx
}

fn load_jj_colors(root: &Path) -> HashMap<String, FileColor> {
    let mut colors = HashMap::new();

    if let Ok(output) = jj_diff(
        root,
        &[
            "diff",
            "-r",
            "@",
            "-T",
            "status ++ \":\" ++ path.display() ++ \"\\n\"",
        ],
    ) {
        for line in output.lines() {
            if let Some((_, path)) = line.split_once(':') {
                colors.insert(path.to_owned(), FileColor::Blue);
            }
        }
    }

    if let Ok(output) = jj_diff(
        root,
        &[
            "diff",
            "--from",
            "main",
            "--to",
            "@",
            "-T",
            "status ++ \":\" ++ path.display() ++ \"\\n\"",
        ],
    ) {
        for line in output.lines() {
            let Some((status, path)) = line.split_once(':') else {
                continue;
            };
            colors.entry(path.to_owned()).or_insert_with(|| {
                if status == "added" {
                    FileColor::Green
                } else {
                    FileColor::Yellow
                }
            });
        }
    }

    colors
}

fn jj_diff(root: &Path, args: &[&str]) -> Result<String> {
    let output = Command::new("jj")
        .args(args)
        .current_dir(root)
        .output()
        .context("failed to run jj")?;

    if !output.status.success() {
        return Err(anyhow!("jj exited with status {}", output.status));
    }

    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

fn load_preview(path: &Path) -> Text<'static> {
    let output = Command::new("bat")
        .arg("--color=always")
        .arg("--style=numbers")
        .arg("--paging=never")
        .arg(format!("--line-range=:{}", PREVIEW_LINES))
        .arg(path)
        .output();

    match output {
        Ok(output) if output.status.success() => output
            .stdout
            .into_text()
            .unwrap_or_else(|error| Text::from(format!("failed to parse bat colors: {error}"))),
        Ok(output) => {
            let stderr = String::from_utf8_lossy(&output.stderr);
            Text::from(format!("bat failed: {}", stderr.trim()))
        }
        Err(error) => Text::from(format!("bat unavailable: {error}")),
    }
}

fn open_in_zed(target: &OpenTarget) -> Result<()> {
    let path = path_with_location(&target.path, target.location);
    let status = Command::new("zed")
        .arg("--add")
        .arg(path)
        .status()
        .context("failed to launch zed")?;

    if !status.success() {
        return Err(anyhow!("zed exited with status {status}"));
    }
    Ok(())
}

fn path_with_location(path: &Path, location: Option<Location>) -> String {
    let path = path.to_string_lossy();
    match location {
        Some(Location::Line(line)) => format!("{path}:{line}"),
        Some(Location::Position { line, col }) => format!("{path}:{line}:{col}"),
        Some(Location::Range { start, .. }) => format!("{path}:{}:{}", start.0, start.1),
        None => path.into_owned(),
    }
}
