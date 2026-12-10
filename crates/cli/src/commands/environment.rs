//! Explicit dotenv inputs for commands, without mutating the CLI environment.

use std::collections::HashMap;
use std::path::PathBuf;

use anyhow::{Context as _, Result, anyhow, bail};

pub fn read(paths: &[PathBuf]) -> Result<HashMap<String, String>> {
  let mut env = HashMap::new();
  for path in paths {
    let text = std::fs::read_to_string(path).with_context(|| format!("cannot read environment file {}", path.display()))?;
    for entry in dotenvy::from_read_iter(text.as_bytes()) {
      // dotenvy's parse error includes the original line; never expose secrets.
      let (key, value) = entry.map_err(|_| anyhow!("invalid environment file {}: expected dotenv KEY=VALUE entries", path.display()))?;
      if key.contains('\0') || value.contains('\0') {
        bail!("invalid environment file {}: NUL bytes are not allowed", path.display());
      }
      env.insert(key, value);
    }
  }
  Ok(env)
}

#[cfg(test)]
#[path = "environment_test.rs"]
mod tests;
