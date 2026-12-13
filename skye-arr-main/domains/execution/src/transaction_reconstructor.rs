//! Chain-neutral serialized-transaction reconstructor.
//!
//! Posture: Rebuilds a serialized transaction from parts the caller supplies. skye does not call it. Reconstructing bytes is not broadcasting them.
use std::sync::Arc;use std::time::{Duration,Instant,SystemTime,UNIX_EPOCH};
#[doc = "VERSION."] pub const VERSION:&str="1.0-rust";
#[derive(Clone,Copy,Debug,Eq,PartialEq)]#[doc = "Encoding."] pub enum Encoding{#[doc = "Versioned."] Versioned,#[doc = "Legacy."] Legacy}
#[derive(Clone,Debug)]#[doc = "Reconstruction Input."] pub enum ReconstructionInput{#[doc = "Bytes."] Bytes(Vec<u8>),#[doc = "Identifier."] Identifier(String)}
#[derive(Clone,Debug)]#[doc = "Parsed Transaction."] pub struct ParsedTransaction{#[doc = "Encoding."] pub encoding:Encoding,#[doc = "Bytes."] pub bytes:Vec<u8>,#[doc = "Signature count."] pub signature_count:usize}
#[derive(Clone,Debug)]#[doc = "Reconstruction."] pub struct Reconstruction{#[doc = "Transaction."] pub transaction:ParsedTransaction,#[doc = "Identifier."] pub identifier:Option<String>,#[doc = "Source."] pub source:String,#[doc = "Provider tier."] pub provider_tier:String,#[doc = "Latency micros."] pub latency_micros:u64,#[doc = "Wall ms."] pub wall_ms:u64,#[doc = "Mono ms."] pub mono_ms:u64,#[doc = "Version."] pub version:&'static str}
#[derive(Clone,Debug)]#[doc = "Reconstructor Error."] pub struct ReconstructorError(pub String);#[doc = "Transaction Codec."] pub trait TransactionCodec:Send+Sync+'static{#[doc = "Decode versioned."] fn decode_versioned(&self,bytes:&[u8])->Result<ParsedTransaction,ReconstructorError>;#[doc = "Decode legacy."] fn decode_legacy(&self,bytes:&[u8])->Result<ParsedTransaction,ReconstructorError>;#[doc = "Serialized len."] fn serialized_len(&self,transaction:&ParsedTransaction)->Option<usize>;}
#[doc = "Contract for transaction source."] pub trait TransactionSource:Send+Sync+'static{#[doc = "Fetch serialized."] fn fetch_serialized(&self,identifier:&str,commitment:&str,timeout:Duration)->Result<(Vec<u8>,String),ReconstructorError>;}
#[doc = "Transaction Reconstructor."] pub struct TransactionReconstructor{codec:Arc<dyn TransactionCodec>,source:Arc<dyn TransactionSource>,timeout:Duration,started:Instant}
impl TransactionReconstructor{
 #[doc = "New."] pub fn new(codec:Arc<dyn TransactionCodec>,source:Arc<dyn TransactionSource>)->Self{Self{codec,source,timeout:Duration::from_secs(15),started:Instant::now()}}
 fn decode(&self,bytes:&[u8])->Result<ParsedTransaction,ReconstructorError>{self.codec.decode_versioned(bytes).or_else(|_|self.codec.decode_legacy(bytes)).and_then(|tx|if tx.signature_count>0{Ok(tx)}else{Err(ReconstructorError("transaction has no signatures".into()))})}
 #[doc = "Reconstruct from bytes."] pub fn reconstruct_from_bytes(&self,bytes:&[u8],return_all:bool)->Vec<ParsedTransaction>{if bytes.is_empty(){return vec![]}if bytes.len()==1228{let payload=&bytes[88..];let mut pos=32usize;let mut results=Vec::new();for _ in 0..8{if pos+64>=payload.len(){break}match self.decode(&payload[pos..]){Ok(tx)=>{let advance=self.codec.serialized_len(&tx).unwrap_or(1+tx.signature_count*64+128).max(1);results.push(tx);pos=pos.saturating_add(advance);if !return_all{break}},Err(_)=>pos+=1}}if !results.is_empty(){return results}}self.decode(bytes).map(|v|vec![v]).unwrap_or_default()}
 #[doc = "Reconstruct."] pub fn reconstruct(&self,input:ReconstructionInput,commitment:Option<&str>)->Result<Reconstruction,ReconstructorError>{let started=Instant::now();let wall_ms=wall();let mono_ms=ms(self.started.elapsed());let(identifier,bytes,source,tier)=match input{ReconstructionInput::Bytes(bytes)=>(None,bytes,"local-bytes".into(),"local".into()),ReconstructionInput::Identifier(id)=>{if id.trim().is_empty(){return Err(ReconstructorError("empty identifier".into()))}let(bytes,tier)=self.source.fetch_serialized(&id,commitment.unwrap_or("confirmed"),self.timeout)?;(Some(id),bytes,"remote".into(),tier)}};let transaction=self.decode(&bytes)?;Ok(Reconstruction{transaction,identifier,source,provider_tier:tier,latency_micros:us(started.elapsed()),wall_ms,mono_ms,version:VERSION})}
 #[doc = "Status."] pub fn status(&self)->(bool,u64,u64,u64){(true,ms(self.started.elapsed()),wall(),ms(self.started.elapsed()))}}
fn ms(d:Duration)->u64{d.as_millis().try_into().unwrap_or(u64::MAX)}fn us(d:Duration)->u64{d.as_micros().try_into().unwrap_or(u64::MAX)}fn wall()->u64{SystemTime::now().duration_since(UNIX_EPOCH).map(ms).unwrap_or(0)}

#[cfg(test)]
mod halt_tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    struct Codec;
    impl TransactionCodec for Codec {
        fn decode_versioned(&self, _bytes: &[u8]) -> Result<ParsedTransaction, ReconstructorError> {
            Err(ReconstructorError("no".into()))
        }
        fn decode_legacy(&self, _bytes: &[u8]) -> Result<ParsedTransaction, ReconstructorError> {
            Err(ReconstructorError("no".into()))
        }
        fn serialized_len(&self, _transaction: &ParsedTransaction) -> Option<usize> { None }
    }
    struct Source(AtomicUsize);
    impl TransactionSource for Source {
        fn fetch_serialized(&self, _identifier: &str, _commitment: &str, _timeout: Duration)
            -> Result<(Vec<u8>, String), ReconstructorError> {
            self.0.fetch_add(1, Ordering::SeqCst);
            Err(ReconstructorError("fetched".into()))
        }
    }

    #[test]
    fn an_empty_identifier_does_not_fetch() {
        let source = Arc::new(Source(AtomicUsize::new(0)));
        let reconstructor = TransactionReconstructor::new(Arc::new(Codec), Arc::clone(&source) as Arc<dyn TransactionSource>);
        assert!(reconstructor.reconstruct(ReconstructionInput::Identifier("  ".into()), None).is_err());
        assert_eq!(source.0.load(Ordering::SeqCst), 0);
    }
}
