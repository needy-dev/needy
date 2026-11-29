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
    Session::connect(
      io,
      Hello {
        capabilities: vec!["exec".into(), "fs".into()],
        token: b"t".to_vec(),
      },
    )
    .await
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
