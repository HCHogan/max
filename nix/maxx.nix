# maxx: Max's tools in a group's VM, on the command line and for a
# program in JS, and all there is of Max's own on the guest's PATH. The
# tools are a program of the agent's crate (crates/max-agent's `maxx`),
# which asks max at the bus; run_code's runner and a program's `tools`
# call it (runner.js, tools.js). Beside the tools are what the guest's
# systemd does, scripts here: `maxx units apply` (max-units.sh), a tool,
# and `maxx jobs` (max-jobs.sh), none: what max runs for a call and for a
# background command, and the hooks of their units. And `maxx connect`
# (connect.js), ssh's way into another conversation's VM.
# bin/maxx runs the scripts itself, and anything else goes to the
# program, which reads the options.
#
# Beside them is what max.browser() needs: playwright-core, which
# connects to the VM's Chromium (guest.nix) and has no dependencies of
# its own. The guest links /run/max/runner.js here, and Node resolves the
# link, so the runner finds the rest next to it.
{
  pkgs,
  systemd,
  # crates/max-agent's programs, `maxx` among them.
  agent,
}:
let
  inherit (pkgs) lib;
  playwright = pkgs.fetchurl {
    url = "https://registry.npmjs.org/playwright-core/-/playwright-core-1.59.0.tgz";
    hash = "sha512-PW/X/IoZ6BMUUy8rpwHEZ8Kc0IiLIkgKYGNFaMs5KmQhcfLILNx9yCQD0rnWeWfz1PNeqcFP1BsihQhDOBCwZw==";
  };
  # A notice calls maxx itself, for a wake: by the PATH, where bin/maxx
  # puts itself first.
  scripts = {
    jobs = pkgs.writeShellApplication {
      name = "maxx-jobs";
      runtimeInputs = [
        pkgs.coreutils
        pkgs.gawk
        pkgs.gnused
        pkgs.jq
        pkgs.util-linux
        systemd
      ];
      text = builtins.readFile ./max-jobs.sh;
    };
    units = pkgs.writeShellApplication {
      name = "maxx-units";
      runtimeInputs = [
        pkgs.coreutils
        pkgs.diffutils
        pkgs.gnugrep
        pkgs.jq
        pkgs.util-linux
        systemd
      ];
      text = builtins.readFile ./max-units.sh;
    };
  };
in
pkgs.runCommand "maxx" { meta.mainProgram = "maxx"; } ''
  mkdir -p $out/lib/max-runner/node_modules/playwright-core
  tar -xzf ${playwright} --strip-components=1 \
    -C $out/lib/max-runner/node_modules/playwright-core
  cp ${./runner.js} $out/lib/max-runner/runner.js
  cp ${./browser.js} $out/lib/max-runner/browser.js
  cp ${./tools.js} $out/lib/max-runner/tools.js
  cp ${./connect.js} $out/lib/max-runner/connect.js
  mkdir -p $out/bin
  cat > $out/bin/maxx <<EOF
  #!${pkgs.runtimeShell}
  # What it runs calls it too.
  export PATH=$out/bin:\$PATH
  case "\''${1-} \''${2-}" in
    # max's own, and the units' hooks: no tools.
    "jobs "*)
      shift
      exec ${lib.getExe scripts.jobs} "\$@"
      ;;
    "connect "*)
      shift
      exec ${pkgs.nodejs}/bin/node $out/lib/max-runner/connect.js "\$@"
      ;;
    # Its words alone, or with a JSON object as a program's call has
    # one: there are no options to read.
    "units apply")
      if [ \$# -eq 2 ] || { [ \$# -eq 3 ] && [[ \$3 == "{"* ]]; }; then
        exec ${lib.getExe scripts.units} "\''${3-}"
      fi
      ;;
  esac
  exec ${agent}/bin/maxx "\$@"
  EOF
  chmod +x $out/bin/maxx
''
