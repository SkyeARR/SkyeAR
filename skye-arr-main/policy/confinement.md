Landlock runs only inside `adapter-integrity`, and only on `check` and `watch`, after the lock is held and the public keys are loaded. `keygen`, `trap`, and `baseline` are not confined. The binary does not call Landlock itself except for `landlock-selftest`, which is the lane proof and not a watcher.

The ruleset is `HardRequirement` and must come back fully enforced with `no_new_privs`. The floor is Landlock ABI v6 (Linux 6.12): filesystem rights through `IoctlDev` (including `MakeDir`, handled and not granted), TCP bind and connect, and the scopes `Signal` and `AbstractUnixSocket`. A kernel that cannot enforce that set exits. The process does not run the check unconfined.

`adapters/integrity/abi_controls.yaml` is the registry. Startup, `landlock-selftest`, and the audit lines all read it. Required rows hard-exit when the ABI is missing. Every other row names a compensating control that stays installed even when a newer ABI could have done the job in Landlock, because this ruleset does not silently grow a right it did not list.

Lanes, and what a pass is:

- `enforce`: ABI at least 6. Exit 0 only when `restrict_self` is fully enforced, `mkdir` returns `EACCES`, a same-uid parent that was signalable now returns `EPERM` from `kill(pid, 0)` and from `pidfd_send_signal`, `kill(supervisor, SIGKILL)` is `SIGSYS`, `F_SETOWN` and `O_ASYNC` return `EPERM`, UDP `socket` returns `EPERM`, `connect` to an unlisted path returns `EPERM`, the heartbeat fifo received `beat`, `signalfd` read the parent's `SIGTERM`, and the parent's `SIGUSR1` watch stayed empty. A second process is granted `MakeDir` on that same path and the `mkdir` succeeds. Exit 0 without those lines is not a pass.
- `deny`: the kernel or the `LD_PRELOAD` shim returns `ENOSYS`. Exit 3 with `landlock: ENOSYS: CONFIG_SECURITY_LANDLOCK is not enabled; refusing to run unprotected`. The process must still be able to write a file afterwards. A kernel that has Landlock is not a deny pass.
- `degrade`: ABI at least 6 and at least one optional numeric ABI missing (no `all_threads`, pathname unix, or UDP). Exit 0 only when the same canaries as `enforce` pass, including the signal trap, the fcntl denials, the heartbeat byte, and `signalfd`. That is how the compensating controls prove they fired. ABI 10 is not this lane.

Exit codes: 3 `ENOSYS`, 4 ABI below the required set or `EOPNOTSUPP`, 5 a canary, thread count, or filter did not match, 6 the requested lane is not this kernel.

`Signal` stops this process from signaling a process outside the domain, including through `pidfd_send_signal`. It does not block a signal the host sends in, and it cannot catch `SIGKILL` or `SIGSTOP`. The supervisor therefore treats liveness as an out-of-band heartbeat fifo (`SKYE_HEARTBEAT_PATH`), not as a signal this process is allowed to send about itself. Cooperative `SIGINT` and `SIGTERM` are read from a `signalfd` on this thread. That receiver does not create a thread and does not call `kill`. A numeric `kill` after restriction is `SECCOMP_RET_TRAP`: the `SIGSYS` handler records the syscall and the target and forces `-EPERM`. It does not reissue the signal. `pidfd_send_signal` is the only outbound path, and only for a pidfd opened before enforcement. The self-canary, after both layers, calls `kill(supervisor, SIGKILL)` and exits unless the result is `SIGSYS` or `EPERM`.

`fcntl(F_SETOWN)`, `fcntl(F_SETOWN_EX)`, `fcntl(F_SETSIG)`, and `fcntl(F_SETFL)` with `O_ASYNC` return `EPERM`. Those are the fd-side arming calls for the SIGIO bypass of `LANDLOCK_SCOPE_SIGNAL` (the 2026 fowner fix records the domain for every non-single-process target). Landlock's domain check and this filter are both required. The lane parent blocks `SIGUSR1` and fails the lane if that probe signal is delivered to it. `F_SETFL` without `O_ASYNC` stays allowed, so the append verifier can still clear `O_APPEND`.

`AbstractUnixSocket` stops connecting to an abstract socket created outside the domain.

Rule paths use `openat2` with `RESOLVE_NO_SYMLINKS`, so a symlink in any component is refused before `landlock_create_ruleset`. The alert log is opened `O_APPEND|O_CLOEXEC|O_NOFOLLOW|O_DSYNC` before confinement. Every append checks that `O_APPEND` is still set and that the size grew by exactly the write. Landlock does not mediate `fcntl`; that check is the compensating control.

Compensating controls, always on once the required ABI is present:

- One thread until `restrict_self`. Covering threads that already exist needs `all_threads` (ABI v8), which this ruleset does not require, because requiring it would refuse Linux 6.12. An extra thread is exit 5, not a quieter sandbox.
- seccomp returns `EPERM` for `socket(AF_INET|AF_INET6, SOCK_DGRAM)` (flags masked off) and for every `connect`. Classic BPF cannot read `sun_path`, so the empty allowlist is deny-all `connect`.
- seccomp returns `SIGSYS` for `kill`, `tkill`, `tgkill`, `rt_sigqueueinfo`, and `rt_tgsigqueueinfo`. The handler records the attempt and does not perform it.
- seccomp returns `EPERM` for `fcntl` `F_SETOWN`, `F_SETOWN_EX`, `F_SETSIG`, and `F_SETFL` when `O_ASYNC` is set.
- When the probe reports ABI v9 or v10, `ResolveUnix` or UDP is added to the same `HardRequirement` ruleset. The seccomp filter is not removed.

Residual risks that remain:

- File descriptors opened before `confine` keep the access they already have. The lock file and the alert descriptor are opened deliberately.
- The signal canary is skipped when the parent was already unsignalable (init, another uid). The self-test parent is the same uid, so that skip is a lane failure there, not a pass.
- `landlock-selftest --lane enforce` on a kernel without ABI v6 exits 3 or 4. That is the kernel, not a Landlock version bug, and it is not evidence the sandbox exists.
