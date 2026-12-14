//! Spawns `skye` and checks the trading sandbox fails closed when Landlock
//! cannot be enforced, and does not claim success on a kernel that refused it.

use std::process::Command;

fn fail(msg: &str) -> ! {
    eprintln!("{msg}");
    std::process::exit(101);
}

#[test]
fn confine_self_test_is_enforced_or_refuses() {
    let root = std::env::temp_dir().join(format!("skye-confine-{}", std::process::id()));
    let read = root.join("read");
    let journal = root.join("journal");
    if std::fs::create_dir_all(&read).is_err() || std::fs::create_dir_all(&journal).is_err() {
        fail("could not create confine fixture");
    }
    let binary = env!("CARGO_BIN_EXE_skye");
    let output = match Command::new(binary)
        .args([
            "--confine-self-test",
            &read.to_string_lossy(),
            &journal.to_string_lossy(),
        ])
        .output()
    {
        Ok(output) => output,
        Err(err) => fail(&err.to_string()),
    };
    let code = output.status.code().unwrap_or(127);
    let stderr = String::from_utf8_lossy(&output.stderr);
    match code {
        0 => {
            let note = std::fs::read(journal.join("confined.txt")).unwrap_or_default();
            assert_eq!(note, b"confined\n");
        }
        3 | 4 => {
            assert!(
                stderr.contains("landlock")
                    || stderr.contains("Landlock")
                    || stderr.contains("ABI"),
                "{stderr}"
            );
        }
        other => fail(&format!("unexpected confine exit {other}: {stderr}")),
    }
    let _ = std::fs::remove_dir_all(&root);
}

#[test]
fn dry_run_without_a_passphrase_does_not_broadcast() {
    let binary = env!("CARGO_BIN_EXE_skye");
    let output = match Command::new(binary)
        .arg("--dry-run")
        .env_remove("SKYE_SIGNER_PASSPHRASE")
        .output()
    {
        Ok(output) => output,
        Err(err) => fail(&err.to_string()),
    };
    assert_eq!(output.status.code(), Some(2));
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("PASSPHRASE"), "{stderr}");
}
