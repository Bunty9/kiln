{
  lib,
  rustPlatform,
  versionCheckHook,
  bash,
  jq,
  python3,
}:

rustPlatform.buildRustPackage (finalAttrs: {
  pname = "kiln";
  version = (lib.importTOML ../Cargo.toml).package.version;

  # Everything the binary embeds (dashboard, service worker, icons, guest recipe) and the tests read.
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../src
      ../assets
      ../guest
    ];
  };
  cargoLock.lockFile = ../Cargo.lock;

  # The guest script tests run the recipe's bash and python helpers; jq parses their output.
  nativeCheckInputs = [
    bash
    jq
    python3
  ];
  preCheck = ''
    export HOME=$TMPDIR
  '';
  # The guest_* and prejob_hook* tests run the Ubuntu guest's #!/bin/bash scripts; the others
  # look for a fake QEMU process or run `env` from /usr/bin. The build sandbox has none of
  # these, and check.yml runs them all. --skip matches substrings.
  checkFlags = map (t: "--skip=${t}") [
    "vm::tests::guest_"
    "vm::tests::prejob_hook"
    "mixed_tests::a_vm_whose_qemu_still_runs_is_not_reclaimed"
    "vm::tests::sockets_in_q_are_never_followed"
  ];

  doInstallCheck = true;
  nativeInstallCheckInputs = [ versionCheckHook ];

  meta = {
    description = "Self-hosted CI: one fresh rootless KVM VM per GitHub Actions, GitLab or Gitea job";
    homepage = "https://github.com/Bunty9/kiln";
    changelog = "https://github.com/Bunty9/kiln/blob/v${finalAttrs.version}/CHANGELOG.md";
    license = with lib.licenses; [
      mit
      asl20
    ];
    mainProgram = "kiln";
    platforms = lib.platforms.linux;
  };
})
