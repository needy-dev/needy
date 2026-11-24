use std::path::Path;

use super::Shell;

#[test]
fn the_shell_is_known_by_its_file_name() {
  assert_eq!(Shell::of(Path::new("/bin/zsh")), Some(Shell::Zsh));
  assert_eq!(Shell::of(Path::new("/opt/homebrew/bin/bash")), Some(Shell::Bash));
  assert_eq!(Shell::of(Path::new("-zsh")), Some(Shell::Zsh));
  assert_eq!(Shell::of(Path::new("/usr/bin/fish")), None);
}
