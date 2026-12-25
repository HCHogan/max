# The sandboxes' VMs on one machine, nested: the module makes the taps,
# the firewall's rules and the service's sandbox, and vm-check boots the
# flake's guest the way max does, for a sandbox of a database of its own,
# and runs a script in it: it asks max what the sandbox is, opens a page
# in the browser and saves a screenshot to /work, runs a background
# command and keeps a unit in /work/.max/systemd. The guest's agent is up,
# and an agent of Max's own at /work/.max/agent that fails gives way to
# the image's fallback. A VM outlives max: its port for the host is a link
# to max's socket, which is systemd's, so what the guest asks of max while
# max restarts waits there, and max knows whose VM a call is from by the
# process that made its connection. A model's answer streams to the guest
# through max. Along a link, one VM's ssh enters another's. A sandbox
# that isn't enabled has no VM. Then a VM can't reach a stand-in for the
# machine's tailnet, which the machine reaches, nor the machine's own
# address on it.
{
  pkgs,
  module,
  newer,
}:
let
  # A unit Max might keep in a VM: it asks max for its models, at the port
  # every program reaches max by, and notes the answer's status with the
  # boot it runs in and the image the guest is on (`newer` has
  # /etc/max-image).
  probe = pkgs.writeText "probe.sh" ''
    while true; do
      code=$(curl -s -m 60 -o /dev/null -w '%{http_code}' http://127.0.0.1:7777/info || true)
      echo "$(cat /proc/sys/kernel/random/boot_id) $code $(cat /etc/max-image 2> /dev/null || echo first)" >> /work/probe.log
      sleep 1
    done
  '';
  # A model for the background agents that takes its time: eight pieces,
  # a second apart.
  slow = pkgs.writeText "slow.py" ''
    import http.server, time

    class Model(http.server.BaseHTTPRequestHandler):
        def do_POST(self):
            self.rfile.read(int(self.headers.get("content-length", 0)))
            self.send_response(200)
            self.send_header("content-type", "text/event-stream")
            self.end_headers()
            for n in range(8):
                piece = '{"choices":[{"index":0,"delta":{"content":"piece %d"}}]}' % n
                self.wfile.write(b"data: " + piece.encode() + b"\n\n")
                self.wfile.flush()
                time.sleep(1)
            self.wfile.write(b"data: [DONE]\n\n")

    http.server.ThreadingHTTPServer(("127.0.0.1", 9100), Model).serve_forever()
  '';
  # A program in a VM that asks it for an answer, and keeps what comes.
  asks = pkgs.writeText "asks.sh" ''
    curl -sN -m 60 -H 'content-type: application/json' \
      -d '{"model": "slow/slow", "stream": true, "messages": []}' \
      http://127.0.0.1:7777/llm/chat/completions > /work/answer.txt 2>&1
  '';
  # A call, as the guest's agent runs one.
  call = pkgs.writeText "call.sh" ''
    exec maxx jobs run '{"limit": 10, "shown": 100, "command": "echo ran $MAX_URL"}' < /dev/null
  '';
  # A page in the browser, by a program, as Max opens one.
  page = pkgs.writeText "page.js" ''
    const max = require("/run/max/browser.js");
    (async () => {
      const page = await (await max.browser()).newPage();
      await page.setContent('<title>检查</title><input aria-label="词"><button>搜索</button>');
      console.log(JSON.stringify({ tree: await max.snapshot(page) }));
      await page.screenshot({ path: "/work/.max/browser-check.png" });
      process.exit(0);
    })().catch(error => {
      console.error(error);
      process.exit(1);
    });
  '';
  # What vm-check runs in its VM, as root in /work.
  check = pkgs.writeText "check.sh" ''
    set -u
    uname -a
    curl -s http://127.0.0.1:7777/info | jq -c '{sandbox, sources}'
    for _ in $(seq 50); do
      systemctl -q is-active max-agent.service && break
      sleep 0.2
    done
    systemctl is-active max-agent.service
    node ${page}
    job=$(maxx jobs start '{"limit": 60, "command": "echo built"}' | jq -r .unit)
    for _ in $(seq 100); do
      grep -q built /work/.max/out/$job.txt 2> /dev/null && break
      sleep 0.1
    done
    echo "后台命令：$(cat /work/.max/out/$job.txt)"
    mkdir -p /work/.max/systemd
    printf '[Service]\nType=oneshot\nRemainAfterExit=yes\nExecStart=/bin/sh -c "date >> /work/.max/boots"\n[Install]\nWantedBy=multi-user.target\n' \
      > /work/.max/systemd/boot-note.service
    echo "开机时：$(systemctl is-active boot-note.service)"
    maxx units apply | jq -r '.units[] | "\(.name)：\(.state)"'
    echo "记下了 $(wc -l < /work/.max/boots) 次开机"
  '';
  probeUnit = pkgs.writeText "probe.service" ''
    [Service]
    ExecStart=/bin/sh /work/probe.sh
    # What a program does as it is stopped, which a power cut leaves out.
    ExecStop=/bin/sh -c "sleep 1; echo closed >> /work/closed"
    Restart=always

    [Install]
    WantedBy=multi-user.target
  '';
in
pkgs.testers.runNixOSTest {
  name = "max-vm";
  nodes.machine = {
    imports = [ module ];
    virtualisation.memorySize = 3072;
    virtualisation.cores = 2;
    services.maxx = {
      enable = true;
      vm = {
        enable = true;
        slots = 2;
      };
      # What the VMs' agent runs on: a file of the image.
      # Never called: nothing here has a chat.
      vm.agent = {
        model = "local/small";
      };
      settings = {
        vm = {
          cpus = 2;
          memory_mib = 1024;
          disk_gib = 2;
        };
        # The background agents' model is called, by a program in a VM:
        # the slow one above.
        llm = {
          job.model = "slow/slow";
          providers.local = {
            base_url = "http://127.0.0.1:9/v1";
            protocol = "chat";
            models.small.context_window = 32768;
          };
          providers.slow = {
            base_url = "http://127.0.0.1:9100/v1";
            protocol = "chat";
            models.slow.context_window = 32768;
          };
        };
      };
    };
    systemd.services.slow-model = {
      wantedBy = [ "multi-user.target" ];
      serviceConfig.ExecStart = "${pkgs.python3}/bin/python3 ${slow}";
    };
    # A deploy that brings a new image for the VMs.
    specialisation.newer.configuration.services.maxx.vm.guest = newer;
    boot.kernel.sysctl."net.ipv4.ip_forward" = 1;
    # As on tank: networkd and resolved.
    networking.useNetworkd = true;
    services.resolved.enable = true;
  };
  testScript = ''
    sqlite = "runuser -u maxx -- ${pkgs.lib.getBin pkgs.sqlite}/bin/sqlite3 -bail -cmd '.timeout 5000' /var/lib/maxx/max.db "
    machine.wait_for_unit("maxx.service")
    machine.wait_until_succeeds("ip -br address show maxx-vm1 | grep -q 10.235.0.5/30")
    vm_check = (
        "systemd-run --wait --collect --pipe -p User=maxx -p Group=maxx -p SupplementaryGroups=kvm "
        + "$(systemctl show -P ExecStart maxx-vm-check.service | grep -o '/nix/store/[^ ;]*/bin/max vm-check --config [^ ;]*') "
    )
    shown = machine.succeed(vm_check + "--command 'bash ${check}' 2>&1")
    print(shown)
    assert "Linux max" in shown, shown
    # max answers the check's VM as its sandbox's, which has no chat.
    assert '{"sandbox":1,"sources":[]}' in shown, shown
    assert "\nactive\n" in shown, shown
    # The page's accessibility tree, with refs.
    assert '"tree":"检查\\n' in shown and 'button \\"搜索\\" [ref=e' in shown, shown
    assert "后台命令：built" in shown, shown
    # A unit in /work/.max/systemd, started by maxx units apply, with the
    # system's commands on its PATH.
    assert "开机时：inactive" in shown and "boot-note.service：active" in shown, shown
    assert "记下了 1 次开机" in shown, shown
    # The next boot starts it before the check runs maxx units apply; the
    # check's database is made again, its sandbox the same.
    again = machine.succeed(vm_check + "--command 'bash ${check}' 2>&1")
    assert "开机时：active" in again and "记下了 2 次开机" in again, again
    # vm-check's VM was a unit of its own, and vm-check stopped it.
    machine.fail("systemctl is-active maxx-vm@check-1.service")
    machine.succeed("head -c 8 /var/lib/maxx/vm/check/1/work/.max/browser-check.png | grep -q PNG")
    machine.copy_from_machine("/var/lib/maxx/vm/check/1/work/.max/browser-check.png")

    # A VM outlives max. Sandboxes 7 and 8 are enabled, so max keeps their
    # VMs on; 7 has a unit in its /work that asks max for its models every
    # second, and notes the answer with the boot it runs in.
    work = "/var/lib/maxx/vm/7/work"
    machine.succeed(
        f"install -d -o maxx -g maxx -m 700 /var/lib/maxx/vm/7 {work} {work}/.max {work}/.max/systemd",
        f"install -o maxx -g maxx -m 644 ${probeUnit} {work}/.max/systemd/probe.service",
        f"install -o maxx -g maxx -m 755 ${probe} {work}/probe.sh",
        f"install -o maxx -g maxx -m 755 ${asks} {work}/asks.sh",
        f"install -o maxx -g maxx -m 755 ${call} {work}/call.sh",
        sqlite + "\"insert into sandboxes (id, created_at) values (7, 0), (8, 0); "
        + "insert into links (from_id, to_id, made_at) values (7, 8, 0)\"",
        "systemctl restart maxx.service",
    )
    machine.wait_until_succeeds("systemctl is-active maxx-vm@7.service maxx-vm@8.service", timeout=120)
    machine.wait_until_succeeds(f"grep -q ' 200 first$' {work}/probe.log", timeout=180)
    last = f"tail -n 1 {work}/probe.log"

    def back(condition, timeout):
        # When the unit doesn't come up, what the guest's boot made of it:
        # this failed twice on 2026-11-14 and not again, with nothing to
        # go by.
        try:
            machine.wait_until_succeeds(condition, timeout=timeout)
        except Exception:
            print(machine.execute(f"tail -n 3 {work}/probe.log")[1])
            said = "systemctl status max-units.service probe.service --no-pager -l; journalctl -b -u max-units.service --no-pager; ls -la /work/.max/systemd /run/max/units"
            print(machine.execute(f"timeout 60 maxx-ssh 7 '{said}' < /dev/null 2>&1")[1])
            raise

    pid = machine.succeed("systemctl show -P MainPID maxx-vm@7.service").strip()
    boot = machine.succeed(f"{last} | cut -d' ' -f1").strip()
    # The VM is a machine of the host's, by its unit, and root gets into
    # it as max does.
    assert machine.succeed("machinectl list --no-legend").split()[:3] == ["maxx-7", "vm", "maxx"]
    machined = machine.succeed("machinectl show maxx-7 -p Unit -p Leader").split()
    assert sorted(machined) == [f"Leader={pid}", "Unit=maxx-vm@7.service"], machined
    assert machine.succeed("maxx-ssh 7 'hostname; id -un; pwd' < /dev/null").split() == ["maxvm7", "root", "/work"]
    # Along the link from 7 to 8, 7's ssh is root in 8's VM; 8's isn't let
    # into 7's.
    machine.succeed("maxx-ssh 7 'echo from 7 | ssh c8.max \"cat > /work/entered\"' < /dev/null")
    assert machine.succeed("cat /var/lib/maxx/vm/8/work/entered").strip() == "from 7"
    refused = machine.fail("maxx-ssh 8 'ssh c7.max true' < /dev/null 2>&1")
    assert "no link from c#8 to c#7" in refused, refused
    # What the VM booted is rooted for as long as it runs.
    machine.succeed("readlink /nix/var/nix/gcroots/per-user/maxx/7 | grep -q max-guest.json")
    # Where the guest reaches the host is a link to max's socket, and max
    # took every call there for a VM's: the unit's 200s are sandbox 7's,
    # which systemd says the process at the other end is of. There is no
    # other port for the host.
    assert machine.succeed("readlink /var/lib/maxx/vm/7/notify.vsock_7777").strip() == "../max.sock"
    machine.fail("test -e /var/lib/maxx/vm/7/notify.vsock_7776")
    machine.fail("journalctl -u maxx.service -o cat | grep 'the call comes from no VM'")
    # The guest's agent is up, on the model the image says, as the module
    # was told; what the agent runs a call with is its unit's environment
    # and nothing of a login's.
    machine.succeed("maxx-ssh 7 'systemctl is-active max-agent.service' < /dev/null")
    assert machine.succeed("maxx-ssh 7 'jq -r .model /etc/max/agent.json' < /dev/null").strip() == "local/small"
    ran = machine.succeed("maxx-ssh 7 'env -i $(systemctl show -P Environment max-agent.service) /bin/sh /work/call.sh' < /dev/null")
    assert '"status":"0"' in ran and '"head":"ran http://127.0.0.1:7777\\n"' in ran, ran
    # An agent of Max's own at /work/.max/agent runs in place of the
    # image's; one that keeps failing gives way to the image's fallback,
    # which starting max-agent again stops.
    machine.succeed(
        "maxx-ssh 7 'printf \"#!/bin/sh\\nexit 1\\n\" > /work/.max/agent && chmod +x /work/.max/agent"
        + " && systemctl restart max-agent.service' < /dev/null"
    )
    machine.wait_until_succeeds("maxx-ssh 7 'systemctl is-active max-agent-fallback.service' < /dev/null", timeout=60)
    machine.succeed("maxx-ssh 7 'systemctl is-failed max-agent.service' < /dev/null")
    machine.succeed(
        "maxx-ssh 7 'rm /work/.max/agent && systemctl reset-failed max-agent.service"
        + " && systemctl start max-agent.service' < /dev/null"
    )
    machine.succeed("maxx-ssh 7 'systemctl is-active max-agent.service' < /dev/null")
    machine.fail("maxx-ssh 7 'systemctl is-active max-agent-fallback.service' < /dev/null")
    # max restarts, as at a deploy. The socket the guests reach it at is
    # systemd's, which goes on listening: what the unit asks meanwhile
    # waits there, and the max that comes attaches to the VM and answers.
    # Nothing in the guest hears of it: every answer is a 200, in the same
    # boot of the same VM.
    machine.succeed("systemctl is-active maxx.socket")
    # It is systemd's socket max listens at, and no other of max's own in
    # its place.
    machine.succeed("journalctl -u maxx.service -o cat | grep -q 'listening at the socket systemd gave max'")
    assert machine.succeed("ss -xl | grep -c /var/lib/maxx/vm/max.sock").strip() == "1"
    before = machine.succeed("systemctl show -P MainPID maxx.service").strip()
    asked = int(machine.succeed(f"wc -l < {work}/probe.log"))
    machine.succeed("systemctl restart maxx.service")
    machine.wait_until_succeeds(
        "journalctl -u maxx.service -o cat | grep -q 'attached to a VM that runs'", timeout=120
    )
    machine.wait_until_succeeds(f"test $(wc -l < {work}/probe.log) -gt {asked + 3}", timeout=120)
    assert machine.succeed("systemctl show -P MainPID maxx.service").strip() != before
    since = machine.succeed(f"tail -n +{asked + 1} {work}/probe.log").splitlines()
    assert all(line.split()[1] == "200" for line in since), since
    assert machine.succeed("systemctl show -P MainPID maxx-vm@7.service").strip() == pid
    assert machine.succeed(f"{last} | cut -d' ' -f1").strip() == boot
    # Stopped alone, max is started by the next thing the unit asks, which
    # waits at the socket for it: nothing but 200s again.
    before = machine.succeed("systemctl show -P MainPID maxx.service").strip()
    asked = int(machine.succeed(f"wc -l < {work}/probe.log"))
    machine.succeed("systemctl stop maxx.service")
    machine.wait_until_succeeds(f"test $(wc -l < {work}/probe.log) -gt {asked + 3}", timeout=120)
    assert machine.succeed("systemctl show -P MainPID maxx.service").strip() not in ("0", before)
    since = machine.succeed(f"tail -n +{asked + 1} {work}/probe.log").splitlines()
    assert all(line.split()[1] == "200" for line in since), since
    # max says what the models are, and a program in the VM asks the
    # agents' model through it for an answer that takes eight seconds to
    # come: it comes as it is said, and whole.
    assert machine.succeed("maxx-ssh 7 'curl -s -m 10 http://127.0.0.1:7777/info | jq -r .job.model' < /dev/null").strip() == "slow/slow"
    machine.succeed("maxx-ssh 7 'systemd-run --collect --unit=asks /bin/sh /work/asks.sh' < /dev/null")
    machine.wait_until_succeeds(f"grep -q 'piece 0' {work}/answer.txt", timeout=30)
    machine.wait_until_succeeds(f"grep -q 'DONE' {work}/answer.txt", timeout=60)
    answer = machine.succeed(f"cat {work}/answer.txt")
    assert answer.count("piece ") == 8, answer
    # Stopped with its socket, max isn't there to wait for: nothing
    # listens where the guest's port leads, its connection only closes,
    # and the VM runs on. (With the socket left, the next thing the unit
    # asked would start max again.)
    machine.succeed("systemctl stop maxx.socket maxx.service")
    machine.wait_until_succeeds(f"{last} | grep -q ' 000 first$'", timeout=60)
    machine.succeed("systemctl is-active maxx-vm@7.service")
    # The max that comes back, its socket with it, attaches to the VM
    # again.
    machine.succeed("systemctl start maxx.service")
    machine.succeed("systemctl is-active maxx.socket")
    machine.wait_until_succeeds(f"{last} | grep -q ' 200 first$'", timeout=120)
    assert machine.succeed("systemctl show -P MainPID maxx-vm@7.service").strip() == pid
    assert machine.succeed(f"{last} | cut -d' ' -f1").strip() == boot
    # A deploy brings a new image. max restarts with it and the VM's unit
    # is left; the max that comes back doesn't attach to a VM that booted
    # another image than it boots: it stops it, with what ran in it, and
    # the VM, being kept, boots the new image at once.
    rooted = "readlink /nix/var/nix/gcroots/per-user/maxx/7"
    first = machine.succeed(rooted).strip()
    print(machine.succeed("/run/current-system/specialisation/newer/bin/switch-to-configuration test 2>&1"))
    machine.wait_until_succeeds(
        "journalctl -u maxx.service -o cat | grep -q \"can't be attached to\"", timeout=600
    )
    back(f"test \"$({last} | cut -d' ' -f1)\" != {boot} && {last} | grep -q ' 200 newer$'", 300)
    assert machine.succeed("systemctl show -P MainPID maxx-vm@7.service").strip() != pid
    pid = machine.succeed("systemctl show -P MainPID maxx-vm@7.service").strip()
    boot = machine.succeed(f"{last} | cut -d' ' -f1").strip()
    # The guest it stopped shut down, its units with it, and wasn't cut off.
    assert machine.succeed(f"cat {work}/closed") == "closed\n"
    machine.fail("journalctl -u 'maxx-vm@*' -o cat | grep -E 'cut off|virtiofsd ended'")
    # What it boots now is what is rooted.
    second = machine.succeed(rooted).strip()
    assert second != first and "max-guest.json" in second, (first, second)
    # The guest reboots itself; its kernel's panic is the same reset to
    # the host. cloud-hypervisor would boot it again in place, with no
    # virtiofsd left to serve it, so the launcher ends the VM at once. max
    # finds the unit ended at its next sweep, without a wait on its
    # socket, and boots the VM again, being kept.
    machine.execute("timeout 30 maxx-ssh 7 'systemctl reboot' < /dev/null")
    machine.wait_until_succeeds(
        "journalctl -u maxx-vm@7.service -o cat | grep -q 'virtiofsd ended'", timeout=60
    )
    machine.wait_until_fails("systemctl is-active maxx-vm@7.service", timeout=10)
    machine.wait_until_succeeds(
        "journalctl -u maxx.service -o cat | grep -q 'a VM that ran has ended by itself'", timeout=120
    )
    back(f"test \"$({last} | cut -d' ' -f1)\" != {boot} && {last} | grep -q ' 200 newer$'", 300)
    pid = machine.succeed("systemctl show -P MainPID maxx-vm@7.service").strip()
    # The machine is the boot that runs now.
    assert machine.succeed("machinectl show maxx-7 -p Leader --value").strip() == pid
    # A sandbox that isn't enabled has no VM: max, starting, stops the one
    # that runs, and its root goes.
    machine.succeed(
        "systemctl stop maxx.socket maxx.service",
        sqlite + "'update sandboxes set enabled = 0 where id = 7'",
        "systemctl start maxx.service",
    )
    machine.wait_for_unit("maxx.service")
    machine.wait_until_fails("systemctl is-active maxx-vm@7.service", timeout=60)
    machine.wait_until_fails("ls /nix/var/nix/gcroots/per-user/maxx/ | grep -q '^7'", timeout=60)
    # Nor is it a machine any more, or to be got into.
    machine.wait_until_fails("machinectl show maxx-7", timeout=30)
    machine.fail("maxx-ssh 7 true < /dev/null")

    # The machine's tailnet, as tank's: another machine on it, behind a
    # veth, and the machine's own address, on a dummy.
    machine.succeed(
        "ip netns add fleet",
        "ip link add fleet0 type veth peer name eth0 netns fleet",
        "ip address add 100.64.0.1/24 dev fleet0",
        "ip link set fleet0 up",
        "ip -n fleet address add 100.64.0.2/24 dev eth0",
        "ip -n fleet link set eth0 up",
        "ip link add tailnet0 type dummy",
        "ip address add 100.64.0.9/32 dev tailnet0",
        "ip link set tailnet0 up",
        "ping -c 1 -W 5 100.64.0.2",
    )
    refused = machine.succeed(
        vm_check + "--command 'ping -c 1 -W 5 100.64.0.2; ping -c 1 -W 5 100.64.0.9; true' 2>&1"
    )
    assert refused.count(" 0 received") == 2, refused
  '';
}
