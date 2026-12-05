use crate::engine::testing::Fake;

use super::*;

// ROOT CAUSE:
//
// If a profile renamed its user (`bob`), the container's `/etc/passwd`
// still had only the image's user at that uid, so `HOME` was `/home/bob`
// while `whoami` said the image's user (or failed for an unknown uid).
//
// Before the fix, the image's account files were used as they were.
// The fix binds account files rewritten for the profile's user.
#[tokio::test]
async fn the_image_files_are_rewritten_for_the_user_and_bound_read_only() {
  let fake = Fake::new()
    .require_image_on_create()
    .with_file("/etc/passwd", "root:x:0:0:root:/root:/bin/bash\nubuntu:x:1000:1000::/home/ubuntu:/bin/bash\n")
    .with_file("/etc/group", "root:x:0:\nubuntu:x:1000:\n");
  let dir = tempfile::tempdir().unwrap();
  let user = Account {
    name: "bob",
    uid: 1000,
    gid: 1000,
  };

  let binds = binds(&fake, "needy-executor:latest", "needy-x-account", dir.path(), &user).await.unwrap();

  let passwd = dir.path().join("passwd");
  let group = dir.path().join("group");
  assert_eq!(
    binds,
    [
      format!("{}:/etc/passwd:ro", passwd.display()),
      format!("{}:/etc/group:ro", group.display())
    ]
  );
  assert_eq!(std::fs::read_to_string(passwd).unwrap(), "root:x:0:0:root:/root:/bin/bash\nbob:x:1000:1000::/home/bob:/bin/bash\n");
  assert_eq!(std::fs::read_to_string(group).unwrap(), "root:x:0:\nbob:x:1000:\n");
  assert_eq!(
    fake.calls(),
    [
      "remove needy-x-account",
      "create needy-x-account",
      "pull needy-executor:latest",
      "create needy-x-account",
      "download needy-x-account /etc/passwd",
      "download needy-x-account /etc/group",
      "download needy-x-account /etc/shadow",
      "remove needy-x-account",
    ]
  );
}

// ROOT CAUSE:
//
// If a locally materialized `needy-snapshot:<digest>` image was missing from
// the Docker engine, `account::binds` fell back to `engine.pull(image)` and
// surfaced a misleading `pull access denied for needy-snapshot` error from
// Docker Hub.
//
// Before the fix, `LinuxContainer::start` always used `account::binds`.
// The fix uses `account::binds_local` for local snapshot images so a missing
// image fails immediately with NotFound without attempting a registry pull.
#[tokio::test]
async fn binds_local_does_not_pull_when_image_is_missing() {
  let fake = Fake::new().require_image_on_create();
  let dir = tempfile::tempdir().unwrap();
  let user = Account {
    name: "agent",
    uid: 1000,
    gid: 1000,
  };

  let err = binds_local(&fake, "needy-snapshot:deadbeef", "needy-x-account", dir.path(), &user).await.unwrap_err();

  assert!(err.is_not_found(), "expected NotFound, got {err:?}");
  assert_eq!(fake.calls(), ["remove needy-x-account", "create needy-x-account"]);
}

#[tokio::test]
async fn cached_image_id_reuses_account_files_without_scratch_container() {
  use crate::engine::Image;

  let img = Image {
    id: "sha256:account-cache-test-id".into(),
    os: "linux".into(),
    architecture: "amd64".into(),
    labels: Default::default(),
    diff_ids: Vec::new(),
  };
  let fake = Fake::new()
    .with_image("needy-actor:cache-test", img)
    .with_file("/etc/passwd", "root:x:0:0:root:/root:/bin/bash\n")
    .with_file("/etc/group", "root:x:0:\n");
  let user = Account {
    name: "agent",
    uid: 1000,
    gid: 1000,
  };

  let dir1 = tempfile::tempdir().unwrap();
  binds_local(&fake, "needy-actor:cache-test", "needy-1-account", dir1.path(), &user).await.unwrap();
  let calls_after_first = fake.calls().len();
  assert!(calls_after_first >= 5, "first call must read from scratch container");

  let dir2 = tempfile::tempdir().unwrap();
  let binds2 = binds_local(&fake, "needy-actor:cache-test", "needy-2-account", dir2.path(), &user).await.unwrap();
  assert_eq!(binds2.len(), 2);
  assert_eq!(
    fake.calls().len(),
    calls_after_first,
    "second call for the same image ID must hit the cache with zero scratch container calls: {:?}",
    fake.calls()
  );
}
