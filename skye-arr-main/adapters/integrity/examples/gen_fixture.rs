//! One-off generator for the committed dual-signed baseline fixture.
//! Writes testdata/public.pub and testdata/watched/.watchdog_baseline.json.
//! The private key is never written to disk.

use adapter_integrity::crypto;
use adapter_integrity::watchdog::Watchdog;
use std::path::PathBuf;

fn main() -> anyhow::Result<()> {
    let testdata = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let watched = testdata.join("watched");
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
