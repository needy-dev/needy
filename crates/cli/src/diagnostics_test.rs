use std::collections::BTreeMap;

use super::{Check, Diagnostic, human, safe};

// ROOT CAUSE:
//
// If an error's text had several lines, such as an image build step's
// failure with the tail of its console, the CLI printed one line with
// literal `\n` between them, because `safe` escaped every control
// character, line breaks included.
//
// Before the fix, the build VM's own error was unreadable in the middle of
// `\n` sequences.
// The fix keeps line breaks and tabs and still escapes every other control
// character, so a peer's text cannot move the cursor or change the terminal.
#[test]
fn line_breaks_stay_and_other_control_characters_are_escaped() {
  assert_eq!(safe("step failed\nError: unknown flag\tx"), "step failed\nError: unknown flag\tx");
  assert_eq!(safe("red \x1b[31mtext\r"), "red \\u{1b}[31mtext\\r");
}

#[test]
fn a_multi_line_summary_keeps_its_reason_on_the_first_line() {
  let diagnostic = Diagnostic {
    version: 1,
    reason: "operation.failed_precondition".into(),
    summary: "image build step `feature: x` exited before reporting its status\nError: unknown flag: --pidfile\nUsage:".into(),
    facts: BTreeMap::from([("step".into(), "one\ntwo".into())]),
    completion: None,
    checks: vec![Check {
      summary: "Inspect the build.".into(),
      location: "client",
      argv: Vec::new(),
    }],
  };

  let (head, rest) = human(&diagnostic);

  assert_eq!(head, "image build step `feature: x` exited before reporting its status [operation.failed_precondition]");
  assert_eq!(
    rest,
    [
      "    Error: unknown flag: --pidfile",
      "    Usage:",
      "  step: one",
      "    two",
      "  Check: Inspect the build."
    ]
  );
}
