//! Direct inspection stays usable when loading the history inventory fails.

use super::*;
use needy_api_client::proto::v1;
use prost::Message as _;
use std::os::unix::fs::PermissionsExt;

async fn lookup_control(reply: Result<Option<v1::Run>, tonic::Code>) -> (String, tokio::task::JoinHandle<()>) {
  lookup_with_history(reply, Err(tonic::Code::Unavailable)).await
}

async fn lookup_with_history(
  reply: Result<Option<v1::Run>, tonic::Code>,
  history: Result<Vec<v1::Run>, tonic::Code>,
) -> (String, tokio::task::JoinHandle<()>) {
  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let address = format!("tcp://{}", listener.local_addr().unwrap());
  let server = tokio::spawn(async move {
    while let Ok((socket, _)) = listener.accept().await {
      let reply = reply.clone();
      let history = history.clone();
      tokio::spawn(async move {
        let mut connection = h2::server::handshake(socket).await.unwrap();
        while let Some(Ok((request, mut response))) = connection.accept().await {
          let get = request.uri().path().ends_with("/GetRun");
          let reply = reply.clone();
          let history = history.clone();
          tokio::spawn(async move {
            let mut body = request.into_body();
            let mut frame = Vec::new();
            while let Some(chunk) = body.data().await {
              let chunk = chunk.unwrap();
              body.flow_control().release_capacity(chunk.len()).unwrap();
              frame.extend_from_slice(&chunk);
            }
            let result = if get {
              let request = v1::GetRunRequest::decode(&frame[5..]).unwrap();
              assert_eq!(request.run_id, "shared-example");
              reply.map(|run| v1::GetRunResponse { run }.encode_to_vec())
            } else {
              history.map(|runs| v1::ListRunsResponse { runs }.encode_to_vec())
            };
            let headers = http::Response::builder().header("content-type", "application/grpc").body(()).unwrap();
            let mut output = response.send_response(headers, false).unwrap();
            let status = match result {
              Ok(payload) => {
                // Canonical gRPC Length-Prefixed-Message, as in runs_test.rs.
                let mut frame = vec![0];
                frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                frame.extend_from_slice(&payload);
                output.send_data(bytes::Bytes::from(frame), false).unwrap();
                tonic::Code::Ok
              }
              Err(code) => code,
            };
            let mut trailers = http::HeaderMap::from_iter([
              ("grpc-status".parse().unwrap(), (status as i32).to_string().parse().unwrap()),
              ("grpc-message".parse().unwrap(), "lookup control fault".parse().unwrap()),
            ]);
            if status == tonic::Code::InvalidArgument {
              let diagnostic = v1::ErrorDiagnostic {
                reason: "run.ambiguous".into(),
                ..Default::default()
              };
              let status = needy_api_client::diagnostic::with_status(tonic::Status::invalid_argument("lookup control fault"), diagnostic);
              trailers.extend(status.metadata().clone().into_headers());
            }
            output.send_trailers(trailers).unwrap();
          });
        }
      });
    }
  });
  (address, server)
}

fn get(home: &Home, address: &str, missing_ok: bool) -> Output {
  get_live(home, address, missing_ok, false)
}

fn get_live(home: &Home, address: &str, missing_ok: bool, live_only: bool) -> Output {
  let credential = home.write("credential", "example-credential");
  std::fs::set_permissions(&credential, std::fs::Permissions::from_mode(0o600)).unwrap();
  let mut command = home.needy();
  command.args([
    "run",
    "--address",
    address,
    "--credential-file",
    credential.to_str().unwrap(),
    "get",
    "shared-example",
    "-o",
    "json",
  ]);
  if missing_ok {
    command.arg("--missing-ok");
  }
  if live_only {
    command.arg("--live-only");
  }
  command.output().unwrap()
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn direct_run_lookup_works_without_the_history_inventory() {
  let home = Home::new();
  let found = v1::Run {
    run_id: "aabbccddeeff".into(),
    name: "shared-example".into(),
    state: v1::RunState::Running as i32,
    actor_state: v1::ActorState::Ready as i32,
    ..Default::default()
  };
  let (address, server) = lookup_control(Ok(Some(found))).await;
  let result = get(&home, &address, false);
  server.abort();
  assert!(result.status.success(), "{}", stderr(&result));
  let row: serde_json::Value = serde_json::from_slice(&result.stdout).unwrap();
  assert_eq!(row["id"], "aabbccddeeff");
  assert_eq!(row["name"], "shared-example");
  assert_eq!(row["state"], "running");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn optional_run_lookup_only_ignores_a_missing_run() {
  let home = Home::new();
  let (address, server) = lookup_control(Err(tonic::Code::NotFound)).await;
  let optional = get(&home, &address, true);
  let required = get(&home, &address, false);
  server.abort();
  assert!(optional.status.success(), "{}", stderr(&optional));
  assert_eq!(serde_json::from_slice::<serde_json::Value>(&optional.stdout).unwrap(), serde_json::Value::Null);
  assert!(!required.status.success());
  assert!(stderr(&required).contains("lookup control fault"), "{}", stderr(&required));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn optional_run_lookup_keeps_control_errors() {
  let home = Home::new();
  let (address, server) = lookup_control(Err(tonic::Code::Unavailable)).await;
  let result = get(&home, &address, true);
  server.abort();
  assert!(!result.status.success());
  assert!(result.stdout.is_empty());
  assert!(stderr(&result).contains("lookup control fault"), "{}", stderr(&result));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn an_empty_successful_lookup_is_not_treated_as_a_missing_run() {
  let home = Home::new();
  let (address, server) = lookup_control(Ok(None)).await;
  let result = get(&home, &address, true);
  server.abort();
  assert!(!result.status.success());
  assert!(result.stdout.is_empty());
  assert!(stderr(&result).contains("GetRun returned no run"), "{}", stderr(&result));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn several_ended_runs_do_not_prevent_starting_a_new_shared_environment() {
  let home = Home::new();
  let ended = |id: &str| v1::Run {
    run_id: id.into(),
    name: "shared-example".into(),
    state: v1::RunState::Stopped as i32,
    ..Default::default()
  };
  let (address, server) =
    lookup_with_history(Err(tonic::Code::InvalidArgument), Ok(vec![ended("aabbccddeeff"), ended("ffeeddccbbaa")])).await;
  let result = get_live(&home, &address, true, true);
  server.abort();
  assert!(result.status.success(), "{}", stderr(&result));
  assert_eq!(serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap(), serde_json::Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_live_lookup_does_not_return_an_ended_run() {
  let home = Home::new();
  let ended = v1::Run {
    run_id: "aabbccddeeff".into(),
    name: "shared-example".into(),
    state: v1::RunState::Stopped as i32,
    ..Default::default()
  };
  let (address, server) = lookup_control(Ok(Some(ended))).await;
  let result = get_live(&home, &address, true, true);
  server.abort();
  assert!(result.status.success(), "{}", stderr(&result));
  assert_eq!(serde_json::from_slice::<serde_json::Value>(&result.stdout).unwrap(), serde_json::Value::Null);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn ambiguous_live_names_are_not_silently_reused() {
  let home = Home::new();
  let live = |id: &str| v1::Run {
    run_id: id.into(),
    name: "shared-example".into(),
    state: v1::RunState::Running as i32,
    ..Default::default()
  };
  let (address, server) = lookup_with_history(Err(tonic::Code::InvalidArgument), Ok(vec![live("aabbccddeeff"), live("ffeeddccbbaa")])).await;
  let result = get_live(&home, &address, true, true);
  server.abort();
  assert!(!result.status.success());
  assert!(result.stdout.is_empty());
  assert!(stderr(&result).contains("lookup control fault"), "{}", stderr(&result));
}
