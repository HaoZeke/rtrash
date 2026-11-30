A hold that misses leaves the file, prints the path and the OS error,
and returns that error. A hold that opens a different inode leaves the
file and returns the changed-entry error. ELOOP returns the
changed-entry error and the name stays in place. EACCES and EPERM from
the open keep the unheld unlink
(https://github.com/HaoZeke/rtrash/issues/49).
