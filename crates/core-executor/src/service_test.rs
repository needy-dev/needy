use std::path::Path;

use needy_api_client::exec::Event;
use needy_api_client::exec::ExecStream;
use needy_api_client::{Client, Kind};
use needy_api_proto::v1::process_service_server::ProcessServiceServer;
use needy_api_proto::v1::{ExecAttach, ExecStart, WindowSize};
use tokio_stream::wrappers::UnixListenerStream;

use super::*;

/// An executor serving `ProcessService` on a socket in a temporary
/// directory, and a client of it.
struct Executor {
  dir: tempfile::TempDir,
  client: Client,
}

async fn executor() -> Executor {
  let dir = tempfile::tempdir().unwrap();
  let socket = dir.path().join("executor.sock");
  let listener = tokio::net::UnixListener::bind(&socket).unwrap();
  let service = ExecutorService {
    host: Host::default(),
    name: "test".into(),
  };
  tokio::spawn(
    tonic::transport::Server::builder()
      .add_service(ProcessServiceServer::new(service))
      .serve_with_incoming(UnixListenerStream::new(listener)),
  );
  let client = Client::connect(&format!("unix:{}", socket.display())).await.unwrap();
  Executor { dir, client }
}

/// Writes an executable script at `path` that prints `says`.
fn script(path: &Path, says: &str) {
  std::fs::create_dir_all(path.parent().unwrap()).unwrap();
  needy_common::testing::write_executable(path, &format!("#!/bin/sh\necho {says}\n")).unwrap();
}

/// Starts `program` with `PATH` set to the executor's `path` directory, in
/// which a `needy-probe` script prints `path`.
async fn start(executor: &Executor, program: &Path, search_path_if_missing: bool) -> needy_api_client::Result<String> {
  let path_dir = executor.dir.path().join("path");
  script(&path_dir.join("needy-probe"), "path");
  let start = ExecStart {
    argv: vec![program.display().to_string()],
    env: [("PATH".to_string(), path_dir.display().to_string())].into(),
    no_stdin: true,
    search_path_if_missing,
    ..Default::default()
  };
  let output = ExecStream::start(&executor.client, start).await?.run(None).await?;
  Ok(String::from_utf8_lossy(&output.stdout).trim().to_string())
}

#[tokio::test]
async fn an_absolute_program_that_exists_runs_from_its_path() {
  let executor = executor().await;
  let program = executor.dir.path().join("opt").join("needy-probe");
  script(&program, "file");

  assert_eq!(start(&executor, &program, true).await.unwrap(), "file");
}

// ROOT CAUSE:
//
// If routing kept the actor's absolute path for a program the executor has
// elsewhere, the executor could not start it; routing cut every path to its
// basename instead, which lost the path a caller named.
//
// Before the fix, the executor had no fallback of its own.
// The fix searches the executor's PATH for the basename only when the start
// asks for it and the path does not exist.
#[tokio::test]
async fn a_missing_absolute_program_runs_from_path_when_the_start_asks_for_it() {
  let executor = executor().await;
  let program = executor.dir.path().join("actor-only").join("needy-probe");

  assert_eq!(start(&executor, &program, true).await.unwrap(), "path");
}

#[tokio::test]
async fn a_missing_absolute_program_fails_naming_its_path_without_the_fallback() {
  let executor = executor().await;
  let program = executor.dir.path().join("actor-only").join("needy-probe");

  let error = start(&executor, &program, false).await.expect_err("the path is missing");

  assert_eq!(error.kind(), Kind::Failed, "{error}");
  assert!(error.to_string().starts_with(&format!("cannot start {}", program.display())), "{error}");
}

#[tokio::test]
async fn a_program_missing_from_its_path_and_from_path_fails_naming_its_path() {
  let executor = executor().await;
  let program = executor.dir.path().join("actor-only").join("needy-absent");

  let error = start(&executor, &program, true).await.expect_err("no such program anywhere");

  assert_eq!(error.kind(), Kind::Failed, "{error}");
  assert!(error.to_string().starts_with(&format!("cannot start {}", program.display())), "{error}");
}

// ROOT CAUSE:
//
// If a started process wrote its output before the stream that started it
// subscribed, that output was lost, because a new start subscribed without
// the replay buffer. The client saw the exit status with empty output.
//
// Before the fix, the stream subscribed after it sent `started`, from a task
// that could run after the process had written and exited.
// The fix subscribes the starting client with the replay buffer as soon as
// the process exists, so it receives the output from its first byte.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_started_client_receives_output_written_before_it_subscribed() {
  let executor = executor().await;

  // NOTICE: the loss needs the process to write before the stream
  // subscribes. Many concurrent starts keep the runtime busy between the two,
  // which made the loss show up in every run of this test before the fix.
  for round in 0..10 {
    let runs = (0..32).map(|_| {
      let start = ExecStart {
        argv: vec!["echo".into(), "early".into()],
        no_stdin: true,
        ..Default::default()
      };
      async { ExecStream::start(&executor.client, start).await.unwrap().run(None).await.unwrap() }
    });
    for output in futures_util::future::join_all(runs).await {
      assert_eq!(output.exit.code, Some(0), "round {round}");
      assert_eq!(String::from_utf8_lossy(&output.stdout), "early\n", "round {round}");
    }
  }
}

// ROOT CAUSE:
//
// If a client attached to a process on a terminal, the terminal kept the
// size of whoever sized it last, because an attach carried no window size
// and the client sent one only when its window changed.
//
// Before the fix, `stty size` in the attached process printed the size the
// process started with.
// The fix sends the attaching client's size with the attach, and the
// executor resizes the terminal to it.
#[tokio::test]
async fn attaching_resizes_the_terminal_to_the_attaching_client() {
  let executor = executor().await;
  let start = ExecStart {
    argv: vec!["sh".into(), "-c".into(), "read line; stty size".into()],
    tty: Some(WindowSize { rows: 24, cols: 80 }),
    detach: true,
    ..Default::default()
  };
  let mut started = ExecStream::start(&executor.client, start).await.unwrap();
  let process = loop {
    if let Some(needy_api_client::exec::Event::Started(started)) = started.next().await.unwrap() {
      break started.process_id;
    }
  };
  drop(started);

  let attached = ExecStream::attach(&executor.client, attach(&process, Some((40, 100)), false)).await.unwrap();
  let output = attached.run(Some(b"\n".to_vec())).await.unwrap();

  assert!(String::from_utf8_lossy(&output.stdout).contains("40 100"), "{:?}", String::from_utf8_lossy(&output.stdout));
}

fn attach(process: &str, window: Option<(u32, u32)>, read_only: bool) -> ExecAttach {
  ExecAttach {
    process_id: process.into(),
    replay: false,
    window: window.map(|(rows, cols)| WindowSize { rows, cols }),
    read_only,
    ..Default::default()
  }
}

/// Starts `script` on a 24x80 terminal; the stream and the process's ID.
async fn start_tty(executor: &Executor, script: &str) -> (ExecStream, String) {
  let start = ExecStart {
    argv: vec!["sh".into(), "-c".into(), script.into()],
    tty: Some(WindowSize { rows: 24, cols: 80 }),
    ..Default::default()
  };
  let mut stream = ExecStream::start(&executor.client, start).await.unwrap();
  loop {
    if let Some(Event::Started(started)) = stream.next().await.unwrap() {
      return (stream, started.process_id);
    }
  }
}

/// Reads `stream` until its output contains `marker`; all of it.
async fn read_until(stream: &mut ExecStream, marker: &str) -> String {
  let mut text = String::new();
  let read = async {
    while !text.contains(marker) {
      match stream.next().await.unwrap() {
        Some(Event::Stdout(bytes)) => text.push_str(&String::from_utf8_lossy(&bytes)),
        Some(Event::Exited(_)) | None => break,
        Some(_) => {}
      }
    }
  };
  tokio::time::timeout(std::time::Duration::from_secs(10), read).await.unwrap_or_else(|_| panic!("no {marker:?}"));
  text
}

async fn running(executor: &Executor, process: &str) -> bool {
  let list = needy_api_client::Executor::list_processes(&executor.client, Default::default()).await.unwrap();
  list.processes.iter().any(|p| p.process_id == process && p.running)
}

/// Reads `stream` until `wanted` matches an event, and returns that event.
async fn read_event(stream: &mut ExecStream, wanted: impl Fn(&Event) -> bool) -> Event {
  let read = async {
    loop {
      match stream.next().await.unwrap() {
        Some(event) if wanted(&event) => return event,
        Some(_) => {}
        None => panic!("the stream ended first"),
      }
    }
  };
  // NOTICE: a bound for a test that fails, not a wait the test relies on.
  tokio::time::timeout(std::time::Duration::from_secs(20), read).await.expect("no such event")
}

// The client that started a process leaves without ending it once it sent
// `detach` (G3); without it, leaving hangs the process up.
//
// ROOT CAUSE (of this test's flakiness):
//
// If the executor took more than 500 ms to hang up the process whose
// client left without detaching, for its shell to die of the SIGHUP and for
// the exit to be recorded, the test failed, because it slept 500 ms and then
// expected that process to be gone. It also slept 100 ms for the detach to
// be read instead of waiting for the executor's answer to it.
//
// Before the fix, the test failed under load on a Linux KVM host (3 of 300
// runs; 244 of 300 with the 500 ms wait removed).
// The fix waits for the events that say each step happened: the `detached`
// answer, which the executor sends once the detach holds, and the hung-up
// process's exit as a watcher sees it.
#[tokio::test]
async fn a_starting_client_that_detaches_leaves_the_process_running() {
  let executor = executor().await;
  // Both keep writing, so a hangup cannot wait for a silent process.
  let writer = "while :; do echo tick; sleep 0.05; done";
  let (mut detached, kept) = start_tty(&executor, writer).await;
  detached.input().detach().await.unwrap();
  // The executor answers the detach once it holds; a client leaves after.
  read_event(&mut detached, |event| matches!(event, Event::Detached)).await;
  drop(detached);
  let (left, ended) = start_tty(&executor, writer).await;
  let mut watcher = ExecStream::attach(&executor.client, attach(&ended, None, true)).await.unwrap();
  drop(left);
  let Event::Exited(exit) = read_event(&mut watcher, |event| matches!(event, Event::Exited(_))).await else {
    unreachable!()
  };

  assert_eq!(exit.signal, "SIGHUP", "{exit:?}");
  assert!(running(&executor, &kept).await);
  kill(&executor, &kept).await;
}

async fn kill(executor: &Executor, process: &str) {
  let request = needy_api_proto::v1::KillProcessRequest {
    process_id: process.into(),
    signal: "SIGKILL".into(),
  };
  needy_api_client::Executor::kill_process(&executor.client, request).await.unwrap();
}

// A read-only viewer's input never reaches the process (G6).
#[tokio::test]
async fn a_read_only_viewer_cannot_type() {
  let executor = executor().await;
  let (mut owner, process) = start_tty(&executor, "read line; echo got:$line").await;
  let viewer = ExecStream::attach(&executor.client, attach(&process, None, true)).await.unwrap();
  viewer.input().stdin(b"viewer\n".to_vec()).await.unwrap();
  tokio::time::sleep(std::time::Duration::from_millis(200)).await;
  owner.input().stdin(b"owner\n".to_vec()).await.unwrap();

  let text = read_until(&mut owner, "got:").await;
  let text = text + &read_until(&mut owner, "\n").await;
  assert!(text.contains("got:owner"), "{text:?}");
  assert!(!text.contains("viewer"), "{text:?}");
  kill(&executor, &process).await;
}

// The client that last attached or typed owns the window size; when it
// leaves, the next most recent takes over, and a read-only viewer never
// does (G6).
#[tokio::test]
async fn the_last_active_client_owns_the_window_size() {
  let executor = executor().await;
  let (mut owner, process) = start_tty(&executor, "while read line; do echo size:$(stty size):; done").await;
  let viewer = ExecStream::attach(&executor.client, attach(&process, Some((30, 100)), false)).await.unwrap();
  let watcher = ExecStream::attach(&executor.client, attach(&process, Some((10, 10)), true)).await.unwrap();
  watcher.input().resize(WindowSize { rows: 11, cols: 11 }).await.unwrap();
  owner.input().stdin(b"\n".to_vec()).await.unwrap();
  // The owner typed last: its size.
  assert!(read_until(&mut owner, "size:24 80:").await.contains("size:24 80:"));

  // A resize from a client that does not own the size waits.
  viewer
    .input()
    .resize(WindowSize {
      rows: 40,
      cols: 120,
    })
    .await
    .unwrap();
  tokio::time::sleep(std::time::Duration::from_millis(200)).await;
  owner.input().stdin(b"\n".to_vec()).await.unwrap();
  assert!(read_until(&mut owner, "size:24 80:").await.contains("size:24 80:"));

  // The viewer types: its last size.
  viewer.input().stdin(b"\n".to_vec()).await.unwrap();
  assert!(read_until(&mut owner, "size:40 120:").await.contains("size:40 120:"));

  // The owner typed again, then left after detaching: the viewer takes over.
  owner.input().stdin(b"\n".to_vec()).await.unwrap();
  read_until(&mut owner, "size:24 80:").await;
  owner.input().detach().await.unwrap();
  drop(owner);
  tokio::time::sleep(std::time::Duration::from_millis(200)).await;
  let mut viewer = viewer;
  viewer.input().stdin(b"\n".to_vec()).await.unwrap();
  assert!(read_until(&mut viewer, "size:40 120:").await.contains("size:40 120:"));
  drop(watcher);
  kill(&executor, &process).await;
}

// ROOT CAUSE:
//
// If a process wrote many small chunks while its client read more slowly
// than they came, the client's HTTP/2 connection ended with GOAWAY
// ENHANCE_YOUR_CALM `too_many_data_frames`, failing every stream on it,
// because the executor sent each chunk as a message, so as a DATA frame of
// its own, and h2 (0.4.16 and later) ends a connection on which too many
// small DATA frames wait unread. A Windows runner hit it with
// `powershell -Command 1..100000`, which writes each number and each line
// end on its own: the control plane ended the runner's connection.
//
// Before the fix, every chunk read from the process was a message.
// The fix sends a process's output at most once per batch interval, the
// chunks of one stream merged, so a burst of small writes arrives as a few
// frames.
#[tokio::test]
async fn small_writes_faster_than_the_client_reads_keep_its_connection() {
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let address = listener.local_addr().unwrap();
  let service = ExecutorService {
    host: Host::default(),
    name: "test".into(),
  };
  tokio::spawn(
    tonic::transport::Server::builder()
      .add_service(ProcessServiceServer::new(service))
      .serve_with_incoming(tokio_stream::wrappers::TcpListenerStream::new(listener)),
  );
  // NOTICE: h2's budget for unread small DATA frames is half the target
  // connection window and at least 25600; a frame under 256 bytes costs 256
  // minus its length (sources at `BATCH_INTERVAL` in `service.rs`). With
  // HTTP/2's initial 65535-byte window that is about 140 frames of a few
  // bytes, so a few hundred writes show what a client's default 5 MiB
  // window shows at about ten thousand.
  let channel = tonic::transport::Endpoint::from_shared(format!("http://{address}"))
    .unwrap()
    .initial_connection_window_size(65_535)
    .connect()
    .await
    .unwrap();
  let client = Client::from_channel(channel);
  // One write per line, a short spin apart, so the executor reads each on
  // its own.
  let script = "i=0; while [ $i -lt 300 ]; do i=$((i+1)); echo $i; j=0; while [ $j -lt 50 ]; do j=$((j+1)); done; done";
  let start = ExecStart {
    argv: vec!["sh".into(), "-c".into(), script.into()],
    no_stdin: true,
    ..Default::default()
  };
  let mut stream = ExecStream::start(&client, start).await.unwrap();
  // The client reads nothing until the process is done.
  tokio::time::sleep(std::time::Duration::from_secs(1)).await;

  let mut stdout = String::new();
  let exit = loop {
    match stream.next().await {
      Ok(Some(Event::Stdout(bytes))) => stdout.push_str(&String::from_utf8_lossy(&bytes)),
      Ok(Some(Event::Exited(exit))) => break exit,
      Ok(Some(_)) => {}
      Ok(None) => panic!("the stream ended without an exit"),
      Err(e) => panic!("the stream failed after {} lines: {e}", stdout.lines().count()),
    }
  };
  assert_eq!(exit.code, Some(0));
  let expected: String = (1..=300).map(|i| format!("{i}\n")).collect();
  assert_eq!(stdout, expected);
}

// ROOT CAUSE:
//
// If the client that started a process left without detaching (it was
// SIGKILLed) and the process wrote nothing afterwards, the process kept
// running, because the executor noticed the departed client only when a
// later output failed to send.
//
// Before the fix, `sleep 300` outlived its client on pipes and terminals.
// The fix hangs the process up as soon as the client's stream closes.
#[tokio::test]
async fn a_silent_process_ends_when_its_client_leaves_without_detaching() {
  let executor = executor().await;
  let pipes = ExecStart {
    argv: vec!["sleep".into(), "300".into()],
    ..Default::default()
  };
  let mut piped = ExecStream::start(&executor.client, pipes).await.unwrap();
  let piped_id = loop {
    if let Some(Event::Started(started)) = piped.next().await.unwrap() {
      break started.process_id;
    }
  };
  let (on_terminal, terminal_id) = start_tty(&executor, "sleep 300").await;
  drop(piped);
  drop(on_terminal);

  let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
  while running(&executor, &piped_id).await || running(&executor, &terminal_id).await {
    assert!(tokio::time::Instant::now() < deadline, "a silent process outlived its client");
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
  }
}

/// Moves the cursor to row 3, column 5, asks the terminal where the cursor
/// is (DSR 6) and waits for the answer, as ConPTY does when it starts; exits
/// 0 when the answer says row 3, column 5.
const ASKS_FOR_THE_CURSOR: &str = r#"stty -icanon -echo min 1 time 0
printf '\033[3;5H\033[6n'
reply=$(dd bs=1 count=6 2>/dev/null)
if [ "$reply" = "$(printf '\033[3;5R')" ]; then echo answered; exit 0; fi
echo "wrong answer"; exit 1"#;

/// Waits until `process` exits by itself, at most 5 seconds, and returns its
/// exit code. One still running then is killed, so the test fails instead of
/// hanging on its terminal's reader at the end.
async fn exit_code(executor: &Executor, process: &str) -> Option<i32> {
  let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
  loop {
    let list = needy_api_client::Executor::list_processes(&executor.client, Default::default()).await.unwrap();
    let info = list.processes.into_iter().find(|p| p.process_id == process).expect("the process is listed");
    if !info.running {
      return info.exited.and_then(|e| e.code);
    }
    if tokio::time::Instant::now() > deadline {
      kill(executor, process).await;
      panic!("process {process} still runs");
    }
    tokio::time::sleep(std::time::Duration::from_millis(50)).await;
  }
}

/// Starts `script` detached on a 24x80 terminal and leaves it; its ID.
async fn start_detached_tty(executor: &Executor, script: &str) -> String {
  let start = ExecStart {
    argv: vec!["sh".into(), "-c".into(), script.into()],
    tty: Some(WindowSize { rows: 24, cols: 80 }),
    detach: true,
    ..Default::default()
  };
  let mut stream = ExecStream::start(&executor.client, start).await.unwrap();
  loop {
    if let Some(Event::Started(started)) = stream.next().await.unwrap() {
      return started.process_id;
    }
  }
}

// A title belongs to the process owner's PTY model, even without viewers.
// Source: xterm patch 412 OSC commands:
// https://github.com/ThomasDickey/xterm-snapshots/blob/xterm-412/ctlseqs.txt#L2012
// Reference: https://invisible-island.net/xterm/ctlseqs/ctlseqs.html
#[tokio::test]
async fn detached_terminal_metadata_tracks_title_changes_and_clear() {
  let executor = executor().await;
  let process = start_detached_tty(
    &executor,
    r"printf '\033]2;first title\007'; read first; printf '\033]2;第二个标题\007'; read second; printf '\033]2;\007'; read last",
  )
  .await;
  async fn title(executor: &Executor, process: &str, expected: Option<&str>) -> bool {
    let until = tokio::time::Instant::now() + std::time::Duration::from_secs(3);
    loop {
      let list = needy_api_client::Executor::list_processes(&executor.client, Default::default()).await.unwrap();
      let info = list.processes.iter().find(|p| p.process_id == process).unwrap();
      if info.title.as_deref() == expected && info.last_activity_ms >= info.started_at_ms {
        return true;
      }
      if tokio::time::Instant::now() >= until {
        return false;
      }
      tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
  }
  let initial = title(&executor, &process, Some("first title")).await;
  if !initial {
    kill(&executor, &process).await;
    panic!("detached terminal did not report its window title and activity");
  }
  let stream = ExecStream::attach(
    &executor.client,
    ExecAttach {
      process_id: process.clone(),
      ..Default::default()
    },
  )
  .await
  .unwrap();
  stream.input().stdin(b"next\n".to_vec()).await.unwrap();
  let changed = title(&executor, &process, Some("第二个标题")).await;
  stream.input().stdin(b"clear\n".to_vec()).await.unwrap();
  let cleared = title(&executor, &process, None).await;
  kill(&executor, &process).await;
  assert!(changed, "title update was lost");
  assert!(cleared, "empty title must clear the old title");
}

// ROOT CAUSE:
//
// If a program on a terminal asked for the cursor position (DSR 6) while no
// client terminal was attached, as ConPTY does when it starts with
// `PSEUDOCONSOLE_INHERIT_CURSOR`, it waited for an answer nobody sent, so
// `exec -d -t` on Windows hung "running", drew nothing and could not end.
//
// Before the fix, only a client's terminal answered the query.
// The fix answers it from the executor's terminal model when no client
// terminal that can type is attached.
#[tokio::test]
async fn a_detached_program_that_asks_for_the_cursor_position_gets_an_answer() {
  let executor = executor().await;
  let process = start_detached_tty(&executor, ASKS_FOR_THE_CURSOR).await;

  assert_eq!(exit_code(&executor, &process).await, Some(0));
}

/// Asks for the primary device attributes (DA1), as TUIs do last among their
/// startup queries, and waits for the answer; exits 0 when it is a VT220's.
const ASKS_FOR_THE_ATTRIBUTES: &str = r#"stty -icanon -echo min 1 time 0
printf '\033[c'
reply=$(dd bs=1 count=9 2>/dev/null)
if [ "$reply" = "$(printf '\033[?62;22c')" ]; then echo answered; exit 0; fi
echo "wrong answer"; exit 1"#;

// A TUI that starts with no client terminal attached (`run create -t`) gets
// its DA1 answered, so it draws without waiting for its own timeout; see
// `primary_device_attributes_are_answered_and_the_client_terminals_features_are_not`.
#[tokio::test]
async fn a_detached_program_that_asks_for_its_terminals_attributes_gets_an_answer() {
  let executor = executor().await;
  let process = start_detached_tty(&executor, ASKS_FOR_THE_ATTRIBUTES).await;

  assert_eq!(exit_code(&executor, &process).await, Some(0));
}

// A query a departing client left unanswered is answered as it was asked,
// not as a cursor position report.
#[tokio::test]
async fn an_attributes_query_a_departing_client_left_unanswered_is_answered() {
  let executor = executor().await;
  let process = start_detached_tty(&executor, &format!("read go\n{ASKS_FOR_THE_ATTRIBUTES}")).await;
  let mut viewer = ExecStream::attach(&executor.client, attach(&process, Some((24, 80)), false)).await.unwrap();
  viewer.input().stdin(b"go\n".to_vec()).await.unwrap();
  read_until(&mut viewer, "\x1b[c").await;
  drop(viewer);

  assert_eq!(exit_code(&executor, &process).await, Some(0));
}

// A client terminal that is attached answers the query itself; the executor
// does not answer as well, so the program reads one answer, not two.
#[tokio::test]
async fn an_attached_terminal_answers_the_cursor_query_alone() {
  let executor = executor().await;
  let (mut client, process) = start_tty(&executor, ASKS_FOR_THE_CURSOR).await;
  read_until(&mut client, "\x1b[6n").await;
  tokio::time::sleep(std::time::Duration::from_millis(300)).await;
  let waited = running(&executor, &process).await;

  client.input().stdin(b"\x1b[3;5R".to_vec()).await.unwrap();
  let text = read_until(&mut client, "answered").await;
  kill(&executor, &process).await;
  assert!(waited, "the executor answered while a client terminal was attached");
  assert!(text.contains("answered"), "{text:?}");
}

// A query a client terminal left unanswered when it went is answered by the
// executor then.
#[tokio::test]
async fn a_cursor_query_a_departing_client_left_unanswered_is_answered() {
  let executor = executor().await;
  let process = start_detached_tty(&executor, &format!("read go\n{ASKS_FOR_THE_CURSOR}")).await;
  let mut viewer = ExecStream::attach(&executor.client, attach(&process, Some((24, 80)), false)).await.unwrap();
  viewer.input().stdin(b"go\n".to_vec()).await.unwrap();
  read_until(&mut viewer, "\x1b[6n").await;
  drop(viewer);

  assert_eq!(exit_code(&executor, &process).await, Some(0));
}

#[tokio::test]
async fn an_execution_holder_preserves_an_attached_process_when_control_leaves() {
  let service = ExecutorService {
    host: Host::default(),
    name: "holder".into(),
  };
  let (requests, rx) = tokio::sync::mpsc::channel(8);
  requests
    .send(Ok(needy_api_proto::v1::ExecRequest {
      payload: Some(needy_api_proto::v1::exec_request::Payload::Start(ExecStart {
        argv: vec!["sleep".into(), "300".into()],
        run_id: "invocation".into(),
        ..Default::default()
      })),
    }))
    .await
    .unwrap();
  let mut output = service.open_preserving(Box::pin(tokio_stream::wrappers::ReceiverStream::new(rx))).await.unwrap();
  let first = output.next().await.unwrap().unwrap();
  let needy_api_proto::v1::exec_response::Payload::Started(started) = first.payload.unwrap() else {
    panic!("not started")
  };
  drop(output);
  drop(requests);
  tokio::time::sleep(std::time::Duration::from_millis(100)).await;
  let process = service.host.get(&started.process_id).unwrap();
  assert!(process.exit().is_none(), "transport loss must not terminate the holder's invocation process");
  process.send(Input::Signal("SIGKILL".into()));
  process.wait().await;
  service.host.shutdown().await;
}

#[tokio::test]
async fn ending_an_invocation_rejects_a_late_dispatched_start() {
  let service = ExecutorService {
    host: Host::default(),
    name: "holder".into(),
  };
  service.host.end_run("ended-invocation");
  let request = needy_api_proto::v1::ExecRequest {
    payload: Some(needy_api_proto::v1::exec_request::Payload::Start(ExecStart {
      argv: vec!["sh".into(), "-c".into(), "exit 0".into()],
      run_id: "ended-invocation".into(),
      ..Default::default()
    })),
  };
  let error = service.open_preserving(Box::pin(tokio_stream::iter([Ok(request)]))).await.err().unwrap();
  assert!(error.message().contains("invocation ended"), "{error}");
  assert!(service.host.list().is_empty(), "a late start must never reach the OS");
  service.host.shutdown().await;
}

fn limited(argv: &[&str], key: &str, on_full: needy_api_proto::v1::CapacityOnFull) -> needy_api_proto::v1::LimitedExecStart {
  needy_api_proto::v1::LimitedExecStart {
    start: Some(ExecStart {
      argv: argv.iter().map(|s| s.to_string()).collect(),
      detach: true,
      ..Default::default()
    }),
    capacity: Some(needy_api_proto::v1::ExecutorCapacity {
      key: key.into(),
      max_procs: 1,
      on_full: on_full.into(),
    }),
  }
}

#[tokio::test]
async fn losing_the_start_acknowledgement_does_not_release_process_capacity() {
  let executor = executor().await;
  let first = ExecStream::start_limited(&executor.client, limited(&["sleep", "300"], "shared", needy_api_proto::v1::CapacityOnFull::Reject))
    .await
    .unwrap();
  // Do not read Started: capacity is already owned by the actual process.
  drop(first);
  let error = ExecStream::start_limited(&executor.client, limited(&["true"], "shared", needy_api_proto::v1::CapacityOnFull::Reject))
    .await
    .err()
    .expect("a lost acknowledgement must not free the process permit");
  assert_eq!(error.kind(), Kind::Exhausted);
  let rows = executor.client.processes().list_processes(ListProcessesRequest::default()).await.unwrap().into_inner().processes;
  assert_eq!(rows.len(), 1);
  executor
    .client
    .processes()
    .kill_process(KillProcessRequest {
      process_id: rows[0].process_id.clone(),
      signal: "SIGKILL".into(),
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn an_active_capacity_key_rejects_changed_limits_and_unknown_policies() {
  let executor = executor().await;
  let first = ExecStream::start_limited(&executor.client, limited(&["sleep", "300"], "shared", needy_api_proto::v1::CapacityOnFull::Reject))
    .await
    .unwrap();
  let mut changed = limited(&["true"], "shared", needy_api_proto::v1::CapacityOnFull::Reject);
  changed.capacity.as_mut().unwrap().max_procs = 2;
  let error = ExecStream::start_limited(&executor.client, changed).await.err().expect("a live key cannot increase its limit");
  assert_eq!(error.kind(), Kind::Invalid);
  let mut unknown = limited(&["true"], "other", needy_api_proto::v1::CapacityOnFull::Reject);
  unknown.capacity.as_mut().unwrap().on_full = 42;
  let error = ExecStream::start_limited(&executor.client, unknown).await.err().expect("unknown admission policy must fail closed");
  assert_eq!(error.kind(), Kind::Invalid);
  first.input().signal("SIGKILL").await.unwrap();
  first.run(None).await.unwrap();
}

#[tokio::test]
async fn cancelling_capacity_wait_does_not_start_a_command_later() {
  let executor = executor().await;
  let first = ExecStream::start_limited(&executor.client, limited(&["sleep", "300"], "shared", needy_api_proto::v1::CapacityOnFull::Wait))
    .await
    .unwrap();
  let marker = executor.dir.path().join("late-start");
  let queued = ExecStream::start_limited(
    &executor.client,
    limited(&["touch", marker.to_str().unwrap()], "shared", needy_api_proto::v1::CapacityOnFull::Wait),
  );
  assert!(tokio::time::timeout(std::time::Duration::from_millis(100), queued).await.is_err());
  first.input().signal("SIGKILL").await.unwrap();
  first.run(None).await.unwrap();
  let next =
    ExecStream::start_limited(&executor.client, limited(&["true"], "shared", needy_api_proto::v1::CapacityOnFull::Wait)).await.unwrap();
  assert_eq!(next.run(None).await.unwrap().exit.code, Some(0));
  tokio::time::sleep(std::time::Duration::from_millis(100)).await;
  assert!(!marker.exists(), "the cancelled waiter must never execute after the first process exits");
}

#[tokio::test]
async fn a_limited_start_is_not_decoded_as_an_unlimited_start_by_an_older_reader() {
  use prost::Message as _;
  // Source: the old Start field at
  // https://github.com/needy-dev/needy/blob/9a2c08e6b5eb0ba921642e7a6e26538b24d96b90/proto/needy/v1/process.proto#L91-L111
  // Reference: the repository's canonical ExecRequest contract. Other legacy
  // fields are irrelevant here; Prost discards the unknown limited-start tag.
  #[derive(prost::Message)]
  struct LegacyExecRequest {
    #[prost(message, optional, tag = "1")]
    start: Option<ExecStart>,
  }
  let request = needy_api_proto::v1::ExecRequest {
    payload: Some(needy_api_proto::v1::exec_request::Payload::LimitedStart(limited(
      &["true"],
      "shared",
      needy_api_proto::v1::CapacityOnFull::Reject,
    ))),
  };
  let legacy = LegacyExecRequest::decode(request.encode_to_vec().as_slice()).unwrap();
  assert!(legacy.start.is_none(), "an old reader must not see an ordinary Start with an ignored limit");
  let service = ExecutorService {
    host: Host::default(),
    name: "legacy".into(),
  };
  let decoded = needy_api_proto::v1::ExecRequest {
    payload: legacy.start.map(needy_api_proto::v1::exec_request::Payload::Start),
  };
  let error =
    service.open(Box::pin(tokio_stream::iter([Ok(decoded)]))).await.err().expect("a legacy service must refuse the unknown request");
  assert_eq!(error.code(), tonic::Code::InvalidArgument);
  let listed = service.list_processes(tonic::Request::new(ListProcessesRequest::default())).await.unwrap().into_inner();
  assert!(listed.processes.is_empty(), "the old-reader path must have no OS side effect");
  service.host.shutdown().await;
}
