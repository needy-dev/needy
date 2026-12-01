//! The sandboxed command (provisional term) a profile gives: the name of its
//! shell function and the `needy` command line each call runs. `open` and
//! `activate` both resolve it.

use std::path::{Path, PathBuf};

use anyhow::{Context as _, Result};

use crate::cli::Context;

/// What an activation script defines: a shell function named after the
/// profile's driving program, and the `needy` command line it runs.
pub(super) struct SandboxedCommand {
  /// The function's name: the file name of `actor.command[0]`.
  pub(super) name: String,
  /// `needy` and its arguments up to `--`; the caller's arguments follow.
  pub(super) invocation: Vec<String>,
}

impl SandboxedCommand {
  /// The sandboxed command for a profile, with the global options of this
  /// invocation so that a call reaches the same configuration and control
  /// plane from any directory.
  pub(super) fn resolve(given: &Path, ctx: &Context) -> Result<Self> {
    let source = ctx.profile_source(given)?;
    let profile = needy_config::profile::load(&source)?;
    let name = program_name(&profile.actor.command)?;
    // NOTICE: `--diagnostic-format` and `-v` are not carried. `-v` would make
    // every later call print diagnostic logs, and a call runs only in a
    // terminal, where the human format fits. A call that needs either one
    // can run `needy run create -it -f PROFILE` directly.
    let mut invocation = vec!["needy".to_string()];
    if let Some(config) = &ctx.config {
      invocation.extend(["--config".into(), absolute(config)?]);
    }
    if let Some(context) = &ctx.selected_context {
      invocation.extend(["--context".into(), context.clone()]);
    }
    if let Some(address) = &ctx.address {
      invocation.extend(["--address".into(), address.clone()]);
    }
    if let Some(file) = &ctx.credential_file {
      invocation.extend(["--credential-file".into(), absolute(file)?]);
    }
    if ctx.quiet {
      invocation.push("--quiet".into());
    }
    invocation.extend(["run", "create", "-it", "-f"].map(String::from));
    // A built-in or named profile resolves the same way from any directory; a
    // file path is made absolute because the user may `cd` before a call.
    let argument = match given.to_str() {
      Some(text) if text.starts_with("builtin:") || crate::cli::is_profile_name(given) => text.to_string(),
      _ => absolute(given)?,
    };
    invocation.extend([argument, "--".into()]);
    Ok(Self { name, invocation })
  }
}

/// An absolute path as text for a shell script.
fn absolute(path: &Path) -> Result<String> {
  let absolute = std::path::absolute(path).with_context(|| format!("resolve {}", path.display()))?;
  absolute.into_os_string().into_string().map_err(|path| anyhow::anyhow!("{} is not valid UTF-8", PathBuf::from(path).display()))
}

// NOTICE: a function with one of these names would shadow needy itself or a
// builtin that the activation script and `_needy_shell_deactivate` call, and a
// reserved word is read before any function, so its function would never
// run. Every other name is the user's choice of profile, shells and wrappers
// included (design note, 2026-11-24): a `bash` profile makes `bash` open bash
// in a sandbox, and `command bash` runs the program on this machine.
const REFUSED: &[&str] = &[
  "needy", "builtin", "command", "printf", "unset", "unalias", "typeset", "function", "eval", "source", "exec", "exit", "return", "if",
  "then", "else", "elif", "fi", "case", "esac", "for", "select", "while", "until", "do", "done", "in", "time", "coproc",
];

/// The sandboxed command's name: the file name of the profile's driving program.
fn program_name(command: &[String]) -> Result<String> {
  let refuse = |summary: String, value: &str| {
    crate::diagnostics::Error::new("config.invalid_value", summary)
      .fact("field", "actor.command")
      .fact("value", value)
      .check("Use a profile whose `actor.command` starts with the program to run, or run it with `needy run create -it -f PROFILE`.")
  };
  let Some(program) = command.first() else {
    return Err(refuse("The profile names no driving program in `actor.command`, so needy shell has nothing to run".into(), "").into());
  };
  let name = Path::new(program).file_name().and_then(|name| name.to_str()).unwrap_or_default();
  // A name that starts with `-` reads as an option to `function` and
  // `unset`; other characters are outside what zsh and bash both accept
  // without quoting.
  let valid = name.starts_with(|c: char| c.is_ascii_alphanumeric() || c == '_')
    && name.chars().all(|c| c.is_ascii_alphanumeric() || matches!(c, '_' | '.' | '+' | '-'));
  if !valid {
    return Err(refuse(format!("The driving program `{program}` cannot name a shell function"), program).into());
  }
  if REFUSED.contains(&name) {
    return Err(
      refuse(format!("The driving program `{name}` is needy itself, or a builtin or reserved word that needy shell needs"), program).into(),
    );
  }
  Ok(name.to_string())
}

#[cfg(test)]
#[path = "sandboxed_test.rs"]
mod tests;
