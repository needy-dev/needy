use super::*;

#[test]
fn env_files_merge_in_order_without_modifying_the_process_environment() {
  let dir = tempfile::tempdir().unwrap();
  let common = dir.path().join("common.env");
  let project = dir.path().join("project.env");
  std::fs::write(&common, "SCOPE=common\nCOMMON=kept\n").unwrap();
  std::fs::write(&project, "SCOPE=project\n").unwrap();
  let env = read(&[common, project]).unwrap();
  assert_eq!(env.get("SCOPE").unwrap(), "project");
  assert_eq!(env.get("COMMON").unwrap(), "kept");
  assert!(read(&[]).unwrap().is_empty());
}

#[test]
fn malformed_dotenv_errors_do_not_echo_secret_values() {
  let dir = tempfile::tempdir().unwrap();
  let path = dir.path().join("bad.env");
  std::fs::write(&path, "SECRET=\"do-not-echo").unwrap();
  let error = read(&[path]).unwrap_err().to_string();
  assert!(error.contains("invalid environment file"));
  assert!(!error.contains("do-not-echo"));
}
