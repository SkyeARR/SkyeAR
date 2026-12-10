Landlock runs only inside `adapter-integrity`, and only on `check` and `watch`, after the lock is held and the public keys are loaded. `keygen`, `trap`, and `baseline` are not confined. No bin calls Landlock.

The ruleset is `HardRequirement` and must come back fully enforced with `no_new_privs`. The floor is Landlock ABI v6 (Linux 6.12): filesystem rights through `IoctlDev` (including `MakeDir`, which is handled and not granted), TCP bind and connect, and the scopes `Signal` and `AbstractUnixSocket`. A kernel that cannot enforce that set is an error. The process does not run the check unconfined.

`Signal` stops this process from signaling a process outside the domain. It does not block a signal the host sends in. `AbstractUnixSocket` stops connecting to an abstract socket created outside the domain. `MakeDir` and `MakeSym` are denied. The tree is granted `ReadFile` and `ReadDir` only, plus `RemoveFile` and `Refer` when quarantine is on. The quarantine directory is granted the rights used to receive a renamed regular file, not `Execute`, `MakeDir`, or `MakeSym`.

The alert log is opened write-only append before `confine` and passed in as a descriptor. The ruleset grants no path to it, so the confined process can append through that descriptor but cannot truncate or replace the file. The stop handler is installed after `restrict_self`, so the thread `ctrlc` creates inherits the domain. SIGINT and SIGTERM both exit 130. SIGKILL is not caught.

Rule paths are opened with `O_NOFOLLOW`. A symlink at the root, the lock file, or `.quarantine` is refused before `landlock_create_ruleset`.

Residual risks that remain:

- File descriptors opened before `confine` keep the access they already have. The lock file and the alert descriptor are opened deliberately; anything else opened earlier is outside the ruleset's reach.
- Threads that already exist are not restricted. Covering them requires `all_threads` (ABI v8, Linux 7.0), which this ruleset does not require, because requiring it would refuse Linux 6.12.
- The alert descriptor is `O_APPEND`, but the process could clear that flag with `fcntl` and then overwrite earlier lines. Landlock does not mediate `fcntl`. An operator who needs a stronger guarantee should point the sink at another process or an append-only file (`chattr +a`).
- UDP bind and send are Landlock rights only at ABI v10 (Linux 7.2). They are not handled, so they are not denied.
- Connecting to a pathname Unix socket is a filesystem right only at ABI v9 (Linux 7.1). It is not handled.
- `O_NOFOLLOW` applies to the final component. A symlink in a parent directory is still followed.
- Landlock is Linux-only. On any other target `check` and `watch` refuse to run rather than run unconfined.
