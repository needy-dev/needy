use std::path::Path;

use super::*;

#[test]
fn a_cpuinfo_file_reports_the_first_processor() {
  let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/driver/linux_firecracker/testdata/cpuinfo-two-cores.txt");

  let info = cpuinfo(&path).unwrap();

  assert_eq!(info.vendor, "GenuineIntel");
  assert_eq!(info.model_name, "Intel(R) Xeon(R) CPU @ 2.20GHz");
  assert!(info.flags.contains("avx2"), "{:?}", info.flags);
  assert!(!info.flags.contains("avx512f"), "only the first processor's flags count: {:?}", info.flags);
}

#[test]
fn a_missing_cpuinfo_file_is_an_error() {
  let dir = tempfile::tempdir().unwrap();

  assert!(cpuinfo(&dir.path().join("cpuinfo")).is_err());
}

// ROOT CAUSE:
//
// If a profile with a linux-firecracker actor, such as any `builtin:`
// profile, ran on a Mac, the error advised a linux-container actor, which
// needs a Linux host, and named commands the CLI no longer has
// (`needy exec --runner`, `ps`, `attach`, `kill`).
//
// Before the fix, a Mac user had no working advice.
// The fix names a macos-vz actor on macOS and the `proc` commands everywhere.
#[test]
fn the_advice_without_kvm_names_an_actor_this_host_can_run_and_current_commands() {
  let macos = without_kvm(true);
  assert!(macos.contains("use a macos-vz actor (`actor: { driver: macos-vz }`"), "{macos}");
  assert!(!macos.contains("linux-container"), "{macos}");

  let linux = without_kvm(false);
  assert!(
    linux.contains("use a linux-container actor (`actor: { driver: linux-container, container: { oci_runtime: runsc } }`)"),
    "{linux}"
  );

  for advice in [macos, linux] {
    assert!(
      advice.contains("commands outside runs also work: `needy proc exec --runner`, `proc ls`, `proc attach`, `proc kill` and `fs cp`"),
      "{advice}"
    );
    assert!(!advice.contains("needy exec"), "{advice}");
  }
}
