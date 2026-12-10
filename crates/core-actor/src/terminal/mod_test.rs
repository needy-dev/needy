use std::os::unix::fs::PermissionsExt;
use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use needy_api_client::Client;
use needy_api_client::exec::{Event, ExecStream};
use needy_api_proto::v1::process_service_server::ProcessServiceServer;
use needy_api_proto::v1::{ClipboardResponse, ClipboardStatus, ExecAttach, StageFileRequest};
use needy_core_executor::process::{Host, Spec};
use needy_core_executor::service::ExecutorService;
use tokio::sync::Notify;
use tokio_stream::wrappers::UnixListenerStream;
use tokio_util::sync::CancellationToken;

use super::attachments::sanitize_filename;
use super::clipboard::{bind_socket, serve_socket};
use super::shim::{Action, Tool, parse_args, run as run_shim};
use super::*;

#[tokio::test]
async fn independent_actor_terminals_route_clipboard_only_to_their_own_client() {
  let dir = tempfile::tempdir().unwrap();
  let grpc = dir.path().join("actor.sock");
  let host = Host::default();
  let service = TerminalService {
    programs: Some(programs::Programs {
      wrapper: vec![],
      env: Default::default(),
      cwd: "/".into(),
    }),
    sessions: sessions::Sessions::new(dir.path().join("s"), dir.path().join("p"), None),
    processes: ExecutorService {
      host: host.clone(),
      name: "actor".into(),
    },
    start: Arc::new(Notify::new()),
    clipboard: Arc::new(ClipboardHub::default()),
    attachments: Arc::new(AttachmentStore::new(dir.path().join("paste"), None)),
  };
  let listener = tokio::net::UnixListener::bind(&grpc).unwrap();
  let cancel = CancellationToken::new();
  let stop = cancel.clone();
  tokio::spawn(async move {
    tonic::transport::Server::builder()
      .add_service(ProcessServiceServer::new(service))
      .serve_with_incoming_shutdown(UnixListenerStream::new(listener), stop.cancelled_owned())
      .await
      .unwrap();
  });
  let client = Client::connect(&format!("unix:{}", grpc.display())).await.unwrap();
  let start = || needy_api_proto::v1::ExecStart {
    argv: vec![
      "/bin/sh".into(),
      "-c".into(),
      "printf '%s\\n' \"$NEEDY_CLIPBOARD_SOCKET\"; read line".into(),
    ],
    tty: Some(needy_api_proto::v1::WindowSize { rows: 24, cols: 80 }),
    ..Default::default()
  };
  let mut first = ExecStream::start_actor(&client, start()).await.unwrap();
  let mut second = ExecStream::start_actor(&client, start()).await.unwrap();
  async fn socket(stream: &mut ExecStream) -> String {
    let mut bytes = Vec::new();
    loop {
      if let Some(Event::Stdout(value)) = stream.next().await.unwrap() {
        bytes.extend(value);
        if bytes.contains(&b'\n') {
          return String::from_utf8(bytes).unwrap().trim().into();
        }
      }
    }
  }
  let a = socket(&mut first).await;
  let b = socket(&mut second).await;
  assert_ne!(a, b);
  for (path, stream, content) in [
    (a, &mut first, b"first".to_vec()),
    (b, &mut second, b"second".to_vec()),
  ] {
    let requested = tokio::task::spawn_blocking(move || shim::query_socket(Path::new(&path), vec!["image/png".into()], 64));
    let response = tokio::time::timeout(Duration::from_secs(3), stream.next()).await.unwrap().unwrap();
    let Some(Event::ClipboardRequest(request)) = response else {
      panic!("no clipboard request: {response:?}");
    };
    stream
      .input()
      .clipboard_response(ClipboardResponse {
        id: request.id,
        status: ClipboardStatus::Ok.into(),
        mime_type: "image/png".into(),
        data: content.clone(),
        ..Default::default()
      })
      .await
      .unwrap();
    assert_eq!(requested.await.unwrap().unwrap().data, content);
  }
  first.input().stdin(b"done\n".to_vec()).await.unwrap();
  second.input().stdin(b"done\n".to_vec()).await.unwrap();
  host.shutdown().await;
  cancel.cancel();
}

#[test]
fn attachment_filenames_are_sanitized_and_never_escape_directory() {
  assert_eq!(sanitize_filename("/Users/example/Desktop/Screen Shot 1.png"), "Screen_Shot_1.png");
  assert_eq!(sanitize_filename("../../etc/passwd"), "passwd");
  assert_eq!(sanitize_filename("...hidden.png"), "hidden.png");
  assert_eq!(sanitize_filename("C:\\Users\\demo\\a b.jpg"), "a_b.jpg");
  assert_eq!(sanitize_filename("..."), "paste.png");
  let long = format!("{}.webp", "a".repeat(120));
  let cleaned = sanitize_filename(&long);
  assert!(cleaned.len() <= 80);
  assert!(cleaned.ends_with(".webp"), "{cleaned}");
}

#[test]
fn attachment_store_writes_private_files_and_evicts_oldest_over_budget() {
  let dir = tempfile::tempdir().unwrap();
  let paste_dir = dir.path().join("paste");
  let store = AttachmentStore::with_limits(paste_dir.clone(), None, 64, 100);

  let p1 = store.stage("first.png", &[1u8; 40]).unwrap();
  let p2 = store.stage("second.png", &[2u8; 40]).unwrap();
  assert!(p1.starts_with(&paste_dir));
  assert_eq!(std::fs::metadata(&p1).unwrap().permissions().mode() & 0o777, 0o600);
  assert_eq!(std::fs::metadata(&paste_dir).unwrap().permissions().mode() & 0o777, 0o700);
  assert_eq!(std::fs::read(&p1).unwrap(), vec![1u8; 40]);

  // Adding a third 40-byte file pushes total to 120 > 100, evicting `p1`.
  let p3 = store.stage("third.png", &[3u8; 40]).unwrap();
  assert!(!p1.exists(), "oldest file should be evicted");
  assert!(p2.exists());
  assert!(p3.exists());

  assert!(store.stage("empty.png", &[]).is_err());
  assert!(store.stage("too-big.png", &[0u8; 65]).is_err());
}

#[test]
fn shim_parses_wl_paste_and_xclip_flags() {
  let s = |v: &[&str]| v.iter().map(|s| s.to_string()).collect::<Vec<_>>();

  assert_eq!(
    parse_args(Tool::WlPaste, &s(&["--list-types"])).unwrap(),
    Action::ListTypes {
      xclip_targets: false
    }
  );
  assert_eq!(
    parse_args(Tool::WlPaste, &s(&["--type", "image/png", "--no-newline"])).unwrap(),
    Action::Read {
      mime_types: vec!["image/png".into()],
      append_newline: false,
    }
  );
  assert_eq!(
    parse_args(Tool::WlPaste, &s(&["--type=image/jpeg"])).unwrap(),
    Action::Read {
      mime_types: vec!["image/jpeg".into()],
      append_newline: true,
    }
  );
  assert_eq!(
    parse_args(Tool::WlPaste, &s(&["-timage/png"])).unwrap(),
    Action::Read {
      mime_types: vec!["image/png".into()],
      append_newline: true,
    }
  );
  assert!(matches!(parse_args(Tool::WlPaste, &s(&["--version"])).unwrap(), Action::Version(_)));
  assert!(matches!(parse_args(Tool::Xclip, &s(&["-version"])).unwrap(), Action::Version(_)));
  assert_eq!(
    parse_args(Tool::WlPaste, &s(&[])).unwrap(),
    Action::Read {
      mime_types: vec!["text/plain;charset=utf-8".into(), "text/plain".into()],
      append_newline: true,
    }
  );
  assert_eq!(parse_args(Tool::WlPaste, &s(&["--primary"])).unwrap(), Action::EmptySelection);

  assert_eq!(
    parse_args(Tool::Xclip, &s(&["-selection", "clipboard", "-t", "TARGETS", "-o"])).unwrap(),
    Action::ListTypes {
      xclip_targets: true
    }
  );
  assert_eq!(
    parse_args(Tool::Xclip, &s(&["-sel", "clip", "-t", "image/png", "-o"])).unwrap(),
    Action::Read {
      mime_types: vec!["image/png".into()],
      append_newline: false,
    }
  );
  assert_eq!(
    parse_args(Tool::Xclip, &s(&["-selection", "clipboard", "-o"])).unwrap(),
    Action::Read {
      mime_types: vec!["text/plain;charset=utf-8".into(), "text/plain".into()],
      append_newline: false,
    }
  );
  assert_eq!(parse_args(Tool::Xclip, &s(&["-selection", "primary", "-o"])).unwrap(), Action::EmptySelection);
  assert_eq!(parse_args(Tool::Xclip, &s(&["-selection", "clipboard", "-i"])).unwrap(), Action::UnsupportedWrite);
  assert_eq!(Tool::from_argv0("/run/needy/tools/wl-paste"), Some(Tool::WlPaste));
  assert_eq!(Tool::from_argv0("xclip"), Some(Tool::Xclip));
  assert_eq!(Tool::from_argv0("other"), None);
}

#[tokio::test]
async fn terminal_service_stages_files_and_routes_clipboard_to_active_writable_seat() {
  let dir = tempfile::tempdir().unwrap();
  let grpc_sock = dir.path().join("process.sock");
  let clip_sock = dir.path().join("clipboard.sock");
  let paste_dir = dir.path().join("paste");

  let host = Host::default();
  let proc = host
    .spawn(Spec {
      argv: vec!["sh".into(), "-c".into(), "sleep 30".into()],
      cwd: String::new(),
      env: Vec::new(),
      clear_env: false,
      tty: Some((24, 80)),
      no_stdin: false,
      run_id: "r1".into(),
      search_path_if_missing: false,
    })
    .unwrap();

  let clipboard = Arc::new(ClipboardHub::with_timeout(Duration::from_secs(2)));
  let attachments = Arc::new(AttachmentStore::new(paste_dir.clone(), None));
  let service = TerminalService {
    sessions: sessions::Sessions::new(dir.path().join("sessions"), dir.path().join("p"), None),
    programs: None,
    processes: ExecutorService {
      host: host.clone(),
      name: "actor".into(),
    },
    start: Arc::new(Notify::new()),
    clipboard: clipboard.clone(),
    attachments,
  };

  let cancel = CancellationToken::new();
  let clip_listener = bind_socket(&clip_sock, None).unwrap();
  tokio::spawn(serve_socket(clip_listener, clipboard.clone(), cancel.clone()));

  let grpc_listener = tokio::net::UnixListener::bind(&grpc_sock).unwrap();
  let shutdown = cancel.clone();
  tokio::spawn(async move {
    tonic::transport::Server::builder()
      .add_service(ProcessServiceServer::new(service).max_decoding_message_size(usize::MAX).max_encoding_message_size(usize::MAX))
      .serve_with_incoming_shutdown(UnixListenerStream::new(grpc_listener), shutdown.cancelled_owned())
      .await
      .unwrap();
  });

  let client = Client::connect(&format!("unix:{}", grpc_sock.display())).await.unwrap();

  // Client 1: writable + clipboard enabled.
  let mut s1 = ExecStream::attach(
    &client,
    ExecAttach {
      process_id: proc.id.clone(),
      replay: false,
      read_only: false,
      clipboard: true,
      ..Default::default()
    },
  )
  .await
  .unwrap();
  let started = match s1.next().await.unwrap().unwrap() {
    Event::Started(s) => s,
    other => panic!("expected Started, got {other:?}"),
  };
  assert!(started.supports_stage_file);

  // Client 2: read-only viewer (must never stage files or receive clipboard requests).
  let mut ro = ExecStream::attach(
    &client,
    ExecAttach {
      process_id: proc.id.clone(),
      replay: false,
      read_only: true,
      clipboard: true,
      ..Default::default()
    },
  )
  .await
  .unwrap();
  let _ = ro.next().await.unwrap();

  ro.input()
    .stage_file(StageFileRequest {
      id: 1,
      filename: "bad.png".into(),
      mime_type: "image/png".into(),
      data: b"\x89PNG\r\n\x1a\n".to_vec(),
    })
    .await
    .unwrap();
  loop {
    if let Event::StageFileResponse(resp) = ro.next().await.unwrap().unwrap() {
      assert_eq!(resp.id, 1);
      assert!(!resp.error.is_empty());
      assert!(resp.path.is_empty());
      break;
    }
  }

  // Writable client stages an image successfully.
  let png = b"\x89PNG\r\n\x1a\npayload".to_vec();
  s1.input()
    .stage_file(StageFileRequest {
      id: 7,
      filename: "Screen Shot.png".into(),
      mime_type: "image/png".into(),
      data: png.clone(),
    })
    .await
    .unwrap();
  let staged_path = loop {
    if let Event::StageFileResponse(resp) = s1.next().await.unwrap().unwrap() {
      assert_eq!(resp.id, 7);
      assert!(resp.error.is_empty(), "unexpected error: {}", resp.error);
      break resp.path;
    }
  };
  assert!(Path::new(&staged_path).starts_with(&paste_dir));
  assert_eq!(std::fs::read(&staged_path).unwrap(), png);

  // Run the guest `xclip` shim over the local clipboard socket while client 1 answers.
  let sock_for_shim = clip_sock.clone();
  let shim_task = tokio::task::spawn_blocking(move || {
    let mut out = Vec::new();
    let mut err = Vec::new();
    let args = vec![
      "-selection".into(),
      "clipboard".into(),
      "-t".into(),
      "image/png".into(),
      "-o".into(),
    ];
    let code = run_shim(Tool::Xclip, &args, &sock_for_shim, &mut out, &mut err);
    (code, out, String::from_utf8_lossy(&err).into_owned())
  });

  loop {
    if let Event::ClipboardRequest(req) = s1.next().await.unwrap().unwrap() {
      assert_eq!(req.mime_types, vec!["image/png"]);
      s1.input()
        .clipboard_response(ClipboardResponse {
          id: req.id,
          status: ClipboardStatus::Ok.into(),
          available_mime_types: vec!["image/png".into()],
          mime_type: "image/png".into(),
          data: png.clone(),
          error: String::new(),
        })
        .await
        .unwrap();
      break;
    }
  }

  let (code, out, err) = shim_task.await.unwrap();
  assert_eq!(code, 0, "stderr: {err}");
  assert_eq!(out, png);

  cancel.cancel();
  host.shutdown().await;
}
