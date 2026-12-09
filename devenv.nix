{ pkgs, config, ... }:
let
  # The dev database: what sqlx's macros check queries against.
  # #[sqlx::test] makes a database file of its own for each test, under
  # target/sqlx.
  db = "${config.devenv.state}/max.db";
in
{
  # The Rust toolchain comes from the flake, which reads rust-toolchain.toml.
  packages = with pkgs; [
    cargo-deny
    cargo-machete
    cargo-nextest
    sqlx-cli
    sqlite
    # max's tests run the guest's runner and webread.
    nodejs
    (python3.withPackages (p: [ p.trafilatura ]))
    poppler-utils
    ffmpeg-headless
  ];

  env.DATABASE_URL = "sqlite:${db}";

  # Made with the migrations when it isn't there; scripts/prepare-queries
  # makes it anew.
  enterShell = ''
    [ -e "${db}" ] || sqlx database setup --source "${config.devenv.root}/crates/max-db/migrations" >/dev/null
  '';
}
