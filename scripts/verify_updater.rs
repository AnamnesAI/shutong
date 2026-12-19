use minisign_verify::{PublicKey,Signature};
fn main(){
    let args:Vec<String>=std::env::args().collect();
    let key=PublicKey::from_base64(&args[1]).expect("public key");
    let sig=Signature::decode(&args[2]).expect("signature");
    let mut bytes=std::fs::read(&args[3]).expect("artifact");
    key.verify(&bytes,&sig,false).expect("valid artifact rejected");
    bytes[0]^=1;
    assert!(key.verify(&bytes,&sig,false).is_err(),"tampered artifact accepted");
    println!("PASS published artifact signature / tampered artifact rejection");
}
