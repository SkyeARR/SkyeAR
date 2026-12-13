//! Local verification aid: runs the same baseline verification and tree diff
//! as `check` but without Landlock, for kernels where Landlock is disabled.
//!
//! Posture: Same baseline compare as check, without Landlock. For kernels where Landlock is disabled. It does not trade and it is not the confined path.

use adapter_integrity::crypto;
use adapter_integrity::watchdog::Watchdog;
use std::path::PathBuf;
use std::process::ExitCode;

fn main() -> anyhow::Result<ExitCode> {
    let mut args = std::env::args().skip(1);
    let root = PathBuf::from(args.next().expect("usage: check_unconfined <dir> <pub>"));
    let pub_path = PathBuf::from(args.next().expect("usage: check_unconfined <dir> <pub>"));
    let pubs = vec![crypto::load_public(&pub_path)?];
    let wd = Watchdog::new(root, false, pubs)?;
    let diffs = wd.check_once(false)?;
    if diffs == 0 {
        println!("[check] nothing differs");
        Ok(ExitCode::SUCCESS)
    } else {
        println!("[check] {diffs} differences");
        Ok(ExitCode::from(1))
    }
}
