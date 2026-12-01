//! Routing: the exec domain's adapter. It runs a run's `exec.decide` chain
//! (`needy_core::intercept::exec::Chain`: rules, then chaos) for a command,
//! applies the decision (where the command runs) and rewrites it through the
//! executor's path map.

use std::collections::{BTreeMap, HashMap};
use std::sync::Arc;

use needy_api_server::control::{ControlError, ExecFault, ExecSpec, Route, Target};
use needy_core::event::{Event, ExecDecide};
use needy_core::intercept::exec::{Chain, Decision, ExecContext};
use needy_core::types::{Fired, Origin, Outcome, Placement};

use crate::pool::Instance;
use crate::run::Run;

/// Runs the `exec.decide` chain for one command of `run`: rules, then
/// chaos. A command placed on `executor` explicitly skips the rules. Each
/// injected fault is recorded, and its delay waited out here, before the
/// command runs or the fault's exit, signal or hang ends it. The chain's
/// latency, without the delays, is the `exec.decide` timing.
async fn decide(run: &Run, ctx: &ExecContext, executor: Option<&str>) -> Decision {
  let started = std::time::Instant::now();
  let decision = Chain::new(&run.profile, &run.injector, executor).decide(ctx);
  run.trace.time("exec.decide", started.elapsed());
  for fired in &decision.fired {
    run.emit(&Event::FaultInjected(fired.clone()));
    if let Some(delay) = fired.effect.delay {
      tokio::time::sleep(delay).await;
    }
  }
  decision
}

/// How the fault `fired` ends a command in place of running it.
pub fn exec_fault(fired: &Fired) -> ExecFault {
  ExecFault {
    name: fired.name.clone(),
    exit: fired.effect.exit,
    signal: fired.effect.signal.clone(),
    hang: fired.effect.hang,
    stderr: fired.effect.stderr.clone().unwrap_or_default(),
  }
}

/// Where [`place`] puts a command of a run.
pub enum Placed {
  /// It runs on this instance.
  Run(Arc<Instance>),
  /// A chaos fault ends it in place of running it.
  Fault(ExecFault),
}

/// Records an `exec.decide` event and returns it; `outcome` is where the
/// command really runs, which for a command from the CLI may differ from
/// the rules'.
fn record(run: &Run, ctx: &ExecContext, decision: &Decision, origin: Origin, outcome: Outcome) -> Event {
  let event = Event::ExecDecide(ExecDecide {
    argv: ctx.argv.clone(),
    effective: decision.effective.clone(),
    origin,
    outcome,
    rules: decision.matched.clone(),
  });
  run.emit(&event);
  event
}

/// Routes a command the actor's proxy asks about.
pub async fn route(run: &Run, ctx: ExecContext) -> Route {
  let decision = decide(run, &ctx, None).await;
  // A refusal is what the proxy prints, worded like `needy exec`'s.
  let (target, instance) = match &decision.outcome {
    Outcome::Run(Placement::Actor) => (Target::Actor, None),
    Outcome::Run(Placement::Executor(name)) => (Target::Executor(name.clone()), run.executor(name)),
    Outcome::Deny(message) => (Target::Refused(format!("denied: {message}")), None),
    Outcome::Fault(name) => match decision.fault() {
      Some(fired) => (Target::Fault(exec_fault(fired)), None),
      None => (Target::Refused(format!("fault {name} has no effect")), None),
    },
  };
  let command = match executor_command(run, instance.as_deref(), &decision) {
    Ok(command) => command,
    Err(message) => {
      record(run, &ctx, &decision, Origin::ActorProxy, Outcome::Deny(message.clone()));
      return Route {
        target: Target::Refused(message),
        argv: decision.argv,
        cwd: decision.cwd,
        env: HashMap::new(),
        clear_env: false,
        search_path_if_missing: false,
      };
    }
  };
  record(run, &ctx, &decision, Origin::ActorProxy, decision.outcome.clone());
  Route {
    target,
    argv: command.argv,
    env: changed_env(&decision, &ctx.env),
    clear_env: decision.clear_env,
    cwd: command.cwd,
    search_path_if_missing: command.search_path_if_missing,
  }
}

/// Places an exec of `run`: runs the `exec.decide` chain unless the
/// command comes from the actor (the proxy decided already; a mount is not
/// a command), rewrites `spec` and returns the instance it runs on, or the
/// fault that ends it, with the events of the decision. A refusal carries
/// those events.
pub async fn place(run: &Run, spec: &mut ExecSpec) -> Result<(Placed, Vec<Event>), ControlError> {
  let origin = spec.origin;
  let explicit = (!spec.executor.is_empty()).then(|| spec.executor.clone());
  let decision = match origin {
    Origin::ActorProxy | Origin::ActorMount => None,
    Origin::Cli | Origin::Fs | Origin::Files => {
      let ctx = context(spec);
      Some((decide(run, &ctx, explicit.as_deref()).await, ctx))
    }
  };
  let mut events: Vec<Event> = decision.iter().flat_map(|(d, _)| d.fired.iter().cloned().map(Event::FaultInjected)).collect();
  if let Some((decision, ctx)) = &decision {
    if let Some(fired) = decision.fault() {
      if explicit.is_none() {
        events.push(record(run, ctx, decision, origin, decision.outcome.clone()));
      }
      return Ok((Placed::Fault(exec_fault(fired)), events));
    }
    let refusal = match &decision.outcome {
      Outcome::Deny(message) => Some(format!("denied: {message}")),
      Outcome::Fault(name) => Some(format!("fault {name} has no effect")),
      Outcome::Run(_) => None,
    };
    if let Some(message) = refusal {
      if explicit.is_none() {
        events.push(record(run, ctx, decision, origin, decision.outcome.clone()));
      }
      let reason = match &decision.outcome {
        Outcome::Fault(_) => "fault.exec_injected",
        _ => "policy.exec_denied",
      };
      return Err(ControlError::Denied { message, events }.with_diagnostic(reason, []));
    }
  }
  if explicit.is_none() {
    // A command the rules keep on the actor runs on the default executor:
    // a CLI command has no actor to run on.
    spec.executor = match decision.as_ref().map(|(d, _)| &d.outcome) {
      Some(Outcome::Run(Placement::Executor(name))) => name.clone(),
      _ => run.profile.default_executor.clone().unwrap_or_default(),
    };
  }
  let executors = run.executors();
  let instance = executors
    .get(&spec.executor)
    .or_else(|| executors.values().next())
    .cloned()
    .ok_or_else(|| ControlError::NotFound("the run has no executor".into()))?;
  if let (None, Some((decision, ctx))) = (&explicit, &decision) {
    let command = executor_command(run, Some(&instance), decision).map_err(ControlError::denied)?;
    spec.argv = command.argv;
    spec.cwd = command.cwd;
    spec.search_path_if_missing = command.search_path_if_missing;
    spec.env.extend(changed_env(decision, &ctx.env));
    // The decision records where the command really runs.
    events.push(record(run, ctx, decision, origin, Outcome::Run(Placement::Executor(instance.name.clone()))));
  }
  Ok((Placed::Run(instance), events))
}

fn context(spec: &ExecSpec) -> ExecContext {
  ExecContext {
    argv: spec.argv.clone(),
    cwd: spec.cwd.clone(),
    env: spec.env.iter().map(|(k, v)| (k.clone(), v.clone())).collect(),
    tty: spec.tty.is_some(),
    // `Decide` fills the ancestry it carries; other execs have none.
    ancestors: Vec::new(),
  }
}

/// A decision's command as it runs on an executor.
struct ExecutorCommand {
  argv: Vec<String>,
  cwd: String,
  /// The executor may run the program of the same name from its PATH when
  /// the actor's absolute path does not exist there.
  search_path_if_missing: bool,
}

/// The command a decision runs on `instance`: its arguments and working
/// directory through the executor's path map. A program the path map maps
/// runs from the mapped path; any other absolute program keeps the actor's
/// path, and the executor falls back to its own PATH when that path is
/// missing there (the actor's `/usr/bin/python3` may live elsewhere).
fn executor_command(run: &Run, instance: Option<&Instance>, decision: &Decision) -> Result<ExecutorCommand, String> {
  let mut argv = decision.argv.clone();
  let mut cwd = decision.cwd.clone();
  let mut search_path_if_missing = false;
  if let Some(instance) = instance {
    let synced = needy_common::sync::lock(&run.sync_paths);
    if !synced.local_executors.contains(&instance.name)
      && std::iter::once(&cwd)
        .chain(argv.iter())
        .any(|value| synced.private.iter().any(|root| std::path::Path::new(value).starts_with(root)))
    {
      return Err("this command references run-private synced files that its executor cannot reach; keep the operation on the actor".into());
    }
    let mut paths = instance.path_map.clone();
    if synced.local_executors.contains(&instance.name) {
      paths.extend(synced.local.clone());
    }
    cwd = map_path(&paths, &cwd);
    argv = argv.iter().map(|a| map_path(&paths, a)).collect();
    search_path_if_missing = match (argv.first(), decision.argv.first()) {
      (Some(program), Some(asked)) => program == asked && program.starts_with('/'),
      _ => false,
    };
  }
  Ok(ExecutorCommand {
    argv,
    cwd,
    search_path_if_missing,
  })
}

/// The variables a decision sets or changes relative to `asked`; all of them
/// when the decision clears the environment.
fn changed_env(decision: &Decision, asked: &BTreeMap<String, String>) -> HashMap<String, String> {
  decision.env.iter().filter(|(k, v)| asked.get(*k) != Some(*v) || decision.clear_env).map(|(k, v)| (k.clone(), v.clone())).collect()
}

/// Whether the working directory `cwd` of a command on `instance` lies
/// outside every path the instance's path map maps to, so that it is the
/// actor's own path.
pub(crate) fn unmapped(instance: &Instance, cwd: &str) -> bool {
  let within = |to: &String| cwd == to || cwd.starts_with(&format!("{}/", to.trim_end_matches('/')));
  !cwd.is_empty() && !instance.path_map.values().any(within)
}

/// `value` through `path_map`, once, by the longest key that is a prefix of
/// it at a component boundary, so the workspace's entry (`~/workspace`) wins
/// over a shorter one such as `~` for the paths in the workspace. A value no
/// key matches is kept.
fn map_path(path_map: &BTreeMap<String, String>, value: &str) -> String {
  path_map
    .iter()
    .filter_map(|(from, to)| map_prefix(value, from, to).map(|mapped| (from.trim_end_matches('/').len(), mapped)))
    .max_by_key(|(len, _)| *len)
    .map_or_else(|| value.to_string(), |(_, mapped)| mapped)
}

/// `value` with the path prefix `from` replaced by `to`, or `None` when
/// `from` is not a prefix of it; a path is mapped only at a component
/// boundary.
fn map_prefix(value: &str, from: &str, to: &str) -> Option<String> {
  if value == from {
    return Some(to.to_string());
  }
  value.strip_prefix(&format!("{}/", from.trim_end_matches('/'))).map(|rest| format!("{}/{rest}", to.trim_end_matches('/')))
}

#[cfg(test)]
#[path = "routing_test.rs"]
mod tests;
