A hold that misses leaves the file, prints the path and the OS error,
and returns that error. A hold that opens a different inode leaves the
file and returns the changed-entry error. ELOOP returns the
changed-entry error and the name stays in place.
