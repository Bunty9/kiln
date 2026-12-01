self:
{ pkgs, ... }:
{
  name = "kiln";

  nodes.machine = {
    imports = [ self.nixosModules.kiln ];
    services.kiln = {
      enable = true;
      settings.max_vms = 0;
    };
    users.users.alice.isNormalUser = true;
    environment.systemPackages = [ pkgs.curl ];
    virtualisation.memorySize = 2048;
    virtualisation.diskSize = 4096;
  };

  # No settings: the dashboard owns config.json, the module only sets `listen` in it.
  nodes.dash = {
    imports = [ self.nixosModules.kiln ];
    services.kiln = {
      enable = true;
      listen = "127.0.0.1:9000";
    };
    environment.systemPackages = [ pkgs.curl ];
    virtualisation.memorySize = 2048;
    virtualisation.diskSize = 4096;
  };

  testScript = ''
    import json

    def as_user(user, cmd, m=machine):
        return m.succeed(f"runuser -u {user} -- env XDG_RUNTIME_DIR=/run/user/$(id -u {user}) KILN_DATA=/var/lib/kiln {cmd}")

    machine.wait_for_unit("user@{}.service".format(machine.succeed("id -u kiln").strip()))
    machine.wait_until_succeeds("runuser -u kiln -- env XDG_RUNTIME_DIR=/run/user/$(id -u kiln) systemctl --user is-active kiln")
    machine.wait_until_succeeds("test -S /var/lib/kiln/serve.sock")

    with subtest("data directory and rendered config are private to kiln"):
        assert machine.succeed("stat -c '%U %a' /var/lib/kiln").strip() == "kiln 700"
        assert machine.succeed("stat -c '%U %a' /var/lib/kiln/config.json").strip() == "kiln 600"
        conf = json.loads(machine.succeed("cat /var/lib/kiln/config.json"))
        assert conf == {"max_vms": 0, "listen": "0.0.0.0:7878"}, conf

    with subtest("the command line reaches the service"):
        print(as_user("kiln", "kiln status"))
        machine.succeed("journalctl _SYSTEMD_USER_UNIT=kiln.service | grep -q 'Landlock'")

    with subtest("self-update is off from the Nix store"):
        out = as_user("kiln", "sh -c 'curl -s -H x-kiln-key:$(cat /var/lib/kiln/dashboard.key) --unix-socket /var/lib/kiln/serve.sock http://kiln/api/update'")
        assert '"managed":true' in out, out

    with subtest("the service finds QEMU with its seccomp sandbox, Landlock and per-VM scopes"):
        out = as_user("kiln", "sh -c 'curl -s -H x-kiln-key:$(cat /var/lib/kiln/dashboard.key) --unix-socket /var/lib/kiln/serve.sock http://kiln/api/doctor'")
        checks = {c["name"]: c for c in json.loads(out)["checks"]}
        qemu = "qemu-system-" + machine.succeed("uname -m").strip()
        for name in [qemu, "qemu-img", "xorriso", "curl", "qemu sandbox", "landlock", "vm cgroups", "kiln.service"]:
            assert checks[name]["ok"], checks[name]
        assert "rootlesskit not found" not in checks["filtered egress"]["detail"], checks["filtered egress"]

    with subtest("confined QEMU runs from the Nix store and cannot read kiln's data"):
        confine = "kiln __confine --rw /var/lib/kiln/vms --"
        print(as_user("kiln", f"{confine} ${pkgs.qemu_kvm}/bin/qemu-system-${pkgs.stdenv.hostPlatform.qemuArch} -version"))
        machine.succeed("runuser -u kiln -- ${pkgs.coreutils}/bin/cat /var/lib/kiln/dashboard.key")
        machine.fail(f"runuser -u kiln -- {confine} ${pkgs.coreutils}/bin/cat /var/lib/kiln/dashboard.key")

    with subtest("other users do not start kiln"):
        machine.succeed("loginctl enable-linger alice")
        machine.wait_for_unit("user@{}.service".format(machine.succeed("id -u alice").strip()))
        machine.fail("runuser -u alice -- env XDG_RUNTIME_DIR=/run/user/$(id -u alice) systemctl --user is-active kiln")

    with subtest("stop ends the service"):
        as_user("kiln", "systemctl --user stop kiln")
        machine.fail("pgrep -u kiln -f 'kiln serve'")

    with subtest("without settings, only listen is the module's"):
        dash.wait_until_succeeds("test -S /var/lib/kiln/serve.sock")
        assert json.loads(dash.succeed("cat /var/lib/kiln/config.json")) == {"listen": "127.0.0.1:9000"}
        dash.succeed("""echo '{"max_vms": 3, "listen": "0.0.0.0:7878"}' > /var/lib/kiln/config.json""")
        as_user("kiln", "systemctl --user restart kiln", dash)
        dash.wait_until_succeeds("curl -s -o /dev/null http://127.0.0.1:9000/")
        assert json.loads(dash.succeed("cat /var/lib/kiln/config.json")) == {"max_vms": 3, "listen": "127.0.0.1:9000"}
  '';
}
