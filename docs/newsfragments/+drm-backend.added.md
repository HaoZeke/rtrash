`rtrash empty` and `rtrash rm` take `--drm`, or `RTRASH_DRM`, and hand a
directory payload to the external `drm` program.
`drm` is started in the `files/` directory opened before the spawn, and
its argument is the payload's name.
A dry run does not run it, and `--refuse-in-use` keeps the native
deleter.
If the trash directory, `files/` or `info/` is replaced or becomes a
symbolic link while `drm` runs, the command deletes and writes nothing
more and exits 1.
The payload name is checked again after `drm` returns.
A different file is left in place and the command exits 1.
If `drm` exits 0 and the name is gone, that is the removal only when
the pinned inode has no name left.
A renamed inode stays, the record stays, and the command exits 1.
If `drm` does not exit 0 and the name is gone, the record stays
and the command exits 1.
A name already gone when the delete is staged keeps its record
and the command exits 1.
When the quarantined name is unlinked, a link count that does not show
that this unlink removed the pinned inode is not success.
The command exits 1, keeps the record, and prints no success line.
The error names the quarantine path where the other entry was removed.
When the path of the pinned inode can be read, the error names it as
where the payload still is.
When that inode has no name left, the error says so and names the
quarantine directory.
It does not say the payload is still there.
When the inode still has a name and its path cannot be read, the error
names the quarantine directory and does not say the payload is still there.
A mount can still appear inside the payload after the check and before
drm runs.
The Finder Trash refuses the hand-off and exits 2.
