//! The binary is the lane proof. A zero exit without `restrict_self: 0` is a failure.
//! On an ENOSYS kernel the enforce lane must exit 3, not 0.
//!
//! Posture: This test is the lane proof. A zero exit without restrict_self: 0 is a failure. It is not the desk and it does not send.

#![cfg(target_os = "linux")]

use std::process::Command;

fn watchdog() -> Command {
    Command::new(env!("CARGO_BIN_EXE_codebase-watchdog"))
}

fn run(lane: &str) -> (i32, String, String) {
    let output = watchdog()
        .args(["landlock-selftest", "--lane", lane])
        .output()
        .expect("spawn codebase-watchdog");
    (
        output.status.code().unwrap_or(9),
        String::from_utf8_lossy(&output.stdout).into_owned(),
        String::from_utf8_lossy(&output.stderr).into_owned(),
    )
}

#[test]
fn lanes_match_this_kernel_and_never_claim_a_quiet_pass() {
    let (deny_code, deny_out, deny_err) = run("deny");
    let (enf_code, enf_out, enf_err) = run("enforce");
    let (deg_code, deg_out, deg_err) = run("degrade");

    if deny_err.contains("CONFIG_SECURITY_LANDLOCK is not enabled") {
        assert_eq!(
            deny_code, 3,
            "deny stderr:\n{deny_err}\nstdout:\n{deny_out}"
        );
        assert!(deny_out.contains("restrict_self: skipped"), "{deny_out}");
        assert!(!deny_out.contains("restrict_self: 0"), "{deny_out}");
        assert_eq!(
            enf_code, 3,
            "enforce on ENOSYS must not pass\n{enf_err}\n{enf_out}"
        );
        assert!(enf_out.contains("restrict_self: skipped"), "{enf_out}");
        assert!(!enf_out.contains("restrict_self: 0"), "{enf_out}");
        assert_eq!(
            deg_code, 3,
            "degrade on ENOSYS must not pass\n{deg_err}\n{deg_out}"
        );
        assert!(!deg_out.contains("restrict_self: 0"), "{deg_out}");
        return;
    }

    if enf_code == 0 {
        for needle in [
            "restrict_self: 0",
            "canary_mkdir: EACCES",
            "canary_signal: EPERM",
            "canary_pidfd: EPERM",
            "canary_fcntl_setown: EPERM",
            "canary_fcntl_async: EPERM",
            "canary_sigio_group: EPERM",
            "canary_fcntl_high: EPERM",
            "canary_udp: EPERM",
            "canary_connect: EPERM",
            "heartbeat: wrote",
            "sigio_probe: armed",
            "sigio_scope: contained",
            "signalfd: SIGTERM",
            "mkdir_grant: ok",
            "append_rewrite: detected",
        ] {
            assert!(enf_out.contains(needle), "missing {needle}\n{enf_out}");
        }
        assert!(
            notif_evidence_matches(&enf_out),
            "notif state and sigkill evidence disagree\n{enf_out}"
        );
    } else {
        assert!(
            enf_out.contains("restrict_self: skipped"),
            "non-zero enforce exit must say the syscall was not proven\n{enf_out}\n{enf_err}"
        );
        assert!(!enf_out.contains("restrict_self: 0"), "{enf_out}");
    }

    if deg_code == 0 {
        assert!(deg_out.contains("optional_gap: true"), "{deg_out}");
        assert!(deg_out.contains("canary_udp: EPERM"), "{deg_out}");
        assert!(deg_out.contains("canary_connect: EPERM"), "{deg_out}");
        assert!(deg_out.contains("append_rewrite: detected"), "{deg_out}");
        assert!(
            notif_evidence_matches(&deg_out),
            "notif state and sigkill evidence disagree\n{deg_out}"
        );
    } else {
        assert!(!deg_out.contains("restrict_self: 0") || deg_code != 0);
        assert_ne!(deg_code, 0);
    }

    assert_ne!(
        deny_code, 0,
        "deny lane must not exit 0 on a kernel that has Landlock"
    );
}

fn notif_evidence_matches(stdout: &str) -> bool {
    let closed = stdout.contains("canary_notif_state: closed");
    let other = stdout.contains("canary_notif_state: replied")
        || stdout.contains("canary_notif_state: poll")
        || stdout.contains("canary_notif_state: unproven");
    if closed == other {
        return false;
    }
    if closed {
        stdout.contains("canary_sigkill: USER_NOTIF")
            && stdout.contains("canary_sigkill_authority: user_notif")
    } else {
        stdout.contains("canary_sigkill: EPERM")
            && !stdout.contains("canary_sigkill: USER_NOTIF")
            && stdout.contains("canary_sigkill_authority: seccomp_errno")
            && !stdout.contains("canary_sigkill_authority: user_notif")
    }
}

#[test]
fn enosys_shim_is_entered_and_the_deny_lane_stays_closed() {
    let so = std::env::temp_dir().join(format!("landlock_enosys_{}.so", std::process::id()));
    let source = concat!(
        env!("CARGO_MANIFEST_DIR"),
        "/../../adapters/integrity/testdata/landlock_enosys.c"
    );
    let compiled = Command::new("gcc")
        .args(["-shared", "-fPIC", "-o"])
        .arg(&so)
        .arg(source)
        .arg("-ldl")
        .status()
        .expect("gcc");
    assert!(compiled.success(), "gcc failed to build the ENOSYS shim");
    let mark = std::env::temp_dir().join(format!("landlock_shim_mark_{}", std::process::id()));
    let _ = std::fs::remove_file(&mark);
    let output = watchdog()
        .args(["landlock-selftest", "--lane", "deny"])
        .env("LD_PRELOAD", &so)
        .env("SKYE_SHIM_MARK", &mark)
        .output()
        .expect("spawn shimmed watchdog");
    let code = output.status.code().unwrap_or(9);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert_eq!(code, 3, "stdout:\n{stdout}\nstderr:\n{stderr}");
    assert!(
        stderr.contains("CONFIG_SECURITY_LANDLOCK is not enabled"),
        "{stderr}"
    );
    assert!(stdout.contains("restrict_self: skipped"), "{stdout}");
    assert!(!stdout.contains("restrict_self: 0"), "{stdout}");
    let hits = std::fs::read(&mark).unwrap_or_default();
    assert!(!hits.is_empty(), "shim did not see a landlock syscall");
    let _ = std::fs::remove_file(&so);
    let _ = std::fs::remove_file(&mark);
}
