//! `needy shell`: runs a profile's driving program in a sandbox when the user
//! types its name in their own shell, without the `needy` prefix.
//!
//! The shell gets a sandboxed command (provisional term, [`sandboxed`]): a
//! shell function named after the file name of the profile's
//! `actor.command[0]`. Each call of it is one `needy run create -it` of the
//! profile, and the caller's arguments follow `actor.command` as they do
//! after `--`. Every other command runs as it always does.
//!
//! - `open` ([`open`]): a subshell that runs the user's own startup files
//!   first and the activation script last; `exit` leaves it.
//! - `init`: the `needy` shell function that `activate` and `deactivate` run
//!   through, because a process cannot change the shell that started it.
//! - `activate`: the activation script, which that function runs in the
//!   current shell.
//! - `deactivate`: that function handles it; a call that reaches the program
//!   came from a shell without the function.
//!
//! The shell code itself is in [`script`].
//!
//! Design: `docs/ai/references/cli/2026-11-23-needy-shell-design.md`.
// TODO(needy-shell): a shared run (one run for a whole session, each call a
// new process in the same actor) is deferred. A driving program's exit ends
// its run, so it needs an idle actor, terminal processes started in the actor
// from the host, and per-call records in the report; the current shell also
// has no needy process that lives as long as the shell to stop the run. The
// owner reopens it (see the design doc's "Out of scope").

mod activate;
mod deactivate;
mod init;
mod open;
mod sandboxed;
mod script;

use std::path::Path;

use anyhow::Result;
use clap::Subcommand;

use crate::cli::{ConnectionArgs, Context};

#[derive(clap::Args)]
pub struct Args {
  #[command(subcommand)]
  command: Command,
}

impl Args {
  /// The connection options of the forms whose sandboxed command connects:
  /// `open`'s and `activate`'s. `init` and `deactivate` have none.
  pub(crate) fn connection(&self) -> ConnectionArgs {
    match &self.command {
      Command::Open(args) => args.connection.clone(),
      Command::Activate(args) => args.connection.clone(),
      Command::Init(_) | Command::Deactivate(_) => ConnectionArgs::default(),
    }
  }
}

#[derive(Subcommand)]
enum Command {
  /// Start a subshell in which the profile's program runs in a sandbox when you type its name.
  ///
  /// The subshell runs your own startup files first. `exit` leaves it.
  Open(open::Args),
  /// Print the `needy` shell function that `activate` and `deactivate` need.
  ///
  /// Run `eval "$(needy shell init zsh)"` in a terminal, or add that line to
  /// your shell's startup file. A process cannot change the shell that
  /// started it, so this function runs what `activate` prints.
  Init(init::Args),
  /// Run the profile's program in a sandbox when you type its name in this shell.
  ///
  /// Needs the `needy` shell function from `needy shell init`;
  /// `needy shell deactivate` undoes it.
  Activate(activate::Args),
  /// Remove the sandboxed command from this shell and restore the prompt.
  ///
  /// Needs the `needy` shell function from `needy shell init`.
  Deactivate(deactivate::Args),
}

pub async fn run(args: Args, ctx: &Context) -> Result<i32> {
  match args.command {
    Command::Open(args) => open::run(args, ctx).await,
    Command::Init(args) => init::run(args, ctx).await,
    Command::Activate(args) => activate::run(args, ctx).await,
    Command::Deactivate(args) => deactivate::run(args, ctx).await,
  }
}

/// A shell needy writes an activation script for.
// TODO(needy-shell): fish needs its own script syntax (its `-C` option runs
// after its config files). Deferred until the owner asks for it.
#[derive(Clone, Copy, Debug, PartialEq, Eq, clap::ValueEnum)]
enum Shell {
  Zsh,
  Bash,
}

impl Shell {
  /// The shell a program names by its file name: `/bin/zsh` is zsh.
  fn of(program: &Path) -> Option<Self> {
    match program.file_name()?.to_str()?.trim_start_matches('-') {
      "zsh" => Some(Self::Zsh),
      "bash" => Some(Self::Bash),
      _ => None,
    }
  }

  /// The name `needy shell init` and `--print` take.
  fn name(self) -> &'static str {
    match self {
      Self::Zsh => "zsh",
      Self::Bash => "bash",
    }
  }

  /// The startup file an interactive shell of this kind reads.
  fn startup_file(self) -> &'static str {
    match self {
      Self::Zsh => "~/.zshrc",
      Self::Bash => "~/.bashrc",
    }
  }
}

/// The error for `activate` or `deactivate` that reached this program: the
/// `needy` shell function handles both, so the shell has no such function,
/// or the call did not start with `needy shell`.
fn needs_function() -> crate::diagnostics::Error {
  crate::diagnostics::Error::new(
    "cli.invalid_arguments",
    "needy shell activate and deactivate change this shell, which needs the `needy` shell function from needy shell init",
  )
  .check(
    "Run `eval \"$(needy shell init zsh)\"` (or `bash`), or add that line to your shell's startup file. The function handles only calls that start with `needy shell activate` or `needy shell deactivate`, so put other options after them. `needy shell open -f PROFILE` starts a subshell instead.",
  )
}

#[cfg(test)]
#[path = "mod_test.rs"]
mod tests;
