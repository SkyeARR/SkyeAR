# Sensory Layer

The sensory layer observes market data, journals every decision before it is
accepted, dual-signs an append-only record of it, and hands fully evidenced
outcomes to the composition root. It does not bypass the safety pipeline,
the mission lock, or the dual-signed integrity baseline, and it never calls
a chain method. Execution still goes only through `safety_pipeline` and the
single `seal_authorized` site.

## Pipeline order

1. A snapshot passes through the existing regime and risk modules
   (`domain-market` regime detector, `domain-risk` conductor) before any
   policy evaluation. Policy thresholds are conditioned on that result.
2. ppm threshold comparisons use `subtle`; no raw `>=` on those values.
3. The decision is journaled via `record_authorized`. The append must return
   `Ok` before any in-memory state changes; on failure the decision is Halt
   and prior state is unchanged.
4. After the journal ack, an append-only record is signed with the existing
   Ed25519 + ML-DSA-65 scheme from `adapter-integrity` (domain separation via
   `sensory-record/v1` under the watchdog domain; Argon2id is used only for
   key sealing; key material is zeroized on drop). The sink is a write-only,
   `O_APPEND` descriptor the desk cannot rewrite.
5. An outcome may be offered to `safety_pipeline` only when the journal ack
   and the dual-signed record both succeeded and the desk is not degraded.
6. `Alert` and `Halt` require the same separate operator credential used for
   `/gate/resume` and `/api/agent/mission` (`/sensory/alert`,
   `/sensory/halt`). A normal API key receives 403 and does not promote the
   decision.

## Transport

The exchange client uses rustls with TLS 1.3 only, honors the venue's
rate-limit headers (`Retry-After`, `X-MBX-USED-WEIGHT-*`) and depth sequence
numbers, and keeps the caller-side limiter. Secrets load from the environment
into `Zeroizing`; nothing is hardcoded.

## Stated limitations

- **Environment secrets are visible to the host process list.** Anything that
  can read `/proc/<pid>/environ` or inspect the container spec can recover
  `SKYE_API_KEY`, `SKYE_API_SECRET`, and `SKYE_SIGN_PASSPHRASE`. Prefer a
  sealed file or an external secret store for production.
- **Landlock does not cover UDP or pre-opened FDs.** A socket or descriptor
  opened before confinement remains usable after it, and datagram egress is
  not mediated. The record sink is therefore opened by the launcher and
  handed to the desk as an append-only descriptor. The append-only descriptor
  is `O_APPEND`, but the process can clear that flag with `fcntl`, and
  Landlock does not mediate `fcntl`; a stronger sink is `chattr +a` or
  another process holding the file.
- **This layer does not confine itself.** Confinement is the watchdog's and
  the launcher's job; the sensory adapter assumes it runs inside an already
  confined process.
- **Degraded mode is continuation under the existing gates, not a new halt.**
  If the source is unreachable or the journal append fails, the desk sets an
  explicit `sensory_degraded` flag and the desk continues on the existing
  regime and risk gates. There is no silent fallback and no additional halt
  path invented by this layer.
- **The learned policy is feature-gated and frozen.** The Cargo feature
  `learned-policy` is off in the default build. Behind it, a model loads only
  from a dual-signed artifact verified with the existing integrity keys and
  is evaluated, never trained, inside the desk. Training happens offline,
  outside this process; the deterministic policy is the only implementation
  when the feature is off.
- **Every artifact is watchdog-verifiable with the existing keys.** Decisions,
  signatures, replay results, and measured deltas are signed and verified
  with the current integrity watchdog scheme. This layer adds no new key,
  process, or trust root.

## Replay and measured delta

A recorded snapshot stream replays deterministically: the same stream
produces the same decisions, with no live venue on the path. Running the same
stream with and without the sensory decision yields a delta (fewer
unnecessary Halts, or a tighter regime class) that is itself journaled and
dual-signed. No unsigned "improvement" claim exists.


Posture: The sensory domain must not call a chain method. The learned-policy feature is off unless a build turns it on. skye does not evaluate this policy.
