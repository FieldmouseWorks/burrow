# A repo label as GitHub keeps it: its colour, and a description GitHub
# keeps to 100 characters on one line. A longer one is refused here, rather
# than cut short by GitHub and read back as drifted on every pass.
{ lib }:
let
  inherit (lib) mkOption types;
in
rec {
  color = types.strMatching "[0-9a-f]{6}";
  text = types.addCheck types.str (s: lib.stringLength s <= 100 && !lib.hasInfix "\n" s) // {
    description = "one line of at most 100 characters";
  };
  label = types.submodule {
    options = {
      name = mkOption {
        type = types.str;
        description = "The label's name; GitHub matches it in any case.";
      };
      color = mkOption {
        type = color;
        description = "Its colour, six lower-case hex digits.";
      };
      description = mkOption {
        type = text;
        description = "What it says in the repo's label list.";
      };
    };
  };
}
