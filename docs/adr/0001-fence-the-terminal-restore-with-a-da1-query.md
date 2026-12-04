# Fence the terminal restore with a DA1 query

When the app exits, kitty may still be reading image commands that name shared memory
objects, and it may still have an error reply to send. `tty::emergency_restore` therefore
writes the restore sequence followed by a DA1 query, and waits for the reply before it
restores termios, runs the cleanups and returns file descriptors 1 and 2. A terminal
answers DA1 only after it has processed everything sent before it, so no shared memory
object is unlinked before kitty has read it, and no late error reply is echoed onto the
user's shell.

## Consequences

Every exit waits for the terminal. If the reply does not come within 300 ms, the restore
carries on and tells the cleanups that the terminal has stalled.
