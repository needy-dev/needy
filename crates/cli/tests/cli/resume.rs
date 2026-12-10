//! The actual picker and attachment relay on a PTY, with isolated control
//! processes. These are local automated checks, not a cross-machine claim.
// Source: xterm patch 412, OSC commands and C0 controls:
// https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-412/ctlseqs.txt#L2012
// Reference: https://invisible-island.net/xterm/ctlseqs/ctlseqs.html

use super::*;
use std::io::{Read as _, Write as _};
use std::sync::{Arc, Mutex};

struct Picker {
  child: Box<dyn portable_pty::Child + Send + Sync>,
  master: Box<dyn portable_pty::MasterPty + Send>,
  input: Box<dyn std::io::Write + Send>,
  bytes: Arc<Mutex<Vec<u8>>>,
  reader: Option<std::thread::JoinHandle<()>>,
  original_flags: libc::tcflag_t,
}

impl Picker {
  fn start(home: &Home, args: &[&str]) -> Self {
    let pair = portable_pty::native_pty_system()
      .openpty(portable_pty::PtySize {
        rows: 24,
        cols: 100,
        pixel_width: 0,
        pixel_height: 0,
      })
      .unwrap();
    let original_flags = pair.master.get_termios().unwrap().local_flags.bits();
    let template = home.needy();
    let mut command = portable_pty::CommandBuilder::new(template.get_program());
    command.args(args);
    for (name, value) in template.get_envs() {
      match value {
        Some(value) => command.env(name, value),
        None => command.env_remove(name),
      }
    }
    command.env("TERM", "xterm-256color");
    let child = pair.slave.spawn_command(command).unwrap();
    drop(pair.slave);
    let input = pair.master.take_writer().unwrap();
    let mut reader = pair.master.try_clone_reader().unwrap();
    let bytes = Arc::new(Mutex::new(Vec::new()));
    let output = bytes.clone();
    let reader = std::thread::spawn(move || {
      let mut buffer = [0; 4096];
      while let Ok(count) = reader.read(&mut buffer) {
        if count == 0 {
          break;
        }
        output.lock().unwrap().extend_from_slice(&buffer[..count]);
      }
    });
    Self {
      child,
      master: pair.master,
      input,
      bytes,
      reader: Some(reader),
      original_flags,
    }
  }

  fn text(&self) -> String {
    String::from_utf8_lossy(&self.bytes.lock().unwrap()).into_owned()
  }

  fn wait_text(&mut self, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(15);
    while !self.text().contains(text) {
      assert!(self.child.try_wait().unwrap().is_none(), "picker exited before {text}: {}", self.text());
      assert!(Instant::now() < deadline, "picker never showed {text}: {}", self.text());
      std::thread::sleep(Duration::from_millis(10));
    }
  }

  fn send(&mut self, input: &[u8]) {
    self.input.write_all(input).unwrap();
    self.input.flush().unwrap();
  }

  fn wait_screen_text(&mut self, text: &str) {
    let deadline = Instant::now() + Duration::from_secs(5);
    loop {
      let mut terminal = vt100::Parser::new(24.try_into().unwrap(), 100.try_into().unwrap(), 0);
      terminal.process(&self.bytes.lock().unwrap());
      let screen = terminal.screen().contents().split_whitespace().collect::<Vec<_>>().join(" ");
      if screen.contains(text) {
        return;
      }
      assert!(Instant::now() < deadline, "source details hid {text}: {screen}");
      std::thread::sleep(Duration::from_millis(10));
    }
  }

  fn finish(&mut self) {
    let deadline = Instant::now() + Duration::from_secs(15);
    let status = loop {
      if let Some(status) = self.child.try_wait().unwrap() {
        break status;
      }
      assert!(Instant::now() < deadline, "picker did not exit: {}", self.text());
      std::thread::sleep(Duration::from_millis(10));
    };
    assert_eq!(status.exit_code(), 0, "{}", self.text());
    self.reader.take().unwrap().join().unwrap();
    assert_eq!(self.master.get_termios().unwrap().local_flags.bits(), self.original_flags, "raw mode leaked");
    let mut terminal = vt100::Parser::new(24.try_into().unwrap(), 100.try_into().unwrap(), 0);
    terminal.process(&self.bytes.lock().unwrap());
    assert!(!terminal.screen().alternate_screen(), "alternate screen leaked");
  }
}

impl Drop for Picker {
  fn drop(&mut self) {
    if self.child.try_wait().unwrap().is_none() {
      self.child.kill().expect("stop fixture picker");
    }
    self.child.wait().expect("reap fixture picker");
  }
}

const TOKEN: &str = "needy-client.static-resume-test.0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn control(home: &Home) -> Daemon {
  let clients = home.write("clients.yaml", &format!("clients:\n  - name: resume-test\n    token: {TOKEN}\n"));
  let child = home
    .needy()
    .args(["daemon", "serve", "--clients-file"])
    .arg(clients)
    .args(stand_in_actor(home))
    .stdout(Stdio::null())
    .stderr(Stdio::null())
    .spawn()
    .unwrap();
  let mut daemon = Daemon::new(home, child);
  daemon.wait_ready();
  daemon
}

fn context(home: &Home) -> needy_config::global::Context {
  needy_config::global::Context {
    address: Some(format!("unix:{}", home.path().join("run/daemon.sock").display())),
    proxy_command: None,
    headers: Default::default(),
    credential: TOKEN.into(),
    identity: needy_config::global::Identity {
      client_id: "static-resume-test".into(),
      name: "resume-test".into(),
      access: needy_config::global::Access::Runs,
      paired_at_ms: 0,
    },
  }
}

fn configuration(home: &Home, contexts: std::collections::BTreeMap<String, needy_config::global::Context>) -> PathBuf {
  use std::os::unix::fs::PermissionsExt as _;
  let path = home.path().join("picker.yaml");
  let config = needy_config::global::Config {
    contexts,
    paths: needy_config::global::Paths {
      runtime: Some(home.path().join("unused-runtime")),
      ..Default::default()
    },
    ..Default::default()
  };
  std::fs::write(&path, serde_yaml::to_string(&config).unwrap()).unwrap();
  std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
  path
}

#[test]
fn resume_refuses_piped_input_with_an_actionable_diagnostic() {
  let home = Home::new();
  let output = home.run(&["--diagnostic-format", "json", "resume"]);
  assert_eq!(output.status.code(), Some(1));
  let error: serde_json::Value = serde_json::from_slice(&output.stderr).unwrap();
  assert_eq!(error["reason"], "terminal.tty_required");
  assert!(output.stdout.is_empty());
}

#[test]
fn resume_searches_two_controls_and_attaches_to_the_selected_same_title_terminal() {
  let first = Home::new();
  let second = Home::new();
  let client = Home::new();
  let _first = control(&first);
  let _second = control(&second);
  for (home, label) in [(&first, "node-a"), (&second, "node-b")] {
    let script = format!(r#"printf '\033]2;shared review\007{label}\n'; while IFS= read -r line; do printf 'received:%s\n' "$line"; done"#);
    let output = home.run(&["proc", "exec", "--host", "-dt", "--", "sh", "-c", &script]);
    assert!(output.status.success(), "{}", stderr(&output));
  }
  let mut offline = context(&first);
  offline.address = Some(format!("unix:{}", client.path().join("missing.sock").display()));
  let config = configuration(
    &client,
    [
      ("context-a".into(), context(&first)),
      ("context-b".into(), context(&second)),
      ("offline".into(), offline),
    ]
    .into(),
  );
  let mut picker = Picker::start(&client, &["--config", config.to_str().unwrap(), "resume"]);
  picker.wait_text("shared review");
  picker.wait_text("3/3 sources");
  picker.send(b"context-b\r");
  picker.wait_text("node-b");
  picker.send(b"hello\n");
  picker.wait_text("received:hello");
  picker.send(&[0x1d]);
  picker.finish();
  assert!(picker.text().contains("--context context-b"), "reattach hint lost the selected context: {}", picker.text());
  let processes = second.run(&["proc", "ls", "-o", "json"]);
  let rows: Vec<serde_json::Value> = serde_json::from_slice(&processes.stdout).unwrap();
  assert!(rows.iter().any(|row| row["state"] == "running"), "detach must keep the original process alive");
}

#[test]
fn resume_reports_old_control_and_restores_terminal_on_cancel() {
  let home = Home::new();
  let daemon = EndingDaemon::start(&home, None);
  let mut picker = Picker::start(&home, &["resume", "--address", &daemon.endpoint]);
  picker.wait_text("upgrade control");
  picker.send(b"\x1b");
  picker.finish();
}

#[test]
fn bare_interactive_run_attach_opens_a_picker_and_can_leave_an_empty_list() {
  let home = Home::new();
  let _daemon = Daemon::start(&home);
  let mut picker = Picker::start(&home, &["run", "attach"]);
  picker.wait_text("No attachable terminals");
  picker.send(b"\x1b");
  picker.finish();
}

#[test]
fn resume_restores_terminal_when_terminated_while_scanning() {
  let home = Home::new();
  let config = configuration(&home, Default::default());
  let mut picker = Picker::start(&home, &["resume", "--config", config.to_str().unwrap()]);
  picker.wait_text("Resume a terminal");
  kill(picker.child.process_id().unwrap(), "TERM");
  picker.finish();
}

#[test]
fn resume_can_leave_a_terminal_too_small_for_selection() {
  let home = Home::new();
  let config = configuration(&home, Default::default());
  let mut picker = Picker::start(&home, &["resume", "--config", config.to_str().unwrap()]);
  picker.wait_text("Resume a terminal");
  picker
    .master
    .resize(portable_pty::PtySize {
      rows: 8,
      cols: 30,
      pixel_width: 0,
      pixel_height: 0,
    })
    .unwrap();
  picker.wait_text("Enlarge terminal");
  picker.send(b"\x1b");
  picker.finish();
}

#[test]
fn resume_read_only_viewer_terminates_locally_and_restores_the_terminal() {
  let home = Home::new();
  let _daemon = Daemon::start(&home);
  let output = home.run(&[
    "proc",
    "exec",
    "--host",
    "-dt",
    "--",
    "sh",
    "-c",
    r"printf '\033]2;watch terminal\007watch-ready\n'; exec sleep 300",
  ]);
  assert!(output.status.success(), "{}", stderr(&output));
  let mut picker = Picker::start(&home, &["resume", "--read-only"]);
  picker.wait_text("watch terminal");
  picker.send(b"\r");
  picker.wait_text("watch-ready");
  kill(picker.child.process_id().unwrap(), "TERM");
  picker.finish();
  let listed = home.run(&["proc", "ls", "-o", "json"]);
  let processes: Vec<serde_json::Value> = serde_json::from_slice(&listed.stdout).unwrap();
  assert!(processes.iter().any(|p| p["state"] == "running"), "viewer termination must not signal the original process");
}

#[test]
fn resume_terminates_during_the_initial_attachment_handshake() {
  use needy_api_client::proto::v1::{
    self, exec_request,
    process_service_server::{ProcessService, ProcessServiceServer},
  };
  use std::sync::atomic::{AtomicBool, Ordering};
  use tonic::{Request, Response, Status, Streaming};

  struct Stalled(Arc<AtomicBool>);
  #[tonic::async_trait]
  impl ProcessService for Stalled {
    type ExecStream = tokio_stream::Empty<Result<v1::ExecResponse, Status>>;

    async fn exec(&self, request: Request<Streaming<v1::ExecRequest>>) -> Result<Response<Self::ExecStream>, Status> {
      let first = request.into_inner().message().await?.and_then(|r| r.payload);
      assert!(matches!(first, Some(exec_request::Payload::Attach(_))), "resume must attach an existing terminal");
      self.0.store(true, Ordering::SeqCst);
      std::future::pending().await
    }

    async fn list_terminals(&self, _: Request<v1::ListTerminalsRequest>) -> Result<Response<v1::ListTerminalsResponse>, Status> {
      Ok(Response::new(v1::ListTerminalsResponse {
        terminals: vec![v1::TerminalInfo {
          process: Some(v1::ProcessInfo {
            process_id: "handshake".into(),
            title: Some("handshake terminal".into()),
            ..Default::default()
          }),
          target: Some(v1::terminal_info::Target::ProcessId("handshake".into())),
          ..Default::default()
        }],
        ..Default::default()
      }))
    }

    async fn list_processes(&self, _: Request<v1::ListProcessesRequest>) -> Result<Response<v1::ListProcessesResponse>, Status> {
      Err(Status::unimplemented("not part of the handshake"))
    }

    async fn kill_process(&self, _: Request<v1::KillProcessRequest>) -> Result<Response<v1::KillProcessResponse>, Status> {
      Err(Status::unimplemented("viewer cancellation must stay local"))
    }
  }

  let home = Home::new();
  let runtime = tokio::runtime::Runtime::new().unwrap();
  let socket = home.path().join("handshake.sock");
  let listener = {
    let _guard = runtime.enter();
    tokio::net::UnixListener::bind(&socket).unwrap()
  };
  let attached = Arc::new(AtomicBool::new(false));
  runtime.spawn(
    tonic::transport::Server::builder()
      .add_service(ProcessServiceServer::new(Stalled(attached.clone())))
      .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener)),
  );
  let mut picker = Picker::start(&home, &["resume", "--address", &format!("unix:{}", socket.display())]);
  picker.wait_text("handshake terminal");
  picker.send(b"\r");
  let deadline = Instant::now() + Duration::from_secs(10);
  while !attached.load(Ordering::SeqCst) {
    assert!(Instant::now() < deadline, "attach handshake never started: {}", picker.text());
    std::thread::sleep(Duration::from_millis(10));
  }
  kill(picker.child.process_id().unwrap(), "TERM");
  picker.finish();
}

#[test]
fn resume_attaches_using_the_local_identity_discovered_after_control_restart() {
  let home = Home::new();
  let mut first = Daemon::start(&home);
  let mut picker = Picker::start(&home, &["resume"]);
  picker.wait_text("No attachable terminals");
  kill(first.child.id(), "TERM");
  first.child.wait().unwrap();
  let _replacement = Daemon::start(&home);
  let output = home.run(&[
    "proc",
    "exec",
    "--host",
    "-dt",
    "--",
    "sh",
    "-c",
    r"printf '\033]2;replacement terminal\007replacement-ready\n'; exec sleep 300",
  ]);
  assert!(output.status.success(), "{}", stderr(&output));
  picker.wait_text("replacement terminal");
  picker.send(b"\r");
  picker.wait_text("replacement-ready");
  picker.send(&[0x1d]);
  picker.finish();
}

fn stalled_connector_is_reaped(cancel: bool) {
  let home = Home::new();
  let connector_pid = home.path().join("connector.pid");
  let mux_pid = home.path().join("mux.pid");
  let mut source = context(&home);
  source.address = None;
  source.proxy_command = Some(vec![
    "sh".into(),
    "-c".into(),
    format!(
      "echo $$ > {}; echo $PPID > {}; while :; do sleep .1; done",
      shell_words::quote(connector_pid.to_str().unwrap()),
      shell_words::quote(mux_pid.to_str().unwrap()),
    ),
  ]);
  let config = configuration(&home, [("stalled".into(), source)].into());
  let mut picker = Picker::start(&home, &["resume", "--config", config.to_str().unwrap()]);
  let deadline = Instant::now() + Duration::from_secs(10);
  while !connector_pid.exists() || !mux_pid.exists() {
    assert!(Instant::now() < deadline, "fixture connector never started: {}", picker.text());
    std::thread::sleep(Duration::from_millis(10));
  }
  let connector = std::fs::read_to_string(connector_pid).unwrap().trim().parse::<u32>().unwrap();
  let mux = std::fs::read_to_string(mux_pid).unwrap().trim().parse::<u32>().unwrap();
  if !cancel {
    picker.wait_text("No sources could be reached");
  }
  picker.send(b"\x1b");
  picker.finish();
  let deadline = Instant::now() + Duration::from_secs(6);
  while (!gone_now(connector) || !gone_now(mux)) && Instant::now() < deadline {
    std::thread::sleep(Duration::from_millis(20));
  }
  let leaked = !gone_now(connector) || !gone_now(mux);
  // These PIDs were recorded by this fixture's unique connector command.
  if !gone_now(connector) {
    kill(connector, "KILL");
  }
  if !gone_now(mux) {
    kill(mux, "KILL");
  }
  assert!(!leaked, "unpublished mux/connector outlived its bounded startup");
}

#[test]
fn resume_failed_connector_startup_has_a_bounded_lifetime() {
  stalled_connector_is_reaped(false);
}

#[test]
fn resume_cancelled_connector_startup_is_eventually_reaped() {
  stalled_connector_is_reaped(true);
}

#[test]
fn resume_connector_failure_never_inherits_stderr_into_the_picker() {
  let home = Home::new();
  let mut source = context(&home);
  source.address = None;
  source.proxy_command = Some(vec![
    "sh".into(),
    "-c".into(),
    "echo forbidden-connector-output >&2; exit 7".into(),
  ]);
  let config = configuration(&home, [("proxy".into(), source)].into());
  let mut picker = Picker::start(&home, &["resume", "--config", config.to_str().unwrap()]);
  picker.wait_text("No sources could be reached");
  assert!(!picker.text().contains("forbidden-connector-output"));
  picker.send(b"\t");
  picker.wait_screen_text("needy config context check");
  picker.send(b"\t");
  picker.send(b"\x1b");
  picker.finish();
}
