Landlock runs only inside `adapter-integrity`, and only on `check` and `watch`, after the lock is held and the public keys are loaded. `keygen`, `trap`, and `baseline` are not confined. No bin calls Landlock.

The alert log is opened write-only append before `confine` and passed in as a descriptor. The ruleset grants no path to it, so the confined process can append through that descriptor but cannot truncate or replace the file.

Residual risks that remain:

- File descriptors opened before `confine` keep the access they already have. The lock file and the alert descriptor are opened deliberately; anything else opened earlier is outside the ruleset's reach.
- The alert descriptor is `O_APPEND`, but the process could clear that flag with `fcntl` and then overwrite earlier lines. Landlock does not mediate `fcntl`. An operator who needs a stronger guarantee should point the sink at another process or an append-only file (`chattr +a`).
- UDP is not a Landlock network right. Only TCP bind and connect are denied.
- Landlock is Linux-only. On any other target `check` and `watch` refuse to run rather than run unconfined.
