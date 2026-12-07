use needy_chaos::{Injector, Subject};
use needy_config::{Source, profile};
use proptest::prelude::*;

proptest! {
  #[test]
  fn chaos_probability_zero_never_fires_and_one_always_fires(
    seed in any::<u64>(),
    matches in 1usize..20,
  ) {
    let yaml_zero = format!(
      "actor: {{ driver: linux-container, container: {{ oci_runtime: runc }} }}\nchaos:\n  seed: {seed}\n  faults:\n    never: {{ exec: \"git **\", probability: 0.0, exit: 1 }}\n"
    );
    let yaml_one = format!(
      "actor: {{ driver: linux-container, container: {{ oci_runtime: runc }} }}\nchaos:\n  seed: {seed}\n  faults:\n    always: {{ exec: \"git **\", probability: 1.0, exit: 1 }}\n"
    );
    let p_zero = profile::load(&Source::text(&yaml_zero, ".")).unwrap();
    let p_one = profile::load(&Source::text(&yaml_one, ".")).unwrap();
    let inj_zero = Injector::new(&p_zero.chaos);
    let inj_one = Injector::new(&p_one.chaos);
    let argv = vec!["git".to_string(), "status".to_string()];
    for _ in 0..matches {
      prop_assert!(inj_zero.check(Subject::Exec(&argv)).is_none());
      prop_assert!(inj_one.check(Subject::Exec(&argv)).is_some());
    }
  }
}
