//! Fail-closed SHA-256 manifest verifier with in-flight request coalescing.
//!
//! Posture: SHA-256 checks manifest bytes for a change. It is not Ed25519 + ML-DSA-65, and this domain cannot call adapter-integrity. skye does not run this verifier. A matching digest is not a signature.
use std::collections::{BTreeMap,HashMap};use std::sync::{Arc,Condvar,Mutex};use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};
use subtle::ConstantTimeEq;
#[doc = "VERSION."] pub const VERSION:&str="2.1-rust";
#[derive(Clone,Debug)]#[doc = "Integrity Error."] pub struct IntegrityError(pub String);#[derive(Clone,Debug)]#[doc = "Failure."] pub struct Failure{#[doc = "Resource."] pub resource:String,#[doc = "Expected."] pub expected:String,#[doc = "Actual."] pub actual:Option<String>,#[doc = "Reason."] pub reason:String}#[derive(Clone,Debug)]#[doc = "Manifest Result."] pub struct ManifestResult{#[doc = "Valid."] pub valid:bool,#[doc = "Checked."] pub checked:usize,#[doc = "Failures."] pub failures:Vec<Failure>,#[doc = "Wall ms."] pub wall_ms:u64}
#[doc = "Contract for resource reader."] pub trait ResourceReader:Send+Sync+'static{#[doc = "Resource Reader."] fn read(&self,resource:&str)->Result<Vec<u8>,IntegrityError>;}#[doc = "Sha256."] pub trait Sha256:Send+Sync+'static{#[doc = "Hex."] fn hex(&self,bytes:&[u8])->String;}#[doc = "Journal."] pub trait Journal:Send+Sync+'static{#[doc = "Append."] fn append(&self,event:&str,detail:&str,timeout:Duration)->Result<(),IntegrityError>;}
struct InFlight{done:bool,result:Option<Result<ManifestResult,IntegrityError>>}struct State{checks:u64,mismatches:u64,last_check:Option<u64>,inflight:HashMap<String,Arc<(Mutex<InFlight>,Condvar)>>,shutting_down:bool}
#[doc = "Integrity Verifier."] pub struct IntegrityVerifier{reader:Arc<dyn ResourceReader>,hash:Arc<dyn Sha256>,journal:Arc<dyn Journal>,timeout:Duration,state:Mutex<State>,started:Instant}
impl IntegrityVerifier{
 pub fn new(reader:Arc<dyn ResourceReader>,hash:Arc<dyn Sha256>,journal:Arc<dyn Journal>)->Self{Self{reader,hash,journal,timeout:Duration::from_secs(2),state:Mutex::new(State{checks:0,mismatches:0,last_check:None,inflight:HashMap::new(),shutting_down:false}),started:Instant::now()}}
 pub fn compute_hash(&self,resource:&str)->Result<String,IntegrityError>{Ok(self.hash.hex(&self.reader.read(resource)?))}
 pub fn verify(&self,resource:&str,expected:&str)->Result<(),IntegrityError>{if expected.len()!=64||!expected.bytes().all(|b|b.is_ascii_hexdigit()){return Err(IntegrityError("invalid expected digest".into()))}let actual=self.compute_hash(resource)?;let pass=match(hex_bytes(expected),hex_bytes(&actual)){(Some(e),Some(a))=>bool::from(e.ct_eq(&a)),_=>false};{let mut s=self.state.lock().map_err(|_|IntegrityError("lock poisoned".into()))?;s.checks+=1;s.last_check=Some(wall());if !pass{s.mismatches+=1;}}self.journal.append("integrity_check",resource,self.timeout)?;if pass{Ok(())}else{Err(IntegrityError(format!("integrity mismatch: {resource}")))}}
 pub fn verify_manifest(&self,manifest:&BTreeMap<String,String>,fail_fast:bool)->Result<ManifestResult,IntegrityError>{if manifest.is_empty(){return Err(IntegrityError("empty manifest".into()))}let fingerprint=self.hash.hex(format!("{:?}",manifest).as_bytes());let (slot,owner)={let mut s=self.state.lock().map_err(|_|IntegrityError("lock poisoned".into()))?;if s.shutting_down{return Err(IntegrityError("verifier shut down".into()))}if let Some(v)=s.inflight.get(&fingerprint){(v.clone(),false)}else{let v=Arc::new((Mutex::new(InFlight{done:false,result:None}),Condvar::new()));s.inflight.insert(fingerprint.clone(),v.clone());(v,true)}};if !owner{let (m,c)=&*slot;let mut g=m.lock().unwrap_or_else(|poisoned| poisoned.into_inner());while !g.done{g=c.wait(g).unwrap_or_else(|poisoned| poisoned.into_inner());}return g.result.clone().unwrap();}let mut failures=Vec::new();for(r,e)in manifest{match self.verify(r,e){Ok(())=>{},Err(err)=>{failures.push(Failure{resource:r.clone(),expected:e.clone(),actual:self.compute_hash(r).ok(),reason:err.0});if fail_fast{break;}}}}let result=ManifestResult{valid:failures.is_empty(),checked:manifest.len(),failures,wall_ms:wall()};let out=match self.journal.append(if result.valid{"manifest_pass"}else{"manifest_fail"},&fingerprint,self.timeout){Err(error)=>Err(error),Ok(()) if result.valid=>Ok(result),Ok(())=>Err(IntegrityError("manifest verification failed".into()))};{let(m,c)=&*slot;let mut g=m.lock().unwrap_or_else(|poisoned| poisoned.into_inner());g.done=true;g.result=Some(out.clone());c.notify_all();}self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner()).inflight.remove(&fingerprint);out}
 pub fn enroll(&self,resource:&str)->Result<String,IntegrityError>{let h=self.compute_hash(resource)?;self.journal.append("integrity_enrollment",resource,self.timeout)?;Ok(h)}pub fn status(&self)->(u64,u64,usize,u64){let s=self.state.lock().unwrap_or_else(|poisoned| poisoned.into_inner());(s.checks,s.mismatches,s.inflight.len(),ms(self.started.elapsed()))}pub fn flush(&self)->Result<(),IntegrityError>{self.state.lock().map_err(|_|IntegrityError("lock poisoned".into()))?.shutting_down=true;Ok(())}}fn hex_bytes(s:&str)->Option<Vec<u8>>{if s.len()%2!=0||!s.bytes().all(|b|b.is_ascii_hexdigit()){return None}let mut out=Vec::with_capacity(s.len()/2);let bytes=s.as_bytes();for pair in bytes.chunks_exact(2){let hi=(pair[0]as char).to_digit(16)?;let lo=(pair[1]as char).to_digit(16)?;out.push(((hi<<4)|lo)as u8)}Some(out)}
fn ms(d:Duration)->u64{u64::try_from(d.as_millis()).unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}

#[cfg(test)]
mod tests {
    use super::*;

    struct FixedReader;
    impl ResourceReader for FixedReader {
        fn read(&self, _resource: &str) -> Result<Vec<u8>, IntegrityError> { Ok(b"x".to_vec()) }
    }

    struct FixedHash;
    impl Sha256 for FixedHash {
        fn hex(&self, _bytes: &[u8]) -> String { "ab".repeat(32) }
    }

    struct NoopJournal;
    impl Journal for NoopJournal {
        fn append(&self, _event: &str, _detail: &str, _timeout: Duration)
            -> Result<(), IntegrityError> { Ok(()) }
    }

    fn verifier() -> IntegrityVerifier {
        IntegrityVerifier::new(Arc::new(FixedReader), Arc::new(FixedHash),
            Arc::new(NoopJournal))
    }

    #[test]
    fn matching_digest_passes_and_mismatch_fails() {
        let v = verifier();
        assert!(v.verify("res", &"ab".repeat(32)).is_ok());
        assert!(v.verify("res", &"ba".repeat(32)).is_err());
        // Case differs but the decoded bytes are equal: constant-time byte
        // comparison accepts it, as the old case-insensitive compare did.
        assert!(v.verify("res", &"AB".repeat(32)).is_ok());
    }

    #[test]
    fn malformed_expected_digest_is_rejected() {
        let v = verifier();
        assert!(v.verify("res", "not-hex").is_err());
        assert!(v.verify("res", &"ab".repeat(16)).is_err());
    }

    struct FailOnce { used: Mutex<bool> }
    impl Journal for FailOnce {
        fn append(&self, event: &str, _detail: &str, _timeout: Duration)
            -> Result<(), IntegrityError> {
            if event.starts_with("manifest") {
                let mut used = self.used.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
                if !*used {
                    *used = true;
                    return Err(IntegrityError("journal down".into()));
                }
            }
            Ok(())
        }
    }

    #[test]
    fn manifest_journal_failure_does_not_stick_the_inflight_slot() {
        let v = IntegrityVerifier::new(Arc::new(FixedReader), Arc::new(FixedHash),
            Arc::new(FailOnce { used: Mutex::new(false) }));
        let mut manifest = BTreeMap::new();
        manifest.insert("res".into(), "ab".repeat(32));
        assert!(v.verify_manifest(&manifest, true).is_err());
        assert!(v.verify_manifest(&manifest, true).is_ok());
    }
}
