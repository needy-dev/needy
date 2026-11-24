//! `needy shell open`: starts the user's shell with startup files that run
//! the user's own startup files first and the activation script last, waits
//! for it, and returns its exit code.

use std::io::IsTerminal;
use std::path::{Path, PathBuf};

use anyhow::Result;

use super::Shell;
use super::sandboxed::SandboxedCommand;
use crate::cli::{ConnectionArgs, Context};
use crate::output;

#[derive(clap::Args)]
pub struct Args {
  #[command(flatten)]
  pub(crate) connection: ConnectionArgs,
  /// Profile whose driving program the subshell runs in a sandbox (`builtin:NAME`, a name in `profiles/`, or a file).
  // TODO(needy-shell): one profile per session. Several profiles, or a map
  // from command names to profiles in the global configuration, wait for
  // the owner (see the design doc).
  #[arg(short = 'f', long)]
  profile: PathBuf,
  /// The shell to start, by name or path (default: `$SHELL`).
  #[arg(long, value_name = "SHELL")]
  shell: Option<PathBuf>,
}

pub async fn run(args: Args, ctx: &Context) -> Result<i32> {
  let command = SandboxedCommand::resolve(&args.profile, ctx)?;
  let program = match args.shell {
    Some(program) => program,
    None => std::env::var_os("SHELL").filter(|value| !value.is_empty()).map(PathBuf::from).ok_or_else(|| {
      crate::diagnostics::Error::new("cli.invalid_arguments", "`$SHELL` is not set, so needy shell open cannot tell which shell to start")
        .check("Pass `--shell zsh` or `--shell bash`.")
    })?,
  };
  let Some(shell) = Shell::of(&program) else {
    return Err(
      crate::diagnostics::Error::new("cli.invalid_arguments", "needy shell supports zsh and bash")
        .fact("shell", program.display().to_string())
        .check("Pass `--shell zsh` or `--shell bash`.")
        .into(),
    );
  };
  if !std::io::stdin().is_terminal() {
    return Err(
      crate::diagnostics::Error::new("cli.invalid_arguments", "needy shell open starts an interactive shell, which needs a terminal")
        .check("Run it from a terminal.")
        .into(),
    );
  }
  output::message(format_args!("{} -> profile {} (exit leaves this shell)", command.name, args.profile.display()));
  start(&program, shell, &command).await
}

#[cfg(unix)]
async fn start(program: &Path, shell: Shell, sandboxed: &SandboxedCommand) -> Result<i32> {
  use std::os::unix::process::ExitStatusExt;

  use anyhow::Context as _;
  use tokio::signal::unix::{SignalKind, signal};

  use super::script;

  // The startup files delete this private directory when the shell reads
  // them, so the user never sees it; dropping it after the shell exits
  // covers a shell that never read them.
  let dir = tempfile::Builder::new().prefix("needy-shell-").tempdir().context("create the shell's startup directory")?;
  let path = dir.path().to_str().context("the temporary directory's path is not valid UTF-8")?;
  let mut command = tokio::process::Command::new(program);
  match shell {
    Shell::Zsh => {
      std::fs::write(dir.path().join(".zshenv"), script::zshenv(path, sandboxed)).context("write the shell's startup file")?;
      if let Some(user) = std::env::var_os("ZDOTDIR") {
        command.env("NEEDY_SHELL_ZDOTDIR", user);
      }
      command.env("ZDOTDIR", dir.path()).arg("-i");
    }
    Shell::Bash => {
      let rc = dir.path().join("bashrc");
      std::fs::write(&rc, script::bashrc(path, sandboxed)).context("write the shell's startup file")?;
      command.arg("--rcfile").arg(&rc).arg("-i");
    }
  }
  // NOTICE: the terminal sends Ctrl-C and Ctrl-\ to its foreground process
  // group, which can include needy while the shell starts. Handling them
  // keeps needy waiting for the shell, as `system(3)` ignores them. A
  // handler, unlike `SIG_IGN`, is reset when the shell is executed, so the
  // shell keeps its default dispositions.
  let _interrupt = signal(SignalKind::interrupt())?;
  let _quit = signal(SignalKind::quit())?;
  let status = command.status().await.with_context(|| format!("start {}", program.display()))?;
  drop(dir);
  // A shell that a signal ended exits as a shell reports it: 128 + the signal.
  Ok(status.code().unwrap_or_else(|| 128 + status.signal().unwrap_or_default()))
}

#[cfg(not(unix))]
async fn start(_program: &Path, _shell: Shell, _sandboxed: &SandboxedCommand) -> Result<i32> {
  Err(
    crate::diagnostics::Error::new("platform.unsupported", "needy shell open starts zsh or bash, which this platform does not run")
      .check("Use `needy run create -it -f PROFILE` instead.")
      .into(),
  )
}
