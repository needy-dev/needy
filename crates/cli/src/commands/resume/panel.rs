use std::io::{self, Write as _};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Once};
use std::time::Duration;

use anyhow::Result;
use crossterm::{cursor, event, execute, queue, style, terminal};
use event::{Event, KeyCode, KeyEventKind, KeyModifiers};
use futures_util::StreamExt as _;
use needy_api_client::proto::v1::terminal_info::Target;
use unicode_width::UnicodeWidthChar as _;

use super::discovery::{self, Source};
use super::model::{self, Model};

static ACTIVE: AtomicBool = AtomicBool::new(false);

struct Terminal;

impl Terminal {
  fn enter() -> io::Result<Self> {
    terminal::enable_raw_mode()?;
    ACTIVE.store(true, Ordering::SeqCst);
    static HOOK: Once = Once::new();
    HOOK.call_once(|| {
      let previous = std::panic::take_hook();
      std::panic::set_hook(Box::new(move |info| {
        restore();
        previous(info);
      }));
    });
    let guard = Self;
    execute!(io::stdout(), terminal::EnterAlternateScreen, event::EnableBracketedPaste, cursor::Hide)?;
    Ok(guard)
  }
}

fn restore() {
  if ACTIVE.swap(false, Ordering::SeqCst) {
    // Best effort: a closed terminal cannot be repaired, but raw mode must
    // still be released even if writing the screen restoration fails.
    let _ = execute!(
      io::stdout(),
      style::ResetColor,
      style::SetAttribute(style::Attribute::Reset),
      event::DisableBracketedPaste,
      cursor::Show,
      terminal::LeaveAlternateScreen
    );
    let _ = terminal::disable_raw_mode();
  }
}

impl Drop for Terminal {
  fn drop(&mut self) {
    restore();
  }
}

#[derive(Default)]
struct Status {
  loaded: bool,
  failed: bool,
  count: usize,
  issues: Vec<String>,
  selection: Option<Arc<crate::connection::Resolved>>,
}

/// Clip by terminal cells, removing control characters from all remote data.
fn clip(text: &str, width: usize) -> String {
  let mut columns = 0;
  text
    .chars()
    .filter(|c| !c.is_control())
    .take_while(|c| {
      columns += c.width().unwrap_or(0);
      columns <= width
    })
    .collect()
}

fn line(out: &mut io::Stdout, row: u16, width: u16, text: &str) -> io::Result<()> {
  queue!(out, cursor::MoveTo(0, row), style::Print(clip(text, width.saturating_sub(1) as usize)))
}

fn source_lines(sources: &[Source], statuses: &[Status], scanning: bool) -> Vec<String> {
  sources
    .iter()
    .zip(statuses)
    .flat_map(|(source, status)| {
      let state = if !status.loaded {
        "scanning".into()
      } else if status.failed {
        "unavailable".into()
      } else {
        format!("{} terminals{}", status.count, if scanning { " (refreshing)" } else { "" })
      };
      std::iter::once(format!("{}: {state}", source.label)).chain(status.issues.iter().map(|issue| format!("  {issue}"))).collect::<Vec<_>>()
    })
    .collect()
}

/// Source diagnostics can be longer than a row; wrapping keeps remediation
/// available in the scrollable source view instead of silently clipping it.
fn wrap(text: &str, width: usize) -> Vec<String> {
  let mut lines = Vec::new();
  let mut current = String::new();
  let mut columns = 0;
  for c in text.chars().filter(|c| !c.is_control()) {
    let next = c.width().unwrap_or(0);
    if columns + next > width && !current.is_empty() {
      lines.push(std::mem::take(&mut current));
      columns = 0;
    }
    current.push(c);
    columns += next;
  }
  if !current.is_empty() {
    lines.push(current);
  }
  lines
}

struct View {
  sources: bool,
  offset: usize,
  source_offset: usize,
  message: Option<String>,
}

fn draw(model: &Model, sources: &[Source], statuses: &[Status], scanning: bool, view: &mut View) -> io::Result<()> {
  let (cols, rows) = terminal::size()?;
  let mut out = io::stdout();
  queue!(out, cursor::MoveTo(0, 0), terminal::Clear(terminal::ClearType::All))?;
  if cols < 40 || rows < 10 {
    line(&mut out, 0, cols, "Enlarge terminal to at least 40 x 10.")?;
    if rows > 1 {
      line(&mut out, 1, cols, "Esc / Ctrl-C to leave; terminals keep running.")?;
    }
    return out.flush();
  }
  let filtered = model.filtered();
  let loaded = statuses.iter().filter(|s| s.loaded).count();
  line(
    &mut out,
    0,
    cols,
    &format!(
      "Resume a terminal    {} terminals · {loaded}/{} sources{}",
      filtered.len(),
      sources.len(),
      if scanning { " · scanning" } else { "" }
    ),
  )?;
  line(
    &mut out,
    2,
    cols,
    &format!(
      "› {}",
      if model.query.is_empty() {
        "Search titles, sources or IDs"
      } else {
        &model.query
      }
    ),
  )?;
  if view.sources {
    let lines: Vec<_> = source_lines(sources, statuses, scanning).iter().flat_map(|text| wrap(text, usize::from(cols - 1))).collect();
    let visible = usize::from(rows - 8);
    view.source_offset = view.source_offset.min(lines.len().saturating_sub(visible));
    for (index, text) in lines.iter().skip(view.source_offset).take(visible).enumerate() {
      line(&mut out, 4 + index as u16, cols, text)?;
    }
  } else if filtered.is_empty() {
    let message = if sources.is_empty() {
      "No running local control or saved remote contexts."
    } else if statuses.iter().all(|s| s.failed) {
      "No sources could be reached. Tab to inspect sources."
    } else if loaded == 0 && scanning {
      "Fetching attachable terminals…"
    } else if !model.query.is_empty() {
      "No terminals match your search."
    } else {
      "No attachable terminals on the available sources."
    };
    line(&mut out, 5, cols, message)?;
  } else {
    let visible = usize::from((rows - 8) / 2).max(1);
    if let Some(at) = filtered.iter().position(|entry| entry.key() == model.selected) {
      if at < view.offset {
        view.offset = at;
      }
      if at >= view.offset + visible {
        view.offset = at + 1 - visible;
      }
    }
    view.offset = view.offset.min(filtered.len().saturating_sub(visible));
    for (index, entry) in filtered.iter().skip(view.offset).take(visible).enumerate() {
      let selected = entry.key() == model.selected;
      let process = entry.terminal.process.as_ref().expect("model admits metadata-bearing entries");
      let row = 4 + index as u16 * 2;
      if selected {
        queue!(out, style::SetAttribute(style::Attribute::Reverse))?;
      }
      let status_badge = model::status_label(process).map(|label| format!("[{label}] ")).unwrap_or_default();
      line(&mut out, row, cols, &format!("{} {status_badge}{}", if selected { "›" } else { " " }, model::title(&entry.terminal)))?;
      queue!(out, style::SetAttribute(style::Attribute::Reset))?;
      let runner = if entry.terminal.runner.is_empty() {
        "local"
      } else {
        &entry.terminal.runner
      };
      let kind = if matches!(entry.terminal.target, Some(Target::RunId(_))) {
        "run"
      } else {
        "process"
      };
      let target_id = match &entry.terminal.target {
        Some(Target::RunId(id) | Target::ProcessId(id)) => id,
        None => &process.process_id,
      };
      let fallback = if process.title.as_deref().is_none_or(|s| s.trim().is_empty()) {
        " · fallback title"
      } else {
        ""
      };
      line(
        &mut out,
        row + 1,
        cols,
        &format!(
          "    {} / {runner} · {kind} {} · {}{fallback}",
          entry.context,
          target_id,
          crate::output::ago(process.last_activity_ms.max(process.started_at_ms))
        ),
      )?;
    }
  }
  let issues = statuses.iter().map(|s| s.issues.len()).sum::<usize>();
  let status = view
    .message
    .clone()
    .or_else(|| {
      statuses.iter().zip(sources).find_map(|(status, source)| status.issues.first().map(|issue| format!("{}: {issue}", source.label)))
    })
    .unwrap_or_else(|| {
      if scanning {
        "Fetching sources; results appear as they arrive.".into()
      } else {
        "Refreshes every 5s. Terminals keep running when you leave.".into()
      }
    });
  line(&mut out, rows - 3, cols, &status)?;
  line(&mut out, rows - 2, cols, &format!("↑ ↓ select  Enter attach  Tab sources ({issues} issues)"))?;
  line(&mut out, rows - 1, cols, "Type to search  Ctrl-R refresh  Esc back/quit  Ctrl-C quit")?;
  out.flush()
}

pub(super) type Stopped = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

pub(super) fn stop_signals() -> io::Result<Stopped> {
  #[cfg(unix)]
  {
    use tokio::signal::unix::{SignalKind, signal};
    let mut int = signal(SignalKind::interrupt())?;
    let mut term = signal(SignalKind::terminate())?;
    let mut hup = signal(SignalKind::hangup())?;
    Ok(Box::pin(async move {
      tokio::select! { _ = int.recv() => {}, _ = term.recv() => {}, _ = hup.recv() => {} }
    }))
  }
  #[cfg(not(unix))]
  Ok(Box::pin(async {
    let _ = tokio::signal::ctrl_c().await;
  }))
}

pub(super) async fn pick(
  sources: &[Source],
  model: &mut Model,
  runs_only: bool,
  message: Option<String>,
  stopped: &mut Stopped,
) -> Result<Option<(Arc<crate::connection::Resolved>, Target)>> {
  let _terminal = Terminal::enter()?;
  let mut view = View {
    sources: false,
    offset: 0,
    source_offset: 0,
    message,
  };
  let mut statuses: Vec<Status> = sources.iter().map(|_| Status::default()).collect();
  let mut updates = discovery::scan(sources);
  let mut scanning = true;
  let mut refresh = tokio::time::Instant::now() + Duration::from_secs(5);
  let mut tick = tokio::time::interval(Duration::from_millis(50));
  let mut dirty = true;
  let mut drawn = tokio::time::Instant::now();
  loop {
    if dirty {
      draw(model, sources, &statuses, scanning, &mut view)?;
      dirty = false;
      drawn = tokio::time::Instant::now();
    }
    tokio::select! {
      () = stopped.as_mut() => return Ok(None),
      update = updates.next(), if scanning => {
        match update {
          Some((index, result)) => {
            let status = &mut statuses[index];
            status.loaded = true;
            match result {
              Ok(inventory) => {
                status.selection = Some(inventory.selection);
                let mut result = inventory.response;
                if runs_only { result.terminals.retain(|t| matches!(t.target, Some(Target::RunId(_)))); }
                status.failed = false;
                status.count = result.terminals.len();
                status.issues = result.issues.into_iter().map(|i| format!("{}: {}", i.source, i.message)).collect();
                model.replace(index, &sources[index].label, result.terminals);
              }
              Err(error) => {
                status.failed = true; status.count = 0; status.issues = vec![error]; status.selection = None;
                model.replace(index, &sources[index].label, vec![]);
              }
            }
          }
          None => { scanning = false; refresh = tokio::time::Instant::now() + Duration::from_secs(5); }
        }
        dirty = true;
      }
      _ = tick.tick() => {
        if !scanning && tokio::time::Instant::now() >= refresh { updates = discovery::scan(sources); scanning = true; dirty = true; }
        // Polling synchronously with a zero timeout keeps all terminal reads
        // scoped to this picker; no background event reader competes with relay.
        for _ in 0..64 {
          if !event::poll(Duration::ZERO)? { break; }
          match event::read()? {
            Event::Key(key) if key.kind != KeyEventKind::Release => {
              dirty = true;
              match key.code {
                KeyCode::Char('c') if key.modifiers.contains(KeyModifiers::CONTROL) => return Ok(None),
                KeyCode::Char('r') if key.modifiers.contains(KeyModifiers::CONTROL) => {
                  updates = discovery::scan(sources); scanning = true; view.message = None;
                }
                KeyCode::Esc if view.sources => view.sources = false,
                KeyCode::Esc if !model.query.is_empty() => model.set_query(String::new()),
                KeyCode::Esc => return Ok(None),
                KeyCode::Tab => view.sources = !view.sources,
                KeyCode::Up if view.sources => view.source_offset = view.source_offset.saturating_sub(1),
                KeyCode::Down if view.sources => view.source_offset += 1,
                KeyCode::Up => model.move_selection(false),
                KeyCode::Down => model.move_selection(true),
                KeyCode::Enter if !view.sources => {
                  let (cols, rows) = terminal::size()?;
                  if cols < 40 || rows < 10 { continue; }
                  if let Some(entry) = model.current() && let Some(selection) = &statuses[entry.source].selection {
                    return Ok(Some((selection.clone(), entry.terminal.target.clone().unwrap())));
                  }
                  view.message = Some("Choose an available terminal; the previous selection may have ended.".into());
                }
                KeyCode::Backspace => { let mut query = model.query.clone(); query.pop(); model.set_query(query); }
                KeyCode::Char(c) if !key.modifiers.intersects(KeyModifiers::CONTROL | KeyModifiers::ALT | KeyModifiers::SUPER) && model.query.chars().count() < 512 => {
                  let mut query = model.query.clone(); query.push(c); model.set_query(query);
                }
                _ => {}
              }
            }
            Event::Paste(text) => {
              let query = model.query.chars().chain(text.chars().filter(|c| !c.is_control())).take(512).collect();
              model.set_query(query); dirty = true;
            }
            Event::Resize(_, _) => dirty = true,
            _ => {}
          }
        }
        dirty |= drawn.elapsed() >= Duration::from_secs(1);
      }
    }
  }
}

#[cfg(test)]
mod tests {
  use super::clip;

  #[test]
  fn remote_display_text_cannot_inject_controls_or_overflow_wide_cells() {
    assert_eq!(clip("ab\x1b[2J\n中文", 8), "ab[2J中");
    assert_eq!(clip("中文界", 4), "中文");
  }
}
