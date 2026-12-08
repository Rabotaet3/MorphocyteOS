use super::{Result,problem};
use base64::{Engine,engine::general_purpose::{STANDARD,STANDARD_NO_PAD}};
use windows::{core::PCWSTR,Win32::Security::Cryptography::{BCryptOpenAlgorithmProvider,BCryptImportKeyPair,BCryptDecrypt,BCryptDestroyKey,BCryptCloseAlgorithmProvider,BCRYPT_ALG_HANDLE,BCRYPT_KEY_HANDLE,BCRYPT_RSA_ALGORITHM,BCRYPT_RSAFULLPRIVATE_BLOB,BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS,BCRYPT_PAD_PKCS1}};

const MAX_LINK:usize=128*1024;
fn invalid()->Box<dyn std::error::Error+Send+Sync>{problem("Не удалось расшифровать ссылку Happ: данные повреждены или версия ключа неизвестна.")}
fn b64(value:&[u8])->Result<Vec<u8>> {
    let input=value.iter().copied().filter(|b|!b.is_ascii_whitespace()).map(|b|match b {b'-'=>b'+',b'_'=>b'/',b=>b}).collect::<Vec<_>>();
    STANDARD.decode(&input).or_else(|_|STANDARD_NO_PAD.decode(&input)).map_err(|_|invalid())
}
fn key_blob(id:&[u8])->Result<&'static [u8]> {
    let data=include_bytes!("happ-keys.bin");let mut at=0;
    while at+12<=data.len() {
        let name=&data[at..at+8];let size=u32::from_le_bytes(data[at+8..at+12].try_into()?) as usize;at+=12;
        let end=at.checked_add(size).filter(|n|*n<=data.len()).ok_or_else(invalid)?;
        if name.split(|b|*b==0).next()==Some(id) {return Ok(&data[at..end]);}at=end;
    }
    Err(invalid())
}
struct Algorithm(BCRYPT_ALG_HANDLE);
impl Drop for Algorithm {fn drop(&mut self){let _=unsafe{BCryptCloseAlgorithmProvider(self.0,0)};}}
struct Key(BCRYPT_KEY_HANDLE);
impl Drop for Key {fn drop(&mut self){let _=unsafe{BCryptDestroyKey(self.0)};}}
fn rsa(id:&[u8],cipher:&[u8])->Result<Vec<u8>> {
    let blob=key_blob(id)?;let size=u32::from_le_bytes(blob[12..16].try_into()?) as usize;
    if !(128..=1024).contains(&size) || cipher.is_empty() || cipher.len()%size!=0 || cipher.len()>MAX_LINK {return Err(invalid());}
    let mut algorithm=Algorithm(BCRYPT_ALG_HANDLE::default());
    unsafe{BCryptOpenAlgorithmProvider(&mut algorithm.0,BCRYPT_RSA_ALGORITHM,PCWSTR::null(),BCRYPT_OPEN_ALGORITHM_PROVIDER_FLAGS(0))}.ok().map_err(|_|invalid())?;
    let mut key=Key(BCRYPT_KEY_HANDLE::default());
    unsafe{BCryptImportKeyPair(algorithm.0,None,BCRYPT_RSAFULLPRIVATE_BLOB,&mut key.0,blob,0)}.ok().map_err(|_|invalid())?;
    let mut plain=Vec::new();
    for block in cipher.chunks_exact(size) {
        let mut output=vec![0;size];let mut len=0;
        unsafe{BCryptDecrypt(key.0,Some(block),None,None,Some(&mut output),&mut len,BCRYPT_PAD_PKCS1)}.ok().map_err(|_|invalid())?;
        output.truncate(len as usize);plain.extend(output);if plain.len()>64*1024 {return Err(invalid());}
    }
    Ok(plain)
}
fn swap_pairs(data:&mut [u8]) {for pair in data.chunks_exact_mut(2){pair.swap(0,1);}}
fn u32le(b:&[u8])->u32 {u32::from_le_bytes(b[..4].try_into().expect("four bytes"))}
fn quarter(s:&mut [u32;16],a:usize,b:usize,c:usize,d:usize){
    s[a]=s[a].wrapping_add(s[b]);s[d]=(s[d]^s[a]).rotate_left(16);s[c]=s[c].wrapping_add(s[d]);s[b]=(s[b]^s[c]).rotate_left(12);
    s[a]=s[a].wrapping_add(s[b]);s[d]=(s[d]^s[a]).rotate_left(8);s[c]=s[c].wrapping_add(s[d]);s[b]=(s[b]^s[c]).rotate_left(7);
}
fn chacha(key:&[u8;32],nonce:&[u8;12],counter:u32)->[u8;64] {
    let mut initial=[0u32;16];for(i,b)in b"expand 32-byte k".chunks_exact(4).enumerate(){initial[i]=u32le(b);}
    for(i,b)in key.chunks_exact(4).enumerate(){initial[4+i]=u32le(b);}initial[12]=counter;
    for(i,b)in nonce.chunks_exact(4).enumerate(){initial[13+i]=u32le(b);}let mut state=initial;
    for _ in 0..10 {quarter(&mut state,0,4,8,12);quarter(&mut state,1,5,9,13);quarter(&mut state,2,6,10,14);quarter(&mut state,3,7,11,15);quarter(&mut state,0,5,10,15);quarter(&mut state,1,6,11,12);quarter(&mut state,2,7,8,13);quarter(&mut state,3,4,9,14);}
    let mut bytes=[0u8;64];for(i,word)in state.into_iter().zip(initial).map(|(a,b)|a.wrapping_add(b)).enumerate(){bytes[i*4..i*4+4].copy_from_slice(&word.to_le_bytes());}bytes
}
fn poly1305(key:&[u8],input:&[u8])->[u8;16] {
    let r0=u32le(&key[0..]) as u64&0x3ffffff;let r1=(u32le(&key[3..]) as u64>>2)&0x3ffff03;let r2=(u32le(&key[6..]) as u64>>4)&0x3ffc0ff;let r3=(u32le(&key[9..]) as u64>>6)&0x3f03fff;let r4=(u32le(&key[12..]) as u64>>8)&0xfffff;
    let(s1,s2,s3,s4)=(r1*5,r2*5,r3*5,r4*5);let(mut h0,mut h1,mut h2,mut h3,mut h4)=(0u64,0u64,0u64,0u64,0u64);
    for chunk in input.chunks(16) {
        let mut block=[0u8;17];block[..chunk.len()].copy_from_slice(chunk);block[chunk.len()]=1;
        h0+=u32le(&block[0..]) as u64&0x3ffffff;h1+=(u32le(&block[3..]) as u64>>2)&0x3ffffff;h2+=(u32le(&block[6..]) as u64>>4)&0x3ffffff;h3+=(u32le(&block[9..]) as u64>>6)&0x3ffffff;h4+=(u32le(&block[12..]) as u64>>8)|((block[16] as u64)<<24);
        let d0=h0*r0+h1*s4+h2*s3+h3*s2+h4*s1;let mut d1=h0*r1+h1*r0+h2*s4+h3*s3+h4*s2;let mut d2=h0*r2+h1*r1+h2*r0+h3*s4+h4*s3;let mut d3=h0*r3+h1*r2+h2*r1+h3*r0+h4*s4;let mut d4=h0*r4+h1*r3+h2*r2+h3*r1+h4*r0;
        h0=d0&0x3ffffff;d1+=d0>>26;h1=d1&0x3ffffff;d2+=d1>>26;h2=d2&0x3ffffff;d3+=d2>>26;h3=d3&0x3ffffff;d4+=d3>>26;h4=d4&0x3ffffff;h0+=(d4>>26)*5;h1+=h0>>26;h0&=0x3ffffff;
    }
    h2+=h1>>26;h1&=0x3ffffff;h3+=h2>>26;h2&=0x3ffffff;h4+=h3>>26;h3&=0x3ffffff;h0+=(h4>>26)*5;h4&=0x3ffffff;h1+=h0>>26;h0&=0x3ffffff;
    let mut g0=h0+5;let mut g1=h1+(g0>>26);g0&=0x3ffffff;let mut g2=h2+(g1>>26);g1&=0x3ffffff;let mut g3=h3+(g2>>26);g2&=0x3ffffff;let g4=(h4+(g3>>26)).wrapping_sub(1<<26);g3&=0x3ffffff;
    let mask=(g4>>63).wrapping_sub(1);h0=(h0&!mask)|(g0&mask);h1=(h1&!mask)|(g1&mask);h2=(h2&!mask)|(g2&mask);h3=(h3&!mask)|(g3&mask);h4=(h4&!mask)|(g4&mask);
    let words=[(h0|(h1<<26))&0xffffffff,((h1>>6)|(h2<<20))&0xffffffff,((h2>>12)|(h3<<14))&0xffffffff,((h3>>18)|(h4<<8))&0xffffffff];let mut tag=[0u8;16];let mut carry=0;
    for(i,word)in words.into_iter().enumerate(){let sum=word+u32le(&key[16+i*4..]) as u64+carry;tag[i*4..i*4+4].copy_from_slice(&(sum as u32).to_le_bytes());carry=sum>>32;}tag
}
fn aead(key:&[u8;32],nonce:&[u8;12],wire:&[u8])->Result<Vec<u8>> {
    if wire.len()<16 || wire.len()>MAX_LINK {return Err(invalid());}let size=wire.len()-16;let (cipher,tag)=wire.split_at(size);
    let mut mac=cipher.to_vec();mac.resize(size.div_ceil(16)*16,0);mac.extend(0u64.to_le_bytes());mac.extend((size as u64).to_le_bytes());
    let expected=poly1305(&chacha(key,nonce,0)[..32],&mac);if expected.iter().zip(tag).fold(0u8,|v,(a,b)|v|(a^b))!=0 {return Err(invalid());}
    let mut plain=cipher.to_vec();for(i,chunk)in plain.chunks_mut(64).enumerate(){let block=chacha(key,nonce,i as u32+1);for(a,b)in chunk.iter_mut().zip(block){*a^=b;}}Ok(plain)
}
fn crypt5(payload:&str)->Result<String> {
    if !payload.is_ascii(){return Err(invalid());}let mut shuffled=payload.as_bytes().to_vec();
    for block in shuffled.chunks_exact_mut(4){block.swap(0,2);block.swap(1,3);}if shuffled.len()<8+13 {return Err(invalid());}
    let id=[&shuffled[..4],&shuffled[shuffled.len()-4..]].concat();let body=&shuffled[4..shuffled.len()-4];let nonce:&[u8;12]=body[..12].try_into()?;
    let prefer_salted=body.len()>22&&!body[12].is_ascii_digit();
    for salted in [prefer_salted,!prefer_salted] {
        let result=(||->Result<String>{
            let start=if salted {22}else{12};if body.len()<=start {return Err(invalid());}
            let digits=body[start..].iter().take_while(|b|b.is_ascii_digit()).count();if digits==0||digits>8 {return Err(invalid());}
            let size=std::str::from_utf8(&body[start..start+digits])?.parse::<usize>()?;let at=start+digits+1;let end=at.checked_add(size).filter(|n|*n<body.len()).ok_or_else(invalid)?;
            let mut session=rsa(&id,&b64(&body[end..])?)?;swap_pairs(&mut session);let mut key:[u8;32]=b64(&session)?.try_into().map_err(|_|invalid())?;
            if salted {for(i,value)in key.iter_mut().enumerate(){*value^=body[14+i%8];}}
            let mut intermediate=aead(&key,nonce,&b64(&body[at..end])?)?;swap_pairs(&mut intermediate);
            Ok(String::from_utf8(b64(&intermediate)?)?)
        })();
        if result.is_ok(){return result;}
    }
    Err(invalid())
}
pub(super) fn resolve(source:&str)->Result<Option<String>> {
    let Some((prefix,id))=[("happ://crypt/","pkcs1_0"),("happ://crypt2/","pkcs1_1"),("happ://crypt3/","pkcs1_2"),("happ://crypt4/","pkcs1_3"),("happ://crypt5/","")].into_iter().find(|(prefix,_)|source.get(..prefix.len()).is_some_and(|s|s.eq_ignore_ascii_case(prefix))) else{return Ok(None);};
    if source.len()>MAX_LINK {return Err(problem("Зашифрованная ссылка Happ превышает 128 КБ."));}
    let payload=super::profile::decoded_text(&source[prefix.len()..]);
    let result=if id.is_empty(){crypt5(&payload)}else{String::from_utf8(rsa(id.as_bytes(),&b64(payload.as_bytes())?)?).map_err(|_|invalid())};
    result.map(Some).map_err(|_|invalid())
}
#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn known_happ_formats_match_independent_openssl_vectors(){
        let vectors:serde_json::Value=serde_json::from_str(include_str!("happ-vectors.json")).unwrap();
        for vector in vectors.as_array().unwrap(){let link=vector["link"].as_str().unwrap();let decoded=resolve(link).unwrap().unwrap();assert_eq!(decoded,vector["expected"].as_str().unwrap());let url=super::super::storage::subscription_address(link).unwrap();assert_eq!(url.as_str(),decoded);}
    }
    #[test]
    fn authenticated_cipher_matches_openssl_at_block_boundaries_and_rejects_tampering(){
        let rows:serde_json::Value=serde_json::from_str(include_str!("happ-aead-vectors.json")).unwrap();
        for row in rows.as_array().unwrap(){
            let key:[u8;32]=b64(row["key"].as_str().unwrap().as_bytes()).unwrap().try_into().unwrap();let nonce:[u8;12]=b64(row["nonce"].as_str().unwrap().as_bytes()).unwrap().try_into().unwrap();let plain=b64(row["plain"].as_str().unwrap().as_bytes()).unwrap();let wire=b64(row["wire"].as_str().unwrap().as_bytes()).unwrap();
            assert_eq!(aead(&key,&nonce,&wire).unwrap(),plain);
            let mut altered=wire.clone();let end=altered.len()-1;altered[end]^=1;assert!(aead(&key,&nonce,&altered).is_err());
            if wire.len()>16 {altered=wire.clone();altered[0]^=1;assert!(aead(&key,&nonce,&altered).is_err());}
        }
        for n in 0..16 {assert!(aead(&[0;32],&[0;12],&vec![0;n]).is_err());}
    }
    #[test]
    fn encrypted_links_survive_saved_subscription_reload(){
        let rows:serde_json::Value=serde_json::from_str(include_str!("happ-vectors.json")).unwrap();
        for row in rows.as_array().unwrap(){let link=row["link"].as_str().unwrap();let protected=super::super::storage::protect_url(link).unwrap();let restored=super::super::storage::read_url(&protected).unwrap();assert_eq!(restored,link);assert_eq!(super::super::storage::subscription_address(&restored).unwrap().as_str(),row["expected"].as_str().unwrap());}
        let long=format!("https://example.test/{}","a".repeat(100_000));let saved=super::super::storage::protect_url(&long).unwrap();assert_eq!(super::super::storage::read_url(&saved).unwrap(),long);
    }
    #[test]
    fn malformed_links_are_bounded_and_do_not_panic(){
        for link in ["happ://crypt5/", "happ://crypt5/абвг", "happ://crypt4/AAAA", "happ://crypt5/012345678901234567890123456789", "happ://crypt5/%ZZ"] {assert!(std::panic::catch_unwind(||resolve(link)).unwrap().is_err());}
        assert!(resolve(&format!("happ://crypt5/{}","a".repeat(MAX_LINK))).is_err());assert!(resolve("https://example.test/").unwrap().is_none());
    }
}
