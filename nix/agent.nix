# What the agent of a VM runs on where a conversation set
# nothing: /etc/max/agent.json, a file of the image, the same in every VM
# (crates/max-agent reads it). max knows nothing of it: it lists the models
# it passes calls on to, and which of them a turn is on
# is said here, and over it by the conversation's own files under
# /work/.max. See docs/design/vm-and-jobs.md.
{
  config,
  lib,
  pkgs,
  ...
}:
let
  json = pkgs.formats.json { };
  model = lib.types.nullOr lib.types.str;
  # A key an entry leaves out is its provider's, or the agent's default.
  unset =
    type: description:
    lib.mkOption {
      type = lib.types.nullOr type;
      default = null;
      inherit description;
    };
  tuning = lib.types.submodule {
    options = {
      retries = unset lib.types.ints.unsigned "Retries after an attempt that failed before it said anything.";
      idle_window_secs = unset lib.types.ints.unsigned "Seconds the provider's prompt cache lasts.";
      temperature = unset lib.types.number "The sampling temperature.";
      top_p = unset lib.types.number "The nucleus sampling cutoff.";
      cache_breakpoints = unset lib.types.bool "Whether its server wants explicit cache breakpoints (Chat).";
      cache_hour = unset lib.types.bool "Whether its prompt cache is asked to last an hour (Messages).";
    };
  };
in
{
  options.max.agent = {
    model = lib.mkOption {
      type = model;
      default = null;
      example = "provider/model";
      description = ''
        The model of a turn whose conversation chose none (`/model`), as
        max's `/llm` names it. Without one, only a conversation that chose
        a model has turns.
      '';
    };
    effort = lib.mkOption {
      type = model;
      default = null;
      description = "The reasoning effort a turn's model is called with, unless the conversation set one (`/effort`).";
    };
    models = lib.mkOption {
      type = lib.types.attrsOf tuning;
      default = { };
      example = {
        anthropic.cache_hour = true;
        "anthropic/claude-opus-5-5".temperature = 1;
      };
      description = ''
        How the default agent calls models, per provider (`provider`) and
        per model (`provider/model`): a model's entry sets its keys over
        its provider's. Typed here, so that a wrong one fails the image's
        build rather than every VM's agent.
      '';
    };
  };

  config.environment.etc."max/agent.json".source = json.generate "agent.json" (
    config.max.agent
    // {
      models = lib.mapAttrs (_: lib.filterAttrs (_: v: v != null)) config.max.agent.models;
    }
  );
}
