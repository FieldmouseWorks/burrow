# The flake.lock node an input's entry names: the entry itself, or, for an
# input that follows another's (a path of input names from the lock's root),
# the node at the end of that path, which may follow another in turn. Null
# when the path leads nowhere.
{ lib }:
lock:
let
  root = lock.root or "root";
  node =
    depth: entry:
    if builtins.isString entry then
      entry
    else if builtins.isList entry && depth < 32 then
      lib.foldl' (
        at: step: if at == null then null else node (depth + 1) (lock.nodes.${at}.inputs.${step} or null)
      ) root entry
    else
      null;
in
node 0
