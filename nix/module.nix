# Host module parameterized by service `name` and target `host` ("nixos" or
# "system-manager"). All generated options (`services.<name>`), users, the
# database's path, slices, targets, and services derive from `name`.
#
# "nixos" configures native firewall and polkit options; "system-manager" adds
# standalone nftables, sysctl, polkit, and AppArmor units for Debian/Ubuntu
# hosts. See docs/design/operations.md.
{
  name,
  packages,
  guests,
  host,
}:
assert builtins.elem host [
  "nixos"
  "system-manager"
];
{
  config,
  lib,
  pkgs,
  ...
}:
let
  cfg = config.services.${name};
  vm = cfg.vm.enable;
  nixos = host == "nixos";
  # The systemd whose tools max and the scripts below use: system-manager's
  # own default is a minimal one, without busctl or systemd-ssh-proxy.
  systemd = if nixos then config.systemd.package else pkgs.systemd;
  # The oldest systemd a host of the VMs can have: the first whose service
  # manager answers at a Varlink socket (io.systemd.Unit.List), which max
  # asks which unit a caller is in and whether a VM's unit runs.
  systemdAtLeast = "258";
  toml = pkgs.formats.toml { };
  json = pkgs.formats.json { };
  max = lib.getExe' cfg.package "max";

  # max's database, one SQLite file in its state directory. See
  # docs/design/operations.md.
  dbFile = "/var/lib/${name}/max.db";
  # sqlite3 on it, read-only, as max's user: a connection of root's would
  # leave the -wal and -shm files root's, which max couldn't open.
  dbShell = pkgs.writeShellApplication {
    name = "${name}-sqlite";
    runtimeInputs = [ pkgs.util-linux ];
    text = ''
      exec runuser -u ${name} -- ${lib.getBin pkgs.sqlite}/bin/sqlite3 -readonly \
        -cmd '.timeout 5000' ${dbFile} "$@"
    '';
  };

  # One tap per VM that can run at a time, each its own /30 cut from the
  # /24: the host's end is .1, the guest's .2. See "VM processes".
  slots = map (i: {
    tap = "${name}-vm${toString i}";
    address = "${cfg.vm.subnet}.${toString (4 * i + 2)}/30";
    gateway = "${cfg.vm.subnet}.${toString (4 * i + 1)}";
  }) (lib.range 0 (cfg.vm.slots - 1));
  taps = "${name}-vm*";

  forwards =
    key:
    lib.elem (config.boot.kernel.sysctl.${key} or null) [
      1
      true
      "1"
    ];

  # What max needs from the host: TCP out (QQ, model providers), its state
  # directory, where the database is. The rest is taken away. A VM's unit gets
  # back what its processes need (`forVm`); max itself, which only asks
  # systemd for the VMs, doesn't. See "VM processes".
  sandbox = forVm: {
    User = name;
    Group = name;
    Slice = "${name}.slice";
    NoNewPrivileges = true;
    CapabilityBoundingSet = [ "" ];
    AmbientCapabilities = [ "" ];
    ProtectSystem = "strict";
    ProtectHome = true;
    PrivateTmp = true;
    PrivateDevices = true;
    PrivateMounts = true;
    # The service's uid stays itself, for the files and secrets it owns;
    # other users map to nobody.
    PrivateUsers = true;
    ProtectProc = "invisible";
    ProtectClock = true;
    # These three lay read-only mounts over /proc, and then the kernel
    # won't let virtiofsd mount a proc of its own in its namespaces.
    ProtectHostname = !forVm;
    ProtectKernelTunables = !forVm;
    ProtectKernelLogs = !forVm;
    ProtectKernelModules = true;
    ProtectControlGroups = true;
    # virtiofsd's sandbox.
    RestrictNamespaces =
      if forVm then
        [
          "user"
          "mnt"
          "pid"
          "net"
        ]
      else
        true;
    RestrictRealtime = true;
    # Also keeps the guests from making setuid files in /work.
    RestrictSUIDSGID = true;
    LockPersonality = true;
    MemoryDenyWriteExecute = true;
    RemoveIPC = true;
    SystemCallArchitectures = "native";
    # @system-service has the calls of virtiofsd's and cloud-hypervisor's
    # own seccomp filters and Landlock rules.
    SystemCallFilter = [ "@system-service" ] ++ lib.optional forVm "@mount";
    SystemCallErrorNumber = "EPERM";
    # Netlink for getaddrinfo's address sorting; without it a
    # dual-stack host can be tried in the wrong order first.
    RestrictAddressFamilies = [
      "AF_UNIX"
      "AF_INET"
      "AF_INET6"
      "AF_NETLINK"
    ];
    UMask = "0077";
  }
  // lib.optionalAttrs forVm {
    # The store's virtiofsd holds a descriptor for each file the guest has
    # looked up, until the guest forgets it; a guest can walk the host's
    # whole store, 6.4 million files on tank in 2026-10. Each costs the
    # host about 1.4 KB of kernel memory while held.
    LimitNOFILE = 8388608;
    # /dev/kvm's group, the host's own: on a host whose users are
    # system-manager's, the module declares no group it didn't make.
    SupplementaryGroups = [ "kvm" ];
    # cloud-hypervisor's, in the private /dev.
    BindPaths = [
      "/dev/kvm"
      "/dev/net/tun"
    ];
    DeviceAllow = [
      "/dev/kvm rw"
      "/dev/net/tun rw"
    ];
    # The VMs' directories: max's state, which the unit doesn't own.
    ReadWritePaths = [ vmDir ];
  };

  # max.service's, and vm-check's, which must run as max does.
  serviceConfig =
    sandbox false
    // {
      StateDirectory = name;
      StateDirectoryMode = "0700";
      RuntimeDirectory = name;
      WorkingDirectory = "/var/lib/${name}";
    }
    // lib.optionalAttrs vm {
      # Where max roots the images its VMs run; see `roots` below.
      ReadWritePaths = [ roots ];
    };

  # Each sandbox's VM keeps its files in a directory here.
  vmDir = "/var/lib/${name}/vm";
  # A VM's unit, by instance: the VM's directory under `vmDir`.
  vmUnit = "${name}-vm@";
  # A link here to a store path is a root of the garbage collector's: max
  # links the image each running VM booted, which a deploy may have
  # replaced since.
  roots = "/nix/var/nix/gcroots/per-user/${name}";

  # A VM's processes: two virtiofsd and cloud-hypervisor, as max started
  # them itself until 2026-11-12, with the command lines checked on tank.
  # What differs from boot to boot comes from the unit's EnvironmentFile,
  # which max writes before it starts the unit. cloud-hypervisor is the
  # unit's main process: when it ends, the guest having powered off or
  # been stopped, systemd ends the rest.
  vmStart = pkgs.writeShellApplication {
    name = "${name}-vm";
    runtimeInputs = [ pkgs.coreutils ];
    text = ''
      dir=$1
      cd "$dir"
      rm -f store.sock work.sock notify.vsock
      # The guest's root is max on the host; its other users are squashed
      # to max.
      uid=$(stat -c %u "$dir")
      gid=$(stat -c %g "$dir")
      # A virtiofsd, which takes the VM with it when it ends. It serves
      # the one connection cloud-hypervisor makes and ends with that, and
      # nothing starts another. A guest that resets, by a reboot or a
      # panic (its command line has `reboot=t panic=-1`), is booted again
      # by cloud-hypervisor in the same process, over new connections
      # that nothing would answer: it waits a minute for them, a unit that
      # runs with no guest in it, and takes no SIGTERM meanwhile. Killed
      # instead, it leaves a unit that has ended, which max boots again
      # when the VM is next needed. $$ is this script, and so
      # cloud-hypervisor once the script has become it.
      share() {
        local log=$1
        shift
        ${lib.getExe pkgs.virtiofsd} "$@" > "$log" 2>&1 || true
        # A guest that powered off takes cloud-hypervisor with it, a moment
        # after the shares.
        for _ in $(seq 20); do
          kill -0 $$ 2> /dev/null || return 0
          sleep 0.1
        done
        if kill -0 $$ 2> /dev/null; then
          echo "virtiofsd ended ($log) under a VM that ran: the guest reset, or virtiofsd failed, and the VM ends with it" >&2
          kill -KILL $$
        fi
      }
      share virtiofsd-store.log --socket-path="$dir/store.sock" \
        --shared-dir=/nix/store --readonly --cache=always &
      share virtiofsd-work.log --socket-path="$dir/work.sock" \
        --shared-dir="$dir/work" \
        --translate-uid="map:0:$uid:1" --translate-gid="map:0:$gid:1" \
        --translate-uid="squash-guest:1:$uid:4294967294" \
        --translate-gid="squash-guest:1:$gid:4294967294" &
      for socket in store.sock work.sock; do
        for _ in $(seq 250); do
          [ -e "$socket" ] && break
          sleep 0.02
        done
        [ -e "$socket" ] || { echo "virtiofsd didn't make $socket" >&2; exit 1; }
      done
      # nested=on: the guest sees the CPU's virtualisation, so its kernel
      # loads kvm and /dev/kvm is there for what runs VMs of its own.
      # cloud-hypervisor has it off unless asked, since 54.
      exec ${lib.getExe pkgs.cloud-hypervisor} \
        --cpus "boot=$CPUS,nested=on" \
        --memory "size=''${MEMORY_MIB}M,shared=on" \
        --kernel "$KERNEL" --initramfs "$INITRD" --cmdline "$CMDLINE" \
        --seccomp true --landlock --landlock-rules \
        path=/sys/devices/virtual/net,access=r "path=$dir,access=rw" \
        --console off --serial "file=$dir/serial.log" \
        --vsock "cid=3,socket=$dir/notify.vsock" \
        --balloon deflate_on_oom=on,free_page_reporting=on,size=0M \
        --disk "path=$dir/nix.img,image_type=raw" \
        --fs "socket=$dir/store.sock,tag=store" "socket=$dir/work.sock,tag=work" \
        --net "mac=02:00:00:00:00:01,num_queues=$((2 * CPUS)),tap=$TAP" \
        > cloud-hypervisor.log 2>&1
    '';
  };

  # The unit's stop: the guest's systemd is asked to power off, at its
  # Varlink socket as max asks it, so that the agent ends its turn, and
  # databases and Max's programs are closed, rather than all of it cut off.
  # cloud-hypervisor ends with its guest. One that doesn't take it within 5
  # seconds, or isn't done in 30, systemd ends by SIGTERM, which is a power
  # cut to the guest.
  vmStop = pkgs.writeShellApplication {
    name = "${name}-vm-stop";
    runtimeInputs = [
      pkgs.coreutils
      pkgs.gnugrep
      pkgs.socat
    ];
    text = ''
      # It has ended by itself.
      [ -n "''${MAINPID:-}" ] || exit 0
      cd "$1"
      rm -f poweroff.log
      call='{"method":"io.systemd.Unit.StartTransient","parameters":{"context":{"ID":"max-poweroff-'$$'.service","Service":{"Type":"oneshot","ExecStart":[{"path":"/run/current-system/sw/bin/systemctl","arguments":["systemctl","poweroff"]}]}}}}'
      # The connection is kept open: an end of input would close it before
      # the answer.
      { printf 'CONNECT 7778\n%s\0' "$call"; sleep 30; } \
        | socat - UNIX-CONNECT:notify.vsock > poweroff.log 2>&1 &
      for n in $(seq 150); do
        kill -0 "$MAINPID" 2> /dev/null || exit 0
        if [ "$n" = 25 ] && ! grep -aq '"parameters"' poweroff.log; then
          echo "the guest didn't take the power-off, and is cut off: $(tr -d '\0' < poweroff.log)" >&2
          exit 0
        fi
        sleep 0.2
      done
      echo "the guest hasn't powered off in 30 seconds, and is cut off" >&2
    '';
  };

  # A running VM is a machine of the host's: `machinectl list` shows it as
  # ${name}-7, tied to its unit, and `machinectl status` and `terminate`
  # take it. Run as root after the unit's main process is there, which
  # execs cloud-hypervisor: the machine's leader. A name left by a boot
  # that just ended is dropped first. machined forgets the machine when
  # its leader ends. `machinectl login` and `shell` take no VM: machined
  # opens those in containers only, and `ssh machine/…` wants a vsock
  # the host's kernel reaches, which cloud-hypervisor's isn't. The way
  # in is ${name}-ssh, below.
  vmRegister = pkgs.writeShellScript "${name}-vm-register" ''
    machine=${name}-$1
    machined() {
      ${systemd}/bin/busctl --timeout=5 --quiet call \
        org.freedesktop.machine1 /org/freedesktop/machine1 \
        org.freedesktop.machine1.Manager "$@"
    }
    machined UnregisterMachine s "$machine" 2> /dev/null
    # No id, no root directory.
    machined RegisterMachine sayssus "$machine" 0 ${name} vm "$MAINPID" ""
  '';

  # A shell in a sandbox's VM, or a command there, as root in the
  # guest: for debugging, by whoever reads max's files on the host, which
  # is root. It goes to the guest's sshd on the VM's vsock socket, which
  # asks for nothing.
  vmSsh = pkgs.writeShellApplication {
    name = "${name}-ssh";
    runtimeInputs = [ pkgs.openssh ];
    text = ''
      if [ $# -eq 0 ]; then
        echo "usage: ${name}-ssh CONVERSATION [COMMAND...]" >&2
        exit 2
      fi
      dir=${vmDir}/$1
      shift
      if ! [ -S "$dir/notify.vsock" ]; then
        echo "${name}-ssh: no VM's socket at $dir/notify.vsock: it isn't running, or this isn't root" >&2
        exit 1
      fi
      # Every option is here: none from the host's ssh_config, which
      # another distribution's ssh may have options for that this one
      # wasn't built with.
      exec ssh -F /dev/null -o User=root \
        -o ProxyCommand="${systemd}/lib/systemd/systemd-ssh-proxy vsock-mux$dir/notify.vsock %p" \
        -o ProxyUseFdpass=yes -o CheckHostIP=no -o StrictHostKeyChecking=no \
        -o UserKnownHostsFile=/dev/null -o LogLevel=ERROR \
        ${name}-vm "$@"
    '';
  };

  # max's user starts and stops the VMs' units, and no other.
  polkitRule = ''
    polkit.addRule(function(action, subject) {
      if (action.id == "org.freedesktop.systemd1.manage-units" &&
          subject.user == "${name}" &&
          action.lookup("unit").indexOf("${vmUnit}") == 0) {
        return polkit.Result.YES;
      }
    });
  '';

  # A guest reaches the internet and nothing else: not the host, not
  # another guest, not a private network, and only from its own address.
  # NixOS's nftables loads the table, and on another host ${name}-nft.
  vmTable = ''
    set non_public_v4 {
      type ipv4_addr
      flags interval
      elements = {
        0.0.0.0/8, 10.0.0.0/8, 100.64.0.0/10, 127.0.0.0/8,
        169.254.0.0/16, 172.16.0.0/12, 192.0.0.0/24,
        192.0.2.0/24, 192.168.0.0/16, 198.18.0.0/15,
        198.51.100.0/24, 203.0.113.0/24, 224.0.0.0/4, 240.0.0.0/4
      }
    }
    set guests {
      type ifname . ipv4_addr
      elements = {
        ${lib.concatMapStringsSep ",\n      " (
          slot: "\"${slot.tap}\" . ${lib.head (lib.splitString "/" slot.address)}"
        ) slots}
      }
    }
    chain input {
      type filter hook input priority -10; policy accept;
      iifname "${taps}" ct state { established, related } accept
      iifname "${taps}" counter reject with icmpx type admin-prohibited
    }
    chain forward {
      type filter hook forward priority -10; policy accept;
      iifname "${taps}" meta nfproto ipv6 counter reject with icmpx type admin-prohibited
      iifname "${taps}" iifname . ip saddr != @guests counter drop
      iifname "${taps}" ip daddr @non_public_v4 counter reject with icmpx type admin-prohibited
      oifname "${taps}" ct state != { established, related } counter drop
    }
    chain postrouting {
      type nat hook postrouting priority srcnat; policy accept;
      ip saddr ${cfg.vm.subnet}.0/24 oifname != "${taps}" masquerade
    }
  '';

  # The host's part that isn't systemd's units and users.
  hostModule = if nixos then nixosHost else systemManagerHost;

  nixosHost.config = lib.mkIf (cfg.enable && vm) {
    networking.nftables.enable = lib.mkDefault true;
    # Forwarding is the host's to turn on: a sysctl takes one value, and
    # modules that need it, nat's among them, each set it at a priority
    # of their own, so a second setter here would clash with one of them.
    assertions = [
      {
        assertion = config.networking.nftables.enable;
        message = "${name}'s VMs need nftables.";
      }
      {
        assertion = lib.versionAtLeast systemd.version systemdAtLeast;
        message = "${name}'s VMs need systemd ${systemdAtLeast} or later: max asks its Varlink service about units.";
      }
      {
        assertion = forwards "net.ipv4.ip_forward" || forwards "net.ipv4.conf.all.forwarding";
        message = "${name}'s VMs need IPv4 forwarding: set boot.kernel.sysctl.\"net.ipv4.ip_forward\" = 1.";
      }
    ];
    networking.firewall.extraForwardRules = ''
      iifname "${taps}" accept
      oifname "${taps}" ct state { established, related } accept
    '';
    networking.nftables.tables."${name}-vm" = {
      family = "inet";
      content = vmTable;
    };
    security.polkit.enable = true;
    security.polkit.extraConfig = polkitRule;
  };

  # Another distribution's polkit reads the rule from /etc, and a unit of
  # the module's loads the table. The rest of the host's firewall is the
  # host's own, and must let the taps' traffic through.
  systemManagerHost.config = lib.mkIf (cfg.enable && vm) {
    # The host's systemd is the distribution's: asked before anything is
    # changed, so that a host too old keeps what it runs.
    system-manager.preActivationAssertions."${name}-systemd" = {
      enable = true;
      script = ''
        read -r _ version _ < <(systemctl --version)
        if [ "''${version%%[!0-9]*}" -lt ${systemdAtLeast} ]; then
          echo "${name}'s VMs need systemd ${systemdAtLeast} or later, and this host has $version:"
          echo "max asks systemd's Varlink service about units."
          exit 1
        fi
      '';
    };
    environment.etc."polkit-1/rules.d/60-${name}.rules".text = polkitRule;
    # In one transaction, replacing the table that is there: an empty one
    # first, so that the deletion finds one. Nothing takes the table away
    # when the unit stops: a VM that runs outlives the units that set its
    # host up, as the taps do.
    systemd.services."${name}-nft" = {
      description = "The firewall's rules for max's VMs (${name})";
      wantedBy = [ "${name}.target" ];
      before = [ "${name}-taps.service" ];
      partOf = [ "${name}.target" ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "${lib.getExe pkgs.nftables} -f ${pkgs.writeText "${name}-vm.nft" ''
          table inet ${name}-vm
          delete table inet ${name}-vm
          table inet ${name}-vm {
          ${vmTable}
          }
        ''}";
      };
    };
    # Where AppArmor restricts unprivileged user namespaces, as Ubuntu's
    # does since 23.10, a process that makes one is confined to a profile
    # that refuses the mounts virtiofsd's sandbox makes in it. A profile
    # for the flake's virtiofsd, by its path in the store, lets it, as
    # Ubuntu's own profiles let browsers. The host's parser loads it, with
    # the host's abi and tunables; a new virtiofsd's path changes the
    # unit, which loads it again at the deploy.
    systemd.services."${name}-apparmor" = {
      description = "virtiofsd's AppArmor profile, for its sandbox (${name})";
      wantedBy = [ "${name}.target" ];
      after = [ "apparmor.service" ];
      before = [ "${name}.service" ];
      partOf = [ "${name}.target" ];
      unitConfig.ConditionSecurity = "apparmor";
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
        ExecStart = "/usr/sbin/apparmor_parser --replace ${pkgs.writeText "${name}-virtiofsd" ''
          abi <abi/4.0>,
          include <tunables/global>
          profile ${name}-virtiofsd ${lib.getExe pkgs.virtiofsd} flags=(unconfined) {
            userns,
          }
        ''}";
      };
    };
  };

  # A configuration max won't take fails the system build rather than the
  # service's start. check-config reads none of the secrets it names.
  configFile =
    pkgs.runCommand "${name}.toml"
      {
        unchecked = toml.generate "${name}-unchecked.toml" cfg.settings;
      }
      ''
        ${max} check-config --config "$unchecked"
        cp "$unchecked" "$out"
      '';
in
{
  imports = [ hostModule ];

  options.services.${name} = {
    enable = lib.mkEnableOption "Max, the group chat agent, as ${name}";

    package = lib.mkOption {
      type = lib.types.package;
      default = packages.${pkgs.stdenv.hostPlatform.system}.max;
      defaultText = lib.literalMD "this flake's `max` for the host's system";
      description = "The package with the `max` binary.";
    };

    settings = lib.mkOption {
      inherit (toml) type;
      default = { };
      description = ''
        Configuration written to a TOML file. Secrets are passed as file paths
        (e.g., `platforms.qq.app_secret_file`). See docs/design/operations.md.
      '';
    };

    vm = {
      enable = lib.mkEnableOption ''
        the groups' VMs, where the tools run. The module makes the taps and
        the firewall's rules, and fills in `settings.vm`; the VMs' sizes
        can be set there'';

      guest = lib.mkOption {
        type = lib.types.package;
        default = guests.${pkgs.stdenv.hostPlatform.system} [ { max.agent = cfg.vm.agent; } ];
        defaultText = lib.literalMD "this flake's `guest`, with `vm.agent`";
        description = "What a VM boots: the flake's `guest`.";
      };

      agent = lib.mkOption {
        type = json.type;
        default = { };
        example = {
          model = "provider/model";
          effort = "medium";
        };
        description = ''
          What the agent in a VM runs on where a sandbox set nothing
          (`max.agent` in nix/agent.nix): `model` and `effort` for turns,
          each model as `provider/model` of `settings.llm.providers`. It
          is part of the guest's image, which max knows nothing of:
          changing it changes the image, so a deploy of it restarts the
          VMs.
        '';
      };

      slots = lib.mkOption {
        type = lib.types.ints.between 1 64;
        default = 32;
        description = "How many VMs can run at a time; one tap each.";
      };

      subnet = lib.mkOption {
        type = lib.types.strMatching "[0-9]+\\.[0-9]+\\.[0-9]+";
        default = "10.235.0";
        description = "The /24 the taps' addresses come from, without its last octet.";
      };

      dns = lib.mkOption {
        type = lib.types.listOf lib.types.str;
        default = [
          "223.5.5.5"
          "119.29.29.29"
        ];
        description = "The resolvers a guest uses. The guest can't reach the host's.";
      };
    };
  };

  config = lib.mkIf cfg.enable {
    services.${name} = {
      settings = {
        database.path = lib.mkDefault dbFile;
        media.dir = lib.mkDefault "/var/lib/${name}/media";
        vm = lib.mkIf vm {
          guest = "${cfg.vm.guest}";
          mkfs = "${lib.getBin pkgs.e2fsprogs}/bin/mkfs.ext4";
          dir = vmDir;
          systemctl = "${systemd}/bin/systemctl";
          unit = vmUnit;
          inherit roots;
          inherit (cfg.vm) dns;
          inherit slots;
        };
      };
    };

    users.users.${name} = {
      isSystemUser = true;
      group = name;
    };
    users.groups.${name} = { };

    # Every process Max runs, the VMs included once there are any, so its
    # resources are counted apart from everything else on the host.
    systemd.slices.${name}.description = "Max (${name})";

    systemd.targets.${name} = {
      description = "Max (${name})";
      wantedBy = [ "multi-user.target" ];
    };

    systemd.services.${name} = {
      description = "Max, the group chat agent (${name})";
      wantedBy = [ "${name}.target" ];
      partOf = [ "${name}.target" ];
      after = [
        "network-online.target"
      ]
      ++ lib.optional vm "${name}-taps.service"
      ++ lib.optional vm "${name}.socket";
      wants = [ "network-online.target" ] ++ lib.optional vm "${name}-taps.service";
      requires = lib.optional vm "${name}.socket";
      # A deploy restarts max in one step, with its socket, below, left
      # as it is. Stopped first and started after, as a changed unit is
      # otherwise, a unit that has a socket has the socket stopped with
      # it, and is left for the socket to start: what the VMs asked
      # meanwhile would be refused, and max wouldn't run until one asked.
      stopIfChanged = false;
      serviceConfig =
        serviceConfig
        // {
          ExecStart = "${max} run --config ${configFile}";
          Restart = "on-failure";
          RestartSec = 5;
          # SIGTERM goes to max alone, which stops what it started in order;
          # whatever is left after it exits is killed with the cgroup. The
          # VMs aren't in it: they are units of their own, and stay.
          KillMode = "mixed";
          # max's own graces come to 20 seconds at the worst: 10 for what
          # it runs (`GRACE` in crates/max/src/lib.rs), 10 for blocking
          # work after (`SHUTDOWN` in max-cli's main).
          TimeoutStopSec = 30;
          # Several times what max takes when all is well. What the
          # guests can have it hold at once is far more: a request to
          # /llm or /api is up to 64 MiB, on each of a VM's connections.
          # Past this max is killed and starts again, and the VMs, units
          # of their own, stay.
          MemoryMax = "4G";
        }
        // lib.optionalAttrs vm {
          # A VM holds up to 256 connections at the socket (`AT_ONCE` in
          # crates/max/src/http.rs), and
          # one may have another behind it: a model's, an API's, another
          # VM's sshd. The VMs of 64 slots, the most there can be, holding
          # them all come to half of this, with the rest for the database
          # and the chats; systemd's own limit, 1024, is two VMs'.
          LimitNOFILE = 65536;
        };
    };

    # Where the VMs' guests reach max's HTTP, each VM's port for the host
    # being a link to it: systemd listens there, whether
    # max runs or not, and max is given the sockets when it starts. What a
    # guest asks while max restarts, as at every deploy, waits at it, and
    # the max that comes answers; nothing in a guest asks twice. It is the
    # target's as max is: `systemctl stop ${name}.target` stops both. With
    # max's unit alone stopped the socket still listens, and the next
    # thing a guest asks starts max again; to keep max down, stop
    # ${name}.socket too.
    systemd.sockets.${name} = lib.mkIf vm {
      description = "Where the VMs' guests reach max (${name})";
      wantedBy = [ "${name}.target" ];
      partOf = [ "${name}.target" ];
      listenStreams = [ "${vmDir}/max.sock" ];
      socketConfig = {
        SocketUser = name;
        SocketGroup = name;
        SocketMode = "0600";
        # On a host max has never run on, its state directory isn't there
        # yet: max's unit takes it over when it starts.
        DirectoryMode = "0700";
      };
    };

    # Per-sandbox microVM unit managed by max via systemd. VMs outlive max
    # restarts and are not restarted when this unit file changes; changes apply
    # on the next VM boot. See docs/design/vm-and-jobs.md.
    systemd.services.${vmUnit} = lib.mkIf vm {
      description = "A group's VM (${name}, %I)";
      partOf = [ "${name}.target" ];
      restartIfChanged = false;
      serviceConfig = sandbox true // {
        EnvironmentFile = "${vmDir}/%I/boot.env";
        ExecStart = "${vmStart}/bin/${name}-vm ${vmDir}/%I";
        # Not what the VM needs to run: a failure is only logged.
        ExecStartPost = "-+${vmRegister} %i";
        ExecStop = "${lib.getExe vmStop} ${vmDir}/%I";
        # For the guest to power off, and again for what is left then.
        TimeoutStopSec = 40;
      };
    };
    environment.systemPackages = [ dbShell ] ++ lib.optional vm vmSsh;

    systemd.tmpfiles.rules = lib.mkIf vm [ "d ${roots} 0755 ${name} ${name} -" ];

    # `systemctl start ${name}-vm-check` boots a VM on the last slot, for a
    # sandbox of a database of its own, and runs `uname -a` in it.
    systemd.services."${name}-vm-check" = lib.mkIf vm {
      description = "Boot one of max's VMs and run a command in it (${name})";
      wants = [ "${name}-taps.service" ];
      after = [
        "${name}-taps.service"
        "${name}.service"
      ];
      # Run by hand only: system-manager starts a changed unit that isn't
      # running, and this one changes with every deploy.
      restartIfChanged = false;
      serviceConfig = serviceConfig // {
        Type = "oneshot";
        ExecStart = "${max} vm-check --config ${configFile}";
      };
    };

    # The taps, made for max's user, so cloud-hypervisor needs no
    # capability to use one. They outlive this unit, so that restarting it
    # doesn't cut off running VMs; a slot taken away stays until reboot.
    systemd.services."${name}-taps" = lib.mkIf vm {
      description = "The taps for max's VMs (${name})";
      wantedBy = [ "${name}.target" ];
      before = [ "${name}.service" ];
      partOf = [ "${name}.target" ];
      path = [ pkgs.iproute2 ];
      serviceConfig = {
        Type = "oneshot";
        RemainAfterExit = true;
      };
      script =
        lib.optionalString (!nixos) ''
          if [ "$(cat /proc/sys/net/ipv4/ip_forward)" != 1 ]; then
            echo "${name}'s VMs need IPv4 forwarding: set net.ipv4.ip_forward = 1 in /etc/sysctl.d" >&2
            exit 1
          fi
        ''
        + lib.concatMapStrings (slot: ''
        if ! ip link show dev ${slot.tap} >/dev/null 2>&1; then
          ip tuntap add name ${slot.tap} mode tap user ${name} group ${name} multi_queue vnet_hdr
        fi
        ip address replace ${slot.gateway}/30 dev ${slot.tap}
        ip link set dev ${slot.tap} up
      '') slots;
    };
  };
}
