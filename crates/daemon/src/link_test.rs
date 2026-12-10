//! The control plane and a runner in one process: the runner dials the
//! control plane's socket (through a proxy a test can cut), and a client
//! runs commands on the runner through the control plane.

use std::collections::BTreeMap;

use std::time::Duration;

use needy_api_client::exec::{Event, ExecStream};
use needy_api_client::proto::v1::{
  CreateJoinTokenRequest, ExecStart, KillProcessRequest, ListProcessesRequest, Origin, ProcessInfo, RemoveRunnerRequest, WindowSize,
};
use needy_api_client::{Client, Error, Kind};
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::runner::{Config, Runner};
use crate::testing::{self, Proxy, Served};

const CONTROL_TOKEN: &str = "control-secret";

/// A control plane, a runner `mac` joined to it through a proxy, and an
/// operator's client. The runner stops when `stop` is cancelled.
struct Setup {
  served: Served,
  proxy: Proxy,
  stop: CancellationToken,
  runner: JoinHandle<anyhow::Result<()>>,
  _runner_state: tempfile::TempDir,
}

impl Setup {
  async fn start() -> Self {
    let served = testing::serve(testing::daemon().await, Some(CONTROL_TOKEN)).await;
    let proxy = Proxy::start(served.dir(), &served.endpoint);
    let state = tempfile::tempdir().unwrap();
    let request = CreateJoinTokenRequest {
      ttl_ms: 60_000,
      uses: 1,
      ..Default::default()
    };
    let token = operator(&served).runners().create_join_token(request).await.unwrap().into_inner().token;
    let config = Config {
      state_dir: state.path().to_path_buf(),
      control: Some(proxy.endpoint.clone()),
      join_token: Some(token),
      credential: None,
      name: "mac".into(),
      capabilities: crate::testing::capabilities("executor(native)"),
      labels: BTreeMap::new(),
      grace: crate::runner::DISCONNECT_GRACE,
      activity_hook: None,
      ephemeral: false,
      actor: None,
    };
    let runner = Runner::start(config).await.unwrap();
    let stop = CancellationToken::new();
    let runner = tokio::spawn(runner.serve(stop.clone()));
    let setup = Self {
      served,
      proxy,
      stop,
      runner,
      _runner_state: state,
    };
    setup.connected().await;
    setup
  }

  fn client(&self) -> Client {
    operator(&self.served)
  }

  /// Waits until the runner's control stream is open.
  async fn connected(&self) {
    let client = self.client();
    eventually("the runner connects", async || list(&client, "mac").await.is_ok()).await;
  }
}

impl Drop for Setup {
  fn drop(&mut self) {
    self.stop.cancel();
  }
}

fn operator(served: &Served) -> Client {
  served.client.clone().with_token(CONTROL_TOKEN).unwrap()
}

// ROOT CAUSE:
// Inventory deadlines cancelled ask before its trailing take(id), retaining
// an unanswered sender on a live link on every refresh.
#[tokio::test]
async fn cancelled_unary_inventory_releases_runner_reply_ownership() {
  let (tx, mut rx) = tokio::sync::mpsc::channel(4);
  let link = std::sync::Arc::new(super::Link {
    id: 1,
    runner: "runner-a".into(),
    tasks: tx,
    next: std::sync::atomic::AtomicU64::new(1),
    pending: std::sync::Mutex::new(Default::default()),
    closed: CancellationToken::new(),
  });
  let caller = link.clone();
  let request =
    tokio::spawn(
      async move { caller.ask(needy_api_client::proto::v1::runner_task::Kind::ListProcesses(ListProcessesRequest::default())).await },
    );
  rx.recv().await.unwrap();
  request.abort();
  assert!(request.await.unwrap_err().is_cancelled());
  let cancelled = link.pending().len();
  let timed_out = tokio::time::timeout(
    Duration::from_millis(10),
    link.ask(needy_api_client::proto::v1::runner_task::Kind::ListProcesses(ListProcessesRequest::default())),
  )
  .await;
  assert!(timed_out.is_err());
  assert!(!link.closed.is_cancelled());
  assert_eq!(cancelled, 0, "cancelled request retained its reply");
  assert!(link.pending().is_empty(), "timed-out request retained its reply");
}

async fn list(client: &Client, runner: &str) -> Result<Vec<ProcessInfo>, tonic::Status> {
  let request = ListProcessesRequest {
    runner: runner.into(),
    ..Default::default()
  };
  Ok(client.processes().list_processes(request).await?.into_inner().processes)
}

/// Waits until `check` holds, for at most 10 s.
async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
  let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
  while !check().await {
    assert!(tokio::time::Instant::now() < deadline, "{what}");
    tokio::time::sleep(Duration::from_millis(20)).await;
  }
}

fn on_runner(runner: &str, argv: &[&str]) -> ExecStart {
  ExecStart {
    argv: argv.iter().map(|a| a.to_string()).collect(),
    runner: runner.into(),
    origin: Origin::Cli.into(),
    ..Default::default()
  }
}

/// Reads events until the process exits or the stream fails.
async fn drain(stream: &mut ExecStream) -> (Vec<Event>, Option<Error>) {
  let mut events = Vec::new();
  loop {
    match stream.next().await {
      Ok(Some(event)) => {
        let exited = matches!(event, Event::Exited(_));
        events.push(event);
        if exited {
          return (events, None);
        }
      }
      Ok(None) => return (events, None),
      Err(e) => return (events, Some(e)),
    }
  }
}

fn output(events: &[Event]) -> String {
  let bytes: Vec<u8> = events
    .iter()
    .flat_map(|e| match e {
      Event::Stdout(b) => b.clone(),
      _ => Vec::new(),
    })
    .collect();
  String::from_utf8_lossy(&bytes).into_owned()
}

#[tokio::test]
// Source: xterm patch 412 OSC commands, matching the terminal owner's parser:
// https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-412/ctlseqs.txt#L2012
// Reference: https://invisible-island.net/xterm/ctlseqs/ctlseqs.html
async fn terminal_discovery_reports_runner_titles_and_disconnected_sources() {
  let setup = Setup::start().await;
  let client = setup.client();
  let mut stream = ExecStream::start(
    &client,
    ExecStart {
      tty: Some(WindowSize { rows: 24, cols: 80 }),
      detach: true,
      ..on_runner(
        "mac",
        &[
          "sh",
          "-c",
          r"printf '\033]2;runner review\007'; exec sleep 300",
        ],
      )
    },
  )
  .await
  .unwrap();
  let mut id = String::new();
  loop {
    match stream.next().await.unwrap().unwrap() {
      Event::Started(started) => id = started.process_id,
      Event::Stdout(_) => break,
      _ => {}
    }
  }
  drop(stream);
  let list = client.processes().list_terminals(needy_api_client::proto::v1::ListTerminalsRequest {}).await.unwrap().into_inner();
  client
    .processes()
    .kill_process(KillProcessRequest {
      process_id: id.clone(),
      signal: "SIGKILL".into(),
    })
    .await
    .unwrap();
  let terminal = list.terminals.iter().find(|t| t.process.as_ref().is_some_and(|p| p.process_id == id)).expect("runner terminal listed");
  assert_eq!(terminal.process.as_ref().unwrap().title.as_deref(), Some("runner review"));
  assert_eq!(terminal.runner, "mac");
  setup.stop.cancel();
  eventually("runner disconnects", async || setup.served.daemon().links.get("mac").is_none()).await;
  let list = client.processes().list_terminals(needy_api_client::proto::v1::ListTerminalsRequest {}).await.unwrap().into_inner();
  assert!(list.issues.iter().any(|i| i.source == "runner mac" && i.message == "not connected"), "{list:?}");
  client.runners().remove_runner(RemoveRunnerRequest { name: "mac".into() }).await.unwrap();
  let list = client.processes().list_terminals(needy_api_client::proto::v1::ListTerminalsRequest {}).await.unwrap().into_inner();
  assert!(!list.issues.iter().any(|i| i.source == "runner mac"), "removed registrations are not unavailable sources");
}

#[tokio::test]
async fn a_command_on_a_runner_streams_its_output_exit_code_and_signal() {
  let setup = Setup::start().await;
  let client = setup.client();

  let out =
    ExecStream::start(&client, on_runner("mac", &["sh", "-c", "echo out; echo err >&2; exit 3"])).await.unwrap().run(None).await.unwrap();
  let mut killed = ExecStream::start(&client, on_runner("mac", &["sh", "-c", "kill -TERM $$"])).await.unwrap();
  let (events, _) = drain(&mut killed).await;

  assert_eq!((out.stdout.as_slice(), out.stderr.as_slice(), out.exit.code), (&b"out\n"[..], &b"err\n"[..], Some(3)));
  let Some(Event::Started(started)) = events.first() else {
    panic!("{events:?}")
  };
  assert_eq!(started.executor, "mac");
  let Some(Event::Exited(exit)) = events.last() else {
    panic!("{events:?}")
  };
  assert_eq!((exit.code, exit.signal.as_str()), (None, "SIGTERM"));
}

#[tokio::test]
async fn a_terminal_on_a_runner_gets_its_size_input_and_resizes() {
  let setup = Setup::start().await;
  let start = ExecStart {
    tty: Some(WindowSize {
      rows: 30,
      cols: 100,
    }),
    ..on_runner(
      "mac",
      &[
        "sh",
        "-c",
        "stty size; read line; stty size; echo got $line",
      ],
    )
  };

  let mut stream = ExecStream::start(&setup.client(), start).await.unwrap();
  let input = stream.input();
  let mut seen = String::new();
  while !seen.contains("30 100") {
    match stream.next().await.unwrap() {
      Some(Event::Stdout(bytes)) => seen.push_str(&String::from_utf8_lossy(&bytes)),
      Some(_) => {}
      None => panic!("the stream ended: {seen:?}"),
    }
  }
  input
    .resize(WindowSize {
      rows: 40,
      cols: 120,
    })
    .await
    .unwrap();
  input.stdin(b"hello\n".to_vec()).await.unwrap();
  let (events, error) = drain(&mut stream).await;

  assert!(error.is_none(), "{error:?}");
  let rest = output(&events);
  assert!(rest.contains("40 120") && rest.contains("got hello"), "{rest:?}");
}

#[tokio::test]
async fn a_detached_process_on_a_runner_is_listed_attached_and_killed() {
  let setup = Setup::start().await;
  let client = setup.client();
  let start = ExecStart {
    detach: true,
    no_stdin: true,
    ..on_runner("mac", &["sh", "-c", "echo ready; exec sleep 600"])
  };

  let mut started = ExecStream::start(&client, start).await.unwrap();
  let Some(Event::Started(process)) = started.next().await.unwrap() else {
    panic!("no start")
  };
  drop(started);
  let listed = list(&client, "mac").await.unwrap();
  let mut attached = ExecStream::attach(
    &client,
    needy_api_client::proto::v1::ExecAttach {
      process_id: process.process_id.clone(),
      replay: true,
      ..Default::default()
    },
  )
  .await
  .unwrap();
  let mut replayed = String::new();
  while !replayed.contains("ready") {
    if let Some(Event::Stdout(bytes)) = attached.next().await.unwrap() {
      replayed.push_str(&String::from_utf8_lossy(&bytes));
    }
  }
  let kill = KillProcessRequest {
    process_id: process.process_id.clone(),
    signal: "SIGKILL".into(),
  };
  client.processes().kill_process(kill).await.unwrap();
  let (events, _) = drain(&mut attached).await;

  let listed = listed.iter().find(|p| p.process_id == process.process_id).expect("listed");
  assert!(listed.running);
  assert_eq!(listed.executor, "mac");
  let Some(Event::Exited(exit)) = events.last() else {
    panic!("{events:?}")
  };
  assert_eq!(exit.signal, "SIGKILL");
}

#[tokio::test]
async fn a_command_a_runner_cannot_start_is_refused_as_on_any_executor() {
  let setup = Setup::start().await;

  let error = ExecStream::start(&setup.client(), on_runner("mac", &["needy-no-such-command"])).await.err().unwrap();

  assert_eq!(error.kind(), Kind::Failed, "{error}");
  assert_eq!(error.diagnostic().unwrap().reason, "process.start_failed");
}

#[tokio::test]
async fn cwd_failure_has_the_same_typed_cause_through_a_runner_and_the_control_host() {
  let setup = Setup::start().await;
  let missing = setup.served.dir().join("missing-workspace").display().to_string();
  for runner in ["", "mac"] {
    let start = ExecStart {
      cwd: missing.clone(),
      ..on_runner(runner, &["sh", "-c", "true"])
    };
    let error = ExecStream::start(&setup.client(), start).await.err().expect("missing cwd is refused");
    assert_eq!(error.kind(), Kind::Failed);
    let diagnostic = error.diagnostic().expect("typed cwd failure crosses every hop");
    assert_eq!(diagnostic.reason, "process.cwd_invalid");
    assert_eq!(diagnostic.facts.get("cwd"), Some(&missing));
    assert_eq!(diagnostic.facts.get("program").map(String::as_str), Some("sh"));
    assert_eq!(diagnostic.facts.get("executor").map(String::as_str), Some(if runner.is_empty() { "local" } else { "mac" }));
    assert_eq!(diagnostic.facts.get("runner").map(String::as_str), if runner.is_empty() { None } else { Some("mac") });
  }
}

#[tokio::test]
async fn a_runner_that_is_not_connected_fails_at_once() {
  let setup = Setup::start().await;
  let client = setup.client();
  let started = tokio::time::Instant::now();

  let exec = ExecStream::start(&client, on_runner("ghost", &["true"])).await.err().unwrap();
  let listed = list(&client, "ghost").await.unwrap_err();

  assert!(started.elapsed() < Duration::from_secs(2), "{:?}", started.elapsed());
  assert_eq!((exec.kind(), exec.to_string().as_str()), (Kind::Unavailable, "runner ghost is not connected"));
  assert_eq!((listed.code(), listed.message()), (tonic::Code::Unavailable, "runner ghost is not connected"));
}

// ROOT CAUSE:
//
// If `needy exec --runner` came right after the runner joined (the e2e
// harness's Windows runner, once: exit 1 instead of the command's 5), it
// failed with "runner ... is not connected", because a runner is online in
// `runner ls` from its join and heartbeats, while its control stream, which
// an exec needs, opens a moment later, and later again after a reconnect.
//
// Before the fix, an exec on an online runner without its control stream
// failed at once.
// The fix waits for that runner's control stream, up to one heartbeat
// interval; a runner that is not online still fails at once.
#[tokio::test]
async fn a_command_on_an_online_runner_waits_for_its_control_stream() {
  let setup = Setup::start().await;
  let client = setup.client();
  setup.proxy.down();
  let links = &setup.served.daemon().links;
  eventually("the runner disconnects", async || links.get("mac").is_none()).await;

  let exec = tokio::spawn({
    let client = client.clone();
    async move { ExecStream::start(&client, on_runner("mac", &["echo", "waited"])).await?.run(None).await }
  });
  tokio::time::sleep(Duration::from_millis(300)).await;
  setup.proxy.restore();

  let ran = tokio::time::timeout(Duration::from_secs(20), exec).await.expect("the exec waits too long").unwrap();
  assert_eq!(ran.map(|r| r.stdout).map_err(|e| e.to_string()), Ok(b"waited\n".to_vec()));
}

#[tokio::test]
async fn a_command_names_a_run_or_a_runner_not_both() {
  let setup = Setup::start().await;
  let start = ExecStart {
    run_id: "some-run".into(),
    ..on_runner("mac", &["true"])
  };

  let error = ExecStream::start(&setup.client(), start).await.err().unwrap();

  assert_eq!(error.kind(), Kind::Invalid, "{error}");
}

#[tokio::test]
async fn a_runner_connects_again_after_its_connection_drops_and_execs_in_flight_end() {
  let setup = Setup::start().await;
  let client = setup.client();
  let mut running = ExecStream::start(&client, on_runner("mac", &["sh", "-c", "echo up; exec sleep 600"])).await.unwrap();
  while !matches!(running.next().await.unwrap(), Some(Event::Stdout(_))) {}
  let detached = ExecStart {
    detach: true,
    no_stdin: true,
    ..on_runner("mac", &["sleep", "600"])
  };
  let mut stream = ExecStream::start(&client, detached).await.unwrap();
  let Some(Event::Started(survivor)) = stream.next().await.unwrap() else {
    panic!("no start")
  };
  drop(stream);

  setup.proxy.cut();
  let (_, ended) = drain(&mut running).await;
  setup.connected().await;
  let again = ExecStream::start(&client, on_runner("mac", &["echo", "back"])).await.unwrap().run(None).await.unwrap();

  let ended = ended.expect("the stream failed");
  assert_eq!(ended.kind(), Kind::Ended, "{ended}");
  assert_eq!(ended.to_string(), "the connection ended before the command exited: runner mac disconnected");
  assert_eq!(again.stdout, b"back\n");
  let listed = list(&client, "mac").await.unwrap();
  assert!(listed.iter().any(|p| p.process_id == survivor.process_id && p.running), "the detached process keeps running: {listed:?}");
}

#[tokio::test]
async fn a_removed_runner_loses_its_control_stream_and_stops() {
  let mut setup = Setup::start().await;
  let client = setup.client();

  client.runners().remove_runner(RemoveRunnerRequest { name: "mac".into() }).await.unwrap();
  let ended = tokio::time::timeout(Duration::from_secs(10), &mut setup.runner).await.expect("the runner stops").unwrap();
  let exec = ExecStream::start(&client, on_runner("mac", &["true"])).await.err().unwrap();

  let error = ended.unwrap_err().to_string();
  assert!(error.starts_with("the control plane refused this runner's credential"), "{error}");
  assert_eq!(exec.to_string(), "runner mac is not connected");
}

// ROOT CAUSE:
// A disconnected run executor returned a transport failure without proving
// whether work was dispatched. Callers need an explicit no-start guarantee
// before retrying; an expired pre-dispatch wait must never queue late work.
#[tokio::test]
async fn an_offline_run_executor_expires_without_dispatching_the_command() {
  use needy_api_server::control::Runs;
  let setup = Setup::start().await;
  let profile = r#"
actor: { driver: linux-firecracker }
executors:
  project: { runner: mac, unavailable_timeout: 100ms }
commands: [{ match: "**", to: project }]
"#;
  let run = Runs::create(setup.served.daemon(), testing::new_run(profile, setup.served.dir())).await.unwrap();
  setup.proxy.down();
  eventually("the runner disconnects", async || setup.served.daemon().links.get("mac").is_none()).await;
  let marker = setup.served.dir().join("must-not-execute");
  let client = setup.client();
  let error = ExecStream::start(
    &client,
    ExecStart {
      run_id: run.id.clone(),
      origin: Origin::Cli.into(),
      argv: vec!["touch".into(), marker.to_string_lossy().into_owned()],
      no_stdin: true,
      ..Default::default()
    },
  )
  .await
  .err()
  .expect("offline work must be refused");
  assert_eq!(error.kind(), Kind::Unavailable, "{error}");
  let diagnostic = error.diagnostic().expect("no-start evidence");
  assert_eq!(diagnostic.reason, "process.not_started");
  assert_eq!(diagnostic.facts.get("executor").map(String::as_str), Some("project"));
  assert!(error.to_string().contains("not started"));
  setup.proxy.restore();
  setup.connected().await;
  let output =
    ExecStream::start(&client, on_runner("mac", &["test", "!", "-e", marker.to_str().unwrap()])).await.unwrap().run(None).await.unwrap();
  assert_eq!(output.exit.code, Some(0), "expired work executed after reconnect");
}

// An attachment's admission timeout does not prove its existing process ended.
// It must remain retryable after the runner's normal pre-dispatch deadline.
#[tokio::test]
async fn an_attachment_can_retry_after_a_runner_rejoins_past_its_wait_deadline() {
  use needy_api_server::control::Runs;
  let setup = Setup::start().await;
  let profile = "actor: { driver: linux-firecracker }\nexecutors: { project: { runner: mac, unavailable_timeout: 1ms } }\ncommands: [{ match: '**', to: project }]";
  let run = Runs::create(setup.served.daemon(), testing::new_run(profile, setup.served.dir())).await.unwrap();
  let client = setup.client();
  let mut started = ExecStream::start(
    &client,
    ExecStart {
      run_id: run.id.clone(),
      origin: Origin::Cli.into(),
      detach: true,
      no_stdin: true,
      argv: vec!["sleep".into(), "300".into()],
      ..Default::default()
    },
  )
  .await
  .unwrap();
  let process = loop {
    if let Some(Event::Started(process)) = started.next().await.unwrap() {
      break process;
    }
  };
  drop(started);
  setup.proxy.down();
  eventually("runner disconnects", async || setup.served.daemon().links.get("mac").is_none()).await;
  let request = needy_api_client::proto::v1::ExecAttach {
    process_id: process.process_id.clone(),
    ..Default::default()
  };
  let error = ExecStream::attach(&client, request.clone()).await.err().expect("runner is offline past the deadline");
  let diagnostic = error.diagnostic().unwrap();
  let reconnectable = error.is_attachment_reconnectable();
  let not_started = error.not_started();
  setup.proxy.restore();
  setup.connected().await;
  let mut attached = ExecStream::attach(&client, request).await.unwrap();
  let Some(Event::Started(resumed)) = attached.next().await.unwrap() else {
    panic!("missing original process");
  };
  assert_eq!(resumed.process_id, process.process_id);
  assert_eq!(resumed.pid, process.pid);
  client
    .processes()
    .kill_process(KillProcessRequest {
      process_id: process.process_id,
      signal: "SIGKILL".into(),
    })
    .await
    .unwrap();
  let _finished = drain(&mut attached).await;
  assert_eq!(diagnostic.reason, "runner.not_connected");
  assert!(reconnectable);
  assert!(!not_started, "Attach cannot make a statement about process creation");
}

#[tokio::test]
async fn a_run_executor_reconnecting_before_its_deadline_starts_once() {
  use needy_api_server::control::Runs;
  let setup = Setup::start().await;
  let profile = r#"
actor: { driver: linux-firecracker }
executors:
  project: { runner: mac, unavailable_timeout: 5s }
commands: [{ match: "**", to: project }]
"#;
  let run = Runs::create(setup.served.daemon(), testing::new_run(profile, setup.served.dir())).await.unwrap();
  setup.proxy.down();
  eventually("the runner disconnects", async || setup.served.daemon().links.get("mac").is_none()).await;
  let client = setup.client();
  let pending = tokio::spawn(async move {
    ExecStream::start(
      &client,
      ExecStart {
        run_id: run.id,
        origin: Origin::Cli.into(),
        argv: vec!["printf".into(), "executed-once".into()],
        no_stdin: true,
        ..Default::default()
      },
    )
    .await
    .unwrap()
    .run(None)
    .await
    .unwrap()
  });
  tokio::time::sleep(Duration::from_millis(100)).await;
  assert!(!pending.is_finished(), "disconnected executor should be waited for");
  setup.proxy.restore();
  let output = tokio::time::timeout(Duration::from_secs(10), pending).await.unwrap().unwrap();
  assert_eq!(output.stdout, b"executed-once");
  assert_eq!(output.exit.code, Some(0));
}

// Stopping an invocation must cancel its pre-dispatch wait, rather than
// leave an RPC that can send work when its executor reconnects later.
#[tokio::test]
async fn stopping_a_run_cancels_a_pending_executor_connection() {
  use needy_api_server::control::{Runs, StopMode};
  let setup = Setup::start().await;
  let profile = r#"
actor: { driver: linux-firecracker }
executors:
  project: { runner: mac, unavailable_timeout: 30s }
commands: [{ match: "**", to: project }]
"#;
  let run = Runs::create(setup.served.daemon(), testing::new_run(profile, setup.served.dir())).await.unwrap();
  setup.proxy.down();
  eventually("the runner disconnects", async || setup.served.daemon().links.get("mac").is_none()).await;
  let client = setup.client();
  let id = run.id.clone();
  let pending = tokio::spawn(async move {
    ExecStream::start(
      &client,
      ExecStart {
        run_id: id,
        origin: Origin::Cli.into(),
        argv: vec!["true".into()],
        no_stdin: true,
        ..Default::default()
      },
    )
    .await
    .err()
    .expect("stopped invocation must not execute")
  });
  tokio::time::sleep(Duration::from_millis(100)).await;
  assert!(!pending.is_finished());
  Runs::stop(setup.served.daemon(), &run.id, needy_core::types::Principal::Operator, StopMode::Now).await.unwrap();
  let error = tokio::time::timeout(Duration::from_secs(2), pending).await.expect("stop left the command waiting for reconnection").unwrap();
  assert_eq!(error.kind(), Kind::Unavailable);
  setup.proxy.restore();
  setup.connected().await;
}

/// Empirical WAN RTT benchmark & regression test for `ExecTask.initial`
/// piggyback: puts an 80ms one-way (160ms RTT) latency proxy between the
/// control daemon and runner and
/// proves that `ExecStream::start` completes in ~1 RTT (~165ms) rather than
/// 2 RTTs (~330ms).
#[tokio::test]
async fn piggyback_exec_completes_in_single_wan_rtt() {
  use tokio::io::{AsyncReadExt, AsyncWriteExt};
  use tokio::net::{UnixListener, UnixStream};

  let one_way = Duration::from_millis(80); // 160ms WAN RTT
  let served = testing::serve(testing::daemon().await, Some(CONTROL_TOKEN)).await;
  let upstream_path = served.endpoint.strip_prefix("unix:").expect("unix endpoint").to_string();
  let proxy_path = served.dir().join("wan-proxy.sock");
  let listener = UnixListener::bind(&proxy_path).unwrap();
  let proxy_stop = CancellationToken::new();
  let stop_accept = proxy_stop.clone();

  // True pipelined propagation-delay forwarder: each chunk is delivered
  // `delay` after it was read, in FIFO order, without head-of-line blocking
  // subsequent reads (modeling real fiber propagation delay).
  let forward_delayed = |mut reader: tokio::net::unix::OwnedReadHalf, mut writer: tokio::net::unix::OwnedWriteHalf, delay: Duration| async move {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
    let writer_task = tokio::spawn(async move {
      while let Some((deliver_at, chunk)) = rx.recv().await {
        tokio::time::sleep_until(deliver_at).await;
        if writer.write_all(&chunk).await.is_err() {
          break;
        }
      }
    });
    let mut buf = vec![0u8; 64 * 1024];
    loop {
      let n = match reader.read(&mut buf).await {
        Ok(0) | Err(_) => break,
        Ok(n) => n,
      };
      if tx.send((tokio::time::Instant::now() + delay, buf[..n].to_vec())).is_err() {
        break;
      }
    }
    drop(tx);
    let _ = writer_task.await;
  };

  let proxy_task = tokio::spawn(async move {
    loop {
      let accepted = tokio::select! {
        res = listener.accept() => res,
        () = stop_accept.cancelled() => break,
      };
      let Ok((client_stream, _)) = accepted else {
        break;
      };
      let upstream_path = upstream_path.clone();
      tokio::spawn(async move {
        let Ok(server_stream) = UnixStream::connect(&upstream_path).await else {
          return;
        };
        let (cr, cw) = client_stream.into_split();
        let (sr, sw) = server_stream.into_split();
        tokio::join!(forward_delayed(cr, sw, one_way), forward_delayed(sr, cw, one_way));
      });
    }
  });

  let state = tempfile::tempdir().unwrap();
  let token = operator(&served)
    .runners()
    .create_join_token(CreateJoinTokenRequest {
      ttl_ms: 60_000,
      uses: 1,
      ..Default::default()
    })
    .await
    .unwrap()
    .into_inner()
    .token;

  let config = Config {
    state_dir: state.path().to_path_buf(),
    control: Some(format!("unix:{}", proxy_path.display())),
    join_token: Some(token),
    credential: None,
    name: "wan-mac".into(),
    capabilities: crate::testing::capabilities("executor(native)"),
    labels: BTreeMap::new(),
    grace: crate::runner::DISCONNECT_GRACE,
    activity_hook: None,
    ephemeral: false,
    actor: None,
  };
  let runner = Runner::start(config).await.unwrap();
  let stop = CancellationToken::new();
  let runner_task = tokio::spawn(runner.serve(stop.clone()));
  let client = operator(&served);
  eventually("wan runner connects", async || list(&client, "wan-mac").await.is_ok()).await;

  // Warm one command so HTTP/2 connection is steady-state.
  let warm = ExecStream::start(&client, on_runner("wan-mac", &["true"])).await.unwrap().run(None).await.unwrap();
  assert_eq!(warm.exit.code, Some(0));

  let mut start_ms = Vec::new();
  let mut total_ms = Vec::new();
  for _ in 0..8 {
    let t0 = std::time::Instant::now();
    let stream = ExecStream::start(&client, on_runner("wan-mac", &["true"])).await.unwrap();
    let t_start = t0.elapsed();
    let out = stream.run(None).await.unwrap();
    let t_total = t0.elapsed();
    assert_eq!(out.exit.code, Some(0));
    start_ms.push(t_start.as_secs_f64() * 1000.0);
    total_ms.push(t_total.as_secs_f64() * 1000.0);
  }
  start_ms.sort_by(|a, b| a.total_cmp(b));
  total_ms.sort_by(|a, b| a.total_cmp(b));
  let p50_start = start_ms[start_ms.len() / 2];
  let p50_total = total_ms[total_ms.len() / 2];
  eprintln!(
    "[160ms WAN RTT bench] ExecStream::start p50={p50_start:.1}ms (min={:.1}ms max={:.1}ms) | full start+exit p50={p50_total:.1}ms",
    start_ms[0],
    start_ms[start_ms.len() - 1]
  );
  // With 160ms RTT: 2-RTT doorbell takes >= 320ms; 1-RTT piggyback completes in ~165-190ms.
  assert!(p50_start < 250.0, "expected 1-RTT piggyback start (<250ms at 160ms RTT), got p50={p50_start:.1}ms");

  stop.cancel();
  proxy_stop.cancel();
  let _ = runner_task.await;
  let _ = proxy_task.await;
}

#[cfg(unix)]
#[tokio::test]
async fn fs_task_initial_piggyback_completes_mount_in_one_wan_rtt() {
  use needy_api_client::proto::v1::{FsLockMode, FsLookup, FsMount, SessionRequest, session_request, session_response};
  use tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
  use tokio::net::{UnixListener, UnixStream};

  let served = testing::serve(testing::daemon().await, Some(CONTROL_TOKEN)).await;
  let upstream_path = served.endpoint.strip_prefix("unix:").expect("unix endpoint").to_string();

  let proxy_dir = tempfile::tempdir().unwrap();
  let proxy_path = proxy_dir.path().join("delayed-fs.sock");
  let listener = UnixListener::bind(&proxy_path).unwrap();
  let one_way = Duration::from_millis(80); // 160ms RTT
  let proxy_stop = CancellationToken::new();
  let stop_accept = proxy_stop.clone();

  let forward_delayed = |mut reader: tokio::net::unix::OwnedReadHalf, mut writer: tokio::net::unix::OwnedWriteHalf, delay: Duration| async move {
    let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(tokio::time::Instant, Vec<u8>)>();
    let writer_task = tokio::spawn(async move {
      while let Some((due, chunk)) = rx.recv().await {
        tokio::time::sleep_until(due).await;
        if writer.write_all(&chunk).await.is_err() {
          break;
        }
      }
    });
    let mut buf = vec![0u8; 64 * 1024];
    loop {
      let n = match reader.read(&mut buf).await {
        Ok(0) | Err(_) => break,
        Ok(n) => n,
      };
      if tx.send((tokio::time::Instant::now() + delay, buf[..n].to_vec())).is_err() {
        break;
      }
    }
    drop(tx);
    let _ = writer_task.await;
  };

  let proxy_task = tokio::spawn(async move {
    loop {
      let accepted = tokio::select! {
        res = listener.accept() => res,
        () = stop_accept.cancelled() => break,
      };
      let Ok((client_stream, _)) = accepted else {
        break;
      };
      let upstream_path = upstream_path.clone();
      tokio::spawn(async move {
        let Ok(server_stream) = UnixStream::connect(&upstream_path).await else {
          return;
        };
        let (cr, cw) = client_stream.into_split();
        let (sr, sw) = server_stream.into_split();
        tokio::join!(forward_delayed(cr, sw, one_way), forward_delayed(sr, cw, one_way));
      });
    }
  });

  let state = tempfile::tempdir().unwrap();
  let token = operator(&served)
    .runners()
    .create_join_token(CreateJoinTokenRequest {
      ttl_ms: 60_000,
      uses: 1,
      ..Default::default()
    })
    .await
    .unwrap()
    .into_inner()
    .token;

  let config = Config {
    state_dir: state.path().to_path_buf(),
    control: Some(format!("unix:{}", proxy_path.display())),
    join_token: Some(token),
    credential: None,
    name: "wan-fs".into(),
    capabilities: crate::testing::capabilities("executor(native)"),
    labels: BTreeMap::new(),
    grace: crate::runner::DISCONNECT_GRACE,
    activity_hook: None,
    ephemeral: false,
    actor: None,
  };
  let runner = Runner::start(config).await.unwrap();
  let stop = CancellationToken::new();
  let runner_task = tokio::spawn(runner.serve(stop.clone()));
  let client = operator(&served);
  eventually("wan fs runner connects", async || list(&client, "wan-fs").await.is_ok()).await;

  let workspace = tempfile::tempdir().unwrap();
  std::fs::write(workspace.path().join("probe.txt"), b"ok").unwrap();

  let mut mount_ms = Vec::new();
  for i in 0..5u64 {
    let (tx, mut rx) = client.fs_session().await.unwrap();
    let t0 = std::time::Instant::now();
    tx.send(SessionRequest {
      id: 1,
      body: Some(session_request::Body::Mount(FsMount {
        executor: "wan-fs".into(),
        source: workspace.path().to_string_lossy().into_owned(),
        target: "/workspace".into(),
        writable: true,
        lock_mode: FsLockMode::Local as i32,
        ..Default::default()
      })),
    })
    .await
    .unwrap();
    let resp = rx.message().await.unwrap().unwrap();
    let elapsed = t0.elapsed();
    assert_eq!(resp.id, 1);
    assert!(matches!(resp.body, Some(session_response::Body::Mounted(_))), "expected Mounted, got {:?}", resp.body);
    if i > 0 {
      mount_ms.push(elapsed.as_secs_f64() * 1000.0);
    }

    // Verify a subsequent request works cleanly (the backward-compat duplicate
    // initial `FsMount` on `FsTaskResponse` was skipped).
    tx.send(SessionRequest {
      id: 2,
      body: Some(session_request::Body::Lookup(FsLookup {
        parent: needy_core_executor::fs::ROOT_INO,
        name: "probe.txt".into(),
      })),
    })
    .await
    .unwrap();
    let lookup_resp = rx.message().await.unwrap().unwrap();
    assert_eq!(lookup_resp.id, 2);
    assert!(matches!(lookup_resp.body, Some(session_response::Body::Entry(_))), "expected Entry, got {:?}", lookup_resp.body);
  }

  mount_ms.sort_by(|a, b| a.total_cmp(b));
  let p50 = mount_ms[mount_ms.len() / 2];
  eprintln!("[160ms WAN RTT bench] FsMount p50={p50:.1}ms (min={:.1}ms max={:.1}ms)", mount_ms[0], mount_ms[mount_ms.len() - 1]);
  // With 160ms RTT: 2-RTT doorbell takes >= 320ms; 1-RTT piggyback completes in ~165-190ms.
  assert!(p50 < 250.0, "expected 1-RTT piggyback FsMount (<250ms at 160ms RTT), got p50={p50:.1}ms");

  stop.cancel();
  proxy_stop.cancel();
  let _ = runner_task.await;
  let _ = proxy_task.await;
}
