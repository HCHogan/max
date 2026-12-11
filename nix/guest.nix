# NixOS microVM guest image booted directly into its kernel by cloud-hypervisor.
# Host systemd launches each VM with a per-conversation kernel command line
# (see docs/design/vm-and-jobs.md); this module builds the guest system only.
#
# Commands run as root inside the VM boundary with a writable Nix store overlay
# and local nix-daemon. `/` is tmpfs; `/work` and the store upper layer persist
# on the host.
#
# What differs between groups' VMs comes on the kernel command line, which
# max appends to: the address (max.ip, max.gateway), the resolvers
# (max.dns) and who commits are by (max.git).
{
  config,
  lib,
  pkgs,
  fx,
  maxAgent,
  ...
}:
let
  rwStore = "/nix/.rw-store";
  # Registered at boot so Nix does not refetch paths it can already see. It
  # travels on the kernel command line (microvm.kernelParams stays out of the
  # toplevel), which avoids a self-reference.
  registration = pkgs.closureInfo { rootPaths = [ config.system.build.toplevel ]; };
  # Max's tools in the guest, with what a program in JS calls them and
  # drives the browser by.
  maxx = import ./maxx.nix {
    inherit pkgs;
    systemd = config.systemd.package;
    agent = maxAgent;
  };
  # The browser's profile: cookies and logins outlive the VM.
  profile = "/work/.max/chromium";
  # Max's own flags for the browser, a line each, after ours: extensions,
  # say. Read at every start.
  flags = "/work/.max/chromium-flags";
  # Chromium's own, without "HeadlessChrome" in it.
  userAgent = "Mozilla/5.0 (X11; Linux x86_64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/${lib.versions.major pkgs.chromium.version}.0.0.0 Safari/537.36";
in
{
  # Max's calls and background commands, as units, and what the agent
  # and the classifier run on.
  imports = [
    ./jobs.nix
    ./agent.nix
  ];

  system.stateVersion = "26.05";
  # None of the image's: max names each VM on its command line,
  # systemd.hostname=maxvm9 for conversation 9's.
  networking.hostName = "";

  microvm = {
    hypervisor = "cloud-hypervisor";
    # max runs one virtiofsd per share, with these tags and sockets.
    shares = [
      {
        proto = "virtiofs";
        tag = "store";
        source = "/nix/store";
        mountPoint = "/nix/.ro-store";
        socket = "store.sock";
        readOnly = true;
      }
      {
        proto = "virtiofs";
        tag = "work";
        source = "work";
        mountPoint = "/work";
        socket = "work.sock";
      }
    ];
    writableStoreOverlay = rwStore;
    # max makes the image, sized by its configuration, and formats it.
    volumes = [
      {
        image = "nix.img";
        label = "max-nix";
        mountPoint = rwStore;
        size = 1024;
        fsType = "ext4";
      }
    ];
    # Freed guest pages go back to the host (free page reporting).
    balloon = true;
    # sshd is reached through the hybrid vsock socket: by another
    # conversation's VM along a link, which max joins to it, and by the
    # host's root.
    vsock.cid = 3;
    vsock.ssh.enable = true;
    kernelParams = [ "regInfo=${registration}/registration" ];
    # register-nix-paths below does this once per guest system instead of
    # every boot.
    registerClosure = false;
  };

  boot.kernelParams = [
    "quiet"
    "systemd.show_status=error"
    "systemd.getty_auto=0"
    # PID1 handles at most 5 mount table changes a second by default, and
    # boot mounts more than that, so each second's surplus waited for the
    # next.
    "SYSTEMD_DEFAULT_MOUNT_RATE_LIMIT_BURST=1000"
    # Otherwise PID1, in the initrd and again after switching root, queries
    # the serial console for its type and size, and nothing answers.
    "TERM=dumb"
    "systemd.tty.rows.console=24"
    "systemd.tty.columns.console=80"
  ];

  # nixos-init, an overlaid /etc and userborn replace the initrd's
  # activation script.
  system.nixos-init.enable = true;
  system.etc.overlay.enable = true;
  services.userborn.enable = true;

  # The Nix database, profiles and GC roots persist with the store overlay.
  fileSystems."/nix/var" = {
    device = "${rwStore}/var";
    fsType = "none";
    options = [
      "bind"
      "x-systemd.requires-mounts-for=${rwStore}"
    ];
    neededForBoot = true;
  };
  boot.initrd.systemd.services.max-nix-var = {
    requiredBy = [ "sysroot-nix-var.mount" ];
    before = [ "sysroot-nix-var.mount" ];
    unitConfig.RequiresMountsFor = "/sysroot${rwStore}";
    serviceConfig.Type = "oneshot";
    script = "mkdir -p -m 0755 /sysroot${rwStore}/var";
  };

  systemd.services.register-nix-paths = {
    unitConfig.DefaultDependencies = false;
    wantedBy = [ "sysinit.target" ];
    before = [
      "sysinit.target"
      "shutdown.target"
      "nix-daemon.socket"
      "nix-daemon.service"
    ];
    after = [ "local-fs.target" ];
    conflicts = [ "shutdown.target" ];
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
    };
    # The database persists, so each guest system registers once.
    script = ''
      if [[ "$(cat /proc/cmdline)" =~ regInfo=([^ ]*) ]]; then
        registration="''${BASH_REMATCH[1]}"
        stamp=/nix/var/nix/max-registered
        if [ "$(cat "$stamp" 2>/dev/null)" != "$registration" ]; then
          ${config.nix.package.out}/bin/nix-store --load-db < "$registration"
          echo "$registration" > "$stamp"
        fi
      fi
    '';
  };

  # max grows the image when the configured size increases.
  systemd.services.max-nix-grow = {
    wantedBy = [ "multi-user.target" ];
    unitConfig.RequiresMountsFor = rwStore;
    serviceConfig.Type = "oneshot";
    script = "${pkgs.e2fsprogs}/bin/resize2fs /dev/disk/by-label/max-nix";
  };

  # The address and resolvers, from the command line, before anything
  # uses them. The initrd loads the NIC, so this needn't wait for
  # udev or networkd.
  #
  # And /dev/net/tun, as any Linux machine has it, for tailscaled,
  # wireguard-go and the like. Elsewhere its node is made before tun is
  # loaded, and opening it loads tun. Here systemd-modules-load and
  # kmod-static-nodes run in the initrd only, from its modules, and aren't
  # run again after the switch to the real root, so boot.kernelModules
  # would load nothing: tun is loaded in the initrd, and its node comes
  # with it.
  boot.initrd.kernelModules = [
    "virtio_net"
    "tun"
  ];
  networking.usePredictableInterfaceNames = false;
  networking.useNetworkd = false;
  networking.useDHCP = false;
  networking.dhcpcd.enable = false;
  networking.firewall.enable = false;
  services.resolved.enable = false;
  networking.resolvconf.enable = false;
  environment.etc."resolv.conf".source = "/run/max/resolv.conf";
  systemd.services.max-guest = {
    wantedBy = [ "sysinit.target" ];
    before = [
      "sysinit.target"
      "network-pre.target"
      "sshd-vsock.socket"
    ];
    unitConfig.DefaultDependencies = false;
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      RuntimeDirectory = "max";
      RuntimeDirectoryPreserve = true;
    };
    path = [ pkgs.iproute2 ];
    script = ''
      for word in $(cat /proc/cmdline); do
        case "$word" in
          max.ip=*) address=''${word#max.ip=} ;;
          max.gateway=*) gateway=''${word#max.gateway=} ;;
          max.dns=*) dns=''${word#max.dns=} ;;
          max.git=*) git=''${word#max.git=} ;;
        esac
      done
      ip address replace "$address" dev eth0
      ip link set eth0 up
      ip route replace default via "$gateway"
      : > /run/max/resolv.conf
      for server in ''${dns//,/ }; do
        echo "nameserver $server" >> /run/max/resolv.conf
      done
      # Commits are by Max's GitHub account, when max has one: name,email.
      if [ -n "''${git:-}" ]; then
        printf '[user]\n\tname = %s\n\temail = %s\n' "''${git%%,*}" "''${git#*,}" > /etc/gitconfig
      fi
      # Max's tools and the browser for a program in JS, where one
      # imports them (tools.js, browser.js).
      ln -sfn ${maxx}/lib/max-sdk/tools.js /run/max/tools.js
      ln -sfn ${maxx}/lib/max-sdk/browser.js /run/max/browser.js
    '';
  };

  # A guest reaches the host's HTTP at 127.0.0.1:7777: the models and
  # APIs the host keeps the keys of, the chat's files, and the way into
  # another conversation's VM. It is the hybrid vsock's port 7777, which on the host is
  # max's own socket (module.nix). One socat takes the connections from
  # the socket and forks for each: a unit for each connection cost its
  # caller 50ms, a fork costs 5.
  systemd.sockets.max-host = {
    wantedBy = [ "sockets.target" ];
    listenStreams = [ "127.0.0.1:7777" ];
  };
  # systemd listens there for max whether max runs or not, so a restart
  # of max is the host's to wait through: what is asked meanwhile waits
  # at the socket (module.nix). A connection nothing takes at the host's
  # end only closes, and its caller can't reach max.
  systemd.services.max-host = {
    unitConfig.DefaultDependencies = false;
    serviceConfig.ExecStart = "${pkgs.socat}/bin/socat ACCEPT-FD:3,fork VSOCK-CONNECT:2:7777";
  };

  # max's bus, where a conversation's programs follow its rows and
  # Max's tools ask max, over Varlink, is at /run/max/bus.sock: the hybrid vsock's port 7776, which
  # on the host is the bus's socket. `varlinkctl call --more
  # /run/max/bus.sock io.maxx.Ledger.Subscribe '{"after":0}'` shows the
  # rows. The socket is in the system's Varlink registry under each
  # interface it serves, as a public interface of the VM is
  # (`varlinkctl list-registry`).
  systemd.sockets.max-bus = {
    wantedBy = [ "sockets.target" ];
    listenStreams = [ "/run/max/bus.sock" ];
    socketConfig = {
      Symlinks = map (interface: "/run/varlink/registry/io.maxx.${interface}") [
        "Ledger"
        "Chat"
        "Members"
        "Media"
        "Web"
      ];
    };
  };
  systemd.services.max-bus = {
    unitConfig.DefaultDependencies = false;
    serviceConfig.ExecStart = "${pkgs.socat}/bin/socat ACCEPT-FD:3,fork VSOCK-CONNECT:2:7776";
  };

  # Where the conversation's programs ask its agent (io.maxx.Agent), as
  # `maxx wake` does. The socket is systemd's, so a wake made while the
  # agent starts, or starts again, waits here and the agent answers it.
  systemd.sockets.max-agent = {
    wantedBy = [ "sockets.target" ];
    listenStreams = [ "/run/max/agent.sock" ];
    socketConfig.Symlinks = [ "/run/varlink/registry/io.maxx.Agent" ];
  };

  # The agent that runs the conversation's turns (crates/max-agent), in
  # the VMs of the conversations max leaves theirs to; in any other it
  # only follows the rows. It reaches max by the two sockets above, and
  # runs a call as maxx jobs does for anyone. It is no job: /kill ends
  # its turn at max, not the agent.
  systemd.services.max-agent = {
    wantedBy = [ "multi-user.target" ];
    requires = [ "max-agent.socket" ];
    after = [
      "max-agent.socket"
      "max-bus.socket"
      "max-host.socket"
    ];
    unitConfig.RequiresMountsFor = "/work";
    environment.MAX_MAXX = lib.getExe maxx;
    # A call's unit is started by the names a login finds, bash first:
    # the system's own.
    path = [ "/run/current-system/sw" ];
    serviceConfig = {
      ExecStart = lib.getExe maxAgent;
      WorkingDirectory = "/work";
      Restart = "always";
      RestartSec = 1;
      # The agent says that it is there each time its loop comes round
      # (crates/max-agent/src/watchdog.rs). One that hasn't for this
      # long waits for something that doesn't come, as a call max never
      # answers: it is killed and started again, and comes to max anew.
      # A step of its loop is a few calls to max, each answered in
      # seconds.
      Type = "notify";
      WatchdogSec = 300;
      # A turn at work has 15 seconds of the agent's own to end.
      TimeoutStopSec = 20;
    };
  };

  # The classifier beside it (max-agent's other program), which wakes Max
  # when the chat seems to want him, where max leaves that to the VM. It
  # runs nothing: it asks max and a model, through the same two sockets.
  systemd.services.max-intent = {
    wantedBy = [ "multi-user.target" ];
    after = [
      "max-bus.socket"
      "max-host.socket"
    ];
    unitConfig.RequiresMountsFor = "/work";
    serviceConfig = {
      ExecStart = "${maxAgent}/bin/max-intent";
      WorkingDirectory = "/work";
      Restart = "always";
      RestartSec = 1;
      # Watched as the agent is: its loop says that it is there, and one
      # that waits for a call max never answers is started again.
      Type = "notify";
      WatchdogSec = 300;
    };
  };

  # max asks the guest's systemd how the guest and its units are, and has
  # it stop the background commands, at systemd's own Varlink socket: the
  # hybrid vsock's port 7778 leads to it. What is trusted is the way, as
  # with sshd below: on the host only root and max's user can open the VM's
  # socket.
  # A guest that answers here is up, to max: sshd's socket comes first, so
  # that what comes along a link to a VM that has just booted is taken.
  systemd.sockets.max-pid1 = {
    wantedBy = [ "sockets.target" ];
    after = [ "sshd-vsock.socket" ];
    listenStreams = [ "vsock::7778" ];
  };
  systemd.services.max-pid1 = {
    unitConfig.DefaultDependencies = false;
    serviceConfig.ExecStart = "${config.systemd.package}/lib/systemd/systemd-socket-proxyd /run/systemd/io.systemd.Manager";
  };

  # The browser Max's programs share (browser.js): Chromium, driven
  # over CDP at 127.0.0.1:9222. The first program that wants it starts it,
  # and it keeps its tabs from one program to the next until the VM stops.
  # Root, as commands are: the VM is the sandbox. Max adds flags of its
  # own in ${flags}, such as --load-extension: Chromium, not Google
  # Chrome, still takes that one.
  systemd.services.max-browser = {
    unitConfig.RequiresMountsFor = "/work";
    environment.TZ = "Asia/Shanghai";
    serviceConfig = {
      # A VM that stopped leaves the profile's locks behind.
      ExecStartPre = "${pkgs.coreutils}/bin/rm -f ${profile}/SingletonLock ${profile}/SingletonSocket ${profile}/SingletonCookie";
      ExecStart = pkgs.writeShellScript "max-browser" ''
        own=()
        if [ -f ${flags} ]; then
          while IFS= read -r line || [ -n "$line" ]; do
            case "$line" in "" | "#"*) continue ;; esac
            own+=("$line")
          done < ${flags}
        fi
        exec ${
          lib.escapeShellArgs [
            "${pkgs.chromium}/bin/chromium"
            "--headless=new"
            "--no-sandbox"
            "--remote-debugging-address=127.0.0.1"
            "--remote-debugging-port=9222"
            "--user-data-dir=${profile}"
            "--no-first-run"
            "--no-default-browser-check"
            "--lang=zh-CN"
            "--accept-lang=zh-CN,zh"
            "--window-size=1280,900"
            "--user-agent=${userAgent}"
          ]
        } "''${own[@]}"
      '';
      # Started once programs can connect.
      ExecStartPost = pkgs.writeShellScript "max-browser-ready" ''
        for _ in $(seq 200); do
          ${pkgs.curl}/bin/curl -sf http://127.0.0.1:9222/json/version > /dev/null && exit 0
          sleep 0.1
        done
        exit 1
      '';
      Restart = "on-failure";
      MemoryMax = "2G";
    };
  };

  # Resident units from /work/.max/systemd, installed at boot and via
  # `maxx units apply`. Runs in max-units.slice (lower CPU/IO weight, 50% RAM
  # cap). Disabled when `max.units=off` is on the kernel cmdline. See
  # docs/design/vm-and-jobs.md. Requires `/tmp` from systemd-tmpfiles-setup.
  systemd.services.max-units = {
    wantedBy = [ "multi-user.target" ];
    after = [
      "max-guest.service"
      "network.target"
      "nix-daemon.socket"
      "systemd-tmpfiles-setup.service"
    ];
    unitConfig = {
      RequiresMountsFor = "/work";
      ConditionKernelCommandLine = "!max.units=off";
    };
    serviceConfig = {
      Type = "oneshot";
      RemainAfterExit = true;
      ExecStart = "${maxx}/bin/maxx units apply '{}'";
    };
  };
  # A boot without those units (max.units=off, which max boots a VM with
  # that didn't come up twice, or stopped by itself) is told to Max, who
  # is the one to mend them. The wake waits at the agent's socket until
  # the agent takes it.
  systemd.services.max-units-off = {
    wantedBy = [ "multi-user.target" ];
    after = [ "max-agent.socket" ];
    unitConfig.ConditionKernelCommandLine = "max.units=off";
    serviceConfig = {
      Type = "oneshot";
      ExecStart = pkgs.writeShellScript "max-units-off" ''
        exec ${maxx}/bin/maxx wake --source vm --text - <<'EOF'
        这个群的 VM 最近两次没开起来，或者开着开着自己停了，这次开机就没装 /work/.max/systemd 里的 unit。多半是哪个 unit 的问题：用 systemctl、journalctl 查清楚、改好，再跑 maxx units apply。
        EOF
      '';
    };
  };
  systemd.slices.max-units.sliceConfig = {
    CPUWeight = 20;
    IOWeight = 20;
    MemoryMax = "50%";
  };
  # Units without a PATH of their own, as Max's are, find the system's
  # commands; NixOS's own units each set one. Nor does systemd give a unit
  # without User= a HOME, so the commands' login shells built PATH out of
  # /.nix-profile/bin and the like (2026-11-05). Home is /work, so what Max
  # keeps in ~ outlives the VM.
  systemd.settings.Manager.DefaultEnvironment = "PATH=/run/wrappers/bin:/run/current-system/sw/bin HOME=/work";
  users.users.root.home = lib.mkForce "/work";

  # systemd-ssh-generator puts sshd on vsock port 22. Nothing reaches the
  # TCP listener, which therefore does not start.
  # systemd-ssh-proxy's Include is a file in the store, which virtiofs
  # shows as no one's, and ssh refuses a configuration it includes for
  # that ("Bad owner or permissions"): with it, the guest's ssh ran
  # nothing. Nothing here connects to a vsock or a socket by ssh.
  programs.ssh.systemd-ssh-proxy.enable = false;

  # Another conversation's VM, along a link: ssh c9.max is root in c#9's
  # VM, in its /work. maxx connect asks max for the way (connect.js), and
  # carries ssh's bytes along it. That VM's sshd asks for no password or
  # key, and its host key is made at its boot: what is trusted is the
  # way, which is max's.
  programs.ssh.extraConfig = ''
    Host *.max
      ProxyCommand ${maxx}/bin/maxx connect %h
      User root
      BatchMode yes
      StrictHostKeyChecking no
      UserKnownHostsFile /dev/null
      LogLevel ERROR
  '';

  services.openssh = {
    enable = true;
    openFirewall = false;
    settings = {
      # Root uses empty-password ("none") auth because sshd listens only on
      # vsock port 22, which is reachable solely from the host: by max, for an
      # authorized cross-VM link (see docs/design/vm-and-jobs.md), and by root. On the host, only root and the
      # max service user can open the VM socket.
      PermitRootLogin = "yes";
      PasswordAuthentication = true;
      PermitEmptyPasswords = true;
      # sshd runs a command in root's shell, and bash reads ~/.bashrc
      # for one sshd runs. Root's home is /work, so a group's .bashrc
      # would run before every command that comes this way, and one that
      # ends the shell would leave the VM taking none. What Max runs has
      # its home from systemd, not from here.
      SetEnv = "HOME=/var/empty";
    };
    # / is a tmpfs, so host keys are generated every boot; RSA takes seconds.
    hostKeys = [
      {
        type = "ed25519";
        path = "/etc/ssh/ssh_host_ed25519_key";
      }
    ];
  };
  systemd.services.sshd.wantedBy = lib.mkForce [ ];
  security.pam.services.sshd = {
    # Commands run in transient units, not login sessions.
    startSession = lib.mkForce false;
    # Root's empty password, for sshd alone (services.openssh above): a
    # console login and su still refuse it.
    allowNullPassword = true;
  };

  nix.settings = {
    experimental-features = [
      "nix-command"
      "flakes"
    ];
    # The registry pins nixpkgs; never fetch the global one.
    flake-registry = "";
    # Commands run in systemd units, which do not get the session's NIX_PATH.
    nix-path = config.nix.nixPath;
    substituters = [
      "https://mirror.sjtu.edu.cn/nix-channels/store"
      "https://cache.nixos.org"
    ];
  };
  nix.channel.enable = false;

  # A headless VM reached only over vsock, whose commands run as root.
  documentation.enable = false;
  console.enable = false;
  services.logrotate.enable = false;
  services.timesyncd.enable = false;
  services.fstrim.enable = false;
  systemd.oomd.enable = false;
  services.journald.settings.Journal.Storage = "volatile";
  security.sudo.enable = false;
  users.manageLingering = false;
  users.mutableUsers = false;
  users.allowNoPasswordLogin = true;
  # None: sshd takes the empty one (services.openssh), nothing else does.
  users.users.root.hashedPassword = "";
  # Chinese, for the browser's pages and whatever else draws text.
  fonts.packages = [ pkgs.noto-fonts-cjk-sans ];
  environment.systemPackages = with pkgs; [
    bashInteractive
    coreutils
    curl
    wget
    git
    gnutar
    gzip
    less
    man
    openssh
    gnused
    gawk
    diffutils
    patch
    file
    tree
    bc
    xz
    bzip2
    zstd
    zip
    unzip
    procps
    psmisc
    lsof
    util-linux
    hostname
    iproute2
    iputils
    dnsutils
    netcat-gnu
    socat
    openssl
    rsync
    vim
    nano
    python3
    perl
    # Max's programs in JS, and programs' own child processes.
    nodejs
    # A page's text, as Markdown; PDFs through pdftotext.
    (import ./webread.nix { inherit pkgs; })
    # Background agents' harness, which programs can run too, on the
    # models max serves the VM (fx.nix). maxx, Max's tools from shell
    # commands and programs in any language, is with the jobs (jobs.nix).
    (import ./fx.nix { inherit pkgs fx; })
    # tools.video's copies for the model, and programs' own.
    ffmpeg-headless
    poppler-utils
    jq
    ripgrep
    gnumake
    # max-call, which runs one call as the agent runs a turn's: what
    # max vm-check checks a guest's calls by.
    maxAgent
  ];
}
