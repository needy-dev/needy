//! `sh -c SCRIPT` and similar: finding the script and splitting a word-only
//! script into commands.

// TODO(rules): the profile note proposes `brush-parser` instead of this small
// lexer; it stays until the owner decides (module layout redesign, open
// question "Shell parsing in rules").

use crate::pattern::basename;

/// Shells whose `-c` scripts are parsed. When a rule routes any command,
/// they are routed too, so a script that runs it is asked about.
pub(super) const SHELLS: &[&str] = &["sh", "bash", "dash", "zsh", "ash"];

/// The script of `sh -c SCRIPT`, `bash -lc SCRIPT` and similar.
pub(super) fn script(argv: &[String]) -> Option<&str> {
  let name = basename(argv.first()?);
  if !SHELLS.contains(&name) {
    return None;
  }
  let mut command_flag = false;
  for arg in &argv[1..] {
    if arg == "--" {
      continue;
    }
    if let Some(flags) = arg.strip_prefix('-')
      && !flags.starts_with('-')
      && !flags.is_empty()
    {
      command_flag |= flags.contains('c');
      continue;
    }
    if arg.starts_with("--") {
      continue;
    }
    return command_flag.then_some(arg.as_str());
  }
  None
}

/// Splits a word-only script (plain commands joined by `&&`, `||`, `;`, `|`
/// and newlines) into argument vectors. Returns `None` for anything else:
/// expansions, substitutions, redirects, grouping, background jobs.
pub(super) fn word_only(script: &str) -> Option<Vec<Vec<String>>> {
  let mut commands: Vec<Vec<String>> = Vec::new();
  let mut current: Vec<String> = Vec::new();
  let mut word = String::new();
  let mut in_word = false;
  let mut chars = script.chars().peekable();

  fn end_word(word: &mut String, in_word: &mut bool, current: &mut Vec<String>) {
    if *in_word {
      current.push(std::mem::take(word));
      *in_word = false;
    }
  }
  fn end_command(current: &mut Vec<String>, commands: &mut Vec<Vec<String>>) -> Option<()> {
    // Leading NAME=value assignments only set the environment.
    let start = current.iter().position(|w| !is_assignment(w)).unwrap_or(current.len());
    let argv = current.split_off(start);
    current.clear();
    if argv.is_empty() {
      return None;
    }
    commands.push(argv);
    Some(())
  }

  while let Some(c) = chars.next() {
    match c {
      '\'' => {
        in_word = true;
        loop {
          match chars.next()? {
            '\'' => break,
            ch => word.push(ch),
          }
        }
      }
      '"' => {
        in_word = true;
        loop {
          match chars.next()? {
            '"' => break,
            '$' | '`' => return None,
            '\\' => word.push(chars.next()?),
            ch => word.push(ch),
          }
        }
      }
      '\\' => {
        in_word = true;
        match chars.next()? {
          '\n' => {}
          ch => word.push(ch),
        }
      }
      ' ' | '\t' => end_word(&mut word, &mut in_word, &mut current),
      ';' | '\n' => {
        end_word(&mut word, &mut in_word, &mut current);
        if !current.is_empty() {
          end_command(&mut current, &mut commands)?;
        }
      }
      '|' | '&' => {
        if c == '&' && chars.peek() != Some(&'&') {
          return None;
        }
        if chars.peek() == Some(&c) {
          chars.next();
        }
        end_word(&mut word, &mut in_word, &mut current);
        end_command(&mut current, &mut commands)?;
      }
      '$' | '`' | '(' | ')' | '<' | '>' | '{' | '}' | '#' => return None,
      ch => {
        in_word = true;
        word.push(ch);
      }
    }
  }
  end_word(&mut word, &mut in_word, &mut current);
  if !current.is_empty() {
    end_command(&mut current, &mut commands)?;
  }
  (!commands.is_empty()).then_some(commands)
}

pub(super) fn is_assignment(word: &str) -> bool {
  match word.split_once('=') {
    Some((name, _)) => {
      !name.is_empty() && !name.starts_with(|c: char| c.is_ascii_digit()) && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '_')
    }
    None => false,
  }
}

/// Guest clipboard shim tool names installed under `/run/needy/tools`.
const CLIPBOARD_TOOLS: &[&str] = &["xclip", "wl-paste"];
/// Read-only text/probe utilities commonly piped with `xclip` or `wl-paste`
/// by Linux TUIs such as Claude Code. Excludes scriptable tools (`awk`, `sed`)
/// that can execute arbitrary commands or write files.
const CLIPBOARD_FILTERS: &[&str] = &[
  "grep", "egrep", "fgrep", "head", "tail", "cat", "tr", "wc", "base64", "cut", "test", "[", "true", "false", "which",
];

/// Returns `true` when `argv` is an actor-intrinsic clipboard query: either a
/// direct invocation of `xclip` / `wl-paste` (or `/run/needy/tools/...`), or a
/// shell `-c` pipeline/fallback composed solely of `xclip`/`wl-paste` and
/// read-only filters (with simple redirections allowed and no command
/// substitutions).
///
/// Catch-all rules such as `match: '**', to: local` must keep these on the
/// actor so guest clipboard shims reach `/run/needy/clipboard.sock`.
pub(super) fn is_actor_clipboard_command(argv: &[String]) -> bool {
  let Some(first) = argv.first() else {
    return false;
  };
  if first.starts_with("/run/needy/tools/") || CLIPBOARD_TOOLS.contains(&basename(first)) {
    return true;
  }
  let Some(script) = script(argv) else {
    return false;
  };
  is_clipboard_shell_script(script)
}

fn is_clipboard_shell_script(script: &str) -> bool {
  let Some(commands) = split_clipboard_script(script) else {
    return false;
  };
  let mut saw_clipboard = false;
  for cmd in commands {
    let Some(program) = cmd.first() else {
      return false;
    };
    let name = basename(program);
    if program.starts_with("/run/needy/tools/") || CLIPBOARD_TOOLS.contains(&name) {
      saw_clipboard = true;
    } else if name == "command" {
      // Only allow read-only `command -v` / `command -V` probes; bare
      // `command <prog>` would bypass the filter allowlist.
      if !matches!(cmd.get(1).map(String::as_str), Some("-v" | "-V")) {
        return false;
      }
    } else if !CLIPBOARD_FILTERS.contains(&name) {
      return false;
    }
  }
  saw_clipboard
}

/// Splits a shell script into simple command word lists, stripping simple file
/// redirections (`2>/dev/null`, `>/tmp/out.png`, `1>&2`, `<in`) while rejecting
/// command substitutions, subshells, variables, or background jobs.
fn split_clipboard_script(script: &str) -> Option<Vec<Vec<String>>> {
  let mut commands: Vec<Vec<String>> = Vec::new();
  let mut current: Vec<String> = Vec::new();
  let mut word = String::new();
  let mut in_word = false;
  let mut skip_next_word = false;
  let mut chars = script.chars().peekable();

  fn flush_word(word: &mut String, in_word: &mut bool, skip_next_word: &mut bool, current: &mut Vec<String>) {
    if !*in_word {
      return;
    }
    let taken = std::mem::take(word);
    *in_word = false;
    if *skip_next_word {
      *skip_next_word = false;
      return;
    }
    current.push(taken);
  }

  fn finish_command(current: &mut Vec<String>, commands: &mut Vec<Vec<String>>) -> Option<()> {
    let start = current.iter().position(|w| !is_assignment(w)).unwrap_or(current.len());
    let argv = current.split_off(start);
    current.clear();
    if argv.is_empty() {
      return None;
    }
    commands.push(argv);
    Some(())
  }

  while let Some(c) = chars.next() {
    match c {
      '\'' => {
        in_word = true;
        loop {
          match chars.next()? {
            '\'' => break,
            ch => word.push(ch),
          }
        }
      }
      '"' => {
        in_word = true;
        loop {
          match chars.next()? {
            '"' => break,
            '$' | '`' => return None,
            '\\' => word.push(chars.next()?),
            ch => word.push(ch),
          }
        }
      }
      '\\' => {
        in_word = true;
        match chars.next()? {
          '\n' => {}
          ch => word.push(ch),
        }
      }
      ' ' | '\t' => flush_word(&mut word, &mut in_word, &mut skip_next_word, &mut current),
      ';' | '\n' => {
        flush_word(&mut word, &mut in_word, &mut skip_next_word, &mut current);
        if skip_next_word {
          return None;
        }
        if !current.is_empty() {
          finish_command(&mut current, &mut commands)?;
        }
      }
      '|' | '&' => {
        if c == '&' && chars.peek() != Some(&'&') {
          return None;
        }
        if chars.peek() == Some(&c) {
          chars.next();
        }
        flush_word(&mut word, &mut in_word, &mut skip_next_word, &mut current);
        if skip_next_word {
          return None;
        }
        finish_command(&mut current, &mut commands)?;
      }
      '>' | '<' => {
        // Drop optional leading fd digit (e.g. `2>` in `2>/dev/null`).
        let is_fd_prefix = in_word && !word.is_empty() && word.bytes().all(|b| b.is_ascii_digit());
        if is_fd_prefix {
          word.clear();
          in_word = false;
        } else {
          flush_word(&mut word, &mut in_word, &mut skip_next_word, &mut current);
        }
        if c == '>' && matches!(chars.peek(), Some('>' | '|' | '&')) {
          chars.next();
        }
        skip_next_word = true;
      }
      '$' | '`' | '(' | ')' | '{' | '}' | '#' => return None,
      ch => {
        in_word = true;
        word.push(ch);
      }
    }
  }
  flush_word(&mut word, &mut in_word, &mut skip_next_word, &mut current);
  if skip_next_word {
    return None;
  }
  if !current.is_empty() {
    finish_command(&mut current, &mut commands)?;
  }
  (!commands.is_empty()).then_some(commands)
}

#[cfg(test)]
#[path = "shell_test.rs"]
mod tests;
