//! Environment files belong to the creating client and affect only actor startup.

use super::*;

fn submitted_profile(home: &Home, output: &Output) -> serde_yaml::Value {
  assert!(output.status.success(), "{}", stderr(output));
  let run = stdout(output).trim().to_string();
  let path = home.path().join("state/runs").join(&run).join("profile.yaml");
  let profile = serde_yaml::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
  assert!(home.run(&["run", "stop", &run, "--now"]).status.success());
  profile
}

#[test]
fn creation_loads_the_clients_current_directory_env_and_cli_overrides_it() {
  let home = Home::new();
  let _daemon = Daemon::start(&home);
  let client = home.path().join("client");
  let profiles = home.path().join("profiles");
  std::fs::create_dir_all(&client).unwrap();
  std::fs::create_dir_all(&profiles).unwrap();
  let source = "actor: {driver: linux-firecracker, env: {KEEP: yaml, SHARED: yaml, CLI: yaml}}\n";
  let profile = home.write("profiles/profile.yaml", source);
  home.write("profiles/.env", "WRONG_DIRECTORY=profile\n");
  home.write(
    "client/.env",
    "# Client settings\nSHARED=file\nCLI=file\nQUOTED=\"two words\"\nEMPTY=\nWITH_EQUALS=a=b=c\nREPEATED=first\nREPEATED=last\n\
     FROM_CLIENT=\"${NEEDY_ENV_FILE_TEST_SOURCE}\"\nLITERAL='${NEEDY_ENV_FILE_TEST_SOURCE}'\nMULTILINE='line one\nline two'\n",
  );

  let output = home
    .needy()
    .current_dir(&client)
    .env("NEEDY_ENV_FILE_TEST_SOURCE", "client-value")
    .args([
      "run",
      "create",
      "-f",
      profile.to_str().unwrap(),
      "-e",
      "CLI=command-line",
    ])
    .output()
    .unwrap();

  let submitted = submitted_profile(&home, &output);
  let env = &submitted["actor"]["env"];
  assert_eq!(env["KEEP"], "yaml");
  assert_eq!(env["SHARED"], "file");
  assert_eq!(env["CLI"], "command-line");
  assert_eq!(env["QUOTED"], "two words");
  assert_eq!(env["EMPTY"], "");
  assert_eq!(env["WITH_EQUALS"], "a=b=c");
  assert_eq!(env["REPEATED"], "last");
  assert_eq!(env["FROM_CLIENT"], "client-value");
  assert_eq!(env["LITERAL"], "${NEEDY_ENV_FILE_TEST_SOURCE}");
  assert_eq!(env["MULTILINE"], "line one\nline two");
  assert!(env["NEEDY_ENV_FILE_TEST_SOURCE"].is_null());
  assert!(env["WRONG_DIRECTORY"].is_null());
  assert_eq!(std::fs::read_to_string(profile).unwrap(), source);
}

#[test]
fn explicit_env_files_replace_dotenv_and_later_files_win() {
  let home = Home::new();
  let _daemon = Daemon::start(&home);
  let profile = home.write("profile.yaml", "actor: {driver: linux-firecracker, env: {KEEP: yaml}}\n");
  home.write(".env", "INVALID DEFAULT FILE\n");
  home.write("first.env", "FIRST=one\nSHARED=first\nCLI=file\n");
  home.write("second.env", "SECOND=two\nSHARED=second\n");

  let output = home
    .needy()
    .current_dir(home.path())
    .args([
      "run",
      "create",
      "-f",
      profile.to_str().unwrap(),
      "--env-file",
      "first.env",
      "--env-file",
      "second.env",
      "-e",
      "CLI=command-line",
    ])
    .output()
    .unwrap();

  let submitted = submitted_profile(&home, &output);
  let env = &submitted["actor"]["env"];
  assert_eq!(env["KEEP"], "yaml");
  assert_eq!(env["FIRST"], "one");
  assert_eq!(env["SECOND"], "two");
  assert_eq!(env["SHARED"], "second");
  assert_eq!(env["CLI"], "command-line");
}

#[test]
fn missing_default_env_does_not_search_parent_directories() {
  let home = Home::new();
  let _daemon = Daemon::start(&home);
  let client = home.path().join("client");
  std::fs::create_dir_all(&client).unwrap();
  let profile = home.write("profile.yaml", "actor: {driver: linux-firecracker, env: {KEEP: yaml}}\n");
  home.write(".env", "INVALID PARENT FILE\n");

  let output = home.needy().current_dir(&client).args(["run", "create", "-f", profile.to_str().unwrap()]).output().unwrap();

  let submitted = submitted_profile(&home, &output);
  assert_eq!(submitted["actor"]["env"]["KEEP"], "yaml");
}

#[test]
fn missing_explicit_env_file_fails_before_connecting() {
  let home = Home::new();
  let profile = home.write("profile.yaml", "actor: {driver: linux-firecracker}\n");
  let output = home
    .needy()
    .current_dir(home.path())
    .args([
      "run",
      "create",
      "-f",
      profile.to_str().unwrap(),
      "--env-file",
      "missing.env",
    ])
    .output()
    .unwrap();

  assert!(!output.status.success());
  let error = stderr(&output);
  assert!(error.contains("cannot read environment file"), "{error}");
  assert!(error.contains("missing.env"), "{error}");
  assert!(!error.contains("Cannot reach"), "{error}");
}

#[test]
fn malformed_default_env_fails_before_connecting_without_printing_values() {
  let home = Home::new();
  let profile = home.write("profile.yaml", "actor: {driver: linux-firecracker}\n");
  home.write(".env", "KEY='example-secret' trailing\n");
  let output = home.needy().current_dir(home.path()).args(["run", "create", "-f", profile.to_str().unwrap()]).output().unwrap();

  assert!(!output.status.success());
  let error = stderr(&output);
  assert!(error.contains("invalid environment file"), "{error}");
  assert!(!error.contains("example-secret"), "{error}");
  assert!(!error.contains("Cannot reach"), "{error}");
}

#[test]
fn env_files_do_not_change_the_clients_connection_selection() {
  let home = Home::new();
  let _daemon = Daemon::start(&home);
  let profile = home.write("profile.yaml", "actor: {driver: linux-firecracker}\n");
  home.write(".env", "NEEDY_EXECUTION_CONTEXT=actor-only\nNEEDY_ENDPOINT=actor-only\n");
  let output = home.needy().current_dir(home.path()).args(["run", "create", "-f", profile.to_str().unwrap()]).output().unwrap();

  let submitted = submitted_profile(&home, &output);
  assert_eq!(submitted["actor"]["env"]["NEEDY_EXECUTION_CONTEXT"], "actor-only");
  assert_eq!(submitted["actor"]["env"]["NEEDY_ENDPOINT"], "actor-only");
}

#[test]
fn unreadable_default_env_is_an_error_instead_of_an_absent_file() {
  let home = Home::new();
  let profile = home.write("profile.yaml", "actor: {driver: linux-firecracker}\n");
  std::fs::create_dir(home.path().join(".env")).unwrap();
  let output = home.needy().current_dir(home.path()).args(["run", "create", "-f", profile.to_str().unwrap()]).output().unwrap();

  assert!(!output.status.success());
  assert!(stderr(&output).contains("cannot read environment file"), "{}", stderr(&output));
}

#[test]
fn nul_in_environment_file_fails_before_connecting_without_printing_values() {
  let home = Home::new();
  let profile = home.write("profile.yaml", "actor: {driver: linux-firecracker}\n");
  home.write(".env", "KEY=example-secret\0invalid\n");
  let output = home.needy().current_dir(home.path()).args(["run", "create", "-f", profile.to_str().unwrap()]).output().unwrap();

  assert!(!output.status.success());
  let error = stderr(&output);
  assert!(error.contains("NUL bytes are not allowed"), "{error}");
  assert!(!error.contains("example-secret"), "{error}");
}
