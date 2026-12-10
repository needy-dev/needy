//! `ProcessService` over [`Processes`]: the first request opens the exec,
//! the rest of the stream is its input.

use std::sync::Arc;

use needy_api_proto::v1::process_service_server::ProcessService;
use needy_api_proto::v1::{
  ExecRequest, ExecResponse, KillProcessRequest, KillProcessResponse, ListProcessesRequest, ListProcessesResponse, exec_request,
};
use tokio_stream::StreamExt as _;
use tonic::{Request, Response, Status, Streaming};

use super::{Streamed, caller, operator};
use crate::control::{Caller, ControlError, ExecOpen, ExecSpec, Inputs, Processes};
use crate::protocol::domain;

pub struct Adapter<P> {
  pub processes: Arc<P>,
  pub caller: Caller,
}

/// The run a call acts on: an actor's own, or the one the request names.
fn run(caller: &Caller, named: String) -> Result<String, Status> {
  match caller {
    Caller::Actor { run } => Ok(run.clone()),
    Caller::Operator | Caller::Client { .. } => Ok(named),
    Caller::Runner { .. } => Err(ControlError::role_denied("runners cannot run processes here").into()),
  }
}

/// The runner a call names; an actor's commands are placed by its run's
/// rules and may not name one.
fn runner(caller: &Caller, named: String) -> Result<String, Status> {
  match caller {
    Caller::Actor { .. } if !named.is_empty() => Err(ControlError::role_denied("an actor cannot name a runner").into()),
    _ => Ok(named),
  }
}

/// The caller's requests after the first, as input. A client stream that
/// fails ends the input, like one that closes.
fn inputs(inbound: Streaming<ExecRequest>) -> Inputs {
  let inputs = inbound
    .map_while(|message| match message {
      Ok(message) => Some(message),
      Err(status) => {
        tracing::debug!("exec: client stream: {status}");
        None
      }
    })
    .filter_map(|message| message.payload.and_then(domain::exec_input));
  Box::pin(inputs)
}

#[tonic::async_trait]
impl<P: Processes> ProcessService for Adapter<P> {
  type ExecStream = Streamed<ExecResponse>;

  async fn exec(&self, request: Request<Streaming<ExecRequest>>) -> Result<Response<Self::ExecStream>, Status> {
    let caller = caller(&self.caller, &request);
    let mut inbound = request.into_inner();
    let first = inbound.message().await?.ok_or_else(|| ControlError::Invalid("empty request stream".into()))?;
    let open = match first.payload {
      Some(exec_request::Payload::ActorStart(start)) => {
        if !caller.is_operator() {
          return Err(ControlError::role_denied("only operator clients may start actor programs").into());
        }
        let mut spec: ExecSpec = start.try_into()?;
        if spec.run.is_empty() || !spec.executor.is_empty() || !spec.runner.is_empty() {
          return Err(ControlError::Invalid("an actor program requires a run and cannot name an executor or runner".into()).into());
        }
        if spec.origin != needy_core::types::Origin::Cli {
          return Err(ControlError::Invalid("an actor program must have CLI origin".into()).into());
        }
        spec.by = Some(caller.principal());
        ExecOpen::ActorStart(spec)
      }
      Some(exec_request::Payload::Start(start)) => {
        let mut spec: ExecSpec = start.try_into()?;
        spec.run = run(&caller, spec.run)?;
        spec.runner = runner(&caller, spec.runner)?;
        spec.by = Some(caller.principal());
        ExecOpen::Start(spec)
      }
      Some(exec_request::Payload::Attach(attach)) => {
        match &caller {
          Caller::Actor { .. } => return Err(ControlError::role_denied("actors cannot attach to processes").into()),
          Caller::Runner { .. } => return Err(ControlError::role_denied("runners cannot attach to processes").into()),
          Caller::Operator | Caller::Client { .. } => {}
        }
        ExecOpen::Attach {
          process: attach.process_id,
          run: attach.run_id,
          replay: attach.replay,
          window: attach.window.map(Into::into),
          read_only: attach.read_only,
          clipboard: attach.clipboard && !attach.read_only,
        }
      }
      _ => return Err(ControlError::Invalid("the first request must start or attach".into()).into()),
    };
    let outputs = self.processes.exec(open, inputs(inbound)).await?;
    let responses = outputs.map(|output| output.map(Into::into).map_err(Status::from));
    Ok(Response::new(Box::pin(responses)))
  }

  async fn list_processes(&self, request: Request<ListProcessesRequest>) -> Result<Response<ListProcessesResponse>, Status> {
    let caller = operator(&self.caller, &request, "actors cannot list processes", "runners cannot list processes")?;
    let request = request.into_inner();
    let run = run(&caller, request.run_id)?;
    let runner = runner(&caller, request.runner)?;
    let processes = self.processes.list(&run, &runner).await?.into_iter().map(Into::into).collect();
    Ok(Response::new(ListProcessesResponse { processes }))
  }

  async fn list_terminals(
    &self,
    request: Request<needy_api_proto::v1::ListTerminalsRequest>,
  ) -> Result<Response<needy_api_proto::v1::ListTerminalsResponse>, Status> {
    operator(&self.caller, &request, "actors cannot list terminals", "runners cannot list terminals")?;
    let list = self.processes.terminals().await?;
    Ok(Response::new(needy_api_proto::v1::ListTerminalsResponse {
      terminals: list.terminals.into_iter().map(Into::into).collect(),
      issues: list
        .issues
        .into_iter()
        .map(|issue| needy_api_proto::v1::TerminalIssue {
          source: issue.source,
          message: issue.message,
        })
        .collect(),
    }))
  }

  async fn kill_process(&self, request: Request<KillProcessRequest>) -> Result<Response<KillProcessResponse>, Status> {
    let caller = operator(&self.caller, &request, "actors cannot kill processes", "runners cannot kill processes")?;
    let request = request.into_inner();
    self.processes.kill(&request.process_id, &request.signal, caller.principal()).await?;
    Ok(Response::new(KillProcessResponse {}))
  }
}

#[cfg(test)]
#[path = "process_test.rs"]
mod tests;
