# The module on Ubuntu, applied by system-manager, with the VMs: nested,
# as nix/tests/vm.nix is. Only what differs from a NixOS host is checked
# here: the users and units system-manager makes, the polkit rule and the
# nft table, which the host's own polkit and nft load, virtiofsd's
# AppArmor profile, which Ubuntu's restriction on user namespaces needs,
# the kvm group, the tools from the flake's systemd, and a deploy, which
# restarts max and leaves a VM that runs. vm-check boots a VM and runs
# what it runs on NixOS. `config` is the configuration alone, which the
# flake's checks evaluate; `test` boots it.
{
  pkgs,
  system,
  makeSystemConfig,
  ubuntu,
  module,
}:
let
  # A model for the background agents: vm-check's agent asks it once.
  model = pkgs.writeText "model.py" ''
    import http.server

    class Model(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers.get("content-length", 0)))
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            piece = '{"choices":[{"index":0,"delta":{"content":"piece"}}]}'
            self.wfile.write(b"data: " + piece.encode() + b"\n\ndata: [DONE]\n\n")

    http.server.ThreadingHTTPServer(("127.0.0.1", 9100), Model).serve_forever()
  '';
  # A unit Max might keep in a VM, which keeps the VM on: it asks max for
  # its tools every second and notes the answer's status.
  probe = pkgs.writeText "probe.sh" ''
    while true; do
      code=$(curl -s -m 60 -o /dev/null -w '%{http_code}' http://127.0.0.1:7777/tools || true)
      echo "$(cat /proc/sys/kernel/random/boot_id) $code" >> /work/probe.log
      sleep 1
    done
  '';
  probeUnit = pkgs.writeText "probe.service" ''
    [Service]
    ExecStart=/bin/sh /work/probe.sh
    Restart=always

    [Install]
    WantedBy=multi-user.target
  '';

  configWith =
    level:
    makeSystemConfig {
      modules = [
        module
        {
          nixpkgs.hostPlatform = system;
          services.maxx = {
            enable = true;
            vm = {
              enable = true;
              slots = 2;
            };
            settings = {
              log = { inherit level; };
              vm = {
                cpus = 2;
                memory_mib = 1024;
                disk_gib = 2;
              };
              # Never called but by the agents in a VM.
              llm = {
                default.model = "local/small";
                intent.model = "local/small";
                job.model = "model/model";
                providers.local = {
                  base_url = "http://127.0.0.1:9/v1";
                  protocol = "chat";
                  models.small.context_window = 32768;
                };
                providers.model = {
                  base_url = "http://127.0.0.1:9100/v1";
                  protocol = "chat";
                  models.model.context_window = 32768;
                };
              };
            };
          };
          systemd.services.model = {
            wantedBy = [ "system-manager.target" ];
            serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 ${model}";
          };
        }
      ];
    };
  config = configWith "info";
  # A deploy: a configuration that differs in max's own file.
  deployed = configWith "debug";
in
{
  inherit config;

  test = (ubuntu."24_04" {
    memorySize = 4096;
    cpus = 4;
    diskSize = "+8G";
    sharedDirs = { };
    extraPathsToRegister = [
      config
      deployed
      probe
      probeUnit
    ];
    testScript = ''
      vm.wait_for_unit("multi-user.target")
      # The host's to turn on, as on NixOS; the taps' unit says so when it
      # isn't.
      vm.succeed("echo net.ipv4.ip_forward=1 > /etc/sysctl.d/60-forward.conf && sysctl --system")

      def activate(profile):
          vm.succeed(f"{profile}/bin/activate 2>&1 | tee /tmp/activate.log")
          vm.succeed("! grep -F ERROR /tmp/activate.log")

      activate("${config}")
      vm.wait_for_unit("maxx.service")
      vm.wait_until_succeeds("journalctl -u maxx.service | grep -q 'migrations applied'", timeout=120)
      vm.wait_until_succeeds("ip -br address show maxx-vm1 | grep -q 10.235.0.5/30")
      vm.succeed("nft list table inet maxx-vm")
      # virtiofsd's profile, which Ubuntu's restriction on user namespaces
      # needs.
      vm.succeed("grep -q '^maxx-virtiofsd (unconfined)' /sys/kernel/security/apparmor/profiles")
      # The users are system-manager's, and kvm is still the host's.
      vm.succeed("id maxx && id maxx-postgres")
      assert "maxx" not in vm.succeed("getent group kvm"), "maxx is in kvm"
      kvm = vm.succeed("getent group kvm | cut -d: -f3").strip()
      assert vm.succeed("stat -c %g /dev/kvm").strip() == kvm, "/dev/kvm isn't kvm's"

      status, _ = vm.execute("systemctl start maxx-vm-check.service")
      if status != 0:
          print(vm.execute(
              "journalctl -b --no-pager -o cat -u maxx-vm-check.service -u 'maxx-vm@*' -u polkit.service | tail -n 80;"
              " for f in /var/lib/maxx/vm/check/0/*.log; do echo == $f; tail -n 30 $f; done;"
              " sysctl kernel.apparmor_restrict_unprivileged_userns;"
              " journalctl -k --no-pager | grep -i -E 'apparmor|landlock' | tail -n 20; true"
          )[1])
          raise Exception("vm-check failed")
      shown = vm.succeed("journalctl -u maxx-vm-check.service -o cat")
      assert "exit status 0" in shown and "Linux max" in shown, shown
      assert '"history":"not_found"' in shown, shown
      assert '"tree":"检查\\n' in shown and '"kept":"还在"' in shown, shown
      assert "后台命令结束的通知：[max-job-" in shown, shown
      assert "vm-check 的 agent 说完了" in shown, shown
      assert "boot-note.service：active" in shown, shown
      vm.fail("systemctl is-active maxx-vm@check-0.service")

      # Conversation 7 keeps its VM on, by a unit in its /work.
      work = "/var/lib/maxx/vm/7/work"
      vm.succeed(
          f"install -d -o maxx -g maxx -m 700 /var/lib/maxx/vm/7 {work} {work}/.max {work}/.max/systemd",
          f"install -o maxx -g maxx -m 644 ${probeUnit} {work}/.max/systemd/probe.service",
          f"install -o maxx -g maxx -m 755 ${probe} {work}/probe.sh",
          "systemctl restart maxx.service",
      )
      vm.wait_until_succeeds("systemctl is-active maxx-vm@7.service", timeout=120)
      vm.wait_until_succeeds(f"grep -q ' 200$' {work}/probe.log", timeout=180)
      # Root gets into it, by the flake's systemd-ssh-proxy. The test's
      # shell reads no /etc/profile, which puts system-manager's packages
      # on a login's PATH.
      ssh = "/run/system-manager/sw/bin/maxx-ssh 7"
      assert vm.succeed(f"{ssh} 'hostname; id -un' < /dev/null").split() == ["maxvm7", "root"]
      # The guest reaches neither the host nor a private network: the
      # host's end of its tap, and QEMU's gateway.
      for address in ["10.235.0.1", "10.0.2.2"]:
          vm.fail(f"{ssh} 'curl -s -m 5 http://{address}/' < /dev/null")

      # A deploy restarts max, and leaves the socket, the VM and the boot
      # in it as they were; vm-check doesn't run.
      vm_pid = vm.succeed("systemctl show -P MainPID maxx-vm@7.service").strip()
      max_pid = vm.succeed("systemctl show -P MainPID maxx.service").strip()
      boot = vm.succeed(f"tail -n 1 {work}/probe.log | cut -d' ' -f1").strip()
      checks = vm.succeed("journalctl -u maxx-vm-check.service -o cat | grep -c 'exit status 0'").strip()
      asked = int(vm.succeed(f"wc -l < {work}/probe.log"))
      activate("${deployed}")
      vm.wait_until_succeeds(
          "journalctl -u maxx.service -o cat | grep -q 'attached to a VM that runs'", timeout=120
      )
      vm.wait_until_succeeds(f"test $(wc -l < {work}/probe.log) -gt {asked + 3}", timeout=120)
      assert vm.succeed("systemctl show -P MainPID maxx.service").strip() != max_pid
      assert vm.succeed("systemctl show -P MainPID maxx-vm@7.service").strip() == vm_pid
      assert vm.succeed(f"tail -n 1 {work}/probe.log | cut -d' ' -f1").strip() == boot
      since = vm.succeed(f"tail -n +{asked + 1} {work}/probe.log").splitlines()
      assert all(line.split()[1] == "200" for line in since), since
      assert vm.succeed("journalctl -u maxx-vm-check.service -o cat | grep -c 'exit status 0'").strip() == checks
    '';
  }).sandboxed;
}
