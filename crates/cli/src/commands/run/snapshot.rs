//! Temporary changes to the locally resolved profile submitted for one creation.

use std::collections::BTreeMap;
use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow, bail};
use needy_config::{Source, profile};
use serde_yaml::Value;

#[derive(clap::Args, Default)]
pub(super) struct Overrides {
  /// Replace the actor image for this creation.
  #[arg(long)]
  image: Option<String>,
  /// Replace the actor workspace path (inside the actor).
  #[arg(long)]
  workspace: Option<String>,
  /// Replace the workspace source: executor:NAME:PATH or host:PATH.
  #[arg(long)]
  workspace_from: Option<String>,
  /// Allow the actor to write the workspace source.
  #[arg(long)]
  workspace_writable: bool,
  /// Set one actor environment entry; repeat for multiple entries.
  #[arg(short = 'e', long = "env", value_name = "KEY=VALUE", value_parser = crate::commands::parse_env)]
  pub(super) env: Vec<(String, String)>,
  /// Read actor environment entries from a file; repeat to merge files in order.
  /// Without this option, read only .env in the client's current directory if present.
  #[arg(long, value_name = "PATH")]
  env_file: Vec<PathBuf>,
  /// Replace the driving program, using shell quoting to split its arguments.
  #[arg(long)]
  entry_command: Option<String>,
}

pub(super) fn resolve(source: &Source, overrides: Overrides) -> Result<profile::Resolved> {
  let resolved = profile::resolve(source)?;
  let mut document: Value = serde_yaml::from_str(&resolved.yaml)?;
  let actor = &mut document["actor"];
  let image_overridden = overrides.image.is_some();
  if let Some(image) = overrides.image {
    actor["image"] = image.into();
  }
  if let Some(workspace) = overrides.workspace {
    actor["workspace"]["path"] = workspace.into();
  }
  if let Some(from) = overrides.workspace_from {
    actor["workspace"]["from"] = from.into();
  }
  if overrides.workspace_writable {
    actor["workspace"]["writable"] = true.into();
  }
  for (key, value) in read_environment(&overrides.env_file)?.into_iter().chain(overrides.env) {
    actor["env"][key] = value.into();
  }
  if let Some(command) = overrides.entry_command {
    let words = shell_words::split(&command).context("invalid --entry-command quoting")?;
    if words.is_empty() {
      bail!("--entry-command must name a program");
    }
    actor["command"] = serde_yaml::to_value(words)?;
  }
  // Resolve again so newly supplied relative host paths use the profile's
  // directory, exactly as paths already written in the profile do.
  let base_dir = source.base_dir();
  let re_source = Source::text(serde_yaml::to_string(&document)?, base_dir.clone());
  let mut snapshot = profile::resolve(&re_source)?;
  snapshot.recipe_yaml = resolved.recipe_yaml;
  if !image_overridden {
    snapshot.image_file = resolved.image_file;
  }
  let loaded = profile::load(&Source::text(snapshot.yaml.clone(), base_dir))?;
  let errors: Vec<_> = needy_config::validate::profile(&loaded)
    .into_iter()
    .filter(|f| f.severity == needy_config::validate::Severity::Error)
    .map(|f| f.message)
    .collect();
  if !errors.is_empty() {
    bail!("invalid profile: {}", errors.join("; "));
  }
  Ok(snapshot)
}

/// Read only the selected files, without changing the CLI's process environment
/// or searching parent directories. File entries override the profile; `-e`
/// overrides file entries when the submitted snapshot is assembled.
fn read_environment(paths: &[PathBuf]) -> Result<BTreeMap<String, String>> {
  let default = PathBuf::from(".env");
  let optional = paths.is_empty();
  let paths = if optional {
    std::slice::from_ref(&default)
  } else {
    paths
  };
  let mut env = BTreeMap::new();
  for path in paths {
    let text = match std::fs::read_to_string(path) {
      Ok(text) => text,
      Err(error) if optional && error.kind() == std::io::ErrorKind::NotFound => continue,
      Err(error) => return Err(error).with_context(|| format!("cannot read environment file {}", path.display())),
    };
    for entry in dotenvy::from_read_iter(text.as_bytes()) {
      // NOTICE: dotenvy 0.15.7's `Error::LineParse` displays the original
      // line (`src/errors.rs`); do not chain it into diagnostics with values.
      let (key, value) = entry.map_err(|_| anyhow!("invalid environment file {}: expected dotenv KEY=VALUE entries", path.display()))?;
      if key.contains('\0') || value.contains('\0') {
        bail!("invalid environment file {}: NUL bytes are not allowed", path.display());
      }
      env.insert(key, value);
    }
  }
  // TODO(env): YAML interpolation and key-only `-e KEY` forwarding are outside
  // file loading; add them only with owner-approved input semantics.
  Ok(env)
}
