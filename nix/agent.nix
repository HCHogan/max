# What the agent and the classifier of a VM run on where a conversation set
# nothing: /etc/max/agent.json, a file of the image, the same in every VM
# (crates/max-agent reads it). max knows nothing of it: it lists the models
# it passes calls on to, and which of them a turn or the classifier is on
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
    intent = lib.mkOption {
      type = lib.types.nullOr (
        lib.types.submodule {
          options = {
            model = lib.mkOption {
              type = lib.types.str;
              description = "The classifier's model, as max's `/llm` names it.";
            };
            effort = lib.mkOption {
              type = model;
              default = null;
              description = "The reasoning effort it is called with.";
            };
          };
        }
      );
      default = null;
      description = "The model that judges whether the chat wants Max; without one nothing is judged.";
    };
  };

  config.environment.etc."max/agent.json".source = json.generate "agent.json" config.max.agent;
}
