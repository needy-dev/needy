use std::collections::HashMap;
use std::sync::Mutex;

use needy_api_proto::rbep::v1::{self as rbep, Frame, frame};
use needy_api_proto::v1::{self, ExecStart, session_request, session_response};
use prost::Message;
use tokio::io::{AsyncRead, AsyncWrite, AsyncWriteExt, DuplexStream, ReadHalf, WriteHalf};
use tokio_stream::StreamExt;
use tokio_util::codec::{FramedRead, LengthDelimitedCodec};

use super::{Connector, EndpointExecutor, Hello, Session, SessionError, UnixConnector};
use crate::exec::ExecStream;
use crate::{Executor, Kind};

/// A scripted endpoint on the other end of a byte stream.
struct Server<IO = DuplexStream> {
  reader: FramedRead<ReadHalf<IO>, LengthDelimitedCodec>,
  writer: WriteHalf<IO>,
}

impl<IO: AsyncRead + AsyncWrite> Server<IO> {
  fn new(io: IO) -> Self {
    let (read, writer) = tokio::io::split(io);
    let codec = LengthDelimitedCodec::builder().big_endian().length_field_type::<u32>().max_frame_length(16 << 20).new_codec();
    Self {
      reader: FramedRead::new(read, codec),
      writer,
    }
  }
  async fn recv(&mut self) -> Frame {
    let bytes = self.reader.next().await.expect("a frame").expect("readable");
    Frame::decode(bytes).expect("decodable")
  }

  /// The next frame that is not credit or liveness.
  async fn next(&mut self) -> Frame {
    loop {
      let frame = self.recv().await;
      match frame.body {
        Some(frame::Body::Credit(_) | frame::Body::Ping(_) | frame::Body::Pong(_)) => continue,
        _ => return frame,
      }
    }
  }

  async fn send(&mut self, stream: u32, body: frame::Body) {
    let frame = Frame {
      stream,
      body: Some(body),
      extensions: HashMap::new(),
    };
    let mut bytes = (frame.encoded_len() as u32).to_be_bytes().to_vec();
    frame.encode(&mut bytes).expect("encodable");
    self.writer.write_all(&bytes).await.expect("writable");
  }

  async fn welcome(&mut self, capabilities: &[&str]) -> rbep::Hello {
    let Some(frame::Body::Hello(hello)) = self.recv().await.body else {
      panic!("the first frame is Hello");
    };
    self
      .send(
        0,
        frame::Body::Welcome(rbep::Welcome {
          version: Some(rbep::Version { major: 1, minor: 0 }),
          capabilities: capabilities.iter().map(|c| (*c).to_string()).collect(),
          ..Default::default()
        }),
      )
      .await;
    hello
  }

  async fn output(&mut self, stream: u32, body: rbep::exec_output::Body) {
    self
      .send(
        stream,
        frame::Body::ExecOutput(rbep::ExecOutput {
          offset: 0,
          body: Some(body),
        }),
      )
      .await;
  }

  async fn close(&mut self, stream: u32, code: rbep::StatusCode, message: &str) {
    self
      .send(
        stream,
        frame::Body::Close(rbep::StreamClose {
          code: code.into(),
          message: message.into(),
        }),
      )
      .await;
  }

  async fn open_exec(&mut self) -> (u32, rbep::ExecStart) {
    let frame = self.next().await;
    let Some(frame::Body::Open(rbep::StreamOpen {
      kind: Some(rbep::stream_open::Kind::Exec(start)),
    })) = frame.body
    else {
      panic!("expected an exec open, got {frame:?}");
    };
    (frame.stream, start)
  }
}

/// Hands the client end of the pipe to the first session.
struct Pipe(Mutex<Option<DuplexStream>>);

#[async_trait::async_trait]
impl Connector for Pipe {
  async fn connect(&self) -> Result<Session, SessionError> {
    let io = self.0.lock().unwrap().take().expect("one session");
    Session::connect(io, Hello::new().with_capabilities(vec!["exec".into(), "fs".into()]).with_token(b"t".to_vec())).await
  }
}

fn pair() -> (EndpointExecutor, Server) {
  let (client, server) = tokio::io::duplex(1 << 20);
  (EndpointExecutor::new("box", Box::new(Pipe(Mutex::new(Some(client))))), Server::new(server))
}

fn start(argv: &[&str]) -> ExecStart {
  ExecStart {
    argv: argv.iter().map(|a| (*a).to_string()).collect(),
    cwd: "/work".into(),
    ..Default::default()
  }
}

#[tokio::test]
async fn a_command_runs_on_the_endpoint_and_reports_its_output_and_exit() {
  let (executor, mut server) = pair();
  let script = tokio::spawn(async move {
    let hello = server.welcome(&["exec"]).await;
    assert_eq!(hello.token, b"t");
    assert_eq!(hello.versions, [rbep::Version { major: 1, minor: 0 }]);
    let (id, start) = server.open_exec().await;
    assert_eq!(id % 2, 1, "the client opens odd streams");
    assert_eq!(start.argv, ["sh", "-c", "exit 3"]);
    assert_eq!(start.cwd, "/work");
    server
      .output(
        id,
        rbep::exec_output::Body::Started(rbep::ExecStarted {
          pid: 42,
          process: String::new(),
        }),
      )
      .await;
    server.output(id, rbep::exec_output::Body::Stdout(b"out".to_vec())).await;
    server.output(id, rbep::exec_output::Body::Stderr(b"err".to_vec())).await;
    server
      .output(
        id,
        rbep::exec_output::Body::Exited(rbep::ExecExited {
          status: Some(rbep::exec_exited::Status::Code(3)),
        }),
      )
      .await;
    server.close(id, rbep::StatusCode::Ok, "").await;
    server
  });

  let output = ExecStream::start(&executor, start(&["sh", "-c", "exit 3"])).await.unwrap().run(None).await.unwrap();
  assert_eq!(output.stdout, b"out");
  assert_eq!(output.stderr, b"err");
  assert_eq!(output.exit.code, Some(3));
  script.await.unwrap();
}

#[tokio::test]
async fn a_command_the_server_cannot_start_is_a_failed_start() {
  let (executor, mut server) = pair();
  tokio::spawn(async move {
    server.welcome(&["exec"]).await;
    let (id, _) = server.open_exec().await;
    server.close(id, rbep::StatusCode::NotFound, "nope: command not found").await;
    // Keep the pipe open until the client is done.
    let _ = server.recv().await;
  });

  let error = ExecStream::start(&executor, start(&["nope"])).await.err().expect("refused");
  assert_eq!(error.kind(), Kind::Failed, "{error}");
  assert!(error.to_string().contains("command not found"), "{error}");
}

// needy's routing sets `search_path_if_missing` for a command the actor
// resolved on its own PATH; an endpoint knows only its own, so the
// client retries with the bare name.
#[tokio::test]
async fn a_missing_absolute_program_runs_from_the_servers_path_when_routing_asks() {
  let (executor, mut server) = pair();
  tokio::spawn(async move {
    server.welcome(&["exec"]).await;
    let (first, start) = server.open_exec().await;
    assert_eq!(start.argv[0], "/opt/actor/bin/git");
    server.close(first, rbep::StatusCode::NotFound, "no such file").await;
    let (second, start) = server.open_exec().await;
    assert_eq!(start.argv, ["git", "status"]);
    server.output(second, rbep::exec_output::Body::Started(rbep::ExecStarted::default())).await;
    server
      .output(
        second,
        rbep::exec_output::Body::Exited(rbep::ExecExited {
          status: Some(rbep::exec_exited::Status::Code(0)),
        }),
      )
      .await;
    server.close(second, rbep::StatusCode::Ok, "").await;
    let _ = server.recv().await;
  });

  let mut routed = start(&["/opt/actor/bin/git", "status"]);
  routed.search_path_if_missing = true;
  let output = ExecStream::start(&executor, routed).await.unwrap().run(None).await.unwrap();
  assert_eq!(output.exit.code, Some(0));
}

#[tokio::test]
async fn signals_cross_without_their_sig_prefix_and_come_back_with_it() {
  let (executor, mut server) = pair();
  tokio::spawn(async move {
    server.welcome(&["exec"]).await;
    let (id, _) = server.open_exec().await;
    server.output(id, rbep::exec_output::Body::Started(rbep::ExecStarted::default())).await;
    let frame = server.next().await;
    let Some(frame::Body::ExecInput(rbep::ExecInput {
      body: Some(rbep::exec_input::Body::Signal(name)),
    })) = frame.body
    else {
      panic!("expected a signal, got {frame:?}");
    };
    assert_eq!(name, "INT");
    server
      .output(
        id,
        rbep::exec_output::Body::Exited(rbep::ExecExited {
          status: Some(rbep::exec_exited::Status::Signal("INT".into())),
        }),
      )
      .await;
    server.close(id, rbep::StatusCode::Ok, "").await;
    let _ = server.recv().await;
  });

  let stream = ExecStream::start(&executor, start(&["sleep", "9"])).await.unwrap();
  stream.input().signal("SIGINT").await.unwrap();
  let output = stream.run(None).await.unwrap();
  assert_eq!(output.exit.code, None);
  assert_eq!(output.exit.signal, "SIGINT");
}

#[tokio::test]
async fn the_client_returns_credit_for_the_output_it_reads() {
  let (executor, mut server) = pair();
  let script = tokio::spawn(async move {
    server.welcome(&["exec"]).await;
    let (id, _) = server.open_exec().await;
    server.output(id, rbep::exec_output::Body::Started(rbep::ExecStarted::default())).await;
    server.output(id, rbep::exec_output::Body::Stdout(vec![b'x'; 1000])).await;
    let mut returned = HashMap::<u32, u64>::new();
    while returned.get(&id).copied().unwrap_or(0) < 1000 || returned.get(&0).copied().unwrap_or(0) < 1000 {
      let frame = server.recv().await;
      if let Some(frame::Body::Credit(credit)) = frame.body {
        *returned.entry(frame.stream).or_default() += credit.bytes;
      }
    }
    returned
  });

  let mut stream = ExecStream::start(&executor, start(&["yes"])).await.unwrap();
  let _ = stream.next().await.unwrap();
  let returned = script.await.unwrap();
  assert_eq!(returned.get(&1), Some(&1000), "stream credit");
  assert_eq!(returned.get(&0), Some(&1000), "session credit");
}

// A read larger than the server's `max_io_bytes` (spec §6.1) is split, and
// the client sees one reply with every byte.
#[tokio::test]
async fn a_read_larger_than_the_servers_limit_is_split_and_joined() {
  let (executor, mut server) = pair();
  tokio::spawn(async move {
    server.welcome(&["fs"]).await;
    let frame = server.next().await;
    let Some(frame::Body::Open(rbep::StreamOpen {
      kind: Some(rbep::stream_open::Kind::Fs(mount)),
    })) = frame.body
    else {
      panic!("expected a mount, got {frame:?}");
    };
    assert_eq!(mount.root, b"/srv");
    assert!(!mount.read_only);
    let id = frame.stream;
    server
      .send(
        id,
        frame::Body::FsResponse(rbep::FsResponse {
          id: 0,
          body: Some(rbep::fs_response::Body::Mounted(rbep::FsMounted {
            root: Some(rbep::FsAttr {
              ino: 1,
              ..Default::default()
            }),
            max_io_bytes: 4,
            capabilities: vec!["fs.case-sensitive".into()],
            ..Default::default()
          })),
        }),
      )
      .await;
    let file = b"0123456789";
    let mut sizes = Vec::new();
    while sizes.len() < 3 {
      let frame = server.next().await;
      let Some(frame::Body::FsRequest(rbep::FsRequest {
        id: request,
        body: Some(rbep::fs_request::Body::Read(read)),
      })) = frame.body
      else {
        panic!("expected a read, got {frame:?}");
      };
      sizes.push(read.size);
      let start = read.offset as usize;
      let end = (start + read.size as usize).min(file.len());
      server
        .send(
          id,
          frame::Body::FsResponse(rbep::FsResponse {
            id: request,
            body: Some(rbep::fs_response::Body::Data(rbep::FsData {
              data: file[start..end].to_vec(),
              eof: end == file.len(),
            })),
          }),
        )
        .await;
    }
    assert_eq!(sizes, [4, 4, 2]);
    let _ = server.recv().await;
  });

  let (requests, mut responses) = executor.fs_session().await.unwrap();
  requests
    .send(v1::SessionRequest {
      id: 7,
      body: Some(session_request::Body::Mount(v1::FsMount {
        source: "/srv".into(),
        writable: true,
        ..Default::default()
      })),
    })
    .await
    .unwrap();
  let mounted = responses.next().await.unwrap().unwrap();
  assert_eq!(mounted.id, 7);
  let Some(session_response::Body::Mounted(mounted)) = mounted.body else {
    panic!("expected mounted");
  };
  assert!(!mounted.case_insensitive);
  requests
    .send(v1::SessionRequest {
      id: 8,
      body: Some(session_request::Body::Read(v1::FsRead {
        ino: 2,
        fh: 1,
        offset: 0,
        size: 10,
      })),
    })
    .await
    .unwrap();
  let data = responses.next().await.unwrap().unwrap();
  assert_eq!(data.id, 8);
  let Some(session_response::Body::Data(data)) = data.body else {
    panic!("expected data");
  };
  assert_eq!(data.data, b"0123456789");
  assert!(data.eof);
}

#[test]
fn unix_connector_parses_single_and_triple_slash_and_rejects_empty() {
  assert_eq!(UnixConnector::from_address("unix:/tmp/needy.sock").unwrap().path, std::path::Path::new("/tmp/needy.sock"));
  assert_eq!(UnixConnector::from_address("unix:///tmp/needy.sock").unwrap().path, std::path::Path::new("/tmp/needy.sock"));
  assert!(UnixConnector::from_address("unix:").is_err());
  assert!(UnixConnector::from_address("unix://").is_err());
  assert!(UnixConnector::from_address("unix:   ").is_err());
  assert!(EndpointExecutor::from_address("box", "tcp://127.0.0.1:7000").is_err());
}

#[cfg(unix)]
#[tokio::test]
async fn a_command_runs_over_a_unix_socket_endpoint() {
  let dir = tempfile::tempdir().unwrap();
  let sock = dir.path().join("rbep.sock");
  let listener = tokio::net::UnixListener::bind(&sock).unwrap();

  let script = tokio::spawn(async move {
    for expected_addr_case in ["hello-single", "hello-triple"] {
      let (stream, _) = listener.accept().await.unwrap();
      let mut server = Server::new(stream);
      let hello = server.welcome(&["exec"]).await;
      assert_eq!(hello.versions, [rbep::Version { major: 1, minor: 0 }]);
      let (id, start) = server.open_exec().await;
      assert_eq!(start.argv, ["echo", expected_addr_case]);
      server
        .output(
          id,
          rbep::exec_output::Body::Started(rbep::ExecStarted {
            pid: 99,
            process: String::new(),
          }),
        )
        .await;
      server.output(id, rbep::exec_output::Body::Stdout(format!("{expected_addr_case}\n").into_bytes())).await;
      server
        .output(
          id,
          rbep::exec_output::Body::Exited(rbep::ExecExited {
            status: Some(rbep::exec_exited::Status::Code(0)),
          }),
        )
        .await;
      server.close(id, rbep::StatusCode::Ok, "").await;
    }
  });

  for (address, arg) in [
    (format!("unix:{}", sock.display()), "hello-single"),
    (format!("unix://{}", sock.display()), "hello-triple"),
  ] {
    let executor = EndpointExecutor::connect(&address, "box").await.unwrap();
    let output = ExecStream::start(&executor, start(&["echo", arg])).await.unwrap().run(None).await.unwrap();
    assert_eq!(output.stdout, format!("{arg}\n").as_bytes());
    assert_eq!(output.exit.code, Some(0));
  }
  script.await.unwrap();
}

mod credit {
  use std::collections::HashMap;
  use std::sync::Arc;
  use std::time::Duration;

  use tokio::sync::watch;

  use super::*;
  use crate::exec::Event;

  const MIB: u64 = 1 << 20;
  /// One pipe read: the most output a frame carries.
  const CHUNK: u64 = 64 * 1024;
  /// With time paused, this passes as soon as nothing else can run.
  const WAIT: Duration = Duration::from_secs(600);

  #[derive(Debug, Default)]
  struct Ledger {
    /// The frame limit the client stated in `Hello`.
    client_limit: u64,
    /// Session credit left to the server.
    session: u64,
    /// Stream credit left to the server, per stream the client has not closed.
    streams: HashMap<u32, u64>,
    opened: Vec<u32>,
    sent: HashMap<u32, u64>,
    /// Stream credit the client returned.
    returned: HashMap<u32, u64>,
    /// Pings from the client, and Pongs to the server's Pings.
    pings: u64,
    pongs: u64,
  }

  impl Ledger {
    /// Data sent on a stream and not credited back.
    fn unread(&self, stream: u32) -> u64 {
      self.sent.get(&stream).copied().unwrap_or(0) - self.returned.get(&stream).copied().unwrap_or(0)
    }

    fn stalled(&self, stream: u32) -> bool {
      self.streams.get(&stream) == Some(&0) || self.session == 0
    }
  }

  /// An endpoint that sends data only within the credit the client granted
  /// (spec §4). `yes` writes until the client closes its stream, `echo`
  /// writes its arguments, `true` writes nothing, and a mount succeeds.
  #[derive(Clone)]
  struct StrictServer {
    ledger: Arc<watch::Sender<Ledger>>,
    writer: Arc<tokio::sync::Mutex<WriteHalf<DuplexStream>>>,
  }

  impl StrictServer {
    async fn serve(io: DuplexStream) -> Self {
      let (read, writer) = tokio::io::split(io);
      let codec = LengthDelimitedCodec::builder().big_endian().length_field_type::<u32>().max_frame_length(16 << 20).new_codec();
      let mut reader = FramedRead::new(read, codec);
      let first = Frame::decode(reader.next().await.expect("a Hello").expect("readable")).expect("decodable");
      let hello = match first.body {
        Some(frame::Body::Hello(hello)) => hello,
        other => panic!("the first frame is Hello, got {other:?}"),
      };
      // Spec §4: a stream starts with the receiver's frame limit (0 means
      // 1 MiB), the session with twice that.
      let client_limit = u64::from(hello.max_frame_bytes).max(MIB);
      let server = Self {
        ledger: Arc::new(watch::Sender::new(Ledger {
          client_limit,
          session: 2 * client_limit,
          ..Default::default()
        })),
        writer: Arc::new(tokio::sync::Mutex::new(writer)),
      };
      server
        .write(
          0,
          frame::Body::Welcome(rbep::Welcome {
            version: Some(rbep::Version { major: 1, minor: 0 }),
            capabilities: vec!["exec".into(), "fs".into()],
            ..Default::default()
          }),
        )
        .await;
      tokio::spawn(server.clone().read(reader));
      server
    }

    fn ledger<T>(&self, f: impl FnOnce(&Ledger) -> T) -> T {
      f(&self.ledger.borrow())
    }

    async fn write(&self, stream: u32, body: frame::Body) {
      let frame = Frame {
        stream,
        body: Some(body),
        extensions: HashMap::new(),
      };
      let mut bytes = (frame.encoded_len() as u32).to_be_bytes().to_vec();
      frame.encode(&mut bytes).expect("encodable");
      // The client may be gone at the end of a test.
      let _ = self.writer.lock().await.write_all(&bytes).await;
    }

    async fn read(self, mut reader: FramedRead<ReadHalf<DuplexStream>, LengthDelimitedCodec>) {
      while let Some(Ok(bytes)) = reader.next().await {
        let frame = Frame::decode(bytes).expect("decodable");
        let id = frame.stream;
        match frame.body {
          Some(frame::Body::Credit(credit)) => self.ledger.send_modify(|l| {
            if id == 0 {
              l.session += credit.bytes;
            } else {
              *l.returned.entry(id).or_default() += credit.bytes;
              if let Some(stream) = l.streams.get_mut(&id) {
                *stream += credit.bytes;
              }
            }
          }),
          Some(frame::Body::Ping(ping)) => {
            self.ledger.send_modify(|l| l.pings += 1);
            self
              .write(
                0,
                frame::Body::Pong(rbep::Pong {
                  timestamp_ms: ping.timestamp_ms,
                }),
              )
              .await;
          }
          Some(frame::Body::Pong(_)) => self.ledger.send_modify(|l| l.pongs += 1),
          Some(frame::Body::Open(rbep::StreamOpen { kind: Some(kind) })) => {
            self.ledger.send_modify(|l| {
              l.streams.insert(id, l.client_limit);
              l.opened.push(id);
            });
            tokio::spawn(self.clone().run(id, kind));
          }
          // Without its entry, `spend` ends the stream's writer (spec §5).
          Some(frame::Body::Close(_)) if id != 0 => self.ledger.send_modify(|l| {
            l.streams.remove(&id);
          }),
          _ => {}
        }
      }
    }

    async fn run(self, id: u32, kind: rbep::stream_open::Kind) {
      match kind {
        rbep::stream_open::Kind::Exec(start) => {
          self
            .write(
              id,
              exec_output(rbep::exec_output::Body::Started(rbep::ExecStarted {
                pid: 1,
                process: String::new(),
              })),
            )
            .await;
          match start.argv[0].as_str() {
            "yes" => {
              self.stdout(id, None).await;
            }
            "echo" | "true" => {
              let line = match start.argv[0].as_str() {
                "echo" => format!("{}\n", start.argv[1..].join(" ")).into_bytes(),
                _ => Vec::new(),
              };
              if self.stdout(id, Some(line)).await {
                self
                  .write(
                    id,
                    exec_output(rbep::exec_output::Body::Exited(rbep::ExecExited {
                      status: Some(rbep::exec_exited::Status::Code(0)),
                    })),
                  )
                  .await;
                self
                  .write(
                    id,
                    frame::Body::Close(rbep::StreamClose {
                      code: rbep::StatusCode::Ok.into(),
                      message: String::new(),
                    }),
                  )
                  .await;
              }
            }
            other => panic!("this server runs yes, echo and true, not {other}"),
          }
        }
        rbep::stream_open::Kind::Fs(_) => {
          let mounted = rbep::FsResponse {
            id: 0,
            body: Some(rbep::fs_response::Body::Mounted(rbep::FsMounted {
              root: Some(rbep::FsAttr {
                ino: 1,
                ..Default::default()
              }),
              max_io_bytes: 1 << 20,
              ..Default::default()
            })),
          };
          // Spec §4: a file response counts its encoded size and is never split.
          let size = mounted.encoded_len() as u64;
          if self.spend(id, size, size).await.is_some() {
            self.write(id, frame::Body::FsResponse(mounted)).await;
          }
        }
        other => panic!("unexpected stream {other:?}"),
      }
    }

    /// Writes `data`, or `y` without end when it is `None`. False when the
    /// client closed the stream first.
    async fn stdout(&self, id: u32, data: Option<Vec<u8>>) -> bool {
      let mut at = 0usize;
      loop {
        let want = match &data {
          Some(data) if at == data.len() => return true,
          Some(data) => (data.len() - at) as u64,
          None => CHUNK,
        }
        .min(CHUNK);
        let Some(n) = self.spend(id, 1, want).await else {
          return false;
        };
        let bytes = match &data {
          Some(data) => data[at..at + n as usize].to_vec(),
          None => vec![b'y'; n as usize],
        };
        at += n as usize;
        self.write(id, exec_output(rbep::exec_output::Body::Stdout(bytes))).await;
      }
    }

    /// Waits until the stream and the session both hold `least` bytes of
    /// credit, then spends up to `most`. `None` once the client closed the
    /// stream.
    async fn spend(&self, id: u32, least: u64, most: u64) -> Option<u64> {
      let mut changes = self.ledger.subscribe();
      loop {
        drop(changes.borrow_and_update());
        let mut spent = None;
        let mut closed = false;
        self.ledger.send_if_modified(|l| {
          let Some(stream) = l.streams.get(&id).copied() else {
            closed = true;
            return false;
          };
          let n = most.min(stream).min(l.session);
          if n < least {
            return false;
          }
          l.streams.insert(id, stream - n);
          l.session -= n;
          *l.sent.entry(id).or_default() += n;
          spent = Some(n);
          true
        });
        if closed {
          return None;
        }
        if spent.is_some() {
          return spent;
        }
        changes.changed().await.ok()?;
      }
    }
  }

  fn exec_output(body: rbep::exec_output::Body) -> frame::Body {
    frame::Body::ExecOutput(rbep::ExecOutput {
      offset: 0,
      body: Some(body),
    })
  }

  async fn connected(capacity: usize) -> (EndpointExecutor, Session, StrictServer) {
    let (client, server) = tokio::io::duplex(capacity);
    let executor = EndpointExecutor::new("box", Box::new(Pipe(Mutex::new(Some(client)))));
    let (session, server) = tokio::join!(executor.session(), StrictServer::serve(server));
    (executor, session.expect("connected"), server)
  }

  /// With time paused, returns once no task can make progress.
  async fn settle() {
    tokio::time::sleep(Duration::from_secs(1)).await;
  }

  type Printed = Result<crate::Result<Option<Event>>, tokio::time::error::Elapsed>;

  fn describe(printed: &Printed) -> String {
    match printed {
      Ok(event) => format!("{event:?}"),
      Err(_) => format!("no output in {} s", WAIT.as_secs()),
    }
  }

  fn printed_hello(printed: &Printed) -> bool {
    matches!(printed, Ok(Ok(Some(Event::Stdout(line)))) if line == b"hello\n")
  }

  // ROOT CAUSE:
  //
  // If a client left an exec stream with output queued, that output's session
  // credit never came back, because credit was returned only in
  // `StreamReceiver::recv`.
  //
  // Before the fix, two such cancels left a strict server without session
  // credit: every stream stopped while pings kept the session up.
  // The fix returns the session credit of every frame the client drops.
  #[tokio::test(start_paused = true)]
  async fn leaving_a_stream_with_unread_output_returns_its_session_credit() {
    let (executor, session, server) = connected(1 << 20).await;
    let window = server.ledger(|l| l.session);
    let mut report = vec![format!(
      "client frame limit {} B: the server starts with that much credit per stream and {window} B for the session",
      server.ledger(|l| l.client_limit),
    )];
    for round in 1..=2 {
      let stream = ExecStream::start(&executor, start(&["yes"])).await.unwrap();
      let id = server.ledger(|l| *l.opened.last().unwrap());
      settle().await;
      assert!(server.ledger(|l| l.stalled(id)), "the server is waiting for credit");
      let (sent, unread) = server.ledger(|l| (l.sent[&id], l.unread(id)));
      drop(stream);
      tokio::time::sleep(Duration::from_secs(60)).await;
      report.push(format!(
        "cancel {round}: stream {id} sent {sent} B, {unread} B of it unread when the client left; \
         60 s later the server holds {} B of session credit",
        server.ledger(|l| l.session)
      ));
    }

    // `Pipe` panics on a second connect, so these also show that the
    // executor kept the session.
    let quiet =
      tokio::time::timeout(WAIT, async { ExecStream::start(&executor, start(&["true"])).await.unwrap().run(None).await.unwrap().exit })
        .await;
    report.push(format!("`true` then: {quiet:?}"));
    let mut echo = ExecStream::start(&executor, start(&["echo", "hello"])).await.unwrap();
    assert!(matches!(echo.next().await, Ok(Some(Event::Started(_)))));
    let (pings, pongs) = server.ledger(|l| (l.pings, l.pongs));
    server.write(0, frame::Body::Ping(rbep::Ping { timestamp_ms: 1 })).await;
    let printed = tokio::time::timeout(WAIT, echo.next()).await;
    let (requests, mut responses) = executor.fs_session().await.unwrap();
    requests
      .send(v1::SessionRequest {
        id: 1,
        body: Some(session_request::Body::Mount(v1::FsMount {
          source: "/work".into(),
          writable: true,
          ..Default::default()
        })),
      })
      .await
      .unwrap();
    let mounted = tokio::time::timeout(WAIT, responses.next()).await;
    settle().await;
    report.push(format!("`echo hello` then: {}", describe(&printed)));
    report.push(format!(
      "mount then: {}",
      if mounted.is_ok() {
        "answered".to_string()
      } else {
        format!("no answer in {} s", WAIT.as_secs())
      }
    ));
    report.push(format!(
      "meanwhile: session ended {}; the client sent {} Pings and the server answered each; the client answered {} of 1 server Ping",
      session.is_ended(),
      server.ledger(|l| l.pings) - pings,
      server.ledger(|l| l.pongs) - pongs,
    ));
    let report = report.join("\n");
    eprintln!("{report}");
    assert_eq!(server.ledger(|l| l.session), window, "the server lost session credit:\n{report}");
    assert!(printed_hello(&printed), "{report}");
    assert!(mounted.is_ok(), "{report}");
  }

  // A reader that keeps up leaves little queued, but the frames that cross
  // its `Close` were dropped without credit too. The pipe holds 64 KiB, as a
  // Linux pipe does by default (pipe(7)).
  #[tokio::test(start_paused = true)]
  async fn leaving_a_stream_that_is_being_read_returns_its_session_credit() {
    let (executor, _session, server) = connected(64 * 1024).await;
    let window = server.ledger(|l| l.session);
    let mut held = vec![window];
    let mut stopped = None;
    for round in 1..=1000 {
      let mut stream = ExecStream::start(&executor, start(&["yes"])).await.unwrap();
      let read = tokio::time::timeout(Duration::from_secs(60), async {
        let mut read = 0;
        while read < 256 * 1024 {
          match stream.next().await.unwrap() {
            Some(Event::Stdout(bytes)) => read += bytes.len(),
            Some(_) => {}
            None => panic!("the stream closed"),
          }
        }
      })
      .await;
      drop(stream);
      settle().await;
      held.push(server.ledger(|l| l.session));
      if read.is_err() {
        stopped = Some(round);
        break;
      }
    }
    let losses: Vec<u64> = held.windows(2).map(|w| w[0].saturating_sub(w[1])).collect();
    let cancels = held.len() - 1;
    let mut lines: Vec<String> = [1, 10, 50, 100, 150, cancels]
      .into_iter()
      .filter(|n| *n <= cancels)
      .map(|n| format!("after {n} cancels the server holds {} B of session credit", held[n]))
      .collect();
    lines.dedup();
    lines.push(format!(
      "loss per cancel: min {} B, mean {} B, max {} B",
      losses.iter().min().unwrap(),
      (window - held[cancels].min(window)) / cancels as u64,
      losses.iter().max().unwrap(),
    ));
    lines.push(match stopped {
      Some(round) => format!("cancel {round}: 256 KiB of output did not arrive in 60 s"),
      None => "every round read its 256 KiB".to_string(),
    });
    let report = lines.join("\n");
    eprintln!("{report}");
    assert_eq!(*held.last().unwrap(), window, "the server lost session credit:\n{report}");
  }
}

#[test]
fn repro_f1_rbep_advertises_fs_watch_capability() {
  assert!(super::WANTED.contains(&"fs.watch"), "RBEP client Hello must request fs.watch capability so remote endpoints stream FsEventBatch");
}

#[tokio::test]
async fn probe_home_resolves_remote_home_and_trims_trailing_slash() {
  let (executor, mut server) = pair();
  let script = tokio::spawn(async move {
    server.welcome(&["exec"]).await;
    let (id, start) = server.open_exec().await;
    assert_eq!(start.argv, ["/bin/sh", "-c", "printf %s \"$HOME\""]);
    assert!(start.no_stdin);
    server
      .output(
        id,
        rbep::exec_output::Body::Started(rbep::ExecStarted {
          pid: 10,
          process: String::new(),
        }),
      )
      .await;
    server.output(id, rbep::exec_output::Body::Stdout(b"/Users/alice/\n".to_vec())).await;
    server
      .output(
        id,
        rbep::exec_output::Body::Exited(rbep::ExecExited {
          status: Some(rbep::exec_exited::Status::Code(0)),
        }),
      )
      .await;
    server.close(id, rbep::StatusCode::Ok, "").await;
  });

  let home = executor.probe_home().await;
  assert_eq!(home.as_deref(), Some("/Users/alice"));
  script.await.unwrap();
}

#[tokio::test]
async fn probe_home_returns_none_when_exec_capability_is_absent() {
  let (executor, mut server) = pair();
  let script = tokio::spawn(async move {
    server.welcome(&["fs"]).await;
  });

  let home = executor.probe_home().await;
  assert_eq!(home, None);
  script.await.unwrap();
}

fn limited(argv: &[&str], key: &str, max_procs: u32, on_full: needy_api_proto::v1::CapacityOnFull) -> needy_api_proto::v1::LimitedExecStart {
  needy_api_proto::v1::LimitedExecStart {
    start: Some(start(argv)),
    capacity: Some(needy_api_proto::v1::ExecutorCapacity {
      key: key.into(),
      max_procs,
      on_full: on_full.into(),
    }),
  }
}

#[tokio::test]
async fn limited_start_rejects_when_max_procs_is_full_and_recovers_after_exit() {
  let (executor, mut server) = pair();
  let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
  tokio::spawn(async move {
    server.welcome(&["exec"]).await;
    let (first, _) = server.open_exec().await;
    server
      .output(
        first,
        rbep::exec_output::Body::Started(rbep::ExecStarted {
          pid: 101,
          process: String::new(),
        }),
      )
      .await;
    let _ = release_rx.await;
    server
      .output(
        first,
        rbep::exec_output::Body::Exited(rbep::ExecExited {
          status: Some(rbep::exec_exited::Status::Code(0)),
        }),
      )
      .await;
    server.close(first, rbep::StatusCode::Ok, "").await;

    let (second, _) = server.open_exec().await;
    server
      .output(
        second,
        rbep::exec_output::Body::Started(rbep::ExecStarted {
          pid: 102,
          process: String::new(),
        }),
      )
      .await;
    server
      .output(
        second,
        rbep::exec_output::Body::Exited(rbep::ExecExited {
          status: Some(rbep::exec_exited::Status::Code(0)),
        }),
      )
      .await;
    server.close(second, rbep::StatusCode::Ok, "").await;
    let _ = server.recv().await;
  });

  let first =
    ExecStream::start_limited(&executor, limited(&["sleep", "10"], "shared", 1, needy_api_proto::v1::CapacityOnFull::Reject)).await.unwrap();
  let err = ExecStream::start_limited(&executor, limited(&["true"], "shared", 1, needy_api_proto::v1::CapacityOnFull::Reject))
    .await
    .err()
    .expect("second process should be rejected while slot is full");
  assert_eq!(err.kind(), Kind::Exhausted, "{err}");

  let _ = release_tx.send(());
  assert_eq!(first.run(None).await.unwrap().exit.code, Some(0));

  let second =
    ExecStream::start_limited(&executor, limited(&["true"], "shared", 1, needy_api_proto::v1::CapacityOnFull::Reject)).await.unwrap();
  assert_eq!(second.run(None).await.unwrap().exit.code, Some(0));
}

#[tokio::test]
async fn limited_start_waits_for_slot_and_cancellation_never_opens_exec() {
  let (executor, mut server) = pair();
  let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
  tokio::spawn(async move {
    server.welcome(&["exec"]).await;
    let (first, _) = server.open_exec().await;
    server
      .output(
        first,
        rbep::exec_output::Body::Started(rbep::ExecStarted {
          pid: 201,
          process: String::new(),
        }),
      )
      .await;
    let _ = release_rx.await;
    server
      .output(
        first,
        rbep::exec_output::Body::Exited(rbep::ExecExited {
          status: Some(rbep::exec_exited::Status::Code(0)),
        }),
      )
      .await;
    server.close(first, rbep::StatusCode::Ok, "").await;

    let (next, start) = server.open_exec().await;
    assert_eq!(start.argv, ["survivor"], "cancelled waiter must not open an exec stream");
    server
      .output(
        next,
        rbep::exec_output::Body::Started(rbep::ExecStarted {
          pid: 202,
          process: String::new(),
        }),
      )
      .await;
    server
      .output(
        next,
        rbep::exec_output::Body::Exited(rbep::ExecExited {
          status: Some(rbep::exec_exited::Status::Code(0)),
        }),
      )
      .await;
    server.close(next, rbep::StatusCode::Ok, "").await;
    let _ = server.recv().await;
  });

  let first =
    ExecStream::start_limited(&executor, limited(&["sleep", "10"], "wait-key", 1, needy_api_proto::v1::CapacityOnFull::Wait)).await.unwrap();

  let cancelled = ExecStream::start_limited(&executor, limited(&["cancelled"], "wait-key", 1, needy_api_proto::v1::CapacityOnFull::Wait));
  assert!(tokio::time::timeout(std::time::Duration::from_millis(80), cancelled).await.is_err());

  let executor = std::sync::Arc::new(executor);
  let waiter_exec = executor.clone();
  let waiter = tokio::spawn(async move {
    ExecStream::start_limited(waiter_exec.as_ref(), limited(&["survivor"], "wait-key", 1, needy_api_proto::v1::CapacityOnFull::Wait))
      .await
      .unwrap()
      .run(None)
      .await
      .unwrap()
  });

  tokio::time::sleep(std::time::Duration::from_millis(50)).await;
  let _ = release_tx.send(());
  assert_eq!(first.run(None).await.unwrap().exit.code, Some(0));
  assert_eq!(waiter.await.unwrap().exit.code, Some(0));
}

#[tokio::test]
async fn limited_start_validates_policy_and_rejects_active_limit_mismatch() {
  let (executor, mut server) = pair();
  let (release_tx, release_rx) = tokio::sync::oneshot::channel::<()>();
  tokio::spawn(async move {
    server.welcome(&["exec"]).await;
    let (first, _) = server.open_exec().await;
    server
      .output(
        first,
        rbep::exec_output::Body::Started(rbep::ExecStarted {
          pid: 301,
          process: String::new(),
        }),
      )
      .await;
    let _ = release_rx.await;
    server
      .output(
        first,
        rbep::exec_output::Body::Exited(rbep::ExecExited {
          status: Some(rbep::exec_exited::Status::Code(0)),
        }),
      )
      .await;
    server.close(first, rbep::StatusCode::Ok, "").await;
    let _ = server.recv().await;
  });

  let missing_policy = needy_api_proto::v1::LimitedExecStart {
    start: Some(start(&["true"])),
    capacity: None,
  };
  assert_eq!(ExecStream::start_limited(&executor, missing_policy).await.err().unwrap().kind(), Kind::Invalid);

  let zero_limit = limited(&["true"], "zero", 0, needy_api_proto::v1::CapacityOnFull::Reject);
  assert_eq!(ExecStream::start_limited(&executor, zero_limit).await.err().unwrap().kind(), Kind::Invalid);

  let mut unknown_policy = limited(&["true"], "unknown", 1, needy_api_proto::v1::CapacityOnFull::Reject);
  unknown_policy.capacity.as_mut().unwrap().on_full = 99;
  assert_eq!(ExecStream::start_limited(&executor, unknown_policy).await.err().unwrap().kind(), Kind::Invalid);

  let first =
    ExecStream::start_limited(&executor, limited(&["sleep", "10"], "live", 1, needy_api_proto::v1::CapacityOnFull::Reject)).await.unwrap();
  let changed = limited(&["true"], "live", 2, needy_api_proto::v1::CapacityOnFull::Reject);
  assert_eq!(ExecStream::start_limited(&executor, changed).await.err().unwrap().kind(), Kind::Invalid);

  let _ = release_tx.send(());
  assert_eq!(first.run(None).await.unwrap().exit.code, Some(0));
}
