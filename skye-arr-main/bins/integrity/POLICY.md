operator

This binary wires adapters and does not reimplement a domain rule. It calls `adapter-integrity`. It does not call Landlock.


Posture: This binary calls adapter-integrity. It does not call the Landlock syscall itself. The adapter confines only check and watch. keygen, trap, and baseline are not confined. This binary does not trade.
