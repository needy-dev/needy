//! Attachment continuity through a real control replacement and native process.

use super::*;

use needy_api_client::proto::v1::{self, exec_request, exec_response};
use std::io::Write as _;
use std::sync::{Arc, Mutex};

struct AttachmentDaemon {
  endpoint: String,
  attachments: Arc<Mutex<Vec<v1::ExecAttach>>>,
  _runtime: tokio::runtime::Runtime,
}

impl AttachmentDaemon {
  fn start(home: &Home, diagnostic: Option<&str>, final_error: Option<tonic::Code>) -> Self {
    use tonic::{Request, Response, Status, Streaming};
    use v1::process_service_server::{ProcessService, ProcessServiceServer};

    struct Service {
      diagnostic: Option<String>,
      final_error: Option<tonic::Code>,
      attachments: Arc<Mutex<Vec<v1::ExecAttach>>>,
    }

    #[tonic::async_trait]
    impl ProcessService for Service {
      type ExecStream = tokio_stream::Iter<std::vec::IntoIter<Result<v1::ExecResponse, Status>>>;

      async fn exec(&self, request: Request<Streaming<v1::ExecRequest>>) -> Result<Response<Self::ExecStream>, Status> {
        let first = request.into_inner().message().await?.and_then(|value| value.payload);
        let Some(exec_request::Payload::Attach(attach)) = first else {
          return Err(Status::invalid_argument("recovery must never start a command"));
        };
        let mut attachments = self.attachments.lock().unwrap();
        attachments.push(attach);
        let first = attachments.len() == 1;
        if !first && let Some(code) = self.final_error {
          return Err(Status::new(code, "attachment refused"));
        }
        let mut responses = vec![v1::ExecResponse {
          payload: Some(exec_response::Payload::Started(v1::ExecStarted {
            process_id: "original-process".into(),
            ..Default::default()
          })),
          diagnostic: None,
        }];
        responses.push(v1::ExecResponse {
          payload: Some(exec_response::Payload::Stdout(if first {
            b"before\n".to_vec()
          } else {
            b"after\n".to_vec()
          })),
          diagnostic: None,
        });
        responses.push(if first {
          v1::ExecResponse {
            // Recovery depends on the diagnostic, not this arbitrary text.
            payload: Some(exec_response::Payload::Ended(v1::ExecEnded {
              reason: "maintenance".into(),
            })),
            diagnostic: self.diagnostic.as_ref().map(|reason| v1::ErrorDiagnostic {
              reason: reason.clone(),
              facts: Default::default(),
            }),
          }
        } else {
          v1::ExecResponse {
            payload: Some(exec_response::Payload::Exited(v1::ExecExited {
              code: Some(7),
              signal: String::new(),
            })),
            diagnostic: None,
          }
        });
        Ok(Response::new(tokio_stream::iter(responses.into_iter().map(Ok).collect::<Vec<_>>())))
      }

      async fn list_processes(&self, _: Request<v1::ListProcessesRequest>) -> Result<Response<v1::ListProcessesResponse>, Status> {
        Err(Status::unimplemented("not part of attachment recovery"))
      }

      async fn kill_process(&self, _: Request<v1::KillProcessRequest>) -> Result<Response<v1::KillProcessResponse>, Status> {
        Err(Status::unimplemented("not part of attachment recovery"))
      }
    }

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let socket = home.path().join("attachment.sock");
    let listener = {
      let _context = runtime.enter();
      tokio::net::UnixListener::bind(&socket).unwrap()
    };
    let attachments = Arc::new(Mutex::new(Vec::new()));
    runtime.spawn(
      tonic::transport::Server::builder()
        .add_service(ProcessServiceServer::new(Service {
          diagnostic: diagnostic.map(str::to_string),
          final_error,
          attachments: attachments.clone(),
        }))
        .serve_with_incoming(tokio_stream::wrappers::UnixListenerStream::new(listener)),
    );
    Self {
      endpoint: format!("unix:{}", socket.display()),
      attachments,
      _runtime: runtime,
    }
  }
}

// A restart notification ends the stream, not the underlying run. The next
// request must attach to that same process and request its current screen.
#[test]
fn process_attachment_recovers_from_a_structured_control_restart() {
  let home = Home::new();
  let daemon = AttachmentDaemon::start(&home, Some("connection.control_restarting"), None);
  let output = home.run(&[
    "proc",
    "attach",
    "original-process",
    "--address",
    &daemon.endpoint,
  ]);
  assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
  assert_eq!(stdout(&output), "before\nafter\n");
  let attachments = daemon.attachments.lock().unwrap();
  assert_eq!(attachments.len(), 2);
  assert!(attachments.iter().all(|attach| attach.run_id.is_empty() && attach.process_id == "original-process" && attach.replay));
}

#[test]
fn an_explicit_end_without_a_restart_diagnostic_stays_terminal() {
  for diagnostic in [None, Some("run.ended"), Some("connection.unknown_reason")] {
    let home = Home::new();
    let daemon = AttachmentDaemon::start(&home, diagnostic, None);
    let output = home.run(&[
      "proc",
      "attach",
      "original-process",
      "--address",
      &daemon.endpoint,
    ]);
    assert_eq!(output.status.code(), Some(255), "{}", stderr(&output));
    assert_eq!(stdout(&output), "before\n");
    assert_eq!(daemon.attachments.lock().unwrap().len(), 1);
  }
}

#[test]
fn attachment_recovery_stops_when_the_target_is_gone_or_access_is_revoked() {
  for code in [
    tonic::Code::NotFound,
    tonic::Code::Unauthenticated,
    tonic::Code::PermissionDenied,
  ] {
    let home = Home::new();
    let daemon = AttachmentDaemon::start(&home, Some("connection.control_restarting"), Some(code));
    let output = home.run(&[
      "proc",
      "attach",
      "original-process",
      "--address",
      &daemon.endpoint,
    ]);
    assert!(!output.status.success());
    assert!(stderr(&output).contains("attachment refused"), "{}", stderr(&output));
    assert_eq!(daemon.attachments.lock().unwrap().len(), 2);
  }
}

fn resume_argv(text: &str) -> Vec<String> {
  let command =
    text.lines().find_map(|line| line.strip_prefix("needy: resume: ")).expect("resume command must be available before the client exits");
  shell_words::split(command).unwrap()
}

#[test]
fn the_printed_resume_command_preserves_saved_connection_and_read_only_access() {
  use std::os::unix::fs::PermissionsExt as _;
  let home = Home::new();
  let daemon = AttachmentDaemon::start(&home, None, None);
  let config = home.write(
    "saved {one,two}'s config.yaml",
    &serde_json::json!({
      "current_context": "local",
      "contexts": {"control": {
        "address": daemon.endpoint,
        "credential": "synthetic-resume-credential",
        "identity": {"client_id": "example-client", "name": "example-client", "access": "runs", "paired_at_ms": 1}
      }}
    })
    .to_string(),
  );
  std::fs::set_permissions(&config, std::fs::Permissions::from_mode(0o600)).unwrap();
  let first = home.run(&[
    "--config",
    config.to_str().unwrap(),
    "proc",
    "attach",
    "original-process",
    "--context",
    "control",
    "--read-only",
  ]);
  assert_eq!(first.status.code(), Some(255), "{}", stderr(&first));
  assert_eq!(stdout(&first), "before\n");
  let argv = resume_argv(&stderr(&first));
  assert_eq!(argv.first().map(String::as_str), Some("needy"));
  assert!(!stderr(&first).contains("synthetic-resume-credential"));
  // Execute the displayed arguments: losing either selection flag would
  // address the unconfigured local service rather than this original target.
  let resumed = home.needy().args(&argv[1..]).output().unwrap();
  assert_eq!(resumed.status.code(), Some(7), "{}", stderr(&resumed));
  assert_eq!(stdout(&resumed), "after\n");
  let attachments = daemon.attachments.lock().unwrap();
  assert_eq!(attachments.len(), 2);
  assert!(attachments.iter().all(|attach| attach.process_id == "original-process" && attach.read_only && attach.replay));
}

#[test]
fn the_printed_resume_command_preserves_a_direct_address_and_credential_file() {
  use std::os::unix::fs::PermissionsExt as _;
  let home = Home::new();
  let daemon = AttachmentDaemon::start(&home, None, None);
  let credential = home.write("private credential", "synthetic-direct-credential");
  std::fs::set_permissions(&credential, std::fs::Permissions::from_mode(0o600)).unwrap();
  let first = home.run(&[
    "proc",
    "attach",
    "original-process",
    "--address",
    &daemon.endpoint,
    "--credential-file",
    credential.to_str().unwrap(),
  ]);
  assert_eq!(first.status.code(), Some(255), "{}", stderr(&first));
  let argv = resume_argv(&stderr(&first));
  assert!(!stderr(&first).contains("synthetic-direct-credential"));
  assert!(argv.windows(2).any(|pair| pair == ["--credential-file", credential.to_str().unwrap()]));
  let resumed = home.needy().args(&argv[1..]).output().unwrap();
  assert_eq!(resumed.status.code(), Some(7), "{}", stderr(&resumed));
  assert_eq!(stdout(&resumed), "after\n");
}

#[test]
fn a_resume_command_is_available_before_a_client_is_killed() {
  let home = Home::new();
  let _cleanup = processes::Cleanup(home.path().to_path_buf());
  let _daemon = Daemon::start(&home);
  let run = create_run(&home, NATIVE_PROFILE);
  let starts = home.path().join("resume-starts");
  let _processes = FixtureProcesses(vec![starts.clone()]);
  let script = format!(
    "echo $$ >> {}; stty -echo; echo resume-ready; IFS= read -r value; printf 'resumed:%s\\n' \"$value\"; exit 7",
    shell_words::quote(&starts.display().to_string()),
  );
  let started = home.run(&["run", "exec", "-d", "-t", &run, "--", "sh", "-c", &script]);
  assert!(started.status.success(), "{}", stderr(&started));
  let process = stdout(&started).trim().to_string();
  let pid = wait_for_fixture_pid(&starts);
  let output_path = home.path().join("resume-output");
  let hint_path = home.path().join("resume-hint");
  let child = home
    .needy()
    .args(["proc", "attach", &process])
    .stdin(Stdio::piped())
    .stdout(std::fs::File::create(&output_path).unwrap())
    .stderr(std::fs::File::create(&hint_path).unwrap())
    .spawn()
    .unwrap();
  let mut attached = ChildGuard(Some(child));
  let deadline = Instant::now() + Duration::from_secs(20);
  while !std::fs::read_to_string(&output_path).unwrap().contains("resume-ready") {
    assert!(attached.0.as_mut().unwrap().try_wait().unwrap().is_none());
    assert!(Instant::now() < deadline, "attachment did not open");
    std::thread::sleep(Duration::from_millis(20));
  }
  let argv = resume_argv(&std::fs::read_to_string(&hint_path).unwrap());
  kill(attached.0.as_ref().unwrap().id(), "KILL");
  attached.0.take().unwrap().wait().unwrap();
  assert!(!gone_now(pid), "killing the client killed its original process");
  let child = home.needy().args(&argv[1..]).stdin(Stdio::piped()).stdout(Stdio::piped()).stderr(Stdio::piped()).spawn().unwrap();
  let mut resumed = ChildGuard(Some(child));
  resumed.0.as_mut().unwrap().stdin.as_mut().unwrap().write_all(b"same-process\n").unwrap();
  let output = exited(resumed.0.take().unwrap());
  assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
  assert!(stdout(&output).contains("resumed:same-process"), "{}", stdout(&output));
  assert_eq!(std::fs::read_to_string(&starts).unwrap().lines().collect::<Vec<_>>(), [pid.to_string()]);
}

// ROOT CAUSE:
//
// If control gracefully restarted, an established attachment exited with 255
// because its explicit shutdown reason bypassed the transport reconnect loop.
// The same CLI must attach to the original process, never execute it again.
#[test]
fn an_attachment_survives_control_restart_and_returns_the_original_process_exit() {
  let home = Home::new();
  let _cleanup = processes::Cleanup(home.path().to_path_buf());
  let mut daemon = Daemon::start(&home);
  let run = create_run(&home, NATIVE_PROFILE);
  let starts = home.path().join("process-starts");
  let finish = home.path().join("finish");
  let _processes = FixtureProcesses(vec![starts.clone()]);
  let script = format!(
    "echo $$ >> {}; stty -echo; echo before-restart; IFS= read -r first; echo first-read; while [ ! -e {} ]; do sleep 0.05; done; echo after-restart; IFS= read -r second; printf 'received:%s:%s\\n' \"$first\" \"$second\"; exit 7",
    shell_words::quote(&starts.display().to_string()),
    shell_words::quote(&finish.display().to_string()),
  );
  let started = home.needy().args(["run", "exec", "-d", "-t", &run, "--", "sh", "-c", &script]).output().unwrap();
  assert!(started.status.success(), "{}", stderr(&started));
  let process = stdout(&started).trim().to_string();
  let pid = wait_for_fixture_pid(&starts);
  let output_path = home.path().join("attachment-output");
  let child = home
    .needy()
    .args(["proc", "attach", &process])
    .stdin(Stdio::piped())
    .stdout(std::fs::File::create(&output_path).unwrap())
    .stderr(Stdio::piped())
    .spawn()
    .unwrap();
  let mut attached = ChildGuard(Some(child));
  let deadline = Instant::now() + Duration::from_secs(20);
  while !std::fs::read_to_string(&output_path).unwrap().contains("before-restart") {
    assert!(attached.0.as_mut().unwrap().try_wait().unwrap().is_none(), "attachment exited before its first output");
    assert!(Instant::now() < deadline, "attachment never received the original process's output");
    std::thread::sleep(Duration::from_millis(20));
  }
  attached.0.as_mut().unwrap().stdin.as_mut().unwrap().write_all(b"one\n").unwrap();
  while !std::fs::read_to_string(&output_path).unwrap().contains("first-read") {
    assert!(Instant::now() < deadline, "the original process did not receive its first input");
    std::thread::sleep(Duration::from_millis(20));
  }

  kill(daemon.child.id(), "TERM");
  daemon.child.wait().unwrap();
  // Keep discovery absent through at least one 500 ms reconnect attempt.
  std::thread::sleep(Duration::from_secs(1));
  assert!(!gone_now(pid), "control detach killed the original process");
  assert!(attached.0.as_mut().unwrap().try_wait().unwrap().is_none(), "control detach ended the attachment CLI");

  let _restarted = Daemon::start(&home);
  std::fs::write(&finish, "finish").unwrap();
  let deadline = Instant::now() + Duration::from_secs(20);
  while !std::fs::read_to_string(&output_path).unwrap().contains("after-restart") {
    assert!(attached.0.as_mut().unwrap().try_wait().unwrap().is_none(), "the CLI exited before reattaching");
    assert!(Instant::now() < deadline, "the attachment never resumed");
    std::thread::sleep(Duration::from_millis(20));
  }
  attached.0.as_mut().unwrap().stdin.as_mut().unwrap().write_all(b"two\n").unwrap();
  let output = exited(attached.0.take().unwrap());
  let text = std::fs::read_to_string(&output_path).unwrap();
  assert_eq!(output.status.code(), Some(7), "{}", stderr(&output));
  assert!(text.contains("after-restart"), "{text}");
  assert!(text.contains("received:one:two"), "sent input must not be replayed: {text}");
  assert_eq!(std::fs::read_to_string(&starts).unwrap().lines().collect::<Vec<_>>(), [pid.to_string()]);
  assert!(!stderr(&output).contains("process.outcome_unknown"), "{}", stderr(&output));
}
