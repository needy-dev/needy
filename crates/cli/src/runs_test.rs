use needy_api_client::proto::v1;

use super::*;

fn run(id: &str, name: &str, state: v1::RunState, created_at_ms: i64) -> Run {
  Run {
    run_id: id.into(),
    name: name.into(),
    state: state as i32,
    created_at_ms,
    profile: "opencode".into(),
    ..Default::default()
  }
}

fn runs() -> Vec<Run> {
  vec![
    run("aaa111", "aaa111", v1::RunState::Stopped, 1),
    run("abc222", "review", v1::RunState::Running, 3),
    run("abd333", "abd333", v1::RunState::Finished, 2),
  ]
}

#[test]
fn latest_is_the_run_created_last_whatever_its_state() {
  assert_eq!(find(&runs(), "latest").unwrap(), "abc222");
}

#[test]
fn a_prefix_or_a_name_names_one_run() {
  assert_eq!(find(&runs(), "aa").unwrap(), "aaa111");
  assert_eq!(find(&runs(), "abd").unwrap(), "abd333");
  assert_eq!(find(&runs(), "review").unwrap(), "abc222");
}

#[test]
fn a_prefix_of_several_runs_lists_them() {
  let error = find(&runs(), "ab").unwrap_err().to_string();

  assert!(error.starts_with("run ab is ambiguous: 2 runs match"), "{error}");
  assert!(error.contains("abc222") && error.contains("abd333") && !error.contains("aaa111"), "{error}");
}

#[test]
fn an_unknown_run_is_an_error() {
  assert_eq!(find(&runs(), "zz").unwrap_err().to_string(), "No run zz");
  assert!(find(&[], "latest").unwrap_err().to_string().starts_with("There is no run yet"));
}

#[test]
fn the_only_live_run_is_taken_and_ended_runs_do_not_count() {
  assert_eq!(only_live(&runs()).unwrap(), "abc222");
}

#[test]
fn no_live_run_is_an_error() {
  let ended = vec![run("aaa111", "aaa111", v1::RunState::Failed, 1)];

  assert!(only_live(&ended).unwrap_err().to_string().starts_with("no run is live"));
}

#[test]
fn several_live_runs_are_listed_with_their_id_profile_and_age() {
  let mut live = runs();
  live.push(run("fff444", "fff444", v1::RunState::Creating, 4));

  let error = only_live(&live).unwrap_err().to_string();

  let lines: Vec<&str> = error.lines().collect();
  assert!(lines[0].starts_with("2 runs are live"), "{error}");
  assert!(lines[1].split_whitespace().eq(["ID", "PROFILE", "AGE"]), "{error}");
  assert!(lines[2].trim_start().starts_with("abc222  opencode  ") && lines[2].ends_with(" ago"), "{error}");
  assert!(lines[3].trim_start().starts_with("fff444  opencode  "), "{error}");
}

fn context() -> crate::cli::Context {
  crate::cli::Context {
    config: None,
    selected_context: Some("example".into()),
    address: None,
    credential_file: None,
    diagnostic_format: crate::diagnostics::Format::Human,
    quiet: true,
  }
}

/// A real gRPC endpoint whose inventory can be unavailable while one run is
/// still readable. This catches an unnecessary dependency on global history.
async fn selector_server(found: Run, listed: Result<Vec<Run>, tonic::Code>) -> Client {
  use bytes::Bytes;
  use prost::Message as _;

  let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
  let endpoint = format!("http://{}", listener.local_addr().unwrap());
  tokio::spawn(async move {
    while let Ok((socket, _)) = listener.accept().await {
      let found = found.clone();
      let listed = listed.clone();
      tokio::spawn(async move {
        let mut connection = h2::server::handshake(socket).await.unwrap();
        while let Some(Ok((request, mut response))) = connection.accept().await {
          let get = request.uri().path().ends_with("/GetRun");
          let found = found.clone();
          let listed = listed.clone();
          tokio::spawn(async move {
            let mut body = request.into_body();
            while let Some(chunk) = body.data().await {
              let chunk = chunk.unwrap();
              body.flow_control().release_capacity(chunk.len()).unwrap();
            }
            let reply = if get {
              Ok(v1::GetRunResponse { run: Some(found) }.encode_to_vec())
            } else {
              listed.map(|runs| v1::ListRunsResponse { runs }.encode_to_vec())
            };
            let headers = http::Response::builder().header("content-type", "application/grpc").body(()).unwrap();
            let mut output = response.send_response(headers, false).unwrap();
            let status = match reply {
              Ok(payload) => {
                // gRPC Length-Prefixed-Message; use the canonical prost schema.
                // https://github.com/grpc/grpc/blob/3977c30/doc/PROTOCOL-HTTP2.md
                let mut frame = vec![0];
                frame.extend_from_slice(&(payload.len() as u32).to_be_bytes());
                frame.extend_from_slice(&payload);
                output.send_data(Bytes::from(frame), false).unwrap();
                tonic::Code::Ok
              }
              Err(code) => code,
            };
            output
              .send_trailers(http::HeaderMap::from_iter([("grpc-status".parse().unwrap(), (status as i32).to_string().parse().unwrap())]))
              .unwrap();
          });
        }
      });
    }
  });
  Client::connect(&endpoint).await.unwrap()
}

#[tokio::test]
async fn an_exact_run_id_does_not_depend_on_the_history_inventory() {
  let id = "aabbccddeeff";
  let client = selector_server(run(id, "example", v1::RunState::Running, 1), Err(tonic::Code::Unavailable)).await;
  assert_eq!(select(&client, Some(id.into()), &context()).await.unwrap(), id);
}

#[tokio::test]
async fn a_short_reference_still_reports_inventory_ambiguity() {
  let client = selector_server(runs()[1].clone(), Ok(runs())).await;
  let error = select(&client, Some("ab".into()), &context()).await.unwrap_err().to_string();
  assert!(error.starts_with("run ab is ambiguous: 2 runs match"), "{error}");
}

#[tokio::test]
async fn a_live_name_cannot_shadow_an_ended_exact_id() {
  let id = "aabbccddeeff";
  let live = run("ffeeddccbbaa", id, v1::RunState::Running, 2);
  let ended = run(id, "ended", v1::RunState::Stopped, 1);
  let client = selector_server(live.clone(), Ok(vec![ended, live])).await;
  assert_eq!(select(&client, Some(id.into()), &context()).await.unwrap(), id);
}

#[tokio::test]
async fn latest_still_selects_the_last_created_run() {
  let client = selector_server(runs()[0].clone(), Ok(runs())).await;
  assert_eq!(select(&client, Some("latest".into()), &context()).await.unwrap(), "abc222");
}
