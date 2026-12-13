//! One-off generator for the committed dual-signed baseline fixture.
//! Writes testdata/public.pub, testdata/watched/.watchdog_baseline.json,
//! and testdata/.watched.watchdog_chain. The chain is the tip `check`
//! trusts. It is outside the watched tree and must be committed with the
//! baseline. The private key is never written to disk.
//!
//! Posture: One-off writer for the committed dual-signed fixture. It is not called by skye. Do not treat a regenerated fixture as an operator baseline unless it is committed and verified.

use adapter_integrity::crypto;
use adapter_integrity::watchdog::Watchdog;
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let testdata = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let watched = testdata.join("watched");
    let chain = testdata.join(".watched.watchdog_chain");
    if chain.exists() {
        std::fs::remove_dir_all(&chain)?;
    }
    let (pub_bundle, priv_bundle) = crypto::gen_keypair()?;
    std::fs::write(
        testdata.join("public.pub"),
        serde_json::to_vec_pretty(&pub_bundle)?,
    )?;
    let wd = Watchdog::new(watched, false, vec![pub_bundle.clone()])?;
    wd.snapshot(&priv_bundle, &pub_bundle)?;
    println!("fixture key_id = {}", pub_bundle.key_id);
    Ok(())
}