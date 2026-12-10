use needy_api_client::proto::v1::{TerminalInfo, terminal_info::Target};

#[derive(Clone, Debug, PartialEq, Eq)]
pub(super) struct Key(pub usize, pub Target);

pub(super) struct Entry {
  pub source: usize,
  pub context: String,
  pub terminal: TerminalInfo,
}

impl Entry {
  pub fn key(&self) -> Option<Key> {
    Some(Key(self.source, self.terminal.target.clone()?))
  }
}

#[derive(Default)]
pub(super) struct Model {
  pub query: String,
  pub selected: Option<Key>,
  entries: Vec<Entry>,
}

impl Model {
  pub fn replace(&mut self, source: usize, context: &str, terminals: Vec<TerminalInfo>) {
    self.entries.retain(|entry| entry.source != source);
    self.entries.extend(terminals.into_iter().filter(|t| t.process.is_some() && t.target.is_some()).map(|terminal| Entry {
      source,
      context: context.into(),
      terminal,
    }));
    // Keep a disappeared selection as a tombstone. Enter must not switch to
    // another row merely because an inventory refresh removed its old target.
    if self.selected.is_none() {
      self.selected = self.filtered().first().and_then(|entry| entry.key());
    }
  }

  pub fn filtered(&self) -> Vec<&Entry> {
    let query = self.query.to_lowercase();
    let terms: Vec<_> = query.split_whitespace().collect();
    let mut entries: Vec<_> = self
      .entries
      .iter()
      .filter(|entry| {
        let terminal = &entry.terminal;
        let Some(process) = terminal.process.as_ref() else {
          return false;
        };
        let target = match &terminal.target {
          Some(Target::RunId(id) | Target::ProcessId(id)) => id.as_str(),
          None => "",
        };
        let text = format!(
          "{} {} {} {} {} {} {} {}",
          entry.context,
          terminal.runner,
          terminal.profile,
          terminal.name,
          process.executor,
          process.process_id,
          process.title.as_deref().unwrap_or_default(),
          process.argv.join(" ")
        ) + " "
          + &process.run_id
          + " "
          + target;
        let text = text.to_lowercase();
        terms.iter().all(|term| text.contains(term))
      })
      .collect();
    entries.sort_by(|a, b| {
      let activity = |entry: &Entry| entry.terminal.process.as_ref().map(|p| p.last_activity_ms.max(p.started_at_ms)).unwrap_or_default();
      activity(b)
        .cmp(&activity(a))
        .then_with(|| a.source.cmp(&b.source))
        .then_with(|| a.terminal.process.as_ref().unwrap().process_id.cmp(&b.terminal.process.as_ref().unwrap().process_id))
    });
    entries
  }

  pub fn set_query(&mut self, query: String) {
    self.query = query;
    if self.current().is_none() {
      self.selected = self.filtered().first().and_then(|entry| entry.key());
    }
  }

  pub fn current(&self) -> Option<&Entry> {
    self.filtered().into_iter().find(|entry| entry.key() == self.selected)
  }

  pub fn move_selection(&mut self, down: bool) {
    let filtered = self.filtered();
    let at = filtered.iter().position(|entry| entry.key() == self.selected);
    let next = match at {
      Some(at) if down => at.saturating_add(1).min(filtered.len().saturating_sub(1)),
      Some(at) => at.saturating_sub(1),
      None if down => 0,
      None => filtered.len().saturating_sub(1),
    };
    self.selected = filtered.get(next).and_then(|entry| entry.key());
  }
}

pub(super) fn title(terminal: &TerminalInfo) -> String {
  // TODO: Distinguish fallback categories and hide actor wrapper argv when an
  // owner-approved title UX slice defines their presentation; attachment IDs
  // and explicit fallback labeling already keep discovery unambiguous.
  let Some(process) = terminal.process.as_ref() else {
    return String::new();
  };
  if let Some(title) = process.title.as_deref().filter(|s| !s.trim().is_empty()) {
    title.into()
  } else if !terminal.name.is_empty() && terminal.name != process.run_id {
    terminal.name.clone()
  } else if !process.argv.is_empty() {
    process.argv.join(" ")
  } else {
    process.process_id.clone()
  }
}

#[cfg(test)]
mod tests {
  use super::*;
  use needy_api_client::proto::v1::ProcessInfo;

  fn terminal(id: &str, title: &str, active: i64) -> TerminalInfo {
    TerminalInfo {
      target: Some(Target::ProcessId(id.into())),
      process: Some(ProcessInfo {
        process_id: id.into(),
        title: Some(title.into()),
        last_activity_ms: active,
        running: true,
        tty: true,
        ..Default::default()
      }),
      runner: "runner-a".into(),
      ..Default::default()
    }
  }

  #[test]
  fn search_and_recent_activity_select_the_matching_terminal() {
    let mut model = Model::default();
    model.replace(
      0,
      "control-a",
      vec![
        terminal("old", "Review files", 1),
        terminal("new", "Review resize", 10),
      ],
    );
    assert_eq!(model.filtered()[0].terminal.process.as_ref().unwrap().process_id, "new");
    model.set_query("RESIZE".into());
    assert_eq!(model.filtered().len(), 1);
    assert_eq!(model.current().unwrap().terminal.process.as_ref().unwrap().process_id, "new");
    model.set_query("no match".into());
    assert!(model.filtered().is_empty());
    assert!(model.current().is_none());
  }

  #[test]
  fn refresh_keeps_identity_and_never_retargets_a_missing_selection() {
    let mut model = Model::default();
    model.replace(0, "control-a", vec![terminal("same", "Review", 1)]);
    model.replace(1, "control-b", vec![terminal("same", "Review", 10)]);
    model.selected = Some(Key(0, Target::ProcessId("same".into())));
    model.replace(0, "control-a", vec![terminal("same", "Renamed", 20)]);
    assert_eq!(model.current().unwrap().source, 0);
    model.replace(0, "control-a", vec![]);
    assert_eq!(model.filtered().len(), 1);
    assert!(model.current().is_none(), "the other context must not take over Enter");
  }

  #[test]
  fn a_named_run_can_be_found_by_its_attachment_id() {
    let mut model = Model::default();
    let mut run = terminal("actor-process", "review", 1);
    run.target = Some(Target::RunId("run-123".into()));
    run.name = "my-review".into();
    run.process.as_mut().unwrap().run_id = "run-123".into();
    model.replace(0, "control-a", vec![run]);
    model.set_query("run-123".into());
    assert!(model.current().is_some(), "search must use the attach ID, even with an explicit name");
  }
}
