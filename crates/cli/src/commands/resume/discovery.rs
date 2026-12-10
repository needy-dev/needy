use std::sync::Arc;
use std::time::Duration;

use anyhow::Result;
use futures_util::{Stream, StreamExt as _, stream};
use needy_api_client::proto::v1::{ListTerminalsRequest, ListTerminalsResponse};

use crate::cli::Context;
use crate::connection::Resolved;

pub(super) struct Source {
  pub label: String,
  pub selection: Result<Arc<Resolved>, String>,
}

pub(super) fn sources(ctx: &Context, selected_only: bool) -> Result<Vec<Source>> {
  if selected_only || ctx.selected_context.is_some() || ctx.address.is_some() {
    let selection = crate::connection::resolve(ctx)?;
    return Ok(vec![Source {
      label: selection.context.clone().unwrap_or_else(|| "direct".into()),
      selection: Ok(Arc::new(selection)),
    }]);
  }
  let config_file = match &ctx.config {
    Some(file) => file.clone(),
    None => crate::connection::inherited()?.map(|execution| execution.config_file).unwrap_or(ctx.configuration_file()?),
  };
  let config = crate::configuration::load(&config_file)?;
  let mut sources = Vec::new();
  for label in std::iter::once("local".to_string()).chain(config.contexts.keys().cloned()) {
    let context = Context {
      config: Some(config_file.clone()),
      selected_context: Some(label.clone()),
      address: None,
      credential_file: None,
      diagnostic_format: ctx.diagnostic_format,
      quiet: ctx.quiet,
    };
    let selection = match crate::connection::resolve(&context) {
      Ok(selection) => Ok(Arc::new(selection)),
      Err(error)
        if label == "local"
          && error.chain().any(|e| e.downcast_ref::<std::io::Error>().is_some_and(|e| e.kind() == std::io::ErrorKind::NotFound)) =>
      {
        continue;
      }
      Err(error) => Err(error.to_string()),
    };
    sources.push(Source { label, selection });
  }
  Ok(sources)
}

pub(super) struct Inventory {
  pub response: ListTerminalsResponse,
  pub selection: Arc<Resolved>,
}

pub(super) type Updates = std::pin::Pin<Box<dyn Stream<Item = (usize, Result<Inventory, String>)> + Send>>;

/// Futures belong to the open picker: dropping the stream cancels its pending
/// RPCs. Results are yielded per context instead of waiting for every machine.
pub(super) fn scan(sources: &[Source]) -> Updates {
  let pending: Vec<_> = sources.iter().enumerate().map(|(index, source)| (index, source.selection.clone())).collect();
  Box::pin(
    stream::iter(pending)
      .map(|(index, selection)| async move {
        let result = match selection {
          Err(error) => Err(error),
          Ok(selection) => {
            match tokio::time::timeout(Duration::from_secs(5), async {
              let (client, snapshot) = selection.connect_discovery().await.map_err(|e| format!("{e:#}"))?;
              client
                .processes()
                .list_terminals(ListTerminalsRequest {})
                .await
                .map(|r| Inventory {
                  response: r.into_inner(),
                  selection: Arc::new(snapshot),
                })
                .map_err(|e| {
                  if e.code() == tonic::Code::Unimplemented {
                    "upgrade control to enable terminal discovery".to_string()
                  } else {
                    e.message().to_string()
                  }
                })
            })
            .await
            {
              Ok(result) => result,
              Err(_) => Err("connection or inventory timed out; check this context before retrying".into()),
            }
          }
        };
        (index, result)
      })
      .buffer_unordered(4),
  )
}
