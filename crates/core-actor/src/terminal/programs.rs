//! Actor process launch policy, applied before the root process host spawns.

use std::collections::HashMap;

use needy_api_proto::v1::ExecStart;
use tonic::Status;

/// Trusted hand-off: guest init enters this directory after dropping privileges.
pub const CWD_ENV: &str = "NEEDY_ACTOR_CWD";

/// The trusted guest init wrapper drops privileges and bypasses route shims for
/// the entry program. Caller arguments never control the wrapper's UID/GIDs.
pub struct Programs {
  pub wrapper: Vec<String>,
  pub env: HashMap<String, String>,
  pub cwd: String,
}

impl Programs {
  pub fn prepare(&self, mut start: ExecStart) -> Result<ExecStart, Status> {
    if start.argv.first().is_none_or(|name| name.is_empty()) {
      return Err(Status::invalid_argument("an actor program must name a command"));
    }
    let mut argv = self.wrapper.clone();
    argv.extend(start.argv);
    start.argv = argv;
    if !start.clear_env {
      let mut env = self.env.clone();
      env.extend(start.env);
      start.env = env;
    }
    // Never inherit PID 1's root environment, even with --clear-env.
    start.clear_env = true;
    if start.cwd.is_empty() {
      start.cwd = self.cwd.clone();
    }
    start.env.insert(CWD_ENV.into(), std::mem::replace(&mut start.cwd, "/".into()));
    start.search_path_if_missing = false;
    Ok(start)
  }
}

#[cfg(test)]
mod tests {
  use super::*;

  fn output(programs: &Programs, env: &[(&str, &str)], clear: bool) -> std::process::Output {
    let start = programs
      .prepare(ExecStart {
        argv: vec![
          "/bin/sh".into(),
          "-c".into(),
          "printf '%s:%s:%s' \"$BASE\" \"$PROJECT\" \"$HOME\"; pwd; exit 7".into(),
        ],
        env: env.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect(),
        clear_env: clear,
        ..Default::default()
      })
      .unwrap();
    let mut command = std::process::Command::new(&start.argv[0]);
    if start.clear_env {
      command.env_clear();
    }
    command.args(&start.argv[1..]).current_dir(start.cwd).envs(start.env);
    command.output().unwrap()
  }

  #[test]
  fn actor_programs_inherit_actor_env_without_leaking_project_overrides() {
    let dir = tempfile::tempdir().unwrap();
    let programs = Programs {
      wrapper: vec![
        "/bin/sh".into(),
        "-c".into(),
        "cd \"$NEEDY_ACTOR_CWD\" && exec \"$@\"".into(),
        "launch".into(),
      ],
      env: [
        ("BASE".into(), "actor".into()),
        ("HOME".into(), "/home/user".into()),
      ]
      .into(),
      cwd: dir.path().display().to_string(),
    };
    let first = output(&programs, &[("PROJECT", "one")], false);
    let second = output(&programs, &[("PROJECT", "two")], false);
    let clear = output(&programs, &[("PROJECT", "clean")], true);
    assert!(String::from_utf8(first.stdout).unwrap().starts_with("actor:one:/home/user"));
    assert!(String::from_utf8(second.stdout).unwrap().starts_with("actor:two:/home/user"));
    assert!(String::from_utf8(clear.stdout).unwrap().starts_with(":clean:"));
    assert_eq!(second.status.code(), Some(7));
  }
}
