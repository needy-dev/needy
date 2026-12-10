use needy_api_client::proto::v1::{self, ExecStart, WindowSize};
use needy_api_server::control::{ExecOpen, ExecOutput, Processes};
use tokio_stream::StreamExt as _;

#[derive(Default)]
struct Inventory {
  late: bool,
}

#[async_trait::async_trait]
impl needy_api_client::Executor for Inventory {
  async fn exec(&self, _: tokio::sync::mpsc::Receiver<v1::ExecRequest>) -> Result<needy_api_client::Responses, tonic::Status> {
    Err(tonic::Status::unimplemented("inventory only"))
  }

  async fn list_processes(&self, _: v1::ListProcessesRequest) -> Result<v1::ListProcessesResponse, tonic::Status> {
    if self.late {
      // Simulate a ready RPC whose synchronous decoding consumed the budget;
      // timeout(next()) alone cannot preempt this already-ready response.
      std::thread::sleep(std::time::Duration::from_secs(5));
    }
    let live = v1::ProcessInfo {
      process_id: "live".into(),
      running: true,
      tty: true,
      origin: v1::Origin::Cli.into(),
      ..Default::default()
    };
    Ok(v1::ListProcessesResponse {
      processes: vec![
        live.clone(),
        v1::ProcessInfo {
          process_id: "pipe".into(),
          tty: false,
          ..live.clone()
        },
        v1::ProcessInfo {
          process_id: "ended".into(),
          running: false,
          ..live.clone()
        },
        v1::ProcessInfo {
          process_id: "internal".into(),
          origin: v1::Origin::Files.into(),
          ..live.clone()
        },
        v1::ProcessInfo {
          process_id: "unsupported".into(),
          attachable: Some(false),
          ..live
        },
      ],
    })
  }

  async fn kill_process(&self, _: v1::KillProcessRequest) -> Result<(), tonic::Status> {
    Err(tonic::Status::unimplemented("inventory only"))
  }
}

#[tokio::test]
async fn discovery_excludes_pipes_ended_internal_and_unheld_processes() {
  let mut started = crate::testing::daemon().await;
  started.daemon.local = crate::pool::Instance::actor("inventory", std::sync::Arc::new(Inventory::default()));
  let list = started.daemon.terminals().await.unwrap();
  started.daemon.shutdown().await;
  assert_eq!(list.terminals.len(), 1, "{list:?}");
  assert_eq!(list.terminals[0].process.process, "live");
  assert_eq!(list.terminals[0].process.title, None, "older owners without title still list");
}

#[tokio::test]
async fn inventory_deadline_covers_metadata_processing_after_a_ready_reply() {
  let mut started = crate::testing::daemon().await;
  started.daemon.local = crate::pool::Instance::actor("inventory", std::sync::Arc::new(Inventory { late: true }));
  let list = started.daemon.terminals().await.unwrap();
  started.daemon.shutdown().await;
  assert!(list.terminals.is_empty(), "a reply beyond the whole-RPC deadline must not enter metadata processing");
  assert!(!list.issues.is_empty(), "deadline exhaustion must be visible");
}

#[tokio::test]
async fn an_unseen_registered_runner_is_an_explicit_unavailable_source() {
  use needy_api_server::control::{MintRunnerCredential, Runners};
  let started = crate::testing::daemon().await;
  Runners::mint_credential(
    &started.daemon,
    MintRunnerCredential {
      name: "unseen".into(),
      ttl_ms: 60_000,
      ..Default::default()
    },
  )
  .await
  .unwrap();
  let list = started.daemon.terminals().await.unwrap();
  started.daemon.shutdown().await;
  assert!(list.issues.iter().any(|i| i.source == "runner unseen"), "{list:?}");
}

#[tokio::test]
// Source: xterm patch 412 OSC commands, matching the terminal owner's parser:
// https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-412/ctlseqs.txt#L2012
// Reference: https://invisible-island.net/xterm/ctlseqs/ctlseqs.html
async fn discovery_returns_native_terminal_title_and_attachable_target() {
  let started = crate::testing::daemon().await;
  let daemon = &started.daemon;
  let spec = ExecStart {
    argv: vec![
      "sh".into(),
      "-c".into(),
      r"printf '\033]2;review changes\007'; exec sleep 300".into(),
    ],
    tty: Some(WindowSize { rows: 24, cols: 80 }),
    detach: true,
    origin: v1::Origin::Cli.into(),
    ..Default::default()
  }
  .try_into()
  .unwrap();
  let mut output = daemon.exec(ExecOpen::Start(spec), Box::pin(tokio_stream::pending())).await.unwrap();
  let mut id = String::new();
  while let Some(event) = output.next().await {
    match event.unwrap() {
      ExecOutput::Started(started) => id = started.process,
      ExecOutput::Stdout(_) => break,
      _ => {}
    }
  }
  drop(output);
  let list = daemon.terminals().await.unwrap();
  daemon.kill(&id, "SIGKILL", needy_core::types::Principal::Operator).await.unwrap();
  daemon.shutdown().await;
  assert_eq!(list.terminals.len(), 1, "{list:?}");
  assert_eq!(list.terminals[0].process.title.as_deref(), Some("review changes"));
  assert_eq!(list.terminals[0].target, needy_api_server::control::TerminalTarget::Process(id));
  assert!(list.issues.is_empty(), "{list:?}");
}
