use needy_config::{Source, profile};
use needy_core::intercept::exec::ExecContext;
use needy_core::intercept::file::{StreamFilter, jail::Jail};
use needy_core::pattern::Pattern;
use needy_core::rules::{self, Rules};
use needy_core::types::{Outcome, Placement};
use proptest::prelude::*;
use std::collections::BTreeMap;

fn sftp_packet(kind: u8, id: u32, paths: &[&str]) -> Vec<u8> {
  let mut body = Vec::new();
  body.push(kind);
  body.extend_from_slice(&id.to_be_bytes());
  for p in paths {
    body.extend_from_slice(&(p.len() as u32).to_be_bytes());
    body.extend_from_slice(p.as_bytes());
  }
  let mut packet = (body.len() as u32).to_be_bytes().to_vec();
  packet.extend(body);
  packet
}

proptest! {
  #[test]
  fn pattern_expand_never_double_expands_captured_placeholders(
    a in "[a-z0-9_{}]{1,10}",
    b in "[a-z0-9_{}]{1,10}",
  ) {
    let pat = Pattern::compile("tool {a} {b}");
    let argv = vec!["tool".into(), a.clone(), b.clone()];
    let m = pat.matches(&argv).expect("pattern matches");
    let expanded = m.expand(&["run".into(), "{a}".into(), "{b}".into()]);
    prop_assert_eq!(expanded, vec!["run".to_string(), a, b]);
  }

  #[test]
  fn sftp_jail_rejects_every_path_containing_nul_byte(
    prefix in "/[a-z]{1,6}",
    suffix in "[a-z/]{0,10}",
  ) {
    let jail = Jail::new("/srv/jail");
    let malicious = format!("{prefix}\0/../../srv/jail/{suffix}");
    let pkt = sftp_packet(3, 1, &[&malicious]);
    let filtered = jail.inbound(&pkt);
    prop_assert!(filtered.forward.is_empty(), "NUL-injected path must never be forwarded");
    prop_assert_eq!(filtered.replies.len(), 1);
  }
}

#[test]
fn route_names_include_configured_user_resolvers() {
  let yaml = r#"
actor: { driver: linux-container, container: { oci_runtime: runc } }
executors:
  build: { driver: native }
resolvers:
  - { match: "node {script} **", effective: "{script} **" }
commands:
  - { match: "deploy.js **", to: build }
"#;
  let profile = profile::load(&Source::text(yaml, ".")).unwrap();
  let names = rules::route_names(&profile).expect("finite route list");
  assert!(names.contains(&"node".to_string()), "resolver command missing from {names:?}");
  assert!(names.contains(&"deploy.js".to_string()));
}

#[test]
fn rule_executor_overrides_preset_to_actor() {
  let yaml = r#"
actor: { driver: linux-container, container: { oci_runtime: runc } }
executors:
  build: { driver: native }
presets:
  on_actor:
    to: actor
commands:
  - match: "cargo **"
    use: [on_actor]
    executor: build
"#;
  let profile = profile::load(&Source::text(yaml, ".")).unwrap();
  let engine = Rules::new(&profile);
  let ctx = ExecContext {
    argv: vec!["cargo".into(), "test".into()],
    env: BTreeMap::new(),
    cwd: "/".into(),
    ancestors: Vec::new(),
    tty: false,
  };
  let decision = engine.decide(&ctx);
  assert_eq!(decision.outcome, Outcome::Run(Placement::Executor("build".into())));
}

#[test]
fn clipboard_bypass_rejects_arbitrary_command_execution() {
  let yaml = r#"
actor: { driver: linux-container, container: { oci_runtime: runc } }
executors:
  local: { driver: native }
commands:
  - { match: "**", to: local }
"#;
  let profile = profile::load(&Source::text(yaml, ".")).unwrap();
  let engine = Rules::new(&profile);

  for dangerous in [
    "xclip -o && command rm -rf /tmp/foo",
    "xclip -o | awk 'BEGIN { system(\"id\") }'",
    "xclip -o | sed 's/a/b/e'",
  ] {
    let ctx = ExecContext {
      argv: vec!["sh".into(), "-c".into(), dangerous.into()],
      env: BTreeMap::new(),
      cwd: "/".into(),
      ancestors: Vec::new(),
      tty: false,
    };
    let decision = engine.decide(&ctx);
    assert_eq!(
      decision.outcome,
      Outcome::Run(Placement::Executor("local".into())),
      "dangerous script {dangerous:?} must not bypass catch-all executor routing"
    );
  }

  // Legitimate read-only `command -v` probe still stays on actor.
  let safe = ExecContext {
    argv: vec![
      "sh".into(),
      "-c".into(),
      "command -v xclip >/dev/null && xclip -o".into(),
    ],
    env: BTreeMap::new(),
    cwd: "/".into(),
    ancestors: Vec::new(),
    tty: false,
  };
  assert_eq!(engine.decide(&safe).outcome, Outcome::Run(Placement::Actor));
}
