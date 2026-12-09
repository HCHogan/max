# The module on a fresh machine, without any platform: max makes its
# database and migrates it, waits, and stops cleanly when asked.
{ pkgs, module }:
pkgs.testers.runNixOSTest {
  name = "max-module";
  nodes.machine = {
    imports = [ module ];
    services.maxx = {
      enable = true;
      # Never called: nothing here triggers a turn.
      settings.llm = {
        default.model = "local/small";
        intent.model = "local/small";
        providers.local = {
          base_url = "http://127.0.0.1:9/v1";
          protocol = "chat";
          models.small.context_window = 32768;
        };
      };
    };
  };
  testScript = ''
    machine.wait_for_unit("maxx.service")
    machine.wait_until_succeeds("journalctl -u maxx.service | grep -q 'migrations applied'")

    def sql(query):
        return machine.succeed(f"maxx-sqlite \"{query}\"").strip()

    assert sql("select count(*) > 0 from _sqlx_migrations") == "1"
    assert sql("pragma journal_mode") == "wal"
    # maxx-sqlite reads only.
    machine.fail("maxx-sqlite 'delete from links'")
    # The file is max's, in a directory no one else can enter.
    assert machine.succeed("stat -c %U /var/lib/maxx/max.db").strip() == "maxx"
    machine.fail("runuser -u nobody -- test -r /var/lib/maxx/max.db")

    machine.succeed("systemctl stop maxx.service")
    machine.succeed("journalctl -u maxx.service | grep -q stopping")
    assert machine.succeed("systemctl show -P Result maxx.service").strip() == "success"
  '';
}
