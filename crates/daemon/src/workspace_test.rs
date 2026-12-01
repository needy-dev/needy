use std::path::Path;

use needy_api_server::control::{ControlError, Guest, NewRun, Runs};
use needy_config::profile::{ExecutorDriver, Side};
use needy_core::intercept::exec::ExecContext;

use crate::testing::{self, new_run};

const NATIVE: &str = r#"
actor: { driver: linux-firecracker }
user: { name: agent, uid: 1000, gid: 1000 }
executors:
  here: { driver: native }
commands:
  - { match: "python3 **", to: here }
"#;

/// A create from `folder` by a CLI on the control host.
fn from_here(profile: &str, dir: &Path, folder: &Path) -> NewRun {
  let mut request = new_run(profile, dir);
  request.client_dir = folder.display().to_string();
  request.on_control_host = true;
  request
}

fn failure(result: Result<needy_api_server::control::RunInfo, ControlError>) -> String {
  match result {
    Err(ControlError::Failed(message)) => message,
    other => panic!("the create must fail, got {other:?}"),
  }
}

#[tokio::test]
async fn a_run_without_a_workspace_works_live_in_the_folder_it_was_created_in() {
  let started = testing::daemon().await;
  let folder = started.dir.path().join("project");
  std::fs::create_dir(&folder).unwrap();

  let created = Runs::create(&started.daemon, from_here(NATIVE, started.dir.path(), &folder)).await.unwrap();

  let config = Guest::config(&started.daemon, &created.id).await.unwrap();
  assert_eq!(config.cwd, folder.display().to_string());
  let mount = config.mounts.iter().find(|m| m.target == folder.to_str().unwrap()).unwrap();
  assert_eq!(mount.source, folder.display().to_string());
  assert!(mount.writable);
  // Routed commands run on the same files, through the derived path map.
  let ctx = ExecContext {
    argv: vec!["python3".into(), folder.join("a.py").display().to_string()],
    cwd: folder.join("sub").display().to_string(),
    ..ExecContext::default()
  };
  let route = Runs::decide(&started.daemon, &created.id, ctx).await.unwrap();
  assert_eq!(
    route.argv,
    [
      "python3".to_string(),
      folder.join("a.py").display().to_string()
    ]
  );
  assert_eq!(route.cwd, folder.join("sub").display().to_string());
  // The run names its workspace.
  let workspace = created.workspace.expect("the run names its workspace");
  assert_eq!(workspace.path, folder.display().to_string());
  assert_eq!(workspace.executor, "here");
  assert_eq!(workspace.source, folder.display().to_string());
  assert!(workspace.writable);
}

// ROOT CAUSE:
//
// Native projects all appeared at ~/workspace, so programs using their cwd
// as project identity mixed otherwise unrelated projects. Only the one
// workspace was visible; the actor's fresh home also hid user configuration.
#[tokio::test]
async fn an_implicit_native_workspace_keeps_its_project_path_and_inherits_home() {
  let started = testing::daemon().await;
  let folder = started.dir.path().join("project");
  std::fs::create_dir(&folder).unwrap();

  let created = Runs::create(&started.daemon, from_here(NATIVE, started.dir.path(), &folder)).await.unwrap();
  let config = Guest::config(&started.daemon, &created.id).await.unwrap();

  assert_eq!(config.cwd, folder.display().to_string());
  let home = config.mounts.iter().find(|mount| mount.target == "/home/agent").expect("the source home is visible at the actor's home");
  assert_eq!(home.source, needy_core_executor::driver::home());
  assert!(home.writable);
  let workspace = created.workspace.unwrap();
  assert_eq!(workspace.path, folder.display().to_string());
  assert_eq!(workspace.source, folder.display().to_string());
  let route = Runs::decide(
    &started.daemon,
    &created.id,
    ExecContext {
      argv: vec![
        "python3".into(),
        "/home/agent/.config/tool/settings.py".into(),
      ],
      cwd: folder.display().to_string(),
      ..Default::default()
    },
  )
  .await
  .unwrap();
  assert_eq!(
    route.argv[1],
    std::path::PathBuf::from(needy_core_executor::driver::home()).join(".config/tool/settings.py").display().to_string()
  );
}

#[tokio::test]
async fn an_implicit_workspace_preserves_an_explicit_home_path_map() {
  let started = testing::daemon().await;
  let folder = started.dir.path().join("project");
  std::fs::create_dir(&folder).unwrap();
  let profile = NATIVE.replace("here: { driver: native }", "here: { driver: native, path_map: { '~': /srv/custom-home } }");
  let created = Runs::create(&started.daemon, from_here(&profile, started.dir.path(), &folder)).await.unwrap();
  let config = Guest::config(&started.daemon, &created.id).await.unwrap();
  assert!(!config.mounts.iter().any(|m| m.target == "/home/agent"));
  let route = Runs::decide(
    &started.daemon,
    &created.id,
    ExecContext {
      argv: vec!["python3".into(), "/home/agent/settings.py".into()],
      cwd: folder.display().to_string(),
      ..Default::default()
    },
  )
  .await
  .unwrap();
  assert_eq!(route.argv[1], "/srv/custom-home/settings.py");
}

#[tokio::test]
async fn an_implicit_workspaces_identity_and_home_survive_control_restart() {
  let started = testing::daemon().await;
  let folder = started.dir.path().join("project");
  std::fs::create_dir(&folder).unwrap();
  let created = Runs::create(&started.daemon, from_here(NATIVE, started.dir.path(), &folder)).await.unwrap();
  let before = Guest::config(&started.daemon, &created.id).await.unwrap();
  let started = testing::restart(started).await;
  let after = Guest::config(&started.daemon, &created.id).await.unwrap();
  assert_eq!(after.cwd, before.cwd);
  let home = after.mounts.iter().find(|m| m.target == "/home/agent").expect("inherited home survives recovery");
  assert_eq!(home.source, needy_core_executor::driver::home());
  assert_eq!(Runs::get(&started.daemon, &created.id).await.unwrap().workspace.unwrap().path, folder.display().to_string());
}

#[test]
fn a_native_workspace_cannot_replace_actor_system_subdirectories() {
  let source = needy_config::Source::text(NATIVE, "/base");
  for folder in ["/usr/local/project", "/etc/tool"] {
    let mut profile = needy_config::profile::load(&source).unwrap();
    super::default(&mut profile, folder, true, &source).unwrap();
    assert_eq!(profile.actor.workspace.unwrap().path, "/home/agent/workspace");
  }
  let mut profile = needy_config::profile::load(&source).unwrap();
  super::default(&mut profile, "/usr-project", true, &source).unwrap();
  assert_eq!(profile.actor.workspace.unwrap().path, "/usr-project");
}

#[test]
fn a_native_workspace_at_the_actor_home_does_not_conflict_with_its_home_map() {
  let source = needy_config::Source::text(NATIVE, "/base");
  let mut profile = needy_config::profile::load(&source).unwrap();
  super::default(&mut profile, "/home/agent", true, &source).unwrap();
  assert_eq!(profile.actor.workspace.unwrap().path, "/home/agent");
}

#[test]
fn a_windows_source_directory_keeps_its_existing_actor_workspace_namespace() {
  let source =
    needy_config::Source::text(NATIVE.replace("here: { driver: native }", "here: { driver: native, runner: { client: true } }"), "/base");
  let mut profile = needy_config::profile::load(&source).unwrap();
  super::default(&mut profile, r"C:\Users\user\project", false, &source).unwrap();
  assert_eq!(profile.actor.workspace.unwrap().path, "/home/agent/workspace");
  assert!(profile.host_fs.is_none(), "Windows drives need a separate actor path namespace before automatic identity projection");
}

#[tokio::test]
async fn existing_copy_in_keeps_a_private_home_instead_of_overwriting_source_configuration() {
  let started = testing::daemon().await;
  let store = started.dir.path().join("settings");
  std::fs::create_dir(&store).unwrap();
  let profile =
    format!("{NATIVE}files:\n  settings:\n    mode: copy-in\n    from: host:{}\n    to: actor:~/.config/tool\n", store.display());
  let created = Runs::create(&started.daemon, from_here(&profile, started.dir.path(), started.dir.path())).await.unwrap();
  let config = Guest::config(&started.daemon, &created.id).await.unwrap();
  assert!(!config.mounts.iter().any(|m| m.target == "/home/agent"));
  assert!(config.copy_in.iter().any(|m| m.path == "/home/agent/.config/tool"));
}

#[tokio::test]
async fn a_folder_on_another_machine_than_the_executors_fails_the_create_and_asks_for_workspace_from() {
  let started = testing::daemon().await;
  let mut request = new_run(NATIVE, started.dir.path());
  request.client_dir = "/home/user/project".into();
  request.on_control_host = false;

  let message = failure(Runs::create(&started.daemon, request).await);

  assert!(message.contains("/home/user/project"), "{message}");
  assert!(message.contains("workspace.from"), "{message}");
  assert!(message.contains("executor here"), "{message}");
}

#[tokio::test]
async fn an_executor_on_a_runner_cannot_reach_the_folder() {
  let started = testing::daemon().await;
  let profile = NATIVE.replace("here: { driver: native }", "here: { driver: native, runner: elsewhere }");

  let message = failure(Runs::create(&started.daemon, from_here(&profile, started.dir.path(), Path::new("/home/user/project"))).await);

  assert!(message.contains("runner elsewhere"), "{message}");
  assert!(message.contains("workspace.from"), "{message}");
}

// NOTICE: without an executor the actor runs every command itself and
// nothing can pass the folder through, so the actor starts in its home as
// before; see `default` in `workspace.rs`.
#[tokio::test]
async fn a_profile_without_executors_keeps_the_actors_home() {
  let started = testing::daemon().await;
  let profile = "actor: { driver: linux-firecracker }\nuser: { name: agent, uid: 1000, gid: 1000 }\n";

  let created = Runs::create(&started.daemon, from_here(profile, started.dir.path(), started.dir.path())).await.unwrap();

  assert_eq!(Guest::config(&started.daemon, &created.id).await.unwrap().cwd, "/home/agent");
  assert_eq!(created.workspace, None);
}

#[tokio::test]
async fn a_written_workspace_wins_over_the_folder() {
  let started = testing::daemon().await;
  let profile = NATIVE.replace(
    "actor: { driver: linux-firecracker }",
    "actor: { driver: linux-firecracker, workspace: { path: ~/project, from: \"executor:here:/srv/ws\" } }",
  );

  let created = Runs::create(&started.daemon, from_here(&profile, started.dir.path(), started.dir.path())).await.unwrap();

  let config = Guest::config(&started.daemon, &created.id).await.unwrap();
  assert_eq!(config.cwd, "/home/agent/project");
  assert_eq!(config.mounts.iter().map(|m| m.source.as_str()).collect::<Vec<_>>(), ["/srv/ws"]);
  let workspace = created.workspace.unwrap();
  assert_eq!((workspace.source.as_str(), workspace.writable), ("/srv/ws", false));
}

#[tokio::test]
async fn a_create_that_sends_no_folder_keeps_the_actors_home() {
  let started = testing::daemon().await;

  let created = Runs::create(&started.daemon, new_run(NATIVE, started.dir.path())).await.unwrap();

  assert_eq!(Guest::config(&started.daemon, &created.id).await.unwrap().cwd, "/home/agent");
}

#[tokio::test]
async fn several_executors_need_a_default_executor_to_pick_the_workspaces() {
  let started = testing::daemon().await;
  let several = NATIVE.replace("here: { driver: native }", "here: { driver: native }\n  there: { driver: native }");

  let message = failure(Runs::create(&started.daemon, from_here(&several, started.dir.path(), started.dir.path())).await);
  assert!(message.contains("default_executor"), "{message}");

  let chosen = format!("{several}default_executor: here\n");
  let created = Runs::create(&started.daemon, from_here(&chosen, started.dir.path(), started.dir.path())).await.unwrap();
  assert_eq!(created.workspace.unwrap().executor, "here");
}

#[tokio::test]
async fn a_container_executor_that_binds_its_own_workspace_cannot_bind_the_folder() {
  let started = testing::daemon().await;
  let profile = NATIVE.replace("here: { driver: native }", "here: { driver: linux-container, workspace: /srv/ws }");

  let message = failure(Runs::create(&started.daemon, from_here(&profile, started.dir.path(), Path::new("/home/user/project"))).await);

  assert!(message.contains("/srv/ws"), "{message}");
  assert!(message.contains("workspace.from"), "{message}");
}

// A `linux-container` executor binds the folder as its workspace, which its
// container sees at `~/workspace`; creating one needs an engine, so this
// checks the derived profile.
#[test]
fn a_container_executor_on_the_control_host_binds_the_folder() {
  let source = needy_config::Source::text(NATIVE.replace("{ driver: native }", "{ driver: linux-container }"), "/base");
  let mut profile = needy_config::profile::load(&source).unwrap();

  super::default(&mut profile, "/home/user/project", true, &source).unwrap();

  let executor = &profile.executors["here"];
  assert_eq!(executor.driver, ExecutorDriver::LinuxContainer);
  assert_eq!(executor.workspace.as_deref(), Some("/home/user/project"));
  assert_eq!(executor.path_map["/home/agent/workspace"], "~/workspace");
  let mount = &profile.files.mappings[needy_config::profile::WORKSPACE];
  assert_eq!(
    mount.from,
    Side::Executor {
      name: "here".into(),
      path: "~/workspace".into()
    }
  );
  assert!(mount.writable);
}

// The client's own executor runs on the machine the create came from,
// wherever the control host is.
#[tokio::test]
async fn a_client_executor_reaches_the_folder_from_another_machine() {
  use std::time::Duration;

  use tokio_util::task::AbortOnDropHandle;

  let started = testing::daemon().await;
  let served = testing::serve(started, None).await;
  let daemon = served.daemon();
  let folder = served.dir().join("project");
  std::fs::create_dir(&folder).unwrap();
  let reserved = Runs::prepare_client_execution(daemon, Default::default()).await.unwrap();
  let holder = reserved.holder.clone();
  let _helper = AbortOnDropHandle::new(tokio::spawn(crate::runner::serve_client_execution(crate::runner::ClientExecutionConfig {
    control: Some(served.endpoint.clone()),
    command: None,
    headers: Default::default(),
    holder: holder.clone(),
    capability: reserved.capability.clone(),
    run: reserved.run,
    directory: served.dir().join("client-holder"),
  })));
  daemon.links.connected(&holder, Duration::from_secs(5)).await.expect("client holder connected");
  let profile = NATIVE.replace("here: { driver: native }", "here: { driver: native, runner: { client: true } }");
  let mut request = new_run(&profile, served.dir());
  request.client_execution = reserved.capability;
  request.client_dir = folder.display().to_string();
  request.on_control_host = false;

  let created = Runs::create(daemon, request).await.unwrap();

  let config = Guest::config(daemon, &created.id).await.unwrap();
  assert_eq!(config.cwd, folder.display().to_string());
  assert!(config.mounts.iter().any(|m| m.target == folder.to_str().unwrap() && m.source == folder.to_str().unwrap()));
  assert!(config.mounts.iter().any(|m| m.target == "/home/agent" && m.source == needy_core_executor::driver::home()));
  Runs::stop(daemon, &created.id, needy_core::types::Principal::Operator, needy_api_server::control::StopMode::Now).await.unwrap();
}

/// Every path under `root`, not following symbolic links, as a tree walk of
/// the workspace (an agent's `find`, `rg`, a build tool) meets them.
fn walk(root: &Path) -> Vec<std::path::PathBuf> {
  let mut found = Vec::new();
  let mut stack = vec![root.to_path_buf()];
  while let Some(dir) = stack.pop() {
    for entry in std::fs::read_dir(&dir).unwrap().flatten() {
      if entry.file_type().unwrap().is_dir() {
        stack.push(entry.path());
      }
      found.push(entry.path());
    }
  }
  found
}

// ROOT CAUSE:
//
// If the state directory was inside the folder `needy run create` runs in
// (`~/.local/state/needy` for a run created in `$HOME`, or an e2e cell), a
// `linux-container` actor's sshfs mount of that folder at
// `<state>/runs/<id>/mounts/0` contained itself, and any walk of the
// workspace recursed without end (`.../mounts/0/.../mounts/0/...`, blocked
// in FUSE) because the run's mount points lived in its run directory.
//
// Before the fix, the mount points were in the run's directory.
// The fix keeps them in the daemon's runtime directory, outside the state
// directory and the user's tree.
#[tokio::test]
async fn a_runs_mount_points_are_outside_its_workspace_when_the_state_directory_is_inside_it() {
  // In `/tmp`: the run's sockets are in the state directory, and a longer
  // temporary directory would exceed `SUN_LEN`.
  let dir = tempfile::tempdir_in("/tmp").unwrap();
  let home = dir.path().join("home");
  std::fs::create_dir(&home).unwrap();
  let state = home.join(".local/state/needy");
  let started = testing::daemon_in(dir, |config| config.state_dir = state.clone()).await;

  let created = Runs::create(&started.daemon, from_here(NATIVE, started.dir.path(), &home)).await.unwrap();

  assert_eq!(created.workspace.expect("the run names its workspace").source, home.display().to_string());
  assert!(started.daemon.run_dir(&created.id).starts_with(&home), "the run's directory is in the workspace");
  let mounts = started.daemon.run_mounts_dir(&created.id);
  assert!(!mounts.starts_with(&home), "the mount points {} are in the workspace {}", mounts.display(), home.display());
  // A stand-in for the point the `linux-container` driver mounts the
  // workspace on: sshfs needs FUSE on Linux.
  std::fs::create_dir_all(mounts.join("0")).unwrap();
  let met: Vec<_> = walk(&home).into_iter().filter(|path| path.starts_with(&mounts)).collect();
  assert!(met.is_empty(), "a walk of the workspace meets its mount: {met:?}");
}

#[tokio::test]
async fn a_runtime_directory_inside_the_workspace_is_warned_about() {
  let dir = tempfile::tempdir_in("/tmp").unwrap();
  let home = dir.path().join("home");
  std::fs::create_dir(&home).unwrap();
  // No `$XDG_RUNTIME_DIR`: the runtime directory is the state directory.
  let state = home.join(".local/state/needy");
  let started = testing::daemon_in(dir, |config| {
    config.state_dir = state.clone();
    config.runtime_dir = state.clone();
  })
  .await;
  let created = Runs::create(&started.daemon, from_here(NATIVE, started.dir.path(), &home)).await.unwrap();
  let run = started.daemon.runs.exact(&created.id).unwrap();

  assert!(crate::workspace::warn_contains_mounts(&run.id, &run.profile, &started.daemon.run_mounts_dir(&run.id)));
  // Outside it, as with `$XDG_RUNTIME_DIR`, nothing is warned about.
  assert!(!crate::workspace::warn_contains_mounts(&run.id, &run.profile, &started.dir.path().join("run/mounts").join(&run.id)));
}
