//! Attach discovery is separate from ordinary process/run listings: callers
//! must see incomplete sources, and inventory probes must not open attachments.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::Duration;

use futures_util::{StreamExt as _, stream};
use needy_api_client::proto::v1::ListProcessesRequest;
use needy_api_server::control::{ControlError, Runners, TerminalInfo, TerminalIssue, TerminalList, TerminalTarget};
use needy_api_server::protocol::domain;
use needy_core::types::{ActorState, Origin, RunState};

use crate::pool::Instance;
use crate::run::Run;

use crate::Daemon;

struct Source {
  label: String,
  instance: Arc<Instance>,
  actor: Option<Arc<Run>>,
  run_filter: String,
}

impl Daemon {
  pub(super) async fn discover_terminals(&self) -> Result<TerminalList, ControlError> {
    let mut list = TerminalList::default();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(4);
    let collected = {
      let work = self.collect_terminals(&mut list, deadline);
      tokio::select! {
        () = self.cancel.cancelled() => return Err(ControlError::Unavailable("control is shutting down".into())),
        result = tokio::time::timeout_at(deadline, work) => result,
      }
    };
    match collected {
      Ok(result) => result?,
      Err(_) => list.issues.push(TerminalIssue {
        source: "control inventory".into(),
        message: "inventory deadline exceeded; some sources remain unchecked".into(),
      }),
    }
    list.terminals.sort_by(|a, b| {
      b.process
        .last_activity_ms
        .max(b.process.started_ms)
        .cmp(&a.process.last_activity_ms.max(a.process.started_ms))
        .then_with(|| a.process.process.cmp(&b.process.process))
    });
    Ok(list)
  }

  async fn collect_terminals(&self, list: &mut TerminalList, deadline: tokio::time::Instant) -> Result<(), ControlError> {
    let runs = self.runs.live();
    let mut instances = vec![(self.local.clone(), String::new())];
    instances.extend(self.pool.instances().await.into_iter().map(|instance| (instance, String::new())));
    for run in &runs {
      for instance in run.executors().into_values() {
        // Private invocation holders are reachable only through their bound run.
        let private = if let Some(runner) = instance.on_runner() {
          self.state.client_execution(runner).await.map_err(|e| ControlError::Internal(e.to_string()))?.is_some()
        } else {
          false
        };
        instances.push((
          instance,
          if private {
            run.id.clone()
          } else {
            String::new()
          },
        ));
      }
    }
    for runner in Runners::runners(self).await? {
      if runner.status == needy_api_server::control::RunnerStatus::Removed
        || runner.expires_ms.is_some_and(|expires| expires <= needy_common::time::now_ms())
      {
        continue;
      }
      if runner.capabilities.executor.is_empty() && !runner.capabilities.actor.is_empty() {
        continue;
      }
      if self.links.get(&runner.name).is_none() {
        list.issues.push(TerminalIssue {
          source: format!("runner {}", runner.name),
          message: "not connected".into(),
        });
      } else {
        instances.push((Instance::runner(&runner.name, &self.links), String::new()));
      }
    }
    let mut sources = Vec::new();
    let mut asked = HashSet::new();
    for (instance, run_filter) in instances {
      let key = (instance.handle.driver, instance.handle.id.clone(), run_filter.clone());
      if !asked.insert(key) {
        continue;
      }
      let label = match instance.on_runner() {
        Some(runner) => format!("runner {runner}"),
        None => format!("executor {} ({})", instance.name, instance.handle.id),
      };
      if instance.handle.driver == "endpoint" {
        // TODO(endpoint-exec-hold): see the approved terminal-resume design;
        // owner-approved hold/attach support is required before discovery.
        list.issues.push(TerminalIssue {
          source: label,
          message: "endpoint does not support terminal attachment".into(),
        });
        continue;
      }
      sources.push(Source {
        label,
        instance,
        actor: None,
        run_filter,
      });
    }
    for run in runs {
      if run.state.get() != RunState::Running || run.tty.is_none() || run.actor.get() != Some(ActorState::Ready) {
        continue;
      }
      if let Some(instance) = run.terminal.get().or_else(|| run.bridged_terminal.get()) {
        sources.push(Source {
          label: format!("actor {}", run.id),
          instance: instance.clone(),
          actor: Some(run),
          run_filter: String::new(),
        });
      }
    }
    // TODO(image-edit-resume): edit sessions require their initiating client's
    // commit/finalization ownership; reopen only with an approved edit lifecycle.
    for source in &sources {
      list.issues.push(TerminalIssue {
        source: source.label.clone(),
        message: "inventory deadline exceeded".into(),
      });
    }
    let mut requests = stream::iter(sources)
      .map(|source| async move {
        let result = tokio::time::timeout(
          Duration::from_secs(2),
          source.instance.handle.executor.list_processes(ListProcessesRequest {
            run_id: source.run_filter.clone(),
            ..Default::default()
          }),
        )
        .await;
        (source, result)
      })
      .buffer_unordered(8);
    let mut seen = HashSet::new();
    loop {
      let next = tokio::select! {
        () = self.cancel.cancelled() => return Err(ControlError::Unavailable("control is shutting down".into())),
        next = tokio::time::timeout_at(deadline, requests.next()) => next,
      };
      let (source, result) = match next {
        Ok(Some(result)) => result,
        Ok(None) => break,
        Err(_) => break,
      };
      let processes = match result {
        Ok(Ok(listed)) => listed.processes,
        error => {
          let message = match error {
            Ok(Err(error)) => error.message().to_string(),
            Err(_) => "inventory timed out".into(),
            Ok(Ok(_)) => unreachable!(),
          };
          if let Some(issue) =
            list.issues.iter_mut().find(|issue| issue.source == source.label && issue.message == "inventory deadline exceeded")
          {
            issue.message = message;
          }
          continue;
        }
      };
      // This is the same driving-program selection as run attach. Additional
      // actor-local user programs, when present, retain process-ID attachment.
      let driving = source.actor.as_ref().and_then(|_| processes.iter().find(|p| p.tty)).map(|p| p.process_id.clone());
      for p in processes {
        if tokio::time::Instant::now() >= deadline {
          return Ok(());
        }
        if !p.running || !p.tty || p.attachable == Some(false) {
          continue;
        }
        let mut p = domain::process_info(p);
        if let Some(run) = &source.actor {
          p.run = run.id.clone();
        }
        let known = self.sighted(&p.process, &source.instance, p.origin, (!p.run.is_empty()).then(|| p.run.clone())).await;
        if matches!(known.origin, Some(Origin::Files | Origin::Fs | Origin::ActorMount)) {
          continue;
        }
        // Sighting preserves real ownership when two instances list one host.
        if !seen.insert(p.process.clone()) {
          continue;
        }
        p.executor = known.name;
        p.origin = known.origin;
        let run = self.runs.exact(&p.run);
        let runner = source
          .actor
          .as_ref()
          .and_then(|run| needy_common::sync::lock(&run.actor_runner).clone())
          .or_else(|| source.instance.on_runner().map(str::to_owned))
          .unwrap_or_default();
        let target = if driving.as_deref() == Some(&p.process) {
          TerminalTarget::Run(p.run.clone())
        } else {
          TerminalTarget::Process(p.process.clone())
        };
        list.terminals.push(TerminalInfo {
          target,
          process: p,
          runner,
          name: run.as_ref().map(|r| r.name.clone()).unwrap_or_default(),
          profile: run.as_ref().map(|r| r.profile_name.clone()).unwrap_or_default(),
        });
      }
      list.issues.retain(|issue| !(issue.source == source.label && issue.message == "inventory deadline exceeded"));
    }
    Ok(())
  }
}

#[cfg(test)]
#[path = "terminals_test.rs"]
mod tests;
