`rtrash kits DIR` finds the staged git kits under `DIR` (repositories, `*.bundle` files directly in `DIR` and directories of those) and reports whether all of their work is on a live remote.
It asks each remote with `git ls-remote` and accepts a commit that a target branch has, or whose root tree a commit there has.
A remote-tracking ref or a tag is also accepted when any live branch or tag has the same commit.
A `KEEP.txt`, `KEEP.md`, `HOLD.txt` or `HOLD.md` file, or one that `--hold-marker` names, refuses the kits in, below and around its directory.
It moves nothing unless `--trash` is given, and `--purge` deletes only the trash entries that the run made.
`--json` prints the reasons and the evidence for each kit.
The verdict of a kit that did not change is kept while its map lines, the remote heads and the options stay the same.
Verdicts are saved during the run, and `--time-budget` ends a long run with status 3 for the next one to go on.
A kit that is too large for 2 such runs is refused with `time-budget`, so the others still get their verdicts.
It runs on Unix, and refuses every call on Windows.
