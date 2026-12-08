use needy_api_server::control::{Route, Runs, Target};
use needy_core::intercept::exec::ExecContext;

use crate::testing::{self, new_run};

const PROFILE: &str = r#"
actor: { driver: linux-firecracker }
user: { name: agent, uid: 1000, gid: 1000 }
executors:
  here:
    driver: native
    path_map: { /home/agent/workspace: /srv/ws }
commands:
  - { match: "rm **", deny: no deleting here }
  - { match: "python3 **", to: here, env: { set: { ROUTED: "1" } } }
  - { match: "tool.sh **", to: here }
  - { match: "node **", to: here, env: { pass: [SESSION] } }
"#;

fn ctx(argv: &[&str], cwd: &str) -> ExecContext {
  ExecContext {
    argv: argv.iter().map(|a| a.to_string()).collect(),
    cwd: cwd.into(),
    ..ExecContext::default()
  }
}

async fn route(argv: &[&str], cwd: &str) -> Route {
  let started = testing::daemon().await;
  let created = Runs::create(&started.daemon, new_run(PROFILE, started.dir.path())).await.unwrap();
  Runs::decide(&started.daemon, &created.id, ctx(argv, cwd)).await.unwrap()
}

#[tokio::test]
async fn a_routed_command_receives_the_inherited_variables_its_rule_passes() {
  let started = testing::daemon().await;
  let created = Runs::create(&started.daemon, new_run(PROFILE, started.dir.path())).await.unwrap();
  let mut asked = ctx(&["node", "cli.js"], "/home/agent/workspace");
  asked.env.insert("SESSION".into(), "abc".into());
  asked.env.insert("OTHER".into(), "x".into());
  let route = Runs::decide(&started.daemon, &created.id, asked).await.unwrap();
  assert_eq!(route.target, Target::Executor("here".into()));
  assert_eq!(route.env.get("SESSION").map(String::as_str), Some("abc"));
  assert!(!route.env.contains_key("OTHER"));
  assert!(!route.clear_env);
}

#[tokio::test]
async fn a_routed_command_goes_through_the_executors_path_map() {
  let route = route(&["/usr/bin/python3", "/home/agent/workspace/a.py"], "/home/agent/workspace/sub").await;
  assert_eq!(route.target, Target::Executor("here".into()));
  assert_eq!(route.argv, ["/usr/bin/python3", "/srv/ws/a.py"]);
  assert_eq!(route.cwd, "/srv/ws/sub");
  assert_eq!(route.env.get("ROUTED").map(String::as_str), Some("1"));
}

// ROOT CAUSE:
//
// If a routed command named its program by an absolute path, routing cut it
// to its basename so the executor would find the program on its own PATH.
//
// Before the fix, `/opt/tool/bin/x` could run another `x` from the
// executor's PATH, and a missing program was reported without its path.
// The fix keeps the path and lets the executor search its PATH only when
// the path does not exist there.
#[tokio::test]
async fn a_routed_absolute_program_keeps_its_path_and_may_fall_back_to_the_executors_path() {
  let route = route(&["/usr/bin/python3", "-V"], "/").await;
  assert_eq!(route.target, Target::Executor("here".into()));
  assert_eq!(route.argv, ["/usr/bin/python3", "-V"]);
  assert!(route.search_path_if_missing);
}

#[tokio::test]
async fn a_routed_program_the_path_map_maps_runs_from_the_mapped_path_only() {
  let route = route(&["/home/agent/workspace/tool.sh", "x"], "/").await;
  assert_eq!(route.target, Target::Executor("here".into()));
  assert_eq!(route.argv, ["/srv/ws/tool.sh", "x"]);
  assert!(!route.search_path_if_missing);
}

#[tokio::test]
async fn a_path_map_replaces_whole_path_components_only() {
  let route = route(&["python3", "/home/agent/workspace2/a.py"], "/home/agent/workspace").await;
  assert_eq!(route.argv, ["python3", "/home/agent/workspace2/a.py"]);
  assert_eq!(route.cwd, "/srv/ws");
}

#[tokio::test]
async fn a_command_no_rule_routes_stays_on_the_actor_unchanged() {
  let route = route(&["/bin/ls", "/home/agent/workspace"], "/home/agent/workspace").await;
  assert_eq!(route.target, Target::Actor);
  assert_eq!(route.argv, ["/bin/ls", "/home/agent/workspace"]);
  assert!(!route.search_path_if_missing);
  assert_eq!(route.cwd, "/home/agent/workspace");
}

#[tokio::test]
async fn a_denied_command_is_refused_with_the_rules_message() {
  let route = route(&["rm", "-rf", "/"], "/").await;
  assert_eq!(route.target, Target::Refused("denied: no deleting here".into()));
}

// ROOT CAUSE:
//
// If the daemon built the rules' context without the ancestry `Decide`
// carries, a `when.under` rule could never match a command the actor asked
// about, because the rules saw no parent processes.
//
// Before slice 7a, the daemon never filled `ancestors`.
// This keeps the ancestry from `Decide` reaching the rules through routing.
#[tokio::test]
async fn an_under_rule_matches_the_ancestry_decide_carries() {
  const UNDER: &str = r#"
actor: { driver: linux-firecracker }
user: { name: agent, uid: 1000, gid: 1000 }
executors:
  here: { driver: native }
commands:
  - { match: "python3 **", to: here }
  - { match: "python3 **", when: { under: "bash **" }, deny: under bash }
"#;
  let started = testing::daemon().await;
  let created = Runs::create(&started.daemon, new_run(UNDER, started.dir.path())).await.unwrap();
  let mut asked = ctx(&["python3", "-c", "1"], "/");
  asked.ancestors = vec![vec!["sh".into(), "-c".into(), "python3 -c 1".into()]];
  let routed = Runs::decide(&started.daemon, &created.id, asked.clone()).await.unwrap();
  assert_eq!(routed.target, Target::Executor("here".into()));

  asked.ancestors.insert(0, vec!["bash".into(), "-c".into(), "python3 -c 1".into()]);
  let refused = Runs::decide(&started.daemon, &created.id, asked).await.unwrap();
  assert_eq!(refused.target, Target::Refused("denied: under bash".into()));
}

// ROOT CAUSE:
//
// If a `path_map` key started with `~`, routing compared it as written, so
// `~/workspace` never matched the actor's `/home/<user>/workspace` and a
// routed command kept the actor's paths, while file mappings already
// expanded `~` to the profile user's home.
//
// Before the fix, `{ ~/workspace: /srv/ws }` mapped nothing.
// The fix expands a leading `~` of every `path_map` key to the profile
// user's home when the profile loads, as file mappings do.
#[tokio::test]
async fn a_path_map_key_under_the_users_home_maps_the_actors_home() {
  const TILDE: &str = r#"
actor: { driver: linux-firecracker }
user: { name: dev, uid: 1000, gid: 1000 }
executors:
  here: { driver: native, path_map: { "~/workspace": /srv/ws } }
commands:
  - { match: "python3 **", to: here }
"#;
  let started = testing::daemon().await;
  let created = Runs::create(&started.daemon, new_run(TILDE, started.dir.path())).await.unwrap();
  let asked = ctx(&["python3", "/home/dev/workspace/a.py"], "/home/dev/workspace/sub");
  let route = Runs::decide(&started.daemon, &created.id, asked).await.unwrap();
  assert_eq!(route.target, Target::Executor("here".into()));
  assert_eq!(route.argv, ["python3", "/srv/ws/a.py"]);
  assert_eq!(route.cwd, "/srv/ws/sub");
}

// `actor.workspace` derives the path map of its executor, so a command
// routed from the workspace runs in the same files on the executor; a `~`
// on the executor's side is the executor's home, here the home of the user
// the control daemon runs as.
#[tokio::test]
async fn a_command_in_the_workspace_goes_through_the_path_map_the_workspace_derives() {
  const WORKSPACE: &str = r#"
actor:
  driver: linux-firecracker
  workspace: { path: ~/project, from: "executor:here:~/checkout", writable: true }
user: { name: dev, uid: 1000, gid: 1000 }
executors:
  here: { driver: native }
commands:
  - { match: "python3 **", to: here }
"#;
  let started = testing::daemon().await;
  let created = Runs::create(&started.daemon, new_run(WORKSPACE, started.dir.path())).await.unwrap();
  let asked = ctx(&["python3", "/home/dev/project/a.py"], "/home/dev/project/sub");
  let route = Runs::decide(&started.daemon, &created.id, asked).await.unwrap();

  let home = needy_core_executor::driver::home();
  assert_eq!(route.target, Target::Executor("here".into()));
  assert_eq!(route.argv, ["python3".to_string(), format!("{home}/checkout/a.py")]);
  assert_eq!(route.cwd, format!("{home}/checkout/sub"));
}

// ROOT CAUSE:
//
// If an executor's path map held both `~` and the workspace's longer entry
// (the default workspace adds `~/workspace`), routing applied every entry in
// key order, so `~` rewrote a path in the workspace first and the
// workspace's own entry then matched nothing.
//
// Before the fix, a command in the actor's `~/workspace` ran in
// `<executor home>/workspace`, which does not exist on the executor, and
// failed to start (seen in the e2e routing cells, v0.0.19).
// The fix maps each path once, through the longest key that is a prefix of
// it at a component boundary.
#[tokio::test]
async fn a_workspace_entry_wins_over_a_shorter_home_entry_in_the_path_map() {
  const HOME: &str = r#"
actor:
  driver: linux-firecracker
  workspace: { path: ~/workspace, from: "executor:here:/srv/ws", writable: true }
user: { name: dev, uid: 1000, gid: 1000 }
executors:
  here: { driver: native, path_map: { "~": /srv/home } }
commands:
  - { match: "python3 **", to: here }
"#;
  let started = testing::daemon().await;
  let created = Runs::create(&started.daemon, new_run(HOME, started.dir.path())).await.unwrap();
  let asked = ctx(&["python3", "/home/dev/workspace/a.py", "/home/dev/.config/x"], "/home/dev/workspace/sub");
  let route = Runs::decide(&started.daemon, &created.id, asked).await.unwrap();
  assert_eq!(route.target, Target::Executor("here".into()));
  assert_eq!(route.argv, ["python3", "/srv/ws/a.py", "/srv/home/.config/x"]);
  assert_eq!(route.cwd, "/srv/ws/sub");
}

// A path is rewritten once: a mapped value is not mapped again by another
// entry whose key it happens to start with.
#[tokio::test]
async fn a_mapped_path_is_not_mapped_again_by_another_entry() {
  const CHAIN: &str = r#"
actor: { driver: linux-firecracker }
user: { name: dev, uid: 1000, gid: 1000 }
executors:
  here: { driver: native, path_map: { /a: /b, /b: /c } }
commands:
  - { match: "python3 **", to: here }
"#;
  let started = testing::daemon().await;
  let created = Runs::create(&started.daemon, new_run(CHAIN, started.dir.path())).await.unwrap();
  let route = Runs::decide(&started.daemon, &created.id, ctx(&["python3", "/a/x.py"], "/a")).await.unwrap();
  assert_eq!(route.argv, ["python3", "/b/x.py"]);
  assert_eq!(route.cwd, "/b");
}

mod props {
  use crate::routing::{map_path, normalize_posix};
  use proptest::prelude::*;
  use std::collections::BTreeMap;

  proptest! {
    #[test]
    fn map_path_handles_trailing_slash_keys_and_component_boundaries(
      seg in "[a-z]{1,6}",
      sub in "[a-z]{1,6}",
    ) {
      let mut pm = BTreeMap::new();
      pm.insert(format!("/{seg}/"), "/host/mapped/".to_string());
      // Exact match without trailing slash must still map.
      prop_assert_eq!(map_path(&pm, &format!("/{seg}")), "/host/mapped");
      // Child path maps cleanly.
      prop_assert_eq!(map_path(&pm, &format!("/{seg}/{sub}")), format!("/host/mapped/{sub}"));
      // Sibling with shared prefix does NOT map.
      prop_assert_eq!(map_path(&pm, &format!("/{seg}2/{sub}")), format!("/{seg}2/{sub}"));
    }

    #[test]
    fn normalize_posix_eliminates_dotdot_escapes(
      a in "[a-z]{1,6}",
      b in "[a-z]{1,6}",
    ) {
      let escaped = format!("/host/{a}/../../{b}");
      prop_assert_eq!(normalize_posix(&escaped), format!("/{b}"));
    }
  }
}
